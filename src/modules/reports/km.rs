//! Kilometers: business vs private km per maand / voertuig / klant, the
//! allowance and what was charged to clients. The odometer reconciliation
//! stays on *Kilometers {jaar}*.

use std::collections::BTreeMap;

use axum::extract::{Query, State};
use axum::response::Response;

use super::{col, kpi, render, Report, ReportPage, Table, Val, Q};
use crate::format;
use crate::modules::companies::CurrentCompany;
use crate::report::{self, Column, HRow};
use crate::web::layout::{AuthUser, Page};
use crate::web::{AppError, AppResult, AppState};

pub async fn page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Query(q): Query<Q>,
) -> AppResult<ReportPage> {
    let r = build(&st.pool, company.id, &q).await?;
    render(&st.pool, l, company.id, r).await
}

pub async fn csv(
    State(st): State<AppState>,
    _user: AuthUser,
    CurrentCompany(company): CurrentCompany,
    Query(q): Query<Q>,
) -> AppResult<Response> {
    super::csv_response(&build(&st.pool, company.id, &q).await?)
}

pub struct Trip {
    pub date: String,
    pub km: i64,
    pub business: bool,
    pub private_car: bool,
    /// Charged to the client: km × snapshot price.
    pub charged: Option<i64>,
    pub vehicle: String,
    pub client_id: Option<i64>,
    pub client: Option<String>,
}

/// This company's non-archived trips in `year`.
pub async fn trips(pool: &sqlx::SqlitePool, company_id: i64, year: i32) -> AppResult<Vec<Trip>> {
    let rows = sqlx::query!(
        r#"SELECT m.date, m.km, m.business AS "business: bool", m.price_cents,
                  v.name AS vehicle, v.plate, v.kind, m.client_id, c.name AS "client?"
           FROM mileage_entries m
           JOIN vehicles v ON v.id = m.vehicle_id
           LEFT JOIN clients c ON c.id = m.client_id
           WHERE m.company_id = ? AND m.archived_at IS NULL AND m.date BETWEEN ? AND ?"#,
        company_id,
        format!("{year:04}-01-01"),
        format!("{year:04}-12-31")
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|r| {
            let charged = match r.price_cents {
                Some(p) => Some(
                    r.km.checked_mul(p)
                        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("bedrag te groot")))?,
                ),
                None => None,
            };
            Ok(Trip {
                date: r.date,
                km: r.km,
                business: r.business,
                private_car: r.kind == "private",
                charged,
                vehicle: format!("{} ({})", r.vehicle, r.plate),
                client_id: r.client_id,
                client: r.client,
            })
        })
        .collect()
}

#[derive(Default, Clone, Copy)]
struct Agg {
    business: i64,
    private: i64,
    charged_km: i64,
    charged: i64,
}

impl Agg {
    fn add(&mut self, t: &Trip) {
        if t.business {
            self.business += t.km;
        } else {
            self.private += t.km;
        }
        if let Some(c) = t.charged {
            self.charged_km += t.km;
            self.charged += c;
        }
    }
}

pub async fn build(pool: &sqlx::SqlitePool, company_id: i64, q: &Q) -> AppResult<Report> {
    let year = q.year();
    let per = q.per(&["maand", "voertuig", "klant"]);
    let ts = trips(pool, company_id, year).await?;
    let rate = crate::modules::mileage_rates::for_year(pool, year).await?;
    let mut tot = Agg::default();
    ts.iter().for_each(|t| tot.add(t));
    let private_car_km: i64 = ts
        .iter()
        .filter(|t| t.business && t.private_car)
        .map(|t| t.km)
        .sum();

    let mut kpis = vec![
        kpi(
            format!("Zakelijk {year}"),
            format!("{} km", report::num(tot.business)),
            "dit bedrijf",
        ),
        kpi(
            "Privé",
            format!("{} km", report::num(tot.private)),
            "ingevoerde privéritten",
        ),
    ];
    let mut k = match (private_car_km, rate) {
        (0, _) => kpi(
            "Kilometervergoeding",
            "–",
            "geen zakelijke ritten met een privéauto",
        ),
        (km, Some(r)) => kpi(
            "Kilometervergoeding",
            format::amount(km.saturating_mul(r)),
            format!("{} km × {}", report::num(km), format::amount(r)),
        ),
        (km, None) => {
            let mut k = kpi(
                "Kilometervergoeding",
                "onbekend",
                format!("{} km, tarief {year} ontbreekt", report::num(km)),
            );
            k.css = "attention";
            k
        }
    };
    if k.css.is_empty() && private_car_km > 0 {
        k.css = "good";
    }
    kpis.push(k);
    kpis.push(kpi(
        "Doorberekend aan klanten",
        format!("{} km", report::num(tot.charged_km)),
        format!("{} excl. btw", format::amount(tot.charged)),
    ));

    let line = |label: Val, a: &Agg| {
        vec![
            label,
            Val::Num(a.business),
            Val::Num(a.private),
            Val::Num(a.business + a.private),
            if a.charged_km > 0 {
                Val::Num(a.charged_km)
            } else {
                Val::Empty
            },
            if a.charged_km > 0 {
                Val::Cents(a.charged)
            } else {
                Val::Empty
            },
        ]
    };
    let (chart, chart_title, legend, rows, first);
    if per == "maand" {
        let mut months = [Agg::default(); 12];
        for t in &ts {
            if let Some(m) = report::month_of(&t.date) {
                months[m - 1].add(t);
            }
        }
        let cs: Vec<Column> = months
            .iter()
            .enumerate()
            .map(|(i, a)| Column {
                label: report::MONTHS_SHORT[i].into(),
                a: a.business,
                b: a.private,
                title: format!(
                    "{} {year}: {} km zakelijk, {} km privé",
                    super::month_label(i + 1),
                    report::num(a.business),
                    report::num(a.private)
                ),
                ..Default::default()
            })
            .collect();
        chart = report::columns_svg(&cs, 1, |v| format!("{} km", report::num(v)));
        chart_title = format!("Kilometers per maand, {year}");
        legend = vec![
            ("bar-a", "Zakelijk".to_string()),
            ("bar-b", "Privé".to_string()),
        ];
        rows = months
            .iter()
            .enumerate()
            .map(|(i, a)| line(Val::Text(super::month_label(i + 1).into()), a))
            .collect::<Vec<_>>();
        first = "Maand";
    } else {
        let mut by: BTreeMap<String, (Val, Agg)> = BTreeMap::new();
        for t in &ts {
            let (key, label) = if per == "voertuig" {
                (t.vehicle.clone(), Val::Text(t.vehicle.clone()))
            } else {
                match (&t.client, t.client_id, t.business) {
                    (Some(n), Some(id), true) => {
                        (n.clone(), Val::Link(n.clone(), format!("/klanten/{id}")))
                    }
                    (_, _, true) => (
                        "~zakelijk".into(),
                        Val::Text("Zakelijk, zonder klant".into()),
                    ),
                    _ => ("~privé".into(), Val::Text("Privé".into())),
                }
            };
            by.entry(key).or_insert((label, Agg::default())).1.add(t);
        }
        let mut list: Vec<(Val, Agg)> = by.into_values().collect();
        list.sort_by_key(|b| std::cmp::Reverse(b.1.business + b.1.private));
        let hrows: Vec<HRow> = report::top_n(
            list.iter()
                .map(|(v, a)| (v.show(), a.business + a.private))
                .collect(),
            10,
        )
        .into_iter()
        .map(|(n, km)| HRow {
            title: format!("{n}: {} km", report::num(km)),
            label: n,
            value: km,
        })
        .collect();
        chart = report::rows_svg(&hrows, |v| format!("{} km", report::num(v)));
        chart_title = format!(
            "Kilometers per {}, {year}",
            if per == "voertuig" {
                "voertuig"
            } else {
                "klant"
            }
        );
        legend = Vec::new();
        rows = list.into_iter().map(|(v, a)| line(v, &a)).collect();
        first = if per == "voertuig" {
            "Voertuig"
        } else {
            "Klant"
        };
    }

    Ok(Report {
        tab: "kilometers",
        subtitle: "Zakelijke en privékilometers, vergoeding en doorberekend",
        year,
        per,
        views: vec![
            ("maand", "Per maand"),
            ("voertuig", "Per voertuig"),
            ("klant", "Per klant"),
        ],
        selects: Vec::new(),
        query: format!("per={per}&jaar={year}"),
        csv_name: format!("rapportage-kilometers-per-{per}-{year}.csv"),
        kpis,
        chart_title,
        chart_sub: "ritten van dit bedrijf".into(),
        legend,
        chart,
        table: Table {
            cols: vec![
                col(first, false),
                col("Zakelijk (km)", true),
                col("Privé (km)", true),
                col("Totaal (km)", true),
                col("Doorberekend (km)", true),
                col("Doorberekend (excl. btw)", true),
            ],
            rows,
            total: Some(line(Val::Text("Totaal".into()), &tot)),
        },
        notes: vec![
            "Kilometervergoeding = zakelijke kilometers met een privéauto × het tarief van het jaar.".into(),
        ],
        link: Some((
            format!("/kilometers/jaar?jaar={year}"),
            format!("Kilometers {year}: kilometerteller en 500 km-grens"),
        )),
    })
}

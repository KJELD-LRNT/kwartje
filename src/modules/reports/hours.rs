//! Uren: hours per maand / klant / taak / medewerker, billable vs not, and
//! what an hour yields.

use std::collections::BTreeMap;

use axum::extract::{Query, State};
use axum::response::Response;

use super::{col, kpi, overflow, render, Report, ReportPage, Select, Table, Val, Q};
use crate::modules::companies::CurrentCompany;
use crate::report::{self, Column, HRow};
use crate::web::layout::{AuthUser, Page};
use crate::web::{AppResult, AppState};
use crate::{format, money};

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

pub struct Entry {
    pub date: String,
    pub minutes: i64,
    pub billable: bool,
    pub value: i64,
    pub invoiced: bool,
    pub client_id: Option<i64>,
    pub client: Option<String>,
    pub task: String,
    pub user: String,
}

/// Non-archived hours of the company in `year` (optionally one user).
pub async fn entries(
    pool: &sqlx::SqlitePool,
    company_id: i64,
    year: i32,
    user_id: Option<i64>,
) -> AppResult<Vec<Entry>> {
    let (from, to) = (format!("{year:04}-01-01"), format!("{year:04}-12-31"));
    let rows = sqlx::query!(
        r#"SELECT te.date, te.minutes, te.price_cents, te.invoice_line_id, te.client_id,
                  c.name AS "client?", t.name AS task, u.name AS user
           FROM time_entries te
           JOIN tasks t ON t.id = te.task_id
           JOIN users u ON u.id = te.user_id
           LEFT JOIN clients c ON c.id = te.client_id
           WHERE te.company_id = ? AND te.archived_at IS NULL
             AND te.date BETWEEN ? AND ? AND (? IS NULL OR te.user_id = ?)"#,
        company_id,
        from,
        to,
        user_id,
        user_id
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|r| {
            let value = match r.price_cents {
                Some(p) => money::time_total_cents(r.minutes, p).map_err(overflow)?,
                None => 0,
            };
            Ok(Entry {
                date: r.date,
                minutes: r.minutes,
                billable: r.price_cents.is_some(),
                value,
                invoiced: r.invoice_line_id.is_some(),
                client_id: r.client_id,
                client: r.client,
                task: r.task,
                user: r.user,
            })
        })
        .collect()
}

#[derive(Default, Clone, Copy)]
struct Agg {
    minutes: i64,
    billable: i64,
    value: i64,
    unbilled_minutes: i64,
    unbilled_value: i64,
}

impl Agg {
    fn add(&mut self, e: &Entry) {
        self.minutes += e.minutes;
        if e.billable {
            self.billable += e.minutes;
            self.value += e.value;
            if !e.invoiced {
                self.unbilled_minutes += e.minutes;
                self.unbilled_value += e.value;
            }
        }
    }
}

pub async fn build(pool: &sqlx::SqlitePool, company_id: i64, q: &Q) -> AppResult<Report> {
    let year = q.year();
    let per = q.per(&["maand", "klant", "taak", "medewerker"]);
    let users = sqlx::query!(
        r#"SELECT DISTINCT u.id AS "id!", u.name FROM time_entries te JOIN users u ON u.id = te.user_id
           WHERE te.company_id = ? AND te.archived_at IS NULL AND te.date BETWEEN ? AND ?
           ORDER BY u.name"#,
        company_id,
        format!("{year:04}-01-01"),
        format!("{year:04}-12-31")
    )
    .fetch_all(pool)
    .await?;
    let user_id: Option<i64> = q
        .medewerker
        .parse()
        .ok()
        .filter(|id| users.iter().any(|u| u.id == *id));
    let user_name = user_id
        .and_then(|id| users.iter().find(|u| u.id == id))
        .map(|u| u.name.clone());
    let es = entries(pool, company_id, year, user_id).await?;
    let mut tot = Agg::default();
    es.iter().for_each(|e| tot.add(e));

    let mut kpis = vec![kpi(
        format!("Uren {year}"),
        format::duration(tot.minutes),
        user_name.clone().unwrap_or_else(|| "iedereen".into()),
    )];
    let mut k = kpi(
        "Declarabel",
        report::share(tot.billable, tot.minutes),
        format!(
            "{} van {} uur",
            format::duration(tot.billable),
            format::duration(tot.minutes)
        ),
    );
    if tot.minutes > 0 {
        k.css = "good";
    }
    kpis.push(k);
    kpis.push(kpi(
        "Effectief uurtarief",
        report::per_hour(tot.value, tot.minutes)
            .map(format::amount)
            .unwrap_or_else(|| "–".into()),
        "waarde declarabele uren ÷ alle uren",
    ));
    let mut k = kpi(
        "Nog niet gefactureerd",
        format::amount(tot.unbilled_value),
        format!(
            "{} declarabel, excl. btw",
            format::duration(tot.unbilled_minutes)
        ),
    );
    if tot.unbilled_minutes > 0 {
        k.css = "attention";
    }
    kpis.push(k);

    let cols = |first: &str| {
        vec![
            col(first, false),
            col("Uren", true),
            col("Declarabel", true),
            col("% declarabel", true),
            col("Waarde (excl. btw)", true),
            col("Per uur", true),
            col("Nog niet gefactureerd", true),
        ]
    };
    let line = |label: Val, a: &Agg| {
        vec![
            label,
            Val::Minutes(a.minutes),
            Val::Minutes(a.billable),
            Val::Pct(report::share(a.billable, a.minutes)),
            Val::Cents(a.value),
            report::per_hour(a.value, a.minutes)
                .map(Val::Cents)
                .unwrap_or(Val::Empty),
            if a.unbilled_value != 0 || a.unbilled_minutes != 0 {
                Val::Cents(a.unbilled_value)
            } else {
                Val::Empty
            },
        ]
    };

    let (chart, chart_title, legend, rows);
    if per == "maand" {
        let mut months = [Agg::default(); 12];
        for e in &es {
            if let Some(m) = report::month_of(&e.date) {
                months[m - 1].add(e);
            }
        }
        let cs: Vec<Column> = months
            .iter()
            .enumerate()
            .map(|(i, a)| Column {
                label: report::MONTHS_SHORT[i].into(),
                a: a.billable,
                b: a.minutes - a.billable,
                title: format!(
                    "{} {year}: {} uur, waarvan {} declarabel",
                    super::month_label(i + 1),
                    format::duration(a.minutes),
                    format::duration(a.billable)
                ),
                ..Default::default()
            })
            .collect();
        chart = report::columns_svg(&cs, 60, report::hours_short);
        chart_title = format!("Uren per maand, {year}");
        legend = vec![
            ("bar-a", "Declarabel".to_string()),
            ("bar-b", "Niet declarabel".to_string()),
        ];
        rows = months
            .iter()
            .enumerate()
            .map(|(i, a)| line(Val::Text(super::month_label(i + 1).into()), a))
            .collect::<Vec<_>>();
    } else {
        // key → (label, link, agg)
        let mut by: BTreeMap<String, (Val, Agg)> = BTreeMap::new();
        for e in &es {
            let (key, label) = match per {
                "klant" => match (&e.client, e.client_id) {
                    (Some(n), Some(id)) => {
                        (n.clone(), Val::Link(n.clone(), format!("/klanten/{id}")))
                    }
                    _ => ("~".into(), Val::Text("Zonder klant".into())),
                },
                "taak" => (e.task.clone(), Val::Text(e.task.clone())),
                _ => (e.user.clone(), Val::Text(e.user.clone())),
            };
            by.entry(key).or_insert((label, Agg::default())).1.add(e);
        }
        let mut list: Vec<(Val, Agg)> = by.into_values().collect();
        list.sort_by_key(|b| std::cmp::Reverse(b.1.minutes));
        let top = report::top_n(
            list.iter().map(|(v, a)| (v.show(), a.minutes)).collect(),
            10,
        );
        let hrows: Vec<HRow> = top
            .into_iter()
            .map(|(n, m)| HRow {
                title: format!("{n}: {} uur", format::duration(m)),
                label: n,
                value: m,
            })
            .collect();
        chart = report::rows_svg(&hrows, report::hours_short);
        chart_title = format!(
            "Uren per {}, {year}",
            match per {
                "klant" => "klant",
                "taak" => "taak",
                _ => "medewerker",
            }
        );
        legend = Vec::new();
        rows = list.into_iter().map(|(v, a)| line(v, &a)).collect();
    }

    let first = match per {
        "maand" => "Maand",
        "klant" => "Klant",
        "taak" => "Taak",
        _ => "Medewerker",
    };
    let mut options = vec![("".to_string(), "Iedereen".to_string(), user_id.is_none())];
    options.extend(
        users
            .iter()
            .map(|u| (u.id.to_string(), u.name.clone(), Some(u.id) == user_id)),
    );
    Ok(Report {
        tab: "uren",
        subtitle: "Waar de tijd naartoe gaat en wat een uur oplevert",
        year,
        per,
        views: vec![
            ("maand", "Per maand"),
            ("klant", "Per klant"),
            ("taak", "Per taak"),
            ("medewerker", "Per medewerker"),
        ],
        selects: vec![Select {
            name: "medewerker",
            label: "Medewerker",
            options,
        }],
        query: format!(
            "per={per}&jaar={year}{}",
            user_id.map(|id| format!("&medewerker={id}")).unwrap_or_default()
        ),
        csv_name: format!("rapportage-uren-per-{per}-{year}.csv"),
        kpis,
        chart_title,
        chart_sub: "declarabel = met een tarief, ook € 0".into(),
        legend,
        chart,
        table: Table {
            cols: cols(first),
            rows,
            total: Some(line(Val::Text("Totaal".into()), &tot)),
        },
        notes: vec![
            "Waarde = uren × het tarief dat gold toen de uren werden ingevoerd, excl. btw. Uren zonder tarief zijn niet declarabel.".into(),
        ],
        link: None,
    })
}

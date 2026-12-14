//! Facturen: invoiced excl. btw per maand / kwartaal / jaar / klant.

use std::collections::BTreeMap;

use axum::extract::{Query, State};
use axum::response::Response;

use super::{col, kpi, render, Col, Kpi, Report, ReportPage, Table, Val, Q};
use crate::format;
use crate::invoice::Status;
use crate::modules::companies::CurrentCompany;
use crate::modules::invoices::list::{self, Row};
use crate::report::{self, Column, HRow};
use crate::web::layout::{AuthUser, Page};
use crate::web::{AppResult, AppState};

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

#[derive(Default, Clone, Copy)]
struct Agg {
    invoiced: i64,
    invoices: i64,
    credits: i64,
    open: i64,
    open_count: i64,
}

impl Agg {
    fn add(&mut self, r: &Row) {
        self.invoiced += r.subtotal_cents;
        if r.is_credit() {
            self.credits += 1;
        } else {
            self.invoices += 1;
        }
        let open = r.open_cents();
        if r.status.is_open() && open != 0 {
            self.open += open;
            self.open_count += 1;
        }
    }
}

fn sum<'a>(rows: impl Iterator<Item = &'a Row>) -> Agg {
    let mut a = Agg::default();
    rows.for_each(|r| a.add(r));
    a
}

pub async fn build(pool: &sqlx::SqlitePool, company_id: i64, q: &Q) -> AppResult<Report> {
    let year = q.year();
    let per = q.per(&["maand", "kwartaal", "jaar", "klant"]);
    let compare = q.vergelijk != "0" && matches!(per, "maand" | "kwartaal");
    let all: Vec<Row> = list::rows(pool, company_id, None)
        .await?
        .into_iter()
        .filter(|r| r.number.is_some() && r.status != Status::Concept)
        .collect();
    let in_year = |r: &&Row, y: i32| r.issue_date.as_deref().and_then(report::year_of) == Some(y);
    let this: Vec<&Row> = all.iter().filter(|r| in_year(r, year)).collect();
    let prev: Vec<&Row> = all.iter().filter(|r| in_year(r, year - 1)).collect();
    let tot = sum(this.iter().copied());

    // Same period last year: up to today's day-of-year when looking at the
    // current year, the whole year otherwise.
    let today = format::today();
    let cutoff = (year == today.year())
        .then(|| format!("{:04}-{}", year - 1, &format::iso_date(today)[5..]));
    let prev_to_date: i64 = prev
        .iter()
        .filter(|r| match (&cutoff, &r.issue_date) {
            (Some(c), Some(d)) => d.as_str() <= c.as_str(),
            _ => true,
        })
        .map(|r| r.subtotal_cents)
        .sum();

    let mut kpis: Vec<Kpi> = vec![kpi(
        format!("Gefactureerd {year}"),
        format::amount(tot.invoiced),
        format!(
            "excl. btw · {} facturen{}",
            tot.invoices,
            if tot.credits > 0 {
                format!(", {} creditnota's", tot.credits)
            } else {
                String::new()
            }
        ),
    )];
    let period = if cutoff.is_some() {
        format!("zelfde periode {}", year - 1)
    } else {
        format!("heel {}", year - 1)
    };
    let mut k = match report::change(tot.invoiced, prev_to_date) {
        Some(c) => kpi(
            format!("t.o.v. {}", year - 1),
            c,
            format!("{period}: {}", format::amount(prev_to_date)),
        ),
        None => kpi(
            format!("t.o.v. {}", year - 1),
            "–",
            format!("geen omzet in {period}"),
        ),
    };
    k.css = if prev_to_date > 0 && tot.invoiced >= prev_to_date {
        "good"
    } else {
        ""
    };
    kpis.push(k);
    let mut k = kpi(
        "Nog te ontvangen",
        format::amount(tot.open),
        format!("incl. btw · {} facturen uit {year}", tot.open_count),
    );
    if this
        .iter()
        .any(|r| r.status == Status::Vervallen && r.open_cents() != 0)
    {
        k.css = "alarm";
    } else if tot.open != 0 {
        k.css = "attention";
    }
    kpis.push(k);
    kpis.push(kpi(
        "Gemiddeld per factuur",
        report::div_round(tot.invoiced, tot.invoices)
            .map(format::amount)
            .unwrap_or_else(|| "–".into()),
        "excl. btw",
    ));

    let head = |first: &str| -> Vec<Col> {
        let mut c = vec![col(first, false), col("Gefactureerd", true)];
        if compare {
            c.push(col(&format!("{}", year - 1), true));
        }
        c.extend([
            col("Facturen", true),
            col("Creditnota's", true),
            col("Nog te ontvangen (incl. btw)", true),
            col("Openstaand", true),
        ]);
        c
    };
    let line = |label: Val, a: Agg, p: Option<i64>| -> Vec<Val> {
        let mut v = vec![label, Val::Cents(a.invoiced)];
        if let Some(p) = p {
            v.push(Val::Cents(p));
        }
        v.extend([
            Val::Num(a.invoices),
            if a.credits > 0 {
                Val::Num(a.credits)
            } else {
                Val::Empty
            },
            if a.open != 0 {
                Val::Cents(a.open)
            } else {
                Val::Empty
            },
            if a.open_count > 0 {
                Val::Num(a.open_count)
            } else {
                Val::Empty
            },
        ]);
        v
    };

    let (chart, chart_title, table, legend);
    match per {
        "maand" | "kwartaal" => {
            let monthly = per == "maand";
            let (n, bucket): (usize, fn(&str) -> Option<usize>) = if monthly {
                (12, report::month_of)
            } else {
                (4, report::quarter_of)
            };
            let short = |i: usize| {
                if monthly {
                    report::MONTHS_SHORT[i - 1].to_string()
                } else {
                    format!("Q{i}")
                }
            };
            let long = |i: usize| {
                if monthly {
                    super::month_label(i).to_string()
                } else {
                    format!("Kwartaal {i}")
                }
            };
            let of = |rows: &[&Row], i: usize| {
                sum(rows
                    .iter()
                    .copied()
                    .filter(|r| r.issue_date.as_deref().and_then(bucket) == Some(i)))
            };
            let mut cols = Vec::new();
            let mut rows = Vec::new();
            for i in 1..=n {
                let a = of(&this, i);
                let p = of(&prev, i).invoiced;
                cols.push(Column {
                    label: short(i),
                    a: a.invoiced,
                    prev: compare.then_some(p),
                    title: format!(
                        "{} {year}: {}{}",
                        long(i),
                        format::amount(a.invoiced),
                        if compare {
                            format!(" ({}: {})", year - 1, format::amount(p))
                        } else {
                            String::new()
                        }
                    ),
                    ..Default::default()
                });
                rows.push(line(Val::Text(long(i)), a, compare.then_some(p)));
            }
            chart = report::columns_svg(&cols, 100, report::euros);
            chart_title = format!(
                "Gefactureerd per {}, {year}",
                if per == "maand" { "maand" } else { "kwartaal" }
            );
            let prev_total: i64 = prev.iter().map(|r| r.subtotal_cents).sum();
            table = Table {
                cols: head(if per == "maand" { "Maand" } else { "Kwartaal" }),
                rows,
                total: Some(line(
                    Val::Text("Totaal".into()),
                    tot,
                    compare.then_some(prev_total),
                )),
            };
            legend = if compare {
                vec![
                    ("bar-a", year.to_string()),
                    ("dot-prev", format!("{} (stip)", year - 1)),
                ]
            } else {
                Vec::new()
            };
        }
        "jaar" => {
            let years: Vec<i32> = ((year - 4)..=year).collect();
            let mut cols = Vec::new();
            let mut rows = Vec::new();
            let mut total = Agg::default();
            for y in &years {
                let a = sum(all.iter().filter(|r| in_year(r, *y)));
                total.invoiced += a.invoiced;
                total.invoices += a.invoices;
                total.credits += a.credits;
                total.open += a.open;
                total.open_count += a.open_count;
                cols.push(Column {
                    label: y.to_string(),
                    a: a.invoiced,
                    title: format!("{y}: {}", format::amount(a.invoiced)),
                    ..Default::default()
                });
                rows.push(line(Val::Text(y.to_string()), a, None));
            }
            chart = report::columns_svg(&cols, 100, report::euros);
            chart_title = format!("Gefactureerd per jaar, {}–{year}", year - 4);
            table = Table {
                cols: head("Jaar"),
                rows,
                total: Some(line(Val::Text("Totaal".into()), total, None)),
            };
            legend = Vec::new();
        }
        _ => {
            let mut by: BTreeMap<i64, (String, Agg)> = BTreeMap::new();
            for r in &this {
                by.entry(r.client_id)
                    .or_insert_with(|| (r.client_name.clone(), Agg::default()))
                    .1
                    .add(r);
            }
            let mut list: Vec<(i64, String, Agg)> =
                by.into_iter().map(|(id, (n, a))| (id, n, a)).collect();
            list.sort_by(|a, b| b.2.invoiced.cmp(&a.2.invoiced).then_with(|| a.1.cmp(&b.1)));
            let top = report::top_n(
                list.iter()
                    .map(|(_, n, a)| (n.clone(), a.invoiced))
                    .collect(),
                10,
            );
            let hrows: Vec<HRow> = top
                .into_iter()
                .map(|(n, v)| HRow {
                    title: format!(
                        "{n}: {} ({})",
                        format::amount(v),
                        report::share(v, tot.invoiced)
                    ),
                    label: n,
                    value: v,
                })
                .collect();
            chart = report::rows_svg(&hrows, report::euros);
            chart_title = format!("Gefactureerd per klant, {year}");
            let mut c = head("Klant");
            c.insert(2, col("Aandeel", true));
            let rows = list
                .iter()
                .map(|(id, n, a)| {
                    let mut v = line(Val::Link(n.clone(), format!("/klanten/{id}")), *a, None);
                    v.insert(2, Val::Pct(report::share(a.invoiced, tot.invoiced)));
                    v
                })
                .collect();
            let mut t = line(Val::Text("Totaal".into()), tot, None);
            t.insert(2, Val::Pct(report::share(tot.invoiced, tot.invoiced)));
            table = Table {
                cols: c,
                rows,
                total: Some(t),
            };
            legend = Vec::new();
        }
    }

    Ok(Report {
        tab: "facturen",
        subtitle: "Gefactureerd per klant, maand, kwartaal of jaar",
        year,
        per,
        views: vec![
            ("klant", "Per klant"),
            ("maand", "Per maand"),
            ("kwartaal", "Per kwartaal"),
            ("jaar", "Per jaar"),
        ],
        selects: if matches!(per, "maand" | "kwartaal") {
            vec![super::Select {
                name: "vergelijk",
                label: "Vergelijk",
                options: vec![
                    ("1".into(), format!("met {}", year - 1), compare),
                    ("0".into(), "niet".into(), !compare),
                ],
            }]
        } else {
            Vec::new()
        },
        query: format!(
            "per={per}&jaar={year}{}",
            if compare || !matches!(per, "maand" | "kwartaal") { "" } else { "&vergelijk=0" }
        ),
        csv_name: format!("rapportage-facturen-per-{per}-{year}.csv"),
        kpis,
        chart_sub: if per == "maand" && this.iter().any(|r| r.is_credit()) {
            "excl. btw · creditnota's tellen negatief mee in de maand waarin ze zijn gemaakt".into()
        } else {
            "excl. btw, op factuurdatum".into()
        },
        chart_title,
        legend,
        chart,
        table,
        notes: vec![
            "Alleen definitieve facturen, op factuurdatum. Gefactureerd is excl. btw; nog te ontvangen is incl. btw (wat er nog binnen moet komen).".into(),
        ],
        link: Some(("/facturen".into(), "Naar de factuurlijst".into())),
    })
}

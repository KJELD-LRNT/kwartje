//! Klanten: one row per client for a year: revenue, hours, km and how fast
//! they pay.

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Query, State};
use axum::response::Response;

use super::{col, kpi, render, Col, Report, ReportPage, Table, Val, Q};
use crate::format;
use crate::invoice::Status;
use crate::modules::companies::CurrentCompany;
use crate::modules::invoices::list;
use crate::report::{self, HRow};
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

#[derive(Default)]
struct Line {
    name: String,
    invoiced: i64,
    invoices: i64,
    open: i64,
    minutes: i64,
    km: i64,
    days: Vec<i64>,
}

impl Line {
    fn per_hour(&self) -> Option<i64> {
        if self.invoiced == 0 {
            return None;
        }
        report::per_hour(self.invoiced, self.minutes)
    }
    fn avg_days(&self) -> Option<i64> {
        report::average(&self.days)
    }
}

const SORTS: [&str; 6] = ["omzet", "naam", "uren", "uurtarief", "dagen", "open"];

pub async fn build(pool: &sqlx::SqlitePool, company_id: i64, q: &Q) -> AppResult<Report> {
    let year = q.year();
    let sort = SORTS
        .iter()
        .find(|s| **s == q.sorteer)
        .copied()
        .unwrap_or("omzet");
    let mut by: BTreeMap<i64, Line> = BTreeMap::new();

    // Invoices issued in the year, and when they were paid.
    let last_paid: HashMap<i64, String> = sqlx::query!(
        r#"SELECT p.invoice_id AS "invoice_id!", MAX(p.date) AS "last!: String" FROM payments p
           JOIN invoices i ON i.id = p.invoice_id
           WHERE i.company_id = ? AND p.archived_at IS NULL
           GROUP BY p.invoice_id"#,
        company_id
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| (r.invoice_id, r.last))
    .collect();
    for r in list::rows(pool, company_id, None).await? {
        let Some(issue) = r.issue_date.as_deref() else {
            continue;
        };
        if report::year_of(issue) != Some(year) {
            continue;
        }
        let l = by.entry(r.client_id).or_default();
        l.name.clone_from(&r.client_name);
        l.invoiced += r.subtotal_cents;
        if !r.is_credit() {
            l.invoices += 1;
            if r.status == Status::Betaald {
                if let Some(d) = last_paid
                    .get(&r.id)
                    .and_then(|p| report::days_between(issue, p))
                {
                    l.days.push(d.max(0));
                }
            }
        }
        if r.status.is_open() {
            l.open += r.open_cents();
        }
    }
    for e in super::hours::entries(pool, company_id, year, None).await? {
        if let (Some(id), Some(n)) = (e.client_id, e.client) {
            let l = by.entry(id).or_default();
            l.name = n;
            l.minutes += e.minutes;
        }
    }
    for t in super::km::trips(pool, company_id, year).await? {
        if let (Some(id), Some(n), true) = (t.client_id, t.client, t.business) {
            let l = by.entry(id).or_default();
            l.name = n;
            l.km += t.km;
        }
    }

    let total_invoiced: i64 = by.values().map(|l| l.invoiced).sum();
    let mut list: Vec<(i64, Line)> = by.into_iter().collect();
    list.sort_by(|(_, a), (_, b)| {
        match sort {
            "naam" => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            "uren" => b.minutes.cmp(&a.minutes),
            "uurtarief" => b.per_hour().cmp(&a.per_hour()),
            // Slowest payers first; clients without paid invoices last.
            "dagen" => b.avg_days().cmp(&a.avg_days()),
            "open" => b.open.cmp(&a.open),
            _ => b.invoiced.cmp(&a.invoiced),
        }
        .then_with(|| a.name.cmp(&b.name))
    });

    // Key figures.
    let with_revenue = list.iter().filter(|(_, l)| l.invoiced > 0).count();
    let mut ranked: Vec<&Line> = list.iter().map(|(_, l)| l).collect();
    ranked.sort_by_key(|l| std::cmp::Reverse(l.invoiced));
    let top3: i64 = ranked.iter().take(3).map(|l| l.invoiced.max(0)).sum();
    let all_days: Vec<i64> = list
        .iter()
        .flat_map(|(_, l)| l.days.iter().copied())
        .collect();
    let mut kpis = vec![kpi(
        format!("Klanten {year}"),
        with_revenue.to_string(),
        format!("met omzet · {} in totaal actief", list.len()),
    )];
    kpis.push(match ranked.first().filter(|l| l.invoiced > 0) {
        Some(l) => kpi(
            "Grootste klant",
            report::share(l.invoiced, total_invoiced),
            l.name.clone(),
        ),
        None => kpi("Grootste klant", "–", "nog geen omzet"),
    });
    let mut k = kpi(
        "Top 3",
        report::share(top3, total_invoiced),
        "van de omzet (excl. btw)",
    );
    if total_invoiced > 0 && top3 * 100 >= total_invoiced * 80 {
        k.css = "attention";
    }
    kpis.push(k);
    kpis.push(kpi(
        "Betaald na",
        report::average(&all_days)
            .map(|d| format!("{d} dagen"))
            .unwrap_or_else(|| "–".into()),
        format!("gemiddeld, {} betaalde facturen", all_days.len()),
    ));

    let hrows: Vec<HRow> = report::top_n(
        list.iter()
            .filter(|(_, l)| l.invoiced != 0)
            .map(|(_, l)| (l.name.clone(), l.invoiced))
            .collect(),
        5,
    )
    .into_iter()
    .map(|(n, v)| HRow {
        title: format!(
            "{n}: {} ({})",
            format::amount(v),
            report::share(v, total_invoiced)
        ),
        label: n,
        value: v,
    })
    .collect();

    let sortable = |name: &str, key: &str, num: bool| -> Col {
        let mut c = col(name, num);
        c.href = Some(format!("/rapportage/klanten?jaar={year}&sorteer={key}"));
        c.current = key == sort;
        c
    };
    let cols = vec![
        sortable("Klant", "naam", false),
        sortable("Gefactureerd", "omzet", true),
        col("Aandeel", true),
        col("Facturen", true),
        sortable("Uren", "uren", true),
        sortable("Per uur", "uurtarief", true),
        col("Km", true),
        sortable("Betaald na", "dagen", true),
        sortable("Te ontvangen", "open", true),
    ];
    let line = |label: Val, l: &Line| {
        vec![
            label,
            Val::Cents(l.invoiced),
            Val::Pct(report::share(l.invoiced, total_invoiced)),
            if l.invoices > 0 {
                Val::Num(l.invoices)
            } else {
                Val::Empty
            },
            if l.minutes > 0 {
                Val::Minutes(l.minutes)
            } else {
                Val::Empty
            },
            l.per_hour().map(Val::Cents).unwrap_or(Val::Empty),
            if l.km > 0 { Val::Num(l.km) } else { Val::Empty },
            Val::Days(l.avg_days()),
            if l.open != 0 {
                Val::Cents(l.open)
            } else {
                Val::Empty
            },
        ]
    };
    let mut total = Line {
        name: "Totaal".into(),
        days: all_days,
        ..Default::default()
    };
    for (_, l) in &list {
        total.invoiced += l.invoiced;
        total.invoices += l.invoices;
        total.open += l.open;
        total.minutes += l.minutes;
        total.km += l.km;
    }
    let rows = list
        .iter()
        .map(|(id, l)| line(Val::Link(l.name.clone(), format!("/klanten/{id}")), l))
        .collect();

    Ok(Report {
        tab: "klanten",
        subtitle: "Per klant: omzet, uren, kilometers en betaalgedrag",
        year,
        per: "",
        views: Vec::new(),
        selects: Vec::new(),
        query: format!("jaar={year}&sorteer={sort}"),
        csv_name: format!("rapportage-klanten-{year}.csv"),
        kpis,
        chart_title: format!("Grootste klanten op omzet, {year}"),
        chart_sub: "excl. btw".into(),
        legend: Vec::new(),
        chart: report::rows_svg(&hrows, report::euros),
        table: Table {
            cols,
            rows,
            total: Some(line(Val::Text("Totaal".into()), &total)),
        },
        notes: vec![
            "Per uur = gefactureerd (excl. btw) ÷ alle uren voor die klant in het jaar. Te ontvangen is incl. btw. Betaald na = gemiddeld aantal dagen van factuurdatum tot de laatste betaling, alleen volledig betaalde facturen.".into(),
        ],
        link: None,
    })
}

//! Rapportage: read-only reports per company. Every report has the same
//! shape (filters, key figures, one SVG chart, a table) and the table can be
//! downloaded as CSV with exactly the same rows.

mod clients;
pub mod hours;
mod invoices;
mod km;

use askama::Template;
use askama_web::WebTemplate;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::web::layout::Layout;
use crate::web::{AppError, AppResult, AppState};
use crate::{export, format};

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/rapportage",
            get(|| async { Redirect::to("/rapportage/facturen") }),
        )
        .route("/rapportage/facturen", get(invoices::page))
        .route("/rapportage/facturen.csv", get(invoices::csv))
        .route("/rapportage/uren", get(hours::page))
        .route("/rapportage/uren.csv", get(hours::csv))
        .route("/rapportage/kilometers", get(km::page))
        .route("/rapportage/kilometers.csv", get(km::csv))
        .route("/rapportage/klanten", get(clients::page))
        .route("/rapportage/klanten.csv", get(clients::csv))
}

/// Query parameters shared by all reports (each uses what it needs).
#[derive(Deserialize, Default, Clone)]
pub struct Q {
    #[serde(default)]
    pub per: String,
    pub jaar: Option<i32>,
    #[serde(default)]
    pub vergelijk: String,
    #[serde(default)]
    pub medewerker: String,
    #[serde(default)]
    pub sorteer: String,
}

impl Q {
    pub fn year(&self) -> i32 {
        self.jaar
            .filter(|y| (2000..=2100).contains(y))
            .unwrap_or_else(|| format::today().year())
    }
    /// `per` if it is one of `allowed`, else the first.
    pub fn per<'a>(&self, allowed: &[&'a str]) -> &'a str {
        allowed
            .iter()
            .find(|p| **p == self.per)
            .copied()
            .unwrap_or(allowed[0])
    }
}

/// A table cell; displayed formatted, exported to CSV as a plain value.
pub enum Val {
    Text(String),
    Link(String, String),
    Cents(i64),
    Minutes(i64),
    Num(i64),
    Pct(String),
    Days(Option<i64>),
    Empty,
}

impl Val {
    pub fn is_num(&self) -> bool {
        !matches!(self, Val::Text(_) | Val::Link(..))
    }
    pub fn href(&self) -> Option<&str> {
        match self {
            Val::Link(_, h) => Some(h),
            _ => None,
        }
    }
    pub fn muted(&self) -> bool {
        matches!(
            self,
            Val::Empty | Val::Days(None) | Val::Cents(0) | Val::Minutes(0) | Val::Num(0)
        )
    }
    pub fn show(&self) -> String {
        match self {
            Val::Text(t) | Val::Link(t, _) => t.clone(),
            Val::Cents(c) => format::amount(*c),
            Val::Minutes(m) => format::duration(*m),
            Val::Num(n) => crate::report::num(*n),
            Val::Pct(p) => p.clone(),
            Val::Days(Some(d)) => d.to_string(),
            Val::Days(None) | Val::Empty => "–".into(),
        }
    }
    fn csv(&self) -> String {
        match self {
            Val::Text(t) | Val::Link(t, _) => export::spreadsheet_text(t).into_owned(),
            Val::Cents(c) => format::decimal(*c),
            Val::Minutes(m) => export::hours_decimal(*m),
            Val::Num(n) => n.to_string(),
            Val::Pct(p) => p.trim_end_matches('%').replace('–', ""),
            Val::Days(Some(d)) => d.to_string(),
            Val::Days(None) | Val::Empty => String::new(),
        }
    }
}

pub struct Col {
    pub name: String,
    pub num: bool,
    /// Sort link, when the column is sortable.
    pub href: Option<String>,
    pub current: bool,
}

pub fn col(name: &str, num: bool) -> Col {
    Col {
        name: name.into(),
        num,
        href: None,
        current: false,
    }
}

pub struct Table {
    pub cols: Vec<Col>,
    pub rows: Vec<Vec<Val>>,
    pub total: Option<Vec<Val>>,
}

pub struct Kpi {
    pub label: String,
    pub value: String,
    pub note: String,
    /// `good`, `attention`, `alarm` or empty.
    pub css: &'static str,
}

pub fn kpi(label: impl Into<String>, value: impl Into<String>, note: impl Into<String>) -> Kpi {
    Kpi {
        label: label.into(),
        value: value.into(),
        note: note.into(),
        css: "",
    }
}

pub struct Select {
    pub name: &'static str,
    pub label: &'static str,
    /// (value, label, selected)
    pub options: Vec<(String, String, bool)>,
}

/// Everything a report page shows, apart from the layout.
pub struct Report {
    pub tab: &'static str,
    pub subtitle: &'static str,
    pub year: i32,
    pub per: &'static str,
    /// (per value, label)
    pub views: Vec<(&'static str, &'static str)>,
    pub selects: Vec<Select>,
    /// Query string (without `?`) that reproduces this view, for the CSV link.
    pub query: String,
    pub csv_name: String,
    pub kpis: Vec<Kpi>,
    pub chart_title: String,
    pub chart_sub: String,
    /// (css class, label)
    pub legend: Vec<(&'static str, String)>,
    pub chart: String,
    pub table: Table,
    pub notes: Vec<String>,
    /// (href, text)
    pub link: Option<(String, String)>,
}

impl Report {
    pub fn view_href(&self, per: &str) -> String {
        format!("/rapportage/{}?per={per}&jaar={}", self.tab, self.year)
    }
}

pub const TABS: [(&str, &str); 4] = [
    ("facturen", "Facturen"),
    ("uren", "Uren"),
    ("kilometers", "Kilometers"),
    ("klanten", "Klanten"),
];

#[derive(Template, WebTemplate)]
#[template(path = "report/page.html")]
pub struct ReportPage {
    pub l: Layout,
    pub r: Report,
    pub years: Vec<i32>,
    pub tabs: [(&'static str, &'static str); 4],
}

pub async fn render(
    pool: &SqlitePool,
    l: Layout,
    company_id: i64,
    r: Report,
) -> AppResult<ReportPage> {
    let mut years = years_with_data(pool, company_id).await?;
    for y in [format::today().year(), r.year] {
        if !years.contains(&y) {
            years.push(y);
        }
    }
    years.sort_unstable_by(|a, b| b.cmp(a));
    Ok(ReportPage {
        l,
        r,
        years,
        tabs: TABS,
    })
}

/// Years with invoices, hours or trips for this company.
async fn years_with_data(pool: &SqlitePool, company_id: i64) -> AppResult<Vec<i32>> {
    let ys = sqlx::query_scalar!(
        r#"SELECT DISTINCT CAST(substr(d, 1, 4) AS INTEGER) AS "y!: i64" FROM (
             SELECT issue_date AS d FROM invoices WHERE company_id = ? AND issue_date IS NOT NULL
             UNION SELECT date FROM time_entries WHERE company_id = ? AND archived_at IS NULL
             UNION SELECT date FROM mileage_entries WHERE company_id = ? AND archived_at IS NULL)"#,
        company_id,
        company_id,
        company_id
    )
    .fetch_all(pool)
    .await?;
    Ok(ys
        .into_iter()
        .filter_map(|y| i32::try_from(y).ok())
        .filter(|y| (2000..=2100).contains(y))
        .collect())
}

/// The report's table as a CSV download (`;`, BOM, Dutch headers).
pub fn csv_response(r: &Report) -> AppResult<Response> {
    csv_download(
        &r.csv_name,
        r.table.cols.iter().map(|c| c.name.clone()).collect(),
        r.table
            .rows
            .iter()
            .chain(r.table.total.iter())
            .map(|row| row.iter().map(Val::csv).collect())
            .collect(),
    )
}

/// A CSV download in the app's one format: UTF-8 with BOM, `;` between
/// fields, CRLF line ends (opens straight in Dutch Excel). Values must
/// already be CSV-ready (see `Val::csv`, `export::spreadsheet_text`).
pub fn csv_download(
    name: &str,
    header: Vec<String>,
    rows: Vec<Vec<String>>,
) -> AppResult<Response> {
    let csv_err = |e: csv::Error| AppError::Internal(e.into());
    let mut buf: Vec<u8> = "\u{feff}".as_bytes().to_vec();
    {
        let mut w = csv::WriterBuilder::new()
            .delimiter(b';')
            .terminator(csv::Terminator::CRLF)
            .from_writer(&mut buf);
        w.write_record(&header).map_err(csv_err)?;
        for row in &rows {
            w.write_record(row).map_err(csv_err)?;
        }
        w.flush().map_err(|e| AppError::Internal(e.into()))?;
    }
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/csv; charset=utf-8".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        buf,
    )
        .into_response())
}

/// Month labels `Januari` … for tables.
pub fn month_label(m: usize) -> &'static str {
    const NAMES: [&str; 12] = [
        "Januari",
        "Februari",
        "Maart",
        "April",
        "Mei",
        "Juni",
        "Juli",
        "Augustus",
        "September",
        "Oktober",
        "November",
        "December",
    ];
    NAMES[(m.clamp(1, 12)) - 1]
}

/// `Overflow` from money helpers as an internal error.
pub fn overflow(_: crate::money::Overflow) -> AppError {
    AppError::Internal(anyhow::anyhow!("bedrag te groot"))
}

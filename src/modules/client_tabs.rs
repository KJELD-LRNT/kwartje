//! Klant › Ritten (with CSV), Facturen and Tarieven & projecten. The
//! Overzicht tab is `clients::show_page`, Uren is `client_hours`.

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::get;
use axum::Router;

use super::client_hours::{period, slug, Q};
use super::clients::{self, Client};
use super::companies::CurrentCompany;
use super::projects::{self, Project};
use super::tariffs;
use super::trips::{self, TripRow};
use crate::export;
use crate::format;
use crate::web::filters;
use crate::web::layout::{AuthUser, Layout, Page};
use crate::web::picker::Picker;
use crate::web::{AppResult, AppState};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/klanten/{id}/ritten", get(trips_page))
        .route("/klanten/{id}/ritten.csv", get(trips_csv))
        .route("/klanten/{id}/facturen", get(invoices_page))
        .route("/klanten/{id}/tarieven", get(settings_page))
}

async fn client(st: &AppState, company_id: i64, id: i64) -> AppResult<Client> {
    let mut conn = st.pool.acquire().await?;
    clients::get(&mut conn, company_id, id).await
}

// ---------- Ritten ----------

#[derive(Template, WebTemplate)]
#[template(path = "clients/trips.html")]
pub struct TripsPage {
    l: Layout,
    c: Client,
    tab: &'static str,
    pp: Picker,
    rows: Vec<TripRow>,
    total_km: i64,
    charged_km: i64,
    amount_cents: i64,
    csv_href: String,
}

async fn trips_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
    Query(q): Query<Q>,
) -> AppResult<TripsPage> {
    let c = client(&st, company.id, id).await?;
    let p = period(&q)?;
    let today = format::today();
    let (from, to) = p.iso_range(today);
    let rows = trips::rows_for_client(&st.pool, company.id, id, &from, &to).await?;
    Ok(TripsPage {
        total_km: rows.iter().map(|t| t.km).sum(),
        charged_km: rows
            .iter()
            .filter(|t| t.price_cents.is_some())
            .map(|t| t.km)
            .sum(),
        amount_cents: rows.iter().map(|t| t.amount_cents()).sum(),
        csv_href: format!("/klanten/{id}/ritten.csv?{}", p.query()),
        pp: Picker::new(&format!("/klanten/{id}/ritten"), vec![], p, today),
        rows,
        tab: "ritten",
        c,
        l,
    })
}

async fn trips_csv(
    State(st): State<AppState>,
    _user: AuthUser,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
    Query(q): Query<Q>,
) -> AppResult<Response> {
    let c = client(&st, company.id, id).await?;
    let p = period(&q)?;
    let (from, to) = p.iso_range(format::today());
    let rows = trips::rows_for_client(&st.pool, company.id, id, &from, &to).await?;
    let text = |s: &str| export::spreadsheet_text(s).into_owned();
    let header = [
        "Datum",
        "Medewerker",
        "Voertuig",
        "Kenteken",
        "Van",
        "Naar",
        "Doel",
        "Km",
        "Zakelijk",
        "Tarief",
        "Prijs per km",
        "Bedrag excl. btw",
        "Gefactureerd",
    ]
    .map(String::from)
    .to_vec();
    let yes_no = |b: bool| if b { "ja" } else { "nee" }.to_string();
    let rows = rows
        .iter()
        .rev() // oldest first in a spreadsheet
        .map(|t| {
            vec![
                format::parse_iso_date(&t.date)
                    .map(format::date)
                    .unwrap_or_else(|| t.date.clone()),
                text(&t.user_name),
                text(&t.vehicle_name),
                text(&t.plate),
                text(&t.from_address),
                text(&t.to_address),
                text(&t.purpose),
                t.km.to_string(),
                yes_no(t.business),
                text(t.tariff_name.as_deref().unwrap_or("")),
                t.price_cents.map(format::decimal).unwrap_or_default(),
                if t.price_cents.is_some() {
                    format::decimal(t.amount_cents())
                } else {
                    String::new()
                },
                yes_no(t.invoice_line_id.is_some()),
            ]
        })
        .collect();
    super::reports::csv_download(
        &format!("ritten-{}-{from}-{to}.csv", slug(&c.name)),
        header,
        rows,
    )
}

// ---------- Facturen ----------

#[derive(Template, WebTemplate)]
#[template(path = "clients/invoices.html")]
pub struct InvoicesPage {
    l: Layout,
    c: Client,
    tab: &'static str,
    invoices: Vec<super::invoices::list::Row>,
    documents: Vec<super::documents::Document>,
}

async fn invoices_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
) -> AppResult<InvoicesPage> {
    let c = client(&st, company.id, id).await?;
    Ok(InvoicesPage {
        invoices: super::invoices::list::rows(&st.pool, company.id, Some(id)).await?,
        documents: super::documents::list(
            &st.pool,
            company.id,
            &super::documents::ListFilter {
                client_id: Some(id),
                ..Default::default()
            },
        )
        .await?,
        tab: "facturen",
        c,
        l,
    })
}

// ---------- Tarieven & projecten ----------

#[derive(Template, WebTemplate)]
#[template(path = "clients/settings.html")]
pub struct SettingsPage {
    l: Layout,
    c: Client,
    tab: &'static str,
    projects: Vec<Project>,
    tariffs: Vec<tariffs::TariffRow>,
}

async fn settings_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
) -> AppResult<SettingsPage> {
    let c = client(&st, company.id, id).await?;
    Ok(SettingsPage {
        projects: projects::list_for_client(&st.pool, company.id, id, true).await?,
        // The hourly rate itself is on the Overzicht tab; list the others.
        tariffs: tariffs::list_for_client(&st.pool, company.id, id)
            .await?
            .into_iter()
            .filter(|t| !(t.is_default && t.unit == "hour"))
            .collect(),
        tab: "tarieven",
        c,
        l,
    })
}

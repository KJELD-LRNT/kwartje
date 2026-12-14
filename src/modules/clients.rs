//! Clients (per company): list with search, create/edit/archive, client page.

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{self, post};
use axum::{Form, Router};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use tower_sessions::Session;

use super::companies::{CurrentCompany, VAT_CHOICES};
use super::tariffs::{self, RateForm, Tariff};
use crate::web::error::redirect;
use crate::web::filters;
use crate::web::form::{self, Errors};
use crate::web::layout::{AuthUser, Layout, Page};
use crate::web::{flash, AppError, AppResult, AppState};
use crate::{audit, db, format, validate};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Client {
    pub id: i64,
    pub company_id: i64,
    pub name: String,
    pub contact_name: String,
    pub email: String,
    pub phone: String,
    pub street: String,
    pub postal_code: String,
    pub city: String,
    pub kvk: String,
    pub btw_id: String,
    pub notes: String,
    /// Prefix of this client's invoice and quote numbers (VH → VH-2026-0041).
    pub invoice_prefix: Option<String>,
    pub archived_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub created_by: Option<i64>,
}

/// `id` + name, for `<select>`s.
#[derive(Debug, Clone)]
pub struct ClientOption {
    pub id: i64,
    pub name: String,
}

// ---------- queries (always scoped by company) ----------

pub async fn options(pool: &SqlitePool, company_id: i64) -> AppResult<Vec<ClientOption>> {
    Ok(sqlx::query_as!(
        ClientOption,
        r#"SELECT id AS "id!", name FROM clients
           WHERE company_id = ? AND archived_at IS NULL
           ORDER BY name COLLATE NOCASE"#,
        company_id
    )
    .fetch_all(pool)
    .await?)
}

pub async fn list(
    pool: &SqlitePool,
    company_id: i64,
    q: &str,
    include_archived: bool,
) -> AppResult<Vec<Client>> {
    let pattern = format!("%{}%", q.trim());
    Ok(sqlx::query_as!(
        Client,
        r#"SELECT id AS "id!", company_id, name, contact_name, email, phone, street, postal_code,
                  city, kvk, btw_id, notes, invoice_prefix, archived_at, created_at, updated_at, created_by
           FROM clients
           WHERE company_id = ?
             AND (? OR archived_at IS NULL)
             AND (name LIKE ? OR contact_name LIKE ? OR email LIKE ? OR city LIKE ?)
           ORDER BY archived_at IS NOT NULL, name COLLATE NOCASE"#,
        company_id,
        include_archived,
        pattern,
        pattern,
        pattern,
        pattern
    )
    .fetch_all(pool)
    .await?)
}

/// A client of this company, or 404.
pub async fn get(conn: &mut SqliteConnection, company_id: i64, id: i64) -> AppResult<Client> {
    sqlx::query_as!(
        Client,
        r#"SELECT id AS "id!", company_id, name, contact_name, email, phone, street, postal_code,
                  city, kvk, btw_id, notes, invoice_prefix, archived_at, created_at, updated_at, created_by
           FROM clients WHERE id = ? AND company_id = ?"#,
        id,
        company_id
    )
    .fetch_optional(conn)
    .await?
    .ok_or(AppError::NotFound)
}

/// An active client of this company (for use in a new record), or a Dutch error.
pub async fn get_active(
    conn: &mut SqliteConnection,
    company_id: i64,
    id: i64,
) -> AppResult<Client> {
    let c = get(conn, company_id, id).await?;
    if c.archived_at.is_some() {
        return Err(AppError::BadRequest(format!(
            "Klant {} is gearchiveerd.",
            c.name
        )));
    }
    Ok(c)
}

#[derive(Debug, Clone, Default)]
pub struct ClientData {
    pub name: String,
    pub contact_name: String,
    pub email: String,
    pub phone: String,
    pub street: String,
    pub postal_code: String,
    pub city: String,
    pub kvk: String,
    pub btw_id: String,
    pub notes: String,
    pub invoice_prefix: Option<String>,
}

pub async fn insert(
    pool: &SqlitePool,
    company_id: i64,
    d: &ClientData,
    by: Option<i64>,
) -> AppResult<i64> {
    let now = db::now();
    let mut tx = pool.begin().await?;
    let id = sqlx::query!(
        "INSERT INTO clients (company_id, name, contact_name, email, phone, street, postal_code,
                              city, kvk, btw_id, notes, invoice_prefix, created_at, updated_at, created_by)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        company_id,
        d.name,
        d.contact_name,
        d.email,
        d.phone,
        d.street,
        d.postal_code,
        d.city,
        d.kvk,
        d.btw_id,
        d.notes,
        d.invoice_prefix,
        now,
        now,
        by
    )
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    let row = get(&mut tx, company_id, id).await?;
    audit::record_insert(&mut tx, by, "clients", id, &row).await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn update(
    pool: &SqlitePool,
    company_id: i64,
    id: i64,
    d: &ClientData,
    by: i64,
) -> AppResult<()> {
    let now = db::now();
    let mut tx = pool.begin().await?;
    let old = get(&mut tx, company_id, id).await?;
    sqlx::query!(
        "UPDATE clients SET name = ?, contact_name = ?, email = ?, phone = ?, street = ?,
                postal_code = ?, city = ?, kvk = ?, btw_id = ?, notes = ?, invoice_prefix = ?,
                updated_at = ?
         WHERE id = ? AND company_id = ?",
        d.name,
        d.contact_name,
        d.email,
        d.phone,
        d.street,
        d.postal_code,
        d.city,
        d.kvk,
        d.btw_id,
        d.notes,
        d.invoice_prefix,
        now,
        id,
        company_id
    )
    .execute(&mut *tx)
    .await?;
    let new = get(&mut tx, company_id, id).await?;
    audit::record_update(&mut tx, Some(by), "clients", id, &old, &new).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn set_archived(
    pool: &SqlitePool,
    company_id: i64,
    id: i64,
    archived: bool,
    by: i64,
) -> AppResult<()> {
    let now = db::now();
    let mut tx = pool.begin().await?;
    let old = get(&mut tx, company_id, id).await?;
    if old.archived_at.is_some() == archived {
        return Ok(());
    }
    let archived_at = archived.then(|| now.clone());
    sqlx::query!(
        "UPDATE clients SET archived_at = ?, updated_at = ? WHERE id = ? AND company_id = ?",
        archived_at,
        now,
        id,
        company_id
    )
    .execute(&mut *tx)
    .await?;
    audit::record_archive(
        &mut tx,
        Some(by),
        "clients",
        id,
        old.archived_at.as_deref(),
        archived_at.as_deref(),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------- form ----------

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ClientForm {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub contact_name: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub street: String,
    #[serde(default)]
    pub postal_code: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub kvk: String,
    #[serde(default)]
    pub btw_id: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub invoice_prefix: String,
    /// The client's hourly rate (`rate`, `rate_vat_bp`, `rate_from`).
    #[serde(flatten)]
    pub rate: RateForm,
}

impl ClientForm {
    fn from_client(c: &Client) -> Self {
        ClientForm {
            name: c.name.clone(),
            contact_name: c.contact_name.clone(),
            email: c.email.clone(),
            phone: c.phone.clone(),
            street: c.street.clone(),
            postal_code: c.postal_code.clone(),
            city: c.city.clone(),
            kvk: c.kvk.clone(),
            btw_id: c.btw_id.clone(),
            notes: c.notes.clone(),
            invoice_prefix: c.invoice_prefix.clone().unwrap_or_default(),
            rate: RateForm::default(),
        }
    }
}

pub fn validate_form(f: &ClientForm) -> Result<ClientData, Errors> {
    let mut e = Errors::new();
    let mut d = ClientData {
        name: f.name.trim().to_string(),
        contact_name: f.contact_name.trim().to_string(),
        phone: f.phone.trim().to_string(),
        street: f.street.trim().to_string(),
        city: f.city.trim().to_string(),
        notes: f.notes.trim().to_string(),
        ..Default::default()
    };
    if d.name.is_empty() {
        e.insert("name", "Naam is verplicht.".into());
    } else if d.name.chars().count() > 200 {
        e.insert("name", "Naam is te lang (max. 200 tekens).".into());
    }
    if d.notes.chars().count() > 10_000 {
        e.insert(
            "notes",
            "Notities zijn te lang (max. 10.000 tekens).".into(),
        );
    }
    let mut optional = |key: &'static str,
                        raw: &str,
                        check: fn(&str) -> Result<String, &'static str>,
                        out: &mut String| {
        if !raw.trim().is_empty() {
            match check(raw) {
                Ok(v) => *out = v,
                Err(msg) => {
                    e.insert(key, msg.into());
                }
            }
        }
    };
    optional("email", &f.email, validate::email, &mut d.email);
    optional(
        "postal_code",
        &f.postal_code,
        validate::postal_code,
        &mut d.postal_code,
    );
    optional("kvk", &f.kvk, validate::kvk, &mut d.kvk);
    optional("btw_id", &f.btw_id, validate::btw_id, &mut d.btw_id);
    let prefix = f.invoice_prefix.trim().to_uppercase();
    if !prefix.is_empty() {
        if prefix.len() > 10
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            e.insert(
                "invoice_prefix",
                "Factuurprefix: 1 tot 10 hoofdletters of cijfers, bijvoorbeeld VH.".into(),
            );
        } else {
            d.invoice_prefix = Some(prefix);
        }
    }
    if e.is_empty() {
        Ok(d)
    } else {
        Err(e)
    }
}

/// The other client of this company that already uses `prefix`, if any.
pub async fn prefix_owner(
    pool: &SqlitePool,
    company_id: i64,
    prefix: &str,
    except_id: Option<i64>,
) -> AppResult<Option<String>> {
    Ok(sqlx::query_scalar!(
        "SELECT name FROM clients WHERE company_id = ? AND invoice_prefix = ? AND id IS NOT ?",
        company_id,
        prefix,
        except_id
    )
    .fetch_optional(pool)
    .await?)
}

async fn check_prefix(
    pool: &SqlitePool,
    company_id: i64,
    d: &ClientData,
    except_id: Option<i64>,
) -> AppResult<Result<(), Errors>> {
    if let Some(p) = &d.invoice_prefix {
        if let Some(other) = prefix_owner(pool, company_id, p, except_id).await? {
            let mut e = Errors::new();
            e.insert(
                "invoice_prefix",
                format!("Prefix {p} wordt al gebruikt door klant {other}."),
            );
            return Ok(Err(e));
        }
    }
    Ok(Ok(()))
}

// ---------- handlers ----------

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/klanten", routing::get(list_page).post(create))
        .route("/klanten/nieuw", routing::get(new_page))
        .route("/klanten/{id}", routing::get(show_page))
        .route("/klanten/{id}/bewerken", routing::get(edit_page).post(save))
        .route("/klanten/{id}/archiveren", post(archive))
        .route("/klanten/{id}/terugzetten", post(unarchive))
}

#[derive(Template, WebTemplate)]
#[template(path = "clients/list.html")]
struct ListPage {
    l: Layout,
    clients: Vec<Client>,
    q: String,
    show_archived: bool,
}

#[derive(Template, WebTemplate)]
#[template(path = "clients/form.html")]
struct FormPage {
    l: Layout,
    client: Option<Client>,
    f: ClientForm,
    errors: Errors,
    /// The company's default hourly rate, for the hint under the rate field.
    company_rate: Option<Tariff>,
    /// The client had a rate when the form was opened (shows "Geldt vanaf").
    has_rate: bool,
    vat_choices: Vec<(String, String)>,
}

impl FormPage {
    async fn new(
        pool: &SqlitePool,
        company_id: i64,
        l: Layout,
        client: Option<Client>,
        f: ClientForm,
        errors: Errors,
    ) -> AppResult<Self> {
        let mut conn = pool.acquire().await?;
        let today = format::iso_date(format::today());
        let has_rate = match &client {
            Some(c) => tariffs::default_hour(&mut conn, company_id, Some(c.id), &today)
                .await?
                .is_some(),
            None => false,
        };
        Ok(FormPage {
            company_rate: tariffs::default_hour(&mut conn, company_id, None, &today).await?,
            has_rate,
            vat_choices: VAT_CHOICES
                .iter()
                .map(|bp| (bp.to_string(), format::vat_pct(*bp)))
                .collect(),
            l,
            client,
            f,
            errors,
        })
    }

    fn err(&self, field: &str) -> &str {
        form::err(&self.errors, field)
    }

    async fn invalid(self) -> AppResult<Response> {
        Ok((StatusCode::UNPROCESSABLE_ENTITY, self).into_response())
    }
}

/// Client fields plus the hourly rate, with all errors together.
type Valid = (ClientData, Option<(i64, i64)>, time::Date);

fn validate_with_rate(f: &ClientForm) -> Result<Valid, Errors> {
    let mut rate_errors = Errors::new();
    let (rate, from) = tariffs::validate_rate(&f.rate, &mut rate_errors);
    match validate_form(f) {
        Ok(d) if rate_errors.is_empty() => Ok((d, rate, from)),
        Ok(_) => Err(rate_errors),
        Err(mut e) => {
            e.extend(rate_errors);
            Err(e)
        }
    }
}

/// Save the hourly rate after the client itself; a refusal (a price change
/// already planned) becomes an error flash, the client stays saved.
async fn save_rate(
    st: &AppState,
    session: &Session,
    company_id: i64,
    client_id: i64,
    rate: Option<(i64, i64)>,
    from: time::Date,
    by: i64,
) -> AppResult<()> {
    match tariffs::set_hourly_rate(&st.pool, company_id, Some(client_id), rate, from, by).await {
        Ok(()) => Ok(()),
        Err(AppError::BadRequest(msg)) => {
            flash::error(session, &msg).await?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "clients/show.html")]
struct ShowPage {
    l: Layout,
    c: Client,
    tab: &'static str,
    /// Active projects with their hours so far.
    projects: Vec<super::projects::ProjectSummary>,
    /// The client's own hourly rate, else the company default.
    rate: Option<Tariff>,
    company_rate: Option<Tariff>,
    /// Not invoiced yet (all time): hours and charged km.
    unbilled_minutes: i64,
    unbilled_hours_cents: i64,
    unbilled_km: i64,
    unbilled_km_cents: i64,
    /// The year shown in the year overview.
    year: i32,
    year_minutes: i64,
    year_billable_minutes: i64,
    year_value_cents: i64,
    chart: String,
}

impl ShowPage {
    fn unbilled_cents(&self) -> i64 {
        self.unbilled_hours_cents + self.unbilled_km_cents
    }
}

#[derive(Deserialize)]
struct ShowQuery {
    jaar: Option<i32>,
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    archief: Option<String>,
}

async fn list_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Query(q): Query<ListQuery>,
) -> AppResult<ListPage> {
    let show_archived = q.archief.is_some();
    Ok(ListPage {
        l,
        clients: list(&st.pool, company.id, &q.q, show_archived).await?,
        q: q.q.trim().to_string(),
        show_archived,
    })
}

async fn new_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
) -> AppResult<FormPage> {
    let f = ClientForm {
        rate: RateForm::from_current(None, company.default_vat_bp),
        ..Default::default()
    };
    FormPage::new(&st.pool, company.id, l, None, f, Errors::new()).await
}

async fn create(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Form(f): Form<ClientForm>,
) -> AppResult<Response> {
    let (d, rate, from) = match validate_with_rate(&f) {
        Ok(v) => v,
        Err(errors) => {
            return FormPage::new(&st.pool, company.id, l, None, f, errors)
                .await?
                .invalid()
                .await
        }
    };
    if let Err(errors) = check_prefix(&st.pool, company.id, &d, None).await? {
        return FormPage::new(&st.pool, company.id, l, None, f, errors)
            .await?
            .invalid()
            .await;
    }
    let id = insert(&st.pool, company.id, &d, Some(user.id)).await?;
    save_rate(&st, &session, company.id, id, rate, from, user.id).await?;
    flash::ok(&session, &format!("Klant {} aangemaakt.", d.name)).await?;
    Ok(redirect(&format!("/klanten/{id}")))
}

async fn show_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
    Query(q): Query<ShowQuery>,
) -> AppResult<ShowPage> {
    let today = format::today();
    let (c, rate, company_rate) = {
        let mut conn = st.pool.acquire().await?;
        let today = format::iso_date(today);
        let c = get(&mut conn, company.id, id).await?;
        let rate = tariffs::default_hour(&mut conn, company.id, Some(id), &today).await?;
        let company_rate = tariffs::default_hour(&mut conn, company.id, None, &today).await?;
        (c, rate, company_rate)
    };
    let groups = super::unbilled::groups(&st.pool, company.id, Some(id), None, None).await?;
    let year = q
        .jaar
        .filter(|y| (2000..=2100).contains(y))
        .unwrap_or_else(|| today.year());
    let entries = super::hours::rows_for_client(
        &st.pool,
        company.id,
        id,
        &format!("{year:04}-01-01"),
        &format!("{year:04}-12-31"),
    )
    .await?;
    // Hours per month, billable (a) and not (b).
    let mut months = [(0i64, 0i64); 12];
    for e in &entries {
        if let Some(m) = crate::report::month_of(&e.date) {
            if e.billable() {
                months[m - 1].0 += e.minutes;
            } else {
                months[m - 1].1 += e.minutes;
            }
        }
    }
    let chart = if entries.is_empty() {
        String::new()
    } else {
        let cols: Vec<crate::report::Column> = months
            .iter()
            .enumerate()
            .map(|(i, (a, b))| crate::report::Column {
                label: crate::report::MONTHS_SHORT[i].into(),
                a: *a,
                b: *b,
                title: format!(
                    "{} {year}: {} uur, waarvan {} declarabel",
                    super::reports::month_label(i + 1),
                    format::duration(a + b),
                    format::duration(*a)
                ),
                ..Default::default()
            })
            .collect();
        crate::report::columns_svg(&cols, 60, crate::report::hours_short)
    };
    let projects = super::projects::summaries_for_client(&st.pool, company.id, id).await?;
    Ok(ShowPage {
        projects,
        unbilled_minutes: groups.iter().map(|g| g.minutes).sum(),
        unbilled_hours_cents: groups
            .iter()
            .flat_map(|g| &g.lines)
            .map(|l| l.amount_cents)
            .sum(),
        unbilled_km: groups.iter().map(|g| g.km).sum(),
        unbilled_km_cents: groups
            .iter()
            .flat_map(|g| &g.km_lines)
            .map(|k| k.amount_cents)
            .sum(),
        year,
        year_minutes: entries.iter().map(|e| e.minutes).sum(),
        year_billable_minutes: entries
            .iter()
            .filter(|e| e.billable())
            .map(|e| e.minutes)
            .sum(),
        year_value_cents: entries.iter().map(|e| e.amount_cents()).sum(),
        chart,
        tab: "overzicht",
        rate,
        company_rate,
        l,
        c,
    })
}

async fn edit_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
) -> AppResult<FormPage> {
    let mut conn = st.pool.acquire().await?;
    let c = get(&mut conn, company.id, id).await?;
    let today = format::iso_date(format::today());
    let rate = tariffs::default_hour(&mut conn, company.id, Some(id), &today).await?;
    drop(conn);
    let f = ClientForm {
        rate: RateForm::from_current(rate.as_ref(), company.default_vat_bp),
        ..ClientForm::from_client(&c)
    };
    FormPage::new(&st.pool, company.id, l, Some(c), f, Errors::new()).await
}

async fn save(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
    Form(f): Form<ClientForm>,
) -> AppResult<Response> {
    let c = {
        let mut conn = st.pool.acquire().await?;
        get(&mut conn, company.id, id).await?
    };
    if c.archived_at.is_some() {
        return Err(AppError::BadRequest(
            "Een gearchiveerde klant kan niet worden gewijzigd. Zet de klant eerst terug.".into(),
        ));
    }
    let (d, rate, from) = match validate_with_rate(&f) {
        Ok(v) => v,
        Err(errors) => {
            return FormPage::new(&st.pool, company.id, l, Some(c), f, errors)
                .await?
                .invalid()
                .await
        }
    };
    if let Err(errors) = check_prefix(&st.pool, company.id, &d, Some(id)).await? {
        return FormPage::new(&st.pool, company.id, l, Some(c), f, errors)
            .await?
            .invalid()
            .await;
    }
    update(&st.pool, company.id, id, &d, user.id).await?;
    save_rate(&st, &session, company.id, id, rate, from, user.id).await?;
    flash::ok(&session, &format!("Klant {} opgeslagen.", d.name)).await?;
    Ok(redirect(&format!("/klanten/{id}")))
}

async fn archive(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    set_archived(&st.pool, company.id, id, true, user.id).await?;
    flash::ok(&session, "Klant gearchiveerd.").await?;
    Ok(redirect("/klanten"))
}

async fn unarchive(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    set_archived(&st.pool, company.id, id, false, user.id).await?;
    flash::ok(&session, "Klant teruggezet.").await?;
    Ok(redirect(&format!("/klanten/{id}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation() {
        let ok = ClientForm {
            name: "Bakker".into(),
            email: "info@bakker.example".into(),
            postal_code: "1234ab".into(),
            ..Default::default()
        };
        let d = validate_form(&ok).unwrap();
        assert_eq!(d.postal_code, "1234 AB");
        let bad = ClientForm {
            name: "".into(),
            email: "geen-mail".into(),
            kvk: "12".into(),
            ..Default::default()
        };
        let e = validate_form(&bad).unwrap_err();
        assert!(e.contains_key("name") && e.contains_key("email") && e.contains_key("kvk"));
    }
}

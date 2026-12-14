//! Klant › Uren and Project › Uren: the hours of a client or a project in a
//! period (month by default), all or only (non-)billable, with totals, a CSV
//! download of the same list and an "Uren toevoegen" window.

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;

use super::clients::{self, Client};
use super::companies::CurrentCompany;
use super::hours::{self, EntryForm, EntryRow};
use super::projects::{self, Project};
use super::tasks::TaskOption;
use crate::auth::users::UserOption;
use crate::export;
use crate::format;
use crate::period::Period;
use crate::web::filters;
use crate::web::layout::{AuthUser, Layout, Page};
use crate::web::picker::Picker;
use crate::web::{AppError, AppResult, AppState};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/klanten/{id}/uren", get(page))
        .route("/klanten/{id}/uren.csv", get(csv))
        .route("/projecten/{id}/uren", get(project_page))
        .route("/projecten/{id}/uren.csv", get(project_csv))
}

#[derive(Deserialize, Default)]
pub struct Q {
    #[serde(default)]
    pub periode: String,
    #[serde(default)]
    pub van: String,
    #[serde(default)]
    pub tot: String,
    #[serde(default)]
    filter: String,
    /// `nieuw=1`: the "Uren toevoegen" window open (link without JavaScript).
    #[serde(default)]
    nieuw: String,
}

/// Which hours: all, only billable (with a tariff) or only internal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Billable {
    All,
    Yes,
    No,
}

impl Billable {
    fn parse(s: &str) -> Self {
        match s {
            "declarabel" => Billable::Yes,
            "niet-declarabel" => Billable::No,
            _ => Billable::All,
        }
    }
    pub fn key(&self) -> &'static str {
        match self {
            Billable::All => "",
            Billable::Yes => "declarabel",
            Billable::No => "niet-declarabel",
        }
    }
    fn keeps(&self, e: &EntryRow) -> bool {
        match self {
            Billable::All => true,
            Billable::Yes => e.billable(),
            Billable::No => !e.billable(),
        }
    }
}

/// The period asked for; nothing asked: this month.
pub(crate) fn period(q: &Q) -> AppResult<Period> {
    if q.periode.trim().is_empty() && q.van.trim().is_empty() && q.tot.trim().is_empty() {
        return Ok(Period::this_month(format::today()));
    }
    Period::parse(&q.periode, &q.van, &q.tot).ok_or_else(|| {
        AppError::BadRequest("Ongeldige periode: kies een maand, kwartaal, jaar of van/tot.".into())
    })
}

/// Whose hours: a client's or a project's.
#[derive(Clone, Copy)]
enum Scope {
    Client(i64),
    Project(i64),
}

impl Scope {
    fn path(&self) -> String {
        match self {
            Scope::Client(id) => format!("/klanten/{id}/uren"),
            Scope::Project(id) => format!("/projecten/{id}/uren"),
        }
    }
}

struct Loaded {
    client: Client,
    project: Option<Project>,
    period: Period,
    filter: Billable,
    rows: Vec<EntryRow>,
}

async fn load(st: &AppState, company_id: i64, scope: Scope, q: &Q) -> AppResult<Loaded> {
    let (client, project) = {
        let mut conn = st.pool.acquire().await?;
        match scope {
            Scope::Client(id) => (clients::get(&mut conn, company_id, id).await?, None),
            Scope::Project(id) => {
                let p = projects::get(&mut conn, company_id, id).await?;
                let c = clients::get(&mut conn, company_id, p.client_id).await?;
                (c, Some(p))
            }
        }
    };
    let period = period(q)?;
    let filter = Billable::parse(&q.filter);
    let (from, to) = period.iso_range(format::today());
    let rows = match scope {
        Scope::Client(id) => hours::rows_for_client(&st.pool, company_id, id, &from, &to).await?,
        Scope::Project(id) => hours::rows_for_project(&st.pool, company_id, id, &from, &to).await?,
    };
    let rows = rows.into_iter().filter(|e| filter.keeps(e)).collect();
    Ok(Loaded {
        client,
        project,
        period,
        filter,
        rows,
    })
}

#[derive(Template, WebTemplate)]
#[template(path = "clients/hours.html")]
pub struct HoursPage {
    l: Layout,
    c: Client,
    /// On a project's page: that project.
    p: Option<Project>,
    /// `/klanten/{id}/uren` or `/projecten/{id}/uren`.
    base: String,
    tab: &'static str,
    pp: Picker,
    filter: &'static str,
    rows: Vec<EntryRow>,
    total_minutes: i64,
    billable_minutes: i64,
    amount_cents: i64,
    csv_href: String,
    /// This page (period and filter kept): where the window closes to and
    /// where saving a new entry comes back to.
    here: String,
    open_form: bool,
    f: EntryForm,
    users: Vec<UserOption>,
    tasks: Vec<TaskOption>,
    deps: hours::Deps,
}

impl HoursPage {
    // The shared entry form (`hours/_form.html`) asks for these.
    fn err(&self, _field: &str) -> &str {
        ""
    }
    fn form_action(&self) -> String {
        "/uren".into()
    }
}

async fn page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
    user: AuthUser,
    Query(q): Query<Q>,
) -> AppResult<HoursPage> {
    render(&st, l, company.id, &user, Scope::Client(id), &q).await
}

async fn project_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
    user: AuthUser,
    Query(q): Query<Q>,
) -> AppResult<HoursPage> {
    render(&st, l, company.id, &user, Scope::Project(id), &q).await
}

async fn render(
    st: &AppState,
    l: Layout,
    company_id: i64,
    user: &AuthUser,
    scope: Scope,
    q: &Q,
) -> AppResult<HoursPage> {
    let d = load(st, company_id, scope, q).await?;
    let today = format::today();
    let base = scope.path();
    let hidden = match d.filter {
        Billable::All => vec![],
        f => vec![("filter".to_string(), f.key().to_string())],
    };
    let pp = Picker::new(&base, hidden, d.period, today);
    let mut query = String::new();
    if d.filter != Billable::All {
        query.push_str(&format!("filter={}&", d.filter.key()));
    }
    query.push_str(&d.period.query());
    let csv_href = format!("{base}.csv?{query}");
    let here = format!("{base}?{query}");
    let new = hours::new_entry(
        st,
        company_id,
        user,
        d.client.id,
        d.project.as_ref().map(|p| p.id),
        &here,
    )
    .await?;
    Ok(HoursPage {
        open_form: !q.nieuw.is_empty(),
        f: new.f,
        users: new.users,
        tasks: new.tasks,
        deps: new.deps,
        here,
        total_minutes: d.rows.iter().map(|e| e.minutes).sum(),
        billable_minutes: d
            .rows
            .iter()
            .filter(|e| e.billable())
            .map(|e| e.minutes)
            .sum(),
        amount_cents: d.rows.iter().map(|e| e.amount_cents()).sum(),
        filter: d.filter.key(),
        rows: d.rows,
        c: d.client,
        p: d.project,
        base,
        tab: "uren",
        pp,
        csv_href,
        l,
    })
}

/// `Bakker & Zn.` → `bakker-zn` (for file names).
pub(crate) fn slug(s: &str) -> String {
    let mut out = String::new();
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "klant".into()
    } else {
        out
    }
}

async fn csv(
    State(st): State<AppState>,
    _user: AuthUser,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
    Query(q): Query<Q>,
) -> AppResult<Response> {
    csv_for(&st, company.id, Scope::Client(id), &q).await
}

async fn project_csv(
    State(st): State<AppState>,
    _user: AuthUser,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
    Query(q): Query<Q>,
) -> AppResult<Response> {
    csv_for(&st, company.id, Scope::Project(id), &q).await
}

async fn csv_for(st: &AppState, company_id: i64, scope: Scope, q: &Q) -> AppResult<Response> {
    let d = load(st, company_id, scope, q).await?;
    let (from, to) = d.period.iso_range(format::today());
    let text = |s: &str| export::spreadsheet_text(s).into_owned();
    let header = [
        "Datum",
        "Medewerker",
        "Taak",
        "Project",
        "Omschrijving",
        "Uren",
        "Declarabel",
        "Tarief",
        "Prijs per uur",
        "Bedrag excl. btw",
        "Gefactureerd",
    ]
    .map(String::from)
    .to_vec();
    let rows = d
        .rows
        .iter()
        .rev() // oldest first in a spreadsheet
        .map(|e| {
            vec![
                format::parse_iso_date(&e.date)
                    .map(format::date)
                    .unwrap_or_else(|| e.date.clone()),
                text(&e.user_name),
                text(&e.task_name),
                text(e.project_name.as_deref().unwrap_or("")),
                text(&e.description),
                export::hours_decimal(e.minutes),
                if e.billable() { "ja" } else { "nee" }.into(),
                text(e.tariff_name.as_deref().unwrap_or("")),
                e.price_cents.map(format::decimal).unwrap_or_default(),
                if e.billable() {
                    format::decimal(e.amount_cents())
                } else {
                    String::new()
                },
                if e.invoice_line_id.is_some() {
                    "ja"
                } else {
                    "nee"
                }
                .into(),
            ]
        })
        .collect();
    super::reports::csv_download(
        &match &d.project {
            Some(p) => format!(
                "uren-{}-{}-{from}-{to}.csv",
                slug(&d.client.name),
                slug(&p.name)
            ),
            None => format!("uren-{}-{from}-{to}.csv", slug(&d.client.name)),
        },
        header,
        rows,
    )
}

#[cfg(test)]
mod tests {
    use super::slug;

    #[test]
    fn slugs() {
        assert_eq!(slug("Bakker & Zn."), "bakker-zn");
        assert_eq!(
            slug("Sportclub De Vliegende Hollander"),
            "sportclub-de-vliegende-hollander"
        );
        assert_eq!(slug("—"), "klant");
    }
}

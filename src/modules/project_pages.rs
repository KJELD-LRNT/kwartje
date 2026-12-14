//! Project pages: an overview (budget, spent, invoiced, per task and per
//! person) and an edit page for name and budget. The Uren tab lives in
//! `client_hours` (shared with the client's Uren tab).

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Form, Router};
use serde::Deserialize;
use tower_sessions::Session;

use super::clients::{self, Client};
use super::companies::CurrentCompany;
use super::hours;
use super::projects::{self, Project};
use crate::format;
use crate::web::error::redirect;
use crate::web::filters;
use crate::web::form::{self, Errors};
use crate::web::layout::{AuthUser, Layout, Page};
use crate::web::{flash, AppError, AppResult, AppState};

/// `GET /projecten/{id}` is routed in `projects` (next to its POST).
pub fn router() -> Router<AppState> {
    Router::new().route("/projecten/{id}/bewerken", get(edit).post(save))
}

/// Hours on one task or by one person.
pub struct Part {
    pub name: String,
    pub minutes: i64,
    pub amount_cents: i64,
    /// Per person: hours this month.
    pub month_minutes: i64,
}

/// Progress toward a budget, for a `<progress>` bar.
pub struct Budget {
    pub used: i64,
    pub total: i64,
}

impl Budget {
    fn of(used: i64, total: Option<i64>) -> Option<Self> {
        total.map(|total| Budget { used, total })
    }
    pub fn over(&self) -> bool {
        self.used > self.total
    }
    /// The bar stops at full.
    pub fn bar(&self) -> i64 {
        self.used.min(self.total)
    }
    pub fn pct(&self) -> i64 {
        if self.total == 0 {
            0
        } else {
            (self.used * 100 + self.total / 2) / self.total
        }
    }
}

#[derive(Template, WebTemplate)]
#[template(path = "projects/show.html")]
pub struct ShowPage {
    l: Layout,
    proj: Project,
    c: Client,
    tab: &'static str,
    minutes: i64,
    value_cents: i64,
    invoiced_cents: i64,
    unbilled_minutes: i64,
    unbilled_cents: i64,
    hours_budget: Option<Budget>,
    amount_budget: Option<Budget>,
    first_date: Option<String>,
    last_date: Option<String>,
    tasks: Vec<Part>,
    people: Vec<Part>,
}

/// Sum per name, most hours first.
fn parts<'a>(items: impl Iterator<Item = (&'a str, i64, i64, bool)>) -> Vec<Part> {
    let mut out: Vec<Part> = Vec::new();
    for (name, minutes, amount, this_month) in items {
        let i = match out.iter().position(|p| p.name == name) {
            Some(i) => i,
            None => {
                out.push(Part {
                    name: name.to_string(),
                    minutes: 0,
                    amount_cents: 0,
                    month_minutes: 0,
                });
                out.len() - 1
            }
        };
        out[i].minutes += minutes;
        out[i].amount_cents += amount;
        if this_month {
            out[i].month_minutes += minutes;
        }
    }
    out.sort_by(|a, b| b.minutes.cmp(&a.minutes).then(a.name.cmp(&b.name)));
    out
}

async fn load(st: &AppState, company_id: i64, id: i64) -> AppResult<(Project, Client)> {
    let mut conn = st.pool.acquire().await?;
    let p = projects::get(&mut conn, company_id, id).await?;
    let c = clients::get(&mut conn, company_id, p.client_id).await?;
    Ok((p, c))
}

pub(super) async fn show(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
) -> AppResult<ShowPage> {
    let (proj, c) = load(&st, company.id, id).await?;
    let rows =
        hours::rows_for_project(&st.pool, company.id, id, "0000-01-01", "9999-12-31").await?;
    let month = format::iso_date(format::today())[..7].to_string();
    let minutes = rows.iter().map(|e| e.minutes).sum();
    let value_cents = rows.iter().map(|e| e.amount_cents()).sum();
    let open = || {
        rows.iter()
            .filter(|e| e.billable() && e.invoice_line_id.is_none())
    };
    Ok(ShowPage {
        hours_budget: Budget::of(minutes, proj.budget_minutes),
        amount_budget: Budget::of(value_cents, proj.budget_cents),
        minutes,
        value_cents,
        invoiced_cents: rows
            .iter()
            .filter(|e| e.invoice_line_id.is_some())
            .map(|e| e.amount_cents())
            .sum(),
        unbilled_minutes: open().map(|e| e.minutes).sum(),
        unbilled_cents: open().map(|e| e.amount_cents()).sum(),
        // Newest first.
        first_date: rows.last().map(|e| e.date.clone()),
        last_date: rows.first().map(|e| e.date.clone()),
        tasks: parts(rows.iter().map(|e| {
            (
                e.task_name.as_str(),
                e.minutes,
                e.amount_cents(),
                e.date.starts_with(&month),
            )
        })),
        people: parts(rows.iter().map(|e| {
            (
                e.user_name.as_str(),
                e.minutes,
                e.amount_cents(),
                e.date.starts_with(&month),
            )
        })),
        tab: "overzicht",
        proj,
        c,
        l,
    })
}

// ---------- edit ----------

#[derive(Deserialize, Default)]
pub struct EditForm {
    #[serde(default)]
    name: String,
    /// Hours, e.g. `120` or `120:30`; empty: no hours budget.
    #[serde(default)]
    budget_hours: String,
    /// Amount excl. VAT, e.g. `13.200`; empty: no amount budget.
    #[serde(default)]
    budget_amount: String,
}

#[derive(Template, WebTemplate)]
#[template(path = "projects/form.html")]
pub struct EditPage {
    l: Layout,
    proj: Project,
    c: Client,
    f: EditForm,
    errors: Errors,
}

impl EditPage {
    fn err(&self, field: &str) -> &str {
        form::err(&self.errors, field)
    }
}

type Valid = (String, Option<i64>, Option<i64>);

fn validate(f: &EditForm) -> Result<Valid, Errors> {
    let mut e = Errors::new();
    let name = f.name.trim().to_string();
    if name.is_empty() {
        e.insert("name", "Projectnaam is verplicht.".into());
    } else if name.chars().count() > 200 {
        e.insert("name", "Projectnaam is te lang (max. 200 tekens).".into());
    }
    let minutes = match f.budget_hours.trim() {
        "" => None,
        s => match format::parse_duration(s) {
            Some(m) if m > 0 => Some(m),
            _ => {
                e.insert(
                    "budget_hours",
                    "Vul het aantal uren in, bijvoorbeeld 120 of 120:30.".into(),
                );
                None
            }
        },
    };
    let cents = match f.budget_amount.trim() {
        "" => None,
        s => match format::parse_amount(s) {
            Some(c) if c > 0 => Some(c),
            _ => {
                e.insert(
                    "budget_amount",
                    "Vul een bedrag in, bijvoorbeeld 13.200 of 13200,00.".into(),
                );
                None
            }
        },
    };
    if e.is_empty() {
        Ok((name, minutes, cents))
    } else {
        Err(e)
    }
}

async fn edit(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
) -> AppResult<EditPage> {
    let (proj, c) = load(&st, company.id, id).await?;
    let f = EditForm {
        name: proj.name.clone(),
        budget_hours: proj
            .budget_minutes
            .map(format::duration)
            .unwrap_or_default(),
        budget_amount: proj.budget_cents.map(format::decimal).unwrap_or_default(),
    };
    Ok(EditPage {
        l,
        proj,
        c,
        f,
        errors: Errors::new(),
    })
}

async fn save(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
    Form(f): Form<EditForm>,
) -> AppResult<Response> {
    let (proj, c) = load(&st, company.id, id).await?;
    if proj.archived_at.is_some() {
        return Err(AppError::BadRequest(
            "Een gearchiveerd project kan niet worden gewijzigd. Zet het eerst terug.".into(),
        ));
    }
    let (name, minutes, cents) = match validate(&f) {
        Ok(v) => v,
        Err(errors) => {
            let page = EditPage {
                l,
                proj,
                c,
                f,
                errors,
            };
            return Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response());
        }
    };
    let p = projects::update(&st.pool, company.id, id, &name, minutes, cents, user.id).await?;
    flash::ok(&session, &format!("Project {} opgeslagen.", p.name)).await?;
    Ok(redirect(&format!("/projecten/{id}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_progress() {
        let b = Budget::of(90 * 60, Some(120 * 60)).unwrap();
        assert_eq!(b.pct(), 75);
        assert!(!b.over());
        let b = Budget::of(130, Some(100)).unwrap();
        assert!(b.over());
        assert_eq!(b.bar(), 100);
        assert_eq!(b.pct(), 130);
        assert!(Budget::of(5, None).is_none());
    }

    #[test]
    fn budget_form() {
        let f = |h: &str, a: &str| EditForm {
            name: "Webwinkel".into(),
            budget_hours: h.into(),
            budget_amount: a.into(),
        };
        assert_eq!(
            validate(&f("120", "13.200")).unwrap(),
            ("Webwinkel".into(), Some(7200), Some(1_320_000))
        );
        assert_eq!(
            validate(&f("", "")).unwrap(),
            ("Webwinkel".into(), None, None)
        );
        let e = validate(&f("veel", "-5")).unwrap_err();
        assert!(e.contains_key("budget_hours") && e.contains_key("budget_amount"));
    }
}

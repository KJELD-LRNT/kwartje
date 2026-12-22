//! Transaction list, one transaction with suggestions, and the actions:
//! link to an invoice (creates or reuses a payment), link to a document
//! (existing or uploaded here), ignore with a reason, unlink.

use std::collections::HashMap;

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Multipart, Path, Query, State};
use axum::response::Response;
use axum::Form;
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use time::Date;
use tower_sessions::Session;

use super::{Link, Tracker, Transaction, IGNORE_REASONS};
use crate::bank::{self, Candidate};
use crate::documents as docs;
use crate::invoice::Amounts;
use crate::modules::companies::CurrentCompany;
use crate::modules::documents::{self as doc_store, MetaForm, StoreError};
use crate::modules::invoices::{list as invoice_list, model as invoices};
use crate::web::error::redirect;
use crate::web::filters;
use crate::web::layout::{AuthUser, Layout, Page};
use crate::web::{flash, AppError, AppResult, AppState};
use crate::{audit, db, format};

// ---------- list ----------

#[derive(Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    status: String,
    #[serde(default)]
    maand: String,
    #[serde(default)]
    richting: String,
    #[serde(default)]
    q: String,
}

pub struct MonthInfo {
    pub key: String,
    pub label: String,
    pub incoming: i64,
    pub outgoing: i64,
    pub open: usize,
    pub delivered_at: Option<String>,
    pub changed_after: bool,
}

#[derive(Template, WebTemplate)]
#[template(path = "bank/list.html")]
pub struct ListPage {
    l: Layout,
    trackers: Vec<Tracker>,
    txs: Vec<Transaction>,
    status: String,
    maand: String,
    richting: String,
    q: String,
    months: Vec<(String, String)>,
    month: Option<MonthInfo>,
    has_any: bool,
}

pub async fn list_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Query(q): Query<ListQuery>,
) -> AppResult<ListPage> {
    let today = format::today();
    let trackers = super::trackers(&st.pool, company.id, today).await?;
    let status = match q.status.as_str() {
        "gekoppeld" | "genegeerd" | "alle" => q.status.clone(),
        _ => "open".to_string(),
    };
    let range = super::month_range(&q.maand);
    let (from, to) = range.unwrap_or((
        Date::from_calendar_date(2000, time::Month::January, 1).expect("valid"),
        Date::from_calendar_date(2100, time::Month::December, 31).expect("valid"),
    ));
    let all = super::list_tx(&st.pool, company.id, from, to).await?;
    let has_any = !all.is_empty() || range.is_some();
    let needle = q.q.trim().to_lowercase();
    let month = match range {
        Some(_) => Some(month_info(&st.pool, company.id, &q.maand, &all).await?),
        None => None,
    };
    let txs = all
        .into_iter()
        .filter(|t| match status.as_str() {
            "open" => !t.is_done(),
            "gekoppeld" => t.status() == super::TxStatus::Matched,
            "genegeerd" => t.status() == super::TxStatus::Ignored,
            _ => true,
        })
        .filter(|t| match q.richting.as_str() {
            "in" => t.amount_cents > 0,
            "uit" => t.amount_cents < 0,
            _ => true,
        })
        .filter(|t| {
            needle.is_empty()
                || t.counterparty_name.to_lowercase().contains(&needle)
                || t.description.to_lowercase().contains(&needle)
                || t.counterparty_iban.to_lowercase().contains(&needle)
        })
        .collect();
    let months = sqlx::query_scalar!(
        r#"SELECT DISTINCT substr(booking_date, 1, 7) AS "m!: String" FROM bank_transactions
           WHERE company_id = ? ORDER BY 1 DESC"#,
        company.id
    )
    .fetch_all(&st.pool)
    .await?
    .into_iter()
    .map(|m| {
        let label = super::month_label(&m);
        (m, label)
    })
    .collect();
    Ok(ListPage {
        l,
        trackers,
        txs,
        status,
        maand: if range.is_some() {
            q.maand
        } else {
            String::new()
        },
        richting: q.richting,
        q: q.q,
        months,
        month,
        has_any,
    })
}

async fn month_info(
    pool: &SqlitePool,
    company_id: i64,
    key: &str,
    txs: &[Transaction],
) -> AppResult<MonthInfo> {
    let delivered = super::month::delivered(pool, company_id, key).await?;
    let changed_after = match &delivered {
        Some(at) => super::month::changed_since(pool, company_id, key, at).await?,
        None => false,
    };
    Ok(MonthInfo {
        key: key.to_string(),
        label: super::month_label(key),
        incoming: txs
            .iter()
            .filter(|t| t.amount_cents > 0)
            .map(|t| t.amount_cents)
            .sum(),
        outgoing: txs
            .iter()
            .filter(|t| t.amount_cents < 0)
            .map(|t| t.amount_cents)
            .sum(),
        open: txs.iter().filter(|t| !t.is_done()).count(),
        delivered_at: delivered,
        changed_after,
    })
}

// ---------- candidates ----------

pub struct InvoiceOption {
    pub id: i64,
    pub number: String,
    pub client: String,
    pub client_iban: String,
    pub issue_date: String,
    pub total_cents: i64,
    pub settles: Settles,
    /// The amount that goes with `settles` (positive).
    pub cents: i64,
    pub score: u32,
}

impl InvoiceOption {
    /// `open € 121,00`
    pub fn amount_label(&self) -> String {
        let what = match self.settles {
            Settles::Open => "open",
            Settles::Payment => "al als betaald geregistreerd:",
            Settles::Credited if self.total_cents < 0 => "verrekend:",
            Settles::Credited => "gecrediteerd:",
        };
        format!("{what} {}", format::amount(self.cents))
    }
}

pub struct DocumentOption {
    pub id: i64,
    pub doc_date: String,
    pub kind: String,
    pub supplier: String,
    pub description: String,
    pub amount_cents: Option<i64>,
    /// Not yet covered by links (None: no amount on the document).
    pub open_cents: Option<i64>,
    pub score: u32,
}

impl DocumentOption {
    pub fn kind_label(&self) -> &'static str {
        docs::kind_label(&self.kind)
    }
    pub fn title(&self) -> &str {
        if !self.supplier.is_empty() {
            &self.supplier
        } else {
            &self.description
        }
    }
}

/// What a transaction would settle on an invoice or credit note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settles {
    /// The amount that is still open.
    Open,
    /// A payment already entered by hand: linking attaches to it.
    Payment,
    /// Nothing is owed any more because of a credit note, but the client may
    /// have paid (or got the money back) all the same.
    Credited,
}

/// What to link to and for how much (positive), if anything. `manual` is the
/// payment found by [`manual_payment`].
fn settles(a: &Amounts, manual: Option<i64>) -> Option<(Settles, i64)> {
    let same_sign = |c: i64| c != 0 && c.signum() == a.total_cents.signum();
    let rest = a.total_cents - a.paid_cents;
    if same_sign(a.open_cents()) {
        Some((Settles::Open, a.open_cents().abs()))
    } else if let Some(cents) = manual {
        Some((Settles::Payment, cents))
    } else {
        same_sign(rest).then_some((Settles::Credited, rest.abs()))
    }
}

/// How far the date of a payment entered by hand may be from the booking date:
/// tight while the invoice is still open (it may be another instalment), wide
/// when it is fully paid.
const MANUAL_DAYS_OPEN: i64 = 7;
const MANUAL_DAYS_PAID: i64 = 31;

/// Payment entered by hand on this invoice that this transaction may be: not
/// linked to the bank yet, `days` or less from the booking date and between
/// `min` and `max` (positive). The largest, then the nearest. (id, amount)
async fn manual_payment(
    conn: &mut SqliteConnection,
    invoice_id: i64,
    booking_date: &str,
    days: i64,
    min: i64,
    max: i64,
) -> AppResult<Option<(i64, i64)>> {
    Ok(sqlx::query!(
        r#"SELECT p.id AS "id!", ABS(p.amount_cents) AS "amount!: i64" FROM payments p
           WHERE p.invoice_id = ? AND p.archived_at IS NULL
             AND ABS(p.amount_cents) BETWEEN ? AND ?
             AND ABS(julianday(p.date) - julianday(?)) <= ?
             AND NOT EXISTS (SELECT 1 FROM bank_links l WHERE l.payment_id = p.id AND l.archived_at IS NULL)
           ORDER BY ABS(p.amount_cents) DESC, ABS(julianday(p.date) - julianday(?)), p.id LIMIT 1"#,
        invoice_id,
        min,
        max,
        booking_date,
        days,
        booking_date
    )
    .fetch_optional(&mut *conn)
    .await?
    .map(|r| (r.id, r.amount)))
}

/// Issued invoices this transaction can settle, in its direction: money in →
/// invoices, money out → credit notes (refunds).
async fn invoice_options(pool: &SqlitePool, t: &Transaction) -> AppResult<Vec<InvoiceOption>> {
    let rows = invoice_list::rows(pool, t.company_id, None).await?;
    let mut conn = pool.acquire().await?;
    let ibans: HashMap<i64, String> = sqlx::query!(
        r#"SELECT id AS "id!", iban FROM clients WHERE company_id = ? AND iban <> ''"#,
        t.company_id
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|r| (r.id, r.iban))
    .collect();
    let booking = format::parse_iso_date(&t.booking_date).unwrap_or_else(format::today);
    let mut out = Vec::new();
    for r in rows {
        let (Some(number), Some(issue_date)) = (r.number, r.issue_date) else {
            continue;
        };
        if (r.total_cents > 0) != t.is_incoming() {
            continue;
        }
        // Only a settled invoice needs the lookup.
        let manual = if r.amounts.open_cents() == 0 && r.amounts.paid_cents != 0 {
            let max = t.remaining_cents();
            manual_payment(&mut conn, r.id, &t.booking_date, MANUAL_DAYS_PAID, 1, max)
                .await?
                .map(|(_, cents)| cents)
        } else {
            None
        };
        let Some((settles, cents)) = settles(&r.amounts, manual) else {
            continue;
        };
        let client_iban = ibans.get(&r.client_id).cloned().unwrap_or_default();
        let score = if settles == Settles::Credited {
            0
        } else {
            bank::score(
                t.abs_cents(),
                booking,
                &t.description,
                &t.counterparty_name,
                &t.counterparty_iban,
                &Candidate {
                    number: number.clone(),
                    open_cents: cents,
                    date: format::parse_iso_date(&issue_date).unwrap_or(booking),
                    name: r.client_name.clone(),
                    iban: client_iban.clone(),
                },
            )
        };
        out.push(InvoiceOption {
            id: r.id,
            number,
            client: r.client_name,
            client_iban,
            issue_date,
            total_cents: r.total_cents,
            settles,
            cents,
            score,
        });
    }
    out.sort_by_key(|o| std::cmp::Reverse(o.score));
    Ok(out)
}

/// Purchase invoices, receipts and other uploaded documents that are not
/// fully linked yet.
async fn document_options(pool: &SqlitePool, t: &Transaction) -> AppResult<Vec<DocumentOption>> {
    let rows = sqlx::query!(
        r#"SELECT d.id AS "id!", d.doc_date, d.kind, COALESCE(d.supplier, '') AS "supplier!: String",
                  d.description, d.amount_cents,
                  COALESCE((SELECT SUM(l.amount_cents) FROM bank_links l
                            WHERE l.document_id = d.id AND l.archived_at IS NULL), 0) AS "linked!: i64"
           FROM documents d
           WHERE d.company_id = ? AND d.archived_at IS NULL
             AND d.kind IN ('purchase_invoice', 'receipt', 'contract', 'other')
           ORDER BY d.doc_date DESC, d.id DESC"#,
        t.company_id
    )
    .fetch_all(pool)
    .await?;
    let booking = format::parse_iso_date(&t.booking_date).unwrap_or_else(format::today);
    let mut out: Vec<DocumentOption> = rows
        .into_iter()
        .filter_map(|r| {
            let open = r.amount_cents.map(|a| (a.abs() - r.linked).max(0));
            if open == Some(0) || (open.is_none() && r.linked > 0) {
                return None;
            }
            let date = format::parse_iso_date(&r.doc_date).unwrap_or(booking);
            let score = match open {
                Some(o) => bank::score(
                    t.abs_cents(),
                    booking,
                    &t.description,
                    &t.counterparty_name,
                    &t.counterparty_iban,
                    &Candidate {
                        number: String::new(),
                        open_cents: o,
                        date,
                        name: r.supplier.clone(),
                        iban: String::new(),
                    },
                ),
                None => 0,
            };
            Some(DocumentOption {
                id: r.id,
                doc_date: r.doc_date,
                kind: r.kind,
                supplier: r.supplier,
                description: r.description,
                amount_cents: r.amount_cents,
                open_cents: open,
                score,
            })
        })
        .collect();
    out.sort_by_key(|o| std::cmp::Reverse(o.score));
    Ok(out)
}

// ---------- one transaction ----------

#[derive(Deserialize, Default)]
pub struct ShowQuery {
    #[serde(default)]
    q: String,
}

#[derive(Template, WebTemplate)]
#[template(path = "bank/show.html")]
pub struct ShowPage {
    l: Layout,
    t: Transaction,
    links: Vec<Link>,
    batch: Vec<bank::BatchPart>,
    suggested_invoices: Vec<InvoiceOption>,
    suggested_documents: Vec<DocumentOption>,
    invoices: Vec<InvoiceOption>,
    documents: Vec<DocumentOption>,
    q: String,
    reasons: &'static [(&'static str, &'static str)],
    upload_kinds: Vec<(&'static str, &'static str)>,
    next: Option<i64>,
}

pub async fn show_page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
    Path(id): Path<i64>,
    Query(q): Query<ShowQuery>,
) -> AppResult<ShowPage> {
    let mut conn = st.pool.acquire().await?;
    let t = super::get_tx(&mut conn, company.id, id).await?;
    drop(conn);
    let links = super::links_of_tx(&st.pool, t.id).await?;
    let (invs, docs_all) = if t.is_done() {
        (Vec::new(), Vec::new())
    } else {
        (
            invoice_options(&st.pool, &t).await?,
            document_options(&st.pool, &t).await?,
        )
    };
    let needle = q.q.trim().to_lowercase();
    let suggested_invoices: Vec<InvoiceOption>;
    let suggested_documents: Vec<DocumentOption>;
    let (mut invoices, mut documents): (Vec<_>, Vec<_>) = (Vec::new(), Vec::new());
    {
        let (si, rest_i): (Vec<_>, Vec<_>) = invs
            .into_iter()
            .enumerate()
            .partition(|(i, o)| *i < 3 && o.score > 0);
        suggested_invoices = si.into_iter().map(|(_, o)| o).collect();
        let (sd, rest_d): (Vec<_>, Vec<_>) = docs_all
            .into_iter()
            .enumerate()
            .partition(|(i, o)| *i < 3 && o.score > 0);
        suggested_documents = sd.into_iter().map(|(_, o)| o).collect();
        let booking = format::parse_iso_date(&t.booking_date).unwrap_or_else(format::today);
        for (_, o) in rest_i {
            if needle.is_empty()
                || o.number.to_lowercase().contains(&needle)
                || o.client.to_lowercase().contains(&needle)
            {
                invoices.push(o);
            }
        }
        for (_, o) in rest_d {
            let near = format::parse_iso_date(&o.doc_date)
                .is_some_and(|d| (d - booking).whole_days().abs() <= 60);
            let hit = !needle.is_empty()
                && (o.supplier.to_lowercase().contains(&needle)
                    || o.description.to_lowercase().contains(&needle));
            if hit || (needle.is_empty() && near) {
                documents.push(o);
            }
        }
        invoices.sort_by(|a, b| b.issue_date.cmp(&a.issue_date));
        invoices.truncate(30);
        documents.truncate(30);
    }
    let next = super::next_open(&st.pool, company.id, t.id).await?;
    Ok(ShowPage {
        l,
        batch: t.batch(),
        t,
        links,
        suggested_invoices,
        suggested_documents,
        invoices,
        documents,
        q: q.q,
        reasons: IGNORE_REASONS,
        upload_kinds: docs::KINDS
            .iter()
            .copied()
            .filter(|(k, _)| docs::is_purchase(k) || *k == "other")
            .collect(),
        next,
    })
}

/// Where to go after an action: the same transaction while something is
/// left, else the next one to handle, else the list.
async fn after_action(st: &AppState, company_id: i64, tx_id: i64) -> AppResult<Response> {
    let mut conn = st.pool.acquire().await?;
    let t = super::get_tx(&mut conn, company_id, tx_id).await?;
    drop(conn);
    if !t.is_done() {
        return Ok(redirect(&format!("/bank/transacties/{tx_id}")));
    }
    Ok(match super::next_open(&st.pool, company_id, tx_id).await? {
        Some(n) => redirect(&format!("/bank/transacties/{n}")),
        None => redirect("/bank"),
    })
}

fn bad(msg: &str) -> AppError {
    AppError::BadRequest(msg.to_string())
}

/// Optional amount from a form: empty → `default`.
fn link_amount(input: &str, default: i64, remaining: i64) -> AppResult<i64> {
    let a = if input.trim().is_empty() {
        default
    } else {
        format::parse_amount(input)
            .map(i64::abs)
            .ok_or_else(|| bad("Vul een geldig bedrag in, zoals 121,00."))?
    };
    if a <= 0 {
        return Err(bad("Het bedrag moet groter zijn dan € 0,00."));
    }
    if a > remaining {
        return Err(AppError::BadRequest(format!(
            "Er is nog maar {} van deze transactie niet gekoppeld.",
            format::amount(remaining)
        )));
    }
    Ok(a)
}

#[derive(Serialize)]
struct LinkAudit {
    bank_transaction_id: i64,
    invoice_id: Option<i64>,
    document_id: Option<i64>,
    payment_id: Option<i64>,
    payment_created: bool,
    amount_cents: i64,
}

#[allow(clippy::too_many_arguments)]
async fn insert_link(
    conn: &mut SqliteConnection,
    company_id: i64,
    tx_id: i64,
    invoice_id: Option<i64>,
    document_id: Option<i64>,
    payment_id: Option<i64>,
    payment_created: bool,
    amount: i64,
    by: i64,
) -> AppResult<i64> {
    let now = db::now();
    let id = sqlx::query!(
        "INSERT INTO bank_links (company_id, bank_transaction_id, invoice_id, document_id, payment_id,
                                 payment_created, amount_cents, created_at, updated_at, created_by)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        company_id,
        tx_id,
        invoice_id,
        document_id,
        payment_id,
        payment_created,
        amount,
        now,
        now,
        by
    )
    .execute(&mut *conn)
    .await?
    .last_insert_rowid();
    audit::record_insert(
        conn,
        Some(by),
        "bank_links",
        id,
        &LinkAudit {
            bank_transaction_id: tx_id,
            invoice_id,
            document_id,
            payment_id,
            payment_created,
            amount_cents: amount,
        },
    )
    .await?;
    Ok(id)
}

#[derive(Serialize)]
struct IbanRow<'a> {
    iban: &'a str,
}

/// Remember the counterparty IBAN on the client, if it has none yet.
async fn learn_iban(
    conn: &mut SqliteConnection,
    company_id: i64,
    client_id: i64,
    iban: &str,
    by: i64,
) -> AppResult<()> {
    if iban.is_empty() {
        return Ok(());
    }
    let now = db::now();
    let n = sqlx::query!(
        "UPDATE clients SET iban = ?, updated_at = ? WHERE id = ? AND company_id = ? AND iban = ''",
        iban,
        now,
        client_id,
        company_id
    )
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if n == 1 {
        audit::record_update(
            conn,
            Some(by),
            "clients",
            client_id,
            &IbanRow { iban: "" },
            &IbanRow { iban },
        )
        .await?;
    }
    Ok(())
}

#[derive(Serialize)]
struct PaymentRow<'a> {
    invoice_id: i64,
    date: &'a str,
    amount_cents: i64,
    method: &'a str,
    note: &'a str,
}

#[derive(Deserialize)]
pub struct InvoiceLinkForm {
    #[serde(default)]
    invoice_id: i64,
    #[serde(default)]
    amount: String,
}

pub async fn link_invoice(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
    Form(f): Form<InvoiceLinkForm>,
) -> AppResult<Response> {
    let mut tx = st.pool.begin().await?;
    let t = super::get_tx(&mut tx, company.id, id).await?;
    if t.ignored_at.is_some() {
        return Err(bad("Deze transactie is genegeerd. Zet hem eerst terug."));
    }
    let inv = invoices::get(&mut tx, company.id, f.invoice_id).await?;
    if inv.is_draft() {
        return Err(bad(
            "Een concept kan niet worden gekoppeld; maak de factuur eerst definitief.",
        ));
    }
    if (inv.total_cents > 0) != t.is_incoming() {
        return Err(bad(
            "Een ontvangst hoort bij een factuur, een uitgave bij een creditnota (terugbetaling).",
        ));
    }
    let amounts = invoices::amounts_of(&mut tx, &inv).await?;
    let (date, remaining) = (t.booking_date.clone(), t.remaining_cents());
    let days = if amounts.open_cents() == 0 {
        MANUAL_DAYS_PAID
    } else {
        MANUAL_DAYS_OPEN
    };
    let manual = manual_payment(&mut tx, inv.id, &date, days, 1, remaining)
        .await?
        .map(|(_, cents)| cents);
    let default = settles(&amounts, manual).map_or(remaining, |(_, cents)| cents.min(remaining));
    let amount = link_amount(&f.amount, default, remaining)?;

    // A payment entered by hand for the same amount around that date?
    let existing = manual_payment(&mut tx, inv.id, &date, days, amount, amount)
        .await?
        .map(|(id, _)| id);
    let (payment_id, created) = match existing {
        Some(p) => (p, false),
        None => {
            let signed = if inv.is_credit() { -amount } else { amount };
            let note = format!("Banktransactie {}", t.counterparty_name)
                .trim()
                .to_string();
            let now = db::now();
            let pid = sqlx::query!(
                "INSERT INTO payments (invoice_id, date, amount_cents, method, note, created_at, updated_at, created_by)
                 VALUES (?, ?, ?, 'bank', ?, ?, ?, ?)",
                inv.id,
                date,
                signed,
                note,
                now,
                now,
                user.id
            )
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();
            audit::record_insert(
                &mut tx,
                Some(user.id),
                "payments",
                pid,
                &PaymentRow {
                    invoice_id: inv.id,
                    date: &date,
                    amount_cents: signed,
                    method: "bank",
                    note: &note,
                },
            )
            .await?;
            (pid, true)
        }
    };
    insert_link(
        &mut tx,
        company.id,
        t.id,
        Some(inv.id),
        None,
        Some(payment_id),
        created,
        amount,
        user.id,
    )
    .await?;
    learn_iban(
        &mut tx,
        company.id,
        inv.client_id,
        &t.counterparty_iban,
        user.id,
    )
    .await?;
    tx.commit().await?;
    let what = if created {
        "betaling geregistreerd"
    } else {
        "gekoppeld aan de al ingevoerde betaling"
    };
    flash::ok(
        &session,
        &format!("{} op {}: {what}.", format::amount(amount), inv.title()),
    )
    .await?;
    after_action(&st, company.id, t.id).await
}

#[derive(Deserialize)]
pub struct DocumentLinkForm {
    #[serde(default)]
    document_id: i64,
    #[serde(default)]
    amount: String,
}

async fn link_existing_document(
    conn: &mut SqliteConnection,
    company_id: i64,
    t: &Transaction,
    document_id: i64,
    amount_input: &str,
    by: i64,
) -> AppResult<i64> {
    let d = doc_store::get(conn, company_id, document_id).await?;
    if d.archived_at.is_some() {
        return Err(bad("Dit document is gearchiveerd."));
    }
    if docs::is_generated(&d.kind) {
        return Err(bad(
            "Koppel een verkoopfactuur via de factuur zelf, niet via het PDF-document.",
        ));
    }
    let linked: i64 = sqlx::query_scalar!(
        r#"SELECT COALESCE(SUM(amount_cents), 0) AS "n!: i64" FROM bank_links
           WHERE document_id = ? AND archived_at IS NULL"#,
        d.id
    )
    .fetch_one(&mut *conn)
    .await?;
    let default = match d.amount_cents {
        Some(a) if a.abs() > linked => (a.abs() - linked).min(t.remaining_cents()),
        _ => t.remaining_cents(),
    };
    let amount = link_amount(amount_input, default, t.remaining_cents())?;
    insert_link(
        conn,
        company_id,
        t.id,
        None,
        Some(d.id),
        None,
        false,
        amount,
        by,
    )
    .await?;
    Ok(amount)
}

pub async fn link_document(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
    Form(f): Form<DocumentLinkForm>,
) -> AppResult<Response> {
    let mut tx = st.pool.begin().await?;
    let t = super::get_tx(&mut tx, company.id, id).await?;
    if t.ignored_at.is_some() {
        return Err(bad("Deze transactie is genegeerd. Zet hem eerst terug."));
    }
    let amount =
        link_existing_document(&mut tx, company.id, &t, f.document_id, &f.amount, user.id).await?;
    tx.commit().await?;
    flash::ok(
        &session,
        &format!("Document gekoppeld ({}).", format::amount(amount)),
    )
    .await?;
    after_action(&st, company.id, t.id).await
}

/// Upload a purchase invoice or receipt straight from the transaction:
/// date, supplier and amount are prefilled from the bank data.
pub async fn upload_document(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
    mut multipart: Multipart,
) -> AppResult<Response> {
    let back = format!("/bank/transacties/{id}");
    let mut conn = st.pool.acquire().await?;
    let t = super::get_tx(&mut conn, company.id, id).await?;
    drop(conn);
    if t.ignored_at.is_some() {
        return Err(bad("Deze transactie is genegeerd. Zet hem eerst terug."));
    }
    let mut f = MetaForm {
        kind: "purchase_invoice".into(),
        doc_date: t.booking_date.clone(),
        supplier: t.counterparty_name.clone(),
        amount: format::decimal(t.remaining_cents()),
        ..MetaForm::default()
    };
    let mut file: Option<(String, Vec<u8>)> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| bad("Het bestand is te groot (max. 20 MB) of de upload is afgebroken."))?
    {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" || name == "photo" {
            let original = field.file_name().unwrap_or("").to_string();
            let bytes = field
                .bytes()
                .await
                .map_err(|_| bad("Het bestand is te groot (max. 20 MB)."))?;
            if !bytes.is_empty() {
                file = Some((original, bytes.to_vec()));
            }
            continue;
        }
        let value = field.text().await.unwrap_or_default();
        match name.as_str() {
            "kind" => f.kind = value,
            "doc_date" => f.doc_date = value,
            "supplier" => f.supplier = value,
            "description" => f.description = value,
            "amount" => f.amount = value,
            "vat" => f.vat = value,
            _ => {}
        }
    }
    let Some((original, bytes)) = file else {
        flash::error(&session, "Kies een bestand of maak een foto.").await?;
        return Ok(redirect(&back));
    };
    let meta = match doc_store::validate_meta(&f) {
        Ok(m) => m,
        Err(e) => {
            let msg = e.values().cloned().collect::<Vec<_>>().join(" ");
            flash::error(&session, &msg).await?;
            return Ok(redirect(&back));
        }
    };
    let doc_id = match doc_store::store(
        &st.pool,
        &st.cfg.data_dir,
        company.id,
        &original,
        &bytes,
        &meta,
        user.id,
    )
    .await
    {
        Ok(d) => d,
        Err(StoreError::Duplicate {
            id,
            archived: false,
        }) => id,
        Err(StoreError::Duplicate { archived: true, .. }) => {
            flash::error(&session, "Dit bestand staat al in het archief als gearchiveerd document. Zet het eerst terug bij Documenten.").await?;
            return Ok(redirect(&back));
        }
        Err(StoreError::App(e)) => return Err(e),
    };
    let mut tx = st.pool.begin().await?;
    let t = super::get_tx(&mut tx, company.id, id).await?;
    let amount = link_existing_document(&mut tx, company.id, &t, doc_id, "", user.id).await?;
    tx.commit().await?;
    flash::ok(
        &session,
        &format!(
            "Document opgeslagen en gekoppeld ({}).",
            format::amount(amount)
        ),
    )
    .await?;
    after_action(&st, company.id, t.id).await
}

#[derive(Deserialize)]
pub struct IgnoreForm {
    #[serde(default)]
    reason: String,
    #[serde(default)]
    note: String,
}

#[derive(Serialize)]
struct IgnoredRow<'a> {
    ignored_reason: Option<&'a str>,
    ignored_note: &'a str,
    ignored_at: Option<&'a str>,
}

pub async fn ignore(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
    Form(f): Form<IgnoreForm>,
) -> AppResult<Response> {
    let back = format!("/bank/transacties/{id}");
    let mut tx = st.pool.begin().await?;
    let t = super::get_tx(&mut tx, company.id, id).await?;
    if !IGNORE_REASONS.iter().any(|(k, _)| *k == f.reason) {
        drop(tx);
        flash::error(&session, "Kies een reden.").await?;
        return Ok(redirect(&back));
    }
    let note = f.note.trim();
    if f.reason == "anders" && note.is_empty() {
        drop(tx);
        flash::error(&session, "Licht 'anders' kort toe.").await?;
        return Ok(redirect(&back));
    }
    if t.linked_cents > 0 {
        drop(tx);
        flash::error(
            &session,
            "Deze transactie is (deels) gekoppeld. Ontkoppel eerst.",
        )
        .await?;
        return Ok(redirect(&back));
    }
    let now = db::now();
    sqlx::query!(
        "UPDATE bank_transactions SET ignored_reason = ?, ignored_note = ?, ignored_at = ?, updated_at = ?
         WHERE id = ? AND company_id = ?",
        f.reason,
        note,
        now,
        now,
        t.id,
        company.id
    )
    .execute(&mut *tx)
    .await?;
    audit::record_update(
        &mut tx,
        Some(user.id),
        "bank_transactions",
        t.id,
        &IgnoredRow {
            ignored_reason: t.ignored_reason.as_deref(),
            ignored_note: &t.ignored_note,
            ignored_at: t.ignored_at.as_deref(),
        },
        &IgnoredRow {
            ignored_reason: Some(&f.reason),
            ignored_note: note,
            ignored_at: Some(&now),
        },
    )
    .await?;
    tx.commit().await?;
    flash::ok(
        &session,
        &format!(
            "Genegeerd: {}.",
            super::ignore_label(&f.reason).to_lowercase()
        ),
    )
    .await?;
    after_action(&st, company.id, t.id).await
}

pub async fn unignore(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let mut tx = st.pool.begin().await?;
    let t = super::get_tx(&mut tx, company.id, id).await?;
    if t.ignored_at.is_none() {
        return Ok(redirect(&format!("/bank/transacties/{id}")));
    }
    let now = db::now();
    sqlx::query!(
        "UPDATE bank_transactions SET ignored_reason = NULL, ignored_note = '', ignored_at = NULL, updated_at = ?
         WHERE id = ? AND company_id = ?",
        now,
        t.id,
        company.id
    )
    .execute(&mut *tx)
    .await?;
    audit::record_update(
        &mut tx,
        Some(user.id),
        "bank_transactions",
        t.id,
        &IgnoredRow {
            ignored_reason: t.ignored_reason.as_deref(),
            ignored_note: &t.ignored_note,
            ignored_at: t.ignored_at.as_deref(),
        },
        &IgnoredRow {
            ignored_reason: None,
            ignored_note: "",
            ignored_at: None,
        },
    )
    .await?;
    tx.commit().await?;
    flash::ok(&session, "De transactie staat weer bij 'nog te koppelen'.").await?;
    Ok(redirect(&format!("/bank/transacties/{id}")))
}

pub async fn unlink(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(link_id): Path<i64>,
) -> AppResult<Response> {
    let mut tx = st.pool.begin().await?;
    let l = sqlx::query!(
        r#"SELECT bank_transaction_id, payment_id, payment_created AS "payment_created: bool"
           FROM bank_links WHERE id = ? AND company_id = ? AND archived_at IS NULL"#,
        link_id,
        company.id
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound)?;
    let now = db::now();
    sqlx::query!(
        "UPDATE bank_links SET archived_at = ?, updated_at = ? WHERE id = ?",
        now,
        now,
        link_id
    )
    .execute(&mut *tx)
    .await?;
    audit::record_archive(
        &mut tx,
        Some(user.id),
        "bank_links",
        link_id,
        None,
        Some(&now),
    )
    .await?;
    if let (Some(pid), true) = (l.payment_id, l.payment_created) {
        let n = sqlx::query!(
            "UPDATE payments SET archived_at = ?, updated_at = ? WHERE id = ? AND archived_at IS NULL",
            now,
            now,
            pid
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n == 1 {
            audit::record_archive(&mut tx, Some(user.id), "payments", pid, None, Some(&now))
                .await?;
        }
    }
    tx.commit().await?;
    flash::ok(
        &session,
        if l.payment_created {
            "Ontkoppeld; de betaling op de factuur is ook verwijderd (bewaard in het archief)."
        } else {
            "Ontkoppeld."
        },
    )
    .await?;
    Ok(redirect(&format!(
        "/bank/transacties/{}",
        l.bank_transaction_id
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_amounts() {
        assert_eq!(link_amount("", 500, 1000).unwrap(), 500);
        assert_eq!(link_amount("2,50", 500, 1000).unwrap(), 250);
        assert_eq!(link_amount("-2,50", 500, 1000).unwrap(), 250);
        assert!(link_amount("20,00", 500, 1000).is_err());
        assert!(link_amount("0", 500, 1000).is_err());
        assert!(link_amount("abc", 500, 1000).is_err());
    }
}

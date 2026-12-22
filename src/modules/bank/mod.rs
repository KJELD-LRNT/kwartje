//! Bank (phase 7): import CAMT.053 statements, match transactions to
//! invoices and documents (or ignore them with a reason), track how current
//! the import is, and export a month for the accountant.
//!
//! Imported transactions are immutable; links are archived, never deleted.
//! Whether a transaction is open, matched or ignored is derived.

pub mod import;
pub mod month;
pub mod transactions;

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::Router;
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};
use time::Date;

use crate::bank::{self, Freshness};
use crate::format;
use crate::web::{AppError, AppResult, AppState};

pub fn router() -> Router<AppState> {
    let upload_limit = DefaultBodyLimit::max(bank::MAX_FILE_BYTES + 256 * 1024);
    Router::new()
        .route("/bank", get(transactions::list_page))
        .route(
            "/bank/importeren",
            get(import::page).post(import::upload).layer(upload_limit),
        )
        .route("/bank/transacties/{id}", get(transactions::show_page))
        .route(
            "/bank/transacties/{id}/factuur",
            post(transactions::link_invoice),
        )
        .route(
            "/bank/transacties/{id}/document",
            post(transactions::link_document),
        )
        .route(
            "/bank/transacties/{id}/uploaden",
            post(transactions::upload_document).layer(DefaultBodyLimit::max(
                crate::documents::MAX_UPLOAD_BYTES + 256 * 1024,
            )),
        )
        .route("/bank/transacties/{id}/negeren", post(transactions::ignore))
        .route(
            "/bank/transacties/{id}/niet-negeren",
            post(transactions::unignore),
        )
        .route(
            "/bank/koppelingen/{id}/ontkoppelen",
            post(transactions::unlink),
        )
        .route("/bank/maand/{month}/export.zip", get(month::export_zip))
        .route(
            "/bank/maand/{month}/aangeleverd",
            post(month::mark_delivered),
        )
}

/// An IBAN as stored on a company (`NL91 ABNA ...`) in compact form.
pub fn companies_iban(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_uppercase()
}

// ---------- ignore reasons ----------

pub const IGNORE_REASONS: &[(&str, &str)] = &[
    ("bankkosten", "Bankkosten"),
    ("belasting", "Belasting"),
    ("prive", "Privé"),
    ("eigen_rekening", "Eigen rekening"),
    ("anders", "Anders"),
];

pub fn ignore_label(r: &str) -> &'static str {
    IGNORE_REASONS
        .iter()
        .find(|(k, _)| *k == r)
        .map(|(_, l)| *l)
        .unwrap_or("Anders")
}

// ---------- accounts ----------

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Account {
    pub id: i64,
    pub company_id: i64,
    pub iban: String,
    pub name: String,
}

pub async fn accounts(pool: &SqlitePool, company_id: i64) -> AppResult<Vec<Account>> {
    Ok(sqlx::query_as!(
        Account,
        r#"SELECT id AS "id!", company_id, iban, name FROM bank_accounts
           WHERE company_id = ? AND archived_at IS NULL ORDER BY id"#,
        company_id
    )
    .fetch_all(pool)
    .await?)
}

// ---------- transactions ----------

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Transaction {
    pub id: i64,
    pub company_id: i64,
    pub bank_account_id: i64,
    pub bank_import_id: i64,
    pub booking_date: String,
    pub value_date: Option<String>,
    pub amount_cents: i64,
    pub counterparty_name: String,
    pub counterparty_iban: String,
    pub description: String,
    pub end_to_end_id: String,
    pub bank_reference: String,
    pub batch_details_json: Option<String>,
    pub ignored_reason: Option<String>,
    pub ignored_note: String,
    pub ignored_at: Option<String>,
    /// Sum of active links (always positive).
    pub linked_cents: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxStatus {
    Open,
    Partial,
    Matched,
    Ignored,
}

impl Transaction {
    pub fn abs_cents(&self) -> i64 {
        self.amount_cents.abs()
    }
    pub fn remaining_cents(&self) -> i64 {
        (self.abs_cents() - self.linked_cents).max(0)
    }
    pub fn is_incoming(&self) -> bool {
        self.amount_cents > 0
    }
    pub fn status(&self) -> TxStatus {
        if self.ignored_at.is_some() {
            TxStatus::Ignored
        } else if self.linked_cents >= self.abs_cents() {
            TxStatus::Matched
        } else if self.linked_cents > 0 {
            TxStatus::Partial
        } else {
            TxStatus::Open
        }
    }
    pub fn is_done(&self) -> bool {
        matches!(self.status(), TxStatus::Matched | TxStatus::Ignored)
    }
    pub fn status_label(&self) -> &'static str {
        match self.status() {
            TxStatus::Open => "Nog te koppelen",
            TxStatus::Partial => "Deels gekoppeld",
            TxStatus::Matched => "Gekoppeld",
            TxStatus::Ignored => "Genegeerd",
        }
    }
    pub fn status_css(&self) -> &'static str {
        match self.status() {
            TxStatus::Open => "open",
            TxStatus::Partial => "deels",
            TxStatus::Matched => "gekoppeld",
            TxStatus::Ignored => "genegeerd",
        }
    }
    pub fn ignored_label(&self) -> &'static str {
        self.ignored_reason
            .as_deref()
            .map(ignore_label)
            .unwrap_or("")
    }
    pub fn counterparty_label(&self) -> &str {
        if self.counterparty_name.is_empty() {
            "—"
        } else {
            &self.counterparty_name
        }
    }
    pub fn batch(&self) -> Vec<bank::BatchPart> {
        self.batch_details_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<Vec<BatchPartRow>>(j).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|p| bank::BatchPart {
                name: p.name,
                iban: p.iban,
                amount_cents: p.amount_cents,
                description: p.description,
                end_to_end_id: p.end_to_end_id,
            })
            .collect()
    }
}

#[derive(serde::Deserialize)]
struct BatchPartRow {
    #[serde(default)]
    name: String,
    #[serde(default)]
    iban: String,
    #[serde(default)]
    amount_cents: i64,
    #[serde(default)]
    description: String,
    #[serde(default)]
    end_to_end_id: String,
}

const TX_COLUMNS: &str = "t.id, t.company_id, t.bank_account_id, t.bank_import_id, t.booking_date,
    t.value_date, t.amount_cents, t.counterparty_name, t.counterparty_iban, t.description,
    t.end_to_end_id, t.bank_reference, t.batch_details_json, t.ignored_reason, t.ignored_note,
    t.ignored_at,
    COALESCE((SELECT SUM(l.amount_cents) FROM bank_links l
              WHERE l.bank_transaction_id = t.id AND l.archived_at IS NULL), 0) AS linked_cents";

pub async fn get_tx(
    conn: &mut SqliteConnection,
    company_id: i64,
    id: i64,
) -> AppResult<Transaction> {
    // Safe: TX_COLUMNS is a constant.
    sqlx::query_as::<_, Transaction>(sqlx::AssertSqlSafe(format!(
        "SELECT {TX_COLUMNS} FROM bank_transactions t WHERE t.id = ? AND t.company_id = ?"
    )))
    .bind(id)
    .bind(company_id)
    .fetch_optional(conn)
    .await?
    .ok_or(AppError::NotFound)
}

/// Transactions of a company booked between `from` and `to` (inclusive),
/// newest first.
pub async fn list_tx(
    pool: &SqlitePool,
    company_id: i64,
    from: Date,
    to: Date,
) -> AppResult<Vec<Transaction>> {
    // Safe: TX_COLUMNS is a constant.
    Ok(
        sqlx::query_as::<_, Transaction>(sqlx::AssertSqlSafe(format!(
            "SELECT {TX_COLUMNS} FROM bank_transactions t
         WHERE t.company_id = ? AND t.booking_date BETWEEN ? AND ?
         ORDER BY t.booking_date DESC, t.id DESC"
        )))
        .bind(company_id)
        .bind(format::iso_date(from))
        .bind(format::iso_date(to))
        .fetch_all(pool)
        .await?,
    )
}

/// The oldest not-yet-handled transaction of the company, after `after`
/// (for "volgende").
pub async fn next_open(pool: &SqlitePool, company_id: i64, after: i64) -> AppResult<Option<i64>> {
    // Safe: TX_COLUMNS is a constant.
    let rows = sqlx::query_as::<_, Transaction>(sqlx::AssertSqlSafe(format!(
        "SELECT {TX_COLUMNS} FROM bank_transactions t
         WHERE t.company_id = ? AND t.ignored_at IS NULL AND t.id <> ?
         ORDER BY t.booking_date, t.id"
    )))
    .bind(company_id)
    .bind(after)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().find(|t| !t.is_done()).map(|t| t.id))
}

// ---------- links ----------

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Link {
    pub id: i64,
    pub bank_transaction_id: i64,
    pub invoice_id: Option<i64>,
    pub document_id: Option<i64>,
    pub payment_id: Option<i64>,
    pub payment_created: bool,
    pub amount_cents: i64,
    pub archived_at: Option<String>,
    pub created_at: String,
    /// Invoice number, or document supplier/description.
    pub label: String,
    pub booking_date: String,
}

pub async fn links_of_tx(pool: &SqlitePool, tx_id: i64) -> AppResult<Vec<Link>> {
    Ok(sqlx::query_as!(
        Link,
        r#"SELECT l.id AS "id!", l.bank_transaction_id, l.invoice_id, l.document_id, l.payment_id,
                  l.payment_created AS "payment_created: bool", l.amount_cents, l.archived_at,
                  l.created_at,
                  COALESCE(i.number, d.supplier, d.description, d.original_name, '') AS "label!: String",
                  t.booking_date
           FROM bank_links l
           JOIN bank_transactions t ON t.id = l.bank_transaction_id
           LEFT JOIN invoices i ON i.id = l.invoice_id
           LEFT JOIN documents d ON d.id = l.document_id
           WHERE l.bank_transaction_id = ? AND l.archived_at IS NULL
           ORDER BY l.id"#,
        tx_id
    )
    .fetch_all(pool)
    .await?)
}

/// Active links to an invoice or a document (for their own pages).
pub async fn links_to(
    pool: &SqlitePool,
    company_id: i64,
    invoice_id: Option<i64>,
    document_id: Option<i64>,
) -> AppResult<Vec<Link>> {
    Ok(sqlx::query_as!(
        Link,
        r#"SELECT l.id AS "id!", l.bank_transaction_id, l.invoice_id, l.document_id, l.payment_id,
                  l.payment_created AS "payment_created: bool", l.amount_cents, l.archived_at,
                  l.created_at,
                  COALESCE(NULLIF(t.counterparty_name, ''), t.description) AS "label!: String",
                  t.booking_date
           FROM bank_links l
           JOIN bank_transactions t ON t.id = l.bank_transaction_id
           WHERE l.company_id = ? AND l.archived_at IS NULL
             AND (l.invoice_id = ? OR l.document_id = ?)
           ORDER BY t.booking_date"#,
        company_id,
        invoice_id,
        document_id
    )
    .fetch_all(pool)
    .await?)
}

// ---------- tracker ----------

pub struct Tracker {
    pub iban: String,
    pub name: String,
    pub last_to: Option<String>,
    pub ago: String,
    pub freshness: Freshness,
    pub to_match: i64,
    /// Closing balance of the latest statement (CAMT.053 `CLBD`), and the
    /// date it is from; None when that statement had no balance.
    pub balance_cents: Option<i64>,
    pub balance_date: Option<String>,
}

impl Tracker {
    /// Card border on the dashboard and the bank page.
    pub fn card_css(&self) -> &'static str {
        match self.freshness {
            Freshness::Groen => "good",
            Freshness::Oranje => "attention",
            Freshness::Rood => "alarm",
        }
    }
    pub fn badge_css(&self) -> &'static str {
        match self.freshness {
            Freshness::Groen => "ok",
            Freshness::Oranje => "warn",
            Freshness::Rood => "bad",
        }
    }
    pub fn label(&self) -> &'static str {
        self.freshness.label()
    }
}

/// One tracker per bank account of the company. With no account yet, one
/// red tracker without IBAN ("nog nooit geïmporteerd").
pub async fn trackers(pool: &SqlitePool, company_id: i64, today: Date) -> AppResult<Vec<Tracker>> {
    let rows = sqlx::query!(
        r#"SELECT a.id AS "id!", a.iban, a.name,
                  (SELECT MAX(period_to) FROM bank_imports i WHERE i.bank_account_id = a.id) AS "last_to: String",
                  (SELECT MAX(created_at) FROM bank_imports i WHERE i.bank_account_id = a.id) AS "last_at: String",
                  (SELECT closing_balance_cents FROM bank_imports i WHERE i.bank_account_id = a.id
                   ORDER BY period_to DESC, id DESC LIMIT 1) AS "balance: i64"
           FROM bank_accounts a WHERE a.company_id = ? AND a.archived_at IS NULL ORDER BY a.id"#,
        company_id
    )
    .fetch_all(pool)
    .await?;
    let to_match = count_to_match(pool, company_id).await?;
    if rows.is_empty() {
        return Ok(vec![Tracker {
            iban: String::new(),
            name: String::new(),
            last_to: None,
            ago: String::new(),
            freshness: Freshness::Rood,
            to_match,
            balance_cents: None,
            balance_date: None,
        }]);
    }
    let mut out = Vec::new();
    for r in rows {
        let last = r.last_to.as_deref().and_then(format::parse_iso_date);
        out.push(Tracker {
            iban: crate::validate::iban(&r.iban).unwrap_or(r.iban),
            name: r.name,
            ago: r
                .last_at
                .as_deref()
                .and_then(|ts| {
                    time::OffsetDateTime::parse(ts, &time::format_description::well_known::Rfc3339)
                        .ok()
                })
                .map(|t| bank::days_ago(today, format::to_amsterdam(t).date()))
                .unwrap_or_default(),
            balance_date: r.balance.and(r.last_to.clone()),
            balance_cents: r.balance,
            last_to: r.last_to,
            freshness: bank::freshness(today, last),
            to_match,
        });
    }
    Ok(out)
}

/// Transactions of the company that are neither fully linked nor ignored.
pub async fn count_to_match(pool: &SqlitePool, company_id: i64) -> AppResult<i64> {
    Ok(sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "n!: i64" FROM bank_transactions t
           WHERE t.company_id = ? AND t.ignored_at IS NULL
             AND ABS(t.amount_cents) > COALESCE((SELECT SUM(l.amount_cents) FROM bank_links l
                  WHERE l.bank_transaction_id = t.id AND l.archived_at IS NULL), 0)"#,
        company_id
    )
    .fetch_one(pool)
    .await?)
}

/// Outgoing transactions between `from` and `to` without any document (not
/// ignored, no active link). A refund is covered by its credit note.
pub async fn count_without_document(
    pool: &SqlitePool,
    company_id: i64,
    from: Date,
    to: Date,
) -> AppResult<i64> {
    let (f, t) = (format::iso_date(from), format::iso_date(to));
    Ok(sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "n!: i64" FROM bank_transactions t
           WHERE t.company_id = ? AND t.amount_cents < 0 AND t.ignored_at IS NULL
             AND t.booking_date BETWEEN ? AND ?
             AND NOT EXISTS (SELECT 1 FROM bank_links l WHERE l.bank_transaction_id = t.id
                             AND l.archived_at IS NULL)"#,
        company_id,
        f,
        t
    )
    .fetch_one(pool)
    .await?)
}

/// `2027-01` → first and last day of that month.
pub fn month_range(m: &str) -> Option<(Date, Date)> {
    let (y, mm) = m.split_once('-')?;
    if y.len() != 4 || mm.len() != 2 {
        return None;
    }
    let month = time::Month::try_from(mm.parse::<u8>().ok()?).ok()?;
    let first = Date::from_calendar_date(y.parse().ok()?, month, 1).ok()?;
    let last = Date::from_calendar_date(
        first.year(),
        month,
        time::util::days_in_month(month, first.year()),
    )
    .ok()?;
    Some((first, last))
}

pub fn month_key(d: Date) -> String {
    format!("{:04}-{:02}", d.year(), u8::from(d.month()))
}

/// `januari 2027`
pub fn month_label(m: &str) -> String {
    month_range(m)
        .map(|(f, _)| format!("{} {}", format::month_name(f.month()), f.year()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    #[test]
    fn months() {
        assert_eq!(
            month_range("2027-02"),
            Some((date!(2027 - 02 - 01), date!(2027 - 02 - 28)))
        );
        assert_eq!(month_range("2028-02").unwrap().1, date!(2028 - 02 - 29));
        assert_eq!(month_range("2027-13"), None);
        assert_eq!(month_range("27-01"), None);
        assert_eq!(month_key(date!(2027 - 03 - 15)), "2027-03");
        assert_eq!(month_label("2027-01"), "januari 2027");
    }
}

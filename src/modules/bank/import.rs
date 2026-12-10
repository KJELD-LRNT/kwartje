//! Import a CAMT.053 statement (or a zip of them). The account must belong
//! to the active company; known transactions are skipped; the original file
//! is kept next to the other documents.

use askama::Template;
use askama_web::WebTemplate;
use axum::extract::{Multipart, State};
use axum::response::Response;
use serde::Serialize;
use tower_sessions::Session;

use super::companies_iban;
use crate::bank::{self, Statement};
use crate::modules::companies::{Company, CurrentCompany};
use crate::web::error::redirect;
use crate::web::filters;
use crate::web::layout::{AuthUser, Layout, Page};
use crate::web::{flash, AppError, AppResult, AppState};
use crate::{audit, db, format};

#[derive(Serialize, sqlx::FromRow)]
pub struct ImportRow {
    pub id: i64,
    pub iban: String,
    pub original_name: String,
    pub period_from: String,
    pub period_to: String,
    pub opening_balance_cents: Option<i64>,
    pub closing_balance_cents: Option<i64>,
    pub tx_new: i64,
    pub tx_duplicate: i64,
    pub created_at: String,
}

#[derive(Template, WebTemplate)]
#[template(path = "bank/import.html")]
pub struct ImportPage {
    l: Layout,
    company: Company,
    imports: Vec<ImportRow>,
}

pub async fn page(
    State(st): State<AppState>,
    Page(l): Page,
    CurrentCompany(company): CurrentCompany,
) -> AppResult<ImportPage> {
    let imports = sqlx::query_as!(
        ImportRow,
        r#"SELECT i.id AS "id!", a.iban, i.original_name, i.period_from, i.period_to,
                  i.opening_balance_cents, i.closing_balance_cents, i.tx_new, i.tx_duplicate,
                  i.created_at
           FROM bank_imports i JOIN bank_accounts a ON a.id = i.bank_account_id
           WHERE i.company_id = ? ORDER BY i.id DESC LIMIT 24"#,
        company.id
    )
    .fetch_all(&st.pool)
    .await?;
    Ok(ImportPage {
        l,
        company,
        imports,
    })
}

/// What one statement file added.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub new: i64,
    pub duplicate: i64,
    pub already_imported: bool,
    pub gap: bool,
}

#[derive(Serialize)]
struct AccountRow<'a> {
    company_id: i64,
    iban: &'a str,
    name: &'a str,
}

#[derive(Serialize)]
struct ImportAudit<'a> {
    bank_account_id: i64,
    file_path: &'a str,
    sha256: &'a str,
    original_name: &'a str,
    period_from: &'a str,
    period_to: &'a str,
    opening_balance_cents: Option<i64>,
    closing_balance_cents: Option<i64>,
}

#[derive(Serialize)]
struct TxAudit<'a> {
    bank_import_id: i64,
    booking_date: &'a str,
    amount_cents: i64,
    counterparty_name: &'a str,
    counterparty_iban: &'a str,
    description: &'a str,
}

/// The bank account of the company for this IBAN. Created on the first
/// import when it is the company's own IBAN; any other account is refused.
async fn account_for(
    conn: &mut sqlx::SqliteConnection,
    company: &Company,
    iban: &str,
    by: i64,
) -> AppResult<i64> {
    if let Some(id) = sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM bank_accounts WHERE company_id = ? AND iban = ? AND archived_at IS NULL"#,
        company.id,
        iban
    )
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(id);
    }
    let pretty = crate::validate::iban(iban).unwrap_or_else(|_| iban.to_string());
    if companies_iban(&company.iban) != iban {
        let other: Option<String> = sqlx::query_scalar!(
            "SELECT c.name FROM bank_accounts a JOIN companies c ON c.id = a.company_id
             WHERE a.iban = ? AND a.company_id <> ?",
            iban,
            company.id
        )
        .fetch_optional(&mut *conn)
        .await?;
        return Err(AppError::BadRequest(match other {
            Some(_) => format!(
                "Rekening {pretty} hoort bij een ander bedrijf. Kies dat bedrijf rechtsboven en importeer het bestand daar."
            ),
            None => format!(
                "Rekening {pretty} is niet de rekening van {}. Vul het IBAN in bij de bedrijfsgegevens als dit de zakelijke rekening is.",
                company.name
            ),
        }));
    }
    let now = db::now();
    let name = "Zakelijke rekening";
    let id = sqlx::query!(
        "INSERT INTO bank_accounts (company_id, iban, name, created_at, updated_at, created_by)
         VALUES (?, ?, ?, ?, ?, ?)",
        company.id,
        iban,
        name,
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
        "bank_accounts",
        id,
        &AccountRow {
            company_id: company.id,
            iban,
            name,
        },
    )
    .await?;
    Ok(id)
}

/// Store one parsed statement: account check, whole-file duplicate check,
/// original file on disk, transactions (known ones skipped).
pub async fn import_statement(
    pool: &sqlx::SqlitePool,
    data_dir: &std::path::Path,
    company: &Company,
    original_name: &str,
    xml: &[u8],
    s: &Statement,
    by: i64,
) -> AppResult<Outcome> {
    let sha = crate::export::sha256_hex(xml);
    let mut tx = pool.begin().await?;
    let account_id = account_for(&mut tx, company, &s.iban, by).await?;
    let seen = sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM bank_imports WHERE bank_account_id = ? AND sha256 = ?"#,
        account_id,
        sha
    )
    .fetch_optional(&mut *tx)
    .await?;
    if seen.is_some() {
        return Ok(Outcome {
            already_imported: true,
            ..Outcome::default()
        });
    }
    // Continuity with the import that ends last before this one starts.
    let from_s = format::iso_date(s.from);
    let prev = sqlx::query!(
        r#"SELECT period_to, closing_balance_cents FROM bank_imports
           WHERE bank_account_id = ? AND period_to < ?
           ORDER BY period_to DESC, id DESC LIMIT 1"#,
        account_id,
        from_s
    )
    .fetch_optional(&mut *tx)
    .await?;
    let covered: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "n!: i64" FROM bank_imports
           WHERE bank_account_id = ? AND period_from <= ? AND period_to >= ?"#,
        account_id,
        from_s,
        from_s
    )
    .fetch_one(&mut *tx)
    .await?;
    let gap = covered == 0
        && prev.as_ref().is_some_and(|p| {
            bank::balance_gap(
                p.closing_balance_cents,
                s.opening_cents,
                format::parse_iso_date(&p.period_to),
                s.from,
            )
        });

    let now = db::now();
    let to_s = format::iso_date(s.to);
    let pending = format!("pending/bank-{sha}");
    let original: String = original_name.chars().take(200).collect();
    let import_id = sqlx::query!(
        "INSERT INTO bank_imports (company_id, bank_account_id, file_path, sha256, original_name,
                                   period_from, period_to, opening_balance_cents, closing_balance_cents,
                                   created_at, updated_at, created_by)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        company.id,
        account_id,
        pending,
        sha,
        original,
        from_s,
        to_s,
        s.opening_cents,
        s.closing_cents,
        now,
        now,
        by
    )
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    let rel = crate::documents::path(
        company.id,
        s.to,
        "bank",
        import_id,
        &crate::documents::safe_name(&original, "xml"),
    );
    sqlx::query!(
        "UPDATE bank_imports SET file_path = ? WHERE id = ?",
        rel,
        import_id
    )
    .execute(&mut *tx)
    .await?;
    audit::record_insert(
        &mut tx,
        Some(by),
        "bank_imports",
        import_id,
        &ImportAudit {
            bank_account_id: account_id,
            file_path: &rel,
            sha256: &sha,
            original_name: &original,
            period_from: &from_s,
            period_to: &to_s,
            opening_balance_cents: s.opening_cents,
            closing_balance_cents: s.closing_cents,
        },
    )
    .await?;

    let mut out = Outcome {
        gap,
        ..Outcome::default()
    };
    for (e, key) in s.entries.iter().zip(bank::dedup_keys(s)) {
        let booking = format::iso_date(e.booking_date);
        let value = e.value_date.map(format::iso_date);
        let batch = if e.batch.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&e.batch).map_err(|e| AppError::Internal(e.into()))?)
        };
        let id = sqlx::query!(
            "INSERT INTO bank_transactions (company_id, bank_account_id, bank_import_id, booking_date,
                 value_date, amount_cents, counterparty_name, counterparty_iban, description,
                 end_to_end_id, bank_reference, dedup_key, batch_details_json,
                 created_at, updated_at, created_by)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (bank_account_id, dedup_key) DO NOTHING",
            company.id,
            account_id,
            import_id,
            booking,
            value,
            e.amount_cents,
            e.counterparty_name,
            e.counterparty_iban,
            e.description,
            e.end_to_end_id,
            e.bank_reference,
            key,
            batch,
            now,
            now,
            by
        )
        .execute(&mut *tx)
        .await?;
        if id.rows_affected() == 0 {
            out.duplicate += 1;
            continue;
        }
        out.new += 1;
        audit::record_insert(
            &mut tx,
            Some(by),
            "bank_transactions",
            id.last_insert_rowid(),
            &TxAudit {
                bank_import_id: import_id,
                booking_date: &booking,
                amount_cents: e.amount_cents,
                counterparty_name: &e.counterparty_name,
                counterparty_iban: &e.counterparty_iban,
                description: &e.description,
            },
        )
        .await?;
    }
    sqlx::query!(
        "UPDATE bank_imports SET tx_new = ?, tx_duplicate = ? WHERE id = ?",
        out.new,
        out.duplicate,
        import_id
    )
    .execute(&mut *tx)
    .await?;

    // The file last, then commit; a failed commit removes the file again.
    let abs = data_dir.join(&rel);
    let dir = abs.parent().expect("has parent").to_path_buf();
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".bank-{import_id}.tmp"));
        std::fs::write(&tmp, xml)?;
        std::fs::rename(&tmp, &abs)
    };
    write().map_err(|e| AppError::Internal(anyhow::anyhow!("bankbestand opslaan: {e}")))?;
    if let Err(e) = tx.commit().await {
        let _ = std::fs::remove_file(&abs);
        return Err(e.into());
    }
    Ok(out)
}

pub async fn upload(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    mut multipart: Multipart,
) -> AppResult<Response> {
    let too_big = || {
        AppError::BadRequest(
            "Het bestand is te groot (max. 20 MB) of de upload is afgebroken.".into(),
        )
    };
    let mut file: Option<(String, Vec<u8>)> = None;
    while let Some(field) = multipart.next_field().await.map_err(|_| too_big())? {
        if field.name() == Some("file") {
            let name = field.file_name().unwrap_or("afschrift.xml").to_string();
            let bytes = field.bytes().await.map_err(|_| too_big())?;
            if !bytes.is_empty() {
                file = Some((name, bytes.to_vec()));
            }
        }
    }
    let back = "/bank/importeren";
    let Some((name, bytes)) = file else {
        flash::error(&session, "Kies een CAMT.053-bestand (.xml of .zip).").await?;
        return Ok(redirect(back));
    };
    if bytes.len() > bank::MAX_FILE_BYTES {
        flash::error(&session, "Het bestand is te groot (max. 20 MB).").await?;
        return Ok(redirect(back));
    }
    let files = match bank::unpack(&name, &bytes) {
        Ok(f) => f,
        Err(e) => {
            flash::error(&session, &e.to_string()).await?;
            return Ok(redirect(back));
        }
    };
    // Parse everything first, so a broken file in a zip imports nothing.
    let mut parsed = Vec::new();
    for (n, xml) in files {
        match bank::parse_camt053(&xml) {
            Ok(s) => parsed.push((n, xml, s)),
            Err(e) => {
                flash::error(&session, &format!("{n}: {e}")).await?;
                return Ok(redirect(back));
            }
        }
    }
    let (mut new, mut dup, mut seen, mut gaps) = (0, 0, 0, 0);
    let mut last_to = None;
    for (n, xml, s) in &parsed {
        match import_statement(&st.pool, &st.cfg.data_dir, &company, n, xml, s, user.id).await {
            Ok(o) => {
                new += o.new;
                dup += o.duplicate;
                seen += i64::from(o.already_imported);
                gaps += i64::from(o.gap);
                last_to = last_to.max(Some(s.to));
            }
            Err(AppError::BadRequest(m)) => {
                flash::error(&session, &m).await?;
                return Ok(redirect(back));
            }
            Err(e) => return Err(e),
        }
    }
    let mut msg = match (new, dup) {
        (0, 0) if seen > 0 => {
            "Dit bestand is al eerder geïmporteerd; er is niets veranderd.".to_string()
        }
        (n, 0) => format!(
            "{n} nieuwe transactie{} geïmporteerd.",
            if n == 1 { "" } else { "s" }
        ),
        (n, d) => format!(
            "{n} nieuwe transactie{} geïmporteerd, {d} al aanwezig.",
            if n == 1 { "" } else { "s" }
        ),
    };
    if let Some(t) = last_to {
        msg.push_str(&format!(" Bijgewerkt tot en met {}.", format::date(t)));
    }
    flash::ok(&session, &msg).await?;
    if gaps > 0 {
        flash::error(
            &session,
            "Let op: het beginsaldo sluit niet aan op de vorige import. Mogelijk ontbreekt er een periode; download die bij de bank en importeer hem ook.",
        )
        .await?;
    }
    Ok(redirect(if new > 0 { "/bank" } else { back }))
}

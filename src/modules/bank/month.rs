//! A month for the accountant: one zip with the transactions, the linked
//! sales and purchase documents and the original statement files; and the
//! "aangeleverd" marker with a warning when the month changes afterwards.

use std::collections::BTreeSet;
use std::io::Write;

use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use sqlx::SqlitePool;
use tower_sessions::Session;

use super::{month_range, Transaction};
use crate::export::spreadsheet_text;
use crate::modules::companies::CurrentCompany;
use crate::web::error::redirect;
use crate::web::layout::AuthUser;
use crate::web::{flash, AppError, AppResult, AppState};
use crate::{audit, db, documents as docs, format};

pub async fn delivered(
    pool: &SqlitePool,
    company_id: i64,
    month: &str,
) -> AppResult<Option<String>> {
    Ok(sqlx::query_scalar!(
        "SELECT delivered_at FROM bank_months WHERE company_id = ? AND month = ?",
        company_id,
        month
    )
    .fetch_optional(pool)
    .await?)
}

/// Did anything in this month change after `at`: new transactions, links
/// made or undone, transactions ignored or put back?
pub async fn changed_since(
    pool: &SqlitePool,
    company_id: i64,
    month: &str,
    at: &str,
) -> AppResult<bool> {
    let pattern = format!("{month}-%");
    let n: i64 = sqlx::query_scalar!(
        r#"SELECT
             (SELECT COUNT(*) FROM bank_transactions t
              WHERE t.company_id = ? AND t.booking_date LIKE ? AND t.updated_at > ?)
           + (SELECT COUNT(*) FROM bank_links l JOIN bank_transactions t ON t.id = l.bank_transaction_id
              WHERE l.company_id = ? AND t.booking_date LIKE ? AND l.updated_at > ?) AS "n!: i64""#,
        company_id,
        pattern,
        at,
        company_id,
        pattern,
        at
    )
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

#[derive(Serialize)]
struct MonthRow<'a> {
    company_id: i64,
    month: &'a str,
    delivered_at: &'a str,
}

pub async fn mark_delivered(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    user: AuthUser,
    session: Session,
    Path(month): Path<String>,
) -> AppResult<Response> {
    if month_range(&month).is_none() {
        return Err(AppError::NotFound);
    }
    let now = db::now();
    let mut tx = st.pool.begin().await?;
    let old = sqlx::query!(
        r#"SELECT id AS "id!", delivered_at FROM bank_months WHERE company_id = ? AND month = ?"#,
        company.id,
        month
    )
    .fetch_optional(&mut *tx)
    .await?;
    match old {
        Some(o) => {
            sqlx::query!(
                "UPDATE bank_months SET delivered_at = ?, delivered_by = ?, updated_at = ? WHERE id = ?",
                now,
                user.id,
                now,
                o.id
            )
            .execute(&mut *tx)
            .await?;
            audit::record_update(
                &mut tx,
                Some(user.id),
                "bank_months",
                o.id,
                &MonthRow {
                    company_id: company.id,
                    month: &month,
                    delivered_at: &o.delivered_at,
                },
                &MonthRow {
                    company_id: company.id,
                    month: &month,
                    delivered_at: &now,
                },
            )
            .await?;
        }
        None => {
            let id = sqlx::query!(
                "INSERT INTO bank_months (company_id, month, delivered_at, delivered_by, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?)",
                company.id,
                month,
                now,
                user.id,
                now,
                now
            )
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();
            audit::record_insert(
                &mut tx,
                Some(user.id),
                "bank_months",
                id,
                &MonthRow {
                    company_id: company.id,
                    month: &month,
                    delivered_at: &now,
                },
            )
            .await?;
        }
    }
    tx.commit().await?;
    flash::ok(
        &session,
        &format!(
            "{} gemarkeerd als aangeleverd bij de boekhouder.",
            super::month_label(&month)
        ),
    )
    .await?;
    Ok(redirect(&format!("/bank?maand={month}&status=alle")))
}

struct LinkedFile {
    tx_id: i64,
    /// Path inside the zip.
    zip_path: String,
    /// Relative to data_dir.
    file_path: String,
    label: String,
}

/// Unique file name inside a folder of the zip.
fn unique(used: &mut BTreeSet<String>, folder: &str, name: String) -> String {
    let mut candidate = format!("{folder}/{name}");
    let mut n = 2;
    while used.contains(&candidate) {
        let (stem, ext) = name.rsplit_once('.').unwrap_or((&name, ""));
        candidate = format!("{folder}/{stem}_{n}.{ext}");
        n += 1;
    }
    used.insert(candidate.clone());
    candidate
}

/// `2027-01-15_Kantoorartikelen_Zo_42,35.pdf`
pub fn purchase_name(doc_date: &str, supplier: &str, amount: Option<i64>, ext: &str) -> String {
    let base = docs::safe_name(&format!("{supplier}.x"), "x");
    let base = base.trim_end_matches(".x");
    let mut name = doc_date.to_string();
    if !supplier.trim().is_empty() && base != "document" {
        name.push('_');
        name.push_str(base);
    }
    if let Some(a) = amount {
        name.push('_');
        name.push_str(&format::decimal(a.abs()));
    }
    format!("{name}.{ext}")
}

fn csv_line(fields: &[String]) -> String {
    let mut out = String::new();
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.push(';');
        }
        if f.contains([';', '"', '\n', '\r']) {
            out.push('"');
            out.push_str(&f.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(f);
        }
    }
    out.push_str("\r\n");
    out
}

fn text(s: &str) -> String {
    spreadsheet_text(s).into_owned()
}

pub async fn build_zip(
    st: &AppState,
    company_id: i64,
    company_name: &str,
    month: &str,
) -> AppResult<Vec<u8>> {
    let (from, to) = month_range(month).ok_or(AppError::NotFound)?;
    let mut txs: Vec<Transaction> = super::list_tx(&st.pool, company_id, from, to).await?;
    txs.reverse();
    let (from_s, to_s) = (format::iso_date(from), format::iso_date(to));

    // Linked invoices (their PDF) and documents.
    let mut used = BTreeSet::new();
    let mut files: Vec<LinkedFile> = Vec::new();
    let inv_rows = sqlx::query!(
        r#"SELECT l.bank_transaction_id AS "tx!", i.number AS "number!", d.file_path, d.mime
           FROM bank_links l
           JOIN bank_transactions t ON t.id = l.bank_transaction_id
           JOIN invoices i ON i.id = l.invoice_id
           LEFT JOIN documents d ON d.id = i.pdf_document_id
           WHERE l.company_id = ? AND l.archived_at IS NULL AND t.booking_date BETWEEN ? AND ?
           ORDER BY t.booking_date, l.id"#,
        company_id,
        from_s,
        to_s
    )
    .fetch_all(&st.pool)
    .await?;
    let mut labels: std::collections::HashMap<i64, Vec<String>> = Default::default();
    for r in inv_rows {
        let entry = labels.entry(r.tx).or_default();
        match r.file_path {
            Some(fp) => {
                let name = docs::safe_name(&format!("{}.pdf", r.number), "pdf");
                let zp = unique(&mut used, "verkoop", name);
                entry.push(format!("Factuur {} ({zp})", r.number));
                files.push(LinkedFile {
                    tx_id: r.tx,
                    zip_path: zp,
                    file_path: fp,
                    label: r.number,
                });
            }
            None => entry.push(format!("Factuur {}", r.number)),
        }
    }
    let doc_rows = sqlx::query!(
        r#"SELECT l.bank_transaction_id AS "tx!", d.id AS "id!", d.file_path, d.doc_date, d.kind,
                  COALESCE(d.supplier, '') AS "supplier!: String", d.amount_cents, d.mime
           FROM bank_links l
           JOIN bank_transactions t ON t.id = l.bank_transaction_id
           JOIN documents d ON d.id = l.document_id
           WHERE l.company_id = ? AND l.archived_at IS NULL AND t.booking_date BETWEEN ? AND ?
           ORDER BY t.booking_date, l.id"#,
        company_id,
        from_s,
        to_s
    )
    .fetch_all(&st.pool)
    .await?;
    for r in doc_rows {
        let ext = r.file_path.rsplit('.').next().unwrap_or("pdf").to_string();
        let name = purchase_name(&r.doc_date, &r.supplier, r.amount_cents, &ext);
        let zp = if files.iter().any(|f| f.file_path == r.file_path) {
            files
                .iter()
                .find(|f| f.file_path == r.file_path)
                .map(|f| f.zip_path.clone())
                .expect("found")
        } else {
            let zp = unique(&mut used, "inkoop", name);
            files.push(LinkedFile {
                tx_id: r.tx,
                zip_path: zp.clone(),
                file_path: r.file_path.clone(),
                label: r.supplier.clone(),
            });
            zp
        };
        labels
            .entry(r.tx)
            .or_default()
            .push(format!("{} ({zp})", docs::kind_label(&r.kind)));
    }

    // transacties.csv
    let mut csv = String::from("\u{feff}");
    csv.push_str(&csv_line(
        &[
            "Datum",
            "Bedrag",
            "Tegenpartij",
            "IBAN tegenpartij",
            "Omschrijving",
            "Status",
            "Gekoppeld aan",
            "Reden genegeerd",
            "Toelichting",
        ]
        .map(String::from),
    ));
    for t in &txs {
        let reason = t.ignored_label().to_string();
        csv.push_str(&csv_line(&[
            format::iso_date(format::parse_iso_date(&t.booking_date).expect("stored")),
            format::decimal(t.amount_cents),
            text(&t.counterparty_name),
            text(&t.counterparty_iban),
            text(&t.description),
            t.status_label().to_string(),
            text(&labels.get(&t.id).map(|v| v.join(", ")).unwrap_or_default()),
            reason,
            text(&t.ignored_note),
        ]));
    }

    // overzicht.csv
    let opening = sqlx::query_scalar!(
        "SELECT opening_balance_cents FROM bank_imports WHERE company_id = ? AND period_from = ?
         ORDER BY id LIMIT 1",
        company_id,
        from_s
    )
    .fetch_optional(&st.pool)
    .await?
    .flatten();
    let closing = sqlx::query_scalar!(
        "SELECT closing_balance_cents FROM bank_imports WHERE company_id = ? AND period_to = ?
         ORDER BY id DESC LIMIT 1",
        company_id,
        to_s
    )
    .fetch_optional(&st.pool)
    .await?
    .flatten();
    let incoming: i64 = txs
        .iter()
        .filter(|t| t.amount_cents > 0)
        .map(|t| t.amount_cents)
        .sum();
    let outgoing: i64 = txs
        .iter()
        .filter(|t| t.amount_cents < 0)
        .map(|t| t.amount_cents)
        .sum();
    let open: Vec<&Transaction> = txs.iter().filter(|t| !t.is_done()).collect();
    let opt = |v: Option<i64>| v.map(format::decimal).unwrap_or_else(|| "onbekend".into());
    let mut ov = String::from("\u{feff}");
    for (k, v) in [
        ("Bedrijf", text(company_name)),
        ("Maand", super::month_label(month)),
        ("Beginsaldo", opt(opening)),
        ("Ontvangen", format::decimal(incoming)),
        ("Uitgegeven", format::decimal(outgoing)),
        ("Eindsaldo", opt(closing)),
        ("Aantal transacties", txs.len().to_string()),
        ("Nog te koppelen", open.len().to_string()),
    ] {
        ov.push_str(&csv_line(&[k.to_string(), v]));
    }
    if !open.is_empty() {
        ov.push_str("\r\n");
        ov.push_str(&csv_line(
            &["Nog te koppelen", "Bedrag", "Tegenpartij", "Omschrijving"].map(String::from),
        ));
        for t in open {
            ov.push_str(&csv_line(&[
                format::iso_date(format::parse_iso_date(&t.booking_date).expect("stored")),
                format::decimal(t.amount_cents),
                text(&t.counterparty_name),
                text(&t.description),
            ]));
        }
    }

    // Original statement files that cover (part of) the month.
    let statements = sqlx::query!(
        "SELECT file_path, original_name FROM bank_imports
         WHERE company_id = ? AND period_from <= ? AND period_to >= ? ORDER BY id",
        company_id,
        to_s,
        from_s
    )
    .fetch_all(&st.pool)
    .await?;

    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        let o = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let err = |e: &dyn std::fmt::Display| AppError::Internal(anyhow::anyhow!("zip: {e}"));
        z.start_file("transacties.csv", o).map_err(|e| err(&e))?;
        z.write_all(csv.as_bytes()).map_err(|e| err(&e))?;
        z.start_file("overzicht.csv", o).map_err(|e| err(&e))?;
        z.write_all(ov.as_bytes()).map_err(|e| err(&e))?;
        for f in &files {
            let bytes = std::fs::read(st.cfg.data_dir.join(&f.file_path)).map_err(|e| {
                AppError::Internal(anyhow::anyhow!(
                    "bestand van {} (transactie {}) ontbreekt: {e}",
                    f.label,
                    f.tx_id
                ))
            })?;
            z.start_file(&f.zip_path, o).map_err(|e| err(&e))?;
            z.write_all(&bytes).map_err(|e| err(&e))?;
        }
        let mut seen = BTreeSet::new();
        for s in statements {
            if let Ok(bytes) = std::fs::read(st.cfg.data_dir.join(&s.file_path)) {
                let name = s
                    .file_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&s.original_name)
                    .to_string();
                let zp = unique(&mut seen, "afschriften", name);
                z.start_file(&zp, o).map_err(|e| err(&e))?;
                z.write_all(&bytes).map_err(|e| err(&e))?;
            }
        }
        z.finish().map_err(|e| err(&e))?;
    }
    Ok(buf.into_inner())
}

pub async fn export_zip(
    State(st): State<AppState>,
    CurrentCompany(company): CurrentCompany,
    Path(month): Path<String>,
) -> AppResult<Response> {
    let bytes = build_zip(&st, company.id, &company.name, &month).await?;
    let slug = docs::safe_name(&format!("{}.x", company.name), "x");
    let slug = slug.trim_end_matches(".x");
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"bank-{slug}-{month}.zip\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purchase_file_names() {
        assert_eq!(
            purchase_name(
                "2027-01-15",
                "Kantoorartikelen & Zo B.V.",
                Some(-4235),
                "pdf"
            ),
            "2027-01-15_Kantoorartikelen_Zo_B_V_42,35.pdf"
        );
        assert_eq!(
            purchase_name("2027-01-15", "", None, "jpg"),
            "2027-01-15.jpg"
        );
        let mut used = BTreeSet::new();
        assert_eq!(unique(&mut used, "inkoop", "a.pdf".into()), "inkoop/a.pdf");
        assert_eq!(
            unique(&mut used, "inkoop", "a.pdf".into()),
            "inkoop/a_2.pdf"
        );
    }

    #[test]
    fn csv_quoting() {
        assert_eq!(
            csv_line(&["a;b".into(), "c\"d".into(), "e".into()]),
            "\"a;b\";\"c\"\"d\";e\r\n"
        );
    }
}

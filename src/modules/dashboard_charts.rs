//! Charts on the dashboard for one year: revenue and costs per month,
//! hours per month and the bank balance at the end of each month.

use sqlx::SqlitePool;
use time::Date;

use super::invoices::list;
use super::reports::{self, month_label};
use crate::format;
use crate::invoice::Status;
use crate::report::{self, Column, Point, MONTHS_SHORT};
use crate::web::AppResult;

/// Drawing width of the two half-width charts (text keeps its size).
const HALF: f64 = 560.0;

pub struct Charts {
    pub year: i32,
    /// Revenue (issued invoices, excl. VAT) and costs (purchase invoices
    /// and receipts, excl. VAT) per month.
    pub finance: String,
    pub revenue_cents: i64,
    pub costs_cents: i64,
    /// Costs documents of the year without an amount (not in the chart).
    pub docs_without_amount: i64,
    pub hours: String,
    pub hours_minutes: i64,
    pub billable_minutes: i64,
    /// Empty when no statement has a closing balance.
    pub bank: String,
    pub bank_last: Option<(i64, String)>,
}

impl Charts {
    pub fn result_cents(&self) -> i64 {
        self.revenue_cents - self.costs_cents
    }
}

/// Month (1–12) of an ISO date in `year`.
fn month_in(iso: &str, year: i32) -> Option<usize> {
    (report::year_of(iso)? == year)
        .then(|| report::month_of(iso))
        .flatten()
}

/// Last day of a month.
fn month_end(year: i32, m: usize) -> String {
    let (y, next) = if m == 12 {
        (year + 1, 1)
    } else {
        (year, m + 1)
    };
    let first_next =
        Date::from_calendar_date(y, time::Month::try_from(next as u8).expect("1..=12"), 1)
            .expect("valid date");
    format::iso_date(first_next - time::Duration::days(1))
}

pub async fn build(pool: &SqlitePool, company_id: i64, year: i32) -> AppResult<Charts> {
    // ---------- revenue and costs ----------
    let mut revenue = [0i64; 12];
    for r in list::rows(pool, company_id, None).await? {
        if r.number.is_none() || r.status == Status::Concept {
            continue;
        }
        if let Some(m) = r.issue_date.as_deref().and_then(|d| month_in(d, year)) {
            revenue[m - 1] += r.subtotal_cents;
        }
    }
    let (from, to) = (format!("{year:04}-01-01"), format!("{year:04}-12-31"));
    let docs = sqlx::query!(
        r#"SELECT doc_date, amount_cents, vat_cents FROM documents
           WHERE company_id = ? AND kind IN ('purchase_invoice', 'receipt')
             AND archived_at IS NULL AND doc_date BETWEEN ? AND ?"#,
        company_id,
        from,
        to
    )
    .fetch_all(pool)
    .await?;
    let mut costs = [0i64; 12];
    let mut docs_without_amount = 0;
    for d in docs {
        let Some(m) = month_in(&d.doc_date, year) else {
            continue;
        };
        match d.amount_cents {
            Some(a) => costs[m - 1] += a - d.vat_cents.unwrap_or(0),
            None => docs_without_amount += 1,
        }
    }
    let has_money = revenue.iter().chain(costs.iter()).any(|v| *v != 0);
    let finance = if has_money {
        let cols: Vec<Column> = (0..12)
            .map(|i| Column {
                label: MONTHS_SHORT[i].into(),
                a: revenue[i],
                b: costs[i],
                title: format!(
                    "{} {year}: omzet {}, kosten {}",
                    month_label(i + 1),
                    format::amount(revenue[i]),
                    format::amount(costs[i])
                ),
                ..Default::default()
            })
            .collect();
        report::pairs_svg(&cols, 100, report::euros)
    } else {
        String::new()
    };

    // ---------- hours ----------
    let mut months = [(0i64, 0i64); 12];
    for e in reports::hours::entries(pool, company_id, year, None).await? {
        if let Some(m) = report::month_of(&e.date) {
            if e.billable {
                months[m - 1].0 += e.minutes;
            } else {
                months[m - 1].1 += e.minutes;
            }
        }
    }
    let hours_minutes: i64 = months.iter().map(|(a, b)| a + b).sum();
    let hours = if hours_minutes > 0 {
        let cols: Vec<Column> = months
            .iter()
            .enumerate()
            .map(|(i, (a, b))| Column {
                label: MONTHS_SHORT[i].into(),
                a: *a,
                b: *b,
                title: format!(
                    "{} {year}: {} uur, waarvan {} declarabel",
                    month_label(i + 1),
                    format::duration(a + b),
                    format::duration(*a)
                ),
                ..Default::default()
            })
            .collect();
        report::columns_svg_w(HALF, &cols, 60, report::hours_short)
    } else {
        String::new()
    };

    // ---------- bank balance ----------
    // Closing balances of all statements up to the end of the year, oldest
    // first. A month's value: per account the latest balance at or before
    // the month's end, summed; months after the last statement stay empty.
    let imports = sqlx::query!(
        r#"SELECT bank_account_id AS "account!", period_to,
                  closing_balance_cents AS "balance!: i64"
           FROM bank_imports
           WHERE company_id = ? AND closing_balance_cents IS NOT NULL AND period_to <= ?
           ORDER BY period_to, id"#,
        company_id,
        to
    )
    .fetch_all(pool)
    .await?;
    let last_month = imports
        .last()
        .and_then(|i| month_in(&i.period_to, year))
        .unwrap_or(0);
    let mut points = Vec::new();
    let mut known: Vec<(i64, i64)> = Vec::new(); // (account, balance)
    let mut next = 0;
    let mut last_to = String::new();
    let mut bank_last = None;
    for m in 1..=12usize {
        let end = month_end(year, m);
        while next < imports.len() && imports[next].period_to <= end {
            let i = &imports[next];
            match known.iter_mut().find(|(a, _)| *a == i.account) {
                Some(k) => k.1 = i.balance,
                None => known.push((i.account, i.balance)),
            }
            last_to.clone_from(&i.period_to);
            next += 1;
        }
        let show = m <= last_month && !known.is_empty();
        let value = show.then(|| known.iter().map(|(_, b)| b).sum::<i64>());
        if let Some(v) = value {
            bank_last = Some((v, last_to.clone()));
        }
        points.push(Point {
            label: MONTHS_SHORT[m - 1].into(),
            value,
            title: match value {
                Some(v) => format!(
                    "Eind {} {year}: {}",
                    month_label(m).to_lowercase(),
                    format::amount(v)
                ),
                None => format!("{} {year}: geen afschrift", month_label(m)),
            },
        });
    }
    let bank = if points.iter().any(|p| p.value.is_some()) {
        report::line_svg(HALF, &points, 100, report::euros)
    } else {
        String::new()
    };

    Ok(Charts {
        year,
        finance,
        revenue_cents: revenue.iter().sum(),
        costs_cents: costs.iter().sum(),
        docs_without_amount,
        hours,
        hours_minutes,
        billable_minutes: months.iter().map(|(a, _)| a).sum(),
        bank,
        bank_last,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_ends() {
        assert_eq!(month_end(2026, 2), "2026-02-28");
        assert_eq!(month_end(2028, 2), "2028-02-29");
        assert_eq!(month_end(2026, 12), "2026-12-31");
        assert_eq!(month_in("2026-11-03", 2026), Some(11));
        assert_eq!(month_in("2025-11-03", 2026), None);
    }
}

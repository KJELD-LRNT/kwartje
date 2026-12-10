//! Reports (phase 8): numbers per company, excl. btw, drafts left out,
//! credit notes negative in their own month, hours billable vs not, CSV, and
//! the read-only boekhouder.

mod common;

use axum::http::StatusCode;
use common::TestApp;
use kwartje::auth::users::{self, Role};

struct Fx {
    app: TestApp,
    company: i64,
    client: i64,
}

#[allow(clippy::too_many_arguments)]
async fn invoice(
    app: &TestApp,
    company: i64,
    client: i64,
    number: Option<&str>,
    issue: &str,
    subtotal: i64,
    credit_for: Option<i64>,
) -> i64 {
    let vat = subtotal * 21 / 100;
    sqlx::query(
        "INSERT INTO invoices (company_id, client_id, kind, credit_for_invoice_id, number, issue_date,
             due_date, period_from, period_to, subtotal_cents, vat_cents, total_cents, issued_at,
             sent_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 't', 't', 't', 't')",
    )
    .bind(company)
    .bind(client)
    .bind(if credit_for.is_some() { "credit" } else { "invoice" })
    .bind(credit_for)
    .bind(number)
    .bind(number.map(|_| issue))
    .bind(number.map(|_| "2099-12-31"))
    .bind(issue)
    .bind(issue)
    .bind(subtotal)
    .bind(vat)
    .bind(subtotal + vat)
    .execute(&app.pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

async fn pay(app: &TestApp, invoice: i64, date: &str, amount: i64) {
    sqlx::query(
        "INSERT INTO payments (invoice_id, date, amount_cents, method, created_at, updated_at)
         VALUES (?, ?, ?, 'bank', 't', 't')",
    )
    .bind(invoice)
    .bind(date)
    .bind(amount)
    .execute(&app.pool)
    .await
    .unwrap();
}

/// Company with a client and, in 2027:
/// - VA-2027-0001, 10-01, € 1.000,00 excl. (open);
/// - a draft of € 777,00 in January (must not count);
/// - credit note VA-2027-0002, 03-02, € -200,00 on the first invoice;
/// - VA-2027-0003, 05-03, € 500,00, paid on 19-03 (14 days).
///
/// And another company with an invoice of € 9.999,00 in January.
async fn fx() -> Fx {
    let (mut app, company) = TestApp::with_company().await;
    app.get("/klanten/nieuw").await;
    app.post("/klanten", &[("name", "Zwemclub De Spetters")])
        .await;
    let client = app.last_id("clients").await;
    let first = invoice(
        &app,
        company,
        client,
        Some("VA-2027-0001"),
        "2027-01-10",
        100_000,
        None,
    )
    .await;
    invoice(&app, company, client, None, "2027-01-20", 77_700, None).await;
    invoice(
        &app,
        company,
        client,
        Some("VA-2027-0002"),
        "2027-02-03",
        -20_000,
        Some(first),
    )
    .await;
    let third = invoice(
        &app,
        company,
        client,
        Some("VA-2027-0003"),
        "2027-03-05",
        50_000,
        None,
    )
    .await;
    pay(&app, third, "2027-03-19", 60_500).await;

    let other = app.create_company("Ander Bedrijf", "AB").await;
    sqlx::query(
        "INSERT INTO clients (company_id, name, created_at, updated_at) VALUES (?, 'Geheime Klant', 't', 't')",
    )
    .bind(other)
    .execute(&app.pool)
    .await
    .unwrap();
    let other_client = app.last_id("clients").await;
    invoice(
        &app,
        other,
        other_client,
        Some("AB-2027-0001"),
        "2027-01-15",
        999_900,
        None,
    )
    .await;
    Fx {
        app,
        company,
        client,
    }
}

#[tokio::test]
async fn invoices_per_month_are_excl_btw_without_drafts_and_with_credit_notes() {
    let mut x = fx().await;
    let page = x.app.get("/rapportage/facturen?per=maand&jaar=2027").await;
    assert_eq!(page.status, StatusCode::OK);
    // 1.000 - 200 + 500, excl. btw.
    assert!(page.body.contains("€ 1.300,00"), "{}", page.body);
    assert!(!page.body.contains("9.999"));
    assert!(!page.body.contains("777"));
    assert!(!page.body.contains("Geheime Klant"));

    let csv = x
        .app
        .get("/rapportage/facturen.csv?per=maand&jaar=2027")
        .await;
    assert_eq!(csv.status, StatusCode::OK);
    assert!(csv.bytes.starts_with("\u{feff}".as_bytes()));
    let text = csv.body.trim_start_matches('\u{feff}');
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "Maand;Gefactureerd;2026;Facturen;Creditnota's;Nog te ontvangen (incl. btw);Openstaand"
    );
    assert!(
        lines[1].starts_with("Januari;1000,00;0,00;1;"),
        "{}",
        lines[1]
    );
    assert!(
        lines[2].starts_with("Februari;-200,00;0,00;0;1;"),
        "{}",
        lines[2]
    );
    // March is paid: nothing to receive.
    assert_eq!(lines[3], "Maart;500,00;0,00;1;;;");
    assert!(lines[13].starts_with("Totaal;1300,00;"), "{}", lines[13]);
    assert!(csv
        .headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("rapportage-facturen-per-maand-2027.csv"));

    // Quarter, year and client views add up the same.
    let q = x
        .app
        .get("/rapportage/facturen.csv?per=kwartaal&jaar=2027")
        .await;
    assert!(q.body.contains("Kwartaal 1;1300,00;"), "{}", q.body);
    let y = x
        .app
        .get("/rapportage/facturen.csv?per=jaar&jaar=2027")
        .await;
    assert!(y.body.contains("\r\n2027;1300,00;"), "{}", y.body);
    let k = x.app.get("/rapportage/facturen?per=klant&jaar=2027").await;
    assert!(k.body.contains("Zwemclub De Spetters"));
    assert!(k.body.contains(&format!("/klanten/{}", x.client)));
}

#[tokio::test]
async fn hours_split_billable_from_not_billable() {
    let mut x = fx().await;
    let user: i64 = sqlx::query_scalar("SELECT id FROM users ORDER BY id LIMIT 1")
        .fetch_one(&x.app.pool)
        .await
        .unwrap();
    let tariff = |name: &'static str, price: i64| {
        let pool = x.app.pool.clone();
        let company = x.company;
        async move {
            sqlx::query(
                "INSERT INTO tariffs (company_id, name, unit, price_cents, vat_bp, valid_from, created_at, updated_at)
                 VALUES (?, ?, 'hour', ?, 2100, '2027-01-01', 't', 't')",
            )
            .bind(company)
            .bind(name)
            .bind(price)
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid()
        }
    };
    let paid = tariff("Uurtarief", 10_000).await;
    let free = tariff("Gratis", 0).await;
    let task = sqlx::query(
        "INSERT INTO tasks (company_id, name, created_at, updated_at) VALUES (?, 'Advies', 't', 't')",
    )
    .bind(x.company)
    .execute(&x.app.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    for (minutes, t, price) in [
        (60, Some(paid), Some(10_000)),
        (30, Some(free), Some(0)),
        (45, None, None),
    ] {
        sqlx::query(
            "INSERT INTO time_entries (company_id, user_id, task_id, client_id, tariff_id, date, minutes,
                 price_cents, vat_bp, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, '2027-02-10', ?, ?, ?, 't', 't')",
        )
        .bind(x.company)
        .bind(user)
        .bind(task)
        .bind(x.client)
        .bind(t)
        .bind(minutes)
        .bind(price)
        .bind(price.map(|_| 2100))
        .execute(&x.app.pool)
        .await
        .unwrap();
    }
    let page = x.app.get("/rapportage/uren?per=maand&jaar=2027").await;
    assert_eq!(page.status, StatusCode::OK);
    // 1:30 of 2:15 billable (the € 0 tariff counts), value € 100,00,
    // effective rate € 100,00 × 60 / 135 = € 44,44.
    assert!(page.body.contains("2:15"));
    assert!(page.body.contains("67%"));
    assert!(page.body.contains("€ 100,00"));
    assert!(page.body.contains("€ 44,44"));
    let csv = x.app.get("/rapportage/uren.csv?per=klant&jaar=2027").await;
    assert!(
        csv.body
            .contains("Zwemclub De Spetters;2,25;1,50;67;100,00;44,44;100,00"),
        "{}",
        csv.body
    );

    // Klanten combines revenue, hours and payment speed.
    let k = x.app.get("/rapportage/klanten.csv?jaar=2027").await;
    let row = k
        .body
        .lines()
        .find(|l| l.starts_with("Zwemclub De Spetters;"))
        .unwrap()
        .to_string();
    // invoiced 1300,00 · 100% · 2 invoices · 2,25 h · per hour 1300×60/135 = 577,78 · km · 14 days
    assert!(
        row.starts_with("Zwemclub De Spetters;1300,00;100;2;2,25;577,78;;14;"),
        "{row}"
    );
}

#[tokio::test]
async fn every_report_renders_also_for_the_accountant() {
    let mut x = fx().await;
    for path in [
        "/rapportage/facturen",
        "/rapportage/facturen?per=klant&jaar=2027",
        "/rapportage/facturen?per=jaar&jaar=2027&vergelijk=0",
        "/rapportage/uren?per=taak",
        "/rapportage/uren?per=medewerker&medewerker=999",
        "/rapportage/kilometers?per=voertuig",
        "/rapportage/kilometers?per=klant&jaar=1800",
        "/rapportage/klanten?sorteer=dagen",
    ] {
        assert_eq!(x.app.get(path).await.status, StatusCode::OK, "{path}");
    }
    assert_eq!(
        x.app.get("/rapportage").await.location.as_deref(),
        Some("/rapportage/facturen")
    );

    let id = x
        .app
        .create_user("Boek Houder", "boekhouder@example.test")
        .await;
    users::set_role(&x.app.pool, id, Role::Accountant, None)
        .await
        .unwrap();
    users::set_company_ids(&x.app.pool, id, &[x.company], None)
        .await
        .unwrap();
    x.app.new_client();
    x.app.login("boekhouder@example.test").await;
    x.app.select_company(x.company).await;
    for path in [
        "/rapportage/facturen?jaar=2027",
        "/rapportage/facturen.csv?jaar=2027",
        "/rapportage/uren.csv",
        "/rapportage/kilometers.csv",
        "/rapportage/klanten.csv?jaar=2027",
    ] {
        let r = x.app.get(path).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert!(!r.body.contains("Geheime Klant"));
    }
    assert!(x
        .app
        .get("/rapportage/facturen?jaar=2027")
        .await
        .body
        .contains("€ 1.300,00"));
}

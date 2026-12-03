mod common;

use axum::http::StatusCode;
use common::TestApp;
use kwartje::tariff::{self, Context};

fn tariff_form<'a>(
    name: &'a str,
    price: &'a str,
    extra: &[(&'a str, &'a str)],
) -> Vec<(&'a str, &'a str)> {
    let mut f = vec![
        ("name", name),
        ("unit", "hour"),
        ("price", price),
        ("vat_bp", "2100"),
        ("valid_from", "2026-01-01"),
    ];
    f.extend_from_slice(extra);
    f
}

#[tokio::test]
async fn tariff_page_makes_no_defaults_and_allows_zero() {
    let (mut app, _) = TestApp::with_company().await;
    app.get("/tarieven/nieuw").await;
    // An old-style "is_default" field is ignored: rates live on client/company.
    let r = app
        .post(
            "/tarieven",
            &tariff_form("Spoed", "140", &[("is_default", "1")]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = app
        .post("/tarieven", &tariff_form("Kennismaking", "0", &[]))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM tariffs WHERE is_default = 0")
            .await,
        2
    );
    let list = app.get("/tarieven").await;
    assert!(list.body.contains("€ 140,00") && list.body.contains("€ 0,00"));
    assert!(list.body.contains("stel je in bij de"));
    assert!(!app
        .get("/tarieven/nieuw")
        .await
        .body
        .contains("name=\"project_id\""));
}

fn company_form<'a>(rate: &'a str, from: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name", "Alfa B.V."),
        ("invoice_prefix", "AA"),
        ("payment_term_days", "14"),
        ("default_vat_bp", "2100"),
        ("rounding_minutes", "0"),
        ("rate", rate),
        ("rate_from", from),
    ]
}

async fn rate_on(app: &TestApp, company: i64, client: Option<i64>, date: &str) -> Option<i64> {
    let mut conn = app.pool.acquire().await.unwrap();
    let cands = tariff::hour_candidates(&mut conn, company).await.unwrap();
    let ctx = Context {
        task_billable: true,
        task_lineage: None,
        client_id: client,
        date,
    };
    tariff::resolve(&ctx, &cands).map(|(c, _)| c.price_cents)
}

#[tokio::test]
async fn client_rate_is_set_changed_and_ended() {
    let (mut app, company) = TestApp::with_company().await;
    app.get("/klanten/nieuw").await;
    let r = app
        .post(
            "/klanten",
            &[
                ("name", "Klant A"),
                ("rate", "110,00"),
                ("rate_vat_bp", "2100"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let a = app.last_id("clients").await;
    let (name, from, default): (String, String, bool) =
        sqlx::query_as("SELECT name, valid_from, is_default FROM tariffs WHERE client_id = ?")
            .bind(a)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(name, "Uurtarief Klant A");
    assert_eq!(from, "2000-01-01"); // also for hours written afterwards
    assert!(default);
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE table_name = 'tariffs'")
            .await,
        1
    );
    assert!(app
        .get(&format!("/klanten/{a}"))
        .await
        .body
        .contains("€ 110,00"));
    assert_eq!(
        rate_on(&app, company, Some(a), "2026-06-01").await,
        Some(11_000)
    );

    // A change from a date: a new version, earlier dates keep the old price.
    let edit = app.get(&format!("/klanten/{a}/bewerken")).await;
    assert!(edit.body.contains("value=\"110,00\""));
    assert!(edit.body.contains("Wijziging geldt vanaf"));
    let r = app
        .post(
            &format!("/klanten/{a}/bewerken"),
            &[
                ("name", "Klant A"),
                ("rate", "120"),
                ("rate_vat_bp", "2100"),
                ("rate_from", "2027-01-01"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        app.count(&format!(
            "SELECT COUNT(*) FROM tariffs WHERE client_id = {a}"
        ))
        .await,
        2
    );
    assert_eq!(
        rate_on(&app, company, Some(a), "2026-12-31").await,
        Some(11_000)
    );
    assert_eq!(
        rate_on(&app, company, Some(a), "2027-01-01").await,
        Some(12_000)
    );

    // Saving unchanged changes nothing.
    app.post(
        &format!("/klanten/{a}/bewerken"),
        &[
            ("name", "Klant A"),
            ("rate", "120"),
            ("rate_vat_bp", "2100"),
            ("rate_from", "2027-02-01"),
        ],
    )
    .await;
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE table_name = 'tariffs'")
            .await,
        3
    );

    // Emptying ends the rate the day before.
    let r = app
        .post(
            &format!("/klanten/{a}/bewerken"),
            &[
                ("name", "Klant A"),
                ("rate", ""),
                ("rate_vat_bp", "2100"),
                ("rate_from", "2027-06-01"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        rate_on(&app, company, Some(a), "2027-05-31").await,
        Some(12_000)
    );
    assert_eq!(rate_on(&app, company, Some(a), "2027-06-01").await, None);

    // Bad input is reported on the form.
    let r = app
        .post(
            &format!("/klanten/{a}/bewerken"),
            &[("name", "Klant A"), ("rate", "-5"), ("rate_vat_bp", "2100")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("Vul een uurtarief in"));
}

#[tokio::test]
async fn company_rate_applies_to_clients_without_their_own() {
    let (mut app, company) = TestApp::with_company().await;
    app.get("/klanten/nieuw").await;
    app.post("/klanten", &[("name", "Klant B")]).await;
    let b = app.last_id("clients").await;
    assert!(app
        .get(&format!("/klanten/{b}"))
        .await
        .body
        .contains("geen: uren zijn niet declarabel"));
    assert_eq!(rate_on(&app, company, Some(b), "2026-06-01").await, None);

    app.get(&format!("/bedrijven/{company}")).await;
    let r = app
        .post(
            &format!("/bedrijven/{company}"),
            &company_form("85", "2026-12-01"),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        rate_on(&app, company, Some(b), "2026-06-01").await,
        Some(8500)
    );
    assert_eq!(rate_on(&app, company, None, "2026-06-01").await, Some(8500));
    assert!(app
        .get(&format!("/klanten/{b}"))
        .await
        .body
        .contains("(standaard van het bedrijf)"));
    assert!(app
        .get(&format!("/bedrijven/{company}"))
        .await
        .body
        .contains("value=\"85,00\""));
}

#[tokio::test]
async fn old_project_tariffs_are_ignored() {
    let (mut app, company) = TestApp::with_company().await;
    app.get("/klanten/nieuw").await;
    app.post("/klanten", &[("name", "Klant A")]).await;
    let a = app.last_id("clients").await;
    app.get(&format!("/klanten/{a}")).await;
    app.post(&format!("/klanten/{a}/projecten"), &[("name", "Project A")])
        .await;
    let pa = app.last_id("projects").await;
    sqlx::query(
        "INSERT INTO tariffs (company_id, name, unit, price_cents, vat_bp, client_id, project_id,
                              is_default, valid_from, created_at, updated_at)
         VALUES (?, 'Oud projecttarief', 'hour', 15000, 2100, ?, ?, 1, '2026-01-01', 't', 't')",
    )
    .bind(company)
    .bind(a)
    .bind(pa)
    .execute(&app.pool)
    .await
    .unwrap();
    assert_eq!(rate_on(&app, company, Some(a), "2026-06-01").await, None);
    let opts = kwartje::modules::tariffs::hour_options(&app.pool, company)
        .await
        .unwrap();
    assert!(opts.is_empty());
    assert!(app
        .get("/tarieven")
        .await
        .body
        .contains("wordt niet meer gebruikt"));
}

#[tokio::test]
async fn another_companys_client_rate_cannot_be_set() {
    let (mut app, a) = TestApp::with_company().await;
    let b = app.create_company("Beta", "BB").await;
    app.select_company(b).await;
    app.get("/klanten/nieuw").await;
    app.post("/klanten", &[("name", "Beta-klant")]).await;
    let cb = app.last_id("clients").await;
    app.select_company(a).await;
    app.get("/klanten").await;
    let r = app
        .post(
            &format!("/klanten/{cb}/bewerken"),
            &[
                ("name", "Beta-klant"),
                ("rate", "10"),
                ("rate_vat_bp", "2100"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = kwartje::modules::tariffs::set_hourly_rate(
        &app.pool,
        a,
        Some(cb),
        Some((1000, 2100)),
        time::Date::from_calendar_date(2026, time::Month::June, 1).unwrap(),
        1,
    )
    .await;
    assert!(r.is_err());
    assert_eq!(app.count("SELECT COUNT(*) FROM tariffs").await, 0);
}

#[tokio::test]
async fn new_price_creates_a_version_and_old_dates_keep_the_old_price() {
    let (mut app, company) = TestApp::with_company().await;
    app.get("/tarieven/nieuw").await;
    app.post("/tarieven", &tariff_form("Standaard", "95", &[]))
        .await;
    let id = app.last_id("tariffs").await;

    app.get(&format!("/tarieven/{id}/nieuwe-prijs")).await;
    // a date before the current start is refused
    let r = app
        .post(
            &format!("/tarieven/{id}/nieuwe-prijs"),
            &[("price", "100"), ("from", "2025-06-01")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let r = app
        .post(
            &format!("/tarieven/{id}/nieuwe-prijs"),
            &[("price", "100,00"), ("from", "01-01-2027")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let new_id = app.last_id("tariffs").await;
    assert_ne!(new_id, id);

    let (old_to, lineage): (Option<String>, i64) =
        sqlx::query_as("SELECT valid_to, lineage_id FROM tariffs WHERE id = ?")
            .bind(id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(old_to.as_deref(), Some("2026-12-31"));
    let new_lineage: i64 = app
        .count(&format!(
            "SELECT lineage_id FROM tariffs WHERE id = {new_id}"
        ))
        .await;
    assert_eq!(new_lineage, lineage);

    let mut conn = app.pool.acquire().await.unwrap();
    let cands = tariff::hour_candidates(&mut conn, company).await.unwrap();
    let at = |date: &'static str| Context {
        task_billable: true,
        task_lineage: Some(lineage),
        client_id: None,
        date,
    };
    assert_eq!(
        tariff::resolve(&at("2026-12-31"), &cands)
            .unwrap()
            .0
            .price_cents,
        9500
    );
    assert_eq!(
        tariff::resolve(&at("2027-01-01"), &cands)
            .unwrap()
            .0
            .price_cents,
        10_000
    );
    drop(conn);

    // a second price change must start from the newest version
    app.get(&format!("/tarieven/{id}/nieuwe-prijs")).await;
    let r = app
        .post(
            &format!("/tarieven/{id}/nieuwe-prijs"),
            &[("price", "110"), ("from", "2028-01-01")],
        )
        .await;
    assert!(r.body.contains("Er is al een nieuwere versie"));
    // audited: update of the old version + insert of the new one
    assert_eq!(
        app.count("SELECT COUNT(*) FROM audit_log WHERE table_name = 'tariffs'")
            .await,
        3
    );
}

#[tokio::test]
async fn other_companys_tariffs_are_invisible() {
    let (mut app, a) = TestApp::with_company().await;
    let b = app.create_company("Beta", "BB").await;
    app.select_company(b).await;
    app.get("/tarieven/nieuw").await;
    app.post("/tarieven", &tariff_form("Beta-tarief", "50", &[]))
        .await;
    let tb = app.last_id("tariffs").await;
    app.select_company(a).await;
    assert!(!app.get("/tarieven").await.body.contains("Beta-tarief"));
    assert_eq!(
        app.get(&format!("/tarieven/{tb}")).await.status,
        StatusCode::NOT_FOUND
    );
    app.get("/tarieven").await;
    assert_eq!(
        app.post(&format!("/tarieven/{tb}/archiveren"), &[])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

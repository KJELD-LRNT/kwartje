mod common;

use axum::http::StatusCode;
use common::TestApp;

struct Fx {
    app: TestApp,
    company: i64,
    client_a: i64,
    client_b: i64,
    std: i64,
    tariff_a: i64,
    scouting: i64,
    admin: i64,
    intro: i64,
    user: i64,
}

/// Company default € 95, client A default € 110, a € 0 tariff on "Kennismaking",
/// "Administratie" not billable.
async fn fx() -> Fx {
    let (mut app, company) = TestApp::with_company().await;
    let user = app.count("SELECT MIN(id) FROM users").await;
    app.get("/klanten/nieuw").await;
    app.post("/klanten", &[("name", "Klant A")]).await;
    let client_a = app.last_id("clients").await;
    app.post("/klanten", &[("name", "Klant B")]).await;
    let client_b = app.last_id("clients").await;
    let tariff = |name: &'static str, price: &'static str, client: Option<i64>| {
        let mut f: Vec<(String, String)> = vec![
            ("name".into(), name.into()),
            ("unit".into(), "hour".into()),
            ("price".into(), price.into()),
            ("vat_bp".into(), "2100".into()),
            ("valid_from".into(), "2025-01-01".into()),
        ];
        if let Some(c) = client {
            f.push(("client_id".into(), c.to_string()));
        }
        f
    };
    app.get("/tarieven/nieuw").await;
    let csrf = app.csrf.clone().unwrap();
    let post_tariff = |f: Vec<(String, String)>| {
        let mut f = f;
        f.push(("csrf_token".into(), csrf.clone()));
        f
    };
    // Hourly rates (defaults) are set on the company/client, not on the
    // tariff page: insert those directly.
    for (name, cents, client) in [
        ("Standaard", 9500, None),
        ("Tarief A", 11_000, Some(client_a)),
    ] {
        let d = kwartje::modules::tariffs::TariffData {
            name: name.into(),
            unit: "hour".into(),
            price_cents: cents,
            vat_bp: 2100,
            client_id: client,
            is_default: true,
            valid_from: "2025-01-01".into(),
            ..Default::default()
        };
        assert!(
            kwartje::modules::tariffs::insert(&app.pool, company, d, None)
                .await
                .is_ok()
        );
    }
    let r = app
        .post_raw("/tarieven", &post_tariff(tariff("Kennismaking", "0", None)))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM tariffs ORDER BY id")
        .fetch_all(&app.pool)
        .await
        .unwrap();
    let (std, tariff_a, free) = (ids[0], ids[1], ids[2]);
    app.get("/taken/nieuw").await;
    app.post("/taken", &[("name", "Scouting")]).await;
    let scouting = app.last_id("tasks").await;
    app.post("/taken", &[("name", "Administratie"), ("internal", "1")])
        .await;
    let admin = app.last_id("tasks").await;
    app.post(
        "/taken",
        &[("name", "Kennismaking"), ("tariff_id", &free.to_string())],
    )
    .await;
    let intro = app.last_id("tasks").await;
    Fx {
        app,
        company,
        client_a,
        client_b,
        std,
        tariff_a,
        scouting,
        admin,
        intro,
        user,
    }
}

impl Fx {
    async fn log(&mut self, fields: &[(&str, &str)]) -> common::Resp {
        self.app.get("/uren").await;
        let user = self.user.to_string();
        let mut f: Vec<(&str, &str)> = vec![("user_id", &user), ("tariff", "auto")];
        for (k, v) in fields {
            f.retain(|(kk, _)| kk != k);
            f.push((k, v));
        }
        self.app.post("/uren", &f).await
    }

    async fn entry(&self, id: i64) -> (Option<i64>, Option<i64>, Option<i64>, i64) {
        sqlx::query_as(
            "SELECT tariff_id, price_cents, client_id, minutes FROM time_entries WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&self.app.pool)
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn tariff_is_resolved_and_snapshotted() {
    let mut x = fx().await;
    let (s, a, b) = (
        x.scouting.to_string(),
        x.client_a.to_string(),
        x.client_b.to_string(),
    );

    let r = x
        .log(&[
            ("date", "2026-11-23"),
            ("task_id", &s),
            ("client_id", &b),
            ("duration", "1,5"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        r.location.as_deref(),
        Some(&*format!("/uren?dag=2026-11-23&gebruiker={}", x.user))
    );
    let e_b = x.app.last_id("time_entries").await;
    assert_eq!(
        x.entry(e_b).await,
        (Some(x.std), Some(9500), Some(x.client_b), 90)
    );

    x.log(&[
        ("date", "2026-11-23"),
        ("task_id", &s),
        ("client_id", &a),
        ("duration", "45m"),
    ])
    .await;
    let e_a = x.app.last_id("time_entries").await;
    assert_eq!(
        x.entry(e_a).await,
        (Some(x.tariff_a), Some(11_000), Some(x.client_a), 45)
    );

    // Changing the tariff afterwards does not touch the entries.
    x.app.get(&format!("/tarieven/{}", x.std)).await;
    x.app
        .post(
            &format!("/tarieven/{}", x.std),
            &[
                ("name", "Standaard"),
                ("unit", "hour"),
                ("price", "200"),
                ("vat_bp", "2100"),
                ("valid_from", "2025-01-01"),
                ("is_default", "1"),
            ],
        )
        .await;
    assert_eq!(x.entry(e_b).await.1, Some(9500));

    // Editing only the description keeps the snapshot; changing the date re-resolves.
    x.app.get(&format!("/uren/{e_b}")).await;
    let std_s = x.std.to_string();
    let user = x.user.to_string();
    let base = |date: &'static str| {
        vec![
            ("date", date),
            ("user_id", user.as_str()),
            ("task_id", s.as_str()),
            ("client_id", b.as_str()),
            ("tariff", std_s.as_str()),
            ("duration", "1:30"),
            ("description", "Wedstrijd bekeken"),
        ]
    };
    let r = x
        .app
        .post(&format!("/uren/{e_b}"), &base("2026-11-23"))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(x.entry(e_b).await.1, Some(9500));
    x.app.get(&format!("/uren/{e_b}")).await;
    x.app
        .post(&format!("/uren/{e_b}"), &base("2026-11-24"))
        .await;
    assert_eq!(x.entry(e_b).await.1, Some(20_000));

    let week = x.app.get("/uren?week=2026-W48").await;
    assert!(week.body.contains("maandag 23-11-2026"));
    assert!(week.body.contains("Wedstrijd bekeken"));
    assert!(week.body.contains("2:15"), "week total 1:30 + 0:45");
    assert!(
        week.body
            .contains("<span class=\"h1-sub\">november 2026</span>"),
        "the week's month next to the week number"
    );
}

#[tokio::test]
async fn internal_zero_and_none_tariffs() {
    let mut x = fx().await;
    let (adm, intro, s, a) = (
        x.admin.to_string(),
        x.intro.to_string(),
        x.scouting.to_string(),
        x.client_a.to_string(),
    );

    // Internal task: no client needed, no tariff even though a company default exists.
    let r = x
        .log(&[("date", "2026-11-24"), ("task_id", &adm), ("duration", "1")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(x.entry(x.app.last_id("time_entries").await).await.0, None);

    // € 0 tariff is billable at € 0,00 (and needs a client).
    let r = x
        .log(&[
            ("date", "2026-11-24"),
            ("task_id", &intro),
            ("duration", "1"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r
        .body
        .contains("Kies een klant: declarabele uren moeten bij een klant horen."));
    x.log(&[
        ("date", "2026-11-24"),
        ("task_id", &intro),
        ("client_id", &a),
        ("duration", "1"),
    ])
    .await;
    let (_, price, _, _) = x.entry(x.app.last_id("time_entries").await).await;
    assert_eq!(price, Some(0));

    // Billable task without a client → refused; explicitly "Geen tarief" → fine.
    let before = x.app.count("SELECT COUNT(*) FROM time_entries").await;
    let r = x
        .log(&[("date", "2026-11-24"), ("task_id", &s), ("duration", "2")])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        x.app.count("SELECT COUNT(*) FROM time_entries").await,
        before
    );
    let r = x
        .log(&[
            ("date", "2026-11-24"),
            ("task_id", &s),
            ("duration", "2"),
            ("tariff", "none"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);

    let week = x.app.get("/uren?week=2026-W48").await;
    assert!(week.body.contains("intern"));
    // declarabel: only the € 0 hour; intern: admin 1h + scouting without tariff 2h
    assert!(week.body.contains("3:00"));
}

#[tokio::test]
async fn validation_messages() {
    let mut x = fx().await;
    let r = x.log(&[("date", "31-02-2026"), ("duration", "lang")]).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("Vul een geldige datum in."));
    assert!(r.body.contains("Kies een taak."));
    assert!(r.body.contains("Vul een duur in"));
    let s = x.scouting.to_string();
    let b = x.client_b.to_string();
    let r = x
        .log(&[
            ("date", "2026-11-24"),
            ("task_id", &s),
            ("client_id", &b),
            ("duration", "25:00"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(x.app.count("SELECT COUNT(*) FROM time_entries").await, 0);
}

#[tokio::test]
async fn suggestion_fragment_shows_the_resolved_tariff() {
    let mut x = fx().await;
    let r = x
        .app
        .get(&format!(
            "/uren/voorstel?task_id={}&client_id={}&date=2026-11-24&tariff=auto",
            x.scouting, x.client_a
        ))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.starts_with("<div id=\"entry-deps\""), "{}", r.body);
    assert!(r
        .body
        .contains("Automatisch: Tarief A — € 110,00 per uur (uurtarief van de klant)"));
    let r = x
        .app
        .get(&format!(
            "/uren/voorstel?task_id={}&date=2026-11-24",
            x.admin
        ))
        .await;
    assert!(r.body.contains("geen tarief (interne taak)"));
}

#[tokio::test]
async fn task_with_fixed_client_wins() {
    let mut x = fx().await;
    let a = x.client_a.to_string();
    x.app.get("/taken/nieuw").await;
    x.app
        .post("/taken", &[("name", "Onderhandeling A"), ("client_id", &a)])
        .await;
    let task = x.app.last_id("tasks").await.to_string();
    let b = x.client_b.to_string();
    x.log(&[
        ("date", "2026-11-24"),
        ("task_id", &task),
        ("client_id", &b),
        ("duration", "1"),
    ])
    .await;
    let (tariff, _, client, _) = x.entry(x.app.last_id("time_entries").await).await;
    assert_eq!(client, Some(x.client_a));
    assert_eq!(tariff, Some(x.tariff_a));
}

#[tokio::test]
async fn back_dated_entry_gets_the_old_price() {
    let mut x = fx().await;
    x.app
        .get(&format!("/tarieven/{}/nieuwe-prijs", x.std))
        .await;
    x.app
        .post(
            &format!("/tarieven/{}/nieuwe-prijs", x.std),
            &[("price", "100"), ("from", "2026-11-01")],
        )
        .await;
    let (s, b) = (x.scouting.to_string(), x.client_b.to_string());
    x.log(&[
        ("date", "2026-10-31"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "1"),
    ])
    .await;
    assert_eq!(
        x.entry(x.app.last_id("time_entries").await).await.1,
        Some(9500)
    );
    x.log(&[
        ("date", "2026-11-01"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "1"),
    ])
    .await;
    assert_eq!(
        x.entry(x.app.last_id("time_entries").await).await.1,
        Some(10_000)
    );
}

#[tokio::test]
async fn archived_and_invoiced_entries() {
    let mut x = fx().await;
    let (s, b) = (x.scouting.to_string(), x.client_b.to_string());
    x.log(&[
        ("date", "2026-11-24"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "7:15"),
    ])
    .await;
    let id = x.app.last_id("time_entries").await;
    assert!(x.app.get("/uren?week=2026-W48").await.body.contains("7:15"));
    x.app.get(&format!("/uren/{id}")).await;
    let r = x.app.post(&format!("/uren/{id}/verwijderen"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let week = x.app.get("/uren?week=2026-W48").await;
    assert!(week
        .body
        .contains("7:15 verwijderd (bewaard in het archief)."));
    let week = x.app.get("/uren?week=2026-W48").await;
    assert!(!week.body.contains("7:15"), "archived entries do not count");
    assert_eq!(
        x.app
            .count(&format!(
                "SELECT COUNT(*) FROM time_entries WHERE id = {id}"
            ))
            .await,
        1
    );

    // Invoiced (phase 4 sets invoice_line_id): locked.
    x.log(&[
        ("date", "2026-11-24"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "1"),
    ])
    .await;
    let id = x.app.last_id("time_entries").await;
    sqlx::query("UPDATE time_entries SET invoice_line_id = 1 WHERE id = ?")
        .bind(id)
        .execute(&x.app.pool)
        .await
        .unwrap();
    assert!(x
        .app
        .get("/uren?week=2026-W48")
        .await
        .body
        .contains("gefactureerd"));
    let r = x
        .app
        .post(&format!("/uren/{id}"), &[("date", "2026-11-24")])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("gefactureerd"));
    let r = x.app.post(&format!("/uren/{id}/verwijderen"), &[]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn other_companys_entries_and_tasks_are_off_limits() {
    let mut x = fx().await;
    let (s, b) = (x.scouting.to_string(), x.client_b.to_string());
    x.log(&[
        ("date", "2026-11-24"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "1"),
    ])
    .await;
    let entry = x.app.last_id("time_entries").await;
    let other = x.app.create_company("Beta", "BB").await;
    x.app.select_company(other).await;
    assert_eq!(
        x.app.get(&format!("/uren/{entry}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(!x
        .app
        .get("/uren?week=2026-W48")
        .await
        .body
        .contains("Scouting"));
    // using company A's task while company B is selected
    let r = x
        .log(&[("date", "2026-11-24"), ("task_id", &s), ("duration", "1")])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn te_factureren_lists_only_billable_uninvoiced_hours() {
    let mut x = fx().await;
    let (s, adm, intro, a, b) = (
        x.scouting.to_string(),
        x.admin.to_string(),
        x.intro.to_string(),
        x.client_a.to_string(),
        x.client_b.to_string(),
    );
    x.log(&[
        ("date", "2026-11-23"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "1,5"),
    ])
    .await;
    x.log(&[
        ("date", "2026-11-24"),
        ("task_id", &intro),
        ("client_id", &a),
        ("duration", "1"),
    ])
    .await;
    x.log(&[("date", "2026-11-24"), ("task_id", &adm), ("duration", "3")])
        .await;
    // archived and invoiced billable entries do not show
    x.log(&[
        ("date", "2026-11-25"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "4"),
    ])
    .await;
    let archived = x.app.last_id("time_entries").await;
    x.app
        .post(&format!("/uren/{archived}/verwijderen"), &[])
        .await;
    x.log(&[
        ("date", "2026-11-25"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "5"),
    ])
    .await;
    let invoiced = x.app.last_id("time_entries").await;
    sqlx::query("UPDATE time_entries SET invoice_line_id = 1 WHERE id = ?")
        .bind(invoiced)
        .execute(&x.app.pool)
        .await
        .unwrap();

    x.app.get("/").await; // consume flash
    let r = x.app.get("/te-factureren").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("Klant A") && r.body.contains("Klant B"));
    assert!(
        r.body.contains("Kennismaking · € 0,00/u"),
        "€ 0 lines are billable"
    );
    assert!(r.body.contains("€ 142,50"), "1,5 h × € 95");
    assert!(r.body.contains("<p class=\"big\">2:30</p>"), "{}", r.body);
    assert!(
        r.body.contains("<p class=\"big\">€ 142,50</p>"),
        "{}",
        r.body
    );
    assert!(r.body.contains("Factuur maken"));
    assert!(!r.body.contains("Administratie"));

    // period filter
    let r = x.app.get("/te-factureren?from=24-11-2026").await;
    assert!(!r.body.contains("Klant B"));

    // one month: November has both clients, the month after nothing
    let r = x.app.get("/te-factureren?maand=2026-11").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("november 2026") && r.body.contains("Klant B"));
    assert!(
        r.body.contains("from=2026-11-01&#38;to=2026-11-30"),
        "{}",
        r.body
    );
    let r = x.app.get("/te-factureren?maand=2027-01").await;
    assert!(r.body.contains("Niets te factureren in januari 2027"));
    let r = x.app.get("/te-factureren?maand=13-2026").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // client page summary; its hours are on the Uren tab
    let page = x.app.get(&format!("/klanten/{}", x.client_b)).await;
    assert!(
        page.body.contains("<p class=\"big\">€ 142,50</p>"),
        "{}",
        page.body
    );
    assert!(page.body.contains("1:30 uur"), "open hours");
    assert!(page.body.contains("Uren in 2"), "year overview");
    let page = x
        .app
        .get(&format!("/klanten/{}?jaar=2026", x.client_b))
        .await;
    assert!(page.body.contains("Uren in 2026") && page.body.contains("<svg"));
    assert!(page.body.contains("6:30"), "1:30 + 5:00 in 2026");
    assert!(page.body.contains("€ 617,50"), "value of 6:30 × € 95");
    let page = x
        .app
        .get(&format!("/klanten/{}?jaar=2025", x.client_b))
        .await;
    assert!(page.body.contains("Geen uren in 2025"));
    assert!(page.body.contains(&format!("/klanten/{}/uren", x.client_b)));

    // Klant › Uren: November, the archived entry is not there
    let tab = format!("/klanten/{}/uren", x.client_b);
    let r = x.app.get(&format!("{tab}?periode=2026-11")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("november 2026"));
    assert!(r.body.contains("23-11-2026") && r.body.contains("25-11-2026"));
    assert!(r.body.contains("gefactureerd") && r.body.contains("te factureren"));
    assert!(
        r.body.contains("6:30"),
        "1:30 + 5:00, not the archived 4:00"
    );
    assert!(
        r.body.contains("periode=2026-10") && r.body.contains("periode=2026-12"),
        "previous and next month"
    );
    // another period, the billable filter, a wrong period
    let r = x.app.get(&format!("{tab}?periode=2026-10")).await;
    assert!(r.body.contains("Geen uren in oktober 2026"));
    let r = x
        .app
        .get(&format!("{tab}?periode=2026-k4&filter=niet-declarabel"))
        .await;
    assert!(r
        .body
        .contains("Geen niet-declarabele uren in kwartaal 4 2026"));
    let r = x
        .app
        .get(&format!(
            "{tab}?van=2026-11-23&tot=2026-11-24&filter=declarabel"
        ))
        .await;
    assert!(r.body.contains("23-11-2026") && !r.body.contains("25-11-2026"));
    assert!(
        r.body.contains("filter=declarabel&amp;periode=")
            || r.body.contains("filter=declarabel&#38;periode=")
    );
    assert_eq!(
        x.app.get(&format!("{tab}?periode=2026-13")).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        x.app.get(&tab).await.status,
        StatusCode::OK,
        "default: this month"
    );

    // CSV of the same list
    let r = x
        .app
        .get(&format!("/klanten/{}/uren.csv?periode=2026-11", x.client_b))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let disp = r.headers["content-disposition"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        disp.contains("uren-klant-b-2026-11-01-2026-11-30.csv"),
        "{disp}"
    );
    let lines: Vec<&str> = r.body.trim_start_matches('\u{feff}').lines().collect();
    assert_eq!(
        lines[0],
        "Datum;Medewerker;Taak;Project;Omschrijving;Uren;Declarabel;Tarief;Prijs per uur;Bedrag excl. btw;Gefactureerd"
    );
    assert_eq!(lines.len(), 3, "header + 2 entries: {lines:?}");
    assert!(lines[1].starts_with("23-11-2026;") && lines[1].contains(";1,50;ja;"));
    assert!(lines[1].ends_with(";95,00;142,50;nee"), "{}", lines[1]);
    assert!(lines[2].starts_with("25-11-2026;") && lines[2].ends_with(";ja"));

    // dashboard tile
    let dash = x.app.get("/").await;
    assert!(dash.body.contains("Te factureren"));
    assert!(dash.body.contains("€ 142,50"));
}

#[tokio::test]
async fn year_overview_per_month() {
    let mut x = fx().await;
    let (s, adm, b) = (
        x.scouting.to_string(),
        x.admin.to_string(),
        x.client_b.to_string(),
    );
    x.log(&[
        ("date", "2026-11-23"),
        ("task_id", &s),
        ("client_id", &b),
        ("duration", "1:30"),
    ])
    .await;
    x.log(&[("date", "2026-03-02"), ("task_id", &adm), ("duration", "2")])
        .await;
    x.log(&[("date", "2025-12-31"), ("task_id", &adm), ("duration", "9")])
        .await;

    // hours at another company are not included
    let other = x.app.create_company("Beta", "BB").await;
    x.app.select_company(other).await;
    x.app.get("/taken/nieuw").await;
    x.app
        .post("/taken", &[("name", "Intern"), ("internal", "1")])
        .await;
    let t = x.app.last_id("tasks").await.to_string();
    x.log(&[("date", "2026-05-05"), ("task_id", &t), ("duration", "10")])
        .await;
    x.app.select_company(x.company).await;

    let r = x.app.get("/uren/jaar?jaar=2026").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        r.body
            .contains("3:30 uur bij dit bedrijf, waarvan 1:30 declarabel"),
        "{}",
        r.body
    );
    assert!(!r.body.contains("10:00"), "other company's hours stay out");
    assert!(!r.body.contains("progress"));
    let r = x.app.get("/uren/jaar?jaar=2025").await;
    assert!(r.body.contains("9:00 uur bij dit bedrijf"));
}

#[tokio::test]
async fn empty_form_shows_no_errors() {
    let mut x = fx().await;
    let r = x.app.get("/uren").await;
    assert!(
        !r.body.contains("field-error"),
        "fresh form must not show errors"
    );
}

#[tokio::test]
async fn same_hours_on_several_days_each_with_its_own_tariff() {
    let mut x = fx().await;
    // client A's tariff gets a new price from 15-11-2026
    let ta = x.tariff_a;
    x.app.get(&format!("/tarieven/{ta}/nieuwe-prijs")).await;
    let r = x
        .app
        .post(
            &format!("/tarieven/{ta}/nieuwe-prijs"),
            &[("price", "120"), ("from", "2026-11-15")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let (s, a) = (x.scouting.to_string(), x.client_a.to_string());
    let before = x.app.count("SELECT COUNT(*) FROM time_entries").await;
    let r = x
        .log(&[
            ("date", "2026-11-10"),
            ("dates", "2026-11-17,2026-11-10,2026-11-12,2026-11-12"),
            ("task_id", &s),
            ("client_id", &a),
            ("duration", "2:00"),
            ("description", "Training"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // one entry per (distinct) day, the week of the first day is shown
    assert_eq!(
        r.location.as_deref(),
        Some(&*format!("/uren?week=2026-W46&gebruiker={}", x.user))
    );
    let rows: Vec<(String, i64, Option<i64>, String)> = sqlx::query_as(
        "SELECT date, minutes, price_cents, description FROM time_entries ORDER BY date",
    )
    .fetch_all(&x.app.pool)
    .await
    .unwrap();
    assert_eq!(
        x.app.count("SELECT COUNT(*) FROM time_entries").await - before,
        3
    );
    assert_eq!(
        rows,
        vec![
            ("2026-11-10".into(), 120, Some(11000), "Training".into()),
            ("2026-11-12".into(), 120, Some(11000), "Training".into()),
            ("2026-11-17".into(), 120, Some(12000), "Training".into()),
        ]
    );
    let page = x.app.get("/uren?week=2026-W46").await;
    assert!(
        page.body
            .contains("2:00 geschreven op 3 dagen (10-11-2026 t/m 17-11-2026), samen 6:00."),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn several_days_are_saved_all_or_none() {
    let mut x = fx().await;
    let (s, a) = (x.scouting.to_string(), x.client_a.to_string());
    // the tariff starts 01-01-2025: a day before that can't be billed with it
    let t = x.tariff_a.to_string();
    let r = x
        .log(&[
            ("date", "2026-11-10"),
            ("dates", "2024-12-31,2026-11-10"),
            ("task_id", &s),
            ("client_id", &a),
            ("tariff", &t),
            ("duration", "1:00"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("31-12-2024"), "{}", r.body);
    assert_eq!(x.app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // garbage in the hidden field, and too many days
    let r = x
        .log(&[
            ("date", "2026-11-10"),
            ("dates", "morgen"),
            ("task_id", &s),
            ("duration", "1:00"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("Ongeldige datum in de kalender"));
    let many: Vec<String> = (1..=63)
        .map(|i| format!("2026-{:02}-{:02}", 1 + (i - 1) / 28, 1 + (i - 1) % 28))
        .collect();
    let many = many.join(",");
    let r = x
        .log(&[
            ("date", "2026-11-10"),
            ("dates", &many),
            ("task_id", &s),
            ("duration", "1:00"),
        ])
        .await;
    assert!(r.body.contains("Kies hoogstens 62 dagen"), "{}", r.body);
    assert_eq!(x.app.count("SELECT COUNT(*) FROM time_entries").await, 0);
    // without `dates` the single date works as before
    let r = x
        .log(&[
            ("date", "2026-11-10"),
            ("task_id", &s),
            ("client_id", &a),
            ("duration", "1:00"),
        ])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(x.app.count("SELECT COUNT(*) FROM time_entries").await, 1);
}

#[tokio::test]
async fn add_hours_from_the_client_page() {
    let mut x = fx().await;
    let tab = format!("/klanten/{}/uren?periode=2026-11", x.client_a);
    let page = x.app.get(&tab).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("id=\"entry-dialog\""));
    assert!(page.body.contains("Uren toevoegen"));
    // This client filled in, and the way back to this page.
    assert!(page.body.contains(&format!(
        "<option value=\"{}\" selected>Klant A</option>",
        x.client_a
    )));
    assert!(page.body.contains("name=\"terug\""));
    assert!(!page.body.contains("data-open-modal"));
    let open = x.app.get(&format!("{tab}&nieuw=1")).await;
    assert!(open.body.contains("data-open-modal"));

    // Saving comes back to the client page.
    let client = x.client_a.to_string();
    let task = x.scouting.to_string();
    let r = x
        .log(&[
            ("date", "2026-11-10"),
            ("task_id", &task),
            ("client_id", &client),
            ("duration", "1:00"),
            ("terug", &tab),
        ])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location.as_deref(), Some(tab.as_str()));
    let page = x.app.get(&tab).await;
    assert!(page.body.contains("Scouting"));

    // Never to another site.
    for bad in ["https://example.com/", "//example.com/", "/\\example.com"] {
        let r = x
            .log(&[
                ("date", "2026-11-11"),
                ("task_id", &task),
                ("client_id", &client),
                ("duration", "1:00"),
                ("terug", bad),
            ])
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        assert!(
            r.location.as_deref().unwrap().starts_with("/uren?"),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn project_pages() {
    let mut x = fx().await;
    let ca = x.client_a.to_string();
    x.app.get(&format!("/klanten/{ca}/tarieven")).await;
    x.app
        .post(
            &format!("/klanten/{ca}/projecten"),
            &[("name", "Nieuwe webwinkel")],
        )
        .await;
    let project = x.app.last_id("projects").await;
    let pid = project.to_string();
    let task = x.scouting.to_string();
    for (date, dur) in [("2026-11-10", "2:00"), ("2026-11-12", "1:30")] {
        let r = x
            .log(&[
                ("date", date),
                ("task_id", &task),
                ("client_id", &ca),
                ("project_id", &pid),
                ("duration", dur),
            ])
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    }
    // Same client, no project: not on the project page.
    x.log(&[
        ("date", "2026-11-11"),
        ("task_id", &task),
        ("client_id", &ca),
        ("duration", "5:00"),
    ])
    .await;

    // Overview: 3:30 at € 110 = € 385,00, all still to invoice.
    let page = x.app.get(&format!("/projecten/{pid}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Nieuwe webwinkel"));
    assert!(page.body.contains("3:30"));
    assert!(page.body.contains("€ 385,00"));
    assert!(page.body.contains("Geen budget ingesteld"));
    assert!(page
        .body
        .contains(&format!("/facturen/nieuw?klant={ca}&amp;project={pid}")));
    // Listed (and linked) on the client's overview.
    let client = x.app.get(&format!("/klanten/{ca}")).await;
    assert!(client.body.contains(&format!("href=\"/projecten/{pid}\"")));

    // Budget: 3 hours → over by 0:30; amount € 1.000 → 39%.
    x.app.get(&format!("/projecten/{pid}/bewerken")).await;
    let r = x
        .app
        .post(
            &format!("/projecten/{pid}/bewerken"),
            &[("name", "Nieuwe webwinkel"), ("budget_hours", "veel")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("Vul het aantal uren in"));
    let r = x
        .app
        .post(
            &format!("/projecten/{pid}/bewerken"),
            &[
                ("name", "Nieuwe webwinkel"),
                ("budget_hours", "3"),
                ("budget_amount", "1.000"),
            ],
        )
        .await;
    assert_eq!(r.location, Some(format!("/projecten/{pid}")));
    let (m, c): (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT budget_minutes, budget_cents FROM projects WHERE id = ?")
            .bind(project)
            .fetch_one(&x.app.pool)
            .await
            .unwrap();
    assert_eq!((m, c), (Some(180), Some(100_000)));
    let page = x.app.get(&format!("/projecten/{pid}")).await;
    assert!(page.body.contains("0:30 over budget"), "{}", page.body);
    assert!(page.body.contains("39%"));
    // Renaming from the client page keeps the budget.
    x.app.get(&format!("/klanten/{ca}/tarieven")).await;
    x.app
        .post(&format!("/projecten/{pid}"), &[("name", "Webwinkel")])
        .await;
    let m: Option<i64> = sqlx::query_scalar("SELECT budget_minutes FROM projects WHERE id = ?")
        .bind(project)
        .fetch_one(&x.app.pool)
        .await
        .unwrap();
    assert_eq!(m, Some(180));

    // Uren tab: only this project's hours, project filled in the window.
    let tab = x
        .app
        .get(&format!("/projecten/{pid}/uren?periode=2026-11"))
        .await;
    assert_eq!(tab.status, StatusCode::OK);
    assert!(tab.body.contains("3:30"));
    assert!(!tab.body.contains("5:00"));
    assert!(tab
        .body
        .contains(&format!("<option value=\"{pid}\" selected>")));
    let csv = x
        .app
        .get(&format!("/projecten/{pid}/uren.csv?periode=2026-11"))
        .await;
    assert_eq!(csv.status, StatusCode::OK);
    assert_eq!(csv.body.matches("\r\n").count(), 3, "{}", csv.body);

    // New invoice from the project: only its hours.
    let inv = x
        .app
        .get(&format!("/facturen/nieuw?klant={ca}&project={pid}"))
        .await;
    assert_eq!(inv.status, StatusCode::OK);
    assert_eq!(inv.body.matches("name=\"uren\"").count(), 2);
    let all = x.app.get(&format!("/facturen/nieuw?klant={ca}")).await;
    assert_eq!(all.body.matches("name=\"uren\"").count(), 3);
    // A project of another client does not fit.
    let other = x
        .app
        .get(&format!(
            "/facturen/nieuw?klant={}&project={pid}",
            x.client_b
        ))
        .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn another_companys_project_pages_are_off_limits() {
    let mut x = fx().await;
    let ca = x.client_a.to_string();
    x.app.get(&format!("/klanten/{ca}/tarieven")).await;
    x.app
        .post(&format!("/klanten/{ca}/projecten"), &[("name", "Geheim")])
        .await;
    let pid = x.app.last_id("projects").await;
    let other = x.app.create_company("Ander B.V.", "AND").await;
    x.app.select_company(other).await;
    for path in [
        format!("/projecten/{pid}"),
        format!("/projecten/{pid}/uren"),
        format!("/projecten/{pid}/uren.csv"),
        format!("/projecten/{pid}/bewerken"),
    ] {
        assert_eq!(
            x.app.get(&path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

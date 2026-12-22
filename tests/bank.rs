//! Bank (phase 7): importing CAMT.053, linking transactions to invoices and
//! documents, ignoring, unlinking, the monthly zip and the roles.

mod common;

use std::io::Read;

use axum::http::StatusCode;
use common::TestApp;
use kwartje::auth::users::{self, Role};

const PLAIN: &[u8] = include_bytes!("fixtures/camt053_nep.xml");
const BATCH: &[u8] = include_bytes!("fixtures/camt053_nep_batch.xml");
const PDF: &[u8] = b"%PDF-1.4\n% bon kantoorartikelen\n%%EOF\n";

struct Fx {
    app: TestApp,
    company: i64,
    client: i64,
    invoice: i64,
}

/// Company with the IBAN of the fake statements, a client and an issued
/// invoice WS-2027-0001 of € 1.210,00 (the first incoming transaction).
async fn fx() -> Fx {
    let (mut app, company) = TestApp::with_company().await;
    sqlx::query("UPDATE companies SET iban = 'NL91 ABNA 0417 1643 00' WHERE id = ?")
        .bind(company)
        .execute(&app.pool)
        .await
        .unwrap();
    app.get("/klanten/nieuw").await;
    app.post("/klanten", &[("name", "Sportclub De Vliegende Kiep")])
        .await;
    let client = app.last_id("clients").await;
    let invoice = issued_invoice(&app, company, client, "WS-2027-0001", 121000).await;
    Fx {
        app,
        company,
        client,
        invoice,
    }
}

async fn issued_invoice(app: &TestApp, company: i64, client: i64, number: &str, total: i64) -> i64 {
    let kind = if total < 0 { "credit" } else { "invoice" };
    sqlx::query(
        "INSERT INTO invoices (company_id, client_id, kind, number, issue_date, due_date, period_from,
             period_to, subtotal_cents, vat_cents, total_cents, company_snapshot_json,
             client_snapshot_json, issued_at, created_at, updated_at)
         VALUES (?, ?, ?, ?, '2027-01-02', '2027-01-16', '2026-12-01', '2026-12-31', ?, 0, ?,
                 '{}', '{}', 't', 't', 't')",
    )
    .bind(company)
    .bind(client)
    .bind(kind)
    .bind(number)
    .bind(total)
    .bind(total)
    .execute(&app.pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

impl Fx {
    async fn import(&mut self, name: &str, bytes: &[u8]) -> common::Resp {
        self.app.get("/bank/importeren").await;
        self.app
            .upload("/bank/importeren", &[], Some(("file", name, bytes)))
            .await
    }

    async fn tx_id(&self, amount: i64) -> i64 {
        sqlx::query_scalar("SELECT id FROM bank_transactions WHERE amount_cents = ?")
            .bind(amount)
            .fetch_one(&self.app.pool)
            .await
            .unwrap()
    }

    async fn paid(&self, invoice: i64) -> i64 {
        self.app
            .count(&format!(
                "SELECT COALESCE(SUM(amount_cents), 0) FROM payments WHERE invoice_id = {invoice} AND archived_at IS NULL"
            ))
            .await
    }

    async fn flash(&mut self, to: &str) -> String {
        self.app.get(to).await.body
    }
}

#[tokio::test]
async fn import_creates_the_account_skips_known_transactions_and_keeps_the_file() {
    let mut x = fx().await;
    let r = x.import("jan.xml", PLAIN).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location.as_deref(), Some("/bank"));
    let page = x.flash("/bank").await;
    assert!(page.contains("3 nieuwe transacties geïmporteerd"), "{page}");
    assert!(page.contains("Sportclub De Vliegende Kiep"));
    assert!(page.contains("€ -42,35"));
    assert!(page.contains("Bijgewerkt"), "tracker");
    assert_eq!(x.app.count("SELECT COUNT(*) FROM bank_accounts").await, 1);
    assert_eq!(
        x.app.count("SELECT COUNT(*) FROM bank_transactions").await,
        3
    );
    let path: String = sqlx::query_scalar("SELECT file_path FROM bank_imports")
        .fetch_one(&x.app.pool)
        .await
        .unwrap();
    assert!(
        path.starts_with(&format!("documents/{}/2027/bank/", x.company)),
        "{path}"
    );
    assert_eq!(
        std::fs::read(x.app.cfg.data_dir.join(&path)).unwrap(),
        PLAIN
    );
    assert!(
        x.app
            .count("SELECT COUNT(*) FROM audit_log WHERE table_name = 'bank_transactions'")
            .await
            == 3
    );

    // the same file again: nothing changes
    x.import("jan.xml", PLAIN).await;
    let page = x.flash("/bank/importeren").await;
    assert!(page.contains("al eerder geïmporteerd"), "{page}");
    assert_eq!(
        x.app.count("SELECT COUNT(*) FROM bank_transactions").await,
        3
    );

    // an overlapping download (other file, same bookings) adds nothing
    let other = String::from_utf8(PLAIN.to_vec())
        .unwrap()
        .replace("NEP-2027-01", "NEP-2027-01-B");
    x.import("jan-opnieuw.xml", other.as_bytes()).await;
    let page = x.flash("/bank/importeren").await;
    assert!(
        page.contains("0 nieuwe transacties geïmporteerd, 3 al aanwezig"),
        "{page}"
    );

    // February with batch details, in a zip; balances continue
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        z.start_file("feb.xml", zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut z, BATCH).unwrap();
        z.finish().unwrap();
    }
    x.import("feb.zip", buf.get_ref()).await;
    let page = x.flash("/bank").await;
    assert!(page.contains("2 nieuwe transacties"), "{page}");
    assert!(!page.contains("sluit niet aan"), "no gap warning: {page}");
    assert_eq!(
        x.app.count("SELECT COUNT(*) FROM bank_transactions").await,
        5
    );
    let batch: String = sqlx::query_scalar(
        "SELECT batch_details_json FROM bank_transactions WHERE amount_cents = -30000",
    )
    .fetch_one(&x.app.pool)
    .await
    .unwrap();
    assert!(batch.contains("Drukkerij Papier"));
}

#[tokio::test]
async fn import_refuses_another_account_and_broken_files() {
    let mut x = fx().await;
    sqlx::query("UPDATE companies SET iban = 'NL20 INGB 0001 2345 67' WHERE id = ?")
        .bind(x.company)
        .execute(&x.app.pool)
        .await
        .unwrap();
    x.import("jan.xml", PLAIN).await;
    let page = x.flash("/bank/importeren").await;
    assert!(page.contains("is niet de rekening van Alfa B.V."), "{page}");
    assert_eq!(
        x.app.count("SELECT COUNT(*) FROM bank_transactions").await,
        0
    );

    // the account belongs to another company
    let other = x.app.create_company("Beta", "BB").await;
    sqlx::query("UPDATE companies SET iban = 'NL91ABNA0417164300' WHERE id = ?")
        .bind(other)
        .execute(&x.app.pool)
        .await
        .unwrap();
    x.app.select_company(other).await;
    x.import("jan.xml", PLAIN).await;
    x.app.select_company(x.company).await;
    x.import("jan.xml", PLAIN).await;
    let page = x.flash("/bank/importeren").await;
    assert!(page.contains("hoort bij een ander bedrijf"), "{page}");
    // … and its transactions are not visible here
    assert!(!x
        .flash("/bank?status=alle")
        .await
        .contains("Vliegende Kiep"));

    x.import("kapot.xml", b"<html>geen afschrift</html>").await;
    let page = x.flash("/bank/importeren").await;
    assert!(page.contains("geen CAMT.053-bestand"), "{page}");
}

#[tokio::test]
async fn link_invoice_creates_a_payment_learns_the_iban_and_unlink_undoes_it() {
    let mut x = fx().await;
    x.import("jan.xml", PLAIN).await;
    let t = x.tx_id(121000).await;
    let page = x.app.get(&format!("/bank/transacties/{t}")).await.body;
    assert!(page.contains("Suggesties"), "{page}");
    assert!(page.contains("WS-2027-0001"));
    let inv = x.invoice.to_string();
    let r = x
        .app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &inv)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // on to the next transaction to handle
    assert_ne!(r.location, Some(format!("/bank/transacties/{t}")));
    assert_eq!(x.paid(x.invoice).await, 121000);
    let iban: String = sqlx::query_scalar("SELECT iban FROM clients WHERE id = ?")
        .bind(x.client)
        .fetch_one(&x.app.pool)
        .await
        .unwrap();
    assert_eq!(iban, "NL02ABNA0123456789");
    let invoice_page = x.app.get(&format!("/facturen/{}", x.invoice)).await.body;
    assert!(invoice_page.contains("Gekoppeld aan"), "{invoice_page}");
    assert!(invoice_page.contains("banktransactie van 12-01-2027"));

    // unlink: the payment it made is archived too
    let link = x.app.last_id("bank_links").await;
    x.app.get(&format!("/bank/transacties/{t}")).await;
    x.app
        .post(&format!("/bank/koppelingen/{link}/ontkoppelen"), &[])
        .await;
    assert_eq!(x.paid(x.invoice).await, 0);
    assert_eq!(
        x.app
            .count("SELECT COUNT(*) FROM bank_links WHERE archived_at IS NULL")
            .await,
        0
    );
    assert_eq!(
        x.app.count("SELECT COUNT(*) FROM bank_links").await,
        1,
        "kept"
    );
}

#[tokio::test]
async fn link_attaches_to_a_manual_payment_and_split_payments_work() {
    let mut x = fx().await;
    // entered by hand before the import
    sqlx::query(
        "INSERT INTO payments (invoice_id, date, amount_cents, method, created_at, updated_at)
         VALUES (?, '2027-01-10', 121000, 'bank', 't', 't')",
    )
    .bind(x.invoice)
    .execute(&x.app.pool)
    .await
    .unwrap();
    x.import("jan.xml", PLAIN).await;
    let t = x.tx_id(121000).await;
    x.app.get(&format!("/bank/transacties/{t}")).await;
    let inv = x.invoice.to_string();
    x.app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &inv)],
        )
        .await;
    assert_eq!(x.paid(x.invoice).await, 121000, "no double payment");
    assert_eq!(x.app.count("SELECT COUNT(*) FROM payments").await, 1);
    // unlinking keeps the manual payment
    let link = x.app.last_id("bank_links").await;
    x.app.get(&format!("/bank/transacties/{t}")).await;
    x.app
        .post(&format!("/bank/koppelingen/{link}/ontkoppelen"), &[])
        .await;
    assert_eq!(x.paid(x.invoice).await, 121000);

    // one transfer paying two invoices
    let a = issued_invoice(&x.app, x.company, x.client, "WS-2027-0002", 100000).await;
    x.app.get(&format!("/bank/transacties/{t}")).await;
    let r = x
        .app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &a.to_string())],
        )
        .await;
    assert_eq!(
        r.location,
        Some(format!("/bank/transacties/{t}")),
        "still € 210 left"
    );
    let page = x.app.get(&format!("/bank/transacties/{t}")).await.body;
    assert!(page.contains("Deels gekoppeld"));
    assert!(page.contains("€ 210,00"));
    let b = issued_invoice(&x.app, x.company, x.client, "WS-2027-0003", 50000).await;
    // more than is left: refused
    let r = x
        .app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &b.to_string()), ("amount", "300,00")],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    x.app.get(&format!("/bank/transacties/{t}")).await;
    x.app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &b.to_string())],
        )
        .await;
    assert_eq!(x.paid(a).await, 100000);
    assert_eq!(x.paid(b).await, 21000, "partly paid");
    let page = x.app.get(&format!("/bank/transacties/{t}")).await.body;
    assert!(page.contains(">Gekoppeld<"), "{page}");
}

#[tokio::test]
async fn invoice_marked_paid_by_hand_is_offered_and_not_paid_twice() {
    let mut x = fx().await;
    // Entered three weeks before the booking date.
    sqlx::query(
        "INSERT INTO payments (invoice_id, date, amount_cents, method, created_at, updated_at)
         VALUES (?, '2026-12-22', 121000, 'bank', 't', 't')",
    )
    .bind(x.invoice)
    .execute(&x.app.pool)
    .await
    .unwrap();
    x.import("jan.xml", PLAIN).await;
    let t = x.tx_id(121000).await;
    let page = x.app.get(&format!("/bank/transacties/{t}")).await.body;
    assert!(page.contains("Suggesties"), "{page}");
    assert!(
        page.contains("al als betaald geregistreerd: € 1.210,00"),
        "{page}"
    );
    let inv = x.invoice.to_string();
    x.app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &inv)],
        )
        .await;
    assert_eq!(x.paid(x.invoice).await, 121000, "no second payment");
    let linked =
        "SELECT COUNT(*) FROM bank_links WHERE archived_at IS NULL AND amount_cents = 121000";
    assert_eq!(x.app.count(linked).await, 1);
    let page = x.app.get(&format!("/facturen/{}", x.invoice)).await.body;
    assert!(page.contains("banktransactie van 12-01-2027"));
}

#[tokio::test]
async fn refund_linked_to_a_credit_note_needs_no_document() {
    use time::macros::date;
    let mut x = fx().await;
    x.import("jan.xml", PLAIN).await;
    let count = |pool: sqlx::SqlitePool, company: i64| async move {
        let (from, to) = (date!(2027 - 01 - 01), date!(2027 - 03 - 31));
        let n = kwartje::modules::bank::count_without_document(&pool, company, from, to).await;
        n.unwrap()
    };
    let before = count(x.app.pool.clone(), x.company).await;
    let credit: i64 = sqlx::query_scalar(
        "INSERT INTO invoices (company_id, client_id, kind, number, issue_date, due_date, period_from,
             period_to, subtotal_cents, vat_cents, total_cents, company_snapshot_json,
             client_snapshot_json, credit_for_invoice_id, issued_at, created_at, updated_at)
         VALUES (?, ?, 'credit', 'WS-2027-0002', '2027-01-03', '2027-01-17', '2026-12-01',
             '2026-12-31', -4235, 0, -4235, '{}', '{}', ?, 't', 't', 't') RETURNING id",
    )
    .bind(x.company)
    .bind(x.client)
    .bind(x.invoice)
    .fetch_one(&x.app.pool)
    .await
    .unwrap();
    let out = x.tx_id(-4235).await;
    // The invoice is unpaid: nothing to refund, so not a suggestion.
    let page = x.app.get(&format!("/bank/transacties/{out}")).await.body;
    assert!(page.contains("verrekend: € 42,35"), "{page}");
    // Paid in full: the credit note is to be refunded.
    let paid = x.tx_id(121000).await;
    x.app.get(&format!("/bank/transacties/{paid}")).await;
    x.app
        .post(
            &format!("/bank/transacties/{paid}/factuur"),
            &[("invoice_id", &x.invoice.to_string()), ("amount", "1210")],
        )
        .await;
    let page = x.app.get(&format!("/bank/transacties/{out}")).await.body;
    assert!(page.contains("open € 42,35"), "{page}");
    x.app
        .post(
            &format!("/bank/transacties/{out}/factuur"),
            &[("invoice_id", &credit.to_string())],
        )
        .await;
    assert_eq!(x.paid(credit).await, -4235);
    assert_eq!(count(x.app.pool.clone(), x.company).await, before - 1);
}

#[tokio::test]
async fn outgoing_needs_a_credit_note_and_archiving_the_payment_reopens() {
    let mut x = fx().await;
    x.import("jan.xml", PLAIN).await;
    let out = x.tx_id(-4235).await;
    x.app.get(&format!("/bank/transacties/{out}")).await;
    let r = x
        .app
        .post(
            &format!("/bank/transacties/{out}/factuur"),
            &[("invoice_id", &x.invoice.to_string())],
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "an expense can't pay an invoice"
    );

    let t = x.tx_id(121000).await;
    x.app.get(&format!("/bank/transacties/{t}")).await;
    x.app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &x.invoice.to_string())],
        )
        .await;
    let pid = x.app.last_id("payments").await;
    x.app.get(&format!("/facturen/{}", x.invoice)).await;
    x.app
        .post(
            &format!("/facturen/{}/betalingen/{pid}/archiveren", x.invoice),
            &[],
        )
        .await;
    assert_eq!(
        x.app
            .count("SELECT COUNT(*) FROM bank_links WHERE archived_at IS NULL")
            .await,
        0,
        "the transaction is open again"
    );
}

#[tokio::test]
async fn upload_from_transaction_ignore_and_monthly_zip() {
    let mut x = fx().await;
    x.import("jan.xml", PLAIN).await;
    let out = x.tx_id(-4235).await;
    x.app.get(&format!("/bank/transacties/{out}")).await;
    let r = x
        .app
        .upload(
            &format!("/bank/transacties/{out}/uploaden"),
            &[
                ("kind", "receipt"),
                ("supplier", "Kantoorartikelen & Zo B.V."),
                ("doc_date", "15-01-2027"),
                ("amount", "42,35"),
                ("vat", "7,35"),
            ],
            Some(("file", "bon.pdf", PDF)),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let doc = x.app.last_id("documents").await;
    let linked: i64 = x
        .app
        .count(&format!(
            "SELECT COUNT(*) FROM bank_links WHERE document_id = {doc}"
        ))
        .await;
    assert_eq!(linked, 1);
    assert!(x
        .app
        .get(&format!("/documenten/{doc}"))
        .await
        .body
        .contains("banktransactie van 15-01-2027"));

    // bank fees: ignored with a reason
    let fee = x.tx_id(-1250).await;
    x.app.get(&format!("/bank/transacties/{fee}")).await;
    let r = x
        .app
        .post(
            &format!("/bank/transacties/{fee}/negeren"),
            &[("reason", "anders")],
        )
        .await;
    assert_eq!(
        r.location,
        Some(format!("/bank/transacties/{fee}")),
        "note needed"
    );
    x.app.get(&format!("/bank/transacties/{fee}")).await;
    x.app
        .post(
            &format!("/bank/transacties/{fee}/negeren"),
            &[("reason", "bankkosten")],
        )
        .await;
    // the invoice
    let t = x.tx_id(121000).await;
    x.app.get(&format!("/bank/transacties/{t}")).await;
    let r = x
        .app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &x.invoice.to_string())],
        )
        .await;
    assert_eq!(r.location.as_deref(), Some("/bank"), "nothing left");
    let page = x.app.get("/bank").await.body;
    assert!(page.contains("Niets meer te koppelen"), "{page}");

    // the month for the accountant
    let page = x.app.get("/bank?maand=2027-01&status=alle").await.body;
    assert!(page.contains("januari 2027"));
    assert!(page.contains("Ontvangen € 1.210,00"));
    let r = x.app.get("/bank/maand/2027-01/export.zip").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers.get("content-type").unwrap(), "application/zip");
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(r.bytes)).unwrap();
    let mut names: Vec<String> = (0..z.len())
        .map(|i| z.by_index(i).unwrap().name().unwrap().to_string())
        .collect();
    names.sort();
    assert!(names.contains(&"transacties.csv".to_string()), "{names:?}");
    assert!(names.contains(&"overzicht.csv".to_string()));
    assert!(
        names
            .iter()
            .any(|n| n == "inkoop/2027-01-15_Kantoorartikelen_Zo_B_V_42,35.pdf"),
        "{names:?}"
    );
    assert!(names
        .iter()
        .any(|n| n.starts_with("afschriften/") && n.ends_with(".xml")));
    let mut csv = String::new();
    z.by_name("transacties.csv")
        .unwrap()
        .read_to_string(&mut csv)
        .unwrap();
    assert!(csv.starts_with('\u{feff}'));
    assert!(csv.contains("Datum;Bedrag;Tegenpartij"));
    assert!(
        csv.contains("2027-01-31;-12,50;;;Kosten zakelijk betalingsverkeer;Genegeerd;;Bankkosten;"),
        "{csv}"
    );
    assert!(csv.contains("Factuur WS-2027-0001"));
    let mut ov = String::new();
    z.by_name("overzicht.csv")
        .unwrap()
        .read_to_string(&mut ov)
        .unwrap();
    assert!(ov.contains("Beginsaldo;1000,00"), "{ov}");
    assert!(ov.contains("Eindsaldo;2155,15"));
    assert!(ov.contains("Nog te koppelen;0"));

    // delivered, then changed afterwards
    x.app.get("/bank?maand=2027-01&status=alle").await;
    x.app.post("/bank/maand/2027-01/aangeleverd", &[]).await;
    let page = x.app.get("/bank?maand=2027-01&status=alle").await.body;
    assert!(page.contains("Aangeleverd op"));
    assert!(!page.contains("na aanlevering gewijzigd"));
    sqlx::query("UPDATE bank_months SET delivered_at = '2000-01-01T00:00:00Z'")
        .execute(&x.app.pool)
        .await
        .unwrap();
    let page = x.app.get("/bank?maand=2027-01&status=alle").await.body;
    assert!(page.contains("na aanlevering gewijzigd"), "{page}");
}

#[tokio::test]
async fn accountant_reads_and_downloads_but_cannot_change() {
    let mut x = fx().await;
    x.import("jan.xml", PLAIN).await;
    let t = x.tx_id(121000).await;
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
    let page = x.app.get("/bank").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page
        .body
        .contains("href=\"/bank/importeren\" role=\"button\""));
    assert_eq!(
        x.app.get("/bank/maand/2027-01/export.zip").await.status,
        StatusCode::OK
    );
    x.app.get(&format!("/bank/transacties/{t}")).await;
    let r = x
        .app
        .post(
            &format!("/bank/transacties/{t}/factuur"),
            &[("invoice_id", &x.invoice.to_string())],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = x
        .app
        .upload("/bank/importeren", &[], Some(("file", "jan.xml", PLAIN)))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn dashboard_shows_the_tracker() {
    let mut x = fx().await;
    let page = x.app.get("/").await.body;
    assert!(page.contains("Nog nooit geïmporteerd"), "{page}");
    x.import("jan.xml", PLAIN).await;
    let page = x.app.get("/").await.body;
    assert!(
        page.contains("Laatste import: vandaag (t/m 31-01-2027)"),
        "{page}"
    );
    assert!(page.contains("3 nog te koppelen"));
    // The closing balance of the latest statement.
    assert!(page.contains("Banksaldo"));
    assert!(page.contains("€ 2.155,15"), "{page}");
    assert!(page.contains("op 31-01-2027"));
    // The balance line: nothing in the year before the statement, and only
    // January in its own year.
    let page = x.app.get("/?jaar=2026").await.body;
    assert!(page.contains("Nog geen afschriften met saldo"));
    let page = x.app.get("/?jaar=2027").await.body;
    assert!(page.contains("Eind januari 2027: € 2.155,15"), "{page}");
    assert!(page.contains("Februari 2027: geen afschrift"));
    assert!(page.contains("Laatste saldo € 2.155,15 op 31-01-2027"));
}

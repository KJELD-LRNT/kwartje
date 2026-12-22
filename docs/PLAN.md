# Business administration app — setup & plan

Web app written in Rust, self-hosted (for example in a Proxmox LXC). A small team uses it to run the administration of one or more companies. Only the team logs in; there is no client-facing part.

## 1. Scope

**In scope**

- Basic administration: companies, settings, users
- Clients, per company (light CRM: contacts, notes, history)
- Hour registration on **tasks**, with **tariffs**
- Invoices generated from hours (and km), payment tracking, reminders, credit notes
- Kilometerregistratie (mileage log)
- Document store: generated sales invoices + uploaded purchase invoices and receipts
- Bank statement import (CAMT.053 files) and matching transactions to invoices and documents, with a monthly export for the accountant (phase 7)
- Reports (Rapportage): invoiced revenue, hours, kilometers and a per-client year overview, each with a chart, a table and CSV download (phase 8)
- CSV export of all data + a fixed backup path

**Out of scope:** double-entry bookkeeping, ledger, live bank integration (PSD2/API; importing downloaded statement files is in scope), BTW-aangifte filing, client portal, native mobile app, accountant login, foreign clients. Clients are Dutch only, so invoices are Dutch only, in euros, with no EU/ICP rules.

## 2. Technical setup

| Layer | Choice |
| --- | --- |
| Web framework | Axum + Tokio |
| UI | Askama templates + htmx + Pico.css (server-rendered, no JS build step, mobile-friendly) |
| Database | SQLite (WAL mode) via sqlx, migrations in `migrations/` |
| Money | Integer cents (`i64`), never floats. VAT rate in basis points (2100 = 21%) |
| PDF invoices | Typst template (`templates/invoice.typ`), rendered with the `typst` CLI |
| Auth | Local accounts, argon2 password hashes, `tower-sessions` (SQLite store), TOTP 2FA |
| CSV | `csv` + `serde` |
| Hosting | Debian 12 LXC on Proxmox (1 vCPU, 512 MB RAM, 8 GB disk), systemd service |
| Access | Tailscale only; app listens on the tailnet IP, HTTPS via `tailscale serve`. Never exposed to the internet |
| Backups | Nightly `kwartje backup` → `backup_dir` → restic offsite; Proxmox Backup Server snapshots the LXC |

**Language: fully Dutch.** All screens, menus, buttons, validation and error messages, emails, invoice and reminder texts, PDF templates and CSV column headers are in Dutch. Dutch formats: dates `25-11-2026`, amounts `€ 1.234,56`, decimal comma, weeks start on Monday, ISO week numbers. Only one language is needed, so the Dutch texts go straight into the templates (no i18n framework), with helpers for dates and amounts. Code, database tables and columns stay in English.

**Repository layout**

```
kwartje/
├── Cargo.toml
├── CLAUDE.md
├── docs/PLAN.md
├── migrations/          # sqlx SQL migrations
├── templates/           # Askama HTML + invoice.typ
├── static/              # htmx, pico.css (vendored, no CDN)
├── src/
│   ├── main.rs          # CLI (serve / backup / export / restore / create-user), config, router
│   ├── config.rs
│   ├── auth.rs
│   ├── db.rs            # pool, migrations, backup (VACUUM INTO)
│   ├── export.rs        # CSV per table + zip
│   ├── format.rs        # Dutch date/amount formatting
│   ├── modules/         # companies, clients, tasks, tariffs, hours, mileage, invoices, documents
│   └── pdf.rs           # Typst render
└── deploy/              # systemd units + timer, config.toml example, install notes
```

**Configuration** (`/etc/kwartje/config.toml`, local dev: `./config.toml`): listen address, `data_dir` (`app.db` + `documents/`), `backup_dir`, backup retention (30 daily / 12 monthly), session secret, SMTP settings (phase 4).

## 3. Data model

Almost every table hangs off `companies`, so one install serves several companies. Every table has `id`, `created_at`, `updated_at`, `created_by`. All writes go to `audit_log`. No hard deletes on business data: archive instead (`archived_at`).

| Table | Key fields | Notes |
| --- | --- | --- |
| `users` | name, email, password_hash, totp_secret | the team (roles: beheerder, medewerker, boekhouder) |
| `companies` | name, kvk, btw_id, iban, address, invoice_prefix, payment_term_days, default_vat_bp, rounding_minutes, logo_path | One row per company |
| `clients` | company_id, name, contact_name, email, phone, address, kvk, btw_id, notes, archived_at | |
| `projects` | company_id, client_id, name, budget_minutes?, budget_cents?, archived_at | Optional grouping per client with an optional budget (hours and/or amount excl. VAT, only shown as progress); own page `/projecten/{id}` |
| `tasks` | company_id, name, client_id?, project_id?, tariff_id?, archived_at | What hours are logged on (e.g. Scouting, Contractonderhandeling, Administratie); usually shared by all clients, `tariff_id` only for a deviating price |
| `tariffs` | company_id, name, unit (hour / km / piece / fixed), price_cents, vat_bp, client_id?, project_id? (legacy, unused), is_default, valid_from, valid_to?, archived_at | `price_cents` may be 0; the default hour tariff of a client / the company is its *uurtarief* |
| `time_entries` | company_id, user_id, client_id?, project_id?, task_id, tariff_id?, date, minutes, description, price_cents?, vat_bp? (snapshot), invoice_line_id? | Locked once invoiced |
| `vehicles` | company_id, name, plate, kind (private / business) | |
| `mileage_entries` | company_id, vehicle_id, user_id, date, from_address, to_address, purpose, client_id?, odometer_start, odometer_end, km, business (bool), tariff_id?, price_cents?, invoice_line_id? | Valid rittenregistratie |
| `saved_routes` | company_id, name, from_address, to_address, km | One-tap trip entry |
| `mileage_rates` | year, rate_cents_per_km | Tax-free rate per year, entered by hand |
| `invoices` | company_id, client_id, number?, issue_date?, due_date?, period_from, period_to, status, subtotal_cents, vat_cents, total_cents, hide_zero_lines, include_hours_spec, pdf_document_id?, credit_for_invoice_id? | Number unique per company; immutable once issued |
| `invoice_lines` | invoice_id, description, quantity_milli, unit_price_cents, vat_bp, line_total_cents, source (hours / km / manual) | |
| `payments` | invoice_id, date, amount_cents, method, note | Partial payments allowed |
| `reminders` | invoice_id, level (1 / 2 / final), sent_at | |
| `documents` | company_id, kind (sales_invoice / purchase_invoice / receipt / other), file_path, sha256, original_name, mime, size, doc_date, supplier?, amount_cents?, vat_cents?, invoice_id?, client_id? | Files on disk, metadata in DB |
| `audit_log` | user_id, table_name, row_id, action, at, diff_json | |
| `bank_accounts` | company_id, iban, name, archived_at | Phase 7; IBAN unique per company |
| `bank_imports` | company_id, bank_account_id, file_path, sha256, original_name, period_from, period_to, opening_balance_cents, closing_balance_cents, tx_new, tx_duplicate | Phase 7; one row per uploaded statement file |
| `bank_transactions` | company_id, bank_account_id, bank_import_id, booking_date, value_date, amount_cents (signed: + received, − paid), counterparty_name, counterparty_iban, description, end_to_end_id, bank_reference, dedup_key, batch_details_json?, ignored_reason?, ignored_note, ignored_at? | Phase 7; imported fields immutable; `dedup_key` unique per account; status (open / matched / ignored) is derived |
| `bank_links` | company_id, bank_transaction_id, invoice_id?, document_id?, payment_id?, amount_cents, archived_at | Phase 7; exactly one of invoice / document; unlinking archives the link (and its payment) |
| `bank_months` | company_id, month (`YYYY-MM`), delivered_at, delivered_by | Phase 7; month marked *aangeleverd* |

Invoice status is derived: `concept` → `verzonden` → `deels betaald` / `betaald`; `vervallen` (overdue) = sent + past due date + not fully paid. Mistakes on an issued invoice are fixed with a credit note (`creditfactuur`), never by editing. A credit note lowers what is still open on its invoice: fully credited = `gecrediteerd`, partly credited = the rest stays open. Only what the client paid beyond that rest is to be refunded; a credit note with nothing to refund is `verrekend`.

## 4. Tasks and tariffs

Hours are always logged on a **task** (`taak`). Tasks are normally generic (one *Scouting* for all clients); a task can be linked to a client and/or project and can carry a **deviating** tariff (e.g. a free *Kennismaking* at € 0).

The price normally comes from the **client**: each client has an *uurtarief* (set on the client form), and the company has a *standaard uurtarief* (set on the company form) for clients without one. Both are stored as the default hour tariff at that level; a change on those forms takes effect from a chosen date as a new version of the tariff (earlier dates keep the old price). The *Tarieven* page is for km tariffs and deviating task tariffs. There are **no project tariffs** (dropped in 0.1.5; old rows with `project_id` are ignored).

**Tariff resolution** when logging an hour, most specific first, and overridable per entry:

1. Task not billable → none
2. Deviating tariff on the task
3. Hourly rate of the client
4. Standard hourly rate of the company
5. None

When an entry is saved, the tariff's price and VAT are **copied** onto the entry (snapshot). Changing a tariff later never alters past entries or invoices.

**No tariff vs. € 0 tariff**

- **No tariff** (`tariff_id` NULL): internal, not billable. Never appears under *Te factureren* or on an invoice. Still counts in hour totals.
- **€ 0 tariff**: billable at € 0,00. Appears on the invoice as a line (e.g. *Kennismakingsgesprek — 1 uur × € 0,00*) to show work done free of charge. Per invoice option `hide_zero_lines`: hide € 0 lines from the invoice and show them only on the hours specification page.

Km work the same way: a tariff with unit `km` makes trips billable.

## 5. Hours → invoice flow

1. *Te factureren* per client, or *Nieuwe factuur → vanuit uren*, pick a period
2. List unbilled hours and km (entries with a tariff, not yet invoiced), grouped by task and tariff, with totals; tick/untick entries
3. Line style: one line per task, per tariff, per project, or per entry
4. Optional hours specification (date, task, description, duration) as page 2 of the PDF
5. Draft opens with lines, VAT per rate and totals; text editable, manual lines can be added
6. Issue (`Definitief maken`): next sequential number (e.g. `JB-2026-0001`), PDF rendered and stored, included entries linked and locked
7. Deleting a draft releases its entries back to *Te factureren*

Rounding per company (e.g. each entry rounded up to 15 minutes), applied when building the invoice; raw minutes stay stored.

**Required on every invoice:** company name, address, KvK and BTW-id; client name and address; invoice date; unique sequential number; delivery date or period; description and quantity; price ex VAT; VAT rate and VAT amount per rate; total. If reverse charge is ever used: "btw verlegd" + client BTW-id.

## 6. Other modules

**Basic administration:** companies (details, logo, prefix, payment term, default VAT, rounding), two users with TOTP, company switcher on every screen, dashboard per company (open and overdue invoices, hours and km this month, yearly hour total per user).

**Clients:** add/edit/archive, search, client page with hours, km, invoices and documents.

**Hours:** quick entry form (date, client, task, tariff prefilled, duration, description), week view per user with totals, unbilled list, yearly total per user per month.

**Invoices & payments:** status overview, ageing per client, payments (full or partial) by hand, email invoice PDF to client via SMTP, reminders (1st, 2nd, final notice) with Dutch templates, credit notes.

**Kilometerregistratie:** trips with odometer readings, saved routes, year overview per vehicle (business vs private km, tax-free allowance = business km × that year's rate).

**Document store:** sales invoice PDFs stored automatically; upload purchase invoices and receipts (PDF/JPG/PNG, mobile-friendly upload page with camera); path `documents/<company_id>/<year>/<kind>/<id>_<name>`; SHA-256 for integrity and duplicates; 7-year retention, no hard deletes.

**Bank (phase 7):** see section 7a.

**Later (phase 6):** quotes (`offertes`) → invoice, recurring invoices, quarterly BTW summary (VAT charged minus VAT on purchase documents) as a helper for the aangifte.

## 7. CSV export and backup

**CSV export**

- `GET /export/<table>.csv?company=&from=&to=` for every table + an export button on every list
- `GET /export/all.zip`: one CSV per table + `manifest.json` (app version, schema version, timestamp, row counts)
- UTF-8 with BOM, `;` separator (Dutch Excel), Dutch column headers, ISO dates, amounts as euros with 2 decimals plus a cents column
- CLI: `kwartje export --out <dir>`

**Backup** — `kwartje backup`, run daily at 02:00 by a systemd timer:

1. `VACUUM INTO` → consistent copy of `app.db` while the app runs
2. Full CSV export into the same folder
3. Copy/sync `documents/`
4. Result: `backup_dir/YYYY-MM-DD/{app.db, csv/, documents/, manifest.json}`; prune to 30 daily + 12 monthly
5. restic pushes `backup_dir` offsite, encrypted (separate timer/script in `deploy/`)
6. Non-zero exit on failure → notification (ntfy / Uptime Kuma push)

**Restore:** `kwartje restore <backup-folder>` — stop service, swap in `app.db` + `documents/`, start. Test quarterly in a throwaway LXC.

## 7a. Bank statements and matching (phase 7)

Goal: every bank transaction is matched to a sales invoice, a purchase document, or explicitly marked as needing none, so a month can be handed to the accountant complete. This is not bookkeeping: no ledger, no categories beyond the ignore reason.

**Import**

- Format: **CAMT.053** (`camt.053.001.02`, ING: *Af- en bijschrijvingen downloaden* → CAMT053 → *CAMT053 XML*). The variant *with batch details* is also accepted: a batch entry stays one transaction, its details are kept in `batch_details_json` for display. Accept a single `.xml` or a `.zip` with several. MT940 and bank CSV: not now.
- The account IBAN in the file must match a `bank_account` of the active company, otherwise the import is refused (no cross-company leaks).
- Duplicates: `dedup_key` = bank reference (`AcctSvcrRef`) when present, else SHA-256 of account + booking date + amount + counterparty IBAN + description + sequence within the file. Overlapping periods and re-imports are safe; the result shows *x nieuw, y al aanwezig*.
- Balance check: opening balance must equal the closing balance of the previous import for that account; a gap shows a warning (*ontbrekende periode*).
- The original file is kept on disk under `documents/<company_id>/<year>/bank/<import_id>_<name>`, with its path and SHA-256 in `bank_imports` (not in `documents`: the document store only takes PDF/JPG/PNG). It is covered by the backup like every other file under `documents/`. The same file imported twice is recognised by its SHA-256.

**Matching**

- **Incoming (+) → sales invoice or credit note.** Linking creates a `payments` row (method `bank`, date = booking date, amount = linked amount), so invoice status, ageing and reminders follow automatically. If the invoice already has a matching manual payment (same amount, date within ± 7 days, not yet linked), the link attaches to that payment instead of creating a duplicate. Negative amounts (refunds) link to credit notes.
- **Outgoing (−) → purchase invoice or receipt** from the document store, or upload a new document from the transaction (mobile camera upload page reused), prefilled with date, supplier and amount.
- **Ignore with reason:** *bankkosten*, *belasting*, *privé*, *eigen rekening*, *anders* (free text). Ignored transactions are listed in the monthly export.
- Split: one transaction can link to several invoices/documents and one invoice can be paid by several transactions. A transaction is `matched` when linked amounts equal its absolute amount; linked total may never exceed it.
- **Suggestions** (user always confirms; no automatic matching in this phase), ranked: invoice number (company prefix) found in the description; amount equals the open amount of an invoice; counterparty IBAN known on a client (`clients.iban`, learned from earlier confirmed links); counterparty name resembles client or supplier; for outgoing, an unlinked document with the same amount within ± 14 days.
- Unlink is allowed: archives the link and its payment, audit-logged; imported transactions themselves are never edited.
- Roles: beheerder and medewerker import, link and ignore. The boekhouder is read-only (as everywhere): sees all bank pages and downloads the monthly export.

**Screens**

- Menu *Bank*: *Importeren*, *Transacties* (filters: *nog te koppelen* (default), gekoppeld, genegeerd, month, in/out, search), and a page per transaction with suggestions, search, upload and ignore; after each action it moves on to the next transaction still to handle.
- Dashboard: count of unmatched transactions and *uitgaven zonder document* in the current quarter.
- **Import tracker** per bank account, on the *Bank* page and the dashboard: *Laatste import: 3 dagen geleden (t/m 30-11-2026)*, with a coloured status based on the last booking date covered (`period_to` of the latest import), matching the monthly routine:
  - **groen**: the previous calendar month is fully imported (`period_to` ≥ last day of the previous month);
  - **oranje**: the previous month is not in yet, but we are within the first 15 days of the current month;
  - **rood**: otherwise (a month or more missing), or never imported.
  Next to it the number of transactions still to match. Thresholds are constants in code, not settings.

**Monthly export for the accountant**

- *Bank → Maand exporteren* (company + month) → zip:
  - `transacties.csv` (Dutch headers, `;`, BOM): datum, bedrag, tegenpartij, IBAN, omschrijving, status, gekoppelde factuur/document (filename), reden;
  - `verkoop/` sales invoice and credit note PDFs linked in that month;
  - `inkoop/` linked purchase invoices and receipts, named `jjjj-mm-dd_Leverancier_bedrag.ext`;
  - the original CAMT file(s);
  - `overzicht.csv`: totals in/out, opening and closing balance, and the list of still unmatched transactions.
- Optional: mark a month *aangeleverd*; changes in that month afterwards show a warning (*na aanlevering gewijzigd*) so the accountant can be sent an update.

**Rules carried over:** all new tables in `export.rs` and the backup manifest; audit log on every insert/update/archive; money in cents; every query scoped by `company_id`; no real bank files in the repo (tests use a fake CAMT fixture modelled on ING's public sample files).

**Tests:** unit tests for the CAMT parser (plain + batch variant), dedup key, balance continuity and suggestion ranking; integration tests for import (incl. wrong-company IBAN), link → payment → invoice status, split payments, unlink, and the monthly zip contents.

## 7b. Reports (Rapportage, phase 8)

A separate menu item *Rapportage* (Boekhouding group). Read-only: no tables, no migrations, nothing to audit; every query scoped by `company_id`. The boekhouder sees everything and can download the CSVs.

Every report has the same shape: year picker (+ view choice) on one row, four key figures, one chart (server-rendered SVG, no JS, hover via `<title>`), a table with the same numbers, and **Exporteer CSV** (`;`, Dutch headers, same rows as the table).

- **Facturen** (per klant / maand / kwartaal / jaar): issued invoices only, bucketed on issue date. *Gefactureerd* is **excl. btw** (`subtotal_cents`); credit notes count negative in their own month. *Nog te ontvangen* is the open amount **incl. btw** (the money still to come in), using the same status logic as the invoice list. Previous year shown as a dot per bar (can be turned off); key figure compares with the same period last year.
- **Uren** (per maand / klant / taak / medewerker): billable (has a tariff snapshot, € 0 included) vs not billable; value = minutes × snapshot price; *effectief uurtarief* = value of billable hours ÷ all hours; *nog niet gefactureerd* = billable value not yet on an invoice.
- **Kilometers** (per maand / voertuig / klant): business vs private km of this company, allowance (business km in a private car × the year's rate), km charged to clients. Odometer reconciliation stays on *Kilometers {jaar}*; the report links to it.
- **Klanten** (one year): one row per client with invoiced (excl. btw), share %, invoices, hours, value of hours, effective rate, business km, average days to payment (last payment − issue date, fully paid invoices only) and open amount (incl. btw). Sortable.

BTW gets no report (the BTW summary is an estimate and stays on its own page). Bank in/out and payment behaviour reports come later, once there is bank data.

## 8. Build plan

1. **Foundation.** Gate: login works and `kwartje backup` produces a correct backup folder.
   - Cargo project, config, CLI subcommands, sqlx migrations, base layout (Dutch), Dutch formatting helpers
   - Auth (argon2 + TOTP), `create-user` CLI, sessions, audit log
   - Companies CRUD + company switcher
   - Generic CSV export (per table + zip), `backup` and `restore` commands
   - `deploy/`: systemd service, backup timer, example config, LXC + Tailscale install notes
2. **Clients, tasks, tariffs, hours.** Gate: real hours are logged for a full week.
3. **Kilometerregistratie.** Gate: one month of trips; year overview matches the odometer.
4. **Invoices + payments.** Gate: first real invoice sent and its payment registered.
5. **Document store.** Gate: one quarter of purchase invoices uploaded and findable.
6. **Hardening and extras.** Restore test, dashboard, quotes, recurring invoices, BTW summary.
7. **Bank statements and matching.** Gate: one full month of ING transactions imported, every transaction matched or ignored, and the monthly zip accepted by the accountant.
   - Migration (bank tables, `clients.iban`), CAMT.053 parser + fixture, import page with dedup and balance check
   - Transaction list + link/unlink/ignore, payment creation, upload-from-transaction
   - Suggestions
   - Monthly export zip, *aangeleverd* marker, dashboard counters
8. **Reports.** Gate: a month into 2027 the Facturen report matches the invoice list and the open amount matches the dashboard.
   - `src/report.rs` (buckets, chart geometry), SVG partial, *Rapportage* nav
   - Facturen, Uren, Kilometers, Klanten + CSV

## 9. Open questions (settled before phase 4)

- Which companies, legal forms (eenmanszaak / BV), BTW-plichtig or KOR?
- Invoice numbering: one series per company; preferred format?
- Any clients with reverse charge (btw verlegd)?
- Car: private car used for business, or company car (full rittenregistratie to prove < 500 private km)?
- Who does bookkeeping/aangifte (accountant, Moneybird, e-Boekhouden)? Decides the export format.
- Offsite backup target, and who holds the restic key besides the beheerder?
- Import existing data (clients, hours, open invoices) at the start?

**Settled for phase 7**

- Monthly export: a plain zip (no accounting-package specific CSV).
- Start fresh: transactions are imported from 1 January 2027 onward (no back-import).
- One ING account per company for now; the model allows more.

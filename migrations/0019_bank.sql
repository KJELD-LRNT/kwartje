-- Phase 7: bank statements (CAMT.053) and matching transactions to invoices
-- and documents. Imported transactions are immutable; links are archived,
-- never deleted. Whether a transaction is open, matched or ignored is derived
-- from its links and its ignored_* columns.

CREATE TABLE bank_accounts (
    id           INTEGER PRIMARY KEY,
    company_id   INTEGER NOT NULL REFERENCES companies(id),
    iban         TEXT    NOT NULL,
    name         TEXT    NOT NULL DEFAULT '',
    archived_at  TEXT,
    created_at   TEXT    NOT NULL,
    updated_at   TEXT    NOT NULL,
    created_by   INTEGER REFERENCES users(id),
    UNIQUE (id, company_id),
    UNIQUE (company_id, iban)
);

-- One row per uploaded statement file. The file itself lives under
-- documents/<company_id>/<year>/bank/ (not in `documents`, which only takes
-- PDF/JPG/PNG).
CREATE TABLE bank_imports (
    id                     INTEGER PRIMARY KEY,
    company_id             INTEGER NOT NULL REFERENCES companies(id),
    bank_account_id        INTEGER NOT NULL,
    file_path              TEXT    NOT NULL UNIQUE,
    sha256                 TEXT    NOT NULL,
    original_name          TEXT    NOT NULL,
    period_from            TEXT    NOT NULL,
    period_to              TEXT    NOT NULL,
    opening_balance_cents  INTEGER,
    closing_balance_cents  INTEGER,
    tx_new                 INTEGER NOT NULL DEFAULT 0,
    tx_duplicate           INTEGER NOT NULL DEFAULT 0,
    created_at             TEXT    NOT NULL,
    updated_at             TEXT    NOT NULL,
    created_by             INTEGER REFERENCES users(id),
    UNIQUE (id, company_id),
    UNIQUE (bank_account_id, sha256),
    FOREIGN KEY (bank_account_id, company_id) REFERENCES bank_accounts (id, company_id)
);
CREATE INDEX bank_imports_account ON bank_imports (bank_account_id, period_to);

CREATE TABLE bank_transactions (
    id                  INTEGER PRIMARY KEY,
    company_id          INTEGER NOT NULL REFERENCES companies(id),
    bank_account_id     INTEGER NOT NULL,
    bank_import_id      INTEGER NOT NULL,
    booking_date        TEXT    NOT NULL,
    value_date          TEXT,
    amount_cents        INTEGER NOT NULL CHECK (amount_cents <> 0),
    counterparty_name   TEXT    NOT NULL DEFAULT '',
    counterparty_iban   TEXT    NOT NULL DEFAULT '',
    description         TEXT    NOT NULL DEFAULT '',
    end_to_end_id       TEXT    NOT NULL DEFAULT '',
    bank_reference      TEXT    NOT NULL DEFAULT '',
    dedup_key           TEXT    NOT NULL,
    batch_details_json  TEXT,
    ignored_reason      TEXT CHECK (ignored_reason IN ('bankkosten', 'belasting', 'prive', 'eigen_rekening', 'anders')),
    ignored_note        TEXT    NOT NULL DEFAULT '',
    ignored_at          TEXT,
    created_at          TEXT    NOT NULL,
    updated_at          TEXT    NOT NULL,
    created_by          INTEGER REFERENCES users(id),
    UNIQUE (id, company_id),
    UNIQUE (bank_account_id, dedup_key),
    FOREIGN KEY (bank_account_id, company_id) REFERENCES bank_accounts (id, company_id),
    FOREIGN KEY (bank_import_id, company_id) REFERENCES bank_imports (id, company_id)
);
CREATE INDEX bank_transactions_company ON bank_transactions (company_id, booking_date);

CREATE TABLE bank_links (
    id                   INTEGER PRIMARY KEY,
    company_id           INTEGER NOT NULL REFERENCES companies(id),
    bank_transaction_id  INTEGER NOT NULL,
    invoice_id           INTEGER,
    document_id          INTEGER,
    payment_id           INTEGER REFERENCES payments(id),
    -- 1 when linking created the payment (unlinking archives it too); 0 when
    -- the link was attached to a payment entered by hand.
    payment_created      INTEGER NOT NULL DEFAULT 0 CHECK (payment_created IN (0, 1)),
    amount_cents         INTEGER NOT NULL CHECK (amount_cents > 0),
    archived_at          TEXT,
    created_at           TEXT    NOT NULL,
    updated_at           TEXT    NOT NULL,
    created_by           INTEGER REFERENCES users(id),
    CHECK ((invoice_id IS NULL) <> (document_id IS NULL)),
    FOREIGN KEY (bank_transaction_id, company_id) REFERENCES bank_transactions (id, company_id),
    FOREIGN KEY (invoice_id, company_id) REFERENCES invoices (id, company_id),
    FOREIGN KEY (document_id, company_id) REFERENCES documents (id, company_id)
);
CREATE INDEX bank_links_transaction ON bank_links (bank_transaction_id);
CREATE INDEX bank_links_invoice ON bank_links (invoice_id);
CREATE INDEX bank_links_document ON bank_links (document_id);
CREATE UNIQUE INDEX bank_links_payment ON bank_links (payment_id)
    WHERE payment_id IS NOT NULL AND archived_at IS NULL;

-- A month handed to the accountant ("aangeleverd").
CREATE TABLE bank_months (
    id            INTEGER PRIMARY KEY,
    company_id    INTEGER NOT NULL REFERENCES companies(id),
    month         TEXT    NOT NULL,
    delivered_at  TEXT    NOT NULL,
    delivered_by  INTEGER REFERENCES users(id),
    created_at    TEXT    NOT NULL,
    updated_at    TEXT    NOT NULL,
    UNIQUE (company_id, month)
);

-- Learned from confirmed links; used for suggestions.
ALTER TABLE clients ADD COLUMN iban TEXT NOT NULL DEFAULT '';

CREATE TRIGGER bank_accounts_no_delete BEFORE DELETE ON bank_accounts
BEGIN
    SELECT RAISE(ABORT, 'bank_accounts: rows are archived, not deleted');
END;

CREATE TRIGGER bank_imports_no_delete BEFORE DELETE ON bank_imports
BEGIN
    SELECT RAISE(ABORT, 'bank_imports: rows are kept');
END;

CREATE TRIGGER bank_imports_immutable BEFORE UPDATE ON bank_imports
WHEN NEW.company_id IS NOT OLD.company_id OR NEW.bank_account_id IS NOT OLD.bank_account_id
  OR NEW.sha256 IS NOT OLD.sha256 OR NEW.period_from IS NOT OLD.period_from
  OR NEW.period_to IS NOT OLD.period_to
  OR NEW.opening_balance_cents IS NOT OLD.opening_balance_cents
  OR NEW.closing_balance_cents IS NOT OLD.closing_balance_cents
BEGIN
    SELECT RAISE(ABORT, 'bank_imports: imported statements are immutable');
END;

CREATE TRIGGER bank_transactions_no_delete BEFORE DELETE ON bank_transactions
BEGIN
    SELECT RAISE(ABORT, 'bank_transactions: rows are kept');
END;

CREATE TRIGGER bank_transactions_immutable BEFORE UPDATE ON bank_transactions
WHEN NEW.company_id IS NOT OLD.company_id OR NEW.bank_account_id IS NOT OLD.bank_account_id
  OR NEW.bank_import_id IS NOT OLD.bank_import_id OR NEW.booking_date IS NOT OLD.booking_date
  OR NEW.value_date IS NOT OLD.value_date OR NEW.amount_cents IS NOT OLD.amount_cents
  OR NEW.counterparty_name IS NOT OLD.counterparty_name
  OR NEW.counterparty_iban IS NOT OLD.counterparty_iban
  OR NEW.description IS NOT OLD.description OR NEW.end_to_end_id IS NOT OLD.end_to_end_id
  OR NEW.bank_reference IS NOT OLD.bank_reference OR NEW.dedup_key IS NOT OLD.dedup_key
  OR NEW.batch_details_json IS NOT OLD.batch_details_json
BEGIN
    SELECT RAISE(ABORT, 'bank_transactions: imported fields are immutable');
END;

CREATE TRIGGER bank_links_no_delete BEFORE DELETE ON bank_links
BEGIN
    SELECT RAISE(ABORT, 'bank_links: rows are archived, not deleted');
END;

CREATE TRIGGER bank_links_immutable BEFORE UPDATE ON bank_links
WHEN NEW.company_id IS NOT OLD.company_id
  OR NEW.bank_transaction_id IS NOT OLD.bank_transaction_id
  OR NEW.invoice_id IS NOT OLD.invoice_id OR NEW.document_id IS NOT OLD.document_id
  OR NEW.payment_id IS NOT OLD.payment_id OR NEW.payment_created IS NOT OLD.payment_created
  OR NEW.amount_cents IS NOT OLD.amount_cents
BEGIN
    SELECT RAISE(ABORT, 'bank_links: only archived_at may change');
END;

CREATE TRIGGER bank_months_no_delete BEFORE DELETE ON bank_months
BEGIN
    SELECT RAISE(ABORT, 'bank_months: rows are kept');
END;

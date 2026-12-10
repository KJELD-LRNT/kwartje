//! Bank statements (pure, unit-tested): CAMT.053 parsing, the duplicate key
//! of a transaction, balance continuity, the import tracker and match
//! suggestions. No database access here.
//!
//! Amounts are parsed straight from the decimal text into cents; floats are
//! never involved.

use std::io::Read;

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::Serialize;
use sha2::{Digest, Sha256};
use time::{Date, Duration};

use crate::format;

/// Largest statement file (or zip) we accept.
pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;

// ---------- parsed statement ----------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchPart {
    pub name: String,
    pub iban: String,
    pub amount_cents: i64,
    pub description: String,
    pub end_to_end_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub booking_date: Date,
    pub value_date: Option<Date>,
    /// Signed: + received (CRDT), − paid (DBIT).
    pub amount_cents: i64,
    pub counterparty_name: String,
    pub counterparty_iban: String,
    pub description: String,
    pub end_to_end_id: String,
    pub bank_reference: String,
    /// More than one transaction in a single booking (the "with batch
    /// details" download).
    pub batch: Vec<BatchPart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub iban: String,
    pub from: Date,
    pub to: Date,
    pub opening_cents: Option<i64>,
    pub closing_cents: Option<i64>,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("Dit is geen CAMT.053-bestand.")]
    NotCamt,
    #[error("Het bestand bevat afschriften van meer dan één rekening.")]
    MixedAccounts,
    #[error("Het bestand bevat een bedrag in een andere valuta dan euro.")]
    Currency,
    #[error("Het bestand is beschadigd of onvolledig ({0}).")]
    Broken(String),
    #[error("Het bestand is te groot.")]
    TooLarge,
}

// ---------- a tiny element tree ----------

#[derive(Debug, Default)]
struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<Node>,
}

impl Node {
    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }
    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }
    /// Follow a path of child names.
    fn at(&self, path: &[&str]) -> Option<&Node> {
        path.iter().try_fold(self, |n, p| n.child(p))
    }
    fn text_at(&self, path: &[&str]) -> String {
        self.at(path)
            .map(|n| n.text.trim().to_string())
            .unwrap_or_default()
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

fn local(name: &str) -> String {
    name.rsplit(':').next().unwrap_or(name).to_string()
}

fn parse_tree(xml: &[u8]) -> Result<Node, ParseError> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<Node> = vec![Node::default()];
    let mut buf = Vec::new();
    let broken = |e: &dyn std::fmt::Display| ParseError::Broken(e.to_string());
    loop {
        match reader.read_event_into(&mut buf).map_err(|e| broken(&e))? {
            Event::Start(e) => {
                let mut n = Node {
                    name: local(e.name().as_ref()),
                    ..Node::default()
                };
                for a in e.attributes().flatten() {
                    let v = a
                        .normalized_value(quick_xml::XmlVersion::default())
                        .map(|v| v.into_owned())
                        .unwrap_or_default();
                    n.attrs.push((local(a.key.as_ref()), v));
                }
                stack.push(n);
            }
            Event::Empty(e) => {
                let n = Node {
                    name: local(e.name().as_ref()),
                    ..Node::default()
                };
                stack.last_mut().expect("root").children.push(n);
            }
            Event::End(_) => {
                let n = stack.pop().expect("open element");
                match stack.last_mut() {
                    Some(parent) => parent.children.push(n),
                    None => return Err(broken(&"onverwacht einde")),
                }
            }
            Event::Text(t) => {
                if let Some(n) = stack.last_mut() {
                    n.text.push_str(&t.xml10_content());
                }
            }
            Event::CData(t) => {
                if let Some(n) = stack.last_mut() {
                    n.text.push_str(&t.xml10_content());
                }
            }
            Event::GeneralRef(r) => {
                if let Some(n) = stack.last_mut() {
                    let raw = format!("&{};", r.xml10_content());
                    let s = quick_xml::escape::unescape(&raw).map_err(|e| broken(&e))?;
                    n.text.push_str(&s);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if stack.len() != 1 {
        return Err(broken(&"element niet afgesloten"));
    }
    Ok(stack.pop().expect("root"))
}

// ---------- values ----------

/// `"1234.56"` → 123456. At most two decimals; no sign, no exponent.
pub fn parse_decimal_cents(s: &str) -> Option<i64> {
    let s = s.trim();
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if int.is_empty()
        || frac.len() > 2
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let int: i64 = int.parse().ok()?;
    let frac: i64 = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().ok()? * 10,
        _ => frac.parse().ok()?,
    };
    int.checked_mul(100)?.checked_add(frac)
}

/// `2027-01-05` or `2027-01-05T10:00:00+01:00` → date.
fn parse_camt_date(s: &str) -> Option<Date> {
    format::parse_iso_date(s.trim().get(..10)?)
}

fn amount(node: &Node) -> Result<i64, ParseError> {
    if let Some(c) = node.attr("Ccy") {
        if c != "EUR" {
            return Err(ParseError::Currency);
        }
    }
    parse_decimal_cents(&node.text)
        .ok_or_else(|| ParseError::Broken(format!("bedrag '{}'", node.text.trim())))
}

fn signed(cents: i64, ind: &str) -> i64 {
    if ind == "DBIT" {
        -cents
    } else {
        cents
    }
}

fn compact_iban(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_uppercase()
}

/// One space between words, no surrounding whitespace.
fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Remittance text of a transaction: unstructured lines, else the structured
/// creditor reference, else the additional info.
fn description(tx: &Node) -> String {
    let ustrd: Vec<String> = tx
        .child("RmtInf")
        .map(|r| r.all("Ustrd").map(|u| u.text.trim().to_string()).collect())
        .unwrap_or_default();
    let d = squash(&ustrd.join(" "));
    if !d.is_empty() {
        return d;
    }
    let r = tx.text_at(&["RmtInf", "Strd", "CdtrRefInf", "Ref"]);
    if !r.is_empty() {
        return r;
    }
    squash(&tx.text_at(&["AddtlTxInf"]))
}

/// Name and IBAN of the other party: the debtor for money received, the
/// creditor for money paid.
fn counterparty(tx: &Node, credit: bool) -> (String, String) {
    let (party, acct) = if credit {
        ("Dbtr", "DbtrAcct")
    } else {
        ("Cdtr", "CdtrAcct")
    };
    let p = tx.child("RltdPties");
    let name = p
        .map(|p| {
            let n = p.text_at(&[party, "Nm"]);
            if n.is_empty() {
                p.text_at(&[&format!("Ultmt{party}"), "Nm"])
            } else {
                n
            }
        })
        .unwrap_or_default();
    let iban = p
        .map(|p| compact_iban(&p.text_at(&[acct, "Id", "IBAN"])))
        .unwrap_or_default();
    (squash(&name), iban)
}

fn non_ref(s: String) -> String {
    if s == "NOTPROVIDED" {
        String::new()
    } else {
        s
    }
}

fn parse_entry(n: &Node) -> Result<Entry, ParseError> {
    let ind = n.text_at(&["CdtDbtInd"]);
    let credit = ind == "CRDT";
    let amount_cents = signed(
        amount(
            n.child("Amt")
                .ok_or_else(|| ParseError::Broken("Amt".into()))?,
        )?,
        &ind,
    );
    let booking_date = n
        .child("BookgDt")
        .and_then(|d| {
            let s = d.text_at(&["Dt"]);
            let s = if s.is_empty() {
                d.text_at(&["DtTm"])
            } else {
                s
            };
            parse_camt_date(&s)
        })
        .ok_or_else(|| ParseError::Broken("boekdatum".into()))?;
    let value_date = n.child("ValDt").and_then(|d| {
        let s = d.text_at(&["Dt"]);
        let s = if s.is_empty() {
            d.text_at(&["DtTm"])
        } else {
            s
        };
        parse_camt_date(&s)
    });
    let txs: Vec<&Node> = n.all("NtryDtls").flat_map(|d| d.all("TxDtls")).collect();
    let bank_reference = n.text_at(&["AcctSvcrRef"]);
    let addtl = squash(&n.text_at(&["AddtlNtryInf"]));
    let mut e = Entry {
        booking_date,
        value_date,
        amount_cents,
        counterparty_name: String::new(),
        counterparty_iban: String::new(),
        description: String::new(),
        end_to_end_id: String::new(),
        bank_reference,
        batch: Vec::new(),
    };
    match txs.as_slice() {
        [] => e.description = addtl,
        [tx] => {
            let (name, iban) = counterparty(tx, credit);
            e.counterparty_name = name;
            e.counterparty_iban = iban;
            e.description = description(tx);
            if e.description.is_empty() {
                e.description = addtl;
            }
            e.end_to_end_id = non_ref(tx.text_at(&["Refs", "EndToEndId"]));
        }
        many => {
            for tx in many {
                let (name, iban) = counterparty(tx, credit);
                let part_amount = tx
                    .at(&["AmtDtls", "TxAmt", "Amt"])
                    .or_else(|| tx.child("Amt"))
                    .map(amount)
                    .transpose()?
                    .map(|c| signed(c, &ind))
                    .unwrap_or(0);
                e.batch.push(BatchPart {
                    name,
                    iban,
                    amount_cents: part_amount,
                    description: description(tx),
                    end_to_end_id: non_ref(tx.text_at(&["Refs", "EndToEndId"])),
                });
            }
            e.description = if addtl.is_empty() {
                format!("Verzamelboeking ({} transacties)", many.len())
            } else {
                addtl
            };
        }
    }
    Ok(e)
}

fn balance(stmt: &Node, code: &str) -> Result<Option<(Date, i64)>, ParseError> {
    for b in stmt.all("Bal") {
        if b.text_at(&["Tp", "CdOrPrtry", "Cd"]) == code {
            let cents = signed(
                amount(
                    b.child("Amt")
                        .ok_or_else(|| ParseError::Broken("saldo".into()))?,
                )?,
                &b.text_at(&["CdtDbtInd"]),
            );
            let d = parse_camt_date(&b.text_at(&["Dt", "Dt"]))
                .or_else(|| parse_camt_date(&b.text_at(&["Dt", "DtTm"])));
            return Ok(d.map(|d| (d, cents)));
        }
    }
    Ok(None)
}

/// Parse a CAMT.053 document (one or more `Stmt` of the same account).
pub fn parse_camt053(xml: &[u8]) -> Result<Statement, ParseError> {
    let root = parse_tree(xml)?;
    let doc = root.child("Document").ok_or(ParseError::NotCamt)?;
    let ns_ok = doc
        .attrs
        .iter()
        .any(|(k, v)| k == "xmlns" && v.contains("camt.053"));
    let bk = doc.child("BkToCstmrStmt").ok_or(ParseError::NotCamt)?;
    if !ns_ok && bk.child("Stmt").is_none() {
        return Err(ParseError::NotCamt);
    }
    let stmts: Vec<&Node> = bk.all("Stmt").collect();
    if stmts.is_empty() {
        return Err(ParseError::NotCamt);
    }
    let mut iban: Option<String> = None;
    let mut entries = Vec::new();
    let mut from: Option<Date> = None;
    let mut to: Option<Date> = None;
    let mut opening: Option<(Date, i64)> = None;
    let mut closing: Option<(Date, i64)> = None;
    for s in stmts {
        let i = compact_iban(&s.text_at(&["Acct", "Id", "IBAN"]));
        if i.is_empty() {
            return Err(ParseError::Broken("rekeningnummer".into()));
        }
        match &iban {
            None => iban = Some(i),
            Some(prev) if *prev != i => return Err(ParseError::MixedAccounts),
            _ => {}
        }
        let f = parse_camt_date(&s.text_at(&["FrToDt", "FrDtTm"]));
        let t = parse_camt_date(&s.text_at(&["FrToDt", "ToDtTm"]));
        let op = balance(s, "OPBD")?.or(balance(s, "PRCD")?);
        let cl = balance(s, "CLBD")?;
        for n in s.all("Ntry") {
            entries.push(parse_entry(n)?);
        }
        // Period: the statement's own range, else the balance dates.
        let sf = f.or(op.map(|(d, _)| d));
        let st = t.or(cl.map(|(d, _)| d));
        if let Some(sf) = sf {
            from = Some(from.map_or(sf, |x| x.min(sf)));
        }
        if let Some(st) = st {
            to = Some(to.map_or(st, |x| x.max(st)));
        }
        if let Some(o) = op {
            if opening.is_none_or(|(d, _)| o.0 < d) {
                opening = Some(o);
            }
        }
        if let Some(c) = cl {
            if closing.is_none_or(|(d, _)| c.0 >= d) {
                closing = Some(c);
            }
        }
    }
    let min_b = entries.iter().map(|e| e.booking_date).min();
    let max_b = entries.iter().map(|e| e.booking_date).max();
    let from = from
        .or(min_b)
        .ok_or_else(|| ParseError::Broken("periode".into()))?;
    let to = to
        .or(max_b)
        .ok_or_else(|| ParseError::Broken("periode".into()))?;
    entries.sort_by_key(|e| e.booking_date);
    Ok(Statement {
        iban: iban.expect("at least one statement"),
        from: min_b.map_or(from, |m| m.min(from)),
        to: max_b.map_or(to, |m| m.max(to)),
        opening_cents: opening.map(|(_, c)| c),
        closing_cents: closing.map(|(_, c)| c),
        entries,
    })
}

/// An uploaded file: one CAMT.053 XML, or a zip holding one or more.
/// Returns `(name, xml bytes)` per statement file.
pub fn unpack(name: &str, bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, ParseError> {
    if !bytes.starts_with(b"PK\x03\x04") {
        return Ok(vec![(name.to_string(), bytes.to_vec())]);
    }
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| ParseError::Broken(e.to_string()))?;
    let mut out = Vec::new();
    let mut total = 0usize;
    for i in 0..zip.len() {
        let mut f = zip
            .by_index(i)
            .map_err(|e| ParseError::Broken(e.to_string()))?;
        let full = f
            .name()
            .map_err(|e| ParseError::Broken(e.to_string()))?
            .into_owned();
        if f.is_dir() || !full.to_lowercase().ends_with(".xml") {
            continue;
        }
        let n = full.rsplit('/').next().unwrap_or("").to_string();
        let mut buf = Vec::new();
        (&mut f)
            .take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| ParseError::Broken(e.to_string()))?;
        total += buf.len();
        if total > MAX_FILE_BYTES {
            return Err(ParseError::TooLarge);
        }
        out.push((n, buf));
    }
    if out.is_empty() {
        return Err(ParseError::NotCamt);
    }
    Ok(out)
}

// ---------- duplicates ----------

/// Stable key of a transaction within its account. The same booking in two
/// overlapping downloads gets the same key; two identical bookings on the
/// same day differ by `occurrence` (their order among identical entries).
pub fn dedup_key(iban: &str, e: &Entry, occurrence: usize) -> String {
    let mut h = Sha256::new();
    for part in [
        iban,
        &format::iso_date(e.booking_date),
        &e.amount_cents.to_string(),
        &e.counterparty_iban,
        &e.counterparty_name,
        &e.description,
        &e.end_to_end_id,
        &e.bank_reference,
        &occurrence.to_string(),
    ] {
        h.update(part.as_bytes());
        h.update([0u8]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Keys for all entries of a statement, in order.
pub fn dedup_keys(s: &Statement) -> Vec<String> {
    let mut seen: std::collections::HashMap<String, usize> = Default::default();
    s.entries
        .iter()
        .map(|e| {
            let base = dedup_key(&s.iban, e, 0);
            let n = seen.entry(base.clone()).or_default();
            let key = if *n == 0 {
                base
            } else {
                dedup_key(&s.iban, e, *n)
            };
            *n += 1;
            key
        })
        .collect()
}

// ---------- balance continuity ----------

/// A gap or overlap mismatch with the previous import of the account.
pub fn balance_gap(
    prev_closing: Option<i64>,
    opening: Option<i64>,
    prev_to: Option<Date>,
    from: Date,
) -> bool {
    match (prev_to, prev_closing, opening) {
        // Directly following the previous period: balances must match.
        (Some(pt), Some(c), Some(o)) if from == pt + Duration::days(1) => c != o,
        // A gap in dates.
        (Some(pt), _, _) => from > pt + Duration::days(1),
        _ => false,
    }
}

// ---------- import tracker ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    Groen,
    Oranje,
    Rood,
}

impl Freshness {
    pub fn css(self) -> &'static str {
        match self {
            Freshness::Groen => "groen",
            Freshness::Oranje => "oranje",
            Freshness::Rood => "rood",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Freshness::Groen => "Bij",
            Freshness::Oranje => "Vorige maand nog importeren",
            Freshness::Rood => "Achter",
        }
    }
}

/// Last day an orange status is allowed (day of the month).
pub const ORANGE_UNTIL_DAY: u8 = 15;

fn first_of_month(d: Date) -> Date {
    d.replace_day(1).expect("day 1 exists")
}

/// Green: the previous calendar month is fully imported. Orange: it is not,
/// but we are in the first 15 days of this month and nothing older is
/// missing. Red: anything else, or never imported.
pub fn freshness(today: Date, last_to: Option<Date>) -> Freshness {
    let Some(last) = last_to else {
        return Freshness::Rood;
    };
    let prev_end = first_of_month(today) - Duration::days(1);
    if last >= prev_end {
        return Freshness::Groen;
    }
    let prev_prev_end = first_of_month(prev_end) - Duration::days(1);
    if today.day() <= ORANGE_UNTIL_DAY && last >= prev_prev_end {
        Freshness::Oranje
    } else {
        Freshness::Rood
    }
}

/// `vandaag`, `gisteren`, `3 dagen geleden`.
pub fn days_ago(today: Date, d: Date) -> String {
    match (today - d).whole_days() {
        i64::MIN..=0 => "vandaag".into(),
        1 => "gisteren".into(),
        n => format!("{n} dagen geleden"),
    }
}

// ---------- suggestions ----------

/// What we know of a possible match (an open invoice or a document).
#[derive(Debug, Clone)]
pub struct Candidate {
    /// Invoice number (empty for documents).
    pub number: String,
    /// Open amount for invoices, document amount for documents (positive).
    pub open_cents: i64,
    pub date: Date,
    /// Client or supplier name.
    pub name: String,
    /// Known client IBAN (empty if unknown).
    pub iban: String,
}

/// Lower case letters and digits only.
fn alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

const LEGAL_FORMS: &[&str] = &[
    "bv", "b.v.", "vof", "v.o.f.", "nv", "n.v.", "cv", "holding", "de", "het", "en", "&",
];

fn name_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric() && c != '.' && c != '&')
        .map(|t| t.to_lowercase())
        .filter(|t| t.len() > 1 && !LEGAL_FORMS.contains(&t.as_str()))
        .map(|t| alnum(&t))
        .filter(|t| !t.is_empty())
        .collect()
}

/// The counterparty name resembles the candidate's name: they share a
/// significant word (legal forms and articles ignored).
pub fn names_resemble(a: &str, b: &str) -> bool {
    let ta = name_tokens(a);
    let tb = name_tokens(b);
    ta.iter().any(|t| t.len() >= 3 && tb.contains(t))
}

/// Score of a candidate for a transaction; 0 = not a suggestion.
/// Invoice number in the description: 50; exact amount: 30; known IBAN: 30;
/// similar name: 15; within 14 days (documents only): 10.
pub fn score(
    amount_abs: i64,
    booking: Date,
    description: &str,
    cp_name: &str,
    cp_iban: &str,
    c: &Candidate,
) -> u32 {
    let mut s = 0;
    let number = alnum(&c.number);
    if number.len() >= 4 && alnum(description).contains(&number) {
        s += 50;
    }
    if c.open_cents == amount_abs {
        s += 30;
    }
    if !c.iban.is_empty() && c.iban == cp_iban {
        s += 30;
    }
    if names_resemble(cp_name, &c.name) {
        s += 15;
    }
    if c.number.is_empty() && (booking - c.date).whole_days().abs() <= 14 {
        s += 10;
    }
    // A name or date alone is not enough.
    if s < 30 {
        0
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    pub const PLAIN: &str = include_str!("../tests/fixtures/camt053_nep.xml");
    pub const BATCH: &str = include_str!("../tests/fixtures/camt053_nep_batch.xml");

    #[test]
    fn decimals_to_cents() {
        assert_eq!(parse_decimal_cents("1234.56"), Some(123456));
        assert_eq!(parse_decimal_cents("12.5"), Some(1250));
        assert_eq!(parse_decimal_cents("7"), Some(700));
        assert_eq!(parse_decimal_cents("0.01"), Some(1));
        assert_eq!(parse_decimal_cents("1.234"), None);
        assert_eq!(parse_decimal_cents("-5.00"), None);
        assert_eq!(parse_decimal_cents("1e3"), None);
        assert_eq!(parse_decimal_cents(""), None);
    }

    #[test]
    fn parses_plain_statement() {
        let s = parse_camt053(PLAIN.as_bytes()).unwrap();
        assert_eq!(s.iban, "NL91ABNA0417164300");
        assert_eq!(s.from, date!(2027 - 01 - 01));
        assert_eq!(s.to, date!(2027 - 01 - 31));
        assert_eq!(s.opening_cents, Some(100000));
        assert_eq!(s.closing_cents, Some(100000 + 121000 - 4235 - 1250));
        assert_eq!(s.entries.len(), 3);
        let inc = &s.entries[0];
        assert_eq!(inc.amount_cents, 121000);
        assert_eq!(inc.counterparty_name, "Sportclub De Vliegende Kiep");
        assert_eq!(inc.counterparty_iban, "NL02ABNA0123456789");
        assert_eq!(inc.description, "Factuur WS-2027-0001 dank u wel");
        assert_eq!(inc.end_to_end_id, "E2E-0001");
        let out = &s.entries[1];
        assert_eq!(out.amount_cents, -4235);
        assert_eq!(out.counterparty_name, "Kantoorartikelen & Zo B.V.");
        let fee = &s.entries[2];
        assert_eq!(fee.amount_cents, -1250);
        assert_eq!(fee.counterparty_name, "");
        assert_eq!(fee.description, "Kosten zakelijk betalingsverkeer");
        assert!(s.entries.iter().all(|e| e.batch.is_empty()));
    }

    #[test]
    fn parses_batch_details_and_multiple_statements() {
        let s = parse_camt053(BATCH.as_bytes()).unwrap();
        assert_eq!(s.from, date!(2027 - 02 - 01));
        assert_eq!(s.to, date!(2027 - 02 - 02));
        assert_eq!(s.opening_cents, Some(215515));
        assert_eq!(s.closing_cents, Some(190515));
        assert_eq!(s.entries.len(), 2);
        let b = &s.entries[0];
        assert_eq!(b.amount_cents, -30000);
        assert_eq!(b.batch.len(), 2);
        assert_eq!(b.batch[0].amount_cents, -10000);
        assert_eq!(b.batch[1].name, "Drukkerij Papier");
        assert_eq!(b.description, "Verzamelbetaling");
    }

    #[test]
    fn rejects_other_files() {
        assert_eq!(parse_camt053(b"<html></html>"), Err(ParseError::NotCamt));
        assert!(matches!(
            parse_camt053(b"<Document><BkTo"),
            Err(ParseError::Broken(_))
        ));
        let usd = PLAIN.replace("Ccy=\"EUR\">1210.00", "Ccy=\"USD\">1210.00");
        assert_eq!(parse_camt053(usd.as_bytes()), Err(ParseError::Currency));
    }

    #[test]
    fn unpacks_zip_or_passes_xml() {
        let one = unpack("a.xml", PLAIN.as_bytes()).unwrap();
        assert_eq!(one.len(), 1);
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let o = zip::write::SimpleFileOptions::default();
            z.start_file("jan.xml", o).unwrap();
            std::io::Write::write_all(&mut z, PLAIN.as_bytes()).unwrap();
            z.start_file("leesmij.txt", o).unwrap();
            z.finish().unwrap();
        }
        let files = unpack("x.zip", buf.get_ref()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "jan.xml");
    }

    #[test]
    fn dedup_keys_are_stable_and_split_identical_bookings() {
        let s = parse_camt053(PLAIN.as_bytes()).unwrap();
        let k1 = dedup_keys(&s);
        assert_eq!(k1, dedup_keys(&s));
        let mut twice = s.clone();
        twice.entries.insert(1, s.entries[0].clone());
        let k2 = dedup_keys(&twice);
        assert_eq!(k2[0], k1[0]);
        assert_ne!(k2[1], k2[0]);
        // a later download starting after the first entry keeps the others' keys
        let mut later = s.clone();
        later.entries.remove(0);
        assert_eq!(dedup_keys(&later), k1[1..].to_vec());
    }

    #[test]
    fn balance_continuity() {
        let jan31 = date!(2027 - 01 - 31);
        assert!(!balance_gap(
            Some(500),
            Some(500),
            Some(jan31),
            date!(2027 - 02 - 01)
        ));
        assert!(balance_gap(
            Some(500),
            Some(400),
            Some(jan31),
            date!(2027 - 02 - 01)
        ));
        assert!(balance_gap(
            Some(500),
            Some(500),
            Some(jan31),
            date!(2027 - 02 - 03)
        ));
        // overlap is fine
        assert!(!balance_gap(
            Some(500),
            Some(1),
            Some(jan31),
            date!(2027 - 01 - 15)
        ));
        // first import
        assert!(!balance_gap(None, Some(1), None, date!(2027 - 01 - 01)));
    }

    #[test]
    fn tracker_colours() {
        let nov30 = Some(date!(2027 - 11 - 30));
        let oct31 = Some(date!(2027 - 10 - 31));
        let sep30 = Some(date!(2027 - 09 - 30));
        assert_eq!(freshness(date!(2027 - 12 - 01), nov30), Freshness::Groen);
        assert_eq!(freshness(date!(2027 - 12 - 31), nov30), Freshness::Groen);
        assert_eq!(freshness(date!(2027 - 12 - 01), oct31), Freshness::Oranje);
        assert_eq!(freshness(date!(2027 - 12 - 15), oct31), Freshness::Oranje);
        assert_eq!(freshness(date!(2027 - 12 - 16), oct31), Freshness::Rood);
        assert_eq!(freshness(date!(2027 - 12 - 01), sep30), Freshness::Rood);
        assert_eq!(freshness(date!(2027 - 12 - 01), None), Freshness::Rood);
        // partly imported previous month: still orange early in the month
        assert_eq!(
            freshness(date!(2027 - 12 - 03), Some(date!(2027 - 11 - 20))),
            Freshness::Oranje
        );
        // across the year boundary
        assert_eq!(
            freshness(date!(2028 - 01 - 10), Some(date!(2027 - 12 - 31))),
            Freshness::Groen
        );
        assert_eq!(
            days_ago(date!(2027 - 12 - 03), date!(2027 - 11 - 30)),
            "3 dagen geleden"
        );
        assert_eq!(
            days_ago(date!(2027 - 12 - 03), date!(2027 - 12 - 02)),
            "gisteren"
        );
    }

    #[test]
    fn suggestion_scores() {
        let inv = Candidate {
            number: "WS-2027-0001".into(),
            open_cents: 121000,
            date: date!(2027 - 01 - 02),
            name: "Sportclub De Vliegende Kiep".into(),
            iban: String::new(),
        };
        let d = date!(2027 - 01 - 10);
        let full = score(
            121000,
            d,
            "Factuur WS 2027 0001",
            "SC Vliegende Kiep",
            "NL02",
            &inv,
        );
        assert_eq!(full, 50 + 30 + 15);
        assert_eq!(score(121000, d, "betaling", "Iemand", "NL02", &inv), 30);
        assert_eq!(score(5000, d, "betaling", "Vliegende Kiep", "", &inv), 0);
        let known = Candidate {
            iban: "NL02".into(),
            ..inv.clone()
        };
        assert_eq!(score(5000, d, "x", "", "NL02", &known), 30);
        let doc = Candidate {
            number: String::new(),
            open_cents: 4235,
            date: date!(2027 - 01 - 05),
            name: "Kantoorartikelen & Zo".into(),
            iban: String::new(),
        };
        assert_eq!(
            score(
                4235,
                d,
                "Bestelling",
                "Kantoorartikelen & Zo B.V.",
                "",
                &doc
            ),
            30 + 15 + 10
        );
        assert!(names_resemble(
            "Kantoorartikelen & Zo B.V.",
            "kantoorartikelen"
        ));
        assert!(!names_resemble("De BV", "Het BV"));
    }
}

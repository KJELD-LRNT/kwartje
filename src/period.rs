//! Periods for lists and exports: a month, a quarter, a year, the last N
//! days, this year up to today, or an own from/to range. Pure (no database),
//! so the parsing, ranges and labels are unit tested.
//!
//! In a url the period is `periode=`: `2026-11` (month), `2026-k4`
//! (quarter), `2026` (year), `30d` / `90d` / `180d`, `ytd`; an own range is
//! `van=jjjj-mm-dd&tot=jjjj-mm-dd` without `periode`.

use time::{Date, Duration, Month};

use crate::format;

/// The "last N days" choices offered in the picker.
pub const LAST_DAYS: [u16; 3] = [30, 90, 180];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Month(i32, Month),
    /// Quarter 1–4.
    Quarter(i32, u8),
    Year(i32),
    /// From 1 January up to and including today.
    YearToDate,
    /// The last N days up to and including today.
    LastDays(u16),
    /// An own range (inclusive); `to` is never before `from`.
    Custom(Date, Date),
}

fn first_of(y: i32, m: Month) -> Option<Date> {
    Date::from_calendar_date(y, m, 1).ok()
}

fn last_of(y: i32, m: Month) -> Option<Date> {
    let next = if m == Month::December {
        first_of(y + 1, Month::January)?
    } else {
        first_of(y, m.next())?
    };
    next.previous_day()
}

fn year_ok(y: i32) -> bool {
    (2000..=2100).contains(&y)
}

impl Period {
    pub fn this_month(today: Date) -> Self {
        Period::Month(today.year(), today.month())
    }

    /// Read `periode` (or, when empty, `van`/`tot`). `None` for anything
    /// that is not a valid period; an empty input gives `None` too, so the
    /// caller picks its default.
    pub fn parse(periode: &str, van: &str, tot: &str) -> Option<Self> {
        let p = periode.trim().to_lowercase();
        if p.is_empty() {
            let (from, to) = (format::parse_date(van)?, format::parse_date(tot)?);
            if to < from || !year_ok(from.year()) || !year_ok(to.year()) {
                return None;
            }
            return Some(Period::Custom(from, to));
        }
        if p == "ytd" {
            return Some(Period::YearToDate);
        }
        if let Some(n) = p.strip_suffix('d') {
            let n: u16 = n.parse().ok()?;
            return LAST_DAYS.contains(&n).then_some(Period::LastDays(n));
        }
        if let Some((y, rest)) = p.split_once('-') {
            let y: i32 = y.parse().ok().filter(|y| year_ok(*y))?;
            if let Some(q) = rest.strip_prefix('k') {
                let q: u8 = q.parse().ok().filter(|q| (1..=4).contains(q))?;
                return Some(Period::Quarter(y, q));
            }
            let m = Month::try_from(rest.parse::<u8>().ok()?).ok()?;
            return Some(Period::Month(y, m));
        }
        let y: i32 = p.parse().ok().filter(|y| year_ok(*y))?;
        Some(Period::Year(y))
    }

    /// First and last day (inclusive).
    pub fn range(&self, today: Date) -> (Date, Date) {
        let jan1 = |y| first_of(y, Month::January).expect("valid date");
        match *self {
            Period::Month(y, m) => (
                first_of(y, m).expect("valid date"),
                last_of(y, m).expect("valid date"),
            ),
            Period::Quarter(y, q) => {
                let m0 = Month::try_from((q - 1) * 3 + 1).expect("valid month");
                let m2 = Month::try_from(q * 3).expect("valid month");
                (
                    first_of(y, m0).expect("valid date"),
                    last_of(y, m2).expect("valid date"),
                )
            }
            Period::Year(y) => (jan1(y), last_of(y, Month::December).expect("valid date")),
            Period::YearToDate => (jan1(today.year()), today),
            Period::LastDays(n) => (today - Duration::days(i64::from(n) - 1), today),
            Period::Custom(a, b) => (a, b),
        }
    }

    /// `jjjj-mm-dd` bounds, for queries.
    pub fn iso_range(&self, today: Date) -> (String, String) {
        let (a, b) = self.range(today);
        (format::iso_date(a), format::iso_date(b))
    }

    /// Dutch label: `november 2026`, `kwartaal 4 2026`, `2026`,
    /// `afgelopen 30 dagen`, `2026 tot vandaag`, `01-11-2026 t/m 30-11-2026`.
    pub fn label(&self, today: Date) -> String {
        match *self {
            Period::Month(y, m) => format!("{} {y}", format::month_name(m)),
            Period::Quarter(y, q) => format!("kwartaal {q} {y}"),
            Period::Year(y) => y.to_string(),
            Period::YearToDate => format!("{} tot vandaag", today.year()),
            Period::LastDays(n) => format!("afgelopen {n} dagen"),
            Period::Custom(a, b) => format!("{} t/m {}", format::date(a), format::date(b)),
        }
    }

    /// Query string for this period (without `?`/`&`).
    pub fn query(&self) -> String {
        match *self {
            Period::Month(y, m) => format!("periode={y:04}-{:02}", u8::from(m)),
            Period::Quarter(y, q) => format!("periode={y:04}-k{q}"),
            Period::Year(y) => format!("periode={y:04}"),
            Period::YearToDate => "periode=ytd".into(),
            Period::LastDays(n) => format!("periode={n}d"),
            Period::Custom(a, b) => {
                format!("van={}&tot={}", format::iso_date(a), format::iso_date(b))
            }
        }
    }

    /// The period before (`-1`) or after (`+1`) this one, for month,
    /// quarter and year; `None` for the others.
    pub fn step(&self, dir: i32) -> Option<Period> {
        match *self {
            Period::Month(y, m) => {
                let idx = y * 12 + i32::from(u8::from(m)) - 1 + dir;
                let (y, m) = (idx.div_euclid(12), idx.rem_euclid(12) + 1);
                year_ok(y).then(|| Period::Month(y, Month::try_from(m as u8).expect("1..=12")))
            }
            Period::Quarter(y, q) => {
                let idx = y * 4 + i32::from(q) - 1 + dir;
                let (y, q) = (idx.div_euclid(4), idx.rem_euclid(4) + 1);
                year_ok(y).then_some(Period::Quarter(y, q as u8))
            }
            Period::Year(y) => year_ok(y + dir).then_some(Period::Year(y + dir)),
            _ => None,
        }
    }

    /// The year the picker opens on.
    pub fn year(&self, today: Date) -> i32 {
        match *self {
            Period::Month(y, _) | Period::Quarter(y, _) | Period::Year(y) => y,
            _ => self.range(today).1.year(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    const TODAY: Date = date!(2026 - 12 - 14);

    #[test]
    fn parses() {
        assert_eq!(
            Period::parse("2026-11", "", ""),
            Some(Period::Month(2026, Month::November))
        );
        assert_eq!(
            Period::parse("2026-K4", "", ""),
            Some(Period::Quarter(2026, 4))
        );
        assert_eq!(Period::parse("2025", "", ""), Some(Period::Year(2025)));
        assert_eq!(Period::parse("90d", "", ""), Some(Period::LastDays(90)));
        assert_eq!(Period::parse("ytd", "", ""), Some(Period::YearToDate));
        assert_eq!(
            Period::parse("", "2026-11-03", "05-11-2026"),
            Some(Period::Custom(date!(2026 - 11 - 03), date!(2026 - 11 - 05)))
        );
        for bad in ["2026-13", "2026-k5", "45d", "1999", "abc", "2026-"] {
            assert_eq!(Period::parse(bad, "", ""), None, "{bad}");
        }
        assert_eq!(Period::parse("", "", ""), None);
        assert_eq!(
            Period::parse("", "2026-11-05", "2026-11-03"),
            None,
            "to before from"
        );
    }

    #[test]
    fn ranges() {
        let r = |p: Period| p.iso_range(TODAY);
        assert_eq!(
            r(Period::Month(2026, Month::February)),
            ("2026-02-01".into(), "2026-02-28".into())
        );
        assert_eq!(
            r(Period::Quarter(2026, 4)),
            ("2026-10-01".into(), "2026-12-31".into())
        );
        assert_eq!(
            r(Period::Year(2025)),
            ("2025-01-01".into(), "2025-12-31".into())
        );
        assert_eq!(
            r(Period::YearToDate),
            ("2026-01-01".into(), "2026-12-14".into())
        );
        assert_eq!(
            r(Period::LastDays(30)),
            ("2026-11-15".into(), "2026-12-14".into()),
            "30 days including today"
        );
    }

    #[test]
    fn labels_and_queries() {
        let m = Period::Month(2026, Month::November);
        assert_eq!(m.label(TODAY), "november 2026");
        assert_eq!(m.query(), "periode=2026-11");
        assert_eq!(Period::Quarter(2026, 4).label(TODAY), "kwartaal 4 2026");
        assert_eq!(Period::YearToDate.label(TODAY), "2026 tot vandaag");
        assert_eq!(Period::LastDays(90).label(TODAY), "afgelopen 90 dagen");
        let c = Period::Custom(date!(2026 - 11 - 03), date!(2026 - 11 - 05));
        assert_eq!(c.label(TODAY), "03-11-2026 t/m 05-11-2026");
        assert_eq!(c.query(), "van=2026-11-03&tot=2026-11-05");
        // Every query parses back to the same period.
        for p in [
            m,
            Period::Quarter(2026, 1),
            Period::Year(2026),
            Period::YearToDate,
            Period::LastDays(180),
            c,
        ] {
            let q = p.query();
            let get = |k: &str| {
                q.split('&')
                    .find_map(|kv| kv.strip_prefix(&format!("{k}=")).map(str::to_string))
                    .unwrap_or_default()
            };
            assert_eq!(
                Period::parse(&get("periode"), &get("van"), &get("tot")),
                Some(p)
            );
        }
    }

    #[test]
    fn steps() {
        assert_eq!(
            Period::Month(2026, Month::January).step(-1),
            Some(Period::Month(2025, Month::December))
        );
        assert_eq!(
            Period::Month(2026, Month::December).step(1),
            Some(Period::Month(2027, Month::January))
        );
        assert_eq!(
            Period::Quarter(2026, 4).step(1),
            Some(Period::Quarter(2027, 1))
        );
        assert_eq!(Period::Year(2026).step(-1), Some(Period::Year(2025)));
        assert_eq!(Period::LastDays(30).step(1), None);
    }
}

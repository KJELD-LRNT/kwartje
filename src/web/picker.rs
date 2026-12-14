//! What `templates/_period_picker.html` shows: the chosen period, links for
//! every choice, and the other filters of the page kept in those links.

use time::Date;

use crate::format;
use crate::period::{Period, LAST_DAYS};
use crate::report::MONTHS_SHORT;

pub struct Picker {
    /// Path the choices go to, e.g. `/klanten/3/uren`.
    pub action: String,
    /// Other filters of the page, kept in every link (plain ASCII values
    /// the page itself chose, so no escaping is needed).
    pub hidden: Vec<(String, String)>,
    /// `action?filters&`: append `periode=…` for a link.
    pub base: String,
    pub period: Period,
    pub label: String,
    /// Year the panel opens on.
    pub year: i32,
    /// Bounds (`jjjj-mm-dd`) for the own-range fields.
    pub from: String,
    pub to: String,
    /// (href, small text, text, is current)
    pub quick: Vec<(String, String, String, bool)>,
    pub prev_href: Option<String>,
    pub next_href: Option<String>,
}

impl Picker {
    pub fn new(action: &str, hidden: Vec<(String, String)>, period: Period, today: Date) -> Self {
        let mut base = format!("{action}?");
        for (k, v) in &hidden {
            base.push_str(&format!("{k}={v}&"));
        }
        let href = |p: Period| format!("{base}{}", p.query());
        let mut quick: Vec<_> = LAST_DAYS
            .iter()
            .map(|n| {
                let p = Period::LastDays(*n);
                (
                    href(p),
                    "Afgelopen".into(),
                    format!("{n} dagen"),
                    p == period,
                )
            })
            .collect();
        quick.push((
            href(Period::YearToDate),
            "Dit jaar".into(),
            "tot vandaag".into(),
            period == Period::YearToDate,
        ));
        let (from, to) = period.range(today);
        Picker {
            prev_href: period.step(-1).map(href),
            next_href: period.step(1).map(href),
            label: period.label(today),
            year: period.year(today),
            from: format::iso_date(from),
            to: format::iso_date(to),
            quick,
            action: action.into(),
            hidden,
            base,
            period,
        }
    }

    /// The whole year shown (`0`), or the one before (`-1`) / after (`1`).
    pub fn year_href(&self, offset: i32) -> String {
        format!("{}periode={:04}", self.base, self.year + offset)
    }
    pub fn quarter_href(&self, q: &i32) -> String {
        format!("{}periode={:04}-k{q}", self.base, self.year)
    }
    pub fn month_href(&self, m: &i32) -> String {
        format!("{}periode={:04}-{m:02}", self.base, self.year)
    }
    pub fn is_quarter(&self, q: &i32) -> bool {
        matches!(self.period, Period::Quarter(y, pq) if y == self.year && i32::from(pq) == *q)
    }
    pub fn is_month(&self, m: &i32) -> bool {
        matches!(self.period, Period::Month(y, pm) if y == self.year && i32::from(u8::from(pm)) == *m)
    }
    pub fn month_short(&self, m: &i32) -> &'static str {
        usize::try_from(*m - 1)
            .ok()
            .and_then(|i| MONTHS_SHORT.get(i))
            .copied()
            .unwrap_or("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;
    use time::Month;

    #[test]
    fn links_keep_the_other_filters() {
        let p = Picker::new(
            "/klanten/3/uren",
            vec![("filter".into(), "declarabel".into())],
            Period::Month(2026, Month::November),
            date!(2026 - 12 - 14),
        );
        assert_eq!(p.label, "november 2026");
        assert_eq!(
            p.month_href(&2),
            "/klanten/3/uren?filter=declarabel&periode=2026-02"
        );
        assert_eq!(
            p.prev_href.as_deref(),
            Some("/klanten/3/uren?filter=declarabel&periode=2026-10")
        );
        assert!(p.is_month(&11) && !p.is_month(&10));
        assert_eq!(
            p.quick[0].0,
            "/klanten/3/uren?filter=declarabel&periode=30d"
        );
        assert_eq!(
            (p.from.as_str(), p.to.as_str()),
            ("2026-11-01", "2026-11-30")
        );
    }
}

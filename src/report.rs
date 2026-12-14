//! Reports (Rapportage): pure helpers without a database. Bucketing dates
//! into months/quarters, a few ratios, and server-rendered SVG bar charts
//! (no JS; every bar has a `<title>` so hovering shows the exact value).
//!
//! Money stays `i64` cents; floats are only used for chart coordinates.

use std::fmt::Write;

use crate::format;

/// Months of the year, short Dutch labels for chart axes.
pub const MONTHS_SHORT: [&str; 12] = [
    "jan", "feb", "mrt", "apr", "mei", "jun", "jul", "aug", "sep", "okt", "nov", "dec",
];

/// Whole euros for chart labels: `€ 8.848`, `€ -260`.
pub fn euros(cents: i64) -> String {
    let e = div_round(cents, 100).unwrap_or(0);
    let sign = if e < 0 { "-" } else { "" };
    format!("€ {sign}{}", format::group_thousands(e.unsigned_abs()))
}

/// A count with thousands separators: `1.240`.
pub fn num(n: i64) -> String {
    let sign = if n < 0 { "-" } else { "" };
    format!("{sign}{}", format::group_thousands(n.unsigned_abs()))
}

/// Whole hours for chart labels: `92 u`.
pub fn hours_short(minutes: i64) -> String {
    format!("{} u", num(div_round(minutes, 60).unwrap_or(0)))
}

/// Month number (1–12) of an ISO date `jjjj-mm-dd`.
pub fn month_of(iso: &str) -> Option<usize> {
    let m: usize = iso.get(5..7)?.parse().ok()?;
    (1..=12).contains(&m).then_some(m)
}

/// Year of an ISO date.
pub fn year_of(iso: &str) -> Option<i32> {
    iso.get(0..4)?.parse().ok()
}

/// Quarter (1–4) of an ISO date.
pub fn quarter_of(iso: &str) -> Option<usize> {
    month_of(iso).map(|m| (m - 1) / 3 + 1)
}

/// Whole days from `from` to `to` (ISO dates).
pub fn days_between(from: &str, to: &str) -> Option<i64> {
    let a = format::parse_iso_date(from)?;
    let b = format::parse_iso_date(to)?;
    Some((b - a).whole_days())
}

/// `a / b` rounded half away from zero; `None` when `b` is 0.
pub fn div_round(a: i64, b: i64) -> Option<i64> {
    if b == 0 {
        return None;
    }
    let (a, b) = if b < 0 { (-a, -b) } else { (a, b) };
    Some(if a >= 0 {
        (a + b / 2) / b
    } else {
        -((-a + b / 2) / b)
    })
}

/// Average of whole numbers, rounded half up; `None` for an empty list.
pub fn average(values: &[i64]) -> Option<i64> {
    div_round(values.iter().sum(), values.len() as i64)
}

/// Value per hour in cents: `cents` earned over `minutes`.
pub fn per_hour(cents: i64, minutes: i64) -> Option<i64> {
    div_round(cents.checked_mul(60)?, minutes)
}

/// Share of `part` in `total` as `37%`; `–` when the total is not positive.
pub fn share(part: i64, total: i64) -> String {
    if total <= 0 {
        return "–".into();
    }
    match div_round(part.saturating_mul(100), total) {
        Some(p) => format!("{p}%"),
        None => "–".into(),
    }
}

/// Change from `prev` to `now` as `+ 8,4%` / `- 3,0%`; `None` when there is
/// nothing to compare with.
pub fn change(now: i64, prev: i64) -> Option<String> {
    if prev <= 0 {
        return None;
    }
    let permille = div_round(now.saturating_sub(prev).saturating_mul(1000), prev)?;
    let sign = if permille < 0 { "-" } else { "+" };
    let a = permille.unsigned_abs();
    Some(format!("{sign} {},{}%", a / 10, a % 10))
}

/// Keep the `n` largest rows (by value) and fold the rest into "Overig".
pub fn top_n(mut rows: Vec<(String, i64)>, n: usize) -> Vec<(String, i64)> {
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if rows.len() <= n {
        return rows;
    }
    let rest: i64 = rows[n..].iter().map(|r| r.1).sum();
    let count = rows.len() - n;
    rows.truncate(n);
    rows.push((format!("Overig ({count})"), rest));
    rows
}

// ---------- SVG ----------

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// A bar segment from `y0` (the side at the baseline) to `y1` (the data
/// end), rounded 4px at the data end only.
fn segment(x: f64, w: f64, y0: f64, y1: f64, round: bool) -> String {
    let h = (y1 - y0).abs();
    if h < 0.5 {
        return String::new();
    }
    let r = if round { 4f64.min(h).min(w / 2.0) } else { 0.0 };
    let dir = if y1 < y0 { -1.0 } else { 1.0 };
    let e = y1 - dir * r;
    format!(
        "M{x:.1},{y0:.1}V{e:.1}Q{x:.1},{y1:.1} {xr:.1},{y1:.1}H{xl:.1}Q{xw:.1},{y1:.1} {xw:.1},{e:.1}V{y0:.1}Z",
        xr = x + r,
        xl = x + w - r,
        xw = x + w,
    )
}

/// One column of a vertical bar chart: `a` (may be negative when it is the
/// only series), `b` stacked on top (≥ 0), and an optional previous-year
/// value drawn as a dot.
#[derive(Debug, Clone, Default)]
pub struct Column {
    pub label: String,
    pub a: i64,
    pub b: i64,
    pub prev: Option<i64>,
    /// Hover text.
    pub title: String,
}

const W: f64 = 1000.0;

/// A "nice" axis step (1, 2 or 5 × 10ⁿ display units) that splits `span`
/// display units into at most 5 parts.
fn nice_step(span: i64) -> i64 {
    let mut pow = 1i64;
    loop {
        for m in [1, 2, 5] {
            let step = m * pow;
            if span <= step * 5 {
                return step;
            }
        }
        pow = pow.saturating_mul(10);
        if pow > i64::MAX / 10 {
            return pow;
        }
    }
}

/// Vertical bars, one per column, with a value axis and grid lines on the
/// left. `unit` is one display unit in the values' own unit (60 for minutes
/// shown as hours, 100 for cents shown as euros, 1 for km): axis lines fall
/// on whole multiples of it. Only the highest (and the lowest negative)
/// column get a value label; the table under the chart has every number.
pub fn columns_svg(cols: &[Column], unit: i64, fmt: impl Fn(i64) -> String) -> String {
    let (h, top, bottom, left) = (280.0, 26.0, 28.0, 78.0);
    let unit = unit.max(1);
    let total = |c: &Column| c.a + c.b.max(0);
    let data_max = cols
        .iter()
        .map(|c| total(c).max(c.prev.unwrap_or(0)))
        .max()
        .unwrap_or(0)
        .max(0);
    let data_min = cols.iter().map(|c| c.a.min(0)).min().unwrap_or(0);
    // Axis ends on whole steps, at least one step above zero.
    // Both ≥ 0 (i64::div_ceil is not stable).
    let ceil = |a: i64, b: i64| (a + b - 1) / b;
    let up = ceil(data_max, unit);
    let down = ceil(-data_min, unit);
    let step = nice_step((up + down).max(1));
    let max = ceil(up, step).max(1) * step * unit;
    let min = -(ceil(down, step) * step * unit);
    let range = (max - min).max(1) as f64;
    let plot = h - top - bottom;
    let scale = plot / range;
    let zero = top + max as f64 * scale;
    let y = |v: i64| zero - v as f64 * scale;
    let n = cols.len().max(1) as f64;
    let slot = (W - left) / n;
    let bw = (slot * 0.56).min(46.0);
    let hi = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| total(c) > 0)
        .max_by_key(|(i, c)| (total(c), std::cmp::Reverse(*i)))
        .map(|(i, _)| i);
    let lo = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| c.a < 0)
        .min_by_key(|(_, c)| c.a)
        .map(|(i, _)| i);

    let mut s = format!(r#"<svg class="chart-svg" viewBox="0 0 {W} {h}" role="img">"#);
    // Grid lines and their values.
    let mut v = min;
    while v <= max {
        let gy = y(v);
        let class = if v == 0 { "axis" } else { "grid" };
        let label = if v == 0 { "0".to_string() } else { fmt(v) };
        let _ = write!(
            s,
            r#"<line class="{class}" x1="{left}" x2="{W}" y1="{gy:.1}" y2="{gy:.1}"/><text class="tick yval" x="{:.1}" y="{:.1}" text-anchor="end">{}</text>"#,
            left - 10.0,
            gy + 4.5,
            esc(&label)
        );
        v += step * unit;
    }
    for (i, c) in cols.iter().enumerate() {
        let x0 = left + slot * i as f64;
        let x = x0 + (slot - bw) / 2.0;
        let cx = x + bw / 2.0;
        let _ = write!(s, "<g><title>{}</title>", esc(&c.title));
        // Hit target: the whole slot.
        let _ = write!(
            s,
            r#"<rect class="hit" x="{x0:.1}" y="0" width="{slot:.1}" height="{h}"/>"#
        );
        let has_b = c.b > 0;
        if c.a != 0 {
            let _ = write!(
                s,
                r#"<path class="bar-a" d="{}"/>"#,
                segment(x, bw, zero, y(c.a), !has_b || c.a < 0)
            );
        }
        if has_b {
            let base = y(c.a.max(0)) - if c.a > 0 { 2.0 } else { 0.0 };
            let _ = write!(
                s,
                r#"<path class="bar-b" d="{}"/>"#,
                segment(x, bw, base, y(c.a.max(0) + c.b).min(base), true)
            );
        }
        if let Some(p) = c.prev {
            let _ = write!(
                s,
                r#"<circle class="bar-prev" cx="{cx:.1}" cy="{:.1}" r="4.5"/>"#,
                y(p.max(min))
            );
        }
        if Some(i) == hi {
            let top_y = y(total(c)).min(c.prev.map(|p| y(p) - 6.0).unwrap_or(f64::MAX));
            let _ = write!(
                s,
                r#"<text class="val" x="{cx:.1}" y="{:.1}" text-anchor="middle">{}</text>"#,
                top_y - 7.0,
                esc(&fmt(total(c)))
            );
        }
        if Some(i) == lo {
            let _ = write!(
                s,
                r#"<text class="val" x="{cx:.1}" y="{:.1}" text-anchor="middle">{}</text>"#,
                y(c.a) + 15.0,
                esc(&fmt(c.a))
            );
        }
        let _ = write!(
            s,
            r#"<text class="tick" x="{cx:.1}" y="{:.1}" text-anchor="middle">{}</text></g>"#,
            h - 8.0,
            esc(&c.label)
        );
    }
    s.push_str("</svg>");
    s
}

/// One row of a horizontal bar chart.
#[derive(Debug, Clone, Default)]
pub struct HRow {
    pub label: String,
    pub value: i64,
    pub title: String,
}

/// Horizontal bars, largest first as given, each labelled at its end.
/// Negative values draw no bar (the label still says the number).
pub fn rows_svg(rows: &[HRow], fmt: impl Fn(i64) -> String) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let (row_h, left, right) = (30.0, 250.0, 120.0);
    let h = (rows.len().max(1) as f64) * row_h + 4.0;
    let max = rows.iter().map(|r| r.value).max().unwrap_or(0).max(1) as f64;
    let span = W - left - right;
    let mut s = format!(r#"<svg class="chart-svg rows" viewBox="0 0 {W} {h}" role="img">"#);
    for (i, r) in rows.iter().enumerate() {
        let y0 = i as f64 * row_h + 4.0;
        let len = (r.value.max(0) as f64 / max * span).max(0.0);
        let label: String = if r.label.chars().count() > 34 {
            r.label.chars().take(33).collect::<String>() + "…"
        } else {
            r.label.clone()
        };
        let _ = write!(
            s,
            r#"<g><title>{}</title><rect class="hit" x="0" y="{y0:.1}" width="{W}" height="{row_h}"/><text class="tick name" x="{:.1}" y="{:.1}" text-anchor="end">{}</text>"#,
            esc(&r.title),
            left - 12.0,
            y0 + 18.0,
            esc(&label)
        );
        if len >= 1.0 {
            let _ = write!(
                s,
                r#"<path class="bar-a" d="M{left},{:.1}H{:.1}Q{:.1},{:.1} {:.1},{:.1}V{:.1}Q{:.1},{:.1} {:.1},{:.1}H{left}Z"/>"#,
                y0 + 4.0,
                left + len - 4f64.min(len),
                left + len,
                y0 + 4.0,
                left + len,
                y0 + 4.0 + 4f64.min(len),
                y0 + 22.0 - 4f64.min(len),
                left + len,
                y0 + 22.0,
                left + len - 4f64.min(len),
                y0 + 22.0,
            );
        }
        let _ = write!(
            s,
            r#"<text class="val" x="{:.1}" y="{:.1}">{}</text></g>"#,
            left + len + 8.0,
            y0 + 18.0,
            esc(&fmt(r.value))
        );
    }
    s.push_str("</svg>");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets() {
        assert_eq!(month_of("2027-03-31"), Some(3));
        assert_eq!(quarter_of("2027-03-31"), Some(1));
        assert_eq!(quarter_of("2027-04-01"), Some(2));
        assert_eq!(quarter_of("2027-12-31"), Some(4));
        assert_eq!(year_of("2027-12-31"), Some(2027));
        assert_eq!(month_of("2027-13-01"), None);
        assert_eq!(month_of("x"), None);
    }

    #[test]
    fn rounding_and_ratios() {
        assert_eq!(div_round(5, 2), Some(3));
        assert_eq!(div_round(-5, 2), Some(-3));
        assert_eq!(div_round(1, 0), None);
        assert_eq!(average(&[10, 11]), Some(11));
        assert_eq!(average(&[]), None);
        // € 85,00 over 1:00 → € 85,00 per hour; € 100,00 over 0:45 → € 133,33
        assert_eq!(per_hour(8500, 60), Some(8500));
        assert_eq!(per_hour(10000, 45), Some(13333));
        assert_eq!(per_hour(100, 0), None);
        assert_eq!(share(1, 3), "33%");
        assert_eq!(share(5, 0), "–");
        assert_eq!(change(41809, 38570).as_deref(), Some("+ 8,4%"));
        assert_eq!(change(97, 100).as_deref(), Some("- 3,0%"));
        assert_eq!(change(5, 0), None);
        assert_eq!(days_between("2027-01-01", "2027-01-15"), Some(14));
        assert_eq!(euros(884_850), "€ 8.849");
        assert_eq!(euros(-26_000), "€ -260");
        assert_eq!(num(1240), "1.240");
        assert_eq!(hours_short(5530), "92 u");
    }

    #[test]
    fn top_n_folds_the_rest() {
        let rows = vec![
            ("a".into(), 1),
            ("b".into(), 5),
            ("c".into(), 3),
            ("d".into(), 2),
        ];
        let t = top_n(rows.clone(), 2);
        assert_eq!(
            t,
            vec![("b".into(), 5), ("c".into(), 3), ("Overig (2)".into(), 3)]
        );
        assert_eq!(top_n(rows, 4).len(), 4);
    }

    #[test]
    fn columns_handle_negative_empty_and_escape() {
        let cols = vec![
            Column {
                label: "jan".into(),
                a: 1000,
                prev: Some(500),
                title: "<b>".into(),
                ..Default::default()
            },
            Column {
                label: "feb".into(),
                a: -300,
                ..Default::default()
            },
        ];
        let s = columns_svg(&cols, 1, |v| v.to_string());
        assert!(s.contains(">1000<") && s.contains(">-300<"));
        assert!(s.contains("&lt;b&gt;") && !s.contains("<b>"));
        assert!(s.contains("bar-prev"));
        assert!(!s.contains("NaN") && !s.contains("inf"));
        let empty = columns_svg(&[], 1, |v| v.to_string());
        assert!(empty.starts_with("<svg") && !empty.contains("NaN"));
        let zeros = columns_svg(&[Column::default()], 1, |v| v.to_string());
        assert!(!zeros.contains("NaN") && !zeros.contains("class=\"val\""));
    }

    #[test]
    fn stacked_columns_have_both_series() {
        let s = columns_svg(
            &[Column {
                label: "jan".into(),
                a: 60,
                b: 30,
                ..Default::default()
            }],
            1,
            |v| v.to_string(),
        );
        assert!(s.contains("bar-a") && s.contains("bar-b") && s.contains(">90<"));
    }

    #[test]
    fn axis_steps_are_round() {
        assert_eq!(nice_step(1), 1);
        assert_eq!(nice_step(5), 1);
        assert_eq!(nice_step(6), 2);
        assert_eq!(nice_step(24), 5);
        assert_eq!(nice_step(45), 10);
        assert_eq!(nice_step(4_500), 1000);
        // Hours (minutes, unit 60): 24:15 at most → 0, 5, 10 … 25 u.
        let s = columns_svg(
            &[Column {
                label: "okt".into(),
                a: 24 * 60 + 15,
                ..Default::default()
            }],
            60,
            hours_short,
        );
        for t in [">0<", ">5 u<", ">10 u<", ">25 u<"] {
            assert!(s.contains(t), "{t}: {s}");
        }
        assert!(!s.contains(">30 u<"));
        // Euros with a loss: the axis goes below zero.
        let s = columns_svg(
            &[
                Column {
                    a: 450_000,
                    ..Default::default()
                },
                Column {
                    a: -80_000,
                    ..Default::default()
                },
            ],
            100,
            euros,
        );
        assert!(s.contains(">€ 4.000<") && s.contains(">€ -2.000<"), "{s}");
    }

    #[test]
    fn rows_label_every_bar() {
        let s = rows_svg(
            &[
                HRow {
                    label: "Klant & Co".into(),
                    value: 200,
                    ..Default::default()
                },
                HRow {
                    label: "Min".into(),
                    value: -5,
                    ..Default::default()
                },
            ],
            |v| v.to_string(),
        );
        assert!(s.contains("Klant &amp; Co") && s.contains(">200<") && s.contains(">-5<"));
        assert!(!s.contains("NaN"));
    }
}

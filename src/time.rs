//! Timestamp normalization (#14): a detected timestamp value in ISO 8601 form, without adding
//! anything the original does not contain.
//!
//! - `2015-07-29 17:41:44,747 +0100` → `2015-07-29T17:41:44.747+01:00`, complete
//! - `2015-07-29 17:41:44,747` → `2015-07-29T17:41:44.747` (local time), partial
//! - `Jun 14 15:16:01` → `--06-14T15:16:01` (ISO 8601 for a date without year), partial
//! - `20:01:03` → `20:01:03`, partial
//!
//! Complete means date with year, time and zone. Ambiguous shapes are not normalized: short
//! numeric dates (`17/06/09` is YY/MM/DD or DD/MM/YY), fractions whose unit is unclear
//! (`22:15:29:6`), anything not fully understood. The original value always stays as it is.

use crate::tokens::{MONTHS, WEEKDAYS};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Normalized {
    pub value: String,
    /// Year, date, time and zone were all in the original.
    pub complete: bool,
}

#[derive(Default)]
struct Parts {
    year: Option<String>,
    /// Month and day.
    date: Option<(u32, u32)>,
    /// `HH:MM:SS` plus fraction digits.
    time: Option<(String, String)>,
    zone: Option<String>,
}

fn number(s: &str, len: std::ops::RangeInclusive<usize>, max: u32) -> Option<u32> {
    let ok = len.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    ok.then(|| s.parse().ok()).flatten().filter(|&v| v <= max)
}

/// `YYYY-MM-DD` (also `/`, `.`) at the start; returns year, month, day and the rest.
fn ymd(t: &str) -> Option<(String, u32, u32, &str)> {
    let d = t.get(..10)?;
    let sep = d.as_bytes()[4] as char;
    let p: Vec<&str> = d.split(sep).collect();
    if !"-/.".contains(sep) || p.len() != 3 {
        return None;
    }
    number(p[0], 4..=4, 9999)?;
    let (m, day) = (number(p[1], 2..=2, 12)?, number(p[2], 2..=2, 31)?);
    Some((p[0].into(), m, day, &t[10..]))
}

/// `HH:MM:SS` with `.f`/`,f` fraction, or the loose shapes after a date: `15.42.50.675872`,
/// `22:15:29:606`. Returns time, fraction and the rest (a zone).
fn time(t: &str) -> Option<(String, String, &str)> {
    let sep = if t.contains(':') { ':' } else { '.' };
    let end = t
        .find(['Z', '+'])
        .or_else(|| t.rfind('-'))
        .unwrap_or(t.len());
    let (body, rest) = t.split_at(end);
    let (body, frac) = match body.rsplit_once([',']) {
        Some((b, f)) => (b, Some(f)),
        None => (body, None),
    };
    let mut p: Vec<&str> = body.split(sep).collect();
    let frac = match (frac, p.len()) {
        (Some(f), 3) => f,
        (None, 4) => p.pop().unwrap(),
        (None, 3) if sep == ':' => match p[2].split_once('.') {
            Some((s, f)) => {
                p[2] = s;
                f
            }
            None => "",
        },
        _ => return None,
    };
    if p.len() != 3 || !(frac.is_empty() || [3, 6, 9].contains(&frac.len())) {
        return None;
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m, s) = (
        number(p[0], 1..=2, 23)?,
        number(p[1], 1..=2, 59)?,
        number(p[2], 1..=2, 60)?,
    );
    Some((format!("{h:02}:{m:02}:{s:02}"), frac.into(), rest))
}

/// `Z`, `UTC`, `GMT`, `+02:00`, `-0700` as `Z` or `±HH:MM`.
fn zone(t: &str) -> Option<String> {
    if matches!(t, "Z" | "UTC" | "GMT") {
        return Some("Z".into());
    }
    let sign = t.chars().next().filter(|c| "+-".contains(*c))?;
    let z = t[1..].replace(':', "");
    let (h, m) = (
        number(z.get(..2)?, 2..=2, 23)?,
        number(z.get(2..)?, 2..=2, 59)?,
    );
    (z.len() == 4).then(|| format!("{sign}{h:02}:{m:02}"))
}

fn parse(ts: &str) -> Option<Parts> {
    let mut words: Vec<&str> = ts.split_whitespace().collect();
    if words.first().is_some_and(|w| WEEKDAYS.contains(w)) {
        words.remove(0);
    }
    let mut parts = Parts::default();
    let mut rest: &[&str] = &words;
    let first = *rest.first()?;
    let time_text: Option<&str>;
    if let Some(m) = MONTHS.iter().position(|m| *m == first) {
        let day = number(rest.get(1)?, 1..=2, 31)?;
        parts.date = Some((m as u32 + 1, day));
        time_text = Some(rest.get(2)?);
        rest = &rest[3..];
        if let Some(y) = rest.first().filter(|y| number(y, 4..=4, 9999).is_some()) {
            parts.year = Some(y.to_string());
            rest = &rest[1..];
        }
    } else if let Some((y, m, d, after)) = ymd(first) {
        parts.year = Some(y);
        parts.date = Some((m, d));
        rest = &rest[1..];
        match after {
            "" => time_text = rest.first().copied().inspect(|_| rest = &rest[1..]),
            a => time_text = Some(a.strip_prefix(['T', ':', '-'])?),
        }
    } else if first.as_bytes().get(2) == Some(&b'/') && first.len() > 11 && first.is_ascii() {
        // Apache: `10/Oct/2000:13:55:36`.
        let (d, after) = first.split_at(11);
        let p: Vec<&str> = d.split('/').collect();
        let m = MONTHS.iter().position(|m| Some(m) == p.get(1))? as u32 + 1;
        let day = number(p.first()?, 2..=2, 31)?;
        number(p.get(2)?, 4..=4, 9999)?;
        parts.year = Some(p[2].into());
        parts.date = Some((m, day));
        time_text = Some(after.strip_prefix(':')?);
        rest = &rest[1..];
    } else {
        time_text = Some(first);
        rest = &rest[1..];
    }
    if let Some(t) = time_text {
        // Compact `20171223-22:15:29:606` (HealthApp).
        let t = match t.split_once('-') {
            Some((d, after)) if parts.date.is_none() && d.len() == 8 && d.is_ascii() => {
                let (y, m, day) = (
                    &d[..4],
                    number(&d[4..6], 2..=2, 12)?,
                    number(&d[6..], 2..=2, 31)?,
                );
                number(y, 4..=4, 9999)?;
                parts.year = Some(y.into());
                parts.date = Some((m, day));
                after
            }
            _ => t,
        };
        let (hms, frac, z) = time(t)?;
        parts.time = Some((hms, frac));
        if !z.is_empty() {
            parts.zone = Some(zone(z)?);
        }
    }
    if let Some(z) = rest.first() {
        if parts.zone.is_some() {
            return None;
        }
        parts.zone = Some(zone(z)?);
        rest = &rest[1..];
    }
    rest.is_empty().then_some(parts)
}

/// ISO 8601 form of a timestamp value, or `None` if it is not fully understood.
pub fn normalize(ts: &str) -> Option<Normalized> {
    let p = parse(ts)?;
    let mut value = match (&p.year, p.date) {
        (Some(y), Some((m, d))) => format!("{y}-{m:02}-{d:02}"),
        (None, Some((m, d))) => format!("--{m:02}-{d:02}"),
        _ => String::new(),
    };
    if let Some((hms, frac)) = &p.time {
        if !value.is_empty() {
            value.push('T');
        }
        value += hms;
        if !frac.is_empty() {
            value = format!("{value}.{frac}");
        }
    }
    if let Some(z) = &p.zone {
        value += z;
    }
    Some(Normalized {
        complete: p.year.is_some() && p.time.is_some() && p.zone.is_some(),
        value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(ts: &str) -> Option<(String, bool)> {
        normalize(ts).map(|n| (n.value, n.complete))
    }

    fn ok(v: &str, complete: bool) -> Option<(String, bool)> {
        Some((v.into(), complete))
    }

    #[test]
    fn shapes_from_the_wild() {
        assert_eq!(n("2026-11-24T20:01:01Z"), ok("2026-11-24T20:01:01Z", true));
        assert_eq!(
            n("2003-10-11T22:14:15.003Z"),
            ok("2003-10-11T22:14:15.003Z", true)
        );
        assert_eq!(
            n("2026-11-24T20:01:01+01:00"),
            ok("2026-11-24T20:01:01+01:00", true)
        );
        assert_eq!(
            n("2015-10-18 18:01:47,978 +0100"),
            ok("2015-10-18T18:01:47.978+01:00", true)
        );
        assert_eq!(
            n("2015-07-29 17:41:44,747"),
            ok("2015-07-29T17:41:44.747", false)
        );
        assert_eq!(n("2026/11/24 20:01:01"), ok("2026-11-24T20:01:01", false));
        assert_eq!(n("Jun 14 15:16:01"), ok("--06-14T15:16:01", false));
        assert_eq!(n("Feb  5 07:02:08"), ok("--02-05T07:02:08", false));
        assert_eq!(
            n("Sun Dec 04 04:47:44 2005"),
            ok("2005-12-04T04:47:44", false)
        );
        assert_eq!(
            n("Dec 4 04:47:44 2005 UTC"),
            ok("2005-12-04T04:47:44Z", true)
        );
        assert_eq!(
            n("10/Oct/2000:13:55:36 -0700"),
            ok("2000-10-10T13:55:36-07:00", true)
        );
        assert_eq!(
            n("2005-06-03-15.42.50.675872"),
            ok("2005-06-03T15:42:50.675872", false)
        );
        assert_eq!(
            n("20171223-22:15:29:606"),
            ok("2017-12-23T22:15:29.606", false)
        );
        assert_eq!(n("20:01:03"), ok("20:01:03", false));
        assert_eq!(n("20:01:03.123456"), ok("20:01:03.123456", false));
        assert_eq!(n("2026-11-24"), ok("2026-11-24", false));
    }

    #[test]
    fn ambiguous_shapes_stay_unnormalized() {
        for ts in [
            "17/06/09 20:10:40",     // YY/MM/DD or DD/MM/YY
            "10.30 16:49:06",        // month.day?
            "20171223-22:15:29:6",   // 6 ms or 600 ms?
            "2026-11-24 20:01:01 x", // trailing word
            "2026-13-24",
            "25:00:00",
            "hello",
            "",
            "20\u{fffd}171-22:15:29:606", // not ASCII where digits are expected
            "10/Oct/200\u{fffd}:13:55:36",
        ] {
            assert_eq!(n(ts), None, "{ts}");
        }
    }
}

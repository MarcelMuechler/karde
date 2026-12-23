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

use crate::tokens::{
    MONTHS, WEEKDAYS, day_month_year, month, named_zone, offset_parts, valid_calendar_day,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Normalized {
    pub value: String,
    /// Year, date, time and zone were all in the original.
    pub complete: bool,
    /// What was added from outside the value (#128): `"file_mtime"` (year), `"option"` (zone).
    pub supplemented: Vec<&'static str>,
}

/// Information beyond the value that may complete a partial timestamp (#128).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    /// Modification date of the source file in the declared offset, or UTC by default.
    pub modified: Option<(i64, u32, u32)>,
    /// Declared offset of the source's local times, `Z` or `±HH:MM`.
    pub zone: Option<String>,
}

impl Context {
    pub fn new(modified: Option<std::time::SystemTime>, zone: Option<&str>) -> Self {
        let modified = modified.map(|t| {
            let seconds = match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(duration) => i128::from(duration.as_secs()),
                Err(error) => {
                    let duration = error.duration();
                    -i128::from(duration.as_secs()) - i128::from(duration.subsec_nanos() != 0)
                }
            };
            let offset = zone
                .and_then(offset_parts)
                .and_then(|(sign, hours, minutes)| {
                    let hours = hours.parse::<i128>().ok()?;
                    let minutes = minutes.parse::<i128>().ok()?;
                    let magnitude = hours * 3600 + minutes * 60;
                    Some(if sign == "-" { -magnitude } else { magnitude })
                })
                .unwrap_or_default();
            civil((seconds + offset).div_euclid(86_400) as i64)
        });
        Self {
            modified,
            zone: zone.map(String::from),
        }
    }
}

/// Calendar date of a day count since 1970-01-01 (H. Hinnant's `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// A declared zone as `Z` or `±HH:MM`; `None` if it is neither.
pub fn parse_zone(z: &str) -> Option<String> {
    // A declared `CET` usually means local time with summer time, not a fixed offset (#371).
    if named_zone(z).is_some_and(|offset| offset != "Z") {
        return None;
    }
    zone(z)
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

/// `YYYY-MM-DD` (also `/`, `.`) or day-first `DD.MM.YYYY` (#333) at the start; returns year,
/// month, day and the rest.
fn ymd(t: &str) -> Option<(String, u32, u32, &str)> {
    if let Some(len) = crate::tokens::dotted_dmy(t) {
        let mut p = t[..len].split('.');
        let (day, m, y) = (p.next()?, p.next()?, p.next()?);
        return Some((y.into(), m.parse().ok()?, day.parse().ok()?, &t[len..]));
    }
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
/// `22:15:29:606`, `19.36.09:089` (#170). Returns time, fraction and the rest (a zone).
fn time(t: &str) -> Option<(String, String, &str)> {
    let end = t
        .find(['Z', 'z', '+'])
        .or_else(|| t.rfind('-'))
        .unwrap_or(t.len());
    let (body, rest) = t.split_at(end);
    let (body, frac) = match body.rsplit_once([',']) {
        Some((b, f)) => (b, Some(f)),
        None => (body, None),
    };
    let mut p: Vec<&str> = body.split(['.', ':']).collect();
    let frac = match (frac, p.len()) {
        (Some(f), 3) => Some(f),
        (None, 4) => {
            let digits = p.pop()?;
            let separator = body.as_bytes()[body.len() - digits.len() - 1];
            if separator == b':' && ![3, 6, 9].contains(&digits.len()) {
                return None;
            }
            Some(digits)
        }
        (None, 3) => None,
        _ => return None,
    };
    if frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let (h, m, s) = (
        number(p[0], 1..=2, 23)?,
        number(p[1], 1..=2, 59)?,
        number(p[2], 1..=2, 60)?,
    );
    Some((
        format!("{h:02}:{m:02}:{s:02}"),
        frac.unwrap_or_default().into(),
        rest,
    ))
}

/// `Z`, an unambiguous abbreviation (`UTC`, `CET`), `+02:00`, `-0700` as `Z` or `±HH:MM`.
fn zone(t: &str) -> Option<String> {
    if let Some(offset) = named_zone(t) {
        return Some(offset.into());
    }
    if matches!(t, "Z" | "z") {
        return Some("Z".into());
    }
    let (sign, hours, minutes) = offset_parts(t)?;
    Some(format!("{sign}{hours}:{minutes}"))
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
    if let Some(m) = month(first) {
        let day = number(rest.get(1)?, 1..=2, 31)?;
        parts.date = Some((m, day));
        time_text = Some(rest.get(2)?);
        rest = &rest[3..];
        if let Some(y) = rest.first().filter(|y| number(y, 4..=4, 9999).is_some()) {
            parts.year = Some(y.to_string());
            rest = &rest[1..];
        }
    } else if let Some(m) = rest.get(1).and_then(|t| month(t)) {
        // `24 Nov 2026 10:00:07` (#157).
        parts.date = Some((m, number(first, 1..=2, 31)?));
        let year = rest.get(2)?;
        number(year, 4..=4, 9999)?;
        parts.year = Some(year.to_string());
        time_text = Some(rest.get(3)?);
        rest = &rest[4..];
    } else if let Some((y, m, d)) = day_month_year(first) {
        parts.year = Some(y.to_string());
        parts.date = Some((m, d));
        time_text = Some(rest.get(1)?);
        rest = &rest[2..];
    } else if let Some((y, m, d, after)) = ymd(first) {
        parts.year = Some(y);
        parts.date = Some((m, d));
        rest = &rest[1..];
        match after {
            "" => time_text = rest.first().copied().inspect(|_| rest = &rest[1..]),
            a => time_text = Some(a.strip_prefix(['T', 't', ':', '-'])?),
        }
    } else if let Some(sep) = first.as_bytes().get(2).filter(|&&b| b == b'/' || b == b'-')
        && first.len() >= 11
        && first.is_ascii()
    {
        // Apache `10/Oct/2000:13:55:36`; Tomcat, PHP-FPM `02-Dec-2026 08:00:00` (#187).
        let (d, after) = first.split_at(11);
        let p: Vec<&str> = d.split(*sep as char).collect();
        let m = MONTHS.iter().position(|m| Some(m) == p.get(1))? as u32 + 1;
        let day = number(p.first()?, 2..=2, 31)?;
        number(p.get(2)?, 4..=4, 9999)?;
        parts.year = Some(p[2].into());
        parts.date = Some((m, day));
        rest = &rest[1..];
        time_text = match after {
            "" => rest.first().copied().inspect(|_| rest = &rest[1..]),
            a => Some(a.strip_prefix(':')?),
        };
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
    if let Some((month, day)) = parts.date {
        let year = parts.year.as_deref().and_then(|year| year.parse().ok());
        if !valid_calendar_day(year, month, day) {
            return None;
        }
    }
    rest.is_empty().then_some(parts)
}

/// ISO 8601 form of a timestamp value, or `None` if it is not fully understood.
pub fn normalize(ts: &str) -> Option<Normalized> {
    normalize_with(ts, &Context::default())
}

/// [`normalize`], completing a missing year from the file date and a missing zone from the
/// declared one (#128). Use the file's calendar date in the declared offset to choose its year,
/// or the previous year for a month and day after that date.
pub fn normalize_with(ts: &str, ctx: &Context) -> Option<Normalized> {
    let mut p = parse(ts)?;
    let mut supplemented = Vec::new();
    if let (None, Some((m, d)), Some((year, fm, fd))) = (&p.year, p.date, ctx.modified) {
        let candidate = year.checked_sub(i64::from((m, d) > (fm, fd)));
        if let Some(year) = candidate
            .filter(|year| (0..=9999).contains(year) && valid_calendar_day(Some(*year), m, d))
        {
            p.year = Some(format!("{year:04}"));
            supplemented.push("file_mtime");
        }
    }
    if let (None, Some(_), Some(z)) = (&p.zone, &p.time, ctx.zone.as_deref().and_then(zone)) {
        p.zone = Some(z);
        supplemented.push("option");
    }
    // Written in place: this runs for every event (#338).
    use std::fmt::Write;
    let mut value = String::with_capacity(40);
    match (&p.year, p.date) {
        (Some(y), Some((m, d))) => write!(value, "{y}-{m:02}-{d:02}").unwrap(),
        (None, Some((m, d))) => write!(value, "--{m:02}-{d:02}").unwrap(),
        _ => {}
    }
    if let Some((hms, frac)) = &p.time {
        if !value.is_empty() {
            value.push('T');
        }
        value += hms;
        if !frac.is_empty() {
            value.push('.');
            value += frac;
        }
    }
    if let Some(z) = &p.zone {
        value += z;
    }
    Some(Normalized {
        complete: supplemented.is_empty()
            && p.year.is_some()
            && p.time.is_some()
            && p.zone.is_some(),
        value,
        supplemented,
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
        // Day-first dotted dates (#333).
        assert_eq!(n("01.12.2026 09:47:07"), ok("2026-12-01T09:47:07", false));
        assert_eq!(
            n("01.12.2026 09:47:07,123 +0100"),
            ok("2026-12-01T09:47:07.123+01:00", true)
        );
        assert_eq!(n("31.02.2026 09:47:07"), None);
        assert_eq!(n("4.12.2026 10:00:00"), ok("2026-12-04T10:00:00", false));
        assert_eq!(
            n("24 Nov 2026 00:00:07.635"),
            ok("2026-11-24T00:00:07.635", false)
        );
        // Month-day or day-month: ambiguous.
        assert_eq!(n("11-24 00:00:07.177"), None);
        assert_eq!(n("Jun 14 15:16:01"), ok("--06-14T15:16:01", false));
        assert_eq!(n("Dez 01 22:06:17"), ok("--12-01T22:06:17", false));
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
        assert_eq!(
            n("2026.11.24-19.36.09:089"),
            ok("2026-11-24T19:36:09.089", false)
        );
        // Unpadded milliseconds are ambiguous.
        assert_eq!(n("2026.11.24-19.36.09:89"), None);
        assert_eq!(
            n("02-Dec-2026 08:00:00.012"),
            ok("2026-12-02T08:00:00.012", false)
        );
        assert_eq!(n("20:01:03"), ok("20:01:03", false));
        assert_eq!(n("20:01:03.123456"), ok("20:01:03.123456", false));
        assert_eq!(n("2026-11-24"), ok("2026-11-24", false));
    }

    #[test]
    fn decimal_fractions_and_offsets_follow_their_syntax() {
        for (original, normalized) in [
            ("2026-03-04t11:27:09.2z", "2026-03-04T11:27:09.2Z"),
            (
                "2026-03-04T11:27:09.1234+0230",
                "2026-03-04T11:27:09.1234+02:30",
            ),
            (
                "2026-03-04 11:27:09,12 +02:30",
                "2026-03-04T11:27:09.12+02:30",
            ),
        ] {
            assert_eq!(n(original), ok(normalized, true));
            assert_eq!(
                crate::tokens::classify(original),
                crate::model::DataType::Timestamp
            );
        }
        for invalid in ["+02::00", "+0:200", "+0160"] {
            assert_eq!(parse_zone(invalid), None);
            let ts = format!("2026-03-04T11:27:09{invalid}");
            assert_eq!(n(&ts), None);
            assert_ne!(
                crate::tokens::classify(&ts),
                crate::model::DataType::Timestamp
            );
        }
        assert_eq!(n("2026-03-04T11:27:09.Z"), None);
        assert_eq!(n("2026-03-04T11:27:09,Z"), None);
        assert_eq!(n("2026-03-04 11:27:09:2"), None);
    }

    #[test]
    fn calendar_days_are_checked_before_classification_or_normalization() {
        for invalid in [
            "2026-02-29T11:27:09Z",
            "1900-02-29",
            "2026-04-31",
            "2026-00-01",
            "2026-01-00",
            "31-Apr-2026 11:27:09",
            "29 Feb 2026 11:27:09",
            "Apr 31 11:27:09",
            "20260229-11:27:09:123",
        ] {
            assert_eq!(n(invalid), None, "{invalid}");
            assert_ne!(
                crate::tokens::classify(invalid),
                crate::model::DataType::Timestamp
            );
        }
        assert_eq!(n("2000-02-29"), ok("2000-02-29", false));
        assert_eq!(n("Feb 29 11:27:09"), ok("--02-29T11:27:09", false));

        let mut ctx = Context {
            modified: Some((2025, 5, 1)),
            zone: None,
        };
        assert_eq!(
            normalize_with("Feb 29 11:27:09", &ctx).unwrap().value,
            "--02-29T11:27:09"
        );
        ctx.modified = Some((2025, 1, 1));
        assert_eq!(
            normalize_with("Feb 29 11:27:09", &ctx).unwrap().value,
            "2024-02-29T11:27:09"
        );
    }

    #[test]
    fn supplemented_year_and_zone() {
        let ctx = Context {
            modified: Some((2026, 1, 15)),
            zone: Some("+01:00".into()),
        };
        let s = |ts| normalize_with(ts, &ctx).map(|n| (n.value, n.complete, n.supplemented));
        assert_eq!(
            s("Jan  5 07:02:08"),
            Some((
                "2026-01-05T07:02:08+01:00".into(),
                false,
                vec!["file_mtime", "option"]
            ))
        );
        // After the file date: the year before.
        assert_eq!(s("Dec 31 23:59:59").unwrap().0, "2025-12-31T23:59:59+01:00");
        // Present parts are never replaced.
        assert_eq!(
            s("2015-10-18 18:01:47,978 +0100"),
            Some(("2015-10-18T18:01:47.978+01:00".into(), true, vec![]))
        );
        assert_eq!(s("2015-10-18 18:01:47").unwrap().2, vec!["option"]);
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_000), (2024, 10, 4));
        assert_eq!(parse_zone("+0530"), Some("+05:30".into()));
        assert_eq!(parse_zone("Europe/Berlin"), None);
        assert_eq!(parse_zone("CET"), None);
        assert_eq!(parse_zone("UTC"), Some("Z".into()));
    }

    #[test]
    fn file_dates_follow_the_declared_offset_across_new_year() {
        use std::time::{Duration, UNIX_EPOCH};

        let half_hour = Duration::from_secs(30 * 60);
        let east = Context::new(Some(UNIX_EPOCH - half_hour), Some("+01:00"));
        let west = Context::new(Some(UNIX_EPOCH + half_hour), Some("-01:00"));
        assert_eq!(east.modified, Some((1970, 1, 1)));
        assert_eq!(west.modified, Some((1969, 12, 31)));
        assert_eq!(
            normalize_with("Jan 1 00:01:00", &east).unwrap().value,
            "1970-01-01T00:01:00+01:00"
        );
        assert_eq!(
            normalize_with("Dec 31 23:01:00", &west).unwrap().value,
            "1969-12-31T23:01:00-01:00"
        );
        let utc = Context::new(Some(UNIX_EPOCH - Duration::from_millis(500)), None);
        assert_eq!(utc.modified, Some((1969, 12, 31)));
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

    #[test]
    fn day_month_year_without_separators() {
        assert_eq!(
            n("06Aug2026 18:53:48.645"),
            Some(("2026-08-06T18:53:48.645".into(), false))
        );
        assert_eq!(n("31Feb2026 18:53:48"), None);
    }
}

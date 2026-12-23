//! Token type detection: what kind of value is a single token?
//!
//! Works on single tokens. Of the values spanning several tokens only compound timestamps
//! (`Jun 14 15:16:01`, #41) are recognized; others (`1.2.3.4:80`) stay [`DataType::String`].
//! Rather interpret less: ambiguous tokens (`cafe`, epoch numbers, `-`) are not given a
//! special type.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::model::DataType;

type Check = fn(&str) -> bool;

/// Type of a single token, or of a whitespace-separated value that is exactly one compound
/// timestamp. Never returns `Bool`, `Mixed`, `Object` or `Array`.
pub fn classify(token: &str) -> DataType {
    if token.contains([' ', '\t']) {
        let words: Vec<&str> = token.split_whitespace().collect();
        // Levels are often padded: `[INFO ]` (#156).
        if is_level(token.trim()) {
            return DataType::Level;
        }
        return match compound_timestamp(&words) {
            n if n > 0 && n == words.len() => DataType::Timestamp,
            _ => DataType::String,
        };
    }
    // Plain words, most of a message, can only be a level (#337).
    if token.bytes().all(|b| b.is_ascii_alphabetic()) {
        return match is_level(token) {
            true => DataType::Level,
            false => DataType::String,
        };
    }
    // A constant: built and dropped per call it cost more than most checks (#338).
    const CHECKS: [(Check, DataType); 14] = [
        (is_int, DataType::Int),
        (is_float, DataType::Float),
        (is_timestamp, DataType::Timestamp),
        (is_level, DataType::Level),
        (is_uuid, DataType::Uuid),
        (is_mac, DataType::Mac),
        (|t| t.parse::<Ipv4Addr>().is_ok(), DataType::Ipv4),
        (is_ipv6, DataType::Ipv6),
        (is_duration, DataType::Duration),
        (is_size, DataType::Size),
        (is_hex, DataType::Hex),
        (is_url, DataType::Url),
        (is_email, DataType::Email),
        (is_path, DataType::Path),
    ];
    CHECKS
        .iter()
        .find(|(check, _)| check(token))
        .map_or(DataType::String, |(_, ty)| ty.clone())
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_int(t: &str) -> bool {
    digits(t.strip_prefix('-').unwrap_or(t))
}

/// `1.5`, `-0.25`, `1e9`, `2.5E-3`. Not `.5`, `1.`, `NaN`, versions like `1.2.3`.
fn is_float(t: &str) -> bool {
    let t = t.strip_prefix('-').unwrap_or(t);
    let (mantissa, exp) = match t.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e.strip_prefix(['-', '+']).unwrap_or(e))),
        None => (t, None),
    };
    let mantissa_ok = match mantissa.split_once('.') {
        Some((i, f)) => digits(i) && digits(f),
        None => digits(mantissa) && exp.is_some(),
    };
    mantissa_ok && exp.is_none_or(digits)
}

/// Severity names and their normalized level (#15), on the syslog scale plus `trace`.
/// Three-letter codes are Serilog's (`[INF]`, `[WRN]`).
const LEVELS: [(&str, &str); 22] = [
    ("TRACE", "trace"),
    ("VRB", "trace"),
    // Steam, .NET (#188).
    ("VERBOSE", "trace"),
    ("DEBUG", "debug"),
    ("DBG", "debug"),
    ("INFO", "info"),
    ("INF", "info"),
    // PostgreSQL (#160).
    ("LOG", "info"),
    ("NOTICE", "notice"),
    ("WARN", "warning"),
    ("WARNING", "warning"),
    ("WRN", "warning"),
    ("ERROR", "error"),
    ("ERR", "error"),
    ("SEVERE", "error"),
    ("CRIT", "critical"),
    ("CRITICAL", "critical"),
    ("FATAL", "critical"),
    ("FTL", "critical"),
    ("PANIC", "critical"),
    ("ALERT", "alert"),
    ("EMERG", "emergency"),
];

/// Names that are words or values in lower case (`inf`, `alert`) count in upper case only.
const UPPER_ONLY: [&str; 9] = [
    "VRB", "DBG", "INF", "WRN", "FTL", "ALERT", "LOG", "PANIC", "VERBOSE",
];

/// Normalized level of a severity token: upper or lower case only, since `Error` at a sentence
/// start is more likely a word.
pub fn level(t: &str) -> Option<&'static str> {
    // Longest name is 8 bytes; also skips the table for most words.
    if !(3..=8).contains(&t.len()) {
        return None;
    }
    // Compared without allocating: this runs for every header token (#337).
    let lower = |name: &str| {
        t.bytes()
            .zip(name.bytes())
            .all(|(a, b)| a == b.to_ascii_lowercase())
    };
    LEVELS
        .iter()
        .find(|(name, _)| {
            t == *name || (t.len() == name.len() && !UPPER_ONLY.contains(name) && lower(name))
        })
        .map(|(_, level)| *level)
}

/// [`level`] in any case, for a whole column of such words (`Info`, `Warning`, #178, #334):
/// alone, a capitalized word is more likely a sentence start.
pub fn column_level(t: &str) -> Option<&'static str> {
    level(t).or_else(|| level(&t.to_ascii_uppercase()))
}

/// [`column_level`] plus the one-letter levels of Reddoxx, Android logcat and Chromium-style
/// logs (`D`, `I`, `W`, `E`, `T`, `V`, #443). Only for values of a whole column: a lone letter
/// is no evidence. `F` is left out, it is the line tag of container logs (`stdout F`, #408).
pub fn column_level_short(t: &str) -> Option<&'static str> {
    column_level(t).or(match t {
        "D" => Some("debug"),
        "I" => Some("info"),
        "W" => Some("warning"),
        "E" => Some("error"),
        "T" | "V" => Some("trace"),
        _ => None,
    })
}

fn is_level(t: &str) -> bool {
    level(t).is_some()
}

fn hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Groups of hex digits with the given lengths, separated by `sep`.
fn hex_groups(t: &str, sep: char, lens: &[usize]) -> bool {
    // Length first: no split for most words (#337).
    t.len() == lens.iter().sum::<usize>() + lens.len() - 1
        && t.split(sep).count() == lens.len()
        && t.split(sep).zip(lens).all(|(p, &n)| p.len() == n && hex(p))
}

fn is_uuid(t: &str) -> bool {
    hex_groups(t, '-', &[8, 4, 4, 4, 12])
}

fn is_mac(t: &str) -> bool {
    hex_groups(t, ':', &[2; 6]) || hex_groups(t, '-', &[2; 6])
}

/// Requires a hex digit, so `::` alone is not an address.
fn is_ipv6(t: &str) -> bool {
    t.bytes().any(|b| b.is_ascii_hexdigit()) && t.parse::<Ipv6Addr>().is_ok()
}

/// `0x1f`, or at least 8 hex digits mixing digits and letters in one case (`7f3a9c01`).
/// Plain words (`deadbeef`, `cafe`) and plain numbers stay what they are.
fn is_hex(t: &str) -> bool {
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return hex(h);
    }
    let one_case =
        !t.bytes().any(|b| b.is_ascii_uppercase()) || !t.bytes().any(|b| b.is_ascii_lowercase());
    t.len() >= 8
        && hex(t)
        && one_case
        && t.bytes().any(|b| b.is_ascii_digit())
        && t.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Splits a leading unsigned number (`15`, `15.2`) from the rest.
fn split_number(t: &str) -> Option<(&str, &str)> {
    let end = t.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (num, rest) = t.split_at(end);
    let ok = match num.split_once('.') {
        Some((i, f)) => digits(i) && digits(f),
        None => digits(num),
    };
    ok.then_some((num, rest))
}

/// `350ms`, `1.5s`, `1h30m`.
fn is_duration(t: &str) -> bool {
    // Longer units first so `ms` is not read as `m` + `s`.
    // No `d`: `802.11d` is more common in logs than day durations.
    const UNITS: [&str; 7] = ["ns", "us", "µs", "ms", "s", "m", "h"];
    let mut rest = t;
    while !rest.is_empty() {
        let Some((_, after)) = split_number(rest) else {
            return false;
        };
        let Some(unit) = UNITS.iter().find(|u| after.starts_with(**u)) else {
            return false;
        };
        rest = &after[unit.len()..];
    }
    !t.is_empty()
}

/// `15.2GB`, `512B`, `4KiB`. A lone lower-case `b` is too ambiguous.
fn is_size(t: &str) -> bool {
    const UNITS: [&str; 10] = [
        "kb", "mb", "gb", "tb", "pb", "kib", "mib", "gib", "tib", "pib",
    ];
    split_number(t)
        .is_some_and(|(_, unit)| unit == "B" || UNITS.iter().any(|u| unit.eq_ignore_ascii_case(u)))
}

/// `scheme://rest` with a plausible scheme.
fn is_url(t: &str) -> bool {
    t.split_once("://").is_some_and(|(scheme, rest)| {
        !rest.is_empty()
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    })
}

/// `local@domain.tld`. `user@host` without a dot is not an e-mail address.
fn is_email(t: &str) -> bool {
    let Some((local, domain)) = t.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Unix (`/var/log`, `./x`, `../x`, `~/x`), Windows (`C:\x`, `C:/x`) and UNC (`\\host\share`).
/// A lone `/` is not a path.
pub(crate) fn is_path(t: &str) -> bool {
    let b = t.as_bytes();
    let drive =
        b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    (t.starts_with('/') && t.len() > 1)
        || ["./", "../", "~/"].iter().any(|p| t.starts_with(p))
        || drive
        || (t.starts_with(r"\\") && t.len() > 2)
}

/// Fixed-width digit field with a value range, e.g. the month in `2026-11-24`.
fn bounded_num(s: &str, len: usize, max: u32) -> Option<u32> {
    (s.len() == len && digits(s))
        .then(|| s.parse::<u32>().ok())
        .flatten()
        .filter(|&v| v <= max)
}

fn num(s: &str, len: usize, max: u32) -> bool {
    bounded_num(s, len, max).is_some()
}

pub(crate) fn valid_calendar_day(year: Option<i64>, month: u32, day: u32) -> bool {
    let days = match month {
        2 if year.is_none_or(|y| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return false,
    };
    (1..=days).contains(&day)
}

fn fixed_date(year: &str, month: u32, day: &str, day_width: usize) -> bool {
    let Some(year) = bounded_num(year, 4, 9999) else {
        return false;
    };
    bounded_num(day, day_width, 31)
        .is_some_and(|day| valid_calendar_day(Some(i64::from(year)), month, day))
}

/// `2026-11-24`, `2026/11/24`, `2005.06.03`, `10/Oct/2000` (Apache), day-first `4.12.2026`.
/// Returns the rest after the date.
pub(crate) const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
/// glibc `de_DE` abbreviations, as `journalctl` prints them with a German locale (#171); none
/// names a different month in English.
const MONATE: [&str; 12] = [
    "Jan", "Feb", "Mär", "Apr", "Mai", "Jun", "Jul", "Aug", "Sep", "Okt", "Nov", "Dez",
];

/// Month number of an English or German abbreviation, for syslog-style dates.
pub(crate) fn month(t: &str) -> Option<u32> {
    [MONTHS, MONATE]
        .iter()
        .find_map(|names| names.iter().position(|m| *m == t))
        .map(|i| i as u32 + 1)
}

/// `06Aug2026`, the date of Forge and NeoForge debug logs: day, month name and year.
pub(crate) fn day_month_year(t: &str) -> Option<(u32, u32, u32)> {
    let (day, rest) = t.split_at_checked(2)?;
    let (name, year) = rest.split_at_checked(rest.len().checked_sub(4)?)?;
    let month = month(name)?;
    let day = bounded_num(day, 2, 31)?;
    let year = bounded_num(year, 4, 2099).filter(|&year| year >= 1970)?;
    valid_calendar_day(Some(i64::from(year)), month, day).then_some((year, month, day))
}

pub(crate) const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn date(t: &str) -> Option<&str> {
    // Without allocating: runs for every word starting with a digit (#337).
    let parts = |len: usize, sep: char| -> Option<[&str; 3]> {
        let mut p = t.get(..len)?.split(sep);
        let parts = [p.next()?, p.next()?, p.next()?];
        p.next().is_none().then_some(parts)
    };
    let at = |i: usize, sep: char| t.as_bytes().get(i) == Some(&(sep as u8));
    let ymd = |sep| {
        // The separator's position first: no split for most tokens (#338).
        at(4, sep)
            && parts(10, sep).is_some_and(|p| {
                bounded_num(p[1], 2, 12).is_some_and(|month| fixed_date(p[0], month, p[2], 2))
            })
    };
    if ymd('-') || ymd('/') || ymd('.') {
        return Some(&t[10..]);
    }
    if let Some(len) = dotted_dmy(t) {
        return Some(&t[len..]);
    }
    // Apache `10/Oct/2000`, Tomcat and PHP-FPM `02-Dec-2026` (#187).
    let named = |sep| {
        at(2, sep)
            && parts(11, sep).is_some_and(|p| {
                MONTHS
                    .iter()
                    .position(|m| *m == p[1])
                    .is_some_and(|month| fixed_date(p[2], month as u32 + 1, p[0], 2))
            })
    };
    (named('/') || named('-')).then(|| &t[11..])
}

/// Length of a day-first dotted date at the start of `t`: `01.12.2026`, also unpadded
/// `4.12.2026` (#333, #340). Dotted dates are day first by convention.
pub(crate) fn dotted_dmy(t: &str) -> Option<usize> {
    if !matches!(t.as_bytes(), [_, b'.', ..] | [_, _, b'.', ..]) {
        return None;
    }
    let len = t
        .bytes()
        .position(|b| !(b.is_ascii_digit() || b == b'.'))
        .unwrap_or(t.len());
    let mut p = t[..len].split('.');
    let (day, month, year) = (p.next()?, p.next()?, p.next()?);
    let short = |s: &str| (1..=2).contains(&s.len());
    let ok = p.next().is_none()
        && short(day)
        && short(month)
        && bounded_num(month, month.len(), 12).is_some_and(|m| fixed_date(year, m, day, day.len()));
    ok.then_some(len)
}

/// `20:01:01`, optionally with fraction (`.123`, `,123`). Returns the rest after the time.
fn time(t: &str) -> Option<&str> {
    let p = t.get(..8)?.as_bytes();
    if !(p[2] == b':' && p[5] == b':')
        || !(num(&t[..2], 2, 23) && num(&t[3..5], 2, 59) && num(&t[6..8], 2, 60))
    {
        return None;
    }
    let rest = &t[8..];
    match rest.strip_prefix(['.', ',']) {
        Some(frac) => {
            let n = frac.bytes().take_while(u8::is_ascii_digit).count();
            (n > 0).then_some(&frac[n..])
        }
        None => Some(rest),
    }
}

/// Numeric offset in the extended or compact form. Keep padded components for normalization.
pub(crate) fn offset_parts(t: &str) -> Option<(&str, &str, &str)> {
    let sign = t.get(..1)?;
    if !matches!(sign, "+" | "-") {
        return None;
    }
    let (hours, minutes) = t[1..].split_at_checked(2)?;
    let minutes = minutes.strip_prefix(':').unwrap_or(minutes);
    (num(hours, 2, 23) && num(minutes, 2, 59)).then_some((sign, hours, minutes))
}

/// Offset of a zone abbreviation that names exactly one; `CST`, `IST` or `EST` do not.
pub(crate) fn named_zone(t: &str) -> Option<&'static str> {
    Some(match t {
        "UTC" | "GMT" => "Z",
        "CET" => "+01:00",
        "CEST" | "EET" => "+02:00",
        "EEST" => "+03:00",
        _ => return None,
    })
}

/// `Z`, `+02:00`, `-0700` or no offset.
fn zone(t: &str) -> bool {
    matches!(t, "" | "Z" | "z") || offset_parts(t).is_some()
}

/// ISO 8601 / RFC 3339 and Apache CLF in a single token, or a date or time alone.
/// Epoch numbers are not timestamps here (they stay `Int`).
fn is_timestamp(t: &str) -> bool {
    // All shapes start with a digit (#337).
    if !t.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    match date(t) {
        Some("") => true,
        Some(rest) => {
            rest.strip_prefix(['T', 't', ':'])
                .and_then(time)
                .is_some_and(zone)
                || rest.strip_prefix('-').is_some_and(loose_time)
        }
        None => time(t).is_some_and(zone) || compact_date_time(t),
    }
}

/// A time right after a date, in looser shapes seen in the wild: `15.42.50.675872` (BGL),
/// `22:15:29:606` and unpadded `23:21:0:125` (HealthApp), `19.36.09:089` (Unreal, #170). Only
/// accepted after a date, because alone such tokens look like versions.
fn loose_time(t: &str) -> bool {
    let mut p = t.split(['.', ':']);
    let mut part = |max: u32| {
        p.next()
            .is_some_and(|s| (1..=2).contains(&s.len()) && num(s, s.len(), max))
    };
    if !(part(23) && part(59) && part(60)) {
        return false;
    }
    match (p.next(), p.next()) {
        (None, _) => true,
        (Some(f), None) => !f.is_empty() && digits(f),
        _ => false,
    }
}

/// `20171223-22:15:29:606`: compact `YYYYMMDD`, `-`, loose time.
fn compact_date_time(t: &str) -> bool {
    let Some((d, time)) = t.split_once('-') else {
        return false;
    };
    d.len() == 8
        && d.is_ascii()
        && bounded_num(&d[4..6], 2, 12).is_some_and(|month| fixed_date(&d[..4], month, &d[6..], 2))
        && loose_time(time)
}

/// Maximum lookahead needed for a compound timestamp.
pub(crate) const MAX_COMPOUND_TOKENS: usize = 7;

/// Every compound timestamp starts with a digit, month or weekday.
pub(crate) fn compound_start(first: &str) -> bool {
    first.starts_with(|c: char| c.is_ascii_digit())
        || month(first).is_some()
        || WEEKDAYS.contains(&first)
}

/// Tokens of JavaScript's `en-US` `toLocaleString()` (#387): `4/30/2026, 7:21:49 PM GMT+2`.
/// Only with `AM`/`PM`; the value is not normalized, as month and day order is a convention.
fn us_locale(tokens: &[&str]) -> usize {
    let [date, time, "AM" | "PM", rest @ ..] = tokens else {
        return 0;
    };
    let number = |t: &str, max: u32| {
        (1..=2).contains(&t.len()) && bounded_num(t, t.len(), max).is_some_and(|n| n > 0)
    };
    let mut date = date.trim_end_matches(',').split('/');
    let date_fits = date.next().is_some_and(|m| number(m, 12))
        && date.next().is_some_and(|d| number(d, 31))
        && date.next().is_some_and(|y| y.len() == 4 && digits(y))
        && date.next().is_none();
    let mut time = time.split(':');
    let two = |t: &str| t.len() == 2 && digits(t);
    let time_fits = time.next().is_some_and(|h| number(h, 12))
        && time.next().is_some_and(two)
        && time.next().is_some_and(two)
        && time.next().is_none();
    if !(date_fits && time_fits) {
        return 0;
    }
    let zone = rest.first().is_some_and(|z| {
        matches!(*z, "UTC" | "GMT")
            || z.strip_prefix("GMT+")
                .or_else(|| z.strip_prefix("GMT-"))
                .is_some_and(|offset| offset.starts_with(|c: char| c.is_ascii_digit()))
    });
    3 + usize::from(zone)
}

/// Number of leading tokens that together form one timestamp, or 0 (#41).
///
/// `[weekday] (month day | date) time [year] [zone]`, e.g. `Jun 14 15:16:01`,
/// `Sun Dec 04 04:47:44 2005`, `2015-10-18 18:01:47,978 +0100`, `17/06/09 20:10:40`,
/// `10.30 16:49:06`. Needs a time and a date part before it; short numeric dates
/// (`17/06/09`, `10.30`) are only accepted here, next to a time, because alone they are
/// ambiguous. Single-token timestamps are left to [`classify`].
pub fn compound_timestamp(tokens: &[&str]) -> usize {
    // Every shape starts with a digit, a month or a weekday: skips most words cheaply (#337).
    let Some(first) = tokens.first() else {
        return 0;
    };
    if !compound_start(first) {
        return 0;
    }
    match us_locale(tokens) {
        0 => {}
        n => return n,
    }
    let mut i = usize::from(tokens.first().is_some_and(|t| WEEKDAYS.contains(t)));
    let at = |i: usize| tokens.get(i).copied().unwrap_or("");
    let short_date = |t: &str| {
        let n = t.split(['/', '.', '-']).count();
        (2..=3).contains(&n) && t.split(['/', '.', '-']).all(|x| x.len() == 2 && digits(x))
    };
    // Date and time in one token, then a zone: `10/Oct/2000:13:55:36 -0700` (CLF).
    let joined = date(at(i))
        .and_then(|r| r.strip_prefix(['T', 't', ':']))
        .and_then(time)
        .is_some_and(|z| z.is_empty());
    if joined && !at(i + 1).is_empty() && zone(at(i + 1)) {
        return i + 2;
    }
    // A trailing year only completes a date without one (#127).
    let mut yearless_date = None;
    if let Some(month) = month(at(i)) {
        let day = at(i + 1);
        let Some(day) = bounded_num(day, day.len(), 31).filter(|value| {
            (1..=2).contains(&at(i + 1).len()) && valid_calendar_day(None, month, *value)
        }) else {
            return 0;
        };
        i += 2;
        yearless_date = Some((month, day));
    } else if let Some(month) = month(at(i + 1)) {
        let day = at(i);
        if !(1..=2).contains(&day.len()) || !fixed_date(at(i + 2), month, day, day.len()) {
            return 0;
        }
        // `24 Nov 2026 10:00:07` (#157).
        i += 3;
    } else if date(at(i)) == Some("") || short_date(at(i)) || day_month_year(at(i)).is_some() {
        // A short numeric date takes no trailing year: logcat `12-02 08:00:03.327  2097` (#174).
        i += 1;
    } else {
        return 0;
    }
    if !time(at(i)).is_some_and(zone) {
        return 0;
    }
    i += 1;
    // A plausible year only: logcat's `12-02 08:00:00.576  3488` is followed by a pid (#174).
    if let Some((month, day)) = yearless_date
        && let Some(year) = bounded_num(at(i), 4, 2099).filter(|&year| year >= 1970)
        && valid_calendar_day(Some(i64::from(year)), month, day)
    {
        i += 1;
    }
    if !at(i).is_empty() && (zone(at(i)) || named_zone(at(i)).is_some()) {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_all(ty: DataType, tokens: &[&str]) {
        for t in tokens {
            assert_eq!(classify(t), ty, "{t}");
        }
    }

    #[test]
    fn zone_abbreviations() {
        // journalctl `-o short-full`.
        assert_eq!(
            compound_timestamp(&["Mon", "2026-12-07", "12:09:47", "CET"]),
            4
        );
        assert_eq!(compound_timestamp(&["2026-12-07", "12:09:47", "CST"]), 2);
    }

    #[test]
    fn us_locale_timestamps() {
        let words = ["4/30/2026,", "7:21:49", "PM", "GMT+2", "Updater"];
        assert_eq!(compound_timestamp(&words), 4);
        assert_eq!(compound_timestamp(&words[..3]), 3);
        assert_eq!(classify("4/30/2026, 7:21:49 PM GMT+2"), DataType::Timestamp);
        for no in [
            ["30/4/2026,", "7:21:49", "PM"],
            ["4/30/2026,", "19:21:49", "PM"],
            ["4/30/2026,", "7:21:49", "items"],
        ] {
            assert_eq!(compound_timestamp(&no), 0, "{no:?}");
        }
    }

    #[test]
    fn numbers() {
        assert_all(
            DataType::Int,
            &["0", "42", "-7", "007", "1732478461", "20171223"],
        );
        assert_all(DataType::Float, &["1.5", "-0.25", "1e9", "2.5E-3"]);
    }

    #[test]
    fn timestamps() {
        assert_all(
            DataType::Timestamp,
            &[
                "2026-11-24T20:01:01Z",
                "2026-11-24T20:01:01.123456+02:00",
                "2026-11-24T20:01:01,5-0700",
                "2026-11-24",
                "2026/11/24",
                "2005.06.03",
                "01.12.2026",
                "29.02.2024",
                "4.12.2026",
                "4.1.2026",
                "20:01:01",
                "20:01:01.999",
                "10/Oct/2000:13:55:36",
                "2005-06-03-15.42.50.675872",
                "20171223-22:15:29:606",
                "20171223-23:21:0:125",
                "2026.11.24-19.36.09:089",
                "02-Dec-2026",
            ],
        );
    }

    #[test]
    fn levels() {
        assert_all(
            DataType::Level,
            &["INFO", "info", "WARNING", "err", "FATAL"],
        );
    }

    #[test]
    fn network_and_ids() {
        assert_all(DataType::Ipv4, &["10.0.0.1", "255.255.255.255"]);
        assert_all(
            DataType::Ipv6,
            &["::1", "fe80::1ff:fe23:4567:890a", "2001:db8::"],
        );
        assert_all(DataType::Mac, &["00:1a:2B:3c:4d:5e", "00-1A-2B-3C-4D-5E"]);
        assert_all(DataType::Uuid, &["123e4567-e89b-12d3-a456-426614174000"]);
        assert_all(DataType::Hex, &["0x1f", "0XFF", "7f3a9c01", "A1B2C3D4E5"]);
    }

    #[test]
    fn quantities() {
        assert_all(DataType::Duration, &["350ms", "1.5s", "1h30m", "10µs"]);
        assert_all(DataType::Size, &["15.2GB", "512B", "4KiB", "100kb"]);
    }

    #[test]
    fn locations() {
        assert_all(
            DataType::Url,
            &["https://example.com/a?b=c", "file:///tmp/x", "s3+http://h"],
        );
        assert_all(
            DataType::Email,
            &["alice@example.com", "a.b+c@mail.ex-ample.org"],
        );
        assert_all(
            DataType::Path,
            &[
                "/var/log/syslog",
                "./run.sh",
                "../x",
                "~/.ssh",
                r"C:\Windows",
                "D:/data",
                r"\\srv\share",
            ],
        );
    }

    /// Rather interpret less: these must not get a special type.
    #[test]
    fn ambiguous_stays_string() {
        assert_all(
            DataType::String,
            &[
                "",
                "-",
                "/",
                "::",
                "cafe",
                "deadbeef",
                "Error",
                "1.2.3",
                ".5",
                "1.",
                "NaN",
                "inf",
                "5b",
                "20171323-22:15:29",
                "2005-06-03-1.2",
                "2d",
                "802.11d",
                "5x",
                "ms",
                "user@host",
                "1.2.3.4:80",
                "01.2.3.4",
                "256.1.1.1",
                "2026-13-01",
                "32.12.2026",
                "01.13.2026",
                "29.02.2025",
                "01/12/2026",
                "25:00:00",
                "20:01",
                "2026-11-24T",
                "2026-11-24 ",
                "http://",
                "://x",
                "12:34:56:78:9a",
                "a@b@c.d",
                "C:",
                "true",
            ],
        );
    }

    #[test]
    fn multi_word_values() {
        assert_eq!(classify("Sun Dec 04 04:47:44 2005"), DataType::Timestamp);
        assert_eq!(classify("Jul  1 09:00:55"), DataType::Timestamp);
        assert_eq!(classify("Jul 1 09:00:55 host"), DataType::String);
        assert_eq!(classify("IPC Server handler"), DataType::String);
        assert_eq!(classify(" \t "), DataType::String);
    }

    #[test]
    fn compound_timestamps() {
        let n = |s: &str| compound_timestamp(&s.split_whitespace().collect::<Vec<_>>());
        assert_eq!(n("06Aug2026 18:53:48.645 main"), 2);
        assert_eq!(n("31Feb2026 18:53:48.645"), 0);
        assert_eq!(n("06Aug2026 done"), 0);
        assert_eq!(n("Jun 14 15:16:01 combo sshd[1]:"), 3);
        assert_eq!(n("Dez 01 22:06:17 host kernel:"), 3);
        assert_eq!(n("12-02 08:00:00.576 3488 8891 I"), 2);
        assert_eq!(n("12-02 08:00:00.576 2026 x"), 2);
        assert_eq!(n("Dec 02 08:00:00 2026 x"), 4);
        assert_eq!(n("Dec 02 08:00:00 3488 x"), 3);
        assert_eq!(n("02-Dec-2026 08:00:00.012 SEVERE"), 2);
        assert_eq!(n("Mär 01 22:06:17 host kernel:"), 3);
        assert_eq!(n("Jul 1 09:00:55 host"), 3);
        assert_eq!(n("Sun Dec 04 04:47:44 2005 rest"), 5);
        assert_eq!(n("2015-10-18 18:01:47,978 INFO"), 2);
        assert_eq!(n("2015-10-18 18:01:47 +0100 INFO"), 3);
        assert_eq!(n("10/Oct/2000:13:55:36 -0700 x"), 2);
        // A date with year takes no trailing number as year (#127).
        assert_eq!(n("2017-05-16 00:00:04.500 2931 INFO"), 2);
        assert_eq!(n("2015-10-18 18:01:47 UTC"), 3);
        assert_eq!(n("17/06/09 20:10:40 INFO"), 2);
        assert_eq!(n("10.30 16:49:06"), 2);
        assert_eq!(n("24 Nov 2026 00:00:07.635 * Ready"), 4);
        assert_eq!(n("11-24 00:00:07.177 122 840 E"), 2);
        assert_eq!(n("2005.06.03 10:00:00"), 2);
        assert_eq!(n("01.12.2026 09:47:07 <07> Info"), 2);
        assert_eq!(n("01.12.2026 09:47:07.123 x"), 2);
        assert_eq!(n("4.12.2026 10:00:00 x"), 2);
        // Not compound: no date part, no time, single tokens, out of range.
        for s in [
            "15:16:01 x",
            "Jun 14 x",
            "2026-11-24T20:01:01Z x",
            "port 22 15:16:01",
            "Jun 32 15:16:01",
            "24 Nov 15:16:01",
            "11-2 15:16:01",
            "11-24 x",
            "1.2.3 15:16:01",
            "Mon 15:16:01",
            "",
        ] {
            assert_eq!(n(s), 0, "{s}");
        }
    }

    #[test]
    fn non_ascii_where_digits_are_expected_is_no_panic() {
        // Found by the property tests (#51): byte slicing inside a multi-byte character.
        assert_eq!(classify("20\u{fffd}171-22:15:29:606"), DataType::String);
    }

    #[test]
    fn levels_normalize_to_the_syslog_scale() {
        for (t, l) in [
            ("WARN", "warning"),
            ("warning", "warning"),
            ("INF", "info"),
            ("FATAL", "critical"),
            ("SEVERE", "error"),
            ("EMERG", "emergency"),
            ("trace", "trace"),
            ("LOG", "info"),
            ("PANIC", "critical"),
            ("VERBOSE", "trace"),
        ] {
            assert_eq!(level(t), Some(l), "{t}");
        }
        for t in ["Warning", "inf", "alert", "Info", "verbose", "log", "panic"] {
            assert_eq!(level(t), None, "{t}");
        }
    }
}

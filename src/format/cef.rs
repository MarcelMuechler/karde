//! Security event formats with a pipe-delimited header and key-value attributes:
//!
//! - CEF (ArcSight): `CEF:Version|Vendor|Product|Version|SignatureID|Name|Severity|key=value ...`
//! - LEEF (QRadar): `LEEF:Version|Vendor|Product|Version|EventID|[Delimiter|]key=value<TAB>...`
//!
//! Both are usually sent via syslog. A syslog header with `<PRI>` before the event is split into
//! the syslog fields; any other text before it is kept verbatim as `prefix`. CEF header names
//! follow Vector's `parse_cef`, so the VRL export (#54) yields the same fields.

use super::syslog::{Syslog3164, Syslog5424};
use super::{FormatParser, Record};
use crate::model::{Format, Value};

pub struct Cef;
pub struct Leef;

const CEF_HEADER: [&str; 7] = [
    "cefVersion",
    "deviceVendor",
    "deviceProduct",
    "deviceVersion",
    "deviceEventClassId",
    "name",
    "severity",
];

const LEEF_HEADER: [&str; 5] = [
    "leefVersion",
    "vendor",
    "product",
    "productVersion",
    "eventId",
];

/// Fields before the event that starts with `magic` (`CEF:`, `LEEF:`) and the event itself.
fn split_prefix<'a>(line: &'a str, magic: &str) -> Option<(Record, &'a str)> {
    let at = line.match_indices(magic).map(|(i, _)| i).find(|&i| {
        (i == 0 || line[..i].ends_with(' '))
            && line[i + magic.len()..].starts_with(|c: char| c.is_ascii_digit())
    })?;
    let mut record = Record::new();
    if at > 0 {
        let syslog = Syslog5424.parse(line).or_else(|| Syslog3164.parse(line));
        let is_event =
            |(k, v): &(String, Value)| k == "message" && *v == Value::Str(line[at..].into());
        match syslog {
            Some(mut r) if r.last().is_some_and(is_event) => {
                r.pop();
                record = r;
            }
            _ => record.push(("prefix".into(), Value::Str(line[..at - 1].into()))),
        }
    }
    Some((record, &line[at + magic.len()..]))
}

/// The next `|`-terminated header field with `\|` and `\\` escapes, and the rest.
fn header_field(s: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '|' => return Some((value, &s[i + 1..])),
            '\\' => match chars.next()?.1 {
                c @ ('|' | '\\') => value.push(c),
                c => {
                    value.push('\\');
                    value.push(c);
                }
            },
            c => value.push(c),
        }
    }
    None
}

fn header<'a>(names: &[&str], mut rest: &'a str, record: &mut Record) -> Option<&'a str> {
    for name in names {
        let (value, after) = header_field(rest)?;
        record.push((name.to_string(), Value::Str(value)));
        rest = after;
    }
    Some(rest)
}

/// Start of a CEF extension key at `i`: a word of `[A-Za-z0-9_.\[\]]` followed by `=`.
fn key_at(s: &str, i: usize) -> Option<usize> {
    let len = s[i..]
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || b"_.[]".contains(b))
        .count();
    (len > 0 && s[i + len..].starts_with('=')).then_some(len)
}

/// CEF extension: `key=value` pairs; a value runs up to the blank before the next key.
/// Escapes `\=`, `\\`, `\n`, `\r` are resolved.
fn extension(s: &str, record: &mut Record) -> Option<()> {
    let s = s.trim();
    let mut i = 0;
    while i < s.len() {
        let len = key_at(s, i)?;
        let key = &s[i..i + len];
        let start = i + len + 1;
        let end = s[start..]
            .match_indices(' ')
            .map(|(j, _)| start + j)
            .find(|&j| key_at(s, j + 1).is_some())
            .unwrap_or(s.len());
        let mut value = String::new();
        let mut chars = s[start..end].chars();
        while let Some(c) = chars.next() {
            match (c, chars.clone().next()) {
                ('\\', Some(e @ ('=' | '\\'))) => {
                    value.push(e);
                    chars.next();
                }
                ('\\', Some('n')) | ('\\', Some('r')) => {
                    value.push(if chars.next() == Some('n') {
                        '\n'
                    } else {
                        '\r'
                    });
                }
                (c, _) => value.push(c),
            }
        }
        record.push((key.into(), Value::Str(value)));
        i = (end + 1).min(s.len());
    }
    Some(())
}

impl FormatParser for Cef {
    fn format(&self) -> Format {
        Format::Cef
    }

    fn message_field(&self) -> Option<&str> {
        Some("name")
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let (mut record, rest) = split_prefix(line, "CEF:")?;
        let rest = header(&CEF_HEADER, rest, &mut record)?;
        extension(rest, &mut record)?;
        Some(record)
    }
}

impl FormatParser for Leef {
    fn format(&self) -> Format {
        Format::Leef
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let (mut record, rest) = split_prefix(line, "LEEF:")?;
        let version_2 = rest.starts_with('2');
        let mut rest = header(&LEEF_HEADER, rest, &mut record)?;
        let mut delimiter = '\t';
        // LEEF 2.0 names its delimiter: a character or its hex code (`x09`, `0x5E`).
        if version_2 {
            let (d, after) = header_field(rest)?;
            let hex = d.trim_start_matches('0').trim_start_matches(['x', 'X']);
            delimiter = match d.chars().count() {
                1 => d.chars().next()?,
                _ => char::from_u32(u32::from_str_radix(hex, 16).ok()?)?,
            };
            rest = after;
        }
        for pair in rest.split(delimiter).filter(|p| !p.trim().is_empty()) {
            let (key, value) = pair.split_once('=')?;
            let key = key.trim();
            if key.is_empty() || key.contains(' ') {
                return None;
            }
            record.push((key.into(), Value::Str(value.into())));
        }
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(record: &Record) -> Vec<(&str, &str)> {
        record
            .iter()
            .map(|(k, v)| match v {
                Value::Str(s) => (k.as_str(), s.as_str()),
                _ => panic!("{v:?}"),
            })
            .collect()
    }

    #[test]
    fn cef_header_extension_and_escapes() {
        let r = Cef
            .parse(r"CEF:0|Sec\|x|threat|1.0|100|worm stopped|10|src=10.0.0.1 msg=a\=b c spt=1232 p=C:\\x")
            .unwrap();
        assert_eq!(
            kv(&r),
            [
                ("cefVersion", "0"),
                ("deviceVendor", "Sec|x"),
                ("deviceProduct", "threat"),
                ("deviceVersion", "1.0"),
                ("deviceEventClassId", "100"),
                ("name", "worm stopped"),
                ("severity", "10"),
                ("src", "10.0.0.1"),
                ("msg", "a=b c"),
                ("spt", "1232"),
                ("p", r"C:\x"),
            ]
        );
        assert_eq!(kv(&Cef.parse("CEF:0|a|b|c|d|e|f|").unwrap()).len(), 7);
        assert!(
            Cef.parse("CEF:0|a|b|c|d|e|f").is_none(),
            "header incomplete"
        );
        assert!(Cef.parse("CEF:0|a|b|c|d|e|f|no pairs").is_none());
        assert!(Cef.parse("hello CEF:x|a|b|c|d|e|f|").is_none());
    }

    #[test]
    fn cef_after_syslog_or_other_prefix() {
        let r = Cef
            .parse("<134>Feb 14 19:04:54 fw01 CEF:0|a|b|c|d|e|5|src=1.2.3.4")
            .unwrap();
        let keys: Vec<_> = kv(&r).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys[..3], ["priority", "timestamp", "hostname"]);
        assert_eq!(keys.last(), Some(&"src"));
        let r = Cef
            .parse("Feb 14 19:04:54 fw01 CEF:0|a|b|c|d|e|5|")
            .unwrap();
        assert_eq!(kv(&r)[0], ("prefix", "Feb 14 19:04:54 fw01"));
    }

    #[test]
    fn leef_1_and_2() {
        let r = Leef
            .parse("LEEF:1.0|IBM|QRadar|7.3|login|src=10.0.0.1\tusrName=bob\tmsg=a b")
            .unwrap();
        assert_eq!(
            kv(&r)[4..],
            [
                ("eventId", "login"),
                ("src", "10.0.0.1"),
                ("usrName", "bob"),
                ("msg", "a b")
            ]
        );
        let r = Leef
            .parse("LEEF:2.0|Lancope|StealthWatch|1.0|41|^|src=1.1.1.1^dst=2.2.2.2")
            .unwrap();
        assert_eq!(kv(&r)[5..], [("src", "1.1.1.1"), ("dst", "2.2.2.2")]);
        let r = Leef.parse("LEEF:2.0|V|P|1|e|x7C|a=1|b=2").unwrap();
        assert_eq!(kv(&r)[5..], [("a", "1"), ("b", "2")]);
        assert!(Leef.parse("LEEF:1.0|V|P|1|e|no pairs").is_none());
    }
}

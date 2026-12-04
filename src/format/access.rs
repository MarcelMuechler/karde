//! Web server access logs in the Common and Combined Log Format (Apache, nginx default):
//!
//! ```text
//! host ident user [time] "request" status bytes ["referer" "user-agent"]
//! ```
//!
//! `-` means missing. The request is kept verbatim and, when it has the usual three parts, also
//! split into method, path and protocol. Fields appended to the Combined format (nginx
//! `$request_time`, a virtual host, …) are kept by position as `field_10`, `field_11`, … (#186):
//! their meaning is configuration, not syntax.

use super::{FormatParser, Record};
use crate::model::{Format, Value};

pub struct AccessLog;

pub(crate) const COMBINED_PARTS: usize = 9;
/// Combined and its optional appended positions.
pub(crate) const MAX_PARTS: usize = 15;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delimiters {
    Plain,
    Brackets,
    Quotes,
}

struct Part {
    value: String,
    delimiters: Delimiters,
}

/// A quoted field with `\"` / `\\` escapes after its opening quote; the value and the rest.
fn quoted(s: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((value, &s[i + 1..])),
            '\\' => match chars.next()?.1 {
                c @ ('"' | '\\') => value.push(c),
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

/// The next space-separated part: plain, `[...]` or `"..."`.
fn part(s: &str) -> Option<(Part, &str)> {
    let (value, delimiters, rest) = if let Some(q) = s.strip_prefix('"') {
        let (value, rest) = quoted(q)?;
        (value, Delimiters::Quotes, rest)
    } else if let Some(b) = s.strip_prefix('[') {
        let (v, rest) = b.split_once(']')?;
        (v.to_string(), Delimiters::Brackets, rest)
    } else {
        let end = s.find(' ').unwrap_or(s.len());
        (s[..end].to_string(), Delimiters::Plain, &s[end..])
    };
    let rest = match rest {
        "" => "",
        r => r.strip_prefix(' ')?,
    };
    Some((Part { value, delimiters }, rest))
}

impl FormatParser for AccessLog {
    fn format(&self) -> Format {
        Format::AccessLog
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let mut parts = Vec::new();
        let mut rest = line;
        while !rest.is_empty() && parts.len() <= MAX_PARTS {
            let (field, after) = part(rest)?;
            parts.push(field);
            rest = after;
        }
        if !rest.is_empty() || !(parts.len() == 7 || (9..=MAX_PARTS).contains(&parts.len())) {
            return None;
        }
        let value = |i: usize| parts[i].value.as_str();
        let shape = |i: usize| parts[i].delimiters;
        let status_ok = shape(5) == Delimiters::Plain
            && value(5).len() == 3
            && value(5).bytes().all(|b| b.is_ascii_digit());
        let bytes_ok = shape(6) == Delimiters::Plain
            && !value(6).is_empty()
            && (value(6) == "-" || value(6).bytes().all(|b| b.is_ascii_digit()));
        if shape(3) != Delimiters::Brackets
            || shape(4) != Delimiters::Quotes
            || !status_ok
            || !bytes_ok
            || (parts.len() >= COMBINED_PARTS
                && (shape(7) != Delimiters::Quotes || shape(8) != Delimiters::Quotes))
        {
            return None;
        }
        let mut record = Record::new();
        let mut push = |key: &str, value: &str| {
            if value != "-" {
                record.push((key.to_string(), Value::Str(value.to_string())));
            }
        };
        push("remote_host", value(0));
        push("ident", value(1));
        push("user", value(2));
        push("time", value(3));
        push("request", value(4));
        let mut request = value(4).split(' ');
        if let (Some(method), Some(path), Some(protocol), None) = (
            request.next(),
            request.next(),
            request.next(),
            request.next(),
        ) {
            push("method", method);
            push("path", path);
            push("protocol", protocol);
        }
        push("status", value(5));
        push("bytes", value(6));
        if parts.len() >= COMBINED_PARTS {
            push("referer", value(7));
            push("user_agent", value(8));
        }
        for i in COMBINED_PARTS..parts.len() {
            push(&format!("field_{}", i + 1), value(i));
        }
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(line: &str) -> Option<Vec<(String, String)>> {
        let r = AccessLog.parse(line)?;
        Some(
            r.into_iter()
                .map(|(k, v)| match v {
                    Value::Str(s) => (k, s),
                    v => panic!("{v:?}"),
                })
                .collect(),
        )
    }

    #[test]
    fn common_and_combined() {
        let common = keys(
            r#"127.0.0.1 - frank [10/Oct/2000:13:55:36 -0700] "GET /a.gif HTTP/1.0" 200 2326"#,
        )
        .unwrap();
        let names: Vec<&str> = common.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "remote_host",
                "user",
                "time",
                "request",
                "method",
                "path",
                "protocol",
                "status",
                "bytes"
            ]
        );
        assert_eq!(common[2].1, "10/Oct/2000:13:55:36 -0700");
        let combined = keys(
            r#"::1 - - [10/Oct/2000:13:55:37 -0700] "GET / HTTP/1.1" 304 - "-" "curl/8.0 \"x\"""#,
        )
        .unwrap();
        assert_eq!(
            combined.last().unwrap(),
            &("user_agent".into(), r#"curl/8.0 "x""#.into())
        );
        assert!(!combined.iter().any(|(k, _)| k == "bytes" || k == "referer"));
        // A malformed request is kept verbatim, without method/path/protocol.
        let odd = keys(r#"1.2.3.4 - - [10/Oct/2000:13:55:37 -0700] "\x16\x03" 400 0"#).unwrap();
        assert!(odd.iter().any(|(k, v)| k == "request" && v == r"\x16\x03"));
        assert!(!odd.iter().any(|(k, _)| k == "method"));
        let long = keys(r#"1.2.3.4 - - [t] "GET / HTTP/1.1 extra" 400 0"#).unwrap();
        assert!(!long.iter().any(|(k, _)| k == "method"));
        // Appended fields keep their position (#186).
        let timed =
            keys(r#"1.2.3.4 - - [t] "GET / HTTP/1.1" 200 12 "-" "ua" 0.042 "vhost a""#).unwrap();
        assert_eq!(
            timed[timed.len() - 2..],
            [
                ("field_10".into(), "0.042".into()),
                ("field_11".into(), "vhost a".into())
            ]
        );
    }

    #[test]
    fn other_lines_are_not_access_logs() {
        for line in [
            "2026-11-24 10:00:00 INFO app: started",
            r#"1.2.3.4 - - [t] "GET / HTTP/1.1" 200"#, // no bytes
            r#"1.2.3.4 - - [t] "GET / HTTP/1.1" 200 12 "extra""#, // between Common and Combined
            r#"1.2.3.4 - - [t] "GET / HTTP/1.1" OK 12"#, // status
            r#"1.2.3.4 - - [t] "GET / HTTP/1.1 200 12"#, // unclosed quote
            r#"1.2.3.4 [ident] "user" t "GET / HTTP/1.1" 200 1"#,
            r#"1.2.3.4 - - [t] "GET / HTTP/1.1" "200" 1"#,
            r#"1.2.3.4 - - [t] "GET / HTTP/1.1" 200  "-" "agent""#,
            r#"1.2.3.4 - - [t] "GET / HTTP/1.1" 200 1 referrer agent"#,
        ] {
            assert_eq!(AccessLog.parse(line), None, "{line}");
        }
    }
}

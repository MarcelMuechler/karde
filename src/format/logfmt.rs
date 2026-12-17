//! logfmt: `key=value key2="quoted value"`.

use super::{FormatParser, Record};
use crate::model::{Format, Value};
use crate::text::{strip_colors, trim_color};

pub struct Logfmt;

/// Minimum pairs per line. A single `a=b` is too common inside free text.
const MIN_PAIRS: usize = 2;

const BLANK: [char; 2] = [' ', '\t'];

impl FormatParser for Logfmt {
    fn format(&self) -> Format {
        Format::Logfmt
    }

    /// Every token must be a pair. Bare words (`INFO user=bob`) mean text with embedded
    /// pairs (#18), not logfmt. Values stay text; their type is inferred later.
    fn parse(&self, line: &str) -> Option<Record> {
        let mut record = Record::new();
        let mut rest = line.trim_start_matches(BLANK);
        while !rest.is_empty() {
            let (key, after) = rest.split_once('=')?;
            if key.is_empty() || key.contains(BLANK) || key.contains('"') {
                return None;
            }
            let (value, after) = match after.strip_prefix('"') {
                Some(quoted) => unquote(quoted)?,
                None => {
                    let (value, after) = after.split_at(after.find(BLANK).unwrap_or(after.len()));
                    if value.contains('"') {
                        return None; // broken quoting
                    }
                    (value.to_string(), after)
                }
            };
            if !(after.is_empty() || after.starts_with(BLANK)) {
                return None; // `a="x"y`
            }
            record.push((key.to_string(), Value::Str(value)));
            rest = after.trim_start_matches(BLANK);
        }
        (record.len() >= MIN_PAIRS).then_some(record)
    }
}

/// `key=value` pairs embedded in free text (#18), e.g. `Login ok user=bob tty="pts 1"`. Other
/// words are skipped. Conservative: the key starts with a letter or `_` and holds only
/// alphanumerics, `_`, `.`, `-` (so `/a?x=1` or `a==b` are no pairs); the value is non-empty,
/// quoted or up to the next blank. Outer ANSI colors are ignored (#501).
/// A trailing `,` or `;` ends the value (`user=bob, uid=3`).
pub fn pairs(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text.trim_start_matches(BLANK);
    while !rest.is_empty() {
        let word_end = rest.find(BLANK).unwrap_or(rest.len());
        let parts = rest[..word_end].split_once('=');
        let pair = parts.and_then(|(raw_key, raw_value)| {
            let key = trim_color(raw_key);
            let key_ok = key.len() <= 64
                && key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
            if !key_ok {
                return None;
            }
            let after = strip_colors(&rest[raw_key.len() + 1..]);
            let (value, consumed) = match after.strip_prefix('"') {
                Some(q) => {
                    let (v, tail) = unquote(q)?;
                    // A quoted value must stand alone.
                    let tail = strip_colors(tail);
                    let tail = tail.strip_prefix([',', ';']).map_or(tail, strip_colors);
                    if !(tail.is_empty() || tail.starts_with(BLANK)) {
                        return None;
                    }
                    (v, rest.len() - tail.len())
                }
                None => {
                    let v = trim_color(raw_value);
                    let v = v.strip_suffix([',', ';']).map_or(v, trim_color);
                    if v.is_empty() || v.starts_with('=') || v.contains('"') {
                        return None;
                    }
                    (v.to_string(), word_end)
                }
            };
            Some(((key.to_string(), value), consumed))
        });
        let consumed = match pair {
            Some((p, consumed)) => {
                out.push(p);
                consumed
            }
            None => word_end,
        };
        rest = rest[consumed..].trim_start_matches(BLANK);
    }
    out
}

/// Reads a quoted value after its opening `"`. Returns the value and the rest after the closing
/// `"`, or `None` if it is never closed.
fn unquote(s: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((value, &s[i + 1..])),
            '\\' => match chars.next()?.1 {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                'r' => value.push('\r'),
                c @ ('"' | '\\') => value.push(c),
                // Unknown escapes stay as written.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(line: &str) -> Option<Vec<(String, String)>> {
        let record = Logfmt.parse(line)?;
        Some(
            record
                .into_iter()
                .map(|(k, v)| match v {
                    Value::Str(s) => (k, s),
                    v => panic!("{v:?}"),
                })
                .collect(),
        )
    }

    fn p(entries: &[(&str, &str)]) -> Option<Vec<(String, String)>> {
        Some(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn pairs_with_quotes_escapes_and_empty_values() {
        assert_eq!(
            pairs(
                r#"  ts=2026-11-24T20:01:01Z level=info	msg="user \"bob\" said\\n hi\n" empty= url=http://x/?a=b c=\q "#
            ),
            p(&[
                ("ts", "2026-11-24T20:01:01Z"),
                ("level", "info"),
                ("msg", "user \"bob\" said\\n hi\n"),
                ("empty", ""),
                ("url", "http://x/?a=b"),
                ("c", r"\q"),
            ])
        );
        assert_eq!(pairs(r#"a="" b="x\q""#), p(&[("a", ""), ("b", r"x\q")]));
    }

    #[test]
    fn pairs_in_free_text() {
        let got = super::pairs(
            r#"Login ok user=bob, uid=0 tty="pts 1" GET /a?x=1 a==b =c d= e="x"y url=http://h/?q=1 k.v-2=x"#,
        );
        let got: Vec<(&str, &str)> = got.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            got,
            [
                ("user", "bob"),
                ("uid", "0"),
                ("tty", "pts 1"),
                ("url", "http://h/?q=1"),
                ("k.v-2", "x"),
            ]
        );
        assert!(super::pairs("no pairs here: x = y").is_empty());
    }

    #[test]
    fn embedded_pairs_ignore_outer_colors_only() {
        let got = super::pairs(
            "Login \x1b[32muser=Zoë\x1b[0m, uid=\x1b[1m42;\x1b[0m tty=\x1b[33m\"pts 1\"\x1b[0m; k=v",
        );
        assert_eq!(
            Some(got),
            p(&[("user", "Zoë"), ("uid", "42"), ("tty", "pts 1"), ("k", "v")])
        );
        assert_eq!(
            Some(super::pairs(
                "a=\x1b[0m b=ok\x1b[ c=\" x\x1b[0m \" d=\"x\"\x1b[0mbad"
            )),
            p(&[("b", "ok\x1b["), ("c", " x\x1b[0m ")])
        );
        assert_eq!(
            pairs("a=1 b=ok\x1b[0m"),
            p(&[("a", "1"), ("b", "ok\x1b[0m")])
        );
    }

    #[test]
    fn non_logfmt_is_rejected() {
        for line in [
            "",
            "a=1",                        // too few pairs
            "INFO user=bob action=login", // bare word
            "a=1 b=2 trailing",           // bare word at the end
            "=1 b=2",                     // empty key
            r#"a="open b=2"#,             // unterminated quote
            r#"a="x"y b=2"#,              // text after closing quote
            r#"a=x"y b=2"#,               // quote inside bare value
            r#"{"a":"x=y","b":"z=w"}"#,   // JSON
            "2026-11-24 20:01:01 INFO started",
        ] {
            assert_eq!(Logfmt.parse(line), None, "{line}");
        }
    }
}

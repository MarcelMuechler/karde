//! logfmt: `key=value key2="quoted value"`.

use super::{FormatParser, Record};
use crate::model::{Format, Value};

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

//! JSON Lines: one JSON object or one complete array per line. Pretty-printed JSON is joined into records by
//! [`crate::records`] (#182).

use serde_json::Value as Json;

use super::{FormatParser, Record};
use crate::model::{Format, Value};

pub struct JsonLines;

impl FormatParser for JsonLines {
    fn format(&self) -> Format {
        Format::JsonLines
    }

    fn parse(&self, line: &str) -> Option<Record> {
        match container(line, '{')? {
            Value::Object(record) => Some(record),
            _ => None,
        }
    }
}

/// Preserve a complete top-level array as one field and one source span (#478).
pub struct JsonArray;

impl FormatParser for JsonArray {
    fn format(&self) -> Format {
        Format::JsonArray
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let items = container(line, '[')?;
        Some(vec![("items".into(), items)])
    }
}

fn container(line: &str, opening: char) -> Option<Value> {
    if !line.trim_ascii_start().starts_with(opening) {
        return None;
    }
    match serde_json::from_str(line) {
        Ok(value) => {
            let mut possible_large_integer = false;
            let value = convert(value, &mut possible_large_integer);
            if possible_large_integer {
                exact_container(line).or(Some(value))
            } else {
                Some(value)
            }
        }
        // A sufficiently large integer fails even as f64.
        Err(error) if error.is_syntax() => exact_container(line),
        _ => None,
    }
}

fn convert(v: Json, possible_large_integer: &mut bool) -> Value {
    match v {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(b),
        Json::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::Int(i),
            // Integers above i64::MAX stay exact as text instead of losing digits in a float.
            _ if n.is_u64() => Value::Str(n.to_string()),
            (_, Some(f)) => {
                *possible_large_integer |= f <= i64::MIN as f64 || f >= u64::MAX as f64;
                Value::Float(f)
            }
            _ => Value::Str(n.to_string()),
        },
        Json::String(s) => Value::Str(s),
        Json::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| convert(item, possible_large_integer))
                .collect(),
        ),
        Json::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, convert(value, possible_large_integer)))
                .collect(),
        ),
    }
}

/// Recover lost integer lexemes without globally changing serde_json's number handling.
/// Quote only stand-alone out-of-range integer values outside strings, then use
/// the same JSON parser to validate the record and parse all the other values.
fn exact_container(line: &str) -> Option<Value> {
    let mut rewritten = String::new();
    let mut copied = 0;
    let mut bytes = line.bytes().enumerate().peekable();
    while let Some((start, byte)) = bytes.next() {
        match byte {
            b'"' => {
                while let Some((_, byte)) = bytes.next() {
                    match byte {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let mut end = start + 1;
                while matches!(
                    bytes.peek(),
                    Some((_, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'))
                ) {
                    end += 1;
                    bytes.next();
                }
                let literal = &line[start..end];
                let digits = literal.strip_prefix('-').unwrap_or(literal);
                if digits.len() >= 19
                    && !digits.starts_with('0')
                    && digits.bytes().all(|byte| byte.is_ascii_digit())
                    && literal.parse::<i64>().is_err()
                    && line[end..]
                        .trim_start_matches([' ', '\t', '\r', '\n'])
                        .starts_with([',', '}', ']'])
                {
                    rewritten.push_str(&line[copied..start]);
                    rewritten.push('"');
                    rewritten.push_str(literal);
                    rewritten.push('"');
                    copied = end;
                }
            }
            _ => {}
        }
    }
    if copied == 0 {
        return None;
    }
    rewritten.push_str(&line[copied..]);
    Some(convert(serde_json::from_str(&rewritten).ok()?, &mut false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_with_all_value_kinds() {
        let r = JsonLines
            .parse(r#" {"b":1,"a":[true,null],"f":-1.5,"big":18446744073709551615,"o":{"k":"v"}} "#)
            .unwrap();
        assert_eq!(
            r,
            [
                ("b".into(), Value::Int(1)),
                (
                    "a".into(),
                    Value::Array(vec![Value::Bool(true), Value::Null])
                ),
                ("f".into(), Value::Float(-1.5)),
                ("big".into(), Value::Str("18446744073709551615".into())),
                (
                    "o".into(),
                    Value::Object(vec![("k".into(), Value::Str("v".into()))])
                ),
            ]
        );
    }

    #[test]
    fn out_of_range_integers_keep_their_digits_at_any_depth() {
        let large = "9".repeat(320);
        let record = JsonLines
            .parse(&format!(
                r#"{{"max":9223372036854775807,"min":-9223372036854775808,"positive":18446744073709551617,"nested":[-9223372036854775809,{{"value":{large}}}],"float":1e20}}"#
            ))
            .unwrap();
        assert_eq!(
            record,
            [
                ("max".into(), Value::Int(i64::MAX)),
                ("min".into(), Value::Int(i64::MIN)),
                ("positive".into(), Value::Str("18446744073709551617".into())),
                (
                    "nested".into(),
                    Value::Array(vec![
                        Value::Str("-9223372036854775809".into()),
                        Value::Object(vec![("value".into(), Value::Str(large))]),
                    ]),
                ),
                ("float".into(), Value::Float(1e20)),
            ]
        );
    }

    #[test]
    fn recovery_preserves_ordinary_json_keys_strings_and_numbers() {
        let record = JsonLines
            .parse(
                r#"{"$serde_json::private::Number":"42","escaped":"é \"18446744073709551616\" \\","id":18446744073709551616,"id":18446744073709551617,"float":-1.8e19}"#,
            )
            .unwrap();
        assert_eq!(
            record,
            [
                (
                    "$serde_json::private::Number".into(),
                    Value::Str("42".into())
                ),
                (
                    "escaped".into(),
                    Value::Str("é \"18446744073709551616\" \\".into()),
                ),
                ("id".into(), Value::Str("18446744073709551617".into())),
                ("float".into(), Value::Float(-1.8e19)),
            ]
        );
        assert_eq!(
            JsonLines.parse(r#"{"float":2e20}"#).unwrap(),
            [("float".into(), Value::Float(2e20))]
        );
        assert_eq!(
            JsonLines
                .parse(r#"{"negative":-9223372036854775809}"#)
                .unwrap(),
            [("negative".into(), Value::Str("-9223372036854775809".into()))]
        );
        assert_eq!(JsonLines.parse(r#"{"float":2e999,"float":1}"#), None);
    }

    #[test]
    fn non_objects_and_broken_lines_are_rejected() {
        for line in [
            "",
            "42",
            r#""x""#,
            "[1]",
            "null",
            r#"{"a":1"#,
            r#"{"a":1} x"#,
            r#"{"a":18446744073709551617,"b":}"#,
            r#"{18446744073709551617:"value"}"#,
            r#"{"a":018446744073709551617}"#,
            r#"{"a":18446744073709551617,"float":2e999,"float":1}"#,
            "level=info",
        ] {
            assert_eq!(JsonLines.parse(line), None, "{line}");
        }
    }
}

//! JSON Lines: one JSON object per line. Pretty-printed JSON is joined into records by
//! [`crate::records`] (#182).

use super::{FormatParser, Record};
use crate::model::{Format, Value};

pub struct JsonLines;

impl FormatParser for JsonLines {
    fn format(&self) -> Format {
        Format::JsonLines
    }

    /// Only objects count: `42` or `"x"` are valid JSON but no log records.
    fn parse(&self, line: &str) -> Option<Record> {
        match serde_json::from_str(line).ok()? {
            serde_json::Value::Object(map) => {
                Some(map.into_iter().map(|(k, v)| (k, convert(v))).collect())
            }
            _ => None,
        }
    }
}

fn convert(v: serde_json::Value) -> Value {
    use serde_json::Value as J;
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(b),
        J::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::Int(i),
            // Integers above i64::MAX stay exact as text instead of losing digits in a float.
            _ if n.is_u64() => Value::Str(n.to_string()),
            (_, Some(f)) => Value::Float(f),
            _ => Value::Str(n.to_string()),
        },
        J::String(s) => Value::Str(s),
        J::Array(items) => Value::Array(items.into_iter().map(convert).collect()),
        J::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, convert(v))).collect()),
    }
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
    fn non_objects_and_broken_lines_are_rejected() {
        for line in [
            "",
            "42",
            r#""x""#,
            "[1]",
            "null",
            r#"{"a":1"#,
            r#"{"a":1} x"#,
            "level=info",
        ] {
            assert_eq!(JsonLines.parse(line), None, "{line}");
        }
    }
}

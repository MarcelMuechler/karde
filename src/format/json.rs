//! JSON Lines: one JSON object per line. Pretty-printed JSON spans lines: [`Grouper`] joins
//! them into one record each (#182).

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

/// Joins the lines of pretty-printed JSON into records (#182): a stream of objects (`jq`) or an
/// array of them (`gcloud logging read --format=json`). Line based: a record starts on a line at
/// the top level and ends on the line that closes it. Structural lines (`[`, `]`) are outside.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grouper {
    /// Depth of the records: 1 inside a top-level array.
    base: i64,
    depth: i64,
}

/// What a line is to the record it belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    Outside,
    Open,
    Inside,
    Close,
    /// A record on one line, e.g. an array element `{"a": 1},`.
    Whole,
}

impl Grouper {
    /// For input whose first non-blank line opens a document over several lines (`[` or `{`
    /// alone): JSON Lines never starts like that.
    pub fn detect(first: &str) -> Option<Self> {
        let base = match first.trim() {
            "[" => 1,
            "{" => 0,
            _ => return None,
        };
        Some(Self { base, depth: 0 })
    }

    pub fn step(&mut self, line: &str) -> Step {
        let before = self.depth;
        self.depth = (self.depth + nesting(line)).max(0);
        match (before == self.base, before > self.base) {
            (true, _) if self.depth > self.base => Step::Open,
            (true, _) if line.trim_start().starts_with('{') => Step::Whole,
            (false, true) if self.depth <= self.base => {
                // A malformed record resynchronizes at the next top-level line.
                self.depth = self.base.min(self.depth.max(0));
                Step::Close
            }
            (false, true) => Step::Inside,
            _ => {
                // A stray closing bracket of a record cut off at the start (a sample region)
                // does not leave the array; only its own `]` does.
                if self.depth < self.base && line.trim() != "]" {
                    self.depth = self.base;
                }
                Step::Outside
            }
        }
    }

    /// Forgets an unfinished record (it was too long, or unreadable).
    pub fn reset(&mut self) {
        self.depth = self.depth.min(self.base);
    }

    /// The text of a record from its lines: the separator after an array element is dropped.
    pub fn text<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
        let text = lines.into_iter().collect::<Vec<_>>().join("\n");
        let trimmed = text.trim_end();
        trimmed.strip_suffix(',').unwrap_or(trimmed).to_string()
    }
}

/// Opened minus closed brackets of a line, outside strings.
fn nesting(line: &str) -> i64 {
    let (mut n, mut string, mut escaped) = (0, false, false);
    for b in line.bytes() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if string => escaped = true,
            b'"' => string = !string,
            b'{' | b'[' if !string => n += 1,
            b'}' | b']' if !string => n -= 1,
            _ => {}
        }
    }
    n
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

    fn steps(text: &str) -> Vec<Step> {
        let lines: Vec<&str> = text.lines().collect();
        let mut g = Grouper::detect(lines[0]).unwrap();
        lines.iter().map(|l| g.step(l)).collect()
    }

    #[test]
    fn pretty_printed_records() {
        use Step::*;
        let array = "[\n  {\n    \"a\": \"}{[\",\n    \"b\": [1, {\"c\": 2}]\n  },\n  {\"a\": 2},\n  {\n  }\n]";
        assert_eq!(
            steps(array),
            [
                Outside, Open, Inside, Inside, Close, Whole, Open, Close, Outside
            ]
        );
        let stream = "{\n  \"a\": 1\n}\n{\n  \"a\": 2\n}";
        assert_eq!(steps(stream), [Open, Inside, Close, Open, Inside, Close]);
        assert_eq!(Grouper::detect(r#"{"a": 1}"#), None);
        assert_eq!(
            Grouper::text(["  {", "    \"a\": 1", "  },"]),
            "  {\n    \"a\": 1\n  }"
        );
        // A sample region starting inside a record resynchronizes.
        let mut g = Grouper::detect("[").unwrap();
        g.step("[");
        assert_eq!(g.step("    \"x\": 1"), Outside);
        assert_eq!(g.step("  },"), Outside);
        assert_eq!(g.step("  {"), Open);
    }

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

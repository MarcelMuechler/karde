//! JSON output: one event per line (JSON Lines) and the schema as one JSON document.
//!
//! Event lines are self-contained: field values are keyed by name, so a consumer needs the
//! schema only for types and confidences.
//!
//! ```text
//! {"line":1,"offset":0,"len":7,"schema":0,"fields":{"a":1,"b":"x"}}
//! {"line":2,"offset":8,"len":9,"raw":"free text"}
//! {"line":3,"offset":18,"len":2,"raw_hex":"fffe"}
//! ```
//!
//! Raw events carry the original line: as `raw` text, or as `raw_hex` when it is not valid
//! UTF-8. `truncated: true` marks a line over the analysis limit; `raw` then holds only its
//! prefix and `offset`/`len` locate the whole line in the source.

use std::io::{self, Write};

use serde_json::{Map, Value as J, json};

use crate::lines::RawLine;
use crate::model::{Confidence, DataType, Event, FieldDef, Format, Structure, Value};

/// Confidences rounded to 4 digits, so f32 noise does not show up as `0.8999999761581421`.
fn confidence(c: Confidence) -> J {
    json!((c.get() as f64 * 1e4).round() / 1e4)
}

fn value(v: &Value) -> J {
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(i) => json!(i),
        // Non-finite floats cannot occur in JSON input; `null` would be the only option anyway.
        Value::Float(f) => serde_json::Number::from_f64(*f).map_or(J::Null, J::Number),
        Value::Str(s) => J::String(s.clone()),
        Value::Array(items) => J::Array(items.iter().map(value).collect()),
        Value::Object(entries) => {
            J::Object(entries.iter().map(|(k, v)| (k.clone(), value(v))).collect())
        }
    }
}

/// One event as a JSON object.
pub fn event(structure: &Structure, line: &RawLine, event: &Event) -> J {
    let mut out = Map::new();
    out.insert("line".into(), json!(event.span.line));
    out.insert("offset".into(), json!(event.span.offset));
    out.insert("len".into(), json!(event.span.len));
    match event.schema {
        Some(id) => {
            let fields = &structure.schemas[id].fields;
            let values = fields
                .iter()
                .zip(&event.values)
                .filter_map(|(f, v)| Some((f.name.clone(), value(v.as_ref()?))))
                .collect();
            out.insert("schema".into(), json!(id));
            out.insert("fields".into(), J::Object(values));
        }
        None => {
            match line.text() {
                Some(text) => out.insert("raw".into(), json!(text)),
                None => out.insert("raw_hex".into(), json!(hex(&line.bytes))),
            };
            if line.truncated() {
                out.insert("truncated".into(), J::Bool(true));
            }
        }
    }
    J::Object(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Counts of written events.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub structured: u64,
    pub raw: u64,
}

/// Writes all events as JSON Lines.
pub fn write_events(
    out: &mut impl Write,
    structure: &Structure,
    events: impl Iterator<Item = io::Result<(RawLine, Event)>>,
) -> io::Result<Counts> {
    let mut counts = Counts::default();
    for item in events {
        let (line, e) = item?;
        match e.schema {
            Some(_) => counts.structured += 1,
            None => counts.raw += 1,
        }
        serde_json::to_writer(&mut *out, &event(structure, &line, &e))?;
        out.write_all(b"\n")?;
    }
    Ok(counts)
}

pub fn format_name(format: Format) -> &'static str {
    match format {
        Format::JsonLines => "jsonl",
        Format::Logfmt => "logfmt",
        Format::Csv => "csv",
        Format::Syslog3164 => "syslog3164",
        Format::Syslog5424 => "syslog5424",
        Format::Text => "text",
    }
}

/// Lower-case type name; `object` and `array` show their content in [`data_type`].
pub fn type_name(ty: &DataType) -> &'static str {
    match ty {
        DataType::Bool => "bool",
        DataType::Int => "int",
        DataType::Float => "float",
        DataType::String => "string",
        DataType::Timestamp => "timestamp",
        DataType::Level => "level",
        DataType::Duration => "duration",
        DataType::Size => "size",
        DataType::Ipv4 => "ipv4",
        DataType::Ipv6 => "ipv6",
        DataType::Mac => "mac",
        DataType::Uuid => "uuid",
        DataType::Hex => "hex",
        DataType::Url => "url",
        DataType::Path => "path",
        DataType::Email => "email",
        DataType::Mixed => "mixed",
        DataType::Object(_) => "object",
        DataType::Array(_) => "array",
    }
}

fn data_type(ty: &DataType, out: &mut Map<String, J>) {
    out.insert("type".into(), json!(type_name(ty)));
    match ty {
        DataType::Object(fields) => {
            out.insert(
                "fields".into(),
                J::Array(fields.iter().map(field).collect()),
            );
        }
        DataType::Array(items) => {
            let mut inner = Map::new();
            data_type(items, &mut inner);
            out.insert("items".into(), J::Object(inner));
        }
        _ => {}
    }
}

fn field(f: &FieldDef) -> J {
    let mut out = Map::new();
    out.insert("name".into(), json!(f.name));
    data_type(&f.data_type, &mut out);
    out.insert("optional".into(), json!(f.optional));
    out.insert("extraction".into(), confidence(f.extraction));
    out.insert("type_confidence".into(), confidence(f.type_confidence));
    if let Some(s) = &f.semantic {
        out.insert(
            "semantic".into(),
            json!({"meaning": s.meaning, "confidence": confidence(s.confidence)}),
        );
    }
    J::Object(out)
}

/// The structure as one JSON document. Templates follow with template mining (#9).
pub fn schema(structure: &Structure) -> J {
    let schemas: Vec<J> = structure
        .schemas
        .iter()
        .map(|s| {
            json!({
                "format": format_name(s.format),
                "confidence": confidence(s.confidence),
                "message": s.message.map(|i| &s.fields[i].name),
                "fields": s.fields.iter().map(field).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "source": {"name": structure.source.name, "encoding": structure.source.encoding},
        "schemas": schemas,
    })
}

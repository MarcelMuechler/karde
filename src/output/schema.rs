//! Schema documents and the names used in their serialized fields.

use serde_json::{Map, Value as J, json};

use super::CONTRACT_VERSION;
use crate::drain;
use crate::model::{
    Confidence, DataType, FieldDef, FieldSource, Format, ParserSpec, Structure, TemplateToken,
    TextBoundary, TokenKind,
};

/// Confidences rounded to 4 digits, so f32 noise does not show up as `0.8999999761581421`.
fn confidence(c: Confidence) -> J {
    json!((c.get() as f64 * 1e4).round() / 1e4)
}

/// Format name used in schema documents.
pub fn format_name(format: Format) -> &'static str {
    match format {
        Format::JsonLines => "jsonl",
        Format::JsonArray => "json_array",
        Format::Xml => "xml",
        Format::Logfmt => "logfmt",
        Format::Csv => "csv",
        Format::FixedWidth => "fixed_width",
        Format::Syslog3164 => "syslog3164",
        Format::Syslog5424 => "syslog5424",
        Format::AccessLog => "access",
        Format::Cef => "cef",
        Format::Leef => "leef",
        Format::MysqlSlow => "mysql_slow",
        Format::Text => "text",
    }
}

/// Lower-case type name used in schema documents.
pub fn type_name(ty: &DataType) -> &'static str {
    ty.name()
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
    match &f.source {
        None => {}
        Some(FieldSource::Key(k)) => {
            out.insert("source".into(), json!(k));
        }
        Some(FieldSource::Join { keys, separator }) => {
            out.insert("source".into(), json!(keys));
            out.insert("join".into(), json!(separator));
        }
        Some(FieldSource::Part {
            key,
            separator,
            index,
        }) => {
            out.insert("source".into(), json!(key));
            out.insert("split".into(), json!(separator));
            out.insert("part".into(), json!(index));
        }
    }
    if let Some(s) = &f.semantic {
        out.insert(
            "semantic".into(),
            json!({"meaning": s.meaning, "confidence": confidence(s.confidence)}),
        );
    }
    J::Object(out)
}

/// Token kind name used in parser descriptions.
pub fn token_kind_name(kind: TokenKind) -> &'static str {
    match kind {
        TokenKind::Word => "word",
        TokenKind::Bracket => "bracket",
        TokenKind::Angle => "angle",
        TokenKind::Location => "location",
        TokenKind::Quoted => "quoted",
        TokenKind::Colon => "colon",
        TokenKind::Dash => "dash",
        TokenKind::Pipe => "pipe",
    }
}

/// The declarative parser description (#56); `null` for formats whose syntax defines the fields.
fn parser(spec: &ParserSpec) -> J {
    match spec {
        ParserSpec::Fixed => J::Null,
        ParserSpec::FixedWidth { starts, names } => json!({"starts": starts, "names": names}),
        ParserSpec::Csv {
            delimiter,
            names,
            header,
        } => json!({"delimiter": delimiter.to_string(), "names": names, "header": header}),
        ParserSpec::Text {
            boundary,
            columns,
            extras_after,
            trailing,
        } => {
            let kinds = |k: &[TokenKind]| k.iter().map(|k| token_kind_name(*k)).collect::<Vec<_>>();
            let boundary = match boundary {
                TextBoundary::After { kind, k, then } => {
                    let mut b = json!({"after": token_kind_name(*kind), "k": k});
                    // Optional (#175): absent means 0.
                    if *then > 0 {
                        b["then"] = json!(then);
                    }
                    b
                }
                TextBoundary::Count(n) => json!({"count": n}),
            };
            let columns: Vec<J> = columns
                .iter()
                .map(|c| {
                    json!({
                        "token": token_kind_name(c.token),
                        "type": c.value.name(),
                        "optional": c.optional,
                        "split": c.split,
                        "extras_before": c.extras_before,
                        "separators": kinds(&c.separators),
                        "words": c.words,
                    })
                })
                .collect();
            json!({
                "boundary": boundary,
                "columns": columns,
                "extras_after": extras_after,
                "trailing": kinds(trailing),
            })
        }
    }
}

/// The structure as one JSON document, including the mined templates. It is also a profile:
/// `parser` and `fields` are enough to parse new input without discovery (#13).
pub fn schema(structure: &Structure) -> J {
    let schemas: Vec<J> = structure
        .schemas
        .iter()
        .map(|s| {
            json!({
                "format": format_name(s.format),
                "confidence": confidence(s.confidence),
                "validation": s.validation.map(|v| json!({"lines": v.lines, "fit": confidence(v.fit)})),
                "message": s.message.map(|i| &s.fields[i].name),
                "fields": s.fields.iter().map(field).collect::<Vec<_>>(),
                "parser": parser(&s.parser),
            })
        })
        .collect();
    let templates: Vec<J> = structure
        .templates
        .iter()
        .enumerate()
        .map(|(id, t)| {
            let params: Vec<&str> = t
                .tokens
                .iter()
                .filter_map(|tok| match tok {
                    TemplateToken::Param(ty) => Some(ty.name()),
                    TemplateToken::Literal(_) => None,
                })
                .collect();
            json!({
                "id": id,
                "template": drain::text(t),
                "params": params,
                "names": drain::param_names(t),
                "events": t.events,
                // Hex string: u64 does not fit a JSON number safely.
                "fingerprint": t.fingerprint.map(|f| format!("{f:016x}")),
                "structure_fingerprint": t
                    .fingerprint
                    .map(|_| format!("{:016x}", drain::structure_fingerprint(&t.tokens))),
            })
        })
        .collect();
    json!({
        "version": CONTRACT_VERSION,
        "source": {"name": structure.source.name, "encoding": structure.source.encoding},
        "schemas": schemas,
        "templates": templates,
    })
}

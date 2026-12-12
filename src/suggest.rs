//! Suggest readable text header names using existing semantic evidence (#437).

use std::io::{self, Write};
use std::path::Path;

use karde::model::{DataType, FieldSource, Format, Schema};
use serde_json::Value;

const MIN_CONFIDENCE: f32 = 0.9;

pub(super) fn suggest(path: &Path) -> io::Result<()> {
    // Edit only name and source in the validated document. Rebuilding it from the
    // parsed schemas would drop run metadata and unrecognized extension keys.
    let (mut doc, schemas) = super::load_profile(path)?;
    for (i, schema) in schemas.iter().enumerate() {
        if schema.format == Format::Text {
            suggest_fields(schema, &mut doc["schemas"][i]["fields"]);
        }
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, &doc)?;
    writeln!(out)?;
    out.flush()
}

fn neutral_name(name: &str) -> bool {
    name.strip_prefix("field_").is_some_and(|n| {
        !n.is_empty() && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
    })
}

fn suggest_fields(schema: &Schema, fields: &mut Value) {
    for (role, ty) in [
        ("timestamp", DataType::Timestamp),
        ("level", DataType::Level),
        ("thread", DataType::Int),
    ] {
        let mut candidates = schema.fields.iter().enumerate().filter_map(|(i, f)| {
            let semantic = f.semantic.as_ref()?;
            (semantic.meaning == role).then_some((i, f, semantic.confidence))
        });
        let Some((i, field, confidence)) = candidates.next() else {
            continue;
        };
        if candidates.next().is_some()
            || schema.message == Some(i)
            || field.source.is_some()
            || !neutral_name(&field.name)
            || field.data_type != ty
            || confidence.get() < MIN_CONFIDENCE
            || field.type_confidence.get() < MIN_CONFIDENCE
            || field.extraction.get() < MIN_CONFIDENCE
        {
            continue;
        }
        // A correction may already consume this parser key. Adding a projection
        // would change the corrected record. Other integers need not be threads.
        if schema.fields.iter().enumerate().any(|(j, f)| {
            f.name == role
                || (j != i && ty != DataType::Int && f.data_type == ty)
                || match &f.source {
                    Some(FieldSource::Key(key) | FieldSource::Part { key, .. }) => {
                        key == &field.name
                    }
                    Some(FieldSource::Join { keys, .. }) => keys.contains(&field.name),
                    None => false,
                }
        }) {
            continue;
        }
        fields[i]["name"] = Value::from(role);
        fields[i]["source"] = Value::from(field.name.as_str());
    }
}

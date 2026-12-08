//! A parsed record becomes an event: a profile's field corrections (#50), then the check
//! against the schema.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use super::{Record, WIDE};
use crate::model::{
    DataType, Event, FieldDef, FieldSource, Format, ModelError, Schema, SchemaId, Span, Value,
};

fn needs_correction(data_type: &DataType) -> bool {
    match data_type {
        DataType::Object(fields) => fields
            .iter()
            .any(|f| f.source.is_some() || needs_correction(&f.data_type)),
        DataType::Array(item) => needs_correction(item),
        _ => false,
    }
}

fn correct_value(data_type: &DataType, value: &mut Value) {
    match (data_type, value) {
        (DataType::Object(fields), Value::Object(entries)) => {
            *entries = correct_fields(fields, std::mem::take(entries));
        }
        (DataType::Array(item), Value::Array(values)) => {
            for value in values {
                correct_value(item, value);
            }
        }
        _ => {}
    }
}

/// The record with a profile's field corrections applied (#50): renamed, merged and split
/// fields get their value from the keys they name; other entries stay as they are.
pub fn correct(schema: &Schema, record: Record) -> Record {
    correct_fields(&schema.fields, record)
}

fn correct_fields(fields: &[FieldDef], mut record: Record) -> Record {
    if fields.iter().all(|f| f.source.is_none()) {
        correct_entries(fields, &mut record);
        return record;
    }
    // A wide record gets the same last-key-wins lookup without a scan per correction.
    let index: Option<HashMap<&str, &Value>> = (record.len() >= WIDE).then(|| {
        record
            .iter()
            .map(|(key, value)| (key.as_str(), value))
            .collect()
    });
    let get = |key: &str| match &index {
        Some(index) => index.get(key).copied(),
        None => record
            .iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value),
    };
    let text = |key: &str| {
        get(key).and_then(|value| match value {
            Value::Str(text) => Some(text.as_str()),
            _ => None,
        })
    };
    let mut used = HashSet::new();
    let mut out = Record::new();
    for f in fields {
        let value = match &f.source {
            None => continue,
            Some(FieldSource::Key(key)) => {
                used.insert(key.as_str());
                // Its own copy: several fields may project the same source (#381).
                get(key).cloned().map(|mut value| {
                    if needs_correction(&f.data_type) {
                        correct_value(&f.data_type, &mut value);
                    }
                    value
                })
            }
            Some(FieldSource::Join { keys, separator }) => {
                used.extend(keys.iter().map(String::as_str));
                let parts: Vec<&str> = keys.iter().filter_map(|key| text(key)).collect();
                (!parts.is_empty()).then(|| Value::Str(parts.join(separator)))
            }
            Some(FieldSource::Part {
                key,
                separator,
                index,
            }) => {
                used.insert(key.as_str());
                text(key)
                    .and_then(|t| t.split(separator.as_str()).nth(*index).map(String::from))
                    .map(Value::Str)
            }
        };
        if let Some(v) = value {
            out.push((f.name.clone(), v));
        }
    }
    drop(index);
    record.retain(|(key, _)| !used.contains(key.as_str()));
    correct_entries(fields, &mut record);
    record.extend(out);
    record
}

/// Corrections inside the objects and arrays that keep their own name (#376).
fn correct_entries(fields: &[FieldDef], record: &mut Record) {
    for field in fields {
        if field.source.is_none() && needs_correction(&field.data_type) {
            for (name, value) in record.iter_mut() {
                if *name == field.name {
                    correct_value(&field.data_type, value);
                }
            }
        }
    }
}

/// Formats whose lines name their fields, so a key unknown to the schema is certainly a field
/// and not a misread one (#91).
fn self_describing(format: Format) -> bool {
    matches!(
        format,
        Format::JsonLines
            | Format::Xml
            | Format::Logfmt
            | Format::Cef
            | Format::Leef
            | Format::MysqlSlow
    )
}

/// Event for one line. A line that did not parse (`None`), misses a required field or has a
/// value that does not fit becomes a raw event: nothing is silently dropped or coerced. Keys
/// unknown to the schema go to [`Event::extra`] if the format names its fields and at least one
/// key is known (#91); otherwise the event is raw, too.
pub fn to_event(schema: &Schema, id: SchemaId, record: Option<Record>, span: Span) -> Event {
    to_event_with_index(schema, id, record, span, None)
}

/// Reuse the field positions across wide records in a stream.
pub(crate) type FieldIndex = OnceCell<HashMap<Cow<'static, str>, usize>>;

pub(crate) fn to_event_with_index(
    schema: &Schema,
    id: SchemaId,
    record: Option<Record>,
    span: Span,
    cached: Option<&FieldIndex>,
) -> Event {
    let raw = Event {
        schema: None,
        values: Vec::new(),
        extra: Vec::new(),
        span,
        template: None,
    };
    match record.map(|record| fit(schema, record, cached)) {
        Some(Ok((values, extra))) => Event {
            schema: Some(id),
            values,
            extra,
            ..raw
        },
        _ => raw,
    }
}

/// Values and extra keys of a record under a schema.
type Fit = (Vec<Option<Value>>, Vec<(String, Value)>);

/// The record under the schema, or why it does not fit: a field that fails the check, or
/// `None` for keys the schema does not have.
pub(crate) fn fit(
    schema: &Schema,
    record: Record,
    cached: Option<&FieldIndex>,
) -> Result<Fit, Option<ModelError>> {
    let mut values = vec![None; schema.fields.len()];
    let mut extra = Vec::new();
    let local;
    // A wide schema is worth the cached index for narrow records, too (#379).
    let index = if record.len() < WIDE && (cached.is_none() || schema.fields.len() < WIDE) {
        None
    } else {
        let fields = schema.fields.iter().enumerate();
        Some(match cached {
            Some(cached) => cached.get_or_init(|| {
                fields
                    .map(|(i, f)| (Cow::Owned(f.name.clone()), i))
                    .collect()
            }),
            None => {
                local = fields
                    .map(|(i, f)| (Cow::Borrowed(f.name.as_str()), i))
                    .collect();
                &local
            }
        })
    };
    for (key, value) in record {
        let i = match index {
            Some(index) => index.get(key.as_str()).copied(),
            None => schema.fields.iter().position(|f| f.name == key),
        };
        match i {
            Some(i) => values[i] = Some(value),
            None if self_describing(schema.format) => extra.push((key, value)),
            None => return Err(None),
        }
    }
    let unrelated = !extra.is_empty() && values.iter().all(Option::is_none);
    if unrelated {
        return Err(None);
    }
    schema.check(&values).map_err(Some)?;
    Ok((values, extra))
}

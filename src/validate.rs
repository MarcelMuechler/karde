//! Strict profile fit for a new file (#436). Never discover a replacement layout.

use std::collections::BTreeMap;
use std::io::{self, Write};

use karde::discover::RawReason;
use karde::model::{ModelError, Span};
use serde_json::{Value, json};

use super::{Args, Progress, open, read_profile};

const EXAMPLES: usize = 5;
const NAME_CHARS: usize = 80;

/// Only the first examples are retained. User-controlled keys never index a map.
#[derive(Default)]
struct Findings {
    count: u64,
    first: Vec<Value>,
}

impl Findings {
    fn record(&mut self, span: Span, details: impl FnOnce() -> Value) {
        self.count += 1;
        if self.first.len() < EXAMPLES {
            let mut item = details();
            item["line"] = json!(span.line);
            item["offset"] = json!(span.offset);
            self.first.push(item);
        }
    }

    fn record_field(&mut self, span: Span, schema: usize, name: &str) {
        self.record(span, || {
            let mut example = field(name);
            example["schema"] = json!(schema);
            example
        });
    }

    fn json(self) -> Value {
        json!({"count": self.count, "first": self.first})
    }
}

fn field(name: &str) -> Value {
    let mut chars = name.chars();
    let prefix: String = chars.by_ref().take(NAME_CHARS).collect();
    let mut example = json!({"field": prefix});
    if chars.next().is_some() {
        example["truncated"] = json!(true);
    }
    example
}

pub(super) fn validate(args: &Args) -> io::Result<bool> {
    let profile = read_profile(args.profile.expect("validate requires a profile"))?;
    let (structure, events, _) = open(args, None, Some(profile))?;
    let mut events = events.without_templates();
    let mut progress = Progress::new(&structure);
    let mut reasons: BTreeMap<&str, Findings> = BTreeMap::new();
    let mut extras = Findings::default();
    let mut omitted = Findings::default();
    // Index by the saved layout, never by a key from the input.
    let mut omissions: Vec<_> = structure
        .schemas
        .iter()
        .map(|schema| vec![0u64; schema.fields.len()])
        .collect();
    let mut transitions = Findings::default();
    let mut schemas = vec![0u64; structure.schemas.len()];
    let mut previous = None;
    let (mut total, mut raw, mut with_extra) = (0u64, 0u64, 0u64);
    while let Some(item) = events.next() {
        progress.update(&item);
        let (lines, event) = item?;
        total += 1;
        let span = event.span;
        let Some(id) = event.schema else {
            raw += 1;
            let reason = events.raw_diagnostic(&lines[0]);
            reasons
                .entry(reason.code())
                .or_default()
                .record(span, || match reason {
                    RawReason::Schema(
                        ModelError::MissingRequired(name) | ModelError::TypeMismatch(name),
                    ) => field(&name),
                    _ => json!({}),
                });
            continue;
        };
        schemas[id] += 1;
        if let Some(from) = previous.replace(id)
            && from != id
        {
            transitions.record(span, || json!({"from": from, "to": id}));
        }
        with_extra += u64::from(!event.extra.is_empty());
        for (key, _) in &event.extra {
            extras.record_field(span, id, key);
        }
        for (index, (def, value)) in structure.schemas[id]
            .fields
            .iter()
            .zip(&event.values)
            .enumerate()
        {
            if def.optional && value.is_none() {
                omissions[id][index] += 1;
                omitted.record_field(span, id, &def.name);
            }
        }
    }
    progress.done();
    let fitted = total - raw - with_extra;
    let fits = total > 0 && fitted == total;
    let reasons: BTreeMap<_, _> = reasons
        .into_iter()
        .map(|(code, findings)| (code, findings.json()))
        .collect();
    let mut omitted = omitted.json();
    let mut by_field = Vec::new();
    for (schema, counts) in omissions.into_iter().enumerate() {
        for (field, count) in counts.into_iter().enumerate() {
            if count > 0 {
                by_field.push(json!({"schema": schema, "field_index": field, "count": count}));
            }
        }
    }
    omitted["by_field"] = Value::Array(by_field);
    let report = json!({
        "version": 1,
        "fits": fits,
        "fit": (total > 0).then(|| fitted as f64 / total as f64),
        "events": total,
        "structured": total - raw,
        "raw": raw,
        "with_extra": with_extra,
        "schema_counts": schemas,
        "raw_reasons": reasons,
        "extra_keys": extras.json(),
        "optional_omissions": omitted,
        "transitions": transitions.json(),
    });
    writeln!(io::stdout().lock(), "{report}")?;
    Ok(fits)
}

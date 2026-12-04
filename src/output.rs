//! JSON output: one event per line (JSON Lines) and the schema as one JSON document.
//!
//! Event lines are self-contained: field values are keyed by name, so a consumer needs the
//! schema only for types, confidences and template texts. `template` (when the format has a
//! message) indexes the schema's `templates`.
//!
//! ```text
//! {"line":1,"offset":0,"len":7,"schema":0,"fields":{"a":1,"b":"x"},"template":3}
//! {"line":2,"offset":8,"len":9,"raw":"free text"}
//! {"line":3,"offset":18,"len":2,"raw_hex":"fffe"}
//! ```
//!
//! `extra` holds values whose keys the schema does not know (#91), e.g. a rare field that did
//! not occur in the discovery sample, verbatim and without type: a schema never changes while
//! streaming. Only formats that name their fields in every line have it (JSON, XML, logfmt,
//! CEF/LEEF, MySQL slow-query logs). A line without a required field or with a value of the wrong type stays raw.
//!
//! `normalized` holds normalized forms of field values where they are understood, keyed like
//! `fields` (#14): timestamps as `{"value": ISO 8601, "status": "complete" | "partial" |
//! "supplemented"}` (see [`crate::time`]); a partial value contains only what the original has, a
//! supplemented one names what completed it in `"from"`: `"file_mtime"` (year), `"option"`
//! (declared zone), or the name of the time field that follows a date-only field (#167). Levels
//! as one of
//! `trace`, `debug`, `info`, `notice`, `warning`, `error`, `critical`, `alert`, `emergency` (#15).
//!
//! `pairs` holds `key=value` pairs found in the message (#18, see
//! [`crate::format::logfmt::pairs`]); the message itself stays verbatim. A repeated key keeps
//! its last value.
//!
//! `params` (only with `parse --params`, #87) holds the parameter values of the message in its
//! *final* template, in template order: `{"value", "offset", "len"}` with byte offsets into the
//! message field's value. `value` is the original text (a compound timestamp keeps its inner
//! whitespace); for `key=<*>` it is the part after `=`, for a parameter in punctuation
//! (`[<*>]`) the part inside. Missing when the message does not have its template's shape.
//!
//! A schema template lists per parameter its type (`params`) and a name from its context
//! (`names`, #136): the word directly before it, verbatim (`port <*>` → `port`, `uid=<*>` →
//! `uid`), or `null` when there is none, it is a filler word or the name repeats.
//!
//! Raw events carry the original line: as `raw` text, or as `raw_hex` when it is not valid
//! UTF-8. When no schema was detected at all, raw lines have a `template` (and `params`, with
//! offsets into `raw`) of their whole text (#96); that claims no fields. `truncated: true` marks a line over the analysis limit; `raw` then holds only its
//! prefix and `offset`/`len` locate the whole line in the source. For a multiline event (e.g. a
//! message with its stack trace) `offset`/`len` cover all its lines and `continuation` holds the
//! text of the lines after the first, without line endings:
//!
//! ```text
//! {"line":4,"offset":30,"len":52,"schema":0,"fields":{…},"template":1,"continuation":["\tat a.B.c(B.java:1)"]}
//! ```
//!
//! A pretty-printed JSON record, XML element or MySQL slow-query record is one event spanning
//! its source lines. Its fields hold the content. Lines outside records, such as a JSON array
//! delimiter, an XML declaration or a MySQL startup banner, remain raw.
//! MySQL reports `query_time` and `lock_time` in seconds and `timestamp_unix` as epoch seconds.
//! The `query` field includes any preceding `USE` statement and can span several lines.
//!
//! JSON integer literals outside the signed 64-bit range are emitted as decimal strings.
//! This also applies inside nested objects and arrays.
//!
//! Events from `tail --follow-name` have a zero-based `generation` field. A rotation
//! or observed truncation starts a new generation with its own line numbers and byte offsets.

//!
//! # Contract (#97)
//!
//! Events and the schema document form one contract with one version, the schema's
//! `"version"` ([`CONTRACT_VERSION`]). Event lines carry no version of their own; a consumer that
//! needs it reads the schema written with `parse --schema`.
//!
//! - **Compatible changes** keep the version: new optional keys in events or the schema (as
//!   `params`, #87), new formats, types or meanings. Consumers ignore keys they do not know.
//! - **Incompatible changes** raise it: removed or renamed keys, a changed meaning of a key.
//!   Reading a profile of another version fails with a message naming both versions.
//! - **Ids** (`schema`, `template`) index the schema document of the same run, nothing else.
//!   Across runs, templates are identified by `fingerprint` (text and parameter types) or
//!   `structure_fingerprint` (text only, #88: the same template whose parameters were typed
//!   differently in another file). Equal fingerprints mean equal templates; different
//!   templates almost surely differ (64-bit FNV-1a, no guarantee against collisions).
//! - **Completion:** templates are final only after the last event, so the schema is written
//!   after the event stream. If a run is interrupted (error, closed stdout, Ctrl-C), no schema is
//!   written; events already written stay valid, but their template ids cannot be resolved.
//! - **Raw events** keep the original bytes as described above; nothing is dropped.

use std::io::{self, Write};

use serde_json::{Map, Value as J, json};

use crate::drain::{self, Drain};
use crate::format::logfmt;
use crate::lines::RawLine;
use crate::model::{
    Confidence, DataType, Event, FieldDef, FieldSource, Format, ParserSpec, Structure,
    TemplateToken, TextBoundary, TokenKind, Value,
};
use crate::{time, tokens};

/// Version of the output contract: schema document, profile (#49) and event lines (#97).
/// Reading a profile rejects other versions.
pub const CONTRACT_VERSION: u64 = 1;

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

/// One event as a JSON object; `lines` are the event's lines (first line, then continuation).
pub fn event(structure: &Structure, lines: &[RawLine], event: &Event) -> J {
    event_with(structure, lines, event, None)
}

/// [`event`] with `params` (#87): the parameter values of the message in its template of
/// `miner`, which must be the miner of a finished run over the same input.
pub fn event_with(
    structure: &Structure,
    lines: &[RawLine],
    event: &Event,
    miner: Option<&Drain>,
) -> J {
    let ctx = timestamp_context(structure);
    event_with_context(structure, lines, event, miner, &ctx)
}

fn timestamp_context(structure: &Structure) -> time::Context {
    time::Context::new(
        structure.source.modified,
        structure.source.time_zone.as_deref(),
    )
}

fn event_with_context(
    structure: &Structure,
    lines: &[RawLine],
    event: &Event,
    miner: Option<&Drain>,
    ctx: &time::Context,
) -> J {
    let line = &lines[0];
    let mut out = Map::new();
    out.insert("line".into(), json!(event.span.line));
    out.insert("offset".into(), json!(event.span.offset));
    out.insert("len".into(), json!(event.span.len));
    if let Some(generation) = line.generation() {
        out.insert("generation".into(), json!(generation));
    }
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
            if !event.extra.is_empty() {
                let extra = event.extra.iter().map(|(k, v)| (k.clone(), value(v)));
                out.insert("extra".into(), extra.collect());
            }
            let message = structure.schemas[id]
                .message
                .and_then(|i| event.values[i].as_ref());
            if let Some(Value::Str(m)) = message {
                let pairs: Map<String, J> = logfmt::pairs(m)
                    .into_iter()
                    .map(|(k, v)| (k, J::String(v)))
                    .collect();
                if !pairs.is_empty() {
                    out.insert("pairs".into(), J::Object(pairs));
                }
            }
            let normalized = normalized(fields, &event.values, ctx);
            if !normalized.is_empty() {
                out.insert("normalized".into(), J::Object(normalized));
            }
            if let Some(t) = event.template {
                out.insert("template".into(), json!(t));
                if let (Some(miner), Some(Value::Str(m))) = (miner, message) {
                    params(&mut out, miner, t, m);
                }
            }
            if lines.len() > 1 {
                // Continuation lines are valid UTF-8 by construction (#8); hex keeps it lossless
                // should that ever change.
                let text = |l: &RawLine| {
                    l.text()
                        .map_or_else(|| json!({"hex": hex(&l.bytes)}), |t| json!(t))
                };
                out.insert("continuation".into(), lines[1..].iter().map(text).collect());
            }
        }
        None => {
            match line.text() {
                Some(text) => out.insert("raw".into(), json!(text)),
                None => out.insert("raw_hex".into(), J::String(hex(&line.bytes))),
            };
            if let Some(t) = event.template {
                out.insert("template".into(), json!(t));
                if let (Some(miner), Some(text)) = (miner, line.text()) {
                    params(&mut out, miner, t, text);
                }
            }
            if line.truncated() {
                out.insert("truncated".into(), J::Bool(true));
            }
        }
    }
    J::Object(out)
}

/// Parameter values of `text` in template `t` (#87), if it has the template's shape.
fn params(out: &mut Map<String, J>, miner: &Drain, t: usize, text: &str) {
    if let Some(ranges) = miner.params(t, text) {
        let params = ranges
            .into_iter()
            .map(|r| json!({"value": &text[r.clone()], "offset": r.start, "len": r.len()}))
            .collect();
        out.insert("params".into(), J::Array(params));
    }
}

/// Normalized forms of top-level field values (#14); the original values stay in `fields`.
fn normalized(
    fields: &[FieldDef],
    values: &[Option<Value>],
    ctx: &time::Context,
) -> Map<String, J> {
    let mut out = Map::new();
    let text = |i: usize| match (fields.get(i), values.get(i)) {
        (Some(f), Some(Some(Value::Str(s)))) if f.data_type == DataType::Timestamp => Some(s),
        _ => None,
    };
    for (i, (f, v)) in fields.iter().zip(values).enumerate() {
        let Some(Value::Str(s)) = v else { continue };
        if f.data_type == DataType::Timestamp
            && let Some(mut n) = time::normalize_with(s, ctx)
        {
            // A date column followed by a time column (W3C `date time`, #167): the date's
            // normalized value is completed by the time.
            let time_only =
                |t: &str| time::normalize(t).is_some_and(|n| n.value.get(2..3) == Some(":"));
            let mut from: Vec<&str> = Vec::new();
            if !n.value.contains(':')
                && let Some(t) = text(i + 1).filter(|t| time_only(t))
                && let Some(joined) = time::normalize_with(&format!("{s} {t}"), ctx)
            {
                from.push(&fields[i + 1].name);
                n = joined;
            }
            from.extend(&n.supplemented);
            let status = match (n.complete && from.is_empty(), from.is_empty()) {
                (true, _) => "complete",
                (false, true) => "partial",
                (false, false) => "supplemented",
            };
            let mut v = json!({"value": n.value, "status": status});
            if !from.is_empty() {
                v["from"] = json!(from);
            }
            out.insert(f.name.clone(), v);
        }
        if f.data_type == DataType::Level
            && let Some(level) = tokens::column_level(s.trim())
        {
            out.insert(f.name.clone(), json!(level));
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(char::from(DIGITS[usize::from(byte >> 4)]));
        encoded.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    encoded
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
    events: impl Iterator<Item = io::Result<(Vec<RawLine>, Event)>>,
    miner: Option<&Drain>,
) -> io::Result<Counts> {
    let mut counts = Counts::default();
    let ctx = timestamp_context(structure);
    for item in events {
        let (lines, e) = item?;
        match e.schema {
            Some(_) => counts.structured += 1,
            None => counts.raw += 1,
        }
        serde_json::to_writer(
            &mut *out,
            &event_with_context(structure, &lines, &e, miner, &ctx),
        )?;
        out.write_all(b"\n")?;
    }
    Ok(counts)
}

pub fn format_name(format: Format) -> &'static str {
    match format {
        Format::JsonLines => "jsonl",
        Format::Xml => "xml",
        Format::Logfmt => "logfmt",
        Format::Csv => "csv",
        Format::Syslog3164 => "syslog3164",
        Format::Syslog5424 => "syslog5424",
        Format::AccessLog => "access",
        Format::Cef => "cef",
        Format::Leef => "leef",
        Format::MysqlSlow => "mysql_slow",
        Format::Text => "text",
    }
}

/// Lower-case type name; `object` and `array` show their content in [`data_type`].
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

pub fn token_kind_name(kind: TokenKind) -> &'static str {
    match kind {
        TokenKind::Word => "word",
        TokenKind::Bracket => "bracket",
        TokenKind::Angle => "angle",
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

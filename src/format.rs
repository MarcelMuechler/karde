//! Format parsers behind one interface, plus what all of them share: inferring a [`Schema`] from
//! parsed records and turning records into [`Event`]s.
//!
//! A parser only splits a line into named values ([`Record`]). Field definitions, types and
//! optionality are derived here, the same way for every format.

pub mod access;
pub mod cef;
pub mod csv;
mod event;
pub mod json;
pub mod logfmt;
pub mod mysql_slow;
pub mod syslog;
pub mod xml;

use std::collections::HashMap;
use std::mem::{Discriminant, discriminant};

pub(crate) use event::{FieldIndex, fit, to_event_with_index};
pub use event::{correct, to_event};

use crate::model::{
    Confidence, DataType, FieldDef, Format, ParserSpec, Schema, Semantic, Span, Validation, Value,
};
use crate::{text, tokens};

/// Named values of one line, in line order. A key may repeat; the last value wins.
pub type Record = Vec<(String, Value)>;

/// A text format whose lines can be split into named values.
pub trait FormatParser {
    fn format(&self) -> Format;

    /// Name of the record key holding the free-text message, if the format has one.
    fn message_field(&self) -> Option<&str> {
        None
    }

    /// Splits one line. `None`: the line is not in this format, including when it misses the
    /// format's minimum requirements.
    fn parse(&self, line: &str) -> Option<Record>;

    /// Declarative description, from which [`parser`] builds the same parser again.
    fn spec(&self) -> ParserSpec {
        ParserSpec::Fixed
    }
}

/// The parser a [`ParserSpec`] describes. `None` if the spec does not fit the format or is
/// inconsistent.
pub fn parser(format: Format, spec: &ParserSpec) -> Option<Box<dyn FormatParser>> {
    match (format, spec) {
        (Format::Text, ParserSpec::Text { .. }) => {
            Some(Box::new(text::TextParser::from_spec(spec)?))
        }
        (Format::Csv, ParserSpec::Csv { .. }) => Some(Box::new(csv::Csv::from_spec(spec)?)),
        (_, ParserSpec::Fixed) => PARSERS
            .iter()
            .find(|p| p.format() == format)
            .map(|&p| Box::new(p) as Box<dyn FormatParser>),
        _ => None,
    }
}

/// Share of text values that must agree on a specific type (e.g. `Ipv4`); below it the field is
/// just `String`.
// ponytail: fixed threshold; calibration belongs to #63.
const TEXT_MAJORITY: f32 = 0.9;

/// All format parsers, in the order [`detect`] tries them.
pub const PARSERS: &[&dyn FormatParser] = &[
    &json::JsonLines,
    &xml::Xml,
    &logfmt::Logfmt,
    &mysql_slow::MysqlSlow,
    // Before syslog: on a tie the more specific format wins (see `refines`).
    &cef::Cef,
    &cef::Leef,
    &syslog::Syslog5424,
    &syslog::Syslog3164,
    &access::AccessLog,
];

/// Minimum share of non-blank sample lines a format must parse.
// ponytail: fixed thresholds; calibration belongs to #63.
pub(crate) const MIN_SCORE: f32 = 0.9;
/// Minimum lead of the best format over the runner-up.
const MIN_MARGIN: f32 = 0.1;

/// Detected format of a sample.
pub struct Detection {
    pub parser: Box<dyn FormatParser>,
    /// Share of non-blank sample lines the parser accepted.
    pub confidence: Confidence,
}

impl<T: FormatParser + ?Sized> FormatParser for &T {
    fn format(&self) -> Format {
        (**self).format()
    }
    fn message_field(&self) -> Option<&str> {
        (**self).message_field()
    }
    fn parse(&self, line: &str) -> Option<Record> {
        (**self).parse(line)
    }
    fn spec(&self) -> ParserSpec {
        (**self).spec()
    }
}

/// Share of non-blank lines the parser accepts.
fn score(parser: &dyn FormatParser, lines: &[&str]) -> f32 {
    let parsed = lines.iter().filter(|l| parser.parse(l).is_some()).count();
    parsed as f32 / lines.len() as f32
}

/// `a` is carried inside `b`: CEF/LEEF events are syslog messages, so syslog parses the same
/// lines with the event as message. Such a runner-up is no competitor.
fn refines(a: Format, b: Format) -> bool {
    matches!(
        (a, b),
        (
            Format::Cef | Format::Leef,
            Format::Syslog3164 | Format::Syslog5424
        )
    )
}

/// Picks the format by content, never by file name. Blank lines are ignored.
///
/// The known formats ([`PARSERS`]) are tried first. If none is convincing, because the best
/// score is too low or the runner-up too close, the header structure of an unknown text log is
/// discovered ([`text::TextParser`], #7). `None`: nothing convincing, all lines stay raw.
pub fn detect(sample: &[&str]) -> Option<Detection> {
    detect_explained(sample).0
}

/// [`detect`] plus the score of every format tried, best first (#48). The text format appears
/// only if it was tried and a header structure was found.
pub fn detect_explained(sample: &[&str]) -> (Option<Detection>, Vec<(Format, f32)>) {
    let lines: Vec<&str> = sample
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return (None, Vec::new());
    }
    let mut scores: Vec<(Box<dyn FormatParser>, f32)> = PARSERS
        .iter()
        .map(|&p| (Box::new(p) as Box<dyn FormatParser>, score(p, &lines)))
        .collect();
    if let Some(csv) = csv::Csv::discover(&lines) {
        // The header row is no record.
        let s = score(&csv, &csv.records(&lines));
        scores.push((Box::new(csv), s));
    }
    scores.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut tried: Vec<(Format, f32)> = scores.iter().map(|(p, s)| (p.format(), *s)).collect();
    let best_format = scores[0].0.format();
    let runner_up = scores[1..]
        .iter()
        .find(|(p, _)| !refines(best_format, p.format()))
        .map_or(0.0, |s| s.1);
    let (parser, best) = scores.swap_remove(0);
    let (parser, best): (Box<dyn FormatParser>, f32) =
        if best - runner_up >= MIN_MARGIN && best >= MIN_SCORE {
            (parser, best)
        } else {
            let Some(text) = text::TextParser::discover(&lines) else {
                return (None, tried);
            };
            let s = score(&text, &lines);
            tried.insert(0, (Format::Text, s));
            (Box::new(text), s)
        };
    let detection = (best >= MIN_SCORE).then(|| Detection {
        parser,
        confidence: Confidence::new(best).unwrap(),
    });
    (detection, tried)
}

/// Most schemas per source (#62).
pub(crate) const MAX_SCHEMAS: usize = 4;
/// Fewest lines of one layout a further text or logfmt schema is derived from (#62). Formats
/// whose syntax defines the fields (JSON, syslog, CEF, …) need no minimum.
// ponytail: fixed; calibration belongs to #63.
const MIN_GROUP: usize = 3;
/// Leading tokens whose shapes form a layout.
const SIGNATURE_TOKENS: usize = 2;

/// Layout of a line for grouping a mixed file: the known format that parses it, else the shapes
/// of its first tokens.
#[derive(PartialEq)]
enum Layout {
    Format(Format),
    Text(Vec<text::Shape>),
}

fn layout(line: &str) -> Layout {
    match PARSERS.iter().find(|p| p.parse(line).is_some()) {
        Some(p) => Layout::Format(p.format()),
        None => Layout::Text(text::signature(line, SIGNATURE_TOKENS)),
    }
}

/// A text header found in lines selected for beginning alike is consistent by construction
/// (#153): it needs a timestamp or level column, or a bracket at the start, on most lines
/// of `rest` it would claim, not only on the ones selected. The syntax of the other formats is
/// evidence itself.
fn has_evidence(d: &Detection, rest: &[&str]) -> bool {
    if d.parser.format() != Format::Text {
        return true;
    }
    let claimed: Vec<(&str, Record)> = rest
        .iter()
        .filter_map(|l| Some((*l, d.parser.parse(l)?)))
        .collect();
    let half = claimed.len().div_ceil(2).max(1);
    let typed = |v: &Value| match v {
        Value::Str(s) => matches!(tokens::classify(s), DataType::Timestamp | DataType::Level),
        _ => false,
    };
    let mut columns: HashMap<&str, usize> = HashMap::new();
    for (key, value) in claimed.iter().flat_map(|(_, r)| r) {
        *columns.entry(key).or_default() += usize::from(typed(value));
    }
    // A bracket without a message behind it is a section (`[package]`), not a header.
    let message = |r: &Record| {
        r.iter()
            .any(|(k, v)| k == "message" && !matches!(v, Value::Str(s) if s.trim().is_empty()))
    };
    let brackets = claimed
        .iter()
        .filter(|(l, r)| l.starts_with('[') && message(r))
        .count();
    brackets >= half || columns.values().any(|&n| n >= half)
}

/// All formats of a sample (#62): [`detect_explained`] on the whole sample, then the lines no
/// schema parses are grouped by [`layout`] and each group, largest first, is detected on its
/// own with the same thresholds; a text schema also needs evidence besides the shape the group
/// was selected by ([`has_evidence`], #153). A file in one format gets one
/// schema as before. The flag tells whether the schemas come from groups only, because no format
/// fits the whole sample (#336).
pub fn detect_all(sample: &[&str]) -> (Vec<Detection>, Vec<(Format, f32)>, bool) {
    let (first, scores) = detect_explained(sample);
    let whole = first.is_some();
    let mut found: Vec<Detection> = first.into_iter().collect();
    let parsed = |found: &[Detection], l: &str| found.iter().any(|d| d.parser.parse(l).is_some());
    let rest = |found: &[Detection]| -> Vec<&str> {
        let unparsed = |l: &&str| !l.trim().is_empty() && !parsed(found, l);
        sample.iter().copied().filter(unparsed).collect()
    };
    let mut groups: Vec<(Layout, Vec<&str>)> = Vec::new();
    for &line in sample {
        if line.trim().is_empty() || parsed(&found, line) {
            continue;
        }
        let key = layout(line);
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, g)) => g.push(line),
            None => groups.push((key, vec![line])),
        }
    }
    groups.sort_by_key(|(_, g)| std::cmp::Reverse(g.len()));
    for (key, group) in groups {
        if found.len() >= MAX_SCHEMAS {
            break;
        }
        let min = match key {
            Layout::Format(f) if f != Format::Logfmt => 1,
            _ => MIN_GROUP,
        };
        // A schema of an earlier group may already parse some of these lines.
        let group: Vec<&str> = group.into_iter().filter(|l| !parsed(&found, l)).collect();
        if group.len() >= min
            && let Some(d) = detect(&group)
            && has_evidence(&d, &rest(&found))
        {
            found.push(d);
        }
    }
    let mixed = !whole && !found.is_empty();
    (found, scores, mixed)
}

/// Why a field has its type (#48): how often it occurs in the sample, values that fit the
/// type and values that do not.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldEvidence {
    pub name: String,
    /// Sample records with the field.
    pub present: usize,
    pub records: usize,
    pub examples: Vec<String>,
    pub counter_examples: Vec<String>,
}

/// Evidence per field of a schema from the sample records it was inferred from.
pub fn evidence(schema: &Schema, records: &[Record]) -> Vec<FieldEvidence> {
    const SHOWN: usize = 3;
    let records: Vec<HashMap<&str, &Value>> = records
        .iter()
        .map(|r| r.iter().map(|(k, v)| (k.as_str(), v)).collect())
        .collect();
    schema
        .fields
        .iter()
        .map(|f| {
            let mut e = FieldEvidence {
                name: f.name.clone(),
                present: 0,
                records: records.len(),
                examples: Vec::new(),
                counter_examples: Vec::new(),
            };
            for r in &records {
                let Some(&v) = r.get(f.name.as_str()) else {
                    continue;
                };
                e.present += 1;
                let text = match v {
                    Value::Str(s) => s.clone(),
                    Value::Null => continue,
                    Value::Bool(b) => b.to_string(),
                    Value::Int(i) => i.to_string(),
                    Value::Float(x) => x.to_string(),
                    Value::Array(_) => "[…]".into(),
                    Value::Object(_) => "{…}".into(),
                };
                let list = match fits(&f.data_type, v) {
                    true => &mut e.examples,
                    false => &mut e.counter_examples,
                };
                if list.len() < SHOWN && !list.contains(&text) {
                    list.push(text);
                }
            }
            e
        })
        .collect()
}

/// Upper bound of consecutive lines per block when splitting a sample for [`validate`].
const HOLDOUT_BLOCK: usize = 50;

/// Checks the schema of a sample on lines it was not derived from, and lowers its confidences
/// accordingly (#59).
///
/// The sample is split into alternating blocks of consecutive lines (at most
/// [`HOLDOUT_BLOCK`], at least 1, about 10 blocks per half), so both halves cover all sampled
/// regions while neighbouring lines, which are alike, stay in the same half. Format parser and
/// schema are derived again on one half (a parser of the same format, without the detection
/// thresholds, which would make small halves fail by chance), the other half is measured:
///
/// - [`Schema::confidence`] is at most the share of validation lines that fit;
/// - a field's [`FieldDef::type_confidence`] is at most the share of its validation values that
///   fit its type. Text formats name fields by position, so this needs the same field names in
///   both schemas.
///
/// The schema is not discarded on a bad fit: it was derived from the whole sample, and every
/// line that does not fit it becomes a raw event anyway.
pub fn validate(sample: &[&str], schema: &mut Schema) {
    // Columns named by a directive (#162) are read, not derived: only the records are checked.
    let directive = match &schema.parser {
        ParserSpec::Csv {
            header: Some(h), ..
        } if csv::directive(h).is_some() => csv::Csv::from_spec(&schema.parser),
        _ => None,
    };
    let lines: Vec<&str> = sample
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty() && (directive.is_none() || !l.starts_with('#')))
        .collect();
    let block = (lines.len() / 20).clamp(1, HOLDOUT_BLOCK);
    let (mut derive, mut check) = (Vec::new(), Vec::new());
    for (i, line) in lines.iter().enumerate() {
        match (i / block) % 2 {
            0 => derive.push(*line),
            _ => check.push(*line),
        }
    }
    if check.is_empty() {
        return;
    }
    let mut fitting = 0;
    let mut types: HashMap<String, (usize, usize)> = HashMap::new();
    let parser = match directive {
        Some(csv) => Some(Box::new(csv) as Box<dyn FormatParser>),
        None => rederive(schema.format, &derive),
    };
    if let Some(parser) = parser {
        let records: Vec<Record> = derive.iter().filter_map(|l| parser.parse(l)).collect();
        let half = infer_schema(schema.format, Confidence::CERTAIN, &records);
        let names = |s: &Schema| s.fields.iter().map(|f| f.name.clone()).collect::<Vec<_>>();
        let fields: HashMap<&str, &FieldDef> =
            half.fields.iter().map(|f| (f.name.as_str(), f)).collect();
        let by_name = schema.format != Format::Text || names(&half) == names(schema);
        for line in &check {
            let Some(record) = parser.parse(line) else {
                continue;
            };
            for (key, value) in last_wins(&record) {
                let field = fields.get(key.as_str());
                if let (true, Some(field), false) = (by_name, field, *value == Value::Null) {
                    let (fit, all) = types.entry(key.clone()).or_default();
                    *fit += usize::from(fits(&field.data_type, value));
                    *all += 1;
                }
            }
            let span = Span {
                offset: 0,
                len: 0,
                line: 0,
            };
            let event = to_event(&half, 0, Some(record), span);
            fitting += usize::from(event.schema.is_some() && event.extra.is_empty());
        }
    }
    let share = |fit: usize, all: usize| Confidence::new(fit as f32 / all as f32).unwrap();
    let fit = share(fitting, check.len());
    schema.confidence = schema.confidence.min(fit);
    schema.validation = Some(Validation {
        lines: check.len(),
        fit,
    });
    for field in &mut schema.fields {
        if let Some(&(fit, all)) = types.get(&field.name) {
            field.type_confidence = field.type_confidence.min(share(fit, all));
        }
    }
}

/// A parser for `format` discovered from `lines` alone.
fn rederive(format: Format, lines: &[&str]) -> Option<Box<dyn FormatParser>> {
    match format {
        Format::Text => Some(Box::new(text::TextParser::discover(lines)?)),
        Format::Csv => Some(Box::new(csv::Csv::discover(lines)?)),
        _ => parser(format, &ParserSpec::Fixed),
    }
}

/// Whether a non-null value fits a derived type, on the top level.
fn fits(ty: &DataType, value: &Value) -> bool {
    let kind = kind(value);
    match ty {
        DataType::Mixed => true,
        DataType::String => matches!(value, Value::Str(_)),
        DataType::Float => matches!(kind, DataType::Float | DataType::Int),
        DataType::Level => matches!(value, Value::Str(s) if tokens::column_level(s).is_some()),
        ty => discriminant(ty) == discriminant(&kind),
    }
}

/// Schema from the records of a sample; `confidence` comes from format detection. Fields keep
/// the order they have in the records. The message field is set by the caller from
/// [`FormatParser::message_field`].
pub fn infer_schema(format: Format, confidence: Confidence, records: &[Record]) -> Schema {
    let records: Vec<&[(String, Value)]> = records.iter().map(Vec::as_slice).collect();
    let mut fields = infer_fields(&records);
    if format == Format::Text {
        ignore_displaced(&mut fields, &records);
    }
    mark(&mut fields, &DataType::Timestamp, "timestamp");
    mark(&mut fields, &DataType::Level, "level");
    Schema {
        format,
        fields,
        message: None,
        confidence,
        validation: None,
        parser: ParserSpec::Fixed,
    }
}

/// Marks a text header's `<n>` column right before the level as the thread (#341), as Veeam
/// writes it. Only a meaning: the name stays neutral, and a bare number column (a pid in
/// OpenStack's `2931 INFO`) is not marked.
pub fn mark_thread(schema: &mut Schema) {
    let ParserSpec::Text { columns, .. } = &schema.parser else {
        return;
    };
    let mut slot = 0;
    let mut angle = None;
    for c in columns {
        slot += c.extras_before;
        if c.token == crate::model::TokenKind::Angle && c.value == DataType::Int {
            angle = Some(format!("field_{}", slot + 1));
        }
        slot += 1 + usize::from(c.split);
    }
    let Some(name) = angle else { return };
    let Some(i) = schema.fields.iter().position(|f| f.name == name) else {
        return;
    };
    let level_next = schema
        .fields
        .get(i + 1)
        .is_some_and(|f| f.data_type == DataType::Level);
    let field = &mut schema.fields[i];
    if level_next && field.data_type == DataType::Int && field.semantic.is_none() {
        field.semantic = Some(Semantic {
            meaning: "thread".into(),
            confidence: Confidence::new(0.9).unwrap(),
        });
    }
}

/// Message field of a format without a declared one (#86): the top-level text field named
/// `message`, `msg` or `log` (any case, any namespace prefix) that every record has. Several such fields are
/// ambiguous, so none is chosen; a profile can still name one explicitly.
///
/// journald writes a message with control bytes as an array of bytes. A few of those among the
/// `records` do not hide the message field; such events simply get no template (#390).
pub fn message_by_name(fields: &[FieldDef], records: &[Record]) -> Option<usize> {
    let mostly_text = |name: &str| {
        let byte = |v: &Value| matches!(v, Value::Int(0..=255));
        let (mut text, mut bytes) = (0, 0);
        for (_, value) in records.iter().flatten().filter(|(k, _)| k == name) {
            match value {
                Value::Str(_) => text += 1,
                Value::Array(items) if items.iter().all(byte) => bytes += 1,
                _ => return false,
            }
        }
        text > 0 && text as f32 >= MIN_SCORE * (text + bytes) as f32
    };
    let mut candidates = fields.iter().enumerate().filter(|(_, f)| {
        // Without a namespace prefix: `log4j:message` (#137).
        let local = f.name.rsplit(':').next().unwrap_or(&f.name);
        ["message", "msg", "log"]
            .iter()
            .any(|n| local.eq_ignore_ascii_case(n))
            && (f.data_type == DataType::String
                || f.data_type == DataType::Mixed && mostly_text(&f.name))
            && !f.optional
    });
    match (candidates.next(), candidates.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

/// Marks the first unmarked top-level field of type `ty` with `meaning` (#135): the event time
/// or level, whatever the field is called. Competing fields of the same type halve the
/// confidence, the first is then only the likelier one.
/// Text columns are positional: where the first one is the time, a line with the time further
/// right has another layout of the same width, and its values must not decide the column types
/// (#391). It stays structured, verbatim; it only counts against the type confidence.
fn ignore_displaced(fields: &mut [FieldDef], records: &[&[(String, Value)]]) {
    let time = |(_, v): &(String, Value)| kind(v) == DataType::Timestamp;
    let displaced = |r: &[(String, Value)]| match r.split_last() {
        // The last entry is the message.
        Some((_, [first, rest @ ..])) => !time(first) && rest.iter().any(time),
        _ => false,
    };
    let kept: Vec<_> = records.iter().copied().filter(|r| !displaced(r)).collect();
    let timed = kept.iter().filter(|r| r.first().is_some_and(time)).count();
    if kept.len() == records.len() || timed * 2 <= records.len() {
        return;
    }
    for typed in infer_fields(&kept) {
        let Some(field) = fields.iter_mut().find(|f| f.name == typed.name) else {
            continue;
        };
        if field.data_type == typed.data_type {
            continue;
        }
        let values = records.iter().flat_map(|r| r.iter());
        let values: Vec<&Value> = values
            .filter(|(k, _)| *k == typed.name)
            .map(|(_, v)| v)
            .collect();
        let fit = values.iter().filter(|v| fits(&typed.data_type, v)).count();
        field.data_type = typed.data_type;
        field.type_confidence = Confidence::new(fit as f32 / values.len() as f32).unwrap();
    }
}

fn mark(fields: &mut [FieldDef], ty: &DataType, meaning: &str) {
    let mut candidates = fields
        .iter_mut()
        .filter(|f| f.data_type == *ty && f.semantic.is_none());
    let Some(first) = candidates.next() else {
        return;
    };
    let share = if candidates.next().is_some() {
        0.5
    } else {
        1.0
    };
    first.semantic = Some(Semantic {
        meaning: meaning.into(),
        confidence: Confidence::new(first.type_confidence.get() * share).unwrap(),
    });
}

/// From this many keys on, records are searched through a hash index (#150); below it a linear
/// search is faster.
const WIDE: usize = 64;

/// Entries of a record without the ones overridden by a later duplicate key.
fn last_wins(record: &[(String, Value)]) -> impl Iterator<Item = &(String, Value)> {
    let last: Option<HashMap<&str, usize>> = (record.len() >= WIDE).then(|| {
        let keys = record.iter().enumerate();
        keys.map(|(i, (k, _))| (k.as_str(), i)).collect()
    });
    record
        .iter()
        .enumerate()
        .filter(move |(i, (k, _))| match &last {
            Some(last) => last[k.as_str()] == *i,
            None => !record[i + 1..].iter().any(|(later, _)| later == k),
        })
        .map(|(_, e)| e)
}

fn infer_fields(records: &[&[(String, Value)]]) -> Vec<FieldDef> {
    // Field order as a linked list (`next`, 0 = before the first), so that wide records do not
    // shift it over and over (#150). Key `names[i]` is node `i + 1`.
    let mut next: Vec<usize> = vec![0];
    let mut names: Vec<&str> = Vec::new();
    let mut tail = 0;
    let mut seen: HashMap<&str, (usize, Vec<&Value>)> = HashMap::new();
    for record in records {
        // A key seen for the first time goes right after its predecessor in this record, so an
        // optional field keeps its place instead of moving to the end.
        // Without a predecessor it goes before the next known key, or to the end.
        let mut after: Option<usize> = None;
        for (i, (key, _)) in record.iter().enumerate() {
            let node = seen.get(key.as_str()).map(|s| s.0);
            let node = node.unwrap_or_else(|| {
                let before_next_known = || {
                    let known = record[i + 1..]
                        .iter()
                        .find_map(|(k, _)| seen.get(k.as_str()))?
                        .0;
                    next.iter().position(|&n| n == known)
                };
                let at = after.or_else(before_next_known).unwrap_or(tail);
                let node = next.len();
                next.push(next[at]);
                next[at] = node;
                if at == tail {
                    tail = node;
                }
                names.push(key);
                node
            });
            seen.entry(key).or_insert_with(|| (node, Vec::new()));
            after = Some(node);
        }
        for (key, value) in last_wins(record) {
            seen.get_mut(key.as_str()).unwrap().1.push(value);
        }
    }
    let order = std::iter::successors(Some(next[0]), |&n| Some(next[n]))
        .take_while(|&n| n != 0)
        .map(|n| names[n - 1]);
    order
        .map(|name| {
            let values = &seen[name].1;
            let (data_type, type_confidence) = infer_type(values);
            let semantic = correlation(name, &data_type);
            FieldDef {
                name: name.to_string(),
                data_type,
                optional: values.len() < records.len(),
                extraction: Confidence::CERTAIN,
                type_confidence,
                semantic,
                source: None,
            }
        })
        .collect()
}

/// Names of correlation IDs (#55), lower case without separators: `traceId`, `trace.id`,
/// `X-Request-ID` all match. Only the name counts: an ID-like value alone does not tell a
/// correlation ID from an event ID.
const CORRELATION_NAMES: [&str; 14] = [
    "traceid",
    "spanid",
    "requestid",
    "reqid",
    "xrequestid",
    "correlationid",
    "xcorrelationid",
    "corrid",
    "sessionid",
    "transactionid",
    "txnid",
    "txid",
    "operationid",
    "conversationid",
];

/// Marks a field as correlation ID by its name; the meaning only, correlating events is left to
/// consumers. Values must be scalar identifiers, not numbers with a fraction, flags or objects.
fn correlation(name: &str, ty: &DataType) -> Option<Semantic> {
    let key: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let id_like = matches!(
        ty,
        DataType::String | DataType::Int | DataType::Uuid | DataType::Hex
    );
    (id_like && CORRELATION_NAMES.contains(&key.as_str())).then(|| Semantic {
        meaning: "correlation_id".into(),
        confidence: Confidence::new(0.9).unwrap(),
    })
}

/// Type of one value; arrays and objects without their content yet.
fn kind(value: &Value) -> DataType {
    match value {
        Value::Null => unreachable!("nulls are filtered before"),
        Value::Bool(_) => DataType::Bool,
        Value::Int(_) => DataType::Int,
        Value::Float(_) => DataType::Float,
        Value::Str(s) => tokens::classify(s),
        Value::Array(_) => DataType::Array(Box::new(DataType::Mixed)),
        Value::Object(_) => DataType::Object(Vec::new()),
    }
}

/// Common type of a field's values. Nulls say nothing about the type.
fn infer_type(values: &[&Value]) -> (DataType, Confidence) {
    let values: Vec<&Value> = values
        .iter()
        .copied()
        .filter(|v| **v != Value::Null)
        .collect();
    if values.is_empty() {
        return (DataType::Mixed, Confidence::new(0.0).unwrap());
    }
    let mut kinds: Vec<DataType> = values.iter().map(|v| kind(v)).collect();
    if kinds.contains(&DataType::Float) {
        for k in kinds.iter_mut().filter(|k| **k == DataType::Int) {
            *k = DataType::Float;
        }
    }
    let mut counts: HashMap<Discriminant<DataType>, usize> = HashMap::new();
    for k in &kinds {
        *counts.entry(discriminant(k)).or_default() += 1;
    }
    let count = |k: &DataType| counts[&discriminant(k)];
    let top = kinds.iter().max_by_key(|k| count(k)).unwrap().clone();
    let share = count(&top) as f32 / kinds.len() as f32;
    let all_text = values.iter().all(|v| matches!(v, Value::Str(_)));
    // A column of `Info`/`Warning`/`Error` is a level, though each word alone is not (#334).
    let levels = values
        .iter()
        .filter(|v| matches!(v, Value::Str(s) if tokens::column_level(s).is_some()))
        .count();
    if all_text && top == DataType::String && levels as f32 / kinds.len() as f32 >= TEXT_MAJORITY {
        let share = levels as f32 / kinds.len() as f32;
        return (DataType::Level, Confidence::new(share).unwrap());
    }

    if share == 1.0 {
        let ty = match top {
            DataType::Array(_) => {
                let items: Vec<&Value> = values
                    .iter()
                    .flat_map(|v| match v {
                        Value::Array(items) => items.iter(),
                        _ => unreachable!(),
                    })
                    .collect();
                DataType::Array(Box::new(infer_type(&items).0))
            }
            DataType::Object(_) => {
                let objects: Vec<&[(String, Value)]> = values
                    .iter()
                    .map(|v| match v {
                        Value::Object(entries) => entries.as_slice(),
                        _ => unreachable!(),
                    })
                    .collect();
                DataType::Object(infer_fields(&objects))
            }
            ty => ty,
        };
        (ty, Confidence::CERTAIN)
    } else if all_text && share >= TEXT_MAJORITY {
        // Text fits every text type, so the minority still passes the schema check.
        (top, Confidence::new(share).unwrap())
    } else if all_text {
        (DataType::String, Confidence::CERTAIN)
    } else {
        (DataType::Mixed, Confidence::CERTAIN)
    }
}

#[cfg(test)]
mod tests;

//! Format parsers behind one interface, with shared schema inference and event conversion.
//!
//! A parser only splits a line into named values ([`Record`]). Field definitions, types and
//! optionality are derived here, the same way for every format.

pub mod access;
pub mod cef;
pub mod csv;
mod event;
mod fixed_width;
pub mod json;
pub mod logfmt;
pub mod mysql_slow;
mod schema;
pub mod syslog;
pub mod xml;

use std::collections::HashMap;

pub(crate) use event::{FieldIndex, fit, to_event_with_index};
pub use event::{correct, to_event};
pub use schema::{FieldEvidence, evidence, infer_schema, mark_thread, message_by_name, validate};

use crate::model::{Confidence, DataType, Format, ParserSpec, Value};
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
        (Format::FixedWidth, ParserSpec::FixedWidth { .. }) => {
            Some(Box::new(fixed_width::FixedWidth::from_spec(spec)?))
        }
        (Format::Csv, ParserSpec::Csv { .. }) => Some(Box::new(csv::Csv::from_spec(spec)?)),
        (_, ParserSpec::Fixed) => PARSERS
            .iter()
            .find(|p| p.format() == format)
            .map(|&p| Box::new(p) as Box<dyn FormatParser>),
        _ => None,
    }
}

/// All format parsers, in the order [`detect`] tries them.
pub const PARSERS: &[&dyn FormatParser] = &[
    &json::JsonLines,
    &json::JsonArray,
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
/// lines with the event as message. A numeric JSON array can resemble a CSV
/// row, but the JSON parser checks both delimiters and the full syntax.
fn refines(a: Format, b: Format) -> bool {
    matches!(
        (a, b),
        (
            Format::Cef | Format::Leef,
            Format::Syslog3164 | Format::Syslog5424
        ) | (Format::JsonArray, Format::Csv)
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
    // A damaged array may still have the expected comma count or bracket shape.
    // Keep these weaker interpretations out of the way of mixed detection (#482).
    let array_rows = scores
        .iter()
        .any(|(p, s)| p.format() == Format::JsonArray && *s > 0.5)
        && lines.iter().all(|l| l.trim_ascii_start().starts_with('['));
    if !array_rows && let Some(csv) = csv::Csv::discover(&lines) {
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
            if array_rows {
                return (None, tried);
            }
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

/// From this many keys on, records are searched through a hash index (#150); below it a linear
/// search is faster.
const WIDE: usize = 64;

#[cfg(test)]
mod tests;

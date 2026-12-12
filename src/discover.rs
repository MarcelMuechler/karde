//! The engine end to end: input → [`Structure`] from a sample, then events for every line.
//!
//! Multiline events: lines that do not parse are appended to the preceding structured event only
//! with positive evidence (#8). A block of such lines is merged as a whole if every line is
//! [`Evidence::Strong`] or [`Evidence::Weak`] and at least one is strong; otherwise every line of
//! the block becomes a raw event. The message stays the first line's; continuation lines are
//! covered by the event's span.

use std::io;

mod events;
mod follow;
mod parse_ahead;
mod reason;

pub use reason::RawReason;

pub use events::Events;
pub use follow::{follow, follow_by_name};

use crate::format::{self, Detection, FieldEvidence, FormatParser, Record, mysql_slow};
use crate::input::Input;
use crate::lines::{DEFAULT_MAX_LINE_LEN, Lines, RawLine};
use crate::model::{Confidence, Event, Format, ParserSpec, Schema, Span, Structure, Validation};
use crate::records::{self, Grouper, MAX_RECORD_BYTES, MAX_RECORD_LINES, Step, Syntax};
use crate::sample::Sampled;

// With fewer checks, even one outlier exceeds the entire 10% error allowance.
const MIN_TEXT_CHECKS: usize = 10;

/// Discovers the structure from a bounded sample, then streams all lines as [`Events`].
///
/// Without a detected format the structure has no schema and every event is raw; templates are
/// then mined from the whole lines (#96). Lines over the
/// analysis limit are always raw: parsing a cut-off prefix could produce wrong values.
/// Templates are mined while streaming; take them from [`Events::templates`] at the end.
pub fn discover(input: Input) -> io::Result<(Structure, Events)> {
    let sampled = Sampled::take(input)?;
    let (preview, detections, grouper) = analyze(&sampled);
    let structure = preview.structure;
    let parsers = detections
        .into_iter()
        .zip(structure.schemas.iter().cloned())
        .map(|(d, schema)| EventParser::new(d.parser, schema))
        .collect();
    let lines = Box::new(sampled.lines().map(|line| line.map(InputItem::Line)));
    let events = Events::new(
        parsers,
        lines,
        grouper,
        preview.explanation,
        preview.rejected_text,
    );
    Ok((structure, events))
}

/// A discovery sample without a full event scan or template mining.
pub struct Preview {
    pub structure: Structure,
    pub explanation: Explanation,
    pub rejected_text: Vec<Validation>,
    /// Physical lines in the sample, including excluded lines.
    pub lines: usize,
    /// Lines sampled outside the initial contiguous prefix.
    pub additional_lines: usize,
}

/// Infer candidate schemas only. Caps decompressed reads per region, so a line
/// crossing the byte limit can be absent even when full discovery would see it.
pub fn preview(input: Input) -> io::Result<Preview> {
    Ok(analyze(&Sampled::preview(input)?).0)
}

fn analyze(sampled: &Sampled) -> (Preview, Vec<Detection>, Option<Grouper>) {
    let lines: Vec<&str> = sampled.sample.iter().map(String::as_str).collect();
    // Pretty-printed JSON and XML (#182, #149): records instead of lines, if they are JSON or
    // XML records indeed (a syslog `<34>` line only looks like markup).
    let (_, mut grouper) = peek_group(sampled.head().iter(), |line| Some(*line), false);
    let records = grouper
        .map(|g| records::bounded_records(g, sampled.record_lines(), sampled.sample_ended()))
        .unwrap_or_default();
    let mut texts: Vec<&str> = records.iter().map(String::as_str).collect();
    let mut detections = grouper
        .and_then(|g| detect_group(g.syntax, &texts))
        .into_iter()
        .collect::<Vec<_>>();
    let mut scores = detections
        .iter()
        .map(|d| (d.parser.format(), d.confidence.get()))
        .collect();
    let mut mixed = false;
    if detections.is_empty() {
        grouper = None;
        // A declared CSV layout can include indented rows. Otherwise, leave possible
        // continuations out of detection unless the sample has no unindented records.
        let headers: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|t| evidence(t) == Evidence::None)
            .collect();
        texts = if headers.iter().any(|t| format::csv::directive(t).is_some()) {
            sampled.declared_csv_lines().collect()
        } else if !headers.iter().any(|t| !t.trim().is_empty()) {
            lines
        } else {
            headers
        };
        (detections, scores, mixed) = format::detect_all(&texts);
    }
    let mut explanation = Explanation {
        scores,
        fields: Vec::new(),
        excluded: sampled.excluded,
    };
    // Every line belongs to the first schema that parses it, as when streaming.
    let owner = |text: &str| {
        detections
            .iter()
            .enumerate()
            .find_map(|(id, d)| d.parser.parse(text).map(|record| (id, record)))
    };
    let mut schemas = Vec::new();
    let mut rejected = Vec::new();
    let mut rejected_text = Vec::new();
    for (i, d) in detections.iter().enumerate() {
        let spec = d.parser.spec();
        let declared;
        let candidates = if let ParserSpec::Csv {
            delimiter,
            names,
            header: Some(header),
        } = &spec
            && let Some(directive) = format::csv::directive(header)
        {
            declared = format::csv::declared_records(&texts, *delimiter, names, directive);
            &declared
        } else {
            &texts
        };
        let mut records: Vec<Record> = Vec::new();
        let mut check = Vec::new();
        // A mixed file excludes unclaimed lines: those measure coverage, not schema fit (#343).
        for &text in candidates {
            match owner(text) {
                Some((id, record)) if id == i => {
                    records.push(record);
                    check.push(text);
                }
                None if !mixed => check.push(text),
                _ => {}
            }
        }
        let schema = infer_schema(d, spec, &records, &check);
        // A text header has no fixed syntax to back it up if it cannot be
        // learned independently. Known formats can simply have new keys (#451).
        if schema.format == Format::Text
            && let Some(v) = schema.validation
            && v.lines >= MIN_TEXT_CHECKS
            && v.fit.get() < format::MIN_SCORE
        {
            rejected.push(i);
            rejected_text.push(v);
            continue;
        }
        if schemas.is_empty() {
            explanation.fields = format::evidence(&schema, &records);
        }
        schemas.push(schema);
    }
    // Keep ownership fixed during validation, then compact parser and schema IDs together.
    if rejected.first() == Some(&0) {
        mixed = !schemas.is_empty();
    }
    for i in rejected.into_iter().rev() {
        detections.remove(i);
    }
    if let [primary] = schemas.as_slice() {
        let layouts = format::csv::additional_w3c_layouts(
            sampled.head(),
            &primary.parser,
            format::MAX_SCHEMAS - 1,
        );
        for (csv, confidence, rows) in layouts {
            let records: Vec<_> = rows.iter().filter_map(|text| csv.parse(text)).collect();
            let d = Detection {
                parser: Box::new(csv),
                confidence,
            };
            schemas.push(infer_schema(&d, d.parser.spec(), &records, &rows));
            detections.push(d);
        }
    }
    let structure = Structure {
        source: sampled.source.clone(),
        schemas,
        templates: Vec::new(),
        mixed,
    };
    let lines = sampled.sample.len() + sampled.excluded;
    let preview = Preview {
        structure,
        explanation,
        rejected_text,
        lines,
        additional_lines: lines - sampled.head().len(),
    };
    (preview, detections, grouper)
}

fn infer_schema(d: &Detection, spec: ParserSpec, records: &[Record], check: &[&str]) -> Schema {
    let mut schema = format::infer_schema(d.parser.format(), d.confidence, records);
    schema.parser = spec;
    format::mark_thread(&mut schema);
    format::validate(check, &mut schema);
    schema.message = match d.parser.message_field() {
        Some(m) => schema.fields.iter().position(|f| f.name == m),
        None => format::message_by_name(&schema.fields, records),
    };
    schema
}

/// Why the structure is what it is (#48): scores of the formats tried on the sample, best
/// first, and per field its evidence. Empty when parsing with a profile.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Explanation {
    pub scores: Vec<(Format, f32)>,
    pub fields: Vec<FieldEvidence>,
    /// Sample lines left out of the analysis (#79): invalid in the encoding or over the
    /// analysis limit. They become raw events.
    pub excluded: usize,
}

/// Parses the input with a known schema (a profile, #13) instead of discovering one: no
/// sampling, no format detection. Lines that do not fit become raw events as usual.
pub fn with_schema(input: Input, schema: Schema) -> io::Result<(Structure, Events)> {
    with_schemas(input, vec![schema])
}

/// [`with_schema`] for a profile of several schemas (#62); a line gets the first that fits.
pub fn with_schemas(input: Input, schemas: Vec<Schema>) -> io::Result<(Structure, Events)> {
    profile_events(input, schemas, Grouping::Detect)
}

enum Grouping {
    Detect,
    Fixed(Option<Grouper>),
}

fn profile_events(
    input: Input,
    schemas: Vec<Schema>,
    grouping: Grouping,
) -> io::Result<(Structure, Events)> {
    let mut parsers = Vec::new();
    for schema in &schemas {
        if schema
            .message
            .is_some_and(|index| index >= schema.fields.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the profile's message index does not refer to a field",
            ));
        }
        let parser = format::parser(schema.format, &schema.parser).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the profile's parser description does not fit its format",
            )
        })?;
        parsers.push(EventParser::new(parser, schema.clone()));
    }
    let structure = Structure {
        source: input.source.clone(),
        schemas,
        templates: Vec::new(),
        mixed: false,
    };
    let encoding = input.encoding;
    let live = !input.source.capabilities.rereadable;
    let mut lines = Lines::new(input.into_reader(), DEFAULT_MAX_LINE_LEN).with_encoding(encoding);
    // Only the primary format can enable multiline JSON/XML grouping.
    let mut head = Vec::new();
    let grouper = match grouping {
        Grouping::Fixed(grouper) => grouper,
        Grouping::Detect => match parsers.first().map(|p| p.parser.format()) {
            Some(Format::MysqlSlow) => Some(Grouper::mysql_slow()),
            Some(format @ (Format::JsonLines | Format::Xml)) => {
                let (prefix, detected) =
                    peek_group(lines.by_ref(), |line| line.as_ref().ok(), live);
                head = prefix;
                detected.filter(|g| format == format_of(g.syntax))
            }
            _ => None,
        },
    };
    let lines = Box::new(
        head.into_iter()
            .chain(lines)
            .map(|line| line.map(InputItem::Line)),
    );
    let events = Events::new(parsers, lines, grouper, Explanation::default(), Vec::new());
    Ok((structure, events))
}

enum InputItem {
    Line(RawLine),
    Parsed(RawLine, Event),
    Boundary,
}

struct EventParser {
    parser: Box<dyn FormatParser>,
    schema: Schema,
    field_index: format::FieldIndex,
}

impl EventParser {
    fn new(parser: Box<dyn FormatParser>, schema: Schema) -> Self {
        Self {
            parser,
            schema,
            field_index: format::FieldIndex::new(),
        }
    }

    fn parse_event(&self, text: &str, span: Span, id: usize) -> Event {
        let record = self
            .parser
            .parse(text)
            .map(|record| format::correct(&self.schema, record));
        format::to_event_with_index(&self.schema, id, record, span, Some(&self.field_index))
    }
}

/// Lookahead limits before a record syntax is recognized. Keep the byte budget below
/// a regular file's head sample budget so discovery and profiles use the same prefix.
const GROUP_PEEK_LINES: usize = MAX_RECORD_LINES;
const GROUP_PEEK_BYTES: usize = 4 * MAX_RECORD_BYTES;

/// Look at the same bounded prefix in discovery and profile runs. Return all consumed
/// lines so a profile can replay them, including the line that crosses the byte cap.
/// A `live` source may pause after any record, so the first valid multiline JSON record is
/// sufficient evidence (#359). A file is judged on the whole head instead.
fn peek_group<T>(
    lines: impl Iterator<Item = T>,
    raw_line: impl Fn(&T) -> Option<&RawLine>,
    live: bool,
) -> (Vec<T>, Option<Grouper>) {
    let mut probe = None;
    let mut record_start = 0;
    let mut head = Vec::new();
    let mut remaining = GROUP_PEEK_LINES;
    let mut bytes = 0;
    let mut started = false;
    let mut within = 0;
    let mut eof = true;
    for item in lines {
        let line = raw_line(&item);
        if let Some(line) = line {
            bytes += line.bytes.len();
        }
        let first = (!started)
            .then(|| record_line(line?).map(|(text, _)| text.trim()))
            .flatten()
            .filter(|text| !text.is_empty() && !mysql_slow::is_preamble(text));
        if let Some(first) = first {
            started = true;
            match Syntax::candidate(first, complete_xml) {
                Some(Syntax::Json) => {
                    // The marker is outside a JSON array record's own line budget.
                    remaining = MAX_RECORD_LINES + usize::from(first == "[");
                    probe = Grouper::detect(&[first], |_| true)
                        .filter(|_| live)
                        .map(|g| (g, g));
                }
                Some(Syntax::MysqlSlow) => remaining = MAX_RECORD_LINES + 1,
                Some(Syntax::Xml) => {}
                None => {
                    head.push(item);
                    return (head, None);
                }
            }
        }
        let step = probe
            .as_mut()
            .and_then(|(_, g)| g.step_line(line.and_then(record_line)).step);
        if step == Some(Step::Open) {
            record_start = head.len();
        }
        head.push(item);
        if bytes > GROUP_PEEK_BYTES {
            eof = false;
            break;
        }
        within += 1;
        remaining -= 1;
        if step == Some(Step::Close) {
            let record = Grouper::text(
                head[record_start..]
                    .iter()
                    .filter_map(|item| raw_line(item)?.text()),
            );
            if format::json::JsonLines.parse(&record).is_some() {
                return (head, probe.map(|(initial, _)| initial));
            }
        }
        if remaining == 0 {
            eof = false;
            break;
        }
    }
    let texts: Vec<_> = head[..within]
        .iter()
        .map(|line| record_line(raw_line(line)?))
        .collect();
    let grouper = group(&texts, eof);
    (head, grouper)
}

fn complete_xml(text: &str) -> bool {
    format::xml::Xml.parse(text).is_some()
}

fn format_of(syntax: Syntax) -> Format {
    match syntax {
        Syntax::Json => Format::JsonLines,
        Syntax::Xml => Format::Xml,
        Syntax::MysqlSlow => Format::MysqlSlow,
    }
}

/// How input starting with `head` groups into records over several lines (#182, #149): only
/// if nearly all of the head's records parse, so that a discovery and a profile run agree.
fn group(head: &[Option<(&str, usize)>], eof: bool) -> Option<Grouper> {
    let texts: Vec<_> = head.iter().flatten().map(|&(text, _)| text).collect();
    let g = Grouper::detect(&texts, complete_xml)?;
    let records = records::bounded_records(g, head.iter().copied(), eof);
    let texts: Vec<_> = records.iter().map(String::as_str).collect();
    detect_group(g.syntax, &texts).map(|_| g)
}

/// Record boundaries already identify the candidate parser. Test that parser on the complete
/// records, so delimiters embedded in a SQL statement cannot compete as a CSV format.
fn detect_group(syntax: Syntax, records: &[&str]) -> Option<Detection> {
    if records.is_empty() {
        return None;
    }
    let parser = format::parser(format_of(syntax), &ParserSpec::Fixed)?;
    let parsed = records.iter().filter(|r| parser.parse(r).is_some()).count();
    let score = parsed as f32 / records.len() as f32;
    (score >= format::MIN_SCORE).then(|| Detection {
        parser,
        confidence: Confidence::new(score).unwrap(),
    })
}

fn record_line(line: &RawLine) -> Option<(&str, usize)> {
    let text = line.text().filter(|_| !line.truncated())?;
    Some((text, line.bytes.len()))
}

/// How strongly a line that does not parse indicates the continuation of the previous event.
#[derive(Debug, PartialEq)]
enum Evidence {
    None,
    /// Only plausible next to strong lines: an exception name (`java.lang.NullPointerException`,
    /// `ZeroDivisionError: division by zero`), a line of indentation only (journald, #159), or
    /// one starting with a closing bracket (`}` of a dumped object, #169).
    Weak,
    /// Indented, or a known stack trace line (`Caused by:`, `Traceback`, `... 12 more`).
    Strong,
}

/// `line` without the color codes (`ESC [ … m`) it starts with: colored stack frames are
/// indented after the code (#447).
fn skip_colors(mut line: &str) -> &str {
    while let Some(rest) = line.strip_prefix("\x1b[") {
        match rest.split_once('m') {
            Some((code, rest)) if code.bytes().all(|b| b.is_ascii_digit() || b == b';') => {
                line = rest;
            }
            _ => break,
        }
    }
    line
}

fn evidence(line: &str) -> Evidence {
    let line = skip_colors(line);
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return match line.is_empty() {
            true => Evidence::None,
            false => Evidence::Weak,
        };
    }
    if trimmed.len() < line.len()
        || ["Caused by: ", "Traceback (most recent call last):"]
            .iter()
            .any(|p| trimmed.starts_with(p))
        || (trimmed.starts_with("... ") && trimmed.ends_with(" more"))
    {
        return Evidence::Strong;
    }
    if trimmed.starts_with(['}', ']', ')']) {
        return Evidence::Weak;
    }
    let name = trimmed.split(':').next().unwrap_or_default();
    let exception = ["Exception", "Error"].iter().any(|suffix| {
        name.strip_suffix(suffix).is_some_and(|prefix| {
            !prefix.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._$".contains(&b))
        })
    });
    match exception {
        true => Evidence::Weak,
        false => Evidence::None,
    }
}

#[cfg(test)]
mod tests;

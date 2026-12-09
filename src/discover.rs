//! The engine end to end: input → [`Structure`] from a sample, then events for every line.
//!
//! Multiline events: lines that do not parse are appended to the preceding structured event only
//! with positive evidence (#8). A block of such lines is merged as a whole if every line is
//! [`Evidence::Strong`] or [`Evidence::Weak`] and at least one is strong; otherwise every line of
//! the block becomes a raw event. The message stays the first line's; continuation lines are
//! covered by the event's span.

use std::collections::VecDeque;
use std::io;

mod follow;
mod parse_ahead;

pub use follow::{follow, follow_by_name};

use crate::drain::Drain;
use crate::format::{self, Detection, FieldEvidence, FormatParser, Record, mysql_slow};
use crate::input::Input;
use crate::lines::{DEFAULT_MAX_LINE_LEN, Lines, RawLine};
use crate::model::{
    Confidence, Event, Format, ParserSpec, Schema, Span, Structure, Template, Value,
};
use crate::records::{self, Grouper, MAX_RECORD_BYTES, MAX_RECORD_LINES, Step, Syntax};
use crate::sample::Sampled;

/// Discovers the structure from a bounded sample, then streams all lines as [`Events`].
///
/// Without a detected format the structure has no schema and every event is raw; templates are
/// then mined from the whole lines (#96). Lines over the
/// analysis limit are always raw: parsing a cut-off prefix could produce wrong values.
/// Templates are mined while streaming; take them from [`Events::templates`] at the end.
pub fn discover(input: Input) -> io::Result<(Structure, Events)> {
    let sampled = Sampled::take(input)?;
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
        if i == 0 {
            explanation.fields = format::evidence(&schema, &records);
        }
        schemas.push(schema);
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
        schemas: schemas.clone(),
        templates: Vec::new(),
        mixed,
    };
    let parsers = detections
        .into_iter()
        .map(|d| d.parser)
        .zip(schemas)
        .map(|(parser, schema)| EventParser::new(parser, schema))
        .collect();
    let lines = Box::new(sampled.lines().map(|line| line.map(InputItem::Line)));
    let events = Events::new(parsers, lines, grouper, explanation);
    Ok((structure, events))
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
    let events = Events::new(parsers, lines, grouper, Explanation::default());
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

/// Progress and cancellation (#47): an event's span end relative to
/// `Source::capabilities.size` (when known) is the share of the input done; dropping the
/// iterator stops reading. Discovery before the first event is bounded by the sample size.
///
/// All lines of the input as events, in order, each with its lines: the first line, then the
/// continuation lines of a multiline event (always complete, valid UTF-8). The span covers all
/// of them.
pub struct Events {
    lines: Box<dyn Iterator<Item = io::Result<InputItem>>>,
    /// Parser and schema per schema id; a line belongs to the first one it fits (#62).
    parsers: Vec<EventParser>,
    /// CSV schemas eligible at the current position. An empty vector allows all schemas.
    active_layouts: Vec<bool>,
    drain: Drain,
    /// Last structured event; continuation lines may still extend it.
    last: Option<(Vec<RawLine>, Event)>,
    /// Unparsed lines after `last` that may continue it.
    block: Vec<RawLine>,
    block_bytes: usize,
    ready: VecDeque<io::Result<(Vec<RawLine>, Event)>>,
    explanation: Explanation,
    /// Joins pretty-printed JSON records (#182); `record` holds the lines of the open one.
    grouper: Option<Grouper>,
    initial_grouper: Option<Grouper>,
    pending_json_group: bool,
    /// First lines of a followed XML file, until its record grouping is decided (#377).
    held: Option<Vec<RawLine>>,
    record: Vec<RawLine>,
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

fn evidence(line: &str) -> Evidence {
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

impl Events {
    /// Parse headers ahead of template mining for large, finite text files.
    /// Pass the source's known byte size before consuming any events.
    pub fn with_parse_ahead(mut self, bytes: Option<u64>) -> io::Result<Self> {
        const MIN_FILE_BYTES: u64 = 8 * 1024 * 1024;
        if bytes.is_some_and(|size| size >= MIN_FILE_BYTES)
            && std::thread::available_parallelism().is_ok_and(|cores| cores.get() > 1)
            && self.grouper.is_none()
            && let [parser] = self.parsers.as_slice()
            && parser.schema.format == Format::Text
        {
            self.lines = Box::new(parse_ahead::ParseAhead::start(
                self.lines,
                parser.schema.clone(),
            )?);
        }
        Ok(self)
    }

    /// The state before the first line, the same for discovery and profiles.
    fn new(
        parsers: Vec<EventParser>,
        lines: Box<dyn Iterator<Item = io::Result<InputItem>>>,
        grouper: Option<Grouper>,
        explanation: Explanation,
    ) -> Self {
        let mut events = Self {
            lines,
            parsers,
            active_layouts: Vec::new(),
            drain: Drain::default(),
            last: None,
            block: Vec::new(),
            block_bytes: 0,
            ready: VecDeque::new(),
            explanation,
            grouper,
            initial_grouper: grouper,
            pending_json_group: false,
            held: None,
            record: Vec::new(),
        };
        events.reset_layouts();
        events
    }

    fn reset_layouts(&mut self) {
        self.active_layouts.clear();
        // A sample may begin mid-section. Only the primary W3C layout has a default.
        if self.parsers.len() > 1
            && self
                .parsers
                .iter()
                .all(|p| format::csv::space_w3c_columns(&p.schema.parser).is_some())
        {
            self.active_layouts.resize(self.parsers.len(), false);
            self.active_layouts[0] = true;
        }
    }

    /// Chooses the grouping for the held lines and puts them back, before `next`.
    fn decide_grouping(&mut self, next: Option<io::Result<InputItem>>) {
        let held = self.held.take().unwrap_or_default();
        let texts: Vec<_> = held.iter().map(record_line).collect();
        self.grouper = group(&texts, false).filter(|g| g.syntax == Syntax::Xml);
        self.initial_grouper = self.grouper;
        let rest = std::mem::replace(&mut self.lines, Box::new(std::iter::empty()));
        let held = held.into_iter().map(|line| Ok(InputItem::Line(line)));
        self.lines = Box::new(held.chain(next).chain(rest));
    }

    fn finish_segment(&mut self) {
        self.flush();
        if self.grouper.is_some_and(|g| g.finish_at_eof()) {
            self.complete_record();
        } else {
            self.unfinished();
        }
    }

    /// Parse a replay of the source with the same schemas and initial record boundaries.
    /// The replay starts with an empty template miner and skips discovery.
    pub fn replay(&self, input: Input) -> io::Result<(Structure, Events)> {
        let schemas = self.parsers.iter().map(|p| p.schema.clone()).collect();
        profile_events(input, schemas, Grouping::Fixed(self.initial_grouper))
    }

    /// Templates of the messages seen so far; complete once the iterator is exhausted. Event
    /// template ids index into it.
    pub fn templates(&self) -> Vec<Template> {
        self.drain.templates()
    }

    /// The template miner: after the last event it holds the final templates, against which
    /// [`Drain::params`] extracts parameter values (#87).
    pub fn miner(&self) -> &Drain {
        &self.drain
    }

    pub fn explanation(&self) -> &Explanation {
        &self.explanation
    }
}

impl Events {
    /// Resolves the pending block: merged into `last` with enough evidence, else raw events.
    fn flush(&mut self) {
        self.block_bytes = 0;
        // Only lines with evidence enter the block; it merges if one of them is strong.
        let strong = self
            .block
            .iter()
            .any(|l| l.text().map(evidence) == Some(Evidence::Strong));
        if let Some((mut lines, mut event)) = self.last.take() {
            if let (true, Some(end)) = (strong, self.block.last()) {
                event.span.len = end.span.offset + end.span.len - event.span.offset;
                lines.append(&mut self.block);
            }
            self.ready.push_back(Ok((lines, event)));
        }
        for line in self.block.drain(..) {
            let event = line.raw_event();
            self.ready.push_back(Ok((vec![line], event)));
        }
    }
}

impl Events {
    /// A line of pretty-printed JSON (#182): records become one event each, spanning their
    /// lines; only the first line is returned, the fields hold the content.
    fn group(&mut self, line: RawLine) {
        let transition = self.grouper.as_mut().unwrap().step_line(record_line(&line));
        if transition.ends_previous {
            self.complete_record();
        }
        let step = transition.step;
        if !matches!(step, Some(Step::Inside | Step::Close)) {
            self.unfinished();
        }
        let Some(step @ (Step::Open | Step::Inside | Step::Close | Step::Whole)) = step else {
            let event = line.raw_event();
            self.ready.push_back(Ok((vec![line], event)));
            return;
        };

        self.record.push(line);
        if matches!(step, Step::Close | Step::Whole) {
            self.complete_record();
        }
    }

    fn complete_record(&mut self) {
        let lines = std::mem::take(&mut self.record);
        let (Some(first), Some(last)) = (lines.first(), lines.last()) else {
            return;
        };
        let text = Grouper::text(lines.iter().filter_map(RawLine::text));
        let mut span = first.span;
        span.len = last.span.offset + last.span.len - span.offset;
        let Some(mut event) = self.select_schema(&text, span, false, &[]) else {
            for line in lines {
                let event = line.raw_event();
                self.ready.push_back(Ok((vec![line], event)));
            }
            return;
        };
        self.mine_message(&mut event);
        let first = lines.into_iter().next().unwrap();
        self.ready.push_back(Ok((vec![first], event)));
    }

    /// The lines of a record that will not be completed become raw events.
    fn unfinished(&mut self) {
        for l in std::mem::take(&mut self.record) {
            let e = l.raw_event();
            self.ready.push_back(Ok((vec![l], e)));
        }
    }

    /// The event of a text under the first schema that fits it (exactly if possible, #91).
    fn select_schema(
        &self,
        text: &str,
        span: Span,
        may_continue: bool,
        active_layouts: &[bool],
    ) -> Option<Event> {
        let mut fallback = None;
        for (id, parser) in self.parsers.iter().enumerate() {
            let active = active_layouts.get(id);
            if active == Some(&false)
                || (may_continue
                    && id > 0
                    && !(active == Some(&true)
                        && format::csv::has_directive(&parser.schema.parser)))
            {
                continue;
            }
            let event = parser.parse_event(text, span, id);
            if event.schema.is_some() {
                if event.extra.is_empty() {
                    return Some(event);
                }
                fallback.get_or_insert(event);
            }
        }
        fallback
    }

    /// Why the line of a raw event did not fit the schemas (#398), re-read on request so
    /// that parsing pays nothing for it. Names schema fields, never contents of the line.
    pub fn raw_reason(&self, line: &RawLine) -> String {
        if self.parsers.is_empty() {
            return "no format detected".into();
        }
        if line.truncated() {
            return "line over the analysis limit".into();
        }
        let Some(text) = line.text() else {
            return "line is invalid in the encoding".into();
        };
        if self.grouper.is_some() {
            return "part of a multiline record that did not fit".into();
        }
        let mut reasons = Vec::new();
        for parser in &self.parsers {
            let Some(record) = parser.parser.parse(text) else {
                continue;
            };
            let record = format::correct(&parser.schema, record);
            reasons.push(match format::fit(&parser.schema, record, None) {
                Err(Some(error)) => error.to_string(),
                Err(None) => "fields the schema does not have".into(),
                Ok(_) => "fits a schema, but not at this position".into(),
            });
        }
        reasons.dedup();
        match reasons.len() {
            0 => "not recognized by the parser".into(),
            1 => reasons.remove(0),
            _ => "several schemas read it, none fits".into(),
        }
    }

    fn mine_message(&mut self, event: &mut Event) {
        if let Some(id) = event.schema
            && let Some(i) = self.parsers[id].schema.message
            && let Some(Value::Str(message)) = &event.values[i]
        {
            event.template = self.drain.add(message);
        }
    }
}

impl Iterator for Events {
    type Item = io::Result<(Vec<RawLine>, Event)>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.ready.is_empty() {
            let item = self.lines.next();
            // The writer paused or ended: decide the grouping on what there is.
            if !matches!(item, Some(Ok(InputItem::Line(_) | InputItem::Parsed(..))))
                && self.held.as_ref().is_some_and(|held| !held.is_empty())
            {
                self.decide_grouping(item);
                continue;
            }
            let (line, precomputed) = match item {
                Some(Ok(InputItem::Line(line))) => (line, None),
                Some(Ok(InputItem::Parsed(line, event))) => (line, Some(event)),
                Some(Ok(InputItem::Boundary)) => {
                    self.finish_segment();
                    self.pending_json_group = self
                        .parsers
                        .first()
                        .is_some_and(|parser| parser.schema.format == Format::JsonLines);
                    self.grouper = self.initial_grouper.filter(|_| !self.pending_json_group);
                    self.reset_layouts();
                    continue;
                }
                // A followed file is idle: what is pending is complete for now.
                Some(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.flush();
                    if self.grouper.is_some_and(|g| g.finish_at_eof())
                        && self
                            .record
                            .iter()
                            .rev()
                            .filter_map(RawLine::text)
                            .find(|text| !text.trim().is_empty())
                            .is_some_and(|text| text.trim_end().ends_with(';'))
                    {
                        self.complete_record();
                        self.grouper.as_mut().unwrap().reset();
                    }
                    continue;
                }
                Some(Err(e)) => {
                    self.flush();
                    self.unfinished();
                    self.ready.push_back(Err(e));
                    break;
                }
                None => {
                    self.finish_segment();
                    break;
                }
            };
            if let Some(held) = &mut self.held {
                held.push(line);
                let bytes: usize = held.iter().map(|line| line.bytes.len()).sum();
                if held.len() >= GROUP_PEEK_LINES || bytes > GROUP_PEEK_BYTES {
                    let next = self.lines.next();
                    self.decide_grouping(next);
                }
                continue;
            }
            if self.pending_json_group
                && let Some((text, _)) = record_line(&line)
                && !text.trim().is_empty()
            {
                self.pending_json_group = false;
                self.grouper =
                    Grouper::detect(&[text], |_| true).filter(|g| g.syntax == Syntax::Json);
                if matches!(line.generation, None | Some(0)) {
                    self.initial_grouper = self.grouper;
                }
            }
            if self.grouper.is_some() {
                self.group(line);
                continue;
            }
            if self.parsers.is_empty() {
                let mut event = line.raw_event();
                // Free text (#96): no schema is claimed, but repeated lines share a template.
                event.template = line
                    .text()
                    .filter(|t| !line.truncated() && !t.trim().is_empty())
                    .and_then(|t| self.drain.add(t));
                return Some(Ok((vec![line], event)));
            }
            let text = line.text().filter(|_| !line.truncated());
            let directive = text.and_then(format::csv::directive);
            if directive.is_some() || (text.is_none() && format::csv::starts_directive(&line)) {
                self.active_layouts.clear();
                self.active_layouts.extend(
                    self.parsers
                        .iter()
                        .map(|p| format::csv::matches_directive(&p.schema.parser, directive)),
                );
            }
            // Secondary layouts may split a continuation only when a directive selected them.
            // For a declared CSV layout, indentation is part of the row syntax.
            let may_continue = self.last.as_ref().is_some_and(|(_, event)| {
                event
                    .schema
                    .is_some_and(|id| !format::csv::has_directive(&self.parsers[id].schema.parser))
            }) && text.is_some_and(|t| evidence(t) != Evidence::None);
            let event = match precomputed {
                Some(event) => event.schema.is_some().then_some(event),
                None => text.and_then(|t| {
                    self.select_schema(t, line.span, may_continue, &self.active_layouts)
                }),
            };
            let Some(mut event) = event else {
                // Cap the pending continuation buffer.
                let room = self.block.len() < MAX_RECORD_LINES
                    && self.block_bytes + line.bytes.len() <= MAX_RECORD_BYTES;
                if room && may_continue {
                    self.block_bytes += line.bytes.len();
                    self.block.push(line);
                } else {
                    self.flush();
                    let event = line.raw_event();
                    self.ready.push_back(Ok((vec![line], event)));
                }
                continue;
            };
            self.mine_message(&mut event);
            self.flush();
            self.last = Some((vec![line], event));
        }
        self.ready.pop_front()
    }
}

#[cfg(test)]
mod tests;

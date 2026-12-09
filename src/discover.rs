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
mod tests {
    use super::*;
    use crate::model::{DataType, Format};

    fn run(data: &'static [u8]) -> (Structure, Vec<Event>) {
        let (structure, events) = discover(Input::from_reader("t", data).unwrap()).unwrap();
        let events = events.map(|r| r.unwrap().1).collect();
        (structure, events)
    }

    #[test]
    fn logfmt_end_to_end_with_raw_fallback() {
        let (st, events) = run(b"a=1 b=x\na=2 b=y\n\xff\xfe\nfree text\na=3 b=z\n");
        // 3 of 5 lines parse: below the minimum score for the file, but enough for a group of
        // logfmt lines (#62); the others stay raw.
        assert_eq!(st.schemas.len(), 1);
        let raw: Vec<bool> = events.iter().map(|e| e.schema.is_none()).collect();
        assert_eq!(raw, [false, false, true, true, false]);
        let (st, _) = run(b"a=1 b=x\na=2 b=y\nfree text\nmore text\n");
        assert!(st.schemas.is_empty(), "2 lines are too few for a group");

        let (st, events) = run(b"a=1 b=x\na=2 b=y\na=3 b=z\na=4 b=z\na=5 b=z\na=6 b=z\na=7 b=z\na=8 b=z\na=9 b=z\nfree text\n");
        assert_eq!(st.schemas[0].format, Format::Logfmt);
        assert_eq!(st.schemas[0].fields[0].data_type, DataType::Int);
        // Detection 9/10; held-out half (lines 2, 4, …, 10) fits 4/5.
        assert_eq!(st.schemas[0].confidence.get(), 0.8);
        assert_eq!(events.len(), 10);
        assert!(events[..9].iter().all(|e| e.schema == Some(0)));
        assert_eq!(events[9].schema, None);
        for e in &events {
            assert_eq!(st.check(e), Ok(()));
        }
    }

    #[test]
    fn declared_csv_layouts_do_not_relabel_changed_columns() {
        let data = b"#Fields: source destination\nalpha beta\ngamma delta\n#Fields: destination source\n7 3\n8 4\n#Fields: source   destination\neta theta\n";
        let (structure, events) = run(data);
        assert_eq!(structure.schemas[0].format, Format::Csv);
        assert!(
            structure.schemas[0]
                .fields
                .iter()
                .all(|field| field.data_type == DataType::String)
        );
        assert_eq!(
            lines_of(&events),
            [
                (1, false),
                (2, true),
                (3, true),
                (4, false),
                (5, false),
                (6, false),
                (7, false),
                (8, true),
            ]
        );
        let input = Input::from_reader("t", &data[..]).unwrap();
        let (_, replay) = with_schemas(input, structure.schemas).unwrap();
        assert_eq!(
            replay.map(|item| item.unwrap().1).collect::<Vec<_>>(),
            events
        );
    }

    #[test]
    fn w3c_discovers_a_primary_layout_with_indented_rows() {
        let data = b"#Fields: source destination\n  alpha beta\n  gamma delta\n";
        let (structure, events) = run(data);
        assert_eq!(structure.schemas.len(), 1);
        assert_eq!(structure.schemas[0].format, Format::Csv);
        assert_eq!(
            events.iter().map(|event| event.schema).collect::<Vec<_>>(),
            [None, Some(0), Some(0)]
        );
    }

    #[test]
    fn rows_after_an_unreadable_declaration_do_not_shape_the_schema() {
        let mut data = b"\xef\xbb\xbf#Fields: source status\nalpha 200\nbeta 201\n\
            #Fields: status source \xff\n"
            .to_vec();
        data.extend_from_slice(&b"500 overloaded\n".repeat(30));
        data.extend_from_slice(b"#Fields: source status\ngamma 202\n");
        let input = Input::from_reader("t", io::Cursor::new(data)).unwrap();
        let (structure, events) = discover(input).unwrap();
        let events: Vec<_> = events.map(|event| event.unwrap().1).collect();
        let fields = &structure.schemas[0].fields;
        assert_eq!(fields[0].data_type, DataType::String);
        assert_eq!(fields[1].data_type, DataType::Int);
        assert!(events[3..35].iter().all(|event| event.schema.is_none()));
        assert_eq!(
            events[35].values,
            [
                Some(Value::Str("gamma".into())),
                Some(Value::Str("202".into()))
            ]
        );
    }

    #[test]
    fn w3c_discovers_additional_layouts_in_declaration_order() {
        let data = b"#Fields: source destination\nalpha beta\n\
            #Fields: destination source\nleft right\n  left right\nleft right\n\
            left right\nleft right\nleft right\nleft right\nleft right\nleft right\n  broken\n\
            #Fields: unseen source\nignored row\n\
            #Fields: destination   source\nother value\n\
            #Fields: source destination\nnext row\n";
        let (structure, events) = run(data);
        assert_eq!(structure.schemas.len(), 2);
        assert_eq!(
            events.iter().map(|event| event.schema).collect::<Vec<_>>(),
            [
                None,
                Some(0),
                None,
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                None,
                None,
                None,
                None,
                Some(1),
                None,
                Some(0)
            ]
        );
        assert_eq!(structure.schemas[1].fields[0].name, "destination");
        assert_eq!(structure.schemas[1].fields[1].name, "source");
        assert_eq!(
            events[4].values,
            [
                Some(Value::Str("left".into())),
                Some(Value::Str("right".into()))
            ]
        );
        let (_, replay) = with_schemas(
            Input::from_reader("t", &data[..]).unwrap(),
            structure.schemas,
        )
        .unwrap();
        assert_eq!(
            replay.map(|item| item.unwrap().1).collect::<Vec<_>>(),
            events
        );
    }

    #[test]
    fn a_secondary_w3c_layout_requires_its_declaration() {
        let data = b"metadata words here\n#Fields: source destination\n\
            alpha beta\nalpha beta\nalpha beta\nalpha beta\nalpha beta\n\
            alpha beta\nalpha beta\nalpha beta\nalpha beta\n\
            #Fields: destination source status\nleft right 200\nleft right 201\nleft right 202\n";
        let (structure, events) = run(data);
        assert_eq!(structure.schemas.len(), 2);
        assert_eq!(events[0].schema, None);
        assert!(events[12..].iter().all(|event| event.schema == Some(1)));
        let (_, replay) = with_schemas(
            Input::from_reader("t", &data[..]).unwrap(),
            structure.schemas,
        )
        .unwrap();
        assert_eq!(
            replay.map(|item| item.unwrap().1).collect::<Vec<_>>(),
            events
        );
    }

    #[test]
    fn unreadable_csv_declarations_clear_the_previous_layout() {
        let header = "#Fields: source destination\n";
        let good = "alpha beta\n";
        let (structure, _) = run(b"#Fields: source destination\nalpha beta\ngamma delta\n");
        let oversized = format!("#Fields: {}\n", "x".repeat(DEFAULT_MAX_LINE_LEN));
        let broken = "#Fields: destination source \u{fffd}\n";
        let data = format!(
            "\u{feff}{broken}delta gamma\n{header}{good}{oversized}delta gamma\n{header}{good}"
        );
        let invalid = |unit| if unit == 0xfffd { 0xd800 } else { unit };
        for data in [
            data.replace('\u{fffd}', "\0")
                .bytes()
                .map(|b| if b == 0 { 0xff } else { b })
                .collect::<Vec<_>>(),
            data.encode_utf16()
                .map(invalid)
                .flat_map(u16::to_le_bytes)
                .collect(),
            data.encode_utf16()
                .map(invalid)
                .flat_map(u16::to_be_bytes)
                .collect(),
        ] {
            let input = Input::from_reader("t", io::Cursor::new(data)).unwrap();
            let (_, events) = with_schemas(input, structure.schemas.clone()).unwrap();
            assert_eq!(
                events
                    .map(|item| item.unwrap().1.schema)
                    .collect::<Vec<_>>(),
                [None, None, None, Some(0), None, None, None, Some(0)]
            );
        }
    }

    #[test]
    fn a_profile_can_supply_two_declared_csv_layouts() {
        let left = b"#fields\tsource\tdestination\nalpha\tbeta\ngamma\tdelta\n";
        let right = b"#fields\tdestination\tsource\ntheta\tepsilon\nomega\tsigma\n";
        let mut schemas = run(left).0.schemas;
        schemas.extend(run(right).0.schemas);
        assert_eq!(schemas.len(), 2);
        let data = [left.as_slice(), right.as_slice(), left.as_slice()].concat();
        let input = Input::from_reader("t", io::Cursor::new(data)).unwrap();
        let (_, events) = with_schemas(input, schemas).unwrap();
        let ids: Vec<_> = events.map(|item| item.unwrap().1.schema).collect();
        assert_eq!(
            ids,
            [
                None,
                Some(0),
                Some(0),
                None,
                Some(1),
                Some(1),
                None,
                Some(0),
                Some(0)
            ]
        );
    }

    #[test]
    fn a_secondary_declared_csv_layout_accepts_indented_rows() {
        let left = b"#Fields: source destination\nalpha beta\n";
        let right = b"#Fields: destination source\ngamma delta\n  epsilon zeta\n";
        let mut schemas = run(left).0.schemas;
        schemas.extend(run(right).0.schemas);
        assert_eq!(schemas.len(), 2);
        let data = [left.as_slice(), right.as_slice()].concat();
        let (_, events) = with_schemas(
            Input::from_reader("t", io::Cursor::new(data)).unwrap(),
            schemas,
        )
        .unwrap();
        assert_eq!(
            events
                .map(|item| item.unwrap().1.schema)
                .collect::<Vec<_>>(),
            [None, Some(0), None, Some(1), Some(1)]
        );
    }

    #[test]
    fn mysql_timing_lines_can_delimit_records_without_user_headers() {
        let sample = concat!(
            "# Query_time: 0.1  Lock_time: 0  Rows_sent: 1  Rows_examined: 12\n",
            "# QC_Hit: No  Full_scan: Yes\n",
            "SELECT id\nFROM items;\n",
            "# Query_time: 0.2  Lock_time: 0  Rows_sent: 2  Rows_examined: 12\n",
            "# QC_Hit: No  Full_scan: Yes\n",
            "SELECT state FROM items;\n",
        );
        let (structure, events) = run(sample.as_bytes());
        assert_eq!(structure.schemas[0].format, Format::MysqlSlow);
        assert!(
            structure.schemas[0]
                .fields
                .iter()
                .all(|field| field.name != "user_host")
        );
        assert_eq!(lines_of(&events), [(1, true), (5, true)]);
        let input = Input::from_reader("t", sample.as_bytes()).unwrap();
        let (_, replayed) = with_schemas(input, structure.schemas).unwrap();
        let replayed: Vec<_> = replayed.map(|item| item.unwrap().1).collect();
        assert_eq!(replayed, events);
    }

    #[test]
    fn mysql_query_with_commas_is_a_single_event() {
        let data = concat!(
            "# Time: 081127  8:51:20\n",
            "# User: reader[reader] @ localhost []\n",
            "# Query_time: 2  Lock_time: 0  Rows_sent: 1  Rows_examined: 5\n",
            "INSERT INTO items VALUES (1, 2, 3),(4, 5, 6);\n",
        );
        let (structure, events) = run(data.as_bytes());
        assert_eq!(structure.schemas[0].format, Format::MysqlSlow);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].schema, Some(0));
        assert_eq!(events[0].span.len, data.trim_end().len() as u64);
    }

    #[test]
    fn mysql_slow_profile_recovers_after_an_oversized_record() {
        let header = concat!(
            "# Time: 2026-03-04T11:28:10.008011Z\n",
            "# User@Host: reader[reader] @ localhost [127.0.0.1]  Id:     4\n",
            "# Query_time: 0.100000  Lock_time: 0.000003 Rows_sent: 1  Rows_examined: 26\n",
            "SET timestamp=1772623690;\n",
        );
        let seed = std::io::Cursor::new(format!("{header}SELECT 0;\n"));
        let (structure, _) = discover(Input::from_reader("t", seed).unwrap()).unwrap();
        assert_eq!(structure.schemas[0].format, Format::MysqlSlow);
        let data = format!(
            "{header}{}SELECT 1;\n{header}SELECT 2;\n",
            "\n".repeat(MAX_RECORD_LINES)
        );
        let input = Input::from_reader("t", std::io::Cursor::new(data.into_bytes())).unwrap();
        let (_, events) = with_schemas(input, structure.schemas).unwrap();
        let schemas: Vec<_> = events.map(|item| item.unwrap().1.schema).collect();
        let (last, first) = schemas.split_last().unwrap();
        assert_eq!(first.len(), MAX_RECORD_LINES + 5);
        assert!(first.iter().all(Option::is_none));
        assert_eq!(*last, Some(0));
    }

    #[test]
    fn supplied_schema_with_unknown_message_index_is_rejected() {
        let (mut structure, _) = run(b"a=1 b=x\na=2 b=y\n");
        let schema = &mut structure.schemas[0];
        schema.message = Some(schema.fields.len());
        let input = Input::from_reader("t", &b"a=1 b=x\n"[..]).unwrap();
        let err = with_schemas(input, structure.schemas).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("message index"));
    }

    #[test]
    fn line_oriented_profile_does_not_read_ahead() {
        use std::cell::Cell;
        use std::io::{Cursor, Read};
        use std::rc::Rc;

        struct End(Rc<Cell<bool>>);

        impl Read for End {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                self.0.set(true);
                Ok(0)
            }
        }

        let (structure, _) = run(b"a=1 b=x\na=2 b=y\n");
        assert_eq!(structure.schemas[0].format, Format::Logfmt);
        // Initial bytes satisfy input sniffing. Further reads are only needed after 512 lines.
        let eof = Rc::new(Cell::new(false));
        let reader = Cursor::new(b"a=1 b=x\n".repeat(512)).chain(End(eof.clone()));
        let input = Input::from_reader("t", reader).unwrap();
        let (_, events) = with_schemas(input, structure.schemas).unwrap();
        assert!(!eof.get());
        assert_eq!(events.map(Result::unwrap).count(), 512);
        assert!(eof.get());
    }

    #[test]
    fn xml_end_tag_can_finish_on_the_next_line() {
        let first = "<event>\n  <value>1</value>\n</event\n>\n";
        let data = concat!(
            "<event>\n  <value>1</value>\n</event\n>\n",
            "<event>\n  <value>2</value>\n</event\n>\n",
        );
        let (structure, events) = run(data.as_bytes());
        assert_eq!(structure.schemas[0].format, Format::Xml);
        assert_eq!(lines_of(&events), [(1, true), (5, true)]);
        assert_eq!(events[0].span.len, first.trim_end().len() as u64);
        assert_eq!(events[1].span.offset, first.len() as u64);
    }

    #[test]
    fn replay_uses_the_initial_grouping_after_the_first_pass_finishes() {
        let samples: &[&[u8]] = &[
            b"[\n{\n  \"a\":1\n},\n{\"a\":2}\n",
            b"<Event>\n  <id>1</id>\n</Event>\n<Event>\n  <id>2</id>\n</Event>\n",
            b"# User@Host: test[test] @ localhost []\n# Query_time: 2  Lock_time: 0  Rows_sent: 1  Rows_examined: 5\nSELECT 1;\n",
            b"a=1 b=x\n  continuation\na=2 b=y\n",
        ];
        for &data in samples {
            let input = || Input::from_reader("t", data).unwrap();
            let (structure, mut first) = discover(input()).unwrap();
            let expected: Vec<_> = first.by_ref().map(Result::unwrap).collect();
            let (replayed, second) = first.replay(input()).unwrap();
            assert_eq!(replayed.schemas, structure.schemas);
            assert_eq!(second.map(Result::unwrap).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn small_windows_xml_exports_keep_one_event_per_child() {
        let data = b"<?xml version=\"1.0\"?>\n<Collected xmlns=\"http://schemas.microsoft.com/win/2004/08/events/event\">\n  <Event>\n    <System><EventID>1</EventID></System>\n  </Event>\n  <Event>\n    <System><EventID>2</EventID></System>\n  </Event>\n</Collected>\n";
        let input = || Input::from_reader("t", &data[..]).unwrap();
        let (structure, events) = discover(input()).unwrap();
        assert_eq!(structure.schemas[0].format, Format::Xml);
        let (_, profile_events) = with_schemas(input(), structure.schemas).unwrap();
        let collect = |events: Events| events.map(|item| item.unwrap().1).collect::<Vec<_>>();
        let events = collect(events);
        assert_eq!(events, collect(profile_events));
        assert_eq!(
            lines_of(&events),
            [(1, false), (2, false), (3, true), (6, true), (9, false)]
        );
    }

    #[test]
    fn xml_markup_inside_a_comment_or_instruction_stays_raw() {
        let data = concat!(
            "<event>\n  <value>1</value>\n</event>\n",
            "<!-- sample\n<event><fake>9</fake></event>\n-->\n",
            "<?sample x > y\n<event><instruction>2</instruction></event>\n?>\n",
            "<event>\n  <value>2</value>\n</event>\n",
        );
        let (structure, events) = run(data.as_bytes());
        let schema = &structure.schemas[0];
        assert_eq!(schema.format, Format::Xml);
        assert_eq!(schema.fields.len(), 1);
        assert_eq!(schema.fields[0].name, "value");
        assert_eq!(
            lines_of(&events),
            [
                (1, true),
                (4, false),
                (5, false),
                (6, false),
                (7, false),
                (8, false),
                (9, false),
                (10, true)
            ]
        );
    }

    #[test]
    fn multiline_json_can_start_with_a_field_after_the_opening_brace() {
        let data = b"{\"msg\":\"open } brace\",\n  \"a\":1\n}\n{\"msg\":\"next\",\n  \"a\":2\n}\n";
        let input = || Input::from_reader("t", &data[..]).unwrap();
        let (structure, events) = discover(input()).unwrap();
        assert_eq!(structure.schemas[0].format, Format::JsonLines);
        let (_, profile_events) = with_schemas(input(), structure.schemas).unwrap();
        let collect = |events: Events| events.map(|item| item.unwrap().1).collect::<Vec<_>>();
        let events = collect(events);
        assert_eq!(events, collect(profile_events));
        assert_eq!(lines_of(&events), [(1, true), (4, true)]);
        assert_eq!(events[0].values[1], Some(Value::Int(1)));
    }

    #[test]
    fn json_array_lookahead_includes_a_full_size_first_record() {
        let padding = "\n".repeat(MAX_RECORD_LINES - 3);
        let data = format!("\n[\n{{\n  \"first\": 1\n{padding}}},\n{{\"last\": 2}}\n]\n");
        let input = || Input::from_reader("t", std::io::Cursor::new(data.clone())).unwrap();

        let (structure, events) = discover(input()).unwrap();
        assert_eq!(structure.schemas[0].format, Format::JsonLines);
        let names: Vec<_> = structure.schemas[0]
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect();
        assert_eq!(names, ["first", "last"]);
        let (_, profile_events) = with_schemas(input(), structure.schemas).unwrap();
        for parsed in [events, profile_events] {
            let schemas: Vec<_> = parsed.map(|item| item.unwrap().1.schema).collect();
            assert_eq!(schemas, [None, None, Some(0), Some(0), None]);
        }
    }

    #[test]
    fn grouped_lookahead_replays_the_line_that_crosses_the_byte_limit() {
        let row = format!("{}\n", " ".repeat(MAX_RECORD_BYTES));
        let data = format!("[\n{}{{\"after\": 1}}\n]\n", row.repeat(5));
        let mut lines = Lines::new(data.as_bytes(), DEFAULT_MAX_LINE_LEN).map(Result::unwrap);
        let (head, grouper) = peek_group(lines.by_ref(), |line| Some(line), false);
        assert!(grouper.is_none());
        assert_eq!(head.len(), 5);
        assert_eq!(head.last().unwrap().bytes.len(), MAX_RECORD_BYTES);
        assert_eq!(lines.next().unwrap().span.line, 6);
    }

    #[test]
    fn continuation_lines_respect_the_full_byte_budget() {
        let (structure, _) = run(b"a=1 b=x\na=2 b=y\n");
        let first = "  detail";
        for extra in [0, 1] {
            let last = format!(
                "  {}",
                "x".repeat(MAX_RECORD_BYTES - first.len() - 2 + extra)
            );
            let data = format!("a=1 b=x\n{first}\n{last}\na=2 b=y\n");
            let input = Input::from_reader("t", std::io::Cursor::new(data.into_bytes())).unwrap();
            let (_, events) = with_schemas(input, structure.schemas.clone()).unwrap();
            let events: Vec<_> = events.map(Result::unwrap).collect();
            assert_eq!(events[0].0.len(), 3 - extra);
            assert_eq!(events[0].1.schema, Some(0));
            assert_eq!(events.len(), 2 + extra);
            if extra == 1 {
                assert_eq!(events[1].1.schema, None);
                assert_eq!(events[1].1.span.line, 3);
                assert_eq!(events[1].0[0].text(), Some(last.as_str()));
            }
            assert_eq!(events.last().unwrap().1.schema, Some(0));
        }
    }

    #[test]
    fn closing_line_counts_toward_multiline_record_limits() {
        let start = "{\n  \"record_only\": 1\n";
        let closing_padding = MAX_RECORD_BYTES - (start.len() - 2) - 2;
        // The extra line or byte still fits in the pending record. Only the closing line
        // puts it over the limit.
        for (padding, closing, oversized) in [
            ("\n".repeat(MAX_RECORD_LINES - 3), "},".to_string(), false),
            ("\n".repeat(MAX_RECORD_LINES - 2), "},".to_string(), true),
            (
                String::new(),
                format!("{}}},", " ".repeat(closing_padding)),
                false,
            ),
            (
                String::new(),
                format!("{}}},", " ".repeat(closing_padding + 1)),
                true,
            ),
        ] {
            let data = format!("[\n{{\"a\": 0}},\n{start}{padding}{closing}\n{{\"a\": 2}}\n]\n");
            let input = Input::from_reader("t", std::io::Cursor::new(data.into_bytes())).unwrap();
            let (structure, events) = discover(input).unwrap();
            let schema = &structure.schemas[0];
            assert_eq!(schema.format, Format::JsonLines);
            assert_eq!(
                schema
                    .fields
                    .iter()
                    .any(|field| field.name == "record_only"),
                !oversized
            );
            let events: Vec<_> = events.map(Result::unwrap).collect();
            let (record, rest) = events[2..].split_at(events.len() - 4);
            assert_eq!(events[1].1.schema, Some(0));
            assert_eq!(rest[0].1.schema, Some(0));
            if oversized {
                assert!(
                    record
                        .iter()
                        .all(|(lines, e)| lines.len() == 1 && e.schema.is_none())
                );
                let replayed = record
                    .iter()
                    .map(|(lines, _)| lines[0].text().unwrap())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert_eq!(replayed, format!("{start}{padding}{closing}"));
            } else {
                assert_eq!(record.len(), 1);
                assert_eq!(record[0].1.schema, Some(0));
            }
        }
    }

    #[test]
    fn oversized_utf16_xml_record_does_not_shape_the_schema() {
        let start = "<event><oversized>value</oversized>";
        let end = "</event>";
        // The decoded text fits in a UTF-8 budget. The source bytes exceed it on the padding
        // line, leaving a nested element that must stay part of the rejected record.
        let padding = " ".repeat(MAX_RECORD_BYTES / 2 - start.len() + 1);
        let data = format!(
            "<event>\n<first>1</first>\n</event>\n{start}\n{padding}\n<nested>also rejected</nested>\n{end}\n<event><last>2</last></event>\n"
        );
        let bytes: Vec<_> = std::iter::once(0xfeff)
            .chain(data.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        let input = Input::from_reader("t", std::io::Cursor::new(bytes)).unwrap();
        let (structure, events) = discover(input).unwrap();
        let schema = &structure.schemas[0];
        assert_eq!(schema.format, Format::Xml);
        let names: Vec<_> = schema
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect();
        assert_eq!(names, ["first", "last"]);
        let events: Vec<_> = events.map(|event| event.unwrap().1.schema).collect();
        assert_eq!(events, [Some(0), None, None, None, None, Some(0)]);
    }

    /// Text log with `n` header lines, `extra` inserted after the first one.
    fn text_log(extra: &str) -> Vec<u8> {
        let mut out = String::from("2026-11-24 10:00:00 ERROR app: failed\n");
        out += extra;
        for i in 1..10 {
            out += &format!("2026-11-24 10:00:0{i} INFO app: tick {i}\n");
        }
        out.into_bytes()
    }

    fn lines_of(events: &[Event]) -> Vec<(u64, bool)> {
        events
            .iter()
            .map(|e| (e.span.line, e.schema.is_some()))
            .collect()
    }

    #[test]
    fn indentation_only_lines_join_with_indented_ones() {
        // journald (#159): blank lines of a multiline message keep the indentation.
        let extra = "      \n      Stack trace of thread 1:\n      #0  0x00007f f (libc.so.6)\n";
        let (_, events) = run(text_log(extra).leak());
        assert_eq!(events.len(), 10);
        assert!(events.iter().all(|e| e.schema.is_some()));
        assert_eq!(events[1].span.line, 5);
        // A dumped object (#169): its closing brackets are not indented.
        let extra = "  \"a\": {\n    \"b\": 1\n  }\n} event {\n  \"c\": 2\n}\n";
        let (_, events) = run(text_log(extra).leak());
        assert_eq!(events.len(), 10);
        assert_eq!(events[1].span.line, 8);
    }

    #[test]
    fn stack_trace_joins_previous_event() {
        let extra = "java.lang.IllegalStateException: boom\n\tat a.B.c(B.java:1)\nCaused by: x.YError\n\t... 3 more\n";
        let data = text_log(extra);
        let (_, events) = run(data.clone().leak());
        assert_eq!(events.len(), 10);
        let first = events[0].span;
        assert_eq!((first.line, first.offset), (1, 0));
        assert!(data[..first.len as usize].ends_with(b"... 3 more"));
        assert!(events.iter().all(|e| e.schema.is_some()));
        assert_eq!(events[1].span.line, 6);

        let (_, events) = discover(Input::from_reader("t", data.leak() as &[u8]).unwrap()).unwrap();
        let first = events.map(|r| r.unwrap().0).next().unwrap();
        let texts: Vec<&str> = first.iter().map(|l| l.text().unwrap()).collect();
        assert_eq!(texts[0], "2026-11-24 10:00:00 ERROR app: failed");
        assert_eq!(texts[1..], extra.lines().collect::<Vec<_>>());
    }

    #[test]
    fn continuation_without_strong_evidence_stays_raw() {
        // Exception name alone, unindented look-alikes, a blank line: no merge.
        for extra in [
            "java.lang.NullPointerException\n",
            "at least one worker is idle\n",
            "\n\tat a.B.c(B.java:1)\n",
            "   \n",
            "}\n",
        ] {
            let (_, events) = run(text_log(extra).leak());
            let n = extra.lines().count() as u64;
            let mut expected = vec![(1, true)];
            expected.extend((2..2 + n).map(|l| (l, false)));
            expected.extend((2 + n..11 + n).map(|l| (l, true)));
            // A blank line breaks the block, the indented line after it has no event to join.
            assert_eq!(lines_of(&events), expected, "{extra:?}");
            assert_eq!(events[0].span.len, 37, "{extra:?}");
        }
    }

    #[test]
    fn evidence_levels() {
        assert_eq!(evidence("\tat a.B.c(B.java:1)"), Evidence::Strong);
        assert_eq!(evidence("Caused by: java.io.IOException"), Evidence::Strong);
        assert_eq!(
            evidence("Traceback (most recent call last):"),
            Evidence::Strong
        );
        assert_eq!(evidence("... 12 more"), Evidence::Strong);
        assert_eq!(
            evidence("ZeroDivisionError: division by zero"),
            Evidence::Weak
        );
        assert_eq!(evidence("System.InvalidOperationException"), Evidence::Weak);
        assert_eq!(evidence("Error: odd"), Evidence::None);
        assert_eq!(evidence("at least one"), Evidence::None);
        assert_eq!(evidence("   "), Evidence::Weak);
        assert_eq!(evidence(""), Evidence::None);
        assert_eq!(evidence("} event {"), Evidence::Weak);
        assert_eq!(evidence("]"), Evidence::Weak);
        assert_eq!(evidence("my Error: x"), Evidence::None);
    }

    #[test]
    fn mixed_formats_get_one_schema_each() {
        let mut data = String::new();
        for i in 0..30 {
            data += &format!("2026-11-24 20:01:{i:02} INFO request {i} served\n");
            if i % 5 == 0 {
                data += &format!("{{\"event\":\"health\",\"n\":{i}}}\n");
            }
            if i % 10 == 0 {
                data += &format!("[db] {i} queries done\n");
            }
        }
        data += "\tat a.B.c(B.java:1)\n";
        let data: &'static [u8] = data.leak().as_bytes();
        let (st, events) = run(data);
        let formats: Vec<Format> = st.schemas.iter().map(|s| s.format).collect();
        assert_eq!(formats, [Format::Text, Format::JsonLines, Format::Text]);
        let ids = |line: &str| -> Vec<Option<usize>> {
            let starts: Vec<usize> = (0..data.len())
                .filter(|&i| i == 0 || data[i - 1] == b'\n')
                .filter(|&i| data[i..].starts_with(line.as_bytes()))
                .collect();
            events
                .iter()
                .filter(|e| starts.contains(&(e.span.offset as usize)))
                .map(|e| e.schema)
                .collect()
        };
        assert_eq!(ids("2026"), [Some(0); 30]);
        assert_eq!(ids("{"), [Some(1); 6]);
        assert_eq!(ids("[db]"), [Some(2); 3]);
        // The stack trace line still joins the event before it.
        assert_eq!(events.last().unwrap().span.line, 39);
    }

    /// Free text (#153): lines that begin alike are no text format, unless the beginning is
    /// evidently a header.
    #[test]
    fn free_text_gets_no_schema_from_groups() {
        let mut data = String::new();
        for i in 0..40 {
            data += &format!("MTRR map: {i} entries\nBIOS-{i}: [mem 0x{i}000] usable\n");
            data += &format!("Secure boot {i} disabled\nregistered thing number {i}\n");
        }
        let (st, events) = run(data.leak().as_bytes());
        assert_eq!(st.schemas, []);
        assert!(events.iter().all(|e| e.schema.is_none()));
        // The lines are still grouped (#96).
        let ids: Vec<_> = events.iter().map(|e| e.template).collect();
        assert!(ids[0].is_some());
        assert_eq!(ids[..4], ids[156..]);
    }

    /// Sections of a configuration file are no bracket headers (#153).
    #[test]
    fn sections_are_no_headers() {
        let mut data = String::new();
        for i in 0..20 {
            data += &format!("[[package]]\nname = \"p{i}\"\nversion = \"1.{i}\"\n\n");
        }
        let (st, _) = run(data.leak().as_bytes());
        assert_eq!(st.schemas, []);
    }

    /// Keys first seen after the sample (#91): known fields stay, the new one is an extra; a
    /// value of the wrong type still makes the line raw.
    #[test]
    fn rare_keys_outside_the_sample() {
        let mut data = String::new();
        for i in 0..crate::sample::SAMPLE_LINES {
            data += &format!("{{\"n\":{i},\"msg\":\"tick\"}}\n");
        }
        data += "{\"n\":1,\"msg\":\"tick\",\"panic\":{\"code\":7}}\n";
        data += "{\"n\":true,\"msg\":\"tick\",\"panic\":1}\n";
        let (st, events) = run(data.leak().as_bytes());
        let [.., rare, wrong] = events.as_slice() else {
            unreachable!()
        };
        assert_eq!(st.schemas[0].fields.len(), 2);
        assert_eq!(rare.schema, Some(0));
        assert_eq!(rare.template, Some(0));
        let panic = Value::Object(vec![("code".into(), Value::Int(7))]);
        assert_eq!(rare.extra, [("panic".into(), panic)]);
        assert_eq!((wrong.schema, wrong.extra.len()), (None, 0));
    }

    #[test]
    fn lines_that_stay_raw_do_not_shape_the_schema() {
        let mut data = Vec::new();
        for i in 0..20 {
            data.extend(format!("2026-11-24 20:01:{i:02} INFO {} job {i}\n", 100 + i).bytes());
            if i % 2 == 0 {
                data.extend(format!("2026-11-24 20:02:{i:02} INFO 1").bytes());
                data.push(0xff);
                data.extend(format!("{i} job {i}\n").bytes());
            }
        }
        let (st, events) =
            discover(Input::from_reader("t", data.leak() as &[u8]).unwrap()).unwrap();
        assert_eq!(events.explanation().excluded, 10);
        assert_eq!(st.schemas[0].fields[2].data_type, DataType::Int);
        let raw = events
            .filter(|e| e.as_ref().unwrap().1.schema.is_none())
            .count();
        assert_eq!(raw, 10, "the invalid lines are still events");
    }

    #[test]
    fn format_switch_within_a_file() {
        let mut data = String::new();
        for i in 0..40 {
            data += &format!("2026-11-24 20:01:{i:02} INFO job {i} done\n");
        }
        for i in 0..40 {
            data += &format!("{{\"level\":\"info\",\"job\":{i}}}\n");
        }
        let (st, events) = run(data.leak().as_bytes());
        assert_eq!(st.schemas.len(), 2);
        let ids: Vec<Option<usize>> = events.iter().map(|e| e.schema).collect();
        let (text, json) = (ids[0], ids[40]);
        assert!(text.is_some() && json.is_some() && text != json);
        assert!(ids[..40].iter().all(|&i| i == text));
        assert!(ids[40..].iter().all(|&i| i == json));
    }

    #[test]
    fn read_error_follows_pending_events() {
        let (_, mut events) =
            discover(Input::from_reader("t", &b"a=1 b=x\n"[..]).unwrap()).unwrap();
        let prefix = Lines::new(
            &b"a=1 b=x\n    at app.Job.run(Job.java:17)\n"[..],
            DEFAULT_MAX_LINE_LEN,
        )
        .map(|line| line.map(InputItem::Line));
        events.lines =
            Box::new(prefix.chain(std::iter::once(Err(io::ErrorKind::InvalidData.into()))));

        let (lines, event) = events.next().unwrap().unwrap();
        assert_eq!(event.schema, Some(0));
        assert_eq!(lines.len(), 2);
        assert_eq!(
            events.next().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(events.next().is_none());
    }

    #[test]
    fn rotation_boundary_releases_incomplete_grouped_records() {
        let valid = b"{\n  \"id\": 1\n}\n{\n  \"id\": 2\n}\n";
        let (_, mut events) = discover(Input::from_reader("t", &valid[..]).unwrap()).unwrap();
        assert!(events.grouper.is_some());
        let line = |generation| {
            move |result: io::Result<RawLine>| {
                result.map(|mut line| {
                    line.generation = Some(generation);
                    InputItem::Line(line)
                })
            }
        };
        let incomplete = Lines::new(&b"{\n  \"id\": 3\n"[..], DEFAULT_MAX_LINE_LEN).map(line(0));
        let boundary = || std::iter::once(Ok(InputItem::Boundary));
        let array = Lines::new(
            &b"[\n  {\n    \"id\": 4\n  }\n]\n"[..],
            DEFAULT_MAX_LINE_LEN,
        )
        .map(line(1));
        let object = Lines::new(&b"{\n  \"id\": 5\n}\n"[..], DEFAULT_MAX_LINE_LEN).map(line(2));
        events.lines = Box::new(
            incomplete
                .chain(boundary())
                .chain(array)
                .chain(boundary())
                .chain(object),
        );
        let mut results: Vec<_> = events
            .by_ref()
            .take(5)
            .map(|event| event.unwrap())
            .collect();
        let (_, replay) = events
            .replay(Input::from_reader("t", &valid[..]).unwrap())
            .unwrap();
        let replayed: Vec<_> = replay.map(|event| event.unwrap().1.schema).collect();
        assert_eq!(replayed, [Some(0), Some(0)]);
        results.extend(events.map(|event| event.unwrap()));
        assert_eq!(results.len(), 6);
        assert_eq!(results[0].0[0].text(), Some("{"));
        assert_eq!(results[1].0[0].text(), Some("  \"id\": 3"));
        assert_eq!(results[0].1.schema, None);
        assert_eq!(results[1].1.schema, None);
        assert_eq!(results[2].0[0].text(), Some("["));
        assert_eq!(results[2].1.schema, None);
        assert_eq!(results[3].1.values, [Some(Value::Int(4))]);
        assert_eq!((results[3].1.span.line, results[3].1.span.offset), (2, 2));
        assert_eq!(results[4].0[0].text(), Some("]"));
        assert_eq!(results[4].1.schema, None);
        assert_eq!(results[5].1.values, [Some(Value::Int(5))]);
        assert_eq!((results[5].1.span.line, results[5].1.span.offset), (1, 0));
    }

    #[test]
    fn read_ahead_preserves_text_events_and_templates_in_order() {
        let mut data = String::new();
        for i in 0..800 {
            use std::fmt::Write;
            writeln!(data, "[2026-12-04 10:00:00][INFO][app] job {i} completed").unwrap();
            if i % 23 == 0 {
                data.push_str("    at app.Job.run(Job.java:17)\n");
            }
        }
        let run = |read_ahead, limit| {
            let input = Input::from_reader("text", std::io::Cursor::new(data.clone())).unwrap();
            let (structure, mut events) = discover(input).unwrap();
            assert_eq!(structure.schemas[0].format, Format::Text);
            if read_ahead {
                events.lines = Box::new(
                    parse_ahead::ParseAhead::start(events.lines, structure.schemas[0].clone())
                        .unwrap(),
                );
            }
            let mut out = Vec::new();
            crate::output::write_events(&mut out, &structure, (&mut events).take(limit), None)
                .unwrap();
            (out, events.templates())
        };
        assert_eq!(run(false, 1), run(true, 1));
        assert_eq!(run(false, usize::MAX), run(true, usize::MAX));
    }

    #[test]
    fn follows_a_growing_file() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("loglens-follow-{}.log", std::process::id()));
        let line = |i: u32| format!("a={i} b=x\n");
        let mut file = std::fs::File::create(&path).unwrap();
        for i in 0..10 {
            file.write_all(line(i).as_bytes()).unwrap();
        }
        let (st, mut events) = follow(&path, None).unwrap();
        assert_eq!(st.schemas[0].format, Format::Logfmt);
        assert_eq!(st.source.capabilities.size, None);
        assert_eq!(st.source.modified, None);
        // The last line is released by the idle timeout, not by a following line.
        for i in 0..10 {
            assert_eq!(events.next().unwrap().unwrap().1.span.line, i + 1);
        }
        file.write_all(line(10).as_bytes()).unwrap();
        // An incomplete line waits for its newline.
        file.write_all(b"a=11").unwrap();
        let (lines, e) = events.next().unwrap().unwrap();
        assert_eq!((e.span.line, e.schema), (11, Some(0)));
        assert_eq!(lines[0].text(), Some("a=10 b=x"));
        file.write_all(b" b=y\n").unwrap();
        let (lines, _) = events.next().unwrap().unwrap();
        assert_eq!(lines[0].text(), Some("a=11 b=y"));
        drop(events);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn profiled_tail_groups_the_first_json_record_when_completed_after_startup() {
        use std::io::Write;

        let path =
            std::env::temp_dir().join(format!("loglens-empty-tail-{}.log", std::process::id()));
        let (st, _) = run(b"{\"id\":1}\n");
        for (prefix, rest) in [("", "{\n  \"id\": 2\n}\n"), ("{\n", "  \"id\": 2\n}\n")] {
            std::fs::write(&path, prefix).unwrap();
            let (_, mut events) = follow(&path, Some(st.schemas.clone())).unwrap();
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(rest.as_bytes())
                .unwrap();
            let (_, event) = events.next().unwrap().unwrap();
            assert_eq!(event.schema, Some(0));
            assert_eq!(event.values, [Some(Value::Int(2))]);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn tail_of_an_empty_file_detects_utf16_from_the_first_bytes() {
        use std::io::Write;

        for (name, bom, bytes) in [
            ("le", [0xff, 0xfe], u16::to_le_bytes as fn(u16) -> [u8; 2]),
            ("be", [0xfe, 0xff], u16::to_be_bytes),
        ] {
            let path = std::env::temp_dir()
                .join(format!("loglens-tail-{name}-{}.log", std::process::id()));
            let mut file = std::fs::File::create(&path).unwrap();
            let (st, _) = run(b"{\"a\":1}\n");
            let (_, mut events) = follow(&path, Some(st.schemas)).unwrap();
            // The byte order mark arrives in pieces.
            file.write_all(&bom[..1]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            file.write_all(&bom[1..]).unwrap();
            let text = "{\"a\":2}\n{\"a\":3}\n";
            let text: Vec<u8> = text.encode_utf16().flat_map(bytes).collect();
            file.write_all(&text).unwrap();
            for (line, text, offset) in [(1, "{\"a\":2}", 0), (2, "{\"a\":3}", 18)] {
                let (lines, event) = events.next().unwrap().unwrap();
                assert_eq!(lines[0].text(), Some(text), "{name}");
                assert_eq!(event.schema, Some(0), "{name}");
                assert_eq!(
                    (event.span.line, event.span.offset),
                    (line, offset),
                    "{name}"
                );
            }
            drop(events);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_live_source_with_a_broken_first_record_still_groups() {
        let (st, _) = run(b"{\"a\":1}\n");
        let data = format!("{{\n  oops\n}}\n{}", "{\n  \"a\": 2\n}\n".repeat(20));
        let input = Input::from_reader("live", std::io::Cursor::new(data.into_bytes())).unwrap();
        let (_, events) = with_schemas(input, st.schemas).unwrap();
        let structured = events.filter(|e| e.as_ref().unwrap().1.schema == Some(0));
        assert_eq!(structured.count(), 20);
    }

    #[test]
    fn a_one_line_record_in_an_array_does_not_decide_live_grouping() {
        // Found by fuzzing: discovery and a profile replay of the same stream must agree.
        let data = b"[\n{}\n{\"c\"}\n{\n{\"\":\"-\"}";
        let (st, found) = run(data);
        let input = Input::from_reader("live", std::io::Cursor::new(data.to_vec())).unwrap();
        let (_, replay) = with_schemas(input, st.schemas).unwrap();
        let replay: Vec<_> = replay.map(|e| e.unwrap().1.schema).collect();
        assert_eq!(replay, found.iter().map(|e| e.schema).collect::<Vec<_>>());
    }

    #[test]
    fn tail_emits_a_lone_blank_line() {
        let path =
            std::env::temp_dir().join(format!("loglens-tail-blank-{}.log", std::process::id()));
        std::fs::write(&path, "").unwrap();
        let (_, mut events) = follow(&path, Some(Vec::new())).unwrap();
        std::fs::write(&path, "\n").unwrap();
        // Blocks until the line arrives, like the other follow tests.
        let (lines, _) = events.next().unwrap().unwrap();
        assert_eq!(lines[0].text(), Some(""));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn profiled_tail_of_an_empty_file_groups_multiline_xml() {
        let path =
            std::env::temp_dir().join(format!("loglens-tail-xml-{}.log", std::process::id()));
        let data = br#"<Events>
  <Event xmlns="http://schemas.microsoft.com/win/2004/08/events/event">
    <System><EventID>1</EventID></System>
  </Event>
  <Event xmlns="http://schemas.microsoft.com/win/2004/08/events/event">
    <System><EventID>2</EventID></System>
  </Event>
</Events>
"#;
        let (st, _) = run(data);
        std::fs::write(&path, "").unwrap();
        let (_, events) = follow(&path, Some(st.schemas)).unwrap();
        std::fs::write(&path, data).unwrap();
        assert_eq!(
            events
                .take(4)
                .map(|item| item.unwrap().1.schema)
                .collect::<Vec<_>>(),
            [None, Some(0), Some(0), None]
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn follows_only_regular_uncompressed_files() {
        let path = std::env::temp_dir().join(format!("loglens-follow-{}.gz", std::process::id()));
        std::fs::write(
            &path,
            [
                0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        )
        .unwrap();
        let err = follow(&path, None).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        std::fs::remove_file(&path).unwrap();
    }
}

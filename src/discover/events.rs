//! Streams events from detected or supplied schemas.

use std::collections::VecDeque;
use std::io;

use super::{
    EventParser, Evidence, Explanation, GROUP_PEEK_BYTES, GROUP_PEEK_LINES, Grouping, InputItem,
    RawReason, complete_xml, evidence, group, parse_ahead, profile_events, record_line,
};
use crate::drain::Drain;
use crate::format;
use crate::input::Input;
use crate::lines::RawLine;
use crate::model::{DataType, Event, Format, Span, Structure, Template, Validation, Value};
use crate::records::{Grouper, MAX_RECORD_BYTES, MAX_RECORD_LINES, Step, Syntax};
use crate::{text, tokens};

#[derive(Default)]
struct XmlProbe {
    lines: Vec<RawLine>,
    checked_on_idle: usize,
}

/// A standalone .NET Simple Console header (#410). The formatter gives all
/// rendered body lines six spaces of padding, including lines containing colons.
fn simple_console_header(line: &str) -> bool {
    let Some((prefix, category_id)) = line.rsplit_once(": ") else {
        return false;
    };
    let Some((category, id)) = category_id
        .strip_suffix(']')
        .and_then(|s| s.rsplit_once('['))
    else {
        return false;
    };
    if category.is_empty()
        || category.contains(['[', ']', ':'])
        || category.chars().any(char::is_whitespace)
        || id.parse::<i32>().is_err()
    {
        return false;
    }
    let header = text::tokenize(prefix);
    let level = match header.as_slice() {
        [level] => level,
        [time, level] if tokens::classify(time.value(prefix)) == DataType::Timestamp => level,
        _ => return false,
    };
    matches!(
        level.value(prefix),
        "trce" | "dbug" | "info" | "warn" | "fail" | "crit"
    )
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
    mine_templates: bool,
    /// Last structured event; continuation lines may still extend it.
    last: Option<(Vec<RawLine>, Event)>,
    /// Unparsed lines after `last` that may continue it.
    block: Vec<RawLine>,
    block_bytes: usize,
    ready: VecDeque<io::Result<(Vec<RawLine>, Event)>>,
    explanation: Explanation,
    rejected_text: Vec<Validation>,
    /// Joins pretty-printed JSON records (#182); `record` holds the lines of the open one.
    grouper: Option<Grouper>,
    initial_grouper: Option<Grouper>,
    pending_json_group: bool,
    /// First lines of a followed XML generation, until its record grouping is decided (#377).
    held: Option<XmlProbe>,
    /// Lines to reprocess after detecting XML grouping, followed by any boundary or error.
    buffered: VecDeque<io::Result<InputItem>>,
    record: Vec<RawLine>,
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
    pub(super) fn new(
        parsers: Vec<EventParser>,
        lines: Box<dyn Iterator<Item = io::Result<InputItem>>>,
        grouper: Option<Grouper>,
        explanation: Explanation,
        rejected_text: Vec<Validation>,
    ) -> Self {
        let mut events = Self {
            lines,
            parsers,
            active_layouts: Vec::new(),
            drain: Drain::default(),
            mine_templates: true,
            last: None,
            block: Vec::new(),
            block_bytes: 0,
            ready: VecDeque::new(),
            explanation,
            rejected_text,
            grouper,
            initial_grouper: grouper,
            pending_json_group: false,
            held: None,
            buffered: VecDeque::new(),
            record: Vec::new(),
        };
        events.reset_layouts();
        events
    }

    /// Switch the startup snapshot to a live reader and finish detecting record grouping.
    pub(super) fn attach_live_reader(
        &mut self,
        lines: Box<dyn Iterator<Item = io::Result<InputItem>>>,
        format: Option<Format>,
    ) {
        // The snapshot may end midway through the first JSON record.
        self.pending_json_group = self.grouper.is_none() && format == Some(Format::JsonLines);
        // XML needs more than the first line to tell where its records are.
        self.held = (self.grouper.is_none() && format == Some(Format::Xml)).then(XmlProbe::default);
        self.lines = lines;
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
        let mut held = self.held.take().expect("active XML probe");
        let idle = matches!(&next, Some(Err(error)) if error.kind() == io::ErrorKind::WouldBlock);
        if idle && held.lines.len() == held.checked_on_idle {
            self.held = Some(held);
            return;
        }
        let texts: Vec<_> = held.lines.iter().map(record_line).collect();
        self.grouper = group(&texts, false).filter(|g| g.syntax == Syntax::Xml);
        // A writer may pause before the first record provides enough grouping evidence.
        if idle
            && self.grouper.is_none()
            && texts
                .iter()
                .flatten()
                .map(|(text, _)| text.trim())
                .find(|text| !text.is_empty())
                .is_some_and(|text| Syntax::candidate(text, complete_xml) == Some(Syntax::Xml))
        {
            held.checked_on_idle = held.lines.len();
            self.held = Some(held);
            return;
        }
        if matches!(
            held.lines.first().and_then(RawLine::generation),
            None | Some(0)
        ) {
            self.initial_grouper = self.grouper;
        }
        self.buffered
            .extend(held.lines.into_iter().map(|line| Ok(InputItem::Line(line))));
        self.buffered.extend(next);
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

    /// Skip template mining for subsequent events, e.g. when only checking profile fit.
    /// This leaves field extraction and multiline grouping unchanged.
    pub fn without_templates(mut self) -> Self {
        self.mine_templates = false;
        self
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

    /// Text headers discarded because their held-out fit was below the detection bar.
    pub fn rejected_text(&self) -> &[Validation] {
        &self.rejected_text
    }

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

    fn parse_line(&mut self, line: RawLine, precomputed: Option<Event>) {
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
        // In declared CSV and fixed-width layouts, indentation is part of the row syntax.
        let may_continue = self.last.as_ref().is_some_and(|(_, event)| {
            event.schema.is_some_and(|id| {
                let schema = &self.parsers[id].schema;
                schema.format != Format::FixedWidth && !format::csv::has_directive(&schema.parser)
            })
        }) && text.is_some_and(|t| evidence(t) != Evidence::None);
        let event = match precomputed {
            Some(event) => event.schema.is_some().then_some(event),
            None => text
                .and_then(|t| self.select_schema(t, line.span, may_continue, &self.active_layouts)),
        };
        let event = event.filter(|event| {
            let console_body = may_continue
                && text.is_some_and(|t| t.starts_with("      "))
                && self.last.as_ref().is_some_and(|(previous, head)| {
                    event.schema == head.schema
                        && head
                            .schema
                            .is_some_and(|id| self.parsers[id].schema.format == Format::Text)
                        && previous[0].text().is_some_and(simple_console_header)
                });
            !console_body
        });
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
            return;
        };
        self.mine_message(&mut event);
        self.flush();
        self.last = Some((vec![line], event));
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
                    && parser.schema.format != Format::FixedWidth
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
        self.raw_diagnostic(line).to_string()
    }

    /// The structured reason behind [`Self::raw_reason`], without formatting it.
    pub fn raw_diagnostic(&self, line: &RawLine) -> RawReason {
        if self.parsers.is_empty() {
            return RawReason::NoSchema;
        }
        if line.truncated() {
            return RawReason::OverLimit;
        }
        let Some(text) = line.text() else {
            return RawReason::InvalidEncoding;
        };
        if text.trim().is_empty() {
            return RawReason::Blank;
        }
        if self.grouper.is_some() {
            return RawReason::Multiline;
        }
        let mut reasons = Vec::new();
        for parser in &self.parsers {
            let Some(record) = parser.parser.parse(text) else {
                continue;
            };
            let record = format::correct(&parser.schema, record);
            reasons.push(match format::fit(&parser.schema, record, None) {
                Err(Some(error)) => RawReason::Schema(error),
                Err(None) => RawReason::UnknownFields,
                Ok(_) => RawReason::InactiveLayout,
            });
        }
        reasons.dedup();
        match reasons.len() {
            0 => RawReason::Unrecognized,
            1 => reasons.remove(0),
            _ => RawReason::MultipleSchemas,
        }
    }

    fn mine_message(&mut self, event: &mut Event) {
        if self.mine_templates
            && let Some(id) = event.schema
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
            let item = self.buffered.pop_front().or_else(|| self.lines.next());
            // The writer paused or ended: decide the grouping on what there is.
            if !matches!(item, Some(Ok(InputItem::Line(_) | InputItem::Parsed(..))))
                && self
                    .held
                    .as_ref()
                    .is_some_and(|held| !held.lines.is_empty())
            {
                self.decide_grouping(item);
                continue;
            }
            let (line, precomputed) = match item {
                Some(Ok(InputItem::Line(line))) => (line, None),
                Some(Ok(InputItem::Parsed(line, event))) => (line, Some(event)),
                Some(Ok(InputItem::Boundary)) => {
                    self.finish_segment();
                    let format = self.parsers.first().map(|parser| parser.schema.format);
                    self.pending_json_group = format == Some(Format::JsonLines);
                    self.held = (format == Some(Format::Xml)).then(XmlProbe::default);
                    self.grouper = self
                        .initial_grouper
                        .filter(|_| !self.pending_json_group && self.held.is_none());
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
            if let Some(XmlProbe { lines: held, .. }) = &mut self.held {
                if held.is_empty()
                    && record_line(&line).is_some_and(|(text, _)| complete_xml(text.trim()))
                {
                    self.held = None;
                } else {
                    held.push(line);
                    let bytes: usize = held.iter().map(|line| line.bytes.len()).sum();
                    if held.len() >= GROUP_PEEK_LINES || bytes > GROUP_PEEK_BYTES {
                        self.decide_grouping(None);
                    }
                    continue;
                }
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
                    .filter(|t| self.mine_templates && !line.truncated() && !t.trim().is_empty())
                    .and_then(|t| self.drain.add(t));
                return Some(Ok((vec![line], event)));
            }
            self.parse_line(line, precomputed);
        }
        self.ready.pop_front()
    }
}

#[cfg(test)]
mod tests;

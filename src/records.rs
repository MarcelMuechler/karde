//! Records over several lines (#182, #149): pretty-printed JSON (a stream of objects, or an
//! array of them), XML (elements or root children), and MySQL slow-query records (#172).
//!
//! Line based, so spans stay exact and nothing is dropped: a record starts on a line at the
//! record depth or at a header. Lines outside records (`[`, `]`, the root
//! element's tags, an XML declaration) stay single lines. Brackets in JSON strings and markup in
//! XML comments, CDATA and attribute values are not counted.

use crate::format::mysql_slow::{self, Header};
use crate::format::xml::{WINDOWS_EVENT_NAMESPACE, windows_event_wrapper};

/// The syntax that determines record boundaries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Syntax {
    Json,
    Xml,
    MysqlSlow,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grouper {
    pub syntax: Syntax,
    /// Depth of the records: 1 inside a top-level array or root element.
    base: i64,
    depth: i64,
    /// XML scanner state carried over line ends.
    xml: Scan,
    record_lines: usize,
    record_bytes: usize,
    rejecting_record: bool,
    slow: SlowState,
    slow_has_named_header: bool,
}

impl Syntax {
    pub(crate) fn candidate(first: &str, complete_xml: impl Fn(&str) -> bool) -> Option<Self> {
        match first {
            "[" => Some(Self::Json),
            _ if first.starts_with('{') && json_nesting(first) > 0 => Some(Self::Json),
            _ if mysql_slow::header(first).is_some() || mysql_slow::timing_header(first) => {
                Some(Self::MysqlSlow)
            }
            _ if first.starts_with('<') && !complete_xml(first) => Some(Self::Xml),
            _ => None,
        }
    }
}

/// What a line is to the record it belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    Outside,
    Open,
    Inside,
    Close,
    /// A record on one line, e.g. an array element `{"a": 1},`.
    Whole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlowState {
    Outside,
    ExpectUser,
    Open,
}

pub(crate) struct Transition {
    /// A header-delimited record may end just before the current line.
    pub ends_previous: bool,
    pub step: Option<Step>,
}

impl Grouper {
    fn new(syntax: Syntax, base: i64) -> Self {
        Self {
            syntax,
            base,
            depth: 0,
            xml: Scan::Text,
            record_lines: 0,
            record_bytes: 0,
            rejecting_record: false,
            slow: SlowState::Outside,
            slow_has_named_header: false,
        }
    }

    /// How input groups into records, from its first lines (the same in a discovery and a
    /// profile run): a first non-blank line `[` or an unfinished object is a JSON candidate.
    /// XML markup that is not one complete element (`complete`, else it is one
    /// element per line, #137) is XML, whose records are the top-level elements if the first
    /// one closes within `head`, else the children of a root element.
    pub fn detect(head: &[&str], complete: impl Fn(&str) -> bool) -> Option<Self> {
        let first = head
            .iter()
            .map(|line| line.trim())
            .find(|line| !line.is_empty() && !mysql_slow::is_preamble(line))?;
        match Syntax::candidate(first, complete)? {
            Syntax::Json => Some(Self::new(Syntax::Json, i64::from(first == "["))),
            Syntax::MysqlSlow => Some(Self::mysql_slow()),
            Syntax::Xml => {
                let mut top = Self::new(Syntax::Xml, 0);
                let close = head
                    .iter()
                    .position(|t| matches!(top.step(t), Step::Close | Step::Whole));
                let base = match close {
                    None => 1,
                    Some(end) => {
                        let root = &head[..=end];
                        i64::from(
                            root.iter()
                                .any(|line| line.contains(WINDOWS_EVENT_NAMESPACE))
                                && windows_event_wrapper(&root.join("\n")),
                        )
                    }
                };
                Some(Self::new(Syntax::Xml, base))
            }
        }
    }

    pub(crate) fn mysql_slow() -> Self {
        Self::new(Syntax::MysqlSlow, 0)
    }

    fn step_slow(&mut self, line: &str) -> Step {
        if mysql_slow::is_preamble(line) {
            self.slow = SlowState::Outside;
            self.slow_has_named_header = false;
            return Step::Outside;
        }
        let was = self.slow;
        match mysql_slow::header(line) {
            Some(Header::Time(_, user)) => {
                self.slow_has_named_header = true;
                self.slow = if user.is_some() {
                    SlowState::Open
                } else {
                    SlowState::ExpectUser
                };
                Step::Open
            }
            Some(Header::User(_)) => {
                self.slow_has_named_header = true;
                self.slow = SlowState::Open;
                if was == SlowState::ExpectUser {
                    Step::Inside
                } else {
                    Step::Open
                }
            }
            None if !self.slow_has_named_header && mysql_slow::timing_header(line) => {
                self.slow = SlowState::Open;
                Step::Open
            }
            None if was == SlowState::Outside => Step::Outside,
            None => {
                self.slow = SlowState::Open;
                Step::Inside
            }
        }
    }

    pub(crate) fn finish_at_eof(&self) -> bool {
        self.slow != SlowState::Outside && !self.rejecting_record
    }

    pub fn step(&mut self, line: &str) -> Step {
        let before = self.depth;
        let starts_in_text = self.xml == Scan::Text;
        let n = match self.syntax {
            Syntax::Json => json_nesting(line),
            Syntax::Xml => self.xml.nesting(line),
            Syntax::MysqlSlow => return self.step_slow(line),
        };
        self.depth = (self.depth + n).max(0);
        let starts = match self.syntax {
            Syntax::Json => line.trim_start().starts_with('{'),
            Syntax::Xml => {
                let t = line.trim_start();
                starts_in_text
                    && t.starts_with('<')
                    && !t.starts_with("</")
                    && !t.starts_with("<?")
                    && !t.starts_with("<!")
            }
            Syntax::MysqlSlow => unreachable!(),
        };
        match (before == self.base, before > self.base) {
            (true, _) if self.depth > self.base => Step::Open,
            (true, _) if starts => Step::Whole,
            (false, true) if self.depth <= self.base => {
                // A malformed record resynchronizes at the next top-level line.
                self.depth = self.base.min(self.depth);
                Step::Close
            }
            (false, true) => Step::Inside,
            _ => {
                // A stray closing bracket of a record cut off at the start (a sample region)
                // does not leave the array; only its own `]` does.
                if self.syntax == Syntax::Json
                    && self.depth < self.base
                    && !matches!(line.trim(), "" | "]")
                {
                    self.depth = self.base;
                }
                Step::Outside
            }
        }
    }

    /// Advance with the original byte count. An unreadable or oversized line rejects the
    /// pending record, so sampling and streaming resume in the same parser state.
    pub(crate) fn step_line(&mut self, line: Option<(&str, usize)>) -> Transition {
        let Some((text, bytes)) = line else {
            self.reset();
            return Transition {
                ends_previous: false,
                step: None,
            };
        };
        let open_slow_record = self.slow != SlowState::Outside;
        let step = self.step(text);
        let ends_previous = open_slow_record && matches!(step, Step::Open | Step::Outside);
        if ends_previous {
            self.clear_record_size();
            self.rejecting_record = false;
        }
        let step = self.bounded_step(step, bytes);
        Transition {
            ends_previous,
            step,
        }
    }

    fn bounded_step(&mut self, step: Step, bytes: usize) -> Option<Step> {
        if self.rejecting_record {
            // Keep scanning the syntax so a nested element cannot become a new record.
            self.rejecting_record = step != Step::Close;
            return None;
        }
        if step == Step::Outside {
            return Some(step);
        }

        self.record_lines += 1;
        self.record_bytes += bytes;
        let over_limit =
            self.record_lines > MAX_RECORD_LINES || self.record_bytes > MAX_RECORD_BYTES;
        if over_limit || matches!(step, Step::Close | Step::Whole) {
            self.clear_record_size();
        }
        if over_limit {
            self.rejecting_record = matches!(step, Step::Open | Step::Inside);
            return None;
        }
        Some(step)
    }

    fn clear_record_size(&mut self) {
        self.record_lines = 0;
        self.record_bytes = 0;
    }

    /// Forgets an unfinished record (it was too long, or unreadable).
    pub fn reset(&mut self) {
        self.depth = self.depth.min(self.base);
        self.xml = Scan::Text;
        self.clear_record_size();
        self.rejecting_record = false;
        self.slow = SlowState::Outside;
    }

    /// The text of a record from its lines: the separator after a JSON array element is dropped.
    pub fn text<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
        let text = lines.into_iter().collect::<Vec<_>>().join("\n");
        let trimmed = text.trim_end();
        trimmed.strip_suffix(',').unwrap_or(trimmed).to_string()
    }
}

pub(crate) const MAX_RECORD_LINES: usize = 1000;
pub(crate) const MAX_RECORD_BYTES: usize = 1024 * 1024;

/// The lines of `texts` joined into records; lines outside records are left out.
pub fn records(grouper: Grouper, texts: &[&str]) -> Vec<String> {
    bounded_records(
        grouper,
        texts.iter().map(|&text| Some((text, text.len()))),
        true,
    )
}

pub(crate) fn bounded_records<'a>(
    mut grouper: Grouper,
    lines: impl IntoIterator<Item = Option<(&'a str, usize)>>,
    eof: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut open: Vec<&str> = Vec::new();
    for line in lines {
        let transition = grouper.step_line(line);
        if transition.ends_previous && !open.is_empty() {
            out.push(Grouper::text(open.drain(..)));
        }
        let Some(step) = transition.step else {
            open.clear();
            continue;
        };
        let (text, _) = line.unwrap();
        match step {
            Step::Outside => open.clear(),
            Step::Whole => {
                open.clear();
                out.push(Grouper::text([text]));
            }
            Step::Open => {
                open.clear();
                open.push(text);
            }
            Step::Inside => open.push(text),
            Step::Close => {
                open.push(text);
                out.push(Grouper::text(open.drain(..)));
            }
        }
    }
    if eof && grouper.finish_at_eof() && !open.is_empty() {
        out.push(Grouper::text(open));
    }
    out
}

/// Opened minus closed brackets of a line, outside strings.
fn json_nesting(line: &str) -> i64 {
    let (mut n, mut string, mut escaped) = (0, false, false);
    for b in line.bytes() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if string => escaped = true,
            b'"' => string = !string,
            b'{' | b'[' if !string => n += 1,
            b'}' | b']' if !string => n -= 1,
            _ => {}
        }
    }
    n
}

/// Where an XML scan is; tags, comments and CDATA may span lines.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Scan {
    Text,
    /// Inside a start tag (`<a …`), or an end tag; with the quote of an attribute value.
    Tag {
        end: bool,
        quote: Option<u8>,
    },
    /// Inside `<!-- -->`, `<![CDATA[ ]]>`, `<? ?>` or `<!DOCTYPE >`: until this terminator.
    Skip(&'static [u8]),
}

impl Scan {
    /// Opened minus closed elements of a line; a self-closing element counts as nothing.
    fn nesting(&mut self, line: &str) -> i64 {
        let b = line.as_bytes();
        let (mut n, mut i) = (0, 0);
        while i < b.len() {
            match *self {
                Scan::Skip(end) => match find(&b[i..], end) {
                    Some(k) => {
                        i += k + end.len();
                        *self = Scan::Text;
                    }
                    None => return n,
                },
                Scan::Tag {
                    end,
                    quote: Some(q),
                } => {
                    if b[i] == q {
                        *self = Scan::Tag { end, quote: None };
                    }
                    i += 1;
                }
                Scan::Tag { end, quote: None } => {
                    match b[i] {
                        q @ (b'"' | b'\'') => {
                            *self = Scan::Tag {
                                end,
                                quote: Some(q),
                            }
                        }
                        b'>' => {
                            if end || (i > 0 && b[i - 1] == b'/') {
                                n -= 1;
                            }
                            *self = Scan::Text;
                        }
                        _ => {}
                    }
                    i += 1;
                }
                Scan::Text => {
                    let Some(k) = b[i..].iter().position(|&c| c == b'<') else {
                        return n;
                    };
                    i += k;
                    let rest = &b[i..];
                    let (state, skip) = if rest.starts_with(b"<!--") {
                        (Scan::Skip(b"-->"), 4)
                    } else if rest.starts_with(b"<![CDATA[") {
                        (Scan::Skip(b"]]>"), 9)
                    } else if rest.starts_with(b"<?") {
                        (Scan::Skip(b"?>"), 2)
                    } else if rest.starts_with(b"<!") {
                        (Scan::Skip(b">"), 2)
                    } else if rest.starts_with(b"</") {
                        (
                            Scan::Tag {
                                end: true,
                                quote: None,
                            },
                            2,
                        )
                    } else {
                        n += 1;
                        (
                            Scan::Tag {
                                end: false,
                                quote: None,
                            },
                            1,
                        )
                    };
                    *self = state;
                    i += skip;
                }
            }
        }
        n
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(g: &mut Grouper, text: &str) -> Vec<Step> {
        text.lines().map(|l| g.step(l)).collect()
    }

    #[test]
    fn pretty_printed_json() {
        use Step::*;
        let array = "[\n  {\n    \"a\": \"}{[\",\n    \"b\": [1, {\"c\": 2}]\n  },\n  {\"a\": 2},\n  {\n  }\n]";
        let mut g = Grouper::detect(&["", "["], |_| false).unwrap();
        assert_eq!(
            steps(&mut g, array),
            [
                Outside, Open, Inside, Inside, Close, Whole, Open, Close, Outside
            ]
        );
        let mut g = Grouper::detect(&["{"], |_| false).unwrap();
        assert_eq!(
            steps(&mut g, "{\n  \"a\": 1\n}\n{\n  \"a\": 2\n}"),
            [Open, Inside, Close, Open, Inside, Close]
        );
        assert_eq!(Grouper::detect(&[r#"{"a": 1}"#], |_| false), None);
        assert_eq!(
            Grouper::text(["  {", "    \"a\": 1", "  },"]),
            "  {\n    \"a\": 1\n  }"
        );
        // A sample region starting inside a record resynchronizes.
        let mut g = Grouper::detect(&["["], |_| false).unwrap();
        assert_eq!(
            steps(&mut g, "[\n    \"x\": 1\n  },\n  {"),
            [Outside, Outside, Outside, Open]
        );
    }

    #[test]
    fn clipped_named_mysql_record_cannot_start_at_its_timing_line() {
        let mut g = Grouper::mysql_slow();
        let header = "# User@Host: reader[reader] @ localhost []";
        let timing = "# Query_time: 2  Lock_time: 0  Rows_sent: 1  Rows_examined: 5";
        assert_eq!(
            g.step_line(Some((header, header.len()))).step,
            Some(Step::Open)
        );
        let _ = g.step_line(None);
        assert_eq!(
            g.step_line(Some((timing, timing.len()))).step,
            Some(Step::Outside)
        );
    }

    #[test]
    fn xml_elements_and_root_children() {
        use Step::*;
        // Elements without a root (log4j XMLLayout), with CDATA and a comment holding markup.
        let log4j = "<log4j:event logger=\"a\" level=\"INFO\">\n<log4j:message><![CDATA[x < y </b>]]></log4j:message>\n</log4j:event>\n<!-- <c> -->\n<log4j:event logger=\"b\"\n  level=\"WARN\"><log4j:message>m</log4j:message></log4j:event>";
        let lines: Vec<&str> = log4j.lines().collect();
        let mut g = Grouper::detect(&lines, |_| false).unwrap();
        assert_eq!(g.base, 0);
        assert_eq!(
            steps(&mut g, log4j),
            [Open, Inside, Close, Outside, Open, Close]
        );
        // Children of a root element (Windows Event Viewer export); self-closing tags.
        let events = "<?xml version=\"1.0\"?>\n<Events>\n  <Event>\n    <System><Level>4</Level><TimeCreated SystemTime=\"x>y\"/></System>\n  </Event>\n  <Event><System/></Event>\n</Events>";
        let lines: Vec<&str> = events.lines().collect();
        // Within these lines the root closes: the head must not reach the end of a document.
        let mut g = Grouper::detect(&lines[..6], |_| false).unwrap();
        assert_eq!(g.base, 1);
        assert_eq!(
            steps(&mut g, events),
            [Outside, Outside, Open, Inside, Close, Whole, Outside]
        );
        // One complete element per line is #137, not grouped.
        assert_eq!(Grouper::detect(&["<e a=\"1\"/>"], |_| true), None);
    }
}

//! Records over several lines (#182, #149): pretty-printed JSON (a stream of objects, or an
//! array of them) and XML (elements without a root, or the children of one root element).
//!
//! Line based, so spans stay exact and nothing is dropped: a record starts on a line at the
//! record depth and ends on the line that closes it; lines outside records (`[`, `]`, the root
//! element's tags, an XML declaration) stay single lines. Brackets in JSON strings and markup in
//! XML comments, CDATA and attribute values are not counted.

/// The syntax whose nesting is counted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Syntax {
    Json,
    Xml,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grouper {
    pub syntax: Syntax,
    /// Depth of the records: 1 inside a top-level array or root element.
    base: i64,
    depth: i64,
    /// XML scanner state carried over line ends.
    xml: Scan,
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

impl Grouper {
    fn new(syntax: Syntax, base: i64) -> Self {
        Self {
            syntax,
            base,
            depth: 0,
            xml: Scan::Text,
        }
    }

    /// Ways to group input whose first non-blank line opens a document over several lines: a
    /// lone `[` or `{` (JSON Lines never starts like that), or XML markup that is not one
    /// complete element (`complete`, else it is one element per line, #137).
    pub fn candidates(first: &str, complete: impl Fn(&str) -> bool) -> Vec<Self> {
        let t = first.trim();
        match t {
            "[" => vec![Self::new(Syntax::Json, 1)],
            "{" => vec![Self::new(Syntax::Json, 0)],
            _ if t.starts_with('<') && !complete(t) => {
                vec![Self::new(Syntax::Xml, 0), Self::new(Syntax::Xml, 1)]
            }
            _ => Vec::new(),
        }
    }

    pub fn step(&mut self, line: &str) -> Step {
        let before = self.depth;
        let n = match self.syntax {
            Syntax::Json => json_nesting(line),
            Syntax::Xml => self.xml.nesting(line),
        };
        self.depth = (self.depth + n).max(0);
        let starts = match self.syntax {
            Syntax::Json => line.trim_start().starts_with('{'),
            Syntax::Xml => {
                let t = line.trim_start();
                t.starts_with('<')
                    && !t.starts_with("</")
                    && !t.starts_with("<?")
                    && !t.starts_with("<!")
            }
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
                if self.syntax == Syntax::Json && self.depth < self.base && line.trim() != "]" {
                    self.depth = self.base;
                }
                Step::Outside
            }
        }
    }

    /// Forgets an unfinished record (it was too long, or unreadable).
    pub fn reset(&mut self) {
        self.depth = self.depth.min(self.base);
        self.xml = Scan::Text;
    }

    /// The text of a record from its lines: the separator after a JSON array element is dropped.
    pub fn text<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
        let text = lines.into_iter().collect::<Vec<_>>().join("\n");
        let trimmed = text.trim_end();
        trimmed.strip_suffix(',').unwrap_or(trimmed).to_string()
    }

    /// The candidate with the most records of `texts` that nearly all `parse` (the first on a
    /// tie), with those records: a whole document parses, too, but as one record.
    pub fn choose(
        candidates: Vec<Self>,
        texts: &[&str],
        parses: impl Fn(&str) -> bool,
    ) -> Option<(Self, Vec<String>)> {
        let mut best: Option<(Self, Vec<String>)> = None;
        for g in candidates {
            let records = records(g, texts);
            let ok = records.iter().filter(|r| parses(r)).count();
            // ponytail: same share as format detection's MIN_SCORE.
            let fits = !records.is_empty() && ok as f32 >= 0.9 * records.len() as f32;
            if fits && best.as_ref().is_none_or(|(_, b)| records.len() > b.len()) {
                best = Some((g, records));
            }
        }
        best
    }
}

/// The lines of `texts` joined into records; lines outside records are left out.
pub fn records(mut grouper: Grouper, texts: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut open: Vec<&str> = Vec::new();
    for &t in texts {
        match grouper.step(t) {
            Step::Outside => open.clear(),
            Step::Whole => out.push(Grouper::text([t])),
            Step::Open => {
                open.clear();
                open.push(t);
            }
            Step::Inside => open.push(t),
            Step::Close => {
                open.push(t);
                out.push(Grouper::text(open.drain(..)));
            }
        }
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
                            if !end && i > 0 && b[i - 1] == b'/' {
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
                    } else if rest.starts_with(b"<?") || rest.starts_with(b"<!") {
                        (Scan::Skip(b">"), 2)
                    } else if rest.starts_with(b"</") {
                        n -= 1;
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
        let mut g = Grouper::candidates("[", |_| false)[0];
        assert_eq!(
            steps(&mut g, array),
            [
                Outside, Open, Inside, Inside, Close, Whole, Open, Close, Outside
            ]
        );
        let mut g = Grouper::candidates("{", |_| false)[0];
        assert_eq!(
            steps(&mut g, "{\n  \"a\": 1\n}\n{\n  \"a\": 2\n}"),
            [Open, Inside, Close, Open, Inside, Close]
        );
        assert!(Grouper::candidates(r#"{"a": 1}"#, |_| false).is_empty());
        assert_eq!(
            Grouper::text(["  {", "    \"a\": 1", "  },"]),
            "  {\n    \"a\": 1\n  }"
        );
        // A sample region starting inside a record resynchronizes.
        let mut g = Grouper::candidates("[", |_| false)[0];
        assert_eq!(
            steps(&mut g, "[\n    \"x\": 1\n  },\n  {"),
            [Outside, Outside, Outside, Open]
        );
    }

    #[test]
    fn xml_elements_and_root_children() {
        use Step::*;
        // Elements without a root (log4j XMLLayout), with CDATA and a comment holding markup.
        let log4j = "<log4j:event logger=\"a\" level=\"INFO\">\n<log4j:message><![CDATA[x < y </b>]]></log4j:message>\n</log4j:event>\n<!-- <c> -->\n<log4j:event logger=\"b\"\n  level=\"WARN\"><log4j:message>m</log4j:message></log4j:event>";
        let mut g = Grouper::candidates("<log4j:event logger=\"a\" level=\"INFO\">", |_| false)[0];
        assert_eq!(
            steps(&mut g, log4j),
            [Open, Inside, Close, Outside, Open, Close]
        );
        // Children of a root element (Windows Event Viewer export); self-closing tags.
        let events = "<?xml version=\"1.0\"?>\n<Events>\n  <Event>\n    <System><Level>4</Level><TimeCreated SystemTime=\"x>y\"/></System>\n  </Event>\n  <Event><System/></Event>\n</Events>";
        let mut g = Grouper::candidates("<?xml version=\"1.0\"?>", |_| false)[1];
        assert_eq!(
            steps(&mut g, events),
            [Outside, Outside, Open, Inside, Close, Whole, Outside]
        );
        // One complete element per line is #137, not grouped.
        assert!(Grouper::candidates("<e a=\"1\"/>", |_| true).is_empty());
    }

    #[test]
    fn choose_the_candidate_whose_records_parse() {
        let texts = [
            "<Events>",
            "  <Event>",
            "    <A>1</A>",
            "  </Event>",
            "  <Event><A>2</A></Event>",
            "</Events>",
        ];
        let candidates = Grouper::candidates(texts[0], |_| false);
        // As one record the root is unfinished in a sample; its children parse.
        let (g, records) = Grouper::choose(candidates, &texts, |r| {
            r.trim_start().starts_with("<Event>")
        })
        .unwrap();
        assert_eq!((g.base, records.len()), (1, 2));
    }
}

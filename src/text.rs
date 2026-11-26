//! Structure discovery for unknown text logs (#7): header fields and where the message starts.
//!
//! Works on the first [`MAX_HEADER_TOKENS`] tokens of a line. Fields are delimited by structure
//! (brackets, separators, a trailing `:`), not only by spaces.

use std::collections::{HashMap, HashSet};
use std::mem::discriminant;

use crate::format::{FormatParser, Record};
use crate::model::{DataType, Format, Value};
use crate::tokens;

/// Header tokens looked at per line. Longer headers are not detected.
pub const MAX_HEADER_TOKENS: usize = 16;

/// Share of sample lines that must agree for a structural decision.
// ponytail: fixed threshold; calibration belongs to #63.
const MIN_SHARE: f32 = 0.9;

/// Name of the field holding the rest of the line after the header.
pub const MESSAGE: &str = "message";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Plain token; a compound timestamp (#41) is one word.
    Word,
    /// `[...]` group, may contain spaces and nested brackets.
    Bracket,
    /// Token ending with `:` (`sshd[42]:`, `dfs.DataNode:`), or a lone `:`.
    Colon,
    /// Lone `-`, or any `|` (also without spaces around it).
    Sep(u8),
}

/// A header token: byte range in the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// The token's value without structure: bracket content, or the text before a trailing `:`.
    pub fn value(self, line: &str) -> &str {
        let text = &line[self.start..self.end];
        match self.kind {
            Kind::Word | Kind::Sep(_) => text,
            Kind::Bracket => &text[1..text.len() - 1],
            Kind::Colon => &text[..text.len() - 1],
        }
    }
}

fn blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// End of a `[...]` group starting at `start`, if it is balanced and stands alone (followed by
/// a blank, `|` or the end of the line).
fn bracket_end(b: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, &c) in b.iter().enumerate().skip(start) {
        match c {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    let next = b.get(i + 1);
                    return next.is_none_or(|&n| blank(n) || n == b'|').then_some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits the start of a line into header tokens. Stops after [`MAX_HEADER_TOKENS`].
pub fn tokenize(line: &str) -> Vec<Token> {
    // A compound timestamp needs up to 7 raw tokens; read a few more than kept.
    const LOOKAHEAD: usize = 6;
    let b = line.as_bytes();
    let mut raw = Vec::new();
    let mut i = 0;
    while i < b.len() && raw.len() < MAX_HEADER_TOKENS + LOOKAHEAD {
        if blank(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let (kind, end) = match b[i] {
            b'|' => (Kind::Sep(b'|'), i + 1),
            b'[' if bracket_end(b, i).is_some() => (Kind::Bracket, bracket_end(b, i).unwrap()),
            _ => {
                let end = b[i..]
                    .iter()
                    .position(|&c| blank(c) || c == b'|')
                    .map_or(b.len(), |n| i + n);
                let word = &line[start..end];
                let kind = match word {
                    "-" => Kind::Sep(b'-'),
                    ":" => Kind::Colon,
                    // `fe80::` is an address, not a field end.
                    w if w.ends_with(':') && tokens::classify(w) != DataType::Ipv6 => Kind::Colon,
                    _ => Kind::Word,
                };
                (kind, end)
            }
        };
        raw.push(Token { kind, start, end });
        i = end;
    }
    merge_timestamps(line, raw)
}

/// Merges runs of words that form one compound timestamp into a single word.
fn merge_timestamps(line: &str, raw: Vec<Token>) -> Vec<Token> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() && out.len() < MAX_HEADER_TOKENS {
        let run: Vec<&str> = raw[i..]
            .iter()
            .take_while(|t| t.kind == Kind::Word)
            .map(|t| &line[t.start..t.end])
            .collect();
        let n = tokens::compound_timestamp(&run).max(1);
        let mut token = raw[i];
        token.end = raw[i + n - 1].end;
        out.push(token);
        i += n;
    }
    out
}

/// Where the header ends and the message begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// After the `k`-th token (1-based) of this kind, e.g. the first `sshd[42]:` or the second
    /// ` - `. Works for headers of varying length.
    Marker { kind: Kind, k: usize },
    /// After a fixed number of tokens, for logs without structural markers.
    Count(usize),
}

impl Boundary {
    /// Number of header tokens in this line, if the line has the boundary.
    fn find(self, tokens: &[Token]) -> Option<usize> {
        match self {
            Boundary::Marker { kind, k } => {
                let (i, _) = tokens
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.kind == kind)
                    .nth(k - 1)?;
                // A separator needs something before it to separate.
                (i > 0 || !matches!(kind, Kind::Sep(_))).then_some(i + 1)
            }
            Boundary::Count(n) => (tokens.len() >= n).then_some(n),
        }
    }
}

fn share(count: usize, total: usize) -> f32 {
    count as f32 / total.max(1) as f32
}

/// Most common value and its count.
fn mode<T: std::hash::Hash + Eq + Copy>(items: impl Iterator<Item = T>) -> Option<(T, usize)> {
    let mut counts: HashMap<T, usize> = HashMap::new();
    for item in items {
        *counts.entry(item).or_default() += 1;
    }
    counts.into_iter().max_by_key(|&(_, n)| n)
}

/// Header boundary of a sample (#45). `None` if there is no convincing one: the lines are then
/// not interpreted.
///
/// Structural markers come first: every `(kind, k)` present in at least [`MIN_SHARE`] of the
/// lines is a candidate, and the one ending latest (by its most common position) wins, so
/// `[time] [level] msg` ends after the second bracket. Without markers, the column fallback.
pub fn find_boundary(sample: &[&str]) -> Option<Boundary> {
    let lines: Vec<(&str, Vec<Token>)> = sample
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|&l| (l, tokenize(l)))
        .collect();
    let kinds = [Kind::Colon, Kind::Bracket, Kind::Sep(b'-'), Kind::Sep(b'|')];
    let mut best: Option<(usize, Boundary)> = None;
    for kind in kinds {
        for k in 1..=MAX_HEADER_TOKENS {
            let boundary = Boundary::Marker { kind, k };
            let ends: Vec<usize> = lines.iter().filter_map(|(_, t)| boundary.find(t)).collect();
            if share(ends.len(), lines.len()) < MIN_SHARE {
                break;
            }
            let (end, _) = mode(ends.into_iter()).unwrap();
            if best.is_none_or(|(e, _)| end > e) {
                best = Some((end, boundary));
            }
        }
    }
    best.map(|(_, b)| b).or_else(|| column_boundary(&lines))
}

/// Fallback for headers without markers (e.g. BGL): columns by token position. The header ends
/// after the last column that is clearly header-like, i.e. consistently typed (`Int`, `Level`,
/// timestamp, …) or of very low cardinality, and it needs at least one typed column. Message
/// words rarely satisfy either at a fixed position.
fn column_boundary(lines: &[(&str, Vec<Token>)]) -> Option<Boundary> {
    // ponytail: absolute cap; 20 distinct values in 2,000 lines separate e.g. HPC states from
    // message words. Calibration belongs to #63.
    let low_cardinality = (lines.len() / 100).clamp(1, 20);
    let (mut header, mut typed) = (0, false);
    for i in 0..MAX_HEADER_TOKENS {
        let values: Vec<&str> = lines
            .iter()
            .filter_map(|(l, t)| Some(t.get(i)?.value(l)))
            .collect();
        if share(values.len(), lines.len()) < MIN_SHARE {
            break;
        }
        let (ty, n) = mode(values.iter().map(|v| discriminant(&tokens::classify(v)))).unwrap();
        let is_typed = ty != discriminant(&DataType::String) && share(n, values.len()) >= MIN_SHARE;
        let distinct = values.iter().collect::<HashSet<_>>().len();
        if is_typed || distinct <= low_cardinality {
            header = i + 1;
            typed |= is_typed;
        }
    }
    (header > 0 && typed).then_some(Boundary::Count(header))
}

/// Parser for a text log whose header structure was discovered from a sample.
///
/// Header fields get neutral names (`field_1`, …) by their position among the header tokens;
/// separators are not fields. The rest of the line is the `message` field, verbatim.
#[derive(Debug, Clone)]
pub struct TextParser {
    pub boundary: Boundary,
}

impl TextParser {
    pub fn discover(sample: &[&str]) -> Option<Self> {
        find_boundary(sample).map(|boundary| Self { boundary })
    }
}

impl FormatParser for TextParser {
    fn format(&self) -> Format {
        Format::Text
    }

    fn message_field(&self) -> Option<&str> {
        Some(MESSAGE)
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let tokens = tokenize(line);
        let n = self.boundary.find(&tokens)?;
        let header_end = tokens[n - 1].end;
        let mut record: Record = tokens[..n]
            .iter()
            .filter(|t| !matches!(t.kind, Kind::Sep(_)) && !t.value(line).is_empty())
            .enumerate()
            .map(|(i, t)| (format!("field_{}", i + 1), Value::Str(t.value(line).into())))
            .collect();
        let message = line[header_end..].trim_start_matches([' ', '\t']);
        record.push((MESSAGE.into(), Value::Str(message.into())));
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokens as `(kind, value)`.
    fn toks(line: &str) -> Vec<(Kind, &str)> {
        tokenize(line)
            .into_iter()
            .map(|t| (t.kind, t.value(line)))
            .collect()
    }

    use Kind::*;

    #[test]
    fn syslog_style() {
        assert_eq!(
            toks("Jun 14 15:16:01 combo sshd(pam_unix)[19939]: check pass;"),
            [
                (Word, "Jun 14 15:16:01"),
                (Word, "combo"),
                (Colon, "sshd(pam_unix)[19939]"),
                (Word, "check"),
                (Word, "pass;"),
            ]
        );
        assert_eq!(toks("scsi0 : LSI")[1], (Colon, ""));
    }

    #[test]
    fn brackets_and_separators() {
        assert_eq!(
            toks(
                "2015-07-29 17:41:44,747 - INFO  [QuorumPeer[myid=1]/0:0:2181:F@774] - Notification"
            ),
            [
                (Word, "2015-07-29 17:41:44,747"),
                (Sep(b'-'), "-"),
                (Word, "INFO"),
                (Bracket, "QuorumPeer[myid=1]/0:0:2181:F@774"),
                (Sep(b'-'), "-"),
                (Word, "Notification"),
            ]
        );
        assert_eq!(
            toks("[Sun Dec 04 04:47:44 2005] [notice] ok"),
            [
                (Bracket, "Sun Dec 04 04:47:44 2005"),
                (Bracket, "notice"),
                (Word, "ok")
            ]
        );
        assert_eq!(
            toks("20171223-22:15:29:606|Step_LSC|30002312|onStand 3579"),
            [
                (Word, "20171223-22:15:29:606"),
                (Sep(b'|'), "|"),
                (Word, "Step_LSC"),
                (Sep(b'|'), "|"),
                (Word, "30002312"),
                (Sep(b'|'), "|"),
                (Word, "onStand"),
                (Word, "3579"),
            ]
        );
    }

    #[test]
    fn unusual_input() {
        // Unbalanced or glued brackets are words; addresses ending in `:` are no field end.
        assert_eq!(toks("[open x"), [(Word, "[open"), (Word, "x")]);
        assert_eq!(toks("[a]b c"), [(Word, "[a]b"), (Word, "c")]);
        assert_eq!(toks("fe80:: x"), [(Word, "fe80::"), (Word, "x")]);
        assert_eq!(toks(""), []);
        assert_eq!(toks("  \t "), []);
        assert_eq!(toks("ünï cödé:"), [(Word, "ünï"), (Colon, "cödé")]);
        let long = "a ".repeat(40);
        assert_eq!(tokenize(&long).len(), MAX_HEADER_TOKENS);
    }

    /// Message of each line, as the parser for the discovered boundary sees it.
    fn messages(lines: &[&str]) -> Vec<Option<String>> {
        let parser = TextParser::discover(lines).expect("boundary");
        lines
            .iter()
            .map(|l| {
                let r = parser.parse(l)?;
                match &r.last()?.1 {
                    Value::Str(s) => Some(s.clone()),
                    _ => None,
                }
            })
            .collect()
    }

    #[test]
    fn boundary_by_markers() {
        let syslog = [
            "Jun 14 15:16:01 combo sshd(pam_unix)[19939]: check pass; user unknown",
            "Jun 14 15:16:02 combo su(pam_unix)[1]: session opened: for root",
            "Jun 14 15:16:03 combo kernel: eth0: link up",
        ];
        assert_eq!(
            find_boundary(&syslog),
            Some(Boundary::Marker {
                kind: Kind::Colon,
                k: 1
            })
        );
        assert_eq!(
            messages(&syslog)[1].as_deref(),
            Some("session opened: for root")
        );

        // The latest consistent marker wins: second ` - `, not the first.
        let zk = [
            "2015-07-29 17:41:44,747 - INFO  [QuorumPeer[myid=1]/0:2181:F@774] - Notification time out: 3200",
            "2015-07-29 17:41:45,001 - WARN  [RecvWorker:1:Q@765] - Interrupting SendWorker",
        ];
        assert_eq!(messages(&zk)[1].as_deref(), Some("Interrupting SendWorker"));

        let apache = [
            "[Sun Dec 04 04:47:44 2005] [notice] workerEnv.init() ok",
            "[Sun Dec 04 04:47:45 2005] [error] [client 1.2.3.4] Directory index forbidden",
        ];
        assert_eq!(
            messages(&apache)[1].as_deref(),
            Some("[client 1.2.3.4] Directory index forbidden")
        );
    }

    #[test]
    fn header_fields() {
        let line = "2015-10-18 18:01:47,978 INFO [IPC Server handler 19] org.Foo: Progress 0.29";
        let parser = TextParser::discover(&[line]).unwrap();
        let record = parser.parse(line).unwrap();
        let s = |v: &str| Value::Str(v.into());
        assert_eq!(
            record,
            [
                ("field_1".into(), s("2015-10-18 18:01:47,978")),
                ("field_2".into(), s("INFO")),
                ("field_3".into(), s("IPC Server handler 19")),
                ("field_4".into(), s("org.Foo")),
                ("message".into(), s("Progress 0.29")),
            ]
        );
    }

    #[test]
    fn boundary_by_columns() {
        // BGL-like: no markers; typed and low-cardinality columns, then message words.
        let words = [
            "instruction cache parity error",
            "generating core.1",
            "ciod: failed",
            "data TLB error",
        ];
        let lines: Vec<String> = (0..200)
            .map(|i| {
                format!(
                    "- 11178{i:05} R{:02}-M1 RAS KERNEL INFO {}",
                    i % 64,
                    words[i % 4]
                )
            })
            .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(find_boundary(&lines), Some(Boundary::Count(6)));
        assert_eq!(messages(&lines)[2].as_deref(), Some("ciod: failed"));
    }

    #[test]
    fn no_boundary_without_evidence() {
        // Free text: no markers, no typed header column.
        let prose = [
            "the quick brown fox",
            "jumps over the lazy dog",
            "and runs away again",
        ];
        assert_eq!(find_boundary(&prose), None);
        // Markers in fewer than 90 % of the lines.
        let mixed = ["a b: c", "d e: f", "g h i", "j k l"];
        assert_eq!(find_boundary(&mixed), None);
        assert_eq!(find_boundary(&[]), None);
    }
}

//! Structure discovery for unknown text logs (#7): header fields and where the message starts.
//!
//! Works on the first [`MAX_HEADER_TOKENS`] tokens of a line. Fields are delimited by structure
//! (brackets, separators, a trailing `:`), not only by spaces.

use std::collections::{HashMap, HashSet, VecDeque};
use std::mem::{Discriminant, discriminant};

use crate::format::{FormatParser, Record};
use crate::model::{DataType, Format, ParserSpec, TextBoundary, TextColumn, TokenKind, Value};
use crate::tokens;

/// Header tokens looked at per line. Longer headers are not detected.
pub const MAX_HEADER_TOKENS: usize = 16;

/// Share of sample lines that must agree for a structural decision.
// ponytail: fixed threshold; calibration belongs to #63.
const MIN_SHARE: f32 = 0.9;

/// Name of the field holding the rest of the line after the header.
pub const MESSAGE: &str = "message";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Plain token; a compound timestamp (#41) is one word.
    Word,
    /// `[...]` group, may contain spaces and nested brackets.
    Bracket,
    /// `<digits>` standing alone (#341): the number is the value.
    Angle,
    /// `"..."` string, may contain spaces and `\"`.
    Quoted,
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
            // Padding is alignment, not value (`[    3.780077]`, #164).
            Kind::Bracket => trim_color(&text[1..text.len() - 1]),
            Kind::Angle => &text[1..text.len() - 1],
            Kind::Quoted => &text[1..text.len() - 1],
            Kind::Colon => &text[..text.len() - 1],
        }
    }
}

fn blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// Length of an ANSI color sequence (`ESC [ 1;32 m`) at the start of `b`, or 0. In a header
/// it delimits tokens like a blank (#370); the message and raw lines keep it.
fn color_len(b: &[u8]) -> usize {
    let [0x1b, b'[', rest @ ..] = b else {
        return 0;
    };
    let digits = rest
        .iter()
        .take_while(|&&c| c.is_ascii_digit() || c == b';')
        .count();
    match rest.get(digits) {
        Some(b'm') => digits + 3,
        _ => 0,
    }
}

/// Without blanks and color sequences at either end.
fn trim_color(mut text: &str) -> &str {
    loop {
        text = text.trim_matches([' ', '\t']);
        match color_len(text.as_bytes()) {
            0 => {}
            n => {
                text = &text[n..];
                continue;
            }
        }
        match text.rfind('\x1b') {
            Some(at) if at + color_len(&text.as_bytes()[at..]) == text.len() => text = &text[..at],
            _ => return text,
        }
    }
}

/// Whether a token may end right before `b`: the line's end, a blank, `|` or a color change.
fn delimited(b: &[u8]) -> bool {
    b.first()
        .is_none_or(|&c| blank(c) || c == b'|' || color_len(b) > 0)
}

/// End of a `[...]` group starting at `start`, if it is balanced and stands alone (followed by
/// a delimiter or another `[` as in `[time][level]` (#156)).
fn bracket_end(b: &[u8], start: usize) -> Option<(Kind, usize)> {
    let mut depth = 0usize;
    let mut color = 0;
    for (i, &c) in b.iter().enumerate().skip(start) {
        // The `[` of a color sequence opens nothing.
        if i >= color {
            color = i + color_len(&b[i..]);
        }
        match c {
            b'[' if i >= color => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return match &b[i + 1..] {
                        rest if delimited(rest) || rest.starts_with(b"[") => {
                            Some((Kind::Bracket, i + 1))
                        }
                        // `[Mods scanning task]:` ends a field like `name:` does (#372).
                        [b':', rest @ ..] if delimited(rest) => Some((Kind::Colon, i + 2)),
                        _ => None,
                    };
                }
            }
            _ => {}
        }
    }
    None
}

/// End of a `<digits>` token starting at `start`, if it stands alone (#341).
fn angle_end(b: &[u8], start: usize) -> Option<usize> {
    let n = b[start + 1..]
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .count();
    let end = start + 1 + n + 1;
    ((1..=10).contains(&n) && b.get(end - 1) == Some(&b'>') && delimited(&b[end..])).then_some(end)
}

/// End of a `"..."` string starting at `start`, if it is closed and stands alone.
fn quote_end(b: &[u8], start: usize) -> Option<usize> {
    let mut escaped = false;
    for (i, &c) in b.iter().enumerate().skip(start + 1) {
        match c {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => return delimited(&b[i + 1..]).then_some(i + 1),
            _ => {}
        }
    }
    None
}

/// Splits the start of a line into header tokens. Stops after [`MAX_HEADER_TOKENS`].
pub fn tokenize(line: &str) -> Vec<Token> {
    tokenize_until(line, |_| false)
}

/// [`tokenize`], stopping once `done` holds after resolving any compound timestamp lookahead.
/// Tokens already returned are the same as in [`tokenize`].
fn tokenize_until(line: &str, done: impl Fn(&[Token]) -> bool) -> Vec<Token> {
    const LOOKAHEAD: usize = tokens::MAX_COMPOUND_TOKENS - 1;
    let mut raw = raw_tokens(line)
        .take(MAX_HEADER_TOKENS + LOOKAHEAD)
        .peekable();
    let mut pending = VecDeque::with_capacity(tokens::MAX_COMPOUND_TOKENS);
    let mut out = Vec::new();
    let mut run = [""; tokens::MAX_COMPOUND_TOKENS];
    let word = |t: Token| {
        let text = &line[t.start..t.end];
        text.strip_suffix(',').unwrap_or(text)
    };
    while out.len() < MAX_HEADER_TOKENS {
        if pending.is_empty() {
            let Some(token) = raw.next() else { break };
            pending.push_back(token);
        }
        let mut token: Token = pending[0];
        let mut used = 1;
        if token.kind == Kind::Word {
            let first = word(token);
            if tokens::compound_start(first) {
                while pending.len() < run.len() && raw.peek().is_some_and(|t| t.kind == Kind::Word)
                {
                    pending.push_back(raw.next().unwrap());
                }
                for (word_slot, &token) in run.iter_mut().zip(&pending) {
                    *word_slot = word(token);
                }
                used = tokens::compound_timestamp(&run[..pending.len()]).max(1);
            }
            if used > 1 {
                let last = pending[used - 1];
                token.end = last.start + word(last).len();
            } else if first.len() < token.end - token.start
                && tokens::classify(first) == DataType::Timestamp
            {
                // A comma after a timestamp is punctuation (#176).
                token.end = token.start + first.len();
            }
        }
        pending.drain(..used);
        out.push(token);
        if done(&out) {
            break;
        }
    }
    out
}

fn raw_tokens(line: &str) -> impl Iterator<Item = Token> + '_ {
    let b = line.as_bytes();
    let mut previous_end = 0;
    let mut first = true;
    std::iter::from_fn(move || {
        let mut i = previous_end;
        loop {
            match b.get(i)? {
                &c if blank(c) => i += 1,
                _ => match color_len(&b[i..]) {
                    0 => break,
                    n => i += n,
                },
            }
        }
        let glued = !first && previous_end == i;
        let (kind, end) = match b[i] {
            b'|' => Some((Kind::Sep(b'|'), i + 1)),
            b'[' => bracket_end(b, i),
            b'"' => quote_end(b, i).map(|end| (Kind::Quoted, end)),
            b'<' => angle_end(b, i).map(|end| (Kind::Angle, end)),
            _ => None,
        }
        .unwrap_or_else(|| {
            let mut end = (i + 1..b.len())
                .find(|&at| delimited(&b[at..]))
                .unwrap_or(b.len());
            // Python's default `LEVEL:logger:message` (#163): a leading level and the
            // logger glued to it end at their colon.
            if let Some(n) = line[i..end].find(':')
                && i + n + 1 < end
            {
                let head = &line[i..i + n];
                let logger = !head.is_empty()
                    && head
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._".contains(&c));
                if (first && tokens::level(head).is_some()) || (glued && logger) {
                    end = i + n + 1;
                }
            }
            let word = &line[i..end];
            let kind = match word {
                "-" => Kind::Sep(b'-'),
                ":" => Kind::Colon,
                // `fe80::` is an address, not a field end.
                w if w.ends_with(':') && tokens::classify(w) != DataType::Ipv6 => Kind::Colon,
                _ => Kind::Word,
            };
            (kind, end)
        });
        previous_end = end;
        first = false;
        Some(Token {
            kind,
            start: i,
            end,
        })
    })
}

/// Where the header ends and the message begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// After the `k`-th token (1-based) of this kind, e.g. the first `sshd[42]:` or the second
    /// ` - `, and `then` more tokens: a wrapped log's own timestamp and level
    /// (`web-1 | 2026-12-02T08:00:00Z INFO msg`, #175). Works for headers of varying length.
    Marker { kind: Kind, k: usize, then: usize },
    /// After a fixed number of tokens, for logs without structural markers.
    Count(usize),
}

impl Boundary {
    /// Number of header tokens in this line, if the line has the boundary.
    fn find(self, tokens: &[Token]) -> Option<usize> {
        match self {
            Boundary::Marker { kind, k, then } => {
                let (i, _) = tokens
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.kind == kind)
                    .nth(k.checked_sub(1)?)?;
                // A separator needs something before it to separate.
                let end = (i + 1).checked_add(then)?;
                (end <= tokens.len() && (i > 0 || !matches!(kind, Kind::Sep(_)))).then_some(end)
            }
            Boundary::Count(n) => (n > 0 && tokens.len() >= n).then_some(n),
        }
    }
}

fn share(count: usize, total: usize) -> f32 {
    count as f32 / total.max(1) as f32
}

/// Most common value and its count; on a tie the value seen first (#78), so that the same
/// input always gives the same structure.
fn mode<T: std::hash::Hash + Eq + Copy>(items: impl Iterator<Item = T>) -> Option<(T, usize)> {
    let mut counts: HashMap<T, (usize, usize)> = HashMap::new();
    for (i, item) in items.enumerate() {
        counts.entry(item).or_insert((0, i)).0 += 1;
    }
    counts
        .into_iter()
        .max_by_key(|&(_, (n, first))| (n, std::cmp::Reverse(first)))
        .map(|(item, (n, _))| (item, n))
}

/// Frequent token positions a header marker may have: one, or two with an optional column
/// before it (Proxifier `chrome.exe *64 -`). A ` - ` inside messages moves with their words.
const MAX_POSITIONS: usize = 2;
/// Share of the marker's lines that makes a position frequent; rarer ones are outliers.
const FREQUENT_POSITION: f32 = 0.05;

/// Header boundary of a sample (#45). `None` if there is no convincing one: the lines are then
/// not interpreted.
///
/// Structural markers come first: every `(kind, k)` present in at least [`MIN_SHARE`] of the
/// lines is a candidate, and the one ending latest (by its most common position) wins, so
/// `[time] [level] msg` ends after the second bracket. A marker at more than
/// [`MAX_POSITIONS`] frequent positions is likely in the message (#83): it only wins when no
/// marker has consistent positions. Without markers, the column fallback.
pub fn find_boundary(sample: &[&str]) -> Option<Boundary> {
    let lines: Vec<(&str, Vec<Token>)> = sample
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|&l| (l, tokenize(l)))
        .collect();
    let kinds = [Kind::Colon, Kind::Bracket, Kind::Sep(b'-'), Kind::Sep(b'|')];
    // Latest consistent marker, latest marker at all.
    let mut consistent: Option<(usize, Boundary)> = None;
    let mut best = None;
    for kind in kinds {
        for k in 1..=MAX_HEADER_TOKENS {
            let boundary = Boundary::Marker { kind, k, then: 0 };
            let ends: Vec<usize> = lines.iter().filter_map(|(_, t)| boundary.find(t)).collect();
            if share(ends.len(), lines.len()) < MIN_SHARE {
                break;
            }
            let mut positions: HashMap<usize, usize> = HashMap::new();
            ends.iter()
                .for_each(|&e| *positions.entry(e).or_default() += 1);
            let frequent = positions
                .values()
                .filter(|&&n| share(n, ends.len()) >= FREQUENT_POSITION)
                .count();
            // Lowercase words before a later marker (`login attempt:`, `duration:`) are message
            // words (#161): this marker and all later ones of its kind are in the message.
            if k > 1 {
                let earlier = Boundary::Marker {
                    kind,
                    k: k - 1,
                    then: 0,
                };
                let worded = lines
                    .iter()
                    .filter(|(l, t)| {
                        let (Some(from), Some(to)) = (earlier.find(t), boundary.find(t)) else {
                            return false;
                        };
                        t[from..to].iter().any(|&t| plain_word(t.value(l)))
                    })
                    .count();
                if share(worded, ends.len()) > 0.5 {
                    break;
                }
            }
            // `Client version:`, `File created:` open a sentence, not a header (#369).
            let sentences = lines
                .iter()
                .filter(|(l, t)| {
                    boundary
                        .find(t)
                        .is_some_and(|end| t[..end].windows(2).any(|w| sentence_start(l, w)))
                })
                .count();
            if kind == Kind::Colon && share(sentences, ends.len()) > 0.5 {
                break;
            }
            let (end, _) = mode(ends.into_iter()).unwrap();
            for slot in [&mut best, &mut consistent] {
                if slot.is_none_or(|(e, _)| end > e) {
                    *slot = Some((end, boundary));
                }
                if frequent > MAX_POSITIONS {
                    break;
                }
            }
        }
    }
    consistent
        .or(best)
        .map(|(_, b)| wrapped(&lines, b))
        .or_else(|| column_boundary(&lines))
}

/// Tokens a wrapped log puts right after the marker (`web-1 | 2026-… INFO msg`, #175): up to
/// two columns that are a timestamp or a level in nearly all lines extend the header. A column
/// of levels counts in any case (`Info`, #334), and a numeric id right before such a column
/// (`[time] <07> Info msg`, Veeam's thread) joins it.
fn wrapped(lines: &[(&str, Vec<Token>)], boundary: Boundary) -> Boundary {
    let Boundary::Marker { kind, k, .. } = boundary else {
        return boundary;
    };
    let column = |at: usize, is: fn(&str) -> bool| {
        let n = lines
            .iter()
            .filter(|(l, t)| {
                boundary
                    .find(t)
                    .and_then(|end| t.get(end + at))
                    .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Angle) && is(t.value(l)))
            })
            .count();
        share(n, lines.len()) >= MIN_SHARE
    };
    let typed = |v: &str| {
        matches!(tokens::classify(v), DataType::Timestamp | DataType::Level)
            || tokens::column_level(v).is_some()
    };
    let mut then = 0;
    while then < 2 {
        if column(then, typed) {
            then += 1;
        } else if column(then, numeric_id) && column(then + 1, typed) {
            then += 2;
        } else {
            break;
        }
    }
    Boundary::Marker { kind, k, then }
}

/// A short number, bare or in `<>`/`()`/`{}`: `<07>`, `(4711)`, a thread or process id.
fn numeric_id(v: &str) -> bool {
    let inner = [('<', '>'), ('(', ')'), ('{', '}')]
        .iter()
        .find_map(|&(open, close)| v.strip_prefix(open)?.strip_suffix(close))
        .unwrap_or(v);
    (1..=10).contains(&inner.len()) && inner.bytes().all(|b| b.is_ascii_digit())
}

/// A lowercase word such as `attempt`, but no level (`[notice]`): message text rather than a
/// header value.
fn plain_word(v: &str) -> bool {
    v.len() > 1 && v.bytes().all(|b| b.is_ascii_lowercase()) && tokens::level(v).is_none()
}

/// A capitalized word followed by a lowercase one: `Change number`.
fn sentence_start(line: &str, pair: &[Token]) -> bool {
    let first = pair[0].value(line);
    pair[0].kind == Kind::Word
        && matches!(pair[1].kind, Kind::Word | Kind::Colon)
        && first.starts_with(|c: char| c.is_ascii_uppercase())
        && plain_word(&first.to_ascii_lowercase())
        && first[1..].bytes().all(|b| b.is_ascii_lowercase())
        && tokens::column_level(first).is_none()
        && plain_word(pair[1].value(line))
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
    let mut last_typed = None;
    for i in 0..MAX_HEADER_TOKENS {
        let values: Vec<&str> = lines
            .iter()
            .filter_map(|(l, t)| Some(t.get(i)?.value(l)))
            .collect();
        if share(values.len(), lines.len()) < MIN_SHARE {
            break;
        }
        let (ty, n) = mode(values.iter().map(|v| discriminant(&tokens::classify(v)))).unwrap();
        // A whole column of `Info`/`Error` is a level, though such a word alone is not (#178).
        let levels = values
            .iter()
            .filter(|v| tokens::column_level(v).is_some())
            .count();
        let is_typed = (ty != discriminant(&DataType::String)
            && share(n, values.len()) >= MIN_SHARE)
            || share(levels, values.len()) >= MIN_SHARE;
        let distinct = values.iter().collect::<HashSet<_>>().len();
        // An untyped column only right after a typed one (a logger, a caller): services log
        // few distinct messages, whose first words are of low cardinality, too (#178).
        let next_to_typed = last_typed.is_some_and(|t| i == t + 1);
        if is_typed || (distinct <= low_cardinality && (next_to_typed || last_typed.is_none())) {
            header = i + 1;
            typed |= is_typed;
        }
        if is_typed {
            last_typed = Some(i);
        }
    }
    (header > 0 && typed).then_some(Boundary::Count(header))
}

/// What alignment compares: token kind and value type.
pub(crate) type Shape = (Kind, Discriminant<DataType>);

/// Shapes of the first `n` tokens of a line: groups lines of a mixed file by layout (#62).
pub(crate) fn signature(line: &str, n: usize) -> Vec<Shape> {
    tokenize(line)
        .into_iter()
        .take(n)
        .map(|t| shape(line, t))
        .collect()
}

fn shape(line: &str, t: Token) -> Shape {
    (t.kind, discriminant(&tokens::classify(t.value(line))))
}

/// The header tokens holding values: without the separators that delimit fields (`|`, and `-`
/// when it is the boundary marker) and without a lone `:`. Elsewhere a lone `-` is a value
/// (often "empty", e.g. the first column of BGL).
fn header_values(line: &str, tokens: &[Token], boundary: Boundary) -> Vec<Token> {
    let marker = match boundary {
        Boundary::Marker {
            kind: kind @ Kind::Sep(_),
            ..
        } => Some(kind),
        _ => None,
    };
    tokens
        .iter()
        .copied()
        .filter(|t| {
            t.kind != Kind::Sep(b'|') && Some(t.kind) != marker && !t.value(line).is_empty()
        })
        .collect()
}

/// Splits an id suffix off a value: `name[x]` (`sshd[42]`, `kernel[0]`) or `name@n` with a
/// numeric `n` (`FastLeaderElection@774`, Java `Object@1f2a`).
fn split_suffix(v: &str) -> Option<(&str, &str)> {
    if let Some(inner) = v.strip_suffix(']') {
        let open = inner.rfind('[')?;
        return (open > 0).then(|| (&inner[..open], &inner[open + 1..]));
    }
    let (name, id) = v.rsplit_once('@')?;
    let numeric = matches!(tokens::classify(id), DataType::Int | DataType::Hex);
    (!name.is_empty() && numeric).then_some((name, id))
}

/// Where a header token goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// Base column `i`.
    Base(usize),
    /// `j`-th extra token in the gap before base column `gap`.
    Extra { gap: usize, j: usize },
}

/// Aligns a header to the base columns (#43): the longest prefix and suffix whose shapes match
/// the base columns are anchored, the tokens in between are missing columns (shorter header)
/// or extra tokens (longer header). `None` if neither explains the header. `loose` compares a
/// `name:` token like `name`: the colon then marks the header end, not the column (#144).
fn align(base: &[Shape], shapes: &[Shape], loose: bool) -> Option<Vec<Target>> {
    let (c, d) = (shapes.len(), base.len());
    if c == d {
        return Some((0..d).map(Target::Base).collect());
    }
    let column = |s: Shape| match s {
        (Kind::Colon, ty) if loose => (Kind::Word, ty),
        s => s,
    };
    let same = |a: Shape, b: Shape| column(a) == column(b);
    let max = c.min(d);
    let p = (0..max).take_while(|&i| same(shapes[i], base[i])).count();
    let s = (0..max - p)
        .take_while(|&i| same(shapes[c - 1 - i], base[d - 1 - i]))
        .count();
    if p + s != max {
        return None;
    }
    let mut targets: Vec<Target> = (0..p).map(Target::Base).collect();
    // Longer header: extra tokens in the gap before base column `p`.
    targets.extend((0..c.saturating_sub(d)).map(|j| Target::Extra { gap: p, j }));
    targets.extend((d - s..d).map(Target::Base));
    Some(targets)
}

/// Alignment of a header with its values (#144): the strict one, unless it puts a value without
/// `[x]` / `@n` into a column whose values are split and the loose one does not. So in
/// `sandboxd[129] ([31211]):` the program stays `sandboxd[129]`, while in
/// `Google Chrome Helper[37]:` it stays `Helper[37]`.
fn align_values(
    base: &[Shape],
    shapes: &[Shape],
    values: &[&str],
    split: &[bool],
) -> Option<Vec<Target>> {
    let unsplit = |targets: &[Target]| {
        targets
            .iter()
            .zip(values)
            .any(|(t, v)| matches!(*t, Target::Base(i) if split[i]) && split_suffix(v).is_none())
    };
    let targets = match align(base, shapes, false) {
        Some(t) if !unsplit(&t) => Some(t),
        strict => align(base, shapes, true).filter(|t| !unsplit(t)).or(strict),
    };
    // A lowercase word among the extra tokens is message text that merely ends in a later
    // marker (`Change number 1->2, apps: 0`, #366), as for the boundary itself (#161).
    targets.filter(|t| {
        !t.iter()
            .zip(values)
            .any(|(t, v)| matches!(t, Target::Extra { .. }) && plain_word(v))
    })
}

/// Column layout of the header: base columns from the most common header, plus optional
/// columns (#44) for extra tokens and for `[x]` suffixes.
#[derive(Debug, Clone)]
struct Layout {
    base: Vec<Shape>,
    /// Per gap (before base column `i`, or at the end): extra columns allowed there.
    extras: Vec<usize>,
    /// Base columns whose `name[x]` / `name@n` values are split into two fields.
    split: Vec<bool>,
    /// Base columns that may be missing from a header.
    optional: Vec<bool>,
}

/// Share of sample lines an optional column needs; rarer layouts make their lines raw.
// ponytail: fixed threshold; calibration belongs to #63.
const MIN_OPTIONAL: f32 = 0.01;
/// Sample lines a base column must be missing from before it counts as optional: a single
/// outlier (`Error: odd` among timestamped lines) is no evidence (#117).
const MIN_MISSING: usize = 2;

impl Layout {
    fn discover(headers: &[Vec<Shape>], values: &[Vec<&str>]) -> Self {
        let (d, _) = mode(headers.iter().map(Vec::len)).unwrap_or((0, 0));
        let base: Vec<Shape> = (0..d)
            .map(|i| {
                let column = headers.iter().filter(|h| h.len() == d).map(|h| h[i]);
                mode(column).unwrap().0
            })
            .collect();
        let enough = |n: usize| n > 0 && share(n, headers.len()) >= MIN_OPTIONAL;
        // Split columns from the strict alignment, then gaps from the one parsing will use.
        let mut split_lines = vec![0; d];
        for (shapes, values) in headers.iter().zip(values) {
            for (t, v) in align(&base, shapes, false).iter().flatten().zip(values) {
                if let Target::Base(i) = *t {
                    split_lines[i] += usize::from(split_suffix(v).is_some());
                }
            }
        }
        let split: Vec<bool> = split_lines.into_iter().map(enough).collect();
        let mut extra_lines = vec![0; d + 1];
        let mut extra_max = vec![0; d + 1];
        let mut missing_lines = vec![0; d];
        for (shapes, values) in headers.iter().zip(values) {
            let Some(targets) = align_values(&base, shapes, values, &split) else {
                continue;
            };
            for (i, n) in missing_lines.iter_mut().enumerate() {
                *n += usize::from(!targets.contains(&Target::Base(i)));
            }
            for t in &targets {
                if let Target::Extra { gap, j } = *t {
                    extra_lines[gap] += usize::from(j == 0);
                    extra_max[gap] = extra_max[gap].max(j + 1);
                }
            }
        }
        Layout {
            extras: (0..=d)
                .map(|g| {
                    if enough(extra_lines[g]) {
                        extra_max[g]
                    } else {
                        0
                    }
                })
                .collect(),
            split,
            optional: missing_lines
                .into_iter()
                .map(|n| n >= MIN_MISSING && enough(n))
                .collect(),
            base,
        }
    }

    /// Field slot of each target, in header order: extras of a gap, the base column, its
    /// split-off `[x]`.
    fn slot(&self, target: Target) -> usize {
        let before = |col: usize| -> usize {
            (0..col)
                .map(|i| self.extras[i] + 1 + usize::from(self.split[i]))
                .sum()
        };
        match target {
            Target::Extra { gap, j } => before(gap) + j,
            Target::Base(i) => before(i) + self.extras[i],
        }
    }
}

/// Parser for a text log whose header structure was discovered from a sample.
///
/// Header fields get neutral names (`field_1`, …) by their column in the [`Layout`]; the rest
/// of the line is the `message` field, verbatim. A header that does not fit the layout makes
/// the line raw.
#[derive(Debug, Clone)]
pub struct TextParser {
    pub boundary: Boundary,
    layout: Layout,
    /// Line shape for the description only, parsing re-tokenizes (#131).
    shape: LineShape,
}

/// One header's separators before each value, after the last one, and words per value.
type HeaderShape = (Vec<Vec<TokenKind>>, Vec<TokenKind>, Vec<usize>);

/// Separators and word counts of the most common header layout.
#[derive(Debug, Clone, Default)]
struct LineShape {
    /// Per base column: separator tokens before it.
    separators: Vec<Vec<TokenKind>>,
    /// Separator tokens after the last column.
    trailing: Vec<TokenKind>,
    /// Per base column: words of the value.
    words: Vec<usize>,
}

impl LineShape {
    /// From the headers that have exactly `d` values; most common value per column.
    fn discover(lines: &[HeaderShape], d: usize) -> Self {
        let fit: Vec<_> = lines.iter().filter(|l| l.2.len() == d).collect();
        let most = |items: Vec<Vec<TokenKind>>| {
            let mut counts: Vec<(Vec<TokenKind>, usize)> = Vec::new();
            for item in items {
                match counts.iter_mut().find(|(k, _)| *k == item) {
                    Some((_, n)) => *n += 1,
                    None => counts.push((item, 1)),
                }
            }
            counts
                .into_iter()
                .max_by_key(|(_, n)| *n)
                .map(|(k, _)| k)
                .unwrap_or_default()
        };
        Self {
            separators: (0..d)
                .map(|i| most(fit.iter().map(|l| l.0[i].clone()).collect()))
                .collect(),
            trailing: most(fit.iter().map(|l| l.1.clone()).collect()),
            words: (0..d)
                .map(|i| mode(fit.iter().map(|l| l.2[i])).map_or(1, |(w, _)| w))
                .collect(),
        }
    }
}

/// Separators before each value token, separators after the last one, words per value.
fn line_shape(line: &str, tokens: &[Token], values: &[Token]) -> HeaderShape {
    let (mut before, mut pending) = (Vec::new(), Vec::new());
    for t in tokens {
        if values.iter().any(|v| v.start == t.start) {
            before.push(std::mem::take(&mut pending));
        } else {
            pending.push(t.kind.spec());
        }
    }
    let words = values
        .iter()
        .map(|v| line[v.start..v.end].split_whitespace().count().max(1))
        .collect();
    (before, pending, words)
}

impl TextParser {
    pub fn discover(sample: &[&str]) -> Option<Self> {
        let boundary = find_boundary(sample)?;
        let mut shapes = Vec::new();
        let mut values = Vec::new();
        let mut line_shapes = Vec::new();
        for line in sample {
            let tokens = tokenize(line);
            let Some(n) = boundary.find(&tokens) else {
                continue;
            };
            let header = header_values(line, &tokens[..n], boundary);
            shapes.push(header.iter().map(|&t| shape(line, t)).collect());
            values.push(header.iter().map(|t| t.value(line)).collect());
            line_shapes.push(line_shape(line, &tokens[..n], &header));
        }
        let layout = Layout::discover(&shapes, &values);
        let shape = LineShape::discover(&line_shapes, layout.base.len());
        Some(Self {
            boundary,
            layout,
            shape,
        })
    }
}

impl Kind {
    fn spec(self) -> TokenKind {
        match self {
            Kind::Word => TokenKind::Word,
            Kind::Bracket => TokenKind::Bracket,
            Kind::Angle => TokenKind::Angle,
            Kind::Quoted => TokenKind::Quoted,
            Kind::Colon => TokenKind::Colon,
            Kind::Sep(b'-') => TokenKind::Dash,
            Kind::Sep(_) => TokenKind::Pipe,
        }
    }

    fn from_spec(kind: TokenKind) -> Self {
        match kind {
            TokenKind::Word => Kind::Word,
            TokenKind::Bracket => Kind::Bracket,
            TokenKind::Angle => Kind::Angle,
            TokenKind::Quoted => Kind::Quoted,
            TokenKind::Colon => Kind::Colon,
            TokenKind::Dash => Kind::Sep(b'-'),
            TokenKind::Pipe => Kind::Sep(b'|'),
        }
    }
}

impl TextParser {
    /// The parser a [`ParserSpec::Text`] describes.
    pub fn from_spec(spec: &ParserSpec) -> Option<Self> {
        let ParserSpec::Text {
            boundary,
            columns,
            extras_after,
            trailing,
        } = spec
        else {
            return None;
        };
        if columns.len() > MAX_HEADER_TOKENS
            || *extras_after > MAX_HEADER_TOKENS
            || columns
                .iter()
                .any(|column| column.extras_before > MAX_HEADER_TOKENS)
        {
            return None;
        }
        let boundary = match *boundary {
            TextBoundary::After { kind, k, then }
                if (1..=MAX_HEADER_TOKENS).contains(&k) && then <= MAX_HEADER_TOKENS - k =>
            {
                Boundary::Marker {
                    kind: Kind::from_spec(kind),
                    k,
                    then,
                }
            }
            TextBoundary::Count(n) if (1..=MAX_HEADER_TOKENS).contains(&n) => Boundary::Count(n),
            _ => return None,
        };
        let layout = Layout {
            base: columns
                .iter()
                .map(|c| (Kind::from_spec(c.token), discriminant(&c.value)))
                .collect(),
            extras: columns
                .iter()
                .map(|c| c.extras_before)
                .chain([*extras_after])
                .collect(),
            split: columns.iter().map(|c| c.split).collect(),
            optional: columns.iter().map(|c| c.optional).collect(),
        };
        let shape = LineShape {
            separators: columns.iter().map(|c| c.separators.clone()).collect(),
            trailing: trailing.clone(),
            words: columns.iter().map(|c| c.words).collect(),
        };
        Some(Self {
            boundary,
            layout,
            shape,
        })
    }
}

impl FormatParser for TextParser {
    fn format(&self) -> Format {
        Format::Text
    }

    fn spec(&self) -> ParserSpec {
        let boundary = match self.boundary {
            Boundary::Marker { kind, k, then } => TextBoundary::After {
                kind: kind.spec(),
                k,
                then,
            },
            Boundary::Count(n) => TextBoundary::Count(n),
        };
        let l = &self.layout;
        let columns = (0..l.base.len())
            .map(|i| {
                let (kind, ty) = l.base[i];
                TextColumn {
                    token: kind.spec(),
                    value: DataType::SIMPLE
                        .into_iter()
                        .find(|t| discriminant(t) == ty)
                        .unwrap_or(DataType::String),
                    optional: l.optional[i],
                    split: l.split[i],
                    extras_before: l.extras[i],
                    separators: self.shape.separators.get(i).cloned().unwrap_or_default(),
                    words: self.shape.words.get(i).copied().unwrap_or(1),
                }
            })
            .collect();
        ParserSpec::Text {
            boundary,
            columns,
            extras_after: l.extras[l.base.len()],
            trailing: self.shape.trailing.clone(),
        }
    }

    fn message_field(&self) -> Option<&str> {
        Some(MESSAGE)
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let tokens = tokenize_until(line, |t| self.boundary.find(t).is_some());
        let n = self.boundary.find(&tokens)?;
        let header = header_values(line, &tokens[..n], self.boundary);
        // An indented line without a time where the layout has one continues the event above,
        // even if it happens to have as many tokens as a header (#380).
        if line.starts_with([' ', '\t'])
            && let Some(&(_, time)) = self.layout.base.first()
            && time == discriminant(&DataType::Timestamp)
            && header.first().is_some_and(|&t| shape(line, t).1 != time)
        {
            return None;
        }
        // An equal-width header aligns by position, regardless of the token types.
        let targets = if header.len() == self.layout.base.len() {
            None
        } else {
            let shapes: Vec<Shape> = header.iter().map(|&t| shape(line, t)).collect();
            let values: Vec<&str> = header.iter().map(|t| t.value(line)).collect();
            let targets = align_values(&self.layout.base, &shapes, &values, &self.layout.split)?;
            let missing = |i: usize| !targets.contains(&Target::Base(i));
            if (0..self.layout.base.len()).any(|i| missing(i) && !self.layout.optional[i]) {
                return None;
            }
            Some(targets)
        };
        let field = |slot: usize, v: &str| (format!("field_{}", slot + 1), Value::Str(v.into()));
        let mut record = Record::with_capacity(header.len() + 1);
        for (i, token) in header.iter().enumerate() {
            let target = targets
                .as_ref()
                .map_or(Target::Base(i), |targets| targets[i]);
            let value = token.value(line);
            let slot = self.layout.slot(target);
            match target {
                Target::Extra { gap, j } if j >= self.layout.extras[gap] => return None,
                Target::Base(i) if self.layout.split[i] => match split_suffix(value) {
                    Some((name, inner)) => {
                        record.push(field(slot, name));
                        record.push(field(slot + 1, inner));
                    }
                    None => record.push(field(slot, value)),
                },
                _ => record.push(field(slot, value)),
            }
        }
        let mut message = line[tokens[n - 1].end..].trim_start_matches([' ', '\t']);
        // A reset closes the header's color; other colors belong to the message.
        while let Some(rest) = message
            .strip_prefix("\x1b[0m")
            .or_else(|| message.strip_prefix("\x1b[39m"))
        {
            message = rest.trim_start_matches([' ', '\t']);
        }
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
            toks("INFO:urllib3.connectionpool:Starting new HTTPS connection (1): x:443"),
            [
                (Colon, "INFO"),
                (Colon, "urllib3.connectionpool"),
                (Word, "Starting"),
                (Word, "new"),
                (Word, "HTTPS"),
                (Word, "connection"),
                (Colon, "(1)"),
                (Word, "x:443"),
            ]
        );
        // Only a leading level starts the chain; a glued word without it stays one token.
        assert_eq!(toks("user:root:x y")[0], (Word, "user:root:x"));
        // A comma after a timestamp is punctuation (#176).
        assert_eq!(
            toks("2026-12-02 08:00:00, Info  CSI  Ending"),
            [
                (Word, "2026-12-02 08:00:00"),
                (Word, "Info"),
                (Word, "CSI"),
                (Word, "Ending")
            ]
        );
        assert_eq!(toks("a, b")[0], (Word, "a,"));
        // Padding is not part of the value (#164).
        assert_eq!(toks("[    3.780077] x")[0], (Bracket, "3.780077"));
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
    fn color_codes_delimit_header_tokens() {
        let line =
            "\x1b[36m2026-07-14 08:36:33\x1b[0m [\x1b[32mINFO\x1b[39m] main: \x1b[31mred\x1b[0m";
        assert_eq!(
            toks(line),
            [
                (Kind::Word, "2026-07-14 08:36:33"),
                (Kind::Bracket, "INFO"),
                (Kind::Colon, "main"),
                (Kind::Word, "red"),
            ]
        );
    }

    #[test]
    fn bracket_with_blanks_before_a_colon() {
        assert_eq!(
            toks("debug [Mods scanning task]: [x]: done"),
            [
                (Kind::Word, "debug"),
                (Kind::Colon, "[Mods scanning task]"),
                (Kind::Colon, "[x]"),
                (Kind::Word, "done"),
            ]
        );
    }

    #[test]
    fn quoted_strings() {
        assert_eq!(
            toks(r#"10.0.0.1 "GET /a b HTTP/1.1" 200 "say \"hi\"" x"#),
            [
                (Word, "10.0.0.1"),
                (Quoted, "GET /a b HTTP/1.1"),
                (Word, "200"),
                (Quoted, r#"say \"hi\""#),
                (Word, "x"),
            ]
        );
        // Unclosed or glued quotes are words.
        assert_eq!(toks(r#""open x"#), [(Word, "\"open"), (Word, "x")]);
        assert_eq!(toks(r#""a"b c"#), [(Word, "\"a\"b"), (Word, "c")]);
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
        assert_eq!(toks("[ Ġĉ ]"), [(Bracket, "Ġĉ")]);
        let long = "a ".repeat(40);
        assert_eq!(tokenize(&long).len(), MAX_HEADER_TOKENS);
    }

    #[test]
    fn bounded_tokenization_matches_full_prefix() {
        for line in [
            "Sun Dec 04 04:47:44 2005 UTC [app] started",
            "2015-10-18 18:01:47,078 INFO | café",
            "WARNING:logger:message",
            "[a][b] <07> Info ready",
            r#"svc "GET /a path HTTP/1.1"|200 done"#,
        ] {
            let all = tokenize(line);
            for n in 1..=all.len() {
                assert_eq!(tokenize_until(line, |tokens| tokens.len() == n), all[..n]);
            }
        }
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
                k: 1,
                then: 0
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

        // A later colon after lowercase words is in the message, even in every line (#161).
        let pgbouncer = [
            "2018-09-12 16:09:05.505 3394 LOG C-0x5623: db/u@127.0.0.1:44090 login attempt: db=x",
            "2018-09-12 16:09:05.506 3394 LOG C-0x5624: db/u@127.0.0.1:44091 closing because: ok",
        ];
        assert_eq!(
            messages(&pgbouncer)[0].as_deref(),
            Some("db/u@127.0.0.1:44090 login attempt: db=x")
        );
        let postgres = [
            "2017-09-06 08:41:42 UTC [36]: [253-1] LOG:  duration: 0.168 ms  statement: BEGIN;",
            "2017-09-06 08:41:43 UTC [37]: [254-1] LOG:  duration: 2.280 ms  statement: END;",
        ];
        assert_eq!(
            messages(&postgres)[1].as_deref(),
            Some("duration: 2.280 ms  statement: END;")
        );
    }

    #[test]
    fn level_and_thread_after_a_marker() {
        // Veeam (#334): thread id and mixed-case level belong to the header.
        let veeam = [
            "[01.12.2026 09:47:07] <07> Info     Starting job session 'Backup Job 1'",
            "[01.12.2026 09:47:09] <12> Warning  Retry 2 of 5 for disk 'a.vmdk'",
            "[01.12.2026 09:47:11] <12> Error    Failed to connect to host '10.0.0.5'",
        ];
        assert_eq!(
            messages(&veeam)[1].as_deref(),
            Some("Retry 2 of 5 for disk 'a.vmdk'")
        );
        // The thread is a number without its brackets (#341).
        assert_eq!(
            fields(&veeam)[0].as_ref().unwrap()[1],
            ("field_2".into(), "07".into())
        );
        assert_eq!(
            toks("<07> <x> <1>|")[..2],
            [(Kind::Angle, "07"), (Kind::Word, "<x>")]
        );
        let level_only = ["[t1] Info Started", "[t2] Error Failed hard"];
        assert_eq!(messages(&level_only)[1].as_deref(), Some("Failed hard"));
        // A number without a level after it stays in the message.
        let counts = ["[t1] 12 files copied", "[t2] 3 files copied"];
        assert_eq!(messages(&counts)[1].as_deref(), Some("3 files copied"));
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

        // zap console (#178): few distinct messages; only the caller follows the typed columns.
        let zap: Vec<String> = (0..200)
            .map(|i| {
                let message = ["request served", "cache miss", "worker started"][i % 3];
                format!(
                    "2026-12-02T08:00:{:02}.000+0100\tINFO\tsrv/http.go:{}\t{message}",
                    i % 60,
                    i % 2
                )
            })
            .collect();
        let zap: Vec<&str> = zap.iter().map(String::as_str).collect();
        assert_eq!(find_boundary(&zap), Some(Boundary::Count(3)));
        // Windows CBS: a column of `Info` is a level, the component after it is header.
        let cbs: Vec<String> = (0..200)
            .map(|i| {
                let level = ["Info", "Info", "Error"][i % 3];
                let message = ["Ending txn", "Loaded 3 packages from store", "Cache miss"][i % 3];
                format!("2026-12-02 08:00:{:02}, {level}  CSI  {message}", i % 60)
            })
            .collect();
        let cbs: Vec<&str> = cbs.iter().map(String::as_str).collect();
        assert_eq!(find_boundary(&cbs), Some(Boundary::Count(3)));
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

    /// Header fields of each line as `(name, value)`, without the message; `None` = raw.
    fn fields(lines: &[&str]) -> Vec<Option<Vec<(String, String)>>> {
        let parser = TextParser::discover(lines).expect("boundary");
        lines
            .iter()
            .map(|l| {
                let r = parser.parse(l)?;
                Some(
                    r.into_iter()
                        .filter(|(k, _)| k != MESSAGE)
                        .map(|(k, v)| match v {
                            Value::Str(s) => (k, s),
                            v => panic!("{v:?}"),
                        })
                        .collect(),
                )
            })
            .collect()
    }

    fn f(pairs: &[(&str, &str)]) -> Option<Vec<(String, String)>> {
        Some(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn optional_middle_column() {
        // Proxifier: `*64` only in some lines, before the separator.
        let lines = [
            "[10.30 16:49:06] chrome.exe - proxy:5070 open",
            "[10.30 16:49:07] chrome.exe *64 - proxy:5070 close",
            "[10.30 16:49:08] Dropbox.exe - proxy:5070 open",
        ];
        assert_eq!(
            fields(&lines),
            [
                f(&[("field_1", "10.30 16:49:06"), ("field_2", "chrome.exe")]),
                f(&[
                    ("field_1", "10.30 16:49:07"),
                    ("field_2", "chrome.exe"),
                    ("field_3", "*64")
                ]),
                f(&[("field_1", "10.30 16:49:08"), ("field_2", "Dropbox.exe")]),
            ]
        );
    }

    #[test]
    fn extra_token_after_split_column() {
        // `([31211]):` carries the colon, but `sandboxd[129]` is still the component (#144).
        let lines = [
            "Jul 1 09:00:55 host-a kernel[0]: one",
            "Jul 1 09:00:56 host-a sandboxd[129] ([31211]): two",
            "Jul 1 09:00:57 host-a sandboxd[129] ([31212]): three",
            "Jul 1 09:00:58 host-a configd[53]: four",
        ];
        assert_eq!(
            fields(&lines)[1],
            f(&[
                ("field_1", "Jul 1 09:00:56"),
                ("field_2", "host-a"),
                ("field_3", "sandboxd"),
                ("field_4", "129"),
                ("field_5", "([31211])"),
            ])
        );
    }

    #[test]
    fn variable_header_length_is_aligned() {
        let lines = [
            "Jul 1 09:00:55 host-a kernel[0]: one",
            "Jul 1 09:00:56 host-b Google Chrome Helper[37]: two",
            "Jul 1 09:00:57 locationd[82]: three",
            "Jul 1 09:00:58 host-a kernel: four",
            "Jul 1 09:00:59 syslogd[9]: five",
        ];
        assert_eq!(
            fields(&lines),
            [
                // Base columns: time, host, component; `[x]` split off as an optional field.
                f(&[
                    ("field_1", "Jul 1 09:00:55"),
                    ("field_2", "host-a"),
                    ("field_5", "kernel"),
                    ("field_6", "0")
                ]),
                // Extra words before the component get optional columns of their own.
                f(&[
                    ("field_1", "Jul 1 09:00:56"),
                    ("field_2", "host-b"),
                    ("field_3", "Google"),
                    ("field_4", "Chrome"),
                    ("field_5", "Helper"),
                    ("field_6", "37"),
                ]),
                // Missing host: prefix and suffix are anchored, the gap stays empty.
                f(&[
                    ("field_1", "Jul 1 09:00:57"),
                    ("field_5", "locationd"),
                    ("field_6", "82")
                ]),
                f(&[
                    ("field_1", "Jul 1 09:00:58"),
                    ("field_2", "host-a"),
                    ("field_5", "kernel")
                ]),
                f(&[
                    ("field_1", "Jul 1 09:00:59"),
                    ("field_5", "syslogd"),
                    ("field_6", "9")
                ]),
            ]
        );
    }

    #[test]
    fn message_words_before_a_later_marker_are_no_header_columns() {
        let mut lines: Vec<String> = (0..20)
            .map(|i| format!("[2026-10-11 12:00:{i:02}] UpdatesJob: finished {i}"))
            .collect();
        lines.push("[2026-10-11 12:01:00] Change number 1->2, apps: 0/1".into());
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let parsed = fields(&lines);
        assert!(parsed[..20].iter().all(Option::is_some));
        assert_eq!(parsed[20], None);
    }

    #[test]
    fn a_sentence_before_a_colon_is_message() {
        let lines = [
            "[2026-10-11 12:00:07] Client version: 1",
            "[2026-10-11 12:00:08] Change number 1->2, apps: 0",
            "[2026-10-11 12:00:09] Client version: 3",
        ];
        assert_eq!(messages(&lines)[0].as_deref(), Some("Client version: 1"));
        // Lowercase host and program are columns, as before.
        let lines = [
            "Jul 1 09:00:55 combo kernel: one",
            "Jul 1 09:00:56 combo kernel: two",
        ];
        assert_eq!(messages(&lines)[0].as_deref(), Some("one"));
    }

    #[test]
    fn indented_line_without_a_time_is_no_header() {
        let lines = [
            "2026-12-07 12:00:00 [s=1]",
            "2026-12-07 12:00:01 [s=2]",
            "    MESSAGE=Started [x-run] task",
        ];
        assert_eq!(fields(&lines)[2], None);
    }

    #[test]
    fn single_line_without_base_columns_is_raw() {
        let mut lines: Vec<String> = (0..9)
            .map(|i| format!("2026-11-24 10:00:0{i} INFO app: tick {i}"))
            .collect();
        lines.insert(4, "Error: odd".into());
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let parser = TextParser::discover(&lines).unwrap();
        assert!(parser.parse(lines[4]).is_none());
        assert!(parser.parse(lines[5]).is_some());
    }

    #[test]
    fn rare_layouts_are_raw() {
        // One line in 200 has an extra token: below 1 %, so that line is not interpreted.
        let mut lines: Vec<String> = (0..199)
            .map(|i| format!("2026-11-24 10:00:{:02} INFO comp: msg {i}", i % 60))
            .collect();
        lines.push("2026-11-24 10:00:00 INFO extra comp: odd".into());
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let parsed = fields(&lines);
        assert!(parsed[..199].iter().all(Option::is_some));
        assert_eq!(parsed[199], None);
    }

    #[test]
    fn split_id_suffix() {
        assert_eq!(split_suffix("sshd[42]"), Some(("sshd", "42")));
        assert_eq!(split_suffix("su(pam_unix)[1]"), Some(("su(pam_unix)", "1")));
        assert_eq!(split_suffix("[42]"), None);
        assert_eq!(split_suffix("sshd"), None);
        assert_eq!(
            split_suffix("RecvWorker:1:Q$R@762"),
            Some(("RecvWorker:1:Q$R", "762"))
        );
        assert_eq!(split_suffix("user@example.com"), None);
        assert_eq!(split_suffix("@762"), None);
    }

    #[test]
    fn ties_resolve_to_the_first_value() {
        assert_eq!(mode([3, 4, 4, 3].into_iter()), Some((3, 2)));
        assert_eq!(mode([4, 3, 3, 4].into_iter()), Some((4, 2)));
        assert_eq!(mode([1, 2, 2].into_iter()), Some((2, 2)));
        // Same input, same structure: header lengths tie 10:10.
        let lines: Vec<String> = (0..10)
            .flat_map(|i| {
                [
                    format!("2026-11-24 20:01:{i:02} INFO a: msg {i}"),
                    format!("2026-11-24 20:01:{i:02} INFO b c: msg {i}"),
                ]
            })
            .collect();
        let sample: Vec<&str> = lines.iter().map(String::as_str).collect();
        let first = TextParser::discover(&sample).unwrap().spec();
        for _ in 0..50 {
            assert_eq!(TextParser::discover(&sample).unwrap().spec(), first);
        }
    }
}

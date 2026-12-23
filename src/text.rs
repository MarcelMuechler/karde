//! Structure discovery for unknown text logs (#7): header fields and where the message starts.
//!
//! Works on the first [`MAX_HEADER_TOKENS`] tokens of a line. Fields are delimited by structure
//! (brackets, separators, a trailing `:`), not only by spaces.

use std::collections::{HashMap, HashSet};
use std::mem::{Discriminant, discriminant};

mod tokenize;

use tokenize::tokenize_until;
pub use tokenize::{Kind, Token, tokenize};
pub(crate) use tokenize::{strip_colors, trim_color};

use crate::format::{FormatParser, Record};
use crate::model::{DataType, Format, ParserSpec, TextBoundary, TextColumn, TokenKind, Value};
use crate::tokens;

/// Header tokens looked at per line. Longer headers are not detected.
pub const MAX_HEADER_TOKENS: usize = 16;

/// Share of sample lines that must agree for a structural decision.
// ponytail: fixed threshold; calibration belongs to #63.
const MIN_SHARE: f32 = 0.9;
/// Most consecutive untyped low-cardinality columns in a column-fallback header.
// ponytail: fixed; calibration belongs to #63.
const MAX_UNTYPED_RUN: usize = 2;
/// How much rarer than the most common marker a later marker may be and still end the header,
/// counted in lines where it ends at a frequent position. A marker in only ~90 % of the lines puts the format score right on the detection threshold,
/// and the lines without it would not parse (#442).
// ponytail: fixed margin; calibration belongs to #63.
const LATER_MARKER_MARGIN: f32 = 0.05;

/// Name of the field holding the rest of the line after the header.
pub const MESSAGE: &str = "message";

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
    boundary_candidates(sample).into_iter().next()
}

/// All boundaries worth trying, best first: [`find_boundary`] picks the first; discovery moves
/// on when a boundary's layout fits too few sample lines (#442).
fn boundary_candidates(sample: &[&str]) -> Vec<Boundary> {
    let lines: Vec<(&str, Vec<Token>)> = sample
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|&l| (l, tokenize(l)))
        .collect();
    let kinds = [
        Kind::Colon,
        Kind::Bracket,
        Kind::Location,
        Kind::Sep(b'-'),
        Kind::Sep(b'|'),
    ];
    // Candidates `(end, boundary, share)`: consistent markers, and markers at all.
    let mut consistent = Vec::new();
    let mut best = Vec::new();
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
                        // A bracket touching the one before is part of that header
                        // (`[warning][main]`, #411).
                        let glued =
                            |t: Token| t.kind == Kind::Bracket && l[..t.start].ends_with(']');
                        t[from..to]
                            .iter()
                            .any(|&t| !glued(t) && plain_word(t.value(l)))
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
            // Lines whose marker ends where the header can follow it, not elsewhere in the message.
            let mut counts: Vec<usize> = positions.values().copied().collect();
            counts.sort_unstable_by(|a, b| b.cmp(a));
            let found = share(counts.iter().take(MAX_POSITIONS).sum(), lines.len());
            let (end, _) = mode(ends.into_iter()).unwrap();
            best.push((end, boundary, found));
            if frequent <= MAX_POSITIONS {
                consistent.push((end, boundary, found));
            }
        }
    }
    let mut out: Vec<Boundary> = Vec::new();
    for b in [&consistent, &best].into_iter().flat_map(|g| ranked(g)) {
        if !out.contains(&b) {
            out.push(b);
        }
    }
    let mut out: Vec<Boundary> = out.into_iter().map(|b| wrapped(&lines, b)).collect();
    out.extend(column_boundary(&lines));
    out
}

/// Candidates, the ones about as common as the most common first, each group latest-ending
/// first: a rarer marker further right (`[Component]` in 90 % of the lines) is left to the
/// message. On equal ends the first candidate stays (#78).
fn ranked(candidates: &[(usize, Boundary, f32)]) -> Vec<Boundary> {
    let top = candidates.iter().map(|c| c.2).fold(0.0, f32::max);
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by_key(|&i| {
        let (end, _, found) = candidates[i];
        (found < top - LATER_MARKER_MARGIN, std::cmp::Reverse(end), i)
    });
    order.into_iter().map(|i| candidates[i].1).collect()
}

/// Tokens a wrapped log puts right after the marker (`web-1 | 2026-… INFO msg`, #175): up to
/// two columns that are a timestamp or a level in nearly all lines extend the header. A column
/// of levels counts in any case (`Info`, #334), and a numeric id right before such a column
/// (`[time] <07> Info msg`, Veeam's thread) joins it.
fn wrapped(lines: &[(&str, Vec<Token>)], boundary: Boundary) -> Boundary {
    let Boundary::Marker { kind, k, .. } = boundary else {
        return boundary;
    };
    // A bracketed level can be followed by an Erlang process identifier
    // (#495). Require repeated evidence and keep the angle brackets as data.
    if kind == Kind::Bracket && lines.len() >= 3 {
        let mut levels = 0;
        let mut identifiers = 0;
        for (line, tokens) in lines {
            if let Some(end) = boundary.find(tokens)
                && tokens::level(tokens[end - 1].value(line)).is_some()
            {
                levels += 1;
                if tokens
                    .get(end)
                    .is_some_and(|t| t.kind == Kind::Word && process_triple(t.value(line)))
                {
                    identifiers += 1;
                }
            }
        }
        // The saved marker always consumes one more word. Avoid swallowing
        // message text when the identifier is absent after a sampled level.
        if identifiers == levels && share(levels, lines.len()) >= MIN_SHARE {
            return Boundary::Marker { kind, k, then: 1 };
        }
    }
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
            || tokens::column_level_short(v).is_some()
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

fn process_triple(value: &str) -> bool {
    let Some(inner) = value.strip_prefix('<').and_then(|v| v.strip_suffix('>')) else {
        return false;
    };
    let mut parts = inner.split('.');
    (0..3).all(|_| {
        parts.next().is_some_and(|part| {
            (1..=10).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
        })
    }) && parts.next().is_none()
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
    let mut untyped_run = 0;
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
            .filter(|v| tokens::column_level_short(v).is_some())
            .count();
        let is_typed = (ty != discriminant(&DataType::String)
            && share(n, values.len()) >= MIN_SHARE)
            || share(levels, values.len()) >= MIN_SHARE;
        let distinct = values.iter().collect::<HashSet<_>>().len();
        // An untyped column only right after a typed one (a logger, a caller): services log
        // few distinct messages, whose first words are of low cardinality, too (#178).
        let next_to_typed = last_typed.is_some_and(|t| i == t + 1);
        // A run of untyped columns is a logger or component, not a repeated sentence (#435).
        if untyped_run >= MAX_UNTYPED_RUN && !is_typed {
            break;
        }
        if is_typed || (distinct <= low_cardinality && (next_to_typed || last_typed.is_none())) {
            header = i + 1;
            typed |= is_typed;
            untyped_run = if is_typed { 0 } else { untyped_run + 1 };
        }
        if is_typed {
            last_typed = Some(i);
        }
    }
    // Stream and tag of a container log (CRI `stdout F`, #408). One letter alone is no
    // evidence (`A user …`), the pair is. A small file has too few lines to count the stream
    // as low cardinality, so it may not be in the header yet.
    let column = |i: usize, either: [&str; 2]| {
        let n = lines
            .iter()
            .filter(|(l, t)| t.get(i).is_some_and(|t| either.contains(&t.value(l))))
            .count();
        share(n, lines.len()) >= MIN_SHARE
    };
    if header > 0
        && let Some(stream) = [header - 1, header]
            .into_iter()
            .find(|&i| column(i, ["stdout", "stderr"]) && column(i + 1, ["F", "P"]))
    {
        header = stream + 2;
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
    // Ruby Logger's `[time #pid]` (#396).
    if let Some((time, id)) = v.rsplit_once(" #") {
        let fits =
            tokens::classify(time) == DataType::Timestamp && tokens::classify(id) == DataType::Int;
        return fits.then_some((time, id));
    }
    // Serilog's `[time LVL]` (#406): exactly a time and a level word.
    if let Some((time, word)) = v.rsplit_once(' ')
        && tokens::classify(time) == DataType::Timestamp
        && tokens::column_level(word).is_some()
    {
        return Some((time, word));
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
        let candidates = boundary_candidates(sample);
        let mut parsers = candidates.iter().map(|&b| Self::with_boundary(sample, b));
        let first = parsers.next()?;
        // The first boundary stays unless its layout leaves too many sample lines unparsed
        // and a later one does not (#442).
        let fits = |p: &Self| {
            let lines = sample.iter().filter(|l| !l.trim().is_empty());
            let (n, ok) = lines.fold((0, 0), |(n, ok), l| {
                (n + 1, ok + p.parse(l).is_some() as usize)
            });
            share(ok, n) >= MIN_SHARE
        };
        if fits(&first) {
            return Some(first);
        }
        // A one-token layout accepts nearly any nonempty line by position. Its
        // apparent fit can hide a stronger marker layout in a mixed file (#463).
        // Only use it as a fallback when the leading shape is consistent.
        let reliable = |p: &Self| {
            p.boundary != Boundary::Count(1)
                || sample.iter().filter(|l| !l.trim().is_empty()).all(|line| {
                    let tokens = tokenize_until(line, |t| !t.is_empty());
                    tokens
                        .first()
                        .is_some_and(|&t| Some(&shape(line, t)) == p.layout.base.first())
                })
        };
        Some(parsers.find(|p| reliable(p) && fits(p)).unwrap_or(first))
    }

    fn with_boundary(sample: &[&str], boundary: Boundary) -> Self {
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
        Self {
            boundary,
            layout,
            shape,
        }
    }
}

impl Kind {
    fn spec(self) -> TokenKind {
        match self {
            // A profile has no span columns of its own; a span is a word there.
            Kind::Word | Kind::Span => TokenKind::Word,
            Kind::Bracket => TokenKind::Bracket,
            Kind::Angle => TokenKind::Angle,
            Kind::Location => TokenKind::Location,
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
            TokenKind::Location => Kind::Location,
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
mod tests;

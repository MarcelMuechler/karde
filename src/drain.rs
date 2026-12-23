//! Template mining with Drain (#9): groups messages online into templates.
//!
//! Knows neither header nor format: input is a message, output a template id. Tokens are split
//! on whitespace and typed (#2); typed tokens (numbers, IPs, UUIDs, …) are parameters from the
//! start, which is the "preprocessing" step of Drain without dataset-specific regexes.
//!
//! Drain (He et al., ICWS 2017): messages are grouped by token count and their first tokens,
//! then compared to the templates in that group; the most similar one above a threshold absorbs
//! the message, positions that differ become parameters.

mod projection;
mod quoted;

use projection::Projection;

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::mem::discriminant;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ops::Range;

use crate::model::{DataType, Template, TemplateToken};
use crate::tokens;

/// Upper bound of templates. When it is reached, messages that fit no template get none
/// instead of growing memory without bound.
pub const MAX_TEMPLATES: usize = 10_000;
/// Messages with more whitespace-separated words get no template (#89): every word costs a slot
/// and type counts (≈ 270 bytes measured), so a 1 MiB message alone could hold hundreds of MB.
/// Loghub messages have at most 123.
pub const MAX_UNITS: usize = 512;
/// Maximum UTF-8 bytes analyzed per message. Larger messages remain intact without a template.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;
/// Upper bound on retained literal and group-key bytes, in addition to the slot budget.
pub const MAX_LITERAL_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound of slots over all templates (#89). Typical logs stay far below
/// (10 000 templates of 15 words are 150 000 slots).
pub const MAX_SLOTS: usize = 500_000;
/// Leading tokens that select the group (Drain's tree depth minus the length level and root).
const PREFIX: usize = 2;
/// Minimum share of equal literal tokens to join a template.
// ponytail: fixed Drain default (0.4 in Drain3); per-dataset tuning is what Loghub papers do,
// calibration against the benchmark belongs to #63.
const SIMILARITY: f32 = 0.4;
/// Minimum share of equal words among the literal positions, i.e. equal and differing ones without
/// parameters (#85): `time sync enabled` and `time sync disabled` are different events. Three
/// equal words per differing one.
const LITERAL_SIMILARITY: f32 = 0.75;
/// From this many templates in a group on, its words evidently vary (`open file foo`, `open file
/// bar`, …) and only [`SIMILARITY`] counts, so a variable word cannot use up the template limit.
const VARYING: usize = 10;
/// From this many templates in a group on, the group is saturated: a message there that differs
/// in one literal word from a template with many parameters starts yet another template (`Send:
/// <*> <word> <*> <*>`, thousands of times). Parameter positions then count as matching.
const SATURATED: usize = 100;
/// Share of parameter values that must agree on a specific type (as for fields).
const TYPE_MAJORITY: f32 = 0.9;

/// Type counts of the values seen at one position. A homogeneous slot keeps its
/// counter inline. Only slots that see different types need a vector.
#[derive(Debug, Clone, Default)]
enum TypeCounts {
    #[default]
    Empty,
    One(DataType, u64),
    Many(Vec<(DataType, u64)>),
}

impl TypeCounts {
    fn add(&mut self, ty: DataType) {
        let kind = discriminant(&ty);
        match self {
            Self::Empty => *self = Self::One(ty, 1),
            Self::One(first, count) if discriminant(first) == kind => *count += 1,
            Self::One(first, count) => {
                *self = Self::Many(vec![(first.clone(), *count), (ty, 1)]);
            }
            Self::Many(counts) => {
                match counts
                    .iter_mut()
                    .find(|(seen, _)| discriminant(seen) == kind)
                {
                    Some((_, count)) => *count += 1,
                    None => counts.push((ty, 1)),
                }
            }
        }
    }

    /// Majority type: `Int` and `Float` together are `Float`; without a clear majority `String`.
    fn get(&self) -> DataType {
        let counts = match self {
            Self::Empty => return DataType::String,
            Self::One(ty, _) => return ty.clone(),
            Self::Many(counts) => counts,
        };
        let total: u64 = counts.iter().map(|(_, n)| n).sum();
        let count = |ty: &DataType| {
            counts
                .iter()
                .find(|(seen, _)| discriminant(seen) == discriminant(ty))
                .map_or(0, |(_, n)| *n)
        };
        let (int, float) = (count(&DataType::Int), count(&DataType::Float));
        if float > 0 && (int + float) as f32 >= TYPE_MAJORITY * total as f32 {
            return DataType::Float;
        }
        counts
            .iter()
            .max_by_key(|(_, n)| *n)
            .filter(|(_, n)| *n as f32 >= TYPE_MAJORITY * total as f32)
            .map_or(DataType::String, |(ty, _)| ty.clone())
    }
}

/// One position of a template. Units borrow text until a template needs to retain it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot<T = String> {
    Literal(T),
    Param,
    /// `key=<param>` or `key:<param>`: the key (with its separator) stays, the value varies
    /// (`uid=0`, `rhost=10.0.0.1`).
    Keyed(T),
    /// `prefix<param>suffix`: a typed value in punctuation (`[<param>]`, `<param>,`).
    Wrapped(T, T),
    Quoted(T, T),
}

impl<T: AsRef<str>> Slot<T> {
    fn borrowed(&self) -> Slot<&str> {
        match self {
            Self::Literal(text) => Slot::Literal(text.as_ref()),
            Self::Param => Slot::Param,
            Self::Keyed(key) => Slot::Keyed(key.as_ref()),
            Self::Wrapped(pre, post) => Slot::Wrapped(pre.as_ref(), post.as_ref()),
            Self::Quoted(pre, post) => Slot::Quoted(pre.as_ref(), post.as_ref()),
        }
    }

    fn literal_bytes(&self) -> usize {
        match self.borrowed() {
            Slot::Literal(text) | Slot::Keyed(text) => text.len(),
            Slot::Wrapped(pre, post) | Slot::Quoted(pre, post) => pre.len() + post.len(),
            Slot::Param => 0,
        }
    }
}

impl<'a> Slot<&'a str> {
    fn owned(self) -> Slot {
        match self {
            Self::Literal(text) => Slot::Literal(text.into()),
            Self::Param => Slot::Param,
            Self::Keyed(key) => Slot::Keyed(key.into()),
            Self::Wrapped(pre, post) => Slot::Wrapped(pre.into(), post.into()),
            Self::Quoted(pre, post) => Slot::Quoted(pre.into(), post.into()),
        }
    }

    fn colored(self) -> bool {
        matches!(self, Self::Wrapped(pre, post) if pre.contains('\x1b') || post.contains('\x1b'))
    }

    fn key(self) -> Option<&'a str> {
        match self {
            Self::Literal(text) => key_value(text).map(|(key, _)| key),
            Self::Keyed(key) => Some(key),
            _ => None,
        }
    }
}

/// A message unit: usually one whitespace token, a compound timestamp is one unit.
#[derive(Debug, Clone)]
struct Unit<'a> {
    text: Cow<'a, str>,
    ty: DataType,
    slot: Slot<&'a str>,
    /// Byte range in the message.
    span: Range<usize>,
}

/// `key=value` with a plain key and a non-empty value, or `key:value` (#98) where the key is a
/// word: no digits or dots, so neither a time nor `host:port`. The key includes the separator.
fn key_value(token: &str) -> Option<(&str, &str)> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    let word = |c: char| c.is_ascii_alphabetic() || c == '_';
    let at = token.find(['=', ':'])?;
    let (key, value) = (&token[..at], &token[at + 1..]);
    let ok = match token.as_bytes()[at] {
        b'=' => key.chars().all(plain),
        _ => key.chars().all(word),
    };
    (ok && !key.is_empty() && !value.is_empty()).then_some((&token[..=at], value))
}

fn is_label(label: &str) -> bool {
    label.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// One numeric argument in a labelled word such as `worker[7]` or `batch/10`.
/// Keep the label and its delimiters in the template.
fn labelled_number(word: &str) -> Option<(Range<usize>, DataType)> {
    if !matches!(
        word.as_bytes().last(),
        Some(b']' | b',' | b';' | b':' | b'0'..=b'9')
    ) {
        return None;
    }
    let delimiter = memchr::memchr2(b'[', b'/', word.as_bytes())?;
    if !is_label(&word[..delimiter]) {
        return None;
    }
    let start = delimiter + 1;
    let tail = word[start..].trim_end_matches([',', ';', ':']);
    let value = match word.as_bytes()[delimiter] {
        b'[' => tail.strip_suffix(']')?,
        _ => tail,
    };
    let ty = tokens::classify(value);
    matches!(ty, DataType::Int | DataType::Float).then_some((start..start + value.len(), ty))
}

/// The word without a sentence period or ellipsis behind a closing quote or bracket
/// (`'/tmp/a'.`, `'a'...`), which would otherwise hide the closer inside the value. A bare
/// `/tmp/a.` stays as it is.
fn before_period(word: &str) -> &str {
    Some(word.trim_end_matches('.'))
        .filter(|w| w.ends_with(['\'', '"', ')', ']', '}']))
        .unwrap_or(word)
}

fn wrapped_value(word: &str) -> Option<(Range<usize>, DataType)> {
    let inner = before_period(word).trim_matches(|c| "[](){},;:'\"".contains(c));
    // An explicit hexadecimal handle can follow an at-sign (#470). Keep
    // ordinary mentions and address-like strings on their existing path.
    if let Some(handle) = inner.strip_prefix('@')
        && (handle.starts_with("0x") || handle.starts_with("0X"))
        && tokens::classify(handle) == DataType::Hex
    {
        let start = word.find(handle)?;
        return Some((start..start + handle.len(), DataType::Hex));
    }
    if !inner.is_empty() && inner.len() < word.len() {
        let ty = tokens::classify(inner);
        // Level words stay literal here, too (#84).
        if !matches!(ty, DataType::String | DataType::Level) {
            let start = word.find(inner)?;
            return Some((start..start + inner.len(), ty));
        }
    }
    labelled_number(word)
}

/// Keep the key and outer color bytes as literals. Digits inside SGR
/// sequences say nothing about whether an assignment varies (#497, #503).
struct ColoredWord<'a> {
    pre: &'a str,
    value: &'a str,
    post: &'a str,
    assignment: bool,
}

fn colored_word(word: &str) -> Option<ColoredWord<'_>> {
    if !word.contains('\x1b') {
        return None;
    }
    let body = crate::text::trim_color(word);
    let assignment = key_value(body).filter(|(key, _)| key.ends_with('='));
    let value = match assignment {
        Some((_, raw)) => crate::text::trim_color(raw),
        None => body,
    };
    if value.is_empty() || value.contains('\x1b') {
        return None;
    }
    // A numeric value can also occur in the color code.
    let start = value.as_ptr() as usize - word.as_ptr() as usize;
    Some(ColoredWord {
        pre: &word[..start],
        value,
        post: &word[start + value.len()..],
        assignment: assignment.is_some(),
    })
}

fn color_edges(word: &str) -> Option<(&str, &str)> {
    colored_word(word).map(|w| (w.pre, w.post))
}

fn colored_value(word: &str) -> Option<(Slot<&str>, DataType)> {
    let ColoredWord {
        pre,
        value,
        post,
        assignment,
    } = colored_word(word)?;
    let ty = tokens::classify(value);
    if assignment && ty == DataType::String && !has_digit(value) {
        return Some((Slot::Literal(word), ty));
    }
    if !assignment && matches!(ty, DataType::String | DataType::Level) {
        let (range, ty) = wrapped_value(value)?;
        let start = pre.len();
        return Some((
            Slot::Wrapped(&word[..start + range.start], &word[start + range.end..]),
            ty,
        ));
    }
    Some((Slot::Wrapped(pre, post), ty))
}

/// Decide which bytes of one word can vary. The caller retains the full
/// word and its original message span regardless of the classification.
fn classify_word(
    word: &str,
    quote_aware: bool,
    colored: bool,
    command_suffix: Option<usize>,
) -> (Slot<&str>, DataType) {
    if quote_aware && let Some(range) = quoted::complete(word) {
        return if tokens::is_path(&word[range.clone()]) {
            (
                Slot::Wrapped(&word[..range.start], &word[range.end..]),
                DataType::Path,
            )
        } else {
            (Slot::Literal(word), DataType::String)
        };
    }
    if colored && let Some(classified) = colored_value(word) {
        return classified;
    }
    // A level word in a message is mostly prose (`in error state`, #84).
    let ty = match tokens::classify(word) {
        DataType::Level => DataType::String,
        ty => ty,
    };
    if ty == DataType::Path
        && let Some(len) = command_suffix
    {
        return (Slot::Wrapped("", &word[word.len() - len..]), ty);
    }
    if ty != DataType::String {
        return (Slot::Param, ty);
    }
    // Punctuation around typed values stays literal (#123).
    if let Some((value, inner_ty)) = wrapped_value(word) {
        return (
            Slot::Wrapped(&word[..value.start], &word[value.end..]),
            inner_ty,
        );
    }
    if let Some((key, value)) = key_value(word) {
        // Quotes around an assigned value stay literal, closed or not (`free="27.6 GiB"`).
        if let Some(quote) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            let body = value[1..].trim_end_matches([',', ';', '.']);
            let inner = body.strip_suffix(quote).unwrap_or(&value[1..]);
            let ty = tokens::classify(inner);
            if !inner.is_empty()
                && !inner.contains(quote)
                && (ty != DataType::String || has_digit(inner))
            {
                let start = key.len() + 1;
                let slot = Slot::Wrapped(&word[..start], &word[start + inner.len()..]);
                return (slot, ty);
            }
        }
        let ty = tokens::classify(value);
        if ty != DataType::String || has_digit(value) {
            return (Slot::Keyed(key), ty);
        }
    }
    (Slot::Literal(word), ty)
}

/// Splits a message into typed units. Typed values (numbers, IPs, timestamps, …) are
/// parameters from the start; a `key=value` with a typed or digit-bearing value keeps its key.
fn units(message: &str) -> Vec<Unit<'_>> {
    let quote_aware = quoted::may_contain_quote(message);
    let colored = memchr::memchr(0x1b, message.as_bytes()).is_some();
    let (words, endings) = if quote_aware {
        quoted::words(message)
    } else {
        (message.split_whitespace().collect(), Vec::new())
    };
    let mut endings = endings.into_iter().peekable();
    let at = |w: &str| w.as_ptr() as usize - message.as_ptr() as usize;
    let span = |a: &str, b: &str| at(a)..at(b) + b.len();
    let mut out = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let n =
            tokens::compound_timestamp(&words[i..words.len().min(i + tokens::MAX_COMPOUND_TOKENS)]);
        if n > 1 {
            out.push(Unit {
                text: words[i..i + n].join(" ").into(),
                ty: DataType::Timestamp,
                slot: Slot::Param,
                span: span(words[i], words[i + n - 1]),
            });
            i += n;
            continue;
        }
        let word = words[i];
        // Commands are scanned in source order. Skip any word positions
        // consumed by a preceding compound timestamp.
        while endings.next_if(|&(index, _)| index < i).is_some() {}
        let suffix = endings
            .next_if(|&(index, _)| index == i)
            .map(|(_, len)| len);
        let (slot, ty) = classify_word(word, quote_aware, colored, suffix);
        out.push(Unit {
            text: word.into(),
            ty,
            slot,
            span: span(word, word),
        });
        i += 1;
    }
    out
}

/// Slot after a template slot meets a unit: equal stays, same key keeps the key, else parameter.
fn merge<'a>(slot: Slot<&'a str>, unit: &'a Unit<'_>) -> Slot<&'a str> {
    if slot == unit.slot {
        return slot;
    }
    if let (Slot::Literal(a), Slot::Literal(b)) = (slot, unit.slot)
        && let Some((prefix, suffix)) = quoted::shared(a, b)
    {
        return Slot::Quoted(prefix, suffix);
    }
    if let (Slot::Literal(a), Slot::Literal(b)) = (slot, unit.slot)
        && let Some((pre, post)) = color_edges(a)
        && color_edges(b) == Some((pre, post))
    {
        return Slot::Wrapped(pre, post);
    }
    // A word seen before its quoted number (`app="web"`, then `app="web2"`) is the same shape.
    if let (Slot::Literal(a), Slot::Wrapped(pre, post)) = (slot, unit.slot)
        && assigned_key(unit.slot).is_some()
        && a.len() > pre.len() + post.len()
        && a.starts_with(pre)
        && a.ends_with(post)
    {
        return Slot::Wrapped(pre, post);
    }
    if matches!(
        (slot, unit.slot),
        (Slot::Literal(_), _) | (Slot::Keyed(_), Slot::Literal(_) | Slot::Wrapped(..))
    ) && let Some(key) = slot.key()
        && assigned_key(unit.slot) == Some(key)
    {
        return Slot::Keyed(key);
    }
    match (slot, unit.slot) {
        (Slot::Quoted(prefix, suffix), _)
            if quoted::matching(&unit.text, prefix, suffix).is_some() =>
        {
            slot
        }
        // Differing words in the same punctuation (`[ldap]`, `[nis]`): the punctuation stays
        // literal, as for typed values (#98).
        (Slot::Literal(a), Slot::Literal(b)) => match wrapper(a, b) {
            Some((pre, post)) => Slot::Wrapped(pre, post),
            None => Slot::Param,
        },
        (Slot::Wrapped(pre, post), _)
            if unit.text.len() > pre.len() + post.len()
                && unit.text.starts_with(pre)
                && unit.text.ends_with(post) =>
        {
            slot
        }
        // Other quotes or none around the same key: keep at least the key.
        (Slot::Wrapped(..), _)
            if assigned_key(slot).is_some_and(|key| assigned_key(unit.slot) == Some(key)) =>
        {
            Slot::Keyed(assigned_key(slot).unwrap_or_default())
        }
        _ => Slot::Param,
    }
}

/// The key of an assignment slot, also when its value's opening quote is part of the slot.
fn assigned_key(slot: Slot<&str>) -> Option<&str> {
    match slot {
        Slot::Wrapped(pre, _) => pre
            .strip_suffix(['"', '\''])
            .filter(|key| key.ends_with(['=', ':'])),
        _ => slot.key(),
    }
}

/// `merge(slot, unit) == slot` for literals and keys, without allocating: it runs for every
/// position of every template in a group (#151).
fn keeps(slot: Slot<&str>, unit: &Unit) -> bool {
    match (slot, unit.slot) {
        (a, b) if a == b => true,
        (Slot::Keyed(k), Slot::Literal(_)) => {
            key_value(&unit.text).is_some_and(|(key, _)| key == k)
        }
        _ => false,
    }
}

/// Delimiters shared by two different values. A labelled parenthesis stays
/// literal until two numeric variants meet in an existing cluster.
fn wrapper<'a>(a: &'a str, b: &str) -> Option<(&'a str, &'a str)> {
    let same_punct = |(a, b): &(u8, u8)| a == b && b"[](){},;:'\"".contains(a);
    // A shared `label(` belongs to the template like leading punctuation (`QUrl("x")`).
    let label = a
        .split_once('(')
        .filter(|(label, _)| is_label(label) && b.starts_with(&a[..label.len() + 1]))
        .map_or(0, |(label, _)| label.len() + 1);
    let pre = label
        + a.bytes()
            .zip(b.bytes())
            .skip(label)
            .take_while(same_punct)
            .count();
    let (body_a, body_b) = (before_period(a), before_period(b));
    let period = (a.len() - body_a.len()).min(b.len() - body_b.len());
    let closers = a[pre..a.len() - period]
        .bytes()
        .rev()
        .zip(b[pre..b.len() - period].bytes().rev())
        .take_while(same_punct)
        .count();
    let post = if closers > 0 { closers + period } else { 0 };
    if label > 0 && !a[a.len() - post..].contains(')') {
        return None;
    }
    let (inner_a, inner_b) = (&a[pre..a.len() - post], &b[pre..b.len() - post]);
    (pre + post > 0 && !inner_a.is_empty() && !inner_b.is_empty() && inner_a != inner_b)
        .then(|| (&a[..pre], &a[a.len() - post..]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointKind {
    Ipv4,
    BracketedIpv6,
    HashIpv4,
    HashIpv6,
}

impl EndpointKind {
    fn separator(self) -> &'static str {
        match self {
            Self::Ipv4 => ":",
            Self::BracketedIpv6 => "]:",
            Self::HashIpv4 | Self::HashIpv6 => "#",
        }
    }

    fn address_type(self) -> DataType {
        match self {
            Self::Ipv4 | Self::HashIpv4 => DataType::Ipv4,
            Self::BracketedIpv6 | Self::HashIpv6 => DataType::Ipv6,
        }
    }
}

/// A typed address and port within one message token. These subspans affect rendering
/// and parameter extraction. Drain still compares the original one-slot token.
struct Endpoint<'a> {
    prefix: &'a str,
    address: &'a str,
    port: &'a str,
    suffix: &'a str,
    kind: EndpointKind,
}

impl<'a> Endpoint<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        if !text.contains(':') && !text.contains('#') {
            return None;
        }
        let value = key_value(text)
            .filter(|(key, _)| key.ends_with('='))
            .map_or(text, |(_, value)| value);
        let endpoint = value.trim_end_matches([',', ';', ')', '}']);
        let hash = endpoint.contains('#');
        let (address, port) = endpoint.rsplit_once(if hash { '#' } else { ':' })?;
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        port.parse::<u16>().ok()?;
        // A hash unambiguously separates a bare IPv6 address from its port (#469).
        let (address, kind) = if hash {
            let kind = match address.parse::<std::net::IpAddr>().ok()? {
                std::net::IpAddr::V4(_) => EndpointKind::HashIpv4,
                std::net::IpAddr::V6(_) => EndpointKind::HashIpv6,
            };
            (address, kind)
        } else if address.starts_with('[') {
            let inner = address.strip_prefix('[')?.strip_suffix(']')?;
            inner.parse::<Ipv6Addr>().ok()?;
            (inner, EndpointKind::BracketedIpv6)
        } else {
            address.parse::<Ipv4Addr>().ok()?;
            (address, EndpointKind::Ipv4)
        };
        let prefix_len =
            text.len() - value.len() + usize::from(kind == EndpointKind::BracketedIpv6);
        Some(Self {
            prefix: &text[..prefix_len],
            address,
            port,
            suffix: &value[endpoint.len()..],
            kind,
        })
    }
}

/// A projection is retained only when all messages at this slot have the same delimiters
/// and address family. An incompatible message falls back to the original slot.
#[derive(Debug, Clone)]
struct EndpointShape {
    prefix: String,
    suffix: String,
    kind: EndpointKind,
}

impl EndpointShape {
    fn bytes(&self) -> usize {
        self.prefix.len() + self.suffix.len()
    }

    fn matches(&self, value: &Endpoint<'_>) -> bool {
        self.kind == value.kind && self.prefix == value.prefix && self.suffix == value.suffix
    }
}

#[derive(Debug, Clone)]
struct Cluster {
    slots: Vec<Slot>,
    /// Types of the values at each position, for typed parameters (#19).
    types: Vec<TypeCounts>,
    endpoints: Vec<(usize, EndpointShape)>,
    projections: Vec<(usize, Projection)>,
    count: u64,
}

impl Cluster {
    /// Numeric endpoints with different families or port delimiters need different
    /// templates. A non-endpoint can still generalize the existing slot.
    fn endpoint_families_fit(&self, units: &[Unit]) -> bool {
        self.endpoints.iter().all(|(i, shape)| {
            let text = &units[*i].text;
            Endpoint::parse(text).is_none_or(|value| value.kind == shape.kind)
        })
    }

    /// Share of positions that match structurally (equal literal, or same key); and the
    /// parameter count (Drain prefers the more general template on ties).
    /// With `strict`, templates whose literal words differ too much have similarity 0.
    fn similarity(&self, units: &[Unit], strict: bool, saturated: bool) -> (f32, usize) {
        let (mut equal, mut params, mut differing) = (0, 0, 0);
        for (slot, unit) in self.slots.iter().zip(units) {
            let slot = slot.borrowed();
            // The final template must be able to reproduce the original
            // escapes without including them in the parameter (#497).
            if (slot.colored() || unit.slot.colored())
                && slot != unit.slot
                && !matches!((slot, unit.slot),
                    (Slot::Wrapped(pre, post), Slot::Literal(value))
                        if color_edges(value) == Some((pre, post)))
            {
                return (0.0, params);
            }
            match (slot, unit.slot) {
                (Slot::Param, _) => params += 1,
                // Merging two distinct quoted assignments would put the key
                // itself inside the projected value (#489).
                (Slot::Wrapped(a, _), Slot::Wrapped(b, _))
                    if slot != unit.slot && (a.contains('=') || b.contains('=')) =>
                {
                    return (0.0, params);
                }
                (Slot::Wrapped(..) | Slot::Quoted(..), _) => {}
                _ if keeps(slot, unit) => equal += 1,
                (Slot::Literal(a), Slot::Literal(b)) if strict => {
                    // Values of the same key are no differing words.
                    differing += usize::from(
                        !has_digit(a)
                            && !has_digit(b)
                            && slot.key().is_none_or(|key| unit.slot.key() != Some(key)),
                    );
                }
                (Slot::Keyed(_), Slot::Keyed(_)) if strict => differing += 1,
                _ => {}
            }
        }
        if strict && (equal as f32) < LITERAL_SIMILARITY * (equal + differing) as f32 {
            return (0.0, params);
        }
        let equal = equal + if saturated { params } else { 0 };
        (equal as f32 / self.slots.len().max(1) as f32, params)
    }

    /// The message has exactly this template's shape: equal literals and keys, parameters of the
    /// same type in the same punctuation. Such a message belongs here even when it has too few
    /// literals for [`SIMILARITY`], e.g. `42` or `200 350ms` (#77).
    fn same_shape(&self, units: &[Unit]) -> bool {
        self.slots.len() == units.len()
            && self
                .slots
                .iter()
                .zip(units)
                .zip(&self.types)
                .all(|((s, u), t)| {
                    s.borrowed() == u.slot
                        && (!matches!(s, Slot::Param | Slot::Wrapped(..) | Slot::Quoted(..))
                            || discriminant(&t.get()) == discriminant(&u.ty))
                })
    }
}

/// Templates with the same [`Drain`] group key, in id order.
#[derive(Debug, Default)]
struct Group {
    ids: Vec<usize>,
    /// Templates by the hash of a literal or key behind the prefix and its position; only kept
    /// for large groups (#151). Entries may be outdated (the literal became a parameter later)
    /// or collide, never missing: candidates are always compared in full.
    index: Option<HashMap<u64, Vec<u32>>>,
}

/// Groups of this many templates get an index; smaller ones are compared linearly.
const INDEXED: usize = 64;

/// Index key of a literal word (or `key`, for `key=<*>`) at a position.
fn posting(position: usize, keyed: bool, word: &str) -> u64 {
    let mut h = DefaultHasher::new();
    (position, keyed, word).hash(&mut h);
    h.finish()
}

fn slot_posting(position: usize, slot: Slot<&str>) -> Option<u64> {
    match slot {
        Slot::Literal(w) => Some(posting(position, false, w)),
        Slot::Keyed(k) => Some(posting(position, true, k)),
        Slot::Param | Slot::Wrapped(..) | Slot::Quoted(..) => None,
    }
}

impl Group {
    fn push(&mut self, id: usize, clusters: &[Cluster]) {
        self.ids.push(id);
        if self.index.is_some() {
            self.add_postings(id, &clusters[id].slots);
        } else if self.ids.len() >= INDEXED {
            self.index = Some(HashMap::new());
            for id in self.ids.clone() {
                self.add_postings(id, &clusters[id].slots);
            }
        }
    }

    fn add_postings(&mut self, id: usize, slots: &[Slot]) {
        for (i, slot) in slots.iter().enumerate().skip(PREFIX) {
            self.add_posting(id, i, slot);
        }
    }

    fn add_posting(&mut self, id: usize, position: usize, slot: &Slot) {
        if let (Some(index), Some(key)) = (&mut self.index, slot_posting(position, slot.borrowed()))
        {
            index.entry(key).or_default().push(id as u32);
        }
    }

    /// Templates that can match `units`, in id order. Without literals behind the prefix, or
    /// when an equal prefix alone reaches [`SIMILARITY`], that is every template of the group.
    fn candidates(&self, units: &[Unit]) -> Cow<'_, [usize]> {
        let literal = |u: &Unit| matches!(u.slot, Slot::Literal(_) | Slot::Keyed(_));
        let Some(index) = &self.index else {
            return Cow::Borrowed(&self.ids);
        };
        // A saturated group matches by parameters, too: the literal index cannot find those.
        if self.ids.len() >= SATURATED
            || PREFIX as f32 / units.len() as f32 >= SIMILARITY
            || !units.iter().skip(PREFIX).any(literal)
        {
            return Cow::Borrowed(&self.ids);
        }
        let mut out = Vec::new();
        for (i, unit) in units.iter().enumerate().skip(PREFIX) {
            // Like `keeps`: an equal slot, or a key that stays for a literal `key=word`.
            let equal = slot_posting(i, unit.slot);
            let key = match &unit.slot {
                Slot::Literal(w) => key_value(w).map(|(k, _)| posting(i, true, k)),
                _ => None,
            };
            for key in [equal, key].into_iter().flatten() {
                out.extend(index.get(&key).into_iter().flatten().map(|&id| id as usize));
            }
        }
        out.sort_unstable();
        out.dedup();
        Cow::Owned(out)
    }
}

type GroupKey = (usize, Vec<String>);

/// Online template miner.
#[derive(Debug, Default)]
pub struct Drain {
    clusters: Vec<Cluster>,
    groups: HashMap<GroupKey, Group>,
    /// Slots over all clusters, bounded by [`MAX_SLOTS`].
    slots: usize,
    /// Bytes in retained literals and group keys.
    literal_bytes: usize,
    /// Messages that got no template because of a limit.
    unmined: u64,
}

fn has_digit(word: &str) -> bool {
    word.bytes().any(|b| b.is_ascii_digit())
}

/// Group key token: parameters and tokens with digits vary too often to select a group
/// (Drain's rule).
fn key_token(unit: &Unit) -> String {
    if matches!(unit.slot, Slot::Literal(_))
        && let Some(range) = quoted::complete(&unit.text)
    {
        return format!(
            "{}<*>{}",
            &unit.text[..range.start],
            &unit.text[range.end..]
        );
    }
    match unit.slot {
        Slot::Literal(t) if !has_digit(t) => t.into(),
        // A word before `:` may as well be a host name that varies (`wpad:80`).
        Slot::Keyed(k) if k.ends_with('=') => k.into(),
        _ => "<*>".into(),
    }
}

fn within_message_limits(message: &str) -> bool {
    message.len() <= MAX_MESSAGE_BYTES && message.split_whitespace().nth(MAX_UNITS).is_none()
}

impl Drain {
    /// Adds a message and returns its template id. Oversized messages return `None`.
    /// Once the template, slot or literal budget is reached, existing templates still match.
    pub fn add(&mut self, message: &str) -> Option<usize> {
        let id = self.mine(message);
        self.unmined += u64::from(id.is_none());
        id
    }

    /// Messages that got no template because of a limit: the template list is incomplete.
    pub fn unmined(&self) -> u64 {
        self.unmined
    }

    /// Number of retained templates without materializing their text or parameters.
    pub fn template_count(&self) -> usize {
        self.clusters.len()
    }

    fn mine(&mut self, message: &str) -> Option<usize> {
        // Counted before anything is allocated per word.
        if !within_message_limits(message) {
            return None;
        }
        let units = units(message);
        let key = (
            units.len(),
            units.iter().take(PREFIX).map(key_token).collect(),
        );
        // Looked up, not inserted: only a new cluster creates a group, so keys of messages
        // rejected at the template limit do not accumulate (#76).
        let existing = self.groups.get(&key);
        let candidates = existing.map(|g| g.candidates(&units));
        let group = candidates.as_deref().unwrap_or_default();
        let strict = existing.is_none_or(|g| g.ids.len() < VARYING);
        let saturated = existing.is_some_and(|g| g.ids.len() >= SATURATED);
        let best = group
            .iter()
            .filter(|&&id| self.clusters[id].endpoint_families_fit(&units))
            .map(|&id| (id, self.clusters[id].similarity(&units, strict, saturated)))
            .max_by(|a, b| a.1.0.total_cmp(&b.1.0).then(a.1.1.cmp(&b.1.1)))
            .filter(|(_, (sim, _))| *sim >= SIMILARITY || units.is_empty())
            .map(|(id, _)| id)
            .or_else(|| {
                group.iter().copied().find(|&id| {
                    self.clusters[id].same_shape(&units)
                        && self.clusters[id].endpoint_families_fit(&units)
                })
            });
        let id = match best {
            Some(id) => {
                self.update_cluster(id, &key, &units);
                id
            }
            None => self.create_cluster(key, &units)?,
        };
        let cluster = &mut self.clusters[id];
        cluster.count += 1;
        for (counts, unit) in cluster.types.iter_mut().zip(units) {
            counts.add(unit.ty);
        }
        Some(id)
    }

    fn update_cluster(&mut self, id: usize, key: &GroupKey, units: &[Unit<'_>]) {
        let cluster = &mut self.clusters[id];
        let group = self.groups.get_mut(key).expect("template of this group");
        cluster.endpoints.retain(|(position, shape)| {
            let matched = Endpoint::parse(&units[*position].text)
                .is_some_and(|endpoint| shape.matches(&endpoint));
            if !matched {
                self.literal_bytes -= shape.bytes();
            }
            matched
        });
        cluster.projections.retain_mut(|(position, shape)| {
            if shape.observe(&units[*position].text) {
                true
            } else {
                self.literal_bytes -= shape.sample_bytes();
                false
            }
        });
        for (i, (slot, unit)) in cluster.slots.iter_mut().zip(units).enumerate() {
            let current = slot.borrowed();
            let merged = merge(current, unit);
            if merged != current {
                self.literal_bytes =
                    self.literal_bytes - slot.literal_bytes() + merged.literal_bytes();
                *slot = merged.owned();
                if i >= PREFIX {
                    group.add_posting(id, i, slot);
                }
            }
        }
    }

    fn create_cluster(&mut self, key: GroupKey, units: &[Unit<'_>]) -> Option<usize> {
        if self.clusters.len() >= MAX_TEMPLATES || self.slots + units.len() > MAX_SLOTS {
            return None;
        }
        let mut bytes = units
            .iter()
            .map(|unit| unit.slot.literal_bytes())
            .sum::<usize>();
        if !self.groups.contains_key(&key) {
            bytes += key.1.iter().map(String::len).sum::<usize>();
        }
        let endpoints: Vec<_> = units
            .iter()
            .enumerate()
            .filter_map(|(i, unit)| {
                let endpoint = Endpoint::parse(&unit.text)?;
                let shape = EndpointShape {
                    prefix: endpoint.prefix.to_owned(),
                    suffix: endpoint.suffix.to_owned(),
                    kind: endpoint.kind,
                };
                bytes += shape.bytes();
                Some((i, shape))
            })
            .collect();
        let projections: Vec<_> = units
            .iter()
            .enumerate()
            .filter_map(|(i, unit)| {
                if self.literal_bytes + bytes + unit.text.len() > MAX_LITERAL_BYTES {
                    return None;
                }
                let shape = Projection::new(&unit.text, &unit.ty)?;
                bytes += shape.sample_bytes();
                Some((i, shape))
            })
            .collect();
        if self.literal_bytes + bytes > MAX_LITERAL_BYTES {
            return None;
        }
        let id = self.clusters.len();
        self.slots += units.len();
        self.literal_bytes += bytes;
        self.clusters.push(Cluster {
            slots: units.iter().map(|u| u.slot.owned()).collect(),
            types: vec![TypeCounts::default(); units.len()],
            endpoints,
            projections,
            count: 0,
        });
        let group = self.groups.entry(key).or_default();
        group.push(id, &self.clusters);
        Some(id)
    }

    /// Byte ranges of the parameter values of `message` in template `id` as it is now, in
    /// template order (#87): the whole unit for `<*>`, the value after `key=`, the part inside
    /// the punctuation of a wrapped parameter. `None` if the message does not have the
    /// template's shape: no values are guessed.
    pub fn params(&self, id: usize, message: &str) -> Option<Vec<Range<usize>>> {
        let cluster = self.clusters.get(id)?;
        if !within_message_limits(message) {
            return None;
        }
        let units = units(message);
        if units.len() != cluster.slots.len() {
            return None;
        }
        let mut out = Vec::new();
        let mut endpoints = cluster.endpoints.iter().peekable();
        let mut projections = cluster.projections.iter().peekable();
        for (position, (slot, unit)) in cluster.slots.iter().zip(&units).enumerate() {
            let Range { start, end } = unit.span.clone();
            let text = &message[unit.span.clone()];
            let endpoint = endpoints.next_if(|(i, _)| *i == position);
            if let Some((_, shape)) = projections.next_if(|(i, _)| *i == position)
                && shape.varies()
            {
                shape.push_ranges(text, start, &mut out)?;
                continue;
            }
            if let Some((_, shape)) = endpoint
                && !matches!(slot, Slot::Literal(_))
            {
                let value = Endpoint::parse(text).filter(|value| shape.matches(value))?;
                let ip_start = start + shape.prefix.len();
                let ip_end = ip_start + value.address.len();
                let port_start = ip_end + shape.kind.separator().len();
                out.push(ip_start..ip_end);
                out.push(port_start..port_start + value.port.len());
                continue;
            }
            match slot {
                Slot::Literal(l) if *l == unit.text => {}
                Slot::Param => out.push(start..end),
                Slot::Keyed(k) => {
                    let (key, _) = key_value(text).filter(|(key, _)| key == k)?;
                    out.push(start + key.len()..end);
                }
                Slot::Quoted(pre, post) => {
                    let range = quoted::matching(text, pre, post)?;
                    out.push(start + range.start..start + range.end);
                }
                Slot::Wrapped(pre, post)
                    if text.len() > pre.len() + post.len()
                        && text.starts_with(pre.as_str())
                        && text.ends_with(post.as_str()) =>
                {
                    out.push(start + pre.len()..end - post.len());
                }
                _ => return None,
            }
        }
        Some(out)
    }

    /// Current templates, indexed by the ids [`Drain::add`] returned. Literals carry the
    /// separating spaces, so the template text is the concatenation of its tokens.
    pub fn templates(&self) -> Vec<Template> {
        self.clusters
            .iter()
            .map(|c| {
                let mut tokens = Vec::new();
                let mut literal = String::new();
                let mut endpoints = c.endpoints.iter().peekable();
                let mut projections = c.projections.iter().peekable();
                for (i, (slot, types)) in c.slots.iter().zip(&c.types).enumerate() {
                    if i > 0 {
                        literal.push(' ');
                    }
                    let endpoint = endpoints.next_if(|(position, _)| *position == i);
                    if let Some((_, shape)) = projections.next_if(|(position, _)| *position == i)
                        && shape.varies()
                    {
                        shape.render(&mut literal, &mut tokens);
                        continue;
                    }
                    if let Some((_, shape)) = endpoint
                        && !matches!(slot, Slot::Literal(_))
                    {
                        literal.push_str(&shape.prefix);
                        if !literal.is_empty() {
                            tokens.push(TemplateToken::Literal(std::mem::take(&mut literal)));
                        }
                        tokens.push(TemplateToken::Param(shape.kind.address_type()));
                        tokens.push(TemplateToken::Literal(shape.kind.separator().into()));
                        tokens.push(TemplateToken::Param(DataType::Int));
                        literal.push_str(&shape.suffix);
                        continue;
                    }
                    match slot {
                        Slot::Literal(s) => {
                            literal.push_str(s);
                            continue;
                        }
                        Slot::Keyed(k) => literal.push_str(k),
                        Slot::Wrapped(pre, _) | Slot::Quoted(pre, _) => literal.push_str(pre),
                        Slot::Param => {}
                    }
                    if !literal.is_empty() {
                        tokens.push(TemplateToken::Literal(std::mem::take(&mut literal)));
                    }
                    tokens.push(TemplateToken::Param(types.get()));
                    if let Slot::Wrapped(_, post) | Slot::Quoted(_, post) = slot {
                        literal.push_str(post);
                    }
                }
                if !literal.is_empty() {
                    tokens.push(TemplateToken::Literal(literal));
                }
                Template {
                    fingerprint: Some(fingerprint(&tokens)),
                    tokens,
                    events: c.count,
                }
            })
            .collect()
    }
}

/// Template text with `<*>` for parameters.
pub fn text(template: &Template) -> String {
    template
        .tokens
        .iter()
        .map(|t| match t {
            TemplateToken::Literal(s) => s.as_str(),
            TemplateToken::Param(_) => "<*>",
        })
        .collect()
}

/// Words before a parameter that say nothing about it.
const FILLER: [&str; 14] = [
    "a", "an", "and", "as", "at", "by", "for", "in", "is", "of", "on", "or", "the", "with",
];

/// Name of each parameter from its context (#136): the word directly before it (`port <*>` →
/// `port`, `uid=<*>` → `uid`, `user: [<*>]` → `user`), verbatim. `None` without such a word,
/// for filler words, and for a name the template uses twice: no meaning is guessed.
pub fn param_names(template: &Template) -> Vec<Option<String>> {
    let mut names = Vec::new();
    let mut before = "";
    for token in &template.tokens {
        match token {
            TemplateToken::Literal(l) => before = l,
            TemplateToken::Param(_) => {
                // `key= <*>`: the key has an empty value, the parameter is something else.
                let empty_key = before.trim_end() != before && before.trim_end().ends_with('=');
                let word = before
                    .trim_end_matches(|c: char| c.is_whitespace() || "=:[(\"'<#".contains(c))
                    .split_whitespace()
                    .next_back()
                    .map(|w| w.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()))
                    .filter(|_| !empty_key)
                    .filter(|w| {
                        w.starts_with(|c: char| c.is_ascii_alphabetic())
                            && w.chars()
                                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
                            && !FILLER.contains(&w.to_ascii_lowercase().as_str())
                    });
                names.push(word.map(str::to_string));
                before = "";
            }
        }
    }
    let twice = |n: &String| names.iter().flatten().filter(|m| *m == n).count() > 1;
    names
        .iter()
        .map(|n| n.clone().filter(|n| !twice(n)))
        .collect()
}

/// Stable identification of a finished template (#46): FNV-1a over the literals and parameter
/// types. Independent of the template id, the run and the Rust version (unlike `DefaultHasher`).
pub fn fingerprint(tokens: &[TemplateToken]) -> u64 {
    hash(tokens, true)
}

/// Like [`fingerprint`] without the parameter types (#88): equal for templates with the same
/// text whose parameters were typed differently, e.g. `took <int>` in one file and
/// `took <float>` in another.
pub fn structure_fingerprint(tokens: &[TemplateToken]) -> u64 {
    hash(tokens, false)
}

fn hash(tokens: &[TemplateToken], typed: bool) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for t in tokens {
        match t {
            TemplateToken::Literal(s) => {
                feed(b"L");
                feed(s.as_bytes());
            }
            TemplateToken::Param(ty) => {
                feed(b"P");
                if typed {
                    feed(ty.name().as_bytes());
                }
            }
        }
        feed(&[0]);
    }
    hash
}

#[cfg(test)]
mod tests;

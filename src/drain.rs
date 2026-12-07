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
        Some(b']' | b',' | b';' | b'0'..=b'9')
    ) {
        return None;
    }
    let delimiter = memchr::memchr2(b'[', b'/', word.as_bytes())?;
    if !is_label(&word[..delimiter]) {
        return None;
    }
    let start = delimiter + 1;
    let tail = word[start..].trim_end_matches([',', ';']);
    let value = match word.as_bytes()[delimiter] {
        b'[' => tail.strip_suffix(']')?,
        _ => tail,
    };
    let ty = tokens::classify(value);
    matches!(ty, DataType::Int | DataType::Float).then_some((start..start + value.len(), ty))
}

/// The word without a sentence period behind a closing quote or bracket (`'/tmp/a'.`), which
/// would otherwise hide the closer inside the value. A bare `/tmp/a.` stays as it is.
fn before_period(word: &str) -> &str {
    word.strip_suffix('.')
        .filter(|w| w.ends_with(['\'', '"', ')', ']', '}']))
        .unwrap_or(word)
}

fn wrapped_value(word: &str) -> Option<(Range<usize>, DataType)> {
    let inner = before_period(word).trim_matches(|c| "[](){},;:'\"".contains(c));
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

/// Splits a message into typed units. Typed values (numbers, IPs, timestamps, …) are
/// parameters from the start; a `key=value` with a typed or digit-bearing value keeps its key.
fn units(message: &str) -> Vec<Unit<'_>> {
    let quote_aware = quoted::may_contain_quote(message);
    let words: Vec<&str> = if quote_aware {
        quoted::words(message)
    } else {
        message.split_whitespace().collect()
    };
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
        if quote_aware && quoted::complete(word).is_some() {
            out.push(Unit {
                text: word.into(),
                ty: DataType::String,
                slot: Slot::Literal(word),
                span: span(word, word),
            });
            i += 1;
            continue;
        }
        // A level word in a message is mostly prose (`in error state`): it stays literal and
        // becomes a parameter only when it varies, like any word (#84).
        let ty = match tokens::classify(word) {
            DataType::Level => DataType::String,
            ty => ty,
        };
        // A typed value in punctuation (`[uuid]`, `(10.0.0.1)`, `42,`) varies like the value
        // itself; the punctuation stays literal (#123).
        if ty == DataType::String
            && let Some((value, inner_ty)) = wrapped_value(word)
        {
            out.push(Unit {
                text: word.into(),
                ty: inner_ty,
                slot: Slot::Wrapped(&word[..value.start], &word[value.end..]),
                span: span(word, word),
            });
            i += 1;
            continue;
        }
        let (slot, ty) = if ty != DataType::String {
            (Slot::Param, ty)
        } else if let Some((key, value)) = key_value(word) {
            let ty = tokens::classify(value);
            if ty != DataType::String || has_digit(value) {
                (Slot::Keyed(key), ty)
            } else {
                (Slot::Literal(word), ty)
            }
        } else {
            (Slot::Literal(word), ty)
        };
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
    if matches!(
        (slot, unit.slot),
        (Slot::Literal(_), _) | (Slot::Keyed(_), Slot::Literal(_))
    ) && let Some(key) = slot.key()
        && unit.slot.key() == Some(key)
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
        _ => Slot::Param,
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
    if let Some((label, inner)) = a.split_once('(')
        && is_label(label)
    {
        let prefix = &a[..label.len() + 1];
        let number = |inner: &str| {
            inner
                .strip_suffix(')')
                .is_some_and(|s| s.parse::<i64>().is_ok())
        };
        if number(inner) && b.strip_prefix(prefix).is_some_and(number) {
            return Some((prefix, ")"));
        }
    }
    let same_punct = |(a, b): &(u8, u8)| a == b && b"[](){},;:'\"".contains(a);
    let pre = a.bytes().zip(b.bytes()).take_while(same_punct).count();
    let (body_a, body_b) = (before_period(a), before_period(b));
    let period = usize::from(body_a.len() < a.len() && body_b.len() < b.len());
    let closers = a[pre..a.len() - period]
        .bytes()
        .rev()
        .zip(b[pre..b.len() - period].bytes().rev())
        .take_while(same_punct)
        .count();
    let post = if closers > 0 { closers + period } else { 0 };
    let (inner_a, inner_b) = (&a[pre..a.len() - post], &b[pre..b.len() - post]);
    (pre + post > 0 && !inner_a.is_empty() && !inner_b.is_empty() && inner_a != inner_b)
        .then(|| (&a[..pre], &a[a.len() - post..]))
}

/// A typed address and port within one message token. These subspans affect rendering
/// and parameter extraction. Drain still compares the original one-slot token.
struct Endpoint<'a> {
    prefix: &'a str,
    address: &'a str,
    port: &'a str,
    suffix: &'a str,
    ipv6: bool,
}

impl<'a> Endpoint<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        if !text.contains(':') {
            return None;
        }
        let value = key_value(text)
            .filter(|(key, _)| key.ends_with('='))
            .map_or(text, |(_, value)| value);
        let endpoint = value.trim_end_matches([',', ';', ')', '}']);
        let (address, port) = endpoint.rsplit_once(':')?;
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        port.parse::<u16>().ok()?;
        let ipv6 = address.starts_with('[');
        let address = if ipv6 {
            let inner = address.strip_prefix('[')?.strip_suffix(']')?;
            inner.parse::<Ipv6Addr>().ok()?;
            inner
        } else {
            address.parse::<Ipv4Addr>().ok()?;
            address
        };
        let prefix_len = text.len() - value.len() + usize::from(ipv6);
        Some(Self {
            prefix: &text[..prefix_len],
            address,
            port,
            suffix: &value[endpoint.len()..],
            ipv6,
        })
    }
}

/// A projection is retained only when all messages at this slot have the same delimiters
/// and address family. An incompatible message falls back to the original slot.
#[derive(Debug, Clone)]
struct EndpointShape {
    prefix: String,
    suffix: String,
    ipv6: bool,
}

impl EndpointShape {
    fn bytes(&self) -> usize {
        self.prefix.len() + self.suffix.len()
    }

    fn separator(&self) -> &'static str {
        if self.ipv6 { "]:" } else { ":" }
    }

    fn matches(&self, value: &Endpoint<'_>) -> bool {
        self.ipv6 == value.ipv6 && self.prefix == value.prefix && self.suffix == value.suffix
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
    /// Two numeric endpoints with different bracket syntax need different
    /// templates. A non-endpoint can still generalize the existing slot.
    fn endpoint_families_fit(&self, units: &[Unit]) -> bool {
        self.endpoints.iter().all(|(i, shape)| {
            let text = &units[*i].text;
            let bracketed = text.starts_with('[')
                || text
                    .split_once('=')
                    .is_some_and(|(_, value)| value.starts_with('['));
            bracketed == shape.ipv6 || Endpoint::parse(text).is_none()
        })
    }

    /// Share of positions that match structurally (equal literal, or same key); and the
    /// parameter count (Drain prefers the more general template on ties).
    /// With `strict`, templates whose literal words differ too much have similarity 0.
    fn similarity(&self, units: &[Unit], strict: bool) -> (f32, usize) {
        let (mut equal, mut params, mut differing) = (0, 0, 0);
        for (slot, unit) in self.slots.iter().zip(units) {
            let slot = slot.borrowed();
            match (slot, unit.slot) {
                (Slot::Param, _) => params += 1,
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
        if PREFIX as f32 / units.len() as f32 >= SIMILARITY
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

/// Online template miner.
#[derive(Debug, Default)]
pub struct Drain {
    clusters: Vec<Cluster>,
    groups: HashMap<(usize, Vec<String>), Group>,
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
    if let Some(range) = quoted::complete(&unit.text) {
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
        let best = group
            .iter()
            .filter(|&&id| self.clusters[id].endpoint_families_fit(&units))
            .map(|&id| (id, self.clusters[id].similarity(&units, strict)))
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
                let cluster = &mut self.clusters[id];
                let group = self.groups.get_mut(&key).expect("template of this group");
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
                for (i, (slot, unit)) in cluster.slots.iter_mut().zip(&units).enumerate() {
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
                id
            }
            None => {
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
                            ipv6: endpoint.ipv6,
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
                id
            }
        };
        let cluster = &mut self.clusters[id];
        cluster.count += 1;
        for (counts, unit) in cluster.types.iter_mut().zip(units) {
            counts.add(unit.ty);
        }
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
                let port_start = ip_end + shape.separator().len();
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
                        let address_type = if shape.ipv6 {
                            DataType::Ipv6
                        } else {
                            DataType::Ipv4
                        };
                        tokens.push(TemplateToken::Param(address_type));
                        tokens.push(TemplateToken::Literal(shape.separator().into()));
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
mod tests {
    use super::*;

    fn mine(messages: &[&str]) -> (Vec<Option<usize>>, Vec<String>) {
        let mut drain = Drain::default();
        let ids = messages.iter().map(|m| drain.add(m)).collect();
        (ids, drain.templates().iter().map(text).collect())
    }

    #[test]
    fn params_against_the_final_template() {
        let mut drain = Drain::default();
        let first = "session 7 opened for root at 2026-11-24 10:00:00 uid=0 [10.0.0.1]";
        drain.add(first);
        // Generalizes `root` after the first message was seen.
        drain.add("session 8 opened for bob at 2026-11-24 10:00:01 uid=1000 [10.0.0.2]");
        let values = |m: &str| {
            drain
                .params(0, m)
                .map(|r| r.into_iter().map(|r| m[r].to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            values(first).unwrap(),
            ["7", "root", "2026-11-24 10:00:00", "0", "10.0.0.1"]
        );
        // Whitespace inside a compound timestamp is kept; spans index the original message.
        assert_eq!(
            values("session  9 opened for x at 2026-11-24  10:00:02 uid=5 [10.0.0.3]").unwrap(),
            ["9", "x", "2026-11-24  10:00:02", "5", "10.0.0.3"]
        );
        // Another shape: no values.
        assert_eq!(
            values("session 9 closed for x at now uid=5 [10.0.0.3]"),
            None
        );
        assert_eq!(values("session 9"), None);
        assert_eq!(drain.params(5, first), None);
    }

    #[test]
    fn parameter_names_from_context() {
        let mut drain = Drain::default();
        drain.add("Failed password for root from 10.0.0.1 port 22 uid=0 user: [41] 5 6 ssh2");
        drain.add("Failed password for bob from 10.0.0.2 port 23 uid=1 user: [42] 7 8 ssh2");
        let names = param_names(&drain.templates()[0]);
        let n = |s: &str| Some(s.to_string());
        assert_eq!(
            text(&drain.templates()[0]),
            "Failed password for <*> from <*> port <*> uid=<*> user: [<*>] <*> <*> ssh2"
        );
        // `for` is a filler; the last two have no word before them.
        assert_eq!(
            names,
            [None, n("from"), n("port"), n("uid"), n("user"), None, None]
        );
        drain.add("x ruser= 10.0.0.1 [client 10.0.0.2]");
        drain.add("x ruser= 10.0.0.3 [client 10.0.0.4]");
        assert_eq!(param_names(&drain.templates()[1]), [None, n("client")]);
        drain.add("copy from 1 to 2 from 3");
        drain.add("copy from 4 to 5 from 6");
        assert_eq!(param_names(&drain.templates()[2]), [None, n("to"), None]);
    }

    #[test]
    fn level_words_stay_literal_until_they_vary() {
        let (_, templates) = mine(&[
            "worker 1 in error state",
            "worker 2 in error state",
            "set log level to debug now",
            "set log level to warning now",
        ]);
        assert_eq!(
            templates,
            ["worker <*> in error state", "set log level to <*> now"]
        );
    }

    #[test]
    fn shared_punctuation_stays_when_words_vary() {
        let mut d = Drain::default();
        let m = [
            "lookup in [ldap] failed",
            "lookup in [nis] failed",
            "lookup in [files] failed",
        ];
        for m in m {
            d.add(m);
        }
        assert_eq!(text(&d.templates()[0]), "lookup in [<*>] failed");
        let values: Vec<&str> = d
            .params(0, m[1])
            .unwrap()
            .into_iter()
            .map(|r| &m[1][r])
            .collect();
        assert_eq!(values, ["nis"]);
        // Without the brackets the position becomes a plain parameter.
        d.add("lookup in dns failed");
        assert_eq!(text(&d.templates()[0]), "lookup in <*> failed");
        assert_eq!(wrapper("(a)", "(b)"), Some(("(", ")")));
        assert_eq!(wrapper("(a)", "(b),"), Some(("(", "")));
        assert_eq!(wrapper("[größer]", "[kürzer]"), Some(("[", "]")));
        assert_eq!(wrapper("[a]", "[a]"), None);
        assert_eq!(wrapper("[]", "[x]"), None);
        assert_eq!(wrapper("a", "b"), None);
    }

    #[test]
    fn groups_messages_and_generalizes() {
        let (ids, templates) = mine(&[
            "Received block blk_1 of size 67108864 from 10.0.0.1",
            "Received block blk_2 of size 512 from 10.0.0.2",
            "PacketResponder 1 for block blk_1 terminating",
            "PacketResponder 2 for block blk_7 terminating",
            "Received block blk_3 of size 1 from 10.0.0.3",
        ]);
        assert_eq!(ids, [Some(0), Some(0), Some(1), Some(1), Some(0)]);
        assert_eq!(
            templates,
            [
                "Received block <*> of size <*> from <*>",
                "PacketResponder <*> for block <*> terminating",
            ]
        );
    }

    #[test]
    fn different_length_or_dissimilar_messages_stay_apart() {
        let (ids, _) = mine(&[
            "connection closed",
            "connection closed by peer",
            "disk full",
            "session opened for root",
            "session opened for bob",
        ]);
        assert_eq!(ids, [Some(0), Some(1), Some(2), Some(3), Some(3)]);
    }

    #[test]
    fn typed_parameters() {
        let mut drain = Drain::default();
        for i in 0..20 {
            drain.add(&format!("took {i}ms from 10.0.0.{i} code {i}"));
        }
        drain.add("took 5ms from 10.0.0.1 code 1.5");
        let t = &drain.templates()[0];
        assert_eq!(t.events, 21);
        assert_eq!(
            t.tokens,
            [
                TemplateToken::Literal("took ".into()),
                TemplateToken::Param(DataType::Duration),
                TemplateToken::Literal(" from ".into()),
                TemplateToken::Param(DataType::Ipv4),
                TemplateToken::Literal(" code ".into()),
                // 20 Int + 1 Float → Float.
                TemplateToken::Param(DataType::Float),
            ]
        );
    }

    #[test]
    fn a_path_projects_only_after_its_anchored_component_varies() {
        let mut miner = Drain::default();
        let a = "Loaded /var/log/archive/2026-04-04.log";
        let b = "Loaded /var/log/archive/2026-04-11.log";
        let id = miner.add(a).unwrap();
        assert_eq!(text(&miner.templates()[id]), "Loaded <*>");
        assert_eq!(miner.add(a), Some(id));
        assert_eq!(text(&miner.templates()[id]), "Loaded <*>");
        assert_eq!(miner.add(b), Some(id));
        assert_eq!(
            text(&miner.templates()[id]),
            "Loaded /var/log/archive/<*>.log"
        );
        for (message, value) in [(a, "2026-04-04"), (b, "2026-04-11")] {
            let spans = miner.params(id, message).unwrap();
            assert_eq!(spans.len(), 1);
            assert_eq!(&message[spans[0].clone()], value);
        }
        assert_eq!(
            miner.add("Loaded /var/log/another/2026-04-12.log"),
            Some(id)
        );
        assert_eq!(text(&miner.templates()[id]), "Loaded <*>");
    }

    #[test]
    fn path_projects_independently_varying_components_in_any_observation_order() {
        let first = "Loaded /srv/jobs/22/archive/4/batch/1234.log";
        let second = "Loaded /srv/jobs/22/archive/4/batch/56789.log";
        let third = "Loaded /srv/jobs/375/archive/4/batch/1234.log";
        for messages in [[first, second, third], [third, first, second]] {
            let mut miner = Drain::default();
            let id = miner.add(messages[0]).unwrap();
            assert_eq!(text(&miner.templates()[id]), "Loaded <*>");
            assert_eq!(miner.add(messages[1]), Some(id));
            assert_eq!(miner.add(messages[2]), Some(id));
            assert_eq!(
                text(&miner.templates()[id]),
                "Loaded /srv/jobs/<*>/archive/4/batch/<*>.log"
            );
            for (message, values) in [
                (first, ["22", "1234"]),
                (second, ["22", "56789"]),
                (third, ["375", "1234"]),
            ] {
                let spans = miner.params(id, message).unwrap();
                assert_eq!(
                    spans
                        .into_iter()
                        .map(|span| &message[span])
                        .collect::<Vec<_>>(),
                    values
                );
            }
            assert!(
                miner
                    .params(id, "Loaded /srv/jobs/9/archive/5/batch/100.log")
                    .is_none()
            );
        }
    }

    #[test]
    fn quoted_assignments_keep_fixed_text_and_project_varying_values() {
        let mut drain = Drain::default();
        let first = r#"Authenticated name="Rémi \"L\"", label='primary gateway' accepted"#;
        let second = r#"Authenticated name="Ada Lee", label='primary gateway' accepted"#;
        let id = drain.add(first).unwrap();
        assert_eq!(drain.add(first), Some(id));
        assert_eq!(text(&drain.templates()[id]), first);
        assert!(drain.params(id, first).unwrap().is_empty());
        assert_eq!(drain.add(second), Some(id));
        assert_eq!(
            text(&drain.templates()[id]),
            r#"Authenticated name="<*>", label='primary gateway' accepted"#
        );
        for (message, value) in [(first, r#"Rémi \"L\""#), (second, "Ada Lee")] {
            let spans = drain.params(id, message).unwrap();
            assert_eq!(spans.len(), 1);
            assert_eq!(&message[spans[0].clone()], value);
        }
        assert!(drain.params(id, r#"Authenticated name="Ada Lee"#).is_none());
    }

    #[test]
    fn parenthesized_numbers_keep_fixed_literals_and_preserve_varying_spans() {
        let mut miner = Drain::default();
        let fixed = "policy deny(1) on outbound requests";
        let policy = miner.add(fixed).unwrap();
        assert_eq!(miner.add(fixed), Some(policy));
        assert_eq!(text(&miner.templates()[policy]), fixed);
        assert!(miner.params(policy, fixed).unwrap().is_empty());

        let first = "Accepted request(17001) into queue";
        let request = miner.add(first).unwrap();
        assert_eq!(text(&miner.templates()[request]), first);
        assert_eq!(
            miner.add("Accepted request(29004) into queue"),
            Some(request)
        );
        assert_eq!(
            text(&miner.templates()[request]),
            "Accepted request(<*>) into queue"
        );
        let params = miner.params(request, first).unwrap();
        assert_eq!(params.len(), 1);
        assert_eq!(&first[params[0].clone()], "17001");
    }

    #[test]
    fn labelled_numeric_slots_preserve_brackets_and_slashes() {
        let mut miner = Drain::default();
        let message = "worker[17] finished batch/4102";
        let id = miner.add(message).unwrap();
        assert_eq!(miner.add("worker[25] finished batch/8391"), Some(id));
        let template = &miner.templates()[id];
        assert_eq!(text(template), "worker[<*>] finished batch/<*>");
        let values = miner
            .params(id, message)
            .unwrap()
            .into_iter()
            .map(|span| &message[span])
            .collect::<Vec<_>>();
        assert_eq!(values, ["17", "4102"]);
        assert!(labelled_number("worker[17]:").is_none());
        assert!(labelled_number("/var/log/42").is_none());
        assert!(labelled_number("worker[17,24]").is_none());
    }

    #[test]
    fn typed_values_in_punctuation_are_parameters() {
        // Same instance twice in a row must not glue different messages together (#123).
        let (ids, templates) = mine(&[
            "[instance: 78dc1847-8848-49cc-933e-9239b12c9dcf] Total memory: 2048 MB",
            "[instance: 78dc1847-8848-49cc-933e-9239b12c9dcf] Claim successful now",
            "[instance: faf974ea-cba5-4e1b-93f4-3a3bc606006f] Total memory: 512 MB",
            "connect to (10.0.0.1), port 22,",
            "connect to (10.0.0.2), port 23,",
        ]);
        assert_eq!(ids, [Some(0), Some(1), Some(0), Some(2), Some(2)]);
        assert_eq!(templates[0], "[instance: <*>] Total memory: <*> MB");
        assert_eq!(templates[2], "connect to (<*>), port <*>,");
    }

    #[test]
    fn keys_and_timestamps_inside_messages() {
        let (ids, templates) = mine(&[
            "connection from 10.0.0.1 at Sun Jul 24 02:38:22 2005",
            "connection from 10.0.0.2 at Mon Jun 13 11:00:01 2005",
            "auth failure; uid=0 euid=0 tty=ssh rhost=10.0.0.1 logname=",
            "auth failure; uid=0 euid=0 tty=NODEVssh rhost=host-7.example logname=",
        ]);
        assert_eq!(ids, [Some(0), Some(0), Some(1), Some(1)]);
        assert_eq!(templates[0], "connection from <*> at <*>");
        assert_eq!(
            templates[1],
            "auth failure; uid=<*> euid=<*> tty=<*> rhost=<*> logname="
        );
    }

    #[test]
    fn parameter_type_without_majority_is_string() {
        let mut drain = Drain::default();
        for v in ["a1", "b2", "10.0.0.1", "c3"] {
            drain.add(&format!("user {v} logged in"));
        }
        let t = &drain.templates()[0];
        assert_eq!(t.tokens[1], TemplateToken::Param(DataType::String));
        assert_eq!(text(t), "user <*> logged in");
    }

    /// `word:value` keeps the word (#98), unless the word varies like a host name.
    #[test]
    fn words_before_a_colon() {
        let (ids, templates) = mine(&[
            "onExtend:1514038530000 1 2 3",
            "onExtend:1514038530001 4 5 6",
            "onStop:1514038530002 4 5 6",
            "wpad:80 error: cannot connect to proxy",
            "intranet:443 error: cannot connect to proxy",
            "eth link state:up",
            "eth link state:down",
        ]);
        assert_eq!(ids, [0, 0, 1, 2, 2, 3, 3].map(Some));
        assert_eq!(templates[0], "onExtend:<*> <*> <*> <*>");
        assert_eq!(templates[2], "<*> error: cannot connect to proxy");
        assert_eq!(templates[3], "eth link state:<*>");
        let mut d = Drain::default();
        let m = "onExtend:15 1";
        assert_eq!(d.add(m), Some(0));
        assert_eq!(d.params(0, m), Some(vec![9..11, 12..13]));
    }

    /// One of four words differs: another event (#85), unless the word evidently varies.
    #[test]
    fn differing_words_in_short_messages() {
        let (ids, _) = mine(&[
            "Command has completed successfully",
            "Command has been aborted",
            "time sync enabled 1",
            "time sync disabled 2",
            "session opened for user alice",
            "session opened for user bob",
        ]);
        assert_eq!(ids, [0, 1, 2, 3, 4, 4].map(Some));

        let mut d = Drain::default();
        for a in 'a'..='z' {
            for b in 'a'..='z' {
                d.add(&format!("open file {a}{b}"));
            }
        }
        assert!(d.clusters.len() <= VARYING, "{}", d.clusters.len());
    }

    #[test]
    fn empty_message_has_a_template() {
        let (ids, templates) = mine(&["", " ", "x"]);
        assert_eq!(ids, [Some(0), Some(0), Some(1)]);
        assert_eq!(templates[0], "");
    }

    #[test]
    fn fingerprint_depends_on_structure_only() {
        let a = [
            TemplateToken::Literal("x".into()),
            TemplateToken::Param(DataType::Int),
        ];
        let b = [
            TemplateToken::Literal("x".into()),
            TemplateToken::Param(DataType::Ipv4),
        ];
        assert_eq!(fingerprint(&a), fingerprint(&a.clone()));
        assert_ne!(fingerprint(&a), fingerprint(&b));
        // Token boundaries matter: "ab" ≠ "a" "b".
        let c = [TemplateToken::Literal("ab".into())];
        let d = [
            TemplateToken::Literal("a".into()),
            TemplateToken::Literal("b".into()),
        ];
        assert_ne!(fingerprint(&c), fingerprint(&d));
        // Pinned value: changing the hash breaks stored profiles (#13).
        assert_eq!(fingerprint(&a), 0x3e36739892e7efa6);
        // Without types (#88): equal for a and b, still different from c.
        assert_eq!(structure_fingerprint(&a), structure_fingerprint(&b));
        assert_ne!(structure_fingerprint(&a), structure_fingerprint(&c));
        assert_ne!(structure_fingerprint(&a), fingerprint(&a));
    }

    /// The index only leaves out templates that cannot match: a miner without it gives the same
    /// ids and templates (#151).
    #[test]
    fn index_finds_what_a_scan_finds() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut below = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let (mut indexed, mut scan) = (Drain::default(), Drain::default());
        for _ in 0..5000 {
            let mut m = String::from("process item");
            for _ in 0..below(8) {
                let w = char::from(b'a' + below(20) as u8);
                m += &match below(6) {
                    0 => format!(" {w}={w}"),
                    1 => format!(" k{w}={}", below(9)),
                    2 => format!(" [{w}]"),
                    3 => format!(" {}", below(99)),
                    _ => format!(" {w}{w}"),
                };
            }
            let expected = scan.add(&m);
            scan.groups.values_mut().for_each(|g| g.index = None);
            assert_eq!(indexed.add(&m), expected, "{m}");
        }
        assert!(indexed.groups.values().any(|g| g.index.is_some()));
        assert_eq!(indexed.templates(), scan.templates());
    }

    #[test]
    fn keeps_is_merge_without_change() {
        let words = [
            "a", "b", "a=1", "a=x", "a=y", "b=1", "a=", "[x]", "[y]", "[1]", "42", "10.0.0.1",
        ];
        let units: Vec<Unit> = words.iter().flat_map(|w| units(w)).collect();
        for a in &units {
            for b in &units {
                if matches!(a.slot, Slot::Literal(_) | Slot::Keyed(_)) {
                    assert_eq!(keeps(a.slot, b), merge(a.slot, b) == a.slot, "{a:?} {b:?}");
                }
            }
        }
    }

    #[test]
    fn rejected_messages_leave_no_groups() {
        let word = |mut i: usize| {
            let mut w = String::new();
            loop {
                w.push(char::from(b'a' + (i % 26) as u8));
                i /= 26;
                if i == 0 {
                    return w;
                }
            }
        };
        let mut d = Drain::default();
        for i in 0..MAX_TEMPLATES {
            assert!(d.add(&format!("{} end", word(i))).is_some());
        }
        let groups = d.groups.len();
        for i in 0..1000 {
            assert_eq!(
                d.add(&format!("{} {} end", word(i + 20_000), word(i))),
                None
            );
        }
        assert_eq!(d.groups.len(), groups);
        // Existing templates still match.
        assert_eq!(d.add("a end"), Some(0));
    }

    #[test]
    fn long_messages_and_slot_budget() {
        let mut d = Drain::default();
        let long = vec!["a"; MAX_UNITS + 1].join(" ");
        assert_eq!(d.add(&long), None);
        assert_eq!(d.add(&long[2..]), Some(0), "MAX_UNITS words are fine");
        // Fill the slot budget with distinct long templates.
        let mut n = 1;
        while d.slots + MAX_UNITS <= MAX_SLOTS {
            // Letters only: words with digits do not select a group.
            let w: String = n
                .to_string()
                .bytes()
                .map(|b| char::from(b - b'0' + b'c'))
                .collect();
            let m = format!("{w} {w} {}", vec!["b"; MAX_UNITS - 2].join(" "));
            assert_eq!(d.add(&m), Some(n));
            n += 1;
        }
        let m = format!("zz zz {}", vec!["b"; MAX_UNITS - 2].join(" "));
        assert_eq!(d.add(&m), None);
        assert_eq!(d.unmined(), 2);
        // Existing templates still match.
        assert_eq!(d.add(&long[2..]), Some(0));
    }

    #[test]
    fn address_and_port_use_independent_parameter_spans() {
        for (message, pattern, address, port) in [
            (
                "connected to peer=192.0.2.1:443, ok",
                "connected to peer=<*>:<*>, ok",
                "192.0.2.1",
                "443",
            ),
            (
                "connected to peer=[2001:db8::1]:8443, ok",
                "connected to peer=[<*>]:<*>, ok",
                "2001:db8::1",
                "8443",
            ),
        ] {
            let mut d = Drain::default();
            let id = d.add(message).unwrap();
            assert_eq!(text(&d.templates()[id]), pattern);
            let ranges = d.params(id, message).unwrap();
            let values: Vec<_> = ranges.into_iter().map(|range| &message[range]).collect();
            assert_eq!(values, [address, port]);

            let incompatible = "connected to peer=service2, ok";
            assert_eq!(d.add(incompatible), Some(id));
            assert_eq!(text(&d.templates()[id]), "connected to peer=<*> ok");
            assert_eq!(
                &incompatible[d.params(id, incompatible).unwrap()[0].clone()],
                "service2,"
            );
        }
    }

    #[test]
    fn interleaved_address_families_keep_their_own_parameter_boundaries() {
        let messages = [
            "connected to peer=192.0.2.1:443, ok",
            "connected to peer=[2001:db8::1]:8443, ok",
            "connected to peer=192.0.2.2:9443, ok",
            "connected to peer=[2001:db8::2]:443, ok",
        ];
        let mut miner = Drain::default();
        let ids = messages.map(|message| miner.add(message).unwrap());
        assert_ne!(ids[0], ids[1]);
        assert_eq!(&ids[..2], &ids[2..]);
        assert_eq!(
            text(&miner.templates()[ids[0]]),
            "connected to peer=<*>:<*>, ok"
        );
        assert_eq!(
            text(&miner.templates()[ids[1]]),
            "connected to peer=[<*>]:<*>, ok"
        );
        for ((message, id), expected) in messages.into_iter().zip(ids).zip([
            ["192.0.2.1", "443"],
            ["2001:db8::1", "8443"],
            ["192.0.2.2", "9443"],
            ["2001:db8::2", "443"],
        ]) {
            let values = miner
                .params(id, message)
                .unwrap()
                .into_iter()
                .map(|span| &message[span])
                .collect::<Vec<_>>();
            assert_eq!(values, expected);
        }
    }

    #[test]
    fn endpoint_projection_preserves_other_parameter_boundaries() {
        let first = "connection from 192.0.2.1:443 finished";
        let second = "connection from 192.0.2.2:8443 finished";
        let mut d = Drain::default();
        let id = d.add(first).unwrap();
        assert_eq!(d.add(second), Some(id));
        let template = &d.templates()[id];
        assert_eq!(text(template), "connection from <*>:<*> finished");
        let types: Vec<_> = template
            .tokens
            .iter()
            .filter_map(|token| match token {
                TemplateToken::Param(kind) => Some(kind),
                _ => None,
            })
            .collect();
        assert_eq!(types, [&DataType::Ipv4, &DataType::Int]);

        for value in [
            "backend3:443",
            "192.0.2.1:65536",
            "https://192.0.2.1:443/path",
        ] {
            let message = format!("connect from peer={value} ok");
            let mut d = Drain::default();
            let id = d.add(&message).unwrap();
            let params = d.params(id, &message).unwrap();
            assert_eq!(params.len(), 1);
            assert_eq!(&message[params[0].clone()], value);
        }
    }

    #[test]
    fn literal_memory_is_bounded_alongside_slot_count() {
        let mut d = Drain::default();
        let large = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert_eq!(d.add(&large), None);
        let id = d.add("send packet").unwrap();
        assert_eq!(d.literal_bytes, 2 * ("send".len() + "packet".len()));
        assert_eq!(d.params(id, &large), None);

        // A new group needs both the slot and the key strings.
        d.literal_bytes = MAX_LITERAL_BYTES - 3;
        assert_eq!(d.add("xy"), None);
        assert_eq!(d.add("x"), Some(1));
        assert_eq!(d.literal_bytes, MAX_LITERAL_BYTES - 1);
        assert_eq!(d.add("send packet"), Some(id));
        assert_eq!(d.groups.len(), 2);
    }

    #[test]
    fn parameter_only_messages_join_their_template() {
        let mut d = Drain::default();
        let ids: Vec<_> = [
            "42",
            "42",
            "7",
            "200 350ms",
            "201 12ms",
            "1.5",
            "a 1 2 3 4",
            "a 5 6 7 8",
        ]
        .iter()
        .map(|m| d.add(m).unwrap())
        .collect();
        assert_eq!(ids, [0, 0, 0, 1, 1, 2, 3, 3]);
        // Same punctuation, other type: no match.
        assert_ne!(d.add("[42]"), d.add("[10.0.0.1]"));
    }

    #[test]
    fn a_period_after_a_closer_stays_out_of_the_parameter() {
        for (a, b, template) in [
            ("link '/a/x'.", "link '/b/y'.", "link '<*>'."),
            (
                "removed the user 'ada'.",
                "removed the user 'bob'.",
                "removed the user '<*>'.",
            ),
        ] {
            let mut drain = Drain::default();
            drain.add(a);
            drain.add(b);
            assert_eq!(text(&drain.templates()[0]), template);
        }
    }
}

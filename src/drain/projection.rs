//! Optional typed subspans within one token. Clustering still uses the original
//! slot, and only values that vary within the cluster are rendered.

use std::ops::Range;

use super::{before_period, is_label, key_value, labelled_number};
use crate::model::{DataType, TemplateToken};
use crate::tokens;

type Parameter = (Range<usize>, DataType);
const MAX_PARAMETERS: usize = 16;

fn typed(value: &str) -> Option<DataType> {
    let kind = tokens::classify(value);
    matches!(kind, DataType::Int | DataType::Timestamp | DataType::Uuid).then_some(kind)
}

fn path_parameters(path: &str) -> Option<Vec<Parameter>> {
    let root = if path.starts_with('/') && !path.contains('\\') {
        1
    } else if matches!(path.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
    {
        3
    } else {
        return None;
    };
    let separator = char::from(path.as_bytes()[root - 1]);
    let other_separator = if separator == '/' { '\\' } else { '/' };
    let rest = &path[root..];
    if rest.contains(other_separator) {
        return None;
    }
    let mut offset = root;
    let mut anchor = false;
    let mut parameters = Vec::new();
    for component in rest.split(separator) {
        if matches!(component, "" | "." | "..") {
            return None;
        }
        let value = typed(component)
            .map(|kind| (component.len(), kind))
            .or_else(|| {
                let (stem, extension) = component.rsplit_once('.')?;
                if extension.is_empty() || !extension.bytes().all(|c| c.is_ascii_alphabetic()) {
                    return None;
                }
                Some((stem.len(), typed(stem)?))
            });
        if let Some((len, kind)) = value {
            if parameters.len() == MAX_PARAMETERS {
                return None;
            }
            parameters.push((offset..offset + len, kind));
        } else {
            anchor = true;
        }
        offset += component.len() + 1;
    }
    // Require a shared path component beyond a slash, drive or extension.
    (anchor
        && parameters
            .iter()
            .any(|(span, _)| span.start > root || path[span.end..].starts_with(separator)))
    .then_some(parameters)
}

fn query_parameters(url: &str) -> Option<Vec<Parameter>> {
    let (base, query) = url.split_once('?')?;
    if !base.contains("://") || url.contains('#') {
        return None;
    }
    let mut offset = base.len() + 1;
    let mut values = Vec::new();
    for entry in query.split('&') {
        let (key, value) = entry.split_once('=')?;
        if !is_label(key) || value.is_empty() || value.contains('=') {
            return None;
        }
        if let Some(kind) = typed(value) {
            let start = offset + key.len() + 1;
            values.push((start..start + value.len(), kind));
            if values.len() > MAX_PARAMETERS {
                return None;
            }
        }
        offset += entry.len() + 1;
    }
    (!values.is_empty()).then_some(values)
}

/// Postfix's `host[address]` (#342): host name and address of a word like
/// `mail.example.com[10.0.0.9]`.
fn host_address(text: &str) -> Option<Vec<Parameter>> {
    let (host, address) = text.strip_suffix(']')?.split_once('[')?;
    let kind = tokens::classify(address);
    let host_ok = !host.is_empty() && !host.contains(['[', ']']);
    (host_ok && matches!(kind, DataType::Ipv4 | DataType::Ipv6)).then(|| {
        let start = host.len() + 1;
        vec![
            (0..host.len(), DataType::String),
            (start..start + address.len(), kind),
        ]
    })
}

/// Two decimal values in parentheses. A pair of integers could be a single grouped number.
fn decimal_pair(text: &str) -> Option<Vec<Parameter>> {
    let (label, pair) = text.strip_suffix(')')?.split_once('(')?;
    if !label.is_empty() && !is_label(label) {
        return None;
    }
    let (left, right) = pair.split_once(',')?;
    if tokens::classify(left) != DataType::Float || tokens::classify(right) != DataType::Float {
        return None;
    }
    let start = label.len() + 1;
    let comma = start + left.len();
    Some(vec![
        (start..comma, DataType::Float),
        (comma + 1..text.len() - 1, DataType::Float),
    ])
}

/// A chain such as `worker[17]/batch[4102]`, with each label preserved.
fn labelled_numbers(text: &str) -> Option<Vec<Parameter>> {
    if !text.contains("]/") {
        return None;
    }
    let mut offset = 0;
    let mut parameters = Vec::new();
    for component in text.split('/') {
        if !component.ends_with(']') || parameters.len() == MAX_PARAMETERS {
            return None;
        }
        let (range, kind) = labelled_number(component)?;
        parameters.push((offset + range.start..offset + range.end, kind));
        offset += component.len() + 1;
    }
    Some(parameters)
}

#[derive(Debug, Clone)]
struct SampleParameter {
    range: Range<usize>,
    kind: DataType,
    varies: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Projection {
    sample: String,
    format: DataType,
    parameters: Vec<SampleParameter>,
}

impl Projection {
    pub(super) fn new(text: &str, format: &DataType) -> Option<Self> {
        let parameters = Self::candidates(text, format)?
            .into_iter()
            .map(|(range, kind)| SampleParameter {
                range,
                kind,
                varies: false,
            })
            .collect();
        Some(Self {
            sample: text.into(),
            format: format.clone(),
            parameters,
        })
    }

    fn candidates(text: &str, format: &DataType) -> Option<Vec<Parameter>> {
        match format {
            DataType::Path => path_parameters(text),
            DataType::Url => query_parameters(text),
            DataType::String if text.ends_with([')', ']', ',', ';', ':', '.']) => {
                let (key, value) = key_value(text)
                    .filter(|(key, _)| key.ends_with('='))
                    .unwrap_or(("", text));
                let value = before_period(value).trim_end_matches([',', ';', ':']);
                let mut parameters = if value.ends_with(')') {
                    decimal_pair(value)?
                } else {
                    host_address(value).or_else(|| labelled_numbers(value))?
                };
                for (range, _) in &mut parameters {
                    range.start += key.len();
                    range.end += key.len();
                }
                Some(parameters)
            }
            _ => None,
        }
    }

    pub(super) fn sample_bytes(&self) -> usize {
        self.sample.len()
    }

    pub(super) fn varies(&self) -> bool {
        self.parameters.iter().any(|parameter| parameter.varies)
    }

    /// Reuse the observed literal boundaries. Each delimiter is outside the
    /// allowed value syntax, so the first match identifies the end of the value.
    fn visit_ranges(
        &self,
        text: &str,
        mut visit: impl FnMut(usize, &SampleParameter, Range<usize>) -> Option<()>,
    ) -> Option<()> {
        if text == self.sample {
            for (i, parameter) in self.parameters.iter().enumerate() {
                visit(i, parameter, parameter.range.clone())?;
            }
            return Some(());
        }
        let mut sample_offset = 0;
        let mut rest = text;
        for (i, parameter) in self.parameters.iter().enumerate() {
            rest = rest.strip_prefix(&self.sample[sample_offset..parameter.range.start])?;
            let next_start = self
                .parameters
                .get(i + 1)
                .map_or(self.sample.len(), |next| next.range.start);
            let boundary = &self.sample[parameter.range.end..next_start];
            let value = if boundary.is_empty() {
                rest
            } else {
                rest.split_once(boundary)?.0
            };
            if value != &self.sample[parameter.range.clone()] {
                let ambiguous = match self.format {
                    DataType::Path => value.contains(['/', '\\']),
                    DataType::String => value.is_empty() || value.contains(['[', ']', ' ']),
                    _ => value.contains(['&', '#', '=']),
                };
                let kind = match (&self.format, &parameter.kind) {
                    // Any host name; the address keeps its family.
                    (DataType::String, DataType::String) => Some(DataType::String),
                    (DataType::String, _) => Some(tokens::classify(value)),
                    _ => typed(value),
                };
                if ambiguous || kind.as_ref() != Some(&parameter.kind) {
                    return None;
                }
            }
            let start = text.len() - rest.len();
            visit(i, parameter, start..start + value.len())?;
            rest = &rest[value.len()..];
            sample_offset = parameter.range.end;
        }
        (rest == &self.sample[sample_offset..]).then_some(())
    }

    pub(super) fn observe(&mut self, text: &str) -> bool {
        if text == self.sample {
            return true;
        }
        let mut changed = [false; MAX_PARAMETERS];
        if self
            .visit_ranges(text, |i, expected, found| {
                changed[i] = self.sample[expected.range.clone()] != text[found];
                Some(())
            })
            .is_none()
        {
            return false;
        }
        for (parameter, changed) in self.parameters.iter_mut().zip(changed) {
            parameter.varies |= changed;
        }
        true
    }

    pub(super) fn push_ranges(
        &self,
        text: &str,
        offset: usize,
        out: &mut Vec<Range<usize>>,
    ) -> Option<()> {
        self.visit_ranges(text, |_, parameter, range| {
            if parameter.varies {
                out.push(offset + range.start..offset + range.end);
            } else if self.sample[parameter.range.clone()] != text[range] {
                return None;
            }
            Some(())
        })
    }

    pub(super) fn render(&self, literal: &mut String, tokens: &mut Vec<TemplateToken>) {
        let mut copied = 0;
        for parameter in &self.parameters {
            if parameter.varies {
                literal.push_str(&self.sample[copied..parameter.range.start]);
                if !literal.is_empty() {
                    tokens.push(TemplateToken::Literal(std::mem::take(literal)));
                }
                tokens.push(TemplateToken::Param(parameter.kind.clone()));
                copied = parameter.range.end;
            }
        }
        literal.push_str(&self.sample[copied..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_address_vary_separately() {
        let mut p = Projection::new("unknown[10.0.0.5]", &DataType::String).unwrap();
        assert!(p.observe("mail.example.com[10.0.0.9]"));
        let (mut literal, mut tokens) = (String::new(), Vec::new());
        p.render(&mut literal, &mut tokens);
        assert_eq!(
            tokens,
            [
                TemplateToken::Param(DataType::String),
                TemplateToken::Literal("[".into()),
                TemplateToken::Param(DataType::Ipv4)
            ]
        );
        assert_eq!(literal, "]");
        let mut out = Vec::new();
        p.push_ranges("a.b[10.1.2.3]", 0, &mut out).unwrap();
        assert_eq!(out, [0..3, 4..12]);
        // Not an address, or another shape: the projection does not apply.
        assert!(!p.observe("x[abc]"));
        assert!(Projection::new("[10.0.0.5]", &DataType::String).is_none());
        assert!(Projection::new("unknown[x]", &DataType::String).is_none());
    }

    #[test]
    fn query_keeps_repeated_keys_and_fixed_numeric_values() {
        let a = "https://example.test/a?id=123&id=4&limit=5&view=raw%20text";
        let b = "https://example.test/a?id=21&id=315&limit=5&view=raw%20text";
        let mut projection = Projection::new(a, &DataType::Url).unwrap();
        assert!(projection.observe(a));
        assert!(!projection.varies());
        assert!(projection.observe(b));
        assert!(projection.varies());
        let mut values = Vec::new();
        projection.push_ranges(b, 0, &mut values).unwrap();
        assert_eq!(
            values
                .iter()
                .map(|range| &b[range.clone()])
                .collect::<Vec<_>>(),
            ["21", "315"]
        );
        assert_eq!(
            projection.push_ranges(&b.replace("limit=5", "limit=6"), 0, &mut Vec::new()),
            None
        );
        assert!(!projection.observe(&b.replace("raw%20text", "raw%2Ftext")));
        assert!(!projection.observe(&b.replace("21", "21&extra=42")));
    }

    #[test]
    fn path_keeps_drive_and_abstains_on_ambiguous_separators() {
        let path = r"C:\archive\v2\2026-03-15.log";
        let parameters = path_parameters(path).unwrap();
        assert_eq!(parameters, [(14..24, DataType::Timestamp)]);
        assert_eq!(&path[parameters[0].0.clone()], "2026-03-15");
        assert!(path_parameters(r"C:\archive/123/data.log").is_none());
        assert!(path_parameters(r"/tmp/prefix\/123/data.log").is_none());
        assert!(path_parameters(r"C:\\archive\123").is_none());
        assert!(path_parameters("/42/123/9001.log").is_none());
        let over_limit = format!("/archive/{}", ["10"; MAX_PARAMETERS + 1].join("/"));
        assert!(path_parameters(&over_limit).is_none());
        let mut projection = Projection::new(path, &DataType::Path).unwrap();
        assert!(!projection.observe(r"C:\archive\v2\2026/03/15.log"));
    }
}

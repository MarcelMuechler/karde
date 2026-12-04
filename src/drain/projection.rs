//! Optional typed subspans of a whole path or URL slot. Clustering still uses
//! the original slot, and only values that vary within the cluster are rendered.

use std::ops::Range;

use super::is_label;
use crate::model::{DataType, TemplateToken};
use crate::tokens;

type Parameter = (Range<usize>, DataType);
const MAX_QUERY_PARAMETERS: usize = 16;

fn typed(value: &str) -> Option<DataType> {
    let kind = tokens::classify(value);
    matches!(kind, DataType::Int | DataType::Timestamp | DataType::Uuid).then_some(kind)
}

pub(super) fn path_parameter(path: &str) -> Option<Parameter> {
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
    let mut parameter = None;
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
            if parameter.replace((offset..offset + len, kind)).is_some() {
                return None;
            }
        } else {
            anchor = true;
        }
        offset += component.len() + 1;
    }
    let (span, kind) = parameter?;
    // Require a shared path component beyond a slash, drive or extension.
    (anchor && (span.start > root || path[span.end..].starts_with(separator)))
        .then_some((span, kind))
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
            if values.len() > MAX_QUERY_PARAMETERS {
                return None;
            }
        }
        offset += entry.len() + 1;
    }
    (!values.is_empty()).then_some(values)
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
            DataType::Path => Some(vec![path_parameter(text)?]),
            DataType::Url => query_parameters(text),
            _ => None,
        }
    }

    pub(super) fn sample_bytes(&self) -> usize {
        self.sample.len()
    }

    pub(super) fn varies(&self) -> bool {
        self.parameters.iter().any(|parameter| parameter.varies)
    }

    fn matching(&self, text: &str) -> Option<Vec<Parameter>> {
        let candidates = Self::candidates(text, &self.format)?;
        if candidates.len() != self.parameters.len() {
            return None;
        }
        let (mut original, mut observed) = (0, 0);
        for (expected, (found, kind)) in self.parameters.iter().zip(&candidates) {
            if &expected.kind != kind
                || self.sample[original..expected.range.start] != text[observed..found.start]
            {
                return None;
            }
            original = expected.range.end;
            observed = found.end;
        }
        (self.sample[original..] == text[observed..]).then_some(candidates)
    }

    pub(super) fn observe(&mut self, text: &str) -> bool {
        if text == self.sample {
            return true;
        }
        let Some(matching) = self.matching(text) else {
            return false;
        };
        for (expected, (found, _)) in self.parameters.iter_mut().zip(matching) {
            expected.varies |= self.sample[expected.range.clone()] != text[found];
        }
        true
    }

    pub(super) fn push_ranges(
        &self,
        text: &str,
        offset: usize,
        out: &mut Vec<Range<usize>>,
    ) -> Option<()> {
        let matching = if text == self.sample {
            None
        } else {
            Some(self.matching(text)?)
        };
        for (i, parameter) in self.parameters.iter().enumerate() {
            let range = matching
                .as_ref()
                .map_or(&parameter.range, |ranges| &ranges[i].0);
            if parameter.varies {
                out.push(offset + range.start..offset + range.end);
            } else if self.sample[parameter.range.clone()] != text[range.clone()] {
                return None;
            }
        }
        Some(())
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
    }

    #[test]
    fn path_keeps_drive_and_abstains_on_ambiguous_separators() {
        let path = r"C:\archive\v2\2026-03-15.log";
        let (range, kind) = path_parameter(path).unwrap();
        assert_eq!(&path[range], "2026-03-15");
        assert_eq!(kind, DataType::Timestamp);
        assert!(path_parameter(r"C:\archive/123/data.log").is_none());
        assert!(path_parameter(r"/tmp/prefix\/123/data.log").is_none());
        assert!(path_parameter(r"C:\\archive\123").is_none());
    }
}

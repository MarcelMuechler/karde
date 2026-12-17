//! Declared byte columns in decoded UTF-8 lines (#23). Never inferred from prose.

use std::collections::HashSet;

use super::{Format, FormatParser, ParserSpec, Record, Value};

pub(super) struct FixedWidth {
    starts: Vec<usize>,
    names: Vec<String>,
}

impl FixedWidth {
    pub(super) fn from_spec(spec: &ParserSpec) -> Option<Self> {
        let ParserSpec::FixedWidth { starts, names } = spec else {
            return None;
        };
        let mut seen = HashSet::new();
        if starts.len() < 2
            || starts.len() != names.len()
            || starts.first() != Some(&0)
            || starts.windows(2).any(|w| w[0] >= w[1])
            || names
                .iter()
                .any(|name| name.is_empty() || !seen.insert(name))
        {
            return None;
        }
        Some(Self {
            starts: starts.clone(),
            names: names.clone(),
        })
    }
}

impl FormatParser for FixedWidth {
    fn format(&self) -> Format {
        Format::FixedWidth
    }

    fn spec(&self) -> ParserSpec {
        ParserSpec::FixedWidth {
            starts: self.starts.clone(),
            names: self.names.clone(),
        }
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let mut record = Vec::new();
        for (i, &start) in self.starts.iter().enumerate() {
            if start >= line.len() {
                break;
            }
            let end = self
                .starts
                .get(i + 1)
                .copied()
                .unwrap_or(line.len())
                .min(line.len());
            // A cut inside a UTF-8 code point invalidates the entire record.
            let value = line.get(start..end)?.trim_matches(' ');
            if !value.is_empty() {
                record.push((self.names[i].clone(), Value::Str(value.into())));
            }
        }
        (!record.is_empty()).then_some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(starts: &[usize], names: &[&str]) -> ParserSpec {
        ParserSpec::FixedWidth {
            starts: starts.to_vec(),
            names: names.iter().map(|name| name.to_string()).collect(),
        }
    }

    #[test]
    fn rejects_invalid_layouts() {
        for invalid in [
            spec(&[], &[]),
            spec(&[0], &["only"]),
            spec(&[1, 2], &["a", "b"]),
            spec(&[0, 0], &["a", "b"]),
            spec(&[0, 5, 3], &["a", "b", "c"]),
            spec(&[0, 2], &["a"]),
            spec(&[0, 2], &["a", "a"]),
            spec(&[0, 2], &["a", ""]),
        ] {
            assert!(FixedWidth::from_spec(&invalid).is_none());
        }
    }

    #[test]
    fn columns_are_utf8_bytes_and_skip_empty_cells() {
        let layout = spec(&[0, 4, 8], &["name", "id", "message"]);
        let parser = FixedWidth::from_spec(&layout).unwrap();
        assert_eq!(parser.spec(), layout);
        assert_eq!(
            parser.parse(" Å      two  words  ").unwrap(),
            [
                ("name".to_string(), Value::Str("Å".into())),
                ("message".to_string(), Value::Str("two  words".into())),
            ]
        );
        assert_eq!(parser.parse("   éabc"), None);
        assert_eq!(parser.parse("       "), None);
        assert_eq!(parser.parse("abc").unwrap().len(), 1);
    }
}

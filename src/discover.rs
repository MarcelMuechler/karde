//! The engine end to end: input → [`Structure`] from a sample, then events for every line.

use std::io;

use crate::format::{self, Record};
use crate::input::Input;
use crate::lines::RawLine;
use crate::model::{Event, Structure};
use crate::sample::Sampled;

/// Discovers the structure from a bounded sample, then streams all lines as events.
///
/// Without a detected format the structure has no schema and every event is raw. Lines over the
/// analysis limit are always raw: parsing a cut-off prefix could produce wrong values.
pub fn discover(
    input: Input,
) -> io::Result<(
    Structure,
    impl Iterator<Item = io::Result<(RawLine, Event)>>,
)> {
    let sampled = Sampled::take(input)?;
    let texts: Vec<&str> = sampled.sample.iter().map(String::as_str).collect();
    let detection = format::detect(&texts);
    let schemas = match &detection {
        Some(d) => {
            let records: Vec<Record> = texts.iter().filter_map(|t| d.parser.parse(t)).collect();
            let mut schema = format::infer_schema(d.parser.format(), d.confidence, &records);
            let message = d.parser.message_field();
            schema.message = schema
                .fields
                .iter()
                .position(|f| Some(f.name.as_str()) == message);
            vec![schema]
        }
        None => Vec::new(),
    };
    let structure = Structure {
        source: sampled.source.clone(),
        schemas,
        templates: Vec::new(),
    };

    let parser = detection.map(|d| d.parser);
    let schema = structure.schemas.first().cloned();
    let events = sampled.lines().map(move |line| {
        let line = line?;
        let event = match (&parser, &schema) {
            (Some(parser), Some(schema)) => {
                let text = line.text().filter(|_| !line.truncated());
                format::to_event(schema, 0, text.and_then(|t| parser.parse(t)), line.span)
            }
            _ => line.raw_event(),
        };
        Ok((line, event))
    });
    Ok((structure, events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DataType, Format};

    fn run(data: &'static [u8]) -> (Structure, Vec<Event>) {
        let (structure, events) = discover(Input::from_reader("t", data).unwrap()).unwrap();
        let events = events.map(|r| r.unwrap().1).collect();
        (structure, events)
    }

    #[test]
    fn logfmt_end_to_end_with_raw_fallback() {
        let (st, events) = run(b"a=1 b=x\na=2 b=y\n\xff\xfe\nfree text\na=3 b=z\n");
        // 3 of 5 lines parse: below the minimum score, so nothing is interpreted.
        assert!(st.schemas.is_empty());
        assert!(events.iter().all(|e| e.schema.is_none()));

        let (st, events) = run(b"a=1 b=x\na=2 b=y\na=3 b=z\na=4 b=z\na=5 b=z\na=6 b=z\na=7 b=z\na=8 b=z\na=9 b=z\nfree text\n");
        assert_eq!(st.schemas[0].format, Format::Logfmt);
        assert_eq!(st.schemas[0].fields[0].data_type, DataType::Int);
        assert_eq!(st.schemas[0].confidence.get(), 0.9);
        assert_eq!(events.len(), 10);
        assert!(events[..9].iter().all(|e| e.schema == Some(0)));
        assert_eq!(events[9].schema, None);
        for e in &events {
            assert_eq!(st.check(e), Ok(()));
        }
    }
}

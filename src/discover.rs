//! The engine end to end: input → [`Structure`] from a sample, then events for every line.

use std::io;

use crate::drain::Drain;
use crate::format::{self, FormatParser, Record};
use crate::input::Input;
use crate::lines::RawLine;
use crate::model::{Event, Schema, Structure, Template, Value};
use crate::sample::Sampled;

/// Discovers the structure from a bounded sample, then streams all lines as [`Events`].
///
/// Without a detected format the structure has no schema and every event is raw. Lines over the
/// analysis limit are always raw: parsing a cut-off prefix could produce wrong values.
/// Templates are mined while streaming; take them from [`Events::templates`] at the end.
pub fn discover(input: Input) -> io::Result<(Structure, Events)> {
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
    let events = Events {
        parser: detection.map(|d| d.parser),
        schema: structure.schemas.first().cloned(),
        lines: Box::new(sampled.lines()),
        drain: Drain::default(),
    };
    Ok((structure, events))
}

/// All lines of the input as events, in order.
pub struct Events {
    lines: Box<dyn Iterator<Item = io::Result<RawLine>>>,
    parser: Option<Box<dyn FormatParser>>,
    schema: Option<Schema>,
    drain: Drain,
}

impl Events {
    /// Templates of the messages seen so far; complete once the iterator is exhausted. Event
    /// template ids index into it.
    pub fn templates(&self) -> Vec<Template> {
        self.drain.templates()
    }
}

impl Iterator for Events {
    type Item = io::Result<(RawLine, Event)>;

    fn next(&mut self) -> Option<Self::Item> {
        let line = match self.lines.next()? {
            Ok(line) => line,
            Err(e) => return Some(Err(e)),
        };
        let (Some(parser), Some(schema)) = (&self.parser, &self.schema) else {
            let event = line.raw_event();
            return Some(Ok((line, event)));
        };
        let text = line.text().filter(|_| !line.truncated());
        let mut event = format::to_event(schema, 0, text.and_then(|t| parser.parse(t)), line.span);
        if let (Some(_), Some(i)) = (event.schema, schema.message)
            && let Some(Value::Str(message)) = &event.values[i]
        {
            event.template = self.drain.add(message);
        }
        Some(Ok((line, event)))
    }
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

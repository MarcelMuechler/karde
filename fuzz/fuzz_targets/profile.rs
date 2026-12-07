//! A hand-edited profile document, then a NUL byte, then a log file: reading, parsing and
//! exporting must not panic.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use loglens::discover::with_schemas;
use loglens::export::{Dialect, export};
use loglens::input::Input;
use loglens::{output, profile};

fuzz_target!(|data: &[u8]| {
    let split = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    let Ok(doc) = serde_json::from_slice(&data[..split]) else {
        return;
    };
    let Ok(schemas) = profile::read_all(&doc) else {
        return;
    };
    for schema in &schemas {
        for dialect in [Dialect::Regex, Dialect::Grok, Dialect::Vrl] {
            let _ = export(schema, dialect);
        }
    }
    let log = data.get(split + 1..).unwrap_or_default().to_vec();
    let Ok(input) = Input::from_reader("fuzz", Cursor::new(log)) else {
        return;
    };
    let Ok((structure, events)) = with_schemas(input, schemas) else {
        return;
    };
    for item in events {
        let Ok((lines, event)) = item else { return };
        output::event(&structure, &lines, &event);
    }
});

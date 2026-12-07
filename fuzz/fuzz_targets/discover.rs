//! Arbitrary bytes as a log file, with the invariants of `tests/properties.rs`.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use loglens::discover::{discover, with_schemas};
use loglens::input::Input;
use loglens::model::Compression;
use loglens::{output, profile};

fuzz_target!(|data: &[u8]| {
    let open = || Input::from_reader("fuzz", Cursor::new(data.to_vec()));
    // Broken compressed input is a legitimate I/O error.
    let Ok(input) = open() else { return };
    let Ok((mut structure, mut events)) = discover(input) else {
        return;
    };
    let terms: [&[u8]; 2] = match structure.source.encoding.as_str() {
        "UTF-16LE" => [b"\r\0\n\0", b"\n\0"],
        "UTF-16BE" => [b"\0\r\0\n", b"\0\n"],
        _ => [b"\r\n", b"\n"],
    };
    let plain = structure.source.compression == Compression::None;
    let (mut pos, mut jsonl, mut all) = (0, Vec::new(), Vec::new());
    for item in &mut events {
        let Ok((lines, event)) = item else { return };
        if plain {
            assert_eq!(event.span.offset as usize, pos, "gap or overlap");
            pos += event.span.len as usize;
            if let Some(term) = terms.iter().find(|t| data[pos..].starts_with(t)) {
                pos += term.len();
            }
        }
        jsonl.push(output::event(&structure, &lines, &event));
        all.push(event);
    }
    if plain {
        assert_eq!(pos, data.len(), "input not covered");
    }
    structure.templates = events.templates();
    for event in &all {
        assert_eq!(structure.check(event), Ok(()), "{event:?}");
    }
    let doc = output::schema(&structure);
    if structure.schemas.len() <= 1 {
        let schemas = profile::read_all(&doc).unwrap();
        // From a file: a live stream decides record grouping on less input (#359).
        let path = std::env::temp_dir().join(format!("loglens-fuzz-{}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        let mut input = Input::open(&path).unwrap();
        // The stream above has no modification time to take a year from.
        input.source.modified = None;
        let (structure, events) = with_schemas(input, schemas).unwrap();
        let again: Vec<_> = events
            .map(|r| {
                let (lines, e) = r.unwrap();
                output::event(&structure, &lines, &e)
            })
            .collect();
        assert_eq!(again, jsonl);
        // The live path may group differently, but keeps the other invariants.
        let schemas = profile::read_all(&doc).unwrap();
        let (live, events) = with_schemas(open().unwrap(), schemas).unwrap();
        let mut pos = 0;
        for item in events {
            let (_, event) = item.unwrap();
            if plain {
                assert_eq!(event.span.offset as usize, pos, "gap or overlap");
                pos += event.span.len as usize;
                if let Some(term) = terms.iter().find(|t| data[pos..].starts_with(t)) {
                    pos += term.len();
                }
            }
            // Templates belong to the first run, so only untemplated claims are checked.
            let mut event = event;
            event.template = None;
            assert_eq!(live.check(&event), Ok(()), "{event:?}");
        }
        if plain {
            assert_eq!(pos, data.len(), "input not covered");
        }
    }
});

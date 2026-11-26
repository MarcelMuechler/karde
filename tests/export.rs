//! The exported pattern (#52) splits lines like loglens does: for every structured event, the
//! pattern matches its line and each field value is the capture of the same name.

use std::fs::{self, File};
use std::io::Cursor;
use std::path::Path;

use loglens::discover::discover;
use loglens::export::{Dialect, export};
use loglens::input::Input;
use loglens::model::Value;
use regex::Regex;

/// Share of structured events whose line the pattern splits into the same field values.
fn agreement(data: Vec<u8>) -> Option<(f64, usize)> {
    let (structure, events) =
        discover(Input::from_reader("x", Cursor::new(data)).unwrap()).unwrap();
    let schema = structure.schemas.first()?;
    let pattern = export(schema, Dialect::Regex).ok()?.pattern;
    let re = Regex::new(&pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"));
    let (mut same, mut all) = (0, 0);
    for item in events {
        let (lines, e) = item.unwrap();
        if e.schema.is_none() {
            continue;
        }
        all += 1;
        let Some(text) = lines[0].text() else {
            continue;
        };
        let Some(caps) = re.captures(text) else {
            continue;
        };
        let fits = schema.fields.iter().zip(&e.values).all(|(f, v)| match v {
            Some(Value::Str(s)) => caps.name(&f.name).is_some_and(|c| c.as_str() == s),
            _ => true,
        });
        same += usize::from(fits);
    }
    (all > 0).then(|| (same as f64 / all as f64, all))
}

#[test]
fn exported_regex_agrees_with_the_parser() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    for name in [
        "text",
        "multiline",
        "utf16",
        "latin1",
        "syslog3164",
        "syslog5424",
        "access",
    ] {
        let path = dir.join(format!("{name}.log"));
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut File::open(&path).unwrap(), &mut data).unwrap();
        let (share, n) = agreement(data).unwrap();
        assert_eq!(share, 1.0, "{name}: {n} events");
    }
}

/// Agreement on the Loghub-2.0 files, if downloaded: `cargo test --release --test export -- --ignored --nocapture`.
#[test]
#[ignore]
fn loghub_agreement() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/data/loghub-2k");
    let mut names: Vec<_> = fs::read_dir(&data)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    for name in names {
        let name = name.to_string_lossy();
        let bytes = fs::read(data.join(&*name).join(format!("{name}_2k.log"))).unwrap();
        match agreement(bytes) {
            Some((share, n)) => println!("{name:<12} {share:.4} of {n}"),
            None => println!("{name:<12} no pattern"),
        }
    }
}

#[test]
fn grok_and_refused_formats() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let schema_of = |name: &str| {
        let input = Input::from_reader("x", File::open(dir.join(name)).unwrap()).unwrap();
        discover(input).unwrap().0.schemas.remove(0)
    };
    let grok = export(&schema_of("text.log"), Dialect::Grok)
        .unwrap()
        .pattern;
    assert!(grok.starts_with(r"^[ \t]*(?<field_1>"), "{grok}");
    assert!(grok.ends_with("%{GREEDYDATA:message}$"), "{grok}");
    assert!(!grok.contains("(?P<"));
    for name in ["jsonl.log", "logfmt.log"] {
        assert!(export(&schema_of(name), Dialect::Regex).is_err(), "{name}");
    }
    let csv = export(&schema_of("csv.log"), Dialect::Regex).unwrap();
    assert!(csv.limitations.iter().any(|l| l.contains("header row")));
}

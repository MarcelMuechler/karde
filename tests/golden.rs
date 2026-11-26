//! Golden tests for the output format (#61).
//!
//! For every `tests/golden/<name>.log` the expected output is checked in next to it:
//! `<name>.jsonl` (events) and `<name>.schema.json`. Any change to the output shows up in the
//! diff. To accept a deliberate change: `UPDATE_GOLDEN=1 cargo test --test golden`.

use std::fs::{self, File};
use std::path::Path;

use loglens::discover::discover;
use loglens::input::Input;
use loglens::output;

/// Events and schema exactly as `loglens parse` writes them.
fn render(path: &Path) -> (String, String) {
    // The file name, not the path, so the output is the same on every OS.
    let name = path.file_name().unwrap().to_str().unwrap();
    let input = Input::from_reader(name, File::open(path).unwrap()).unwrap();
    let (mut structure, mut events) = discover(input).unwrap();
    let mut jsonl = Vec::new();
    output::write_events(&mut jsonl, &structure, &mut events).unwrap();
    structure.templates = events.templates();
    let schema = serde_json::to_string_pretty(&output::schema(&structure)).unwrap() + "\n";
    (String::from_utf8(jsonl).unwrap(), schema)
}

#[test]
fn golden() {
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut inputs: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    inputs.sort();
    assert!(!inputs.is_empty());
    let mut failed = Vec::new();
    for input in &inputs {
        let (jsonl, schema) = render(input);
        for (ext, actual) in [("jsonl", jsonl), ("schema.json", schema)] {
            let expected_path = input.with_extension(ext);
            if update {
                fs::write(&expected_path, &actual).unwrap();
            } else if fs::read_to_string(&expected_path).ok().as_deref() != Some(&actual) {
                failed.push(expected_path.display().to_string());
            }
        }
    }
    assert!(
        failed.is_empty(),
        "output differs from {failed:?}; if intended, run UPDATE_GOLDEN=1 cargo test --test golden"
    );
}

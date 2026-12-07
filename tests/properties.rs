//! Property tests (#51) on generated input: real log lines from the golden files and the hard
//! corpus, mutated, mixed with random bytes, line endings and encodings. Deterministic (fixed
//! seed), no extra dependency.
//!
//! Properties, for every input:
//! - discovery and parsing never panic and never fail on content (only I/O errors may occur);
//! - lossless: event spans plus line endings cover the input exactly, in order;
//! - every event fits the structure (`Structure::check`);
//! - the schema document is a profile that reproduces the same events (#13).

use std::cell::Cell;
use std::fs;
use std::io::{self, Cursor, Write};
use std::path::Path;

use loglens::discover::{discover, with_schemas};
use loglens::input::Input;
use loglens::model::Event;
use loglens::{output, profile};

/// xorshift64*, enough for test input.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

fn seed_lines() -> Vec<Vec<u8>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut lines = Vec::new();
    for dir in ["tests/golden", "benchmarks/corpus"] {
        // Sorted: the same cases on every platform (read_dir order differs).
        let mut paths: Vec<_> = fs::read_dir(root.join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        for path in paths {
            if path.extension().is_some_and(|e| e == "log") {
                let data = fs::read(&path).unwrap();
                lines.extend(data.split(|&b| b == b'\n').map(<[u8]>::to_vec));
            }
        }
    }
    lines
}

const SPECIAL: &[&[u8]] = &[
    b"",
    b" ",
    b"\t",
    b"\r",
    b"\"",
    b"[",
    b"]",
    b"|",
    b"-",
    b":",
    b"=",
    b"\\",
    b"\0",
    b"\xff",
    b"\xc3",
    b"\xef\xbb\xbf",
    b"\xff\xfe",
    b"{",
    b"}",
    b"<13>",
    b"\x1b[0m",
    b"\x1b[",
    b",",
    b"\xe2\x82\xac",
];

/// A line from the seeds, possibly mutated, or garbage.
fn line(rng: &mut Rng, seeds: &[Vec<u8>]) -> Vec<u8> {
    if rng.chance(5) {
        return (0..rng.below(40)).map(|_| rng.next() as u8).collect();
    }
    let mut l = seeds[rng.below(seeds.len())].clone();
    for _ in 0..rng.below(3) {
        let at = rng.below(l.len() + 1);
        match rng.below(3) {
            0 => {
                let s = SPECIAL[rng.below(SPECIAL.len())];
                l.splice(at..at, s.iter().copied());
            }
            1 if at < l.len() => {
                l.remove(at);
            }
            _ => l.truncate(at),
        }
    }
    l
}

/// A file: lines of one seed file style or a mix, with `\n` or `\r\n`, maybe without final
/// newline.
fn file(rng: &mut Rng, seeds: &[Vec<u8>]) -> Vec<u8> {
    let start = rng.below(seeds.len());
    let mut out = Vec::new();
    let crlf = rng.chance(20);
    for i in 0..rng.below(60) {
        let l = match rng.chance(70) {
            // Neighbouring seed lines keep a file's own format.
            true => seeds[(start + i) % seeds.len()].clone(),
            false => line(rng, seeds),
        };
        out.extend(l);
        out.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
    }
    if rng.chance(30) {
        out.pop();
    }
    out
}

/// Spans plus line endings reconstruct the input without gaps or overlaps.
fn assert_lossless(data: &[u8], events: &[Event], encoding: &str) {
    let terms: [&[u8]; 2] = match encoding {
        "UTF-16LE" => [b"\r\0\n\0", b"\n\0"],
        "UTF-16BE" => [b"\0\r\0\n", b"\0\n"],
        _ => [b"\r\n", b"\n"],
    };
    let mut pos = 0usize;
    for e in events {
        assert_eq!(e.span.offset as usize, pos, "gap or overlap before {e:?}");
        pos += e.span.len as usize;
        for term in terms {
            if data[pos..].starts_with(term) {
                pos += term.len();
                break;
            }
        }
    }
    assert_eq!(pos, data.len(), "input not covered");
}

fn check(data: Vec<u8>) {
    let input = Input::from_reader("prop", Cursor::new(data.clone())).unwrap();
    let (mut structure, mut events) = discover(input).unwrap();
    let mut jsonl = Vec::new();
    let mut all = Vec::new();
    for item in &mut events {
        let (lines, event) = item.unwrap();
        jsonl.push(output::event(&structure, &lines, &event));
        all.push(event);
    }
    assert_lossless(&data, &all, &structure.source.encoding);
    structure.templates = events.templates();
    for event in &all {
        assert_eq!(structure.check(event), Ok(()), "{event:?}");
    }
    let doc = output::schema(&structure);
    if structure.schemas.len() <= 1 {
        let schemas = profile::read_all(&doc).unwrap();
        let input = Input::from_reader("prop", Cursor::new(data)).unwrap();
        let (structure, events) = with_schemas(input, schemas).unwrap();
        let again: Vec<_> = events
            .map(|r| {
                let (lines, e) = r.unwrap();
                output::event(&structure, &lines, &e)
            })
            .collect();
        assert_eq!(again, jsonl);
    }
}

#[test]
fn generated_inputs_keep_the_invariants() {
    let seeds = seed_lines();
    let mut rng = Rng(0x900_0000_0000_0091);
    for case in 0..3000 {
        let data = file(&mut rng, &seeds);
        let result = std::panic::catch_unwind(|| check(data.clone()));
        if result.is_err() {
            panic!(
                "case {case} failed on input {:?}",
                String::from_utf8_lossy(&data)
            );
        }
    }
}

/// The threaded writer (#338) writes the same bytes as the plain one, over several batches,
/// and still writes the events before a read error.
#[test]
fn threaded_writer_matches_the_plain_one() {
    let data: String = (0..3000)
        .map(|i| {
            format!(
                "2026-12-04 10:00:{:02} INFO worker {i} took {} ms\n",
                i % 60,
                i * 7
            )
        })
        .collect();
    let run = |threaded: bool, fail_at: Option<usize>| {
        let input = Input::from_reader("t", Cursor::new(data.clone().into_bytes())).unwrap();
        let (structure, events) = discover(input).unwrap();
        let events = events.enumerate().map(|(i, e)| match fail_at {
            Some(n) if i == n => Err(std::io::Error::other("read failed")),
            _ => e,
        });
        let mut out = Vec::new();
        let result = match threaded {
            true => output::write_events_threaded(&mut out, &structure, events, None),
            false => output::write_events(&mut out, &structure, events, None),
        };
        (result.map_err(|e| e.to_string()), out)
    };
    for fail_at in [None, Some(1500)] {
        let (plain, threaded) = (run(false, fail_at), run(true, fail_at));
        assert_eq!(plain.0, threaded.0);
        assert!(
            plain.1 == threaded.1,
            "outputs differ (fail_at {fail_at:?})"
        );
    }
    assert_eq!(
        run(true, None).1.iter().filter(|&&b| b == b'\n').count(),
        3000
    );
}

#[test]
fn large_events_reach_the_writer_before_the_entire_input_is_read() {
    struct ClosedOutput;
    impl Write for ClosedOutput {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    const LINES: usize = 64;
    let data = ("x".repeat(512 * 1024 - 1) + "\n").repeat(LINES);
    let input = Input::from_reader("large", Cursor::new(data.into_bytes())).unwrap();
    let (structure, events) = with_schemas(input, Vec::new()).unwrap();
    let consumed = Cell::new(0);
    let events = events.inspect(|_| consumed.set(consumed.get() + 1));
    let error =
        output::write_events_threaded(&mut ClosedOutput, &structure, events, None).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(consumed.get() < LINES);
}

/// Corrections apply inside objects and arrays of objects too (#376).
#[test]
fn profile_corrections_reach_nested_fields() {
    let data = "{\"client\":{\"ip\":\"192.0.2.1\"},\"peers\":[{\"ip\":\"192.0.2.2\"}]}\n";
    let open = || Input::from_reader("n", Cursor::new(data.as_bytes().to_vec())).unwrap();
    let (structure, _) = discover(open()).unwrap();
    let mut doc = output::schema(&structure);
    for path in [
        "/schemas/0/fields/0/fields/0",
        "/schemas/0/fields/1/items/fields/0",
    ] {
        let nested = doc.pointer_mut(path).unwrap();
        nested["name"] = "address".into();
        nested["source"] = "ip".into();
    }
    let (structure, events) = with_schemas(open(), profile::read_all(&doc).unwrap()).unwrap();
    let mut out = Vec::new();
    output::write_events(&mut out, &structure, events, None).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains("\"client\":{\"address\":\"192.0.2.1\"}"),
        "{out}"
    );
    assert!(
        out.contains("\"peers\":[{\"address\":\"192.0.2.2\"}]"),
        "{out}"
    );
}

/// Two fields may project the same object or array, each with its own corrections (#381).
#[test]
fn nested_corrections_of_a_shared_source_are_independent() {
    for (data, nested) in [
        ("{\"client\":{\"ip\":\"192.0.2.1\"}}\n", "/fields/0"),
        ("{\"client\":[{\"ip\":\"192.0.2.1\"}]}\n", "/items/fields/0"),
    ] {
        let open = || Input::from_reader("n", Cursor::new(data.as_bytes().to_vec())).unwrap();
        let (structure, _) = discover(open()).unwrap();
        let mut doc = output::schema(&structure);
        let client = doc["schemas"][0]["fields"][0].clone();
        let copies: Vec<_> = [("sender", "address"), ("receiver", "host")]
            .into_iter()
            .map(|(name, inner)| {
                let mut copy = client.clone();
                copy["name"] = name.into();
                copy["source"] = "client".into();
                let field = copy.pointer_mut(nested).unwrap();
                field["name"] = inner.into();
                field["source"] = "ip".into();
                copy
            })
            .collect();
        doc["schemas"][0]["fields"] = copies.into();
        let (structure, events) = with_schemas(open(), profile::read_all(&doc).unwrap()).unwrap();
        let mut out = Vec::new();
        output::write_events(&mut out, &structure, events, None).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("\"address\":\"192.0.2.1\""), "{out}");
        assert!(out.contains("\"host\":\"192.0.2.1\""), "{out}");
    }
}

/// Wide objects take another lookup path (#362); duplicates still keep the last value at the
/// first position.
#[test]
fn wide_nested_objects_keep_the_last_duplicate_at_its_first_position() {
    let keys: String = (0..100).map(|i| format!("\"k{i}\":{i},")).collect();
    let data = format!("{{\"o\":{{{keys}\"k0\":-1}}}}\n").repeat(3);
    let input = Input::from_reader("wide", Cursor::new(data.into_bytes())).unwrap();
    let (structure, events) = discover(input).unwrap();
    let mut out = Vec::new();
    output::write_events(&mut out, &structure, events, None).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("\"o\":{\"k0\":-1,\"k1\":1,"), "{out}");
    assert_eq!(out.matches("\"k0\":").count(), 3);
}

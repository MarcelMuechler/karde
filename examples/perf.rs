//! Performance and order stability on the Loghub-2.0 2k datasets (#60).
//!
//! ```text
//! benchmarks/fetch-loghub.sh
//! cargo run --release --example perf
//! ```
//!
//! Per dataset the 2k file is repeated [`REPEAT`] times in memory and run through the engine
//! exactly like `loglens parse` (discovery, template mining, JSON Lines into a sink):
//! - **MB/s**, **kEv/s**: input bytes and events per second
//! - **first ms**: time until the first event is available (sampling and discovery)
//! - **stable**: run on the 2k file and on a shuffled copy; `yes` if format and fields are
//!   equal, else `no`. **tpl**: share of template texts both runs have in common (Jaccard).
//!
//! Peak RSS of the whole run is printed at the end (Linux only). Results are compared with the
//! previous run on this machine (`target/perf-last.tsv`); timings are machine-specific and noisy,
//! so they are not checked in CI.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use loglens::discover::discover;
use loglens::drain;
use loglens::input::Input;
use loglens::model::Structure;
use loglens::output;

/// Copies of each 2k file per throughput run (≈ 50k lines).
const REPEAT: usize = 25;

struct Timing {
    total: Duration,
    first: Duration,
    events: u64,
}

fn run(data: Vec<u8>) -> Timing {
    let start = Instant::now();
    let (structure, mut events) =
        discover(Input::from_reader("perf", Cursor::new(data)).unwrap()).unwrap();
    let first_event = events.next().map(Result::unwrap);
    let first = start.elapsed();
    let mut counts = output::write_events(
        &mut io::sink(),
        &structure,
        first_event.into_iter().map(Ok),
        None,
    )
    .unwrap();
    let rest = output::write_events(&mut io::sink(), &structure, &mut events, None).unwrap();
    counts.structured += rest.structured;
    counts.raw += rest.raw;
    Timing {
        total: start.elapsed(),
        first,
        events: counts.structured + counts.raw,
    }
}

/// Format and fields as text, plus the template texts.
fn shape(data: Vec<u8>) -> (String, HashSet<String>) {
    let (structure, mut events): (Structure, _) =
        discover(Input::from_reader("perf", Cursor::new(data)).unwrap()).unwrap();
    for e in &mut events {
        e.unwrap();
    }
    let fields = structure
        .schemas
        .iter()
        .map(|s| {
            let f: Vec<String> = s
                .fields
                .iter()
                .map(|f| format!("{}:{}:{}", f.name, f.data_type.name(), f.optional))
                .collect();
            format!("{} {}", output::format_name(s.format), f.join(","))
        })
        .collect();
    let templates = events.templates().iter().map(drain::text).collect();
    (fields, templates)
}

/// Deterministic shuffle (xorshift), so runs are comparable.
fn shuffle(lines: &mut [&[u8]]) {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for i in (1..lines.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        lines.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

fn peak_rss_mb() -> Option<f64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let kb: f64 = status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    Some(kb / 1024.0)
}

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let data = root.join("benchmarks/data/loghub-2k");
    let Ok(dirs) = fs::read_dir(&data) else {
        eprintln!(
            "{}: missing, run benchmarks/fetch-loghub.sh first",
            data.display()
        );
        std::process::exit(1);
    };
    let mut names: Vec<String> = dirs
        .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
        .collect();
    names.sort();
    let last_path = root.join("target/perf-last.tsv");
    let last = fs::read_to_string(&last_path).unwrap_or_default();
    let previous = |name: &str| -> Option<f64> {
        last.lines()
            .find_map(|l| l.strip_prefix(&format!("{name}\t")))?
            .parse()
            .ok()
    };

    println!(
        "{:<12} {:>8} {:>8} {:>9} {:>8} {:>6}  {:<12}",
        "Dataset", "MB/s", "kEv/s", "first ms", "stable", "tpl", "vs last MB/s"
    );
    let mut saved = String::new();
    let (mut bytes_all, mut time_all) = (0usize, Duration::ZERO);
    for name in &names {
        let file = data.join(name).join(format!("{name}_2k.log"));
        let Ok(raw) = fs::read(&file) else { continue };
        let big = raw.repeat(REPEAT);
        let t = run(big.clone());
        let mbs = big.len() as f64 / 1e6 / t.total.as_secs_f64();
        bytes_all += big.len();
        time_all += t.total;

        let mut lines: Vec<&[u8]> = raw
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .collect();
        let (fields, templates) = shape(raw.clone());
        shuffle(&mut lines);
        let (fields_s, templates_s) = shape(lines.join(&b'\n'));
        let union = templates.union(&templates_s).count().max(1);
        let common = templates.intersection(&templates_s).count() as f64 / union as f64;

        let delta = previous(name).map_or(String::new(), |p| {
            format!("{:+.1}%", (mbs / p - 1.0) * 100.0)
        });
        println!(
            "{:<12} {:>8.1} {:>8.0} {:>9.1} {:>8} {:>6.3}  {:<12}",
            name,
            mbs,
            t.events as f64 / 1e3 / t.total.as_secs_f64(),
            t.first.as_secs_f64() * 1e3,
            if fields == fields_s { "yes" } else { "no" },
            common,
            delta
        );
        saved += &format!("{name}\t{mbs}\n");
    }
    println!(
        "{:<12} {:>8.1}",
        "Total",
        bytes_all as f64 / 1e6 / time_all.as_secs_f64()
    );
    match peak_rss_mb() {
        Some(mb) => println!("Peak RSS: {mb:.1} MB"),
        None => println!("Peak RSS: n/a (Linux only)"),
    }
    let _ = fs::write(&last_path, saved);
}

//! Performance and order stability on the Loghub-2.0 2k datasets (#60).
//!
//! ```text
//! benchmarks/fetch-loghub.sh
//! cargo run --release --example perf
//! ```
//!
//! Per dataset the 2k file is repeated [`REPEAT`] times in memory and run through discovery,
//! template mining and threaded JSON Lines output into a sink:
//! - **MB/s**, **kEv/s**: input bytes and events per second
//! - **first ms**: time until the first event is available (sampling and discovery)
//! - **stable**: run on the 2k file and on a shuffled copy; `yes` if format and fields are
//!   equal, else `no`. **tpl**: share of template texts both runs have in common (Jaccard).
//!
//! Synthetic workloads (#109) follow: what Loghub lacks, generated from a fixed seed before the
//! clock starts, so every run sees the same bytes (printed as a hash).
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
    // The CLI uses the same writer. Header read-ahead for large text files needs a file size.
    let rest =
        output::write_events_threaded(&mut io::sink(), &structure, &mut events, None).unwrap();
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

/// Bytes per synthetic workload.
const SYNTHETIC: usize = 8 * 1024 * 1024;

/// xorshift64, the same sequence on every machine.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Name and line generator (random numbers, line index) of each workload. Changing one changes
/// its hash: numbers before and after are then not comparable.
type Generator = fn(&mut Rng, u64) -> String;
const WORKLOADS: [(&str, Generator); 8] = [
    ("syn-jsonl", |r, i| {
        let (ms, user) = (r.below(5000), r.below(100_000));
        format!(
            r#"{{"seq":{i},"level":"info","ms":{ms},"user":"u{user}","msg":"request {i} done"}}"#
        )
    }),
    // Each optional field in half of the lines.
    ("syn-optional", |r, i| {
        let mut line = format!(r#"{{"seq":{i}"#);
        for k in 0..20 {
            if r.below(2) == 0 {
                line += &format!(r#","opt{k}":{}"#, r.below(1000));
            }
        }
        line + "}"
    }),
    // Wide records (#150).
    ("syn-wide", |r, i| {
        let mut line = format!(r#"{{"seq":{i}"#);
        for k in 0..1000 {
            line += &format!(r#","column{k}":{}"#, r.below(1000));
        }
        line + "}"
    }),
    ("syn-logfmt", |r, i| {
        let (ms, host) = (r.below(5000), r.below(250));
        format!("seq={i} level=info ms={ms} host=10.0.0.{host} msg=\"request {i} done\"")
    }),
    ("syn-text", |r, i| {
        let (a, b) = (r.below(50), r.below(100_000));
        format!(
            "2026-11-24 10:00:{:02} INFO app: action{a} for item {b} done",
            i % 60
        )
    }),
    // Random words everywhere: the template miner at its limits.
    ("syn-words", |r, i| {
        let mut line = format!("2026-11-24 10:00:{:02} INFO app:", i % 60);
        for _ in 0..8 {
            line.push(' ');
            for _ in 0..5 {
                line.push((b'a' + r.below(26) as u8) as char);
            }
        }
        line
    }),
    // Same prefix, then random words: all templates in one Drain group.
    ("syn-group", |r, i| {
        let mut line = format!("2026-11-24 10:00:{:02} INFO app: process item", i % 60);
        for _ in 0..6 {
            line.push(' ');
            for _ in 0..5 {
                line.push((b'a' + r.below(26) as u8) as char);
            }
        }
        line
    }),
    ("syn-long", |r, i| {
        let payload = "x".repeat(50_000 + r.below(50_000) as usize);
        format!("2026-11-24 10:00:{:02} INFO app: payload {payload}", i % 60)
    }),
];

fn synthetic(generate: Generator) -> Vec<u8> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::new();
    for i in 0.. {
        if out.len() >= SYNTHETIC {
            break;
        }
        out.extend(generate(&mut rng, i).bytes());
        out.push(b'\n');
    }
    out
}

/// 64-bit FNV-1a.
fn hash(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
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
    for (name, generate) in WORKLOADS {
        let data = synthetic(generate);
        let (len, hash) = (data.len(), hash(&data));
        let lines = data.iter().filter(|&&b| b == b'\n').count() as u64;
        let t = run(data);
        assert_eq!(t.events, lines, "{name}: one event per line");
        let mbs = len as f64 / 1e6 / t.total.as_secs_f64();
        let delta = previous(name).map_or(String::new(), |p| {
            format!("{:+.1}%", (mbs / p - 1.0) * 100.0)
        });
        println!(
            "{name:<12} {mbs:>8.1} {:>8.0} {:>9.1} {:>15}  {delta:<12} {len} bytes, {lines} lines, {hash:016x}",
            t.events as f64 / 1e3 / t.total.as_secs_f64(),
            t.first.as_secs_f64() * 1e3,
            "",
        );
        saved += &format!("{name}\t{mbs}\n");
    }
    println!(
        "{:<12} {:>8.1}",
        "Loghub",
        bytes_all as f64 / 1e6 / time_all.as_secs_f64()
    );
    match peak_rss_mb() {
        Some(mb) => println!("Peak RSS: {mb:.1} MB"),
        None => println!("Peak RSS: n/a (Linux only)"),
    }
    let _ = fs::write(&last_path, saved);
}

//! Quality benchmark against the hard corpus in `benchmarks/corpus` (see [`CORPUS_METRICS`])
//! and the Loghub-2.0 2k datasets.
//!
//! ```text
//! benchmarks/fetch-loghub.sh
//! cargo run --release --example benchmark            # report with deltas to the baseline
//! cargo run --release --example benchmark -- --save  # accept current results as new baseline
//! cargo run --release --example benchmark -- --check # exit 1 if any metric regressed
//! cargo run --release --example benchmark -- --diagnose # also rare-template breakdown (#93)
//! ```
//!
//! Metrics per dataset (all in `0..=1`):
//! - **MA** message accuracy: extracted message equals the ground-truth `Content`
//! - **GA** grouping accuracy: share of lines whose predicted group has exactly the lines of
//!   their ground-truth group
//! - **FGA** F1 over groups: a predicted group is correct if it equals a ground-truth group
//! - **PA** parsing accuracy: share of lines whose template string equals the ground truth
//! - **FTA** F1 over templates: group correct *and* template string correct
//! - **FA** field accuracy: per ground-truth header column, share of lines where its value is
//!   among the detected header field values (a detected timestamp also offers its
//!   whitespace-separated parts, so `Jun 14 15:16:01` covers `Month`, `Date` and `Time`)
//! - **TA** type accuracy: for the columns in [`EXPECTED_TYPES`], share of lines where the field
//!   matching the value has the expected type
//! - **CGA**, **CFGA** GA and FGA with groups by template id instead of template text (#81):
//!   two templates with the same text are two groups here, as in the JSONL output. Events
//!   without a template are grouped by their message, as for GA.
//! - **FP**, **FR**, **FF1** field precision, recall and F1 with one-to-one matching (#82): a
//!   detected field is correct if it equals one ground-truth header value or a run of
//!   adjacent ones joined by a space (`Jun 14 15:16:01` = `Month`, `Date`, `Time`); each
//!   value is matched at most once. Unlike FA, extra and duplicated fields cost precision.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::BufReader;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[path = "benchmark/report_json.rs"]
mod report_json;

use loglens::discover::discover;
use loglens::drain;
use loglens::input::Input;
use loglens::lines::{DEFAULT_MAX_LINE_LEN, Lines};
use loglens::model::{Event, Structure, Value};
use loglens::output;

const METRICS: [&str; 12] = [
    "MA", "GA", "FGA", "PA", "FTA", "FA", "TA", "CGA", "CFGA", "FP", "FR", "FF1",
];

/// Expected type per ground-truth column, where it is unambiguous. Per dataset, because Loghub
/// column names are not consistent: Linux `Level` holds the host, HDFS `Date`/`Time` are
/// `YYMMDD`/`HHMMSS` numbers, HPC `Time` is epoch seconds.
const EXPECTED_TYPES: &[(&str, &[(&str, &str)])] = &[
    ("Apache", &[("Time", "timestamp"), ("Level", "level")]),
    (
        "BGL",
        &[
            ("Timestamp", "int"),
            ("Date", "timestamp"),
            ("Time", "timestamp"),
            ("Level", "level"),
        ],
    ),
    (
        "HDFS",
        &[
            ("Date", "int"),
            ("Time", "int"),
            ("Pid", "int"),
            ("Level", "level"),
        ],
    ),
    ("HPC", &[("LogId", "int"), ("Time", "int"), ("Flag", "int")]),
    (
        "Hadoop",
        &[
            ("Date", "timestamp"),
            ("Time", "timestamp"),
            ("Level", "level"),
        ],
    ),
    ("HealthApp", &[("Time", "timestamp"), ("Pid", "int")]),
    (
        "Linux",
        &[
            ("Month", "timestamp"),
            ("Date", "timestamp"),
            ("Time", "timestamp"),
            ("PID", "int"),
        ],
    ),
    (
        "Mac",
        &[
            ("Month", "timestamp"),
            ("Date", "timestamp"),
            ("Time", "timestamp"),
            ("PID", "int"),
        ],
    ),
    (
        "OpenSSH",
        &[
            ("Date", "timestamp"),
            ("Day", "timestamp"),
            ("Time", "timestamp"),
            ("Pid", "int"),
        ],
    ),
    (
        "OpenStack",
        &[
            ("Date", "timestamp"),
            ("Time", "timestamp"),
            ("Pid", "int"),
            ("Level", "level"),
        ],
    ),
    ("Proxifier", &[("Time", "timestamp")]),
    (
        "Spark",
        &[
            ("Date", "timestamp"),
            ("Time", "timestamp"),
            ("Level", "level"),
        ],
    ),
    (
        "Thunderbird",
        &[
            ("Timestamp", "int"),
            ("Date", "timestamp"),
            ("Month", "timestamp"),
            ("Day", "timestamp"),
            ("Time", "timestamp"),
            ("PID", "int"),
        ],
    ),
    (
        "Zookeeper",
        &[
            ("Date", "timestamp"),
            ("Time", "timestamp"),
            ("Level", "level"),
            ("Id", "int"),
        ],
    ),
];

/// Columns of the Loghub CSVs that are not header fields.
const NOT_HEADER: [&str; 4] = ["LineId", "Content", "EventId", "EventTemplate"];

/// What loglens produced for one line.
struct Prediction {
    message: String,
    template: String,
    /// Group identity by template id (#81); without a template the message, as for `template`.
    cluster: String,
    /// Detected header field values (normalized) with their type name.
    fields: Vec<(String, &'static str)>,
}

/// Ground truth for one line.
struct Truth {
    content: String,
    template: String,
    /// Normalized value per ground-truth header column; empty = no value.
    header: Vec<String>,
}

/// Normalizes a header value for comparison, per whitespace-separated part: whitespace
/// collapsed, pandas artifacts removed (`20883.0` → `20883`, lost leading zeros: numbers
/// compare without them). Per part, so `081109 203615` equals the columns `081109`, `203615`
/// joined.
fn norm_field(s: &str) -> String {
    s.split_whitespace()
        .map(norm_part)
        .collect::<Vec<_>>()
        .join(" ")
}

fn norm_part(s: &str) -> String {
    let s = s
        .strip_suffix(".0")
        .filter(|d| d.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(s);
    match s.bytes().all(|b| b.is_ascii_digit()) && !s.is_empty() {
        true => match s.trim_start_matches('0') {
            "" => "0".into(),
            t => t.into(),
        },
        false => s.into(),
    }
}

/// Message (detected message field, `None` for raw events) and header field values
/// (normalized, with type name) of one event.
fn parts(structure: &Structure, event: &Event) -> (Option<String>, Vec<(String, &'static str)>) {
    let Some(schema) = event.schema.map(|id| &structure.schemas[id]) else {
        return (None, Vec::new());
    };
    let message = schema.message.and_then(|i| match &event.values[i] {
        Some(Value::Str(s)) => Some(s.clone()),
        _ => None,
    });
    let mut fields = Vec::new();
    for (i, value) in event.values.iter().enumerate() {
        let Some(Value::Str(v)) = value else { continue };
        if Some(i) == schema.message {
            continue;
        }
        let ty = output::type_name(&schema.fields[i].data_type);
        fields.push((norm_field(v), ty));
    }
    (message, fields)
}

/// The values detected fields offer for FA: each value, and for a timestamp also its
/// whitespace-separated parts.
fn offered<'a>(fields: &'a [(String, &'static str)]) -> Vec<(&'a str, &'static str)> {
    let mut out = Vec::new();
    for (v, ty) in fields {
        out.push((v.as_str(), *ty));
        if *ty == "timestamp" && v.contains(' ') {
            out.extend(v.split(' ').map(|p| (p, *ty)));
        }
    }
    out
}

/// Runs the engine on `data`: structure, events, mined template texts.
fn run(data: Vec<u8>) -> (Structure, Vec<Event>, Vec<String>) {
    let input = Input::from_reader("benchmark", std::io::Cursor::new(data)).unwrap();
    let (structure, mut events) = discover(input).unwrap();
    let all: Vec<Event> = (&mut events).map(|e| e.unwrap().1).collect();
    let templates = events.templates().iter().map(drain::text).collect();
    (structure, all, templates)
}

/// The system under test: the engine on the joined lines. The message is the detected message
/// field (raw events: the whole line), the template the mined template text.
fn predict(lines: &[String]) -> Vec<Prediction> {
    let (structure, events, templates) = run(lines.join("\n").into_bytes());
    events
        .into_iter()
        .zip(lines)
        .map(|(event, line)| {
            let (message, fields) = parts(&structure, &event);
            let message = message.unwrap_or_else(|| line.clone());
            // Without a template (raw event or limit reached) the message is its own. A NUL
            // prefix keeps template ids apart from messages.
            let (template, cluster) = match event.template {
                Some(t) => (templates[t].clone(), format!("\0{t}")),
                None => (message.clone(), message.clone()),
            };
            Prediction {
                template,
                cluster,
                message,
                fields,
            }
        })
        .collect()
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn f1(correct: usize, predicted: usize, truth: usize) -> f64 {
    if correct == 0 {
        return 0.0;
    }
    let p = correct as f64 / predicted as f64;
    let r = correct as f64 / truth as f64;
    2.0 * p * r / (p + r)
}

/// Groups line indices by key, in first-seen order. Indices within a group are ascending.
fn groups<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<Vec<usize>> {
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<Vec<usize>> = Vec::new();
    for (i, k) in keys.enumerate() {
        let g = *index.entry(k).or_insert_with(|| {
            out.push(Vec::new());
            out.len() - 1
        });
        out[g].push(i);
    }
    out
}

fn evaluate(pred: &[Prediction], truth: &[Truth]) -> [f64; 7] {
    assert_eq!(pred.len(), truth.len());
    let n = truth.len() as f64;
    let ma = pred
        .iter()
        .zip(truth)
        .filter(|(p, t)| norm(&p.message) == norm(&t.content))
        .count();
    let pa = pred
        .iter()
        .zip(truth)
        .filter(|(p, t)| norm(&p.template) == norm(&t.template))
        .count();

    let (ga, fga, fta) = grouping(pred.iter().map(|p| p.template.as_str()), pred, truth);
    let (cga, cfga, _) = grouping(pred.iter().map(|p| p.cluster.as_str()), pred, truth);
    [ma as f64 / n, ga, fga, pa as f64 / n, fta, cga, cfga]
}

/// GA, FGA and FTA for predicted groups given by `keys`, one per line.
fn grouping<'a>(
    keys: impl Iterator<Item = &'a str>,
    pred: &[Prediction],
    truth: &[Truth],
) -> (f64, f64, f64) {
    let pred_groups = groups(keys);
    let truth_groups = groups(truth.iter().map(|t| t.template.as_str()));
    let mut truth_of_line = vec![0; truth.len()];
    for (g, lines) in truth_groups.iter().enumerate() {
        for &i in lines {
            truth_of_line[i] = g;
        }
    }
    let (mut ga_lines, mut groups_ok, mut templates_ok) = (0, 0, 0);
    for lines in &pred_groups {
        let first = lines[0];
        if truth_groups[truth_of_line[first]] == *lines {
            ga_lines += lines.len();
            groups_ok += 1;
            if norm(&pred[first].template) == norm(&truth[first].template) {
                templates_ok += 1;
            }
        }
    }
    (
        ga_lines as f64 / truth.len() as f64,
        f1(groups_ok, pred_groups.len(), truth_groups.len()),
        f1(templates_ok, pred_groups.len(), truth_groups.len()),
    )
}

/// FA and TA (see module docs). `expected[c]` is the expected type of header column `c`.
fn field_metrics(pred: &[Prediction], truth: &[Truth], expected: &[Option<&str>]) -> [f64; 2] {
    let (mut found, mut values, mut typed_ok, mut typed) = (0, 0, 0, 0);
    for (p, t) in pred.iter().zip(truth) {
        for (value, expected) in t.header.iter().zip(expected) {
            if value.is_empty() {
                continue;
            }
            let hit = offered(&p.fields).into_iter().find(|(v, _)| v == value);
            values += 1;
            found += usize::from(hit.is_some());
            if let Some(expected) = expected {
                typed += 1;
                typed_ok += usize::from(hit.is_some_and(|(_, ty)| ty == *expected));
            }
        }
    }
    let ratio = |a: usize, b: usize| if b == 0 { 0.0 } else { a as f64 / b as f64 };
    [ratio(found, values), ratio(typed_ok, typed)]
}

/// FP, FR and FF1 (see module docs), over all lines.
fn field_matching(pred: &[Prediction], truth: &[Truth]) -> [f64; 3] {
    let (mut correct, mut predicted, mut matched, mut values) = (0, 0, 0, 0);
    for (p, t) in pred.iter().zip(truth) {
        let vals: Vec<&str> = t
            .header
            .iter()
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .collect();
        let mut used = vec![false; vals.len()];
        values += vals.len();
        for (v, _) in p.fields.iter().filter(|(v, _)| !v.is_empty()) {
            predicted += 1;
            if let Some(run) = find_run(&vals, &used, v) {
                correct += 1;
                matched += run.len();
                used[run].fill(true);
            }
        }
    }
    let ratio = |a: usize, b: usize| if b == 0 { 0.0 } else { a as f64 / b as f64 };
    let (p, r) = (ratio(correct, predicted), ratio(matched, values));
    let f = if p + r == 0.0 {
        0.0
    } else {
        2.0 * p * r / (p + r)
    };
    [p, r, f]
}

/// First run of adjacent unused values that, joined by a space, equals `v`.
fn find_run(vals: &[&str], used: &[bool], v: &str) -> Option<std::ops::Range<usize>> {
    for start in 0..vals.len() {
        let mut joined = String::new();
        for end in start..vals.len() {
            if used[end] || joined.len() >= v.len() {
                break;
            }
            if end > start {
                joined.push(' ');
            }
            joined.push_str(vals[end]);
            if joined == v {
                return Some(start..end + 1);
            }
        }
    }
    None
}

/// Frequency buckets of ground-truth groups (#93): most events per group, label.
const BUCKETS: [(usize, &str); 4] = [
    (1, "1"),
    (10, "2-10"),
    (100, "11-100"),
    (usize::MAX, ">100"),
];

/// Ground-truth groups of one frequency bucket and what the clusters did to them. A group is
/// `merged` if a cluster holding its lines also holds other groups' lines, `split` if its lines
/// are in several clusters (both at once is possible), `exact` if neither.
#[derive(Debug, Default, Clone, PartialEq)]
struct Bucket {
    groups: usize,
    exact: usize,
    merged: usize,
    split: usize,
}

/// Merged rare groups: ground-truth template, predicted template it went into.
type Merges = Vec<(String, String)>;

/// Per bucket of [`BUCKETS`], by cluster identity; and per merged rare group (≤ 10 events)
/// its ground-truth template with the predicted one it went into.
fn breakdown(pred: &[Prediction], truth: &[Truth]) -> (Vec<Bucket>, Merges) {
    let truth_groups = groups(truth.iter().map(|t| t.template.as_str()));
    let pred_groups = groups(pred.iter().map(|p| p.cluster.as_str()));
    let index = |gs: &[Vec<usize>]| {
        let mut of = vec![0; truth.len()];
        for (g, lines) in gs.iter().enumerate() {
            lines.iter().for_each(|&i| of[i] = g);
        }
        of
    };
    let (truth_of, pred_of) = (index(&truth_groups), index(&pred_groups));
    let mut buckets = vec![Bucket::default(); BUCKETS.len()];
    let mut examples = Vec::new();
    for (g, lines) in truth_groups.iter().enumerate() {
        let b = BUCKETS
            .iter()
            .position(|(max, _)| lines.len() <= *max)
            .unwrap();
        let mut clusters: Vec<usize> = lines.iter().map(|&i| pred_of[i]).collect();
        clusters.sort_unstable();
        clusters.dedup();
        let other = clusters
            .iter()
            .find(|&&c| pred_groups[c].iter().any(|&i| truth_of[i] != g));
        let bucket = &mut buckets[b];
        bucket.groups += 1;
        bucket.split += usize::from(clusters.len() > 1);
        bucket.merged += usize::from(other.is_some());
        bucket.exact += usize::from(clusters.len() == 1 && other.is_none());
        if let (Some(&c), true) = (other, lines.len() <= 10) {
            let into = &pred[pred_groups[c][0]].template;
            examples.push((truth[lines[0]].template.clone(), into.clone()));
        }
    }
    (buckets, examples)
}

/// Prints the breakdown of all datasets, with a few examples of merged rare groups each.
fn diagnose(rows: &[(String, Vec<Bucket>, Merges)]) {
    println!("\nRare templates (#93): exact/groups per ground-truth group size, (merged, split)");
    print!("{:<12}", "Dataset");
    for (_, label) in BUCKETS {
        print!("{:>22}", format!("{label} events"));
    }
    println!();
    let mut total = vec![Bucket::default(); BUCKETS.len()];
    let cell = |b: &Bucket| format!("{}/{} ({}, {})", b.exact, b.groups, b.merged, b.split);
    for (name, buckets, _) in rows {
        print!("{name:<12}");
        for (t, b) in total.iter_mut().zip(buckets) {
            print!("{:>22}", cell(b));
            t.groups += b.groups;
            t.exact += b.exact;
            t.merged += b.merged;
            t.split += b.split;
        }
        println!();
    }
    print!("{:<12}", "Total");
    total.iter().for_each(|b| print!("{:>22}", cell(b)));
    println!("\n\nMerged rare groups (ground truth -> predicted), up to 3 per dataset:");
    for (name, _, examples) in rows {
        for (t, p) in examples.iter().take(3) {
            println!("  {name}: {t}\n  {:width$}  -> {p}", "", width = name.len());
        }
    }
}

/// A loaded dataset: lines, ground truth, expected type per ground-truth header column.
type Dataset = (Vec<String>, Vec<Truth>, Vec<Option<&'static str>>);

fn load(dir: &Path) -> Result<Dataset, String> {
    let name = dir.file_name().unwrap().to_string_lossy();
    let [log, csv] = loghub_inputs(dir);
    let file = File::open(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let mut lines = Vec::new();
    for line in Lines::new(BufReader::new(file), DEFAULT_MAX_LINE_LEN) {
        let line = line.map_err(|e| e.to_string())?;
        lines.push(String::from_utf8_lossy(&line.bytes).into_owned());
    }

    let mut reader = csv::Reader::from_path(&csv).map_err(|e| format!("{}: {e}", csv.display()))?;
    let headers = reader.headers().map_err(|e| e.to_string())?.clone();
    let col = |h: &str| {
        headers
            .iter()
            .position(|x| x == h)
            .ok_or(format!("{name}: no column {h}"))
    };
    let (content, template) = (col("Content")?, col("EventTemplate")?);
    let header: Vec<usize> = (0..headers.len())
        .filter(|&i| !NOT_HEADER.contains(&&headers[i]))
        .collect();
    let types = EXPECTED_TYPES
        .iter()
        .find(|(d, _)| *d == name)
        .map_or(&[][..], |(_, t)| t);
    let expected = header
        .iter()
        .map(|&i| {
            types
                .iter()
                .find(|(c, _)| *c == &headers[i])
                .map(|(_, t)| *t)
        })
        .collect();
    let mut truth = Vec::new();
    for row in reader.records() {
        let row = row.map_err(|e| e.to_string())?;
        truth.push(Truth {
            content: row[content].to_string(),
            template: row[template].to_string(),
            header: header.iter().map(|&i| norm_field(&row[i])).collect(),
        });
    }
    if lines.len() != truth.len() {
        return Err(format!(
            "{name}: {} log lines but {} ground-truth rows",
            lines.len(),
            truth.len()
        ));
    }
    Ok((lines, truth, expected))
}

fn loghub_inputs(dir: &Path) -> [PathBuf; 2] {
    let name = dir.file_name().unwrap().to_string_lossy();
    [
        dir.join(format!("{name}_2k.log")),
        dir.join(format!("{name}_2k.log_structured_corrected.csv")),
    ]
}

/// Metrics of the hard corpus (`benchmarks/corpus`), per ground-truth event:
/// - **EA** event accuracy: an event with exactly the same line span exists (multiline accuracy)
/// - **RA** raw accuracy: EA and the raw/structured decision agrees
/// - **XA** exact accuracy: RA and, for structured events, every expected field value is among
///   the detected header fields and the message equals
/// - **SXA** strict exact accuracy: unique line span, correct raw decision, and for structured
///   events, the same message and the same sequence of present fields
const CORPUS_METRICS: [&str; 3] = ["EA", "RA", "XA"];

/// One ground-truth event of the corpus, or one predicted event in the same shape.
#[derive(Debug, PartialEq)]
struct CorpusEvent {
    /// First and last line, 1-based, inclusive.
    lines: [u64; 2],
    raw: bool,
    fields: Vec<(String, &'static str)>,
    has_other_values: bool,
    message: String,
}

fn corpus_truth(text: &str) -> Result<Vec<CorpusEvent>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let v: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        let Some(lines) = v.get("lines") else {
            continue; // description
        };
        let num = |i: usize| lines[i].as_u64().ok_or(format!("bad lines: {line}"));
        let str_of = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
        out.push(CorpusEvent {
            lines: [num(0)?, num(1)?],
            raw: v["raw"].as_bool().ok_or(format!("no raw: {line}"))?,
            fields: v["fields"]
                .as_array()
                .map(|a| a.iter().map(|f| (norm_field(&str_of(f)), "")).collect())
                .unwrap_or_default(),
            has_other_values: false,
            message: norm(&str_of(&v["message"])),
        });
    }
    Ok(out)
}

fn corpus_predict(data: Vec<u8>) -> Vec<CorpusEvent> {
    let (structure, events, _) = run(data.clone());
    events
        .iter()
        .map(|e| {
            let span = &data[e.span.offset as usize..][..e.span.len as usize];
            let newlines = span.iter().filter(|&&b| b == b'\n').count() as u64;
            let (message, fields) = parts(&structure, e);
            let has_non_text_fields = e.schema.is_some_and(|id| {
                let message_index = structure.schemas[id].message;
                e.values.iter().enumerate().any(|(i, value)| {
                    Some(i) != message_index
                        && matches!(value, Some(v) if !matches!(v, Value::Str(_)))
                })
            });
            CorpusEvent {
                lines: [e.span.line, e.span.line + newlines],
                raw: e.schema.is_none(),
                fields,
                has_other_values: has_non_text_fields || !e.extra.is_empty(),
                message: norm(&message.unwrap_or_default()),
            }
        })
        .collect()
}

/// Consume each expected value once in order. A compound timestamp may also
/// cover consecutive annotated components, as in the header benchmark.
fn strict_fields_match(
    predicted: &[(String, &'static str)],
    mut expected: &[(String, &'static str)],
) -> bool {
    for (value, ty) in predicted {
        if expected.first().is_some_and(|(first, _)| first == value) {
            expected = &expected[1..];
        } else if *ty == "timestamp" && value.contains(' ') {
            for part in value.split(' ') {
                let Some(((first, _), rest)) = expected.split_first() else {
                    return false;
                };
                if part != first {
                    return false;
                }
                expected = rest;
            }
        } else {
            return false;
        }
    }
    expected.is_empty()
}

fn corpus_scores(pred: &[CorpusEvent], truth: &[CorpusEvent]) -> ([f64; 3], f64) {
    let (mut ea, mut ra, mut xa, mut sxa) = (0, 0, 0, 0);
    for t in truth {
        let mut matches = pred.iter().filter(|p| p.lines == t.lines);
        let Some(p) = matches.next() else {
            continue;
        };
        ea += 1;
        if p.raw != t.raw {
            continue;
        }
        ra += 1;
        if t.raw {
            xa += 1;
            sxa += usize::from(matches.next().is_none());
        } else if p.message == t.message {
            let offered = offered(&p.fields);
            xa += usize::from(
                t.fields
                    .iter()
                    .all(|(f, _)| offered.iter().any(|(v, _)| v == f)),
            );
            sxa += usize::from(
                matches.next().is_none()
                    && !p.has_other_values
                    && strict_fields_match(&p.fields, &t.fields),
            );
        }
    }
    let n = truth.len().max(1) as f64;
    (
        [ea as f64 / n, ra as f64 / n, xa as f64 / n],
        sxa as f64 / n,
    )
}

#[derive(Default)]
struct CorpusResults {
    legacy: Vec<(String, Vec<f64>)>,
    strict: Vec<(String, Vec<f64>)>,
}

fn corpus_results(dir: &Path) -> Result<CorpusResults, String> {
    let mut logs: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .collect();
    logs.sort();
    let mut out = CorpusResults::default();
    for log in logs {
        let truth_path = log.with_extension("truth.jsonl");
        let annotation = fs::read_to_string(&truth_path)
            .map_err(|e| format!("{}: {e}", truth_path.display()))?;
        let truth = corpus_truth(&annotation)?;
        let metadata: serde_json::Value =
            serde_json::from_str(annotation.lines().next().unwrap_or("{}"))
                .map_err(|e| format!("{}: {e}", truth_path.display()))?;
        let data = fs::read(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        let name = log.file_stem().unwrap().to_string_lossy().into_owned();
        let (legacy, strict) = corpus_scores(&corpus_predict(data), &truth);
        if metadata["fields_complete"] != false {
            out.strict.push((name.clone(), vec![strict]));
        }
        out.legacy.push((name, legacy.to_vec()));
    }
    Ok(out)
}

/// Baseline rows by dataset. Every row must have `columns` scores in `0..=1` and a unique name
/// (#75): a broken baseline must not pass the regression check by having nothing to compare.
fn parse_baseline(text: &str, columns: usize) -> Result<HashMap<String, Vec<f64>>, String> {
    let mut rows = HashMap::new();
    for l in text.lines().skip(1).filter(|l| !l.trim().is_empty()) {
        let mut cols = l.split('\t');
        let name = cols.next().unwrap_or_default().to_string();
        let v: Vec<f64> = cols
            .map(|c| {
                c.parse()
                    .map_err(|_| format!("bad score {c:?} in row {name:?}"))
            })
            .collect::<Result<_, _>>()?;
        if v.len() != columns || v.iter().any(|x| !(0.0..=1.0).contains(x)) {
            return Err(format!("row {name:?}: expected {columns} scores in 0..=1"));
        }
        if rows.insert(name.clone(), v).is_some() {
            return Err(format!("duplicate row {name:?}"));
        }
    }
    Ok(rows)
}

/// Adds the average row, prints the table with deltas to the baseline, saves it on `save`.
/// Returns whether any metric regressed, or the results cannot be compared: a missing or broken
/// baseline, or datasets missing from or not yet in it (#75).
fn report(
    metrics: &[&str],
    mut results: Vec<(String, Vec<f64>)>,
    baseline_path: &Path,
    save: bool,
    json: &mut Option<report_json::Report>,
) -> bool {
    let mut avg = vec![0.0; metrics.len()];
    for (_, r) in &results {
        for (a, v) in avg.iter_mut().zip(r) {
            *a += v / results.len() as f64;
        }
    }
    results.push(("Average".into(), avg));
    let raw = json.as_ref().map(|_| results.clone());
    for (_, r) in &mut results {
        r.iter_mut().for_each(|v| *v = round4(*v));
    }

    let mut problems = Vec::new();
    let mut problem = |msg: String| {
        eprintln!("{}: {msg}", baseline_path.display());
        problems.push(msg);
    };
    let baseline = fs::read_to_string(baseline_path)
        .map_err(|e| e.to_string())
        .and_then(|t| parse_baseline(&t, metrics.len()))
        .unwrap_or_else(|e| {
            problem(e);
            HashMap::new()
        });
    for name in baseline.keys() {
        if !results.iter().any(|(n, _)| n == name) {
            problem(format!("dataset {name} is in the baseline but was not run"));
        }
    }
    for (name, r) in &results {
        if !baseline.contains_key(name) {
            problem(format!(
                "dataset {name} is not in the baseline; accept it with --save"
            ));
        }
        if r.iter().any(|v| !(0.0..=1.0).contains(v)) {
            problem(format!("dataset {name}: score outside 0..=1 {r:?}"));
        }
    }
    let mut regressed = !problems.is_empty();
    print!("{:<12}", "Dataset");
    for m in metrics {
        print!("{m:>18}");
    }
    println!();
    for (name, r) in &results {
        print!("{name:<12}");
        for (i, v) in r.iter().enumerate() {
            let delta = baseline.get(name).map(|b| v - b[i]).unwrap_or(0.0);
            regressed |= delta < -1e-9;
            match delta {
                d if d.abs() < 1e-9 => print!("{v:>18.4}"),
                d => print!("{:>18}", format!("{v:.4} ({d:+.4})")),
            }
        }
        println!();
    }

    if save {
        let mut out = format!("dataset\t{}\n", metrics.join("\t"));
        for (name, r) in &results {
            let cols: Vec<String> = r.iter().map(|v| format!("{v:.4}")).collect();
            writeln!(out, "{name}\t{}", cols.join("\t")).unwrap();
        }
        fs::write(baseline_path, out).unwrap();
        println!("Saved {}", baseline_path.display());
    }
    if regressed {
        eprintln!("Regression against {}", baseline_path.display());
    }
    if let Some((json, raw)) = json.as_mut().zip(raw) {
        json.table(
            baseline_path,
            metrics,
            &results,
            &raw,
            &baseline,
            (problems, regressed),
        );
    }
    regressed
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

/// Headerless logs (#92): only the ground-truth messages of a Loghub dataset, one per line. No
/// threshold was chosen on them. There is no header to find, so every schema is false.
/// - **AB** abstention: share of lines without a schema
/// - **HGA** grouping accuracy of the lines by template id (#96)
const HEADERLESS_METRICS: [&str; 2] = ["AB", "HGA"];

fn headerless(truth: &[Truth]) -> Vec<f64> {
    let data: Vec<&str> = truth.iter().map(|t| t.content.as_str()).collect();
    let (_, events, _) = run(data.join("\n").into_bytes());
    // A line that became a continuation of another is a group of its own.
    let mut keys: Vec<String> = (0..truth.len()).map(|i| format!("line {i}")).collect();
    let mut raw = 0;
    for e in events {
        raw += usize::from(e.schema.is_none());
        if let Some(t) = e.template {
            keys[e.span.line as usize - 1] = format!("template {t}");
        }
    }
    let predicted = groups(keys.iter().map(String::as_str));
    let expected = groups(truth.iter().map(|t| t.template.as_str()));
    let ok: usize = predicted
        .iter()
        .filter(|g| expected.contains(g))
        .map(Vec::len)
        .sum();
    let n = truth.len() as f64;
    vec![raw as f64 / n, ok as f64 / n]
}

const PARAMETER_METRICS: [&str; 5] = ["PTA", "PGA", "SP", "SR", "SF1"];

struct AnnotatedMessage {
    message: String,
    template: String,
    spans: Vec<Range<usize>>,
}

/// Mark variable values with double braces. The markers themselves consume no bytes.
fn annotated_message(line: &str) -> Result<AnnotatedMessage, &'static str> {
    let mut result = AnnotatedMessage {
        message: String::new(),
        template: String::new(),
        spans: Vec::new(),
    };
    let mut rest = line;
    while let Some((literal, suffix)) = rest.split_once("{{") {
        if literal.contains("}}") {
            return Err("unmatched closing marker");
        }
        let (parameter, tail) = suffix.split_once("}}").ok_or("unclosed parameter")?;
        if parameter.is_empty() || parameter.contains("{{") {
            return Err("empty or nested parameter");
        }
        result.message += literal;
        result.template += literal;
        let start = result.message.len();
        result.message += parameter;
        result.spans.push(start..result.message.len());
        result.template += "<*>";
        rest = tail;
    }
    if rest.contains("}}") {
        return Err("unmatched closing marker");
    }
    result.message += rest;
    result.template += rest;
    Ok(result)
}

fn parameter_scores(annotations: &[AnnotatedMessage]) -> Vec<f64> {
    let mut miner = drain::Drain::default();
    let ids: Vec<_> = annotations
        .iter()
        .map(|row| miner.add(&row.message))
        .collect();
    let templates: Vec<_> = miner.templates().iter().map(drain::text).collect();
    let mut exact_templates = 0;
    let (mut correct_spans, mut predicted_spans, mut expected_spans) = (0, 0, 0);
    for (row, id) in annotations.iter().zip(ids.iter().copied()) {
        exact_templates += usize::from(id.is_some_and(|id| templates[id] == row.template));
        let prediction = id
            .and_then(|id| miner.params(id, &row.message))
            .unwrap_or_default();
        predicted_spans += prediction.len();
        expected_spans += row.spans.len();
        let mut unmatched = row.spans.clone();
        for span in prediction {
            if let Some(position) = unmatched.iter().position(|expected| *expected == span) {
                correct_spans += 1;
                unmatched.swap_remove(position);
            }
        }
    }
    let cluster_keys: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(line, id)| match id {
            Some(id) => format!("template {id}"),
            None => format!("line {line}"),
        })
        .collect();
    let predicted_groups = groups(cluster_keys.iter().map(String::as_str));
    let expected_groups = groups(annotations.iter().map(|row| row.template.as_str()));
    let grouped_lines: usize = predicted_groups
        .iter()
        .filter(|group| expected_groups.contains(group))
        .map(Vec::len)
        .sum();
    let ratio = |correct: usize, total: usize| correct as f64 / total.max(1) as f64;
    let spans = if predicted_spans + expected_spans == 0 {
        [1.0; 3]
    } else {
        [
            ratio(correct_spans, predicted_spans),
            ratio(correct_spans, expected_spans),
            ratio(2 * correct_spans, predicted_spans + expected_spans),
        ]
    };
    vec![
        ratio(exact_templates, annotations.len()),
        ratio(grouped_lines, annotations.len()),
        spans[0],
        spans[1],
        spans[2],
    ]
}

fn parameter_results(dir: &Path) -> Result<Vec<(String, Vec<f64>)>, String> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .map_err(|error| format!("{}: {error}", dir.display()))?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "txt"))
        .collect();
    paths.sort();
    if paths.is_empty() {
        return Err(format!("{}: no annotated datasets", dir.display()));
    }
    paths
        .iter()
        .map(|path| {
            let contents =
                fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
            let annotations = contents
                .lines()
                .enumerate()
                .filter(|(_, line)| !line.trim().is_empty())
                .map(|(i, line)| {
                    annotated_message(line)
                        .map_err(|error| format!("{}:{}: {error}", path.display(), i + 1))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if annotations.is_empty() {
                return Err(format!("{}: empty annotated dataset", path.display()));
            }
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            Ok((name, parameter_scores(&annotations)))
        })
        .collect()
}

fn run_benchmark(
    root: &Path,
    save: bool,
    diagnose_rare: bool,
    json: &mut Option<report_json::Report>,
) -> Result<bool, String> {
    println!("Hard corpus (benchmarks/corpus)");
    let corpus = corpus_results(&root.join("corpus"))?;
    let mut regressed = report(
        &CORPUS_METRICS,
        corpus.legacy,
        &root.join("corpus-baseline.tsv"),
        save,
        json,
    );
    println!("\nHard corpus with complete field annotations");
    regressed |= report(
        &["SXA"],
        corpus.strict,
        &root.join("corpus-strict-baseline.tsv"),
        save,
        json,
    );

    println!("\nParameter spans (benchmarks/params)");
    let parameter_results = parameter_results(&root.join("params"))?;
    regressed |= report(
        &PARAMETER_METRICS,
        parameter_results,
        &root.join("params-baseline.tsv"),
        save,
        json,
    );

    let data = root.join("data/loghub-2k");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&data)
        .map_err(|e| {
            format!(
                "{}: {e}\nRun benchmarks/fetch-loghub.sh first.",
                data.display()
            )
        })?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();

    let mut results = Vec::new();
    let mut rare = Vec::new();
    let mut no_header = Vec::new();
    for dir in &dirs {
        let (lines, truth, expected) = load(dir)?;
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let pred = predict(&lines);
        let [ma, ga, fga, pa, fta, cga, cfga] = evaluate(&pred, &truth);
        let [fa, ta] = field_metrics(&pred, &truth, &expected);
        let [fp, fr, ff1] = field_matching(&pred, &truth);
        no_header.push((name.clone(), headerless(&truth)));
        if diagnose_rare {
            let (buckets, examples) = breakdown(&pred, &truth);
            rare.push((name.clone(), buckets, examples));
        }
        results.push((
            name,
            vec![ma, ga, fga, pa, fta, fa, ta, cga, cfga, fp, fr, ff1],
        ));
    }
    println!("\nLoghub-2.0");
    regressed |= report(&METRICS, results, &root.join("baseline.tsv"), save, json);
    println!("\nLoghub-2.0 messages without header");
    regressed |= report(
        &HEADERLESS_METRICS,
        no_header,
        &root.join("headerless-baseline.tsv"),
        save,
        json,
    );
    if diagnose_rare {
        diagnose(&rare);
    }

    Ok(regressed)
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (save, check, diagnose_rare) = (
        args.iter().any(|a| a == "--save"),
        args.iter().any(|a| a == "--check"),
        args.iter().any(|a| a == "--diagnose"),
    );
    let json_path = match args.iter().position(|a| a == "--json") {
        Some(i) => match args
            .get(i + 1)
            .filter(|path| !path.to_string_lossy().starts_with('-'))
        {
            Some(path) => Some(Path::new(path)),
            None => {
                eprintln!("--json requires an output path");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("benchmarks");
    let mut json = json_path.map(|_| report_json::Report::default());
    let result = run_benchmark(&root, save, diagnose_rare, &mut json);
    if let Err(error) = &result {
        eprintln!("{error}");
    }
    if let Some((path, json)) = json_path.zip(json)
        && let Err(error) = json.write(path, &root, &result, check)
    {
        eprintln!("{}: {error}", path.display());
        return ExitCode::FAILURE;
    }
    match result {
        Ok(regressed) if !check || !regressed => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(template: &str) -> Prediction {
        Prediction {
            message: template.into(),
            template: template.into(),
            cluster: template.into(),
            fields: Vec::new(),
        }
    }

    fn t(template: &str) -> Truth {
        Truth {
            content: template.into(),
            template: template.into(),
            header: Vec::new(),
        }
    }

    #[test]
    fn perfect_prediction_scores_one() {
        let truth = [t("a <*>"), t("b"), t("a <*>")];
        let pred = [p("a <*>"), p("b"), p("a <*>")];
        assert_eq!(evaluate(&pred, &truth), [1.0; 7]);
    }

    #[test]
    fn grouping_is_independent_of_template_text() {
        // Same partition, different template strings: GA/FGA perfect, PA/FTA zero.
        let truth = [t("a <*>"), t("b"), t("a <*>")];
        let pred = [p("x"), p("y"), p("x")];
        let [_, ga, fga, pa, fta, ..] = evaluate(&pred, &truth);
        assert_eq!((ga, fga, pa, fta), (1.0, 1.0, 0.0, 0.0));
    }

    #[test]
    fn merged_groups_are_wrong() {
        // Everything in one group: compresses perfectly, but no group is correct.
        let truth = [t("a"), t("b"), t("b")];
        let pred = [p("*"), p("*"), p("*")];
        let [_, ga, fga, ..] = evaluate(&pred, &truth);
        assert_eq!((ga, fga), (0.0, 0.0));
    }

    #[test]
    fn split_groups_count_partially() {
        // Group "b" split in two; group "a" correct.
        let truth = [t("a"), t("b"), t("b")];
        let pred = [p("a"), p("b1"), p("b2")];
        let [_, ga, fga, ..] = evaluate(&pred, &truth);
        assert!((ga - 1.0 / 3.0).abs() < 1e-9);
        // 1 correct of 3 predicted, 1 of 2 truth groups.
        assert!((fga - f1(1, 3, 2)).abs() < 1e-9);
    }

    #[test]
    fn clusters_with_equal_text_are_separate_groups() {
        // Two templates render the same text: one group by text, two by template id.
        let truth = [t("a"), t("a")];
        let mut pred = [p("a"), p("a")];
        pred[1].cluster = "other".into();
        let [_, ga, fga, _, fta, cga, cfga] = evaluate(&pred, &truth);
        assert_eq!((ga, fga, fta), (1.0, 1.0, 1.0));
        assert_eq!((cga, cfga), (0.0, 0.0));
    }

    #[test]
    fn rare_groups_merged_and_split() {
        let pc = |template: &str, cluster: &str| Prediction {
            cluster: cluster.into(),
            ..p(template)
        };
        // Truth: `a` ×12, `r` ×1 (rare), `s` ×2. Clusters: `r` merged into a's cluster `A`,
        // `s` split over `S1`, `S2`.
        let mut truth: Vec<Truth> = (0..12).map(|_| t("a")).collect();
        truth.extend([t("r"), t("s"), t("s")]);
        let mut pred: Vec<Prediction> = (0..12).map(|_| pc("a <*>", "A")).collect();
        pred.extend([pc("a <*>", "A"), pc("s", "S1"), pc("s", "S2")]);
        let (buckets, examples) = breakdown(&pred, &truth);
        let b = |groups, exact, merged, split| Bucket {
            groups,
            exact,
            merged,
            split,
        };
        assert_eq!(
            buckets,
            [b(1, 0, 1, 0), b(1, 0, 0, 1), b(1, 0, 1, 0), b(0, 0, 0, 0)]
        );
        assert_eq!(examples, [("r".to_string(), "a <*>".to_string())]);
    }

    #[test]
    fn whitespace_is_normalized() {
        let truth = [Truth {
            content: "x  y ".into(),
            template: "a <*>".into(),
            header: Vec::new(),
        }];
        let pred = [Prediction {
            message: "x y".into(),
            template: " a  <*>".into(),
            cluster: String::new(),
            fields: Vec::new(),
        }];
        let [ma, _, _, pa, ..] = evaluate(&pred, &truth);
        assert_eq!((ma, pa), (1.0, 1.0));
    }

    #[test]
    fn baseline_roundtrip() {
        let head = "dataset\tMA\tGA\n";
        let b = parse_baseline(&format!("{head}HDFS\t0.1\t0.2\nBGL\t1\t0\n"), 2).unwrap();
        assert_eq!(b["HDFS"], vec![0.1, 0.2]);
        for bad in [
            "old\t1\n",
            "x\t0.5\tNaN\n",
            "x\t0.5\t1.5\n",
            "x\t1\t1\nx\t1\t1\n",
        ] {
            assert!(
                parse_baseline(&format!("{head}{bad}"), 2).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn field_normalization() {
        assert_eq!(norm_field("20883.0"), "20883");
        assert_eq!(norm_field("081109"), "81109");
        assert_eq!(norm_field("0"), "0");
        assert_eq!(norm_field("1.0"), "1");
        assert_eq!(norm_field("2.0.1"), "2.0.1");
        assert_eq!(norm_field("Jun  14"), "Jun 14");
    }

    #[test]
    fn field_and_type_accuracy() {
        let truth = |header: &[&str]| Truth {
            content: String::new(),
            template: String::new(),
            header: header.iter().map(|h| norm_field(h)).collect(),
        };
        let pred = |fields: &[(&str, &'static str)]| Prediction {
            message: String::new(),
            template: String::new(),
            cluster: String::new(),
            fields: fields.iter().map(|(v, t)| (v.to_string(), *t)).collect(),
        };
        // Columns: Time (timestamp expected), Pid (int expected), Host (no type), Empty.
        let expected = [Some("timestamp"), Some("int"), None, None];
        let t = [
            truth(&["15:16:01", "42.0", "combo", ""]),
            truth(&["15:16:02", "7", "combo", ""]),
        ];
        let p = [
            pred(&[
                ("Jun 14 15:16:01", "timestamp"),
                ("15:16:01", "timestamp"),
                ("42", "int"),
                ("combo", "string"),
            ]),
            pred(&[("15:16:02", "string"), ("combo", "string")]),
        ];
        // FA: 5 of 6 non-empty values found. TA: 2 of 4 typed values have the right type.
        assert_eq!(field_metrics(&p, &t, &expected), [5.0 / 6.0, 0.5]);
    }

    #[test]
    fn one_to_one_field_matching() {
        let truth = |header: &[&str]| Truth {
            content: String::new(),
            template: String::new(),
            header: header.iter().map(|h| norm_field(h)).collect(),
        };
        let pred = |fields: &[&str]| Prediction {
            message: String::new(),
            template: String::new(),
            cluster: String::new(),
            fields: fields.iter().map(|v| (norm_field(v), "string")).collect(),
        };
        let t = [
            // Compound timestamp over three columns, one extra field, order swapped.
            truth(&["Jun", "14", "15:16:01", "host", ""]),
            // Duplicated value: matched once. Missing field: `b` never found.
            truth(&["a", "b"]),
            // Leading zeros per part: `081109 203615` covers both columns.
            truth(&["081109", "203615"]),
        ];
        let p = [
            pred(&["host", "Jun 14 15:16:01", "extra"]),
            pred(&["a", "a"]),
            pred(&["081109 203615"]),
        ];
        let [fp, fr, ff1] = field_matching(&p, &t);
        // Correct: host, timestamp, a, 081109 203615 = 4 of 6 predicted.
        // Matched values: 4 + 1 + 2 = 7 of 8.
        assert!((fp - 4.0 / 6.0).abs() < 1e-9);
        assert!((fr - 7.0 / 8.0).abs() < 1e-9);
        assert!((ff1 - 2.0 * fp * fr / (fp + fr)).abs() < 1e-9);
    }

    #[test]
    fn annotation_keeps_offsets_in_original_utf8_bytes() {
        let row = annotated_message("Événement ({{Åsa B.}}) id={{12001}}.").unwrap();
        assert_eq!(row.message, "Événement (Åsa B.) id=12001.");
        assert_eq!(row.template, "Événement (<*>) id=<*>.");
        assert_eq!(row.spans[0].start, "Événement (".len());
        assert_eq!(&row.message[row.spans[0].clone()], "Åsa B.");
        assert_eq!(&row.message[row.spans[1].clone()], "12001");
        for invalid in ["{{}}", "{{a", "a}}", "{{a{{b}}}}"] {
            assert!(annotated_message(invalid).is_err());
        }
    }

    #[test]
    fn parameter_scores_credit_exact_spans_and_empty_span_sets() {
        let positives = [
            "Finished job {{10021}} on worker",
            "Finished job {{24017}} on worker",
            "Finished job {{36947}} on worker",
        ]
        .map(|line| annotated_message(line).unwrap());
        assert_eq!(parameter_scores(&positives), [1.0; 5]);
        let controls = ["Listener ready"; 3].map(|line| annotated_message(line).unwrap());
        assert_eq!(parameter_scores(&controls), [1.0; 5]);
    }

    #[test]
    fn corpus_metrics() {
        let ev = |lines: [u64; 2], raw: bool, msg: &str| CorpusEvent {
            lines,
            raw,
            fields: if raw {
                vec![]
            } else {
                vec![("INFO".into(), "")]
            },
            has_other_values: false,
            message: msg.into(),
        };
        let truth = corpus_truth(
            "{\"description\": \"x\"}\n\
             {\"lines\": [1, 3], \"raw\": false, \"fields\": [\"INFO\"], \"message\": \"a  b\"}\n\
             {\"lines\": [4, 4], \"raw\": true}\n\
             {\"lines\": [5, 5], \"raw\": false, \"fields\": [\"INFO\"], \"message\": \"c\"}\n\
             {\"lines\": [6, 6], \"raw\": false, \"fields\": [\"INFO\"], \"message\": \"d\"}",
        )
        .unwrap();
        assert_eq!(truth[0], ev([1, 3], false, "a b"));
        let pred = [
            ev([1, 3], false, "a b"), // exact
            ev([4, 4], false, "x"),   // span ok, should be raw
            ev([5, 5], false, "x"),   // span and raw ok, wrong message
            ev([6, 7], false, "d"),   // wrong span
        ];
        assert_eq!(corpus_scores(&pred, &truth), ([0.75, 0.5, 0.25], 0.25));
    }

    #[test]
    fn corpus_strict_accuracy_checks_order_counts_and_unique_spans() {
        let truth = corpus_truth(
            r#"{"lines": [1, 1], "raw": false, "fields": ["2026-12-04", "12:00:00", "INFO", "svc"], "message": "started"}"#,
        )
        .unwrap();
        let event = |fields: &[(&str, &'static str)], has_other_values| CorpusEvent {
            lines: [1, 1],
            raw: false,
            fields: fields.iter().map(|(v, ty)| ((*v).into(), *ty)).collect(),
            has_other_values,
            message: "started".into(),
        };
        let timestamp = ("2026-12-04 12:00:00", "timestamp");
        let level = ("INFO", "level");
        let service = ("svc", "string");
        let good = || event(&[timestamp, level, service], false);
        assert_eq!(corpus_scores(&[good()], &truth), ([1.0; 3], 1.0));
        for prediction in [
            vec![event(&[timestamp, level, service, level], false)],
            vec![event(&[timestamp, service, level], false)],
            vec![event(&[timestamp, level, service], true)],
            vec![good(), good()],
        ] {
            assert_eq!(corpus_scores(&prediction, &truth), ([1.0; 3], 0.0));
        }
    }
}

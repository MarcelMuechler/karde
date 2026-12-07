//! Scoring of the hard corpus.

use std::fs;
use std::path::{Path, PathBuf};

use loglens::model::Value;

use super::{norm, norm_field, offered, parts, run};

/// Metrics of the hard corpus (`benchmarks/corpus`), per ground-truth event:
/// - **EA** event accuracy: an event with exactly the same line span exists (multiline accuracy)
/// - **RA** raw accuracy: EA and the raw/structured decision agrees
/// - **XA** exact accuracy: RA and, for structured events, every expected field value is among
///   the detected header fields and the message equals
/// - **SXA** strict exact accuracy: unique line span, correct raw decision, and for structured
///   events, the same message and the same sequence of present fields
pub(super) const CORPUS_METRICS: [&str; 3] = ["EA", "RA", "XA"];

/// One ground-truth event of the corpus, or one predicted event in the same shape.
#[derive(Debug, PartialEq)]
pub(super) struct CorpusEvent {
    /// First and last line, 1-based, inclusive.
    lines: [u64; 2],
    raw: bool,
    fields: Vec<(String, &'static str)>,
    has_other_values: bool,
    message: String,
}

pub(super) fn corpus_truth(text: &str) -> Result<Vec<CorpusEvent>, String> {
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

pub(super) fn corpus_predict(data: Vec<u8>) -> Vec<CorpusEvent> {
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
pub(super) fn strict_fields_match(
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

pub(super) fn corpus_scores(pred: &[CorpusEvent], truth: &[CorpusEvent]) -> ([f64; 3], f64) {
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
pub(super) struct CorpusResults {
    pub(super) legacy: Vec<(String, Vec<f64>)>,
    pub(super) strict: Vec<(String, Vec<f64>)>,
}

pub(super) fn corpus_results(dir: &Path) -> Result<CorpusResults, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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

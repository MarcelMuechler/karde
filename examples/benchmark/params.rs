//! Scoring of annotated parameter spans.

use std::fs;
use std::ops::Range;
use std::path::Path;

use loglens::drain;

use super::groups;

pub(super) const PARAMETER_METRICS: [&str; 5] = ["PTA", "PGA", "SP", "SR", "SF1"];

pub(super) struct AnnotatedMessage {
    message: String,
    template: String,
    spans: Vec<Range<usize>>,
}

/// Mark variable values with double braces. The markers themselves consume no bytes.
pub(super) fn annotated_message(line: &str) -> Result<AnnotatedMessage, &'static str> {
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

pub(super) fn parameter_scores(annotations: &[AnnotatedMessage]) -> Vec<f64> {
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

pub(super) fn parameter_results(dir: &Path) -> Result<Vec<(String, Vec<f64>)>, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}

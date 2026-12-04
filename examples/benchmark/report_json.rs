use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use super::{loghub_inputs, round4};

type Rows = [(String, Vec<f64>)];

#[derive(Default)]
pub(super) struct Report {
    tables: Vec<Value>,
    inputs: BTreeSet<PathBuf>,
}

impl Report {
    pub(super) fn table(
        &mut self,
        baseline_path: &Path,
        metrics: &[&str],
        results: &Rows,
        raw: &Rows,
        baseline: &HashMap<String, Vec<f64>>,
        status: (Vec<String>, bool),
    ) {
        let suite = baseline_path.file_name().unwrap().to_string_lossy();
        let (problems, regressed) = status;
        let mut rows = Vec::new();
        for ((dataset, scores), (_, raw_scores)) in results.iter().zip(raw) {
            if dataset != "Average" {
                self.inputs.extend(input_paths(&suite, dataset));
            }
            let measurements = metrics
                .iter()
                .zip(scores.iter().zip(raw_scores))
                .enumerate()
                .map(|(index, (metric, (&value, &raw_value)))| {
                    let expected = baseline.get(dataset).map(|values| values[index]);
                    json!({
                        "metric": metric,
                        "score": value,
                        "raw_score": raw_value,
                        "baseline": expected,
                        "delta": expected.map(|expected| round4(value - expected)),
                    })
                })
                .collect::<Vec<_>>();
            rows.push(json!({"dataset": dataset, "measurements": measurements}));
        }
        self.tables.push(json!({
            "baseline_file": suite,
            "metrics": metrics,
            "rows": rows,
            "problems": problems,
            "regressed": regressed,
        }));
    }

    pub(super) fn write(
        self,
        path: &Path,
        benchmarks: &Path,
        result: &Result<bool, String>,
        check: bool,
    ) -> io::Result<()> {
        let root = benchmarks.parent().unwrap();
        let git = |args: &[&str]| command_output(Command::new("git").current_dir(root).args(args));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let toolchain = command_output(Command::new(rustc).current_dir(root).arg("-vV"));

        let hashes = if self.inputs.is_empty() {
            Some(String::new())
        } else {
            command_output(
                Command::new("git")
                    .current_dir(benchmarks)
                    .args(["hash-object", "--no-filters", "--"])
                    .args(&self.inputs),
            )
        };
        let inputs = hashes
            .as_ref()
            .filter(|value| value.lines().count() == self.inputs.len())
            .map(|value| {
                self.inputs
                    .into_iter()
                    .zip(value.lines())
                    .map(|(path, hash)| json!({"path": path, "git_blob_id": hash}))
                    .collect::<Vec<_>>()
            });
        let value = json!({
            "schema_version": 1,
            "revision": git(&["rev-parse", "HEAD"]),
            "dirty": git(&["status", "--porcelain"]).map(|output| !output.is_empty()),
            "rustc": toolchain,
            "metric_definitions": "benchmarks/README.md",
            "git_object_format": git(&["rev-parse", "--show-object-format"]),
            "inputs": inputs,
            "tables": self.tables,
            "complete": result.is_ok(),
            "error": result.as_ref().err(),
            "check": check,
            "regressed": self.tables.iter().any(|table| table["regressed"] == true),
        });
        let mut file = File::create(path)?;
        serde_json::to_writer_pretty(&mut file, &value)?;
        file.write_all(b"\n")
    }
}

fn input_paths(suite: &str, dataset: &str) -> Vec<PathBuf> {
    match suite {
        "corpus-baseline.tsv" | "corpus-strict-baseline.tsv" => [
            format!("corpus/{dataset}.log"),
            format!("corpus/{dataset}.truth.jsonl"),
        ]
        .map(PathBuf::from)
        .into(),
        "params-baseline.tsv" => vec![PathBuf::from(format!("params/{dataset}.txt"))],
        "baseline.tsv" | "headerless-baseline.tsv" => {
            loghub_inputs(&Path::new("data/loghub-2k").join(dataset)).into()
        }
        _ => Vec::new(),
    }
}

fn command_output(command: &mut Command) -> Option<String> {
    let output = command.output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_retains_raw_scores_and_distinguishes_missing_baselines() {
        let mut report = Report::default();
        let rounded = [
            ("paths".into(), vec![0.6667]),
            ("Average".into(), vec![0.6667]),
        ];
        let raw = [
            ("paths".into(), vec![2.0 / 3.0]),
            ("Average".into(), vec![2.0 / 3.0]),
        ];
        report.table(
            Path::new("benchmarks/params-baseline.tsv"),
            &["SF1"],
            &rounded,
            &raw,
            &HashMap::from([("paths".into(), vec![0.7500])]),
            (vec!["missing Average".into()], true),
        );
        let table = &report.tables[0];
        let row = &table["rows"][0]["measurements"][0];
        assert_eq!(row["score"], 0.6667);
        assert_eq!(row["raw_score"], 2.0 / 3.0);
        assert_eq!(row["baseline"], 0.75);
        assert_eq!(row["delta"], -0.0833);
        let average = &table["rows"][1]["measurements"][0];
        assert!(average["baseline"].is_null());
        assert!(average["delta"].is_null());
        assert_eq!(report.inputs, BTreeSet::from(["params/paths.txt".into()]));
    }
}

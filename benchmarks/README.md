# Benchmarks

## Quality: hard corpus

`benchmarks/corpus/` holds small synthetic files that Loghub lacks: stack traces (Java, Python,
.NET), lines that only look like continuations, broken input (CRLF, invalid UTF-8, blank line,
truncated last line), optional header fields and mixed formats. Each `<name>.log` has a
`<name>.truth.jsonl` with one ground-truth event per line: `lines` (first and last line,
inclusive), `raw`, and for structured events the header `fields` and the `message`. The files are
`-text` in `.gitattributes`, so line endings stay as committed.

The benchmark runs them first (no download needed) and compares with `corpus-baseline.tsv`:

| Metric | Meaning |
|---|---|
| EA | Event accuracy: share of ground-truth events reproduced with exactly the same line span (multiline accuracy) |
| RA | Raw accuracy: EA and the raw/structured decision agrees |
| XA | Exact accuracy: RA and, for structured events, every expected field value is among the detected header fields and the message equals |

The benchmark compares strict exact accuracy (SXA) separately against `corpus-strict-baseline.tsv`.
SXA requires exactly one event on the annotated line span, the correct raw decision, and the same
message and ordered field values for structured events. Each present value is consumed once. A
compound timestamp can match one annotation or a consecutive run of its parts. Extra fields,
including non-text values and out-of-schema keys, fail the check. Missing optional fields occupy
no position. The annotations cover normalized values and their order.

Fixtures whose first `truth.jsonl` record declares `"fields_complete": false` participate in EA,
RA and XA. The Log4j XML, Logcat and pretty-printed JSON annotations use this flag because they
list a subset of the expected header values.

`mixed` mixes two text layouts and JSON (#62). `prose`, `code` and
`commas` are negative examples without log structure: every line must stay raw.

`journald`, `pgbouncer`, `unreal`, `compose`, `cbs`, `zap`, `logcat`, `pylogging`, `dmesg`, `tomcat`, `prettyjson` and `log4jxml` are
modeled on real logs of the holdout sweep (#181): each guards defects found there (#159–#180).
They are generated, not copied, so no private data is committed; their truth comes from the
generator, not from karde's output.

## Quality: parameter spans

`benchmarks/params/` contains synthetic messages annotated independently of the extractor.
Double braces enclose each expected variable value. Removing the markers recovers the message,
and replacing the marked values with `<*>` gives the expected template and group.

The regular benchmark mines all messages in each file and compares with the final templates.
`PTA` is exact template accuracy and `PGA` counts messages whose template ID groups exactly the
expected set. `SP`, `SR` and `SF1` are precision, recall and F1 for exact UTF-8 byte ranges,
matched one-to-one. Empty predicted and expected span sets score 1.0 together.

Cases cover single-word controls, IPv4 and IPv6 endpoints in isolation and together, embedded
punctuation, paths, query strings, quoted multiword values and fixed numeric literals.
Path cases include varying filenames and Windows drive paths. Query cases include repeated keys,
fixed numeric values and an unchanged percent-encoded literal.
The corpus is a development benchmark for parameter extraction, separate from the Loghub
template and grouping scores.

## Quality: Loghub-2.0

```
benchmarks/fetch-loghub.sh                              # downloads into benchmarks/data (not committed)
cargo run --release --example benchmark                 # report, with deltas to baseline.tsv
cargo run --release --example benchmark -- --save       # accept current results as new baseline
cargo run --release --example benchmark -- --check      # exit 1 on any regression (used in CI)
cargo run --release --example benchmark -- --diagnose   # plus rare-template breakdown: merged/split groups by size
```

Data: the 14 Loghub-2.0 `2k_dataset`s with the corrected ground truth
(`*_structured_corrected.csv`) from https://github.com/logpai/loghub-2.0, pinned to one upstream
revision and checked against `loghub.sha256` (#80).
Loghub datasets are free for research and academic work; see https://github.com/logpai/loghub.

| Metric | Meaning |
|---|---|
| MA | Message accuracy: extracted message equals the ground-truth `Content` |
| GA | Grouping accuracy: share of lines whose predicted group contains exactly the lines of their ground-truth group |
| FGA | F1 over groups: a predicted group counts if it equals a ground-truth group |
| PA | Parsing accuracy: share of lines whose template string equals the ground truth |
| FTA | F1 over templates: group correct *and* template string correct |
| FA | Field accuracy: per ground-truth header column, share of lines whose value is among the detected header fields (a detected timestamp also offers its parts, so `Jun 14 15:16:01` covers `Month`, `Date`, `Time`) |
| TA | Type accuracy: for columns with an unambiguous expected type (`EXPECTED_TYPES` in `examples/benchmark.rs`), share of lines where the matching field has that type |
| FP, FR, FF1 | Field precision, recall, F1 with one-to-one matching: a detected field is correct if it equals one ground-truth header value or adjacent ones joined by a space; each value matches once, so extra and duplicated fields cost precision |
| CGA, CFGA | GA and FGA grouped by template id instead of template text: templates with equal text count as separate groups, as in the JSONL output |

Strings are compared after collapsing whitespace. Header values are additionally normalized for
pandas artifacts in the ground truth (`20883.0`, lost leading zeros); empty values are skipped.

`baseline.tsv` holds the accepted results. When a change improves the numbers, run with `--save`
and commit the new baseline together with the change.

### Machine-readable quality results

```sh
cargo run --locked --release --example benchmark -- --check --json /tmp/karde-quality.json
```

The JSON report keeps the console tables and adds unrounded scores, baseline values and deltas.
It records the schema version, revision, dirty checkout flag, toolchain and Git blob IDs of the
input files for completed tables. A missing baseline value or unavailable Git metadata is
represented by `null`. If an input fails, the file includes completed tables and the error with
`complete: false`. Use the usual `--check` exit status to gate regressions. The JSON file stays
at the requested path and follows local retention.

For a revision comparison, first compare the reports' `inputs` lists and object formats. Then
compare `score` by `baseline_file`, `dataset` and `metric`. The `delta` in each file compares
that score with the baseline read by the same run.

### Known deviations from the ground truth

- **Proxifier FA ≈ 0.82 by design:** the ground truth treats `chrome.exe *64` as one program
  name; karde makes `*64` a separate optional field. Separate fields can be joined downstream,
  a wrongly merged field cannot be split again.
- **OpenSSH FP = 0.75:** the process name (`sshd` of `sshd[24200]`) is a field in the line but
  no ground-truth column, so it counts as an extra field.
- **Zookeeper FA/FR ≈ 0.67, FP = 0.75:** the ground truth splits
  `QuorumPeer[myid=1]/0:0:0:0:0:0:0:0:2181:FastLeaderElection` into node and component at the
  last `:`; karde keeps it as one field, as `:` also occurs inside the node.

## Quality: Loghub-2.0 messages without header

The second table of the benchmark run uses only the ground-truth messages (`Content`), one per
line, baseline in `headerless-baseline.tsv`. There is no header to find, so every schema is
false.

| Metric | Meaning |
|---|---|
| AB | Abstention: share of lines without a schema |
| HGA | Grouping accuracy of the lines by template id; lines without a template are groups of their own |

### Evaluation protocol (#92)

- **Development:** the hard corpus and Loghub-2.0 with headers. Detection thresholds were chosen
  on them, so their scores are no proof of generalization.
- **Validation:** the headerless table. No threshold may be chosen on it; it only gates
  regressions. It found #153.
- **Holdout:** logs never used before (e.g. `journalctl -o verbose|export|cat`, package manager
  logs of the machine at hand), inspected by hand before a release. Private logs are not
  committed. A defect found there becomes a synthetic regression test; the log is then no
  holdout any more.
- **Limitations:** Loghub holds 14 systems, mostly server software, English, 2k lines each, free
  for research and academic work only. Thresholds were not chosen with one dataset left out.

The [frozen application holdout](experiments/304/README.md) records exact header spans,
message recovery and available group or parameter annotations. The
[message-miner comparison](experiments/306/README.md) uses common inputs to compare Karde
with the reference implementations of Drain, Drain3, Spell, Brain and Logram.

## Private logs (not redistributable)

Logs that must not be published live under `benchmarks/data/private/` (git-ignored, like all of
`benchmarks/data`). `python3 -I benchmarks/survey-private.py` runs `karde inspect --json` on every file
there and writes `survey.tsv` (per file) next to them; stdout is a per-group summary with no paths,
safe to quote in issues. The format column uses `mixed` for layouts without a
dominant format and `undetected` when no schema was found. Counts refer to events,
including multiline records. The survey measures coverage only (see #304).
Add `--spans` to stream JSONL with mining disabled and verify event counts, byte
positions and the file end. LF and CRLF use one or two code units. For compressed
logs, offsets refer to decompressed bytes, so the file size check is skipped.
Run `python3 benchmarks/test_survey.py` for the checker tests.

## Performance

```
cargo run --release --example perf      # needs benchmarks/data (fetch-loghub.sh)
```

Per Loghub-2.0 dataset, the 2k file repeated 25 times (≈ 50k lines) runs through discovery,
template mining and threaded JSON Lines output into a sink. The report shows throughput
(MB/s, thousand events/s), time until the first event (sampling + discovery), and order stability.
The 2k file and a deterministically shuffled copy must give the same format and fields
(`stable`). The `tpl` column gives the share of template texts both runs have in common.
Peak RSS is printed for the whole run (Linux). Each run is
compared with the previous one on the same machine (`target/perf-last.tsv`). Synthetic workloads
(`syn-*`, #109) cover what Loghub lacks: optional fields, wide records, random words, long lines;
their bytes are generated from a fixed seed before timing and identified by a hash. Timings are not
checked in CI because shared runners are too noisy.

### Regular-file CLI scaling

On Linux with Python 3.9 or newer, run the file benchmark from the checkout:

```sh
python3 benchmarks/perf-files.py --sizes-mib 1 --repetitions 1 > /tmp/karde-smoke.json
python3 benchmarks/perf-files.py --directory ./target > /tmp/karde-files.json
```

The driver builds the locked release CLI. By default it measures 10 MiB, 100 MiB and 1 GiB
three times. It keeps one temporary file at a time in the selected directory. Choose that
directory on the filesystem you want to measure. File creation warms the OS cache, and the
driver leaves cache management to the host. Input generation and the build happen outside the
timed runs. `--timeout` caps each CLI invocation at 300 seconds by default. The largest
ordinary size is 4096 MiB, and the driver checks free space before generating the files.

Each run launches a fresh process for `inspect`, `parse` or `parse --params`. The two
workloads use one stable route or a distinct alphabetic route per line. The inspector reports
how many templates the miner retained under its normal limits. The driver validates the
inspector's event count and counts JSONL records through a bounded pipe.

The JSON report includes the revision, toolchain, input hash, exact CLI arguments, repetition,
CPU and wall time, input throughput and peak RSS from Linux wait4. The wall time includes
streaming output to the line counter. The reported input throughput uses one file size per
command, even for the two-pass replay in `parse --params`. Compare runs with matching input
hashes and the same machine and storage settings. Report v2 replaces the GNU time wrapper and its
`--time-command` option with direct child accounting. Short runs can include the inherited
RSS of the launcher in the high-water mark. Samples from /proc are approximate.

### Sustained runs (#434)

```sh
python3 benchmarks/perf-files.py --large --disk-mib 30720 --budget-seconds 14400 \
  --timeout 3600 --directory target --repetitions 1 > /tmp/karde-large.json
python3 benchmarks/test_perf_files.py
```

Large mode tries 1 MiB, 100 MiB, 1 GiB, 10 GiB and 30 GiB in ascending order, both
workloads at each size. Add `--include-100-gib` with `--disk-mib 102400` for 100 GiB.
Both budgets are required. The disk budget limits the single input file. Keep another
32 MiB free plus space for the build and report. The shared clock starts after the build
and includes generation. Completed measurements survive a timeout. See `skipped` for
the reason and, on partial runs, the first unfinished stage.

Each result records seconds to the first stdout bytes, approximate [elapsed seconds,
RSS KiB] pairs once per second, and messages without a template. For these fixed inputs
the driver expects one stable template or up to 10,000 distinct templates. It checks
the first and last JSONL records, records around saturation and records at and just
past 4 GiB when present. The pipe consumer contributes to wall time. See the
[measurements through 30 GiB](experiments/434/README.md).

The regular-file benchmark includes header read-ahead for eligible text files. To compare on
two Linux CPU cores, run the driver under `taskset -c 0,1`, using two available physical cores.

# Issue #299 — span-preserving lexical representation

**Decision:** decline the eager shared representation. Continue targeted work under
[#98](https://github.com/MarcelMuechler/loglens/issues/98). The prototype delivered identical
quality and reduced median Loghub throughput by 3.8%. It leaves the standalone quoted-value
boundary unresolved. A future alignment experiment under #98 should measure grouping as well as
exact spans, especially on the OpenStack and Mac cases identified in
[#301](https://github.com/MarcelMuechler/loglens/issues/301).

## Comparison

The control is `862732e8f0240b4cf2e1ee492f9b7e35afa5ea78`. It already includes the
incremental path, query and explicit quoted-assignment improvements that landed after #299 was
filed. The prototype attaches candidate ranges to the existing Drain units. Each range is
relative to the unit's original UTF-8 bytes and the gaps preserve delimiters and literals. It
carries typed single spans, structured spans for paths, queries and bracketed host addresses,
and the inner span of recognized quote assignments. The existing quote scanner consumes escapes
only to locate closing quotes. Replay compares the candidate types and the gaps against the
sample. Drain's grouping keys, endpoint handling and delayed promotion rules are retained to
isolate the lexical representation and the cost of scanning candidates eagerly. The experiment
uses the existing recognizers without adding application-specific rules.

| Measurement | Incremental control | Eager prototype |
|---|---:|---:|
| Parameter corpus PTA / PGA | 0.8788 / 0.9545 | 0.8788 / 0.9545 |
| Parameter corpus exact byte-span F1 | 0.8485 | 0.8485 |
| Loghub CGA / CFGA | 0.8676 / 0.8676 | 0.8676 / 0.8676 |
| Held-out synthetic PTA / PGA | 0.8571 / 1.0000 | 0.8571 / 1.0000 |
| Held-out synthetic exact byte-span F1 | 0.8421 | 0.8421 |
| Loghub throughput, median of five runs | 26.5 MB/s | 25.5 MB/s |
| Whole perf process peak RSS, median of five runs | 121.9 MiB | 121.9 MiB |

All five unrounded quality tables match row for row. Both `--check` runs passed against
the committed baselines, and both test suites passed. Direct replay of the 60 annotated
development messages reused the benchmark's per-file mining order and confirmed identical
template IDs, template text and individual UTF-8 ranges. Paths, path components, Windows paths
and query values each scored 1.0000 span F1 on the development corpus. Existing quoted,
punctuation and fixed literal cohorts scored 0.6667, 0.6667 and 0.0000 respectively in both
variants.

The separate [21-message fixture](holdout.txt) covers Unicode in POSIX paths, Windows drive
paths, repeated query keys, encoded literals, escaped quotes, labelled numbers and stable
literals. Both variants recovered 24 of 27 annotated ranges from 30 predictions. The three
standalone quoted paths each became two ranges instead of one. The stable controls yielded zero
predictions. The fixture has seven groups of three messages and provides a focused comparison.

On a local systemd journal export from the current boot, `loglens parse --params` emitted
10,000 byte-identical JSONL events in both variants. This is a differential check on real data,
with no manual ground truth. The local export can contain private data and stays local.

The performance runs used the existing end-to-end harness, alternating variant order on an
AMD Ryzen 7 9700X with Rust 1.98.1. Control throughput was 26.4–26.6 MB/s. Prototype throughput
was 23.2–25.6 MB/s. RSS is the harness's process high-water mark, including its synthetic
workloads. The prototype exercises one eager design on one machine. A lazily populated
representation or a different alignment strategy would require separate evidence.

## Reproduce

Use two checkouts at the control revision. Apply [the prototype patch](prototype.patch) in one
of them, using `git apply --unidiff-zero /absolute/path/to/prototype.patch`. Install or link the
checksum-verified Loghub inputs in both checkouts. Run the following in each checkout and compare
the two JSON reports' `tables` arrays. Choose a different output path per variant.

```sh
cargo test --locked
cargo run --locked --release --example benchmark -- --check --json /tmp/loglens-quality.json
cargo build --locked --release --examples --bin loglens
target/release/examples/perf
```

For the span comparison, generate a temporary example from the existing parameter scorer and
[the replay entry point](replay.inc). Set `experiment` to the absolute path of this directory and
run from each disposable checkout.

```sh
sed 's/^fn main() -> ExitCode {/fn benchmark_main() -> ExitCode {/' \
  examples/benchmark.rs > examples/lexical_replay.rs
cat "$experiment/replay.inc" >> examples/lexical_replay.rs
cargo run --locked --release --example lexical_replay -- \
  benchmarks/params/*.txt "$experiment/holdout.txt"
```

To repeat the real-data differential, export once with
`journalctl -b -o short-iso --no-pager -n 10000 --quiet`. Feed the same file to both binaries
with `loglens parse --params <file>` and compare the JSONL with `cmp`.

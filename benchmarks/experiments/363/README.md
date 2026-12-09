# Mixed compact and multiline JSON (#363)

Both prototypes use the existing bounded grouper after a compact record in a stream
parsed with a single saved JSON schema. The depth-only variant waits for bracket
balance. The second variant also checks the accumulated JSON prefix when another
line starts with `{`. It starts a fresh record if the combined text has a syntax
error. A valid but unfinished prefix can still contain that object, so it remains
buffered and falls back to raw at EOF. The source fixture covers a nested object
at column zero as well as an unclosed object followed by a standalone record.

| Variant | Structured events, by source line | Ordinary JSONL throughput | Time to first event |
| --- | --- | ---: | ---: |
| Control | 1, 7, 10, 12, 17 | 73.0 MB/s | 45.3 µs |
| Depth only | 1, 2, 7 | 74.9 MB/s | 46.4 µs |
| Syntax check | 1, 2, 7, 10, 11 | 72.7 MB/s | 43.4 µs |

The syntax check groups the pretty record at line 2, resumes at the standalone
record on line 10 and keeps the nested object on line 12 inside its parent.
The unfinished array from line 14 through EOF stays raw. Both prototypes preserve
source order, byte spans and raw text. They accept assembled records at the
1,000-line and 1 MiB content limits, fall back to individual raw lines one unit
over either limit and then resume at the next record.

Timings are medians of nine runs on an AMD Ryzen 7 9700X with Rust 1.98.1. The
ordinary workload is 500,000 compact objects (30.3 MB). First-event time is the
mean of 200 warm opens per run, including input setup and profile initialization.
The control measured 70.9–74.2 MB/s, so these runs show comparable ordinary JSONL
throughput.

Reviewing the entire prefix at each candidate has quadratic cost. On a valid
908,508-byte record with 995 object lines, the median CLI time was 66.3 ms with
the syntax check and 3.1 ms with depth only. Doubling from 250 to 500 objects
increased syntax-check time from 5.0 to 17.5 ms. The byte and line caps constrain
the cost per record, but this input can recur throughout a stream.

Keep the prototypes out of production. Depth-only grouping swallows a following
standalone record after an unclosed object. The syntax check handles that fixture
at a cost that grows with the accumulated prefix. A bounded-work recovery design
should preserve ambiguous nested input as raw and be shared by discovery and
profile replay so that both infer and use the same record boundaries. This
experiment covers an existing profile and leaves automatic schema inference
and generation changes in live follow for a later implementation.

## Reproduce

Use a disposable checkout of `d548fb4`. Set `experiment` to an absolute path
to this directory in a separate checkout. The script generates both synthetic
workloads, validates source spans and runs the timings.

```sh
work=$(mktemp -d)
cp "$experiment/perf.rs" examples/grouping_perf.rs
cargo build --locked --release --bin loglens --example grouping_perf
cp target/release/loglens "$work/control"
cp target/release/examples/grouping_perf "$work/bench-control"

git apply --unidiff-zero "$experiment/prototype.patch"
cargo build --locked --release --bin loglens --example grouping_perf
cp target/release/loglens "$work/local"
cp target/release/examples/grouping_perf "$work/bench-local"

sed -i '/let restart = self.json_local/,/};/c\                let restart = false;' src/discover.rs
cargo build --locked --release --bin loglens --example grouping_perf
cp target/release/loglens "$work/depth"
cp target/release/examples/grouping_perf "$work/bench-depth"

python3 "$experiment/check.py" "$work"
```

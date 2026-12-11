# Reference log-miner comparison (#306)

The comparison feeds each miner the same message text in the same order, with
headers removed using independent annotations. This measures template mining.
The full-parser results and extraction limits are in the [holdout study](../304/README.md).

## Protocol

- **Development:** the pinned Loghub-2.0 HDFS, OpenSSH and Proxifier 2k sets.
  The input is the annotated `Content` column. The scorer uses the corrected
  `EventTemplate` column as truth.
- **Holdout:** the frozen MariaDB stderr and BIND general and query captures.
  All 51, 123 and 240 header-annotated messages reach the miners respectively.
  Independently marked message families cover 20, 113 and 240 of those rows
  across 9, 8 and 1 expected groups. A predicted group that joins marked rows
  to unmarked rows loses credit. Predictions with only unmarked rows are
  outside the FGA denominator. The two BIND channels are one application.
- **Inputs and parameters:** trim line-edge whitespace for the shared
  message-only input. Each algorithm uses its default thresholds. The run
  adds no dataset-specific masks or delimiters. Brain receives a neutral
  dataset name because its implementation has name-specific preprocessing.
- **Training and scoring:** Karde, Drain, Drain3 and Spell mine in input order
  and assign the final template to each original message. Brain and Logram
  see the complete file during batch mining. A second holdout pass reverses
  the order and starts each miner empty.
- **Metrics:** GA gives a row credit when its predicted group matches the
  complete membership of its expected group. FGA is F1 over exact group
  matches. PA compares template strings directly after collapsing whitespace.
  GA groups by final template text across all backends. Parameter byte spans
  are outside this comparison because the reference outputs do not provide
  comparable ranges. The BIND annotation counts all documented query values
  as variables, including fields constant in this workload.

Karde is `f6d3996` for mining. The reference implementations of Drain, Spell,
Brain and Logram are from [LogPAI `d9d4180`](https://github.com/logpai/logparser/tree/d9d4180784cde9afef990eeeb458591011933f9b).
The standalone streaming implementation is [Drain3 `0fb6d6e`](https://github.com/IBM/Drain3/tree/0fb6d6e1828838fa05c8f6fa5cda878e02ea79c7).
We run upstream code from disposable checkouts. The repository keeps only the
adapters and experiment. See the [LogPAI per-parser licenses](https://github.com/logpai/logparser/blob/d9d4180784cde9afef990eeeb458591011933f9b/LICENSE.md)
and [Drain3 license](https://github.com/IBM/Drain3/blob/0fb6d6e1828838fa05c8f6fa5cda878e02ea79c7/LICENSE.txt).

## Results

Cells show GA / FGA / PA as percentages in capture order. The captions list
the number of annotated rows used by the scorer.

| Capture | Karde | Drain | Drain3 | Spell | Brain | Logram |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| HDFS (2,000) | 99.8 / 83.9 / 81.1 | 99.8 / 83.9 / 50.1 | 99.8 / 83.9 / 50.1 | 99.8 / 83.9 / 44.3 | 81.2 / 68.8 / 50.1 | 53.8 / 48.5 / 6.8 |
| OpenSSH (2,000) | 99.6 / 94.1 / 99.3 | 72.0 / 81.6 / 39.6 | 72.0 / 81.6 / 39.6 | 48.4 / 63.6 / 8.1 | 72.0 / 81.6 / 28.7 | Invalid IDs |
| Proxifier (2,000) | 4.9 / 47.6 / 0.0 | 2.6 / 28.6 / 0.0 | 2.6 / 28.6 / 0.0 | 2.6 / 21.4 / 0.0 | 2.6 / 9.2 / 0.0 | Invalid IDs |
| MariaDB stderr (20) | 80.0 / 84.2 / 70.0 | 100 / 100 / 20.0 | 100 / 100 / 20.0 | 90.0 / 88.9 / 0.0 | 90.0 / 84.2 / 20.0 | 10.0 / 15.4 / 0.0 |
| BIND general (113) | 95.6 / 77.8 / 98.2 | 98.2 / 80.0 / 90.3 | 98.2 / 80.0 / 90.3 | 98.2 / 80.0 / 3.5 | 100 / 100 / 92.0 | Invalid IDs |
| BIND queries (240) | 0.0 / 0.0 / 0.0 | 100 / 100 / 0.0 | 100 / 100 / 0.0 | 0.0 / 0.0 / 0.0 | 100 / 100 / 0.0 | 0.0 / 0.0 / 0.0 |

Reversing the holdout changes Karde's MariaDB PA to 60.0%, Brain's MariaDB
GA and FGA to 100%, and Spell's BIND general GA and FGA to 93.8% and 66.7%.
All other holdout scores match. Logram emitted duplicate or missing line IDs
on three inputs. Its adapter rejects those outputs so rows cannot be scored
against the wrong messages.

The upstream Logram adapter looks up each row by the first matching token
list. Duplicate token lists can receive the same row ID. In a separate run,
enumerating the original input rows in that loop repaired the IDs without
changing the matcher or its parameters. The other three captures retained
their scores. [Pinned Logram output loop](https://github.com/logpai/logparser/blob/d9d4180784cde9afef990eeeb458591011933f9b/logparser/Logram/src/MatchToken.py#L89-L109).

| Recovered Logram scores | GA / FGA / PA (%) | Wall time (ms) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: |
| OpenSSH | 9.8 / 14.2 / 11.7 | 159 | 75.4 |
| Proxifier | 0.3 / 2.3 / 0.0 | 162 | 76.0 |
| BIND general | 88.5 / 33.3 / 88.5 | 139 | 72.5 |

Ranges below are over the per-capture medians of seven fresh processes in
capture order. The run used one logical CPU on a Linux Ryzen 7 9700X.
Wall time includes import, process startup, parsing and output. Peak RSS
includes the runtime and dependencies. These short captures cannot establish
throughput at scale or predict a Rust port's performance.

| Algorithm | Wall time (ms) | Peak RSS (MiB) |
| --- | ---: | ---: |
| Karde | 1.7–4.4 | 2.6–2.8 |
| Drain | 127–159 | 74.1–76.2 |
| Drain3 | 31.8–44.3 | 21.8–22.1 |
| Spell | 128–173 | 73.0–75.0 |
| Brain | 128–186 | 73.6–79.5 |
| Logram | 125–164 | 72.6–75.8 |

The results do not justify adding a second parser or a selector. Drain3 is
the reference for investigating Karde's BIND query over-splitting. Its one
cluster recovers the query family, while its template still misses the exact
boundaries. Retire this query capture from holdout scoring if it is used to
tune Karde.

## Reproduce

Use the SHA-verified data from the earlier holdout and run `benchmarks/fetch-loghub.sh`
for the Loghub input. Use Python 3.13, GNU Time and the Karde source at the
revision above. Compile the adapter against a release library.

```sh
cargo build --locked --release --lib --message-format=json > /tmp/karde-build.jsonl
serde=$(jq -r 'select(.reason == "compiler-artifact" and .target.name == "serde_json")
  | .filenames[] | select(endswith(".rlib"))' /tmp/karde-build.jsonl)
rustc --edition 2024 -O -L dependency=target/release/deps \
  --extern karde=target/release/libkarde.rlib --extern "serde_json=$serde" \
  benchmarks/experiments/306/karde.rs -o /tmp/karde-message-miner
```

The Python environment used pandas 2.3.3, NumPy 2.3.5, regex 2025.11.3,
jsonpickle 3.4.2, cachetools 5.5.2, python-dateutil 4.0.0, pytz 2026.6 and
tzdata 2026.6. Clone the two pinned checkouts and put their roots in
`PYTHONPATH`. The runner emits all per-capture metrics, wall time and peak
RSS as JSON Lines.

```sh
PYTHONPATH=/path/to/logparser:/path/to/Drain3 \
  python benchmarks/experiments/306/compare.py /tmp/karde-message-miner \
  benchmarks/data --repeat 7
```

For the Logram row-ID rerun, use a disposable LogPAI checkout. In
`logparser/Logram/src/MatchToken.py`, change the loop and the following
`index` assignment to `for index, tokens in enumerate(allTokensList):`.
Run the same command with `--algorithms Logram`.

# Fixed numeric literals and multiple spans per message token (#302)

Drain treated fixed HTTP version and status values as parameters. It also
captured either a full coordinate pair or nearly a full labelled compound
identifier as one parameter. Existing path and query projections recovered
both annotated values in their supported shapes.

[The replay](replay.rs) defines nine synthetic message families and marks the
expected parameter values before calling Drain. Each run mines the first two
messages, then extracts spans from both training messages and a third held-out
message using the first training message's template ID. Extraction leaves the
miner frozen. The runner repeats the measurement with reversed training order.
Both orders produced the same template and exact UTF-8 byte ranges for all
families, and the two training messages shared an ID in each run.

| Family | Exact spans | False positives | Missed spans | Held-out result |
| --- | ---: | ---: | ---: | --- |
| Fixed HTTP protocol version and status | 0 | 6 | 0 | Captures `1.1` and `200`; leaves `TLSv1.3` literal |
| Repeated numeric request ID | 3 | 0 | 0 | Captures the unseen request ID |
| Two labelled numbers in one token | 0 | 3 | 6 | Captures `worker[103]/batch[5` as one range |
| Signed coordinate pair | 0 | 3 | 6 | Captures `2.0,-6.25` as one range |
| Two path components beside version literal | 6 | 0 | 0 | Captures both numbers; leaves `v2` and `.log` literal |
| Repeated query keys beside fixed numeric option | 6 | 0 | 0 | Captures the two `id` values; leaves `limit=5` literal |
| Variable IPv6 address and fixed port | 3 | 3 | 0 | Captures the address and the fixed port |
| Variable IPv6 address and variable port | 6 | 0 | 0 | Captures both address and unseen port |
| Query option first varies in the held-out row | 2 | 0 | 4 | Rejects the changed `limit=50`; returns no spans |

Counts are for one run per family over all three messages. The runner prints
each message's expected and predicted half-open byte ranges, including false
positives and missed spans. This is a focused synthetic sample. The counts
describe these cases and do not estimate real-world accuracy.

The two endpoint cases have byte-identical training data. Eager port capture
is correct for the variable port and creates a false positive for the fixed
port. Requiring observed variation before promotion would reverse that
trade-off during training. The query projection already requires observed
variation and illustrates the consequence for frozen extraction when an
unseen value changes a presumed literal. These results leave the global
promotion policy open. For compound values, the two missed-span cases can be
evaluated independently of that policy as delimiter-preserving projections.

## Reproduce

From the repository root with Cargo's default target directory:

```sh
cargo build --locked --lib
work=$(mktemp -d)
rustc --edition 2024 -L dependency=target/debug/deps \
  --extern karde=target/debug/libkarde.rlib \
  benchmarks/experiments/302/replay.rs -o "$work/replay"
"$work/replay"
```

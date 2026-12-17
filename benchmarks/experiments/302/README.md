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

Counts are for one run per family over all three messages on the control
revision `957a4e0`. The runner prints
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

## Decimal pair projection

The projection recognizes two comma-separated floating-point values in a
parenthesized token, optionally preceded by a label. It follows the existing
path and query policy of promoting each value only after observing it change.
It preserves the comma, label and parentheses. The existing integer fallback
also covers grouped numbers such as `total(1,234)`.

The three coordinate messages now yield six exact spans, including both
values from the held-out message, with zero false positives and zero missed
spans in either order. The other eight families yield the control results.
On the regular benchmark, punctuation exact-template accuracy and span F1
both improve from 0.6667 to 1.0000. Mean parameter span F1 moves from 0.8485
to 0.8788. Parameter grouping and all Loghub and hard corpus measurements
remain at their control values.

On one Linux host, seven alternating runs of `examples/perf.rs` on a
single logical CPU gave a median Loghub throughput of 32.5 MB/s for the
control and 33.1 MB/s for the projection. Median process peak RSS was
119.5 MB and 121.6 MB, respectively. The runs show the cost at this workload
and scale. They cannot isolate the cause of the small timing or RSS differences.

## Bracketed numeric chains

For `worker[17]/batch[4102]`, both training orders now produce
`worker[<*>]/batch[<*>]`. The six annotated ranges in the control replay all
match, including both values of the held-out token `worker[103]/batch[5]`.
The regression test also holds the batch constant through training and
checks that it stays literal until a differing batch is observed. The other
eight families yield the decimal-pair revision's results. The Loghub,
headerless and hard-corpus benchmark gates pass.

## Delaying ordinary numeric parameters

An isolated [prototype](delay-numbers.patch) keeps Drain's clustering
decisions and changes how it renders and extracts numeric slots. A bare or
wrapped integer or decimal stays literal until that value changes within the
cluster. The prototype retains the delimiters of wrapped values.

On the nine-family replay, both training orders eliminate all six false
positive HTTP version and status spans. The repeated request ID loses all
three correct spans, including the unseen ID, which the final template
rejects. The other seven families give the control spans. The `literals`
benchmark still emits `/ready` as an unwanted parameter even after it stops
emitting `200`. The hard-corpus, parameter and grouping scores stay the same.

| Loghub metric | Control | Delayed |
| --- | ---: | ---: |
| Mean grouping accuracy | 0.8676 | 0.8676 |
| Mean exact template accuracy | 0.6410 | 0.5800 |
| Mean template F1 | 0.5792 | 0.4481 |
| OpenSSH exact template accuracy | 0.9925 | 0.7550 |
| HealthApp exact template accuracy | 0.8430 | 0.6970 |

On one logical CPU in seven alternating `examples/perf.rs` runs, median
Loghub throughput moved from 33.3 to 32.3 MB/s and median process peak RSS
was 121.6 and 121.5 MB. The current eager policy remains in place for ordinary
typed numbers. The observed-variation rule remains useful for specific
structured tokens, where literal boundaries can be checked across examples.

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

For the numeric-delay experiment, apply `delay-numbers.patch` with
`git apply --unidiff-zero` to a disposable checkout at `ff8336d` and repeat
the replay and the usual quality and performance benchmarks. The quality
gate reports the reductions above.

## Literal context versus observed variation

[The promotion replay](promotion.rs) tests six independent synthetic
families of four messages each. The first three train one Drain cluster
per family. The fourth stays unseen. Each family should remain together
regardless of the parameter annotations. A literal status in the fixed
control and a variable status in the late-change family have identical
training bytes.

Three policies operate on the same frozen parameter positions. **Eager**
keeps Karde's output. **Context** treats a value directly after `route `,
`status ` or `HTTP/` as a literal. **Variation** retains a parameter only
after observing two distinct training values at its position. Checking
against the first value requires one reference and a variation bit per
slot. The experiment keeps the messages for replay. It does not measure
the cost of storing the first values in a streaming implementation.

If a newly literal position differs from the first training example, the
frozen template rejects the row and emits no spans. An intact group
accepts all four rows. This measures membership in the original group,
without retraining or routing rejected rows to other clusters. It cannot
measure false merges across families. The runner prints UTF-8 byte ranges
and fit per row. Each order has 24 expected ranges.

| Policy | Training order | Intact groups / 6 | Accepted / 24 | Exact | Extra | Missed |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Eager | All three | 6 | 24 | 24 | 24 | 0 |
| Context | Forward or reverse | 2 | 17 | 6 | 0 | 18 |
| Context | Second row first | 2 | 14 | 5 | 0 | 19 |
| Variation | All three | 4 | 22 | 16 | 0 | 8 |

The fixed control accounts for eight extra eager spans. Both alternative
policies remove those false positives. Variation preserves all changing
routes, statuses and versions observed during training. It misses all four
repeated request IDs and all four statuses when the first change arrives
on the held-out row. Context also loses variable routes and protocol
versions. A different first literal changes which rows it accepts.

Keep the production policy. The synthetic trade-off and the earlier
whole-miner regression give no evidence for a global delayed promotion
rule. Whether status changes should define separate groups is outside this
experiment.

```sh
cargo build --locked --lib
rustc --edition 2024 -L dependency=target/debug/deps \
  --extern karde=target/debug/libkarde.rlib \
  benchmarks/experiments/302/promotion.rs -o target/promotion
target/promotion
```

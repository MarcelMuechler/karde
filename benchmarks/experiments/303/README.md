# Reliability of text header extraction (#303, #122)

Treat the schema's extraction score as a heuristic. Every prediction on
the six [frozen captures](../304/README.md) scored 1.0, including 45 wrong
boundaries. There is no score spread to calibrate. Keep the existing wire
values and avoid fitting a per-class correction to one PostgreSQL capture.

## Measurement

The trace records schema field scores and **per-event** alignment decisions.
Match original half-open byte ranges one to one on the same annotated line.
The message is excluded. No type or semantic score enters the comparison.
Coverage counts lines with at least one predicted header span, even when
another field on that line is missing. Precision divides exact matches by
predictions. Recall divides them by expected spans, including abstentions.

| Revision | Covered / annotated lines | Exact / predicted | Precision | Exact / expected | Recall |
| --- | ---: | ---: | ---: | ---: | ---: |
| 834e664 | 679 / 679 | 1780 / 1825 | 97.53% | 1780 / 2024 | 87.94% |
| 253fd73 | 628 / 679 | 1627 / 1672 | 97.31% | 1627 / 2024 | 80.39% |

All 51 newly uncovered lines are in the MariaDB capture. Its 153 previously
correct spans disappeared. RabbitMQ has 172 missing PIDs in both runs.
PostgreSQL has 72 missed user and database ranges and 45 incorrect predictions.
Squid and both BIND channels retain every annotated header span.

### All populated score bins

Each distinct score is its own bin, including exactly 1.0. The intervals
below are descriptive 95% Wilson intervals over predictions. Lines from the
same application are correlated, so these intervals understate uncertainty
about new formats. The denominator for a missed span has no predicted
alignment class. Recall is therefore reported by capture and overall.

| Revision | Event evidence | Schema score | Exact / support | Observed | Interval |
| --- | --- | ---: | ---: | ---: | ---: |
| 834e664 | All | 1.0 | 1780 / 1825 | 97.53% | 96.72–98.15% |
| 253fd73 | All | 1.0 | 1627 / 1672 | 97.31% | 96.42–97.98% |
| 834e664 | Base | 1.0 | 1780 / 1780 | 100% | 99.78–100% |
| 253fd73 | Base | 1.0 | 1627 / 1627 | 100% | 99.76–100% |
| Both | Split | 1.0 | 0 / 18 | 0% | 0–17.59% |
| Both | Split fallback | 1.0 | 0 / 27 | 0% | 0–12.46% |

Optional and extra alignments have zero support. Split and fallback
occur only in PostgreSQL. The alternative combined-session annotation
in #304 also shows sensitivity to where a producer defines field boundaries.

Separately, the repeated-sentence negative from #435 yields 2,100 false
spans across 700 of 1,000 lines in both revisions. Those lines have no
header, so recall is undefined. They are excluded from the native table.
Even perfect observed base precision on native header lines does not
establish reliable header detection on arbitrary prose.

## Reproduce

From the repository root with the digest-checked local captures, run the
following for each revision. The patch uses context so changes above the
instrumented function do not shift the insertion into an unrelated method.

```sh
patch="$PWD/benchmarks/experiments/304/text-trace.patch"
for rev in 834e664 253fd73; do
  work=$(mktemp -d)
  git archive "$rev" | tar -xf - -C "$work"
  (cd "$work" && git apply "$patch" && cargo build --locked --example header_trace)
  python3 benchmarks/experiments/303/reliability.py \
    "$work/target/debug/examples/header_trace" benchmarks/data/holdout-candidates
done
```

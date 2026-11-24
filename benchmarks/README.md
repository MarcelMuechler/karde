# Benchmarks

## Quality: Loghub-2.0

```
benchmarks/fetch-loghub.sh                              # downloads into benchmarks/data (not committed)
cargo run --release --example benchmark                 # report, with deltas to baseline.tsv
cargo run --release --example benchmark -- --save       # accept current results as new baseline
cargo run --release --example benchmark -- --check      # exit 1 on any regression (used in CI)
```

Data: the 14 Loghub-2.0 `2k_dataset`s with the corrected ground truth
(`*_structured_corrected.csv`) from https://github.com/logpai/loghub-2.0.
Loghub datasets are free for research and academic work; see https://github.com/logpai/loghub.

| Metric | Meaning |
|---|---|
| MA | Message accuracy: extracted message equals the ground-truth `Content` |
| GA | Grouping accuracy: share of lines whose predicted group contains exactly the lines of their ground-truth group |
| FGA | F1 over groups: a predicted group counts if it equals a ground-truth group |
| PA | Parsing accuracy: share of lines whose template string equals the ground truth |
| FTA | F1 over templates: group correct *and* template string correct |

Strings are compared after collapsing whitespace.

`baseline.tsv` holds the accepted results. When a change improves the numbers, run with `--save`
and commit the new baseline together with the change.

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
| FA | Field accuracy: per ground-truth header column, share of lines whose value is among the detected header fields (a detected timestamp also offers its parts, so `Jun 14 15:16:01` covers `Month`, `Date`, `Time`) |
| TA | Type accuracy: for columns with an unambiguous expected type (`EXPECTED_TYPES` in `examples/benchmark.rs`), share of lines where the matching field has that type |

Strings are compared after collapsing whitespace. Header values are additionally normalized for
pandas artifacts in the ground truth (`20883.0`, lost leading zeros); empty values are skipped.

`baseline.tsv` holds the accepted results. When a change improves the numbers, run with `--save`
and commit the new baseline together with the change.

### Known deviations from the ground truth

- **Proxifier FA ≈ 0.82 by design:** the ground truth treats `chrome.exe *64` as one program
  name; loglens makes `*64` a separate optional field. Separate fields can be joined downstream,
  a wrongly merged field cannot be split again.

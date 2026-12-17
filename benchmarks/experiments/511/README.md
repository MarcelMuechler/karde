# Sparse field evidence (#511)

The old implementation materialized a hash map per sample row and looked up
every schema field in every row. The candidate builds one index over schema
fields. A reverse pass through each record visits the last occurrence first.
A row marker prevents duplicate keys from being counted twice. Null values
count as present without contributing a type example.

Build both release binaries, using 8d15f35 for the baseline (same tree as
50e2912). Run the paired probe from the repository root.

```sh
python3 -B benchmarks/experiments/511/compare.py /path/to/old/karde target/release/karde
```

Linux medians in milliseconds over six alternating runs per binary, including
process startup and the complete output of `inspect --quick --json --explain`.
Each workload used one shared file and compared every report byte for byte.

| Workload | Rows | Fields | Baseline | Candidate |
| --- | ---: | ---: | ---: | ---: |
| Shared message and a unique key per row | 5,000 | 5,001 | 187.9 | 38.7 |
| Dense | 5,000 | 9 | 24.0 | 22.5 |
| Wide | 1,000 | 97 | 46.3 | 43.0 |

All reports matched. The large improvement applies to sparse schemas. These
short synthetic runs include other work such as discovery, inference and
JSON serialization. Host load was uncontrolled and the small differences on
dense data may reflect run-to-run variation.

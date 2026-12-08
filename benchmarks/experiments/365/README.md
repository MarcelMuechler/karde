# Bounded multiline CSV with a saved profile (#365)

The experiment uses a saved four-column comma-delimited profile and the existing
Loglens CSV parser. For a row that fails to parse, the prototype checks whether
the first physical line ends inside a quoted field. It buffers up to 1,000
lines and 1 MiB of line content. It passes the original UTF-8 byte slice,
including the intervening LF or CRLF, to the CSV parser.

Both grouping policies agree with the `csv` crate on all field values in the
well-formed LF and CRLF fixtures, including an escaped double quote. They return
the same byte span for the multiline row and maintain complete, ordered coverage.
At EOF or a cap, the remaining physical lines are each tried as ordinary rows.
The tests cover exactly and one over each cap and confirm that a complete row
after an unclosed field still appears.

| Policy | Well-formed multiline field with a row-shaped line inside | Unclosed field followed by a good row at EOF | Ordinary CSV throughput |
| --- | --- | --- | ---: |
| Line only | Emits the inner line as a row | Emits the good row | 250.8 MB/s |
| Prefer a complete row | Emits the inner line as a row | Emits the good row on arrival | 250.5 MB/s |
| Prefer a complete record | Preserves the whole field | Emits the good row at EOF | 248.8 MB/s |

The ordinary workload has 500,000 rows (24.3 MB), each with an escaped quote.
Median of nine parser runs on an AMD Ryzen 7 9700X with Rust 1.98.1. The
measurement includes line reading, value extraction and sink delivery.

The bytes after an opening quote can look exactly like a peer row. Preferring
that row can split a valid field. Preferring a complete record can delay the
row until a later quote, EOF or the cap. A later quote may also complete the
field and make the row part of it. Keep automatic discovery line-oriented
until there is evidence that distinguishes these uses. An explicit multiline
setting on saved profiles could choose complete-record semantics for finite
input. Live input would also need a documented policy for idle periods.
This experiment covers only UTF-8 and does not change application behavior.

## Reproduce

From a disposable checkout, set `experiment` to the absolute path of this
directory.

```sh
work=$(mktemp -d)
printf '%s\n' 'date-time,connector-id,sequence-number,context' \
  '1,a,6,seed' '2,b,7,seed' '3,a,8,seed' > "$work/seed.log"
cargo run --locked --release --bin loglens -- parse "$work/seed.log" \
  --schema "$work/profile.json" >/dev/null
cp "$experiment/csv_grouping.rs" examples/csv_grouping.rs
cargo run --locked --release --example csv_grouping -- "$work/profile.json"
```

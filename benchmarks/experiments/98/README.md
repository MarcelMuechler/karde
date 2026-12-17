# Standalone quoted filenames (#98)

Treat a balanced multiword quote as a candidate filename when the final
dot introduces an ASCII alphanumeric extension starting with a letter.
Exclude slash, colon, equals and typed words from this new path. Keep
the assignment behavior for `key="multiple words"`. A repeated filename
stays literal until it varies. The reported byte range excludes quotes
and retains original whitespace, UTF-8 bytes and escapes.

A filename-like suffix is heuristic. Quoted prose ending in a domain name
can look similar. Single-word filenames, paths with slashes and names with
typed words still follow existing tokenization. The change deliberately
avoids grouping all multiword quotes, which previously reduced OpenStack
grouping accuracy from 0.8810 to 0.3725 (#301).

## Measurements

On the six annotated rows in `benchmarks/params/quoted.txt`, exact template
accuracy and grouping accuracy both moved from 0.5 to 1.0. Span precision
remained 1.0, recall rose from 0.5 to 1.0 and F1 from 0.6667 to 1.0. These
are development examples. All Loghub scores were identical to the parent
parser, including OpenStack grouping at 0.8810 and Mac parsing at 0.4510.
The updated Thunderbird baseline records a separate prior improvement (#470).

[The CLI probe](quoted.py) writes 50,000 JSON lines per case. Two messages
alternate. It runs each binary six times per file, alternating the first
binary. The table shows median wall time including startup and parsing,
on Linux on a Ryzen 7 9700X with warm files and concurrent benchmark load.

| Case | Before ms | After ms | Before / after templates |
| --- | ---: | ---: | ---: |
| Standalone filenames | 79.2 | 88.8 | 2 / 1 |
| Quoted assignments | 88.5 | 88.4 | 1 / 1 |
| Quoted prose | 68.9 | 71.8 | 2 / 2 |
| Plain | 43.2 | 43.9 | 2 / 2 |

Median peak RSS from wait4 was 18,000 KiB for the filename pair and
18,128 KiB for every other pair. These short processes can inherit the
launcher's RSS high-water mark. The numbers cannot resolve small memory
differences or predict costs for long, diverse filenames.

To reproduce, build the release binary at 3e57ee7 and the candidate in
separate checkouts. Pass their paths in that order. The quality benchmark
also needs the verified Loghub fixtures.

```sh
python3 benchmarks/experiments/98/quoted.py /path/to/old/karde target/release/karde
cargo run --locked --release --example benchmark -- --check
```

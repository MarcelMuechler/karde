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

## Standalone quoted paths (#487)

A path prefix at the start of a balanced standalone quote now allows spaces
within a typed path. This includes Windows drive and UNC paths. Keep the
delimiter and trailing punctuation literal, just as for one-word paths.
An HTTP request starting with a method still uses the original word boundaries.
This is a prefix heuristic. A quoted shell command starting with an absolute
executable path can also look like one long path. Assignments are unchanged.

For `Saved object "<path>" to cache` with the following four values in order,
the release CLI at 17c059b produced three templates and one exact parameter.
The candidate emitted one template and four exact parameters.

- `/var/log/sales report.csv`
- `/var/log/weekly billing export.csv`
- `/tmp/report.csv`
- `/tmp/new report.csv`

The paired Linux probe above now includes a path case. Six alternating runs
per binary, 50,000 rows per run, yielded the following medians in milliseconds.

| Input | 17c059b | Candidate |
| --- | ---: | ---: |
| Path | 93.0 | 61.2 |
| Filename | 91.2 | 93.2 |
| Assignment | 90.2 | 90.2 |
| Prose | 73.4 | 72.8 |
| Plain | 45.2 | 44.6 |

Only the path case changed template count (two to one). Median peak RSS
was unchanged within each pair. The workload repeats two synthetic messages
and host load was uncontrolled. The Loghub quality baseline passed unchanged.

## Quoted path assignments (#489)

Reusing the four paths above in `Saved object path="<path>" to cache`,
the release CLI at 8267af0 returned two truncated parameters and omitted
the other two. All four `pairs.path` values were complete. The candidate
returned four complete parameter ranges and one template instead of three.
With alternating `src` and `dst` keys, keep separate templates so neither
key is absorbed by the parameter. Paths stay typed even for a single word.
The command-line ambiguity described above also applies to assignments.

In the same paired probe, the new path assignment workload changed from
two templates to one. Median inspect time went from 82.7 to 62.2 ms with
median peak RSS of 17,880 KiB in both runs. The other cases retained their
template counts. These repeated synthetic examples exercise boundaries
and do not estimate how frequent path assignments are in practice.

## Option-bearing commands (#492)

A separate word beginning with one or two hyphens and an ASCII letter
inside a quoted path now restores word-level tokenization. For example,
`Running "/usr/bin/worker --threads 3" on node` retains the literal
`--threads` and projects the executable and number separately. A standalone
dash, negative number or internal hyphen leaves the path intact.

This heuristic does not parse shell syntax. A filename containing a word
like `-draft` can split, and a command without flags can remain one path.
Word-level tokenization also retains its existing punctuation limitations,
including a closing quote on a final bare path argument.

For the 50,000-row command case the median time rose from 54.6 ms at
1c5db51 to 99.4 ms. This recovers separate argument boundaries at the cost
of processing more units. A second comparison against 17c059b, before
multiword paths, measured 92.0 versus 98.6 ms. On the first comparison
standalone paths measured 60.9 versus 62.3 ms and path assignments 60.9
versus 61.7 ms. The Loghub quality baseline passed unchanged.

## Closing delimiters on command paths (#493)

The command scanner now tracks which final word owns a closing quote and
optional punctuation. A trailing path argument in a balanced command no
longer absorbs those delimiters. Unpaired quotes remain untouched. Tests
cover two commands in one message, both quote styles and a Unicode path.

The paired probe against 730ab3f measured 88.5 versus 103.5 ms for 50,000
commands ending in a path and 100.3 versus 102.9 ms for the numeric argument
case. Median peak RSS for both workloads stayed at 18,080 KiB. The Loghub
baseline passed. These measurements cover the additional cost of preserving
the literal suffix and processing the split words on this synthetic workload.

## ANSI colors around typed parameters (#497)

The message retains all original bytes. For a typed word such as a duration
or address, outer SGR sequences become template literals. Different color
wrappers need distinct templates for reconstruction. The mapped range uses
the original byte offset, including when a number also appears in the color
code. Embedded escapes and untyped words are outside this rule.

Compared with e225bba on the RabbitMQ development capture, 197 events and
65 templates stayed constant. Parameters containing an escape byte fell
from 108 of 251 to 97 of 258. These are counts without parameter ground
truth. In the paired synthetic probe, inspect time on 50,000 durations
with a trailing reset rose from 55.9 to 67.0 ms. Plain messages took 47.7
and 48.6 ms respectively. The Loghub quality baseline passed unchanged.

## Shared colors on varying text (#499)

Identical words remain literal until a differing word shares their outer
SGR sequences. At that point the common prefix and suffix become template
literals. A third matching word can reuse that template. Compared with
55c1a9a, the RabbitMQ development capture retained 65 templates and 258
parameters. Parameters containing an escape fell from 97 to 4. No reference
parameter annotations exist for that capture.

In the paired synthetic probe, repeated alternating names with a trailing
reset took 61.0 versus 72.7 ms. Colored durations took 67.0 versus 68.3 ms
and the plain control took 46.3 versus 45.8 ms. The Loghub quality baseline
passed unchanged. Keyed values and differences in the color codes themselves
can still include escapes.

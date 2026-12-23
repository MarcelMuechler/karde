# Native console log holdout pilot (#304)

The two inputs were collected locally on 2026-12-10 by running the public
`rabbitmq:3` and `ubuntu/squid:latest` Docker images. The captures identify
RabbitMQ 3.13.7 and Squid 6.13. They are whole application captures, outside
the Loghub and hard corpus applications, and both are outside the prior
inspection list in the local candidate manifest. The generator used mutable
tags. The pilot pins the original bytes with SHA-256 digests in
[pilot.py](pilot.py). Local captures can include environment identifiers, so
the repository records the digest, annotation grammar and aggregate counts.
Redistribution rights for the captured output were outside the pilot.
The upstream code licenses are recorded by [RabbitMQ](https://github.com/rabbitmq/rabbitmq-server/blob/v3.13.7/LICENSE)
and [Squid](https://github.com/squid-cache/squid/blob/SQUID_6_13/COPYING).

Annotations are computed from the original bytes before running Karde.
RabbitMQ's formatter defines a timestamp, level, PID and message. The
annotations omit color controls and preserve indentation inside the message.
Squid's debug output writes the timestamp, optional process label, a pipe and
the message. The annotations include the optional `pinger` label where present.
[RabbitMQ console format](https://www.rabbitmq.com/docs/logging#log-message-format),
[Squid 6.13 debug writer](https://github.com/squid-cache/squid/blob/SQUID_6_13/src/debug/debug.cc#L563-L568)

The annotation includes all lines matching these native layouts. The RabbitMQ
boot report and startup banner (lines 1–2, 26–48 and 191) have other layouts.
Squid line 41 continues a debug line and line 46 is an access log record.
Both files reach Karde as captured, including the other layouts. The scorer
joins annotations to emitted events by their starting physical line number.

Message accuracy compares the emitted message with the annotated message
bytes decoded as UTF-8. Missing or raw events count as misses. Header value
recovery matches annotation values against output fields one-to-one, without
using Karde's inferred names. It measures value recovery at the public JSONL
boundary. The pilot leaves grouping and parameter spans
unscored because the captures have no independent annotations for them.

## Results

The parser was frozen at `834e664` before evaluation.

| Capture | Native lines annotated | Structured native lines | Exact messages | Raw events over total |
| --- | ---: | ---: | ---: | ---: |
| RabbitMQ console | 172 / 198 | 172 / 172 | 0 / 172 | 25 / 197 |
| Squid debug | 44 / 46 | 44 / 44 | 44 / 44 | 1 / 45 |

RabbitMQ's inferred boundary ends after the level bracket, so the PID
stays at the beginning of every message. The timestamp and level each match
in 172 / 172 records. The PID appears in a separate field in 0 / 172.
Squid recovers 44 / 44 timestamps and 3 / 3 optional worker labels. The raw
event count covers the whole capture, including records from other layouts.

## Exact header byte ranges (#303)

An [instrumented checkout](text-trace.patch) records the source byte ranges
of each text header value before allocating the record and checks that the
event retains those values. The scorer matches half-open byte ranges one to
one on annotated native lines. Empty or raw results count as misses.

| Capture | Predicted spans | Exact spans | Expected spans | Precision | Recall |
| --- | ---: | ---: | ---: | ---: | ---: |
| RabbitMQ console | 344 | 344 | 516 | 100% | 66.7% |
| Squid debug | 47 | 47 | 47 | 100% | 100% |

All emitted spans are base columns with extraction confidence 1.0, including
the Squid worker field inferred as a base column of a secondary schema. The
pilot has no observations for optional, extra or split fields, and no variation
in the confidence score. These two startup captures can exercise span matching
and count abstentions. Confidence calibration needs a larger independent set
with errors and more evidence classes. Retire any capture used to tune the
parser from future holdout results.

## MariaDB and BIND extension

This second set uses a whole stderr capture from MariaDB 11.8.10 in the
public `mariadb:11` image and both `named` file channels from BIND 9 in a
Debian 12 container. Neither application appears in the pilot or in the
development datasets. The BIND capture includes a reload and 240 local
queries against a generated `example.test` zone. The original collection
used a mutable image tag and Debian package repository. The exact BIND
package revision was not recorded. The scorer pins each capture by SHA-256
and reports aggregates. The captures stay local.
Producer code licenses are recorded by [MariaDB](https://github.com/MariaDB/server/blob/d04ba7c69bc7fa1719cfc4b8c6393a6d8529b755/COPYING)
and [ISC BIND](https://github.com/isc-projects/bind9/blob/v9.18.39/LICENSE).

The MariaDB annotation matches the documented timestamp, thread ID and
severity. It excludes the entrypoint and storage diagnostics without that
header. The BIND channels were configured to print time, category and severity
in that order. Both complete BIND files match that header. The parser sees the
original files, including unannotated lines. [MariaDB error log format](https://mariadb.com/docs/server/server-management/server-monitoring-logs/error-log),
[BIND 9 logging channels](https://bind9.readthedocs.io/en/v9.18.39/reference.html#logging).

The parser revision and defaults are the same as for the original pilot.
The annotation was committed before running the parser.

| Capture | Annotated physical lines | Exact messages | Exact / predicted / expected header spans | Raw events |
| --- | ---: | ---: | ---: | ---: |
| MariaDB stderr | 51 / 57 | 51 / 51 | 153 / 153 / 153 | 6 / 57 |
| BIND general channel | 123 / 123 | 123 / 123 | 369 / 369 / 369 | 0 / 123 |
| BIND query channel | 240 / 240 | 240 / 240 | 720 / 720 / 720 | 0 / 240 |

All 1,242 predicted header spans again have confidence 1.0 in the `base`
class. The five captures together have 1,633 exact predictions out of 1,633
and 1,805 expected spans. The 172 misses are the RabbitMQ PIDs. Recall across
these captures is 90.5%.

All 240 BIND query messages use one documented format. The annotation treats
its nine reported values as parameters, including the class and IP addresses,
which happen to be constant in this workload. Source byte ranges exclude
delimiters and count the query name each time it appears. Karde splits the
single expected group into clusters of 120, 110 and 10 events, so both GA and
CGA are 0 on this channel. It predicts 1,310 spans, of which 840 match one
of the 2,160 expected spans (64.1% precision, 38.9% recall). Only the query
channel has independent grouping and parameter annotations in this extension.
[BIND 9 query log fields](https://bind9.readthedocs.io/en/v9.18.39/reference.html#queries).

## PostgreSQL session-only fields (#303, #122)

[The capture script](collect-postgres.sh) uses the digest-pinned PostgreSQL
16.14 Alpine image on a network-disabled container. The log covers one full
start and stop with nine local sessions, two databases and a checkpoint.
The configured prefix `%m [%p] %q%u@%d ` emits timestamp, PID and severity on
all lines. It adds user and database for session processes. The annotation
treats `%u` and `%d` as separate byte ranges and preserves the square brackets
in the producer's `[unknown]` placeholder. This also supplies 13 lines where
the two fields are absent. [PostgreSQL 16 prefix specification](https://www.postgresql.org/docs/16/runtime-config-logging.html#GUC-LOG-LINE-PREFIX).
The producer uses the [PostgreSQL License](https://www.postgresql.org/about/licence/).

On the frozen parser at `834e664`, all 49 lines are structured with exact
messages and no extra events. The results have one score, 1.0, across three
evidence classes.

| Evidence class | Exact spans | Predicted spans |
| --- | ---: | ---: |
| Base | 147 | 147 |
| Split | 0 | 18 |
| Split fallback | 0 | 27 |

The nine `[unknown]@[unknown]` values produce a bracket-suffix split. Its
first span includes `@` and its second drops the brackets. The 27 other
session values stay together, covering neither independent range exactly.
All 72 expected user and database spans are missed. Precision is 147/192
(76.6%) and recall is 147/219 (67.1%). All absent-field controls retain only
the three expected base spans. The header score of 1.0 therefore cannot be
read as a probability of exact extraction. The split and fallback counts
come from one configurable format. Recalibration needs other independent
formats and coverage for the remaining evidence classes.

Scoring `user@database` as one field gives 174/192 exact predictions and
174/183 recall (90.6% and 95.1%). The nine placeholder rows still miss the
combined range. Three fresh executions of the capture script reproduced
both sets of counts.

## Reproduce

Run from the repository root with the frozen captures in their local
directory. Parser settings are the defaults, including format discovery.

```sh
cargo build --locked --release --bin karde
python3 benchmarks/experiments/304/pilot.py target/release/karde \
  benchmarks/data/holdout-candidates
```

For exact header ranges, add the trace to a disposable copy of the frozen
parser and supply the resulting executable.

```sh
trace_patch="$PWD/benchmarks/experiments/304/text-trace.patch"
work=$(mktemp -d)
git archive 834e664 | tar -xf - -C "$work"
(cd "$work" && git apply "$trace_patch" && cargo build --locked --example header_trace)
python3 benchmarks/experiments/304/pilot.py target/release/karde \
  benchmarks/data/holdout-candidates --trace "$work/target/debug/examples/header_trace"
```

Pass `--suite extension` to either scorer invocation for the MariaDB and BIND set.
Use `--suite postgres` with the original `postgres-16-session.log` for the
second confidence experiment. To collect an equivalent workload with fresh
timestamps and PIDs, run `sh benchmarks/experiments/304/collect-postgres.sh`.
The scorer's digest identifies the original capture.

## Development follow-up (#469)

The BIND query channel is now a regression fixture. It informed work on
hash-delimited numeric endpoints and no longer provides independent evidence
for that change. Keeping the hash outside address and port spans recovered
480 exact ranges on the 240 messages, from 840/1,310 to 1,320/1,550
exact/predicted, with 2,160 expected. Cluster sizes remained 120, 110 and 10.

Recognizing explicitly hexadecimal handles after an at-sign (#470) then
recovered all 240 client handles. Cluster membership changed, losing 45
previously exact name and query-type ranges. In capture order all 1,515
predictions were exact (70.1% recall), with clusters of 120, 105 and 15.
Reversing the physical lines before discovery yielded two clusters of 120
and 1,560 exact predictions (72.2% recall). Neither order recovered the
single annotated group. The capture has one constant query class. The
scorer still expects that value as a parameter on every row.

## Process identifier boundary (#495)

RabbitMQ is now a development fixture. The original frozen scores above
remain the holdout results. Before tuning, the release build at d77cec5
(the same source tree as 7ef540d) still recovered zero process identifiers.
The candidate extends a bracketed level by one token when the discovery
sample has at least three lines, at least 90% show a level at this marker
and every such level is followed by an angle-bracketed numeric triple.
Each component must have one to ten ASCII digits. Angle brackets stay in
the value. This is a structural heuristic. A version in the same position
could look identical. Like other marker extensions, the saved profile
consumes one more word without rechecking the pattern on subsequent rows.

The pilot suite reports the following aggregate results on the verified
capture. Run the existing pilot command above with each release binary.

| RabbitMQ metric | Before | Candidate |
| --- | ---: | ---: |
| Exact timestamps | 172 | 172 |
| Exact levels | 172 | 172 |
| Exact process identifiers | 0 | 172 |
| Exact messages | 0 | 3 |
| Without terminal reset | 0 | 158 |
| Without terminal reset and reference indentation | 0 | 172 |

The last two diagnostics remove one trailing ANSI reset from the prediction,
then also trim leading spaces and tabs from the reference. The strict metric
still compares the emitted value verbatim. Karde retains the terminal reset
on 169 messages and trims leading whitespace on 14 of those. Raw events
remain 25 of 197. Replaying the saved profile produced byte-identical JSONL
for all 197 events. Squid remained at 44 of 44 exact messages.

## Whole-format local tool evaluation (#507)

The parser and default settings were frozen before scoring at 9274595
(tree `88dda139e079a8aaad4aba56c403240cadcd876f`, identical to d22417c).
Two fresh applications wrote native logs from local file operations in a
temporary directory. The workload and filename annotations are original.
The installed package metadata identifies rsync 3.5.2-g41bbd895 as
GPL-3.0-or-later and Git 2.56.1 as GPL-2.0-only. No application source or
captured logs are redistributed. Only the aggregate results, generator and
annotation rules are stored here.

The generator creates 24 files named `sample-00.txt` through `sample-23.txt`
and an empty Git repository. It captures the default rsync file log for a
recursive local copy excluding Git metadata. It also collects GIT_TRACE
from one `git ls-files --stage -- <name>` per untracked file. No network,
existing repository or user configuration is needed. The script checks
both reference sets before invoking Karde. It rejects missing or duplicate
filenames, unexpected messages and mismatched headers.

| Format | Exact messages | Exact / predicted / expected header spans | Raw events | Exact / predicted / expected parameters | GA | CGA |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| rsync | 26/26 | 52/52/52 | 0/26 | 24/24/24 | 1 | 1 |
| Git trace | 0/24 | 48/96/48 | 0/24 | 24/24/24 | 1 | 1 |

The rsync reference uses timestamp and PID, with the transfer indicator
in the message. The Git reference uses time and source location, with
`trace: built-in:` in the message. Karde recovers both reference fields
on every line, but promotes `trace` and `built-in` to additional header
fields. This is sensitive to the annotation convention. The emitted
message starts at the command. Like the rsync fields, these additional
columns have extraction score 1.0, so that score cannot distinguish the
two interpretations.

Only filename operations enter GA, CGA and parameter scoring. The rsync
start and summary remain in the full-file header and message scores.
For each application there is only one operation group with one controlled
variable, the full filename. GA checks that all 24 operations share a
rendered template, CGA that they share a cluster. Neither measures
over-merging here. Exact parameter ranges are compared in source bytes
using the emitted message as a suffix of the annotated line. These short
workloads give no estimate of production prevalence.

Capture digests for the first run were
`458fca2ad4a495e0742ac029e015b63491c5a117d893edf4aa5c0be5ef688117`
(rsync) and `c933a0ffae610c2c9ebd4bb7c348a68379a349f136db5f8c27a3b53b7ae3affe`
(Git). A fresh run gave identical aggregate scores with different times
and process IDs. To reproduce with the frozen tree from the repository root,
use a disposable directory and keep the release build uninstrumented.

```sh
work=$(mktemp -d)
git archive 88dda139e079a8aaad4aba56c403240cadcd876f | tar -xf - -C "$work"
(cd "$work" && cargo build --locked --release)
trace_patch="$PWD/benchmarks/experiments/304/text-trace.patch"
(cd "$work" && git apply "$trace_patch" && cargo build --locked --example header_trace)
python3 -B benchmarks/experiments/304/local_tools.py \
  "$work/target/release/karde" "$work/target/debug/examples/header_trace"
```

## Service log batch (2026-12-23)

MySQL 8.4 error logs from two container runs (default settings, and one with
the general log enabled), an nginx error log, a Vault server log and the
Traefik 3.8 console lines of a container that also writes an access log. The
grammars in [pilot.py](pilot.py) were written from the raw lines and committed
before the parser ran, frozen at `024c56b`. Run with `--suite services`.

MySQL, Vault and Traefik had not been inspected. **nginx had**: the candidate
manifest lists the other nginx capture as peeked with `karde inspect`, so under
whole-format splits its row is not holdout evidence.

| Capture | Annotated lines | Exact messages | Header values found | Raw events over total |
| --- | ---: | ---: | --- | ---: |
| MySQL (default) | 30 | 30 / 30 | 150 / 150 | 0 / 30 |
| MySQL (general log) | 36 | 36 / 36 | 180 / 180 | 0 / 36 |
| Vault | 50 | 3 / 50 | 100 / 100 | 0 / 50 |
| Traefik | 21 | 0 / 21 | 0 / 63 | 25 / 625 |
| nginx error (inspected before) | 26 | 22 / 26 | 78 / 82 | 0 / 26 |

The Vault grammar was wrong. It left the logger name (`core: ...`) in the
message, but hclog prints it as a field of its own. A second grammar, written
after scoring (`--suite vault-named`), gives 50 of 50 exact messages and all 147 header values. Karde infers a
second schema with that name as a field.

nginx writes a connection number (`*3`) after the process id on request lines.
The grammar made it a header field and Karde leaves it in the message.

The Traefik result is a real gap. The file is 96 % access log, and the 21
application lines stay raw. No second schema is discovered for so small a
minority. The lines are kept, so nothing is misread.

These captures are now inspected. Retire any of them that informs a parser
change from later holdout results.

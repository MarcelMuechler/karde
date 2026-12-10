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
boundary. Exact predicted byte ranges and field confidence calibration need
parser instrumentation. The pilot also leaves grouping and parameter spans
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

These are startup-focused captures from one run per application. The pilot
records a RabbitMQ boundary failure and two candidate inputs for future
byte-span evaluation. It does not calibrate field confidence or complete the
holdout protocol. Retain the frozen results and retire any capture used to tune
the parser from future holdout results.

## Reproduce

Run from the repository root with the frozen captures in their local
directory. Parser settings are the defaults, including format discovery.

```sh
cargo build --locked --release --bin karde
python3 benchmarks/experiments/304/pilot.py target/release/karde \
  benchmarks/data/holdout-candidates
```

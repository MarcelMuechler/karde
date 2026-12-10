# Native console log holdout pilot (#304)

The two inputs were collected locally on 2026-12-10 by running the public
`rabbitmq:3` and `ubuntu/squid:latest` Docker images. The captures identify
RabbitMQ 3.13.7 and Squid 6.13. They are whole application captures, outside
the Loghub and hard corpus applications, and both are outside the prior
inspection list in the local candidate manifest. The generator used mutable
tags. The pilot pins the original bytes with SHA-256 digests in
[pilot.py](pilot.py). Local captures can include environment identifiers, so
the repository records the digest, annotation grammar and aggregate counts.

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

## Reproduce

Run from the repository root with the frozen captures in their local
directory. Parser settings are the defaults, including format discovery.

```sh
cargo build --locked --release --bin karde
python3 benchmarks/experiments/304/pilot.py target/release/karde \
  benchmarks/data/holdout-candidates
```

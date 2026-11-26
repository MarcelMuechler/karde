# loglens

Automatic structure discovery for arbitrary text-based log files – with zero configuration.

> **Status:** early development, not usable yet.

Give loglens a log file. It detects format, fields, data types and recurring message templates and
emits structured events together with a schema. Every detection carries a confidence; anything not
reliably recognized is preserved unchanged as raw text.

Available so far: JSON Lines, logfmt and unknown text logs (header fields + message, templates mined from
the message). Lines without recognizable structure are passed through as raw events.

```
loglens inspect app.log                         # What is in this file?
loglens parse app.log --schema schema.json      # Structured events as JSON Lines on stdout
```

Planned:

```
loglens schema generate app.log         # Save the detected schema as a reusable parser
loglens schema export schema.json --format grok|regex|vrl
```

## Scope

| Part | Responsibility |
|---|---|
| **loglens** (this repo) | Discover structure: format, fields, types, templates, multiline events |
| loganalyze (planned) | Evaluate structured events: statistics, anomalies, comparison, correlation |
| Viewer (planned) | GUI, timeline, search |

Not part of loglens: binary formats (EVTX, binary journald – use text exports such as
`journalctl -o json`), log shipping and collector features.

## Development

Planning: [GitHub project](https://github.com/users/MarcelMuechler/projects/4)

```
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Quality benchmark: see [benchmarks/README.md](benchmarks/README.md).

## License

MIT, see [LICENSE](LICENSE).

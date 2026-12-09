# karde

Rust library and CLI for automatic structure discovery in arbitrary text-based log files.
Goal: file in, structured events + schema out, with zero configuration.

**Scope:** karde *discovers structure* (format, fields, types, templates) and produces structured
events. Anything that draws conclusions from already structured data (statistics, anomalies,
comparison, correlation) belongs to the future project **karde-analyze**. GUI/search belong to the viewer (**karde-view**).
Binary formats (EVTX, binary journald), log shipping and embedding VRL are explicitly out of scope.

## Workflow

- Planning lives on GitHub: issues, milestones M0–M3, project https://github.com/users/MarcelMuechler/projects/4
- **Claude works autonomously as project lead and developer:** picks issues, decides, implements,
  reviews and merges. Ask the user only when their opinion or help is essential (e.g. scope
  changes, external accounts, irreversible decisions).
- **Language:** issues, commits, PRs, code, comments and docs in English. Replies to the user in German.
- **Work in blocks** of at most 8 issues. One branch `block-<n>` and one PR per block; merge it
  when CI is green. Per issue: tests + code, one commit.
- Commit message: `#<nr>: <summary>` with `Closes #<nr>` in the body.
- **Decisions are recorded in the issue they belong to**, as a comment when it is closed (what
  was decided and why, measured numbers). The PR description summarizes the block.
- Create new issues whenever needed (set milestone, add to the project). If an issue is too
  coarse or vague, split it into precise issues and close the old one with a reference.

## Issue triage

Issues labeled `needs-triage` are unapproved review
findings, hypotheses, or feature proposals.
- Evaluate evidence and reproduce suspected bugs.
- Distinguish verified facts from assumptions.
- Evaluate alternatives, trade-offs and dependencies.
- Do not optimize exclusively against Loghub.
- An issue becomes eligible for implementation only
  after triage and milestone assignment.
  Which you do. The product owner should only be contacted if you deem it nessecary.

## Principles

- **Rather interpret less than wrongly.** Uncertain things become raw events or get low
  confidence; never dropped, never guessed.
- **Original data is preserved.** Limits and normalization only affect analysis.
- **Decouple components via data boundaries.** Template mining knows neither header nor format.
  Traits only once there is a second implementation.
- **Measure, don't guess.** Detection quality is checked against benchmarks (Loghub).
- **Few dependencies.** New crates only if they replace substantially more than a few lines.
  Heavy dependencies (Parquet, AI) only behind feature flags.

## Layout

One crate with `lib` (engine) and `bin` (CLI). A workspace only once a second crate is needed.

- `src/model.rs` – data model: Source, Event, Schema, Template, Confidence
- `src/input.rs` – input (file, pipe, stdin), capabilities, compression detection
- `src/lines.rs` – lossless line reader with spans, analysis limit, raw fallback
- `src/sample.rs` – bounded sample (start/middle/end) while streaming all lines
- `src/tokens.rs` – type of a single token (timestamp, IP, UUID, …), compound timestamps, levels
- `src/time.rs` – timestamp normalization (ISO 8601, complete/partial)
- `src/format.rs` – `FormatParser` trait, format detection, schema inference
  - `src/format/event.rs` – record → event, profile field corrections
  - `src/format/json.rs`, `src/format/xml.rs`, `src/format/logfmt.rs`, `src/format/syslog.rs`, `src/format/csv.rs`, `src/format/access.rs`, `src/format/cef.rs` – format parsers
- `src/records.rs` – records over several lines: pretty-printed JSON and XML (line-based grouping)
- `src/text.rs` – structure of unknown text logs: message boundary, field layout
  - `src/text/tokenize.rs` – header tokenizer
- `src/drain.rs` – template mining (Drain) on the message, typed parameters, fingerprints
- `src/discover.rs` – end to end: input → structure + event stream (mines templates while streaming)
- `src/output.rs` – JSONL events and schema JSON (the output contract)
- `src/profile.rs` – schema JSON read back as a profile (parse without discovery)
- `src/export.rs` – parser description as regex / Grok pattern / VRL program
- `src/main.rs` – CLI (`inspect`, `parse`, `tail`, `export`)
- `tests/golden/` – golden tests of the output; accept changes with `UPDATE_GOLDEN=1 cargo test --test golden`
- `examples/benchmark.rs` – quality benchmark against Loghub-2.0 (see `benchmarks/README.md`)
- `examples/perf.rs` – throughput, time to first event, peak RSS, order stability

## Commands

```
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
benchmarks/fetch-loghub.sh && cargo run --release --example benchmark
```

CI (`.github/workflows/ci.yml`) runs the first three on Linux and Windows, plus the
benchmark regression check on Linux.

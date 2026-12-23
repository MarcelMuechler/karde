# karde

Automatic structure discovery for arbitrary text-based log files – with zero configuration.

The event and profile formats follow a versioned output contract.

Give karde a log file. It detects format, fields, data types and recurring message templates and
emits structured events together with a schema. Every detection carries a confidence; anything not
reliably recognized is preserved unchanged as raw text.

Supported: JSON Lines, single-line JSON arrays and pretty-printed JSON (also arrays of records), XML (one element per event, also pretty-printed, e.g. Windows Event Viewer exports, log4j XMLLayout), logfmt, CSV/TSV,
W3C extended (IIS) and Zeek logs (columns from the `#Fields` directive), syslog (RFC 3164/5424 with
`<PRI>`, and the `/var/log/syslog` file layout without it), web access logs (Common/Combined), CEF/LEEF, MySQL slow-query file logs and unknown text logs (header fields +
message, templates mined from the message, stack traces and other indented lines joined to their
event).
Input may be UTF-8, UTF-16 or Latin-1, plain or gzip/zstd compressed. Lines without recognizable structure are passed through as raw
events.

```
karde inspect app.log [--explain]                      # What is in this file (and why, also for raw lines)?
karde inspect app.log --json                           # Machine-readable summary
karde inspect app.log --schema schema.json             # Save a profile alongside the summary
karde inspect app.log --quick [--explain]              # Preview formats and fields from a sample
karde parse app.log --schema schema.json               # Structured events as JSON Lines on stdout
karde parse app.log --no-templates                     # Extract fields without mining templates
karde parse app.log --params                           # ... with template parameter values per event
karde parse other.log --profile schema.json            # Reuse the schema, no discovery
karde suggest schema.json > readable.json              # Suggest names for neutral text fields
karde validate other.log --profile schema.json         # Check profile fit and report drift as JSON
karde tail app.log                                     # Like parse, then follows appended lines
karde export schema.json --format regex|grok|vrl       # The parser for other tools
```

`inspect --quick` previews up to 10,000 physical lines within a 16 MiB decompressed
budget. For plain regular files it splits both limits across the start, middle and end.
Pipes and compressed files use only the start. A pipe may block until a limit or EOF.
Each region allows one extra byte to detect incomplete lines. Buffering and decompression
can read ahead. A line crossing a byte limit is omitted, so even the inferred schema can
differ from full discovery. Unsampled layout changes and later read errors may go unnoticed.
`--explain` shows sample evidence. Use full `inspect` for event counts, templates, raw
reasons or a saved `--profile`. Full `inspect --schema schema.json` writes the same
profile as `parse --schema schema.json` without emitting the event stream. It works
with `--explain` and `--profile`. A quick preview cannot save a schema.

`inspect --json` prints one JSON object with `report_version: 1`, `source` and
`schemas` in the schema document format. The source also includes `compression`
(`"gzip"`, `"zstd"` or `null`). The report itself cannot be used as a
profile. Use `--schema` to save a profile separately. Add `--explain` for JSON diagnostics.

Full `--json --explain` reports `raw_reasons` keyed by the same codes as
`validate`, with a count and up to five `first_lines` per reason. Discovery
also reports `evidence` with format scores, excluded sample lines, rejected
text headers and field presence counts for the first schema. A quick preview
only has discovery evidence. A supplied profile skips discovery evidence.

Full `--json --explain` also reports `field_presence` for discovered and saved
schemas. Entry `field_presence[s][f]` counts structured events of schema `s`
containing field `f`, both indexed from zero in schema order. Compare it with
`schema_counts[s]` to find missing values. Explicit nulls count as present.
Raw events and extra keys are excluded. These counts cover the full input.

JSON diagnostics omit sample values. Field names and source paths remain visible.

- `mode: "full"` includes the file-level `format` (a format name, `"mixed"` or
  `null` when undetected), `from_profile`, total `events`, `structured`, `raw`, the
  number of retained `templates` and `unmined` (messages skipped due to mining
  limits). A multiline event counts once. `schema_counts` lists structured event
  counts in schema order, including zeros for unused layouts. Its sum equals
  `structured` and excludes raw events.
- `mode: "quick"` (`--quick --json`) reports only sample evidence. `sample.lines`
  counts physical lines, including `sample.excluded`. `sample.additional_lines`
  counts lines from regions beyond the initial prefix.

Use `--no-templates` with `parse` or `tail` to skip template mining. Events retain their
message and other fields and omit `template`. A saved schema has an empty `templates`
array and remains usable as a profile. Mining resumes when you reuse the profile
without the flag. The option conflicts with `--params`.

A complete JSON array on one line produces one `json_array` event. For example,
`[{"id":1},{"id":2}]` becomes `"fields":{"items":[{"id":1},{"id":2}]}` with one
source span. For one event per object, put the array delimiters on their own lines
and start each object on a separate line. The delimiter lines remain raw events.

Parameter extraction with `--params` reads a regular file twice. Both passes use the same open
file. If its size or modification time changes during extraction, karde reports an error and
skips writing the schema.

Use `karde tail app.log --follow-name` to follow an uncompressed log across rotation.
The source format and encoding should stay consistent. Each replacement or observed truncation
increments `generation` and restarts line numbers and byte offsets. Truncation is observable
when the file shrinks below the read position before it grows again.

The schema document is also a profile: it holds a declarative description of the parser, so files
of the same format can be parsed without discovery, or exported as a regex, a Grok pattern or a Vector (VRL) program
(differences to karde's own parsing are reported as notes).
For a profile with more than one schema, pass `--schema-id 1` to export the second schema.
The zero-based index is the same `schema` ID used in JSONL events.

Use `karde suggest schema.json > readable.json` to make an editable copy with readable
names. Use a different output path because the shell truncates the destination before
launching karde. For text headers, the command renames neutral `field_N` keys to
`timestamp`, `level` or `thread` when semantic, type and extraction confidence each
reach 0.90. It skips competing roles, naming conflicts, message fields and keys already
used by corrections. The original key becomes the field's `source`. Review the result
and pass it to `parse --profile readable.json`.

A worked example: [Veeam quickstart](docs/veeam-quickstart.md).

The output contract (event keys, schema document, versioning and compatibility) is documented in
[`src/output.rs`](src/output.rs).

For W3C and Zeek logs, each column declaration sets the layout for the following rows.
Once discovery identifies a space-delimited W3C log, it can add layouts found near the start of
the source in declaration order, up to four layouts total. An additional layout needs at least
three matching rows and a 90% fit among its sampled rows. It applies after a matching declaration.
A profile can supply layouts absent from the sample. Rows under a declaration without a matching
schema stay raw.

Detected fields can be corrected in the profile: change `name` or `type`, or say where a value
comes from with `"source"` — another key (rename), a list of keys with `"join": " "` (merge), or a key
with `"split": " ", "part": 1` (split). Karde applies these corrections when parsing with the
profile. Export notes identify corrections that the consuming tool needs to apply.

For inferred text headers, discovery checks whether a header learned from half the sample
also fits the other half. With at least ten held-out lines, a fit below 90% discards the
candidate. On smaller samples the check only lowers confidence. `inspect --explain` reports
discarded headers. Known formats and explicitly supplied profiles are unaffected.

## Fixed-width reports

Declare known columns by name and start position with `--fixed-width` on
`inspect`, `parse` or `tail`. Save the layout for later use with `--schema`.

```sh
karde inspect report.log --fixed-width id=0,tag=4,body=8 --schema report.json
karde parse report.log --profile report.json
```

This creates a `fixed_width` profile with optional string fields, preserving
leading zeros. Names must be unique and cannot include commas or equals signs.
Use a saved profile to specify types or select a message for template mining.
The inline option takes the place of `--profile` and cannot be used with `--quick`.

The
[example for util-linux last](docs/last-iso.json) describes the default ISO layout
tested with util-linux 2.42.4. Use it with a report saved in that layout.

```sh
karde parse last.log --profile docs/last-iso.json
```

Set `parser.starts` to strictly increasing zero-based **UTF-8 byte offsets in the
decoded line**, starting at zero. Set `parser.names` to the corresponding unique
source keys. Declare at least two columns. For example, `[0, 9, 22]` assigns bytes
0–8 to the first field, 9–21 to the second, and the rest to the third. Tabs count as
one byte. These offsets differ from screen positions and from the original file
offsets of UTF-16 input.

Only ASCII spaces at the edges of each cell are stripped. Empty cells and absent
trailing columns are missing values. Use `optional: true` for those fields.
A missing required field or a boundary inside a UTF-8 character leaves the row
raw. Each line stands alone. Verify alignment when the producer changes its output
options, since a shifted column can still yield valid text. Automatic discovery
does not infer byte positions. Regex, Grok and VRL export are unsupported for this
format.

## Checking a saved profile

Run `karde validate new.log --profile schema.json` before reusing a profile. It scans
the entire input with that profile, skips template mining and writes one JSON report.
It uses the same value checks and field corrections as `parse --profile`. A changed
message alone does not count as drift.

| Exit | Meaning |
| --- | --- |
| 0 | At least one event and every event fits without extra keys |
| 1 | Input, profile or I/O error |
| 2 | Invalid command line |
| 3 | Raw events, extra keys or empty input |

This is a strict coverage check. Even expected raw lines such as CSV headings,
JSON array delimiters or blank lines count against fit. A raw event alone does
not identify a new format.

Report version 1 uses the following fields. Consumers should allow new keys and
unknown reason codes.

- `events` equals `structured` plus `raw`. `with_extra` counts structured events
  with extra keys. `fit` equals (`structured` minus `with_extra`) divided by `events`,
  or null for empty input. `fits` is true exactly on exit 0.
- `schema_counts` indexes structured event counts by profile schema ID.
  `transitions` counts changes between successive structured events, ignoring
  intervening raw lines. Switching between known layouts is allowed.
- `extra_keys` and `optional_omissions` count individual top-level field occurrences
  on structured events. Optional omissions are allowed. A present null is a value.
  `optional_omissions.by_field` lists each affected column once in profile order,
  with zero-based `schema` and `field_index` plus its full omission `count`. When
  that count equals `schema_counts[schema]`, the column was absent from every
  structured event of that layout.
- `raw_reasons` groups raw events by one primary reason each, including
  `missing_required`, `type_mismatch`, `unknown_fields`, `unrecognized`, `no_schema`,
  `invalid_encoding`, `blank`, `over_limit`, `inactive_layout`, `multiple_schemas`, `multiline`
  and `unknown`. An unsuccessful multiline record can produce several raw lines
  without an individual field diagnosis.
- Each reason, field category and transition summary has a `count` and up to five
  examples in `first`. Examples give the one-based `line` and zero-based byte
  `offset` in the decompressed input. Field names are limited to 80 Unicode scalar
  values with `truncated: true` for longer names. Values and raw lines are omitted.

## Installation

Build the current CLI from source with Rust 1.88 or newer.

```sh
git clone https://github.com/MarcelMuechler/karde.git
cd karde
cargo install --locked --path .
karde --version
```

If you already have a checkout, run the last two commands from its root.
For local library development, add `karde = { path = "../karde" }` under
`[dependencies]` in a sibling project.

The [v0.3.0 binaries](https://github.com/MarcelMuechler/karde/releases/tag/v0.3.0)
predate the rename and use the `loglens` command. The source checkout also
reports version 0.3.0 but builds `karde` with the newer commands documented here.
The `karde` crate at this version is unavailable from crates.io.

For releases that include `SHA256SUMS`, download it alongside the selected
binary and run `sha256sum --check --ignore-missing SHA256SUMS` on Linux.
Check that the selected filename is listed with `OK`.

## Scope

| Part | Responsibility |
|---|---|
| **karde** (this repo) | Discover structure: format, fields, types, templates, multiline events |
| karde-analyze (planned) | Evaluate structured events: statistics, anomalies, comparison, correlation |
| karde-view (planned) | GUI, timeline, search |

Not part of karde: binary formats (EVTX, binary journald – use text exports such as
`journalctl -o json`), log shipping and collector features.

## Development

Planning: [GitHub project](https://github.com/users/MarcelMuechler/projects/4)

```
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Quality benchmark: see [benchmarks/README.md](https://github.com/MarcelMuechler/karde/blob/main/benchmarks/README.md).

## License

MIT, see [LICENSE](LICENSE).

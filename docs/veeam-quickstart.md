# Veeam quickstart: inspect, edit, reuse a profile

All data here is synthetic. Run from the repository or unpacked crate root with `karde` installed (or replace
`karde` with `cargo run --release --`).

## 1. Look at a file

```
karde inspect tests/golden/veeam.log
```

It reports `format: text`, `5 structured, 0 raw` and the fields `field_1` (timestamp), `field_2`
(thread), `field_3` (level) and `message`. Add `--explain` to see why.

## 2. Save the profile and name the timestamp

```
karde parse tests/golden/veeam.log --schema veeam.json > veeam.jsonl
```

In `veeam.json`, change the first field from

```json
"name": "field_1",
```

to

```json
"name": "timestamp",
"source": "field_1",
```

`source` says which parsed value the renamed field takes. Without it the profile expects a value
called `timestamp`, which the parser does not produce, and every line stays raw.

## 3. Parse another file with the same layout

```
karde parse docs/veeam-next.log --profile veeam.json > out.jsonl
```

First line of the output:

```json
{"line":1,"offset":0,"len":71,"schema":0,"fields":{"timestamp":"02.12.2026 22:00:01","field_2":"03","field_3":"Info","message":"Starting job session 'Backup Job 2'"},"normalized":{"timestamp":{"value":"2026-12-02T22:00:01","status":"partial"},"field_3":"info"},"template":0}
```

`fields` holds the text as written. `status: partial` means the log has a local time without a
time zone, and karde does not guess one. If you know the offset of the Veeam server, pass it:
`--timezone +01:00` yields `"value":"2026-12-02T22:00:01+01:00","status":"supplemented"`.
The offset is fixed for the whole file, so mind daylight saving time.

## 4. Find the lines that did not fit

```
karde inspect docs/veeam-next.log --profile veeam.json
```

shows `lines: 4 (3 structured, 1 raw)`. In the JSONL, raw events have `raw` instead of
`schema` and `fields`:

```json
{"line":4,"offset":224,"len":34,"raw":"Job session finished with warnings"}
```

`grep '"raw":' out.jsonl` lists them with their line numbers. A few are normal (free text without
a header); if most lines are raw, the file has another layout than the profile.
`karde inspect docs/veeam-next.log --profile veeam.json --explain` says why lines stayed raw.

## 5. Suggest names for all three fields

Instead of editing each field by hand, generate a separate profile. You can also start
from the edited profile in step 2. Its timestamp correction will stay intact.

```
karde suggest veeam.json > readable.json
karde parse docs/veeam-next.log --profile readable.json > readable.jsonl
```

The first event now has `timestamp`, `thread` (`"03"`), `level` (`"Info"`) and
`message`. The normalized level is `"info"`. Three events still match and the fourth
stays raw. The manual approach gives control over individual names. The suggested
profile applies all unambiguous supported roles in one step and retains the parser
keys in `source`. When exporting a parser, apply these renames in the consumer.

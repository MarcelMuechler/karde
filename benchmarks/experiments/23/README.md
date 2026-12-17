# Fixed-width log rendering (#23)

This experiment uses the layout emitted by util-linux `last` 2.42.4. The
generator writes 24 synthetic Linux login records into a temporary wtmp
file. Sessions vary by user, terminal, host and duration. Six have an empty
host, two lack a logout, and one user and host variant exceeds the display
width. The program reads only the generated file.

`last --time-format=iso` emits padded fields. Its tab-separated mode provides
independent field boundaries in the same record order. The formatter uses
byte widths of 8, 12, 16, 25 and 27 and a trailing duration. The output
can truncate over-width names. The annotations match the displayed values.
[util-linux 2.42.4 `last` formatter](https://github.com/util-linux/util-linux/blob/v2.42.4/login-utils/last.c#L503-L538).

| Method | Result |
| --- | --- |
| Karde discovery on the complete fixed-width report | 0 / 24 session rows structured, 0 / 136 exact field values |
| Karde with [declared profile](../../../docs/last-iso.json) | 24 / 24 exact field tuples, including missing cells |
| Declared ISO widths on the same report | 24 / 24 exact non-empty field tuples |
| Shared-space offsets, learned on 11 completed sessions | 2 / 13 exact non-empty field tuples on held-out sessions |

The common-space rule places an extra cut inside the logout field, where the
dash and timestamp have stable positions. In a separate free-text control it
also splits every word of `Request for 1 items` into its own field. Widening
the required gaps would discard the true separator after a full-width user
or host. Karde accepts a declared layout through a profile. This sample supports exact
column slicing for a known format and gives insufficient evidence for
generic discovery.

When `last` can emit tab separators, add the six column names and pad the
missing duration cell on still-open sessions. Karde then discovers TSV and
recovers all 24 annotated field tuples. The column header and report footer
are emitted as raw events. `--fullnames` can move the following fields in
the display layout when a value exceeds its default width.

## Reproduce

Run on Linux with a C compiler and util-linux `last` with `--tab-separated`.

```sh
cargo build --locked --bin karde
work=$(mktemp -d)
cc -std=c17 -Wall -Wextra -Werror benchmarks/experiments/23/sessions.c \
  -o "$work/sessions"
"$work/sessions" > "$work/wtmp"
python3 benchmarks/experiments/23/evaluate.py target/debug/karde "$work/wtmp"
```

To reproduce the tab-separated path on the same input:

```sh
LC_ALL=C TZ=UTC0 last --time-format=iso --tab-separated -f "$work/wtmp" |
  awk 'BEGIN { FS=OFS="\t"; print "user","tty","host","login","logout","duration" }
       NF == 5 { $6="" }
       { print }' |
  target/debug/karde parse -
```

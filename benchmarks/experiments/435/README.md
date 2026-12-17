# Repeated messages and text header evidence (#435)

On ba98c9c, counting distinct lines at two stages cut false structured events
on one 50,000-line message-only capture from 36,350 to 80. The same change
lost all 44 exact Squid messages and all 700 repeated timestamped records in a
synthetic mixed file. Keep the existing default. These results do not support
a user-facing conservative mode.

## Protocol

The patch is for evaluation only. Known format scoring, sample selection and
subsequent schema validation stay fixed. No Loghub controls were used to
choose the variants.

- **default** runs the existing algorithm.
- **permissive** bypasses the secondary text layout evidence check.
- **claims** counts each distinct line once when checking which remaining
  records a secondary text layout claims. This affects the denominator and
  the typed-column and bracket votes.
- **distinct** uses each distinct nonempty line once in the text fallback,
  including its score, on both whole samples and layout groups. It declines
  text discovery with fewer than two distinct lines.
- **both** combines claims and distinct.

## Results

Cells show structured events. Each synthetic input has 700 target lines and
300 unrelated sentences. The first two inputs have no real header. In the
next four, the 700 target lines have a genuine header or JSON structure.
All synthetic variants emitted 1,000 events.

| Case | default | permissive | claims | distinct | both |
| --- | ---: | ---: | ---: | ---: | ---: |
| Repeated error sentence | 700 | 700 | 700 | 0 | 0 |
| Two alternating error sentences | 700 | 700 | 700 | 700 | 700 |
| Repeated level and component | 700 | 700 | 700 | 0 | 0 |
| Repeated timestamped record | 700 | 700 | 700 | 0 | 0 |
| Varying timestamp | 700 | 700 | 700 | 700 | 700 |
| Repeated JSON | 700 | 700 | 700 | 700 | 700 |
| Private journal message-only capture | 36350 | 45534 | 36350 | 49895 | 80 |

The private capture contributed 13,647 / 4,390 / 13,647 / 19 / 49,920 raw
events respectively. Grouping reduced event totals relative to physical lines
by 3 / 76 / 3 / 86 / 0. No private message text or extracted values are
included here. The capture was already used to diagnose this issue and is
not an unseen test. The result is specific to these bytes.

The two checks interact. Counting unique claims alone still accepts a
single repeated level word as evidence. Dropping singleton layouts alone
allows another layout to claim nearly every line. Two alternating sentences
also defeat the combined check. Declining all repeated headers loses genuine
low-variation records.

### Independent positive controls

The six digest-checked [native captures](../304/README.md) were scored with
the existing pilot. Counts are identical across variants except for Squid.
The structured column counts annotated lines, while raw counts all raw events.

| Capture | Annotated | Structured | Exact messages | Raw | Events |
| --- | ---: | ---: | ---: | ---: | ---: |
| RabbitMQ | 172 | 172 | 0 | 25 | 197 |
| Squid, default / permissive / claims | 44 | 44 | 44 | 1 | 45 |
| Squid, distinct / both | 44 | 44 | 0 | 0 | 45 |
| MariaDB | 51 | 0 | 0 | 57 | 57 |
| BIND named | 123 | 123 | 123 | 0 | 123 |
| BIND query | 240 | 240 | 240 | 0 | 240 |
| PostgreSQL | 49 | 49 | 49 | 0 | 49 |

Squid's timestamp remained correct on all 44 annotated lines, but worker
recovery fell from 3/3 to 0/3 with distinct and both. Comparing only the
raw rate would favor the variants that lost the message boundary.

## Reproduce

Run in a clean checkout from the repository root. The optional negative
capture and the frozen application captures are local inputs.

```sh
git apply benchmarks/experiments/435/evidence.patch
cargo build --locked --release --bin karde
cp target/release/karde target/evidence435
git apply -R benchmarks/experiments/435/evidence.patch
python3 benchmarks/experiments/435/compare.py target/evidence435
# Append --negative PATH for a message-only file.
for mode in default permissive claims distinct both; do
  for suite in pilot extension postgres; do
    KARDE_EVIDENCE="$mode" python3 benchmarks/experiments/304/pilot.py \
      target/evidence435 benchmarks/data/holdout-candidates --suite "$suite"
  done
done
```

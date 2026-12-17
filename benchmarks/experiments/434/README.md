# File benchmark observations (#434)

## Initial smoke run

Release CLI at d4c90f6, rustc 1.98.1, Linux 7.3.8-1-cachyos, Ryzen 7 9700X,
16 logical CPUs. The checkout contained benchmark changes only. The driver
wrote each file on the project filesystem immediately before measurement.
Cache state and other host activity were uncontrolled, including an overlapping
sparse file check. These single runs are smoke checks. Avoid inferring a
throughput ranking from them.

```sh
python3 benchmarks/perf-files.py --large --disk-mib 1024 --budget-seconds 150 \
  --repetitions 1 --directory target > /tmp/files.json
python3 benchmarks/experiments/434/offset.py
```

All 18 runs at 1, 100 and 1024 MiB passed. The disk budget excluded 10 and
30 GiB. 100 GiB was disabled. The 1 GiB files each contained 8,388,608 events.

| Routes | Command | First output (s) | Wall (s) | MiB/s | Last RSS sample (KiB) |
| --- | --- | ---: | ---: | ---: | ---: |
| Stable | inspect | 9.869 | 9.869 | 103.8 | 16556 |
| Stable | parse | 0.072 | 7.634 | 134.1 | 20644 |
| Stable | parse --params | 6.968 | 17.519 | 58.5 | 20924 |
| Distinct | inspect | 9.009 | 9.011 | 113.6 | 16776 |
| Distinct | parse | 0.072 | 7.971 | 128.5 | 20680 |
| Distinct | parse --params | 8.480 | 17.561 | 58.3 | 29932 |

Stable routes retained one template with full coverage. Distinct routes
retained all 8,192 templates at 1 MiB and reached the 10,000 template cap
on both larger inputs. All three commands agreed on 809,200 and 8,378,608
unmined events respectively. Both parse modes preserved the sampled messages
and offsets through the final event.

The separate sparse test writes 4,096 one-MiB lines between two groups of
1,024 normal records. Run it on a filesystem supporting sparse files.
Both parse modes emitted 6,144 events and located the first trailing message
at byte 4,295,098,368. The sustained run below uses a later revision.

## Sustained run through 30 GiB

All 30 invocations finished within the budget. The [full table](sustained.tsv)
includes all five sizes, hashes, CPU and wall seconds, first stdout bytes,
throughput and resident memory. One repetition per case. The clean benchmark
checkout was ba98c9c, with the same Git tree as 253fd73 on main. Linux
7.3.8-1-cachyos, Ryzen 7 9700X, 16 logical CPUs, rustc 1.98.1. The input
was written once on the project filesystem immediately before each set of
three commands, with no cache flush. Other work continued on the host.

| GiB | Routes | Command | First output (s) | Wall (s) | MiB/s | Early → late RSS (KiB) |
| ---: | --- | --- | ---: | ---: | ---: | ---: |
| 10 | Stable | inspect | 95.38 | 95.38 | 107.36 | 16544 → 16900 |
| 10 | Stable | parse | 0.07 | 75.07 | 136.40 | 20356 → 21746 |
| 10 | Stable | parse --params | 68.11 | 175.24 | 58.43 | 16744 → 21968 |
| 10 | Distinct | inspect | 87.38 | 87.38 | 117.19 | 16660 → 16900 |
| 10 | Distinct | parse | 0.07 | 70.42 | 145.42 | 20356 → 20688 |
| 10 | Distinct | parse --params | 70.23 | 142.08 | 72.07 | 18056 → 30904 |
| 30 | Stable | inspect | 288.56 | 288.56 | 106.46 | 16896 → 16896 |
| 30 | Stable | parse | 0.07 | 223.68 | 137.34 | 20488 → 21040 |
| 30 | Stable | parse --params | 209.04 | 523.57 | 58.67 | 16652 → 20864 |
| 30 | Distinct | inspect | 261.24 | 261.24 | 117.59 | 16660 → 16900 |
| 30 | Distinct | parse | 0.07 | 212.03 | 144.88 | 20356 → 21444 |
| 30 | Distinct | parse --params | 214.44 | 422.57 | 72.70 | 17936 → 30696 |

RSS columns use the median of the first and last ten nonzero /proc samples
after two seconds. The two-pass command has a larger late footprint, especially
with distinct routes. Its late median was similar across 10 and 30 GiB.
The sampled /proc estimate can exceed the separately accounted wait4 peak.
Neither is a bound for other workloads. Wall time includes draining JSONL,
and throughput counts the input size once even for the two-pass command.

The 10 and 30 GiB files contained 83,886,080 and 251,658,240 events.
All modes agreed on the counts. One template covered every stable route.
The distinct workloads retained 10,000 templates, leaving 83,876,080 and
251,648,240 messages without a template. Both parse modes checked the
actual messages at offsets 4,294,967,296 and 4,294,967,424 and the final
rows at 10,737,418,112 and 32,212,254,592. The 100 GiB option was off.

Run the first command in a clean checkout of 253fd73 and the second from
a checkout containing the summarizer. Keep the report outside the checkout.

```sh
nice -n 12 python3 benchmarks/perf-files.py --large --disk-mib 30720 \
  --budget-seconds 5400 --timeout 1200 --directory . --repetitions 1 \
  > /tmp/karde-large.json
python3 benchmarks/experiments/434/summarize.py < /tmp/karde-large.json
```

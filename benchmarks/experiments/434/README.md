# File benchmark observations (#434)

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
at byte 4,295,098,368. Sustained memory use at 30 GiB remains unmeasured.

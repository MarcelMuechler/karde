"""Condense a Linux perf-files v2 JSON report into a path-free TSV."""

import csv
import json
from statistics import median
import sys


def summarize(report, output):
    if report["schema_version"] != 2 or report["skipped"]:
        raise ValueError("expected a complete v2 benchmark report")
    writer = csv.writer(output, delimiter="\t", lineterminator="\n")
    writer.writerow([
        "MiB", "workload", "mode", "repetition", "events", "templates", "unmined",
        "first_s", "wall_s", "user_s", "system_s", "MiB_per_s", "peak_KiB",
        "samples", "first_median_KiB", "last_median_KiB", "max_sample_KiB", "sha256",
    ])
    for run in report["results"]:
        size = run["input_bytes"]
        if run["mode"] != "inspect" and size > 2**32 + 128:
            offsets = {event["offset"] for event in run["checked_events"]}
            if not {2**32, 2**32 + 128, size - 128} <= offsets:
                raise ValueError("missing boundary or final event checks")
        # Exclude startup and process teardown. Use disjoint windows only.
        samples = [v for t, v in run["rss_samples_seconds_kib"] if t > 2 and v]
        first, last = ("", "")
        if len(samples) >= 20:
            first, last = median(samples[:10]), median(samples[-10:])
        writer.writerow([
            size // 2**20, run["workload"], run["mode"], run["repetition"],
            run["events"], run.get("templates", ""), run["unmined"],
            *(round(run[key], 4) for key in ("first_output_seconds", "wall_seconds",
                                             "user_seconds", "system_seconds",
                                             "input_mib_per_second")),
            run["peak_rss_kib"], len(samples), first, last, max(samples, default=""), run["sha256"],
        ])


if __name__ == "__main__":
    summarize(json.load(sys.stdin), sys.stdout)

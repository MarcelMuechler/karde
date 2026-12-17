"""Regression checks for the Linux file benchmark. Run with python3 benchmarks/test_perf_files.py."""

import json
from pathlib import Path
import runpy
import signal
import sys
import unittest

driver = runpy.run_path(str(Path(__file__).with_name("perf-files.py")))


class FileBenchmark(unittest.TestCase):
    def setUp(self):
        previous = signal.signal(signal.SIGALRM, driver["expired"])
        self.addCleanup(signal.signal, signal.SIGALRM, previous)

    def test_large_offset(self):
        index = 2**25 + 1
        event = dict(line=index + 1, offset=index * 128, len=127,
                     fields={"message": "routeprimary completed job 100001"})
        driver["check_event"](json.dumps(event), index, "stable")
        event["offset"] %= 2**32
        with self.assertRaises(ValueError):
            driver["check_event"](json.dumps(event), index, "stable")

    def test_split_output(self):
        code = """
import json, sys
for i in range(500):
    print(json.dumps(dict(line=i+1, offset=i*128, len=127, template=0,
                          fields={"message": f"routeprimary completed job {100000+i}"})))
"""
        result = driver["measure"]([sys.executable, "-c", code], "parse",
                                   500 * 128, 500, 5, "stable")
        self.assertEqual([x["line"] for x in result["checked_events"]], [1, 500])
        self.assertLessEqual(result["first_output_seconds"], result["wall_seconds"])

    def test_saturation(self):
        summary = json.dumps(dict(report_version=1, mode="full", events=10001,
                                  structured=10001, raw=0, templates=10000, unmined=1))
        result = driver["measure"](["echo", summary], "inspect", 10001 * 128,
                                   10001, 5, "high-cardinality")
        self.assertEqual(result["unmined"], 1)

    def test_timeout_disarms_timer(self):
        with self.assertRaises(TimeoutError):
            driver["measure"](["sleep", "2"], "parse", 128, 1, .05, "stable")
        self.assertEqual(signal.getitimer(signal.ITIMER_REAL), (0, 0))


if __name__ == "__main__":
    unittest.main()

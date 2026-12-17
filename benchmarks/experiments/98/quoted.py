"""Paired Linux CLI probe for standalone quoted values. Run with old and new binaries."""

import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


def measure(binary, path):
    with tempfile.TemporaryFile() as output:
        start = time.monotonic()
        child = subprocess.Popen([binary, "inspect", "--json", path], stdout=output)
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        elapsed = time.monotonic() - start
        if child.returncode:
            raise RuntimeError(f"inspect exited with {child.returncode}")
        output.seek(0)
        report = json.load(output)
        assert report["structured"] == 50000 and not report["raw"]
        return elapsed, usage.ru_maxrss, report["templates"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs=2)
    args = parser.parse_args()
    cases = {
        "ansi_text": ["Session opened for alpha\x1b[0m", "Session opened for beta\x1b[0m"],
        "ansi": ["Request done in 3ms\x1b[0m", "Request done in 4ms\x1b[0m"],
        "command_path": ['Running "/usr/bin/worker -v /tmp/a.csv" on node',
                         'Running "/usr/bin/worker -v /tmp/b.csv" on node'],
        "command": ['Running "/usr/bin/worker --threads 3" on node',
                    'Running "/usr/bin/worker --threads 4" on node'],
        "path_assignment": ['Saved object path="/tmp/Été rapport.csv" to cache',
                            'Saved object path="/tmp/summary.csv" to cache'],
        "path": ['Saved object "/tmp/Été rapport.csv" to cache',
                 'Saved object "/tmp/weekly 月次 summary.csv" to cache'],
        "filename": ['Saved object "Été rapport.csv" to cache',
                     'Saved object "月次 summary.csv" to cache'],
        "assignment": ['Saved object name="Été rapport.csv" to cache',
                       'Saved object name="月次 summary.csv" to cache'],
        "prose": ['Recorded "network service failed" at gateway',
                  'Recorded "remote host failed" at gateway'],
        "plain": ["Saved object to cache", "Removed object from cache"],
    }
    with tempfile.TemporaryDirectory() as work:
        path = Path(work) / "events.log"
        for name, messages in cases.items():
            with path.open("w", encoding="utf-8") as file:
                for i in range(50000):
                    print(json.dumps({"msg": messages[i % 2]}, ensure_ascii=False), file=file)
            timings = [[], []]
            for i in range(6):
                for index in ((0, 1) if i % 2 == 0 else (1, 0)):
                    timings[index].append(measure(args.binaries[index], path))
            for index, runs in enumerate(timings):
                wall, rss, templates = map(statistics.median, zip(*runs))
                print(name, index, round(wall * 1000, 1), rss, templates, flush=True)


if __name__ == "__main__":
    main()

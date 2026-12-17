"""Compare complete quick inspection reports and elapsed times for #511."""

import argparse
import json
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs=2)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        for case, width, count in [("sparse", 1, 5000), ("dense", 8, 5000), ("wide", 96, 1000)]:
            path = Path(work) / case
            with path.open("w") as stream:
                for i in range(count):
                    row = {f"k{i}": i} if case == "sparse" else {f"k{j}": i + j for j in range(width)}
                    print(json.dumps({**row, "msg": "ok"}), file=stream)
            times = [[], []]
            report = None
            for turn in range(6):
                for index in ((0, 1) if turn % 2 == 0 else (1, 0)):
                    cmd = [args.binaries[index], "inspect", "--quick", "--json", "--explain", path]
                    start = time.perf_counter()
                    output = subprocess.check_output(cmd)
                    times[index].append(1000 * (time.perf_counter() - start))
                    if report is None:
                        report = output
                    if output != report:
                        raise ValueError(f"{case}: reports differ")
            evidence = json.loads(report)["evidence"]["fields"]
            if len(evidence) != (count if case == "sparse" else width) + 1:
                raise ValueError(f"{case}: unexpected field count")
            print(case, *(round(statistics.median(t), 1) for t in times), flush=True)


if __name__ == "__main__":
    main()

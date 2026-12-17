"""Measure header claims without printing log content or learned fields."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

MODES = ("default", "permissive", "claims", "distinct", "both")


def cases():
    other = [f"worker{i} tried to connect to backend number {i}" for i in range(300)]
    repeated = "error opening file: permission denied"
    yield "prose", [repeated] * 700 + other
    yield "two-errors", [repeated, "error opening file: not found"] * 350 + other
    yield "level", ["ERROR gateway: request failed"] * 700 + other
    yield "timestamp", ["2026-01-01 10:00:00 INFO gateway: ready"] * 700 + other
    yield "varying", [f"2026-01-01 10:00:{i % 60:02} INFO gateway: ready" for i in range(700)] + other
    yield "json", ['{"level":"info","message":"ready"}'] * 700 + other


def measure(binary, path, mode):
    result = subprocess.run(
        [binary, "inspect", "--json", path], capture_output=True,
        env={**os.environ, "KARDE_EVIDENCE": mode}, check=True,
    )
    report = json.loads(result.stdout)
    return report["structured"], report["raw"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--negative", type=Path, help="Local message-only capture")
    args = parser.parse_args()
    print("case", *MODES, sep="\t")
    with tempfile.TemporaryDirectory() as work:
        path = Path(work) / "input.log"
        for name, lines in cases():
            path.write_text("\n".join(lines) + "\n", encoding="utf-8")
            print(name, *(measure(args.binary, path, m) for m in MODES), sep="\t")
    if args.negative:
        print("negative", *(measure(args.binary, args.negative, m) for m in MODES), sep="\t")


if __name__ == "__main__":
    main()

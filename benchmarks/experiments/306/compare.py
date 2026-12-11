"""Compare message-only miners with frozen inputs and no tuning."""

import argparse
from collections import defaultdict
import csv
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
from statistics import median
import subprocess
import sys
import tempfile
from time import perf_counter


HERE = Path(__file__).resolve().parent
PILOT = runpy.run_path(str(HERE.parent / "304" / "pilot.py"))
ALGORITHMS = ("Karde", "Drain", "Drain3", "Spell", "Brain", "Logram")
DEVELOPMENT = ("HDFS", "OpenSSH", "Proxifier")
HOLDOUT = {
    "svc-h-maria.err": (
        "Starting MariaDB <*> source revision <*> server_uid <*> as process <*>",
        "InnoDB: Number of transaction pools: <*>",
        "InnoDB: Completed initialization of buffer pool",
        "InnoDB: End of log at LSN=<*>",
        "InnoDB: log sequence number <*>; transaction id <*>",
        "Plugin '<*>' is disabled.",
        "mariadbd: Event Scheduler: Loaded <*> events",
        "mariadbd: ready for connections.",
        "Server socket created on IP: '<*>', port: '<*>'.",
    ),
    "sys-bind-named.log": (
        "zone <*>: loaded serial <*>",
        "automatic empty zone: <*>",
        "all zones loaded",
        "running",
        "received control channel command '<*>'",
        "configuring command channel from '<*>'",
        "reloading configuration succeeded",
        "reloading zones succeeded",
    ),
    "sys-bind-query.log": (
        "client @<*> <*>#<*> (<*>): query: <*> <*> <*> <*> (<*>)",
    ),
}


def load_inputs(root):
    for name in DEVELOPMENT:
        path = root / "loghub-2k" / name / f"{name}_2k.log_structured_corrected.csv"
        with path.open(encoding="utf-8", newline="") as handle:
            rows = list(csv.DictReader(handle))
        yield name, [(row["Content"], row["EventTemplate"]) for row in rows]

    for name, templates in HOLDOUT.items():
        digest, grammar = PILOT["EXTENSION"][name]
        data = (root / "holdout-candidates" / name).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError(f"{name} differs from the frozen capture")
        spans, _ = PILOT["annotate"](data, grammar)
        patterns = [
            (re.compile(r"\S+".join(map(re.escape, template.split("<*>")))), template)
            for template in templates
        ]
        rows = []
        for row in spans.values():
            start, end = row["message"]
            message = data[start:end].decode()
            matches = [template for pattern, template in patterns if pattern.fullmatch(message)]
            assert len(matches) <= 1
            rows.append((message, next(iter(matches), None)))
        yield name, rows


def normalize(text):
    return " ".join(text.split())


def score(predictions, annotations):
    expected = defaultdict(set)
    detected = defaultdict(set)
    covered = exact = 0
    assert len(predictions) == len(annotations)
    for index, (prediction, truth) in enumerate(zip(predictions, annotations)):
        if prediction is not None:
            detected[normalize(prediction)].add(index)
        if truth is not None:
            expected[normalize(truth)].add(index)
            covered += prediction is not None
            exact += prediction is not None and normalize(prediction) == normalize(truth)
    annotated = set().union(*expected.values())
    truth_groups = {frozenset(group) for group in expected.values()}
    predictions_touching_truth = {
        frozenset(group) for group in detected.values() if group & annotated
    }
    matched = truth_groups & predictions_touching_truth
    return {
        "rows": len(annotations),
        "annotated": len(annotated),
        "covered": covered,
        "truth_groups": len(expected),
        "predicted_groups": len(detected),
        "ga": sum(map(len, matched)) / len(annotated),
        "fga": 2 * len(matched) / (len(truth_groups) + len(predictions_touching_truth)),
        "pa": exact / len(annotated),
    }


def run(args, work, name, rows, order):
    source = work / "messages.log"
    # These backends consume one physical line per message. Trimming here gives
    # each backend identical input before its own tokenization rules run.
    messages = [message.strip() for message, _ in rows]
    assert all(message and "\n" not in message and "\r" not in message for message in messages)
    source.write_text("\n".join(messages) + "\n", encoding="utf-8")
    prediction = work / "prediction.jsonl"
    usage = work / "usage.tsv"
    report = {}
    for algorithm in args.algorithms:
        samples = []
        last_predictions = None
        if algorithm == "Karde":
            command = [str(args.karde.resolve())]
        else:
            command = [
                sys.executable, str(HERE / "reference.py"), algorithm, str(source), str(prediction)
            ]
        for _ in range(args.repeat):
            start = perf_counter()
            with source.open("rb") as stdin, prediction.open("wb") as stdout:
                result = subprocess.run(
                    [args.time, "-f", "%M", "-o", str(usage), *command],
                    stdin=stdin,
                    stdout=stdout if algorithm == "Karde" else subprocess.DEVNULL,
                    stderr=subprocess.PIPE,
                    env={**os.environ, "PYTHONHASHSEED": "0", "OPENBLAS_NUM_THREADS": "1"},
                    text=True,
                    timeout=120,
                )
            seconds = perf_counter() - start
            if result.returncode:
                report[algorithm] = {"error": result.stderr.strip().splitlines()[-1]}
                break
            predicted = [json.loads(row) for row in prediction.read_bytes().splitlines()]
            assert last_predictions is None or predicted == last_predictions
            last_predictions = predicted
            samples.append((seconds, int(usage.read_text())))
        else:
            report[algorithm] = score(last_predictions, [truth for _, truth in rows])
            elapsed, rss = zip(*samples)
            report[algorithm].update(seconds=median(elapsed), peak_kib=median(rss))
    print(json.dumps({"capture": name, "order": order, "results": report}, sort_keys=True), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("karde", type=Path, help="compiled message-only adapter")
    parser.add_argument("data", type=Path, help="benchmarks/data directory")
    parser.add_argument("--time", default="/usr/bin/time", help="GNU time executable")
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--algorithms", nargs="+", choices=ALGORITHMS, default=ALGORITHMS)
    args = parser.parse_args()
    if args.repeat < 1:
        parser.error("--repeat must be positive")
    inputs = list(load_inputs(args.data))
    with tempfile.TemporaryDirectory() as work:
        for name, rows in inputs:
            run(args, Path(work), name, rows, "capture")
            if name in HOLDOUT:
                run(args, Path(work), name, rows[::-1], "reverse")


if __name__ == "__main__":
    main()

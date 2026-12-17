"""Compare column gutters against util-linux's tab-separated `last` output."""

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import subprocess
import tempfile


def learn_slices(lines):
    """Split at runs of spaces shared by every training line."""
    columns = []
    start = 0
    for index, chars in enumerate(zip(*lines)):
        if all(char == " " for char in chars):
            if start < index:
                columns.append(slice(start, index))
            start = index + 1
    columns.append(slice(start, None))
    return columns


def by_position(line, columns):
    return [value for column in columns if (value := line[column].strip())]


def evaluate(binary, wtmp):
    command = ["last", "--time-format=iso", "-f", str(wtmp)]
    env = {**os.environ, "LC_ALL": "C", "TZ": "UTC0"}
    fixed = subprocess.check_output(command, env=env)
    report, _ = fixed.decode().split("\n\n", 1)
    rows = report.splitlines()
    tabbed = subprocess.check_output([*command, "--tab-separated"], env=env, text=True)
    tab_rows, _ = tabbed.split("\n\n", 1)
    truth = [[value.strip() for value in line.split("\t")] for line in tab_rows.splitlines()]
    assert len(rows) == len(truth) == 24
    # last.c uses an ISO layout of 8, 12, 16, 25 and 27 bytes, plus a space
    # between columns and a trailing duration. Optional trailing cells vanish.
    boundaries = [0, 9, 22, 39, 65, 93, None]
    declared = [slice(start, end) for start, end in zip(boundaries, boundaries[1:])]
    for line, values in zip(rows, truth):
        assert by_position(line, declared) == [value for value in values if value]
        assert line.split() == " ".join(values).split()

    with tempfile.TemporaryDirectory() as work:
        path = Path(work) / "last.log"
        path.write_bytes(fixed)
        command = [str(binary.resolve()), "parse", str(path)]
        output = subprocess.check_output(command)
        profile = Path(__file__).resolve().parents[3] / "docs" / "last-iso.json"
        declared_output = subprocess.check_output([*command, "--profile", str(profile)])
        parsed = [json.loads(row) for row in declared_output.splitlines()]
        names = json.loads(profile.read_bytes())["schemas"][0]["parser"]["names"]
        assert len(parsed) == len(fixed.splitlines())
        for event, expected in zip(parsed, truth):
            assert [event["fields"].get(name, "") for name in names] == expected + [""] * (len(names) - len(expected))
        assert all("raw" in event for event in parsed[len(truth):])
    events = {event["line"]: event for event in map(json.loads, output.splitlines())}
    hits = total = structured = 0
    for index, values in enumerate(truth, 1):
        event = events.get(index, {})
        structured += event.get("schema") is not None
        present = Counter(event.get("fields", {}).values())
        expected = Counter(value for value in values if value)
        hits += sum((expected & present).values())
        total += sum(expected.values())

    # Train on completed sessions and keep the open sessions in the test set.
    training = rows[2:13]
    held_out = rows[:2] + rows[13:]
    expected = truth[:2] + truth[13:]
    columns = learn_slices(training)
    score = sum(
        by_position(line, columns) == [value for value in values if value]
        for line, values in zip(held_out, expected)
    )
    print(f"Karde structured {structured}/{len(truth)}, exact field values {hits}/{total}")
    print(f"Karde declared profile matches {len(truth)}/{len(truth)} rows")
    print(f"Declared columns match {len(truth)}/{len(truth)} rows")
    print(f"Gutter column starts {[column.start for column in columns]}")
    print(f"Gutter exact non-empty fields {score}/{len(held_out)} held-out rows")

    prose = [f"2026-03-04 10:00:{i:02} INFO Request for {i + 1} items" for i in range(8)]
    print("Prose gutter fields", by_position(prose[0], learn_slices(prose)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("wtmp", type=Path)
    args = parser.parse_args()
    evaluate(args.binary, args.wtmp)

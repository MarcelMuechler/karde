"""Generate native tool logs in isolation and score fixed annotations (#507)."""

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from pilot import annotate, evaluate, measure_spans


NAMES = [f"sample-{i:02}.txt" for i in range(24)]
HEADERS = {
    "rsync": re.compile(
        rb"(?P<timestamp>\d{4}/\d\d/\d\d \d\d:\d\d:\d\d) \[(?P<pid>\d+)\] (?P<message>.+)"
    ),
    "git": re.compile(
        rb"(?P<timestamp>\d\d:\d\d:\d\d\.\d{6}) (?P<location>git\.c:\d+) +(?P<message>.+)"
    ),
}
PREFIX = {"rsync": b">f+++++++++ ", "git": b"trace: built-in: git ls-files --stage -- "}


def collect(root):
    env = dict(PATH=os.environ["PATH"], HOME=str(root), TZ="UTC", LC_ALL="C",
               GIT_CONFIG_NOSYSTEM="1")
    source = root / "source"
    source.mkdir()
    (root / "dest").mkdir()
    subprocess.run(["git", "init", "-q"], cwd=source, env=env, check=True)
    for name in NAMES:
        (source / name).write_bytes(b"fixture\n")
        subprocess.run(["git", "ls-files", "--stage", "--", name], cwd=source,
                       env={**env, "GIT_TRACE": str(root / "git")}, check=True)
    subprocess.run(["rsync", "-r", "--exclude=.git", "--log-file=rsync",
                    "source/", "dest/"], cwd=root, env=env, check=True)


def reference(root, tool):
    data = (root / tool).read_bytes()
    rows, count = annotate(data, HEADERS[tool])
    if len(rows) != count:
        raise ValueError(f"{tool}: unrecognized header")
    expected = {}
    seen = []
    other = Counter()
    for line, spans in rows.items():
        start, end = spans["message"]
        message = data[start:end]
        if message.startswith(PREFIX[tool]):
            name = message[len(PREFIX[tool]):]
            seen.append(name.decode("ascii"))
            expected[line] = (end - len(name), end)
        elif message == b"building file list":
            other["start"] += 1
        elif re.fullmatch(rb"sent \d+ bytes  received \d+ bytes  total size \d+", message):
            other["summary"] += 1
        else:
            raise ValueError(f"{tool}: unrecognized message on line {line}")
    extras = Counter(start=1, summary=1) if tool == "rsync" else Counter()
    if sorted(seen) != NAMES or other != extras:
        raise ValueError(f"{tool}: unexpected file operations")
    return data, rows, count, expected


def score(binary, trace, root, tool, reference_data):
    data, rows, count, expected = reference_data
    path = root / tool
    schema = root / "schema.json"
    output = subprocess.check_output([binary, "parse", path, "--params", "--schema", schema])
    events = [json.loads(row) for row in output.splitlines()]
    doc = json.loads(schema.read_bytes())
    schemas = doc["schemas"]
    report = evaluate(data, rows, count, schemas, events)
    report["sha256"] = hashlib.sha256(data).hexdigest()
    report["header_spans"] = measure_spans(trace, path, rows)
    # Grouping is restricted to the known file operations. Each tool has one
    # expected group, so only fragmentation is observable in this subset.
    groups, templates = Counter(), Counter()
    exact = predicted = 0
    for event in events:
        line = event["line"]
        if line not in expected:
            continue
        if "template" in event:
            cluster = event["template"]
            groups[cluster] += 1
            templates[doc["templates"][cluster]["template"]] += 1
        params = event.get("params", [])
        predicted += len(params)
        if not params:
            continue
        message = event["fields"][schemas[event["schema"]]["message"]].encode()
        end = rows[line]["message"][1]
        base = end - len(message)
        if base < event["offset"] or data[base:end] != message:
            continue
        spans = set()
        for param in params:
            start = param["offset"]
            stop = start + param["len"]
            assert message[start:stop].decode() == param["value"]
            spans.add((base + start, base + stop))
        exact += expected[line] in spans
    report["operations"] = dict(
        expected=len(expected), predicted=predicted, exact=exact,
        cga=int(len(expected) in groups.values()), ga=int(len(expected) in templates.values()),
        clusters=sorted(groups.values(), reverse=True),
        templates=sorted(templates.values(), reverse=True),
    )
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("trace", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        root = Path(work)
        collect(root)
        references = {tool: reference(root, tool) for tool in HEADERS}
        for tool, ref in references.items():
            result = score(args.binary.resolve(), args.trace.resolve(), root, tool, ref)
            print(tool, json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()

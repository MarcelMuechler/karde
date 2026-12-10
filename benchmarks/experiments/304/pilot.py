"""Measure header value and message recovery on two Docker captures."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tempfile


CAPTURES = {
    "svc-h-rabbit.out": (
        "e3058ff8ced8d48c839907ef8a28bd6995f0e8e81aac76a02252eba81c629026",
        re.compile(
            rb"(?:\x1b\[[0-9;]*m)?"
            rb"(?P<timestamp>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{6}[+-]\d{2}:\d{2})"
            rb" \[(?P<level>[a-z]+)\] (?P<pid><\d+\.\d+\.\d+>) "
            rb"(?P<message>.*?)(?:\x1b\[0m)?"
        ),
    ),
    "svc-h-squid.out": (
        "408ce16fb7c4009061ac87a92b9b3ad97d76a01952aed4c74b68914a9df8aa32",
        re.compile(
            rb"(?P<timestamp>\d{4}/\d{2}/\d{2} \d{2}:\d{2}:\d{2})"
            rb"(?: (?P<worker>pinger))?\| (?P<message>.*)"
        ),
    ),
}


def annotate(data, grammar):
    rows = {}
    lines = data.splitlines(keepends=True)
    offset = 0
    for number, line in enumerate(lines, 1):
        content = line.rstrip(b"\r\n")
        match = grammar.fullmatch(content)
        if match:
            spans = {
                name: (offset + match.start(name), offset + match.end(name))
                for name, value in match.groupdict().items()
                if value is not None
            }
            rows[number] = spans
        offset += len(line)
    assert offset == len(data)
    return rows, len(lines)


def evaluate(data, rows, line_count, schemas, events):
    prediction = {event["line"]: event for event in events}
    assert len(prediction) == len(events)
    header_totals = Counter(
        name for spans in rows.values() for name in spans if name != "message"
    )
    counts = Counter()
    header_hits = Counter()
    for line, spans in rows.items():
        event = prediction.get(line, {})
        schema = event.get("schema")
        if schema is None:
            continue
        counts["structured_annotated"] += 1
        message_key = schemas[schema].get("message")
        fields = event["fields"]
        start, end = spans["message"]
        counts["messages_exact"] += fields.get(message_key) == data[start:end].decode()
        values = Counter(
            value for name, value in fields.items()
            if name != message_key and isinstance(value, str)
        )
        for label, (start, end) in spans.items():
            if label == "message":
                continue
            expected = data[start:end].decode()
            if values[expected] > 0:
                header_hits[label] += 1
                values[expected] -= 1
    return {
        "physical_lines": line_count,
        "annotated_lines": len(rows),
        "header_exact_values": {
            name: [header_hits[name], total] for name, total in header_totals.items()
        },
        "formats": [schema["format"] for schema in schemas],
        "events": len(events),
        "raw_events": sum(event.get("schema") is None for event in events),
        "structured_annotated": counts["structured_annotated"],
        "messages_exact": counts["messages_exact"],
    }


def measure_spans(trace, capture, rows):
    remaining = Counter(
        (line, *span) for line, spans in rows.items()
        for name, span in spans.items() if name != "message"
    )
    expected = sum(remaining.values())
    counts = {}
    output = subprocess.check_output([str(trace.resolve()), str(capture)], text=True)
    for row in output.splitlines():
        line, start, end, evidence, confidence = row.split("\t")
        key = tuple(map(int, (line, start, end)))
        if key[0] not in rows:
            continue
        group = counts.setdefault(evidence, {}).setdefault(confidence, Counter())
        group["predicted"] += 1
        if remaining[key]:
            group["exact"] += 1
            remaining[key] -= 1
    return {
        "expected": expected,
        "missed": sum(remaining.values()),
        "predicted_by_evidence_and_confidence": counts,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("captures", type=Path)
    parser.add_argument("--trace", type=Path, help="instrumented header_trace example")
    args = parser.parse_args()
    inputs = []
    for name, (digest, grammar) in CAPTURES.items():
        data = (args.captures / name).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            parser.error(f"{name} differs from the frozen capture")
        rows, line_count = annotate(data, grammar)
        inputs.append((name, data, rows, line_count))
    with tempfile.TemporaryDirectory() as work:
        for name, data, rows, line_count in inputs:
            # Run against exactly the bytes verified and annotated above.
            capture = Path(work) / name
            capture.write_bytes(data)
            schema = Path(work) / "schema.json"
            output = subprocess.run(
                [str(args.binary.resolve()), "parse", str(capture), "--schema", str(schema)],
                check=True,
                stdout=subprocess.PIPE,
            ).stdout
            events = [json.loads(row) for row in output.splitlines()]
            schemas = json.loads(schema.read_bytes())["schemas"]
            summary = evaluate(data, rows, line_count, schemas, events)
            if args.trace:
                summary["header_spans"] = measure_spans(args.trace, capture, rows)
            print(name, json.dumps(summary, sort_keys=True))


if __name__ == "__main__":
    main()

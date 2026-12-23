"""Measure message and header recovery on frozen application captures."""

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

BIND_HEADER = (
    rb"(?P<timestamp>\d{2}-[A-Z][a-z]{2}-\d{4} \d{2}:\d{2}:\d{2}\.\d{3})"
    rb" (?P<category>[a-z][a-z0-9-]*): (?P<level>[a-z]+(?: \d+)?): "
)

EXTENSION = {
    "svc-h-maria.err": (
        "fc776d31accdc0aeda1aaf4787a02d70141ed73e563611aa4b93f9cf647b143b",
        re.compile(
            rb"(?P<timestamp>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2})"
            rb" +(?P<thread>\d+) \[(?P<level>Note|Warning|ERROR)\] (?P<message>.*)"
        ),
    ),
    "sys-bind-named.log": (
        "84cfa12f75c6a8a49999c095515184a7283b6c522a5c6ef941fc764b7ff78d1c",
        re.compile(BIND_HEADER + rb"(?P<message>.*)"),
    ),
    "sys-bind-query.log": (
        "6859ab3f886ff432f3e1979e17666dcecab81ab141895629cb57612379787589",
        re.compile(BIND_HEADER + rb"(?P<message>.*)"),
    ),
}

POSTGRES_PREFIX = (
    rb"(?P<timestamp>\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3} UTC)"
    rb" \[(?P<pid>\d+)\]"
)
POSTGRES_SUFFIX = rb" (?P<level>[A-Z]+):  (?P<message>.*)"
POSTGRES_COMBINED = re.compile(
    POSTGRES_PREFIX + rb"(?: (?P<session>[^ @]+@[^ ]+))?" + POSTGRES_SUFFIX
)
POSTGRES = {
    "postgres-16-session.log": (
        "776fa1187bbe577e82e4bd54f9e922bf41f5347b5996a2d2034936fcfd79c89f",
        re.compile(
            POSTGRES_PREFIX
            + rb"(?: (?P<user>[^ @]+)@(?P<database>[^ ]+))?"
            + POSTGRES_SUFFIX
        ),
    ),
}

# Third batch: formats not inspected during development. Grammars were written
# from the raw captures and the producers' formats before running the parser.
MYSQL = re.compile(
    rb"(?P<timestamp>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{6}Z)"
    rb" (?P<thread>\d+) \[(?P<level>System|Note|Warning|ERROR)\]"
    rb" \[(?P<code>MY-\d{6})\] \[(?P<subsystem>[A-Za-z]+)\] (?P<message>.*)"
)
SERVICES = {
    "svc-h-mysql.err": (
        "dd0bf0303d93a38d7ecd90684f7d2dc2b01f983972bc8f152f2491d38fa3b923", MYSQL),
    "svc-v-mysql.err": (
        "ded0fefebbdb33dcf992d1641abec7a1929ebe222679e878e085a7a2f11d79de", MYSQL),
    "svc-h-nginx.err": (
        "5c81c523d0eaf9a15cb878f2bc0375e0b8c018e60937645035b3785240d9d610",
        re.compile(
            rb"(?P<timestamp>\d{4}/\d{2}/\d{2} \d{2}:\d{2}:\d{2})"
            rb" \[(?P<level>[a-z]+)\] (?P<process>\d+#\d+): (?:(?P<connection>\*\d+) )?"
            rb"(?P<message>.*)"
        ),
    ),
    "svc-h-vault.err": (
        "c62cca68b19b4b19ec507eba264af1d890f67db97afb7cf62b869c0806a579be",
        re.compile(
            rb"(?P<timestamp>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z)"
            rb" \[(?P<level>TRACE|DEBUG|INFO|WARN|ERROR)\] +(?P<message>.*)"
        ),
    ),
    "svc-v-traefik.out": (
        "58fe23d0575f441bd992f3a66c11235b6c438643c84e8fc4ca6da1812a185ced",
        re.compile(
            rb"(?:\x1b\[[0-9;]*m)*(?P<timestamp>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z)"
            rb"(?:\x1b\[[0-9;]*m)* (?:\x1b\[[0-9;]*m)*(?P<level>TRC|DBG|INF|WRN|ERR)"
            rb"(?:\x1b\[[0-9;]*m)* (?:\x1b\[[0-9;]*m)*(?P<caller>[^ \x1b]+\.go:\d+)"
            rb"(?:\x1b\[[0-9;]*m)* >(?:\x1b\[0m)? (?P<message>.*)"
        ),
    ),
}

# Second reading of the Vault lines, written after scoring: hclog prints the
# name of a named logger as `name: ` before the message.
VAULT_NAMED = {
    "svc-h-vault.err": (
        SERVICES["svc-h-vault.err"][0],
        re.compile(
            rb"(?P<timestamp>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z)"
            rb" \[(?P<level>TRACE|DEBUG|INFO|WARN|ERROR)\] +"
            rb"(?:(?P<logger>[a-z][a-z0-9._-]*): )?(?P<message>.*)"
        ),
    ),
}

# The documented BIND query record has one message layout. Capture the typed
# fields independently of the parser, including fields constant in this run.
BIND_QUERY = re.compile(
    rb"client @(?P<client>0x[0-9a-f]+) (?P<address>[0-9a-f.:]+)#(?P<port>\d+)"
    rb" \((?P<client_name>[^ )]+)\): query: (?P<qname>\S+) (?P<qclass>\S+)"
    rb" (?P<qtype>\S+) (?P<flags>\S+) \((?P<destination>[0-9a-f.:]+)\)"
)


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
        actual = fields.get(message_key)
        expected = data[start:end].decode()
        counts["messages_exact"] += actual == expected
        if isinstance(actual, str):
            without_reset = actual.removesuffix("\x1b[0m")
            counts["without_reset"] += without_reset == expected
            counts["without_reset_indent"] += without_reset == expected.lstrip(" \t")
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
        "without_reset": counts["without_reset"],
        "without_reset_indent": counts["without_reset_indent"],
    }


def evaluate_bind_queries(data, rows, schemas, events, templates):
    truth = {}
    for line, spans in rows.items():
        start, end = spans["message"]
        match = BIND_QUERY.fullmatch(data[start:end])
        if match:
            truth[line] = {
                (start + match.start(name), start + match.end(name))
                for name in match.groupdict()
            }
    assert truth
    by_line = {event["line"]: event for event in events}
    groups = Counter()
    exact = predicted = expected = 0
    for line, values in truth.items():
        event = by_line.get(line, {})
        cluster = event.get("template")
        if cluster is not None:
            groups[cluster] += 1
        params = event.get("params", [])
        expected += len(values)
        predicted += len(params)
        schema = event.get("schema")
        if schema is None:
            continue
        field = schemas[schema].get("message")
        message = event["fields"].get(field)
        if not isinstance(message, str):
            continue
        message = message.encode()
        _, end = rows[line]["message"]
        start = end - len(message)
        if start < event["offset"] or data[start:end] != message:
            continue
        for param in params:
            offset = param["offset"]
            stop = offset + param["len"]
            assert message[offset:stop].decode() == param["value"]
            span = (start + offset, start + stop)
            if span in values:
                exact += 1
                values.remove(span)
    template_counts = Counter()
    for cluster, count in groups.items():
        template_counts[templates[cluster]["template"]] += count
    return {
        "annotated_queries": len(truth),
        "cluster_sizes": sorted(groups.values(), reverse=True),
        "template_sizes": sorted(template_counts.values(), reverse=True),
        "cga": int(len(truth) in groups.values()),
        "ga": int(len(truth) in template_counts.values()),
        "parameter_spans": {"exact": exact, "predicted": predicted, "expected": expected},
    }


def measure_spans(trace, capture, rows):
    remaining = Counter(
        (line, *span) for line, spans in rows.items()
        for name, span in spans.items() if name != "message"
    )
    expected = sum(remaining.values())
    counts = {}
    covered = set()
    output = subprocess.check_output([str(trace.resolve()), str(capture)], text=True)
    for row in output.splitlines():
        line, start, end, evidence, confidence = row.split("\t")
        key = tuple(map(int, (line, start, end)))
        if key[0] not in rows:
            continue
        covered.add(key[0])
        group = counts.setdefault(evidence, {}).setdefault(confidence, Counter())
        group["predicted"] += 1
        if remaining[key]:
            group["exact"] += 1
            remaining[key] -= 1
    return {
        "expected": expected,
        "missed": sum(remaining.values()),
        "annotated_lines": len(rows),
        "covered_lines": len(covered),
        "predicted_by_evidence_and_confidence": counts,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("captures", type=Path)
    parser.add_argument("--trace", type=Path, help="instrumented header_trace example")
    suites = {"pilot": CAPTURES, "extension": EXTENSION, "postgres": POSTGRES,
              "services": SERVICES, "vault-named": VAULT_NAMED}
    parser.add_argument("--suite", choices=suites, default="pilot")
    args = parser.parse_args()
    inputs = []
    for name, (digest, grammar) in suites[args.suite].items():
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
            command = [str(args.binary.resolve()), "parse", str(capture), "--schema", str(schema)]
            bind_query = name == "sys-bind-query.log"
            if bind_query:
                command.append("--params")
            output = subprocess.check_output(command)
            events = [json.loads(row) for row in output.splitlines()]
            profile = json.loads(schema.read_bytes())
            schemas = profile["schemas"]
            summary = evaluate(data, rows, line_count, schemas, events)
            if bind_query:
                summary["queries"] = evaluate_bind_queries(
                    data, rows, schemas, events, profile["templates"]
                )
            if args.trace:
                summary["header_spans"] = measure_spans(args.trace, capture, rows)
                if name in POSTGRES:
                    combined, _ = annotate(data, POSTGRES_COMBINED)
                    summary["combined_session_spans"] = measure_spans(args.trace, capture, combined)
            print(name, json.dumps(summary, sort_keys=True))


if __name__ == "__main__":
    main()

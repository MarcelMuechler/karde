import json
from pathlib import Path
import statistics
import subprocess
import sys
import time

work = Path(sys.argv[1])
variants = {name: work / name for name in ("control", "depth", "local")}
profile = work / "json-profile.json"
compact = b'{"message":"compact","value":1}\n'
seed = work / "seed.log"
seed.write_bytes(compact * 3)
subprocess.run(
    [variants["control"], "parse", seed, "--schema", profile],
    stdout=subprocess.DEVNULL,
    check=True,
)


def parse(binary, path):
    return [json.loads(row) for row in subprocess.check_output(
        [binary, "parse", path, "--profile", profile]).splitlines()]


def check_spans(data, events):
    lines = data.split(b"\n")
    offsets = []
    pos = 0
    for line in lines:
        offsets.append(pos)
        pos += len(line) + 1
    pos = 0
    for event in events:
        start = event["offset"]
        end = start + event["len"]
        assert start == pos == offsets[event["line"] - 1], event
        if "raw" in event:
            assert event["raw"].encode() == data[start:end], event
        pos = end + data[end:].startswith(b"\n")
    assert pos == len(data), (pos, len(data))


path = Path(__file__).with_name("mixed.log")
expected = {
    "control": [1, 7, 10, 12, 17],
    "depth": [1, 2, 7],
    "local": [1, 2, 7, 10, 11],
}
for name, binary in variants.items():
    events = parse(binary, path)
    check_spans(path.read_bytes(), events)
    rows = {e["line"]: e for e in events if "schema" in e}
    print(name, list(rows))
    assert list(rows) == expected[name]
    if 2 in rows:
        assert rows[2]["len"] == 50
        assert rows[2]["fields"] == {"message": 'pretty } [ and "', "value": 2}
    if 11 in rows:
        assert rows[11]["extra"] == {"items": [{"message": "child", "value": 6}]}

caps = work / "caps.log"
def line_cap(lines):
    return b'{\n"message":"line cap","value":2\n' + b'\n' * (lines - 3) + b'}\n'

def byte_cap(size):
    prefix = b'{\n"message":"'
    suffix = b'","value":3\n}\n'
    # Grouper counts content bytes. Three LF delimiters are outside that budget.
    return prefix + b'x' * (size - len(prefix) - len(suffix) + 3) + suffix

caps.write_bytes(compact + line_cap(1000) + line_cap(1001)
                 + byte_cap(1024 * 1024) + byte_cap(1024 * 1024 + 1) + compact)
for name in ("depth", "local"):
    events = parse(variants[name], caps)
    check_spans(caps.read_bytes(), events)
    assert [e["line"] for e in events if "schema" in e] == [1, 2, 2003, 2009]

throughput = work / "throughput.log"
with throughput.open("w", encoding="ascii", newline="\n") as out:
    for i in range(500_000):
        out.write(f'{{"message":"request completed for route {i % 1000}","value":{i}}}\n')

names = list(variants)
print("variant first_us MB/s events")
for run in range(9):
    for name in names if run % 2 == 0 else reversed(names):
        out = subprocess.check_output(
            [work / f"bench-{name}", throughput, profile], text=True)
        print(name, out.strip())

print("nested objects, input bytes, depth ms, local ms")
for count in (125, 250, 500, 995):
    path = work / "nested.log"
    # Separate commas keep each object line valid as a standalone JSONL candidate.
    row = b'{"blob":"' + b'x' * 900 + b'"}'
    path.write_bytes(compact + b'{"message":"outer","value":2,"items":[\n'
                     + b',\n'.join([row] * count) + b'\n]}\n')
    timings = []
    for name in ("depth", "local"):
        samples = []
        for _ in range(7):
            start = time.perf_counter()
            events = parse(variants[name], path)
            samples.append(1000 * (time.perf_counter() - start))
            assert [e["line"] for e in events if "schema" in e] == [1, 2]
        timings.append(statistics.median(samples))
    print(count, path.stat().st_size, *(f"{value:.2f}" for value in timings))

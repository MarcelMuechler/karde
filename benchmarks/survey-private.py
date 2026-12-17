#!/usr/bin/env python3
"""Survey private (non-redistributable) logs: run `karde inspect` on every file under a
directory and report format / structured-line coverage per group and per file.
Usage: benchmarks/survey-private.py [dir=benchmarks/data/private] [--spans]
--spans also runs `karde parse` on every file and checks exit status, valid JSONL, monotonic
non-overlapping event spans and gaps compatible with LF or CRLF in the detected encoding.
Only uncompressed files are checked against the on-disk length.
Output goes to <dir>/survey.tsv (git-ignored) and a summary on stdout. Paths are never
printed beyond the group name, so the summary is safe to quote in issues."""
import argparse
import json
import os
import subprocess
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from threading import Event, Timer

bin_ = "target/release/karde"


def run(path, check_spans):
    try:
        p = subprocess.run([bin_, "inspect", "--json", "--", path], capture_output=True, timeout=300)
        p.check_returncode()
        report = json.loads(p.stdout)
        if report["report_version"] != 1 or report["mode"] != "full":
            raise ValueError("unexpected inspection report")
        fmt = report["format"]
        schema = report["schemas"][0] if fmt not in (None, "mixed") else None
        validation = schema["validation"] if schema else None
        status = spans(path, report) if check_spans else None
        return path, (
            fmt or "undetected",
            schema["confidence"] if schema else 0,
            report["events"],
            report["raw"],
            round(validation["fit"] * 100) if validation else -1,
        ), status
    except subprocess.TimeoutExpired:
        return path, ("timeout", 0, 0, 0, 0), "inspect timeout"
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError, TypeError, IndexError):
        return path, ("error", 0, 0, 0, 0), "inspect error"


def check_stream(stream, unit, expected, size):
    end = count = 0
    for line in stream:
        try:
            event = json.loads(line)
            off, length = event["offset"], event["len"]
        except (ValueError, KeyError, TypeError):
            return "invalid JSON event"
        if type(off) is not int or type(length) is not int or length < 0:
            return "invalid span"
        if (count == 0 and off != 0) or (count and off - end not in (unit, 2 * unit)):
            return f"span gap or overlap at offset {off}"
        end = off + length
        count += 1
    if count != expected:
        return "event count differs from inspection"
    if size is not None and (size - end not in (0, unit, 2 * unit) or (not count and size)):
        return "span mismatch at end of file"
    return "ok"


def spans(path, report):
    source = report["source"]
    unit = 2 if source["encoding"] in ("UTF-16LE", "UTF-16BE") else 1
    size = None if source["compression"] else os.path.getsize(path)
    command = [bin_, "parse", "--no-templates", "--", path]
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
        expired = Event()

        def stop():
            expired.set()
            child.kill()

        timer = Timer(300, stop)
        timer.start()
        try:
            status = check_stream(child.stdout, unit, report["events"], size)
            if status != "ok":
                child.kill()
            code = child.wait()
        finally:
            timer.cancel()
            if child.poll() is None:
                child.kill()
        if expired.is_set():
            return "timeout"
        if status != "ok":
            return status
        return f"exit {code}" if code else "ok"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", default="benchmarks/data/private")
    parser.add_argument("--spans", action="store_true")
    args = parser.parse_args()
    root = args.root
    files = [os.path.join(d, n) for d, _, ns in os.walk(root) for n in ns
             if not n.endswith((".zip", ".tsv"))]
    with ThreadPoolExecutor(os.cpu_count()) as ex:
        results = sorted(ex.map(partial(run, check_spans=args.spans), files))
    res = [(p, r) for p, r, _ in results]

    def group(path):
        parts = os.path.relpath(path, root).split(os.sep)
        return parts[0] if len(parts) > 1 else "(root)"
    with open(os.path.join(root, "survey.tsv"), "w") as out:
        out.write("path\tformat\tconfidence\tlines\traw\tfit_pct\n")
        for p, r in res:
            out.write(f"{os.path.relpath(p, root)}\t" + "\t".join(map(str, r)) + "\n")

    g = defaultdict(list)
    for p, r in res:
        g[group(p)].append(r)
    print(f"{'group':<12}{'files':>6}{'lines':>12}{'raw%':>7}{'mean file raw%':>16}{'fit<90%':>9}  formats")
    for k, rs in sorted(g.items()):
        ok = [r for r in rs if r[0] not in ("error", "timeout") and r[2]]
        n, raw = sum(r[2] for r in ok), sum(r[3] for r in ok)
        mean = sum(r[3] / r[2] for r in ok) / max(len(ok), 1)
        low = sum(1 for r in ok if 0 <= r[4] < 90)
        fm = defaultdict(int)
        for r in rs:
            fm[r[0]] += 1
        print(f"{k:<12}{len(rs):>6}{n:>12}{100*raw/max(n,1):>7.2f}{100*mean:>16.2f}{low:>9}  {dict(fm)}")

    if args.spans:
        bad = [(p, status) for p, _, status in results if status != "ok"]
        print(f"spans: {len(files) - len(bad)} of {len(files)} files ok")
        for p, r in bad:
            print(f"  {group(p)}: {r}")


if __name__ == "__main__":
    main()

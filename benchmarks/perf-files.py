#!/usr/bin/env python3
"""Measure the release CLI on deterministic regular files using Linux per-process RSS."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time

MIB = 1024 * 1024
ROW_BYTES = 128
MODES = {
    "inspect": ["inspect"],
    "parse": ["parse"],
    "params": ["parse", "--params"],
}


def letters(index):
    """Fixed-width identifiers stay literal during template mining."""
    result = bytearray(b"aaaaaaa")
    for position in range(len(result) - 1, -1, -1):
        index, digit = divmod(index, 26)
        result[position] += digit
    return result.decode("ascii")


def generate(path, size, workload):
    digest = hashlib.sha256()
    rows = size // ROW_BYTES
    with path.open("wb") as file:
        for start in range(0, rows, 1024):
            chunk = bytearray()
            for index in range(start, min(start + 1024, rows)):
                route = letters(index) if workload == "high-cardinality" else "primary"
                row = f"2026-12-04 18:00:00 INFO gateway: route{route} completed job {100000 + index % 1024}"
                chunk.extend(row.ljust(ROW_BYTES - 1).encode("ascii") + b"\n")
            file.write(chunk)
            digest.update(chunk)
    return rows, digest.hexdigest()


def expired(_signal, _frame):
    raise TimeoutError("CLI invocation exceeded the configured time limit")


def check_event(raw, index, workload):
    event = json.loads(raw)
    route = letters(index) if workload == "high-cardinality" else "primary"
    message = f"route{route} completed job {100000 + index % 1024}"
    if (event["line"] != index + 1 or event["offset"] != index * ROW_BYTES
            or event["len"] != ROW_BYTES - 1
            or event["fields"]["message"].rstrip() != message):
        raise ValueError(f"unexpected event at row {index + 1}")
    return {"line": index + 1, "offset": event["offset"], "template": event.get("template")}


def rss_kib(pid):
    try:
        pages = Path(f"/proc/{pid}/statm").read_text().split()
        return int(pages[1]) * os.sysconf("SC_PAGE_SIZE") // 1024
    except (FileNotFoundError, ProcessLookupError):
        return None


def measure(command, mode, size, expected, timeout, workload):
    start = time.monotonic()
    count = 0
    summary = bytearray()
    first = None
    samples = []
    checks = []
    boundary = 2**32 // ROW_BYTES
    pending = sorted({i for i in (0, 9999, 10000, boundary, boundary + 1, expected - 1)
                      if i < expected}, reverse=True)
    tail = b""
    unmined = 0
    process = subprocess.Popen(command, stdout=subprocess.PIPE, start_new_session=True)
    try:
        signal.setitimer(signal.ITIMER_REAL, timeout)
        with process.stdout:
            while True:
                elapsed = time.monotonic() - start
                if elapsed >= len(samples):
                    samples.append([elapsed, rss_kib(process.pid)])
                if not select.select([process.stdout], [], [], 1)[0]:
                    continue
                chunk = process.stdout.read1(64 * 1024)
                if not chunk:
                    break
                if first is None:
                    first = time.monotonic() - start
                if mode == "inspect":
                    summary.extend(chunk)
                    if len(summary) > MIB:
                        raise ValueError("unexpectedly large inspect output")
                    continue
                # Preserve split JSON records, decoding only the selected rows.
                complete, _, tail = (tail + chunk).rpartition(b"\n")
                if len(tail) > MIB:
                    raise ValueError("unexpectedly large JSONL record")
                if not complete:
                    continue
                rows = complete.count(b"\n") + 1
                unmined += rows - complete.count(b'"template":')
                while pending and pending[-1] < count + rows:
                    index = pending.pop()
                    checks.append(check_event(complete.split(b"\n")[index - count], index, workload))
                count += rows
            _, status, usage = os.wait4(process.pid, 0)
            process.returncode = os.waitstatus_to_exitcode(status)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        if process.returncode is None:
            process.kill()
            process.wait()
    wall = time.monotonic() - start
    if process.returncode:
        raise RuntimeError(f"CLI exited with code {process.returncode}: {command!r}")

    result = {}
    if mode == "inspect":
        lines = re.search(rb"^lines:\s+(\d+) \((\d+) structured, 0 raw\)", summary, re.MULTILINE)
        count = int(lines[2]) if lines else None
        templates = re.search(rb"^templates:\s+(\d+)", summary, re.MULTILINE)
        result["templates"] = int(templates[1]) if templates else 0
        note = re.search(rb"^\s*(\d+) messages without template", summary, re.MULTILINE)
        unmined = int(note[1]) if note else 0
    elif tail or pending:
        raise ValueError(f"{mode}: incomplete JSONL stream")
    if count != expected:
        raise ValueError(f"{mode}: expected {expected} events, got {count}")

    retained = 1 if workload == "stable" else min(expected, 10000)
    expected_unmined = 0 if workload == "stable" else expected - retained
    if result.get("templates", retained) != retained or unmined != expected_unmined:
        raise ValueError(f"{mode}: unexpected template coverage ({unmined} unmined)")
    for check in checks:
        if (check["template"] is None) != (check["line"] > expected - expected_unmined):
            raise ValueError(f"{mode}: unexpected template assignment {check}")
    return {
        **result,
        "command": command,
        "events": count,
        "unmined": unmined,
        "checked_events": checks,
        "first_output_seconds": first,
        "rss_samples_seconds_kib": samples,
        "wall_seconds": wall,
        "user_seconds": usage.ru_utime,
        "system_seconds": usage.ru_stime,
        "input_mib_per_second": size / MIB / wall,
        "peak_rss_kib": usage.ru_maxrss,
    }


def bounded_int(low, high):
    def parse(value):
        try:
            number = int(value)
        except ValueError:
            number = None
        if number is None or not low <= number <= high:
            raise argparse.ArgumentTypeError(f"expected an integer in {low}..{high}")
        return number

    return parse


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sizes-mib", nargs="+", type=bounded_int(1, 4096),
                        default=None)
    parser.add_argument("--repetitions", type=bounded_int(1, 10), default=3)
    parser.add_argument("--timeout", type=bounded_int(1, 3600), default=300,
                        help="Maximum seconds per CLI invocation")
    parser.add_argument("--directory", type=Path, default=Path(tempfile.gettempdir()),
                        help="Parent directory for the temporary regular files")
    parser.add_argument("--large", action="store_true")
    parser.add_argument("--include-100-gib", action="store_true")
    parser.add_argument("--disk-mib", type=bounded_int(1, 102400))
    parser.add_argument("--budget-seconds", type=bounded_int(1, 86400))
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("this benchmark requires Linux rusage accounting")
    if args.large:
        if args.sizes_mib or not args.disk_mib or not args.budget_seconds:
            parser.error("--large requires --disk-mib and --budget-seconds and sets its own sizes")
        sizes = [1, 100, 1024, 10240, 30720] + ([102400] if args.include_100_gib else [])
    else:
        if args.disk_mib or args.budget_seconds or args.include_100_gib:
            parser.error("budget options and --include-100-gib require --large")
        sizes = sorted(set(args.sizes_mib or [10, 100, 1024]))
    if not args.large and shutil.disk_usage(args.directory).free < (max(sizes) + 32) * MIB:
        parser.error("insufficient free space for the largest input and a 32 MiB reserve")
    if args.sizes_mib and len(args.sizes_mib) > 8:
        parser.error("specify at most eight sizes")
    directory = args.directory.resolve(strict=True)
    if not directory.is_dir():
        parser.error("--directory must be a directory")
    root = Path(__file__).resolve().parents[1]
    build = [
        "cargo", "build", "--release", "--locked", "--bin", "karde", "--message-format=json",
    ]
    messages = subprocess.check_output(build, cwd=root, timeout=args.timeout)
    binary = next(
        artifact["executable"] for artifact in map(json.loads, messages.splitlines())
        if artifact.get("reason") == "compiler-artifact" and artifact.get("executable")
        and artifact["target"]["kind"] == ["bin"] and artifact["target"]["name"] == "karde"
    )
    cpu_info = Path("/proc/cpuinfo").read_text()
    cpu_model = re.search(r"^model name\s*:\s*(.+)", cpu_info, re.MULTILINE)
    report = {
        "schema_version": 2,
        "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip(),
        "dirty": bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=root)),
        "rustc": subprocess.check_output(["rustc", "-vV"], cwd=root, text=True).strip(),
        "machine": platform.machine(),
        "cpu_model": cpu_model[1] if cpu_model else None,
        "kernel": platform.release(),
        "logical_cpus": os.cpu_count(),
        "directory": str(directory),
        "repetitions": args.repetitions,
        "timeout_seconds": args.timeout,
        "resource_tool": "Linux wait4 and /proc",
        "disk_mib": args.disk_mib,
        "budget_seconds": args.budget_seconds,
        "skipped": [],
        "cache_policy": "written before measurement; OS cache unmanaged",
        "generator": "fixed-width routes v1",
        "results": [],
    }

    signal.signal(signal.SIGALRM, expired)
    with tempfile.TemporaryDirectory(prefix="karde-perf-", dir=directory) as work:
        path = Path(work) / "events.log"
        deadline = time.monotonic() + args.budget_seconds if args.large else None
        for size_mib in sizes:
            size = size_mib * MIB
            for workload in ("stable", "high-cardinality"):
                case = {"workload": workload, "input_bytes": size}
                reason = None
                if args.large and size_mib > args.disk_mib:
                    reason = "disk budget"
                elif deadline and time.monotonic() >= deadline:
                    reason = "time budget"
                elif shutil.disk_usage(directory).free < size + 32 * MIB:
                    reason = "free space"
                if reason:
                    report["skipped"].append({**case, "reason": reason})
                    continue
                print(f"{workload}, {size_mib} MiB", file=sys.stderr, flush=True)
                stage = "generation"
                try:
                    if deadline:
                        signal.setitimer(signal.ITIMER_REAL, max(.001, deadline - time.monotonic()))
                    events, digest = generate(path, size, workload)
                    signal.setitimer(signal.ITIMER_REAL, 0)
                    for repetition in range(1, args.repetitions + 1):
                        for mode, flags in MODES.items():
                            stage = f"{mode}, repetition {repetition}"
                            timeout = args.timeout
                            if deadline:
                                timeout = min(timeout, deadline - time.monotonic())
                                if timeout <= 0:
                                    raise TimeoutError
                            measurement = measure(
                                [binary, *flags, str(path)], mode, size, events, timeout, workload,
                            )
                            report["results"].append({
                                **case, "sha256": digest, "mode": mode,
                                "repetition": repetition, **measurement,
                            })
                except TimeoutError:
                    if not args.large:
                        raise
                    report["skipped"].append({
                        **case, "reason": "timeout", "remaining_from": stage,
                    })
                finally:
                    signal.setitimer(signal.ITIMER_REAL, 0)
                    path.unlink(missing_ok=True)
    json.dump(report, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"perf-files: {error}")

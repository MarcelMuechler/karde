#!/usr/bin/env python3
"""Measure the release CLI on deterministic regular files using Linux per-process RSS."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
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


def measure(time_command, usage_path, command, mode, size, expected, timeout):
    start = time.perf_counter()
    count = 0
    summary = bytearray()
    timed = [time_command, "-f", "%U %S %M", "-o", str(usage_path), "--", *command]
    process = subprocess.Popen(
        timed, stdout=subprocess.PIPE, start_new_session=True,
        env={**os.environ, "LC_ALL": "C"},
    )
    try:
        # Count JSONL records without keeping the output in memory or writing it to disk.
        signal.setitimer(signal.ITIMER_REAL, timeout)
        with process.stdout:
            while chunk := process.stdout.read(64 * 1024):
                if mode == "inspect":
                    summary.extend(chunk)
                    if len(summary) > MIB:
                        raise ValueError("unexpectedly large inspect output")
                else:
                    count += chunk.count(b"\n")
            process.wait()
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        if process.returncode is None:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
    wall = time.perf_counter() - start
    if process.returncode:
        raise RuntimeError(f"CLI exited with code {process.returncode}: {command!r}")

    user, system, rss = usage_path.read_text(encoding="ascii").split()
    result = {}
    if mode == "inspect":
        lines = re.search(rb"^lines:\s+(\d+)", summary, re.MULTILINE)
        count = int(lines[1]) if lines else None
        templates = re.search(rb"^templates:\s+(\d+)", summary, re.MULTILINE)
        result["templates"] = int(templates[1]) if templates else 0
    if count != expected:
        raise ValueError(f"{mode}: expected {expected} events, got {count}")

    return {
        **result,
        "command": command,
        "events": count,
        "wall_seconds": wall,
        "user_seconds": float(user),
        "system_seconds": float(system),
        "input_mib_per_second": size / MIB / wall,
        "peak_rss_kib": int(rss),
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
                        default=[10, 100, 1024])
    parser.add_argument("--repetitions", type=bounded_int(1, 10), default=3)
    parser.add_argument("--timeout", type=bounded_int(1, 3600), default=300,
                        help="Maximum seconds per CLI invocation")
    parser.add_argument("--directory", type=Path, default=Path(tempfile.gettempdir()),
                        help="Parent directory for the temporary regular files")
    parser.add_argument("--time-command", default="/usr/bin/time",
                        help="Path to the GNU time executable")
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("this benchmark requires Linux rusage accounting")
    if len(args.sizes_mib) > 8:
        parser.error("specify at most eight sizes")
    directory = args.directory.resolve(strict=True)
    if not directory.is_dir():
        parser.error("--directory must be a directory")
    if shutil.disk_usage(directory).free < (max(args.sizes_mib) + 32) * MIB:
        parser.error("insufficient free space for the largest input and a 32 MiB reserve")
    timer = subprocess.check_output(
        [args.time_command, "--version"], text=True, timeout=args.timeout
    ).splitlines()[0]
    if "GNU" not in timer:
        parser.error("--time-command must be GNU time")

    root = Path(__file__).resolve().parents[1]
    build = [
        "cargo", "build", "--release", "--locked", "--bin", "loglens", "--message-format=json",
    ]
    messages = subprocess.check_output(build, cwd=root, timeout=args.timeout)
    binary = next(
        artifact["executable"] for artifact in map(json.loads, messages.splitlines())
        if artifact.get("reason") == "compiler-artifact" and artifact.get("executable")
        and artifact["target"]["kind"] == ["bin"] and artifact["target"]["name"] == "loglens"
    )
    cpu_info = Path("/proc/cpuinfo").read_text()
    cpu_model = re.search(r"^model name\s*:\s*(.+)", cpu_info, re.MULTILINE)
    report = {
        "schema_version": 1,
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
        "resource_tool": timer,
        "cache_policy": "written before measurement; OS cache unmanaged",
        "generator": "fixed-width routes v1",
        "results": [],
    }

    signal.signal(signal.SIGALRM, expired)
    with tempfile.TemporaryDirectory(prefix="loglens-perf-", dir=directory) as work:
        path = Path(work) / "events.log"
        usage_path = path.with_suffix(".usage")
        for workload in ("stable", "high-cardinality"):
            for size_mib in sorted(set(args.sizes_mib)):
                print(f"{workload}, {size_mib} MiB", file=sys.stderr, flush=True)
                size = size_mib * MIB
                events, digest = generate(path, size, workload)
                for repetition in range(1, args.repetitions + 1):
                    for mode, flags in MODES.items():
                        measurement = measure(
                            args.time_command, usage_path, [binary, *flags, str(path)],
                            mode, size, events, args.timeout,
                        )
                        report["results"].append({
                            "workload": workload,
                            "input_bytes": size,
                            "sha256": digest,
                            "mode": mode,
                            "repetition": repetition,
                            **measurement,
                        })
    json.dump(report, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"perf-files: {error}")

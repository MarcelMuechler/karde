"""Check 64-bit offsets with a sparse file and the release CLI."""

from pathlib import Path
import json
import subprocess
import tempfile

root = Path(__file__).resolve().parents[3]
with tempfile.NamedTemporaryFile(dir=root / "target") as file:
    row = b"2026-12-04 18:00:00 INFO gateway: routeprimary completed job 100000".ljust(127) + b"\n"
    file.write(row * 1024)
    for _ in range(4096):
        file.seek((1 << 20) - 1, 1)
        file.write(b"\n")
    offset = file.tell()
    file.write(row * 1024)
    file.flush()
    for flags in ([], ["--params"]):
        command = [root / "target/release/karde", "parse", *flags, file.name]
        with subprocess.Popen(command, stdout=subprocess.PIPE) as process:
            count = 0
            for count, line in enumerate(process.stdout, 1):
                if count == 5121:
                    event = json.loads(line)
                    if event["offset"] != offset or event["fields"]["message"].strip() != row[34:].strip().decode():
                        raise ValueError(f"incorrect late event: {event}")
            if process.wait() or count != 6144:
                raise RuntimeError(f"unexpected result for {command}: {count} events")
            print(f"parse {flags}: {count} events, verified byte {offset}")

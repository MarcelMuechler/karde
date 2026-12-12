#!/usr/bin/env python3
"""Survey private (non-redistributable) logs: run `karde inspect` on every file under a
directory and report format / structured-line coverage per group and per file.
Usage: benchmarks/survey-private.py [dir=benchmarks/data/private] [group depth=1]
Output goes to <dir>/survey.tsv (git-ignored) and a summary on stdout. Paths are never
printed beyond the group name, so the summary is safe to quote in issues."""
import os, re, subprocess, sys
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor

root = sys.argv[1] if len(sys.argv) > 1 else "benchmarks/data/private"
bin_ = "target/release/karde"
pats = {
    "format": re.compile(r"^format:\s+(\S+?),?(?: \(confidence ([\d.]+)\)| |$)", re.M),
    "lines": re.compile(r"^lines:\s+(\d+)(?: \((\d+) structured, (\d+) raw\))?", re.M),
    "fit": re.compile(r"validated on (\d+) held-out sample lines: (\d+)% fit"),
}

def run(path):
    try:
        p = subprocess.run([bin_, "inspect", "--", path], capture_output=True, text=True, timeout=300)
    except subprocess.TimeoutExpired:
        return path, ("timeout", 0, 0, 0, 0)
    f, l, v = (pats[k].search(p.stdout) for k in ("format", "lines", "fit"))
    if not (f and l):
        return path, ("error", 0, 0, 0, 0)
    return path, (f.group(1), float(f.group(2) or 0), int(l.group(1)), int(l.group(3) or l.group(1)), int(v.group(2)) if v else -1)

files = [os.path.join(d, n) for d, _, ns in os.walk(root) for n in ns
         if not n.endswith((".zip", ".tsv"))]
with ThreadPoolExecutor(os.cpu_count()) as ex:
    res = sorted(ex.map(run, files))

group = lambda p: os.path.relpath(p, root).split(os.sep)[0]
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
    for r in rs: fm[r[0]] += 1
    print(f"{k:<12}{len(rs):>6}{n:>12}{100*raw/max(n,1):>7.2f}{100*mean:>16.2f}{low:>9}  {dict(fm)}")

"""Extraction reliability for the frozen #304 native captures and one negative control."""

import argparse
from collections import Counter, defaultdict
import hashlib
from math import sqrt
from pathlib import Path
import runpy
import tempfile

pilot = runpy.run_path(str(Path(__file__).resolve().parents[1] / "304/pilot.py"))


def wilson(hits, n):
    """Descriptive 95% Wilson interval. Repeated fields are correlated within formats."""
    if not n:
        return None
    z = 1.959963984540054
    p = hits / n
    center = p + z**2 / (2 * n)
    radius = z * sqrt(p * (1 - p) / n + z**2 / (4 * n**2))
    scale = 1 + z**2 / n
    return max(0, (center - radius) / scale), min(1, (center + radius) / scale)


def summarize(name, result, totals):
    groups = result["predicted_by_evidence_and_confidence"]
    support = 0
    for evidence, scores in groups.items():
        for score, counts in scores.items():
            value = float(score)
            if not 0 <= value <= 1:
                raise ValueError("invalid extraction score")
            support += counts["predicted"]
            totals[evidence, value].update(counts)
            totals["all", value].update(counts)
    exact = result["expected"] - result["missed"]
    print(name, result["covered_lines"], result["annotated_lines"], exact, support,
          result["expected"], sep="\t")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("captures", type=Path)
    args = parser.parse_args()
    totals = defaultdict(Counter)
    print("capture\tcovered\tannotated\texact\tpredicted\texpected")
    with tempfile.TemporaryDirectory() as work:
        path = Path(work) / "capture.log"
        for suite in ("CAPTURES", "EXTENSION", "POSTGRES"):
            for name, (digest, grammar) in pilot[suite].items():
                data = (args.captures / name).read_bytes()
                if hashlib.sha256(data).hexdigest() != digest:
                    parser.error(f"{name} differs from the frozen capture")
                rows, _ = pilot["annotate"](data, grammar)
                path.write_bytes(data)
                summarize(name, pilot["measure_spans"](args.trace, path, rows), totals)

        # The negative has no expected fields. Keep it out of the native score bins.
        lines = ["error opening file: permission denied"] * 700
        lines += [f"worker{i} tried to connect to backend number {i}" for i in range(300)]
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        rows = {i: {} for i in range(1, len(lines) + 1)}
        summarize("negative", pilot["measure_spans"](args.trace, path, rows), defaultdict(Counter))

    print("evidence\tscore\texact\tpredicted\trate\tlower\tupper")
    for (evidence, score), counts in sorted(totals.items()):
        hits, n = counts["exact"], counts["predicted"]
        print(evidence, score, hits, n, *(f"{v:.5f}" for v in (hits / n, *wilson(hits, n))),
              sep="\t")


if __name__ == "__main__":
    main()

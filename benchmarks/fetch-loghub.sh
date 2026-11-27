#!/usr/bin/env bash
# Downloads the Loghub-2.0 2k datasets (raw log + corrected ground truth) into benchmarks/data.
# Data is not committed: Loghub is licensed for research use, see https://github.com/logpai/loghub
# The revision is pinned and every file is checked against benchmarks/loghub.sha256 (#80), so the
# same code always measures the same data.
set -euo pipefail
rev=ac4aad2ea86f561e5a0acbc6587fa28b487259f9
base=https://raw.githubusercontent.com/logpai/loghub-2.0/$rev/2k_dataset
here="$(cd "$(dirname "$0")" && pwd)"
out="$here/data/loghub-2k"
sha() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
for d in Apache BGL HDFS HPC Hadoop HealthApp Linux Mac OpenSSH OpenStack Proxifier Spark Thunderbird Zookeeper; do
  mkdir -p "$out/$d"
  for f in "${d}_2k.log" "${d}_2k.log_structured_corrected.csv"; do
    want=$(awk -v p="$d/$f" '$2 == p {print $1}' "$here/loghub.sha256")
    [ -n "$want" ] || { echo "no digest for $d/$f in loghub.sha256" >&2; exit 1; }
    if [ -s "$out/$d/$f" ] && [ "$(sha "$out/$d/$f" | cut -d' ' -f1)" = "$want" ]; then
      continue
    fi
    curl -fsSL --retry 3 -o "$out/$d/$f.part" "$base/$d/$f"
    got=$(sha "$out/$d/$f.part" | cut -d' ' -f1)
    [ "$got" = "$want" ] || { echo "$d/$f: sha256 $got, expected $want" >&2; rm -f "$out/$d/$f.part"; exit 1; }
    mv "$out/$d/$f.part" "$out/$d/$f"
  done
done
echo "Loghub-2k datasets (rev ${rev:0:7}) in $out"

#!/usr/bin/env bash
# Downloads the Loghub-2.0 2k datasets (raw log + corrected ground truth) into benchmarks/data.
# Data is not committed: Loghub is licensed for research use, see https://github.com/logpai/loghub
set -euo pipefail
base=https://raw.githubusercontent.com/logpai/loghub-2.0/main/2k_dataset
out="$(dirname "$0")/data/loghub-2k"
for d in Apache BGL HDFS HPC Hadoop HealthApp Linux Mac OpenSSH OpenStack Proxifier Spark Thunderbird Zookeeper; do
  mkdir -p "$out/$d"
  for f in "${d}_2k.log" "${d}_2k.log_structured_corrected.csv"; do
    [ -s "$out/$d/$f" ] || curl -fsSL --retry 3 -o "$out/$d/$f" "$base/$d/$f"
  done
done
echo "Loghub-2k datasets in $out"

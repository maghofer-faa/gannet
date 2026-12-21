#!/usr/bin/env bash
# Linux equivalent of disk-sweep.ps1 (threads vs compio/io_uring).
#   bench/scripts/disk-sweep.sh /mnt/nvme/gannet-bench disk-results.csv
set -euo pipefail
dir=${1:?usage: disk-sweep.sh DIR [CSV]}
csv=${2:-disk-results.csv}
cargo build --release -p gannet-bench
bench=target/release/gannet-bench
dpx=(--files 300 --size 12582912 --block 4194304)
large=(--files 4 --size 2147483648 --block 8388608)
runs=(
  "--engine threads --threads 1"
  "--engine threads --threads 4"
  "--engine threads --threads 8"
  "--engine threads --threads 16"
  "--engine compio --threads 1 --files-in-flight 1 --qd 4"
  "--engine compio --threads 1 --files-in-flight 8 --qd 2"
  "--engine compio --threads 1 --files-in-flight 16 --qd 2"
  "--engine compio --threads 4 --files-in-flight 4 --qd 2"
)
for set in dpx large; do
  declare -n args=$set
  for r in "${runs[@]}"; do
    echo "== $set: $r"
    # shellcheck disable=SC2086
    "$bench" disk --dir "$dir" --csv "$csv" "${args[@]}" $r
  done
done
echo "Results appended to $csv"

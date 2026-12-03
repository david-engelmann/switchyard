#!/usr/bin/env bash
# Reproducible furnishing run. From the root of a clone after `cargo build`:
#   ./examples/benchmark_furnish.sh [count] [stack]
# count defaults to 8 and must fit in the default pool of 16 ranges of 10
# ports. The stack path must not already exist. Set SWITCHYARD_BIN to use a
# binary other than target/debug/switchyard.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin=${SWITCHYARD_BIN:-"$root/target/debug/switchyard"}
count=${1:-8}
stack=${2:-"$root/../furnish-bench-stack"}

if [ ! -x "$bin" ]; then
  echo "error: no switchyard binary at $bin (run cargo build, or set SWITCHYARD_BIN)" >&2
  exit 1
fi
case "$count" in
  ''|*[!0-9]*)
    echo "error: count must be an integer from 1 to 16" >&2
    exit 1
    ;;
esac
count=$((10#$count))
if [ "$count" -lt 1 ] || [ "$count" -gt 16 ]; then
  echo "error: count must be an integer from 1 to 16" >&2
  exit 1
fi
if [ -e "$stack" ]; then
  echo "error: stack path already exists: $stack" >&2
  exit 1
fi

"$bin" init --stack "$stack"

python3 - "$bin" "$stack" "$count" <<'PY'
import subprocess
import sys
import time

binary, stack, count_s = sys.argv[1], sys.argv[2], sys.argv[3]
count = int(count_s)
start = time.perf_counter()
for i in range(count):
    subprocess.check_call(
        [binary, "claim", f"agent{i:02d}", "--stack", stack],
        stdout=subprocess.DEVNULL,
    )
print(f"claimed {count}")
print(f"claim_elapsed_seconds {time.perf_counter() - start:.6f}")
PY

"$bin" list --stack "$stack"

python3 - "$bin" "$stack" "$count" <<'PY'
import subprocess
import sys
import time

binary, stack, count_s = sys.argv[1], sys.argv[2], sys.argv[3]
count = int(count_s)
start = time.perf_counter()
for i in range(count):
    subprocess.check_call(
        [binary, "release", f"agent{i:02d}", "--stack", stack],
        stdout=subprocess.DEVNULL,
    )
print(f"released {count}")
print(f"release_elapsed_seconds {time.perf_counter() - start:.6f}")
PY

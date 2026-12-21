#!/usr/bin/env bash
# Benchmarks PAR2 repair: oxipar against par2cmdline and par2cmdline-turbo.
#
#   scripts/bench-repair.sh [size_mb]          default size: 512
#
# One random input file, a set with 2000 slices and 10% redundancy (made by
# oxipar). Damage cases: 1%, 5% and 10% of the slices corrupted (scattered), and
# the file truncated to its first 95%. Each tool repairs a fresh copy
# of the damaged file; each case runs twice and the best time is shown. Input is
# random data in a temporary directory, removed at the end.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MB=${1:-512}
WORK="$(mktemp -d "${TMPDIR:-/tmp}/oxipar-bench-repair.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

cargo build --release -q --manifest-path "$ROOT/Cargo.toml"
OXIPAR="$ROOT/target/release/oxipar"

declare -a TOOLS=(oxipar)
command -v par2 >/dev/null && TOOLS+=(par2)
command -v par2cmdline-turbo >/dev/null && TOOLS+=(par2cmdline-turbo)

SET="$WORK/set"
mkdir "$SET"
head -c $((MB * 1024 * 1024)) /dev/urandom > "$SET/in.bin"
(cd "$SET" && "$OXIPAR" create -b 2000 -r 10 out.par2 in.bin >/dev/null)
SLICE=$(( ( (MB * 1024 * 1024) + 1999 ) / 2000 ))
SLICE=$(( (SLICE + 3) / 4 * 4 ))
cp "$SET/in.bin" "$WORK/orig.bin"

# Writes the damaged input for a case to $WORK/damaged.bin.
damage() {
  local case=$1
  cp "$WORK/orig.bin" "$WORK/damaged.bin"
  case $case in
    corrupt*)
      local pct=${case#corrupt} n
      n=$(( 2000 * pct / 100 ))
      python3 - "$WORK/damaged.bin" "$n" "$SLICE" <<'EOF'
import os, random, sys
path, n, slice_size = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
size = os.path.getsize(path)
slices = size // slice_size
random.seed(n)
with open(path, "r+b") as f:
    for s in random.sample(range(slices), n):
        f.seek(s * slice_size + random.randrange(slice_size))
        f.write(b"\xff\x00")
EOF
      ;;
    truncate)
      python3 -c "import os,sys; os.truncate(sys.argv[1], os.path.getsize(sys.argv[1]) * 19 // 20)" "$WORK/damaged.bin" ;;
  esac
}

run_tool() {
  local tool=$1 dir=$2
  case $tool in
    oxipar) (cd "$dir" && "$OXIPAR" repair -q out.par2) ;;
    *) (cd "$dir" && "$tool" repair -q -q out.par2) ;;
  esac >/dev/null 2>&1
}

best_of_2() {
  local tool=$1 best=""
  for _ in 1 2; do
    local dir="$WORK/run"
    rm -rf "$dir"; mkdir "$dir"
    ln "$SET"/*.par2 "$dir/"
    cp "$WORK/damaged.bin" "$dir/in.bin"
    sync
    local start end
    start=$(python3 -c 'import time; print(time.time())')
    run_tool "$tool" "$dir"
    end=$(python3 -c 'import time; print(time.time())')
    if ! cmp -s "$dir/in.bin" "$WORK/orig.bin"; then echo "FAILED"; return; fi
    local t; t=$(python3 -c "print(f'{$end - $start:.2f}')")
    if [[ -z $best ]] || python3 -c "import sys; sys.exit(0 if $t < $best else 1)"; then best=$t; fi
  done
  echo "${best}s"
}

echo "$MB MiB, 2000 slices of $SLICE bytes, 200 recovery slices"
printf '%-10s' "damage"
for t in "${TOOLS[@]}"; do printf ' %18s' "$t"; done
echo
for case in corrupt1 corrupt5 corrupt10 truncate; do
  damage "$case"
  printf '%-10s' "$case"
  for t in "${TOOLS[@]}"; do printf ' %18s' "$(best_of_2 "$t")"; done
  echo
done

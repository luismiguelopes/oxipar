#!/usr/bin/env bash
# Benchmarks PAR2 creation: oxipar against every other tool found on the PATH.
#
#   scripts/bench.sh [size_mb...]          default sizes: 100 512
#
# Tools: oxipar (target/release, built if needed), par2 (par2cmdline or
# par2cmdline-turbo, whichever `par2` is), par2cmdline-turbo (if installed under
# that name), parpar (ParPar). Each case runs 3 times; the best time is shown.
# Input is random data in a temporary directory, removed at the end.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [[ $# -gt 0 ]]; then SIZES=("$@"); else SIZES=(100 512); fi
CASES=("-r5" "-r10" "-r30")
WORK="$(mktemp -d "${TMPDIR:-/tmp}/oxipar-bench.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

cargo build --release -q --manifest-path "$ROOT/Cargo.toml"
OXIPAR="$ROOT/target/release/oxipar"

declare -a TOOLS=(oxipar)
command -v par2 >/dev/null && TOOLS+=(par2)
command -v par2cmdline-turbo >/dev/null && TOOLS+=(par2cmdline-turbo)
command -v parpar >/dev/null && TOOLS+=(parpar)

# Runs one tool with a redundancy option ("-rN"), prints seconds.
run_tool() {
  local tool=$1 opt=$2 dir=$3
  local pct=${opt#-r}
  case $tool in
    oxipar) (cd "$dir" && "$OXIPAR" create "$opt" out.par2 in.bin) ;;
    par2|par2cmdline-turbo) (cd "$dir" && "$tool" create -q -q "$opt" out.par2 in.bin) ;;
    # ParPar needs an explicit slice size: use par2cmdline's default rule
    # (total / 2000, rounded up to a multiple of 4).
    parpar)
      local size; size=$(stat -f %z "$dir/in.bin" 2>/dev/null || stat -c %s "$dir/in.bin")
      local slice=$(( ( (size + 1999) / 2000 + 3 ) / 4 * 4 ))
      (cd "$dir" && parpar -s "${slice}b" -r "${pct}%" -o out.par2 in.bin) ;;
  esac >/dev/null 2>&1
}

best_of_3() {
  local tool=$1 opt=$2 input=$3 best=""
  for _ in 1 2 3; do
    local dir="$WORK/run"
    rm -rf "$dir"; mkdir "$dir"; ln "$input" "$dir/in.bin"
    local start end
    start=$(python3 -c 'import time; print(time.time())')
    run_tool "$tool" "$opt" "$dir"
    end=$(python3 -c 'import time; print(time.time())')
    local t; t=$(python3 -c "print(f'{$end - $start:.2f}')")
    if [[ -z $best ]] || python3 -c "import sys; sys.exit(0 if $t < $best else 1)"; then best=$t; fi
  done
  echo "$best"
}

printf '%-10s %-6s' "input" "opts"
for t in "${TOOLS[@]}"; do printf ' %18s' "$t"; done
echo
for mb in "${SIZES[@]}"; do
  input="$WORK/in-$mb.bin"
  head -c $((mb * 1024 * 1024)) /dev/urandom > "$input"
  for opt in "${CASES[@]}"; do
    printf '%-10s %-6s' "${mb} MiB" "$opt"
    for t in "${TOOLS[@]}"; do printf ' %17ss' "$(best_of_3 "$t" "$opt" "$input")"; done
    echo
  done
done

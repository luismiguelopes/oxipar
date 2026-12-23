#!/usr/bin/env bash
# Shows where creation time goes, oxipar against par2cmdline-turbo: hashing or parity.
#
#   scripts/bench-diagnose.sh [size_mb]          default size: 256
#
# Creates sets with 0, 200 and 400 recovery slices (2000 input slices), with one
# thread and with each tool's default. Three rounds; the tools alternate and swap
# order every round. Prints the median and the range of the elapsed time, and the
# median CPU time (user + system).
#
#   - 0 recovery slices: reading and hashing only.
#   - 400 minus 200: the parity of 200 slices, without hashing or reading, but with
#     the writing of those slices.
#
# "-t 1" limits the encoder, not the whole process: oxipar also hashes on helper
# threads, so compare CPU times as well as elapsed times.
# Input is random data in a temporary directory, removed at the end.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SIZE_MB="${1:-256}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/oxipar-diagnose.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

command -v par2cmdline-turbo >/dev/null || { echo "par2cmdline-turbo is not on the PATH" >&2; exit 1; }
cargo build --release -q --locked -p oxipar --manifest-path "$ROOT/Cargo.toml"
head -c $((SIZE_MB * 1024 * 1024)) /dev/urandom > "$WORK/in.bin"

python3 - "$ROOT/target/release/oxipar" "$WORK" "$SIZE_MB" <<'PY'
import os, resource, statistics, subprocess, sys, time

oxipar, work, size_mb = sys.argv[1], sys.argv[2], int(sys.argv[3])
TOOLS = {"oxipar": oxipar, "turbo": "par2cmdline-turbo"}
THREADS = {"1": ["-t1"], "default": []}
COUNTS = [0, 200, 400]
ROUNDS = 3


def cpu_seconds():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def run(tool, threads, count):
    for name in os.listdir(work):
        if name.endswith(".par2"):
            os.remove(os.path.join(work, name))
    command = [TOOLS[tool], "create", "-q", "-q", *THREADS[threads], "-b2000",
               f"-c{count}", "out.par2", "in.bin"]
    cpu, start = cpu_seconds(), time.perf_counter()
    subprocess.run(command, cwd=work, check=True, stdout=subprocess.DEVNULL)
    return time.perf_counter() - start, cpu_seconds() - cpu


run("oxipar", "default", 0)  # warm-up: the input is in the page cache
results = {}
for round_number in range(ROUNDS):
    order = list(TOOLS) if round_number % 2 == 0 else list(TOOLS)[::-1]
    for threads in THREADS:
        for count in COUNTS:
            for tool in order:
                results.setdefault((threads, count, tool), []).append(run(tool, threads, count))


def median(key, field):
    return statistics.median(sample[field] for sample in results[key])


print(f"{size_mb} MiB, 2000 input slices, {ROUNDS} rounds, {os.cpu_count()} CPUs")
print(f"{'threads':8} {'recovery':>8} {'tool':7} {'median s':>9} {'range s':>13} {'CPU s':>7}")
for (threads, count, tool), samples in results.items():
    elapsed = [sample[0] for sample in samples]
    spread = f"{min(elapsed):.2f}-{max(elapsed):.2f}"
    key = (threads, count, tool)
    print(f"{threads:8} {count:8} {tool:7} {median(key, 0):9.2f} {spread:>13} {median(key, 1):7.2f}")

print("\nParity of 200 slices (400 minus 200), GB/s per (input, output) pair")
for threads in THREADS:
    for tool in TOOLS:
        wall, cpu = (median((threads, 400, tool), f) - median((threads, 200, tool), f) for f in (0, 1))
        speed = f"{size_mb * 1048576 * 200 / wall / 1e9:.1f} GB/s" if wall > 0 else "n/a"
        print(f"{threads:8} {tool:7} {wall:6.2f} s elapsed {cpu:6.2f} s CPU {speed:>12}")
PY

if command -v openssl >/dev/null; then
  echo
  echo "MD5 on one core, for reference ($(openssl version | cut -d' ' -f1-2)):"
  openssl speed -seconds 1 -bytes 262144 md5 2>/dev/null | tail -n 1 || echo "not available"
fi

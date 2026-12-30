# Performance notes

## Summary (0.2.2)

One random 512 MiB file, 2000 slices, 200 recovery slices, on a MacBook Pro i7-8569U
(4 cores / 8 threads, AVX2), macOS. Medians, with the order of the tools alternated: 5
runs for creation, 3 for the rest, and a single run for the two par2cmdline times above
10 s. par2cmdline 2.0.0, par2cmdline-turbo 1.5.0, ParPar 0.4.6.

| Operation                     | oxipar | par2cmdline | par2cmdline-turbo | ParPar |
|-------------------------------|-------:|------------:|------------------:|-------:|
| create, 10% redundancy        | 1.83 s |     14.34 s |            1.91 s | 1.80 s |
| verify, intact                | 0.26 s |      0.30 s |            0.87 s |        |
| repair, 1% of slices damaged  | 1.60 s |      2.36 s |            2.84 s |        |
| repair, 10% of slices damaged | 2.41 s |     15.99 s |            4.44 s |        |

Measured again with 0.2.3, on the same machine but busier, the picture is the same: create
1.96 / 15.96 / 2.15 / 1.99 s, verify 0.30 / 0.30 / 0.87 s, repair 1.59 / 2.39 / 2.82 s with
1% damage and 2.62 / 17.53 / 4.81 s with 10%.

On ARM, 0.2.2 on GitHub's runners (`bench.yml`, run 51788867216), 512 MiB: best of 3 for
creation, best of 2 for repair. par2cmdline comes from Homebrew on macOS, built without
OpenMP. Shared machines are noisy: small differences mean nothing.

| Operation                     | M1 (virtual, 3 cores): oxipar | par2cmdline | turbo | Neoverse-N2 (4 cores): oxipar | par2cmdline | turbo |
|-------------------------------|-------:|--------:|-------:|-------:|--------:|-------:|
| create, 5% redundancy         | 2.22 s |  7.52 s | 2.13 s | 1.66 s |  6.95 s | 1.94 s |
| create, 10% redundancy        | 2.98 s | 12.64 s | 2.90 s | 2.63 s | 13.25 s | 3.22 s |
| create, 30% redundancy        | 7.47 s | 37.41 s | 8.87 s | 6.17 s | 38.50 s | 8.69 s |
| repair, 1% of slices damaged  | 3.87 s |  2.67 s | 4.55 s | 3.48 s |  2.29 s | 3.03 s |
| repair, 5% of slices damaged  | 4.14 s |  7.12 s | 5.24 s | 3.61 s |  7.64 s | 4.47 s |
| repair, 10% of slices damaged | 4.56 s | 13.09 s | 7.13 s | 4.48 s | 14.46 s | 6.24 s |
| repair, last 5% cut off       | 3.41 s |  7.99 s | 3.84 s | 3.58 s |  7.88 s | 3.35 s |

With 1% damage, 0.2.2 was slower than par2cmdline on the Neoverse-N2 because it waited for
the disk (see "Flushing early" below). On the M1 the two runs above were too few: with 5
rounds oxipar took 2.73 s and par2cmdline 3.19 s, in a wide range (2.4-4.3 s).

The tables below were measured with the version current when each part was written.

## A real backup

The figures above come from benchmarks. These come from the log of
[ios-cloud-backup](https://github.com/luismiguelopes/ios-cloud-backup), a script that packs an
iPhone backup into 5 GB parts and runs `create -r15 -n10`, then `verify`. About 2000 slices of
39-49 MB and 300 recovery slices, on the MacBook Pro above (16 GB), default options.

| Date       | Tool         |     Data | create  |    Speed | verify |
|------------|--------------|---------:|--------:|---------:|-------:|
| 2026-09-27 | par2cmdline  |   66 GiB | 78m 56s | 14 MiB/s | 1m 29s |
| 2026-10-19 | par2cmdline  |   67 GiB | 48m 27s | 24 MiB/s | 1m 31s |
| 2026-11-04 | par2cmdline  |   69 GiB | 52m 01s | 23 MiB/s | 1m 29s |
| 2026-11-13 | par2cmdline  |   69 GiB | 48m 57s | 24 MiB/s | 1m 23s |
| 2026-12-15 | par2cmdline  |   71 GiB | 67m 58s | 18 MiB/s | 1m 01s |
| 2026-12-21 | oxipar 0.1.0 | 72.7 GiB | 60m 20s | 21 MiB/s | 1m 03s |
| 2026-12-26 | oxipar 0.2.3 | 87.0 GiB | 10m 52s | 137 MiB/s | 1m 12s |
| 2026-12-30 | oxipar 0.2.4 | 90.6 GiB | 12m 39s | 122 MiB/s | 1m 34s |

Per GiB, creation is 5-6 times faster than the median of the five par2cmdline runs;
verification is about the same. 0.1.0 gained nothing here because of the memory problem
described in "Memory (0.1.1)" below.

This is a log of daily use, not a benchmark: one run per row, on different days and data, with
other programs running. The sizes of the par2cmdline sets are rounded, and the log does not say
which version of par2cmdline ran. The two last rows are too few to compare 0.2.3 with 0.2.4.

## Where the time goes

Creating a set has two costs:

1. **Hashing:** the MD5 of each whole file (sequential), plus the MD5 and CRC32 of
   every slice (independent per slice).
2. **Reed-Solomon encoding:** `R x N` multiply-accumulates of whole slices in
   GF(2^16), for `R` recovery slices and `N` input slices. This dominates as soon
   as the redundancy is non-trivial: at 10%, `R = 200` passes over the input.

## Encoder design (Phase 5)

`crates/oxipar-core/src/encoder.rs`. The kernel is safe Rust without SIMD
intrinsics. Every hot loop works on plain `[u16; 128]` arrays, which the compiler
vectorises.

- **Nibble multiples.** For each 256-byte chunk of an input slice, compute once the
  64 values `x * (n << 4k)` for `k` in 0..4 and `n` in 0..16. Any product `f * x` is
  then 4 XORs per word, one table per nibble of `f`. The precomputation (76 passes)
  is shared by all `R` outputs. With fewer than 12 outputs, the encoder XORs the 16
  doublings `x * 2^j` for the bits set in `f` instead.
- **Cache blocking and layout.** Inputs are buffered in batches of up to 32 MiB,
  or 16 slices when that is more.
  Batches and outputs are stored chunk-major: all input chunks for one chunk
  position, then all output chunks for it, are contiguous. Memory is then read in
  long sequential runs that the hardware prefetcher follows; with per-slice buffers,
  the kernel stalled on memory and ran at less than half speed. The output chunks
  (`R x 256` bytes) stay in L2, and the 64 multiples (16 KiB) stay in L1.
- **Threads.** Each thread owns a contiguous run of chunk positions, so there is no
  locking. The batch is encoded on a background thread while the main thread reads
  and hashes the next batch. The default is one thread per physical core
  (`cpus.rs`): two hyper-threads on one core compete for its L1 cache, and 8
  threads were about 15% slower than 4 on a 4-core/8-thread CPU.
- **Run-time AVX2 (Phase 5b).** With the `simd` feature (default), `simd.rs` compiles
  the same kernel a second time with AVX2 enabled and calls it when the CPU has
  AVX2. Calling that build needs `unsafe` only
  because running it on a CPU without AVX2 would be undefined behaviour, and the
  call is guarded by `is_x86_feature_detected!`. On aarch64, NEON is always present,
  so the generic build already uses it.
- **NEON kernel on Apple silicon.** See "Apple silicon" below. Entering it is the other
  `unsafe` call of oxipar, and there are no more.
- **Hashing.** Slice MD5 and CRC32 run on up to 4 helper threads. The whole-file MD5
  stays on the main thread, because it is sequential by nature.

The previous single-threaded encoder is kept for the tests (`recovery::ReferenceEncoder`). The
fast encoder is tested against it on odd sizes, partial slices, small and large
`R`, and 1, 3 or 8 threads, and the AVX2 build and the NEON kernel are tested against
the generic one.
Output stays byte-identical to par2cmdline (Phase 4 tests).

Kernel micro-benchmark (one core, i7-8569U, multiply-accumulate throughput per
(input, output) pair):

| Kernel                                 | SSE2 (generic) | AVX2 |
|----------------------------------------|---------------:|-----:|
| 2 x 256 tables (Phase 3)               |       2.0 GB/s | 1.4 GB/s |
| Bit-sliced shift/XOR                   |       2.3 GB/s | 4.0 GB/s |
| **Nibble multiples (Phase 5)**         |  **11.6 GB/s** | **25 GB/s** |

Whole encoder, no I/O (2000 slices of 262 KiB, 200 recovery slices):

| Version                            | 1 thread  | 4 threads |
|------------------------------------|----------:|----------:|
| Phase 5, per-slice buffers, SSE2   | 11.5 GB/s | 34.8 GB/s |
| Chunk-major layout, SSE2           | 15.3 GB/s | 45.1 GB/s |
| Chunk-major layout, AVX2           | 25.3 GB/s | 80.7 GB/s |

## Results

`scripts/bench.sh` (best of 3, random data, single file, default slice size),
MacBook Pro i7-8569U (4 cores / 8 threads, AVX2), macOS. Tools: par2cmdline 2.0.0,
par2cmdline-turbo 1.5.0 and ParPar 0.4.6 (official release binaries).

| Input   | Redundancy | oxipar | par2cmdline | par2cmdline-turbo | ParPar |
|---------|-----------:|-------:|------------:|------------------:|-------:|
| 100 MiB |         5% | 0.40 s |      1.83 s |            0.33 s | 0.43 s |
| 100 MiB |        10% | 0.46 s |      3.39 s |            0.46 s | 0.64 s |
| 100 MiB |        30% | 1.16 s |      9.65 s |            1.10 s | 1.26 s |
| 512 MiB |         5% | 1.56 s |      8.39 s |            1.40 s | 1.47 s |
| 512 MiB |        10% | 2.17 s |     16.22 s |            2.09 s | 2.03 s |
| 512 MiB |        30% | 5.13 s |     49.69 s |            5.38 s | 5.30 s |

oxipar is 4-10x faster than par2cmdline and within about 10% of par2cmdline-turbo
and ParPar, sometimes ahead. Repeated runs vary by about 10-20% on this laptop.
Before Phase 5b (per-slice buffers, SSE2 only, 8 threads), 512 MiB at 10% took
3.95 s.

## Apple silicon

The generic kernel reads and writes every output once per input. On an Apple M1 that made
`create` 28-37% slower than par2cmdline-turbo at 10-20% redundancy, although the same code
was ahead of it on a Neoverse-N2. `neon.rs` multiplies with `PMULL` (three products of
8-bit polynomials per word, Karatsuba) and sums up to 64 inputs before it reduces them and
touches the output.

Kernel alone, 122 inputs per batch, all cores, GB/s per (input, output) pair, medians of 7
alternating rounds on GitHub's runners:

| Recovery slices | M1 (virtual, 3 cores): generic | NEON | Neoverse-N2 (4 cores): generic | NEON |
|----------------:|-----:|---------:|---------:|---------:|
|              20 | 15.0 | **36.5** |     24.8 | **42.2** |
|             200 | 32.1 | **46.7** | **59.7** |     45.4 |
|             400 | 35.5 | **44.8** | **60.8** |     45.6 |

With 16 inputs per batch it was still 25% faster on the M1; with 4 or fewer it was slower.
So it is used on macOS only, from 16 inputs. Later Apple chips have not been measured. It
would also help other aarch64 CPUs with few recovery slices, but the point where it stops
helping is not known.

`create`, 256 MiB in 2000 slices, medians of 3 alternating rounds on the same M1 (a noisy
machine: the generic kernel took 1.85-2.77 s at 200 slices):

| Recovery slices | Generic | NEON   | par2cmdline-turbo 1.5.0 |
|----------------:|--------:|-------:|------------------------:|
|             200 |  2.34 s | 1.60 s |                  1.71 s |
|             400 |  3.51 s | 3.12 s |                  2.87 s |

## Verification (Phase 6)

`oxipar verify` searches every file for slices of the set at any byte offset
(rolling CRC-32, confirmed by MD5; see `crates/oxipar-core/src/verify.rs`).

- **No whole-file MD5 in the common case.** A file is complete when it has the right
  size and every slice is found in place; that check is parallel, while an MD5 of
  the whole file is sequential (about 450 MB/s here). Whole-file MD5 is computed only
  for files without slice checksums.
- **Segments.** Files are cut into segments of about 32 MiB (a multiple of the slice
  size), and the threads take segments and small files from one queue, so a single
  large file uses every core.
- **Logical CPUs.** Slice MD5s are chains of dependent instructions, so a second
  hardware thread per core helps (4 to 8 threads: 0.49 s to 0.35 s for 512 MiB).
  Verification therefore defaults to all logical CPUs; the encoder uses physical
  cores.
- **Short last slices** at the end of a file are found by rolling a window over the
  tail followed by zeros, which gives the CRC of every zero-padded suffix in one
  pass.
- **Second pass.** After a match, the search jumps one slice ahead. In data that
  repeats, those jumps can step over every place where a slice is, so when slices
  are still missing, the files that are not intact (and the extra files) are
  searched again at every offset, for the missing slices only. A file that is not
  intact is therefore read twice. A bitmap of the wanted CRCs (128 KiB) rejects
  almost every window before the hash table: 512 MiB with 20 MiB overwritten takes
  0.75 s instead of 0.55 s without the second pass (3 s before the bitmap).
- **Loading.** The packet scanner reads each PAR2 file in 1 MiB windows. Reading
  each packet with its own seek was slow for sets of many files: 7 s to load the
  2000-file set below, now 0.2 s.

Best of 3, same machine and tools as above. "Shifted" inserts one byte at the start
of the file, so every slice has moved and the whole file must be searched.

| Set                                   | oxipar | par2cmdline | par2cmdline-turbo |
|---------------------------------------|-------:|------------:|------------------:|
| 512 MiB, one file, intact             | 0.37 s |      0.30 s |            0.87 s |
| 512 MiB, one file, shifted            | 0.34 s |      1.10 s |            1.40 s |
| 2000 files (113 MB), intact           | 0.48 s |      0.83 s |            0.41 s |
| 2000 files, one missing, one extended | 0.48 s |      0.83 s |            0.41 s |

## Repair (Phase 7)

`oxipar repair` (see `crates/oxipar-core/src/repair.rs`) recomputes the `m` missing
slices in two passes over the data, both on the encoder's engine:

1. `S_e = R_e + sum_{i available} c_i^e * D_i` for the `m` recovery exponents used:
   the ordinary encoder, fed with every available slice. This is the bulk of the
   work, about as much as creating `m` recovery slices.
2. `D = A^-1 * S`: the same engine with an explicit `m x m` matrix of factors.

**Solving.** `A[k][j] = c_j^e_k` is inverted by Gauss-Jordan elimination, `O(m^3)`.
Done naively (log/antilog tables, one element at a time) that dominated large
repairs: 67 s for 3000 missing slices. The augmented matrix `[A | I]` is now stored
chunk-major like the encoder's data, so eliminating a column (adding multiples of
the pivot row to every other row) is one call of the encoder kernel: nibble
multiples, AVX2, threads over column ranges, and the chunks left of the pivot
column skipped. If the first `m` exponents give a singular matrix, a slower
incremental solver picks independent exponents one at a time instead.

40 MiB file, 4096-byte slices, the last `m` slices cut off:

| Missing slices | naive solver | oxipar | par2cmdline | par2cmdline-turbo |
|---------------:|-------------:|-------:|------------:|------------------:|
| 1000           |       3.1 s  | 0.96 s |             |                   |
| 2000           |      21.1 s  | 2.36 s |     109.7 s |            3.18 s |
| 3000           |      66.8 s  | 4.97 s |             |            5.55 s |

`scripts/bench-repair.sh`: 512 MiB, 2000 slices, 200 recovery slices, one file;
each tool repairs a fresh copy, best of 2 (the time includes verification and
writing the 512 MiB file). Measured before 0.2.2, which is faster (see below).

| Damage                   | oxipar | par2cmdline | par2cmdline-turbo |
|--------------------------|-------:|------------:|------------------:|
| 1% of slices corrupted   | 2.19 s |      2.48 s |            2.89 s |
| 5% of slices corrupted   | 2.85 s |      9.36 s |            4.12 s |
| 10% of slices corrupted  | 3.40 s |     17.60 s |            4.93 s |
| last 5% cut off          | 2.61 s |      9.37 s |            2.58 s |

**Checking the rebuilt files.** Until 0.2.1 each rebuilt file was read back for the MD5
of the whole file, on one thread: 1.2 s for 512 MiB, whatever the damage. It is still read
back, but slice by slice on all threads. Same machine and file as above, medians of 5
alternating rounds:

| Damage                  |  0.2.1 |  0.2.2 |
|-------------------------|-------:|-------:|
| 1% of slices corrupted  | 2.44 s | 1.54 s |
| 10% of slices corrupted | 3.45 s | 2.50 s |

**Flushing early.** No file is replaced before its rebuilt copy is on the disk (`fsync`), so
that a power cut cannot leave a half-written file in its place. Up to 0.2.2 that began when
everything was written, one file at a time: 1.46 s of the 2.92 s that the Neoverse-N2 took
to repair 1% damage. Now 8 threads flush while the files are written and checked
(`repair/flush.rs`). Medians of 5 alternating rounds (3 on the i7), 512 MiB; "small files"
is 100 damaged files out of 1000 of 100 kB:

| Machine, damage          |  0.2.2 | 0.2.2 again |  0.2.3 | par2cmdline |
|--------------------------|-------:|------------:|-------:|------------:|
| Neoverse-N2, 1%          | 3.00 s |      3.00 s | 2.23 s |      2.30 s |
| Neoverse-N2, 10%         | 4.41 s |      4.43 s | 2.84 s |             |
| Neoverse-N2, small files | 0.47 s |             | 0.46 s |      1.68 s |
| M1 (virtual), 1%         | 2.43 s |      2.49 s | 2.17 s |      2.16 s |
| M1 (virtual), 10%        | 4.36 s |      5.15 s | 4.99 s |             |
| M1 (virtual), small files | 0.90 s |            | 0.82 s |      2.05 s |
| i7-8569U, 1%             | 1.53 s |      1.52 s | 1.50 s |      2.30 s |
| i7-8569U, 10%            | 2.32 s |      2.49 s | 2.22 s |             |
| i7-8569U, small files    | 4.60 s |             | 3.33 s |      1.87 s |

The M1 runner is too noisy to show a difference. On the i7, macOS makes the drive itself
write its cache for every file, which is what small files spend their time on.

## Memory (0.1.1)

0.1.0 took half of the physical memory by default, and with large slices that made
creation several times slower than a small limit. There were three causes:

1. **The default** ignored what other programs were using.
2. **The limit was not respected.** Finishing a pass copied every output before
   freeing the original, so creation peaked at about twice `-m`. The outputs now stay
   in the encoder's layout and are converted a few at a time while they are written.
3. **Batches too small.** A batch was at most 32 MiB, so with a high limit and large
   slices it held one or two inputs, and every batch goes through all the outputs in
   memory. Batches now hold at least 16 inputs, counted in the limit.

Batch size alone, 301 MiB of outputs, 4 threads, compute only (MiB/s of input):

| Inputs per batch |  1 |  2 |  4 |  9 |      18 |      32 |  64 |
|------------------|---:|---:|---:|---:|--------:|--------:|----:|
| MiB/s            | 28 | 47 | 74 | 97 | 100-122 | 105-115 | 109 |

Creation, 30 GB of random data in 6 files, slices of 39 MB, 301 recovery slices
(11.7 GB), on the MacBook Pro above (16 GB, in normal use). One run each, two for the
new default. All the volumes compared were byte-identical.

| Version | `-m`            |          Time | Peak memory (footprint) |
|---------|-----------------|--------------:|------------------------:|
| 0.1.0   | default (8 GiB) |        2029 s |               16458 MiB |
| 0.1.0   | 2048            |         366 s |                4169 MiB |
| new     | default (1024)  | 293 s / 280 s |       984 MiB / 909 MiB |
| new     | 256             |         249 s |                 283 MiB |
| new     | 512             |         341 s |                 495 MiB |
| new     | 2048            |         281 s |                1783 MiB |
| new     | 4096            |         259 s |                3587 MiB |

The same with 5 GB of input, interleaved runs:

| `-m`     | 256                 | 512           | 1024                        | 2048                |
|----------|--------------------:|--------------:|----------------------------:|--------------------:|
| Time (s) | 111 / 108 / 112     | 134 / 119     | 137 / 133 / 117 / 125       | 105 / 110 / 106     |

There is no trend with the limit, but 1024 was 10-20% slower than 256 and 2048 here.
The CPU time is about the same, so the difference is spent waiting, most likely for
the disk; the cause is not known. Each of these runs moves 23-30 GB to and from the
disk for 11.7 GB of recovery data: with several passes, the volumes are first
written with zeros after the first range, then filled in.

Repair, 5 GB file, slices of 39 MB, 100 of them damaged, one run each; every repaired
file was identical to the original:

| Version | `-m`           |   Time | Peak memory (footprint) |
|---------|----------------|-------:|------------------------:|
| 0.1.0   | 2048           | 74.5 s |                2238 MiB |
| new     | 2048           | 75.6 s |                2014 MiB |
| new     | default (1024) | 65.6 s |                 935 MiB |
| new     | 512            | 63.7 s |                 980 MiB |

With 512, the peak is above the limit: verification comes first and has its own
memory (see "Verification memory" below), which `-m` does not control. Verifying the
damaged file alone peaks at 884 MiB.

## Known limits and next steps

- **Memory limit (Phase 8, revised in 0.1.1).** Creation holds the `R` recovery
  slices in memory (`R x slice size`, e.g. ~53 MB for 512 MiB at 10%), repair
  `2 x m x slice size`, plus two batches of input slices. When that exceeds the limit
  (`-m`, default 1 GiB at most, see "Memory" above), the work is split
  into passes over byte ranges of the slices, as par2cmdline does: byte range
  `[a, b)` of every output depends only on range `[a, b)` of every input. Creation
  computes the first range while reading the files for their hashes, writes the
  volumes with that range, and fills in each later range in place; the packet MD5s
  are accumulated range by range and written last. Each extra pass rereads the
  input in pieces of `b - a` bytes per slice.
- **Hand-written shuffle kernels** (PSHUFB/TBL, as in ParPar and par2cmdline-turbo)
  were not needed to reach their speed on this machine. They might still help on
  CPUs where the autovectorised kernel is weaker, at the cost of more `unsafe`.
- **AVX-512 and GFNI** builds could be added to `simd.rs` the same way as AVX2,
  but this machine cannot test them.
- **Loading the set** scans the PAR2 files in parallel (Phase 8) and merges their
  packets in a fixed order.
- **Repair** copies the available slices of the files it rebuilds during its first
  pass, writes the recomputed ranges in place, then rereads each rebuilt file
  (usually from the page cache) to check every slice, on all threads. The files are
  flushed to disk meanwhile.
- **Whole-file MD5s** in creation run on worker threads (files spread over up to 4
  workers), overlapping with reading and encoding. With many small files the
  encoder, not hashing, sets the pace.
- **Verification memory:** each thread holds about two slices plus 8 MiB, and the
  thread count is capped so all of them stay under 1 GiB.

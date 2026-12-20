# Performance notes

## Where the time goes

Creating a set has two costs:

1. **Hashing:** the MD5 of each whole file (sequential), plus the MD5 and CRC32 of
   every slice (independent per slice).
2. **Reed-Solomon encoding:** `R x N` multiply-accumulates of whole slices in
   GF(2^16), for `R` recovery slices and `N` input slices. This dominates as soon
   as the redundancy is non-trivial: at 10%, `R = 200` passes over the input.

## Encoder design (Phase 5)

`crates/oxipar-core/src/encoder.rs`. It has no `unsafe` code and no SIMD
intrinsics. Every hot loop works on plain `[u16; 256]` arrays, which the compiler
vectorises.

- **Nibble multiples.** For each 512-byte chunk of an input slice, compute once the
  64 values `x * (n << 4k)` for `k` in 0..4 and `n` in 0..16. Any product `f * x` is
  then 4 XORs per word, one table per nibble of `f`. The precomputation (76 passes)
  is shared by all `R` outputs. With fewer than 12 outputs, the encoder XORs the 16
  doublings `x * 2^j` for the bits set in `f` instead.
- **Cache blocking.** Inputs are buffered in batches of up to 32 MiB. For each chunk
  position, the encoder walks the inputs of the batch and the outputs. The output
  chunks (`R x 512` bytes) stay in L2, and the 64 multiples (32 KiB) stay in L1.
- **Threads.** Each thread owns a contiguous stripe of every output slice, so there
  is no locking. The batch is encoded on a background thread while the main thread
  reads and hashes the next batch.
- **Hashing.** Slice MD5 and CRC32 run on up to 4 helper threads. The whole-file MD5
  stays on the main thread, because it is sequential by nature.

The previous single-threaded encoder is kept as `recovery::ReferenceEncoder`. The
fast encoder is tested against it on odd sizes, partial slices, small and large
`R`, and 1, 3 or 8 threads. Output stays byte-identical to par2cmdline (Phase 4
tests).

Kernel micro-benchmark (one core, i7-8569U, multiply-accumulate throughput per
(input, output) pair):

| Kernel                                 | SSE2 (default) | AVX2 (`target-cpu=native`) |
|----------------------------------------|---------------:|---------------------------:|
| 2 x 256 tables (Phase 3)               |       2.0 GB/s |                   1.4 GB/s |
| Bit-sliced shift/XOR                   |       2.3 GB/s |                   4.0 GB/s |
| **Nibble multiples (Phase 5)**         |  **11.6 GB/s** |                **25 GB/s** |

## Results

`scripts/bench.sh` (best of 3, random data, single file, default slice size),
MacBook Pro i7-8569U (4 cores / 8 threads, AVX2), macOS. Tools: par2cmdline 2.0.0,
par2cmdline-turbo 1.5.0 and ParPar 0.4.6 (official release binaries).

| Input   | Redundancy | oxipar | par2cmdline | par2cmdline-turbo | ParPar |
|---------|-----------:|-------:|------------:|------------------:|-------:|
| 100 MiB |         5% | 0.54 s |      1.55 s |            0.33 s | 0.43 s |
| 100 MiB |        10% | 0.77 s |      3.34 s |            0.45 s | 0.57 s |
| 100 MiB |        30% | 2.05 s |      9.84 s |            1.05 s | 1.20 s |
| 512 MiB |         5% | 2.66 s |      8.50 s |            1.40 s | 1.46 s |
| 512 MiB |        10% | 3.95 s |     16.06 s |            2.18 s | 1.97 s |
| 512 MiB |        30% | 12.0 s |      49.4 s |            5.32 s | 5.31 s |

oxipar is 3-5x faster than par2cmdline, and about 1.7-2.3x slower than
par2cmdline-turbo and ParPar. Both use hand-written SIMD (PSHUFB "shuffle" kernels
with AVX2), selected at run time. Repeated runs vary by about 10-20% on this laptop.

Thread scaling (512 MiB, 10%): 9.2 s with 1 thread (already faster than par2cmdline
with all threads), 5.4 s with 2, 3.8 s with 4, 3.6 s with 8. Building with
`RUSTFLAGS="-C target-cpu=native"` (AVX2) saves another 20-30%. Fat LTO made no
measurable difference.

## Known limits and next steps

- **Memory:** all `R` recovery slices are held in memory (`R x slice size`, e.g.
  ~53 MB for 512 MiB at 10%), plus up to 64 MiB of buffered input.
  par2cmdline-style passes under a memory limit (`-m`) are not implemented.
- **Portable binaries use SSE2 only.** Using AVX2 or NEON at run time, with
  detection, needs a small amount of `unsafe` (calling a `#[target_feature]`
  function), which the project currently forbids. Without `unsafe`, the
  alternative is to ship a separate x86-64-v3 build.
- **Whole-file MD5** is sequential per file. With many files, files could be
  hashed in parallel.

//! Fast, multi-threaded Reed-Solomon encoder.
//!
//! The work is `R x N` multiply-accumulates of whole slices (`R` recovery slices,
//! `N` input slices). Three ideas make it fast without SIMD intrinsics:
//!
//! 1. **Shared precomputation.** Every input slice is multiplied by `R` different
//!    factors. For each 256-byte chunk of an input, the encoder computes once the 64
//!    "nibble multiples" `x * (n << 4k)` (`k` in 0..4, `n` in 0..16). Each of the
//!    `R` products then costs 4 XORs per word:
//!    `f*x = M[0][f & 15] ^ M[1][(f>>4) & 15] ^ M[2][(f>>8) & 15] ^ M[3][f>>12]`.
//!    With few recovery slices the precomputation would dominate, so the encoder
//!    instead XORs together the doublings `x * 2^j` for the bits set in `f`.
//! 2. **Cache blocking.** Inputs are buffered in batches. For one chunk position,
//!    the encoder walks every input of the batch and every output. The output chunks
//!    (`R * 256` bytes) stay in L2, and the multiples of the current input (16 KiB)
//!    stay in L1. Batches and outputs are stored chunk-major, so everything one
//!    chunk position needs is contiguous in memory.
//! 3. **Threads.** The chunk positions are cut into contiguous runs, one per thread.
//!    Each thread owns its run of every output, so no synchronisation is needed.
//!
//! All loops are over plain `u16` arrays, which the compiler vectorises: SSE2 on any
//! x86-64, NEON on aarch64. On x86-64 with the `simd` feature (on by default), an
//! AVX2 build of the same code is selected at run time (see `crate::simd`).

use std::thread;

use crate::gf16::{input_constant_logs, recovery_factor};

#[cfg(feature = "simd")]
use crate::simd::encode_chunks;

/// Without the `simd` feature, only the generic build exists.
#[cfg(not(feature = "simd"))]
fn encode_chunks(outputs: &mut [u16], inputs: &[u16], stride: usize, factors: &[Vec<u16>]) {
    encode_chunks_generic(outputs, inputs, stride, factors);
}

/// Name of the kernel build the encoder uses on this CPU: `"avx2"` (x86-64 with
/// AVX2, `simd` feature on) or `"generic"`.
pub fn kernel_name() -> &'static str {
    #[cfg(feature = "simd")]
    return crate::simd::kernel_name();
    #[cfg(not(feature = "simd"))]
    "generic"
}

/// Words (u16) per chunk: 256 bytes. Small enough that the 64 nibble multiples
/// (16 KiB) fit twice in a 32 KiB L1 cache, for two hyper-threads.
pub(crate) const WORDS: usize = 128;
/// With at least this many recovery slices, the nibble-multiple tables pay off.
const NIBBLE_THRESHOLD: usize = 12;
/// Memory used to buffer one batch of input slices (two batches exist at once: one
/// being filled, one being encoded), unless [`MIN_BATCH`] slices need more.
const BATCH_BYTES: usize = 32 << 20;
/// Input slices per batch below which encoding slows down. Every batch reads and
/// writes all the outputs once; when they are larger than the cache, that takes
/// longer than the arithmetic unless enough inputs share it. With 301 MiB of outputs,
/// 1 input per batch was 4 times slower than 16, and more than 16 gained nothing.
const MIN_BATCH: usize = 16;
/// Upper bound on the number of input slices in a batch.
const MAX_BATCH: usize = 256;

type Chunk = [u16; WORDS];

/// `dst = src * 2` in GF(2^16), word by word.
#[inline(always)]
fn double(dst: &mut Chunk, src: &Chunk) {
    for (d, &s) in dst.iter_mut().zip(src) {
        let carry = ((s as i16) >> 15) as u16;
        *d = (s << 1) ^ (carry & 0x100B);
    }
}

#[inline(always)]
fn xor_into(dst: &mut Chunk, a: &Chunk, b: &Chunk) {
    for ((d, &x), &y) in dst.iter_mut().zip(a).zip(b) {
        *d = x ^ y;
    }
}

/// Per-thread scratch space: the 16 doublings and the 64 nibble multiples.
struct Scratch {
    doublings: Box<[Chunk; 16]>,
    multiples: Box<[Chunk; 64]>,
}

impl Scratch {
    fn new() -> Self {
        Self {
            doublings: Box::new([[0; WORDS]; 16]),
            multiples: Box::new([[0; WORDS]; 64]),
        }
    }

    /// `doublings[j] = x * 2^j`.
    #[inline(always)]
    fn load(&mut self, x: &Chunk) {
        self.doublings[0] = *x;
        for j in 1..16 {
            let (done, rest) = self.doublings.split_at_mut(j);
            double(&mut rest[0], &done[j - 1]);
        }
    }

    /// `multiples[16k + n] = x * (n << 4k)`, from the doublings.
    #[inline(always)]
    fn build_multiples(&mut self) {
        for k in 0..4 {
            let base = 16 * k;
            self.multiples[base] = [0; WORDS];
            for n in 1..16usize {
                let lower = n & (n - 1);
                let bit = n.trailing_zeros() as usize;
                let (done, rest) = self.multiples.split_at_mut(base + n);
                xor_into(
                    &mut rest[0],
                    &done[base + lower],
                    &self.doublings[4 * k + bit],
                );
            }
        }
    }

    /// `acc ^= f * x` using the nibble multiples (4 XORs per word).
    #[inline(always)]
    fn apply_multiples(&self, acc: &mut Chunk, f: u16) {
        let m = &self.multiples;
        let t0 = &m[(f & 15) as usize];
        let t1 = &m[16 + ((f >> 4) & 15) as usize];
        let t2 = &m[32 + ((f >> 8) & 15) as usize];
        let t3 = &m[48 + (f >> 12) as usize];
        for i in 0..WORDS {
            acc[i] ^= t0[i] ^ t1[i] ^ t2[i] ^ t3[i];
        }
    }

    /// `acc ^= f * x` using the doublings (one XOR per bit set in `f`).
    #[inline(always)]
    fn apply_doublings(&self, acc: &mut Chunk, f: u16) {
        let mut bits = f;
        while bits != 0 {
            let j = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            for (a, &d) in acc.iter_mut().zip(&self.doublings[j]) {
                *a ^= d;
            }
        }
    }
}

/// Encodes a run of chunk positions.
///
/// `outputs` holds, for each chunk position, the chunks of all `factors[0].len()`
/// outputs one after another. `inputs` holds, for each chunk position, `stride`
/// input chunks one after another, of which the first `factors.len()` are in use.
/// Both layouts keep everything one chunk position needs contiguous in memory.
///
/// This is the generic build: [`encode_chunks`] picks a CPU-specific build of the same
/// code when one is available.
#[inline(always)]
pub(crate) fn encode_chunks_generic(
    outputs: &mut [u16],
    inputs: &[u16],
    stride: usize,
    factors: &[Vec<u16>],
) {
    let count = factors.first().map_or(0, Vec::len);
    if count == 0 {
        return;
    }
    let use_multiples = count >= NIBBLE_THRESHOLD;
    let mut scratch = Scratch::new();
    for (out_group, in_group) in outputs
        .chunks_exact_mut(count * WORDS)
        .zip(inputs.chunks_exact(stride * WORDS))
    {
        for (input, row) in in_group.chunks_exact(WORDS).zip(factors) {
            let Ok(x) = <&Chunk>::try_from(input) else {
                continue;
            };
            scratch.load(x);
            if use_multiples {
                scratch.build_multiples();
            }
            for (out, &f) in out_group.chunks_exact_mut(WORDS).zip(row) {
                let Ok(acc) = <&mut Chunk>::try_from(out) else {
                    continue;
                };
                if use_multiples {
                    scratch.apply_multiples(acc, f);
                } else {
                    scratch.apply_doublings(acc, f);
                }
            }
        }
    }
}

/// How the work is split to respect a memory limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemoryPlan {
    /// Length of the byte range of every slice processed in one pass: the whole slice
    /// when it fits, else a multiple of the chunk size (at least one chunk).
    pub(crate) range: usize,
    /// Bytes to buffer per batch of inputs.
    batch_bytes: usize,
}

impl MemoryPlan {
    /// Splits slices of `slice_len` bytes so that `outputs` ranges held in memory and
    /// two batches out of `inputs` input ranges fit in `budget` bytes. The batches get
    /// a quarter of the budget, or more when [`MIN_BATCH`] ranges need it.
    pub(crate) fn new(slice_len: usize, inputs: usize, outputs: usize, budget: u64) -> Self {
        let batch_bytes = usize::try_from(budget / 8).map_or(BATCH_BYTES, |b| b.min(BATCH_BYTES));
        let range = if outputs == 0 {
            slice_len
        } else {
            let buffered = 2 * min_batch(inputs, outputs);
            let fits = (budget - budget / 4) / outputs as u64;
            let fits = fits.min(budget / (outputs + buffered) as u64);
            let fits = usize::try_from(fits).unwrap_or(usize::MAX);
            let chunk = 2 * WORDS;
            if fits >= slice_len {
                slice_len
            } else {
                (fits / chunk * chunk).max(chunk).min(slice_len)
            }
        };
        Self { range, batch_bytes }
    }
}

/// The smallest batch worth encoding: [`MIN_BATCH`], but no more than there are
/// inputs, nor more than the outputs (few outputs are cheap to go through again).
fn min_batch(inputs: usize, outputs: usize) -> usize {
    MIN_BATCH.min(inputs).min(outputs).max(1)
}

/// Runs the fastest kernel build on chunk-major data: for every chunk position,
/// `outputs[o] ^= sum_i factors[i][o] * inputs[i]` (see [`encode_chunks_generic`]).
pub(crate) fn kernel(outputs: &mut [u16], inputs: &[u16], stride: usize, factors: &[Vec<u16>]) {
    encode_chunks(outputs, inputs, stride, factors);
}

/// A batch of input slices in chunk-major layout (see [`encode_chunks`]).
#[derive(Debug)]
struct Batch {
    /// Global input slice numbers, in slot order.
    indices: Vec<usize>,
    /// `chunks x capacity x WORDS` words.
    data: Vec<u16>,
}

/// Multiplies a batch of inputs into the outputs, using up to `threads` threads.
fn encode_batch(
    outputs: &mut [u16],
    batch: &Batch,
    capacity: usize,
    factors: &[Vec<u16>],
    chunks: usize,
    threads: usize,
) {
    let count = factors.first().map_or(0, Vec::len);
    let per_thread = chunks.div_ceil(threads.clamp(1, chunks.max(1))).max(1);
    thread::scope(|scope| {
        for (outs, ins) in outputs
            .chunks_mut(per_thread * count * WORDS)
            .zip(batch.data.chunks(per_thread * capacity * WORDS))
        {
            scope.spawn(move || encode_chunks(outs, ins, capacity, factors));
        }
    });
}

/// What a background batch job hands back: the outputs and the batch, whose buffer
/// is reused.
type JobResult = (Vec<u16>, Batch);

/// The factor by which each input is multiplied in each output.
#[derive(Debug)]
enum Coefficients {
    /// Recovery slices: input `i` times `c_i^e` in the output with exponent `e`.
    Powers {
        constant_logs: Vec<u16>,
        exponents: Vec<u32>,
    },
    /// An explicit matrix: `rows[i][o]` multiplies input `i` in output `o`.
    Matrix { rows: Vec<Vec<u16>>, outputs: usize },
}

impl Coefficients {
    fn inputs(&self) -> usize {
        match self {
            Self::Powers { constant_logs, .. } => constant_logs.len(),
            Self::Matrix { rows, .. } => rows.len(),
        }
    }

    fn outputs(&self) -> usize {
        match self {
            Self::Powers { exponents, .. } => exponents.len(),
            Self::Matrix { outputs, .. } => *outputs,
        }
    }

    /// The factors of input `index` in every output.
    fn row(&self, index: usize) -> Vec<u16> {
        match self {
            Self::Powers {
                constant_logs,
                exponents,
            } => {
                let log = constant_logs[index];
                exponents.iter().map(|&e| recovery_factor(log, e)).collect()
            }
            Self::Matrix { rows, .. } => rows[index].clone(),
        }
    }
}

/// The batching, multi-threaded engine behind [`RecoveryEncoder`] and
/// [`SliceCombiner`]: computes `outputs[o] = sum_i factor(i, o) * inputs[i]`.
#[derive(Debug)]
struct Engine {
    slice_size: usize,
    /// Chunks per slice (the slice is zero-padded to a whole number of chunks).
    chunks: usize,
    coefficients: Coefficients,
    /// All outputs in chunk-major layout, unless a background job owns them.
    outputs: Option<Vec<u16>>,
    /// The batch being encoded in the background, if any.
    job: Option<thread::JoinHandle<JobResult>>,
    /// The batch being filled.
    batch: Batch,
    /// A batch buffer ready for reuse.
    spare: Option<Vec<u16>>,
    /// Input slices per batch.
    batch_limit: usize,
    threads: usize,
}

impl Engine {
    fn new(
        slice_size: usize,
        coefficients: Coefficients,
        threads: usize,
        batch_bytes: usize,
    ) -> Self {
        let chunks = slice_size.div_ceil(2 * WORDS).max(1);
        let outputs = vec![0u16; chunks * coefficients.outputs() * WORDS];
        let least = min_batch(coefficients.inputs(), coefficients.outputs());
        let most = coefficients.inputs().clamp(least, MAX_BATCH);
        let batch_limit = (batch_bytes / (2 * chunks * WORDS)).clamp(least, most);
        Self {
            slice_size,
            chunks,
            coefficients,
            outputs: Some(outputs),
            job: None,
            batch: Batch {
                indices: Vec::new(),
                data: Vec::new(),
            },
            spare: None,
            batch_limit,
            threads: threads.max(1),
        }
    }

    fn add_input_slice(&mut self, index: usize, data: &[u8]) {
        if index >= self.coefficients.inputs() || self.coefficients.outputs() == 0 {
            return;
        }
        let capacity = self.batch_limit;
        if self.batch.data.is_empty() {
            self.batch.data = self
                .spare
                .take()
                .unwrap_or_else(|| vec![0u16; self.chunks * capacity * WORDS]);
        }
        let slot = self.batch.indices.len();
        let data = &data[..data.len().min(self.slice_size)];
        let mut bytes = data.chunks(2 * WORDS);
        for group in self.batch.data.chunks_exact_mut(capacity * WORDS) {
            let Some(dst) = group.get_mut(slot * WORDS..(slot + 1) * WORDS) else {
                continue;
            };
            let src = bytes.next().unwrap_or_default();
            let mut pairs = src.chunks_exact(2);
            let mut filled = 0;
            for (w, pair) in dst.iter_mut().zip(&mut pairs) {
                *w = u16::from_le_bytes([pair[0], pair[1]]);
                filled += 1;
            }
            if let [last] = pairs.remainder() {
                dst[filled] = u16::from(*last);
                filled += 1;
            }
            dst[filled..].fill(0);
        }
        self.batch.indices.push(index);
        if self.batch.indices.len() >= capacity {
            self.flush();
        }
    }

    /// Waits for the background job, if any, and takes back the outputs.
    fn wait(&mut self) {
        if let Some(job) = self.job.take() {
            match job.join() {
                Ok((outputs, batch)) => {
                    self.outputs = Some(outputs);
                    self.spare = Some(batch.data);
                }
                // A worker panicked: that is a bug, so let the panic continue.
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
    }

    /// Starts encoding the buffered inputs in the background.
    fn flush(&mut self) {
        if self.batch.indices.is_empty() {
            return;
        }
        self.wait();
        let Some(mut outputs) = self.outputs.take() else {
            return;
        };
        let batch = std::mem::replace(
            &mut self.batch,
            Batch {
                indices: Vec::new(),
                data: Vec::new(),
            },
        );
        let factors: Vec<Vec<u16>> = batch
            .indices
            .iter()
            .map(|&index| self.coefficients.row(index))
            .collect();
        let (capacity, chunks, threads) = (self.batch_limit, self.chunks, self.threads);
        self.job = Some(thread::spawn(move || {
            encode_batch(&mut outputs, &batch, capacity, &factors, chunks, threads);
            (outputs, batch)
        }));
    }

    /// Finishes the computation. The input buffers are freed.
    fn finish(mut self) -> Outputs {
        self.flush();
        self.wait();
        Outputs {
            slice_size: self.slice_size,
            count: self.coefficients.outputs(),
            data: self.outputs.take().unwrap_or_default(),
            cached: 0..0,
            cache: Vec::new(),
        }
    }
}

/// Bytes of outputs that [`Outputs::get`] converts at a time (at least one output).
const OUTPUT_CACHE_BYTES: usize = 8 << 20;

/// The finished outputs. They stay in the encoder's chunk-major layout and are
/// converted to plain slices a few at a time: converting all of them at once would
/// need twice the memory.
#[derive(Debug)]
pub(crate) struct Outputs {
    slice_size: usize,
    count: usize,
    /// All outputs in chunk-major layout.
    data: Vec<u16>,
    /// The outputs held in `cache`, one after another.
    cached: std::ops::Range<usize>,
    cache: Vec<u8>,
}

impl Outputs {
    /// The bytes of output `index` (empty if out of range). Fastest in ascending order.
    pub(crate) fn get(&mut self, index: usize) -> &[u8] {
        if index >= self.count {
            return &[];
        }
        let chunk = 2 * WORDS;
        let padded = self.data.len() / self.count * 2;
        if !self.cached.contains(&index) {
            let group = (OUTPUT_CACHE_BYTES / padded.max(1)).max(1);
            self.cached = index..(index + group).min(self.count);
            self.cache.resize(self.cached.len() * padded, 0);
            for (position, chunks) in self.data.chunks_exact(self.count * WORDS).enumerate() {
                let wanted = &chunks[self.cached.start * WORDS..self.cached.end * WORDS];
                for (slot, words) in wanted.chunks_exact(WORDS).enumerate() {
                    let at = slot * padded + position * chunk;
                    let bytes = self.cache[at..at + chunk].chunks_exact_mut(2);
                    for (pair, word) in bytes.zip(words) {
                        pair.copy_from_slice(&word.to_le_bytes());
                    }
                }
            }
        }
        let at = (index - self.cached.start) * padded;
        &self.cache[at..at + self.slice_size]
    }

    /// Every output as a separate vector.
    fn into_vecs(mut self) -> Vec<Vec<u8>> {
        (0..self.count).map(|i| self.get(i).to_vec()).collect()
    }
}

/// Accumulates recovery slices while input slices are fed to it.
///
/// Inputs are buffered and processed in batches by several threads. While one batch
/// is being encoded in the background, the caller can already read and hash the
/// next one. The result is identical to [`crate::recovery::ReferenceEncoder`].
#[derive(Debug)]
pub struct RecoveryEncoder(Engine);

impl RecoveryEncoder {
    /// Prepares an encoder for `input_slices` input slices of `slice_size` bytes,
    /// producing one recovery slice per exponent. Uses one thread per physical core.
    ///
    /// Memory use is about `exponents.len() * slice_size` bytes for the outputs, plus
    /// two batches of buffered input: 32 MiB each, or 16 slices if that is more.
    /// [`RecoveryEncoder::finish`] needs the memory of the outputs a second time.
    pub fn new(slice_size: usize, input_slices: usize, exponents: Vec<u32>) -> Self {
        let threads = crate::cpus::default_threads();
        Self::with_threads(slice_size, input_slices, exponents, threads)
    }

    /// Like [`RecoveryEncoder::new`], with an explicit thread count (at least 1).
    pub fn with_threads(
        slice_size: usize,
        input_slices: usize,
        exponents: Vec<u32>,
        threads: usize,
    ) -> Self {
        Self::with_batch(slice_size, input_slices, exponents, threads, BATCH_BYTES)
    }

    /// An encoder for `range` bytes of every slice, at most `plan.range`.
    pub(crate) fn planned(
        plan: MemoryPlan,
        range: usize,
        input_slices: usize,
        exponents: Vec<u32>,
        threads: usize,
    ) -> Self {
        Self::with_batch(range, input_slices, exponents, threads, plan.batch_bytes)
    }

    fn with_batch(
        slice_size: usize,
        input_slices: usize,
        exponents: Vec<u32>,
        threads: usize,
        batch_bytes: usize,
    ) -> Self {
        let coefficients = Coefficients::Powers {
            constant_logs: input_constant_logs(input_slices),
            exponents,
        };
        Self(Engine::new(slice_size, coefficients, threads, batch_bytes))
    }

    /// Adds input slice number `index` (global, in Main file order). `data` may be
    /// shorter than the slice size (the last slice of a file): the rest counts as
    /// zeros. Slices can be added in any order. Indices out of range are ignored.
    pub fn add_input_slice(&mut self, index: usize, data: &[u8]) {
        self.0.add_input_slice(index, data);
    }

    /// Returns `(exponent, data)` for every recovery slice.
    pub fn finish(mut self) -> Vec<(u32, Vec<u8>)> {
        let exponents = match &mut self.0.coefficients {
            Coefficients::Powers { exponents, .. } => exponents.clone(),
            Coefficients::Matrix { .. } => Vec::new(),
        };
        exponents
            .into_iter()
            .zip(self.0.finish().into_vecs())
            .collect()
    }

    /// The recovery slices, in the order of the exponents, without a second copy.
    pub(crate) fn into_outputs(self) -> Outputs {
        self.0.finish()
    }
}

/// Computes arbitrary linear combinations of slices: output `o` is
/// `sum_i rows[i][o] * input_i`. Repair uses it to apply the inverted matrix.
#[derive(Debug)]
pub(crate) struct SliceCombiner(Engine);

impl SliceCombiner {
    /// Combines `range` bytes of every slice, at most `plan.range`. `rows[i]` holds
    /// the factors of input `i` in each of the `outputs` outputs.
    pub(crate) fn new(
        plan: MemoryPlan,
        range: usize,
        rows: Vec<Vec<u16>>,
        outputs: usize,
        threads: usize,
    ) -> Self {
        let coefficients = Coefficients::Matrix { rows, outputs };
        Self(Engine::new(range, coefficients, threads, plan.batch_bytes))
    }

    /// Adds input `index`; shorter data counts as zero-padded.
    pub(crate) fn add_input_slice(&mut self, index: usize, data: &[u8]) {
        self.0.add_input_slice(index, data);
    }

    /// Returns every output.
    pub(crate) fn finish(self) -> Outputs {
        self.0.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery::ReferenceEncoder;

    fn pseudo_random(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u8
            })
            .collect()
    }

    /// Compares the fast encoder with the reference for one configuration.
    fn check(slice_size: usize, lengths: &[usize], recovery: u32, threads: usize) {
        let exponents: Vec<u32> = (0..recovery).map(|e| e * 37 % 65535).collect();
        let mut fast =
            RecoveryEncoder::with_threads(slice_size, lengths.len(), exponents.clone(), threads);
        // A small batch limit exercises the multi-batch path.
        fast.0.batch_limit = 3;
        let mut slow = ReferenceEncoder::new(slice_size, lengths.len(), exponents);
        for (i, &len) in lengths.iter().enumerate() {
            let data = pseudo_random(len, i as u64 + 1);
            fast.add_input_slice(i, &data);
            slow.add_input_slice(i, &data);
        }
        assert_eq!(
            fast.finish(),
            slow.finish(),
            "slice {slice_size}, lengths {lengths:?}, R {recovery}, threads {threads}"
        );
    }

    #[test]
    fn matches_reference_encoder() {
        // Few outputs (doublings path) and many (nibble-multiples path); slices that
        // are smaller than, equal to and larger than a chunk; partial inputs; odd
        // byte counts; more threads than chunks.
        for &threads in &[1, 3, 8] {
            check(4, &[4, 1, 3], 2, threads);
            check(512, &[512, 100, 511, 1], 5, threads);
            check(
                512,
                &[512, 512, 512, 512, 7],
                NIBBLE_THRESHOLD as u32,
                threads,
            );
            check(1028, &[1028, 1027, 2, 1000, 1028, 600], 20, threads);
            check(4096 * 3 + 4, &[12_292, 9_999, 1, 12_292], 40, threads);
        }
    }

    /// The kernel build chosen at run time (AVX2 on most x86-64 CPUs) must give
    /// exactly the generic build's result.
    #[test]
    fn dispatched_kernel_matches_generic() {
        for (count, stride, used) in [(3, 4, 4), (20, 5, 3), (NIBBLE_THRESHOLD, 2, 2)] {
            let chunks = 3;
            let inputs: Vec<u16> = pseudo_random(chunks * stride * WORDS * 2, 7)
                .chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
                .collect();
            let factors: Vec<Vec<u16>> = (0..used)
                .map(|i| {
                    (0..count)
                        .map(|o| (i * 7919 + o * 104_729 + 1) as u16)
                        .collect()
                })
                .collect();
            let start: Vec<u16> = (0..chunks * count * WORDS).map(|i| i as u16).collect();
            let mut generic = start.clone();
            encode_chunks_generic(&mut generic, &inputs, stride, &factors);
            let mut dispatched = start.clone();
            encode_chunks(&mut dispatched, &inputs, stride, &factors);
            assert_eq!(generic, dispatched, "count {count}");
            assert_ne!(generic, start);
        }
    }

    #[test]
    fn pass_lengths() {
        let range =
            |slice, inputs, outputs, budget| MemoryPlan::new(slice, inputs, outputs, budget).range;
        // 10 outputs and 2 x 10 buffered inputs.
        assert_eq!(range(1000, 100, 10, 30_000), 1000);
        assert_eq!(range(1000, 100, 10, 29_999), 768);
        assert_eq!(range(1000, 100, 0, 0), 1000);
        assert_eq!(range(100_000, 100, 10, 1), 256);
        assert_eq!(range(300, 100, 10, 1), 256);
        assert_eq!(range(100, 100, 10, 1), 100);
        // Few inputs: outputs take at most three quarters.
        assert_eq!(range(100_000, 1, 100, 1_000_000), 7424);
    }

    /// Outputs and input buffers stay within the limit, whatever the slice size.
    #[test]
    fn plans_fit_in_the_budget() {
        for slice in [4096usize, 1 << 20, 39 << 20] {
            for outputs in [1usize, 12, 301, 5000] {
                for budget in [64u64 << 20, 1 << 30, 8 << 30] {
                    let plan = MemoryPlan::new(slice, 2000, outputs, budget);
                    let coefficients = Coefficients::Matrix {
                        rows: vec![Vec::new(); 2000],
                        outputs: 0,
                    };
                    let least = min_batch(coefficients.inputs(), outputs);
                    let batch = (plan.batch_bytes / plan.range).clamp(least, MAX_BATCH);
                    let used = plan.range as u64 * (outputs + 2 * batch) as u64;
                    assert!(used <= budget, "{slice} {outputs} {budget}: {used}");
                    assert!(plan.range == slice || batch >= least);
                }
            }
        }
    }

    /// Outputs can be read in any order, across the groups converted together.
    #[test]
    fn outputs_in_any_order() {
        let slice = 3 << 20;
        let mut enc = RecoveryEncoder::with_threads(slice - 2, 1, (0..7).collect(), 2);
        let data = pseudo_random(slice, 3);
        enc.add_input_slice(0, &data);
        let mut outputs = enc.into_outputs();
        let ascending: Vec<Vec<u8>> = (0..7).map(|i| outputs.get(i).to_vec()).collect();
        assert_eq!(ascending[0], data[..slice - 2]);
        for i in [6, 0, 3, 2, 5, 1, 4] {
            assert!(outputs.get(i) == ascending[i], "output {i}");
        }
        assert!(outputs.get(7).is_empty());
    }

    #[test]
    fn no_recovery_slices() {
        let mut enc = RecoveryEncoder::with_threads(8, 2, Vec::new(), 2);
        enc.add_input_slice(0, b"abcdefgh");
        assert!(enc.finish().is_empty());
    }

    #[test]
    fn out_of_range_inputs_are_ignored() {
        let mut enc = RecoveryEncoder::with_threads(8, 1, vec![0], 2);
        enc.add_input_slice(5, b"abcdefgh");
        assert_eq!(enc.finish(), vec![(0, vec![0u8; 8])]);
    }
}

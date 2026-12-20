//! Fast, multi-threaded Reed-Solomon encoder.
//!
//! The work is `R x N` multiply-accumulates of whole slices (`R` recovery slices,
//! `N` input slices). Three ideas make it fast without `unsafe` or SIMD intrinsics:
//!
//! 1. **Shared precomputation.** Every input slice is multiplied by `R` different
//!    factors. For each 512-byte chunk of an input, the encoder computes once the 64
//!    "nibble multiples" `x * (n << 4k)` (`k` in 0..4, `n` in 0..16). Each of the
//!    `R` products then costs 4 XORs per word:
//!    `f*x = M[0][f & 15] ^ M[1][(f>>4) & 15] ^ M[2][(f>>8) & 15] ^ M[3][f>>12]`.
//!    With few recovery slices the precomputation would dominate, so the encoder
//!    instead XORs together the doublings `x * 2^j` for the bits set in `f`.
//! 2. **Cache blocking.** Inputs are buffered in batches. For one chunk position,
//!    the encoder walks every input of the batch and every output. The output chunks
//!    (`R * 512` bytes) stay in L2, and the multiples of the current input (32 KiB)
//!    stay in L1.
//! 3. **Threads.** The slice is cut into contiguous stripes, one per thread. Each
//!    thread owns its stripe of every output, so no synchronisation is needed.
//!
//! All loops are over plain `u16` arrays, which the compiler vectorises (SSE2 on
//! any x86-64, AVX2 when built with `-C target-cpu=native`).

use std::thread;

use crate::gf16::{input_constant_logs, recovery_factor};

/// Words (u16) per chunk: 512 bytes.
const WORDS: usize = 256;
/// With at least this many recovery slices, the nibble-multiple tables pay off.
const NIBBLE_THRESHOLD: usize = 12;
/// Upper bound on the memory used to buffer one batch of input slices (two batches
/// exist at once: one being filled, one being encoded).
const BATCH_BYTES: usize = 32 << 20;
/// Upper bound on the number of input slices in a batch.
const MAX_BATCH: usize = 256;

type Chunk = [u16; WORDS];

/// `dst = src * 2` in GF(2^16), word by word.
fn double(dst: &mut Chunk, src: &Chunk) {
    for (d, &s) in dst.iter_mut().zip(src) {
        let carry = ((s as i16) >> 15) as u16;
        *d = (s << 1) ^ (carry & 0x100B);
    }
}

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
    fn load(&mut self, x: &Chunk) {
        self.doublings[0] = *x;
        for j in 1..16 {
            let (done, rest) = self.doublings.split_at_mut(j);
            double(&mut rest[0], &done[j - 1]);
        }
    }

    /// `multiples[16k + n] = x * (n << 4k)`, from the doublings.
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

/// Encodes one stripe: `outputs[o] ^= sum_i factors[i][o] * inputs[i]`, chunk by chunk.
/// Every slice here has the same length, a multiple of `WORDS`.
fn encode_stripe(outputs: &mut [&mut [u16]], inputs: &[&[u16]], factors: &[Vec<u16>]) {
    let use_multiples = outputs.len() >= NIBBLE_THRESHOLD;
    let mut scratch = Scratch::new();
    let len = inputs.first().map_or(0, |i| i.len());
    for start in (0..len).step_by(WORDS) {
        let range = start..start + WORDS;
        for (input, row) in inputs.iter().zip(factors) {
            let Some(x) = input
                .get(range.clone())
                .and_then(|s| <&Chunk>::try_from(s).ok())
            else {
                continue;
            };
            scratch.load(x);
            if use_multiples {
                scratch.build_multiples();
            }
            for (out, &f) in outputs.iter_mut().zip(row) {
                let Some(acc) = out
                    .get_mut(range.clone())
                    .and_then(|s| <&mut Chunk>::try_from(s).ok())
                else {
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

/// Multiplies a batch of inputs into the outputs, using up to `threads` threads.
fn encode_batch(
    outputs: &mut [Vec<u16>],
    batch: &[(usize, Vec<u16>)],
    factors: &[Vec<u16>],
    padded_words: usize,
    threads: usize,
) {
    let chunks = padded_words / WORDS;
    let chunks_per_thread = chunks.div_ceil(threads.clamp(1, chunks.max(1)));
    let stripe = chunks_per_thread * WORDS;
    // Rounding the stripe up can leave fewer stripes than requested threads.
    let threads = chunks.div_ceil(chunks_per_thread);

    // Give every thread its own stripe of every output.
    let mut per_thread: Vec<Vec<&mut [u16]>> = (0..threads).map(|_| Vec::new()).collect();
    for out in outputs.iter_mut() {
        for (t, part) in out.chunks_mut(stripe).enumerate() {
            per_thread[t].push(part);
        }
    }
    thread::scope(|scope| {
        for (t, mut outs) in per_thread.into_iter().enumerate() {
            let range = t * stripe..((t + 1) * stripe).min(padded_words);
            scope.spawn(move || {
                let inputs: Vec<&[u16]> = batch.iter().map(|(_, w)| &w[range.clone()]).collect();
                encode_stripe(&mut outs, &inputs, factors);
            });
        }
    });
}

/// What a background batch job hands back: the outputs and the input buffers,
/// which are reused for the next batch.
type JobResult = (Vec<Vec<u16>>, Vec<(usize, Vec<u16>)>);

/// Accumulates recovery slices while input slices are fed to it.
///
/// Inputs are buffered and processed in batches by several threads. While one batch
/// is being encoded in the background, the caller can already read and hash the
/// next one. The result is identical to [`crate::recovery::ReferenceEncoder`].
#[derive(Debug)]
pub struct RecoveryEncoder {
    slice_size: usize,
    /// Slice length in words, rounded up to a whole number of chunks.
    padded_words: usize,
    exponents: Vec<u32>,
    constant_logs: Vec<u16>,
    /// The outputs, unless a background job currently owns them.
    outputs: Option<Vec<Vec<u16>>>,
    /// The batch being encoded in the background, if any.
    job: Option<thread::JoinHandle<JobResult>>,
    batch: Vec<(usize, Vec<u16>)>,
    /// Input buffers ready for reuse.
    spare: Vec<Vec<u16>>,
    batch_limit: usize,
    threads: usize,
}

impl RecoveryEncoder {
    /// Prepares an encoder for `input_slices` input slices of `slice_size` bytes,
    /// producing one recovery slice per exponent. Uses all available CPUs.
    ///
    /// Memory use is about `exponents.len() * slice_size` bytes for the outputs, plus
    /// up to 2 x 32 MiB of buffered input.
    pub fn new(slice_size: usize, input_slices: usize, exponents: Vec<u32>) -> Self {
        let threads = thread::available_parallelism().map_or(1, |n| n.get());
        Self::with_threads(slice_size, input_slices, exponents, threads)
    }

    /// Like [`RecoveryEncoder::new`], with an explicit thread count (at least 1).
    pub fn with_threads(
        slice_size: usize,
        input_slices: usize,
        exponents: Vec<u32>,
        threads: usize,
    ) -> Self {
        let padded_words = slice_size.div_ceil(2).div_ceil(WORDS).max(1) * WORDS;
        let outputs = exponents.iter().map(|_| vec![0u16; padded_words]).collect();
        let batch_limit = (BATCH_BYTES / (2 * padded_words)).clamp(1, MAX_BATCH);
        Self {
            slice_size,
            padded_words,
            exponents,
            constant_logs: input_constant_logs(input_slices),
            outputs: Some(outputs),
            job: None,
            batch: Vec::new(),
            spare: Vec::new(),
            batch_limit,
            threads: threads.max(1),
        }
    }

    /// Adds input slice number `index` (global, in Main file order). `data` may be
    /// shorter than the slice size (the last slice of a file): the rest counts as
    /// zeros. Slices can be added in any order. Indices out of range are ignored.
    pub fn add_input_slice(&mut self, index: usize, data: &[u8]) {
        if index >= self.constant_logs.len() || self.exponents.is_empty() {
            return;
        }
        let data = &data[..data.len().min(self.slice_size)];
        let mut words = self
            .spare
            .pop()
            .unwrap_or_else(|| vec![0u16; self.padded_words]);
        let mut pairs = data.chunks_exact(2);
        let mut filled = 0;
        for (w, pair) in words.iter_mut().zip(&mut pairs) {
            *w = u16::from_le_bytes([pair[0], pair[1]]);
            filled += 1;
        }
        if let [last] = pairs.remainder() {
            words[filled] = u16::from(*last);
            filled += 1;
        }
        words[filled..].fill(0);
        self.batch.push((index, words));
        if self.batch.len() >= self.batch_limit {
            self.flush();
        }
    }

    /// Waits for the background job, if any, and takes back the outputs.
    fn wait(&mut self) {
        if let Some(job) = self.job.take() {
            match job.join() {
                Ok((outputs, batch)) => {
                    self.outputs = Some(outputs);
                    self.spare.extend(batch.into_iter().map(|(_, w)| w));
                }
                // A worker panicked: that is a bug, so let the panic continue.
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
    }

    /// Starts encoding the buffered inputs in the background.
    fn flush(&mut self) {
        if self.batch.is_empty() {
            return;
        }
        self.wait();
        let Some(mut outputs) = self.outputs.take() else {
            return;
        };
        let batch = std::mem::take(&mut self.batch);
        let factors: Vec<Vec<u16>> = batch
            .iter()
            .map(|(index, _)| {
                let log = self.constant_logs[*index];
                self.exponents
                    .iter()
                    .map(|&e| recovery_factor(log, e))
                    .collect()
            })
            .collect();
        let (padded_words, threads) = (self.padded_words, self.threads);
        self.job = Some(thread::spawn(move || {
            encode_batch(&mut outputs, &batch, &factors, padded_words, threads);
            (outputs, batch)
        }));
    }

    /// Returns `(exponent, data)` for every recovery slice.
    pub fn finish(mut self) -> Vec<(u32, Vec<u8>)> {
        self.flush();
        self.wait();
        let size = self.slice_size;
        let outputs = self.outputs.take().unwrap_or_default();
        std::mem::take(&mut self.exponents)
            .into_iter()
            .zip(outputs)
            .map(|(e, words)| {
                let mut bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                bytes.truncate(size);
                (e, bytes)
            })
            .collect()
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
        fast.batch_limit = 3;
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

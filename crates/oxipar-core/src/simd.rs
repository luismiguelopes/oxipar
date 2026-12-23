//! Run-time selection of CPU-specific builds of the encoder kernel.
//!
//! This is the only module of oxipar that contains `unsafe` code, and it contains
//! no unsafe logic of its own. The kernel itself
//! (`encoder::encode_chunks_generic`) is ordinary safe Rust. Here it is
//! compiled a second time with AVX2 enabled, and that build is chosen at run time
//! when the CPU supports it. Calling a function compiled for a CPU feature is
//! `unsafe` only because running it on a CPU without that feature would be
//! undefined behaviour. The call below is guarded by the run-time check.
//!
//! On Apple silicon, a second kernel written with NEON intrinsics (`crate::neon`, also
//! without `unsafe`) replaces the generic one when there are enough inputs. NEON is part
//! of every aarch64 CPU, so that call needs no check. Other aarch64 CPUs keep the generic
//! kernel, which was faster on the one measured (see `docs/performance.md`).
//!
//! Without the `simd` cargo feature this module is replaced by a plain call to the
//! generic kernel, and the whole crate forbids `unsafe`.

#![allow(unsafe_code)]

use crate::encoder::encode_chunks_generic;

/// The AVX2 build of the generic kernel.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn encode_chunks_avx2(outputs: &mut [u16], inputs: &[u16], stride: usize, factors: &[Vec<u16>]) {
    encode_chunks_generic(outputs, inputs, stride, factors);
}

/// Inputs from which the NEON kernel is used. It was 25% faster than the generic one with
/// 16 inputs on an Apple M1, but slower with 4: the solver of `repair` uses one at a time.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const NEON_MIN_INPUTS: usize = 16;

/// The NEON kernel.
#[cfg(all(target_arch = "aarch64", any(test, target_os = "macos")))]
pub(crate) fn encode_chunks_neon(
    outputs: &mut [u16],
    inputs: &[u16],
    stride: usize,
    factors: &[Vec<u16>],
) {
    // SAFETY: the only requirement beyond those of safe code is a CPU with NEON, which
    // is part of the baseline of every aarch64 target this is compiled for.
    unsafe { crate::neon::encode_chunks_pmull(outputs, inputs, stride, factors) };
}

/// Runs the fastest build of the kernel that this CPU supports.
pub(crate) fn encode_chunks(
    outputs: &mut [u16],
    inputs: &[u16],
    stride: usize,
    factors: &[Vec<u16>],
) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU reports AVX2 support, which is the only requirement of
        // `encode_chunks_avx2` beyond those of the safe generic kernel it wraps.
        unsafe { encode_chunks_avx2(outputs, inputs, stride, factors) };
        return;
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    if factors.len() >= NEON_MIN_INPUTS {
        encode_chunks_neon(outputs, inputs, stride, factors);
        return;
    }
    encode_chunks_generic(outputs, inputs, stride, factors);
}

//! Recovery slice generation and the layout of recovery volume files.
//!
//! Recovery slice `e` (the exponent) is `sum_i c_i^e * D_i` over all input slices
//! `D_i`, in GF(2^16), word by word. [`ReferenceEncoder`] computes exactly that,
//! simply and slowly. The fast encoder used for creation is
//! [`crate::encoder::RecoveryEncoder`], and it is tested against this one.

use std::io::{self, Write};

use crate::create::IndexSet;
use crate::gf16::{MulTable, input_constant_logs, recovery_factor};
use crate::hash::RecoverySetId;
use crate::packet::{PacketType, encode_packet};

/// Highest number of recovery slices in one set: exponents must stay below the
/// group order so that every slice is distinct.
pub const MAX_RECOVERY_SLICES: u32 = 65535;

/// The simple, single-threaded reference encoder: one table-driven
/// multiply-accumulate per (input, output) pair.
#[derive(Debug)]
pub struct ReferenceEncoder {
    slice_size: usize,
    exponents: Vec<u32>,
    constant_logs: Vec<u16>,
    outputs: Vec<Vec<u8>>,
}

impl ReferenceEncoder {
    /// Prepares an encoder for `input_slices` input slices of `slice_size` bytes,
    /// producing one recovery slice per exponent.
    ///
    /// Memory use is `exponents.len() * slice_size` bytes.
    pub fn new(slice_size: usize, input_slices: usize, exponents: Vec<u32>) -> Self {
        let outputs = exponents.iter().map(|_| vec![0u8; slice_size]).collect();
        Self {
            slice_size,
            exponents,
            constant_logs: input_constant_logs(input_slices),
            outputs,
        }
    }

    /// Adds input slice number `index` (global, in Main file order). `data` may be
    /// shorter than the slice size (the last slice of a file): the rest counts as
    /// zeros. Slices can be added in any order. Indices out of range are ignored.
    pub fn add_input_slice(&mut self, index: usize, data: &[u8]) {
        let Some(&log) = self.constant_logs.get(index) else {
            return;
        };
        let data = &data[..data.len().min(self.slice_size)];
        for (out, &exponent) in self.outputs.iter_mut().zip(&self.exponents) {
            let factor = recovery_factor(log, exponent);
            MulTable::new(factor).mul_add(out, data);
        }
    }

    /// Returns `(exponent, data)` for every recovery slice.
    pub fn finish(self) -> Vec<(u32, Vec<u8>)> {
        self.exponents.into_iter().zip(self.outputs).collect()
    }
}

/// How recovery slices are spread over volume files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeScheme {
    /// par2cmdline's default: files hold 1, 2, 4, 8, ... slices; the last file
    /// takes whatever is left.
    Variable,
    /// The given number of files with (nearly) equal slice counts; the first files
    /// take one extra slice when the division is not exact. `None` uses as many files
    /// as the variable scheme would.
    Uniform(Option<u32>),
}

/// One recovery volume file: a run of consecutive exponents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumePlan {
    /// First exponent in the file.
    pub first: u32,
    /// Number of recovery slices in the file.
    pub count: u32,
}

/// Errors in planning recovery volumes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// More recovery slices than PAR2 can address.
    #[error("{0} recovery slices exceed the limit of {MAX_RECOVERY_SLICES}")]
    TooManySlices(u32),
    /// More files than recovery slices, or zero files.
    #[error("cannot spread {slices} recovery slices over {files} files")]
    BadFileCount {
        /// Recovery slices to distribute.
        slices: u32,
        /// Requested number of files.
        files: u32,
    },
}

/// Splits `total` recovery slices (exponents `0..total`) into volume files.
pub fn plan_volumes(total: u32, scheme: VolumeScheme) -> Result<Vec<VolumePlan>, PlanError> {
    if total > MAX_RECOVERY_SLICES {
        return Err(PlanError::TooManySlices(total));
    }
    let variable_sizes = || {
        let mut sizes = Vec::new();
        let (mut left, mut next) = (total, 1u32);
        while left > 0 {
            let size = next.min(left);
            sizes.push(size);
            left -= size;
            next = next.saturating_mul(2);
        }
        sizes
    };
    let sizes = match scheme {
        VolumeScheme::Variable => variable_sizes(),
        VolumeScheme::Uniform(files) => {
            // An explicit file count needs at least that many slices (par2cmdline
            // rejects `-c 0 -n 1` too), while `-u` alone with no slices is fine.
            let explicit = files.is_some();
            let files = files.unwrap_or(variable_sizes().len() as u32);
            if total == 0 && !explicit {
                Vec::new()
            } else if files == 0 || files > total {
                return Err(PlanError::BadFileCount {
                    slices: total,
                    files,
                });
            } else {
                let (base, extra) = (total / files, total % files);
                (0..files).map(|i| base + u32::from(i < extra)).collect()
            }
        }
    };
    let mut first = 0;
    Ok(sizes
        .into_iter()
        .map(|count| {
            let plan = VolumePlan { first, count };
            first += count;
            plan
        })
        .collect())
}

fn digits(n: u32) -> usize {
    n.max(1).ilog10() as usize + 1
}

/// File names of the volumes, as par2cmdline forms them: `base.volFIRST+COUNT.par2`,
/// with FIRST zero-padded to the width of the total slice count and COUNT to the
/// width of the largest count.
pub fn volume_file_names(base: &str, plans: &[VolumePlan]) -> Vec<String> {
    let total = plans.iter().map(|p| p.first + p.count).max().unwrap_or(0);
    let largest = plans.iter().map(|p| p.count).max().unwrap_or(0);
    let (wf, wc) = (digits(total), digits(largest));
    plans
        .iter()
        .map(|p| format!("{base}.vol{:0wf$}+{:0wc$}.par2", p.first, p.count))
        .collect()
}

/// Writes one recovery volume: its recovery slice packets interleaved with copies of
/// the critical packets, then the Creator packet.
///
/// The interleaving follows par2cmdline. A file with `k` recovery slices holds
/// `floor(log2 k) + 1` copies of the critical packets (Main, File Descriptions,
/// IFSCs, cycled in that order), spread evenly: after recovery packet `j` come the
/// critical packets `floor(j*T/k)..floor((j+1)*T/k)`, where `T` is the total number
/// of critical packets in the file.
pub fn write_volume<W: Write>(
    mut out: W,
    set: &IndexSet,
    slices: &[(u32, &[u8])],
) -> io::Result<()> {
    let mut packets = set.packets();
    let creator = packets.pop().unwrap_or_default();
    let critical = packets;
    let k = slices.len();
    if k > 0 && !critical.is_empty() {
        let copies = k.ilog2() as usize + 1;
        let total = copies * critical.len();
        for (j, (exponent, data)) in slices.iter().enumerate() {
            out.write_all(&recovery_packet(set.set_id, *exponent, data))?;
            for c in (j * total / k)..((j + 1) * total / k) {
                out.write_all(&critical[c % critical.len()])?;
            }
        }
    }
    out.write_all(&creator)?;
    out.flush()
}

/// Encodes one Recovery Slice packet.
pub fn recovery_packet(set_id: RecoverySetId, exponent: u32, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + data.len());
    body.extend_from_slice(&exponent.to_le_bytes());
    body.extend_from_slice(data);
    encode_packet(set_id, PacketType::RecvSlic, &body)
}

/// Number of recovery slices for a redundancy percentage, as par2cmdline computes it:
/// rounded to the nearest integer, and at least 1 when the percentage is non-zero.
pub fn slices_for_percent(input_slices: u64, percent: u32) -> u64 {
    if percent == 0 {
        return 0;
    }
    ((input_slices * u64::from(percent) + 50) / 100).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gf16::{exp2, mul};

    fn sizes(total: u32, scheme: VolumeScheme) -> Vec<u32> {
        plan_volumes(total, scheme)
            .unwrap()
            .iter()
            .map(|p| p.count)
            .collect()
    }

    #[test]
    fn variable_scheme_matches_par2cmdline() {
        // Observed with par2cmdline 2.0.0.
        assert_eq!(sizes(1, VolumeScheme::Variable), [1]);
        assert_eq!(sizes(2, VolumeScheme::Variable), [1, 1]);
        assert_eq!(sizes(5, VolumeScheme::Variable), [1, 2, 2]);
        assert_eq!(sizes(9, VolumeScheme::Variable), [1, 2, 4, 2]);
        assert_eq!(sizes(12, VolumeScheme::Variable), [1, 2, 4, 5]);
        assert_eq!(sizes(20, VolumeScheme::Variable), [1, 2, 4, 8, 5]);
        assert_eq!(sizes(100, VolumeScheme::Variable), [1, 2, 4, 8, 16, 32, 37]);
        assert!(sizes(0, VolumeScheme::Variable).is_empty());
    }

    #[test]
    fn uniform_scheme_matches_par2cmdline() {
        assert_eq!(sizes(12, VolumeScheme::Uniform(Some(3))), [4, 4, 4]);
        assert_eq!(sizes(13, VolumeScheme::Uniform(Some(3))), [5, 4, 4]);
        assert_eq!(sizes(12, VolumeScheme::Uniform(Some(5))), [3, 3, 2, 2, 2]);
        assert_eq!(sizes(7, VolumeScheme::Uniform(Some(3))), [3, 2, 2]);
        assert_eq!(sizes(12, VolumeScheme::Uniform(None)), [3, 3, 3, 3]);
        assert_eq!(sizes(5, VolumeScheme::Uniform(None)), [2, 2, 1]);
        assert!(plan_volumes(3, VolumeScheme::Uniform(Some(4))).is_err());
        assert!(plan_volumes(3, VolumeScheme::Uniform(Some(0))).is_err());
        assert!(plan_volumes(0, VolumeScheme::Uniform(Some(1))).is_err());
        assert!(
            plan_volumes(0, VolumeScheme::Uniform(None))
                .unwrap()
                .is_empty()
        );
        assert!(plan_volumes(70_000, VolumeScheme::Variable).is_err());
    }

    #[test]
    fn plans_are_consecutive() {
        let plans = plan_volumes(20, VolumeScheme::Variable).unwrap();
        assert_eq!(plans[0], VolumePlan { first: 0, count: 1 });
        assert_eq!(
            plans[4],
            VolumePlan {
                first: 15,
                count: 5
            }
        );
    }

    #[test]
    fn names_match_par2cmdline() {
        let names = |total, scheme| {
            volume_file_names("x", &plan_volumes(total, scheme).unwrap())
                .into_iter()
                .map(|n| {
                    n.trim_start_matches("x.")
                        .trim_end_matches(".par2")
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(names(2, VolumeScheme::Variable), ["vol0+1", "vol1+1"]);
        assert_eq!(
            names(12, VolumeScheme::Variable),
            ["vol00+1", "vol01+2", "vol03+4", "vol07+5"]
        );
        assert_eq!(
            names(100, VolumeScheme::Variable),
            [
                "vol000+01",
                "vol001+02",
                "vol003+04",
                "vol007+08",
                "vol015+16",
                "vol031+32",
                "vol063+37"
            ]
        );
        assert_eq!(
            names(1000, VolumeScheme::Uniform(Some(2))),
            ["vol0000+500", "vol0500+500"]
        );
        assert_eq!(
            names(7, VolumeScheme::Uniform(Some(3))),
            ["vol0+3", "vol3+2", "vol5+2"]
        );
    }

    #[test]
    fn percent_rounding_matches_par2cmdline() {
        // 18 input slices, observed with par2cmdline 2.0.0.
        for (percent, expected) in [
            (0, 0),
            (1, 1),
            (5, 1),
            (10, 2),
            (20, 4),
            (30, 5),
            (34, 6),
            (50, 9),
            (100, 18),
        ] {
            assert_eq!(slices_for_percent(18, percent), expected, "{percent}%");
        }
    }

    #[test]
    fn encoder_matches_the_definition() {
        // Three tiny input slices of 4 bytes (2 words each), the last one partial.
        let inputs: [&[u8]; 3] = [&[1, 0, 2, 0], &[0xFF, 0xFF, 0, 1], &[7, 0]];
        let exponents = vec![0, 1, 5];
        let mut enc = ReferenceEncoder::new(4, 3, exponents.clone());
        // Feed in a scrambled order: the result must not depend on it.
        for i in [2, 0, 1] {
            enc.add_input_slice(i, inputs[i]);
        }
        let out = enc.finish();
        let logs = input_constant_logs(3);
        for (e, data) in &out {
            for w in 0..2 {
                let mut expected = 0u16;
                for (i, input) in inputs.iter().enumerate() {
                    let mut padded = input.to_vec();
                    padded.resize(4, 0);
                    let word = u16::from_le_bytes([padded[2 * w], padded[2 * w + 1]]);
                    let c = exp2(u64::from(logs[i]));
                    expected ^= mul(crate::gf16::pow(c, *e), word);
                }
                assert_eq!(u16::from_le_bytes([data[2 * w], data[2 * w + 1]]), expected);
            }
        }
        // Exponent 0 is the plain XOR of the (padded) inputs.
        assert_eq!(out[0].1, [1 ^ 0xFF ^ 7, 0xFF, 2, 1]);
        assert_eq!(out.iter().map(|o| o.0).collect::<Vec<_>>(), exponents);
    }
}

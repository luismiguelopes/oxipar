//! Number of physical CPU cores, used as the default thread count.
//!
//! The encoder's working set is sized for one core's L1 cache, so two hyper-threads
//! on one core compete for it: one thread per physical core is faster than one per
//! logical CPU (about 15% on a 4-core/8-thread Intel laptop). The standard library
//! only reports logical CPUs, so the count is read from the operating system where
//! that is cheap, without `unsafe` or extra dependencies.

use std::thread;

/// Threads to use by default: the physical core count, capped by the CPUs this
/// process may use. Falls back to the logical count when the core count is unknown.
pub fn default_threads() -> usize {
    let logical = thread::available_parallelism().map_or(1, |n| n.get());
    physical_cores().map_or(logical, |p| p.clamp(1, logical))
}

#[cfg(target_os = "linux")]
fn physical_cores() -> Option<usize> {
    let info = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    cores_from_cpuinfo(&info)
}

#[cfg(target_os = "macos")]
fn physical_cores() -> Option<usize> {
    let out = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.physicalcpu"])
        .output()
        .ok()?;
    String::from_utf8(out.stdout).ok()?.trim().parse().ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn physical_cores() -> Option<usize> {
    None
}

/// Counts distinct `(physical id, core id)` pairs in `/proc/cpuinfo` text.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn cores_from_cpuinfo(info: &str) -> Option<usize> {
    let mut cores = std::collections::BTreeSet::new();
    for block in info.split("\n\n") {
        let field = |name: &str| {
            block.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim() == name).then(|| value.trim().to_owned())
            })
        };
        if let Some(core) = field("core id") {
            cores.insert((field("physical id").unwrap_or_default(), core));
        }
    }
    (!cores.is_empty()).then_some(cores.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_cores_not_hyperthreads() {
        let info = "processor\t: 0\nphysical id\t: 0\ncore id\t\t: 0\n\n\
                    processor\t: 1\nphysical id\t: 0\ncore id\t\t: 1\n\n\
                    processor\t: 2\nphysical id\t: 0\ncore id\t\t: 0\n\n\
                    processor\t: 3\nphysical id\t: 0\ncore id\t\t: 1\n\n\
                    processor\t: 4\nphysical id\t: 1\ncore id\t\t: 0\n";
        assert_eq!(cores_from_cpuinfo(info), Some(3));
    }

    #[test]
    fn unknown_layout() {
        // e.g. some ARM kernels print no core ids
        assert_eq!(
            cores_from_cpuinfo("processor\t: 0\nBogoMIPS\t: 48.00\n"),
            None
        );
    }

    #[test]
    fn default_is_sane() {
        let n = default_threads();
        assert!(n >= 1);
        assert!(n <= thread::available_parallelism().map_or(1, |n| n.get()));
    }
}

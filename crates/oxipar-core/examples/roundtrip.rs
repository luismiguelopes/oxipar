//! Create a PAR2 set, damage a protected file, verify, and repair it.
//!
//! ```sh
//! cargo run -p oxipar-core --example roundtrip
//! ```
//!
//! Everything happens in a fresh directory under the system temp directory, which
//! is removed at the end.

use std::error::Error;
use std::fs;

use oxipar_core::{
    CreateOptions, Job, Outcome, Redundancy, RepairOptions, Slicing, VerifyOptions, create_set,
    load_with_volumes, repair_set, verify_set,
};

fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("oxipar-example-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let result = run(&dir);
    fs::remove_dir_all(&dir)?;
    result
}

fn run(dir: &std::path::Path) -> Result<(), Box<dyn Error>> {
    // Two files to protect.
    let a = dir.join("a.bin");
    let b = dir.join("b.bin");
    let data_a = pseudo_random(200_000);
    fs::write(&a, &data_a)?;
    fs::write(&b, b"a small text file\n".repeat(1000))?;

    // 1. Create: 4 KiB slices, 20% recovery data. Names are stored relative to the
    //    directory of the index file.
    let options = CreateOptions {
        slicing: Slicing::Size(4096),
        redundancy: Redundancy::Percent(20),
        ..CreateOptions::default()
    };
    let index = dir.join("example.par2");
    let created = create_set(&index, &[a.clone(), b.clone()], &options, &Job::new())?;
    println!("created {}", created.index_path.display());
    for (path, plan) in &created.volumes {
        println!(
            "  volume {} ({} recovery slices)",
            path.display(),
            plan.count
        );
    }

    // 2. Damage a.bin: overwrite 10 KiB in the middle.
    let mut damaged = data_a.clone();
    damaged[50_000..60_240].fill(0xAA);
    fs::write(&a, &damaged)?;

    // 3. Verify: load the index and its volumes, then search the files.
    let loaded = load_with_volumes(&index, &Job::new())?;
    let set = loaded.primary_set().ok_or("no recovery set found")?;
    let verify_options = VerifyOptions {
        base_dir: dir.to_path_buf(),
        ..VerifyOptions::default()
    };
    let report = verify_set(set, &verify_options, &Job::new())?;
    for file in &report.files {
        println!("  {}: {:?}", file.name, file.status);
    }
    println!(
        "{} of {} data slices available, {} recovery slices: {:?}",
        report.available_slices(),
        report.total_slices(),
        report.recovery_slices,
        report.outcome()
    );

    // 4. Repair. The damaged file is kept as a.bin.1.
    if report.outcome() == Outcome::RepairPossible {
        let repaired = repair_set(
            &loaded,
            set,
            &report,
            &RepairOptions::default(),
            &Job::new(),
        )?;
        for file in &repaired.files {
            println!("  {}: {:?}", file.name, file.action);
        }
    }
    assert_eq!(fs::read(&a)?, data_a, "a.bin is restored");
    println!("{} restored", a.display());
    Ok(())
}

/// Bytes from a small xorshift generator, so the example needs no dependency.
fn pseudo_random(n: usize) -> Vec<u8> {
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 32) as u8
        })
        .collect()
}

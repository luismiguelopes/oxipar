# oxipar-core

A pure-Rust library for **PAR2** (Parity Volume Set 2.0) recovery sets: it parses
them, creates them (index file and recovery volumes), verifies the protected files
and repairs them. It is the engine of the [`oxipar`](https://crates.io/crates/oxipar)
command-line tool.

- Compatible with [par2cmdline](https://github.com/Parchive/par2cmdline): for the
  same files and options, the sets it writes are byte-identical to par2cmdline's
  (except for the Creator packet), and verification reaches the same verdicts.
- Fast: a multi-threaded, cache-blocked Reed-Solomon encoder over GF(2^16), with an
  AVX2 build chosen at run time and a NEON kernel for Apple silicon.
- Built for damaged input: packets are found wherever they are, every packet's MD5
  is checked, and slices are found at any offset, in renamed or shifted copies.
- Progress and cancellation: every operation takes a `Job`, a handle that another
  thread can use to read the current stage and its progress, or to stop the work. A
  cancelled operation cleans up after itself and never leaves a file half repaired.
- Bounded memory: creation and repair split the work into passes when the
  recovery data does not fit in the memory limit.

```rust
use std::path::{Path, PathBuf};
use oxipar_core::{
    CreateOptions, Job, Outcome, Redundancy, RepairOptions, VerifyOptions, create_set,
    load_with_volumes, repair_set, verify_set,
};

// Create archive.par2 and its recovery volumes, with 10% redundancy.
let options = CreateOptions {
    redundancy: Redundancy::Percent(10),
    ..CreateOptions::default()
};
let job = Job::new(); // to follow or cancel the work from another thread
create_set(Path::new("archive.par2"), &[PathBuf::from("data.bin")], &options, &job)?;

// Later: verify, and repair if needed.
let loaded = load_with_volumes("archive.par2", &job)?;
let set = loaded.primary_set().ok_or("no recovery set")?;
let options = VerifyOptions { base_dir: ".".into(), ..Default::default() };
let report = verify_set(set, &options, &job)?;
if report.outcome() == Outcome::RepairPossible {
    repair_set(&loaded, set, &report, &RepairOptions::default(), &job)?;
}
```

A complete example: [`examples/roundtrip.rs`](https://github.com/luismiguelopes/oxipar/blob/main/crates/oxipar-core/examples/roundtrip.rs).

## Features

- `simd` (default): picks an AVX2 build of the encoder kernel at run time on
  x86-64, and a NEON kernel on Apple silicon. This is the only `unsafe` code in the
  crate (two calls in one module).
  Without it the crate is built with `forbid(unsafe_code)`.

## Minimum Rust version

1.87.

## License

oxipar-core is free software, available under either the
[MIT license](https://github.com/luismiguelopes/oxipar/blob/main/LICENSE-MIT) or the
[Apache License 2.0](https://github.com/luismiguelopes/oxipar/blob/main/LICENSE-APACHE), whichever you prefer.

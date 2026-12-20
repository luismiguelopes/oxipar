//! Feeds arbitrary bytes to the packet scanner and set loader.
//!
//! Run with: `cargo +nightly fuzz run parse_packets`

#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use oxipar_core::SetLoader;

fuzz_target!(|data: &[u8]| {
    let mut loader = SetLoader::new();
    // In-memory reads cannot fail, and damaged data must never cause an error.
    if loader.add_reader("fuzz", Cursor::new(data)).is_err() {
        panic!("loader returned an error on in-memory data");
    }
    let result = loader.finish();
    let info = &result.sources[0];
    assert!(info.skipped_bytes <= data.len() as u64);
});

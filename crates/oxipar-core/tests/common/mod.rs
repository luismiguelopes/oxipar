//! Shared helpers for the integration tests.

#![allow(dead_code)]

use std::io::Cursor;
use std::path::PathBuf;

use oxipar_core::{LoadResult, SetLoader};

/// Path of a file under `tests/fixtures/` at the workspace root.
pub fn fixture(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
}

/// Reads a fixture file into memory.
pub fn fixture_bytes(rel: &str) -> Vec<u8> {
    std::fs::read(fixture(rel)).unwrap_or_else(|e| panic!("reading fixture {rel}: {e}"))
}

/// Loads in-memory buffers as separate sources.
pub fn load_buffers(buffers: &[(&str, Vec<u8>)]) -> LoadResult {
    let mut loader = SetLoader::new();
    for (name, data) in buffers {
        loader
            .add_reader(*name, Cursor::new(data.clone()))
            .expect("in-memory reads cannot fail");
    }
    loader.finish()
}

/// Loads one in-memory buffer.
pub fn load_one(data: Vec<u8>) -> LoadResult {
    load_buffers(&[("mem", data)])
}

/// Byte offsets of every packet magic in `data`.
pub fn magic_offsets(data: &[u8]) -> Vec<usize> {
    data.windows(8)
        .enumerate()
        .filter(|(_, w)| *w == b"PAR2\0PKT")
        .map(|(i, _)| i)
        .collect()
}

/// The index file and both recovery volumes of the `basic` fixture.
pub const BASIC_FILES: [&str; 3] = [
    "basic/basic.par2",
    "basic/basic.vol0+1.par2",
    "basic/basic.vol1+1.par2",
];

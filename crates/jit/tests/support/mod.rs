//! Shared by `jit`'s golden tests (`mod support;`).

use std::path::PathBuf;

/// `tests/goldens/<arch>`, the system assembler's encodings the emitter and disassembler
/// tests compare against.
///
/// The package directory is read from the environment `cargo test` runs the test in, not
/// compiled in: Cargo does not recompile a test when its target directory is copied to another
/// checkout (`tools/remote.py` clones, kache), and the compiled-in path would read the old
/// checkout's goldens. A test binary started by hand, without Cargo, falls back to it.
pub fn goldens(arch: &str) -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("tests/goldens")
        .join(arch)
}

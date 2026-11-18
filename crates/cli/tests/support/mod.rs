//! Shared by `cli`'s integration tests (`mod support;`).

use std::path::PathBuf;

/// The `x2` executable of this build.
///
/// Read from the environment `cargo test` runs the test in, not compiled in: Cargo does not
/// recompile a test when its target directory is copied to another checkout (`tools/remote.py`
/// clones, kache), and the compiled-in path would run the old checkout's binary. A test binary
/// started by hand, without Cargo, falls back to the compiled-in path.
pub fn x2() -> PathBuf {
    std::env::var_os("CARGO_BIN_EXE_x2")
        .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_x2")), PathBuf::from)
}

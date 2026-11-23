//! Shared by `isa`'s golden tests (`mod support;`).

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

/// Concatenated machine code from the system-assembler oracle, in stable file order.
#[allow(
    dead_code,
    reason = "not all test binaries read both architecture corpora"
)]
pub fn corpus(isa: &str) -> Vec<u8> {
    let dir = goldens(isa);
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    let mut code = Vec::new();
    for path in paths {
        for line in std::fs::read_to_string(path).unwrap().lines() {
            if let Some((_, hex)) = line.split_once(" => ") {
                if isa == "arm64" {
                    code.extend(u32::from_str_radix(hex, 16).unwrap().to_le_bytes());
                } else {
                    code.extend(
                        hex.split_whitespace()
                            .map(|b| u8::from_str_radix(b, 16).unwrap()),
                    );
                }
            }
        }
    }
    code
}

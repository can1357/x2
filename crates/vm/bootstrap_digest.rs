//! The digest of a standard library's importlib bootstrap sources (ADR 0176).
//!
//! `vm`'s build script compiles `importlib/_bootstrap.py` and `_bootstrap_external.py` of the
//! pinned standard library into the binary and records their digest (`X2_BOOTSTRAP_DIGEST`);
//! `cargo x dist` writes the digest of its copied standard library into an installation's
//! landmark. The binary runs the compiled bootstrap in an installation whose landmark records
//! its own digest. Both include this file, so they hash alike.

use std::io;
use std::path::Path;

/// The bootstrap modules, below the standard library's `importlib/`.
pub const BOOTSTRAP_MODULES: [&str; 2] = ["_bootstrap", "_bootstrap_external"];

/// FNV-1a (64-bit) over each [`BOOTSTRAP_MODULES`] name and its source bytes in `stdlib`, each
/// followed by a zero byte, as 16 lowercase hex digits.
pub fn bootstrap_digest(stdlib: &Path) -> io::Result<String> {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let absorb = |hash: u64, bytes: &[u8]| {
        bytes
            .iter()
            .fold(hash, |hash, &byte| {
                (hash ^ u64::from(byte)).wrapping_mul(PRIME)
            })
            .wrapping_mul(PRIME)
    };
    let mut hash = 0xcbf2_9ce4_8422_2325;
    for name in BOOTSTRAP_MODULES {
        let source = std::fs::read(stdlib.join("importlib").join(format!("{name}.py")))?;
        hash = absorb(hash, name.as_bytes());
        hash = absorb(hash, &source);
    }
    Ok(format!("{hash:016x}"))
}

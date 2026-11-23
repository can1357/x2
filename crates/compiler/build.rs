//! Hashes the sources that decide the bytecode this crate emits into `X2_CODEGEN_HASH`, which
//! `cache::magic` folds in: any edit to the compiler, the front end, the instruction encoding or
//! the Unicode tables the lexer uses changes the magic, so cached bytecode of an older compiler
//! is never reused (ADR 0033). Builds that differ only elsewhere share cache entries.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// The crates (relative to this one) whose `src` trees feed the hash.
const SOURCES: [&str; 4] = ["src", "../frontend/src", "../abi/src", "../unicode/src"];

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo supplies it"));
    let mut files = Vec::new();
    for tree in SOURCES {
        // Relative, as Cargo resolves it against this package: an absolute path would stop
        // matching once the target directory is copied to another checkout, and rerun.
        println!("cargo:rerun-if-changed={tree}");
        collect(&manifest.join(tree), &mut files);
    }
    files.sort();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for file in &files {
        let relative = file.strip_prefix(&manifest).unwrap_or(file);
        let name = relative.to_string_lossy().into_owned();
        let contents = fs::read(file).expect("read a compiler source file");
        let parts: [&[u8]; 4] = [name.as_bytes(), b"\0", contents.as_slice(), b"\0"];
        for bytes in parts {
            for &byte in bytes {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    println!("cargo:rustc-env=X2_CODEGEN_HASH={hash:016x}");
}

/// Every Rust source and binary table (`.rs`, `.bin`) under `directory`, recursively: test
/// fixtures and editor files do not change the emitted bytecode, nor does the CPython
/// bytecode back end (`src/cpython`, ADR 0181), whose output x2 never runs.
fn collect(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if !path.ends_with("src/cpython") {
                collect(&path, files);
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension == "rs" || extension == "bin")
        {
            files.push(path);
        }
    }
}

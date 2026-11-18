//! Link arguments that export the C API from the `x2` executable (`capi/README.md`).
//!
//! `dlopen`ed extensions resolve `Py*` symbols in the executable (`-undefined dynamic_lookup`
//! on macOS, no `-lpython` on Linux).  The symbols are `#[no_mangle]` items of `crates/capi`;
//! `-Zexport-executable-symbols` (set in `.cargo/config.toml`) keeps them external through fat
//! LTO, and the generated lists `capi/exports.darwin` / `capi/exports.dynlist` (from
//! `capi/tools/exports.py`) restrict the dynamic symbol table to exactly the C API.  An empty
//! list (no C API symbols yet) adds no flag.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let root = manifest
        .parent()
        .and_then(|crates| crates.parent())
        .expect("crates/cli sits two levels below the workspace root")
        .to_path_buf();
    // A position-dependent executable on Linux, as the oracle's build is: a PIE resolves its
    // ~40,000 relative relocations at every start, reading 1 MB of `.rela.dyn` and dirtying
    // all 0.8 MB of `.data.rel.ro`, which every process then carries in its resident set.
    // (`-no-pie` follows rustc's `-pie`; the compiler driver honours the last of the two.)
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "linux") {
        println!("cargo:rustc-link-arg-bins=-no-pie");
    }
    // The list names symbols of `crates/capi`: it applies only while this crate links it.
    let manifest_text = fs::read_to_string(manifest.join("Cargo.toml")).unwrap_or_default();
    println!("cargo:rerun-if-changed=Cargo.toml");
    if !manifest_text
        .lines()
        .any(|line| line.trim_start().starts_with("capi"))
    {
        return;
    }
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let list = match os.as_str() {
        "macos" => "capi/exports.darwin",
        "linux" => "capi/exports.dynlist",
        _ => return,
    };
    // Relative paths, so a target directory copied to another checkout neither reruns this
    // script nor links against the old checkout's list: Cargo resolves `rerun-if-changed`
    // against this package, and rustc, so the linker, runs in the workspace root.
    println!("cargo:rerun-if-changed=../../{list}");
    let has_symbols = fs::read_to_string(root.join(list)).is_ok_and(|text| {
        text.lines()
            .any(|line| line.trim_start().starts_with(['_', 'P']))
    });
    if !has_symbols {
        return;
    }
    if os == "macos" {
        println!("cargo:rustc-link-arg-bins=-Wl,-exported_symbols_list,{list}");
    } else {
        println!("cargo:rustc-link-arg-bins=-Wl,--dynamic-list={list}");
    }
}

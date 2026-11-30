//! Link arguments that export the C API and Node-API from the `x2` executable
//! (`capi/README.md`).
//!
//! `dlopen`ed extensions resolve `Py*` symbols, and Node-API addons `napi_*`/`node_api_*`/
//! `uv_*` symbols, in the executable (`-undefined dynamic_lookup` on macOS, no `-lpython` or
//! `-lnode` on Linux). The symbols are `#[no_mangle]` items of `crates/capi` and
//! `crates/napi` (and libuv's, which `crates/napi` links); `-Zexport-executable-symbols` keeps
//! them external through fat LTO, and the generated lists `capi/exports.*` (from
//! `capi/tools/exports.py`) and `napi/exports.*` (from `napi/tools/exports.py`), merged here,
//! restrict the dynamic symbol table to exactly those. Empty lists add no flag.
//!
//! Start-up link layout (ADR 0212): on macOS, libSystem imports bind to the sub-libraries that
//! define them (`build/libsystem.rs`, `X2_LIBSYSTEM_BINDING`), and the functions start-up runs
//! come first in the text section (`build/startup_order.rs`, `startup-order/<target>.txt`).

#[path = "build/libsystem.rs"]
mod libsystem;
#[path = "build/startup_order.rs"]
mod startup_order;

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
    if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos") {
        libsystem::configure();
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    startup_order::configure(&manifest, &out);
    // The lists name symbols of `crates/capi` and `crates/napi`: each applies only while this
    // crate links that crate.
    let manifest_text = fs::read_to_string(manifest.join("Cargo.toml")).unwrap_or_default();
    println!("cargo:rerun-if-changed=Cargo.toml");
    let links = |name: &str| manifest_text.lines().any(|line| line.trim_start().starts_with(name));
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let suffix = match os.as_str() {
        "macos" => "exports.darwin",
        "linux" => "exports.dynlist",
        _ => return,
    };
    let mut symbols = Vec::new();
    for library in ["capi", "napi"] {
        if !links(library) {
            continue;
        }
        let list = format!("{library}/{suffix}");
        // Relative paths, so a target directory copied to another checkout neither reruns
        // this script nor reads the old checkout's list: Cargo resolves `rerun-if-changed`
        // against this package.
        println!("cargo:rerun-if-changed=../../{list}");
        let text = fs::read_to_string(root.join(&list)).unwrap_or_default();
        symbols.extend(
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && *line != "{" && *line != "};")
                .map(|line| line.trim_end_matches(';').to_owned()),
        );
    }
    if symbols.is_empty() {
        return;
    }
    // One merged list: ld64 takes a single `-exported_symbols_list`.
    let merged = out.join(suffix);
    let text = if os == "macos" {
        symbols.iter().map(|symbol| format!("{symbol}\n")).collect::<String>()
    } else {
        format!("{{\n{}}};\n", symbols.iter().map(|symbol| format!("  {symbol};\n")).collect::<String>())
    };
    fs::write(&merged, text).expect("write the merged export list");
    let merged = merged.display();
    if os == "macos" {
        println!("cargo:rustc-link-arg-bins=-Wl,-exported_symbols_list,{merged}");
        // libm arrives from several crates' link lines; ld64 and mold both say so on each link.
        println!("cargo:rustc-link-arg-bins=-Wl,-no_warn_duplicate_libraries");
    } else {
        println!("cargo:rustc-link-arg-bins=-Wl,--dynamic-list={merged}");
    }
}

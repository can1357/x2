//! Export link arguments under test (variant chosen by SPIKE_EXPORT: none, dynamic, list).

fn main() {
    println!("cargo:rerun-if-env-changed=SPIKE_EXPORT");
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let mode = std::env::var("SPIKE_EXPORT").unwrap_or_else(|_| "none".to_owned());
    let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    match (mode.as_str(), macos) {
        ("dynamic", true) => println!("cargo:rustc-link-arg-bins=-Wl,-export_dynamic"),
        ("dynamic", false) => println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic"),
        ("list", true) => {
            println!("cargo:rustc-link-arg-bins=-Wl,-exported_symbols_list,{dir}/../exports.darwin");
        }
        ("list", false) => {
            println!("cargo:rustc-link-arg-bins=-Wl,--dynamic-list={dir}/../exports.dynlist");
        }
        _ => {}
    }
}

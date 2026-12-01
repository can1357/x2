//! Start-up code first and contiguous in `x2`'s text (ADR 0212).
//!
//! `startup-order/<target>.txt` lists the functions a start-up run executes, then those a
//! process's first trace compiles add, in first-entry order (`tools/startup_order/generate.py`).
//! Given to the linker (`-order_file` for ld64 and
//! mold's Mach-O linker, `--symbol-ordering-file` for LLD), it packs them into ≈140 16 KiB pages
//! instead of the ≈430 (Python) and ≈520 (JavaScript) pages they are spread over otherwise; every
//! first touch of a code page is a page fault (≈0.8 µs on macOS).
//!
//! Names the binary no longer defines are ignored by the linker, so a stale list places fewer
//! functions and never fails a link. GNU ld and mold on Linux take no symbol order: there the
//! list applies only when the linker driver reports LLD.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

/// Prints the link arguments that order start-up functions, when a list exists for the target.
pub fn configure(manifest: &Path, out: &Path) {
    let target = env::var("TARGET").expect("cargo sets TARGET");
    let relative = format!("startup-order/{target}.txt");
    println!("cargo:rerun-if-changed={relative}");
    let Ok(text) = fs::read_to_string(manifest.join(&relative)) else {
        return;
    };
    let names = symbol_names(&text);
    if names.is_empty() {
        return;
    }
    let list = out.join("startup.order");
    fs::write(&list, names).expect("write the start-up order list");
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => println!("cargo:rustc-link-arg-bins=-Wl,-order_file,{}", list.display()),
        Ok("linux") if linker_is_lld() => {
            println!("cargo:rustc-link-arg-bins=-Wl,--symbol-ordering-file={}", list.display());
            println!("cargo:rustc-link-arg-bins=-Wl,--no-warn-symbol-ordering");
        }
        _ => {}
    }
}

/// The list's symbol names, one per line, without comments and blank lines.
fn symbol_names(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .flat_map(|line| [line, "\n"])
        .collect()
}

/// Whether the linker rustc runs for the target is LLD: the driver (`RUSTC_LINKER`, a
/// `-Clinker=` flag, else `cc`) with the flags that choose its linker, asked `-Wl,--version`.
fn linker_is_lld() -> bool {
    println!("cargo:rerun-if-env-changed=RUSTC_LINKER");
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let (driver, chooser) = linker_flags(flags.split('\x1f'));
    let driver = env::var("RUSTC_LINKER").ok().or(driver).unwrap_or_else(|| "cc".to_owned());
    Command::new(driver)
        .args(chooser)
        .arg("-Wl,--version")
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("LLD"))
}

/// Prefixes of the link arguments that pick the linker a compiler driver runs.
const LINKER_CHOICE: [&str; 3] = ["-fuse-ld=", "--ld-path=", "-B"];

/// From rustc flags: the `-Clinker=` driver and the [`LINKER_CHOICE`] link arguments.
fn linker_flags<'a>(flags: impl Iterator<Item = &'a str>) -> (Option<String>, Vec<String>) {
    let chooses = |argument: &&str| LINKER_CHOICE.iter().any(|prefix| argument.starts_with(prefix));
    let mut driver = None;
    let mut chooser = Vec::new();
    let mut codegen_next = false;
    for flag in flags {
        let option = if codegen_next {
            codegen_next = false;
            flag
        } else if flag == "-C" {
            codegen_next = true;
            continue;
        } else if let Some(option) = flag.strip_prefix("-C") {
            option
        } else {
            continue;
        };
        if let Some(linker) = option.strip_prefix("linker=") {
            driver = Some(linker.to_owned());
        } else if let Some(argument) = option.strip_prefix("link-arg=") {
            if chooses(&argument) {
                chooser.push(argument.to_owned());
            }
        } else if let Some(arguments) = option.strip_prefix("link-args=") {
            chooser.extend(arguments.split_whitespace().filter(chooses).map(str::to_owned));
        }
    }
    (driver, chooser)
}

#[cfg(test)]
mod tests {
    use super::{linker_flags, symbol_names};

    #[test]
    fn symbol_names_drop_comments_and_blank_lines() {
        assert_eq!(symbol_names("# header\n_main\n\n  _start  \n"), "_main\n_start\n");
    }

    #[test]
    fn linker_flags_find_the_driver_and_the_linker_choice() {
        let flags = [
            "-Zshare-generics=y",
            "-C",
            "link-arg=-fuse-ld=lld",
            "-Clinker=clang",
            "-Clink-args=-Wl,-O1 -B/opt/mold",
            "-Clink-arg=-Wl,--as-needed",
        ];
        assert_eq!(
            linker_flags(flags.into_iter()),
            (Some("clang".to_owned()), vec!["-fuse-ld=lld".to_owned(), "-B/opt/mold".to_owned()])
        );
    }
}

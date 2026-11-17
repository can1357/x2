//! Finds libzstd for `_zstd` (ADR 0086), the one system library of the native modules that
//! is not part of every platform's base system.
//!
//! The library directory comes from `X2_ZSTD_LIB_DIR`, else `pkg-config --variable=libdir
//! libzstd` when building for the host, else the Homebrew prefixes on macOS. On macOS the
//! static `libzstd.a` is preferred, so the executable does not depend on the package manager's
//! prefix, and the library must contain the target architecture (`lipo -archs`). With a
//! usable libzstd the build links it and sets `cfg(x2_zstd)`; without one `_zstd` is left out,
//! as CPython leaves it out when configure finds no libzstd.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(x2_zstd)");
    println!("cargo:rerun-if-env-changed=X2_ZSTD_LIB_DIR");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    if let Some((directory, kind)) = find_zstd() {
        println!("cargo:rustc-link-search=native={}", directory.display());
        println!("cargo:rustc-link-lib={kind}=zstd");
        println!("cargo:rustc-cfg=x2_zstd");
    }
}

/// The directory holding a usable libzstd and how to link it (`static` or `dylib`).
fn find_zstd() -> Option<(PathBuf, &'static str)> {
    let macos = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos");
    let mut candidates: Vec<PathBuf> = Vec::new();
    candidates.extend(env::var_os("X2_ZSTD_LIB_DIR").map(PathBuf::from));
    candidates.extend(pkg_config_libdir());
    if macos {
        candidates.push(PathBuf::from("/opt/homebrew/opt/zstd/lib"));
        candidates.push(PathBuf::from("/usr/local/opt/zstd/lib"));
    }
    for directory in candidates {
        let choices = if macos {
            [("libzstd.a", "static"), ("libzstd.dylib", "dylib")]
        } else {
            [("libzstd.so", "dylib"), ("libzstd.a", "static")]
        };
        for (file, kind) in choices {
            let path = directory.join(file);
            if path.is_file() && (!macos || has_target_architecture(&path)) {
                println!("cargo:rerun-if-changed={}", path.display());
                return Some((directory, kind));
            }
        }
    }
    None
}

/// `pkg-config`'s libzstd directory, only when building for the host.
fn pkg_config_libdir() -> Option<PathBuf> {
    if env::var("HOST").ok()? != env::var("TARGET").ok()? {
        return None;
    }
    let output = Command::new("pkg-config")
        .args(["--variable=libdir", "libzstd"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| PathBuf::from(text))
}

/// Whether the Mach-O library at `path` contains code for the target architecture.
fn has_target_architecture(path: &Path) -> bool {
    let architecture = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        _ => return false,
    };
    Command::new("lipo")
        .arg("-archs")
        .arg(path)
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .any(|name| name == architecture)
        })
}

//! Finds libzstd for `_zstd` (ADR 0086), the one system library of the native modules that
//! is not part of every platform's base system.
//!
//! The library directory comes from `X2_ZSTD_LIB_DIR`, else `pkg-config --variable=libdir
//! libzstd` when building for the host, else the Homebrew prefixes on macOS. On macOS the
//! static `libzstd.a` is preferred, so the executable does not depend on the package manager's
//! prefix, and the library must contain the target architecture (`lipo -archs`). With a
//! usable libzstd the build links it and sets `cfg(x2_zstd)`; without one `_zstd` is left out,
//! as CPython leaves it out when configure finds no libzstd.
//!
//! On Linux `_dbm` needs an `ndbm` library, which glibc lacks: Berkeley DB's (`libdb.so` or
//! `libdb-<version>.so` in the system library directories), the one CPython's builds there use.
//! With it the build sets `cfg(x2_ndbm_bdb)` and `X2_NDBM_LIBRARY`, the library's run-time
//! name, which `_dbm` opens on import (`stdlib/system_library.rs`: CPython loads it only with
//! its `_dbm` extension module, so start-up does not pay for it); without it `_dbm` is left
//! out. Likewise `_uuid` opens util-linux's `libuuid` there (`cfg(x2_uuid)`,
//! `X2_UUID_LIBRARY`); macOS has both libraries in libSystem.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rustc-check-cfg=cfg(x2_zstd)");
    println!("cargo:rustc-check-cfg=cfg(x2_ndbm_bdb)");
    println!("cargo:rustc-check-cfg=cfg(x2_uuid)");
    for cfg in [
        "x2_dlopen_z",
        "x2_dlopen_bz2",
        "x2_dlopen_lzma",
        "x2_dlopen_zstd",
    ] {
        println!("cargo:rustc-check-cfg=cfg({cfg})");
    }
    // The compression libraries are opened by their modules on first use on Linux
    // (`stdlib/system_library.rs`); `#[link]` links them where this finds none.
    for (stem, cfg, variable) in [
        ("db", "x2_ndbm_bdb", "X2_NDBM_LIBRARY"),
        ("uuid", "x2_uuid", "X2_UUID_LIBRARY"),
        ("z", "x2_dlopen_z", "X2_LIBZ_LIBRARY"),
        ("bz2", "x2_dlopen_bz2", "X2_LIBBZ2_LIBRARY"),
        ("lzma", "x2_dlopen_lzma", "X2_LIBLZMA_LIBRARY"),
    ] {
        if let Some(name) = find_linux_library(stem).and_then(|path| runtime_name(&path)) {
            println!("cargo:rustc-env={variable}={name}");
            println!("cargo:rustc-cfg={cfg}");
        }
    }
    println!("cargo:rerun-if-env-changed=X2_ZSTD_LIB_DIR");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    if let Some((directory, kind)) = find_zstd() {
        let linux = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "linux");
        if let Some(name) =
            runtime_name(&directory.join("libzstd.so")).filter(|_| linux && kind == "dylib")
        {
            println!("cargo:rustc-env=X2_LIBZSTD_LIBRARY={name}");
            println!("cargo:rustc-cfg=x2_dlopen_zstd");
        } else {
            println!("cargo:rustc-link-search=native={}", directory.display());
            println!("cargo:rustc-link-lib={kind}=zstd");
        }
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

/// The name `dlopen` finds the library at `path` by: the file it resolves to, with only the
/// major version after `.so` (`libuuid.so` → `libuuid.so.1.3.0` → `libuuid.so.1`, the soname;
/// `libdb-5.3.so` stays).
fn runtime_name(path: &Path) -> Option<String> {
    let real = std::fs::canonicalize(path).ok()?;
    let name = real.file_name()?.to_str()?;
    Some(match name.split_once(".so.") {
        Some((base, version)) => format!("{base}.so.{}", version.split('.').next()?),
        None => name.to_owned(),
    })
}

/// The shared library `lib<stem>.so`, else the newest `lib<stem>-<version>.so`, of the system
/// library directories, when building for a Linux host.
fn find_linux_library(stem: &str) -> Option<PathBuf> {
    if env::var("CARGO_CFG_TARGET_OS").ok()? != "linux"
        || env::var("HOST").ok()? != env::var("TARGET").ok()?
    {
        return None;
    }
    let multiarch = format!(
        "/usr/lib/{}-linux-gnu",
        env::var("CARGO_CFG_TARGET_ARCH").ok()?
    );
    for directory in ["/usr/lib64", multiarch.as_str(), "/usr/lib"] {
        let directory = Path::new(directory);
        let plain = directory.join(format!("lib{stem}.so"));
        if plain.is_file() {
            return Some(plain);
        }
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        let prefix = format!("lib{stem}-");
        // `libdb-5.3.so`: the newest version present.
        let newest = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let version = name.strip_prefix(prefix.as_str())?.strip_suffix(".so")?;
                let parts = version
                    .split('.')
                    .map(|part| part.parse::<u32>().ok())
                    .collect::<Option<Vec<_>>>()?;
                Some((parts, name))
            })
            .max();
        if let Some((_, name)) = newest {
            return Some(directory.join(name));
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

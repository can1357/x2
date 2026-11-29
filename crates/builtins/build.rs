//! Finds optional native codecs: libzstd for `_zstd` (ADR 0086) and libdeflate for Bun's
//! one-shot gzip and DEFLATE APIs.
//!
//! The library directory comes from `X2_ZSTD_LIB_DIR`, else `pkg-config --variable=libdir
//! libzstd` when building for the host, else the Homebrew prefixes on macOS. On macOS the
//! static `libzstd.a` is preferred, so the executable does not depend on the package manager's
//! prefix, and the library must contain the target architecture (`lipo -archs`). With a
//! usable libzstd the build links it and sets `cfg(x2_zstd)`; without one `_zstd` is left out,
//! as CPython leaves it out when configure finds no libzstd.
//! `X2_LIBDEFLATE_LIB_DIR` likewise overrides discovery for libdeflate.
//!
//! On Linux `_dbm` needs an `ndbm` library, which glibc lacks: Berkeley DB's (`libdb.so` or
//! `libdb-<version>.so` in the system library directories), the one CPython's builds there use.
//! With it the build sets `cfg(x2_ndbm_bdb)` and `X2_NDBM_LIBRARY`, the library's run-time
//! name, which `_dbm` opens on import (`stdlib/system_library.rs`: CPython loads it only with
//! its `_dbm` extension module, so start-up does not pay for it); without it `_dbm` is left
//! out. Likewise `_uuid` opens util-linux's `libuuid` there (`cfg(x2_uuid)`,
//! `X2_UUID_LIBRARY`); macOS has both libraries in libSystem.
//! `_sqlite3` also opens the discovered system library on Linux; macOS keeps linking
//! the system SQLite in its dyld shared cache.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Generates verified bytecode for the Python layer of the three subinterpreter modules.
fn build_interp_glue() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo supplies OUT_DIR"));
    for name in ["_interpreters", "_interpchannels", "_interpqueues"] {
        let path = Path::new("src/stdlib/interp_glue").join(format!("{name}.py"));
        println!("cargo:rerun-if-changed={}", path.display());
        let source = std::fs::read(&path).unwrap_or_else(|error| panic!("{name}: {error}"));
        let filename = format!("<frozen {name}>");
        let text = frontend::lex::decode_with_options(
            &source,
            frontend::lex::DecodeOptions {
                source: frontend::lex::SourceKind::Unicode,
                ..frontend::lex::DecodeOptions::default()
            },
        )
        .unwrap_or_else(|error| panic!("{filename}: {error}"));
        // These literals must compile at every legal int_max_str_digits setting.
        let (unit, warnings) = frontend::with_int_max_str_digits(640, || {
            compiler::compile_source(
                &text,
                frontend::ast::Mode::Module,
                &filename,
                compiler::Options::default(),
            )
        });
        let unit = unit.unwrap_or_else(|error| panic!("{filename}: {error}"));
        assert!(warnings.is_empty(), "{filename}: {warnings:?}");
        assert!(
            frontend::parse::take_named_escape().is_none(),
            "{filename}: named Unicode escapes require a run-time import"
        );
        let bytes = compiler::cache::encode_embedded(&unit).unwrap_or_else(|error| panic!("{filename}: {error}"));
        std::fs::write(out.join(format!("{name}.x2c")), bytes)
            .unwrap_or_else(|error| panic!("{filename}: {error}"));
    }
}

fn main() {
    // SQLite's ABI soname is independent of the release number in the real filename.
    const SQLITE_SONAME: &str = "libsqlite3.so.0";

    println!("cargo:rustc-check-cfg=cfg(x2_zstd)");
    println!("cargo:rustc-check-cfg=cfg(x2_libdeflate)");
    println!("cargo:rustc-check-cfg=cfg(x2_ndbm_bdb)");
    println!("cargo:rustc-check-cfg=cfg(x2_uuid)");
    for cfg in [
        "x2_dlopen_z",
        "x2_dlopen_bz2",
        "x2_dlopen_lzma",
        "x2_dlopen_sqlite3",
        "x2_dlopen_zstd",
        "x2_dlopen_libdeflate",
    ] {
        println!("cargo:rustc-check-cfg=cfg({cfg})");
    }
    // Browser builds use Emscripten libc and its zlib port, never host libraries.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("emscripten") {
        return;
    }
    build_interp_glue();
    // The compression libraries and SQLite open on first use on Linux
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
    if linux_library_directories().is_some_and(|directories| {
        directories
            .iter()
            .any(|directory| directory.join(SQLITE_SONAME).is_file())
    }) {
        println!("cargo:rustc-env=X2_LIBSQLITE3_LIBRARY={SQLITE_SONAME}");
        println!("cargo:rustc-cfg=x2_dlopen_sqlite3");
    }
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    link_codec("zstd", "x2_zstd", "X2_ZSTD_LIB_DIR", "X2_LIBZSTD_LIBRARY", "libzstd.so.1");
    link_codec("deflate", "x2_libdeflate", "X2_LIBDEFLATE_LIB_DIR", "X2_LIBDEFLATE_LIBRARY", "libdeflate.so.0");
}

/// Discovers the host library; Linux shared libraries are opened on first use.
fn link_codec(stem: &str, cfg: &str, override_dir: &str, runtime_var: &str, soname: &str) {
    println!("cargo:rerun-if-env-changed={override_dir}");
    let Some((path, kind)) = find_codec(stem, override_dir, soname) else { return };
    let linux = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    if let Some(name) = runtime_name(&path).filter(|_| linux && kind == "dylib") {
        let dlopen = cfg.replacen("x2_", "x2_dlopen_", 1);
        println!("cargo:rustc-env={runtime_var}={name}");
        println!("cargo:rustc-cfg={dlopen}");
    } else {
        let directory = path.parent().expect("library directory");
        println!("cargo:rustc-link-search=native={}", directory.display());
        println!("cargo:rustc-link-lib={kind}={stem}");
    }
    println!("cargo:rustc-cfg={cfg}");
}

/// The directory holding an optional compression library and how to link it.
fn find_codec(stem: &str, override_dir: &str, soname: &str) -> Option<(PathBuf, &'static str)> {
    let macos = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos");
    let library = format!("lib{stem}");
    let mut candidates: Vec<PathBuf> = Vec::new();
    candidates.extend(env::var_os(override_dir).map(PathBuf::from));
    candidates.extend(pkg_config_libdir(&library));
    if macos {
        let formula = if stem == "zstd" { stem } else { &library };
        candidates.push(PathBuf::from(format!("/opt/homebrew/opt/{formula}/lib")));
        candidates.push(PathBuf::from(format!("/usr/local/opt/{formula}/lib")));
    } else if let Some(directories) = linux_library_directories() {
        candidates.extend(directories);
    }
    let archive = format!("{library}.a");
    let dylib = format!("{library}.dylib");
    let shared = format!("{library}.so");
    let macos_choices = [(archive.as_str(), "static"), (dylib.as_str(), "dylib")];
    let other_choices = [(shared.as_str(), "dylib"), (soname, "dylib"), (archive.as_str(), "static")];
    let choices = if macos { &macos_choices[..] } else { &other_choices[..] };
    for directory in candidates {
        for &(file, kind) in choices {
            let path = directory.join(file);
            if path.is_file() && (!macos || has_target_architecture(&path)) {
                println!("cargo:rerun-if-changed={}", path.display());
                return Some((path, kind));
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

/// System library search directories when building for a Linux host.
fn linux_library_directories() -> Option<[PathBuf; 3]> {
    if env::var("CARGO_CFG_TARGET_OS").ok()? != "linux"
        || env::var("HOST").ok()? != env::var("TARGET").ok()?
    {
        return None;
    }
    let multiarch = format!(
        "/usr/lib/{}-linux-gnu",
        env::var("CARGO_CFG_TARGET_ARCH").ok()?
    );
    Some(["/usr/lib64".into(), multiarch.into(), "/usr/lib".into()])
}

/// The shared library `lib<stem>.so`, else the newest `lib<stem>-<version>.so`, of the system
/// library directories, when building for a Linux host.
fn find_linux_library(stem: &str) -> Option<PathBuf> {
    for directory in linux_library_directories()? {
        let plain = directory.join(format!("lib{stem}.so"));
        if plain.is_file() {
            return Some(plain);
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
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

/// `pkg-config`'s library directory, only when building for the host.
fn pkg_config_libdir(library: &str) -> Option<PathBuf> {
    if env::var("HOST").ok()? != env::var("TARGET").ok()? {
        return None;
    }
    let output = Command::new("pkg-config")
        .args(["--variable=libdir", library])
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

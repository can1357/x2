//! Locate the pinned CPython stdlib, compile its importlib bootstrap and record its digest
//! (`bootstrap_digest.rs`), the self-hosted TypeScript library (`build_tslib.rs`), the
//! vendored C stdlib modules (`build_cext.rs`), and link the system libbrotli for
//! `internal:brotli` and libcrypto for `internal:openssl` (ADR 0189).
//!
//! libbrotli's directory comes from `X2_BROTLI_LIB_DIR`, else `pkg-config --variable=libdir
//! libbrotlienc` when building for the host, else the Homebrew prefixes on macOS, where the
//! static archives are preferred and must contain the target architecture (`lipo -archs`).
//! With a usable library the build links `brotlienc`, `brotlidec` and `brotlicommon` and sets
//! `cfg(x2_brotli)`; without one `internal:brotli` raises on use, as `_zstd` is left out
//! without libzstd.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod bootstrap_digest;
mod build_cext;
#[path = "../cli/build/libsystem.rs"]
#[allow(dead_code, reason = "`configure` is the cli crate's; this crate links the C modules with `direct_stubs`")]
mod libsystem;
mod build_tslib;

/// The workspace root relative to this package. `rerun-if-changed` paths are printed relative
/// (Cargo resolves them against the package), so a target directory copied to another checkout
/// stays fresh: an absolute one stops matching there and reruns the script.
const ROOT: &str = "../..";

fn main() {
    let manifest =
        env::var_os("CARGO_MANIFEST_DIR").expect("Cargo supplies its manifest directory");
    let pin_file = Path::new(&manifest).join(ROOT).join("corpus/ORACLE");
    println!("cargo:rerun-if-changed={ROOT}/corpus/ORACLE");
    println!("cargo:rerun-if-env-changed=UV_PYTHON_INSTALL_DIR");
    // No `rerun-if-env-changed=PATH`: shells differ in it (fnm adds a per-shell directory), and
    // each difference reran this script and recompiled `vm` and everything above it. `PATH` only
    // picks the `uv` that locates the stdlib, and the stdlib files read below are tracked by path.
    let pin = std::fs::read_to_string(&pin_file).expect("read corpus/ORACLE");
    let pin = pin.trim();
    let parts: Vec<_> = pin.split('.').collect();
    assert!(
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())),
        "corpus/ORACLE must contain a CPython version such as 3.15.2"
    );
    let found = Command::new("uv")
        .args(["python", "find", pin])
        .output()
        .expect("uv is required to locate corpus/ORACLE; install the pin with uv python install");
    assert!(
        found.status.success(),
        "uv python find {pin} failed: {}",
        String::from_utf8_lossy(&found.stderr)
    );
    let executable = String::from_utf8(found.stdout).expect("oracle executable path is UTF-8");
    let located = Command::new(executable.trim()).args([
        "-I", "-c",
        "import sys, sysconfig; assert sys.implementation.name == 'cpython' and '.'.join(map(str, sys.version_info[:3])) == sys.argv[1], 'interpreter differs from corpus/ORACLE'; print(sysconfig.get_path('stdlib'))",
        pin,
    ]).output().expect("run pinned CPython to locate its stdlib");
    assert!(
        located.status.success(),
        "pinned CPython stdlib lookup failed: {}",
        String::from_utf8_lossy(&located.stderr)
    );
    let directory = String::from_utf8(located.stdout).expect("oracle stdlib path is UTF-8");
    let directory = directory.trim();
    assert!(
        !directory.is_empty(),
        "pinned CPython returned an empty stdlib directory"
    );
    let emscripten = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("emscripten");
    let runtime_stdlib = if emscripten {
        "/lib/python3.15"
    } else {
        directory
    };
    println!("cargo:rustc-env=X2_BUILD_STDLIB={runtime_stdlib}");
    let root = Path::new(&manifest).join(ROOT);
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo supplies OUT_DIR"));
    if matches!(env::var("CARGO_CFG_TARGET_OS").as_deref(), Ok("macos" | "linux")) {
        println!("cargo:rerun-if-changed=standalone_stdlib.py");
        let packed = Command::new(executable.trim()).args(["-I", "standalone_stdlib.py", directory])
            .arg(&out).output().expect("pack standalone JS runtime library");
        assert!(packed.status.success(), "standalone library: {}", String::from_utf8_lossy(&packed.stderr));
        let info = String::from_utf8(packed.stdout).expect("standalone library info");
        let (size, digest) = info.trim().split_once(' ').expect("size and digest");
        println!("cargo:rustc-env=X2_STANDALONE_LIB_SIZE={size}");
        println!("cargo:rustc-env=X2_STANDALONE_LIB_ID={digest}");
    }
    build_frozen_bootstrap(Path::new(directory), &out);
    build_startup_modules(Path::new(directory), &out);
    if emscripten {
        // Starting a command imports linecache. Compiling this bundled module inside a
        // browser worker otherwise consumes the engine's much smaller Wasm call stack.
        build_frozen(
            &root.join("lib/linecache.py"),
            "<frozen linecache>",
            &out.join("linecache.x2c"),
        );
    }
    let digest = bootstrap_digest::bootstrap_digest(Path::new(directory))
        .unwrap_or_else(|error| panic!("digest of the importlib bootstrap: {error}"));
    println!("cargo:rustc-env=X2_BOOTSTRAP_DIGEST={digest}");
    println!("cargo:rerun-if-changed={ROOT}/lib/ts");
    build_tslib::build(&root, &out).unwrap_or_else(|error| panic!("TypeScript library: {error}"));
    let family = env::var("CARGO_CFG_TARGET_FAMILY").expect("Cargo supplies the target family");
    if !family.split(',').any(|family| family == "wasm") {
        build_cext::build(&root);
    }
    link_brotli();
    link_openssl();
    // MD4C is built from the vendored C source, not a host-installed parser.
    let markdown = Path::new("vendor/md4c");
    println!("cargo:rerun-if-changed={}", markdown.display());
    cc::Build::new()
        .file(markdown.join("md4c.c"))
        .file(markdown.join("entity.c"))
        .file(markdown.join("x2_markdown.c"))
        .warnings(false)
        .compile("x2_markdown");
}

/// Links libbrotli when a usable copy exists, setting `cfg(x2_brotli)`.
fn link_brotli() {
    println!("cargo:rustc-check-cfg=cfg(x2_brotli)");
    println!("cargo:rerun-if-env-changed=X2_BROTLI_LIB_DIR");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        return;
    }
    let Some((directory, kind)) = find_brotli() else {
        return;
    };
    println!("cargo:rustc-link-search=native={}", directory.display());
    for library in ["brotlienc", "brotlidec", "brotlicommon"] {
        println!("cargo:rustc-link-lib={kind}={library}");
    }
    println!("cargo:rustc-cfg=x2_brotli");
}

/// Sets `cfg(x2_openssl)` when a usable OpenSSL exists, for `internal:openssl` (Web Crypto's
/// AES and RSA, node:crypto's ciphers). With OpenSSL's static archives (macOS), libcrypto is
/// linked into the binary, whose fixups dyld applies only to the pages a program touches. With
/// the shared libcrypto, x2 does not link it: `cfg(x2_openssl_dlopen)` makes
/// `crate::openssl_image` load it on first use (`X2_OPENSSL_IMAGE`, its path as the loader
/// reported it), the same copy the C `_ssl` module links (ADR 0225). The probe is
/// [`build_cext::find_openssl`]'s.
fn link_openssl() {
    println!("cargo:rustc-check-cfg=cfg(x2_openssl)");
    println!("cargo:rustc-check-cfg=cfg(x2_openssl_dlopen)");
    println!("cargo:rerun-if-env-changed=X2_OPENSSL_DIR");
    println!("cargo:rerun-if-env-changed=OPENSSL_DIR");
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo supplies OUT_DIR"));
    let work = out.join("openssl");
    fs::create_dir_all(&work).expect("create $OUT_DIR/openssl");
    let Some(flags) = build_cext::openssl_flags(&work) else {
        return;
    };
    let static_crypto = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") &&
        flags.ldflags.iter().filter_map(|flag| flag.strip_prefix("-L"))
            .map(|dir| Path::new(dir).join("libcrypto.a"))
            .any(|path| path.is_file() && has_target_architecture(&path));
    if static_crypto {
        for flag in &flags.ldflags {
            if let Some(directory) = flag.strip_prefix("-L") {
                println!("cargo:rustc-link-search=native={directory}");
            }
        }
        println!("cargo:rustc-link-lib=static=crypto");
    } else if let Some(path) = build_cext::libcrypto_path(&work, &flags) {
        println!("cargo:rustc-env=X2_OPENSSL_IMAGE={path}");
        println!("cargo:rustc-cfg=x2_openssl_dlopen");
    } else {
        println!("cargo:warning=internal:openssl disabled: cannot locate the shared libcrypto");
        return;
    }
    println!("cargo:rustc-cfg=x2_openssl");
}

/// The directory holding usable libbrotli libraries and how to link them (`static` or `dylib`).
fn find_brotli() -> Option<(PathBuf, &'static str)> {
    let macos = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos");
    let mut candidates: Vec<PathBuf> = Vec::new();
    candidates.extend(env::var_os("X2_BROTLI_LIB_DIR").map(PathBuf::from));
    candidates.extend(brotli_pkg_config_libdir());
    if macos {
        candidates.push(PathBuf::from("/opt/homebrew/opt/brotli/lib"));
        candidates.push(PathBuf::from("/usr/local/opt/brotli/lib"));
    }
    let kinds: [(&str, &str); 2] = if macos { [("a", "static"), ("dylib", "dylib")] } else { [("so", "dylib"), ("a", "static")] };
    for directory in candidates {
        for (extension, kind) in kinds {
            let paths: Vec<PathBuf> = ["brotlienc", "brotlidec", "brotlicommon"]
                .iter()
                .map(|library| directory.join(format!("lib{library}.{extension}")))
                .collect();
            if paths.iter().all(|path| path.is_file() && (!macos || has_target_architecture(path))) {
                for path in &paths {
                    println!("cargo:rerun-if-changed={}", path.display());
                }
                return Some((directory, kind));
            }
        }
    }
    None
}

/// `pkg-config`'s libbrotlienc directory, only when building for the host.
fn brotli_pkg_config_libdir() -> Option<PathBuf> {
    if env::var("HOST").ok()? != env::var("TARGET").ok()? {
        return None;
    }
    let output = Command::new("pkg-config").args(["--variable=libdir", "libbrotlienc"]).output().ok()?;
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
    Command::new("lipo").arg("-archs").arg(path).output().is_ok_and(|output| {
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).split_whitespace().any(|name| name == architecture)
    })
}

/// Compiles the pinned importlib bootstrap to verified, target-independent code cache blobs.
fn build_frozen_bootstrap(stdlib: &Path, out: &Path) {
    for name in bootstrap_digest::BOOTSTRAP_MODULES {
        let path = stdlib.join("importlib").join(format!("{name}.py"));
        build_frozen(
            &path,
            &format!("<frozen importlib.{name}>"),
            &out.join(format!("{name}.x2c")),
        );
    }
}

/// The import graph of `site` is executed normally, including the user's .pth files and
/// customization hooks. Ship verified default-option bytecode for its pinned stdlib inputs.
fn build_startup_modules(stdlib: &Path, out: &Path) {
    use std::fmt::Write as _;
    let mut table = String::from("match filename {\n");
    for name in ["site", "os", "_sitebuiltins", "_collections_abc", "abc", "stat", "genericpath", "ntpath", "posixpath"] {
        let source = stdlib.join(format!("{name}.py"));
        let stem = format!("startup-{name}");
        let original = build_frozen(&source, &format!("<frozen {name}>"), &out.join(format!("{stem}.x2c")));
        // Embed the exact input too. A relocated or edited installation must never execute
        // different source merely because its size and timestamp happen to match.
        fs::write(out.join(format!("{stem}.py")), original).expect("write startup source");
        writeln!(table,
            "\"<frozen {name}>\" => Some((include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{stem}.py\")).as_slice(), include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{stem}.x2c\")).as_slice())),"
        ).unwrap();
    }
    table.push_str("_ => None,\n}");
    fs::write(out.join("startup-images.rs"), table).expect("write startup image table");
}

fn build_frozen(path: &Path, filename: &str, output: &Path) -> Vec<u8> {
    println!("cargo:rerun-if-changed={}", path.display());
    let source = std::fs::read(path).unwrap_or_else(|error| panic!("{filename}: {error}"));
    let text = frontend::lex::decode_with_options(
        &source,
        frontend::lex::DecodeOptions {
            source: frontend::lex::SourceKind::Unicode,
            ..frontend::lex::DecodeOptions::default()
        },
    )
    .unwrap_or_else(|error| panic!("{filename}: {error}"));
    let (unit, warnings) = frontend::with_int_max_str_digits(640, || {
        compiler::compile_source(
            &text,
            frontend::ast::Mode::Module,
            filename,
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
    std::fs::write(output, bytes).unwrap_or_else(|error| panic!("{filename}: {error}"));
    source
}

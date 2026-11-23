//! Locate the pinned CPython stdlib, compile its importlib bootstrap and record its digest
//! (`bootstrap_digest.rs`), the self-hosted TypeScript library (`build_tslib.rs`), and the
//! vendored C stdlib modules (`build_cext.rs`).
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

mod bootstrap_digest;
mod build_cext;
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
    println!("cargo:rerun-if-env-changed=PATH");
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
    println!("cargo:rustc-env=X2_BUILD_STDLIB={directory}");
    build_frozen_bootstrap(Path::new(directory));
    let digest = bootstrap_digest::bootstrap_digest(Path::new(directory))
        .unwrap_or_else(|error| panic!("digest of the importlib bootstrap: {error}"));
    println!("cargo:rustc-env=X2_BOOTSTRAP_DIGEST={digest}");
    let root = Path::new(&manifest).join(ROOT);
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo supplies OUT_DIR"));
    println!("cargo:rerun-if-changed={ROOT}/lib/ts");
    build_tslib::build(&root, &out).unwrap_or_else(|error| panic!("TypeScript library: {error}"));
    build_cext::build(&root);
}

/// Compiles the pinned importlib bootstrap to verified, target-independent code cache blobs.
fn build_frozen_bootstrap(stdlib: &Path) {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo supplies OUT_DIR"));
    for name in bootstrap_digest::BOOTSTRAP_MODULES {
        let path = stdlib.join("importlib").join(format!("{name}.py"));
        println!("cargo:rerun-if-changed={}", path.display());
        let filename = format!("<frozen importlib.{name}>");
        let source = std::fs::read(&path).unwrap_or_else(|error| panic!("{filename}: {error}"));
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
        let bytes = compiler::cache::encode(&unit);
        compiler::cache::decode(&bytes).unwrap_or_else(|error| panic!("{filename}: {error}"));
        std::fs::write(out.join(format!("{name}.x2c")), bytes)
            .unwrap_or_else(|error| panic!("{filename}: {error}"));
    }
}

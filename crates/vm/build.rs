//! Resolve the repository's pinned CPython stdlib without embedding a workstation path, and
//! build the vendored C stdlib modules (`build_cext.rs`).
use std::env;
use std::path::Path;
use std::process::Command;

mod build_cext;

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
    build_cext::build(&Path::new(&manifest).join(ROOT));
}

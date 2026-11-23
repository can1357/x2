//! `bun:ffi` against Bun 1.4.4: each script in `data/bun_ffi/` runs over a C fixture built
//! with the system compiler, in the interpreter, the baseline tier and the tracing JIT, and
//! must print exactly the `.out` recorded from `bun` (`close.out`, where Bun crashes, is
//! x2's). The scripts cover argument and result conversions of every type, the errors,
//! the shapes of the exported objects, `JSCallback` (threadsafe included), raw memory,
//! `cc()` (which throws, x2 compiling no C), hot loops that compiled code runs through the
//! typed entries, and `close()`.
#![cfg(unix)]

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

const SCRIPTS: [&str; 8] = ["convert", "errors", "shapes", "callbacks", "memory", "hot", "close", "abi"];

/// The tiers every script runs in.
const TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--jit-hotloop=4"],
];

/// A fresh directory, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bun_ffi")
}

/// Builds `fixture.c` and `abi-fixture.c` (Bun's `ffi-abi-fixture.c`) into a shared library
/// in `dir`.
fn build_fixture(dir: &Path) -> PathBuf {
    let suffix = if cfg!(target_os = "macos") { "dylib" } else { "so" };
    let library = dir.join(format!("libfixture.{suffix}"));
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-O1", "-pthread", "-o"])
        .arg(&library)
        .arg(data().join("fixture.c"))
        .arg(data().join("abi-fixture.c"))
        .status()
        .expect("run the system C compiler");
    assert!(status.success(), "building the FFI fixture failed");
    library
}

#[test]
fn bun_ffi_matches_bun() {
    let dir = std::env::temp_dir().join(format!("x2_bun_ffi_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    let library = build_fixture(&scratch.0);
    let mut failures = Vec::new();
    for script in SCRIPTS {
        let path = data().join(format!("{script}.js"));
        let expected = std::fs::read_to_string(data().join(format!("{script}.out"))).expect("read the expected output");
        for flags in TIERS {
            let output = Command::new(support::x2())
                .args(flags)
                .arg(&path)
                .current_dir(&scratch.0)
                .env("FFI_FIXTURE", &library)
                .env("TMPDIR", &scratch.0)
                .env("PYTHONHASHSEED", "0")
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .output()
                .expect("run x2");
            let stdout = String::from_utf8_lossy(&output.stdout);
            if !output.status.success() || stdout != expected {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let difference = stdout
                    .lines()
                    .zip(expected.lines())
                    .enumerate()
                    .find(|(_, (got, want))| got != want)
                    .map_or_else(
                        || format!("{} lines, expected {}", stdout.lines().count(), expected.lines().count()),
                        |(line, (got, want))| format!("line {}:\n  got:  {got}\n  want: {want}", line + 1),
                    );
                failures.push(format!("{script}.js {flags:?} ({:?}): {difference}\nstderr:\n{stderr}", output.status));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

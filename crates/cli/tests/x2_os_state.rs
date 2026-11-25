//! `os.execv` in a legacy subinterpreter with `_x2.private_os_state` (ADR 0208): the new
//! image starts in the interpreter's private working directory with its private environment;
//! a failing `execv` raises as before and leaves the process's working directory alone.

#![cfg(all(unix, not(target_os = "emscripten")))]

mod support;

use std::process::Command;

const SCRIPT: &str = r#"
import _interpreters
import os
import sys

root = sys.argv[1]
before = os.getcwd()
interp = _interpreters.create("legacy")
setup = f"""
import _x2, os
_x2.private_os_state(cwd={root!r}, environ={{"X": "private-x", "PATH": "/usr/bin:/bin"}})
"""
assert _interpreters.exec(interp, setup) is None
failure = _interpreters.exec(interp, "os.execv('missing-program', ['missing-program'])")
assert failure is not None and failure.type.__name__ == "FileNotFoundError", failure
assert os.getcwd() == before
sys.stdout.flush()
_interpreters.exec(interp, "os.execv('/bin/sh', ['sh', '-c', 'pwd; echo $X'])")
raise SystemExit("execv returned")
"#;

#[test]
fn execv_in_a_subinterpreter_uses_its_private_cwd_and_environment() {
    let root = std::env::temp_dir().join(format!("x2-os-state-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("make the private directory");
    let root = root.canonicalize().expect("canonical private directory");
    let output = Command::new(support::x2())
        .args(["-c", SCRIPT])
        .arg(&root)
        .env("X", "process-x")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_dir(&root);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = format!("{}\nprivate-x\n", root.display());
    assert!(
        output.status.success() && stdout == expected,
        "x2 failed ({:?})\n--- stdout\n{stdout}\n--- stderr\n{stderr}",
        output.status
    );
}

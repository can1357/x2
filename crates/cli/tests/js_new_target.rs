//! `new.target` through `new`, `super(…)`, `Reflect.construct`, bound functions, arrows and
//! direct `eval` (`undefined` in class field initializers), and classes extending plain
//! functions, in every execution tier. The expected output is what Bun 1.4.4 prints for
//! `data/new_target/new_target.js` (`new_target.bun.out`).

mod support;

use std::path::Path;
use std::process::Command;

/// Runs the fixture with `flags` and checks its output against Bun's.
fn check(flags: &[&str]) {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/new_target");
    let expected = std::fs::read_to_string(data.join("new_target.bun.out")).expect("read the Bun output");
    let output = Command::new(support::x2())
        .args(flags)
        .arg(data.join("new_target.js"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{flags:?} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}", output.status);
    assert_eq!(stdout, expected, "{flags:?}\nstderr:\n{stderr}");
}

/// The interpreter alone: constructs offer the target, plain calls read `undefined`.
#[test]
fn new_target_in_the_interpreter() {
    check(&["--jit=off", "--baseline=off"]);
}

/// With the baseline tier and traces: hot constructs and plain calls of a function that
/// reads `new.target` keep their answers.
#[test]
fn new_target_with_the_jit() {
    check(&[]);
}

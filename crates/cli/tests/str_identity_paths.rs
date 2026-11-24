//! `str` results that may be the receiver or a shared object: case conversions, `expandtabs`
//! and `translate` that change nothing, `"%s" % s`, `BUILD_STR` (f-strings, JS template
//! literals) with one non-empty part, and the decimal strings of small ints. The programs'
//! values are compared with CPython 3.15 (`tests/data/str_identity_paths.out`) and node
//! (`tests/data/str_identity_paths_js.out`) under every tier, with trace exits inside their
//! hot loops; x2's own identity contract is checked separately.

use std::process::Command;

/// The path of `tests/data/NAME`.
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// Runs x2 with `flags` on `program`: its stdout.
fn run(flags: &[&str], program: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(program)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The tier combinations a program's output is checked under.
const TIERS: [&[&str]; 4] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--baseline=off"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=on", "--jit-hotloop=3"],
];

/// `program` prints `expected` under every tier combination.
fn same_everywhere(program: &str, expected: &str) {
    for flags in TIERS {
        assert_eq!(run(flags, program), expected, "under {flags:?}");
    }
}

#[test]
fn python_str_no_op_paths_match_cpython() {
    same_everywhere(
        data!("str_identity_paths.py"),
        include_str!("data/str_identity_paths.out"),
    );
}

#[test]
fn javascript_templates_and_number_strings_match_node() {
    same_everywhere(
        data!("str_identity_paths.js"),
        include_str!("data/str_identity_paths_js.out"),
    );
}

/// x2-specific (Python leaves str identity to the implementation): an exact receiver that
/// nothing changes is returned itself, a subclass instance gives a distinct exact str, one
/// non-empty part of `"%s" %` or an f-string is that part, and `str(i)` of 0 to 1023 is one
/// shared str. Interpreter only: compiled code may build an equal str instead.
#[test]
fn interpreter_returns_receivers_and_shared_small_int_strs() {
    assert_eq!(
        run(&["--jit=off", "--baseline=off"], data!("str_identity_x2.py")),
        include_str!("data/str_identity_x2.out")
    );
}

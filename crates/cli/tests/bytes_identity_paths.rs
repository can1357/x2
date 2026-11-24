//! `bytes` operations on both sides of their no-op boundaries (`strip` and its variants,
//! `replace`, `removeprefix`/`removesuffix`, the justifications and `zfill`, `expandtabs`,
//! `translate`, the case maps, full slices, concatenation with an empty side): values and
//! result types for exact `bytes`, `bytearray` and subclass receivers with `bytes`,
//! `bytearray`, subclass and `memoryview` arguments are CPython 3.15's under every tier
//! (`tests/data/bytes_identity_paths.out`, recorded with
//! `python3.15 tests/data/bytes_identity_paths.py`).
//!
//! Separately, x2's own identity choice: a no-op on an exact `bytes` returns the receiver
//! itself, never for a `bytearray` or a subclass instance. Identity is implementation-defined,
//! so `tests/data/bytes_identity_x2.out` is x2's expectation, not CPython's output.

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

/// `program` prints `expected` under every tier combination; a mismatch names its first line.
fn same_everywhere(program: &str, expected: &str) {
    for flags in TIERS {
        let stdout = run(flags, program);
        if stdout == expected {
            continue;
        }
        let got: Vec<&str> = stdout.lines().collect();
        let want: Vec<&str> = expected.lines().collect();
        let line = (0..got.len().max(want.len()))
            .find(|&i| got.get(i) != want.get(i))
            .unwrap_or(got.len());
        panic!(
            "{program} under {flags:?} differs at line {}:\n   got: {:?}\nwanted: {:?}",
            line + 1,
            got.get(line),
            want.get(line)
        );
    }
}

#[test]
fn no_op_boundaries_match_cpython_in_every_tier() {
    same_everywhere(
        data!("bytes_identity_paths.py"),
        include_str!("data/bytes_identity_paths.out"),
    );
}

/// x2-specific: `op(x) is x` for the no-ops on an exact `bytes` and never for a `bytearray`
/// or a subclass instance, on every pass of a hot loop; a `bytes` sum with an empty side is
/// the other operand when that one is an exact `bytes`, also as `x[i:j] + s` (which the JIT
/// fuses into one `bytes_slice_add` call).
#[test]
fn exact_bytes_no_ops_return_the_receiver_in_every_tier() {
    same_everywhere(
        data!("bytes_identity_x2.py"),
        include_str!("data/bytes_identity_x2.out"),
    );
}

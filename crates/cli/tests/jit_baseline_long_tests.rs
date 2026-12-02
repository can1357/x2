//! A baseline body longer than `tbz`'s ±32 KiB must still compile, and its long-form test
//! branches must reach the same slow paths as the interpreter.

#![cfg(target_arch = "aarch64")]

use std::process::Command;

fn run(baseline: &str) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=off", &format!("--baseline={baseline}"), "--jit-dump=trace"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/jit_baseline_long_tests.js"))
        .output()
        .expect("run x2");
    let log = String::from_utf8(output.stderr).expect("stderr");
    assert!(output.status.success(), "{log}");
    (String::from_utf8(output.stdout).expect("stdout"), log)
}

#[test]
fn bodies_beyond_test_branch_range_compile_and_take_slow_paths() {
    let (out, log) = run("on");
    let (expected, _) = run("off");
    assert_eq!(out, expected, "{log}");
    let line = log
        .lines()
        .find(|line| line.starts_with("[baseline] compile anonymous:"))
        .unwrap_or_else(|| panic!("the long body was not compiled:\n{log}"));
    let hot: usize = line
        .split_once(" bytes (")
        .and_then(|(_, rest)| rest.split_once(" hot)"))
        .and_then(|(hot, _)| hot.parse().ok())
        .unwrap_or_else(|| panic!("no hot size in {line}"));
    assert!(hot > 32 * 1024, "the hot section fits `tbz`'s range, so the long form is untested: {line}");
    assert!(log.contains("[baseline] entered anonymous:"), "{log}");
}

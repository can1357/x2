//! Native JS entry row delivery and the iterator protocol when a guard misses.
use std::process::Command;

fn fixture(flags: &[&str], file: &str, args: &[&str], expected: &str) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(file))
        .args(args)
        .output().expect("run entry-pair fixture");
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{flags:?}: {stdout}\n{stderr}");
    assert!(stdout.lines().any(|s| s == expected), "{stdout}");
    format!("{stdout}\n{stderr}")
}

#[test]
fn direct_and_generic_entry_rows() {
    let run = |flags: &[&str]| fixture(flags, "js_entry_pair.js", &[], "entry pairs ok");
    let stats = run(&["--jit=off", "--baseline=off", "--cache-stats"]);
    if cfg!(debug_assertions) {
        assert!(stats.lines().any(|line| line.contains("op=ITER_NEXT_NATIVE variant=js_entry_pair ")
            && line.rsplit_once("taken=").is_some_and(|(_, n)| n.parse::<u64>().is_ok_and(|n| n > 0))),
            "entry row shortcut never taken: {stats}");
    }
    run(&["--jit=off", "--baseline=off", "--driver=match", "--step-reenter"]);
    run(&["--jit=off", "--baseline=off", "--no-quicken"]);
}

#[test]
fn forged_hints_and_allocation_observers_take_canonical_path() {
    for mode in ["forged", "observe"] {
        let stats = fixture(&["--jit=off", "--baseline=off", "--cache-stats"],
            "js_entry_pair_hint.py", &[mode], "guarded entry pairs ok");
        assert!(!stats.lines().any(|s| s.contains("op=ITER_NEXT_NATIVE variant=js_entry_pair ")
            && s.rsplit_once("taken=").is_some_and(|(_, n)| n.parse::<u64>().is_ok_and(|n| n > 0))),
            "unexpected entry-pair shortcut under {mode}: {stats}");
    }
}

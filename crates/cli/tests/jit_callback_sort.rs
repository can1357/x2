//! Compare the two stable sort drivers' observable comparison schedule and writeback,
//! including deopts and callbacks which reenter JS. Check installed code, not just output.

mod support;

use std::process::Command;

fn run(flags: &[&str], script_args: &[&str]) -> String {
    let output = Command::new(support::x2())
        .args(flags)
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/jit_callback_sort.js"))
        .args(script_args)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run sort regression");
    assert!(output.status.success(), "x2 {flags:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("UTF-8 listing and script output")
}

#[test]
fn mutations_and_exits_preserve_the_native_comparison_schedule() {
    let oracle = run(&["--jit=off", "--baseline=off"], &[]);
    assert!(oracle.ends_with("sort ok\n"));
    for flags in [
        &["--jit=on", "--baseline=on", "--jit-hotloop=4"][..],
        &["--jit=on", "--baseline=off", "--jit-hotloop=4", "--deopt-stress", "--gc-verify"],
    ] {
        assert_eq!(run(flags, &[]), oracle, "comparison calls/hash under {flags:?}");
    }
}

#[test]
fn a_natural_run_trace_contains_the_guest_comparators_key_read() {
    let listing = run(&["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=asm"], &["trace"]);
    assert!(listing.ends_with("sort ok\n"));
    let inlined = listing.split("=== ").any(|block| {
        let title = block.lines().next().unwrap_or_default();
        title.starts_with("trace ") && title.contains(" loop at ") && title.contains("nextRun")
            && block.contains("return row.rank;")
    });
    assert!(inlined, "no natural run with an inlined sortKey property read");
}

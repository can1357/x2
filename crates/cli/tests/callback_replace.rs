//! Replacement must enter ordinary bytecode without changing the public builtin protocol.

mod support;

use std::process::Command;

#[test]
fn functional_replacement_runs_in_the_kernel_without_replaying_callbacks() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/callback_replace.js");
    for (trace, flags) in [
        (false, &["--jit=off", "--baseline=off"][..]),
        (true, &["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=asm"][..]),
    ] {
        let output = Command::new(support::x2()).args(flags).arg(script).output().expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && stdout.lines().any(|line| line == "replace ok"),
            "replacement under {flags:?} failed: {stderr}\n{stdout}");
        if trace {
            for kernel in ["replaceLiteral", "replaceMatches"] {
                assert!(stdout.lines().any(|line| line.starts_with("=== trace ")
                    && line.contains(" loop at ") && line.contains(kernel)),
                    "no loop trace in {kernel}: {stderr}\n{stdout}");
            }
        }
    }
}

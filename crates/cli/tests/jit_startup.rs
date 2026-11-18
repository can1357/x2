//! Start-up code records no traces, with the default tiers and with the JIT alone: the hot
//! comprehension of `os._get_exports_list` (run while `site` imports `os`) stays interpreted,
//! while a hot loop of the main script is traced (docs/contracts/jit.md §10.5,
//! `JitEngine::set_recording_allowed`).

mod support;

use std::process::Command;

/// A hot loop in a function of the main script.
const SOURCE: &str = "\
def main():
    total = 0
    for i in range(5000):
        total += i * 3
    print(total)
main()
";

#[test]
fn start_up_loops_are_not_traced_but_the_script_is() {
    let path = std::env::temp_dir().join(format!("x2_jit_startup_{}.py", std::process::id()));
    std::fs::write(&path, SOURCE).expect("write the program");
    // The defaults (the JIT and the baseline tier on), then the JIT alone.
    for tiers in [&[][..], &["--jit=on", "--baseline=off"][..]] {
        let output = Command::new(support::x2())
            .args(tiers)
            .arg("--jit-dump=trace")
            .arg(&path)
            .env("PYTHONHASHSEED", "0")
            .output()
            .expect("run x2");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "x2 {tiers:?} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "37492500\n");
        assert!(
            stderr.contains("Loop at main pc"),
            "the script's loop is traced under {tiers:?}: {stderr}"
        );
        assert!(
            !stderr.contains("_get_exports_list"),
            "start-up code is not traced under {tiers:?}: {stderr}"
        );
    }
    let _ = std::fs::remove_file(&path);
}

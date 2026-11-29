//! Collections that run while an instruction's effects are partly visible keep every live
//! register (fuzz finding H): the recording table publishes the instruction before the
//! recorder may allocate, and a poll after a completed back edge publishes the jump target.
//! `--gc-verify` poisons the temporaries a collection clears, so in debug builds a read of a
//! wrongly cleared register traps instead of computing with `None`.

mod support;

use std::path::PathBuf;
use std::process::Command;

use vm::{Interpreter, VmConfig, program};

/// A module-level `enumerate` loop whose rows go straight into the `UNPACK` targets (the
/// fused `ITER_NEXT_NATIVE`), under collections at every allocation. The first row
/// specializes the site; subsequent rows cover the fused back edge and read both targets.
const ROWS: &str = r"
total = 0
out = ''
s = 'abcdefghijkl'
for k, ch in enumerate(reversed(s)):
    if k % 3 == 0:
        out += ch
    total += k
assert (total, out) == (66, 'lifc'), (total, out)
";

/// Fuzz finding H's replay (`tests/data/stale_pc_rows.py`, `siter4`): under exactly this
/// environment a collection lands on the poll after `enumerate(reversed(s))`'s fused row,
/// whose targets are temporaries moved into `k` and `ch` after the `UNPACK`.
#[test]
fn the_fuzz_replay_keeps_the_rows_targets() {
    let output = Command::new(support::x2())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", std::env::var_os("HOME").unwrap_or_default())
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONNOUSERSITE", "1")
        .args(["--gc-stress", "--gc-verify", "--jit=off", "--baseline=off"])
        // Cargo's value when the test runs: it does not recompile the test for a target
        // directory copied from another checkout, whose compiled-in path names that checkout.
        .arg(
            std::env::var_os("CARGO_MANIFEST_DIR")
                .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
                .join("tests/data/stale_pc_rows.py"),
        )
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{stderr}");
}

#[test]
fn a_poll_after_a_fused_row_keeps_the_rows_targets() {
    let path = std::env::temp_dir().join(format!("x2_stale_pc_rows_{}.py", std::process::id()));
    std::fs::write(&path, ROWS).expect("write the program");
    let config = VmConfig {
        gc_verify: true,
        hash_seed: Some(0),
        ..VmConfig::default()
    };
    for config in [
        config,
        VmConfig {
            hot_loop: 1,
            ..config
        },
        VmConfig {
            jit: true,
            jit_hotloop: 3,
            ..config
        },
    ] {
        let mut interp = Interpreter::new(config).expect("start the interpreter");
        let vm = interp.main_context_mut();
        builtins::install(vm).expect("install builtins");
        // Record at the hot poll, but never run compiled code in place of the fused opcode.
        assert_eq!(jit::install_without_backend(vm), config.jit);
        // Bootstrapping is not part of the regression; stress the module that exercises it.
        vm.rt.heap_mut().set_stress(gc::Stress::On);
        let status = program::run_file(vm, path.to_str().expect("UTF-8 test path"));
        assert_eq!(status, 0, "{config:?}");
    }
    let _ = std::fs::remove_file(&path);
}

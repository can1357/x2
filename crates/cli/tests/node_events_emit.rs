//! `EventEmitter.prototype.emit` at the bytecode level (ADR 0200, decision 6; `vm::emit`):
//! one and several listeners, 0..n arguments, `this`, listeners removed and added while an
//! array is walked (Node's copy-on-write), `once`, natives and async functions among the
//! listeners, a throwing listener (the emitting stack is popped: the array is mutated in
//! place afterwards), re-entrant and unbounded recursion through `emit`, `error` events,
//! receivers of every kind, `kCapture` with async and promise-returning listeners, and hot
//! loops whose traces exit inside the listener. Every expectation was checked with node v26.
//! The script runs in the interpreter (quickened, unquickened, step-reenter), with the
//! tracing JIT, with the baseline tier alone and under `--gc-stress`/`--gc-verify`.

mod support;

use std::path::PathBuf;
use std::process::Command;

const SCRIPT: &str = include_str!("data/node_events_emit.mjs");

/// A fresh directory holding the script, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn emit_runs_listeners_as_frames_in_every_tier() {
    let dir = std::env::temp_dir().join(format!("x2_node_events_emit_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    let script = scratch.0.join("emit.mjs");
    std::fs::write(&script, SCRIPT).expect("write the script");
    for (flags, quick) in [
        (&["--jit=off", "--baseline=off"][..], false),
        (&["--jit=off", "--baseline=off", "--no-quicken"][..], false),
        (&["--jit=off", "--baseline=off", "--step-reenter"][..], true),
        (&["--jit=on", "--baseline=on", "--jit-hotloop=4"][..], false),
        (&["--jit=on", "--baseline=off"][..], false),
        (&["--jit=off", "--baseline=always"][..], false),
        (&["--jit=off", "--baseline=off", "--gc-stress"][..], true),
        (&["--jit=on", "--jit-hotloop=4", "--gc-verify"][..], true),
    ] {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(&script)
            .args(quick.then_some("quick"))
            .current_dir(&scratch.0)
            .env("PYTHONHASHSEED", "0")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.lines().last() == Some("ok"),
            "x2 {flags:?} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }
}

//! Signals in the child of `fork`. The child shares the parent's libuv default loop record but
//! not its kernel state (a macOS kqueue is not inherited, and libuv wakes the loop through it),
//! so a signal handled in the child before the loop is remade made libuv abort the child.
//! `VmThread::after_fork_child` remakes the loop before the `after_in_child` hooks run, and the
//! signal handler sends no wake-up to a loop of another process.

mod support;

use std::process::Command;

/// Runs `script` under x2; returns its stdout after asserting success.
fn run(script: &str) -> String {
    let output = Command::new(support::x2())
        .arg("-c")
        .arg(script)
        .env_remove("X2_MP_START_METHOD")
        .env_remove("PYTHONPATH")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 failed: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A signal raised in the child's `after_in_child` hook, then two in its main code, run their
/// Python handlers in the child, which exits normally (not by `SIGABRT`); the parent's handler
/// never ran.
#[test]
fn a_forked_child_handles_signals_from_its_first_hook_on() {
    let script = r#"
import os, signal, sys
got = []
signal.signal(signal.SIGUSR1, lambda signum, frame: got.append(('handler', os.getpid() == child[0])))
child = [None]
def in_child():
    child[0] = os.getpid()
    os.kill(os.getpid(), signal.SIGUSR1)
os.register_at_fork(after_in_child=in_child)
pid = os.fork()
if pid == 0:
    os.kill(os.getpid(), signal.SIGUSR1)
    signal.raise_signal(signal.SIGUSR1)
    os._exit(0 if got == [('handler', True)] * 3 else 1)
status = os.waitpid(pid, 0)[1]
print(os.WIFSIGNALED(status) and os.WTERMSIG(status), os.waitstatus_to_exitcode(status), got)
"#;
    assert_eq!(run(script), "False 0 []\n");
}

//! A key appended to a namespace a trace loads entries from leaves the trace valid: the first
//! touch of a lazy JavaScript global (`performance`, `TextEncoder`) installs it into the
//! global object long after the program warmed up, and a Python module gains a global. The
//! traces that load the namespace's other entries depended on its whole key set and were
//! invalidated and recorded again (every trace of the marked lexer, at its first
//! `performance.now()`); they depend on the entries' layout now (docs/contracts/jit.md §16).

use std::path::PathBuf;
use std::process::Command;

/// A loop loading a script global (`K`), a global function (`mix`) and `Math`, warmed up,
/// then run once with its first `performance.now()` and `new TextEncoder()` inside it (an exit
/// to the interpreter, which resolves both), and warm again. Prints the total, whether the
/// loop was traced, whether the same loop traces remain, and the invalidations since.
const LAZY_JS: &str = "
const jit = require('x2:jit');
var K = 7;
function mix(x) { return (x * K + 3) & 1023; }
let probe = -1;
function work(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    s = (s + mix(i) + Math.max(i & 7, 3)) | 0;
    if (i === probe) s = (s + (performance.now() >= 0) + new TextEncoder().encode('ab').length) | 0;
  }
  return s;
}
function spin(rounds) {
  let total = 0;
  for (let r = 0; r < rounds; r++) total = (total + work(2000)) | 0;
  return total;
}
let total = spin(60);
const loops = () => jit.traces().filter((t) => t.kind === 'loop' && t.title.includes(' at work ')).map((t) => t.id).join();
const warm = loops();
const invalidated = jit.stats().invalidated;
jit.events();
probe = 1000;
total = (total + spin(1)) | 0;
probe = -1;
total = (total + spin(60)) | 0;
const dropped = jit.events().filter((e) => e.text.startsWith('invalidate trace')).length;
console.log(total, warm !== '', loops() === warm, jit.stats().invalidated - invalidated, dropped);
";

/// A loop loading a module global (`K`) and a module function (`mix`), warmed up, then the
/// module gains a global and the loop runs again.
const APPENDED_PY: &str = "
K = 7
def mix(x):
    return (x * K + 3) & 1023
def work(n):
    s = 0
    i = 0
    while i < n:
        s = (s + mix(i)) & 0xffffff
        i += 1
    return s
total = 0
for r in range(60):
    total += work(2000)
globals()['late_name'] = 1
for r in range(60):
    total += work(2000)
print(total)
";

/// A fresh directory for one test's files.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("x2_jit_global_appends_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the directory");
    dir
}

/// Standard output and standard error of `program`, saved as `file`, run with `args`.
fn run(file: &str, program: &str, args: &[&str]) -> (String, String) {
    let dir = scratch(file);
    let script = dir.join(file);
    std::fs::write(&script, program).expect("write the script");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(args)
        .arg(&script)
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 failed: {stderr}\n{stdout}");
    (stdout, stderr)
}

#[test]
fn javascript_lazy_globals_resolved_mid_run_keep_the_loop_trace() {
    let (off, _) = run("lazy.js", LAZY_JS, &["--jit=off"]);
    assert_eq!(off, "122813551 false true 0 0\n");
    let (on, _) = run("lazy.js", LAZY_JS, &["--jit=on"]);
    // Before: `122813551 true false 1 1` (the loop trace invalidated and recorded again).
    assert_eq!(on, "122813551 true true 0 0\n", "the loop trace survives the lazy globals");
}

#[test]
fn python_global_appended_mid_run_keeps_the_loop_trace() {
    let (off, _) = run("appended.py", APPENDED_PY, &["--jit=off"]);
    assert_eq!(off, "120778560\n");
    let (on, stderr) = run("appended.py", APPENDED_PY, &["--jit=on", "--jit-dump=trace"]);
    assert_eq!(on, off);
    assert!(stderr.contains("[jit] install trace"), "the loop is traced: {stderr}");
    assert!(
        !stderr.contains("[jit] invalidate trace"),
        "the appended global invalidates no trace: {stderr}"
    );
}

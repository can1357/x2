//! Exits that kept firing through the slow path (docs/contracts/jit.md §10.5 "Side traces",
//! "Exits back to the anchor and retirement"): each program reproduces one pattern of the
//! omp TUI's exit storms and bounds the exits its traces count (`Trace.exits()`), which grew
//! with the program's run before:
//!
//! - an accessor read from many callers (a reactive `computed`'s `() => node.read()`): the
//!   bare return link at its `RETURN` linked three callers and sent every other return through
//!   a slow exit;
//! - a loop root's side trace that recorded the loop's last pass (an array `push` that grew
//!   its array, then the loop ended): its guard on the loop condition failed back at the root's
//!   header at every other pass;
//! - an invalidated continuation trace still entered through its callee's return link: every
//!   entry left through its exit 0;
//! - a continuation trace whose first guard (a branch on the call's result) rejects half the
//!   arrivals: no side trace grew there.
//!
//! The programs run with `--baseline=off` (exits are hot after `hotexit` = 10) and set the
//! `ir_picos` knob high, so the short-run rule keeps these tiny traces: in an application they
//! run linked inside larger ones, where that rule does not see them.

use std::path::PathBuf;
use std::process::Command;

/// The traces' counted exits, the program's work and a sentinel, from the program's last line.
const REPORT: &str = "
function report(tag, calls) {
  let exits = 0;
  let shaped = false;
  for (const trace of jit.traces()) {
    if (!trace.title.includes(tag)) continue;
    for (const exit of trace.exits()) exits += exit.count;
    shaped = shaped || SHAPED(trace);
  }
  console.log(`${exits} ${calls} ${shaped}`);
}
";

/// An accessor `() => node.read()` per node, each read by a caller of its own; the callee is
/// kept out of line, so its return link lands in a continuation trace at the accessor's
/// `RETURN`, whose caller guard sees sixteen callers.
const MANY_CALLERS: &str = "
const jit = require('x2:jit');
jit.opt('ir_picos=1000000');
class Node {
  constructor(v) { this.v = v; }
  read() {
    let x = this.v | 0;
    x = (x * 3 + 1) | 0; x = (x ^ (x >>> 3)) | 0; x = (x * 5 + 7) | 0; x = (x ^ (x >>> 7)) | 0;
    return x & 1023;
  }
}
jit.noInline(Node.prototype.read);
function computed(v) {
  const node = new Node(v);
  const read = () => node.read();
  jit.noInline(read);
  return read;
}
const K = 16;
const accessors = [];
for (let k = 0; k < K; k++) accessors.push(computed(k));
const callers = [];
for (let k = 0; k < K; k++) {
  callers.push(new Function('a', `return function caller${k}(i) { return (a[${k}]() + i) & 1023; }`)(accessors));
}
function driver(n) {
  let s = 0;
  for (let i = 0; i < n; i++) for (let k = 0; k < K; k++) s += callers[k](i);
  return s;
}
const N = 20000;
console.log(driver(N));
const SHAPED = (trace) => trace.kind === 'stitch' && trace.title.includes('computed');
report('computed', N * K);
";

/// A loop pushing one item per line: one-line inputs (most of them) grow the empty array in
/// their only pass, so the side trace of the root's capacity guard records the loop ending.
const PUSH_LOOP: &str = "
const jit = require('x2:jit');
function starts(lines) {
  const lineStarts = [];
  let offset = 0;
  for (let index = 0; index < lines.length; index++) {
    lineStarts.push(offset);
    offset += lines[index].length;
  }
  return lineStarts;
}
const lines = [];
for (let i = 0; i < 16; i++) lines.push('x'.repeat(i % 7) + '\\n');
const sizes = [1, 1, 1, 7];
const R = 16000;
let total = 0;
for (let r = 0; r < R; r++) total += starts(lines.slice(0, sizes[r % sizes.length])).length;
console.log(total);
const SHAPED = (trace) => trace.kind === 'side';
report('starts', R);
";

/// `outer` continues after its out-of-line callee `inner` (whose return link enters that
/// continuation trace), which inlines `helper`; flushing `helper` invalidates it.
const INVALIDATED: &str = "
const jit = require('x2:jit');
jit.opt('ir_picos=1000000');
function helper(x) { return (x * 3 + 1) & 1023; }
function inner(x) {
  let y = x | 0;
  y = (y * 3 + 1) | 0; y = (y ^ (y >>> 3)) | 0; y = (y * 5 + 7) | 0; y = (y ^ (y >>> 7)) | 0;
  return y & 1023;
}
jit.noInline(inner);
function outer(i) { const r = inner(i); return helper(r) + i; }
function driver(n) { let s = 0; for (let i = 0; i < n; i++) s += outer(i); return s; }
const N = 20000;
console.log(driver(N));
const invalidated = jit.stats().invalidated;
jit.flush(helper);
const SHAPED = () => jit.stats().invalidated > invalidated;
console.log(driver(4 * N));
report('outer', 5 * N);
";

/// `step` branches on its out-of-line callee's result, which alternates irregularly.
const BRANCH: &str = "
const jit = require('x2:jit');
jit.opt('ir_picos=1000000');
function pred(i) {
  let y = i | 0;
  y = (y * 3 + 1) | 0; y = (y ^ (y >>> 3)) | 0; y = (y * 5 + 7) | 0; y = (y ^ (y >>> 7)) | 0;
  return ((y ^ i) & 1) === 0;
}
function step(i) {
  if (pred(i)) return (i * 3) & 1023;
  return (i + 7) & 1023;
}
jit.noInline(pred);
jit.noInline(step);
function driver(n) { let s = 0; for (let i = 0; i < n; i++) s += step(i); return s; }
const N = 60000;
console.log(driver(N));
const SHAPED = (trace) => trace.kind === 'stitch';
report('step', N);
";

/// A fresh directory for one test's files.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("x2_jit_exit_storms_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the directory");
    dir
}

/// Runs `program` (with [`REPORT`]) under `--jit=on --baseline=off`: its standard output
/// and its last line's counted exits, work and sentinel.
fn run(name: &str, program: &str) -> (String, u64, u64, bool) {
    let dir = scratch(name);
    let script = dir.join(format!("{name}.js"));
    std::fs::write(&script, format!("{REPORT}{program}")).expect("write the script");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=on", "--baseline=off"])
        .arg(&script)
        .output()
        .expect("run x2");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "x2 failed: {}\n{stdout}",
        String::from_utf8_lossy(&output.stderr)
    );
    let last = stdout.lines().last().expect("a report line");
    let mut fields = last.split(' ');
    let mut number = || fields.next().and_then(|field| field.parse::<u64>().ok()).expect("a count");
    let (exits, calls) = (number(), number());
    let shaped = last.ends_with("true");
    (stdout, exits, calls, shaped)
}

#[test]
fn returns_into_many_callers_leave_through_fast_exits() {
    let (stdout, exits, calls, shaped) = run("callers", MANY_CALLERS);
    assert!(stdout.starts_with("162685568\n"), "{stdout}");
    assert!(shaped, "a continuation trace at the accessor's RETURN: {stdout}");
    // Nine callers linked, the others through fast exit blocks once the return link is
    // retired: about a hundred slow exits while the side traces grow (77 % of the calls
    // before).
    assert!(exits * 20 < calls, "{exits} slow exits of {calls} calls");
}

#[test]
fn a_side_trace_back_at_its_loop_header_links_round() {
    let (stdout, exits, calls, shaped) = run("push", PUSH_LOOP);
    assert!(stdout.starts_with("40000\n"), "{stdout}");
    assert!(shaped, "the capacity guard grew a side trace: {stdout}");
    // Half of each seven-line call's passes left the side trace at the header (8 k exits).
    assert!(exits * 10 < calls, "{exits} slow exits of {calls} calls");
}

#[test]
fn links_into_an_invalidated_trace_leave_through_a_fast_exit() {
    let (stdout, exits, calls, shaped) = run("invalidated", INVALIDATED);
    assert!(stdout.starts_with("210214784\n3240883511\n"), "{stdout}");
    assert!(shaped, "flushing the helper invalidated a trace: {stdout}");
    // Every call after the flush left the invalidated continuation through its exit 0
    // (80 k exits) before.
    assert!(exits * 20 < calls, "{exits} slow exits of {calls} calls");
}

#[test]
fn a_continuation_whose_first_guard_fails_grows_a_side_trace() {
    let (stdout, exits, calls, shaped) = run("branch", BRANCH);
    assert!(stdout.starts_with("30611944\n"), "{stdout}");
    assert!(shaped, "a continuation trace after the predicate's call: {stdout}");
    // Half the arrivals took the other branch through a slow exit (28 k exits) before.
    assert!(exits * 20 < calls, "{exits} slow exits of {calls} calls");
}

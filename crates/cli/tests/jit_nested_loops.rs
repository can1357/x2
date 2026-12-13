//! Loops inside the callees of an outer loop's body (the marked lexer's `blockTokens` and
//! `lexToNested`; docs/contracts/jit.md §15):
//!
//! - a side trace that inlined a callee whose untraced loop it met (`isBlankNewline(next)`,
//!   which returns from its first pass on a text line) ended before the call or linked into
//!   the callee's entry trace, whose return left the rest of the caller's loop body to the
//!   interpreter: that recording is made once, before the loop's own recordings show it short;
//! - a side trace that starts inside inlined frames had no loop-frame call to end before, so a
//!   loop deeper inside a callee (`new CodeRuns(src)`) gave the whole side trace up.

use std::path::PathBuf;
use std::process::Command;

/// A line scan whose blank-line `while` calls a scan with a loop that returns from its first
/// pass. Prints the total and the trace entries (slow and fast) of the measured 1,000 runs:
/// each entry is a return from the interpreter.
const BLANK_SCAN: &str = "
const jit = require('x2:jit');
const lines = [];
for (let k = 0; k < 30; k++) lines.push('some text of a line\\n', '\\n');
function isBlank(line) {
  const len = line.length;
  if (len === 0 || line.charCodeAt(len - 1) !== 10) return false;
  if (len === 1) return true;
  for (let i = 0; i < len - 1; i++) {
    const c = line.charCodeAt(i);
    if (c === 32 || c === 9) continue;
    if (c >= 33 && c <= 126) return false;
    return /^\\s*\\n$/.test(line);
  }
  return true;
}
function scan(lines) {
  let n = 0;
  let i = 0;
  const out = [];
  while (i < lines.length) {
    const line = lines[i];
    for (let j = 0; j < line.length; j++) n += line.charCodeAt(j) & 1;
    i++;
    if (isBlank(lines[i] ?? 'x')) {
      let raw = '';
      while (i < lines.length && isBlank(lines[i])) raw += lines[i++];
      if (out.length > 0) out[out.length - 1] += raw.length;
      out.push(raw.length);
      n += raw.length;
    }
  }
  return n + out.length;
}
let n = 0;
for (let r = 0; r < 3000; r++) n += scan(lines);
const entries = () => { let e = jit.stats().entries; for (const t of jit.traces()) e += t.info().fastEntries; return e; };
const before = entries();
for (let r = 0; r < 1000; r++) n += scan(lines);
console.log(n, entries() - before);
";

/// A character loop whose rare path (a backtick) calls a method that builds an index of the
/// source's backtick runs, with loops, on first use: the side trace of that path starts
/// inside the inlined `token`.
const LAZY_INDEX: &str = "
class Runs {
  constructor(src) {
    this.starts = [];
    for (let at = src.indexOf('`'); at !== -1;) {
      let end = at + 1;
      while (src.charCodeAt(end) === 96) end++;
      this.starts.push(at);
      at = src.indexOf('`', end);
    }
  }
}
class Source {
  constructor(src) { this.src = src; this.runs = undefined; }
  width(at) {
    if (this.runs === undefined) this.runs = new Runs(this.src);
    return this.runs.starts.length + at;
  }
}
function token(source, text, k) {
  if (text.charCodeAt(k) === 96) return source.width(k) + 1;
  return 1;
}
function lex(src) {
  const source = new Source(src);
  let n = 0;
  for (let k = 0; k < src.length; k++) n += token(source, src, k);
  return n;
}
const docs = ['plain text with `code` and more `code` here', 'no code at all in this one line of text', 'x `a` y ``b`` z'];
let n = 0;
for (let r = 0; r < 4000; r++) for (const d of docs) n += lex(d);
console.log(n);
";

/// An operator method inlined from the loop calls a method whose `*args` take the operands, and
/// that method makes a call the trace cannot record (`type(self)(*args)`): the trace ends
/// before the packing call, which the interpreter makes again (pathlib's `p / 'name'`).
const PACKED_CALL: &str = "
class Path:
    def __init__(self, *parts):
        self.parts = [part for arg in parts for part in (arg.parts if isinstance(arg, Path) else [arg])]
    def with_segments(self, *segments):
        return type(self)(*segments)
    def __truediv__(self, key):
        try:
            return self.with_segments(self, key)
        except TypeError:
            return NotImplemented
def run(n):
    root = Path('usr', 'lib')
    total = 0
    for i in range(n):
        total += len((root / 'python' / 'x.py').parts)
    return total
print(run(4000))
";

/// A fresh directory for one test's files.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("x2_jit_nested_loops_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the directory");
    dir
}

/// Standard output and standard error of `program`, written to the script `file`, run with
/// `args`.
fn run(file: &str, program: &str, args: &[&str]) -> (String, String) {
    let dir = scratch(file);
    let script = dir.join(file);
    std::fs::write(&script, program).expect("write the script");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(args)
        .arg(&script)
        .output()
        .expect("run x2");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 failed: {stderr}\n{stdout}");
    (stdout, stderr)
}

/// The numbers of the last line of `stdout`.
fn numbers(stdout: &str) -> Vec<i64> {
    let last = stdout.lines().last().expect("a report line");
    last.split(' ').map(|field| field.parse().expect("a number")).collect()
}

#[test]
fn a_callee_loop_that_returns_from_its_first_pass_stays_in_the_side_trace() {
    assert_eq!(numbers(&run("blank.js", BLANK_SCAN, &["--jit=off"]).0), [1_320_000, 0]);
    for args in [&["--jit=on", "--baseline=off"][..], &["--jit=on"]] {
        let [total, entries] = numbers(&run("blank.js", BLANK_SCAN, args).0)[..] else {
            panic!("two numbers")
        };
        assert_eq!(total, 1_320_000, "{args:?}");
        // Before: 30,000 entries per 1,000 runs at both tiers, one after every blank line's
        // interpreted rest of the body.
        assert!(entries < 3_000, "{entries} trace entries with {args:?}");
    }
}

#[test]
fn a_side_trace_inside_inlined_frames_ends_before_a_call_it_cannot_record() {
    let (off, _) = run("lazy.js", LAZY_INDEX, &["--jit=off"]);
    for args in [&["--jit=on", "--baseline=off", "--jit-dump=trace"][..], &["--jit=on", "--jit-dump=trace"]] {
        let (stdout, stderr) = run("lazy.js", LAZY_INDEX, args);
        assert_eq!(stdout, off, "{args:?}");
        // Before: the side trace of the backtick path was given up (`inner loop`, 6 aborts
        // without the baseline tier).
        let given_up = stderr
            .lines()
            .filter(|line| line.starts_with("[jit] abort side trace") && line.contains(": inner loop ("))
            .count();
        assert_eq!(given_up, 0, "side traces aborted at a callee's loop with {args:?}: {stderr}");
    }
}

#[test]
fn a_trace_ending_before_an_inlined_call_keeps_the_arguments_its_binder_packed() {
    for args in [&["--jit=off"][..], &["--jit=on", "--baseline=off"], &["--jit=on"]] {
        assert_eq!(numbers(&run("packed.py", PACKED_CALL, args).0), [16_000], "with {args:?}");
    }
}

#[test]
fn a_varying_inner_js_loop_retires_its_unrolled_nest_and_traces_independently() {
    let fixture = include_str!("data/jit_nest_varying_inner.js");
    let (off, _) = run("nest_varying.js", fixture, &["--jit=off", "--baseline=off"]);
    for args in [
        &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=trace"][..],
        &["--jit=on", "--baseline=on", "--jit-dump=trace"],
    ] {
        let (stdout, stderr) = run("nest_varying.js", fixture, args);
        assert_eq!(stdout, off, "{args:?}");
        assert!(
            !stderr.contains("side trace starts at a compiled loop"),
            "inner loop side trace aborted at compiled loop with {args:?}:\n{stderr}"
        );
        assert!(
            stderr.lines().any(|line| line.contains("Loop at blockedMix pc ") && !line.contains("(retired)")),
            "expected a live loop trace in blockedMix with {args:?}:\n{stderr}"
        );
    }
}

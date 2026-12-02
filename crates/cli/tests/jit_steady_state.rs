//! What kept running in the interpreter once a JavaScript program had warmed up (the marked
//! lexer's residual interpreter share; docs/contracts/jit.md §10.5):
//!
//! - an exit taken a few times per pass of an allocation-heavy program spread every hot count
//!   over more than its trip window and was refused for good: refused counts now widen the
//!   next one's window (`TRIP_WINDOW_DOUBLINGS`);
//! - a root with deep inlining grows side traces about as large as itself, and the fixed
//!   128 KiB side budget gave up its later exits: the budget now scales with the root
//!   (`SIDE_BYTES_PER_ROOT_BYTE`);
//! - `parseInt`, `Object.create` and `Object.getPrototypeOf` in an inlined frame ended the
//!   recording there ("generic instruction in an inlined frame"): they are trace leaves now.

use std::path::PathBuf;
use std::process::Command;

/// A loop whose branch at one element of 64 exits its trace once per call, while every call
/// allocates about 2.6 KB: with a 64 KiB window each hot count of the exit (256 exits) spreads
/// over about ten windows.
const PACED_EXIT: &str = "
const jit = require('x2:jit');
jit.opt('trip_window=65536');
function sum(arr) {
  let s = 0;
  for (let k = 0; k < arr.length; k++) {
    const v = arr[k];
    if (v > 1000) s -= v; else s += v;
  }
  return s;
}
const arr = [];
for (let k = 0; k < 64; k++) arr.push(k);
arr[40] = 5000;
jit.events();
let total = 0;
let junk = null;
let slow = 0;
const count = () => {
  for (const e of jit.events()) {
    const m = /slow hot exit \\d+ of trace (\\d+)/.exec(e.text);
    if (m && jit.trace(+m[1]).title.includes('sum')) slow++;
  }
};
for (let r = 0; r < 20000; r++) {
  junk = new Array(128).fill(r);
  total += sum(arr);
  if ((r & 1023) === 0) count();
}
count();
let sides = 0;
for (const t of jit.traces()) if (t.title.includes('sum') && t.kind === 'side') sides++;
console.log(total, slow, sides);
";

/// A loop over a 24-way branch in front of a large inlined function: every branch's side
/// trace inlines that function again, about as large as the root.
const LARGE_ROOT: &str = "
const jit = require('x2:jit');
let src = 'let x = a | 0;\\n';
for (let j = 0; j < 100; j++) src += `x = (x * ${(j % 13) + 3} + ${j}) | 0; x = x ^ (x >>> ${(j % 7) + 1});\\n`;
src += 'return x;';
const big = new Function('a', src);
const CASES = 24;
let body = 'let s = 0;\\nfor (let i = 0; i < n; i++) {\\n  const k = i % ' + CASES + ';\\n  let y = i;\\n';
for (let c = 1; c < CASES; c++) body += `  ${c === 1 ? '' : 'else '}if (k === ${c}) y = (y * ${c + 2}) | 0;\\n`;
body += '  s = (s + big(y)) | 0;\\n}\\nreturn s;';
const run = new Function('big', 'n', body);
let total = 0;
for (let r = 0; r < 40; r++) total = (total + run(big, 2000)) | 0;
let sides = 0;
let given = 0;
for (const t of jit.traces()) {
  if (!t.title.includes('anonymous')) continue;
  if (t.kind === 'side') sides++;
  for (const e of t.exits()) if (e.aborts >= 4 && e.side === 0 && e.count >= 10) given++;
}
console.log(total, sides, given);
";

/// `parseInt` (global and `Number.parseInt`, with and without radix), `Object.create` and
/// `Object.getPrototypeOf` in small functions a loop inlines.
const LEAVES: &str = "
function parse(s, r) { return r === undefined ? parseInt(s) : Number.parseInt(s, r); }
function fresh(p) { const o = Object.create(p); return Object.getPrototypeOf(o) === p ? 1 : 0; }
const inputs = ['42', '  -17', '0x1f', '12px', 'z', 'abc', '', '+9', '0X10', '7e3'];
const radixes = [undefined, 10, 16, 36, 2, 0, 1, 37];
const proto = { tag: 1 };
let acc = 0;
let nan = 0;
for (let i = 0; i < 30000; i++) {
  const v = parse(inputs[i % inputs.length], radixes[i % radixes.length]);
  if (Number.isNaN(v)) nan++; else acc += v;
  acc += fresh(i & 1 ? null : proto);
}
console.log(acc, nan);
";

/// A fresh directory for one test's files.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("x2_jit_steady_state_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the directory");
    dir
}

/// Standard output and standard error of `program` run with `args`.
fn run(name: &str, program: &str, args: &[&str]) -> (String, String) {
    let dir = scratch(name);
    let script = dir.join(format!("{name}.js"));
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
fn an_exit_whose_counts_keep_coming_slowly_records() {
    // The default tiers: trips are paced only for JavaScript under the baseline tier.
    let (stdout, _) = run("paced", PACED_EXIT, &[]);
    let [total, slow, sides] = numbers(&stdout)[..] else { panic!("{stdout}") };
    assert_eq!(total, -60_480_000, "{stdout}");
    // Refused 78 times and never recorded before (each count spread over 667 KB, about ten
    // windows). Each refusal widens the next window to fit that spread, two doublings at a
    // time: refused at one and four windows, it trips at sixteen (doubling alone refused four
    // counts).
    assert!(slow <= 3, "{slow} refused counts: {stdout}");
    assert!(sides >= 1, "the branch's exit grew a side trace: {stdout}");
}

#[test]
fn a_large_root_has_room_for_its_side_traces() {
    let (stdout, _) = run("large_root", LARGE_ROOT, &["--jit=on", "--baseline=off"]);
    let [_, sides, given] = numbers(&stdout)[..] else { panic!("{stdout}") };
    // 18 side traces (135 KB) and 7 hot exits given up before.
    assert!(sides >= 23, "every branch grew a side trace: {stdout}");
    assert_eq!(given, 0, "no hot exit was given up: {stdout}");
}

#[test]
fn native_leaves_record_in_inlined_frames() {
    let (expected, _) = run("leaves_interp", LEAVES, &["--jit=off"]);
    assert_eq!(expected, "55018500 14250\n");
    let (stdout, stderr) = run("leaves", LEAVES, &["--jit=on", "--baseline=off", "--jit-dump=trace"]);
    assert_eq!(stdout, expected);
    for callee in ["[parse ", "[fresh "] {
        assert!(
            !stderr.contains(&format!("generic instruction in an inlined frame {callee}")),
            "{callee} is recorded inline: {stderr}"
        );
    }
}

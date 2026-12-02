//! What kept the marked lexer's loops in the interpreter once warm (docs/contracts/jit.md
//! §10.5, §15):
//!
//! - `/^\d/.test(item) !== ordered` compares two computed booleans: the recorder took only
//!   constant-typed booleans, so the comparison ran as a generic step whose branch left the
//!   trace through a sync exit every time it went the other way (parseList: 12 sync exits per
//!   lexer run, and "generic instruction in an inlined frame" where it was inlined);
//! - a side trace that reached the header of an untraced loop outside its root's loop stopped
//!   there for that loop's own root trace, but arrivals through exits never pass the loop's
//!   anchor, so a loop of one pass per arrival (blockTokens' `while` over the next blank lines)
//!   never tripped and every arrival ran interpreted; and a loop root stopped ("inner loop")
//!   at a short inner loop its recordings had left.

use std::path::PathBuf;
use std::process::Command;

/// A list scan comparing a regular expression's result with a flag, in its own loop and in a
/// function the loop inlines. Prints the total and the slow exits of the measured runs.
const COMPUTED_BOOLEANS: &str = "
const jit = require('x2:jit');
const lines = [];
for (let i = 0; i < 40; i++) lines.push(i % 5 === 4 ? '1. item' : '- item');
function differs(line, flag) {
  if (/^\\d/.test(line) !== flag) return 2;
  return 1;
}
function run(flag) {
  let n = 0;
  for (let i = 0; i < lines.length; i++) n += differs(lines[i], flag);
  return n;
}
function plain(flag) {
  let n = 0;
  for (let i = 0; i < lines.length; i++) {
    if (/^\\d/.test(lines[i]) !== flag) n += 2; else n += 1;
  }
  return n;
}
let total = 0;
for (let r = 0; r < 300; r++) total += run((r & 3) === 0) + plain((r & 3) === 0);
const before = jit.stats();
for (let r = 0; r < 300; r++) total += run((r & 3) === 0) + plain((r & 3) === 0);
const after = jit.stats();
console.log(total, after.exits - before.exits);
";

/// parseList's shape: items of a list, each with zero or more continuation lines, and a
/// computed boolean deciding where the list ends. Prints the total and the exits of the
/// measured runs (every exit counted: `X2_JIT_NOFAST`).
const LIST_ITEMS: &str = "
const jit = require('x2:jit');
const doc = [];
for (let s = 0; s < 4; s++) doc.push('- first bullet\\n', '- second\\n', '  continued\\n', '  - nested\\n', '1. ordered\\n', '2. items\\n', '\\n', 'para\\n', '\\n');
function isList(line) { return /^( {0,3})([-*+]|\\d{1,9}[.)])[ \\t]+(.*)/.exec(line); }
function parse(lines, index) {
  const first = isList(lines[index]);
  if (!first) return 0;
  const ordered = /^\\d/.test(first[2]);
  let cursor = index;
  let items = 0;
  while (cursor < lines.length) {
    const match = isList(lines[cursor]);
    if (!match || /^\\d/.test(match[2]) !== ordered) break;
    let text = match[3];
    cursor++;
    while (cursor < lines.length) {
      const next = lines[cursor];
      if (!/^\\s/.test(next)) break;
      text += next.slice(2);
      cursor++;
    }
    items += text.length > 0 ? 1 : 0;
  }
  return cursor - index + items;
}
function all(lines) {
  let n = 0;
  for (let i = 0; i < lines.length; i++) n += parse(lines, i);
  return n;
}
let n = 0;
for (let r = 0; r < 3000; r++) n += all(doc);
const before = jit.stats();
for (let r = 0; r < 1000; r++) n += all(doc);
const after = jit.stats();
console.log(n, after.exits - before.exits);
";

/// A line scan whose inner character loop gets the first root trace; after each text line a
/// `while` takes the blank line that follows (one pass per arrival), outside that root's loop.
/// Prints the total and the exits of the measured runs (every exit counted).
const BLANK_RUNS: &str = "
const jit = require('x2:jit');
const lines = [];
for (let k = 0; k < 30; k++) lines.push('some text of a line\\n', '\\n');
function scan(lines) {
  let n = 0;
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    for (let j = 0; j < line.length; j++) n += line.charCodeAt(j) & 1;
    i++;
    let raw = '';
    while (i < lines.length && lines[i] === '\\n') raw += lines[i++];
    n += raw.length;
  }
  return n;
}
let n = 0;
for (let r = 0; r < 3000; r++) n += scan(lines);
const before = jit.stats();
for (let r = 0; r < 1000; r++) n += scan(lines);
const after = jit.stats();
console.log(n, after.exits - before.exits);
";

/// A fresh directory for one test's files.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("x2_jit_lexer_loops_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the directory");
    dir
}

/// The numbers `program` prints, run with `args` and the environment `env`.
fn run(name: &str, program: &str, args: &[&str], env: &[(&str, &str)]) -> Vec<i64> {
    run_logged(name, program, args, env).0
}

/// [`run`], and the program's standard error.
fn run_logged(name: &str, program: &str, args: &[&str], env: &[(&str, &str)]) -> (Vec<i64>, String) {
    let dir = scratch(name);
    let script = dir.join(format!("{name}.js"));
    std::fs::write(&script, program).expect("write the script");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(args)
        .arg(&script)
        .envs(env.iter().copied())
        .output()
        .expect("run x2");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 failed: {stderr}\n{stdout}");
    let last = stdout.lines().last().expect("a report line");
    (last.split(' ').map(|field| field.parse().expect("a number")).collect(), stderr)
}

#[test]
fn strict_comparisons_of_computed_booleans_stay_in_the_trace() {
    assert_eq!(run("booleans", COMPUTED_BOOLEANS, &["--jit=off"], &[]), [64_800, 0]);
    for args in [&["--jit=on", "--jit-dump=trace", "--baseline=off"][..], &["--jit=on", "--jit-dump=trace"]] {
        let (numbers, stderr) = run_logged("booleans", COMPUTED_BOOLEANS, args, &[]);
        let [total, exits] = numbers[..] else { panic!("two numbers") };
        assert_eq!(total, 64_800, "{args:?}");
        // Before: 604 (no baseline) and 7,762 (default tiers) slow exits, and two fall backs.
        assert!(exits < 60, "{exits} slow exits with {args:?}");
        assert!(
            !stderr.contains("generic instruction in an inlined frame"),
            "a generic comparison in an inlined frame with {args:?}: {stderr}"
        );
    }
}

#[test]
fn list_items_with_continuation_lines_stay_in_traces() {
    assert_eq!(run("list", LIST_ITEMS, &["--jit=off"], &[]), [320_000, 0]);
    let [total, exits] = run("list", LIST_ITEMS, &["--jit=on", "--baseline=off"], &[("X2_JIT_NOFAST", "1")])[..]
    else {
        panic!("two numbers")
    };
    assert_eq!(total, 320_000);
    // Before: 44,271 exits per 1,000 runs (sync exits after the generic comparison).
    assert!(exits < 4_000, "{exits} exits");
}

#[test]
fn a_one_pass_loop_after_an_inner_loop_runs_in_the_side_trace() {
    assert_eq!(run("blanks", BLANK_RUNS, &["--jit=off"], &[]), [1_200_000, 0]);
    for args in [&["--jit=on", "--baseline=off"][..], &["--jit=on"]] {
        let [total, exits] = run("blanks", BLANK_RUNS, args, &[("X2_JIT_NOFAST", "1")])[..] else {
            panic!("two numbers")
        };
        assert_eq!(total, 1_200_000, "{args:?}");
        // Before: 30,000 exits per 1,000 runs at both tiers, one at the blank-line loop's
        // header after every text line.
        assert!(exits < 3_000, "{exits} exits with {args:?}");
    }
}

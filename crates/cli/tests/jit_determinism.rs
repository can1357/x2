//! The JIT's decisions read no clock (docs/contracts/jit.md §10.5 "Determinism"): two runs of
//! one program print the same `--jit-dump=trace` sequence (recordings, aborts, installs, side
//! traces, retirements, links, the per-trace summaries), whatever the machine's load. Only
//! machine-code sizes may differ (they depend on the addresses constants load).

mod support;

use std::process::Command;

/// Loops with side exits, a short inner loop, entry traces with calls and returns into a
/// generator expression, and a polymorphic call site: enough rules (side traces, stitching,
/// return links, short runs) to make a clock show.
const SOURCE: &str = "\
class A:
    def f(self, x):
        return x + 1

class B:
    def f(self, x):
        return x * 2

def quote(s):
    out = []
    for ch in s:
        out.append(ch if ch != 'a' else 'A')
    return ''.join(out)

def short(n):
    t = 0
    for i in range(n % 3):
        t += i
    return t

def main():
    objs = [A(), B(), A()]
    total = 0
    for i in range(3000):
        o = objs[i % 3]
        total += o.f(i) + short(i)
        if i % 7 == 0:
            total -= 1
    words = ['abc', 'banana', 'cab'] * 50
    for _ in range(40):
        text = ','.join(quote(w) + ':' for w in words)
        total += len(text)
    print(total)

main()
";

/// A dump line with its machine-code sizes masked: a constant's load takes fewer
/// instructions at some addresses than at others, and addresses change from run to run.
fn masked(line: &str) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    words
        .iter()
        .enumerate()
        .map(|(index, word)| {
            let size = words
                .get(index + 1)
                .is_some_and(|next| next.starts_with("bytes"))
                && word.bytes().all(|byte| byte.is_ascii_digit());
            if size { "N" } else { word }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `--jit-dump=trace` lines of one run, sizes masked.
fn trace_dump(path: &std::path::Path) -> (String, Vec<String>) {
    let output = Command::new(support::x2())
        .args(["--jit=on", "--baseline=off", "--jit-dump=trace"])
        .arg(path)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 failed: {stderr}");
    let lines = stderr
        .lines()
        .filter(|line| line.starts_with("[jit]"))
        .map(masked)
        .collect();
    (String::from_utf8_lossy(&output.stdout).into_owned(), lines)
}

#[test]
fn two_runs_make_the_same_trace_decisions() {
    let path = std::env::temp_dir().join(format!("x2_jit_determinism_{}.py", std::process::id()));
    std::fs::write(&path, SOURCE).expect("write the program");
    let (first_out, first) = trace_dump(&path);
    let (second_out, second) = trace_dump(&path);
    let _ = std::fs::remove_file(&path);
    assert_eq!(first_out, second_out);
    assert!(
        first.iter().any(|line| line.contains("install side trace")),
        "the program grows side traces: {first:?}"
    );
    assert_eq!(first, second, "the two runs decided differently");
}

/// `ast.NodeVisitor` walks over a fixed sample (the file named by its argument): entry
/// traces with exits back at their anchors, stitches and side traces, in an allocating program
/// whose dead generators (suspended in a `try`) make the collections request polls that
/// arrive at trace exits. On x2-w22 a ballast allocation before it changed the decisions.
const AST_WALK: &str = "\
import sys
SAMPLE = sys.argv[1]
import ast

class Names(ast.NodeVisitor):
    def __init__(self):
        self.n = 0
        self.seen = []

    def visit_Name(self, node):
        self.seen.append(node.id)

    def visit_Attribute(self, node):
        ast.NodeVisitor.generic_visit(self, node)
        self.n += 1

class Calls(ast.NodeVisitor):
    def __init__(self):
        self.n = 0
        self.calls = 0

    def visit_Call(self, node):
        names = Names()
        names.visit(node.func)
        ast.NodeVisitor.generic_visit(self, node)
        self.n += names.n + len(names.seen)
        self.calls += 1

    def visit_FunctionDef(self, node):
        self.n += len(node.args.args)
        ast.NodeVisitor.generic_visit(self, node)

def walk(source, rounds):
    total = 0
    for _ in range(rounds):
        tree = ast.parse(source)
        v = Calls()
        v.visit(tree)
        total += v.n + v.calls
    return total

print(walk(open(SAMPLE, encoding='utf-8').read() * 6, 30))
";

/// The `--jit-dump=trace` lines of `program` run with the argument `arg` (a sample file, a
/// pad size), sizes masked.
fn walk_dump(program: &std::path::Path, arg: impl AsRef<std::ffi::OsStr>) -> (String, Vec<String>) {
    let output = Command::new(support::x2())
        .args(["--jit=on", "--baseline=off", "--jit-dump=trace"])
        .arg(program)
        .arg(arg)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 failed: {stderr}");
    let lines = stderr
        .lines()
        .filter(|line| line.starts_with("[jit]"))
        .map(masked)
        .collect();
    (String::from_utf8_lossy(&output.stdout).into_owned(), lines)
}

/// Started before [`AST_WALK`] (and joined after it): another thread that wakes up 30 times
/// while the walk runs (fewer iterations than a loop needs to get hot), so it asks for the GIL
/// at times only the OS decides, under a tiny switch interval.
const SLEEPER: &str = "\
import sys, threading, time
sys.setswitchinterval(1e-6)
def _sleeper():
    for _ in range(30):
        time.sleep(0.001)
_sleeping = threading.Thread(target=_sleeper)
_sleeping.start()
";

#[test]
fn the_collectors_schedule_makes_no_trace_decisions() {
    // A ballast list moves every later collection, so the work they queue waits for other
    // exits or interpreter polls (trace code does not leave for it), and another thread's GIL
    // requests arrive at other exits (fast exit blocks divert to the handler, root loops leave
    // at their `POLL`): exits taken only for a poll count nowhere, a run continues after its
    // `POLL`, collector and signal Python waits for recordings, forced switches too, so the
    // decisions stay the same.
    let dir = std::env::temp_dir();
    let id = std::process::id();
    let sample = dir.join(format!("x2_jit_gc_schedule_{id}.sample"));
    std::fs::write(&sample, SOURCE).expect("write the sample");
    let run = |name: &str, prefix: &str, suffix: &str| {
        let path = dir.join(format!("x2_jit_gc_schedule_{id}_{name}.py"));
        std::fs::write(&path, format!("{prefix}{AST_WALK}{suffix}")).expect("write the program");
        let result = walk_dump(&path, &sample);
        let _ = std::fs::remove_file(&path);
        result
    };
    let (plain_out, plain) = run("plain", "", "");
    let variants = [
        ("small", "_ballast = [None] * 1000\n", ""),
        ("large", "_ballast = [None] * 400000\n", ""),
        ("threaded", SLEEPER, "_sleeping.join()\n"),
    ];
    for (name, prefix, suffix) in variants {
        let (out, lines) = run(name, prefix, suffix);
        assert_eq!(plain_out, out, "{name}");
        assert_eq!(plain, lines, "the {name} variant changed the decisions");
    }
    let _ = std::fs::remove_file(&sample);
    assert!(
        plain.iter().any(|line| line.contains("install side trace")),
        "the program grows side traces: {plain:?}"
    );
}

/// A loop that drops suspended generators (each collection queues their finalizers, which
/// request `POLL_WEAKREF`) and takes a branch every seventh pass, run by a short function
/// many times after a pad whose size (the argument) moves the collections. On x2-w48 a
/// collection that queued work while the loop's trace ran made it leave at its `POLL`, and
/// the pass after ran the trace's peeled first iteration, whose exit for the branch had no
/// side trace: three of five pads changed the trace summaries.
const QUEUED_WORK: &str = "\
import sys


def finishing():
    try:
        yield 1
    finally:
        pass


def churn(k):
    t = 0
    for i in range(k):
        next(finishing())
        if i % 7 == 3:
            t += 1
        else:
            t += 2
    return t


pad = [None] * int(sys.argv[1])
total = 0
for j in range(1500):
    total += churn(60)
print(total)
";

#[test]
fn the_collectors_queued_work_makes_no_trace_decisions() {
    // Trace code does not leave for the collector's queued work (`Thread::POLL_WEAKREF`): it
    // runs at the interpreter's next poll or the next slow exit, so where a collection falls
    // in the loop changes no path through the trace.
    let path = std::env::temp_dir().join(format!("x2_jit_queued_work_{}.py", std::process::id()));
    std::fs::write(&path, QUEUED_WORK).expect("write the program");
    let (plain_out, plain) = walk_dump(&path, "0");
    for pad in ["10", "21", "34", "100", "1000"] {
        let (out, lines) = walk_dump(&path, pad);
        assert_eq!(plain_out, out, "pad {pad}");
        assert_eq!(plain, lines, "pad {pad} changed the decisions");
    }
    let _ = std::fs::remove_file(&path);
    assert!(
        plain.iter().any(|line| line.contains("install side trace")),
        "the program grows side traces: {plain:?}"
    );
}

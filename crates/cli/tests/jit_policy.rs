//! Trace-engine policy under `--jit=on` (docs/contracts/jit.md §10.5): loops that run while a
//! module is being imported wait, a loop's first trip in its code's first activation waits, a
//! loop over a chain of generators deeper than its trace is given up instead of being unrolled
//! through side traces, code a running trace's helper calls records, a fresh code object at
//! a dead one's address starts with none of its loop state, a JavaScript loop whose hot
//! count spreads over much allocation does not record, and a loop in a module body too large
//! for an anchor or for live sets is given up without recording.

use std::path::PathBuf;
use std::process::Command;

/// A module whose body runs a short initialisation loop and a long one.
const MODULE: &str = "\
def table(n):
    out = []
    for i in range(n):
        out.append(i * i)
    return out

def checksum(n):
    total = 0
    for i in range(n):
        total += i & 7
    return total

SMALL = table(300)
LARGE = checksum(20000)
";

/// The script importing [`MODULE`], with a hot loop of its own.
const IMPORTER: &str = "\
import x2_policy_helper

def main():
    total = 0
    for i in range(5000):
        total += i * 3
    print(total, len(x2_policy_helper.SMALL), x2_policy_helper.LARGE)

main()
";

/// A harness running programs that no import system initialises: `exec` in a namespace with
/// a name of its own, `exec` in a bare namespace, and `runpy` under another run name.
const HARNESS: &str = "\
import runpy, sys

SOURCE = '''
def run(n):
    total = 0
    for i in range(n):
        total += i & 7
    return total

print(__name__, run(3000))
'''

exec(compile(SOURCE, '<bench>', 'exec'), {'__name__': 'bench'})
exec(compile(SOURCE.replace('& 7', '& 3'), '<bare>', 'exec'), {})
runpy.run_path(sys.argv[1], run_name='worker')
";

/// The program [`HARNESS`] runs by path.
const BODY: &str = "\
def count(n):
    total = 0
    for i in range(n):
        total += i & 1
    return total

print(__name__, count(3000))
";

/// A sieve: each `sift` generator iterates the previous one, 150 deep at the end.
const CHAIN: &str = "\
def numbers():
    i = 2
    while True:
        yield i
        i += 1

def sift(source, prime):
    for i in source:
        if i % prime != 0:
            yield i

def main(n):
    source = numbers()
    for _ in range(n):
        prime = next(source)
        source = sift(source, prime)
    print(prime)

main(150)
";

/// A fresh directory for one test's files.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("x2_jit_policy_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the directory");
    dir
}

/// Standard output and the `[jit]` lines of `--jit=on --jit-dump=trace` on `script`.
fn trace_dump(script: &std::path::Path) -> (String, String) {
    trace_dump_with(script, &[])
}

/// [`trace_dump`] with the environment variables `env` set.
fn trace_dump_with(script: &std::path::Path, env: &[(&str, &str)]) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=on", "--jit-dump=trace"])
        .arg(script)
        .envs(env.iter().copied())
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// A module body on the stack is an import only while the import system initialises its
/// module: 3000 passes under a harness's names record at the first trip (as an import they
/// would wait three times and end untraced).
#[test]
fn bodies_run_outside_the_import_system_do_not_wait() {
    let dir = scratch("harness");
    let body = dir.join("x2_policy_body.py");
    std::fs::write(&body, BODY).expect("write the body");
    let script = dir.join("main.py");
    std::fs::write(&script, HARNESS).expect("write the script");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=on", "--jit-dump=trace"])
        .arg(&script)
        .arg(&body)
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_dir_all(&dir);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 failed: {stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "bench 10500\nbuiltins 4500\nworker 1500\n"
    );
    assert!(
        !stderr.contains("a module is being imported"),
        "no import is running: {stderr}"
    );
    let traced = |name: &str| {
        stderr
            .lines()
            .filter(|line| line.contains("summary trace") && line.contains(name))
            .count()
    };
    assert_eq!(
        traced("Loop at run pc"),
        2,
        "both exec'd programs: {stderr}"
    );
    assert_eq!(
        traced("Loop at count pc"),
        1,
        "the program run by path: {stderr}"
    );
}

#[test]
fn import_time_loops_wait_and_long_ones_record() {
    let dir = scratch("import");
    std::fs::write(dir.join("x2_policy_helper.py"), MODULE).expect("write the module");
    let script = dir.join("main.py");
    std::fs::write(&script, IMPORTER).expect("write the script");
    let (stdout, stderr) = trace_dump(&script);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stdout, "37492500 300 70000\n");
    assert!(
        stderr.contains("a module is being imported"),
        "import-time trips wait: {stderr}"
    );
    assert!(
        !stderr.contains("at table pc"),
        "the short initialisation loop is not traced: {stderr}"
    );
    assert!(
        stderr.contains("Loop at checksum pc"),
        "a loop that keeps running during the import is traced: {stderr}"
    );
    assert!(
        stderr.contains("Loop at main pc"),
        "the script's loop is traced: {stderr}"
    );
}

/// A loop that ends a few hundred passes after its first trip in a function called once, a
/// long one, and a short one in a function called again and again.
const FIRST_CALLS: &str = "\
def once(n):
    total = 0
    for i in range(n):
        total += i & 7
    return total

def long(n):
    total = 0
    for i in range(n):
        total += i & 3
    return total

def again(n):
    total = 0
    for i in range(n):
        total += i & 1
    return total

print(once(300), long(20000), sum(again(300) for _ in range(10)))
";

/// A Python loop's first trip in its code's first activation waits `FIRST_TRIP_EDGES` back
/// edges, as a JavaScript loop's does, unless it is known to run past them: a loop that ends
/// sooner is never recorded, a long one records at once, and one that keeps running over later
/// calls records at a later call.
#[test]
fn a_python_loop_ending_soon_after_its_first_trip_is_not_traced() {
    let dir = scratch("first");
    let script = dir.join("first.py");
    std::fs::write(&script, FIRST_CALLS).expect("write the script");
    let (stdout, stderr) = trace_dump(&script);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stdout, "1042 30000 1500\n");
    let traced = |name: &str| {
        stderr
            .lines()
            .any(|line| line.starts_with("[jit] summary trace") && line.contains(&format!("Loop at {name} pc")))
    };
    assert_eq!(
        stderr.matches(": first trip").count(),
        2,
        "the short loops' first trips wait, the long loop's does not: {stderr}"
    );
    assert!(!traced("once"), "the loop ending soon is not traced: {stderr}");
    assert!(traced("long"), "the long loop is traced: {stderr}");
    assert!(traced("again"), "the loop run by later calls is traced: {stderr}");
}

#[test]
fn a_generator_chain_deeper_than_its_trace_is_given_up() {
    let dir = scratch("chain");
    let script = dir.join("chain.py");
    std::fs::write(&script, CHAIN).expect("write the script");
    let (stdout, stderr) = trace_dump(&script);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stdout, "863\n");
    // Each `sift` speculates on its own `prime`: the first tree retires on the varying
    // divisor, and the one recorded again without that speculation gives up on the chain
    // (as `a generator chain deeper than its trace`, or earlier, as runs too short to pay
    // for entering it).
    let loops: Vec<&str> = stderr
        .lines()
        .filter(|line| {
            line.contains("summary trace") && line.contains("Loop") && line.contains(" at sift pc ")
        })
        .collect();
    assert!(!loops.is_empty(), "the loop of `sift` was traced: {stderr}");
    for line in loops {
        assert!(line.contains("(retired)"), "the loop's tree is retired: {line}");
    }
    let installs = stderr
        .lines()
        .filter(|line| line.contains("install side trace"))
        .count();
    assert!(
        installs <= 8,
        "the chain is not unrolled through side traces ({installs}): {stderr}"
    );
}

/// A sieve of async generators, each over the previous one, driven without an event loop.
const ASYNC_CHAIN: &str = "\
import sys

async def numbers():
    i = 2
    while True:
        yield i
        i += 1

async def sift(source, prime):
    async for i in source:
        if i % prime != 0:
            yield i

async def primes(n):
    source = numbers()
    total = 0
    for _ in range(n):
        prime = await source.__anext__()
        total += prime
        source = sift(source, prime)
    return total

def run(n):
    try:
        primes(n).send(None)
    except StopIteration as stop:
        return stop.value

sys.setrecursionlimit(5000)
print(run(300))
";

#[test]
fn runs_that_leave_through_unsinking_fast_exits_are_charged() {
    let dir = scratch("unsink");
    let script = dir.join("chain.py");
    std::fs::write(&script, ASYNC_CHAIN).expect("write the script");
    let (stdout, stderr) = trace_dump(&script);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stdout, "271061\n");
    // The loop trace of `sift` inlines a few levels of the chain and leaves at the next one
    // through a fast exit block that materialises the step's awaitable: no slow exit, but
    // more than the interpreter spends on the same work.
    let loops: Vec<&str> = stderr
        .lines()
        .filter(|line| {
            line.contains("summary trace") && line.contains("Loop") && line.contains(" at sift pc ")
        })
        .collect();
    assert!(!loops.is_empty(), "the loop of `sift` was traced: {stderr}");
    for line in loops {
        assert!(
            line.contains("(retired)"),
            "kept an unprofitable trace: {line}"
        );
    }
}

/// A JS function a native calls back from inside a running trace (a `sort` comparator the
/// traced loop's helper runs) that turns hot after the trace was entered: its driver
/// activation is nested below the trace's entry, so it records (jit.md §10.5 "Nested
/// activations"); before, every trip under a running trace was refused.
const NESTED: &str = "\
let late = 0;
function cmp(a, b) {
    let s = 0;
    for (let i = 0; i < late; i++) s += (i ^ a) & 7;
    return a - b + s * 0;
}
let total = 0;
for (let r = 0; r < 3000; r++) {
    if (r === 1500) late = 1;
    total += [3, 1, 2].sort(cmp)[0];
}
console.log(total);
";

#[test]
fn a_callback_under_a_running_trace_records() {
    let dir = scratch("nested");
    let script = dir.join("nested.js");
    std::fs::write(&script, NESTED).expect("write the script");
    let (stdout, stderr) = trace_dump(&script);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stdout, "3000\n");
    assert!(
        stderr.lines().any(|line| line.starts_with("[jit] summary trace") && line.contains(" at cmp ")),
        "the comparator records under the running loop trace: {stderr}"
    );
}

/// A loop run 200 times per "action", each action allocating about 7 MB besides: its
/// `--jit-hotloop` count spreads over more than the trip window's allocation (about 38 MB
/// against 16 MB), as code run a few times per user action of a long-running application
/// does; and a loop whose count comes in one call. `ACTIONS` is the number of actions.
const PACED: &str = "\
function rare(n) {
    let total = 0;
    for (let i = 0; i < n; i++) total += i & 7;
    return total;
}
function churn(n) {
    const junk = [];
    for (let k = 0; k < n; k++) junk.push({ a: k, b: [k, k + 1] });
    return junk.length;
}
function hot(n) {
    let total = 0;
    for (let i = 0; i < n; i++) total += i & 3;
    return total;
}
let sum = 0;
for (let action = 0; action < ACTIONS; action++) {
    sum += rare(200);
    sum += churn(60000);
}
console.log(sum, hot(20000));
";

/// A module whose import runs a loop that ends one pass after its first trip at
/// `--jit-hotloop=20`.
const ENDING: &str = "\
def table(n):
    t = 0
    for i in range(n):
        t += (i * 7) & 15
    return t
RESULT = table(21)
";

/// Loads 300 fresh copies of `x2_policy_ending`, collecting now and then so that dead copies'
/// code objects are freed and their memory reused by later ones.
const COPIES: &str = "\
import gc, importlib.util, sys
sys.path.insert(0, sys.argv[1])
spec = importlib.util.find_spec('x2_policy_ending')
total = 0
for copy in range(300):
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    total += module.RESULT
    del module
    if copy % 10 == 0:
        gc.collect()
print(total)
";

/// Per-anchor state (penalties, the count of recordings that left a loop) belongs to a code
/// object: a fresh copy allocated where a dead one was takes the same path as the first copy,
/// instead of inheriting the dead one's penalties (170 of 300 copies used to, 10 of them
/// blacklisted at once).
#[test]
fn a_fresh_code_object_does_not_inherit_a_dead_ones_loop_state() {
    let dir = scratch("copies");
    std::fs::write(dir.join("x2_policy_ending.py"), ENDING).expect("write the module");
    let script = dir.join("copies.py");
    std::fs::write(&script, COPIES).expect("write the script");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=on", "--jit-hotloop=20", "--jit-dump=trace"])
        .arg(&script)
        .arg(&dir)
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_dir_all(&dir);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 failed: {stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "47400\n");
    assert_eq!(stderr.matches(": loop ends").count(), 300, "every copy's loop ends alike: {stderr}");
    assert!(!stderr.contains("(blacklisted)"), "no copy inherits a blacklisting penalty: {stderr}");
}

/// A JavaScript module body declaring `classes` classes (two frame registers each, so its
/// instructions are `WIDE` and its temporaries span the body) with a loop over their
/// instances, then a hot loop in a function. Prints the sum, the hot loop's result and the
/// instructions the module loop took (`null` without a counter).
fn large_module(classes: usize) -> String {
    let mut src = String::new();
    for i in 0..classes {
        src.push_str(&format!("class C{i} {{ get(k) {{ return k + {i}; }} }}\n"));
    }
    src.push_str("const cs = [");
    for i in 0..classes {
        src.push_str(&format!("C{i}, "));
    }
    src.push_str(
        "];
const code = require('x2:code');
const before = code.instructions();
let total = 0;
for (let i = 0; i < cs.length; i++) total += new cs[i]().get(2);
const spent = before == null ? null : code.instructions() - before;
function hot(n) { let s = 0; for (let i = 0; i < n; i++) s += i & 3; return s; }
console.log(total, hot(20000), spent);
",
    );
    src
}

/// A loop in a module body of thousands of bindings costs what its iterations do: it is
/// given up before any recording (its header cannot carry an anchor), and no analysis of the
/// body grows with the square of its size. A hot loop in a function of the same module is
/// still traced.
#[test]
fn a_loop_in_a_large_module_body_costs_its_iterations() {
    let dir = scratch("large");
    let mut spent = Vec::new();
    // More classes than a script's loop threshold (1024 trips), so the module loop trips.
    for classes in [2000_usize, 8000] {
        let script = dir.join(format!("large{classes}.js"));
        std::fs::write(&script, large_module(classes)).expect("write the script");
        let (stdout, stderr) = trace_dump(&script);
        let mut fields = stdout.split_whitespace();
        let sum = 2 * classes + classes * (classes - 1) / 2;
        assert_eq!(fields.next(), Some(sum.to_string().as_str()), "{stdout}");
        assert_eq!(fields.next(), Some("30000"), "{stdout}");
        spent.push(fields.next().and_then(|field| field.parse::<u64>().ok()));
        assert!(
            stderr.contains("anchor cannot be patched"),
            "the module loop is given up at its first trip: {stderr}"
        );
        assert!(!stderr.contains("abort at pc"), "nothing is recorded to be aborted: {stderr}");
        assert!(
            stderr
                .lines()
                .any(|line| line.starts_with("[jit] summary trace") && line.contains("Loop at hot pc")),
            "the function's loop is traced: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    // Four times the bindings and iterations: about four times the instructions, not sixteen.
    if let [Some(small), Some(large)] = spent[..] {
        assert!(large < 8 * small, "the loop's cost grows with the body's square: {small} then {large}");
    }
}

#[test]
fn javascript_trips_spread_over_much_allocation_wait_out_refusals() {
    let dir = scratch("paced");
    let traced = |stderr: &str, name: &str| {
        stderr
            .lines()
            .any(|line| line.starts_with("[jit] summary trace") && line.contains(&format!("Loop at {name} pc")))
    };
    let slow_trips = |stderr: &str| stderr.lines().filter(|line| line.starts_with("[jit] slow trip at pc")).count();
    let run = |actions: u32, env: &[(&str, &str)]| {
        let script = dir.join(format!("paced{actions}.js"));
        std::fs::write(&script, PACED.replace("ACTIONS", &actions.to_string())).expect("write the script");
        trace_dump_with(&script, env)
    };
    // Eight actions: one count of `rare`, spread over more than the window, is refused and
    // nothing else comes before the program ends.
    let (stdout, stderr) = run(8, &[]);
    assert_eq!(stdout, "485600 30000\n");
    assert!(stderr.contains("[jit] slow trip at pc"), "the slow count is refused: {stderr}");
    assert!(!traced(&stderr, "rare"), "the slowly counted loop waits: {stderr}");
    assert!(traced(&stderr, "hot"), "the loop counted in one call is traced: {stderr}");
    // Forty actions: each refused count doubles the window of the next, until one fits.
    let (stdout, stderr) = run(40, &[]);
    assert_eq!(stdout, "2428000 30000\n");
    assert!(slow_trips(&stderr) >= 1, "the slow count is refused at first: {stderr}");
    assert!(traced(&stderr, "rare"), "the widened window lets the steady loop record: {stderr}");
    assert!(traced(&stderr, "hot"), "the loop counted in one call is traced: {stderr}");
    let (stdout, stderr) = run(8, &[("X2_JIT_TRIP_WINDOW", "0")]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stdout, "485600 30000\n");
    assert_eq!(slow_trips(&stderr), 0, "without the window no count is refused: {stderr}");
    assert!(traced(&stderr, "rare"), "without the window the loop is traced at once: {stderr}");
}

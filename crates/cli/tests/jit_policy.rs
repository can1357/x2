//! Trace-engine policy under `--jit=on` (docs/contracts/jit.md §10.5): loops that run while a
//! module is being imported wait, a loop over a chain of generators deeper than its trace
//! is given up instead of being unrolled through side traces, code a running trace's
//! helper calls records, and a JavaScript loop whose hot count spreads over much allocation
//! does not record, nor does a generator side path that can only suspend.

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
    trace_dump_with(script, &[], &[])
}

/// [`trace_dump`] with extra command-line flags and environment variables.
fn trace_dump_with(
    script: &std::path::Path,
    flags: &[&str],
    env: &[(&str, &str)],
) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=on", "--jit-dump=trace"])
        .args(flags)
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

#[test]
fn a_generator_chain_deeper_than_its_trace_is_given_up() {
    let dir = scratch("chain");
    let script = dir.join("chain.py");
    std::fs::write(&script, CHAIN).expect("write the script");
    let (stdout, stderr) = trace_dump(&script);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stdout, "863\n");
    assert!(
        stderr.contains("a generator chain deeper than its trace"),
        "the loop's tree is retired: {stderr}"
    );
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
/// `--jit-hotloop` count spreads over more than the trip window's allocation, as code run a few
/// times per user action of a long-running application does; and a loop whose count comes in
/// one call.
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
for (let action = 0; action < 40; action++) {
    sum += rare(200);
    sum += churn(60000);
}
console.log(sum, hot(20000));
";

#[test]
fn javascript_trips_spread_over_much_allocation_do_not_record() {
    let dir = scratch("paced");
    let script = dir.join("paced.js");
    std::fs::write(&script, PACED).expect("write the script");
    let traced = |stderr: &str, name: &str| {
        stderr
            .lines()
            .any(|line| line.starts_with("[jit] summary trace") && line.contains(&format!("Loop at {name} pc")))
    };
    let (stdout, stderr) = trace_dump(&script);
    assert_eq!(stdout, "2428000 30000\n");
    assert!(stderr.contains("[jit] slow trip at pc"), "the slow count is refused: {stderr}");
    assert!(!traced(&stderr, "rare"), "the slowly counted loop is not traced: {stderr}");
    assert!(traced(&stderr, "hot"), "the loop counted in one call is traced: {stderr}");
    let (stdout, stderr) = trace_dump_with(&script, &[], &[("X2_JIT_TRIP_WINDOW", "0")]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stdout, "2428000 30000\n");
    assert!(traced(&stderr, "rare"), "without the window the loop is traced: {stderr}");
}

/// Both paths through `suspends` yield, but the body of `stays` can run as a native loop.
const SUSPENSIONS: &str = "\
import { events, opt } from 'x2:jit';
opt('noentry', 'hotloop=4', 'hotexit=2');

function* suspends(n) {
    for (let i = 0; i < n; ++i) {
        if (i & 1) yield i + 1;
        else yield i;
    }
}
function* stays(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) sum += i & 3;
    yield sum;
}
function drive(g) {
    let sum = 0;
    for (let next; !(next = g.next()).done;) sum += next.value;
    return sum;
}

events();
console.log(drive(suspends(20000)), stays(20000).next().value);
const rows = events();
const fragment = rows.find(e => e.kind === 'abort' && e.reason === 'generator fragment');
if (!fragment || !fragment.text.startsWith('skip side trace')) {
    throw new Error('expected a refusal before recording');
}
if (rows.some(e => e.kind === 'start' && e.parent && e.code === fragment.code && e.pc === fragment.pc)) {
    throw new Error('the refused fragment was nevertheless recorded');
}
";

#[test]
fn side_paths_that_can_only_suspend_do_not_record() {
    let dir = scratch("suspensions");
    let script = dir.join("suspensions.js");
    std::fs::write(&script, SUSPENSIONS).expect("write the script");
    for flags in [["--baseline=off"], ["--baseline=on"]] {
        let (stdout, stderr) = trace_dump_with(&script, &flags, &[]);
        assert_eq!(stdout, "200000000 30000\n");
        assert!(
            stderr.lines().any(|line| line.starts_with("[jit] summary trace") && line.contains("Loop at stays pc")),
            "the generator's non-suspending loop was traced: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

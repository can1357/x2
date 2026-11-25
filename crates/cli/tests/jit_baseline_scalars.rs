//! Exact scalar templates must execute (not merely compile) and leave user protocols untouched.

use std::process::Command;

fn run(source: &str) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=off", "--baseline=always", "--jit-dump=trace", "-S", "-c", source])
        .output()
        .expect("run x2");
    let log = String::from_utf8(output.stderr).expect("stderr");
    assert!(output.status.success(), "{log}");
    (String::from_utf8(output.stdout).expect("stdout"), log)
}

#[test]
fn exact_scalars_stay_in_baseline() {
    let (out, log) = run(r#"
def divs(x, y): return +x, x % y, x // y
def truth(x): return not not x, not x, 1 if x else 0
def cmp(x, y): return x < y, x == y, x != y
def edges(x): return ~x, 2 < x, x < 2, 1 if 2 < x else 0
def member(k, d): return k in d, 'b' not in d, 1 if 'a' in d else 0
nan = float('nan')
text = ''.join(['界', '文'])
for _ in range(64):
    a = divs(5.5, -2), divs(-0.0, 3), divs(8.0, -2), divs(-1, 2.5)
    # dict(x=1), not a literal: a literal's values live inline behind its frozen template,
    # whose length the template leaves to the generic path.
    b = [truth(x) for x in (nan, -0.0, '', text, {}, dict(x=1))]
    c = cmp(nan, 0), cmp(2**100+1, float(2**100)), cmp(text, '界文'), cmp(True, 1)
    d = edges(-(2**46)), edges(3)
    e = member('a', {'a': 1}), member('a', {'b': 2})
print(a, b, c, d, e, sep='\n')
"#);
    assert_eq!(out, concat!(
        "((5.5, -0.5, -3.0), (-0.0, 0.0, -0.0), (8.0, -0.0, -4.0), (-1, 1.5, -1.0))\n",
        "[(True, False, 1), (False, True, 0), (False, True, 0), (True, False, 1), (False, True, 0), (True, False, 1)]\n",
        "((False, False, True), (False, False, True), (False, True, False), (False, True, False))\n",
        "((70368744177663, False, True, 0), (-4, True, False, 1))\n",
        "((True, True, 1), (False, False, 0))\n",
    ), "{log}");
    for name in ["divs", "truth", "cmp", "edges", "member"] {
        assert!(log.contains(&format!("[baseline] compile {name}:")), "{log}");
    }
    for op in ["POS", "INVERT", "BOOL", "NOT", "MODVV", "FLOORDIVVV", "CMP_LT", "CMP_EQ", "CMP_NE", "CMP_K", "BR_CMP_VK"] {
        assert!(!log.contains(&format!("[baseline] steps {op}:")), "unexpected dispatch of {op}:\n{log}");
    }
}

#[test]
fn hot_functions_keep_their_floor_when_entry_traces_install() {
    let source = r#"
def leaf(x): return x + 3 if isinstance(x, int) else len(x)
def caller(x): return leaf(x) + leaf(x)
def scan(values): return sum(map(caller, values))
a = list(range(128))
b = [x if x % 5 else 'data' for x in a]
print(sum(scan(a) for _ in range(60)), sum(scan(b) for _ in range(60)))
"#;
    let out = Command::new(env!("CARGO_BIN_EXE_x2")).args([
        "--jit=on", "--baseline=on", "--baseline-hotfunc=4", "--hot-func=16",
        "--jit-hotloop=4", "--jit-dump=trace", "-S", "-c", source,
    ]).env("PYTHONHASHSEED", "0").output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    assert_eq!(out.stdout, b"1021440 829560\n");
    assert!(log.contains("[baseline] compile leaf:") && log.contains("Entry at leaf"), "{log}");
    let counts = log.lines().filter_map(|line| line.strip_prefix("[baseline] trace transfers: "))
        .flat_map(|row| row.split_whitespace().filter_map(|word| word.parse::<u64>().ok()))
        .collect::<Vec<_>>();
    assert!(counts.chunks_exact(2).any(|row| row[0] != 0 && row[1] != 0),
        "expected both compiled-to-trace entries and materialized trace-to-baseline exits: {log}");
}

#[test]
fn compiled_recursive_returns_train_stitch_traces() {
    let source = "\
def fib(n):
    if n < 2: return n
    return fib(n - 1) + fib(n - 2)
print(fib(24))
";
    let out = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--baseline=on", "--jit=on", "--jit-dump=trace", "-S", "-c", source])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    assert_eq!(out.stdout, b"46368\n");
    assert!(log.contains("[baseline] compile fib:"), "{log}");
    assert!(log.lines().filter(|row| row.contains("Stitch at fib pc")).count() >= 2,
            "both recursive calls must train their return continuations: {log}");
}

#[test]
fn full_baseline_area_readmits_later_hot_callbacks() {
    let script = r#"
def nested(fn): return fn()
def hot(x): return x + 1
def churn():
    for i in range(100):
        scope = {}
        exec(f'def f(x):\n    marker = {i}\n' + '    x = x * 2 - 1\n' * 48 + '    return x\n', scope)
        assert scope['f'](1) == 1
        assert sum(map(hot, range(16))) == 136
    return 12
nested(lambda: 0)
assert nested(churn) == 12
def late(x): return x + 1
print(sum(map(late, range(10000))))
"#;
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=off", "--baseline=always", "--baseline-maxmcode=1",
               "--jit-dump=trace", "-S", "-c", script])
        .output().expect("run baseline capacity test");
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    assert_eq!(output.stdout, b"50005000\n");
    assert!(log.lines().any(|line| line.contains("evict baseline (machine-code area full):")
        && line.split_whitespace().rev().nth(1).and_then(|n| n.parse::<usize>().ok())
            .is_some_and(|bytes| bytes < 1 << 20)), "expected a partial eviction:\n{log}");
    assert_eq!(log.matches("[baseline] compile hot:").count(), 1, "hot callback was discarded:\n{log}");
    assert!(log.contains("[baseline] entered late:"), "late code was not entered after eviction:\n{log}");
}

#[test]
fn misses_run_the_original_protocol_once() {
    let (out, log) = run(r#"
seen = []
class Hooks(int):
    def __gt__(self, left): seen.append('gt'); return 'rich'
    def __bool__(self): seen.append('bool'); raise ValueError
    def __pos__(self): seen.append('pos'); return 'positive'
    def __invert__(self): seen.append('invert'); return 'inverted'
    def __rmod__(self, left): seen.append('rmod'); return left

def compare(x): return 2 < x
def truth(x): return not x
def unary(x): return +x, ~x
def rem(x, y): return x % y
def quo(x, y): return x // y
for _ in range(64):
    compare(5); truth(0); unary(4); rem(3, 2.0); quo(3, 2.0)
x = Hooks(5)
print(compare(x), unary(x), rem(7, x))
try: truth(x)
except ValueError: pass
for fn in (rem, quo):
    try: fn(5.0, -0.0)
    except ZeroDivisionError: seen.append('zero')
print(seen)
"#);
    assert_eq!(out, "rich ('positive', 'inverted') 7\n['gt', 'pos', 'invert', 'rmod', 'bool', 'zero', 'zero']\n", "{log}");
    assert!(log.contains("[baseline] steps CMP_K: 0 generic, 1 template misses"), "{log}");
}

#[test]
fn literal_none_comparisons_follow_live_rich_methods() {
    let (out, log) = run(r#"
class Base: pass
class Child(Base): pass
def probe(x):
    return x == None, None == x, x != None, None != x, 1 if x == None else 0
x = Child()
for _ in range(64):
    assert probe(None) == (True, True, False, False, 1)
    assert probe(1) == probe(x) == (False, False, True, True, 0)
seen = []
def eq(self, other):
    seen.append('eq')
    return 'equal'
Base.__eq__ = eq
print(probe(x), seen)
Base.__ne__ = lambda self, other: []
print(probe(x))
del Base.__eq__
del Base.__ne__
print(probe(x))
"#);
    assert_eq!(out, concat!(
        "('equal', 'equal', False, False, 1) ['eq', 'eq', 'eq', 'eq', 'eq']\n",
        "('equal', 'equal', [], [], 1)\n",
        "(False, False, True, True, 0)\n"
    ), "{log}");
}

#[test]
fn small_delta_keeps_overflow_float_and_subclass_semantics() {
    let (out, log) = run(r#"
def up(x):
    x += 1
    return x
def down(x): return x - 1
def zero(x): return x + 0, x - 0
class N(int):
    def __iadd__(self, other): return 'iadd'
    def __sub__(self, other): return 'sub'
for _ in range(64):
    assert up(4) == 5 and down(9) == 8
print(up(2**46 - 1), down(-2**46), zero(-0.0), up(0.5), down(0.5), up(N(3)), down(N(3)))
"#);
    assert_eq!(out, "70368744177664 -70368744177665 (0.0, -0.0) 1.5 -0.5 iadd sub\n", "{log}");
}

#[test]
fn async_for_handles_inner_suspension_and_busy_generator() {
    let (out, log) = run(r#"
import sys
started = []
sys.set_asyncgen_hooks(firstiter=lambda g: started.append(g))
class Pause:
    def __await__(self):
        yield 'paused'
async def source():
    for i in range(64):
        if i == 50:
            await Pause()
        yield i
async def consume(g):
    total = 0
    async for value in g:
        total += value
    return total
for _ in range(32):
    g = source()
    consumer = consume(g)
    assert consumer.send(None) == 'paused' and g.ag_running
    try:
        g.__anext__().send(None)
    except RuntimeError:
        pass
    else:
        raise AssertionError('generator was not busy')
    try:
        consumer.send(None)
    except StopIteration as stop:
        assert stop.value == 2016
    else:
        raise AssertionError('generator did not exhaust')
    assert not g.ag_running
print(len(started))
"#);
    assert_eq!(out, "32\n", "{log}");
}

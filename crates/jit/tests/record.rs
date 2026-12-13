//! The IR recorder end to end: hot loops of small Python functions are recorded by the engine's
//! [`TraceRecorder`] (installed without a backend, so finished traces are kept, never run), and
//! every trace is checked: the verifier accepts it and its text dump parses back to the same IR;
//! the reference IR interpreter, running the plain trace on the loop frame as it was when the
//! recording started, leaves exactly the slots the interpreter left after the recorded
//! iteration; and the loop-optimised trace leaves the loop where iterating the plain trace
//! does, restoring the same frame.
#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use std::collections::HashMap;

use abi::Value;
use jit::Engine;
use jit::ir::interp::{self, Config, Env, ExitKind, Outcome, Width};
use jit::ir::{CallId, IrOp, dump, parse, verify};
use jit::record::{Finished, Link, TraceRecorder};
use objects::dict::{self, Dict};
use objects::{Gc, Name, intern};
use vm::jit_api::AnchorKind;
use vm::{Driver, Interpreter, VmConfig, VmThread, call, function};

const SOURCE: &str = concat!("\
def count(n):
    s = 0
    i = 0
    while i < n:
        s += i
        i += 1
    return s

def floats(n):
    x = 0.5
    i = 0
    while i < n:
        if i & 1:
            x = x * 1.5 - i
        else:
            x = x / 3.0 + 2
        i += 1
    return x

def branches(n, t):
    c = 0
    i = 0
    while i < n:
        if t:
            c -= 1
        if i % 3 == 0:
            c += i // 2
        i += 1
    return c

def identity(n):
    k = None
    m = 0
    i = 0
    while i < n:
        if k is None:
            m = m ^ i
        else:
            m = m - 1
        i = i + 1
    return m

def flip(n):
    t = True
    i = 0
    while i < n:
        t = not t
        i += 1
    return t

def helper(x):
    return x + 1

def returns_to_cell(n):
    gen = (helper(i + n) for i in range(6))
    return next(gen) + next(gen) + next(gen) + next(gen) + next(gen) + next(gen)

def inner(k):
    t = 0
    j = 0
    while j < k:
        t += j
        j += 1
    return t

def catches(n):
    d = {}
    t = 0
    i = 0
    while i < n:
        try:
            t += d[i]
        except KeyError:
            t += 5
        i += 1
    return t

def catches_named(n):
    d = {}
    t = 0
    i = 0
    while i < n:
        try:
            t += d[i]
        except KeyError as e:
            t += 5
        i += 1
    return t

def fib(n):
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)

def summed(n):
    t = 0
    for i in range(n):
        t += i
    return t

def enumerated(n):
    names = tuple(range(100, 100 + n))
    pairs = [(i, name) for i, name in enumerate(names)]
    return sum(i for i, _ in pairs) + sum(i for i, name in pairs if name == 100 + i)

def squares(n):
    for i in range(n):
        yield i * i

def consume(n):
    t = 0
    for x in squares(n):
        t += x
    return t

class Boom(Exception):
    pass

def failing(n, at):
    for i in range(n):
        if i == at:
            raise Boom(i)
        yield i

def fed(n):
    total = sum(squares(n))
    total += sum(x for x in range(n) if x % 3)
    total += int(sum(i * 0.1 for i in range(n)) * 1000)
    total += len(list(squares(n))) + len(tuple(squares(n)))
    total += len(set(i % 5 for i in range(n))) + len(dict((i, i) for i in range(n)))
    total += min(squares(n)) + max(squares(n))
    total += sorted(i * 7 % n for i in range(n))[n // 2]
    total += len(\"\".join(str(i) for i in range(n)))
    gen = squares(n)
    total += any(x > 50 for x in gen) + next(gen)
    total += all(x < 30 for x in gen) + next(gen)
    total += sum(sum(j for j in range(i)) for i in range(n))
    total += sum(x + 1 for x in squares(n))
    try:
        sum(failing(n, n // 2))
    except Boom as error:
        total += error.args[0]
    try:
        sum((i if i < n // 3 else \"x\") for i in range(n))
    except TypeError:
        total += 1000
    return total

def float_sum_big(n):
    return sum(i * 0.1 + (1e16 if i % 7 == 3 else 0.0) - (1e16 if i % 7 == 4 else 0.0) for i in range(n))

def float_sum_start(n):
    return sum((i * 0.5 + 0.1 for i in range(n)), 0.25)

def float_sum_mixed(n):
    return sum(i * 0.1 if i % 3 else i for i in range(n))

def float_then_list(n):
    return sum(list(i * 0.1 for i in range(n))) + sum(i for i in range(n))

def term_at(v, i):
    return v[i]

def float_sum_edge(with_terms):
    v = [0.0] * 603
    if with_terms:
        a = -float.fromhex('0x1.8p+971')
        b = float.fromhex('0x1.fffffffffffffp+1023')
        v[300] = a
        v[301] = b
        v[302] = -(a + b)
    return sum(term_at(v, i) for i in range(len(v)))


def varargs(*xs):
    return len(xs)

ROW = list(range(20))

def stitched(n):
    t = 0
    i = 0
    while i < n:
        t += varargs(*ROW)
        t += i * 3
        i += 1
    return t

def outer_calls(n):
    s = 0
    i = 0
    while i < n:
        s += inner(20)
        i += 1
    return s

def calls(n):
    i = 0
    while i < n:
        i = helper(i)
    return i

class Ping:
    def run(self, x):
        return varargs(*ROW) + x

class Pong:
    def run(self, x):
        return varargs(*ROW) * x

def warm():
    return Ping().run(1) + Pong().run(2)

def ping_run():
    return Ping.run

def pong_run():
    return Pong.run

def poly_function():
    return poly

def poly(n):
    tasks = (Ping(), Pong())
    t = 0
    i = 0
    while i < n:
        t += tasks[i & 1].run(i)
        i += 1
    return t

def evens(n):
    for i in range(n):
        if i % 2 == 0:
            yield i

def doubled(n):
    for x in evens(n):
        yield x * 2

def pipeline(n):
    t = 0
    for y in doubled(n):
        t += y
    return t

def walk(node, out):
    out.append(node[0])
    for child in node[1]:
        walk(child, out)

def tree(depth, width):
    if depth == 0:
        return (0, [])
    return (depth, [tree(depth - 1, width) for _ in range(width)])

def walked(n, depth, width):
    t = tree(depth, width)
    total = 0
    for _ in range(n):
        out = []
        walk(t, out)
        total += len(out) * 1000 + sum(out)
    return total

def mod_numbers(n):
    for i in range(n):
        yield i % 997

def expand_pairs(values):
    for value in values:
        yield from (value, value + 1)

def thirds(values):
    for value in values:
        if value % 3:
            yield value

def staged(n):
    source = mod_numbers(n)
    shifted = (value + 2 for value in source if value % 2)
    total = 0
    for value in (v * v for v in thirds(expand_pairs(shifted))):
        total += value
    return total

def pairs(n):
    for v in range(n):
        yield from (v, v + 1)

def paired(n):
    t = 0
    for y in pairs(n):
        t += y
    return t

def leaves(n):
    yield from evens(n)

def delegated(n):
    t = 0
    for y in leaves(n):
        t += y
    return t

class Signal(Exception):
    pass

def deepest(v):
    raise Signal(v)

def middle(v):
    return deepest(v)

def caught_deep(n):
    t = 0
    for i in range(n):
        try:
            middle(i % 7)
        except Signal as e:
            tb = e.__traceback__
            while tb is not None:
                t += tb.tb_lineno - tb.tb_frame.f_code.co_firstlineno + len(tb.tb_frame.f_locals)
                tb = tb.tb_next
            t += e.args[0]
    return t

def above(n):
    s = 2**50
    for i in range(n):
        s += i
    return s

def lcg(seed):
    while True:
        seed = (seed * 3877 + 29573) % 139968
        yield seed

def stepped(n):
    step = lcg(42).__next__
    t = 0
    for _ in range(n):
        t += step() % 7
    return t

def branchy(limit):
    i = 0
    while True:
        i += 1
        if i % 3 == 0:
            yield -i
        elif i % 7 == 0:
            yield i * 2
        elif i > limit:
            return i
        else:
            yield i

def stepped_until(n):
    step = branchy(n).__next__
    t = 0
    try:
        while True:
            t += step()
    except StopIteration as stop:
        t += stop.value * 1000
    return t

def stepped_many(n):
    steps = (squares(n).__next__, evens(2 * n).__next__, iter(range(n)).__next__)
    t = 0
    for _ in range(n):
        for step in steps:
            t += step()
    return t

import bisect

def searched(n, probs):
    find = bisect.bisect
    left = bisect.bisect_left
    seed = 42
    t = 0
    for _ in range(n):
        seed = (seed * 3877 + 29573) % 139968
        x = seed / 139968.0
        t += find(probs, x) * 5 + left(probs, x)
    return t

def searched_table(kind):
    table = [0.25, 0.5, 0.5, 1.0]
    if kind == 1:
        return tuple(table)
    if kind == 2:
        table[3] = 1
    return table

def joined(n):
    jn = \"-\".join
    parts = [\"a\"] * 12
    t = 0
    for j in range(n):
        parts[j % 12] = \"bc\"[j & 1]
        t += len(jn(parts))
    return t

def bisect_table(kind):
    if kind == 0:
        return [0.25, 0.5, 0.5, 1.0]
    if kind == 1:
        return tuple([i / 15 for i in range(1, 16)])
    if kind == 2:
        return [i / 4 for i in range(40)]
    if kind == 3:
        return [1, 1, 1, 2, 2, 5, 9]
    if kind == 4:
        return list(range(0, 100, 2))
    if kind == 5:
        return [-0.0, 0.0, -0.0, 1.0]
    if kind == 6:
        return [0.25, 0.5, 1, 1.5]
    return [float('nan'), 0.5, 1.0]

def bisect_keys():
    return [0.3, 1, 0, -0.0, 0.0, 0.5, 2, float('nan'), 1.0, -5, 0.25, 99, 1.5, 9]

def searched_all(n, table):
    keys = bisect_keys()
    find = bisect.bisect
    left = bisect.bisect_left
    t = 0
    for i in range(n):
        x = keys[i % 14]
        t = (t * 31 + find(table, x) * 7 + left(table, x)) % 1000003
    return t

def searched_one(n, table, k):
    x = bisect_keys()[k]
    find = bisect.bisect
    left = bisect.bisect_left
    t = 0
    for i in range(n):
        t += find(table, x) * 64 + left(table, x)
    return t

def searched_growing(n):
    table = [0.5]
    t = 0
    for i in range(n):
        if len(table) < 40:
            table.append(table[-1] + 0.5)
        x = (i * 7 % 50) * 0.5
        t = (t * 31 + bisect.bisect(table, x) * 64 + bisect.bisect_left(table, x)) % 1000003
    return t

def searched_mixed(n):
    tables = [[0.5], [0.25, 0.5, 0.5, 1.0], [i / 15 for i in range(1, 16)], [i / 31 for i in range(31)],
              [0.1, 0.2], [i / 7 for i in range(1, 8)]]
    t = 0
    for i in range(n):
        table = tables[i % 6]
        x = (i * 7919 % 1000) / 1000
        t = (t * 31 + bisect.bisect(table, x) * 64 + bisect.bisect_left(table, x)) % 1000003
    return t

def insorted(n):
    a = []
    b = []
    for i in range(n):
        bisect.insort(a, i * 37 % 101)
        bisect.insort_left(b, i * 37 % 101 * 0.5)
    t = 0
    for i, x in enumerate(a):
        t = (t * 31 + x * i + int(b[i] * 2)) % 1000003
    return t
", include_str!("data/fresh_lambda_frames.py"));

/// The plain dump of `count`'s trace (before the loop optimisation): header at word 4
/// (`IADDVV r1, r1, r2`), latch at word 6 (`BR_CMP_VV r2, r0, LT -> 4`); slots r0 `n`, r1 `s`,
/// r2 `i`. The counted latch is far from its bound, so the recorder records a strip group of
/// four iterations (jit.md §11), each latch still guarded, one poll for the group.
const COUNT_PLAIN: &str = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > int SLOAD #2 #0x1
0004 > int ADDOV 0003 0002
snap 1 ins 0005 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 ]
0005 > int ADDOV 0003 K004
snap 2 ins 0006 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0005 ]
0006 > int SLOAD #0 #0x1
snap 3 ins 0007 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0004 2:0005 ]
0007 > nil GT 0006 0005
snap 4 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0005 ]
0008 > int ADDOV 0005 0004
snap 5 ins 0009 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0008 2:0005 ]
0009 > int ADDOV 0005 K004
snap 6 ins 0010 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0008 2:0009 ]
0010 > nil LT 0009 0006
snap 7 ins 0011 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0008 2:0009 ]
0011 > int ADDOV 0009 0008
snap 8 ins 0012 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0011 2:0009 ]
0012 > int ADDOV 0009 K004
snap 9 ins 0013 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0011 2:0012 ]
0013 > nil LT 0012 0006
snap 10 ins 0014 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0011 2:0012 ]
0014 > int ADDOV 0012 0011
snap 11 ins 0015 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0014 2:0012 ]
0015 > int ADDOV 0012 K004
snap 12 ins 0016 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0014 2:0015 ]
0016 > nil LT 0015 0006
snap 13 ins 0017 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0014 2:0015 ]
0017 > nil POLL
";

/// The dump of `count`'s trace: the four recorded iterations as the pre-roll, `LOOP`, the
/// four-iteration body ending in the poll, the `PHI`s of `s` and `i`. Narrowing
/// (`opt::narrow`) drops the overflow check of every `i + 1` after a latch: `i < n` held, so
/// `i + 1 <= n` stays in the int range.
const COUNT_IR: &str = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > int SLOAD #2 #0x1
0004 > int ADDOV 0003 0002
snap 1 ins 0005 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 ]
0005 > int ADDOV 0003 K004
snap 2 ins 0006 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0005 ]
0006 > int SLOAD #0 #0x1
snap 3 ins 0007 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0004 2:0005 ]
0007 > nil GT 0006 0005
snap 4 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0005 ]
0008 > int ADDOV 0005 0004
snap 5 ins 0009 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0008 2:0005 ]
0009 int ADD 0005 K004
snap 6 ins 0010 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0008 2:0009 ]
0010 > nil LT 0009 0006
snap 7 ins 0011 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0008 2:0009 ]
0011 > int ADDOV 0009 0008
snap 8 ins 0012 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0011 2:0009 ]
0012 int ADD 0009 K004
snap 9 ins 0013 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0011 2:0012 ]
0013 > nil LT 0012 0006
snap 10 ins 0014 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0011 2:0012 ]
0014 > + int ADDOV 0012 0011
snap 11 ins 0015 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0014 2:0012 ]
0015 + int ADD 0012 K004
snap 12 ins 0016 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0014 2:0015 ]
0016 > nil LT 0015 0006
snap 13 ins 0017 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0014 2:0015 ]
0017 > nil LOOP
0018 > int ADDOV 0015 0014
snap 14 ins 0019 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0018 2:0015 ]
0019 int ADD 0015 K004
snap 15 ins 0020 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0018 2:0019 ]
0020 > nil LT 0019 0006
snap 16 ins 0021 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0018 2:0019 ]
0021 > int ADDOV 0019 0018
snap 17 ins 0022 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0021 2:0019 ]
0022 int ADD 0019 K004
snap 18 ins 0023 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0021 2:0022 ]
0023 > nil LT 0022 0006
snap 19 ins 0024 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0021 2:0022 ]
0024 > int ADDOV 0022 0021
snap 20 ins 0025 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0024 2:0022 ]
0025 int ADD 0022 K004
snap 21 ins 0026 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0024 2:0025 ]
0026 > nil LT 0025 0006
snap 22 ins 0027 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0024 2:0025 ]
0027 > + int ADDOV 0025 0024
snap 23 ins 0028 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0027 2:0025 ]
0028 + int ADD 0025 K004
snap 24 ins 0029 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0027 2:0028 ]
0029 > nil LT 0028 0006
snap 25 ins 0030 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0027 2:0028 ]
0030 > nil POLL
0031 int PHI 0014 0027
0032 int PHI 0015 0028
";

/// The configuration: JIT on, loops hot after a few iterations.
fn config(driver: Driver) -> VmConfig {
    VmConfig {
        driver,
        jit: true,
        hot: true,
        jit_hotloop: 3,
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    }
}

/// An interpreter with an engine, after running [`SOURCE`] as a module.
struct Fixture {
    /// The interpreter.
    interpreter: Box<Interpreter>,
    /// The module's globals.
    globals: Value,
}

/// The pending exception, as text.
fn pending(vm: &mut VmThread) -> String {
    let exception = vm.rt.take_exception();
    format!("{exception:?}")
}

impl Fixture {
    /// Starts an interpreter, registers an engine whose recorder has no backend and runs
    /// [`SOURCE`].
    fn new(driver: Driver) -> Self {
        Self::with(config(driver))
    }

    /// As [`Self::new`] with `config`.
    fn with(config: VmConfig) -> Self {
        Self::start(config, false)
    }

    /// As [`Self::new`] with the engine's compile backend: traces are installed and run.
    fn compiled(driver: Driver) -> Self {
        Self::start(config(driver), true)
    }

    /// Starts an interpreter with `config` and an engine, compiling traces when `compiled`.
    fn start(config: VmConfig, compiled: bool) -> Self {
        let mut interpreter =
            Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
        let vm = interpreter.main_context_mut();
        // The tests' functions call builtins (`range`, `enumerate`, `KeyError`, ...).
        builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
        // Without a backend finished traces are kept for the tests, never run.
        assert!(
            if compiled {
                jit::install(vm)
            } else {
                jit::engine::install_without_backend(vm)
            },
            "the configuration asks for an engine"
        );
        let unit = vm::source::compile(
            vm,
            SOURCE.as_bytes(),
            "<record>",
            &compiler::Options::default(),
        )
        .unwrap_or_else(|_| panic!("compile: {}", pending(vm)));
        let code = vm.load_code(&unit).expect("load");
        let globals = dict::new(&mut vm.rt).expect("globals");
        let namespace = Gc::<Dict>::downcast(globals).expect("dict");
        let key = vm.rt.name(Name::DunderName);
        let name = intern::intern_static(&mut vm.rt, "__record_test__").expect("name");
        dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
        let builtins = vm.builtins();
        let module = function::new(vm, code, globals, builtins).expect("module function");
        call::run_with_locals(vm, module, globals)
            .unwrap_or_else(|_| panic!("run: {}", pending(vm)));
        // Start-up code recorded meanwhile is not the tests'.
        let mut fixture = Self {
            interpreter,
            globals,
        };
        if !compiled {
            fixture.recorder().take_finished();
        }
        fixture
    }

    /// Calls the module function `name` with `args`.
    fn call(&mut self, name: &'static str, args: &[Value]) -> Value {
        let namespace = Gc::<Dict>::downcast(self.globals).expect("dict");
        let key =
            intern::intern_static(&mut self.interpreter.main_context_mut().rt, name).expect("key");
        let function = dict::lookup(&mut self.interpreter.main_context_mut().rt, namespace, key)
            .expect("lookup")
            .expect("defined");
        call::call_python(
            self.interpreter.main_context_mut(),
            function,
            args,
            Value::NONE,
        )
        .unwrap_or_else(|_| panic!("{name}: {}", pending(self.interpreter.main_context_mut())))
    }

    /// The engine's recorder.
    fn recorder(&mut self) -> &TraceRecorder {
        // SAFETY: the interpreter, and so its engine, lives as long as the fixture.
        let engine = unsafe { Engine::of(self.interpreter.main_context_mut()) }
            .expect("an engine is registered");
        engine
            .compiler()
            .expect("the recorder is registered")
            .as_any()
            .downcast_ref::<TraceRecorder>()
            .expect("the compiler is the trace recorder")
    }
}

/// An immediate int.
const fn int(value: i64) -> Value {
    Value::int(value).expect("immediate")
}

/// The loop frame of a replay: slots at `BASE`, the thread's poll word at `TH + 16`.
struct Frame {
    /// Slot values by slot number.
    slots: HashMap<u64, u64>,
}

/// Where the replayed frame's slot 0 is.
const BASE: u64 = 0x1000_0000;
/// Where the replayed thread is.
const TH: u64 = 0x2000_0000;

impl Env for Frame {
    fn load(&mut self, addr: u64, _width: Width) -> u64 {
        if addr == TH + 16 {
            return 0;
        }
        assert!(
            addr >= BASE && (addr - BASE) % 8 == 0,
            "load outside the frame: {addr:#x}"
        );
        *self
            .slots
            .get(&((addr - BASE) / 8))
            .unwrap_or_else(|| panic!("load of an unknown slot at {addr:#x}"))
    }

    fn store(&mut self, addr: u64, _width: Width, bits: u64) {
        assert!(
            addr >= BASE && (addr - BASE) % 8 == 0,
            "store outside the frame: {addr:#x}"
        );
        self.slots.insert((addr - BASE) / 8, bits);
    }

    fn alloc(&mut self, op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        panic!("{} in a replayed trace", op.name())
    }

    fn call(&mut self, id: CallId, _args: &[u64]) -> u64 {
        panic!("helper call {} in a replayed trace", id.0)
    }

    fn step(&mut self, pc: u32) {
        panic!("CALLG at pc {pc} in a replayed trace")
    }

    fn barrier(&mut self, _owner: u64) {}
}

/// Checks `buf`: it verifies and its dump parses back to the same IR.
fn check_ir(buf: &jit::ir::IrBuf) {
    verify::verify(buf, Some(jit::helpers::table()))
        .unwrap_or_else(|error| panic!("verify: {error:?}\n{}", dump::dump(buf)));
    let text = dump::dump(buf);
    let parsed = parse::parse(&text).unwrap_or_else(|error| panic!("parse: {error:?}\n{text}"));
    assert_eq!(dump::dump(&parsed), text, "dump and parse round trip");
}

/// Runs `buf` once on `frame`, for at most `max_iterations` back edges.
fn replay(buf: &jit::ir::IrBuf, frame: &mut Frame, max_iterations: u64) -> Outcome {
    let config = Config {
        base: BASE,
        th: TH,
        max_iterations,
    };
    interp::run(buf, frame, &config)
        .unwrap_or_else(|error| panic!("replay: {error}\n{}", dump::dump(buf)))
}

/// The frame of `slots`.
fn frame_of(slots: &[u64]) -> Frame {
    Frame {
        slots: slots
            .iter()
            .enumerate()
            .map(|(slot, &bits)| (slot as u64, bits))
            .collect(),
    }
}

/// Writes the values `exit` restores into `frame`.
fn restore(frame: &mut Frame, exit: &interp::Exit) {
    for slot in &exit.slots {
        frame.slots.insert(u64::from(slot.slot), slot.bits);
    }
}

/// Back edges a differential replay allows.
const LIMIT: u64 = 2000;

/// Checks `trace`: both its IRs verify and round-trip through text; replaying the plain trace
/// on the frame the recording started from leaves the fixed slots as the interpreter left them
/// after the recorded iteration; and the looping trace leaves the loop where iterating the
/// plain trace leaves it, restoring the same frame.
fn check(trace: &Finished) {
    check_ir(&trace.ir);
    check_ir(&trace.plain);
    let plain = &trace.plain;
    let runtime = |r| {
        let op = plain.op(r);
        op == IrOp::CALLG
            || op.is_call()
            || matches!(
                op,
                IrOp::XLOAD | IrOp::FLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::NEWOBJ
            )
    };
    if plain.inst_refs().any(runtime) {
        // Helper calls, interpreter steps and heap objects need the runtime: no replay.
        return;
    }
    let text = dump::dump(plain);
    let nlocals = trace.start.code.nlocals();
    let mut frame = frame_of(&trace.entry_slots);
    let Outcome::Exit(exit) = replay(plain, &mut frame, 1) else {
        panic!("the replay of a trace without LOOP ends through its last snapshot");
    };
    assert_eq!(
        exit.kind,
        ExitKind::End,
        "no guard fails on the recorded values\n{text}"
    );
    restore(&mut frame, &exit);
    for slot in 0..nlocals {
        assert_eq!(
            frame.slots.get(&(slot as u64)).copied(),
            trace.exit_slots.get(slot).copied(),
            "slot {slot} after one iteration\n{text}"
        );
    }
    if trace.loop_error.is_some() {
        assert_eq!(
            dump::dump(&trace.ir),
            text,
            "a trace whose loop failed stays plain"
        );
        return;
    }
    // Iterating the plain trace: one iteration per run, until a guard leaves the loop.
    let mut expected = frame_of(&trace.entry_slots);
    let mut left = None;
    for _ in 0..=LIMIT {
        let Outcome::Exit(exit) = replay(plain, &mut expected, 1) else {
            panic!("a plain trace does not loop");
        };
        restore(&mut expected, &exit);
        if exit.kind != ExitKind::End {
            left = Some(exit.pc);
            break;
        }
    }
    // The looping trace: the pre-roll and up to `LIMIT` body runs.
    let mut got = frame_of(&trace.entry_slots);
    let looped_left = match replay(&trace.ir, &mut got, LIMIT) {
        Outcome::Exit(exit) => {
            restore(&mut got, &exit);
            Some(exit.pc)
        }
        Outcome::Limit { .. } => None,
    };
    assert_eq!(
        looped_left,
        left,
        "where the loop is left\n{}",
        dump::dump(&trace.ir)
    );
    if left.is_some() {
        for slot in 0..nlocals {
            let slot = slot as u64;
            assert_eq!(
                got.slots.get(&slot),
                expected.slots.get(&slot),
                "slot {slot} at the loop exit\n{}",
                dump::dump(&trace.ir)
            );
        }
    }
}

/// Runs `name(args)` and returns the traces the recorder finished meanwhile.
fn record(fixture: &mut Fixture, name: &'static str, args: &[Value]) -> Vec<Finished> {
    fixture.call(name, args);
    fixture.recorder().take_finished()
}

#[test]
fn integer_loop_records_the_documented_ir() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(driver);
        let traces = record(&mut fixture, "count", &[int(100)]);
        let first = traces.first().expect("the loop was recorded");
        assert_eq!(dump::dump(&first.plain), COUNT_PLAIN, "{driver:?}");
        assert_eq!(dump::dump(&first.ir), COUNT_IR, "{driver:?}");
        assert_eq!(first.loop_error, None);
        for trace in &traces {
            check(trace);
        }
        assert!(!fixture.recorder().recording());
    }
}

#[test]
fn float_arithmetic_and_truth_tests_replay_exactly() {
    let mut fixture = Fixture::new(Driver::Threaded);
    let traces = record(&mut fixture, "floats", &[int(200)]);
    assert!(!traces.is_empty(), "the loop was recorded");
    for trace in &traces {
        check(trace);
        let text = dump::dump(&trace.ir);
        assert!(text.contains(" flt "), "float operations in\n{text}");
    }
}

#[test]
fn branches_on_constants_and_python_division_replay_exactly() {
    let mut fixture = Fixture::new(Driver::Match);
    for flag in [Value::TRUE, Value::FALSE] {
        let traces = record(&mut fixture, "branches", &[int(300), flag]);
        assert!(!traces.is_empty(), "the loop was recorded");
        for trace in &traces {
            check(trace);
            let text = dump::dump(&trace.ir);
            assert!(text.contains("UMULH"), "reciprocal modulo in\n{text}");
        }
    }
}

#[test]
fn identity_tests_and_bitwise_operations_replay_exactly() {
    let mut fixture = Fixture::new(Driver::Threaded);
    let traces = record(&mut fixture, "identity", &[int(200)]);
    assert!(!traces.is_empty(), "the loop was recorded");
    for trace in &traces {
        check(trace);
        assert!(dump::dump(&trace.ir).contains("BXOR"));
    }
}

/// An accumulator holding a big int within 64 bits loops on an `i64` (`ADDOV` on `i64`) with
/// no allocating helper.
#[test]
fn wide_accumulators_loop_on_i64() {
    let (name, start) = ("above", 1_i64 << 50);
    let mut fixture = Fixture::new(Driver::Threaded);
    let traces = record(&mut fixture, name, &[int(300)]);
    let looping = traces
        .iter()
        .map(|trace| dump::dump(&trace.ir))
        .find(|text| text.contains("LOOP"))
        .expect("a looping trace");
    assert!(
        looping.contains("i64 ADDOV"),
        "{name}: wide add in\n{looping}"
    );
    assert!(
        !looping.contains("CALLA"),
        "{name}: no allocating helper in\n{looping}"
    );
    let result = fixture.call(name, &[int(300)]);
    assert_eq!(
        objects::int::to_i64(result),
        Some(start + 300 * 299 / 2),
        "{name}"
    );
}

/// A bool that flips every iteration is a type instability after one iteration (`true` at the
/// loop's start, `false` at its end): the recording goes on through the header for a second
/// iteration (ADR 0090), after which the types match and the trace loops over both.
#[test]
fn a_flipping_bool_loops_over_two_iterations() {
    let mut fixture = Fixture::new(Driver::Threaded);
    let traces = record(&mut fixture, "flip", &[int(101)]);
    assert!(!traces.is_empty(), "the loop was recorded");
    for trace in &traces {
        check(trace);
        assert!(trace.loop_error.is_none(), "{}", dump::dump(&trace.ir));
        assert_eq!(trace.link, Link::Loop);
    }
    assert_eq!(fixture.call("flip", &[int(7)]), Value::FALSE);
}

/// A Python call in the loop is inlined (jit-ir.md §5.7): no `CALLG`, the callee's guard has a
/// snapshot with its frame marker, and the replays match.
#[test]
fn a_python_call_in_the_loop_is_inlined() {
    let mut fixture = Fixture::new(Driver::Threaded);
    let traces = record(&mut fixture, "calls", &[int(100)]);
    assert!(
        !traces.is_empty(),
        "the loop was recorded: {:?}",
        fixture.recorder().aborts()
    );
    for trace in &traces {
        check(trace);
        let ir = &trace.plain;
        assert!(
            !ir.inst_refs().any(|r| ir.op(r) == IrOp::CALLG),
            "{}",
            dump::dump(ir)
        );
        let framed = (0..ir.snaps().len()).any(|n| {
            ir.snaps()[n].depth == 1 && ir.snap_entries(n as u32).iter().any(|e| e.is_frame())
        });
        assert!(framed, "a snapshot inside the callee\n{}", dump::dump(ir));
        assert!(trace.max_frames >= 1);
    }
    assert_eq!(fixture.call("calls", &[int(57)]), int(57));
}

/// A callee whose loop runs past `LOOP_UNROLL` iterations cannot be inlined (a short counted
/// one is unrolled, ADR 0161): the recording rolls back to the call and ends the trace before
/// it (`LJ_TRLINK_STITCH`), whose tail exits to the interpreter to run the call.
#[test]
fn a_call_that_cannot_be_inlined_ends_the_trace_with_a_stitch() {
    let mut fixture = Fixture::new(Driver::Threaded);
    assert_eq!(fixture.call("outer_calls", &[int(200)]), int(200 * 190));
    let traces = fixture.recorder().take_finished();
    let stitched = traces
        .iter()
        .find(|trace| matches!(trace.link, Link::Stitch(_)));
    let stitched = stitched.unwrap_or_else(|| {
        panic!(
            "a trace stitched before the call: {:?}",
            fixture.recorder().aborts()
        )
    });
    check(stitched);
    let ir = &stitched.plain;
    assert!(
        !ir.inst_refs().any(|r| ir.op(r) == IrOp::CALLG),
        "the call is not run in the trace\n{}",
        dump::dump(ir)
    );
    assert_eq!(fixture.call("outer_calls", &[int(7)]), int(7 * 190));
}

/// An exception raised and caught in the loop frame is recorded through its handler. The dict
/// miss raises natively. With `except KeyError:` (nothing can observe the exception) the raise
/// is elided: the trace has the lookup's guards only, no exception built, no `raise_caught`
/// (jit.md §11 "Elided exceptions"). With `except KeyError as e:` it is built (`raised_by`)
/// and raised to the handler (`raise_caught`). Neither has a `CALLG`; both give the
/// interpreter's results compiled.
#[test]
fn an_exception_caught_in_the_loop_is_recorded_through_its_handler() {
    let raise_caught = "call:raise_caught";
    let raised_by = "call:raised_by";
    let lookup = "call:dict_lookup";
    for (name, elided) in [("catches", true), ("catches_named", false)] {
        let mut fixture = Fixture::new(Driver::Threaded);
        assert_eq!(fixture.call(name, &[int(100)]), int(500), "{name}");
        let traces = fixture.recorder().take_finished();
        let aborts = fixture.recorder().aborts();
        assert!(
            !aborts.iter().any(|&(_, reason)| reason == "exception"),
            "{name}: {aborts:?}"
        );
        assert!(
            !traces.is_empty(),
            "{name}: the handler path was recorded: {aborts:?}"
        );
        for trace in &traces {
            check(trace);
            let ir = &trace.plain;
            assert!(
                !ir.inst_refs().any(|r| ir.op(r) == IrOp::CALLG),
                "{name}: {}",
                dump::dump(ir)
            );
        }
        let texts: Vec<String> = traces
            .iter()
            .map(|trace| dump::dump(&trace.plain))
            .collect();
        let raising = texts.iter().any(|text| text.contains(lookup));
        assert!(raising, "{name}: a trace records the dict miss");
        let built = texts
            .iter()
            .any(|text| text.contains(raise_caught) && text.contains(raised_by));
        assert_eq!(
            built, !elided,
            "{name}: the exception is built only when observable"
        );
        assert_eq!(fixture.call(name, &[int(9)]), int(45), "{name}");
        let mut compiled = Fixture::compiled(Driver::Threaded);
        for _ in 0..4 {
            assert_eq!(
                compiled.call(name, &[int(300)]),
                int(1500),
                "{name} compiled"
            );
        }
    }
}

/// The configuration with function entries hot after a few calls.
fn entry_config() -> VmConfig {
    VmConfig {
        hot_func: 4,
        ..config(Driver::Threaded)
    }
}

/// The entry traces of `traces` (anchored at a function's `ENTER`).
fn entry_traces(traces: &[Finished]) -> Vec<&Finished> {
    traces
        .iter()
        .filter(|trace| trace.start.kind == AnchorKind::Entry)
        .collect()
}

/// A recursive function's entry trace inlines its own call below the unroll depth and links
/// back to its own entry at it (up-recursion): the last snapshot is at word 1 of a new frame,
/// `UPREC_DEPTH` frames above the root.
#[test]
fn a_recursive_function_records_an_up_recursion_link() {
    let mut fixture = Fixture::with(entry_config());
    assert_eq!(fixture.call("fib", &[int(15)]), int(610));
    let traces = fixture.recorder().take_finished();
    let entries = entry_traces(&traces);
    let uprec = entries
        .iter()
        .find(|trace| trace.link == Link::UpRec)
        .unwrap_or_else(|| panic!("an up-recursion trace: {:?}", fixture.recorder().aborts()));
    check_ir(&uprec.ir);
    let last = uprec.ir.snaps().last().expect("a final snapshot");
    assert_eq!(last.pc, 1, "the final snapshot is at the callee's word 1");
    assert_eq!(
        usize::from(last.depth),
        jit::record::UPREC_DEPTH,
        "{}",
        dump::dump(&uprec.ir)
    );
    assert!(uprec.max_frames >= 1);
    assert_eq!(fixture.call("fib", &[int(10)]), int(55));
}

#[test]
fn return_link_keeps_a_callers_closure_cells() {
    let mut fixture = Fixture::with(entry_config());
    for n in [5, 10, 50] {
        assert_eq!(fixture.call("returns_to_cell", &[int(n)]), int(6 * n + 21));
    }
    let traces = fixture.recorder().take_finished();
    let (trace, caller) = traces
        .iter()
        .find_map(|trace| match trace.link {
            Link::DownExit { code, .. } if !code.cells().is_empty() => Some((trace, code)),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "no linked return to a caller with cells: {:?}",
                fixture.recorder().aborts()
            )
        });
    let resume = trace.ir.snaps().last().expect("return snapshot").pc;
    assert_eq!(caller.canon()[resume as usize].op(), Some(abi::Op::YIELD));
}

#[test]
fn compiled_return_preserves_closure_cells_for_each_activation() {
    let mut compiled = Fixture::start(entry_config(), true);
    for n in 0..32 {
        assert_eq!(compiled.call("returns_to_cell", &[int(n)]), int(6 * n + 21));
    }
}

/// An entry trace stops at the first loop header of its frame (`Link::Stop`), and none of its
/// snapshots is at word 0.
#[test]
fn an_entry_trace_stops_at_its_loop() {
    let mut fixture = Fixture::with(entry_config());
    for n in 0..8 {
        fixture.call("summed", &[int(n)]);
    }
    assert_eq!(fixture.call("summed", &[int(10)]), int(45));
    let traces = fixture.recorder().take_finished();
    let entries = entry_traces(&traces);
    assert!(
        !entries.is_empty(),
        "an entry trace: {:?}",
        fixture.recorder().aborts()
    );
    for trace in entries {
        check_ir(&trace.ir);
        assert!(
            matches!(trace.link, Link::Stop | Link::Return),
            "{:?}",
            trace.link
        );
        assert!(
            trace.ir.snaps().iter().all(|snap| snap.pc != 0),
            "{}",
            dump::dump(&trace.ir)
        );
    }
}

/// A loop unpacking the tuple its previous iteration built (`enumerate`'s rows): the counter
/// the body reads through load forwarding is loop-carried and gets its `PHI` (the `--jit-stress`
/// `re` miscompile: `i` stuck at the pre-roll's value).
#[test]
fn compiled_enumerate_rows_carry_their_counter() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::compiled(driver);
        for n in [3, 40, 200] {
            let triangle = n * (n - 1) / 2;
            assert_eq!(
                fixture.call("enumerated", &[int(n)]),
                int(2 * triangle),
                "{driver:?}"
            );
        }
    }
}

/// A `for` loop over a generator records the generator's body up to its `YIELD` into the
/// consumer's trace (jit-ir.md §5.8): snapshots inside the body carry a generator marker.
#[test]
fn a_generator_body_is_recorded_into_its_consumer() {
    let mut fixture = Fixture::new(Driver::Threaded);
    assert_eq!(fixture.call("consume", &[int(100)]), int(328_350));
    let traces = fixture.recorder().take_finished();
    let inlined = traces.iter().find(|trace| {
        let ir = &trace.ir;
        (0..ir.snaps().len()).any(|n| jit::ir::snap::records(ir.snap_entries(n as u32)).any(|(_, e)| e.is_gen()))
    });
    let inlined = inlined.unwrap_or_else(|| {
        panic!(
            "a trace through the generator: {:?}",
            fixture.recorder().aborts()
        )
    });
    check_ir(&inlined.ir);
    assert!(
        !inlined
            .ir
            .inst_refs()
            .any(|r| inlined.ir.op(r) == IrOp::CALLG)
    );
    assert_eq!(fixture.call("consume", &[int(10)]), int(285));
}

/// Native consumers fed by generators (`sum`, `any`/`all` stopping early, `min`/`max`,
/// `list`/`tuple`/`set`/`dict`/`sorted`/`join`, nested generator expressions, a generator and
/// a consumer raising mid-way) give the interpreter's results with traces compiled and run.
#[test]
fn compiled_fed_generators_match_the_interpreter() {
    // CPython 3.15 for n = 20..=26.
    const EXPECTED: [i64; 7] = [26906, 29958, 33202, 36672, 40359, 44240, 48372];
    let mut fixture = Fixture::compiled(Driver::Threaded);
    for _ in 0..8 {
        for (n, expected) in (20..).zip(EXPECTED) {
            assert_eq!(fixture.call("fed", &[int(n)]), int(expected), "fed({n})");
        }
    }
}

/// `sum()` of float generator expressions, which compiled traces add into the sink's float
/// sum in place (`iter::feed_yield`): compensated totals (terms of `1e16` that cancel), a
/// float start, floats mixed with ints (fed through the sink), and the same generator code
/// fed to `list()` and to an int sum give CPython's floats bit for bit.
#[test]
fn compiled_float_sums_match_cpython() {
    // CPython 3.15 for n = 5, 50, 400.
    const EXPECTED: [(&str, [f64; 3]); 4] = [
        (
            "float_sum_big",
            [0.300_000_000_000_000_04, 122.2, 7_979.700_000_000_001],
        ),
        ("float_sum_start", [5.75, 617.75, 39940.25]),
        ("float_sum_mixed", [3.7, 489.7, 32039.7]),
        ("float_then_list", [11.0, 1347.5, 87780.0]),
    ];
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::compiled(driver);
        for _ in 0..8 {
            for (name, expected) in EXPECTED {
                for (n, want) in [5, 50, 400].into_iter().zip(expected) {
                    let got = fixture.call(name, &[int(n)]);
                    assert_eq!(
                        got.to_bits(),
                        Value::from_f64(want).to_bits(),
                        "{name}({n}) {driver:?}"
                    );
                }
            }
        }
    }
}

/// The exact sum of the three nonzero terms is -2**970. Although all partial sums
/// are finite, two-sum's reconstruction of the second summand rounds to infinity.
#[test]
fn fed_float_sum_retries_an_overflowing_correction_once() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::compiled(driver);
        for _ in 0..4 {
            assert_eq!(
                fixture.call("float_sum_edge", &[Value::FALSE]),
                Value::from_f64(0.0)
            );
        }
        let sum = fixture.call("float_sum_edge", &[Value::TRUE]);
        assert_eq!(sum.to_bits(), Value::from_f64(-2.0_f64.powi(970)).to_bits());
    }
}

/// Generators consumed by generators (a two-level pipeline, `yield from` a generator) give
/// the interpreter's results with their bodies inlined into the consumer's trace and its
/// exits restoring every level.
#[test]
fn compiled_nested_generators_match_the_interpreter() {
    // CPython 3.15 for n = 100, 7, 300.
    const EXPECTED: [(i64, i64, i64); 3] = [(100, 4900, 2450), (7, 24, 12), (300, 44_700, 22_350)];
    let mut fixture = Fixture::compiled(Driver::Threaded);
    for _ in 0..8 {
        for (n, pipeline, delegated) in EXPECTED {
            assert_eq!(
                fixture.call("pipeline", &[int(n)]),
                int(pipeline),
                "pipeline({n})"
            );
            assert_eq!(
                fixture.call("delegated", &[int(n)]),
                int(delegated),
                "delegated({n})"
            );
        }
    }
}

/// A recursive walk whose loop body ends with the recursive call, under `--jit-stress`
/// (every exit hot at once): a side trace that starts at the callee's `ITER_NEXT` (its loop
/// exhausted) and returns into the caller's `ITER_NEXT` at the same pc does not link to its
/// own start (its head would store its parent exit's values into the caller's frame, ending
/// the caller's loop early); CPython's results (3.15).
#[test]
fn a_side_trace_returning_into_its_own_start_pc_one_frame_down_is_not_a_self_link() {
    let mut fixture = Fixture::start(
        VmConfig {
            jit_stress: true,
            ..entry_config()
        },
        true,
    );
    for _ in 0..3 {
        for (n, depth, width, expected) in [
            (50, 4, 3, 6_052_900),
            (7, 5, 2, 441_399),
            (30, 3, 4, 2_550_810),
        ] {
            assert_eq!(
                fixture.call("walked", &[int(n), int(depth), int(width)]),
                int(expected),
                "walked({n}, {depth}, {width})"
            );
        }
    }
}

/// A branchy four-stage pipeline (the generators kernel's shape): exits inside the inlined
/// bodies grow side traces seeded inside them (jit.md §11 step C), recorded right after the
/// exit at `TraceRecorder::start`; compiled results as CPython's (3.15).
#[test]
fn compiled_seeded_generator_side_traces_match_the_interpreter() {
    let mut fixture = Fixture::compiled(Driver::Threaded);
    for _ in 0..4 {
        for (n, expected) in [(2000, 443_111_922), (5000, 1_107_780_416), (9, 254)] {
            assert_eq!(
                fixture.call("staged", &[int(n)]),
                int(expected),
                "staged({n})"
            );
        }
    }
}

/// A generator body delegating to a fresh tuple (`yield from (v, v + 1)`) is recorded into
/// its consumer: `iter()` of the tuple is `new_iter`, whose failure exits to the `GET_ITER`
/// instead of raising in the trace, so it does not end the recording in a generator body;
/// compiled results as CPython's (3.15).
#[test]
fn a_fresh_tuple_delegate_records_in_a_generator_body() {
    let mut fixture = Fixture::new(Driver::Threaded);
    assert_eq!(fixture.call("paired", &[int(100)]), int(10_000));
    let aborts = fixture.recorder().aborts();
    assert!(
        !aborts
            .iter()
            .any(|&(_, reason)| reason == "raising helper in a generator body"),
        "{aborts:?}"
    );
    for trace in fixture.recorder().take_finished() {
        check_ir(&trace.ir);
    }
    let mut compiled = Fixture::compiled(Driver::Threaded);
    for _ in 0..8 {
        for (n, expected) in [(100, 10_000), (7, 49), (1000, 1_000_000)] {
            assert_eq!(
                compiled.call("paired", &[int(n)]),
                int(expected),
                "paired({n})"
            );
        }
    }
}

/// An exception raised two inlined frames deep and caught in the loop frame leaves the
/// recording to the interpreter (the frames' locals belong to the traceback): the results and
/// the traceback entries (one per frame, read back as `tb_lineno` relative to the frame's
/// first line, plus the number of locals its `tb_frame` shows) are the interpreter's.
#[test]
fn compiled_raise_in_inlined_frames_matches_the_interpreter() {
    // CPython 3.15 for n = 100, 7, 300.
    const EXPECTED: [(i64, i64); 3] = [(100, 1595), (7, 112), (300, 4797)];
    let mut fixture = Fixture::compiled(Driver::Threaded);
    for _ in 0..8 {
        for (n, expected) in EXPECTED {
            assert_eq!(
                fixture.call("caught_deep", &[int(n)]),
                int(expected),
                "caught_deep({n})"
            );
        }
    }
}

/// A loop calling a function the recorder does not inline (a `*` pack longer than a trace
/// binds) is stitched (jit.md §15): its trace ends before the call, and the continuation
/// after the call gets its own trace, which links back to the loop's.
#[test]
fn a_stitched_call_gets_a_continuation_trace() {
    let mut fixture = Fixture::compiled(Driver::Threaded);
    for _ in 0..20 {
        assert_eq!(fixture.call("stitched", &[int(1000)]), int(1_518_500));
    }
    // SAFETY: the interpreter, and so its engine, lives as long as the fixture.
    let engine = unsafe { Engine::of(fixture.interpreter.main_context_mut()) }
        .expect("an engine is registered");
    let installed = u32::try_from(engine.stats().installed).expect("trace count");
    // Trace ids count installs from 1 (aborted installs may skip a few).
    let stitch = (1..=installed + 64)
        .filter_map(|id| engine.trace(id))
        .any(|trace| trace.kind == AnchorKind::Stitch);
    assert!(
        stitch,
        "a continuation trace: {:?}",
        fixture.recorder().aborts()
    );
    assert_eq!(fixture.call("stitched", &[int(7)]), int(203));
}

/// A polymorphic call site whose callees are not inlined through (each calls `varargs(*ROW)`,
/// a pack too long to bind) and have entry traces links into them (jit.md §14.1): for each
/// receiver class, a trace of the loop (its trace, or a side trace of the method guard the
/// other class fails) ends at word 1 of that class's `run` frame, linked to its entry trace;
/// the results are the interpreter's.
#[test]
fn a_polymorphic_call_links_to_each_callee_entry_trace() {
    let mut fixture = Fixture::start(entry_config(), true);
    for _ in 0..8 {
        assert_eq!(fixture.call("warm", &[]), int(61));
    }
    for _ in 0..20 {
        assert_eq!(fixture.call("poly", &[int(1000)]), int(5_259_500));
    }
    assert_eq!(fixture.call("poly", &[int(7)]), int(272));
    let poly = fixture.call("poly_function", &[]);
    let poly = Gc::<function::Function>::exact(poly)
        .expect("poly is a function")
        .code();
    let methods = [fixture.call("ping_run", &[]), fixture.call("pong_run", &[])];
    // SAFETY: the interpreter, and so its engine, lives as long as the fixture.
    let engine = unsafe { Engine::of(fixture.interpreter.main_context_mut()) }
        .expect("an engine is registered");
    let installed = u32::try_from(engine.stats().installed).expect("trace count");
    // Trace ids count installs from 1 (aborted installs may skip a few).
    let linked: Vec<Value> = (1..=installed + 64)
        .filter_map(|id| engine.trace(id))
        .filter(|trace| trace.code == poly && !trace.recursive.get() && trace.self_link.get())
        .filter_map(|trace| {
            let tail = trace
                .snapshots
                .get(usize::try_from(trace.tail.get()?).ok()?)?;
            match tail.frames.as_slice() {
                [frame] if tail.pc == 1 => frame.function.constant(),
                _ => None,
            }
        })
        .collect();
    for method in methods {
        assert!(
            linked.contains(&method),
            "a call link into each run: {linked:?} {:?}",
            fixture.recorder().aborts()
        );
    }
}

/// A call of a generator's bound `__next__` (`step = g.__next__; step()`) records the
/// generator's body into the consumer's trace as `next(g)` does: the receiver is read from
/// the method-wrapper behind its guards, and no `CALLG` steps the call.
#[test]
fn a_bound_generator_next_is_recorded_into_its_consumer() {
    let mut fixture = Fixture::new(Driver::Threaded);
    assert_eq!(fixture.call("stepped", &[int(100)]), int(304));
    let traces = fixture.recorder().take_finished();
    let inlined = traces.iter().find(|trace| {
        let ir = &trace.ir;
        (0..ir.snaps().len()).any(|n| {
            jit::ir::snap::records(ir.snap_entries(n as u32)).any(|(_, entry)| entry.is_gen())
        })
    });
    let inlined = inlined.unwrap_or_else(|| {
        panic!(
            "a trace through the generator: {:?}",
            fixture.recorder().aborts()
        )
    });
    check_ir(&inlined.ir);
    assert!(
        !inlined
            .ir
            .inst_refs()
            .any(|r| inlined.ir.op(r) == IrOp::CALLG)
    );
    assert_eq!(fixture.call("stepped", &[int(7)]), int(18));
}

/// Compiled loops over bound `__next__` calls give CPython's results (3.15): a plain stream,
/// a branchy body whose exits grow side traces seeded inside it and whose return raises
/// `StopIteration` at the call, and one site stepping two generators and a range iterator.
#[test]
fn compiled_bound_generator_next_calls_match_the_interpreter() {
    const EXPECTED: [(i64, i64, i64, i64); 3] = [
        (100, 304, 103_209, 343_200),
        (7, 18, 8017, 154),
        (300, 901, 321_568, 9_089_600),
    ];
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::compiled(driver);
        for _ in 0..8 {
            for (n, stream, until, many) in EXPECTED {
                assert_eq!(
                    fixture.call("stepped", &[int(n)]),
                    int(stream),
                    "stepped({n}) {driver:?}"
                );
                assert_eq!(
                    fixture.call("stepped_until", &[int(n)]),
                    int(until),
                    "stepped_until({n}) {driver:?}"
                );
                assert_eq!(
                    fixture.call("stepped_many", &[int(n)]),
                    int(many),
                    "stepped_many({n}) {driver:?}"
                );
            }
        }
    }
}

/// `bisect.bisect` / `bisect_left` of a float in a list of floats is the load-only
/// `bisect_scalar` helper behind its index guard (no generic native call); a tuple takes the
/// same helper, and so does a table holding an int, which compares exactly. Results are
/// CPython's (3.15).
#[test]
fn float_bisect_is_a_typed_leaf_call() {
    let mut fixture = Fixture::new(Driver::Threaded);
    let table = fixture.call("searched_table", &[int(0)]);
    assert_eq!(fixture.call("searched", &[int(100), table]), int(1188));
    let traces = fixture.recorder().take_finished();
    let leaf = traces
        .iter()
        .find(|trace| calls(&trace.ir, jit::helpers::BISECT_SCALAR) != 0)
        .unwrap_or_else(|| panic!("a bisect leaf: {:?}", fixture.recorder().aborts()));
    check_ir(&leaf.ir);
    assert_eq!(calls(&leaf.ir, jit::helpers::TRACE_NATIVE), 0);
    assert!(!leaf.ir.inst_refs().any(|r| leaf.ir.op(r) == IrOp::CALLG));
    for driver in [Driver::Threaded, Driver::Match] {
        let mut compiled = Fixture::compiled(driver);
        for _ in 0..4 {
            for (kind, expected) in [(0, 3498), (1, 3498), (2, 3498), (0, 3498)] {
                let table = compiled.call("searched_table", &[int(kind)]);
                assert_eq!(
                    compiled.call("searched", &[int(300), table]),
                    int(expected),
                    "searched(300, kind {kind}) {driver:?}"
                );
            }
        }
    }
}

/// The calls of the helper `id` in `ir`.
fn calls(ir: &jit::ir::IrBuf, id: CallId) -> usize {
    ir.inst_refs()
        .filter(|&r| ir.op(r).is_call() && ir.ins(r).op2 == id.0)
        .count()
}

/// The traces recorded for `searched_one(50, bisect_table(kind), keys[key])`, after checking
/// its result.
fn searched_one_traces(kind: i64, key: i64, expected: i64) -> Vec<Finished> {
    let mut fixture = Fixture::new(Driver::Threaded);
    let table = fixture.call("bisect_table", &[int(kind)]);
    assert_eq!(
        fixture.call("searched_one", &[int(50), table, int(key)]),
        int(expected),
        "searched_one(kind {kind}, key {key})"
    );
    fixture.recorder().take_finished()
}

/// A bisection of a float or int in an exact list or tuple of floats and ints is the
/// `bisect_scalar` helper, for float, int and mixed tables and keys. Results are CPython's
/// (3.15), with signed zeros, NaN keys and items, equal runs (left against right), int keys
/// among floats and float keys among ints, a mixed table, a growing table, tables of six
/// sizes searched by one loop and `insort` (its trace body), compiled on both drivers.
#[test]
fn bisect_leaves_match_cpython() {
    // (kind, key, searched_one(50, ...)): 4 floats, 15 floats in a tuple, 7 ints with a
    // float key, 40 floats and 50 ints with an int key.
    for (kind, key, expected) in [(0, 0, 3250), (1, 1, 48700), (3, 7, 22400), (2, 0, 6500), (4, 1, 3250)] {
        let traces = searched_one_traces(kind, key, expected);
        let trace = traces
            .iter()
            .find(|trace| calls(&trace.ir, jit::helpers::BISECT_SCALAR) != 0)
            .unwrap_or_else(|| panic!("a bisect leaf for kind {kind}"));
        check_ir(&trace.ir);
        assert_eq!(calls(&trace.ir, jit::helpers::TRACE_NATIVE), 0, "kind {kind}");
        assert!(!trace.ir.inst_refs().any(|r| trace.ir.op(r) == IrOp::CALLG));
    }
    let all = [
        554_276, 302_686, 129_753, 739_372, 92714, 788_427, 882_383, 890_822,
    ];
    // searched_one(50, bisect_table(kind), keys[k]) for keys 0.3, 1, nan and -0.0.
    let one: [[i64; 4]; 8] = [
        [3250, 12950, 12800, 0],
        [13000, 48700, 48000, 0],
        [6500, 16200, 128_000, 3200],
        [0, 9600, 22400, 0],
        [3250, 3250, 160_000, 3200],
        [9750, 12950, 12800, 9600],
        [3250, 9700, 12800, 0],
        [3200, 9700, 9600, 3200],
    ];
    for driver in [Driver::Threaded, Driver::Match] {
        let mut compiled = Fixture::compiled(driver);
        for _ in 0..3 {
            for (kind, (&expected, row)) in all.iter().zip(&one).enumerate() {
                let kind = kind as i64;
                let table = compiled.call("bisect_table", &[int(kind)]);
                assert_eq!(
                    compiled.call("searched_all", &[int(300), table]),
                    int(expected),
                    "searched_all(kind {kind}) {driver:?}"
                );
                for (&key, &expected) in [0, 1, 7, 3].iter().zip(row) {
                    assert_eq!(
                        compiled.call("searched_one", &[int(50), table, int(key)]),
                        int(expected),
                        "searched_one(kind {kind}, key {key}) {driver:?}"
                    );
                }
            }
            assert_eq!(compiled.call("searched_growing", &[int(300)]), int(739_416));
            assert_eq!(compiled.call("searched_mixed", &[int(600)]), int(902_380));
            assert_eq!(compiled.call("insorted", &[int(300)]), int(748_977));
        }
    }
}

/// `bisect.insort` and `insort_left` into an exact list run their trace body, not a `CALLG`
/// step.
#[test]
fn insort_stays_in_the_trace() {
    let mut fixture = Fixture::new(Driver::Threaded);
    assert_eq!(fixture.call("insorted", &[int(300)]), int(748_977));
    let traces = fixture.recorder().take_finished();
    let trace = traces
        .iter()
        .find(|trace| {
            calls(&trace.ir, jit::helpers::TRACE_NATIVE)
                + calls(&trace.ir, jit::helpers::TRACE_NATIVE_DIRECT)
                >= 2
        })
        .unwrap_or_else(|| panic!("an insort loop: {:?}", fixture.recorder().aborts()));
    check_ir(&trace.ir);
    assert!(!trace.ir.inst_refs().any(|r| trace.ir.op(r) == IrOp::CALLG));
}

/// `jn(parts)` with `jn = sep.join` and a list longer than the inline join takes runs the
/// join's trace body (`trace_native`), not a `CALLG` step; compiled results are CPython's.
#[test]
fn a_bound_join_of_a_long_list_stays_in_the_trace() {
    let mut fixture = Fixture::new(Driver::Threaded);
    assert_eq!(fixture.call("joined", &[int(100)]), int(2300));
    let traces = fixture.recorder().take_finished();
    let native = |ir: &jit::ir::IrBuf| {
        ir.inst_refs()
            .any(|r| ir.op(r).is_call() && ir.ins(r).op2 == jit::helpers::TRACE_NATIVE.0)
    };
    let joined = traces
        .iter()
        .find(|trace| native(&trace.ir))
        .unwrap_or_else(|| panic!("a join in a trace: {:?}", fixture.recorder().aborts()));
    check_ir(&joined.ir);
    assert!(
        !joined
            .ir
            .inst_refs()
            .any(|r| joined.ir.op(r) == IrOp::CALLG)
    );
    let mut compiled = Fixture::compiled(Driver::Threaded);
    for _ in 0..8 {
        assert_eq!(compiled.call("joined", &[int(300)]), int(6900));
    }
}

/// The wrapper's parameter is the actual construction. Inside the lambda its header
/// must refer to that same (sunk) NEWFUNC, not a KOBJ for this recording's closure.
#[test]
fn fresh_positional_lambda_frames_sink_and_restore_the_current_activation() {
    let n = 128;
    let series = n * (n - 1) / 2;
    for (name, args, expected) in [
        ("fresh_plain", vec![int(n)], series + n * 3),
        ("fresh_one", vec![int(n), int(7)], series + n * 7),
        ("fresh_captured", vec![int(n), int(4), int(-1)], series + n * 4),
    ] {
        let mut fixture = Fixture::new(Driver::Threaded);
        assert_eq!(fixture.call(name, &args), int(expected));
        let traces = fixture.recorder().take_finished();
        let matched = traces.iter().any(|trace| {
            let ir = &trace.ir;
            trace.link == Link::Loop && (0..ir.snaps().len()).any(|n| {
                let entries = ir.snap_entries(n as u32);
                jit::ir::snap::records(entries).any(|(index, marker)| {
                    if !marker.is_frame() { return false; }
                    let Some(header) = entries.get(index + 2) else { return false };
                    ir.get(marker.value()).is_some_and(|ins| ins.op() == IrOp::KOBJ)
                        && ir.ty(marker.value()).base() == jit::ir::IrType::OBJ
                        && header.is_sink() && ir.op(header.value()) == IrOp::NEWFUNC
                        && marker.slot().checked_add_signed(abi::FUNC_SLOT as i32) == Some(header.slot())
                })
            })
        });
        assert!(matched, "{name}: no sunk lambda frame: {:?}", fixture.recorder().aborts());
    }
    let mut compiled = Fixture::compiled(Driver::Threaded);
    for (bias, trip) in [(1, -1), (99, 73), (-17, 2), (12, 77)] {
        let extra = if trip >= 0 { 1000 - trip } else { 0 };
        assert_eq!(compiled.call("fresh_captured", &[int(n), int(bias), int(trip)]),
            int(series + n * bias + extra));
        assert_eq!(compiled.call("fresh_nested_frames", &[int(n), int(bias), int(trip)]),
            int(2 * series + n * (bias + 1) + extra));
        assert_eq!(compiled.call("fresh_default", &[int(n), int(bias)]),
            int(2 * series + n * bias));
        assert_eq!(compiled.call("fresh_mutable_cell", &[int(n), int(bias)]),
            int(2 * series + n * (bias + 1)));
        assert_eq!(compiled.call("fresh_escape", &[int(n), int(trip)]),
            int(series + n * 3 - if trip >= 0 { 6 } else { 0 }));
        assert_eq!(compiled.call("fresh_escaped_defaults", &[int(n), int(trip)]),
            int(2 * series + if trip >= 0 { 700 - trip } else { 0 }));
    }
}

#[test]
fn recording_does_not_change_results() {
    let mut fixture = Fixture::new(Driver::Threaded);
    assert_eq!(fixture.call("count", &[int(1000)]), int(499_500));
    assert_eq!(fixture.call("branches", &[int(30), Value::FALSE]), int(65));
    assert_eq!(fixture.call("identity", &[int(10)]), int(1));
    let x = fixture.call("floats", &[int(7)]);
    assert!(x.is_float());
}

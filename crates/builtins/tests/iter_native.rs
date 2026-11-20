//! `for` loops over the native builtin iterators (`ITER_NEXT_NATIVE`, including the
//! `enumerate`/`zip` row fusion into an `UNPACK`) and generator draining by native consumers,
//! in the three quickening modes and both drivers. Expectations recorded with CPython 3.14.6.
//!
//! Budget: four bootstrapped interpreters (Match in three quickening modes, Threaded once),
//! one small program each, no GC stress (the vm target `iter_native` stresses the drain).

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{Driver, Quicken, VmConfig, VmThread, call, function};

const PROGRAM: &str = r#"def f(xs, ys):
    out = []
    for i, x in enumerate(xs):
        out.append((i, x))
    for a, b in zip(xs, ys):
        out.append(a - b)
    for i, (a, b) in enumerate(zip(xs, ys), 10):
        out.append(i + a * b)
    for t in enumerate(xs):
        out.append(t)
    for a, b, c in zip(xs, ys, xs):
        out.append(a + b + c)
    return out
r1 = repr(f([1, 2, 3], (4, 5, 6, 7)))
def g():
    try:
        for a, b, c in enumerate([1]):
            pass
    except ValueError as e:
        return str(e)
r2 = g()
def h():
    a = b = None
    try:
        for a, b in zip([1, 2], [3], strict=True):
            pass
    except ValueError as e:
        return (a, b, str(e))
r3 = repr(h())
class S:
    def __iter__(self):
        return self
    def __next__(self):
        raise StopIteration(5)
def k():
    n = 0
    for i, x in enumerate(S()):
        n += 1
    for a, b in zip([1], S()):
        n += 1
    return n
r4 = k()
def m():
    s = 0
    for i, x in enumerate(range(3), 2**62):
        s += i
    return s
r5 = m()
def p(xs):
    res = []
    for pair in zip(xs, xs):
        a, b = pair
        res.append(pair)
    return res
r6 = repr(p("ab"))
class E(enumerate):
    def __next__(self):
        i, x = super().__next__()
        return i * 100, x
r7 = repr([t for t in E("xy")] + [(i, x) for i, x in E("z")])
d = {"a": 1, "b": 2}
r8 = repr([k for k in d] + [v for v in d.values()] + [kv for kv in d.items()] + [x for x in b"hi"] + [x for x in range(2**50, 2**50 + 2)] + [x for x in reversed([1, 2, 3])] + [x for x in map(abs, [-1, 2])] + [x for x in filter(None, [0, 1, 2])] + [x for x in {5}])
def q():
    d = {1: 2}
    try:
        for k in d:
            d[k + 1] = 0
    except RuntimeError as e:
        return str(e)
r9 = q()
def gen(n):
    for i in range(n):
        yield i * 2
def deleg(n):
    yield from gen(n)
    yield from [100, 101]
    return 7
r10 = repr((list(gen(4)), tuple(deleg(2)), sorted(gen(3), reverse=True), ",".join(str(x) for x in gen(3))))
def partial():
    yield 1
    yield 2
    raise KeyError("boom")
lst = [0]
try:
    lst.extend(partial())
except KeyError as e:
    r11 = repr((lst, e.args))
g2 = gen(5)
next(g2)
r12 = repr((list(g2), list(g2), next(g2, "done")))
def selfref():
    yield 1
    yield list(it)
it = selfref()
try:
    list(it)
except ValueError as e:
    r13 = str(e)
def running():
    yield it2.gi_running
    yield it2.gi_suspended
it2 = running()
r14 = repr((list(it2), it2.gi_running, it2.gi_frame))
def loc(a):
    b = a + 1
    yield b
    c = b * 2
    yield c
g3 = loc(1)
fr = g3.gi_frame
r15 = repr(sorted(fr.f_locals.items()))
next(g3)
r16 = repr(sorted(fr.f_locals.items()))
def catcher():
    try:
        yield 1
        yield 2
    finally:
        log.append("closed")
log = []
c1 = catcher()
r17 = repr((list(c1), log))
def throws_in_loop():
    for i in range(3):
        try:
            yield i
        except Exception:
            pass
r18 = repr(list(throws_in_loop()))
def fused():
    d = {i: c for i, c in enumerate('abcdef') if i % 2}
    pairs = [(i, c) for i, c in enumerate('xyz')]
    return d, pairs
for _ in range(40):
    r19 = repr(fused())
def enum_edge(xs, start):
    it = enumerate(xs, start=start)
    rows = []
    for i, x in it:
        rows.append((i, x))
        if len(rows) == 1:
            xs.extend([['c'], ['d']])
        if len(rows) == 2:
            del xs[0]
    xs.append(['e'])
    return rows, next(it, 'done')
def zip_edge(a, b, c, strict=False):
    a, b, c = iter(a), iter(b), iter(c)
    rows = []
    try:
        for x, y, z in zip(a, b, c, strict=strict):
            rows.append((x, y, z))
    except ValueError as e:
        rows.append(str(e))
    return rows, list(a), list(b), list(c)
def pairs(a, b):
    rows = []
    for x, y in zip(a, b):
        rows.append((x, y))
    return rows
for _ in range(40):
    enum_edge([['a'], ['b']], -3)
    zip_edge([0, 1, 2], (3, 4), range(10, 14))
    pairs([0, 1], (2, 3))
    p([['a'], ['b']])
    r2 = g()
r20 = repr(enum_edge([['a'], ['b']], 2**46 - 2))
r21 = repr((zip_edge([0, 1, 2], (3, 4), range(10, 14)),
            zip_edge([0], (3, 4), range(10, 14), strict=True)))
shared = iter([0, 1, 2, 3, 4])
shared_range = iter(range(2**46 - 4, 2**46 + 2))
r22 = repr((pairs(shared, shared), next(shared, 'done'), pairs(shared_range, shared_range),
            pairs(range(2**46 - 2, 2**46 + 1), ['a', 'b', 'c'])))
r23 = repr(p([['a'], ['b']]))
def dict_rows(d, mode):
    view = d.items()
    it = iter(view)
    rows = []
    try:
        for k, v in it:
            rows.append((k, v))
            if k == 1:
                if mode == 'size':
                    d[10] = 'x'
                elif mode == 'keys':
                    del d[k]
                    d[10] = 'x'
                elif mode == 'value':
                    d[3] = ['new']
    except RuntimeError as e:
        rows.append(str(e))
    if mode == 'size':
        del d[10]
    try:
        tail = next(it, 'done')
    except RuntimeError as e:
        tail = str(e)
    return rows, tail
def half_deleted(cls):
    d = cls({0: 'zero', 1: ['one'], 2: 'two', 3: ['three'], 4: 'four', 5: ['five']})
    for k in (0, 2, 4):
        del d[k]
    return d
class DictSubclass(dict):
    pass
r24 = repr((dict_rows(half_deleted(dict), 'value'),
            dict_rows(half_deleted(DictSubclass), 'value')))
r25 = repr(dict_rows(half_deleted(dict), 'size'))
r26 = repr(dict_rows(half_deleted(dict), 'keys'))

import sys
def view_total(d):
    total = 0
    for k, v in d.items():
        total += k + v
    return total
for _ in range(30):
    view_total({1: 2, 3: 4})
monitor = sys.monitoring
tool = 3
seen = []
monitor.use_tool_id(tool, 'dict rows')
monitor.register_callback(tool, monitor.events.BRANCH_LEFT, lambda code, src, dst: seen.append((src, dst)))
monitor.set_local_events(tool, view_total.__code__, monitor.events.BRANCH_LEFT)
answer = view_total({1: 2, 3: 4})
monitor.set_local_events(tool, view_total.__code__, 0)
monitor.register_callback(tool, monitor.events.BRANCH_LEFT, None)
monitor.free_tool_id(tool)
branches = dict((src, left) for src, left, _ in view_total.__code__.co_branches())
r27 = repr((answer, len(seen), all(branches.get(src) == dst for src, dst in seen)))
result = "\n".join(
    f"{name} {value}"
    for name, value in sorted(globals().items())
    if name[:1] == "r" and name[1:].isdigit()
)
"#;

/// CPython's `result` for [`PROGRAM`], one line per `rN` (3.15.2 for the leaf row edges).
const EXPECTED: [&str; 27] = [
    "r1 [(0, 1), (1, 2), (2, 3), -3, -3, -3, 14, 21, 30, (0, 1), (1, 2), (2, 3), 6, 9, 12]",
    "r10 ([0, 2, 4, 6], (0, 2, 100, 101), [4, 2, 0], '0,2,4')",
    "r11 ([0, 1, 2], ('boom',))",
    "r12 ([2, 4, 6, 8], [], 'done')",
    "r13 generator already executing",
    "r14 ([True, False], False, None)",
    "r15 [('a', 1)]",
    "r16 [('a', 1), ('b', 2)]",
    "r17 ([1, 2], ['closed'])",
    "r18 [0, 1, 2]",
    "r19 ({1: 'b', 3: 'd', 5: 'f'}, [(0, 'x'), (1, 'y'), (2, 'z')])",
    "r2 not enough values to unpack (expected 3, got 2)",
    "r20 ([(70368744177662, ['a']), (70368744177663, ['b']), (70368744177664, ['d'])], 'done')",
    "r21 (([(0, 3, 10), (1, 4, 11)], [], [], [12, 13]), ([(0, 3, 10), 'zip() argument 2 is longer than argument 1'], [], [], [11, 12, 13]))",
    "r22 ([(0, 1), (2, 3)], 'done', [(70368744177660, 70368744177661), (70368744177662, 70368744177663), (70368744177664, 70368744177665)], [(70368744177662, 'a'), (70368744177663, 'b'), (70368744177664, 'c')])",
    "r23 [(['a'], ['a']), (['b'], ['b'])]",
    "r24 (([(1, ['one']), (3, ['new']), (5, ['five'])], 'done'), ([(1, ['one']), (3, ['new']), (5, ['five'])], 'done'))",
    "r25 ([(1, ['one']), 'dictionary changed size during iteration'], 'dictionary changed size during iteration')",
    "r26 ([(1, ['one']), (3, ['three']), (5, ['five']), 'dictionary keys changed during iteration'], 'done')",
    "r27 (10, 2, True)",
    "r3 (1, 3, 'zip() argument 2 is shorter than argument 1')",
    "r4 0",
    "r5 13835058055282163715",
    "r6 [('a', 'a'), ('b', 'b')]",
    "r7 [(0, 'x'), (100, 'y'), (0, 'z')]",
    "r8 ['a', 'b', 1, 2, ('a', 1), ('b', 2), 104, 105, 1125899906842624, 1125899906842625, 3, 2, 1, 1, 2, 1, 2, 5]",
    "r9 dictionary changed size during iteration",
];

fn interpreter(driver: Driver, quicken: Quicken) -> Box<vm::Interpreter> {
    let mut interp = support::start(VmConfig {
        quicken,
        ..support::config(driver, false, false)
    });
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn result(vm: &mut VmThread) -> String {
    let unit = vm::source::compile(
        vm,
        PROGRAM.as_bytes(),
        "<iter_native>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, name, value).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "result").expect("key");
    let text = dict::getitem(&mut vm.rt, namespace, key).expect("result");
    support::text(text)
}

#[test]
fn native_iteration_and_generator_draining_match_cpython() {
    for (driver, quicken) in [
        (Driver::Match, Quicken::On),
        (Driver::Match, Quicken::Off),
        (Driver::Match, Quicken::DeoptStress),
        (Driver::Threaded, Quicken::On),
    ] {
        let mut interp = interpreter(driver, quicken);
        let vm = interp.main_context_mut();
        assert_eq!(result(vm), EXPECTED.join("\n"), "{driver:?} {quicken:?}");
    }
}

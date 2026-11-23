//! PEP 667 `frame.f_locals` (`FrameLocalsProxy`), against CPython 3.15.2.
//!
//! Each program passes unchanged on the oracle when run as a script (it ends with `print('ok')`
//! there). Budget: one interpreter per test; the small generator test also runs under GC stress.

mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function, module};

/// Runs `source` as `__main__` (registered in `sys.modules`).
fn run(source: &str, gc_stress: bool) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, gc_stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    execute(vm, source);
}

fn execute(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<frame locals test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    let main = module::new(&mut vm.rt, name).expect("module");
    let globals = module::namespace(main);
    let builtins_key = intern::intern_static(&mut vm.rt, "__builtins__").expect("key");
    let builtins = vm.builtins();
    dict::setitem(&mut vm.rt, globals, builtins_key, builtins).expect("builtins");
    let modules = Gc::<Dict>::exact(vm.modules()).expect("sys.modules");
    let main_value = main.value(&vm.rt);
    dict::setitem(&mut vm.rt, modules, name, main_value).expect("register __main__");
    let globals = globals.value(&vm.rt);
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

/// The proxy's mapping protocol, its errors, the final locals after return, `clear()`, and
/// module and class frames.
const PROXY: &str = r#"import sys, types, pickle, copy, collections.abc
def err(f, *a, **k):
    try:
        return repr(f(*a, **k))
    except BaseException as e:
        return f'{type(e).__name__}: {e}'
def basic(a, b=2):
    fr = sys._getframe()
    p = fr.f_locals
    assert list(p) == ['a', 'b', 'fr', 'p'] and p.keys() == ['a', 'b', 'fr', 'p']
    assert list(reversed(p)) == ['p', 'fr', 'b', 'a'] and type(reversed(p)) is list
    assert len(p) == 4 and 'a' in p and 'T' not in p and 'zz' not in p
    T = type(p)
    assert T is types.FrameLocalsProxyType and T.__name__ == 'FrameLocalsProxy'
    assert T.__module__ == 'builtins' and T.__qualname__ == 'FrameLocalsProxy'
    assert T.__doc__ == 'Create a write-through view of the locals dictionary for a frame.\n\n  frame\n    the frame object to wrap.'
    assert sorted(set(dir(T)) - set(dir(object))) == ['__contains__', '__delitem__', '__getitem__', '__ior__', '__iter__', '__len__', '__or__', '__reversed__', '__ror__', '__setitem__', 'copy', 'get', 'items', 'keys', 'pop', 'setdefault', 'update', 'values']
    assert T.__mro__ == (T, object) and not isinstance(p, dict)
    assert isinstance(p, collections.abc.Mapping) and not isinstance(p, collections.abc.MutableMapping)
    assert sys._getframe() is fr and fr.f_locals is not p and fr.f_locals == p and not (fr.f_locals != p)
    assert p.values()[:2] == [1, 2] and p.items()[:2] == [('a', 1), ('b', 2)]
    assert 'T' in p and p['T'] is T
    assert err(p.__getitem__, 'nope') == 'KeyError: "local variable \'\'nope\'\' is not defined"'
    assert err(p.__getitem__, 1) == 'KeyError: "local variable \'1\' is not defined"'
    assert err(p.__getitem__, []) == "TypeError: unhashable type: 'list'"
    p['a'] = 10
    assert a == 10
    p['zz'] = 5
    assert p['zz'] == 5 and 'zz' in p and list(p)[-1] == 'zz'
    assert 'zz' in locals() and locals()['zz'] == 5
    assert err(p.__delitem__, 'a') == 'ValueError: cannot remove local variables from FrameLocalsProxy'
    del p['zz']
    assert err(p.__delitem__, 'zz') == "KeyError: 'zz'" and err(p.__delitem__, 'missing') == "KeyError: 'missing'"
    assert err(p.pop, 'a') == 'ValueError: cannot remove local variables from FrameLocalsProxy'
    assert err(p.pop, 'nope') == "KeyError: 'nope'" and p.pop('nope', 9) == 9
    assert err(p.pop) == 'TypeError: pop expected at least 1 argument, got 0'
    assert err(p.pop, 1, 2, 3) == 'TypeError: pop expected at most 2 arguments, got 3'
    p['yy'] = 1
    assert p.pop('yy') == 1 and p.pop('yy', 0) == 0
    assert p.get('a') == 10 and p.get('nope') is None and p.get('nope', 4) == 4
    assert err(p.get) == 'TypeError: get expected 1 or 2 arguments'
    assert err(p.get, 1, 2, 3) == 'TypeError: get expected 1 or 2 arguments'
    assert p.setdefault('a', 0) == 10 and p.setdefault('new', 7) == 7 and p['new'] == 7
    assert err(p.setdefault) == 'TypeError: setdefault expected 1 or 2 arguments'
    assert type(p.copy()) is dict and p.copy() == dict(p)
    assert p.update({'b': 20}) is None and b == 20
    assert err(p.update, [('x', 1)]) == 'TypeError: update() argument must be dict or another FrameLocalsProxy'
    assert err(p.update, 5) == 'TypeError: update() argument must be dict or another FrameLocalsProxy'
    assert type(p | {'q': 1}) is dict and (p | {'q': 1})['q'] == 1
    assert err(lambda: p | 5) == "TypeError: unsupported operand type(s) for |: 'FrameLocalsProxy' and 'int'"
    assert list({'q': 1} | p)[0] == 'q'
    assert err(lambda: 5 | p) == "AttributeError: 'int' object has no attribute 'keys'"
    q = p
    q |= {'b': 21}
    assert b == 21 and q is p
    assert p.__ior__(5) is NotImplemented and p.__ior__([1]) is NotImplemented
    assert (p == {'a': 10}) is False and p == dict(p) and p.__eq__(5) is NotImplemented
    assert err(lambda: p < {}) == "TypeError: '<' not supported between instances of 'dict' and 'dict'"
    assert err(hash, p) == "TypeError: unhashable type: 'FrameLocalsProxy'"
    assert err(pickle.dumps, p) == "TypeError: cannot pickle 'FrameLocalsProxy' object"
    assert err(copy.copy, p) == "TypeError: cannot pickle 'FrameLocalsProxy' object"
    assert repr(p).startswith("{'a': 10, 'b': 21, 'fr': <frame at ") and "'p': {...}" in repr(p)
    assert err(T) == 'TypeError: FrameLocalsProxy expected 1 argument, got 0'
    assert err(T, 1) == 'TypeError: expect frame, not int'
    assert err(T, fr, fr) == 'TypeError: FrameLocalsProxy expected 1 argument, got 2'
    assert err(T, frame=fr) == 'TypeError: FrameLocalsProxy expected 1 argument, got 0'
    assert type(T(fr)) is T and T(fr) == p
    assert err(p.get, key=1) == 'TypeError: FrameLocalsProxy.get() takes no keyword arguments'
    assert err(fr.clear) == 'RuntimeError: cannot clear an executing frame'
    x = 'final'
    return fr
fr = basic(1)
p = fr.f_locals
assert type(p).__name__ == 'FrameLocalsProxy'
assert p['x'] == 'final' and p['a'] == 10 and p['b'] == 21 and p['new'] == 7
p['a'] = 99
assert p['a'] == 99 and 'a' in p
assert fr.clear() is None and dict(fr.f_locals) == {}
mf = sys._getframe()
assert mf.f_locals is globals() and sys._getframe() is mf
class C:
    assert type(sys._getframe().f_locals) is dict
    assert sys._getframe().f_locals is locals()
"#;

/// Cells and free variables, `locals()` snapshots and extra locals, generator frames, callers'
/// frames, writes from a trace function, and writing a deleted local.
const SEMANTICS: &str = r"import sys
def cells():
    c = 1
    def inner():
        return c
    p = sys._getframe().f_locals
    p['c'] = 30
    assert c == 30 and inner() == 30
    def outer_free():
        q = sys._getframe().f_locals
        assert q['c'] == 30
        q['c'] = 40
        return c
    assert outer_free() == 40 and c == 40
    return sorted(p)
assert cells() == ['c', 'inner', 'outer_free', 'p']
def snapshots():
    a = 1
    l1 = locals()
    l2 = locals()
    assert l1 is not l2 and type(l1) is dict
    l1['a'] = 5
    assert a == 1
    p = sys._getframe().f_locals
    p['extra'] = 3
    assert locals()['extra'] == 3 and 'extra' not in l2
    exec('a = 7')
    assert a == 1
    b = [sys._getframe().f_locals['a'] for _ in range(1)]
    assert b == [1]
    return True
assert snapshots()
def gen():
    yield sorted(sys._getframe().f_locals)
    x = 1
    yield x
    yield x
it = gen()
assert next(it) == []
assert next(it) == 1
f = it.gi_frame
assert type(f.f_locals).__name__ == 'FrameLocalsProxy' and dict(f.f_locals) == {'x': 1}
f.f_locals['x'] = 5
assert next(it) == 5
def caller():
    return callee()
def callee():
    return sys._getframe(1)
fr = caller()
assert fr.f_code.co_name == 'caller' and type(fr.f_locals).__name__ == 'FrameLocalsProxy'
assert dict(fr.f_locals) == {}
def traced():
    v = 1
    w = 2
    return v + w
def tracer(frame, event, arg):
    if frame.f_code is traced.__code__ and event == 'line' and 'v' in frame.f_locals and 'w' not in frame.f_locals:
        frame.f_locals['v'] = 100
    return tracer
sys.settrace(tracer)
try:
    result = traced()
finally:
    sys.settrace(None)
assert result == 102, result
def deleted():
    a = 1
    del a
    p = sys._getframe().f_locals
    assert 'a' not in p and p.get('a') is None
    p['a'] = 2
    return a
assert deleted() == 2
";

const GENERATOR_STRESS: &str = r"import sys
def gen(n):
    total = 0
    for i in range(n):
        total += i
        yield total
frames = []
for n in range(20):
    it = gen(3)
    next(it)
    frame = it.gi_frame
    frame.f_locals['total'] = 100
    frames.append(next(it))
    garbage = [object() for _ in range(10)]
assert frames == [101] * 20
def keep():
    value = [1, 2, 3]
    return sys._getframe()
kept = [keep() for _ in range(20)]
garbage = [object() for _ in range(100)]
assert all(frame.f_locals['value'] == [1, 2, 3] for frame in kept)
";

#[test]
fn proxy_mapping_protocol_and_lifetime() {
    run(PROXY, false);
}

#[test]
fn cells_snapshots_generators_and_tracing() {
    run(SEMANTICS, false);
}

#[test]
fn reading_an_operand_precedes_reentrant_writes_to_the_caller() {
    run(
        r"import sys
class Middle:
    def __gt__(self, other):
        sys._getframe(1).f_locals['middle'] = None
        return True
    def __lt__(self, other):
        return other == 9
def chain(middle):
    return 7 < middle < 9
def conditional(middle):
    if 7 < middle < 9:
        return True
    return False
def right():
    sys._getframe(1).f_locals['left'] = 40
    return 2
def add(left):
    return left + right()
assert chain(Middle()) and conditional(Middle())
assert add(7) == 9
",
        false,
    );
}

#[test]
fn generator_and_returned_frames_under_gc_stress() {
    run(GENERATOR_STRESS, true);
}

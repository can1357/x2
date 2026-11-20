//! Native weak-reference behavior and its unchanged Python-library consumers.
//!
//! Budget by design: six interpreters on Match only. Five native-only fixtures
//! run under GC stress; one unchanged-stdlib fixture runs without stress.
//! Each fixture shares its interpreter across all assertions; no driver matrix.

mod support;

use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<weakref test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, name, value).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

fn interpreter() -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn check(source: &str) {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    vm.rt.heap_mut().set_stress(gc::Stress::On);
    run(vm, source);
}

const REFERENCES: &str = r#"
import _weakref as w
assert w.ref is w.ReferenceType
assert w.ref.__module__ == 'weakref'
assert w.ref[int].__origin__ is w.ref
assert w.ref[int].__args__ == (int,)
class Target:
    def __init__(self, value): self.value = value
    def __eq__(self, other): return self.value == other.value
    def __hash__(self): return self.value
class Ref(w.ref):
    __slots__ = ('tag',)
    def __new__(cls, obj, callback, tag):
        result = w.ref.__new__(cls, obj, callback)
        result.tag = tag
        return result
    def __init__(self, obj, callback, tag):
        super().__init__(obj, callback)
a, b = Target(37), Target(37)
r = w.ref(a)
assert w.ref(a) is r
assert w.ref(a, None) is r
assert r() is a
assert r.__callback__ is None
assert hash(r) == 37
assert r == w.ref(b)
assert not (r != w.ref(b))
assert w.ref.__eq__(r, 3) is NotImplemented
callback = lambda reference: None
s = Ref(a, callback, 'tag')
assert s.tag == 'tag'
assert s.__callback__ is callback
assert s() is a
assert w.getweakrefcount(a) == 2
assert w.getweakrefs(a) == [r, s]
assert a.__weakref__ is r
assert w.getweakrefcount(3) == 0
assert w.getweakrefs(3) == []
assert 'weakref at ' in repr(r)
assert "to 'Target' at " in repr(r)
try:
    r.__callback__ = None
except AttributeError:
    pass
else:
    raise AssertionError('read-only callback')
class Unhashable:
    __hash__ = None
u = Unhashable()
try:
    hash(w.ref(u))
except TypeError as error:
    assert str(error) == "unhashable type: 'Unhashable'"
else:
    raise AssertionError('unhashable referent')
"#;

const ELIGIBILITY_AND_ERRORS: &str = r#"
import _weakref as w
class Empty:
    __slots__ = ()
class Weak:
    __slots__ = ('__weakref__',)
class Inherited(Weak):
    __slots__ = ()
class Normal:
    pass
class List(list):
    pass
class Int(int):
    pass
class Tuple(tuple):
    pass
for obj in [1, None, True, 1.5, 'str', b'bytes', [], {}, (), object(), Empty(), Int(1), Tuple()]:
    try:
        w.ref(obj)
    except TypeError as error:
        assert str(error) == "cannot create weak reference to '%s' object" % type(obj).__name__
    else:
        raise AssertionError(type(obj))
for obj in [Weak(), Inherited(), Normal(), List(), set(), frozenset(), Normal, lambda: None]:
    assert w.ref(obj)() is obj
x = Normal()
for action, message in [
    (lambda: w.ref(), '__new__ expected at least 1 argument, got 0'),
    (lambda: w.ref(x, None, None), '__new__ expected at most 2 arguments, got 3'),
    (lambda: w.ref(x, foo=1), 'ref() takes no keyword arguments'),
    (lambda: w.ref(x)(1), 'weakref expected 0 arguments, got 1'),
    (lambda: w.proxy(), 'proxy expected at least 1 argument, got 0'),
    (lambda: w.proxy(x, foo=1), '_weakref.proxy() takes no keyword arguments'),
    (lambda: w._remove_dead_weakref({}, 'absent'), None),
    (lambda: w._remove_dead_weakref({'key': 1}, 'key'), 'not a weakref'),
    (lambda: w._remove_dead_weakref(1, 2), '_remove_dead_weakref() argument 1 must be dict, not int'),
]:
    try:
        action()
    except TypeError as error:
        assert str(error) == message, (str(error), message)
    else:
        assert message is None
"#;

const PROXIES: &str = r#"
import _weakref as w
class Vector:
    def __init__(self): self.values = [2, 3, 5]
    def __len__(self): return len(self.values)
    def __getitem__(self, key): return self.values[key]
    def __setitem__(self, key, value): self.values[key] = value
    def __delitem__(self, key): del self.values[key]
    def __contains__(self, value): return value in self.values
    def __iter__(self): return iter(self.values)
    def __reversed__(self): return reversed(self.values)
    def __str__(self): return 'vector'
    def __bytes__(self): return b'vector'
    def __add__(self, other): return 10 + other
    def __radd__(self, other): return other + 20
    def __sub__(self, other): return 10 - other
    def __rsub__(self, other): return other - 20
    def __mul__(self, other): return 10 * other
    def __matmul__(self, other): return 100 + other
    def __pow__(self, exponent, modulus=None): return pow(10, exponent, modulus)
    def __neg__(self): return -10
    def __pos__(self): return 10
    def __abs__(self): return 10
    def __invert__(self): return ~10
    def __int__(self): return 10
    def __float__(self): return 10.5
    def __index__(self): return 10
    def __eq__(self, other): return other == 10
x = Vector()
p = w.proxy(x)
assert type(p) is w.ProxyType
assert w.proxy(x) is p
assert not callable(p)
assert p.__class__ is Vector
assert p.values is x.values
p.note = 3
assert x.note == 3
del p.note
assert not hasattr(x, 'note')
assert str(p) == 'vector'
assert bytes(p) == b'vector'
assert len(p) == 3 and bool(p)
assert p[1] == 3
p[1] = 7
assert x.values == [2, 7, 5]
assert 7 in p
assert list(p) == [2, 7, 5]
assert list(reversed(p)) == [5, 7, 2]
del p[1]
assert x.values == [2, 5]
assert p + 3 == 13
assert 3 + p == 23
assert p - 3 == 7
assert 30 - p == 10
assert p * 3 == 30
assert p @ 3 == 103
assert p ** 2 == 100
assert pow(p, 3, 7) == 6
assert -p == -10 and +p == 10 and abs(p) == 10 and ~p == ~10
assert int(p) == 10 and float(p) == 10.5
assert [0] * p == [0] * 10
assert p == 10
assert p == w.proxy(x)
try:
    hash(p)
except TypeError as error:
    assert str(error) == "unhashable type: 'weakref.ProxyType'"
else:
    raise AssertionError('proxy must be unhashable')
def f(a, *, b=0): return a + b
q = w.proxy(f)
assert type(q) is w.CallableProxyType
assert callable(q)
assert q(4, b=5) == 9
try:
    next(q)
except TypeError as error:
    assert str(error) == "Weakref proxy referenced a non-iterator 'function' object", error
else:
    raise AssertionError('a proxy to a function is not an iterator')
"#;

const COLLECTION: &str = r"
import _weakref as w
import gc
class Target:
    def __hash__(self): return 73
    def __eq__(self, other): return True
events = []
def create():
    x = Target()
    first = w.ref(x, lambda r: events.append(('first', r(), r.__callback__)))
    second = w.ref(x, lambda r: events.append(('second', r(), r.__callback__)))
    cached = w.ref(x)
    assert hash(cached) == 73
    uncached = w.ref(x, None)
    class Sub(w.ref): pass
    uncached = Sub(x)
    proxy = w.proxy(x)
    return first, second, cached, uncached, proxy
first, second, cached, uncached, proxy = create()
gc.collect()
assert first() is second() is cached() is uncached() is None
assert events == [('second', None, None), ('first', None, None)]
assert hash(cached) == 73
assert cached == cached
assert cached != uncached
assert first != second
assert first.__callback__ is None
assert '; dead>' in repr(first)
assert '; dead>' in repr(proxy)
try:
    hash(uncached)
except TypeError as error:
    assert str(error) == 'weak object has gone away'
else:
    raise AssertionError('hash of dead reference')
for action in [lambda: proxy.anything, lambda: str(proxy), lambda: len(proxy), lambda: proxy + 1]:
    try:
        action()
    except ReferenceError as error:
        assert str(error) == 'weakly-referenced object no longer exists'
    else:
        raise AssertionError('dead proxy')
data = {'key': first}
w._remove_dead_weakref(data, 'key')
assert data == {}
x = Target()
live = w.ref(x)
data['key'] = live
w._remove_dead_weakref(data, 'key')
assert data['key'] is live
# A weakref which is itself unreachable must not have its callback invoked.
def abandon():
    x = Target()
    w.ref(x, lambda r: events.append('unreachable callback'))
abandon()
gc.collect()
assert len(events) == 2
";

const ATOMIC_AND_CALLBACK_ERRORS: &str = r"
import _weakref as w
import gc
import sys
class Target: pass
def make_dead():
    x = Target()
    return w.ref(x)
dead = make_dead()
gc.collect()
assert dead() is None, 'atomic removal: source reference cleared'
x = Target()
live = w.ref(x)
data = {}
class Key:
    armed = False
    def __hash__(self): return 123
    def __eq__(self, other):
        if self.armed:
            self.armed = False
            data[self] = live
        return True
stored, query = Key(), Key()
data[stored] = dead
stored.armed = True
w._remove_dead_weakref(data, query)
assert data[stored] is live, 'atomic removal: reentrant equality replacement preserved'
errors = []
old_hook = sys.unraisablehook
sys.unraisablehook = errors.append
def bad_callback(reference):
    raise ValueError('callback failed')
expected_message = 'Exception ignored while calling weakref callback %r' % bad_callback
def create():
    x = Target()
    return w.ref(x, bad_callback)
reference = create()
gc.collect()
sys.unraisablehook = old_hook
assert reference() is None, 'callback error: referent cleared'
assert len(errors) == 1, ('callback error: exactly one unraisable', len(errors))
assert errors[0].object is None, ('callback error: object must be None', errors[0].object)
assert errors[0].exc_type is ValueError, ('callback error: exception type', errors[0].exc_type)
assert str(errors[0].exc_value) == 'callback failed', ('callback error: exception value', str(errors[0].exc_value))
assert errors[0].err_msg == expected_message, ('callback error: exact CPython message', errors[0].err_msg, expected_message)
";

const STDLIB: &str = r"
import weakref
import _weakrefset
import abc
import _py_abc
import copy
import functools
import gc
class Ephemeral:
    pass
ephemeral_values = weakref.WeakValueDictionary()
ephemeral_values['k'] = Ephemeral()
gc.collect()
assert len(ephemeral_values) == 0, 'WeakValueDictionary: module-level stored temporary is not a native root'
def temporary_value_in_function():
    local_values = weakref.WeakValueDictionary()
    local_values['k'] = Ephemeral()
    gc.collect()
    return len(local_values)
assert temporary_value_in_function() == 0, 'WeakValueDictionary: function-level stored temporary is not a native root'
class Target:
    def __init__(self): self.cycle = self
    def method(self, n): return n + 1
    def __del__(self): events.append('del')
x = Target()
values = weakref.WeakValueDictionary()
values['x'] = x
assert values['x'] is x, 'WeakValueDictionary: live lookup'
assert list(values.keys()) == ['x'], 'WeakValueDictionary: live keys'
assert values.copy()['x'] is x, 'WeakValueDictionary: copy preserves referent'
keys = weakref.WeakKeyDictionary()
keys[x] = 'value'
assert keys[x] == 'value', 'WeakKeyDictionary: live lookup'
assert keys.copy()[x] == 'value', 'WeakKeyDictionary: copy preserves entry'
items = weakref.WeakSet([x])
assert x in items and len(items) == 1, 'WeakSet: live membership and size'
assert list(items) == [x], 'WeakSet: live iteration'
method = weakref.WeakMethod(x.method)
assert method()(4) == 5, 'WeakMethod: reconstructed method call'
assert method() == x.method, 'WeakMethod: reconstructed bound-method equality'
assert weakref.WeakMethod(x.method) == method, 'WeakMethod: reference equality'
events = []
finalizer = weakref.finalize(x, events.append, 'finalized')
assert finalizer.alive, 'finalize: initially alive'
assert finalizer.peek()[0] is x, 'finalize: peek referent'
assert finalizer.atexit, 'finalize: default atexit'
finalizer.atexit = False
assert not finalizer.atexit, 'finalize: atexit setter'
del x
gc.collect()
assert not values, ('WeakValueDictionary: collection removes value', len(values))
assert not keys, ('WeakKeyDictionary: collection removes key', len(keys))
assert not items, ('WeakSet: collection removes item', len(items))
assert method() is None, 'WeakMethod: collection clears method'
assert not finalizer.alive, 'finalize: collection marks finalizer dead'
assert events == ['finalized', 'del'], ('finalize: weak callback before finalizer, exactly once', events)
assert finalizer() is None, 'finalize: repeated call returns None'
class Abstract(metaclass=abc.ABCMeta):
    @abc.abstractmethod
    def method(self): pass
class Concrete:
    def method(self): return 9
Abstract.register(Concrete)
assert isinstance(Concrete(), Abstract), 'abc: registered virtual instance'
assert issubclass(Concrete, Abstract), 'abc: registered virtual subclass'
assert copy.copy(weakref.ref(Concrete)) is weakref.ref(Concrete), 'copy: exact ref remains canonical'
@functools.lru_cache(maxsize=2)
def square(x): return x*x
assert square(4) == square(4) == 16, 'functools: cached calls'
";

#[test]
fn references_reuse_subclass_compare_hash_and_expose_callbacks() {
    check(REFERENCES);
}

#[test]
fn eligibility_and_argument_errors_match_cpython() {
    check(ELIGIBILITY_AND_ERRORS);
}

#[test]
fn proxies_forward_attributes_numeric_and_container_operations() {
    check(PROXIES);
}

#[test]
fn collection_clears_references_before_newest_first_callbacks() {
    check(COLLECTION);
}

#[test]
fn dictionary_removal_is_atomic_and_callback_failures_are_unraisable() {
    check(ATOMIC_AND_CALLBACK_ERRORS);
}

#[test]
fn unchanged_weakref_and_dependent_stdlib_modules_work() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(vm, STDLIB);
}

//! Source-driven `_functools` and unchanged `functools.py` interoperability tests.
//!
//! Designed target count: 5 normal Match interpreters plus 1 focused GC-stress
//! Match interpreter; only the small native-only program runs with stress.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

fn run(source: &str) {
    run_with_config(source, support::config(Driver::Match, false, false));
}

fn run_with_config(source: &str, config: vm::VmConfig) {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    execute(vm, source);
}

#[test]
fn focused_native_partial_and_cache_rooting_under_gc_stress() {
    run_with_config(
        r"
import _functools as f
marker = object()
p = f.partial(lambda x, y: [x, y], f.Placeholder, marker)
argument = object()
held = p(argument)
assert held[0] is argument and held[1] is marker
key = f.cmp_to_key(lambda a, b: len(a) - len(b))
assert key([marker]) < key([marker, argument])
cache = f._lru_cache_wrapper(lambda x: [x], 2, False, lambda *args: args)
first = cache(marker)
assert cache(marker) is first
assert cache.cache_info() == (1, 1, 2, 1)
cache.cache_clear()
assert first[0] is marker
",
        support::config(Driver::Match, false, true),
    );
}
fn execute(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<functools test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("namespace");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("name");
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main");
    dict::setitem(&mut vm.rt, namespace, name, main).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_surface_placeholder_reduce_and_key_wrapper() {
    run(r#"
import _functools as f
assert sorted(vars(f)) == ['Placeholder', '_PlaceholderType', '__doc__', '__loader__', '__name__', '__package__', '__spec__', '_lru_cache_wrapper', 'cmp_to_key', 'partial', 'reduce']
assert f.__doc__ == 'Tools that operate on functions.'
assert repr(f.Placeholder) == 'Placeholder'
assert type(f.Placeholder) is f._PlaceholderType
assert f._PlaceholderType() is f.Placeholder
assert f.Placeholder.__reduce__() == 'Placeholder'
assert f.Placeholder.__reduce_ex__(4) == 'Placeholder'
assert f.reduce.__text_signature__ == '($module, function, iterable, /,\n       initial=functools._initial_missing)'
assert f.cmp_to_key.__text_signature__ == '($module, /, mycmp)'
assert f.reduce(lambda x, y: x + y, [1, 2, 3]) == 6
assert f.reduce(lambda x, y: x + y, iter([1, 2]), initial=10) == 13
assert f.reduce(None, [], initial=17) == 17
assert f.reduce(None, [42]) == 42

def error(thunk, cls, message):
    try:
        thunk()
    except cls as exc:
        assert str(exc) == message, (str(exc), message)
    else:
        raise AssertionError(message)
error(lambda: f.reduce(), TypeError, 'reduce() takes at least 2 positional arguments (0 given)')
error(lambda: f.reduce(int, []), TypeError, 'reduce() of empty iterable with no initial value')
error(lambda: f.reduce(int, 0), TypeError, 'reduce() arg 2 must support iteration')
error(lambda: f.reduce(int, [], x=1), TypeError, "reduce() got an unexpected keyword argument 'x'")
error(lambda: f.reduce(function=int, iterable=[]), TypeError, 'reduce() takes at least 2 positional arguments (0 given)')
error(lambda: f.reduce(int, [], 0, initial=1), TypeError, 'reduce() takes at most 3 arguments (4 given)')
error(lambda: f._PlaceholderType(1), TypeError, 'PlaceholderType takes no arguments')
error(lambda: f._PlaceholderType(x=1), TypeError, 'PlaceholderType takes no arguments')
class Broken:
    def __iter__(self): raise TypeError('private')
error(lambda: f.reduce(int, Broken()), TypeError, 'reduce() arg 2 must support iteration')
class Iterator:
    def __iter__(self): return self
    def __next__(self): raise ValueError('next failed')
error(lambda: f.reduce(int, Iterator()), ValueError, 'next failed')

key = f.cmp_to_key(mycmp=lambda a, b: a - b)
assert key.obj is None
assert key.__text_signature__ == '(obj)'
assert type(key).__module__ == 'functools'
assert type(key).__name__ == 'KeyWrapper'
assert type(type(key).obj).__name__ == 'member_descriptor'
assert sorted(vars(type(key))) == ['__call__', '__doc__', '__eq__', '__ge__', '__getattribute__', '__gt__', '__hash__', '__le__', '__lt__', '__module__', '__ne__', '__text_signature__', 'obj']
assert sorted([4, 1, 3, 2], key=key) == [1, 2, 3, 4]
a, b = key(obj=1), key(2)
assert a < b and a <= b and b > a and b >= a and a != b
assert a == key(1)
a.obj = 3
assert a > b
del a.obj
assert a.obj is None
error(lambda: a < b, AttributeError, 'object')
error(lambda: key == key, AttributeError, 'object')
error(lambda: b == 2, TypeError, 'other argument must be K instance')
error(lambda: hash(b), TypeError, "unhashable type: 'functools.KeyWrapper'")
error(lambda: type(key)(), TypeError, "cannot create 'functools.KeyWrapper' instances")
error(lambda: key(), TypeError, "K() missing required argument 'obj' (pos 1)")
error(lambda: key(1, 2), TypeError, 'K() takes at most 1 argument (2 given)')
error(lambda: f.cmp_to_key(a=1, b=2), TypeError, 'cmp_to_key() takes at most 1 keyword argument (2 given)')
class CompareResult:
    def __lt__(self, other): return ('comparison', other)
assert (f.cmp_to_key(lambda a, b: CompareResult())(1) < f.cmp_to_key(None)(2)) == ('comparison', 0)
"#);
}

#[test]
fn partial_placeholders_flattening_state_dict_and_descriptors() {
    run(r#"
from _functools import partial, Placeholder as P

def capture(*args, **kw): return args, kw
p = partial(capture, P, 2, P, 4, color='red')
assert p(1, 3, 5, color='blue', extra=6) == ((1, 2, 3, 4, 5), {'color': 'blue', 'extra': 6})
assert p.keywords == {'color': 'red'}
q = partial(p, P, 30, 50, color='green')
assert q.func is capture and q.args == (P, 2, 30, 4, 50)
assert q(10) == ((10, 2, 30, 4, 50), {'color': 'green'})
large = partial(capture, *range(24))
assert large(*range(24, 48), **{'k' + str(i): i for i in range(24)}) == (tuple(range(48)), {'k' + str(i): i for i in range(24)})
r = partial(p, 10)
assert r.args == (10, 2, P, 4)
assert r(30)[0] == (10, 2, 30, 4)
assert partial(p).args is p.args
assert partial(p).func is capture
assert p.__dict__ == {}
assert partial(p).func is p
p.note = 42
assert p.__dict__ == {'note': 42}
namespace = {'x': 8}
p.__dict__ = namespace
assert p.__dict__ is namespace and p.x == 8
assert type(partial.func).__name__ == 'member_descriptor'
# CPython's C-ABI vectorcall-offset descriptor is deliberately absent on x2.
assert sorted(vars(partial)) == ['__call__', '__class_getitem__', '__delattr__', '__dict__', '__doc__', '__get__', '__getattribute__', '__module__', '__new__', '__reduce__', '__repr__', '__setattr__', '__setstate__', 'args', 'func', 'keywords']
for name in ('func', 'args', 'keywords'):
    try: setattr(p, name, None)
    except AttributeError as exc: assert str(exc) == 'readonly attribute'
    else: raise AssertionError(name)
try: del p.__dict__
except TypeError as exc: assert str(exc) == 'cannot delete __dict__'
else: raise AssertionError('dict deletion')
for args, kw, message in [((capture, P), {}, 'trailing Placeholders are not allowed'), ((capture,), {'x': P}, 'Placeholder cannot be passed as a keyword argument')]:
    try: partial(*args, **kw)
    except TypeError as exc: assert str(exc) == message
    else: raise AssertionError(message)
try: partial(capture, P, 2, P, 4)(1)
except TypeError as exc: assert str(exc) == "missing positional arguments in 'partial' call; expected at least 2, got 1"
else: raise AssertionError('placeholder arity')

class C:
    method = partial(capture, 'prefix')
c = C()
assert c.method(3)[0] == ('prefix', c, 3)
assert C.method is C.__dict__['method']
assert c.method.__self__ is c
assert c.method.__func__ is C.method
assert p.__get__(None, C) is p
class Sub(partial): pass
sub = Sub(capture, 1)
assert sub(2)[0] == (1, 2)
assert sub.__class__ is Sub
class Meta(type):
    def __getattribute__(cls, name):
        if name in ('__module__', '__qualname__'): return 'intercepted'
        return super().__getattribute__(name)
class ReprPartial(partial, metaclass=Meta): pass
assert repr(ReprPartial(int)) == "__main__.ReprPartial(<class 'int'>)"
assert partial[int].__origin__ is partial
assert partial[int].__args__ == (int,)

stateful = partial(capture, 1)
reduced = stateful.__reduce__()
assert reduced == (partial, (capture,), (capture, (1,), {}, None))
stateful.__dict__
assert stateful.__reduce__()[2][3] == {}
keywords = {'k': 5}
namespace = {'note': 'restored'}
stateful.__setstate__((capture, (P, 2), keywords, namespace))
assert stateful(1) == ((1, 2), {'k': 5})
assert stateful.keywords is keywords and stateful.__dict__ is namespace
for state in [None, (), (None, (), {}, {}), (capture, [], {}, {}), (capture, (), [], {}), (capture, (), {}, [])]:
    try: stateful.__setstate__(state)
    except TypeError as exc: assert str(exc) == 'invalid partial state'
    else: raise AssertionError(state)
assert stateful(1)[0] == (1, 2)
try: stateful.__setstate__((capture, (P,), {}, None))
except TypeError as exc: assert str(exc) == 'trailing Placeholders are not allowed'
else: raise AssertionError('state placeholder')
class D(dict):
    def __iter__(self): raise AssertionError('raw copy must not iterate')
stateful.__setstate__((capture, (), D(k=8), None))
assert type(stateful.keywords) is dict and stateful()[1] == {'k': 8}
class T(tuple):
    def __iter__(self): return iter((9,))
stateful.__setstate__((capture, T((1, 2)), None, None))
assert stateful.args == (9,)
recursive = partial(list)
recursive.keywords['x'] = recursive
assert repr(recursive) == "functools.partial(<class 'list'>, x=...)"
recursive.__setstate__((recursive, (), {}, None))
assert repr(recursive) == 'functools.partial(...)'
"#);
}

#[test]
fn lru_limits_exact_keys_and_single_hash_eviction() {
    run(r#"
from _functools import _lru_cache_wrapper as Cache

def info(*args): return args
calls = []
def f(*args, **kw):
    calls.append((args, kw))
    return len(calls)
for maximum in (None, 2, 0, -2):
    wrapped = Cache(f, maximum, False, info)
    calls.clear()
    assert wrapped(1) == 1
    assert wrapped(1) == (2 if maximum in (0, -2) else 1)
    assert wrapped.cache_info() == ((0, 2, 0, 0) if maximum in (0, -2) else (1, 1, maximum, 1))
    assert wrapped.cache_clear() is None
    assert wrapped.cache_info() == (0, 0, 0 if maximum == -2 else maximum, 0)

calls.clear()
cached = Cache(f, 2, False, info)
assert [cached(1), cached(2), cached(1), cached(3), cached(2)] == [1, 2, 1, 3, 4]
assert cached.cache_info() == (1, 4, 2, 2)
for typed in (False, True):
    calls.clear()
    cached = Cache(f, None, typed, info)
    assert cached(1) == 1
    assert cached(1.0) == 2
    assert cached(True) == (3 if typed else 2)
    assert cached(1) == 1
    cached.cache_clear()
    calls.clear()
    assert cached(1, 2) == 1
    assert cached(1.0, 2.0) == (2 if typed else 1)
    cached.cache_clear()
    calls.clear()
    assert cached(x=1, y=2) == 1
    assert cached(y=2, x=1) == 2
    assert cached(x=1, y=2) == 1
    assert cached(1, 2) == 3

hash_calls = []
class Key:
    def __init__(self, value): self.value = value
    def __hash__(self): hash_calls.append(self.value); return self.value
    def __eq__(self, other): return isinstance(other, Key) and self.value == other.value
cached = Cache(lambda x: x.value, 1, False, info)
a, b = Key(10), Key(20)
assert cached(a) == 10
assert hash_calls == [10]
assert cached(a) == 10
assert hash_calls == [10, 10]
assert cached(b) == 20
assert hash_calls == [10, 10, 20]
assert cached(Key(20)) == 20
assert hash_calls == [10, 10, 20, 20]
large = Cache(lambda *args, **kw: (args, kw), 2, True, info)
expected = (tuple(range(24)), {'k' + str(i): i for i in range(24)})
assert large(*expected[0], **expected[1]) == expected
assert large(*expected[0], **expected[1]) == expected
assert large.cache_info() == (1, 1, 2, 1)
zero = Cache(lambda value: value, 0, False, info)
assert zero([]) == []
try: Cache(lambda x: x, None, False, info)([])
except TypeError: pass
else: raise AssertionError('unhashable argument')

class Index:
    def __index__(self): return 3
assert Cache(f, Index(), True, info).cache_info() == (0, 0, 3, 0)
for maximum, cls, message in [(1.2, TypeError, 'maxsize should be integer or None'), (10**99, OverflowError, "cannot fit 'int' into an index-sized integer")]:
    try: Cache(f, maximum, False, info)
    except cls as exc: assert str(exc) == message
    else: raise AssertionError(message)
events = []
class Truth:
    def __bool__(self): events.append('typed'); return True
try: Cache(0, Index(), Truth(), info)
except TypeError as exc: assert str(exc) == 'the first argument must be callable'
else: raise AssertionError('callable')
assert events == ['typed']
"#);
}

#[test]
fn lru_reentrant_misses_clear_failures_and_descriptors() {
    run(r"
from _functools import _lru_cache_wrapper as Cache

def info(*args): return args
for limit in (None, 2, 0):
    active = False
    def recursive(x):
        global active
        if not active:
            active = True
            try: return ('outer', cached(x))
            finally: active = False
        return 'inner'
    cached = Cache(recursive, limit, False, info)
    assert cached(1) == ('outer', 'inner')
    assert cached(1) == ('inner' if limit == 2 else ('outer', 'inner'))
    assert cached.cache_info() == ((0, 4, 0, 0) if limit == 0 else (1, 2, limit, 1))

failures = []
def fail(x):
    failures.append(x)
    raise ValueError('failure')
cached = Cache(fail, 3, False, info)
for _ in range(2):
    try: cached(1)
    except ValueError as exc: assert str(exc) == 'failure'
    else: raise AssertionError('failed call cached')
assert failures == [1, 1] and cached.cache_info() == (0, 2, 3, 0)

def clearing(x):
    cached.cache_clear()
    return x * 2
cached = Cache(clearing, 2, False, info)
assert cached(4) == 8
assert cached.cache_info() == (0, 0, 2, 1)
assert cached(4) == 8
assert cached.cache_info() == (1, 0, 2, 1)

class Collision:
    def __init__(self, value, hash_value):
        self.value = value
        self.hash_value = hash_value
        self.comparisons = 0
        self.raise_on = 0
    def __hash__(self): return self.hash_value
    def __eq__(self, other):
        self.comparisons += 1
        if self.comparisons == self.raise_on:
            raise ValueError('insertion comparison')
        return self.value == other.value
oldest, collision, incoming = Collision('old', 1), Collision('kept', 0), Collision('new', 0)
cached = Cache(lambda key: key.value, 2, False, info)
assert cached(oldest) == 'old' and cached(collision) == 'kept'
collision.raise_on = 3
try: cached(incoming)
except ValueError as exc: assert str(exc) == 'insertion comparison'
else: raise AssertionError('insertion must fail after eviction')
assert cached.cache_info() == (0, 3, 2, 1)
assert cached(collision) == 'kept'
assert cached(oldest) == 'old'
assert cached.cache_info() == (1, 4, 2, 2)

class ClearingKey:
    clear = False
    def __hash__(self): return 0
    def __eq__(self, other):
        if self.clear:
            self.clear = False
            cached.cache_clear()
        return True
first, second = ClearingKey(), ClearingKey()
cached = Cache(lambda key: key, 1, False, info)
assert cached(first) is first
first.clear = True
assert cached(second) is second
assert cached.cache_info() == (0, 1, 1, 1)
assert cached(second) is second

class C:
    def implementation(self, x): return self, x
    method = Cache(implementation, 2, False, info)
c = C()
assert c.method(7) == (c, 7)
assert c.method(7) == (c, 7)
assert C.method.cache_info() == (1, 1, 2, 1)
assert c.method.__self__ is c and c.method.__func__ is C.method
assert C.method.__get__(None, C) is C.method
assert C.method.__copy__(1, 2) is C.method
assert C.method.__deepcopy__({}) is C.method
C.method.__qualname__ = 'cached_method'
assert C.method.__reduce__() == 'cached_method'
C.method.__dict__ = {'note': 42}
assert C.method.note == 42
");
}

#[test]
fn real_functools_layer_partialmethod_metadata_and_weakrefs() {
    run(r"
import functools as f
import _functools as native
import weakref
assert f.partial is native.partial and f.Placeholder is native.Placeholder
assert sorted(vars(native._lru_cache_wrapper)) == ['__call__', '__copy__', '__deepcopy__', '__dict__', '__doc__', '__get__', '__module__', '__new__', '__reduce__', 'cache_clear', 'cache_info']
assert f.reduce is native.reduce and f.cmp_to_key is native.cmp_to_key

def capture(*args, **kw): return args, kw
class C:
    def method(self, *args, **kw): return self, args, kw
    first = f.partialmethod(method, f.Placeholder, 2)
    nested = f.partialmethod(first, 1, extra=3)
    static = f.partialmethod(staticmethod(capture), 4)
    cls = f.partialmethod(classmethod(capture), 5)
c = C()
assert c.first(1, 3) == (c, (1, 2, 3), {})
assert c.nested() == (c, (1, 2), {'extra': 3})
assert C.first(c, 1) == (c, (1, 2), {})
assert c.static() == ((4,), {})
assert c.cls() == ((C, 5), {})
class Callable:
    def __call__(self, *args, **kw): return args, kw
class D:
    method = f.partialmethod(Callable(), f.Placeholder, 2)
d = D()
assert d.method(1)[0] == (d, 1, 2)

@f.lru_cache(maxsize=2, typed=True)
def wrapped(value):
    'wrapped documentation'
    return value * 2
assert type(wrapped) is native._lru_cache_wrapper
assert wrapped.__wrapped__(3) == 6
assert wrapped.__name__ == 'wrapped' and wrapped.__doc__ == 'wrapped documentation'
assert wrapped.cache_parameters() == {'maxsize': 2, 'typed': True}
assert wrapped(3) == wrapped(3) == 6
assert wrapped.cache_info().hits == 1
assert wrapped.cache_info().misses == 1
assert wrapped.cache_info().maxsize == 2
assert wrapped.cache_info().currsize == 1
assert weakref.ref(wrapped)() is wrapped
p = f.partial(capture, 1)
assert weakref.ref(p)() is p
@f.cache
def unlimited(x): return x
assert unlimited.cache_parameters() == {'maxsize': None, 'typed': False}
assert unlimited(1) == 1 and unlimited(1) == 1
assert unlimited.cache_info().hits == 1
@f.lru_cache
def direct(x): return x + 1
assert direct(1) == 2 and direct(1) == 2
assert direct.cache_parameters() == {'maxsize': 128, 'typed': False}
");
}

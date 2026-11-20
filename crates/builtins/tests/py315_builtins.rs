//! CPython 3.15 builtins: `frozendict`, `sentinel`, `ImportCycleError` and the changed
//! messages, checked by one Python program whose expectations come from CPython 3.15.2.
mod support;

use objects::dict;
use vm::Driver;

#[test]
fn python_315_builtins_behave_as_cpython() {
    run(PROGRAM);
}

fn run(program: &str) {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("install");
    let unit = support::compile(vm, program, "<py315 builtins>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let builtins = vm.builtins();
    let function = vm::function::new(vm, code, globals, builtins).expect("function");
    vm::call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn bytearray_prefix_consumption_refill_and_reentrant_aliases() {
    run(r#"
b = bytearray(range(64))
expected = bytes(b)
for i in range(96):
    if i % 2:
        assert b.take_bytes(5) == expected[:5]
    else:
        del b[:5]
    block = bytes([i]) * 5
    b.extend(block)
    expected = expected[5:] + block
    assert b == expected
b[:32] = b'X'
expected = b'X' + expected[32:]
b.resize(5)
assert b == expected[:5]
b.resize(8)
assert b == expected[:5] + b'\0\0\0'
expected = bytes(b) * 2
b.extend(b)
assert b == expected
try:
    b += b
except BufferError:
    pass
else:
    raise AssertionError("nonempty self-concatenation must pin the RHS")
assert b.take_bytes() == expected
b += b
assert b == b''

class Index:
    def __index__(self):
        del b[:2]
        return -1
b.extend(b'abcde')
assert b.take_bytes(Index()) == b'cd' and b == b'e'
import sys
try:
    b.resize(sys.maxsize)
except MemoryError:
    pass
else:
    raise AssertionError("capacity must include room for the trailing NUL")
assert b == b'e'

class Provider:
    def __buffer__(self, flags):
        b.append(33)
        return memoryview(self.source)
    def __release_buffer__(self, view):
        released.append(bytes(b))

p = Provider()
p.source = b'x'
released = []
b.extend(p)
b += p
assert released == [b'ex!', b'ex!!x']
p.source = b
try:
    b += p
except BufferError:
    pass
else:
    raise AssertionError("resize while the provider exports the receiver")
assert released[-1] == b'ex!!x!' and b == b'ex!!x!'
"#);
}

const PROGRAM: &str = r#"

# frozendict
fd = frozendict({'a': 1, 'b': 2})
assert type(fd).__mro__ == (frozendict, object)
assert repr(fd) == "frozendict({'a': 1, 'b': 2})" and repr(frozendict()) == 'frozendict()'
assert frozendict(a=1, b=2) == fd == {'a': 1, 'b': 2} and {'b': 2, 'a': 1} == fd
assert frozendict([('a', 1)], b=2) == fd and frozendict(fd) is fd
assert hash(fd) == hash(frozenset(fd.items())) and hash(frozendict()) == hash(frozenset())
assert len(fd) == 2 and fd['a'] == 1 and 'a' in fd and 'z' not in fd and list(fd) == ['a', 'b']
assert list(reversed(fd)) == ['b', 'a'] and fd.get('z', 5) == 5 and fd.get('a') == 1
assert list(fd.keys()) == ['a', 'b'] and list(fd.values()) == [1, 2] and list(fd.items()) == [('a', 1), ('b', 2)]
assert repr(fd.keys().mapping) == "mappingproxy(frozendict({'a': 1, 'b': 2}))"
assert fd.copy() is fd and frozendict.fromkeys('ab', 0) == {'a': 0, 'b': 0}
r = fd | {'c': 3}
assert type(r) is frozendict and r == {'a': 1, 'b': 2, 'c': 3}
r = {'c': 3} | fd
assert type(r) is dict and list(r) == ['c', 'a', 'b']
assert dict.__or__({'c': 3}, fd) == {'c': 3, 'a': 1, 'b': 2} and type(dict.__ror__({'c': 3}, fd)) is frozendict
d = {'z': 0}; d.update(fd); d |= fd
assert d == {'z': 0, 'a': 1, 'b': 2} and dict(fd) == fd and {**fd} == fd
assert fd.__getnewargs__() == ({'a': 1, 'b': 2},) and type(fd.__getnewargs__()[0]) is dict
assert fd.__or__(1) is NotImplemented and fd.__ror__(1) is NotImplemented and fd.__eq__(1) is NotImplemented
x = fd; x |= {'q': 0}
assert x == {'a': 1, 'b': 2, 'q': 0} and fd == {'a': 1, 'b': 2}
def error(f):
    try: f()
    except Exception as e: return f'{type(e).__name__}: {e}'
    return None
def setitem(): fd['a'] = 3
def delitem(): del fd['a']
def setattr_(): fd.x = 1
assert error(setitem) == "TypeError: 'frozendict' object does not support item assignment"
assert error(delitem) == "TypeError: 'frozendict' object does not support item deletion"
assert error(setattr_) == "AttributeError: 'frozendict' object has no attribute 'x' and no __dict__ for setting new attributes"
assert error(lambda: fd[[]]) == "TypeError: cannot use 'list' as a frozendict key (unhashable type: 'list')"
assert error(lambda: [] in fd) == "TypeError: cannot use 'list' as a frozendict key (unhashable type: 'list')"
assert error(lambda: fd['z']) == "KeyError: 'z'"
assert error(lambda: hash(frozendict(a=[]))) == "TypeError: unhashable type: 'list'"
assert error(lambda: frozendict({}, {})) == 'TypeError: frozendict expected at most 1 argument, got 2'
assert error(lambda: frozendict([1])) == 'TypeError: object is not iterable'
assert error(lambda: fd < fd) == "TypeError: '<' not supported between instances of 'frozendict' and 'frozendict'"
assert error(lambda: type('X', (), 1)) == 'TypeError: type.__new__() argument 3 must be dict or frozendict, not int'
assert type('X', (), frozendict(a=1)).a == 1
class Sub(frozendict):
    pass
s = Sub(a=1)
assert repr(s) == "Sub({'a': 1})" and repr(Sub()) == 'Sub()' and type(s.copy()) is frozendict
assert type(s | {}) is frozendict and type(Sub.fromkeys('a')) is Sub
match fd:
    case {'a': 1}: matched = True
    case _: matched = False
assert matched

# sentinel
S = sentinel('S')
R = sentinel('R', repr='<R>')
assert type(S).__mro__ == (sentinel, object) and repr(S) == 'S' and str(R) == '<R>'
assert S.__name__ == 'S' and S.__module__ == globals().get('__name__') and S == S and S != R and bool(S)
assert S.__copy__() is S and S.__deepcopy__({}) is S and S.__reduce__() == 'S'
assert hash(S) == object.__hash__(S)
assert error(lambda: sentinel()) == 'TypeError: sentinel() takes exactly 1 positional argument (0 given)'
assert error(lambda: sentinel(1)) == 'TypeError: sentinel() argument 1 must be str, not int'
assert error(lambda: sentinel('a', repr=1)) == "TypeError: sentinel() argument 'repr' must be str or None, not int"
assert error(lambda: sentinel('a', module='m')) == "TypeError: sentinel() got an unexpected keyword argument 'module'"
assert error(lambda: type('T', (sentinel,), {})) == "TypeError: type 'sentinel' is not an acceptable base type"
def set_name(): S.__name__ = 'x'
assert error(set_name) == 'AttributeError: readonly attribute'
del R.__module__
assert error(lambda: R.__module__) == "AttributeError: 'sentinel' object has no attribute '__module__'"
assert error(lambda: S < S) == "TypeError: '<' not supported between instances of 'sentinel' and 'sentinel'"
assert error(lambda: format(S, 'x')) == 'TypeError: unsupported format string passed to sentinel.__format__'

# ImportError repr, ImportCycleError
assert repr(ImportError('i', name='mod', path='p')) == "ImportError('i', name='mod', path='p')"
assert repr(ImportError(name='mod')) == "ImportError(name='mod')"
assert repr(ModuleNotFoundError('x', name='y')) == "ModuleNotFoundError('x', name='y')"
assert ImportCycleError.__mro__[1] is ImportError and ImportCycleError.__doc__ == 'Import produces a cycle.'
assert repr(ImportCycleError('m', name='a')) == "ImportCycleError('m', name='a')"

# messages
class B:
    def __bool__(self): return 1
class I:
    def __index__(self): return 1.0
class IT:
    def __iter__(self): return []
assert error(lambda: bool(B())) == 'TypeError: B.__bool__() must return a bool, not int'
assert error(lambda: [1][I()]) == 'TypeError: I.__index__() must return an int, not float'
assert error(lambda: iter(IT())) == 'TypeError: IT.__iter__() must return an iterator, not list'
assert error(lambda: '%d' % 'x') == 'TypeError: format argument: %d requires a real number, not str'
assert error(lambda: [1][:'x']) == 'TypeError: slice indices must be integers or have an __index__ method'
assert error(lambda: type('A', (int,), {'__slots__': ('a',)})) == "TypeError: arbitrary __slots__ not supported for subtype of 'int'"
class T(tuple):
    __slots__ = ('a',)
t = T((1, 2)); t.a = 5
assert t == (1, 2) and t.a == 5
b = bytearray(b'abc')
assert b.take_bytes(2) == b'ab' and b == bytearray(b'c') and b'aaa'.replace(b'a', b'b', count=1) == b'baa'
assert repr(object.__init__) == "<slot wrapper '__init__'>"
class A: pass
assert A.__dict__['__dict__'].__objclass__ is object
assert error(lambda: A.__dict__['__dict__'].__get__(1)) == 'AttributeError: This object has no __dict__'
assert vars(str)['maketrans'].__name__ == 'maketrans'

# builtin_function_or_method.__module__ is a writable member (numpy sets it)
import math
assert math.sqrt.__module__ == 'math' and [].append.__module__ is None and len.__module__ == 'builtins'
math.sqrt.__module__ = 'numpy'
assert math.sqrt.__module__ == 'numpy'
del math.sqrt.__module__
assert math.sqrt.__module__ is None
math.sqrt.__module__ = 'math'
assert type(type(len).__dict__['__module__']).__name__ == 'member_descriptor'
def set_name(): list.append.__name__ = 'x'
def set_qualname(): list.append.__qualname__ = 'x'
def set_doc(): len.__doc__ = 'x'
assert error(set_name) == 'AttributeError: readonly attribute'
assert error(set_qualname) == "AttributeError: attribute '__qualname__' of 'method_descriptor' objects is not writable"
assert error(set_doc) == "AttributeError: attribute '__doc__' of 'builtin_function_or_method' objects is not writable"
assert repr(type(list.append).__dict__['__name__']) == "<member '__name__' of 'method_descriptor' objects>"
"#;

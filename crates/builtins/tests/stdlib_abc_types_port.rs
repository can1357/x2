//! The `types`, `abc` and `_collections_abc` ports against their sources.
//!
//! One program records the three modules' surfaces (names, class namespaces in order,
//! docstrings, abstract methods, slots) and behavior (`types.new_class` and friends,
//! `DynamicClassAttribute`, `types.coroutine`, abstract instantiation, `register()` and the ABC
//! caches, `update_abstractmethods`, `isinstance` of builtin objects against every collection
//! ABC, the mixin methods, `Callable[...]`, the deprecated `ByteString`). It runs once with the
//! ports and once with `-X native_stdlib=off`; the records must be equal. A ported function
//! being a builtin is normalized in the program.
//!
//! Budget: two Match interpreters, normal GC.

mod support;

use objects::list::List;
use objects::{Gc, dict, intern, string};
use vm::import::{NativeStdlib, set_native_stdlib};
use vm::{call, function};

const REPORT: &str = r#"
import sys, warnings
import types, abc, _collections_abc as cabc
import collections.abc as public_abc

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error))

def surface(module, homes):
    note('dir', module.__name__, dir(module))
    note('all', module.__name__, getattr(module, '__all__', None))
    note('doc', module.__name__, repr(module.__doc__))
    for name in list(vars(module)):
        if name.startswith('__') and name != '__all__':
            continue
        value = vars(module)[name]
        kind = type(value).__name__
        note('name', module.__name__, name, 'function' if kind == 'builtin_function_or_method' else kind)
        if isinstance(value, type) and value.__module__ in homes:
            note('class', name, value.__module__, value.__qualname__, type(value).__name__,
                 [base.__qualname__ for base in value.__mro__], list(vars(value)), repr(value.__doc__),
                 getattr(value, '__firstlineno__', None), sorted(getattr(value, '__abstractmethods__', ())),
                 vars(value).get('__slots__', 'no slots'))

surface(types, {'types'})
surface(abc, {'abc'})
surface(cabc, {'collections.abc'})
note('public', public_abc.Mapping is cabc.Mapping, sorted(public_abc.__all__) == sorted(cabc.__all__))

# types
import sys as _sys
note('identities', types.SimpleNamespace is type(_sys.implementation), types.MappingProxyType is type(type.__dict__),
     types.GenericAlias is type(list[int]), types.FunctionType is type(note), types.ModuleType is type(_sys),
     types.NoneType is type(None), types.UnionType is type(int | str))
class Meta(type):
    @classmethod
    def __prepare__(mcls, name, bases, **kwds):
        return {'prepared': kwds}
class Base(metaclass=Meta):
    pass
note('prepare_class', types.prepare_class('X', (Base,), {'flag': 1}))
made = types.new_class('Made', (Base,), {}, lambda ns: ns.update(extra=3))
note('new_class', type(made).__name__, made.__name__, made.prepared, made.extra)
class Entry:
    def __mro_entries__(self, bases):
        return (dict,)
note('resolve_bases', types.resolve_bases((Entry(), int)), [type(b).__name__ for b in types.get_original_bases(types.new_class('R', (Entry(),)))])
attempt('get_original_bases', lambda: types.get_original_bases(3))
class WithDca:
    @types.DynamicClassAttribute
    def attr(self):
        'the doc'
        return 5
note('dca', WithDca().attr, type(WithDca.__dict__['attr']).__name__, WithDca.__dict__['attr'].__doc__)
attempt('dca class', lambda: WithDca.attr)
def gen():
    yield 1
coro = types.coroutine(gen)
note('coroutine', coro is gen, bool(gen.__code__.co_flags & 0x100))
note('wrapper', [name for name in vars(types._GeneratorWrapper)])

# abc
class Shape(abc.ABC):
    @abc.abstractmethod
    def area(self): ...
    @property
    @abc.abstractmethod
    def sides(self): ...
attempt('abstract', lambda: Shape())
class Square(Shape):
    def area(self): return 4
    sides = 4
note('concrete', Square().area(), sorted(Shape.__abstractmethods__), Square.__abstractmethods__, type(Shape).__name__)
class Virtual(abc.ABC):
    pass
token = abc.get_cache_token()
note('register', Virtual.register(int) is int, isinstance(3, Virtual), issubclass(bool, Virtual),
     abc.get_cache_token() > token, issubclass(str, Virtual))
registry, cache, negative, version = abc._get_dump(Virtual)
note('dump', sorted(c.__name__ for c in (x() for x in registry)), sorted(c.__name__ for c in (x() for x in cache)))
import io
buffer = io.StringIO()
Virtual._dump_registry(buffer)
note('dump text', buffer.getvalue().splitlines()[0])
Virtual._abc_registry_clear(); Virtual._abc_caches_clear()
note('cleared', isinstance(3, Virtual))
class Later(abc.ABC):
    @abc.abstractmethod
    def f(self): ...
Later.f = lambda self: 1
abc.update_abstractmethods(Later)
note('update', Later.__abstractmethods__, Later().f())
note('legacy', type(abc.abstractclassmethod(lambda cls: 1)).__name__, abc.abstractproperty.__isabstractmethod__)
note('meta docs', abc.ABCMeta.register.__doc__, abc.ABCMeta.__instancecheck__.__doc__, abc.ABC.__slots__)

# _collections_abc
samples = [[], (), {}, set(), frozenset(), '', b'', bytearray(), range(1), iter([]), iter({}), {}.keys(),
           {}.values(), {}.items(), (x for x in ()), memoryview(b''), 3, None, len, type.__dict__]
for name in cabc.__all__:
    klass = getattr(cabc, name)
    note('isinstance', name, [isinstance(sample, klass) for sample in samples])
class Box(cabc.Mapping):
    def __init__(self, data): self.data = data
    def __getitem__(self, key): return self.data[key]
    def __iter__(self): return iter(self.data)
    def __len__(self): return len(self.data)
box = Box({'a': 1, 'b': 2})
note('mapping', box.get('a'), box.get('z', 0), list(box.keys()), list(box.items()), list(box.values()),
     'a' in box, box == {'a': 1, 'b': 2}, box.keys() & {'a'}, sorted(box.items() | {('c', 3)}))
class Bag(cabc.MutableSet):
    def __init__(self, items=()): self.items = set(items)
    def __contains__(self, item): return item in self.items
    def __iter__(self): return iter(sorted(self.items))
    def __len__(self): return len(self.items)
    def add(self, item): self.items.add(item)
    def discard(self, item): self.items.discard(item)
bag = Bag([1, 2, 3])
bag |= {4}; bag -= {1}
note('mutableset', list(bag), list(bag & {2, 9}), bag <= {2, 3, 4, 5}, bag.isdisjoint({7}), bag.pop() in (2, 3, 4))
class Row(cabc.MutableSequence):
    def __init__(self): self.items = []
    def __getitem__(self, index): return self.items[index]
    def __setitem__(self, index, value): self.items[index] = value
    def __delitem__(self, index): del self.items[index]
    def __len__(self): return len(self.items)
    def insert(self, index, value): self.items.insert(index, value)
row = Row()
row.extend([3, 1, 2]); row.append(5); row.reverse(); row += [7]
note('mutablesequence', list(row), row.index(1), row.count(5), list(reversed(row)), 2 in row, row.pop(), row.items)
attempt('index missing', lambda: row.index(42))
note('callable alias', cabc.Callable[[int], str], cabc.Callable[..., int].__args__)
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    byte_string = cabc.ByteString
    note('bytestring', byte_string.__name__, [str(w.category.__name__) for w in caught], isinstance(b'', byte_string))
attempt('missing', lambda: cabc.Missing)
note('check_methods', cabc._check_methods(list, '__len__', '__iter__'), cabc._check_methods(int, '__len__'))
note('iterators', cabc.str_iterator.__name__, cabc.longrange_iterator.__name__, cabc.zip_iterator.__name__,
     cabc.framelocalsproxy.__name__, cabc.coroutine.__name__, cabc.async_generator.__name__)

import builtins

def fresh(name, blocked):
    """`name` imported anew while `sys.modules` blocks `blocked`, as `import_fresh_module` does."""
    saved = {n: sys.modules.pop(n, None) for n in [name] + blocked}
    try:
        for b in blocked:
            sys.modules[b] = None
        return __import__(name)
    finally:
        for n, m in saved.items():
            if m is None:
                sys.modules.pop(n, None)
            else:
                sys.modules[n] = m
py_types = fresh('types', ['_types'])
note('blocked _types', py_types.FunctionType is types.FunctionType, py_types.SimpleNamespace is types.SimpleNamespace, sorted(n for n in py_types.__all__)[:6])
py_abc = fresh('abc', ['_abc'])
note('blocked _abc', py_abc.ABCMeta.__module__, type(py_abc.ABCMeta.register).__name__, py_abc.ABCMeta is abc.ABCMeta)

import typing
@typing.runtime_checkable
class HasX(typing.Protocol):
    x: int
class WithX:
    x = 1
note('protocol', isinstance(WithX(), HasX), isinstance(3, HasX))
attempt('protocol issubclass', lambda: issubclass(WithX, HasX))
@typing.runtime_checkable
class Closeable(typing.Protocol):
    def close(self): ...
note('protocol methods', issubclass(WithX, Closeable), isinstance(io.StringIO(), Closeable))

builtins.PORT_REPORT = out
"#;

/// The report of a fresh interpreter whose ports follow `setting`.
fn report(setting: &NativeStdlib) -> Vec<String> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    set_native_stdlib(vm, setting).expect("switch");
    let unit = support::compile(vm, REPORT, "<port report>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = string::from_str(&mut vm.rt, "port_report").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("__name__");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let builtins = Gc::<dict::Dict>::downcast(vm.builtins()).expect("the builtins namespace");
    let key = intern::intern_static(&mut vm.rt, "PORT_REPORT").expect("key");
    let lines = dict::lookup(&mut vm.rt, builtins, key).expect("lookup").expect("the report");
    let lines = Gc::<List>::exact(lines).expect("a list");
    (0..objects::list::len(lines))
        .map(|index| support::text(objects::list::item_at(lines, index).expect("in range")))
        .collect()
}

#[test]
fn the_ports_report_what_the_sources_report() {
    let source = report(&NativeStdlib::Off);
    let ported = report(&NativeStdlib::On);
    for (line, (expected, got)) in source.iter().zip(&ported).enumerate() {
        assert_eq!(got, expected, "record {line}");
    }
    assert_eq!(ported.len(), source.len());
}

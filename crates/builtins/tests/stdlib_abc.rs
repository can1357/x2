//! Oracle-derived tests for `_abc`, `abc` and collection registration flags.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<stdlib _abc test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("set module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

const SOURCE: &str = r"
import _abc, abc
assert sorted(vars(_abc)) == ['__doc__', '__loader__', '__name__', '__package__', '__spec__', '_abc_init', '_abc_instancecheck', '_abc_register', '_abc_subclasscheck', '_get_dump', '_reset_caches', '_reset_registry', 'get_cache_token']
assert _abc.__doc__ == 'Module contains faster C implementation of abc.ABCMeta'
class Abstract(abc.ABC):
    @abc.abstractmethod
    def f(self): pass
    @property
    @abc.abstractmethod
    def value(self): pass
assert Abstract.__abstractmethods__ == frozenset(('f', 'value'))
try:
    Abstract()
except TypeError:
    pass
else:
    raise AssertionError('abstract class was instantiated')
class Concrete(Abstract):
    def f(self): return 1
    value = 2
assert Concrete.__abstractmethods__ == frozenset()
assert Concrete().f() == 1
Concrete.f = abc.abstractmethod(lambda self: None)
assert abc.update_abstractmethods(Concrete) is Concrete
assert Concrete.__abstractmethods__ == frozenset(('f',))
class Decorated(abc.ABC):
    @classmethod
    @abc.abstractmethod
    def first(cls): pass
    @staticmethod
    @abc.abstractmethod
    def second(): pass
assert Decorated.__abstractmethods__ == frozenset(('first', 'second'))
class MutableMarker:
    @property
    def __isabstractmethod__(self):
        Mutating.added = 123
        return True
class Mutating: method = MutableMarker()
_abc._abc_init(Mutating)
assert Mutating.__abstractmethods__ == frozenset(('method',)) and Mutating.added == 123
class A(abc.ABC): pass
class B: pass
class Child(B): pass
before = abc.get_cache_token()
assert not issubclass(B, A)
registry, positive, negative, version = _abc._get_dump(A)
assert registry == positive == set()
assert {r() for r in negative} == {B} and version == before
assert A.register(B) is B
assert abc.get_cache_token() == before + 1
registry, positive, negative, version = _abc._get_dump(A)
assert {r() for r in registry} == {B}
import _weakref
assert all(isinstance(r, _weakref.ReferenceType) for r in registry | negative)
assert positive == set() and {r() for r in negative} == {B} and version == before
assert issubclass(B, A)
registry, positive, negative, version = _abc._get_dump(A)
assert positive == negative == set() and version == before + 1
assert issubclass(Child, A) and isinstance(Child(), A)
assert {r() for r in _abc._get_dump(A)[1]} == {Child}
assert A.register(B) is B and A.register(A) is A
assert abc.get_cache_token() == before + 1
registry.clear()
assert len(_abc._get_dump(A)[0]) == 1
_abc._reset_registry(A)
assert abc.get_cache_token() == before + 1
assert issubclass(Child, A)
_abc._reset_caches(A)
assert not issubclass(Child, A)
class Derived(A): pass
try:
    Derived.register(A)
except RuntimeError as error:
    assert str(error) == 'Refusing to create an inheritance cycle'
else:
    raise AssertionError('expected registration cycle')
for func, args, expected in [(_abc._abc_register, (A, 1), 'Can only register classes'), (_abc._abc_subclasscheck, (A, 1), 'issubclass() arg 1 must be a class'), (_abc._abc_register, (A,), '_abc_register expected 2 arguments, got 1')]:
    try:
        func(*args)
    except TypeError as error:
        assert str(error) == expected
    else:
        raise AssertionError('expected argument error')
class Hook(abc.ABC):
    @classmethod
    def __subclasshook__(cls, sub):
        return hasattr(sub, 'marker')
class Marked: marker = True
assert issubclass(Marked, Hook) and isinstance(Marked(), Hook)
assert not issubclass(B, Hook)
assert {r() for r in _abc._get_dump(Hook)[1]} == {Marked}
assert {r() for r in _abc._get_dump(Hook)[2]} == {B}
class InvalidHook(abc.ABC):
    @classmethod
    def __subclasshook__(cls, sub): return 1
try:
    issubclass(B, InvalidHook)
except AssertionError as error:
    assert str(error) == '__subclasshook__ must return either False, True, or NotImplemented'
else:
    raise AssertionError('expected invalid hook rejection')
class Declared:
    @property
    def __class__(self): return Marked
assert isinstance(Declared(), Hook)
class Wrong(abc.ABC): pass
Wrong._abc_impl = None
try:
    _abc._get_dump(Wrong)
except TypeError as error:
    assert str(error) == '_abc_impl is set to a wrong type'
else:
    raise AssertionError('expected wrong state rejection')
class DataHolder: pass
DataHolder._abc_impl = type(A._abc_impl)(unused=True)
assert _abc._get_dump(DataHolder) == (set(), set(), set(), abc.get_cache_token())
class SequenceABC(abc.ABC): __abc_tpflags__ = 32
class MappingABC(abc.ABC): __abc_tpflags__ = 64
assert '__abc_tpflags__' not in SequenceABC.__dict__
try:
    class InvalidFlags(abc.ABC): __abc_tpflags__ = 96
except TypeError as error:
    assert str(error) == '__abc_tpflags__ cannot be both Py_TPFLAGS_SEQUENCE and Py_TPFLAGS_MAPPING'
else:
    raise AssertionError('expected conflicting collection flags')
class IgnoredFlags(abc.ABC): __abc_tpflags__ = True
assert '__abc_tpflags__' not in IgnoredFlags.__dict__
try:
    class HugeFlags(abc.ABC): __abc_tpflags__ = 1 << 100
except OverflowError as error:
    assert str(error) == 'Python int too large to convert to C long'
else:
    raise AssertionError('expected collection flag overflow')
class Seq:
    def __len__(self): return 2
    def __getitem__(self, key):
        if key == 0: return 10
        if key == 1: return 20
        raise IndexError(key)
class SeqChild(Seq): pass
SequenceABC.register(Seq)
for instance in (Seq(), SeqChild()):
    match instance:
        case [10, 20]: pass
        case _: raise AssertionError('registered sequence did not match')
class Map:
    def __len__(self): return 1
    def get(self, key, default=None): return 42 if key == 'x' else default
MappingABC.register(Map)
match Map():
    case {'x': 42}: pass
    case _: raise AssertionError('registered mapping did not match')
import _collections_abc
assert issubclass(list, _collections_abc.MutableSequence)
assert issubclass(dict, _collections_abc.MutableMapping)
assert isinstance([], _collections_abc.Sequence)
assert isinstance({}, _collections_abc.Mapping)
class Virtual(abc.ABC): pass
class NoClass:
    @property
    def __class__(self): raise AttributeError('no class')
Virtual.register(NoClass)
assert isinstance(NoClass(), Virtual) and _abc._abc_instancecheck(Virtual, NoClass()), 'missing __class__ falls back to the type'
class BrokenClass:
    @property
    def __class__(self): raise ValueError('boom')
try:
    isinstance(BrokenClass(), Virtual)
except ValueError as error:
    assert str(error) == 'boom'
else:
    raise AssertionError('__class__ errors other than AttributeError propagate')
class Repeated(abc.ABC): pass
class Derived(Repeated): pass
class Registered: pass
class Other: pass
Repeated.register(Registered)
for _ in range(3):
    assert isinstance(Derived(), Repeated) and issubclass(Derived, Repeated), 'repeated positive answer'
    assert isinstance(Registered(), Repeated) and issubclass(Registered, Repeated), 'repeated registry answer'
    assert not isinstance(Other(), Repeated) and not issubclass(Other, Repeated), 'repeated negative answer'
Repeated.register(Other)
assert isinstance(Other(), Repeated) and issubclass(Other, Repeated), 'registration invalidates a repeated negative answer'
Repeated._abc_registry_clear()
Repeated._abc_caches_clear()
assert not isinstance(Registered(), Repeated) and not isinstance(Other(), Repeated), 'cleared registry'
assert isinstance(Derived(), Repeated), 'cleared caches refill'
many = [type(f'Many{index}', (Repeated,) if index % 2 else (), {}) for index in range(40)]
for _ in range(3):
    assert [isinstance(cls(), Repeated) for cls in many] == [bool(index % 2) for index in range(40)], 'more classes than recent slots'
asked = []
class Hooked(abc.ABC): pass
Hooked.register(Registered)
assert isinstance(Registered(), Hooked) and isinstance(Registered(), Hooked)
Hooked.__subclasshook__ = classmethod(lambda cls, subclass: asked.append(subclass) or False)
assert not isinstance(Registered(), Hooked) and asked == [Registered], 'a hook added later is asked before the registry'
del Hooked.__subclasshook__
assert not isinstance(Registered(), Hooked), 'the negative answer of a removed hook stays cached'
native = abc._abc_instancecheck
abc._abc_instancecheck = lambda cls, instance: False
try:
    assert not isinstance(Derived(), Repeated), 'ABCMeta.__instancecheck__ calls the module global'
finally:
    abc._abc_instancecheck = native
assert isinstance(Derived(), Repeated)
checked = []
method = abc.ABCMeta.__instancecheck__
abc.ABCMeta.__instancecheck__ = lambda cls, instance: checked.append(cls) or method(cls, instance)
try:
    assert isinstance(Derived(), Repeated) and checked == [Repeated], 'a replaced __instancecheck__ runs'
finally:
    abc.ABCMeta.__instancecheck__ = method
import sys
frames = []
sys.settrace(lambda frame, event, arg: frames.append(frame.f_code.co_name))
try:
    isinstance(Derived(), Repeated)
finally:
    sys.settrace(None)
assert '__instancecheck__' in frames, 'a trace function sees the check frame'
";

// Per-target budget by design: two Match interpreters, no driver/reentry matrix.
// One full stdlib fixture runs without stress; one native-only stress fixture
// creates five classes (ABC, metaclass, marker and two concrete classes), with
// fewer than 20 ABC helper calls and no Python stdlib imports.
#[test]
fn abc_methods_caches_and_collection_registration() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    execute(vm, SOURCE);
    assert!(
        vm.registered_type(&builtins::stdlib::abc::ABC_DATA_TYPE)
            .is_some()
    );
}

#[test]
fn native_abc_roots_under_gc_stress() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    execute(
        vm,
        r"
import _abc
class Meta(type):
    def __subclasscheck__(cls, subclass):
        return _abc._abc_subclasscheck(cls, subclass)
class Marker:
    __isabstractmethod__ = True
class A(metaclass=Meta):
    abstract = Marker()
class B: pass
class Child(B): pass
_abc._abc_init(A)
assert A.__abstractmethods__ == frozenset(('abstract',)), 'stress abstract method computation'
before = _abc.get_cache_token()
assert not _abc._abc_subclasscheck(A, B), 'stress negative cache insertion'
assert _abc._abc_register(A, B) is B, 'stress weak registration'
assert _abc.get_cache_token() == before + 1, 'stress cache invalidation token'
assert _abc._abc_subclasscheck(A, Child), 'stress inherited virtual registration'
assert _abc._abc_instancecheck(A, Child()), 'stress instance check'
registry, positive, negative, version = _abc._get_dump(A)
assert {r() for r in registry} == {B}, 'stress weak registry referents'
assert {r() for r in positive} == {Child}, 'stress positive cache referents'
assert negative == set() and version == before + 1, 'stress negative cache invalidation'
_abc._reset_registry(A)
_abc._reset_caches(A)
assert not _abc._abc_subclasscheck(A, Child), 'stress cache and registry reset'
assert {r() for r in registry} == {B}, 'stress dump copy remains rooted'
",
    );
}

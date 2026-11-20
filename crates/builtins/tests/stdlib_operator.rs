//! CPython 3.14.6 `_operator` expectations.
//!
//! Designed target count: 8 normal Match interpreters plus 1 focused GC-stress
//! Match interpreter; no repeated driver matrix or stressed stdlib imports.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

const PRELUDE: &str = r"
import _operator as op

def error(function, kind, message):
    try:
        function()
    except BaseException as exception:
        assert type(exception) is kind, (type(exception), kind)
        assert str(exception) == message, (str(exception), message)
    else:
        raise AssertionError('expected exception')
";

fn run(source: &str) {
    run_with_config(source, support::config(Driver::Match, false, false));
}

fn run_with_config(source: &str, config: vm::VmConfig) {
    let source = format!("{PRELUDE}\n{source}");
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, &source, "<operator test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("globals dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, name, value).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn focused_native_callable_rooting_under_gc_stress() {
    run_with_config(
        r"
class Object:
    def __init__(self):
        self.child = [object(), object()]
    def select(self, index):
        return self.child[index]
obj = Object()
getter = op.attrgetter('child')
items = op.itemgetter(1, 0)
caller = op.methodcaller('select', 1)
held = items(getter(obj))
assert held[0] is caller(obj)
assert held[1] is obj.child[0]
assert op.call(lambda x: [x], held)[0] is held
",
        support::config(Driver::Match, false, true),
    );
}

#[test]
fn native_namespace_metadata_and_wrapper_aliases() {
    run(r#"
assert sorted(vars(op)) == ['__doc__', '__loader__', '__name__', '__package__', '__spec__', '_compare_digest', 'abs', 'add', 'and_', 'attrgetter', 'call', 'concat', 'contains', 'countOf', 'delitem', 'eq', 'floordiv', 'ge', 'getitem', 'gt', 'iadd', 'iand', 'iconcat', 'ifloordiv', 'ilshift', 'imatmul', 'imod', 'imul', 'index', 'indexOf', 'inv', 'invert', 'ior', 'ipow', 'irshift', 'is_', 'is_none', 'is_not', 'is_not_none', 'isub', 'itemgetter', 'itruediv', 'ixor', 'le', 'length_hint', 'lshift', 'lt', 'matmul', 'methodcaller', 'mod', 'mul', 'ne', 'neg', 'not_', 'or_', 'pos', 'pow', 'rshift', 'setitem', 'sub', 'truediv', 'truth', 'xor']
assert op.add.__module__ == '_operator'
assert op.add.__text_signature__ == '($module, a, b, /)'
assert op.add.__doc__ == 'Same as a + b.'
assert op.call.__text_signature__ == '($module, obj, /, *args, **kwargs)'
assert op.length_hint.__text_signature__ == '($module, obj, default=0, /)'
assert op.inv is not op.invert
for cls, signature in [(op.attrgetter, '(attr, /, *attrs)'), (op.itemgetter, '(item, /, *items)'), (op.methodcaller, '(name, /, *args, **kwargs)')]:
    assert cls.__module__ == 'operator'
    assert cls.__text_signature__ == signature
    assert cls('x').__text_signature__ == '(obj, /)'
    assert isinstance(cls('x').__vectorcalloffset__, int)
    error(lambda: setattr(cls('x'), '__vectorcalloffset__', 0), AttributeError, 'readonly attribute')
    error(lambda: delattr(cls('x'), '__vectorcalloffset__'), AttributeError, 'readonly attribute')
    error(lambda: type('Derived', (cls,), {}), TypeError, "type 'operator." + cls.__name__ + "' is not an acceptable base type")
import operator
for name in ['lt', 'le', 'eq', 'ne', 'ge', 'gt', 'abs', 'add', 'call', 'concat', 'contains', 'delitem', 'getitem', 'setitem', 'floordiv', 'lshift', 'rshift', 'iadd', 'iand', 'iconcat', 'ifloordiv', 'ilshift', 'imod', 'imul', 'imatmul', 'ior', 'ipow', 'irshift', 'isub', 'itruediv', 'ixor', 'index', 'inv', 'invert', 'matmul', 'mod', 'mul', 'neg', 'pos', 'pow', 'sub', 'truediv', 'xor']:
    assert getattr(operator, '__' + name + '__') is getattr(op, name)
for name, public in [('and', 'and_'), ('or', 'or_'), ('not', 'not_')]:
    assert getattr(operator, '__' + name + '__') is getattr(op, public)
"#);
}

#[test]
fn arithmetic_comparison_reflection_and_inplace_protocols() {
    run(r#"
for name, expected in [('add', 9), ('sub', 3), ('mul', 18), ('truediv', 2.0), ('floordiv', 2), ('mod', 0), ('pow', 216), ('lshift', 48), ('rshift', 0), ('and_', 2), ('xor', 5), ('or_', 7)]:
    assert getattr(op, name)(6, 3) == expected
for name, expected in [('iadd', 9), ('isub', 3), ('imul', 18), ('itruediv', 2.0), ('ifloordiv', 2), ('imod', 0), ('ipow', 216), ('ilshift', 48), ('irshift', 0), ('iand', 2), ('ixor', 5), ('ior', 7)]:
    assert getattr(op, name)(6, 3) == expected
assert op.abs(-4) == 4 and op.neg(4) == -4 and op.pos(-4) == -4
assert op.inv(4) == -5 and op.invert(4) == -5
for name, expected in [('lt', True), ('le', True), ('eq', False), ('ne', True), ('ge', False), ('gt', False)]:
    assert getattr(op, name)(1, 2) is expected
class Comparison:
    def __eq__(self, other): return marker
marker = []
assert op.eq(Comparison(), 1) is marker
class Base:
    def __add__(self, other): events.append('base'); return NotImplemented
class Derived(Base):
    def __radd__(self, other): events.append('derived'); return marker
events = []
assert op.add(Base(), Derived()) is marker and events == ['derived']
class Matrix:
    def __matmul__(self, other): return ('matrix', other)
    def __imatmul__(self, other): return ('inplace', other)
assert op.matmul(Matrix(), 2) == ('matrix', 2)
assert op.imatmul(Matrix(), 2) == ('inplace', 2)
class Inplace:
    def __iadd__(self, other): events.append('inplace'); return NotImplemented
    def __add__(self, other): events.append('binary'); return marker
events = []
assert op.iadd(Inplace(), 2) is marker and events == ['inplace', 'binary']
a = [1]
assert op.iadd(a, (2, 3)) is a and a == [1, 2, 3]
assert op.imul(a, 2) is a and a == [1, 2, 3, 1, 2, 3]
assert op.is_(a, a) and not op.is_not(a, a)
assert op.is_none(None) and not op.is_none(0)
assert op.is_not_none(0) and not op.is_not_none(None)
assert op.truth([1]) is True and op.not_([]) is True
class Bool:
    def __bool__(self): return 1
error(lambda: op.truth(Bool()), TypeError, 'Bool.__bool__() must return a bool, not int')
error(lambda: op.index(2.0), TypeError, "'float' object cannot be interpreted as an integer")
class Integer(int):
    def __index__(self): raise AssertionError('must not call override')
assert type(op.index(Integer(7))) is int and op.index(Integer(7)) == 7
assert type(op.index(True)) is int and op.index(True) == 1
class BadIndex:
    def __index__(self): return 1.0
error(lambda: op.index(BadIndex()), TypeError, 'BadIndex.__index__() must return an int, not float')
"#);
}

#[test]
fn sequence_only_concat_mutation_and_reflected_dispatch() {
    run(r#"
assert op.concat([1], [2]) == [1, 2]
assert op.concat((1,), (2,)) == (1, 2)
assert op.concat('a', 'b') == 'ab'
a = [1]
assert op.iconcat(a, iter([2, 3])) is a and a == [1, 2, 3]
class Sequence:
    def __getitem__(self, index): return index
    def __add__(self, other): return 'added'
    def __iadd__(self, other): return 'inplace'
assert op.concat(Sequence(), Sequence()) == 'added'
assert op.iconcat(Sequence(), Sequence()) == 'inplace'
error(lambda: op.concat(Sequence(), 1), TypeError, "'Sequence' object can't be concatenated")
error(lambda: op.iconcat(Sequence(), 1), TypeError, "'Sequence' object can't be concatenated")
error(lambda: op.concat(1, 2), TypeError, "'int' object can't be concatenated")
error(lambda: op.concat({}, {}), TypeError, "'dict' object can't be concatenated")
class Declining(Sequence):
    def __add__(self, other): return NotImplemented
error(lambda: op.concat(Declining(), Declining()), TypeError, "'Declining' object can't be concatenated")
class Raising(Sequence):
    def __add__(self, other): raise TypeError('callback failure')
error(lambda: op.concat(Raising(), Sequence()), TypeError, 'callback failure')
class List(list):
    def __add__(self, other): return 'override'
assert op.concat(List(), []) == 'override'
a = {'first': 1}
assert op.setitem(a, 'second', 2) is None
assert op.getitem(a, 'second') == 2 and op.contains(a, 'first') is True
assert op.delitem(a, 'first') is None and a == {'second': 2}
"#);
}

#[test]
fn length_hint_fallback_conversion_order_and_descriptor_errors() {
    run(r#"
events = []
class Default:
    def __index__(self): events.append('default'); return 8
class Hint:
    def __len__(self): events.append('len'); raise TypeError('ignored')
    def __length_hint__(self): events.append('hint'); return 4
assert op.length_hint(Hint(), Default()) == 4
assert events == ['default', 'len', 'hint']
assert op.length_hint([1, 2], 9) == 2
assert op.length_hint(object(), -3) == -3
for result in [NotImplemented, TypeError]:
    class Fallback:
        def __length_hint__(self):
            if result is TypeError: raise TypeError('ignored')
            return result
    assert op.length_hint(Fallback(), 12) == 12
class Bad:
    def __length_hint__(self): return 1.5
error(lambda: op.length_hint(Bad()), TypeError, 'Bad.__length_hint__() must return an int, not float')
class Negative:
    def __length_hint__(self): return -1
error(lambda: op.length_hint(Negative()), ValueError, 'Negative.__length_hint__() must return a non-negative int')
class Huge:
    def __length_hint__(self): return 2 ** 100
error(lambda: op.length_hint(Huge()), OverflowError, 'Python int too large to convert to C ssize_t')
error(lambda: op.length_hint([], 2 ** 100), OverflowError, 'Python int too large to convert to C ssize_t')
error(lambda: op.length_hint([], 1.0), TypeError, "'float' object cannot be interpreted as an integer")
class Descriptor:
    def __get__(self, instance, cls): raise TypeError('binding failure')
class Special:
    __length_hint__ = Descriptor()
error(lambda: op.length_hint(Special(), 12), TypeError, 'binding failure')
class HintOnly:
    def __length_hint__(self): return Default()
error(lambda: op.length_hint(HintOnly()), TypeError, 'HintOnly.__length_hint__() must return an int, not Default')
"#);
}

#[test]
fn count_and_index_identity_live_mutation_and_reentry() {
    run(r#"
assert op.countOf(iter([1, 2, 1]), 1) == 2
assert op.indexOf(iter([2, 3, 1]), 1) == 2
error(lambda: op.indexOf([], 1), ValueError, 'sequence.index(x): x not in sequence')
error(lambda: op.countOf(1, 1), TypeError, "argument of type 'int' is not iterable")
class Broken:
    def __iter__(self): raise TypeError('inner')
error(lambda: op.indexOf(Broken(), 1), TypeError, "argument of type 'Broken' is not iterable")
class Identity:
    def __eq__(self, other): raise AssertionError('identity must precede equality')
item = Identity()
assert op.countOf([item, item], item) == 2 and op.indexOf([item], item) == 0
class Mutating:
    def __eq__(self, other):
        values[:] = []
        return True
values = [Mutating(), 2, 3]
assert op.countOf(values, None) == 1 and values == []
class Growing:
    def __eq__(self, other):
        if len(values) == 1: values.extend([other, other])
        assert op.countOf([1, 1], 1) == 2
        return False
values = [Growing()]
assert op.countOf(values, 5) == 2
class Raising:
    def __eq__(self, other): raise ValueError('comparison failure')
error(lambda: op.indexOf([Raising()], 0), ValueError, 'comparison failure')
"#);
}

#[test]
fn lookup_callables_paths_keywords_callbacks_and_recursive_repr() {
    run(r#"
class Object:
    pass
root = Object()
root.child = Object()
root.child.value = 42
root.other = 7
assert op.attrgetter('child.value', 'other')(root) == (42, 7)
setattr(root, '', root)
assert op.attrgetter('.other')(root) == 7
assert op.itemgetter(2, 0, slice(1, 3))([10, 20, 30]) == (30, 10, [20, 30])
class Reenter:
    def __getitem__(self, key):
        assert op.itemgetter(0)([99]) == 99
        return [key]
assert op.itemgetter(1, 2)(Reenter()) == ([1], [2])
class Receiver:
    def method(self, *args, **kwargs): return args, kwargs
caller = op.methodcaller('method', 1, 2, name=3, other=4)
assert caller(Receiver()) == ((1, 2), {'name': 3, 'other': 4})
assert repr(caller) == "operator.methodcaller('method', 1, 2, name=3, other=4)"
assert op.call(lambda *a, **k: (a, k), 1, obj=2, x=3) == ((1,), {'obj': 2, 'x': 3})
class Name(str):
    def __repr__(self): events.append('name'); return "'renamed'"
class Argument:
    def __repr__(self): events.append('argument'); return 'argument'
events = []
assert repr(op.methodcaller(Name('method'), Argument(), x=Argument())) == "operator.methodcaller('renamed', argument, x=argument)"
assert events == ['argument', 'argument', 'name']
class Recursive:
    def __repr__(self): return repr(getter)
getter = op.itemgetter(Recursive())
assert repr(getter) == 'operator.itemgetter(operator.itemgetter(...))'
class RecursiveArgument:
    def __repr__(self): return repr(method)
method = op.methodcaller('method', RecursiveArgument())
assert repr(method) == "operator.methodcaller('method', operator.methodcaller(...))"
assert repr(op.attrgetter(Name('child.value'))) == "operator.attrgetter('child.value')"
assert repr(op.attrgetter(Name('child'))) == "operator.attrgetter('renamed')"
assert repr(op.itemgetter(1, 2)) == 'operator.itemgetter(1, 2)'
"#);
}

#[test]
fn callable_reduction_pickle_roundtrips_and_immutable_instances() {
    run(r#"
import pickle
import operator
for value in [op.attrgetter('child.value', 'other'), op.itemgetter(1, 2), op.methodcaller('replace', 'a', 'b'), op.methodcaller('method', 1, name=2)]:
    reduced = value.__reduce__()
    restored = reduced[0](*reduced[1])
    assert type(restored) is type(value) and repr(restored) == repr(value)
    for protocol in range(pickle.HIGHEST_PROTOCOL + 1):
        restored = pickle.loads(pickle.dumps(value, protocol))
        assert type(restored) is type(value) and repr(restored) == repr(value)
    error(lambda: setattr(value, 'new', 1), AttributeError, "'operator." + type(value).__name__ + "' object has no attribute 'new' and no __dict__ for setting new attributes")
class Name(str):
    pass
name = Name('undotted')
assert op.attrgetter(name).__reduce__()[1][0] is name
assert type(op.attrgetter(Name('child.value')).__reduce__()[1][0]) is str
assert op.methodcaller(name).__reduce__()[1][0] is name
class Receiver:
    def method(self, *args, **kwargs): return args, kwargs
caller = op.methodcaller('method', 1, name=2)
constructor, args = caller.__reduce__()
constructor.keywords['name'] = 9
assert constructor(*args)(Receiver()) == ((1,), {'name': 9})
assert caller(Receiver()) == ((1,), {'name': 2})
import functools
partial = functools.partial
try:
    functools.partial = lambda *args, **kwargs: (_ for _ in ()).throw(ValueError('replaced partial'))
    error(lambda: caller.__reduce__(), ValueError, 'replaced partial')
finally:
    functools.partial = partial
"#);
}

#[test]
fn argument_errors_and_digest_text_buffers() {
    run(r#"
error(lambda: op.add(), TypeError, 'add expected 2 arguments, got 0')
error(lambda: op.add(1, b=2), TypeError, '_operator.add() takes no keyword arguments')
error(lambda: op.abs(), TypeError, '_operator.abs() takes exactly one argument (0 given)')
error(lambda: op.mod(), TypeError, 'mod expected 2 arguments, got 0')
error(lambda: op.setitem(1, 2), TypeError, 'setitem expected 3 arguments, got 2')
error(lambda: op.length_hint(), TypeError, 'length_hint expected at least 1 argument, got 0')
error(lambda: op.length_hint([], 0, 0), TypeError, 'length_hint expected at most 2 arguments, got 3')
error(lambda: op.call(obj=lambda: 1), TypeError, 'call expected at least 1 argument, got 0')
for cls in [op.attrgetter, op.itemgetter]:
    error(lambda: cls(), TypeError, cls.__name__ + ' expected 1 argument, got 0')
    error(lambda: cls(name='x'), TypeError, cls.__name__ + '() takes no keyword arguments')
    error(lambda: cls('x')(), TypeError, cls.__name__ + ' expected 1 argument, got 0')
    error(lambda: cls('x')(obj=None), TypeError, cls.__name__ + '() takes no keyword arguments')
error(lambda: op.attrgetter('x', 1), TypeError, 'attribute name must be a string')
error(lambda: op.methodcaller(), TypeError, 'methodcaller needs at least one argument, the method name')
error(lambda: op.methodcaller(name='x'), TypeError, 'methodcaller needs at least one argument, the method name')
error(lambda: op.methodcaller(1), TypeError, 'method name must be a string')
error(lambda: op.methodcaller('x')(obj=None), TypeError, 'methodcaller expected 1 argument, got 0')
error(lambda: op.methodcaller('x', *range(8))(obj=None), TypeError, 'methodcaller() takes no keyword arguments')
assert op._compare_digest('abc', 'abc') is True
assert op._compare_digest('abc', 'abd') is False
assert op._compare_digest('', '') is True
assert op._compare_digest('a', '') is False
assert op._compare_digest(b'abc', bytearray(b'abc')) is True
assert op._compare_digest(memoryview(b'abc'), b'abd') is False
assert op._compare_digest(memoryview(b'abcd').cast('B', (2, 2)), b'abcd') is True
typed = memoryview(b'abcd').cast('I')
assert op._compare_digest(typed, b'abcd') is True
error(lambda: op._compare_digest(memoryview(b'abcd')[::2], 1), BufferError, 'memoryview: underlying buffer is not C-contiguous')
assert op._compare_digest(b'a', b'aa') is False
error(lambda: op._compare_digest('é', 'é'), TypeError, 'comparing strings with non-ASCII characters is not supported')
error(lambda: op._compare_digest(1, 2), TypeError, "unsupported operand types(s) or combination of types: 'int' and 'int'")
error(lambda: op._compare_digest('a', b'a'), TypeError, "a bytes-like object is required, not 'str'")
error(lambda: op._compare_digest(b'a', 'a'), TypeError, "a bytes-like object is required, not 'str'")
error(lambda: op._compare_digest(memoryview(b'abcd')[::2], b'ac'), BufferError, 'memoryview: underlying buffer is not C-contiguous')
view = memoryview(b'a')
view.release()
error(lambda: op._compare_digest(view, b'a'), ValueError, 'operation forbidden on released memoryview object')
"#);
}

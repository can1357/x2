//! CPython 3.15.2 behavior for the `_collections` accelerator and its real Python clients.
//!
//! Design counts: one Match driver; five non-stress interpreters retain all nine
//! corpus programs, stdlib clients, the native `OrderedDict` checks and the
//! six-by-100-operation deque workload.
//! One additional native-only stress interpreter covers two iterators, three
//! defaultdicts, a descriptor and recursive deque repr with small inputs; no matrix.

mod support;

use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn interpreter() -> Box<vm::Interpreter> {
    interpreter_with_config(support::config(vm::Driver::Match, false, false))
}

fn interpreter_with_config(config: vm::VmConfig) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_collections", builtins::stdlib::collections::init);
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<collections test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_container_iterator_factory_and_descriptor_roots_survive_gc_stress() {
    let mut interp = interpreter_with_config(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
from _collections import deque, defaultdict, _tuplegetter, _count_elements
class Item:
    value = 'kept'
item = Item()
source = deque([item], maxlen=2)
source.appendleft(item)
assert source.popleft() is item
forward = iter(source)
backward = reversed(source)
source[0] = [item]
del source, item
assert next(forward)[0].value == 'kept'
assert next(backward)[0].value == 'kept'
def factory():
    return [Item()]
mapping = defaultdict(factory)
value = mapping['key']
copied = mapping.copy()
assert copied.default_factory is factory and copied['key'] is value
descriptor = _tuplegetter(0, 'doc' + str(1))
assert descriptor.__get__((copied,), tuple) is copied
assert descriptor.__doc__ == 'doc1'
counts = defaultdict(int)
_count_elements(counts, ['x', 'x', 'y'])
assert counts == {'x': 2, 'y': 1}
cycle = deque()
cycle.append(cycle)
assert repr(cycle) == 'deque([[...]])'
",
    );
}

#[test]
fn real_collections_clients_and_corpus() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    for source in [
        include_str!("../../../corpus/t6/collections/chainmap_layers.py"),
        include_str!("../../../corpus/t6/collections/counter_arithmetic.py"),
        include_str!("../../../corpus/t6/collections/defaultdict_missing.py"),
        include_str!("../../../corpus/t6/collections/deque_bounds.py"),
        include_str!("../../../corpus/t6/collections/deque_mutation.py"),
        include_str!("../../../corpus/t6/collections/deque_rotate.py"),
        include_str!("../../../corpus/t6/collections/namedtuple_defaults.py"),
        include_str!("../../../corpus/t6/collections/ordered_equality.py"),
        include_str!("../../../corpus/t6/collections/ordered_movement.py"),
    ] {
        run(vm, source);
    }
    run(vm, CLIENTS);
}

const CLIENTS: &str = r"
from _collections import _count_elements
events = []
class Key:
    def __hash__(self):
        events.append('hash')
        return 1
k = Key()
counts = {}
_count_elements(counts, [k, k])
assert events == ['hash', 'hash']
assert counts[k] == 2
class Mapping(dict):
    def get(self, key, default):
        events.append(('get', key))
        return dict.get(self, key, default)
    def __setitem__(self, key, value):
        events.append(('set', key, value))
        dict.__setitem__(self, key, value)
class Input:
    def __iter__(self):
        events.append('iter')
        return iter(['a', 'a'])
events.clear()
m = Mapping()
_count_elements(m, Input())
assert events == ['iter', ('get', 'a'), ('set', 'a', 1), ('get', 'a'), ('set', 'a', 2)]
from collections import (Counter, namedtuple, ChainMap, UserDict, UserList,
                         UserString, OrderedDict, deque)
assert Counter('bacab').most_common() == [('b', 2), ('a', 2), ('c', 1)]
assert Counter(a=0) == Counter()
assert dict(ChainMap({'x': 1}, {'x': 9, 'y': 2})) == {'x': 1, 'y': 2}
u = UserDict(a=1)
u.update(b=2)
assert u == {'a': 1, 'b': 2}
v = UserList([1, 2])
v.append(3)
assert v + [4] == [1, 2, 3, 4]
assert UserString('Abc').lower() == 'abc'
o = OrderedDict(a=1, b=2, c=3)
o.move_to_end('a')
o.move_to_end('c', last=False)
assert list(o.items()) == [('c', 3), ('b', 2), ('a', 1)]
assert o.popitem(last=False) == ('c', 3)
assert list(reversed(o)) == ['a', 'b']
assert OrderedDict(a=1, b=2) != OrderedDict(b=2, a=1)
assert OrderedDict(a=1, b=2) == {'b': 2, 'a': 1}
P = namedtuple('P', 'x y', defaults=[9])
p = P(2)
assert p == (2, 9)
assert p.x == 2 and p.y == 9
assert p._replace(y=4) == P(2, 4)
assert p._asdict() == {'x': 2, 'y': 9}
assert P._make([5, 6]) == P(5, 6)
assert P.x.__doc__ == 'Alias for field number 0'
";

#[test]
fn deque_ring_endpoints_indexing_mutation_and_arithmetic() {
    run(interpreter().main_context_mut(), DEQUE);
}

const DEQUE: &str = r"
from _collections import deque, _deque_iterator, _deque_reverse_iterator
for maxlen in [None, 0, 1, 3, 16, 31]:
    d = deque(maxlen=maxlen)
    expected = []
    for i in range(100):
        if i % 2:
            d.append(i)
            expected.append(i)
            if maxlen is not None:
                expected = expected[-maxlen:] if maxlen else []
        else:
            d.appendleft(i)
            expected.insert(0, i)
            if maxlen is not None:
                expected = expected[:maxlen]
        assert list(d) == expected
    assert d.maxlen == maxlen
    while expected:
        assert d.popleft() == expected.pop(0)
        if expected:
            assert d.pop() == expected.pop()
    assert not d

d = deque(range(40))
d.rotate(11)
assert list(d) == list(range(29, 40)) + list(range(29))
d.rotate(-11)
d.insert(0, -1)
d.insert(20, 100)
d.insert(10000, 99)
assert d[0] == -1 and d[20] == 100 and d[-1] == 99
del d[20]
del d[0]
del d[-1]
assert list(d) == list(range(40))
d[0] = 90
d[-1] = 91
assert d[0] == 90 and d[-1] == 91
assert d.index(20, -30, -1) == 20
assert d.count(20) == 1 and 20 in d and 200 not in d
d.remove(20)
assert 20 not in d
d.reverse()
assert d[0] == 91

a = deque([1, 2], 3)
a.extend(a)
assert list(a) == [2, 1, 2]
a.extendleft(a)
assert list(a) == [2, 1, 2]
assert list(a + deque([3, 4])) == [2, 3, 4]
assert list(deque([1, 2], 3) * 4) == [2, 1, 2]
assert list(3 * deque([1, 2])) == [1, 2, 1, 2, 1, 2]
a = deque([1, 2])
a += [3]
a *= 2
assert list(a) == [1, 2, 3, 1, 2, 3]
a *= 0
assert not a
assert deque([1, 2]) < deque([1, 3])
assert deque([1]) <= deque([1])
assert deque([2]) > deque([1, 99])
assert deque([1]) != [1]
assert deque([1]).__eq__([1]) is NotImplemented
assert deque([1]).copy() == deque([1])
assert list(_deque_iterator(deque([1, 2, 3]), 1)) == [2, 3]
assert list(_deque_reverse_iterator(deque([1, 2, 3]), 1)) == [2, 1]
assert list(_deque_iterator(deque([1, 2]), -9)) == [1, 2]
assert list(_deque_iterator(deque([1, 2]), ignored=9)) == [1, 2]

d = deque([1, 2, 3])
it = iter(d)
assert it.__length_hint__() == 3
assert next(it) == 1
d[1] = 8
d.reverse()
assert next(it) == 8
assert it.__length_hint__() == 1
d.rotate(0)
try:
    next(it)
except RuntimeError as e:
    assert str(e) == 'deque mutated during iteration'
else:
    raise AssertionError('mutation must invalidate an iterator')
assert it.__length_hint__() == 0
r = reversed(deque())
assert list(r) == []

d = deque([1, 2], 2)
it = iter(d)
d *= 2
assert next(it) == 1
x = deque()
x.append(x)
assert repr(x) == 'deque([[...]])'
x = deque([1], 3)
assert repr(x) == 'deque([1], maxlen=3)'
assert str(deque[int]) == 'collections.deque[int]'
class Custom(deque):
    def __iter__(self):
        return iter([7, 8])
d = Custom([1, 2])
assert repr(d) == 'Custom([7, 8])'
d.extend(d)
assert list(deque.__iter__(d)) == [1, 2, 7, 8]
for reverse in [False, True]:
    d = deque([1])
    it = reversed(d) if reverse else iter(d)
    assert list(it) == [1]
    d.append(2)
    try:
        next(it)
    except (RuntimeError, StopIteration) as e:
        assert type(e) is (StopIteration if reverse else RuntimeError)
    else:
        raise AssertionError('exhausted iterator')
";

#[test]
fn reentrant_comparisons_and_error_messages() {
    run(interpreter().main_context_mut(), ERRORS);
}

const ERRORS: &str = r#"
from _collections import deque, _deque_iterator, _tuplegetter, defaultdict
for operation, kind, message in [
    (lambda: deque(maxlen=-1), ValueError, 'maxlen must be non-negative'),
    (lambda: deque(maxlen=1.2), TypeError, 'an integer is required'),
    (lambda: deque(maxlen=10**100), OverflowError, 'Python int too large to convert to C ssize_t'),
    (lambda: deque().pop(), IndexError, 'pop from an empty deque'),
    (lambda: deque()[0], IndexError, 'deque index out of range'),
    (lambda: deque()[1:], TypeError, "sequence index must be integer, not 'slice'"),
    (lambda: deque([1]).remove(9), ValueError, 'deque.remove(x): x not in deque'),
    (lambda: deque([1]).index(9), ValueError, 'deque.index(x): x not in deque'),
    (lambda: deque([1]).index(1, None), TypeError, 'slice indices must be integers or have an __index__ method'),
    (lambda: deque([1]) * 1.5, TypeError, "can't multiply sequence by non-int of type 'float'"),
    (lambda: deque([1]).__mul__(1.5), TypeError, "'float' object cannot be interpreted as an integer"),
    (lambda: deque([1], 1).insert(0, 2), IndexError, 'deque already at its maximum size'),
    (lambda: _deque_iterator([]), TypeError, 'argument 1 must be collections.deque, not list'),
    (lambda: defaultdict(1), TypeError, 'first argument must be callable or None'),
    (lambda: _tuplegetter(-1, '') .__get__((1,), tuple), IndexError, 'tuple index out of range'),
]:
    try:
        operation()
    except kind as error:
        assert str(error) == message, (str(error), message)
    else:
        raise AssertionError(message)

for mode in ['count', 'contains', 'index', 'remove', 'compare']:
    class Mutator:
        def __eq__(self, other):
            d.clear()
            return True
    d = deque([Mutator()])
    if mode == 'contains':
        assert 0 in d
    elif mode == 'index':
        assert d.index(0) == 0
    else:
        try:
            if mode == 'compare':
                d == deque([0])
            else:
                getattr(d, mode)(0)
        except (RuntimeError, IndexError) as error:
            assert str(error) == 'deque mutated during iteration'
            assert type(error) is (IndexError if mode == 'remove' else RuntimeError)
        else:
            raise AssertionError(mode)

class Truth:
    def __bool__(self):
        return True
class Item:
    def __eq__(self, other):
        return False
    def __lt__(self, other):
        return Truth()
assert (deque([Item()]) < deque([Item()])) is True
"#;

#[test]
fn native_ordered_dict_matches_the_c_type() {
    run(interpreter().main_context_mut(), ORDERED_DICT);
}

#[test]
fn compact_dict_churn_and_keyword_method_errors() {
    run(
        interpreter().main_context_mut(),
        r#"
from _collections import OrderedDict as O

d = {i * 512: i for i in range(10)}
for i in range(10, 500):
    del d[(i - 10) * 512]
    d[i * 512] = i
assert list(d.values()) == list(range(490, 500))
copied = d.copy()
for i in range(490, 500):
    assert copied.pop(i * 512) == i
assert not copied
for i in range(500, 800):
    d[i * 512] = i
assert list(d.values()) == list(range(490, 800))
assert d.popitem() == (799 * 512, 799)
it = iter(d)
next(it)
d.pop(490 * 512)
try:
    next(it)
except RuntimeError as e:
    assert str(e) == 'dictionary changed size during iteration'
else:
    assert False

class Mutating:
    def __hash__(self):
        return 0
    def __eq__(self, other):
        d.clear()
        d[other] = 'replaced'
        return False

d = {Mutating(): 'old', 512: 'collision'}
assert d[0] == 'replaced' and list(d.items()) == [(0, 'replaced')]
d[True] = 1
d[1.0] = 2
d['s'] = 3
assert list(d.items()) == [(0, 'replaced'), (True, 2), ('s', 3)]

class C:
    def f(self, x, /, *, y):
        return x + y

c = C()
assert c.f(1, y=2) == 3
assert 'abc'.split(sep='b', maxsplit=1) == ['a', 'c']
od = O(a=1, b=2)
od.move_to_end(key='b', last=[])
assert od.popitem(last=[1]) == ('a', 1)
cases = [
    (lambda: O(a=1).move_to_end('a', key='a'), "argument for move_to_end() given by name ('key') and position (1)"),
    (lambda: O(a=1).move_to_end('a', first=True), "move_to_end() got an unexpected keyword argument 'first'"),
    (lambda: [].sort(reverse=0, bad=0), "sort() got an unexpected keyword argument 'bad'"),
    (lambda: {}.get(key='x'), "dict.get() takes no keyword arguments"),
    (lambda: c.f(x=1, y=2), "C.f() got some positional-only arguments passed as keyword arguments: 'x'"),
    (lambda: c.f(1, z=2), "C.f() got an unexpected keyword argument 'z'"),
]
for f, expected in cases:
    try:
        f()
    except TypeError as e:
        assert str(e) == expected, (str(e), expected)
    else:
        assert False
try:
    O().popitem(last=[])
except KeyError as e:
    assert str(e) == "'dictionary is empty'"
else:
    assert False

c.f = lambda *, y: y
assert c.f(y=4) == 4
"#,
    );
}

/// CPython 3.15's C `OrderedDict`: views, iterator, messages, pickling and subclassing.
const ORDERED_DICT: &str = r#"
import _collections, collections, pickle, copy, pprint, io
from collections import OrderedDict as O
assert O is _collections.OrderedDict and O.__module__ == 'collections' and O.__doc__ == 'Dictionary that remembers insertion order'
assert sorted(n for n in vars(O) if n not in ('__module__',)) == ['__delitem__', '__dict__', '__doc__', '__eq__', '__ge__', '__gt__', '__hash__', '__init__', '__ior__', '__iter__', '__le__', '__lt__', '__ne__', '__or__', '__reduce__', '__repr__', '__reversed__', '__ror__', '__setitem__', '__sizeof__', 'clear', 'copy', 'fromkeys', 'items', 'keys', 'move_to_end', 'pop', 'popitem', 'setdefault', 'update', 'values']
od = O(a=1, b=2)
names = [(type(v).__name__, type(v).__module__, type(v).__mro__[1].__name__) for v in (od.keys(), od.values(), od.items())]
assert names == [('odict_keys', 'builtins', 'dict_keys'), ('odict_values', 'builtins', 'dict_values'), ('odict_items', 'builtins', 'dict_items')], names
assert [type(i).__name__ for i in (iter(od), reversed(od), iter(od.items()), reversed(od.values()))] == ['odict_iterator'] * 4
assert repr(od.keys()) == "odict_keys(['a', 'b'])" and repr(od.values()) == 'odict_values([1, 2])' and repr(od.items()) == "odict_items([('a', 1), ('b', 2)])"
assert ('a', 1) in od.items() and 'b' in od.keys() and od.keys() == {'a', 'b'} and od.keys() & {'a'} == {'a'}
assert list(reversed(od.items())) == [('b', 2), ('a', 1)] and list(reversed(od.values())) == [2, 1]
out = io.StringIO(); pprint.pprint(O(a=1).keys(), stream=out); pprint.pprint(O(a=1).items(), stream=out)
assert out.getvalue() == "odict_keys(['a'])\nodict_items([('a', 1)])\n", out.getvalue()
od.move_to_end('a')
assert repr(od) == "OrderedDict({'b': 2, 'a': 1})" and list(od) == ['b', 'a'] and dict(od) == {'b': 2, 'a': 1}
od.move_to_end('a', last=False)
assert list(od) == ['a', 'b'] and od.popitem() == ('b', 2) and od.popitem(last=False) == ('a', 1)
def message(f):
    try:
        f()
    except Exception as e:
        return type(e).__name__ + ': ' + str(e)
    return 'no error'
assert message(lambda: O().popitem()) == "KeyError: 'dictionary is empty'"
assert message(lambda: O().move_to_end('z')) == "KeyError: 'z'"
assert message(lambda: O(a=1).move_to_end('z')) == "KeyError: 'z'"
assert message(lambda: O(a=1).pop('z')) == "KeyError: 'z'" and O(a=1).pop('z', 5) == 5 and O(a=1).pop(key='a') == 1
assert message(lambda: O(1, 2)) == 'TypeError: expected at most 1 argument, got 2'
assert message(lambda: O().update(1, 2)) == 'TypeError: update() takes at most 1 positional argument (2 given)'
assert message(lambda: O().update([(1,)])) == 'ValueError: need more than 1 value to unpack'
assert message(lambda: O().update([(1, 2, 3)])) == 'ValueError: too many values to unpack (expected 2)'
assert message(lambda: O().update([()])) == 'ValueError: need more than 0 values to unpack'
assert message(lambda: O().update([1])) == "TypeError: 'int' object is not iterable"
assert message(lambda: O().pop()) == "TypeError: pop() missing required argument 'key' (pos 1)"
assert message(lambda: O().popitem(1, 2)) == 'TypeError: popitem() takes at most 1 argument (2 given)'
assert message(lambda: O.fromkeys()) == "TypeError: fromkeys() missing required argument 'iterable' (pos 1)"
assert message(lambda: O(a=1) < O(a=1)) == "TypeError: '<' not supported between instances of 'collections.OrderedDict' and 'collections.OrderedDict'"
assert message(lambda: O(a=1) | 1) == "TypeError: unsupported operand type(s) for |: 'collections.OrderedDict' and 'int'"
it = iter(od := O(a=1, b=2)); od['c'] = 3
assert message(lambda: next(it)) == 'RuntimeError: OrderedDict mutated during iteration'
assert message(lambda: next(it)) == 'StopIteration: '
it = iter(od := O(a=1, b=2)); od.move_to_end('a')
assert message(lambda: next(it)) == 'RuntimeError: OrderedDict mutated during iteration'
it = iter(od := O(a=1, b=2)); dict.__setitem__(od, 'z', 0)
assert message(lambda: next(it)) == 'RuntimeError: OrderedDict changed size during iteration'
assert message(lambda: next(it)) == 'RuntimeError: OrderedDict changed size during iteration'
it = iter(od := O(a=1)); assert next(it) == 'a'; od['b'] = 2
assert message(lambda: next(it)) == 'StopIteration: '
assert O(a=1) == O(a=1) and O(a=1, b=2) != O(b=2, a=1) and O(a=1, b=2) == {'b': 2, 'a': 1} and O(a=1) == frozendict(a=1)

# Moves retain the stored key, hash the search key only once, and only invalidate
# an iterator on an actual move (not on an equal key already at the endpoint).
class Key:
    def __init__(self, n):
        self.n = n
        self.hashes = 0
    def __hash__(self):
        self.hashes += 1
        return self.n
    def __eq__(self, other):
        return isinstance(other, Key) and self.n == other.n
original, equal = Key(7), Key(7)
keyed = O([(original, 'stored'), (0, 'other')])
old_hashes = original.hashes
keyed.move_to_end(equal)
assert equal.hashes == 1 and original.hashes == old_hashes
it = iter(keyed)
keyed.move_to_end(equal)
assert equal.hashes == 2 and next(it) == 0 and next(it) is original
old_hashes = original.hashes  # Exclude the iterator's own lookup.
keyed.move_to_end(original)  # identical endpoint: no lookup
key, value = keyed.popitem()
assert key is original and value == 'stored' and original.hashes == old_hashes
class Keyword(str):
    pass
keyed.move_to_end(**{Keyword('key'): 0, Keyword('last'): False})
try:
    keyed.popitem(**{'lást': False})
except TypeError:
    pass
else:
    raise AssertionError("an accented keyword was mistaken for 'last'")
assert list(keyed) == [0]

# Cross compactions in both directions, with tombstones at the endpoints and within.
# X2's dict base operations use the same physical order, including after a move.
churn = O((k, k) for k in range(32))
order = list(churn)
for i in range(400):
    key = order.pop((i * 7) % len(order))
    if i % 3:
        churn.move_to_end(key, last=False)
        order.insert(0, key)
    else:
        churn.move_to_end(key)
        order.append(key)
    if i % 4 == 0:
        last = i % 8 == 0
        removed = order.pop(-1 if last else 0)
        assert churn.popitem(last=last) == (removed, removed)
        added = 32 + i
        dict.__setitem__(churn, added, added)
        order.append(added)
assert list(churn) == list(dict.keys(churn)) == list(dict.copy(churn)) == order
assert list(reversed(churn.values())) == order[::-1]
assert list(churn.items()) == [(key, key) for key in order]
dict.clear(churn)
dict.__setitem__(churn, 'again', 1)
assert churn.popitem(last=False) == ('again', 1)
assert repr(O()) == 'OrderedDict()' and repr(O(a=O(b=1))) == "OrderedDict({'a': OrderedDict({'b': 1})})"
x = O(); x['self'] = x
assert repr(x) == "OrderedDict({'self': ...})"
class S(O):
    pass
assert repr(S(a=1)) == "S({'a': 1})" and type(S(a=1).copy()) is S and S(a=1).copy() == S(a=1)
assert O.fromkeys('ab') == O(a=None, b=None) and S.fromkeys('ab', value=0) == S(a=0, b=0) and type(S.fromkeys('a')) is S
assert repr(O(a=1) | {'b': 2}) == "OrderedDict({'a': 1, 'b': 2})" and repr({'b': 2} | O(a=1)) == "OrderedDict({'b': 2, 'a': 1})"
y = O(a=1); y |= [('c', 3)]
assert list(y.items()) == [('a', 1), ('c', 3)]
y.extra = 1
r = y.__reduce__()
assert r[0] is O and r[1] == () and r[2] == {'extra': 1} and r[3] is None and list(r[4]) == [('a', 1), ('c', 3)]
assert O(a=1).__reduce__()[2] is None
assert pickle.loads(pickle.dumps(y)) == y and pickle.loads(pickle.dumps(y)).extra == 1 and copy.deepcopy(y) == y
assert iter(O(a=1, b=2).items()).__reduce__()[1] == ([('a', 1), ('b', 2)],)
z = O(a=1); assert z.setdefault('a', 5) == 1 and z.setdefault('b') is None and list(z) == ['a', 'b']
z.clear(); assert z == O() and len(z) == 0
assert O.__hash__ is None and O(a=1).__sizeof__() > 0
import weakref; w = weakref.ref(z); assert w() is z
events = []
class T(O):
    def __setitem__(self, key, value):
        events.append(key)
        super().__setitem__(key, value)
T([('p', 1)], q=2)
assert events == ['p', 'q']
for f, expected in [(lambda: O(a=1).move_to_end([]), "TypeError: unhashable type: 'list'"), (lambda: O(a=1).pop([]), "TypeError: unhashable type: 'list'"), (lambda: O().__setitem__([], 1), "TypeError: unhashable type: 'list'"), (lambda: O().__delitem__([]), "TypeError: unhashable type: 'list'"), (lambda: O()[[]], "TypeError: cannot use 'list' as a dict key (unhashable type: 'list')"), (lambda: O().setdefault([]), "TypeError: cannot use 'list' as a dict key (unhashable type: 'list')"), (lambda: O().move_to_end([]), 'KeyError: []'), (lambda: O(a=1).__delitem__('b'), "KeyError: 'b'")]:
    assert message(f) == expected, (message(f), expected)
"#;

#[test]
fn defaultdict_and_namedtuple_descriptor_reduction() {
    run(interpreter().main_context_mut(), DEFAULTDICT);
}

const DEFAULTDICT: &str = r#"
from _collections import defaultdict, deque, _tuplegetter
calls = []
def factory():
    calls.append(1)
    return []
d = defaultdict(factory, a=1)
assert isinstance(d, dict)
assert d.get('x') is None and 'x' not in d and calls == []
d['x'].append(4)
assert d['x'] == [4] and calls == [1]
class NoSet(defaultdict):
    def __setitem__(self, key, value):
        raise AssertionError('missing must bypass __setitem__')
assert NoSet(list)['x'] == []
reentrant = defaultdict()
def insert_during_factory():
    reentrant['x'] = 99
    return 42
reentrant.default_factory = insert_during_factory
assert reentrant['x'] == 99
assert d.copy().default_factory is factory
assert d.__copy__() == d
assert (d | {'b': 2}).default_factory is factory
assert ({'b': 2} | d).default_factory is factory
a = defaultdict(list, a=1)
b = defaultdict(set, b=2)
assert b.__ror__(a).default_factory is list
assert list({'b': 2} | d) == ['b', 'a', 'x']
d.default_factory = None
try:
    d['missing']
except KeyError as e:
    assert e.args == ('missing',)
else:
    raise AssertionError('missing must raise KeyError')
d.default_factory = 1
try:
    d['missing']
except TypeError as e:
    assert str(e) == "'int' object is not callable"
else:
    raise AssertionError('factory must actually be called')
del d.default_factory
assert d.default_factory is None
assert dict.__new__(defaultdict).default_factory is None
x = defaultdict(list)
x['x'] = x
assert repr(x) == "defaultdict(<class 'list'>, {'x': defaultdict(<class 'list'>, {...})})"
x = defaultdict()
x.default_factory = x
assert repr(x) == 'defaultdict(defaultdict(..., {...}), {})'
d = defaultdict(list, a=1)
r = d.__reduce__()
assert r[:4] == (defaultdict, (list,), None, None)
assert list(r[4]) == [('a', 1)]
assert str(defaultdict[str, int]) == 'collections.defaultdict[str, int]'

class D(deque):
    __slots__ = ('x', '__dict__')
x = D([1, 2], 3)
x.x = 4
x.y = 5
r = x.__reduce__()
assert r[0] is D and r[1] == ((), 3)
assert r[2] == ({'y': 5}, {'x': 4})
assert list(r[3]) == [1, 2]
it = iter(x)
next(it)
r = it.__reduce__()
assert r[1] == (x, 1)
assert list(r[0](*r[1])) == [2]

g = _tuplegetter(1, 'field')
assert g.__doc__ == 'field'
assert g.__get__(None, tuple) is g
assert g.__get__((1, 2), tuple) == 2
assert g.__reduce__() == (_tuplegetter, (1, 'field'))
assert repr(g) == "_tuplegetter(1, 'field')"
class RawRepr:
    def __repr__(self):
        return '\ud800'
assert repr(_tuplegetter(0, RawRepr())) == '_tuplegetter(0, \ud800)'
assert repr(deque([RawRepr()])) == 'deque([\ud800])'
assert repr(defaultdict(None, x=RawRepr())) == "defaultdict(None, {'x': \ud800})"
g.__doc__ = 'changed'
assert g.__doc__ == 'changed'
del g.__doc__
assert g.__doc__ is None
assert repr(g) == '_tuplegetter(1, <NULL>)'
try:
    g.__reduce__()
except SystemError as e:
    assert str(e) == 'NULL object passed to Py_BuildValue'
else:
    raise AssertionError('deleted doc must not be pickled')
"#;

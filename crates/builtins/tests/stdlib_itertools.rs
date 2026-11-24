//! Oracle expectations are from CPython 3.14.6.
//!
//! Designed target count: 14 normal Match interpreters plus 1 focused GC-stress
//! Match interpreter; no repeated driver matrix or stressed stdlib imports.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

const PRELUDE: &str = r"
import itertools as it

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
    let unit = support::compile(vm, &source, "<itertools test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, name, value).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn focused_native_iterator_rooting_under_gc_stress() {
    run_with_config(
        r"
element = [object()]
repeater = it.repeat(element, 2)
first = next(repeater)
first.append(object())
second = next(repeater)
assert first is element, ('repeat first identity', first, element)
assert second is first, ('repeat second identity', second, first)
assert repeater.__length_hint__() == 0, 'repeat exhausted hint'
left, right = it.tee(iter([element, [object()]]))
assert next(left) is element
assert next(right) is element
assert next(left) is next(right)
rows = it.product([element], [object()])
assert next(rows)[0] is element
acc = it.accumulate([[object()], [object()]])
assert len(next(acc)) == 1
assert len(next(acc)) == 2
",
        support::config(Driver::Match, false, true),
    );
}

#[test]
fn module_surface_signatures_and_native_types() {
    run(r"
assert sorted(vars(it)) == ['__doc__', '__loader__', '__name__', '__package__', '__spec__', '_grouper', '_tee', '_tee_dataobject', 'accumulate', 'batched', 'chain', 'combinations', 'combinations_with_replacement', 'compress', 'count', 'cycle', 'dropwhile', 'filterfalse', 'groupby', 'islice', 'pairwise', 'permutations', 'product', 'repeat', 'starmap', 'takewhile', 'tee', 'zip_longest']
for name in ('accumulate', 'batched', 'chain', 'combinations', 'combinations_with_replacement', 'compress', 'count', 'cycle', 'dropwhile', 'filterfalse', 'groupby', 'islice', 'pairwise', 'permutations', 'product', 'repeat', 'starmap', 'takewhile', 'zip_longest', '_grouper', '_tee', '_tee_dataobject'):
    cls = getattr(it, name)
    assert isinstance(cls, type)
    assert cls.__module__ == 'itertools'
    assert cls.__name__ == name
assert it.accumulate.__text_signature__ == '(iterable, func=None, *, initial=None)'
assert it.batched.__text_signature__ == '(iterable, n, *, strict=False)'
assert it.chain.__text_signature__ == '(*iterables)'
assert it.product.__text_signature__ == '(*iterables, repeat=1)'
assert it.repeat.__text_signature__ is None
assert it.islice.__text_signature__ is None
assert it.accumulate.__doc__ == 'Return series of accumulated sums (or other binary function results).'
assert it._grouper.__doc__ is None
assert it.tee.__doc__ == 'Returns a tuple of n independent iterators.'
assert it.chain.from_iterable.__doc__ == 'Alternative chain() constructor taking a single iterable argument that evaluates lazily.'
assert str(it.chain[int]) == 'itertools.chain[int]'
class Chain(it.chain):
    pass
assert type(Chain.from_iterable([[1], [2]])) is Chain
class Cycle(it.cycle):
    def __init__(self, source, *, marker):
        self.marker = marker
assert Cycle([1], marker=42).marker == 42
");
}

#[test]
fn finite_streams_accumulate_batched_and_pairwise() {
    run(r"
assert list(it.accumulate([1, 2, 3, 4])) == [1, 3, 6, 10]
assert list(it.accumulate([1, 2, 3], lambda a, b: a * b, initial=2)) == [2, 2, 4, 12]
assert list(it.accumulate([], initial=0)) == [0]
assert list(it.accumulate([], initial=None)) == []
assert list(it.accumulate(['a', 'b', 'c'])) == ['a', 'ab', 'abc']
assert list(it.batched('ABCDEFG', 3)) == [('A', 'B', 'C'), ('D', 'E', 'F'), ('G',)]
assert list(it.batched([], 3, strict=True)) == []
assert list(it.batched(range(6), 3, strict=True)) == [(0, 1, 2), (3, 4, 5)]
batches = it.batched(range(4), 3, strict=True)
assert next(batches) == (0, 1, 2)
error(lambda: next(batches), ValueError, 'batched(): incomplete batch')
assert next(batches, None) is None
assert list(it.pairwise('ABCD')) == [('A', 'B'), ('B', 'C'), ('C', 'D')]
assert list(it.pairwise([])) == []
assert list(it.pairwise([None])) == []
assert list(it.pairwise([None, None, None])) == [(None, None), (None, None)]
class Index:
    def __index__(self): return 2
assert list(it.batched([1, 2, 3], Index())) == [(1, 2), (3,)]
");
}

#[test]
fn chain_predicates_compress_and_starmap() {
    run(r#"
assert list(it.chain('AB', [], [1, 2])) == ['A', 'B', 1, 2]
assert list(it.chain.from_iterable([[1, 2], [], [3]])) == [1, 2, 3]
assert list(it.chain()) == []
assert list(it.compress('ABCDEF', [1, 0, 1, 0, 1, 1])) == ['A', 'C', 'E', 'F']
assert list(it.compress([1, 2], [False])) == []
assert list(it.dropwhile(lambda x: x < 3, [1, 2, 3, 1])) == [3, 1]
assert list(it.takewhile(lambda x: x < 3, [1, 2, 3, 1])) == [1, 2]
assert list(it.filterfalse(None, [0, 1, '', 'x', None])) == [0, '', None]
assert list(it.filterfalse(bool, [0, 1, [], [1]])) == [0, []]
assert list(it.filterfalse(lambda x: x % 2, range(6))) == [0, 2, 4]
assert list(it.starmap(pow, [(2, 3), [3, 2]])) == [8, 9]
assert list(it.starmap(lambda *a: a, ['ab', iter([1, 2])])) == [('a', 'b'), (1, 2)]
error(lambda: next(it.starmap(pow, [1])), TypeError, "'int' object is not iterable")
error(lambda: next(it.dropwhile(None, [1])), TypeError, "'NoneType' object is not callable")
source = iter([1, 2, 3, 4])
assert list(it.takewhile(lambda x: x < 3, source)) == [1, 2]
assert list(source) == [4]
"#);
}

#[test]
fn count_bigints_numeric_protocol_and_repeat_hints() {
    run(r"
assert list(it.islice(it.count(), 4)) == [0, 1, 2, 3], 'count default sequence'
assert list(it.islice(it.count(10, -2), 4)) == [10, 8, 6, 4], 'count negative step'
assert list(it.islice(it.count(2**100, 2**99), 3)) == [2**100, 2**100 + 2**99, 2**101], 'count bigint start and step'
assert list(it.islice(it.count(2**63 - 2), 4)) == [2**63 - 2, 2**63 - 1, 2**63, 2**63 + 1], 'count machine-int overflow'
assert list(it.islice(it.count(0.5, 0.25), 3)) == [0.5, 0.75, 1.0], 'count float step'
assert list(it.islice(it.count(1j), 3)) == [1j, 1+1j, 2+1j], 'count complex start'
counter = it.count(True)
assert repr(counter) == 'count(1)', ('count bool initial repr', repr(counter))
assert type(next(counter)) is int, 'count bool yields exact int'
assert repr(counter) == 'count(2)', ('count advanced repr', repr(counter))
assert repr(it.count(1, 1.0)) == 'count(1, 1.0)', 'count non-int step repr'
assert repr(it.count(5, 2)) == 'count(5, 2)', 'count int step repr'
assert repr(it.count(True, True)) == 'count(1)', 'count bool unit step fast repr'
assert repr(it.count(True, 2)) == 'count(True, 2)', 'count bool nonunit step slow repr'
assert repr(it.count(True, 1.0)) == 'count(True, 1.0)', 'count bool float step slow repr'
assert repr(it.count(1.0)) == 'count(1.0)', 'count float start repr'
assert repr(it.count(0, 1.0)) == 'count(0, 1.0)', 'count float unit step shown'
assert repr(it.count(0, 1)) == 'count(0)', 'count integer unit step hidden'
class ReprInt(int):
    def __repr__(self): return 'REPR_INT'
assert repr(it.count(ReprInt(7), 1)) == 'count(7)', 'count int subclass fast start normalized'
assert repr(it.count(ReprInt(7), ReprInt(1))) == 'count(7)', 'count int subclass unit step hidden'
assert repr(it.count(ReprInt(7), 2)) == 'count(REPR_INT, 2)', 'count int subclass slow start repr preserved'
assert repr(it.count(ReprInt(2**100), 1)) == 'count(REPR_INT)', 'count bigint subclass start repr preserved'
assert repr(it.count(0, ReprInt(2))) == 'count(0, REPR_INT)', 'count nonunit subclass step repr preserved'
class CountSubclass(it.count): pass
assert repr(CountSubclass(1)) == 'CountSubclass(1)', 'count heap subclass type name'
CountSubclass.__name__ = 'dotted.CountName'
assert repr(CountSubclass(1)) == 'CountName(1)', 'count last tp_name component'
class Number:
    def __init__(self, value): self.value = value
    def __int__(self): return self.value
    def __add__(self, step): return Number(self.value + step)
counter = it.count(Number(2), 3)
assert [next(counter).value for _ in range(3)] == [2, 5, 8], 'count user numeric protocol'
error(lambda: it.count('x'), TypeError, 'a number is required')
error(lambda: it.count(0, []), TypeError, 'a number is required')
assert list(it.repeat('x', -3)) == [], 'repeat negative count'
assert list(it.repeat('x', 0)) == [], 'repeat zero count'
repeater = it.repeat([], 2)
assert repr(repeater) == 'repeat([], 2)', ('repeat initial repr', repr(repeater))
assert repeater.__length_hint__() == 2, ('repeat initial hint', repeater.__length_hint__())
value = next(repeater)
value.append(1)
repeated = next(repeater)
assert repeated is value, ('repeat second identity', repeated, value, id(repeated), id(value))
assert repeater.__length_hint__() == 0, ('repeat exhausted hint', repeater.__length_hint__())
assert next(repeater, None) is None, 'repeat exhausted default'
assert repr(repeater) == 'repeat([1], 0)', ('repeat exhausted repr', repr(repeater))
error(lambda: it.repeat(1).__length_hint__(), TypeError, 'len() of unsized object')
assert list(it.islice(it.repeat(None), 3)) == [None, None, None], 'repeat unbounded None'
assert repr(it.repeat(1)) == 'repeat(1)', 'repeat unbounded repr'
class RepeatSubclass(it.repeat): pass
assert repr(RepeatSubclass(1, 2)) == 'RepeatSubclass(1, 2)', 'repeat heap subclass type name'
RepeatSubclass.__name__ = 'dotted.RepeatName'
assert repr(RepeatSubclass(1, 2)) == 'RepeatName(1, 2)', 'repeat last tp_name component'
class Stopped(it.repeat):
    def __next__(self):
        raise StopIteration('from subclass')
wrapped = zip(Stopped(1))
try:
    next(wrapped)
except StopIteration as exc:
    assert exc.args == ('from subclass',)
else:
    assert False, 'zip skipped overridden __next__'
assert next(wrapped, 42) == 42
");
}

#[test]
fn cartesian_and_combinatorial_order_and_empty_pools() {
    run(r"
assert list(it.product('AB', range(2))) == [('A', 0), ('A', 1), ('B', 0), ('B', 1)]
assert list(it.product([0, 1], repeat=2)) == [(0, 0), (0, 1), (1, 0), (1, 1)]
assert list(it.product()) == [()]
assert list(it.product([], [1])) == []
assert list(it.product(1, repeat=0)) == [()]
assert list(it.combinations('ABCD', 2)) == [('A', 'B'), ('A', 'C'), ('A', 'D'), ('B', 'C'), ('B', 'D'), ('C', 'D')]
assert list(it.combinations('AAB', 2)) == [('A', 'A'), ('A', 'B'), ('A', 'B')]
assert list(it.combinations([], 0)) == [()]
assert list(it.combinations([1], 2)) == []
assert list(it.combinations_with_replacement('ABC', 2)) == [('A', 'A'), ('A', 'B'), ('A', 'C'), ('B', 'B'), ('B', 'C'), ('C', 'C')]
assert list(it.combinations_with_replacement([], 0)) == [()]
assert list(it.combinations_with_replacement([], 2)) == []
assert list(it.permutations('ABC', 2)) == [('A', 'B'), ('A', 'C'), ('B', 'A'), ('B', 'C'), ('C', 'A'), ('C', 'B')]
assert list(it.permutations([0, 1])) == [(0, 1), (1, 0)]
assert list(it.permutations([], 0)) == [()]
assert list(it.permutations([1], 2)) == []
assert list(it.permutations([1], 0)) == [()]
pool = [1, 2, 3]
combinations = it.combinations(pool, 2)
pool.clear()
assert list(combinations) == [(1, 2), (1, 3), (2, 3)]
# Larger rows take the rooted dynamic-buffer path under GC stress.
row = next(it.product(*[[object()] for _ in range(12)]))
assert len(row) == 12
assert len(next(it.combinations(range(15), 12))) == 12
assert len(next(it.permutations(range(15), 12))) == 12
");
}

#[test]
fn cycle_and_zip_longest_laziness_and_fill_identity() {
    run(r"
assert list(it.islice(it.cycle([1, 2, 3]), 8)) == [1, 2, 3, 1, 2, 3, 1, 2]
assert list(it.cycle([])) == []
assert list(it.zip_longest('AB', [1, 2, 3], fillvalue='x')) == [('A', 1), ('B', 2), ('x', 3)]
assert list(it.zip_longest()) == []
assert list(it.zip_longest([], [])) == []
fill = []
rows = list(it.zip_longest([], [1, 2], fillvalue=fill))
assert rows[0][0] is fill and rows[1][0] is fill
assert list(it.zip_longest(*[[n] for n in range(12)])) == [tuple(range(12))]
events = []
class Source:
    def __iter__(self):
        events.append('iter')
        return iter([1, 2])
chained = it.chain(Source())
assert events == []
assert next(chained) == 1 and events == ['iter']
batched = it.batched(Source(), 2)
assert events == ['iter', 'iter']
assert next(batched) == (1, 2)
");
}

#[test]
fn groupby_invalidates_old_groups_and_shares_one_cursor() {
    run(r"
assert [(key, list(group)) for key, group in it.groupby('AAABBAC')] == [('A', ['A', 'A', 'A']), ('B', ['B', 'B']), ('A', ['A']), ('C', ['C'])]
assert [(key, list(group)) for key, group in it.groupby([1, 3, 2, 4, 5], key=lambda x: x % 2)] == [(1, [1, 3]), (0, [2, 4]), (1, [5])]
groups = it.groupby([None, None, 1, 1, 2])
key, first = next(groups)
assert key is None
assert next(first, 'missing') is None
key, second = next(groups)
assert key == 1
assert list(first) == []
assert next(second) == 1
key, third = next(groups)
assert key == 2
assert list(second) == []
assert list(third) == [2]
assert next(groups, None) is None
assert list(it.groupby([])) == []
parent = it.groupby([1, 1, 2])
key, original = next(parent)
replacement = it._grouper(parent, key)
assert list(original) == []
assert list(replacement) == [1, 1]
assert [(k, list(g)) for k, g in parent] == [(2, [2])]
");
}

#[test]
fn tee_flattening_copy_shared_chunks_and_errors() {
    run(r#"
import _weakref
weak_target = it._tee([])
reference = _weakref.ref(weak_target)
assert reference() is weak_target
for value in (it.count(), it.chain(), it.repeat(1), it.groupby([]), it._tee_dataobject(iter([]), [], None)):
    error(lambda: _weakref.ref(value), TypeError, "cannot create weak reference to 'itertools." + type(value).__name__ + "' object")
events = []
def source():
    for value in range(130):
        events.append(value)
        yield [value]
a, b, c = it.tee(source(), 3)
first = next(a)
assert events == [0]
assert next(b) is first
assert next(c) is first
left, right = it.tee(a)
assert left is not a and right is not a
assert list(x[0] for x in left) == list(range(1, 130))
assert len(events) == 130
assert list(x[0] for x in right) == list(range(1, 130))
assert list(x[0] for x in a) == list(range(1, 130))
assert list(x[0] for x in b) == list(range(1, 130))
assert list(x[0] for x in c) == list(range(1, 130))
assert events == list(range(130))
assert it.tee(1, 0) == ()
assert tuple(map(list, it.tee([1, 2], 1))) == ([1, 2],)
a = it._tee([1, 2, 3])
b = a.__copy__()
assert b is not a
assert next(a) == next(b) == 1
c = it._tee(a)
assert list(c) == [2, 3]
assert list(a) == [2, 3]
assert list(b) == [2, 3]
assert isinstance(it._tee_dataobject(iter([]), [], None), it._tee_dataobject)
error(lambda: it._tee_dataobject(iter([]), [0] * 58, None), ValueError, 'Invalid arguments')
error(lambda: it._tee_dataobject(iter([]), [], object()), ValueError, 'Invalid arguments')
error(lambda: it._tee_dataobject(iter([]), (), None), TypeError, 'teedataobject() argument 2 must be list, not tuple')
"#);
}

#[test]
fn islice_consumption_validation_and_exception_translation() {
    run(r"
assert list(it.islice(range(10), 2, 9, 3)) == [2, 5, 8]
assert list(it.islice(range(5), None, None, None)) == [0, 1, 2, 3, 4]
source = iter(range(10))
assert list(it.islice(source, 5, 2)) == []
assert next(source) == 5
source = iter(range(10))
assert list(it.islice(source, 2, 8, 3)) == [2, 5]
assert next(source) == 8
stop_message = 'Stop argument for islice() must be None or an integer: 0 <= x <= sys.maxsize.'
indices_message = 'Indices for islice() must be None or an integer: 0 <= x <= sys.maxsize.'
step_message = 'Step for islice() must be a positive integer or None.'
for value in (-1, 1.2, 'x', 2**100):
    error(lambda: it.islice([], value), ValueError, stop_message)
for value in (-2,):
    error(lambda: it.islice([], value), ValueError, indices_message)
for value in (-1, 1.2, 'x', 2**100):
    error(lambda: it.islice([], value, 3), ValueError, indices_message)
for value in (0, -1, 'x', 2**100):
    error(lambda: it.islice([], 0, None, value), ValueError, step_message)
class BadIndex:
    def __index__(self): raise RuntimeError('not an index')
error(lambda: it.islice([], BadIndex()), ValueError, stop_message)
error(lambda: it.islice([], BadIndex(), None), ValueError, indices_message)
error(lambda: it.islice([], None, None, BadIndex()), ValueError, step_message)
");
}

#[test]
fn constructor_errors_and_positional_only_rules() {
    run(r#"
error(lambda: it.accumulate(), TypeError, "accumulate() missing required argument 'iterable' (pos 1)")
error(lambda: it.accumulate([], None, 1), TypeError, 'accumulate() takes at most 2 positional arguments (3 given)')
error(lambda: it.batched([], 2, False), TypeError, 'batched() takes exactly 2 positional arguments (3 given)')
error(lambda: it.batched([], 0), ValueError, 'n must be at least one')
error(lambda: it.batched([], 'x'), TypeError, "'str' object cannot be interpreted as an integer")
error(lambda: it.batched([], 2**100), OverflowError, 'Python int too large to convert to C ssize_t')
error(lambda: it.combinations([], -1), ValueError, 'r cannot be negative')
error(lambda: it.combinations_with_replacement([], -1), ValueError, 'r cannot be negative')
def exhausted():
    raise KeyError('consumed')
    yield
error(lambda: it.combinations(exhausted(), -1), ValueError, 'r cannot be negative')
error(lambda: it.permutations([], -1), ValueError, 'r must be non-negative')
error(lambda: it.permutations([], 1.0), TypeError, 'Expected int as r')
error(lambda: it.product([], repeat=-1), ValueError, 'repeat argument cannot be negative')
error(lambda: it.product([], repeat=2**63-1), OverflowError, 'repeat argument too large')
error(lambda: it.repeat(1, None), TypeError, "'NoneType' object cannot be interpreted as an integer")
error(lambda: it.tee([], -1), ValueError, 'n cannot be negative')
error(lambda: it.tee([], n=1), TypeError, 'itertools.tee() takes no keyword arguments')
error(lambda: it.chain(bad=1), TypeError, 'chain() takes no keyword arguments')
error(lambda: it.cycle(iterable=[]), TypeError, 'cycle() takes no keyword arguments')
error(lambda: it.islice([]), TypeError, 'islice expected at least 2 arguments, got 1')
error(lambda: it._grouper([], 0), TypeError, '_grouper() argument 1 must be itertools.groupby, not list')
error(lambda: it.zip_longest(bad=1), TypeError, 'zip_longest() got an unexpected keyword argument')
error(lambda: it.count(bad=1), TypeError, "count() got an unexpected keyword argument 'bad'")
assert list(it.batched(iterable=[1, 2], n=2)) == [(1, 2)]
assert list(it.combinations(iterable=[1, 2], r=2)) == [(1, 2)]
assert list(it.repeat(object='x', times=2)) == ['x', 'x']
"#);
}

#[test]
fn raw_stopiteration_values_and_sticky_versus_resumable_errors() {
    run(r#"
class Exhaust:
    def __iter__(self): return self
    def __next__(self): raise StopIteration(42)
for factory in (lambda: it.accumulate(Exhaust()), lambda: it.compress(Exhaust(), []), lambda: it.dropwhile(None, Exhaust()), lambda: it.filterfalse(None, Exhaust()), lambda: it.takewhile(None, Exhaust()), lambda: it.starmap(None, Exhaust()), lambda: it.pairwise(Exhaust()), lambda: it.islice(Exhaust(), None)):
    try:
        next(factory())
    except StopIteration as exception:
        assert exception.args == (42,)
    else:
        raise AssertionError('expected exhaustion')
for factory in (lambda: it.batched(Exhaust(), 2), lambda: it.chain(Exhaust()), lambda: it.zip_longest(Exhaust()), lambda: it.groupby(Exhaust()), lambda: it.tee(Exhaust())[0]):
    try:
        next(factory())
    except StopIteration as exception:
        assert exception.args == ()
    else:
        raise AssertionError('expected exhaustion')
class Intermittent:
    def __init__(self): self.n = 0
    def __iter__(self): return self
    def __next__(self):
        self.n += 1
        if self.n == 1: raise ValueError('temporary')
        if self.n == 2: return 10
        raise StopIteration
for factory in (lambda x: it.accumulate(x), lambda x: it.cycle(x), lambda x: it.dropwhile(lambda x: False, x), lambda x: it.takewhile(lambda x: True, x), lambda x: it.chain(x), lambda x: it.tee(x)[0]):
    iterator = factory(Intermittent())
    error(lambda: next(iterator), ValueError, 'temporary')
    assert next(iterator) == 10
for factory in (lambda x: it.batched(x, 2), lambda x: it.islice(x, None), lambda x: it.pairwise(x), lambda x: it.zip_longest(x)):
    iterator = factory(Intermittent())
    error(lambda: next(iterator), ValueError, 'temporary')
    assert next(iterator, None) is None
# An invalid chained source exhausts the chain, unlike an active-source error.
iterator = it.chain([1], 2, [3])
assert next(iterator) == 1
error(lambda: next(iterator), TypeError, "'int' object is not iterable")
assert next(iterator, None) is None
"#);
}

#[test]
fn source_and_callback_reentrancy_matches_cpython() {
    run(r"
seen = []
iterator = None
class Source:
    def __iter__(self): return self
    def __next__(self): return next(iterator)
iterator, other = it.tee(Source())
error(lambda: next(iterator), RuntimeError, 'cannot re-enter the tee iterator')
error(lambda: next(other), RuntimeError, 'cannot re-enter the tee iterator')
def add(left, right):
    if right == 2: seen.append(next(accumulator))
    return left + right
accumulator = it.accumulate([1, 2, 3], add)
assert next(accumulator) == 1
assert next(accumulator) == 3
assert seen == [4]
assert next(accumulator, None) is None
seen = []
def predicate(value):
    if value == 1:
        seen.append(next(dropped))
        return True
    return False
dropped = it.dropwhile(predicate, [1, 2, 3])
assert next(dropped) == 3
assert seen == [2]
seen = []
class PairSource:
    def __init__(self):
        self.source = iter(range(4))
        self.entered = False
    def __iter__(self): return self
    def __next__(self):
        if not self.entered:
            self.entered = True
            seen.append(next(pairs))
        return next(self.source)
pairs = it.pairwise(PairSource())
assert next(pairs) == (2, 3)
assert seen == [(0, 1)]
assert next(pairs, None) is None
seen = []
class Number:
    entered = False
    def __int__(self): return 0
    def __add__(self, step):
        if not self.entered:
            self.entered = True
            seen.append(next(counter) is self)
        return 1
number = Number()
counter = it.count(number)
assert next(counter) is number
assert seen == [True]
assert next(counter) == 1
");
}

#[test]
fn groupby_comparison_reentrancy_keeps_snapshot_operands_alive() {
    run(r"
seen = []
class Key:
    entered = False
    def __init__(self, value): self.value = value
    def __eq__(self, other):
        if not Key.entered:
            Key.entered = True
            seen.append(next(groups))
        return self.value == other.value
values = [Key(0), Key(0), Key(1)]
groups = it.groupby(values)
key, group = next(groups)
assert next(group) is values[0]
assert next(groups, None) is None
assert len(seen) == 1
key, group = seen[0]
assert key is values[2]
assert list(group) == [values[2]]
seen = []
class GroupKey:
    entered = False
    def __init__(self, value): self.value = value
    def __eq__(self, other):
        if not GroupKey.entered:
            GroupKey.entered = True
            seen.append(next(group))
        return self.value == other.value
values = [GroupKey(0), GroupKey(0), GroupKey(1)]
groups = it.groupby(values)
key, group = next(groups)
assert next(group) is values[0]
assert next(group, None) is None
assert seen == [values[1]]
key, group = next(groups)
assert key is values[2]
assert list(group) == [values[2]]
");
}

#[test]
fn cpython_314_pickle_removal_preserves_only_tee_shallow_copy() {
    run(r#"
import copy
import pickle
samples = [it.accumulate([]), it.batched([], 1), it.chain(), it.combinations([], 0), it.combinations_with_replacement([], 0), it.compress([], []), it.count(), it.cycle([]), it.dropwhile(None, []), it.filterfalse(None, []), it.groupby([]), it.islice([], None), it.pairwise([]), it.permutations([]), it.product(), it.repeat(1), it.starmap(None, []), it.takewhile(None, []), it.zip_longest(), it._tee_dataobject(iter([]), [], None)]
parent = it.groupby([1])
key, group = next(parent)
samples.append(group)
for iterator in samples:
    message = "cannot pickle 'itertools." + type(iterator).__name__ + "' object"
    error(lambda: pickle.dumps(iterator), TypeError, message)
    error(lambda: copy.copy(iterator), TypeError, message)
    error(lambda: copy.deepcopy(iterator), TypeError, message)
a = it._tee([1, 2])
b = copy.copy(a)
assert next(a) == next(b) == 1
error(lambda: pickle.dumps(a), TypeError, "cannot pickle 'itertools._tee' object")
error(lambda: copy.deepcopy(a), TypeError, "cannot pickle 'itertools._tee' object")
"#);
}

//! Native bisect protocol, comparison-order and parser regressions from CPython 3.14.6.
//!
//! By-design budget: four Match-driver interpreters: three non-stress programs for all
//! stdlib imports/oracle cases and the scalar searches, and one native-only stress program
//! with five bisections or insertions. No driver matrix or stdlib imports under GC stress.

mod support;

use abi::Value;
use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

enum GcMode {
    Normal,
    Stress,
}

fn interpreter(mode: GcMode) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(
        Driver::Match,
        false,
        matches!(mode, GcMode::Stress),
    ));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn run(vm: &mut VmThread, source: &str) -> Value {
    let unit = support::compile(vm, source, "<bisect test>");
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
    globals
}

#[test]
fn native_bisection_roots_keys_and_sequence_items_under_gc_stress() {
    let mut interp = interpreter(GcMode::Stress);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _bisect as q
values = [(1, 'a'), (3, 'c')]
def key(item):
    scratch = [item, [object()]]
    return item[0]
q.insort_left(values, (2, 'b'), key=key)
assert values == [(1, 'a'), (2, 'b'), (3, 'c')]
assert q.bisect_left(values, 2, key=key) == 1
assert q.bisect_right(values, 2, key=key) == 2
class Sequence:
    def __len__(self):
        return 4
    def __getitem__(self, index):
        scratch = [self, [object()]]
        return index * 2
assert q.bisect_left(Sequence(), 3) == 2
assert q.bisect_right(Sequence(), 3) == 2
",
    );
}

#[test]
fn stdlib_wrappers_import_with_the_native_primitives() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import bisect
import heapq
import struct
import pickle
import random
assert struct.pack('>I', 0x12345678) == b'\x12\x34\x56\x78'
assert struct.unpack('<h', b'\xff\xff') == (-1,)
assert pickle.HIGHEST_PROTOCOL == 5
assert random.Random(42).random() == 0.6394267984578837
assert heapq.nsmallest(3, [8, 1, 6, 2, 7, 3]) == [1, 2, 3]
assert bisect.bisect([1, 2, 2, 4], 2) == 3
",
    );
}

#[test]
fn native_bisection_preserves_oracle_protocol_order() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"import _bisect
import bisect
import sys
for function in [_bisect.bisect_left, _bisect.bisect_right, _bisect.insort_left, _bisect.insort_right]:
    assert function.__text_signature__ == '($module, /, a, x, lo=0, hi=None, *, key=None)'
    assert function.__module__ == '_bisect'
    assert function.__self__ is _bisect
assert sorted(name for name in vars(_bisect) if not name.startswith('__')) == ['bisect_left', 'bisect_right', 'insort_left', 'insort_right']
assert bisect.bisect_left is _bisect.bisect_left
assert bisect.bisect is _bisect.bisect_right
assert bisect.insort is _bisect.insort_right
values = [1, 2, 2, 2, 4]
assert [(bisect.bisect_left(values, x), bisect.bisect_right(values, x)) for x in [0, 2, 3, 5]] == [(0, 0), (1, 4), (4, 4), (5, 5)]
for function in [bisect.bisect_left, bisect.bisect_right]:
    assert [function([], 2), function([2], 1), function([2], 2), function([2], 3)] == ([0, 0, 0, 1] if function is bisect.bisect_left else [0, 0, 1, 1])
    assert function(values, 2, 2, 3) == (2 if function is bisect.bisect_left else 3)
    assert function(values, 2, 3, 3) == 3
    assert function(values, 2, hi=-1) == function(values, 2)
    assert function(values, 2, hi=-2) == 0
    assert function(a=values, x=2, lo=3, hi=3, key=None) == 3
for function in [bisect.insort_left, bisect.insort_right]:
    values = []
    for x in [0, -1, 2**70, 0]:
        assert function(values, x) is None
    assert values == [-1, 0, 0, 2**70]
values = [(1, 'old'), (2, 'end')]
bisect.insort_left(values, (1, 'new'), key=lambda item: item[0])
assert values == [(1, 'new'), (1, 'old'), (2, 'end')]
values = [(1, 'old'), (2, 'end')]
bisect.insort_right(values, (1, 'new'), key=lambda item: item[0])
bisect.insort(values, (1, 'last'), key=lambda item: item[0])
assert values == [(1, 'old'), (1, 'new'), (1, 'last'), (2, 'end')]
calls = []
def key(value):
    calls.append(value)
    return len(value)
values = ['a', 'ccc']
bisect.insort_left(values, 'bb', key=key)
assert values == ['a', 'bb', 'ccc']
assert calls == ['bb', 'ccc', 'a']
for function, expected_index, expected_calls in [(bisect.bisect_left, 1, ['cc', 'bb', 'a']), (bisect.bisect_right, 3, ['cc', 'dddd'])]:
    calls.clear()
    assert function(['a', 'bb', 'cc', 'dddd'], 2, key=key) == expected_index
    assert calls == expected_calls
class Sequence:
    def __len__(self):
        calls.append('len')
        return 4
    def __getitem__(self, index):
        calls.append(('get', index))
        garbage = [str(i) for i in range(20)]
        return index * 2
for function in [bisect.bisect_left, bisect.bisect_right]:
    calls.clear()
    assert function(Sequence(), 3) == 2
    assert calls == ['len', ('get', 2), ('get', 1)]
class VirtualSequence:
    def __len__(self):
        return sys.maxsize
    def __getitem__(self, index):
        return index * 2
assert bisect.bisect_left(VirtualSequence(), sys.maxsize) == 2**62
assert bisect.bisect_right(VirtualSequence(), sys.maxsize) == 2**62
class Indexed:
    def __init__(self, n):
        self.n = n
    def __index__(self):
        calls.append(self.n)
        return self.n
calls.clear()
assert bisect.bisect_left([1, 2, 3], 2, Indexed(1), Indexed(3)) == 1
assert calls == [1, 3]
class ListSubclass(list):
    def __len__(self):
        calls.append('len')
        return super().__len__()
    def __getitem__(self, index):
        calls.append(('get', index))
        return super().__getitem__(index)
    def insert(self, index, value):
        calls.append(('insert', index, value))
        super().insert(index, value)
values = ListSubclass([1, 3])
calls.clear()
bisect.insort_left(values, 2)
assert values == [1, 2, 3]
assert calls == ['len', ('get', 1), ('get', 0), ('insert', 1, 2)]
class MappingSubclass(dict):
    pass
assert bisect.bisect_left(MappingSubclass(), 1, hi=0) == 0
wide = 1 << 63
huge = 1 << 260
for seq, needle, left, right in [
    ([-huge, -wide, -1, wide, wide, huge], wide, 3, 5),
    ((-huge, -wide, -1, wide, huge), -huge, 0, 1),
    ((-wide, 0, True, 1.0, wide), 1, 2, 4),
    (['z', '\xff', '\u0100', '\u0100', '\U00010000'], '\u0100', 2, 4),
    ([b'', b'\x00', b'\x80', b'\x80\x00'], b'\x80', 2, 3),
    (b'\x00\x80\x80\xff', 128, 1, 3),
]:
    assert bisect.bisect_left(seq, needle) == left
    assert bisect.bisect_right(seq, needle) == right
# hi is not clamped, but raises only if the search probes outside the sequence.
assert bisect.bisect_left([0, wide, huge], 0, 0, 4) == 0
try:
    bisect.bisect_right([0, wide, huge], huge, 0, 4)
except IndexError:
    pass
else:
    raise AssertionError('hi was clamped')
class Contrary(int):
    def __lt__(self, other):
        calls.append('lt')
        return False
    def __gt__(self, other):
        calls.append('gt')
        return True
# A pure first probe followed by a subclass probe must not swallow or repeat its call.
seq = [0, Contrary(3), wide, huge]
calls.clear()
assert bisect.bisect_left(seq, wide - 1) == 1
assert bisect.bisect_right(seq, wide - 1) == 1
assert calls == ['lt', 'gt']
class Comparable:
    def __init__(self, n):
        self.n = n
    def __lt__(self, other):
        calls.append(('lt', self.n, other.n))
        return NotImplemented
    def __gt__(self, other):
        calls.append(('gt', self.n, other.n))
        return self.n > other.n
for function, index, expected in [
    (bisect.bisect_left, 3, [('lt', 4, 3), ('lt', 4, 3), ('gt', 3, 4), ('lt', 2, 3), ('gt', 3, 2), ('lt', 3, 3), ('gt', 3, 3)]),
    (bisect.bisect_right, 4, [('lt', 3, 4), ('lt', 3, 4), ('gt', 4, 3), ('lt', 3, 2), ('gt', 2, 3), ('lt', 3, 3), ('gt', 3, 3)]),
]:
    calls.clear()
    assert function([Comparable(i) for i in range(8)], Comparable(3)) == index
    assert calls == expected
class Mutating:
    def __lt__(self, other):
        values.clear()
        return False
for function in [bisect.bisect_left, bisect.bisect_right]:
    values = [Mutating() for _ in range(4)]
    try:
        function(values, Mutating())
    except IndexError as error:
        assert str(error) == 'list index out of range'
    else:
        raise AssertionError('mutation must be detected by the next indexed read')
for function in [bisect.insort_left, bisect.insort_right]:
    calls.clear()
    def key(value):
        calls.append(value)
        return value
    try:
        function([], 1, lo=-1, key=key)
    except ValueError as error:
        assert str(error) == 'lo cannot be negative'
    else:
        raise AssertionError('negative lo')
    assert calls == []
class HugeIndex:
    def __index__(self):
        return 10**100
for function in [bisect.bisect_left, bisect.bisect_right, bisect.insort_left, bisect.insort_right]:
    name = function.__name__
    for arguments, keywords, kind, message in [
        ((), {}, TypeError, name + "() missing required argument 'a' (pos 1)"),
        (([],), {}, TypeError, name + "() missing required argument 'x' (pos 2)"),
        (([], 1, 0, 0, 0), {}, TypeError, name + '() takes at most 4 positional arguments (5 given)'),
        (([], 1, 0, 0, 0, 0), {}, TypeError, name + '() takes at most 5 arguments (6 given)'),
        (([], 1), {'bad': 1}, TypeError, name + "() got an unexpected keyword argument 'bad'"),
        (([], 1), {'a': []}, TypeError, 'argument for ' + name + "() given by name ('a') and position (1)"),
        (([], 1, None), {}, TypeError, "'NoneType' object cannot be interpreted as an integer"),
        (([], 1, -1), {}, ValueError, 'lo cannot be negative'),
        (([], 1, -1, 'x'), {}, ValueError, 'lo cannot be negative'),
        (({}, 1), {}, TypeError, 'dict is not a sequence'),
        ((1, 1), {}, TypeError, "object of type 'int' has no len()"),
        ((1, 1, 0, 0), {}, TypeError, "'int' object does not support indexing"),
        (([], 1, 10**100), {}, OverflowError, 'Python int too large to convert to C ssize_t'),
        (([], 1), {'hi': 10**100}, OverflowError, "cannot fit 'int' into an index-sized integer"),
        (([], 1), {'hi': HugeIndex()}, OverflowError, "cannot fit 'HugeIndex' into an index-sized integer"),
        (([], 1), {'hi': 1.5}, TypeError, "argument should be integer or None, not 'float'"),
    ]:
        try:
            function(*arguments, **keywords)
        except kind as error:
            assert str(error) == message, (name, str(error), message)
        else:
            raise AssertionError((name, arguments, keywords))
"#,
    );
}

/// The native scalar searches (`objects::float::bisect_by`, a fixed number of probes) against
/// the textbook loops, in lists and tuples of every length up to 39 (33 for ints). Floats:
/// keys below, between, equal to and above the items, signed zeros, infinities and NaN;
/// duplicates, NaN items and unsorted input. Ints: runs across the immediate, machine-word
/// and wider ranges (where the word search hands over to the general order), bools, and
/// bytes items. Items of another kind make the generic search decide or raise as CPython
/// 3.15.2 does (the program passes there unchanged).
#[test]
fn scalar_search_matches_the_textbook_loops() {
    let mut interp = interpreter(GcMode::Normal);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _bisect as q
def left(a, x):
    lo, hi = 0, len(a)
    while lo < hi:
        mid = (lo + hi) // 2
        if a[mid] < x:
            lo = mid + 1
        else:
            hi = mid
    return lo
def right(a, x):
    lo, hi = 0, len(a)
    while lo < hi:
        mid = (lo + hi) // 2
        if x < a[mid]:
            hi = mid
        else:
            lo = mid + 1
    return lo
def outcome(search, a, x):
    try:
        return search(a, x)
    except TypeError as error:
        return type(error).__name__
nan, inf = float('nan'), float('inf')
keys = [-inf, -1.0, -0.0, 0.0, 0.25, 0.5, 1.0, 3.75, 9.0, 9.5, 100.0, inf, nan]
checked = 0
for n in range(0, 40):
    items = [i * 0.5 for i in range(n)]
    for a in (items, tuple(items)):
        for x in keys:
            assert q.bisect_left(a, x) == left(a, x), (n, x)
            assert q.bisect_right(a, x) == right(a, x), (n, x)
            checked += 1
for a in (
    [1.0, 1.0, 1.0, 1.0],
    [0.0, nan, 1.0, nan, 2.0],
    [nan],
    [nan, nan, nan],
    [3.0, 1.0, 2.0, 0.0, 5.0],
    [1.0, 2.0, 2.0, 2.0, 3.0, 3.0, 4.0],
    [0.5, 1.5, 2.5, 'x'],
    ['x', 0.5, 1.5, 2.5],
    [0.5, 1, 2.5, 3],
    [0.5, True, 2.5],
    [1, 2, 3],
    [0.5, None],
):
    for a in (a, tuple(a)):
        for x in keys:
            assert outcome(q.bisect_left, a, x) == outcome(left, a, x), (a, x)
            assert outcome(q.bisect_right, a, x) == outcome(right, a, x), (a, x)
            checked += 1
assert checked == 1352, checked
big = 1 << 63
keys = [-big - 1, -big, -big + 1, -(1 << 47) - 1, -(1 << 46), -3, 0, 1, 2, 5, (1 << 46) - 1,
        1 << 46, big - 1, big, 1 << 64, True, False]
for n in range(0, 34):
    for base in (-4, (1 << 46) - 8, big - 20, -big - 8):
        items = [base + 3 * i for i in range(n)]
        probes = keys + [base + 3 * i + d for i in (0, n // 2, n) for d in (-1, 0, 1)]
        for a in (items, tuple(items)):
            for x in probes:
                assert q.bisect_left(a, x) == left(a, x), (a, x)
                assert q.bisect_right(a, x) == right(a, x), (a, x)
for a in (
    [3, 1, 2, 0, 5],
    [big, 1, -big - 1, 7],
    [5, 5, 5, 5],
    [1, True, 2],
    [False, True],
    [1, 2.5, 3],
    [1, 'x'],
    bytes(range(0, 256, 7)),
):
    for a in (a, tuple(a)):
        for x in keys + [7, 8, 255, 256, 2.5]:
            assert outcome(q.bisect_left, a, x) == outcome(left, a, x), (a, x)
            assert outcome(q.bisect_right, a, x) == outcome(right, a, x), (a, x)
",
    );
}

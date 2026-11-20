//! CPython 3.14.6 `_heapq` fixtures and one focused native rooting program.
//!
//! By-design budget: 10 Match-driver interpreters: nine non-stress behavior programs
//! (including the 2500/2501-entry fixtures and stdlib imports), plus one stress program
//! with 13 heap operations. No driver matrix or stdlib import under GC stress.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

enum GcMode {
    Normal,
    Stress,
}

fn run(source: &str) {
    run_with_gc(source, GcMode::Normal);
}

fn run_with_gc(source: &str, mode: GcMode) {
    let mut interp = support::start(support::config(
        Driver::Match,
        false,
        matches!(mode, GcMode::Stress),
    ));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_heapq", builtins::stdlib::heapq::init);
    let unit = support::compile(vm, source, "<heapq test>");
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
fn native_heap_comparison_operands_survive_gc_stress() {
    run_with_gc(
        r"
import _heapq as q
class Item:
    def __init__(self, value):
        self.value = value
    def __lt__(self, other):
        scratch = [self, other, [object()]]
        return self.value < other.value
h = [Item(3)]
q.heappush(h, Item(1))
q.heappush(h, Item(2))
assert [q.heappop(h).value for _ in range(3)] == [1, 2, 3]
h = [Item(3), Item(1), Item(2)]
q.heapify_max(h)
q.heappush_max(h, Item(4))
assert q.heappushpop_max(h, Item(0)).value == 4
assert q.heapreplace_max(h, Item(-1)).value == 3
assert [q.heappop_max(h).value for _ in range(4)] == [2, 1, 0, -1]
",
        GcMode::Stress,
    );
}

#[test]
fn native_surface_and_exact_argument_errors() {
    run(r"
import sys
assert '_heapq' not in sys.modules
import _heapq as q
assert sys.modules['_heapq'] is q
names = ['heapify', 'heapify_max', 'heappop', 'heappop_max', 'heappush', 'heappush_max', 'heappushpop', 'heappushpop_max', 'heapreplace', 'heapreplace_max']
assert sorted(n for n in vars(q) if not n.startswith('__')) == names
assert q.__doc__.startswith('Heap queue algorithm (a.k.a. priority queue).\n\nHeaps are arrays')
class Pretend:
    def __len__(self): return 0
    def __getitem__(self, index): return 0
    def append(self, value): raise AssertionError('not a list')

def error(thunk, cls, message):
    try:
        thunk()
    except cls as exc:
        assert str(exc) == message, (str(exc), message)
    else:
        raise AssertionError(message)

for name in names:
    f = getattr(q, name)
    one = name in ('heapify', 'heapify_max', 'heappop', 'heappop_max')
    assert f.__name__ == name and f.__qualname__ == name
    assert f.__module__ == '_heapq' and f.__self__ is q
    assert f.__text_signature__ == ('($module, heap, /)' if one else '($module, heap, item, /)')
    if one:
        for args in [(), ([], 1), ([], 1, 2)]:
            error(lambda: f(*args), TypeError, '_heapq.' + name + '() takes exactly one argument (' + str(len(args)) + ' given)')
    else:
        for args in [(), ([],), ([], 1, 2)]:
            error(lambda: f(*args), TypeError, name + ' expected 2 arguments, got ' + str(len(args)))
    for value, typename in [(None, 'None'), ((), 'tuple'), ({}, 'dict'), (0, 'int'), (Pretend(), 'Pretend')]:
        args = (value,) if one else (value, 1)
        word = 'argument' if one else 'argument 1'
        error(lambda: f(*args), TypeError, name + '() ' + word + ' must be list, not ' + typename)
    error(lambda: f(heap=[], item=1), TypeError, '_heapq.' + name + '() takes no keyword arguments')
    error(lambda: f([], item=1), TypeError, '_heapq.' + name + '() takes no keyword arguments')
    error(lambda: f((), unknown=1), TypeError, '_heapq.' + name + '() takes no keyword arguments')
    for typename, shown in [('A' * 60, 'A' * 50), ('é' * 60, 'é' * 25), ('€' * 60, '€' * 16), ('a' * 49 + 'é', 'a' * 49)]:
        value = type(typename, (), {})()
        args = (value,) if one else (value, 1)
        word = 'argument' if one else 'argument 1'
        error(lambda: f(*args), TypeError, name + '() ' + word + ' must be list, not ' + shown)
for name in ['heappop', 'heappop_max', 'heapreplace', 'heapreplace_max']:
    f = getattr(q, name)
    args = ([],) if name.startswith('heappop') else ([], 1)
    error(lambda: f(*args), IndexError, 'index out of range')
for name in ['heappushpop', 'heappushpop_max']:
    token = object()
    h = []
    assert getattr(q, name)(h, token) is token and h == []
for name in ['heapify', 'heapify_max']:
    h = []
    assert getattr(q, name)(h) is None and h == []
    token = object()
    h = [token]
    assert getattr(q, name)(h) is None and h[0] is token
");
}

#[test]
fn exact_comparison_order_and_equal_item_identity() {
    run(r"
import _heapq as q
log = []
class Item:
    def __init__(self, n, key=None):
        self.n = n
        self.key = n if key is None else key
    def __lt__(self, other):
        log.append((self.n, other.n))
        return self.key < other.key
    def __eq__(self, other):
        raise AssertionError('heapq must only use less-than')

cases = [
    ('heapify', [9, 4, 7, 1, 0, 3, 2], None, [(3, 2), (7, 2), (1, 0), (4, 0), (0, 2), (1, 4), (9, 1)], [0, 1, 2, 9, 4, 3, 7], None),
    ('heapify_max', [9, 4, 7, 1, 0, 3, 2], None, [(2, 3), (3, 7), (0, 1), (1, 4), (7, 4), (2, 3), (3, 9), (7, 9)], [9, 4, 7, 1, 0, 3, 2], None),
    ('heappush', [0, 2, 1, 5, 4, 3, 6], -1, [(-1, 5), (-1, 2), (-1, 0)], [-1, 0, 1, 2, 4, 3, 6, 5], None),
    ('heappush_max', [9, 7, 8, 5, 6, 4, 3], 10, [(5, 10), (7, 10), (9, 10)], [10, 9, 8, 7, 6, 4, 3, 5], None),
    ('heappop', [0, 2, 1, 5, 4, 3, 6], None, [(2, 1), (6, 3)], [1, 2, 3, 5, 4, 6], 0),
    ('heappop_max', [9, 7, 8, 5, 6, 4, 3], None, [(8, 7), (4, 3)], [8, 7, 4, 5, 6, 3], 9),
    ('heapreplace', [0, 2, 1, 5, 4, 3, 6], 9, [(2, 1), (3, 6), (9, 3)], [1, 2, 3, 5, 4, 9, 6], 0),
    ('heapreplace_max', [9, 7, 8, 5, 6, 4, 3], 0, [(8, 7), (3, 4), (4, 0)], [8, 7, 4, 5, 6, 0, 3], 9),
    ('heappushpop', [0, 2, 1, 5, 4, 3, 6], 9, [(0, 9), (2, 1), (3, 6), (9, 3)], [1, 2, 3, 5, 4, 9, 6], 0),
    ('heappushpop_max', [9, 7, 8, 5, 6, 4, 3], 0, [(0, 9), (8, 7), (3, 4), (4, 0)], [8, 7, 4, 5, 6, 0, 3], 9),
]
for name, values, extra, comparisons, layout, returned in cases:
    h = [Item(n) for n in values]
    log.clear()
    result = getattr(q, name)(h) if extra is None else getattr(q, name)(h, Item(extra))
    assert log == comparisons, (name, log)
    assert [v.n for v in h] == layout, name
    assert (None if result is None else result.n) == returned, name
for maximum in [False, True]:
    h = [Item(n, 0) for n in range(7)]
    log.clear()
    getattr(q, 'heapify_max' if maximum else 'heapify')(h)
    expected = [(6, 5), (6, 2), (4, 3), (4, 1), (6, 4), (2, 5), (2, 0)] if maximum else [(5, 6), (2, 6), (3, 4), (1, 4), (4, 6), (5, 2), (0, 2)]
    assert log == expected
    assert [v.n for v in h] == [6, 4, 2, 3, 1, 5, 0]
    pop = q.heappop_max if maximum else q.heappop
    assert [pop(h).n for _ in range(7)] == [6, 2, 5, 0, 1, 4, 3]
    a, b = Item(1, 0), Item(2, 0)
    h = [a]
    log.clear()
    assert getattr(q, 'heappushpop_max' if maximum else 'heappushpop')(h, b) is b
    assert h[0] is a
    assert log == ([(2, 1)] if maximum else [(1, 2)])
# Less-than is still called for an object compared with itself.
a = Item(3)
h = [a]
log.clear()
q.heappush(h, a)
assert log == [(3, 3)]
");
}

#[test]
fn cache_friendly_heapify_preserves_c_comparison_order() {
    run(r"
import _heapq as q
count = 0
checksum = 0
class Equal:
    def __init__(self, n): self.n = n
    def __lt__(self, other):
        global count, checksum
        count += 1
        checksum = (checksum * 1000003 + self.n * 2501 + other.n) % 1000000007
        return False
for size, maximum, expected_count, expected_checksum in [
    (2500, False, 3734, 394062631), (2500, True, 3734, 770387830),
    (2501, False, 3735, 402292608), (2501, True, 3735, 520947387),
]:
    h = [Equal(n) for n in range(size)]
    count = 0
    checksum = 0
    getattr(q, 'heapify_max' if maximum else 'heapify')(h)
    assert (count, checksum) == (expected_count, expected_checksum), (size, maximum, count, checksum)
    if size == 2501:
        assert [x.n for x in h[:16]] == [2046, 1534, 1022, 1278, 766, 1790, 510, 2302, 638, 1406, 382, 1662, 894, 1918, 254, 2174]
");
}

#[test]
fn list_subclass_overrides_are_never_used() {
    run(r"
import _heapq as q
class Heap(list):
    def trap(self, *args): raise AssertionError('subclass override called')
    __len__ = __bool__ = __iter__ = __getitem__ = __setitem__ = __delitem__ = trap
    append = pop = clear = extend = insert = trap

def values(h):
    return [list.__getitem__(h, i) for i in range(list.__len__(h))]
for maximum in [False, True]:
    suffix = '_max' if maximum else ''
    h = Heap([3, 1, 2, 1, -1, 2 ** 70])
    h.marker = object()
    marker = h.marker
    assert getattr(q, 'heapify' + suffix)(h) is None
    assert getattr(q, 'heappush' + suffix)(h, 0) is None
    expected = sorted([-1, 0, 1, 1, 2, 3, 2 ** 70], reverse=maximum)
    assert [getattr(q, 'heappop' + suffix)(h) for _ in range(7)] == expected
    assert h.marker is marker and values(h) == []
    list.append(h, 2)
    assert getattr(q, 'heapreplace' + suffix)(h, 3) == 2
    assert values(h) == [3]
    incoming = 1 if maximum else 5
    assert getattr(q, 'heappushpop' + suffix)(h, incoming) == 3
    assert values(h) == [incoming]
    assert type(h) is Heap and h.marker is marker
");
}

#[test]
fn exceptions_preserve_the_exact_partially_modified_heap() {
    run(r"
import _heapq as q
calls = 0
class Item:
    def __init__(self, n): self.n = n
    def __lt__(self, other):
        global calls
        calls += 1
        if calls == failure:
            raise ValueError('comparison')
        return self.n < other.n
cases = [
    ('heappush', [0, 2, 1, 5, 4, 3, 6], -1, 2, [0, 2, 1, -1, 4, 3, 6, 5]),
    ('heappush_max', [9, 7, 8, 5, 6, 4, 3], 10, 2, [9, 7, 8, 10, 6, 4, 3, 5]),
    ('heappop', [0, 2, 1, 5, 4, 3, 6], None, 2, [1, 2, 3, 5, 4, 6]),
    ('heappop_max', [9, 7, 8, 5, 6, 4, 3], None, 2, [8, 7, 4, 5, 6, 3]),
    ('heapreplace', [0, 2, 1, 5, 4, 3, 6], 9, 2, [1, 2, 9, 5, 4, 3, 6]),
    ('heapreplace_max', [9, 7, 8, 5, 6, 4, 3], 0, 2, [8, 7, 0, 5, 6, 4, 3]),
    ('heapify', [9, 4, 7, 1, 0, 3, 2], None, 2, [9, 4, 2, 1, 0, 3, 7]),
    ('heapify_max', [9, 4, 7, 1, 0, 3, 2], None, 2, [9, 4, 3, 1, 0, 7, 2]),
    ('heappushpop', [0, 2, 1, 5, 4, 3, 6], 9, 3, [1, 2, 9, 5, 4, 3, 6]),
    ('heappushpop_max', [9, 7, 8, 5, 6, 4, 3], 0, 3, [8, 7, 0, 5, 6, 4, 3]),
]
for name, data, extra, failure, expected in cases:
    h = [Item(n) for n in data]
    calls = 0
    try:
        if extra is None: getattr(q, name)(h)
        else: getattr(q, name)(h, Item(extra))
    except ValueError as exc:
        assert str(exc) == 'comparison'
    else:
        raise AssertionError(name)
    assert calls == failure
    assert [v.n for v in h] == expected, name
");
}

#[test]
fn comparison_mutation_and_error_precedence() {
    run(r"
import _heapq as q
import gc
names = ['heappush', 'heappush_max', 'heappop', 'heappop_max', 'heapreplace', 'heapreplace_max', 'heapify', 'heapify_max', 'heappushpop', 'heappushpop_max']
fired = False
class Item:
    def __init__(self, n): self.n = n
    def __lt__(self, other):
        global fired
        if not fired:
            fired = True
            if action == 'clear' or action == 'error': h.clear()
            elif action == 'append': h.append(Item(99))
            elif action == 'same': h[:] = [Item(10 + i) for i in range(len(h))]
            gc.collect()
            # The compared entries may no longer be in the heap; keep using them
            # after collection to exercise native callback operand lifetimes.
            assert isinstance(self.n, int) and isinstance(other.n, int)
            if action == 'error': raise LookupError('comparison failed')
        return answer
for name in names:
    pushpop = name.startswith('heappushpop')
    for action in ['clear', 'append', 'error']:
        for answer in [False, True]:
            h = [Item(i) for i in range(7)]
            extra = Item(8)
            fired = False
            try:
                result = getattr(q, name)(h, extra) if name.startswith('heappush') or name.startswith('heapreplace') else getattr(q, name)(h)
            except Exception as exc:
                if action == 'error':
                    assert type(exc) is LookupError and str(exc) == 'comparison failed'
                elif pushpop:
                    assert action == 'clear' and answer
                    assert type(exc) is IndexError and str(exc) == 'index out of range'
                else:
                    assert type(exc) is RuntimeError and str(exc) == 'list changed size during iteration'
            else:
                assert pushpop and action != 'error'
                assert result is extra if not answer else result.n == 0
            if action in ['clear', 'error']:
                assert h == []
            elif not pushpop:
                expected = [0, 1, 2, 3, 4, 5, 6, 8, 99] if name.startswith('heappush') else ([6, 1, 2, 3, 4, 5, 99] if name.startswith('heappop') else ([8, 1, 2, 3, 4, 5, 6, 99] if name.startswith('heapreplace') else [0, 1, 2, 3, 4, 5, 6, 99]))
                assert [v.n for v in h] == expected, name
# Same-size replacement must swap the live entries, not stale comparison operands.
same = {
    'heappush': ([10, 11, 12, 13, 14, 15, 16, 17], [17, 10, 12, 11, 14, 15, 16, 13]),
    'heappush_max': ([10, 11, 12, 13, 14, 15, 16, 17], [17, 10, 12, 11, 14, 15, 16, 13]),
    'heappop': ([12, 11, 15, 13, 14, 10], [10, 11, 12, 13, 14, 15]),
    'heappop_max': ([12, 11, 15, 13, 14, 10], [10, 11, 12, 13, 14, 15]),
    'heapreplace': ([12, 11, 16, 13, 14, 15, 10], [10, 11, 12, 13, 14, 15, 16]),
    'heapreplace_max': ([12, 11, 16, 13, 14, 15, 10], [10, 11, 12, 13, 14, 15, 16]),
    'heapify': ([16, 14, 12, 13, 11, 15, 10], [10, 11, 12, 13, 14, 15, 16]),
    'heapify_max': ([16, 14, 12, 13, 11, 15, 10], [10, 11, 12, 13, 14, 15, 16]),
    'heappushpop': ([10, 11, 12, 13, 14, 15, 16], [8, 11, 12, 13, 14, 15, 16]),
    'heappushpop_max': ([10, 11, 12, 13, 14, 15, 16], [8, 11, 12, 13, 14, 15, 16]),
}
action = 'same'
for name in names:
    for answer in [False, True]:
        h = [Item(i) for i in range(7)]
        fired = False
        result = getattr(q, name)(h, Item(8)) if name.startswith('heappush') or name.startswith('heapreplace') else getattr(q, name)(h)
        assert [v.n for v in h] == same[name][answer], (name, answer)
        if name.startswith('heappushpop'):
            assert result.n == (10 if answer else 8)
");
}

#[test]
fn pushpop_accepts_nonempty_size_changes_in_its_initial_comparison() {
    run(r"
import _heapq as q
fired = False
class Item:
    def __init__(self, n): self.n = n
    def __lt__(self, other):
        global fired
        if not fired:
            fired = True
            if action == 'append': h.append(Item(99))
            elif action == 'shrink': h[:] = [Item(12)]
            elif action == 'replace': h[0] = Item(12)
        return answer
for name in ['heappushpop', 'heappushpop_max']:
    for action in ['append', 'shrink', 'replace']:
        for answer in [False, True]:
            h = [Item(0), Item(1), Item(2)]
            fired = False
            value = Item(8)
            result = getattr(q, name)(h, value)
            expected = ([8, 1, 2, 99] if answer else [0, 1, 2, 99]) if action == 'append' else (([8] if answer else [12]) if action == 'shrink' else ([8, 1, 2] if answer else [12, 1, 2]))
            assert [x.n for x in h] == expected, (name, action, answer)
            assert result.n == ((0 if action == 'append' else 12) if answer else 8)
            if not answer:
                assert result is value
");
}

#[test]
fn truth_conversion_reflection_reentrancy_and_transient_resize() {
    run(r"
import _heapq as q
import gc
class Truth:
    def __bool__(self):
        h.clear()
        gc.collect()
        if broken: raise ArithmeticError('truth failed')
        return False
class Item:
    def __lt__(self, other): return Truth()
for maximum in [False, True]:
    for broken in [False, True]:
        h = [Item()]
        try:
            getattr(q, 'heappush_max' if maximum else 'heappush')(h, Item())
        except Exception as exc:
            assert type(exc) is (ArithmeticError if broken else RuntimeError)
            assert str(exc) == ('truth failed' if broken else 'list changed size during iteration')
        else:
            raise AssertionError('truth conversion must precede size check')
# Failure in the initial pushpop truth conversion also wins over size mutation.
for name in ['heappushpop', 'heappushpop_max']:
    for broken in [False, True]:
        h = [Item()]
        value = Item()
        try:
            result = getattr(q, name)(h, value)
        except ArithmeticError as exc:
            assert broken and str(exc) == 'truth failed'
        else:
            assert not broken and result is value
        assert h == []
# A resize that restores the length is allowed, even if it reallocates storage.
seen = []
class Reallocating:
    def __init__(self, n): self.n = n
    def __lt__(self, other):
        h.extend(range(100))
        del h[-100:]
        gc.collect()
        seen.append((self.n, other.n))
        return self.n < other.n
h = [Reallocating(4)]
q.heappush(h, Reallocating(2))
assert [x.n for x in h] == [2, 4] and seen == [(2, 4)]
# Rich comparison dispatch, including a strict-subclass reflected method.
seen = []
class Base:
    def __lt__(self, other):
        seen.append('base-lt')
        return NotImplemented
class Sub(Base):
    def __gt__(self, other):
        seen.append('sub-gt')
        return True
h = [Base()]
b = Sub()
assert q.heappushpop(h, b) is not b and h[0] is b
assert seen == ['sub-gt']
# A callback may recursively modify the same heap without a size change.
seen = []
class Nested:
    def __init__(self, n): self.n = n
    def __lt__(self, other):
        if not seen:
            seen.append(True)
            q.heapreplace(h, Nested(10))
        return self.n < other.n
h = [Nested(3)]
q.heappush(h, Nested(1))
assert [x.n for x in h] == [10, 1]
");
}

#[test]
fn unchanged_python_heapq_imports_and_corpus_equivalents() {
    run(r"
import _heapq as native
import heapq as q
import sys
assert sys.modules['_heapq'] is native
for name in ['heapify', 'heapify_max', 'heappop', 'heappop_max', 'heappush', 'heappush_max', 'heappushpop', 'heappushpop_max', 'heapreplace', 'heapreplace_max']:
    assert getattr(q, name) is getattr(native, name)
for name in ['heappop_max', 'heapreplace_max', 'heappush_max', 'heappushpop_max', 'heapify_max']:
    assert getattr(q, '_' + name) is getattr(native, name)
    assert not hasattr(native, '_' + name)
assert q.merge.__module__ == 'heapq'
assert q.nlargest.__module__ == 'heapq' and q.nsmallest.__module__ == 'heapq'
assert callable(q._siftup) and callable(q._siftdown) and callable(q._siftup_max) and callable(q._siftdown_max)
h = [3, 1, 2, 1, -1]
q.heapify(h)
assert [q.heappop(h) for _ in range(5)] == [-1, 1, 1, 2, 3]
h = []
for n in [2, 0, 2, -3, 2 ** 70]: q.heappush(h, n)
assert [q.heappop(h) for _ in range(len(h))] == [-3, 0, 2, 2, 2 ** 70]
h = [2, 4, 3]
assert q.heapreplace(h, 1) == 2 and sorted(h) == [1, 3, 4]
h = [2, 4, 3]
assert q.heappushpop(h, 1) == 1 and sorted(h) == [2, 3, 4]
assert q.heappushpop(h, 2) == 2 and sorted(h) == [2, 3, 4]
assert q.heappushpop(h, 8) == 2 and sorted(h) == [3, 4, 8]
h = [1, 4, 2, 4]
q.heapify_max(h)
q.heappush_max(h, 3)
assert q.heappushpop_max(h, 9) == 9 and sorted(h) == [1, 2, 3, 4, 4]
assert q.heapreplace_max(h, 0) == 4 and sorted(h) == [0, 1, 2, 3, 4]
assert [q.heappop_max(h) for _ in range(len(h))] == [4, 3, 2, 1, 0]
for n, small, large in [(-1, [], []), (0, [], []), (1, [1], [3]), (3, [1, 2, 3], [3, 3, 2]), (9, [1, 2, 3, 3], [3, 3, 2, 1])]:
    assert q.nsmallest(n, [3, 1, 3, 2]) == small
    assert q.nlargest(n, [3, 1, 3, 2]) == large
    assert q.nsmallest(n, iter([3, 1, 3, 2])) == small
    assert q.nlargest(n, iter([3, 1, 3, 2])) == large
assert q.nlargest(2, []) == [] and q.nsmallest(2, []) == []
data = ['aa', 'b', 'cc', 'd', 'eee']
assert q.nlargest(3, data, key=len) == ['eee', 'aa', 'cc']
assert q.nsmallest(3, data, key=len) == ['b', 'd', 'aa']
assert list(q.merge(['a', 'cc'], ['b', 'dd'], key=len)) == ['a', 'b', 'cc', 'dd']
assert list(q.merge([5, 3, 1], [4, 3, 0], reverse=True)) == [5, 4, 3, 3, 1, 0]
assert list(q.merge([], [2], [])) == [2]
assert list(q.merge()) == []
assert list(q.merge(['aaa', 'b'], ['cc', 'd'], key=len, reverse=True)) == ['aaa', 'cc', 'b', 'd']
pulls = []
def source():
    pulls.append(1)
    yield 1
    pulls.append(3)
    yield 3
it = q.merge(source(), [2, 4])
assert pulls == []
assert next(it) == 1 and pulls == [1]
assert list(it) == [2, 3, 4] and pulls == [1, 3]
");
}

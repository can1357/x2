//! Collector controls and diagnostics, with explicit tracing-heap deviations.
//!
//! Focused fixtures use one Match interpreter each. Stress starts after builtin
//! bootstrap. No stdlib imports or driver matrix; the automatic workload
//! retains only sixteen small lists.

mod support;

use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<gc test>");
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

fn check(source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm.rt.heap_mut().set_verify(true);
    vm.rt.heap_mut().set_stress(gc::Stress::On);
    run(vm, source);
}

const CONTROLS: &str = r#"
import gc
assert gc.isenabled()
gc.disable()
assert not gc.isenabled()
assert isinstance(gc.collect(), int)
gc.enable()
assert gc.isenabled()
old = gc.get_threshold()
assert len(old) == 3
gc.set_threshold(123, 7, 8)
assert gc.get_threshold() == (123, 7, 8)
gc.set_threshold(0)
assert gc.get_threshold() == (0, 7, 8)
gc.set_threshold(*old)
assert len(gc.get_count()) == 3
stats = gc.get_stats()
assert len(stats) == 3
for entry in stats:
    assert list(entry) == ['collections', 'collected', 'uncollectable', 'candidates', 'duration']
    assert all(isinstance(entry[key], int) and entry[key] >= 0 for key in ['collections', 'collected', 'uncollectable', 'candidates'])
    assert type(entry['duration']) is float and entry['duration'] >= 0.0
assert isinstance(gc.garbage, list)
assert isinstance(gc.callbacks, list)
assert gc.DEBUG_STATS == 1
assert gc.DEBUG_COLLECTABLE == 2
assert gc.DEBUG_UNCOLLECTABLE == 4
assert gc.DEBUG_SAVEALL == 32
assert gc.DEBUG_LEAK == 38
assert gc.get_debug() == 0
for action, message in [
    (lambda: gc.collect(-1), 'invalid generation'),
    (lambda: gc.collect(3), 'invalid generation'),
    (lambda: gc.get_objects(3), 'generation parameter must be less than the number of available generations (3)'),
    (lambda: gc.get_objects(-2), 'generation parameter cannot be negative'),
    (lambda: gc.get_objects(1.5), "argument should be integer or None, not 'float'"),
    (lambda: gc.set_threshold(), 'gc.set_threshold requires 1 to 3 arguments'),
]:
    try:
        action()
    except (TypeError, ValueError) as error:
        assert str(error) == message
    else:
        raise AssertionError('expected argument failure')
"#;

const CALLBACKS: &str = r"
import gc
# Suppress automatic collections while testing one explicit notification pair.
gc.disable()
events = []
def callback(phase, info):
    events.append((phase, info.copy()))
gc.callbacks.append(callback)
gc.collect(generation=0)
gc.callbacks.remove(callback)
assert [event[0] for event in events] == ['start', 'stop']
for phase, info in events:
    assert list(info) == ['generation', 'collected', 'uncollectable', 'candidates', 'duration']
    assert info['generation'] == 0
    assert info['uncollectable'] == 0
    assert info['collected'] >= 0
    assert isinstance(info['candidates'], int) and type(info['duration']) is float
assert events[0][1]['collected'] == 0
assert events[0][1]['candidates'] == 0 and events[0][1]['duration'] == 0.0
assert events[1][1]['candidates'] >= events[1][1]['collected']
events.clear()
class Generation(int):
    pass
gc.callbacks.append(callback)
gc.collect(generation=Generation(2))
gc.callbacks.remove(callback)
assert [event[0] for event in events] == ['start', 'stop'], 'heap generation argument remains rooted'
assert all(event[1]['generation'] == 2 for event in events), 'rooted full-collection callback info'
gc.enable()
";

const AUTOMATIC_CALLBACKS: &str = r"
import gc
gc.disable()
# An existing incremental major can spend the entire short workload marking.
# Start from a completed cycle; only completed minors/majors notify callbacks.
gc.collect(2)
old_threshold = gc.get_threshold()
gc.set_threshold(5, 10, 10)
events = []
def callback(phase, info):
    assert gc.collect() == 0, 'automatic callback: recursive explicit collect is suppressed'
    events.append((phase, info['generation'], info['collected']))
gc.callbacks.append(callback)
before = gc.get_stats()
gc.enable()
retained = []
for index in range(16):
    retained.append([index])
gc.disable()
after = gc.get_stats()
gc.callbacks.remove(callback)
completed = {0: after[0]['collections'] - before[0]['collections'], 2: after[2]['collections'] - before[2]['collections']}
freed = {0: after[0]['collected'] - before[0]['collected'], 2: after[2]['collected'] - before[2]['collected']}
assert completed[0] + completed[2] > 0, ('automatic callback: workload completed a collection', completed)
assert events, ('automatic callback: completed collections were delivered at a safe point', completed)
assert len(events) % 2 == 0, ('automatic callback: complete notification pairs', events)
for index in range(0, len(events), 2):
    assert events[index][0] == 'start', ('automatic callback: start before stop', events[index])
    assert events[index + 1][0] == 'stop', ('automatic callback: stop after start', events[index + 1])
    generation = events[index][1]
    assert generation in (0, 2), ('automatic callback: only minor or completed major generations', events[index])
    assert events[index + 1][1] == generation, ('automatic callback: pair generation agrees', events[index:index + 2])
    assert completed[generation] > 0, ('automatic callback: matching collection completed', generation, completed)
    assert events[index][2] == 0, ('automatic callback: start collected count is zero', events[index])
    assert events[index + 1][2] >= 0, ('automatic callback: stop collected count is nonnegative', events[index + 1])
for generation in (0, 2):
    delivered = sum(event[2] for event in events if event[0] == 'stop' and event[1] == generation)
    assert delivered <= freed[generation], ('automatic callback: collected count comes from matching generation', generation, delivered, freed)
gc.set_threshold(*old_threshold)
gc.enable()
";

const DIAGNOSTICS: &str = r"
import gc
class Target: pass
x = Target()
assert gc.is_tracked(x)
assert gc.is_tracked([])
assert gc.is_tracked({})
assert not gc.is_tracked(1)
assert not gc.is_tracked('text')
assert not gc.is_tracked(())
assert not gc.is_finalized(x)
assert gc.get_referents([1, 2, 3]) == [3, 2, 1]
assert gc.get_referents((1, 2, 3)) == [3, 2, 1]
assert gc.get_referents({'a': 1, 'b': 2}) == [1, 2]
assert gc.get_referents({1: 2, 3: 4}) == [2, 1, 4, 3]
owner = [x]
assert any(value is owner for value in gc.get_referrers(x))
assert any(value is x for value in gc.get_objects())
assert any(value is owner for value in gc.get_referrers(x, 1))
assert gc.get_referents() == []
gc.freeze()
assert gc.get_freeze_count() > 0
assert not any(value is x for value in gc.get_objects())
gc.unfreeze()
assert gc.get_freeze_count() == 0
assert any(value is x for value in gc.get_objects())
";

const TRACING_DEVIATIONS: &str = r"
import gc
gc.disable()
gc.collect(2)
assert gc.get_objects(1) == [], 'no middle generation'
assert gc.get_count()[1:] == (0, 0), 'major resets minor count'
before = gc.get_stats()
gc.collect(0)
after = gc.get_stats()
assert after[0]['collections'] == before[0]['collections'] + 1, 'young collection statistics'
assert after[2]['collections'] == before[2]['collections'], 'young collection does not collect old'
assert gc.get_count()[1:] == (1, 0), 'minor count since major'
assert after[1] == {'collections': 0, 'collected': 0, 'uncollectable': 0, 'candidates': 0, 'duration': 0.0}, 'reserved middle generation stats'
assert after[0]['candidates'] >= before[0]['candidates'] and after[0]['duration'] >= before[0]['duration']
gc.collect(1)
assert gc.get_stats()[2]['collections'] == after[2]['collections'] + 1, 'generation one requests major'
assert gc.get_count()[1:] == (0, 0), 'explicit major resets minor count'
gc.enable()
for flags in [gc.DEBUG_COLLECTABLE, gc.DEBUG_UNCOLLECTABLE, gc.DEBUG_SAVEALL, gc.DEBUG_LEAK]:
    gc.set_debug(flags)
    assert gc.get_debug() == flags
gc.set_debug(0)
assert gc.get_debug() == 0
";

const FINALIZATION: &str = r"
import gc
import _weakref as w
gc.disable()
events = []
resurrected = []
class Target:
    def __del__(self):
        events.append(('del', gc.is_finalized(self)))
        resurrected.append(self)
def create():
    target = Target()
    target.cycle = target
    first = w.ref(target, lambda reference: events.append(('first', reference())))
    second = w.ref(target, lambda reference: events.append(('second', reference())))
    return first, second
first, second = create()
gc.collect(2)
assert events == [('second', None), ('first', None), ('del', True)], ('weak callbacks precede finalizer', events)
assert first() is None and second() is None, 'resurrection does not revive cleared references'
assert len(resurrected) == 1, 'finalizer resurrects its instance once'
assert gc.is_finalized(resurrected[0]), 'resurrected instance stays finalized'
resurrected.clear()
gc.collect(2)
assert len(events) == 3, 'finalizer is not repeated after second death'
class Plain: pass
def create_old():
    target = Plain()
    target.cycle = target
    reference = w.ref(target)
    gc.collect(0)
    return reference
old_reference = create_old()
gc.collect(0)
assert old_reference() is not None, 'minor leaves unreachable old referent alone'
gc.collect(2)
assert old_reference() is None, 'major clears unreachable old referent'
saved_references = []
class RevivingRef(w.ref):
    def __del__(self):
        saved_references.append(self)
def create_discarded_reference():
    target = Plain()
    target.cycle = target
    reference = RevivingRef(target)
    reference.cycle = reference
create_discarded_reference()
gc.collect(2)
assert len(saved_references) == 1, 'weakref subclass finalizer runs once'
assert saved_references[0]() is None, 'dead weakref resurrects with a cleared target'
saved_references.clear()
gc.collect(2)
assert not saved_references, 'resurrected weakref is not finalized twice'
gc.enable()
";

#[test]
fn collector_controls_and_errors_match_cpython() {
    check(CONTROLS);
}

#[test]
fn importing_gc_and_restoring_its_defaults_leave_byte_pacing_in_charge() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(
        vm,
        "import gc\ngc.saved_threshold = gc.get_threshold()\ngc.disable()\n",
    );
    assert_eq!(vm.rt.heap().allocation_threshold(), usize::MAX);

    for (call, limit) in [
        ("gc.set_threshold(1999)", 1999),
        ("gc.set_threshold(1)", 1),
        ("gc.set_threshold(*gc.saved_threshold)", usize::MAX),
        ("gc.set_threshold(2001)", usize::MAX),
    ] {
        run(vm, &format!("import gc\n{call}\n"));
        assert_eq!(vm.rt.heap().allocation_threshold(), limit, "{call}");
    }
}

#[test]
fn explicit_collection_notifies_callbacks_with_info() {
    check(CALLBACKS);
}

#[test]
fn automatic_collection_callbacks_are_deferred_and_non_reentrant() {
    check(AUTOMATIC_CALLBACKS);
}

#[test]
fn coalesced_completed_collections_report_separate_exact_generation_totals() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(
        vm,
        r"
import gc
gc.disable()
gc.collect(2)
gc._batch_events = []
def record(phase, info):
    gc._batch_events.append((phase, info['generation'], info['collected']))
gc.callbacks.append(record)
",
    );
    let before = vm.rt.heap().stats();
    // No Python poll between these completed collections: the pending snapshot
    // coalesces two minors and one major into exactly two per-kind batches.
    vm.rt.heap_mut().collect_young();
    vm.rt.heap_mut().collect_young();
    vm.rt.heap_mut().collect();
    let after = vm.rt.heap().stats();
    vm.service_poll()
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let source = format!(
        "import gc\nassert gc._batch_events == [('start', 0, 0), ('stop', 0, {}), ('start', 2, 0), ('stop', 2, {})], ('coalesced per-generation callback totals', gc._batch_events)\ngc.callbacks.clear()\ndel gc._batch_events\n",
        after.minor_objects_collected - before.minor_objects_collected,
        after.major_objects_collected - before.major_objects_collected,
    );
    run(vm, &source);
}

#[test]
fn collector_diagnostics_include_immediates_and_frozen_roots() {
    check(DIAGNOSTICS);
}

#[test]
fn generational_statistics_and_unavailable_diagnostics_are_explicit() {
    check(TRACING_DEVIATIONS);
}

#[test]
fn collector_queues_preserve_weakref_finalizer_order_and_resurrection() {
    check(FINALIZATION);
}

const CLASS_LIFETIMES: &str = r#"
import gc
import weakref
class Base:
    pass
class Meta(type):
    pass
def make(kind, index):
    if kind == 0:
        return type(f"Plain{index}", (Base,), {})
    if kind == 1:
        class WithInstance(Base):
            def __init__(self):
                self.value = index
        WithInstance().value
        return WithInstance
    if kind == 2:
        return Meta(f"Made{index}", (Base,), {"x": index})
    if kind == 3:
        class Slotted(Base):
            __slots__ = ("a", "b")
        Slotted().a = index
        return Slotted
    if kind == 4:
        class WithProperty(Base):
            @property
            def value(self):
                return index
        return WithProperty
    class WithClosure(Base):
        def get(self):
            return index + len(__class__.__name__)
    WithClosure().get()
    return WithClosure
refs = weakref.WeakSet()
# Frames are popped before collecting: stale registers of a running frame are roots.
def build():
    for index in range(1000):
        refs.add(make(index % 6, index))
build()
gc.collect()
assert len(refs) == 0, ('dropped classes stay alive', len(refs))
assert Base.__subclasses__() == [], Base.__subclasses__()
def keep_one():
    kept = make(1, 1)
    assert Base.__subclasses__() == [kept]
keep_one()
gc.collect()
assert Base.__subclasses__() == []
class A:
    pass
class B:
    pass
class C(A):
    pass
C.__bases__ = (B,)
assert A.__subclasses__() == [] and B.__subclasses__() == [C]
# A cycle-free heap reports nothing; cyclic garbage is counted.
gc.collect()
assert [gc.collect() for _ in range(3)] == [0, 0, 0]
def cycle():
    first = []
    second = [first]
    first.append(second)
cycle()
n = gc.collect()
assert n == 2, n
# Dead temporaries left in registers are no roots: a returned frame's locals, a cycle built
# and deleted at module level, a collect() whose result goes into a call's arguments.
a = []
b = [a]
a.append(b)
del a, b
assert gc.collect() == 2
counts = []
cycle()
counts.append(gc.collect())
assert counts == [2], counts
# A frame suspended in a call (here `__exit__`) does not root the finished callee's locals.
# Fixed-arity `__exit__` only: with `__exit__(self, *exc)` the native varargs path can leave
# a stale native-stack copy of the dead list, which the conservative scan keeps alive for
# one more collection (docs/contracts/gc.md, "Stale native words may retain dead objects").
def make_cycle():
    a = []
    a.append(a)
    return a
class Check:
    def __enter__(self):
        return self
    def __exit__(self, kind, value, traceback):
        counts.append(gc.collect())
def with_exit():
    with Check():
        make_cycle()
counts.clear()
with Check():
    make_cycle()
counts.append(gc.collect())
with_exit()
counts.append(gc.collect())
assert counts == [1, 0, 1, 0], counts
# DEBUG_SAVEALL (numpy's assert_no_gc_cycles): the counted cycle goes to gc.garbage alive.
gc.disable()
gc.set_debug(gc.DEBUG_SAVEALL)
n = gc.collect()
assert n == 0 and gc.garbage == [], (n, gc.garbage)
class Node:
    pass
def node_cycle():
    node = Node()
    node.me = node
    node.payload = "kept"
node_cycle()
n = gc.collect()
saved = gc.garbage[:]
del gc.garbage[:]
gc.set_debug(0)
gc.enable()
assert n == 1, n
assert len(saved) == 1 and type(saved[0]) is Node and saved[0].me is saved[0], saved
assert saved[0].payload == "kept"
del saved
n = gc.collect()
assert n == 1 and gc.garbage == [], (n, gc.garbage)
"#;

#[test]
fn dropped_classes_are_collected_and_collect_counts_cyclic_garbage() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(vm, CLASS_LIFETIMES);
}

const FINALIZER_WARNINGS: &str = r"
import gc
import _io
gc.collect()
def leak():
    _io.open('/dev/null', 'rb')
leak()
name = None
seen = []
# The unclosed file's ResourceWarning is issued by a finalizer the collection runs in the
# middle of this iteration: it must not add __warningregistry__ to these globals.
for name in globals():
    seen.append(name)
    gc.collect()
assert 'leak' in seen
def leak_in_function():
    _io.open('/dev/null', 'rb')
def iterate():
    namespace = globals()
    key = None
    for key in namespace:
        gc.collect()
    return key
leak_in_function()
iterate()
# The same for a coroutine that was never awaited, finalized by the collection in the middle
# of the iteration: its RuntimeWarning must not add __warningregistry__ either.
async def never():
    pass
class Holder:
    def __init__(self):
        self.me = self
        self.coroutine = never()
def abandon():
    Holder()
abandon()
seen = []
for name in globals():
    seen.append(name)
    gc.collect()
assert 'abandon' in seen
assert '__warningregistry__' not in globals()
";

#[test]
fn finalizer_warnings_do_not_write_the_interrupted_frames_globals() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(vm, FINALIZER_WARNINGS);
}

/// Abandoned and cyclic generators, coroutines and async generators: CPython's counts.
///
/// A suspended or created generator's finalizer (`close()`) clears its frame before the
/// cycle count, so no cycle through a generator's frame counts; a never-started coroutine's
/// finalizer only warns, so its cycle does (ADR 0074, `gc::Tracer::borrowed`).
const GENERATOR_CYCLES: &str = r#"
import gc
import pathlib
import types
def plain():
    yield 1
    yield 2
def guarded():
    try:
        yield 1
        yield 2
    except IndexError:
        return
async def co(x):
    await types.coroutine(lambda: (yield))()
async def agen(x):
    yield x
def abandon_plain():
    for v in plain():
        break
def abandon_guarded():
    for v in guarded():
        break
def abandon_genexpr():
    for v in (i for i in range(5)):
        break
def abandon_parents():
    for x in pathlib.PurePosixPath('/a/b/c').parents:
        break
def take_gi_frame():
    it = guarded()
    next(it)
    f = it.gi_frame
def abandon_coroutine():
    c = co(None)
    c.send(None)
def abandon_asyncgen():
    a = agen(None)
    try:
        a.asend(None).send(None)
    except StopIteration:
        pass
def holds_itself():
    def g():
        me = yield
        yield 1
    it = g()
    next(it)
    it.send(it)
def holds_itself_in_a_list():
    box = []
    it = guarded()
    next(it)
    box.append(it)
def list_cycle_local():
    def g():
        x = []
        x.append(x)
        yield 1
    it = g()
    next(it)
def cycle_holds_generator():
    a = []
    a.append(a)
    it = plain()
    next(it)
    a.append(it)
def unstarted_coroutine_cycle():
    box = []
    c = co(box)
    box.append(c)
counts = []
gc.collect()
for case in [abandon_plain, abandon_guarded, abandon_genexpr, abandon_parents, take_gi_frame,
             abandon_coroutine, abandon_asyncgen, holds_itself, holds_itself_in_a_list,
             list_cycle_local, cycle_holds_generator]:
    case()
    counts.append(gc.collect())
assert counts == [0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2], counts
# A never-started coroutine's finalizer only warns ("never awaited"): its cycle counts.
import warnings
with warnings.catch_warnings():
    warnings.simplefilter("ignore")
    unstarted_coroutine_cycle()
    assert gc.collect() == 2
"#;

#[test]
fn abandoned_generators_are_not_cyclic_garbage() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(vm, GENERATOR_CYCLES);
}

const DEAD_CALL_RESULTS: &str = r#"
import gc
import _weakref
import sys
# A call's result register holds the value it had before the call until the call returns.
# For a `NO_SELF` method call (a function reached as a module or instance attribute) that
# register lies below the callee's frame, and the collector must not report its old value.
module = type(sys)("helpers")
def collect():
    gc.collect()
module.collect = collect
class Holder:
    pass
holder = Holder()
holder.collect = collect
class Node:
    pass
# `node.link.back = node` leaves `node.link` in a temporary that the next call's result
# register reuses: until that call returns, the register still holds it.
def through_module():
    node = Node()
    node.link = Node()
    node.link.back = node
    ref = _weakref.ref(node)
    del node
    module.collect()
    return ref() is None
def through_instance():
    node = Node()
    node.link = Node()
    node.link.back = node
    ref = _weakref.ref(node)
    del node
    holder.collect()
    return ref() is None
def plain():
    node = Node()
    node.link = Node()
    node.link.back = node
    ref = _weakref.ref(node)
    del node
    collect()
    return ref() is None
assert through_module(), "module attribute call"
assert through_instance(), "instance attribute call"
assert plain(), "plain call"
"#;

#[test]
fn a_running_method_calls_old_result_register_keeps_nothing_alive() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(vm, DEAD_CALL_RESULTS);
}

const DEAD_CALL_HEADERS: &str = r#"
import gc
import _weakref
import sys
# A call to a native function leaves its window's `INFO` header word unwritten: it still
# holds whatever an earlier callee left there (here `__init__`'s local `x`, from the class
# call's frame at the same height), and the collector must not report it.
class Node:
    def __init__(self):
        x = self
def collect():
    gc.collect()
module = type(sys)("helpers")
module.collect = collect
def plain(cls):
    node = cls()
    ref = _weakref.ref(node)
    del node
    collect()
    return ref() is None
def through_module(cls):
    node = cls()
    ref = _weakref.ref(node)
    del node
    module.collect()
    return ref() is None
# Repeated so that the class calls and method loads run quickened as well.
for _ in range(4):
    assert plain(Node), "plain call"
    assert through_module(Node), "module attribute call"
"#;

#[test]
fn a_native_calls_unwritten_header_word_keeps_nothing_alive() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(vm, DEAD_CALL_HEADERS);
}

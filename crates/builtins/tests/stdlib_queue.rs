//! `_queue` against `CPython` 3.15.2: `SimpleQueue`, `Empty` and the stdlib `queue`.
//!
//! By-design budget: two Match-driver interpreters. The edge-case program checks
//! construction (including subclasses), argument binding, timeout conversion and its
//! errors, short timed waits, FIFO order across head compaction, generic aliases and
//! weak references; one native-only program (no stdlib imports) runs under GC stress.
//! x2 has no second mutator thread, so blocking waits are covered by timeouts only.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(gc_stress: bool, source: &str) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, gc_stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_queue", builtins::stdlib::queue::init);
    run(vm, source);
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<queue test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn simple_queue_matches_cpython() {
    execute(false, CHECKS);
}

#[test]
fn queued_items_survive_gc_stress() {
    execute(true, STRESS);
}

/// The drained storage is reused and the no-keyword `put`/`get` calls skip binding; order,
/// emptiness and the bound forms stay as before.
#[test]
fn drained_queue_reuses_storage_in_fifo_order() {
    execute(
        false,
        r#"
import _queue
q = _queue.SimpleQueue()
for i in range(1000):
    q.put(i); assert q.get() == i and q.empty()
for i in range(200): q.put(i)
assert [q.get() for _ in range(150)] == list(range(150)) and q.qsize() == 50
for i in range(200, 300): q.put(item=i)
assert [q.get(block=False) for _ in range(150)] == list(range(150, 300)) and q.empty()
try: q.get(False)
except _queue.Empty: pass
else: raise AssertionError
try: q.put()
except TypeError as e: assert str(e).endswith("put() missing required argument 'item' (pos 1)"), e
else: raise AssertionError
try: q.get(1, 2, 3)
except TypeError as e: assert str(e).endswith('get() takes at most 2 arguments (3 given)'), e
else: raise AssertionError
"#,
    );
}

const CHECKS: &str = r#"
import _queue, queue, weakref
Q = _queue.SimpleQueue
class S(Q): pass
class T(Q):
    def __init__(self, *args, **kwargs):
        self.args = args
q = Q()
def drain(q):
    out = []
    while not q.empty():
        out.append(q.get_nowait())
    return out
def fill(n):
    q = Q()
    for i in range(n):
        q.put(i)
    taken = [q.get() for _ in range(n // 2)]
    for i in range(n, n + 10):
        q.put_nowait(i)
    return taken[-1], q.qsize(), drain(q)[:3], q.qsize()
def check(source, expected):
    try:
        actual = repr(eval(source))
    except BaseException as e:
        actual = type(e).__name__ + ': ' + str(e)
    assert actual == expected, (source, actual, expected)
check('Q(1)', 'TypeError: SimpleQueue() takes no positional arguments')
check('Q(a=1)', 'TypeError: SimpleQueue() takes no keyword arguments')
check('S(1)', 'TypeError: SimpleQueue() takes no positional arguments')
check('T(1, k=2).args', '(1,)')
check('S().qsize()', '0')
check('q.get(timeout=-1)', "ValueError: 'timeout' must be a non-negative number")
check("q.get(timeout='x')", 'TypeError: must be real number, not str')
check("q.get(timeout=float('nan'))", 'ValueError: Invalid value NaN (not a number)')
check('q.get(timeout=1e300)', 'OverflowError: timestamp out of range for C PyTime_t')
check('q.get(timeout=2**70)', 'OverflowError: timestamp out of range for C PyTime_t')
check('q.get(False)', 'Empty: ')
check('q.get(block=0, timeout=-1)', 'Empty: ')
check('q.get_nowait()', 'Empty: ')
check('q.get(timeout=0)', 'Empty: ')
check('q.get(timeout=0.02)', 'Empty: ')
check('q.get(1, 2, 3)', 'TypeError: get() takes at most 2 arguments (3 given)')
check('q.get(foo=1)', "TypeError: get() got an unexpected keyword argument 'foo'")
check('q.get(block=1, timeout=0.001, x=2)', 'TypeError: get() takes at most 2 keyword arguments (3 given)')
check('q.put()', "TypeError: put() missing required argument 'item' (pos 1)")
check('q.put(1, 2, 3, 4)', 'TypeError: put() takes at most 3 arguments (4 given)')
check("q.put(1, block=0, timeout='x')", 'None')
check('q.put_nowait()', "TypeError: put_nowait() missing required argument 'item' (pos 1)")
check('q.put_nowait(item=5)', 'None')
check('q.put(item=6, block=False)', 'None')
check('(q.qsize(), q.empty(), q.get(), q.get(block=True), q.empty())', '(3, False, 1, 5, False)')
check('q.get()', '6')
check('fill(10)', '(4, 15, [5, 6, 7], 0)')
check('fill(300)', '(149, 160, [150, 151, 152], 0)')
check('Q[int]', '_queue.SimpleQueue[int]')
check('weakref.ref(q)() is q', 'True')
check('_queue.Empty.__mro__', "(<class '_queue.Empty'>, <class 'Exception'>, <class 'BaseException'>, <class 'object'>)")
check('_queue.Empty.__doc__', "'Exception raised by Queue.get(block=0)/get_nowait().'")
check('_queue.Empty.__module__', "'_queue'")
check('_queue.__doc__', "'C implementation of the Python queue module.\\nThis module is an implementation detail, please do not use it directly.'")
check("sorted(k for k in dir(_queue) if not k.startswith('__'))", "['Empty', 'SimpleQueue']")
check('Q.__doc__', "'Simple, unbounded, reentrant FIFO queue.'")
check('sorted(Q.__dict__)', "['__class_getitem__', '__doc__', '__module__', '__new__', '__sizeof__', 'empty', 'get', 'get_nowait', 'put', 'put_nowait', 'qsize']")
sized = Q()
sizes = [sized.__sizeof__()]
for i in range(100):
    sized.put(i)
sizes.append(sized.__sizeof__())
for i in range(95):
    sized.get()
sizes.append(sized.__sizeof__())
assert sizes == [136, 1096, 200], sizes
check('Q.get.__text_signature__', "'($self, /, block=True, timeout=None)'")
check('Q.put.__text_signature__', "'($self, /, item, block=True, timeout=None)'")
check('queue.SimpleQueue is Q', 'True')
check('queue.Empty is _queue.Empty', 'True')
check('issubclass(queue.Empty, Exception)', 'True')
"#;

const STRESS: &str = r"
import _queue
q = _queue.SimpleQueue()
for i in range(200):
    q.put([i, object()])
taken = [q.get_nowait()[0] for _ in range(150)]
for i in range(200, 220):
    q.put_nowait([i])
rest = []
while not q.empty():
    rest.append(q.get(block=False)[0])
assert taken == list(range(150)) and rest == list(range(150, 220)), rest
assert q.qsize() == 0
";

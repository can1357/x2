//! The `threading` and `queue` ports (roadmap 3.14, ADR 0217) against their upstream source:
//! each script runs once with the ports and once with `-X native_stdlib=off`, and the two
//! outputs must match byte for byte. The scripts exercise what the port rules protect:
//! results and error messages, the order of calls into overridden methods, patched module
//! globals, subclasses and mixins, reprs, signatures, the module namespace, and threads
//! waiting on each other.

mod support;

use std::process::Command;

/// Runs `script` with `args` before it; returns stdout of a successful run.
fn run(script: &str, args: &[&str]) -> String {
    let directory = std::env::temp_dir().join(format!("x2-threading-port-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("scratch directory");
    let path = directory.join(format!("script-{:x}.py", fnv(script)));
    std::fs::write(&path, script).expect("write script");
    let output = Command::new(support::x2())
        .args(args)
        .arg(&path)
        .env_remove("X2_NATIVE_STDLIB")
        .env_remove("X2_STDLIB")
        .env_remove("PYTHONPATH")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A file name for the script (FNV-1a), so the two runs share the same source file.
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Asserts that `script` prints the same with the ports as with the source, and that the
/// ported run really used the ports.
fn same_as_source(script: &str) {
    let ported = run(script, &[]);
    let source = run(script, &["-X", "native_stdlib=off"]);
    assert_eq!(ported, source);
    let probe = "import threading, queue\n\
                 print(type(threading.Event.set).__name__, type(queue.Queue.put).__name__)\n";
    assert_eq!(run(probe, &[]), "method_descriptor method_descriptor\n");
    assert_eq!(run(probe, &["-X", "native_stdlib=off"]), "function function\n");
}

/// Replaces `0x...` addresses, which differ between runs.
const ADDRESSES: &str = r#"
import re
def show(*values):
    print(*(re.sub(r'0x[0-9a-f]+', '0x?', str(value)) for value in values))
"#;

#[test]
fn module_surface_matches_the_source() {
    same_as_source(&format!(
        "{ADDRESSES}{}",
        r#"
import inspect, threading, queue
for module in (threading, queue):
    show([name for name in vars(module) if (not name.startswith('__') or name == '__all__') and name != 'types'])
    show(module.__all__, module.__doc__)
for cls in (threading.Condition, threading.Semaphore, threading.BoundedSemaphore,
            threading.Event, queue.Queue, queue.PriorityQueue, queue.LifoQueue):
    show(cls.__module__, cls.__qualname__, cls.__mro__, cls.__doc__)
    show(cls.__firstlineno__, cls.__static_attributes__)
    show([name for name in cls.__dict__ if name not in ('__dict__', '__weakref__')])
    for name, member in cls.__dict__.items():
        if callable(member) and not isinstance(member, type):
            show(name, member.__doc__)
            try:
                show(inspect.signature(getattr(cls(*([1] if cls is threading.Semaphore else [])), name)))
            except (TypeError, ValueError) as error:
                show('signature', type(error).__name__)
show(threading.Semaphore.__enter__ is threading.Semaphore.acquire)
show(queue.Queue[int], queue.Queue.__class_getitem__)
show(threading.Lock, threading.RLock, threading.ThreadError, threading.TIMEOUT_MAX)
"#
    ));
}

#[test]
fn primitives_behave_as_the_source() {
    same_as_source(&format!(
        "{ADDRESSES}{}",
        r#"
import threading, queue, warnings
c = threading.Condition()
show(c, c._lock, len(c._waiters), c.acquire, c._is_owned)
for call in (c.notify, c.notify_all, lambda: c.wait(0)):
    try:
        call()
    except RuntimeError as error:
        show('RuntimeError', error)
with c:
    show(c.wait(0), c.wait(0.001), c.wait_for(lambda: 7), c.wait_for(lambda: 0, 0.001))
    c.notify(); c.notify(3); c.notify_all()
lock = threading.Lock()
c2 = threading.Condition(lock)
show(c2._is_owned(), hasattr(c2, '_release_save') and c2._release_save.__self__ is c2)
with c2:
    show(c2._is_owned(), lock.locked())
show(lock.locked())

e = threading.Event()
show(e, e.is_set(), e.wait(0), e.wait(0.001))
e.set(); show(e, e.is_set(), e.wait(), e.wait(0)); e.clear(); show(e.is_set())
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    show(e.isSet())
    with c:
        c.notifyAll()
show([(w.category.__name__, str(w.message), w.filename == __file__) for w in caught])

s = threading.Semaphore(2)
show(s, s.acquire(), s.acquire(False), s.acquire(blocking=False), s.acquire(timeout=0.001))
s.release(2); show(s)
for args, kwargs in (((-1,), {}),):
    try:
        threading.Semaphore(*args, **kwargs)
    except ValueError as error:
        show('ValueError', error)
for call in (lambda: s.acquire(False, 1), lambda: s.release(0)):
    try:
        call()
    except ValueError as error:
        show('ValueError', error)
with s:
    show(s._value)
b = threading.BoundedSemaphore(1)
show(b)
b.acquire(); b.release()
try:
    b.release()
except ValueError as error:
    show('ValueError', error, b)

q = queue.Queue(2)
q.put(1); q.put_nowait(2)
show(q.qsize(), q.empty(), q.full(), q.unfinished_tasks)
for call in (lambda: q.put(3, False), lambda: q.put(3, timeout=0.001), lambda: q.put(3, timeout=-1)):
    try:
        call()
    except (queue.Full, ValueError) as error:
        show(type(error).__name__, error)
show(q.get(), q.get_nowait())
for call in (q.get_nowait, lambda: q.get(timeout=0.001), lambda: q.get(timeout=-1)):
    try:
        call()
    except (queue.Empty, ValueError) as error:
        show(type(error).__name__, error)
q.task_done(); q.task_done()
try:
    q.task_done()
except ValueError as error:
    show('ValueError', error)
q.join()
q.put('x'); q.shutdown()
show(q.get(), q.is_shutdown)
for call in (lambda: q.put(1), q.get):
    try:
        call()
    except queue.ShutDown as error:
        show('ShutDown', error)
q2 = queue.Queue(); q2.put(1); q2.put(2); q2.shutdown(immediate=True)
show(q2.qsize(), q2.unfinished_tasks)
for cls in (queue.PriorityQueue, queue.LifoQueue):
    pq = cls()
    for item in (3, 1, 2):
        pq.put(item)
    show(cls.__name__, [pq.get() for _ in range(3)], type(pq.queue).__name__)
"#
    ));
}

#[test]
fn overrides_and_patched_globals_run_as_under_the_source() {
    same_as_source(&format!(
        "{ADDRESSES}{}",
        r#"
import threading, queue
calls = []

class Recording(queue.Queue):
    def _init(self, maxsize):
        calls.append(('_init', maxsize)); self.queue = []
    def _qsize(self):
        calls.append('_qsize'); return len(self.queue)
    def _put(self, item):
        calls.append(('_put', item)); self.queue.insert(0, item)
    def _get(self):
        calls.append('_get'); return self.queue.pop(0)
r = Recording(3)
r.put('a'); r.put('b'); show(r.get(), r.qsize(), r.empty(), r.full())
show(calls)

class Loud(threading.Condition):
    def notify(self, n=1):
        calls.append(('notify', n)); super().notify(n)
    def wait(self, timeout=None):
        calls.append(('wait', timeout)); return super().wait(timeout)
calls.clear()
loud = Loud(threading.Lock())
with loud:
    loud.notify_all(); loud.wait(0); loud.wait_for(lambda: False, 0)
show(calls)

class Custom(threading.Event):
    def is_set(self):
        return 'overridden'
import warnings
with warnings.catch_warnings():
    warnings.simplefilter('ignore')
    show(Custom().isSet())

class Mixin:
    def __init__(self, *args, **kwargs):
        calls.append('mixin'); super().__init__(*args, **kwargs)
class Mixed(Mixin, threading.BoundedSemaphore):
    pass
calls.clear()
m = Mixed(2); show(calls, m._initial_value, m._value, type(m._cond).__name__)

# A replaced method on the class and on an instance.
original = queue.Queue._put
queue.Queue._put = lambda self, item: original(self, ('wrapped', item))
q = queue.Queue(); q.put(1); show(q.get())
queue.Queue._put = original
q._qsize = lambda: 0
show(q.empty())

# Patched module globals.
created = []
class CountingCondition(threading.Condition):
    def __init__(self, *args):
        created.append(len(args)); super().__init__(*args)
threading.Condition, saved = CountingCondition, threading.Condition
threading.Event(); threading.Semaphore(); queue.Queue()
threading.Condition = saved
show(created)
ticks = iter(range(0, 1000, 10))
queue.time, saved_time = (lambda: next(ticks)), queue.time
try:
    queue.Queue(1).get(timeout=5)
except queue.Empty:
    show('Empty after', next(ticks))
queue.time = saved_time
queue.Full, saved_full = KeyError, queue.Full
try:
    q = queue.Queue(1); q.put(1); q.put(2, block=False)
except KeyError as error:
    show('patched Full', type(error).__name__)
queue.Full = saved_full

# A lock of the program's own under a Condition.
class Lockish:
    def __init__(self):
        self.held = False
    def acquire(self, *args):
        calls.append(('acquire', args)); was = self.held; self.held = True; return not was
    def release(self):
        calls.append('release'); self.held = False
    def locked(self):
        return self.held
    def __enter__(self):
        calls.append('enter'); return self.acquire()
    def __exit__(self, *args):
        calls.append('exit'); self.release()
calls.clear()
c = threading.Condition(Lockish())
with c:
    c.notify()
show(calls)

# An exception inside `with` reaches the caller; a suppressing __exit__ ends the call.
class Suppress(threading.Condition):
    def __exit__(self, *args):
        super().__exit__(*args); return True
e = threading.Event(); e._cond = Suppress(threading.Lock())
del e._flag
show(e.wait(0))
"#
    ));
}

#[test]
fn threads_hand_work_through_the_primitives() {
    same_as_source(
        r#"
import threading, queue
q = queue.Queue(4)
results = []
def worker():
    while True:
        item = q.get()
        if item is None:
            q.task_done()
            break
        results.append(item * item)
        q.task_done()
threads = [threading.Thread(target=worker) for _ in range(4)]
for t in threads:
    t.start()
for item in range(200):
    q.put(item)
for _ in threads:
    q.put(None)
q.join()
for t in threads:
    t.join()
print(sorted(results) == [i * i for i in range(200)])

ready, go = threading.Event(), threading.Event()
sem = threading.BoundedSemaphore(2)
inside, peak, guard = [0], [0], threading.Lock()
def limited():
    ready.wait()
    with sem:
        with guard:
            inside[0] += 1
            peak[0] = max(peak[0], inside[0])
        go.wait(0.01)
        with guard:
            inside[0] -= 1
threads = [threading.Thread(target=limited) for _ in range(6)]
for t in threads:
    t.start()
ready.set()
for t in threads:
    t.join()
print(peak[0] <= 2, sem._value)

cond = threading.Condition()
items = []
def consumer():
    with cond:
        cond.wait_for(lambda: len(items) == 3)
        items.append('done')
t = threading.Thread(target=consumer)
t.start()
for i in range(3):
    with cond:
        items.append(i)
        cond.notify()
t.join()
print(items)
"#,
    );
}

/// `_weakrefset` (ported for `threading`'s import) against its source: namespace, class
/// surface, set algebra with subclasses, removal of members (through the callback the
/// collector calls, made by hand on members kept alive, so no stale reference the collector
/// scans conservatively can change the result; during an iteration, too), errors; and neither
/// it nor `threading` imports `types` (the source of `_weakrefset` does).
#[test]
fn weak_set_behaves_as_the_source_without_importing_types() {
    let script = r#"
import sys, weakref, _weakrefset
from _weakrefset import WeakSet
print([k for k in vars(_weakrefset) if not k.startswith('__') or k == '__all__'], _weakrefset.__all__)
print(WeakSet.__module__, WeakSet.__qualname__, WeakSet.__firstlineno__, WeakSet.__static_attributes__)
print([k for k in vars(WeakSet)])
print(WeakSet[int], type(WeakSet[int]).__name__)
class O:
    def __init__(self, n): self.n = n
    def __repr__(self): return f'O({self.n})'
    def __lt__(self, other): return self.n < other.n
objs = [O(i) for i in range(6)]
a = WeakSet(objs[:4]); b = WeakSet(objs[2:])
print(len(a), objs[0] in a, 5 in a, objs[5] in a)
print(sorted(a | b), sorted(a & b), sorted(a - b), sorted(a ^ b))
print(a <= b, a < WeakSet(objs), a >= WeakSet(objs[:1]), a == WeakSet(objs[:4]), a == set(objs[:4]), a.isdisjoint(b))
c = a.copy(); c -= b; print(sorted(c)); c |= b; print(sorted(c)); c &= a; print(sorted(c)); c ^= b; print(sorted(c))
c -= c; print(len(c))
d = WeakSet(objs); d._remove(weakref.ref(objs[5])); print(len(d), sorted(d))
gone = objs[3:5]
for item in d:
    if gone:
        d._remove(weakref.ref(gone.pop())); print(len(d))
print(len(d), sorted(d))
e = WeakSet(objs)
for item in e:
    e.discard(item)
print(len(e))
try: WeakSet().pop()
except KeyError as e: print('KeyError', e)
try: d.remove(O(9))
except KeyError as e: print('KeyError', type(e.args[0]).__name__)
try: d.add(1)
except TypeError as e: print('TypeError', e)
print(1 in d, d.pop() in objs, type(d.__reduce__()[1][0]).__name__)
class Sub(WeakSet): pass
s = Sub(objs); print(type(s.copy()).__name__, type(s | s).__name__, type(s - s).__name__)
print(repr(WeakSet()).startswith('set()') or repr(WeakSet()))
"#;
    assert_eq!(run(script, &[]), run(script, &["-X", "native_stdlib=off"]));
    let probe = "import sys, threading, _weakrefset\n\
                 print('types' in sys.modules)\n";
    assert_eq!(run(probe, &[]), "False\n");
    assert_eq!(run(probe, &["-X", "native_stdlib=off"]), "True\n");
}

/// Timeouts reach the lock's own validation as in the source: `NaN` raises `ValueError`
/// (CPython 3.15's `Condition.wait` blocks for any positive or `NaN` timeout), negative ones
/// poll, infinite and huge ones overflow, and non-numbers raise `TypeError`, through
/// `Condition`, `Event`, `Semaphore` and `Queue`.
#[test]
fn timeouts_are_validated_as_the_source_validates_them() {
    same_as_source(r#"
import sys, threading, queue
def show(label, fn):
    try:
        print(label, repr(fn()))
    except Exception as e:
        print(label, type(e).__name__, e)
values = [float('nan'), -1, -0.5, 0, 0.0, 1e-6, float('inf'), 1e300, '1']
c = threading.Condition()
for t in values:
    with c:
        show(f'Condition.wait({t!r})', lambda: c.wait(t))
    with c:
        show(f'Condition.wait_for({t!r})', lambda: c.wait_for(lambda: False, t))
e = threading.Event()
for t in values:
    show(f'Event.wait({t!r})', lambda: e.wait(t))
e.set()
show('set Event.wait(nan)', lambda: e.wait(float('nan')))
s = threading.Semaphore(0)
for t in values:
    show(f'Semaphore.acquire({t!r})', lambda: s.acquire(True, t))
show('Semaphore.acquire(False, 1)', lambda: s.acquire(False, 1))
q = queue.Queue(1)
for t in values:
    show(f'Queue.get({t!r})', lambda: q.get(True, t))
q.put(1)
for t in values:
    show(f'Queue.put({t!r})', lambda: q.put(2, True, t))
lk = threading.Lock()
c2 = threading.Condition(lk)
with c2:
    show('Condition(Lock).wait(nan)', lambda: c2.wait(float('nan')))
    show('Condition(Lock).wait(-1)', lambda: c2.wait(-1))
rl = threading.RLock()
c3 = threading.Condition(rl)
with c3:
    with c3:
        show('Condition(RLock) nested wait(0.001)', lambda: c3.wait(0.001))
    show('still owned', lambda: rl._is_owned())
"#);
}

/// With `_queue` blocked (`test_queue`'s `import_fresh_module('queue', blocked=['_queue'])`),
/// the port falls back as the source does: `Empty` is the module's own class and
/// `SimpleQueue` is `_PySimpleQueue`.
#[test]
fn queue_without_its_native_module_falls_back_as_the_source_does() {
    same_as_source(r#"
import sys
sys.modules['_queue'] = None
import queue
print(queue.SimpleQueue is queue._PySimpleQueue, queue.Empty.__module__, queue.Empty.__qualname__, queue.Empty.__doc__)
print([k for k in vars(queue) if not k.startswith('__')])
q = queue.SimpleQueue()
q.put(1); q.put(2)
print(q.get(), q.get_nowait(), q.qsize(), q.empty())
try:
    q.get(timeout=0.001)
except queue.Empty as e:
    print('Empty', type(e).__mro__[1].__name__)
try:
    queue.Queue().get_nowait()
except queue.Empty:
    print('Queue raises the fallback Empty')
print(queue.SimpleQueue[int])
"#);
}

/// A module imported fresh next to the cached one (as `import_fresh_module` does): each
/// module's Rust classes read their own module's globals, the exceptions they raise, the
/// `deque`, `Lock` and `_allocate_lock` they call, patched in one module only.
#[test]
fn fresh_modules_read_their_own_globals() {
    same_as_source(r#"
import importlib.util, sys
import queue as cached_queue
import threading as cached_threading

def fresh(name):
    spec = importlib.util.find_spec(name)
    module = importlib.util.module_from_spec(spec)
    saved = sys.modules[name]
    sys.modules[name] = module
    try:
        spec.loader.exec_module(module)
    finally:
        sys.modules[name] = saved
    return module

fresh_queue = fresh('queue')
print(fresh_queue is not cached_queue, fresh_queue.ShutDown is not cached_queue.ShutDown)
for m in (fresh_queue, cached_queue):
    q = m.Queue()
    q.shutdown()
    try:
        q.put(1)
    except Exception as e:
        print('ShutDown', type(e) is m.ShutDown)
    try:
        m.Queue().get_nowait()
    except Exception as e:
        print('Empty', type(e) is m.Empty)
    try:
        q = m.Queue(1)
        q.put(1)
        q.put_nowait(2)
    except Exception as e:
        print('Full', type(e) is m.Full)
    p = m.PriorityQueue()
    p.put(3); p.put(1)
    print('priority', p.get())

calls = []
real_deque = fresh_queue.deque
def counting_deque(*args):
    calls.append('deque')
    return real_deque(*args)
fresh_queue.deque = counting_deque
fresh_queue.Queue(); cached_queue.Queue()
print('fresh deque calls', calls)

fresh_threading = fresh('threading')
print(fresh_threading.Event is not cached_threading.Event)
made = []
real_lock = fresh_threading.Lock
def counting_lock():
    made.append('Lock')
    return real_lock()
fresh_threading.Lock = counting_lock
fresh_threading.Event(); cached_threading.Event(); fresh_threading.Semaphore(); cached_threading.Semaphore()
print('fresh Lock calls', made)
allocated = []
real_allocate = fresh_threading._allocate_lock
def counting_allocate():
    allocated.append('waiter')
    return real_allocate()
fresh_threading._allocate_lock = counting_allocate
for m in (fresh_threading, cached_threading):
    c = m.Condition()
    with c:
        c.wait(0)
print('fresh waiter locks', allocated)
"#);
}

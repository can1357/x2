//! `_thread` behavior under the GIL (ADR 0088), with CPython 3.15.2 oracle expectations.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::{Gc, call, dict, intern, string};

// Installing builtins claims the process-global signal bridge, even in tests
// which do not explicitly import signal. Hold this across every VM's lifetime.
static PROCESS_SIGNALS: Mutex<()> = Mutex::new(());

// Budget by design: five serialized interpreters, all Match/non-reentry. Four
// broad programs run without stress; one small _thread-only program stresses GC.
// No driver matrix and no pure-Python stdlib imports under stress.
fn execute(source: &str) {
    execute_configured(source, support::config(vm::Driver::Match, false, false));
}

fn execute_configured(source: &str, config: vm::VmConfig) {
    let _process_signals = PROCESS_SIGNALS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_thread", builtins::stdlib::thread::init);
    vm::import::register_native(vm, "time", builtins::stdlib::time::init);
    let key = intern::intern_static(&mut vm.rt, "exec").expect("exec name");
    let builtins = Gc::<dict::Dict>::exact(vm.builtins()).expect("builtins namespace");
    let exec = dict::getitem(&mut vm.rt, builtins, key).expect("exec builtin");
    let source = string::from_str(&mut vm.rt, source).expect("Python source");
    let namespace = dict::new(&mut vm.rt).expect("globals");
    call::call(&mut vm.rt, exec, &[source, namespace], Value::NONE)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_fields_remain_rooted_under_gc_stress() {
    execute_configured(
        r"
import _thread
local = _thread._local()
local.payload = ['rooted']
r = _thread.RLock()
assert r.acquire() is True
saved = r._release_save()
assert r._acquire_restore(saved) is None
assert r._recursion_count() == 1
r.release()
args = _thread._ExceptHookArgs((SystemExit, SystemExit('rooted'), None, local))
handle = _thread._make_thread_handle(_thread.get_ident())
assert handle._set_done() is None
assert handle.is_done() is True
assert args.thread.payload == ['rooted']
assert args.exc_value.args == ('rooted',)
assert local.__dict__['payload'] == ['rooted']
",
        support::config(vm::Driver::Match, false, true),
    );
}

#[test]
fn locks_locals_handles_and_exception_records() {
    execute(
        r"
import _thread
assert _thread.lock is _thread.LockType
assert _thread.error is RuntimeError
assert _thread._count() == 0
assert _thread.get_ident() == _thread._get_main_thread_ident()
assert isinstance(_thread.get_native_id(), int)
assert _thread.get_native_id() > 0
assert _thread.daemon_threads_allowed() is True
assert _thread._is_main_interpreter() is True
assert _thread.TIMEOUT_MAX == 9223372036.0
lock = _thread.allocate_lock()
assert type(lock) is _thread.LockType
assert not lock.locked()
assert lock.acquire(False) is True
assert lock.locked() is True
assert lock.acquire(blocking=False) is False
assert lock.acquire(timeout=0) is False
assert lock.acquire(timeout=0.001) is False
assert lock.release() is None
assert lock.acquire_lock(False) is True
assert lock.locked_lock() is True
assert lock.release_lock() is None
with lock as acquired:
    assert acquired is True
    assert lock.locked()
assert not lock.locked()
r = _thread.RLock()
assert r.acquire(False) is True
assert r.acquire(timeout=0) is True
assert r._is_owned() is True
assert r._recursion_count() == 2
saved = r._release_save()
assert saved == (2, _thread.get_ident())
assert r.locked() is False
assert r._acquire_restore(saved) is None
assert r._recursion_count() == 2
r.release()
r.release()
assert not r.locked()
with r:
    with r:
        assert r._recursion_count() == 2
assert not r.locked()
local = _thread._local()
local.value = 42
assert local.__dict__ == {'value': 42}
del local.value
assert local.__dict__ == {}
class Local(_thread._local):
    def __init__(self, value):
        self.value = value
assert Local(7).value == 7
handle = _thread._ThreadHandle()
assert handle.ident == 0
assert handle.is_done() is False
handle = _thread._make_thread_handle(_thread.get_ident())
assert handle.ident == _thread.get_ident()
assert handle.is_done() is False
assert handle._set_done() is None
assert handle.is_done() is True
assert handle.join(0) is None
assert repr(handle).startswith('<_thread._ThreadHandle object: ident=')
args = _thread._ExceptHookArgs((SystemExit, SystemExit(1), None, None))
assert args.exc_type is SystemExit
assert args.exc_traceback is None
assert args.thread is None
assert len(args) == 4
assert _thread._excepthook(args) is None
assert _thread.stack_size() == 0
assert _thread.stack_size(65536) == 0
assert _thread.stack_size() == 65536
assert _thread.stack_size() == 0
assert _thread.stack_size(65536) == 0
assert _thread.stack_size(0) == 65536
assert _thread._shutdown() is None
",
    );
}

#[test]
fn parser_errors_and_started_threads() {
    execute(
        r#"
import _thread
import sys
def check(function, arguments, kind, message):
    try:
        function(*arguments)
    except kind as error:
        assert str(error) == message, str(error)
    else:
        raise AssertionError('exception expected')
lock = _thread.allocate_lock()
check(lock.release, (), RuntimeError, 'release unlocked lock')
check(lock.acquire, (False, 0), ValueError, "can't specify a timeout for a non-blocking call")
check(lock.acquire, (True, -2), ValueError, 'timeout value must be a non-negative number')
check(lock.acquire, (True, float('nan')), ValueError, 'Invalid value NaN (not a number)')
check(lock.acquire, (True, 1e10), OverflowError, 'timestamp out of range for C PyTime_t')
check(_thread.RLock().release, (), RuntimeError, 'cannot release un-acquired lock')
check(_thread._local, (1,), TypeError, 'Initialization arguments are not supported')
check(_thread.LockType, (1,), TypeError, 'lock() takes no positional arguments')
check(_thread.RLock, (1,), TypeError, 'RLock() takes no positional arguments')
held = _thread.allocate_lock()
held.acquire()
check(held.__exit__, (), TypeError, '__exit__ expected 3 arguments, got 0')
check(held.__exit__, (1, 2, 3, 4), TypeError, '__exit__ expected 3 arguments, got 4')
assert held.locked() and held.__exit__(None, None, None) is None and not held.locked()
reentrant = _thread.RLock()
reentrant.acquire()
check(reentrant.__exit__, (1,), TypeError, '__exit__ expected 3 arguments, got 1')
assert reentrant.__exit__(None, None, None) is None
check(lambda: _thread.RLock(a=1), (), TypeError, 'RLock() takes no keyword arguments')
class InitRLock(_thread.RLock):
    def __init__(self, *args):
        pass
InitRLock(1)
class F:
    def __float__(self):
        return 0.0
assert _thread.allocate_lock().acquire(True, F()) is True
check(lock.acquire, (True, 'x'), TypeError, 'must be real number, not str')
check(lock.acquire, (True, 2**80), OverflowError, 'timestamp out of range for C PyTime_t')
check(_thread._excepthook, ((),), TypeError, '_thread.excepthook argument type must be ExceptHookArgs')
check(_thread._make_thread_handle, ('x',), TypeError, 'ident must be an integer')
check(_thread._ThreadHandle().join, (0,), RuntimeError, 'thread not started')
check(_thread._make_thread_handle(_thread.get_ident()).join, (0,), RuntimeError, 'Cannot join current thread')
check(_thread.start_new_thread, (1, ()), TypeError, 'first arg must be callable')
check(_thread.start_new_thread, (lambda: None, []), TypeError, '2nd arg must be a tuple')
check(_thread.start_joinable_thread, (1,), TypeError, 'thread function must be callable')
done = _thread.allocate_lock()
done.acquire()
results = []
def worker(a, b=0):
    results.append(a + b)
    done.release()
assert isinstance(_thread.start_new_thread(worker, (1,), {'b': 2}), int)
assert done.acquire(True, 60) is True
handle = _thread.start_joinable_thread(lambda: results.append('joined'), daemon=False)
assert isinstance(handle, _thread._ThreadHandle) and handle.ident != 0
handle.join()
assert handle.is_done() is True
assert results == [3, 'joined'], results
check(_thread.start_joinable_thread, (lambda: None, handle), RuntimeError, 'thread already started')
initial_limit = sys.getrecursionlimit()
observed = []
ready = _thread.allocate_lock()
resume = _thread.allocate_lock()
ready.acquire()
resume.acquire()
def check_limit():
    observed.append(sys.getrecursionlimit())
    ready.release()
    if resume.acquire(True, 5):
        observed.append(sys.getrecursionlimit())
        sys.setrecursionlimit(initial_limit + 20)
updater = _thread.start_joinable_thread(check_limit)
try:
    assert ready.acquire(True, 5)
    sys.setrecursionlimit(initial_limit + 10)
finally:
    resume.release()
    updater.join(5)
assert updater.is_done()
assert observed == [initial_limit, initial_limit + 10], observed
assert sys.getrecursionlimit() == initial_limit + 20
sys.setrecursionlimit(initial_limit)
assert _thread._shutdown() is None
"#,
    );
}

#[test]
fn stdlib_imports_and_single_threaded_synchronization() {
    execute(
        r"
import threading
import reprlib
import functools
assert threading.get_ident() == threading.main_thread().ident
assert threading.current_thread() is threading.main_thread()
assert threading.active_count() == 1
assert threading.main_thread().is_alive()
event = threading.Event()
assert event.is_set() is False
assert event.wait(0) is False
event.set()
assert event.wait(0) is True
event.clear()
assert event.is_set() is False
condition = threading.Condition()
with condition:
    assert condition.wait(0) is False
    condition.notify_all()
semaphore = threading.Semaphore(1)
assert semaphore.acquire(False) is True
assert semaphore.acquire(False) is False
semaphore.release()
class Recursive:
    @reprlib.recursive_repr()
    def __repr__(self):
        return '[' + repr(self) + ']'
assert repr(Recursive()) == '[...]'
@functools.lru_cache()
def cached(value):
    return value * 2
assert cached(3) == 6
assert cached(3) == 6
assert cached.cache_info().hits == 1
",
    );
}

#[test]
fn interrupt_main_obeys_python_signal_handlers_and_interrupts_sleep() {
    execute(
        r"
import _thread
import signal
import time
received = []
signal.signal(signal.SIGINT, lambda signum, frame: received.append(signum))
_thread.interrupt_main()
time.sleep(0)
assert received == [signal.SIGINT]
signal.signal(signal.SIGINT, signal.default_int_handler)
try:
    _thread.interrupt_main()
    time.sleep(0.1)
except KeyboardInterrupt:
    pass
else:
    raise AssertionError('KeyboardInterrupt expected')
try:
    _thread.interrupt_main(0)
except ValueError as error:
    assert str(error) == 'signal number out of range'
else:
    raise AssertionError('ValueError expected')
",
    );
}

#[test]
fn native_modules_imported_again_keep_their_types_and_interpreter_settings() {
    // Expected values from CPython 3.15.2: a lock made before `_thread` is imported again
    // stays an RLock; `stack_size` and the collector's settings are the interpreter's.
    execute(
        "\
import sys, _thread, gc, _weakref
rlock = _thread.RLock()
_thread.stack_size(1 << 20)
gc.set_threshold(5000, 20, 20)
hook = lambda phase, info: None
gc.callbacks.append(hook)
class Box:
    pass
box = Box()
ref = _weakref.ref(box)
for name in ('_thread', 'gc', '_weakref'):
    del sys.modules[name]
import _thread as thread2, gc as gc2, _weakref as weakref2
assert thread2 is not _thread and gc2 is not gc
assert rlock.acquire() and rlock.acquire(timeout=1), 'reentrant after re-import'
rlock.release(); rlock.release()
assert thread2.stack_size() == 1 << 20
thread2.stack_size(0)
assert gc2.get_threshold() == (5000, 20, 20)
assert gc2.callbacks is gc.callbacks and hook in gc2.callbacks
gc.callbacks.remove(hook)
gc.set_threshold(2000, 10, 10)
assert type(ref) is weakref2.ref and ref() is box
",
    );
}

#[test]
fn deep_recursion_in_threads_raises_recursion_error_at_every_stack_size() {
    // The native-recursion guard of a started thread is anchored in its own stack (the
    // bounds `pthread_getattr_np` reports on Linux, `pthread_get_stackaddr_np` on macOS): deep
    // Python recursion and deep Rust recursion (`repr` of nested lists) raise
    // `RecursionError` instead of overflowing, with the default size and with
    // `_thread.stack_size(...)` sizes, as on CPython 3.15.2.
    execute(
        "\
import _thread, sys
sys.setrecursionlimit(100000)
def depth(n):
    try:
        return depth(n + 1)
    except RecursionError:
        return n
def nest(k):
    x = []
    for _ in range(k):
        x = [x]
    return x
def deep_repr():
    try:
        repr(nest(200000))
    except RecursionError as error:
        return str(error).startswith('Stack overflow (used ')
    return False
results = []
done = _thread.allocate_lock()
def worker():
    results.append((depth(0) > 100, deep_repr()))
    done.release()
for size in (0, 256 << 10, 1 << 20, 8 << 20):
    _thread.stack_size(size)
    done.acquire()
    _thread.start_new_thread(worker, ())
    done.acquire()
    done.release()
_thread.stack_size(0)
assert results == [(True, True)] * 4, results
assert depth(0) > 100 and deep_repr()
",
    );
}

#[test]
fn a_finished_threads_context_is_cleared_before_its_handle_is_done() {
    // CPython 3.15.2 (gh-159041): `PyThreadState_Clear` drops the thread's context, whose
    // values are finalized before `join()` returns.
    execute(
        "\
import _thread, _contextvars
var = _contextvars.ContextVar('var')
seen = []
class Finalized:
    def __del__(self):
        seen.append('finalized')
def worker():
    var.set(Finalized())
handle = _thread.start_joinable_thread(worker)
handle.join()
assert seen == ['finalized'], seen
assert var.get(None) is None
",
    );
}

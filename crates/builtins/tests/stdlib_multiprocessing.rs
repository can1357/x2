//! `_multiprocessing` (CPython 3.15.2): `SemLock` semaphores and recursive mutexes over
//! POSIX named semaphores, timed waits (emulated on macOS), `_rebuild`, `sem_unlink`, the
//! platform flags, CPython's errors, and a release from a forked child. The program's
//! assertions pass under CPython.
//!
//! Budget by design: one normally bootstrapped Match interpreter, no GC stress, one fork,
//! about 0.1 s of timed waiting.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function};

type Init = fn(&mut VmThread) -> objects::PyResult<abi::Value>;

const NATIVE: &[(&str, Init)] = &[("_multiprocessing", builtins::stdlib::multiprocessing::init)];

fn interpreter() -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install_with_options(vm, &builtins::InstallOptions::default())
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    for (name, init) in NATIVE {
        vm::import::register_native(vm, name, *init);
    }
    interp
}

/// Runs `source` as `__main__`, compiled with `filename`; `stress` collects at every
/// allocation while it runs.
fn run(vm: &mut VmThread, source: &str, filename: &str, stress: gc::Stress) {
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        filename,
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    let globals = Gc::<Dict>::exact(namespace).expect("dict");
    let name = vm.rt.name(objects::Name::DunderName);
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main name");
    dict::setitem(&mut vm.rt, globals, name, main).expect("module name");
    let function = function::new(vm, code, namespace, vm.builtins()).expect("function");
    let previous = vm.rt.heap().stress();
    vm.rt.heap_mut().set_stress(stress);
    let result = call::run_with_locals(vm, function, namespace);
    vm.rt.heap_mut().set_stress(previous);
    result.unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

const PROGRAM: &str = r#"import os, sys, time
import _multiprocessing as native
from _multiprocessing import SemLock, sem_unlink


def error(function, *args, **kwargs):
    try:
        function(*args, **kwargs)
    except Exception as exc:
        return type(exc).__name__, str(exc)
    raise AssertionError('no error')


broken = sys.platform == 'darwin'
assert native.flags == ({'HAVE_SEM_OPEN': 1, 'HAVE_BROKEN_SEM_GETVALUE': 1} if broken
                        else {'HAVE_SEM_OPEN': 1, 'HAVE_SEM_TIMEDWAIT': 1})
assert SemLock.SEM_VALUE_MAX == (32767 if broken else 2147483647)
name = '/x2-semlock-%d' % os.getpid()
semaphore = SemLock(1, 2, 3, name, False)
try:
    assert (semaphore.kind, semaphore.maxvalue, semaphore.name) == (1, 3, name)
    assert isinstance(semaphore.handle, int) and semaphore._count() == 0 and not semaphore._is_mine()
    assert semaphore.acquire() and semaphore.acquire(True, None)
    assert semaphore.acquire(False) is False
    start = time.monotonic()
    assert semaphore.acquire(timeout=0.1) is False
    assert time.monotonic() - start >= 0.09
    assert semaphore.acquire(True, -1) is False
    assert semaphore._count() == 2 and semaphore._is_mine() and semaphore._is_zero()
    if broken:
        assert error(semaphore._get_value) == ('NotImplementedError', '')
    else:
        assert semaphore._get_value() == 0
    assert error(semaphore.acquire, timeout='x') == ('TypeError', 'must be real number, not str')
    semaphore.release()
    assert not semaphore._is_zero()
    reopened = SemLock._rebuild(semaphore.handle, 1, 3, name)
    assert reopened.name == name and reopened.acquire(False) and not reopened.acquire(False)
    reopened.release()
    semaphore.release()
    semaphore._after_fork()
    assert semaphore._count() == 0
    assert error(SemLock, 1, 1, 1, name, False) == ('FileExistsError', '[Errno 17] File exists')
finally:
    sem_unlink(name)
assert error(sem_unlink, name) == ('FileNotFoundError', '[Errno 2] No such file or directory')
assert error(SemLock._rebuild, 0, 1, 1, name) == ('FileNotFoundError', '[Errno 2] No such file or directory')

mutex = SemLock(0, 1, 1, name + 'r', True)
assert mutex.name is None
assert error(mutex.release) == ('AssertionError', 'attempt to release recursive lock not owned by thread')
assert mutex.acquire() and mutex.acquire() and mutex._count() == 2
mutex.release()
mutex.release()
assert mutex._count() == 0 and not mutex._is_mine()
with mutex as entered:
    assert entered is True and mutex._is_mine()
assert mutex._count() == 0

lock = SemLock(1, 1, 1, name + 'b', True)
assert error(lock.release) == ('ValueError', 'semaphore or lock released too many times')
lock.acquire()
lock.release()
assert error(SemLock, 2, 1, 1, '/x', True) == ('ValueError', 'unrecognized kind')
assert error(SemLock, 1, 1, 1, b'/x', True) == ('TypeError', "SemLock() argument 'name' must be str, not bytes")
assert error(SemLock, 1, 1, 1, '/x\0', True) == ('ValueError', 'embedded null character')
assert error(SemLock) == ('TypeError', "SemLock() missing required argument 'kind' (pos 1)")
assert error(SemLock, 1, 1, 1, '/y', True, foo=1) == ('TypeError', 'SemLock() takes at most 5 arguments (6 given)')
assert error(SemLock, 1, -1, 1, name + 'n', True) == ('OSError', '[Errno 22] Invalid argument')

child = SemLock(1, 0, 1, name + 'c', True)
pid = os.fork()
if pid == 0:
    child.release()
    os._exit(0)
os.waitpid(pid, 0)
assert child.acquire(timeout=5)
"#;

#[test]
fn semaphores_mutexes_and_errors_match_cpython() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(vm, PROGRAM, "/multiprocessing-tests.py", gc::Stress::Off);
}

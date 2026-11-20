//! `faulthandler` (CPython 3.14.6): dumps compared byte for byte with the oracle's for the
//! same program (the program's assertions pass under CPython), user signals, the watchdog,
//! enable/disable and the argument errors.
//!
//! Budget by design: one normally bootstrapped Match interpreter, no GC stress (the module
//! keeps no Python state of its own beyond the file objects), one 0.5 s sleep.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function};

type Init = fn(&mut VmThread) -> objects::PyResult<abi::Value>;

const NATIVE: &[(&str, Init)] = &[("faulthandler", builtins::stdlib::faulthandler::init)];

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

/// Line numbers in the expected dumps are this program's own.
const PROGRAM: &str = r#"import faulthandler, os, signal, sys, threading, time
filename = sys._getframe().f_code.co_filename
ident = threading.get_ident()


def read_all(r):
    chunks = []
    while True:
        chunk = os.read(r, 4096)
        if not chunk:
            break
        chunks.append(chunk)
    os.close(r)
    return b''.join(chunks).decode()


def dump(all_threads):
    r, w = os.pipe()
    faulthandler.dump_traceback(w, all_threads=all_threads)
    os.close(w)
    return read_all(r)


def outer(all_threads):
    return dump(all_threads)


def déf():
    return dump(False)


def frame(line, name):
    return f'  File "{filename}", line {line} in {name}\n'


assert outer(False) == 'Stack (most recent call first):\n' + frame(19, 'dump') + frame(25, 'outer') + frame(36, '<module>')
header = 'Current thread 0x%016x%s (most recent call first):\n' % (ident, (thread_name := __import__('re').match(r'Current thread 0x[0-9a-f]+( \[[^]]*\])? ', outer(True)).group(1) or ''))  # the OS thread name, if any (x2's main thread is 'main', a test thread its test name)
assert outer(True) == header + frame(19, 'dump') + frame(25, 'outer') + frame(38, '<module>')
assert déf() == 'Stack (most recent call first):\n' + frame(19, 'dump') + frame(29, 'd\\xe9f') + frame(39, '<module>')

r, w = os.pipe()
faulthandler.register(signal.SIGUSR1, file=w, all_threads=False)


def fire():
    signal.pthread_kill(threading.get_ident(), signal.SIGUSR1)


fire()
assert faulthandler.unregister(signal.SIGUSR1) is True
assert faulthandler.unregister(signal.SIGUSR1) is False
os.close(w)
assert read_all(r) == 'Stack (most recent call first):\n' + frame(46, 'fire') + frame(49, '<module>')

r, w = os.pipe()
faulthandler.dump_traceback_later(0.05, file=w)
time.sleep(0.5)
faulthandler.cancel_dump_traceback_later()
os.close(w)
assert read_all(r) == ('Timeout (0:00:00.050000)!\n' + 'Thread 0x%016x%s (most recent call first):\n' % (ident, thread_name)
                       + frame(57, '<module>'))

assert not faulthandler.is_enabled()
r, w = os.pipe()
faulthandler.enable(file=w, all_threads=False, c_stack=False)
assert faulthandler.is_enabled()
faulthandler.enable(file=w)
assert faulthandler.disable() is True
assert faulthandler.disable() is False
assert not faulthandler.is_enabled()
os.close(w)
os.close(r)


def error(function, *args, **kwargs):
    try:
        function(*args, **kwargs)
    except Exception as exc:
        return type(exc).__name__, str(exc)
    raise AssertionError('no error')


assert error(faulthandler.dump_traceback, file=-1) == ('ValueError', 'file is not a valid file descriptor')
assert error(faulthandler.dump_traceback, file='x') == ('AttributeError', "'str' object has no attribute 'fileno'")
assert error(faulthandler.register, signal.SIGSEGV) == ('RuntimeError', 'signal 11 cannot be registered, use enable() instead')
assert error(faulthandler.unregister, signal.SIGSEGV) == ('RuntimeError', 'signal 11 cannot be registered, use enable() instead')
assert error(faulthandler.register, 0) == ('ValueError', 'signal number out of range')
assert error(faulthandler.register, 2**40) == ('OverflowError', 'Python int too large to convert to C int')
assert error(faulthandler.unregister, 'x') == ('TypeError', "'str' object cannot be interpreted as an integer")
assert error(faulthandler.dump_traceback_later, -1) == ('ValueError', 'timeout must be greater than 0')
assert error(faulthandler.dump_traceback_later, 'x') == ('TypeError', 'must be real number, not str')
assert error(faulthandler.dump_traceback_later, None) == ('TypeError', 'must be real number, not NoneType')
assert error(faulthandler.dump_traceback_later, 1e300) == ('OverflowError', 'timestamp out of range for C PyTime_t')
assert error(faulthandler.dump_traceback_later, 2**80) == ('OverflowError', 'timestamp out of range for C PyTime_t')
assert error(faulthandler.dump_traceback, max_threads=2**70) == ('OverflowError', 'Python int too large to convert to C ssize_t')
assert error(faulthandler.dump_traceback, max_threads=1.5) == ('TypeError', "'float' object cannot be interpreted as an integer")
assert error(faulthandler.dump_traceback, None, True, 5) == ('TypeError', 'dump_traceback() takes at most 2 positional arguments (3 given)')
assert error(faulthandler.enable, None, True, True, 5) == ('TypeError', 'enable() takes at most 3 positional arguments (4 given)')
faulthandler.dump_traceback_later(5, repeat=[], exit=[], max_threads=1)
faulthandler.cancel_dump_traceback_later()
r, w = os.pipe()
faulthandler.dump_traceback(file=w, max_threads=-1)
faulthandler.dump_traceback(file=w, all_threads=False, max_threads=-1)
os.close(w)
assert read_all(r).startswith('...\nStack (most recent call first):\n')
assert faulthandler.dump_traceback.__text_signature__ == '($module, /, file=sys.stderr, all_threads=True, *,\n               max_threads=100)'
assert faulthandler.register.__text_signature__ == '($module, /, signum, file=sys.stderr, all_threads=True,\n         chain=False, *, max_threads=100)'
assert not hasattr(faulthandler, '_read_null')


class NoFileno:
    def fileno(self):
        return 'x'


assert error(faulthandler.dump_traceback, file=NoFileno()) == ('RuntimeError', 'file.fileno() is not a valid file descriptor')
saved = sys.stderr
sys.stderr = None
try:
    assert error(faulthandler.dump_traceback) == ('RuntimeError', 'sys.stderr is None')
    assert error(faulthandler.enable) == ('RuntimeError', 'sys.stderr is None')
finally:
    sys.stderr = saved
"#;

/// The registering thread can retire; a later signal walks the receiving and parked threads.
const WORKER_DUMP: &str = r"
import faulthandler, signal, threading
from tempfile import TemporaryFile

ready = threading.Event()
done = threading.Event()

def parked():
    ready.set()
    done.wait()

def receive():
    signal.pthread_kill(threading.get_ident(), signal.SIGUSR1)

with TemporaryFile() as output:
    def register():
        faulthandler.register(signal.SIGUSR1, file=output, all_threads=True)

    registrar = threading.Thread(target=register)
    registrar.start()
    registrar.join()
    waiter = threading.Thread(target=parked)
    waiter.start()
    try:
        assert ready.wait(5)
        receiver = threading.Thread(target=receive)
        receiver.start()
        receiver.join()
    finally:
        done.set()
        waiter.join()
        faulthandler.unregister(signal.SIGUSR1)

    output.seek(0)
    dumped = output.read()
    assert b' in receive\n' in dumped, dumped
    assert b' in parked\n' in dumped, dumped
    assert b' in register\n' not in dumped, dumped
";

#[test]
fn dumps_signals_watchdog_and_errors_match_cpython() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(vm, PROGRAM, "/faulthandler-tests.py", gc::Stress::Off);
    run(vm, WORKER_DUMP, "/faulthandler-threads.py", gc::Stress::Off);
}

//! `fcntl` on temporary files and pipes, against CPython 3.14.6.
//!
//! By-design budget: one Match-driver interpreter without GC stress (stdlib `tempfile`), and
//! one native-only program under GC stress.

mod support;

use std::sync::Mutex;

use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

/// Serialises this target's interpreters: they take locks on shared temporary files.
static PROCESS: Mutex<()> = Mutex::new(());

fn interpreter(stress: bool) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(Driver::Match, false, stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "fcntl", builtins::stdlib::fcntl::init);
    vm::import::register_native(vm, "termios", builtins::stdlib::termios::init);
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<fcntl test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main");
    dict::setitem(&mut vm.rt, namespace, key, main).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

/// Locks, descriptor flags, buffer arguments and CPython's exact errors.
#[test]
fn locks_flags_ioctl_buffers_and_errors_match_cpython() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import errno
import fcntl
import os
import sys
import tempfile
import termios
assert fcntl.__doc__.startswith('This module performs file control and I/O control on file'), "fcntl.__doc__.startswith('This module performs file control and I/O control on file')"
assert (got := (fcntl.LOCK_SH, fcntl.LOCK_EX, fcntl.LOCK_NB, fcntl.LOCK_UN)) == (1, 2, 4, 8), ('(fcntl.LOCK_SH, fcntl.LOCK_EX, fcntl.LOCK_NB, fcntl.LOCK_UN) == (1, 2, 4, 8)', got)
assert fcntl.F_GETFD == 1 and fcntl.F_SETFD == 2 and (fcntl.F_GETFL == 3) and (fcntl.FD_CLOEXEC == 1), 'fcntl.F_GETFD == 1 and fcntl.F_SETFD == 2 and fcntl.F_GETFL == 3 and fcntl.FD_CLOEXEC == 1'

def error(call, *args, **kwargs):
    try:
        call(*args, **kwargs)
    except Exception as e:
        return f'{type(e).__name__}: {e}'
    raise AssertionError(call)
handle, path = tempfile.mkstemp()
try:
    os.close(handle)
    fd = os.open(path, os.O_RDWR)

    class File:

        def fileno(self):
            return fd
    assert (got := (fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE)) == os.O_RDWR, ('fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE == os.O_RDWR', got)
    assert fcntl.fcntl(File(), fcntl.F_GETFD) & fcntl.FD_CLOEXEC, 'fcntl.fcntl(File(), fcntl.F_GETFD) & fcntl.FD_CLOEXEC'
    flags = fcntl.fcntl(fd, fcntl.F_GETFL)
    assert (got := fcntl.fcntl(fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)) == 0, ('fcntl.fcntl(fd, fcntl.F_SETFL, flags | os.O_NONBLOCK) == 0', got)
    assert fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_NONBLOCK, 'fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_NONBLOCK'
    assert (got := fcntl.fcntl(fd, fcntl.F_GETFD, b'ab')) == b'ab', ("fcntl.fcntl(fd, fcntl.F_GETFD, b'ab') == b'ab'", got)
    assert (got := fcntl.fcntl(fd, fcntl.F_GETFD, 'ab')) == b'ab', ("fcntl.fcntl(fd, fcntl.F_GETFD, 'ab') == b'ab'", got)
    assert (got := fcntl.fcntl(fd, fcntl.F_GETFD, bytearray(b'abc'))) == b'abc', ("fcntl.fcntl(fd, fcntl.F_GETFD, bytearray(b'abc')) == b'abc'", got)
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    other = os.open(path, os.O_RDWR)
    try:
        fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError as e:
        assert e.errno in (errno.EAGAIN, errno.EWOULDBLOCK), 'e.errno in (errno.EAGAIN, errno.EWOULDBLOCK)'
    else:
        raise AssertionError('lock not exclusive')
    fcntl.flock(fd, fcntl.LOCK_UN)
    fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
    fcntl.flock(other, fcntl.LOCK_UN)
    os.close(other)
    fcntl.lockf(fd, fcntl.LOCK_EX)
    fcntl.lockf(fd, fcntl.LOCK_UN)
    fcntl.lockf(fd, fcntl.LOCK_SH, 10, 0, 0)
    fcntl.lockf(fd, fcntl.LOCK_UN, 10)
    closed = os.dup(fd)
    os.close(closed)
    try:
        fcntl.flock(closed, fcntl.LOCK_EX)
    except OSError as e:
        assert (got := e.errno) == errno.EBADF, ('e.errno == errno.EBADF', got)
    else:
        raise AssertionError('closed descriptor accepted')
    assert (got := error(fcntl.fcntl, object(), 1)) == 'TypeError: argument must be an int, or have a fileno() method.', ("error(fcntl.fcntl, object(), 1) == 'TypeError: argument must be an int, or have a fileno() method.'", got)
    class FloatFileno:
        def fileno(self):
            return 1.5
    assert (got := error(fcntl.fcntl, FloatFileno(), 1)) == 'TypeError: FloatFileno.fileno() must return an int, not float', got
    import warnings
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter('always')
        fcntl.fcntl(True, fcntl.F_GETFD)
    assert [(w.category, str(w.message)) for w in caught] == [(RuntimeWarning, 'bool is used as a file descriptor')], caught
    assert (got := error(fcntl.fcntl, -1, 1)) == 'ValueError: file descriptor cannot be a negative integer (-1)', ("error(fcntl.fcntl, -1, 1) == 'ValueError: file descriptor cannot be a negative integer (-1)'", got)
    assert (got := error(fcntl.fcntl, 2 ** 40, 1)) == 'OverflowError: Python int too large to convert to C int', ("error(fcntl.fcntl, 2**40, 1) == 'OverflowError: Python int too large to convert to C int'", got)
    assert (got := error(fcntl.fcntl, fd, fcntl.F_GETFD, 1.5)) == 'TypeError: fcntl() argument 3 must be an integer, a bytes-like object, or a string, not float', ("error(fcntl.fcntl, fd, fcntl.F_GETFD, 1.5) == 'TypeError: fcntl() argument 3 must be an integer, a bytes-like object, or a string, not float'", got)
    assert (got := error(fcntl.fcntl, fd, fcntl.F_GETFD, None)) == 'TypeError: fcntl() argument 3 must be an integer, a bytes-like object, or a string, not NoneType', ("error(fcntl.fcntl, fd, fcntl.F_GETFD, None) == 'TypeError: fcntl() argument 3 must be an integer, a bytes-like object, or a string, not NoneType'", got)
    assert (got := fcntl.fcntl(fd, fcntl.F_GETFD, b'x' * 1025)) == b'x' * 1025, ("fcntl.fcntl(fd, fcntl.F_GETFD, b'x' * 1025) == b'x' * 1025", got)
    assert (got := error(fcntl.fcntl, fd, 'x')) == "TypeError: 'str' object cannot be interpreted as an integer", ('error(fcntl.fcntl, fd, \'x\') == "TypeError: \'str\' object cannot be interpreted as an integer"', got)
    assert (got := error(fcntl.fcntl, fd)) == 'TypeError: fcntl expected at least 2 arguments, got 1', ("error(fcntl.fcntl, fd) == 'TypeError: fcntl expected at least 2 arguments, got 1'", got)
    assert (got := error(fcntl.fcntl, fd, 1, x=1)) == 'TypeError: fcntl.fcntl() takes no keyword arguments', ("error(fcntl.fcntl, fd, 1, x=1) == 'TypeError: fcntl.fcntl() takes no keyword arguments'", got)
    assert (got := error(fcntl.flock, fd)) == 'TypeError: flock expected 2 arguments, got 1', ("error(fcntl.flock, fd) == 'TypeError: flock expected 2 arguments, got 1'", got)
    assert (got := error(fcntl.lockf, fd, fcntl.LOCK_NB)) == 'ValueError: unrecognized lockf argument', ("error(fcntl.lockf, fd, fcntl.LOCK_NB) == 'ValueError: unrecognized lockf argument'", got)
    assert (got := error(fcntl.lockf, fd, fcntl.LOCK_EX, 2 ** 70)) == 'OverflowError: Python int too large to convert to C long', ("error(fcntl.lockf, fd, fcntl.LOCK_EX, 2**70) == 'OverflowError: Python int too large to convert to C long'", got)
    assert (got := error(fcntl.ioctl, fd, 'x')) == 'TypeError: ioctl() argument 2 must be int, not str', ("error(fcntl.ioctl, fd, 'x') == 'TypeError: ioctl() argument 2 must be int, not str'", got)
    assert (got := error(fcntl.ioctl, fd, termios.FIONREAD, None)) == 'TypeError: ioctl() argument 3 must be an integer, a bytes-like object, or a string, not NoneType', ("error(fcntl.ioctl, fd, termios.FIONREAD, None) == 'TypeError: ioctl() argument 3 must be an integer, a bytes-like object, or a string, not NoneType'", got)
    assert (got := error(fcntl.ioctl, fd, termios.FIONREAD, 2 ** 40)) == 'OverflowError: signed integer is greater than maximum', ("error(fcntl.ioctl, fd, termios.FIONREAD, 2**40) == 'OverflowError: signed integer is greater than maximum'", got)
    got = fcntl.ioctl(fd, termios.FIONREAD, b'x' * 2000)
    assert len(got) == 2000 and got[4:] == b'x' * 1996, ("fcntl.ioctl(fd, termios.FIONREAD, b'x' * 2000)", got[:8])
    os.close(fd)
finally:
    os.unlink(path)
read_end, write_end = os.pipe()
os.write(write_end, b'abc')
buffer = bytearray(4)
assert (got := fcntl.ioctl(read_end, termios.FIONREAD, buffer)) == 0, ('fcntl.ioctl(read_end, termios.FIONREAD, buffer) == 0', got)
assert (got := int.from_bytes(buffer, sys.byteorder)) == 3, ('int.from_bytes(buffer, sys.byteorder) == 3', got)
assert (got := int.from_bytes(fcntl.ioctl(read_end, termios.FIONREAD, b'\x00' * 4), sys.byteorder)) == 3, ("int.from_bytes(fcntl.ioctl(read_end, termios.FIONREAD, b'\\0' * 4), sys.byteorder) == 3", got)
copy = bytearray(4)
result = fcntl.ioctl(read_end, termios.FIONREAD, copy, False)
assert copy == bytearray(4) and int.from_bytes(result, sys.byteorder) == 3, 'copy == bytearray(4) and int.from_bytes(result, sys.byteorder) == 3'
os.close(read_end)
os.close(write_end)
"#,
    );
}

/// `fcntl`/`ioctl` buffer copies under GC stress.
#[test]
fn buffer_arguments_survive_gc_stress() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import fcntl
import os
import termios
read_end, write_end = os.pipe()
os.write(write_end, b'ab')
assert (got := fcntl.fcntl(read_end, fcntl.F_GETFD, b'xyz')) == b'xyz', ("fcntl.fcntl(read_end, fcntl.F_GETFD, b'xyz') == b'xyz'", got)
buffer = bytearray(4)
assert fcntl.ioctl(read_end, termios.FIONREAD, buffer) == 0 and buffer != bytearray(4), 'fcntl.ioctl(read_end, termios.FIONREAD, buffer) == 0 and buffer != bytearray(4)'
os.close(read_end)
os.close(write_end)
"#,
    );
}

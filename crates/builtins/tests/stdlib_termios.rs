//! `termios` (and the unmodified `tty`) on a pseudo-terminal, against CPython 3.15.2.
//!
//! By-design budget: one Match-driver interpreter without GC stress (stdlib `tty`), and one
//! native-only program under GC stress.

mod support;

use std::sync::Mutex;

use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

/// Serialises this target's interpreters: they open pseudo-terminals.
static PROCESS: Mutex<()> = Mutex::new(());

fn interpreter(stress: bool) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(Driver::Match, false, stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "termios", builtins::stdlib::termios::init);
    vm::import::register_native(vm, "fcntl", builtins::stdlib::fcntl::init);
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<termios test>");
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

/// Attributes, raw mode through `tty`, window sizes and CPython's exact errors.
#[test]
fn attributes_window_sizes_and_errors_match_cpython() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import errno
import os
import termios
import tty
assert issubclass(termios.error, Exception) and termios.error.__module__ == 'termios', "issubclass(termios.error, Exception) and termios.error.__module__ == 'termios'"
assert termios.TCSANOW == 0 and termios.NCCS >= 20, 'termios.TCSANOW == 0 and termios.NCCS >= 20'
master, slave = os.openpty()
try:
    attributes = termios.tcgetattr(slave)
    assert type(attributes) is list and len(attributes) == 7, 'type(attributes) is list and len(attributes) == 7'
    assert all((type(value) is int for value in attributes[:6])), 'all(type(value) is int for value in attributes[:6])'
    assert (got := len(attributes[6])) == termios.NCCS, ('len(attributes[6]) == termios.NCCS', got)
    assert attributes[3] & termios.ICANON, 'attributes[3] & termios.ICANON'
    assert all((type(c) is bytes and len(c) == 1 for c in attributes[6])), 'all(type(c) is bytes and len(c) == 1 for c in attributes[6])'
    tty.setraw(slave)
    raw = termios.tcgetattr(slave)
    assert raw[3] & termios.ICANON == 0 and raw[3] & termios.ECHO == 0, 'raw[3] & termios.ICANON == 0 and raw[3] & termios.ECHO == 0'
    assert type(raw[6][termios.VMIN]) is int and raw[6][termios.VMIN] == 1, 'type(raw[6][termios.VMIN]) is int and raw[6][termios.VMIN] == 1'
    termios.tcsetattr(slave, termios.TCSANOW, attributes)
    assert termios.tcgetattr(slave)[3] & termios.ICANON, 'termios.tcgetattr(slave)[3] & termios.ICANON'
    termios.tcsetwinsize(slave, (24, 80))
    assert (got := termios.tcgetwinsize(slave)) == (24, 80), ('termios.tcgetwinsize(slave) == (24, 80)', got)
    termios.tcsetwinsize(slave, [30, 100])
    assert (got := termios.tcgetwinsize(slave)) == (30, 100), ('termios.tcgetwinsize(slave) == (30, 100)', got)
    termios.tcdrain(slave)
    termios.tcflush(slave, termios.TCIOFLUSH)
    termios.tcflow(slave, termios.TCOON)

    def error(call, *args, **kwargs):
        try:
            call(*args, **kwargs)
        except Exception as e:
            return f'{type(e).__name__}: {e}'
        raise AssertionError(call)
    assert (got := error(termios.tcsetwinsize, slave, (70000, 1))) == 'OverflowError: winsize value(s) out of range.', ("error(termios.tcsetwinsize, slave, (70000, 1)) == 'OverflowError: winsize value(s) out of range.'", got)
    assert (got := error(termios.tcsetwinsize, slave, (1,))) == 'TypeError: tcsetwinsize, arg 2: must be a two-item sequence', ("error(termios.tcsetwinsize, slave, (1,)) == 'TypeError: tcsetwinsize, arg 2: must be a two-item sequence'", got)
    assert (got := error(termios.tcsetwinsize, slave, 5)) == 'TypeError: tcsetwinsize, arg 2: must be a two-item sequence', ("error(termios.tcsetwinsize, slave, 5) == 'TypeError: tcsetwinsize, arg 2: must be a two-item sequence'", got)
    assert (got := error(termios.tcsetattr, slave, termios.TCSANOW, [1, 2, 3])) == 'TypeError: tcsetattr, arg 3: must be 7 element list', ("error(termios.tcsetattr, slave, termios.TCSANOW, [1, 2, 3]) == 'TypeError: tcsetattr, arg 3: must be 7 element list'", got)
    assert (got := error(termios.tcsetattr, slave, termios.TCSANOW, attributes[:6] + [[]])) == f'TypeError: tcsetattr: attributes[6] must be {termios.NCCS} element list', ("error(termios.tcsetattr, slave, termios.TCSANOW, attributes[:6] + [[]]) == f'TypeError: tcsetattr: attributes[6] must be {termios.NCCS} element list'", got)
    assert (got := error(termios.tcsetattr, slave, termios.TCSANOW, attributes[:6] + [[1.5] * termios.NCCS])) == 'TypeError: tcsetattr: elements of attributes must be bytes objects of length 1 or integers', ("error(termios.tcsetattr, slave, termios.TCSANOW, attributes[:6] + [[1.5] * termios.NCCS]) == 'TypeError: tcsetattr: elements of attributes must be bytes objects of length 1 or integers'", got)
    assert (got := error(termios.tcsetattr, slave)) == 'TypeError: tcsetattr expected 3 arguments, got 1', ("error(termios.tcsetattr, slave) == 'TypeError: tcsetattr expected 3 arguments, got 1'", got)
    assert (got := error(termios.tcflush, slave, 1, x=1)) == 'TypeError: termios.tcflush() takes no keyword arguments', ("error(termios.tcflush, slave, 1, x=1) == 'TypeError: termios.tcflush() takes no keyword arguments'", got)
    plain, plain_write = os.pipe()
    try:
        termios.tcgetattr(plain)
    except termios.error as e:
        assert e.args == (errno.ENOTTY, os.strerror(errno.ENOTTY)), e.args
    else:
        raise AssertionError('tcgetattr on a non-terminal')
    os.close(plain)
    os.close(plain_write)
finally:
    os.close(slave)
    os.close(master)
"#,
    );
}

/// `tcgetattr` lists and `tcsetattr` round trips under GC stress.
#[test]
fn attribute_lists_survive_gc_stress() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import os
import termios
master, slave = os.openpty()
attributes = termios.tcgetattr(slave)
termios.tcsetattr(slave, termios.TCSANOW, attributes)
assert (got := termios.tcgetattr(slave)) == attributes, ('termios.tcgetattr(slave) == attributes', got)
assert (got := termios.tcgetwinsize(slave)) == termios.tcgetwinsize(slave), ('termios.tcgetwinsize(slave) == termios.tcgetwinsize(slave)', got)
os.close(slave)
os.close(master)
",
    );
}

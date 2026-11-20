//! `syslog` and (macOS) `_uuid` (CPython 3.15.2): constants and mask macros, audit events,
//! the default identity from `sys.argv[0]`, and the argument rules; every message logged is
//! masked out by `setlogmask`. The programs' assertions pass under CPython.
//!
//! Budget by design: one normally bootstrapped Match interpreter per test, no GC stress.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function};

type Init = fn(&mut VmThread) -> objects::PyResult<abi::Value>;

#[cfg(target_os = "macos")]
const NATIVE: &[(&str, Init)] = &[
    ("syslog", builtins::stdlib::syslog::init),
    ("_uuid", builtins::stdlib::uuid::init),
];
#[cfg(not(target_os = "macos"))]
const NATIVE: &[(&str, Init)] = &[("syslog", builtins::stdlib::syslog::init)];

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

const SYSLOG: &str = r#"import sys, syslog

events = []
sys.addaudithook(lambda event, args: events.append((event, args)) if event.startswith('syslog.') else None)


def error(function, *args, **kwargs):
    try:
        function(*args, **kwargs)
    except Exception as exc:
        return type(exc).__name__, str(exc)
    raise AssertionError('no error')


assert syslog.LOG_MASK(3) == 8 and syslog.LOG_UPTO(3) == 15
assert syslog.LOG_MASK(31) == -2147483648 and syslog.LOG_UPTO(31) == 0
assert syslog.LOG_MASK(33) == 2 and syslog.LOG_UPTO(-2) == 2147483647 and syslog.LOG_MASK(2**62) == 1
assert error(syslog.LOG_MASK, -1) == ('SystemError', 'error return without exception set')
assert error(syslog.LOG_MASK, 2**63) == ('OverflowError', 'Python int too large to convert to C long')
assert syslog.LOG_USER == 8 and syslog.LOG_LOCAL7 == 184 and syslog.LOG_PERROR == 32 and syslog.LOG_DEBUG == 7
sys.argv = ['/some/where/prog.py']
previous = syslog.setlogmask(syslog.LOG_MASK(syslog.LOG_EMERG))
syslog.syslog(syslog.LOG_DEBUG, 'x2 syslog test (masked)')
syslog.syslog('x2 syslog test (masked)')
syslog.closelog()
syslog.closelog()
syslog.openlog('ident', syslog.LOG_PID, syslog.LOG_LOCAL0)
syslog.syslog(syslog.LOG_INFO, 'x2 syslog test (masked)')
syslog.closelog()
syslog.setlogmask(previous)
assert [event for event, args in events] == [
    'syslog.setlogmask', 'syslog.syslog', 'syslog.openlog', 'syslog.syslog', 'syslog.closelog',
    'syslog.closelog', 'syslog.openlog', 'syslog.syslog', 'syslog.closelog', 'syslog.setlogmask']
assert events[2][1] == ('prog.py', 0, 8) and events[1][1] == (7, 'x2 syslog test (masked)')
assert events[6][1] == ('ident', 1, 128) and events[3][1] == (6, 'x2 syslog test (masked)')
assert error(syslog.syslog) == ('TypeError', 'syslog.syslog requires 1 to 2 arguments')
assert error(syslog.syslog, 1, 2, 3) == ('TypeError', 'syslog.syslog requires 1 to 2 arguments')
assert error(syslog.syslog, b'x') == ('TypeError', 'syslog() argument 1 must be str, not bytes')
assert error(syslog.syslog, 1, b'x') == ('TypeError', 'syslog() argument 2 must be str, not bytes')
assert error(syslog.syslog, 'x', 'y') == ('TypeError', "'str' object cannot be interpreted as an integer")
assert error(syslog.syslog, 2**40, 'x') == ('OverflowError', 'signed integer is greater than maximum')
assert error(syslog.syslog, 'a\0b') == ('ValueError', 'embedded null character')
assert error(syslog.syslog, priority=1, message='x') == ('TypeError', 'syslog() takes no keyword arguments')
assert error(syslog.openlog, b'x') == ('TypeError', "openlog() argument 'ident' must be str, not bytes")
assert error(syslog.openlog, None) == ('TypeError', "openlog() argument 'ident' must be str, not None")
assert error(syslog.openlog, 'x', 2**63) == ('OverflowError', 'Python int too large to convert to C long')
assert error(syslog.openlog, 'x', 1.5) == ('TypeError', "'float' object cannot be interpreted as an integer")
assert error(syslog.openlog, 'x', ident='y') == ('TypeError', "argument for openlog() given by name ('ident') and position (1)")
assert error(syslog.setlogmask, 'x') == ('TypeError', "'str' object cannot be interpreted as an integer")
"#;

#[cfg(target_os = "macos")]
const UUID: &str = r"import _uuid, uuid
data, status = _uuid.generate_time_safe()
assert type(data) is bytes and len(data) == 16 and status is None
assert _uuid.has_uuid_generate_time_safe == 0 and _uuid.has_stable_extractable_node == 0
assert uuid.UUID(bytes=data).version == 1 and uuid.uuid1().version == 1
assert uuid.uuid1() != uuid.uuid1()
";

#[test]
fn masks_audit_events_identity_and_argument_rules_match_cpython() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(vm, SYSLOG, "/syslog-tests.py", gc::Stress::Off);
}

#[cfg(target_os = "macos")]
#[test]
fn time_based_uuids_come_from_the_system() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(vm, UUID, "/uuid-tests.py", gc::Stress::Off);
}

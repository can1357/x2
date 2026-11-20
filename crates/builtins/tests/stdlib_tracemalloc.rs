//! `_tracemalloc` (ADR 0024) through the unchanged `tracemalloc.py`: tracing state, traced
//! memory from the collector's counters, validation messages, and the `warnings` hint
//! (the program's assertions pass under CPython 3.15.2).
//!
//! Budget by design: one normally bootstrapped Match interpreter, no GC stress.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function};

type Init = fn(&mut VmThread) -> objects::PyResult<abi::Value>;

const NATIVE: &[(&str, Init)] = &[("_tracemalloc", builtins::stdlib::tracemalloc::init)];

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

const PROGRAM: &str = r#"import gc, tracemalloc, _tracemalloc, warnings


def error(function, *args, **kwargs):
    try:
        function(*args, **kwargs)
    except Exception as exc:
        return type(exc).__name__, str(exc)
    raise AssertionError('no error')


assert not tracemalloc.is_tracing()
assert tracemalloc.get_traced_memory() == (0, 0)
assert tracemalloc.get_traceback_limit() == 1
message = warnings.WarningMessage('unclosed', ResourceWarning, 'missing.py', 3, source=object())
assert warnings._formatwarnmsg_impl(message) == (
    'missing.py:3: ResourceWarning: unclosed\n'
    'ResourceWarning: Enable tracemalloc to get the object allocation traceback\n')
gc.collect()
tracemalloc.start(5)
assert tracemalloc.is_tracing() and tracemalloc.get_traceback_limit() == 5
data = [bytes(1000) for _ in range(200)]
current, peak = tracemalloc.get_traced_memory()
assert current >= 200000 and peak >= current
tracemalloc.reset_peak()
assert tracemalloc.get_traced_memory()[1] >= 200000
assert isinstance(tracemalloc.take_snapshot(), tracemalloc.Snapshot)
assert _tracemalloc._get_object_traceback(None) is None
assert isinstance(tracemalloc.get_tracemalloc_memory(), int)
assert warnings._formatwarnmsg_impl(message) == 'missing.py:3: ResourceWarning: unclosed\n'
tracemalloc.stop()
assert not tracemalloc.is_tracing() and tracemalloc.get_traced_memory() == (0, 0)
assert tracemalloc.get_traceback_limit() == 5
assert error(tracemalloc.start, 0) == ('ValueError', 'the number of frames must be in range [1; 65535]')
assert error(tracemalloc.start, 65536) == ('ValueError', 'the number of frames must be in range [1; 65535]')
assert error(tracemalloc.start, 2**31) == ('OverflowError', 'Python int too large to convert to C int')
assert error(tracemalloc.start, 'x') == ('TypeError', "'str' object cannot be interpreted as an integer")
assert error(tracemalloc.take_snapshot) == ('RuntimeError', 'the tracemalloc module must be tracing memory allocations to take a snapshot')
assert _tracemalloc._get_traces() == []
"#;

#[test]
fn tracing_state_memory_and_messages_match_cpython() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(vm, PROGRAM, "/tracemalloc-tests.py", gc::Stress::Off);
}

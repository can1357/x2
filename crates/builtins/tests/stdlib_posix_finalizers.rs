//! Scandir finalization contract follows CPython 3.14.6.
//! Budget by design: one normal Match interpreter, no stress/driver matrix;
//! at most eight collections per abandoned stream (target about 60 seconds).

mod support;

use objects::{Gc, dict, intern};
use vm::{call, function};

#[test]
fn scandir_finalization_closes_before_warning_and_reports_filtered_errors() {
    let mut vm = support::start(support::config(vm::Driver::Match, false, false));
    builtins::install(&mut vm)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    let source = r#"
import posix
import gc
import warnings
import sys

gc.disable()
def descriptor_floor():
    fd = posix.open('/dev/null', posix.O_RDONLY)
    posix.close(fd)
    return fd

def abandon():
    scanner = posix.scandir('.')
    return repr(scanner)

def collect_until(events):
    # Conservative stack remnants can postpone an unreachable native resource.
    for attempt in range(8):
        gc.collect()
        if events:
            break
    assert len(events) == 1, events

baseline = descriptor_floor()
with warnings.catch_warnings(record=True) as events:
    warnings.simplefilter('always', ResourceWarning)
    representation = abandon()
    collect_until(events)
    warning = events[0]
    assert warning.category is ResourceWarning
    assert str(warning.message) == 'unclosed scandir iterator ' + representation
    assert repr(warning.source) == representation
    assert list(warning.source) == []
    assert warning.filename == '<scandir finalizers>'
    assert warning.lineno > 0
    warning.source.__del__()
    warning.source.close()
    gc.collect()
    assert len(events) == 1
assert descriptor_floor() == baseline
warning = None
events = None

def closed_streams():
    scanner = posix.scandir('.')
    scanner.close()
    scanner.__del__()
    scanner = posix.scandir('.')
    list(scanner)
    scanner.__del__()

with warnings.catch_warnings(record=True) as events:
    warnings.simplefilter('always', ResourceWarning)
    closed_streams()
    for attempt in range(8):
        gc.collect()
    assert events == []
assert descriptor_floor() == baseline

with warnings.catch_warnings(record=True) as events:
    warnings.simplefilter('ignore', ResourceWarning)
    abandon()
    for attempt in range(8):
        gc.collect()
    assert events == []
assert descriptor_floor() == baseline

unraisable = []
original_hook = sys.unraisablehook
sys.unraisablehook = unraisable.append
try:
    with warnings.catch_warnings():
        warnings.simplefilter('error', ResourceWarning)
        representation = abandon()
        collect_until(unraisable)
        event = unraisable[0]
        assert event.exc_type is ResourceWarning
        assert str(event.exc_value) == 'unclosed scandir iterator ' + representation
        assert event.err_msg == 'Exception ignored while finalizing scandir iterator ' + representation
        assert event.object is None
        gc.collect()
        assert len(unraisable) == 1
    assert descriptor_floor() == baseline
finally:
    sys.unraisablehook = original_hook
    gc.enable()

scanner = posix.scandir('.')
iterator_type = type(scanner)
scanner.close()
for method in ('__iter__', '__next__', '__enter__', 'close', '__del__'):
    try:
        getattr(iterator_type, method)(None)
    except TypeError:
        pass
    else:
        raise AssertionError('invalid native receiver accepted: ' + method)
"#;
    let unit = support::compile(&mut vm, source, "<scandir finalizers>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    let globals = Gc::<dict::Dict>::exact(namespace).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, globals, key, name).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(&mut vm, code, namespace, builtins).expect("function");
    call::run_with_locals(&mut vm, function, namespace)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
}

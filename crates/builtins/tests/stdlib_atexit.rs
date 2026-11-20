//! Exit callbacks, with expectations recorded from CPython 3.14.6.

mod support;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{VmThread, call, function};

fn interpreter() -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn run(vm: &mut VmThread, source: &str) -> Value {
    let unit = support::compile(vm, source, "<atexit test>");
    let code = vm.load_code(&unit).expect("load code");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("set name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("module function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    globals
}

fn value(vm: &mut VmThread, namespace: Value, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("name");
    dict::getitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(namespace).expect("namespace"),
        key,
    )
    .expect("global value")
}

#[test]
fn registration_returns_the_callable_and_callbacks_run_lifo_with_keywords() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import atexit
atexit._clear()
events = []
def mark(*args, **keywords):
    events.append((args, keywords))
assert atexit.register(mark, 1, flag=2) is mark
assert atexit.register(mark, 3, 4, func='keyword') is mark
assert atexit._ncallbacks() == 2
assert atexit._run_exitfuncs() is None
assert events == [((3, 4), {'func': 'keyword'}), ((1,), {'flag': 2})]
assert atexit._ncallbacks() == 0
atexit._run_exitfuncs()
assert len(events) == 2
assert sorted(vars(atexit)) == ['__doc__', '__loader__', '__name__', '__package__', '__spec__', '_clear', '_ncallbacks', '_run_exitfuncs', 'register', 'unregister']
",
    );
}

#[test]
fn execution_uses_a_snapshot_and_clears_new_registrations() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import atexit
atexit._clear()
events = []
def mark(value, **keywords):
    events.append((value, keywords))
def mutate():
    events.append('mutate')
    atexit.unregister(mark)
    atexit._clear()
    atexit.register(mark, 'late')
atexit.register(mark, 'old', flag=1)
atexit.register(mutate)
atexit._run_exitfuncs()
assert events == ['mutate', ('old', {'flag': 1})]
assert atexit._ncallbacks() == 0
",
    );
}

#[test]
fn unregister_compares_the_requested_object_on_the_left_oldest_first() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import atexit
atexit._clear()
events = []
class Callback:
    def __init__(self, number):
        self.number = number
    def __call__(self):
        events.append(('call', self.number))
    def __eq__(self, other):
        events.append(('eq', self.number, other.number))
        return self.number == other.number
first = Callback(1)
second = Callback(2)
atexit.register(first)
atexit.register(second)
atexit.register(first)
assert atexit.unregister(Callback(1)) is None
assert events == [('eq', 1, 1), ('eq', 1, 2), ('eq', 1, 1)]
assert atexit._ncallbacks() == 1
atexit._run_exitfuncs()
assert events[-1] == ('call', 2)
",
    );
}

#[test]
fn recursive_unregister_and_clear_during_equality_keep_the_live_indices_valid() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import atexit
atexit._clear()
events = []
def first():
    events.append('first')
def second():
    events.append('second')
class Remove:
    def __eq__(self, other):
        events.append(other.__name__)
        atexit._clear()
        return True
atexit.register(first)
atexit.register(second)
atexit.unregister(Remove())
assert events == ['first']
assert atexit._ncallbacks() == 0
class Bad:
    def __eq__(self, other):
        raise ValueError('comparison failed')
atexit.register(first)
try:
    atexit.unregister(Bad())
except ValueError as error:
    assert str(error) == 'comparison failed'
else:
    assert False
assert atexit._ncallbacks() == 1
atexit._clear()
",
    );
}

#[test]
fn callback_failures_go_to_unraisablehook_and_do_not_stop_remaining_callbacks() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // Requires the foundation's sys.unraisablehook-aware traceback helper.
    run(
        vm,
        r"
import atexit
import sys
atexit._clear()
events = []
def fail():
    raise SystemExit(2)
def mark():
    events.append('mark')
def unraisable(record):
    assert record.exc_type is SystemExit
    assert record.exc_value.code == 2
    assert record.object is None
    assert record.err_msg == 'Exception ignored in atexit callback ' + repr(fail)
    assert record.exc_traceback is not None
    events.append('error')
sys.unraisablehook = unraisable
atexit.register(mark)
atexit.register(fail)
atexit._run_exitfuncs()
assert events == ['error', 'mark']
assert atexit._ncallbacks() == 0
class BadRepr:
    def __call__(self):
        raise ValueError('call')
    def __repr__(self):
        raise RuntimeError('repr')
records = []
sys.unraisablehook = lambda record: records.append((record.exc_type, str(record.exc_value), record.err_msg, record.object))
atexit.register(BadRepr())
atexit._run_exitfuncs()
assert records == [(ValueError, 'call', None, None)]
",
    );
}

#[test]
fn callable_validation_and_argument_errors_match_the_oracle() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import atexit
atexit._clear()
for args, keywords, message in [
    ((), {}, 'register() takes at least 1 argument (0 given)'),
    ((), {'func': lambda: None}, 'register() takes at least 1 argument (0 given)'),
    ((42,), {}, 'the first argument must be callable'),
]:
    try:
        atexit.register(*args, **keywords)
    except TypeError as error:
        assert str(error) == message
    else:
        assert False
",
    );
}

#[test]
fn exit_entry_is_safe_before_import_and_does_not_share_state_between_interpreters() {
    let mut unused = support::start(support::config(vm::Driver::Match, false, true));
    builtins::stdlib::atexit::run_exitfuncs(unused.main_context_mut());
    drop(unused);
    let mut interp = interpreter();
    let first = interp.main_context_mut();
    let globals = run(
        first,
        "import atexit\nevents = []\natexit.register(events.append, 'exit')\n",
    );
    support::deep(|| {
        let mut interp = interpreter();
        run(
            interp.main_context_mut(),
            "import atexit\nassert atexit._ncallbacks() == 0\n",
        );
    });
    first.run_exit_hooks();
    let events = value(first, globals, "events");
    assert_eq!(support::repr_of(first, events), "['exit']");
    first.run_exit_hooks();
    assert_eq!(support::repr_of(first, events), "['exit']");
}

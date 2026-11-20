//! `sys.settrace`, `sys.setprofile` and `sys.monitoring` event sequences, and the stdlib
//! tools built on them (`doctest`, `trace`, `bdb`), checked against CPython 3.14.6.
//!
//! Every program asserts its own output: the expected text was recorded by running the same
//! program under the CPython 3.14.6 oracle. Line numbers in the recorded events are those of
//! the program text, which starts on its first line.
//!
//! Budget by design: eight interpreters, one per test (the `doctest` and `bdb` programs on a
//! thread with a larger native stack, since their imports nest deeply). The stdlib programs (`doctest`,
//! `trace`, `bdb`) run unstressed on the `match` driver; the two event-sequence programs run
//! on both drivers; only the small native-only program runs under GC stress.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern};
use vm::{call, function};

fn interpreter(config: vm::VmConfig, stress: bool) -> Box<vm::Interpreter> {
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    vm.rt.heap_mut().set_stress(gc::Stress::Off);
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    if stress {
        vm.rt.heap_mut().set_stress(gc::Stress::On);
    }
    interp
}

fn run(driver: vm::Driver, stress: bool, source: &str) {
    run_configured(support::config(driver, false, false), stress, source);
}

/// Native stack for the programs that import the large stdlib tools (`doctest` pulls in
/// `pdb`, `asyncio`, `unittest`, `inspect`): nested imports of a debug build need more than
/// the 1 MiB budget of the shared test configuration.
const DEEP_STACK: usize = 32 << 20;

/// [`run`] on a thread with a [`DEEP_STACK`] native stack and half of it as the budget.
fn run_deep(source: &'static str) {
    std::thread::Builder::new()
        .stack_size(DEEP_STACK)
        .spawn(move || {
            let config = vm::VmConfig {
                native_stack_bytes: DEEP_STACK / 2,
                ..support::config(vm::Driver::Match, false, false)
            };
            run_configured(config, false, source);
        })
        .expect("test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

fn run_configured(config: vm::VmConfig, stress: bool, source: &str) {
    let mut interp = interpreter(config, stress);
    let vm = interp.main_context_mut();
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        "/tracing-tests.py",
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
    call::run_with_locals(vm, function, namespace)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

/// Recorded with the CPython 3.14.6 oracle.
const SETTRACE_SETPROFILE: &str = r#"import io, sys; _buffer = io.StringIO(); _stdout, sys.stdout = sys.stdout, _buffer
import sys
log = []
def tr(frame, event, arg):
    if event == 'exception':
        arg = (arg[0].__name__, str(arg[1]))
    elif event != 'return':
        arg = None
    log.append(('T', frame.f_code.co_name, event, frame.f_lineno, arg))
    return tr
def pr(frame, event, arg):
    if event.startswith('c_'):
        arg = arg.__name__
    elif event != 'return':
        arg = None
    log.append(('P', frame.f_code.co_name, event, arg))
def gen(n):
    for i in range(n):
        yield i
def f(x):
    y = x + 1
    try: raise ValueError(y)
    except ValueError:
        y += 1
    return len([y])
def g():
    total = sum(gen(2))
    try: h()
    except KeyError:
        total += 1
    return f(total)
def h():
    {}['k']
sys.settrace(tr)
sys.setprofile(pr)
g()
sys.settrace(None)
sys.setprofile(None)
for entry in log:
    print(entry)
sys.stdout = _stdout
EXPECTED = r'''('T', 'g', 'call', 26, None)
('P', 'g', 'call', None)
('T', 'g', 'line', 27, None)
('P', 'g', 'c_call', 'sum')
('T', 'gen', 'call', 17, None)
('P', 'gen', 'call', None)
('T', 'gen', 'line', 18, None)
('T', 'gen', 'line', 19, None)
('T', 'gen', 'return', 19, 0)
('P', 'gen', 'return', 0)
('T', 'gen', 'call', 19, None)
('P', 'gen', 'call', None)
('T', 'gen', 'line', 18, None)
('T', 'gen', 'line', 19, None)
('T', 'gen', 'return', 19, 1)
('P', 'gen', 'return', 1)
('T', 'gen', 'call', 19, None)
('P', 'gen', 'call', None)
('T', 'gen', 'line', 18, None)
('T', 'gen', 'return', 18, None)
('P', 'gen', 'return', None)
('P', 'g', 'c_return', 'sum')
('T', 'g', 'line', 28, None)
('T', 'h', 'call', 32, None)
('P', 'h', 'call', None)
('T', 'h', 'line', 33, None)
('T', 'h', 'exception', 33, ('KeyError', "'k'"))
('T', 'h', 'return', 33, None)
('P', 'h', 'return', None)
('T', 'g', 'exception', 28, ('KeyError', "'k'"))
('T', 'g', 'line', 29, None)
('T', 'g', 'line', 30, None)
('T', 'g', 'line', 31, None)
('T', 'f', 'call', 20, None)
('P', 'f', 'call', None)
('T', 'f', 'line', 21, None)
('T', 'f', 'line', 22, None)
('T', 'f', 'exception', 22, ('ValueError', '3'))
('T', 'f', 'line', 23, None)
('T', 'f', 'line', 24, None)
('T', 'f', 'line', 25, None)
('P', 'f', 'c_call', 'len')
('P', 'f', 'c_return', 'len')
('T', 'f', 'return', 25, 1)
('P', 'f', 'return', 1)
('T', 'g', 'return', 31, 1)
('P', 'g', 'return', 1)
('P', '<module>', 'c_call', 'settrace')
('P', '<module>', 'c_return', 'settrace')
('P', '<module>', 'c_call', 'setprofile')
'''
assert _buffer.getvalue() == EXPECTED, _buffer.getvalue()
"#;

#[test]
fn settrace_and_setprofile_events_match_cpython_match() {
    run(vm::Driver::Match, false, SETTRACE_SETPROFILE);
}

#[test]
fn settrace_and_setprofile_events_match_cpython_threaded() {
    run(vm::Driver::Threaded, false, SETTRACE_SETPROFILE);
}

/// Recorded with the CPython 3.14.6 oracle.
const MONITORING: &str = r#"import io, sys; _buffer = io.StringIO(); _stdout, sys.stdout = sys.stdout, _buffer
import sys
m = sys.monitoring
E = m.events
log = []
def name(x):
    if x is m.MISSING:
        return 'MISSING'
    if isinstance(x, BaseException):
        return type(x).__name__
    if isinstance(x, (int, list)) or x is None:
        return x
    return getattr(x, '__name__', '?')
def recorder(event):
    def callback(code, *args):
        if event == 'LINE':
            log.append((event, code.co_name, args[0]))
        else:
            log.append((event, code.co_name, *[name(a) for a in args[1:]]))
    return callback
m.use_tool_id(3, 'recorder')
watched = ['PY_START', 'PY_RESUME', 'PY_RETURN', 'PY_YIELD', 'CALL', 'C_RETURN',
           'C_RAISE', 'LINE', 'RAISE', 'EXCEPTION_HANDLED', 'PY_UNWIND']
for event in watched:
    m.register_callback(3, getattr(E, event), recorder(event))
mask = 0
for event in watched:
    if event not in ('C_RETURN', 'C_RAISE'):
        mask |= getattr(E, event)
def gen(n):
    for i in range(n):
        yield i * 10
def h():
    {}['k']
def g():
    total = sum(gen(2))
    try: h()
    except KeyError:
        total += 1
    try: divmod(1, 0)
    except ZeroDivisionError:
        total += 2
    return total
m.set_events(3, mask)
g()
m.set_events(3, 0)
for entry in log:
    print(entry)
print(m.get_tool(3), m.get_events(3), m._all_events())
def check(text):
    try:
        print(text, '->', eval(text))
    except Exception as e:
        print(text, '!!', type(e).__name__, e)
for text in ["m.use_tool_id(6, 'x')", "m.use_tool_id(3, 'again')", "m.use_tool_id(0, 1)",
             "m.set_events(4, E.LINE)", "m.set_events(3, E.C_RETURN)",
             "m.set_events(3, E.CALL | E.C_RETURN)", "m.set_events(3, 1 << 30)",
             "m.set_local_events(3, g.__code__, E.RAISE)", "m.set_local_events(3, 5, E.LINE)",
             "m.register_callback(3, E.LINE | E.CALL, print)", "m.set_events(3, E.BRANCH)",
             "m.get_events(3)", "m.set_events(3, E.CALL | E.C_RETURN | E.C_RAISE)",
             "m.get_events(3)", "m.set_events(3, 0)", "m.set_local_events(3, g.__code__, E.LINE)",
             "m.get_local_events(3, g.__code__)", "m.set_local_events(3, g.__code__, 0)",
             "m.free_tool_id(3)", "m.get_tool(3)", "m.set_events(3, E.LINE)"]:
    check(text)
count = [0]
def line_once(code, line):
    count[0] += 1
    return m.DISABLE
def loop():
    total = 0
    for i in range(3):
        total += i
    return total
m.use_tool_id(1, 'cover')
m.register_callback(1, E.LINE, line_once)
m.set_local_events(1, loop.__code__, E.LINE)
loop(); loop()
print(count)
m.restart_events()
loop()
print(count)
m.set_local_events(1, loop.__code__, 0)
m.free_tool_id(1)
print(type(m).__name__, m.__name__, type(E).__name__, m.DEBUGGER_ID, m.COVERAGE_ID, m.PROFILER_ID, m.OPTIMIZER_ID)
sys.stdout = _stdout
EXPECTED = r'''('LINE', '<module>', 45)
('CALL', '<module>', 'g', 'MISSING')
('PY_START', 'g')
('LINE', 'g', 36)
('CALL', 'g', 'gen', 2)
('CALL', 'g', 'sum', 'gen')
('PY_START', 'gen')
('LINE', 'gen', 31)
('CALL', 'gen', 'range', 2)
('C_RETURN', 'gen', 'range', 2)
('LINE', 'gen', 32)
('PY_YIELD', 'gen', 0)
('PY_RESUME', 'gen')
('LINE', 'gen', 31)
('LINE', 'gen', 32)
('PY_YIELD', 'gen', 10)
('PY_RESUME', 'gen')
('LINE', 'gen', 31)
('PY_RETURN', 'gen', None)
('C_RETURN', 'g', 'sum', 'gen')
('LINE', 'g', 37)
('CALL', 'g', 'h', 'MISSING')
('PY_START', 'h')
('LINE', 'h', 34)
('RAISE', 'h', 'KeyError')
('PY_UNWIND', 'h', 'KeyError')
('RAISE', 'g', 'KeyError')
('EXCEPTION_HANDLED', 'g', 'KeyError')
('LINE', 'g', 38)
('LINE', 'g', 39)
('LINE', 'g', 40)
('CALL', 'g', 'divmod', 1)
('C_RAISE', 'g', 'divmod', 1)
('RAISE', 'g', 'ZeroDivisionError')
('EXCEPTION_HANDLED', 'g', 'ZeroDivisionError')
('LINE', 'g', 41)
('LINE', 'g', 42)
('LINE', 'g', 43)
('PY_RETURN', 'g', 13)
('LINE', '<module>', 46)
('CALL', '<module>', 'set_events', 3)
recorder 0 {}
m.use_tool_id(6, 'x') !! ValueError invalid tool 6 (must be between 0 and 5)
m.use_tool_id(3, 'again') !! ValueError tool 3 is already in use
m.use_tool_id(0, 1) !! ValueError tool name must be a str
m.set_events(4, E.LINE) !! ValueError tool 4 is not in use
m.set_events(3, E.C_RETURN) !! ValueError cannot set C_RETURN or C_RAISE events independently
m.set_events(3, E.CALL | E.C_RETURN) !! ValueError cannot set C_RETURN or C_RAISE events independently
m.set_events(3, 1 << 30) !! ValueError invalid event set 0x40000000
m.set_local_events(3, g.__code__, E.RAISE) !! ValueError invalid local event set 0x800
m.set_local_events(3, 5, E.LINE) !! TypeError code must be a code object
m.register_callback(3, E.LINE | E.CALL, print) !! ValueError The callback can only be set for one event at a time
m.set_events(3, E.BRANCH) -> None
m.get_events(3) -> 768
m.set_events(3, E.CALL | E.C_RETURN | E.C_RAISE) -> None
m.get_events(3) -> 16
m.set_events(3, 0) -> None
m.set_local_events(3, g.__code__, E.LINE) -> None
m.get_local_events(3, g.__code__) -> 32
m.set_local_events(3, g.__code__, 0) -> None
m.free_tool_id(3) -> None
m.get_tool(3) -> None
m.set_events(3, E.LINE) !! ValueError tool 3 is not in use
[5]
[10]
module sys.monitoring SimpleNamespace 0 1 2 5
'''
assert _buffer.getvalue() == EXPECTED, _buffer.getvalue()
"#;

#[test]
fn monitoring_events_and_api_match_cpython_match() {
    run(vm::Driver::Match, false, MONITORING);
}

#[test]
fn monitoring_events_and_api_match_cpython_threaded() {
    run(vm::Driver::Threaded, false, MONITORING);
}

/// Recorded with the CPython 3.14.6 oracle.
const DOCTEST: &str = r#"import io, sys; _buffer = io.StringIO(); _stdout, sys.stdout = sys.stdout, _buffer
import doctest, types
source = '''
def double(x):
    """Return twice x.

    >>> double(2)
    4
    >>> [double(i) for i in range(3)]
    [0, 2, 4]
    """
    return x * 2
'''
module = types.ModuleType('tiny')
exec(source, module.__dict__)
print(doctest.testmod(module))
sys.stdout = _stdout
EXPECTED = r'''TestResults(failed=0, attempted=2)
'''
assert _buffer.getvalue() == EXPECTED, _buffer.getvalue()
"#;

#[test]
fn doctest_testmod_runs() {
    run_deep(DOCTEST);
}

/// Recorded with the CPython 3.14.6 oracle.
const TRACE_COUNTS: &str = r"import io, sys; _buffer = io.StringIO(); _stdout, sys.stdout = sys.stdout, _buffer
import sys, trace
__file__ = '/tracing-tests.py'
def work(n):
    total = 0
    for i in range(n):
        total += i
        total += 1
    return total
tracer = trace.Trace(count=1, trace=0)
print(tracer.runfunc(work, 3))
first = work.__code__.co_firstlineno
counts = tracer.results().counts
print(sorted((line - first, count) for (path, line), count in counts.items() if path == work.__code__.co_filename))
print(sys.gettrace())
sys.stdout = _stdout
EXPECTED = r'''6
[(1, 1), (2, 4), (3, 3), (4, 3), (5, 1)]
None
'''
assert _buffer.getvalue() == EXPECTED, _buffer.getvalue()
";

#[test]
fn trace_module_counts_lines() {
    run(vm::Driver::Match, false, TRACE_COUNTS);
}

/// Recorded with the CPython 3.14.6 oracle.
const BDB_STEPPING: &str = r"import io, sys; _buffer = io.StringIO(); _stdout, sys.stdout = sys.stdout, _buffer
import bdb, sys
def work():
    a = 1
    b = a + 1
    c = b * 3
    d = c - 1
    return d
class Stepper(bdb.Bdb):
    def __init__(self):
        super().__init__()
        self.seen = []
    def user_call(self, frame, args):
        self.seen.append(('call', frame.f_code.co_name, frame.f_lineno - work.__code__.co_firstlineno))
    def user_line(self, frame):
        self.seen.append(('line', frame.f_code.co_name, frame.f_lineno - work.__code__.co_firstlineno, sorted(frame.f_locals)))
        if len(self.seen) < 4:
            self.set_step()
        else:
            self.set_continue()
    def user_return(self, frame, value):
        self.seen.append(('return', frame.f_code.co_name, value))
stepper = Stepper()
print(stepper.runcall(work))
for entry in stepper.seen:
    print(entry)
print(sys.gettrace())
sys.stdout = _stdout
EXPECTED = r'''5
('line', 'work', 1, [])
('line', 'work', 2, ['a'])
('line', 'work', 3, ['a', 'b'])
('line', 'work', 4, ['a', 'b', 'c'])
None
'''
assert _buffer.getvalue() == EXPECTED, _buffer.getvalue()
";

#[test]
fn bdb_steps_over_three_lines() {
    run_deep(BDB_STEPPING);
}

/// A small native-only program (no Python stdlib imports), run under GC stress.
const STRESSED: &str = r"import sys
events = []
def local(frame, event, arg):
    events.append((event, frame.f_lineno, arg if event == 'return' else None))
    return local
def tracer(frame, event, arg):
    events.append((event, frame.f_code.co_name))
    return local
def square(x):
    y = x * x
    return [y, str(y)]
sys.settrace(tracer)
square(7)
sys.settrace(None)
monitoring = sys.monitoring
monitoring.use_tool_id(2, 'stress')
seen = []
monitoring.register_callback(2, monitoring.events.PY_RETURN, lambda code, offset, value: seen.append((code.co_name, value)))
monitoring.register_callback(2, monitoring.events.CALL, lambda code, offset, callable, arg0: seen.append(callable.__name__))
monitoring.set_events(2, monitoring.events.PY_RETURN | monitoring.events.CALL)
square(3)
monitoring.set_events(2, 0)
monitoring.free_tool_id(2)
assert events == [('call', 'square'), ('line', 10, None), ('line', 11, None), ('return', 11, [49, '49'])], events
assert seen == ['square', 'str', ('square', [9, '9']), 'set_events'], seen
";

#[test]
fn tracing_roots_under_gc_stress() {
    run(vm::Driver::Match, true, STRESSED);
}

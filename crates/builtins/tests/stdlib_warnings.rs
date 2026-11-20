//! Warning tests use the unchanged stdlib warnings.py/_`py_warnings.py` and their native dependencies.
//!
//! Budget by design (not timed here): 26 normally bootstrapped Match interpreters
//! across 24 tests (one isolated PTY child; three startup-policy VMs in one test).
//! Only the native rooting program is stressed: 2 `warn_explicit` calls and 1 bool
//! inversion, after normal _contextvars setup. All source/code preparation and
//! Python stdlib imports are unstressed. No driver/step-reenter matrix is repeated.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use objects::dict::{self, Dict};
use objects::{BuiltinType, Exc, Gc, intern};
use vm::{VmThread, call, function};

fn interpreter() -> Box<vm::Interpreter> {
    interpreter_with_options(&builtins::InstallOptions::default())
}

fn interpreter_with_options(options: &builtins::InstallOptions) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    vm.rt.heap_mut().set_stress(gc::Stress::Off);
    builtins::install_with_options(vm, options)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    run_with_stress(vm, source, gc::Stress::Off);
}

fn run_with_stress(vm: &mut VmThread, source: &str, stress: gc::Stress) {
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        "/warnings-tests.py",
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

#[test]
fn native_warning_rooting_without_python_stdlib_imports() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // _warnings needs this native dependency; do not stress unrelated initialization.
    run(vm, "import _contextvars\n");
    run_with_stress(
        vm,
        r"
import _warnings as native
native.filters[:] = [('error', None, Warning, None, 0)]
class DynamicWarning(UserWarning):
    def __str__(self):
        return ''.join(('root', 'ed'))
for _ in range(2):
    registry = {}
    try:
        native.warn_explicit(DynamicWarning('payload'), UserWarning, 'rooting.py', 5, registry=registry)
    except DynamicWarning as error:
        assert str(error) == 'rooted'
        assert error.args == ('payload',)
        assert type(registry['version']) is int
    else:
        raise AssertionError('warning error filter must raise')
try:
    ~True
except DeprecationWarning as error:
    assert error.args and isinstance(error.args[0], str)
else:
    raise AssertionError('objects warning hook must obey the native error filter')
native._acquire_lock()
native._filters_mutated_lock_held()
native._release_lock()
",
        gc::Stress::On,
    );
}

const OBJECT_WARNING_CASES: &str = r#"
cases = [
    ('~True', DeprecationWarning, "Bitwise inversion '~' on bool is deprecated and will be removed in Python 3.16. This returns the bitwise inversion of the underlying int object and is usually not what you expect from negating a bool. Use the 'not' operator for boolean negation or ~int(x) if you really want the bitwise inversion of the underlying int.", 1),
    ('class Index:\n    def __index__(self):\n        return True\n[0, 1][Index()]\n', DeprecationWarning, 'Index.__index__() must return an int, not bool.  The ability to return an instance of a strict subclass of int is deprecated, and may be removed in a future version of Python.', 4),
    ("str(b'abc')", BytesWarning, 'str() on a bytes instance', 1),
]
"#;

#[test]
fn objects_warnings_have_the_triggering_python_location() {
    let mut interp = interpreter_with_options(&builtins::InstallOptions {
        bytes_warning: 1,
        ..builtins::InstallOptions::default()
    });
    let vm = interp.main_context_mut();
    run(
        vm,
        &format!(
            "{OBJECT_WARNING_CASES}\n{}",
            r"
import sys
import warnings
assert sys.flags.bytes_warning == 1
assert sys.warnoptions == ['default::BytesWarning']
with warnings.catch_warnings(record=True) as records:
    warnings.simplefilter('always')
    for index, (source, category, message, line) in enumerate(cases):
        filename = '/objects-warning-' + str(index) + '.py'
        exec(compile(source, filename, 'exec'), {})
    assert len(records) == 3, records
    for index, (source, category, message, line) in enumerate(cases):
        warning = records[index]
        assert warning.category is category, (index, warning.category)
        assert str(warning.message) == message, (index, str(warning.message))
        assert warning.filename == '/objects-warning-' + str(index) + '.py'
        assert warning.lineno == line, (index, warning.lineno)
"
        ),
    );
}

#[test]
fn startup_warning_error_filters_and_bytes_precedence_match_cpython() {
    let mut interp = interpreter_with_options(&builtins::InstallOptions {
        warnoptions: vec!["error".into()],
        ..builtins::InstallOptions::default()
    });
    let vm = interp.main_context_mut();
    run(
        vm,
        &format!(
            "{OBJECT_WARNING_CASES}\n{}",
            r"
import sys
assert sys.warnoptions == ['error']
for index, (source, category, message, line) in enumerate(cases[:2]):
    filename = '/objects-error-' + str(index) + '.py'
    try:
        exec(compile(source, filename, 'exec'), {})
    except category as error:
        assert str(error) == message
        traceback = error.__traceback__
        while traceback.tb_next is not None:
            traceback = traceback.tb_next
        assert traceback.tb_frame.f_code.co_filename == filename
        assert traceback.tb_lineno == line
    else:
        raise AssertionError('-Werror must raise the deprecation warning')
"
        ),
    );
    drop(interp);
    let mut bytes_error = interpreter_with_options(&builtins::InstallOptions {
        bytes_warning: 2,
        ..builtins::InstallOptions::default()
    });
    run(
        bytes_error.main_context_mut(),
        r#"
import sys
assert sys.flags.bytes_warning == 2
assert sys.warnoptions == ['error::BytesWarning']
try:
    exec(compile("str(b'abc')", '/bytes-error.py', 'exec'), {})
except BytesWarning as error:
    assert str(error) == 'str() on a bytes instance'
    traceback = error.__traceback__
    while traceback.tb_next is not None:
        traceback = traceback.tb_next
    assert traceback.tb_frame.f_code.co_filename == '/bytes-error.py'
    assert traceback.tb_lineno == 1
else:
    raise AssertionError('-bb must raise BytesWarning')
"#,
    );
    drop(bytes_error);
    let mut bytes_default = interpreter_with_options(&builtins::InstallOptions {
        bytes_warning: 1,
        warnoptions: vec!["error".into()],
        ..builtins::InstallOptions::default()
    });
    run(
        bytes_default.main_context_mut(),
        r#"
import sys
import warnings
assert sys.warnoptions == ['error', 'default::BytesWarning']
with warnings.catch_warnings(record=True) as records:
    exec(compile("str(b'abc')", '/bytes-default.py', 'exec'), {})
    assert len(records) == 1
    assert records[0].category is BytesWarning
    assert str(records[0].message) == 'str() on a bytes instance'
    assert records[0].filename == '/bytes-default.py'
    assert records[0].lineno == 1
"#,
    );
}

#[test]
fn compile_exec_and_stream_input_audit_payloads_and_rejections() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import sys
import ast
events = []
order = []
blocked = None
mutated_code = None
namespace = {}
def hook(event, args):
    if event in ('compile', 'exec', 'builtins.input', 'builtins.input/result'):
        events.append((event, args))
    if event == 'builtins.input':
        order.append('audit')
    if event == 'exec' and args[0] is mutated_code:
        namespace['__builtins__'] = {'len': lambda value: 42}
    if event == blocked:
        raise RuntimeError('audit blocked')
sys.addaudithook(hook)
code = compile('answer = 1', '/audit.py', 'exec')
assert events == [('compile', (b'answer = 1', '/audit.py'))]
exec(code, namespace)
assert events[-1] == ('exec', (code,))
assert namespace['answer'] == 1
events.clear()
assert eval('  2 + 3', {}) == 5
assert events[0] == ('compile', (b'2 + 3', '<string>'))
assert events[1][0] == 'exec'
assert events[1][1][0].co_filename == '<string>'
tree = ast.parse('answer = 2')
events.clear()
compile(tree, '/audit-ast.py', 'exec')
assert events == [('compile', (tree, None))]
events.clear()
try:
    compile('x =', '/audit-bad.py', 'exec')
except SyntaxError:
    pass
assert events == [('compile', (b'x =', '/audit-bad.py'))]
events.clear()
try:
    compile('\0', '/audit-null.py', 'exec')
except SyntaxError:
    pass
assert events == []
blocked = 'compile'
try:
    compile('x =', '/audit-denied.py', 'exec')
except RuntimeError as error:
    assert str(error) == 'audit blocked'
else:
    raise AssertionError('audit must run before parsing')
blocked = None
denied_code = compile('ran = True', '/audit-exec-denied.py', 'exec')
blocked = 'exec'
destination = {}
try:
    exec(denied_code, destination)
except RuntimeError as error:
    assert str(error) == 'audit blocked'
else:
    raise AssertionError('audit must run before execution')
assert 'ran' not in destination
blocked = None
mutated_code = compile('result = len([])', '/audit-builtins.py', 'exec')
exec(mutated_code, namespace)
assert namespace['result'] == 42
class Reader:
    def readline(self):
        order.append('read')
        return 'answer\n'
class Writer:
    def write(self, value):
        order.append(('write', value))
    def flush(self):
        order.append('flush')
class Prompt:
    def __str__(self):
        order.append('str')
        return 'prompt'
prompt = Prompt()
saved = (sys.stdin, sys.stdout, sys.stderr)
events.clear()
order.clear()
sys.stdin = Reader()
sys.stdout = Writer()
sys.stderr = Writer()
try:
    assert input(prompt) == 'answer'
    assert events == [('builtins.input', (prompt,))]
    assert order == ['audit', 'flush', 'str', ('write', 'prompt'), 'flush', 'read']
    order.clear()
    blocked = 'builtins.input'
    try:
        input(prompt)
    except RuntimeError as error:
        assert str(error) == 'audit blocked'
    else:
        raise AssertionError('input audit rejection must propagate')
    assert order == ['audit']
finally:
    blocked = None
    sys.stdin, sys.stdout, sys.stderr = saved
",
    );
}

#[cfg(unix)]
#[test]
fn input_result_audit_is_terminal_only() {
    const CHILD: &str = "X2_TEST_INPUT_AUDIT_TTY_CHILD";
    if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new("1")) {
        let mut interp = interpreter();
        let vm = interp.main_context_mut();
        run(
            vm,
            r"
import sys
events = []
def hook(event, args):
    if event.startswith('builtins.input'):
        events.append((event, args))
sys.addaudithook(hook)
assert input('audit> ') == 'answer'
assert events == [('builtins.input', ('audit> ',)), ('builtins.input/result', ('answer',))]
print('TTY_AUDIT_OK')
",
        );
        return;
    }
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;
    use std::process::{Command, Stdio};

    let mut master = -1;
    let mut slave = -1;
    // SAFETY: both descriptor pointers are writable; null optional arguments request default tty settings.
    let opened = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: openpty returned two distinct owned descriptors, transferred once into File.
    let (mut master, slave) = unsafe {
        (
            std::fs::File::from_raw_fd(master),
            std::fs::File::from_raw_fd(slave),
        )
    };
    let mut child = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "input_result_audit_is_terminal_only",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::from(slave.try_clone().expect("clone tty stdin")))
        .stdout(Stdio::from(slave.try_clone().expect("clone tty stdout")))
        .stderr(Stdio::from(slave.try_clone().expect("clone tty stderr")))
        .spawn()
        .expect("start isolated tty test");
    drop(slave);
    master.write_all(b"answer\n").expect("feed tty input");
    let mut output = Vec::new();
    if let Err(error) = master.read_to_end(&mut output) {
        assert_eq!(error.raw_os_error(), Some(libc::EIO), "read tty: {error}");
    }
    let status = child.wait().expect("wait for tty test");
    let output = String::from_utf8_lossy(&output);
    assert!(status.success(), "{output}");
    assert!(output.contains("TTY_AUDIT_OK"), "{output}");
}

#[test]
fn native_surface_defaults_and_recursive_lock() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _warnings as native
assert sorted(vars(native)) == ['__doc__', '__loader__', '__name__', '__package__', '__spec__', '_acquire_lock', '_defaultaction', '_filters_mutated_lock_held', '_onceregistry', '_release_lock', '_warnings_context', 'filters', 'warn', 'warn_explicit']
assert native._defaultaction == 'default'
assert native._onceregistry == {}
assert native.filters == [('default', None, DeprecationWarning, '__main__', 0), ('ignore', None, DeprecationWarning, None, 0), ('ignore', None, PendingDeprecationWarning, None, 0), ('ignore', None, ImportWarning, None, 0), ('ignore', None, ResourceWarning, None, 0)]
assert native._warnings_context.name == '_warnings_context'
for function, message in [(native._release_lock, 'cannot release un-acquired lock'), (native._filters_mutated_lock_held, 'warnings lock is not held')]:
    try:
        function()
    except RuntimeError as error:
        assert str(error) == message
    else:
        raise AssertionError('lock error expected')
native._acquire_lock()
native._acquire_lock()
native._filters_mutated_lock_held()
native._release_lock()
native._release_lock()
",
    );
}

#[test]
fn native_module_reimport_preserves_interpreter_warning_state() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _warnings as first
import sys
first._acquire_lock()
first._filters_mutated_lock_held()
first._release_lock()
del sys.modules['_warnings']
import _warnings as second
assert first is not second
assert first.filters is second.filters
assert first._onceregistry is second._onceregistry
assert first._warnings_context is second._warnings_context
",
    );
}

#[test]
fn registry_actions_follow_native_once_and_module_semantics() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import warnings
import _warnings as native
for action, expected in [('default', 2), ('module', 1), ('once', 1), ('always', 3), ('all', 3), ('ignore', 0)]:
    with warnings.catch_warnings(record=True) as log:
        warnings.simplefilter(action)
        registry = {}
        for line in [1, 1, 2]:
            native.warn_explicit('same', UserWarning, 'sample.py', line, registry=registry)
        assert len(log) == expected
        if action in ('module', 'once'):
            assert registry[('same', UserWarning)] is True
with warnings.catch_warnings(record=True) as log:
    warnings.simplefilter('once')
    first = {}
    second = {}
    for registry in [first, first, second, second, None, None]:
        native.warn_explicit('once message', UserWarning, 'sample.py', 1, registry=registry)
    assert len(log) == 3
with warnings.catch_warnings(record=True) as log:
    warnings.simplefilter('default')
    registry = {'version': False, 'old': 1}
    native.warn_explicit('version', UserWarning, 'sample.py', 2, registry=registry)
    assert 'old' not in registry
    assert type(registry['version']) is int
    warnings.simplefilter('always')
    native.warn_explicit('version', UserWarning, 'sample.py', 2, registry=registry)
    assert len(log) == 2
",
    );
}

#[test]
fn warning_instances_categories_and_validation_errors() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import warnings
import _warnings as native
with warnings.catch_warnings(record=True) as log:
    warnings.simplefilter('always')
    message = DeprecationWarning('instance')
    native.warn(message, category=UserWarning)
    assert log[0].message is message
    assert log[0].category is DeprecationWarning
    native.warn_explicit('ignored', UserWarning, 'sample.py', 1, module=None, registry=object())
    assert len(log) == 1
cases = [
    (lambda: native.warn(), "warn() missing required argument 'message' (pos 1)"),
    (lambda: native.warn('x', int), "category must be a Warning subclass, not class 'int'"),
    (lambda: native.warn('x', 'int'), "category must be a Warning subclass, not 'str'"),
    (lambda: native.warn('x', stacklevel=None), "'NoneType' object cannot be interpreted as an integer"),
    (lambda: native.warn('x', skip_file_prefixes=[]), "warn() argument 'skip_file_prefixes' must be tuple, not list"),
    (lambda: native.warn('x', skip_file_prefixes=(1,)), "Found non-str 'int' in skip_file_prefixes."),
    (lambda: native.warn_explicit('x', UserWarning, 1, 1), "warn_explicit() argument 'filename' must be str, not int"),
    (lambda: native.warn_explicit('x', UserWarning, 'x', 1, registry=1), "'registry' must be a dict or None"),
    (lambda: native.warn_explicit('x', UserWarning, 'x', 1, module_globals=[]), 'module_globals must be a dict or a frozendict, not list'),
]
for function, message in cases:
    try:
        function()
    except TypeError as error:
        assert str(error) == message
    else:
        raise AssertionError('TypeError expected')
with warnings.catch_warnings():
    warnings.simplefilter('error', RuntimeWarning)
    try:
        native.warn('raised', RuntimeWarning)
    except RuntimeWarning as error:
        assert str(error) == 'raised'
    else:
        raise AssertionError('RuntimeWarning expected')
"#,
    );
}

#[test]
fn stacklevel_and_skip_prefixes_select_the_external_frame() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import warnings
import _warnings as native
namespace = {'native': native, '__name__': 'helper'}
exec(compile("def inner():\n    native.warn('stack', stacklevel=2)\ndef outer():\n    inner()\n", '/helper.py', 'exec'), namespace)
with warnings.catch_warnings(record=True) as log:
    warnings.simplefilter('always')
    namespace['outer']()
    assert log[0].filename == '/helper.py'
    assert log[0].lineno == 4
exec(compile("def helper():\n    native.warn('skip', skip_file_prefixes=('/skip/',))\n", '/skip/helper.py', 'exec'), namespace)
with warnings.catch_warnings(record=True) as log:
    warnings.simplefilter('always')
    namespace['helper']()
    assert log[0].filename == '/warnings-tests.py'
    native.warn('too deep', stacklevel=1000)
    assert log[1].filename == '<sys>'
    assert log[1].lineno == 0
assert '__warningregistry__' in namespace
"#,
    );
}

#[test]
fn filter_callbacks_are_reentrant_and_regex_filters_work() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import warnings
import _warnings as native
with warnings.catch_warnings(record=True) as log:
    events = []
    class Pattern:
        def match(self, text):
            events.append(text)
            warnings.filters[:] = []
            return True
    warnings.filters[:] = [('always', Pattern(), Warning, None, 0)]
    native.warn_explicit('changed list', UserWarning, 'sample.py', 1)
    assert events == ['changed list']
    assert len(log) == 1
with warnings.catch_warnings(record=True) as log:
    warnings.filterwarnings('error', message='cAsE', category=UserWarning, module=r'^pkg\.', lineno=4)
    native.warn_explicit('different', UserWarning, 'sample.py', 4, module='pkg.child')
    try:
        native.warn_explicit('CASE matches', UserWarning, 'sample.py', 4, module='pkg.child')
    except UserWarning as error:
        assert str(error) == 'CASE matches'
    else:
        raise AssertionError('filter should raise')
    assert len(log) == 1
",
    );
}

#[test]
fn malformed_filters_and_registry_subclasses_use_native_validation() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import warnings
import _warnings as native
class Registry(dict):
    def clear(self):
        raise AssertionError('must bypass subclass override')
with warnings.catch_warnings(record=True) as log:
    warnings.simplefilter('always')
    registry = Registry(version=False, obsolete=True)
    native.warn_explicit('subclass', UserWarning, 'x', 1, registry=registry)
    assert 'obsolete' not in registry
    assert len(log) == 1
for filters, exception, message in [
    ([()], ValueError, "warnings.filters item 0 isn't a 5-tuple"),
    ([(1, None, Warning, None, 0)], TypeError, "action must be a string, not 'int'"),
]:
    with warnings.catch_warnings():
        warnings.filters[:] = filters
        try:
            native.warn_explicit('bad', UserWarning, 'x', 1)
        except exception as error:
            assert str(error) == message
        else:
            raise AssertionError('filter validation error expected')
with warnings.catch_warnings(record=True):
    events = []
    class Pattern:
        def __init__(self, name, result):
            self.name = name
            self.result = result
        def match(self, value):
            events.append(self.name)
            return self.result
    warnings.filters[:] = [('always', Pattern('message', False), Warning, Pattern('module', True), 0)]
    native.warn_explicit('message', UserWarning, 'x', 1)
    assert events == ['message', 'module']
"#,
    );
}

#[test]
fn context_filters_and_recording_share_the_native_contextvar() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import warnings
import _warnings as native
class Context:
    def __init__(self, filters):
        self._filters = filters
context = Context([('ignore', None, Warning, None, 0)])
with warnings.catch_warnings(record=True) as log:
    warnings.simplefilter('always')
    token = native._warnings_context.set(context)
    try:
        native.warn('context ignored')
    finally:
        native._warnings_context.reset(token)
    native.warn('global shown')
    assert len(log) == 1
    assert str(log[0].message) == 'global shown'
context = Context(1)
token = native._warnings_context.set(context)
try:
    try:
        native.warn('bad context')
    except ValueError as error:
        assert str(error) == '_filters of warnings._warnings_context must be a list'
    else:
        raise AssertionError('ValueError expected')
finally:
    native._warnings_context.reset(token)
",
    );
}

#[test]
fn default_stderr_format_and_showwarning_replacement() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import warnings
import _warnings as native
import sys
class Output:
    def __init__(self):
        self.parts = []
    def write(self, text):
        self.parts.append(text)
saved = sys.stderr
output = Output()
with warnings.catch_warnings():
    warnings.simplefilter('always')
    sys.stderr = output
    try:
        native.warn_explicit('shown', UserWarning, 'missing-warning-file.py', 7)
    finally:
        sys.stderr = saved
assert ''.join(output.parts) == 'missing-warning-file.py:7: UserWarning: shown\n'
with warnings.catch_warnings():
    warnings.simplefilter('always')
    captured = []
    def showwarning(*args):
        captured.append(args)
    warnings.showwarning = showwarning
    native.warn_explicit('hook', UserWarning, 'sample.py', 8)
    assert str(captured[0][0]) == 'hook'
    assert captured[0][1:] == (UserWarning, 'sample.py', 8, None, None)
",
    );
}

#[test]
fn sys_records_use_structseq_and_native_names_follow_the_table() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import sys
assert len(sys.flags) == 18
assert type(sys.flags).n_fields == 22
assert type(sys.flags).n_sequence_fields == 18
assert sys.flags.gil == 1
assert sys.flags.thread_inherit_context == 0
assert sys.flags.context_aware_warnings == 0
assert sys.flags.lazy_imports == -1
assert sys.warnoptions == []
for record in [sys.version_info, sys.flags, sys.float_info, sys.int_info, sys.hash_info, sys.thread_info]:
    assert isinstance(record, tuple)
    assert type(record).n_unnamed_fields == 0
for record in [sys.version_info, sys.flags]:
    try:
        type(record)(tuple(record))
    except TypeError as error:
        assert str(error) == "cannot create 'sys." + type(record).__name__ + "' instances"
    else:
        raise AssertionError('constructor should be disabled: ' + type(record).__name__)
for record in [sys.float_info, sys.int_info, sys.hash_info, sys.thread_info]:
    assert type(record)(tuple(record)) == record
assert sys.thread_info == ('pthread', 'pymutex', None)
assert '_warnings' in sys.builtin_module_names
assert 'warnings' not in sys.builtin_module_names
assert tuple(sorted(set(sys.builtin_module_names))) == sys.builtin_module_names
"#,
    );
}

#[test]
fn sys_configuration_and_size_validation_use_real_runtime_state() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import sys
assert sys.getfilesystemencoding() == 'utf-8'
assert sys.getfilesystemencodeerrors() == 'surrogateescape'
assert sys.getswitchinterval() == 0.005
try:
    sys.setswitchinterval(0.0000015)
    assert sys.getswitchinterval() == 0.000001
    try:
        sys.setswitchinterval(0)
    except ValueError as error:
        assert str(error) == 'switch interval must be strictly positive'
    else:
        raise AssertionError('ValueError expected')
finally:
    sys.setswitchinterval(0.005)
previous = sys.get_int_max_str_digits()
try:
    sys.set_int_max_str_digits(maxdigits=640)
    assert sys.get_int_max_str_digits() == 640
    try:
        str(10 ** 640)
    except ValueError as error:
        assert 'Exceeds the limit (640 digits)' in str(error)
    else:
        raise AssertionError('int conversion must use configured limit')
    sys.set_int_max_str_digits(0)
    assert len(str(10 ** 640)) == 641
finally:
    sys.set_int_max_str_digits(previous)
class NonInteger:
    def __sizeof__(self):
        return None
class Negative:
    def __sizeof__(self):
        return -1
assert sys.getsizeof(NonInteger(), default='fallback') == 'fallback'
try:
    sys.getsizeof(NonInteger())
except TypeError as error:
    assert str(error) == 'an integer is required'
else:
    raise AssertionError('TypeError expected')
try:
    sys.getsizeof(Negative(), 'fallback')
except ValueError as error:
    assert str(error) == '__sizeof__() should return >= 0'
else:
    raise AssertionError('ValueError expected')
assert sys.gettrace() is None
assert sys.getprofile() is None
assert sys.is_finalizing() is False
try:
    sys.activate_stack_trampoline('perf')
except ValueError as error:
    assert str(error) == 'perf trampoline not available'
else:
    raise AssertionError('unavailable perf backend must be rejected')
assert not sys.is_stack_trampoline_active()
sys.deactivate_stack_trampoline()
",
    );
}

#[test]
fn sys_asyncgen_hooks_and_audit_callbacks_are_live_objects() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import sys
saved = sys.get_asyncgen_hooks()
assert tuple(saved) == (None, None)
assert repr(saved) == 'asyncgen_hooks(firstiter=None, finalizer=None)'
def firstiter(generator):
    pass
def finalizer(generator):
    pass
try:
    sys.set_asyncgen_hooks(firstiter=firstiter)
    assert sys.get_asyncgen_hooks().firstiter is firstiter
    assert sys.get_asyncgen_hooks().finalizer is None
    sys.set_asyncgen_hooks(finalizer=finalizer)
    assert tuple(sys.get_asyncgen_hooks()) == (firstiter, finalizer)
    try:
        sys.set_asyncgen_hooks(firstiter=1)
    except TypeError as error:
        assert str(error) == 'callable firstiter expected, got int'
    else:
        raise AssertionError('TypeError expected')
finally:
    sys.set_asyncgen_hooks(*saved)
events = []
def audit_hook(event, args):
    if event == 'sys.addaudithook':
        raise ValueError('refuse another hook')
    if event.startswith('test.'):
        events.append((event, args))
    if event == 'test.blocked':
        raise RuntimeError('blocked')
sys.addaudithook(audit_hook)
sys.audit('test.event', 1, {'key': 2})
assert events == [('test.event', (1, {'key': 2}))]
try:
    sys.audit('test.blocked')
except RuntimeError as error:
    assert str(error) == 'blocked'
else:
    raise AssertionError('audit callback must be able to reject events')
sys.addaudithook(lambda *args: events.append(('unwanted', args)))
sys.audit('test.last')
assert events[-1] == ('test.last', ())
assert not any(event[0] == 'unwanted' for event in events)
",
    );
}

#[test]
fn sys_installation_paths_and_approved_runtime_differences() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import sys
assert sys.implementation.name == 'x2', sys.implementation.name
assert sys._stdlib_dir == sys.prefix + '/lib/python3.15', (sys._stdlib_dir, sys.prefix)
assert sys.prefix == sys.base_prefix == sys.exec_prefix == sys.base_exec_prefix, (sys.prefix, sys.base_prefix, sys.exec_prefix, sys.base_exec_prefix)
assert sys.platlibdir == 'lib', sys.platlibdir
assert isinstance(sys.executable, str) and sys.executable, sys.executable
assert sys._base_executable == sys.executable, (sys._base_executable, sys.executable)
assert isinstance(sys.orig_argv, list) and sys.orig_argv, sys.orig_argv
# An embedded interpreter only reads the code cache (ADR 0033); the command line sets the
# flag from -B / PYTHONDONTWRITEBYTECODE.
assert sys.dont_write_bytecode is True, sys.dont_write_bytecode
assert sys.pycache_prefix is None, sys.pycache_prefix
assert isinstance(sys.meta_path, list), sys.meta_path
assert isinstance(sys.path_hooks, list), sys.path_hooks
assert isinstance(sys.path_importer_cache, dict), type(sys.path_importer_cache)
assert isinstance(sys.stdlib_module_names, frozenset), type(sys.stdlib_module_names)
assert {'sys', 'os', 'warnings', '_warnings', 'typing'} <= sys.stdlib_module_names
assert sys.api_version == 1013, sys.api_version
assert sys.abiflags == '', sys.abiflags
assert sys.float_repr_style == 'short', sys.float_repr_style
assert sys.getunicodeinternedsize() > 0, sys.getunicodeinternedsize()
assert sys.getunicodeinternedsize(_only_immortal=True) == 0
assert sys.is_remote_debug_enabled() is False
# An embedded interpreter runs no debugging listener and refuses to send scripts (ADR 0122).
try:
    sys.remote_exec(1, '/')
except RuntimeError as e:
    assert str(e) == 'Remote debugging is not enabled', e
else:
    raise AssertionError('remote_exec without remote debugging')
# No reference counts (ADR 0047): immortal objects report CPython 3.15's immortal count.
immortal = 3221225472
for value in [None, True, False, Ellipsis, NotImplemented, -5, 0, 256, (), '', 'x', b'', int, str]:
    assert sys.getrefcount(value) == immortal, value
    assert sys._is_immortal(value) is True, value
x = object()
assert sys.getrefcount(x) == 2 and sys._is_immortal(x) is False
assert sys._is_immortal(10 ** 30) is False and sys._is_immortal(chr(1000)) is False
assert sys._is_immortal(sys.intern(''.join(['ab', 'cd']))) is False
for args, message in [((), 'sys.getrefcount() takes exactly one argument (0 given)'),
                      ((1, 2), 'sys.getrefcount() takes exactly one argument (2 given)')]:
    try:
        sys.getrefcount(*args)
    except TypeError as error:
        assert str(error) == message, str(error)
    else:
        raise AssertionError(args)
assert sys.getrefcount.__text_signature__ == '($module, object, /)'
assert isinstance(sys.getallocatedblocks(), int) and sys.getallocatedblocks() > 0
assert sys._clear_internal_caches() is None and sys._debugmallocstats() is None
try:
    sys._dump_tracelets('/nonexistent/out.dot')
except FileNotFoundError as error:
    assert str(error) == "[Errno 2] No such file or directory: '/nonexistent/out.dot'", str(error)
else:
    raise AssertionError('FileNotFoundError expected')
try:
    sys._dump_tracelets(1)
except TypeError as error:
    assert str(error) == 'expected str, bytes or os.PathLike object, not int', str(error)
else:
    raise AssertionError('TypeError expected')
import os, tempfile
graph_path = os.path.join(tempfile.mkdtemp(), 'out.dot')
assert sys._dump_tracelets(outpath=graph_path) is None
with open(graph_path) as graph:
    assert graph.read() == 'digraph ideal {\n\n    rankdir = "LR"\n\n    node [colorscheme=greys9]\n}\n\n'
import _thread, warnings
frames = sys._current_frames()
assert list(frames) == [_thread.get_ident()] and type(next(iter(frames.values()))).__name__ == 'frame'
assert sys._current_exceptions() == {_thread.get_ident(): None}
try:
    raise KeyError(1)
except KeyError as error:
    assert sys._current_exceptions() == {_thread.get_ident(): error}
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    assert sys._clear_type_cache() is None
assert [str(w.message) for w in caught] == ['sys._clear_type_cache() is deprecated and scheduled for removal in a future version. Use sys._clear_internal_caches() instead.']
assert repr(sys._jit) == "<module 'sys._jit'>" and 'sys._jit' not in sys.modules
assert sys._jit.is_available() is True and sys._jit.is_enabled() is False and sys._jit.is_active() is False
assert sys._jit.__doc__ == 'Utilities for observing just-in-time compilation.'
assert sys.getdlopenflags() == 2, sys.getdlopenflags()
sys.setdlopenflags(10)
assert sys.getdlopenflags() == 10
sys.setdlopenflags(2)
for bad, error in [('x', TypeError), (2**40, OverflowError)]:
    try:
        sys.setdlopenflags(bad)
    except error:
        pass
    else:
        raise AssertionError(bad)
for name in ['settrace', 'setprofile', 'monitoring', 'call_tracing']:
    assert hasattr(sys, name), name
class Size:
    def __sizeof__(self):
        return 23
# Approved divergence: x2's __sizeof__ already includes its header, so there is no CPython GC/preheader surcharge.
assert sys.getsizeof(Size()) == 23
"#,
    );
}

#[test]
fn slotted_keyword_only_dataclasses_do_not_keep_instance_descriptors() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
from dataclasses import dataclass
@dataclass(slots=True, kw_only=True)
class Point:
    x: int
point = Point(x=3)
assert repr(point) == 'Point(x=3)'
assert not hasattr(point, '__dict__')
assert Point.__match_args__ == ()
try:
    Point(3)
except TypeError:
    pass
else:
    raise AssertionError('keyword-only argument accepted positionally')
try:
    point.y = 4
except AttributeError:
    pass
else:
    raise AssertionError('slotted instance accepted a new attribute')
",
    );
}

#[test]
fn simple_namespace_construction_comparison_replacement_and_pickle_state() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
from types import SimpleNamespace as Namespace
x = Namespace(a=1, b=2)
y = Namespace(b=2, a=1)
assert repr(x) == 'namespace(a=1, b=2)'
assert x == y
assert x != {'a': 1, 'b': 2}
x.c = 3
del x.a
assert repr(x) == 'namespace(b=2, c=3)'
assert vars(x) == {'b': 2, 'c': 3}
assert repr(Namespace({'x': 1}, y=2)) == 'namespace(x=1, y=2)'
assert repr(Namespace([('a', 1), ('a', 2)])) == 'namespace(a=2)'
try:
    Namespace({1: 2})
except TypeError as error:
    assert str(error) == 'keywords must be strings'
else:
    raise AssertionError('non-string keys must be rejected')
x.__init__({'extra': 4})
assert x.extra == 4 and x.b == 2
copy = x.__replace__(b=5)
assert vars(copy) == {'b': 5, 'c': 3, 'extra': 4}
assert copy is not x and copy.__dict__ is not x.__dict__
reduction = x.__reduce__()
assert reduction[0] is Namespace and reduction[1] == ()
assert reduction[2] is x.__dict__
class Child(Namespace):
    def __init__(self):
        super().__init__(initial=1)
child = Namespace.__new__(Child)
Namespace.__init__(child, old=2)
assert repr(child.__replace__(new=3)) == 'Child(initial=1, old=2, new=3)'
cycle = Namespace()
cycle.self = cycle
assert repr(cycle) == 'namespace(self=namespace(...))'
keys = Namespace()
keys.__dict__[''] = 1
keys.__dict__[1] = 2
keys.x = 3
assert repr(keys) == 'namespace(x=3)'
mutating = Namespace()
class Change:
    def __repr__(self):
        mutating.__dict__.clear()
        mutating.new = 2
        return 'changed'
mutating.a = Change()
mutating.b = 2
assert repr(mutating) == 'namespace(a=changed)'
unicode_key = Namespace({'\ud800': 1})
assert repr(unicode_key) == 'namespace(\ud800=1)'
try:
    hash(x)
except TypeError:
    pass
else:
    raise AssertionError('namespace must be unhashable')
",
    );
}

#[test]
fn compile_ast_bridge_preserves_modes_type_comments_and_validation() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import ast
tree = ast.parse('x = 1', type_comments=True)
assert isinstance(tree, ast.Module)
assert tree.body[0].type_comment is None
assert tree.type_ignores == []
direct = compile('x = 1', '<type comments>', 'exec', ast.PyCF_ONLY_AST | ast.PyCF_TYPE_COMMENTS)
assert direct.body[0].type_comment is None
assert direct.type_ignores == []
assert ast.parse('x = 1 # type: int').body[0].type_comment is None
commented = ast.parse('x = 1 # type: int', type_comments=True)
assert commented.body[0].type_comment == 'int'
ignored = ast.parse('x = 1 # type: ignore[misc]', type_comments=True)
assert [(t.lineno, t.tag) for t in ignored.type_ignores] == [(1, '[misc]')]
try:
    compile('# type: int\nx = 1\n', '<misplaced>', 'exec', ast.PyCF_TYPE_COMMENTS)
except SyntaxError as error:
    assert (error.msg, error.lineno, error.offset) == ('invalid syntax', 1, 9)
else:
    raise AssertionError('a misplaced type comment must be rejected')
namespace = {}
exec(compile(tree, '<AST test>', 'exec'), namespace)
assert namespace['x'] == 1
copy = compile(tree, '<AST copy>', 'exec', ast.PyCF_ONLY_AST)
assert copy is not tree
assert ast.dump(copy) == ast.dump(tree)
try:
    compile(tree, '<wrong mode>', 'eval', ast.PyCF_ONLY_AST)
except TypeError as error:
    assert str(error) == 'expected Expression node, got Module'
else:
    raise AssertionError('mode mismatch must be rejected')
signature = compile('(int, str) -> bool', '<function type>', 'func_type', ast.PyCF_ONLY_AST)
assert isinstance(signature, ast.FunctionType)
try:
    compile('(int) -> bool', '<function type>', 'func_type')
except ValueError as error:
    assert str(error) == "compile() mode 'func_type' requires flag PyCF_ONLY_AST"
else:
    raise AssertionError('func_type requires AST output')
for execute, argument, message in [
    (exec, tree, 'exec() arg 1 must be a string, bytes or code object'),
    (eval, ast.parse('1', mode='eval'), 'eval() arg 1 must be a string, bytes or code object'),
]:
    try:
        execute(argument)
    except TypeError as error:
        assert str(error) == message
    else:
        raise AssertionError('exec/eval reject AST objects')
"#,
    );
}

#[test]
fn exec_top_level_await_warns_without_running_the_coroutine() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import warnings
with warnings.catch_warnings(record=True) as log:
    warnings.simplefilter('always', RuntimeWarning)
    code = compile('await missing_name', '<await test>', 'exec', flags=0x2000)
    assert exec(code, {}) is None
    assert len(log) == 1
    assert log[0].category is RuntimeWarning
    assert str(log[0].message) == "coroutine '<module>' was never awaited"
    assert type(log[0].source).__name__ == 'coroutine', 'warning source must be the coroutine'
    assert log[0].source.cr_code is code, 'warning source must hold the discarded coroutine code'
    log[0].source.close()
"#,
    );
}

#[test]
fn rust_runtime_entry_obeys_python_error_filters() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        "import warnings\nwarnings.simplefilter('error', RuntimeWarning)\n",
    );
    let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
    let result = builtins::stdlib::warnings::warn(vm, category, "runtime warning", 1);
    assert!(result.is_err());
    assert!(vm.rt.pending_matches(Exc::RuntimeWarning));
    assert_eq!(
        support::describe_pending(vm),
        "RuntimeWarning: runtime warning"
    );

    run(
        vm,
        r"
import sys
import warnings
sys._source_warning_records = []
sys._source_warning_show = warnings._showwarnmsg
warnings._showwarnmsg = sys._source_warning_records.append
warnings.simplefilter('always', ResourceWarning)
",
    );
    let member = |vm: &mut VmThread, object: abi::Value, name: &'static str| {
        let key = intern::intern_static(&mut vm.rt, name).expect("attribute name");
        objects::attribute::getattr(&mut vm.rt, object, key)
            .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)))
    };
    let source = dict::new(&mut vm.rt).expect("warning source");
    let category = vm.rt.ty(BuiltinType::ResourceWarning).value(&vm.rt);
    builtins::stdlib::warnings::warn_with_source(vm, category, "unclosed file", 1, source)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    assert!(!vm.rt.is_pending());
    let sys = vm.sys_module();
    let records = member(vm, sys, "_source_warning_records");
    let records = Gc::<objects::list::List>::exact(records).expect("captured warnings");
    assert_eq!(objects::list::len(records), 1);
    let record = objects::list::item_at(records, 0).expect("captured warning");
    assert_eq!(member(vm, record, "source"), source);
    assert_eq!(member(vm, record, "category"), category);
    assert_eq!(support::text(member(vm, record, "filename")), "<sys>");
    assert_eq!(member(vm, record, "lineno").as_int(), 0);

    run(
        vm,
        r"
import sys
import warnings
warnings._showwarnmsg = sys._source_warning_show
sys._source_warning_stderr = sys.stderr
class Output:
    def __init__(self):
        self.parts = []
    def write(self, text):
        self.parts.append(text)
sys._source_warning_output = Output()
sys.stderr = sys._source_warning_output
",
    );
    builtins::stdlib::warnings::warn_with_source(vm, category, "unclosed file", 1, source)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    assert!(!vm.rt.is_pending());
    let output = member(vm, sys, "_source_warning_output");
    let parts = member(vm, output, "parts");
    let parts = Gc::<objects::list::List>::exact(parts).expect("warning text parts");
    assert_eq!(objects::list::len(parts), 1);
    assert_eq!(
        support::text(objects::list::item_at(parts, 0).expect("warning text")),
        // CPython 3.15.2 adds the tracemalloc hint for a warning with a source.
        "<sys>:0: ResourceWarning: unclosed file\nResourceWarning: Enable tracemalloc to get the object allocation traceback\n",
    );

    run(
        vm,
        "import sys\nimport warnings\nsys.stderr = sys._source_warning_stderr\nwarnings.simplefilter('error', ResourceWarning)\n",
    );
    let result =
        builtins::stdlib::warnings::warn_with_source(vm, category, "unclosed file", 1, source);
    assert!(result.is_err());
    assert!(vm.rt.pending_matches(Exc::ResourceWarning));
    assert_eq!(
        support::describe_pending(vm),
        "ResourceWarning: unclosed file",
    );
}

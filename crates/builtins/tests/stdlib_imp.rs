//! Low-level import machinery; expected values/errors recorded from CPython 3.14.6.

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
    let unit = support::compile(vm, source, "<imp test>");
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

#[test]
fn recursive_import_lock_and_native_table_are_interpreter_local() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _imp
import sys
assert _imp.lock_held() is False
_imp.acquire_lock()
_imp.acquire_lock()
assert _imp.lock_held() is True
_imp.release_lock()
assert _imp.lock_held() is True
_imp.release_lock()
assert _imp.lock_held() is False
try:
    _imp.release_lock()
except RuntimeError as error:
    assert str(error) == 'not holding the import lock'
else:
    assert False
assert _imp.is_builtin('sys') == -1
assert _imp.is_builtin('builtins') == -1
assert _imp.is_builtin('_imp') == 1
assert _imp.is_builtin('not_a_real_module') == 0
assert _imp.is_builtin('x\0y') == 0
assert _imp.check_hash_based_pycs == 'default'
token = _imp.pyc_magic_number_token
assert token >> 16 == 0x0a0d and 0x8000 <= token & 0xffff < 0xc000, hex(token)
assert _imp.exec_builtin(None) == 0
assert _imp.exec_builtin(42) == 0
assert _imp.exec_builtin(sys) == 0
",
    );
    let ready = (std::sync::Mutex::new(false), std::sync::Condvar::new());
    let finished = std::sync::Mutex::new(());
    std::thread::scope(|scope| {
        // Keep the other interpreter alive until the assertion, even if this thread panics.
        let finish = finished.lock().expect("finish lock");
        scope.spawn(|| {
            let mut other = interpreter();
            run(
                other.main_context_mut(),
                "import _imp\nassert not _imp.lock_held()\n_imp.acquire_lock()\n",
            );
            *ready.0.lock().expect("ready lock") = true;
            ready.1.notify_one();
            drop(finished.lock());
        });
        let (is_ready, _) = ready
            .1
            .wait_timeout_while(
                ready.0.lock().expect("ready lock"),
                std::time::Duration::from_secs(30),
                |ready| !*ready,
            )
            .expect("wait for other interpreter");
        assert!(*is_ready, "other interpreter did not acquire its lock");
        drop(is_ready);
        run(vm, "import _imp\nassert not _imp.lock_held()\n");
        drop(finish);
    });
}

#[test]
fn source_hash_is_byte_compatible_and_accepts_keyword_and_index_arguments() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import _imp
assert _imp.source_hash(0, b'') == bytes.fromhex('2c530c1562a7fbd1')
assert _imp.source_hash(0, b'abc') == bytes.fromhex('f2302604a0c33bc0')
assert _imp.source_hash(1, b'abc') == bytes.fromhex('afbd63b540c50649')
assert _imp.source_hash(-1, b'') == bytes.fromhex('9ca36f429fcc6ffc')
assert _imp.source_hash(168627755, b'x=1\n') == bytes.fromhex('50ffcae5cfe8cfcc')
assert _imp.source_hash(2**63-1, bytes(range(32))) == bytes.fromhex('91a5fa0d273da229')
assert _imp.source_hash(source=bytearray(b'abc'), key=0) == _imp.source_hash(0, b'abc')
class Index:
    def __index__(self):
        return 1
assert _imp.source_hash(Index(), b'abc') == _imp.source_hash(1, b'abc')
for args, keywords, message in [
    ((), {}, "source_hash() missing required argument 'key' (pos 1)"),
    ((1,), {}, "source_hash() missing required argument 'source' (pos 2)"),
    ((1,), {'other': b'a'}, "source_hash() missing required argument 'source' (pos 2)"),
    ((1, b'a'), {'key': 2}, 'source_hash() takes at most 2 arguments (3 given)'),
    ((0, 'text'), {}, "a bytes-like object is required, not 'str'"),
    ((None, b''), {}, "'NoneType' object cannot be interpreted as an integer"),
]:
    try:
        _imp.source_hash(*args, **keywords)
    except TypeError as error:
        assert str(error) == message
    else:
        assert False
try:
    _imp.source_hash(2**64, b'')
except OverflowError as error:
    assert str(error) == 'Python int too large to convert to C long'
else:
    assert False
"#,
    );
}

#[test]
fn absent_frozen_table_preserves_cpython_missing_object_and_data_errors() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // Frozen/source packaging is intentionally build-dependent, as in CPython.
    // Supplied-data tests also require the native marshal module.
    run(
        vm,
        r#"
import _imp
assert _imp._frozen_module_names() == []
import sys
arch = sys.implementation._multiarch
assert _imp.extension_suffixes() == ['.x2-315-' + arch + '.so', '.abi3-' + arch + '.so', '.abi3.so',
                                     '.abi3t-' + arch + '.so', '.abi3t.so']
assert _imp.extension_suffixes() is not _imp.extension_suffixes()
assert _imp.exec_dynamic(1) == 0
for args, message in [((), 'create_dynamic expected at least 1 argument, got 0'),
                      ((1, 2, 3), 'create_dynamic expected at most 2 arguments, got 3')]:
    try:
        _imp.create_dynamic(*args)
    except TypeError as error:
        assert str(error) == message, str(error)
    else:
        raise AssertionError('TypeError expected')
assert _imp.is_frozen('missing') is False
assert _imp.find_frozen('missing', withdata=True) is None
assert _imp.init_frozen('missing') is None
for function in [_imp.get_frozen_object, _imp.is_frozen_package]:
    try:
        function('missing')
    except ImportError as error:
        assert str(error) == "No such frozen object named 'missing'"
    else:
        assert False
for data, kind, message in [
    (b'', ImportError, "Frozen object named 'missing' is invalid"),
    (b'!', ImportError, "Frozen object named 'missing' is invalid"),
    (b'N', TypeError, "frozen object 'missing' is not a code object"),
    (3, TypeError, 'get_frozen_object() argument 2 must be bytes, not int'),
]:
    try:
        _imp.get_frozen_object('missing', data)
    except kind as error:
        assert str(error) == message
    else:
        assert False
class Truth:
    def __bool__(self):
        raise ValueError('truth checked')
try:
    _imp.find_frozen('missing', withdata=Truth())
except ValueError as error:
    assert str(error) == 'truth checked'
else:
    assert False
for value in [-5, -1, 0, 1, 5]:
    assert _imp._override_frozen_modules_for_tests(value) is None
    try:
        _imp._override_multi_interp_extensions_check(value)
    except RuntimeError as error:
        assert str(error) == '_imp._override_multi_interp_extensions_check() cannot be used in the main interpreter'
    else:
        assert False
"#,
    );
}

#[test]
fn filename_fixup_changes_only_nested_code_with_the_original_filename() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import _imp
code = compile('def f():\n def g():return 1\n return g\n', 'old.py', 'exec')
nested = next(item for item in code.co_consts if type(item) is type(code))
deep = next(item for item in nested.co_consts if type(item) is type(code))
assert _imp._fix_co_filename(code, 'new.py') is None
assert code.co_filename == 'new.py'
assert nested.co_filename == 'new.py'
assert deep.co_filename == 'new.py'
_imp._fix_co_filename(nested, 'independent.py')
_imp._fix_co_filename(code, 'third.py')
assert code.co_filename == 'third.py'
assert nested.co_filename == 'independent.py'
assert deep.co_filename == 'independent.py'
for args, message in [
    ((None, 'x'), '_fix_co_filename() argument 1 must be code, not None'),
    ((code, None), '_fix_co_filename() argument 2 must be str, not None'),
]:
    try:
        _imp._fix_co_filename(*args)
    except TypeError as error:
        assert str(error) == message
    else:
        assert False
",
    );
}

#[test]
fn importlib_source_bootstrap_uses_native_initializers() {
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // Requires the assigned _thread, _weakref, _warnings, marshal, _io and posix modules.
    run(
        vm,
        r"
import importlib
import importlib.machinery
import importlib.util
import sys
assert importlib.import_module('_imp') is sys.modules['_imp']
assert importlib.util.source_hash(b'x=1\n') == sys.modules['_imp'].source_hash(sys.modules['_imp'].pyc_magic_number_token, b'x=1\n')
spec = importlib.machinery.BuiltinImporter.find_spec('_imp')
module = importlib.util.module_from_spec(spec)
assert module.__name__ == '_imp'
assert spec.loader.exec_module(module) is None
assert module.is_builtin('sys') == -1
assert importlib.util.resolve_name('.util', 'importlib') == 'importlib.util'
",
    );
}

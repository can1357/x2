//! The frozen importlib bootstrap modules and x2's bytecode tag (ADR 0028, ADR 0079):
//! importlib's own paths and loaders read and write `.x2-315.pyc` files of marshalled x2
//! code, as CPython 3.15 does with `.cpython-315.pyc`.
//!
//! Budget: one Match interpreter, normal GC, one program importing the stdlib.

mod support;

use objects::{Gc, dict, intern, string};
use std::sync::atomic::{AtomicU64, Ordering};
use vm::{call, function};

static NEXT: AtomicU64 = AtomicU64::new(0);

const PROGRAM: &str = r#"
import sys
assert sys.implementation.cache_tag == 'x2-315'
import _frozen_importlib, _frozen_importlib_external
import importlib, importlib.util, importlib.machinery
assert importlib._bootstrap is _frozen_importlib
assert importlib._bootstrap_external is _frozen_importlib_external
assert _frozen_importlib.__name__ == 'importlib._bootstrap'
assert _frozen_importlib._bootstrap_external is _frozen_importlib_external
assert repr(importlib.machinery.ModuleSpec) == "<class '_frozen_importlib.ModuleSpec'>"
assert repr(importlib.machinery.SourceFileLoader) == "<class '_frozen_importlib_external.SourceFileLoader'>"
assert '_frozen_importlib' not in sys.builtin_module_names
assert sys.modules['_frozen_importlib'] is _frozen_importlib
assert _frozen_importlib.__spec__.origin == 'frozen'
assert _frozen_importlib._setup.__code__.co_filename == '<frozen importlib._bootstrap>'
assert _frozen_importlib_external._path_join('a', 'b') == 'a/b'
import zipimport
assert zipimport._bootstrap_external is _frozen_importlib_external
import json
assert repr(json.__spec__).startswith("ModuleSpec(name='json', "), repr(json.__spec__)
assert importlib.util.cache_from_source('/a/b.py') == '/a/__pycache__/b.x2-315.pyc'
assert importlib.util.source_from_cache('/a/__pycache__/b.x2-315.pyc') == '/a/b.py'
try:
    importlib.util.source_from_cache('x.abi3.so')
except ValueError as error:
    assert str(error) == "__pycache__ not bottom-level directory in 'x.abi3.so'", str(error)
else:
    raise AssertionError('source_from_cache must refuse')
assert importlib.util.MAGIC_NUMBER[2:] == b'\r\n'
spec = importlib.util.spec_from_file_location('probe', root + '/probe.py')
assert spec.cached == root + '/__pycache__/probe.x2-315.pyc', spec.cached
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
assert module.VALUE == 42
import py_compile, marshal
cached = py_compile.compile(root + '/probe.py', doraise=True)
assert cached == spec.cached, cached
with open(cached, 'rb') as file:
    assert file.read(4) == importlib.util.MAGIC_NUMBER
    file.read(12)
    code = marshal.load(file)
namespace = {}
exec(code, namespace)
assert namespace['VALUE'] == 42
loader = importlib.machinery.SourcelessFileLoader('probe_compiled', cached)
compiled = importlib.util.module_from_spec(importlib.util.spec_from_loader('probe_compiled', loader))
loader.exec_module(compiled)
assert compiled.VALUE == 42
"#;

#[test]
fn frozen_bootstrap_modules_are_the_stdlib_bootstrap_and_bytecode_uses_the_x2_tag() {
    let root = std::env::temp_dir().join(format!(
        "x2-import-bootstrap-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&root).expect("test directory");
    std::fs::write(root.join("probe.py"), "VALUE = 42\n").expect("probe module");
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, PROGRAM, "<import bootstrap>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let dictionary = Gc::<dict::Dict>::exact(globals).expect("dict");
    for (name, value) in [
        ("__name__", "__main__"),
        ("root", root.to_str().expect("UTF-8 path")),
    ] {
        let name = intern::intern_static(&mut vm.rt, name).expect("key");
        let value = string::from_str(&mut vm.rt, value).expect("value");
        dict::setitem(&mut vm.rt, dictionary, name, value).expect("global");
    }
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    let outcome = call::run_with_locals(vm, function, globals);
    let _ = std::fs::remove_dir_all(&root);
    outcome.unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

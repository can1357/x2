//! The frozen importlib bootstrap modules and the no-bytecode-cache policy (ADR 0028),
//! against CPython 3.14.6 (the program passes there with `sys.implementation.cache_tag =
//! None`).
//!
//! Budget: one Match interpreter, normal GC, one program importing the stdlib.

mod support;

use objects::{Gc, dict, intern, string};
use std::sync::atomic::{AtomicU64, Ordering};
use vm::{call, function};

static NEXT: AtomicU64 = AtomicU64::new(0);

const PROGRAM: &str = r#"
import sys
assert sys.implementation.cache_tag is None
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
try:
    importlib.util.cache_from_source('/a/b.py')
except NotImplementedError as error:
    assert str(error) == 'sys.implementation.cache_tag is None', str(error)
else:
    raise AssertionError('cache_from_source must refuse')
spec = importlib.util.spec_from_file_location('probe', root + '/probe.py')
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
assert module.VALUE == 42 and getattr(module, '__cached__', None) is None
import py_compile
try:
    py_compile.compile(root + '/probe.py', doraise=True)
except NotImplementedError:
    pass
else:
    raise AssertionError('py_compile must refuse')
import os
assert not os.path.exists(root + '/__pycache__')
"#;

#[test]
fn frozen_bootstrap_modules_are_the_stdlib_bootstrap_and_no_bytecode_is_cached() {
    let root = std::env::temp_dir().join(format!(
        "x2-import-bootstrap-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&root).expect("test directory");
    std::fs::write(root.join("probe.py"), "VALUE = 42\n").expect("probe module");
    let mut vm = support::start(support::config(vm::Driver::Match, false, false));
    builtins::install(&mut vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    let unit = support::compile(&mut vm, PROGRAM, "<import bootstrap>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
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
    let function = function::new(&mut vm, code, globals, builtins).expect("function");
    let outcome = call::run_with_locals(&mut vm, function, globals);
    let _ = std::fs::remove_dir_all(&root);
    outcome.unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
}

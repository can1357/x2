//! The file finder's extension-module suffixes (ADRs 0056, 0078): x2's own binaries and
//! stable-ABI binaries win over a `.py` of the same name, CPython's version-specific and
//! free-threaded stable-ABI binaries are refused by name after the source files.
//!
//! Budget: one interpreter per test (the small one under GC stress); no binary is loaded (the extension files are placeholders, found
//! but never `dlopen`ed except the refused ones, which fail before `dlopen`).

mod support;

use objects::dict::{self, Dict};
use objects::{Gc, intern, string};
use std::sync::atomic::{AtomicU64, Ordering};
use vm::{call, function};

static NEXT: AtomicU64 = AtomicU64::new(0);

const PROGRAM: &str = r#"
import sys, importlib.machinery, importlib.util
sys.path.insert(0, root)
arch = sys.implementation._multiarch
own = '.x2-315-' + arch + '.so'
suffixes = [own, '.abi3-' + arch + '.so', '.abi3.so']
assert importlib.machinery.EXTENSION_SUFFIXES == suffixes, importlib.machinery.EXTENSION_SUFFIXES
for name, suffix in [('stable', '.abi3.so'), ('tagged', '.abi3-' + arch + '.so')]:
    spec = importlib.util.find_spec(name)
    assert spec.origin.endswith(name + suffix), spec.origin
    assert type(spec.loader).__name__ == 'ExtensionFileLoader'
spec = importlib.util.find_spec('preferred')
assert spec.origin.endswith('preferred' + own), spec.origin
spec = importlib.util.find_spec('both')
assert spec.origin.endswith('both' + own), spec.origin
assert type(spec.loader).__name__ == 'ExtensionFileLoader'
assert spec.loader.get_code('both') is None and spec.loader.get_source('both') is None
assert spec.loader.is_package('both') is False
assert spec.loader == type(spec.loader)('both', spec.origin)
assert hash(spec.loader) == hash('both') ^ hash(spec.origin)
spec = importlib.util.find_spec('pure')
assert spec.origin.endswith('pure.py'), spec.origin
import pure
assert pure.VALUE == 'source'
try:
    import foreign
except ImportError as error:
    tag = 'cpython-315-' + arch
    expected = (error.path + ": cannot load extension module foreign built for the unsupported"
                " ABI '" + tag + "': x2 loads only extension modules built against its own"
                " headers (x2-315-" + arch + ") or for the stable ABI (abi3), see"
                " importlib.machinery.EXTENSION_SUFFIXES; build the package from source with x2")
    assert str(error) == expected, str(error)
    assert error.name == 'foreign' and error.path.endswith('foreign.' + tag + '.so')
else:
    raise AssertionError('a CPython binary was imported')
for name, tag in [('threaded', 'abi3t'), ('threadedtagged', 'abi3t-' + arch)]:
    try:
        __import__(name)
    except ImportError as error:
        assert "built for the unsupported ABI '" + tag + "'" in str(error), str(error)
        assert error.name == name and error.path.endswith(name + '.' + tag + '.so')
    else:
        raise AssertionError('a free-threaded stable-ABI binary was imported')
import pkgutil
names = sorted(name for _, name, _ in pkgutil.iter_modules([root]))
assert names == ['both', 'preferred', 'pure', 'stable', 'tagged'], names
"#;

/// The same lookups under GC stress, without importing `importlib` or `pkgutil`.
const STRESS_PROGRAM: &str = r"
import sys
sys.path.insert(0, root)
arch = sys.implementation._multiarch
finder = sys.meta_path[-1]
for _ in range(3):
    spec = finder.find_spec('both', None)
    assert spec.origin.endswith('both.x2-315-' + arch + '.so'), spec.origin
    assert type(spec.loader).__name__ == 'ExtensionFileLoader'
    assert finder.find_spec('pure', None).origin.endswith('pure.py')
    garbage = [object() for _ in range(50)]
import pure
assert pure.VALUE == 'source'
try:
    import foreign
except ImportError as error:
    assert error.name == 'foreign' and 'unsupported ABI' in str(error), str(error)
else:
    raise AssertionError('a CPython binary was imported')
";

#[test]
fn extension_suffixes_order_and_refusal() {
    run(PROGRAM, false);
}

#[test]
fn extension_suffixes_under_gc_stress() {
    run(STRESS_PROGRAM, true);
}

fn run(program: &str, gc_stress: bool) {
    let root = std::env::temp_dir().join(format!(
        "x2-extension-import-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&root).expect("test directory");
    let arch = capi::dynload::MULTIARCH;
    for (name, text) in [
        (format!("both.x2-315-{arch}.so"), "not a binary"),
        ("both.py".to_owned(), "VALUE = 'source'\n"),
        ("pure.py".to_owned(), "VALUE = 'source'\n"),
        (format!("pure.cpython-315-{arch}.so"), "not a binary"),
        (format!("foreign.cpython-315-{arch}.so"), "not a binary"),
        ("stable.abi3.so".to_owned(), "not a binary"),
        (format!("tagged.abi3-{arch}.so"), "not a binary"),
        (format!("preferred.x2-315-{arch}.so"), "not a binary"),
        ("preferred.abi3.so".to_owned(), "not a binary"),
        (format!("preferred.cpython-315-{arch}.so"), "not a binary"),
        ("threaded.abi3t.so".to_owned(), "not a binary"),
        (format!("threadedtagged.abi3t-{arch}.so"), "not a binary"),
    ] {
        std::fs::write(root.join(name), text).expect("fixture file");
    }
    let mut vm = support::start(support::config(vm::Driver::Match, false, gc_stress));
    builtins::install(&mut vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    let unit = support::compile(&mut vm, program, "<extension import>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let dictionary = Gc::<Dict>::exact(globals).expect("dict");
    for (name, value) in [
        ("__name__", "__main__"),
        ("root", root.to_str().expect("UTF-8 path")),
    ] {
        let name = intern::intern_static(&mut vm.rt, name).expect("key");
        let value = string::from_str(&mut vm.rt, value).expect("value");
        dict::setitem(&mut vm.rt, dictionary, name, value).expect("global");
    }
    let builtins = vm.builtins();
    let func = function::new(&mut vm, code, globals, builtins).expect("function");
    call::run_with_locals(&mut vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    let _ = std::fs::remove_dir_all(root);
}

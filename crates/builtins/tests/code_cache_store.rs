//! The code cache store (`vm::source::compile_module`, ADR 0033): a second import reads the
//! entry, stale and corrupt entries are replaced, `sys.dont_write_bytecode` stops writes,
//! and `sys.pycache_prefix` relocates them.
//!
//! Each test uses one Match interpreter and a private source/cache directory.

mod support;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use objects::{Gc, dict, intern, string};
use vm::source::{CodeCacheStats, code_cache_stats};
use vm::{VmThread, call, function};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// Runs `source` in a fresh namespace with `root` bound to the test directory.
fn run(vm: &mut VmThread, source: &str, root: &Path) {
    let unit = support::compile(vm, source, "<code cache>");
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
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

const fn stats(hits: u64, misses: u64, writes: u64) -> CodeCacheStats {
    CodeCacheStats {
        hits,
        misses,
        writes,
    }
}

#[test]
fn startup_image_never_masks_an_edit_of_the_same_length() {
    let root = std::env::temp_dir().join(format!("x2-startup-image-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("stat.py");
    let source = std::fs::read(vm::import::default_stdlib_path().join("stat.py")).unwrap();
    std::fs::write(&path, &source).unwrap();
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap();
    let opts = compiler::Options::default();
    let code = vm::source::compile_module(vm, &path, "<frozen stat>", Some("stat"), &opts).unwrap();
    let words = code.canon().len();
    let before = code_cache_stats(vm);
    let mut edited = vec![b' '; source.len()];
    edited[..5].copy_from_slice(b"pass\n");
    std::fs::write(&path, edited).unwrap();
    let changed = vm::source::compile_module(vm, &path, "<frozen stat>", Some("stat"), &opts).unwrap();
    assert!(changed.canon().len() < words);
    assert_eq!(code_cache_stats(vm).misses, before.misses + 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn modules_are_cached_invalidated_and_written_only_when_allowed() {
    let root: PathBuf = std::env::temp_dir().join(format!(
        "x2-code-cache-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).expect("test directory");
    let root = root.canonicalize().expect("canonical root");
    std::fs::write(root.join("cached_one.py"), "VALUE = 1\n").expect("module");
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let before = code_cache_stats(vm);
    let entry = root.join("__pycache__").join("cached_one.x2-315.pyc");

    // First import: a miss, written next to the source.
    run(
        vm,
        "import sys\nsys.dont_write_bytecode = False\nsys.path.insert(0, root)\nimport cached_one\nassert cached_one.VALUE == 1\n",
        &root,
    );
    let after = code_cache_stats(vm);
    assert_eq!(after.misses - before.misses, 1);
    assert_eq!(after.writes - before.writes, 1);
    assert!(entry.is_file(), "no entry at {}", entry.display());

    // Second import: read from the cache.
    run(
        vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 1\n",
        &root,
    );
    let hit = code_cache_stats(vm);
    assert_eq!(hit.hits - after.hits, 1);
    assert_eq!(hit.misses, after.misses);

    // A changed source (other size) makes the entry stale: recompiled and rewritten.
    std::fs::write(root.join("cached_one.py"), "VALUE = 22\n").expect("module");
    run(
        vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 22, cached_one.VALUE\n",
        &root,
    );
    let stale = code_cache_stats(vm);
    assert_eq!(stale, stats(hit.hits, hit.misses + 1, hit.writes + 1));

    // A corrupt entry is ignored and replaced.
    std::fs::write(&entry, b"X2KY not a cache entry").expect("corrupt entry");
    run(
        vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 22\n",
        &root,
    );
    let corrupt = code_cache_stats(vm);
    assert_eq!(
        corrupt,
        stats(stale.hits, stale.misses + 1, stale.writes + 1)
    );
    run(
        vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 22\n",
        &root,
    );
    assert_eq!(code_cache_stats(vm).hits, corrupt.hits + 1);

    // The entry is the file importlib names, and importlib reads it (x2's trailer is past the
    // marshalled code); a `py_compile` file without the trailer is read by the native importer.
    run(
        vm,
        "import importlib.util, marshal, sys\nimport cached_one\nassert importlib.util.cache_from_source(cached_one.__file__) == cached_one.__spec__.cached\ndata = open(cached_one.__spec__.cached, 'rb').read()\nassert data[:4] == importlib.util.MAGIC_NUMBER\nns = {}\nexec(marshal.loads(data[16:]), ns)\nassert ns['VALUE'] == 22\nimport py_compile\nsys.dont_write_bytecode = False\npy_compile.compile(cached_one.__file__)\nsys.dont_write_bytecode = True\n",
        &root,
    );
    let compiled = code_cache_stats(vm);
    run(
        vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 22\n",
        &root,
    );
    assert_eq!(code_cache_stats(vm).hits, compiled.hits + 1);

    // sys.dont_write_bytecode: compiled, nothing written.
    std::fs::write(root.join("cached_two.py"), "VALUE = 2\n").expect("module");
    let quiet = code_cache_stats(vm);
    run(
        vm,
        "import sys\nsys.dont_write_bytecode = True\nimport cached_two\nassert cached_two.VALUE == 2\n",
        &root,
    );
    assert_eq!(
        code_cache_stats(vm),
        stats(quiet.hits, quiet.misses + 1, quiet.writes)
    );
    assert!(
        !root
            .join("__pycache__")
            .join("cached_two.x2-315.pyc")
            .exists()
    );

    // sys.pycache_prefix: entries go under the prefix, mirroring the source directory.
    std::fs::write(root.join("cached_three.py"), "VALUE = 3\n").expect("module");
    let prefix = root.join("prefix");
    run(
        vm,
        "import sys\nsys.dont_write_bytecode = False\nsys.pycache_prefix = root + '/prefix'\nimport cached_three\nassert cached_three.VALUE == 3\nsys.pycache_prefix = None\nsys.dont_write_bytecode = True\n",
        &root,
    );
    let relative = root.strip_prefix("/").expect("absolute root");
    assert!(
        prefix
            .join(relative)
            .join("cached_three.x2-315.pyc")
            .is_file()
    );
    assert!(
        !root
            .join("__pycache__")
            .join("cached_three.x2-315.pyc")
            .exists()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn warm_cached_nested_code_is_complete_for_introspection_and_execution() {
    let root = std::env::temp_dir().join(format!(
        "x2-lazy-cache-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).expect("test directory");
    let root = root.canonicalize().expect("canonical root");
    std::fs::write(
        root.join("cached_lazy.py"),
        "\
def outer(x):
    'a cached docstring'
    def child(y):
        return x + y
    return child

def monitored(x):
    return x * 2
",
    )
    .expect("module");
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    run(
        vm,
        "\
import sys
sys.dont_write_bytecode = False
sys.path.insert(0, root)
import cached_lazy
del sys.modules['cached_lazy']
",
        &root,
    );
    let before = code_cache_stats(vm);
    run(vm, "import cached_lazy\n", &root);
    assert_eq!(code_cache_stats(vm).hits, before.hits + 1);
    run(
        vm,
        r"
import cached_lazy, dis, gc, inspect, marshal, pickle, sys, types

outer = cached_lazy.outer
code = outer.__code__
assert outer.__doc__ == 'a cached docstring'
assert code in gc.get_referents(outer)
assert gc.get_referents(code) == []
round_trip = marshal.loads(marshal.dumps(code))
assert round_trip == code and hash(round_trip) == hash(code)
assert code.replace() == code
assert 'def outer(x):' in inspect.getsource(outer)
child = next(value for value in code.co_consts if isinstance(value, types.CodeType))
assert child.co_freevars == ('x',) and child.co_code
assert any(ins.opname == 'LOAD_DEREF' for ins in dis.get_instructions(child))
assert types.FunctionType(round_trip, {})(10)(2) == 12
assert pickle.loads(pickle.dumps(outer)) is outer

seen = []
def trace(frame, event, arg):
    if event == 'call' and frame.f_code is cached_lazy.monitored.__code__:
        seen.append(frame.f_code.co_varnames)
    return trace
sys.settrace(trace)
try:
    assert cached_lazy.monitored(7) == 14
finally:
    sys.settrace(None)
assert seen == [('x',)]

m = sys.monitoring
m.use_tool_id(3, 'lazy code test')
seen.clear()
m.register_callback(3, m.events.PY_START, lambda code, offset: seen.append((code.co_name, offset)))
m.set_local_events(3, outer.__code__, m.events.PY_START)
try:
    assert outer(6)(3) == 9
finally:
    m.set_local_events(3, outer.__code__, 0)
    m.free_tool_id(3)
assert len(seen) == 1 and seen[0][0] == 'outer'
",
        &root,
    );
    let _ = std::fs::remove_dir_all(&root);
}

//! The code cache store (`vm::source::compile_module`, ADR 0033): a second import reads the
//! entry, stale and corrupt entries are replaced, `sys.dont_write_bytecode` stops writes,
//! and `sys.pycache_prefix` relocates them.
//!
//! Budget: one Match interpreter, normal GC, no standard-library imports beyond `sys`.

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
fn modules_are_cached_invalidated_and_written_only_when_allowed() {
    let root: PathBuf = std::env::temp_dir().join(format!(
        "x2-code-cache-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).expect("test directory");
    let root = root.canonicalize().expect("canonical root");
    std::fs::write(root.join("cached_one.py"), "VALUE = 1\n").expect("module");
    let mut vm = support::start(support::config(vm::Driver::Match, false, false));
    builtins::install(&mut vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    let before = code_cache_stats(&vm);
    let entry = root.join("__pycache__").join("cached_one.x2-315.pyc");

    // First import: a miss, written next to the source.
    run(
        &mut vm,
        "import sys\nsys.dont_write_bytecode = False\nsys.path.insert(0, root)\nimport cached_one\nassert cached_one.VALUE == 1\n",
        &root,
    );
    let after = code_cache_stats(&vm);
    assert_eq!(after.misses - before.misses, 1);
    assert_eq!(after.writes - before.writes, 1);
    assert!(entry.is_file(), "no entry at {}", entry.display());

    // Second import: read from the cache.
    run(
        &mut vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 1\n",
        &root,
    );
    let hit = code_cache_stats(&vm);
    assert_eq!(hit.hits - after.hits, 1);
    assert_eq!(hit.misses, after.misses);

    // A changed source (other size) makes the entry stale: recompiled and rewritten.
    std::fs::write(root.join("cached_one.py"), "VALUE = 22\n").expect("module");
    run(
        &mut vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 22, cached_one.VALUE\n",
        &root,
    );
    let stale = code_cache_stats(&vm);
    assert_eq!(stale, stats(hit.hits, hit.misses + 1, hit.writes + 1));

    // A corrupt entry is ignored and replaced.
    std::fs::write(&entry, b"X2KY not a cache entry").expect("corrupt entry");
    run(
        &mut vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 22\n",
        &root,
    );
    let corrupt = code_cache_stats(&vm);
    assert_eq!(
        corrupt,
        stats(stale.hits, stale.misses + 1, stale.writes + 1)
    );
    run(
        &mut vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 22\n",
        &root,
    );
    assert_eq!(code_cache_stats(&vm).hits, corrupt.hits + 1);

    // The entry is the file importlib names, and importlib reads it (x2's trailer is past the
    // marshalled code); a `py_compile` file without the trailer is read by the native importer.
    run(
        &mut vm,
        "import importlib.util, marshal, sys\nimport cached_one\nassert importlib.util.cache_from_source(cached_one.__file__) == cached_one.__spec__.cached\ndata = open(cached_one.__spec__.cached, 'rb').read()\nassert data[:4] == importlib.util.MAGIC_NUMBER\nns = {}\nexec(marshal.loads(data[16:]), ns)\nassert ns['VALUE'] == 22\nimport py_compile\nsys.dont_write_bytecode = False\npy_compile.compile(cached_one.__file__)\nsys.dont_write_bytecode = True\n",
        &root,
    );
    let compiled = code_cache_stats(&vm);
    run(
        &mut vm,
        "import sys\ndel sys.modules['cached_one']\nimport cached_one\nassert cached_one.VALUE == 22\n",
        &root,
    );
    assert_eq!(code_cache_stats(&vm).hits, compiled.hits + 1);

    // sys.dont_write_bytecode: compiled, nothing written.
    std::fs::write(root.join("cached_two.py"), "VALUE = 2\n").expect("module");
    let quiet = code_cache_stats(&vm);
    run(
        &mut vm,
        "import sys\nsys.dont_write_bytecode = True\nimport cached_two\nassert cached_two.VALUE == 2\n",
        &root,
    );
    assert_eq!(
        code_cache_stats(&vm),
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
        &mut vm,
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

//! Access/import regressions. Expected messages and values were recorded with CPython 3.14.6.
mod support;
use abi::Value;
use objects::dict::{self, Dict};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, attribute, descr, intern, list, string,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use vm::{VmThread, call, function, import, module, modules, source};

static IMPORT: MethodDef =
    MethodDef::method("__import__", NativeFn::Keywords(import::import_builtin));
static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class_builtin));

fn build_class_builtin(
    rt: &mut objects::Rt,
    _this: Value,
    args: &[Value],
    names: Value,
) -> objects::PyResult<Value> {
    // SAFETY: the callback is installed only in a VM runtime.
    vm::class::build_class(unsafe { VmThread::from_rt(rt) }, args, names)
}
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
struct Sources(PathBuf);
impl Sources {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "x2-access-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("temporary sources");
        Self(path)
    }
    fn put(&self, name: &str, source: &[u8]) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("package directory");
        std::fs::write(path, source).expect("source");
    }
}
impl Drop for Sources {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(driver: vm::Driver, reenter: bool, sources: &Sources) -> Box<VmThread> {
    let mut vm = support::start(support::config(driver, reenter, true));
    modules::install(&mut vm).expect("module attributes");
    vm::callables::install(&mut vm).expect("callable attributes");
    vm::class::install(&mut vm).expect("class support");
    let builtins = dict::new(&mut vm.rt).expect("builtins");
    vm.set_builtins(builtins);
    let builtins = Gc::<Dict>::downcast(builtins).expect("dict");
    for (name, builtin) in [
        ("object", BuiltinType::Object),
        ("type", BuiltinType::Type),
        ("list", BuiltinType::List),
        ("dict", BuiltinType::Dict),
        ("tuple", BuiltinType::Tuple),
        ("range", BuiltinType::Range),
        ("set", BuiltinType::Set),
        ("str", BuiltinType::Str),
        ("property", BuiltinType::Property),
        ("NameError", BuiltinType::NameError),
        ("KeyError", BuiltinType::KeyError),
        ("AttributeError", BuiltinType::AttributeError),
        ("ImportError", BuiltinType::ImportError),
        ("ModuleNotFoundError", BuiltinType::ModuleNotFoundError),
    ] {
        let key = string::from_str(&mut vm.rt, name).expect("name");
        let value = vm.rt.ty(builtin).value(&vm.rt);
        dict::setitem(&mut vm.rt, builtins, key, value).expect("builtin");
    }
    let importer = descr::new_native_function(&mut vm.rt, &IMPORT, Value::NONE).expect("importer");
    let key = intern::intern_static(&mut vm.rt, "__import__").expect("name");
    dict::setitem(&mut vm.rt, builtins, key, importer).expect("importer binding");
    let build_class =
        descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build_class");
    let key = intern::intern_static(&mut vm.rt, "__build_class__").expect("name");
    dict::setitem(&mut vm.rt, builtins, key, build_class).expect("build_class binding");
    let table = dict::new(&mut vm.rt).expect("modules");
    vm.set_modules(table);
    let table = Gc::<Dict>::downcast(table).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "sys").expect("name");
    let sys = module::new(&mut vm.rt, name).expect("sys");
    let sys_value = sys.value(&vm.rt);
    import::set_builtin_metadata(&mut vm, sys_value).expect("builtin metadata");
    dict::setitem(&mut vm.rt, table, name, sys_value).expect("sys registration");
    let namespace = module::namespace(sys);
    let key = intern::intern_static(&mut vm.rt, "modules").expect("key");
    let table_value = table.value(&vm.rt);
    dict::setitem(&mut vm.rt, namespace, key, table_value).expect("sys.modules");
    let path = string::from_str(&mut vm.rt, &sources.0.to_string_lossy()).expect("path");
    let path = list::from_slice(&mut vm.rt, &[path]).expect("sys.path");
    let key = intern::intern_static(&mut vm.rt, "path").expect("key");
    dict::setitem(&mut vm.rt, namespace, key, path).expect("sys.path");
    import::install_sys_import_hooks(&mut vm).expect("import hooks");
    import::freeze_builtin_modules(&mut vm).expect("native snapshots");
    vm
}
fn field(vm: &mut VmThread, object: Value, name: &str) -> Value {
    let key = string::from_str(&mut vm.rt, name).expect("name");
    attribute::getattr(&mut vm.rt, object, key)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)))
}
fn load(vm: &mut VmThread, name: &str, from: &[&str]) -> Result<Value, String> {
    let name = string::from_str(&mut vm.rt, name).expect("name");
    let fromlist = list::from_slice(&mut vm.rt, &[]).expect("fromlist");
    let output = Gc::<list::List>::downcast(fromlist).expect("list");
    for name in from {
        let name = string::from_str(&mut vm.rt, name).expect("name");
        list::append(&mut vm.rt, output, name).expect("append");
    }
    import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        fromlist,
        support::int(0),
    )
    .map_err(|_| support::describe_pending(vm))
}
// Compiled-source tests additionally require packages A (data), B (calls/classes), and D
// (exceptions where a test uses try/except), as noted in the VM work-package contract.
fn run(vm: &mut VmThread, source: &[u8]) -> Result<Value, String> {
    let unit = source::compile(vm, source, "<access>", &compiler::Options::default())
        .map_err(|_| support::describe_pending(vm))?;
    let code = vm.load_code(&unit).expect("code");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let builtins = vm.builtins();
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "access_test").expect("module name");
    let key = vm.rt.name(Name::DunderName);
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name binding");
    let key = vm.rt.name(Name::Builtins);
    dict::setitem(&mut vm.rt, namespace, key, builtins).expect("module builtins");
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals).map_err(|_| support::describe_pending(vm))?;
    Ok(globals)
}
fn binding(vm: &mut VmThread, globals: Value, name: &str) -> Value {
    let key = string::from_str(&mut vm.rt, name).expect("key");
    dict::getitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(globals).expect("dict"),
        key,
    )
    .expect("binding")
}

#[test]
fn namespace_and_item_operations_preserve_python_order() {
    let sources = Sources::new();
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let globals = run(&mut vm, b"x = 10\ndef f():\n global x\n x = x + 2\n return x\ny = f()\na = [1, 2, 3]\na[1] = 9\ndel a[0]\nd = {'k': 5}\nd['k'] = a[0]\nz = d['k']\ndel d['k']\n").expect("execution");
        assert_eq!(binding(&mut vm, globals, "x"), support::int(12));
        assert_eq!(binding(&mut vm, globals, "y"), support::int(12));
        assert_eq!(binding(&mut vm, globals, "z"), support::int(9));
        let result = binding(&mut vm, globals, "a");
        assert_eq!(support::repr_of(&mut vm, result), "[9, 3]");
    }
}
#[test]
fn globals_subclasses_load_overrides_but_store_delete_bypass_them() {
    let sources = Sources::new();
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let globals = run(&mut vm, b"class D(dict):\n def __getitem__(self, key): return 91\n def __setitem__(self, key, value): undefined_store\n def __delitem__(self, key): undefined_delete\ndef f():\n global x\n before = x\n x = 8\n del x\n return before\ndef g(): return y\n").expect("definitions");
        let class = binding(&mut vm, globals, "D");
        let mapping = call::call_value(&mut vm, class, &[], Value::NONE).expect("dict subclass");
        let f = binding(&mut vm, globals, "f");
        let f = Gc::<function::Function>::exact(f).expect("function");
        let builtins = vm.builtins();
        let f = function::new(&mut vm, f.code(), mapping, builtins).expect("subclass globals");
        assert_eq!(
            support::invoke(&mut vm, f, &[], &[]).expect("global operations"),
            support::int(91)
        );
        let key = intern::intern_static(&mut vm.rt, "x").expect("key");
        assert_eq!(
            dict::lookup(
                &mut vm.rt,
                Gc::<Dict>::downcast(mapping).expect("dict family"),
                key
            )
            .expect("lookup"),
            None
        );
        let g = binding(&mut vm, globals, "g");
        let g = Gc::<function::Function>::exact(g).expect("function");
        let g = function::new(&mut vm, g.code(), globals, mapping).expect("subclass builtins");
        assert_eq!(
            support::invoke(&mut vm, g, &[], &[]).expect("builtin mapping"),
            support::int(91)
        );
        let unit = source::compile(
            &mut vm,
            b"result = x\n",
            "<names>",
            &compiler::Options::default(),
        )
        .unwrap_or_else(|_| panic!("compile module: {}", support::describe_pending(&mut vm)));
        let code = vm.load_code(&unit).expect("code");
        let key = intern::intern_static(&mut vm.rt, "x").expect("key");
        dict::setitem(
            &mut vm.rt,
            Gc::<Dict>::downcast(mapping).expect("dict family"),
            key,
            support::int(3),
        )
        .expect("raw global");
        let locals = dict::new(&mut vm.rt).expect("locals");
        let builtins = vm.builtins();
        let function = function::new(&mut vm, code, mapping, builtins).expect("module function");
        call::run_with_locals(&mut vm, function, locals).expect("LOAD_NAME");
        assert_eq!(binding(&mut vm, locals, "result"), support::int(3));
    }
}

#[test]
fn generic_iterator_families_and_exhaustion() {
    let sources = Sources::new();
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let globals = run(&mut vm, b"a = []\nfor it in ([1,2], (3,4), range(5,7), {'k':8}, 'az', {9}):\n for value in it:\n  a.append(value)\n").expect("iteration");
        let result = binding(&mut vm, globals, "a");
        assert_eq!(
            support::repr_of(&mut vm, result),
            "[1, 2, 3, 4, 5, 6, 'k', 'a', 'z', 9]"
        );
    }
}
#[test]
fn methods_respect_instance_shadowing_descriptors_and_custom_getattribute() {
    let sources = Sources::new();
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let globals = run(&mut vm, b"class C:\n def f(self, x): return x + 1\nc = C()\na = c.f(4)\nc.f = lambda x: x + 10\nb = c.f(4)\nclass D:\n @property\n def f(self): return lambda x: x + 20\nd = D()\ne = d.f(4)\nclass E:\n def __getattribute__(self, name): return lambda x: x + 30\ne_custom = E().f(4)\n").expect("methods");
        assert_eq!(binding(&mut vm, globals, "a"), support::int(5));
        assert_eq!(binding(&mut vm, globals, "b"), support::int(14));
        assert_eq!(binding(&mut vm, globals, "e"), support::int(24));
        assert_eq!(binding(&mut vm, globals, "e_custom"), support::int(34));
    }
}
#[test]
fn module_pep562_and_missing_attribute_messages() {
    let sources = Sources::new();
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let name = string::from_str(&mut vm.rt, "example").expect("name");
        let object = module::new(&mut vm.rt, name).expect("module").value(&vm.rt);
        assert_eq!(support::repr_of(&mut vm, object), "<module 'example'>");
        let missing = intern::intern_static(&mut vm.rt, "missing").expect("name");
        assert!(attribute::getattr(&mut vm.rt, object, missing).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "AttributeError: module 'example' has no attribute 'missing'"
        );
        let globals = run(
            &mut vm,
            b"def fallback(name): return 'found:' + name\ndef directory(): return ['custom']\n",
        )
        .expect("callbacks");
        let callback = binding(&mut vm, globals, "fallback");
        let key = vm.rt.name(Name::GetAttr);
        attribute::setattr(&mut vm.rt, object, key, callback).expect("fallback");
        assert_eq!(support::text(field(&mut vm, object, "abc")), "found:abc");
        let callback = binding(&mut vm, globals, "directory");
        let key = vm.rt.name(Name::Dir);
        attribute::setattr(&mut vm.rt, object, key, callback).expect("dir");
        let method = field(&mut vm, object, "__dir__");
        let result = call::call_value(&mut vm, method, &[], Value::NONE).expect("dir call");
        assert_eq!(support::repr_of(&mut vm, result), "['custom']");
    }
}
#[test]
fn source_packages_relative_imports_and_metadata() {
    let sources = Sources::new();
    sources.put(
        "pkg/__init__.py",
        b"from . import child\nanswer = child.answer\n",
    );
    sources.put("pkg/child.py", b"answer = 42\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let package = load(&mut vm, "pkg.child", &[]).expect("top package binding");
        assert_eq!(support::text(field(&mut vm, package, "__name__")), "pkg");
        let child = load(&mut vm, "pkg.child", &["answer"]).expect("fromlist binds child");
        assert_eq!(field(&mut vm, child, "answer"), support::int(42));
        assert_eq!(field(&mut vm, package, "child"), child);
        assert_eq!(support::text(field(&mut vm, child, "__package__")), "pkg");
        let spec = field(&mut vm, child, "__spec__");
        assert_eq!(field(&mut vm, spec, "_initializing"), Value::FALSE);
        assert_eq!(support::text(field(&mut vm, spec, "parent")), "pkg");
        assert_eq!(support::text(field(&mut vm, spec, "name")), "pkg.child");
        assert_eq!(field(&mut vm, spec, "has_location"), Value::TRUE);
        let loader = field(&mut vm, child, "__loader__");
        assert_eq!(field(&mut vm, spec, "loader"), loader);
        assert!(support::text(field(&mut vm, child, "__file__")).ends_with("pkg/child.py"));
        assert!(
            support::text(field(&mut vm, spec, "cached"))
                .ends_with("pkg/__pycache__/child.cpython-315.pyc")
        );
        // 3.15 no longer sets `__cached__` on modules.
        let cached_key = string::from_str(&mut vm.rt, "__cached__").expect("name");
        assert!(
            attribute::getattr_opt(&mut vm.rt, child, cached_key)
                .expect("lookup")
                .is_none()
        );
        let loader_class = field(&mut vm, loader, "__class__");
        assert_eq!(
            support::text(field(&mut vm, loader_class, "__name__")),
            "SourceFileLoader"
        );
    }
}
#[test]
fn module_table_none_replacement_deletion_and_failed_import_cleanup() {
    let sources = Sources::new();
    sources.put(
        "replacement.py",
        b"import sys\nsys.modules[__name__] = 37\n",
    );
    sources.put(
        "none_replacement.py",
        b"import sys\nsys.modules[__name__] = None\n",
    );
    sources.put("deleted.py", b"import sys\ndel sys.modules[__name__]\n");
    sources.put("broken.py", b"undefined_name\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let table = Gc::<Dict>::downcast(vm.modules()).expect("modules");
        let key = intern::intern_static(&mut vm.rt, "blocked").expect("name");
        dict::setitem(&mut vm.rt, table, key, Value::NONE).expect("block");
        assert_eq!(
            load(&mut vm, "blocked", &[]).unwrap_err(),
            "ModuleNotFoundError: import of blocked halted; None in sys.modules"
        );
        assert_eq!(
            load(&mut vm, "replacement", &[]).expect("replacement"),
            support::int(37)
        );
        assert_eq!(
            load(&mut vm, "none_replacement", &[])
                .expect("None replacement returned for this import"),
            Value::NONE
        );
        assert_eq!(
            load(&mut vm, "none_replacement", &[]).unwrap_err(),
            "ModuleNotFoundError: import of none_replacement halted; None in sys.modules"
        );
        assert_eq!(
            load(&mut vm, "deleted", &[]).unwrap_err(),
            "KeyError: 'deleted'"
        );
        assert_eq!(
            load(&mut vm, "broken", &[]).unwrap_err(),
            "NameError: name 'undefined_name' is not defined"
        );
        let key = intern::intern_static(&mut vm.rt, "broken").expect("name");
        assert_eq!(dict::lookup(&mut vm.rt, table, key).expect("lookup"), None);
        assert!(
            load(&mut vm, "replacement.child", &[])
                .unwrap_err()
                .contains("'replacement' is not a package")
        );
    }
}
#[test]
fn native_reimport_restores_initial_dictionary_in_a_new_module() {
    let sources = Sources::new();
    let mut vm = fixture(vm::Driver::Match, false, &sources);
    let original = load(&mut vm, "sys", &[]).expect("sys");
    let changed = intern::intern_static(&mut vm.rt, "added_later").expect("name");
    attribute::setattr(&mut vm.rt, original, changed, support::int(1)).expect("mutation");
    let table = Gc::<Dict>::downcast(vm.modules()).expect("modules");
    let key = intern::intern_static(&mut vm.rt, "sys").expect("name");
    dict::delitem(&mut vm.rt, table, key).expect("delete");
    let fresh = load(&mut vm, "sys", &[]).expect("native reload");
    assert_ne!(fresh, original);
    assert_eq!(
        attribute::getattr_opt(&mut vm.rt, fresh, changed).expect("lookup"),
        None
    );
}

#[test]
fn rebinding_sys_modules_during_import_preserves_original_interpreter_cache() {
    let sources = Sources::new();
    sources.put("swap.py", b"import sys\nsys.modules = {__name__: 47}\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        assert_eq!(
            load(&mut vm, "swap", &[]).expect("replacement table entry"),
            support::int(47)
        );
        let cached = load(&mut vm, "swap", &[]).expect("interpreter cache");
        assert_eq!(support::text(field(&mut vm, cached, "__name__")), "swap");
        let sys = load(&mut vm, "sys", &[]).expect("sys stays cached");
        let active = field(&mut vm, sys, "modules");
        let key = intern::intern_static(&mut vm.rt, "only_new").expect("name");
        let object = module::new(&mut vm.rt, key).expect("module").value(&vm.rt);
        dict::setitem(
            &mut vm.rt,
            Gc::<Dict>::downcast(active).expect("new modules"),
            key,
            object,
        )
        .expect("entry");
        assert_eq!(
            load(&mut vm, "only_new", &[]).expect("active table lookup"),
            object
        );
    }
}

#[test]
fn circular_from_import_and_attribute_diagnostics() {
    let sources = Sources::new();
    sources.put("cycle_from.py", b"from cycle_from import missing\n");
    sources.put("cycle_attr.py", b"import cycle_attr\ncycle_attr.missing\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let from_path = sources.0.join("cycle_from.py");
        assert_eq!(
            load(&mut vm, "cycle_from", &[]).unwrap_err(),
            format!(
                "ImportError: cannot import name 'missing' from partially initialized module 'cycle_from' (most likely due to a circular import) ({})",
                from_path.display()
            )
        );
        let attr_path = sources.0.join("cycle_attr.py");
        assert_eq!(
            load(&mut vm, "cycle_attr", &[]).unwrap_err(),
            format!(
                "AttributeError: partially initialized module 'cycle_attr' from '{}' has no attribute 'missing' (most likely due to a circular import)",
                attr_path.display()
            )
        );
    }
}
#[test]
fn pep263_bom_decoding_and_syntax_errors() {
    let sources = Sources::new();
    sources.put("latin.py", b"# coding: latin-1\ntext = 'caf\xe9'\n");
    sources.put("bom.py", b"\xef\xbb\xbftext = '\xe2\x98\x83'\n");
    sources.put("bad.py", b"if True\n pass\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let latin = load(&mut vm, "latin", &[]).expect("latin-1");
        assert_eq!(support::text(field(&mut vm, latin, "text")), "café");
        let bom = load(&mut vm, "bom", &[]).expect("BOM");
        assert_eq!(support::text(field(&mut vm, bom, "text")), "☃");
        let name = intern::intern_static(&mut vm.rt, "bad").expect("name");
        assert!(
            import::import_name(
                &mut vm,
                name,
                Value::NONE,
                Value::NONE,
                Value::NONE,
                support::int(0)
            )
            .is_err()
        );
        assert!(vm.rt.pending_matches(Exc::SyntaxError));
        let error = vm.rt.take_exception();
        assert_eq!(field(&mut vm, error, "lineno"), support::int(1));
        assert_eq!(
            support::text(field(&mut vm, error, "filename")),
            sources.0.join("bad.py").to_string_lossy()
        );
    }
}
#[test]
fn star_exports_from_fallback_and_replaced_import() {
    let sources = Sources::new();
    sources.put("public.py", b"visible = 4\n_hidden = 8\n");
    sources.put(
        "explicit.py",
        b"__all__ = ['_hidden']\n_hidden = 9\nother = 5\n",
    );
    sources.put("pkg/__init__.py", b"");
    sources.put("pkg/child.py", b"answer = 12\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let globals = run(&mut vm, b"from public import *\nfrom explicit import *\nfrom pkg import child\nx = child.answer\n").expect("star import");
        assert_eq!(binding(&mut vm, globals, "visible"), support::int(4));
        assert_eq!(binding(&mut vm, globals, "_hidden"), support::int(9));
        assert_eq!(binding(&mut vm, globals, "x"), support::int(12));
        let key = intern::intern_static(&mut vm.rt, "other").expect("name");
        assert_eq!(
            dict::lookup(
                &mut vm.rt,
                Gc::<Dict>::downcast(globals).expect("dict"),
                key
            )
            .expect("lookup"),
            None
        );
        let callbacks = run(&mut vm, b"def replacement(name, globals, locals, fromlist, level):\n return (name, fromlist, level)\n").expect("replacement function");
        let replacement = binding(&mut vm, callbacks, "replacement");
        let key = intern::intern_static(&mut vm.rt, "__import__").expect("name");
        let builtins = Gc::<Dict>::downcast(vm.builtins()).expect("builtins");
        dict::setitem(&mut vm.rt, builtins, key, replacement).expect("override");
        let globals = run(&mut vm, b"import imaginary\n").expect("replaced import");
        let result = binding(&mut vm, globals, "imaginary");
        assert_eq!(support::repr_of(&mut vm, result), "('imaginary', None, 0)");
    }
}
#[test]
fn namespace_paths_recalculate_and_from_import_uses_module_table_fallback() {
    let first = Sources::new();
    let second = Sources::new();
    first.put("ns/a.py", b"value = 1\n");
    second.put("ns/b.py", b"value = 2\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &first);
        let ns = load(&mut vm, "ns.a", &[]).expect("namespace");
        assert_eq!(support::text(field(&mut vm, ns, "__package__")), "ns");
        assert_eq!(field(&mut vm, ns, "__file__"), Value::NONE);
        let path = field(&mut vm, ns, "__path__");
        assert!(support::repr_of(&mut vm, path).starts_with("NamespacePath(["));
        let sys = load(&mut vm, "sys", &[]).expect("sys");
        assert_eq!(support::repr_of(&mut vm, sys), "<module 'sys' (built-in)>");
        let spec = field(&mut vm, sys, "__spec__");
        assert_eq!(support::text(field(&mut vm, spec, "origin")), "built-in");
        assert_eq!(field(&mut vm, spec, "has_location"), Value::FALSE);
        let paths = field(&mut vm, sys, "path");
        let extra = string::from_str(&mut vm.rt, &second.0.to_string_lossy()).expect("path");
        list::append(
            &mut vm.rt,
            Gc::<list::List>::downcast(paths).expect("list"),
            extra,
        )
        .expect("append");
        let child = load(&mut vm, "ns.b", &["value"]).expect("new namespace portion");
        assert_eq!(field(&mut vm, child, "value"), support::int(2));
        let fallback_name = intern::intern_static(&mut vm.rt, "fallback").expect("name");
        let fallback = module::new(&mut vm.rt, fallback_name)
            .expect("module")
            .value(&vm.rt);
        let table = Gc::<Dict>::downcast(vm.modules()).expect("dict");
        dict::setitem(&mut vm.rt, table, fallback_name, fallback).expect("register");
        let child_name = intern::intern_static(&mut vm.rt, "fallback.child").expect("name");
        dict::setitem(&mut vm.rt, table, child_name, support::int(77)).expect("legacy child");
        let globals = run(&mut vm, b"from fallback import child\n").expect("fallback import");
        assert_eq!(binding(&mut vm, globals, "child"), support::int(77));
    }
}

#[test]
fn star_type_errors_and_source_decoding_diagnostics() {
    let sources = Sources::new();
    sources.put("bad_all.py", b"__all__ = [1]\n");
    sources.put("bad_bom.py", b"\xef\xbb\xbf# coding: latin-1\nx=1\n");
    sources.put("unknown_encoding.py", b"# coding: xyz\nx=1\n");
    sources.put("invalid_utf8.py", b"\xff\n");
    sources.put("nul.py", b"x=\0");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        assert_eq!(
            run(&mut vm, b"from bad_all import *\n").unwrap_err(),
            "TypeError: Item in bad_all.__all__ must be str, not int"
        );
        for (name, expected) in [
            ("bad_bom", "encoding problem: iso-8859-1 with BOM"),
            ("unknown_encoding", "unknown encoding: xyz"),
            (
                "invalid_utf8",
                "Non-UTF-8 code starting with '\\xff' on line 1, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
            ),
            ("nul", "source code string cannot contain null bytes"),
        ] {
            let name_value = string::from_str(&mut vm.rt, name).expect("name");
            assert!(
                import::import_name(
                    &mut vm,
                    name_value,
                    Value::NONE,
                    Value::NONE,
                    Value::NONE,
                    support::int(0)
                )
                .is_err()
            );
            assert!(vm.rt.pending_matches(Exc::SyntaxError));
            let error = vm.rt.take_exception();
            assert_eq!(support::text(field(&mut vm, error, "msg")), expected);
            if name == "nul" {
                assert_eq!(field(&mut vm, error, "filename"), Value::NONE);
                assert_eq!(field(&mut vm, error, "lineno"), Value::NONE);
            }
        }
    }
}

#[test]
fn module_annotations_are_lazy_cached_and_mutable_with_module_specific_rules() {
    let sources = Sources::new();
    sources.put("annotated.py", b"value: Later\nLater = 37\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let object = load(&mut vm, "annotated", &[]).expect("annotated module");
        let namespace = module::namespace(Gc::<module::Module>::downcast(object).expect("module"));
        let annotations = vm.rt.name(Name::Annotations);
        assert_eq!(
            dict::lookup(&mut vm.rt, namespace, annotations).expect("lookup"),
            None
        );
        let cached = field(&mut vm, object, "__annotations__");
        assert_eq!(support::repr_of(&mut vm, cached), "{'value': 37}");
        assert_eq!(field(&mut vm, object, "__annotations__"), cached);
        let definitions = run(
            &mut vm,
            b"def producer(format): return {'format': format}\ndef invalid(format): return 3\n",
        )
        .expect("producers");
        let producer = binding(&mut vm, definitions, "producer");
        let annotate = vm.rt.name(Name::Annotate);
        attribute::setattr(&mut vm.rt, object, annotate, producer).expect("producer assignment");
        assert_eq!(
            dict::lookup(&mut vm.rt, namespace, annotations).expect("cache cleared"),
            None
        );
        let cached = field(&mut vm, object, "__annotations__");
        assert_eq!(support::repr_of(&mut vm, cached), "{'format': 1}");
        attribute::setattr(&mut vm.rt, object, annotate, Value::NONE).expect("disable producer");
        assert_eq!(field(&mut vm, object, "__annotations__"), cached);
        attribute::setattr(&mut vm.rt, object, annotations, support::int(3))
            .expect("arbitrary explicit annotations");
        assert_eq!(
            dict::lookup(&mut vm.rt, namespace, annotate).expect("producer removed"),
            None
        );
        assert_eq!(field(&mut vm, object, "__annotations__"), support::int(3));
        attribute::delattr(&mut vm.rt, object, annotations).expect("delete annotations");
        assert!(attribute::delattr(&mut vm.rt, object, annotations).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "AttributeError: __annotations__"
        );
        let empty = field(&mut vm, object, "__annotations__");
        assert_eq!(support::repr_of(&mut vm, empty), "{}");
        assert_eq!(
            dict::lookup(&mut vm.rt, namespace, annotate).expect("getter does not create producer"),
            None
        );
        assert_eq!(field(&mut vm, object, "__annotate__"), Value::NONE);
        assert!(attribute::delattr(&mut vm.rt, object, annotate).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "TypeError: cannot delete __annotate__ attribute"
        );
        assert!(attribute::setattr(&mut vm.rt, object, annotate, support::int(3)).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "TypeError: __annotate__ must be callable or None"
        );
        let invalid = binding(&mut vm, definitions, "invalid");
        attribute::setattr(&mut vm.rt, object, annotate, invalid).expect("invalid-result producer");
        assert!(attribute::getattr(&mut vm.rt, object, annotations).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "TypeError: __annotate__() must return a dict, not int"
        );
        assert_eq!(
            dict::lookup(&mut vm.rt, namespace, annotations).expect("error was not cached"),
            None
        );
        dict::setitem(&mut vm.rt, namespace, annotate, support::int(3))
            .expect("raw namespace mutation");
        let raw = field(&mut vm, object, "__annotations__");
        assert_eq!(support::repr_of(&mut vm, raw), "{}");
        let ty = vm.rt.ty(BuiltinType::Module);
        let partial = module::alloc(&mut vm.rt, ty)
            .expect("partially initialized module")
            .value(&vm.rt);
        let empty = field(&mut vm, partial, "__annotations__");
        assert_eq!(support::repr_of(&mut vm, empty), "{}");
    }
}

static MULTI_INITS: AtomicUsize = AtomicUsize::new(0);
static SINGLE_INITS: AtomicUsize = AtomicUsize::new(0);

fn native_fixture(
    vm: &mut VmThread,
    name: &'static str,
    calls: &AtomicUsize,
) -> objects::PyResult<Value> {
    calls.fetch_add(1, Ordering::Relaxed);
    let name = intern::intern_static(&mut vm.rt, name)?;
    let object = module::new(&mut vm.rt, name)?;
    let state = list::from_slice(&mut vm.rt, &[])?;
    let key = intern::intern_static(&mut vm.rt, "state")?;
    dict::setitem(&mut vm.rt, module::namespace(object), key, state)?;
    let value = object.value(&vm.rt);
    import::set_builtin_metadata(vm, value)?;
    Ok(value)
}
fn init_multi(vm: &mut VmThread) -> objects::PyResult<Value> {
    native_fixture(vm, "lazy_multi", &MULTI_INITS)
}
fn init_single(vm: &mut VmThread) -> objects::PyResult<Value> {
    native_fixture(vm, "lazy_single", &SINGLE_INITS)
}

#[test]
fn lazy_native_registry_exposes_names_and_specs_without_initializing_modules() {
    let sources = Sources::new();
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let before_multi = MULTI_INITS.load(Ordering::Relaxed);
        let before_single = SINGLE_INITS.load(Ordering::Relaxed);
        import::register_native(&mut vm, "lazy_multi", init_multi);
        import::register_native_single_phase(&mut vm, "lazy_single", init_single);
        let names = import::native_module_names(&vm);
        assert!(names.windows(2).all(|names| names[0] < names[1]));
        assert!(names.contains(&"lazy_multi") && names.contains(&"lazy_single"));
        assert_eq!(MULTI_INITS.load(Ordering::Relaxed), before_multi);
        assert_eq!(SINGLE_INITS.load(Ordering::Relaxed), before_single);
        let sys = load(&mut vm, "sys", &[]).expect("sys");
        let loader = field(&mut vm, sys, "__loader__");
        let find_spec = field(&mut vm, loader, "find_spec");
        let name = intern::intern_static(&mut vm.rt, "lazy_multi").expect("name");
        let spec = call::call_value(&mut vm, find_spec, &[name], Value::NONE).expect("lazy spec");
        assert_eq!(field(&mut vm, spec, "name"), name);
        assert_eq!(field(&mut vm, spec, "loader"), loader);
        assert_eq!(MULTI_INITS.load(Ordering::Relaxed), before_multi);
        let table = Gc::<Dict>::downcast(vm.modules()).expect("modules");
        assert_eq!(
            dict::lookup(&mut vm.rt, table, name).expect("not imported"),
            None
        );
        let first = load(&mut vm, "lazy_multi", &[]).expect("first native import");
        let state = field(&mut vm, first, "state");
        assert_eq!(load(&mut vm, "lazy_multi", &[]).expect("cache"), first);
        dict::delitem(&mut vm.rt, table, name).expect("delete module");
        let second = load(&mut vm, "lazy_multi", &[]).expect("multi-phase reimport");
        assert_ne!(first, second);
        assert_ne!(state, field(&mut vm, second, "state"));
        assert_eq!(MULTI_INITS.load(Ordering::Relaxed), before_multi + 2);
        let name = intern::intern_static(&mut vm.rt, "lazy_single").expect("name");
        let first = load(&mut vm, "lazy_single", &[]).expect("single-phase import");
        let state = field(&mut vm, first, "state");
        let extra = intern::intern_static(&mut vm.rt, "extra").expect("name");
        attribute::setattr(&mut vm.rt, first, extra, support::int(1)).expect("mutation");
        dict::delitem(&mut vm.rt, table, name).expect("delete module");
        let second = load(&mut vm, "lazy_single", &[]).expect("snapshot reimport");
        assert_ne!(first, second);
        assert_eq!(state, field(&mut vm, second, "state"));
        assert_eq!(
            attribute::getattr_opt(&mut vm.rt, second, extra).expect("initial namespace"),
            None
        );
        assert_eq!(SINGLE_INITS.load(Ordering::Relaxed), before_single + 1);
    }
}

static IMP_MULTI_INITS: AtomicUsize = AtomicUsize::new(0);
static IMP_SINGLE_INITS: AtomicUsize = AtomicUsize::new(0);

fn init_imp_multi(vm: &mut VmThread) -> objects::PyResult<Value> {
    let value = native_fixture(vm, "imp_multi", &IMP_MULTI_INITS)?;
    // Exercise construction helpers that publish modules before the initializer returns.
    let name = intern::intern_static(&mut vm.rt, "imp_multi")?;
    let table = Gc::<Dict>::downcast(vm.modules()).expect("modules");
    dict::setitem(&mut vm.rt, table, name, value)?;
    Ok(value)
}
fn init_imp_single(vm: &mut VmThread) -> objects::PyResult<Value> {
    native_fixture(vm, "imp_single", &IMP_SINGLE_INITS)
}

fn imp_spec(vm: &mut VmThread, name: Value) -> Value {
    let label = intern::intern_static(&mut vm.rt, "test_spec").expect("name");
    let spec = module::new(&mut vm.rt, label)
        .expect("spec object")
        .value(&vm.rt);
    let key = intern::intern_static(&mut vm.rt, "name").expect("name");
    attribute::setattr(&mut vm.rt, spec, key, name).expect("spec.name");
    spec
}

#[test]
fn imp_builtin_creation_preserves_phase_cache_rules_and_execution_is_idempotent() {
    let sources = Sources::new();
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let before_multi = IMP_MULTI_INITS.load(Ordering::Relaxed);
        let before_single = IMP_SINGLE_INITS.load(Ordering::Relaxed);
        import::register_native(&mut vm, "imp_multi", init_imp_multi);
        import::register_native_single_phase(&mut vm, "imp_single", init_imp_single);
        assert!(import::create_builtin(&mut vm, Value::NONE).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "AttributeError: 'NoneType' object has no attribute 'name'"
        );
        let invalid = imp_spec(&mut vm, support::int(3));
        assert!(import::create_builtin(&mut vm, invalid).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "TypeError: name must be string, not int"
        );
        let unknown = intern::intern_static(&mut vm.rt, "no_native").expect("name");
        let unknown = imp_spec(&mut vm, unknown);
        assert_eq!(
            import::create_builtin(&mut vm, unknown).expect("unknown"),
            Value::NONE
        );

        let table = Gc::<Dict>::downcast(vm.modules()).expect("modules");
        let name = intern::intern_static(&mut vm.rt, "imp_multi").expect("name");
        let spec = imp_spec(&mut vm, name);
        dict::setitem(&mut vm.rt, table, name, support::int(42)).expect("existing cache entry");
        let first = import::create_builtin(&mut vm, spec).expect("multi-phase create");
        assert_eq!(
            dict::lookup(&mut vm.rt, table, name).expect("cache"),
            Some(support::int(42))
        );
        for attr in ["__spec__", "__loader__", "__package__"] {
            assert_eq!(field(&mut vm, first, attr), Value::NONE);
        }
        let state = field(&mut vm, first, "state");
        assert_eq!(
            import::exec_builtin(&mut vm, first).expect("execute"),
            support::int(0)
        );
        assert_eq!(
            import::exec_builtin(&mut vm, first).expect("repeat execution"),
            support::int(0)
        );
        let second = import::create_builtin(&mut vm, spec).expect("fresh multi-phase create");
        assert_ne!(first, second);
        assert_ne!(state, field(&mut vm, second, "state"));
        assert_eq!(IMP_MULTI_INITS.load(Ordering::Relaxed), before_multi + 2);

        let name = intern::intern_static(&mut vm.rt, "imp_single").expect("name");
        let spec = imp_spec(&mut vm, name);
        let first = import::create_builtin(&mut vm, spec).expect("single-phase create");
        assert_eq!(
            dict::lookup(&mut vm.rt, table, name).expect("registered"),
            Some(first)
        );
        assert_eq!(
            import::create_builtin(&mut vm, spec).expect("cached single phase"),
            first
        );
        let state = field(&mut vm, first, "state");
        dict::delitem(&mut vm.rt, table, name).expect("delete cached module");
        let second = import::create_builtin(&mut vm, spec).expect("restore single phase");
        assert_ne!(first, second);
        assert_eq!(state, field(&mut vm, second, "state"));
        assert_eq!(IMP_SINGLE_INITS.load(Ordering::Relaxed), before_single + 1);
        for value in [Value::NONE, support::int(3), second] {
            assert_eq!(
                import::exec_builtin(&mut vm, value).expect("non-module execution is permitted"),
                support::int(0)
            );
        }
        // The native BuiltinImporter delegates its create/exec methods to the same API.
        let sys = load(&mut vm, "sys", &[]).expect("sys");
        let loader = field(&mut vm, sys, "__loader__");
        let create = field(&mut vm, loader, "create_module");
        let created =
            call::call_value(&mut vm, create, &[spec], Value::NONE).expect("loader create");
        assert_eq!(created, second);
        let exec = field(&mut vm, loader, "exec_module");
        assert_eq!(
            call::call_value(&mut vm, exec, &[created], Value::NONE).expect("loader exec"),
            Value::NONE
        );
        assert_eq!(IMP_SINGLE_INITS.load(Ordering::Relaxed), before_single + 1);
    }
}

static IMPORT_WARNINGS: vm::StateKey = vm::StateKey::new("test.import_warnings");

fn record_import_warning(
    vm: &mut VmThread,
    category: Value,
    message: &str,
    stacklevel: usize,
) -> objects::PyResult<()> {
    let message = string::from_str(&mut vm.rt, message)?;
    let level = support::int(stacklevel as i64);
    let event = objects::tuple::from_slice(&mut vm.rt, &[category, message, level])?;
    let events = Gc::<list::List>::downcast(vm.state(&IMPORT_WARNINGS)).expect("warning events");
    list::append(&mut vm.rt, events, event)
}
fn reject_import_warning(
    vm: &mut VmThread,
    category: Value,
    message: &str,
    _stacklevel: usize,
) -> objects::PyResult<()> {
    let category = Gc::<objects::Type>::downcast(category).expect("warning class");
    Err(vm.rt.raise_class(category, message.to_owned()))
}

#[test]
fn relative_package_warnings_match_native_cpython_and_abort_on_error_filters() {
    let sources = Sources::new();
    let mut vm = fixture(vm::Driver::Match, false, &sources);
    let warnings = list::from_slice(&mut vm.rt, &[]).expect("warnings");
    vm.set_state(&IMPORT_WARNINGS, warnings);
    vm.set_warning_hook(Some(record_import_warning));
    let definitions = run(
        &mut vm,
        b"def relative(g): return __import__('', g, None, (), 1)\n",
    )
    .expect("wrapper");
    let invoke = binding(&mut vm, definitions, "relative");
    let name = intern::intern_static(&mut vm.rt, "p").expect("name");
    let package = module::new(&mut vm.rt, name)
        .expect("package")
        .value(&vm.rt);
    let table = Gc::<Dict>::downcast(vm.modules()).expect("modules");
    dict::setitem(&mut vm.rt, table, name, package).expect("package");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let spec = imp_spec(&mut vm, name);
    let parent_key = intern::intern_static(&mut vm.rt, "parent").expect("key");
    let other = intern::intern_static(&mut vm.rt, "q").expect("other parent");
    attribute::setattr(&mut vm.rt, spec, parent_key, other).expect("spec parent");
    let package_key = vm.rt.name(Name::Package);
    let spec_key = vm.rt.name(Name::Spec);
    dict::setitem(&mut vm.rt, namespace, package_key, name).expect("package name");
    dict::setitem(&mut vm.rt, namespace, spec_key, spec).expect("spec");
    assert_eq!(
        call::call_value(&mut vm, invoke, &[globals], Value::NONE).expect("relative import"),
        package
    );
    let events = Gc::<list::List>::downcast(warnings).expect("events");
    let event = list::item_at(events, 0).expect("warning");
    let event = Gc::<objects::tuple::Tuple>::downcast(event).expect("event");
    assert_eq!(
        objects::tuple::item(event, 0),
        vm.rt.ty(BuiltinType::DeprecationWarning).value(&vm.rt)
    );
    assert_eq!(
        support::text(objects::tuple::item(event, 1)),
        "__package__ != __spec__.parent"
    );
    assert_eq!(objects::tuple::item(event, 2), support::int(1));
    attribute::setattr(&mut vm.rt, spec, parent_key, name).expect("matching spec");
    call::call_value(&mut vm, invoke, &[globals], Value::NONE).expect("matching package");
    assert_eq!(list::len(events), 1);
    dict::delitem(&mut vm.rt, namespace, package_key).expect("remove package");
    dict::delitem(&mut vm.rt, namespace, spec_key).expect("remove spec");
    let name_key = vm.rt.name(Name::DunderName);
    let path_key = vm.rt.name(Name::Path);
    let path = list::from_slice(&mut vm.rt, &[]).expect("path");
    dict::setitem(&mut vm.rt, namespace, name_key, name).expect("fallback name");
    dict::setitem(&mut vm.rt, namespace, path_key, path).expect("fallback package path");
    call::call_value(&mut vm, invoke, &[globals], Value::NONE).expect("fallback package");
    let event = Gc::<objects::tuple::Tuple>::downcast(list::item_at(events, 1).expect("warning"))
        .expect("event");
    assert_eq!(
        objects::tuple::item(event, 0),
        vm.rt.ty(BuiltinType::ImportWarning).value(&vm.rt)
    );
    assert_eq!(
        support::text(objects::tuple::item(event, 1)),
        "can't resolve package from __spec__ or __package__, falling back on __name__ and __path__"
    );
    assert_eq!(objects::tuple::item(event, 2), support::int(1));
    vm.set_warning_hook(Some(reject_import_warning));
    assert!(call::call_value(&mut vm, invoke, &[globals], Value::NONE).is_err());
    assert_eq!(
        support::describe_pending(&mut vm),
        "ImportWarning: can't resolve package from __spec__ or __package__, falling back on __name__ and __path__"
    );
    dict::setitem(&mut vm.rt, namespace, package_key, name).expect("package");
    dict::setitem(&mut vm.rt, namespace, spec_key, spec).expect("spec");
    attribute::setattr(&mut vm.rt, spec, parent_key, other).expect("mismatch");
    assert!(call::call_value(&mut vm, invoke, &[globals], Value::NONE).is_err());
    assert_eq!(
        support::describe_pending(&mut vm),
        "DeprecationWarning: __package__ != __spec__.parent"
    );
    dict::setitem(&mut vm.rt, namespace, package_key, support::int(3)).expect("invalid package");
    assert!(call::call_value(&mut vm, invoke, &[globals], Value::NONE).is_err());
    assert_eq!(
        support::describe_pending(&mut vm),
        "TypeError: package must be a string"
    );
}

#[test]
fn meta_finders_load_custom_specs_and_clean_up_failed_execution() {
    let sources = Sources::new();
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let globals = run(&mut vm, b"import sys\nSpec = type(sys.__spec__)\nevents = []\nfailed = []\nclass Loader:\n def create_module(self, spec):\n  events.append(('create', spec.name))\n  return None\n def exec_module(self, module):\n  events.append(('exec', module.__name__, module.__spec__._initializing))\n  if module.__name__ == 'broken_virtual':\n   failed.append(module)\n   raise KeyError('boom')\n  module.answer = 42\nclass Finder:\n def find_spec(self, name, path, target):\n  events.append(('find', name, path, target))\n  if name == 'virtual' or name == 'broken_virtual':\n   return Spec(name, Loader(), origin='virtual')\nsys.meta_path.insert(0, Finder())\nimport virtual\ncaught = False\ntry:\n import broken_virtual\nexcept KeyError:\n caught = True\ncached_failure = 'broken_virtual' in sys.modules\ninitializing_failure = failed[0].__spec__._initializing\n").expect("meta imports");
        let object = binding(&mut vm, globals, "virtual");
        assert_eq!(field(&mut vm, object, "answer"), support::int(42));
        let package = field(&mut vm, object, "__package__");
        assert_eq!(support::text(package), "");
        assert_eq!(binding(&mut vm, globals, "caught"), Value::TRUE);
        assert_eq!(binding(&mut vm, globals, "cached_failure"), Value::FALSE);
        assert_eq!(
            binding(&mut vm, globals, "initializing_failure"),
            Value::FALSE
        );
        let events = binding(&mut vm, globals, "events");
        assert_eq!(
            support::repr_of(&mut vm, events),
            "[('find', 'virtual', None, None), ('create', 'virtual'), ('exec', 'virtual', True), ('find', 'broken_virtual', None, None), ('create', 'broken_virtual'), ('exec', 'broken_virtual', True)]"
        );
    }
}

#[test]
fn meta_path_is_snapshotted_and_default_finders_can_be_removed() {
    let sources = Sources::new();
    sources.put("on_disk.py", b"value = 7\n");
    let mut vm = fixture(vm::Driver::Match, false, &sources);
    let globals = run(&mut vm, b"import sys\nSpec = type(sys.__spec__)\nevents = []\nclass Loader:\n def create_module(self, spec): return None\n def exec_module(self, module): module.answer = 8\nclass Late:\n def find_spec(self, name, path, target):\n  events.append('late')\n  return Spec(name, Loader())\nlate = Late()\nclass Mutator:\n def find_spec(self, name, path, target):\n  events.append('mutator')\n  sys.meta_path.append(late)\nsys.meta_path = [Mutator()]\nfirst_failed = False\ntry:\n import after_snapshot\nexcept ModuleNotFoundError:\n first_failed = True\nimport after_snapshot\n").expect("snapshot behavior");
    assert_eq!(binding(&mut vm, globals, "first_failed"), Value::TRUE);
    let events = binding(&mut vm, globals, "events");
    assert_eq!(
        support::repr_of(&mut vm, events),
        "['mutator', 'mutator', 'late']"
    );
    let sys = load(&mut vm, "sys", &[]).expect("cached sys");
    let key = intern::intern_static(&mut vm.rt, "meta_path").expect("key");
    let empty = list::from_slice(&mut vm.rt, &[]).expect("empty path");
    attribute::setattr(&mut vm.rt, sys, key, empty).expect("remove finders");
    assert_eq!(
        load(&mut vm, "on_disk", &[]).unwrap_err(),
        "ModuleNotFoundError: No module named 'on_disk'"
    );
    attribute::setattr(&mut vm.rt, sys, key, Value::NONE).expect("shutdown path");
    assert_eq!(
        load(&mut vm, "on_disk", &[]).unwrap_err(),
        "ImportError: sys.meta_path is None, Python is likely shutting down"
    );
}

#[test]
fn path_hooks_and_importer_cache_are_authoritative() {
    let sources = Sources::new();
    sources.put("on_disk.py", b"value = 7\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let globals = run(&mut vm, b"import sys\nSpec = type(sys.__spec__)\nevents = []\nclass Loader:\n def create_module(self, spec): return None\n def exec_module(self, module):\n  events.append('exec:' + module.__name__)\n  module.answer = 9\nclass Entry:\n def find_spec(self, name, target):\n  events.append('find:' + name)\n  return Spec(name, Loader())\n def invalidate_caches(self): events.append('invalidate')\ndef reject(path):\n events.append('reject')\n raise ImportError('not mine')\ndef accept(path):\n events.append('accept')\n return Entry()\nsaved_hooks = sys.path_hooks\nsaved_paths = sys.path\nsys.path_hooks = [reject, accept]\nsys.path = ['/virtual-entry']\nsys.path_importer_cache.clear()\nimport hooked\nimport another_hooked\nsys.meta_path[1].invalidate_caches()\n").expect("path hooks");
        let events = binding(&mut vm, globals, "events");
        assert_eq!(
            support::repr_of(&mut vm, events),
            "['reject', 'accept', 'find:hooked', 'exec:hooked', 'find:another_hooked', 'exec:another_hooked', 'invalidate']"
        );
        let object = binding(&mut vm, globals, "hooked");
        assert_eq!(field(&mut vm, object, "answer"), support::int(9));
        let sys = load(&mut vm, "sys", &[]).expect("sys");
        let saved_paths = binding(&mut vm, globals, "saved_paths");
        let saved_hooks = binding(&mut vm, globals, "saved_hooks");
        let path_key = intern::intern_static(&mut vm.rt, "path").expect("path");
        attribute::setattr(&mut vm.rt, sys, path_key, saved_paths).expect("restore path");
        let hook_key = intern::intern_static(&mut vm.rt, "path_hooks").expect("hooks");
        let empty = list::from_slice(&mut vm.rt, &[]).expect("empty hooks");
        attribute::setattr(&mut vm.rt, sys, hook_key, empty).expect("disable hooks");
        assert!(load(&mut vm, "on_disk", &[]).is_err());
        attribute::setattr(&mut vm.rt, sys, hook_key, saved_hooks).expect("restore hooks");
        assert!(
            load(&mut vm, "on_disk", &[]).is_err(),
            "negative cache remains authoritative"
        );
        let meta = field(&mut vm, sys, "meta_path");
        let path_finder =
            list::item_at(Gc::<list::List>::downcast(meta).expect("list"), 1).expect("finder");
        let invalidate = field(&mut vm, path_finder, "invalidate_caches");
        call::call_value(&mut vm, invalidate, &[], Value::NONE).expect("invalidate cache");
        let loaded = load(&mut vm, "on_disk", &[]).expect("restored source path");
        assert_eq!(field(&mut vm, loaded, "value"), support::int(7));
    }
}

#[test]
fn default_path_specs_and_source_loaders_expose_the_importlib_inspection_surface() {
    let sources = Sources::new();
    sources.put("surface.py", b"value = 12\n");
    sources.put("pack/__init__.py", b"kind = 'package'\n");
    let mut vm = fixture(vm::Driver::Match, false, &sources);
    let sys = load(&mut vm, "sys", &[]).expect("sys");
    let meta = field(&mut vm, sys, "meta_path");
    let finder = list::item_at(Gc::<list::List>::downcast(meta).expect("meta path"), 1)
        .expect("path finder");
    let find = field(&mut vm, finder, "find_spec");
    let name = intern::intern_static(&mut vm.rt, "surface").expect("name");
    let spec = call::call_value(&mut vm, find, &[name], Value::NONE).expect("source spec");
    assert_eq!(field(&mut vm, spec, "name"), name);
    assert_eq!(support::text(field(&mut vm, spec, "parent")), "");
    assert_eq!(field(&mut vm, spec, "has_location"), Value::TRUE);
    assert_eq!(
        field(&mut vm, spec, "submodule_search_locations"),
        Value::NONE
    );
    let origin = field(&mut vm, spec, "origin");
    assert_eq!(
        support::text(origin),
        sources.0.join("surface.py").to_string_lossy()
    );
    assert!(
        support::text(field(&mut vm, spec, "cached"))
            .ends_with("__pycache__/surface.cpython-315.pyc")
    );
    let loader = field(&mut vm, spec, "loader");
    let get_filename = field(&mut vm, loader, "get_filename");
    assert_eq!(
        call::call_value(&mut vm, get_filename, &[], Value::NONE).expect("filename"),
        origin
    );
    let get_source = field(&mut vm, loader, "get_source");
    let source = call::call_value(&mut vm, get_source, &[name], Value::NONE).expect("source");
    assert_eq!(support::text(source), "value = 12\n");
    let get_code = field(&mut vm, loader, "get_code");
    let code = call::call_value(&mut vm, get_code, &[name], Value::NONE).expect("code");
    let code = Gc::<vm::code::Code>::downcast(code).expect("code object");
    assert_eq!(support::text(code.filename()), support::text(origin));
    let get_data = field(&mut vm, loader, "get_data");
    let data = call::call_value(&mut vm, get_data, &[origin], Value::NONE).expect("pkgutil data");
    assert_eq!(
        objects::bytes::as_vec(data).expect("bytes"),
        b"value = 12\n"
    );
    let package = intern::intern_static(&mut vm.rt, "pack").expect("package");
    let package_spec =
        call::call_value(&mut vm, find, &[package], Value::NONE).expect("package spec");
    assert_eq!(field(&mut vm, package_spec, "parent"), package);
    let locations = field(&mut vm, package_spec, "submodule_search_locations");
    assert_eq!(
        objects::container::len(&mut vm.rt, locations).expect("package path"),
        1
    );
    let spec_type = field(&mut vm, spec, "__class__");
    let clone =
        call::call_value(&mut vm, spec_type, &[name, loader], Value::NONE).unwrap_or_else(|_| {
            panic!(
                "ModuleSpec constructor: {}",
                support::describe_pending(&mut vm)
            )
        });
    assert_eq!(field(&mut vm, clone, "has_location"), Value::FALSE);
    assert_eq!(field(&mut vm, clone, "cached"), Value::NONE);
    let source_type = field(&mut vm, loader, "__class__");
    let clone_loader = call::call_value(&mut vm, source_type, &[name, origin], Value::NONE)
        .unwrap_or_else(|_| {
            panic!(
                "SourceFileLoader constructor: {}",
                support::describe_pending(&mut vm)
            )
        });
    let source_method = field(&mut vm, clone_loader, "get_source");
    let source =
        call::call_value(&mut vm, source_method, &[name], Value::NONE).expect("cloned loader");
    assert_eq!(support::text(source), "value = 12\n");
    let cache = field(&mut vm, sys, "path_importer_cache");
    let path = string::from_str(&mut vm.rt, &sources.0.to_string_lossy()).expect("path");
    let entry = objects::container::getitem(&mut vm.rt, cache, path).expect("cached FileFinder");
    let iter_modules = field(&mut vm, entry, "iter_modules");
    let prefix = intern::intern_static(&mut vm.rt, "pre.").expect("prefix");
    let names =
        call::call_value(&mut vm, iter_modules, &[prefix], Value::NONE).expect("pkgutil protocol");
    assert_eq!(
        support::repr_of(&mut vm, names),
        "[('pre.pack', True), ('pre.surface', False)]"
    );
}

#[test]
fn importer_types_have_python_constructors_and_allow_subclasses() {
    let sources = Sources::new();
    sources.put("surface.py", b"value = 12\n");
    sources.put("ns/child.py", b"value = 13\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let globals = run(&mut vm, b"import sys\nimport surface\nimport ns\nSpec = type(sys.__spec__)\nBuiltin = sys.__loader__\nPathFinder = sys.meta_path[1]\nFileFinder = type(sys.path_importer_cache[sys.path[0]])\nSource = type(surface.__loader__)\nNamespace = type(ns.__loader__)\nNamespacePath = type(ns.__path__)\ncalls = []\ndef finder(name, parent):\n calls.append((name, parent))\n return None\ncases = [(Builtin, ()), (PathFinder, ()), (Spec, ('alpha.beta', None)), (FileFinder, (sys.path[0],)), (Source, ('mod', '/some/file.py')), (Namespace, ('ns', [], finder)), (NamespacePath, ('ns', [], finder))]\ninstances = []\nchildren = []\nfor cls, args in cases:\n instances.append(cls(*args))\n child = type('Child' + cls.__name__, (cls,), {})\n children.append(child(*args))\nspec = Spec(name='alpha.beta', loader=None, origin='/virtual/spec.py', loader_state=17, is_package=True)\npackage_parent = spec.parent\nspec.has_location = 1\ncomputed_cache = spec.cached\nspec.cached = '/chosen/cache'\nchosen_cache = spec.cached\nclass ChildSpec(Spec): pass\nchild_spec = ChildSpec('child', None, is_package=True)\nchild_repr = child_spec.__repr__()\npath = NamespacePath(name='ns', path=['one'], path_finder=finder)\npath[0] = 'changed'\npath.append('two')\nsys.path.append('fresh')\nrecalculated = list(path)\nsource = Source(fullname='keyword_mod', path='/keyword/path.py')\nfile_finder = FileFinder(path='.')\n").unwrap_or_else(|error| panic!("constructors: {error}"));
        let instances = binding(&mut vm, globals, "instances");
        let children = binding(&mut vm, globals, "children");
        let instances = Gc::<list::List>::downcast(instances).expect("instances");
        let children = Gc::<list::List>::downcast(children).expect("children");
        assert_eq!(list::len(instances), 7);
        assert_eq!(list::len(children), 7);
        for index in 0..7 {
            let instance = list::item_at(instances, index).expect("instance");
            let child = list::item_at(children, index).expect("subclass instance");
            assert!(objects::mro::is_subtype(
                vm.rt.type_of(child),
                vm.rt.type_of(instance)
            ));
            let namespace = field(&mut vm, instance, "__dict__");
            assert!(Gc::<Dict>::downcast(namespace).is_some());
        }
        assert_eq!(
            support::text(binding(&mut vm, globals, "package_parent")),
            "alpha.beta"
        );
        assert_eq!(
            support::text(binding(&mut vm, globals, "computed_cache")),
            "/virtual/__pycache__/spec.cpython-315.pyc"
        );
        assert_eq!(
            support::text(binding(&mut vm, globals, "chosen_cache")),
            "/chosen/cache"
        );
        assert_eq!(
            support::text(binding(&mut vm, globals, "child_repr")),
            "ChildSpec(name='child', loader=None, submodule_search_locations=[])"
        );
        let recalculated = binding(&mut vm, globals, "recalculated");
        assert_eq!(
            support::repr_of(&mut vm, recalculated),
            "['changed', 'two']"
        );
        let calls = binding(&mut vm, globals, "calls");
        let calls = Gc::<list::List>::downcast(calls).expect("calls");
        assert_eq!(list::len(calls), 1);
        let event = Gc::<objects::tuple::Tuple>::downcast(list::item_at(calls, 0).expect("event"))
            .expect("event");
        assert_eq!(support::text(objects::tuple::item(event, 0)), "ns");
        let parent = Gc::<objects::tuple::Tuple>::downcast(objects::tuple::item(event, 1))
            .expect("parent tuple");
        assert_eq!(
            support::text(objects::tuple::item(
                parent,
                objects::tuple::len(parent) - 1
            )),
            "fresh"
        );
        let source = binding(&mut vm, globals, "source");
        assert_eq!(support::text(field(&mut vm, source, "name")), "keyword_mod");
        let finder = binding(&mut vm, globals, "file_finder");
        assert_eq!(
            support::text(field(&mut vm, finder, "path")),
            std::env::current_dir().expect("cwd").to_string_lossy()
        );
        let spec_type = binding(&mut vm, globals, "Spec");
        for (args, expected) in [
            (
                vec![],
                "TypeError: ModuleSpec.__init__() missing 2 required positional arguments: 'name' and 'loader'",
            ),
            (
                vec![support::int(1)],
                "TypeError: ModuleSpec.__init__() missing 1 required positional argument: 'loader'",
            ),
            (
                vec![support::int(1), Value::NONE, Value::NONE],
                "TypeError: ModuleSpec.__init__() takes 3 positional arguments but 4 were given",
            ),
        ] {
            assert!(call::call_value(&mut vm, spec_type, &args, Value::NONE).is_err());
            assert_eq!(support::describe_pending(&mut vm), expected);
        }
        for (name, expected) in [
            ("Builtin", "TypeError: BuiltinImporter() takes no arguments"),
            ("PathFinder", "TypeError: PathFinder() takes no arguments"),
        ] {
            let class = binding(&mut vm, globals, name);
            assert!(call::call_value(&mut vm, class, &[support::int(1)], Value::NONE).is_err());
            assert_eq!(support::describe_pending(&mut vm), expected);
        }
        let class = binding(&mut vm, globals, "Namespace");
        assert!(call::call_value(&mut vm, class, &[], Value::NONE).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "TypeError: NamespaceLoader.__init__() missing 3 required positional arguments: 'name', 'path', and 'path_finder'"
        );
        let class = binding(&mut vm, globals, "NamespacePath");
        assert!(call::call_value(&mut vm, class, &[], Value::NONE).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "TypeError: NamespacePath.__init__() missing 3 required positional arguments: 'name', 'path', and 'path_finder'"
        );
        let class = binding(&mut vm, globals, "Source");
        assert!(call::call_value(&mut vm, class, &[], Value::NONE).is_err());
        assert_eq!(
            support::describe_pending(&mut vm),
            "TypeError: FileLoader.__init__() missing 2 required positional arguments: 'fullname' and 'path'"
        );
    }
}

static IMPORT_AUDITS: vm::StateKey = vm::StateKey::new("test.import_audits");

fn record_import_audit(vm: &mut VmThread, event: &str, args: &[Value]) -> objects::PyResult<()> {
    if event != "import" {
        return Ok(());
    }
    let row = objects::tuple::from_slice(&mut vm.rt, args)?;
    let events = Gc::<list::List>::downcast(vm.state(&IMPORT_AUDITS)).expect("audit events");
    list::append(&mut vm.rt, events, row)
}
fn reject_import_audit(vm: &mut VmThread, event: &str, args: &[Value]) -> objects::PyResult<()> {
    record_import_audit(vm, event, args)?;
    if event == "import" {
        return Err(vm.rt.raise(Exc::RuntimeError, "denied import"));
    }
    Ok(())
}

#[test]
fn import_audits_precede_effects_and_follow_cpython_cache_parent_and_relative_rules() {
    let sources = Sources::new();
    sources.put("plain.py", b"value = 1\n");
    sources.put("denied.py", b"value = 2\n");
    sources.put("pkg/__init__.py", b"");
    sources.put("pkg/child.py", b"value = 3\n");
    sources.put("pkg/other.py", b"value = 4\n");
    sources.put("pkg/relative.py", b"value = 5\n");
    for (driver, reenter) in support::MODES {
        let mut vm = fixture(driver, reenter, &sources);
        let rows = list::from_slice(&mut vm.rt, &[]).expect("audit list");
        vm.set_state(&IMPORT_AUDITS, rows);
        vm.set_audit_hook(Some(record_import_audit));
        let rows = Gc::<list::List>::downcast(rows).expect("rows");
        let plain = load(&mut vm, "plain", &[]).expect("import plain");
        assert_eq!(load(&mut vm, "plain", &[]).expect("cached plain"), plain);
        assert_eq!(list::len(rows), 1);
        let row = Gc::<objects::tuple::Tuple>::downcast(list::item_at(rows, 0).expect("row"))
            .expect("tuple");
        assert_eq!(objects::tuple::len(row), 5);
        assert_eq!(support::text(objects::tuple::item(row, 0)), "plain");
        assert_eq!(objects::tuple::item(row, 1), Value::NONE);
        let sys = load(&mut vm, "sys", &[]).expect("cached sys");
        for (index, field_name) in [(2, "path"), (3, "meta_path"), (4, "path_hooks")] {
            assert_eq!(
                objects::tuple::item(row, index),
                field(&mut vm, sys, field_name)
            );
        }
        load(&mut vm, "pkg.child", &[]).expect("dotted import");
        load(&mut vm, "pkg", &["other"]).expect("fromlist child");
        let globals = dict::new(&mut vm.rt).expect("globals");
        let package = intern::intern_static(&mut vm.rt, "pkg").expect("package");
        let key = vm.rt.name(Name::Package);
        dict::setitem(
            &mut vm.rt,
            Gc::<Dict>::downcast(globals).expect("dict"),
            key,
            package,
        )
        .expect("package");
        let relative = intern::intern_static(&mut vm.rt, "relative").expect("name");
        import::import_name(
            &mut vm,
            relative,
            globals,
            Value::NONE,
            Value::NONE,
            support::int(1),
        )
        .expect("relative import");
        let names: Vec<_> = (0..list::len(rows))
            .map(|index| {
                let row =
                    Gc::<objects::tuple::Tuple>::downcast(list::item_at(rows, index).expect("row"))
                        .expect("tuple");
                support::text(objects::tuple::item(row, 0))
            })
            .collect();
        assert_eq!(
            names,
            ["plain", "pkg.child", "pkg", "pkg.other", "pkg.relative"]
        );
        let table = Gc::<Dict>::downcast(vm.modules()).expect("modules");
        let blocked = intern::intern_static(&mut vm.rt, "blocked").expect("name");
        dict::setitem(&mut vm.rt, table, blocked, Value::NONE).expect("block");
        assert!(load(&mut vm, "blocked", &[]).is_err());
        let last = Gc::<objects::tuple::Tuple>::downcast(
            list::item_at(rows, list::len(rows) - 1).expect("row"),
        )
        .expect("tuple");
        assert_eq!(support::text(objects::tuple::item(last, 0)), "blocked");
        vm.set_audit_hook(Some(reject_import_audit));
        assert_eq!(
            load(&mut vm, "denied", &[]).unwrap_err(),
            "RuntimeError: denied import"
        );
        let denied = intern::intern_static(&mut vm.rt, "denied").expect("name");
        assert_eq!(
            dict::lookup(&mut vm.rt, table, denied).expect("no import effect"),
            None
        );
        assert_eq!(
            load(&mut vm, "blocked", &[]).unwrap_err(),
            "RuntimeError: denied import"
        );
        assert_eq!(
            load(&mut vm, "plain", &[]).expect("cache bypasses audit rejection"),
            plain
        );
    }
}

#[test]
fn import_audit_observes_rebound_modules_and_preserves_absolute_name_identity() {
    let sources = Sources::new();
    sources.put("named.py", b"value = 1\n");
    let mut vm = fixture(vm::Driver::Match, false, &sources);
    let rows = list::from_slice(&mut vm.rt, &[]).expect("audit list");
    vm.set_state(&IMPORT_AUDITS, rows);
    vm.set_audit_hook(Some(record_import_audit));
    let globals = run(
        &mut vm,
        b"class ImportName(str): pass\nname = ImportName('named')\nresult = __import__(name)\n",
    )
    .expect("subclass name");
    let name = binding(&mut vm, globals, "name");
    let rows = Gc::<list::List>::downcast(rows).expect("rows");
    let row =
        Gc::<objects::tuple::Tuple>::downcast(list::item_at(rows, 0).expect("row")).expect("tuple");
    assert_eq!(objects::tuple::item(row, 0), name);
    let sys = load(&mut vm, "sys", &[]).expect("sys");
    let original = Gc::<Dict>::downcast(vm.modules()).expect("original modules");
    let key = intern::intern_static(&mut vm.rt, "rebound").expect("key");
    dict::setitem(&mut vm.rt, original, key, Value::NONE).expect("original None entry");
    let replacement = module::new(&mut vm.rt, key).expect("module").value(&vm.rt);
    let active = dict::new(&mut vm.rt).expect("active modules");
    dict::setitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(active).expect("dict"),
        key,
        replacement,
    )
    .expect("replacement");
    let modules = intern::intern_static(&mut vm.rt, "modules").expect("field");
    attribute::setattr(&mut vm.rt, sys, modules, active).expect("rebind modules");
    assert_eq!(
        load(&mut vm, "rebound", &[]).expect("active replacement"),
        replacement
    );
    assert_eq!(
        load(&mut vm, "rebound", &[]).expect("active cache requires another audit"),
        replacement
    );
    assert_eq!(list::len(rows), 3);
    for index in 1..3 {
        let row = Gc::<objects::tuple::Tuple>::downcast(list::item_at(rows, index).expect("row"))
            .expect("tuple");
        assert_eq!(support::text(objects::tuple::item(row, 0)), "rebound");
    }
}

#[test]
fn relative_import_and_argument_errors_match_oracle() {
    let sources = Sources::new();
    let mut vm = fixture(vm::Driver::Match, false, &sources);
    let x = intern::intern_static(&mut vm.rt, "x").expect("name");
    let cases = [
        (
            support::int(1),
            Value::NONE,
            support::int(0),
            "TypeError: module name must be a string",
        ),
        (
            x,
            Value::NONE,
            support::int(-1),
            "ValueError: level must be >= 0",
        ),
        (
            x,
            Value::NONE,
            support::int(1),
            "TypeError: globals must be a dict or a frozendict",
        ),
    ];
    for (name, globals, level, expected) in cases {
        assert!(
            import::import_name(&mut vm, name, globals, Value::NONE, Value::NONE, level).is_err()
        );
        assert_eq!(support::describe_pending(&mut vm), expected);
    }
    let globals = dict::new(&mut vm.rt).expect("globals");
    assert!(
        import::import_name(
            &mut vm,
            x,
            globals,
            Value::NONE,
            Value::NONE,
            support::int(1)
        )
        .is_err()
    );
    assert_eq!(
        support::describe_pending(&mut vm),
        "KeyError: \"'__name__' not in globals\""
    );
    let package = string::from_str(&mut vm.rt, "pkg").expect("package");
    let key = vm.rt.name(Name::Package);
    dict::setitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(globals).expect("dict"),
        key,
        package,
    )
    .expect("package");
    assert!(
        import::import_name(
            &mut vm,
            x,
            globals,
            Value::NONE,
            Value::NONE,
            support::int(2)
        )
        .is_err()
    );
    assert_eq!(
        support::describe_pending(&mut vm),
        "ImportError: attempted relative import beyond top-level package"
    );
}

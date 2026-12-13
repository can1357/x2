//! Native imports: module caching, meta/path finder protocols, source packages and PEP 263.
//!
//! The default `FileFinder` loads source files, extension modules and sourceless `.pyc`
//! files (x2's format; a CPython `.pyc` fails the magic-number check); its loaders become
//! `importlib.machinery`'s classes once `_frozen_importlib_external` loads (ADR 0116).
//! Custom meta/path finders can supply any loader, including zip loaders. Path hooks and
//! importer-cache entries are authoritative.
//! `FileFinder` keeps CPython's listing of its directory (`_path_cache`, refreshed when the
//! directory's mtime changes or after `invalidate_caches()`, from the process's listings in
//! `listing`) and stats only listed names;
//! `PathFinder` invalidation visits custom entry finders and refreshes namespace paths.
//! The source loader's `exec_module` runs a registered native library module in place of a
//! pinned standard-library file (`port`, ADR 0217).
use core::hint::cold_path;

use crate::gil::Wait;
use crate::modules::text;
use crate::native::{NativeInit, NativeModule, NativePhase};
use crate::{StateKey, TypeKey, VmThread, call, function, module, modules, source};
use abi::Value;
use objects::dict::{self, Dict};
use objects::instance::{self, Instance};
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, InstanceLayout, MethodDef, Name, NativeFn, PyResult, Raised, Rt, Type,
    TypeFlags, attribute, attrs, call as object_call, container, intern, list, number, repr, set,
    string, tuple, typeops,
};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

mod lazy;
mod listing;
mod locks;
mod owned;
mod port;

pub use lazy::{
    LAZY_IMPORT_TYPE, init_lazy_imports, is_lazy, lazy_import_builtin, lazy_imports_all,
    lazy_imports_filter, reify, set_lazy_attributes, set_lazy_imports_all, set_lazy_imports_filter,
};
pub(crate) use lazy::{import_eager, is_resolving, load_lazy_submodule};
pub use locks::ModuleLocks;
pub use port::{
    LibraryPort, NativeStdlib, PortModule, exec_members, load_members, register_port,
    set_native_stdlib,
};

/// `IMPORT_NAME` with its C operand: `level << 2 | mode` (PEP 810 mode: 0 plain, 1 `lazy`,
/// 2 never lazy).
pub(crate) fn import_name_flags(
    vm: &mut VmThread,
    name: Value,
    fromlist: Value,
    flags: usize,
) -> PyResult<Value> {
    let level = i64::try_from(flags >> 2).expect("a WIDE operand fits i64");
    let level = Value::int(level).expect("a WIDE operand fits an immediate int");
    lazy::import_name_mode(vm, name, fromlist, level, flags & 3)
}

/// Can x2's own standard-library modules (ADR 0165) be imported?
///
/// False with `X2_OWN_LIB=0` and when no user cache directory can hold them; the pinned
/// standard library's modules are imported then.
pub fn owned_library_available() -> bool {
    owned::available()
}

/// The standard library x2 runs against, resolved once per process (ADR 0176).
#[derive(Debug, PartialEq, Eq)]
struct Stdlib {
    /// The directory.
    path: PathBuf,
    /// Is its importlib bootstrap the one the build compiled into the binary, so the frozen
    /// blob may stand in for its sources?
    frozen_bootstrap: bool,
}

/// The process's [`Stdlib`].
static STDLIB: LazyLock<Stdlib> = LazyLock::new(|| {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(library) = crate::standalone::library() {
        return Stdlib { path: library.to_path_buf(), frozen_bootstrap: true };
    }
    resolve_stdlib(
        std::env::var_os("X2_STDLIB"),
        crate::program::install(),
        Path::new(env!("X2_BUILD_STDLIB")),
        env!("X2_BOOTSTRAP_DIGEST"),
    )
});

/// The standard library directory, resolved once per process (ADR 0176).
///
/// `X2_STDLIB` when set, else the `lib/python3.15` of the installation the binary belongs
/// to ([`crate::program::install`]), else the build-time pin of the oracle's standard library
/// (the virtual `/lib/python3.15` directory in the browser).
pub fn default_stdlib_path() -> &'static Path {
    &STDLIB.path
}

/// The [`Stdlib`] for an `X2_STDLIB` value, the installation the binary belongs to, the
/// build's pinned standard library and the build's bootstrap digest: an override is
/// authoritative and keeps the frozen bootstrap only when it names the pin; an installation's
/// copy keeps it when its landmark records the build's digest.
fn resolve_stdlib(
    override_path: Option<std::ffi::OsString>,
    install: Option<&crate::program::Install>,
    pin: &Path,
    digest: &str,
) -> Stdlib {
    if let Some(path) = override_path {
        let path = PathBuf::from(path);
        return Stdlib {
            frozen_bootstrap: path == pin,
            path,
        };
    }
    match install {
        Some(install) => Stdlib {
            path: install.stdlib(),
            frozen_bootstrap: install.bootstrap_digest == digest,
        },
        None => Stdlib {
            path: pin.to_path_buf(),
            frozen_bootstrap: true,
        },
    }
}

/// Registers a multi-phase initializer without allocating any Python module objects.
pub fn register_native(vm: &mut VmThread, name: &'static str, init: NativeInit) {
    vm.register_native_initializer(
        name,
        NativeModule {
            init,
            phase: NativePhase::Multi,
        },
    );
}

/// Registers a single-phase initializer whose first populated namespace is snapshotted.
pub fn register_native_single_phase(vm: &mut VmThread, name: &'static str, init: NativeInit) {
    vm.register_native_initializer(
        name,
        NativeModule {
            init,
            phase: NativePhase::Single,
        },
    );
}

/// Returns the sorted native init-table names, including the two eager core modules (the
/// frozen bootstrap modules are not built-in, as in CPython).
pub fn native_module_names(vm: &VmThread) -> Vec<&'static str> {
    let mut names: Vec<_> = vm
        .native_initializer_names()
        .filter(|name| !FROZEN_BOOTSTRAP.contains(name))
        .chain(["builtins", "sys"])
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Native __import__ entry point; builtins installs this exact function for identity guards.
pub fn import_builtin(
    rt: &mut Rt,
    _this: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    const NAMES: [&str; 5] = ["name", "globals", "locals", "fromlist", "level"];
    let keys = Gc::<tuple::Tuple>::downcast(kwnames);
    let nkw = keys.map_or(0, tuple::len);
    let npos = args.len() - nkw;
    if npos > NAMES.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("__import__() takes at most 5 arguments ({npos} given)"),
        ));
    }
    // An omitted `globals` stays `UNBOUND`: CPython passes NULL, which `resolve_name` reports
    // as a missing `__name__` where an explicit `None` is a `TypeError`.
    let mut values = [
        Value::UNBOUND,
        Value::UNBOUND,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    ];
    values[..npos].copy_from_slice(&args[..npos]);
    if npos == 0
        && !keys.is_some_and(|keys| {
            (0..nkw).any(|i| text(tuple::item(keys, i)).as_deref() == Some("name"))
        })
    {
        return Err(rt.raise(
            Exc::TypeError,
            "__import__() missing required argument 'name' (pos 1)",
        ));
    }
    if let Some(keys) = keys {
        for i in 0..nkw {
            let key = text(tuple::item(keys, i)).unwrap_or_default();
            let Some(index) = NAMES.iter().position(|name| *name == key) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("__import__() got an unexpected keyword argument '{key}'"),
                ));
            };
            if index < npos {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "argument for __import__() given by name ('{key}') and position ({})",
                        index + 1
                    ),
                ));
            }
            values[index] = args[npos + i];
        }
    }
    // SAFETY: native builtins receive the runtime of the running interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    import_name(vm, values[0], values[1], values[2], values[3], values[4])
}

/// CPython's `PyImport_Import`, behind `Rt::import_module` and pickle's global lookups.
///
/// Imports `name` (absolute, possibly dotted) through the innermost frame's
/// `__builtins__.__import__` (the interpreter's builtins when no Python code runs) with that
/// frame's globals, an empty fromlist and level 0, then returns `sys.modules[name]`. A replaced
/// `builtins.__import__` sees the import; the unreplaced native importer is called directly.
/// `KeyError: name` when the import left no `sys.modules` entry.
pub fn import_module(vm: &mut VmThread, name: Value) -> PyResult<Value> {
    let (globals, builtins) = match vm.python_frames().next() {
        Some(frame) if !frame.function.code().has_flags(compiler::CodeFlags::JS) => {
            (frame.function.globals(), frame.function.builtins())
        }
        Some(frame) => (frame.function.globals(), vm.builtins()),
        None => (dict::new(&mut vm.rt)?, vm.builtins()),
    };
    let fromlist = list::from_slice(&mut vm.rt, &[])?;
    let level = Value::int(0).expect("0 is an immediate int");
    import_eager(vm, builtins, globals, globals, name, fromlist, level)?;
    let found = match Gc::<dict::Dict>::downcast(vm.modules()) {
        Some(modules) => dict::lookup(&mut vm.rt, modules, name)?,
        None => None,
    };
    found.ok_or_else(|| vm.rt.raise(Exc::KeyError, name))
}

/// Recognizes the original native __import__ by its entry point, never by its name.
pub(crate) fn is_default_import(value: Value) -> bool {
    let Some(def) = objects::descr::native_def(value) else {
        return false;
    };
    let objects::MethodKind::Method(NativeFn::Keywords(f)) = def.kind else {
        return false;
    };
    std::ptr::fn_addr_eq(
        f,
        import_builtin as fn(&mut Rt, Value, &[Value], Value) -> PyResult<Value>,
    )
}

/// Implements the default __import__, without consulting `meta_path` or importlib.
pub fn import_name(
    vm: &mut VmThread,
    name: Value,
    globals: Value,
    _locals: Value,
    fromlist: Value,
    level: Value,
) -> PyResult<Value> {
    let level = number::index(&mut vm.rt, level)?;
    let level = objects::int::to_i64(level)
        .and_then(|level| i32::try_from(level).ok())
        .ok_or_else(|| {
            vm.rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })?;
    let requested_name = name;
    let Some(name) = text(name) else {
        return Err(vm.rt.raise(Exc::TypeError, "module name must be a string"));
    };
    if level < 0 {
        return Err(vm.rt.raise(Exc::ValueError, "level must be >= 0"));
    }
    let absolute_name = absolute_name(vm, requested_name, globals, level)?;
    let absolute = text(absolute_name).expect("absolute module names are str");
    let modules = original_modules(vm)?;
    let preloaded =
        dict::lookup(&mut vm.rt, modules, absolute_name)?.filter(|value| !value.is_none());
    let result = find_and_load_named(vm, &absolute, absolute_name)?;
    if preloaded == Some(result) {
        lazy::cached_import(vm, absolute_name, result)?;
    }
    if number::truthy(&mut vm.rt, fromlist)? {
        let path_key = vm.rt.name(Name::Path);
        if attribute::getattr_opt(&mut vm.rt, result, path_key)?.is_some() {
            handle_fromlist(vm, result, fromlist, FromList::Explicit)?;
        }
        return Ok(result);
    }
    if level == 0 {
        let Some((head, _)) = absolute.split_once('.') else {
            return Ok(result);
        };
        // CPython imports the head through `PyImport_ImportModuleLevelObject`, whose empty-name
        // check makes `__import__('.os')` a `ValueError` after `.os` itself loaded.
        if head.is_empty() {
            return Err(vm.rt.raise(Exc::ValueError, "Empty module name"));
        }
        return find_and_load(vm, head);
    }
    if name.is_empty() || !name.contains('.') {
        return Ok(result);
    }
    let head = name.split('.').next().expect("nonempty name");
    let prefix_len = absolute.len() - name.len();
    find_and_load(vm, &format!("{}{head}", &absolute[..prefix_len]))
}

/// The absolute module name of `name` imported at `level` from `globals`
/// (`_PyImport_GetAbsName`): `name` itself at level 0.
fn absolute_name(vm: &mut VmThread, name: Value, globals: Value, level: i32) -> PyResult<Value> {
    let Some(text) = text(name) else {
        return Err(vm.rt.raise(Exc::TypeError, "module name must be a string"));
    };
    if level <= 0 {
        if text.is_empty() {
            return Err(vm.rt.raise(Exc::ValueError, "Empty module name"));
        }
        return Ok(name);
    }
    let package = resolve_package(vm, globals)?;
    if package.is_empty() {
        return Err(vm.rt.raise(
            Exc::ImportError,
            "attempted relative import with no known parent package",
        ));
    }
    let mut base = package.as_str();
    for _ in 1..level {
        let Some((parent, _)) = base.rsplit_once('.') else {
            return Err(vm.rt.raise(
                Exc::ImportError,
                "attempted relative import beyond top-level package",
            ));
        };
        base = parent;
    }
    if text.is_empty() {
        string::from_str(&mut vm.rt, base)
    } else {
        string::from_str(&mut vm.rt, &format!("{base}.{text}"))
    }
}

fn resolve_package(vm: &mut VmThread, globals: Value) -> PyResult<String> {
    if globals == Value::UNBOUND {
        return Err(vm.rt.raise(Exc::KeyError, "'__name__' not in globals"));
    }
    let Some(globals) = dict::storage(globals) else {
        return Err(vm
            .rt
            .raise(Exc::TypeError, "globals must be a dict or a frozendict"));
    };
    let package_key = vm.rt.name(Name::Package);
    let package = dict::lookup(&mut vm.rt, globals, package_key)?.filter(|value| !value.is_none());
    let spec_key = vm.rt.name(Name::Spec);
    let spec = dict::lookup(&mut vm.rt, globals, spec_key)?.filter(|value| !value.is_none());
    if let Some(package) = package {
        let resolved =
            text(package).ok_or_else(|| vm.rt.raise(Exc::TypeError, "package must be a string"))?;
        if let Some(spec) = spec {
            let parent_key = intern::intern_static(&mut vm.rt, "parent")?;
            let parent = attribute::getattr(&mut vm.rt, spec, parent_key)?;
            if objects::compare::compare_bool(&mut vm.rt, package, parent, objects::RichOp::Ne)? {
                let category = vm.rt.ty(BuiltinType::DeprecationWarning).value(&vm.rt);
                vm.warn(category, "__package__ != __spec__.parent", 1)?;
            }
        }
        return Ok(resolved);
    }
    if let Some(spec) = spec {
        let parent_key = intern::intern_static(&mut vm.rt, "parent")?;
        let parent = attribute::getattr(&mut vm.rt, spec, parent_key)?;
        return text(parent).ok_or_else(|| {
            vm.rt
                .raise(Exc::TypeError, "__spec__.parent must be a string")
        });
    }
    let category = vm.rt.ty(BuiltinType::ImportWarning).value(&vm.rt);
    vm.warn(
        category,
        "can't resolve package from __spec__ or __package__, falling back on __name__ and __path__",
        1,
    )?;
    let name_key = vm.rt.name(Name::DunderName);
    let name = dict::lookup(&mut vm.rt, globals, name_key)?
        .ok_or_else(|| vm.rt.raise(Exc::KeyError, "'__name__' not in globals"))?;
    let name =
        text(name).ok_or_else(|| vm.rt.raise(Exc::TypeError, "__name__ must be a string"))?;
    let path_key = vm.rt.name(Name::Path);
    if dict::lookup(&mut vm.rt, globals, path_key)?.is_some() {
        return Ok(name);
    }
    Ok(name
        .rsplit_once('.')
        .map_or("", |(parent, _)| parent)
        .to_owned())
}

fn original_modules(vm: &mut VmThread) -> PyResult<Gc<Dict>> {
    Gc::<Dict>::downcast(vm.modules())
        .ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "unable to get sys.modules"))
}

fn sys_object(vm: &mut VmThread) -> PyResult<Option<Value>> {
    let canonical = vm.sys_module();
    if !canonical.is_none() {
        return Ok(Some(canonical));
    }
    if let Some(sys) = native_module(vm, "sys")? {
        return Ok(Some(sys));
    }
    let table = original_modules(vm)?;
    let key = intern::intern_static(&mut vm.rt, "sys")?;
    dict::lookup(&mut vm.rt, table, key)
}

fn module_table(vm: &mut VmThread) -> PyResult<Value> {
    if let Some(sys) = sys_object(vm)? {
        return get_attr(&mut vm.rt, sys, "modules");
    }
    Ok(original_modules(vm)?.value(&vm.rt))
}

fn module_lookup(vm: &mut VmThread, table: Value, key: Value) -> PyResult<Option<Value>> {
    if let Some(table) = Gc::<Dict>::exact(table) {
        return dict::lookup(&mut vm.rt, table, key);
    }
    let get = get_attr(&mut vm.rt, table, "get")?;
    let object_type = vm.rt.ty(BuiltinType::Object);
    let marker = instance::new(&mut vm.rt, object_type)?;
    let value = object_call::call(&mut vm.rt, get, &[key, marker], Value::NONE)?;
    Ok((value != marker).then_some(value))
}

fn module_pop(vm: &mut VmThread, table: Value, key: Value) -> PyResult<Value> {
    let pop = get_attr(&mut vm.rt, table, "pop")?;
    object_call::call(&mut vm.rt, pop, &[key], Value::NONE)
}

fn cached(vm: &mut VmThread, name: &str) -> PyResult<Option<Value>> {
    let original = original_modules(vm)?;
    let key = string::from_str(&mut vm.rt, name)?;
    let found = if let Some(value) = dict::lookup(&mut vm.rt, original, key)? {
        Some(value)
    } else {
        let active = module_table(vm)?;
        module_lookup(vm, active, key)?
    };
    match found {
        Some(value) if value.is_none() => Err(import_error(
            vm,
            Exc::ModuleNotFoundError,
            format!("import of {name} halted; None in sys.modules"),
            name,
            None,
        )),
        found => Ok(found),
    }
}

fn find_and_load(vm: &mut VmThread, name: &str) -> PyResult<Value> {
    let key = string::from_str(&mut vm.rt, name)?;
    find_and_load_named(vm, name, key)
}

fn audit_import(vm: &mut VmThread, name: Value) -> PyResult<()> {
    let mut fields = [Value::NONE; 3];
    if let Some(sys) = sys_object(vm)?.and_then(Gc::<module::Module>::downcast) {
        let namespace = module::namespace(sys);
        for (slot, field) in fields.iter_mut().zip(["path", "meta_path", "path_hooks"]) {
            let field = intern::intern_static(&mut vm.rt, field)?;
            *slot = dict::get_str(namespace, Gc::<Str>::downcast(field).expect("field name"))
                .unwrap_or(Value::NONE);
        }
    }
    // The array is on the native stack and therefore rooted while an audit hook runs Python.
    vm.audit(
        "import",
        &[name, Value::NONE, fields[0], fields[1], fields[2]],
    )
}

static IMPORT_TIME_HEADER: StateKey = StateKey::new("import.time_header");
static IMPORT_TIME_DEPTH: StateKey = StateKey::new("import.time_depth");
static IMPORT_TIME_CHILDREN: StateKey = StateKey::new("import.time_children");

/// An int kept in interpreter state (0 when unset).
fn state_int(vm: &VmThread, key: &'static StateKey) -> i64 {
    let value = vm.state(key);
    if value.is_int() { value.as_int() } else { 0 }
}

/// [`load_named`] with CPython's `-X importtime` report (`import_find_and_load`): the header
/// once, then per module loaded `import time: <self us> | <cumulative us> | <indent><name>`
/// on stderr, nested imports indented two spaces per level; with `-X importtime=2` a module
/// already in `sys.modules` prints `import time: cached    | cached     | <name>`.
fn find_and_load_named(vm: &mut VmThread, name: &str, name_value: Value) -> PyResult<Value> {
    let level = crate::program::flags(vm).import_time;
    if level == 0 {
        return load_named(vm, name, name_value);
    }
    let depth = state_int(vm, &IMPORT_TIME_DEPTH);
    let indent = usize::try_from(depth * 2).unwrap_or(0);
    let table = original_modules(vm)?;
    if dict::lookup(&mut vm.rt, table, name_value)?.is_some_and(|value| !value.is_none()) {
        if level >= 2 {
            eprintln!("import time: cached    | cached     | {:indent$}{name}", "");
        }
        return load_named(vm, name, name_value);
    }
    if vm.state(&IMPORT_TIME_HEADER) != Value::TRUE {
        eprintln!("import time: self [us] | cumulative | imported package");
        vm.set_state(&IMPORT_TIME_HEADER, Value::TRUE);
    }
    let saved = state_int(vm, &IMPORT_TIME_CHILDREN);
    let int = |value: i64| Value::int(value).unwrap_or(Value::int(0).expect("zero"));
    vm.set_state(&IMPORT_TIME_DEPTH, int(depth + 1));
    vm.set_state(&IMPORT_TIME_CHILDREN, int(0));
    let start = std::time::Instant::now();
    let result = load_named(vm, name, name_value);
    let cumulative = i64::try_from(start.elapsed().as_nanos()).unwrap_or(i64::MAX >> 2);
    let children = state_int(vm, &IMPORT_TIME_CHILDREN);
    vm.set_state(&IMPORT_TIME_DEPTH, int(depth));
    eprintln!(
        "import time: {:9} | {:10} | {:indent$}{name}",
        (cumulative - children) / 1000,
        cumulative / 1000,
        ""
    );
    vm.set_state(&IMPORT_TIME_CHILDREN, int(saved + cumulative));
    result
}

/// Finds and loads `name` unless `sys.modules` has it (CPython's `import_find_and_load`).
fn load_named(vm: &mut VmThread, name: &str, name_value: Value) -> PyResult<Value> {
    load_module_named(vm, name, name_value, false).map(|found| found.expect("an eager load"))
}

/// `importlib._bootstrap._find_and_load_lazy_submodule`: `None` when the parent is not a
/// package or no finder knows `name`, instead of `ModuleNotFoundError`.
fn find_and_load_lazy_submodule(vm: &mut VmThread, name: Value) -> PyResult<Option<Value>> {
    let text = text(name).expect("submodule names are str");
    load_module_named(vm, &text, name, true)
}

/// [`load_named`]; with `lazy_submodule`, a missing module is `Ok(None)`.
fn load_module_named(
    vm: &mut VmThread,
    name: &str,
    name_value: Value,
    lazy_submodule: bool,
) -> PyResult<Option<Value>> {
    let original = original_modules(vm)?;
    if let Some(value) =
        dict::lookup(&mut vm.rt, original, name_value)?.filter(|value| !value.is_none())
    {
        return wait_initialized(vm, name, name_value, value, lazy_submodule);
    }
    if crate::program::site_pending(vm)
        && !SITE_INDEPENDENT.contains(&name)
        && !known_native(vm, name)?
    {
        // A JS main's deferred `site` runs before the first import it could affect.
        crate::program::ensure_site(vm)?;
        return load_module_named(vm, name, name_value, lazy_submodule);
    }
    vm.rt.check_native_stack(" while importing a module")?;
    // CPython audits a missing/None entry in its interpreter cache before consulting the
    // Python-visible sys.modules mapping, including when that mapping was rebound.
    audit_import(vm, name_value)?;
    let active = module_table(vm)?;
    if let Some(value) = module_lookup(vm, active, name_value)? {
        if value.is_none() {
            return Err(import_error(
                vm,
                Exc::ModuleNotFoundError,
                format!("import of {name} halted; None in sys.modules"),
                name,
                None,
            ));
        }
        return wait_initialized(vm, name, name_value, value, lazy_submodule);
    }
    // `_find_and_load_unlocked` imports a parent only when the text before the last dot is
    // nonempty: `.os` is searched like a top-level module.
    let (parent, path, leaf) = if let Some((parent_name, leaf)) = name.rsplit_once('.')
        && !parent_name.is_empty()
    {
        let parent = find_and_load(vm, parent_name)?;
        let active = module_table(vm)?;
        if let Some(value) = module_lookup(vm, active, name_value)?.filter(|value| !value.is_none())
        {
            return Ok(Some(value));
        }
        let key = vm.rt.name(Name::Path);
        let path = if lazy_submodule {
            attribute::getattr_opt(&mut vm.rt, parent, key)?
        } else {
            match attribute::getattr(&mut vm.rt, parent, key) {
                Ok(path) => Some(path),
                Err(_) if vm.rt.pending_matches(Exc::AttributeError) => None,
                Err(raised) => return Err(raised),
            }
        };
        let Some(path) = path else {
            if lazy_submodule {
                return Ok(None);
            }
            // CPython raises this `from None` while handling the `AttributeError` for
            // `__path__`, which stays its (suppressed) `__context__`.
            let missing = vm.rt.take_exception();
            let _ = import_error(
                vm,
                Exc::ModuleNotFoundError,
                format!("No module named '{name}'; '{parent_name}' is not a package"),
                name,
                None,
            );
            let error = vm.rt.take_exception();
            for (field, value) in [
                (Name::Context, missing),
                (Name::SuppressContext, Value::TRUE),
            ] {
                if let Some(Err(raised)) =
                    objects::exceptions::set_chain_field(&mut vm.rt, error, field, value)
                {
                    return Err(raised);
                }
            }
            return Err(vm.rt.raise_value(error));
        };
        (Some(parent), path, leaf)
    } else {
        (None, Value::NONE, name)
    };
    if !acquire_module_lock(vm, name)? {
        // A circular import split across threads: accept a partially initialized module.
        let active = module_table(vm)?;
        if let Some(value) = module_lookup(vm, active, name_value)?.filter(|value| !value.is_none())
        {
            return Ok(Some(value));
        }
        return Err(vm.rt.raise(
            Exc::RuntimeError,
            format!("deadlock detected by _ModuleLock('{name}')"),
        ));
    }
    let result = load_locked(vm, name, name_value, lazy_submodule, parent, path, leaf);
    release_module_lock(vm, name);
    result
}

/// The part of [`load_module_named`] that runs holding the module's import lock: finds,
/// creates and executes the module unless another thread loaded it meanwhile, and has x2's
/// [`adjuster`] of the module adjust it before it is returned ([`adjust_module`]).
fn load_locked(
    vm: &mut VmThread,
    name: &str,
    name_value: Value,
    lazy_submodule: bool,
    parent: Option<Value>,
    path: Value,
    leaf: &str,
) -> PyResult<Option<Value>> {
    let active = module_table(vm)?;
    if let Some(value) = module_lookup(vm, active, name_value)?.filter(|value| !value.is_none()) {
        return Ok(Some(value));
    }
    let spec = find_spec(vm, name_value, path, Value::NONE)?;
    if spec.is_none() {
        if lazy_submodule {
            return Ok(None);
        }
        return Err(import_error(
            vm,
            Exc::ModuleNotFoundError,
            format!("No module named '{name}'"),
            name,
            None,
        ));
    }
    let pending = pending_child(vm, parent, leaf)?;
    let result = load_spec(vm, spec);
    if let Err(raised) = result {
        let exception = vm.rt.take_exception();
        if let Some(children) = pending
            && pop_pending_child(&mut vm.rt, children).is_err()
        {
            return Err(vm.rt.raised());
        }
        let _ = raised;
        return Err(vm.rt.raise_value(exception));
    }
    if let Some(children) = pending {
        pop_pending_child(&mut vm.rt, children)?;
    }
    let result = result?;
    if let Some(adjuster) = adjuster(name) {
        adjust_module(vm, adjuster, result)?;
    }
    if let Some(parent) = parent {
        let key = string::from_str(&mut vm.rt, leaf)?;
        if attribute::setattr(&mut vm.rt, parent, key, result).is_err() {
            if !vm.rt.catch(Exc::AttributeError) {
                return Err(vm.rt.raised());
            }
            let parent_name = name.rsplit_once('.').expect("parent").0;
            let category = vm.rt.ty(BuiltinType::ImportWarning).value(&vm.rt);
            vm.warn(
                category,
                &format!("Cannot set an attribute on '{parent_name}' for child module '{leaf}'"),
                1,
            )?;
        }
    }
    // Set attributes to lazy submodules on the module.
    if lazy::set_lazy_attributes(vm, name_value).is_err() {
        if !vm.rt.pending_matches(Exc::Exception) {
            return Err(vm.rt.raised());
        }
        let exception = vm.rt.take_exception();
        let shown = repr::repr(&mut vm.rt, exception)?;
        let category = vm.rt.ty(BuiltinType::ImportWarning).value(&vm.rt);
        vm.warn(
            category,
            &format!(
                "Cannot set lazy attributes on '{name}': {}",
                text(shown).unwrap_or_default()
            ),
            1,
        )?;
    }
    Ok(Some(result))
}

/// The x2-owned module (ADR 0165) whose `adjust` function changes the module `name` once its
/// code has run: `_x2_tags` for a copy of `packaging`'s `tags` module, the standalone
/// distribution's (`packaging.tags`) or one vendored below another package
/// (`pip._vendor.packaging.tags`; ADR 0175), and `_x2_venv` for `venv` (ADR 0177).
fn adjuster(name: &str) -> Option<&'static str> {
    if name == "venv" {
        return Some("_x2_venv");
    }
    name.strip_suffix("packaging.tags")
        .is_some_and(|package| package.is_empty() || package.ends_with('.'))
        .then_some("_x2_tags")
}

/// Calls `adjust(module)` of the owned module `adjuster` on the just-executed `module`, before
/// the import that loaded it returns. Without x2's own library (ADR 0165) the module stays
/// as it is.
fn adjust_module(vm: &mut VmThread, adjuster: &str, module: Value) -> PyResult<()> {
    if !owned::available() {
        return Ok(());
    }
    let adjuster = find_and_load(vm, adjuster)?;
    let adjust = get_attr(&mut vm.rt, adjuster, "adjust")?;
    call::call_value(vm, adjust, &[module], Value::NONE)?;
    Ok(())
}

/// Takes the import lock of module `name` for the running thread, waiting with the GIL
/// released while another thread holds it (`locks`); `Ok(false)` when waiting would deadlock
/// (a circular import split across threads).
fn acquire_module_lock(vm: &mut VmThread, name: &str) -> PyResult<bool> {
    let me = vm.thread_serial();
    loop {
        match vm.module_locks_mut().try_take(name, me) {
            locks::Take::Taken => return Ok(true),
            locks::Take::Deadlock => return Ok(false),
            locks::Take::Wait(key) => {
                let waited = vm.park(Some(key), None);
                vm.module_locks_mut().end_wait(name, me);
                #[cfg(target_os = "emscripten")]
                if waited == Wait::Unavailable {
                    return Err(vm.rt.raise(
                        Exc::RuntimeError,
                        "cannot wait for a module lock in the browser",
                    ));
                }
                if waited == Wait::Interrupted {
                    vm.service_poll()?;
                }
            }
        }
    }
}

/// Releases one level of the import lock of module `name`, waking a waiter when it is free.
fn release_module_lock(vm: &mut VmThread, name: &str) {
    if let Some(key) = vm.module_locks_mut().release(name) {
        vm.unpark_one(key);
    }
}

/// Whether `module.__spec__._initializing` is true (CPython's `_is_initializing`).
fn is_initializing(vm: &mut VmThread, module: Value) -> PyResult<bool> {
    let key = vm.rt.name(Name::Spec);
    let Some(spec) =
        attribute::getattr_opt(&mut vm.rt, module, key)?.filter(|spec| !spec.is_none())
    else {
        return Ok(false);
    };
    let key = intern::intern_static(&mut vm.rt, "_initializing")?;
    let Some(flag) = attribute::getattr_opt(&mut vm.rt, spec, key)? else {
        return Ok(false);
    };
    number::truthy(&mut vm.rt, flag)
}

/// `module`, found in `sys.modules` for `name`; while another thread still executes it, waits
/// for that thread by taking and releasing the module's lock (CPython's `_find_and_load`).
/// A circular import split across threads accepts the partially initialized module; a module
/// whose loading thread failed (gone from `sys.modules`) is loaded here.
fn wait_initialized(
    vm: &mut VmThread,
    name: &str,
    name_value: Value,
    module: Value,
    lazy_submodule: bool,
) -> PyResult<Option<Value>> {
    if !vm.has_other_threads() || !is_initializing(vm, module)? {
        return Ok(Some(module));
    }
    if !acquire_module_lock(vm, name)? {
        return Ok(Some(module));
    }
    let found = module_table(vm).and_then(|active| module_lookup(vm, active, name_value));
    release_module_lock(vm, name);
    match found? {
        Some(value) if !value.is_none() => Ok(Some(value)),
        _ => load_module_named(vm, name, name_value, lazy_submodule),
    }
}

/// `-v`: `import 'name' # <repr(loader)>` on stderr after a module loaded
/// (`importlib._bootstrap._load_unlocked`'s verbose message); repr errors are dropped.
fn verbose_import(vm: &mut VmThread, name: Value, loader: Value) {
    let name = repr::repr(&mut vm.rt, name).ok().and_then(text);
    let loader = repr::repr(&mut vm.rt, loader).ok().and_then(text);
    vm.rt.clear_exception();
    if let (Some(name), Some(loader)) = (name, loader) {
        eprintln!("import {name} # {loader}");
    }
}

fn pending_child(vm: &mut VmThread, parent: Option<Value>, leaf: &str) -> PyResult<Option<Value>> {
    let Some(parent) = parent else {
        return Ok(None);
    };
    let key = vm.rt.name(Name::Spec);
    let Some(spec) =
        attribute::getattr_opt(&mut vm.rt, parent, key)?.filter(|value| !value.is_none())
    else {
        return Ok(None);
    };
    let key = intern::intern_static(&mut vm.rt, "_uninitialized_submodules")?;
    let Some(children) = attribute::getattr_opt(&mut vm.rt, spec, key)? else {
        return Ok(None);
    };
    let child = string::from_str(&mut vm.rt, leaf)?;
    let append = get_attr(&mut vm.rt, children, "append")?;
    object_call::call(&mut vm.rt, append, &[child], Value::NONE)?;
    Ok(Some(children))
}

fn load_spec(vm: &mut VmThread, spec: Value) -> PyResult<Value> {
    let loader = get_attr(&mut vm.rt, spec, "loader")?;
    let mut value = Value::NONE;
    if !loader.is_none() {
        if unshadowed_native(
            vm,
            loader,
            &SOURCE_LOADER_TYPE,
            SOURCE_METHODS,
            &["create_module"],
        )? {
            // The exact source loader's create_module always requests default allocation.
        } else if native_builtin_importer(vm, loader, "create_module")? {
            value = create_builtin(vm, spec)?;
        } else if let Some(create) = optional_attr(&mut vm.rt, loader, "create_module")? {
            value = object_call::call(&mut vm.rt, create, &[spec], Value::NONE)?;
        } else if optional_attr(&mut vm.rt, loader, "exec_module")?.is_some() {
            return Err(vm.rt.raise(
                Exc::ImportError,
                "loaders that define exec_module() must also define create_module()",
            ));
        }
    }
    let name = get_attr(&mut vm.rt, spec, "name")?;
    if value.is_none() {
        if Gc::<Str>::downcast(name).is_none() {
            return Err(vm.rt.raise(
                Exc::TypeError,
                format_args!(
                    "module() argument 'name' must be str, not {}",
                    vm.rt.type_name(name)
                ),
            ));
        }
        value = module::new(&mut vm.rt, name)?.value(&vm.rt);
    }
    initialize_module_attrs(vm, spec, value)?;
    set_attr(&mut vm.rt, spec, "_initializing", Value::TRUE)?;
    let result: PyResult<Value> = (|| {
        let name = get_attr(&mut vm.rt, spec, "name")?;
        let table = module_table(vm)?;
        container::setitem(&mut vm.rt, table, name, value)?;
        let loader = get_attr(&mut vm.rt, spec, "loader")?;
        let execution = if loader.is_none() {
            let locations = get_attr(&mut vm.rt, spec, "submodule_search_locations")?;
            if locations.is_none() {
                let name_text = text(name).unwrap_or_default();
                Err(import_error(
                    vm,
                    Exc::ImportError,
                    "missing loader".into(),
                    &name_text,
                    None,
                ))
            } else {
                Ok(Value::NONE)
            }
        } else if unshadowed_native(
            vm,
            loader,
            &SOURCE_LOADER_TYPE,
            SOURCE_METHODS,
            &["exec_module", "get_code"],
        )? {
            loader_exec_module(&mut vm.rt, loader, value)
        } else if unshadowed_native(
            vm,
            loader,
            &NAMESPACE_LOADER_TYPE,
            NAMESPACE_METHODS,
            &["exec_module"],
        )? {
            Ok(Value::NONE)
        } else if native_builtin_importer(vm, loader, "exec_module")? {
            exec_builtin(vm, value)
        } else {
            let execute = get_attr(&mut vm.rt, loader, "exec_module")?;
            object_call::call(&mut vm.rt, execute, &[value], Value::NONE)
        };
        if execution.is_err() {
            let pending = vm.rt.take_exception();
            let table = module_table(vm)?;
            if container::delitem(&mut vm.rt, table, name).is_err() && !vm.rt.catch(Exc::KeyError) {
                return Err(vm.rt.raised());
            }
            return Err(vm.rt.raise_value(pending));
        }
        let table = module_table(vm)?;
        let result = module_pop(vm, table, name)?;
        let table = module_table(vm)?;
        container::setitem(&mut vm.rt, table, name, result)?;
        if crate::program::flags(vm).verbose > 0 {
            verbose_import(vm, name, loader);
        }
        Ok(result)
    })();
    if result.is_err() {
        let pending = vm.rt.take_exception();
        if set_attr(&mut vm.rt, spec, "_initializing", Value::FALSE).is_err() {
            return Err(vm.rt.raised());
        }
        return Err(vm.rt.raise_value(pending));
    }
    set_attr(&mut vm.rt, spec, "_initializing", Value::FALSE)?;
    result
}

#[derive(Clone, Copy)]
enum AttributeInit {
    Missing,
    Replace,
}

fn initialize_import_attr(
    rt: &mut Rt,
    object: Value,
    name: &'static str,
    value: Value,
    mode: AttributeInit,
) -> PyResult<()> {
    let key = intern::intern_static(rt, name)?;
    if rt.is_exact(object, BuiltinType::Module) {
        let namespace = module::namespace(Gc::<module::Module>::downcast(object).expect("module"));
        if matches!(mode, AttributeInit::Missing)
            && dict::get_str(namespace, Gc::<Str>::downcast(key).expect("name"))
                .is_some_and(|value| !value.is_none())
        {
            return Ok(());
        }
        let getattr = rt.name(Name::GetAttr);
        if matches!(mode, AttributeInit::Replace)
            || dict::get_str(namespace, Gc::<Str>::downcast(getattr).expect("name")).is_none()
        {
            return dict::setitem(rt, namespace, key, value);
        }
    }
    if matches!(mode, AttributeInit::Missing)
        && attribute::getattr_opt(rt, object, key)?.is_some_and(|value| !value.is_none())
    {
        return Ok(());
    }
    match attribute::setattr(rt, object, key, value) {
        Err(_) if rt.catch(Exc::AttributeError) => Ok(()),
        result => result,
    }
}

fn initialize_module_attrs(vm: &mut VmThread, spec: Value, object: Value) -> PyResult<()> {
    let name = get_attr(&mut vm.rt, spec, "name")?;
    initialize_import_attr(&mut vm.rt, object, "__name__", name, AttributeInit::Missing)?;
    let mut loader = get_attr(&mut vm.rt, spec, "loader")?;
    let locations = get_attr(&mut vm.rt, spec, "submodule_search_locations")?;
    if loader.is_none() && !locations.is_none() {
        loader = new_loader(vm, name, locations, LoaderKind::Namespace)?;
        set_attr(&mut vm.rt, spec, "loader", loader)?;
        initialize_import_attr(
            &mut vm.rt,
            object,
            "__file__",
            Value::NONE,
            AttributeInit::Replace,
        )?;
    }
    initialize_import_attr(
        &mut vm.rt,
        object,
        "__loader__",
        loader,
        AttributeInit::Missing,
    )?;
    let parent = get_attr(&mut vm.rt, spec, "parent")?;
    initialize_import_attr(
        &mut vm.rt,
        object,
        "__package__",
        parent,
        AttributeInit::Missing,
    )?;
    initialize_import_attr(&mut vm.rt, object, "__spec__", spec, AttributeInit::Replace)?;
    if !locations.is_none() {
        initialize_import_attr(
            &mut vm.rt,
            object,
            "__path__",
            locations,
            AttributeInit::Missing,
        )?;
    }
    let location = get_attr(&mut vm.rt, spec, "has_location")?;
    if number::truthy(&mut vm.rt, location)? {
        let origin = get_attr(&mut vm.rt, spec, "origin")?;
        initialize_import_attr(
            &mut vm.rt,
            object,
            "__file__",
            origin,
            AttributeInit::Missing,
        )?;
    }
    Ok(())
}

fn optional_attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr_opt(rt, object, key)
}

/// True when `value` is an exact instance of the native class `key` (whose methods are
/// `methods`) on which every one of `names` is still the native method: not shadowed in the
/// instance's `__dict__`, nor replaced on the class or a base ([`native_in_place`]). The
/// paths that run those native methods directly check this first.
fn unshadowed_native(
    vm: &mut VmThread,
    value: Value,
    key: &'static TypeKey,
    methods: &'static [MethodDef],
    names: &[&'static str],
) -> PyResult<bool> {
    if !vm.is_registered_exact(value, key) {
        return Ok(false);
    }
    let ty = vm.rt.type_of(value);
    for &name in names {
        if !native_in_place(&mut vm.rt, ty, methods, name)? {
            return Ok(false);
        }
        let name = intern::intern_static(&mut vm.rt, name)?;
        if attrs::existing_dict(&vm.rt, value).is_some_and(|namespace| {
            dict::get_str(namespace, Gc::<Str>::downcast(name).expect("name")).is_some()
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// True while `name` on the class `ty` still resolves, through its MRO, to the native method
/// of `methods` that [`register_metadata_type`] installed. The import system's classes are
/// mutable, as CPython's Python classes are: a path that runs a native method directly
/// instead of looking it up must give way once an assignment replaced it on the class or a
/// base.
fn native_in_place(
    rt: &mut Rt,
    ty: Gc<Type>,
    methods: &'static [MethodDef],
    name: &'static str,
) -> PyResult<bool> {
    let key = intern::intern_static(rt, name)?;
    let key = Gc::<Str>::downcast(key).expect("interned name");
    Ok(objects::mro::lookup_cached(rt, ty, key)
        .and_then(objects::descr::native_def)
        .is_some_and(|def| methods.iter().any(|native| std::ptr::eq(native, def))))
}

/// True when `loader` is the native `BuiltinImporter` and its `name` is still the native
/// method, which a path may then run directly.
fn native_builtin_importer(vm: &mut VmThread, loader: Value, name: &'static str) -> PyResult<bool> {
    let Some(ty) = vm.registered_type(&BUILTIN_IMPORTER_TYPE) else {
        return Ok(false);
    };
    Ok(loader == ty.value(&vm.rt)
        && native_in_place(&mut vm.rt, ty, BUILTIN_IMPORTER_METHODS, name)?)
}

static PATH_FINDER_TYPE: TypeKey = TypeKey::new("PathFinder");
static FILE_FINDER_TYPE: TypeKey = TypeKey::new("FileFinder");
static PRISTINE_PATH_HOOK: StateKey = StateKey::new("import.pristine_path_hook");
/// The `sys.path_hooks[0]` installed at start-up: [`zip_path_hook`].
static PRISTINE_ZIP_HOOK: StateKey = StateKey::new("import.pristine_zip_hook");
/// `True` while [`zip_path_hook`] is importing `zipimport`, preventing re-entry when a zip
/// archive sits on `sys.path` ahead of the standard library.
static LOADING_ZIPIMPORT: StateKey = StateKey::new("import.loading_zipimport");
static IMPORT_HOOKS_INSTALLED: StateKey = StateKey::new("import.hooks_installed");
static NAMESPACE_EPOCH: StateKey = StateKey::new("import.namespace_epoch");

/// Installs the native meta/path finders after sys and the native init table exist.
///
/// `PathFinder` honors `path_hooks` and `path_importer_cache`, including custom path-entry
/// finders (for example zipimport). Its default `FileFinder` recognizes Python source, x2
/// extension modules (CPython's binaries are refused) and sourceless `.pyc` files. Source
/// loader methods support inspect, linecache and `pkgutil.get_data` without delegating
/// execution to host Python.
pub fn install_sys_import_hooks(vm: &mut VmThread) -> PyResult<()> {
    crate::js_runtime::register_ts_loader(load_ts_module);
    if vm.state(&IMPORT_HOOKS_INSTALLED) == Value::TRUE {
        return Ok(());
    }
    let sys = sys_object(vm)?.ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys module"))?;
    let builtin = register_metadata_type(
        vm,
        &BUILTIN_IMPORTER_TYPE,
        "BuiltinImporter",
        "_frozen_importlib",
        BUILTIN_IMPORTER_METHODS,
    )?
    .value(&vm.rt);
    let path = register_metadata_type(
        vm,
        &PATH_FINDER_TYPE,
        "PathFinder",
        "_frozen_importlib_external",
        PATH_FINDER_METHODS,
    )?
    .value(&vm.rt);
    let file = register_metadata_type(
        vm,
        &FILE_FINDER_TYPE,
        "FileFinder",
        "_frozen_importlib_external",
        FILE_FINDER_METHODS,
    )?
    .value(&vm.rt);
    let mut details = [Value::NONE; 4];
    let mut count = 0;
    for detail in default_loader_details(vm)?
        .into_iter()
        .filter(|detail| !detail.is_none())
    {
        details[count] = detail;
        count += 1;
    }
    let hook = path_hook_with_details(&mut vm.rt, file, &details[..count])?;
    vm.set_state(&PRISTINE_PATH_HOOK, hook);
    let zip_hook = objects::descr::new_native_function(&mut vm.rt, &ZIP_PATH_HOOK, Value::NONE)?;
    vm.set_state(&PRISTINE_ZIP_HOOK, zip_hook);
    let meta = list::from_slice(&mut vm.rt, &[builtin, path])?;
    let hooks = list::from_slice(&mut vm.rt, &[zip_hook, hook])?;
    set_attr(&mut vm.rt, sys, "meta_path", meta)?;
    set_attr(&mut vm.rt, sys, "path_hooks", hooks)?;
    if optional_attr(&mut vm.rt, sys, "path_importer_cache")?.is_none() {
        let cache = dict::new(&mut vm.rt)?;
        set_attr(&mut vm.rt, sys, "path_importer_cache", cache)?;
    }
    vm.set_state(&NAMESPACE_EPOCH, Value::int(0).expect("zero"));
    vm.set_state(&IMPORT_HOOKS_INSTALLED, Value::TRUE);
    register_native_single_phase(vm, FROZEN_BOOTSTRAP[0], init_frozen_bootstrap);
    register_native_single_phase(vm, FROZEN_BOOTSTRAP[1], init_frozen_bootstrap_external);
    Ok(())
}

/// CPython's frozen importlib bootstrap modules, loaded on first import.
const FROZEN_BOOTSTRAP: [&str; 2] = ["_frozen_importlib", "_frozen_importlib_external"];

/// Runs a frozen importlib module from its build-time bytecode, or from an override.
fn load_frozen(vm: &mut VmThread, index: usize) -> PyResult<Value> {
    let (name, file, bytes): (_, _, &'static [u8]) = match index {
        0 => (
            FROZEN_BOOTSTRAP[0],
            "_bootstrap",
            include_bytes!(concat!(env!("OUT_DIR"), "/_bootstrap.x2c")),
        ),
        _ => (
            FROZEN_BOOTSTRAP[1],
            "_bootstrap_external",
            include_bytes!(concat!(env!("OUT_DIR"), "/_bootstrap_external.x2c")),
        ),
    };
    let code = if STDLIB.frozen_bootstrap && !vm.has_audit_callbacks() {
        // SAFETY: these are build_frozen's embedded images, never filesystem data.
        let blob = unsafe { compiler::cache::Blob::from_embedded(bytes) };
        vm.load_blob(blob)?
    } else {
        // A standard library whose bootstrap may differ from the blob's sources is
        // authoritative. Keep the previous source/cache path when audit callbacks could
        // observe a cold compile.
        let path = STDLIB.path.join("importlib").join(format!("{file}.py"));
        let filename = format!("<frozen importlib.{file}>");
        source::compile_module(
            vm,
            &path,
            &filename,
            Some(name),
            &compiler::Options::default(),
        )?
    };
    let name = intern::intern_static(&mut vm.rt, name)?;
    let module = module::new(&mut vm.rt, name)?.value(&vm.rt);
    execute_code(vm, module, code)?;
    Ok(module)
}

/// `_frozen_importlib`: `importlib._bootstrap` set up as CPython's `_install` does
/// (`_setup(sys, _imp)`, which needs the module in `sys.modules`); the native importer
/// stays in `sys.meta_path`.
fn init_frozen_bootstrap(vm: &mut VmThread) -> PyResult<Value> {
    let module = load_frozen(vm, 0)?;
    // CPython has one `BuiltinImporter`: the class in `sys.meta_path` and every built-in
    // module's `__loader__` is `_frozen_importlib.BuiltinImporter` (pickle relies on it).
    let builtin = register_metadata_type(
        vm,
        &BUILTIN_IMPORTER_TYPE,
        "BuiltinImporter",
        "_frozen_importlib",
        BUILTIN_IMPORTER_METHODS,
    )?
    .value(&vm.rt);
    set_attr(&mut vm.rt, module, "BuiltinImporter", builtin)?;
    // Likewise one `ModuleSpec`: every built-in module's `__spec__` is a native spec, which
    // pickle finds as `_frozen_importlib.ModuleSpec`.
    let spec = register_metadata_type(
        vm,
        &SPEC_TYPE,
        "ModuleSpec",
        "_frozen_importlib",
        SPEC_METHODS,
    )?
    .value(&vm.rt);
    set_attr(&mut vm.rt, module, "ModuleSpec", spec)?;
    let name = intern::intern_static(&mut vm.rt, FROZEN_BOOTSTRAP[0])?;
    let table = original_modules(vm)?;
    dict::setitem(&mut vm.rt, table, name, module)?;
    let sys = sys_object(vm)?.ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys module"))?;
    let imp = find_and_load(vm, "_imp")?;
    let setup = get_attr(&mut vm.rt, module, "_setup")?;
    call::call_value(vm, setup, &[sys, imp], Value::NONE)?;
    Ok(module)
}

/// `_frozen_importlib_external`: `importlib._bootstrap_external` joined to
/// `_frozen_importlib` as CPython's `_install_external_importers` does, without adding
/// Python finders (the native path finder and hook stay in place).
fn init_frozen_bootstrap_external(vm: &mut VmThread) -> PyResult<Value> {
    let bootstrap = find_and_load(vm, FROZEN_BOOTSTRAP[0])?;
    let module = load_frozen(vm, 1)?;
    // One `NamespaceLoader`, as in CPython: namespace packages get the native loader, and
    // `_bootstrap._module_repr_from_spec` recognises it through this name.
    let loader = register_metadata_type(
        vm,
        &NAMESPACE_LOADER_TYPE,
        "NamespaceLoader",
        "_frozen_importlib_external",
        NAMESPACE_METHODS,
    )?
    .value(&vm.rt);
    set_attr(&mut vm.rt, module, "NamespaceLoader", loader)?;
    set_attr(&mut vm.rt, module, "_NamespaceLoader", loader)?;
    // One `NamespacePath`, as in CPython: every namespace package's `__path__` is this class.
    let ns_path = register_metadata_type(
        vm,
        &NAMESPACE_PATH_TYPE,
        "NamespacePath",
        "_frozen_importlib_external",
        NAMESPACE_PATH_METHODS,
    )?
    .value(&vm.rt);
    set_attr(&mut vm.rt, module, "NamespacePath", ns_path)?;
    set_attr(&mut vm.rt, module, "_NamespacePath", ns_path)?;
    // Likewise one class per finder and file loader: `importlib.machinery.PathFinder` is
    // the class in `sys.meta_path`, `importlib.machinery.FileFinder` is the class in
    // `sys.path_importer_cache`, and `importlib.machinery.SourceFileLoader` is the class of
    // every source module's loader, with CPython's MRO.
    for (key, name) in [
        (&PATH_FINDER_TYPE, "PathFinder"),
        (&FILE_FINDER_TYPE, "FileFinder"),
        (&SOURCE_LOADER_TYPE, "SourceFileLoader"),
        (&SOURCELESS_LOADER_TYPE, "SourcelessFileLoader"),
        (&EXTENSION_LOADER_TYPE, "ExtensionFileLoader"),
    ] {
        graft_loader(vm, module, key, name)?;
    }
    vm.set_state(&LOADERS_GRAFTED, Value::TRUE);
    let path = default_stdlib_path()
        .join("importlib")
        .join("_bootstrap_external.py");
    let file = string::from_str(&mut vm.rt, &path.to_string_lossy())?;
    set_attr(&mut vm.rt, module, "__file__", file)?;
    let install = get_attr(&mut vm.rt, module, "_set_bootstrap_module")?;
    call::call_value(vm, install, &[bootstrap], Value::NONE)?;
    set_attr(&mut vm.rt, bootstrap, "_bootstrap_external", module)?;
    Ok(module)
}

/// Makes the native file loader `key` the class `name` of `_bootstrap_external` (`module`):
/// it takes the Python class's bases (so its MRO and `isinstance` checks are CPython's) and
/// the methods the Python class itself defines that the native one lacks
/// (`SourceFileLoader.path_stats`/`set_data`, `SourcelessFileLoader.get_code`), then
/// replaces the Python class in the module, which `importlib.machinery` re-exports. A loader
/// type this interpreter never registered keeps the Python class.
fn graft_loader(
    vm: &mut VmThread,
    module: Value,
    key: &'static TypeKey,
    name: &'static str,
) -> PyResult<()> {
    let Some(native) = vm.registered_type(key) else {
        return Ok(());
    };
    let python = get_attr(&mut vm.rt, module, name)?;
    let Some(python) = Gc::<Type>::downcast(python) else {
        return Ok(());
    };
    let Some(bases) = Gc::<tuple::Tuple>::downcast(python.bases.get()) else {
        return Ok(());
    };
    let own = Gc::<Dict>::downcast(native.dict.get()).expect("type namespace");
    let defined = Gc::<Dict>::downcast(python.dict.get()).expect("type namespace");
    let mut cursor = 0;
    while let Some((attribute, value)) = dict::next_item(defined, &mut cursor) {
        let dunder =
            text(attribute).is_some_and(|key| key.starts_with("__") && key.ends_with("__"));
        if !dunder && dict::lookup(&mut vm.rt, own, attribute)?.is_none() {
            dict::setitem(&mut vm.rt, own, attribute, value)?;
        }
    }
    if std::ptr::eq(key, &SOURCELESS_LOADER_TYPE) {
        let getattr = vm.rt.name(Name::GetAttr);
        if dict::lookup(&mut vm.rt, own, getattr)?.is_some() {
            dict::delitem(&mut vm.rt, own, getattr)?;
        }
    }
    typeops::graft_bases(&mut vm.rt, native, bases)?;
    let native = native.value(&vm.rt);
    set_attr(&mut vm.rt, module, name, native)
}

/// CPython's implementation of the loader method `name` when `this` is an instance of a
/// subclass of the native loader `key`, or an exact instance on which one of `hooks` (the
/// methods CPython's `name` calls: `exec_module` runs `self.get_code`) is no longer the native
/// method ([`unshadowed_native`]): `super(native, this).name`, which calls the overrides
/// (`get_data`, `path_stats`, `source_to_code`, `get_code`) as CPython's `SourceLoader` does.
/// `None` for an exact instance whose `hooks` are native, whose native method behaves as
/// CPython's, or before [`graft_loader`] gave the native class CPython's bases.
fn inherited_loader_method(
    rt: &mut Rt,
    this: Value,
    key: &'static TypeKey,
    methods: &'static [MethodDef],
    name: &'static str,
    hooks: &[&'static str],
) -> PyResult<Option<Value>> {
    // SAFETY: native methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(native) = vm.registered_type(key) else {
        return Ok(None);
    };
    let ty = vm.rt.type_of(this);
    if !objects::mro::is_subtype(ty, native)
        || vm.state(&LOADERS_GRAFTED) != Value::TRUE
        || (ty == native && unshadowed_native(vm, this, key, methods, hooks)?)
    {
        return Ok(None);
    }
    let name = intern::intern_static(&mut vm.rt, name)?;
    let name = Gc::<Str>::downcast(name).expect("interned name");
    let (method, _) = objects::descr::super_lookup(&mut vm.rt, native, this, name, false)?;
    Ok(Some(method))
}

/// True while `BuiltinImporter.find_spec` and `PathFinder.find_spec` are the native methods,
/// so [`find_spec`] may search as the two would without calling them.
fn native_meta_finders(vm: &mut VmThread) -> PyResult<bool> {
    let (Some(builtin), Some(path_finder)) = (
        vm.registered_type(&BUILTIN_IMPORTER_TYPE),
        vm.registered_type(&PATH_FINDER_TYPE),
    ) else {
        return Ok(false);
    };
    Ok(
        native_in_place(&mut vm.rt, builtin, BUILTIN_IMPORTER_METHODS, "find_spec")?
            && native_in_place(&mut vm.rt, path_finder, PATH_FINDER_METHODS, "find_spec")?
            && native_in_place(&mut vm.rt, path_finder, PATH_FINDER_METHODS, "_get_spec")?
            && native_in_place(
                &mut vm.rt,
                path_finder,
                PATH_FINDER_METHODS,
                "_path_importer_cache",
            )?
            && native_in_place(&mut vm.rt, path_finder, PATH_FINDER_METHODS, "_path_hooks")?,
    )
}

fn find_spec(vm: &mut VmThread, name: Value, path: Value, target: Value) -> PyResult<Value> {
    let sys = sys_object(vm)?.ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys module"))?;
    let meta = get_attr(&mut vm.rt, sys, "meta_path")?;
    if meta.is_none() {
        return Err(vm.rt.raise(
            Exc::ImportError,
            "sys.meta_path is None, Python is likely shutting down",
        ));
    }
    let path_finder = vm
        .registered_type(&PATH_FINDER_TYPE)
        .map(|ty| ty.value(&vm.rt));
    if let Some(entries) = Gc::<list::List>::exact(meta) {
        let builtin = vm
            .registered_type(&BUILTIN_IMPORTER_TYPE)
            .map(|ty| ty.value(&vm.rt));
        if list::len(entries) == 2
            && list::item_at(entries, 0) == builtin
            && list::item_at(entries, 1) == path_finder
            && native_meta_finders(vm)?
        {
            if let Some(spec) = builtin_spec(vm, name)? {
                return Ok(spec);
            }
            if let Some(spec) = frozen_stdlib_spec(vm, name)? {
                return prefer_existing_spec(vm, name, spec);
            }
            let spec = path_find_spec(vm, name, path, target)?;
            return prefer_existing_spec(vm, name, spec);
        }
    }
    // CPython 3.14 snapshots meta_path: finder mutations take effect on the next import.
    let snapshot = snapshot_iterable(&mut vm.rt, meta)?;
    let entries = Gc::<list::List>::downcast(snapshot).expect("snapshot list");
    if list::len(entries) == 0 {
        let category = vm.rt.ty(BuiltinType::ImportWarning).value(&vm.rt);
        vm.warn(category, "sys.meta_path is empty", 1)?;
    }
    let table = module_table(vm)?;
    let reloading = module_lookup(vm, table, name)?.is_some();
    for index in 0..list::len(entries) {
        let finder = list::item_at(entries, index).expect("snapshot entry");
        // x2 has no `FrozenImporter` entry: it stands just ahead of the path finder, as in
        // CPython's default `meta_path`, so finders added elsewhere keep the frozen modules
        // off `sys.path` (`zipimport`, which the zip path hook imports, would otherwise be
        // searched for through that hook).
        let frozen = if Some(finder) == path_finder {
            frozen_stdlib_spec(vm, name)?
        } else {
            None
        };
        let spec = if let Some(spec) = frozen {
            spec
        } else {
            let Some(find) = optional_attr(&mut vm.rt, finder, "find_spec")? else {
                continue;
            };
            object_call::call(&mut vm.rt, find, &[name, path, target], Value::NONE)?
        };
        if spec.is_none() {
            continue;
        }
        return if reloading {
            Ok(spec)
        } else {
            prefer_existing_spec(vm, name, spec)
        };
    }
    Ok(Value::NONE)
}

/// The standard library's own spec for a module CPython freezes ([`FROZEN_STDLIB`]):
/// CPython's `FrozenImporter` precedes the path finder, so `site.py`, `os.py`, … on
/// `sys.path` never shadow those modules. `None` for other names or when the standard library
/// lacks the file.
///
/// The module is the file CPython froze, `<stdlib>/<name>.py` (names spelled exactly, known in
/// advance), confirmed with one `stat`: x2's own module for it first (ADR 0165), and the
/// directory's finder, which lists the directory, only when the file is missing.
fn frozen_stdlib_spec(vm: &mut VmThread, name: Value) -> PyResult<Option<Value>> {
    let Some(name_text) = text(name) else {
        return Ok(None);
    };
    if !FROZEN_STDLIB.contains(&name_text.as_str()) {
        return Ok(None);
    }
    let mut directory = default_stdlib_path().to_path_buf();
    if let Some((parent, _)) = name_text.rsplit_once('.') {
        directory.extend(parent.split('.'));
    }
    let mut candidate = directory.to_string_lossy().into_owned();
    let directory = string::from_str(&mut vm.rt, &candidate)?;
    let finder = frozen_finder(vm, directory)?;
    if let Some(spec) = owned_spec(vm, finder, name, &candidate)? {
        return Ok(Some(spec));
    }
    directory_prefix(&mut candidate);
    let leaf = name_text.rsplit('.').next().unwrap_or(&name_text);
    let _ = write!(candidate, "{leaf}.py");
    if Path::new(&candidate).is_file() {
        let mut loaders = Loaders::of(&mut vm.rt, finder)?;
        while let Some((suffix, class)) = loaders.next(&mut vm.rt)? {
            if crate::js_runtime::str_is(suffix, ".py") {
                return file_spec(vm, name, class, &candidate, Value::NONE).map(Some);
            }
        }
    }
    let spec = file_find_spec(vm, finder, name, Value::NONE)?;
    Ok((!spec.is_none()).then_some(spec))
}

/// The finders of the standard-library directories that hold [`FROZEN_STDLIB`] modules, by
/// directory (a dict): private to the importer, so `sys.path_importer_cache` does not gain
/// them, and kept so that each lists its directory once rather than per module.
static FROZEN_FINDERS: StateKey = StateKey::new("import.frozen_finders");

/// The interpreter's [`FROZEN_FINDERS`] dict, created on first use.
fn frozen_finders(vm: &mut VmThread) -> PyResult<Gc<Dict>> {
    let finders = vm.state(&FROZEN_FINDERS);
    if !finders.is_unbound() {
        return Ok(Gc::<Dict>::downcast(finders).expect("frozen finders"));
    }
    let finders = dict::new(&mut vm.rt)?;
    vm.set_state(&FROZEN_FINDERS, finders);
    Ok(Gc::<Dict>::downcast(finders).expect("new dict"))
}

/// The [`FROZEN_FINDERS`] finder of the standard-library directory `directory`.
fn frozen_finder(vm: &mut VmThread, directory: Value) -> PyResult<Value> {
    let finders = frozen_finders(vm)?;
    if let Some(finder) = dict::lookup(&mut vm.rt, finders, directory)? {
        return Ok(finder);
    }
    let finder = new_file_finder(vm, directory)?;
    dict::setitem(&mut vm.rt, finders, directory, finder)?;
    Ok(finder)
}

fn prefer_existing_spec(vm: &mut VmThread, name: Value, spec: Value) -> PyResult<Value> {
    if spec.is_none() {
        return Ok(spec);
    }
    let table = module_table(vm)?;
    if let Some(module) = module_lookup(vm, table, name)? {
        let key = vm.rt.name(Name::Spec);
        if let Some(existing) =
            attribute::getattr_opt(&mut vm.rt, module, key)?.filter(|value| !value.is_none())
        {
            return Ok(existing);
        }
    }
    Ok(spec)
}

fn snapshot_iterable(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::downcast(result).expect("list");
    let iterator = container::iter(rt, value)?;
    while let Some(item) = container::next(rt, iterator)? {
        list::append(rt, output, item)?;
    }
    Ok(result)
}

fn builtin_spec(vm: &mut VmThread, name: Value) -> PyResult<Option<Value>> {
    let name_text =
        text(name).ok_or_else(|| vm.rt.raise(Exc::TypeError, "module name must be a string"))?;
    if !known_native(vm, &name_text)? {
        return Ok(None);
    }
    let loader = register_metadata_type(
        vm,
        &BUILTIN_IMPORTER_TYPE,
        "BuiltinImporter",
        "_frozen_importlib",
        BUILTIN_IMPORTER_METHODS,
    )?
    .value(&vm.rt);
    let origin = if FROZEN_BOOTSTRAP.contains(&name_text.as_str()) {
        "frozen"
    } else {
        "built-in"
    };
    let origin = intern::intern_static(&mut vm.rt, origin)?;
    let spec = new_spec(vm, name, loader, origin, Value::NONE)?;
    set_attr(&mut vm.rt, spec, "_set_fileattr", Value::FALSE)?;
    clear_initializing(&mut vm.rt, spec)?;
    Ok(Some(spec))
}

fn clear_initializing(rt: &mut Rt, spec: Value) -> PyResult<()> {
    let namespace = attrs::existing_dict(rt, spec).expect("native spec namespace");
    let key = intern::intern_static(rt, "_initializing")?;
    match dict::delitem(rt, namespace, key) {
        Err(_) if rt.catch(Exc::KeyError) => Ok(()),
        result => result,
    }
}

fn sys_paths(vm: &mut VmThread) -> PyResult<Value> {
    let sys = sys_object(vm)?.ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys module"))?;
    get_attr(&mut vm.rt, sys, "path")
}

fn path_find_spec(
    vm: &mut VmThread,
    fullname: Value,
    path: Value,
    target: Value,
) -> PyResult<Value> {
    let path = if path.is_none() { sys_paths(vm)? } else { path };
    let portions = match search_path(vm, fullname, path, target)? {
        PathSearch::Spec(spec) => return Ok(spec),
        PathSearch::Portions(Some(portions)) if list::len(portions) != 0 => portions.value(&vm.rt),
        PathSearch::Portions(_) => return Ok(Value::NONE),
    };
    let spec = new_spec(vm, fullname, Value::NONE, Value::NONE, portions)?;
    clear_initializing(&mut vm.rt, spec)?;
    let locations = new_namespace_path(vm, fullname, portions)?;
    set_attr(&mut vm.rt, spec, "submodule_search_locations", locations)?;
    set_attr(&mut vm.rt, spec, "origin", Value::NONE)?;
    Ok(spec)
}

/// `PathFinder._get_spec`: the spec a path entry of `path` has for `fullname`, else a
/// loader-less spec whose locations are the namespace portions found (maybe none).
fn path_get_spec(
    vm: &mut VmThread,
    fullname: Value,
    path: Value,
    target: Value,
) -> PyResult<Value> {
    let portions = match search_path(vm, fullname, path, target)? {
        PathSearch::Spec(spec) => return Ok(spec),
        PathSearch::Portions(Some(portions)) => portions.value(&vm.rt),
        PathSearch::Portions(None) => list::from_slice(&mut vm.rt, &[])?,
    };
    let spec = new_spec(vm, fullname, Value::NONE, Value::NONE, portions)?;
    clear_initializing(&mut vm.rt, spec)?;
    Ok(spec)
}

/// What the entries of a search path know about a module ([`search_path`]).
enum PathSearch {
    /// The first spec that has a loader.
    Spec(Value),
    /// No such spec: the namespace portions the entries reported, in a list made for the
    /// first entry that reported any.
    Portions(Option<Gc<list::List>>),
}

/// Asks the finder of each string entry of `path` for `fullname`, as `PathFinder._get_spec`
/// does, without building the loader-less spec of a module no entry has.
fn search_path(
    vm: &mut VmThread,
    fullname: Value,
    path: Value,
    target: Value,
) -> PyResult<PathSearch> {
    let mut portions = None;
    let iterator = container::iter(&mut vm.rt, path)?;
    while let Some(entry) = container::next(&mut vm.rt, iterator)? {
        if Gc::<Str>::downcast(entry).is_none() {
            continue;
        }
        let finder = path_importer(vm, entry)?;
        if finder.is_none() {
            continue;
        }
        let spec = if unshadowed_native(
            vm,
            finder,
            &FILE_FINDER_TYPE,
            FILE_FINDER_METHODS,
            &["find_spec"],
        )? {
            file_find_spec(vm, finder, fullname, target)?
        } else {
            let find = get_attr(&mut vm.rt, finder, "find_spec")?;
            object_call::call(&mut vm.rt, find, &[fullname, target], Value::NONE)?
        };
        if spec.is_none() {
            continue;
        }
        let loader = get_attr(&mut vm.rt, spec, "loader")?;
        if !loader.is_none() {
            return Ok(PathSearch::Spec(spec));
        }
        let locations = get_attr(&mut vm.rt, spec, "submodule_search_locations")?;
        if locations.is_none() {
            return Err(vm.rt.raise(Exc::ImportError, "spec missing loader"));
        }
        let output = if let Some(output) = portions {
            output
        } else {
            let output = list::from_slice(&mut vm.rt, &[])?;
            *portions.insert(Gc::<list::List>::downcast(output).expect("list"))
        };
        let locations = container::iter(&mut vm.rt, locations)?;
        while let Some(location) = container::next(&mut vm.rt, locations)? {
            list::append(&mut vm.rt, output, location)?;
        }
    }
    Ok(PathSearch::Portions(portions))
}

/// CPython's `_PyImport_GetImporter` for the launcher: whether a path importer (a directory, a
/// zip file, or any `sys.path_hooks` entry) accepts the script path `path`, which then runs as
/// a `__main__` module (`python DIR`, `python app.zip`). The result is cached in
/// `sys.path_importer_cache` as for any path entry; `false` without `sys`.
pub(crate) fn has_path_importer(vm: &mut VmThread, path: &str) -> PyResult<bool> {
    // An interpreter without `sys` (embedded, no start-up) has no path importers.
    if vm.sys_module().is_none() {
        return Ok(false);
    }
    let entry = string::from_str(&mut vm.rt, path)?;
    Ok(!path_importer(vm, entry)?.is_none())
}

fn path_importer(vm: &mut VmThread, entry: Value) -> PyResult<Value> {
    let sys = sys_object(vm)?.ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys module"))?;
    let key = if Gc::<Str>::downcast(entry).is_some_and(|entry| string::len(entry) == 0) {
        let directory = match std::env::current_dir() {
            Ok(directory) => directory,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return Ok(Value::NONE);
            }
            Err(error) => return Err(os_error(&mut vm.rt, error, Path::new(""))),
        };
        string::from_str(&mut vm.rt, &directory.to_string_lossy())?
    } else {
        entry
    };
    let cache = get_attr(&mut vm.rt, sys, "path_importer_cache")?;
    match container::getitem(&mut vm.rt, cache, key) {
        Ok(finder) => return Ok(finder),
        Err(_) if vm.rt.catch(Exc::KeyError) => {}
        Err(raised) => return Err(raised),
    }
    let hooks = get_attr(&mut vm.rt, sys, "path_hooks")?;
    let default_hook = vm.state(&PRISTINE_PATH_HOOK);
    let zip_hook = vm.state(&PRISTINE_ZIP_HOOK);
    let loading_zipimport = vm.state(&LOADING_ZIPIMPORT) == Value::TRUE;
    let finder = if let Some(hooks) = Gc::<list::List>::exact(hooks)
        && list::len(hooks) == 2
        && list::item_at(hooks, 0) == Some(zip_hook)
        && list::item_at(hooks, 1) == Some(default_hook)
    {
        let name = text(key).expect("path string");
        if Path::new(&name).is_dir() {
            default_file_finder(vm, key)?
        } else if !is_zip_archive(&name) {
            // What the zip hook's `ImportError` would leave, without making one: every
            // script's start asks this of its own path.
            Value::NONE
        } else if loading_zipimport {
            // Do not recurse into importing `zipimport`, and do not cache `None` for this
            // archive while `zipimport` itself is being located.
            return Ok(Value::NONE);
        } else {
            match zip_path_hook(&mut vm.rt, Value::NONE, key) {
                Ok(finder) => finder,
                Err(_) if vm.rt.catch(Exc::ImportError) => Value::NONE,
                Err(raised) => return Err(raised),
            }
        }
    } else {
        search_path_hooks(vm, hooks, key)?
    };
    if finder.is_none() && loading_zipimport {
        return Ok(Value::NONE);
    }
    let cache = get_attr(&mut vm.rt, sys, "path_importer_cache")?;
    container::setitem(&mut vm.rt, cache, key, finder)?;
    Ok(finder)
}

fn import_pair(rt: &mut Rt, pair: Value) -> PyResult<(Value, Value)> {
    if let Some(pair) = Gc::<tuple::Tuple>::exact(pair) {
        let len = tuple::len(pair);
        if len == 2 {
            return Ok((tuple::item(pair, 0), tuple::item(pair, 1)));
        }
        return Err(pair_size_error(rt, len));
    }
    if let Some(pair) = Gc::<list::List>::exact(pair) {
        let len = list::len(pair);
        if len == 2 {
            return Ok((
                list::item_at(pair, 0).expect("length"),
                list::item_at(pair, 1).expect("length"),
            ));
        }
        return Err(pair_size_error(rt, len));
    }
    let iterator = container::iter(rt, pair)?;
    let left = container::next(rt, iterator)?.ok_or_else(|| {
        rt.raise(
            Exc::ValueError,
            "not enough values to unpack (expected 2, got 0)",
        )
    })?;
    let right = container::next(rt, iterator)?.ok_or_else(|| {
        rt.raise(
            Exc::ValueError,
            "not enough values to unpack (expected 2, got 1)",
        )
    })?;
    if container::next(rt, iterator)?.is_some() {
        return Err(rt.raise(Exc::ValueError, "too many values to unpack (expected 2)"));
    }
    Ok((left, right))
}

fn pair_size_error(rt: &mut Rt, len: usize) -> Raised {
    let message = if len < 2 {
        format!("not enough values to unpack (expected 2, got {len})")
    } else {
        format!("too many values to unpack (expected 2, got {len})")
    };
    rt.raise(Exc::ValueError, message)
}

fn finder_args(
    rt: &mut Rt,
    args: &[Value],
    kw: Value,
    names: &[&str],
    callable: &str,
) -> PyResult<[Value; 3]> {
    let keys = Gc::<tuple::Tuple>::downcast(kw);
    let nkw = keys.map_or(0, tuple::len);
    let npos = args.len() - nkw;
    if npos > names.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{callable}() takes from 2 to {} positional arguments but {} were given",
                names.len() + 1,
                npos + 1
            ),
        ));
    }
    let mut values = [Value::NONE; 3];
    values[..npos].copy_from_slice(&args[..npos]);
    let mut assigned = [false; 3];
    assigned[..npos].fill(true);
    if let Some(keys) = keys {
        for index in 0..nkw {
            let name = text(tuple::item(keys, index)).unwrap_or_default();
            let Some(slot) = names.iter().position(|candidate| *candidate == name) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{callable}() got an unexpected keyword argument '{name}'"),
                ));
            };
            if assigned[slot] {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{callable}() got multiple values for argument '{name}'"),
                ));
            }
            values[slot] = args[npos + index];
            assigned[slot] = true;
        }
    }
    if !assigned[0] {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{callable}() missing 1 required positional argument: '{}'",
                names[0]
            ),
        ));
    }
    Ok(values)
}

static PATH_FINDER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::class_method("find_spec", NativeFn::Keywords(path_finder_find)),
    MethodDef::class_method("_get_spec", NativeFn::Keywords(path_finder_get)),
    MethodDef::class_method(
        "_path_importer_cache",
        NativeFn::OneArg(path_finder_importer),
    ),
    MethodDef::class_method("_path_hooks", NativeFn::OneArg(path_finder_hook)),
    MethodDef::class_method(
        "invalidate_caches",
        NativeFn::NoArgs(path_finder_invalidate),
    ),
    MethodDef::class_method(
        "find_distributions",
        NativeFn::Keywords(path_finder_distributions),
    ),
    MethodDef::class_method("discover", NativeFn::Keywords(path_finder_discover)),
];

/// True when `class` is the native `PathFinder` and every listed method is still the native one.
fn native_path_finder(vm: &mut VmThread, class: Value, methods: &[&'static str]) -> PyResult<bool> {
    let Some(ty) = vm.registered_type(&PATH_FINDER_TYPE) else {
        return Ok(false);
    };
    if class != ty.value(&vm.rt) {
        return Ok(false);
    }
    for &name in methods {
        if !native_in_place(&mut vm.rt, ty, PATH_FINDER_METHODS, name)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn path_finder_find(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let [name, path, target] = finder_args(
        rt,
        args,
        kw,
        &["fullname", "path", "target"],
        "PathFinder.find_spec",
    )?;
    // SAFETY: finder methods receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if native_path_finder(
        vm,
        this,
        &["_get_spec", "_path_importer_cache", "_path_hooks"],
    )? {
        return path_find_spec(vm, name, path, target);
    }
    let path = if path.is_none() { sys_paths(vm)? } else { path };
    let get_spec = get_attr(&mut vm.rt, this, "_get_spec")?;
    let spec = object_call::call(&mut vm.rt, get_spec, &[name, path, target], Value::NONE)?;
    if spec.is_none() {
        return Ok(Value::NONE);
    }
    let loader = get_attr(&mut vm.rt, spec, "loader")?;
    if !loader.is_none() {
        return Ok(spec);
    }
    let locations = get_attr(&mut vm.rt, spec, "submodule_search_locations")?;
    if !number::truthy(&mut vm.rt, locations)? {
        return Ok(Value::NONE);
    }
    set_attr(&mut vm.rt, spec, "origin", Value::NONE)?;
    let callback = get_attr(&mut vm.rt, this, "_get_spec")?;
    let locations = new_namespace_path_with(vm, name, locations, callback)?;
    set_attr(&mut vm.rt, spec, "submodule_search_locations", locations)?;
    Ok(spec)
}
fn path_finder_get(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let [name, path, target] = finder_args(
        rt,
        args,
        kw,
        &["fullname", "path", "target"],
        "PathFinder._get_spec",
    )?;
    // SAFETY: finder methods receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if native_path_finder(vm, this, &["_path_importer_cache", "_path_hooks"])? {
        return path_get_spec(vm, name, path, target);
    }
    let portions_val = list::from_slice(&mut vm.rt, &[])?;
    let portions = Gc::<list::List>::downcast(portions_val).expect("list");
    let iterator = container::iter(&mut vm.rt, path)?;
    while let Some(entry) = container::next(&mut vm.rt, iterator)? {
        if Gc::<Str>::downcast(entry).is_none() {
            continue;
        }
        let importer = get_attr(&mut vm.rt, this, "_path_importer_cache")?;
        let finder = object_call::call(&mut vm.rt, importer, &[entry], Value::NONE)?;
        if finder.is_none() {
            continue;
        }
        let find = get_attr(&mut vm.rt, finder, "find_spec")?;
        let spec = object_call::call(&mut vm.rt, find, &[name, target], Value::NONE)?;
        if spec.is_none() {
            continue;
        }
        let loader = get_attr(&mut vm.rt, spec, "loader")?;
        if !loader.is_none() {
            return Ok(spec);
        }
        let locations = get_attr(&mut vm.rt, spec, "submodule_search_locations")?;
        if locations.is_none() {
            return Err(vm.rt.raise(Exc::ImportError, "spec missing loader"));
        }
        let locations = container::iter(&mut vm.rt, locations)?;
        while let Some(location) = container::next(&mut vm.rt, locations)? {
            list::append(&mut vm.rt, portions, location)?;
        }
    }
    let spec = new_spec(vm, name, Value::NONE, Value::NONE, portions_val)?;
    clear_initializing(&mut vm.rt, spec)?;
    Ok(spec)
}
fn path_finder_importer(rt: &mut Rt, this: Value, path: Value) -> PyResult<Value> {
    // SAFETY: finder methods receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if native_path_finder(vm, this, &["_path_hooks"])? {
        return path_importer(vm, path);
    }
    let sys = sys_object(vm)?.ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys module"))?;
    let key = if Gc::<Str>::downcast(path).is_some_and(|entry| string::len(entry) == 0) {
        let directory = match std::env::current_dir() {
            Ok(directory) => directory,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return Ok(Value::NONE);
            }
            Err(error) => return Err(os_error(&mut vm.rt, error, Path::new(""))),
        };
        string::from_str(&mut vm.rt, &directory.to_string_lossy())?
    } else {
        path
    };
    let cache = get_attr(&mut vm.rt, sys, "path_importer_cache")?;
    match container::getitem(&mut vm.rt, cache, key) {
        Ok(finder) => return Ok(finder),
        Err(_) if vm.rt.catch(Exc::KeyError) => {}
        Err(raised) => return Err(raised),
    }
    let hooks = get_attr(&mut vm.rt, this, "_path_hooks")?;
    let finder = object_call::call(&mut vm.rt, hooks, &[key], Value::NONE)?;
    if finder.is_none() && vm.state(&LOADING_ZIPIMPORT) == Value::TRUE {
        return Ok(Value::NONE);
    }
    let cache = get_attr(&mut vm.rt, sys, "path_importer_cache")?;
    container::setitem(&mut vm.rt, cache, key, finder)?;
    Ok(finder)
}
fn path_finder_hook(rt: &mut Rt, _this: Value, path: Value) -> PyResult<Value> {
    // SAFETY: finder methods receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let sys = sys_object(vm)?.ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys module"))?;
    let hooks = get_attr(&mut vm.rt, sys, "path_hooks")?;
    search_path_hooks(vm, hooks, path)
}
fn search_path_hooks(vm: &mut VmThread, hooks: Value, path: Value) -> PyResult<Value> {
    if !hooks.is_none() && !number::truthy(&mut vm.rt, hooks)? {
        let category = vm.rt.ty(BuiltinType::ImportWarning).value(&vm.rt);
        vm.warn(category, "sys.path_hooks is empty", 1)?;
    }
    let iterator = container::iter(&mut vm.rt, hooks)?;
    while let Some(hook) = container::next(&mut vm.rt, iterator)? {
        match object_call::call(&mut vm.rt, hook, &[path], Value::NONE) {
            Ok(value) => return Ok(value),
            Err(_) if vm.rt.catch(Exc::ImportError) => {}
            Err(raised) => return Err(raised),
        }
    }
    Ok(Value::NONE)
}
fn path_finder_invalidate(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    // SAFETY: finder methods receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let sys = sys_object(vm)?.ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys module"))?;
    let cache = get_attr(&mut vm.rt, sys, "path_importer_cache")?;
    let items = get_attr(&mut vm.rt, cache, "items")?;
    let items = object_call::call(&mut vm.rt, items, &[], Value::NONE)?;
    let items = snapshot_iterable(&mut vm.rt, items)?;
    let items = Gc::<list::List>::downcast(items).expect("snapshot");
    for index in 0..list::len(items) {
        let pair = list::item_at(items, index).expect("entry");
        let (name, finder) = import_pair(&mut vm.rt, pair)?;
        if finder.is_none() || text(name).is_none_or(|name| !Path::new(&name).is_absolute()) {
            let current = get_attr(&mut vm.rt, sys, "path_importer_cache")?;
            container::delitem(&mut vm.rt, current, name)?;
        } else if let Some(invalidate) = optional_attr(&mut vm.rt, finder, "invalidate_caches")? {
            object_call::call(&mut vm.rt, invalidate, &[], Value::NONE)?;
        }
    }
    let epoch = vm.state(&NAMESPACE_EPOCH);
    let epoch = if epoch.is_int() {
        epoch.as_int().wrapping_add(1)
    } else {
        1
    };
    vm.set_state(
        &NAMESPACE_EPOCH,
        Value::int(epoch).unwrap_or(Value::int(0).expect("zero")),
    );
    // The finders of the frozen standard-library modules are not in the importer cache.
    let frozen = frozen_finders(vm)?;
    let mut cursor = 0;
    while let Some((_, finder)) = dict::next_item(frozen, &mut cursor) {
        file_finder_invalidate(&mut vm.rt, finder)?;
    }
    if let Some(ty) = vm.registered_type(&NAMESPACE_PATH_TYPE) {
        let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
        let epoch = vm.state(&NAMESPACE_EPOCH);
        set_dict(&mut vm.rt, namespace, "_epoch", epoch)?;
        objects::slots::type_modified(&mut vm.rt, ty, objects::slots::Change::Attribute)?;
    }
    // Distribution caches exist only after metadata is imported; avoid importing a new
    // stdlib dependency solely to invalidate an otherwise nonexistent cache.
    if let Some(metadata) = cached(vm, "importlib.metadata")? {
        let finder = get_attr(&mut vm.rt, metadata, "MetadataPathFinder")?;
        let invalidate = get_attr(&mut vm.rt, finder, "invalidate_caches")?;
        object_call::call(&mut vm.rt, invalidate, &[], Value::NONE)?;
    }
    Ok(Value::NONE)
}
fn path_finder_distributions(
    rt: &mut Rt,
    _this: Value,
    args: &[Value],
    kw: Value,
) -> PyResult<Value> {
    let name = intern::intern_static(rt, "importlib.metadata")?;
    let item = intern::intern_static(rt, "MetadataPathFinder")?;
    let fromlist = tuple::from_slice(rt, &[item])?;
    // SAFETY: finder methods receive their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let module = import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        fromlist,
        Value::int(0).expect("zero"),
    )?;
    let finder = attribute::getattr(&mut vm.rt, module, item)?;
    let method = get_attr(&mut vm.rt, finder, "find_distributions")?;
    object_call::call(&mut vm.rt, method, args, kw)
}

static FILE_PATH_HOOK: MethodDef =
    MethodDef::method("path_hook_for_FileFinder", NativeFn::OneArg(file_path_hook));
static FILE_FINDER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::method("__init__", NativeFn::Keywords(file_finder_constructor)),
    MethodDef::method("_get_spec", NativeFn::Keywords(file_finder_get_spec)),
    MethodDef::method("find_spec", NativeFn::Keywords(file_finder_find)),
    MethodDef::method("discover", NativeFn::Keywords(file_finder_discover)),
    MethodDef::method(
        "_find_children",
        NativeFn::NoArgs(file_finder_find_children),
    ),
    MethodDef::method(
        "invalidate_caches",
        NativeFn::NoArgs(file_finder_invalidate),
    ),
    MethodDef::method("_fill_cache", NativeFn::NoArgs(file_finder_fill_cache)),
    MethodDef::method("__repr__", NativeFn::NoArgs(file_finder_repr)),
    MethodDef::method(
        "iter_modules",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: file_finder_iter_modules,
        },
    ),
    MethodDef::class_method(
        "path_hook",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: file_finder_path_hook,
        },
    ),
];

fn path_hook_with_details(rt: &mut Rt, class: Value, details: &[Value]) -> PyResult<Value> {
    let capture = crate::scratch::rooted(rt, details.len() + 1, |rt, values| {
        values.set(0, class);
        values.copy_from_slice(1, details);
        tuple::from_slice(rt, values)
    })?;
    objects::descr::new_native_function(rt, &FILE_PATH_HOOK, capture)
}
static ZIP_PATH_HOOK: MethodDef =
    MethodDef::method("path_hook_for_zipimporter", NativeFn::OneArg(zip_path_hook));
/// `sys.path_hooks[0]`: `zipimport.zipimporter(path)` for a path whose longest existing prefix
/// is a regular file with a zip end-of-central-directory record (an archive, maybe followed by
/// a directory inside it), else the `ImportError` zipimporter raises. `zipimport` is imported
/// on the first archive, not at start-up nor for a script file (`x2 script.py` asks whether
/// the script path has an importer).
fn zip_path_hook(rt: &mut Rt, _capture: Value, path: Value) -> PyResult<Value> {
    if let Some(path_text) = text(path) {
        if !is_zip_archive(&path_text) {
            let _ = rt.raise(Exc::ImportError, "not a Zip file");
            let exception = rt.take_exception();
            set_attr(rt, exception, "path", path)?;
            return Err(rt.raise_value(exception));
        }
    }
    // SAFETY: path hooks run in the interpreter whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm.state(&LOADING_ZIPIMPORT) == Value::TRUE {
        let _ = vm.rt.raise(Exc::ImportError, "not a Zip file");
        let exception = vm.rt.take_exception();
        set_attr(&mut vm.rt, exception, "path", path)?;
        return Err(vm.rt.raise_value(exception));
    }
    vm.set_state(&LOADING_ZIPIMPORT, Value::TRUE);
    let loaded = find_and_load(vm, "zipimport");
    vm.set_state(&LOADING_ZIPIMPORT, Value::FALSE);
    let module = loaded?;
    let class = get_attr(&mut vm.rt, module, "zipimporter")?;
    object_call::call(&mut vm.rt, class, &[path], Value::NONE)
}
/// Whether `zipimporter(path)` may accept `path`: its first existing prefix is a file that
/// [`may_be_zip`].
fn is_zip_archive(path: &str) -> bool {
    let mut prefix = Path::new(path);
    loop {
        match std::fs::metadata(prefix) {
            Ok(metadata) => return metadata.is_file() && may_be_zip(prefix),
            Err(_) => match prefix.parent() {
                Some(parent) => prefix = parent,
                None => return false,
            },
        }
    }
}

/// False when the file at `path` certainly holds no zip end-of-central-directory signature in
/// the window zipimport searches (its last 22 + 65535 bytes); unreadable files count as
/// possible archives so zipimport reports them.
fn may_be_zip(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const SIGNATURE: &[u8; 4] = b"PK\x05\x06";
    const RECORD: u64 = 22;
    let Ok(mut file) = std::fs::File::open(path) else {
        return true;
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return true;
    };
    if size < RECORD {
        return false;
    }
    let mut record = [0_u8; 22];
    if file.seek(SeekFrom::Start(size - RECORD)).is_err() || file.read_exact(&mut record).is_err() {
        return true;
    }
    if record.starts_with(SIGNATURE) {
        return true;
    }
    let window = size.min(RECORD + 65535);
    let mut tail = Vec::new();
    if file.seek(SeekFrom::Start(size - window)).is_err()
        || file.take(window).read_to_end(&mut tail).is_err()
    {
        return true;
    }
    tail.windows(SIGNATURE.len())
        .any(|bytes| bytes == SIGNATURE)
}
fn file_finder_path_hook(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    path_hook_with_details(rt, class, args)
}
fn file_path_hook(rt: &mut Rt, capture: Value, path: Value) -> PyResult<Value> {
    let path_text = text(path).ok_or_else(|| rt.raise(Exc::TypeError, "path must be a string"))?;
    let is_dir = if path_text.is_empty() {
        std::env::current_dir().is_ok_and(|dir| dir.is_dir())
    } else {
        Path::new(&path_text).is_dir()
    };
    if !is_dir {
        let _ = rt.raise(Exc::ImportError, "only directories are supported");
        let exception = rt.take_exception();
        set_attr(rt, exception, "path", path)?;
        return Err(rt.raise_value(exception));
    }
    let capture = Gc::<tuple::Tuple>::downcast(capture).expect("hook capture");
    let class = tuple::item(capture, 0);
    crate::scratch::rooted(rt, tuple::len(capture), |rt, args| {
        args.set(0, path);
        for (index, value) in args.cells().iter().enumerate().skip(1) {
            value.set(tuple::item(capture, index));
        }
        object_call::call(rt, class, args, Value::NONE)
    })
}
fn file_finder_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let loaders = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::downcast(loaders).expect("list");
    for detail in &args[1..] {
        let (loader, suffixes) = import_pair(rt, *detail)?;
        let iterator = container::iter(rt, suffixes)?;
        while let Some(suffix) = container::next(rt, iterator)? {
            let pair = tuple::from_slice(rt, &[suffix, loader])?;
            list::append(rt, output, pair)?;
        }
    }
    set_attr(rt, this, "_loaders", loaders)?;
    let path = finder_absolute_path(rt, args[0])?;
    set_attr(rt, this, "path", path)?;
    set_attr(rt, this, "_path_mtime", Value::int(-1).expect("minus one"))?;
    let listing = set::new(rt)?;
    set_attr(rt, this, "_path_cache", listing)?;
    let listing = set::new(rt)?;
    set_attr(rt, this, "_relaxed_path_cache", listing)?;
    Ok(Value::NONE)
}
fn finder_absolute_path(rt: &mut Rt, path: Value) -> PyResult<Value> {
    if !number::truthy(rt, path)? {
        let current =
            std::env::current_dir().map_err(|error| os_error(rt, error, Path::new("")))?;
        return string::from_str(rt, &current.to_string_lossy());
    }
    if let Some(path_text) = Gc::<Str>::exact(path) {
        let path_text = path_text.to_string();
        if Path::new(&path_text).is_absolute() {
            return Ok(path);
        }
        let current =
            std::env::current_dir().map_err(|error| os_error(rt, error, Path::new("")))?;
        let absolute = if path_text == "." {
            current
        } else {
            let trimmed = path_text.strip_prefix("./").unwrap_or(&path_text);
            current.join(trimmed)
        };
        return string::from_str(rt, &absolute.to_string_lossy());
    }
    // Match importlib's string protocol for subclasses and non-string path arguments.
    let separator = intern::intern_static(rt, "/")?;
    let startswith = get_attr(rt, path, "startswith")?;
    let absolute = object_call::call(rt, startswith, &[separator], Value::NONE)?;
    if number::truthy(rt, absolute)? {
        return Ok(path);
    }
    let replace = get_attr(rt, path, "replace")?;
    let path = object_call::call(rt, replace, &[separator, separator], Value::NONE)?;
    let current = std::env::current_dir().map_err(|error| os_error(rt, error, Path::new("")))?;
    let current = string::from_str(rt, current.to_string_lossy().trim_end_matches('/'))?;
    if !number::truthy(rt, path)? {
        return Ok(current);
    }
    let strip = get_attr(rt, path, "rstrip")?;
    let path = object_call::call(rt, strip, &[separator], Value::NONE)?;
    let parts = tuple::from_slice(rt, &[current, path])?;
    let join = get_attr(rt, separator, "join")?;
    object_call::call(rt, join, &[parts], Value::NONE)
}

/// The suffixes `pkgutil` recognises modules by: `.py` and the loadable extension suffixes
/// (`importlib.machinery.all_suffixes()` without bytecode).
fn module_suffixes() -> impl Iterator<Item = &'static str> {
    let loadable = EXTENSION_SUFFIXES
        .get()
        .map_or(&[][..], |groups| groups.loadable);
    core::iter::once(".py").chain(loadable.iter().copied())
}

/// The finder the default path hook makes for the directory `path`: built natively while
/// `FileFinder.__init__` is the native one, else by the hook, which calls the class
/// (CPython's `FileFinder(path, *loader_details)`).
fn default_file_finder(vm: &mut VmThread, path: Value) -> PyResult<Value> {
    let ty = vm
        .registered_type(&FILE_FINDER_TYPE)
        .expect("installed file finder");
    if native_in_place(&mut vm.rt, ty, FILE_FINDER_METHODS, "__init__")? {
        return new_file_finder(vm, path);
    }
    let hook = vm.state(&PRISTINE_PATH_HOOK);
    object_call::call(&mut vm.rt, hook, &[path], Value::NONE)
}

fn new_file_finder(vm: &mut VmThread, path: Value) -> PyResult<Value> {
    let ty = vm
        .registered_type(&FILE_FINDER_TYPE)
        .expect("installed file finder");
    let object = instance::new(&mut vm.rt, ty)?;
    let mut args = [path, Value::NONE, Value::NONE, Value::NONE, Value::NONE];
    let mut count = 1;
    for detail in default_loader_details(vm)?
        .into_iter()
        .filter(|detail| !detail.is_none())
    {
        args[count] = detail;
        count += 1;
    }
    file_finder_init(&mut vm.rt, object, &args[..count])?;
    Ok(object)
}
fn file_finder_find(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let [name, target, _] = finder_args(
        rt,
        args,
        kw,
        &["fullname", "target"],
        "FileFinder.find_spec",
    )?;
    // SAFETY: finder methods receive their interpreter's runtime.
    file_find_spec(unsafe { VmThread::from_rt(rt) }, this, name, target)
}
fn file_finder_get_spec(rt: &mut Rt, _this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    const NAMES: [&str; 5] = ["loader_class", "fullname", "path", "smsl", "target"];
    let keys = Gc::<tuple::Tuple>::downcast(kw);
    let nkw = keys.map_or(0, tuple::len);
    let npos = args.len() - nkw;
    if npos > NAMES.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "FileFinder._get_spec() takes 6 positional arguments but {} were given",
                npos + 1
            ),
        ));
    }
    let mut values = [Value::NONE; 5];
    values[..npos].copy_from_slice(&args[..npos]);
    let mut assigned = [false; 5];
    assigned[..npos].fill(true);
    if let Some(keys) = keys {
        for index in 0..nkw {
            let name = text(tuple::item(keys, index)).unwrap_or_default();
            let Some(slot) = NAMES.iter().position(|candidate| *candidate == name) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("FileFinder._get_spec() got an unexpected keyword argument '{name}'"),
                ));
            };
            if assigned[slot] {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("FileFinder._get_spec() got multiple values for argument '{name}'"),
                ));
            }
            values[slot] = args[npos + index];
            assigned[slot] = true;
        }
    }
    for (index, &name) in NAMES.iter().enumerate() {
        if !assigned[index] {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("FileFinder._get_spec() missing required positional argument: '{name}'"),
            ));
        }
    }
    let [loader_class, fullname, path, smsl, _target] = values;
    let Some(path_text) = text(path) else {
        return Err(rt.raise(Exc::TypeError, "path must be a string"));
    };
    // SAFETY: finder methods receive their interpreter's runtime.
    file_spec(unsafe { VmThread::from_rt(rt) }, fullname, loader_class, &path_text, smsl)
}

fn file_spec_for(
    vm: &mut VmThread,
    finder: Value,
    fullname: Value,
    class: Value,
    path: &str,
    locations: Value,
    target: Value,
) -> PyResult<Value> {
    if unshadowed_native(
        vm,
        finder,
        &FILE_FINDER_TYPE,
        FILE_FINDER_METHODS,
        &["_get_spec"],
    )? {
        return file_spec(vm, fullname, class, path, locations);
    }
    let file = string::from_str(&mut vm.rt, path)?;
    let get_spec = get_attr(&mut vm.rt, finder, "_get_spec")?;
    object_call::call(
        &mut vm.rt,
        get_spec,
        &[class, fullname, file, locations, target],
        Value::NONE,
    )
}

fn file_find_spec(
    vm: &mut VmThread,
    finder: Value,
    fullname: Value,
    target: Value,
) -> PyResult<Value> {
    let Some(name) = Gc::<Str>::downcast(fullname) else {
        return Err(vm.rt.raise(Exc::TypeError, "module name must be a string"));
    };
    let path = get_attr(&mut vm.rt, finder, "path")?;
    let mut candidate = finder_directory(
        &mut vm.rt,
        path,
        "stat: path should be string, bytes, os.PathLike or integer",
    )?;
    // x2's own packages and modules stand in for the standard library's (ADR 0165).
    if let Some(spec) = owned_spec(vm, finder, fullname, &candidate)? {
        return Ok(spec);
    }
    refresh_listing(vm, finder, &candidate)?;
    // `fullname.rpartition('.')[2]`, which keeps its casing for `__file__` and friends.
    let length = string::len(name);
    let tail = match (0..length)
        .rev()
        .find(|&index| string::code_point_at(name, index) == u32::from(b'.'))
    {
        Some(dot) => string::substring(&mut vm.rt, name, dot + 1, length)?,
        None => fullname,
    };
    let (cache, listed_name) = if relax_case(vm)? {
        let lower = get_attr(&mut vm.rt, tail, "lower")?;
        let lowered = object_call::call(&mut vm.rt, lower, &[], Value::NONE)?;
        let cache = get_attr(&mut vm.rt, finder, "_relaxed_path_cache")?;
        (cache, lowered)
    } else {
        (get_attr(&mut vm.rt, finder, "_path_cache")?, tail)
    };
    let tail = Gc::<Str>::downcast(tail).expect("module name tail");
    let cache_module = Gc::<Str>::downcast(listed_name)
        .ok_or_else(|| vm.rt.raise(Exc::TypeError, "module name must be a string"))?;
    // A listed name may be a directory, and thus a package; without an `__init__` file it is
    // a namespace portion unless a module file is found below.
    let mut namespace = None;
    if listed(&mut vm.rt, cache, listed_name)? {
        let root = directory_prefix(&mut candidate);
        let _ = write!(candidate, "{}", *tail);
        let base = candidate.len();
        candidate.push_str("/__init__");
        let init = candidate.len();
        let mut loaders = Loaders::of(&mut vm.rt, finder)?;
        while let Some((suffix, class)) = loaders.next(&mut vm.rt)? {
            candidate.truncate(init);
            let _ = write!(candidate, "{}", *suffix);
            if Path::new(&candidate).is_file() {
                let location = string::from_str(&mut vm.rt, &candidate[..base])?;
                let locations = list::from_slice(&mut vm.rt, &[location])?;
                return file_spec_for(vm, finder, fullname, class, &candidate, locations, target);
            }
        }
        candidate.truncate(base);
        if Path::new(&candidate).is_dir() {
            namespace = Some(string::from_str(&mut vm.rt, &candidate)?);
        }
        candidate.truncate(root);
    }
    let root = directory_prefix(&mut candidate);
    let mut loaders = Loaders::of(&mut vm.rt, finder)?;
    while let Some((suffix, class)) = loaders.next(&mut vm.rt)? {
        let file_name = string::concat(&mut vm.rt, cache_module, suffix)?;
        if !listed(&mut vm.rt, cache, file_name)? {
            continue;
        }
        let root = directory_prefix(&mut candidate);
        candidate.truncate(root);
        let _ = write!(candidate, "{}{}", *tail, *suffix);
        if Path::new(&candidate).is_file() {
            return file_spec_for(vm, finder, fullname, class, &candidate, Value::NONE, target);
        }
    }
    let Some(location) = namespace else {
        // Nothing Python matched: a `TypeScript`/`JavaScript` module of that name, if any. A
        // source file never shadows a standard library module (a `types.ts` beside a script
        // is not `import types`, nor the bundled library's `py:types`).
        if shadows_stdlib(vm, fullname)? {
            return Ok(Value::NONE);
        }
        return Ok(
            ts_file_spec(vm, fullname, cache, cache_module, tail, &mut candidate, root)?
                .unwrap_or(Value::NONE),
        );
    };
    let locations = list::from_slice(&mut vm.rt, &[location])?;
    let spec = new_spec(vm, fullname, Value::NONE, Value::NONE, locations)?;
    clear_initializing(&mut vm.rt, spec)?;
    Ok(spec)
}

/// Whether the top-level package of the module `fullname` is a standard library module
/// (`sys.stdlib_module_names`), which no `TypeScript`/`JavaScript` file may stand in for.
fn shadows_stdlib(vm: &mut VmThread, fullname: Value) -> PyResult<bool> {
    let Some(name) = text(fullname) else {
        return Ok(false);
    };
    let top = name.split('.').next().unwrap_or(&name);
    let top = string::from_str(&mut vm.rt, top)?;
    Ok(crate::traceback::stdlib_module_name(vm, top))
}

/// The spec of x2's own package or module `fullname` (ADR 0165) when the finder's `directory`
/// is where the standard library keeps it (its root, or a package's directory for a submodule
/// such as `multiprocessing.context`): `<library>/…/<name>/__init__<suffix>` as a package,
/// else `<library>/…/<name><suffix>`, for the finder's loaders in order; `None` when x2 ships
/// no such module or its library is unavailable.
fn owned_spec(
    vm: &mut VmThread,
    finder: Value,
    fullname: Value,
    directory: &str,
) -> PyResult<Option<Value>> {
    let Some(name) = text(fullname) else {
        return Ok(None);
    };
    let Some(library) = owned::overlay(Path::new(directory), &name) else {
        return Ok(None);
    };
    let package = library.join(name.rsplit('.').next().unwrap_or(&name));
    let mut loaders = Loaders::of(&mut vm.rt, finder)?;
    while let Some((suffix, class)) = loaders.next(&mut vm.rt)? {
        let init = format!("{}/__init__{}", package.display(), *suffix);
        if Path::new(&init).is_file() {
            let location = string::from_str(&mut vm.rt, &package.to_string_lossy())?;
            let locations = list::from_slice(&mut vm.rt, &[location])?;
            return file_spec(vm, fullname, class, &init, locations).map(Some);
        }
        let module = format!("{}{}", package.display(), *suffix);
        if Path::new(&module).is_file() {
            return file_spec(vm, fullname, class, &module, Value::NONE).map(Some);
        }
    }
    Ok(None)
}

/// The spec of module `fullname` found at `path`, loaded by `class(fullname, path)`
/// (`FileFinder._get_spec`); `locations` is the package's search path, `None` for a module.
/// As `spec_from_file_location` does, the origin is `path` made absolute, which matters only
/// for a finder whose own path is relative.
fn file_spec(
    vm: &mut VmThread,
    fullname: Value,
    class: Value,
    path: &str,
    locations: Value,
) -> PyResult<Value> {
    let file = string::from_str(&mut vm.rt, path)?;
    let source = vm.registered_type(&SOURCE_LOADER_TYPE);
    let loader = if let Some(source) = source
        && class == source.value(&vm.rt)
        && native_in_place(&mut vm.rt, source, SOURCE_METHODS, "__init__")?
    {
        new_loader(vm, fullname, file, LoaderKind::Source)?
    } else {
        object_call::call(&mut vm.rt, class, &[fullname, file], Value::NONE)?
    };
    let origin = if path.starts_with('/') {
        file
    } else if let Ok(current) = std::env::current_dir() {
        let current = current.to_string_lossy();
        let relative = path.strip_prefix("./").unwrap_or(path);
        let absolute = format!("{}/{relative}", current.trim_end_matches('/'));
        string::from_str(&mut vm.rt, &absolute)?
    } else {
        file
    };
    let spec = new_spec(vm, fullname, loader, origin, locations)?;
    clear_initializing(&mut vm.rt, spec)?;
    Ok(spec)
}

/// A finder's `_loaders` as `for suffix, loader_class in self._loaders` visits them: an exact
/// list by index (so a list that changes meanwhile is read as Python reads it), anything
/// else through its iterator.
enum Loaders {
    /// The list and the index of the next pair.
    List(Gc<list::List>, usize),
    /// The iterator of another iterable.
    Iterator(Value),
}

impl Loaders {
    /// Starts iterating `finder._loaders`.
    fn of(rt: &mut Rt, finder: Value) -> PyResult<Self> {
        let loaders = get_attr(rt, finder, "_loaders")?;
        match Gc::<list::List>::exact(loaders) {
            Some(list) => Ok(Self::List(list, 0)),
            None => container::iter(rt, loaders).map(Self::Iterator),
        }
    }

    /// The next `(suffix, loader class)` pair; the `TypeError` of `name + suffix` for a suffix
    /// that is no string.
    fn next(&mut self, rt: &mut Rt) -> PyResult<Option<(Gc<Str>, Value)>> {
        let pair = match self {
            Self::List(list, index) => {
                *index += 1;
                list::item_at(*list, *index - 1)
            }
            Self::Iterator(iterator) => container::next(rt, *iterator)?,
        };
        let Some(pair) = pair else {
            return Ok(None);
        };
        let (suffix, class) = import_pair(rt, pair)?;
        let Some(suffix) = Gc::<Str>::downcast(suffix) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "can only concatenate str (not \"{}\") to str",
                    rt.type_name(suffix)
                ),
            ));
        };
        Ok(Some((suffix, class)))
    }
}

/// Whether importlib counts this platform's file systems as case-insensitive
/// (`_CASE_INSENSITIVE_PLATFORMS`): a finder then also lists its directory lower-cased, for
/// the imports made while `PYTHONCASEOK` is set ([`relax_case`]).
const CASE_INSENSITIVE_PLATFORM: bool = cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "cygwin"
));

/// importlib's `_relax_case()`: whether `PYTHONCASEOK` is a key of `posix.environ` (the
/// mapping behind `os.environ`, so it can change at run time) on a case-insensitive
/// platform; never under `-E`.
fn relax_case(vm: &mut VmThread) -> PyResult<bool> {
    if !CASE_INSENSITIVE_PLATFORM || crate::program::flags(vm).ignore_environment {
        return Ok(false);
    }
    let modules = original_modules(vm)?;
    let name = intern::intern_static(&mut vm.rt, "posix")?;
    let Some(posix) = dict::lookup(&mut vm.rt, modules, name)? else {
        #[cfg(unix)]
        if let Some(env) = vm.private_env() {
            return Ok(env.get(b"PYTHONCASEOK").is_some());
        }
        // Nothing has changed `os.environ` before `posix` exists.
        return Ok(std::env::var_os("PYTHONCASEOK").is_some());
    };
    let environ = get_attr(&mut vm.rt, posix, "environ")?;
    let key = objects::bytes::from_bytes(&mut vm.rt, b"PYTHONCASEOK")?;
    container::contains(&mut vm.rt, environ, key)
}

/// `name in cache` for a finder's directory listing: an exact set probed with an exact
/// string runs no Python.
fn listed(rt: &mut Rt, cache: Value, name: Value) -> PyResult<bool> {
    match set::lookup_fast(rt, cache, name) {
        Some(found) => Ok(found),
        None => container::contains(rt, cache, name),
    }
}

/// The text of a finder's `path`. importlib uses `self.path or _os.getcwd()`, so a false
/// value of another type is the empty path (the current directory); any other value raises
/// the `TypeError` of the `os` function named in `expected`.
fn finder_directory(rt: &mut Rt, path: Value, expected: &str) -> PyResult<String> {
    if let Some(directory) = text(path) {
        return Ok(directory);
    }
    if !number::truthy(rt, path)? {
        return Ok(String::new());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!("{expected}, not {}", rt.type_name(path)),
    ))
}

/// Makes the finder directory in `directory` the prefix importlib's `_path_join` puts before
/// a file name: trailing separators dropped, then one separator unless the directory is
/// empty. Returns the prefix's length; applying it again changes nothing.
fn directory_prefix(directory: &mut String) -> usize {
    if !directory.is_empty() {
        directory.truncate(directory.trim_end_matches('/').len());
        directory.push('/');
    }
    directory.len()
}

/// Brings a finder's listing up to date before a lookup, as `FileFinder.find_spec` does:
/// `_fill_cache()` runs when the mtime of `directory` (the finder's path; `-1` when it cannot
/// be statted) differs from `_path_mtime`, which then records it.
fn refresh_listing(vm: &mut VmThread, finder: Value, directory: &str) -> PyResult<()> {
    let metadata = if directory.is_empty() {
        std::env::current_dir().and_then(std::fs::metadata)
    } else {
        std::fs::metadata(directory)
    };
    let stamp = metadata.as_ref().ok().map(listing::Stamp::of);
    #[cfg(unix)]
    let mtime = metadata.map_or(Value::int(-1).expect("minus one"), |metadata| {
        use std::os::unix::fs::MetadataExt;
        Value::from_f64(metadata.mtime() as f64 + metadata.mtime_nsec() as f64 * 1e-9)
    });
    #[cfg(windows)]
    let mtime = metadata.and_then(|metadata| metadata.modified()).map_or(
        Value::int(-1).expect("minus one"),
        |time| {
            let seconds = match time.duration_since(std::time::UNIX_EPOCH) {
                Ok(delta) => delta.as_secs_f64(),
                Err(error) => -error.duration().as_secs_f64(),
            };
            Value::from_f64(seconds)
        },
    );
    let known = get_attr(&mut vm.rt, finder, "_path_mtime")?;
    if !objects::compare::compare_bool(&mut vm.rt, mtime, known, objects::RichOp::Ne)? {
        return Ok(());
    }
    if unshadowed_native(
        vm,
        finder,
        &FILE_FINDER_TYPE,
        FILE_FINDER_METHODS,
        &["_fill_cache"],
    )? {
        fill_cache(&mut vm.rt, finder, stamp)?;
    } else {
        let fill = get_attr(&mut vm.rt, finder, "_fill_cache")?;
        object_call::call(&mut vm.rt, fill, &[], Value::NONE)?;
    }
    set_attr(&mut vm.rt, finder, "_path_mtime", mtime)
}

/// `FileFinder._fill_cache()`: `_path_cache` becomes the set of the names `os.listdir` gives
/// for the finder's directory, empty when the directory is gone, unreadable or no directory;
/// on a case-insensitive platform `_relaxed_path_cache` becomes those names lower-cased.
fn file_finder_fill_cache(rt: &mut Rt, this: Value) -> PyResult<Value> {
    fill_cache(rt, this, None)
}

/// [`file_finder_fill_cache`] through the process's listings ([`listing::list`]): `stamp` is
/// the directory's stamp, which [`refresh_listing`] read, when the caller has it.
fn fill_cache(rt: &mut Rt, this: Value, stamp: Option<listing::Stamp>) -> PyResult<Value> {
    let path = get_attr(rt, this, "path")?;
    let directory = finder_directory(
        rt,
        path,
        "listdir: path should be string, bytes, os.PathLike, integer or None",
    )?;
    let entries = if directory.is_empty() {
        std::env::current_dir().and_then(|current| listing::list(&current, None))
    } else {
        listing::list(Path::new(&directory), stamp)
    };
    let entries = match entries {
        Ok(entries) => Some(entries),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::NotADirectory
            ) =>
        {
            None
        }
        Err(error) => return Err(os_error(rt, error, Path::new(&directory))),
    };
    let names = set::new(rt)?;
    let listing = Gc::<set::Set>::downcast(names).expect("new set");
    let relaxed = if CASE_INSENSITIVE_PLATFORM {
        Some(set::new(rt)?)
    } else {
        None
    };
    for file_name in entries.iter().flat_map(|entries| entries.names()) {
        let name = if file_name.is_ascii() {
            string::from_ascii_fn(rt, file_name.len(), |units| units.copy_from_slice(file_name))?
        } else if let Ok(text) = std::str::from_utf8(file_name) {
            string::from_str(rt, text)?
        } else {
            {
                // SAFETY: the listing holds `OsStr::as_encoded_bytes` of names the OS gave.
                let file_name = unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(file_name) };
                crate::program::decode_os_string(rt, file_name)?
            }
        };
        set::add(rt, listing, name)?;
        if let Some(relaxed) = relaxed {
            // decode_os_string produced an exact str; use its builtin Unicode case
            // conversion directly rather than allocating a bound method per entry.
            let lowered = string::change_case(rt, Gc::<Str>::exact(name).expect("filesystem name"), false)?;
            set::add_any(rt, relaxed, lowered)?;
        }
    }
    set_attr(rt, this, "_path_cache", names)?;
    if let Some(relaxed) = relaxed {
        set_attr(rt, this, "_relaxed_path_cache", relaxed)?;
    }
    Ok(Value::NONE)
}
fn file_finder_invalidate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    set_attr(rt, this, "_path_mtime", Value::int(-1).expect("minus one"))?;
    // The next listing of the directory reads it again, in every interpreter.
    if let Some(directory) = get_attr(rt, this, "path").ok().and_then(text) {
        listing::forget(Path::new(&directory));
    }
    Ok(Value::NONE)
}
fn file_finder_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let path = get_attr(rt, this, "path")?;
    let path = repr::repr(rt, path)?;
    string::from_str(rt, &format!("FileFinder({})", text(path).expect("repr")))
}
fn file_finder_iter_modules(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let prefix = args
        .first()
        .copied()
        .unwrap_or_else(|| rt.shared().consts.empty_str);
    let prefix = text(prefix).ok_or_else(|| rt.raise(Exc::TypeError, "prefix must be a string"))?;
    let path = get_attr(rt, this, "path")?;
    let path = PathBuf::from(text(path).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "expected str, bytes or os.PathLike object, not {}",
                rt.type_name(path)
            ),
        )
    })?);
    let mut found = std::collections::BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(&path) {
        for entry in entries.flatten() {
            let filename = entry.file_name().to_string_lossy().into_owned();
            let file = entry.path();
            if file.is_dir() {
                let package = module_suffixes()
                    .any(|suffix| file.join(format!("__init__{suffix}")).is_file());
                if !filename.contains('.') && package {
                    found.insert(filename, true);
                }
            } else if let Some(name) =
                module_suffixes().find_map(|suffix| filename.strip_suffix(suffix))
                && name != "__init__"
                && !name.contains('.')
            {
                found.entry(name.to_owned()).or_insert(false);
            }
        }
    }
    let result = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::downcast(result).expect("list");
    for (name, package) in found {
        let name = string::from_str(rt, &format!("{prefix}{name}"))?;
        let pair = tuple::from_slice(rt, &[name, Value::from_bool(package)])?;
        list::append(rt, output, pair)?;
    }
    Ok(result)
}

/// The optional `parent` argument of `discover(parent=None)`.
fn discover_parent(rt: &mut Rt, args: &[Value], kw: Value, callable: &str) -> PyResult<Value> {
    let keys = Gc::<tuple::Tuple>::downcast(kw);
    let nkw = keys.map_or(0, tuple::len);
    let npos = args.len() - nkw;
    if npos > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{callable}() takes from 1 to 2 positional arguments but {} were given",
                npos + 1
            ),
        ));
    }
    let mut parent = args.first().copied().filter(|_| npos == 1);
    if let Some(keys) = keys {
        for index in 0..nkw {
            let name = text(tuple::item(keys, index)).unwrap_or_default();
            if name != "parent" {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{callable}() got an unexpected keyword argument '{name}'"),
                ));
            }
            if parent.is_some() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{callable}() got multiple values for argument 'parent'"),
                ));
            }
            parent = Some(args[npos + index]);
        }
    }
    Ok(parent.unwrap_or(Value::NONE))
}

/// `ValueError: <parent> is not a package module` unless `parent` has search locations.
fn package_locations(rt: &mut Rt, parent: Value) -> PyResult<Value> {
    let locations = get_attr(rt, parent, "submodule_search_locations")?;
    if locations.is_none() {
        let shown = repr::to_str(rt, parent)?;
        return Err(rt.raise(
            Exc::ValueError,
            format_args!(
                "{} is not a package module",
                text(shown).unwrap_or_default()
            ),
        ));
    }
    Ok(locations)
}

/// `FileFinder._find_children()`: the importable names in the finder's directory, in
/// directory order (packages without a dot, files with a known suffix removed).
fn file_finder_children(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let path = get_attr(rt, this, "path")?;
    let directory = PathBuf::from(text(path).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "scandir: path should be string, bytes, os.PathLike, integer or None, not {}",
                rt.type_name(path)
            ),
        )
    })?);
    let mut suffixes = Vec::new();
    let loaders = get_attr(rt, this, "_loaders")?;
    let iterator = container::iter(rt, loaders)?;
    while let Some(pair) = container::next(rt, iterator)? {
        let (suffix, _) = import_pair(rt, pair)?;
        suffixes.push(text(suffix).unwrap_or_default());
    }
    let entries = std::fs::read_dir(&directory).map_err(|error| os_error(rt, error, &directory))?;
    let result = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::downcast(result).expect("list");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "__pycache__" {
            continue;
        }
        let file = entry.path();
        if file.is_dir() && !name.contains('.') {
            let value = string::from_str(rt, &name)?;
            list::append(rt, output, value)?;
        }
        if file.is_file() {
            let mut stems: Vec<&str> = suffixes
                .iter()
                .filter_map(|suffix| name.strip_suffix(suffix.as_str()))
                .collect();
            stems.sort_unstable();
            stems.dedup();
            for stem in stems {
                let value = string::from_str(rt, stem)?;
                list::append(rt, output, value)?;
            }
        }
    }
    Ok(result)
}

fn file_finder_find_children(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let children = file_finder_children(rt, this)?;
    container::iter(rt, children)
}

/// `FileFinder.discover(parent=None)`: the specs of the directory's children.
fn file_finder_discover(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let parent = discover_parent(rt, args, kw, "FileFinder.discover")?;
    let prefix = if number::truthy(rt, parent)? {
        package_locations(rt, parent)?;
        let name = get_attr(rt, parent, "name")?;
        let name = repr::to_str(rt, name)?;
        format!("{}.", text(name).unwrap_or_default())
    } else {
        String::new()
    };
    let children = file_finder_children(rt, this)?;
    let children = Gc::<list::List>::downcast(children).expect("list");
    let result = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::downcast(result).expect("list");
    let mut index = 0;
    while let Some(child) = list::item_at(children, index) {
        index += 1;
        let full = string::from_str(rt, &format!("{prefix}{}", text(child).unwrap_or_default()))?;
        let find = get_attr(rt, this, "find_spec")?;
        let spec = object_call::call(rt, find, &[full], Value::NONE)?;
        if number::truthy(rt, spec)? {
            list::append(rt, output, spec)?;
        }
    }
    container::iter(rt, result)
}

/// `PathFinder.discover(parent=None)`: every path-entry finder's `discover` results.
fn path_finder_discover(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let parent = discover_parent(rt, args, kw, "PathFinder.discover")?;
    let path = if parent.is_none() {
        // SAFETY: finder methods receive their interpreter's runtime.
        sys_paths(unsafe { VmThread::from_rt(rt) })?
    } else {
        package_locations(rt, parent)?
    };
    let set_type = rt.ty(BuiltinType::Set).value(rt);
    let entries = object_call::call(rt, set_type, &[path], Value::NONE)?;
    let result = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::downcast(result).expect("list");
    let iterator = container::iter(rt, entries)?;
    while let Some(entry) = container::next(rt, iterator)? {
        if Gc::<Str>::downcast(entry).is_none() {
            continue;
        }
        let importer = get_attr(rt, this, "_path_importer_cache")?;
        let finder = object_call::call(rt, importer, &[entry], Value::NONE)?;
        if finder.is_none() {
            continue;
        }
        let Some(discover) = optional_attr(rt, finder, "discover")? else {
            continue;
        };
        if !number::truthy(rt, discover)? {
            continue;
        }
        let found = object_call::call(rt, discover, &[parent], Value::NONE)?;
        list::extend(rt, output, found)?;
    }
    container::iter(rt, result)
}

fn pop_pending_child(rt: &mut Rt, children: Value) -> PyResult<()> {
    let pop = get_attr(rt, children, "pop")?;
    object_call::call(rt, pop, &[], Value::NONE).map(drop)
}

/// [`FROZEN_STDLIB`] members (so `sys.path` never supplies them) whose module bodies import
/// only each other and built-in modules: those `site` imports (through `os`) before it reads
/// `sys.path`, `.pth` files or `sitecustomize`, and `linecache`, which `node:assert` reads
/// source lines with. A JS main whose `site` is deferred (`program::ensure_site`) imports these,
/// like built-in modules, without running it first: `site` would find the same modules.
const SITE_INDEPENDENT: [&str; 8] = [
    "_collections_abc",
    "abc",
    "genericpath",
    "linecache",
    "ntpath",
    "os",
    "posixpath",
    "stat",
];

/// CPython 3.15.2's frozen standard-library modules besides the bootstrap pair
/// (`_imp._frozen_module_names()`): their code is named `<frozen NAME>`.
const FROZEN_STDLIB: [&str; 16] = [
    "_collections_abc",
    "_sitebuiltins",
    "abc",
    "codecs",
    "genericpath",
    "importlib.machinery",
    "importlib.util",
    "io",
    "linecache",
    "ntpath",
    "os",
    "posixpath",
    "runpy",
    "site",
    "stat",
    "zipimport",
];

/// The code filename of module `name` loaded from `path`: `<frozen NAME>` when CPython
/// freezes that module and `path` is its standard-library file or x2's own file for it
/// (tracebacks and warnings then read as CPython's, and `linecache` finds the source through
/// `__file__`), else `path`.
fn module_code_filename(name: Option<&str>, path: &Path) -> String {
    if let Some(name) = name
        && FROZEN_STDLIB.contains(&name)
    {
        let mut expected = default_stdlib_path().to_path_buf();
        expected.extend(name.split('.'));
        expected.set_extension("py");
        // x2's own file for the module stands in for the standard library's (ADR 0165).
        let same = expected == path
            || owned::is_module_file(name, path)
            || expected
                .canonicalize()
                .is_ok_and(|expected| path.canonicalize().is_ok_and(|path| path == expected));
        if same {
            return format!("<frozen {name}>");
        }
    }
    path.to_string_lossy().into_owned()
}

fn execute_source(vm: &mut VmThread, object: Value, path: &Path) -> PyResult<()> {
    let name_key = vm.rt.name(Name::DunderName);
    let name = attribute::getattr_opt(&mut vm.rt, object, name_key)?.and_then(text);
    let filename = module_code_filename(name.as_deref(), path);
    let options = source::compile_options(vm);
    #[cfg(target_os = "emscripten")]
    if name.as_deref() == Some("linecache")
        && owned::is_module_file("linecache", path)
        && options == compiler::Options::default()
        && !vm.has_audit_callbacks()
    {
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/linecache.x2c"));
        // SAFETY: these are build_frozen's embedded images, never filesystem data.
        let blob = unsafe { compiler::cache::Blob::from_embedded(bytes) };
        let code = vm.load_blob(blob)?;
        return execute_code(vm, object, code);
    }
    let code = source::compile_module(vm, path, &filename, name.as_deref(), &options)?;
    execute_code(vm, object, code)
}

/// Runs module code in `object`'s namespace, adding `__builtins__` when it is missing.
fn execute_code(vm: &mut VmThread, object: Value, code: Gc<crate::code::Code>) -> PyResult<()> {
    let dict_key = vm.rt.name(Name::Dict);
    let namespace = attribute::getattr(&mut vm.rt, object, dict_key)?;
    let dictionary = Gc::<Dict>::downcast(namespace)
        .ok_or_else(|| vm.rt.raise(Exc::TypeError, "exec() globals must be a dict"))?;
    let builtins_key = vm.rt.name(Name::Builtins);
    if dict::lookup(&mut vm.rt, dictionary, builtins_key)?.is_none() {
        let builtins = vm.builtins();
        dict::setitem(&mut vm.rt, dictionary, builtins_key, builtins)?;
    }
    let code_value = code.value(&vm.rt);
    vm.audit("exec", &[code_value])?;
    let builtins =
        dict::lookup(&mut vm.rt, dictionary, builtins_key)?.unwrap_or_else(|| vm.builtins());
    let builtins = if let Some(module) = Gc::<module::Module>::downcast(builtins) {
        module::namespace(module).value(&vm.rt)
    } else {
        builtins
    };
    let function = function::new(vm, code, namespace, builtins)?;
    call::run_with_locals(vm, function, namespace).map(drop)
}

/// The suffixes `FileFinder` falls back to when no Python module, package or namespace
/// portion matched (`import helper` finds `helper.ts`). They are not finder suffixes:
/// `importlib.machinery.SOURCE_SUFFIXES` and `FileFinder._loaders` stay CPython's.
const TS_SUFFIXES: [&str; 4] = [".ts", ".mts", ".js", ".mjs"];

static TS_LOADER_TYPE: TypeKey = TypeKey::new("TsFileLoader");

/// The native `TsFileLoader(name, path)`: loads a `TypeScript`/`JavaScript` file as a module
/// whose globals fall back to the JS globals instead of Python's builtins.
static TS_LOADER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::method("__init__", NativeFn::Keywords(ts_loader_constructor)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::method(
        "get_filename",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: loader_filename_entry,
        },
    ),
    MethodDef::method("get_source", NativeFn::OneArg(ts_loader_source)),
    MethodDef::method("get_code", NativeFn::OneArg(ts_loader_code)),
    MethodDef::method(
        "source_to_code",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: ts_loader_source_to_code,
        },
    ),
    MethodDef::method("is_package", NativeFn::OneArg(ts_loader_is_package)),
    MethodDef::method("create_module", NativeFn::OneArg(loader_create_module)),
    MethodDef::method("exec_module", NativeFn::OneArg(ts_loader_exec_module)),
    MethodDef::method("get_data", NativeFn::OneArg(loader_get_data)),
];

fn ts_loader_constructor(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let values = constructor_args(
        rt,
        args,
        kw,
        &["name", "path"],
        2,
        2,
        "TsFileLoader.__init__",
    )?;
    source_loader_init(rt, this, &values)
}

/// A `TsFileLoader` for module `name` (a str) at `path` (a str).
fn new_ts_loader(vm: &mut VmThread, name: Value, path: Value) -> PyResult<Value> {
    let ty = register_metadata_type(
        vm,
        &TS_LOADER_TYPE,
        "TsFileLoader",
        "_frozen_importlib_external",
        TS_LOADER_METHODS,
    )?;
    let loader = instance::new(&mut vm.rt, ty)?;
    source_loader_init(&mut vm.rt, loader, &[name, path])?;
    Ok(loader)
}

/// The loader's file name after `loader_check`, as text.
fn ts_loader_path(rt: &mut Rt, this: Value, name: Value) -> PyResult<String> {
    let path = loader_filename(rt, this, name)?;
    Ok(text(path).unwrap_or_default())
}

fn ts_loader_source(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let path = ts_loader_path(rt, this, name)?;
    // SAFETY: loader methods run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let source = read_ts_source(vm, Path::new(&path))?;
    string::from_str(&mut vm.rt, &source)
}

fn ts_loader_code(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let path = ts_loader_path(rt, this, name)?;
    // SAFETY: loader methods run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    Ok(compile_ts_file(vm, Path::new(&path), &path)?.value(&vm.rt))
}

/// `TsFileLoader.source_to_code(data, path)`, as `SourceLoader.source_to_code`: compiles the
/// `TypeScript`/`JavaScript` source `data` (a str, or UTF-8 bytes) read from `path` (a str)
/// as a module, without the code cache.
fn ts_loader_source_to_code(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    let (data, path) = (args[0], args[1]);
    let Some(filename) = text(path) else {
        return Err(rt.raise(Exc::TypeError, "source_to_code() path must be a str"));
    };
    // SAFETY: loader methods run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let raw = Gc::<objects::bytes::Bytes>::downcast(data);
    let owned;
    let source = if let Some(raw) = &raw {
        // The native call window roots the immutable bytes until compilation returns.
        std::str::from_utf8(objects::bytes::as_bytes(raw))
            .map_err(|error| ts_utf8_error(&mut vm.rt, error, Path::new(&filename)))?
    } else if let Some(source) = text(data) {
        owned = source;
        &owned
    } else {
        return Err(vm.rt.raise(Exc::TypeError, "source_to_code() data must be str or bytes"));
    };
    // Outside `gc::scratch`, as `compile_ts_text` explains.
    let module = ts::compile_module_lazy(source, &filename, crate::js_runtime::tsconfig::jsx_options())
        .map_err(|error| ts_syntax_error(vm, &error, source, &filename))?;
    Ok(crate::code::load_lazy_js(vm, module)?.value(&vm.rt))
}

fn ts_loader_is_package(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    loader_check(rt, this, name)?;
    Ok(Value::FALSE)
}

fn ts_loader_exec_module(rt: &mut Rt, this: Value, module: Value) -> PyResult<Value> {
    let key = rt.name(Name::DunderName);
    let name = attribute::getattr(rt, module, key)?;
    let path = ts_loader_path(rt, this, name)?;
    // SAFETY: loader methods run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::js_runtime::ensure_installed(vm)?;
    let code = compile_ts_file(vm, Path::new(&path), &path)?;
    let dict_key = vm.rt.name(Name::Dict);
    let namespace = attribute::getattr(&mut vm.rt, module, dict_key)?;
    let namespace = Gc::<Dict>::downcast(namespace)
        .ok_or_else(|| vm.rt.raise(Exc::TypeError, "exec() globals must be a dict"))?;
    if code.has_flags(compiler::CodeFlags::JS_COMMONJS) {
        crate::js_runtime::commonjs::import_into(vm, namespace, &path)?;
        return Ok(Value::NONE);
    }
    let result = exec_ts_code(vm, namespace, code)?;
    crate::js_runtime::finish_module_evaluation(vm, result)?;
    Ok(Value::NONE)
}

/// The spec of the `TypeScript`/`JavaScript` module `fullname` at `<directory>/<tail><suffix>`
/// for the first of [`TS_SUFFIXES`] the finder's listing `cache` holds; `None` when none does.
/// `directory[..root]` is the finder's directory prefix ([`directory_prefix`]).
fn ts_file_spec(
    vm: &mut VmThread,
    fullname: Value,
    cache: Value,
    cache_module: Gc<Str>,
    tail: Gc<Str>,
    directory: &mut String,
    root: usize,
) -> PyResult<Option<Value>> {
    for suffix in TS_SUFFIXES {
        let suffix_value = intern::intern_static(&mut vm.rt, suffix)?;
        let suffix_text = Gc::<Str>::downcast(suffix_value).expect("interned suffix");
        let file_name = string::concat(&mut vm.rt, cache_module, suffix_text)?;
        if !listed(&mut vm.rt, cache, file_name)? {
            continue;
        }
        directory.truncate(root);
        let _ = write!(directory, "{}{suffix}", *tail);
        if !Path::new(directory.as_str()).is_file() {
            continue;
        }
        let file = string::from_str(&mut vm.rt, directory)?;
        let loader = new_ts_loader(vm, fullname, file)?;
        let origin = absolute_origin(&mut vm.rt, directory, file)?;
        let spec = new_spec(vm, fullname, loader, origin, Value::NONE)?;
        clear_initializing(&mut vm.rt, spec)?;
        return Ok(Some(spec));
    }
    Ok(None)
}

/// `path` made absolute as `spec_from_file_location` does; `file` is `path` as a str.
fn absolute_origin(rt: &mut Rt, path: &str, file: Value) -> PyResult<Value> {
    if path.starts_with('/') {
        return Ok(file);
    }
    let Ok(current) = std::env::current_dir() else {
        return Ok(file);
    };
    let current = current.to_string_lossy();
    let relative = path.strip_prefix("./").unwrap_or(path);
    string::from_str(rt, &format!("{}/{relative}", current.trim_end_matches('/')))
}

/// Reads the UTF-8 text of the `TypeScript`/`JavaScript` file at `path`.
fn read_ts_source(vm: &mut VmThread, path: &Path) -> PyResult<String> {
    let raw = std::fs::read(path).map_err(|error| os_error(&mut vm.rt, error, path))?;
    ts_source_text(vm, raw, path)
}

/// `raw`, the contents of the `TypeScript`/`JavaScript` file at `path`, as UTF-8 text.
fn ts_source_text(vm: &mut VmThread, raw: Vec<u8>, path: &Path) -> PyResult<String> {
    String::from_utf8(raw).map_err(|error| ts_utf8_error(&mut vm.rt, error.utf8_error(), path))
}

fn ts_utf8_error(rt: &mut Rt, error: std::str::Utf8Error, path: &Path) -> Raised {
    rt.raise(
        Exc::SyntaxError,
        format_args!(
            "Non-UTF-8 code starting at byte {} in file {}",
            error.valid_up_to(),
            path.display()
        ),
    )
}

/// Loads or compiles a `TypeScript`/`JavaScript` source file through the code cache.
pub(crate) fn compile_ts_file(
    vm: &mut VmThread,
    path: &Path,
    filename: &str,
) -> PyResult<Gc<crate::code::Code>> {
    compile_ts_input(vm, path, filename, None)
}

/// Compiles a main script whose source was already read to detect a `.pyc` carrier.
pub(crate) fn compile_ts_main(
    vm: &mut VmThread,
    path: &Path,
    filename: &str,
    source: crate::source::TsInput,
) -> PyResult<Gc<crate::code::Code>> {
    compile_ts_input(vm, path, filename, Some(source))
}

/// The code of the `TypeScript`/`JavaScript` file at `path` through the code cache; `source`
/// is its contents when already read, else they are read on a cache miss.
fn compile_ts_input(
    vm: &mut VmThread,
    path: &Path,
    filename: &str,
    source: Option<crate::source::TsInput>,
) -> PyResult<Gc<crate::code::Code>> {
    // JSX compiles as the working directory's tsconfig and `NODE_ENV` say, so they key the
    // cache entry of a file that may contain JSX.
    let variant = if ts::parses_jsx(filename) {
        crate::js_runtime::tsconfig::jsx_fingerprint()
    } else {
        &[]
    };
    crate::source::compile_ts_module(vm, path, filename, variant, source, |vm, raw| {
        let source = ts_source_text(vm, raw, path)?;
        compile_ts_text(vm, &source, filename)
    })
}

/// Compiles the `TypeScript`/`JavaScript` module `source`, read from `filename`, with the JSX
/// options in effect; a rejected program raises `SyntaxError`.
pub(crate) fn compile_ts_text(
    vm: &mut VmThread,
    source: &str,
    filename: &str,
) -> PyResult<compiler::CodeUnit> {
    // No `gc::scratch` scope: the unit's blocks live as long as the module's code and
    // would pin the whole chunk, the compiler's freed temporaries included, while each
    // compile faulted in a fresh chunk. The malloc heap reuses the temporaries' memory.
    ts::compile_module(source, filename, crate::js_runtime::tsconfig::jsx_options())
        .map_err(|error| ts_syntax_error(vm, &error, source, filename))
}

/// Compiles editor JavaScript as an ES module, regardless of Bun's file classification.
///
/// # Errors
/// `SyntaxError` if the source is rejected.
#[cfg(target_os = "emscripten")]
pub fn compile_js_snippet(
    vm: &mut VmThread,
    source: &str,
    filename: &str,
) -> PyResult<compiler::CodeUnit> {
    ts::compile(source, filename, ts::Mode::Module, ts::Dialect::JavaScript)
        .map_err(|error| ts_syntax_error(vm, &error, source, filename))
}

/// Raises the `SyntaxError(message, (filename, lineno, offset, text))` of a rejected
/// `TypeScript`/`JavaScript` `source` read from `filename`.
pub(crate) fn ts_syntax_error(
    vm: &mut VmThread,
    error: &ts::CompileError,
    source: &str,
    filename: &str,
) -> Raised {
    let rt = &mut vm.rt;
    let result = (|| -> PyResult<Value> {
        let message = string::from_str(rt, &error.message)?;
        let line_text = usize::try_from(error.line)
            .ok()
            .and_then(|line| line.checked_sub(1))
            .and_then(|index| source.lines().nth(index));
        let fields = [
            string::from_str(rt, filename)?,
            objects::int::from_i64(rt, i64::from(error.line))?,
            objects::int::from_i64(rt, i64::from(error.column))?,
            match line_text {
                Some(line) => {
                    let line = line.trim_end_matches('\r');
                    string::from_str(rt, &format!("{line}\n"))?
                }
                None => Value::NONE,
            },
        ];
        let location = tuple::from_slice(rt, &fields)?;
        let args = tuple::from_slice(rt, &[message, location])?;
        let class = rt.ty(Exc::SyntaxError.builtin());
        objects::exceptions::materialize(rt, class, objects::ErrArg::Args(args))
    })();
    match result {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// Runs compiled `TypeScript`/`JavaScript` module `code` with `namespace` as its globals and
/// locals; names it does not define resolve in the JS globals, which also become the
/// namespace's `__builtins__`.
///
/// # Errors
/// Propagates the module body's exception.
pub(crate) fn exec_ts_code(
    vm: &mut VmThread,
    namespace: Gc<Dict>,
    code: Gc<crate::code::Code>,
) -> PyResult<Value> {
    let builtins = crate::js_runtime::builtins_dict(vm)?;
    let builtins_key = vm.rt.name(Name::Builtins);
    dict::setitem(&mut vm.rt, namespace, builtins_key, builtins)?;
    let code_value = code.value(&vm.rt);
    vm.audit("exec", &[code_value])?;
    let globals = namespace.value(&vm.rt);
    let function = function::new(vm, code, globals, builtins)?;
    call::run_with_locals(vm, function, globals)
}

/// Loads the `TypeScript`/`JavaScript` file at `path` as the module `fullname`.
///
/// The source is compiled first (a rejected program raises `SyntaxError` and registers
/// nothing); the new module, with `__file__`, `__package__`, `__loader__` (a
/// `TsFileLoader`) and `__spec__`, enters `sys.modules` before its body runs so circular
/// imports see it, and leaves again when the body raises. This is the JS runtime's
/// [`crate::js_runtime::TsLoaderHook`].
///
/// # Errors
/// `OSError` when the file cannot be read, `SyntaxError` for invalid source, or the module
/// body's exception.
pub fn load_ts_module(vm: &mut VmThread, path: &Path, fullname: &str) -> PyResult<Value> {
    crate::js_runtime::ensure_installed(vm)?;
    let filename = path.to_string_lossy();
    let code = compile_ts_file(vm, path, &filename)?;
    let name = string::from_str(&mut vm.rt, fullname)?;
    let file = string::from_str(&mut vm.rt, &filename)?;
    let module = module::new(&mut vm.rt, name)?;
    let module_value = module.value(&vm.rt);
    let namespace = module::namespace(module);
    let loader = new_ts_loader(vm, name, file)?;
    let origin = absolute_origin(&mut vm.rt, &filename, file)?;
    let spec = new_spec(vm, name, loader, origin, Value::NONE)?;
    clear_initializing(&mut vm.rt, spec)?;
    // A module keyed by its path (a relative JS import) is in no package.
    let package = if fullname.contains('/') {
        ""
    } else {
        fullname.rsplit_once('.').map_or("", |(parent, _)| parent)
    };
    let package = string::from_str(&mut vm.rt, package)?;
    for (key, value) in [
        (Name::File, file),
        (Name::Package, package),
        (Name::Loader, loader),
        (Name::Spec, spec),
    ] {
        let key = vm.rt.name(key);
        dict::setitem(&mut vm.rt, namespace, key, value)?;
    }
    let modules = Gc::<Dict>::downcast(vm.modules());
    if let Some(modules) = modules {
        dict::setitem(&mut vm.rt, modules, name, module_value)?;
    }
    let evaluated = if code.has_flags(compiler::CodeFlags::JS_COMMONJS) {
        crate::js_runtime::commonjs::import_into(vm, namespace, &filename)
    } else {
        exec_ts_code(vm, namespace, code)
            .and_then(|result| crate::js_runtime::finish_module_evaluation(vm, result))
    };
    if let Err(raised) = evaluated {
        if let Some(modules) = modules {
            let _ = dict::remove_fast(&mut vm.rt, modules, name);
        }
        return Err(raised);
    }
    Ok(module_value)
}

/// Raises `OSError(errno, strerror, filename)` (the errno's subclass) for `error`.
pub(crate) fn os_error(rt: &mut Rt, error: std::io::Error, filename: &Path) -> Raised {
    let result = (|| -> PyResult<Value> {
        let errno = objects::int::from_i64(rt, i64::from(error.raw_os_error().unwrap_or(0)))?;
        let reason = error.to_string();
        let reason = string::from_str(rt, reason.split(" (os error").next().unwrap_or(&reason))?;
        let filename = string::from_str(rt, &filename.to_string_lossy())?;
        let args = tuple::from_slice(rt, &[errno, reason, filename])?;
        objects::exceptions::materialize(
            rt,
            rt.ty(BuiltinType::OSError),
            objects::ErrArg::Args(args),
        )
    })();
    match result {
        Ok(value) => rt.raise_value(value),
        Err(raised) => raised,
    }
}

fn import_error(
    vm: &mut VmThread,
    class: Exc,
    message: String,
    name: &str,
    path: Option<Value>,
) -> Raised {
    let result = (|| -> PyResult<Value> {
        let message = string::from_str(&mut vm.rt, &message)?;
        let class = vm.rt.ty(class.builtin());
        let exception =
            objects::exceptions::materialize(&mut vm.rt, class, objects::ErrArg::Value(message))?;
        let name = string::from_str(&mut vm.rt, name)?;
        set_attr(&mut vm.rt, exception, "name", name)?;
        // An unset `path` reads as `None` but stays out of the repr, as CPython leaves
        // `ImportError.path` NULL here.
        if let Some(path) = path {
            set_attr(&mut vm.rt, exception, "path", path)?;
        }
        Ok(exception)
    })();
    match result {
        Ok(value) => vm.rt.raise_value(value),
        Err(raised) => raised,
    }
}

#[derive(Clone, Copy)]
enum FromList {
    Explicit,
    All,
}
fn handle_fromlist(
    vm: &mut VmThread,
    module: Value,
    fromlist: Value,
    context: FromList,
) -> PyResult<()> {
    vm.rt.check_native_stack(" while importing a module")?;
    let iterator = container::iter(&mut vm.rt, fromlist)?;
    while let Some(item) = container::next(&mut vm.rt, iterator)? {
        let Some(item_name) = Gc::<Str>::downcast(item) else {
            let context = match context {
                FromList::Explicit => "``from list''".to_owned(),
                FromList::All => format!("{}.__all__", module_name(vm, module)?),
            };
            return Err(vm.rt.raise(
                Exc::TypeError,
                format_args!(
                    "Item in {context} must be str, not {}",
                    vm.rt.type_name(item)
                ),
            ));
        };
        if string::single_code_point(item_name) == Some(u32::from(b'*')) {
            if matches!(context, FromList::Explicit) {
                let all_key = vm.rt.name(Name::All);
                if let Some(all) = attribute::getattr_opt(&mut vm.rt, module, all_key)? {
                    handle_fromlist(vm, module, all, FromList::All)?;
                }
            }
        } else if attribute::getattr_opt(&mut vm.rt, module, item)?.is_none() {
            let full = format!("{}.{}", module_name(vm, module)?, *item_name);
            if find_and_load(vm, &full).is_err() {
                if !vm.rt.pending_matches(Exc::ModuleNotFoundError) {
                    return Err(vm.rt.raised());
                }
                let exception = vm.rt.take_exception();
                let key = intern::intern_static(&mut vm.rt, "name")?;
                let missing = attribute::getattr_opt(&mut vm.rt, exception, key)?.and_then(text);
                let table = module_table(vm)?;
                let key = string::from_str(&mut vm.rt, &full)?;
                let blocked = module_lookup(vm, table, key)?.is_some_and(Value::is_none);
                if missing.as_deref() != Some(full.as_str()) || blocked {
                    return Err(vm.rt.raise_value(exception));
                }
            }
        }
    }
    Ok(())
}

fn module_name(vm: &mut VmThread, module: Value) -> PyResult<String> {
    let key = vm.rt.name(Name::DunderName);
    let value = attribute::getattr(&mut vm.rt, module, key)?;
    text(value).ok_or_else(|| {
        vm.rt
            .raise(Exc::TypeError, "module __name__ must be a string")
    })
}

/// `IMPORT_FROM` lookup, including the historical sys.modules fallback and circular errors.
pub(crate) fn import_from(vm: &mut VmThread, module: Value, name: Value) -> PyResult<Value> {
    if lazy::is_lazy(module) {
        return lazy::import_from(vm, module, name);
    }
    if let Some(value) = attribute::getattr_opt(&mut vm.rt, module, name)? {
        return Ok(value);
    }
    let key = vm.rt.name(Name::DunderName);
    let module_name = attribute::getattr_opt(&mut vm.rt, module, key)?.and_then(text);
    if let Some(module_name) = &module_name {
        let table = original_modules(vm)?;
        let full = format!("{module_name}.{}", text(name).unwrap_or_default());
        let key = string::from_str(&mut vm.rt, &full)?;
        if let Some(value) = dict::lookup(&mut vm.rt, table, key)? {
            return Ok(value);
        }
    }
    let module_name = module_name.unwrap_or_else(|| "<unknown module name>".into());
    let key = vm.rt.name(Name::File);
    let path = attribute::getattr_opt(&mut vm.rt, module, key)?
        .filter(|v| Gc::<Str>::downcast(*v).is_some());
    let location = path
        .and_then(text)
        .unwrap_or_else(|| "unknown location".into());
    let partial = modules::initializing(&mut vm.rt, module)?;
    let message = if partial {
        format!(
            "cannot import name '{}' from partially initialized module '{module_name}' (most likely due to a circular import) ({location})",
            text(name).unwrap_or_default()
        )
    } else {
        format!(
            "cannot import name '{}' from '{module_name}' ({location})",
            text(name).unwrap_or_default()
        )
    };
    let raised = import_error(vm, Exc::ImportError, message, &module_name, path);
    // CPython's `_PyErr_SetImportErrorWithNameFrom`: `name_from` drives the traceback's
    // "Did you mean" suggestion.
    let exception = vm.rt.take_exception();
    if set_attr(&mut vm.rt, exception, "name_from", name).is_err() {
        return Err(raised);
    }
    Err(vm.rt.raise_value(exception))
}

/// `IMPORT_STAR` honors __all__; otherwise it snapshots public namespace keys.
pub(crate) fn import_star(vm: &mut VmThread, module: Value, locals: Value) -> PyResult<()> {
    let key = vm.rt.name(Name::All);
    let all = attribute::getattr_opt(&mut vm.rt, module, key)?;
    let (names, public_only) = if let Some(all) = all {
        (all, false)
    } else {
        let key = vm.rt.name(Name::Dict);
        let namespace = attribute::getattr_opt(&mut vm.rt, module, key)?.ok_or_else(|| {
            vm.rt.raise(
                Exc::ImportError,
                "from-import-* object has no __dict__ and no __all__",
            )
        })?;
        let key = vm.rt.name(Name::Keys);
        let keys = attribute::getattr(&mut vm.rt, namespace, key)?;
        let keys = object_call::call(&mut vm.rt, keys, &[], Value::NONE)?;
        let result = list::from_slice(&mut vm.rt, &[])?;
        let output = Gc::<list::List>::downcast(result).expect("list");
        let iterator = container::iter(&mut vm.rt, keys)?;
        while let Some(name) = container::next(&mut vm.rt, iterator)? {
            list::append(&mut vm.rt, output, name)?;
        }
        (result, true)
    };
    let mut index = 0;
    loop {
        let key = objects::int::from_i64(&mut vm.rt, index)?;
        let name = match container::getitem(&mut vm.rt, names, key) {
            Ok(value) => value,
            Err(_) if vm.rt.catch(Exc::IndexError) => return Ok(()),
            Err(raised) => {
                cold_path();
                return Err(raised);
            }
        };
        let Some(name_text) = text(name) else {
            let module_name = module_name(vm, module)?;
            let (kind, origin) = if public_only {
                ("Key", "__dict__")
            } else {
                ("Item", "__all__")
            };
            return Err(vm.rt.raise(
                Exc::TypeError,
                format_args!(
                    "{kind} in {module_name}.{origin} must be str, not {}",
                    vm.rt.type_name(name)
                ),
            ));
        };
        index += 1;
        if public_only && name_text.starts_with('_') {
            continue;
        }
        let value = attribute::getattr(&mut vm.rt, module, name)?;
        container::setitem(&mut vm.rt, locals, name, value)?;
    }
}

fn set_dict(rt: &mut Rt, namespace: Gc<Dict>, key: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(rt, key)?;
    dict::setitem(rt, namespace, key, value)
}
fn set_attr(rt: &mut Rt, object: Value, key: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(rt, key)?;
    attribute::setattr(rt, object, key, value)
}
fn get_attr(rt: &mut Rt, object: Value, key: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, key)?;
    attribute::getattr(rt, object, key)
}

static SPEC_TYPE: TypeKey = TypeKey::new("ModuleSpec");
static SOURCE_LOADER_TYPE: TypeKey = TypeKey::new("SourceFileLoader");
static NAMESPACE_LOADER_TYPE: TypeKey = TypeKey::new("NamespaceLoader");
static NAMESPACE_PATH_TYPE: TypeKey = TypeKey::new("NamespacePath");
static BUILTIN_IMPORTER_TYPE: TypeKey = TypeKey::new("BuiltinImporter");
static EXTENSION_LOADER_TYPE: TypeKey = TypeKey::new("ExtensionFileLoader");
static SOURCELESS_LOADER_TYPE: TypeKey = TypeKey::new("SourcelessFileLoader");
/// `True` once `_frozen_importlib_external` made the native file loaders CPython's classes
/// ([`graft_loader`]).
static LOADERS_GRAFTED: StateKey = StateKey::new("import.loaders_grafted");

/// The extension-module suffixes of the C API: those `_imp.create_dynamic` loads, and CPython's
/// own, which the default file finder matches after source files so that importing such a
/// binary raises the C API's refusal instead of being ignored.
static EXTENSION_SUFFIXES: std::sync::OnceLock<ExtensionSuffixes> = std::sync::OnceLock::new();

#[derive(Clone, Copy)]
struct ExtensionSuffixes {
    loadable: &'static [&'static str],
    foreign: &'static [&'static str],
}

/// Tells the importer which extension suffixes the C API loads and which it refuses.
///
/// `loadable` suffixes are tried before `.py`, `foreign` (CPython's binaries) after it. The
/// builtins crate calls this once at start-up; until then no extension file is matched.
pub fn set_extension_suffixes(loadable: &'static [&'static str], foreign: &'static [&'static str]) {
    let _ = EXTENSION_SUFFIXES.set(ExtensionSuffixes { loadable, foreign });
}

/// The default file finder's `(loader, suffixes)` details in CPython's order: extension
/// modules, source files, the refused CPython binaries (`None` for an empty group), then
/// sourceless bytecode (`.pyc`).
fn default_loader_details(vm: &mut VmThread) -> PyResult<[Value; 4]> {
    let source = register_metadata_type(
        vm,
        &SOURCE_LOADER_TYPE,
        "SourceFileLoader",
        "_frozen_importlib_external",
        SOURCE_METHODS,
    )?
    .value(&vm.rt);
    let suffix = intern::intern_static(&mut vm.rt, ".py")?;
    let suffixes = tuple::from_slice(&mut vm.rt, &[suffix])?;
    let source = tuple::from_slice(&mut vm.rt, &[source, suffixes])?;
    let sourceless = register_metadata_type(
        vm,
        &SOURCELESS_LOADER_TYPE,
        "SourcelessFileLoader",
        "_frozen_importlib_external",
        SOURCELESS_METHODS,
    )?
    .value(&vm.rt);
    let suffix = intern::intern_static(&mut vm.rt, ".pyc")?;
    let suffixes = tuple::from_slice(&mut vm.rt, &[suffix])?;
    let sourceless = tuple::from_slice(&mut vm.rt, &[sourceless, suffixes])?;
    let Some(groups) = EXTENSION_SUFFIXES.get().copied() else {
        return Ok([Value::NONE, source, Value::NONE, sourceless]);
    };
    let extension = register_metadata_type(
        vm,
        &EXTENSION_LOADER_TYPE,
        "ExtensionFileLoader",
        "_frozen_importlib_external",
        EXTENSION_METHODS,
    )?
    .value(&vm.rt);
    let mut details = [Value::NONE, source, Value::NONE, sourceless];
    for (slot, group) in [(0, groups.loadable), (2, groups.foreign)] {
        if group.is_empty() {
            continue;
        }
        let names = list::from_slice(&mut vm.rt, &[])?;
        let output = Gc::<list::List>::exact(names).expect("new list");
        for suffix in group {
            let suffix = intern::intern_static(&mut vm.rt, suffix)?;
            list::append(&mut vm.rt, output, suffix)?;
        }
        details[slot] = tuple::from_slice(&mut vm.rt, &[extension, names])?;
    }
    Ok(details)
}

static EXTENSION_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::method("__init__", NativeFn::Keywords(extension_loader_constructor)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::method("__eq__", NativeFn::OneArg(extension_loader_eq)),
    MethodDef::method("__hash__", NativeFn::NoArgs(extension_loader_hash)),
    MethodDef::method("create_module", NativeFn::OneArg(extension_create_module))
        .with_doc("Create an uninitialized extension module"),
    MethodDef::method("exec_module", NativeFn::OneArg(extension_exec_module))
        .with_doc("Initialize an extension module"),
    MethodDef::method("is_package", NativeFn::OneArg(extension_is_package))
        .with_doc("Return True if the extension module is a package."),
    MethodDef::method("get_code", NativeFn::OneArg(extension_none))
        .with_doc("Return None as an extension module cannot create a code object."),
    MethodDef::method("get_source", NativeFn::OneArg(extension_none))
        .with_doc("Return None as extension modules have no source code."),
    MethodDef::method(
        "get_filename",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: loader_filename_entry,
        },
    )
    .with_doc("Return the path to the source file as found by the finder."),
    MethodDef::method("get_data", NativeFn::OneArg(loader_get_data))
        .with_doc("Return the data from path as raw bytes."),
    MethodDef::method(
        "get_resource_reader",
        NativeFn::OneArg(loader_resource_reader),
    ),
];

fn extension_loader_constructor(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kw: Value,
) -> PyResult<Value> {
    let values = constructor_args(
        rt,
        args,
        kw,
        &["name", "path"],
        2,
        2,
        "ExtensionFileLoader.__init__",
    )?;
    source_loader_init(rt, this, &values)
}

/// `self.__class__ == other.__class__ and self.__dict__ == other.__dict__`.
fn extension_loader_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let class_key = rt.name(Name::Class);
    let mine = attribute::getattr(rt, this, class_key)?;
    let theirs = attribute::getattr(rt, other, class_key)?;
    if !objects::compare::eq(rt, mine, theirs)? {
        return Ok(Value::FALSE);
    }
    let dict_key = rt.name(Name::Dict);
    let mine = attribute::getattr(rt, this, dict_key)?;
    let theirs = attribute::getattr(rt, other, dict_key)?;
    objects::compare::eq(rt, mine, theirs).map(Value::from_bool)
}

/// `hash(self.name) ^ hash(self.path)`.
fn extension_loader_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = get_attr(rt, this, "name")?;
    let path = get_attr(rt, this, "path")?;
    let hash = objects::hashing::hash(rt, name)? ^ objects::hashing::hash(rt, path)?;
    objects::int::from_i64(rt, hash)
}

/// Calls `_imp.<function>(argument)`, as `_bootstrap_external` does through its `_imp` global.
fn call_imp(vm: &mut VmThread, function: &'static str, argument: Value) -> PyResult<Value> {
    let imp = find_and_load(vm, "_imp")?;
    let function = get_attr(&mut vm.rt, imp, function)?;
    object_call::call(&mut vm.rt, function, &[argument], Value::NONE)
}

/// `_bootstrap._verbose_message`: `# <message>` on stderr under `-v`.
fn verbose_message(vm: &mut VmThread, message: impl FnOnce(&mut Rt) -> PyResult<String>) {
    if crate::program::flags(vm).verbose == 0 {
        return;
    }
    match message(&mut vm.rt) {
        Ok(text) => eprintln!("# {text}"),
        Err(_) => vm.rt.clear_exception(),
    }
}

fn quoted_attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<String> {
    let value = get_attr(rt, object, name)?;
    let shown = repr::repr(rt, value)?;
    Ok(text(shown).unwrap_or_default())
}

fn extension_create_module(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    // SAFETY: loader methods run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let module = call_imp(vm, "create_dynamic", spec)?;
    verbose_message(vm, |rt| {
        Ok(format!(
            "extension module {} loaded from {}",
            quoted_attr(rt, spec, "name")?,
            quoted_attr(rt, this, "path")?
        ))
    });
    Ok(module)
}

fn extension_exec_module(rt: &mut Rt, this: Value, module: Value) -> PyResult<Value> {
    // SAFETY: loader methods run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    call_imp(vm, "exec_dynamic", module)?;
    verbose_message(vm, |rt| {
        Ok(format!(
            "extension module {} executed from {}",
            quoted_attr(rt, this, "name")?,
            quoted_attr(rt, this, "path")?
        ))
    });
    Ok(Value::NONE)
}

/// True when the file is `__init__` plus one of `_imp.extension_suffixes()`.
fn extension_is_package(rt: &mut Rt, this: Value, _fullname: Value) -> PyResult<Value> {
    let path = get_attr(rt, this, "path")?;
    let path = text(path).unwrap_or_default();
    let file = path.rsplit('/').next().unwrap_or(&path);
    let loadable = EXTENSION_SUFFIXES.get().is_some_and(|groups| {
        groups
            .loadable
            .iter()
            .any(|suffix| file == format!("__init__{suffix}"))
    });
    Ok(Value::from_bool(loadable))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for native methods"
)]
const fn extension_none(_rt: &mut Rt, _this: Value, _fullname: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// Registers the importer metadata types without requiring sys.modules to exist yet.
pub(crate) fn install_types(vm: &mut VmThread) -> PyResult<()> {
    lazy::install_type(vm)?;
    register_metadata_type(
        vm,
        &SPEC_TYPE,
        "ModuleSpec",
        "_frozen_importlib",
        SPEC_METHODS,
    )?;
    register_metadata_type(
        vm,
        &SOURCE_LOADER_TYPE,
        "SourceFileLoader",
        "_frozen_importlib_external",
        SOURCE_METHODS,
    )?;
    register_metadata_type(
        vm,
        &NAMESPACE_LOADER_TYPE,
        "NamespaceLoader",
        "_frozen_importlib_external",
        NAMESPACE_METHODS,
    )?;
    register_metadata_type(
        vm,
        &NAMESPACE_PATH_TYPE,
        "NamespacePath",
        "_frozen_importlib_external",
        NAMESPACE_PATH_METHODS,
    )?;
    register_metadata_type(
        vm,
        &BUILTIN_IMPORTER_TYPE,
        "BuiltinImporter",
        "_frozen_importlib",
        BUILTIN_IMPORTER_METHODS,
    )?;
    Ok(())
}

fn metadata_new(rt: &mut Rt, class: Value, args: &[Value], _kw: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("new descriptor checked the class");
    let object = rt.ty(BuiltinType::Object);
    if !args.is_empty() && ty.slot(objects::Slot::Init) == object.slot(objects::Slot::Init) {
        let name = get_attr(rt, class, "__name__")?;
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{}() takes no arguments", text(name).expect("type name")),
        ));
    }
    // Reuse object.__new__'s allocation and abstract-class checks. Suppress its redundant
    // argument validation: these native wrappers stand in for inherited object.__new__.
    let allocator = object.slot(objects::Slot::New).expect("object allocator");
    let definition = objects::descr::native_def(allocator).expect("object.__new__ is native");
    let objects::MethodKind::New(NativeFn::Keywords(allocate)) = definition.kind else {
        unreachable!("object.__new__ uses the keywords native convention");
    };
    allocate(rt, class, &[], Value::NONE)
}

fn constructor_args<const N: usize>(
    rt: &mut Rt,
    args: &[Value],
    kw: Value,
    names: &[&str; N],
    required: usize,
    positional: usize,
    label: &str,
) -> PyResult<[Value; N]> {
    let keys = Gc::<tuple::Tuple>::downcast(kw);
    let nkw = keys.map_or(0, tuple::len);
    let npos = args.len() - nkw;
    if npos > positional {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{label}() takes {} positional arguments but {} were given",
                positional + 1,
                npos + 1
            ),
        ));
    }
    let mut values = [Value::NONE; N];
    let mut assigned = [false; N];
    values[..npos].copy_from_slice(&args[..npos]);
    assigned[..npos].fill(true);
    if let Some(keys) = keys {
        for index in 0..nkw {
            let name = text(tuple::item(keys, index)).unwrap_or_default();
            let Some(slot) = names.iter().position(|candidate| *candidate == name) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{label}() got an unexpected keyword argument '{name}'"),
                ));
            };
            if assigned[slot] {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{label}() got multiple values for argument '{name}'"),
                ));
            }
            assigned[slot] = true;
            values[slot] = args[npos + index];
        }
    }
    let missing: Vec<_> = (0..required)
        .filter(|index| !assigned[*index])
        .map(|index| names[index])
        .collect();
    if !missing.is_empty() {
        let quoted: Vec<_> = missing.iter().map(|name| format!("'{name}'")).collect();
        let listing = match quoted.as_slice() {
            [one] => one.clone(),
            [one, two] => format!("{one} and {two}"),
            _ => format!(
                "{}, and {}",
                quoted[..quoted.len() - 1].join(", "),
                quoted.last().expect("missing")
            ),
        };
        let count = missing.len();
        let noun = if count == 1 { "argument" } else { "arguments" };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{label}() missing {count} required positional {noun}: {listing}"),
        ));
    }
    Ok(values)
}

fn register_metadata_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    module_name: &'static str,
    methods: &'static [MethodDef],
) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty);
    }
    let spec = typeops::StaticTypeSpec {
        name,
        module: module_name,
        doc: None,
        layout: InstanceLayout {
            kind: Some(abi::ObjKind::Instance),
            fields: 1,
            dict_field: 0,
            basic_size: size_of::<Instance>() as u32,
        },
        flags: TypeFlags::BASE_TYPE,
        methods,
    };
    let ty = typeops::new_static_type(&mut vm.rt, &spec, &[])?;
    // CPython defines every one of these classes in Python (`importlib._bootstrap` and
    // `_bootstrap_external`), so they take attribute assignment; the paths that run their
    // native methods directly check those are still in place ([`native_in_place`]).
    ty.flags.set(ty.flags().without(TypeFlags::IMMUTABLE));
    vm.register_type(key, ty);
    if std::ptr::eq(key, &BUILTIN_IMPORTER_TYPE) {
        let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
        let origin = intern::intern_static(&mut vm.rt, "built-in")?;
        set_dict(&mut vm.rt, namespace, "_ORIGIN", origin)?;
    }
    if std::ptr::eq(key, &NAMESPACE_PATH_TYPE) {
        let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
        let epoch = vm.state(&NAMESPACE_EPOCH);
        let epoch = if epoch.is_int() {
            epoch
        } else {
            Value::int(0).expect("zero")
        };
        set_dict(&mut vm.rt, namespace, "_epoch", epoch)?;
    }
    Ok(ty)
}

/// Gives a pre-registered native module CPython's built-in loader, package and spec fields.
pub fn set_builtin_metadata(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let (ty, name) = initialize_builtin_metadata(vm, module)?;
    let name_text = text(name).expect("native module name");
    if vm
        .native_initializer(&name_text)
        .is_some_and(|entry| entry.phase == NativePhase::Multi)
    {
        return Ok(());
    }
    let registry = native_registry(vm, ty)?;
    dict::setitem(&mut vm.rt, registry, name, module)
}

fn initialize_builtin_metadata(vm: &mut VmThread, module: Value) -> PyResult<(Gc<Type>, Value)> {
    let ty = register_metadata_type(
        vm,
        &BUILTIN_IMPORTER_TYPE,
        "BuiltinImporter",
        "_frozen_importlib",
        BUILTIN_IMPORTER_METHODS,
    )?;
    let loader = ty.value(&vm.rt);
    let name_key = vm.rt.name(Name::DunderName);
    let name = attribute::getattr(&mut vm.rt, module, name_key)?;
    let origin = intern::intern_static(&mut vm.rt, "built-in")?;
    let spec = new_spec(vm, name, loader, origin, Value::NONE)?;
    set_attr(&mut vm.rt, spec, "_set_fileattr", Value::FALSE)?;
    let ns = attrs::existing_dict(&vm.rt, spec).expect("spec namespace");
    let key = intern::intern_static(&mut vm.rt, "_initializing")?;
    dict::delitem(&mut vm.rt, ns, key)?;
    let key = vm.rt.name(Name::Spec);
    attribute::setattr(&mut vm.rt, module, key, spec)?;
    let key = vm.rt.name(Name::Loader);
    attribute::setattr(&mut vm.rt, module, key, loader)?;
    let key = vm.rt.name(Name::Package);
    let package = vm.rt.shared().consts.empty_str;
    attribute::setattr(&mut vm.rt, module, key, package)?;
    Ok((ty, name))
}

/// Saves the two eager core namespaces; lazy single-phase modules snapshot on first import.
pub fn freeze_builtin_modules(vm: &mut VmThread) -> PyResult<()> {
    for name in ["builtins", "sys"] {
        if let Some(module) = native_module(vm, name)? {
            snapshot_native(vm, module)?;
        }
    }
    Ok(())
}

fn copy_namespace(rt: &mut Rt, source: Gc<Dict>) -> PyResult<Value> {
    let copy = dict::new(rt)?;
    let output = Gc::<Dict>::downcast(copy).expect("dict");
    copy_into(rt, source, output)?;
    Ok(copy)
}

fn copy_into(rt: &mut Rt, source: Gc<Dict>, output: Gc<Dict>) -> PyResult<()> {
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(source, &mut cursor) {
        dict::setitem(rt, output, key, value)?;
    }
    Ok(())
}

fn native_snapshot(vm: &mut VmThread, name: Value, original: Value) -> PyResult<Gc<Dict>> {
    let ty = vm
        .registered_type(&BUILTIN_IMPORTER_TYPE)
        .expect("native importer");
    let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
    let key = intern::intern_static(&mut vm.rt, "_snapshots")?;
    let snapshots = dict::lookup(&mut vm.rt, namespace, key)?.and_then(Gc::<Dict>::downcast);
    if let Some(snapshot) = snapshots
        .and_then(|snapshots| dict::get_str(snapshots, Gc::<Str>::downcast(name).expect("name")))
        .and_then(Gc::<Dict>::downcast)
    {
        Ok(snapshot)
    } else {
        Ok(module::namespace(
            Gc::<module::Module>::downcast(original).expect("native module"),
        ))
    }
}

fn reload_builtin(vm: &mut VmThread, name: &str, original: Value) -> PyResult<Value> {
    let name = string::from_str(&mut vm.rt, name)?;
    let source = native_snapshot(vm, name, original)?;
    let value = module::new(&mut vm.rt, name)?.value(&vm.rt);
    let output = module::namespace(Gc::<module::Module>::downcast(value).expect("module"));
    copy_into(&mut vm.rt, source, output)?;
    initialize_builtin_metadata(vm, value)?;
    let key = vm.rt.name(Name::Spec);
    let spec = attribute::getattr(&mut vm.rt, value, key)?;
    set_attr(&mut vm.rt, spec, "_initializing", Value::FALSE)?;
    Ok(value)
}

fn native_registry(vm: &mut VmThread, ty: Gc<Type>) -> PyResult<Gc<Dict>> {
    let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
    let key = intern::intern_static(&mut vm.rt, "_modules")?;
    // The class is mutable: whatever replaced the registry is replaced in turn.
    if let Some(registry) = dict::lookup(&mut vm.rt, namespace, key)?.and_then(Gc::<Dict>::exact) {
        return Ok(registry);
    }
    let registry = dict::new(&mut vm.rt)?;
    dict::setitem(&mut vm.rt, namespace, key, registry)?;
    Ok(Gc::<Dict>::downcast(registry).expect("dict"))
}
fn native_module(vm: &mut VmThread, name: &str) -> PyResult<Option<Value>> {
    let Some(ty) = vm.registered_type(&BUILTIN_IMPORTER_TYPE) else {
        return Ok(None);
    };
    let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
    let key = intern::intern_static(&mut vm.rt, "_modules")?;
    let Some(registry) = dict::lookup(&mut vm.rt, namespace, key)?.and_then(Gc::<Dict>::downcast)
    else {
        return Ok(None);
    };
    let name = string::from_str(&mut vm.rt, name)?;
    dict::lookup(&mut vm.rt, registry, name)
}
fn known_native(vm: &mut VmThread, name: &str) -> PyResult<bool> {
    Ok(vm.native_initializer(name).is_some() || native_module(vm, name)?.is_some())
}

fn create_native(vm: &mut VmThread, name: &str) -> PyResult<Value> {
    crate::interpreters::check_native_module(vm, name)?;
    if let Some(entry) = vm.native_initializer(name) {
        if entry.phase == NativePhase::Single
            && let Some(original) = native_module(vm, name)?
        {
            return reload_builtin(vm, name, original);
        }
        let value = vm.init_native(name, entry.init)?;
        if Gc::<module::Module>::downcast(value).is_none() {
            return Err(vm.rt.raise(
                Exc::SystemError,
                format_args!("initialization of {name} did not return an extension module"),
            ));
        }
        let namespace =
            module::namespace(Gc::<module::Module>::downcast(value).expect("native module"));
        let key = vm.rt.name(Name::Spec);
        let metadata_ready = dict::lookup(&mut vm.rt, namespace, key)?
            .is_some_and(|spec| vm.is_registered_exact(spec, &SPEC_TYPE));
        if !metadata_ready {
            set_builtin_metadata(vm, value)?;
        }
        if entry.phase == NativePhase::Single {
            let ty = vm
                .registered_type(&BUILTIN_IMPORTER_TYPE)
                .expect("native importer");
            let registry = native_registry(vm, ty)?;
            let key = vm.rt.name(Name::DunderName);
            let name = dict::lookup(&mut vm.rt, namespace, key)?.expect("native name");
            dict::setitem(&mut vm.rt, registry, name, value)?;
            snapshot_native(vm, value)?;
        }
        let key = vm.rt.name(Name::Spec);
        let spec = attribute::getattr(&mut vm.rt, value, key)?;
        set_attr(&mut vm.rt, spec, "_initializing", Value::FALSE)?;
        return Ok(value);
    }
    let original = native_module(vm, name)?.expect("known eager native");
    reload_builtin(vm, name, original)
}

fn snapshot_native(vm: &mut VmThread, value: Value) -> PyResult<()> {
    let ty = vm
        .registered_type(&BUILTIN_IMPORTER_TYPE)
        .expect("native importer");
    let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
    let key = intern::intern_static(&mut vm.rt, "_snapshots")?;
    let snapshots = if let Some(snapshots) =
        dict::lookup(&mut vm.rt, namespace, key)?.and_then(Gc::<Dict>::exact)
    {
        snapshots
    } else {
        let snapshots = dict::new(&mut vm.rt)?;
        dict::setitem(&mut vm.rt, namespace, key, snapshots)?;
        Gc::<Dict>::downcast(snapshots).expect("dict")
    };
    let object = Gc::<module::Module>::downcast(value).expect("native module");
    let name_key = vm.rt.name(Name::DunderName);
    let name = dict::lookup(&mut vm.rt, module::namespace(object), name_key)?.expect("module name");
    let copy = copy_namespace(&mut vm.rt, module::namespace(object))?;
    dict::setitem(&mut vm.rt, snapshots, name, copy)
}

fn clear_native_cache(vm: &mut VmThread, name: Value) -> PyResult<()> {
    let Some(ty) = vm.registered_type(&BUILTIN_IMPORTER_TYPE) else {
        return Ok(());
    };
    let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
    for key in ["_modules", "_snapshots"] {
        let key = intern::intern_static(&mut vm.rt, key)?;
        if let Some(table) =
            dict::lookup(&mut vm.rt, namespace, key)?.and_then(Gc::<Dict>::downcast)
            && dict::delitem(&mut vm.rt, table, name).is_err()
            && !vm.rt.catch(Exc::KeyError)
        {
            return Err(vm.rt.raised());
        }
    }
    Ok(())
}

/// Implements _`imp.create_builtin`, reading spec.name and returning None for unknown names.
///
/// Our native initializers populate a module in one call, so creation performs both C
/// initialization phases. Multi-phase modules are fresh and are not entered in sys.modules;
/// single-phase modules reuse a cached module or restore their initial namespace snapshot.
/// Loader/package/spec attributes remain None for importlib to initialize from its spec.
pub fn create_builtin(vm: &mut VmThread, spec: Value) -> PyResult<Value> {
    let name = get_attr(&mut vm.rt, spec, "name")?;
    let name_text = text(name).ok_or_else(|| {
        vm.rt.raise(
            Exc::TypeError,
            format_args!("name must be string, not {}", vm.rt.type_name(name)),
        )
    })?;
    if !known_native(vm, &name_text)? {
        return Ok(Value::NONE);
    }
    let single_phase = vm
        .native_initializer(&name_text)
        .is_none_or(|entry| entry.phase == NativePhase::Single);
    let table = original_modules(vm)?;
    let previous = dict::lookup(&mut vm.rt, table, name)?;
    let initialized = native_module(vm, &name_text)?.is_some();
    let creation: PyResult<Value> = (|| {
        Ok(if single_phase {
            if let Some(cached) =
                previous.filter(|value| Gc::<module::Module>::downcast(*value).is_some())
            {
                if let Some(original) = native_module(vm, &name_text)? {
                    let source = native_snapshot(vm, name, original)?;
                    let output =
                        module::namespace(Gc::<module::Module>::downcast(cached).expect("module"));
                    copy_into(&mut vm.rt, source, output)?;
                    cached
                } else {
                    create_native(vm, &name_text)?
                }
            } else {
                create_native(vm, &name_text)?
            }
        } else {
            create_native(vm, &name_text)?
        })
    })();
    let Ok(value) = creation else {
        let pending = vm.rt.take_exception();
        if let Some(previous) = previous {
            dict::setitem(&mut vm.rt, table, name, previous)?;
        } else if dict::delitem(&mut vm.rt, table, name).is_err() && !vm.rt.catch(Exc::KeyError) {
            return Err(vm.rt.raised());
        }
        if !initialized {
            clear_native_cache(vm, name)?;
        }
        return Err(vm.rt.raise_value(pending));
    };
    if single_phase {
        dict::setitem(&mut vm.rt, table, name, value)?;
    } else if dict::lookup(&mut vm.rt, table, name)? == Some(value) {
        // Native construction helpers may publish early; the low-level create API must not.
        if let Some(previous) = previous {
            dict::setitem(&mut vm.rt, table, name, previous)?;
        } else {
            dict::delitem(&mut vm.rt, table, name)?;
        }
    }
    let namespace =
        module::namespace(Gc::<module::Module>::downcast(value).expect("native module"));
    for key in [Name::Spec, Name::Loader, Name::Package] {
        let key = vm.rt.name(key);
        dict::setitem(&mut vm.rt, namespace, key, Value::NONE)?;
    }
    Ok(value)
}

/// Implements _`imp.exec_builtin`: initialization already completed in `create_builtin`.
///
/// CPython returns the integer 0 even for non-module arguments. No module inspection or
/// repeated execution is needed with the fully populated native-initializer contract.
pub const fn exec_builtin(_vm: &mut VmThread, _module: Value) -> PyResult<Value> {
    Ok(Value::int(0).expect("zero"))
}

fn checked_native(rt: &mut Rt, name: Value) -> PyResult<()> {
    let name_text =
        text(name).ok_or_else(|| rt.raise(Exc::TypeError, "module name must be a string"))?;
    // SAFETY: builtin import methods run in the interpreter whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    if known_native(vm, &name_text)? {
        return Ok(());
    }
    Err(vm.rt.raise(
        Exc::ImportError,
        format_args!("'{name_text}' is not a built-in module"),
    ))
}
static BUILTIN_IMPORTER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::class_method("find_spec", NativeFn::Keywords(builtin_find_spec)),
    MethodDef::class_method("create_module", NativeFn::OneArg(builtin_create_module)),
    MethodDef::class_method("exec_module", NativeFn::OneArg(builtin_exec_module)),
    MethodDef::class_method("get_code", NativeFn::OneArg(builtin_get_source)),
    MethodDef::class_method("get_source", NativeFn::OneArg(builtin_get_source)),
    MethodDef::class_method("is_package", NativeFn::OneArg(builtin_is_package)),
];
fn builtin_find_spec(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let nkw = Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    let npos = args.len() - nkw;
    let mut fullname = args.first().copied().filter(|_| npos > 0);
    if let Some(keys) = Gc::<tuple::Tuple>::downcast(kwnames) {
        for i in 0..nkw {
            let key = text(tuple::item(keys, i)).unwrap_or_default();
            if key == "fullname" && fullname.is_none() {
                fullname = Some(args[npos + i]);
            } else if key != "path" && key != "target" {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "BuiltinImporter.find_spec() got an unexpected keyword argument '{key}'"
                    ),
                ));
            }
        }
    }
    let Some(fullname) = fullname else {
        return Err(rt.raise(
            Exc::TypeError,
            "BuiltinImporter.find_spec() missing 1 required positional argument: 'fullname'",
        ));
    };
    if npos > 3 {
        return Err(rt.raise(Exc::TypeError, format_args!("BuiltinImporter.find_spec() takes from 2 to 4 positional arguments but {} were given", npos + 1)));
    }
    // SAFETY: builtin import methods run in their interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(spec) = builtin_spec(vm, fullname)? else {
        return Ok(Value::NONE);
    };
    set_attr(&mut vm.rt, spec, "loader", this)?;
    Ok(spec)
}
fn builtin_create_module(rt: &mut Rt, _this: Value, spec: Value) -> PyResult<Value> {
    // SAFETY: builtin import methods run in their interpreter.
    create_builtin(unsafe { VmThread::from_rt(rt) }, spec)
}
fn builtin_exec_module(rt: &mut Rt, _this: Value, module: Value) -> PyResult<Value> {
    // SAFETY: builtin import methods run in their interpreter.
    exec_builtin(unsafe { VmThread::from_rt(rt) }, module)?;
    Ok(Value::NONE)
}
fn builtin_get_source(rt: &mut Rt, _this: Value, name: Value) -> PyResult<Value> {
    checked_native(rt, name)?;
    Ok(Value::NONE)
}
fn builtin_is_package(rt: &mut Rt, _this: Value, name: Value) -> PyResult<Value> {
    checked_native(rt, name)?;
    Ok(Value::FALSE)
}

/// A `SourceFileLoader(name, path)` of the native importer (`__main__.__loader__` of a
/// script).
pub(crate) fn main_source_loader(vm: &mut VmThread, name: Value, path: Value) -> PyResult<Value> {
    new_loader(vm, name, path, LoaderKind::Source)
}

/// A `TypeScript`/`JavaScript` main's `TsFileLoader`.
pub(crate) fn main_ts_loader(vm: &mut VmThread, name: Value, path: Value) -> PyResult<Value> {
    new_ts_loader(vm, name, path)
}

/// A `.pyc` main's `SourcelessFileLoader`, initialized without importing its Python bases.
pub(crate) fn main_sourceless_loader(
    vm: &mut VmThread,
    name: Value,
    path: Value,
) -> PyResult<Value> {
    let class = register_metadata_type(
        vm,
        &SOURCELESS_LOADER_TYPE,
        "SourcelessFileLoader",
        "_frozen_importlib_external",
        SOURCELESS_METHODS,
    )?;
    let loader = instance::new(&mut vm.rt, class)?;
    source_loader_init(&mut vm.rt, loader, &[name, path])?;
    Ok(loader)
}

/// The native `BuiltinImporter` class (`__main__.__loader__` of `-c`, `-m` and stdin).
pub(crate) fn builtin_importer(vm: &mut VmThread) -> PyResult<Value> {
    Ok(register_metadata_type(
        vm,
        &BUILTIN_IMPORTER_TYPE,
        "BuiltinImporter",
        "_frozen_importlib",
        BUILTIN_IMPORTER_METHODS,
    )?
    .value(&vm.rt))
}

#[derive(Clone, Copy)]
enum LoaderKind {
    Source,
    Namespace,
}
fn new_loader(vm: &mut VmThread, name: Value, path: Value, kind: LoaderKind) -> PyResult<Value> {
    let (key, type_name, methods) = match kind {
        LoaderKind::Source => (&SOURCE_LOADER_TYPE, "SourceFileLoader", SOURCE_METHODS),
        LoaderKind::Namespace => (&NAMESPACE_LOADER_TYPE, "NamespaceLoader", NAMESPACE_METHODS),
    };
    let ty = register_metadata_type(vm, key, type_name, "_frozen_importlib_external", methods)?;
    let value = instance::new(&mut vm.rt, ty)?;
    match kind {
        LoaderKind::Source => {
            set_attr(&mut vm.rt, value, "name", name)?;
            set_attr(&mut vm.rt, value, "path", path)?;
        }
        LoaderKind::Namespace => set_attr(&mut vm.rt, value, "_path", path)?,
    }
    Ok(value)
}

fn new_spec(
    vm: &mut VmThread,
    name: Value,
    loader: Value,
    origin: Value,
    locations: Value,
) -> PyResult<Value> {
    let ty = register_metadata_type(
        vm,
        &SPEC_TYPE,
        "ModuleSpec",
        "_frozen_importlib",
        SPEC_METHODS,
    )?;
    let value = instance::new(&mut vm.rt, ty)?;
    initialize_spec(
        &mut vm.rt,
        value,
        name,
        loader,
        origin,
        locations,
        Value::NONE,
    )?;
    set_attr(&mut vm.rt, value, "_initializing", Value::FALSE)?;
    set_attr(
        &mut vm.rt,
        value,
        "_set_fileattr",
        Value::from_bool(!origin.is_none()),
    )?;
    Ok(value)
}

fn new_namespace_path(vm: &mut VmThread, name: Value, path: Value) -> PyResult<Value> {
    let finder = vm
        .registered_type(&PATH_FINDER_TYPE)
        .expect("installed path finder")
        .value(&vm.rt);
    let callback = get_attr(&mut vm.rt, finder, "_get_spec")?;
    new_namespace_path_with(vm, name, path, callback)
}

fn new_namespace_path_with(
    vm: &mut VmThread,
    name: Value,
    path: Value,
    callback: Value,
) -> PyResult<Value> {
    let ty = register_metadata_type(
        vm,
        &NAMESPACE_PATH_TYPE,
        "NamespacePath",
        "_frozen_importlib_external",
        NAMESPACE_PATH_METHODS,
    )?;
    let value = instance::new(&mut vm.rt, ty)?;
    initialize_namespace_path(vm, value, name, path, callback)?;
    Ok(value)
}

fn namespace_parent_names(rt: &mut Rt, name: Value) -> PyResult<(Value, Value)> {
    if let Some(name) = Gc::<Str>::exact(name) {
        let name = name.to_string();
        if let Some((parent, _)) = name.rsplit_once('.') {
            let parent = string::from_str(rt, parent)?;
            return Ok((parent, rt.name(Name::Path)));
        }
        return Ok((
            intern::intern_static(rt, "sys")?,
            intern::intern_static(rt, "path")?,
        ));
    }
    let partition = get_attr(rt, name, "rpartition")?;
    let dot = intern::intern_static(rt, ".")?;
    let pieces = object_call::call(rt, partition, &[dot], Value::NONE)?;
    let iterator = container::iter(rt, pieces)?;
    let mut values = [Value::NONE; 3];
    for (index, slot) in values.iter_mut().enumerate() {
        *slot = container::next(rt, iterator)?.ok_or_else(|| {
            rt.raise(
                Exc::ValueError,
                format_args!("not enough values to unpack (expected 3, got {index})"),
            )
        })?;
    }
    if container::next(rt, iterator)?.is_some() {
        return Err(rt.raise(Exc::ValueError, "too many values to unpack (expected 3)"));
    }
    let empty = rt.shared().consts.empty_str;
    if objects::compare::compare_bool(rt, values[1], empty, objects::RichOp::Eq)? {
        Ok((
            intern::intern_static(rt, "sys")?,
            intern::intern_static(rt, "path")?,
        ))
    } else {
        Ok((values[0], rt.name(Name::Path)))
    }
}

fn namespace_parent_path(vm: &mut VmThread, name: Value) -> PyResult<Value> {
    let (parent_name, path_name) = namespace_parent_names(&mut vm.rt, name)?;
    let table = module_table(vm)?;
    let parent = container::getitem(&mut vm.rt, table, parent_name)?;
    attribute::getattr(&mut vm.rt, parent, path_name)
}

fn parent_snapshot(rt: &mut Rt, path: Value) -> PyResult<Value> {
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    object_call::call(rt, tuple_type, &[path], Value::NONE)
}

fn initialize_namespace_path(
    vm: &mut VmThread,
    this: Value,
    name: Value,
    path: Value,
    finder: Value,
) -> PyResult<()> {
    set_attr(&mut vm.rt, this, "_name", name)?;
    set_attr(&mut vm.rt, this, "_path", path)?;
    let parent = namespace_parent_path(vm, name)?;
    let snapshot = parent_snapshot(&mut vm.rt, parent)?;
    set_attr(&mut vm.rt, this, "_last_parent_path", snapshot)?;
    let epoch = get_attr(&mut vm.rt, this, "_epoch")?;
    set_attr(&mut vm.rt, this, "_last_epoch", epoch)?;
    set_attr(&mut vm.rt, this, "_path_finder", finder)
}

fn namespace_path_constructor(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kw: Value,
) -> PyResult<Value> {
    let [name, path, finder] = constructor_args(
        rt,
        args,
        kw,
        &["name", "path", "path_finder"],
        3,
        3,
        "NamespacePath.__init__",
    )?;
    // SAFETY: namespace methods execute in the VM whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    initialize_namespace_path(vm, this, name, path, finder)?;
    Ok(Value::NONE)
}

fn namespace_loader_constructor(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kw: Value,
) -> PyResult<Value> {
    let [name, path, finder] = constructor_args(
        rt,
        args,
        kw,
        &["name", "path", "path_finder"],
        3,
        3,
        "NamespaceLoader.__init__",
    )?;
    // SAFETY: namespace methods execute in the VM whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&NAMESPACE_PATH_TYPE)
        .expect("installed namespace path");
    let value = instance::new(&mut vm.rt, ty)?;
    initialize_namespace_path(vm, value, name, path, finder)?;
    set_attr(&mut vm.rt, this, "_path", value)?;
    Ok(Value::NONE)
}

fn namespace_path_parent_names(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = get_attr(rt, this, "_name")?;
    let (parent, path) = namespace_parent_names(rt, name)?;
    tuple::from_slice(rt, &[parent, path])
}

fn namespace_path_parent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = get_attr(rt, this, "_name")?;
    // SAFETY: namespace methods execute in the VM whose runtime they receive.
    namespace_parent_path(unsafe { VmThread::from_rt(rt) }, name)
}

fn namespace_path_setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let path = get_attr(rt, this, "_path")?;
    container::setitem(rt, path, args[0], args[1])?;
    Ok(Value::NONE)
}

fn namespace_path(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = get_attr(rt, this, "_name")?;
    // SAFETY: namespace methods execute in the VM whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let parent = namespace_parent_path(vm, name)?;
    let parent = parent_snapshot(&mut vm.rt, parent)?;
    let last = get_attr(&mut vm.rt, this, "_last_parent_path")?;
    let epoch = get_attr(&mut vm.rt, this, "_epoch")?;
    let last_epoch = get_attr(&mut vm.rt, this, "_last_epoch")?;
    if !objects::compare::compare_bool(&mut vm.rt, parent, last, objects::RichOp::Eq)?
        || !objects::compare::compare_bool(&mut vm.rt, epoch, last_epoch, objects::RichOp::Eq)?
    {
        let callback = get_attr(&mut vm.rt, this, "_path_finder")?;
        let native = objects::descr::native_def(callback).is_some_and(|definition| {
            matches!(definition.kind, objects::MethodKind::ClassMethod(NativeFn::Keywords(f)) if std::ptr::fn_addr_eq(f, path_finder_get as fn(&mut Rt, Value, &[Value], Value) -> PyResult<Value>))
        });
        let spec = if native {
            path_get_spec(vm, name, parent, Value::NONE)?
        } else {
            object_call::call(&mut vm.rt, callback, &[name, parent], Value::NONE)?
        };
        if !spec.is_none() && get_attr(&mut vm.rt, spec, "loader")?.is_none() {
            let portions = get_attr(&mut vm.rt, spec, "submodule_search_locations")?;
            if number::truthy(&mut vm.rt, portions)? {
                set_attr(&mut vm.rt, this, "_path", portions)?;
            }
        }
        set_attr(&mut vm.rt, this, "_last_parent_path", parent)?;
        let epoch = get_attr(&mut vm.rt, this, "_epoch")?;
        set_attr(&mut vm.rt, this, "_last_epoch", epoch)?;
    }
    get_attr(&mut vm.rt, this, "_path")
}

/// Namespace portions used by module repr; identity is guarded by the registered type.
pub(crate) fn namespace_locations(rt: &mut Rt, loader: Value) -> PyResult<Option<Value>> {
    // SAFETY: module methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if !vm.is_registered_exact(loader, &NAMESPACE_LOADER_TYPE) {
        return Ok(None);
    }
    let path = get_attr(&mut vm.rt, loader, "_path")?;
    snapshot_iterable(&mut vm.rt, path).map(Some)
}

static NAMESPACE_PATH_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::method("__init__", NativeFn::Keywords(namespace_path_constructor)),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: namespace_path_setitem,
        },
    ),
    MethodDef::method(
        "_find_parent_path_names",
        NativeFn::NoArgs(namespace_path_parent_names),
    ),
    MethodDef::method("_get_parent_path", NativeFn::NoArgs(namespace_path_parent)),
    MethodDef::method("_recalculate", NativeFn::NoArgs(namespace_path)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::method("__iter__", NativeFn::NoArgs(namespace_path_iter)),
    MethodDef::method("__len__", NativeFn::NoArgs(namespace_path_len)),
    MethodDef::method("__getitem__", NativeFn::OneArg(namespace_path_item)),
    MethodDef::method("__contains__", NativeFn::OneArg(namespace_path_contains)),
    MethodDef::method("__repr__", NativeFn::NoArgs(namespace_path_repr)),
    MethodDef::method("append", NativeFn::OneArg(namespace_path_append)),
];
fn namespace_path_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let path = namespace_path(rt, this)?;
    container::iter(rt, path)
}
fn namespace_path_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let path = namespace_path(rt, this)?;
    let len = container::len(rt, path)?;
    objects::int::from_i64(rt, len as i64)
}
fn namespace_path_item(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let path = namespace_path(rt, this)?;
    container::getitem(rt, path, key)
}
fn namespace_path_contains(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let path = namespace_path(rt, this)?;
    container::contains(rt, path, key).map(Value::from_bool)
}
fn namespace_path_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let path = get_attr(rt, this, "_path")?;
    let path = repr::repr(rt, path)?;
    string::from_str(
        rt,
        &format!("NamespacePath({})", text(path).unwrap_or_default()),
    )
}
fn namespace_path_append(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let path = get_attr(rt, this, "_path")?;
    let append = get_attr(rt, path, "append")?;
    object_call::call(rt, append, &[item], Value::NONE)
}

/// importlib's `cache_from_source(path)` (ADR 0079): the `.pyc` file for `path` under
/// `sys.implementation.cache_tag`, `sys.flags.optimize` and `sys.pycache_prefix`.
fn cached_path(vm: &mut VmThread, path: &str) -> PyResult<String> {
    let (head, tail) = path.rsplit_once('/').unwrap_or(("", path));
    let (base, separator, rest) = tail
        .rsplit_once('.')
        .map_or(("", "", tail), |(base, rest)| (base, ".", rest));
    let stem = if base.is_empty() { rest } else { base };
    let mut name = format!("{stem}{separator}{}", source::CACHE_TAG);
    let (optimize, prefix) = match sys_object(vm)? {
        Some(sys) => {
            let flags = sys_attribute(vm, sys, "flags")?;
            let optimize = match flags {
                Some(flags) => sys_attribute(vm, flags, "optimize")?
                    .and_then(objects::int::to_i64)
                    .unwrap_or(0),
                None => 0,
            };
            let prefix = sys_attribute(vm, sys, "pycache_prefix")?.and_then(text);
            (optimize, prefix)
        }
        None => (0, None),
    };
    if optimize != 0 {
        let _ = write!(name, ".opt-{optimize}");
    }
    name.push_str(".pyc");
    let Some(prefix) = prefix else {
        return Ok(path_join(&[head, "__pycache__", &name]));
    };
    let head = if head.starts_with('/') {
        head.to_owned()
    } else {
        let cwd =
            std::env::current_dir().map_err(|error| os_error(&mut vm.rt, error, Path::new("")))?;
        path_join(&[
            &cwd.to_string_lossy(),
            head.strip_prefix("./").unwrap_or(head),
        ])
    };
    Ok(path_join(&[&prefix, head.trim_start_matches('/'), &name]))
}

/// `getattr(object, name)`, `None` when it is missing.
fn sys_attribute(vm: &mut VmThread, object: Value, name: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(&mut vm.rt, name)?;
    attribute::getattr_opt(&mut vm.rt, object, key)
}

/// importlib's POSIX `_path_join`: the non-empty parts without trailing slashes, joined by `/`.
fn path_join(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .map(|part| part.trim_end_matches('/'))
        .collect::<Vec<_>>()
        .join("/")
}
static SPEC_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::method("__init__", NativeFn::Keywords(spec_init)),
    MethodDef::method("__eq__", NativeFn::OneArg(spec_equal)),
    MethodDef::none("__hash__"),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::getter("parent", spec_parent),
    MethodDef::getset("has_location", spec_has_location, spec_set_has_location),
    MethodDef::getset("cached", spec_cached, spec_set_cached),
    MethodDef::method("__repr__", NativeFn::NoArgs(spec_repr)),
];
static SOURCE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::method("__init__", NativeFn::Keywords(source_loader_constructor)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::method(
        "get_filename",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: loader_filename_entry,
        },
    ),
    MethodDef::method("get_source", NativeFn::OneArg(loader_source)),
    MethodDef::method("get_code", NativeFn::OneArg(loader_code)),
    MethodDef::method("is_package", NativeFn::OneArg(loader_is_package)),
    MethodDef::method("create_module", NativeFn::OneArg(loader_create_module)),
    MethodDef::method("exec_module", NativeFn::OneArg(loader_exec_module)),
    MethodDef::method("get_data", NativeFn::OneArg(loader_get_data)),
    MethodDef::method(
        "get_resource_reader",
        NativeFn::OneArg(loader_resource_reader),
    ),
];
/// The native `SourcelessFileLoader`: a constructor only; everything else is CPython's
/// (`SourcelessFileLoader.get_code` reads x2's own `.pyc` format, `marshal` with
/// `MAGIC_NUMBER`; a CPython `.pyc` fails its magic-number check with `ImportError`).
static SOURCELESS_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::method(
        "__init__",
        NativeFn::Keywords(sourceless_loader_constructor),
    ),
    MethodDef::method("__getattr__", NativeFn::OneArg(sourceless_loader_getattr)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
];
static NAMESPACE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(metadata_new)),
    MethodDef::method("__init__", NativeFn::Keywords(namespace_loader_constructor)),
    MethodDef::getset("__dict__", attrs::dict_get, attrs::dict_set),
    MethodDef::method("is_package", NativeFn::OneArg(namespace_is_package)),
    MethodDef::method("get_source", NativeFn::OneArg(namespace_source)),
    MethodDef::method("get_code", NativeFn::OneArg(namespace_code)),
    MethodDef::method("create_module", NativeFn::OneArg(loader_create_module)),
    MethodDef::method("exec_module", NativeFn::OneArg(namespace_exec_module)),
    MethodDef::method(
        "get_resource_reader",
        NativeFn::OneArg(namespace_resource_reader),
    ),
];
fn spec_init(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let [name, loader, origin, state, is_package] = constructor_args(
        rt,
        args,
        kw,
        &["name", "loader", "origin", "loader_state", "is_package"],
        2,
        2,
        "ModuleSpec.__init__",
    )?;
    let locations = if number::truthy(rt, is_package)? {
        list::from_slice(rt, &[])?
    } else {
        Value::NONE
    };
    initialize_spec(rt, this, name, loader, origin, locations, state)?;
    Ok(Value::NONE)
}

fn source_loader_constructor(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kw: Value,
) -> PyResult<Value> {
    let values = constructor_args(
        rt,
        args,
        kw,
        &["fullname", "path"],
        2,
        2,
        "FileLoader.__init__",
    )?;
    source_loader_init(rt, this, &values)
}

/// `SourcelessFileLoader(fullname, path)`: imports `_frozen_importlib_external` first, which
/// gives the class CPython's methods ([`graft_loader`]).
fn sourceless_loader_constructor(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kw: Value,
) -> PyResult<Value> {
    // SAFETY: native methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    find_and_load(vm, FROZEN_BOOTSTRAP[1])?;
    source_loader_constructor(&mut vm.rt, this, args, kw)
}

/// Loads the Python loader API when a `.pyc` main actually asks for an inherited attribute.
fn sourceless_loader_getattr(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let name_text = Gc::<Str>::downcast(name).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "attribute name must be string, not '{}'",
                rt.type_name(name)
            ),
        )
    })?;
    // SAFETY: native methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    find_and_load(vm, FROZEN_BOOTSTRAP[1])?;
    // `graft_loader` usually removed this hook. A sys.modules replacement can prevent
    // the graft, so retry only the regular lookup, not the __getattr__ fallback.
    attrs::generic_getattr(&mut vm.rt, this, name)?.ok_or_else(|| {
        vm.rt.raise(
            Exc::AttributeError,
            format_args!(
                "'{}' object has no attribute '{}'",
                vm.rt.type_name(this),
                *name_text
            ),
        )
    })
}

fn file_finder_constructor(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let keys = Gc::<tuple::Tuple>::downcast(kw);
    let nkw = keys.map_or(0, tuple::len);
    let npos = args.len() - nkw;
    let mut path = args.first().copied().filter(|_| npos > 0);
    if let Some(keys) = keys {
        for index in 0..nkw {
            let name = text(tuple::item(keys, index)).unwrap_or_default();
            if name != "path" {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "FileFinder.__init__() got an unexpected keyword argument '{name}'"
                    ),
                ));
            }
            if path.is_some() {
                return Err(rt.raise(
                    Exc::TypeError,
                    "FileFinder.__init__() got multiple values for argument 'path'",
                ));
            }
            path = Some(args[npos + index]);
        }
    }
    let path = path.ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            "FileFinder.__init__() missing 1 required positional argument: 'path'",
        )
    })?;
    crate::scratch::rooted(rt, npos.max(1), |rt, values| {
        values.set(0, path);
        if npos > 1 {
            values.copy_from_slice(1, &args[1..npos]);
        }
        file_finder_init(rt, this, values)
    })
}

fn initialize_spec(
    rt: &mut Rt,
    spec: Value,
    name: Value,
    loader: Value,
    origin: Value,
    locations: Value,
    state: Value,
) -> PyResult<()> {
    for (key, item) in [
        ("name", name),
        ("loader", loader),
        ("origin", origin),
        ("loader_state", state),
        ("submodule_search_locations", locations),
        ("_set_fileattr", Value::FALSE),
        ("_cached", Value::NONE),
    ] {
        set_attr(rt, spec, key, item)?;
    }
    let children = list::from_slice(rt, &[])?;
    set_attr(rt, spec, "_uninitialized_submodules", children)
}

fn source_loader_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    set_attr(rt, this, "name", args[0])?;
    set_attr(rt, this, "path", args[1])?;
    Ok(Value::NONE)
}

fn spec_equal(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let locations = get_attr(rt, this, "submodule_search_locations")?;
    let result = (|| {
        let fields = [
            "name",
            "loader",
            "origin",
            "submodule_search_locations",
            "cached",
            "has_location",
        ];
        for (index, name) in fields.into_iter().enumerate() {
            let left = if name == "submodule_search_locations" {
                locations
            } else {
                get_attr(rt, this, name)?
            };
            let right = get_attr(rt, other, name)?;
            let equal = objects::compare::rich_compare(rt, left, right, objects::RichOp::Eq)?;
            if index == fields.len() - 1 {
                return Ok(equal);
            }
            if !number::truthy(rt, equal)? {
                return Ok(Value::FALSE);
            }
        }
        Ok(Value::TRUE)
    })();
    match result {
        Err(_) if rt.catch(Exc::AttributeError) => Ok(Value::NOT_IMPLEMENTED),
        result => result,
    }
}

fn spec_parent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = get_attr(rt, this, "name")?;
    if !get_attr(rt, this, "submodule_search_locations")?.is_none() {
        return Ok(name);
    }
    name_parent(rt, name)
}
fn name_parent(rt: &mut Rt, name: Value) -> PyResult<Value> {
    if let Some(name) = text(name) {
        return string::from_str(rt, name.rsplit_once('.').map_or("", |(parent, _)| parent));
    }
    let partition = get_attr(rt, name, "rpartition")?;
    let dot = intern::intern_static(rt, ".")?;
    let parts = object_call::call(rt, partition, &[dot], Value::NONE)?;
    container::getitem(rt, parts, Value::int(0).expect("zero"))
}
fn spec_has_location(rt: &mut Rt, this: Value) -> PyResult<Value> {
    get_attr(rt, this, "_set_fileattr")
}
fn spec_set_has_location(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(
            Exc::AttributeError,
            format_args!(
                "property 'has_location' of '{}' object has no deleter",
                rt.type_name(this)
            ),
        ));
    };
    let value = Value::from_bool(number::truthy(rt, value)?);
    set_attr(rt, this, "_set_fileattr", value)
}
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Python import suffixes are case-sensitive"
)]
fn spec_cached(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let cached = get_attr(rt, this, "_cached")?;
    if !cached.is_none() {
        return Ok(cached);
    }
    let origin = get_attr(rt, this, "origin")?;
    let location = get_attr(rt, this, "has_location")?;
    if number::truthy(rt, location)?
        && let Some(origin) = text(origin)
    {
        let cached = if origin.ends_with(".py") {
            // SAFETY: native methods run on the Rt prefix of their VmThread.
            let path = cached_path(unsafe { VmThread::from_rt(rt) }, &origin)?;
            string::from_str(rt, &path)?
        } else if origin.ends_with(".pyc") {
            get_attr(rt, this, "origin")?
        } else {
            return Ok(Value::NONE);
        };
        set_attr(rt, this, "_cached", cached)?;
        return Ok(cached);
    }
    Ok(Value::NONE)
}
fn spec_set_cached(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(
            Exc::AttributeError,
            format_args!(
                "property 'cached' of '{}' object has no deleter",
                rt.type_name(this)
            ),
        ));
    };
    set_attr(rt, this, "_cached", value)
}
fn spec_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = get_attr(rt, this, "name")?;
    let name = repr::repr(rt, name)?;
    let loader = get_attr(rt, this, "loader")?;
    let loader = repr::repr(rt, loader)?;
    // CPython: `self.__class__.__name__`, without the module.
    let class = rt.type_of(this).value(rt);
    let class_name = get_attr(rt, class, "__name__")?;
    let mut output = format!(
        "{}(name={}, loader={}",
        text(class_name).unwrap_or_default(),
        text(name).unwrap_or_default(),
        text(loader).unwrap_or_default()
    );
    let origin = get_attr(rt, this, "origin")?;
    if !origin.is_none() {
        let origin = repr::repr(rt, origin)?;
        let _ = write!(output, ", origin={}", text(origin).unwrap_or_default());
    }
    let locations = get_attr(rt, this, "submodule_search_locations")?;
    if !locations.is_none() {
        let locations = repr::to_str(rt, locations)?;
        let _ = write!(
            output,
            ", submodule_search_locations={}",
            text(locations).unwrap_or_default()
        );
    }
    output.push(')');
    string::from_str(rt, &output)
}
fn loader_check(rt: &mut Rt, this: Value, name: Value) -> PyResult<()> {
    let expected = get_attr(rt, this, "name")?;
    if name.is_none() || objects::compare::eq(rt, expected, name)? {
        return Ok(());
    }
    let name = repr::to_str(rt, name)?;
    Err(rt.raise(
        Exc::ImportError,
        format_args!(
            "loader for {} cannot handle {}",
            text(expected).unwrap_or_default(),
            text(name).unwrap_or_default()
        ),
    ))
}
fn loader_filename_entry(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    loader_filename(rt, this, args.first().copied().unwrap_or(Value::NONE))
}
fn loader_filename(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    loader_check(rt, this, name)?;
    get_attr(rt, this, "path")
}
fn loader_source(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    if let Some(method) = inherited_loader_method(
        rt,
        this,
        &SOURCE_LOADER_TYPE,
        SOURCE_METHODS,
        "get_source",
        &[],
    )? {
        return object_call::call(rt, method, &[name], Value::NONE);
    }
    let path = loader_filename(rt, this, name)?;
    let path = text(path).unwrap_or_default();
    let raw = std::fs::read(&path).map_err(|error| os_error(rt, error, Path::new(&path)))?;
    // SAFETY: source loader methods execute in their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let text = source::decode(vm, &raw, &path, frontend::lex::SourceKind::Bytes)?;
    string::from_str(&mut vm.rt, &text)
}
fn loader_code(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    if let Some(method) = inherited_loader_method(
        rt,
        this,
        &SOURCE_LOADER_TYPE,
        SOURCE_METHODS,
        "get_code",
        &[],
    )? {
        return object_call::call(rt, method, &[name], Value::NONE);
    }
    let path = loader_filename(rt, this, name)?;
    let path = text(path).unwrap_or_default();
    let module_name = get_attr(rt, this, "name").ok().and_then(text);
    rt.clear_exception();
    let filename = module_code_filename(module_name.as_deref(), Path::new(&path));
    // SAFETY: native methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let options = source::compile_options(vm);
    let code = source::compile_module(
        vm,
        Path::new(&path),
        &filename,
        module_name.as_deref(),
        &options,
    )?;
    Ok(code.value(&vm.rt))
}
fn loader_is_package(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    if let Some(method) = inherited_loader_method(
        rt,
        this,
        &SOURCE_LOADER_TYPE,
        SOURCE_METHODS,
        "is_package",
        &[],
    )? {
        return object_call::call(rt, method, &[name], Value::NONE);
    }
    let path = loader_filename(rt, this, name)?;
    let path = text(path).unwrap_or_default();
    if name.is_none() {
        let key = intern::intern_static(rt, "rpartition")?;
        return attribute::getattr(rt, name, key);
    }
    let is_init = Path::new(&path)
        .file_stem()
        .is_some_and(|s| s == "__init__");
    let name = text(name).unwrap_or_default();
    Ok(Value::from_bool(
        is_init && name.rsplit('.').next() != Some("__init__"),
    ))
}
const fn loader_create_module(_rt: &mut Rt, _this: Value, _spec: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}
fn loader_exec_module(rt: &mut Rt, this: Value, module: Value) -> PyResult<Value> {
    if let Some(method) = inherited_loader_method(
        rt,
        this,
        &SOURCE_LOADER_TYPE,
        SOURCE_METHODS,
        "exec_module",
        &["get_code"],
    )? {
        return object_call::call(rt, method, &[module], Value::NONE);
    }
    let key = rt.name(Name::DunderName);
    let name = attribute::getattr(rt, module, key)?;
    loader_check(rt, this, name)?;
    let path = get_attr(rt, this, "path")?;
    let path = text(path).unwrap_or_default();
    // SAFETY: native methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if let Some(port) = port::port_for(vm, module, name, Path::new(&path)) {
        port::exec(vm, port, module, Path::new(&path))?;
        return Ok(Value::NONE);
    }
    execute_source(vm, module, Path::new(&path))?;
    install_stdlib_listing(vm, module, Path::new(&path))?;
    point_sysconfig_at_x2_headers(vm, module, Path::new(&path))?;
    Ok(Value::NONE)
}

/// After the pinned stdlib's `sysconfig/__init__.py` executes, makes every install scheme's
/// `include` and `platinclude` that name the base installation's headers
/// (`{installed_base}/include/python3.15`, the oracle's CPython headers) name x2's instead:
/// the template becomes `{INCLUDEPY}`, the configuration value x2's `_sysconfigdata`
/// reports (`capi/include`). Build backends (meson-python, setuptools) put both
/// `get_paths()['include']` and `INCLUDEPY` on the include path. User schemes keep theirs.
/// `_expand_vars` is wrapped so a caller naming its own bases (a venv layout) gets the
/// original templates expanded under them ([`sysconfig_expand_vars`]).
fn point_sysconfig_at_x2_headers(vm: &mut VmThread, module: Value, path: &Path) -> PyResult<()> {
    let sysconfig = default_stdlib_path().join("sysconfig");
    if path.file_name().is_none_or(|name| name != "__init__.py")
        || path.parent() != Some(sysconfig.as_path())
    {
        return Ok(());
    }
    let schemes = get_attr(&mut vm.rt, module, "_INSTALL_SCHEMES")?;
    let Some(schemes) = Gc::<Dict>::exact(schemes) else {
        return Ok(());
    };
    let template = string::from_str(&mut vm.rt, "{INCLUDEPY}")?;
    // The replaced templates, per scheme name, for callers that name their own bases.
    let originals = dict::new(&mut vm.rt)?;
    let originals_dict = Gc::<Dict>::exact(originals).expect("a new dict");
    let mut cursor = 0;
    while let Some((name, scheme)) = dict::next_item(schemes, &mut cursor) {
        let Some(scheme) = Gc::<Dict>::exact(scheme) else {
            continue;
        };
        for key in ["include", "platinclude"] {
            let key = intern::intern_static(&mut vm.rt, key)?;
            let Some(original) = dict::lookup(&mut vm.rt, scheme, key)? else {
                continue;
            };
            if !text(original).is_some_and(|value| value.starts_with("{installed_")) {
                continue;
            }
            let replaced = if let Some(replaced) = dict::lookup(&mut vm.rt, originals_dict, name)? {
                replaced
            } else {
                let replaced = dict::new(&mut vm.rt)?;
                dict::setitem(&mut vm.rt, originals_dict, name, replaced)?;
                replaced
            };
            let replaced = Gc::<Dict>::exact(replaced).expect("a dict of templates");
            dict::setitem(&mut vm.rt, replaced, key, original)?;
            dict::setitem(&mut vm.rt, scheme, key, template)?;
        }
    }
    let expand = get_attr(&mut vm.rt, module, "_expand_vars")?;
    let state = tuple::from_slice(&mut vm.rt, &[module, expand, originals])?;
    let wrapper = objects::descr::new_native_function(&mut vm.rt, &SYSCONFIG_EXPAND_VARS, state)?;
    let key = intern::intern_static(&mut vm.rt, "_expand_vars")?;
    attribute::setattr(&mut vm.rt, module, key, wrapper)
}

static SYSCONFIG_EXPAND_VARS: MethodDef = MethodDef::method(
    "_expand_vars",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: sysconfig_expand_vars,
    },
);

/// `sysconfig._expand_vars(scheme, vars)` around the stdlib's: a caller whose `vars` names
/// the installation bases (`venv`'s schemes, `sysconfig.get_path(..., vars=...)`) gets
/// CPython's `include`/`platinclude` under those bases instead of x2's headers. `state` is
/// `(sysconfig, the stdlib's _expand_vars, {scheme: {key: original template}})`.
fn sysconfig_expand_vars(rt: &mut Rt, state: Value, args: &[Value]) -> PyResult<Value> {
    let state = Gc::<tuple::Tuple>::exact(state).expect("the wrapper's state");
    let (module, expand, originals) = (
        tuple::item(state, 0),
        tuple::item(state, 1),
        tuple::item(state, 2),
    );
    let (scheme, vars) = (args[0], args[1]);
    let result = object_call::call(rt, expand, &[scheme, vars], Value::NONE)?;
    let (Some(vars), Some(output), Some(originals)) = (
        Gc::<Dict>::exact(vars),
        Gc::<Dict>::exact(result),
        Gc::<Dict>::exact(originals),
    ) else {
        return Ok(result);
    };
    let mut names_base = false;
    for base in ["base", "platbase", "installed_base", "installed_platbase"] {
        let key = intern::intern_static(rt, base)?;
        names_base |= dict::lookup(rt, vars, key)?.is_some();
    }
    // The stdlib's `_expand_vars` added the configuration to `vars` already, but a caller's
    // bases stay as given.
    let Some(templates) = dict::lookup(rt, originals, scheme)?.and_then(Gc::<Dict>::exact) else {
        return Ok(result);
    };
    if !names_base {
        return Ok(result);
    }
    let substitute = get_attr(rt, module, "_subst_vars")?;
    let os = get_attr(rt, module, "os")?;
    let path = get_attr(rt, os, "path")?;
    let expanduser = get_attr(rt, path, "expanduser")?;
    let normpath = get_attr(rt, path, "normpath")?;
    let mut cursor = 0;
    while let Some((key, template)) = dict::next_item(templates, &mut cursor) {
        let value = object_call::call(rt, expanduser, &[template], Value::NONE)?;
        let vars_value = vars.value(rt);
        let value = object_call::call(rt, substitute, &[value, vars_value], Value::NONE)?;
        let value = object_call::call(rt, normpath, &[value], Value::NONE)?;
        dict::setitem(rt, output, key, value)?;
    }
    Ok(result)
}

/// After the pinned stdlib's `dis.py` executes, lets `_x2` install its view of x2 code
/// (ADR 0094).
fn install_stdlib_listing(vm: &mut VmThread, module: Value, path: &Path) -> PyResult<()> {
    if path.file_name().is_none_or(|name| name != "dis.py")
        || path.parent() != Some(default_stdlib_path())
    {
        return Ok(());
    }
    let x2 = find_and_load(vm, "_x2")?;
    let install = get_attr(&mut vm.rt, x2, "_install_dis")?;
    call::call_value(vm, install, &[module], Value::NONE)?;
    Ok(())
}
/// `FileLoader.get_data(path)` of the source and extension loaders: CPython opens
/// `str(path)` (`_io.open_code`), so a `pathlib.Path` works.
fn loader_get_data(rt: &mut Rt, _this: Value, path: Value) -> PyResult<Value> {
    let path = repr::to_str(rt, path)?;
    let path = text(path).unwrap_or_default();
    let raw = std::fs::read(&path).map_err(|error| os_error(rt, error, Path::new(&path)))?;
    objects::bytes::from_bytes(rt, &raw)
}
/// `FileLoader.get_resource_reader(name)`: `importlib.readers.FileReader(self)`.
fn loader_resource_reader(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    loader_check(rt, this, name)?;
    resource_reader(rt, "FileReader", this)
}
/// `NamespaceLoader.get_resource_reader(module)`: `importlib.readers.NamespaceReader(self._path)`.
fn namespace_resource_reader(rt: &mut Rt, this: Value, _module: Value) -> PyResult<Value> {
    let path = get_attr(rt, this, "_path")?;
    resource_reader(rt, "NamespaceReader", path)
}
/// `importlib.readers.<class_name>(argument)`.
fn resource_reader(rt: &mut Rt, class_name: &'static str, argument: Value) -> PyResult<Value> {
    // SAFETY: loader methods run in the interpreter whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let readers = find_and_load(vm, "importlib.readers")?;
    let class = get_attr(&mut vm.rt, readers, class_name)?;
    object_call::call(&mut vm.rt, class, &[argument], Value::NONE)
}
const fn namespace_is_package(_rt: &mut Rt, _this: Value, _name: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}
const fn namespace_source(rt: &mut Rt, _this: Value, _name: Value) -> PyResult<Value> {
    Ok(rt.shared().consts.empty_str)
}
fn namespace_code(rt: &mut Rt, _this: Value, name: Value) -> PyResult<Value> {
    let _ = name;
    let filename = "<string>";
    // SAFETY: native methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let unit = source::compile(vm, b"", filename, &compiler::Options::default())?;
    Ok(vm.load_code(&unit)?.value(&vm.rt))
}
const fn namespace_exec_module(_rt: &mut Rt, _this: Value, _module: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

#[cfg(test)]
mod adjuster_tests {
    use super::adjuster;

    #[test]
    fn tags_copies_and_venv_have_adjusters_and_lookalikes_do_not() {
        for name in [
            "packaging.tags",
            "pip._vendor.packaging.tags",
            "setuptools._vendor.packaging.tags",
        ] {
            assert_eq!(adjuster(name), Some("_x2_tags"), "{name}");
        }
        assert_eq!(adjuster("venv"), Some("_x2_venv"));
        for name in [
            "packaging",
            "tags",
            "packaging.tags.extra",
            "mypackaging.tags",
            "pip._vendor.packaging",
            "packaging_tags",
            "venv.scripts",
            "virtualenv",
        ] {
            assert_eq!(adjuster(name), None, "{name}");
        }
    }
}

#[cfg(test)]
mod stdlib_path_tests {
    use super::{Stdlib, resolve_stdlib};
    use crate::program::Install;
    use std::path::{Path, PathBuf};

    const PIN: &str = "/pin/lib/python3.15";

    fn install(digest: &str) -> Install {
        Install {
            prefix: PathBuf::from("/opt/x2"),
            bootstrap_digest: digest.to_owned(),
        }
    }

    fn stdlib(path: &str, frozen_bootstrap: bool) -> Stdlib {
        Stdlib {
            path: PathBuf::from(path),
            frozen_bootstrap,
        }
    }

    #[test]
    fn runtime_override_takes_precedence_and_keeps_the_blob_only_for_the_pin() {
        let pin = Path::new(PIN);
        let owned = install("feed");
        for installed in [None, Some(&owned)] {
            assert_eq!(
                resolve_stdlib(Some("relocated/stdlib".into()), installed, pin, "feed"),
                stdlib("relocated/stdlib", false)
            );
            assert_eq!(
                resolve_stdlib(Some(PIN.into()), installed, pin, "feed"),
                stdlib(PIN, true)
            );
        }
        assert_eq!(
            resolve_stdlib(Some("".into()), None, pin, "feed"),
            stdlib("", false)
        );
    }

    #[test]
    fn an_installation_supplies_its_copy_and_its_landmark_decides_the_blob() {
        let pin = Path::new(PIN);
        assert_eq!(
            resolve_stdlib(None, Some(&install("feed")), pin, "feed"),
            stdlib("/opt/x2/lib/python3.15", true)
        );
        assert_eq!(
            resolve_stdlib(None, Some(&install("beef")), pin, "feed"),
            stdlib("/opt/x2/lib/python3.15", false)
        );
    }

    #[test]
    fn a_build_tree_binary_uses_the_pin() {
        assert_eq!(
            resolve_stdlib(None, None, Path::new(PIN), "feed"),
            stdlib(PIN, true)
        );
    }
}

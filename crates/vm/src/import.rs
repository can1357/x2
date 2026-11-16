//! Native imports: module caching, meta/path finder protocols, source packages and PEP 263.
//!
//! The default `FileFinder` loads source files; custom meta/path finders can supply any
//! loader, including zip loaders. Path hooks and importer-cache entries are authoritative.
//! Directory candidates are statted directly, so `FileFinder` has no stale directory cache;
//! `PathFinder` invalidation visits custom entry finders and refreshes namespace paths.
use crate::modules::text;
use crate::native::{NativeInit, NativeModule, NativePhase};
use crate::{StateKey, TypeKey, VmThread, call, function, module, modules, source};
use abi::Value;
use objects::dict::{self, Dict};
use objects::instance::{self, Instance};
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, InstanceLayout, MethodDef, Name, NativeFn, PyResult, Raised, Rt, Type,
    TypeFlags, attribute, attrs, call as object_call, container, intern, list, number, repr,
    string, tuple, typeops,
};
use std::fmt::Write;
use std::path::{Path, PathBuf};

/// Resolves the startup stdlib directory: `X2_STDLIB` overrides the build-time oracle pin.
pub fn default_stdlib_path() -> PathBuf {
    resolve_stdlib_path(std::env::var_os("X2_STDLIB"))
}

fn resolve_stdlib_path(override_path: Option<std::ffi::OsString>) -> PathBuf {
    override_path.map_or_else(|| PathBuf::from(env!("X2_BUILD_STDLIB")), PathBuf::from)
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

/// Returns the sorted native init-table names, including the two eager core modules.
pub fn native_module_names(vm: &VmThread) -> Vec<&'static str> {
    let mut names: Vec<_> = vm
        .native_initializer_names()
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
    let mut values = [
        Value::UNBOUND,
        Value::NONE,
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
    let package = if level > 0 {
        Some(resolve_package(vm, globals)?)
    } else {
        None
    };
    let absolute = if let Some(package) = &package {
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
        if name.is_empty() {
            base.to_owned()
        } else {
            format!("{base}.{name}")
        }
    } else {
        if name.is_empty() {
            return Err(vm.rt.raise(Exc::ValueError, "Empty module name"));
        }
        name.clone()
    };
    let absolute_name = if level == 0 {
        requested_name
    } else {
        string::from_str(&mut vm.rt, &absolute)?
    };
    let result = find_and_load_named(vm, &absolute, absolute_name)?;
    if number::truthy(&mut vm.rt, fromlist)? {
        let path_key = vm.rt.name(Name::Path);
        if attribute::getattr_opt(&mut vm.rt, result, path_key)?.is_some() {
            handle_fromlist(vm, result, fromlist, FromList::Explicit)?;
        }
        return Ok(result);
    }
    if level == 0 {
        return if absolute.contains('.') {
            find_and_load(vm, absolute.split('.').next().expect("nonempty name"))
        } else {
            Ok(result)
        };
    }
    if name.is_empty() || !name.contains('.') {
        return Ok(result);
    }
    let head = name.split('.').next().expect("nonempty name");
    let prefix_len = absolute.len() - name.len();
    find_and_load(vm, &format!("{}{head}", &absolute[..prefix_len]))
}

fn resolve_package(vm: &mut VmThread, globals: Value) -> PyResult<String> {
    let Some(globals) = Gc::<Dict>::downcast(globals) else {
        return Err(vm.rt.raise(Exc::TypeError, "globals must be a dict"));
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

fn find_and_load_named(vm: &mut VmThread, name: &str, name_value: Value) -> PyResult<Value> {
    let original = original_modules(vm)?;
    if let Some(value) =
        dict::lookup(&mut vm.rt, original, name_value)?.filter(|value| !value.is_none())
    {
        return Ok(value);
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
        return Ok(value);
    }
    let (parent, path, leaf) = if let Some((parent_name, leaf)) = name.rsplit_once('.') {
        let parent = find_and_load(vm, parent_name)?;
        let active = module_table(vm)?;
        if let Some(value) = module_lookup(vm, active, name_value)?.filter(|value| !value.is_none())
        {
            return Ok(value);
        }
        let key = vm.rt.name(Name::Path);
        let Some(path) = attribute::getattr_opt(&mut vm.rt, parent, key)? else {
            return Err(import_error(
                vm,
                Exc::ModuleNotFoundError,
                format!("No module named '{name}'; '{parent_name}' is not a package"),
                name,
                None,
            ));
        };
        (Some(parent), path, leaf)
    } else {
        (None, Value::NONE, name)
    };
    let spec = find_spec(vm, name_value, path, Value::NONE)?;
    if spec.is_none() {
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
    Ok(result)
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
    let native_loader = unshadowed_native(vm, loader, &SOURCE_LOADER_TYPE, "exec_module")?
        || unshadowed_native(vm, loader, &NAMESPACE_LOADER_TYPE, "exec_module")?
        || Some(loader)
            == vm
                .registered_type(&BUILTIN_IMPORTER_TYPE)
                .map(|ty| ty.value(&vm.rt));
    if !loader.is_none()
        && !native_loader
        && optional_attr(&mut vm.rt, loader, "exec_module")?.is_none()
    {
        return load_legacy(vm, spec, loader);
    }
    let mut value = Value::NONE;
    if !loader.is_none() {
        if unshadowed_native(vm, loader, &SOURCE_LOADER_TYPE, "create_module")? {
            // The exact source loader's create_module always requests default allocation.
        } else if Some(loader)
            == vm
                .registered_type(&BUILTIN_IMPORTER_TYPE)
                .map(|ty| ty.value(&vm.rt))
        {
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
        } else if unshadowed_native(vm, loader, &SOURCE_LOADER_TYPE, "exec_module")? {
            loader_exec_module(&mut vm.rt, loader, value)
        } else if unshadowed_native(vm, loader, &NAMESPACE_LOADER_TYPE, "exec_module")? {
            Ok(Value::NONE)
        } else if Some(loader)
            == vm
                .registered_type(&BUILTIN_IMPORTER_TYPE)
                .map(|ty| ty.value(&vm.rt))
        {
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

fn load_legacy(vm: &mut VmThread, spec: Value, loader: Value) -> PyResult<Value> {
    let name = get_attr(&mut vm.rt, spec, "name")?;
    let label = optional_attr(&mut vm.rt, loader, "__qualname__")?
        .unwrap_or_else(|| vm.rt.type_of(loader).qualname.get());
    let label = repr::to_str(&mut vm.rt, label)?;
    let category = vm.rt.ty(BuiltinType::ImportWarning).value(&vm.rt);
    vm.warn(
        category,
        &format!(
            "{}.exec_module() not found; falling back to load_module()",
            text(label).expect("str")
        ),
        1,
    )?;
    let load = get_attr(&mut vm.rt, loader, "load_module")?;
    if object_call::call(&mut vm.rt, load, &[name], Value::NONE).is_err() {
        let pending = vm.rt.take_exception();
        let table = module_table(vm)?;
        if module_lookup(vm, table, name)?.is_some() {
            let module = module_pop(vm, table, name)?;
            let table = module_table(vm)?;
            container::setitem(&mut vm.rt, table, name, module)?;
        }
        return Err(vm.rt.raise_value(pending));
    }
    let table = module_table(vm)?;
    let module = module_pop(vm, table, name)?;
    let table = module_table(vm)?;
    container::setitem(&mut vm.rt, table, name, module)?;
    initialize_import_attr(
        &mut vm.rt,
        module,
        "__loader__",
        loader,
        AttributeInit::Missing,
    )?;
    if optional_attr(&mut vm.rt, module, "__package__")?.is_none_or(Value::is_none) {
        let result: PyResult<()> = (|| {
            let module_name = get_attr(&mut vm.rt, module, "__name__")?;
            set_attr(&mut vm.rt, module, "__package__", module_name)?;
            if optional_attr(&mut vm.rt, module, "__path__")?.is_none() {
                let parent = name_parent(&mut vm.rt, name)?;
                set_attr(&mut vm.rt, module, "__package__", parent)?;
            }
            Ok(())
        })();
        if result.is_err() && !vm.rt.catch(Exc::AttributeError) {
            return Err(vm.rt.raised());
        }
    }
    initialize_import_attr(&mut vm.rt, module, "__spec__", spec, AttributeInit::Missing)?;
    Ok(module)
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
        let cached = get_attr(&mut vm.rt, spec, "cached")?;
        if !cached.is_none() {
            initialize_import_attr(
                &mut vm.rt,
                object,
                "__cached__",
                cached,
                AttributeInit::Missing,
            )?;
        }
    }
    Ok(())
}

fn optional_attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr_opt(rt, object, key)
}

fn unshadowed_native(
    vm: &mut VmThread,
    value: Value,
    key: &'static TypeKey,
    name: &'static str,
) -> PyResult<bool> {
    if !vm.is_registered_exact(value, key) {
        return Ok(false);
    }
    let name = intern::intern_static(&mut vm.rt, name)?;
    Ok(attrs::existing_dict(&vm.rt, value).is_none_or(|namespace| {
        dict::get_str(namespace, Gc::<Str>::downcast(name).expect("name")).is_none()
    }))
}

static PATH_FINDER_TYPE: TypeKey = TypeKey::new("PathFinder");
static FILE_FINDER_TYPE: TypeKey = TypeKey::new("FileFinder");
static PRISTINE_PATH_HOOK: StateKey = StateKey::new("import.pristine_path_hook");
static IMPORT_HOOKS_INSTALLED: StateKey = StateKey::new("import.hooks_installed");
static NAMESPACE_EPOCH: StateKey = StateKey::new("import.namespace_epoch");

/// Installs the native meta/path finders after sys and the native init table exist.
///
/// `PathFinder` honors `path_hooks` and `path_importer_cache`, including custom path-entry
/// finders (for example zipimport). Its default `FileFinder` recognizes Python source, not
/// host CPython extension binaries or pyc files. Source loader methods support inspect,
/// linecache and `pkgutil.get_data` without delegating execution to host Python.
pub fn install_sys_import_hooks(vm: &mut VmThread) -> PyResult<()> {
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
    let details = tuple::from_slice(&mut vm.rt, &[source, suffixes])?;
    let hook = path_hook_with_details(&mut vm.rt, file, &[details])?;
    let meta = list::from_slice(&mut vm.rt, &[builtin, path])?;
    let hooks = list::from_slice(&mut vm.rt, &[hook])?;
    set_attr(&mut vm.rt, sys, "meta_path", meta)?;
    set_attr(&mut vm.rt, sys, "path_hooks", hooks)?;
    if optional_attr(&mut vm.rt, sys, "path_importer_cache")?.is_none() {
        let cache = dict::new(&mut vm.rt)?;
        set_attr(&mut vm.rt, sys, "path_importer_cache", cache)?;
    }
    vm.set_state(&PRISTINE_PATH_HOOK, hook);
    vm.set_state(&NAMESPACE_EPOCH, Value::int(0).expect("zero"));
    vm.set_state(&IMPORT_HOOKS_INSTALLED, Value::TRUE);
    Ok(())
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
    if let Some(entries) = Gc::<list::List>::exact(meta) {
        let builtin = vm
            .registered_type(&BUILTIN_IMPORTER_TYPE)
            .map(|ty| ty.value(&vm.rt));
        let path_finder = vm
            .registered_type(&PATH_FINDER_TYPE)
            .map(|ty| ty.value(&vm.rt));
        if list::len(entries) == 2
            && list::item_at(entries, 0) == builtin
            && list::item_at(entries, 1) == path_finder
        {
            if let Some(spec) = builtin_spec(vm, name)? {
                return Ok(spec);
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
        let Some(find) = optional_attr(&mut vm.rt, finder, "find_spec")? else {
            continue;
        };
        let spec = object_call::call(&mut vm.rt, find, &[name, path, target], Value::NONE)?;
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
    let origin = intern::intern_static(&mut vm.rt, "built-in")?;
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
    let spec = path_get_spec(vm, fullname, path, target)?;
    if spec.is_none() {
        return Ok(Value::NONE);
    }
    let loader = get_attr(&mut vm.rt, spec, "loader")?;
    if !loader.is_none() {
        return Ok(spec);
    }
    let portions = get_attr(&mut vm.rt, spec, "submodule_search_locations")?;
    if !number::truthy(&mut vm.rt, portions)? {
        return Ok(Value::NONE);
    }
    let locations = new_namespace_path(vm, fullname, portions)?;
    set_attr(&mut vm.rt, spec, "submodule_search_locations", locations)?;
    set_attr(&mut vm.rt, spec, "origin", Value::NONE)?;
    Ok(spec)
}

fn path_get_spec(
    vm: &mut VmThread,
    fullname: Value,
    path: Value,
    target: Value,
) -> PyResult<Value> {
    let portions = list::from_slice(&mut vm.rt, &[])?;
    let output = Gc::<list::List>::downcast(portions).expect("list");
    let iterator = container::iter(&mut vm.rt, path)?;
    while let Some(entry) = container::next(&mut vm.rt, iterator)? {
        if Gc::<Str>::downcast(entry).is_none() {
            continue;
        }
        let finder = path_importer(vm, entry)?;
        if finder.is_none() {
            continue;
        }
        let spec = if unshadowed_native(vm, finder, &FILE_FINDER_TYPE, "find_spec")? {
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
            return Ok(spec);
        }
        let locations = get_attr(&mut vm.rt, spec, "submodule_search_locations")?;
        if locations.is_none() {
            return Err(vm.rt.raise(Exc::ImportError, "spec missing loader"));
        }
        let locations = container::iter(&mut vm.rt, locations)?;
        while let Some(location) = container::next(&mut vm.rt, locations)? {
            list::append(&mut vm.rt, output, location)?;
        }
    }
    let spec = new_spec(vm, fullname, Value::NONE, Value::NONE, portions)?;
    clear_initializing(&mut vm.rt, spec)?;
    Ok(spec)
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
    let finder = if let Some(hooks) = Gc::<list::List>::exact(hooks)
        && list::len(hooks) == 1
        && list::item_at(hooks, 0) == Some(default_hook)
    {
        let name = text(key).expect("path string");
        if Path::new(&name).is_dir() {
            new_file_finder(vm, key)?
        } else {
            Value::NONE
        }
    } else {
        search_path_hooks(vm, hooks, key)?
    };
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
];

fn path_finder_find(rt: &mut Rt, _this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let [name, path, target] = finder_args(
        rt,
        args,
        kw,
        &["fullname", "path", "target"],
        "PathFinder.find_spec",
    )?;
    // SAFETY: finder methods receive their interpreter's runtime.
    path_find_spec(unsafe { VmThread::from_rt(rt) }, name, path, target)
}
fn path_finder_get(rt: &mut Rt, _this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let [name, path, target] = finder_args(
        rt,
        args,
        kw,
        &["fullname", "path", "target"],
        "PathFinder._get_spec",
    )?;
    // SAFETY: finder methods receive their interpreter's runtime.
    path_get_spec(unsafe { VmThread::from_rt(rt) }, name, path, target)
}
fn path_finder_importer(rt: &mut Rt, _this: Value, path: Value) -> PyResult<Value> {
    // SAFETY: finder methods receive their interpreter's runtime.
    path_importer(unsafe { VmThread::from_rt(rt) }, path)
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
    MethodDef::method("find_spec", NativeFn::Keywords(file_finder_find)),
    MethodDef::method(
        "invalidate_caches",
        NativeFn::NoArgs(file_finder_invalidate),
    ),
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
        values[0] = class;
        values[1..].copy_from_slice(details);
        tuple::from_slice(rt, values)
    })?;
    objects::descr::new_native_function(rt, &FILE_PATH_HOOK, capture)
}
fn file_finder_path_hook(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    path_hook_with_details(rt, class, args)
}
fn file_path_hook(rt: &mut Rt, capture: Value, path: Value) -> PyResult<Value> {
    let path_text = text(path).ok_or_else(|| rt.raise(Exc::TypeError, "path must be a string"))?;
    if !Path::new(&path_text).is_dir() {
        let _ = rt.raise(Exc::ImportError, "only directories are supported");
        let exception = rt.take_exception();
        set_attr(rt, exception, "path", path)?;
        return Err(rt.raise_value(exception));
    }
    let capture = Gc::<tuple::Tuple>::downcast(capture).expect("hook capture");
    let class = tuple::item(capture, 0);
    crate::scratch::rooted(rt, tuple::len(capture), |rt, args| {
        args[0] = path;
        for (index, value) in args.iter_mut().enumerate().skip(1) {
            *value = tuple::item(capture, index);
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
            current.join(path_text)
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

fn new_file_finder(vm: &mut VmThread, path: Value) -> PyResult<Value> {
    let ty = vm
        .registered_type(&FILE_FINDER_TYPE)
        .expect("installed file finder");
    let object = instance::new(&mut vm.rt, ty)?;
    let source = vm
        .registered_type(&SOURCE_LOADER_TYPE)
        .expect("source loader")
        .value(&vm.rt);
    let suffix = intern::intern_static(&mut vm.rt, ".py")?;
    let suffixes = tuple::from_slice(&mut vm.rt, &[suffix])?;
    let details = tuple::from_slice(&mut vm.rt, &[source, suffixes])?;
    file_finder_init(&mut vm.rt, object, &[path, details])?;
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
fn file_find_spec(
    vm: &mut VmThread,
    finder: Value,
    fullname: Value,
    _target: Value,
) -> PyResult<Value> {
    let name = text(fullname)
        .ok_or_else(|| vm.rt.raise(Exc::TypeError, "module name must be a string"))?;
    let leaf = name.rsplit('.').next().expect("module leaf");
    let path = get_attr(&mut vm.rt, finder, "path")?;
    let base = PathBuf::from(text(path).ok_or_else(|| {
        vm.rt.raise(
            Exc::TypeError,
            format_args!(
                "expected str, bytes or os.PathLike object, not {}",
                vm.rt.type_name(path)
            ),
        )
    })?);
    let directory = base.join(leaf);
    let is_directory = !leaf.is_empty() && directory.is_dir();
    for package in [true, false] {
        if package && !is_directory {
            continue;
        }
        let loaders = get_attr(&mut vm.rt, finder, "_loaders")?;
        let mut index = 0;
        while index < container::len(&mut vm.rt, loaders)? {
            let key = objects::int::from_i64(&mut vm.rt, index as i64)?;
            let pair = container::getitem(&mut vm.rt, loaders, key)?;
            let (suffix, class) = import_pair(&mut vm.rt, pair)?;
            let suffix = text(suffix)
                .ok_or_else(|| vm.rt.raise(Exc::TypeError, "file suffix must be a string"))?;
            let file = if package {
                directory.join(format!("__init__{suffix}"))
            } else {
                base.join(format!("{leaf}{suffix}"))
            };
            index += 1;
            if !file.is_file() {
                continue;
            }
            let file = string::from_str(&mut vm.rt, &file.to_string_lossy())?;
            let loader = if Some(class)
                == vm
                    .registered_type(&SOURCE_LOADER_TYPE)
                    .map(|ty| ty.value(&vm.rt))
            {
                new_loader(vm, fullname, file, LoaderKind::Source)?
            } else {
                object_call::call(&mut vm.rt, class, &[fullname, file], Value::NONE)?
            };
            let locations = if package {
                let location = string::from_str(&mut vm.rt, &directory.to_string_lossy())?;
                list::from_slice(&mut vm.rt, &[location])?
            } else {
                Value::NONE
            };
            let spec = new_spec(vm, fullname, loader, file, locations)?;
            clear_initializing(&mut vm.rt, spec)?;
            return Ok(spec);
        }
    }
    if is_directory {
        let directory = string::from_str(&mut vm.rt, &directory.to_string_lossy())?;
        let locations = list::from_slice(&mut vm.rt, &[directory])?;
        let spec = new_spec(vm, fullname, Value::NONE, Value::NONE, locations)?;
        clear_initializing(&mut vm.rt, spec)?;
        return Ok(spec);
    }
    Ok(Value::NONE)
}
fn file_finder_invalidate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // This finder stats candidates directly rather than retaining a directory listing.
    set_attr(rt, this, "_path_mtime", Value::int(-1).expect("minus one"))?;
    Ok(Value::NONE)
}
fn file_finder_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let path = get_attr(rt, this, "path")?;
    let path = repr::repr(rt, path)?;
    string::from_str(rt, &format!("FileFinder({})", text(path).expect("repr")))
}
fn file_finder_iter_modules(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let prefix = args.first().copied().unwrap_or(rt.consts.empty_str);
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
                if !filename.contains('.') && file.join("__init__.py").is_file() {
                    found.insert(filename, true);
                }
            } else if let Some(name) = filename.strip_suffix(".py")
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

fn pop_pending_child(rt: &mut Rt, children: Value) -> PyResult<()> {
    let pop = get_attr(rt, children, "pop")?;
    object_call::call(rt, pop, &[], Value::NONE).map(drop)
}

fn execute_source(vm: &mut VmThread, object: Value, path: &Path) -> PyResult<()> {
    let raw = std::fs::read(path).map_err(|error| os_error(&mut vm.rt, error, path))?;
    let filename = path.to_string_lossy();
    let unit = source::compile(vm, &raw, &filename, &compiler::Options::default())?;
    let code = vm.load_code(&unit)?;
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

fn os_error(rt: &mut Rt, error: std::io::Error, filename: &Path) -> Raised {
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
        set_attr(&mut vm.rt, exception, "path", path.unwrap_or(Value::NONE))?;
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
        let Some(item_text) = text(item) else {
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
        if item_text == "*" {
            if matches!(context, FromList::Explicit) {
                let all_key = vm.rt.name(Name::All);
                if let Some(all) = attribute::getattr_opt(&mut vm.rt, module, all_key)? {
                    handle_fromlist(vm, module, all, FromList::All)?;
                }
            }
        } else if attribute::getattr_opt(&mut vm.rt, module, item)?.is_none() {
            let full = format!("{}.{item_text}", module_name(vm, module)?);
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
    Err(import_error(
        vm,
        Exc::ImportError,
        message,
        &module_name,
        path,
    ))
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
            Err(raised) => return Err(raised),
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
static NAMESPACE_PATH_TYPE: TypeKey = TypeKey::new("_NamespacePath");
static BUILTIN_IMPORTER_TYPE: TypeKey = TypeKey::new("BuiltinImporter");

/// Registers the importer metadata types without requiring sys.modules to exist yet.
pub(crate) fn install_types(vm: &mut VmThread) -> PyResult<()> {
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
        "_NamespacePath",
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
    vm.register_type(key, ty);
    if std::ptr::eq(key, &NAMESPACE_PATH_TYPE) {
        let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
        set_dict(
            &mut vm.rt,
            namespace,
            "_epoch",
            Value::int(0).expect("zero"),
        )?;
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
    let package = vm.rt.consts.empty_str;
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
    {
        Ok(Gc::<Dict>::downcast(snapshot).expect("snapshot"))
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
    if let Some(registry) = dict::lookup(&mut vm.rt, namespace, key)? {
        return Ok(Gc::<Dict>::downcast(registry).expect("native registry"));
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
    if let Some(entry) = vm.native_initializer(name) {
        if entry.phase == NativePhase::Single
            && let Some(original) = native_module(vm, name)?
        {
            return reload_builtin(vm, name, original);
        }
        let value = (entry.init)(vm)?;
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
    let snapshots = if let Some(snapshots) = dict::lookup(&mut vm.rt, namespace, key)? {
        Gc::<Dict>::downcast(snapshots).expect("native snapshots")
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
    let ty = register_metadata_type(
        vm,
        &NAMESPACE_PATH_TYPE,
        "_NamespacePath",
        "_frozen_importlib_external",
        NAMESPACE_PATH_METHODS,
    )?;
    let value = instance::new(&mut vm.rt, ty)?;
    let finder = vm
        .registered_type(&PATH_FINDER_TYPE)
        .expect("installed path finder")
        .value(&vm.rt);
    let callback = get_attr(&mut vm.rt, finder, "_get_spec")?;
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
    let empty = rt.consts.empty_str;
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
        "_NamespacePath.__init__",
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
        &format!("_NamespacePath({})", text(path).unwrap_or_default()),
    )
}
fn namespace_path_append(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let path = get_attr(rt, this, "_path")?;
    let append = get_attr(rt, path, "append")?;
    object_call::call(rt, append, &[item], Value::NONE)
}

fn cached_path(path: &str) -> String {
    let file = Path::new(path);
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    file.parent()
        .unwrap_or_else(|| Path::new(""))
        .join("__pycache__")
        .join(format!("{stem}.cpython-314.pyc"))
        .to_string_lossy()
        .into_owned()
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
        values[0] = path;
        if npos > 1 {
            values[1..].copy_from_slice(&args[1..npos]);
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
            string::from_str(rt, &cached_path(&origin))?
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
    let mut output = format!(
        "{}(name={}, loader={}",
        rt.type_name(this),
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
    let path = loader_filename(rt, this, name)?;
    let path = text(path).unwrap_or_default();
    let raw = std::fs::read(&path).map_err(|error| os_error(rt, error, Path::new(&path)))?;
    // SAFETY: source loader methods execute in their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let text = source::decode(vm, &raw, &path, frontend::lex::SourceKind::Bytes)?;
    string::from_str(&mut vm.rt, &text)
}
fn loader_code(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let path = loader_filename(rt, this, name)?;
    let path = text(path).unwrap_or_default();
    let raw = std::fs::read(&path).map_err(|error| os_error(rt, error, Path::new(&path)))?;
    // SAFETY: native methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let unit = source::compile(vm, &raw, &path, &compiler::Options::default())?;
    Ok(vm.load_code(&unit)?.value(&vm.rt))
}
fn loader_is_package(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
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
    let key = rt.name(Name::DunderName);
    let name = attribute::getattr(rt, module, key)?;
    loader_check(rt, this, name)?;
    let path = get_attr(rt, this, "path")?;
    let path = text(path).unwrap_or_default();
    // SAFETY: native methods receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    execute_source(vm, module, Path::new(&path))?;
    Ok(Value::NONE)
}
fn loader_get_data(rt: &mut Rt, _this: Value, path: Value) -> PyResult<Value> {
    let Some(path) = text(path) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "expected str, bytes or os.PathLike object, not {}",
                rt.type_name(path)
            ),
        ));
    };
    let raw = std::fs::read(&path).map_err(|error| os_error(rt, error, Path::new(&path)))?;
    objects::bytes::from_bytes(rt, &raw)
}
const fn namespace_is_package(_rt: &mut Rt, _this: Value, _name: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}
const fn namespace_source(rt: &mut Rt, _this: Value, _name: Value) -> PyResult<Value> {
    Ok(rt.consts.empty_str)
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
mod stdlib_path_tests {
    use super::resolve_stdlib_path;
    use std::path::PathBuf;

    #[test]
    fn runtime_override_takes_precedence_over_the_pinned_build_directory() {
        assert_eq!(
            resolve_stdlib_path(Some("relocated/stdlib".into())),
            PathBuf::from("relocated/stdlib")
        );
        assert_eq!(resolve_stdlib_path(Some("".into())), PathBuf::new());
        assert_eq!(
            resolve_stdlib_path(None),
            PathBuf::from(env!("X2_BUILD_STDLIB"))
        );
    }
}

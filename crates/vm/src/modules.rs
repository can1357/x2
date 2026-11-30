//! Python-visible module behavior, including PEP 562 and import diagnostics.
use crate::{VmThread, module};
use abi::Value;
use objects::dict;
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Raised, Rt, Type, attribute, attrs, call,
    intern, list, number, repr, string,
};

/// Installs module allocation, initialization, attributes and PEP 562 hooks.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    vm.install_methods(BuiltinType::Module, METHODS)?;
    vm.rt.set_module_getattr_opt(getattr_opt);
    crate::import::install_types(vm)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::getset("__dict__", namespace, readonly_namespace),
    MethodDef::getset("__annotations__", annotations_get, annotations_set),
    MethodDef::getset("__annotate__", annotate_get, annotate_set),
    MethodDef::method("__getattribute__", NativeFn::OneArg(getattribute)),
    MethodDef::method("__dir__", NativeFn::NoArgs(dir)),
    MethodDef::method("__repr__", NativeFn::NoArgs(module_repr)),
];

fn new(rt: &mut Rt, class: Value, _args: &[Value], _kw: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("module class");
    Ok(module::alloc(rt, ty)?.value(rt))
}

fn init(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let nkw = Gc::<objects::tuple::Tuple>::downcast(kw).map_or(0, objects::tuple::len);
    let npos = args.len() - nkw;
    if npos > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("module() takes at most 2 arguments ({npos} given)"),
        ));
    }
    let mut name = args.first().copied().filter(|_| npos > 0);
    let mut doc = args
        .get(1)
        .copied()
        .filter(|_| npos > 1)
        .unwrap_or(Value::NONE);
    if npos == 0
        && !Gc::<objects::tuple::Tuple>::downcast(kw).is_some_and(|keys| {
            (0..nkw).any(|i| text(objects::tuple::item(keys, i)).as_deref() == Some("name"))
        })
    {
        return Err(rt.raise(
            Exc::TypeError,
            "module() missing required argument 'name' (pos 1)",
        ));
    }
    if let Some(keys) = Gc::<objects::tuple::Tuple>::downcast(kw) {
        for i in 0..nkw {
            let key = objects::tuple::item(keys, i);
            let text = text(key).unwrap_or_default();
            match text.as_str() {
                "name" if name.is_none() => name = Some(args[npos + i]),
                "doc" if npos < 2 => doc = args[npos + i],
                "name" | "doc" => {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!(
                            "argument for module() given by name ('{text}') and position ({})",
                            if text == "name" { 1 } else { 2 }
                        ),
                    ));
                }
                _ => {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!("module() got an unexpected keyword argument '{text}'"),
                    ));
                }
            }
        }
    }
    let Some(name) = name else {
        return Err(rt.raise(
            Exc::TypeError,
            "module() missing required argument 'name' (pos 1)",
        ));
    };
    if Gc::<Str>::downcast(name).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "module() argument 'name' must be str, not {}",
                rt.type_name(name)
            ),
        ));
    }
    let ns = module::namespace(Gc::<module::Module>::downcast(this).expect("module receiver"));
    for (key, value) in [
        (Name::DunderName, name),
        (Name::Doc, doc),
        (Name::Package, Value::NONE),
        (Name::Loader, Value::NONE),
        (Name::Spec, Value::NONE),
    ] {
        let key = rt.name(key);
        dict::setitem(rt, ns, key, value)?;
    }
    Ok(Value::NONE)
}

fn namespace(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(module::namespace(Gc::<module::Module>::downcast(this).expect("module receiver")).value(rt))
}

fn annotations_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let namespace =
        module::namespace(Gc::<module::Module>::downcast(this).expect("module receiver"));
    let key = rt.name(Name::Annotations);
    if let Some(value) = dict::lookup(rt, namespace, key)? {
        return Ok(value);
    }
    // A module still executing (`__spec__._initializing`) gets fresh annotations each time:
    // the ones defined later must show once it finishes.
    let spec_key = rt.name(Name::Spec);
    let initializing = match dict::lookup(rt, namespace, spec_key)? {
        Some(spec) if !spec.is_none() => {
            let flag = intern::intern_static(rt, "_initializing")?;
            match attribute::getattr_opt(rt, spec, flag)? {
                Some(flag) => number::truthy(rt, flag)?,
                None => false,
            }
        }
        _ => false,
    };
    let annotate_key = rt.name(Name::Annotate);
    let producer = dict::lookup(rt, namespace, annotate_key)?;
    let value = if let Some(producer) =
        producer.filter(|value| rt.type_of(*value).slot(objects::Slot::Call).is_some())
    {
        let value = call::call(
            rt,
            producer,
            &[Value::int(1).expect("VALUE format")],
            Value::NONE,
        )?;
        if Gc::<dict::Dict>::downcast(value).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__annotate__() must return a dict, not {}",
                    rt.type_name(value)
                ),
            ));
        }
        value
    } else {
        dict::new(rt)?
    };
    if !initializing {
        dict::setitem(rt, namespace, key, value)?;
    }
    Ok(value)
}

fn annotations_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let namespace =
        module::namespace(Gc::<module::Module>::downcast(this).expect("module receiver"));
    let key = rt.name(Name::Annotations);
    if let Some(value) = value {
        // Unlike function annotations, a module's explicit annotation value is unrestricted.
        dict::setitem(rt, namespace, key, value)?;
    } else if dict::delitem(rt, namespace, key).is_err() {
        if rt.catch(Exc::KeyError) {
            return Err(rt.raise(Exc::AttributeError, "__annotations__"));
        }
        return Err(rt.raised());
    }
    remove_annotation_entry(rt, namespace, Name::Annotate)
}

fn annotate_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let namespace =
        module::namespace(Gc::<module::Module>::downcast(this).expect("module receiver"));
    let key = rt.name(Name::Annotate);
    if let Some(value) = dict::lookup(rt, namespace, key)? {
        return Ok(value);
    }
    dict::setitem(rt, namespace, key, Value::NONE)?;
    Ok(Value::NONE)
}

fn annotate_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "cannot delete __annotate__ attribute"));
    };
    if !value.is_none() && rt.type_of(value).slot(objects::Slot::Call).is_none() {
        return Err(rt.raise(Exc::TypeError, "__annotate__ must be callable or None"));
    }
    let namespace =
        module::namespace(Gc::<module::Module>::downcast(this).expect("module receiver"));
    let key = rt.name(Name::Annotate);
    dict::setitem(rt, namespace, key, value)?;
    if !value.is_none() {
        remove_annotation_entry(rt, namespace, Name::Annotations)?;
    }
    Ok(())
}

fn remove_annotation_entry(rt: &mut Rt, namespace: Gc<dict::Dict>, name: Name) -> PyResult<()> {
    let key = rt.name(name);
    match dict::delitem(rt, namespace, key) {
        Err(_) if rt.catch(Exc::KeyError) => Ok(()),
        result => result,
    }
}

fn readonly_namespace(rt: &mut Rt, _this: Value, _value: Option<Value>) -> PyResult<()> {
    Err(rt.raise(Exc::AttributeError, "readonly attribute"))
}

/// A namespace eligible for a plain module-value cache (no type descriptor takes priority).
pub fn cache_namespace(rt: &Rt, value: Value, name: Value) -> Option<Gc<dict::Dict>> {
    if !rt.is_exact(value, BuiltinType::Module) {
        return None;
    }
    let ty = rt.type_of(value);
    let getter = ty.slot(objects::Slot::GetAttribute)?;
    let definition = objects::descr::native_def(getter)?;
    let objects::MethodKind::Method(NativeFn::OneArg(get)) = definition.kind else {
        return None;
    };
    if !std::ptr::fn_addr_eq(
        get,
        getattribute as fn(&mut Rt, Value, Value) -> PyResult<Value>,
    ) {
        return None;
    }
    let key = Gc::<Str>::exact(name)?;
    if objects::mro::lookup(ty, key).is_some() {
        return None;
    }
    let namespace = module::namespace(Gc::<module::Module>::downcast(value).expect("exact module"));
    // A lazy-import placeholder must reach the reifying getattribute (PEP 810).
    if dict::get_str(namespace, key).is_some_and(crate::import::is_lazy) {
        return None;
    }
    Some(namespace)
}

/// A module attribute value; a PEP 810 lazy-import placeholder is reified in `namespace`.
fn resolved(vm: &mut VmThread, value: Value, name: Value, namespace: Value) -> PyResult<Value> {
    if crate::import::is_lazy(value) {
        crate::import::reify(vm, value, name, namespace)
    } else {
        Ok(value)
    }
}

fn getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let module = Gc::<module::Module>::downcast(this).expect("module receiver");
    let ns = module::namespace(module);
    // SAFETY: module methods run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let namespace = ns.value(&vm.rt);
    if let Some(value) = attrs::generic_getattr(&mut vm.rt, this, name)? {
        return resolved(vm, value, name, namespace);
    }
    let (child, recheck) = crate::import::load_lazy_submodule(vm, module, name, false)?;
    if let Some(child) = child {
        return Ok(child);
    }
    // A load may have bound the child and removed its pending entry after the first lookup.
    if recheck {
        let shadowed = !vm.rt.is_exact(this, BuiltinType::Module)
            && Gc::<Str>::downcast(name).is_some_and(|key| {
                objects::mro::lookup(vm.rt.type_of(this), key)
                    .is_some_and(|descriptor| objects::slots::is_descriptor(&vm.rt, descriptor))
            });
        if !shadowed && let Some(value) = dict::lookup(&mut vm.rt, ns, name)? {
            return resolved(vm, value, name, namespace);
        }
    }
    let getattr_name = vm.rt.name(Name::GetAttr);
    let fallback = match dict::get_str(ns, Gc::<Str>::downcast(getattr_name).expect("name")) {
        Some(value) if crate::import::is_lazy(value) => {
            if crate::import::is_resolving(vm, value)? {
                None
            } else {
                Some(crate::import::reify(vm, value, getattr_name, namespace)?)
            }
        }
        other => other,
    };
    let rt = &mut vm.rt;
    if let Some(fallback) = fallback {
        return call::call(rt, fallback, &[name], Value::NONE);
    }
    Err(missing_attribute(rt, this, name)?)
}

/// The `AttributeError` for `name` missing from the module `this` (its `name` and `obj` set),
/// worded as CPython's `module_getattro`: a partially initialized module and a submodule still
/// being imported get the circular-import hints. Also raised by the `__getattr__` of a native
/// library module ([`crate::import::LibraryPort`]) for names that are not its imports.
pub(crate) fn missing_attribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Raised> {
    let module = Gc::<module::Module>::downcast(this).expect("module receiver");
    let ns = module::namespace(module);
    let module_name = dict::get_str(
        ns,
        Gc::<Str>::downcast(rt.name(Name::DunderName)).expect("name"),
    )
    .and_then(text);
    let attr = text(name).unwrap_or_default();
    let message = if let Some(module_name) = module_name {
        let file = dict::get_str(ns, Gc::<Str>::downcast(rt.name(Name::File)).expect("name"))
            .and_then(text);
        if initializing(rt, this)? {
            let location = file.map_or(String::new(), |file| format!(" from '{file}'"));
            format!(
                "partially initialized module '{module_name}'{location} has no attribute '{attr}' (most likely due to a circular import)"
            )
        } else if uninitialized_child(rt, this, name)? {
            format!(
                "cannot access submodule '{attr}' of module '{module_name}' (most likely due to a circular import)"
            )
        } else {
            format!("module '{module_name}' has no attribute '{attr}'")
        }
    } else {
        format!("module has no attribute '{attr}'")
    };
    Ok(attrs::attribute_error(rt, this, name, message))
}

/// `module.name` or `None` on an `AttributeError` (`PyObject_GetOptionalAttr`): CPython's
/// suppressing module lookup, where a
/// lazy-import placeholder that is being resolved reads as missing instead of raising
/// `ImportCycleError` (the from-list check of `from pkg import child` during `pkg.child`'s
/// own lazy resolution).
///
/// Installed as the runtime's `ModuleGetattrOpt` hook: `attribute::getattr_opt` calls it for
/// objects whose type keeps the module type's `__getattribute__`.
fn getattr_opt(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Option<Value>> {
    let Some(module) = Gc::<module::Module>::downcast(obj) else {
        return attribute::getattribute_opt(rt, obj, name);
    };
    // SAFETY: import paths run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ns = module::namespace(module);
    let namespace = ns.value(&vm.rt);
    let found = match attrs::generic_getattr(&mut vm.rt, obj, name) {
        Err(_) if vm.rt.catch(Exc::AttributeError) => None,
        other => other?,
    };
    let found = if let Some(value) = found {
        Some(value)
    } else {
        let (child, recheck) = crate::import::load_lazy_submodule(vm, module, name, true)?;
        if child.is_some() {
            return Ok(child);
        }
        let shadowed = !vm.rt.is_exact(obj, BuiltinType::Module)
            && Gc::<Str>::downcast(name).is_some_and(|key| {
                objects::mro::lookup(vm.rt.type_of(obj), key)
                    .is_some_and(|descriptor| objects::slots::is_descriptor(&vm.rt, descriptor))
            });
        if recheck && !shadowed {
            dict::lookup(&mut vm.rt, ns, name)?
        } else {
            None
        }
    };
    if let Some(value) = found {
        if crate::import::is_lazy(value) {
            // Only direct re-entry means this attribute is unavailable.
            if crate::import::is_resolving(vm, value)? {
                return Ok(None);
            }
            return crate::import::reify(vm, value, name, namespace).map(Some);
        }
        return Ok(Some(value));
    }
    let getattr_name = vm.rt.name(Name::GetAttr);
    let fallback = match dict::get_str(ns, Gc::<Str>::downcast(getattr_name).expect("name")) {
        Some(value) if crate::import::is_lazy(value) => {
            if crate::import::is_resolving(vm, value)? {
                None
            } else {
                Some(crate::import::reify(vm, value, getattr_name, namespace)?)
            }
        }
        other => other,
    };
    let Some(fallback) = fallback else {
        return Ok(None);
    };
    match call::call(&mut vm.rt, fallback, &[name], Value::NONE) {
        Err(_) if vm.rt.catch(Exc::AttributeError) => Ok(None),
        other => other.map(Some),
    }
}

fn uninitialized_child(rt: &mut Rt, this: Value, name: Value) -> PyResult<bool> {
    let module = Gc::<module::Module>::downcast(this).expect("module");
    let key = rt.name(Name::Spec);
    let Some(spec) =
        dict::lookup(rt, module::namespace(module), key)?.filter(|value| !value.is_none())
    else {
        return Ok(false);
    };
    let key = intern::intern_static(rt, "_uninitialized_submodules")?;
    let Some(children) = attribute::getattr_opt(rt, spec, key)? else {
        return Ok(false);
    };
    objects::container::contains(rt, children, name)
}

/// Whether a module's spec reports an import currently in progress.
pub(crate) fn initializing(rt: &mut Rt, value: Value) -> PyResult<bool> {
    let spec_name = rt.name(Name::Spec);
    let spec = if let Some(module) = Gc::<module::Module>::downcast(value) {
        dict::lookup(rt, module::namespace(module), spec_name)?
    } else {
        attribute::getattr_opt(rt, value, spec_name)?
    };
    let Some(spec) = spec.filter(|v| !v.is_none()) else {
        return Ok(false);
    };
    let key = intern::intern_static(rt, "_initializing")?;
    match attribute::getattr_opt(rt, spec, key)? {
        Some(value) => objects::number::truthy(rt, value),
        None => Ok(false),
    }
}

/// `module.__dir__()`: the keys of `self.__dict__` (looked up as an attribute, so a subclass
/// can shadow it), or what its `__dir__` entry returns.
fn dir(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ns = attribute::getattr(rt, this, rt.name(Name::Dict))?;
    let Some(ns) = Gc::<dict::Dict>::downcast(ns) else {
        return Err(rt.raise(Exc::TypeError, "<module>.__dict__ is not a dictionary"));
    };
    if let Some(custom) = dict::lookup(rt, ns, rt.name(Name::Dir))? {
        return call::call(rt, custom, &[], Value::NONE);
    }
    let result = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::downcast(result).expect("list");
    let mut cursor = 0;
    while let Some((name, _)) = dict::next_item(ns, &mut cursor) {
        list::append(rt, output, name)?;
    }
    Ok(result)
}

fn module_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ns = module::namespace(Gc::<module::Module>::downcast(this).expect("module receiver"));
    if let Some(spec) = dict::lookup(rt, ns, rt.name(Name::Spec))?.filter(|value| !value.is_none())
    {
        let key = intern::intern_static(rt, "name")?;
        let name = attribute::getattr(rt, spec, key)?;
        let name = rendered_repr(rt, name)?;
        let key = intern::intern_static(rt, "origin")?;
        let origin = attribute::getattr(rt, spec, key)?;
        let key = intern::intern_static(rt, "loader")?;
        let loader = attribute::getattr(rt, spec, key)?;
        if !origin.is_none() {
            let key = intern::intern_static(rt, "has_location")?;
            let location = attribute::getattr(rt, spec, key)?;
            let output = if objects::number::truthy(rt, location)? {
                format!("<module {name} from {}>", rendered_repr(rt, origin)?)
            } else {
                let origin = repr::to_str(rt, origin)?;
                format!("<module {name} ({})>", text(origin).unwrap_or_default())
            };
            return string::from_str(rt, &output);
        }
        if let Some(path) = crate::import::namespace_locations(rt, loader)? {
            let path = rendered_repr(rt, path)?;
            return string::from_str(rt, &format!("<module {name} (namespace) from {path}>"));
        }
        if !loader.is_none() {
            let loader = rendered_repr(rt, loader)?;
            return string::from_str(rt, &format!("<module {name} ({loader})>"));
        }
        return string::from_str(rt, &format!("<module {name}>"));
    }
    let name = if let Some(name) = dict::lookup(rt, ns, rt.name(Name::DunderName))? {
        rendered_repr(rt, name)?
    } else {
        "'?'".into()
    };
    if let Some(file) = dict::lookup(rt, ns, rt.name(Name::File))? {
        let file = rendered_repr(rt, file)?;
        return string::from_str(rt, &format!("<module {name} from {file}>"));
    }
    if let Some(loader) =
        dict::lookup(rt, ns, rt.name(Name::Loader))?.filter(|value| !value.is_none())
    {
        let loader = rendered_repr(rt, loader)?;
        return string::from_str(rt, &format!("<module {name} ({loader})>"));
    }
    string::from_str(rt, &format!("<module {name}>"))
}

fn rendered_repr(rt: &mut Rt, value: Value) -> PyResult<String> {
    let value = repr::repr(rt, value)?;
    Ok(text(value).expect("repr returns str"))
}

/// Copies a Python string's text for import paths and diagnostics.
pub(crate) fn text(value: Value) -> Option<String> {
    Gc::<Str>::downcast(value).map(|value| value.to_string())
}

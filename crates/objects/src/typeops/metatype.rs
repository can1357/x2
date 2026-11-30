//! The methods and attributes of `type`: `__call__`, `__new__`, `__init__`, `__repr__`,
//! attribute hooks, `mro`, `__subclasses__`, `__dir__`, `__prepare__`, the instance and
//! subclass checks, and the class attributes (`__name__`, `__qualname__`, `__bases__`,
//! `__mro__`, `__module__`, `__doc__`, `__dict__`, `__abstractmethods__`, annotations, …).

use core::hint::cold_path;

use abi::Value;

use crate::call::call;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult};
use crate::layout::{Gc, fields_offset};
use crate::list::{self, List};
use crate::mro;
use crate::names::{Name, Slot};
use crate::number::truthy;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::slots::{self, Change};
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{MethodDef, NativeFn, Type, TypeFlags};
use crate::{attribute, int, intern};

use super::checks::{object_isinstance, recursive_issubclass};
use super::object::{is_builtins, merge_class_dict};
use super::{
    Text, add_subclass, call_type, class, namespace, native_type_doc, remove_subclass,
    sequence_list, type_getattr, type_setattr,
};

/// The namespace of `type`.
pub static TYPE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(class::type_new_method))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(type_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method("__call__", NativeFn::Keywords(type_call))
        .with_doc("Call self as a function."),
    MethodDef::method("__repr__", NativeFn::NoArgs(type_repr)).with_doc("Return repr(self)."),
    MethodDef::method(
        "__getattribute__",
        NativeFn::OneArg(type_getattribute_method),
    )
    .with_doc("Return getattr(self, name)."),
    MethodDef::method(
        "__setattr__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: type_setattr_method,
        },
    )
    .with_doc("Implement setattr(self, name, value)."),
    MethodDef::method("__delattr__", NativeFn::OneArg(type_delattr_method))
        .with_doc("Implement delattr(self, name)."),
    MethodDef::method("mro", NativeFn::NoArgs(type_mro))
        .with_doc("Return a type's method resolution order."),
    MethodDef::method("__subclasses__", NativeFn::NoArgs(type_subclasses))
        .with_doc("Return a list of immediate subclasses."),
    MethodDef::method("__instancecheck__", NativeFn::OneArg(type_instancecheck))
        .with_doc("Check if an object is an instance."),
    MethodDef::method("__subclasscheck__", NativeFn::OneArg(type_subclasscheck))
        .with_doc("Check if a class is a subclass."),
    MethodDef::method("__dir__", NativeFn::NoArgs(type_dir))
        .with_doc("Specialized __dir__ implementation for types."),
    MethodDef::class_method("__prepare__", NativeFn::Keywords(type_prepare))
        .with_doc("Create the namespace for the class statement"),
    MethodDef::getset("__name__", type_get_name, type_set_name),
    MethodDef::getset("__qualname__", type_get_qualname, type_set_qualname),
    MethodDef::getset("__bases__", type_get_bases, type_set_bases),
    MethodDef::getter("__mro__", type_get_mro),
    MethodDef::getset("__module__", type_get_module, type_set_module),
    MethodDef::getset(
        "__abstractmethods__",
        type_get_abstractmethods,
        type_set_abstractmethods,
    ),
    MethodDef::getter("__dict__", type_get_dict),
    MethodDef::getset("__doc__", type_get_doc, type_set_doc),
    MethodDef::getter("__text_signature__", type_get_text_signature),
    MethodDef::getset(
        "__annotations__",
        type_get_annotations,
        type_set_annotations,
    ),
    MethodDef::getset("__annotate__", type_get_annotate, type_set_annotate),
    MethodDef::getset(
        "__type_params__",
        type_get_type_params,
        type_set_type_params,
    ),
    MethodDef::getter("__base__", type_get_base).as_member(),
    MethodDef::getter("__basicsize__", type_get_basicsize).as_member(),
    MethodDef::getter("__itemsize__", type_get_itemsize).as_member(),
    MethodDef::getter("__flags__", type_get_flags).as_member(),
    MethodDef::getter("__dictoffset__", type_get_dictoffset).as_member(),
    MethodDef::getter("__weakrefoffset__", type_get_weakrefoffset).as_member(),
];

/// The class a `type` method or attribute receives (the descriptor checked it).
fn this_type(value: Value) -> Gc<Type> {
    Gc::<Type>::downcast(value).expect("the descriptor checked for a type")
}

/// `type.__init__(cls, *args, **kwargs)`: only checks the argument count.
fn type_init(rt: &mut Rt, _this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = super::keyword_count(kwnames);
    let positional = args.len() - keywords;
    if positional == 1 && keywords != 0 {
        return Err(rt.raise(Exc::TypeError, "type.__init__() takes no keyword arguments"));
    }
    if positional != 1 && positional != 3 {
        return Err(rt.raise(Exc::TypeError, "type.__init__() takes 1 or 3 arguments"));
    }
    Ok(Value::NONE)
}

/// `type.__call__(cls, *args, **kwargs)`.
fn type_call(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    call_type(rt, this_type(this), args, kwnames)
}

/// `__module__` of a class: the namespace entry for classes, `'builtins'` (or the static
/// type's recorded module) otherwise. `None` when a class has none.
pub fn type_module(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Option<Value>> {
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        let key = rt.name(Name::Module);
        return match Gc::<Dict>::downcast(ty.dict.get()) {
            Some(ns) => dict::lookup(rt, ns, key),
            None => Ok(None),
        };
    }
    static_type_module(rt, ty).map(Some)
}

/// `__module__` of a static type, from its module-qualified name like CPython's `tp_name`:
/// the part before the last dot, else `'builtins'`. A `__module__` entry in the namespace
/// (a descriptor for the instances' module, as on `typing.TypeAliasType`) plays no part.
fn static_type_module(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let Some(name) = Gc::<Str>::downcast(ty.name.get()) else {
        return Ok(rt.name(Name::BuiltinsModule));
    };
    let dot = u32::from('.');
    let last = string::code_points(name)
        .enumerate()
        .rfind(|&(_, code)| code == dot);
    let Some((last_dot, _)) = last else {
        return Ok(rt.name(Name::BuiltinsModule));
    };
    let module: Vec<u32> = string::code_points(name).take(last_dot).collect();
    string::from_code_points(rt, &module)
}

/// `type.__repr__`: `<class 'module.Qualname'>`, or `<class 'Name'>` for builtins and
/// classes without a `str` module.
fn type_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    let module = type_module(rt, ty)?.filter(|&module| Gc::<Str>::downcast(module).is_some());
    let text = match module {
        Some(module) if !is_builtins(rt, module) => {
            format!("<class '{}.{}'>", Text(module), Text(ty.qualname.get()))
        }
        _ => format!("<class '{}'>", ty.display_name()),
    };
    string::from_str(rt, &text)
}

/// `type.__getattribute__(cls, name)`.
fn type_getattribute_method(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let ty = this_type(this);
    match type_getattr(rt, ty, name)? {
        Some(value) => Ok(value),
        None => Err(rt.raise(
            Exc::AttributeError,
            format_args!(
                "type object '{}' has no attribute '{}'",
                ty.display_name(),
                Text(name)
            ),
        )),
    }
}

/// `type.__setattr__(cls, name, value)`.
fn type_setattr_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    type_setattr(rt, this_type(this), args[0], Some(args[1]))?;
    Ok(Value::NONE)
}

/// `type.__delattr__(cls, name)`.
fn type_delattr_method(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    type_setattr(rt, this_type(this), name, None)?;
    Ok(Value::NONE)
}

/// `type.mro(cls)`: the C3 linearisation as a list.
fn type_mro(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let linear = mro::linearize(rt, this_type(this))?;
    sequence_list(rt, linear)
}

/// `type.__subclasses__(cls)`: a new list of the direct subclasses.
fn type_subclasses(rt: &mut Rt, this: Value) -> PyResult<Value> {
    crate::subclasses::list_of(rt, this_type(this))
}

/// `type.__instancecheck__(cls, instance)`.
fn type_instancecheck(rt: &mut Rt, this: Value, instance: Value) -> PyResult<Value> {
    object_isinstance(rt, instance, this).map(Value::from_bool)
}

/// `type.__subclasscheck__(cls, subclass)`.
fn type_subclasscheck(rt: &mut Rt, this: Value, subclass: Value) -> PyResult<Value> {
    recursive_issubclass(rt, subclass, this).map(Value::from_bool)
}

/// `type.__dir__(cls)`: the attribute names of the class and its bases.
fn type_dir(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let names = dict::new(rt)?;
    merge_class_dict(rt, names, this)?;
    sequence_list(rt, names)
}

/// `type.__prepare__(name, bases, **kwds)`: a new empty dict.
fn type_prepare(rt: &mut Rt, _cls: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    dict::new(rt)
}

/// CPython's `check_set_special_type_attr`: special attributes of immutable types cannot be
/// set and those of any class cannot be deleted. Returns the value being set.
fn special_value(rt: &mut Rt, ty: Gc<Type>, value: Option<Value>, name: &str) -> PyResult<Value> {
    if ty.has_flags(TypeFlags::IMMUTABLE) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "cannot set '{name}' attribute of immutable type '{}'",
                ty.display_name()
            ),
        ));
    }
    value.ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "cannot delete '{name}' attribute of type '{}'",
                ty.display_name()
            ),
        )
    })
}

/// Requires a `str` for `__name__`/`__qualname__`.
fn string_value(rt: &mut Rt, ty: Gc<Type>, value: Value, name: &str) -> PyResult<Gc<Str>> {
    Gc::<Str>::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "can only assign string to {}.{name}, not '{}'",
                ty.display_name(),
                rt.type_name(value)
            ),
        )
    })
}

/// Checks that `name` can serve as a type name (`tp_name` is UTF-8 without NULs).
pub(super) fn check_type_name(rt: &mut Rt, name: Gc<Str>) -> PyResult<()> {
    let value = name.value(rt);
    let mut null = false;
    for (position, code) in string::code_points(name).enumerate() {
        if (0xD800..0xE000).contains(&code) {
            cold_path();
            return Err(super::surrogate_error(rt, value, position));
        }
        null |= code == 0;
    }
    if null {
        return Err(rt.raise(
            Exc::ValueError,
            "type name must not contain null characters",
        ));
    }
    Ok(())
}

/// `cls.__name__`: the stored name of a class; for a static type, the part of its
/// module-qualified name after the last dot (CPython's `type_name`).
fn type_get_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    let name = ty.name.get();
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        // A native heap type (`typing.Generic`) keeps its module-qualified `tp_name`
        // (`module.qualname`); its `__name__` is the `__qualname__`, as CPython's `ht_name`.
        if let Some(text) = Gc::<Str>::downcast(name)
            && let Some(qualname) = Gc::<Str>::downcast(ty.qualname.get())
            && let Some(module) = type_module(rt, ty)?.and_then(Gc::<Str>::downcast)
            && text.to_string() == format!("{}.{}", *module, *qualname)
        {
            return Ok(qualname.value(rt));
        }
        return Ok(name);
    }
    let Some(text) = Gc::<Str>::downcast(name) else {
        return Ok(name);
    };
    let dot = u32::from('.');
    let last = string::code_points(text)
        .enumerate()
        .rfind(|&(_, code)| code == dot);
    let Some((last_dot, _)) = last else {
        return Ok(name);
    };
    let tail: Vec<u32> = string::code_points(text).skip(last_dot + 1).collect();
    string::from_code_points(rt, &tail)
}

/// `cls.__name__ = name`.
fn type_set_name(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let value = special_value(rt, ty, value, "__name__")?;
    let name = string_value(rt, ty, value, "__name__")?;
    check_type_name(rt, name)?;
    ty.name.set(rt, ty, value);
    Ok(())
}

/// `cls.__qualname__`.
fn type_get_qualname(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this_type(this).qualname.get())
}

/// `cls.__qualname__ = name`.
fn type_set_qualname(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let value = special_value(rt, ty, value, "__qualname__")?;
    string_value(rt, ty, value, "__qualname__")?;
    ty.qualname.set(rt, ty, value);
    Ok(())
}

/// `cls.__bases__`.
fn type_get_bases(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this_type(this).bases.get())
}

/// `cls.__bases__ = bases`: checks the new bases (classes, no cycle, compatible layout),
/// recomputes the MRO of the class and its subclasses (restoring them all if one fails),
/// moves the class between its old and new bases' subclass lists and refreshes the slots of
/// the whole subtree.
fn type_set_bases(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let value = special_value(rt, ty, value, "__bases__")?;
    let Some(new_bases) = Gc::<Tuple>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "can only assign tuple to {}.__bases__, not {}",
                ty.display_name(),
                rt.type_name(value)
            ),
        ));
    };
    if tuple::len(new_bases) == 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "can only assign non-empty tuple to {}.__bases__, not ()",
                ty.display_name()
            ),
        ));
    }
    for index in 0..tuple::len(new_bases) {
        let item = tuple::item(new_bases, index);
        let Some(base) = Gc::<Type>::downcast(item) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{}.__bases__ must be tuple of classes, not '{}'",
                    ty.display_name(),
                    rt.type_name(item)
                ),
            ));
        };
        if mro::is_subtype(base, ty) || mro::base_chain(base).any(|class| class == ty) {
            return Err(rt.raise(
                Exc::TypeError,
                "a __bases__ item causes an inheritance cycle",
            ));
        }
    }
    set_bases(rt, ty, new_bases)
}

/// The rest of `cls.__bases__ = new_bases` once the tuple was checked (non-empty, classes
/// only, no cycle): the layout check, then [`replace_bases`].
fn set_bases(rt: &mut Rt, ty: Gc<Type>, new_bases: Gc<Tuple>) -> PyResult<()> {
    let new_base = mro::best_base(rt, new_bases)?;
    let old_base = ty.base.get().unwrap_or_else(|| rt.ty(BuiltinType::Object));
    mro::check_compatible(rt, old_base, new_base, "__bases__")?;
    replace_bases(rt, ty, new_bases, new_base)
}

/// Puts the native class `ty` (also an immutable one) under `new_bases`, keeping its own
/// instance layout.
///
/// The runtime uses it to make a native class a subclass of the Python
/// classes CPython's equivalent is (the import system's file loaders under
/// `importlib._bootstrap_external`'s), so `isinstance` and the inherited methods agree with
/// CPython while the native methods stay in front. Every base must lay out its instances
/// like `ty`'s own base does (the same solid base: Python classes that only add a
/// `__dict__` to `object`), and none may derive from `ty`.
///
/// # Errors
/// `TypeError` for a base with another layout or one that derives from `ty`, or whatever an
/// MRO computation raises.
pub fn graft_bases(rt: &mut Rt, ty: Gc<Type>, new_bases: Gc<Tuple>) -> PyResult<()> {
    let solid = mro::solid_base(ty);
    for base in mro::bases_types(new_bases) {
        if mro::is_subtype(base, ty) || mro::solid_base(base) != solid {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "cannot graft '{}' onto '{}': layout differs",
                    ty.display_name(),
                    base.display_name()
                ),
            ));
        }
    }
    let keep = ty.base.get().unwrap_or_else(|| rt.ty(BuiltinType::Object));
    replace_bases(rt, ty, new_bases, keep)
}

/// Installs `new_bases` and the layout base `new_base` on `ty`: the MRO of `ty` and its
/// subclasses (restored if one fails), the subclass lists and the slots of the subtree.
fn replace_bases(
    rt: &mut Rt,
    ty: Gc<Type>,
    new_bases: Gc<Tuple>,
    new_base: Gc<Type>,
) -> PyResult<()> {
    let value = new_bases.value(rt);
    let old_base = ty.base.get().unwrap_or_else(|| rt.ty(BuiltinType::Object));
    let old_bases = ty.bases.get();
    ty.bases.set(rt, ty, value);
    ty.base.set(Some(new_base));
    rt.barrier(ty);
    let log = list::from_slice(rt, &[])?;
    let log = Gc::<List>::downcast(log).expect("list::from_slice returns a list");
    if let Err(raised) = mro_hierarchy(rt, ty, log) {
        undo_mro_changes(rt, log);
        if ty.bases.get() == value {
            ty.bases.set(rt, ty, old_bases);
            ty.base.set(Some(old_base));
            rt.barrier(ty);
        }
        return Err(raised);
    }
    if ty.bases.get() != value {
        return Ok(());
    }
    if let Some(old) = Gc::<Tuple>::downcast(old_bases) {
        for base in mro::bases_types(old) {
            remove_subclass(rt, base, ty);
        }
    }
    for base in mro::bases_types(new_bases) {
        add_subclass(rt, base, ty);
    }
    slots::type_modified(rt, ty, Change::Hierarchy)
}

/// Recomputes the MRO of `ty` and, unless a custom `mro()` replaced it reentrantly, of all
/// its subclasses; records `(class, new_mro, old_mro)` in `log` for each change (CPython's
/// `mro_hierarchy`).
fn mro_hierarchy(rt: &mut Rt, ty: Gc<Type>, log: Gc<List>) -> PyResult<()> {
    rt.check_native_stack(" while computing the MRO of a class hierarchy")?;
    let old = ty.mro.get();
    if !mro::resolve(rt, ty)? {
        return Ok(());
    }
    let class = ty.value(rt);
    let entry = tuple::from_slice(rt, &[class, ty.mro.get(), old])?;
    list::append(rt, log, entry)?;
    let snapshot = crate::subclasses::list_of(rt, ty)?;
    let snapshot = Gc::<List>::downcast(snapshot).expect("list() returns a list");
    for index in 0..list::len(snapshot) {
        let item = list::getitem(rt, snapshot, slots::index_value(index))?;
        if let Some(subclass) = Gc::<Type>::downcast(item) {
            mro_hierarchy(rt, subclass, log)?;
        }
    }
    Ok(())
}

/// Restores the MROs `mro_hierarchy` recorded, newest first, unless a class has been given
/// yet another MRO since. Runs while an exception is pending, so it calls nothing that can
/// raise.
fn undo_mro_changes(rt: &mut Rt, log: Gc<List>) {
    let mut index = list::len(log);
    while index > 0 {
        index -= 1;
        let Ok(entry) = list::getitem(rt, log, slots::index_value(index)) else {
            continue;
        };
        let Some(entry) = Gc::<Tuple>::downcast(entry) else {
            continue;
        };
        if let Some(class) = Gc::<Type>::downcast(tuple::item(entry, 0))
            && class.mro.get() == tuple::item(entry, 1)
        {
            class.mro.set(rt, class, tuple::item(entry, 2));
        }
    }
}

/// `cls.__mro__` (`None` before it is computed).
fn type_get_mro(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mro = this_type(this).mro.get();
    Ok(if mro.is_unbound() { Value::NONE } else { mro })
}

/// `cls.__base__`.
fn type_get_base(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    Ok(ty
        .c_base
        .get()
        .or_else(|| ty.base.get())
        .map_or(Value::NONE, |base| base.value(rt)))
}

/// `cls.__module__`.
fn type_get_module(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if let Some(module) = type_module(rt, this_type(this))? {
        Ok(module)
    } else {
        let name = rt.name(Name::Module);
        Err(rt.raise(Exc::AttributeError, name))
    }
}

/// Sets a namespace entry behind a special attribute and records the change.
fn set_namespace_entry(rt: &mut Rt, ty: Gc<Type>, name: Name, value: Value) -> PyResult<()> {
    let key = rt.name(name);
    dict::setitem(rt, namespace(ty), key, value)?;
    slots::type_modified(rt, ty, Change::Attribute)
}

/// `cls.__module__ = module`; drops `__firstlineno__`, which described the old module's source
/// (CPython's `type_set_module`).
fn type_set_module(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let value = special_value(rt, ty, value, "__module__")?;
    let key = rt.name(Name::FirstLineNo);
    dict::delitem_if(rt, namespace(ty), key, |_, _| true)?;
    set_namespace_entry(rt, ty, Name::Module, value)
}

/// `cls.__abstractmethods__`; an `AttributeError` for `type` itself and classes without one.
fn type_get_abstractmethods(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    let key = rt.name(Name::AbstractMethods);
    if ty != rt.ty(BuiltinType::Type)
        && let Some(methods) = dict::lookup(rt, namespace(ty), key)?
    {
        return Ok(methods);
    }
    Err(rt.raise(Exc::AttributeError, key))
}

/// `cls.__abstractmethods__ = methods` / `del`: stores the entry and sets or clears the
/// `ABSTRACT` flag by its truth value.
fn type_set_abstractmethods(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let key = rt.name(Name::AbstractMethods);
    let ns = namespace(ty);
    let is_abstract = if let Some(value) = value {
        let is_abstract = truthy(rt, value)?;
        dict::setitem(rt, ns, key, value)?;
        is_abstract
    } else {
        if dict::lookup(rt, ns, key)?.is_none() {
            return Err(rt.raise(Exc::AttributeError, key));
        }
        dict::delitem(rt, ns, key)?;
        false
    };
    slots::type_modified(rt, ty, Change::Attribute)?;
    let flags = ty.flags();
    ty.flags.set(if is_abstract {
        flags.union(TypeFlags::ABSTRACT)
    } else {
        flags.without(TypeFlags::ABSTRACT)
    });
    Ok(())
}

/// `cls.__dict__`: a read-only `mappingproxy` of the namespace.
fn type_get_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let namespace = this_type(this).dict.get();
    let proxy = rt.ty(BuiltinType::MappingProxy);
    call_type(rt, proxy, &[namespace], Value::NONE)
}

/// `cls.__doc__`: a native core type's own docstring (CPython's `tp_doc`), else the
/// namespace entry (bound if it is a descriptor), else `None`.
fn type_get_doc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    if let Some(native) = native_type_doc(ty) {
        return native
            .doc
            .map_or(Ok(Value::NONE), |doc| string::from_str(rt, doc));
    }
    let key = rt.name(Name::Doc);
    let Some(doc) = dict::lookup(rt, namespace(ty), key)? else {
        return Ok(Value::NONE);
    };
    if slots::is_descriptor(rt, doc) {
        return slots::descr_get(rt, doc, None, this);
    }
    if !ty.has_flags(TypeFlags::HEAP_TYPE)
        && let Some(text) = Gc::<Str>::downcast(doc)
    {
        let raw = text.to_string();
        let stripped = doc_without_signature(&ty.display_name().to_string(), &raw);
        // `_PyType_GetDocFromInternalDoc`: an empty body is `None`.
        if stripped.is_empty() {
            return Ok(Value::NONE);
        }
        if stripped.len() != raw.len() {
            return string::from_str(rt, stripped);
        }
    }
    Ok(doc)
}

/// `cls.__doc__ = doc`.
fn type_set_doc(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let value = special_value(rt, ty, value, "__doc__")?;
    set_namespace_entry(rt, ty, Name::Doc, value)
}

/// The signature part of an internal docstring `name(signature)\n--\n\n…`, as CPython's
/// `_PyType_GetTextSignatureFromInternalDoc` finds it.
pub fn text_signature<'a>(name: &str, doc: &'a str) -> Option<&'a str> {
    let name = name.rsplit('.').next().unwrap_or(name);
    let rest = doc.strip_prefix(name)?;
    if !rest.starts_with('(') {
        return None;
    }
    // The signature must end before the first paragraph break. The delimiter
    // ends in that same break, so don't test both prefixes at every code point.
    let header = rest.split_once("\n\n")?.0;
    header.strip_suffix("\n--").filter(|signature| signature.ends_with(')'))
}

/// An internal docstring without its `name(signature)\n--\n\n` header, which only
/// `__text_signature__` shows (CPython's `_PyType_GetDocFromInternalDoc`); the whole text
/// when it has no such header.
pub fn doc_without_signature<'a>(name: &str, doc: &'a str) -> &'a str {
    split_signature(name, doc).1
}

pub(super) fn split_signature<'a>(name: &str, doc: &'a str) -> (Option<&'a str>, &'a str) {
    let Some(signature) = text_signature(name, doc) else {
        return (None, doc);
    };
    let short = name.rsplit('.').next().unwrap_or(name);
    (Some(signature), &doc[short.len() + signature.len() + "\n--\n\n".len()..])
}

/// `cls.__text_signature__`.
fn type_get_text_signature(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    if let Some(native) = native_type_doc(ty) {
        return native
            .signature
            .map_or(Ok(Value::NONE), |signature| string::from_str(rt, signature));
    }
    let key = rt.name(Name::Doc);
    let Some(doc) = dict::lookup(rt, namespace(ty), key)?.and_then(Gc::<Str>::downcast) else {
        return Ok(Value::NONE);
    };
    let doc = doc.to_string();
    match text_signature(&ty.display_name().to_string(), &doc) {
        Some(signature) => string::from_str(rt, signature),
        None => Ok(Value::NONE),
    }
}

/// `AttributeError: type object 'X' has no attribute 'name'` for the annotation attributes
/// of builtins.
fn no_attribute(rt: &mut Rt, ty: Gc<Type>, name: &str) -> PyResult<Value> {
    Err(rt.raise(
        Exc::AttributeError,
        format_args!(
            "type object '{}' has no attribute '{name}'",
            ty.display_name()
        ),
    ))
}

/// The namespace entry `name`, bound if it is a descriptor.
fn bound_entry(rt: &mut Rt, ty: Gc<Type>, key: Value) -> PyResult<Option<Value>> {
    let Some(entry) = dict::lookup(rt, namespace(ty), key)? else {
        return Ok(None);
    };
    if slots::is_descriptor(rt, entry) {
        let class = ty.value(rt);
        return slots::descr_get(rt, entry, None, class).map(Some);
    }
    Ok(Some(entry))
}

/// `cls.__annotate__`: the namespace's `__annotate__` or `__annotate_func__`, else `None`
/// (cached as `__annotate_func__`).
fn type_get_annotate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    if !ty.has_flags(TypeFlags::HEAP_TYPE) {
        return no_attribute(rt, ty, "__annotate__");
    }
    let annotate = rt.name(Name::Annotate);
    if let Some(found) = bound_entry(rt, ty, annotate)? {
        return Ok(found);
    }
    let annotate_func = intern::intern_static(rt, "__annotate_func__")?;
    if let Some(found) = bound_entry(rt, ty, annotate_func)? {
        return Ok(found);
    }
    dict::setitem(rt, namespace(ty), annotate_func, Value::NONE)?;
    slots::type_modified(rt, ty, Change::Attribute)?;
    Ok(Value::NONE)
}

/// `cls.__annotate__ = function` (callable or `None`).
fn type_set_annotate(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "cannot delete __annotate__ attribute"));
    };
    if ty.has_flags(TypeFlags::IMMUTABLE) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "cannot set '__annotate__' attribute of immutable type '{}'",
                ty.display_name()
            ),
        ));
    }
    if !value.is_none() && !is_callable(rt, value) {
        return Err(rt.raise(Exc::TypeError, "__annotate__ must be callable or None"));
    }
    let ns = namespace(ty);
    let annotate = rt.name(Name::Annotate);
    dict::setitem(rt, ns, annotate, value)?;
    if !value.is_none() {
        let cache = intern::intern_static(rt, "__annotations_cache__")?;
        if dict::lookup(rt, ns, cache)?.is_some() {
            dict::delitem(rt, ns, cache)?;
        }
    }
    slots::type_modified(rt, ty, Change::Attribute)
}

/// `callable(value)`.
fn is_callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(Slot::Call).is_some()
}

/// `cls.__annotations__`: the namespace's `__annotations__` or cached annotations, else the
/// result of `__annotate__(1)` (a dict) or a new empty dict, cached as
/// `__annotations_cache__`.
fn type_get_annotations(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    if !ty.has_flags(TypeFlags::HEAP_TYPE) {
        return no_attribute(rt, ty, "__annotations__");
    }
    let annotations = rt.name(Name::Annotations);
    if let Some(found) = bound_entry(rt, ty, annotations)? {
        return Ok(found);
    }
    let cache = intern::intern_static(rt, "__annotations_cache__")?;
    if let Some(found) = bound_entry(rt, ty, cache)? {
        return Ok(found);
    }
    let annotate_name = rt.name(Name::Annotate);
    let annotate = attribute::getattr(rt, this, annotate_name)?;
    let computed = if is_callable(rt, annotate) {
        let one = Value::int(1).expect("small int");
        let result = call(rt, annotate, &[one], Value::NONE)?;
        if !rt.has_type_flags(result, TypeFlags::DICT_SUBCLASS) {
            // `type_get_annotations` (3.15).
            let returned = rt.type_of(result);
            let returned = super::fully_qualified_name(rt, returned)?;
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("__annotate__() must return a dict, not {returned}"),
            ));
        }
        result
    } else {
        dict::new(rt)?
    };
    dict::setitem(rt, namespace(ty), cache, computed)?;
    slots::type_modified(rt, ty, Change::Attribute)?;
    Ok(computed)
}

/// `cls.__annotations__ = value` / `del`: stores (or removes) the cached annotations and
/// drops any `__annotate__`.
fn type_set_annotations(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    if ty.has_flags(TypeFlags::IMMUTABLE) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "cannot set '__annotations__' attribute of immutable type '{}'",
                ty.display_name()
            ),
        ));
    }
    let ns = namespace(ty);
    let cache = intern::intern_static(rt, "__annotations_cache__")?;
    let annotations = rt.name(Name::Annotations);
    // An `__annotations__` the class body stored (`from __future__ import annotations`) is
    // updated in place, and the cache dropped; otherwise only the cache changes.
    let target = if dict::lookup(rt, ns, annotations)?.is_some() {
        if dict::lookup(rt, ns, cache)?.is_some() {
            dict::delitem(rt, ns, cache)?;
        }
        annotations
    } else {
        cache
    };
    if let Some(value) = value {
        dict::setitem(rt, ns, target, value)?;
    } else {
        if dict::lookup(rt, ns, target)?.is_none() {
            return Err(rt.raise(Exc::AttributeError, annotations));
        }
        dict::delitem(rt, ns, target)?;
    }
    let annotate_func = intern::intern_static(rt, "__annotate_func__")?;
    let annotate = rt.name(Name::Annotate);
    for key in [annotate_func, annotate] {
        if dict::lookup(rt, ns, key)?.is_some() {
            dict::delitem(rt, ns, key)?;
        }
    }
    slots::type_modified(rt, ty, Change::Attribute)
}

/// `cls.__type_params__`: the namespace entry, else `()`.
fn type_get_type_params(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    let key = rt.name(Name::TypeParams);
    if ty != rt.ty(BuiltinType::Type)
        && let Some(params) = dict::lookup(rt, namespace(ty), key)?
    {
        return Ok(params);
    }
    tuple::from_slice(rt, &[])
}

/// `cls.__type_params__ = params`.
fn type_set_type_params(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let value = special_value(rt, ty, value, "__type_params__")?;
    set_namespace_entry(rt, ty, Name::TypeParams, value)
}

/// An `int` attribute value.
fn int_value(rt: &mut Rt, value: i64) -> PyResult<Value> {
    int::from_i64(rt, value)
}

/// `cls.__basicsize__` (see [`type_sizes`]).
fn type_get_basicsize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sizes = type_sizes(rt, this_type(this));
    int_value(rt, sizes.basic)
}

/// `cls.__itemsize__` (see [`type_sizes`]).
fn type_get_itemsize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sizes = type_sizes(rt, this_type(this));
    int_value(rt, sizes.item)
}

/// `cls.__flags__`, in CPython's bit assignment for the flags this runtime tracks.
fn type_get_flags(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    if let Some(bits) = ty.c_flags.get() {
        return int_value(rt, bits as i64);
    }
    let flags = ty.flags();
    let mut bits: i64 = 0;
    let table: [(TypeFlags, u32); 17] = [
        (TypeFlags::SEQUENCE, 5),
        (TypeFlags::MAPPING, 6),
        (TypeFlags::DISALLOW_INSTANTIATION, 7),
        (TypeFlags::IMMUTABLE, 8),
        (TypeFlags::HEAP_TYPE, 9),
        (TypeFlags::BASE_TYPE, 10),
        (TypeFlags::READY, 12),
        (TypeFlags::METHOD_DESCRIPTOR, 17),
        (TypeFlags::ABSTRACT, 20),
        (TypeFlags::INT_SUBCLASS, 24),
        (TypeFlags::LIST_SUBCLASS, 25),
        (TypeFlags::TUPLE_SUBCLASS, 26),
        (TypeFlags::BYTES_SUBCLASS, 27),
        (TypeFlags::STR_SUBCLASS, 28),
        (TypeFlags::DICT_SUBCLASS, 29),
        (TypeFlags::BASE_EXC_SUBCLASS, 30),
        (TypeFlags::TYPE_SUBCLASS, 31),
    ];
    for (flag, bit) in table {
        if flags.contains(flag) {
            bits |= 1 << bit;
        }
    }
    if ty.native_heap.get() {
        bits |= (1 << 9) | (1 << 14);
    }
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        bits |= 1 << 14;
        if ty.layout().has_dict() {
            bits |= (1 << 2) | (1 << 4);
        }
        if mro::has_weakref(rt, ty) {
            bits |= 1 << 3;
        }
    }
    int_value(rt, bits)
}

/// `cls.__dictoffset__` (see [`type_sizes`]).
fn type_get_dictoffset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sizes = type_sizes(rt, this_type(this));
    int_value(rt, sizes.dict)
}

/// `cls.__weakrefoffset__` (see [`type_sizes`]).
fn type_get_weakrefoffset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let sizes = type_sizes(rt, this_type(this));
    int_value(rt, sizes.weak)
}

/// A type's CPython `tp_basicsize`, `tp_itemsize`, `tp_dictoffset` and `tp_weaklistoffset`.
#[derive(Clone, Copy)]
struct Sizes {
    basic: i64,
    item: i64,
    dict: i64,
    weak: i64,
}

/// The sizes CPython 3.15 reports for `ty` (C extensions and Cython compare them with their
/// own structs).
///
/// Builtin types report CPython's values. A class derives them as `type_new` does with
/// managed dicts and weak references: the solid base's sizes, plus one pointer per own
/// `__slots__` member, an inherited dict or weakref offset, else `-1` / `-32` when the class
/// adds a `__dict__` / weak-reference support. Other native types (C extension types, native
/// stdlib types not in the table) are described from their instance layout.
fn type_sizes(rt: &Rt, ty: Gc<Type>) -> Sizes {
    if let Some([basic, item, dict, weak]) = ty.c_sizes.get() {
        return Sizes {
            basic,
            item,
            dict,
            weak,
        };
    }
    if !ty.has_flags(TypeFlags::HEAP_TYPE) {
        if let Some(name) = Gc::<Str>::downcast(ty.name.get())
            && let Some((basic, item, dict, weak)) = cpython_sizes(&name.to_string())
        {
            return Sizes {
                basic,
                item,
                dict,
                weak,
            };
        }
        return layout_sizes(rt, ty);
    }
    let Some(base) = ty.base.get() else {
        return layout_sizes(rt, ty);
    };
    let inherited = type_sizes(rt, base);
    let (layout, base_layout) = (ty.layout(), base.layout());
    let adds_dict = layout.has_dict() && !base_layout.has_dict();
    let members = i64::from(layout.fields) - i64::from(base_layout.fields) - i64::from(adds_dict);
    Sizes {
        basic: inherited.basic + members.max(0) * size_of::<Value>() as i64,
        item: inherited.item,
        dict: if inherited.dict != 0 {
            inherited.dict
        } else if layout.has_dict() {
            -1
        } else {
            0
        },
        weak: if inherited.weak != 0 {
            inherited.weak
        } else if mro::has_weakref(rt, ty) {
            -32
        } else {
            0
        },
    }
}

/// Sizes from the instance layout, for native types without CPython values.
fn layout_sizes(rt: &Rt, ty: Gc<Type>) -> Sizes {
    let layout = ty.layout();
    let members = usize::from(layout.fields) - usize::from(layout.has_dict());
    let basic = fields_offset(layout.basic_size as usize) + members * size_of::<Value>();
    Sizes {
        basic: basic as i64,
        item: mro::item_size(ty) as i64,
        dict: if mro::has_instance_dict(ty) { -1 } else { 0 },
        weak: if mro::has_weakref(rt, ty) { -32 } else { 0 },
    }
}

/// CPython 3.15.2's `[__basicsize__, __itemsize__, __dictoffset__, __weakrefoffset__]` of
/// every type x2 defines natively (builtins, `types` and the native stdlib modules), by
/// `tp_name`, sorted by name (measured on the oracle; extension code compares them with its
/// C structs).
static CPYTHON_SIZES: &[(&str, [i64; 4])] = &[
    ("ArithmeticError", [72, 0, 16, 0]),
    ("AssertionError", [72, 0, 16, 0]),
    ("AttributeError", [88, 0, 16, 0]),
    ("BaseException", [72, 0, 16, 0]),
    ("BaseExceptionGroup", [96, 0, 16, 0]),
    ("BlockingIOError", [112, 0, 16, 0]),
    ("BrokenPipeError", [112, 0, 16, 0]),
    ("BufferError", [72, 0, 16, 0]),
    ("BytesWarning", [72, 0, 16, 0]),
    ("ChildProcessError", [112, 0, 16, 0]),
    ("ConnectionAbortedError", [112, 0, 16, 0]),
    ("ConnectionError", [112, 0, 16, 0]),
    ("ConnectionRefusedError", [112, 0, 16, 0]),
    ("ConnectionResetError", [112, 0, 16, 0]),
    ("DeprecationWarning", [72, 0, 16, 0]),
    ("EOFError", [72, 0, 16, 0]),
    ("EncodingMap", [64, 0, 0, 0]),
    ("EncodingWarning", [72, 0, 16, 0]),
    ("Exception", [72, 0, 16, 0]),
    ("ExceptionGroup", [96, 0, 16, -32]),
    ("FileExistsError", [112, 0, 16, 0]),
    ("FileNotFoundError", [112, 0, 16, 0]),
    ("FloatingPointError", [72, 0, 16, 0]),
    ("FrameLocalsProxy", [24, 0, 0, 0]),
    ("FutureWarning", [72, 0, 16, 0]),
    ("GeneratorExit", [72, 0, 16, 0]),
    ("ImportCycleError", [104, 0, 16, 0]),
    ("ImportError", [104, 0, 16, 0]),
    ("ImportWarning", [72, 0, 16, 0]),
    ("IndentationError", [144, 0, 16, 0]),
    ("IndexError", [72, 0, 16, 0]),
    ("InterruptedError", [112, 0, 16, 0]),
    ("IsADirectoryError", [112, 0, 16, 0]),
    ("KeyError", [72, 0, 16, 0]),
    ("KeyboardInterrupt", [72, 0, 16, 0]),
    ("LookupError", [72, 0, 16, 0]),
    ("MemoryError", [72, 0, 16, 0]),
    ("ModuleNotFoundError", [104, 0, 16, 0]),
    ("NameError", [80, 0, 16, 0]),
    ("NoneType", [16, 0, 0, 0]),
    ("NotADirectoryError", [112, 0, 16, 0]),
    ("NotImplementedError", [72, 0, 16, 0]),
    ("NotImplementedType", [16, 0, 0, 0]),
    ("OSError", [112, 0, 16, 0]),
    ("OverflowError", [72, 0, 16, 0]),
    ("PendingDeprecationWarning", [72, 0, 16, 0]),
    ("PermissionError", [112, 0, 16, 0]),
    ("ProcessLookupError", [112, 0, 16, 0]),
    ("PyCapsule", [64, 0, 0, 0]),
    ("PythonFinalizationError", [72, 0, 16, 0]),
    ("RecursionError", [72, 0, 16, 0]),
    ("ReferenceError", [72, 0, 16, 0]),
    ("ResourceWarning", [72, 0, 16, 0]),
    ("RuntimeError", [72, 0, 16, 0]),
    ("RuntimeWarning", [72, 0, 16, 0]),
    ("StopAsyncIteration", [72, 0, 16, 0]),
    ("StopIteration", [80, 0, 16, 0]),
    ("SyntaxError", [144, 0, 16, 0]),
    ("SyntaxWarning", [72, 0, 16, 0]),
    ("SystemError", [72, 0, 16, 0]),
    ("SystemExit", [80, 0, 16, 0]),
    ("TabError", [144, 0, 16, 0]),
    ("TimeoutError", [112, 0, 16, 0]),
    ("Token.MISSING", [16, 0, 0, 0]),
    ("TypeError", [72, 0, 16, 0]),
    ("UnboundLocalError", [80, 0, 16, 0]),
    ("UnicodeDecodeError", [112, 0, 16, 0]),
    ("UnicodeEncodeError", [112, 0, 16, 0]),
    ("UnicodeError", [72, 0, 16, 0]),
    ("UnicodeTranslateError", [112, 0, 16, 0]),
    ("UnicodeWarning", [72, 0, 16, 0]),
    ("UserWarning", [72, 0, 16, 0]),
    ("ValueError", [72, 0, 16, 0]),
    ("Warning", [72, 0, 16, 0]),
    ("ZeroDivisionError", [72, 0, 16, 0]),
    ("_IncompleteInputError", [144, 0, 16, 0]),
    ("_abc._abc_data", [48, 0, 0, 0]),
    ("_blake2.blake2b", [40, 0, 0, 0]),
    ("_blake2.blake2s", [40, 0, 0, 0]),
    ("_contextvars.Context", [48, 0, 0, 32]),
    ("_contextvars.ContextVar", [64, 0, 0, 0]),
    ("_contextvars.Token", [48, 0, 0, 0]),
    ("_csv.Dialect", [48, 0, 0, 0]),
    ("_csv.reader", [88, 0, 0, 0]),
    ("_csv.writer", [72, 0, 0, 0]),
    ("_hashlib.HASH", [32, 0, 0, 0]),
    ("_hashlib.HASHXOF", [32, 0, 0, 0]),
    ("_hashlib.HMAC", [40, 0, 0, 0]),
    ("_io.BufferedRWPair", [48, 0, 32, 40]),
    ("_io.BufferedRandom", [152, 0, 136, 144]),
    ("_io.BufferedReader", [152, 0, 136, 144]),
    ("_io.BufferedWriter", [152, 0, 136, 144]),
    ("_io.BytesIO", [64, 0, 40, 48]),
    ("_io.FileIO", [48, 0, 40, 32]),
    ("_io.IncrementalNewlineDecoder", [40, 0, 0, 0]),
    ("_io.StringIO", [120, 0, 96, 104]),
    ("_io.TextIOWrapper", [200, 0, 184, 176]),
    ("_io._BufferedIOBase", [32, 0, 16, 24]),
    ("_io._BytesIOBuffer", [24, 0, 0, 0]),
    ("_io._IOBase", [32, 0, 16, 24]),
    ("_io._RawIOBase", [32, 0, 16, 24]),
    ("_io._TextIOBase", [32, 0, 16, 24]),
    ("_json.Encoder", [80, 0, 0, 0]),
    ("_json.Scanner", [72, 0, 0, 0]),
    ("_md5.md5", [32, 0, 0, 0]),
    ("_multibytecodec.MultibyteCodec", [32, 0, 0, 0]),
    ("_multibytecodec.MultibyteIncrementalDecoder", [56, 0, 0, 0]),
    ("_multibytecodec.MultibyteIncrementalEncoder", [48, 0, 0, 0]),
    ("_multibytecodec.MultibyteStreamReader", [64, 0, 0, 0]),
    ("_multibytecodec.MultibyteStreamWriter", [56, 0, 0, 0]),
    ("_pickle.Pickler", [152, 0, 0, 0]),
    ("_pickle.PicklerMemoProxy", [24, 0, 0, 0]),
    ("_pickle.Unpickler", [304, 0, 0, 0]),
    ("_pickle.UnpicklerMemoProxy", [24, 0, 0, 0]),
    ("_queue.SimpleQueue", [72, 0, 0, 64]),
    ("_sha1.sha1", [32, 0, 0, 0]),
    ("_sha2.SHA224Type", [32, 0, 0, 0]),
    ("_sha2.SHA256Type", [32, 0, 0, 0]),
    ("_sha2.SHA384Type", [32, 0, 0, 0]),
    ("_sha2.SHA512Type", [32, 0, 0, 0]),
    ("_sha3.sha3_224", [48, 0, 0, 0]),
    ("_sha3.sha3_256", [48, 0, 0, 0]),
    ("_sha3.sha3_384", [48, 0, 0, 0]),
    ("_sha3.sha3_512", [48, 0, 0, 0]),
    ("_sha3.shake_128", [48, 0, 0, 0]),
    ("_sha3.shake_256", [48, 0, 0, 0]),
    ("_socket.socket", [56, 0, 0, 0]),
    ("_sre.SRE_Scanner", [264, 0, 0, 0]),
    ("_sre.SRE_Template", [40, 16, 0, 0]),
    ("_struct.Struct", [64, 0, 0, 48]),
    ("_struct.unpack_iterator", [112, 0, 0, 0]),
    ("_thread.RLock", [40, 0, 0, -32]),
    ("_thread._ExceptHookArgs", [32, 8, 0, 0]),
    ("_thread._ThreadHandle", [24, 0, 0, 0]),
    ("_thread._local", [56, 0, 0, 32]),
    ("_thread.lock", [24, 0, 0, -32]),
    ("_tokenize.TokenizerIter", [64, 0, 0, 0]),
    ("anext_awaitable", [32, 0, 0, 0]),
    ("array.array", [64, 0, 0, 48]),
    ("array.arrayiterator", [40, 0, 0, 0]),
    ("async_generator", [152, 8, 0, 16]),
    ("async_generator_asend", [40, 0, 0, 0]),
    ("async_generator_athrow", [56, 0, 0, 0]),
    ("asyncgen_hooks", [32, 8, 0, 0]),
    ("bool", [24, 4, 0, 0]),
    ("builtin_function_or_method", [56, 0, 0, 40]),
    ("bytearray", [64, 0, 0, 0]),
    ("bytearray_iterator", [32, 0, 0, 0]),
    ("bytes", [33, 1, 0, 0]),
    ("bytes_iterator", [32, 0, 0, 0]),
    ("callable_iterator", [32, 0, 0, 0]),
    ("cell", [24, 0, 0, 0]),
    ("classmethod", [32, 0, 24, 0]),
    ("classmethod_descriptor", [56, 0, 0, 0]),
    ("code", [208, 2, 0, 144]),
    ("collections.OrderedDict", [112, 0, 96, 104]),
    ("collections._deque_iterator", [56, 0, 0, 0]),
    ("collections._deque_reverse_iterator", [56, 0, 0, 0]),
    ("collections._tuplegetter", [32, 0, 0, 0]),
    ("collections.defaultdict", [56, 0, 0, 0]),
    ("collections.deque", [216, 0, 0, 208]),
    ("complex", [32, 0, 0, 0]),
    ("coroutine", [152, 8, 0, 16]),
    ("coroutine_wrapper", [24, 0, 0, 0]),
    ("dict", [48, 0, 0, 0]),
    ("dict_itemiterator", [56, 0, 0, 0]),
    ("dict_items", [24, 0, 0, 0]),
    ("dict_keyiterator", [56, 0, 0, 0]),
    ("dict_keys", [24, 0, 0, 0]),
    ("dict_reverseitemiterator", [56, 0, 0, 0]),
    ("dict_reversekeyiterator", [56, 0, 0, 0]),
    ("dict_reversevalueiterator", [56, 0, 0, 0]),
    ("dict_valueiterator", [56, 0, 0, 0]),
    ("dict_values", [24, 0, 0, 0]),
    ("ellipsis", [16, 0, 0, 0]),
    ("enumerate", [56, 0, 0, 0]),
    ("fieldnameiterator", [56, 0, 0, 0]),
    ("filter", [32, 0, 0, 0]),
    ("float", [24, 0, 0, 0]),
    ("formatteriterator", [48, 0, 0, 0]),
    ("frame", [152, 8, 0, 0]),
    ("frozendict", [56, 0, 0, 0]),
    ("frozenset", [200, 0, 0, 192]),
    ("function", [152, 0, 88, 96]),
    ("functools.KeyWrapper", [32, 0, 0, 0]),
    ("functools._PlaceholderType", [16, 0, 0, 0]),
    ("functools._lru_cache_wrapper", [152, 0, 136, 144]),
    ("functools._lru_list_elem", [56, 0, 0, 0]),
    ("functools.partial", [80, 0, 40, 48]),
    ("generator", [152, 8, 0, 16]),
    ("getset_descriptor", [48, 0, 0, 0]),
    ("grp.struct_group", [32, 8, 0, 0]),
    ("int", [24, 4, 0, 0]),
    ("io.UnsupportedOperation", [112, 0, 16, -32]),
    ("items", [168, 0, 0, 0]),
    ("iterator", [32, 0, 0, 0]),
    ("itertools._grouper", [32, 0, 0, 0]),
    ("itertools._tee", [48, 0, 0, 32]),
    ("itertools._tee_dataobject", [496, 0, 0, 0]),
    ("itertools.accumulate", [56, 0, 0, 0]),
    ("itertools.batched", [40, 0, 0, 0]),
    ("itertools.chain", [32, 0, 0, 0]),
    ("itertools.combinations", [56, 0, 0, 0]),
    ("itertools.combinations_with_replacement", [56, 0, 0, 0]),
    ("itertools.compress", [32, 0, 0, 0]),
    ("itertools.count", [40, 0, 0, 0]),
    ("itertools.cycle", [40, 0, 0, 0]),
    ("itertools.dropwhile", [40, 0, 0, 0]),
    ("itertools.filterfalse", [32, 0, 0, 0]),
    ("itertools.groupby", [72, 0, 0, 0]),
    ("itertools.islice", [56, 0, 0, 0]),
    ("itertools.pairwise", [40, 0, 0, 0]),
    ("itertools.permutations", [64, 0, 0, 0]),
    ("itertools.product", [48, 0, 0, 0]),
    ("itertools.repeat", [32, 0, 0, 0]),
    ("itertools.starmap", [32, 0, 0, 0]),
    ("itertools.takewhile", [40, 0, 0, 0]),
    ("itertools.zip_longest", [56, 0, 0, 0]),
    ("keys", [168, 0, 0, 0]),
    ("lazy_import", [56, 0, 0, 0]),
    ("list", [40, 0, 0, 0]),
    ("list_iterator", [32, 0, 0, 0]),
    ("list_reverseiterator", [32, 0, 0, 0]),
    ("longrange_iterator", [40, 0, 0, 0]),
    ("map", [40, 0, 0, 0]),
    ("mappingproxy", [24, 0, 0, 0]),
    ("member_descriptor", [48, 0, 0, 0]),
    ("memoryview", [144, 8, 0, 136]),
    ("method", [48, 0, 0, 32]),
    ("method-wrapper", [32, 0, 0, 0]),
    ("method_descriptor", [56, 0, 0, 0]),
    ("mmap.mmap", [80, 0, 0, 64]),
    ("module", [104, 0, 16, 32]),
    ("object", [16, 0, 0, 0]),
    ("odict_items", [24, 0, 0, 0]),
    ("odict_iterator", [64, 0, 0, 0]),
    ("odict_keys", [24, 0, 0, 0]),
    ("odict_values", [24, 0, 0, 0]),
    ("operator.attrgetter", [40, 0, 0, 0]),
    ("operator.itemgetter", [48, 0, 0, 0]),
    ("operator.methodcaller", [64, 0, 0, 0]),
    ("os.stat_result", [128, 8, 0, 0]),
    ("os.statvfs_result", [40, 8, 0, 0]),
    ("os.terminal_size", [32, 8, 0, 0]),
    ("pickle.PickleBuffer", [104, 0, 0, 96]),
    ("posix.DirEntry", [72, 0, 0, 0]),
    ("posix.ScandirIterator", [128, 0, 0, 0]),
    ("posix.times_result", [32, 8, 0, 0]),
    ("posix.uname_result", [32, 8, 0, 0]),
    ("posix.waitid_result", [32, 8, 0, 0]),
    ("property", [64, 0, 0, 0]),
    ("pwd.struct_passwd", [32, 8, 0, 0]),
    ("pyexpat.xmlparser", [88, 0, 0, 0]),
    ("range", [48, 0, 0, 0]),
    ("range_iterator", [40, 0, 0, 0]),
    ("re.Match", [88, 8, 0, 0]),
    ("re.Pattern", [96, 4, 0, 64]),
    ("resource.struct_rusage", [32, 8, 0, 0]),
    ("reversed", [32, 0, 0, 0]),
    ("select.kevent", [48, 0, 0, 0]),
    ("select.kqueue", [24, 0, 0, 0]),
    ("select.poll", [48, 0, 0, 0]),
    ("sentinel", [40, 0, 0, 0]),
    ("set", [200, 0, 0, 192]),
    ("set_iterator", [48, 0, 0, 0]),
    ("signal.ItimerError", [112, 0, 16, -32]),
    ("slice", [40, 0, 0, 0]),
    ("staticmethod", [32, 0, 24, 0]),
    ("str", [64, 0, 0, 0]),
    ("str_ascii_iterator", [32, 0, 0, 0]),
    ("str_iterator", [32, 0, 0, 0]),
    ("string.templatelib.Interpolation", [48, 0, 0, 0]),
    ("string.templatelib.Template", [32, 0, 0, 0]),
    ("string.templatelib.TemplateIter", [40, 0, 0, 0]),
    ("super", [40, 0, 0, 0]),
    ("sys.flags", [64, 8, 0, 0]),
    ("sys.float_info", [32, 8, 0, 0]),
    ("sys.hash_info", [32, 8, 0, 0]),
    ("sys.int_info", [32, 8, 0, 0]),
    ("sys.thread_info", [32, 8, 0, 0]),
    ("sys.version_info", [32, 8, 0, 0]),
    ("time.struct_time", [48, 8, 0, 0]),
    ("traceback", [40, 0, 0, 0]),
    ("tuple", [32, 8, 0, 0]),
    ("tuple_iterator", [32, 0, 0, 0]),
    ("type", [944, 40, 264, 368]),
    ("types.GenericAlias", [64, 0, 0, 40]),
    ("types.SimpleNamespace", [24, 0, 16, 0]),
    ("typing.ParamSpec", [56, 0, -1, -32]),
    ("typing.ParamSpecArgs", [24, 0, 0, -32]),
    ("typing.ParamSpecKwargs", [24, 0, 0, -32]),
    ("typing.TypeAliasType", [64, 0, 0, 0]),
    ("typing.TypeVar", [80, 0, -1, -32]),
    ("typing.TypeVarTuple", [56, 0, -1, -32]),
    ("typing.Union", [56, 0, 0, 48]),
    ("unicodedata.GraphemeBreakIterator", [64, 0, 0, 0]),
    ("unicodedata.Segment", [40, 0, 0, 0]),
    ("unicodedata.UCD", [40, 0, 0, 0]),
    ("values", [168, 0, 0, 0]),
    ("weakref.CallableProxyType", [64, 0, 0, 0]),
    ("weakref.ProxyType", [64, 0, 0, 0]),
    ("weakref.ReferenceType", [64, 0, 0, 0]),
    ("wrapper_descriptor", [56, 0, 0, 0]),
    ("zip", [48, 0, 0, 0]),
    ("zlib.Compress", [168, 0, 0, 0]),
    ("zlib.Decompress", [168, 0, 0, 0]),
    ("zlib._ZlibDecompressor", [184, 0, 0, 0]),
];

/// The [`CPYTHON_SIZES`] entry of `name`.
fn cpython_sizes(name: &str) -> Option<(i64, i64, i64, i64)> {
    let index = CPYTHON_SIZES
        .binary_search_by(|(entry, _)| entry.cmp(&name))
        .ok()?;
    let [basic, item, dict, weak] = CPYTHON_SIZES[index].1;
    Some((basic, item, dict, weak))
}

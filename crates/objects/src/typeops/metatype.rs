//! The methods and attributes of `type`: `__call__`, `__new__`, `__init__`, `__repr__`,
//! attribute hooks, `mro`, `__subclasses__`, `__dir__`, `__prepare__`, the instance and
//! subclass checks, and the class attributes (`__name__`, `__qualname__`, `__bases__`,
//! `__mro__`, `__module__`, `__doc__`, `__dict__`, `__abstractmethods__`, annotations, …).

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
    Text, add_subclass, builtin_doc, call_type, class, namespace, remove_subclass, sequence_list,
    type_getattr, type_setattr,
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
    MethodDef::getter("__base__", type_get_base),
    MethodDef::getter("__basicsize__", type_get_basicsize),
    MethodDef::getter("__itemsize__", type_get_itemsize),
    MethodDef::getter("__flags__", type_get_flags),
    MethodDef::getter("__dictoffset__", type_get_dictoffset),
    MethodDef::getter("__weakrefoffset__", type_get_weakrefoffset),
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
pub(super) fn type_module(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Option<Value>> {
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
    let ty = this_type(this);
    match Gc::<List>::downcast(ty.subclasses.get()) {
        Some(subclasses) => {
            let subclasses = subclasses.value(rt);
            sequence_list(rt, subclasses)
        }
        None => list::from_slice(rt, &[]),
    }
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
                "cannot delete '{name}' attribute of immutable type '{}'",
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
    let new_base = mro::best_base(rt, new_bases)?;
    let old_base = ty.base.get().unwrap_or_else(|| rt.ty(BuiltinType::Object));
    mro::check_compatible(rt, old_base, new_base, "__bases__")?;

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
            remove_subclass(rt, base, ty)?;
        }
    }
    for base in mro::bases_types(new_bases) {
        add_subclass(rt, base, ty)?;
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
    let Some(subclasses) = Gc::<List>::downcast(ty.subclasses.get()) else {
        return Ok(());
    };
    let subclasses = subclasses.value(rt);
    let snapshot = sequence_list(rt, subclasses)?;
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
    Ok(this_type(this)
        .base
        .get()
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

/// `cls.__module__ = module`.
fn type_set_module(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let ty = this_type(this);
    let value = special_value(rt, ty, value, "__module__")?;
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

/// `cls.__doc__`: a builtin's own docstring, else the namespace entry (bound if it is a
/// descriptor), else `None`.
fn type_get_doc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    if !ty.has_flags(TypeFlags::HEAP_TYPE)
        && let Some(builtin) = ty.builtin.get()
        && let Some(doc) = builtin_doc(builtin).doc
    {
        return string::from_str(rt, doc);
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
pub fn text_signature(name: &str, doc: &str) -> Option<String> {
    let name = name.rsplit('.').next().unwrap_or(name);
    let rest = doc.strip_prefix(name)?;
    if !rest.starts_with('(') {
        return None;
    }
    const END: &str = ")\n--\n\n";
    let mut offset = 0;
    while offset < rest.len() {
        let tail = &rest[offset..];
        if tail.starts_with(END) {
            return Some(rest[..=offset].to_owned());
        }
        if tail.starts_with("\n\n") {
            return None;
        }
        offset += tail.chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// An internal docstring without its `name(signature)\n--\n\n` header, which only
/// `__text_signature__` shows (CPython's `_PyType_GetDocFromInternalDoc`); the whole text
/// when it has no such header.
pub fn doc_without_signature<'a>(name: &str, doc: &'a str) -> &'a str {
    let Some(signature) = text_signature(name, doc) else {
        return doc;
    };
    let short = name.rsplit('.').next().unwrap_or(name);
    doc[short.len() + signature.len()..]
        .strip_prefix("\n--\n\n")
        .unwrap_or(doc)
}

/// `cls.__text_signature__`.
fn type_get_text_signature(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
    if !ty.has_flags(TypeFlags::HEAP_TYPE)
        && let Some(builtin) = ty.builtin.get()
    {
        return match builtin_doc(builtin).signature {
            Some(signature) => string::from_str(rt, signature),
            None => Ok(Value::NONE),
        };
    }
    let key = rt.name(Name::Doc);
    let doc = dict::lookup(rt, namespace(ty), key)?;
    let signature = doc
        .and_then(Gc::<Str>::downcast)
        .and_then(|doc| text_signature(&ty.display_name().to_string(), &doc.to_string()));
    match signature {
        Some(signature) => string::from_str(rt, &signature),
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
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__annotate__ returned non-dict of type '{}'",
                    rt.type_name(result)
                ),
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
    if let Some(value) = value {
        dict::setitem(rt, ns, cache, value)?;
    } else {
        if dict::lookup(rt, ns, cache)?.is_none() {
            let name = rt.name(Name::Annotations);
            return Err(rt.raise(Exc::AttributeError, name));
        }
        dict::delitem(rt, ns, cache)?;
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

/// `cls.__basicsize__`: the fixed size of instances (the `__dict__` excluded, as in
/// CPython, where it lives before the object).
fn type_get_basicsize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let layout = this_type(this).layout();
    let members = usize::from(layout.fields) - usize::from(layout.has_dict());
    let size = fields_offset(layout.basic_size as usize) + members * size_of::<Value>();
    int_value(rt, size as i64)
}

/// `cls.__itemsize__`.
fn type_get_itemsize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int_value(rt, mro::item_size(this_type(this)) as i64)
}

/// `cls.__flags__`, in CPython's bit assignment for the flags this runtime tracks.
fn type_get_flags(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = this_type(this);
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

/// `cls.__dictoffset__`: `-1` when instances have a `__dict__` (kept out of line, like
/// CPython's managed dicts), else `0`.
fn type_get_dictoffset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let offset = if mro::has_instance_dict(this_type(this)) {
        -1
    } else {
        0
    };
    int_value(rt, offset)
}

/// `cls.__weakrefoffset__`: CPython's managed-weakref offset (`-32`) when instances support
/// weak references, else `0`.
fn type_get_weakrefoffset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let offset = if mro::has_weakref(rt, this_type(this)) {
        -32
    } else {
        0
    };
    int_value(rt, offset)
}

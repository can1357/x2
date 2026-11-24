//! The methods of `object`, and the `__dict__`/`__weakref__` attributes of instances of
//! classes that add them.

use abi::{ObjKind, Value};

use crate::call::call_method_value;
use crate::dict;
use crate::error::{Exc, PyResult, Raised};
use crate::layout::{Gc, object_of};
use crate::mro;
use crate::names::{Name, Slot};
use crate::number::truthy;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::typeobj::{MethodDef, MethodKind, NativeFn, Type, TypeFlags};
use crate::{attribute, attrs, container, finalize, instance, int, repr};

use super::metatype::type_module;
use super::pickle;
use super::{Text, attribute_key, call_named, keyword_count, sequence_list};

/// The namespace of `object`.
pub static OBJECT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(object_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__init__", NativeFn::Keywords(object_init))
        .with_doc("Initialize self.  See help(type(self)) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(object_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__str__", NativeFn::NoArgs(object_str)).with_doc("Return str(self)."),
    MethodDef::method("__hash__", NativeFn::NoArgs(object_hash)).with_doc("Return hash(self)."),
    MethodDef::method("__eq__", NativeFn::OneArg(object_eq)).with_doc("Return self==value."),
    MethodDef::method("__ne__", NativeFn::OneArg(object_ne)).with_doc("Return self!=value."),
    MethodDef::method("__lt__", NativeFn::OneArg(object_unordered)).with_doc("Return self<value."),
    MethodDef::method("__le__", NativeFn::OneArg(object_unordered)).with_doc("Return self<=value."),
    MethodDef::method("__gt__", NativeFn::OneArg(object_unordered)).with_doc("Return self>value."),
    MethodDef::method("__ge__", NativeFn::OneArg(object_unordered)).with_doc("Return self>=value."),
    MethodDef::method("__format__", NativeFn::OneArg(object_format))
        .with_doc("Default object formatter.\n\nReturn str(self) if format_spec is empty. Raise TypeError otherwise."),
    MethodDef::method("__getattribute__", NativeFn::OneArg(object_getattribute))
        .with_doc("Return getattr(self, name)."),
    MethodDef::method("__setattr__", NativeFn::Positional { min: 2, max: 2, f: object_setattr })
        .with_doc("Implement setattr(self, name, value).")
        .as_intrinsic(crate::Intrinsic::ObjectSetattr),
    MethodDef::method("__delattr__", NativeFn::OneArg(object_delattr)).with_doc("Implement delattr(self, name)."),
    MethodDef::method("__dir__", NativeFn::NoArgs(object_dir)).with_doc("Default dir() implementation."),
    MethodDef::class_method("__init_subclass__", NativeFn::Keywords(object_init_subclass)).with_doc(
        "This method is called when a class is subclassed.\n\nThe default implementation does nothing. It may be\noverridden to extend subclasses.\n",
    ),
    MethodDef::class_method("__subclasshook__", NativeFn::OneArg(object_subclasshook)).with_doc(
        "Abstract classes can override this to customize issubclass().\n\nThis is invoked early on by abc.ABCMeta.__subclasscheck__().\nIt should return True, False or NotImplemented.  If it returns\nNotImplemented, the normal algorithm is used.  Otherwise, it\noverrides the normal algorithm (and the outcome is cached).\n",
    ),
    MethodDef::getset("__class__", object_get_class, object_set_class)
        .with_doc("the object's class"),
    MethodDef::method("__getstate__", NativeFn::NoArgs(pickle::object_getstate_method))
        .with_doc("Helper for pickle."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(pickle::object_reduce)).with_doc("Helper for pickle."),
    MethodDef::method("__reduce_ex__", NativeFn::OneArg(pickle::object_reduce_ex))
        .with_doc("Helper for pickle."),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(pickle::object_sizeof))
        .with_doc("Size of object in memory, in bytes."),
];

/// The class a `__new__`/class method receives as its receiver.
fn receiver_class(value: Value) -> Gc<Type> {
    Gc::<Type>::downcast(value).expect("the descriptor passes a class")
}

/// `object.__new__(cls, *args, **kwargs)`.
pub(super) fn object_new(
    rt: &mut Rt,
    cls: Value,
    args: &[Value],
    _kwnames: Value,
) -> PyResult<Value> {
    let cls = receiver_class(cls);
    let object = rt.ty(BuiltinType::Object);
    if !args.is_empty() {
        if cls.slot(Slot::New) != object.slot(Slot::New) {
            return Err(rt.raise(
                Exc::TypeError,
                "object.__new__() takes exactly one argument (the type to instantiate)",
            ));
        }
        if cls.slot(Slot::Init) == object.slot(Slot::Init) {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("{}() takes no arguments", cls.display_name()),
            ));
        }
    }
    if cls.has_flags(TypeFlags::ABSTRACT) {
        return Err(abstract_instantiation(rt, cls));
    }
    // A native type that inherits `object.__new__` allocates its payload here
    // (`super::set_native_allocator`).
    if cls.layout().kind != Some(ObjKind::Instance)
        && let Some(def) = super::native_allocator(cls)
        && let MethodKind::New(NativeFn::Keywords(allocate)) = def.kind
    {
        let class = cls.value(rt);
        return allocate(rt, class, &[], Value::NONE);
    }
    instance::new(rt, cls)
}

/// The `TypeError` for instantiating a class with abstract methods.
fn abstract_instantiation(rt: &mut Rt, cls: Gc<Type>) -> Raised {
    let message = (|| -> PyResult<String> {
        let key = rt.name(Name::AbstractMethods);
        let Some(methods) = dict::lookup(rt, super::namespace(cls), key)? else {
            return Err(rt.raise(Exc::AttributeError, key));
        };
        let sorted = sequence_list(rt, methods)?;
        call_named(rt, sorted, "sort", &[])?;
        let count = container::len(rt, sorted)?;
        let separator = string::from_str(rt, "', '")?;
        let joined = call_named(rt, separator, "join", &[sorted])?;
        Ok(format!(
            "Can't instantiate abstract class {} without an implementation for abstract method{} '{}'",
            cls.display_name(),
            if count > 1 { "s" } else { "" },
            Text(joined)
        ))
    })();
    match message {
        Ok(message) => rt.raise(Exc::TypeError, message),
        Err(raised) => raised,
    }
}

/// `object.__init__(self, *args, **kwargs)`.
fn object_init(rt: &mut Rt, this: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    if args.is_empty() {
        return Ok(Value::NONE);
    }
    let ty = rt.type_of(this);
    let object = rt.ty(BuiltinType::Object);
    if ty.slot(Slot::Init) != object.slot(Slot::Init) {
        return Err(rt.raise(
            Exc::TypeError,
            "object.__init__() takes exactly one argument (the instance to initialize)",
        ));
    }
    if ty.slot(Slot::New) == object.slot(Slot::New) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{}.__init__() takes exactly one argument (the instance to initialize)",
                ty.display_name()
            ),
        ));
    }
    Ok(Value::NONE)
}

/// `object.__repr__`: `<module.Qualname object at 0x…>`, without the module for builtins.
fn object_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = rt.type_of(this);
    let address = this.id();
    let module = type_module(rt, ty)?.filter(|&module| Gc::<Str>::downcast(module).is_some());
    let text = match module {
        Some(module) if !is_builtins(rt, module) => {
            format!(
                "<{}.{} object at {address:#x}>",
                Text(module),
                Text(ty.qualname.get())
            )
        }
        _ => format!("<{} object at {address:#x}>", ty.display_name()),
    };
    string::from_str(rt, &text)
}

/// True when `module` is a `str` equal to `"builtins"`.
pub(super) fn is_builtins(rt: &Rt, module: Value) -> bool {
    match (
        Gc::<Str>::downcast(module),
        Gc::<Str>::downcast(rt.name(Name::BuiltinsModule)),
    ) {
        (Some(module), Some(builtins)) => string::eq(module, builtins),
        _ => false,
    }
}

/// `object.__str__`: `repr(self)`.
fn object_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    repr::repr(rt, this)
}

/// `object.__hash__`: the identity hash (CPython's `_Py_HashPointer`).
fn object_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let rotated = (this.id() as u64).rotate_right(4) as i64;
    int::from_i64(rt, if rotated == -1 { -2 } else { rotated })
}

/// `object.__eq__`: `True` for the same object, else `NotImplemented`.
fn object_eq(_rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    Ok(if this == other {
        Value::TRUE
    } else {
        Value::NOT_IMPLEMENTED
    })
}

/// `object.__ne__`: the inverse of `type(self).__eq__(self, other)` unless that is
/// `NotImplemented`.
fn object_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(eq) = rt.type_of(this).slot(Slot::Eq) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    let result = call_method_value(rt, eq, this, &[other], Value::NONE)?;
    if result.is_not_implemented() {
        return Ok(result);
    }
    Ok(Value::from_bool(!truthy(rt, result)?))
}

/// `object.__lt__`, `__le__`, `__gt__`, `__ge__`: `NotImplemented`.
const fn object_unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

/// `object.__format__(spec)`: `str(self)` for an empty spec.
fn object_format(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    let Some(spec_text) = Gc::<Str>::downcast(spec) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "__format__() argument must be str, not {}",
                rt.arg_type_name(spec)
            ),
        ));
    };
    if string::len(spec_text) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "unsupported format string passed to {}.__format__",
                rt.type_name(this)
            ),
        ));
    }
    repr::to_str(rt, this)
}

/// `object.__getattribute__(name)`.
fn object_getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    attribute_key(rt, name)?;
    if let Some(value) = attrs::generic_getattr(rt, this, name)? {
        Ok(value)
    } else {
        let message = format!(
            "'{}' object has no attribute '{}'",
            rt.type_name(this),
            Text(name)
        );
        Err(attrs::attribute_error(rt, this, name, message))
    }
}

/// CPython's `hackcheck`: `object.__setattr__`/`__delattr__` must not bypass the
/// metaclass's own hook on a class.
fn reject_class_receiver(rt: &mut Rt, this: Value, method: &str) -> PyResult<()> {
    if Gc::<Type>::downcast(this).is_none() {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!("can't apply this {method} to {} object", rt.type_name(this)),
    ))
}

/// `object.__setattr__(name, value)`.
fn object_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    reject_class_receiver(rt, this, "__setattr__")?;
    attribute_key(rt, args[0])?;
    attrs::generic_setattr(rt, this, args[0], Some(args[1]))?;
    Ok(Value::NONE)
}

/// `object.__delattr__(name)`.
fn object_delattr(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    reject_class_receiver(rt, this, "__delattr__")?;
    attribute_key(rt, name)?;
    attrs::generic_setattr(rt, this, name, None)?;
    Ok(Value::NONE)
}

/// `object.__dir__()`: the instance `__dict__`'s keys and every attribute name of the class
/// and its bases, as a list.
fn object_dir(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let dict_name = rt.name(Name::Dict);
    let names = match attribute::getattr_opt(rt, this, dict_name)? {
        Some(own) if rt.has_type_flags(own, TypeFlags::DICT_SUBCLASS) => {
            let copy = dict::new(rt)?;
            call_named(rt, copy, "update", &[own])?;
            copy
        }
        _ => dict::new(rt)?,
    };
    let class_name = rt.name(Name::Class);
    if let Some(class) = attribute::getattr_opt(rt, this, class_name)? {
        merge_class_dict(rt, names, class)?;
    }
    sequence_list(rt, names)
}

/// Adds the names in `cls.__dict__` and, recursively, those of `cls.__bases__` to the dict
/// `names` (CPython's `merge_class_dict`).
pub(super) fn merge_class_dict(rt: &mut Rt, names: Value, cls: Value) -> PyResult<()> {
    rt.check_native_stack(" while getting the attribute names of a class")?;
    let dict_name = rt.name(Name::Dict);
    if let Some(class_dict) = attribute::getattr_opt(rt, cls, dict_name)? {
        call_named(rt, names, "update", &[class_dict])?;
    }
    let bases_name = rt.name(Name::Bases);
    let Some(bases) = attribute::getattr_opt(rt, cls, bases_name)? else {
        return Ok(());
    };
    let count = container::len(rt, bases)?;
    for index in 0..count {
        let position = int::from_i64(rt, index as i64)?;
        let base = container::getitem(rt, bases, position)?;
        merge_class_dict(rt, names, base)?;
    }
    Ok(())
}

/// `object.__init_subclass__(cls)`: accepts no arguments.
fn object_init_subclass(
    rt: &mut Rt,
    cls: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let keywords = keyword_count(kwnames);
    let qualname = Text(receiver_class(cls).qualname.get());
    if keywords != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{qualname}.__init_subclass__() takes no keyword arguments"),
        ));
    }
    if !args.is_empty() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{qualname}.__init_subclass__() takes no arguments ({} given)",
                args.len()
            ),
        ));
    }
    Ok(Value::NONE)
}

/// `object.__subclasshook__(cls, subclass)`: `NotImplemented`.
const fn object_subclasshook(_rt: &mut Rt, _cls: Value, _subclass: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

/// `obj.__class__`.
fn object_get_class(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(rt.type_of(this).value(rt))
}

/// `obj.__class__ = cls`: only between mutable classes (or module subclasses) with the same
/// instance layout.
fn object_set_class(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete __class__ attribute"));
    };
    let Some(new) = Gc::<Type>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "__class__ must be set to a class, not '{}' object",
                rt.type_name(value)
            ),
        ));
    };
    let old = rt.type_of(this);
    let module = rt.ty(BuiltinType::Module);
    let both_modules = mro::is_subtype(new, module) && mro::is_subtype(old, module);
    if !both_modules && (new.has_flags(TypeFlags::IMMUTABLE) || old.has_flags(TypeFlags::IMMUTABLE))
    {
        return Err(rt.raise(
            Exc::TypeError,
            "__class__ assignment only supported for mutable types or ModuleType subclasses",
        ));
    }
    // A JS class may receive an instance before allocating one itself. Compare the
    // final storage layout, not the undecided trailing-dict layout.
    if crate::instance::has_inline_dict(old.layout())
        && !new.js_prototype.get().is_unbound()
        && new.inline_capacity().is_none()
    {
        crate::instance::capacity(rt, new);
    }
    mro::check_compatible(rt, old, new, "__class__")?;
    attrs::materialize_inline(rt, this)?;
    let Some(header) = object_of(this) else {
        return Err(rt.raise(Exc::TypeError, "__class__ assignment on an immediate value"));
    };
    rt.barrier_object(header);
    // SAFETY: `header` is a live heap object (held by `this`); `check_compatible` verified
    // that the new type's instance layout equals the old one, so the object's family,
    // fields and size stay consistent; no reference to the header is live.
    unsafe { (*header.as_ptr()).set_ty(new.as_ptr().cast()) };
    finalize::class_assigned(rt, this, new);
    Ok(())
}

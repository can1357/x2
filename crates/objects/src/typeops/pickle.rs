//! The pickling protocol of `object` (CPython 3.14's `Objects/typeobject.c`):
//! `object.__getstate__`, `object.__reduce__`, `object.__reduce_ex__(protocol)`, and the
//! allocation size `object.__sizeof__` reports.
//!
//! Protocols below 2 go through `copyreg._reduce_ex`; protocol 2 and later build
//! `(copyreg.__newobj__ | copyreg.__newobj_ex__, args, state, listitems, dictitems)` from
//! `__getnewargs_ex__` / `__getnewargs__`. `copyreg` is imported through the runtime's
//! import hook ([`Rt::import_module`]), since this crate cannot import modules itself.
//!
//! **"cannot pickle 'X' object".** Without `__getnewargs__`, an object whose instances keep
//! native state beyond a `__dict__` and `__slots__` members cannot be pickled by default.
//! CPython decides it by comparing `tp_basicsize` with `object`'s plus the dict, weakref and
//! slot pointers; the equivalent here is the instance layout: anything but an
//! `Instance`-family object of `object`'s size whose fields are exactly its `__dict__` and its
//! slot members has native state (`itertools.count`, `property`, `staticmethod`, functions).

use core::ptr;

use abi::{ObjKind, Value};

use crate::call::call;
use crate::descr::NativeFunction;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult, Raised};
use crate::instance::Instance;
use crate::layout::{Gc, fields_offset, object_of};
use crate::list::{self, List};
use crate::mro;
use crate::names::{Name, Slot};
use crate::number;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::slots;
use crate::tuple::{self, Tuple};
use crate::typeobj::{MethodDef, Type, TypeFlags};
use crate::{attribute, attrs, container, int, intern};

use super::{OBJECT_METHODS, call_named, instantiation_disallowed};

/// `copyreg.<name>`.
fn copyreg_attribute(rt: &mut Rt, name: &'static str) -> PyResult<Value> {
    let copyreg = rt.import_module("copyreg")?;
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, copyreg, key)
}

/// `TypeError: cannot pickle 'X' object`.
fn cannot_pickle(rt: &mut Rt, ty: Gc<Type>) -> Raised {
    rt.raise(
        Exc::TypeError,
        format_args!("cannot pickle '{}' object", ty.display_name()),
    )
}

/// `object.__getstate__()`: the default state, never failing for native state.
pub(super) fn object_getstate_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    getstate_default(rt, this, false)
}

/// `object.__reduce__()`: `copyreg._reduce_ex(self, 0)`.
pub(super) fn object_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    common_reduce(rt, this, 0)
}

/// `object.__reduce_ex__(protocol)`: an overriding `__reduce__` of the class wins;
/// otherwise the default reduction for `protocol`.
pub(super) fn object_reduce_ex(rt: &mut Rt, this: Value, protocol: Value) -> PyResult<Value> {
    let protocol = number::index(rt, protocol)?;
    let Some(protocol) = int::to_i64(protocol).and_then(|value| i32::try_from(value).ok()) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int",
        ));
    };
    let reduce_name = rt.name(Name::Reduce);
    if let Some(reduce) = attribute::getattr_opt(rt, this, reduce_name)? {
        let class = rt.type_of(this).value(rt);
        let class_reduce = attribute::getattr(rt, class, reduce_name)?;
        let object_reduce = mro::lookup_name(rt, rt.ty(BuiltinType::Object), Name::Reduce);
        if Some(class_reduce) != object_reduce {
            return call(rt, reduce, &[], Value::NONE);
        }
    }
    common_reduce(rt, this, protocol)
}

/// CPython's `_common_reduce`.
fn common_reduce(rt: &mut Rt, obj: Value, protocol: i32) -> PyResult<Value> {
    if protocol >= 2 {
        return reduce_newobj(rt, obj);
    }
    let reduce_ex = copyreg_attribute(rt, "_reduce_ex")?;
    let protocol = Value::int(i64::from(protocol)).expect("a C int fits an immediate");
    call(rt, reduce_ex, &[obj, protocol], Value::NONE)
}

/// The arguments `__new__` needs to recreate `obj`: `(args, kwargs)` from
/// `__getnewargs_ex__`, `(args, None)` from `__getnewargs__`, or `None` when it has neither
/// (CPython's `_PyObject_GetNewArguments`).
fn new_arguments(rt: &mut Rt, obj: Value) -> PyResult<Option<(Value, Option<Value>)>> {
    if let Some(getnewargs_ex) = slots::lookup_special(rt, obj, Name::GetNewArgsEx)? {
        let result = call(rt, getnewargs_ex, &[], Value::NONE)?;
        let Some(pair) = Gc::<Tuple>::downcast(result) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__getnewargs_ex__ should return a tuple, not '{}'",
                    rt.type_name(result)
                ),
            ));
        };
        if tuple::len(pair) != 2 {
            return Err(rt.raise(
                Exc::ValueError,
                format_args!(
                    "__getnewargs_ex__ should return a tuple of length 2, not {}",
                    tuple::len(pair)
                ),
            ));
        }
        let (args, kwargs) = (tuple::item(pair, 0), tuple::item(pair, 1));
        if Gc::<Tuple>::downcast(args).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "first item of the tuple returned by __getnewargs_ex__ must be a tuple, not '{}'",
                    rt.type_name(args)
                ),
            ));
        }
        if !rt.has_type_flags(kwargs, TypeFlags::DICT_SUBCLASS) {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "second item of the tuple returned by __getnewargs_ex__ must be a dict, not '{}'",
                    rt.type_name(kwargs)
                ),
            ));
        }
        return Ok(Some((args, Some(kwargs))));
    }
    if let Some(getnewargs) = slots::lookup_special(rt, obj, Name::GetNewArgs)? {
        let args = call(rt, getnewargs, &[], Value::NONE)?;
        if Gc::<Tuple>::downcast(args).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "__getnewargs__ should return a tuple, not '{}'",
                    rt.type_name(args)
                ),
            ));
        }
        return Ok(Some((args, None)));
    }
    Ok(None)
}

/// CPython's `reduce_newobj`: the protocol-2 reduction.
fn reduce_newobj(rt: &mut Rt, obj: Value) -> PyResult<Value> {
    let ty = rt.type_of(obj);
    if ty.slot(Slot::New).is_none() || instantiation_disallowed(rt, ty) {
        return Err(cannot_pickle(rt, ty));
    }
    let arguments = new_arguments(rt, obj)?;
    let class = ty.value(rt);
    let has_args = arguments.is_some();
    let (newobj, newargs) = match arguments {
        Some((args, Some(kwargs))) if dict_is_nonempty(kwargs) => {
            let newobj = copyreg_attribute(rt, "__newobj_ex__")?;
            (newobj, tuple::from_slice(rt, &[class, args, kwargs])?)
        }
        arguments => {
            let newobj = copyreg_attribute(rt, "__newobj__")?;
            let args = arguments.and_then(|(args, _)| Gc::<Tuple>::downcast(args));
            let count = args.map_or(0, tuple::len);
            let mut items = Vec::with_capacity(count + 1);
            items.push(class);
            // The items come from `args`, a tuple held on this frame; nothing allocates
            // until they are copied into the new tuple (G1).
            if let Some(args) = args {
                items.extend((0..count).map(|index| tuple::item(args, index)));
            }
            (newobj, tuple::from_slice(rt, &items)?)
        }
    };
    let is_list = rt.has_type_flags(obj, TypeFlags::LIST_SUBCLASS);
    let is_dict = rt.has_type_flags(obj, TypeFlags::DICT_SUBCLASS);
    let state = object_getstate(rt, obj, !(has_args || is_list || is_dict))?;
    let list_items = if is_list {
        container::iter(rt, obj)?
    } else {
        Value::NONE
    };
    let dict_items = if is_dict {
        let items_name = rt.name(Name::Items);
        let items = attribute::getattr(rt, obj, items_name)?;
        let items = call(rt, items, &[], Value::NONE)?;
        container::iter(rt, items)?
    } else {
        Value::NONE
    };
    tuple::from_slice(rt, &[newobj, newargs, state, list_items, dict_items])
}

/// True when `value` is a dict with at least one entry.
fn dict_is_nonempty(value: Value) -> bool {
    Gc::<Dict>::downcast(value).is_some_and(|map| dict::len(map) != 0)
}

/// The definition of `object.__getstate__` in [`OBJECT_METHODS`].
fn object_getstate_def() -> Option<&'static MethodDef> {
    OBJECT_METHODS.iter().find(|def| def.name == "__getstate__")
}

/// CPython's `object_getstate`: `obj.__getstate__()`, except that the default
/// `object.__getstate__` bound to `obj` gets `required`.
pub fn object_getstate(rt: &mut Rt, obj: Value, required: bool) -> PyResult<Value> {
    let name = rt.name(Name::GetState);
    let getstate = attribute::getattr(rt, obj, name)?;
    let is_default = Gc::<NativeFunction>::downcast(getstate).is_some_and(|function| {
        rt.is_exact(getstate, BuiltinType::BuiltinFunction)
            && function.bound() == obj
            && object_getstate_def().is_some_and(|def| ptr::eq(function.def(), def))
    });
    if is_default {
        return getstate_default(rt, obj, required);
    }
    call(rt, getstate, &[], Value::NONE)
}

/// `cls.__slotnames__`, computed and cached by `copyreg._slotnames` when the class has none
/// in its own namespace (CPython's `_PyType_GetSlotNames`): a list of (mangled) member
/// names, or `None`.
fn slot_names(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let key = intern::intern_static(rt, "__slotnames__")?;
    let cached = match Gc::<Dict>::downcast(ty.dict.get()) {
        Some(namespace) => dict::lookup(rt, namespace, key)?,
        None => None,
    };
    if let Some(names) = cached {
        if names.is_none() || rt.has_type_flags(names, TypeFlags::LIST_SUBCLASS) {
            return Ok(names);
        }
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{}.__slotnames__ should be a list or None, not {}",
                ty.display_name(),
                rt.type_name(names)
            ),
        ));
    }
    let compute = copyreg_attribute(rt, "_slotnames")?;
    let class = ty.value(rt);
    let names = call(rt, compute, &[class], Value::NONE)?;
    if names.is_none() || rt.has_type_flags(names, TypeFlags::LIST_SUBCLASS) {
        return Ok(names);
    }
    Err(rt.raise(
        Exc::TypeError,
        "copyreg._slotnames didn't return a list or None",
    ))
}

/// True when instances of `ty` keep native state beyond a `__dict__` and `slot_count`
/// `__slots__` members (the layout form of CPython's `tp_basicsize` check).
fn has_native_state(ty: Gc<Type>, slot_count: usize) -> bool {
    let layout = ty.layout();
    let plain_family = layout.kind == Some(ObjKind::Instance)
        && layout.basic_size as usize == size_of::<Instance>();
    let expected = usize::from(layout.has_dict()) + slot_count;
    !plain_family || usize::from(layout.fields) > expected
}

/// CPython's `object_getstate_default`: `None` without state, else the instance dict, or
/// `(dict or None, slots)` when `__slots__` members are set. With `required`, objects with
/// native state cannot be pickled.
fn getstate_default(rt: &mut Rt, obj: Value, required: bool) -> PyResult<Value> {
    let ty = rt.type_of(obj);
    if required && mro::item_size(ty) != 0 {
        return Err(cannot_pickle(rt, ty));
    }
    let mut state = instance_state(rt, obj)?;
    let names = slot_names(rt, ty)?;
    let names = Gc::<List>::downcast(names);
    if required && has_native_state(ty, names.map_or(0, list::len)) {
        return Err(cannot_pickle(rt, ty));
    }
    let Some(names) = names else {
        return Ok(state);
    };
    if list::len(names) == 0 {
        return Ok(state);
    }
    let slots = dict::new(rt)?;
    let slots_map = Gc::<Dict>::downcast(slots).expect("dict::new returns a dict");
    let mut index = 0;
    // `__getattr__`-like code may change the list while this runs, so it is re-read on
    // every step (§7).
    while let Some(name) = list::item_at(names, index) {
        if let Some(value) = attribute::getattr_opt(rt, obj, name)? {
            dict::setitem(rt, slots_map, name, value)?;
        }
        index += 1;
    }
    if dict::len(slots_map) != 0 {
        state = tuple::from_slice(rt, &[state, slots])?;
    }
    Ok(state)
}

/// The instance-dict part of the default state: the instance dict itself when it has
/// entries (a copy for a class, whose namespace only changes through `type.__setattr__`),
/// else `None`.
fn instance_state(rt: &mut Rt, obj: Value) -> PyResult<Value> {
    let Some(namespace) = attrs::state_dict(rt, obj)? else {
        return Ok(Value::NONE);
    };
    if dict::len(namespace) == 0 {
        return Ok(Value::NONE);
    }
    if Gc::<Type>::downcast(obj).is_some() {
        let copy = dict::new(rt)?;
        let source = namespace.value(rt);
        call_named(rt, copy, "update", &[source])?;
        return Ok(copy);
    }
    Ok(namespace.value(rt))
}

/// `object.__sizeof__()`: the bytes of the object's heap allocation (content and trailing
/// fields); the size of a `Value` for immediates. Containers that own out-of-line buffers
/// add those in their own `__sizeof__`.
pub(super) fn object_sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, allocation_size(rt, this) as i64)
}

/// The bytes of `value`'s heap allocation: content plus trailing fields; `size_of::<Value>()`
/// for an immediate.
pub fn allocation_size(rt: &Rt, value: Value) -> usize {
    let Some(object) = object_of(value) else {
        return size_of::<Value>();
    };
    // SAFETY: a heap value points at a live object with an initialised header.
    let family = unsafe { object.as_ref() }.kind();
    let Some(size) = rt.shared.get().content_sizes[family as usize] else {
        return size_of::<Value>();
    };
    // SAFETY: `size` is the registered content-size function of the object's family.
    let content = unsafe { size(object) };
    let fields = rt.fields(value).map_or(0, |fields| fields.len());
    // SAFETY: registered with the content-size function, for the same family.
    let tail = rt.shared.get().tail_sizes[family as usize].map_or(0, |size| unsafe { size(object) });
    fields_offset(content) + fields * size_of::<Value>() + tail
}

/// The reduction of a native descriptor or bound method: `(getattr, (owner, name))`.
pub fn getattr_reduction(rt: &mut Rt, owner: Value, name: Value) -> PyResult<Value> {
    let builtins = rt.import_module("builtins")?;
    let key = intern::intern_static(rt, "getattr")?;
    let getattr = attribute::getattr(rt, builtins, key)?;
    let args = tuple::from_slice(rt, &[owner, name])?;
    tuple::from_slice(rt, &[getattr, args])
}

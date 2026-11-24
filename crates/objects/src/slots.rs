//! The special-method slot table and the flags derived from it, kept correct across every
//! change to a type, and the descriptor and special-method lookups built on it.
//!
//! A slot holds what an MRO lookup of its dunder finds (contract §5.2). [`refresh`] recomputes
//! the table of one type; [`type_modified`] is CPython's `PyType_Modified` plus
//! `update_slot`: it gives the type and every subclass, recursively, a fresh version tag and
//! refreshes the slots that may have changed, so caches guarded by a version and code reading
//! slots or flags always see the current class attributes.

use abi::Value;

use crate::call::call_method_value;
use crate::descr;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult};
use crate::finalize;
use crate::layout::Gc;
use crate::mro;
use crate::names::{Name, Slot};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::Str;
use crate::tuple::Tuple;
use crate::typeobj::{MethodKind, Type, TypeFlags};

/// The flags [`derive_flags`] computes from the slot table.
const DERIVED: TypeFlags = TypeFlags::HAS_GETATTR
    .union(TypeFlags::CUSTOM_GETATTRIBUTE)
    .union(TypeFlags::CUSTOM_SETATTR)
    .union(TypeFlags::DESCRIPTOR)
    .union(TypeFlags::DATA_DESCRIPTOR)
    .union(TypeFlags::HAS_FINALIZER);

/// What changed about a type, deciding how much [`type_modified`] recomputes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Change {
    /// A class attribute that is not a special method: only versions change.
    Attribute,
    /// The class attribute behind one slot.
    Slot(Slot),
    /// The MRO or bases: every slot of every subclass.
    Hierarchy,
}

#[inline]
fn namespace_slot(key: Gc<Str>) -> Option<Slot> {
    if crate::string::is_interned(key) {
        return key.interned_slot();
    }
    // type(name, bases, mapping) can supply fresh dunder strings.
    let bytes = key.narrow()?;
    if !bytes.starts_with(b"__") {
        return None;
    }
    Slot::from_dunder(core::str::from_utf8(bytes).ok()?)
}

/// Recomputes every slot of `ty` from its MRO and the flags derived from them.
pub fn refresh(rt: &Rt, ty: Gc<Type>) {
    let mut table = [Value::MISSING; Slot::COUNT];
    for class in mro::mro_types(ty) {
        let Some(namespace) = Gc::<Dict>::downcast(class.dict.get()) else {
            continue;
        };
        if dict::has_only_exact_str_keys(&namespace) {
            // Walk the keys that exist instead of probing every dunder at every MRO level.
            let mut cursor = 0;
            while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
                if let Some(key) = Gc::<Str>::exact(key)
                    && let Some(slot) = namespace_slot(key)
                    && table[slot as usize].is_missing()
                {
                    table[slot as usize] = value;
                }
            }
        } else {
            // String subclasses can have unconventional hashes or multiple keys with
            // identical text. Let the normal namespace probe decide which key wins.
            for &slot in Slot::ALL {
                if table[slot as usize].is_missing()
                    && let Some(name) = Gc::<Str>::downcast(rt.name(slot.name()))
                    && let Some(value) = dict::get_str(namespace, name)
                {
                    table[slot as usize] = value;
                }
            }
        }
    }
    table[Slot::New as usize] = resolve_new(rt, ty, table[Slot::New as usize]);
    for (&slot, value) in Slot::ALL.iter().zip(table) {
        let cell = &ty.slots[slot as usize];
        if cell.get() != value {
            if value.is_heap() {
                ty.set_slot(rt, slot, value);
            } else {
                cell.set_immediate(value);
            }
        }
    }
    derive_flags(rt, ty);
}

fn refresh_slot(rt: &Rt, ty: Gc<Type>, slot: Slot) {
    let found = mro::lookup_name(rt, ty, slot.name()).unwrap_or(Value::MISSING);
    let value = if slot == Slot::New {
        resolve_new(rt, ty, found)
    } else {
        found
    };
    ty.set_slot(rt, slot, value);
}

/// A heap class whose `__new__` lookup finds a builtin `__new__` inherited from a base
/// keeps its `__base__`'s slot instead, as CPython's `update_one_slot` keeps the inherited
/// `tp_new` for a `tp_new_wrapper`: the builtin found may belong to a base other than the
/// one that lays out the instances (`class C(UnicodeError, OSError)` allocates with
/// `OSError.__new__`). A `__new__` in the class's own namespace, or a `__base__` without a
/// `__new__` slot, keeps what the lookup found.
///
/// The result reads `__base__`'s slot, so it holds once that slot is current: a new class is
/// refreshed after its existing bases, and [`type_modified`] refreshes a class before its
/// subclasses, revisiting each subclass after every refreshed base it lists under.
fn resolve_new(rt: &Rt, ty: Gc<Type>, found: Value) -> Value {
    if ty.has_flags(TypeFlags::HEAP_TYPE)
        && let Some(base) = ty.base.get()
        && let Some(inherited) = base.slot(Slot::New)
        && descr::native_def(found).is_some_and(|def| matches!(def.kind, MethodKind::New(_)))
        && let Some(name) = Gc::<Str>::downcast(rt.name(Name::New))
        && mro::own_attribute(ty, name).is_none()
    {
        return inherited;
    }
    found
}

/// Sets the slot-derived flags of `ty` (contract §5.1) from its current slot table.
pub fn derive_flags(rt: &Rt, ty: Gc<Type>) {
    let object = rt.ty(BuiltinType::Object);
    let mut flags = ty.flags().without(DERIVED);
    let mut add = |condition: bool, flag: TypeFlags| {
        if condition {
            flags = flags.union(flag);
        }
    };
    add(ty.slot(Slot::GetAttr).is_some(), TypeFlags::HAS_GETATTR);
    add(
        ty.slot(Slot::GetAttribute) != object.slot(Slot::GetAttribute),
        TypeFlags::CUSTOM_GETATTRIBUTE,
    );
    add(
        ty.slot(Slot::SetAttr) != object.slot(Slot::SetAttr)
            || ty.slot(Slot::DelAttr) != object.slot(Slot::DelAttr),
        TypeFlags::CUSTOM_SETATTR,
    );
    add(ty.slot(Slot::Get).is_some(), TypeFlags::DESCRIPTOR);
    add(
        ty.slot(Slot::Set).is_some() || ty.slot(Slot::Delete).is_some(),
        TypeFlags::DATA_DESCRIPTOR,
    );
    add(ty.slot(Slot::Del).is_some(), TypeFlags::HAS_FINALIZER);
    ty.flags.set(flags);
}

/// The slot whose dunder is the interned string `name`, if any.
pub fn slot_named(name: Value) -> Option<Slot> {
    Gc::<Str>::exact(name)?.interned_slot()
}

/// Records that `ty` changed: assigns fresh versions to `ty` and all its subclasses,
/// recursively, and refreshes the slots `change` may have affected.
pub fn type_modified(rt: &mut Rt, ty: Gc<Type>, change: Change) -> PyResult<()> {
    rt.check_native_stack(" while updating a class hierarchy")?;
    let version = fresh_version(rt, ty);
    ty.version.set(version);
    rt.jit_dep_changed(ty.header_ptr());
    let had_finalizer = ty.has_flags(TypeFlags::HAS_FINALIZER);
    let previous_del = ty.slot(Slot::Del);
    match change {
        Change::Attribute => {}
        Change::Slot(slot) => {
            refresh_slot(rt, ty, slot);
            derive_flags(rt, ty);
        }
        Change::Hierarchy => refresh(rt, ty),
    }
    if !had_finalizer && ty.has_flags(TypeFlags::HAS_FINALIZER) {
        finalize::register_instances(rt, ty);
    } else if previous_del != ty.slot(Slot::Del)
        && previous_del.and_then(descr::native_def).is_some()
    {
        rt.heap_mut().invalidate_inert_finalizers(ty.header_ptr());
    }
    let mut index = 0;
    // Nothing here runs Python code or adds a subclass, so positions in the row are stable
    // (a collection only clears entries).
    while index < rt.shared.get_mut().subclasses.row_len(ty) {
        if let Some(subclass) = rt.shared.get_mut().subclasses.get(ty, index) {
            type_modified(rt, subclass, change)?;
        }
        index += 1;
    }
    Ok(())
}

/// A fresh version tag for `ty`, or 0 (uncacheable) where CPython's `type_mro_modified`
/// clears the tag.
///
/// That is when the metaclass overrides `mro()`, or a class in the MRO or the bases is
/// uncacheable. A class that appears only in a custom MRO does not list `ty` among its
/// subclasses, so its changes never reach `ty`'s version (gh-127773); being uncacheable
/// carries over to every subclass.
pub fn fresh_version(rt: &mut Rt, ty: Gc<Type>) -> u32 {
    if version_tag_allowed(rt, ty) {
        rt.new_type_version()
    } else {
        0
    }
}

/// See [`fresh_version`]. Runs no Python code (plain MRO lookups of `mro`).
fn version_tag_allowed(rt: &Rt, ty: Gc<Type>) -> bool {
    let metatype = ty.ty();
    let type_type = rt.ty(BuiltinType::Type);
    if metatype != type_type
        && mro::lookup_name(rt, metatype, Name::MroMethod)
            != mro::lookup_name(rt, type_type, Name::MroMethod)
    {
        return false;
    }
    let cacheable = |class: Gc<Type>| class == ty || class.version.get() != 0;
    mro::mro_types(ty).all(cacheable)
        && Gc::<Tuple>::downcast(ty.bases.get())
            .is_none_or(|bases| mro::bases_types(bases).all(cacheable))
}

/// A list index as an int value.
pub(crate) const fn index_value(index: usize) -> Value {
    Value::int(index as i64).expect("list indices fit an immediate int")
}

/// Invokes a descriptor’s `__get__` method.
///
/// `type(descriptor).__get__(descriptor, instance, owner)`; `instance` is `None` for an
/// attribute found on the class itself. Builtin descriptor types run natively, so a `None`
/// *object* stays distinct from no object; other `__get__` methods receive `None` for both.
pub fn descr_get(
    rt: &mut Rt,
    descriptor: Value,
    instance: Option<Value>,
    owner: Value,
) -> PyResult<Value> {
    if let Some(result) = descr::native_get(rt, descriptor, instance, owner)? {
        return Ok(result);
    }
    match rt.type_of(descriptor).slot(Slot::Get) {
        Some(get) => {
            let instance = instance.unwrap_or(Value::NONE);
            call_method_value(rt, get, descriptor, &[instance, owner], Value::NONE)
        }
        None => Ok(descriptor),
    }
}

/// `type(descriptor).__set__(descriptor, instance, value)`, or `__delete__(descriptor,
/// instance)` when `value` is `None` (CPython's `tp_descr_set`).
pub fn descr_set(
    rt: &mut Rt,
    descriptor: Value,
    instance: Value,
    value: Option<Value>,
) -> PyResult<()> {
    let ty = rt.type_of(descriptor);
    let (slot, result) = match value {
        Some(value) => (
            Slot::Set,
            ty.slot(Slot::Set).map(|set| (set, [instance, value])),
        ),
        None => (
            Slot::Delete,
            ty.slot(Slot::Delete)
                .map(|delete| (delete, [instance, Value::NONE])),
        ),
    };
    let Some((method, args)) = result else {
        let name = rt.name(slot.name());
        return Err(rt.raise(Exc::AttributeError, name));
    };
    let count = if value.is_some() { 2 } else { 1 };
    call_method_value(rt, method, descriptor, &args[..count], Value::NONE).map(drop)
}

/// True when `value` is a data descriptor (its type defines `__set__` or `__delete__`).
pub fn is_data_descriptor(rt: &Rt, value: Value) -> bool {
    rt.has_type_flags(value, TypeFlags::DATA_DESCRIPTOR)
}

/// True when `value`'s type defines `__get__`.
pub fn is_descriptor(rt: &Rt, value: Value) -> bool {
    rt.has_type_flags(value, TypeFlags::DESCRIPTOR)
}

/// `_PyObject_LookupSpecial`: the special method `name` of `type(obj)`, bound to `obj`
/// through its `__get__` if it has one; `None` when the type lacks it.
pub fn lookup_special(rt: &mut Rt, obj: Value, name: Name) -> PyResult<Option<Value>> {
    let ty = rt.type_of(obj);
    let Some(found) = mro::lookup_name(rt, ty, name) else {
        return Ok(None);
    };
    if is_descriptor(rt, found) {
        let owner = ty.value(rt);
        return descr_get(rt, found, Some(obj), owner).map(Some);
    }
    Ok(Some(found))
}

/// A special method that is an exact Python function (objects-api §16.4).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PythonSlot {
    /// Guard: `type(obj).version`.
    pub type_version: u32,
    /// The function; calling it with `obj` prepended is the special-method call.
    pub function: Value,
}

/// `ty`'s `slot` when it holds an exact Python function.
///
/// `ty`'s `slot` when it holds an exact Python function (a plain `def` in the class or a base,
/// not a staticmethod, classmethod or other descriptor), for interpreters that push it as a
/// frame of their own.
///
/// Runs no Python, allocates nothing.
pub fn python_slot(_rt: &Rt, ty: Gc<Type>, slot: Slot) -> Option<PythonSlot> {
    let type_version = ty.version.get();
    let function = ty.slot(slot)?;
    (type_version != 0 && function.is_func()).then_some(PythonSlot {
        type_version,
        function,
    })
}

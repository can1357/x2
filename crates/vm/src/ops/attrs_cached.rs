//! Monomorphic attribute and method caches (docs/contracts/caches.md).
//!
//! Type versions cover descriptor precedence, shared keys and class mutation. Dictionary
//! forms additionally guard the current namespace's globally unique keys version and reload
//! its live entry. A class-value record uses `aux_version = 0` and an optional `NoDict`
//! field; a class-receiver record uses the class version as its `aux_version`. Dict forms use
//! `aux_version = 0` for inline values and a nonzero keys version for materialized
//! dictionaries. Field forms record [`INSTANCE_FIELDS`] as their `aux_version` when the
//! receiver's storage family is `Instance`, so their hits read the field without a family or
//! bounds check.
//!
//! Polymorphic sites (ADR 0018): `LOAD_ATTR_POLY` for instance loads and `LOAD_METHOD_POLY`
//! for method loads keep up to [`POLY_WAYS`] monomorphic plans keyed by type version.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::hint::{cold_path, likely};

use abi::{Ctl, Ins, Kind, Op, St, Thread, Value};
use objects::attrs::{ClassCall, LoadPlan, MethodPlan, ShadowCheck, StorePlan};
use objects::dict;
use objects::instance::Instance;
use objects::string::Str;
use objects::{Gc, Rt, Type, attribute, attrs, descr, instance};

use super::access::{LOAD_ATTR, LOAD_METHOD, STORE_ATTR};
use super::items_cached::watched;
use crate::code::{AttrCache, Code, POLY_WAYS, PolyAttr, PolyEntry, attr_site};
use crate::function::Function;
use crate::module::{self, Module};
use crate::modules;
use crate::operand::Operands;
use crate::quicken::{self, POISON};
use crate::slow::{generic, slow};

const NO_DICT_FIELD: u32 = u32::MAX;

/// `aux_version` of a `LOAD_METHOD_FUNC` plan whose cached value is an exact `staticmethod`
/// found on the receiver's type: its callable with `NO_SELF`.
const WRAPPED_STATIC: u32 = 1;
/// `aux_version` of a `LOAD_METHOD_FUNC` plan whose cached value is an exact `classmethod`:
/// its callable with the receiver's type as the first argument.
const WRAPPED_CLASS: u32 = 2;
/// `aux_version` flag of a `LOAD_METHOD_FUNC` plan whose receiver is a class (`cls.name(…)`,
/// [`attrs::MethodPlan::OnClass`]): `type_version` guards the metaclass, `index` holds the
/// class's own version, and the low bits say how the call takes the cached value: 0 as is
/// with `NO_SELF`, [`WRAPPED_STATIC`] / [`WRAPPED_CLASS`] the wrapper's callable with
/// `NO_SELF` / the class, [`CLASS_DESCRIPTOR`] the value with the class.
const ON_CLASS: u32 = 1 << 31;
/// The low bits of an [`ON_CLASS`] plan whose cached value is a builtin
/// `classmethod_descriptor`, called with the class first.
const CLASS_DESCRIPTOR: u32 = 3;

/// `aux_version` of a field plan (`LOAD_ATTR_SLOT`, `STORE_ATTR_SLOT`, their polymorphic
/// entries) whose receivers have the `Instance` storage family: the type-version guard then
/// proves the receiver an `Instance` with the field in range, so the hit uses the unchecked
/// accessors. 0: another family (a builtin subclass with `__slots__`), checked accessors.
const INSTANCE_FIELDS: u32 = 1;

/// The `aux_version` of a field plan reading field `field` of `object` (see
/// [`INSTANCE_FIELDS`]): the unchecked form only for an `Instance` whose type's layout has
/// the field (a member descriptor of an unrelated class can name any index).
fn field_family(object: Value, field: u32) -> u32 {
    match Gc::<Instance>::downcast(object) {
        Some(instance) if field < u32::from(instance.ty().layout().fields) => INSTANCE_FIELDS,
        _ => 0,
    }
}

/// Field `field` of `object`, unset (`UNBOUND`) or not, for a field plan of family `family`.
///
/// `None` when `leaf` (a fast variant, which must not call out) and only the checked
/// accessor, a call for families other than `Instance`, can read the field.
///
/// # Safety
/// `object`'s type version matched the plan's (so with [`INSTANCE_FIELDS`] it is an
/// `Instance` with the field in range).
#[inline(always)]
unsafe fn plan_field(rt: &Rt, object: Value, field: u32, family: u32, leaf: bool) -> Option<Value> {
    if family == INSTANCE_FIELDS {
        // SAFETY: caller contract.
        Some(unsafe { instance::field_unchecked(object, field) })
    } else if leaf {
        None
    } else {
        Some(instance::field(rt, object, field))
    }
}

/// [`attrs::method_hit`] that a fast variant can run (`leaf`): the version guard, then the
/// `NoDict` shadow check read directly from an `Instance` whose layout has the field. `None`
/// when `leaf` and only the checked accessor (a call) could read the shadow field; the
/// generic variant then runs `attrs::method_hit` itself.
#[inline(always)]
fn method_hit_leaf(
    rt: &Rt,
    object: Value,
    version: u32,
    shadow: ShadowCheck,
    leaf: bool,
) -> Option<bool> {
    if version == 0 || rt.type_of(object).version.get() != version {
        cold_path();
        return Some(false);
    }
    method_shadow_leaf(|| rt, object, shadow, leaf)
}

#[inline(always)]
fn method_shadow_leaf<'a>(
    rt: impl FnOnce() -> &'a Rt,
    object: Value,
    shadow: ShadowCheck,
    leaf: bool,
) -> Option<bool> {
    let (field, inline_index) = match shadow {
        ShadowCheck::None => return Some(true),
        ShadowCheck::NoDict { field } => (field, None),
        ShadowCheck::NoDictAndUnset { field, index } => (field, Some(index)),
    };
    if let Some(instance) = Gc::<Instance>::downcast(object) {
        if let Some(index) = inline_index
            && instance::inline_value(object, index).is_some()
        {
            return Some(false);
        }
        if instance.limit() != 0 {
            return Some(true);
        }
        if likely(field < u32::from(instance.ty().layout().fields)) {
            // SAFETY: an `Instance` whose type's layout has the field.
            return Some(unsafe { instance::field_unchecked(object, field) }.is_unbound());
        }
    }
    // A builtin subclass instance (dict, str, list, tuple …): its fields located in place.
    if inline_index.is_none()
        && let Some(value) = instance::family_field(object, field)
    {
        return Some(value.is_unbound());
    }
    if leaf {
        return None;
    }
    let rt = rt();
    Some(
        instance::field(rt, object, field).is_unbound()
            && inline_index.is_none_or(|index| instance::inline_value(object, index).is_none()),
    )
}

macro_rules! cached_load {
    ($name:ident, $hit:ident) => {
        #[doc = concat!("Guarded `", stringify!($name), "`; a miss executes canonical LOAD_ATTR once.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: verified source and site; the hit borrows Rt only until it returns.
            let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
            // SAFETY: this thread's Rt is its first field; hits allocate and run nothing. A
            // fast variant's hit reports a check it could only make with a call as a miss:
            // the generic variant below then makes it (D8).
            let value = unsafe { $hit(Rt::from_thread_ref(st.th), object, site, o.fast()) };
            if let Some(value) = value {
                // SAFETY: verified destination, written only after every guard succeeded.
                unsafe { st.w(o.a(), value) };
                return Ctl::Next;
            }
            generic!(st, o);
            // SAFETY: this record and instruction belong to the running code.
            unsafe {
                quicken::miss(st.th, o.start(), &raw mut (*site).state);
                LOAD_ATTR(st, o)
            }
        }
    };
}

cached_load!(LOAD_ATTR_SLOT, field_value);
cached_load!(LOAD_ATTR_DICT, inline_value);
cached_load!(LOAD_ATTR_NAMESPACE, namespace_value);
cached_load!(LOAD_ATTR_CLASS, class_value);
cached_load!(LOAD_ATTR_MODULE, module_value);
cached_load!(LOAD_ATTR_POLY, poly_value);

/// The `LOAD_ATTR_POLY` hit: the entry whose type version is the receiver's, then that
/// entry's monomorphic hit check (ADR 0018).
#[inline(always)]
unsafe fn poly_value(rt: &Rt, object: Value, site: *const AttrCache, leaf: bool) -> Option<Value> {
    // SAFETY: the form is installed only once `poly` holds the site's entries.
    let poly = unsafe { &*(*site).poly };
    let version = rt.type_of(object).version.get();
    // `take`, not a slice: a slice's bounds check is a panic branch, which would give the
    // hit a stack frame.
    let entry = poly
        .entries
        .iter()
        .take(poly.len as usize)
        .find(|entry| entry.type_version == version)?;
    entry_value(rt, object, entry, version, leaf)
}

/// A polymorphic entry's hit check, its type version already matched.
#[inline(always)]
fn entry_value(
    rt: &Rt,
    object: Value,
    entry: &PolyEntry,
    version: u32,
    leaf: bool,
) -> Option<Value> {
    if entry.form == Op::LOAD_ATTR_SLOT as u8 {
        // SAFETY: the entry's version matched the receiver's.
        let value = unsafe { plan_field(rt, object, entry.index, entry.aux_version, leaf) }?;
        (!value.is_unbound()).then_some(value)
    } else if entry.form == Op::LOAD_ATTR_DICT as u8 {
        // SAFETY: the entry's version matched an inline-values plan's: an Instance.
        unsafe { instance::inline_value_unchecked(object, entry.index) }
    } else if entry.form == Op::LOAD_ATTR_NAMESPACE as u8 {
        // A materialised `__dict__` is read through a call: the generic variant's.
        if leaf {
            return None;
        }
        attrs::dict_value(rt, object, version, entry.aux_version, entry.index)
    } else {
        debug_assert_eq!(
            entry.form,
            Op::LOAD_ATTR_CLASS as u8,
            "instance class values only"
        );
        method_hit_leaf(rt, object, version, shadow(entry.index), leaf)?.then_some(entry.cached)
    }
}

#[inline(always)]
unsafe fn field_value(rt: &Rt, object: Value, site: *const AttrCache, leaf: bool) -> Option<Value> {
    // SAFETY: site is a live attribute record; read plain words by value.
    let (version, field, family) =
        unsafe { ((*site).type_version, (*site).index, (*site).aux_version) };
    if rt.type_of(object).version.get() != version {
        cold_path();
        return None;
    }
    // SAFETY: the version matched the plan's.
    let value = unsafe { plan_field(rt, object, field, family, leaf) }?;
    (!value.is_unbound()).then_some(value)
}

/// `LOAD_ATTR_DICT`: an inline value (split keys, `aux_version == 0`).
#[inline(always)]
unsafe fn inline_value(
    rt: &Rt,
    object: Value,
    site: *const AttrCache,
    _leaf: bool,
) -> Option<Value> {
    // SAFETY: live record, copied fields do not borrow its storage.
    let (version, index) = unsafe { ((*site).type_version, (*site).index) };
    // Only an `Instance` matches: testing for a heap receiver first drops `type_of`'s
    // immediate-type path from the hit.
    if !object.is_heap() || rt.type_of(object).version.get() != version {
        cold_path();
        return None;
    }
    // SAFETY: the version matched one recorded for an inline-values plan: an Instance.
    unsafe { instance::inline_value_unchecked(object, index) }
}

/// `LOAD_ATTR_NAMESPACE`: an entry of the receiver's materialised `__dict__`, guarded by its
/// keys version (`aux_version`, nonzero).
#[inline(always)]
unsafe fn namespace_value(
    rt: &Rt,
    object: Value,
    site: *const AttrCache,
    _leaf: bool,
) -> Option<Value> {
    // SAFETY: live record, copied fields do not borrow its storage.
    let (version, keys, index) =
        unsafe { ((*site).type_version, (*site).aux_version, (*site).index) };
    attrs::dict_value(rt, object, version, keys, index)
}

#[inline(always)]
unsafe fn class_value(rt: &Rt, object: Value, site: *const AttrCache, leaf: bool) -> Option<Value> {
    // SAFETY: live record, read only by value.
    let (version, class_version, index, value) = unsafe {
        (
            (*site).type_version,
            (*site).aux_version,
            (*site).index,
            (*site).cached,
        )
    };
    if class_version == 0 {
        method_hit_leaf(rt, object, version, shadow(index), leaf)?.then_some(value)
    } else {
        if rt.type_of(object).version.get() != version {
            cold_path();
            return None;
        }
        let class = Gc::<Type>::downcast(object)?;
        (class.version.get() == class_version).then_some(value)
    }
}

#[inline(always)]
unsafe fn module_value(
    rt: &Rt,
    object: Value,
    site: *const AttrCache,
    _leaf: bool,
) -> Option<Value> {
    // SAFETY: live record; each field is copied before its use.
    let (version, keys, index) =
        unsafe { ((*site).type_version, (*site).aux_version, (*site).index) };
    if rt.type_of(object).version.get() != version {
        cold_path();
        return None;
    }
    let namespace = module::namespace(Gc::<Module>::downcast(object)?);
    if namespace.keys_version.get() != keys {
        cold_path();
        return None;
    }
    // SAFETY: globally unique matching keys version proves the same live entry index.
    Some(unsafe { dict::value_at(namespace, index) })
}

macro_rules! cached_store {
    ($name:ident, $hit:ident) => {
        #[doc = concat!("Guarded `", stringify!($name), "`; a miss executes canonical STORE_ATTR once.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: all verified inputs are copied before any heap write.
            let (object, value, site) = unsafe { (st.r(o.b()), st.r(o.a()), attr_site(st, o.c())) };
            // An owner the barrier must remember stores in the generic variant (D8), so the
            // fast hit's barrier folds to its inline test and the handler stays a leaf.
            if let Some(owner) = objects::object_of(object) && watched(owner) {
                generic!(st, o);
            }
            // In the fast variant the owner was just tested unwatched (no barrier needed).
            // SAFETY: hits do not allocate or run Python; Rt is borrowed only during hit.
            if unsafe { $hit(Rt::from_thread_ref(st.th), object, value, site, o.fast()) } {
                return Ctl::Next;
            }
            generic!(st, o);
            // SAFETY: this instruction and record are live in the running code.
            unsafe {
                quicken::miss(st.th, o.start(), &raw mut (*site).state);
                STORE_ATTR(st, o)
            }
        }
    };
}

cached_store!(STORE_ATTR_SLOT, store_field);
cached_store!(STORE_ATTR_DICT, store_inline);
cached_store!(STORE_ATTR_NAMESPACE, store_namespace);
cached_store!(STORE_ATTR_POLY, poly_store);

/// The `STORE_ATTR_POLY` hit: the entry whose type version is the receiver's, then that
/// entry's monomorphic store (an inline value or a slot field), as `LOAD_ATTR_POLY` reads.
#[inline(always)]
unsafe fn poly_store(
    rt: &Rt,
    object: Value,
    value: Value,
    site: *const AttrCache,
    unwatched: bool,
) -> bool {
    // SAFETY: the form is installed only once `poly` holds the site's entries.
    let poly = unsafe { &*(*site).poly };
    let version = rt.type_of(object).version.get();
    // `take`, not a slice: no bounds-check panic branch in the fast variant.
    let Some(entry) = poly
        .entries
        .iter()
        .take(poly.len as usize)
        .find(|entry| entry.type_version == version)
    else {
        return false;
    };
    if entry.form == Op::STORE_ATTR_SLOT as u8 {
        if entry.aux_version == INSTANCE_FIELDS {
            // SAFETY: the entry's version matched a field plan for an `Instance` receiver.
            unsafe { instance::set_field_unchecked(rt, object, entry.index, value) };
        } else {
            instance::set_field(rt, object, entry.index, value);
        }
        return true;
    }
    if unwatched {
        // SAFETY: the version matched an inline-values plan (an Instance), and the fast
        // variant found the owner unwatched with nothing allocated since.
        unsafe { instance::set_inline_value_unwatched(object, entry.index, value) }
    } else {
        // SAFETY: the version matched an inline-values plan: an Instance.
        unsafe { instance::set_inline_value_unchecked(rt, object, entry.index, value) }
    }
}

#[inline(always)]
unsafe fn store_field(
    rt: &Rt,
    object: Value,
    value: Value,
    site: *const AttrCache,
    _unwatched: bool,
) -> bool {
    // SAFETY: live record.
    let (version, field, family) =
        unsafe { ((*site).type_version, (*site).index, (*site).aux_version) };
    if rt.type_of(object).version.get() != version {
        cold_path();
        return false;
    }
    if family == INSTANCE_FIELDS {
        // SAFETY: the version matched a field plan recorded for an `Instance` receiver.
        unsafe { instance::set_field_unchecked(rt, object, field, value) };
    } else {
        instance::set_field(rt, object, field, value);
    }
    true
}

/// `STORE_ATTR_DICT`: an inline value (overwrite or append); `unwatched` when the caller has
/// just tested that the owner needs no barrier, so the store skips it and makes no call.
#[inline(always)]
unsafe fn store_inline(
    rt: &Rt,
    object: Value,
    value: Value,
    site: *const AttrCache,
    unwatched: bool,
) -> bool {
    // SAFETY: live record.
    let (version, index) = unsafe { ((*site).type_version, (*site).index) };
    // Only an `Instance` matches: testing for a heap receiver first drops `type_of`'s
    // immediate-type path from the hit.
    if !object.is_heap() || rt.type_of(object).version.get() != version {
        cold_path();
        return false;
    }
    if unwatched {
        // SAFETY: the version matched one recorded for an inline-values plan (an Instance),
        // and the fast variant found the owner unwatched with nothing allocated since.
        unsafe { instance::set_inline_value_unwatched(object, index, value) }
    } else {
        // SAFETY: the version matched one recorded for an inline-values plan: an Instance.
        unsafe { instance::set_inline_value_unchecked(rt, object, index, value) }
    }
}

/// `STORE_ATTR_NAMESPACE`: overwrites an entry of the receiver's materialised `__dict__`.
#[inline(always)]
unsafe fn store_namespace(
    rt: &Rt,
    object: Value,
    value: Value,
    site: *const AttrCache,
    _unwatched: bool,
) -> bool {
    // SAFETY: live record.
    let (version, keys, index) =
        unsafe { ((*site).type_version, (*site).aux_version, (*site).index) };
    attrs::set_dict_value(rt, object, (version, keys), index, value)
}

/// Stages a cached immutable-kind method descriptor and its receiver without binding.
/// # Safety
/// Handler-body contract, including the three-slot F6 window (A+1 remains untouched).
#[inline(always)]
pub unsafe fn LOAD_METHOD_FUNC(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified source/site; no output precedes the complete guard.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    // SAFETY: live record, read by value.
    let wrapped = unsafe { (*site).aux_version };
    if wrapped & ON_CLASS != 0 {
        // SAFETY: as above.
        return unsafe { load_method_on_class(st, o, object, site, wrapped & !ON_CLASS) };
    }
    // SAFETY: the live record belongs to the running code and the thread is linked.
    let (version, shadow) = unsafe { ((*site).type_version, shadow((*site).index)) };
    let th = st.th;
    let receiver_type = (version != 0)
        // SAFETY: the running thread owns the object and its type.
        .then(|| unsafe { Rt::type_of_thread(th, object) })
        .filter(|ty| ty.version.get() == version);
    let runtime = || {
        // SAFETY: the short runtime read is needed only for fallback probes.
        unsafe { Rt::from_thread_ref(th) }
    };
    // `None`: only a call can decide; the generic variant decides (D8).
    if let Some(ty) = receiver_type
        && method_shadow_leaf(runtime, object, shadow, o.fast()) == Some(true)
    {
        if wrapped == 0 {
            // SAFETY: the function is traced by the code, and A/A+2 are verified outputs.
            unsafe {
                let function = (*site).cached;
                st.w(o.a(), function);
                st.w(o.a() + 2, object);
            }
            return Ctl::Next;
        }
        // A `staticmethod`/`classmethod` plan reads the wrapper's callable: the generic
        // variant (D8).
        generic!(st, o);
        quicken::plans::taken(Op::LOAD_METHOD_FUNC, "wrapped");
        // SAFETY: the guarded method plan holds an exact staticmethod/classmethod instance
        // and both builtin wrapper layouts have the callable field.
        let callable =
            unsafe { instance::field_unchecked((*site).cached, descr::WRAPPED_CALLABLE_FIELD) };
        let callable = if callable.is_unbound() {
            Value::NONE
        } else {
            callable
        };
        let receiver = if wrapped == WRAPPED_CLASS {
            Value::heap(Kind::Obj, ty.as_ptr())
        } else {
            Value::NO_SELF
        };
        // SAFETY: A and A+2 are verified outputs, written after every guard.
        unsafe {
            st.w(o.a(), callable);
            st.w(o.a() + 2, receiver);
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: live record, read by value; the Rt borrow ends before the writes.
    let unshadowed = unsafe {
        receiver_type.is_some()
            && (*site).aux_version == 0
            && dict_lacks_after_version(runtime(), object, shadow, (*site).name)
    };
    if unshadowed {
        quicken::plans::taken(Op::LOAD_METHOD_FUNC, "dict_lacks");
        // SAFETY: the function is traced by the code, and A/A+2 are verified outputs.
        unsafe {
            st.w(o.a(), (*site).cached);
            st.w(o.a() + 2, object);
        }
        return Ctl::Next;
    }
    // SAFETY: same verified instruction and record; canonical fallback keeps H1/H2/F6.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        LOAD_METHOD(st, o)
    }
}

/// The [`ON_CLASS`] form of `LOAD_METHOD_FUNC` (`cls.name(…)`), with the plan's low bits
/// `call`: the metaclass and class version guards, then the callable and `NO_SELF` or the
/// class, as calling what `cls.name` would return does, without making it (a bound class
/// method for a builtin `classmethod_descriptor` or a `classmethod`).
/// # Safety
/// Handler-body contract, including the three-slot F6 window (A+1 remains untouched); `site`
/// is the instruction's live record.
#[inline(always)]
unsafe fn load_method_on_class(
    st: &mut St,
    o: impl Operands,
    object: Value,
    site: *mut AttrCache,
    call: u32,
) -> Ctl {
    // SAFETY: live record, read by value.
    let (version, class_version, cached) =
        unsafe { ((*site).type_version, (*site).index, (*site).cached) };
    // SAFETY: the running thread owns the object and its type.
    let hit = unsafe { Rt::type_of_thread(st.th, object) }.version.get() == version
        && Gc::<Type>::downcast(object).is_some_and(|class| class.version.get() == class_version);
    let staged = if !hit {
        None
    } else if call == 0 {
        Some((cached, Value::NO_SELF))
    } else if call == CLASS_DESCRIPTOR {
        Some((cached, object))
    } else {
        // SAFETY: the guarded plan holds an exact staticmethod/classmethod instance and both
        // builtin wrapper layouts have the callable field.
        let callable = unsafe { instance::field_unchecked(cached, descr::WRAPPED_CALLABLE_FIELD) };
        // An uninitialised wrapper raises at the load: the generic lookup.
        (!callable.is_unbound())
            .then_some((callable, if call == WRAPPED_CLASS { object } else { Value::NO_SELF }))
    };
    if let Some((callable, receiver)) = staged {
        // SAFETY: A and A+2 are verified outputs, written after every guard; the cached value
        // is traced by the code and a wrapper's callable by the wrapper.
        unsafe {
            st.w(o.a(), callable);
            st.w(o.a() + 2, receiver);
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: same verified instruction and record; canonical fallback keeps H1/H2/F6.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        LOAD_METHOD(st, o)
    }
}

/// The `NoDict` shadow check of a method plan whose receiver has a materialised `__dict__`
/// (`vars(obj)`, `obj.__dict__`, a class whose instances outgrew their inline values): the
/// plan still holds when the type version matches and that dict is an exact `dict` without
/// `name`. Probes without Python or allocation (`dict::lookup_fast`); false when undecided.
fn dict_lacks(rt: &Rt, object: Value, version: u32, shadow: ShadowCheck, name: Value) -> bool {
    shadow.dict_field().is_some()
        && version != 0
        && rt.type_of(object).version.get() == version
        && dict_lacks_after_version(rt, object, shadow, name)
}

fn dict_lacks_after_version(rt: &Rt, object: Value, shadow: ShadowCheck, name: Value) -> bool {
    let Some(field) = shadow.dict_field() else {
        return false;
    };
    Gc::<dict::Dict>::exact(instance::field(rt, object, field))
        .is_some_and(|map| dict::lookup_fast(rt, map, name) == Some(None))
}

/// `aux_version` of a `LOAD_ATTR_GETSET` plan whose cached value is a Python function found
/// on the type (`obj.method` without a call): the hit binds it to the receiver.
const BIND_METHOD: u32 = 1;

/// `LOAD_ATTR` of a builtin `getset_descriptor` (`exc.args`, `obj.__class__`): the type
/// version guard, then the descriptor's getter (`descr::getset_get`), without the generic
/// attribute lookup. With [`BIND_METHOD`], `obj.method` of a Python function on the type:
/// the type version and instance-dict shadow guards, then a new bound `method`.
///
/// The getter and the binding may allocate or raise: the generic variant only (D8).
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_ATTR_GETSET(st: &mut St, o: impl Operands) -> Ctl {
    generic!(st, o);
    // SAFETY: verified source and site.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    // SAFETY: live record, read by value; the short Rt borrow ends before the slow call.
    let (version, cached, index, bind) = unsafe {
        (
            (*site).type_version,
            (*site).cached,
            (*site).index,
            (*site).aux_version == BIND_METHOD,
        )
    };
    // SAFETY: this thread's Rt is its first field; the borrow ends before the slow call.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    if bind {
        if attrs::method_hit(rt, object, version, shadow(index)) {
            quicken::plans::taken(Op::LOAD_ATTR_GETSET, "bound_method");
            let value = slow!(st, o, bind_load(st.th, cached, object));
            // SAFETY: verified destination, written after the binding succeeded (H2).
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
    } else if rt.type_of(object).version.get() == version {
        let value = slow!(st, o, getset_load(st.th, cached, object));
        // SAFETY: verified destination, written after the getter succeeded (H2).
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // SAFETY: this record and instruction belong to the running code.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        LOAD_ATTR(st, o)
    }
}

/// A `LOAD_ATTR_GETSET` hit: the getter of `descriptor` applied to `object`, whose type
/// version matched the plan's (which proves the getter's receiver check).
///
/// # Safety
/// The running frame/PC are published; `descriptor` is traced by the site's code and
/// `object` is rooted by its register.
#[cold]
#[inline(never)]
unsafe extern "C" fn getset_load(th: *mut Thread, descriptor: Value, object: Value) -> u64 {
    // SAFETY: slow! published the running thread; no other runtime borrow is live.
    let rt = unsafe { Rt::from_thread(th) };
    objects::to_abi(objects::descr::getset_get(rt, descriptor, object))
}

/// A [`BIND_METHOD`] hit: the Python function `function` bound to `object`, whose type
/// version and shadow check matched the plan's (so `object.name` is exactly that binding).
///
/// # Safety
/// As [`getset_load`].
#[cold]
#[inline(never)]
unsafe extern "C" fn bind_load(th: *mut Thread, function: Value, object: Value) -> u64 {
    // SAFETY: slow! published the running thread; no other runtime borrow is live.
    let rt = unsafe { Rt::from_thread(th) };
    objects::to_abi(objects::descr::new_bound_method(rt, function, object))
}

/// `LOAD_METHOD` over up to [`POLY_WAYS`] receiver types (ADR 0018): the entry whose type
/// version is the receiver's, then its shadow check; the function goes to A and the receiver
/// to A+2, as for `LOAD_METHOD_FUNC`, so the paired `CALL_METHOD` forms see the same window.
/// # Safety
/// Handler-body contract, including the three-slot F6 window (A+1 remains untouched).
#[inline(always)]
pub unsafe fn LOAD_METHOD_POLY(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified source/site; no output precedes the complete guard.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    // SAFETY: `st.th` is the running thread, linked to its runtime; the hit allocates,
    // runs and mutates nothing.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    // SAFETY: `site` is this instruction's verified attribute cache in its POLY form.
    if let Some(function) = unsafe { poly_method(rt, object, site, o.fast()) } {
        // SAFETY: the function is traced by the code's entry buffer; A and A+2 are verified
        // outputs, written after every guard.
        unsafe {
            st.w(o.a(), function);
            st.w(o.a() + 2, object);
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: same verified instruction and record; the canonical fallback keeps H1/H2/F6.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        LOAD_METHOD(st, o)
    }
}

/// The `LOAD_METHOD_POLY` hit: the entry whose type version is the receiver's, then that
/// entry's method hit check; the cached function.
#[inline(always)]
unsafe fn poly_method(rt: &Rt, object: Value, site: *const AttrCache, leaf: bool) -> Option<Value> {
    // SAFETY: the form is installed only once `poly` holds the site's entries.
    let poly = unsafe { &*(*site).poly };
    let version = rt.type_of(object).version.get();
    // `take`, not a slice: a slice's bounds check is a panic branch, which would give the
    // hit a stack frame.
    let entry = poly
        .entries
        .iter()
        .take(poly.len as usize)
        .find(|entry| entry.type_version == version)?;
    method_hit_leaf(rt, object, version, shadow(entry.index), leaf)?.then_some(entry.cached)
}

/// `LOAD_METHOD` specialised on a module attribute (`math.sin(x)`): the namespace's keys
/// version guards the entry; the callable goes to A and `NO_SELF` to A+2, as the canonical
/// form does for a module.
/// # Safety
/// Handler-body contract, including the three-slot F6 window (A+1 remains untouched).
#[inline(always)]
pub unsafe fn LOAD_METHOD_MODULE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified source and site.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    // SAFETY: this thread's Rt is its first field; the hit allocates and runs nothing.
    if let Some(value) = unsafe { module_value(Rt::from_thread_ref(st.th), object, site, o.fast()) }
    {
        // SAFETY: A and A+2 are verified outputs, written after every guard.
        unsafe {
            st.w(o.a(), value);
            st.w(o.a() + 2, Value::NO_SELF);
        }
        return Ctl::Next;
    }
    generic!(st, o);
    // SAFETY: same verified instruction and record; the canonical fallback keeps H1/H2/F6.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        LOAD_METHOD(st, o)
    }
}

#[inline(always)]
const fn shadow(index: u32) -> ShadowCheck {
    ShadowCheck::decode(index)
}
const fn shadow_index(shadow: ShadowCheck) -> u32 {
    shadow.encode()
}
const fn versioned(version: u32) -> bool {
    version != 0 && version != POISON
}

#[derive(Clone, Copy)]
struct Plan {
    form: Op,
    version: u32,
    index: u32,
    auxiliary: u32,
    value: Value,
}

impl Plan {
    const fn location(form: Op, version: u32, index: u32, auxiliary: u32) -> Self {
        Self {
            form,
            version,
            index,
            auxiliary,
            value: Value::NONE,
        }
    }
}

/// The `LOAD_ATTR_MODULE` plan of a module attribute that `modules::cache_namespace` allows
/// caching (the shared module guard of `LOAD_ATTR_MODULE` and `LOAD_METHOD_MODULE`).
fn module_plan(rt: &mut Rt, object: Value, name: Value) -> Option<Plan> {
    let namespace = modules::cache_namespace(rt, object, name)?;
    let keys = dict::keys_version(rt, namespace);
    let index = dict::str_entry_index(namespace, Gc::<Str>::exact(name)?)?;
    versioned(keys).then(|| {
        Plan::location(
            Op::LOAD_ATTR_MODULE,
            rt.type_of(object).version.get(),
            index,
            keys,
        )
    })
}

fn load_plan(rt: &mut Rt, object: Value, name: Value) -> objects::PyResult<Option<Plan>> {
    if let Some(plan) = module_plan(rt, object, name) {
        return Ok(Some(plan));
    }
    Ok(match attrs::probe_load(rt, object, name)? {
        LoadPlan::InlineValue {
            type_version,
            index,
        } => Some(Plan::location(Op::LOAD_ATTR_DICT, type_version, index, 0)),
        LoadPlan::DictValue {
            type_version,
            keys_version,
            index,
        } => Some(Plan::location(
            Op::LOAD_ATTR_NAMESPACE,
            type_version,
            index,
            keys_version,
        )),
        LoadPlan::Field {
            type_version,
            field,
        } => Some(Plan::location(
            Op::LOAD_ATTR_SLOT,
            type_version,
            field,
            field_family(object, field),
        )),
        LoadPlan::ClassValue {
            type_version,
            value,
            shadow,
        } if attrs::method_hit(rt, object, type_version, shadow) => Some(Plan {
            form: Op::LOAD_ATTR_CLASS,
            version: type_version,
            index: shadow_index(shadow),
            auxiliary: 0,
            value,
        }),
        LoadPlan::TypeAttribute {
            type_version,
            class_version,
            value,
        } if versioned(class_version) => Some(Plan {
            form: Op::LOAD_ATTR_CLASS,
            version: type_version,
            index: NO_DICT_FIELD,
            auxiliary: class_version,
            value,
        }),
        LoadPlan::Property {
            type_version,
            getter,
        } => property_plan(Op::LOAD_ATTR_PROPERTY, type_version, getter, 1),
        LoadPlan::NativeGetter {
            type_version,
            descriptor,
        } => Some(Plan {
            form: Op::LOAD_ATTR_GETSET,
            version: type_version,
            index: 0,
            auxiliary: 0,
            value: descriptor,
        }),
        LoadPlan::Method {
            type_version,
            function,
            shadow,
        } if Gc::<Function>::exact(function).is_some()
            && attrs::method_hit(rt, object, type_version, shadow) =>
        {
            Some(Plan {
                form: Op::LOAD_ATTR_GETSET,
                version: type_version,
                index: shadow_index(shadow),
                auxiliary: BIND_METHOD,
                value: function,
            })
        }
        LoadPlan::ClassValue { .. }
        | LoadPlan::TypeAttribute { .. }
        | LoadPlan::Method { .. }
        | LoadPlan::Descriptor { .. }
        | LoadPlan::Generic => None,
    })
}

fn store_plan(rt: &mut Rt, object: Value, name: Value) -> objects::PyResult<Option<Plan>> {
    Ok(match attrs::probe_store(rt, object, name)? {
        StorePlan::InlineValue {
            type_version,
            index,
        } => Some(Plan::location(Op::STORE_ATTR_DICT, type_version, index, 0)),
        StorePlan::DictValue {
            type_version,
            keys_version,
            index,
        } => Some(Plan::location(
            Op::STORE_ATTR_NAMESPACE,
            type_version,
            index,
            keys_version,
        )),
        StorePlan::Field {
            type_version,
            field,
        } => Some(Plan::location(
            Op::STORE_ATTR_SLOT,
            type_version,
            field,
            field_family(object, field),
        )),
        StorePlan::Property {
            type_version,
            setter,
        } => property_plan(Op::STORE_ATTR_PROPERTY, type_version, setter, 2),
        StorePlan::Generic => None,
    })
}

fn property_plan(form: Op, version: u32, accessor: Value, arity: usize) -> Option<Plan> {
    let function = Gc::<Function>::exact(accessor)?;
    (usize::from(function.positional_arity()) == arity).then_some(Plan {
        form,
        version,
        index: 0,
        auxiliary: 0,
        value: accessor,
    })
}

fn method_plan(rt: &mut Rt, object: Value, name: Value) -> objects::PyResult<Option<Plan>> {
    if let Some(plan) = module_plan(rt, object, name) {
        return Ok(Some(Plan {
            form: Op::LOAD_METHOD_MODULE,
            ..plan
        }));
    }
    Ok(match attrs::probe_method(rt, object, name)? {
        MethodPlan::Method {
            type_version,
            function,
            shadow,
        } if attrs::method_hit(rt, object, type_version, shadow)
            || dict_lacks(rt, object, type_version, shadow, name) =>
        {
            Some(Plan {
                form: Op::LOAD_METHOD_FUNC,
                version: type_version,
                index: shadow_index(shadow),
                auxiliary: 0,
                value: function,
            })
        }
        MethodPlan::OnClass {
            type_version,
            class_version,
            value,
            call,
        } => versioned(class_version).then(|| Plan {
            form: Op::LOAD_METHOD_FUNC,
            version: type_version,
            index: class_version,
            auxiliary: ON_CLASS
                | match call {
                    ClassCall::Unbound => 0,
                    ClassCall::StaticWrapper => WRAPPED_STATIC,
                    ClassCall::ClassWrapper => WRAPPED_CLASS,
                    ClassCall::ClassDescriptor => CLASS_DESCRIPTOR,
                },
            value,
        }),
        MethodPlan::Method { .. } | MethodPlan::Generic => {
            attrs::probe_wrapped_method(rt, object, name)
                .filter(|wrapped| {
                    attrs::method_hit(rt, object, wrapped.type_version, wrapped.shadow)
                })
                .map(|wrapped| Plan {
                    form: Op::LOAD_METHOD_FUNC,
                    version: wrapped.type_version,
                    index: shadow_index(wrapped.shadow),
                    auxiliary: if wrapped.class {
                        WRAPPED_CLASS
                    } else {
                        WRAPPED_STATIC
                    },
                    value: wrapped.wrapper,
                })
        }
    })
}

// Records are prepared while Rt is borrowed. Poisoning/statistics borrow VmThread only
// after that scope ends, so no mutable runtime borrow aliases the interpreter state.
unsafe fn prepare(
    rt: &Rt,
    owner: Gc<Code>,
    site: *mut AttrCache,
    plan: Option<Plan>,
) -> Option<Plan> {
    let plan = plan.filter(|plan| versioned(plan.version))?;
    // SAFETY: site belongs to owner and no code is dispatched before finish().
    unsafe {
        (*site).index = plan.index;
        (*site).aux_version = plan.auxiliary;
        (*site).cached = plan.value;
        (*site).form = plan.form as u8;
    }
    if objects::object_of(plan.value).is_some() {
        rt.barrier(owner);
    }
    Some(plan)
}

/// The polymorphic form a plan can be an entry of: `LOAD_ATTR_POLY` for instance-receiver
/// loads (module and class receivers, properties stay monomorphic), `LOAD_METHOD_POLY` for
/// `LOAD_METHOD_FUNC` plans (module receivers stay monomorphic), `STORE_ATTR_POLY` for
/// inline-value and slot stores; `None` otherwise.
fn poly_form(plan: &Plan) -> Option<Op> {
    if plan.form == Op::LOAD_ATTR_SLOT
        || plan.form == Op::LOAD_ATTR_DICT
        || plan.form == Op::LOAD_ATTR_NAMESPACE
        || (plan.form == Op::LOAD_ATTR_CLASS && plan.auxiliary == 0)
    {
        Some(Op::LOAD_ATTR_POLY)
    } else if plan.form == Op::LOAD_METHOD_FUNC && plan.auxiliary == 0 {
        Some(Op::LOAD_METHOD_POLY)
    } else if plan.form == Op::STORE_ATTR_DICT || plan.form == Op::STORE_ATTR_SLOT {
        Some(Op::STORE_ATTR_POLY)
    } else {
        None
    }
}

/// Turns a re-specialisation for a new receiver type into a polymorphic plan (ADR 0018):
/// when the site already specialised for another type, the previous monomorphic plan and the
/// new one become entries; a polymorphic site gains an entry (a full one restarts from the
/// new entry alone). An entry for the receiver's own type (`type_addr`, compared as an
/// address only) is replaced, never kept beside the new one: its old version can no longer
/// match. `None`: specialise monomorphically.
///
/// # Safety
/// `site` belongs to `owner` and no code is dispatched before `finish`.
unsafe fn polymorphic(
    rt: &mut Rt,
    owner: Gc<Code>,
    site: *mut AttrCache,
    plan: Option<Plan>,
    type_addr: usize,
) -> Option<Plan> {
    let plan = plan.filter(|plan| versioned(plan.version))?;
    let form = poly_form(&plan)?;
    let entry = PolyEntry {
        type_addr,
        type_version: plan.version,
        index: plan.index,
        aux_version: plan.auxiliary,
        form: plan.form as u8,
        cached: plan.value,
    };
    // SAFETY: caller contract; the record's fields are plain words.
    let site = unsafe { &mut *site };
    if site.poly.is_null() {
        let previous = Plan {
            form: Op::from_u8(site.form)?,
            version: site.type_version,
            index: site.index,
            auxiliary: site.aux_version,
            value: site.cached,
        };
        let distinct = versioned(previous.version) && site.type_addr != type_addr;
        if site.state.respecs == 0 || !distinct || poly_form(&previous) != Some(form) {
            return None;
        }
        let Ok(buffer) = rt.buffer_alloc::<PolyAttr>(1) else {
            // Out of memory for the entries: an optimization failure, not the load's.
            rt.clear_exception();
            return None;
        };
        let first = PolyEntry {
            type_addr: site.type_addr,
            type_version: previous.version,
            index: previous.index,
            aux_version: previous.auxiliary,
            form: previous.form as u8,
            cached: previous.value,
        };
        // SAFETY: a fresh buffer for one `PolyAttr`.
        unsafe {
            buffer.write(PolyAttr {
                len: 1,
                entries: [first; POLY_WAYS],
            });
        }
        site.poly = buffer.as_ptr();
    }
    // SAFETY: non-null `poly` is this site's entry buffer.
    let poly = unsafe { &mut *site.poly };
    let len = poly.len as usize;
    if let Some(slot) = poly.entries[..len]
        .iter_mut()
        .find(|slot| slot.type_addr == type_addr)
    {
        *slot = entry;
    } else if len < POLY_WAYS {
        poly.entries[len] = entry;
        poly.len += 1;
    } else {
        poly.entries[0] = entry;
        poly.len = 1;
    }
    site.form = form as u8;
    rt.barrier(owner);
    Some(Plan {
        form,
        version: plan.version,
        index: 0,
        auxiliary: 0,
        value: Value::NONE,
    })
}

unsafe fn finish(
    th: *mut Thread,
    at: *const Ins,
    site: *mut AttrCache,
    plan: Option<Plan>,
    canonical: Op,
) {
    if let Some(plan) = plan {
        // SAFETY: the previous runtime borrow ended; th and record belong to this instruction.
        unsafe {
            let poisoned = quicken::poisoned(th);
            let entries = plan.form == Op::LOAD_ATTR_POLY
                || plan.form == Op::LOAD_METHOD_POLY
                || plan.form == Op::STORE_ATTR_POLY;
            if entries && poisoned {
                // The newest entry is the one this specialisation added.
                let poly = &mut *(*site).poly;
                poly.entries[poly.len as usize - 1].type_version = POISON;
            }
            (*site).type_version = if poisoned { POISON } else { plan.version };
            quicken::install(th, at, plan.form, &raw mut (*site).state);
        }
    } else {
        // SAFETY: live canonical instruction's state.
        unsafe { quicken::failed(th, &raw mut (*site).state, canonical) };
    }
}

/// Executes a canonical load, then samples its successful receiver without changing its result.
/// # Safety
/// th has its frame/PC published; owner owns site and at is this `LOAD_ATTR`'s instruction start.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn load_and_specialise(
    th: *mut Thread,
    owner: Gc<Code>,
    at: *const Ins,
    site: *mut AttrCache,
    object: Value,
) -> u64 {
    let (value, plan) = {
        // SAFETY: caller published this thread, and no other runtime reference is live.
        let rt = unsafe { Rt::from_thread(th) };
        // SAFETY: immutable name of the live record.
        let name = unsafe { (*site).name };
        let Ok(value) = attribute::getattr(rt, object, name) else {
            return Value::ERR.to_bits();
        };
        let plan = if let Ok(plan) = load_plan(rt, object, name) {
            plan
        } else {
            // Probe failures are optimization failures, not failures of the successful load.
            rt.clear_exception();
            None
        };
        let type_addr = rt.type_of(object).as_ptr().addr();
        // SAFETY: site belongs to owner; no Python runs while writing it.
        let plan = unsafe { polymorphic(rt, owner, site, plan, type_addr) }.or_else(|| {
            // SAFETY: as above.
            unsafe { prepare(rt, owner, site, plan) }
        });
        if plan.is_some() {
            // SAFETY: as above.
            unsafe { (*site).type_addr = type_addr };
        }
        (value, plan)
    };
    // SAFETY: short Rt borrow above ended before touching VmThread's quickening state.
    unsafe { finish(th, at, site, plan, Op::LOAD_ATTR) };
    value.to_bits()
}

/// Executes a canonical store and samples its resulting storage only after success.
/// # Safety
/// As `load_and_specialise`, for this `STORE_ATTR` instruction.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn store_and_specialise(
    th: *mut Thread,
    owner: Gc<Code>,
    at: *const Ins,
    site: *mut AttrCache,
    object: Value,
    value: Value,
) -> u64 {
    let plan = {
        // SAFETY: published thread, exclusively borrowed until this scope ends.
        let rt = unsafe { Rt::from_thread(th) };
        // SAFETY: live immutable site name.
        let name = unsafe { (*site).name };
        if attribute::setattr(rt, object, name, value).is_err() {
            return Value::ERR.to_bits();
        }
        let plan = if let Ok(plan) = store_plan(rt, object, name) {
            plan
        } else {
            rt.clear_exception();
            None
        };
        let type_addr = rt.type_of(object).as_ptr().addr();
        // SAFETY: site belongs to the rooted owner; no Python runs while writing it.
        let plan = unsafe { polymorphic(rt, owner, site, plan, type_addr) }.or_else(|| {
            // SAFETY: as above.
            unsafe { prepare(rt, owner, site, plan) }
        });
        if plan.is_some() {
            // SAFETY: as above.
            unsafe { (*site).type_addr = type_addr };
        }
        plan
    };
    // SAFETY: runtime borrow ended; live canonical site.
    unsafe { finish(th, at, site, plan, Op::STORE_ATTR) };
    Value::NONE.to_bits()
}

/// Looks up a method, samples its successful receiver, and commits the F6 pair on success.
/// # Safety
/// Published thread; owner owns site; receiver points at the live frame's verified A+2 slot.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn method_and_specialise(
    th: *mut Thread,
    owner: Gc<Code>,
    at: *const Ins,
    site: *mut AttrCache,
    object: Value,
    receiver: *mut Value,
) -> u64 {
    let (function, self_value, plan) = {
        // SAFETY: published thread, runtime borrow ends before quickening touches VmThread.
        let rt = unsafe { Rt::from_thread(th) };
        // SAFETY: live record's immutable name.
        let name = unsafe { (*site).name };
        let Ok((function, self_value)) = attrs::method_lookup(rt, object, name) else {
            return Value::ERR.to_bits();
        };
        let plan = if let Ok(plan) = method_plan(rt, object, name) {
            plan
        } else {
            rt.clear_exception();
            None
        };
        let type_addr = rt.type_of(object).as_ptr().addr();
        // SAFETY: live record of the rooted code owner; no Python runs while writing it.
        let plan = unsafe { polymorphic(rt, owner, site, plan, type_addr) }.or_else(|| {
            // SAFETY: as above.
            unsafe { prepare(rt, owner, site, plan) }
        });
        if plan.is_some() {
            // SAFETY: as above.
            unsafe { (*site).type_addr = type_addr };
        }
        (function, self_value, plan)
    };
    // SAFETY: short runtime borrow ended; no failure can follow committing the pair.
    unsafe {
        finish(th, at, site, plan, Op::LOAD_METHOD);
        receiver.write(self_value);
    }
    function.to_bits()
}

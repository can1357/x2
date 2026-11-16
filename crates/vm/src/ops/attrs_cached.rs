//! Monomorphic attribute and method caches (docs/contracts/caches.md).
//!
//! Type versions cover descriptor precedence, shared keys and class mutation. Dictionary
//! forms additionally guard the current namespace's globally unique keys version and reload
//! its live entry. A class-value record uses `aux_version = 0` and an optional `NoDict`
//! field; a class-receiver record uses the class version as its `aux_version`. Dict forms use
//! `aux_version = 0` for inline values and a nonzero keys version for materialized
//! dictionaries.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{Ctl, Ins, Op, St, Thread, Value};
use objects::attrs::{LoadPlan, MethodPlan, ShadowCheck, StorePlan};
use objects::dict;
use objects::string::Str;
use objects::{Gc, Rt, Type, attribute, attrs, instance};

use super::access::{LOAD_ATTR, LOAD_METHOD, STORE_ATTR, method_lookup};
use crate::code::{AttrCache, Code, POLY_WAYS, PolyAttr, PolyEntry, attr_site};
use crate::function::Function;
use crate::module::{self, Module};
use crate::modules;
use crate::operand::Operands;
use crate::quicken::{self, POISON};
use crate::slow::generic;

const NO_DICT_FIELD: u32 = u32::MAX;

macro_rules! cached_load {
    ($name:ident, $hit:ident) => {
        #[doc = concat!("Guarded `", stringify!($name), "`; a miss executes canonical LOAD_ATTR once.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: verified source and site; the hit borrows Rt only until it returns.
            let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
            // SAFETY: this thread's Rt is its first field; hits allocate and run nothing.
            let value = unsafe { $hit(&*st.th.cast::<Rt>(), object, site) };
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
unsafe fn poly_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: the form is installed only once `poly` holds the site's entries.
    let poly = unsafe { &*(*site).poly };
    let version = rt.type_of(object).version.get();
    let entry = poly.entries[..poly.len as usize]
        .iter()
        .find(|entry| entry.type_version == version)?;
    entry_value(rt, object, entry, version)
}

/// A polymorphic entry's hit check, its type version already matched.
#[inline(always)]
fn entry_value(rt: &Rt, object: Value, entry: &PolyEntry, version: u32) -> Option<Value> {
    if entry.form == Op::LOAD_ATTR_SLOT as u8 {
        let value = instance::field(rt, object, entry.index);
        (!value.is_unbound()).then_some(value)
    } else if entry.form == Op::LOAD_ATTR_DICT as u8 {
        // SAFETY: the entry's version matched an inline-values plan's: an Instance.
        unsafe { instance::inline_value_unchecked(object, entry.index) }
    } else if entry.form == Op::LOAD_ATTR_NAMESPACE as u8 {
        attrs::dict_value(rt, object, version, entry.aux_version, entry.index)
    } else {
        debug_assert_eq!(
            entry.form,
            Op::LOAD_ATTR_CLASS as u8,
            "instance class values only"
        );
        attrs::method_hit(rt, object, version, shadow(entry.index)).then_some(entry.cached)
    }
}

#[inline(always)]
unsafe fn field_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: site is a live attribute record; read plain words by value.
    let (version, field) = unsafe { ((*site).type_version, (*site).index) };
    if rt.type_of(object).version.get() != version {
        return None;
    }
    let value = instance::field(rt, object, field);
    (!value.is_unbound()).then_some(value)
}

/// `LOAD_ATTR_DICT`: an inline value (split keys, `aux_version == 0`).
#[inline(always)]
unsafe fn inline_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: live record, copied fields do not borrow its storage.
    let (version, index) = unsafe { ((*site).type_version, (*site).index) };
    if rt.type_of(object).version.get() != version {
        return None;
    }
    // SAFETY: the version matched one recorded for an inline-values plan: an Instance.
    unsafe { instance::inline_value_unchecked(object, index) }
}

/// `LOAD_ATTR_NAMESPACE`: an entry of the receiver's materialised `__dict__`, guarded by its
/// keys version (`aux_version`, nonzero).
#[inline(always)]
unsafe fn namespace_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: live record, copied fields do not borrow its storage.
    let (version, keys, index) =
        unsafe { ((*site).type_version, (*site).aux_version, (*site).index) };
    attrs::dict_value(rt, object, version, keys, index)
}

#[inline(always)]
unsafe fn class_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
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
        attrs::method_hit(rt, object, version, shadow(index)).then_some(value)
    } else {
        if rt.type_of(object).version.get() != version {
            return None;
        }
        let class = Gc::<Type>::downcast(object)?;
        (class.version.get() == class_version).then_some(value)
    }
}

#[inline(always)]
unsafe fn module_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: live record; each field is copied before its use.
    let (version, keys, index) =
        unsafe { ((*site).type_version, (*site).aux_version, (*site).index) };
    if rt.type_of(object).version.get() != version {
        return None;
    }
    let namespace = module::namespace(Gc::<Module>::downcast(object)?);
    if namespace.keys_version.get() != keys {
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
            // SAFETY: hits do not allocate or run Python; Rt is borrowed only during hit.
            if unsafe { $hit(&*st.th.cast::<Rt>(), object, value, site) } { return Ctl::Next; }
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

#[inline(always)]
unsafe fn store_field(rt: &Rt, object: Value, value: Value, site: *const AttrCache) -> bool {
    // SAFETY: live record.
    let (version, field) = unsafe { ((*site).type_version, (*site).index) };
    if rt.type_of(object).version.get() != version {
        return false;
    }
    instance::set_field(rt, object, field, value);
    true
}

/// `STORE_ATTR_DICT`: an inline value (overwrite or append).
#[inline(always)]
unsafe fn store_inline(rt: &Rt, object: Value, value: Value, site: *const AttrCache) -> bool {
    // SAFETY: live record.
    let (version, index) = unsafe { ((*site).type_version, (*site).index) };
    // SAFETY: the version matched one recorded for an inline-values plan: an Instance.
    rt.type_of(object).version.get() == version
        && unsafe { instance::set_inline_value_unchecked(rt, object, index, value) }
}

/// `STORE_ATTR_NAMESPACE`: overwrites an entry of the receiver's materialised `__dict__`.
#[inline(always)]
unsafe fn store_namespace(rt: &Rt, object: Value, value: Value, site: *const AttrCache) -> bool {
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
    // SAFETY: live record; the short Rt borrow cannot cross a slow call.
    let hit = unsafe {
        let rt = &*st.th.cast::<Rt>();
        attrs::method_hit(rt, object, (*site).type_version, shadow((*site).index))
    };
    if hit {
        // SAFETY: the function is traced by the code, and A/A+2 are verified outputs.
        unsafe {
            let function = (*site).cached;
            st.w(o.a(), function);
            st.w(o.a() + 2, object);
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
    if let Some(value) = unsafe { module_value(&*st.th.cast::<Rt>(), object, site) } {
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
    if index == NO_DICT_FIELD {
        ShadowCheck::None
    } else {
        ShadowCheck::NoDict { field: index }
    }
}
const fn shadow_index(shadow: ShadowCheck) -> u32 {
    match shadow {
        ShadowCheck::None => NO_DICT_FIELD,
        ShadowCheck::NoDict { field } => field,
    }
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
    let keys = namespace.keys_version.get();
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
        } => Some(Plan::location(Op::LOAD_ATTR_SLOT, type_version, field, 0)),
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
        } => Some(Plan::location(Op::STORE_ATTR_SLOT, type_version, field, 0)),
        StorePlan::Property {
            type_version,
            setter,
        } => property_plan(Op::STORE_ATTR_PROPERTY, type_version, setter, 2),
        StorePlan::Generic => None,
    })
}

fn property_plan(form: Op, version: u32, accessor: Value, arity: usize) -> Option<Plan> {
    let function = Gc::<Function>::exact(accessor)?;
    (usize::from(function.fast_arity()) == arity).then_some(Plan {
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
        } if attrs::method_hit(rt, object, type_version, shadow) => Some(Plan {
            form: Op::LOAD_METHOD_FUNC,
            version: type_version,
            index: shadow_index(shadow),
            auxiliary: 0,
            value: function,
        }),
        MethodPlan::Method { .. } | MethodPlan::Generic => None,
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

/// Whether a load plan can be a `LOAD_ATTR_POLY` entry: instance receivers only (module and
/// class receivers, properties stay monomorphic).
fn poly_form(plan: &Plan) -> bool {
    plan.form == Op::LOAD_ATTR_SLOT
        || plan.form == Op::LOAD_ATTR_DICT
        || plan.form == Op::LOAD_ATTR_NAMESPACE
        || (plan.form == Op::LOAD_ATTR_CLASS && plan.auxiliary == 0)
}

/// Turns a re-specialisation for a new receiver type into a `LOAD_ATTR_POLY` plan (ADR 0018):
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
    let plan = plan.filter(|plan| versioned(plan.version) && poly_form(plan))?;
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
        if site.state.respecs == 0 || !distinct || !poly_form(&previous) {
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
    site.form = Op::LOAD_ATTR_POLY as u8;
    rt.barrier(owner);
    Some(Plan {
        form: Op::LOAD_ATTR_POLY,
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
            if plan.form == Op::LOAD_ATTR_POLY && poisoned {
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
        // SAFETY: site belongs to the rooted owner.
        unsafe { prepare(rt, owner, site, plan) }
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
        let Ok((function, self_value)) = method_lookup(rt, object, name) else {
            return Value::ERR.to_bits();
        };
        let plan = if let Ok(plan) = method_plan(rt, object, name) {
            plan
        } else {
            rt.clear_exception();
            None
        };
        // SAFETY: live record of the rooted code owner.
        let plan = unsafe { prepare(rt, owner, site, plan) };
        (function, self_value, plan)
    };
    // SAFETY: short runtime borrow ended; no failure can follow committing the pair.
    unsafe {
        finish(th, at, site, plan, Op::LOAD_METHOD);
        receiver.write(self_value);
    }
    function.to_bits()
}

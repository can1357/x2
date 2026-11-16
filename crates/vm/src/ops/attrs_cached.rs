//! Monomorphic attribute and method caches (docs/contracts/caches.md).
//!
//! Type versions cover descriptor precedence, shared keys and class mutation. Dictionary
//! forms additionally guard the current namespace's globally unique keys version and reload
//! its live entry. A class-value record uses aux_version=0 and an optional NoDict field;
//! a class-receiver record uses aux_version=the class version. Dict forms use aux_version=0
//! for inline values and a nonzero keys version for materialized dictionaries.
#![expect(non_snake_case, reason = "handler bodies are named after their opcodes")]

use abi::{Ctl, Ins, Op, St, Thread, Value};
use objects::attrs::{LoadPlan, MethodPlan, ShadowCheck, StorePlan};
use objects::dict;
use objects::string::Str;
use objects::{Gc, Rt, Type, attribute, attrs, instance};

use super::access::{LOAD_ATTR, LOAD_METHOD, STORE_ATTR, method_lookup};
use crate::code::{AttrCache, Code, attr_site};
use crate::module::{self, Module};
use crate::modules;
use crate::operand::Operands;
use crate::quicken::{self, POISON};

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
            // SAFETY: this record and instruction belong to the running code.
            unsafe {
                quicken::miss(st.th, o.start(), &raw mut (*site).state);
                LOAD_ATTR(st, o)
            }
        }
    };
}

cached_load!(LOAD_ATTR_SLOT, field_value);
cached_load!(LOAD_ATTR_DICT, dictionary_value);
cached_load!(LOAD_ATTR_CLASS, class_value);
cached_load!(LOAD_ATTR_MODULE, module_value);

#[inline(always)]
unsafe fn field_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: site is a live attribute record; read plain words by value.
    let (version, field) = unsafe { ((*site).type_version, (*site).index) };
    if rt.type_of(object).version.get() != version { return None; }
    let value = instance::field(rt, object, field);
    (!value.is_unbound()).then_some(value)
}

#[inline(always)]
unsafe fn dictionary_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: live record, copied fields do not borrow its storage.
    let (version, keys, index) = unsafe { ((*site).type_version, (*site).aux_version, (*site).index) };
    if keys == 0 {
        if rt.type_of(object).version.get() != version { return None; }
        instance::inline_value(object, index)
    } else {
        attrs::dict_value(rt, object, version, keys, index)
    }
}

#[inline(always)]
unsafe fn class_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: live record, read only by value.
    let (version, class_version, index, value) = unsafe {
        ((*site).type_version, (*site).aux_version, (*site).index, (*site).cached)
    };
    if class_version == 0 {
        attrs::method_hit(rt, object, version, shadow(index)).then_some(value)
    } else {
        if rt.type_of(object).version.get() != version { return None; }
        let class = Gc::<Type>::downcast(object)?;
        (class.version.get() == class_version).then_some(value)
    }
}

#[inline(always)]
unsafe fn module_value(rt: &Rt, object: Value, site: *const AttrCache) -> Option<Value> {
    // SAFETY: live record; each field is copied before its use.
    let (version, keys, index) = unsafe { ((*site).type_version, (*site).aux_version, (*site).index) };
    if rt.type_of(object).version.get() != version { return None; }
    let namespace = module::namespace(Gc::<Module>::downcast(object)?);
    if namespace.keys_version.get() != keys { return None; }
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
            // SAFETY: this instruction and record are live in the running code.
            unsafe {
                quicken::miss(st.th, o.start(), &raw mut (*site).state);
                STORE_ATTR(st, o)
            }
        }
    };
}

cached_store!(STORE_ATTR_SLOT, store_field);
cached_store!(STORE_ATTR_DICT, store_dictionary);

#[inline(always)]
unsafe fn store_field(rt: &Rt, object: Value, value: Value, site: *const AttrCache) -> bool {
    // SAFETY: live record.
    let (version, field) = unsafe { ((*site).type_version, (*site).index) };
    if rt.type_of(object).version.get() != version { return false; }
    instance::set_field(rt, object, field, value);
    true
}

#[inline(always)]
unsafe fn store_dictionary(rt: &Rt, object: Value, value: Value, site: *const AttrCache) -> bool {
    // SAFETY: live record.
    let (version, keys, index) = unsafe { ((*site).type_version, (*site).aux_version, (*site).index) };
    if keys == 0 {
        rt.type_of(object).version.get() == version && instance::set_inline_value(rt, object, index, value)
    } else {
        attrs::set_dict_value(rt, object, (version, keys), index, value)
    }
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
    // SAFETY: same verified instruction and record; canonical fallback keeps H1/H2/F6.
    unsafe {
        quicken::miss(st.th, o.start(), &raw mut (*site).state);
        LOAD_METHOD(st, o)
    }
}

#[inline(always)]
const fn shadow(index: u32) -> ShadowCheck {
    if index == NO_DICT_FIELD { ShadowCheck::None } else { ShadowCheck::NoDict { field: index } }
}
const fn shadow_index(shadow: ShadowCheck) -> u32 {
    match shadow { ShadowCheck::None => NO_DICT_FIELD, ShadowCheck::NoDict { field } => field }
}
const fn versioned(version: u32) -> bool { version != 0 && version != POISON }

#[derive(Clone, Copy)]
struct Plan { form: Op, version: u32, index: u32, auxiliary: u32, value: Value }

impl Plan {
    const fn location(form: Op, version: u32, index: u32, auxiliary: u32) -> Self {
        Self { form, version, index, auxiliary, value: Value::NONE }
    }
}

fn load_plan(rt: &mut Rt, object: Value, name: Value) -> objects::PyResult<Option<Plan>> {
    if let Some(namespace) = modules::cache_namespace(rt, object, name) {
        let keys = namespace.keys_version.get();
        if versioned(keys) && let Some(index) = dict::str_entry_index(namespace, Gc::<Str>::exact(name).expect("interned name")) {
            return Ok(Some(Plan::location(Op::LOAD_ATTR_MODULE, rt.type_of(object).version.get(), index, keys)));
        }
    }
    Ok(match attrs::probe_load(rt, object, name)? {
        LoadPlan::InlineValue { type_version, index } => Some(Plan::location(Op::LOAD_ATTR_DICT, type_version, index, 0)),
        LoadPlan::DictValue { type_version, keys_version, index } => Some(Plan::location(Op::LOAD_ATTR_DICT, type_version, index, keys_version)),
        LoadPlan::Field { type_version, field } => Some(Plan::location(Op::LOAD_ATTR_SLOT, type_version, field, 0)),
        LoadPlan::ClassValue { type_version, value, shadow } if attrs::method_hit(rt, object, type_version, shadow) => {
            Some(Plan { form: Op::LOAD_ATTR_CLASS, version: type_version, index: shadow_index(shadow), auxiliary: 0, value })
        }
        LoadPlan::TypeAttribute { type_version, class_version, value } if versioned(class_version) => {
            Some(Plan { form: Op::LOAD_ATTR_CLASS, version: type_version, index: NO_DICT_FIELD, auxiliary: class_version, value })
        }
        LoadPlan::ClassValue { .. } | LoadPlan::TypeAttribute { .. } | LoadPlan::Method { .. }
            | LoadPlan::Property { .. } | LoadPlan::Descriptor { .. } | LoadPlan::Generic => None,
    })
}

fn store_plan(rt: &mut Rt, object: Value, name: Value) -> objects::PyResult<Option<Plan>> {
    Ok(match attrs::probe_store(rt, object, name)? {
        StorePlan::InlineValue { type_version, index } => Some(Plan::location(Op::STORE_ATTR_DICT, type_version, index, 0)),
        StorePlan::DictValue { type_version, keys_version, index } => Some(Plan::location(Op::STORE_ATTR_DICT, type_version, index, keys_version)),
        StorePlan::Field { type_version, field } => Some(Plan::location(Op::STORE_ATTR_SLOT, type_version, field, 0)),
        StorePlan::Generic => None,
    })
}

fn method_plan(rt: &mut Rt, object: Value, name: Value) -> objects::PyResult<Option<Plan>> {
    Ok(match attrs::probe_method(rt, object, name)? {
        MethodPlan::Method { type_version, function, shadow } if attrs::method_hit(rt, object, type_version, shadow) => {
            Some(Plan { form: Op::LOAD_METHOD_FUNC, version: type_version, index: shadow_index(shadow), auxiliary: 0, value: function })
        }
        MethodPlan::Method { .. } | MethodPlan::Generic => None,
    })
}

// Records are prepared while Rt is borrowed. Poisoning/statistics borrow VmThread only
// after that scope ends, so no mutable runtime borrow aliases the interpreter state.
unsafe fn prepare(rt: &Rt, owner: Gc<Code>, site: *mut AttrCache, plan: Option<Plan>) -> Option<Plan> {
    let plan = plan.filter(|plan| versioned(plan.version))?;
    // SAFETY: site belongs to owner and no code is dispatched before finish().
    unsafe {
        (*site).index = plan.index;
        (*site).aux_version = plan.auxiliary;
        (*site).cached = plan.value;
    }
    if objects::object_of(plan.value).is_some() { rt.barrier(owner); }
    Some(plan)
}

unsafe fn finish(th: *mut Thread, at: *const Ins, site: *mut AttrCache, plan: Option<Plan>, canonical: Op) {
    if let Some(plan) = plan {
        // SAFETY: the previous runtime borrow ended; th and record belong to this instruction.
        unsafe {
            (*site).type_version = if quicken::poisoned(th) { POISON } else { plan.version };
            quicken::install(th, at, plan.form, &raw mut (*site).state);
        }
    } else {
        // SAFETY: live canonical instruction's state.
        unsafe { quicken::failed(th, &raw mut (*site).state, canonical) };
    }
}

/// Executes a canonical load, then samples its successful receiver without changing its result.
/// # Safety
/// th has its frame/PC published; owner owns site and at is this LOAD_ATTR's instruction start.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn load_and_specialise(th: *mut Thread, owner: Gc<Code>, at: *const Ins, site: *mut AttrCache, object: Value) -> u64 {
    let (value, plan) = {
        // SAFETY: caller published this thread, and no other runtime reference is live.
        let rt = unsafe { Rt::from_thread(th) };
        // SAFETY: immutable name of the live record.
        let name = unsafe { (*site).name };
        let value = match attribute::getattr(rt, object, name) { Ok(value) => value, Err(_) => return Value::ERR.to_bits() };
        let plan = match load_plan(rt, object, name) {
            Ok(plan) => plan,
            // Probe failures are optimization failures, not failures of the successful load.
            Err(_) => { rt.clear_exception(); None }
        };
        // SAFETY: site belongs to owner; no Python or allocation occurs while writing it.
        let plan = unsafe { prepare(rt, owner, site, plan) };
        (value, plan)
    };
    // SAFETY: short Rt borrow above ended before touching VmThread's quickening state.
    unsafe { finish(th, at, site, plan, Op::LOAD_ATTR) };
    value.to_bits()
}

/// Executes a canonical store and samples its resulting storage only after success.
/// # Safety
/// As load_and_specialise, for this STORE_ATTR instruction.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn store_and_specialise(th: *mut Thread, owner: Gc<Code>, at: *const Ins, site: *mut AttrCache, object: Value, value: Value) -> u64 {
    let plan = {
        // SAFETY: published thread, exclusively borrowed until this scope ends.
        let rt = unsafe { Rt::from_thread(th) };
        // SAFETY: live immutable site name.
        let name = unsafe { (*site).name };
        if attribute::setattr(rt, object, name, value).is_err() { return Value::ERR.to_bits(); }
        let plan = match store_plan(rt, object, name) { Ok(plan) => plan, Err(_) => { rt.clear_exception(); None } };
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
pub unsafe extern "C" fn method_and_specialise(th: *mut Thread, owner: Gc<Code>, at: *const Ins, site: *mut AttrCache, object: Value, receiver: *mut Value) -> u64 {
    let (function, self_value, plan) = {
        // SAFETY: published thread, runtime borrow ends before quickening touches VmThread.
        let rt = unsafe { Rt::from_thread(th) };
        // SAFETY: live record's immutable name.
        let name = unsafe { (*site).name };
        let (function, self_value) = match method_lookup(rt, object, name) { Ok(pair) => pair, Err(_) => return Value::ERR.to_bits() };
        let plan = match method_plan(rt, object, name) { Ok(plan) => plan, Err(_) => { rt.clear_exception(); None } };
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

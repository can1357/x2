//! Leaves shared by the two JS baseline backends. A miss has not executed any user code or
//! changed any output slot, so the interpreter can run the original instruction.

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::{Gc, Rt};

use super::MISS;
use vm::code::{AttrCache, ItemCache};
use vm::jit_api::{js_cache, js_fast_binop, js_fast_unary};

/// Returns the value of a live guarded attribute, or [`MISS`].
pub(super) unsafe extern "C" fn get_prop(
    th: *mut Thread,
    site: *const AttrCache,
    object: Value,
) -> u64 {
    // SAFETY: TH is live; the verified site belongs to the executing code and no callback
    // can run during these probes.
    let rt = unsafe { Rt::from_thread_ref(th) };
    let cache = unsafe { &*site };
    if let Some(v) = js_cache::get_prop_hit(rt, cache, object) {
        return v.to_bits();
    }

    // While a site is training, let the instruction count down, install or retire its PIC.
    // Once it stays canonical, don't leave compiled code just to read an own data property.
    // A prototype miss, accessor or Python comparison still needs the original instruction.
    if cache.state.counter != vm::quicken::DISABLED {
        return MISS;
    }
    let Some(map) = Gc::<Dict>::exact(object) else { return MISS };
    let name = cache.name;
    if dict::metadata(map).is_some() && vm::js_runtime::is_accessor(rt, map, name) {
        return MISS;
    }
    let Some(value) = dict::lookup_fast(rt, map, name).flatten() else { return MISS };
    if objects::runtime::is_lazy_import(value) {
        return MISS;
    }
    value.to_bits()
}

/// Overwrites a live guarded attribute, or declines without a store.
pub(super) unsafe extern "C" fn set_prop(
    th: *mut Thread,
    site: *const AttrCache,
    object: Value,
    value: Value,
) -> u64 {
    // SAFETY: As in get_prop. The guarded store includes the write barrier.
    let (rt, site) = unsafe { (Rt::from_thread_ref(th), &*site) };
    if js_cache::set_prop_hit(rt, site, object, value) {
        Value::NONE.to_bits()
    } else {
        MISS
    }
}

/// Loads a guarded callable and writes its receiver to the method window.
pub(super) unsafe extern "C" fn load_method(
    th: *mut Thread,
    site: *const AttrCache,
    object: Value,
    receiver: *mut Value,
) -> u64 {
    // SAFETY: As in get_prop. The caller passes the verified R[A+2] for the receiver.
    let (rt, site) = unsafe { (Rt::from_thread_ref(th), &*site) };
    let Some((callable, self_value)) = js_cache::load_method_hit(rt, site, object) else {
        return MISS;
    };
    // SAFETY: No allocation or callbacks have run; write only on success, before R[A].
    unsafe { receiver.write(self_value) };
    callable.to_bits()
}

/// Returns the current value of a guarded index, or [`MISS`].
pub(super) unsafe extern "C" fn get_elem(
    _th: *mut Thread,
    site: *const ItemCache,
    object: Value,
    key: Value,
) -> u64 {
    // SAFETY: The site is owned by the running code and the probe cannot re-enter.
    js_cache::get_elem_hit(unsafe { &*site }, object, key).map_or(MISS, Value::to_bits)
}

/// Overwrites a guarded index with the required GC barrier, or declines without a store.
pub(super) unsafe extern "C" fn set_elem(
    th: *mut Thread,
    site: *const ItemCache,
    object: Value,
    key: Value,
    value: Value,
) -> u64 {
    // SAFETY: As in set_prop.
    let (rt, site) = unsafe { (Rt::from_thread_ref(th), &*site) };
    if js_cache::set_elem_hit(rt, site, object, key, value) {
        Value::NONE.to_bits()
    } else {
        MISS
    }
}

/// A preselected primitive unary leaf; unsupported operators do not need a template.
pub(super) fn unary(op: u32) -> Option<*const ()> {
    use compiler::opflags as f;
    let leaf: extern "C" fn(Value) -> u64 = match op {
        f::JS_UNARY_POS => unary_value::<{ f::JS_UNARY_POS }>,
        f::JS_UNARY_NEG => unary_value::<{ f::JS_UNARY_NEG }>,
        f::JS_UNARY_BITNOT => unary_value::<{ f::JS_UNARY_BITNOT }>,
        f::JS_UNARY_TONUMERIC => unary_value::<{ f::JS_UNARY_TONUMERIC }>,
        f::JS_UNARY_INC => unary_value::<{ f::JS_UNARY_INC }>,
        f::JS_UNARY_DEC => unary_value::<{ f::JS_UNARY_DEC }>,
        _ => return None,
    };
    Some(leaf as *const ())
}

extern "C" fn unary_value<const OP: u32>(operand: Value) -> u64 {
    js_fast_unary(OP, operand).map_or(MISS, Value::to_bits)
}

/// Neither backend has a floating remainder instruction with JS semantics, including when
/// the quotient would overflow or the dividend's remainder is `-0`.
pub(super) extern "C" fn remainder(left: Value, right: Value) -> u64 {
    js_fast_binop(compiler::opflags::JS_OP_MOD, left, right).map_or(MISS, Value::to_bits)
}

/// `ToBoolean` of a JS `BigInt` (`0n` is its one falsy value).
pub(super) extern "C" fn truthy(value: Value) -> u64 {
    u64::from(vm::js_runtime::js_truthy(value))
}

/// The nontrivial strict equality cases (distinct strings, Python big ints, or JS `BigInt`s
/// of the same kind).
pub(super) extern "C" fn strict_eq(left: Value, right: Value) -> u64 {
    u64::from(vm::js_runtime::js_strict_eq(left, right))
}

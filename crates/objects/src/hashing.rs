//! `hash(value)`.
//!
//! **Numeric invariant.** Equal numbers hash equally across `int`, `bool` and `float`
//! (`hash(1) == hash(1.0) == hash(True)`): every numeric hash is the value reduced modulo
//! `2**61 - 1` (Python's documented scheme). An immediate int is far inside that modulus, so
//! its hash is the int itself; `int::hash` and `float::hash` implement the reduction for big
//! ints and floats.
//!
//! **`-1` is reserved** (it means "error" in CPython's C API, and Python preserves the rule):
//! every hash this module returns maps `-1` to `-2`, including results of user `__hash__`.
//!
//! Per-type entry points used here: `int::hash`, `int::to_i64`, `int::to_exact`,
//! `float::hash`, `string::hash`, `tuple::hash`; each returns a hash already following the
//! `-1` rule.

use core::hint::cold_path;

use abi::{Kind, Value};

use crate::call::call_method_value;
use crate::error::{Exc, PyResult, Raised};
use crate::instance;
use crate::layout::Gc;
use crate::names::Slot;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::TypeFlags;
use crate::{float, int};

/// The modulus of numeric hashes, `2**61 - 1`; `sys.hash_info.modulus`.
pub const MODULUS: i64 = (1 << 61) - 1;

/// `hash(value)`.
pub fn hash(rt: &mut Rt, value: Value) -> PyResult<i64> {
    match value.kind() {
        Kind::Int | Kind::Bool => return Ok(reserve(value.as_int())),
        Kind::Float => return Ok(float::hash(value.as_f64())),
        Kind::BigInt => return Ok(int::hash(value)),
        Kind::List | Kind::Dict => return Err(unhashable(rt, value)),
        Kind::Special if value.is_undefined() => return Ok(instance::UNDEFINED_HASH),
        _ => {}
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        return Ok(string::hash(rt, text));
    }
    if let Some(items) = Gc::<Tuple>::exact(value) {
        rt.check_native_stack(" while hashing a tuple")?;
        return tuple::hash(rt, items);
    }
    let method = match rt.type_of(value).slot(Slot::Hash) {
        Some(method) if !method.is_none() => method,
        _ => {
            cold_path();
            return Err(unhashable(rt, value));
        }
    };
    let result = call_method_value(rt, method, value, &[], Value::NONE)?;
    hash_result(rt, result)
}

/// Compute `CPython`'s raw keyed source hash using `SipHash-1-3` with key `[key, 0]`.
#[inline]
pub fn keyed_hash(data: &[u8], key: u64) -> u64 {
    string::siphash13(data, [key, 0])
}

/// Hash a raw buffer with the runtime key, returning zero for empty input and reserving -1.
pub fn hash_bytes(rt: &Rt, data: &[u8]) -> i64 {
    if data.is_empty() {
        0
    } else {
        reserve(string::siphash13(data, rt.shared.get().hash_key) as i64)
    }
}

/// `object.__hash__` of `value`: its rotated `id()` (CPython's `_Py_HashPointer`),
/// with the `-1` rule applied, as `hash()` reduces what `object.__hash__` returns.
#[inline(always)]
pub const fn identity(value: Value) -> i64 {
    reserve((value.id() as u64).rotate_right(4) as i64)
}

/// The hash of an immediate int, with the `-1` rule applied.
#[inline(always)]
pub const fn reserve(hash: i64) -> i64 {
    if hash == -1 { -2 } else { hash }
}

/// Converts what a user `__hash__` returned: an int that fits 64 bits is the hash itself
/// (`-1` → `-2`); a bigger int is reduced like any int; anything else is a `TypeError`.
pub fn hash_result(rt: &mut Rt, result: Value) -> PyResult<i64> {
    let exact = if result.is_int_or_bool() || result.is_bigint() {
        result
    } else if rt.has_type_flags(result, TypeFlags::INT_SUBCLASS) {
        int::to_exact(rt, result)?
    } else {
        return Err(rt.raise(Exc::TypeError, "__hash__ method should return an integer"));
    };
    if exact.is_int_or_bool() {
        return Ok(reserve(exact.as_int()));
    }
    Ok(match int::to_i64(exact) {
        Some(fits) => reserve(fits),
        None => int::hash(exact),
    })
}

/// The `TypeError` for values whose type sets `__hash__ = None` or has no `__hash__`.
fn unhashable(rt: &mut Rt, value: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format_args!("unhashable type: '{}'", rt.type_name(value)),
    )
}

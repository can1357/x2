//! Conversions between JavaScript values and the 64-bit argument and result slots of a C
//! call, with the semantics of Bun's engine (`JSC::FFI::writeSlotFromJSValue` and
//! `jsValueFromSlot` at bun-v1.4.4):
//!
//! - integers up to 32 bits wrap (`ToInt32`/`ToUint32`); strings and symbols throw; `bool`
//!   takes `ToBoolean` of anything;
//! - 64-bit integers take numbers (modulo 2^64) and BigInts (their low 64 bits), nothing else;
//! - floating point takes `ToNumber` except strings and symbols;
//! - pointers take `null`/`undefined` (0), numbers (truncated as the CPU does), BigInts,
//!   typed arrays, `DataView`s, `ArrayBuffer`s, and objects with a numeric `ptr` property;
//!   a `cstring` argument also takes a JavaScript string, copied as UTF-8 into the call's
//!   arena and freed when the call returns;
//! - results: `i64`/`u64` are BigInts, the `_fast` variants numbers when within 2^53 − 1,
//!   pointers `null`, numbers or BigInts, `cstring` a string (UTF-8, else Latin-1) or `null`.

use std::ffi::CString;

use abi::Value;
use objects::string::Str;
use objects::{Gc, PyResult, Rt, int};

use super::super::buffers::{self, array_buffer};
use super::super::ops_helpers::{get_prop, js_to_int32, js_to_number, js_to_uint32, js_truthy};
use super::super::{bigint, int_value, is_js_object, name, new_str, rust_text, symbols, type_error};
use super::types::FfiType;

/// `2^53 − 1`, the largest integer every double represents exactly.
pub(super) const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// What a call's conversions keep until it returns: the C strings made from JavaScript
/// strings (`cstring` arguments), and the argument slots read from views and
/// `ArrayBuffer`s, which a later argument's conversion (a `valueOf`, a `ptr` getter) may
/// detach, transfer or resize before the call.
#[derive(Default)]
pub(super) struct Arena {
    strings: Vec<CString>,
    /// The caller's slot, the argument's type and its value (rooted by the caller).
    spans: Vec<(*mut u64, FfiType, Value)>,
}

impl Arena {
    /// Copies `text` as a NUL-terminated string the arena owns; its address.
    fn hold(&mut self, text: &str) -> u64 {
        // A JavaScript string with a NUL ends at it, as the C side reads it.
        let bytes = text.split('\0').next().unwrap_or_default();
        let owned = CString::new(bytes).expect("no interior NUL");
        let address = owned.as_ptr() as u64;
        self.strings.push(owned);
        address
    }

    /// Records that `*slot` holds the [`span_slot`] of `value` as a `ty` argument.
    pub(super) fn track(&mut self, slot: *mut u64, ty: FfiType, value: Value) {
        self.spans.push((slot, ty, value));
    }

    /// Rewrites every tracked slot from its value's current span, once the last argument
    /// is converted.
    pub(super) fn settle(&self) {
        for &(slot, ty, value) in &self.spans {
            if let Some(current) = span_slot(ty, value) {
                // SAFETY: `track` received the caller's slot, live until its call returns.
                unsafe { slot.write(current) };
            }
        }
    }
}

/// `bun:ffi cannot convert argument to '<type>'`.
pub(super) fn cannot_convert(rt: &mut Rt, ty: FfiType) -> objects::Raised {
    type_error(rt, format_args!("bun:ffi cannot convert argument to '{}'", ty.name()))
}

/// The low 64 bits of a JS BigInt's two's complement (`BigInt.asUintN(64, n)`).
pub(super) fn bigint_bits(value: Value) -> Option<u64> {
    let integer = bigint::integer(value)?;
    Some(int::with_big(integer, |big| {
        let (sign, digits) = big.to_u64_digits();
        let low = digits.first().copied().unwrap_or(0);
        if sign == num_bigint::Sign::Minus { low.wrapping_neg() } else { low }
    }))
}

/// A JS BigInt holding `value`.
pub(super) fn new_bigint(rt: &mut Rt, value: i128) -> PyResult<Value> {
    let integer = int::from_i128(rt, value)?;
    bigint::from_int(rt, integer)
}

/// A pointer as JavaScript sees it (`pointerToJSValue`): `null` for 0, a number up to
/// 2^53 − 1, a BigInt above.
pub(super) fn pointer_value(rt: &mut Rt, address: u64) -> PyResult<Value> {
    if address == 0 {
        return Ok(Value::NONE);
    }
    if address <= MAX_SAFE_INTEGER {
        return Ok(int_value(address as i64));
    }
    new_bigint(rt, i128::from(address))
}

/// A JS number as a double, `None` for any other value.
fn number(value: Value) -> Option<f64> {
    if value.is_int() {
        Some(value.as_int() as f64)
    } else if value.is_float() {
        Some(value.as_f64())
    } else {
        None
    }
}

/// `toInt64` of a double: the integer part modulo 2^64 (0 for NaN and infinities).
pub(super) fn double_to_int64_modular(value: f64) -> u64 {
    if !value.is_finite() {
        return 0;
    }
    let truncated = value.trunc();
    if truncated.abs() < 9_223_372_036_854_775_808.0 {
        return truncated as i64 as u64;
    }
    const TWO_64: f64 = 18_446_744_073_709_551_616.0;
    // Doubles this large are multiples of 2^11, so the remainder and its complement are exact.
    let mut remainder = truncated % TWO_64;
    if remainder < 0.0 {
        remainder += TWO_64;
    }
    if remainder >= TWO_64 { 0 } else { remainder as u64 }
}

/// `doubleToInt64`: the CPU's truncating conversion (arm64 `fcvtzs` saturates and maps NaN
/// to 0; x86-64 `cvttsd2si` gives `i64::MIN` for both).
pub(super) fn double_to_int64_hardware(value: f64) -> i64 {
    #[cfg(target_arch = "x86_64")]
    {
        if value.is_nan() || value >= 9_223_372_036_854_775_808.0 || value < -9_223_372_036_854_775_808.0 {
            return i64::MIN;
        }
        value as i64
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        value as i64
    }
}

/// The address and byte length a typed array or `DataView` views.
fn view(value: Value) -> Option<(*mut u8, usize)> {
    buffers::view_bytes(&value)
}

/// The slot a view or an `ArrayBuffer` gives as an argument of type `ty`, read without
/// running JavaScript: its data address for a `buffer` (views only) or a pointer, its byte
/// length for a `buffer_length` (views only); `None` for any other value or type.
pub(super) fn span_slot(ty: FfiType, value: Value) -> Option<u64> {
    match ty {
        FfiType::Buffer => view(value).map(|(data, _)| data as u64),
        FfiType::BufferLength => view(value).map(|(_, length)| length as u64),
        FfiType::Ptr | FfiType::CString | FfiType::Function => view(value)
            .map(|(data, _)| data as u64)
            .or_else(|| array_buffer(&value).map(|buffer| buffer.cell().data() as u64)),
        _ => None,
    }
}

fn is_string(value: Value) -> bool {
    Gc::<Str>::exact(value).is_some()
}

/// Bun's `writeSlotFromJSValue`: the slot `value` passes as an argument of type `ty`.
/// `arena` holds strings passed as `cstring`; without one a JavaScript string throws (a
/// callback's result).
///
/// # Errors
/// The `TypeError`s above; conversions that run JavaScript (`valueOf`, a `ptr` getter)
/// propagate its exceptions.
pub(super) fn write_slot(rt: &mut Rt, ty: FfiType, value: Value, arena: Option<&mut Arena>) -> PyResult<u64> {
    match ty {
        FfiType::Bool => Ok(u64::from(js_truthy(value))),
        FfiType::Char
        | FfiType::I8
        | FfiType::U8
        | FfiType::I16
        | FfiType::U16
        | FfiType::I32
        | FfiType::U32 => {
            let bits = if let Some(bits) = bigint_bits(value) {
                bits
            } else if is_string(value) || symbols::is_symbol(rt, value) {
                return Err(cannot_convert(rt, ty));
            } else if ty == FfiType::U32 {
                u64::from(js_to_uint32(rt, value)?)
            } else {
                js_to_int32(rt, value)? as i64 as u64
            };
            Ok(narrow(ty, bits))
        }
        FfiType::I64 | FfiType::U64 | FfiType::I64Fast | FfiType::U64Fast => {
            if value.is_int() {
                return Ok(value.as_int() as u64);
            }
            if value.is_float() {
                return Ok(double_to_int64_modular(value.as_f64()));
            }
            bigint_bits(value).ok_or_else(|| cannot_convert(rt, ty))
        }
        FfiType::F64 | FfiType::F32 => {
            if is_string(value) || symbols::is_symbol(rt, value) {
                return Err(cannot_convert(rt, ty));
            }
            let float = if let Some(float) = number(value) {
                float
            } else if value.is_undefined() {
                f64::NAN
            } else if let Some(integer) = bigint::integer(value) {
                bigint::to_f64(rt, integer)
            } else {
                js_to_number(rt, value)?
            };
            Ok(if ty == FfiType::F64 { float.to_bits() } else { u64::from((float as f32).to_bits()) })
        }
        FfiType::Ptr | FfiType::CString | FfiType::Function | FfiType::Buffer => {
            write_pointer(rt, ty, value, arena)
        }
        FfiType::BufferLength => span_slot(ty, value)
            .ok_or_else(|| type_error(rt, "bun:ffi 'buffer_length' argument must be a TypedArray or DataView")),
        FfiType::NapiValue => Ok(value.to_bits()),
        FfiType::Void | FfiType::NapiEnv => Ok(0),
    }
}

/// The slow conversion of a `cc()` wrapper ([`super::codegen::Flavor::Compiled`]), as
/// Bun's `Bun__FFI__jsValueToSlotSlow` and the `FFI.h` helpers that call it do it.
///
/// # Errors
/// The engine's `TypeError`s; a JavaScript string for a pointer.
pub(super) fn write_compiled_slot(rt: &mut Rt, ty: FfiType, value: Value) -> PyResult<u64> {
    if let Some((data, _)) = view(value) {
        match ty {
            FfiType::U64 | FfiType::U64Fast => {
                let length = buffers::typed_array(&value).map_or_else(|| view(value).map_or(0, |(_, bytes)| bytes), |array| array.length());
                return Ok(length as u64);
            }
            FfiType::Ptr | FfiType::CString | FfiType::Function | FfiType::Buffer => return Ok(data as u64),
            _ => {}
        }
    }
    let pointer = matches!(ty, FfiType::Ptr | FfiType::CString | FfiType::Function);
    if pointer && is_js_object(value) && array_buffer(&value).is_none() {
        let key = name(rt, "ptr")?;
        let own = super::super::properties::reflect_own(rt, value, key)?.filter(|property| !property.accessor());
        let inner = own.map_or(Value::UNDEFINED, |property| property.value());
        if number(inner).is_none() && bigint::integer(inner).is_none() {
            return Err(cannot_convert(rt, ty));
        }
        return write_slot(rt, ty, inner, None);
    }
    write_slot(rt, ty, value, None)
}

/// A converted 32-bit-or-narrower integer, sign- or zero-extended from its width.
fn narrow(ty: FfiType, bits: u64) -> u64 {
    match ty {
        FfiType::Char | FfiType::I8 => bits as i8 as i64 as u64,
        FfiType::U8 => u64::from(bits as u8),
        FfiType::I16 => bits as i16 as i64 as u64,
        FfiType::U16 => u64::from(bits as u16),
        FfiType::I32 => bits as i32 as i64 as u64,
        _ => u64::from(bits as u32),
    }
}

fn write_pointer(rt: &mut Rt, ty: FfiType, value: Value, arena: Option<&mut Arena>) -> PyResult<u64> {
    if ty == FfiType::Buffer {
        return span_slot(ty, value)
            .ok_or_else(|| type_error(rt, "bun:ffi 'buffer' argument must be a TypedArray or DataView"));
    }
    if value.is_none() || value.is_undefined() {
        if ty == FfiType::Function {
            return Err(type_error(
                rt,
                "bun:ffi: expected a callback (a JSCallback or an FFI function) but got undefined/null",
            ));
        }
        return Ok(0);
    }
    if value.is_int() {
        return Ok(value.as_int() as u64);
    }
    if value.is_float() {
        return Ok(double_to_int64_hardware(value.as_f64()) as u64);
    }
    if let Some(bits) = bigint_bits(value) {
        return Ok(bits);
    }
    if !value.is_heap() || symbols::is_symbol(rt, value) {
        return Err(cannot_convert(rt, ty));
    }
    if let Some(slot) = span_slot(ty, value) {
        return Ok(slot);
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        if ty != FfiType::CString {
            return Err(type_error(rt, "To convert a string to a pointer, encode it as a buffer"));
        }
        let Some(arena) = arena else {
            return Err(type_error(
                rt,
                "bun:ffi: a JavaScript string is not valid here; return it from a 'cstring'-returning callback, or pass a pointer/TypedArray",
            ));
        };
        return Ok(arena.hold(&rust_text(text)));
    }
    let key = name(rt, "ptr")?;
    let inner = get_prop(rt, value, key)?;
    if number(inner).is_some() || bigint::integer(inner).is_some() {
        return write_pointer(rt, ty, inner, arena);
    }
    Err(cannot_convert(rt, ty))
}

/// Bun's `jsValueFromSlot`: the JavaScript value of a result (or callback argument) slot.
///
/// # Errors
/// Allocation failures.
pub(super) fn slot_value(rt: &mut Rt, ty: FfiType, slot: u64) -> PyResult<Value> {
    Ok(match ty {
        FfiType::Char | FfiType::I8 => int_value(i64::from(slot as i8)),
        FfiType::U8 => int_value(i64::from(slot as u8)),
        FfiType::I16 => int_value(i64::from(slot as i16)),
        FfiType::U16 => int_value(i64::from(slot as u16)),
        FfiType::I32 => int_value(i64::from(slot as i32)),
        FfiType::U32 => int_value(i64::from(slot as u32)),
        FfiType::Bool => Value::from_bool(slot != 0),
        FfiType::I64 => return new_bigint(rt, i128::from(slot as i64)),
        FfiType::U64 | FfiType::BufferLength => return new_bigint(rt, i128::from(slot)),
        FfiType::I64Fast => {
            let signed = slot as i64;
            if signed.unsigned_abs() <= MAX_SAFE_INTEGER {
                int_value(signed)
            } else {
                return new_bigint(rt, i128::from(signed));
            }
        }
        FfiType::U64Fast => {
            if slot < MAX_SAFE_INTEGER {
                int_value(slot as i64)
            } else {
                return new_bigint(rt, i128::from(slot));
            }
        }
        FfiType::F64 => Value::from_f64(f64::from_bits(slot)),
        FfiType::F32 => Value::from_f64(f64::from(f32::from_bits(slot as u32))),
        FfiType::CString => return cstring_value(rt, slot as usize as *const u8),
        FfiType::Ptr | FfiType::Function | FfiType::Buffer => return pointer_value(rt, slot),
        FfiType::NapiValue => Value::from_bits(slot),
        FfiType::Void | FfiType::NapiEnv => Value::UNDEFINED,
    })
}

/// The NUL-terminated string at `address` as JavaScript reads a `cstring` result: UTF-8, or
/// Latin-1 when it is not valid UTF-8; `null` for a null pointer.
///
/// # Errors
/// Allocation failures.
pub(super) fn cstring_value(rt: &mut Rt, address: *const u8) -> PyResult<Value> {
    if address.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: a non-null `cstring` result points at a NUL-terminated string; that is the
    // contract the declaration states for the C function.
    let bytes = unsafe { std::ffi::CStr::from_ptr(address.cast()) }.to_bytes();
    decode(rt, bytes)
}

/// `String::fromUTF8WithLatin1Fallback`.
///
/// # Errors
/// Allocation failures.
pub(super) fn decode(rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
    match std::str::from_utf8(bytes) {
        Ok(text) => new_str(rt, text),
        Err(_) => {
            let text: String = bytes.iter().map(|&byte| char::from(byte)).collect();
            new_str(rt, &text)
        }
    }
}

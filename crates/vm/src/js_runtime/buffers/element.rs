//! Typed-array element kinds, raw element memory access and the `ECMAScript` conversions of
//! element reads and writes (`ToNumber`/`ToBigInt` wrapping, clamping, rounding, `ToIndex`).
//!
//! Element bits are the logical value of an element in the low `width` bytes of a `u64`:
//! [`load`]/[`store`] move them to and from memory in native byte order, `DataView` in the
//! requested one. Floats read from memory are boxed through `Value::from_f64`, which
//! canonicalises every NaN payload, so arbitrary bytes can never forge a tagged value.

use abi::Value;
use objects::string::Str;
use objects::{Gc, PyResult, Rt, buffer, int};

use crate::js_runtime::ops_helpers::{
    is_js_space, is_primitive, js_to_int32_f64, js_to_number, number_to_text, to_primitive,
};
use crate::js_runtime::{range_error, rust_text, syntax_error, type_error};

/// The element type of a typed array. The discriminant is what `JsTypedArray` stores and what
/// compiled traces compare against: `0..=10` are frozen, `F16` was added after them.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElemKind {
    /// `Int8Array`.
    I8 = 0,
    /// `Uint8Array`.
    U8 = 1,
    /// `Uint8ClampedArray`.
    U8Clamped = 2,
    /// `Int16Array`.
    I16 = 3,
    /// `Uint16Array`.
    U16 = 4,
    /// `Int32Array`.
    I32 = 5,
    /// `Uint32Array`.
    U32 = 6,
    /// `Float32Array`.
    F32 = 7,
    /// `Float64Array`.
    F64 = 8,
    /// `BigInt64Array`.
    BigI64 = 9,
    /// `BigUint64Array`.
    BigU64 = 10,
    /// `Float16Array`.
    F16 = 11,
}

impl ElemKind {
    /// Every kind, indexed by discriminant.
    pub const ALL: [Self; 12] = [
        Self::I8,
        Self::U8,
        Self::U8Clamped,
        Self::I16,
        Self::U16,
        Self::I32,
        Self::U32,
        Self::F32,
        Self::F64,
        Self::BigI64,
        Self::BigU64,
        Self::F16,
    ];

    /// The kind with discriminant `tag`.
    pub const fn from_tag(tag: u8) -> Option<Self> {
        if (tag as usize) < Self::ALL.len() { Some(Self::ALL[tag as usize]) } else { None }
    }

    /// `log2` of the element width.
    pub const fn shift(self) -> u32 {
        match self {
            Self::I8 | Self::U8 | Self::U8Clamped => 0,
            Self::I16 | Self::U16 | Self::F16 => 1,
            Self::I32 | Self::U32 | Self::F32 => 2,
            Self::F64 | Self::BigI64 | Self::BigU64 => 3,
        }
    }

    /// Bytes per element (`BYTES_PER_ELEMENT`).
    pub const fn width(self) -> usize {
        1 << self.shift()
    }

    /// The PEP 3118 (`struct`) format of one element, native byte order.
    pub const fn format(self) -> &'static str {
        match self {
            Self::I8 => "b",
            Self::U8 | Self::U8Clamped => "B",
            Self::I16 => "h",
            Self::U16 => "H",
            Self::I32 => "i",
            Self::U32 => "I",
            Self::F16 => "e",
            Self::F32 => "f",
            Self::F64 => "d",
            Self::BigI64 => "q",
            Self::BigU64 => "Q",
        }
    }

    /// The JS constructor name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::I8 => "Int8Array",
            Self::U8 => "Uint8Array",
            Self::U8Clamped => "Uint8ClampedArray",
            Self::I16 => "Int16Array",
            Self::U16 => "Uint16Array",
            Self::I32 => "Int32Array",
            Self::U32 => "Uint32Array",
            Self::F16 => "Float16Array",
            Self::F32 => "Float32Array",
            Self::F64 => "Float64Array",
            Self::BigI64 => "BigInt64Array",
            Self::BigU64 => "BigUint64Array",
        }
    }

    /// Whether elements are BigInts (content type `BigInt` rather than `Number`).
    pub const fn is_bigint(self) -> bool {
        matches!(self, Self::BigI64 | Self::BigU64)
    }

    /// Whether elements are floating point.
    pub const fn is_float(self) -> bool {
        matches!(self, Self::F16 | Self::F32 | Self::F64)
    }

    /// Whether copying an element of `source` into one of `self` keeps its bits: the same
    /// kind, or integers of one width where the target wraps (not `Uint8ClampedArray`, which
    /// clamps a negative `Int8Array` element to 0).
    pub const fn copies_bits_from(self, source: Self) -> bool {
        if self as u8 == source as u8 {
            return true;
        }
        if self.is_float() || source.is_float() || matches!(self, Self::U8Clamped) {
            return false;
        }
        self.shift() == source.shift()
    }
}

/// Reads the `width`-byte element at `at` in native byte order.
///
/// # Safety
/// `at..at + width` is readable; alignment is not required.
#[inline(always)]
pub unsafe fn load(at: *const u8, width: usize) -> u64 {
    // SAFETY: the caller guarantees `width` readable bytes; unaligned reads are used.
    unsafe {
        match width {
            1 => u64::from(at.read()),
            2 => u64::from(at.cast::<u16>().read_unaligned()),
            4 => u64::from(at.cast::<u32>().read_unaligned()),
            _ => at.cast::<u64>().read_unaligned(),
        }
    }
}

/// Writes the low `width` bytes of `bits` at `at` in native byte order.
///
/// # Safety
/// `at..at + width` is writable; alignment is not required.
#[inline(always)]
pub unsafe fn store(at: *mut u8, width: usize, bits: u64) {
    // SAFETY: the caller guarantees `width` writable bytes; unaligned writes are used.
    unsafe {
        match width {
            1 => at.write(bits as u8),
            2 => at.cast::<u16>().write_unaligned(bits as u16),
            4 => at.cast::<u32>().write_unaligned(bits as u32),
            _ => at.cast::<u64>().write_unaligned(bits),
        }
    }
}

/// A small int as an immediate value; every 8/16/32-bit element fits.
#[inline(always)]
fn small(value: i64) -> Value {
    Value::int(value).expect("a 32-bit element fits an immediate int")
}

/// A float element boxed for JS. `Value::from_f64` canonicalises NaN (keeping the sign), so
/// a NaN payload read from user bytes never becomes a tagged value.
#[inline(always)]
pub fn float_value(f: f64) -> Value {
    Value::from_f64(f)
}

/// The JS value of element bits: an immediate int for 8–32-bit kinds, a float for float
/// kinds, and a JS BigInt for the signed and unsigned 64-bit integer kinds.
///
/// # Errors
/// Propagates allocation failures for BigInt elements.
#[inline]
pub fn decode(rt: &mut Rt, kind: ElemKind, bits: u64) -> PyResult<Value> {
    if kind.is_bigint() {
        let n = int::from_i128(rt, integer(kind, bits))?;
        return super::super::bigint::from_int(rt, n);
    }
    Ok(decode_number(kind, bits))
}

/// The JS value of element bits of a Number kind, allocating nothing: what [`decode`] gives,
/// shared with the compiled-code element loads so every tier sees one representation.
/// A BigInt kind is a caller error (its elements need allocation).
#[inline(always)]
pub fn decode_number(kind: ElemKind, bits: u64) -> Value {
    match kind {
        ElemKind::I8 => small(i64::from(bits as u8 as i8)),
        ElemKind::U8 | ElemKind::U8Clamped => small(i64::from(bits as u8)),
        ElemKind::I16 => small(i64::from(bits as u16 as i16)),
        ElemKind::U16 => small(i64::from(bits as u16)),
        ElemKind::I32 => small(i64::from(bits as u32 as i32)),
        ElemKind::U32 => small(i64::from(bits as u32)),
        ElemKind::F16 => float_value(buffer::half_to_f64(bits as u16)),
        ElemKind::F32 => float_value(f64::from(f32::from_bits(bits as u32))),
        ElemKind::F64 => float_value(f64::from_bits(bits)),
        ElemKind::BigI64 | ElemKind::BigU64 => unreachable!("BigInt elements are decoded by `decode`"),
    }
}

/// The integer value of bits of an integer kind (8–64 bits, BigInt kinds included).
pub const fn integer(kind: ElemKind, bits: u64) -> i128 {
    match kind {
        ElemKind::I8 => bits as u8 as i8 as i128,
        ElemKind::I16 => bits as u16 as i16 as i128,
        ElemKind::I32 => bits as u32 as i32 as i128,
        ElemKind::BigI64 => bits as i64 as i128,
        ElemKind::U8 | ElemKind::U8Clamped => bits as u8 as i128,
        ElemKind::U16 => bits as u16 as i128,
        ElemKind::U32 => bits as u32 as i128,
        ElemKind::BigU64 => bits as i128,
        ElemKind::F16 | ElemKind::F32 | ElemKind::F64 => 0,
    }
}

/// The number value of bits of a Number kind.
pub fn number(kind: ElemKind, bits: u64) -> f64 {
    match kind {
        ElemKind::F16 => buffer::half_to_f64(bits as u16),
        ElemKind::F32 => f64::from(f32::from_bits(bits as u32)),
        ElemKind::F64 => f64::from_bits(bits),
        _ => integer(kind, bits) as f64,
    }
}

/// Bits of `kind` for an integral number already in hand (the `ToInt32`-then-wrap of the
/// integer kinds is the truncation [`store`] performs).
pub fn from_int(kind: ElemKind, value: i64) -> u64 {
    match kind {
        ElemKind::U8Clamped => value.clamp(0, 255) as u64,
        ElemKind::F16 => u64::from(to_half(value as f64)),
        ElemKind::F32 => u64::from((value as f32).to_bits()),
        ElemKind::F64 => (value as f64).to_bits(),
        _ => value as u64,
    }
}

/// Bits of a Number kind for a number (`ToInt32` and wrap, clamp with ties-to-even, or
/// rounding to the float width).
pub fn from_number(kind: ElemKind, value: f64) -> u64 {
    match kind {
        ElemKind::U8Clamped => {
            if value.is_nan() || value <= 0.0 {
                0
            } else if value >= 255.0 {
                255
            } else {
                value.round_ties_even() as u64
            }
        }
        ElemKind::F16 => u64::from(to_half(value)),
        ElemKind::F32 => u64::from((value as f32).to_bits()),
        ElemKind::F64 => value.to_bits(),
        ElemKind::BigI64 | ElemKind::BigU64 => value as i64 as u64,
        _ => u64::from(js_to_int32_f64(value) as u32),
    }
}

/// IEEE binary16 bits, overflowing to a signed infinity as JS requires.
fn to_half(value: f64) -> u16 {
    buffer::f64_to_half(value).unwrap_or(if value.is_sign_negative() { 0xFC00 } else { 0x7C00 })
}

/// Converts element bits of `source` into bits of `target` without running guest code; both
/// kinds have one content type.
pub fn convert(source: ElemKind, target: ElemKind, bits: u64) -> u64 {
    if target.copies_bits_from(source) || (source.is_bigint() && target.is_bigint()) {
        return bits;
    }
    if source.is_float() {
        from_number(target, number(source, bits))
    } else {
        from_int(target, integer(source, bits) as i64)
    }
}

/// Converts `value` for a store into a `kind` element: `ToNumber` or `ToBigInt`, which may
/// run guest `valueOf`/`toString` code (detaching or resizing any buffer). Callers coerce
/// first and look up the destination span afterwards.
///
/// # Errors
/// Errors of the conversion (`TypeError` for a non-BigInt into a BigInt kind).
#[inline]
pub fn encode(rt: &mut Rt, kind: ElemKind, value: Value) -> PyResult<u64> {
    if kind.is_bigint() {
        return to_bigint64(rt, value);
    }
    if value.is_int() {
        return Ok(from_int(kind, value.as_int()));
    }
    let number = js_to_number(rt, value)?;
    Ok(from_number(kind, number))
}

/// `ToBigInt64`/`ToBigUint64` as raw two's-complement bits. BigInts and bools convert;
/// Numbers, `undefined` and `null` raise `TypeError`. Strings use `StringToBigInt`.
///
/// # Errors
/// As described; plus errors of a guest `valueOf`/`toString`.
pub fn to_bigint64(rt: &mut Rt, value: Value) -> PyResult<u64> {
    if value.is_bool() {
        return Ok(u64::from(value.as_bool()));
    }
    if let Some(n) = super::super::bigint::integer(value) {
        if let Some(small) = int::operand_small(n) {
            return Ok(small as u64);
        }
        let magnitude = int::with_big(n, |n| n.magnitude().iter_u64_digits().next().unwrap_or(0));
        return Ok(if int::is_negative(n) { magnitude.wrapping_neg() } else { magnitude });
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        let source = rust_text(text);
        return parse_bigint64(&source).ok_or_else(|| syntax_error(rt, format_args!("Cannot convert {source} to a BigInt")));
    }
    if value.is_int() || value.is_float() {
        let shown = if value.is_int() {
            number_to_text(value.as_int() as f64)
        } else {
            number_to_text(value.as_f64())
        };
        return Err(type_error(rt, format_args!("Cannot convert {shown} to a BigInt")));
    }
    if is_primitive(value) || super::super::symbols::is_symbol(rt, value) {
        return Err(type_error(rt, "Cannot convert value to a BigInt"));
    }
    let primitive = to_primitive(rt, value, super::super::ops_helpers::PrimitiveHint::Number)?;
    to_bigint64(rt, primitive)
}

/// `StringToBigInt` reduced modulo 2^64: decimal with an optional sign, or `0x`/`0o`/`0b`
/// without one; surrounding JS whitespace allowed; `None` when malformed.
pub(super) fn parse_bigint64(source: &str) -> Option<u64> {
    let text = source.trim_matches(is_js_space);
    if text.is_empty() {
        return Some(0);
    }
    let (radix, digits, negative) = match text.get(..2) {
        Some("0x" | "0X") => (16, &text[2..], false),
        Some("0o" | "0O") => (8, &text[2..], false),
        Some("0b" | "0B") => (2, &text[2..], false),
        _ => match text.as_bytes()[0] {
            b'-' => (10, &text[1..], true),
            b'+' => (10, &text[1..], false),
            _ => (10, text, false),
        },
    };
    if digits.is_empty() {
        return None;
    }
    let mut value = 0_u64;
    for c in digits.chars() {
        let digit = c.to_digit(radix)?;
        value = value.wrapping_mul(u64::from(radix)).wrapping_add(u64::from(digit));
    }
    Some(if negative { value.wrapping_neg() } else { value })
}

/// `ToIntegerOrInfinity`: `NaN` → 0, truncation, `-0` → `+0`.
///
/// # Errors
/// Errors of a guest `valueOf`.
#[inline]
pub fn to_integer_or_infinity(rt: &mut Rt, value: Value) -> PyResult<f64> {
    if value.is_int() {
        return Ok(value.as_int() as f64);
    }
    let number = js_to_number(rt, value)?;
    Ok(if number.is_nan() { 0.0 } else { number.trunc() + 0.0 })
}

/// `ToIndex`: `undefined` → 0; a `RangeError` naming `what` outside `0..=2^53-1`.
///
/// # Errors
/// `RangeError`; errors of a guest `valueOf`.
pub fn to_index(rt: &mut Rt, value: Value, what: &str) -> PyResult<usize> {
    if value.is_undefined() {
        return Ok(0);
    }
    if value.is_int() {
        return usize::try_from(value.as_int()).map_err(|_| range_error(rt, format_args!("Invalid {what}")));
    }
    let integer = to_integer_or_infinity(rt, value)?;
    if !(0.0..=9_007_199_254_740_991.0).contains(&integer) {
        return Err(range_error(rt, format_args!("Invalid {what}")));
    }
    Ok(integer as usize)
}

/// A relative index (`slice`, `fill`, `subarray`, …) clamped into `0..=len`; `default` when
/// `value` is `undefined`.
///
/// # Errors
/// Errors of a guest `valueOf`.
pub fn relative_index(rt: &mut Rt, value: Value, len: usize, default: usize) -> PyResult<usize> {
    if value.is_undefined() {
        return Ok(default);
    }
    let relative = to_integer_or_infinity(rt, value)?;
    Ok(clamp_relative(relative, len))
}

/// Clamps an integral (possibly infinite) relative index into `0..=len`.
pub fn clamp_relative(relative: f64, len: usize) -> usize {
    if relative < 0.0 {
        let from_end = len as f64 + relative;
        if from_end <= 0.0 { 0 } else { from_end as usize }
    } else if relative >= len as f64 {
        len
    } else {
        relative as usize
    }
}

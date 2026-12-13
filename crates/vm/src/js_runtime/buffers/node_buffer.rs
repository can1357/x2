//! Node `Buffer`'s per-call surface as natives: the numeric `read`/`write` accessors,
//! `indexOf`/`lastIndexOf`/`includes`, `compare`/`equals`, `fill`, `copy`, `write`,
//! `swap16`/`swap32`/`swap64`, `toJSON`, `toString` and the statics `Buffer.from`,
//! `Buffer.compare`, `Buffer.concat` and `Buffer.byteLength`.
//!
//! Each native answers the common case (a `Uint8Array` receiver, Number offsets inside the
//! buffer, values in range, known encodings) in Rust. Every other case, an error included,
//! goes to the TypeScript implementation of the same method, which `node:buffer`'s
//! installation recorded ([`install_natives`]) and which follows Node's argument
//! conversions, validation order and error codes; so a native never raises a Node error
//! itself, and a fallback sees the untouched arguments. Prototype methods take `this`
//! ([`MethodDef::js_receiver`]).

use core::ptr;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, descr, intern, list};

use super::codecs::{
    NodeEncoding, base64_bytes, buffer_from_string, buffer_to_string, hex_bytes, node_buffer_filled, scalars,
    utf16_units, utf8_of,
};
use super::element::{self, ElemKind};
use super::{JsTypedArray, builtin_array_buffer, builtin_data_view, typed_array};
use crate::js_runtime::ops_helpers::get_prop;
use crate::js_runtime::open_class;
use crate::js_runtime::properties::Descriptor;
use crate::js_runtime::{arg, call_this, int_value, js_receivers, name, put, state_rt, type_error, vm_of};
use crate::registry::StateKey;

/// The TypeScript implementations the natives fall back to, keyed by method name (statics
/// as `Buffer.<name>`).
static FALLBACKS: StateKey = StateKey::new("js.node:buffer fallbacks");

const fn method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// A `Buffer.prototype` native whose body is `body(rt, this, arguments)`, adapted to the
/// [`MethodDef::js_receiver`] convention, which passes `this` as the first argument (and no
/// bound receiver).
macro_rules! receiver_method {
    ($name:literal, $body:ident) => {
        method($name, {
            fn adapted(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
                match args.split_first() {
                    Some((&this, args)) => $body(rt, this, args),
                    None => $body(rt, Value::UNDEFINED, args),
                }
            }
            adapted
        })
    };
}

/// `Buffer.prototype` natives (each takes `this`).
pub(super) static METHODS: &[MethodDef] = &js_receivers([
    receiver_method!("readUInt8", read_u8),
    receiver_method!("readUInt16LE", read_u16le),
    receiver_method!("readUInt16BE", read_u16be),
    receiver_method!("readUInt32LE", read_u32le),
    receiver_method!("readUInt32BE", read_u32be),
    receiver_method!("readInt8", read_i8),
    receiver_method!("readInt16LE", read_i16le),
    receiver_method!("readInt16BE", read_i16be),
    receiver_method!("readInt32LE", read_i32le),
    receiver_method!("readInt32BE", read_i32be),
    receiver_method!("readUIntLE", read_uint_le),
    receiver_method!("readUIntBE", read_uint_be),
    receiver_method!("readIntLE", read_int_le),
    receiver_method!("readIntBE", read_int_be),
    receiver_method!("readBigUInt64LE", read_big_u64le),
    receiver_method!("readBigUInt64BE", read_big_u64be),
    receiver_method!("readBigInt64LE", read_big_i64le),
    receiver_method!("readBigInt64BE", read_big_i64be),
    receiver_method!("readFloatLE", read_f32le),
    receiver_method!("readFloatBE", read_f32be),
    receiver_method!("readDoubleLE", read_f64le),
    receiver_method!("readDoubleBE", read_f64be),
    receiver_method!("writeUInt8", write_u8),
    receiver_method!("writeUInt16LE", write_u16le),
    receiver_method!("writeUInt16BE", write_u16be),
    receiver_method!("writeUInt32LE", write_u32le),
    receiver_method!("writeUInt32BE", write_u32be),
    receiver_method!("writeInt8", write_i8),
    receiver_method!("writeInt16LE", write_i16le),
    receiver_method!("writeInt16BE", write_i16be),
    receiver_method!("writeInt32LE", write_i32le),
    receiver_method!("writeInt32BE", write_i32be),
    receiver_method!("writeUIntLE", write_uint_le),
    receiver_method!("writeUIntBE", write_uint_be),
    receiver_method!("writeIntLE", write_int_le),
    receiver_method!("writeIntBE", write_int_be),
    receiver_method!("writeBigUInt64LE", write_big_u64le),
    receiver_method!("writeBigUInt64BE", write_big_u64be),
    receiver_method!("writeBigInt64LE", write_big_i64le),
    receiver_method!("writeBigInt64BE", write_big_i64be),
    receiver_method!("writeFloatLE", write_f32le),
    receiver_method!("writeFloatBE", write_f32be),
    receiver_method!("writeDoubleLE", write_f64le),
    receiver_method!("writeDoubleBE", write_f64be),
    receiver_method!("swap16", swap16),
    receiver_method!("swap32", swap32),
    receiver_method!("swap64", swap64),
    receiver_method!("indexOf", index_of),
    receiver_method!("lastIndexOf", last_index_of),
    receiver_method!("includes", includes),
    receiver_method!("compare", compare),
    receiver_method!("equals", equals),
    receiver_method!("fill", fill),
    receiver_method!("copy", copy),
    receiver_method!("write", write),
    receiver_method!("toJSON", to_json),
    receiver_method!("toString", to_string),
]);

/// The natives of `Buffer`'s statics, each with the key of its fallback.
static STATICS: [(&str, MethodDef); 4] = [
    ("Buffer.from", method("from", static_from)),
    ("Buffer.compare", method("compare", static_compare)),
    ("Buffer.concat", method("concat", concat)),
    ("Buffer.byteLength", method("byteLength", byte_length)),
];

/// The installation function `node:buffer` calls.
pub(super) static FUNCTIONS: &[MethodDef] = &[method("installBufferNatives", install_natives)];

/// `installBufferNatives(prototype, Buffer)`: makes the natives `Buffer.prototype`'s methods
/// (with the `Uint` aliases of the `UInt` names) and `Buffer`'s statics, each a writable,
/// enumerable, configurable data property as node's are, after recording the TypeScript
/// implementation each replaces as its fallback.
///
/// One call, so the module body runs no loop of its own (which would be hot at every start).
fn install_natives(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (prototype, class) = (arg(args, 0), arg(args, 1));
    vm_of(rt).set_state(&BUFFER_CLASS, class);
    super::node_pool::record_pool_size(rt, class)?;
    let table = dict::new(rt)?;
    // The state roots the table.
    vm_of(rt).set_state(&FALLBACKS, table);
    let fallbacks = Gc::<Dict>::exact(table).expect("fresh dict");
    for def in METHODS {
        let key = name(rt, def.name)?;
        let script = get_prop(rt, prototype, key)?;
        dict::setitem(rt, fallbacks, key, script)?;
        abi::rooted(rt, 1, |rt, held| {
            let native = descr::new_native_function(rt, def, Value::NONE)?;
            held.set(0, native);
            define(rt, prototype, key, native)?;
            if def.name.contains("UInt") {
                let alias = string::from_str(rt, &def.name.replacen("UInt", "Uint", 1))?;
                let alias = intern::intern(rt, Gc::<Str>::exact(alias).expect("a fresh str"))?;
                define(rt, prototype, alias, held[0])?;
            }
            PyResult::Ok(())
        })?;
    }
    for (key, def) in &STATICS {
        let key = name(rt, key)?;
        let own = name(rt, def.name)?;
        let script = get_prop(rt, class, own)?;
        dict::setitem(rt, fallbacks, key, script)?;
        let native = descr::new_native_function(rt, def, Value::NONE)?;
        define(rt, class, own, native)?;
    }
    Ok(Value::UNDEFINED)
}

/// `node:buffer`'s `Buffer` function, recorded by [`install_natives`].
static BUFFER_CLASS: StateKey = StateKey::new("js.node:buffer Buffer");

/// `node:buffer`'s `Buffer` function; `None` before it installed its natives.
pub(super) fn buffer_class(rt: &mut Rt) -> Option<Value> {
    let class = state_rt(rt, &BUFFER_CLASS);
    (!class.is_unbound()).then_some(class)
}

/// Defines `target[key] = value` as a writable, enumerable, configurable data property.
fn define(rt: &mut Rt, target: Value, key: Value, value: Value) -> PyResult<()> {
    open_class::define(rt, target, key, &Descriptor::full_data(value, true, true, true))
}

/// Runs the TypeScript implementation `key` of the fallback table with the call's own
/// receiver and arguments.
#[cold]
fn fallback(rt: &mut Rt, key: &'static str, this: Value, args: &[Value]) -> PyResult<Value> {
    let table = state_rt(rt, &FALLBACKS);
    if table.is_unbound() {
        return Err(type_error(rt, "node:buffer is not initialized"));
    }
    let key = name(rt, key)?;
    let function = get_prop(rt, table, key)?;
    call_this(rt, function, this, args)
}

// ---------------------------------------------------------------------------------------
// Arguments.
// ---------------------------------------------------------------------------------------

/// The `Uint8Array` payload of `value` (any class), writable when `write`.
fn bytes(value: &Value, write: bool) -> Option<&JsTypedArray> {
    typed_array(value).filter(|array| array.kind() == ElemKind::U8 && !(write && array.is_readonly()))
}

/// The live bytes of a `Uint8Array` payload.
fn span(array: &JsTypedArray) -> Option<(*mut u8, usize)> {
    array.span()
}

/// A Number that is a whole, non-negative, safe integer.
pub(super) fn whole(value: Value) -> Option<usize> {
    if value.is_int() {
        return usize::try_from(value.as_int()).ok();
    }
    let number = value.is_float().then(|| value.as_f64())?;
    (number >= 0.0 && number <= 9_007_199_254_740_991.0 && number.trunc() == number).then_some(number as usize)
}

/// A Number argument, or `default` when absent.
fn whole_or(value: Value, default: usize) -> Option<usize> {
    if value.is_undefined() { Some(default) } else { whole(value) }
}

/// The start of the `width`-byte field at `offset` (`0` when absent and `defaulted`) inside
/// `len` bytes.
fn field(offset: Value, defaulted: bool, width: usize, len: usize) -> Option<usize> {
    let start = if defaulted { whole_or(offset, 0)? } else { whole(offset)? };
    (start.checked_add(width)? <= len).then_some(start)
}

/// A Number argument as `f64`.
fn number(value: Value) -> Option<f64> {
    if value.is_int() {
        Some(value.as_int() as f64)
    } else if value.is_float() {
        Some(value.as_f64())
    } else {
        None
    }
}

/// The byte length of the variable-width forms: an integer from 1 to 6.
fn variable_width(value: Value) -> Option<usize> {
    whole(value).filter(|width| (1..=6).contains(width))
}

// ---------------------------------------------------------------------------------------
// Numeric accessors.
// ---------------------------------------------------------------------------------------

/// The `width`-byte unsigned integer at `start`.
fn load(data: *const u8, start: usize, width: usize, little: bool) -> u64 {
    let mut value = 0_u64;
    for index in 0..width {
        // SAFETY: the caller checked `start + width` against the live span.
        let byte = unsafe { *data.add(start + if little { index } else { width - 1 - index }) };
        value |= u64::from(byte) << (8 * index);
    }
    value
}

/// Stores the low `width` bytes of `bits` at `start`.
fn store(data: *mut u8, start: usize, width: usize, little: bool, bits: u64) {
    for index in 0..width {
        // SAFETY: the caller checked `start + width` against the live, writable span.
        unsafe { *data.add(start + if little { index } else { width - 1 - index }) = (bits >> (8 * index)) as u8 };
    }
}

/// An integer read: `None` sends the call to the fallback.
fn read_integer(this: Value, offset: Value, defaulted: bool, width: usize, signed: bool, little: bool) -> Option<Value> {
    let (data, len) = span(bytes(&this, false)?)?;
    let start = field(offset, defaulted, width, len)?;
    let bits = load(data, start, width, little);
    let value = if signed {
        let shift = 64 - 8 * width as u32;
        ((bits << shift) as i64) >> shift
    } else {
        bits as i64
    };
    Some(int_value(value))
}

/// A float read of `width` (4 or 8) bytes.
fn read_float(this: Value, offset: Value, width: usize, little: bool) -> Option<Value> {
    let (data, len) = span(bytes(&this, false)?)?;
    let start = field(offset, true, width, len)?;
    let bits = load(data, start, width, little);
    let value = if width == 4 { f64::from(f32::from_bits(bits as u32)) } else { f64::from_bits(bits) };
    Some(element::float_value(value))
}

/// The bits of a 64-bit read, for a BigInt.
fn read_big_bits(this: Value, offset: Value, little: bool) -> Option<u64> {
    let (data, len) = span(bytes(&this, false)?)?;
    let start = field(offset, true, 8, len)?;
    Some(load(data, start, 8, little))
}

/// An integer write of a Number in `[min, max]` (truncated); the end of the field.
fn write_integer(this: Value, value: Value, offset: Value, defaulted: bool, width: usize, min: f64, max: f64, little: bool) -> Option<Value> {
    let number = number(value)?;
    // Node splits fields wider than 32 bits with `Math.floor`, which differs from truncation
    // for negative fractions: those take the fallback.
    if !(number >= min && number <= max) || width > 4 && number.trunc() != number {
        return None;
    }
    let (data, len) = span(bytes(&this, true)?)?;
    let start = field(offset, defaulted, width, len)?;
    store(data, start, width, little, number.trunc() as i64 as u64);
    Some(int_value((start + width) as i64))
}

/// A float write of a Number as `width` (4 or 8) bytes; the end of the field.
fn write_float(this: Value, value: Value, offset: Value, width: usize, little: bool) -> Option<Value> {
    let number = number(value)?;
    let (data, len) = span(bytes(&this, true)?)?;
    let start = field(offset, true, width, len)?;
    let bits = if width == 4 { u64::from((number as f32).to_bits()) } else { number.to_bits() };
    store(data, start, width, little, bits);
    Some(int_value((start + width) as i64))
}

/// A 64-bit write of a BigInt in `[min, max]`; the end of the field.
fn write_big(this: Value, value: Value, offset: Value, signed: bool, little: bool) -> Option<Value> {
    let integer = objects::int::js_object(value)?.inline()?;
    let fits = if signed { i64::try_from(integer).is_ok() } else { u64::try_from(integer).is_ok() };
    if !fits {
        return None;
    }
    let (data, len) = span(bytes(&this, true)?)?;
    let start = field(offset, true, 8, len)?;
    store(data, start, 8, little, integer as u64);
    Some(int_value((start + 8) as i64))
}

macro_rules! integer_reads {
    ($($f:ident $js:literal $width:literal $signed:literal $little:literal;)*) => {$(
        fn $f(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            match read_integer(this, arg(args, 0), true, $width, $signed, $little) {
                Some(value) => Ok(value),
                None => fallback(rt, $js, this, args),
            }
        }
    )*};
}

integer_reads! {
    read_u8 "readUInt8" 1 false true;
    read_u16le "readUInt16LE" 2 false true;
    read_u16be "readUInt16BE" 2 false false;
    read_u32le "readUInt32LE" 4 false true;
    read_u32be "readUInt32BE" 4 false false;
    read_i8 "readInt8" 1 true true;
    read_i16le "readInt16LE" 2 true true;
    read_i16be "readInt16BE" 2 true false;
    read_i32le "readInt32LE" 4 true true;
    read_i32be "readInt32BE" 4 true false;
}

macro_rules! variable_reads {
    ($($f:ident $js:literal $signed:literal $little:literal;)*) => {$(
        fn $f(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            let read = variable_width(arg(args, 1))
                .and_then(|width| read_integer(this, arg(args, 0), false, width, $signed, $little));
            match read {
                Some(value) => Ok(value),
                None => fallback(rt, $js, this, args),
            }
        }
    )*};
}

variable_reads! {
    read_uint_le "readUIntLE" false true;
    read_uint_be "readUIntBE" false false;
    read_int_le "readIntLE" true true;
    read_int_be "readIntBE" true false;
}

macro_rules! big_reads {
    ($($f:ident $js:literal $kind:expr, $little:literal;)*) => {$(
        fn $f(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            match read_big_bits(this, arg(args, 0), $little) {
                Some(bits) => element::decode(rt, $kind, bits),
                None => fallback(rt, $js, this, args),
            }
        }
    )*};
}

big_reads! {
    read_big_u64le "readBigUInt64LE" ElemKind::BigU64, true;
    read_big_u64be "readBigUInt64BE" ElemKind::BigU64, false;
    read_big_i64le "readBigInt64LE" ElemKind::BigI64, true;
    read_big_i64be "readBigInt64BE" ElemKind::BigI64, false;
}

macro_rules! float_reads {
    ($($f:ident $js:literal $width:literal $little:literal;)*) => {$(
        fn $f(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            match read_float(this, arg(args, 0), $width, $little) {
                Some(value) => Ok(value),
                None => fallback(rt, $js, this, args),
            }
        }
    )*};
}

float_reads! {
    read_f32le "readFloatLE" 4 true;
    read_f32be "readFloatBE" 4 false;
    read_f64le "readDoubleLE" 8 true;
    read_f64be "readDoubleBE" 8 false;
}

macro_rules! integer_writes {
    ($($f:ident $js:literal $width:literal $min:expr, $max:expr, $little:literal;)*) => {$(
        fn $f(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            match write_integer(this, arg(args, 0), arg(args, 1), true, $width, $min, $max, $little) {
                Some(value) => Ok(value),
                None => fallback(rt, $js, this, args),
            }
        }
    )*};
}

integer_writes! {
    write_u8 "writeUInt8" 1 0.0, 255.0, true;
    write_u16le "writeUInt16LE" 2 0.0, 65_535.0, true;
    write_u16be "writeUInt16BE" 2 0.0, 65_535.0, false;
    write_u32le "writeUInt32LE" 4 0.0, 4_294_967_295.0, true;
    write_u32be "writeUInt32BE" 4 0.0, 4_294_967_295.0, false;
    write_i8 "writeInt8" 1 -128.0, 127.0, true;
    write_i16le "writeInt16LE" 2 -32_768.0, 32_767.0, true;
    write_i16be "writeInt16BE" 2 -32_768.0, 32_767.0, false;
    write_i32le "writeInt32LE" 4 -2_147_483_648.0, 2_147_483_647.0, true;
    write_i32be "writeInt32BE" 4 -2_147_483_648.0, 2_147_483_647.0, false;
}

macro_rules! variable_writes {
    ($($f:ident $js:literal $signed:literal $little:literal;)*) => {$(
        fn $f(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            let written = variable_width(arg(args, 2)).and_then(|width| {
                let bits = 8 * width as i32;
                let (min, max) = if $signed {
                    (-(2_f64.powi(bits - 1)), 2_f64.powi(bits - 1) - 1.0)
                } else {
                    (0.0, 2_f64.powi(bits) - 1.0)
                };
                write_integer(this, arg(args, 0), arg(args, 1), false, width, min, max, $little)
            });
            match written {
                Some(value) => Ok(value),
                None => fallback(rt, $js, this, args),
            }
        }
    )*};
}

variable_writes! {
    write_uint_le "writeUIntLE" false true;
    write_uint_be "writeUIntBE" false false;
    write_int_le "writeIntLE" true true;
    write_int_be "writeIntBE" true false;
}

macro_rules! big_writes {
    ($($f:ident $js:literal $signed:literal $little:literal;)*) => {$(
        fn $f(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            match write_big(this, arg(args, 0), arg(args, 1), $signed, $little) {
                Some(value) => Ok(value),
                None => fallback(rt, $js, this, args),
            }
        }
    )*};
}

big_writes! {
    write_big_u64le "writeBigUInt64LE" false true;
    write_big_u64be "writeBigUInt64BE" false false;
    write_big_i64le "writeBigInt64LE" true true;
    write_big_i64be "writeBigInt64BE" true false;
}

macro_rules! float_writes {
    ($($f:ident $js:literal $width:literal $little:literal;)*) => {$(
        fn $f(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
            match write_float(this, arg(args, 0), arg(args, 1), $width, $little) {
                Some(value) => Ok(value),
                None => fallback(rt, $js, this, args),
            }
        }
    )*};
}

float_writes! {
    write_f32le "writeFloatLE" 4 true;
    write_f32be "writeFloatBE" 4 false;
    write_f64le "writeDoubleLE" 8 true;
    write_f64be "writeDoubleBE" 8 false;
}

/// Reverses each `width`-byte group in place, when the length is a multiple of `width`.
fn swap_groups(this: Value, width: usize) -> Option<Value> {
    let (data, len) = span(bytes(&this, true)?)?;
    if len % width != 0 {
        return None;
    }
    // SAFETY: the live, writable span holds `len` bytes; no guest code runs meanwhile.
    let bytes = unsafe { core::slice::from_raw_parts_mut(data, len) };
    for group in bytes.chunks_exact_mut(width) {
        group.reverse();
    }
    Some(this)
}

fn swap16(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    match swap_groups(this, 2) {
        Some(value) => Ok(value),
        None => fallback(rt, "swap16", this, args),
    }
}

fn swap32(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    match swap_groups(this, 4) {
        Some(value) => Ok(value),
        None => fallback(rt, "swap32", this, args),
    }
}

fn swap64(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    match swap_groups(this, 8) {
        Some(value) => Ok(value),
        None => fallback(rt, "swap64", this, args),
    }
}

// ---------------------------------------------------------------------------------------
// Search.
// ---------------------------------------------------------------------------------------

/// Node's `IndexOfOffset`: where a search for `needle` bytes starts in `length` bytes from
/// `offset` (negative counts from the end); `None` when no position qualifies.
fn search_start(length: usize, offset: i64, needle: usize, forward: bool) -> Option<usize> {
    let length_i = length as i64;
    if offset < 0 {
        if offset + length_i >= 0 {
            return Some((length_i + offset) as usize);
        }
        return (forward || needle == 0).then_some(0);
    }
    if offset.saturating_add(needle as i64) <= length_i {
        return Some(offset as usize);
    }
    if needle == 0 {
        return Some(length);
    }
    (!forward).then(|| length.saturating_sub(1)).filter(|_| length != 0)
}

/// `bidirectionalIndexOf` without an `end` or encoding: a Number, a UTF-8 string or a
/// `Uint8Array` needle, a Number (or absent) offset. `None` sends the call to the fallback.
fn search(rt: &mut Rt, this: Value, args: &[Value], forward: bool) -> PyResult<Option<i64>> {
    let (needle, offset) = (arg(args, 0), arg(args, 1));
    if args.len() > 2 && !(arg(args, 2).is_undefined() && arg(args, 3).is_undefined()) {
        return Ok(None);
    }
    let Some(array) = bytes(&this, false) else { return Ok(None) };
    let length = array.length();
    let offset = match number(offset) {
        Some(number) if !number.is_nan() => number.clamp(-2_147_483_648.0, 2_147_483_647.0).trunc() as i64,
        Some(_) => if forward { 0 } else { length as i64 },
        None if offset.is_undefined() => if forward { 0 } else { length as i64 },
        None => return Ok(None),
    };
    let owned;
    let needle: &[u8] = if let Some(number) = number(needle) {
        // `val >>> 0`, then the byte memchr compares.
        let byte = if number.is_finite() { (number.trunc().rem_euclid(4_294_967_296.0) as u64 & 0xFF) as u8 } else { 0 };
        let Some((data, len)) = span(array) else { return Ok(Some(-1)) };
        let Some(start) = search_start(len, offset, 1, forward).filter(|_| len != 0) else { return Ok(Some(-1)) };
        // SAFETY: the live span; no guest code runs meanwhile.
        let hay = unsafe { core::slice::from_raw_parts(data, len) };
        let found = if forward {
            hay[start..].iter().position(|&b| b == byte).map(|at| start + at)
        } else {
            hay[..=start.min(len - 1)].iter().rposition(|&b| b == byte)
        };
        return Ok(Some(found.map_or(-1, |at| at as i64)));
    } else if let Some(text) = Gc::<Str>::exact(needle) {
        owned = utf8_of(rt, text)?;
        &owned
    } else if let Some(other) = bytes(&needle, false) {
        let Some((data, len)) = span(other) else { return Ok(None) };
        // SAFETY: the live span of the needle; copied before any further work.
        owned = unsafe { core::slice::from_raw_parts(data, len) }.to_vec();
        &owned
    } else {
        return Ok(None);
    };
    let Some(array) = bytes(&this, false) else { return Ok(None) };
    let Some((data, len)) = span(array) else { return Ok(Some(-1)) };
    let Some(start) = search_start(len, offset, needle.len(), forward) else { return Ok(Some(-1)) };
    if needle.is_empty() {
        return Ok(Some(start as i64));
    }
    if len == 0 {
        return Ok(Some(-1));
    }
    // SAFETY: the live span; no guest code runs meanwhile.
    let hay = unsafe { core::slice::from_raw_parts(data, len) };
    let found = if forward {
        xutf::find::<xutf::Utf8>(&hay[start.min(len)..], needle).map(|at| start + at)
    } else {
        let end = start.saturating_add(needle.len()).min(len);
        xutf::rfind::<xutf::Utf8>(&hay[..end], needle)
    };
    Ok(Some(found.map_or(-1, |at| at as i64)))
}

fn index_of(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    match search(rt, this, args, true)? {
        Some(found) => Ok(int_value(found)),
        None => fallback(rt, "indexOf", this, args),
    }
}

fn last_index_of(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    match search(rt, this, args, false)? {
        Some(found) => Ok(int_value(found)),
        None => fallback(rt, "lastIndexOf", this, args),
    }
}

fn includes(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    match search(rt, this, args, true)? {
        Some(found) => Ok(Value::from_bool(found != -1)),
        None => fallback(rt, "includes", this, args),
    }
}

// ---------------------------------------------------------------------------------------
// Comparison, fill, copy, write, toJSON.
// ---------------------------------------------------------------------------------------

/// The bytewise order of two `Uint8Array`s, as `-1`, `0` or `1`.
fn order(left: &JsTypedArray, right: &JsTypedArray) -> Option<i64> {
    let (a, a_len) = span(left).unwrap_or((ptr::null_mut(), 0));
    let (b, b_len) = span(right).unwrap_or((ptr::null_mut(), 0));
    let slice = |data: *mut u8, len: usize| if len == 0 { &[][..] } else {
        // SAFETY: a live span; no guest code runs meanwhile.
        unsafe { core::slice::from_raw_parts(data, len) }
    };
    Some(match slice(a, a_len).cmp(slice(b, b_len)) {
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Greater => 1,
    })
}

fn compare(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let whole_ranges = args.iter().skip(1).all(|value| value.is_undefined());
    let result = (whole_ranges && !args.is_empty())
        .then(|| order(bytes(&this, false)?, bytes(&arg(args, 0), false)?))
        .flatten();
    match result {
        Some(result) => Ok(int_value(result)),
        None => fallback(rt, "compare", this, args),
    }
}

fn equals(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let other = arg(args, 0);
    let result = if this == other && bytes(&this, false).is_some() {
        Some(true)
    } else {
        bytes(&this, false).zip(bytes(&other, false)).and_then(|(a, b)| order(a, b)).map(|order| order == 0)
    };
    match result {
        Some(result) => Ok(Value::from_bool(result)),
        None => fallback(rt, "equals", this, args),
    }
}

fn static_compare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (a, b) = (arg(args, 0), arg(args, 1));
    let result = if a == b && bytes(&a, false).is_some() {
        Some(0)
    } else {
        bytes(&a, false).zip(bytes(&b, false)).and_then(|(a, b)| order(a, b))
    };
    match result {
        Some(result) => Ok(int_value(result)),
        None => fallback(rt, "Buffer.compare", Value::UNDEFINED, args),
    }
}

/// `ToUint8` of a Number.
fn to_uint8(number: f64) -> u8 {
    if number.is_finite() { number.trunc().rem_euclid(256.0) as u8 } else { 0 }
}

/// Fills `[start, end)` of the live, writable `data` with `pattern` repeated.
fn fill_range(data: *mut u8, start: usize, end: usize, pattern: &[u8]) {
    // SAFETY: the caller checked `start <= end <= len` of the live, writable span.
    let region = unsafe { core::slice::from_raw_parts_mut(data.add(start), end - start) };
    if let [byte] = pattern {
        region.fill(*byte);
    } else {
        for (slot, byte) in region.iter_mut().zip(pattern.iter().cycle()) {
            *slot = *byte;
        }
    }
}

fn fill(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (value, offset, end) = (arg(args, 0), arg(args, 1), arg(args, 2));
    let pattern: Option<Vec<u8>> = if let Some(number) = number(value) {
        (arg(args, 3).is_undefined()).then(|| vec![to_uint8(number)])
    } else if let Some(text) = Gc::<Str>::exact(value) {
        // Only the whole-buffer form with the default (UTF-8) encoding.
        if !offset.is_undefined() {
            None
        } else if string::len(text) == 0 {
            Some(vec![0])
        } else {
            Some(utf8_of(rt, text)?)
        }
    } else {
        None
    };
    let Some(pattern) = pattern else { return fallback(rt, "fill", this, args) };
    let Some((data, len)) = bytes(&this, true).and_then(span) else { return fallback(rt, "fill", this, args) };
    // Without an offset Node fills the whole buffer, whatever `end` says.
    let range = if offset.is_undefined() { Some((0, len)) } else { whole(offset).zip(whole_or(end, len)) };
    let Some((start, stop)) = range else { return fallback(rt, "fill", this, args) };
    if stop > len {
        return fallback(rt, "fill", this, args);
    }
    if start < stop {
        fill_range(data, start, stop, &pattern);
    }
    Ok(this)
}

fn copy(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    let copied = (|| {
        let (source, source_len) = span(bytes(&this, false)?)?;
        let (destination, target_len) = span(bytes(&target, true)?)?;
        let target_start = whole_or(arg(args, 1), 0)?;
        let source_start = whole_or(arg(args, 2), 0)?;
        let mut source_end = whole_or(arg(args, 3), source_len)?;
        if source_start > source_len {
            return None;
        }
        if target_start >= target_len || source_start >= source_end {
            return Some(0);
        }
        if source_end - source_start > target_len - target_start {
            source_end = source_start + target_len - target_start;
        }
        let count = (source_end - source_start).min(source_len - source_start);
        // SAFETY: both ranges lie in live spans (the target writable); `copy` allows them to
        // overlap (views of one buffer).
        unsafe { ptr::copy(source.add(source_start), destination.add(target_start), count) };
        Some(count)
    })();
    match copied {
        Some(count) => Ok(int_value(count as i64)),
        None => fallback(rt, "copy", this, args),
    }
}

/// Writes `text` in `encoding` into `out`, whole characters (UTF-8) or units (UCS-2) only;
/// the number of bytes written.
fn write_text(text: Gc<Str>, encoding: NodeEncoding, out: &mut [u8]) -> usize {
    let bytes = match encoding {
        NodeEncoding::Utf8 => {
            let mut written = 0;
            for (scalar, _) in scalars(text) {
                let mut scratch = [0; 4];
                let encoded = scalar.encode_utf8(&mut scratch).as_bytes();
                let Some(slot) = out.get_mut(written..written + encoded.len()) else { break };
                slot.copy_from_slice(encoded);
                written += encoded.len();
            }
            return written;
        }
        NodeEncoding::Utf16le => {
            let mut written = 0;
            for unit in utf16_units(text) {
                let Some(slot) = out.get_mut(written..written + 2) else { break };
                slot.copy_from_slice(&unit.to_le_bytes());
                written += 2;
            }
            return written;
        }
        NodeEncoding::Latin1 | NodeEncoding::Ascii => {
            let mut written = 0;
            for (slot, unit) in out.iter_mut().zip(utf16_units(text)) {
                *slot = unit as u8;
                written += 1;
            }
            return written;
        }
        NodeEncoding::Hex => hex_bytes(text),
        NodeEncoding::Base64 | NodeEncoding::Base64url => base64_bytes(text),
    };
    let count = bytes.len().min(out.len());
    out[..count].copy_from_slice(&bytes[..count]);
    count
}

fn write(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (text, offset, length, encoding) = (arg(args, 0), arg(args, 1), arg(args, 2), arg(args, 3));
    let resolved = (|| {
        let text = Gc::<Str>::exact(text)?;
        let len = bytes(&this, true)?.length();
        let (start, count, encoding) = if offset.is_undefined() {
            (0, len, Value::UNDEFINED)
        } else if length.is_undefined() && offset.is_str() {
            (0, len, offset)
        } else {
            let start = whole(offset).filter(|&start| start <= len)?;
            let remaining = len - start;
            if length.is_undefined() {
                (start, remaining, encoding)
            } else if length.is_str() {
                (start, remaining, length)
            } else {
                (start, whole(length).filter(|&length| length <= len)?.min(remaining), encoding)
            }
        };
        let encoding = match Gc::<Str>::exact(encoding) {
            Some(name) if string::len(name) == 0 => NodeEncoding::Utf8,
            Some(name) => NodeEncoding::of(name)?,
            None if encoding.is_undefined() => NodeEncoding::Utf8,
            None => return None,
        };
        Some((text, start, count, encoding))
    })();
    let Some((text, start, count, encoding)) = resolved else { return fallback(rt, "write", this, args) };
    let Some((data, len)) = bytes(&this, true).and_then(span) else { return fallback(rt, "write", this, args) };
    let end = (start + count).min(len);
    // SAFETY: `start..end` lies in the live, writable span; the encoders run no guest code.
    let out = unsafe { core::slice::from_raw_parts_mut(data.add(start.min(end)), end - start.min(end)) };
    Ok(int_value(write_text(text, encoding, out) as i64))
}

/// `buf.toString(encoding, start, end)` through `bufferToString`.
fn to_string(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let text = buffer_to_string(rt, Value::UNDEFINED, &[this, arg(args, 0), arg(args, 1), arg(args, 2)])?;
    if text.is_undefined() { fallback(rt, "toString", this, args) } else { Ok(text) }
}

/// `Buffer.from(value, encodingOrOffset, length)` of a string in a known encoding through
/// `bufferFromString`.
fn static_from(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if Gc::<Str>::exact(arg(args, 0)).is_some() {
        let made = buffer_from_string(rt, Value::UNDEFINED, &[arg(args, 0), arg(args, 1)])?;
        if !made.is_undefined() {
            return Ok(made);
        }
    }
    fallback(rt, "Buffer.from", Value::UNDEFINED, args)
}

fn to_json(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some((data, len)) = bytes(&this, false).and_then(span) else { return fallback(rt, "toJSON", this, args) };
    let items: Vec<Value> = (0..len)
        // SAFETY: the live span; no guest code runs while it is read.
        .map(|index| int_value(i64::from(unsafe { *data.add(index) })))
        .collect();
    let data = list::from_slice(rt, &items)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, data);
        let object = dict::new(rt)?;
        roots.set(1, object);
        let target = Gc::<Dict>::exact(object).expect("fresh dict");
        let kind = string::from_str(rt, "Buffer")?;
        put(rt, target, "type", kind)?;
        put(rt, target, "data", data)?;
        Ok(object)
    })
}

/// `Buffer.concat(list, totalLength)` for an array of `Uint8Array`s.
fn concat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let joined = (|| {
        let items = Gc::<list::List>::exact(arg(args, 0))?;
        let total = arg(args, 1);
        // SAFETY: read without guest code or allocation.
        let elements = unsafe { list::items_slice(&items) };
        if elements.is_empty() {
            return Some(Vec::new());
        }
        let mut sum = 0_usize;
        for element in elements {
            sum += span(bytes(element, false)?).map_or(0, |(_, len)| len);
        }
        let length = if total.is_undefined() { sum } else { whole(total)? };
        let mut out = Vec::new();
        out.try_reserve_exact(length).ok()?;
        for element in elements {
            let Some((data, len)) = span(bytes(element, false)?) else { continue };
            let take = len.min(length - out.len());
            // SAFETY: the live span; no guest code runs meanwhile.
            out.extend_from_slice(unsafe { core::slice::from_raw_parts(data, take) });
            if out.len() == length {
                break;
            }
        }
        out.resize(length, 0);
        Some(out)
    })();
    let Some(joined) = joined else { return fallback(rt, "Buffer.concat", Value::UNDEFINED, args) };
    // Node's `allocate(length)`: from the pool when short (the copy runs no guest code).
    let length = joined.len();
    let pool = match super::node_pool::threshold(rt)? {
        Some(threshold) if length != 0 && length < threshold => Some(length),
        _ => None,
    };
    match node_buffer_filled(rt, length, pool, |out| out.copy_from_slice(&joined))? {
        Some(buffer) => Ok(buffer),
        None => fallback(rt, "Buffer.concat", Value::UNDEFINED, args),
    }
}

/// `Buffer.byteLength(value, encoding)` of a string in a known (or falsy) encoding, or of an
/// exact buffer or view.
fn byte_length(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (value, encoding) = (arg(args, 0), arg(args, 1));
    let Some(text) = Gc::<Str>::exact(value) else {
        let size = if let Some(array) = typed_array(&value).filter(|array| super::is_builtin_instance(rt, value, array)
            || super::type_rt(rt, &super::NODE_BUFFER) == Some(rt.type_of(value)))
        {
            Some(array.length() << array.kind().shift())
        } else if let Some(view) = builtin_data_view(rt, &value) {
            // A detached view's `byteLength` getter throws: the fallback reads it.
            view.core.bounds(0).map(|(_, len)| len)
        } else {
            builtin_array_buffer(rt, &value).map(super::JsArrayBuffer::byte_len)
        };
        return match size {
            Some(size) => Ok(int_value(size as i64)),
            None => fallback(rt, "Buffer.byteLength", Value::UNDEFINED, args),
        };
    };
    let units = string::utf16_len(text);
    if units == 0 {
        return Ok(int_value(0));
    }
    let falsy = encoding.is_undefined() || encoding.is_none() || encoding == Value::FALSE
        || encoding.is_int() && encoding.as_int() == 0
        || encoding.is_float() && (encoding.as_f64() == 0.0 || encoding.as_f64().is_nan())
        || Gc::<Str>::exact(encoding).is_some_and(|name| string::len(name) == 0);
    let resolved = if falsy {
        NodeEncoding::Utf8
    } else if let Some(name) = Gc::<Str>::exact(encoding) {
        // An unknown name counts as UTF-8, as in Node.
        NodeEncoding::of(name).unwrap_or(NodeEncoding::Utf8)
    } else {
        return fallback(rt, "Buffer.byteLength", Value::UNDEFINED, args);
    };
    Ok(int_value(resolved.byte_length(text) as i64))
}

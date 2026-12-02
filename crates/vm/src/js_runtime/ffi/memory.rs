//! `ptr`, `read.*`, `toArrayBuffer` and `CString`: raw memory as JavaScript values, with the
//! checks and messages of Bun's `FFIObject.rs`.
//!
//! These natives carry typed entries (ADR 0184). `ptr`, `toArrayBuffer` and `CString` take
//! boxed values (their inputs are views, numbers or BigInts); the readers take the address
//! as `U64` and the byte offset as `I64`, the range where the boxed body's conversions are
//! the identity, so compiled code with a two-argument call passes them unboxed. None of
//! them runs JavaScript: their errors are built natively.

use std::ffi::c_void;
use std::rc::Rc;

use abi::{Thread, Value};
use objects::buffer::BufferLease;
use objects::string::Str;
use objects::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, TypeFlags, to_abi};

use super::super::buffers::{self, BackingCell, array_buffer, array_buffer_from_cell};
use super::super::date::JS_DATE_TYPE;
use super::super::ops_helpers::js_truthy;
use super::super::{
    JS_MAP_TYPE, JS_REGEXP_TYPE, JS_SET_TYPE, arguments, int_value, is_callable, is_js_instance, new_str, promise,
    proxy, symbols,
};
use super::convert::{self, new_bigint};
use super::signature::{bigint_address, number_address};
use super::{ErrorKind, argument, invalid_arguments, new_error, throw};

/// The largest address `ptr` hands out (2^56 − 1).
const MAX_ADDRESSABLE_MEMORY: usize = (1 << 56) - 1;
/// The largest `ArrayBuffer` the engine makes (2^32 bytes).
const MAX_ARRAY_BUFFER_SIZE: usize = 1 << 32;

/// Addresses Bun refuses as certainly invalid.
const fn poisoned(address: usize) -> bool {
    address == 0xDEAD_BEEF || address == 0xAAAA_AAAA
}

/// A JS number's `toInt64` (saturating truncation, 0 for NaN).
fn to_int64(value: Value) -> i64 {
    if value.is_int() {
        value.as_int()
    } else if value.is_float() {
        value.as_f64() as i64
    } else {
        0
    }
}

fn is_number(value: Value) -> bool {
    value.is_int() || value.is_float()
}

fn as_number(value: Value) -> f64 {
    if value.is_int() { value.as_int() as f64 } else { value.as_f64() }
}

/// `address + offset`, saturating at 0 and `usize::MAX`.
fn offset_by(address: usize, offset: i64) -> usize {
    if offset < 0 {
        address.saturating_sub(usize::try_from(offset.unsigned_abs()).unwrap_or(usize::MAX))
    } else {
        address.saturating_add(usize::try_from(offset).unwrap_or(usize::MAX))
    }
}

/// The `JSType` number Bun's `ptr` names in its message for a value that is not a view.
fn js_type_code(rt: &Rt, value: Value) -> u8 {
    if !value.is_heap() || value.is_none() || value.is_undefined() {
        return 0;
    }
    if Gc::<Str>::exact(value).is_some() {
        return 2;
    }
    if value.is_bigint() || super::super::bigint::integer(value).is_some() {
        return 3;
    }
    if symbols::is_symbol_value(value) {
        return 4;
    }
    if proxy::is_proxy(rt, value) {
        return 74;
    }
    if value.is_list() {
        return 46;
    }
    if arguments::items(rt, value).is_some() {
        return 45;
    }
    if rt.has_type_flags(value, TypeFlags::BASE_EXC_SUBCLASS) {
        return 41;
    }
    if promise::is_promise(rt, value) {
        return 87;
    }
    if is_js_instance(rt, value, &JS_MAP_TYPE) {
        return 88;
    }
    if is_js_instance(rt, value, &JS_SET_TYPE) {
        return 89;
    }
    if is_js_instance(rt, value, &JS_DATE_TYPE) {
        return 73;
    }
    if is_js_instance(rt, value, &JS_REGEXP_TYPE) {
        return 72;
    }
    if is_callable(rt, value) {
        return 36;
    }
    34
}

/// The bytes a typed array, `DataView` or `ArrayBuffer` holds.
fn buffer_bytes(value: Value) -> Option<(*mut u8, usize)> {
    if let Some(view) = buffers::view_bytes(&value) {
        return Some(view);
    }
    let buffer = array_buffer(&value)?;
    Some((buffer.cell().data(), buffer.byte_len()))
}

/// `ptr(view, byteOffset)`: the address of a view's bytes, or (returned, not thrown) Bun's
/// `TypeError` for anything else.
fn ptr(rt: &mut Rt, value: Value, offset: Value) -> PyResult<Value> {
    let error = |rt: &mut Rt, message: &str| new_error(rt, ErrorKind::TypeError, Some("ERR_INVALID_ARG_TYPE"), message);
    buffers::pin_view(rt, value)?;
    let Some((data, length)) = buffer_bytes(value) else {
        let code = js_type_code(rt, value);
        return error(rt, &format!("Expected ArrayBufferView but received JSType({code})"));
    };
    if length == 0 {
        return error(rt, "ArrayBufferView must have a length > 0. A pointer to empty memory doesn't work");
    }
    let start = data as usize;
    let mut address = start;
    if !offset.is_undefined() && !offset.is_none() && !is_number(offset) {
        return error(rt, "Expected number for byteOffset");
    }
    address = offset_by(address, to_int64(offset));
    if address > start + length {
        return error(rt, "byteOffset out of bounds");
    }
    if address > MAX_ADDRESSABLE_MEMORY {
        return error(rt, "Pointer is outside max addressible memory, which usually means a bug in your program.");
    }
    if address == 0 {
        return error(rt, "Pointer must not be 0");
    }
    if poisoned(address) {
        return error(rt, "ptr to invalid memory, that would segfault Bun :(");
    }
    Ok(super::super::number_value(address as f64))
}

fn ptr_boxed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    ptr(rt, argument(args, 0), argument(args, 1))
}

unsafe extern "C" fn ptr_typed(th: *mut Thread, value: Value, offset: Value) -> u64 {
    // SAFETY: compiled code passes the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(ptr(rt, value, offset))
}

static PTR_SIG: NativeSig = NativeSig {
    entry: ptr_typed as *const (),
    thread: true,
    args: &[SigArg::Value, SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::WRITES).union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

/// `ptr`.
pub(super) const PTR: MethodDef =
    MethodDef::method("ptr", NativeFn::Positional { min: 0, max: 2, f: ptr_boxed }).with_sig(&PTR_SIG).with_js_length(2);

// ---------------------------------------------------------------------------------------
// read.*
// ---------------------------------------------------------------------------------------

/// The address `read.*(ptr, byteOffset)` reads (Bun's `addr_from_args`).
fn read_address(rt: &mut Rt, pointer: Value, offset: Option<Value>) -> PyResult<usize> {
    let base = if is_number(pointer) {
        number_address(pointer)
    } else if let Some(address) = bigint_address(pointer, 1) {
        address
    } else {
        return Err(invalid_arguments(rt, "Expected a pointer"));
    };
    let mut address = base;
    if let Some(offset) = offset {
        if is_number(offset) {
            if !as_number(offset).is_finite() {
                return Err(invalid_arguments(rt, "byteOffset must be a finite number"));
            }
            address = offset_by(address, to_int64(offset));
        } else if !offset.is_undefined() && !offset.is_none() {
            return Err(invalid_arguments(rt, "Expected number for byteOffset"));
        }
    }
    if address == 0 {
        return Err(invalid_arguments(rt, "ptr cannot be zero, that would segfault Bun :("));
    }
    Ok(address)
}

/// How one reader turns the bytes at an address into a value.
trait Reader {
    /// Reads at `address` (unaligned).
    ///
    /// # Safety
    /// `address` points at enough readable bytes.
    unsafe fn read(rt: &mut Rt, address: usize) -> PyResult<Value>;
}

macro_rules! reader {
    ($name:ident, $sig:ident, $label:literal, |$rt:ident, $address:ident| $body:expr) => {
        struct $name;

        impl Reader for $name {
            unsafe fn read($rt: &mut Rt, $address: usize) -> PyResult<Value> {
                $body
            }
        }

        impl $name {
            fn boxed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
                let address = read_address(rt, argument(args, 0), args.get(1).copied())?;
                // SAFETY: `bun:ffi` trusts the caller's address, as Bun's readers do.
                unsafe { Self::read(rt, address) }
            }

            unsafe extern "C" fn typed(th: *mut Thread, address: u64, offset: i64) -> u64 {
                // SAFETY: compiled code passes the running thread.
                let rt = unsafe { Rt::from_thread(th) };
                let address = offset_by(address as usize, offset);
                if address == 0 {
                    return to_abi(Err(invalid_arguments(rt, "ptr cannot be zero, that would segfault Bun :(")));
                }
                // SAFETY: as in `boxed`.
                to_abi(unsafe { Self::read(rt, address) })
            }

            const DEF: MethodDef =
                MethodDef::method($label, NativeFn::Positional { min: 0, max: 2, f: Self::boxed })
                    .with_sig(&$sig)
                    .with_js_length(2);
        }

        static $sig: NativeSig = NativeSig {
            entry: $name::typed as *const (),
            thread: true,
            args: &[SigArg::U64, SigArg::I64],
            ret: SigRet::Value,
            effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
        };
    };
}

/// Reads a `T` at `address` (unaligned).
///
/// # Safety
/// `address` points at `size_of::<T>()` readable bytes.
unsafe fn load<T: Copy>(address: usize) -> T {
    // SAFETY: the caller's contract.
    unsafe { (address as *const T).read_unaligned() }
}

reader!(ReadU8, READ_U8_SIG, "u8", |_rt, address| Ok(int_value(i64::from(unsafe { load::<u8>(address) }))));
reader!(ReadU16, READ_U16_SIG, "u16", |_rt, address| Ok(int_value(i64::from(unsafe { load::<u16>(address) }))));
reader!(ReadU32, READ_U32_SIG, "u32", |_rt, address| Ok(int_value(i64::from(unsafe { load::<u32>(address) }))));
reader!(ReadPtr, READ_PTR_SIG, "ptr", |_rt, address| Ok(super::super::number_value(unsafe { load::<u64>(address) } as f64)));
reader!(ReadI8, READ_I8_SIG, "i8", |_rt, address| Ok(int_value(i64::from(unsafe { load::<i8>(address) }))));
reader!(ReadI16, READ_I16_SIG, "i16", |_rt, address| Ok(int_value(i64::from(unsafe { load::<i16>(address) }))));
reader!(ReadI32, READ_I32_SIG, "i32", |_rt, address| Ok(int_value(i64::from(unsafe { load::<i32>(address) }))));
reader!(ReadIntPtr, READ_INTPTR_SIG, "intptr", |_rt, address| Ok(super::super::number_value(unsafe { load::<i64>(address) } as f64)));
reader!(ReadF32, READ_F32_SIG, "f32", |_rt, address| Ok(Value::from_f64(f64::from(unsafe { load::<f32>(address) }))));
reader!(ReadF64, READ_F64_SIG, "f64", |_rt, address| Ok(Value::from_f64(unsafe { load::<f64>(address) })));
reader!(ReadI64, READ_I64_SIG, "i64", |rt, address| new_bigint(rt, i128::from(unsafe { load::<i64>(address) })));
reader!(ReadU64, READ_U64_SIG, "u64", |rt, address| new_bigint(rt, i128::from(unsafe { load::<u64>(address) })));

/// `read.*`.
pub(super) static READERS: &[MethodDef] = &[
    ReadU8::DEF,
    ReadU16::DEF,
    ReadU32::DEF,
    ReadPtr::DEF,
    ReadI8::DEF,
    ReadI16::DEF,
    ReadI32::DEF,
    ReadI64::DEF,
    ReadU64::DEF,
    ReadIntPtr::DEF,
    ReadF32::DEF,
    ReadF64::DEF,
];

// ---------------------------------------------------------------------------------------
// toArrayBuffer and CString.
// ---------------------------------------------------------------------------------------

/// Bun's `get_ptr_slice`: the bytes `(ptr, byteOffset, byteLength)` names, `byteLength`
/// defaulting to the NUL-terminated string's length.
fn pointer_slice(rt: &mut Rt, pointer: Value, offset: Option<Value>, length: Option<Value>) -> PyResult<(usize, usize)> {
    let base = if super::super::bigint::integer(pointer).is_some() {
        match bigint_address(pointer, 0) {
            Some(address) => address,
            None => return Err(invalid_arguments(rt, "ptr is out of range.")),
        }
    } else {
        if !is_number(pointer) || as_number(pointer) < 0.0 || as_number(pointer) > usize::MAX as f64 {
            return Err(invalid_arguments(rt, "ptr must be a number."));
        }
        number_address(pointer)
    };
    if base == 0 {
        return Err(invalid_arguments(rt, "ptr cannot be zero, that would segfault Bun :("));
    }
    let mut address = base;
    if let Some(offset) = offset {
        if is_number(offset) {
            address = offset_by(address, to_int64(offset));
            if address == 0 {
                return Err(invalid_arguments(rt, "ptr cannot be zero, that would segfault Bun :("));
            }
            if !as_number(offset).is_finite() {
                return Err(invalid_arguments(rt, "ptr must be a finite number."));
            }
        } else if !offset.is_undefined() && !offset.is_none() {
            return Err(invalid_arguments(rt, "Expected number for byteOffset"));
        }
    }
    if poisoned(address) {
        return Err(invalid_arguments(rt, "ptr to invalid memory, that would segfault Bun :("));
    }
    if let Some(length) = length
        && !length.is_undefined()
        && !length.is_none()
    {
        if !is_number(length) {
            return Err(invalid_arguments(rt, "length must be a number."));
        }
        let length = to_int64(length);
        if length <= 0 {
            return Err(invalid_arguments(rt, "length must be > 0. This usually means a bug in your code."));
        }
        if length > MAX_ADDRESSABLE_MEMORY as i64 {
            return Err(invalid_arguments(rt, "length exceeds max addressable memory. This usually means a bug in your code."));
        }
        return Ok((address, length as usize));
    }
    // SAFETY: without a length, `bun:ffi` reads a NUL-terminated string at the address.
    let length = unsafe { std::ffi::CStr::from_ptr(address as *const std::ffi::c_char) }.to_bytes().len();
    Ok((address, length))
}

/// A C pointer argument (a positive number or a BigInt in range), `None` for other values.
fn c_pointer(value: Value) -> Option<usize> {
    if is_number(value) {
        let address = number_address(value);
        return (address > 0).then_some(address);
    }
    bigint_address(value, 1)
}

/// Calls a `toArrayBuffer` finalizer when the buffer's storage is released.
struct Finalizer {
    bytes: *mut u8,
    context: *mut c_void,
    deallocate: unsafe extern "C" fn(*mut c_void, *mut c_void),
}

// SAFETY: the finalizer holds no GC values; dropping it only calls the C deallocator the
// user supplied for these bytes.
unsafe impl BufferLease for Finalizer {}

impl Drop for Finalizer {
    fn drop(&mut self) {
        // SAFETY: `deallocate` is the user's `(bytes, context)` deallocator for these bytes,
        // called once, as Bun's `JSTypedArrayBytesDeallocator` is.
        unsafe { (self.deallocate)(self.bytes.cast(), self.context) };
    }
}

/// `toArrayBuffer(ptr, byteOffset, byteLength, contextOrFinalizer, finalizer)`: an
/// `ArrayBuffer` over raw memory, calling the finalizer (with the context) on collection.
fn to_array_buffer(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let Some(&pointer) = args.first() else {
        return Err(invalid_arguments(rt, "Missing argument"));
    };
    let (address, length) = pointer_slice(rt, pointer, args.get(1).copied(), args.get(2).copied())?;
    let mut finalizer = None;
    let mut context = core::ptr::null_mut();
    let callback_error = "Expected callback to be a C pointer (number or BigInt)";
    if let Some(&callback) = args.get(4) {
        if let Some(callback) = c_pointer(callback) {
            finalizer = Some(callback);
            if let Some(&user) = args.get(3) {
                if let Some(user) = c_pointer(user) {
                    context = user as *mut c_void;
                } else if !user.is_undefined() && !user.is_none() {
                    return Err(invalid_arguments(rt, "Expected user data to be a C pointer (number or BigInt)"));
                }
            }
        } else if !callback.is_undefined() && !callback.is_none() {
            return Err(invalid_arguments(rt, callback_error));
        }
    } else if let Some(&callback) = args.get(3) {
        if let Some(callback) = c_pointer(callback) {
            finalizer = Some(callback);
        } else if !callback.is_undefined() && !callback.is_none() {
            return Err(invalid_arguments(rt, callback_error));
        }
    }
    if length > MAX_ARRAY_BUFFER_SIZE {
        return Err(throw(rt, ErrorKind::RangeError, None, "Out of memory"));
    }
    let pin = finalizer.map(|deallocate| -> Rc<dyn BufferLease> {
        Rc::new(Finalizer {
            bytes: address as *mut u8,
            context,
            // SAFETY: the user passed this address as a `(void *bytes, void *context)`
            // deallocator; `bun:ffi` trusts it, as Bun does.
            deallocate: unsafe { core::mem::transmute::<usize, unsafe extern "C" fn(*mut c_void, *mut c_void)>(deallocate) },
        })
    });
    // SAFETY: `bun:ffi` trusts the caller that the bytes stay valid while the buffer lives
    // (until the finalizer runs, when one is given).
    let cell = Rc::new(unsafe { BackingCell::external(address as *mut u8, length, pin) });
    array_buffer_from_cell(rt, cell, Value::UNDEFINED)
}

fn to_array_buffer_boxed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    to_array_buffer(rt, args)
}

unsafe extern "C" fn to_array_buffer_typed(th: *mut Thread, a: Value, b: Value, c: Value, d: Value, e: Value) -> u64 {
    // SAFETY: compiled code passes the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(to_array_buffer(rt, &[a, b, c, d, e]))
}

static TO_ARRAY_BUFFER_SIG: NativeSig = NativeSig {
    entry: to_array_buffer_typed as *const (),
    thread: true,
    args: &[SigArg::Value; 5],
    ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

/// `toArrayBuffer`.
pub(super) const TO_ARRAY_BUFFER: MethodDef = MethodDef::method(
    "toArrayBuffer",
    NativeFn::Positional { min: 0, max: 5, f: to_array_buffer_boxed },
)
.with_sig(&TO_ARRAY_BUFFER_SIG)
.with_js_length(1);

/// Whether `value` is a safe-integer number (`Number.isSafeInteger`).
fn safe_integer(value: Value) -> bool {
    if value.is_int() {
        return true;
    }
    value.is_float() && {
        let float = value.as_f64();
        float.is_finite() && float.trunc() == float && float.abs() <= convert::MAX_SAFE_INTEGER as f64
    }
}

/// `CString(ptr, byteOffset, byteLength)` (also with `new`): the bytes as a string (UTF-8,
/// invalid sequences replaced), `""` for a falsy pointer.
fn cstring(rt: &mut Rt, pointer: Value, offset: Value, length: Value) -> PyResult<Value> {
    if !js_truthy(pointer) {
        return new_str(rt, "");
    }
    let offset = if js_truthy(offset) { offset } else { int_value(0) };
    let length = if safe_integer(length) { length } else { Value::UNDEFINED };
    let (address, length) = pointer_slice(rt, pointer, Some(offset), Some(length))?;
    // SAFETY: `bun:ffi` trusts the caller's pointer and length.
    let bytes = unsafe { core::slice::from_raw_parts(address as *const u8, length) };
    new_str(rt, &String::from_utf8_lossy(bytes))
}

fn cstring_boxed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    cstring(rt, argument(args, 0), argument(args, 1), argument(args, 2))
}

unsafe extern "C" fn cstring_typed(th: *mut Thread, pointer: Value, offset: Value, length: Value) -> u64 {
    // SAFETY: compiled code passes the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(cstring(rt, pointer, offset, length))
}

static CSTRING_SIG: NativeSig = NativeSig {
    entry: cstring_typed as *const (),
    thread: true,
    args: &[SigArg::Value, SigArg::Value, SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};

/// `CString`.
pub(super) const CSTRING: MethodDef =
    MethodDef::method("CString", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: cstring_boxed })
        .with_sig(&CSTRING_SIG)
        .with_js_length(3);

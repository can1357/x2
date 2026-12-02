//! Primitives: creation, reading, `typeof`, coercion, equality, strings, `BigInt`s, dates
//! and symbols.

use core::ffi::{c_char, c_void};
use core::slice;

use num_bigint::{BigInt, Sign};
use objects::string::{self, Str};
use abi::Value;
use objects::{Gc, int};
use vm::js_runtime::napi_api::{self, JsType};

use crate::env::{check_arg, get_env, env_not_in_gc, js, napi_env, napi_finalize, napi_status, napi_value, preamble, value};
use crate::status;

/// `NAPI_AUTO_LENGTH`.
pub(crate) const AUTO_LENGTH: usize = usize::MAX;

/// `napi_valuetype`.
mod valuetype {
    pub const UNDEFINED: i32 = 0;
    pub const NULL: i32 = 1;
    pub const BOOLEAN: i32 = 2;
    pub const NUMBER: i32 = 3;
    pub const STRING: i32 = 4;
    pub const SYMBOL: i32 = 5;
    pub const OBJECT: i32 = 6;
    pub const FUNCTION: i32 = 7;
    pub const EXTERNAL: i32 = 8;
    pub const BIGINT: i32 = 9;
}

/// The bytes of a C string argument: `length` bytes, or up to the NUL for
/// `NAPI_AUTO_LENGTH`; `None` for a null pointer with a nonzero length or a length past
/// `INT_MAX` (`napi_invalid_arg`).
///
/// # Safety
/// `text` is readable for the bytes described.
pub(crate) unsafe fn c_bytes<'a>(text: *const c_char, length: usize) -> Option<&'a [u8]> {
    if length == AUTO_LENGTH {
        if text.is_null() {
            return None;
        }
        // SAFETY: caller contract: a NUL-terminated string.
        return Some(unsafe { core::ffi::CStr::from_ptr(text) }.to_bytes());
    }
    if length > i32::MAX as usize {
        return None;
    }
    if length == 0 {
        return Some(&[]);
    }
    if text.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    Some(unsafe { slice::from_raw_parts(text.cast::<u8>(), length) })
}

/// The UTF-16 code units of a C argument, as [`c_bytes`].
///
/// # Safety
/// As [`c_bytes`], for `u16`s.
unsafe fn c_units<'a>(text: *const u16, length: usize) -> Option<&'a [u16]> {
    if length == AUTO_LENGTH {
        if text.is_null() {
            return None;
        }
        let mut len = 0;
        // SAFETY: caller contract: a NUL-terminated string.
        while unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len` units were just read.
        return Some(unsafe { slice::from_raw_parts(text, len) });
    }
    if length > i32::MAX as usize {
        return None;
    }
    if length == 0 {
        return Some(&[]);
    }
    if text.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    Some(unsafe { slice::from_raw_parts(text, length) })
}

/// A JS string from UTF-8 (malformed sequences become U+FFFD, as V8 decodes).
pub(crate) fn string_from_utf8(rt: &mut objects::Rt, bytes: &[u8]) -> objects::PyResult<Value> {
    match string::decode_utf8(rt, bytes, false)? {
        Some((text, _)) => Ok(text),
        None => string::from_str(rt, &String::from_utf8_lossy(bytes)),
    }
}

/// The `napi_valuetype` of `value`.
pub(crate) fn type_of(rt: &objects::Rt, value: Value) -> i32 {
    if crate::lifetime::external(value).is_some() {
        return valuetype::EXTERNAL;
    }
    match napi_api::js_type(rt, value) {
        JsType::Undefined => valuetype::UNDEFINED,
        JsType::Null => valuetype::NULL,
        JsType::Boolean => valuetype::BOOLEAN,
        JsType::Number => valuetype::NUMBER,
        JsType::String => valuetype::STRING,
        JsType::Symbol => valuetype::SYMBOL,
        JsType::Object => valuetype::OBJECT,
        JsType::Function => valuetype::FUNCTION,
        JsType::BigInt => valuetype::BIGINT,
    }
}

/// Whether `value` is an object or function (what `napi_object_expected` asks for).
pub(crate) fn is_object(rt: &objects::Rt, value: Value) -> bool {
    matches!(type_of(rt, value), valuetype::OBJECT | valuetype::FUNCTION | valuetype::EXTERNAL)
}

/// `napi_get_undefined`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_undefined(env: napi_env, result: *mut napi_value) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, Value::UNDEFINED) };
    env.ok()
}

/// `napi_get_null`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_null(env: napi_env, result: *mut napi_value) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, Value::NONE) };
    env.ok()
}

/// `napi_get_boolean`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_boolean(env: napi_env, value: bool, result: *mut napi_value) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, Value::from_bool(value)) };
    env.ok()
}

/// `napi_get_global`: `globalThis`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_global(env: napi_env, result: *mut napi_value) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    let global = js!(env, napi_api::global(env.vm()));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, global) };
    env.ok()
}

/// `napi_create_int32`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_int32(env: napi_env, value: i32, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, napi_api::integer(i64::from(value))) };
    env.ok()
}

/// `napi_create_uint32`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_uint32(env: napi_env, value: u32, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, napi_api::integer(i64::from(value))) };
    env.ok()
}

/// `napi_create_int64`: the nearest double, as a JS number.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_int64(env: napi_env, value: i64, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, napi_api::number(value as f64)) };
    env.ok()
}

/// `napi_create_double`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_double(env: napi_env, value: f64, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, napi_api::number(value)) };
    env.ok()
}

/// The number behind `handle`, or the status to return.
fn number_arg(env: &mut crate::Env, handle: napi_value) -> Result<f64, napi_status> {
    if handle.is_null() {
        return Err(env.set(status::INVALID_ARG));
    }
    // SAFETY: a live handle.
    let value = unsafe { *handle };
    napi_api::number_of(env.rt(), value).ok_or_else(|| env.set(status::NUMBER_EXPECTED))
}

/// `napi_get_value_double`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_double(env: napi_env, value: napi_value, result: *mut f64) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, value, result);
    match number_arg(env, value) {
        Ok(number) => {
            // SAFETY: valid out-pointer.
            unsafe { *result = number };
            env.ok()
        }
        Err(code) => code,
    }
}

/// `ToInt32` of a double (0 for NaN and infinities).
fn to_int32(number: f64) -> i32 {
    vm::js_runtime::js_to_int32_f64(number)
}

/// `napi_get_value_int32`: `ToInt32`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_int32(env: napi_env, value: napi_value, result: *mut i32) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, value, result);
    match number_arg(env, value) {
        Ok(number) => {
            // SAFETY: valid out-pointer.
            unsafe { *result = to_int32(number) };
            env.ok()
        }
        Err(code) => code,
    }
}

/// `napi_get_value_uint32`: `ToUint32`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_uint32(env: napi_env, value: napi_value, result: *mut u32) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, value, result);
    match number_arg(env, value) {
        Ok(number) => {
            // SAFETY: valid out-pointer.
            unsafe { *result = to_int32(number) as u32 };
            env.ok()
        }
        Err(code) => code,
    }
}

/// `napi_get_value_int64`: the integer part, saturating; 0 for NaN and infinities.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_int64(env: napi_env, value: napi_value, result: *mut i64) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, value, result);
    match number_arg(env, value) {
        Ok(number) => {
            let integer = if number.is_finite() { number as i64 } else { 0 };
            // SAFETY: valid out-pointer.
            unsafe { *result = integer };
            env.ok()
        }
        Err(code) => code,
    }
}

/// `napi_get_value_bool`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bool(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    if !value.is_bool() {
        return env.set(status::BOOLEAN_EXPECTED);
    }
    // SAFETY: valid out-pointer.
    unsafe { *result = value.as_bool() };
    env.ok()
}

/// `napi_typeof`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_typeof(env: napi_env, value: napi_value, result: *mut i32) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *result = type_of(env.rt(), value) };
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Strings.
// ---------------------------------------------------------------------------------------

/// Creates a string from `make(bytes)` into `*result`.
fn create_string<T>(
    env: &mut crate::Env,
    text: Option<&[T]>,
    result: *mut napi_value,
    make: impl FnOnce(&mut objects::Rt, &[T]) -> objects::PyResult<Value>,
) -> napi_status {
    check_arg!(env, result);
    let Some(text) = text else { return env.set(status::INVALID_ARG) };
    let value = js!(env, make(env.rt(), text));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, value) };
    env.ok()
}

/// `napi_create_string_utf8`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_utf8(
    env: napi_env,
    text: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    // SAFETY: caller contract.
    let bytes = unsafe { c_bytes(text, length) };
    create_string(env, bytes, result, string_from_utf8)
}

/// `napi_create_string_latin1`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_latin1(
    env: napi_env,
    text: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    // SAFETY: caller contract.
    let bytes = unsafe { c_bytes(text, length) };
    create_string(env, bytes, result, string::from_latin1)
}

/// `napi_create_string_utf16`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_utf16(
    env: napi_env,
    text: *const u16,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    // SAFETY: caller contract.
    let units = unsafe { c_units(text, length) };
    create_string(env, units, result, napi_api::string_from_utf16)
}

/// `node_api_create_property_key_latin1`: a string (x2 interns keys on use).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_latin1(
    env: napi_env,
    text: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: same contract.
    unsafe { napi_create_string_latin1(env, text, length, result) }
}

/// `node_api_create_property_key_utf8`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_utf8(
    env: napi_env,
    text: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: same contract.
    unsafe { napi_create_string_utf8(env, text, length, result) }
}

/// `node_api_create_property_key_utf16`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_utf16(
    env: napi_env,
    text: *const u16,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: same contract.
    unsafe { napi_create_string_utf16(env, text, length, result) }
}

/// An external string: x2 copies the text, then runs the finalizer at once (`*copied`).
fn external_string(
    env: napi_env,
    data: *mut c_void,
    finalize: napi_finalize,
    hint: *mut c_void,
    copied: *mut bool,
    create: napi_status,
) -> napi_status {
    if create != status::OK {
        return create;
    }
    if let Some(finalize) = finalize {
        // SAFETY: the addon's finalizer for its own buffer, which x2 no longer needs.
        unsafe { finalize(env, data, hint) };
    }
    if !copied.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *copied = true };
    }
    // SAFETY: non-null (checked by the creation).
    unsafe { (*env).ok() }
}

/// `node_api_create_external_string_latin1`: copied (see [`external_string`]).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_external_string_latin1(
    env: napi_env,
    text: *mut c_char,
    length: usize,
    finalize: napi_finalize,
    hint: *mut c_void,
    result: *mut napi_value,
    copied: *mut bool,
) -> napi_status {
    // SAFETY: same contract.
    let create = unsafe { napi_create_string_latin1(env, text, length, result) };
    external_string(env, text.cast(), finalize, hint, copied, create)
}

/// `node_api_create_external_string_utf16`: copied (see [`external_string`]).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_external_string_utf16(
    env: napi_env,
    text: *mut u16,
    length: usize,
    finalize: napi_finalize,
    hint: *mut c_void,
    result: *mut napi_value,
    copied: *mut bool,
) -> napi_status {
    // SAFETY: same contract.
    let create = unsafe { napi_create_string_utf16(env, text, length, result) };
    external_string(env, text.cast(), finalize, hint, copied, create)
}

/// The string behind `handle`, or the status to return.
fn string_arg(env: &mut crate::Env, handle: napi_value) -> Result<Gc<Str>, napi_status> {
    if handle.is_null() {
        return Err(env.set(status::INVALID_ARG));
    }
    // SAFETY: a live handle.
    Gc::<Str>::exact(unsafe { *handle }).ok_or_else(|| env.set(status::STRING_EXPECTED))
}

/// Writes the longest prefix of whole scalars of `text` that fits in `room` bytes at `out`,
/// encoded as V8's `WriteUtf8` with `REPLACE_INVALID_UTF8` does (and as
/// [`string::utf8_length`] counts): two stored surrogate halves next to each other are one
/// scalar, a lone surrogate is U+FFFD. Returns the bytes written.
///
/// # Safety
/// `out` is writable for `room` bytes and does not overlap the string.
unsafe fn write_utf8(text: Gc<Str>, out: *mut u8, room: usize) -> usize {
    /// Writes scalar `c` (U+0080 or above) when its encoding fits in `room - written`.
    ///
    /// # Safety
    /// `out` is writable for `room` bytes.
    #[inline(always)]
    unsafe fn put(c: u32, out: *mut u8, written: usize, room: usize) -> Option<usize> {
        let size = if c < 0x800 { 2 } else if c < 0x1_0000 { 3 } else { 4 };
        if written + size > room {
            return None;
        }
        // SAFETY: `size` bytes fit (above).
        unsafe {
            let at = out.add(written);
            match size {
                2 => {
                    at.write(0xC0 | (c >> 6) as u8);
                    at.add(1).write(0x80 | (c & 63) as u8);
                }
                3 => {
                    at.write(0xE0 | (c >> 12) as u8);
                    at.add(1).write(0x80 | ((c >> 6) & 63) as u8);
                    at.add(2).write(0x80 | (c & 63) as u8);
                }
                _ => {
                    at.write(0xF0 | (c >> 18) as u8);
                    at.add(1).write(0x80 | ((c >> 12) & 63) as u8);
                    at.add(2).write(0x80 | ((c >> 6) & 63) as u8);
                    at.add(3).write(0x80 | (c & 63) as u8);
                }
            }
        }
        Some(written + size)
    }

    /// The wide-storage encoder: an ASCII run is copied a unit per byte.
    ///
    /// # Safety
    /// As [`write_utf8`].
    unsafe fn wide<U: Copy + Into<u32>>(units: &[U], out: *mut u8, room: usize) -> usize {
        let (mut index, mut written) = (0, 0);
        while let Some(&unit) = units.get(index) {
            let mut c = unit.into();
            if c < 0x80 {
                if written == room {
                    break;
                }
                // SAFETY: `written < room`.
                unsafe { out.add(written).write(c as u8) };
                written += 1;
                index += 1;
                continue;
            }
            let mut step = 1;
            if c.wrapping_sub(0xD800) < 0x800 {
                let low = units.get(index + 1).map_or(0, |&low| low.into());
                c = if c < 0xDC00 && low.wrapping_sub(0xDC00) < 0x400 {
                    step = 2;
                    0x1_0000 + ((c - 0xD800) << 10) + (low - 0xDC00)
                } else {
                    0xFFFD
                };
            }
            // SAFETY: caller contract.
            let Some(next) = (unsafe { put(c, out, written, room) }) else { break };
            written = next;
            index += step;
        }
        written
    }

    if let Some(bytes) = string::narrow_units(&text) {
        if string::is_ascii(text) {
            let n = room.min(bytes.len());
            // SAFETY: `n <= room` bytes of `out`; the string does not overlap it.
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), out, n) };
            return n;
        }
        let mut written = 0;
        for &byte in bytes {
            if byte < 0x80 {
                if written == room {
                    break;
                }
                // SAFETY: `written < room`.
                unsafe { out.add(written).write(byte) };
                written += 1;
            } else {
                // SAFETY: caller contract.
                let Some(next) = (unsafe { put(u32::from(byte), out, written, room) }) else { break };
                written = next;
            }
        }
        return written;
    }
    if let Some(units) = string::ucs2_units(&text) {
        // SAFETY: caller contract.
        return unsafe { wide(units, out, room) };
    }
    // SAFETY: caller contract.
    unsafe { wide(string::ucs4_units(&text).expect("four-byte string"), out, room) }
}

/// `napi_get_value_string_utf8`: the length in bytes (`buf` null), or as many whole
/// characters as fit in `bufsize - 1` bytes, NUL-terminated (lone surrogates as U+FFFD).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_utf8(
    env: napi_env,
    value: napi_value,
    buf: *mut c_char,
    bufsize: usize,
    result: *mut usize,
) -> napi_status {
    let env = env_not_in_gc!(env);
    let text = match string_arg(env, value) {
        Ok(text) => text,
        Err(code) => return code,
    };
    if buf.is_null() {
        check_arg!(env, result);
        // SAFETY: valid out-pointer.
        unsafe { *result = string::utf8_length(text) };
        return env.ok();
    }
    let mut written = 0;
    if bufsize != 0 {
        // SAFETY: Node-API's caller supplies `bufsize` writable bytes; one stays for the NUL.
        written = unsafe { write_utf8(text, buf.cast::<u8>(), bufsize - 1) };
        // SAFETY: `written <= bufsize - 1`.
        unsafe { *buf.add(written) = 0 };
    }
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = written };
    }
    env.ok()
}

/// Write at most `room` JS code units directly to the addon's buffer. In
/// particular, a short buffer may end between the halves of an astral point.
///
/// # Safety
/// `out` can hold the units written and does not overlap the source.
unsafe fn copy_js_units<T: Copy>(text: Gc<Str>, out: *mut T, room: usize, convert: impl Fn(u16) -> T) -> usize {
    if let Some(bytes) = string::narrow_units(&text) {
        let n = room.min(bytes.len());
        for (i, &byte) in bytes[..n].iter().enumerate() {
            // SAFETY: i is below n <= room.
            unsafe { out.add(i).write(convert(u16::from(byte))) };
        }
        return n;
    }
    if let Some(words) = string::ucs2_units(&text) {
        let n = room.min(words.len());
        for (i, &word) in words[..n].iter().enumerate() {
            // SAFETY: i is below n <= room.
            unsafe { out.add(i).write(convert(word)) };
        }
        return n;
    }
    let mut written = 0;
    for &cp in string::ucs4_units(&text).expect("four-byte string") {
        if written == room { break; }
        let first = if cp <= 0xffff { cp as u16 } else { 0xd800 | (((cp - 0x10000) >> 10) as u16) };
        // SAFETY: room checked above.
        unsafe { out.add(written).write(convert(first)) };
        written += 1;
        if cp > 0xffff {
            if written == room { break; }
            // SAFETY: the low surrogate also fits.
            unsafe { out.add(written).write(convert(0xdc00 | (cp & 1023) as u16)) };
            written += 1;
        }
    }
    written
}

/// `napi_get_value_string_latin1`: the UTF-16 length (`buf` null), or the low byte of each
/// code unit, up to `bufsize - 1`, NUL-terminated.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_latin1(
    env: napi_env,
    value: napi_value,
    buf: *mut c_char,
    bufsize: usize,
    result: *mut usize,
) -> napi_status {
    let env = env_not_in_gc!(env);
    let text = match string_arg(env, value) {
        Ok(text) => text,
        Err(code) => return code,
    };
    if buf.is_null() {
        check_arg!(env, result);
        // SAFETY: valid out-pointer.
        unsafe { *result = string::utf16_len(text) };
        return env.ok();
    }
    let mut written = 0;
    if bufsize != 0 {
        // SAFETY: Node-API's caller supplies bufsize writable bytes.
        written = unsafe { copy_js_units(text, buf, bufsize - 1, |unit| unit as c_char) };
        // SAFETY: `written <= bufsize - 1`.
        unsafe { *buf.add(written) = 0 };
    }
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = written };
    }
    env.ok()
}

/// `napi_get_value_string_utf16`: the length in code units (`buf` null), or up to
/// `bufsize - 1` units, NUL-terminated.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_utf16(
    env: napi_env,
    value: napi_value,
    buf: *mut u16,
    bufsize: usize,
    result: *mut usize,
) -> napi_status {
    let env = env_not_in_gc!(env);
    let text = match string_arg(env, value) {
        Ok(text) => text,
        Err(code) => return code,
    };
    if buf.is_null() {
        check_arg!(env, result);
        // SAFETY: valid out-pointer.
        unsafe { *result = string::utf16_len(text) };
        return env.ok();
    }
    let mut written = 0;
    if bufsize != 0 {
        // SAFETY: Node-API's caller supplies bufsize writable UTF-16 units.
        written = unsafe { copy_js_units(text, buf, bufsize - 1, |unit| unit) };
        // SAFETY: the reserved terminator is within bufsize.
        unsafe { *buf.add(written) = 0 };
    }
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = written };
    }
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Coercion and equality.
// ---------------------------------------------------------------------------------------

/// `napi_coerce_to_bool`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_bool(env: napi_env, value: napi_value, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, Value::from_bool(napi_api::truthy(value))) };
    env.ok()
}

/// `napi_coerce_to_number`: `ToNumber` (a `BigInt` or symbol throws).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_number(env: napi_env, value: napi_value, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    let number = js!(env, napi_api::to_number(env.rt(), value));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, napi_api::number(number)) };
    env.ok()
}

/// `napi_coerce_to_string`: `ToString` (a symbol throws).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_string(env: napi_env, value: napi_value, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    let text = js!(env, napi_api::to_string(env.rt(), value));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, text) };
    env.ok()
}

/// `napi_coerce_to_object`: `ToObject` (`null`/`undefined` throw).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_object(env: napi_env, value: napi_value, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    let object = js!(env, crate::object::helper_call(env, "toObject", &[value]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, object) };
    env.ok()
}

/// `napi_strict_equals`: `===`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_strict_equals(
    env: napi_env,
    lhs: napi_value,
    rhs: napi_value,
    result: *mut bool,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let lhs = value!(env, lhs);
    let rhs = value!(env, rhs);
    // SAFETY: valid out-pointer.
    unsafe { *result = napi_api::strict_equals(lhs, rhs) };
    env.ok()
}

// ---------------------------------------------------------------------------------------
// BigInt.
// ---------------------------------------------------------------------------------------

/// Stores a JS `BigInt` of `integer` into `*result`.
fn put_bigint(env: &mut crate::Env, integer: BigInt, result: *mut napi_value) -> napi_status {
    let int = js!(env, int::from_big(env.rt(), integer));
    let bigint = js!(env, napi_api::bigint(env.rt(), int));
    // SAFETY: valid out-pointer (checked by the callers).
    unsafe { env.put(result, bigint) };
    env.ok()
}

/// `napi_create_bigint_int64`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_int64(env: napi_env, value: i64, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    put_bigint(env, BigInt::from(value), result)
}

/// `napi_create_bigint_uint64`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_uint64(env: napi_env, value: u64, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    put_bigint(env, BigInt::from(value), result)
}

/// The largest `BigInt` V8 makes, in 64-bit words (2^30 bits): more throws a `RangeError`.
const MAX_BIGINT_WORDS: usize = (1 << 30) / 64;

/// `napi_create_bigint_words`: little-endian magnitude words and a sign.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_words(
    env: napi_env,
    sign_bit: i32,
    word_count: usize,
    words: *const u64,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, words, result);
    if word_count > i32::MAX as usize {
        return env.set(status::INVALID_ARG);
    }
    if word_count > MAX_BIGINT_WORDS {
        let error = js!(env, crate::error::make_error(env, crate::error::Kind::Range, "Maximum BigInt size exceeded", None));
        env.set_pending(error);
        return env.set(status::PENDING_EXCEPTION);
    }
    // SAFETY: `word_count` readable words.
    let words = unsafe { slice::from_raw_parts(words, word_count) };
    let digits: Vec<u32> = words.iter().flat_map(|word| [*word as u32, (*word >> 32) as u32]).collect();
    let sign = if sign_bit != 0 { Sign::Minus } else { Sign::Plus };
    put_bigint(env, BigInt::from_slice(sign, &digits), result)
}

/// The integer behind a `BigInt` handle, or the status to return.
fn bigint_arg(env: &mut crate::Env, handle: napi_value) -> Result<BigInt, napi_status> {
    if handle.is_null() {
        return Err(env.set(status::INVALID_ARG));
    }
    // SAFETY: a live handle.
    let value = unsafe { *handle };
    napi_api::bigint_value(value).map(int::to_big).ok_or_else(|| env.set(status::BIGINT_EXPECTED))
}

/// The low 64 bits of `integer` in two's complement.
fn low_u64(integer: &BigInt) -> u64 {
    let (sign, digits) = integer.to_u64_digits();
    let low = digits.first().copied().unwrap_or(0);
    if sign == Sign::Minus { low.wrapping_neg() } else { low }
}

/// `napi_get_value_bigint_int64`: the value modulo 2^64 as `int64_t`; `lossless` when it
/// fits.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_int64(
    env: napi_env,
    value: napi_value,
    result: *mut i64,
    lossless: *mut bool,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, value, result, lossless);
    let integer = match bigint_arg(env, value) {
        Ok(integer) => integer,
        Err(code) => return code,
    };
    // SAFETY: valid out-pointers.
    unsafe {
        *result = low_u64(&integer) as i64;
        *lossless = i64::try_from(&integer).is_ok();
    }
    env.ok()
}

/// `napi_get_value_bigint_uint64`: the value modulo 2^64; `lossless` when it fits.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_uint64(
    env: napi_env,
    value: napi_value,
    result: *mut u64,
    lossless: *mut bool,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, value, result, lossless);
    let integer = match bigint_arg(env, value) {
        Ok(integer) => integer,
        Err(code) => return code,
    };
    // SAFETY: valid out-pointers.
    unsafe {
        *result = low_u64(&integer);
        *lossless = u64::try_from(&integer).is_ok();
    }
    env.ok()
}

/// `napi_get_value_bigint_words`: the word count needed (`words` null), or the sign and as
/// many low magnitude words as `*word_count` allows; `*word_count` becomes the count needed.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_words(
    env: napi_env,
    value: napi_value,
    sign_bit: *mut i32,
    word_count: *mut usize,
    words: *mut u64,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, value, word_count);
    let integer = match bigint_arg(env, value) {
        Ok(integer) => integer,
        Err(code) => return code,
    };
    let (sign, digits) = integer.to_u64_digits();
    if words.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *word_count = digits.len() };
        return env.ok();
    }
    check_arg!(env, sign_bit);
    // SAFETY: valid in/out pointers per the contract.
    unsafe {
        let room = (*word_count).min(digits.len());
        core::ptr::copy_nonoverlapping(digits.as_ptr(), words, room);
        *sign_bit = i32::from(sign == Sign::Minus);
        *word_count = digits.len();
    }
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Dates and symbols.
// ---------------------------------------------------------------------------------------

/// `napi_create_date`: `new Date(time)`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_date(env: napi_env, time: f64, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let date = js!(env, crate::object::helper_call(env, "date", &[napi_api::number(time)]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, date) };
    env.ok()
}

/// `napi_is_date`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_date(env: napi_env, value: napi_value, is_date: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, is_date);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *is_date = napi_api::is_date(env.rt(), value) };
    env.ok()
}

/// `napi_get_date_value`: the time value.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_date_value(env: napi_env, value: napi_value, result: *mut f64) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    if !napi_api::is_date(env.rt(), value) {
        return env.set(status::DATE_EXPECTED);
    }
    // SAFETY: valid out-pointer.
    unsafe { *result = napi_api::date_value(env.rt(), value) };
    env.ok()
}

/// `napi_create_symbol`: `Symbol(description)`; the description, when given, must be a
/// string.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_symbol(env: napi_env, description: napi_value, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let description = if description.is_null() {
        Value::UNDEFINED
    } else {
        // SAFETY: a live handle.
        let value = unsafe { *description };
        if !value.is_str() {
            return env.set(status::STRING_EXPECTED);
        }
        value
    };
    let symbol = js!(env, crate::object::helper_call(env, "symbol", &[description]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, symbol) };
    env.ok()
}

/// `node_api_symbol_for`: `Symbol.for(description)`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_symbol_for(
    env: napi_env,
    text: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    // SAFETY: caller contract.
    let Some(bytes) = (unsafe { c_bytes(text, length) }) else { return env.set(status::INVALID_ARG) };
    let key = js!(env, string_from_utf8(env.rt(), bytes));
    let symbol = js!(env, crate::object::helper_call(env, "symbolFor", &[key]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, symbol) };
    env.ok()
}

/// `napi_get_version`: the Node-API version x2 implements.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_version(env: napi_env, result: *mut u32) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { *result = crate::NAPI_VERSION };
    env.ok()
}

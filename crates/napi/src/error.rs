//! Errors and exceptions: creating and throwing errors, the pending exception, fatal errors.

use core::ffi::c_char;
use std::io::Write as _;

use abi::Value;
use objects::PyResult;
use vm::js_runtime::napi_api;

use crate::env::{Env, check_arg, get_env, env_not_in_gc, js, napi_env, napi_status, napi_value, preamble, value};
use crate::status;
use crate::value::{AUTO_LENGTH, c_bytes, string_from_utf8};

/// The error classes Node-API creates.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Error = 0,
    Type = 1,
    Range = 2,
    Syntax = 3,
}

/// `new <kind>(message)` with an own `code` when given.
pub(crate) fn make_error(env: &mut Env, kind: Kind, message: &str, code: Option<&str>) -> PyResult<Value> {
    let message = objects::string::from_str(env.rt(), message)?;
    let code = match code {
        Some(code) => objects::string::from_str(env.rt(), code)?,
        None => Value::UNDEFINED,
    };
    error_from_values(env, kind, message, code)
}

fn error_from_values(env: &mut Env, kind: Kind, message: Value, code: Value) -> PyResult<Value> {
    crate::object::helper_call(env, "createError", &[napi_api::integer(kind as i64), message, code])
}

/// `napi_create_error` and its kinds: `message` (and `code`, when given) must be strings.
fn create_error(env: napi_env, kind: Kind, code: napi_value, message: napi_value, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let message = value!(env, message);
    if !message.is_str() {
        return env.set(status::STRING_EXPECTED);
    }
    let code = if code.is_null() {
        Value::UNDEFINED
    } else {
        // SAFETY: a live handle.
        let code = unsafe { *code };
        if !code.is_str() {
            return env.set(status::STRING_EXPECTED);
        }
        code
    };
    let error = js!(env, error_from_values(env, kind, message, code));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, error) };
    env.ok()
}

/// `napi_create_error`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_error(env: napi_env, code: napi_value, msg: napi_value, result: *mut napi_value) -> napi_status {
    create_error(env, Kind::Error, code, msg, result)
}

/// `napi_create_type_error`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_type_error(env: napi_env, code: napi_value, msg: napi_value, result: *mut napi_value) -> napi_status {
    create_error(env, Kind::Type, code, msg, result)
}

/// `napi_create_range_error`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_range_error(env: napi_env, code: napi_value, msg: napi_value, result: *mut napi_value) -> napi_status {
    create_error(env, Kind::Range, code, msg, result)
}

/// `node_api_create_syntax_error`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_syntax_error(env: napi_env, code: napi_value, msg: napi_value, result: *mut napi_value) -> napi_status {
    create_error(env, Kind::Syntax, code, msg, result)
}

/// `napi_throw`: makes `error` the pending exception (thrown into JS when the callback
/// returns).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw(env: napi_env, error: napi_value) -> napi_status {
    let env = preamble!(env);
    let error = value!(env, error);
    env.set_pending(error);
    env.ok()
}

/// `napi_throw_error` and its kinds: a new error of `msg` (and `code`, when not null).
fn throw_error(env: napi_env, kind: Kind, code: *const c_char, msg: *const c_char) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, msg);
    // SAFETY: caller contract: NUL-terminated strings.
    let Some(message) = (unsafe { c_bytes(msg, AUTO_LENGTH) }) else { return env.set(status::INVALID_ARG) };
    let message = js!(env, string_from_utf8(env.rt(), message));
    let code = if code.is_null() {
        Value::UNDEFINED
    } else {
        // SAFETY: as above.
        let Some(code) = (unsafe { c_bytes(code, AUTO_LENGTH) }) else { return env.set(status::INVALID_ARG) };
        js!(env, string_from_utf8(env.rt(), code))
    };
    let error = js!(env, error_from_values(env, kind, message, code));
    env.set_pending(error);
    env.ok()
}

/// `napi_throw_error`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_error(env: napi_env, code: *const c_char, msg: *const c_char) -> napi_status {
    throw_error(env, Kind::Error, code, msg)
}

/// `napi_throw_type_error`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_type_error(env: napi_env, code: *const c_char, msg: *const c_char) -> napi_status {
    throw_error(env, Kind::Type, code, msg)
}

/// `napi_throw_range_error`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_range_error(env: napi_env, code: *const c_char, msg: *const c_char) -> napi_status {
    throw_error(env, Kind::Range, code, msg)
}

/// `node_api_throw_syntax_error`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_throw_syntax_error(env: napi_env, code: *const c_char, msg: *const c_char) -> napi_status {
    throw_error(env, Kind::Syntax, code, msg)
}

/// `napi_is_error`: made by an `Error` constructor.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_error(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *result = napi_api::is_error(env.rt(), value) };
    env.ok()
}

/// `napi_is_exception_pending`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_exception_pending(env: napi_env, result: *mut bool) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer.
    unsafe { *result = env.has_pending() };
    env.ok()
}

/// `napi_get_and_clear_last_exception`: the pending exception (`undefined` when none), now
/// no longer pending.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_and_clear_last_exception(env: napi_env, result: *mut napi_value) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    let exception = env.take_pending().unwrap_or(Value::UNDEFINED);
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, exception) };
    env.ok()
}

/// `napi_fatal_exception`: reports `err` as an uncaught exception (`process`'s
/// `uncaughtException`, else the uncaught-error exit).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_fatal_exception(env: napi_env, err: napi_value) -> napi_status {
    let env = preamble!(env);
    let err = value!(env, err);
    if napi_api::report_uncaught(env.vm(), err).is_err() {
        return env.caught();
    }
    env.ok()
}

/// Prints Node's fatal-error report and aborts.
pub(crate) fn fatal(location: &str, message: &str) -> ! {
    let mut stderr = std::io::stderr().lock();
    let _ = if location.is_empty() {
        writeln!(stderr, "FATAL ERROR: {message}")
    } else {
        writeln!(stderr, "FATAL ERROR: {location} {message}")
    };
    let _ = stderr.flush();
    std::process::abort();
}

/// Text of a C string argument with an explicit or `NAPI_AUTO_LENGTH` length.
///
/// # Safety
/// As [`c_bytes`].
unsafe fn c_text(text: *const c_char, length: usize) -> String {
    // SAFETY: caller contract.
    unsafe { c_bytes(text, length) }.map(|bytes| String::from_utf8_lossy(bytes).into_owned()).unwrap_or_default()
}

/// `napi_fatal_error`: prints `FATAL ERROR: <location> <message>` and aborts.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_fatal_error(
    location: *const c_char,
    location_len: usize,
    message: *const c_char,
    message_len: usize,
) -> ! {
    // SAFETY: caller contract.
    let (location, message) = unsafe { (c_text(location, location_len), c_text(message, message_len)) };
    fatal(&location, &message)
}

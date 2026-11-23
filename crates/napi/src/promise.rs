//! Promises and deferreds.

use core::ptr;

use abi::{RootRange, Value};
use vm::js_runtime::napi_api;

use crate::env::{check_arg, env_not_in_gc, js, napi_env, napi_status, napi_value, preamble, value};

/// A `napi_deferred`: the promise, rooted until it is settled.
pub struct Deferred {
    promise: Value,
    root: RootRange,
}

/// `napi_deferred`.
pub type napi_deferred = *mut Deferred;

/// `napi_create_promise`: a pending promise and the deferred that settles it.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_promise(env: napi_env, deferred: *mut napi_deferred, promise: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, deferred, promise);
    let created = js!(env, napi_api::new_promise(env.vm()));
    let boxed = Box::into_raw(Box::new(Deferred { promise: created, root: RootRange::new(ptr::null(), 0) }));
    // SAFETY: just made; the box never moves; unlinked when settled.
    unsafe {
        (*boxed).root.set(&raw const (*boxed).promise, 1);
        env.rt().th.link_roots(&raw mut (*boxed).root);
        *deferred = boxed;
        env.put(promise, created);
    }
    env.ok()
}

/// Settles and frees `deferred`.
fn conclude(env: napi_env, deferred: napi_deferred, value: napi_value, fulfil: bool) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, deferred);
    let value = value!(env, value);
    // SAFETY: a deferred `napi_create_promise` made, settled once.
    let boxed = unsafe { Box::from_raw(deferred) };
    let mut boxed = boxed;
    // SAFETY: linked when made.
    unsafe { env.rt().th.unlink_roots(&raw mut boxed.root) };
    let promise = boxed.promise;
    env.push(promise);
    drop(boxed);
    let settled = if fulfil {
        napi_api::resolve(env.vm(), promise, value)
    } else {
        napi_api::reject(env.vm(), promise, value)
    };
    js!(env, settled);
    env.ok()
}

/// `napi_resolve_deferred`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_resolve_deferred(env: napi_env, deferred: napi_deferred, resolution: napi_value) -> napi_status {
    conclude(env, deferred, resolution, true)
}

/// `napi_reject_deferred`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reject_deferred(env: napi_env, deferred: napi_deferred, rejection: napi_value) -> napi_status {
    conclude(env, deferred, rejection, false)
}

/// `napi_is_promise`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_promise(env: napi_env, value: napi_value, is_promise: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, is_promise);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *is_promise = napi_api::is_promise(env.rt(), value) };
    env.ok()
}

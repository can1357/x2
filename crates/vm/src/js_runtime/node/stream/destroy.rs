//! Destruction and asynchronous construction, ported from Node v26's
//! `lib/internal/streams/destroy.js`.
//!
//! `destroy` marks both sides destroyed at once, runs `_destroy` (after `_construct` when that
//! is still pending), then emits `'error'` and `'close'` on later ticks, each at most once.

use core::cell::Cell;

use abi::Value;
use objects::{Gc, PyResult, Rt};

use super::super::{Key, is_nullish, next_tick};
use super::predicates::{is_destroyed, is_finished, is_request, is_server_request};
use super::{
    AUTO_DESTROY, CLOSE, CLOSE_EMITTED, CLOSED, CONSTRUCTED, DESTROY, DESTROYED, DESTROYED_KEY, EMIT_CLOSE, ERROR,
    ERROR_EMITTED, ERRORED, ERRORED_KEY, K_CONSTRUCT, K_DESTROY, K_IS_DESTROYED, LISTENER_COUNT, Native, ONCE,
    attempt, call, emit, emit_value, has_method, invoke, is_function, missing_state, prop, put, record, states, stream_error,
};
use crate::binding::{class_alloc, native};
use crate::js_runtime::ops_helpers::js_truthy;
use crate::js_runtime::{arg, vm_of};

static DESTROY_METHOD: Key = Key::name("_destroy");
static CONSTRUCT_METHOD: Key = Key::name("_construct");
static SOCKET: Key = Key::name("socket");
static ABORT: Key = Key::name("abort");
static REQ: Key = Key::name("req");
static CLOSE_METHOD: Key = Key::name("close");
static REJECTION: Key = Key::registered("nodejs.rejection");

/// Node's `checkError`: records `error` as both sides' `errored` unless they have one.
fn check_error(rt: &mut Rt, error: Value, w: Value, r: Value) -> PyResult<()> {
    if !js_truthy(error) {
        return Ok(());
    }
    for side in [w, r] {
        if let Some(state) = record(&side) {
            if !state.has(ERRORED) {
                state.set_errored(rt, side, error);
            }
        } else if js_truthy(side) && !js_truthy(prop(rt, side, &ERRORED_KEY)?) {
            put(rt, side, &ERRORED_KEY, error)?;
        }
    }
    Ok(())
}

/// Sets `bits` on both records.
fn mark(r: Value, w: Value, bits: u32) {
    for side in [w, r] {
        if let Some(state) = record(&side) {
            state.on(bits);
        }
    }
}

/// Whether either record has one of `bits`.
fn either(r: Value, w: Value, bits: u32) -> bool {
    record(&w).is_some_and(|state| state.has(bits)) || record(&r).is_some_and(|state| state.has(bits))
}

/// Node's `destroy(err, cb)` on `stream`.
///
/// # Errors
/// What `_destroy` or the callback throws; `TypeError` for a stream without state.
pub(super) fn destroy(rt: &mut Rt, stream: Value, error: Value, callback: Value) -> PyResult<()> {
    let (r, w) = states(rt, stream)?;
    if either(r, w, DESTROYED) {
        if is_function(rt, callback) {
            invoke(rt, callback, &[])?;
        }
        return Ok(());
    }
    check_error(rt, error, w, r)?;
    mark(r, w, DESTROYED);
    let state = if js_truthy(w) { w } else { r };
    let constructed = match record(&state) {
        Some(state) => state.has(CONSTRUCTED),
        None if !js_truthy(state) => return Err(missing_state(rt, state, "_readableState")),
        None => false,
    };
    if constructed {
        return destroy_now(rt, stream, error, callback);
    }
    let bound = objects::tuple::from_slice(rt, &[stream, error, callback])?;
    let listener = DESTROY_AFTER_CONSTRUCT.bind(rt, bound)?;
    let event = K_DESTROY.get(rt)?;
    call(rt, stream, &ONCE, &[event, listener]).map(drop)
}

static DESTROY_AFTER_CONSTRUCT: Native = Native::new("", destroy_after_construct);

/// The `kDestroy` listener of a stream destroyed while constructing.
fn destroy_after_construct(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    let bound = Gc::<objects::tuple::Tuple>::exact(bound).expect("bound to (stream, err, cb)");
    let item = |index| objects::tuple::item_at(bound, index).unwrap_or(Value::UNDEFINED);
    let (stream, error, callback) = (item(0), item(1), item(2));
    let error = stream_error(rt, "aggregateTwoErrors", &[arg(args, 0), error])?;
    destroy_now(rt, stream, error, callback)?;
    Ok(Value::UNDEFINED)
}

/// What a `_destroy` call's callback closes over.
#[native(module = "stream", name = "DestroyCall")]
struct DestroyCall {
    stream: Value,
    callback: Value,
    called: Cell<bool>,
}

/// The state of one `_destroy` call.
#[native(js)]
impl DestroyCall {}

/// Node's `_destroy(self, err, cb)`.
fn destroy_now(rt: &mut Rt, stream: Value, error: Value, callback: Value) -> PyResult<()> {
    let class = DestroyCall::JS.install(vm_of(rt))?;
    let call_state = class_alloc(rt, class, DestroyCall { stream, callback, called: Cell::new(false) })?;
    let on_destroy = ON_DESTROY.bind(rt, call_state)?;
    let error = if js_truthy(error) { error } else { Value::NONE };
    if let Err(thrown) = attempt(rt, |rt| call(rt, stream, &DESTROY_METHOD, &[error, on_destroy]))? {
        on_destroy_call(rt, call_state, thrown)?;
    }
    Ok(())
}

static ON_DESTROY: Native = Native::new("onDestroy", on_destroy);

fn on_destroy(rt: &mut Rt, call_state: Value, args: &[Value]) -> PyResult<Value> {
    on_destroy_call(rt, call_state, arg(args, 0))?;
    Ok(Value::UNDEFINED)
}

/// Node's `onDestroy(err)`: `_destroy` finished.
fn on_destroy_call(rt: &mut Rt, call_state: Value, error: Value) -> PyResult<()> {
    let destroy_call = objects::native::get::<DestroyCall>(&call_state).expect("bound to a destroy call");
    if destroy_call.called.get() {
        return Ok(());
    }
    destroy_call.called.set(true);
    let (stream, callback) = (destroy_call.stream, destroy_call.callback);
    let (r, w) = states(rt, stream)?;
    check_error(rt, error, w, r)?;
    mark(r, w, CLOSED);
    if is_function(rt, callback) {
        invoke(rt, callback, &[error])?;
    }
    if js_truthy(error) {
        let tick = EMIT_ERROR_CLOSE.get(rt)?;
        next_tick(rt, tick, &[stream, error])
    } else {
        let tick = EMIT_CLOSE_TICK.get(rt)?;
        next_tick(rt, tick, &[stream])
    }
}

static EMIT_ERROR_CLOSE: Native = Native::new("emitErrorCloseNT", emit_error_close);
static EMIT_CLOSE_TICK: Native = Native::new("emitCloseNT", emit_close);
static EMIT_ERROR: Native = Native::new("emitErrorNT", emit_error);

/// Node's `emitErrorCloseNT`.
fn emit_error_close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    emit_error_now(rt, arg(args, 0), arg(args, 1))?;
    emit_close_now(rt, arg(args, 0))?;
    Ok(Value::UNDEFINED)
}

fn emit_close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    emit_close_now(rt, arg(args, 0))?;
    Ok(Value::UNDEFINED)
}

fn emit_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    emit_error_now(rt, arg(args, 0), arg(args, 1))?;
    Ok(Value::UNDEFINED)
}

/// Node's `emitCloseNT`.
fn emit_close_now(rt: &mut Rt, stream: Value) -> PyResult<()> {
    let (r, w) = states(rt, stream)?;
    mark(r, w, CLOSE_EMITTED);
    if either(r, w, EMIT_CLOSE) {
        emit(rt, stream, &CLOSE, &[])?;
    }
    Ok(())
}

/// Node's `emitErrorNT`.
fn emit_error_now(rt: &mut Rt, stream: Value, error: Value) -> PyResult<()> {
    let (r, w) = states(rt, stream)?;
    if either(r, w, ERROR_EMITTED) {
        return Ok(());
    }
    mark(r, w, ERROR_EMITTED);
    emit(rt, stream, &ERROR, &[error])
}

/// Node's `undestroy()` on `stream`.
///
/// # Errors
/// What reading the states throws.
pub(super) fn undestroy(rt: &mut Rt, stream: Value) -> PyResult<()> {
    let (r, w) = states(rt, stream)?;
    if let Some(state) = objects::native::get::<super::ReadableState>(&r) {
        super::readable::undestroy(state);
    }
    if let Some(state) = objects::native::get::<super::WritableState>(&w) {
        super::writable::undestroy(state);
    }
    Ok(())
}

/// Whether a state value says destroyed: its flag, or `destroyed` of another object.
fn side_destroyed(rt: &mut Rt, side: Value) -> PyResult<bool> {
    match record(&side) {
        Some(state) => Ok(state.has(DESTROYED)),
        None if js_truthy(side) => Ok(js_truthy(prop(rt, side, &DESTROYED_KEY)?)),
        None => Ok(false),
    }
}

/// Node's `errorOrDestroy(stream, err, sync)`: destroys an `autoDestroy` stream, otherwise
/// records the error and emits it (on the next tick when `sync`).
///
/// # Errors
/// What `destroy` or a listener throws.
pub(super) fn error_or_destroy_impl(rt: &mut Rt, stream: Value, error: Value, sync: bool) -> PyResult<()> {
    let (r, w) = states(rt, stream)?;
    if side_destroyed(rt, w)? || side_destroyed(rt, r)? {
        return Ok(());
    }
    if either(r, w, AUTO_DESTROY) {
        return call(rt, stream, &DESTROY, &[error]).map(drop);
    }
    if !js_truthy(error) {
        return Ok(());
    }
    for side in [w, r] {
        if let Some(state) = record(&side) {
            if !state.has(ERRORED) {
                state.set_errored(rt, side, error);
            }
        } else if js_truthy(side) {
            put(rt, side, &ERRORED_KEY, error)?;
        }
    }
    if sync {
        let tick = EMIT_ERROR.get(rt)?;
        next_tick(rt, tick, &[stream, error])
    } else {
        emit_error_now(rt, stream, error)
    }
}

/// `errorOrDestroy(stream, err, sync)`.
#[native(js = "errorOrDestroy")]
pub(super) fn error_or_destroy(rt: &mut Rt, stream: Value, error: Value, sync: Value) -> PyResult<()> {
    error_or_destroy_impl(rt, stream, error, js_truthy(sync))
}

/// `if (stream._construct != null) construct(stream, onConstructed)`: the constructors'
/// asynchronous construction, whose callback runs each side's `kOnConstructed`.
///
/// # Errors
/// What reading `_construct`, `once` or scheduling throws.
pub(super) fn construct_with_hook(rt: &mut Rt, stream: Value) -> PyResult<()> {
    if is_nullish(prop(rt, stream, &CONSTRUCT_METHOD)?) {
        return Ok(());
    }
    let hook = ON_CONSTRUCTED.bind(rt, stream)?;
    construct(rt, stream, hook)
}

static ON_CONSTRUCTED: Native = Native::new("", on_constructed);

/// `() => { this._readableState[kOnConstructed](this); this._writableState[kOnConstructed](this) }`.
fn on_constructed(rt: &mut Rt, stream: Value, _: &[Value]) -> PyResult<Value> {
    let (r, w) = states(rt, stream)?;
    super::readable::on_constructed(rt, stream, r)?;
    super::writable::on_constructed(rt, stream, w)?;
    Ok(Value::UNDEFINED)
}

/// Node's `construct(stream, cb)`.
fn construct(rt: &mut Rt, stream: Value, callback: Value) -> PyResult<()> {
    if !has_method(rt, stream, &CONSTRUCT_METHOD)? {
        return Ok(());
    }
    let (r, w) = states(rt, stream)?;
    for side in [r, w] {
        if let Some(state) = record(&side) {
            state.off(CONSTRUCTED);
        }
    }
    let event = K_CONSTRUCT.get(rt)?;
    call(rt, stream, &ONCE, &[event, callback])?;
    let count = call(rt, stream, &LISTENER_COUNT, &[event])?;
    if crate::js_runtime::js_to_number(rt, count)? > 1.0 {
        return Ok(());
    }
    let tick = CONSTRUCT_TICK.get(rt)?;
    next_tick(rt, tick, &[stream])
}

/// What a `_construct` call's callback closes over.
#[native(module = "stream", name = "ConstructCall")]
struct ConstructCall {
    stream: Value,
    called: Cell<bool>,
}

/// The state of one `_construct` call.
#[native(js)]
impl ConstructCall {}

static CONSTRUCT_TICK: Native = Native::new("constructNT", construct_tick);
static ON_CONSTRUCT: Native = Native::new("onConstruct", on_construct);
static CONSTRUCT_CALLBACK: Native = Native::new("", construct_callback);

/// Node's `constructNT`.
fn construct_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let stream = arg(args, 0);
    let class = ConstructCall::JS.install(vm_of(rt))?;
    let call_state = class_alloc(rt, class, ConstructCall { stream, called: Cell::new(false) })?;
    let on_construct = ON_CONSTRUCT.bind(rt, call_state)?;
    let callback = CONSTRUCT_CALLBACK.bind(rt, on_construct)?;
    if let Err(thrown) = attempt(rt, |rt| call(rt, stream, &CONSTRUCT_METHOD, &[callback]))? {
        next_tick(rt, on_construct, &[thrown])?;
    }
    Ok(Value::UNDEFINED)
}

/// `(err) => process.nextTick(onConstruct, err)`.
fn construct_callback(rt: &mut Rt, on_construct: Value, args: &[Value]) -> PyResult<Value> {
    next_tick(rt, on_construct, &[arg(args, 0)])?;
    Ok(Value::UNDEFINED)
}

/// Node's `onConstruct(err)`.
fn on_construct(rt: &mut Rt, call_state: Value, args: &[Value]) -> PyResult<Value> {
    let error = arg(args, 0);
    let construct_call = objects::native::get::<ConstructCall>(&call_state).expect("bound to a construct call");
    let stream = construct_call.stream;
    if construct_call.called.get() {
        let error = if is_nullish(error) { stream_error(rt, "errMultipleCallback", &[])? } else { error };
        error_or_destroy_impl(rt, stream, error, false)?;
        return Ok(Value::UNDEFINED);
    }
    construct_call.called.set(true);
    let (r, w) = states(rt, stream)?;
    mark(r, w, CONSTRUCTED);
    let state = if js_truthy(w) { w } else { r };
    if side_destroyed(rt, state)? {
        let event = K_DESTROY.get(rt)?;
        emit_value(rt, stream, event, &[error])?;
    } else if js_truthy(error) {
        error_or_destroy_impl(rt, stream, error, true)?;
    } else {
        let event = K_CONSTRUCT.get(rt)?;
        emit_value(rt, stream, event, &[])?;
    }
    Ok(Value::UNDEFINED)
}

static EMIT_CLOSE_LEGACY: Native = Native::new("emitCloseLegacy", emit_close_legacy);
static EMIT_ERROR_CLOSE_LEGACY: Native = Native::new("emitErrorCloseLegacy", emit_error_close_legacy);

fn emit_close_legacy(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    emit(rt, arg(args, 0), &CLOSE, &[])?;
    Ok(Value::UNDEFINED)
}

fn emit_error_close_legacy(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let stream = arg(args, 0);
    emit(rt, stream, &ERROR, &[arg(args, 1)])?;
    let tick = EMIT_CLOSE_LEGACY.get(rt)?;
    next_tick(rt, tick, &[stream])?;
    Ok(Value::UNDEFINED)
}

/// `destroyer(stream, err)`: destroys any kind of stream, an HTTP request by aborting it.
#[native(js = "destroyer")]
pub(super) fn destroyer(rt: &mut Rt, stream: Value, error: Value) -> PyResult<()> {
    if !js_truthy(stream) || js_truthy(is_destroyed(rt, stream)?) {
        return Ok(());
    }
    let mut error = error;
    if !js_truthy(error) && !js_truthy(is_finished(rt, stream, Value::UNDEFINED)?) {
        error = stream_error(rt, "abortError", &[])?;
    }
    if is_server_request(rt, stream)? {
        put(rt, stream, &SOCKET, Value::NONE)?;
        call(rt, stream, &DESTROY, &[error])?;
    } else if is_request(rt, stream)? {
        call(rt, stream, &ABORT, &[])?;
    } else if let request = prop(rt, stream, &REQ)?
        && is_request(rt, request)?
    {
        call(rt, request, &ABORT, &[])?;
    } else if has_method(rt, stream, &DESTROY)? {
        call(rt, stream, &DESTROY, &[error])?;
    } else if has_method(rt, stream, &CLOSE_METHOD)? {
        call(rt, stream, &CLOSE_METHOD, &[])?;
    } else if js_truthy(error) {
        let tick = EMIT_ERROR_CLOSE_LEGACY.get(rt)?;
        next_tick(rt, tick, &[stream, error])?;
    } else {
        let tick = EMIT_CLOSE_LEGACY.get(rt)?;
        next_tick(rt, tick, &[stream])?;
    }
    if !js_truthy(prop(rt, stream, &DESTROYED_KEY)?) {
        put(rt, stream, &K_IS_DESTROYED, Value::TRUE)?;
    }
    Ok(())
}

static CAPTURE_REJECTION: Native = Native::method("", capture_rejection);

/// `[EE.captureRejectionSymbol](err)`: `this.destroy(err)`.
fn capture_rejection(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    call(rt, arg(args, 0), &DESTROY, &[arg(args, 1)])?;
    Ok(Value::UNDEFINED)
}

/// Defines `prototype[EE.captureRejectionSymbol]`, which destroys the stream with the error.
///
/// # Errors
/// What the definition throws.
pub(super) fn define_capture_rejection(rt: &mut Rt, prototype: Value) -> PyResult<()> {
    use crate::js_runtime::properties::Descriptor;
    let function = CAPTURE_REJECTION.get(rt)?;
    let key = REJECTION.get(rt)?;
    crate::js_runtime::open_class::define(rt, prototype, key, &Descriptor::full_data(function, true, true, true))
}

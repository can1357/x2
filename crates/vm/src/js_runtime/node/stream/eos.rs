//! `finished` and `addAbortSignal`, ported from Node v26's
//! `lib/internal/streams/{end-of-stream,add-abort-signal}.js`.
//!
//! `finished(stream, options, callback)` calls back once the stream ended and finished, or
//! errored, or closed early (`ERR_STREAM_PREMATURE_CLOSE`), and returns a function that
//! removes its listeners. WHATWG streams go to `eosWeb` in `internal:streams`.

use core::cell::Cell;

use abi::Value;
use objects::{PyResult, Rt};

use super::super::{Key, is_nullish, next_tick, validate};
use super::predicates::{
    is_closed, is_readable, is_readable_errored, is_readable_finished, is_readable_node_stream, is_readable_stream, is_request,
    is_web_stream, is_writable, is_writable_errored, is_writable_finished, is_writable_node_stream, is_writable_stream,
    node_stream, will_emit_close,
};
use super::{
    CLOSE, DESTROY, DESTROYED_KEY, END, ERROR, FINISH, Native, ON, READABLE, READABLE_STATE, REMOVE_LISTENER, SIGNAL, WRITABLE,
    WRITABLE_STATE, call, is_function, prop, stream_error, text, throw_stream_error,
};
use crate::binding::{Slot, This, class_alloc, native};
use crate::js_runtime::ops_helpers::{has_property, js_truthy};
use crate::js_runtime::{arg, call_this, symbols, vm_of};

static ERROR_OPTION: Key = Key::name("error");
static ABORTED: Key = Key::name("aborted");
static COMPLETE: Key = Key::name("complete");
static ABORT: Key = Key::name("abort");
static REQUEST: Key = Key::name("request");
static REQ: Key = Key::name("req");
static PENDINGCB: Key = Key::name("pendingcb");
static ERROR_EMITTED: Key = Key::name("errorEmitted");
static CONTROLLER_ERROR: Key = Key::registered("nodejs.webstream.controllerErrorFunction");

/// What one `finished` call closes over (Node keeps it in the closures of `eos`).
#[native(module = "stream", name = "Finished")]
struct Eos {
    stream: Value,
    signal: Value,
    readable: bool,
    writable: bool,
    callback: Slot,
    disposable: Slot,
    called: Cell<bool>,
    cancelled: Cell<bool>,
    will_emit_close: Cell<bool>,
    writable_finished: Cell<bool>,
    readable_finished: Cell<bool>,
    on_legacy_finish: Slot,
    on_finish: Slot,
    on_end: Slot,
    on_error: Slot,
    on_close: Slot,
    on_closed: Slot,
    on_request: Slot,
}

/// The listeners of one `finished` call.
#[native(js)]
impl Eos {}

fn eos_of(record: &Value) -> &Eos {
    objects::native::get::<Eos>(record).expect("bound to a finished record")
}

static ON_LEGACY_FINISH: Native = Native::new("onlegacyfinish", on_legacy_finish);
static ON_FINISH: Native = Native::new("onfinish", on_finish);
static ON_END: Native = Native::new("onend", on_end);
static ON_ERROR: Native = Native::new("onerror", on_error);
static ON_CLOSE: Native = Native::new("onclose", on_close);
static ON_CLOSED: Native = Native::new("onclosed", on_closed);
static ON_REQUEST: Native = Native::new("onrequest", on_request);
static CLEANUP: Native = Native::new("cleanup", cleanup);
static ON_ABORT: Native = Native::new("abort", on_abort);

/// `finished(stream[, options], callback)`.
#[native(js = "finished")]
pub(super) fn finished(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let stream = arg(args, 0);
    let (options, callback) = if args.len() == 2 { (Value::UNDEFINED, args[1]) } else { (arg(args, 1), arg(args, 2)) };
    if !is_nullish(options) && objects::Gc::<objects::dict::Dict>::exact(options).is_none() {
        let label = text(rt, "options")?;
        validate(rt, "validateObject", &[options, label])?;
    }
    if !is_function(rt, callback) {
        let label = text(rt, "callback")?;
        validate(rt, "validateFunction", &[callback, label])?;
    }
    let signal = optional(rt, options, &SIGNAL)?;
    if !signal.is_undefined() {
        let label = text(rt, "options.signal")?;
        validate(rt, "validateAbortSignal", &[signal, label])?;
    }
    eos(rt, stream, options, callback)
}

/// `options?.[key]`.
fn optional(rt: &mut Rt, options: Value, key: &'static Key) -> PyResult<Value> {
    if is_nullish(options) { Ok(Value::UNDEFINED) } else { prop(rt, options, key) }
}

/// The `['ReadableStream', 'WritableStream', 'Stream']` error of a value that is no stream.
#[cold]
fn not_a_stream(rt: &mut Rt, stream: Value) -> objects::Raised {
    let made = (|| {
        let name = text(rt, "stream")?;
        let kinds = [text(rt, "ReadableStream")?, text(rt, "WritableStream")?, text(rt, "Stream")?];
        let kinds = objects::list::from_slice(rt, &kinds)?;
        stream_error(rt, "errInvalidArgType", &[name, kinds, stream])
    })();
    match made {
        Ok(error) => super::super::throw(rt, error),
        Err(raised) => raised,
    }
}

/// Node's `eos(stream, options, callback)` after validation; returns `cleanup`.
///
/// # Errors
/// `ERR_INVALID_ARG_TYPE` for a value that is no stream; what the listeners' registration
/// throws.
pub(super) fn eos(rt: &mut Rt, stream: Value, options: Value, callback: Value) -> PyResult<Value> {
    if is_readable_stream(rt, stream)? || is_writable_stream(rt, stream)? {
        let options = if is_nullish(options) { super::super::new_object(rt)? } else { options };
        return stream_error(rt, "eosWeb", &[stream, options, callback]);
    }
    if !node_stream(rt, stream)? {
        return Err(not_a_stream(rt, stream));
    }
    let readable_option = optional(rt, options, &READABLE)?;
    let readable = if is_nullish(readable_option) { Value::from_bool(is_readable_node_stream(rt, stream, Value::FALSE)?) } else { readable_option };
    let writable_option = optional(rt, options, &WRITABLE)?;
    let writable = if is_nullish(writable_option) { Value::from_bool(is_writable_node_stream(rt, stream)?) } else { writable_option };
    let w = prop(rt, stream, &WRITABLE_STATE)?;
    let r = prop(rt, stream, &READABLE_STATE)?;
    let emits_close = js_truthy(will_emit_close(rt, stream)?)
        && Value::from_bool(is_readable_node_stream(rt, stream, Value::FALSE)?) == readable
        && Value::from_bool(is_writable_node_stream(rt, stream)?) == writable;
    let writable_finished = js_truthy(is_writable_finished(rt, stream, Value::FALSE)?);
    let readable_finished = js_truthy(is_readable_finished(rt, stream, Value::FALSE)?);
    let closed = js_truthy(is_closed(rt, stream)?);
    let (readable, writable) = (js_truthy(readable), js_truthy(writable));
    let signal = optional(rt, options, &SIGNAL)?;
    let class = Eos::JS.install(vm_of(rt))?;
    let empty = || Slot::new(Value::UNDEFINED);
    let record = class_alloc(
        rt,
        class,
        Eos {
            stream,
            signal,
            readable,
            writable,
            callback: Slot::new(callback),
            disposable: empty(),
            called: Cell::new(false),
            cancelled: Cell::new(false),
            will_emit_close: Cell::new(emits_close),
            writable_finished: Cell::new(writable_finished),
            readable_finished: Cell::new(readable_finished),
            on_legacy_finish: empty(),
            on_finish: empty(),
            on_end: empty(),
            on_error: empty(),
            on_close: empty(),
            on_closed: empty(),
            on_request: empty(),
        },
    )?;
    let handlers = eos_of(&record);
    let owner = This::new(record);
    for (slot, native) in [
        (&handlers.on_legacy_finish, &ON_LEGACY_FINISH),
        (&handlers.on_finish, &ON_FINISH),
        (&handlers.on_end, &ON_END),
        (&handlers.on_error, &ON_ERROR),
        (&handlers.on_close, &ON_CLOSE),
        (&handlers.on_closed, &ON_CLOSED),
        (&handlers.on_request, &ON_REQUEST),
    ] {
        let function = native.bind(rt, record)?;
        slot.set(rt, owner, function);
    }
    let listen = |rt: &mut Rt, target: Value, event: &'static Key, listener: Value| -> PyResult<()> {
        let event = event.get(rt)?;
        call(rt, target, &ON, &[event, listener]).map(drop)
    };
    if is_request(rt, stream)? {
        listen(rt, stream, &COMPLETE, handlers.on_finish.get())?;
        if !emits_close {
            listen(rt, stream, &ABORT, handlers.on_close.get())?;
        }
        if js_truthy(prop(rt, stream, &REQ)?) {
            on_request(rt, record, &[])?;
        } else {
            listen(rt, stream, &REQUEST, handlers.on_request.get())?;
        }
    } else if writable && !js_truthy(w) {
        listen(rt, stream, &END, handlers.on_legacy_finish.get())?;
        listen(rt, stream, &CLOSE, handlers.on_legacy_finish.get())?;
    }
    if !emits_close && prop(rt, stream, &ABORTED)?.is_bool() {
        listen(rt, stream, &ABORTED, handlers.on_close.get())?;
    }
    listen(rt, stream, &END, handlers.on_end.get())?;
    listen(rt, stream, &FINISH, handlers.on_finish.get())?;
    if optional(rt, options, &ERROR_OPTION)? != Value::FALSE {
        listen(rt, stream, &ERROR, handlers.on_error.get())?;
    }
    listen(rt, stream, &CLOSE, handlers.on_close.get())?;
    let errored_before = js_truthy(optional(rt, w, &ERROR_EMITTED)?) || js_truthy(optional(rt, r, &ERROR_EMITTED)?);
    if closed {
        next_tick(rt, handlers.on_close.get(), &[])?;
    } else if errored_before {
        if !emits_close {
            next_tick(rt, handlers.on_closed.get(), &[])?;
        }
    } else if !readable
        && (!emits_close || js_truthy(is_readable(rt, stream)?))
        && (writable_finished || is_writable(rt, stream)? == Value::FALSE)
        && (is_nullish(w) || {
            let pending = prop(rt, w, &PENDINGCB)?;
            pending.is_undefined() || super::super::number_is(pending, 0)
        })
    {
        next_tick(rt, handlers.on_closed.get(), &[])?;
    } else if !writable
        && (!emits_close || js_truthy(is_writable(rt, stream)?))
        && (readable_finished || is_readable(rt, stream)? == Value::FALSE)
    {
        next_tick(rt, handlers.on_closed.get(), &[])?;
    } else if js_truthy(r) && js_truthy(prop(rt, stream, &REQ)?) && js_truthy(prop(rt, stream, &ABORTED)?) {
        next_tick(rt, handlers.on_closed.get(), &[])?;
    }
    let cleanup_fn = CLEANUP.bind(rt, record)?;
    if js_truthy(signal) && !closed {
        let abort = ON_ABORT.bind(rt, record)?;
        if js_truthy(prop(rt, signal, &ABORTED)?) {
            next_tick(rt, abort, &[])?;
        } else {
            let disposable = crate::js_runtime::node::call_export(rt, "node:events", "addAbortListener", &[signal, abort])?;
            handlers.disposable.set(rt, owner, disposable);
        }
    }
    Ok(cleanup_fn)
}

/// `callback.call(stream, ...args)` once, unless `cleanup` ran: the once-wrapped callback.
fn fire(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let eos = eos_of(&record);
    if eos.cancelled.get() || eos.called.replace(true) {
        return Ok(Value::UNDEFINED);
    }
    finish_callback(rt, record, args)
}

/// Disposes the abort listener and calls the callback.
fn finish_callback(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let eos = eos_of(&record);
    let disposable = eos.disposable.get();
    if js_truthy(disposable) {
        let key = symbols::well_known(rt, "dispose");
        super::super::call_method(rt, disposable, key, &[])?;
    }
    call_this(rt, eos.callback.get(), eos.stream, args)
}

/// `onlegacyfinish`.
fn on_legacy_finish(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let stream = eos_of(&record).stream;
    if !js_truthy(prop(rt, stream, &WRITABLE)?) {
        on_finish(rt, record, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `onfinish`.
fn on_finish(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let eos = eos_of(&record);
    eos.writable_finished.set(true);
    if js_truthy(prop(rt, eos.stream, &DESTROYED_KEY)?) {
        eos.will_emit_close.set(false);
    }
    if eos.will_emit_close.get() && (!js_truthy(prop(rt, eos.stream, &READABLE)?) || eos.readable) {
        return Ok(Value::UNDEFINED);
    }
    if !eos.readable || eos.readable_finished.get() {
        fire(rt, record, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `onend`.
fn on_end(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let eos = eos_of(&record);
    eos.readable_finished.set(true);
    if js_truthy(prop(rt, eos.stream, &DESTROYED_KEY)?) {
        eos.will_emit_close.set(false);
    }
    if eos.will_emit_close.get() && (!js_truthy(prop(rt, eos.stream, &WRITABLE)?) || eos.writable) {
        return Ok(Value::UNDEFINED);
    }
    if !eos.writable || eos.writable_finished.get() {
        fire(rt, record, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `onerror(err)`.
fn on_error(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    fire(rt, record, &[arg(args, 0)])
}

/// `isWritableErrored(stream) || isReadableErrored(stream)`, when it is an error.
fn side_error(rt: &mut Rt, stream: Value) -> PyResult<Option<Value>> {
    let mut errored = is_writable_errored(rt, stream)?;
    if !js_truthy(errored) {
        errored = is_readable_errored(rt, stream)?;
    }
    Ok((js_truthy(errored) && !errored.is_bool()).then_some(errored))
}

/// `onclose`.
fn on_close(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let eos = eos_of(&record);
    let stream = eos.stream;
    if let Some(error) = side_error(rt, stream)? {
        return fire(rt, record, &[error]);
    }
    if eos.readable
        && !eos.readable_finished.get()
        && is_readable_node_stream(rt, stream, Value::TRUE)?
        && !js_truthy(is_readable_finished(rt, stream, Value::FALSE)?)
    {
        let error = stream_error(rt, "errPrematureClose", &[])?;
        return fire(rt, record, &[error]);
    }
    if eos.writable && !eos.writable_finished.get() && !js_truthy(is_writable_finished(rt, stream, Value::FALSE)?) {
        let error = stream_error(rt, "errPrematureClose", &[])?;
        return fire(rt, record, &[error]);
    }
    fire(rt, record, &[])
}

/// `onclosed`.
fn on_closed(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let stream = eos_of(&record).stream;
    if let Some(error) = side_error(rt, stream)? {
        return fire(rt, record, &[error]);
    }
    fire(rt, record, &[])
}

/// `onrequest`: `stream.req.on('finish', onfinish)`.
fn on_request(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let eos = eos_of(&record);
    let request = prop(rt, eos.stream, &REQ)?;
    let event = FINISH.get(rt)?;
    call(rt, request, &ON, &[event, eos.on_finish.get()])
}

/// `cleanup()`: removes the listeners; the callback will not run.
fn cleanup(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let eos = eos_of(&record);
    eos.cancelled.set(true);
    let stream = eos.stream;
    let remove = |rt: &mut Rt, target: Value, event: &'static Key, listener: Value| -> PyResult<()> {
        let event = event.get(rt)?;
        call(rt, target, &REMOVE_LISTENER, &[event, listener]).map(drop)
    };
    remove(rt, stream, &ABORTED, eos.on_close.get())?;
    remove(rt, stream, &COMPLETE, eos.on_finish.get())?;
    remove(rt, stream, &ABORT, eos.on_close.get())?;
    remove(rt, stream, &REQUEST, eos.on_request.get())?;
    let request = prop(rt, stream, &REQ)?;
    if js_truthy(request) {
        remove(rt, request, &FINISH, eos.on_finish.get())?;
    }
    remove(rt, stream, &END, eos.on_legacy_finish.get())?;
    remove(rt, stream, &CLOSE, eos.on_legacy_finish.get())?;
    remove(rt, stream, &FINISH, eos.on_finish.get())?;
    remove(rt, stream, &END, eos.on_end.get())?;
    remove(rt, stream, &ERROR, eos.on_error.get())?;
    remove(rt, stream, &CLOSE, eos.on_close.get())?;
    Ok(Value::UNDEFINED)
}

/// `abort`: cleans up and calls back with an `AbortError`.
fn on_abort(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let eos = eos_of(&record);
    let cancelled = eos.cancelled.get();
    cleanup(rt, record, &[])?;
    if cancelled || eos.called.replace(true) {
        return Ok(Value::UNDEFINED);
    }
    let error = stream_error(rt, "abortError", &[eos.signal])?;
    finish_callback(rt, record, &[error])
}

/// `typeof signal === 'object' && 'aborted' in signal`.
fn is_signal(rt: &mut Rt, signal: Value) -> PyResult<bool> {
    if !signal.is_heap() || signal.is_str() || is_function(rt, signal) {
        return Ok(false);
    }
    let key = ABORTED.get(rt)?;
    has_property(rt, signal, key)
}

/// `addAbortSignal(signal, stream)`: destroys `stream` when `signal` aborts.
#[native(js = "addAbortSignal")]
pub(super) fn add_abort_signal(rt: &mut Rt, signal: Value, stream: Value) -> PyResult<Value> {
    if !is_signal(rt, signal)? {
        let name = text(rt, "signal")?;
        let kind = text(rt, "AbortSignal")?;
        return Err(throw_stream_error(rt, "errInvalidArgType", &[name, kind, signal]));
    }
    if !node_stream(rt, stream)? && !is_web_stream(rt, stream)? {
        return Err(not_a_stream(rt, stream));
    }
    add_abort_signal_no_validate(rt, signal, stream)
}

/// The constructors' `addAbortSignal(options.signal, this)`.
///
/// # Errors
/// `ERR_INVALID_ARG_TYPE` for a value that is no signal.
pub(super) fn add_abort_signal_checked(rt: &mut Rt, signal: Value, stream: Value) -> PyResult<()> {
    add_abort_signal(rt, signal, stream).map(drop)
}

/// `addAbortSignalNoValidate(signal, stream)`.
#[native(js = "addAbortSignalNoValidate")]
pub(super) fn add_abort_signal_no_validate(rt: &mut Rt, signal: Value, stream: Value) -> PyResult<Value> {
    if !is_signal(rt, signal)? {
        return Ok(stream);
    }
    let is_node = node_stream(rt, stream)?;
    let bound = objects::tuple::from_slice(rt, &[stream, signal, Value::from_bool(is_node)])?;
    let on_abort = SIGNAL_ABORT.bind(rt, bound)?;
    if js_truthy(prop(rt, signal, &ABORTED)?) {
        signal_abort(rt, bound, &[])?;
    } else {
        let disposable = crate::js_runtime::node::call_export(rt, "node:events", "addAbortListener", &[signal, on_abort])?;
        let key = symbols::well_known(rt, "dispose");
        let dispose = super::super::get(rt, disposable, key)?;
        eos(rt, stream, Value::UNDEFINED, dispose)?;
    }
    Ok(stream)
}

static SIGNAL_ABORT: Native = Native::new("onAbort", signal_abort);

/// `onAbort`: destroys the stream (errors a web stream's controller) with an `AbortError`.
fn signal_abort(rt: &mut Rt, bound: Value, _: &[Value]) -> PyResult<Value> {
    let bound = objects::Gc::<objects::tuple::Tuple>::exact(bound).expect("bound to (stream, signal, isNode)");
    let item = |index| objects::tuple::item_at(bound, index).unwrap_or(Value::UNDEFINED);
    let (stream, signal, is_node) = (item(0), item(1), item(2));
    let error = stream_error(rt, "abortError", &[signal])?;
    if is_node == Value::TRUE {
        call(rt, stream, &DESTROY, &[error])?;
    } else {
        call(rt, stream, &CONTROLLER_ERROR, &[error])?;
    }
    Ok(Value::UNDEFINED)
}

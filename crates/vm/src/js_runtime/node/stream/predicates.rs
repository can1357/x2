//! The stream predicates, ported from Node v26's `lib/internal/streams/utils.js`.
//!
//! They duck-type through properties, as Node's do, so they answer for Node streams, legacy
//! streams, HTTP messages and WHATWG streams alike: `null` when the question does not apply.

use abi::Value;
use objects::{PyResult, Rt};

use super::super::{Key, is_nullish, str_is};
use super::{DESTROYED_KEY, ERRORED_KEY, K_IS_DESTROYED, ON, PIPE, READABLE, READABLE_STATE, WRITABLE, WRITABLE_STATE, has_method, is_function, prop};
use crate::js_runtime::ops_helpers::{js_truthy, js_typeof};
use crate::binding::native;
use crate::js_runtime::symbols;

static K_IS_ERRORED: Key = Key::registered("nodejs.stream.errored");
static K_IS_READABLE: Key = Key::registered("nodejs.stream.readable");
static K_IS_WRITABLE: Key = Key::registered("nodejs.stream.writable");
static K_IS_DISTURBED: Key = Key::registered("nodejs.stream.disturbed");
static PAUSE: Key = Key::name("pause");
static RESUME: Key = Key::name("resume");
static WRITE: Key = Key::name("write");
static PIPE_THROUGH: Key = Key::name("pipeThrough");
static GET_READER: Key = Key::name("getReader");
static CANCEL: Key = Key::name("cancel");
static GET_WRITER: Key = Key::name("getWriter");
static ABORT: Key = Key::name("abort");
static WRITABLE_ENDED: Key = Key::name("writableEnded");
static WRITABLE_FINISHED: Key = Key::name("writableFinished");
static READABLE_ENDED: Key = Key::name("readableEnded");
static ENDED: Key = Key::name("ended");
static FINISHED: Key = Key::name("finished");
static END_EMITTED: Key = Key::name("endEmitted");
static LENGTH: Key = Key::name("length");
static WRITABLE_ERRORED: Key = Key::name("writableErrored");
static READABLE_ERRORED: Key = Key::name("readableErrored");
static CLOSED: Key = Key::name("closed");
static UNDERSCORE_CLOSED: Key = Key::name("_closed");
static DEFAULT_KEEP_ALIVE: Key = Key::name("_defaultKeepAlive");
static REMOVED_CONNECTION: Key = Key::name("_removedConnection");
static REMOVED_CONT_LEN: Key = Key::name("_removedContLen");
static SENT_100: Key = Key::name("_sent100");
static CONSUMING: Key = Key::name("_consuming");
static DUMPED: Key = Key::name("_dumped");
static REQ: Key = Key::name("req");
static UPGRADE_OR_CONNECT: Key = Key::name("upgradeOrConnect");
static AUTO_DESTROY: Key = Key::name("autoDestroy");
static EMIT_CLOSE: Key = Key::name("emitClose");
static READABLE_DID_READ: Key = Key::name("readableDidRead");
static READABLE_ABORTED: Key = Key::name("readableAborted");
static ERROR_EMITTED: Key = Key::name("errorEmitted");
static SET_HEADER: Key = Key::name("setHeader");

/// `obj?.[key]`.
fn optional(rt: &mut Rt, obj: Value, key: &'static Key) -> PyResult<Value> {
    if is_nullish(obj) { Ok(Value::UNDEFINED) } else { prop(rt, obj, key) }
}

/// `typeof value === 'object'` (`null` included).
fn is_object(rt: &mut Rt, value: Value) -> PyResult<bool> {
    let kind = js_typeof(rt, value)?;
    Ok(str_is(kind, "object"))
}

/// The answer `null`.
const NULL: Value = Value::NONE;

/// `isReadableNodeStream(obj, strict)`.
#[native(js = "isReadableNodeStream")]
pub(super) fn is_readable_node_stream(rt: &mut Rt, obj: Value, strict: Value) -> PyResult<bool> {
    if !js_truthy(obj) || !has_method(rt, obj, &PIPE)? || !has_method(rt, obj, &ON)? {
        return Ok(false);
    }
    if js_truthy(strict) && (!has_method(rt, obj, &PAUSE)? || !has_method(rt, obj, &RESUME)?) {
        return Ok(false);
    }
    if js_truthy(prop(rt, obj, &WRITABLE_STATE)?) {
        let r = prop(rt, obj, &READABLE_STATE)?;
        if optional(rt, r, &READABLE)? == Value::FALSE || !js_truthy(r) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `isWritableNodeStream(obj)`.
#[native(js = "isWritableNodeStream")]
pub(super) fn is_writable_node_stream(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    if !js_truthy(obj) || !has_method(rt, obj, &WRITE)? || !has_method(rt, obj, &ON)? {
        return Ok(false);
    }
    if js_truthy(prop(rt, obj, &READABLE_STATE)?) {
        let w = prop(rt, obj, &WRITABLE_STATE)?;
        return Ok(optional(rt, w, &WRITABLE)? != Value::FALSE);
    }
    Ok(true)
}

/// `isDuplexNodeStream(obj)`.
#[native(js = "isDuplexNodeStream")]
pub(super) fn is_duplex_node_stream(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    Ok(js_truthy(obj)
        && has_method(rt, obj, &PIPE)?
        && js_truthy(prop(rt, obj, &READABLE_STATE)?)
        && has_method(rt, obj, &ON)?
        && has_method(rt, obj, &WRITE)?)
}

/// `isNodeStream(obj)`: a truthy value (a state) for a Node stream.
#[native(js = "isNodeStream")]
pub(super) fn is_node_stream(rt: &mut Rt, obj: Value) -> PyResult<Value> {
    if !js_truthy(obj) {
        return Ok(obj);
    }
    let r = prop(rt, obj, &READABLE_STATE)?;
    if js_truthy(r) {
        return Ok(r);
    }
    let w = prop(rt, obj, &WRITABLE_STATE)?;
    if js_truthy(w) {
        return Ok(w);
    }
    let on = has_method(rt, obj, &ON)?;
    Ok(Value::from_bool(on && (has_method(rt, obj, &WRITE)? || has_method(rt, obj, &PIPE)?)))
}

/// Whether `obj` is a Node stream.
pub(super) fn node_stream(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    is_node_stream(rt, obj).map(js_truthy)
}

/// `isReadableStream(obj)`: a WHATWG `ReadableStream`.
#[native(js = "isReadableStream")]
pub(super) fn is_readable_stream(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    Ok(js_truthy(obj)
        && !node_stream(rt, obj)?
        && has_method(rt, obj, &PIPE_THROUGH)?
        && has_method(rt, obj, &GET_READER)?
        && has_method(rt, obj, &CANCEL)?)
}

/// `isWritableStream(obj)`: a WHATWG `WritableStream`.
#[native(js = "isWritableStream")]
pub(super) fn is_writable_stream(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    Ok(js_truthy(obj) && !node_stream(rt, obj)? && has_method(rt, obj, &GET_WRITER)? && has_method(rt, obj, &ABORT)?)
}

/// `isTransformStream(obj)`: a WHATWG `TransformStream`.
#[native(js = "isTransformStream")]
pub(super) fn is_transform_stream(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    if !js_truthy(obj) || node_stream(rt, obj)? {
        return Ok(false);
    }
    let readable = prop(rt, obj, &READABLE)?;
    let writable = prop(rt, obj, &WRITABLE)?;
    Ok(is_object(rt, readable)? && is_object(rt, writable)?)
}

/// `isWebStream(obj)`.
#[native(js = "isWebStream")]
pub(super) fn is_web_stream(rt: &mut Rt, obj: Value) -> PyResult<bool> {
    Ok(is_readable_stream(rt, obj)? || is_writable_stream(rt, obj)? || is_transform_stream(rt, obj)?)
}

/// `isIterable(obj, isAsync)`.
#[native(js = "isIterable")]
pub(super) fn is_iterable(rt: &mut Rt, obj: Value, is_async: Value) -> PyResult<bool> {
    if is_nullish(obj) {
        return Ok(false);
    }
    let check = |rt: &mut Rt, name: &str| -> PyResult<bool> {
        let key = symbols::well_known(rt, name);
        let method = super::super::get(rt, obj, key)?;
        Ok(is_function(rt, method))
    };
    if is_async == Value::TRUE {
        return check(rt, "asyncIterator");
    }
    if is_async == Value::FALSE {
        return check(rt, "iterator");
    }
    Ok(check(rt, "asyncIterator")? || check(rt, "iterator")?)
}

/// `isDestroyed(stream)`.
#[native(js = "isDestroyed")]
pub(super) fn is_destroyed(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    if !node_stream(rt, stream)? {
        return Ok(NULL);
    }
    let w = prop(rt, stream, &WRITABLE_STATE)?;
    let state = if js_truthy(w) { w } else { prop(rt, stream, &READABLE_STATE)? };
    let destroyed = js_truthy(prop(rt, stream, &DESTROYED_KEY)?)
        || js_truthy(prop(rt, stream, &K_IS_DESTROYED)?)
        || js_truthy(optional(rt, state, &DESTROYED_KEY)?);
    Ok(Value::from_bool(destroyed))
}

/// `isWritableEnded(stream)`.
#[native(js = "isWritableEnded")]
pub(super) fn is_writable_ended(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    if !is_writable_node_stream(rt, stream)? {
        return Ok(NULL);
    }
    if prop(rt, stream, &WRITABLE_ENDED)? == Value::TRUE {
        return Ok(Value::TRUE);
    }
    let w = prop(rt, stream, &WRITABLE_STATE)?;
    if js_truthy(optional(rt, w, &ERRORED_KEY)?) {
        return Ok(Value::FALSE);
    }
    let ended = optional(rt, w, &ENDED)?;
    Ok(if ended.is_bool() { ended } else { NULL })
}

/// `isWritableFinished(stream, strict)`.
#[native(js = "isWritableFinished")]
pub(super) fn is_writable_finished(rt: &mut Rt, stream: Value, strict: Value) -> PyResult<Value> {
    if !is_writable_node_stream(rt, stream)? {
        return Ok(NULL);
    }
    if prop(rt, stream, &WRITABLE_FINISHED)? == Value::TRUE {
        return Ok(Value::TRUE);
    }
    let w = prop(rt, stream, &WRITABLE_STATE)?;
    if js_truthy(optional(rt, w, &ERRORED_KEY)?) {
        return Ok(Value::FALSE);
    }
    let finished = optional(rt, w, &FINISHED)?;
    if !finished.is_bool() {
        return Ok(NULL);
    }
    let done = js_truthy(finished)
        || (strict == Value::FALSE
            && prop(rt, w, &ENDED)? == Value::TRUE
            && super::super::number_is(prop(rt, w, &LENGTH)?, 0));
    Ok(Value::from_bool(done))
}

/// `isReadableEnded(stream)`.
#[native(js = "isReadableEnded")]
pub(super) fn is_readable_ended(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    if !is_readable_node_stream(rt, stream, Value::FALSE)? {
        return Ok(NULL);
    }
    if prop(rt, stream, &READABLE_ENDED)? == Value::TRUE {
        return Ok(Value::TRUE);
    }
    let r = prop(rt, stream, &READABLE_STATE)?;
    if !js_truthy(r) || js_truthy(prop(rt, r, &ERRORED_KEY)?) {
        return Ok(Value::FALSE);
    }
    let ended = prop(rt, r, &ENDED)?;
    Ok(if ended.is_bool() { ended } else { NULL })
}

/// `isReadableFinished(stream, strict)`.
#[native(js = "isReadableFinished")]
pub(super) fn is_readable_finished(rt: &mut Rt, stream: Value, strict: Value) -> PyResult<Value> {
    if !is_readable_node_stream(rt, stream, Value::FALSE)? {
        return Ok(NULL);
    }
    let r = prop(rt, stream, &READABLE_STATE)?;
    if js_truthy(optional(rt, r, &ERRORED_KEY)?) {
        return Ok(Value::FALSE);
    }
    let end_emitted = optional(rt, r, &END_EMITTED)?;
    if !end_emitted.is_bool() {
        return Ok(NULL);
    }
    let done = js_truthy(end_emitted)
        || (strict == Value::FALSE
            && prop(rt, r, &ENDED)? == Value::TRUE
            && super::super::number_is(prop(rt, r, &LENGTH)?, 0));
    Ok(Value::from_bool(done))
}

/// `isReadable(stream)`.
#[native(js = "isReadable")]
pub(super) fn is_readable(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    if js_truthy(stream) {
        let marked = prop(rt, stream, &K_IS_READABLE)?;
        if !is_nullish(marked) {
            return Ok(marked);
        }
    }
    let readable = optional(rt, stream, &READABLE)?;
    if !readable.is_bool() {
        return Ok(NULL);
    }
    if js_truthy(is_destroyed(rt, stream)?) {
        return Ok(Value::FALSE);
    }
    let answer = is_readable_node_stream(rt, stream, Value::FALSE)?
        && js_truthy(prop(rt, stream, &READABLE)?)
        && !js_truthy(is_readable_finished(rt, stream, Value::UNDEFINED)?);
    Ok(Value::from_bool(answer))
}

/// `isWritable(stream)`.
#[native(js = "isWritable")]
pub(super) fn is_writable(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    if js_truthy(stream) {
        let marked = prop(rt, stream, &K_IS_WRITABLE)?;
        if !is_nullish(marked) {
            return Ok(marked);
        }
    }
    let writable = optional(rt, stream, &WRITABLE)?;
    if !writable.is_bool() {
        return Ok(NULL);
    }
    if js_truthy(is_destroyed(rt, stream)?) {
        return Ok(Value::FALSE);
    }
    let answer = is_writable_node_stream(rt, stream)?
        && js_truthy(prop(rt, stream, &WRITABLE)?)
        && !js_truthy(is_writable_ended(rt, stream)?);
    Ok(Value::from_bool(answer))
}

/// `isFinished(stream, opts)`.
#[native(js = "isFinished")]
pub(super) fn is_finished(rt: &mut Rt, stream: Value, options: Value) -> PyResult<Value> {
    if !node_stream(rt, stream)? {
        return Ok(NULL);
    }
    if js_truthy(is_destroyed(rt, stream)?) {
        return Ok(Value::TRUE);
    }
    if optional(rt, options, &READABLE)? != Value::FALSE && js_truthy(is_readable(rt, stream)?) {
        return Ok(Value::FALSE);
    }
    if optional(rt, options, &WRITABLE)? != Value::FALSE && js_truthy(is_writable(rt, stream)?) {
        return Ok(Value::FALSE);
    }
    Ok(Value::TRUE)
}

/// `isWritableErrored(stream)`.
#[native(js = "isWritableErrored")]
pub(super) fn is_writable_errored(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    side_errored(rt, stream, &WRITABLE_ERRORED, &WRITABLE_STATE)
}

/// `isReadableErrored(stream)`.
#[native(js = "isReadableErrored")]
pub(super) fn is_readable_errored(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    side_errored(rt, stream, &READABLE_ERRORED, &READABLE_STATE)
}

/// `stream[errored] || stream[state]?.errored ?? null` for a Node stream.
fn side_errored(rt: &mut Rt, stream: Value, errored: &'static Key, state: &'static Key) -> PyResult<Value> {
    if !node_stream(rt, stream)? {
        return Ok(NULL);
    }
    let own = prop(rt, stream, errored)?;
    if js_truthy(own) {
        return Ok(own);
    }
    let state = prop(rt, stream, state)?;
    let error = optional(rt, state, &ERRORED_KEY)?;
    Ok(if is_nullish(error) { NULL } else { error })
}

/// `isClosed(stream)`.
#[native(js = "isClosed")]
pub(super) fn is_closed(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    if !node_stream(rt, stream)? {
        return Ok(NULL);
    }
    let closed = prop(rt, stream, &CLOSED)?;
    if closed.is_bool() {
        return Ok(closed);
    }
    let w = prop(rt, stream, &WRITABLE_STATE)?;
    let r = prop(rt, stream, &READABLE_STATE)?;
    let w_closed = optional(rt, w, &CLOSED)?;
    let r_closed = optional(rt, r, &CLOSED)?;
    if w_closed.is_bool() || r_closed.is_bool() {
        return Ok(if js_truthy(w_closed) { w_closed } else { r_closed });
    }
    let closed = prop(rt, stream, &UNDERSCORE_CLOSED)?;
    if closed.is_bool() && is_outgoing_message(rt, stream)? {
        return Ok(closed);
    }
    Ok(NULL)
}

/// `isOutgoingMessage(stream)`.
#[native(js = "isOutgoingMessage")]
pub(super) fn is_outgoing_message(rt: &mut Rt, stream: Value) -> PyResult<bool> {
    for key in [&UNDERSCORE_CLOSED, &DEFAULT_KEEP_ALIVE, &REMOVED_CONNECTION, &REMOVED_CONT_LEN] {
        if !prop(rt, stream, key)?.is_bool() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `isServerResponse(stream)`.
#[native(js = "isServerResponse")]
pub(super) fn is_server_response(rt: &mut Rt, stream: Value) -> PyResult<bool> {
    Ok(prop(rt, stream, &SENT_100)?.is_bool() && is_outgoing_message(rt, stream)?)
}

/// `isServerRequest(stream)`.
#[native(js = "isServerRequest")]
pub(super) fn is_server_request(rt: &mut Rt, stream: Value) -> PyResult<bool> {
    if !prop(rt, stream, &CONSUMING)?.is_bool() || !prop(rt, stream, &DUMPED)?.is_bool() {
        return Ok(false);
    }
    let request = prop(rt, stream, &REQ)?;
    Ok(optional(rt, request, &UPGRADE_OR_CONNECT)?.is_undefined())
}

/// `isRequest(stream)` of `destroy.js` and `end-of-stream.js`: an HTTP `ClientRequest`.
///
/// # Errors
/// What the property reads throw.
pub(super) fn is_request(rt: &mut Rt, stream: Value) -> PyResult<bool> {
    Ok(js_truthy(optional(rt, stream, &SET_HEADER)?) && has_method(rt, stream, &ABORT)?)
}

/// `willEmitClose(stream)`.
#[native(js = "willEmitClose")]
pub(super) fn will_emit_close(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    if !node_stream(rt, stream)? {
        return Ok(NULL);
    }
    let w = prop(rt, stream, &WRITABLE_STATE)?;
    let state = if js_truthy(w) { w } else { prop(rt, stream, &READABLE_STATE)? };
    if !js_truthy(state) {
        return is_server_response(rt, stream).map(Value::from_bool);
    }
    let answer = js_truthy(prop(rt, state, &AUTO_DESTROY)?)
        && js_truthy(prop(rt, state, &EMIT_CLOSE)?)
        && prop(rt, state, &CLOSED)? == Value::FALSE;
    Ok(Value::from_bool(answer))
}

/// `isDisturbed(stream)`.
#[native(js = "isDisturbed")]
pub(super) fn is_disturbed(rt: &mut Rt, stream: Value) -> PyResult<bool> {
    if !js_truthy(stream) {
        return Ok(false);
    }
    let marked = prop(rt, stream, &K_IS_DISTURBED)?;
    if !is_nullish(marked) {
        return Ok(js_truthy(marked));
    }
    Ok(js_truthy(prop(rt, stream, &READABLE_DID_READ)?) || js_truthy(prop(rt, stream, &READABLE_ABORTED)?))
}

/// `isErrored(stream)`.
#[native(js = "isErrored")]
pub(super) fn is_errored(rt: &mut Rt, stream: Value) -> PyResult<bool> {
    if !js_truthy(stream) {
        return Ok(false);
    }
    for key in [&K_IS_ERRORED, &READABLE_ERRORED, &WRITABLE_ERRORED] {
        let value = prop(rt, stream, key)?;
        if !is_nullish(value) {
            return Ok(js_truthy(value));
        }
    }
    let r = prop(rt, stream, &READABLE_STATE)?;
    let w = prop(rt, stream, &WRITABLE_STATE)?;
    for (state, key) in [(r, &ERROR_EMITTED), (w, &ERROR_EMITTED), (r, &ERRORED_KEY), (w, &ERRORED_KEY)] {
        let value = optional(rt, state, key)?;
        if !is_nullish(value) {
            return Ok(js_truthy(value));
        }
    }
    Ok(false)
}

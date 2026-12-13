//! `OutgoingMessage`, ported from Node v26's `lib/_http_outgoing.js`: header storage and
//! validation, the head (`_storeHeader`), body framing and buffering until a socket is
//! assigned. `ServerResponse` and `ClientRequest` extend it.

use abi::Value;
use objects::{Gc, PyResult, Rt, string::{self, Str}};

use super::{
    CLOSED, CORK, Closure, DESTROY, DESTROYED, FINISHED, HTTP_MESSAGE, Key, LENGTH, NEED_DRAIN, OUT_HEADERS, UNCORK,
    UNIQUE_HEADERS, WRITABLE, WRITABLE_STATE, WRITE, bound, boolean, check_header_name, check_header_value,
    eq_ignore_case, get, invoke, len, lower, number_of, prop, push_latin1, push_value, put, set, small, throw_http,
    truthy,
};
use crate::binding::{This, native};
use crate::js_runtime::{call_this, is_callable, js_truthy, new_str, vm_of};
use crate::state::VmThread;

static OUTPUT_DATA: Key = Key::name("outputData");
static OUTPUT_SIZE: Key = Key::name("outputSize");
static LAST: Key = Key::name("_last");
static CHUNKED_ENCODING: Key = Key::name("chunkedEncoding");
static SHOULD_KEEP_ALIVE: Key = Key::name("shouldKeepAlive");
static MAX_REQUESTS_REACHED: Key = Key::name("maxRequestsOnConnectionReached");
static DEFAULT_KEEP_ALIVE: Key = Key::name("_defaultKeepAlive");
static CHUNKED_BY_DEFAULT: Key = Key::name("useChunkedEncodingByDefault");
static SEND_DATE: Key = Key::name("sendDate");
static REMOVED_CONNECTION: Key = Key::name("_removedConnection");
static REMOVED_CONT_LEN: Key = Key::name("_removedContLen");
static REMOVED_TE: Key = Key::name("_removedTE");
static STRICT_CONTENT_LENGTH: Key = Key::name("strictContentLength");
static BYTES_WRITTEN: Key = Key::symbol("kBytesWritten");
static CONTENT_LENGTH: Key = Key::name("_contentLength");
static HAS_BODY: Key = Key::name("_hasBody");
static TRAILER: Key = Key::name("_trailer");
static HEADER_SENT: Key = Key::name("_headerSent");
static CORKED: Key = Key::symbol("corked");
static CHUNKED_BUFFER: Key = Key::symbol("kChunkedBuffer");
static CHUNKED_LENGTH: Key = Key::symbol("kChunkedLength");
static SOCKET_KEY: Key = Key::symbol("kSocket");
static HEADER: Key = Key::name("_header");
static KEEP_ALIVE_TIMEOUT: Key = Key::name("_keepAliveTimeout");
static MAX_REQUESTS_PER_SOCKET: Key = Key::name("_maxRequestsPerSocket");
static ON_PENDING_DATA: Key = Key::name("_onPendingData");
static ERRORED: Key = Key::symbol("errored");
pub(super) static HIGH_WATER_MARK_KEY: Key = Key::symbol("kHighWaterMark");
static REJECT_NON_STANDARD: Key = Key::symbol("kRejectNonStandardBodyWrites");
static HIGH_WATER_MARK: Key = Key::name("highWaterMark");
static REJECT_OPTION: Key = Key::name("rejectNonStandardBodyWrites");
static WRITABLE_LENGTH: Key = Key::name("writableLength");
static WRITABLE_HWM: Key = Key::name("writableHighWaterMark");
static WRITABLE_CORKED: Key = Key::name("writableCorked");
static STATUS_CODE: Key = Key::name("statusCode");
static AGENT: Key = Key::name("agent");
static IMPLICIT_HEADER: Key = Key::name("_implicitHeader");
static SEND: Key = Key::name("_send");
static WRITE_RAW: Key = Key::name("_writeRaw");
static FLUSH_OUTPUT: Key = Key::name("_flushOutput");
static FINISH_METHOD: Key = Key::name("_finish");
static SET_HEADER: Key = Key::name("setHeader");
static HAS_HEADER: Key = Key::name("hasHeader");
static DATA_FIELD: Key = Key::name("data");
static ENCODING: Key = Key::name("encoding");
static CALLBACK: Key = Key::name("callback");
static PREFINISH: Key = Key::name("prefinish");
static SOCKET_EVENT: Key = Key::name("socket");
static WRITABLE_FINISHED: Key = Key::name("writableFinished");
static HAS: Key = Key::name("has");
static JOIN: Key = Key::name("join");

/// `stream.Stream`, whatever implements it.
fn stream_base(vm: &mut VmThread) -> PyResult<Value> {
    super::super::export_of(vm, "node:stream", "Stream")
}

/// Node's `OutgoingMessage`.
pub(crate) struct OutgoingMessage;

#[native(js, open, module = "http", base = stream_base, fields = [
    "outputData", "outputSize", "writable", "destroyed", "_last", "chunkedEncoding", "shouldKeepAlive",
    "maxRequestsOnConnectionReached", "_defaultKeepAlive", "useChunkedEncodingByDefault", "sendDate",
    "_removedConnection", "_removedContLen", "_removedTE", "strictContentLength", "_contentLength", "_hasBody",
    "_trailer", "finished", "_headerSent", "_closed", "_header", "_keepAliveTimeout", "_onPendingData",
    "[kBytesWritten]", "[kNeedDrain]", "[corked]", "[kChunkedBuffer]", "[kChunkedLength]", "[kSocket]",
    "[kOutHeaders]", "[errored]", "[kHighWaterMark]", "[kRejectNonStandardBodyWrites]", "[kUniqueHeaders]",
])]
impl OutgoingMessage {
    /// `new OutgoingMessage(options)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<()> {
        init(rt, this.value(), options)
    }

    /// `message.errored`.
    #[getter]
    fn errored(this: This, rt: &mut Rt) -> PyResult<Value> {
        prop(rt, this.value(), &ERRORED)
    }

    /// `message.closed`.
    #[getter]
    fn closed(this: This, rt: &mut Rt) -> PyResult<Value> {
        prop(rt, this.value(), &CLOSED)
    }

    /// `message.writableFinished`: ended, and all of it handed to the socket and flushed.
    #[getter]
    fn writable_finished(this: This, rt: &mut Rt) -> PyResult<bool> {
        let this = this.value();
        if !truthy(rt, this, &FINISHED)? {
            return Ok(false);
        }
        let size = prop(rt, this, &OUTPUT_SIZE)?;
        if number_of(rt, size)? != 0.0 {
            return Ok(false);
        }
        let socket = prop(rt, this, &SOCKET_KEY)?;
        if !js_truthy(socket) {
            return Ok(true);
        }
        let length = prop(rt, socket, &WRITABLE_LENGTH)?;
        Ok(number_of(rt, length)? == 0.0)
    }

    /// `message.writableObjectMode`.
    #[getter]
    fn writable_object_mode(_this: This) -> bool {
        false
    }

    /// `message.writableLength`.
    #[getter]
    fn writable_length(this: This, rt: &mut Rt) -> PyResult<Value> {
        writable_length(rt, this.value()).map(crate::js_runtime::number_value)
    }

    /// `message.writableHighWaterMark`.
    #[getter]
    fn writable_high_water_mark(this: This, rt: &mut Rt) -> PyResult<Value> {
        let socket = prop(rt, this.value(), &SOCKET_KEY)?;
        if js_truthy(socket) {
            return prop(rt, socket, &WRITABLE_HWM);
        }
        prop(rt, this.value(), &HIGH_WATER_MARK_KEY)
    }

    /// `message.writableCorked`.
    #[getter]
    fn writable_corked(this: This, rt: &mut Rt) -> PyResult<Value> {
        prop(rt, this.value(), &CORKED)
    }

    /// `message.connection`.
    #[getter]
    fn connection(this: This, rt: &mut Rt) -> PyResult<Value> {
        prop(rt, this.value(), &SOCKET_KEY)
    }

    #[setter]
    fn set_connection(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        put(rt, this.value(), &super::SOCKET, value)
    }

    /// `message.socket`.
    #[getter]
    fn socket(this: This, rt: &mut Rt) -> PyResult<Value> {
        prop(rt, this.value(), &SOCKET_KEY)
    }

    #[setter]
    fn set_socket(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        set_socket(rt, this.value(), value)
    }

    /// `message._renderHeaders()`: the headers by their raw names.
    #[native(js = "_renderHeaders")]
    fn render_headers(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        if truthy(rt, this, &HEADER)? {
            let action = new_str(rt, "render")?;
            return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
        }
        let map = prop(rt, this, &OUT_HEADERS)?;
        let headers = super::super::new_object(rt)?;
        if !map.is_none() {
            for_entries(rt, map, |rt, _, name, value| set(rt, headers, name, value))?;
        }
        Ok(headers)
    }

    /// `message.cork()`.
    fn cork(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let corked = prop(rt, this, &CORKED)?;
        let corked = super::super::add_number(rt, corked, 1)?;
        put(rt, this, &CORKED, corked)?;
        let socket = prop(rt, this, &SOCKET_KEY)?;
        if js_truthy(socket) {
            invoke(rt, socket, &CORK, &[])?;
        }
        Ok(())
    }

    /// `message.uncork()`: sends the chunks buffered while corked as one chunk.
    fn uncork(this: This, rt: &mut Rt) -> PyResult<()> {
        uncork(rt, this.value())
    }

    /// `message.setTimeout(msecs, callback)`.
    fn set_timeout(this: This, rt: &mut Rt, msecs: Value, callback: Value) -> PyResult<This> {
        let me = this.value();
        if js_truthy(callback) {
            super::listen(rt, me, &super::ON, &super::TIMEOUT, callback)?;
        }
        let socket = prop(rt, me, &SOCKET_KEY)?;
        if js_truthy(socket) {
            invoke(rt, socket, &super::SET_TIMEOUT, &[msecs])?;
        } else {
            let listener = bound(rt, Closure::SocketSetTimeout, Value::UNDEFINED, msecs, Value::UNDEFINED)?;
            super::listen(rt, me, &super::ONCE, &SOCKET_EVENT, listener)?;
        }
        Ok(this)
    }

    /// `message.destroy(error)`.
    fn destroy(this: This, rt: &mut Rt, error: Value) -> PyResult<This> {
        let me = this.value();
        if truthy(rt, me, &DESTROYED)? {
            return Ok(this);
        }
        put(rt, me, &DESTROYED, Value::TRUE)?;
        put(rt, me, &ERRORED, error)?;
        let socket = prop(rt, me, &SOCKET_KEY)?;
        if js_truthy(socket) {
            invoke(rt, socket, &DESTROY, &[error])?;
        } else {
            let tick = EMIT_DESTROY.get(rt)?;
            super::super::next_tick(rt, tick, &[me])?;
        }
        Ok(this)
    }

    /// `message._send(data, encoding, callback, byteLength)`: the head goes with the first
    /// body bytes.
    #[native(js = "_send")]
    fn send(this: This, rt: &mut Rt, data: Value, encoding: Value, callback: Value, length: Value) -> PyResult<bool> {
        send(rt, this.value(), data, encoding, callback, length)
    }

    /// `message._writeRaw(data, encoding, callback, size)`.
    #[native(js = "_writeRaw")]
    fn write_raw(this: This, rt: &mut Rt, data: Value, encoding: Value, callback: Value, size: Value) -> PyResult<bool> {
        write_raw(rt, this.value(), data, encoding, callback, size)
    }

    /// `message._storeHeader(firstLine, headers)`: renders the head.
    #[native(js = "_storeHeader")]
    fn store_header(this: This, rt: &mut Rt, first_line: Value, headers: Value) -> PyResult<()> {
        store_header(rt, this.value(), first_line, headers)
    }

    /// `message.setHeader(name, value)`.
    fn set_header(this: This, rt: &mut Rt, name: Value, value: Value) -> PyResult<This> {
        set_header(rt, this.value(), name, value)?;
        Ok(this)
    }

    /// `message.setHeaders(headers)` from a `Headers` or a `Map`.
    fn set_headers(this: This, rt: &mut Rt, headers: Value) -> PyResult<This> {
        let me = this.value();
        if truthy(rt, me, &HEADER)? {
            let action = new_str(rt, "set")?;
            return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
        }
        super::helper(rt, "setHeaders", &[me, headers])?;
        Ok(this)
    }

    /// `message.appendHeader(name, value)`.
    fn append_header(this: This, rt: &mut Rt, name: Value, value: Value) -> PyResult<This> {
        append_header(rt, this.value(), name, value)?;
        Ok(this)
    }

    /// `message.getHeader(name)`.
    fn get_header(this: This, rt: &mut Rt, name: Value) -> PyResult<Value> {
        get_header(rt, this.value(), name)
    }

    /// `message.getHeaderNames()`: the lowercase names.
    fn get_header_names(this: This, rt: &mut Rt) -> PyResult<Value> {
        let map = prop(rt, this.value(), &OUT_HEADERS)?;
        if map.is_none() {
            return super::new_array(rt);
        }
        crate::js_runtime::own_keys(rt, map).map(|keys| keys.value(rt))
    }

    /// `message.getRawHeaderNames()`: the names as set.
    fn get_raw_header_names(this: This, rt: &mut Rt) -> PyResult<Value> {
        let map = prop(rt, this.value(), &OUT_HEADERS)?;
        let names = super::new_array(rt)?;
        if !map.is_none() {
            for_entries(rt, map, |rt, _, name, _| super::push(rt, names, name))?;
        }
        Ok(names)
    }

    /// `message.getHeaders()`: a null-prototype copy by lowercase name.
    fn get_headers(this: This, rt: &mut Rt) -> PyResult<Value> {
        let map = prop(rt, this.value(), &OUT_HEADERS)?;
        let headers = super::super::new_null_object(rt)?;
        if js_truthy(map) {
            for_entries(rt, map, |rt, key, _, value| set(rt, headers, key, value))?;
        }
        Ok(headers)
    }

    /// `message.hasHeader(name)`.
    fn has_header(this: This, rt: &mut Rt, name: Value) -> PyResult<bool> {
        check_string(rt, name, "name")?;
        let map = prop(rt, this.value(), &OUT_HEADERS)?;
        if map.is_none() {
            return Ok(false);
        }
        let key = lower(rt, name)?;
        get(rt, map, key).map(js_truthy)
    }

    /// `message.removeHeader(name)`.
    fn remove_header(this: This, rt: &mut Rt, name: Value) -> PyResult<()> {
        remove_header(rt, this.value(), name)
    }

    /// `message._implicitHeader()`: the subclass renders its head.
    #[native(js = "_implicitHeader")]
    fn implicit_header(_this: This, rt: &mut Rt) -> PyResult<()> {
        let method = new_str(rt, "_implicitHeader()")?;
        Err(throw_http(rt, "ERR_METHOD_NOT_IMPLEMENTED", &[method]))
    }

    /// `message.headersSent`.
    #[getter]
    #[native(enumerable)]
    fn headers_sent(this: This, rt: &mut Rt) -> PyResult<bool> {
        truthy(rt, this.value(), &HEADER)
    }

    /// `message.writableEnded`.
    #[getter]
    fn writable_ended(this: This, rt: &mut Rt) -> PyResult<Value> {
        prop(rt, this.value(), &FINISHED)
    }

    /// `message.writableNeedDrain`.
    #[getter]
    fn writable_need_drain(this: This, rt: &mut Rt) -> PyResult<bool> {
        let me = this.value();
        Ok(!truthy(rt, me, &DESTROYED)? && !truthy(rt, me, &FINISHED)? && truthy(rt, me, &NEED_DRAIN)?)
    }

    /// `message.write(chunk, encoding, callback)`.
    fn write(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<bool> {
        let me = this.value();
        let (encoding, callback) = if is_callable(rt, encoding) { (Value::NONE, encoding) } else { (encoding, callback) };
        let written = write_chunk(rt, me, chunk, encoding, callback, false)?;
        if !written {
            put(rt, me, &NEED_DRAIN, Value::TRUE)?;
        }
        Ok(written)
    }

    /// `message.addTrailers(headers)`.
    fn add_trailers(this: This, rt: &mut Rt, headers: Value) -> PyResult<()> {
        add_trailers(rt, this.value(), headers)
    }

    /// `message.end(chunk, encoding, callback)`.
    fn end(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<This> {
        end(rt, this.value(), chunk, encoding, callback)?;
        Ok(this)
    }

    /// `message._finish()`: everything is handed to the socket.
    #[native(js = "_finish")]
    fn finish(this: This, rt: &mut Rt) -> PyResult<()> {
        super::emit(rt, this.value(), &PREFINISH, &[]).map(drop)
    }

    /// `message._flush()`: writes what waited for the socket.
    #[native(js = "_flush")]
    fn flush(this: This, rt: &mut Rt) -> PyResult<()> {
        flush(rt, this.value())
    }

    /// `message._flushOutput(socket)`.
    #[native(js = "_flushOutput")]
    fn flush_output(this: This, rt: &mut Rt, socket: Value) -> PyResult<Value> {
        flush_output(rt, this.value(), socket)
    }

    /// `message.flushHeaders()`.
    fn flush_headers(this: This, rt: &mut Rt) -> PyResult<()> {
        let me = this.value();
        if !truthy(rt, me, &HEADER)? {
            invoke(rt, me, &IMPLICIT_HEADER, &[])?;
        }
        let empty = new_str(rt, "")?;
        invoke(rt, me, &SEND, &[empty])?;
        Ok(())
    }

    /// `message.pipe()`: an `OutgoingMessage` is not readable.
    fn pipe(this: This, rt: &mut Rt) -> PyResult<()> {
        let error = super::http_error(rt, "ERR_STREAM_CANNOT_PIPE", &[])?;
        super::emit(rt, this.value(), &super::ERROR, &[error]).map(drop)
    }

    /// The `[captureRejectionSymbol]` method, before the members.
    #[native(setup)]
    fn setup(rt: &mut Rt, _class: Value, prototype: Value) -> PyResult<()> {
        use crate::js_runtime::open_class::define;
        use crate::js_runtime::properties::Descriptor;
        let key = super::CAPTURE_REJECTION.get(rt)?;
        let function = CAPTURE_REJECTION.get(rt)?;
        define(rt, prototype, key, &Descriptor::full_data(function, true, true, true))
    }
}

/// `process.nextTick(emitDestroyNT, self)`.
static EMIT_DESTROY: super::Receiver = super::Receiver::new("emitDestroyNT", emit_destroy_nt);

fn emit_destroy_nt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = crate::js_runtime::arg(args, 1);
    if !truthy(rt, this, &CLOSED)? {
        put(rt, this, &CLOSED, Value::TRUE)?;
        super::emit(rt, this, &super::CLOSE, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `OutgoingMessage.prototype[captureRejectionSymbol](err)`: `this.destroy(err)`.
static CAPTURE_REJECTION: super::Receiver = super::Receiver::new("captureRejection", capture_rejection);

fn capture_rejection(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    use crate::js_runtime::arg;
    invoke(rt, arg(args, 0), &DESTROY, &[arg(args, 1)])
}

/// Node's `OutgoingMessage(options)` on `this`.
///
/// # Errors
/// What the base initializer throws.
pub(super) fn init(rt: &mut Rt, this: Value, options: Value) -> PyResult<()> {
    let outgoing = OutgoingMessage::JS.install(vm_of(rt))?;
    let base = super::base_of(rt, outgoing)?;
    super::super_init(rt, base, this, &[])?;
    let output = super::new_array(rt)?;
    put(rt, this, &OUTPUT_DATA, output)?;
    put(rt, this, &OUTPUT_SIZE, small(0))?;
    put(rt, this, &WRITABLE, Value::TRUE)?;
    put(rt, this, &DESTROYED, Value::FALSE)?;
    put(rt, this, &LAST, Value::FALSE)?;
    put(rt, this, &CHUNKED_ENCODING, Value::FALSE)?;
    put(rt, this, &SHOULD_KEEP_ALIVE, Value::TRUE)?;
    put(rt, this, &MAX_REQUESTS_REACHED, Value::FALSE)?;
    put(rt, this, &DEFAULT_KEEP_ALIVE, Value::TRUE)?;
    put(rt, this, &CHUNKED_BY_DEFAULT, Value::TRUE)?;
    put(rt, this, &SEND_DATE, Value::FALSE)?;
    put(rt, this, &REMOVED_CONNECTION, Value::FALSE)?;
    put(rt, this, &REMOVED_CONT_LEN, Value::FALSE)?;
    put(rt, this, &REMOVED_TE, Value::FALSE)?;
    put(rt, this, &STRICT_CONTENT_LENGTH, Value::FALSE)?;
    put(rt, this, &BYTES_WRITTEN, small(0))?;
    put(rt, this, &CONTENT_LENGTH, Value::NONE)?;
    put(rt, this, &HAS_BODY, Value::TRUE)?;
    let empty = new_str(rt, "")?;
    put(rt, this, &TRAILER, empty)?;
    put(rt, this, &NEED_DRAIN, Value::FALSE)?;
    put(rt, this, &FINISHED, Value::FALSE)?;
    put(rt, this, &HEADER_SENT, Value::FALSE)?;
    put(rt, this, &CORKED, small(0))?;
    let chunks = super::new_array(rt)?;
    put(rt, this, &CHUNKED_BUFFER, chunks)?;
    put(rt, this, &CHUNKED_LENGTH, small(0))?;
    put(rt, this, &CLOSED, Value::FALSE)?;
    put(rt, this, &SOCKET_KEY, Value::NONE)?;
    put(rt, this, &HEADER, Value::NONE)?;
    put(rt, this, &OUT_HEADERS, Value::NONE)?;
    put(rt, this, &KEEP_ALIVE_TIMEOUT, small(0))?;
    let nop = NOP.get(rt)?;
    put(rt, this, &ON_PENDING_DATA, nop)?;
    put(rt, this, &ERRORED, Value::NONE)?;
    let (mut hwm, mut reject) = (Value::UNDEFINED, Value::UNDEFINED);
    if !super::super::is_nullish(options) {
        hwm = prop(rt, options, &HIGH_WATER_MARK)?;
        reject = prop(rt, options, &REJECT_OPTION)?;
    }
    if super::super::is_nullish(hwm) {
        let default = super::super::export_of(vm_of(rt), "node:stream", "getDefaultHighWaterMark")?;
        hwm = call_this(rt, default, Value::UNDEFINED, &[Value::FALSE])?;
    }
    put(rt, this, &HIGH_WATER_MARK_KEY, hwm)?;
    put(rt, this, &REJECT_NON_STANDARD, super::or_nullish(reject, Value::FALSE))
}

/// Node's `nop`, the default `_onPendingData`.
static NOP: super::Receiver = super::Receiver::new("nop", nop);

fn nop(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::UNDEFINED)
}

/// The `socket` setter: moves the message's corks to the new socket.
fn set_socket(rt: &mut Rt, this: Value, value: Value) -> PyResult<()> {
    let corked = prop(rt, this, &CORKED)?;
    let corked = number_of(rt, corked)?;
    let old = prop(rt, this, &SOCKET_KEY)?;
    let mut n = 0.0;
    while n < corked {
        if !super::super::is_nullish(value) {
            invoke(rt, value, &CORK, &[])?;
        }
        if !super::super::is_nullish(old) {
            invoke(rt, old, &UNCORK, &[])?;
        }
        n += 1.0;
    }
    put(rt, this, &SOCKET_KEY, value)
}

/// `this.outputSize + this[kChunkedLength] + socket.writableLength`.
fn writable_length(rt: &mut Rt, this: Value) -> PyResult<f64> {
    let size = prop(rt, this, &OUTPUT_SIZE)?;
    let chunked = prop(rt, this, &CHUNKED_LENGTH)?;
    let mut total = number_of(rt, size)? + number_of(rt, chunked)?;
    let socket = prop(rt, this, &SOCKET_KEY)?;
    if js_truthy(socket) {
        let length = prop(rt, socket, &WRITABLE_LENGTH)?;
        total += number_of(rt, length)?;
    }
    Ok(total)
}

/// Node's `uncork()`.
fn uncork(rt: &mut Rt, this: Value) -> PyResult<()> {
    let corked = prop(rt, this, &CORKED)?;
    let corked = super::super::add_number(rt, corked, -1)?;
    put(rt, this, &CORKED, corked)?;
    let socket = prop(rt, this, &SOCKET_KEY)?;
    if js_truthy(socket) {
        invoke(rt, socket, &UNCORK, &[])?;
    }
    let buffer = prop(rt, this, &CHUNKED_BUFFER)?;
    if js_truthy(corked) || len(rt, buffer)? == 0 {
        return Ok(());
    }
    let length = prop(rt, this, &CHUNKED_LENGTH)?;
    let length = number_of(rt, length)?;
    let size = new_str(rt, &format!("{:x}", length as u64))?;
    let latin1 = new_str(rt, "latin1")?;
    invoke(rt, this, &SEND, &[size, latin1, Value::NONE])?;
    let crlf = crlf(rt)?;
    invoke(rt, this, &SEND, &[crlf, Value::NONE, Value::NONE])?;
    let callbacks = super::new_array(rt)?;
    let count = len(rt, buffer)?;
    let mut index = 0;
    while index < count {
        let data = super::item(rt, buffer, index)?;
        let encoding = super::item(rt, buffer, index + 1)?;
        let callback = super::item(rt, buffer, index + 2)?;
        invoke(rt, this, &SEND, &[data, encoding, Value::NONE])?;
        if js_truthy(callback) {
            super::push(rt, callbacks, callback)?;
        }
        index += 3;
    }
    let done = if len(rt, callbacks)? > 0 { bound(rt, Closure::Callbacks, callbacks, Value::UNDEFINED, Value::UNDEFINED)? } else { Value::NONE };
    invoke(rt, this, &SEND, &[crlf, Value::NONE, done])?;
    if let Some(items) = super::array(rt, buffer) {
        objects::list::truncate(items, 0);
    } else {
        put(rt, buffer, &LENGTH, small(0))?;
    }
    put(rt, this, &CHUNKED_LENGTH, small(0))
}

/// Node's `crlf_buf`.
fn crlf(rt: &mut Rt) -> PyResult<Value> {
    static CRLF: crate::registry::StateKey = crate::registry::StateKey::new("js.node.http.crlf");
    let cached = crate::js_runtime::state_rt(rt, &CRLF);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let text = new_str(rt, "\r\n")?;
    let buffer = super::helper(rt, "latin1Buffer", &[text])?;
    vm_of(rt).set_state(&CRLF, buffer);
    Ok(buffer)
}

/// Whether `encoding` lets a string join the head in one write (`utf8`, `latin1` or none).
fn joins_header(encoding: Value) -> bool {
    !js_truthy(encoding) || super::super::str_is(encoding, "utf8") || super::super::str_is(encoding, "latin1")
}

/// Node's `_send`.
pub(super) fn send(rt: &mut Rt, this: Value, data: Value, encoding: Value, callback: Value, length: Value) -> PyResult<bool> {
    let mut data = data;
    if !truthy(rt, this, &HEADER_SENT)? {
        let header = prop(rt, this, &HEADER)?;
        if !header.is_none() {
            if data.is_str() && joins_header(encoding) {
                data = super::concat(rt, header, data)?;
            } else {
                let output = prop(rt, this, &OUTPUT_DATA)?;
                let latin1 = crate::js_runtime::name(rt, "latin1")?;
                let entry = output_entry(rt, header, latin1, Value::NONE)?;
                static UNSHIFT: Key = Key::name("unshift");
                invoke(rt, output, &UNSHIFT, &[entry])?;
                let header_length = prop(rt, header, &LENGTH)?;
                let size = prop(rt, this, &OUTPUT_SIZE)?;
                let size = number_of(rt, size)? + number_of(rt, header_length)?;
                put(rt, this, &OUTPUT_SIZE, crate::js_runtime::number_value(size))?;
                let pending = prop(rt, this, &ON_PENDING_DATA)?;
                call_this(rt, pending, this, &[header_length])?;
            }
            put(rt, this, &HEADER_SENT, Value::TRUE)?;
        }
    }
    let write_raw = prop(rt, this, &WRITE_RAW)?;
    if is_native_write_raw(write_raw) {
        return self::write_raw(rt, this, data, encoding, callback, length);
    }
    call_this(rt, write_raw, this, &[data, encoding, callback, length]).map(js_truthy)
}

/// Whether `function` is `OutgoingMessage.prototype._writeRaw`.
fn is_native_write_raw(function: Value) -> bool {
    static DEF: std::sync::LazyLock<&objects::MethodDef> = std::sync::LazyLock::new(|| {
        super::super::member(OutgoingMessage::JS, "_writeRaw")
    });
    matches!(objects::descr::native_entry(function),
        Some(objects::descr::NativeEntry::Bound { def, bound }) if bound.is_none() && core::ptr::eq(def, *DEF))
}

/// `{ data, encoding, callback }`.
fn output_entry(rt: &mut Rt, data: Value, encoding: Value, callback: Value) -> PyResult<Value> {
    static ENTRY: crate::registry::StateKey = crate::registry::StateKey::new("js.node.http.outputEntry");
    super::super::literal(rt, &ENTRY, ["data", "encoding", "callback"], [data, encoding, callback])
}

/// Node's `_writeRaw`.
pub(super) fn write_raw(rt: &mut Rt, this: Value, data: Value, encoding: Value, callback: Value, _size: Value) -> PyResult<bool> {
    let socket = prop(rt, this, &SOCKET_KEY)?;
    if js_truthy(socket) && truthy(rt, socket, &DESTROYED)? {
        return Ok(false);
    }
    let (encoding, callback) = if is_callable(rt, encoding) { (Value::NONE, encoding) } else { (encoding, callback) };
    if js_truthy(socket) && prop(rt, socket, &HTTP_MESSAGE)? == this && truthy(rt, socket, &WRITABLE)? {
        let output = prop(rt, this, &OUTPUT_DATA)?;
        if len(rt, output)? > 0 {
            flush_output(rt, this, socket)?;
        }
        return invoke(rt, socket, &WRITE, &[data, encoding, callback]).map(js_truthy);
    }
    let output = prop(rt, this, &OUTPUT_DATA)?;
    let entry = output_entry(rt, data, encoding, callback)?;
    super::push(rt, output, entry)?;
    let length = prop(rt, data, &LENGTH)?;
    let size = prop(rt, this, &OUTPUT_SIZE)?;
    let size = number_of(rt, size)? + number_of(rt, length)?;
    put(rt, this, &OUTPUT_SIZE, crate::js_runtime::number_value(size))?;
    let pending = prop(rt, this, &ON_PENDING_DATA)?;
    if !super::super::is_native(pending, &NOP.def) {
        call_this(rt, pending, this, &[length])?;
    }
    let hwm = prop(rt, this, &HIGH_WATER_MARK_KEY)?;
    Ok(size < number_of(rt, hwm)?)
}

/// What `_storeHeader` learns from the fields it renders (Node's `state`).
#[derive(Default)]
struct HeadState {
    connection: bool,
    cont_len: bool,
    te: bool,
    date: bool,
    expect: bool,
    trailer: bool,
    header: Vec<u8>,
}

/// Node's `_storeHeader(firstLine, headers)`.
pub(super) fn store_header(rt: &mut Rt, this: Value, first_line: Value, headers: Value) -> PyResult<()> {
    let mut state = HeadState::default();
    push_value(rt, &mut state.header, first_line)?;
    if js_truthy(headers) {
        let map = prop(rt, this, &OUT_HEADERS)?;
        if headers == map {
            let keys = crate::js_runtime::own_keys(rt, headers)?.value(rt);
            for index in 0..len(rt, keys)? {
                let key = super::item(rt, keys, index)?;
                let entry = get(rt, headers, key)?;
                let name = super::item(rt, entry, 0)?;
                let value = super::item(rt, entry, 1)?;
                process_header(rt, this, &mut state, name, value, false)?;
            }
        } else if super::array(rt, headers).is_some() {
            let count = len(rt, headers)?;
            let first = super::item(rt, headers, 0)?;
            if count > 0 && super::array(rt, first).is_some() {
                for index in 0..count {
                    let entry = super::item(rt, headers, index)?;
                    let name = super::item(rt, entry, 0)?;
                    let value = super::item(rt, entry, 1)?;
                    process_header(rt, this, &mut state, name, value, true)?;
                }
            } else {
                if count % 2 != 0 {
                    let label = new_str(rt, "headers")?;
                    return Err(throw_http(rt, "ERR_INVALID_ARG_VALUE", &[label, headers]));
                }
                let mut index = 0;
                while index < count {
                    let name = super::item(rt, headers, index)?;
                    let value = super::item(rt, headers, index + 1)?;
                    process_header(rt, this, &mut state, name, value, true)?;
                    index += 2;
                }
            }
        } else {
            let keys = crate::js_runtime::own_keys(rt, headers)?.value(rt);
            for index in 0..len(rt, keys)? {
                let key = super::item(rt, keys, index)?;
                let value = get(rt, headers, key)?;
                process_header(rt, this, &mut state, key, value, true)?;
            }
        }
    }
    if truthy(rt, this, &SEND_DATE)? && !state.date {
        state.header.extend_from_slice(b"Date: ");
        let date = super::utc_date(rt)?;
        push_value(rt, &mut state.header, date)?;
        state.header.extend_from_slice(b"\r\n");
    }
    if truthy(rt, this, &CHUNKED_ENCODING)? {
        let status = prop(rt, this, &STATUS_CODE)?;
        if super::super::number_is(status, 204) || super::super::number_is(status, 304) {
            put(rt, this, &CHUNKED_ENCODING, Value::FALSE)?;
            put(rt, this, &SHOULD_KEEP_ALIVE, Value::FALSE)?;
        }
    }
    if truthy(rt, this, &REMOVED_CONNECTION)? {
        let keep_alive = truthy(rt, this, &SHOULD_KEEP_ALIVE)?;
        put(rt, this, &LAST, boolean(!keep_alive))?;
    } else if !state.connection {
        let send_keep_alive = truthy(rt, this, &SHOULD_KEEP_ALIVE)?
            && (state.cont_len || truthy(rt, this, &CHUNKED_BY_DEFAULT)? || truthy(rt, this, &AGENT)?);
        if send_keep_alive && truthy(rt, this, &MAX_REQUESTS_REACHED)? {
            state.header.extend_from_slice(b"Connection: close\r\n");
        } else if send_keep_alive {
            state.header.extend_from_slice(b"Connection: keep-alive\r\n");
            let timeout = prop(rt, this, &KEEP_ALIVE_TIMEOUT)?;
            if js_truthy(timeout) && truthy(rt, this, &DEFAULT_KEEP_ALIVE)? {
                let seconds = (number_of(rt, timeout)? / 1000.0).floor();
                state.header.extend_from_slice(format!("Keep-Alive: timeout={seconds}").as_bytes());
                let max = prop(rt, this, &MAX_REQUESTS_PER_SOCKET)?;
                let max_number = number_of(rt, max)?;
                if crate::js_runtime::js_to_int32_f64(max_number) > 0 {
                    state.header.extend_from_slice(b", max=");
                    push_value(rt, &mut state.header, max)?;
                }
                state.header.extend_from_slice(b"\r\n");
            }
        } else {
            put(rt, this, &LAST, Value::TRUE)?;
            state.header.extend_from_slice(b"Connection: close\r\n");
        }
    }
    if !state.cont_len && !state.te {
        if !truthy(rt, this, &HAS_BODY)? {
            put(rt, this, &CHUNKED_ENCODING, Value::FALSE)?;
        } else if !truthy(rt, this, &CHUNKED_BY_DEFAULT)? {
            put(rt, this, &LAST, Value::TRUE)?;
        } else {
            let length = prop(rt, this, &CONTENT_LENGTH)?;
            let numeric = length.is_int() || length.is_float();
            if !state.trailer && !truthy(rt, this, &REMOVED_CONT_LEN)? && numeric {
                state.header.extend_from_slice(b"Content-Length: ");
                push_value(rt, &mut state.header, length)?;
                state.header.extend_from_slice(b"\r\n");
            } else if !truthy(rt, this, &REMOVED_TE)? {
                state.header.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
                put(rt, this, &CHUNKED_ENCODING, Value::TRUE)?;
            } else {
                put(rt, this, &LAST, Value::TRUE)?;
            }
        }
    }
    if prop(rt, this, &CHUNKED_ENCODING)? != Value::TRUE && state.trailer {
        return Err(throw_http(rt, "ERR_HTTP_TRAILER_INVALID", &[]));
    }
    state.header.extend_from_slice(b"\r\n");
    let header = string::from_latin1(rt, &state.header)?;
    put(rt, this, &HEADER, header)?;
    put(rt, this, &HEADER_SENT, Value::FALSE)?;
    if state.expect {
        let empty = new_str(rt, "")?;
        invoke(rt, this, &SEND, &[empty])?;
    }
    Ok(())
}

/// Node's `processHeader`.
fn process_header(rt: &mut Rt, this: Value, state: &mut HeadState, key: Value, value: Value, validate: bool) -> PyResult<()> {
    if validate {
        check_header_name(rt, key, Value::UNDEFINED)?;
    }
    // Node turns a `Content-Disposition` value into `Buffer.from(value, 'latin1')` when a
    // length is set (RFC 6266 §4.3), which the head then holds decoded as UTF-8.
    let utf8 = eq_ignore_case(key, "content-disposition") && truthy(rt, this, &CONTENT_LENGTH)?;
    let mut value = value;
    if let Some(values) = super::array(rt, value) {
        let count = objects::list::len(values);
        let cookie = eq_ignore_case(key, "cookie");
        if (count < 2 || !cookie) && !unique_header(rt, this, key)? {
            for index in 0..count {
                let one = super::item(rt, value, index)?;
                store_one(rt, this, state, key, one, validate, utf8)?;
            }
            return Ok(());
        }
        let separator = new_str(rt, "; ")?;
        value = invoke(rt, value, &JOIN, &[separator])?;
    }
    store_one(rt, this, state, key, value, validate, utf8)
}

/// Whether `this[kUniqueHeaders]` holds `key`'s lowercase form.
fn unique_header(rt: &mut Rt, this: Value, key: Value) -> PyResult<bool> {
    let unique = prop(rt, this, &UNIQUE_HEADERS)?;
    if !js_truthy(unique) {
        return Ok(false);
    }
    let key = lower(rt, key)?;
    invoke(rt, unique, &HAS, &[key]).map(js_truthy)
}

/// Node's `storeHeader` and `matchHeader`.
fn store_one(rt: &mut Rt, this: Value, state: &mut HeadState, key: Value, value: Value, validate: bool, utf8: bool) -> PyResult<()> {
    if validate {
        check_header_value(rt, key, value)?;
    }
    let name = super::text_of(rt, key)?;
    push_latin1(&mut state.header, name);
    state.header.extend_from_slice(b": ");
    let text = super::text_of(rt, value)?;
    let decoded = string::narrow_units(&text)
        .filter(|_| utf8)
        .and_then(|bytes| core::str::from_utf8(bytes).ok())
        .filter(|decoded| decoded.chars().all(|c| u32::from(c) <= 0xFF));
    match decoded {
        // Every character fits the Latin-1 head.
        Some(decoded) => state.header.extend(decoded.chars().map(|c| u32::from(c) as u8)),
        None => push_latin1(&mut state.header, text),
    }
    state.header.extend_from_slice(b"\r\n");
    let length = string::len(name);
    if !(4..=17).contains(&length) {
        return Ok(());
    }
    let Some(bytes) = string::narrow_units(&name) else {
        return Ok(());
    };
    let mut lowered = [0_u8; 17];
    lowered[..length].copy_from_slice(bytes);
    lowered[..length].make_ascii_lowercase();
    match &lowered[..length] {
        b"connection" => {
            state.connection = true;
            put(rt, this, &REMOVED_CONNECTION, Value::FALSE)?;
            if super::value_has_word(rt, value, b"close")? {
                put(rt, this, &LAST, Value::TRUE)?;
            } else {
                put(rt, this, &SHOULD_KEEP_ALIVE, Value::TRUE)?;
            }
        }
        b"transfer-encoding" => {
            state.te = true;
            put(rt, this, &REMOVED_TE, Value::FALSE)?;
            if super::value_has_word(rt, value, b"chunked")? {
                put(rt, this, &CHUNKED_ENCODING, Value::TRUE)?;
            }
        }
        b"content-length" => {
            state.cont_len = true;
            let length = number_of(rt, value)?;
            put(rt, this, &CONTENT_LENGTH, crate::js_runtime::number_value(length))?;
            put(rt, this, &REMOVED_CONT_LEN, Value::FALSE)?;
        }
        b"date" => state.date = true,
        b"expect" => state.expect = true,
        b"trailer" => state.trailer = true,
        b"keep-alive" => put(rt, this, &DEFAULT_KEEP_ALIVE, Value::FALSE)?,
        _ => {}
    }
    Ok(())
}

/// `validateString(value, name)`.
fn check_string(rt: &mut Rt, value: Value, name: &str) -> PyResult<()> {
    if value.is_str() {
        return Ok(());
    }
    let name = new_str(rt, name)?;
    super::super::validate(rt, "validateString", &[value, name])
}

/// Node's `setHeader(name, value)`.
pub(super) fn set_header(rt: &mut Rt, this: Value, name: Value, value: Value) -> PyResult<()> {
    if truthy(rt, this, &HEADER)? {
        let action = new_str(rt, "set")?;
        return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
    }
    check_header_name(rt, name, Value::UNDEFINED)?;
    check_header_value(rt, name, value)?;
    let mut map = prop(rt, this, &OUT_HEADERS)?;
    if map.is_none() {
        map = super::super::new_null_object(rt)?;
        put(rt, this, &OUT_HEADERS, map)?;
    }
    let key = lower(rt, name)?;
    let entry = objects::list::from_slice(rt, &[name, value])?;
    set(rt, map, key, entry)
}

/// Node's `appendHeader(name, value)`.
fn append_header(rt: &mut Rt, this: Value, name: Value, value: Value) -> PyResult<()> {
    if truthy(rt, this, &HEADER)? {
        let action = new_str(rt, "append")?;
        return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
    }
    check_header_name(rt, name, Value::UNDEFINED)?;
    check_header_value(rt, name, value)?;
    let field = lower(rt, name)?;
    let map = prop(rt, this, &OUT_HEADERS)?;
    let entry = if map.is_none() { Value::UNDEFINED } else { get(rt, map, field)? };
    if !js_truthy(entry) {
        invoke(rt, this, &SET_HEADER, &[name, value])?;
        return Ok(());
    }
    let mut existing = super::item(rt, entry, 1)?;
    if super::array(rt, existing).is_none() {
        existing = objects::list::from_slice(rt, &[existing])?;
        set(rt, entry, small(1), existing)?;
    }
    if super::array(rt, value).is_some() {
        for index in 0..len(rt, value)? {
            let one = super::item(rt, value, index)?;
            super::push(rt, existing, one)?;
        }
    } else {
        super::push(rt, existing, value)?;
    }
    Ok(())
}

/// Node's `getHeader(name)`.
pub(super) fn get_header(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    check_string(rt, name, "name")?;
    let map = prop(rt, this, &OUT_HEADERS)?;
    if map.is_none() {
        return Ok(Value::UNDEFINED);
    }
    let key = lower(rt, name)?;
    let entry = get(rt, map, key)?;
    if super::super::is_nullish(entry) {
        return Ok(Value::UNDEFINED);
    }
    super::item(rt, entry, 1)
}

/// Node's `removeHeader(name)`.
fn remove_header(rt: &mut Rt, this: Value, name: Value) -> PyResult<()> {
    check_string(rt, name, "name")?;
    if truthy(rt, this, &HEADER)? {
        let action = new_str(rt, "remove")?;
        return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
    }
    let key = lower(rt, name)?;
    if super::super::str_is(key, "connection") {
        put(rt, this, &REMOVED_CONNECTION, Value::TRUE)?;
    } else if super::super::str_is(key, "content-length") {
        put(rt, this, &REMOVED_CONT_LEN, Value::TRUE)?;
    } else if super::super::str_is(key, "transfer-encoding") {
        put(rt, this, &REMOVED_TE, Value::TRUE)?;
    } else if super::super::str_is(key, "date") {
        put(rt, this, &SEND_DATE, Value::FALSE)?;
    }
    let map = prop(rt, this, &OUT_HEADERS)?;
    if !map.is_none() {
        super::super::delete(rt, map, key)?;
    }
    Ok(())
}

/// Calls `each(key, rawName, value)` for the entries of a `kOutHeaders` map, in order.
fn for_entries(rt: &mut Rt, map: Value, mut each: impl FnMut(&mut Rt, Value, Value, Value) -> PyResult<()>) -> PyResult<()> {
    let keys = crate::js_runtime::own_keys(rt, map)?.value(rt);
    for index in 0..len(rt, keys)? {
        let key = super::item(rt, keys, index)?;
        let entry = get(rt, map, key)?;
        let name = super::item(rt, entry, 0)?;
        let value = super::item(rt, entry, 1)?;
        each(rt, key, name, value)?;
    }
    Ok(())
}

/// `typeof chunk === 'string' ? Buffer.byteLength(chunk, encoding) : chunk.byteLength`.
fn byte_length(rt: &mut Rt, chunk: Value, encoding: Value) -> PyResult<f64> {
    if let Some(text) = Gc::<Str>::exact(chunk)
        && (!js_truthy(encoding) || super::super::str_is(encoding, "utf8") || super::super::str_is(encoding, "utf-8"))
    {
        return Ok(utf8_length(text) as f64);
    }
    if let Some(text) = Gc::<Str>::exact(chunk)
        && super::super::str_is(encoding, "latin1")
    {
        return Ok(string::len(text) as f64);
    }
    let length = super::helper(rt, "byteLength", &[chunk, encoding])?;
    number_of(rt, length)
}

/// The UTF-8 length of a string (lone surrogates count as U+FFFD).
fn utf8_length(text: Gc<Str>) -> usize {
    if let Some(bytes) = string::narrow_units(&text) {
        return bytes.len() + bytes.iter().filter(|&&byte| byte >= 0x80).count();
    }
    string::code_points(text)
        .map(|point| match point {
            0..0x80 => 1,
            0x80..0x800 => 2,
            0x800..0x10000 => 3,
            _ => 4,
        })
        .sum()
}

/// Node's `strictContentLength(msg)`.
fn strict_content_length(rt: &mut Rt, this: Value) -> PyResult<bool> {
    Ok(truthy(rt, this, &STRICT_CONTENT_LENGTH)?
        && !super::super::is_nullish(prop(rt, this, &CONTENT_LENGTH)?)
        && truthy(rt, this, &HAS_BODY)?
        && !truthy(rt, this, &REMOVED_CONT_LEN)?
        && !truthy(rt, this, &CHUNKED_ENCODING)?
        && {
            let name = new_str(rt, "transfer-encoding")?;
            !js_truthy(invoke(rt, this, &HAS_HEADER, &[name])?)
        })
}

/// Node's `onError(msg, err, callback)`: the callback, then `error`, on the next tick.
fn on_error(rt: &mut Rt, this: Value, error: Value, callback: Value) -> PyResult<()> {
    if truthy(rt, this, &DESTROYED)? {
        return Ok(());
    }
    let tick = EMIT_ERROR.get(rt)?;
    super::super::next_tick(rt, tick, &[this, error, callback])
}

/// Node's `emitErrorNt(msg, err, callback)`.
static EMIT_ERROR: super::Receiver = super::Receiver::new("emitErrorNt", emit_error_nt);

fn emit_error_nt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    use crate::js_runtime::arg;
    let (this, error, callback) = (arg(args, 1), arg(args, 2), arg(args, 3));
    call_this(rt, callback, Value::UNDEFINED, &[error])?;
    static EMIT: Key = Key::name("emit");
    let emit = prop(rt, this, &EMIT)?;
    if is_callable(rt, emit) && !truthy(rt, this, &DESTROYED)? {
        super::emit(rt, this, &super::ERROR, &[error])?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `write_(msg, chunk, encoding, callback, fromEnd)`.
pub(super) fn write_chunk(rt: &mut Rt, this: Value, chunk: Value, encoding: Value, callback: Value, from_end: bool) -> PyResult<bool> {
    let callback = if is_callable(rt, callback) { callback } else { NOP.get(rt)? };
    if chunk.is_none() {
        return Err(throw_http(rt, "ERR_STREAM_NULL_VALUES", &[]));
    }
    if !chunk.is_str() && crate::js_runtime::buffers::typed_array(&chunk).is_none() {
        let name = new_str(rt, "chunk")?;
        return Err(throw_http(rt, "ERR_INVALID_ARG_TYPE_CHUNK", &[name, chunk]));
    }
    let error = if truthy(rt, this, &FINISHED)? {
        Some(super::http_error(rt, "ERR_STREAM_WRITE_AFTER_END", &[])?)
    } else if truthy(rt, this, &DESTROYED)? {
        let name = new_str(rt, "write")?;
        Some(super::http_error(rt, "ERR_STREAM_DESTROYED", &[name])?)
    } else {
        None
    };
    if let Some(error) = error {
        if !truthy(rt, this, &DESTROYED)? {
            on_error(rt, this, error, callback)?;
        } else {
            super::super::next_tick(rt, callback, &[error])?;
        }
        return Ok(false);
    }
    let mut length = None;
    if truthy(rt, this, &STRICT_CONTENT_LENGTH)? {
        let size = byte_length(rt, chunk, encoding)?;
        length = Some(size);
        let written = prop(rt, this, &BYTES_WRITTEN)?;
        let written = number_of(rt, written)?;
        if strict_content_length(rt, this)? {
            let expected = prop(rt, this, &CONTENT_LENGTH)?;
            let expected_number = number_of(rt, expected)?;
            let total = written + size;
            if (from_end && total != expected_number) || (!from_end && total > expected_number) {
                let total = crate::js_runtime::number_value(total);
                return Err(throw_http(rt, "ERR_HTTP_CONTENT_LENGTH_MISMATCH", &[total, expected]));
            }
        }
        put(rt, this, &BYTES_WRITTEN, crate::js_runtime::number_value(written + size))?;
    }
    if !truthy(rt, this, &HEADER)? {
        if from_end {
            let size = match length {
                Some(size) => size,
                None => byte_length(rt, chunk, encoding)?,
            };
            length = Some(size);
            put(rt, this, &CONTENT_LENGTH, crate::js_runtime::number_value(size))?;
        }
        invoke(rt, this, &IMPLICIT_HEADER, &[])?;
    }
    if !truthy(rt, this, &HAS_BODY)? {
        if truthy(rt, this, &REJECT_NON_STANDARD)? {
            return Err(throw_http(rt, "ERR_HTTP_BODY_NOT_ALLOWED", &[]));
        }
        super::super::next_tick(rt, callback, &[])?;
        return Ok(true);
    }
    let socket = prop(rt, this, &super::SOCKET)?;
    if !from_end && js_truthy(socket) && !truthy(rt, socket, &WRITABLE_CORKED)? {
        invoke(rt, socket, &CORK, &[])?;
        let tick = CONNECTION_CORK.get(rt)?;
        super::super::next_tick(rt, tick, &[socket])?;
    }
    let chunk_length = prop(rt, chunk, &LENGTH)?;
    let length_value = length.map_or(Value::UNDEFINED, crate::js_runtime::number_value);
    if truthy(rt, this, &CHUNKED_ENCODING)? && !super::super::number_is(chunk_length, 0) {
        let size = match length {
            Some(size) => size,
            None => byte_length(rt, chunk, encoding)?,
        };
        let corked = truthy(rt, this, &CORKED)?;
        if corked && truthy(rt, this, &HEADER_SENT)? {
            let buffer = prop(rt, this, &CHUNKED_BUFFER)?;
            super::push(rt, buffer, chunk)?;
            super::push(rt, buffer, encoding)?;
            super::push(rt, buffer, callback)?;
            let chunked = prop(rt, this, &CHUNKED_LENGTH)?;
            let chunked = number_of(rt, chunked)? + size;
            put(rt, this, &CHUNKED_LENGTH, crate::js_runtime::number_value(chunked))?;
            let hwm = prop(rt, this, &HIGH_WATER_MARK_KEY)?;
            return Ok(chunked < number_of(rt, hwm)?);
        }
        let header = prop(rt, this, &HEADER)?;
        let ascii_head = Gc::<Str>::exact(header).is_some_and(string::is_ascii);
        if chunk.is_str()
            && joins_header(encoding)
            && (ascii_head || super::super::str_is(encoding, "latin1"))
            && !truthy(rt, this, &HEADER_SENT)?
        {
            // The head, size line, data and CRLF in one string write, as Node's four `_send`s
            // would combine on a corked socket (the head goes out as latin1 there, so a
            // non-ASCII head only joins latin1 data).
            let line = new_str(rt, &format!("{:x}\r\n", size as u64))?;
            let framed = super::concat(rt, line, chunk)?;
            let crlf_text = new_str(rt, "\r\n")?;
            let framed = super::concat(rt, framed, crlf_text)?;
            return send(rt, this, framed, encoding, callback, Value::UNDEFINED);
        }
        let line = new_str(rt, &format!("{:x}", size as u64))?;
        let latin1 = new_str(rt, "latin1")?;
        invoke(rt, this, &SEND, &[line, latin1, Value::NONE])?;
        let crlf = crlf(rt)?;
        invoke(rt, this, &SEND, &[crlf, Value::NONE, Value::NONE])?;
        invoke(rt, this, &SEND, &[chunk, encoding, Value::NONE, crate::js_runtime::number_value(size)])?;
        return invoke(rt, this, &SEND, &[crlf, Value::NONE, callback]).map(js_truthy);
    }
    invoke(rt, this, &SEND, &[chunk, encoding, callback, length_value]).map(js_truthy)
}

/// Node's `connectionCorkNT(conn)`.
static CONNECTION_CORK: super::Receiver = super::Receiver::new("connectionCorkNT", connection_cork_nt);

fn connection_cork_nt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    invoke(rt, crate::js_runtime::arg(args, 1), &UNCORK, &[])
}

/// Node's `addTrailers(headers)`.
fn add_trailers(rt: &mut Rt, this: Value, headers: Value) -> PyResult<()> {
    if super::super::is_nullish(headers) {
        return Err(crate::js_runtime::type_error(rt, "Cannot convert undefined or null to object"));
    }
    let mut trailer = Vec::new();
    let keys = crate::js_runtime::own_keys(rt, headers)?.value(rt);
    let is_array = super::array(rt, headers).is_some();
    for index in 0..len(rt, keys)? {
        let key = super::item(rt, keys, index)?;
        let (field, value) = if is_array {
            let entry = get(rt, headers, key)?;
            (super::item(rt, entry, 0)?, super::item(rt, entry, 1)?)
        } else {
            (key, get(rt, headers, key)?)
        };
        let label = new_str(rt, "Trailer name")?;
        check_header_name(rt, field, label)?;
        let values = super::array(rt, value).map(objects::list::len);
        let invalid = |rt: &mut Rt, field: Value| -> objects::Raised {
            match new_str(rt, "trailer content") {
                Ok(what) => throw_http(rt, "ERR_INVALID_CHAR", &[what, field]),
                Err(raised) => raised,
            }
        };
        if values.is_some_and(|count| count > 1) && !unique_header(rt, this, field)? {
            for one in 0..values.unwrap_or(0) {
                let one = super::item(rt, value, one)?;
                if super::invalid_header_char(rt, one)? {
                    return Err(invalid(rt, field));
                }
                push_value(rt, &mut trailer, field)?;
                trailer.extend_from_slice(b": ");
                push_value(rt, &mut trailer, one)?;
                trailer.extend_from_slice(b"\r\n");
            }
        } else {
            let mut value = value;
            if values.is_some() {
                let separator = new_str(rt, "; ")?;
                value = invoke(rt, value, &JOIN, &[separator])?;
            }
            if super::invalid_header_char(rt, value)? {
                return Err(invalid(rt, field));
            }
            push_value(rt, &mut trailer, field)?;
            trailer.extend_from_slice(b": ");
            push_value(rt, &mut trailer, value)?;
            trailer.extend_from_slice(b"\r\n");
        }
    }
    let trailer = string::from_latin1(rt, &trailer)?;
    put(rt, this, &TRAILER, trailer)
}

/// Node's `onFinish(outmsg)`.
///
/// # Errors
/// What the listeners throw.
pub(super) fn on_finish(rt: &mut Rt, this: Value) -> PyResult<()> {
    if js_truthy(this) {
        let socket = prop(rt, this, &super::SOCKET)?;
        if js_truthy(socket) && truthy(rt, socket, &super::HAD_ERROR)? {
            return Ok(());
        }
    }
    super::emit(rt, this, &super::FINISH, &[]).map(drop)
}

/// Node's `end(chunk, encoding, callback)`.
pub(super) fn end(rt: &mut Rt, this: Value, chunk: Value, encoding: Value, callback: Value) -> PyResult<()> {
    let (chunk, encoding, callback) = if is_callable(rt, chunk) {
        (Value::NONE, Value::NONE, chunk)
    } else if is_callable(rt, encoding) {
        (chunk, Value::NONE, encoding)
    } else {
        (chunk, encoding, callback)
    };
    let socket = prop(rt, this, &SOCKET_KEY)?;
    if js_truthy(chunk)
        && chunk.is_str()
        && joins_header(encoding)
        && !truthy(rt, this, &FINISHED)?
        && !truthy(rt, this, &DESTROYED)?
        && !truthy(rt, this, &STRICT_CONTENT_LENGTH)?
        && truthy(rt, this, &HEADER)?
        && !truthy(rt, this, &HEADER_SENT)?
        && truthy(rt, this, &HAS_BODY)?
        && truthy(rt, this, &CHUNKED_ENCODING)?
        && super::super::str_is(prop(rt, this, &TRAILER)?, "")
        && super::super::number_is(prop(rt, this, &CORKED)?, 0)
        && {
            let buffer = prop(rt, this, &CHUNKED_BUFFER)?;
            len(rt, buffer)? == 0
        }
        && (!js_truthy(socket) || !truthy(rt, socket, &WRITABLE_CORKED)?)
    {
        let header = prop(rt, this, &HEADER)?;
        let ascii_head = Gc::<Str>::exact(header).is_some_and(string::is_ascii);
        if ascii_head || super::super::str_is(encoding, "latin1") {
            if is_callable(rt, callback) {
                super::listen(rt, this, &super::ONCE, &super::FINISH, callback)?;
            }
            let size = byte_length(rt, chunk, encoding)?;
            let head_line = new_str(rt, &format!("{:x}\r\n", size as u64))?;
            let framed = super::concat(rt, head_line, chunk)?;
            let tail = new_str(rt, "\r\n0\r\n\r\n")?;
            let framed = super::concat(rt, framed, tail)?;
            let finish = bound(rt, Closure::Finish, this, Value::UNDEFINED, Value::UNDEFINED)?;
            send(rt, this, framed, encoding, finish, Value::UNDEFINED)?;
            put(rt, this, &FINISHED, Value::TRUE)?;
            let output = prop(rt, this, &OUTPUT_DATA)?;
            if len(rt, output)? == 0 {
                let socket = prop(rt, this, &SOCKET_KEY)?;
                if js_truthy(socket) && prop(rt, socket, &HTTP_MESSAGE)? == this {
                    invoke(rt, this, &FINISH_METHOD, &[])?;
                }
            }
            return Ok(());
        }
    }
    if js_truthy(chunk) {
        if truthy(rt, this, &FINISHED)? {
            let error = super::http_error(rt, "ERR_STREAM_WRITE_AFTER_END", &[])?;
            let callback = if is_callable(rt, callback) { callback } else { NOP.get(rt)? };
            on_error(rt, this, error, callback)?;
            return Ok(());
        }
        if js_truthy(socket) {
            invoke(rt, socket, &CORK, &[])?;
        }
        write_chunk(rt, this, chunk, encoding, Value::NONE, true)?;
    } else if truthy(rt, this, &FINISHED)? {
        if is_callable(rt, callback) {
            if !truthy(rt, this, &WRITABLE_FINISHED)? {
                super::listen(rt, this, &super::ON, &super::FINISH, callback)?;
            } else {
                let name = new_str(rt, "end")?;
                let error = super::http_error(rt, "ERR_STREAM_ALREADY_FINISHED", &[name])?;
                call_this(rt, callback, Value::UNDEFINED, &[error])?;
            }
        }
        return Ok(());
    } else if !truthy(rt, this, &HEADER)? {
        if js_truthy(socket) {
            invoke(rt, socket, &CORK, &[])?;
        }
        put(rt, this, &CONTENT_LENGTH, small(0))?;
        invoke(rt, this, &IMPLICIT_HEADER, &[])?;
    }
    if is_callable(rt, callback) {
        super::listen(rt, this, &super::ONCE, &super::FINISH, callback)?;
    }
    if strict_content_length(rt, this)? {
        let written = prop(rt, this, &BYTES_WRITTEN)?;
        let expected = prop(rt, this, &CONTENT_LENGTH)?;
        if number_of(rt, written)? != number_of(rt, expected)? {
            return Err(throw_http(rt, "ERR_HTTP_CONTENT_LENGTH_MISMATCH", &[written, expected]));
        }
    }
    let finish = bound(rt, Closure::Finish, this, Value::UNDEFINED, Value::UNDEFINED)?;
    let latin1 = new_str(rt, "latin1")?;
    if truthy(rt, this, &HAS_BODY)? && truthy(rt, this, &CHUNKED_ENCODING)? {
        let trailer = prop(rt, this, &TRAILER)?;
        let mut last = b"0\r\n".to_vec();
        push_value(rt, &mut last, trailer)?;
        last.extend_from_slice(b"\r\n");
        let last = string::from_latin1(rt, &last)?;
        send(rt, this, last, latin1, finish, Value::UNDEFINED)?;
    } else if !truthy(rt, this, &HEADER_SENT)? || writable_length(rt, this)? != 0.0 || js_truthy(chunk) {
        let empty = new_str(rt, "")?;
        send(rt, this, empty, latin1, finish, Value::UNDEFINED)?;
    } else {
        super::super::next_tick(rt, finish, &[])?;
    }
    let socket = prop(rt, this, &SOCKET_KEY)?;
    if js_truthy(socket) {
        let state = prop(rt, socket, &WRITABLE_STATE)?;
        if js_truthy(state) {
            static CORKED_FIELD: Key = Key::name("corked");
            put(rt, state, &CORKED_FIELD, small(1))?;
        }
        invoke(rt, socket, &UNCORK, &[])?;
    }
    put(rt, this, &CORKED, small(1))?;
    uncork(rt, this)?;
    put(rt, this, &FINISHED, Value::TRUE)?;
    let output = prop(rt, this, &OUTPUT_DATA)?;
    if len(rt, output)? == 0 {
        let socket = prop(rt, this, &SOCKET_KEY)?;
        if js_truthy(socket) && prop(rt, socket, &HTTP_MESSAGE)? == this {
            invoke(rt, this, &FINISH_METHOD, &[])?;
        }
    }
    Ok(())
}

/// Node's `_flush()`.
pub(super) fn flush(rt: &mut Rt, this: Value) -> PyResult<()> {
    let socket = prop(rt, this, &SOCKET_KEY)?;
    if !js_truthy(socket) || !truthy(rt, socket, &WRITABLE)? {
        return Ok(());
    }
    invoke(rt, this, &FLUSH_OUTPUT, &[socket])?;
    if truthy(rt, this, &FINISHED)? {
        invoke(rt, this, &FINISH_METHOD, &[])?;
    } else if truthy(rt, this, &NEED_DRAIN)? && writable_length(rt, this)? == 0.0 {
        put(rt, this, &NEED_DRAIN, Value::FALSE)?;
        super::emit(rt, this, &super::DRAIN, &[])?;
    }
    Ok(())
}

/// Node's `_flushOutput(socket)`.
fn flush_output(rt: &mut Rt, this: Value, socket: Value) -> PyResult<Value> {
    let output = prop(rt, this, &OUTPUT_DATA)?;
    let count = len(rt, output)?;
    if count == 0 {
        return Ok(Value::UNDEFINED);
    }
    invoke(rt, socket, &CORK, &[])?;
    let mut ret = Value::UNDEFINED;
    for index in 0..count {
        let entry = super::item(rt, output, index)?;
        let data = prop(rt, entry, &DATA_FIELD)?;
        let encoding = prop(rt, entry, &ENCODING)?;
        let callback = prop(rt, entry, &CALLBACK)?;
        put(rt, entry, &DATA_FIELD, Value::NONE)?;
        ret = invoke(rt, socket, &WRITE, &[data, encoding, callback])?;
    }
    invoke(rt, socket, &UNCORK, &[])?;
    let fresh = super::new_array(rt)?;
    put(rt, this, &OUTPUT_DATA, fresh)?;
    let size = prop(rt, this, &OUTPUT_SIZE)?;
    let pending = prop(rt, this, &ON_PENDING_DATA)?;
    if !super::super::is_native(pending, &NOP.def) {
        let delta = crate::js_runtime::number_value(-number_of(rt, size)?);
        call_this(rt, pending, this, &[delta])?;
    }
    put(rt, this, &OUTPUT_SIZE, small(0))?;
    Ok(ret)
}

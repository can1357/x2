//! `ServerResponse` and `Server`, ported from Node v26's `lib/_http_server.js`: the
//! connection listener, the per-connection state Node keeps in closures (here a
//! [`ServerState`] record and [`super::Bound`] listeners), pipelining, keep-alive and the
//! `headersTimeout`/`requestTimeout` checks over the server's `ConnectionsList`.

use core::cell::Cell;

use abi::Value;
use objects::{PyResult, Rt, list};

use super::{
    CLOSE, Closure, DATA, DESTROY, DRAIN, END, ERROR, FINISH, FINISHED, HTTP_MESSAGE, INCOMING_MESSAGE_KEY, Key,
    NEED_DRAIN, OUT_HEADERS, OutgoingMessage, PARSER, PAUSED, Receiver, SERVER, SERVER_RESPONSE_KEY, SOCKET,
    TIMEOUT, UNIQUE_HEADERS, WRITABLE, bound, boolean, emit, get, http_error, invoke, len, listen, listener_count,
    new_array, now_ms, number_of, parser, prop, push, put, shift, small, status_text, throw_http, truthy,
};
use crate::binding::{Slot, This, native};
use crate::js_runtime::{arg, call_this, int_value, is_callable, js_truthy, new_str, vm_of};
use crate::state::VmThread;

/// `server[kConnections]`.
pub(super) static CONNECTIONS: Key = Key::symbol("http.server.connections");
/// `server[kConnectionsCheckingInterval]`.
pub(super) static CHECKING_INTERVAL: Key = Key::symbol("http.server.connectionsCheckingInterval");
static OPTIMIZE_EMPTY_REQUESTS: Key = Key::symbol("kOptimizeEmptyRequests");
static REQ: Key = Key::name("req");
static STATUS_CODE: Key = Key::name("statusCode");
static STATUS_MESSAGE: Key = Key::name("statusMessage");
static SENT_100: Key = Key::name("_sent100");
static EXPECT_CONTINUE: Key = Key::name("_expect_continue");
static HAS_BODY: Key = Key::name("_hasBody");
static SEND_DATE: Key = Key::name("sendDate");
static CHUNKED_BY_DEFAULT: Key = Key::name("useChunkedEncodingByDefault");
static SHOULD_KEEP_ALIVE: Key = Key::name("shouldKeepAlive");
static HTTP_VERSION_MAJOR: Key = Key::name("httpVersionMajor");
static HTTP_VERSION_MINOR: Key = Key::name("httpVersionMinor");
static HEADER: Key = Key::name("_header");
static HEADER_SENT: Key = Key::name("_headerSent");
static LAST: Key = Key::name("_last");
static KEEP_ALIVE_TIMEOUT_FIELD: Key = Key::name("_keepAliveTimeout");
static MAX_REQUESTS_FIELD: Key = Key::name("_maxRequestsPerSocket");
static ON_PENDING_DATA: Key = Key::name("_onPendingData");
static MAX_REQUESTS_REACHED: Key = Key::name("maxRequestsOnConnectionReached");
static WRITE_RAW: Key = Key::name("_writeRaw");
static STORE_HEADER: Key = Key::name("_storeHeader");
static WRITE_HEAD: Key = Key::name("writeHead");
static SET_HEADER: Key = Key::name("setHeader");
static APPEND_HEADER: Key = Key::name("appendHeader");
static REMOVE_HEADER: Key = Key::name("removeHeader");
static GET_HEADER_NAMES: Key = Key::name("getHeaderNames");
static WRITE_CONTINUE: Key = Key::name("writeContinue");
static WRITE_INFORMATION: Key = Key::name("writeInformation");
static ASSIGN_SOCKET: Key = Key::name("assignSocket");
static DETACH_SOCKET: Key = Key::name("detachSocket");
static FLUSH: Key = Key::name("_flush");
static DUMP: Key = Key::name("_dump");
static CONSUMING: Key = Key::name("_consuming");
static READABLE_ENDED: Key = Key::name("readableEnded");
static RESUME_SCHEDULED: Key = Key::name("resumeScheduled");
static DESTROY_SOON: Key = Key::name("destroySoon");
static WRITABLE_HWM: Key = Key::name("writableHighWaterMark");
static NEED_DRAIN_FIELD: Key = Key::name("needDrain");
static HIGH_WATER_MARK: Key = Key::name("highWaterMark");
static REJECT_OPTION: Key = Key::name("rejectNonStandardBodyWrites");
static MAX_HEADER_SIZE: Key = Key::name("maxHeaderSize");
static INSECURE_HTTP_PARSER: Key = Key::name("insecureHTTPParser");
static REQUEST_TIMEOUT: Key = Key::name("requestTimeout");
static HEADERS_TIMEOUT: Key = Key::name("headersTimeout");
static KEEP_ALIVE_TIMEOUT: Key = Key::name("keepAliveTimeout");
static KEEP_ALIVE_BUFFER: Key = Key::name("keepAliveTimeoutBuffer");
static CHECKING_INTERVAL_FIELD: Key = Key::name("connectionsCheckingInterval");
static REQUIRE_HOST_HEADER: Key = Key::name("requireHostHeader");
static JOIN_DUPLICATE_HEADERS: Key = Key::name("joinDuplicateHeaders");
static SHOULD_UPGRADE: Key = Key::name("shouldUpgradeCallback");
static INCOMING_MESSAGE_OPTION: Key = Key::name("IncomingMessage");
static SERVER_RESPONSE_OPTION: Key = Key::name("ServerResponse");
static OPTIMIZE_OPTION: Key = Key::name("optimizeEmptyRequests");
static UNIQUE_HEADERS_OPTION: Key = Key::name("uniqueHeaders");
static ALLOW_HALF_OPEN: Key = Key::name("allowHalfOpen");
static NO_DELAY: Key = Key::name("noDelay");
static KEEP_ALIVE: Key = Key::name("keepAlive");
static KEEP_ALIVE_DELAY: Key = Key::name("keepAliveInitialDelay");
static HTTP_ALLOW_HALF_OPEN: Key = Key::name("httpAllowHalfOpen");
static TIMEOUT_FIELD: Key = Key::name("timeout");
static MAX_HEADERS_COUNT: Key = Key::name("maxHeadersCount");
static MAX_REQUESTS_PER_SOCKET: Key = Key::name("maxRequestsPerSocket");
static REQUEST: Key = Key::name("request");
static CONNECTION: Key = Key::name("connection");
static LISTENING: Key = Key::name("listening");
static CHECK_CONTINUE: Key = Key::name("checkContinue");
static CHECK_EXPECTATION: Key = Key::name("checkExpectation");
static DROP_REQUEST: Key = Key::name("dropRequest");
static CLIENT_ERROR: Key = Key::name("clientError");
static CONNECT: Key = Key::name("connect");
static UPGRADE_EVENT: Key = Key::name("upgrade");
static RESUME_EVENT: Key = Key::name("resume");
static SOCKET_EVENT: Key = Key::name("socket");
static SET_ENCODING: Key = Key::name("setEncoding");
static READABLE_FLOWING: Key = Key::name("readableFlowing");
static CODE: Key = Key::name("code");
static HOST: Key = Key::name("host");
static EXPECT: Key = Key::name("expect");
static TE: Key = Key::name("te");
static CONTENT_LENGTH: Key = Key::name("content-length");
static TRANSFER_ENCODING: Key = Key::name("transfer-encoding");
static UNREF: Key = Key::name("unref");
static CLOSE_IDLE: Key = Key::name("closeIdleConnections");
static UPGRADE_STREAM: Key = Key::symbol("kUpgradeStream");
static REQUEST_BODY_COMPLETED: Key = Key::name("requestBodyCompleted");

/// The prototype of `net.Server`, whatever implements it.
fn net_server(vm: &mut VmThread) -> PyResult<Value> {
    super::super::export_of(vm, "node:net", "Server")
}

/// Node's `ServerResponse`.
pub(crate) struct ServerResponse;

#[native(js, open, module = "http", extends = OutgoingMessage, fields = [
    "req", "_sent100", "_expect_continue", "_maxRequestsPerSocket", "statusMessage", "statusCode",
])]
impl ServerResponse {
    /// `new ServerResponse(req, options)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, req: Value, options: Value) -> PyResult<()> {
        let this = this.value();
        super::outgoing::init(rt, this, options)?;
        if super::super::str_is(prop(rt, req, &super::METHOD)?, "HEAD") {
            put(rt, this, &HAS_BODY, Value::FALSE)?;
        }
        put(rt, this, &REQ, req)?;
        put(rt, this, &SEND_DATE, Value::TRUE)?;
        put(rt, this, &SENT_100, Value::FALSE)?;
        put(rt, this, &EXPECT_CONTINUE, Value::FALSE)?;
        let major = prop(rt, req, &HTTP_VERSION_MAJOR)?;
        let minor = prop(rt, req, &HTTP_VERSION_MINOR)?;
        if number_of(rt, major)? < 1.0 || number_of(rt, minor)? < 1.0 {
            let headers = prop(rt, req, &super::HEADERS)?;
            let te = prop(rt, headers, &TE)?;
            let chunked = super::value_has_word(rt, te, b"chunked")?;
            put(rt, this, &CHUNKED_BY_DEFAULT, boolean(chunked))?;
            put(rt, this, &SHOULD_KEEP_ALIVE, Value::FALSE)?;
        }
        super::start_perf(rt, this, &super::SERVER_STATISTICS, "serverPerfContext", &[req])
    }

    /// `res._finish()`: the `'http'` entry ends, then everything is handed to the socket.
    #[native(js = "_finish")]
    fn finish(this: This, rt: &mut Rt) -> PyResult<()> {
        static PREFINISH: Key = Key::name("prefinish");
        let this = this.value();
        super::stop_perf(rt, this, &super::SERVER_STATISTICS, "serverResponsePerfDetail", &[this])?;
        emit(rt, this, &PREFINISH, &[]).map(drop)
    }

    /// `res.assignSocket(socket)`.
    fn assign_socket(this: This, rt: &mut Rt, socket: Value) -> PyResult<()> {
        let this = this.value();
        if truthy(rt, socket, &HTTP_MESSAGE)? {
            return Err(throw_http(rt, "ERR_HTTP_SOCKET_ASSIGNED", &[]));
        }
        put(rt, socket, &HTTP_MESSAGE, this)?;
        let listener = ON_RESPONSE_CLOSE.get(rt)?;
        listen(rt, socket, &super::ON, &CLOSE, listener)?;
        put(rt, this, &SOCKET, socket)?;
        emit(rt, this, &SOCKET_EVENT, &[socket])?;
        invoke(rt, this, &FLUSH, &[])?;
        Ok(())
    }

    /// `res.detachSocket(socket)`.
    fn detach_socket(this: This, rt: &mut Rt, socket: Value) -> PyResult<()> {
        let listener = ON_RESPONSE_CLOSE.get(rt)?;
        listen(rt, socket, &super::REMOVE_LISTENER, &CLOSE, listener)?;
        put(rt, socket, &HTTP_MESSAGE, Value::NONE)?;
        put(rt, this.value(), &SOCKET, Value::NONE)
    }

    /// `res.writeInformation(statusCode, headers, cb)`: a 1xx response.
    fn write_information(this: This, rt: &mut Rt, status: Value, headers: Value, callback: Value) -> PyResult<Value> {
        super::helper(rt, "writeInformation", &[this.value(), status, headers, callback])
    }

    /// `res.writeContinue(cb)`.
    fn write_continue(this: This, rt: &mut Rt, callback: Value) -> PyResult<()> {
        let this = this.value();
        write_simple_information(rt, this, 100, callback)?;
        put(rt, this, &SENT_100, Value::TRUE)
    }

    /// `res.writeProcessing(cb)`.
    fn write_processing(this: This, rt: &mut Rt, callback: Value) -> PyResult<()> {
        write_simple_information(rt, this.value(), 102, callback)
    }

    /// `res.writeEarlyHints(hints, cb)`.
    fn write_early_hints(this: This, rt: &mut Rt, hints: Value, callback: Value) -> PyResult<Value> {
        super::helper(rt, "writeEarlyHints", &[this.value(), hints, callback])
    }

    /// `res._implicitHeader()`.
    #[native(js = "_implicitHeader")]
    fn implicit_header(this: This, rt: &mut Rt) -> PyResult<()> {
        let status = prop(rt, this.value(), &STATUS_CODE)?;
        invoke(rt, this.value(), &WRITE_HEAD, &[status]).map(drop)
    }

    /// `res.writeHead(statusCode[, statusMessage][, headers])`.
    #[native(alias = "writeHeader")]
    fn write_head(this: This, rt: &mut Rt, status: Value, reason: Value, headers: Value) -> PyResult<This> {
        write_head(rt, this.value(), status, reason, headers)?;
        Ok(this)
    }

    /// `statusCode = 200` and `statusMessage = undefined` on the prototype.
    #[native(setup)]
    fn setup(rt: &mut Rt, _class: Value, prototype: Value) -> PyResult<()> {
        put(rt, prototype, &STATUS_CODE, int_value(200))?;
        put(rt, prototype, &STATUS_MESSAGE, Value::UNDEFINED)
    }
}

/// `writeInformation(code, null, cb)` for 100 and 102, which need no header handling.
fn write_simple_information(rt: &mut Rt, this: Value, code: i64, callback: Value) -> PyResult<()> {
    if truthy(rt, this, &HEADER)? {
        let action = new_str(rt, "write")?;
        return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
    }
    let writer = prop(rt, this, &WRITE_INFORMATION)?;
    let class = ServerResponse::JS.install(vm_of(rt))?;
    let prototype_key = rt.name(objects::Name::Prototype);
    let prototype = get(rt, class, prototype_key)?;
    if writer != prop(rt, prototype, &WRITE_INFORMATION)? {
        call_this(rt, writer, this, &[int_value(code), Value::NONE, callback])?;
        return Ok(());
    }
    let line = if code == 100 { "HTTP/1.1 100 Continue\r\n\r\n" } else { "HTTP/1.1 102 Processing\r\n\r\n" };
    let line = new_str(rt, line)?;
    let ascii = new_str(rt, "ascii")?;
    invoke(rt, this, &WRITE_RAW, &[line, ascii, callback]).map(drop)
}

/// Node's `writeHead`.
fn write_head(rt: &mut Rt, this: Value, status: Value, reason: Value, headers: Value) -> PyResult<()> {
    if truthy(rt, this, &HEADER)? {
        let action = new_str(rt, "write")?;
        return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
    }
    let code = if status.is_int() { status.as_int() as i32 } else { crate::js_runtime::js_to_int32(rt, status)? };
    if !(100..=999).contains(&code) {
        return Err(throw_http(rt, "ERR_HTTP_INVALID_STATUS_CODE", &[status]));
    }
    let mut obj = headers;
    if reason.is_str() {
        put(rt, this, &STATUS_MESSAGE, reason)?;
    } else {
        if !truthy(rt, this, &STATUS_MESSAGE)? {
            let text = status_text(rt, i64::from(code))?;
            let text = if js_truthy(text) { text } else { new_str(rt, "unknown")? };
            put(rt, this, &STATUS_MESSAGE, text)?;
        }
        if super::super::is_nullish(obj) {
            obj = reason;
        }
    }
    put(rt, this, &STATUS_CODE, int_value(i64::from(code)))?;
    let map = prop(rt, this, &OUT_HEADERS)?;
    let headers = if js_truthy(map) {
        if super::array(rt, obj).is_some() {
            let count = len(rt, obj)?;
            if count % 2 != 0 {
                let label = new_str(rt, "headers")?;
                return Err(throw_http(rt, "ERR_INVALID_ARG_VALUE", &[label, obj]));
            }
            let mut index = 0;
            while index < count {
                let key = super::item(rt, obj, index)?;
                invoke(rt, this, &REMOVE_HEADER, &[key])?;
                index += 2;
            }
            index = 0;
            while index < count {
                let key = super::item(rt, obj, index)?;
                if js_truthy(key) {
                    let value = super::item(rt, obj, index + 1)?;
                    invoke(rt, this, &APPEND_HEADER, &[key, value])?;
                }
                index += 2;
            }
        } else if js_truthy(obj) {
            let keys = crate::js_runtime::own_keys(rt, obj)?.value(rt);
            for index in 0..len(rt, keys)? {
                let key = super::item(rt, keys, index)?;
                if js_truthy(key) {
                    let value = get(rt, obj, key)?;
                    invoke(rt, this, &SET_HEADER, &[key, value])?;
                }
            }
        }
        prop(rt, this, &OUT_HEADERS)?
    } else {
        obj
    };
    let message = prop(rt, this, &STATUS_MESSAGE)?;
    if super::invalid_header_char(rt, message)? {
        let what = new_str(rt, "statusMessage")?;
        return Err(throw_http(rt, "ERR_INVALID_CHAR", &[what]));
    }
    let mut line = format!("HTTP/1.1 {code} ").into_bytes();
    super::push_value(rt, &mut line, message)?;
    line.extend_from_slice(b"\r\n");
    let line = objects::string::from_latin1(rt, &line)?;
    if code == 204 || code == 304 || (100..=199).contains(&code) {
        put(rt, this, &HAS_BODY, Value::FALSE)?;
    }
    if truthy(rt, this, &EXPECT_CONTINUE)? && !truthy(rt, this, &SENT_100)? {
        put(rt, this, &SHOULD_KEEP_ALIVE, Value::FALSE)?;
    }
    invoke(rt, this, &STORE_HEADER, &[line, headers]).map(drop)
}

/// Node's `onServerResponseClose`: a socket's `close` closes its response.
static ON_RESPONSE_CLOSE: Receiver = Receiver::new("onServerResponseClose", on_response_close);

fn on_response_close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let message = prop(rt, arg(args, 0), &HTTP_MESSAGE)?;
    if js_truthy(message) {
        emit_close_nt(rt, message)?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `emitCloseNT(self)`.
fn emit_close_nt(rt: &mut Rt, this: Value) -> PyResult<()> {
    if !truthy(rt, this, &super::CLOSED)? {
        put(rt, this, &super::DESTROYED, Value::TRUE)?;
        put(rt, this, &super::CLOSED, Value::TRUE)?;
        emit(rt, this, &CLOSE, &[])?;
    }
    Ok(())
}

/// `process.nextTick(emitCloseNT, res)`.
static EMIT_CLOSE: Receiver = Receiver::new("emitCloseNT", emit_close_tick);

fn emit_close_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    emit_close_nt(rt, arg(args, 1)).map(|()| Value::UNDEFINED)
}

/// Node's `Server`.
pub(crate) struct Server;

#[native(js, open, module = "http", base = net_server, fields = [
    "maxHeaderSize", "insecureHTTPParser", "requestTimeout", "headersTimeout", "keepAliveTimeout",
    "keepAliveTimeoutBuffer", "connectionsCheckingInterval", "requireHostHeader", "joinDuplicateHeaders",
    "rejectNonStandardBodyWrites", "shouldUpgradeCallback", "httpAllowHalfOpen", "timeout", "maxHeadersCount",
    "maxRequestsPerSocket", "[IncomingMessage]", "[ServerResponse]", "[kOptimizeEmptyRequests]", "[kUniqueHeaders]",
    "[http.server.connections]", "[http.server.connectionsCheckingInterval]",
])]
impl Server {
    /// `new Server(options, requestListener)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value, listener: Value) -> PyResult<Value> {
        let this = this.value();
        let class = Server::JS.install(vm_of(rt))?;
        if !crate::js_runtime::ops_helpers::instance_of(rt, this, class)? {
            return crate::js_runtime::construct(rt, class, &[options, listener]);
        }
        let (options, listener) = if is_callable(rt, options) {
            (super::super::new_object(rt)?, options)
        } else if super::super::is_nullish(options) {
            (super::super::new_object(rt)?, listener)
        } else {
            let name = new_str(rt, "options")?;
            if !options.is_heap() || options.is_str() || is_callable(rt, options) || super::array(rt, options).is_some() {
                super::super::validate(rt, "validateObject", &[options, name])?;
            }
            (options, listener)
        };
        store_options(rt, this, options)?;
        let net_options = super::super::new_object(rt)?;
        put(rt, net_options, &ALLOW_HALF_OPEN, Value::TRUE)?;
        let no_delay = prop(rt, options, &NO_DELAY)?;
        put(rt, net_options, &NO_DELAY, super::or_nullish(no_delay, Value::TRUE))?;
        for key in [&KEEP_ALIVE, &KEEP_ALIVE_DELAY, &HIGH_WATER_MARK] {
            let value = prop(rt, options, key)?;
            put(rt, net_options, key, value)?;
        }
        let base = super::base_of(rt, class)?;
        super::super_init(rt, base, this, &[net_options])?;
        if js_truthy(listener) {
            listen(rt, this, &super::ON, &REQUEST, listener)?;
        }
        put(rt, this, &HTTP_ALLOW_HALF_OPEN, Value::FALSE)?;
        let connection = CONNECTION_LISTENER.get(rt)?;
        listen(rt, this, &super::ON, &CONNECTION, connection)?;
        let tracking = SETUP_TRACKING.get(rt)?;
        listen(rt, this, &super::ON, &LISTENING, tracking)?;
        put(rt, this, &TIMEOUT_FIELD, small(0))?;
        put(rt, this, &MAX_HEADERS_COUNT, Value::NONE)?;
        put(rt, this, &MAX_REQUESTS_PER_SOCKET, small(0))?;
        let unique = prop(rt, options, &UNIQUE_HEADERS_OPTION)?;
        let unique = unique_headers(rt, unique)?;
        put(rt, this, &UNIQUE_HEADERS, unique)?;
        Ok(Value::UNDEFINED)
    }

    /// `server.close(cb)`: idle connections close now, busy ones after their response.
    fn close(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<This> {
        pre_close(rt, this.value())?;
        let class = Server::JS.install(vm_of(rt))?;
        let base = super::base_of(rt, class)?;
        let prototype_key = rt.name(objects::Name::Prototype);
        let prototype = get(rt, base, prototype_key)?;
        let close = prop(rt, prototype, &CLOSE)?;
        call_this(rt, close, this.value(), args)?;
        Ok(this)
    }

    /// `server.closeAllConnections()`.
    fn close_all_connections(this: This, rt: &mut Rt) -> PyResult<()> {
        let list = prop(rt, this.value(), &CONNECTIONS)?;
        let Some(record) = objects::native::get::<ConnectionsList>(&list) else {
            return Ok(());
        };
        let all = record.snapshot(rt, |_| true)?;
        for index in 0..len(rt, all)? {
            let parser = super::item(rt, all, index)?;
            let socket = parser::record(rt, &parser).map_or(Value::NONE, |p| p.socket.get());
            if js_truthy(socket) {
                invoke(rt, socket, &DESTROY, &[])?;
            }
        }
        Ok(())
    }

    /// `server.closeIdleConnections()`.
    fn close_idle_connections(this: This, rt: &mut Rt) -> PyResult<()> {
        close_idle(rt, this.value())
    }

    /// `server.setTimeout(msecs, callback)`.
    fn set_timeout(this: This, rt: &mut Rt, msecs: Value, callback: Value) -> PyResult<This> {
        put(rt, this.value(), &TIMEOUT_FIELD, msecs)?;
        if js_truthy(callback) {
            listen(rt, this.value(), &super::ON, &TIMEOUT, callback)?;
        }
        Ok(this)
    }

    /// `server[Symbol.asyncDispose]()`.
    #[native(js = "[Symbol.asyncDispose]")]
    fn async_dispose(this: This, rt: &mut Rt) -> PyResult<Value> {
        super::helper(rt, "asyncDispose", &[this.value()])
    }

    /// The `[captureRejectionSymbol]` method.
    #[native(setup)]
    fn setup(rt: &mut Rt, _class: Value, prototype: Value) -> PyResult<()> {
        use crate::js_runtime::open_class::define;
        use crate::js_runtime::properties::Descriptor;
        let key = super::CAPTURE_REJECTION.get(rt)?;
        let function = CAPTURE.get(rt)?;
        define(rt, prototype, key, &Descriptor::full_data(function, true, false, true))
    }
}

/// `Server.prototype[captureRejectionSymbol](err, event, ...args)`.
static CAPTURE: Receiver = Receiver::new("captureRejection", capture_rejection);

fn capture_rejection(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = arg(args, 0);
    if super::super::str_is(arg(args, 2), "request") {
        let res = arg(args, 4);
        static HEADERS_SENT: Key = Key::name("headersSent");
        static WRITABLE_ENDED: Key = Key::name("writableEnded");
        if !truthy(rt, res, &HEADERS_SENT)? && !truthy(rt, res, &WRITABLE_ENDED)? {
            let names = invoke(rt, res, &GET_HEADER_NAMES, &[])?;
            for index in 0..len(rt, names)? {
                let name = super::item(rt, names, index)?;
                invoke(rt, res, &REMOVE_HEADER, &[name])?;
            }
            put(rt, res, &STATUS_CODE, int_value(500))?;
            let text = status_text(rt, 500)?;
            invoke(rt, res, &END, &[text])?;
        } else {
            invoke(rt, res, &DESTROY, &[])?;
        }
        return Ok(Value::UNDEFINED);
    }
    let class = Server::JS.install(vm_of(rt))?;
    let base = super::base_of(rt, class)?;
    let prototype_key = rt.name(objects::Name::Prototype);
    let prototype = get(rt, base, prototype_key)?;
    let key = super::CAPTURE_REJECTION.get(rt)?;
    let method = get(rt, prototype, key)?;
    if is_callable(rt, method) {
        call_this(rt, method, this, &args[1..])?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `parseUniqueHeadersOption(headers)`: a `Set` of lowercase names, or null.
fn unique_headers(rt: &mut Rt, headers: Value) -> PyResult<Value> {
    if super::array(rt, headers).is_none() {
        return Ok(Value::NONE);
    }
    super::helper(rt, "uniqueHeaders", &[headers])
}

/// Node's `storeHTTPOptions.call(server, options)`.
fn store_options(rt: &mut Rt, this: Value, options: Value) -> PyResult<()> {
    let integer = |rt: &mut Rt, value: Value, name: &str| -> PyResult<()> {
        if value.is_int() && value.as_int() >= 0 {
            return Ok(());
        }
        let name = new_str(rt, name)?;
        super::super::validate(rt, "validateInteger", &[value, name, small(0)])
    };
    let boolean_option = |rt: &mut Rt, value: Value, name: &str| -> PyResult<()> {
        if value.is_bool() {
            return Ok(());
        }
        let name = new_str(rt, name)?;
        super::super::validate(rt, "validateBoolean", &[value, name])
    };
    let class = prop(rt, options, &INCOMING_MESSAGE_OPTION)?;
    let class = if js_truthy(class) { class } else { super::IncomingMessage::JS.install(vm_of(rt))? };
    put(rt, this, &INCOMING_MESSAGE_KEY, class)?;
    let class = prop(rt, options, &SERVER_RESPONSE_OPTION)?;
    let class = if js_truthy(class) { class } else { ServerResponse::JS.install(vm_of(rt))? };
    put(rt, this, &SERVER_RESPONSE_KEY, class)?;
    let max = prop(rt, options, &MAX_HEADER_SIZE)?;
    if !max.is_undefined() {
        integer(rt, max, "maxHeaderSize")?;
    }
    put(rt, this, &MAX_HEADER_SIZE, max)?;
    let optimize = prop(rt, options, &OPTIMIZE_OPTION)?;
    if !optimize.is_undefined() {
        boolean_option(rt, optimize, "options.optimizeEmptyRequests")?;
    }
    put(rt, this, &OPTIMIZE_EMPTY_REQUESTS, boolean(js_truthy(optimize)))?;
    let insecure = prop(rt, options, &INSECURE_HTTP_PARSER)?;
    if !insecure.is_undefined() {
        boolean_option(rt, insecure, "options.insecureHTTPParser")?;
    }
    put(rt, this, &INSECURE_HTTP_PARSER, insecure)?;
    let request_timeout = prop(rt, options, &REQUEST_TIMEOUT)?;
    let request_timeout = if request_timeout.is_undefined() {
        int_value(300_000)
    } else {
        integer(rt, request_timeout, "requestTimeout")?;
        request_timeout
    };
    put(rt, this, &REQUEST_TIMEOUT, request_timeout)?;
    let headers_timeout = prop(rt, options, &HEADERS_TIMEOUT)?;
    let headers_given = headers_timeout;
    let headers_timeout = if headers_timeout.is_undefined() {
        let request = number_of(rt, request_timeout)?;
        crate::js_runtime::number_value(request.min(60_000.0))
    } else {
        integer(rt, headers_timeout, "headersTimeout")?;
        headers_timeout
    };
    put(rt, this, &HEADERS_TIMEOUT, headers_timeout)?;
    let (request, headers) = (number_of(rt, request_timeout)?, number_of(rt, headers_timeout)?);
    if request > 0.0 && headers > 0.0 && headers > request {
        let name = new_str(rt, "headersTimeout")?;
        let range = new_str(rt, "<= requestTimeout")?;
        return Err(throw_http(rt, "ERR_OUT_OF_RANGE", &[name, range, headers_given]));
    }
    for (key, name, default) in [
        (&KEEP_ALIVE_TIMEOUT, "keepAliveTimeout", 5_000),
        (&KEEP_ALIVE_BUFFER, "keepAliveTimeoutBuffer", 1_000),
        (&CHECKING_INTERVAL_FIELD, "connectionsCheckingInterval", 30_000),
    ] {
        let value = prop(rt, options, key)?;
        let value = if value.is_undefined() {
            int_value(default)
        } else {
            integer(rt, value, name)?;
            value
        };
        put(rt, this, key, value)?;
    }
    let require_host = prop(rt, options, &REQUIRE_HOST_HEADER)?;
    let require_host = if require_host.is_undefined() {
        Value::TRUE
    } else {
        boolean_option(rt, require_host, "options.requireHostHeader")?;
        require_host
    };
    put(rt, this, &REQUIRE_HOST_HEADER, require_host)?;
    let join = prop(rt, options, &JOIN_DUPLICATE_HEADERS)?;
    if !join.is_undefined() {
        boolean_option(rt, join, "options.joinDuplicateHeaders")?;
    }
    put(rt, this, &JOIN_DUPLICATE_HEADERS, join)?;
    let reject = prop(rt, options, &REJECT_OPTION)?;
    let reject = if reject.is_undefined() {
        Value::FALSE
    } else {
        boolean_option(rt, reject, "options.rejectNonStandardBodyWrites")?;
        reject
    };
    put(rt, this, &REJECT_OPTION, reject)?;
    let should_upgrade = prop(rt, options, &SHOULD_UPGRADE)?;
    let should_upgrade = if should_upgrade.is_undefined() {
        DEFAULT_SHOULD_UPGRADE.get(rt)?
    } else {
        if !is_callable(rt, should_upgrade) {
            let name = new_str(rt, "options.shouldUpgradeCallback")?;
            super::super::validate(rt, "validateFunction", &[should_upgrade, name])?;
        }
        should_upgrade
    };
    put(rt, this, &SHOULD_UPGRADE, should_upgrade)
}

/// The default `shouldUpgradeCallback`: `this.listenerCount('upgrade') > 0`.
static DEFAULT_SHOULD_UPGRADE: Receiver = Receiver::new("shouldUpgradeCallback", default_should_upgrade);

fn default_should_upgrade(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(boolean(listener_count(rt, arg(args, 0), &UPGRADE_EVENT)? > 0.0))
}

/// `storeHTTPOptions` for `https.Server`, called with the server as `this`.
pub(super) static STORE_OPTIONS: Receiver = Receiver::new("storeHTTPOptions", store_options_native);

fn store_options_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    store_options(rt, arg(args, 0), arg(args, 1)).map(|()| Value::UNDEFINED)
}

/// Node's `httpServerPreClose(server)`: closes idle connections and stops the connection
/// checks.
pub(super) fn pre_close(rt: &mut Rt, server: Value) -> PyResult<()> {
    invoke(rt, server, &CLOSE_IDLE, &[])?;
    let interval = prop(rt, server, &CHECKING_INTERVAL)?;
    clear_interval(rt, interval)
}

/// `clearInterval(timer)` of the runtime's own timers, which schedule the connection checks.
fn clear_interval(rt: &mut Rt, timer: Value) -> PyResult<()> {
    if js_truthy(timer) {
        crate::js_runtime::host::clear_timer_handle(rt, timer)?;
    }
    Ok(())
}

/// Node's `closeIdleConnections`.
fn close_idle(rt: &mut Rt, server: Value) -> PyResult<()> {
    let list = prop(rt, server, &CONNECTIONS)?;
    let Some(record) = objects::native::get::<ConnectionsList>(&list) else {
        return Ok(());
    };
    let idle = record.snapshot(rt, |parser| !parser.in_message())?;
    for index in 0..len(rt, idle)? {
        let parser = super::item(rt, idle, index)?;
        let socket = parser::record(rt, &parser).map_or(Value::NONE, |p| p.socket.get());
        if !js_truthy(socket) {
            continue;
        }
        let message = prop(rt, socket, &HTTP_MESSAGE)?;
        if js_truthy(message) && !truthy(rt, message, &FINISHED)? {
            continue;
        }
        invoke(rt, socket, &DESTROY, &[])?;
    }
    Ok(())
}

/// Node's `ConnectionsList`: the parsers of a server's connections.
#[native(module = "http", name = "ConnectionsList")]
pub(super) struct ConnectionsList {
    parsers: Value,
}

#[native(js)]
impl ConnectionsList {
    /// `new ConnectionsList()`.
    #[constructor]
    fn new(rt: &mut Rt) -> PyResult<Self> {
        Ok(Self { parsers: list::from_slice(rt, &[])? })
    }

    /// Every connection's parser.
    fn all(&self, rt: &mut Rt) -> PyResult<Value> {
        self.snapshot(rt, |_| true)
    }

    /// The parsers between messages (a new connection's too).
    fn idle(&self, rt: &mut Rt) -> PyResult<Value> {
        self.snapshot(rt, |parser| !parser.in_message())
    }

    /// The parsers in a message.
    fn active(&self, rt: &mut Rt) -> PyResult<Value> {
        self.snapshot(rt, parser::HttpParser::in_message)
    }

    /// The parsers past `headersTimeout` before their head completed, or past
    /// `requestTimeout`, which leave the active list.
    fn expired(&self, rt: &mut Rt, headers_timeout: f64, request_timeout: f64) -> PyResult<Value> {
        let now = now_ms();
        self.snapshot(rt, |parser| {
            let start = parser.message_start.get();
            if start == 0.0 {
                return false;
            }
            let elapsed = now - start;
            let expired = (headers_timeout > 0.0 && !parser.headers_completed.get() && elapsed > headers_timeout)
                || (request_timeout > 0.0 && elapsed > request_timeout);
            if expired {
                // Out of the active list: a connection times out once.
                parser.message_start.set(0.0);
            }
            expired
        })
    }
}

impl ConnectionsList {
    /// A fresh array of the parsers `keep` accepts.
    fn snapshot(&self, rt: &mut Rt, keep: impl Fn(&parser::HttpParser) -> bool) -> PyResult<Value> {
        let items = crate::js_runtime::js_array(rt, self.parsers).expect("an array");
        let out = list::with_capacity(rt, 0)?;
        for index in 0..list::len(items) {
            let parser = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
            if parser::record(rt, &parser).is_some_and(&keep) {
                list::append(rt, out, parser)?;
            }
        }
        Ok(out.value(rt))
    }
}

/// Adds `parser` to the connections list `list`.
///
/// # Errors
/// Allocation failures.
pub(super) fn list_push(rt: &mut Rt, list: Value, parser: Value) -> PyResult<()> {
    if let Some(record) = objects::native::get::<ConnectionsList>(&list) {
        push(rt, record.parsers, parser)?;
    }
    Ok(())
}

/// Removes `parser` from the connections list `list`.
///
/// # Errors
/// What the array operations throw.
pub(super) fn list_remove(rt: &mut Rt, list: Value, parser: Value) -> PyResult<()> {
    if let Some(record) = objects::native::get::<ConnectionsList>(&list) {
        super::remove_item(rt, record.parsers, parser)?;
    }
    Ok(())
}

/// The state Node's `connectionListenerInternal` keeps per connection (its `state`
/// object and the closures bound to it).
#[native(module = "http", name = "ServerConnectionState")]
pub(super) struct ServerState {
    server: Value,
    socket: Value,
    incoming: Value,
    outgoing: Value,
    outgoing_data: Cell<f64>,
    requests_count: Cell<f64>,
    keep_alive_timeout_set: Cell<bool>,
    on_data: Slot,
    on_end: Slot,
    on_close: Slot,
    on_drain: Slot,
}

#[native(js)]
impl ServerState {}

/// The server state record of `value`.
fn state_of(value: &Value) -> &ServerState {
    objects::native::get::<ServerState>(value).expect("a server connection state")
}

/// `server.on('connection', connectionListener)`.
pub(super) static CONNECTION_LISTENER: Receiver = Receiver::new("connectionListener", connection_listener);

fn connection_listener(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    connection_listener_internal(rt, arg(args, 0), arg(args, 1)).map(|()| Value::UNDEFINED)
}

/// Node's `connectionListenerInternal(server, socket)`.
fn connection_listener_internal(rt: &mut Rt, server: Value, socket: Value) -> PyResult<()> {
    put(rt, socket, &SERVER, server)?;
    let timeout = prop(rt, server, &TIMEOUT_FIELD)?;
    if js_truthy(timeout) {
        let set_timeout = prop(rt, socket, &super::SET_TIMEOUT)?;
        if is_callable(rt, set_timeout) {
            call_this(rt, set_timeout, socket, &[timeout])?;
        }
    }
    let on_timeout = SOCKET_ON_TIMEOUT.get(rt)?;
    listen(rt, socket, &super::ON, &TIMEOUT, on_timeout)?;
    let max = prop(rt, server, &MAX_HEADER_SIZE)?;
    let connections = prop(rt, server, &CONNECTIONS)?;
    let lenient = prop(rt, server, &INSECURE_HTTP_PARSER)? == Value::TRUE;
    let parser = parser::alloc(rt, false, max, lenient, connections)?;
    let record = parser::record(rt, &parser).expect("a parser");
    record.socket.set(rt, This::new(parser), socket);
    put(rt, socket, &PARSER, parser)?;
    let max_headers = prop(rt, server, &MAX_HEADERS_COUNT)?;
    if max_headers.is_int() || max_headers.is_float() {
        let pairs = crate::js_runtime::js_to_int32_f64(number_of(rt, max_headers)?).wrapping_shl(1);
        record.max_header_pairs.set(f64::from(pairs));
    }
    let class = ServerState::JS.install(vm_of(rt))?;
    let incoming = new_array(rt)?;
    let outgoing = new_array(rt)?;
    let state = ServerState {
        server,
        socket,
        incoming,
        outgoing,
        outgoing_data: Cell::new(0.0),
        requests_count: Cell::new(0.0),
        keep_alive_timeout_set: Cell::new(false),
        on_data: Slot::new(Value::UNDEFINED),
        on_end: Slot::new(Value::UNDEFINED),
        on_close: Slot::new(Value::UNDEFINED),
        on_drain: Slot::new(Value::UNDEFINED),
    };
    let state = crate::binding::class_alloc(rt, class, state)?;
    let record_state = state_of(&state);
    let owner = This::new(state);
    let on_data = bound(rt, Closure::ServerData, state, parser, Value::UNDEFINED)?;
    record_state.on_data.set(rt, owner, on_data);
    let on_end = bound(rt, Closure::ServerEnd, state, parser, Value::UNDEFINED)?;
    record_state.on_end.set(rt, owner, on_end);
    let on_close = bound(rt, Closure::ServerClose, state, Value::UNDEFINED, Value::UNDEFINED)?;
    record_state.on_close.set(rt, owner, on_close);
    let on_drain = bound(rt, Closure::ServerDrain, state, Value::UNDEFINED, Value::UNDEFINED)?;
    record_state.on_drain.set(rt, owner, on_drain);
    listen(rt, socket, &super::ON, &DATA, on_data)?;
    let on_error = SOCKET_ON_ERROR.get(rt)?;
    listen(rt, socket, &super::ON, &ERROR, on_error)?;
    listen(rt, socket, &super::ON, &END, on_end)?;
    listen(rt, socket, &super::ON, &CLOSE, on_close)?;
    listen(rt, socket, &super::ON, &DRAIN, on_drain)?;
    record.state_record.set(rt, This::new(parser), state);
    let on_resume = ON_SOCKET_RESUME.get(rt)?;
    listen(rt, socket, &super::ON, &RESUME_EVENT, on_resume)?;
    let set_encoding = SOCKET_SET_ENCODING.get(rt)?;
    put(rt, socket, &SET_ENCODING, set_encoding)?;
    put(rt, socket, &PAUSED, Value::FALSE)
}

/// Node's `socketSetEncoding`: a consumed socket's encoding cannot change.
static SOCKET_SET_ENCODING: Receiver = Receiver::new("socketSetEncoding", socket_set_encoding);

fn socket_set_encoding(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Err(throw_http(rt, "ERR_HTTP_SOCKET_ENCODING", &[]))
}

/// Node's `onSocketResume`: a socket the server paused stays paused.
static ON_SOCKET_RESUME: Receiver = Receiver::new("onSocketResume", on_socket_resume);

fn on_socket_resume(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let socket = arg(args, 0);
    if truthy(rt, socket, &PAUSED)? {
        invoke(rt, socket, &super::PAUSE, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `updateOutgoingData(socket, state, delta)`.
///
/// # Errors
/// What the drain handling throws.
pub(super) fn update_outgoing_data(rt: &mut Rt, state: Value, delta: Value) -> PyResult<()> {
    let record = state_of(&state);
    let delta = number_of(rt, delta)?;
    record.outgoing_data.set(record.outgoing_data.get() + delta);
    on_drain(rt, state)
}

/// Node's `socketOnDrain(socket, state)`.
///
/// # Errors
/// What `resume` and the `drain` listeners throw.
pub(super) fn on_drain(rt: &mut Rt, state: Value) -> PyResult<()> {
    let record = state_of(&state);
    let socket = record.socket;
    let hwm = prop(rt, socket, &WRITABLE_HWM)?;
    let need_pause = record.outgoing_data.get() > number_of(rt, hwm)?;
    if truthy(rt, socket, &PAUSED)? && !need_pause {
        put(rt, socket, &PAUSED, Value::FALSE)?;
        invoke(rt, socket, &super::RESUME, &[])?;
    }
    let message = prop(rt, socket, &HTTP_MESSAGE)?;
    if js_truthy(message) && !truthy(rt, message, &FINISHED)? && truthy(rt, message, &NEED_DRAIN)? {
        static WRITABLE_LENGTH: Key = Key::name("writableLength");
        let length = prop(rt, message, &WRITABLE_LENGTH)?;
        if number_of(rt, length)? == 0.0 {
            put(rt, message, &NEED_DRAIN, Value::FALSE)?;
            emit(rt, message, &DRAIN, &[])?;
        }
    }
    Ok(())
}

/// Node's `socketOnTimeout`.
static SOCKET_ON_TIMEOUT: Receiver = Receiver::new("socketOnTimeout", socket_on_timeout);

fn socket_on_timeout(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let socket = arg(args, 0);
    let parser = parser::of_socket(rt, socket)?;
    let req = parser::record(rt, &parser).map_or(Value::NONE, |p| p.incoming.get());
    let req_timeout = js_truthy(req) && !truthy(rt, req, &super::COMPLETE)? && emit(rt, req, &TIMEOUT, &[socket])?;
    let res = prop(rt, socket, &HTTP_MESSAGE)?;
    let res_timeout = js_truthy(res) && emit(rt, res, &TIMEOUT, &[socket])?;
    let server = prop(rt, socket, &SERVER)?;
    let server_timeout = emit(rt, server, &TIMEOUT, &[socket])?;
    if !req_timeout && !res_timeout && !server_timeout {
        invoke(rt, socket, &DESTROY, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `socketOnClose(socket, state)`.
///
/// # Errors
/// What destroying the pending messages throws.
pub(super) fn on_close(rt: &mut Rt, state: Value) -> PyResult<()> {
    let record = state_of(&state);
    let socket = record.socket;
    let parser = parser::of_socket(rt, socket)?;
    free_parser(rt, parser, Value::NONE, socket)?;
    abort(rt, record.incoming)?;
    abort(rt, record.outgoing)
}

/// Node's `freeParser(parser, req, socket)`.
///
/// # Errors
/// What the property writes throw.
pub(super) fn free_parser(rt: &mut Rt, parser: Value, req: Value, socket: Value) -> PyResult<()> {
    if js_truthy(parser) {
        parser::free(rt, parser)?;
    }
    if js_truthy(req) {
        put(rt, req, &PARSER, Value::NONE)?;
    }
    if js_truthy(socket) {
        put(rt, socket, &PARSER, Value::NONE)?;
    }
    Ok(())
}

/// Node's `abortIncoming`/`abortOutgoing`.
fn abort(rt: &mut Rt, messages: Value) -> PyResult<()> {
    while len(rt, messages)? > 0 {
        let message = shift(rt, messages)?;
        let error = super::conn_reset(rt, "aborted")?;
        invoke(rt, message, &DESTROY, &[error])?;
    }
    Ok(())
}

/// Node's `socketOnEnd(server, socket, parser, state)`.
///
/// # Errors
/// What the parser callbacks and socket methods throw.
pub(super) fn on_end(rt: &mut Rt, state: Value, parser: Value) -> PyResult<()> {
    let record = state_of(&state);
    let (server, socket) = (record.server, record.socket);
    if let Some(error) = parser::finish(rt, parser)? {
        return socket_on_error(rt, socket, error);
    }
    if !truthy(rt, server, &HTTP_ALLOW_HALF_OPEN)? {
        invoke(rt, socket, &END, &[])?;
    } else if len(rt, record.outgoing)? > 0 {
        let count = len(rt, record.outgoing)?;
        let last = super::item(rt, record.outgoing, count - 1)?;
        put(rt, last, &LAST, Value::TRUE)?;
    } else if truthy(rt, socket, &HTTP_MESSAGE)? {
        let message = prop(rt, socket, &HTTP_MESSAGE)?;
        put(rt, message, &LAST, Value::TRUE)?;
    } else {
        invoke(rt, socket, &END, &[])?;
    }
    Ok(())
}

/// Node's `socketOnData(server, socket, parser, state, d)`.
///
/// # Errors
/// What the parser callbacks throw.
pub(super) fn on_data(rt: &mut Rt, state: Value, parser: Value, data: Value) -> PyResult<()> {
    let result = parser::run(rt, parser, data)?;
    execute_common(rt, state, parser, result, data)
}

/// Node's `onParserExecuteCommon(server, socket, parser, state, ret, d)`.
fn execute_common(rt: &mut Rt, state: Value, parser: Value, result: Result<usize, Value>, data: Value) -> PyResult<()> {
    let record = state_of(&state);
    let (server, socket) = (record.server, record.socket);
    let parsed = match result {
        Err(error) => {
            static RAW_PACKET: Key = Key::name("rawPacket");
            put(rt, error, &RAW_PACKET, data)?;
            return socket_on_error(rt, socket, error);
        }
        Ok(parsed) => parsed,
    };
    let req = parser::record(rt, &parser).map_or(Value::NONE, |p| p.incoming.get());
    if js_truthy(req) && truthy(rt, req, &super::UPGRADE)? {
        let connect = super::super::str_is(prop(rt, req, &super::METHOD)?, "CONNECT");
        let event = if connect { &CONNECT } else { &UPGRADE_EVENT };
        let complete = truthy(rt, req, &super::COMPLETE)?;
        let stream = if complete {
            for (event, listener) in [
                (&DATA, record.on_data.get()),
                (&END, record.on_end.get()),
                (&CLOSE, record.on_close.get()),
                (&DRAIN, record.on_drain.get()),
            ] {
                listen(rt, socket, &super::REMOVE_LISTENER, event, listener)?;
            }
            let on_error = SOCKET_ON_ERROR.get(rt)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &ERROR, on_error)?;
            let on_timeout = SOCKET_ON_TIMEOUT.get(rt)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &TIMEOUT, on_timeout)?;
            parser::finish(rt, parser)?;
            free_parser(rt, parser, req, socket)?;
            socket
        } else {
            if truthy(rt, socket, &UPGRADE_STREAM)? {
                return Ok(());
            }
            let stream = super::helper(rt, "upgradeStream", &[socket, req])?;
            put(rt, socket, &UPGRADE_STREAM, stream)?;
            stream
        };
        if listener_count(rt, server, event)? > 0.0 {
            static SLICE: Key = Key::name("slice");
            static LENGTH_FIELD: Key = Key::name("length");
            let length = prop(rt, data, &LENGTH_FIELD)?;
            let head = invoke(rt, data, &SLICE, &[small(parsed), length])?;
            let upgrade_stream = prop(rt, socket, &UPGRADE_STREAM)?;
            if complete && js_truthy(upgrade_stream) {
                invoke(rt, upgrade_stream, &REQUEST_BODY_COMPLETED, &[head])?;
            } else {
                put(rt, socket, &READABLE_FLOWING, Value::NONE)?;
                emit(rt, server, event, &[req, stream, head])?;
            }
        } else {
            invoke(rt, socket, &DESTROY, &[])?;
        }
    } else if js_truthy(req) && super::super::str_is(prop(rt, req, &super::METHOD)?, "PRI") {
        invoke(rt, socket, &DESTROY, &[])?;
    }
    Ok(())
}

/// Node's `socketOnError(e)`.
static SOCKET_ON_ERROR: Receiver = Receiver::new("socketOnError", socket_on_error_native);

fn socket_on_error_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    socket_on_error(rt, arg(args, 0), arg(args, 1)).map(|()| Value::UNDEFINED)
}

/// Node's `socketOnError.call(socket, e)`: `clientError`, or a 4xx reply and `destroy`.
fn socket_on_error(rt: &mut Rt, socket: Value, error: Value) -> PyResult<()> {
    let on_error = SOCKET_ON_ERROR.get(rt)?;
    listen(rt, socket, &super::REMOVE_LISTENER, &ERROR, on_error)?;
    let nop = NOOP.get(rt)?;
    let key = super::LISTENER_COUNT.get(rt)?;
    let event = ERROR.get(rt)?;
    let count = super::super::call_method(rt, socket, key, &[event, nop])?;
    if number_of(rt, count)? == 0.0 {
        listen(rt, socket, &super::ON, &ERROR, nop)?;
    }
    let server = prop(rt, socket, &SERVER)?;
    if !emit(rt, server, &CLIENT_ERROR, &[error, socket])? {
        let message = prop(rt, socket, &HTTP_MESSAGE)?;
        if truthy(rt, socket, &WRITABLE)? && (!js_truthy(message) || !truthy(rt, message, &HEADER_SENT)?) {
            let code = prop(rt, error, &CODE)?;
            let response = if super::super::str_is(code, "HPE_HEADER_OVERFLOW") {
                "HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n"
            } else if super::super::str_is(code, "HPE_CHUNK_EXTENSIONS_OVERFLOW") {
                "HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\n\r\n"
            } else if super::super::str_is(code, "ERR_HTTP_REQUEST_TIMEOUT") {
                "HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n"
            };
            let response = new_str(rt, response)?;
            let latin1 = new_str(rt, "latin1")?;
            invoke(rt, socket, &super::WRITE, &[response, latin1])?;
        }
        invoke(rt, socket, &DESTROY, &[error])?;
    }
    Ok(())
}

/// Node's `noop`, the `error` listener left after the first error.
static NOOP: Receiver = Receiver::new("noop", noop);

fn noop(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::UNDEFINED)
}

/// Node's `setupConnectionsTracking`, the server's `listening` listener.
pub(super) static SETUP_TRACKING: Receiver = Receiver::new("setupConnectionsTracking", setup_tracking);

fn setup_tracking(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let server = arg(args, 0);
    if !truthy(rt, server, &CONNECTIONS)? {
        let class = ConnectionsList::JS.install(vm_of(rt))?;
        let list = crate::js_runtime::construct(rt, class, &[])?;
        put(rt, server, &CONNECTIONS, list)?;
    }
    let interval = prop(rt, server, &CHECKING_INTERVAL)?;
    clear_interval(rt, interval)?;
    let check = bound(rt, Closure::CheckConnections, server, Value::UNDEFINED, Value::UNDEFINED)?;
    let every = prop(rt, server, &CHECKING_INTERVAL_FIELD)?;
    // `setInterval(check, every)` on the event loop's own timers (`internal:loop`'s
    // `callLater`, as `node:net`'s socket timeouts), like Bun's native server: loading
    // `node:timers` would load the fake-timer module and replace the global timers.
    let call_later = {
        let module = crate::js_runtime::host::loop_module(vm_of(rt))?;
        let key = crate::js_runtime::name(rt, "callLater")?;
        super::super::get(rt, module, key)?
    };
    let timer = call_this(rt, call_later, Value::UNDEFINED, &[every, check, Value::TRUE])?;
    let timer = invoke(rt, timer, &UNREF, &[])?;
    put(rt, server, &CHECKING_INTERVAL, timer)?;
    Ok(Value::UNDEFINED)
}

/// Node's `checkConnections`: `requestTimeout`/`headersTimeout` expiries answer 408.
///
/// # Errors
/// What `socketOnError` throws.
pub(super) fn check_connections(rt: &mut Rt, server: Value) -> PyResult<()> {
    let headers = prop(rt, server, &HEADERS_TIMEOUT)?;
    let request = prop(rt, server, &REQUEST_TIMEOUT)?;
    let (headers, request) = (number_of(rt, headers)?, number_of(rt, request)?);
    if headers == 0.0 && request == 0.0 {
        return Ok(());
    }
    let list = prop(rt, server, &CONNECTIONS)?;
    let Some(record) = objects::native::get::<ConnectionsList>(&list) else {
        return Ok(());
    };
    let expired = record.expired(rt, headers, request)?;
    for index in 0..len(rt, expired)? {
        let parser = super::item(rt, expired, index)?;
        let socket = parser::record(rt, &parser).map_or(Value::NONE, |p| p.socket.get());
        if js_truthy(socket) {
            let error = http_error(rt, "ERR_HTTP_REQUEST_TIMEOUT", &[])?;
            socket_on_error(rt, socket, error)?;
        }
    }
    Ok(())
}

/// Node's `clearIncoming(req)`: the parser lets go of a request once it has ended.
static CLEAR_INCOMING: Receiver = Receiver::new("clearIncoming", clear_incoming_native);

fn clear_incoming_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    clear_incoming(rt, arg(args, 0)).map(|()| Value::UNDEFINED)
}

fn clear_incoming(rt: &mut Rt, req: Value) -> PyResult<()> {
    let socket = prop(rt, req, &SOCKET)?;
    let parser = parser::of_socket(rt, socket)?;
    let Some(record) = parser::record(rt, &parser) else {
        return Ok(());
    };
    if record.incoming.get() == req {
        if truthy(rt, req, &READABLE_ENDED)? {
            record.incoming.set_immediate(Value::NONE);
        } else {
            let listener = CLEAR_INCOMING.get(rt)?;
            listen(rt, req, &super::ON, &END, listener)?;
        }
    }
    Ok(())
}

/// Node's `resOnFinish(req, res, socket, state, server)`.
///
/// # Errors
/// What the socket and listener calls throw.
pub(super) fn res_on_finish(rt: &mut Rt, req: Value, res: Value, state: Value) -> PyResult<()> {
    let record = state_of(&state);
    let (server, socket) = (record.server, record.socket);
    shift(rt, record.incoming)?;
    if !truthy(rt, req, &CONSUMING)? {
        let readable = prop(rt, req, &super::READABLE_STATE)?;
        if !truthy(rt, readable, &RESUME_SCHEDULED)? {
            invoke(rt, req, &DUMP, &[])?;
        }
    }
    invoke(rt, res, &DETACH_SOCKET, &[socket])?;
    clear_incoming(rt, req)?;
    let tick = EMIT_CLOSE.get(rt)?;
    super::super::next_tick(rt, tick, &[res])?;
    if truthy(rt, res, &LAST)? {
        let destroy_soon = prop(rt, socket, &DESTROY_SOON)?;
        if is_callable(rt, destroy_soon) {
            call_this(rt, destroy_soon, socket, &[])?;
        } else {
            invoke(rt, socket, &END, &[])?;
        }
    } else if len(rt, record.outgoing)? == 0 {
        let timeout = prop(rt, server, &KEEP_ALIVE_TIMEOUT)?;
        let timeout = finite_non_negative(rt, timeout, 0.0)?;
        let buffer = prop(rt, server, &KEEP_ALIVE_BUFFER)?;
        let buffer = finite_non_negative(rt, buffer, 1000.0)?;
        let set_timeout = prop(rt, socket, &super::SET_TIMEOUT)?;
        if timeout != 0.0 && is_callable(rt, set_timeout) {
            call_this(rt, set_timeout, socket, &[crate::js_runtime::number_value(timeout + buffer)])?;
            record.keep_alive_timeout_set.set(true);
        }
    } else {
        let next = shift(rt, record.outgoing)?;
        if js_truthy(next) {
            invoke(rt, next, &ASSIGN_SOCKET, &[socket])?;
        }
    }
    Ok(())
}

/// `NumberIsFinite(value) && value >= 0 ? value : fallback`.
fn finite_non_negative(rt: &mut Rt, value: Value, fallback: f64) -> PyResult<f64> {
    if !(value.is_int() || value.is_float()) {
        return Ok(fallback);
    }
    let value = number_of(rt, value)?;
    Ok(if value.is_finite() && value >= 0.0 { value } else { fallback })
}

/// Node's `parserOnIncoming(server, socket, state, req, keepAlive)`.
///
/// # Errors
/// What the request listeners throw.
pub(super) fn on_incoming(rt: &mut Rt, state: Value, req: Value, keep_alive: bool) -> PyResult<u8> {
    let record = state_of(&state);
    let (server, socket) = (record.server, record.socket);
    if record.keep_alive_timeout_set.get() {
        let timeout = prop(rt, server, &TIMEOUT_FIELD)?;
        let timeout = if js_truthy(timeout) { timeout } else { small(0) };
        invoke(rt, socket, &super::SET_TIMEOUT, &[timeout])?;
        record.keep_alive_timeout_set.set(false);
    }
    if truthy(rt, req, &super::UPGRADE)? {
        let upgrade = if super::super::str_is(prop(rt, req, &super::METHOD)?, "CONNECT") {
            true
        } else {
            let callback = prop(rt, server, &SHOULD_UPGRADE)?;
            js_truthy(call_this(rt, callback, server, &[req])?)
        };
        put(rt, req, &super::UPGRADE, boolean(upgrade))?;
        if upgrade {
            return Ok(0);
        }
    }
    push(rt, record.incoming, req)?;
    if !truthy(rt, socket, &PAUSED)? {
        let writable_state = prop(rt, socket, &super::WRITABLE_STATE)?;
        let need_drain = js_truthy(writable_state) && truthy(rt, writable_state, &NEED_DRAIN_FIELD)?;
        let hwm = prop(rt, socket, &WRITABLE_HWM)?;
        if need_drain || record.outgoing_data.get() >= number_of(rt, hwm)? {
            put(rt, socket, &PAUSED, Value::TRUE)?;
            invoke(rt, socket, &super::PAUSE, &[])?;
        }
    }
    let class = prop(rt, server, &SERVER_RESPONSE_KEY)?;
    let options = super::super::new_object(rt)?;
    let hwm = prop(rt, socket, &WRITABLE_HWM)?;
    put(rt, options, &HIGH_WATER_MARK, hwm)?;
    let reject = prop(rt, server, &REJECT_OPTION)?;
    put(rt, options, &REJECT_OPTION, reject)?;
    let res = crate::js_runtime::construct(rt, class, &[req, options])?;
    let timeout = prop(rt, server, &KEEP_ALIVE_TIMEOUT)?;
    put(rt, res, &KEEP_ALIVE_TIMEOUT_FIELD, timeout)?;
    let max = prop(rt, server, &MAX_REQUESTS_PER_SOCKET)?;
    put(rt, res, &MAX_REQUESTS_FIELD, max)?;
    let pending = bound(rt, Closure::OutgoingData, state, Value::UNDEFINED, Value::UNDEFINED)?;
    put(rt, res, &ON_PENDING_DATA, pending)?;
    put(rt, res, &SHOULD_KEEP_ALIVE, boolean(keep_alive))?;
    let unique = prop(rt, server, &UNIQUE_HEADERS)?;
    put(rt, res, &UNIQUE_HEADERS, unique)?;
    if prop(rt, server, &OPTIMIZE_EMPTY_REQUESTS)? == Value::TRUE {
        let headers = prop(rt, req, &super::HEADERS)?;
        let content_length = prop(rt, headers, &CONTENT_LENGTH)?;
        let transfer_encoding = prop(rt, headers, &TRANSFER_ENCODING)?;
        if content_length.is_undefined() && transfer_encoding.is_undefined() {
            static DUMP_AND_CLOSE: Key = Key::name("_dumpAndCloseReadable");
            static READ: Key = Key::name("_read");
            invoke(rt, req, &DUMP_AND_CLOSE, &[])?;
            invoke(rt, req, &READ, &[])?;
        }
    }
    if truthy(rt, socket, &HTTP_MESSAGE)? {
        push(rt, record.outgoing, res)?;
    } else {
        invoke(rt, res, &ASSIGN_SOCKET, &[socket])?;
    }
    let finish = bound(rt, Closure::ResponseFinish, req, res, state)?;
    listen(rt, res, &super::ON, &FINISH, finish)?;
    let mut handled = false;
    let major = prop(rt, req, &HTTP_VERSION_MAJOR)?;
    let minor = prop(rt, req, &HTTP_VERSION_MINOR)?;
    if super::super::number_is(major, 1) && super::super::number_is(minor, 1) {
        if truthy(rt, server, &REQUIRE_HOST_HEADER)? {
            let headers = prop(rt, req, &super::HEADERS)?;
            if prop(rt, headers, &HOST)?.is_undefined() {
                let close = new_str(rt, "Connection")?;
                let value = new_str(rt, "close")?;
                let pair = list::from_slice(rt, &[close, value])?;
                invoke(rt, res, &WRITE_HEAD, &[int_value(400), pair])?;
                invoke(rt, res, &END, &[])?;
                return Ok(0);
            }
        }
        let max = prop(rt, server, &MAX_REQUESTS_PER_SOCKET)?;
        let limited = (max.is_int() || max.is_float()) && number_of(rt, max)? > 0.0;
        if limited {
            record.requests_count.set(record.requests_count.get() + 1.0);
            let max = number_of(rt, max)?;
            put(rt, res, &MAX_REQUESTS_REACHED, boolean(max <= record.requests_count.get()))?;
        }
        if limited && number_of(rt, max)? < record.requests_count.get() {
            handled = true;
            emit(rt, server, &DROP_REQUEST, &[req, socket])?;
            invoke(rt, res, &WRITE_HEAD, &[int_value(503)])?;
            invoke(rt, res, &END, &[])?;
        } else {
            let headers = prop(rt, req, &super::HEADERS)?;
            let expect = prop(rt, headers, &EXPECT)?;
            if !expect.is_undefined() {
                handled = true;
                if super::value_has_word(rt, expect, b"100-continue")? {
                    put(rt, res, &EXPECT_CONTINUE, Value::TRUE)?;
                    if listener_count(rt, server, &CHECK_CONTINUE)? > 0.0 {
                        emit(rt, server, &CHECK_CONTINUE, &[req, res])?;
                    } else {
                        invoke(rt, res, &WRITE_CONTINUE, &[])?;
                        emit(rt, server, &REQUEST, &[req, res])?;
                    }
                } else if listener_count(rt, server, &CHECK_EXPECTATION)? > 0.0 {
                    emit(rt, server, &CHECK_EXPECTATION, &[req, res])?;
                } else {
                    invoke(rt, res, &WRITE_HEAD, &[int_value(417)])?;
                    invoke(rt, res, &END, &[])?;
                }
            }
        }
    }
    if !handled {
        emit(rt, server, &REQUEST, &[req, res])?;
    }
    Ok(0)
}

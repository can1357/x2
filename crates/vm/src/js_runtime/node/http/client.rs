//! `ClientRequest`, ported from Node v26's `lib/_http_client.js`: request options, the
//! socket from the agent (or `createConnection`), the response parser and the socket's
//! return to the agent's pool once request and response are both done.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, PyResult, Rt};

use super::{
    CLOSE, Closure, DATA, DESTROY, DRAIN, END, ERROR, FINISH, FINISHED, HAD_ERROR, HTTP_MESSAGE, Key, NEED_DRAIN,
    OUT_HEADERS, OutgoingMessage, PARSER, Receiver, SOCKET, TIMEOUT, WRITABLE, boolean, bound, emit, get,
    invoke, len, listen, listener_count, number_of, parser, prop, put, small, throw_http, truthy,
};
use crate::binding::{This, native};
use crate::js_runtime::{arg, call_this, int_value, is_callable, js_truthy, new_str, vm_of};

static PATH_KEY: Key = Key::symbol("kPath");
static ERROR_KEY: Key = Key::symbol("kError");
static AGENT: Key = Key::name("agent");
static DEFAULT_AGENT: Key = Key::name("_defaultAgent");
static GLOBAL_AGENT: Key = Key::name("globalAgent");
static CONSTRUCTOR: Key = Key::name("constructor");
static CREATE_CONNECTION: Key = Key::name("createConnection");
static ADD_REQUEST: Key = Key::name("addRequest");
static PROTOCOL: Key = Key::name("protocol");
static PATH: Key = Key::name("path");
static DEFAULT_PORT: Key = Key::name("defaultPort");
static PORT: Key = Key::name("port");
static HOST: Key = Key::name("host");
static HOSTNAME: Key = Key::name("hostname");
static SET_HOST: Key = Key::name("setHost");
static SET_DEFAULT_HEADERS: Key = Key::name("setDefaultHeaders");
static REMOVED_CONNECTION: Key = Key::name("_removedConnection");
static REMOVED_CONT_LEN: Key = Key::name("_removedContLen");
static REMOVED_TE: Key = Key::name("_removedTE");
static SOCKET_PATH: Key = Key::name("socketPath");
static TIMEOUT_FIELD: Key = Key::name("timeout");
static SIGNAL: Key = Key::name("signal");
static METHOD_OPTION: Key = Key::name("method");
static MAX_HEADER_SIZE: Key = Key::name("maxHeaderSize");
static INSECURE_HTTP_PARSER: Key = Key::name("insecureHTTPParser");
static JOIN_DUPLICATE_HEADERS: Key = Key::name("joinDuplicateHeaders");
static CHUNKED_BY_DEFAULT: Key = Key::name("useChunkedEncodingByDefault");
static ENDED: Key = Key::name("_ended");
static RES: Key = Key::name("res");
static ABORTED: Key = Key::name("aborted");
static TIMEOUT_CB: Key = Key::name("timeoutCb");
static UPGRADE_OR_CONNECT: Key = Key::name("upgradeOrConnect");
static MAX_HEADERS_COUNT: Key = Key::name("maxHeadersCount");
static REUSED_SOCKET: Key = Key::name("reusedSocket");
static KEEP_ALIVE: Key = Key::name("keepAlive");
static MAX_SOCKETS: Key = Key::name("maxSockets");
static LAST: Key = Key::name("_last");
static SHOULD_KEEP_ALIVE: Key = Key::name("shouldKeepAlive");
static HEADERS_OPTION: Key = Key::name("headers");
static AUTH: Key = Key::name("auth");
static UNIQUE_HEADERS_OPTION: Key = Key::name("uniqueHeaders");
static HEADER: Key = Key::name("_header");
static OUTPUT_DATA: Key = Key::name("outputData");
static STATUS_CODE: Key = Key::name("statusCode");
static STATUS_MESSAGE: Key = Key::name("statusMessage");
static HTTP_VERSION: Key = Key::name("httpVersion");
static HTTP_VERSION_MAJOR: Key = Key::name("httpVersionMajor");
static HTTP_VERSION_MINOR: Key = Key::name("httpVersionMinor");
static RAW_HEADERS: Key = Key::name("rawHeaders");
static REQ: Key = Key::name("req");
static WRITABLE_FINISHED: Key = Key::name("writableFinished");
static CONNECTING: Key = Key::name("connecting");
static READABLE_FLOWING: Key = Key::name("readableFlowing");
static CODE: Key = Key::name("code");
static HREF: Key = Key::name("href");
static PATHNAME: Key = Key::name("pathname");
static SEARCH: Key = Key::name("search");
static HASH: Key = Key::name("hash");
static SET_HEADER: Key = Key::name("setHeader");
static GET_HEADER: Key = Key::name("getHeader");
static STORE_HEADER: Key = Key::name("_storeHeader");
static ON_SOCKET: Key = Key::name("onSocket");
static FLUSH: Key = Key::name("_flush");
static DESTROY_SOON: Key = Key::name("destroySoon");
static SET_TIMEOUT: Key = Key::name("setTimeout");
static PREFINISH: Key = Key::name("prefinish");
static RESPONSE: Key = Key::name("response");
static CONTINUE: Key = Key::name("continue");
static INFORMATION: Key = Key::name("information");
static CONNECT: Key = Key::name("connect");
static UPGRADE_EVENT: Key = Key::name("upgrade");
static SOCKET_EVENT: Key = Key::name("socket");
static FREE: Key = Key::name("free");
static AGENT_REMOVE: Key = Key::name("agentRemove");
static ABORT: Key = Key::name("abort");
static DUMP: Key = Key::name("_dump");
static SLICE: Key = Key::name("slice");
static LENGTH: Key = Key::name("length");

/// Node's `ClientRequest`.
pub(crate) struct ClientRequest;

#[native(js, open, module = "http", extends = OutgoingMessage, fields = [
    "agent", "socketPath", "timeout", "method", "maxHeaderSize", "insecureHTTPParser", "joinDuplicateHeaders",
    "_ended", "res", "aborted", "timeoutCb", "upgradeOrConnect", "parser", "maxHeadersCount", "reusedSocket",
    "host", "protocol", "[kPath]", "[requestOptions]",
])]
impl ClientRequest {
    /// `new ClientRequest(url[, options][, cb])`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, input: Value, options: Value, callback: Value) -> PyResult<()> {
        init(rt, this.value(), input, options, callback)
    }

    /// `req.path`.
    #[getter]
    #[native(enumerable)]
    fn path(this: This, rt: &mut Rt) -> PyResult<Value> {
        prop(rt, this.value(), &PATH_KEY)
    }

    #[setter]
    fn set_path(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        let path = super::js_to_string(rt, value)?;
        check_path(rt, path)?;
        put(rt, this.value(), &PATH_KEY, path)
    }

    /// `req._finish()`: everything is handed to the socket; the `'http'` entry starts.
    #[native(js = "_finish")]
    fn finish(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        emit(rt, this, &PREFINISH, &[])?;
        super::start_perf(rt, this, &super::CLIENT_STATISTICS, "clientPerfContext", &[this])
    }

    /// `req._implicitHeader()`: `<METHOD> <path> HTTP/1.1`.
    #[native(js = "_implicitHeader")]
    fn implicit_header(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        if truthy(rt, this, &HEADER)? {
            let action = new_str(rt, "render")?;
            return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
        }
        store_request_head(rt, this)
    }

    /// `req.abort()` (deprecated): `abort` next tick, then `destroy()`.
    fn abort(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        if truthy(rt, this, &ABORTED)? {
            return Ok(());
        }
        put(rt, this, &ABORTED, Value::TRUE)?;
        let tick = EMIT_ABORT.get(rt)?;
        super::super::next_tick(rt, tick, &[this])?;
        invoke(rt, this, &DESTROY, &[]).map(drop)
    }

    /// `req.destroy(err)`.
    fn destroy(this: This, rt: &mut Rt, error: Value) -> PyResult<This> {
        let me = this.value();
        if truthy(rt, me, &super::DESTROYED)? {
            return Ok(this);
        }
        put(rt, me, &super::DESTROYED, Value::TRUE)?;
        let res = prop(rt, me, &RES)?;
        if js_truthy(res) {
            invoke(rt, res, &DUMP, &[])?;
        }
        put(rt, me, &ERROR_KEY, error)?;
        let socket = prop(rt, me, &SOCKET)?;
        if !super::super::is_nullish(socket) {
            invoke(rt, socket, &DESTROY, &[error])?;
        }
        Ok(this)
    }

    /// `req.onSocket(socket, err)`.
    fn on_socket(this: This, rt: &mut Rt, socket: Value, error: Value) -> PyResult<()> {
        let this = this.value();
        if js_truthy(socket) && !js_truthy(error) {
            put(rt, socket, &HTTP_MESSAGE, this)?;
            let listener = SOCKET_ERROR.get(rt)?;
            listen(rt, socket, &super::ON, &ERROR, listener)?;
        }
        let tick = ON_SOCKET_NT.get(rt)?;
        super::super::next_tick(rt, tick, &[this, socket, error])
    }

    /// `req._deferToConnect(method, args)`: calls a socket method once it is connected.
    #[native(js = "_deferToConnect")]
    fn defer_to_connect(this: This, rt: &mut Rt, method: Value, args: Value) -> PyResult<()> {
        let this = this.value();
        let socket = prop(rt, this, &SOCKET)?;
        if !js_truthy(socket) {
            let listener = bound(rt, Closure::DeferToConnect, this, method, args)?;
            return listen(rt, this, &super::ONCE, &SOCKET_EVENT, listener);
        }
        defer_on_socket(rt, this, method, args)
    }

    /// `req.setTimeout(msecs, callback)`.
    fn set_timeout(this: This, rt: &mut Rt, msecs: Value, callback: Value) -> PyResult<This> {
        let me = this.value();
        if truthy(rt, me, &ENDED)? {
            return Ok(this);
        }
        listen_socket_timeout(rt, me)?;
        let label = new_str(rt, "msecs")?;
        let msecs = super::helper(rt, "timerDuration", &[msecs, label])?;
        if js_truthy(callback) {
            listen(rt, me, &super::ONCE, &TIMEOUT, callback)?;
        }
        let socket = prop(rt, me, &SOCKET)?;
        if js_truthy(socket) {
            set_socket_timeout(rt, socket, msecs)?;
        } else {
            let listener = bound(rt, Closure::ConnectTimeout, Value::UNDEFINED, msecs, Value::UNDEFINED)?;
            listen(rt, me, &super::ONCE, &SOCKET_EVENT, listener)?;
        }
        Ok(this)
    }

    /// `req.setNoDelay(noDelay)`.
    fn set_no_delay(this: This, rt: &mut Rt, no_delay: Value) -> PyResult<()> {
        let method = new_str(rt, "setNoDelay")?;
        let args = objects::list::from_slice(rt, &[no_delay])?;
        Self::defer_to_connect(this, rt, method, args)
    }

    /// `req.setSocketKeepAlive(enable, initialDelay)`.
    fn set_socket_keep_alive(this: This, rt: &mut Rt, enable: Value, delay: Value) -> PyResult<()> {
        let method = new_str(rt, "setKeepAlive")?;
        let args = objects::list::from_slice(rt, &[enable, delay])?;
        Self::defer_to_connect(this, rt, method, args)
    }

    /// `req.clearTimeout(cb)`.
    fn clear_timeout(this: This, rt: &mut Rt, callback: Value) -> PyResult<()> {
        invoke(rt, this.value(), &SET_TIMEOUT, &[small(0), callback]).map(drop)
    }
}

/// `INVALID_PATH_REGEX.test(path)` throws `ERR_UNESCAPED_CHARACTERS`.
fn check_path(rt: &mut Rt, path: Value) -> PyResult<()> {
    let text = Gc::<Str>::exact(path).expect("a string");
    if string::code_points(text).any(|point| !(0x21..=0xff).contains(&point)) {
        let what = new_str(rt, "Request path")?;
        return Err(throw_http(rt, "ERR_UNESCAPED_CHARACTERS", &[what]));
    }
    Ok(())
}

/// `this._storeHeader(this.method + ' ' + this.path + ' HTTP/1.1\r\n', this[kOutHeaders])`.
fn store_request_head(rt: &mut Rt, this: Value) -> PyResult<()> {
    let line = request_line(rt, this)?;
    let headers = prop(rt, this, &OUT_HEADERS)?;
    invoke(rt, this, &STORE_HEADER, &[line, headers]).map(drop)
}

/// `this.method + ' ' + this.path + ' HTTP/1.1\r\n'`.
fn request_line(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let method = prop(rt, this, &super::METHOD)?;
    let path = prop(rt, this, &PATH)?;
    let space = new_str(rt, " ")?;
    let line = super::concat(rt, method, space)?;
    let line = super::concat(rt, line, path)?;
    let tail = new_str(rt, " HTTP/1.1\r\n")?;
    super::concat(rt, line, tail)
}

/// Node's `isURL(value)`.
fn is_url(rt: &mut Rt, value: Value) -> PyResult<bool> {
    static PATH_FIELD: Key = Key::name("path");
    if !value.is_heap() || value.is_str() {
        return Ok(false);
    }
    Ok(truthy(rt, value, &HREF)?
        && truthy(rt, value, &PROTOCOL)?
        && prop(rt, value, &AUTH)?.is_undefined()
        && prop(rt, value, &PATH_FIELD)?.is_undefined())
}

/// `urlToHttpOptions(new URL(input))`, built directly for a URL already in its canonical
/// `http://host:port/path` form. The flag is true only for an unexposed
/// null-prototype dictionary allocated by this function.
fn url_options(rt: &mut Rt, input: Value) -> PyResult<(Value, bool)> {
    let text = Gc::<Str>::exact(input).expect("a string");
    let parts = string::narrow_units(&text).and_then(super::parse::simple_http_url_parts);
    let Some((host_end, path_start, port)) = parts else {
        return super::helper(rt, "urlOptions", &[input]).map(|object| (object, false));
    };
    let private = !rt.heap().alloc_observed();
    let options = super::super::new_null_object(rt)?;
    let protocol = crate::js_runtime::name(rt, "http:")?;
    put(rt, options, &PROTOCOL, protocol)?;
    let hostname = string::substring(rt, text, 7, host_end)?;
    put(rt, options, &HOSTNAME, hostname)?;
    let empty = rt.shared().consts.empty_str;
    put(rt, options, &HASH, empty)?;
    put(rt, options, &SEARCH, empty)?;
    let pathname = string::substring(rt, text, path_start, string::len(text))?;
    put(rt, options, &PATHNAME, pathname)?;
    put(rt, options, &PATH, pathname)?;
    put(rt, options, &HREF, input)?;
    put(rt, options, &PORT, int_value(i64::from(port)))?;
    Ok((options, private))
}

/// Node's `ClientRequest(input, options, cb)` on `this`.
fn init(rt: &mut Rt, this: Value, input: Value, options: Value, callback: Value) -> PyResult<()> {
    super::outgoing::init(rt, this, Value::UNDEFINED)?;
    let (mut input, mut options, mut callback) = (input, options, callback);
    let mut private = false;
    if input.is_str() {
        (input, private) = url_options(rt, input)?;
    } else if is_url(rt, input)? {
        input = super::helper(rt, "urlToHttpOptions", &[input])?;
    } else {
        callback = options;
        options = input;
        input = Value::NONE;
    }
    if is_callable(rt, options) {
        callback = options;
        options = if js_truthy(input) { input } else { super::super::new_object(rt)? };
    } else {
        // A canonical URL was just decoded into a private null-prototype
        // object. No user has seen it: add the option fields in spread order.
        let merged = if private { input } else {
            private = !rt.heap().alloc_observed();
            let merged = super::super::new_null_object(rt)?;
            super::spread(rt, merged, input)?;
            merged
        };
        super::spread(rt, merged, options)?;
        options = merged;
    }
    let mut agent = prop(rt, options, &AGENT)?;
    let mut default_agent = prop(rt, options, &DEFAULT_AGENT)?;
    if !js_truthy(default_agent) {
        let class = super::Agent::JS.install(vm_of(rt))?;
        default_agent = prop(rt, class, &GLOBAL_AGENT)?;
    }
    if agent == Value::FALSE {
        let class = prop(rt, default_agent, &CONSTRUCTOR)?;
        agent = crate::js_runtime::construct(rt, class, &[])?;
    } else if super::super::is_nullish(agent) {
        let create = prop(rt, options, &CREATE_CONNECTION)?;
        if !is_callable(rt, create) {
            agent = default_agent;
        }
    } else if !super::agent::is_agent(rt, agent)? {
        let name = new_str(rt, "options.agent")?;
        return Err(throw_http(rt, "ERR_INVALID_ARG_TYPE_AGENT", &[name, agent]));
    }
    put(rt, this, &AGENT, agent)?;
    let protocol = prop(rt, options, &PROTOCOL)?;
    let default_protocol = prop(rt, default_agent, &PROTOCOL)?;
    let protocol = if js_truthy(protocol) { protocol } else { default_protocol };
    let mut expected = default_protocol;
    if js_truthy(agent) {
        let own = prop(rt, agent, &PROTOCOL)?;
        if js_truthy(own) {
            expected = own;
        }
    }
    let path_option = prop(rt, options, &PATH)?;
    if js_truthy(path_option) {
        let path = super::js_to_string(rt, path_option)?;
        check_path(rt, path)?;
    }
    if !crate::js_runtime::js_strict_eq(protocol, expected) {
        return Err(throw_http(rt, "ERR_INVALID_PROTOCOL", &[protocol, expected]));
    }
    let mut default_port = prop(rt, options, &DEFAULT_PORT)?;
    if !js_truthy(default_port) && js_truthy(agent) {
        default_port = prop(rt, agent, &DEFAULT_PORT)?;
    }
    // From here only port, host and signal are changed, each after its final
    // read. Never mutate a caller's options or the result of a user-visible helper.
    let without_signal = if private { options } else {
        let copy = super::super::new_null_object(rt)?;
        super::spread(rt, copy, options)?;
        copy
    };
    let mut port = prop(rt, options, &PORT)?;
    if !js_truthy(port) {
        port = if js_truthy(default_port) { default_port } else { int_value(80) };
    }
    put(rt, without_signal, &PORT, port)?;
    let hostname = prop(rt, options, &HOSTNAME)?;
    let host = prop(rt, options, &HOST)?;
    let host = if js_truthy(validate_host(rt, hostname, "hostname")?) {
        hostname
    } else if js_truthy(validate_host(rt, host, "host")?) {
        host
    } else {
        new_str(rt, "localhost")?
    };
    put(rt, without_signal, &HOST, host)?;
    let set_host = prop(rt, options, &SET_HOST)?;
    let set_defaults = prop(rt, options, &SET_DEFAULT_HEADERS)?;
    let set_host = if set_host.is_undefined() { set_defaults != Value::FALSE } else { js_truthy(set_host) };
    let removed = boolean(set_defaults == Value::FALSE);
    put(rt, this, &REMOVED_CONNECTION, removed)?;
    put(rt, this, &REMOVED_CONT_LEN, removed)?;
    put(rt, this, &REMOVED_TE, removed)?;
    let socket_path = prop(rt, options, &SOCKET_PATH)?;
    put(rt, this, &SOCKET_PATH, socket_path)?;
    let timeout = prop(rt, options, &TIMEOUT_FIELD)?;
    if !timeout.is_undefined() {
        let label = new_str(rt, "timeout")?;
        let timeout = super::helper(rt, "timerDuration", &[timeout, label])?;
        put(rt, this, &TIMEOUT_FIELD, timeout)?;
    }
    let signal = prop(rt, options, &SIGNAL)?;
    if js_truthy(signal) {
        super::helper(rt, "addAbortSignal", &[signal, this])?;
        let key = SIGNAL.get(rt)?;
        super::super::delete(rt, without_signal, key)?;
    }
    let mut method = prop(rt, options, &METHOD_OPTION)?;
    if !super::super::is_nullish(method) && !method.is_str() {
        let label = new_str(rt, "options.method")?;
        super::super::validate(rt, "validateString", &[method, label])?;
    }
    if js_truthy(method) {
        if !Gc::<Str>::exact(method).is_some_and(super::parse::is_http_token) {
            let label = new_str(rt, "Method")?;
            return Err(throw_http(rt, "ERR_INVALID_HTTP_TOKEN", &[label, method]));
        }
        method = upper(rt, method)?;
    } else {
        method = crate::js_runtime::name(rt, "GET")?;
    }
    put(rt, this, &super::METHOD, method)?;
    let max = prop(rt, options, &MAX_HEADER_SIZE)?;
    if !max.is_undefined() && !(max.is_int() && max.as_int() >= 0) {
        let label = new_str(rt, "maxHeaderSize")?;
        super::super::validate(rt, "validateInteger", &[max, label, small(0)])?;
    }
    put(rt, this, &MAX_HEADER_SIZE, max)?;
    let insecure = prop(rt, options, &INSECURE_HTTP_PARSER)?;
    if !insecure.is_undefined() && !insecure.is_bool() {
        let label = new_str(rt, "options.insecureHTTPParser")?;
        super::super::validate(rt, "validateBoolean", &[insecure, label])?;
    }
    put(rt, this, &INSECURE_HTTP_PARSER, insecure)?;
    let join = prop(rt, options, &JOIN_DUPLICATE_HEADERS)?;
    if !join.is_undefined() && !join.is_bool() {
        let label = new_str(rt, "options.joinDuplicateHeaders")?;
        super::super::validate(rt, "validateBoolean", &[join, label])?;
    }
    put(rt, this, &JOIN_DUPLICATE_HEADERS, join)?;
    let path = if js_truthy(path_option) { path_option } else { new_str(rt, "/")? };
    put(rt, this, &PATH_KEY, path)?;
    if js_truthy(callback) {
        listen(rt, this, &super::ONCE, &RESPONSE, callback)?;
    }
    let bodiless = ["GET", "HEAD", "DELETE", "OPTIONS", "TRACE", "CONNECT"].iter().any(|name| super::super::str_is(method, name));
    put(rt, this, &CHUNKED_BY_DEFAULT, boolean(!bodiless))?;
    put(rt, this, &ENDED, Value::FALSE)?;
    put(rt, this, &RES, Value::NONE)?;
    put(rt, this, &ABORTED, Value::FALSE)?;
    put(rt, this, &TIMEOUT_CB, Value::NONE)?;
    put(rt, this, &UPGRADE_OR_CONNECT, Value::FALSE)?;
    put(rt, this, &PARSER, Value::NONE)?;
    put(rt, this, &MAX_HEADERS_COUNT, Value::NONE)?;
    put(rt, this, &REUSED_SOCKET, Value::FALSE)?;
    put(rt, this, &HOST, host)?;
    put(rt, this, &PROTOCOL, protocol)?;
    if js_truthy(agent) {
        let max_sockets = prop(rt, agent, &MAX_SOCKETS)?;
        let finite = (max_sockets.is_int() || max_sockets.is_float()) && number_of(rt, max_sockets)?.is_finite();
        if !truthy(rt, agent, &KEEP_ALIVE)? && !finite {
            put(rt, this, &LAST, Value::TRUE)?;
            put(rt, this, &SHOULD_KEEP_ALIVE, Value::FALSE)?;
        } else {
            put(rt, this, &LAST, Value::FALSE)?;
            put(rt, this, &SHOULD_KEEP_ALIVE, Value::TRUE)?;
        }
    }
    let headers = prop(rt, options, &HEADERS_OPTION)?;
    if super::array(rt, headers).is_none() {
        if js_truthy(headers) {
            let keys = crate::js_runtime::own_keys(rt, headers)?.value(rt);
            for index in 0..len(rt, keys)? {
                let key = super::item(rt, keys, index)?;
                let value = get(rt, headers, key)?;
                invoke(rt, this, &SET_HEADER, &[key, value])?;
            }
        }
        let name = new_str(rt, "host")?;
        if js_truthy(host) && !js_truthy(invoke(rt, this, &GET_HEADER, &[name])?) && set_host {
            let header = host_header(rt, host, port, default_port)?;
            let name = new_str(rt, "Host")?;
            invoke(rt, this, &SET_HEADER, &[name, header])?;
        }
        let auth = prop(rt, options, &AUTH)?;
        let name = new_str(rt, "Authorization")?;
        if js_truthy(auth) && !js_truthy(invoke(rt, this, &GET_HEADER, &[name])?) {
            let text = super::text_of(rt, auth)?;
            let bytes = crate::js_runtime::buffers::utf8_of(rt, text)?;
            let encoded = crate::js_runtime::buffers::base64_text(rt, &bytes)?;
            let basic = new_str(rt, "Basic ")?;
            let value = super::concat(rt, basic, encoded)?;
            invoke(rt, this, &SET_HEADER, &[name, value])?;
        }
        let expect = new_str(rt, "expect")?;
        if js_truthy(invoke(rt, this, &GET_HEADER, &[expect])?) {
            if truthy(rt, this, &HEADER)? {
                let action = new_str(rt, "render")?;
                return Err(throw_http(rt, "ERR_HTTP_HEADERS_SENT", &[action]));
            }
            store_request_head(rt, this)?;
        }
    } else {
        let line = request_line(rt, this)?;
        invoke(rt, this, &STORE_HEADER, &[line, headers])?;
    }
    let unique = prop(rt, options, &UNIQUE_HEADERS_OPTION)?;
    let unique = if super::array(rt, unique).is_some() { super::helper(rt, "uniqueHeaders", &[unique])? } else { Value::NONE };
    put(rt, this, &super::UNIQUE_HEADERS, unique)?;
    if js_truthy(agent) {
        return invoke(rt, agent, &ADD_REQUEST, &[this, without_signal]).map(drop);
    }
    put(rt, this, &LAST, Value::TRUE)?;
    put(rt, this, &SHOULD_KEEP_ALIVE, Value::FALSE)?;
    let mut opts = without_signal;
    let path = prop(rt, opts, &PATH)?;
    let socket_path = prop(rt, opts, &SOCKET_PATH)?;
    if js_truthy(path) || js_truthy(socket_path) {
        let copy = super::super::new_object(rt)?;
        super::spread(rt, copy, opts)?;
        opts = copy;
        if js_truthy(socket_path) {
            put(rt, opts, &PATH, socket_path)?;
        } else if js_truthy(path) {
            put(rt, opts, &PATH, Value::UNDEFINED)?;
        }
    }
    let create = prop(rt, opts, &CREATE_CONNECTION)?;
    if is_callable(rt, create) {
        let oncreate = bound(rt, Closure::RequestCreated, this, Value::UNDEFINED, Value::UNDEFINED)?;
        match call_this(rt, create, opts, &[opts, oncreate]) {
            Ok(socket) => {
                if js_truthy(socket) {
                    call_this(rt, oncreate, Value::UNDEFINED, &[Value::NONE, socket])?;
                }
            }
            Err(_) => {
                let error = super::super::caught(rt)?;
                call_this(rt, oncreate, Value::UNDEFINED, &[error])?;
            }
        }
    } else {
        let connect = super::super::export_of(vm_of(rt), "node:net", "createConnection")?;
        let socket = call_this(rt, connect, Value::UNDEFINED, &[opts])?;
        invoke(rt, this, &ON_SOCKET, &[socket])?;
    }
    Ok(())
}

/// The `Host` header for `host` and `port`: an IPv6 address in brackets, the port unless
/// it is the default.
fn host_header(rt: &mut Rt, host: Value, port: Value, default_port: Value) -> PyResult<Value> {
    let text = super::text_of(rt, host)?;
    let colons = string::code_points(text).filter(|&point| point == u32::from(b':')).count();
    let bracketed = string::code_points(text).next() == Some(u32::from(b'['));
    let mut header = if colons > 1 && !bracketed {
        let open = new_str(rt, "[")?;
        let close = new_str(rt, "]")?;
        let header = super::concat(rt, open, text.value(rt))?;
        super::concat(rt, header, close)?
    } else {
        text.value(rt)
    };
    if js_truthy(port) && !crate::js_runtime::js_strict_eq(crate::js_runtime::number_value(number_of(rt, port)?), default_port) {
        let colon = new_str(rt, ":")?;
        header = super::concat(rt, header, colon)?;
        header = super::concat(rt, header, port)?;
    }
    Ok(header)
}

/// `method.toUpperCase()`.
fn upper(rt: &mut Rt, method: Value) -> PyResult<Value> {
    if let Some(known) = Gc::<Str>::exact(method)
        .and_then(|text| string::narrow_units(&text).map(<[u8]>::to_ascii_uppercase))
        .and_then(|bytes| super::parse::METHODS.iter().find(|known| known.as_bytes() == bytes.as_slice()))
    {
        return crate::js_runtime::name(rt, known);
    }
    static TO_UPPER: Key = Key::name("toUpperCase");
    invoke(rt, method, &TO_UPPER, &[])
}

/// Node's `validateHost(host, name)`.
fn validate_host(rt: &mut Rt, host: Value, name: &str) -> PyResult<Value> {
    if !super::super::is_nullish(host) && !host.is_str() {
        let label = new_str(rt, &format!("options.{name}"))?;
        return Err(throw_http(rt, "ERR_INVALID_ARG_TYPE_HOST", &[label, host]));
    }
    Ok(host)
}

/// `emitAbortNT(req)`.
static EMIT_ABORT: Receiver = Receiver::new("emitAbortNT", emit_abort);

fn emit_abort(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    emit(rt, arg(args, 1), &ABORT, &[]).map(|_| Value::UNDEFINED)
}

/// `process.nextTick(() => emitErrorEvent(req, err))`.
static EMIT_ERROR: Receiver = Receiver::new("emitErrorEvent", emit_error_tick);

fn emit_error_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    emit(rt, arg(args, 1), &ERROR, &[arg(args, 2)]).map(|_| Value::UNDEFINED)
}

/// The `createConnection` callback of a request without an agent.
///
/// # Errors
/// What `onSocket` throws.
pub(super) fn on_created(rt: &mut Rt, req: Value, error: Value, socket: Value) -> PyResult<()> {
    if js_truthy(error) {
        let tick = EMIT_ERROR.get(rt)?;
        return super::super::next_tick(rt, tick, &[req, error]);
    }
    invoke(rt, req, &ON_SOCKET, &[socket]).map(drop)
}

/// Node's `onSocketNT(req, socket, err)`.
static ON_SOCKET_NT: Receiver = Receiver::new("onSocketNT", on_socket_nt);

fn on_socket_nt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (req, socket, error) = (arg(args, 1), arg(args, 2), arg(args, 3));
    if truthy(rt, req, &super::DESTROYED)? || js_truthy(error) {
        put(rt, req, &super::DESTROYED, Value::TRUE)?;
        if js_truthy(socket) {
            let agent = prop(rt, req, &AGENT)?;
            if !js_truthy(error) && js_truthy(agent) && !truthy(rt, socket, &super::DESTROYED)? {
                emit(rt, socket, &FREE, &[])?;
                let listener = SOCKET_ERROR.get(rt)?;
                listen(rt, socket, &super::REMOVE_LISTENER, &ERROR, listener)?;
            } else {
                let reason = if js_truthy(error) { error } else { prop(rt, req, &ERROR_KEY)? };
                let destroyed = invoke(rt, socket, &DESTROY, &[reason])?;
                let done = bound(rt, Closure::RequestDestroyed, req, socket, error)?;
                let finished = super::super::export_of(vm_of(rt), "node:stream", "finished")?;
                call_this(rt, finished, Value::UNDEFINED, &[destroyed, done])?;
                return Ok(Value::UNDEFINED);
            }
        }
        let reason = if js_truthy(error) { error } else { prop(rt, req, &ERROR_KEY)? };
        destroy_request(rt, req, socket, reason)?;
    } else {
        tick_on_socket(rt, req, socket)?;
        invoke(rt, req, &FLUSH, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `onSocketNT`'s `finished` callback.
///
/// # Errors
/// What the request's listeners throw.
pub(super) fn on_destroyed(rt: &mut Rt, req: Value, socket: Value, error: Value, failure: Value) -> PyResult<()> {
    let mut failure = failure;
    if js_truthy(failure) && super::super::str_is(prop(rt, failure, &CODE)?, "ERR_STREAM_PREMATURE_CLOSE") {
        failure = Value::NONE;
    }
    destroy_request(rt, req, socket, if js_truthy(failure) { failure } else { error })
}

/// `onSocketNT`'s `_destroy(req, err)`.
fn destroy_request(rt: &mut Rt, req: Value, socket: Value, error: Value) -> PyResult<()> {
    let mut error = error;
    if !truthy(rt, req, &ABORTED)? && !js_truthy(error) {
        error = super::conn_reset(rt, "socket hang up")?;
    }
    if js_truthy(error) {
        let code = prop(rt, error, &CODE)?;
        let had_error = js_truthy(socket) && truthy(rt, socket, &HAD_ERROR)?;
        if !super::super::str_is(code, "ERR_PROXY_TUNNEL") && !had_error {
            emit(rt, req, &ERROR, &[error])?;
        }
    }
    put(rt, req, &super::CLOSED, Value::TRUE)?;
    emit(rt, req, &CLOSE, &[]).map(drop)
}

/// Node's `tickOnSocket(req, socket)`.
fn tick_on_socket(rt: &mut Rt, req: Value, socket: Value) -> PyResult<()> {
    let max = prop(rt, req, &MAX_HEADER_SIZE)?;
    let lenient = prop(rt, req, &INSECURE_HTTP_PARSER)? == Value::TRUE;
    let parser = parser::alloc(rt, true, max, lenient, Value::UNDEFINED)?;
    put(rt, req, &SOCKET, socket)?;
    let record = parser::record(rt, &parser).expect("a parser");
    record.socket.set(rt, This::new(parser), socket);
    record.outgoing.set(rt, This::new(parser), req);
    put(rt, req, &PARSER, parser)?;
    put(rt, socket, &PARSER, parser)?;
    put(rt, socket, &HTTP_MESSAGE, req)?;
    let max_headers = prop(rt, req, &MAX_HEADERS_COUNT)?;
    if max_headers.is_int() || max_headers.is_float() {
        let pairs = crate::js_runtime::js_to_int32_f64(number_of(rt, max_headers)?).wrapping_shl(1);
        record.max_header_pairs.set(f64::from(pairs));
    }
    let join = prop(rt, req, &JOIN_DUPLICATE_HEADERS)?;
    record.join_duplicate_headers.set(rt, This::new(parser), join);
    for (event, listener) in [(&DATA, &SOCKET_ON_DATA), (&END, &SOCKET_ON_END), (&CLOSE, &SOCKET_CLOSE), (&DRAIN, &ON_DRAIN)] {
        let listener = listener.get(rt)?;
        listen(rt, socket, &super::ON, event, listener)?;
    }
    let timeout = prop(rt, req, &TIMEOUT_FIELD)?;
    let agent = prop(rt, req, &AGENT)?;
    let agent_timeout = if js_truthy(agent) {
        static OPTIONS: Key = Key::name("options");
        let options = prop(rt, agent, &OPTIONS)?;
        js_truthy(options) && truthy(rt, options, &TIMEOUT_FIELD)?
    } else {
        false
    };
    if !timeout.is_undefined() || agent_timeout {
        listen_socket_timeout(rt, req)?;
    }
    emit(rt, req, &SOCKET_EVENT, &[socket]).map(drop)
}

/// Node's `listenSocketTimeout(req)`.
fn listen_socket_timeout(rt: &mut Rt, req: Value) -> PyResult<()> {
    if truthy(rt, req, &TIMEOUT_CB)? {
        return Ok(());
    }
    let listener = EMIT_REQUEST_TIMEOUT.get(rt)?;
    put(rt, req, &TIMEOUT_CB, listener)?;
    let socket = prop(rt, req, &SOCKET)?;
    if js_truthy(socket) {
        listen(rt, socket, &super::ONCE, &TIMEOUT, listener)
    } else {
        let forward = bound(rt, Closure::ListenTimeout, req, Value::UNDEFINED, Value::UNDEFINED)?;
        listen(rt, req, &super::ON, &SOCKET_EVENT, forward)
    }
}

/// `listenSocketTimeout`'s `socket` listener.
///
/// # Errors
/// What `once` throws.
pub(super) fn on_timeout_socket(rt: &mut Rt, socket: Value) -> PyResult<()> {
    let listener = EMIT_REQUEST_TIMEOUT.get(rt)?;
    listen(rt, socket, &super::ONCE, &TIMEOUT, listener)
}

/// Node's `emitRequestTimeout`.
static EMIT_REQUEST_TIMEOUT: Receiver = Receiver::new("emitRequestTimeout", emit_request_timeout);

fn emit_request_timeout(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let req = prop(rt, arg(args, 0), &HTTP_MESSAGE)?;
    if js_truthy(req) {
        emit(rt, req, &TIMEOUT, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `setSocketTimeout(sock, msecs)`.
///
/// # Errors
/// What the socket calls throw.
pub(super) fn set_socket_timeout(rt: &mut Rt, socket: Value, msecs: Value) -> PyResult<()> {
    if truthy(rt, socket, &CONNECTING)? {
        let listener = bound(rt, Closure::SetTimeout, socket, msecs, Value::UNDEFINED)?;
        listen(rt, socket, &super::ONCE, &CONNECT, listener)
    } else {
        invoke(rt, socket, &SET_TIMEOUT, &[msecs]).map(drop)
    }
}

/// `_deferToConnect`'s `onSocket`.
///
/// # Errors
/// What the socket calls throw.
pub(super) fn defer_on_socket(rt: &mut Rt, req: Value, method: Value, args: Value) -> PyResult<()> {
    let socket = prop(rt, req, &SOCKET)?;
    if truthy(rt, socket, &WRITABLE)? {
        call_socket_method(rt, req, method, args)
    } else {
        let listener = bound(rt, Closure::CallSocketMethod, req, method, args)?;
        listen(rt, socket, &super::ONCE, &CONNECT, listener)
    }
}

/// `_deferToConnect`'s `callSocketMethod`.
///
/// # Errors
/// What the socket method throws.
pub(super) fn call_socket_method(rt: &mut Rt, req: Value, method: Value, args: Value) -> PyResult<()> {
    if !js_truthy(method) {
        return Ok(());
    }
    let socket = prop(rt, req, &SOCKET)?;
    let function = get(rt, socket, method)?;
    let count = if super::super::is_nullish(args) { 0 } else { len(rt, args)? };
    let mut values = [Value::UNDEFINED; 4];
    for (index, slot) in values.iter_mut().enumerate().take(count.min(4)) {
        *slot = super::item(rt, args, index)?;
    }
    call_this(rt, function, socket, &values[..count.min(4)]).map(drop)
}

/// Node's `ondrain`.
static ON_DRAIN: Receiver = Receiver::new("ondrain", on_drain);

fn on_drain(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let message = prop(rt, arg(args, 0), &HTTP_MESSAGE)?;
    if js_truthy(message) && !truthy(rt, message, &FINISHED)? && truthy(rt, message, &NEED_DRAIN)? {
        put(rt, message, &NEED_DRAIN, Value::FALSE)?;
        emit(rt, message, &DRAIN, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `socketCloseListener`.
static SOCKET_CLOSE: Receiver = Receiver::new("socketCloseListener", socket_close);

fn socket_close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let socket = arg(args, 0);
    let req = prop(rt, socket, &HTTP_MESSAGE)?;
    let parser = parser::of_socket(rt, socket)?;
    let res = prop(rt, req, &RES)?;
    put(rt, req, &super::DESTROYED, Value::TRUE)?;
    if js_truthy(res) {
        if !truthy(rt, res, &super::COMPLETE)? {
            let error = super::conn_reset(rt, "aborted")?;
            invoke(rt, res, &DESTROY, &[error])?;
        }
        put(rt, req, &super::CLOSED, Value::TRUE)?;
        emit(rt, req, &CLOSE, &[])?;
        if !truthy(rt, res, &ABORTED)? && truthy(rt, res, &super::READABLE)? {
            invoke(rt, res, &super::PUSH, &[Value::NONE])?;
        }
    } else {
        let request_socket = prop(rt, req, &SOCKET)?;
        if !truthy(rt, request_socket, &HAD_ERROR)? {
            put(rt, request_socket, &HAD_ERROR, Value::TRUE)?;
            let error = super::conn_reset(rt, "socket hang up")?;
            emit(rt, req, &ERROR, &[error])?;
        }
        put(rt, req, &super::CLOSED, Value::TRUE)?;
        emit(rt, req, &CLOSE, &[])?;
    }
    let output = prop(rt, req, &OUTPUT_DATA)?;
    if js_truthy(output) {
        put(rt, output, &LENGTH, small(0))?;
    }
    if js_truthy(parser) {
        parser::finish(rt, parser)?;
        super::server::free_parser(rt, parser, req, socket)?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `socketErrorListener`.
static SOCKET_ERROR: Receiver = Receiver::new("socketErrorListener", socket_error);

fn socket_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (socket, error) = (arg(args, 0), arg(args, 1));
    let req = prop(rt, socket, &HTTP_MESSAGE)?;
    if js_truthy(req) {
        put(rt, socket, &HAD_ERROR, Value::TRUE)?;
        emit(rt, req, &ERROR, &[error])?;
    }
    let parser = parser::of_socket(rt, socket)?;
    if js_truthy(parser) {
        parser::finish(rt, parser)?;
        super::server::free_parser(rt, parser, req, socket)?;
    }
    let on_data = SOCKET_ON_DATA.get(rt)?;
    listen(rt, socket, &super::REMOVE_LISTENER, &DATA, on_data)?;
    let on_end = SOCKET_ON_END.get(rt)?;
    listen(rt, socket, &super::REMOVE_LISTENER, &END, on_end)?;
    invoke(rt, socket, &DESTROY, &[])?;
    Ok(Value::UNDEFINED)
}

/// Node's `socketOnEnd`.
static SOCKET_ON_END: Receiver = Receiver::new("socketOnEnd", socket_on_end);

fn socket_on_end(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let socket = arg(args, 0);
    let req = prop(rt, socket, &HTTP_MESSAGE)?;
    let parser = parser::of_socket(rt, socket)?;
    let request_socket = prop(rt, req, &SOCKET)?;
    if !truthy(rt, req, &RES)? && !truthy(rt, request_socket, &HAD_ERROR)? {
        put(rt, request_socket, &HAD_ERROR, Value::TRUE)?;
        let error = super::conn_reset(rt, "socket hang up")?;
        emit(rt, req, &ERROR, &[error])?;
    }
    if js_truthy(parser) {
        parser::finish(rt, parser)?;
        super::server::free_parser(rt, parser, req, socket)?;
    }
    invoke(rt, socket, &DESTROY, &[])?;
    Ok(Value::UNDEFINED)
}

/// Node's `socketOnData(d)`.
static SOCKET_ON_DATA: Receiver = Receiver::new("socketOnData", socket_on_data);

fn socket_on_data(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (socket, data) = (arg(args, 0), arg(args, 1));
    let req = prop(rt, socket, &HTTP_MESSAGE)?;
    let parser = parser::of_socket(rt, socket)?;
    if !js_truthy(parser) {
        return Ok(Value::UNDEFINED);
    }
    let result = parser::run(rt, parser, data)?;
    let on_data = SOCKET_ON_DATA.get(rt)?;
    let on_end = SOCKET_ON_END.get(rt)?;
    let on_drain = ON_DRAIN.get(rt)?;
    let parsed = match result {
        Err(error) => {
            static RAW_PACKET: Key = Key::name("rawPacket");
            put(rt, error, &RAW_PACKET, data)?;
            super::server::free_parser(rt, parser, req, socket)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &DATA, on_data)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &END, on_end)?;
            invoke(rt, socket, &DESTROY, &[])?;
            let request_socket = prop(rt, req, &SOCKET)?;
            put(rt, request_socket, &HAD_ERROR, Value::TRUE)?;
            emit(rt, req, &ERROR, &[error])?;
            return Ok(Value::UNDEFINED);
        }
        Ok(parsed) => parsed,
    };
    let res = parser::record(rt, &parser).map_or(Value::NONE, |record| record.incoming.get());
    if js_truthy(res) && truthy(rt, res, &super::UPGRADE)? {
        put(rt, req, &RES, res)?;
        listen(rt, socket, &super::REMOVE_LISTENER, &DATA, on_data)?;
        listen(rt, socket, &super::REMOVE_LISTENER, &END, on_end)?;
        listen(rt, socket, &super::REMOVE_LISTENER, &DRAIN, on_drain)?;
        let timeout_cb = prop(rt, req, &TIMEOUT_CB)?;
        if js_truthy(timeout_cb) {
            listen(rt, socket, &super::REMOVE_LISTENER, &TIMEOUT, timeout_cb)?;
        }
        let on_timeout = RESPONSE_ON_TIMEOUT.get(rt)?;
        listen(rt, socket, &super::REMOVE_LISTENER, &TIMEOUT, on_timeout)?;
        parser::finish(rt, parser)?;
        super::server::free_parser(rt, parser, req, socket)?;
        let length = prop(rt, data, &LENGTH)?;
        let head = invoke(rt, data, &SLICE, &[small(parsed), length])?;
        let connect = super::super::str_is(prop(rt, req, &super::METHOD)?, "CONNECT");
        let event = if connect { &CONNECT } else { &UPGRADE_EVENT };
        if listener_count(rt, req, event)? > 0.0 {
            put(rt, req, &UPGRADE_OR_CONNECT, Value::TRUE)?;
            emit(rt, socket, &AGENT_REMOVE, &[])?;
            let close = SOCKET_CLOSE.get(rt)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &CLOSE, close)?;
            let error = SOCKET_ERROR.get(rt)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &ERROR, error)?;
            put(rt, socket, &HTTP_MESSAGE, Value::NONE)?;
            put(rt, socket, &READABLE_FLOWING, Value::NONE)?;
            emit(rt, req, event, &[res, socket, head])?;
            put(rt, req, &super::DESTROYED, Value::TRUE)?;
            put(rt, req, &super::CLOSED, Value::TRUE)?;
            emit(rt, req, &CLOSE, &[])?;
        } else {
            invoke(rt, socket, &DESTROY, &[])?;
        }
    } else if js_truthy(res) && truthy(rt, res, &super::COMPLETE)? {
        let status = prop(rt, res, &STATUS_CODE)?;
        if !informational(rt, status)? {
            listen(rt, socket, &super::REMOVE_LISTENER, &DATA, on_data)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &END, on_end)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &DRAIN, on_drain)?;
            super::server::free_parser(rt, parser, req, socket)?;
        }
    }
    Ok(Value::UNDEFINED)
}

/// Node's `statusIsInformational(status)`.
fn informational(rt: &mut Rt, status: Value) -> PyResult<bool> {
    let status = number_of(rt, status)?;
    Ok((100.0..200.0).contains(&status) && status != 101.0)
}

/// Node's `parserOnIncomingClient(res, shouldKeepAlive)` for the parser `parser`.
///
/// # Errors
/// What the `response`, `continue` and `information` listeners throw.
pub(super) fn on_incoming(rt: &mut Rt, parser: Value, res: Value, keep_alive: bool) -> PyResult<u8> {
    let record = parser::record(rt, &parser).expect("a parser");
    let socket = record.socket.get();
    let req = prop(rt, socket, &HTTP_MESSAGE)?;
    let existing = prop(rt, req, &RES)?;
    if js_truthy(existing) {
        invoke(rt, socket, &DESTROY, &[])?;
        let socket_parser = parser::of_socket(rt, socket)?;
        if let Some(record) = parser::record(rt, &socket_parser) {
            record.incoming.set(rt, This::new(socket_parser), existing);
            put(rt, existing, &super::SKIP_PENDING_DATA, Value::TRUE)?;
        }
        return Ok(0);
    }
    put(rt, req, &RES, res)?;
    if truthy(rt, res, &super::UPGRADE)? {
        return Ok(2);
    }
    let method = prop(rt, req, &super::METHOD)?;
    if super::super::str_is(method, "CONNECT") {
        put(rt, res, &super::UPGRADE, Value::TRUE)?;
        return Ok(2);
    }
    let status = prop(rt, res, &STATUS_CODE)?;
    if informational(rt, status)? {
        put(rt, req, &RES, Value::NONE)?;
        if super::super::number_is(status, 100) {
            emit(rt, req, &CONTINUE, &[])?;
        }
        let info = super::super::new_object(rt)?;
        put(rt, info, &STATUS_CODE, status)?;
        for key in [&STATUS_MESSAGE, &HTTP_VERSION, &HTTP_VERSION_MAJOR, &HTTP_VERSION_MINOR] {
            let value = prop(rt, res, key)?;
            put(rt, info, key, value)?;
        }
        let headers = prop(rt, res, &super::HEADERS)?;
        put(rt, info, &super::HEADERS, headers)?;
        let raw = prop(rt, res, &RAW_HEADERS)?;
        put(rt, info, &RAW_HEADERS, raw)?;
        emit(rt, req, &INFORMATION, &[info])?;
        return Ok(1);
    }
    if truthy(rt, req, &SHOULD_KEEP_ALIVE)? && !keep_alive && !truthy(rt, req, &UPGRADE_OR_CONNECT)? {
        put(rt, req, &SHOULD_KEEP_ALIVE, Value::FALSE)?;
    }
    super::stop_perf(rt, req, &super::CLIENT_STATISTICS, "responsePerfDetail", &[res])?;
    put(rt, req, &RES, res)?;
    let on_end = RESPONSE_ON_END.get(rt)?;
    // Attach the first listener (setting `_eventsCount`) before `req`, matching
    // server `IncomingMessage`'s property insertion order so `res` stays inline.
    listen(rt, res, &super::ON, &END, on_end)?;
    put(rt, res, &REQ, req)?;
    let on_finish = REQUEST_ON_FINISH.get(rt)?;
    listen(rt, req, &super::ON, &FINISH, on_finish)?;
    let on_timeout = RESPONSE_ON_TIMEOUT.get(rt)?;
    listen(rt, socket, &super::ON, &TIMEOUT, on_timeout)?;
    if truthy(rt, req, &ABORTED)? || !emit(rt, req, &RESPONSE, &[res])? {
        invoke(rt, res, &DUMP, &[])?;
    }
    if super::super::str_is(method, "HEAD") {
        return Ok(1);
    }
    if super::super::number_is(status, 304) {
        put(rt, res, &super::COMPLETE, Value::TRUE)?;
        return Ok(1);
    }
    Ok(0)
}

/// Node's `responseOnTimeout`.
static RESPONSE_ON_TIMEOUT: Receiver = Receiver::new("responseOnTimeout", response_on_timeout);

fn response_on_timeout(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let req = prop(rt, arg(args, 0), &HTTP_MESSAGE)?;
    if !js_truthy(req) {
        return Ok(Value::UNDEFINED);
    }
    let res = prop(rt, req, &RES)?;
    if js_truthy(res) {
        emit(rt, res, &TIMEOUT, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `responseOnEnd`.
static RESPONSE_ON_END: Receiver = Receiver::new("responseOnEnd", response_on_end);

fn response_on_end(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let res = arg(args, 0);
    let req = prop(rt, res, &REQ)?;
    let socket = prop(rt, req, &SOCKET)?;
    if js_truthy(socket) {
        if truthy(rt, req, &TIMEOUT_CB)? {
            let listener = EMIT_REQUEST_TIMEOUT.get(rt)?;
            listen(rt, socket, &super::REMOVE_LISTENER, &TIMEOUT, listener)?;
        }
        let listener = RESPONSE_ON_TIMEOUT.get(rt)?;
        listen(rt, socket, &super::REMOVE_LISTENER, &TIMEOUT, listener)?;
    }
    put(rt, req, &ENDED, Value::TRUE)?;
    if !truthy(rt, req, &SHOULD_KEEP_ALIVE)? {
        if truthy(rt, socket, &WRITABLE)? {
            let destroy_soon = prop(rt, socket, &DESTROY_SOON)?;
            if is_callable(rt, destroy_soon) {
                call_this(rt, destroy_soon, socket, &[])?;
            } else {
                invoke(rt, socket, &END, &[])?;
            }
        }
    } else if truthy(rt, req, &WRITABLE_FINISHED)? && !truthy(rt, res, &ABORTED)? {
        response_keep_alive(rt, req)?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `requestOnFinish`.
static REQUEST_ON_FINISH: Receiver = Receiver::new("requestOnFinish", request_on_finish);

fn request_on_finish(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let req = arg(args, 0);
    if truthy(rt, req, &SHOULD_KEEP_ALIVE)? && truthy(rt, req, &ENDED)? && !truthy(rt, req, &super::DESTROYED)? {
        response_keep_alive(rt, req)?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `responseKeepAlive(req)`.
fn response_keep_alive(rt: &mut Rt, req: Value) -> PyResult<()> {
    let socket = prop(rt, req, &SOCKET)?;
    let timeout_cb = prop(rt, req, &TIMEOUT_CB)?;
    if js_truthy(timeout_cb) {
        invoke(rt, socket, &SET_TIMEOUT, &[small(0), timeout_cb])?;
        put(rt, req, &TIMEOUT_CB, Value::NONE)?;
    }
    for (event, listener) in [(&CLOSE, &SOCKET_CLOSE), (&ERROR, &SOCKET_ERROR), (&DATA, &SOCKET_ON_DATA), (&END, &SOCKET_ON_END)] {
        let listener = listener.get(rt)?;
        listen(rt, socket, &super::REMOVE_LISTENER, event, listener)?;
    }
    let tick = EMIT_FREE.get(rt)?;
    super::super::next_tick(rt, tick, &[req])?;
    put(rt, req, &super::DESTROYED, Value::TRUE)?;
    let res = prop(rt, req, &RES)?;
    if js_truthy(res) {
        put(rt, res, &SOCKET, Value::NONE)?;
    }
    Ok(())
}

/// Node's `emitFreeNT(req)`.
static EMIT_FREE: Receiver = Receiver::new("emitFreeNT", emit_free);

fn emit_free(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let req = arg(args, 1);
    put(rt, req, &super::CLOSED, Value::TRUE)?;
    emit(rt, req, &CLOSE, &[])?;
    let socket = prop(rt, req, &SOCKET)?;
    if js_truthy(socket) {
        emit(rt, socket, &FREE, &[])?;
    }
    Ok(Value::UNDEFINED)
}

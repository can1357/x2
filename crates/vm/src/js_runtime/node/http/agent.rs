//! `Agent`, ported from Node v26's `lib/_http_agent.js`: sockets pooled per
//! `host:port:localAddress[:family][:socketPath]`, requests queued past `maxSockets`, free
//! sockets kept alive (`keepAlive`, `maxFreeSockets`, `scheduling`) and their per-socket
//! listeners ([`super::Bound`] records in place of `installListeners`' closures).

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, PyResult, Rt};

use super::{
    CLOSE, Closure, DESTROY, DESTROYED, ERROR, HTTP_MESSAGE, Key, Receiver, TIMEOUT, WRITABLE, absent, bound,
    emit, get, invoke, len, listen, number_of, prop, push, put, set, shift, small, truthy,
};
use crate::binding::{This, native};
use crate::js_runtime::node::events::EventEmitter;
use crate::js_runtime::{arg, call_this, int_value, is_callable, js_truthy, new_str, vm_of};

static OPTIONS: Key = Key::name("options");
static DEFAULT_PORT: Key = Key::name("defaultPort");
static PROTOCOL: Key = Key::name("protocol");
static NO_DELAY: Key = Key::name("noDelay");
static PATH: Key = Key::name("path");
static REQUESTS: Key = Key::name("requests");
static SOCKETS: Key = Key::name("sockets");
static FREE_SOCKETS: Key = Key::name("freeSockets");
static KEEP_ALIVE_MSECS: Key = Key::name("keepAliveMsecs");
static KEEP_ALIVE: Key = Key::name("keepAlive");
static MAX_SOCKETS: Key = Key::name("maxSockets");
static MAX_FREE_SOCKETS: Key = Key::name("maxFreeSockets");
static SCHEDULING: Key = Key::name("scheduling");
static MAX_TOTAL_SOCKETS: Key = Key::name("maxTotalSockets");
static TOTAL_SOCKET_COUNT: Key = Key::name("totalSocketCount");
static KEEP_ALIVE_BUFFER: Key = Key::name("agentKeepAliveTimeoutBuffer");
static DEFAULT_MAX_SOCKETS: Key = Key::name("defaultMaxSockets");
static HOST: Key = Key::name("host");
static PORT: Key = Key::name("port");
static LOCAL_ADDRESS: Key = Key::name("localAddress");
static FAMILY: Key = Key::name("family");
static SOCKET_PATH: Key = Key::name("socketPath");
static SERVERNAME: Key = Key::name("servername");
static TIMEOUT_FIELD: Key = Key::name("timeout");
static AGENT_KEY: Key = Key::name("_agentKey");
static ENCODING: Key = Key::name("encoding");
static KEEP_ALIVE_DELAY: Key = Key::name("keepAliveInitialDelay");
static GET_NAME: Key = Key::name("getName");
static CREATE_SOCKET: Key = Key::name("createSocket");
static CREATE_CONNECTION: Key = Key::name("createConnection");
static REMOVE_SOCKET: Key = Key::name("removeSocket");
static KEEP_SOCKET_ALIVE: Key = Key::name("keepSocketAlive");
static REUSE_SOCKET: Key = Key::name("reuseSocket");
static ON_SOCKET: Key = Key::name("onSocket");
static REUSED_SOCKET: Key = Key::name("reusedSocket");
static REQUEST_OPTIONS: Key = Key::symbol("requestOptions");
static ON_KEYLOG: Key = Key::symbol("onkeylog");
static FREE: Key = Key::name("free");
static AGENT_REMOVE: Key = Key::name("agentRemove");
static KEYLOG: Key = Key::name("keylog");
static NEW_LISTENER: Key = Key::name("newListener");
static SET_KEEP_ALIVE: Key = Key::name("setKeepAlive");
static UNREF: Key = Key::name("unref");
static REF: Key = Key::name("ref");
static RES: Key = Key::name("res");
static KEEP_ALIVE_HEADER: Key = Key::name("keep-alive");
static SHOULD_KEEP_ALIVE: Key = Key::name("shouldKeepAlive");
static GET_HEADER: Key = Key::name("getHeader");
static CODE: Key = Key::name("code");

/// Node's `Agent`.
pub(crate) struct Agent;

#[native(js, open, module = "http", extends = EventEmitter, fields = [
    "options", "defaultPort", "protocol", "requests", "sockets", "freeSockets", "keepAliveMsecs", "keepAlive",
    "maxSockets", "maxFreeSockets", "scheduling", "maxTotalSockets", "totalSocketCount",
    "agentKeepAliveTimeoutBuffer",
])]
impl Agent {
    /// `new Agent(options)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        let this = this.value();
        let class = Agent::JS.install(vm_of(rt))?;
        if !crate::js_runtime::ops_helpers::instance_of(rt, this, class)? {
            return crate::js_runtime::construct(rt, class, &[options]);
        }
        init(rt, this, class, options)?;
        Ok(Value::UNDEFINED)
    }

    /// `agent.createConnection(...args)`: `net.createConnection(...args)`.
    fn create_connection(_this: This, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        let connect = super::super::export_of(vm_of(rt), "node:net", "createConnection")?;
        call_this(rt, connect, Value::UNDEFINED, args)
    }

    /// `agent.getName(options)`: the pool key.
    fn get_name(_this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        name(rt, options)
    }

    /// `agent.addRequest(req, options)`: a pooled socket, a new one, or the queue.
    fn add_request(this: This, rt: &mut Rt, req: Value, options: Value, port: Value, local_address: Value) -> PyResult<()> {
        add_request(rt, this.value(), req, options, port, local_address)
    }

    /// `agent.createSocket(req, options, cb)`.
    fn create_socket(this: This, rt: &mut Rt, req: Value, options: Value, callback: Value) -> PyResult<()> {
        create_socket(rt, this.value(), req, options, callback)
    }

    /// `agent.removeSocket(socket, options)`.
    fn remove_socket(this: This, rt: &mut Rt, socket: Value, options: Value) -> PyResult<()> {
        remove_socket(rt, this.value(), socket, options)
    }

    /// `agent.keepSocketAlive(socket)`: whether a free socket may wait for reuse.
    fn keep_socket_alive(this: This, rt: &mut Rt, socket: Value) -> PyResult<bool> {
        keep_socket_alive(rt, this.value(), socket)
    }

    /// `agent.reuseSocket(socket, req)`.
    fn reuse_socket(_this: This, rt: &mut Rt, socket: Value, req: Value) -> PyResult<()> {
        let listener = FREE_SOCKET_ERROR.get(rt)?;
        listen(rt, socket, &super::REMOVE_LISTENER, &ERROR, listener)?;
        put(rt, req, &REUSED_SOCKET, Value::TRUE)?;
        invoke(rt, socket, &REF, &[])?;
        Ok(())
    }

    /// `agent.destroy()`: destroys every socket.
    fn destroy(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        for key in [&FREE_SOCKETS, &SOCKETS] {
            let sets = prop(rt, this, key)?;
            let names = crate::js_runtime::own_keys(rt, sets)?.value(rt);
            for index in 0..len(rt, names)? {
                let name = super::item(rt, names, index)?;
                let sockets = get(rt, sets, name)?;
                let mut n = 0;
                while n < len(rt, sockets)? {
                    let socket = super::item(rt, sockets, n)?;
                    invoke(rt, socket, &DESTROY, &[])?;
                    n += 1;
                }
            }
        }
        Ok(())
    }

    /// `Agent.defaultMaxSockets = Infinity`.
    #[native(setup)]
    fn setup(rt: &mut Rt, class: Value, _prototype: Value) -> PyResult<()> {
        put(rt, class, &DEFAULT_MAX_SOCKETS, Value::from_f64(f64::INFINITY))
    }
}

/// Node's `Agent(options)` on `this`.
fn init(rt: &mut Rt, this: Value, class: Value, options: Value) -> PyResult<()> {
    let base = super::base_of(rt, class)?;
    super::super_init(rt, base, this, &[])?;
    let own = super::super::new_null_object(rt)?;
    super::spread(rt, own, options)?;
    put(rt, this, &OPTIONS, own)?;
    let port = prop(rt, own, &DEFAULT_PORT)?;
    put(rt, this, &DEFAULT_PORT, if js_truthy(port) { port } else { int_value(80) })?;
    let protocol = prop(rt, own, &PROTOCOL)?;
    let protocol = if js_truthy(protocol) { protocol } else { new_str(rt, "http:")? };
    put(rt, this, &PROTOCOL, protocol)?;
    if prop(rt, own, &NO_DELAY)?.is_undefined() {
        put(rt, own, &NO_DELAY, Value::TRUE)?;
    }
    put(rt, own, &PATH, Value::NONE)?;
    for key in [&REQUESTS, &SOCKETS, &FREE_SOCKETS] {
        let table = super::super::new_null_object(rt)?;
        put(rt, this, key, table)?;
    }
    let msecs = prop(rt, own, &KEEP_ALIVE_MSECS)?;
    put(rt, this, &KEEP_ALIVE_MSECS, if js_truthy(msecs) { msecs } else { int_value(1000) })?;
    let keep_alive = prop(rt, own, &KEEP_ALIVE)?;
    put(rt, this, &KEEP_ALIVE, if js_truthy(keep_alive) { keep_alive } else { Value::FALSE })?;
    let max = prop(rt, own, &MAX_SOCKETS)?;
    let max = if js_truthy(max) { max } else { prop(rt, class, &DEFAULT_MAX_SOCKETS)? };
    put(rt, this, &MAX_SOCKETS, max)?;
    let free = prop(rt, own, &MAX_FREE_SOCKETS)?;
    put(rt, this, &MAX_FREE_SOCKETS, if js_truthy(free) { free } else { int_value(256) })?;
    let scheduling = prop(rt, own, &SCHEDULING)?;
    let scheduling = if js_truthy(scheduling) { scheduling } else { new_str(rt, "lifo")? };
    put(rt, this, &SCHEDULING, scheduling)?;
    let total = prop(rt, own, &MAX_TOTAL_SOCKETS)?;
    put(rt, this, &MAX_TOTAL_SOCKETS, total)?;
    put(rt, this, &TOTAL_SOCKET_COUNT, small(0))?;
    let buffer = prop(rt, own, &KEEP_ALIVE_BUFFER)?;
    let buffer = if (buffer.is_int() || buffer.is_float()) && number_of(rt, buffer)? >= 0.0 && number_of(rt, buffer)?.is_finite() {
        buffer
    } else {
        int_value(1000)
    };
    put(rt, this, &KEEP_ALIVE_BUFFER, buffer)?;
    if !super::super::str_is(scheduling, "fifo") && !super::super::str_is(scheduling, "lifo") {
        let label = new_str(rt, "scheduling")?;
        let (fifo, lifo) = (new_str(rt, "fifo")?, new_str(rt, "lifo")?);
        let allowed = objects::list::from_slice(rt, &[fifo, lifo])?;
        super::super::validate(rt, "validateOneOf", &[scheduling, label, allowed])?;
    }
    if total.is_undefined() {
        put(rt, this, &MAX_TOTAL_SOCKETS, Value::from_f64(f64::INFINITY))?;
    } else if !(total.is_int() || total.is_float()) || number_of(rt, total).is_ok_and(|total| total.is_nan() || total < 1.0) {
        let label = new_str(rt, "maxTotalSockets")?;
        super::super::validate(rt, "validateNumber", &[total, label, small(1)])?;
    }
    let on_free = bound(rt, Closure::AgentFree, this, Value::UNDEFINED, Value::UNDEFINED)?;
    listen(rt, this, &super::ON, &FREE, on_free)?;
    let keylog = MAYBE_ENABLE_KEYLOG.get(rt)?;
    listen(rt, this, &super::ON, &NEW_LISTENER, keylog)
}

/// The agent's `free` listener: the socket serves the next queued request, joins the free
/// pool, or is destroyed.
///
/// # Errors
/// What the socket and request calls throw.
pub(super) fn on_free(rt: &mut Rt, agent: Value, socket: Value, options: Value) -> PyResult<()> {
    let name = invoke(rt, agent, &GET_NAME, &[options])?;
    if !truthy(rt, socket, &WRITABLE)? {
        invoke(rt, socket, &DESTROY, &[])?;
        return Ok(());
    }
    let requests = prop(rt, agent, &REQUESTS)?;
    let queue = get(rt, requests, name)?;
    if js_truthy(queue) && len(rt, queue)? > 0 {
        let req = shift(rt, queue)?;
        set_request_socket(rt, agent, req, socket)?;
        if len(rt, queue)? == 0 {
            super::super::delete(rt, requests, name)?;
        }
        return Ok(());
    }
    let req = prop(rt, socket, &HTTP_MESSAGE)?;
    if !js_truthy(req) || !truthy(rt, req, &SHOULD_KEEP_ALIVE)? || !truthy(rt, agent, &KEEP_ALIVE)? {
        invoke(rt, socket, &DESTROY, &[])?;
        return Ok(());
    }
    let free_sets = prop(rt, agent, &FREE_SOCKETS)?;
    let existing = get(rt, free_sets, name)?;
    let free = if js_truthy(existing) { existing } else { super::new_array(rt)? };
    let free_len = len(rt, free)?;
    let mut count = free_len;
    let sockets = prop(rt, agent, &SOCKETS)?;
    let used = get(rt, sockets, name)?;
    if js_truthy(used) {
        count += len(rt, used)?;
    }
    let total = prop(rt, agent, &TOTAL_SOCKET_COUNT)?;
    let max_total = prop(rt, agent, &MAX_TOTAL_SOCKETS)?;
    let max = prop(rt, agent, &MAX_SOCKETS)?;
    let max_free = prop(rt, agent, &MAX_FREE_SOCKETS)?;
    if number_of(rt, total)? > number_of(rt, max_total)?
        || count as f64 > number_of(rt, max)?
        || free_len as f64 >= number_of(rt, max_free)?
        || !js_truthy(invoke(rt, agent, &KEEP_SOCKET_ALIVE, &[socket])?)
    {
        invoke(rt, socket, &DESTROY, &[])?;
        return Ok(());
    }
    set(rt, free_sets, name, free)?;
    put(rt, socket, &HTTP_MESSAGE, Value::NONE)?;
    invoke(rt, agent, &REMOVE_SOCKET, &[socket, options])?;
    let listener = FREE_SOCKET_ERROR.get(rt)?;
    listen(rt, socket, &super::ONCE, &ERROR, listener)?;
    push(rt, free, socket)
}

/// Node's `freeSocketErrorListener`.
pub(super) static FREE_SOCKET_ERROR: Receiver = Receiver::new("freeSocketErrorListener", free_socket_error);

fn free_socket_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let socket = arg(args, 0);
    invoke(rt, socket, &DESTROY, &[])?;
    emit(rt, socket, &AGENT_REMOVE, &[])?;
    Ok(Value::UNDEFINED)
}

/// Node's `maybeEnableKeylog(eventName)`.
static MAYBE_ENABLE_KEYLOG: Receiver = Receiver::new("maybeEnableKeylog", maybe_enable_keylog);

fn maybe_enable_keylog(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (agent, event) = (arg(args, 0), arg(args, 1));
    if super::super::str_is(event, "keylog") {
        let listener = MAYBE_ENABLE_KEYLOG.get(rt)?;
        listen(rt, agent, &super::REMOVE_LISTENER, &NEW_LISTENER, listener)?;
        put(rt, agent, &ON_KEYLOG, Value::TRUE)?;
        let sockets = prop(rt, agent, &SOCKETS)?;
        let names = crate::js_runtime::own_keys(rt, sockets)?.value(rt);
        for index in 0..len(rt, names)? {
            let name = super::item(rt, names, index)?;
            let list = get(rt, sockets, name)?;
            for n in 0..len(rt, list)? {
                let socket = super::item(rt, list, n)?;
                let forward = bound(rt, Closure::SocketKeylog, agent, socket, Value::UNDEFINED)?;
                listen(rt, socket, &super::ON, &KEYLOG, forward)?;
            }
        }
    }
    Ok(Value::UNDEFINED)
}

/// Node's `getName(options)`.
fn name(rt: &mut Rt, options: Value) -> PyResult<Value> {
    let empty = super::super::is_nullish(options);
    let read = |rt: &mut Rt, key: &'static Key| -> PyResult<Value> { if empty { Ok(Value::UNDEFINED) } else { prop(rt, options, key) } };
    let colon = new_str(rt, ":")?;
    let host = read(rt, &HOST)?;
    let mut name = if js_truthy(host) { super::js_to_string(rt, host)? } else { new_str(rt, "localhost")? };
    name = super::concat(rt, name, colon)?;
    let port = read(rt, &PORT)?;
    if js_truthy(port) {
        name = super::concat(rt, name, port)?;
    }
    name = super::concat(rt, name, colon)?;
    let local = read(rt, &LOCAL_ADDRESS)?;
    if js_truthy(local) {
        name = super::concat(rt, name, local)?;
    }
    let family = read(rt, &FAMILY)?;
    if super::super::number_is(family, 4) || super::super::number_is(family, 6) {
        name = super::concat(rt, name, colon)?;
        name = super::concat(rt, name, family)?;
    }
    let path = read(rt, &SOCKET_PATH)?;
    if js_truthy(path) {
        name = super::concat(rt, name, colon)?;
        name = super::concat(rt, name, path)?;
    }
    Ok(name)
}

/// Node's `addRequest(req, options, port, localAddress)`.
fn add_request(rt: &mut Rt, agent: Value, req: Value, options: Value, port: Value, local_address: Value) -> PyResult<()> {
    let merged = super::super::new_null_object(rt)?;
    if options.is_str() {
        put(rt, merged, &HOST, options)?;
        put(rt, merged, &PORT, port)?;
        put(rt, merged, &LOCAL_ADDRESS, local_address)?;
    } else {
        super::spread(rt, merged, options)?;
    }
    let own = prop(rt, agent, &OPTIONS)?;
    super::spread(rt, merged, own)?;
    let options = merged;
    let socket_path = prop(rt, options, &SOCKET_PATH)?;
    if js_truthy(socket_path) {
        put(rt, options, &PATH, socket_path)?;
    }
    normalize_server_name(rt, options, req)?;
    let name = invoke(rt, agent, &GET_NAME, &[options])?;
    let sockets = prop(rt, agent, &SOCKETS)?;
    let mut used = get(rt, sockets, name)?;
    if !js_truthy(used) {
        used = super::new_array(rt)?;
        set(rt, sockets, name, used)?;
    }
    let free_sets = prop(rt, agent, &FREE_SOCKETS)?;
    let free = get(rt, free_sets, name)?;
    let mut socket = Value::UNDEFINED;
    if js_truthy(free) {
        while len(rt, free)? > 0 {
            let first = super::item(rt, free, 0)?;
            if !truthy(rt, first, &DESTROYED)? {
                break;
            }
            shift(rt, free)?;
        }
        let fifo = super::super::str_is(prop(rt, agent, &SCHEDULING)?, "fifo");
        socket = if fifo {
            shift(rt, free)?
        } else {
            static POP: Key = Key::name("pop");
            invoke(rt, free, &POP, &[])?
        };
        if len(rt, free)? == 0 {
            super::super::delete(rt, free_sets, name)?;
        }
    }
    let free_len = if js_truthy(free) { len(rt, free)? } else { 0 };
    let sock_len = free_len + len(rt, used)?;
    if js_truthy(socket) {
        invoke(rt, agent, &REUSE_SOCKET, &[socket, req])?;
        set_request_socket(rt, agent, req, socket)?;
        push(rt, used, socket)?;
        return Ok(());
    }
    let max = prop(rt, agent, &MAX_SOCKETS)?;
    let total = prop(rt, agent, &TOTAL_SOCKET_COUNT)?;
    let max_total = prop(rt, agent, &MAX_TOTAL_SOCKETS)?;
    if (sock_len as f64) < number_of(rt, max)? && number_of(rt, total)? < number_of(rt, max_total)? {
        let callback = bound(rt, Closure::AddRequestSocket, agent, req, Value::UNDEFINED)?;
        invoke(rt, agent, &CREATE_SOCKET, &[req, options, callback])?;
    } else {
        let requests = prop(rt, agent, &REQUESTS)?;
        let mut queue = get(rt, requests, name)?;
        if !js_truthy(queue) {
            queue = super::new_array(rt)?;
            set(rt, requests, name, queue)?;
        }
        put(rt, req, &REQUEST_OPTIONS, options)?;
        push(rt, queue, req)?;
    }
    Ok(())
}

/// `addRequest`'s `createSocket` callback.
///
/// # Errors
/// What the request calls throw.
pub(super) fn on_request_socket(rt: &mut Rt, agent: Value, req: Value, error: Value, socket: Value) -> PyResult<()> {
    if js_truthy(error) {
        after_proxy(rt, error, req)?;
        invoke(rt, req, &ON_SOCKET, &[socket, error])?;
        return Ok(());
    }
    set_request_socket(rt, agent, req, socket)
}

/// `removeSocket`'s `createSocket` callback.
///
/// # Errors
/// What the request and socket calls throw.
pub(super) fn on_retry_socket(rt: &mut Rt, req: Value, error: Value, socket: Value) -> PyResult<()> {
    if js_truthy(error) {
        after_proxy(rt, error, req)?;
        invoke(rt, req, &ON_SOCKET, &[Value::NONE, error])?;
        return Ok(());
    }
    emit(rt, socket, &FREE, &[]).map(drop)
}

/// Node's `handleSocketAfterProxy(err, req)`.
fn after_proxy(rt: &mut Rt, error: Value, req: Value) -> PyResult<()> {
    let code = prop(rt, error, &CODE)?;
    if super::super::str_is(code, "ERR_PROXY_TUNNEL") {
        emit(rt, req, &ERROR, &[error])?;
    }
    Ok(())
}

/// Node's `normalizeServerName(options, req)`.
fn normalize_server_name(rt: &mut Rt, options: Value, req: Value) -> PyResult<()> {
    let servername = prop(rt, options, &SERVERNAME)?;
    if js_truthy(servername) || super::super::str_is(servername, "") {
        return Ok(());
    }
    let host = prop(rt, options, &HOST)?;
    let header = new_str(rt, "host")?;
    let header = invoke(rt, req, &GET_HEADER, &[header])?;
    let name = server_name(rt, host, header)?;
    put(rt, options, &SERVERNAME, name)
}

/// Node's `calculateServerName`: the `Host` header's host part (without brackets or port)
/// or else `host`, and `''` for an IP address. A header that is not an ASCII string goes to
/// the `internal:http` helper, which rejects a non-string and slices UTF-16 text.
fn server_name(rt: &mut Rt, host: Value, header: Value) -> PyResult<Value> {
    let name = if js_truthy(header) {
        let Some(text) = Gc::<Str>::exact(header).filter(|&text| string::is_ascii(text)) else {
            return super::helper(rt, "serverName", &[host, header]);
        };
        let bytes = string::narrow_units(&text).unwrap_or_default();
        let part = match bytes.first() {
            Some(b'[') => bytes.iter().position(|&b| b == b']').map_or(bytes, |end| &bytes[1..end]),
            _ => bytes.split(|&b| b == b':').next().unwrap_or_default(),
        };
        if part.len() == bytes.len() {
            header
        } else {
            // Copied out of the string before the allocation.
            let part = String::from_utf8_lossy(part).into_owned();
            new_str(rt, &part)?
        }
    } else {
        host
    };
    if crate::js_runtime::node::net::family_of_value(rt, name)? == 0 {
        Ok(name)
    } else {
        new_str(rt, "")
    }
}

/// Node's `createSocket(req, options, cb)`.
fn create_socket(rt: &mut Rt, agent: Value, req: Value, options: Value, callback: Value) -> PyResult<()> {
    let merged = super::super::new_null_object(rt)?;
    super::spread(rt, merged, options)?;
    let own = prop(rt, agent, &OPTIONS)?;
    super::spread(rt, merged, own)?;
    let options = merged;
    let socket_path = prop(rt, options, &SOCKET_PATH)?;
    if js_truthy(socket_path) {
        put(rt, options, &PATH, socket_path)?;
    }
    normalize_server_name(rt, options, req)?;
    let mut timeout = prop(rt, req, &TIMEOUT_FIELD)?;
    if absent(timeout) {
        timeout = prop(rt, own, &TIMEOUT_FIELD)?;
    }
    if js_truthy(timeout) {
        put(rt, options, &TIMEOUT_FIELD, timeout)?;
    }
    let name = invoke(rt, agent, &GET_NAME, &[options])?;
    put(rt, options, &AGENT_KEY, name)?;
    put(rt, options, &ENCODING, Value::NONE)?;
    let oncreate = bound(rt, Closure::AgentCreated, agent, options, callback)?;
    if truthy(rt, agent, &KEEP_ALIVE)? {
        let keep_alive = prop(rt, agent, &KEEP_ALIVE)?;
        put(rt, options, &KEEP_ALIVE, keep_alive)?;
        let delay = prop(rt, agent, &KEEP_ALIVE_MSECS)?;
        put(rt, options, &KEEP_ALIVE_DELAY, delay)?;
    }
    let socket = invoke(rt, agent, &CREATE_CONNECTION, &[options, oncreate])?;
    if js_truthy(socket) {
        call_this(rt, oncreate, Value::UNDEFINED, &[Value::NONE, socket])?;
    }
    Ok(())
}

/// `createSocket`'s `oncreate(err, s)`.
///
/// # Errors
/// What the callback throws.
pub(super) fn on_created(rt: &mut Rt, agent: Value, options: Value, callback: Value, error: Value, socket: Value) -> PyResult<()> {
    if js_truthy(error) {
        call_this(rt, callback, Value::UNDEFINED, &[error])?;
        return Ok(());
    }
    let name = invoke(rt, agent, &GET_NAME, &[options])?;
    let sockets = prop(rt, agent, &SOCKETS)?;
    let mut used = get(rt, sockets, name)?;
    if !js_truthy(used) {
        used = super::new_array(rt)?;
        set(rt, sockets, name, used)?;
    }
    push(rt, used, socket)?;
    let total = prop(rt, agent, &TOTAL_SOCKET_COUNT)?;
    let total = super::super::add_number(rt, total, 1)?;
    put(rt, agent, &TOTAL_SOCKET_COUNT, total)?;
    install_listeners(rt, agent, socket, options)?;
    call_this(rt, callback, Value::UNDEFINED, &[Value::NONE, socket]).map(drop)
}

/// Node's `installListeners(agent, s, options)`.
fn install_listeners(rt: &mut Rt, agent: Value, socket: Value, options: Value) -> PyResult<()> {
    for (kind, event) in [
        (Closure::SocketFree, &FREE),
        (Closure::SocketClose, &CLOSE),
        (Closure::SocketTimeout, &TIMEOUT),
        (Closure::SocketRemove, &AGENT_REMOVE),
    ] {
        let listener = bound(rt, kind, agent, socket, options)?;
        listen(rt, socket, &super::ON, event, listener)?;
    }
    if truthy(rt, agent, &ON_KEYLOG)? {
        let forward = bound(rt, Closure::SocketKeylog, agent, socket, Value::UNDEFINED)?;
        listen(rt, socket, &super::ON, &KEYLOG, forward)?;
    }
    Ok(())
}

/// One of `installListeners`' socket listeners.
///
/// # Errors
/// What the agent calls throw.
pub(super) fn socket_listener(rt: &mut Rt, kind: Closure, agent: Value, socket: Value, options: Value, first: Value) -> PyResult<()> {
    match kind {
        Closure::SocketFree => emit(rt, agent, &FREE, &[socket, options]).map(drop),
        Closure::SocketClose => {
            decrement_total(rt, agent)?;
            invoke(rt, agent, &REMOVE_SOCKET, &[socket, options]).map(drop)
        }
        Closure::SocketTimeout => {
            let free_sets = prop(rt, agent, &FREE_SOCKETS)?;
            let names = crate::js_runtime::own_keys(rt, free_sets)?.value(rt);
            for index in 0..len(rt, names)? {
                let name = super::item(rt, names, index)?;
                let free = get(rt, free_sets, name)?;
                for n in 0..len(rt, free)? {
                    if super::item(rt, free, n)? == socket {
                        invoke(rt, socket, &DESTROY, &[])?;
                        return Ok(());
                    }
                }
            }
            Ok(())
        }
        Closure::SocketRemove => {
            decrement_total(rt, agent)?;
            invoke(rt, agent, &REMOVE_SOCKET, &[socket, options])?;
            remove_installed(rt, socket)
        }
        _ => emit(rt, agent, &KEYLOG, &[first, socket]).map(drop),
    }
}

/// `agent.totalSocketCount--`.
fn decrement_total(rt: &mut Rt, agent: Value) -> PyResult<()> {
    let total = prop(rt, agent, &TOTAL_SOCKET_COUNT)?;
    let total = super::super::add_number(rt, total, -1)?;
    put(rt, agent, &TOTAL_SOCKET_COUNT, total)
}

/// `onRemove`'s cleanup: the socket's `close`, `free`, `timeout` and `agentRemove` agent
/// listeners go.
fn remove_installed(rt: &mut Rt, socket: Value) -> PyResult<()> {
    for (kind, event) in [
        (Closure::SocketClose, &CLOSE),
        (Closure::SocketFree, &FREE),
        (Closure::SocketTimeout, &TIMEOUT),
        (Closure::SocketRemove, &AGENT_REMOVE),
    ] {
        static RAW_LISTENERS: Key = Key::name("rawListeners");
        let event_key = event.get(rt)?;
        let key = RAW_LISTENERS.get(rt)?;
        let listeners = super::super::call_method(rt, socket, key, &[event_key])?;
        for index in 0..len(rt, listeners)? {
            let listener = super::item(rt, listeners, index)?;
            if objects::native::get::<super::Bound>(&listener).is_some_and(|record| record.closure() == kind) {
                listen(rt, socket, &super::REMOVE_LISTENER, event, listener)?;
                break;
            }
        }
    }
    Ok(())
}

/// Node's `removeSocket(s, options)`.
fn remove_socket(rt: &mut Rt, agent: Value, socket: Value, options: Value) -> PyResult<()> {
    let name = invoke(rt, agent, &GET_NAME, &[options])?;
    let sockets = prop(rt, agent, &SOCKETS)?;
    let free_sets = prop(rt, agent, &FREE_SOCKETS)?;
    let writable = truthy(rt, socket, &WRITABLE)?;
    for sets in [Some(sockets), (!writable).then_some(free_sets)].into_iter().flatten() {
        let list = get(rt, sets, name)?;
        if js_truthy(list) && super::remove_item(rt, list, socket)? && len(rt, list)? == 0 {
            super::super::delete(rt, sets, name)?;
        }
    }
    let requests = prop(rt, agent, &REQUESTS)?;
    let queue = get(rt, requests, name)?;
    let mut options = options;
    let mut req = Value::UNDEFINED;
    if js_truthy(queue) && len(rt, queue)? > 0 {
        req = super::item(rt, queue, 0)?;
    } else {
        let names = crate::js_runtime::own_keys(rt, requests)?.value(rt);
        if len(rt, names)? > 0 {
            let other = super::item(rt, names, 0)?;
            let used = get(rt, sockets, other)?;
            if !(js_truthy(used) && len(rt, used)? > 0) {
                let queue = get(rt, requests, other)?;
                req = super::item(rt, queue, 0)?;
                options = prop(rt, req, &REQUEST_OPTIONS)?;
            }
        }
    }
    if js_truthy(req) && js_truthy(options) {
        put(rt, req, &REQUEST_OPTIONS, Value::UNDEFINED)?;
        let callback = bound(rt, Closure::RetrySocket, req, Value::UNDEFINED, Value::UNDEFINED)?;
        invoke(rt, agent, &CREATE_SOCKET, &[req, options, callback])?;
    }
    Ok(())
}

/// Node's `keepSocketAlive(socket)`.
fn keep_socket_alive(rt: &mut Rt, agent: Value, socket: Value) -> PyResult<bool> {
    let msecs = prop(rt, agent, &KEEP_ALIVE_MSECS)?;
    invoke(rt, socket, &SET_KEEP_ALIVE, &[Value::TRUE, msecs])?;
    invoke(rt, socket, &UNREF, &[])?;
    let own = prop(rt, agent, &OPTIONS)?;
    let timeout = prop(rt, own, &TIMEOUT_FIELD)?;
    let mut agent_timeout = if js_truthy(timeout) { number_of(rt, timeout)? } else { 0.0 };
    let mut keep = true;
    let message = prop(rt, socket, &HTTP_MESSAGE)?;
    let res = if js_truthy(message) { prop(rt, message, &RES)? } else { Value::UNDEFINED };
    if js_truthy(res) {
        let headers = prop(rt, res, &super::HEADERS)?;
        let hint = prop(rt, headers, &KEEP_ALIVE_HEADER)?;
        if js_truthy(hint) {
            let text = super::text_of(rt, hint)?;
            let mut bytes = Vec::new();
            super::push_latin1(&mut bytes, text);
            if let Some(digits) = bytes.strip_prefix(b"timeout=") {
                let end = digits.iter().position(|byte| !byte.is_ascii_digit()).unwrap_or(digits.len());
                if end > 0 {
                    let seconds: f64 = core::str::from_utf8(&digits[..end]).unwrap_or("0").parse().unwrap_or(0.0);
                    let buffer = prop(rt, agent, &KEEP_ALIVE_BUFFER)?;
                    let server_hint = (seconds * 1000.0 - number_of(rt, buffer)?).max(0.0);
                    if server_hint == 0.0 {
                        keep = false;
                    } else if server_hint < agent_timeout {
                        agent_timeout = server_hint;
                    }
                }
            }
        }
    }
    let current = prop(rt, socket, &TIMEOUT_FIELD)?;
    let agent_timeout = crate::js_runtime::number_value(agent_timeout);
    if !crate::js_runtime::js_strict_eq(current, agent_timeout) {
        invoke(rt, socket, &super::SET_TIMEOUT, &[agent_timeout])?;
    }
    Ok(keep)
}

/// Node's `setRequestSocket(agent, req, socket)`.
fn set_request_socket(rt: &mut Rt, agent: Value, req: Value, socket: Value) -> PyResult<()> {
    invoke(rt, req, &ON_SOCKET, &[socket])?;
    let own = prop(rt, agent, &OPTIONS)?;
    let agent_timeout = prop(rt, own, &TIMEOUT_FIELD)?;
    let agent_timeout = if js_truthy(agent_timeout) { agent_timeout } else { small(0) };
    let timeout = prop(rt, req, &TIMEOUT_FIELD)?;
    if timeout.is_undefined() || crate::js_runtime::js_strict_eq(timeout, agent_timeout) {
        return Ok(());
    }
    invoke(rt, socket, &super::SET_TIMEOUT, &[timeout]).map(drop)
}

/// `is_callable` re-checked for agents passed as options.
pub(super) fn is_agent(rt: &mut Rt, value: Value) -> PyResult<bool> {
    static ADD_REQUEST: Key = Key::name("addRequest");
    let method = prop(rt, value, &ADD_REQUEST)?;
    Ok(is_callable(rt, method))
}

//! `net.Socket`, `net.Server` and the `node:net` functions, ported from Node v26's
//! `lib/net.js` (ADR 0200).
//!
//! Sockets are libuv handles (ADR 0202), not descriptors on the host reactor: a [`Handle`]
//! record stands for Node's `TCP`/`Pipe` handle in `socket._handle` and `server._handle` and
//! owns the `uv_tcp_t`/`uv_pipe_t` of `net_native` plus the per-stream state libuv keeps
//! (reading, the write in flight, byte counts, the connect request).
//!
//! - Reading: `uv_read_start` reads into a shared 64 KiB slab (or the `onread` buffer) and
//!   each batch is pushed to the stream, a `push()` that applies backpressure stopping the
//!   read until `_read` (libuv's `uv__read`).
//! - Writing: `_writeGeneric` queues all its bytes with `uv_write`; the write callback follows
//!   the last byte (libuv's write queue).
//! - Connecting: `dns.lookup`, then each address in turn (`internalConnectMultiple`, happy
//!   eyeballs) with `uv_tcp_connect`/`uv_pipe_connect`.
//! - Timeouts are unreferenced host timers.
//!
//! A handle keeps the loop alive while it is referenced and active, as any libuv handle does.
//! Not here: `BlockList`, `SocketAddress`, IPC and cluster handle passing, and `reusePort`
//! outside the platforms libuv balances on.

use core::cell::Cell;
use core::ffi::c_int;

use abi::Value;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, call, descr, mro};

use super::{Key, add_number, call_method, export_of, get, is_nullish, new_object, next_tick, node_error, number, set, str_is, throw, validate};
use crate::binding::{Slot, This, native};
use crate::js_runtime::net_native;
use crate::js_runtime::ops_helpers::{js_to_number, js_to_string, js_truthy, js_typeof, to_text};
use crate::js_runtime::{
    JS_ERROR_TYPE, JS_RANGE_ERROR_TYPE, JS_TYPE_ERROR_TYPE, buffers, call_this, construct, int_value, is_callable, new_str,
    registered, rust_text, spread_object, state_rt, symbols, vm_of,
};
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

// ---------------------------------------------------------------------------------------
// Keys and per-interpreter state.
// ---------------------------------------------------------------------------------------

static CONNECTING: Key = Key::name("connecting");
static BUN_DRAIN: Key = Key::name("bunDrain");
static HAD_ERROR: Key = Key::name("_hadError");
static K_HANDLE: Key = Key::symbol("kHandle");
static PARENT: Key = Key::name("_parent");
static HOST: Key = Key::name("_host");
static K_TIMEOUT: Key = Key::symbol("timeout");
static CLOSE_AFTER_ERROR: Key = Key::name("_closeAfterHandlingError");
static K_NO_DELAY: Key = Key::symbol("kSetNoDelay");
static K_KEEP_ALIVE: Key = Key::symbol("kSetKeepAlive");
static K_KEEP_ALIVE_DELAY: Key = Key::symbol("kSetKeepAliveInitialDelay");
static K_SET_TOS: Key = Key::symbol("kSetTOS");
static K_PERF_CONNECT: Key = Key::symbol("kPerfHooksNetConnectContext");
/// The `onread` option: the user's buffer (`true` while `buffer()` makes them), its
/// callback, and the buffer factory.
static K_BUFFER: Key = Key::symbol("kBuffer");
static K_BUFFER_CB: Key = Key::symbol("kBufferCb");
static K_BUFFER_GEN: Key = Key::symbol("kBufferGen");
static K_BYTES_READ: Key = Key::symbol("kBytesRead");
static K_BYTES_WRITTEN: Key = Key::symbol("kBytesWritten");
static PENDING_DATA: Key = Key::name("_pendingData");
static PENDING_ENCODING: Key = Key::name("_pendingEncoding");
static SERVER: Key = Key::name("server");
static SERVER_PRIVATE: Key = Key::name("_server");
static SOCKNAME: Key = Key::name("_sockname");
static PEERNAME: Key = Key::name("_peername");
static TIMEOUT: Key = Key::name("timeout");
static ABORTED: Key = Key::name("_aborted");
static RESET_AND_CLOSING: Key = Key::name("resetAndClosing");
static ATTEMPTED: Key = Key::name("autoSelectFamilyAttemptedAddresses");
static READABLE_STATE: Key = Key::name("_readableState");
static WRITABLE_LENGTH: Key = Key::name("writableLength");
static WRITABLE_BUFFER: Key = Key::name("writableBuffer");
static READABLE_FLOWING: Key = Key::name("readableFlowing");
static DESTROYED: Key = Key::name("destroyed");
static READABLE_KEY: Key = Key::name("readable");
static WRITABLE_KEY: Key = Key::name("writable");
static WRITABLE_FINISHED: Key = Key::name("writableFinished");
static WRITABLE_ENDED: Key = Key::name("writableEnded");
static ALLOW_HALF_OPEN: Key = Key::name("allowHalfOpen");
// Options.
static OBJECT_MODE: Key = Key::name("objectMode");
static READABLE_OBJECT_MODE: Key = Key::name("readableObjectMode");
static WRITABLE_OBJECT_MODE: Key = Key::name("writableObjectMode");
static KEEP_ALIVE_DELAY: Key = Key::name("keepAliveInitialDelay");
static EMIT_CLOSE: Key = Key::name("emitClose");
static AUTO_DESTROY: Key = Key::name("autoDestroy");
static DECODE_STRINGS: Key = Key::name("decodeStrings");
static HANDLE_OPTION: Key = Key::name("handle");
static HANDLE_PRIVATE: Key = Key::name("_handle");
static FD: Key = Key::name("fd");
static NO_DELAY: Key = Key::name("noDelay");
static KEEP_ALIVE: Key = Key::name("keepAlive");
static TYPE_OF_SERVICE: Key = Key::name("typeOfService");
static PAUSE_ON_CREATE: Key = Key::name("pauseOnCreate");
static MANUAL_START: Key = Key::name("manualStart");
static SIGNAL: Key = Key::name("signal");
static ABORTED_FLAG: Key = Key::name("aborted");
static PATH: Key = Key::name("path");
static PORT: Key = Key::name("port");
static HOST_OPTION: Key = Key::name("host");
static LOCAL_ADDRESS: Key = Key::name("localAddress");
static LOCAL_PORT: Key = Key::name("localPort");
static AUTO_SELECT: Key = Key::name("autoSelectFamily");
static AUTO_SELECT_TIMEOUT: Key = Key::name("autoSelectFamilyAttemptTimeout");
static LOOKUP: Key = Key::name("lookup");
static FAMILY: Key = Key::name("family");
static HINTS: Key = Key::name("hints");
static ALL: Key = Key::name("all");
static ADDRESS: Key = Key::name("address");
static TIMEOUT_OPTION: Key = Key::name("timeout");
static BACKLOG: Key = Key::name("backlog");
static IPV6_ONLY: Key = Key::name("ipv6Only");
static REUSE_PORT: Key = Key::name("reusePort");
static HIGH_WATER_MARK: Key = Key::name("highWaterMark");
static READABLE_HWM: Key = Key::name("readableHighWaterMark");
static WRITABLE_HWM: Key = Key::name("writableHighWaterMark");
static PAUSE_ON_CONNECT: Key = Key::name("pauseOnConnect");
static CHUNK: Key = Key::name("chunk");
static ENCODING: Key = Key::name("encoding");
// Methods and events.
static ON: Key = Key::name("on");
static ONCE: Key = Key::name("once");
static OFF: Key = Key::name("off");
static REMOVE_LISTENER: Key = Key::name("removeListener");
static LISTENER_COUNT: Key = Key::name("listenerCount");
static PUSH: Key = Key::name("push");
static READ: Key = Key::name("read");
static RESUME: Key = Key::name("resume");
static PAUSE: Key = Key::name("pause");
static DESTROY: Key = Key::name("destroy");
static END: Key = Key::name("end");
static IS_PAUSED: Key = Key::name("isPaused");
static UNDESTROY: Key = Key::name("_undestroy");
static UNREF_TIMER: Key = Key::name("_unrefTimer");
static ON_TIMEOUT: Key = Key::name("_onTimeout");
static FINAL: Key = Key::name("_final");
static READ_METHOD: Key = Key::name("_read");
static WRITE_METHOD: Key = Key::name("_write");
static WRITE_GENERIC: Key = Key::name("_writeGeneric");
static WRITE_PUBLIC: Key = Key::name("write");
static REF: Key = Key::name("ref");
static UNREF: Key = Key::name("unref");
static CLOSE: Key = Key::name("close");
static REFRESH: Key = Key::name("refresh");
static LISTEN2: Key = Key::name("_listen2");
static EMIT_CLOSE_IF_DRAINED: Key = Key::name("_emitCloseIfDrained");
static GETSOCKNAME: Key = Key::name("_getsockname");
static GETPEERNAME: Key = Key::name("_getpeername");
static BYTES_DISPATCHED: Key = Key::name("_bytesDispatched");
static EV_CONNECT: Key = Key::name("connect");
static EV_READY: Key = Key::name("ready");
static EV_DATA: Key = Key::name("data");
static EV_END: Key = Key::name("end");
static EV_CLOSE: Key = Key::name("close");
static EV_ERROR: Key = Key::name("error");
static EV_TIMEOUT: Key = Key::name("timeout");
static EV_FINISH: Key = Key::name("finish");
static EV_LOOKUP: Key = Key::name("lookup");
static EV_LISTENING: Key = Key::name("listening");
static EV_CONNECTION: Key = Key::name("connection");
static EV_DROP: Key = Key::name("drop");
static BLOCK_LIST: Key = Key::name("blockList");
static ONCONNECTION: Key = Key::name("onconnection");
static SET_NO_DELAY: Key = Key::name("setNoDelay");
static SET_KEEP_ALIVE: Key = Key::name("setKeepAlive");
static EV_ATTEMPT: Key = Key::name("connectionAttempt");
static EV_ATTEMPT_FAILED: Key = Key::name("connectionAttemptFailed");
static EV_ATTEMPT_TIMEOUT: Key = Key::name("connectionAttemptTimeout");
// Readable and writable state fields the fast paths read.
static FLOWING: Key = Key::name("flowing");
static LENGTH: Key = Key::name("length");
static DECODER: Key = Key::name("decoder");
static ENDED: Key = Key::name("ended");
static END_EMITTED: Key = Key::name("endEmitted");
static ERRORED: Key = Key::name("errored");
static PAUSED: Key = Key::name("paused");
static READING: Key = Key::name("reading");
static DATA_EMITTED: Key = Key::name("dataEmitted");
static MULTI_AWAIT_DRAIN: Key = Key::name("multiAwaitDrain");
static AWAIT_DRAIN_WRITERS: Key = Key::name("awaitDrainWriters");
static CLEAR: Key = Key::name("clear");
// Server fields.
static CONNECTIONS: Key = Key::name("_connections");
static USING_WORKERS: Key = Key::name("_usingWorkers");
static WORKERS: Key = Key::name("_workers");
static UNREF_FIELD: Key = Key::name("_unref");
static LISTENING_ID: Key = Key::name("_listeningId");
static PIPE_NAME: Key = Key::name("_pipeName");
static CONNECTION_KEY: Key = Key::name("_connectionKey");
static MAX_CONNECTIONS: Key = Key::name("maxConnections");
static REJECTION: Key = Key::registered("nodejs.rejection");

/// `net.Socket`'s base, `stream.Duplex`, and the `Duplex.prototype` methods the fast paths
/// stand in for.
static DUPLEX: StateKey = StateKey::new("js.node.net.duplex");
static DUPLEX_WRITE: StateKey = StateKey::new("js.node.net.duplexWrite");
static DUPLEX_END: StateKey = StateKey::new("js.node.net.duplexEnd");
static DUPLEX_PUSH: StateKey = StateKey::new("js.node.net.duplexPush");
static DUPLEX_RESUME: StateKey = StateKey::new("js.node.net.duplexResume");
static DUPLEX_PAUSE: StateKey = StateKey::new("js.node.net.duplexPause");
static DUPLEX_READ: StateKey = StateKey::new("js.node.net.duplexRead");
/// `Socket.prototype`'s own `write`, `_write`, `_read` and `resume`, which the fast paths
/// require.
static SOCKET_WRITE: StateKey = StateKey::new("js.node.net.socketWrite");
static SOCKET_WRITE_ONE: StateKey = StateKey::new("js.node.net.socketWriteOne");
static SOCKET_READ: StateKey = StateKey::new("js.node.net.socketRead");
static SOCKET_RESUME: StateKey = StateKey::new("js.node.net.socketResume");
/// `Buffer`, which wraps the bytes read.
static BUFFER: StateKey = StateKey::new("js.node.net.buffer");
/// The `ArrayBuffer` reads go into and the offset of its free part.
static POOL: StateKey = StateKey::new("js.node.net.pool");
static POOL_OFFSET: StateKey = StateKey::new("js.node.net.poolOffset");
/// `--network-family-autoselection` and its attempt timeout (ms).
static AUTO_SELECT_DEFAULT: StateKey = StateKey::new("js.node.net.autoSelectFamily");
static AUTO_SELECT_TIMEOUT_DEFAULT: StateKey = StateKey::new("js.node.net.autoSelectFamilyAttemptTimeout");

/// The size of a read slab, and the room below which a fresh slab replaces it.
const POOL_SIZE: usize = 65536;
const MIN_READ: usize = 16384;
/// Node's `TIMEOUT_MAX`: longer delays become 1 ms.
const TIMEOUT_MAX: f64 = 2_147_483_647.0;

// ---------------------------------------------------------------------------------------
// Small helpers.
// ---------------------------------------------------------------------------------------

/// `obj[key]`.
fn field(rt: &mut Rt, obj: Value, key: &'static Key) -> PyResult<Value> {
    let key = key.get(rt)?;
    get(rt, obj, key)
}

/// `obj[key] = value`.
fn assign(rt: &mut Rt, obj: Value, key: &'static Key, value: Value) -> PyResult<()> {
    let key = key.get(rt)?;
    set(rt, obj, key, value)
}

/// `obj[key](...args)`.
fn invoke(rt: &mut Rt, obj: Value, key: &'static Key, args: &[Value]) -> PyResult<Value> {
    let key = key.get(rt)?;
    call_method(rt, obj, key, args)
}

/// `obj.emit(event, ...args)`.
fn emit(rt: &mut Rt, obj: Value, event: &'static Key, args: &[Value]) -> PyResult<Value> {
    let event = event.get(rt)?;
    super::emit_value(rt, obj, event, args)
}

/// `obj.once(event, listener)`.
fn once(rt: &mut Rt, obj: Value, event: &'static Key, listener: Value) -> PyResult<()> {
    let event = event.get(rt)?;
    invoke(rt, obj, &ONCE, &[event, listener]).map(drop)
}

/// A per-interpreter value.
fn state(rt: &Rt, key: &'static StateKey) -> Value {
    state_rt(rt, key)
}

/// Sets a per-interpreter value.
fn set_state(rt: &mut Rt, key: &'static StateKey, value: Value) {
    vm_of(rt).set_state(key, value);
}

/// A fresh JS string.
fn text(rt: &mut Rt, value: &str) -> PyResult<Value> {
    new_str(rt, value)
}

/// `typeof value === 'object' && value !== null`.
fn is_object(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if !value.is_heap() || value.is_str() {
        return Ok(false);
    }
    let kind = js_typeof(rt, value)?;
    Ok(str_is(kind, "object"))
}

/// `typeof value === 'number'`.
fn is_number(value: Value) -> bool {
    value.is_int() || value.is_float()
}

/// The number `value` holds (`NaN` for anything else).
fn number_of(value: Value) -> f64 {
    if value.is_int() {
        value.as_int() as f64
    } else if value.is_float() {
        value.as_f64()
    } else {
        f64::NAN
    }
}

/// Whether `value` is one of the strings in `names`.
fn is_one_of(value: Value, names: &[&str]) -> bool {
    names.iter().any(|name| str_is(value, name))
}

/// `~~(value / 1000)`: a delay in ms as whole seconds (`NaN` and infinities give 0).
fn whole_seconds(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let ms = if value.is_undefined() { f64::NAN } else { js_to_number(rt, value)? };
    Ok(crate::js_runtime::ops_helpers::js_to_int32_f64(ms / 1000.0))
}

/// A native function bound to `env`: `def`'s body receives `env` as its receiver, so a
/// callback can carry the values a JS closure would capture.
fn bound(rt: &mut Rt, def: &'static MethodDef, env: Value) -> PyResult<Value> {
    descr::new_native_function(rt, def, env)
}

/// A guest array as a closure's captured values.
fn env(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    list::from_slice(rt, values)
}

/// Item `index` of a closure environment made by [`env`].
fn env_item(env: Value, index: usize) -> Value {
    Gc::<List>::exact(env).and_then(|items| list::item_at(items, index)).unwrap_or(Value::UNDEFINED)
}

/// Item `index` of a guest array, read through the array protocol for anything else.
fn item(rt: &mut Rt, array: Value, index: usize) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(array) {
        return Ok(list::item_at(items, index).unwrap_or(Value::UNDEFINED));
    }
    get(rt, array, number(index as f64))
}

/// The length of an array-like.
fn length_of(rt: &mut Rt, array: Value) -> PyResult<usize> {
    if let Some(items) = Gc::<List>::exact(array) {
        return Ok(list::len(items));
    }
    Ok(super::length(rt, array)? as usize)
}

/// A native whose body takes `this` first, as a JS function using `this` would.
const fn receiver_function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f }).with_js_receiver()
}

/// A native whose body takes its bound environment and the call's arguments.
const fn closure(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// `process.nextTick(def, ...args)` for a native callback.
fn tick(rt: &mut Rt, def: &'static MethodDef, args: &[Value]) -> PyResult<()> {
    let callback = bound(rt, def, Value::NONE)?;
    next_tick(rt, callback, args)
}

/// `setImmediate(def, ...args)` for a native callback (the loop's check phase stands for
/// libuv's close phase).
fn immediate(rt: &mut Rt, def: &'static MethodDef, args: &[Value]) -> PyResult<()> {
    let callback = bound(rt, def, Value::NONE)?;
    let mut all = Vec::with_capacity(args.len() + 1);
    all.push(callback);
    all.extend_from_slice(args);
    loop_call(rt, "callSoon", &all).map(drop)
}

/// `setTimeout(callback, ms, ...args)`, unreferenced when `unref`.
fn timer(rt: &mut Rt, callback: Value, ms: f64, unref: bool, args: &[Value]) -> PyResult<Value> {
    let mut all = Vec::with_capacity(args.len() + 3);
    all.extend_from_slice(&[number(ms), callback, Value::FALSE]);
    all.extend_from_slice(args);
    let handle = loop_call(rt, "callLater", &all)?;
    if unref {
        invoke(rt, handle, &UNREF, &[])?;
    }
    Ok(handle)
}

/// Calls the `internal:loop` function `name` (served by the host, not the module loader).
fn loop_call(rt: &mut Rt, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let module = crate::js_runtime::host::loop_module(vm_of(rt))?;
    let key = crate::js_runtime::name(rt, name)?;
    let function = super::get(rt, module, key)?;
    call_this(rt, function, Value::UNDEFINED, args)
}

/// `clearTimeout(handle)` (nothing for `null`/`undefined`).
fn clear_timer(rt: &mut Rt, handle: Value) -> PyResult<()> {
    if is_nullish(handle) {
        return Ok(());
    }
    invoke(rt, handle, &CLOSE, &[]).map(drop)
}

/// Runs the initializer of the class `base` on `this`, as `super(...args)` and ES5
/// `Base.call(this, ...args)` do.
fn base_init(rt: &mut Rt, base: Value, this: Value, args: &[Value]) -> PyResult<()> {
    let Some(ty) = Gc::<Type>::downcast(base) else {
        return Err(crate::js_runtime::type_error(rt, "Class extends value is not a constructor"));
    };
    let Some(init) = mro::lookup_name(rt, ty, Name::Init) else { return Ok(()) };
    call::call_with_self(rt, init, this, args, Value::NONE).map(drop)
}

// ---------------------------------------------------------------------------------------
// Errors (Node's `ErrnoException`, `ExceptionWithHostPort`, `UVExceptionWithHostPort`).
// ---------------------------------------------------------------------------------------

/// `new <class>(message)` for one of the error classes.
fn new_error(rt: &mut Rt, class: &'static TypeKey, message: &str) -> PyResult<Value> {
    let class = registered(rt, class)?.value(rt);
    let message = text(rt, message)?;
    construct(rt, class, &[message])
}

/// libuv's `[code, message]` for the errno `errno`.
fn uv_code(rt: &mut Rt, errno: c_int) -> PyResult<(Value, String)> {
    let pair = crate::js_runtime::node::call_export(rt, "internal:errors", "uvErrmapGet", &[int_value(i64::from(errno))])?;
    let code = item(rt, pair, 0)?;
    let message = item(rt, pair, 1)?;
    let message = to_text(rt, message)?;
    Ok((code, message))
}

/// Sets `errno` (negative, as libuv's), `code` and `syscall` on `error`, in Node's order.
fn describe(rt: &mut Rt, error: Value, errno: c_int, code: Value, syscall: &str, errno_first: bool) -> PyResult<()> {
    let errno = int_value(-i64::from(errno));
    if errno_first {
        set_named(rt, error, "errno", errno)?;
        set_named(rt, error, "code", code)?;
    } else {
        set_named(rt, error, "code", code)?;
        set_named(rt, error, "errno", errno)?;
    }
    let syscall = text(rt, syscall)?;
    set_named(rt, error, "syscall", syscall)
}

/// `obj[name] = value` for a property name known at compile time.
fn set_named(rt: &mut Rt, obj: Value, name: &'static str, value: Value) -> PyResult<()> {
    let key = crate::js_runtime::name(rt, name)?;
    set(rt, obj, key, value)
}

/// Node's `ErrnoException(err, syscall, original)`: `${syscall} ${code}`.
fn errno_exception(rt: &mut Rt, errno: c_int, syscall: &str) -> PyResult<Value> {
    let (code, _) = uv_code(rt, errno)?;
    let shown = to_text(rt, code)?;
    let error = new_error(rt, &JS_ERROR_TYPE, &format!("{syscall} {shown}"))?;
    describe(rt, error, errno, code, syscall, true)?;
    Ok(error)
}

/// ` ${address}:${port}` or ` ${address}`, as Node's host-and-port errors print them.
fn host_port_details(rt: &mut Rt, address: Value, port: Value) -> PyResult<String> {
    let port_number = number_of(port);
    if port_number > 0.0 {
        let (address, port) = (to_text(rt, address)?, to_text(rt, port)?);
        return Ok(format!(" {address}:{port}"));
    }
    if js_truthy(address) {
        let address = to_text(rt, address)?;
        return Ok(format!(" {address}"));
    }
    Ok(String::new())
}

/// Sets `address`, then `port` when truthy, on a host-and-port error.
fn add_host_port(rt: &mut Rt, error: Value, address: Value, port: Value) -> PyResult<()> {
    set_named(rt, error, "address", address)?;
    if js_truthy(port) {
        set_named(rt, error, "port", port)?;
    }
    Ok(())
}

/// Node's `ExceptionWithHostPort(err, syscall, address, port, additional)`.
fn exception_with_host_port(rt: &mut Rt, errno: c_int, syscall: &str, address: Value, port: Value, additional: Option<String>) -> PyResult<Value> {
    let (code, _) = uv_code(rt, errno)?;
    let shown = to_text(rt, code)?;
    let mut details = host_port_details(rt, address, port)?;
    if let Some(additional) = additional {
        details.push_str(&format!(" - Local ({additional})"));
    }
    let error = new_error(rt, &JS_ERROR_TYPE, &format!("{syscall} {shown}{details}"))?;
    describe(rt, error, errno, code, syscall, true)?;
    add_host_port(rt, error, address, port)?;
    Ok(error)
}

/// Node's `UVExceptionWithHostPort(err, syscall, address, port)`: with libuv's message.
fn uv_exception_with_host_port(rt: &mut Rt, errno: c_int, syscall: &str, address: Value, port: Value) -> PyResult<Value> {
    let (code, message) = uv_code(rt, errno)?;
    let shown = to_text(rt, code)?;
    let details = host_port_details(rt, address, port)?;
    let error = new_error(rt, &JS_ERROR_TYPE, &format!("{syscall} {shown}: {message}{details}"))?;
    describe(rt, error, errno, code, syscall, false)?;
    add_host_port(rt, error, address, port)?;
    Ok(error)
}

/// Node's coded error `code` with `message`, of the class `class` (`Error` by default).
fn coded(rt: &mut Rt, code: &str, message: &str, class: Option<&'static TypeKey>) -> PyResult<Value> {
    let (code, message) = (text(rt, code)?, text(rt, message)?);
    match class {
        Some(class) => {
            let class = registered(rt, class)?.value(rt);
            node_error(rt, "codedError", &[code, message, class])
        }
        None => node_error(rt, "codedError", &[code, message]),
    }
}

/// Throws Node's coded error.
fn throw_coded(rt: &mut Rt, code: &str, message: &str, class: Option<&'static TypeKey>) -> objects::Raised {
    match coded(rt, code, message, class) {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// Throws `ERR_INVALID_ARG_VALUE(name, value[, reason])`.
fn throw_invalid_value(rt: &mut Rt, name: &str, value: Value, reason: Option<&str>) -> objects::Raised {
    let made = (|| {
        let name = text(rt, name)?;
        match reason {
            Some(reason) => {
                let reason = text(rt, reason)?;
                node_error(rt, "invalidArgValue", &[name, value, reason])
            }
            None => node_error(rt, "invalidArgValue", &[name, value]),
        }
    })();
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// `validate<name>(value, label, ...extra)` from `internal:validators`.
fn validate_named(rt: &mut Rt, validator: &'static str, value: Value, label: &str, extra: &[Value]) -> PyResult<()> {
    let label = text(rt, label)?;
    let mut args = Vec::with_capacity(extra.len() + 2);
    args.extend_from_slice(&[value, label]);
    args.extend_from_slice(extra);
    validate(rt, validator, &args)
}

/// Node's `validatePort(port, name)`: the port as a number.
fn validate_port(rt: &mut Rt, port: Value, name: &str) -> PyResult<i32> {
    let blank = Gc::<Str>::exact(port).is_some_and(|text| rust_text(text).trim().is_empty());
    let n = if is_number(port) || port.is_str() { js_to_number(rt, port)? } else { f64::NAN };
    if blank || !(n.fract() == 0.0 && (0.0..=65535.0).contains(&n)) {
        let shown = crate::js_runtime::node::call_export(rt, "internal:errors", "determineSpecificType", &[port])?;
        let shown = to_text(rt, shown)?;
        return Err(throw_coded(rt, "ERR_SOCKET_BAD_PORT", &format!("{name} should be >= 0 and < 65536. Received {shown}."), Some(&JS_RANGE_ERROR_TYPE)));
    }
    Ok(n as i32)
}

/// Node's `toNumber`: `Number(x)` when it is at least 0, else `false`.
fn to_number(rt: &mut Rt, value: Value) -> PyResult<Option<f64>> {
    let n = js_to_number(rt, value)?;
    Ok((n >= 0.0).then_some(n))
}

/// Node's `isPipeName`: a string that is not a non-negative number.
fn is_pipe_name(rt: &mut Rt, value: Value) -> PyResult<bool> {
    Ok(value.is_str() && to_number(rt, value)?.is_none())
}

// ---------------------------------------------------------------------------------------
// IP addresses (Node's `isIP`).
// ---------------------------------------------------------------------------------------

/// `4` for an IPv4 address, `6` for an IPv6 one (with an optional zone), else `0`.
fn ip_family(input: &str) -> u8 {
    if is_ipv4(input) {
        4
    } else if is_ipv6(input) {
        6
    } else {
        0
    }
}

/// Node's IPv4 pattern: four decimal octets without leading zeros.
fn is_ipv4(input: &str) -> bool {
    let mut parts = 0;
    for part in input.split('.') {
        parts += 1;
        let valid = !part.is_empty()
            && part.len() <= 3
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && !(part.len() > 1 && part.starts_with('0'))
            && part.parse::<u16>().is_ok_and(|n| n <= 255);
        if !valid {
            return false;
        }
    }
    parts == 4
}

/// Node's IPv6 pattern, with an optional `%zone` of `[0-9a-zA-Z-.:]`.
fn is_ipv6(input: &str) -> bool {
    let (address, zone) = match input.split_once('%') {
        Some((address, zone)) => (address, Some(zone)),
        None => (input, None),
    };
    if zone.is_some_and(|zone| zone.is_empty() || !zone.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b':'))) {
        return false;
    }
    if address.ends_with(|c: char| c.is_ascii_digit() || c == '.') && address.contains('.') {
        // An embedded IPv4 tail must be Node's IPv4 form, not the lenient forms Rust takes.
        let tail = address.rsplit(':').next().unwrap_or_default();
        if !is_ipv4(tail) {
            return false;
        }
    }
    address.parse::<std::net::Ipv6Addr>().is_ok()
}

/// The text of `value` (`${value}`) as an IP family: 0, 4 or 6. `isIP` and `node:http`'s
/// server-name check use it.
pub(super) fn family_of_value(rt: &mut Rt, value: Value) -> PyResult<u8> {
    let shown = match Gc::<Str>::exact(value) {
        Some(text) => rust_text(text),
        None => {
            let converted = js_to_string(rt, value)?;
            Gc::<Str>::exact(converted).map(rust_text).unwrap_or_default()
        }
    };
    Ok(ip_family(&shown))
}

/// `isIP(input)`: 4, 6 or 0.
#[native(js = "isIP")]
fn is_ip(rt: &mut Rt, input: Value) -> PyResult<Value> {
    family_of_value(rt, input).map(|family| int_value(i64::from(family)))
}

/// `isIPv4(input)`.
#[native(js = "isIPv4")]
fn is_ipv4_export(rt: &mut Rt, input: Value) -> PyResult<bool> {
    Ok(family_of_value(rt, input)? == 4)
}

/// `isIPv6(input)`.
#[native(js = "isIPv6")]
fn is_ipv6_export(rt: &mut Rt, input: Value) -> PyResult<bool> {
    Ok(family_of_value(rt, input)? == 6)
}

/// `'IPv4'`/`'IPv6'` for a family number.
fn family_name(family: u8) -> &'static str {
    if family == 6 { "IPv6" } else { "IPv4" }
}

// ---------------------------------------------------------------------------------------
// The handle.
// ---------------------------------------------------------------------------------------

/// Node's `TCP`/`Pipe` handle (`socket._handle`, `server._handle`): one socket descriptor on
/// the host reactor, with the state libuv keeps for a stream.
#[native(subclass, module = "net", name = "TCP")]
struct Handle {
    /// The socket or server it serves (`handle[owner_symbol]`).
    owner: Slot,
    /// A Unix-domain socket (Node's `Pipe`).
    pipe: bool,
    /// The address of the libuv stream (`uv_tcp_t`/`uv_pipe_t`), 0 once closed: a payload
    /// field holds scalars, so the pointer's provenance is exposed ([`Handle::socket`]).
    uv: Cell<usize>,
    /// The registry id of this handle in its interpreter (0 before registration).
    id: Cell<u64>,
    /// Whether the handle keeps the loop alive while it waits (`ref`/`unref`).
    refed: Cell<bool>,
    /// A listening socket: readiness means connections to accept.
    listening: Cell<bool>,
    /// A connection under way.
    connecting: Cell<bool>,
    /// Between `readStart` and `readStop`.
    reading: Cell<bool>,
    /// The peer ended its side.
    eof: Cell<bool>,
    /// The write in flight: its byte count and the callback to run when libuv took it.
    queued: Cell<usize>,
    write_cb: Slot,
    /// The `_final` callback waiting for the shutdown to complete.
    shutdown_cb: Slot,
    /// Close with a TCP reset (`resetAndDestroy`).
    reset_on_close: Cell<bool>,
    bytes_read: Cell<f64>,
    bytes_written: Cell<f64>,
    /// The connect request in flight ([`Request`]).
    request: Slot,
    /// The path a pipe server bound, removed on close as libuv does.
    bound_path: Slot,
}

#[native(js)]
impl Handle {
    /// The descriptor (`uv_fileno`; `-1` once closed).
    #[getter]
    fn fd(&self) -> Value {
        let uv = self.socket();
        int_value(if uv.is_null() { -1 } else { i64::from(net_native::fileno(uv)) })
    }

    /// Bytes read so far.
    #[getter]
    fn bytes_read(&self) -> f64 {
        self.bytes_read.get()
    }

    /// Bytes handed to the handle for writing so far.
    #[getter]
    fn bytes_written(&self) -> f64 {
        self.bytes_written.get()
    }

    /// Bytes of the write in flight still waiting for the kernel.
    #[getter]
    fn write_queue_size(&self) -> f64 {
        self.queued.get() as f64
    }

    /// Whether reading is on.
    #[getter]
    fn reading(&self) -> bool {
        self.reading.get()
    }

    /// Closes the stream; `callback` runs from the event loop afterwards.
    fn close(&self, _this: This, rt: &mut Rt, callback: Value) -> PyResult<()> {
        close_stream(rt, self)?;
        if is_callable(rt, callback) {
            immediate(rt, &CALL_LATER, &[callback])?;
        }
        Ok(())
    }

    /// Keeps the loop alive while the handle waits.
    #[native(js = "ref")]
    fn add_ref(&self) -> PyResult<()> {
        self.refed.set(true);
        sync_ref(self);
        Ok(())
    }

    /// Lets the loop end while the handle waits.
    fn unref(&self) -> PyResult<()> {
        self.refed.set(false);
        sync_ref(self);
        Ok(())
    }

    /// Whether the handle keeps the loop alive.
    fn has_ref(&self) -> bool {
        self.refed.get()
    }

    /// Starts reading.
    fn read_start(&self, rt: &mut Rt) -> PyResult<Value> {
        start_reading(rt, self)?;
        Ok(int_value(0))
    }

    /// Stops reading.
    fn read_stop(&self) -> PyResult<Value> {
        stop_reading(self);
        Ok(int_value(0))
    }

    /// Fills `out` with the local address: 0 or a negative errno.
    fn getsockname(&self, rt: &mut Rt, out: Value) -> PyResult<Value> {
        fill_endpoint(rt, self, out, false)
    }

    /// Fills `out` with the peer's address: 0 or a negative errno.
    fn getpeername(&self, rt: &mut Rt, out: Value) -> PyResult<Value> {
        fill_endpoint(rt, self, out, true)
    }

    /// Node's `onconnection` of a listening handle: `status` (0 or a negative errno) of an
    /// accept, and the handle of the accepted connection.
    #[native(js = "onconnection")]
    fn on_connection(&self, rt: &mut Rt, status: Value, client: Value) -> PyResult<()> {
        let server = self.owner.get();
        if js_truthy(status) {
            let errno = crate::js_runtime::ops_helpers::js_to_int32(rt, status)?;
            let error = errno_exception(rt, -errno, "accept")?;
            return emit(rt, server, &EV_ERROR, &[error]).map(drop);
        }
        on_connection(rt, server, client)
    }

    /// Bun's TCP API returns the accepted byte count instead of buffering the suffix.
    #[native(js = "_writeDirect")]
    fn write_direct(&self, rt: &mut Rt, data: Value) -> PyResult<Value> {
        let written = buffers::with_source(rt, data, |_, bytes| {
            let sock = self.socket();
            Ok(if sock.is_null() { -libc::EBADF } else { net_native::write_direct(sock, bytes) })
        })?;
        if written > 0 {
            self.bytes_written.set(self.bytes_written.get() + f64::from(written));
            unref_timer(rt, self.owner.get())?;
        }
        Ok(int_value(i64::from(written)))
    }

    /// Bun's shutdown(true) stops only reads.
    #[native(js = "_shutdownRead")]
    fn shutdown_read(&self) {
        let sock = self.socket();
        if !sock.is_null() {
            self.reading.set(false);
            self.eof.set(true);
            net_native::shutdown_read(sock);
        }
    }

    #[native(js = "_setTypeOfService")]
    fn set_type_of_service(&self, tos: i32) -> i32 {
        let sock = self.socket();
        if sock.is_null() { -libc::EBADF } else if self.pipe { -libc::ENOTSUP } else { net_native::set_type_of_service(sock, tos) }
    }

    #[native(js = "_getTypeOfService")]
    fn get_type_of_service(&self) -> i32 {
        let sock = self.socket();
        if sock.is_null() { -libc::EBADF } else if self.pipe { -libc::ENOTSUP } else { net_native::type_of_service(sock) }
    }

    /// Turns Nagle's algorithm off or on: 0 or a negative errno.
    fn set_no_delay(&self, enable: bool) -> Value {
        let uv = self.socket();
        int_value(if uv.is_null() { -i64::from(libc::EBADF) } else { i64::from(net_native::set_no_delay(uv, enable)) })
    }

    /// Turns keep-alive on or off: 0 or a negative errno.
    fn set_keep_alive(&self, enable: bool, seconds: i32) -> Value {
        let uv = self.socket();
        int_value(if uv.is_null() { -i64::from(libc::EBADF) } else { i64::from(net_native::set_keep_alive(uv, enable, u32::try_from(seconds).unwrap_or(0))) })
    }
}

impl Handle {
    /// A handle of `owner` over the libuv stream `uv`.
    fn new(owner: Value, pipe: bool, uv: *mut net_native::Socket) -> Self {
        Self {
            owner: Slot::new(owner),
            pipe,
            uv: Cell::new(uv.expose_provenance()),
            id: Cell::new(0),
            refed: Cell::new(true),
            listening: Cell::new(false),
            connecting: Cell::new(false),
            reading: Cell::new(false),
            eof: Cell::new(false),
            queued: Cell::new(0),
            write_cb: Slot::new(Value::NONE),
            shutdown_cb: Slot::new(Value::NONE),
            reset_on_close: Cell::new(false),
            bytes_read: Cell::new(0.0),
            bytes_written: Cell::new(0.0),
            request: Slot::new(Value::NONE),
            bound_path: Slot::new(Value::NONE),
        }
    }

    /// The libuv stream, or null once closed.
    fn socket(&self) -> *mut net_native::Socket {
        core::ptr::with_exposed_provenance_mut(self.uv.get())
    }
}

/// The ids of registered handles, unique for the process.
static NEXT_HANDLE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// `socket._handle`'s registry: the id of every live handle to its record, rooted by the
/// interpreter so a queued libuv event can reach its handle during a dispatch.
static NET_HANDLES: StateKey = StateKey::new("js.node.net.handles");

/// The handle registry, made on first use.
fn registry(rt: &mut Rt) -> PyResult<Value> {
    let existing = state(rt, &NET_HANDLES);
    if !existing.is_unbound() {
        return Ok(existing);
    }
    let value = new_object(rt)?;
    set_state(rt, &NET_HANDLES, value);
    Ok(value)
}

/// Records `handle_value` under its id.
fn register_handle(rt: &mut Rt, handle_value: Value, id: u64) -> PyResult<()> {
    let reg = registry(rt)?;
    set(rt, reg, int_value(id as i64), handle_value)
}

/// Drops the record of `id` (`0`: none).
fn unregister_handle(rt: &mut Rt, id: u64) -> PyResult<()> {
    if id == 0 {
        return Ok(());
    }
    let reg = registry(rt)?;
    set(rt, reg, int_value(id as i64), Value::NONE)
}

/// The record of `id`, or `undefined`.
fn registered_handle(rt: &mut Rt, id: u64) -> PyResult<Value> {
    let reg = registry(rt)?;
    get(rt, reg, int_value(id as i64))
}

/// A fresh libuv stream handle of `pipe`'s kind, registered under a new id.
fn new_handle(rt: &mut Rt, owner: Value, pipe: bool) -> PyResult<Value> {
    let event_loop = crate::js_runtime::host::io_loop(vm_of(rt))?;
    let created = if pipe { net_native::pipe(event_loop) } else { net_native::tcp(event_loop) };
    let sock = match created {
        Ok(sock) => sock,
        Err(errno) => {
            let exception = errno_exception(rt, -errno, "socket")?;
            return Err(throw(rt, exception));
        }
    };
    adopt_handle(rt, owner, sock, pipe)
}

/// Wraps an existing libuv stream `sock` in a JS handle, registered under a new id.
fn adopt_handle(rt: &mut Rt, owner: Value, sock: *mut net_native::Socket, pipe: bool) -> PyResult<Value> {
    Handle::JS.install(vm_of(rt))?;
    let handle_value = crate::binding::class_instance(rt, &Handle::JS, Handle::new(owner, pipe, sock))?;
    let id = NEXT_HANDLE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if let Some(handle) = handle_of(rt, &handle_value) {
        handle.id.set(id);
    }
    net_native::set_id(sock, id);
    register_handle(rt, handle_value, id)?;
    // A running asyncio loop must watch this thread's libuv loop now that a handle is live.
    crate::js_runtime::host::attach_running(vm_of(rt))?;
    Ok(handle_value)
}

/// The handle record `value` holds, if it is one.
fn handle_of<'a>(rt: &Rt, value: &'a Value) -> Option<&'a Handle> {
    crate::binding::class_payload::<Handle>(rt, value)
}

/// `socket[kHandle]`.
fn socket_handle(rt: &mut Rt, socket: Value) -> PyResult<Value> {
    field(rt, socket, &K_HANDLE)
}

/// Fills `out` with `{ address, family, port }` of one end of `handle`'s socket.
fn fill_endpoint(rt: &mut Rt, handle: &Handle, out: Value, peer: bool) -> PyResult<Value> {
    let sock = handle.socket();
    if sock.is_null() {
        return Ok(int_value(-i64::from(libc::EBADF)));
    }
    match net_native::endpoint(sock, peer) {
        Ok((address, port, family)) => {
            let address = text(rt, &address)?;
            assign(rt, out, &ADDRESS, address)?;
            if family != 0 {
                let family = text(rt, family_name(family))?;
                assign(rt, out, &FAMILY, family)?;
                assign(rt, out, &PORT, int_value(i64::from(port)))?;
            }
            Ok(int_value(0))
        }
        Err(errno) => Ok(int_value(-i64::from(errno))),
    }
}

/// References or unreferences the stream, so it does or does not keep the loop alive.
fn sync_ref(handle: &Handle) {
    let sock = handle.socket();
    if !sock.is_null() {
        net_native::set_ref(sock, handle.refed.get());
    }
}

/// Closes the stream of `handle` and drops its registry id; whether it was open. A connect in
/// flight is cancelled by libuv, which reports `ECANCELED` at the next turn.
fn close_stream(rt: &mut Rt, handle: &Handle) -> PyResult<bool> {
    let id = handle.id.replace(0);
    let sock = core::ptr::with_exposed_provenance_mut::<net_native::Socket>(handle.uv.replace(0));
    handle.reading.set(false);
    handle.connecting.set(false);
    handle.listening.set(false);
    handle.request.set_immediate(Value::NONE);
    handle.queued.set(0);
    handle.write_cb.set_immediate(Value::NONE);
    handle.shutdown_cb.set_immediate(Value::NONE);
    unregister_handle(rt, id)?;
    let bound = handle.bound_path.get();
    handle.bound_path.set_immediate(Value::NONE);
    if let Some(path) = Gc::<Str>::exact(bound).map(rust_text).filter(|path| !path.starts_with('\0')) {
        let _ = std::fs::remove_file(path);
    }
    if sock.is_null() {
        return Ok(false);
    }
    net_native::close(sock, handle.reset_on_close.get());
    Ok(true)
}

/// Takes the callback of the write in flight, leaving none.
fn take_pending(handle: &Handle) -> Value {
    let callback = handle.write_cb.get();
    handle.write_cb.set_immediate(Value::NONE);
    handle.queued.set(0);
    callback
}

/// Runs one queued socket event (a closed handle's events are dropped).
pub(in crate::js_runtime) fn deliver_event(vm: &mut VmThread, id: u64, event: net_native::Event) -> PyResult<()> {
    let rt = &mut vm.rt;
    let handle_value = registered_handle(rt, id)?;
    let Some(handle) = handle_of(rt, &handle_value) else {
        // The listener can close in the first accept callback of a libuv batch.
        if let net_native::Event::Accepted { client, .. } = event
            && !client.is_null()
        {
            net_native::close(client, false);
        }
        return Ok(());
    };
    match event {
        net_native::Event::Read(bytes) => on_read(rt, handle_value, handle, bytes),
        net_native::Event::Eof => on_read_stopped(rt, handle, 0),
        net_native::Event::ReadError(errno) => on_read_stopped(rt, handle, -i64::from(errno)),
        net_native::Event::Written { written, status } => on_written(rt, handle, written, status),
        net_native::Event::Writable(status) => {
            let socket = handle.owner.get();
            if status < 0 {
                let error = errno_exception(rt, -status, "poll")?;
                invoke(rt, socket, &DESTROY, &[error]).map(drop)
            } else {
                emit(rt, socket, &BUN_DRAIN, &[]).map(drop)
            }
        }
        net_native::Event::Connected(status) => after_connect_status(rt, handle_value, handle, status),
        net_native::Event::Accepted { client, status } => on_accepted(rt, handle_value, handle, client, status),
        net_native::Event::ShutDown(status) => on_shut_down(rt, handle, status),
    }
}

/// Delivers bytes libuv read to the stream (Node's `onStreamRead`).
fn on_read(rt: &mut Rt, hv: Value, handle: &Handle, bytes: Vec<u8>) -> PyResult<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let socket = handle.owner.get();
    if js_truthy(field(rt, socket, &K_BUFFER)?) {
        return read_into_user_buffer(rt, handle, socket, &bytes);
    }
    // Every byte libuv read is pushed: unlike the kernel buffer, nothing would keep the rest.
    // Backpressure (`deliver` returning false) has stopped further reads; the readable buffers
    // what this read still holds.
    let mut rest = &bytes[..];
    while !rest.is_empty() {
        if handle.socket().is_null() {
            return Ok(());
        }
        let (pool, offset) = slab(rt)?;
        let room = POOL_SIZE - offset;
        let count = rest.len().min(room);
        buffers::with_target(rt, pool, |target| target[offset..offset + count].copy_from_slice(&rest[..count]))?;
        set_state(rt, &POOL_OFFSET, int_value(i64::try_from((offset + count + 7) & !7).unwrap_or(0)));
        handle.bytes_read.set(handle.bytes_read.get() + count as f64);
        unref_timer(rt, socket)?;
        let args = [pool, int_value(offset as i64), int_value(count as i64)];
        // `new FastBuffer(pool, offset, count)`: node:buffer is loaded with this module.
        let class = buffers::fast_buffer_class(rt)
            .ok_or_else(|| rt.raise(objects::Exc::SystemError, "node:buffer is not loaded"))?;
        let chunk = match buffers::construct_builtin(rt, class, &args)? {
            Some(view) => view,
            None => construct(rt, class.value(rt), &args)?,
        };
        deliver(rt, socket, hv, handle, chunk)?;
        rest = &rest[count..];
    }
    Ok(())
}

/// A read that ended: `got` is 0 at the end of the stream, else a negative errno.
fn on_read_stopped(rt: &mut Rt, handle: &Handle, got: i64) -> PyResult<()> {
    let socket = handle.owner.get();
    if got == 0 {
        handle.reading.set(false);
        handle.eof.set(true);
        unref_timer(rt, socket)?;
        let readable_state = field(rt, socket, &READABLE_STATE)?;
        let ended = field(rt, readable_state, &END_EMITTED)?;
        if !js_truthy(ended) {
            invoke(rt, socket, &PUSH, &[Value::NONE])?;
            invoke(rt, socket, &READ, &[int_value(0)])?;
        }
        return Ok(());
    }
    let errno = c_int::try_from(-got).unwrap_or(libc::EIO);
    if matches!(errno, libc::EAGAIN | libc::EINTR) || errno == libc::EWOULDBLOCK {
        return Ok(());
    }
    unref_timer(rt, socket)?;
    let error = errno_exception(rt, errno, "read")?;
    invoke(rt, socket, &DESTROY, &[error]).map(drop)
}

/// A write finished: count the bytes and run its callback (Node's `onWriteComplete`).
fn on_written(rt: &mut Rt, handle: &Handle, written: usize, status: c_int) -> PyResult<()> {
    let socket = handle.owner.get();
    handle.bytes_written.set(handle.bytes_written.get() + written as f64);
    let callback = take_pending(handle);
    if !is_callable(rt, callback) {
        return Ok(());
    }
    if status < 0 {
        let errno = c_int::try_from(-status).unwrap_or(libc::EIO);
        let error = if js_truthy(field(rt, socket, &DESTROYED)?) { Value::NONE } else { errno_exception(rt, errno, "write")? };
        return call_this(rt, callback, Value::UNDEFINED, &[error]).map(drop);
    }
    if !js_truthy(field(rt, socket, &DESTROYED)?) {
        unref_timer(rt, socket)?;
    }
    call_this(rt, callback, Value::UNDEFINED, &[Value::NONE]).map(drop)
}

/// A listener accepted a connection: wrap the client and run the server's `onconnection`.
fn on_accepted(rt: &mut Rt, hv: Value, handle: &Handle, client: *mut net_native::Socket, status: c_int) -> PyResult<()> {
    let server = handle.owner.get();
    if status < 0 {
        let errno = c_int::try_from(-status).unwrap_or(libc::EIO);
        let error = errno_exception(rt, errno, "accept")?;
        return emit(rt, server, &EV_ERROR, &[error]).map(drop);
    }
    if client.is_null() {
        return Ok(());
    }
    let client = adopt_handle(rt, Value::NONE, client, handle.pipe)?;
    let key = ONCONNECTION.get(rt)?;
    let method = get(rt, hv, key)?;
    if Handle::JS.method("onconnection").is_some_and(|def| super::is_native(method, def)) {
        on_connection(rt, server, client)
    } else {
        call_this(rt, method, hv, &[int_value(0), client]).map(drop)
    }
}

/// A shutdown finished: run the `_final` callback it held.
fn on_shut_down(rt: &mut Rt, handle: &Handle, status: c_int) -> PyResult<()> {
    let callback = handle.shutdown_cb.get();
    handle.shutdown_cb.set_immediate(Value::NONE);
    if !is_callable(rt, callback) {
        return Ok(());
    }
    if status < 0 && status != -libc::ENOTCONN && status != -libc::ECANCELED {
        let errno = c_int::try_from(-status).unwrap_or(libc::EIO);
        let error = errno_exception(rt, errno, "shutdown")?;
        return call_this(rt, callback, Value::UNDEFINED, &[error]).map(drop);
    }
    call_this(rt, callback, Value::UNDEFINED, &[]).map(drop)
}

/// Calls its first argument with the rest (a deferred callback).
static CALL_LATER: MethodDef = closure("callback", call_later);

fn call_later(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some((&callback, rest)) = args.split_first() else { return Ok(Value::UNDEFINED) };
    call_this(rt, callback, Value::UNDEFINED, rest)
}

// ---------------------------------------------------------------------------------------
// Reading (libuv's `uv__read`, Node's `onStreamRead`).
// ---------------------------------------------------------------------------------------

/// The slab the next read goes into and the offset of its free part.
fn slab(rt: &mut Rt) -> PyResult<(Value, usize)> {
    static BUFFER_KEY: Key = Key::name("buffer");
    let pool = state(rt, &POOL);
    let offset = state(rt, &POOL_OFFSET);
    let offset = if offset.is_int() { usize::try_from(offset.as_int()).unwrap_or(POOL_SIZE) } else { POOL_SIZE };
    if !pool.is_unbound() && POOL_SIZE - offset.min(POOL_SIZE) >= MIN_READ {
        return Ok((pool, offset));
    }
    let view = buffers::uint8_from_vec(rt, vec![0; POOL_SIZE])?;
    let pool = field(rt, view, &BUFFER_KEY)?;
    set_state(rt, &POOL, pool);
    set_state(rt, &POOL_OFFSET, int_value(0));
    Ok((pool, 0))
}

/// Whether `value` is a `Uint8Array` (Node's `isUint8Array`).
fn is_uint8_array(value: Value) -> bool {
    buffers::typed_array(&value).is_some_and(|array| array.kind() == buffers::ElemKind::U8)
}

/// Node's `onread` option: `{ buffer, callback }` reads into the user's buffer (or one
/// `buffer()` makes) and hands it to `callback` instead of the stream.
fn take_onread(rt: &mut Rt, socket: Value, options: Value) -> PyResult<()> {
    static ONREAD: Key = Key::name("onread");
    static BUFFER_OPTION: Key = Key::name("buffer");
    static CALLBACK: Key = Key::name("callback");
    let onread = field(rt, options, &ONREAD)?;
    if is_nullish(onread) || !is_object(rt, onread)? || is_callable(rt, onread) {
        return Ok(());
    }
    let buffer = field(rt, onread, &BUFFER_OPTION)?;
    let generated = is_callable(rt, buffer);
    if !generated && !is_uint8_array(buffer) {
        return Ok(());
    }
    let callback = field(rt, onread, &CALLBACK)?;
    if !is_callable(rt, callback) {
        return Ok(());
    }
    if generated {
        assign(rt, socket, &K_BUFFER, Value::TRUE)?;
        assign(rt, socket, &K_BUFFER_GEN, buffer)?;
    } else {
        assign(rt, socket, &K_BUFFER, buffer)?;
    }
    assign(rt, socket, &K_BUFFER_CB, callback)
}

/// Node's `tryReadStart` for an `onread` socket that is connected and not reading.
fn start_user_reads(rt: &mut Rt, socket: Value) -> PyResult<()> {
    if !js_truthy(field(rt, socket, &K_BUFFER)?) || js_truthy(field(rt, socket, &CONNECTING)?) {
        return Ok(());
    }
    let hv = socket_handle(rt, socket)?;
    match handle_of(rt, &hv) {
        Some(handle) if !handle.reading.get() => start_reading(rt, handle),
        _ => Ok(()),
    }
}

/// The reads of an `onread` socket: `callback(nread, buffer)`; a `false` answer stops reading
/// (Node's `onStreamRead` with `kBuffer`).
fn read_into_user_buffer(rt: &mut Rt, handle: &Handle, socket: Value, bytes: &[u8]) -> PyResult<()> {
    let buffer = field(rt, socket, &K_BUFFER)?;
    let count = bytes.len();
    handle.bytes_read.set(handle.bytes_read.get() + count as f64);
    unref_timer(rt, socket)?;
    if js_truthy(field(rt, socket, &DESTROYED)?) {
        return Ok(());
    }
    let callback = field(rt, socket, &K_BUFFER_CB)?;
    // A factory that never made a buffer leaves `true`: the bytes went to the slab and the
    // callback gets `true`, as Node's own allocation does.
    let argument = if is_uint8_array(buffer) { buffer } else { Value::TRUE };
    let more = call_this(rt, callback, socket, &[int_value(count as i64), argument])? != Value::FALSE;
    let generate = field(rt, socket, &K_BUFFER_GEN)?;
    if !is_nullish(generate) {
        let next = call_this(rt, generate, Value::UNDEFINED, &[])?;
        if is_uint8_array(next) {
            assign(rt, socket, &K_BUFFER, next)?;
            if !handle.socket().is_null() && handle.reading.get() {
                net_native::read_stop(handle.socket());
                start_reading(rt, handle)?;
            }
        }
    }
    if !more {
        if !js_truthy(field(rt, socket, &DESTROYED)?) {
            stop_reading(handle);
        }
    }
    Ok(())
}

/// Hands `chunk` to the stream: `push(chunk)`, or the `'data'` emit `push` would make on a
/// flowing stream with nothing buffered. False once reading stopped.
fn deliver(rt: &mut Rt, socket: Value, hv: Value, handle: &Handle, chunk: Value) -> PyResult<bool> {
    let push = field(rt, socket, &PUSH)?;
    let readable_state = field(rt, socket, &READABLE_STATE)?;
    if push == state(rt, &DUPLEX_PUSH) && emits_directly(rt, socket, readable_state)? {
        assign(rt, readable_state, &READING, Value::FALSE)?;
        assign(rt, readable_state, &DATA_EMITTED, Value::TRUE)?;
        if js_truthy(field(rt, readable_state, &MULTI_AWAIT_DRAIN)?) {
            let writers = field(rt, readable_state, &AWAIT_DRAIN_WRITERS)?;
            invoke(rt, writers, &CLEAR, &[])?;
        } else {
            assign(rt, readable_state, &AWAIT_DRAIN_WRITERS, Value::NONE)?;
        }
        emit(rt, socket, &EV_DATA, &[chunk])?;
        if handle.socket().is_null() || !handle.reading.get() {
            return Ok(false);
        }
        let flowing = field(rt, readable_state, &FLOWING)?;
        let paused = field(rt, readable_state, &PAUSED)?;
        let length = number_of(field(rt, readable_state, &LENGTH)?);
        let high_water_mark = number_of(field(rt, readable_state, &HIGH_WATER_MARK)?);
        if flowing == Value::FALSE || paused == Value::TRUE || (length >= high_water_mark && length > 0.0) {
            stop_reading(handle);
            return Ok(false);
        }
        assign(rt, readable_state, &READING, Value::TRUE)?;
        return Ok(true);
    }
    let more = call_this(rt, push, socket, &[chunk])?;
    if !js_truthy(more) {
        stop_reading(handle);
        return Ok(false);
    }
    let _ = hv;
    Ok(true)
}

/// Whether a chunk can go straight to the `'data'` listeners: what `push` would do for a
/// flowing byte stream with an empty buffer and no decoder.
fn emits_directly(rt: &mut Rt, socket: Value, readable_state: Value) -> PyResult<bool> {
    if field(rt, readable_state, &FLOWING)? != Value::TRUE
        || !super::number_is(field(rt, readable_state, &LENGTH)?, 0)
        || !is_nullish(field(rt, readable_state, &DECODER)?)
        || js_truthy(field(rt, readable_state, &OBJECT_MODE)?)
        || js_truthy(field(rt, readable_state, &ENDED)?)
        || js_truthy(field(rt, readable_state, &DESTROYED)?)
        || js_truthy(field(rt, readable_state, &ERRORED)?)
        || field(rt, readable_state, &PAUSED)? == Value::TRUE
    {
        return Ok(false);
    }
    let data = EV_DATA.get(rt)?;
    let count = invoke(rt, socket, &LISTENER_COUNT, &[data])?;
    Ok(number_of(count) > 0.0)
}

/// `handle.reading = false; handle.readStop()`.
fn stop_reading(handle: &Handle) {
    handle.reading.set(false);
    let sock = handle.socket();
    if !sock.is_null() {
        net_native::read_stop(sock);
    }
}

/// `handle.reading = true; handle.readStart()` (Node's `tryReadStart`), reading into the
/// `onread` buffer when the socket has one.
fn start_reading(rt: &mut Rt, handle: &Handle) -> PyResult<()> {
    handle.reading.set(true);
    let sock = handle.socket();
    if sock.is_null() {
        return Ok(());
    }
    let buffer = field(rt, handle.owner.get(), &K_BUFFER)?;
    buffers::pin_view(rt, buffer)?;
    let (dest, length) = match buffers::typed_array(&buffer) {
        Some(array) if array.kind() == buffers::ElemKind::U8 => array.byte_span().unwrap_or((core::ptr::null_mut(), 0)),
        _ => (core::ptr::null_mut(), 0),
    };
    net_native::read_start(sock, dest, length);
    Ok(())
}

/// Node's `_unrefTimer`: restarts the idle timers of `socket` and its parents.
fn unref_timer(rt: &mut Rt, socket: Value) -> PyResult<()> {
    let mut current = socket;
    while !is_nullish(current) {
        let timeout = field(rt, current, &K_TIMEOUT)?;
        if js_truthy(timeout) {
            invoke(rt, timeout, &REFRESH, &[])?;
        }
        current = field(rt, current, &PARENT)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Writing (Node's `writeGeneric`/`writevGeneric`, libuv's write queue).
// ---------------------------------------------------------------------------------------

/// The bytes of a chunk: a string whose single-byte units are its encoding, a buffer, or
/// bytes encoded here.
enum Payload {
    Direct(Value),
    Owned(Vec<u8>),
}

/// Whether `encoding` names UTF-8 (or is absent, which means it).
fn is_utf8(encoding: Value) -> bool {
    is_nullish(encoding) || is_one_of(encoding, &["utf8", "utf-8", "UTF8", "UTF-8", ""])
}

/// The bytes `chunk` (a string in `encoding`, or a buffer) writes.
fn payload(rt: &mut Rt, chunk: Value, encoding: Value) -> PyResult<Payload> {
    static FROM: Key = Key::name("from");
    let Some(text) = Gc::<Str>::exact(chunk) else { return Ok(Payload::Direct(chunk)) };
    let narrow = string::narrow_units(&text).is_some();
    if is_utf8(encoding) {
        if narrow && string::is_ascii(text) {
            return Ok(Payload::Direct(chunk));
        }
        return buffers::utf8_of(rt, text).map(Payload::Owned);
    }
    if narrow && is_one_of(encoding, &["latin1", "binary"]) {
        return Ok(Payload::Direct(chunk));
    }
    let buffer = state(rt, &BUFFER);
    invoke(rt, buffer, &FROM, &[chunk, encoding]).map(Payload::Direct)
}


/// Appends the bytes of a direct payload to `out`.
fn append_bytes(rt: &mut Rt, data: Value, out: &mut Vec<u8>) -> PyResult<()> {
    if let Some(text) = Gc::<Str>::exact(data) {
        out.extend_from_slice(string::narrow_units(&text).unwrap_or(&[]));
        return Ok(());
    }
    buffers::with_source(rt, data, |_, bytes| {
        out.extend_from_slice(bytes);
        Ok(())
    })
}

/// The bytes of a `_writev` batch: entries `{ chunk, encoding }`, joined.
fn gather(rt: &mut Rt, data: Value) -> PyResult<Payload> {
    let count = length_of(rt, data)?;
    let mut bytes = Vec::new();
    for index in 0..count {
        let entry = item(rt, data, index)?;
        let mut chunk = field(rt, entry, &CHUNK)?;
        let mut encoding = Value::UNDEFINED;
        if chunk.is_undefined() {
            chunk = entry;
        } else {
            encoding = field(rt, entry, &ENCODING)?;
        }
        match payload(rt, chunk, encoding)? {
            Payload::Owned(owned) => bytes.extend_from_slice(&owned),
            Payload::Direct(direct) => append_bytes(rt, direct, &mut bytes)?,
        }
    }
    Ok(Payload::Owned(bytes))
}

/// Queues all of `payload` for writing on `handle` (`uv_write`); `callback` runs when libuv
/// has taken every byte, or with the error when it fails.
fn dispatch_write(rt: &mut Rt, hv: Value, handle: &Handle, payload: Payload, callback: Value) -> PyResult<()> {
    use std::borrow::Cow;
    // A buffer export can reenter: fetch the live socket inside its borrow,
    // and do not run the callback until that borrow is gone.
    let write = |bytes: Cow<'_, [u8]>| {
        let sock = handle.socket();
        if sock.is_null() {
            return net_native::WriteResult { written: 0, pending: Err(-libc::EBADF) };
        }
        net_native::write(sock, bytes)
    };
    let result = match payload {
        Payload::Owned(bytes) => write(Cow::Owned(bytes)),
        Payload::Direct(data) => match Gc::<Str>::exact(data) {
            Some(text) => write(Cow::Borrowed(string::narrow_units(&text).expect("direct string payload"))),
            None => buffers::with_source(rt, data, |_, bytes| Ok(write(Cow::Borrowed(bytes))))?,
        },
    };
    handle.bytes_written.set(handle.bytes_written.get() + result.written as f64);
    match result.pending {
        // This is _write's callback, not the public write callback. Writable's
        // SYNC branch defers public callbacks and drain in their normal order.
        Ok(0) => call_this(rt, callback, Value::UNDEFINED, &[]).map(drop),
        Ok(queued) => {
            handle.queued.set(queued);
            handle.write_cb.set(rt, This::new(hv), callback);
            Ok(())
        }
        Err(status) => {
            let errno = c_int::try_from(-status).unwrap_or(libc::EIO);
            let error = errno_exception(rt, errno, "write")?;
            call_this(rt, callback, Value::UNDEFINED, &[error]).map(drop)
        }
    }
}

// ---------------------------------------------------------------------------------------
// Socket.
// ---------------------------------------------------------------------------------------

/// `stream.Duplex`, `net.Socket`'s base, from whichever implementation `node:stream` has.
fn duplex(vm: &mut VmThread) -> PyResult<Value> {
    export_of(vm, "node:stream", "Duplex")
}

/// Node's `net.Socket`.
pub(crate) struct Socket;

#[native(
    js,
    open,
    module = "net",
    base = duplex,
    fields = [
        "connecting", "_hadError", "_parent", "_host", "_closeAfterHandlingError", "_pendingData",
        "_pendingEncoding", "server", "_server", "_sockname", "_peername", "timeout",
        "autoSelectFamilyAttemptedAddresses", "_httpMessage", "parser", "setEncoding", "_paused",
        "[kHandle]", "[timeout]", "[kSetNoDelay]",
        "[kSetKeepAlive]", "[kSetKeepAliveInitialDelay]", "[kSetTOS]", "[kBytesRead]", "[kBytesWritten]",
    ]
)]
impl Socket {
    /// `new net.Socket(options)`, `net.Socket.call(this, options)`; a plain call constructs.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        let class = Self::JS.install(vm_of(rt))?;
        if !crate::js_runtime::ops_helpers::instance_of(rt, this.value(), class)? {
            return construct(rt, class, &[options]);
        }
        init_socket(rt, this.value(), options)?;
        Ok(Value::UNDEFINED)
    }

    /// Restarts the idle timers of the socket and its parents.
    #[native(js = "_unrefTimer")]
    fn refresh_timers(this: This, rt: &mut Rt) -> PyResult<()> {
        unref_timer(rt, this.value())
    }

    /// Ends the sending side once the writes are out (after the connection, if pending).
    #[native(js = "_final")]
    fn finish(this: This, rt: &mut Rt, callback: Value) -> PyResult<()> {
        let this = this.value();
        if js_truthy(field(rt, this, &CONNECTING)?) {
            let captured = env(rt, &[this, callback])?;
            let later = bound(rt, &FINAL_LATER, captured)?;
            return once(rt, this, &EV_CONNECT, later);
        }
        let hv = socket_handle(rt, this)?;
        let Some(handle) = handle_of(rt, &hv) else {
            return call_this(rt, callback, Value::UNDEFINED, &[]).map(drop);
        };
        let sock = handle.socket();
        if sock.is_null() {
            return call_this(rt, callback, Value::UNDEFINED, &[]).map(drop);
        }
        handle.shutdown_cb.set(rt, This::new(hv), callback);
        let status = net_native::shutdown(sock);
        if status == 0 {
            return Ok(());
        }
        handle.shutdown_cb.set_immediate(Value::NONE);
        if status == -libc::ENOTCONN {
            return call_this(rt, callback, Value::UNDEFINED, &[]).map(drop);
        }
        let error = errno_exception(rt, -status, "shutdown")?;
        call_this(rt, callback, Value::UNDEFINED, &[error]).map(drop)
    }

    /// Emits `'timeout'` after `msecs` of inactivity (0 turns it off).
    fn set_timeout(this: This, rt: &mut Rt, msecs: Value, callback: Value) -> PyResult<This> {
        let socket = this.value();
        if js_truthy(field(rt, socket, &DESTROYED)?) {
            return Ok(this);
        }
        assign(rt, socket, &TIMEOUT, msecs)?;
        let ms = timer_duration(rt, msecs, "msecs")?;
        let previous = field(rt, socket, &K_TIMEOUT)?;
        clear_timer(rt, previous)?;
        let event = EV_TIMEOUT.get(rt)?;
        if ms == 0.0 {
            if !callback.is_undefined() {
                check_function(rt, callback, "callback")?;
                invoke(rt, socket, &REMOVE_LISTENER, &[event, callback])?;
            }
            return Ok(this);
        }
        let on_timeout = bound(rt, &TIMED_OUT, socket)?;
        let handle = timer(rt, on_timeout, ms, true, &[])?;
        assign(rt, socket, &K_TIMEOUT, handle)?;
        if !callback.is_undefined() {
            check_function(rt, callback, "callback")?;
            invoke(rt, socket, &ONCE, &[event, callback])?;
        }
        Ok(this)
    }

    /// The idle timer fired.
    #[native(js = "_onTimeout")]
    fn on_timeout(this: This, rt: &mut Rt) -> PyResult<()> {
        emit(rt, this.value(), &EV_TIMEOUT, &[]).map(drop)
    }

    /// Turns Nagle's algorithm off (or back on with `false`).
    fn set_no_delay(this: This, rt: &mut Rt, enable: Value) -> PyResult<This> {
        let socket = this.value();
        let enable = enable.is_undefined() || js_truthy(enable);
        let hv = socket_handle(rt, socket)?;
        if !js_truthy(hv) {
            assign(rt, socket, &K_NO_DELAY, Value::from_bool(enable))?;
            return Ok(this);
        }
        if handle_of(rt, &hv).is_some_and(|handle| handle.pipe) {
            return Ok(this);
        }
        let method = field(rt, hv, &SET_NO_DELAY)?;
        if js_truthy(method) && enable != js_truthy(field(rt, socket, &K_NO_DELAY)?) {
            assign(rt, socket, &K_NO_DELAY, Value::from_bool(enable))?;
            call_this(rt, method, hv, &[Value::from_bool(enable)])?;
        }
        Ok(this)
    }

    /// Turns TCP keep-alive on or off, first probing after `initialDelayMsecs`.
    fn set_keep_alive(this: This, rt: &mut Rt, enable: Value, initial_delay: Value) -> PyResult<This> {
        let socket = this.value();
        let enable = js_truthy(enable);
        let delay = whole_seconds(rt, initial_delay)?;
        let hv = socket_handle(rt, socket)?;
        if !js_truthy(hv) {
            assign(rt, socket, &K_KEEP_ALIVE, Value::from_bool(enable))?;
            assign(rt, socket, &K_KEEP_ALIVE_DELAY, int_value(i64::from(delay)))?;
            return Ok(this);
        }
        if handle_of(rt, &hv).is_some_and(|handle| handle.pipe) {
            return Ok(this);
        }
        let method = field(rt, hv, &SET_KEEP_ALIVE)?;
        if !js_truthy(method) {
            return Ok(this);
        }
        let current = js_truthy(field(rt, socket, &K_KEEP_ALIVE)?);
        let current_delay = field(rt, socket, &K_KEEP_ALIVE_DELAY)?;
        if enable != current || (enable && !super::number_is(current_delay, i64::from(delay))) {
            assign(rt, socket, &K_KEEP_ALIVE, Value::from_bool(enable))?;
            assign(rt, socket, &K_KEEP_ALIVE_DELAY, int_value(i64::from(delay)))?;
            call_this(rt, method, hv, &[Value::from_bool(enable), int_value(i64::from(delay))])?;
        }
        Ok(this)
    }

    /// Sets the IP type of service (0–255), kept for the connection while there is none.
    fn set_type_of_service(this: This, rt: &mut Rt, tos: Value) -> PyResult<This> {
        let socket = this.value();
        if is_number(tos) && number_of(tos).is_nan() {
            let (name, expected) = (text(rt, "tos")?, text(rt, "number")?);
            let error = node_error(rt, "invalidArgType", &[name, expected, tos])?;
            return Err(throw(rt, error));
        }
        if !(tos.is_int() && (0..=255).contains(&tos.as_int())) {
            validate_named(rt, "validateInt32", tos, "tos", &[int_value(0), int_value(255)])?;
        }
        let hv = socket_handle(rt, socket)?;
        let Some(handle) = handle_of(rt, &hv).filter(|handle| !handle.pipe) else {
            assign(rt, socket, &K_SET_TOS, tos)?;
            return Ok(this);
        };
        if !crate::js_runtime::ops_helpers::js_strict_eq(tos, field(rt, socket, &K_SET_TOS)?) {
            assign(rt, socket, &K_SET_TOS, tos)?;
            let sock = handle.socket();
            let status = if sock.is_null() { -libc::EBADF } else { net_native::set_type_of_service(sock, crate::js_runtime::ops_helpers::js_to_int32(rt, tos)?) };
            if status < 0 {
                let error = errno_exception(rt, -status, "setTypeOfService")?;
                return Err(throw(rt, error));
            }
        }
        Ok(this)
    }

    /// The IP type of service: the socket's, or the one kept for the connection (default 0).
    fn get_type_of_service(this: This, rt: &mut Rt) -> PyResult<Value> {
        let socket = this.value();
        let hv = socket_handle(rt, socket)?;
        let Some(handle) = handle_of(rt, &hv).filter(|handle| !handle.pipe) else {
            let kept = field(rt, socket, &K_SET_TOS)?;
            return Ok(if kept.is_undefined() { int_value(0) } else { kept });
        };
        let sock = handle.socket();
        let status = if sock.is_null() { -libc::EBADF } else { net_native::type_of_service(sock) };
        if status < 0 {
            let error = errno_exception(rt, -status, "getTypeOfService")?;
            return Err(throw(rt, error));
        }
        Ok(int_value(i64::from(status)))
    }

    /// The local address: `{ address, family, port }`.
    fn address(this: This, rt: &mut Rt) -> PyResult<Value> {
        invoke(rt, this.value(), &GETSOCKNAME, &[])
    }

    /// `connecting`, by its legacy name.
    #[getter]
    #[native(js = "_connecting")]
    fn connecting_alias(this: This, rt: &mut Rt) -> PyResult<Value> {
        field(rt, this.value(), &CONNECTING)
    }

    /// Whether the socket has no connection yet.
    #[getter]
    fn pending(this: This, rt: &mut Rt) -> PyResult<bool> {
        let hv = socket_handle(rt, this.value())?;
        Ok(!js_truthy(hv) || js_truthy(field(rt, this.value(), &CONNECTING)?))
    }

    /// `'opening'`, `'open'`, `'readOnly'`, `'writeOnly'` or `'closed'`.
    #[getter]
    fn ready_state(this: This, rt: &mut Rt) -> PyResult<Value> {
        let socket = this.value();
        let state = if js_truthy(field(rt, socket, &CONNECTING)?) {
            "opening"
        } else {
            let readable = js_truthy(field(rt, socket, &READABLE_KEY)?);
            let writable = js_truthy(field(rt, socket, &WRITABLE_KEY)?);
            match (readable, writable) {
                (true, true) => "open",
                (true, false) => "readOnly",
                (false, true) => "writeOnly",
                (false, false) => "closed",
            }
        };
        text(rt, state)
    }

    /// The bytes waiting to be written, while there is a handle.
    #[getter]
    fn buffer_size(this: This, rt: &mut Rt) -> PyResult<Value> {
        let hv = socket_handle(rt, this.value())?;
        if js_truthy(hv) { field(rt, this.value(), &WRITABLE_LENGTH) } else { Ok(Value::UNDEFINED) }
    }

    /// Starts reading once there is a connection.
    #[native(js = "_read")]
    fn read_data(this: This, rt: &mut Rt, n: Value) -> PyResult<()> {
        let socket = this.value();
        let hv = socket_handle(rt, socket)?;
        let connecting = js_truthy(field(rt, socket, &CONNECTING)?);
        match handle_of(rt, &hv) {
            Some(handle) if !connecting => {
                if !handle.reading.get() && !handle.eof.get() {
                    start_reading(rt, handle)?;
                }
                Ok(())
            }
            _ => {
                let captured = env(rt, &[socket, n])?;
                let later = bound(rt, &READ_LATER, captured)?;
                once(rt, socket, &EV_CONNECT, later)
            }
        }
    }

    /// `Duplex.prototype.end`, returning the socket.
    fn end(this: This, rt: &mut Rt, data: Value, encoding: Value, callback: Value) -> PyResult<This> {
        let end = state(rt, &DUPLEX_END);
        call_this(rt, end, this.value(), &[data, encoding, callback])?;
        Ok(this)
    }

    /// Destroys the socket with a TCP reset.
    fn reset_and_destroy(this: This, rt: &mut Rt) -> PyResult<This> {
        static RESET: Key = Key::name("_reset");
        let socket = this.value();
        let hv = socket_handle(rt, socket)?;
        match handle_of(rt, &hv) {
            Some(handle) => {
                if handle.pipe {
                    return Err(throw_coded(rt, "ERR_INVALID_HANDLE_TYPE", "This handle type cannot be sent", Some(&JS_TYPE_ERROR_TYPE)));
                }
                if js_truthy(field(rt, socket, &CONNECTING)?) {
                    let later = bound(rt, &RESET_LATER, socket)?;
                    once(rt, socket, &EV_CONNECT, later)?;
                } else {
                    invoke(rt, socket, &RESET, &[])?;
                }
            }
            None => {
                let error = coded(rt, "ERR_SOCKET_CLOSED", "Socket is closed", None)?;
                invoke(rt, socket, &DESTROY, &[error])?;
            }
        }
        Ok(this)
    }

    /// Ends the socket and destroys it once the writes are out.
    fn destroy_soon(this: This, rt: &mut Rt) -> PyResult<()> {
        let socket = this.value();
        if js_truthy(field(rt, socket, &WRITABLE_KEY)?) {
            invoke(rt, socket, &END, &[])?;
        }
        if js_truthy(field(rt, socket, &WRITABLE_FINISHED)?) {
            invoke(rt, socket, &DESTROY, &[])?;
        } else {
            let destroy = field(rt, socket, &DESTROY)?;
            once(rt, socket, &EV_FINISH, destroy)?;
        }
        Ok(())
    }

    /// Closes the handle; `'close'` follows from the event loop.
    #[native(js = "_destroy")]
    fn destroy_handle(this: This, rt: &mut Rt, exception: Value, callback: Value) -> PyResult<()> {
        destroy_socket(rt, this.value(), exception, callback)
    }

    /// Destroys the socket with a TCP reset.
    #[native(js = "_reset")]
    fn reset(this: This, rt: &mut Rt) -> PyResult<Value> {
        let socket = this.value();
        assign(rt, socket, &RESET_AND_CLOSING, Value::TRUE)?;
        invoke(rt, socket, &DESTROY, &[])
    }

    /// The peer's address, cached once connected.
    #[native(js = "_getpeername")]
    fn peer_name(this: This, rt: &mut Rt) -> PyResult<Value> {
        let socket = this.value();
        let hv = socket_handle(rt, socket)?;
        let cached = field(rt, socket, &PEERNAME)?;
        let usable = handle_of(rt, &hv).is_some_and(|handle| !handle.pipe);
        if !usable || js_truthy(field(rt, socket, &CONNECTING)?) {
            return if js_truthy(cached) { Ok(cached) } else { new_object(rt) };
        }
        if js_truthy(cached) {
            return Ok(cached);
        }
        let out = new_object(rt)?;
        let handle = handle_of(rt, &hv).expect("checked handle");
        if !super::number_is(fill_endpoint(rt, handle, out, true)?, 0) {
            return Ok(out);
        }
        assign(rt, socket, &PEERNAME, out)?;
        Ok(out)
    }

    /// Bytes read, kept after the handle closes.
    #[getter]
    #[native(enumerable)]
    fn bytes_read(this: This, rt: &mut Rt) -> PyResult<Value> {
        let hv = socket_handle(rt, this.value())?;
        match handle_of(rt, &hv) {
            Some(handle) => Ok(number(handle.bytes_read.get())),
            None => field(rt, this.value(), &K_BYTES_READ),
        }
    }

    /// The peer's address.
    #[getter]
    #[native(enumerable)]
    fn remote_address(this: This, rt: &mut Rt) -> PyResult<Value> {
        let name = invoke(rt, this.value(), &GETPEERNAME, &[])?;
        field(rt, name, &ADDRESS)
    }

    /// The peer's address family.
    #[getter]
    #[native(enumerable)]
    fn remote_family(this: This, rt: &mut Rt) -> PyResult<Value> {
        let name = invoke(rt, this.value(), &GETPEERNAME, &[])?;
        field(rt, name, &FAMILY)
    }

    /// The peer's port.
    #[getter]
    #[native(enumerable)]
    fn remote_port(this: This, rt: &mut Rt) -> PyResult<Value> {
        let name = invoke(rt, this.value(), &GETPEERNAME, &[])?;
        field(rt, name, &PORT)
    }

    /// The local address, cached.
    #[native(js = "_getsockname")]
    fn sock_name(this: This, rt: &mut Rt) -> PyResult<Value> {
        let socket = this.value();
        let hv = socket_handle(rt, socket)?;
        let Some(handle) = handle_of(rt, &hv).filter(|handle| !handle.pipe) else { return new_object(rt) };
        let cached = field(rt, socket, &SOCKNAME)?;
        if js_truthy(cached) {
            return Ok(cached);
        }
        let out = new_object(rt)?;
        assign(rt, socket, &SOCKNAME, out)?;
        fill_endpoint(rt, handle, out, false)?;
        Ok(out)
    }

    /// The local address.
    #[getter]
    #[native(enumerable)]
    fn local_address(this: This, rt: &mut Rt) -> PyResult<Value> {
        let name = invoke(rt, this.value(), &GETSOCKNAME, &[])?;
        field(rt, name, &ADDRESS)
    }

    /// The local port.
    #[getter]
    #[native(enumerable)]
    fn local_port(this: This, rt: &mut Rt) -> PyResult<Value> {
        let name = invoke(rt, this.value(), &GETSOCKNAME, &[])?;
        field(rt, name, &PORT)
    }

    /// The local address family.
    #[getter]
    #[native(enumerable)]
    fn local_family(this: This, rt: &mut Rt) -> PyResult<Value> {
        let name = invoke(rt, this.value(), &GETSOCKNAME, &[])?;
        field(rt, name, &FAMILY)
    }

    /// Writes `data` (an array of `{ chunk, encoding }` with `writev`) once connected.
    #[native(js = "_writeGeneric")]
    fn write_generic(this: This, rt: &mut Rt, writev: Value, data: Value, encoding: Value, callback: Value) -> PyResult<Value> {
        write_generic(rt, this.value(), js_truthy(writev), data, encoding, callback)
    }

    /// Writes a batch of chunks.
    #[native(js = "_writev")]
    fn write_many(this: This, rt: &mut Rt, chunks: Value, callback: Value) -> PyResult<()> {
        let empty = text(rt, "")?;
        invoke(rt, this.value(), &WRITE_GENERIC, &[Value::TRUE, chunks, empty, callback]).map(drop)
    }

    /// Writes one chunk.
    #[native(js = "_write")]
    fn write_one(this: This, rt: &mut Rt, data: Value, encoding: Value, callback: Value) -> PyResult<()> {
        invoke(rt, this.value(), &WRITE_GENERIC, &[Value::FALSE, data, encoding, callback]).map(drop)
    }

    /// Bytes handed to the handle, kept after it closes.
    #[getter]
    #[native(enumerable, js = "_bytesDispatched")]
    fn bytes_dispatched(this: This, rt: &mut Rt) -> PyResult<Value> {
        let hv = socket_handle(rt, this.value())?;
        match handle_of(rt, &hv) {
            Some(handle) => Ok(number(handle.bytes_written.get())),
            None => field(rt, this.value(), &K_BYTES_WRITTEN),
        }
    }

    /// Bytes written, counting those still buffered.
    #[getter]
    #[native(enumerable)]
    fn bytes_written(this: This, rt: &mut Rt) -> PyResult<Value> {
        bytes_written(rt, this.value())
    }

    /// Connects: `(options[, cb])`, `(path[, cb])` or `(port[, host][, cb])`.
    fn connect(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<This> {
        connect_socket(rt, this.value(), args)?;
        Ok(this)
    }

    /// Keeps the loop alive while the socket is open.
    #[native(js = "ref")]
    fn add_ref(this: This, rt: &mut Rt) -> PyResult<This> {
        set_socket_ref(rt, this.value(), true)?;
        Ok(this)
    }

    /// Lets the loop end while the socket is open.
    fn unref(this: This, rt: &mut Rt) -> PyResult<This> {
        set_socket_ref(rt, this.value(), false)?;
        Ok(this)
    }

    /// The handle (`TCP`), or `null` without one.
    #[getter]
    #[native(js = "_handle")]
    fn handle(this: This, rt: &mut Rt) -> PyResult<Value> {
        socket_handle(rt, this.value())
    }

    #[setter]
    fn set_handle(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        assign(rt, this.value(), &K_HANDLE, value)
    }

    /// `Duplex.prototype.write`: keep validation, backpressure and callback
    /// scheduling in Writable even when libuv can send the entire chunk now.
    #[native(hidden)]
    fn write(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<Value> {
        let socket = this.value();
        let write = state(rt, &DUPLEX_WRITE);
        call_this(rt, write, socket, &[chunk, encoding, callback])
    }

    /// Stops the handle of an `onread` socket, then `Duplex.prototype.pause`.
    fn pause(this: This, rt: &mut Rt) -> PyResult<Value> {
        let socket = this.value();
        if js_truthy(field(rt, socket, &K_BUFFER)?) && !js_truthy(field(rt, socket, &CONNECTING)?) {
            let hv = socket_handle(rt, socket)?;
            if let Some(handle) = handle_of(rt, &hv).filter(|handle| handle.reading.get()) {
                handle.reading.set(false);
                if !js_truthy(field(rt, socket, &DESTROYED)?) {
                    stop_reading(handle);
                }
            }
        }
        let pause = state(rt, &DUPLEX_PAUSE);
        call_this(rt, pause, socket, &[])
    }

    /// Starts the handle of an `onread` socket, then `Duplex.prototype.resume`.
    fn resume(this: This, rt: &mut Rt) -> PyResult<Value> {
        let socket = this.value();
        start_user_reads(rt, socket)?;
        let resume = state(rt, &DUPLEX_RESUME);
        call_this(rt, resume, socket, &[])
    }

    /// Starts the handle of an `onread` socket, then `Duplex.prototype.read(n)`.
    fn read(this: This, rt: &mut Rt, n: Value) -> PyResult<Value> {
        let socket = this.value();
        start_user_reads(rt, socket)?;
        let read = state(rt, &DUPLEX_READ);
        call_this(rt, read, socket, &[n])
    }

    /// `node:stream`'s hook for a flowing switch without `resume()`: starts reading at once.
    #[native(hidden, js = "_onFastResume")]
    fn on_fast_resume(this: This, rt: &mut Rt) -> PyResult<bool> {
        let socket = this.value();
        let hv = socket_handle(rt, socket)?;
        let Some(handle) = handle_of(rt, &hv) else { return Ok(false) };
        if js_truthy(field(rt, socket, &CONNECTING)?)
            || handle.socket().is_null()
            || handle.eof.get()
            || field(rt, socket, &READ_METHOD)? != state(rt, &SOCKET_READ)
            || field(rt, socket, &RESUME)? != state(rt, &SOCKET_RESUME)
        {
            return Ok(false);
        }
        if !handle.reading.get() {
            let readable_state = field(rt, socket, &READABLE_STATE)?;
            assign(rt, readable_state, &READING, Value::TRUE)?;
            start_reading(rt, handle)?;
        }
        Ok(true)
    }

    /// `Socket.prototype._fastDataResume`, which lets `node:stream` call `_onFastResume`.
    #[native(setup)]
    fn setup(rt: &mut Rt, _class: Value, prototype: Value) -> PyResult<()> {
        use crate::js_runtime::open_class::define;
        use crate::js_runtime::properties::Descriptor;
        let key = crate::js_runtime::name(rt, "_fastDataResume")?;
        define(rt, prototype, key, &Descriptor::full_data(Value::TRUE, true, false, true))
    }
}

/// Node's `Socket` constructor body.
fn init_socket(rt: &mut Rt, this: Value, options: Value) -> PyResult<()> {
    let object = is_object(rt, options)?;
    if object {
        let object_mode = field(rt, options, &OBJECT_MODE)?;
        if js_truthy(object_mode) {
            return Err(throw_invalid_value(rt, "options.objectMode", object_mode, Some("is not supported")));
        }
        let readable = field(rt, options, &READABLE_OBJECT_MODE)?;
        let writable = field(rt, options, &WRITABLE_OBJECT_MODE)?;
        if js_truthy(readable) || js_truthy(writable) {
            let (name, value) = if js_truthy(readable) { ("options.readableObjectMode", readable) } else { ("options.writableObjectMode", writable) };
            return Err(throw_invalid_value(rt, name, value, Some("is not supported")));
        }
        let delay = field(rt, options, &KEEP_ALIVE_DELAY)?;
        if !delay.is_undefined() {
            if !is_number(delay) {
                validate_named(rt, "validateNumber", delay, "options.keepAliveInitialDelay", &[])?;
            }
            if number_of(delay) < 0.0 {
                assign(rt, options, &KEEP_ALIVE_DELAY, int_value(0))?;
            }
        }
    }
    assign(rt, this, &CONNECTING, Value::FALSE)?;
    assign(rt, this, &HAD_ERROR, Value::FALSE)?;
    assign(rt, this, &K_HANDLE, Value::NONE)?;
    assign(rt, this, &PARENT, Value::NONE)?;
    assign(rt, this, &HOST, Value::NONE)?;
    assign(rt, this, &K_TIMEOUT, Value::NONE)?;
    assign(rt, this, &CLOSE_AFTER_ERROR, Value::FALSE)?;
    let copy = new_object(rt)?;
    if is_number(options) {
        assign(rt, copy, &FD, options)?;
    } else if options.is_heap() && !options.is_str() {
        let target = Gc::<objects::dict::Dict>::exact(copy).expect("fresh object");
        spread_object(rt, target, options)?;
    }
    let allow_half_open = js_truthy(field(rt, copy, &ALLOW_HALF_OPEN)?);
    assign(rt, copy, &ALLOW_HALF_OPEN, Value::from_bool(allow_half_open))?;
    assign(rt, copy, &EMIT_CLOSE, Value::FALSE)?;
    assign(rt, copy, &AUTO_DESTROY, Value::TRUE)?;
    assign(rt, copy, &DECODE_STRINGS, Value::FALSE)?;
    let base = state(rt, &DUPLEX);
    base_init(rt, base, this, &[copy])?;
    let given = field(rt, copy, &HANDLE_OPTION)?;
    if js_truthy(given) {
        assign(rt, this, &K_HANDLE, given)?;
    } else {
        let fd = field(rt, copy, &FD)?;
        if !fd.is_undefined() {
            let hv = open_fd(rt, this, fd)?;
            assign(rt, this, &K_HANDLE, hv)?;
        }
    }
    take_onread(rt, this, copy)?;
    let no_delay = js_truthy(field(rt, copy, &NO_DELAY)?);
    assign(rt, this, &K_NO_DELAY, Value::from_bool(no_delay))?;
    let keep_alive = js_truthy(field(rt, copy, &KEEP_ALIVE)?);
    assign(rt, this, &K_KEEP_ALIVE, Value::from_bool(keep_alive))?;
    let delay = field(rt, copy, &KEEP_ALIVE_DELAY)?;
    let delay = whole_seconds(rt, delay)?;
    assign(rt, this, &K_KEEP_ALIVE_DELAY, int_value(i64::from(delay)))?;
    let service = field(rt, copy, &TYPE_OF_SERVICE)?;
    if !service.is_undefined() && !(service.is_int() && (0..=255).contains(&service.as_int())) {
        validate_named(rt, "validateInt32", service, "options.typeOfService", &[int_value(0), int_value(255)])?;
    }
    assign(rt, this, &K_SET_TOS, service)?;
    let on_end = bound(rt, &ON_READABLE_END, Value::NONE)?;
    let end = EV_END.get(rt)?;
    invoke(rt, this, &ON, &[end, on_end])?;
    init_socket_handle(rt, this)?;
    assign(rt, this, &PENDING_DATA, Value::NONE)?;
    let empty = text(rt, "")?;
    assign(rt, this, &PENDING_ENCODING, empty)?;
    let hv = socket_handle(rt, this)?;
    if let Some(handle) = handle_of(rt, &hv)
        && field(rt, copy, &READABLE_KEY)? != Value::FALSE
    {
        if js_truthy(field(rt, copy, &PAUSE_ON_CREATE)?) {
            stop_reading(handle);
            assign(rt, this, &READABLE_FLOWING, Value::FALSE)?;
        } else if !js_truthy(field(rt, copy, &MANUAL_START)?) {
            invoke(rt, this, &READ, &[int_value(0)])?;
        }
    }
    let signal = field(rt, copy, &SIGNAL)?;
    if js_truthy(signal) {
        add_client_abort_signal(rt, this, signal)?;
    }
    assign(rt, this, &SERVER, Value::NONE)?;
    assign(rt, this, &SERVER_PRIVATE, Value::NONE)?;
    assign(rt, this, &K_BYTES_READ, int_value(0))?;
    assign(rt, this, &K_BYTES_WRITTEN, int_value(0))?;
    take_block_list(rt, this, copy)
}

/// Node's `initSocketHandle`: a fresh or reused socket with its handle claimed.
fn init_socket_handle(rt: &mut Rt, socket: Value) -> PyResult<()> {
    invoke(rt, socket, &UNDESTROY, &[])?;
    assign(rt, socket, &SOCKNAME, Value::NONE)?;
    let hv = socket_handle(rt, socket)?;
    let Some(handle) = handle_of(rt, &hv) else { return Ok(()) };
    handle.owner.set(rt, This::new(hv), socket);
    let generate = field(rt, socket, &K_BUFFER_GEN)?;
    if !is_nullish(generate) && js_truthy(field(rt, socket, &K_BUFFER)?) {
        let buffer = call_this(rt, generate, Value::UNDEFINED, &[])?;
        if is_uint8_array(buffer) {
            assign(rt, socket, &K_BUFFER, buffer)?;
        }
    }
    Ok(())
}

/// libuv's `uv_guess_handle`: what kind of stream the descriptor `fd` needs.
#[cfg(unix)]
fn guess_handle_type(fd: c_int) -> &'static str {
    // SAFETY: an all-zero `stat` is valid; fstat fills it.
    let mut info: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: a live `stat` buffer.
    if unsafe { libc::fstat(fd, &raw mut info) } < 0 {
        return "UNKNOWN";
    }
    match info.st_mode & libc::S_IFMT {
        libc::S_IFSOCK => match net_native::socket_type(fd) {
            libc::SOCK_STREAM => {
                // SAFETY: an all-zero storage is valid for either address family.
                let mut storage: libc::sockaddr_storage = unsafe { core::mem::zeroed() };
                let mut length = core::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
                // SAFETY: a live address buffer and its stated length.
                let done = unsafe { libc::getsockname(fd, (&raw mut storage).cast::<libc::sockaddr>(), &raw mut length) };
                if done >= 0 && c_int::from(storage.ss_family) == libc::AF_UNIX { "PIPE" } else { "TCP" }
            }
            libc::SOCK_DGRAM => "UDP",
            _ => "UNKNOWN",
        },
        libc::S_IFIFO => "PIPE",
        libc::S_IFREG => "FILE",
        // SAFETY: plain query.
        libc::S_IFCHR if unsafe { libc::isatty(fd) } == 1 => "TTY",
        _ => "UNKNOWN",
    }
}

/// On Windows a descriptor a `net.Socket` wraps is a socket handle (`SOCKET`); TCP is the only
/// stream kind `uv_tcp_open` adopts portably.
#[cfg(windows)]
fn guess_handle_type(_fd: c_int) -> &'static str {
    "TCP"
}

/// A handle for the descriptor `fd` a socket wraps (`new net.Socket({ fd })`): a pipe for a
/// Unix-domain socket or FIFO, TCP for an inet socket.
fn open_fd(rt: &mut Rt, owner: Value, fd: Value) -> PyResult<Value> {
    if !(fd.is_int() && fd.as_int() >= 0 && fd.as_int() <= i64::from(i32::MAX)) {
        validate_named(rt, "validateInt32", fd, "fd", &[int_value(0)])?;
    }
    let fd = c_int::try_from(js_to_number(rt, fd)? as i64).unwrap_or(-1);
    let kind = guess_handle_type(fd);
    if kind != "PIPE" && kind != "TCP" {
        return Err(throw_coded(rt, "ERR_INVALID_FD_TYPE", &format!("Unsupported fd type: {kind}"), Some(&JS_TYPE_ERROR_TYPE)));
    }
    let event_loop = crate::js_runtime::host::io_loop(vm_of(rt))?;
    let sock = match net_native::adopt_fd(event_loop, fd, kind == "PIPE") {
        Ok(sock) => sock,
        Err(errno) => {
            let exception = errno_exception(rt, -errno, "socket")?;
            return Err(throw(rt, exception));
        }
    };
    adopt_handle(rt, owner, sock, kind == "PIPE")
}

/// Node's `addClientAbortSignalOption`: an aborted signal stops further connection attempts.
fn add_client_abort_signal(rt: &mut Rt, socket: Value, signal: Value) -> PyResult<()> {
    validate_named(rt, "validateAbortSignal", signal, "options.signal", &[])?;
    let on_abort = bound(rt, &ON_ABORT, socket)?;
    if js_truthy(field(rt, signal, &ABORTED_FLAG)?) {
        return next_tick(rt, on_abort, &[]);
    }
    let add = export_of(vm_of(rt), "node:events", "addAbortListener")?;
    next_tick(rt, add, &[signal, on_abort])
}

/// Node's `getTimerDuration(msecs, name)`.
fn timer_duration(rt: &mut Rt, msecs: Value, name: &str) -> PyResult<f64> {
    if !is_number(msecs) {
        validate_named(rt, "validateNumber", msecs, name, &[])?;
    }
    let ms = number_of(msecs);
    if !(ms >= 0.0 && ms.is_finite()) {
        let (label, range) = (text(rt, name)?, text(rt, "a non-negative finite number")?);
        let error = node_error(rt, "outOfRange", &[label, range, msecs])?;
        return Err(throw(rt, error));
    }
    Ok(ms.min(TIMEOUT_MAX))
}

/// `validateFunction(value, name)`.
fn check_function(rt: &mut Rt, value: Value, name: &str) -> PyResult<()> {
    if is_callable(rt, value) { Ok(()) } else { validate_named(rt, "validateFunction", value, name, &[]) }
}

/// `ref()`/`unref()`: on the handle, or once connected.
fn set_socket_ref(rt: &mut Rt, socket: Value, referenced: bool) -> PyResult<()> {
    let hv = socket_handle(rt, socket)?;
    let Some(handle) = handle_of(rt, &hv) else {
        let method = field(rt, socket, if referenced { &REF } else { &UNREF })?;
        return once(rt, socket, &EV_CONNECT, method);
    };
    handle.refed.set(referenced);
    sync_ref(handle);
    Ok(())
}

/// Node's `bytesWritten`: dispatched bytes plus those still buffered by the stream.
fn bytes_written(rt: &mut Rt, socket: Value) -> PyResult<Value> {
    let dispatched = field(rt, socket, &BYTES_DISPATCHED)?;
    let mut bytes = number_of(dispatched);
    let data = field(rt, socket, &PENDING_DATA)?;
    let encoding = field(rt, socket, &PENDING_ENCODING)?;
    let buffered = field(rt, socket, &WRITABLE_BUFFER)?;
    if !js_truthy(buffered) {
        return Ok(Value::UNDEFINED);
    }
    for index in 0..length_of(rt, buffered)? {
        let entry = item(rt, buffered, index)?;
        let (chunk, chunk_encoding) = (field(rt, entry, &CHUNK)?, field(rt, entry, &ENCODING)?);
        bytes += byte_length(rt, chunk, chunk_encoding)?;
    }
    if Gc::<List>::exact(data).is_some() {
        for index in 0..length_of(rt, data)? {
            let entry = item(rt, data, index)?;
            let chunk = field(rt, entry, &CHUNK)?;
            bytes += if chunk.is_undefined() {
                byte_length(rt, entry, Value::UNDEFINED)?
            } else {
                let chunk_encoding = field(rt, entry, &ENCODING)?;
                byte_length(rt, chunk, chunk_encoding)?
            };
        }
    } else if js_truthy(data) {
        bytes += byte_length(rt, data, encoding)?;
    }
    Ok(number(bytes))
}

/// `Buffer.byteLength(chunk, encoding)` for a string, `chunk.length` for a buffer.
fn byte_length(rt: &mut Rt, chunk: Value, encoding: Value) -> PyResult<f64> {
    static BYTE_LENGTH: Key = Key::name("byteLength");
    if let Some(text) = Gc::<Str>::exact(chunk) {
        if is_utf8(encoding) && string::narrow_units(&text).is_some() && string::is_ascii(text) {
            return Ok(string::len(text) as f64);
        }
        let buffer = state(rt, &BUFFER);
        return invoke(rt, buffer, &BYTE_LENGTH, &[chunk, encoding]).map(number_of);
    }
    Ok(number_of(field(rt, chunk, &LENGTH)?))
}

/// Node's `Socket.prototype._writeGeneric`.
fn write_generic(rt: &mut Rt, socket: Value, writev: bool, data: Value, encoding: Value, callback: Value) -> PyResult<Value> {
    if js_truthy(field(rt, socket, &CONNECTING)?) {
        assign(rt, socket, &PENDING_DATA, data)?;
        assign(rt, socket, &PENDING_ENCODING, encoding)?;
        let on_close = bound(rt, &WRITE_ON_CLOSE, callback)?;
        let captured = env(rt, &[socket, Value::from_bool(writev), data, encoding, callback, on_close])?;
        let on_connect = bound(rt, &WRITE_ON_CONNECT, captured)?;
        once(rt, socket, &EV_CONNECT, on_connect)?;
        once(rt, socket, &EV_CLOSE, on_close)?;
        return Ok(Value::UNDEFINED);
    }
    assign(rt, socket, &PENDING_DATA, Value::NONE)?;
    let empty = text(rt, "")?;
    assign(rt, socket, &PENDING_ENCODING, empty)?;
    let hv = socket_handle(rt, socket)?;
    if handle_of(rt, &hv).is_none() {
        let error = coded(rt, "ERR_SOCKET_CLOSED", "Socket is closed", None)?;
        call_this(rt, callback, Value::UNDEFINED, &[error])?;
        return Ok(Value::FALSE);
    }
    invoke(rt, socket, &UNREF_TIMER, &[])?;
    let payload = if writev { gather(rt, data)? } else { payload(rt, data, encoding)? };
    let Some(handle) = handle_of(rt, &hv).filter(|handle| !handle.socket().is_null()) else {
        let error = errno_exception(rt, libc::EBADF, "write")?;
        call_this(rt, callback, Value::UNDEFINED, &[error])?;
        return Ok(Value::UNDEFINED);
    };
    dispatch_write(rt, hv, handle, payload, callback)?;
    Ok(Value::UNDEFINED)
}


/// Node's `Socket.prototype._destroy`.
fn destroy_socket(rt: &mut Rt, socket: Value, exception: Value, callback: Value) -> PyResult<()> {
    assign(rt, socket, &CONNECTING, Value::FALSE)?;
    let mut current = socket;
    while !is_nullish(current) {
        let timeout = field(rt, current, &K_TIMEOUT)?;
        clear_timer(rt, timeout)?;
        current = field(rt, current, &PARENT)?;
    }
    let hv = socket_handle(rt, socket)?;
    if let Some(handle) = handle_of(rt, &hv) {
        let had_error = Value::from_bool(js_truthy(exception));
        assign(rt, socket, &K_BYTES_READ, number(handle.bytes_read.get()))?;
        assign(rt, socket, &K_BYTES_WRITTEN, number(handle.bytes_written.get()))?;
        let pending = take_pending(handle);
        if js_truthy(field(rt, socket, &RESET_AND_CLOSING)?) {
            assign(rt, socket, &RESET_AND_CLOSING, Value::FALSE)?;
            handle.reset_on_close.set(true);
        }
        let keep = js_truthy(field(rt, socket, &CLOSE_AFTER_ERROR)?);
        close_stream(rt, handle)?;
        immediate(rt, &EMIT_SOCKET_CLOSE, &[socket, had_error, pending, Value::from_bool(keep)])?;
        if !keep {
            assign(rt, socket, &K_HANDLE, Value::NONE)?;
            assign(rt, socket, &SOCKNAME, Value::NONE)?;
        }
        call_this(rt, callback, Value::UNDEFINED, &[exception])?;
    } else {
        call_this(rt, callback, Value::UNDEFINED, &[exception])?;
        tick(rt, &EMIT_CLOSE_NT, &[socket])?;
    }
    let server = field(rt, socket, &SERVER_PRIVATE)?;
    if js_truthy(server) {
        let connections = field(rt, server, &CONNECTIONS)?;
        let connections = add_number(rt, connections, -1)?;
        assign(rt, server, &CONNECTIONS, connections)?;
        let drained = field(rt, server, &EMIT_CLOSE_IF_DRAINED)?;
        if js_truthy(drained) {
            call_this(rt, drained, server, &[])?;
        }
    }
    Ok(())
}

/// The close callback of a socket's handle: the cancelled write in flight completes, then
/// `'close'` (Node's `closeSocketHandle`). Arguments: the socket, whether it had an error,
/// the write callback, and whether the handle stayed for error handling.
static EMIT_SOCKET_CLOSE: MethodDef = closure("emitClose", emit_socket_close);

fn emit_socket_close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [socket, had_error, pending, keep] = [0, 1, 2, 3].map(|index| args.get(index).copied().unwrap_or(Value::UNDEFINED));
    if is_callable(rt, pending) {
        call_this(rt, pending, Value::UNDEFINED, &[Value::NONE])?;
    }
    if keep == Value::TRUE {
        assign(rt, socket, &K_HANDLE, Value::NONE)?;
        assign(rt, socket, &SOCKNAME, Value::NONE)?;
    }
    emit(rt, socket, &EV_CLOSE, &[had_error])
}

/// Node's `emitCloseNT(self)`: `'close'` without arguments.
static EMIT_CLOSE_NT: MethodDef = closure("emitCloseNT", emit_close_nt);

fn emit_close_nt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = args.first().copied().unwrap_or(Value::UNDEFINED);
    emit(rt, target, &EV_CLOSE, &[])
}

/// Node's `onReadableStreamEnd`: without half-open, writes after the peer's end fail.
static ON_READABLE_END: MethodDef = receiver_function("onReadableStreamEnd", on_readable_end);

fn on_readable_end(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let socket = args.first().copied().unwrap_or(Value::UNDEFINED);
    if !js_truthy(field(rt, socket, &ALLOW_HALF_OPEN)?) {
        let write = bound(rt, &WRITE_AFTER_FIN, Value::NONE)?;
        assign(rt, socket, &WRITE_PUBLIC, write)?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `writeAfterFIN`: `EPIPE` once the socket has ended.
static WRITE_AFTER_FIN: MethodDef = receiver_function("writeAfterFIN", write_after_fin);

fn write_after_fin(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [socket, chunk, encoding, callback] = [0, 1, 2, 3].map(|index| args.get(index).copied().unwrap_or(Value::UNDEFINED));
    if !js_truthy(field(rt, socket, &WRITABLE_ENDED)?) {
        let write = state(rt, &DUPLEX_WRITE);
        return call_this(rt, write, socket, &[chunk, encoding, callback]);
    }
    let callback = if is_callable(rt, encoding) { encoding } else { callback };
    let error = new_error(rt, &JS_ERROR_TYPE, "This socket has been ended by the other party")?;
    let code = text(rt, "EPIPE")?;
    set_named(rt, error, "code", code)?;
    if is_callable(rt, callback) {
        next_tick(rt, callback, &[error])?;
    }
    invoke(rt, socket, &DESTROY, &[error])?;
    Ok(Value::FALSE)
}

/// `() => this._final(cb)` once connected.
static FINAL_LATER: MethodDef = closure("finalLater", final_later);

fn final_later(rt: &mut Rt, captured: Value, _: &[Value]) -> PyResult<Value> {
    invoke(rt, env_item(captured, 0), &FINAL, &[env_item(captured, 1)])
}

/// `() => this._read(n)` once connected.
static READ_LATER: MethodDef = closure("readLater", read_later);

fn read_later(rt: &mut Rt, captured: Value, _: &[Value]) -> PyResult<Value> {
    invoke(rt, env_item(captured, 0), &READ_METHOD, &[env_item(captured, 1)])
}

/// `() => this._reset()` once connected.
static RESET_LATER: MethodDef = closure("resetLater", reset_later);

fn reset_later(rt: &mut Rt, socket: Value, _: &[Value]) -> PyResult<Value> {
    static RESET: Key = Key::name("_reset");
    invoke(rt, socket, &RESET, &[])
}

/// `_onTimeout.bind(socket)`.
static TIMED_OUT: MethodDef = closure("onTimeout", timed_out);

fn timed_out(rt: &mut Rt, socket: Value, _: &[Value]) -> PyResult<Value> {
    invoke(rt, socket, &ON_TIMEOUT, &[])
}

/// Sets `socket._aborted` (an aborted connect signal).
static ON_ABORT: MethodDef = closure("onAbort", on_abort);

fn on_abort(rt: &mut Rt, socket: Value, _: &[Value]) -> PyResult<Value> {
    assign(rt, socket, &ABORTED, Value::TRUE)?;
    Ok(Value::UNDEFINED)
}

/// A write deferred until the connection: `connect` runs it.
static WRITE_ON_CONNECT: MethodDef = closure("connect", write_on_connect);

fn write_on_connect(rt: &mut Rt, captured: Value, _: &[Value]) -> PyResult<Value> {
    let socket = env_item(captured, 0);
    let close = EV_CLOSE.get(rt)?;
    invoke(rt, socket, &OFF, &[close, env_item(captured, 5)])?;
    let args = [env_item(captured, 1), env_item(captured, 2), env_item(captured, 3), env_item(captured, 4)];
    invoke(rt, socket, &WRITE_GENERIC, &args)
}

/// A write deferred until the connection fails: the socket closed first.
static WRITE_ON_CLOSE: MethodDef = closure("onClose", write_on_close);

fn write_on_close(rt: &mut Rt, callback: Value, _: &[Value]) -> PyResult<Value> {
    let error = coded(rt, "ERR_SOCKET_CLOSED_BEFORE_CONNECTION", "Socket closed before the connection was established", None)?;
    call_this(rt, callback, Value::UNDEFINED, &[error])
}

// ---------------------------------------------------------------------------------------
// Connecting (Node's `lookupAndConnect`, `internalConnect`, `internalConnectMultiple`).
// ---------------------------------------------------------------------------------------

/// A connect request (Node's `TCPConnectWrap`/`PipeConnectWrap`).
#[native(module = "net", name = "TCPConnectWrap")]
struct Request {
    address: Value,
    port: Value,
    address_type: u8,
    local_address: Value,
    local_port: Value,
    /// The [`Attempts`] it belongs to (`undefined` for a single connect).
    context: Value,
    /// Its index among the context's addresses.
    current: usize,
}

#[native(js)]
impl Request {
    /// The address connected to.
    #[getter]
    fn address(&self) -> Value {
        self.address
    }

    /// The port connected to.
    #[getter]
    fn port(&self) -> Value {
        self.port
    }

    /// 4 or 6 (0 for a pipe).
    #[getter]
    fn address_type(&self) -> Value {
        int_value(i64::from(self.address_type))
    }

    /// The local address bound to, if any.
    #[getter]
    fn local_address(&self) -> Value {
        self.local_address
    }

    /// The local port bound to, if any.
    #[getter]
    fn local_port(&self) -> Value {
        self.local_port
    }
}

/// The addresses a connect tries in turn (Node's `context` of `internalConnectMultiple`).
#[native(module = "net", name = "ConnectContext")]
struct Attempts {
    socket: Value,
    /// `{ address, family }` objects in the order to try.
    addresses: Value,
    current: Cell<usize>,
    port: Value,
    local_port: Value,
    /// Milliseconds before the next address is tried.
    timeout: f64,
    timer: Slot,
    /// The errors of the failed attempts (a guest array).
    errors: Value,
}

#[native(js)]
impl Attempts {
    /// The errors of the failed attempts.
    #[getter]
    fn errors(&self) -> Value {
        self.errors
    }

    /// How many attempts started.
    #[getter]
    fn current(&self) -> f64 {
        self.current.get() as f64
    }
}

/// Whether `args[0]` already is `[options, cb]` from `normalizeArgs`.
fn is_normalized(rt: &mut Rt, value: Value) -> PyResult<bool> {
    let Some(items) = Gc::<List>::exact(value) else { return Ok(false) };
    if list::len(items) != 2 {
        return Ok(false);
    }
    let (options, callback) = (list::item_at(items, 0).unwrap_or(Value::UNDEFINED), list::item_at(items, 1).unwrap_or(Value::UNDEFINED));
    Ok(is_object(rt, options)? && (callback.is_none() || is_callable(rt, callback)))
}

/// Node's `normalizeArgs`: `[options, cb]` from the arguments of `connect` or `listen`.
fn normalize_args(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let Some(&first) = args.first() else {
        let options = new_object(rt)?;
        return env(rt, &[options, Value::NONE]);
    };
    let options = if is_object(rt, first)? {
        first
    } else if is_pipe_name(rt, first)? {
        let options = new_object(rt)?;
        assign(rt, options, &PATH, first)?;
        options
    } else {
        let options = new_object(rt)?;
        assign(rt, options, &PORT, first)?;
        if let Some(&host) = args.get(1)
            && host.is_str()
        {
            assign(rt, options, &HOST_OPTION, host)?;
        }
        options
    };
    let last = args.last().copied().unwrap_or(Value::UNDEFINED);
    let callback = if is_callable(rt, last) { last } else { Value::NONE };
    env(rt, &[options, callback])
}

/// Node's `Socket.prototype.connect`.
fn connect_socket(rt: &mut Rt, socket: Value, args: &[Value]) -> PyResult<()> {
    let normalized = match args.first() {
        Some(&first) if is_normalized(rt, first)? => first,
        _ => normalize_args(rt, args)?,
    };
    let options = item(rt, normalized, 0)?;
    let callback = item(rt, normalized, 1)?;
    if !is_nullish(callback) {
        once(rt, socket, &EV_CONNECT, callback)?;
    }
    let parent = field(rt, socket, &PARENT)?;
    if !is_nullish(parent) && js_truthy(field(rt, parent, &CONNECTING)?) {
        return Ok(());
    }
    let path = field(rt, options, &PATH)?;
    if field(rt, options, &PORT)?.is_undefined() && is_nullish(path) {
        let names = [text(rt, "options")?, text(rt, "port")?, text(rt, "path")?];
        let names = env(rt, &names)?;
        let error = node_error(rt, "missingArgs", &[names])?;
        return Err(throw(rt, error));
    }
    let own_write = state(rt, &SOCKET_WRITE);
    if field(rt, socket, &WRITE_PUBLIC)? != own_write {
        assign(rt, socket, &WRITE_PUBLIC, own_write)?;
    }
    if js_truthy(field(rt, socket, &DESTROYED)?) {
        assign(rt, socket, &K_HANDLE, Value::NONE)?;
        assign(rt, socket, &PEERNAME, Value::NONE)?;
        assign(rt, socket, &SOCKNAME, Value::NONE)?;
    }
    let pipe = js_truthy(path);
    if !js_truthy(socket_handle(rt, socket)?) {
        let hv = new_handle(rt, socket, pipe)?;
        assign(rt, socket, &K_HANDLE, hv)?;
        init_socket_handle(rt, socket)?;
    }
    invoke(rt, socket, &UNREF_TIMER, &[])?;
    assign(rt, socket, &CONNECTING, Value::TRUE)?;
    if pipe {
        if !path.is_str() {
            validate_named(rt, "validateString", path, "options.path", &[])?;
        }
        return internal_connect(rt, socket, path, Value::UNDEFINED, 0, Value::UNDEFINED, Value::UNDEFINED);
    }
    lookup_and_connect(rt, socket, options)
}

/// `'IPv4'`/`'IPv6'` as 4/6 (Node's `socketToDnsFamily`).
fn dns_family(family: Value) -> Value {
    if str_is(family, "IPv4") {
        int_value(4)
    } else if str_is(family, "IPv6") {
        int_value(6)
    } else {
        family
    }
}

/// Whether `value` is the number 4 or 6.
fn is_inet_family(value: Value) -> bool {
    super::number_is(value, 4) || super::number_is(value, 6)
}

/// Node's `lookupAndConnect`: resolves `options.host`, then connects.
fn lookup_and_connect(rt: &mut Rt, socket: Value, options: Value) -> PyResult<()> {
    let local_address = field(rt, options, &LOCAL_ADDRESS)?;
    let local_port = field(rt, options, &LOCAL_PORT)?;
    let host = field(rt, options, &HOST_OPTION)?;
    let host = if js_truthy(host) { host } else { text(rt, "localhost")? };
    let port = field(rt, options, &PORT)?;
    let auto_select = field(rt, options, &AUTO_SELECT)?;
    let attempt_timeout = field(rt, options, &AUTO_SELECT_TIMEOUT)?;
    if !host.is_str() {
        validate_named(rt, "validateString", host, "options.host", &[])?;
    }
    if js_truthy(local_address) && family_of_value(rt, local_address)? == 0 {
        let shown = to_text(rt, local_address)?;
        return Err(throw_coded(rt, "ERR_INVALID_IP_ADDRESS", &format!("Invalid IP address: {shown}"), Some(&JS_TYPE_ERROR_TYPE)));
    }
    if js_truthy(local_port) && !is_number(local_port) {
        validate_named(rt, "validateNumber", local_port, "options.localPort", &[])?;
    }
    if !port.is_undefined() {
        if !is_number(port) && !port.is_str() {
            let (name, number_name, string_name) = (text(rt, "options.port")?, text(rt, "number")?, text(rt, "string")?);
            let expected = env(rt, &[number_name, string_name])?;
            let error = node_error(rt, "invalidArgType", &[name, expected, port])?;
            return Err(throw(rt, error));
        }
        validate_port(rt, port, "Port")?;
    }
    let port = int_value(i64::from(if port.is_undefined() { 0 } else { crate::js_runtime::ops_helpers::js_to_int32(rt, port)? }));
    let auto_select = if is_nullish(auto_select) {
        js_truthy(state(rt, &AUTO_SELECT_DEFAULT))
    } else {
        if !auto_select.is_bool() {
            validate_named(rt, "validateBoolean", auto_select, "options.autoSelectFamily", &[])?;
        }
        auto_select == Value::TRUE
    };
    let timeout = if is_nullish(attempt_timeout) {
        number_of(state(rt, &AUTO_SELECT_TIMEOUT_DEFAULT))
    } else {
        if !(attempt_timeout.is_int() && attempt_timeout.as_int() >= 1 && attempt_timeout.as_int() <= i64::from(i32::MAX)) {
            validate_named(rt, "validateInt32", attempt_timeout, "options.autoSelectFamilyAttemptTimeout", &[int_value(1)])?;
        }
        number_of(attempt_timeout).max(10.0)
    };
    let address_type = family_of_value(rt, host)?;
    if address_type != 0 {
        return tick(rt, &CONNECT_TICK, &[socket, host, port, int_value(i64::from(address_type)), local_address, local_port]);
    }
    let lookup = field(rt, options, &LOOKUP)?;
    if !is_nullish(lookup) {
        check_function(rt, lookup, "options.lookup")?;
    }
    let family = dns_family(field(rt, options, &FAMILY)?);
    let hints = field(rt, options, &HINTS)?;
    let mut hints = if js_truthy(hints) { hints } else { int_value(0) };
    if !js_truthy(lookup)
        && crate::js_runtime::library::loaded(vm_of(rt), "node:dns")?.is_none()
        && let Some((family_i32, hints_i32)) = direct_lookup_params(family, hints)
        && let Some(host_str) = Gc::<Str>::exact(host)
        && let Ok(host_cstr) = std::ffi::CString::new(rust_text(host_str))
    {
        assign(rt, socket, &HOST, host)?;
        let all = family_i32 != 4 && family_i32 != 6 && !js_truthy(local_address) && auto_select;
        let captured = env(rt, &[socket, host, port, local_address, local_port, number(timeout), Value::from_bool(all)])?;
        let callback = bound(rt, &DIRECT_LOOKED_UP, captured)?;
        if let Some(immediate) = net_native::lookup_direct(vm_of(rt), host_cstr, family_i32, hints_i32, callback)? {
            abi::rooted(rt, 2, |rt, roots| {
                roots.set(0, callback);
                let wrapped = wrap_lookup(rt, immediate)?;
                roots.set(1, wrapped);
                crate::js_runtime::host::new_immediate(vm_of(rt), roots[0], &[roots[1]])?;
                Ok(())
            })?;
        }
        return Ok(());
    }
    if !is_inet_family(family) && super::number_is(hints, 0) {
        hints = export_of(vm_of(rt), "node:dns", "ADDRCONFIG")?;
    }
    let dns_options = new_object(rt)?;
    assign(rt, dns_options, &FAMILY, family)?;
    assign(rt, dns_options, &HINTS, hints)?;
    assign(rt, socket, &HOST, host)?;
    let lookup = if js_truthy(lookup) { lookup } else { export_of(vm_of(rt), "node:dns", "lookup")? };
    if !is_inet_family(family) && !js_truthy(local_address) && auto_select {
        assign(rt, dns_options, &ALL, Value::TRUE)?;
        let captured = env(rt, &[socket, host, port, local_address, local_port, number(timeout), options])?;
        let callback = bound(rt, &LOOKED_UP_ALL, captured)?;
        return call_this(rt, lookup, Value::UNDEFINED, &[host, dns_options, callback]).map(drop);
    }
    let captured = env(rt, &[socket, host, port, local_address, local_port, options])?;
    let callback = bound(rt, &LOOKED_UP, captured)?;
    call_this(rt, lookup, Value::UNDEFINED, &[host, dns_options, callback]).map(drop)
}

/// Validates `(family, hints)` for the direct `net_native` lookup path; returns `None` when
/// JS `dns.lookup` should validate and report the error.
fn direct_lookup_params(family: Value, hints: Value) -> Option<(c_int, c_int)> {
    let family_i32 = if is_nullish(family) || super::number_is(family, 0) {
        0
    } else if super::number_is(family, 4) {
        4
    } else if super::number_is(family, 6) {
        6
    } else {
        return None;
    };
    let valid_mask = (libc::AI_ADDRCONFIG | libc::AI_V4MAPPED | libc::AI_ALL) as u32;
    let mut hints_u32 = if is_nullish(hints) {
        0u32
    } else if hints.is_int() {
        u32::try_from(hints.as_int()).ok()?
    } else {
        return None;
    };
    if hints_u32 & !valid_mask != 0 {
        return None;
    }
    if family_i32 != 4 && family_i32 != 6 && hints_u32 == 0 {
        hints_u32 = libc::AI_ADDRCONFIG as u32;
    }
    Some((family_i32, hints_u32 as c_int))
}

/// A resolved `internal:net` lookup handed directly to `node:net`.
struct DirectLookup {
    result: net_native::LookupResult,
}

// SAFETY: `LookupResult` holds only `Arc<Vec<(String, u8)>>` or `c_int`, no GC values.
unsafe impl objects::native::NativeObject for DirectLookup {}

static DIRECT_LOOKUP_TYPE: TypeKey = TypeKey::new("js.node.net.DirectLookup");

/// Wraps a `net_native` lookup result for direct delivery to `node:net`.
pub(in crate::js_runtime) fn wrap_lookup(rt: &mut Rt, result: net_native::LookupResult) -> PyResult<Value> {
    let ty = match crate::js_runtime::type_rt(rt, &DIRECT_LOOKUP_TYPE) {
        Some(ty) => ty,
        None => {
            let ty = objects::typeops::new_static_type(
                rt,
                &objects::typeops::StaticTypeSpec {
                    name: "DirectLookup",
                    module: "net",
                    doc: None,
                    layout: objects::native::layout(0),
                    flags: objects::TypeFlags::NONE,
                    methods: &[],
                },
                &[],
            )?;
            vm_of(rt).register_type(&DIRECT_LOOKUP_TYPE, ty);
            ty
        }
    };
    objects::native::alloc(rt, ty, DirectLookup { result })
}

/// Builds Node's `getaddrinfo` error for a negative libuv status.
fn dns_error(rt: &mut Rt, status: c_int, host: Value) -> PyResult<Value> {
    let status_val = int_value(i64::from(status));
    let code = super::call_export(rt, "internal:errors", "lookupErrorCode", &[status_val])?;
    let code_str = to_text(rt, code)?;
    let host_str = to_text(rt, host)?;
    let message = if host_str.is_empty() {
        format!("getaddrinfo {code_str}")
    } else {
        format!("getaddrinfo {code_str} {host_str}")
    };
    let error = new_error(rt, &JS_ERROR_TYPE, &message)?;
    set_named(rt, error, "errno", status_val)?;
    set_named(rt, error, "code", code)?;
    let syscall = text(rt, "getaddrinfo")?;
    set_named(rt, error, "syscall", syscall)?;
    if !host_str.is_empty() {
        set_named(rt, error, "hostname", host)?;
    }
    Ok(error)
}

/// Direct `net_native::lookup_direct` callback for `lookup_and_connect`.
static DIRECT_LOOKED_UP: MethodDef = closure("emitLookup", direct_looked_up);

fn direct_looked_up(rt: &mut Rt, captured: Value, args: &[Value]) -> PyResult<Value> {
    let [socket, host, port, local_address, local_port, timeout, all] =
        [0, 1, 2, 3, 4, 5, 6].map(|index| env_item(captured, index));
    let wrapped = args.first().copied().unwrap_or(Value::UNDEFINED);
    let Some(result) = objects::native::get::<DirectLookup>(&wrapped).map(|d| d.result.clone()) else {
        return Ok(Value::UNDEFINED);
    };
    let all = js_truthy(all);
    if !all {
        match result {
            Err(status) => {
                let error = dns_error(rt, status, host)?;
                emit(rt, socket, &EV_LOOKUP, &[error, Value::UNDEFINED, Value::UNDEFINED, host])?;
                if js_truthy(field(rt, socket, &CONNECTING)?) {
                    tick(rt, &DESTROY_TICK, &[socket, error])?;
                }
            }
            Ok(addresses) => {
                let Some((ip_str, fam)) = addresses.first() else {
                    let error = dns_error(rt, -3008, host)?;
                    emit(rt, socket, &EV_LOOKUP, &[error, Value::UNDEFINED, Value::UNDEFINED, host])?;
                    if js_truthy(field(rt, socket, &CONNECTING)?) {
                        tick(rt, &DESTROY_TICK, &[socket, error])?;
                    }
                    return Ok(Value::UNDEFINED);
                };
                let ip = text(rt, ip_str)?;
                let fam = *fam;
                emit(rt, socket, &EV_LOOKUP, &[Value::NONE, ip, int_value(i64::from(fam)), host])?;
                if !js_truthy(field(rt, socket, &CONNECTING)?) {
                    return Ok(Value::UNDEFINED);
                }
                invoke(rt, socket, &UNREF_TIMER, &[])?;
                internal_connect(rt, socket, ip, port, fam, local_address, local_port)?;
            }
        }
        return Ok(Value::UNDEFINED);
    }
    if !js_truthy(field(rt, socket, &CONNECTING)?) {
        return Ok(Value::UNDEFINED);
    }
    let addresses = match result {
        Err(status) => {
            let error = dns_error(rt, status, host)?;
            emit(rt, socket, &EV_LOOKUP, &[error, Value::UNDEFINED, Value::UNDEFINED, host])?;
            tick(rt, &DESTROY_TICK, &[socket, error])?;
            return Ok(Value::UNDEFINED);
        }
        Ok(addresses) => addresses,
    };
    if addresses.is_empty() {
        let shown = to_text(rt, host)?;
        let error = new_error(rt, &JS_ERROR_TYPE, &format!("getaddrinfo ENOTFOUND {shown}"))?;
        let code = text(rt, "ENOTFOUND")?;
        set_named(rt, error, "code", code)?;
        let syscall = text(rt, "getaddrinfo")?;
        set_named(rt, error, "syscall", syscall)?;
        set_named(rt, error, "hostname", host)?;
        tick(rt, &DESTROY_TICK, &[socket, error])?;
        return Ok(Value::UNDEFINED);
    }
    let mut first_ip = Value::UNDEFINED;
    for (index, (ip_str, fam)) in addresses.iter().enumerate() {
        let ip = text(rt, ip_str)?;
        if index == 0 {
            first_ip = ip;
        }
        emit(rt, socket, &EV_LOOKUP, &[Value::NONE, ip, int_value(i64::from(*fam)), host])?;
        if !js_truthy(field(rt, socket, &CONNECTING)?) {
            return Ok(Value::UNDEFINED);
        }
    }
    if addresses.len() == 1 {
        invoke(rt, socket, &UNREF_TIMER, &[])?;
        internal_connect(rt, socket, first_ip, port, addresses[0].1, local_address, local_port)?;
        return Ok(Value::UNDEFINED);
    }
    let preferred = addresses[0].1;
    let mut g0 = Vec::with_capacity(addresses.len());
    let mut g1 = Vec::with_capacity(addresses.len());
    for (ip, fam) in addresses.iter() {
        if *fam == preferred {
            g0.push((ip.clone(), *fam));
        } else {
            g1.push((ip.clone(), *fam));
        }
    }
    let mut ordered = Vec::with_capacity(g0.len() + g1.len());
    for index in 0..g0.len().max(g1.len()) {
        if let Some(entry) = g0.get(index) {
            ordered.push(entry.clone());
        }
        if let Some(entry) = g1.get(index) {
            ordered.push(entry.clone());
        }
    }
    let ordered = wrap_lookup(rt, Ok(std::sync::Arc::new(ordered)))?;
    let attempted = list::from_slice(rt, &[])?;
    assign(rt, socket, &ATTEMPTED, attempted)?;
    let errors = list::from_slice(rt, &[])?;
    let class = Attempts::JS.install(vm_of(rt))?;
    let attempts = Attempts {
        socket,
        addresses: ordered,
        current: Cell::new(0),
        port,
        local_port,
        timeout: number_of(timeout),
        timer: Slot::new(Value::NONE),
        errors,
    };
    let context = crate::binding::class_alloc(rt, class, attempts)?;
    invoke(rt, socket, &UNREF_TIMER, &[])?;
    internal_connect_multiple(rt, context, false)?;
    Ok(Value::UNDEFINED)
}

/// `internalConnect` on the next tick for a literal address, unless the connect was given up.
static CONNECT_TICK: MethodDef = closure("connectTick", connect_tick);

fn connect_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [socket, host, port, address_type, local_address, local_port] = [0, 1, 2, 3, 4, 5].map(|index| args.get(index).copied().unwrap_or(Value::UNDEFINED));
    if js_truthy(field(rt, socket, &CONNECTING)?) {
        let address_type = u8::try_from(address_type.as_int()).unwrap_or(4);
        internal_connect(rt, socket, host, port, address_type, local_address, local_port)?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `connectErrorNT`: `socket.destroy(error)`.
static DESTROY_TICK: MethodDef = closure("connectErrorNT", destroy_tick);

fn destroy_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let socket = args.first().copied().unwrap_or(Value::UNDEFINED);
    let error = args.get(1).copied().unwrap_or(Value::UNDEFINED);
    invoke(rt, socket, &DESTROY, &[error])
}

/// Whether a `PerformanceObserver` watches `'net'` entries: `node:perf_hooks`'
/// `hasObserver`, once something loaded the module (no observer exists before).
fn net_observed(rt: &mut Rt) -> PyResult<bool> {
    if crate::js_runtime::library::loaded(vm_of(rt), "node:perf_hooks")?.is_none() {
        return Ok(false);
    }
    let net = text(rt, "net")?;
    let observed = super::call_export(rt, "node:perf_hooks", "hasObserver", &[net])?;
    Ok(js_truthy(observed))
}

/// Node's `startPerf(socket, kPerfHooksNetConnectContext, { type: 'net', name: 'connect',
/// detail: { host, port } })`.
fn start_connect_perf(rt: &mut Rt, socket: Value, host: Value, port: Value) -> PyResult<()> {
    let detail = new_object(rt)?;
    set_named(rt, detail, "host", host)?;
    set_named(rt, detail, "port", port)?;
    let context = new_object(rt)?;
    let (kind, name) = (text(rt, "net")?, text(rt, "connect")?);
    set_named(rt, context, "type", kind)?;
    set_named(rt, context, "name", name)?;
    set_named(rt, context, "detail", detail)?;
    let key = K_PERF_CONNECT.get(rt)?;
    super::call_export(rt, "node:perf_hooks", "startPerf", &[socket, key, context]).map(drop)
}

/// `ERR_IP_BLOCKED(ip)`.
fn ip_blocked(rt: &mut Rt, ip: Value) -> PyResult<Value> {
    let shown = to_text(rt, ip)?;
    coded(rt, "ERR_IP_BLOCKED", &format!("IP({shown}) is blocked by net.BlockList"), None)
}

/// Keeps `options.blockList` on `owner`, which must be a `net.BlockList`.
fn take_block_list(rt: &mut Rt, owner: Value, options: Value) -> PyResult<()> {
    static IS_BLOCK_LIST: Key = Key::name("isBlockList");
    let list = field(rt, options, &BLOCK_LIST)?;
    if !js_truthy(list) {
        return Ok(());
    }
    let class = export_of(vm_of(rt), "node:net", "BlockList")?;
    if !js_truthy(invoke(rt, class, &IS_BLOCK_LIST, &[list])?) {
        let (name, expected) = (text(rt, "options.blockList")?, text(rt, "net.BlockList")?);
        let error = node_error(rt, "invalidArgType", &[name, expected, list])?;
        return Err(throw(rt, error));
    }
    assign(rt, owner, &BLOCK_LIST, list)
}

/// Whether `owner.blockList` denies `address` (Node's `blockList?.check(address, family)`).
fn blocked(rt: &mut Rt, owner: Value, address: Value, address_type: u8) -> PyResult<bool> {
    static CHECK: Key = Key::name("check");
    let list = field(rt, owner, &BLOCK_LIST)?;
    if is_nullish(list) {
        return Ok(false);
    }
    let family = text(rt, if address_type == 6 { "ipv6" } else { "ipv4" })?;
    Ok(js_truthy(invoke(rt, list, &CHECK, &[address, family])?))
}

/// `ERR_INVALID_IP_ADDRESS(ip)`.
fn invalid_ip(rt: &mut Rt, ip: Value) -> PyResult<Value> {
    let shown = to_text(rt, ip)?;
    coded(rt, "ERR_INVALID_IP_ADDRESS", &format!("Invalid IP address: {shown}"), Some(&JS_TYPE_ERROR_TYPE))
}

/// `ERR_INVALID_ADDRESS_FAMILY(family, host, port)`.
fn invalid_family(rt: &mut Rt, family: Value, options: Value) -> PyResult<Value> {
    let host = field(rt, options, &HOST_OPTION)?;
    let port = field(rt, options, &PORT)?;
    let (shown_family, shown_host, shown_port) = (to_text(rt, family)?, to_text(rt, host)?, to_text(rt, port)?);
    let error = coded(rt, "ERR_INVALID_ADDRESS_FAMILY", &format!("Invalid address family: {shown_family} {shown_host}:{shown_port}"), Some(&JS_RANGE_ERROR_TYPE))?;
    set_named(rt, error, "host", host)?;
    set_named(rt, error, "port", port)?;
    Ok(error)
}

/// The `dns.lookup` callback of a single-address connect (Node's `emitLookup`).
static LOOKED_UP: MethodDef = closure("emitLookup", looked_up);

fn looked_up(rt: &mut Rt, captured: Value, args: &[Value]) -> PyResult<Value> {
    let [socket, host, port, local_address, local_port, options] = [0, 1, 2, 3, 4, 5].map(|index| env_item(captured, index));
    let [error, ip, address_type] = [0, 1, 2].map(|index| args.get(index).copied().unwrap_or(Value::UNDEFINED));
    emit(rt, socket, &EV_LOOKUP, &[error, ip, address_type, host])?;
    if !js_truthy(field(rt, socket, &CONNECTING)?) {
        return Ok(Value::UNDEFINED);
    }
    if js_truthy(error) {
        tick(rt, &DESTROY_TICK, &[socket, error])?;
    } else if !ip.is_str() || family_of_value(rt, ip)? == 0 {
        let error = invalid_ip(rt, ip)?;
        tick(rt, &DESTROY_TICK, &[socket, error])?;
    } else if !is_inet_family(address_type) {
        let error = invalid_family(rt, address_type, options)?;
        tick(rt, &DESTROY_TICK, &[socket, error])?;
    } else {
        invoke(rt, socket, &UNREF_TIMER, &[])?;
        let address_type = if super::number_is(address_type, 6) { 6 } else { 4 };
        internal_connect(rt, socket, ip, port, address_type, local_address, local_port)?;
    }
    Ok(Value::UNDEFINED)
}

/// The `dns.lookup({ all: true })` callback of an auto-selecting connect (Node's
/// `lookupAndConnectMultiple`): alternates the families, then tries each address.
static LOOKED_UP_ALL: MethodDef = closure("emitLookup", looked_up_all);

fn looked_up_all(rt: &mut Rt, captured: Value, args: &[Value]) -> PyResult<Value> {
    let [socket, host, port, local_address, local_port, timeout, options] = [0, 1, 2, 3, 4, 5, 6].map(|index| env_item(captured, index));
    let error = args.first().copied().unwrap_or(Value::UNDEFINED);
    let addresses = args.get(1).copied().unwrap_or(Value::UNDEFINED);
    if !js_truthy(field(rt, socket, &CONNECTING)?) {
        return Ok(Value::UNDEFINED);
    }
    if js_truthy(error) {
        emit(rt, socket, &EV_LOOKUP, &[error, Value::UNDEFINED, Value::UNDEFINED, host])?;
        tick(rt, &DESTROY_TICK, &[socket, error])?;
        return Ok(Value::UNDEFINED);
    }
    let groups = [list::with_capacity(rt, 4)?, list::with_capacity(rt, 4)?];
    let mut seen: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    let mut preferred = None;
    let count = length_of(rt, addresses)?;
    for index in 0..count {
        let address = item(rt, addresses, index)?;
        let ip = field(rt, address, &ADDRESS)?;
        let family = field(rt, address, &FAMILY)?;
        emit(rt, socket, &EV_LOOKUP, &[error, ip, family, host])?;
        if !js_truthy(field(rt, socket, &CONNECTING)?) {
            return Ok(Value::UNDEFINED);
        }
        if family_of_value(rt, ip)? != 0 && is_inet_family(family) {
            let six = super::number_is(family, 6);
            let first = *preferred.get_or_insert(six);
            let group = usize::from(six != first);
            let shown = to_text(rt, ip)?;
            if !seen[group].contains(&shown) {
                seen[group].push(shown);
                list::append(rt, groups[group], address)?;
            }
        }
    }
    let (first, second) = (list::len(groups[0]), list::len(groups[1]));
    if first == 0 && second == 0 {
        if count == 0 {
            let shown = to_text(rt, host)?;
            let error = new_error(rt, &JS_ERROR_TYPE, &format!("getaddrinfo ENOTFOUND {shown}"))?;
            let code = text(rt, "ENOTFOUND")?;
            set_named(rt, error, "code", code)?;
            let syscall = text(rt, "getaddrinfo")?;
            set_named(rt, error, "syscall", syscall)?;
            set_named(rt, error, "hostname", host)?;
            tick(rt, &DESTROY_TICK, &[socket, error])?;
            return Ok(Value::UNDEFINED);
        }
        let head = item(rt, addresses, 0)?;
        let ip = field(rt, head, &ADDRESS)?;
        let family = field(rt, head, &FAMILY)?;
        if family_of_value(rt, ip)? == 0 {
            let error = invalid_ip(rt, ip)?;
            tick(rt, &DESTROY_TICK, &[socket, error])?;
        } else if !is_inet_family(family) {
            let error = invalid_family(rt, family, options)?;
            tick(rt, &DESTROY_TICK, &[socket, error])?;
        }
        return Ok(Value::UNDEFINED);
    }
    let ordered = list::with_capacity(rt, first + second)?;
    for index in 0..first.max(second) {
        for group in groups {
            if let Some(address) = list::item_at(group, index) {
                list::append(rt, ordered, address)?;
            }
        }
    }
    if list::len(ordered) == 1 {
        let address = list::item_at(ordered, 0).unwrap_or(Value::UNDEFINED);
        let ip = field(rt, address, &ADDRESS)?;
        let family = field(rt, address, &FAMILY)?;
        invoke(rt, socket, &UNREF_TIMER, &[])?;
        let address_type = if super::number_is(family, 6) { 6 } else { 4 };
        internal_connect(rt, socket, ip, port, address_type, local_address, local_port)?;
        return Ok(Value::UNDEFINED);
    }
    let attempted = list::from_slice(rt, &[])?;
    assign(rt, socket, &ATTEMPTED, attempted)?;
    let errors = list::from_slice(rt, &[])?;
    let class = Attempts::JS.install(vm_of(rt))?;
    let attempts = Attempts {
        socket,
        addresses: ordered.value(rt),
        current: Cell::new(0),
        port,
        local_port,
        timeout: number_of(timeout),
        timer: Slot::new(Value::NONE),
        errors,
    };
    let context = crate::binding::class_alloc(rt, class, attempts)?;
    invoke(rt, socket, &UNREF_TIMER, &[])?;
    internal_connect_multiple(rt, context, false)?;
    Ok(Value::UNDEFINED)
}

/// The local address to bind a connecting socket to (`localAddress`, `localPort`), with the
/// unspecified address of the family for a port alone.
fn local_binding(rt: &mut Rt, local_address: Value, local_port: Value, address_type: u8) -> PyResult<Option<(Value, Value)>> {
    if !js_truthy(local_address) && !js_truthy(local_port) {
        return Ok(None);
    }
    let address = if js_truthy(local_address) { local_address } else { text(rt, if address_type == 4 { "0.0.0.0" } else { "::" })? };
    let port = if js_truthy(local_port) { local_port } else { int_value(0) };
    Ok(Some((address, port)))
}

/// What starting a connect on a handle came to.
enum Started {
    /// Under way, or failing later from the event loop.
    Pending,
    /// Binding the local address failed: the errno.
    BindFailed(c_int),
    /// The connect failed at once: the errno.
    Failed(c_int),
    /// The socket's `blockList` denies the address.
    Blocked,
}

/// Starts connecting the handle `hv` for `request`: binds the local address first (as libuv
/// does), emits `'connectionAttempt'`, then starts the connect.
fn start_connect(rt: &mut Rt, socket: Value, hv: Value, request: Value, local: Option<(Value, Value)>) -> PyResult<Started> {
    let Some(handle) = handle_of(rt, &hv) else { return Ok(Started::Failed(libc::EBADF)) };
    let Some(req) = objects::native::get::<Request>(&request) else { return Ok(Started::Failed(libc::EINVAL)) };
    let (address, port, address_type) = (req.address, req.port, req.address_type);
    let shown = to_text(rt, address)?;
    let sock = handle.socket();
    if sock.is_null() {
        return Ok(Started::Failed(libc::EBADF));
    }
    if handle.connecting.get() {
        return Ok(Started::Failed(libc::EALREADY));
    }
    if let Some((local_address, local_port)) = local
        && !handle.pipe
    {
        let local_text = to_text(rt, local_address)?;
        let local_port = u16::try_from(js_to_number(rt, local_port)? as i64).unwrap_or(0);
        let status = net_native::bind_tcp(sock, &local_text, local_port, false, false);
        if status < 0 {
            return Ok(Started::BindFailed(-status));
        }
    }
    let multiple = objects::native::get::<Attempts>(&req.context).is_some();
    let screened = |rt: &mut Rt| if address_type == 0 { Ok(false) } else { blocked(rt, socket, address, address_type) };
    let attempt = (|| {
        if multiple && screened(rt)? {
            return Ok(true);
        }
        emit(rt, socket, &EV_ATTEMPT, &[address, port, int_value(i64::from(address_type))])?;
        if multiple { Ok(false) } else { screened(rt) }
    })();
    if attempt? {
        return Ok(Started::Blocked);
    }
    handle.eof.set(false);
    handle.connecting.set(true);
    handle.request.set(rt, This::new(hv), request);
    let status = if handle.pipe {
        net_native::connect_pipe(sock, &shown)
    } else {
        let port = u16::try_from(if port.is_int() { port.as_int() } else { number_of(port) as i64 }).unwrap_or(0);
        net_native::connect_tcp(sock, &shown, port)
    };
    if status < 0 {
        return Ok(Started::Failed(-status));
    }
    Ok(Started::Pending)
}

/// A connect request record.
fn new_request(rt: &mut Rt, address: Value, port: Value, address_type: u8, local: Option<(Value, Value)>, context: Value, current: usize) -> PyResult<Value> {
    let class = Request::JS.install(vm_of(rt))?;
    let (local_address, local_port) = local.unwrap_or((Value::UNDEFINED, Value::UNDEFINED));
    let request = Request { address, port, address_type, local_address, local_port, context, current };
    crate::binding::class_alloc(rt, class, request)
}

/// Node's `internalConnect`: one address (`address_type` 0 for a pipe path).
fn internal_connect(rt: &mut Rt, socket: Value, address: Value, port: Value, address_type: u8, local_address: Value, local_port: Value) -> PyResult<()> {
    let hv = socket_handle(rt, socket)?;
    let local = if address_type == 0 { None } else { local_binding(rt, local_address, local_port, address_type)? };
    let request = new_request(rt, address, port, address_type, local, Value::UNDEFINED, 0)?;
    match start_connect(rt, socket, hv, request, local)? {
        Started::Pending if address_type != 0 && net_observed(rt)? => start_connect_perf(rt, socket, address, port),
        Started::Pending => Ok(()),
        Started::BindFailed(errno) => {
            let (local_address, local_port) = local.unwrap_or((Value::UNDEFINED, Value::UNDEFINED));
            let error = exception_with_host_port(rt, errno, "bind", local_address, local_port, None)?;
            invoke(rt, socket, &DESTROY, &[error]).map(drop)
        }
        Started::Failed(errno) => {
            let error = exception_with_host_port(rt, errno, "connect", address, port, None)?;
            invoke(rt, socket, &DESTROY, &[error]).map(drop)
        }
        Started::Blocked => {
            let error = ip_blocked(rt, address)?;
            invoke(rt, socket, &DESTROY, &[error]).map(drop)
        }
    }
}

/// Node's `internalConnectMultiple`: the next address of `context`, or the end of trying.
fn internal_connect_multiple(rt: &mut Rt, context: Value, canceled: bool) -> PyResult<()> {
    let Some(attempts) = objects::native::get::<Attempts>(&context) else { return Ok(()) };
    clear_timer(rt, attempts.timer.get())?;
    let socket = attempts.socket;
    if js_truthy(field(rt, socket, &ABORTED)?) {
        return Ok(());
    }
    let direct_entry = objects::native::get::<DirectLookup>(&attempts.addresses).map(|direct| {
        match &direct.result {
            Ok(list) => (list.len(), list.get(attempts.current.get()).cloned()),
            Err(_) => (0, None),
        }
    });
    let count = match &direct_entry {
        Some((count, _)) => *count,
        None => length_of(rt, attempts.addresses)?,
    };
    if canceled || attempts.current.get() >= count {
        let errors = Gc::<List>::exact(attempts.errors).expect("errors are an array");
        let error = if list::len(errors) == 0 {
            coded(rt, "ERR_SOCKET_CONNECTION_TIMEOUT", "Socket connection timeout", None)?
        } else {
            aggregate_error(rt, attempts.errors)?
        };
        return invoke(rt, socket, &DESTROY, &[error]).map(drop);
    }
    let current = attempts.current.get();
    attempts.current.set(current + 1);
    if current > 0 {
        let old = socket_handle(rt, socket)?;
        if let Some(handle) = handle_of(rt, &old) {
            close_stream(rt, handle)?;
        }
        let fresh = new_handle(rt, socket, false)?;
        assign(rt, socket, &K_HANDLE, fresh)?;
        init_socket_handle(rt, socket)?;
    }
    let (address, address_type) = match direct_entry {
        Some((_, Some((ip_str, fam)))) => (text(rt, &ip_str)?, fam),
        _ => {
            let entry = item(rt, attempts.addresses, current)?;
            let address = field(rt, entry, &ADDRESS)?;
            let family = field(rt, entry, &FAMILY)?;
            let address_type = if super::number_is(family, 6) { 6 } else { 4 };
            (address, address_type)
        }
    };
    let (port, local_port) = (attempts.port, attempts.local_port);
    let local = if js_truthy(local_port) { local_binding(rt, Value::UNDEFINED, local_port, address_type)? } else { None };
    let request = new_request(rt, address, port, address_type, local, context, current)?;
    let attempted = field(rt, socket, &ATTEMPTED)?;
    let shown = format!("{}:{}", to_text(rt, address)?, to_text(rt, port)?);
    let shown = text(rt, &shown)?;
    let hv = socket_handle(rt, socket)?;
    let started = start_connect(rt, socket, hv, request, local)?;
    if let Some(attempted) = Gc::<List>::exact(attempted) {
        list::append(rt, attempted, shown)?;
    }
    match started {
        Started::Pending => {}
        Started::BindFailed(errno) => {
            let (local_address, local_port) = local.unwrap_or((Value::UNDEFINED, Value::UNDEFINED));
            let error = exception_with_host_port(rt, errno, "bind", local_address, local_port, None)?;
            push_error(rt, attempts.errors, error)?;
            return internal_connect_multiple(rt, context, false);
        }
        Started::Failed(errno) => {
            let error = exception_with_host_port(rt, errno, "connect", address, port, None)?;
            push_error(rt, attempts.errors, error)?;
            emit(rt, socket, &EV_ATTEMPT_FAILED, &[address, port, int_value(i64::from(address_type)), error])?;
            return internal_connect_multiple(rt, context, false);
        }
        Started::Blocked => {
            let error = ip_blocked(rt, address)?;
            push_error(rt, attempts.errors, error)?;
            emit(rt, socket, &EV_ATTEMPT_FAILED, &[address, port, int_value(i64::from(address_type)), error])?;
            return internal_connect_multiple(rt, context, false);
        }
    }
    if current + 1 < count {
        let callback = bound(rt, &ATTEMPT_TIMED_OUT, Value::NONE)?;
        let timer = timer(rt, callback, attempts.timeout, false, &[context, request, hv])?;
        attempts.timer.set(rt, This::new(context), timer);
    }
    Ok(())
}

/// Appends `error` to the errors of a connect.
fn push_error(rt: &mut Rt, errors: Value, error: Value) -> PyResult<()> {
    let errors = Gc::<List>::exact(errors).expect("errors are an array");
    list::append(rt, errors, error)
}

/// Node's `NodeAggregateError(errors)`: an `AggregateError` with the first error's code.
fn aggregate_error(rt: &mut Rt, errors: Value) -> PyResult<Value> {
    let class = registered(rt, &crate::js_runtime::promise::JS_AGGREGATE_ERROR_TYPE)?.value(rt);
    let error = construct(rt, class, &[errors])?;
    let first = item(rt, errors, 0)?;
    let code = if is_nullish(first) { Value::UNDEFINED } else { set_named_get(rt, first, "code")? };
    set_named(rt, error, "code", code)?;
    Ok(error)
}

/// `obj[name]` for a property name known at compile time.
fn set_named_get(rt: &mut Rt, obj: Value, name: &'static str) -> PyResult<Value> {
    let key = crate::js_runtime::name(rt, name)?;
    get(rt, obj, key)
}

/// Node's `internalConnectMultipleTimeout`: gives up on one address, tries the next.
static ATTEMPT_TIMED_OUT: MethodDef = closure("internalConnectMultipleTimeout", attempt_timed_out);

fn attempt_timed_out(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [context, request, hv] = [0, 1, 2].map(|index| args.get(index).copied().unwrap_or(Value::UNDEFINED));
    let (Some(attempts), Some(req)) = (objects::native::get::<Attempts>(&context), objects::native::get::<Request>(&request)) else {
        return Ok(Value::UNDEFINED);
    };
    let socket = attempts.socket;
    emit(rt, socket, &EV_ATTEMPT_TIMEOUT, &[req.address, req.port, int_value(i64::from(req.address_type))])?;
    if let Some(handle) = handle_of(rt, &hv) {
        if handle.request.get() == request {
            handle.request.set_immediate(Value::NONE);
        }
        let error = connection_error(rt, request, libc::ETIMEDOUT)?;
        push_error(rt, attempts.errors, error)?;
        close_stream(rt, handle)?;
    }
    if js_truthy(field(rt, socket, &CONNECTING)?) {
        internal_connect_multiple(rt, context, false)?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `createConnectionError(req, status)`.
fn connection_error(rt: &mut Rt, request: Value, errno: c_int) -> PyResult<Value> {
    let Some(req) = objects::native::get::<Request>(&request) else { return errno_exception(rt, errno, "connect") };
    let (address, port, local_address, local_port) = (req.address, req.port, req.local_address, req.local_port);
    let details = if js_truthy(local_address) && js_truthy(local_port) {
        Some(format!("{}:{}", to_text(rt, local_address)?, to_text(rt, local_port)?))
    } else {
        None
    };
    let has_details = details.is_some();
    let error = exception_with_host_port(rt, errno, "connect", address, port, details)?;
    if has_details {
        set_named(rt, error, "localAddress", local_address)?;
        set_named(rt, error, "localPort", local_port)?;
    }
    Ok(error)
}

/// A connect of `handle` settled with `status` (0 or an errno): Node's `afterConnect` or
/// `afterConnectMultiple`.
fn after_connect_status(rt: &mut Rt, hv: Value, handle: &Handle, status: c_int) -> PyResult<()> {
    let request = handle.request.get();
    handle.request.set_immediate(Value::NONE);
    connect_settled(rt, hv, handle, request, status)
}

/// `request` of `handle` settled with `status` (0 or a negative errno, as libuv reports it).
fn connect_settled(rt: &mut Rt, hv: Value, handle: &Handle, request: Value, status: c_int) -> PyResult<()> {
    handle.connecting.set(false);
    if status != 0 {
        close_stream(rt, handle)?;
    }
    let Some(req) = objects::native::get::<Request>(&request) else { return Ok(()) };
    let (context, current) = (req.context, req.current);
    if let Some(attempts) = objects::native::get::<Attempts>(&context) {
        clear_timer(rt, attempts.timer.get())?;
        if status == 0 && current + 1 != attempts.current.get() {
            close_stream(rt, handle)?;
            return Ok(());
        }
        if status == 0 && net_observed(rt)? {
            start_connect_perf(rt, attempts.socket, req.address, req.port)?;
        }
        if status != 0 {
            let socket = attempts.socket;
            let error = connection_error(rt, request, -status)?;
            push_error(rt, attempts.errors, error)?;
            let (address, port, address_type) = (req.address, req.port, req.address_type);
            emit(rt, socket, &EV_ATTEMPT_FAILED, &[address, port, int_value(i64::from(address_type)), error])?;
            if js_truthy(field(rt, socket, &CONNECTING)?) {
                internal_connect_multiple(rt, context, status == -libc::ECANCELED)?;
            }
            return Ok(());
        }
    }
    after_connect(rt, hv, handle, request, status)
}

/// Node's `afterConnect`: `'connect'` and `'ready'`, then the first read; or the error.
fn after_connect(rt: &mut Rt, hv: Value, handle: &Handle, request: Value, status: c_int) -> PyResult<()> {
    let socket = handle.owner.get();
    if js_truthy(field(rt, socket, &DESTROYED)?) {
        return Ok(());
    }
    assign(rt, socket, &CONNECTING, Value::FALSE)?;
    assign(rt, socket, &SOCKNAME, Value::NONE)?;
    if status != 0 {
        let error = connection_error(rt, request, -status)?;
        if let Some(req) = objects::native::get::<Request>(&request) {
            let (address, port, address_type) = (req.address, req.port, req.address_type);
            emit(rt, socket, &EV_ATTEMPT_FAILED, &[address, port, int_value(i64::from(address_type)), error])?;
        }
        return invoke(rt, socket, &DESTROY, &[error]).map(drop);
    }
    invoke(rt, socket, &UNREF_TIMER, &[])?;
    if !handle.pipe && js_truthy(field(rt, socket, &K_NO_DELAY)?) {
        invoke(rt, hv, &SET_NO_DELAY, &[Value::TRUE])?;
    }
    if !handle.pipe && js_truthy(field(rt, socket, &K_KEEP_ALIVE)?) {
        let delay = field(rt, socket, &K_KEEP_ALIVE_DELAY)?;
        invoke(rt, hv, &SET_KEEP_ALIVE, &[Value::TRUE, delay])?;
    }
    let tos = field(rt, socket, &K_SET_TOS)?;
    if !handle.pipe && !tos.is_undefined() {
        let tos = crate::js_runtime::ops_helpers::js_to_int32(rt, tos)?;
        let sock = handle.socket();
        let status = if sock.is_null() { -libc::EBADF } else { net_native::set_type_of_service(sock, tos) };
        if status < 0 && status != -libc::EBADF {
            let error = errno_exception(rt, -status, "setTypeOfService")?;
            emit(rt, socket, &EV_ERROR, &[error])?;
        }
    }
    emit(rt, socket, &EV_CONNECT, &[])?;
    emit(rt, socket, &EV_READY, &[])?;
    if !js_truthy(invoke(rt, socket, &IS_PAUSED, &[])?) {
        invoke(rt, socket, &READ, &[int_value(0)])?;
    }
    if js_truthy(field(rt, socket, &K_PERF_CONNECT)?) && net_observed(rt)? {
        let key = K_PERF_CONNECT.get(rt)?;
        super::call_export(rt, "node:perf_hooks", "stopPerf", &[socket, key])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Server.
// ---------------------------------------------------------------------------------------

/// Node's `net.Server`.
pub(crate) struct Server;

#[native(
    js,
    open,
    module = "net",
    extends = super::events::EventEmitter,
    fields = ["_connections", "_handle", "_usingWorkers", "_workers", "_unref", "_listeningId", "allowHalfOpen", "pauseOnConnect", "noDelay", "keepAlive", "keepAliveInitialDelay", "highWaterMark"]
)]
impl Server {
    /// `new net.Server([options][, connectionListener])`; a plain call constructs.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value, connection_listener: Value) -> PyResult<Value> {
        let class = Self::JS.install(vm_of(rt))?;
        if !crate::js_runtime::ops_helpers::instance_of(rt, this.value(), class)? {
            return construct(rt, class, &[options, connection_listener]);
        }
        init_server(rt, this.value(), options, connection_listener)?;
        Ok(Value::UNDEFINED)
    }

    /// Node's `setupListenHandle`: listens on `address:port` (`port` -1 and `addressType` -1:
    /// the pipe `address`), on the descriptor `fd`, or on the handle already set.
    #[native(js = "_listen2")]
    fn listen2(this: This, rt: &mut Rt, address: Value, port: Value, address_type: Value, backlog: Value, fd: Value, flags: Value) -> PyResult<()> {
        setup_listen_handle(rt, this.value(), address, port, address_type, backlog, fd, flags)
    }

    /// Starts accepting connections: `(port[, host][, backlog][, cb])`, `(path[, backlog][, cb])`,
    /// `(options[, cb])` or `(handle[, backlog][, cb])`.
    fn listen(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<This> {
        listen(rt, this.value(), args)?;
        Ok(this)
    }

    /// Whether the server listens.
    #[getter]
    #[native(enumerable)]
    fn listening(this: This, rt: &mut Rt) -> PyResult<bool> {
        Ok(js_truthy(field(rt, this.value(), &HANDLE_PRIVATE)?))
    }

    /// The bound address `{ address, family, port }`, the pipe name, or `null`.
    fn address(this: This, rt: &mut Rt) -> PyResult<Value> {
        let server = this.value();
        let hv = field(rt, server, &HANDLE_PRIVATE)?;
        if let Some(handle) = handle_of(rt, &hv).filter(|handle| !handle.pipe) {
            let out = new_object(rt)?;
            let status = fill_endpoint(rt, handle, out, false)?;
            if !super::number_is(status, 0) {
                let errno = c_int::try_from(-status.as_int()).unwrap_or(libc::EIO);
                let error = errno_exception(rt, errno, "address")?;
                return Err(throw(rt, error));
            }
            return Ok(out);
        }
        let pipe = field(rt, server, &PIPE_NAME)?;
        if js_truthy(pipe) { Ok(pipe) } else { Ok(Value::NONE) }
    }

    /// `callback(null, count)` on the next tick.
    fn get_connections(this: This, rt: &mut Rt, callback: Value) -> PyResult<This> {
        let connections = field(rt, this.value(), &CONNECTIONS)?;
        next_tick(rt, callback, &[Value::NONE, connections])?;
        Ok(this)
    }

    /// Stops accepting; `'close'` follows once the connections end.
    fn close(this: This, rt: &mut Rt, callback: Value) -> PyResult<This> {
        let server = this.value();
        let id = field(rt, server, &LISTENING_ID)?;
        let id = add_number(rt, id, 1)?;
        assign(rt, server, &LISTENING_ID, id)?;
        let hv = field(rt, server, &HANDLE_PRIVATE)?;
        if is_callable(rt, callback) {
            let listener = if js_truthy(hv) { callback } else { bound(rt, &NOT_RUNNING, callback)? };
            once(rt, server, &EV_CLOSE, listener)?;
        }
        if js_truthy(hv) {
            match handle_of(rt, &hv) {
                Some(handle) => {
                    close_stream(rt, handle)?;
                }
                None => {
                    invoke(rt, hv, &CLOSE, &[])?;
                }
            }
            assign(rt, server, &HANDLE_PRIVATE, Value::NONE)?;
        }
        invoke(rt, server, &EMIT_CLOSE_IF_DRAINED, &[])?;
        Ok(this)
    }

    /// `'close'` on the next tick once neither the handle nor a connection remains.
    #[native(js = "_emitCloseIfDrained")]
    fn emit_close_if_drained(this: This, rt: &mut Rt) -> PyResult<()> {
        let server = this.value();
        if js_truthy(field(rt, server, &HANDLE_PRIVATE)?) || js_truthy(field(rt, server, &CONNECTIONS)?) {
            return Ok(());
        }
        tick(rt, &EMIT_CLOSE_NT, &[server])
    }

    /// Keeps the loop alive while the server listens.
    #[native(js = "ref")]
    fn add_ref(this: This, rt: &mut Rt) -> PyResult<This> {
        set_server_ref(rt, this.value(), true)?;
        Ok(this)
    }

    /// Lets the loop end while the server listens.
    fn unref(this: This, rt: &mut Rt) -> PyResult<This> {
        set_server_ref(rt, this.value(), false)?;
        Ok(this)
    }

    /// `Server.prototype[Symbol.for('nodejs.rejection')]`: a rejected `'connection'`
    /// listener destroys that socket; any other becomes `'error'`.
    #[native(setup)]
    fn setup(rt: &mut Rt, _class: Value, prototype: Value) -> PyResult<()> {
        use crate::js_runtime::open_class::define;
        use crate::js_runtime::properties::Descriptor;
        let key = REJECTION.get(rt)?;
        let method = bound(rt, &CAPTURE_REJECTION, Value::NONE)?;
        define(rt, prototype, key, &Descriptor::full_data(method, true, true, true))
    }
}

/// Node's `Server` constructor body.
fn init_server(rt: &mut Rt, this: Value, options: Value, connection_listener: Value) -> PyResult<()> {
    let emitter = super::events::EventEmitter::JS.install(vm_of(rt))?;
    base_init(rt, emitter, this, &[])?;
    let connection = EV_CONNECTION.get(rt)?;
    let options = if is_callable(rt, options) {
        invoke(rt, this, &ON, &[connection, options])?;
        new_object(rt)?
    } else if is_nullish(options) || is_object(rt, options)? {
        let copy = new_object(rt)?;
        if !is_nullish(options) {
            let target = Gc::<objects::dict::Dict>::exact(copy).expect("fresh object");
            spread_object(rt, target, options)?;
        }
        if is_callable(rt, connection_listener) {
            invoke(rt, this, &ON, &[connection, connection_listener])?;
        }
        copy
    } else {
        let (name, expected) = (text(rt, "options")?, text(rt, "Object")?);
        let error = node_error(rt, "invalidArgType", &[name, expected, options])?;
        return Err(throw(rt, error));
    };
    let delay = field(rt, options, &KEEP_ALIVE_DELAY)?;
    if !delay.is_undefined() {
        if !is_number(delay) {
            validate_named(rt, "validateNumber", delay, "options.keepAliveInitialDelay", &[])?;
        }
        if number_of(delay) < 0.0 {
            assign(rt, options, &KEEP_ALIVE_DELAY, int_value(0))?;
        }
    }
    let high_water_mark = field(rt, options, &HIGH_WATER_MARK)?;
    if !high_water_mark.is_undefined() {
        if !is_number(high_water_mark) {
            validate_named(rt, "validateNumber", high_water_mark, "options.highWaterMark", &[])?;
        }
        if number_of(high_water_mark) < 0.0 {
            let default = default_high_water_mark(rt)?;
            assign(rt, options, &HIGH_WATER_MARK, default)?;
        }
    }
    assign(rt, this, &CONNECTIONS, int_value(0))?;
    assign(rt, this, &HANDLE_PRIVATE, Value::NONE)?;
    assign(rt, this, &USING_WORKERS, Value::FALSE)?;
    let workers = list::from_slice(rt, &[])?;
    assign(rt, this, &WORKERS, workers)?;
    assign(rt, this, &UNREF_FIELD, Value::FALSE)?;
    assign(rt, this, &LISTENING_ID, int_value(1))?;
    let allow_half_open = field(rt, options, &ALLOW_HALF_OPEN)?;
    assign(rt, this, &ALLOW_HALF_OPEN, if js_truthy(allow_half_open) { allow_half_open } else { Value::FALSE })?;
    let pause = js_truthy(field(rt, options, &PAUSE_ON_CONNECT)?);
    assign(rt, this, &PAUSE_ON_CONNECT, Value::from_bool(pause))?;
    let no_delay = js_truthy(field(rt, options, &NO_DELAY)?);
    assign(rt, this, &NO_DELAY, Value::from_bool(no_delay))?;
    let keep_alive = js_truthy(field(rt, options, &KEEP_ALIVE)?);
    assign(rt, this, &KEEP_ALIVE, Value::from_bool(keep_alive))?;
    let delay = field(rt, options, &KEEP_ALIVE_DELAY)?;
    let delay = whole_seconds(rt, delay)?;
    assign(rt, this, &KEEP_ALIVE_DELAY, int_value(i64::from(delay)))?;
    let high_water_mark = field(rt, options, &HIGH_WATER_MARK)?;
    let high_water_mark = if is_nullish(high_water_mark) { default_high_water_mark(rt)? } else { high_water_mark };
    assign(rt, this, &HIGH_WATER_MARK, high_water_mark)?;
    take_block_list(rt, this, options)
}

/// `stream.getDefaultHighWaterMark(false)`.
fn default_high_water_mark(rt: &mut Rt) -> PyResult<Value> {
    let get_default = export_of(vm_of(rt), "node:stream", "getDefaultHighWaterMark")?;
    call_this(rt, get_default, Value::UNDEFINED, &[Value::FALSE])
}

/// `server.ref()`/`server.unref()`.
fn set_server_ref(rt: &mut Rt, server: Value, referenced: bool) -> PyResult<()> {
    assign(rt, server, &UNREF_FIELD, Value::from_bool(!referenced))?;
    let hv = field(rt, server, &HANDLE_PRIVATE)?;
    match handle_of(rt, &hv) {
        Some(handle) => {
            handle.refed.set(referenced);
            sync_ref(handle);
            Ok(())
        }
        None if js_truthy(hv) => invoke(rt, hv, if referenced { &REF } else { &UNREF }, &[]).map(drop),
        None => Ok(()),
    }
}

/// `cb(new ERR_SERVER_NOT_RUNNING())` on `'close'` of a server that was not listening.
static NOT_RUNNING: MethodDef = closure("close", not_running);

fn not_running(rt: &mut Rt, callback: Value, _: &[Value]) -> PyResult<Value> {
    let error = coded(rt, "ERR_SERVER_NOT_RUNNING", "Server is not running.", None)?;
    call_this(rt, callback, Value::UNDEFINED, &[error])
}

/// `Server.prototype[captureRejectionSymbol](err, event, sock)`.
static CAPTURE_REJECTION: MethodDef = receiver_function("[nodejs.rejection]", capture_rejection);

fn capture_rejection(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [server, error, event, socket] = [0, 1, 2, 3].map(|index| args.get(index).copied().unwrap_or(Value::UNDEFINED));
    if str_is(event, "connection") {
        invoke(rt, socket, &DESTROY, &[error])
    } else {
        emit(rt, server, &EV_ERROR, &[error])
    }
}

/// `flags` of a listen: bit 0 is libuv's `UV_TCP_IPV6ONLY`.
fn listen_flags(rt: &mut Rt, options: Value) -> PyResult<i32> {
    let mut flags = 0;
    if field(rt, options, &IPV6_ONLY)? == Value::TRUE {
        flags |= 1;
    }
    if field(rt, options, &REUSE_PORT)? == Value::TRUE {
        flags |= 2;
    }
    Ok(flags)
}

/// `toNumber(x) || …` of a listen's trailing backlog arguments: the number, or `false`.
fn backlog_argument(rt: &mut Rt, value: Value) -> PyResult<Value> {
    Ok(match to_number(rt, value)? {
        Some(n) if n != 0.0 => number(n),
        _ => Value::FALSE,
    })
}

/// Node's `Server.prototype.listen`.
fn listen(rt: &mut Rt, server: Value, args: &[Value]) -> PyResult<()> {
    let normalized = normalize_args(rt, args)?;
    let mut options = item(rt, normalized, 0)?;
    let callback = item(rt, normalized, 1)?;
    if js_truthy(field(rt, server, &HANDLE_PRIVATE)?) {
        return Err(throw_coded(rt, "ERR_SERVER_ALREADY_LISTEN", "Listen method has been called more than once without closing.", None));
    }
    if !is_nullish(callback) {
        once(rt, server, &EV_LISTENING, callback)?;
    }
    let mut backlog_from_args = backlog_argument(rt, args.get(1).copied().unwrap_or(Value::FALSE))?;
    if backlog_from_args == Value::FALSE {
        backlog_from_args = backlog_argument(rt, args.get(2).copied().unwrap_or(Value::FALSE))?;
    }
    let private_handle = field(rt, options, &HANDLE_PRIVATE)?;
    if js_truthy(private_handle) {
        options = private_handle;
    } else {
        let handle = field(rt, options, &HANDLE_OPTION)?;
        if js_truthy(handle) {
            options = handle;
        }
    }
    let flags = int_value(i64::from(listen_flags(rt, options)?));
    let id = field(rt, server, &LISTENING_ID)?;
    let id = add_number(rt, id, 1)?;
    assign(rt, server, &LISTENING_ID, id)?;
    let minus_one = int_value(-1);
    if handle_of(rt, &options).is_some() {
        assign(rt, server, &HANDLE_PRIVATE, options)?;
        invoke(rt, server, &LISTEN2, &[Value::NONE, minus_one, minus_one, backlog_from_args, Value::UNDEFINED])?;
        return Ok(());
    }
    add_server_abort_signal(rt, server, options)?;
    let fd = field(rt, options, &FD)?;
    if is_number(fd) && number_of(fd) >= 0.0 {
        invoke(rt, server, &LISTEN2, &[Value::NONE, Value::NONE, Value::NONE, backlog_from_args, fd])?;
        return Ok(());
    }
    let port_key = PORT.get(rt)?;
    let has_port = crate::js_runtime::ops_helpers::has_property(rt, options, port_key)?;
    let port = field(rt, options, &PORT)?;
    if args.is_empty() || args.first().is_some_and(|&first| is_callable(rt, first)) || (port.is_undefined() && has_port) || port.is_none() {
        assign(rt, options, &PORT, int_value(0))?;
    }
    let port = field(rt, options, &PORT)?;
    if is_number(port) || port.is_str() {
        let port = validate_port(rt, port, "options.port")?;
        let backlog = field(rt, options, &BACKLOG)?;
        let backlog = if js_truthy(backlog) { backlog } else { backlog_from_args };
        let host = field(rt, options, &HOST_OPTION)?;
        if js_truthy(host) {
            return lookup_and_listen(rt, server, port, host, backlog, flags);
        }
        invoke(rt, server, &LISTEN2, &[Value::NONE, int_value(i64::from(port)), int_value(4), backlog, Value::UNDEFINED, flags])?;
        return Ok(());
    }
    let path = field(rt, options, &PATH)?;
    if js_truthy(path) && is_pipe_name(rt, path)? {
        static READABLE_ALL: Key = Key::name("readableAll");
        static WRITABLE_ALL: Key = Key::name("writableAll");
        let readable_all = field(rt, options, &READABLE_ALL)? == Value::TRUE;
        let writable_all = field(rt, options, &WRITABLE_ALL)? == Value::TRUE;
        let name = Gc::<Str>::exact(path).map(rust_text).unwrap_or_default();
        if name.starts_with('\0') && (readable_all || writable_all) {
            return Err(throw_invalid_value(rt, "options", options, Some("can not set readableAll or writableAllt to true when path is abstract unix socket")));
        }
        assign(rt, server, &PIPE_NAME, path)?;
        let backlog = field(rt, options, &BACKLOG)?;
        let backlog = if js_truthy(backlog) { backlog } else { backlog_from_args };
        invoke(rt, server, &LISTEN2, &[path, minus_one, minus_one, backlog, Value::UNDEFINED, Value::UNDEFINED])?;
        let hv = field(rt, server, &HANDLE_PRIVATE)?;
        if !js_truthy(hv) || !(readable_all || writable_all) {
            return Ok(());
        }
        if let Err(errno) = chmod_pipe(&name, readable_all, writable_all) {
            if let Some(handle) = handle_of(rt, &hv) {
                close_stream(rt, handle)?;
            }
            assign(rt, server, &HANDLE_PRIVATE, Value::NONE)?;
            let error = errno_exception(rt, errno, "uv_pipe_chmod")?;
            return Err(throw(rt, error));
        }
        return Ok(());
    }
    let path_key = PATH.get(rt)?;
    let has_path = crate::js_runtime::ops_helpers::has_property(rt, options, path_key)?;
    if !has_port && !has_path {
        return Err(throw_invalid_value(rt, "options", options, Some("must have the property \"port\" or \"path\"")));
    }
    Err(throw_invalid_value(rt, "options", options, None))
}

/// libuv's `uv_pipe_chmod`: opens the socket file at `path` to everyone for reading and/or
/// writing; the errno on failure.
#[cfg(unix)]
fn chmod_pipe(path: &str, readable: bool, writable: bool) -> Result<(), c_int> {
    let mut mode: libc::mode_t = 0;
    if readable {
        mode |= libc::S_IRUSR | libc::S_IRGRP | libc::S_IROTH;
    }
    if writable {
        mode |= libc::S_IWUSR | libc::S_IWGRP | libc::S_IWOTH;
    }
    let path = std::ffi::CString::new(path).map_err(|_| libc::EINVAL)?;
    // SAFETY: an all-zero `stat` is valid; stat fills it.
    let mut info: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: a live C string and `stat` buffer.
    if unsafe { libc::stat(path.as_ptr(), &raw mut info) } < 0 {
        return Err(net_errno());
    }
    // SAFETY: a live C string.
    if unsafe { libc::chmod(path.as_ptr(), info.st_mode | mode) } < 0 {
        return Err(net_errno());
    }
    Ok(())
}

/// libuv's `uv_pipe_chmod` on Windows: a named pipe's permissions are not a file mode, so
/// libuv reports `UV_ENOTSUP`, as here.
#[cfg(windows)]
fn chmod_pipe(_path: &str, _readable: bool, _writable: bool) -> Result<(), c_int> {
    Err(libc::ENOTSUP)
}

/// The errno of the last failed system call.
#[cfg(unix)]
fn net_errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// Node's `addServerAbortSignalOption`: an aborted signal closes the server.
fn add_server_abort_signal(rt: &mut Rt, server: Value, options: Value) -> PyResult<()> {
    let signal = field(rt, options, &SIGNAL)?;
    if signal.is_undefined() {
        return Ok(());
    }
    validate_named(rt, "validateAbortSignal", signal, "options.signal", &[])?;
    let on_aborted = bound(rt, &CLOSE_SERVER, server)?;
    if js_truthy(field(rt, signal, &ABORTED_FLAG)?) {
        return next_tick(rt, on_aborted, &[]);
    }
    let add = export_of(vm_of(rt), "node:events", "addAbortListener")?;
    let disposable = call_this(rt, add, Value::UNDEFINED, &[signal, on_aborted])?;
    let dispose = symbols::well_known(rt, "dispose");
    let dispose = get(rt, disposable, dispose)?;
    once(rt, server, &EV_CLOSE, dispose)
}

/// `() => server.close()`.
static CLOSE_SERVER: MethodDef = closure("onAborted", close_server);

fn close_server(rt: &mut Rt, server: Value, _: &[Value]) -> PyResult<Value> {
    invoke(rt, server, &CLOSE, &[])
}

/// Node's `lookupAndListen`: resolves `host`, then listens on its first usable address.
fn lookup_and_listen(rt: &mut Rt, server: Value, port: i32, host: Value, backlog: Value, flags: Value) -> PyResult<()> {
    let id = field(rt, server, &LISTENING_ID)?;
    if host.is_str() && crate::js_runtime::library::loaded(vm_of(rt), "node:dns")?.is_none() {
        let literal = family_of_value(rt, host)?;
        if literal != 0 {
            return tick(
                rt,
                &LISTEN_LITERAL,
                &[server, host, int_value(i64::from(port)), int_value(i64::from(literal)), backlog, flags, id],
            );
        }
        if let Some(host_str) = Gc::<Str>::exact(host)
            && let Ok(host_cstr) = std::ffi::CString::new(rust_text(host_str))
        {
            let captured = env(rt, &[server, host, int_value(i64::from(port)), backlog, flags, id])?;
            let callback = bound(rt, &DIRECT_LISTEN_LOOKED_UP, captured)?;
            if let Some(immediate) = net_native::lookup_direct(vm_of(rt), host_cstr, 0, 0, callback)? {
                abi::rooted(rt, 2, |rt, roots| {
                    roots.set(0, callback);
                    let wrapped = wrap_lookup(rt, immediate)?;
                    roots.set(1, wrapped);
                    crate::js_runtime::host::new_immediate(vm_of(rt), roots[0], &[roots[1]])?;
                    Ok(())
                })?;
            }
            return Ok(());
        }
    }
    let options = new_object(rt)?;
    assign(rt, options, &ALL, Value::TRUE)?;
    let captured = env(rt, &[server, int_value(i64::from(port)), backlog, flags, id])?;
    let callback = bound(rt, &LISTEN_LOOKED_UP, captured)?;
    let lookup = export_of(vm_of(rt), "node:dns", "lookup")?;
    call_this(rt, lookup, Value::UNDEFINED, &[host, options, callback]).map(drop)
}

/// `nextTick` callback for `lookup_and_listen` on a literal IP address.
static LISTEN_LITERAL: MethodDef = closure("lookupAndListen", listen_literal);

fn listen_literal(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [server, address, port, family, backlog, flags, id] =
        [0, 1, 2, 3, 4, 5, 6].map(|index| args.get(index).copied().unwrap_or(Value::UNDEFINED));
    if field(rt, server, &LISTENING_ID)? != id {
        return Ok(Value::UNDEFINED);
    }
    invoke(rt, server, &LISTEN2, &[address, port, family, backlog, Value::UNDEFINED, flags])
}

/// Direct `net_native::lookup_direct` callback for `lookup_and_listen`.
static DIRECT_LISTEN_LOOKED_UP: MethodDef = closure("lookupAndListen", direct_listen_looked_up);

fn direct_listen_looked_up(rt: &mut Rt, captured: Value, args: &[Value]) -> PyResult<Value> {
    let [server, host, port, backlog, flags, id] =
        [0, 1, 2, 3, 4, 5].map(|index| env_item(captured, index));
    if field(rt, server, &LISTENING_ID)? != id {
        return Ok(Value::UNDEFINED);
    }
    let wrapped = args.first().copied().unwrap_or(Value::UNDEFINED);
    let Some(result) = objects::native::get::<DirectLookup>(&wrapped).map(|d| d.result.clone()) else {
        return Ok(Value::UNDEFINED);
    };
    let addresses = match result {
        Err(status) => {
            let error = dns_error(rt, status, host)?;
            return emit(rt, server, &EV_ERROR, &[error]);
        }
        Ok(addresses) => addresses,
    };
    let chosen = addresses
        .iter()
        .find(|(ip, _)| !is_link_local(ip))
        .or_else(|| addresses.first());
    let (address, family) = match chosen {
        Some((ip, fam)) => (text(rt, ip)?, int_value(i64::from(if *fam != 0 { *fam } else { 4 }))),
        None => (Value::UNDEFINED, int_value(4)),
    };
    invoke(rt, server, &LISTEN2, &[address, port, family, backlog, Value::UNDEFINED, flags])
}

/// The `dns.lookup` callback of `lookupAndListen`.
static LISTEN_LOOKED_UP: MethodDef = closure("lookupAndListen", listen_looked_up);

fn listen_looked_up(rt: &mut Rt, captured: Value, args: &[Value]) -> PyResult<Value> {
    let [server, port, backlog, flags, id] = [0, 1, 2, 3, 4].map(|index| env_item(captured, index));
    if field(rt, server, &LISTENING_ID)? != id {
        return Ok(Value::UNDEFINED);
    }
    let error = args.first().copied().unwrap_or(Value::UNDEFINED);
    if js_truthy(error) {
        return emit(rt, server, &EV_ERROR, &[error]);
    }
    let addresses = args.get(1).copied().unwrap_or(Value::UNDEFINED);
    let mut chosen = item(rt, addresses, 0)?;
    for index in 0..length_of(rt, addresses)? {
        let address = item(rt, addresses, index)?;
        let ip = field(rt, address, &ADDRESS)?;
        let shown = to_text(rt, ip)?;
        if !is_link_local(&shown) {
            chosen = address;
            break;
        }
    }
    let family = field(rt, chosen, &FAMILY)?;
    let family = if js_truthy(family) { family } else { int_value(4) };
    let address = field(rt, chosen, &ADDRESS)?;
    invoke(rt, server, &LISTEN2, &[address, port, family, backlog, Value::UNDEFINED, flags])
}

/// Whether `ip` is an IPv6 link-local address (`fe80::/10`).
fn is_link_local(ip: &str) -> bool {
    is_ipv6(ip) && ip.split('%').next().and_then(|address| address.parse::<std::net::Ipv6Addr>().ok()).is_some_and(|address| address.segments()[0] & 0xffc0 == 0xfe80)
}

/// What [`create_server_handle`] made: a handle record, or the errno.
type Listened = Result<Value, c_int>;

/// Node's `createServerHandle`: a listening handle for `address:port`, the pipe `address`
/// (`port` and `address_type` -1), or the descriptor `fd`.
fn create_server_handle(rt: &mut Rt, owner: Value, address: Value, port: Value, address_type: i64, fd: Value, flags: i32, backlog: c_int) -> PyResult<Listened> {
    let event_loop = crate::js_runtime::host::io_loop(vm_of(rt))?;
    if is_number(fd) && number_of(fd) >= 0.0 {
        if let Some(bound) = net_native::take_bound(number_of(fd) as u64) {
            let net_native::Bound { sock, pipe, path } = bound;
            let hv = adopt_handle(rt, owner, sock, pipe)?;
            if let Some(handle) = handle_of(rt, &hv) {
                handle.listening.set(true);
                if let Some(path) = path {
                    let path = text(rt, &path)?;
                    handle.bound_path.set(rt, This::new(hv), path);
                }
            }
            return Ok(Ok(hv));
        }
        let Ok(count) = c_int::try_from(number_of(fd) as i64) else { return Ok(Err(libc::EINVAL)) };
        // Node's `createHandle` takes TCP and pipe descriptors only.
        let pipe = match guess_handle_type(count) {
            "PIPE" => true,
            "TCP" => false,
            _ => return Ok(Err(libc::EINVAL)),
        };
        let sock = match net_native::adopt_fd(event_loop, count, pipe) {
            Ok(sock) => sock,
            Err(errno) => return Ok(Err(-errno)),
        };
        let listening = net_native::listen(sock, backlog);
        if listening < 0 {
            net_native::close(sock, false);
            return Ok(Err(-listening));
        }
        let hv = adopt_handle(rt, owner, sock, pipe)?;
        if let Some(handle) = handle_of(rt, &hv) {
            handle.listening.set(true);
        }
        return Ok(Ok(hv));
    }
    if super::number_is(port, -1) && address_type == -1 {
        let path = to_text(rt, address)?;
        let sock = match net_native::pipe(event_loop) {
            Ok(sock) => sock,
            Err(errno) => return Ok(Err(-errno)),
        };
        let bound = net_native::bind_pipe(sock, &path);
        if bound < 0 {
            net_native::close(sock, false);
            return Ok(Err(-bound));
        }
        let listening = net_native::listen(sock, backlog);
        if listening < 0 {
            net_native::close(sock, false);
            return Ok(Err(-listening));
        }
        let hv = adopt_handle(rt, owner, sock, true)?;
        if let Some(handle) = handle_of(rt, &hv) {
            handle.listening.set(true);
            handle.bound_path.set(rt, This::new(hv), address);
        }
        return Ok(Ok(hv));
    }
    let port = u16::try_from(number_of(port) as i64).unwrap_or(0);
    let ipv6_only = flags & 1 != 0;
    let reuse_port = flags & 2 != 0;
    if !js_truthy(address) {
        for unspecified in ["::", "0.0.0.0"] {
            let sock = match net_native::tcp(event_loop) {
                Ok(sock) => sock,
                Err(errno) => return Ok(Err(-errno)),
            };
            let bound = net_native::bind_tcp(sock, unspecified, port, ipv6_only, reuse_port);
            let listening = if bound >= 0 { net_native::listen(sock, backlog) } else { bound };
            if bound >= 0 && listening >= 0 {
                let hv = adopt_handle(rt, owner, sock, false)?;
                if let Some(handle) = handle_of(rt, &hv) {
                    handle.listening.set(true);
                }
                return Ok(Ok(hv));
            }
            net_native::close(sock, false);
            if unspecified == "0.0.0.0" {
                return Ok(Err(if bound < 0 { -bound } else { -listening }));
            }
        }
    }
    let shown = to_text(rt, address)?;
    let sock = match net_native::tcp(event_loop) {
        Ok(sock) => sock,
        Err(errno) => return Ok(Err(-errno)),
    };
    let bound = net_native::bind_tcp(sock, &shown, port, ipv6_only, reuse_port);
    if bound < 0 {
        net_native::close(sock, false);
        return Ok(Err(-bound));
    }
    let listening = net_native::listen(sock, backlog);
    if listening < 0 {
        net_native::close(sock, false);
        return Ok(Err(-listening));
    }
    let hv = adopt_handle(rt, owner, sock, false)?;
    if let Some(handle) = handle_of(rt, &hv) {
        handle.listening.set(true);
    }
    Ok(Ok(hv))
}

/// Node's `setupListenHandle` (`server._listen2`).
#[expect(clippy::too_many_arguments, reason = "Node's signature")]
fn setup_listen_handle(rt: &mut Rt, server: Value, address: Value, port: Value, address_type: Value, backlog: Value, fd: Value, flags: Value) -> PyResult<()> {
    let backlog = {
        let n = if js_truthy(backlog) { js_to_number(rt, backlog)? } else { 0.0 };
        if n.is_finite() && n >= 1.0 { n.min(f64::from(i32::MAX)) as c_int } else { 511 }
    };
    let flags = if flags.is_int() { i32::try_from(flags.as_int()).unwrap_or(0) } else { 0 };
    let mut address = address;
    let mut address_type = if is_number(address_type) { number_of(address_type) as i64 } else { 0 };
    let existing = field(rt, server, &HANDLE_PRIVATE)?;
    let hv = if js_truthy(existing) {
        if let Some(handle) = handle_of(rt, &existing)
            && !handle.listening.get()
        {
            let sock = handle.socket();
            let started = if sock.is_null() { -libc::EBADF } else { net_native::listen(sock, backlog) };
            if started < 0 {
                close_stream(rt, handle)?;
                assign(rt, server, &HANDLE_PRIVATE, Value::NONE)?;
                let error = uv_exception_with_host_port(rt, -started, "listen", address, port)?;
                return tick(rt, &EMIT_ERROR_NT, &[server, error]);
            }
            handle.listening.set(true);
        }
        existing
    } else {
        let mut made = None;
        if !js_truthy(address) && !is_number(fd) {
            let unspecified = text(rt, "::")?;
            match create_server_handle(rt, server, unspecified, port, 6, fd, flags, backlog)? {
                Ok(hv) => {
                    address = unspecified;
                    address_type = 6;
                    made = Some(Ok(hv));
                }
                Err(_) => {
                    address = text(rt, "0.0.0.0")?;
                    address_type = 4;
                }
            }
        }
        let made = match made {
            Some(made) => made,
            None => create_server_handle(rt, server, address, port, address_type, fd, flags, backlog)?,
        };
        match made {
            Ok(hv) => {
                assign(rt, server, &HANDLE_PRIVATE, hv)?;
                hv
            }
            Err(errno) => {
                let error = uv_exception_with_host_port(rt, errno, "listen", address, port)?;
                return tick(rt, &EMIT_ERROR_NT, &[server, error]);
            }
        }
    };
    if let Some(handle) = handle_of(rt, &hv) {
        handle.owner.set(rt, This::new(hv), server);
        handle.listening.set(true);
    }
    let key = format!("{address_type}:{}:{}", to_text(rt, address)?, to_text(rt, port)?);
    let key = text(rt, &key)?;
    assign(rt, server, &CONNECTION_KEY, key)?;
    if js_truthy(field(rt, server, &UNREF_FIELD)?) {
        invoke(rt, server, &UNREF, &[])?;
    }
    tick(rt, &EMIT_LISTENING_NT, &[server])
}

/// Node's `emitErrorNT(self, err)`.
static EMIT_ERROR_NT: MethodDef = closure("emitErrorNT", emit_error_nt);

fn emit_error_nt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = args.first().copied().unwrap_or(Value::UNDEFINED);
    let error = args.get(1).copied().unwrap_or(Value::UNDEFINED);
    emit(rt, target, &EV_ERROR, &[error])
}

/// Node's `emitListeningNT(self)`: `'listening'` unless closed meanwhile.
static EMIT_LISTENING_NT: MethodDef = closure("emitListeningNT", emit_listening_nt);

fn emit_listening_nt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let server = args.first().copied().unwrap_or(Value::UNDEFINED);
    if js_truthy(field(rt, server, &HANDLE_PRIVATE)?) {
        return emit(rt, server, &EV_LISTENING, &[]);
    }
    Ok(Value::UNDEFINED)
}

/// Node's `onconnection`: a `Socket` for the accepted handle `hv`, or `'drop'` past
/// `maxConnections`.
fn on_connection(rt: &mut Rt, server: Value, hv: Value) -> PyResult<()> {
    let Some(handle) = handle_of(rt, &hv) else { return Ok(()) };
    let pipe = handle.pipe;
    let fd = handle.socket();
    if fd.is_null() {
        return Ok(());
    }
    let max = field(rt, server, &MAX_CONNECTIONS)?;
    if !is_nullish(max) {
        let connections = field(rt, server, &CONNECTIONS)?;
        if number_of(connections) >= js_to_number(rt, max)? {
            if pipe {
                emit(rt, server, &EV_DROP, &[])?;
            } else {
                let data = super::new_null_object(rt)?;
                for (peer, address_key, port_key, family_key) in [(false, "localAddress", "localPort", "localFamily"), (true, "remoteAddress", "remotePort", "remoteFamily")] {
                    let (address, port, family) = match net_native::endpoint(fd, peer) {
                        Ok((address, port, family)) => (text(rt, &address)?, int_value(i64::from(port)), text(rt, family_name(family))?),
                        Err(_) => (Value::UNDEFINED, Value::UNDEFINED, Value::UNDEFINED),
                    };
                    set_named(rt, data, address_key, address)?;
                    set_named(rt, data, port_key, port)?;
                    set_named(rt, data, family_key, family)?;
                }
                emit(rt, server, &EV_DROP, &[data])?;
            }
            close_stream(rt, handle)?;
            return Ok(());
        }
    }
    if !pipe && !is_nullish(field(rt, server, &BLOCK_LIST)?) {
        if let Ok((address, _, family)) = net_native::endpoint(fd, true) {
            let address = text(rt, &address)?;
            if family != 0 && blocked(rt, server, address, family)? {
                close_stream(rt, handle)?;
                return Ok(());
            }
        }
    }
    let options = new_object(rt)?;
    assign(rt, options, &HANDLE_OPTION, hv)?;
    let allow_half_open = field(rt, server, &ALLOW_HALF_OPEN)?;
    assign(rt, options, &ALLOW_HALF_OPEN, allow_half_open)?;
    let pause = field(rt, server, &PAUSE_ON_CONNECT)?;
    assign(rt, options, &PAUSE_ON_CREATE, pause)?;
    assign(rt, options, &READABLE_KEY, Value::TRUE)?;
    assign(rt, options, &WRITABLE_KEY, Value::TRUE)?;
    let high_water_mark = field(rt, server, &HIGH_WATER_MARK)?;
    assign(rt, options, &READABLE_HWM, high_water_mark)?;
    assign(rt, options, &WRITABLE_HWM, high_water_mark)?;
    let class = Socket::JS.install(vm_of(rt))?;
    let socket = construct(rt, class, &[options])?;
    if !pipe && js_truthy(field(rt, server, &NO_DELAY)?) {
        let method = field(rt, hv, &SET_NO_DELAY)?;
        if js_truthy(method) {
            assign(rt, socket, &K_NO_DELAY, Value::TRUE)?;
            call_this(rt, method, hv, &[Value::TRUE])?;
        }
    }
    if !pipe && js_truthy(field(rt, server, &KEEP_ALIVE)?) {
        let method = field(rt, hv, &SET_KEEP_ALIVE)?;
        if js_truthy(method) {
            let delay = field(rt, server, &KEEP_ALIVE_DELAY)?;
            assign(rt, socket, &K_KEEP_ALIVE, Value::TRUE)?;
            assign(rt, socket, &K_KEEP_ALIVE_DELAY, delay)?;
            call_this(rt, method, hv, &[Value::TRUE, delay])?;
        }
    }
    let connections = field(rt, server, &CONNECTIONS)?;
    let connections = add_number(rt, connections, 1)?;
    assign(rt, server, &CONNECTIONS, connections)?;
    assign(rt, socket, &SERVER, server)?;
    assign(rt, socket, &SERVER_PRIVATE, server)?;
    emit(rt, server, &EV_CONNECTION, &[socket]).map(drop)
}

// ---------------------------------------------------------------------------------------
// Module functions.
// ---------------------------------------------------------------------------------------

/// `net.createServer([options][, connectionListener])`.
#[native(js)]
fn create_server(rt: &mut Rt, options: Value, connection_listener: Value) -> PyResult<Value> {
    let class = Server::JS.install(vm_of(rt))?;
    construct(rt, class, &[options, connection_listener])
}

/// `net.connect(...)`/`net.createConnection(...)`: a new socket, connecting.
#[native(js)]
fn connect(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    static SET_TIMEOUT: Key = Key::name("setTimeout");
    let normalized = normalize_args(rt, args)?;
    let options = item(rt, normalized, 0)?;
    let class = Socket::JS.install(vm_of(rt))?;
    let socket = construct(rt, class, &[options])?;
    let timeout = field(rt, options, &TIMEOUT_OPTION)?;
    if js_truthy(timeout) {
        invoke(rt, socket, &SET_TIMEOUT, &[timeout])?;
    }
    invoke(rt, socket, &EV_CONNECT, &[normalized])
}

/// `net._normalizeArgs(args)`.
#[native(js = "_normalizeArgs")]
fn normalize_args_export(rt: &mut Rt, args: Value) -> PyResult<Value> {
    let count = length_of(rt, args)?;
    let mut items = Vec::with_capacity(count);
    for index in 0..count {
        items.push(item(rt, args, index)?);
    }
    normalize_args(rt, &items)
}

/// `net.getDefaultAutoSelectFamily()`.
#[native(js)]
fn get_default_auto_select_family(rt: &mut Rt) -> Value {
    state(rt, &AUTO_SELECT_DEFAULT)
}

/// `net.setDefaultAutoSelectFamily(value)`.
#[native(js)]
fn set_default_auto_select_family(rt: &mut Rt, value: Value) -> PyResult<()> {
    if !value.is_bool() {
        validate_named(rt, "validateBoolean", value, "value", &[])?;
    }
    set_state(rt, &AUTO_SELECT_DEFAULT, value);
    Ok(())
}

/// `net.getDefaultAutoSelectFamilyAttemptTimeout()`.
#[native(js)]
fn get_default_auto_select_family_attempt_timeout(rt: &mut Rt) -> Value {
    state(rt, &AUTO_SELECT_TIMEOUT_DEFAULT)
}

/// `net.setDefaultAutoSelectFamilyAttemptTimeout(value)`: at least 10 ms.
#[native(js)]
fn set_default_auto_select_family_attempt_timeout(rt: &mut Rt, value: Value) -> PyResult<()> {
    if !(value.is_int() && value.as_int() >= 1 && value.as_int() <= i64::from(i32::MAX)) {
        validate_named(rt, "validateInt32", value, "value", &[int_value(1)])?;
    }
    let value = if number_of(value) < 10.0 { int_value(10) } else { value };
    set_state(rt, &AUTO_SELECT_TIMEOUT_DEFAULT, value);
    Ok(())
}

/// `errnoException(errno, syscall[, original])`: `${syscall} ${code}` for a positive errno.
#[native(js)]
fn errno_exception_export(rt: &mut Rt, errno: i32, syscall: Gc<Str>, original: Value) -> PyResult<Value> {
    let error = errno_exception(rt, errno, &rust_text(syscall))?;
    if js_truthy(original) {
        static MESSAGE: Key = Key::name("message");
        let (message, original) = (field(rt, error, &MESSAGE)?, to_text(rt, original)?);
        let message = format!("{} {original}", to_text(rt, message)?);
        let message = text(rt, &message)?;
        assign(rt, error, &MESSAGE, message)?;
    }
    Ok(error)
}

/// `exceptionWithHostPort(errno, syscall, address, port)` for a positive errno.
#[native(js)]
fn exception_with_host_port_export(rt: &mut Rt, errno: i32, syscall: Gc<Str>, address: Value, port: Value) -> PyResult<Value> {
    exception_with_host_port(rt, errno, &rust_text(syscall), address, port, None)
}

/// The functions of `internal:node/net`.
static FUNCTIONS: [MethodDef; 12] = [
    create_server::JS,
    connect::JS,
    normalize_args_export::JS,
    is_ip::JS,
    is_ipv4_export::JS,
    is_ipv6_export::JS,
    get_default_auto_select_family::JS,
    set_default_auto_select_family::JS,
    get_default_auto_select_family_attempt_timeout::JS,
    set_default_auto_select_family_attempt_timeout::JS,
    errno_exception_export::JS,
    exception_with_host_port_export::JS,
];

/// Exports `Socket`, `Server` and the module functions to `internal:node/net`.
///
/// # Errors
/// Errors raised while the classes are built or `node:stream`, `node:buffer` load.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    static PROTOTYPE: Key = Key::name("prototype");
    let socket = Socket::JS.install(vm)?;
    let server = Server::JS.install(vm)?;
    let rt = &mut vm.rt;
    let base = duplex(vm_of(rt))?;
    set_state(rt, &DUPLEX, base);
    let base_prototype = field(rt, base, &PROTOTYPE)?;
    for (target, key) in [(&DUPLEX_WRITE, &WRITE_PUBLIC), (&DUPLEX_END, &END), (&DUPLEX_PUSH, &PUSH), (&DUPLEX_RESUME, &RESUME), (&DUPLEX_PAUSE, &PAUSE), (&DUPLEX_READ, &READ)] {
        let method = field(rt, base_prototype, key)?;
        set_state(rt, target, method);
    }
    let prototype = field(rt, socket, &PROTOTYPE)?;
    for (target, key) in [(&SOCKET_WRITE, &WRITE_PUBLIC), (&SOCKET_WRITE_ONE, &WRITE_METHOD), (&SOCKET_READ, &READ_METHOD), (&SOCKET_RESUME, &RESUME)] {
        let method = field(rt, prototype, key)?;
        set_state(rt, target, method);
    }
    let buffer = export_of(vm_of(rt), "node:buffer", "Buffer")?;
    set_state(rt, &BUFFER, buffer);
    set_state(rt, &AUTO_SELECT_DEFAULT, Value::TRUE);
    set_state(rt, &AUTO_SELECT_TIMEOUT_DEFAULT, int_value(500));
    super::export(rt, module, "Socket", socket)?;
    super::export(rt, module, "Stream", socket)?;
    super::export(rt, module, "Server", server)?;
    super::export_functions(rt, module, &FUNCTIONS)?;
    let key = crate::js_runtime::name(rt, "connect")?;
    let connect = get(rt, module, key)?;
    super::export(rt, module, "createConnection", connect)
}

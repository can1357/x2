//! `node:http`, ported from Node v26's `lib/_http_common.js`, `_http_incoming.js`,
//! `_http_outgoing.js`, `_http_server.js`, `_http_client.js`, `_http_agent.js` and
//! `internal/http.js` (ADR 0200).
//!
//! Node's classes are open classes ([`IncomingMessage`], [`OutgoingMessage`],
//! [`ServerResponse`], [`ClientRequest`], [`Agent`], [`Server`]) with Node's own properties.
//! The `HTTPParser` is a sealed record ([`parser::HttpParser`]): x2's head parser and body
//! framing in place of llhttp, calling Node's parser callbacks (`parserOnHeadersComplete`,
//! `parserOnBody`, `parserOnMessageComplete`, the server's and the client's `onIncoming`)
//! as Rust functions. Node binds per-connection closures (`socketOnData.bind(...)`, the
//! agent's per-socket listeners); here they are [`Bound`] records, callable values that
//! carry what the closure captured.
//!
//! Cold paths stay in TS (`internal:http`): Node's coded errors, URL options, abort signals
//! and the `UpgradeStream` of an upgrade whose request body is still arriving.

mod agent;
mod client;
mod incoming;
mod outgoing;
mod parse;
mod parser;
mod server;

use core::cell::Cell;
use std::sync::LazyLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use abi::Value;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, Name, NativeFn, PyResult, Raised, Rt, call, mro};

pub(crate) use agent::Agent;
pub(crate) use client::ClientRequest;
pub(crate) use incoming::IncomingMessage;
pub(crate) use outgoing::OutgoingMessage;
pub(crate) use server::{Server, ServerResponse};

use super::{Key, call_method, get, is_nullish, set};
use crate::binding::{Slot, This, native};
use crate::js_runtime::{arg, call_this, int_value, js_to_string, new_str, state_rt, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

static EMIT: Key = Key::name("emit");
static ON: Key = Key::name("on");
static ONCE: Key = Key::name("once");
static REMOVE_LISTENER: Key = Key::name("removeListener");
static LISTENER_COUNT: Key = Key::name("listenerCount");
static PUSH: Key = Key::name("push");
static LENGTH: Key = Key::name("length");
static SOCKET: Key = Key::name("socket");
static SERVER: Key = Key::name("server");
static PARSER: Key = Key::name("parser");
static HTTP_MESSAGE: Key = Key::name("_httpMessage");
static PAUSED: Key = Key::name("_paused");
static READABLE: Key = Key::name("readable");
static WRITABLE: Key = Key::name("writable");
static DESTROYED: Key = Key::name("destroyed");
static DESTROY: Key = Key::name("destroy");
static RESUME: Key = Key::name("resume");
static PAUSE: Key = Key::name("pause");
static END: Key = Key::name("end");
static WRITE: Key = Key::name("write");
static CORK: Key = Key::name("cork");
static UNCORK: Key = Key::name("uncork");
static SET_TIMEOUT: Key = Key::name("setTimeout");
static FINISHED: Key = Key::name("finished");
static COMPLETE: Key = Key::name("complete");
static METHOD: Key = Key::name("method");
static UPGRADE: Key = Key::name("upgrade");
static HEADERS: Key = Key::name("headers");
static TIMEOUT: Key = Key::name("timeout");
static CLOSE: Key = Key::name("close");
static ERROR: Key = Key::name("error");
static DATA: Key = Key::name("data");
static DRAIN: Key = Key::name("drain");
static FINISH: Key = Key::name("finish");
static READABLE_STATE: Key = Key::name("_readableState");
static WRITABLE_STATE: Key = Key::name("_writableState");
static HAD_ERROR: Key = Key::name("_hadError");
static CLOSED: Key = Key::name("_closed");
static NEED_DRAIN: Key = Key::symbol("kNeedDrain");
/// Where a request's `'http'` performance entry waits for its response.
static CLIENT_STATISTICS: Key = Key::symbol("ClientRequestStatistics");
/// Where a server response's `'http'` performance entry waits for its end.
static SERVER_STATISTICS: Key = Key::symbol("ServerResponseStatistics");
static OUT_HEADERS: Key = Key::symbol("kOutHeaders");
static SKIP_PENDING_DATA: Key = Key::symbol("SkipPendingData");
static INCOMING_MESSAGE_KEY: Key = Key::symbol("IncomingMessage");
static SERVER_RESPONSE_KEY: Key = Key::symbol("ServerResponse");
static UNIQUE_HEADERS: Key = Key::symbol("kUniqueHeaders");
static CAPTURE_REJECTION: Key = Key::registered("nodejs.rejection");

/// The status texts of `http.STATUS_CODES`, in Node's order.
const STATUS_CODES: &[(u16, &str)] = &[
    (100, "Continue"), (101, "Switching Protocols"), (102, "Processing"), (103, "Early Hints"),
    (200, "OK"), (201, "Created"), (202, "Accepted"), (203, "Non-Authoritative Information"),
    (204, "No Content"), (205, "Reset Content"), (206, "Partial Content"), (207, "Multi-Status"),
    (208, "Already Reported"), (226, "IM Used"), (300, "Multiple Choices"), (301, "Moved Permanently"),
    (302, "Found"), (303, "See Other"), (304, "Not Modified"), (305, "Use Proxy"),
    (307, "Temporary Redirect"), (308, "Permanent Redirect"), (400, "Bad Request"),
    (401, "Unauthorized"), (402, "Payment Required"), (403, "Forbidden"), (404, "Not Found"),
    (405, "Method Not Allowed"), (406, "Not Acceptable"), (407, "Proxy Authentication Required"),
    (408, "Request Timeout"), (409, "Conflict"), (410, "Gone"), (411, "Length Required"),
    (412, "Precondition Failed"), (413, "Payload Too Large"), (414, "URI Too Long"),
    (415, "Unsupported Media Type"), (416, "Range Not Satisfiable"), (417, "Expectation Failed"),
    (418, "I'm a Teapot"), (421, "Misdirected Request"), (422, "Unprocessable Entity"),
    (423, "Locked"), (424, "Failed Dependency"), (425, "Too Early"), (426, "Upgrade Required"),
    (428, "Precondition Required"), (429, "Too Many Requests"),
    (431, "Request Header Fields Too Large"), (451, "Unavailable For Legal Reasons"),
    (500, "Internal Server Error"), (501, "Not Implemented"), (502, "Bad Gateway"),
    (503, "Service Unavailable"), (504, "Gateway Timeout"), (505, "HTTP Version Not Supported"),
    (506, "Variant Also Negotiates"), (507, "Insufficient Storage"), (508, "Loop Detected"),
    (509, "Bandwidth Limit Exceeded"), (510, "Not Extended"), (511, "Network Authentication Required"),
];

/// The default `maxHeaderSize` (Node's `--max-http-header-size`).
const MAX_HEADER_SIZE: usize = 16384;

/// `http.STATUS_CODES` as this interpreter exported it, which `writeHead` reads.
static STATUS_TABLE: StateKey = StateKey::new("js.node.http.STATUS_CODES");
/// The cached `Date` header value and the second it was made for.
static DATE_VALUE: StateKey = StateKey::new("js.node.http.date");
static DATE_SECOND: StateKey = StateKey::new("js.node.http.dateSecond");

/// Node's `STATUS_CODES[code]`, from the exported table (which users may edit).
fn status_text(rt: &mut Rt, code: i64) -> PyResult<Value> {
    let table = state_rt(rt, &STATUS_TABLE);
    if table.is_unbound() {
        return Ok(Value::UNDEFINED);
    }
    get(rt, table, int_value(code))
}

/// `internal:http`'s `httpError(code, ...args)`: Node's coded error for an HTTP failure.
///
/// # Errors
/// Loading `internal:http`; what the factory throws.
fn http_error(rt: &mut Rt, code: &'static str, args: &[Value]) -> PyResult<Value> {
    let mut all = [Value::UNDEFINED; 5];
    all[0] = new_str(rt, code)?;
    all[1..=args.len()].copy_from_slice(args);
    crate::js_runtime::node::call_export(rt, "internal:http", "httpError", &all[..=args.len()])
}

/// Throws [`http_error`]'s error.
#[cold]
fn throw_http(rt: &mut Rt, code: &'static str, args: &[Value]) -> Raised {
    match http_error(rt, code, args) {
        Ok(error) => super::throw(rt, error),
        Err(raised) => raised,
    }
}

/// Calls the cold helper `name` of `internal:http`.
///
/// # Errors
/// Loading `internal:http`; what the helper throws.
fn helper(rt: &mut Rt, name: &'static str, args: &[Value]) -> PyResult<Value> {
    crate::js_runtime::node::call_export(rt, "internal:http", name, args)
}

/// Whether a `PerformanceObserver` watches `'http'` entries: `node:perf_hooks`'
/// `hasObserver`, once something loaded the module (no observer exists before).
fn http_observed(rt: &mut Rt) -> PyResult<bool> {
    if crate::js_runtime::library::loaded(vm_of(rt), "node:perf_hooks")?.is_none() {
        return Ok(false);
    }
    let http = crate::js_runtime::name(rt, "http")?;
    let observed = crate::js_runtime::node::call_export(rt, "node:perf_hooks", "hasObserver", &[http])?;
    Ok(crate::js_runtime::js_truthy(observed))
}

/// Node's `startPerf(target, key, context)` with the context the `internal:http` helper
/// `maker` builds from `args`, when an observer watches `'http'` entries.
fn start_perf(rt: &mut Rt, target: Value, key: &'static Key, maker: &'static str, args: &[Value]) -> PyResult<()> {
    if !http_observed(rt)? {
        return Ok(());
    }
    let context = helper(rt, maker, args)?;
    let key = key.get(rt)?;
    crate::js_runtime::node::call_export(rt, "node:perf_hooks", "startPerf", &[target, key, context]).map(drop)
}

/// Node's `stopPerf(target, key, { detail: { res } })` for an entry `start_perf` began, with
/// the `res` detail the `internal:http` helper `maker` builds from `args`.
fn stop_perf(rt: &mut Rt, target: Value, key: &'static Key, maker: &'static str, args: &[Value]) -> PyResult<()> {
    if !truthy(rt, target, key)? || !http_observed(rt)? {
        return Ok(());
    }
    let context = helper(rt, maker, args)?;
    let key = key.get(rt)?;
    crate::js_runtime::node::call_export(rt, "node:perf_hooks", "stopPerf", &[target, key, context]).map(drop)
}

/// `target.emit(event, ...args)`; whether it had listeners.
///
/// # Errors
/// What the listeners throw.
fn emit(rt: &mut Rt, target: Value, event: &'static Key, args: &[Value]) -> PyResult<bool> {
    let mut all = [Value::UNDEFINED; 5];
    all[0] = event.get(rt)?;
    all[1..=args.len()].copy_from_slice(args);
    let key = EMIT.get(rt)?;
    call_method(rt, target, key, &all[..=args.len()]).map(crate::js_runtime::js_truthy)
}

/// `target.listenerCount(event)`.
///
/// # Errors
/// What the lookup throws.
fn listener_count(rt: &mut Rt, target: Value, event: &'static Key) -> PyResult<f64> {
    let event = event.get(rt)?;
    let key = LISTENER_COUNT.get(rt)?;
    let count = call_method(rt, target, key, &[event])?;
    crate::js_runtime::js_to_number(rt, count)
}

/// `target[method](event, listener)` for `on`, `once` and `removeListener`.
///
/// # Errors
/// What the method throws.
fn listen(rt: &mut Rt, target: Value, method: &'static Key, event: &'static Key, listener: Value) -> PyResult<()> {
    let event = event.get(rt)?;
    let key = method.get(rt)?;
    call_method(rt, target, key, &[event, listener]).map(drop)
}

/// `obj[key]` for a key made once per interpreter.
///
/// # Errors
/// What the read throws.
#[inline]
fn prop(rt: &mut Rt, obj: Value, key: &'static Key) -> PyResult<Value> {
    let key = key.get(rt)?;
    get(rt, obj, key)
}

/// `obj[key] = value` for a key made once per interpreter.
///
/// # Errors
/// What the assignment throws.
#[inline]
fn put(rt: &mut Rt, obj: Value, key: &'static Key, value: Value) -> PyResult<()> {
    let key = key.get(rt)?;
    set(rt, obj, key, value)
}

/// `!!obj[key]`.
///
/// # Errors
/// What the read throws.
#[inline]
fn truthy(rt: &mut Rt, obj: Value, key: &'static Key) -> PyResult<bool> {
    prop(rt, obj, key).map(crate::js_runtime::js_truthy)
}

/// `obj[key](...args)`.
///
/// # Errors
/// What the method throws.
#[inline]
fn invoke(rt: &mut Rt, obj: Value, key: &'static Key, args: &[Value]) -> PyResult<Value> {
    let key = key.get(rt)?;
    call_method(rt, obj, key, args)
}

/// A JS boolean.
#[inline]
const fn boolean(value: bool) -> Value {
    if value { Value::TRUE } else { Value::FALSE }
}

/// A small non-negative number.
#[inline]
fn small(n: usize) -> Value {
    int_value(i64::try_from(n).unwrap_or(i64::MAX))
}

/// `ToNumber(value)`.
///
/// # Errors
/// What converting throws.
fn number_of(rt: &mut Rt, value: Value) -> PyResult<f64> {
    if value.is_int() {
        return Ok(value.as_int() as f64);
    }
    if value.is_float() {
        return Ok(value.as_f64());
    }
    crate::js_runtime::js_to_number(rt, value)
}

/// `ToString(value)` as a string.
///
/// # Errors
/// What converting throws.
fn text_of(rt: &mut Rt, value: Value) -> PyResult<Gc<Str>> {
    let text = js_to_string(rt, value)?;
    Ok(Gc::<Str>::exact(text).expect("ToString makes a string"))
}

/// Appends `text`'s code units as Latin-1 bytes, as a `latin1` socket write sends them.
fn push_latin1(out: &mut Vec<u8>, text: Gc<Str>) {
    if let Some(bytes) = string::narrow_units(&text) {
        out.extend_from_slice(bytes);
    } else {
        out.extend(string::code_points(text).map(|point| point as u8));
    }
}

/// Appends `ToString(value)` as Latin-1 bytes.
///
/// # Errors
/// What converting throws.
fn push_value(rt: &mut Rt, out: &mut Vec<u8>, value: Value) -> PyResult<()> {
    let text = text_of(rt, value)?;
    push_latin1(out, text);
    Ok(())
}

/// `a + b` for strings.
///
/// # Errors
/// What converting the operands throws.
fn concat(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    let a = text_of(rt, a)?;
    let b = text_of(rt, b)?;
    string::concat(rt, a, b)
}

/// The JS array `value`, when it is one.
fn array(rt: &Rt, value: Value) -> Option<Gc<List>> {
    crate::js_runtime::js_array(rt, value)
}

/// `values[index]` of an array-like.
///
/// # Errors
/// What the read throws.
fn item(rt: &mut Rt, values: Value, index: usize) -> PyResult<Value> {
    if let Some(items) = array(rt, values) {
        return Ok(list::item_at(items, index).unwrap_or(Value::UNDEFINED));
    }
    get(rt, values, small(index))
}

/// `values.push(value)` on an array.
///
/// # Errors
/// What `push` throws.
fn push(rt: &mut Rt, values: Value, value: Value) -> PyResult<()> {
    if let Some(items) = array(rt, values)
        && !list::is_js_locked(items)
    {
        return list::append(rt, items, value);
    }
    invoke(rt, values, &PUSH, &[value]).map(drop)
}

/// `values.shift()` of an array.
///
/// # Errors
/// What `shift` throws.
fn shift(rt: &mut Rt, values: Value) -> PyResult<Value> {
    if let Some(items) = array(rt, values)
        && !list::is_js_locked(items)
    {
        return Ok(list::pop_front(rt, items).unwrap_or(Value::UNDEFINED));
    }
    static SHIFT: Key = Key::name("shift");
    invoke(rt, values, &SHIFT, &[])
}

/// The length of an array.
///
/// # Errors
/// What reading `length` throws.
fn len(rt: &mut Rt, values: Value) -> PyResult<usize> {
    if let Some(items) = array(rt, values) {
        return Ok(list::len(items));
    }
    super::length(rt, values).map(|n| n as usize)
}

/// Removes the first `value` in an array (`splice(indexOf(value), 1)`); whether it was there.
///
/// # Errors
/// What the array operations throw.
fn remove_item(rt: &mut Rt, values: Value, value: Value) -> PyResult<bool> {
    let count = len(rt, values)?;
    for index in 0..count {
        if item(rt, values, index)? == value {
            if let Some(items) = array(rt, values) {
                list::delitem(rt, items, small(index))?;
            } else {
                static SPLICE: Key = Key::name("splice");
                invoke(rt, values, &SPLICE, &[small(index), small(1)])?;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// `{ ...target, ...source }` into `target`, a plain or null-prototype object.
///
/// # Errors
/// What reading `source`'s properties throws.
fn spread(rt: &mut Rt, target: Value, source: Value) -> PyResult<()> {
    if is_nullish(source) || !source.is_heap() || source.is_str() {
        return Ok(());
    }
    let storage = crate::js_runtime::exact_js_dict(rt, target).expect("a plain object");
    crate::js_runtime::spread_object(rt, storage, source)
}

/// An empty JS array.
///
/// # Errors
/// Allocation failures.
fn new_array(rt: &mut Rt) -> PyResult<Value> {
    list::from_slice(rt, &[])
}

/// `super(...args)` of an open class whose base is `base`: the base's initializer on `this`.
///
/// # Errors
/// What the initializer throws.
fn super_init(rt: &mut Rt, base: Value, this: Value, args: &[Value]) -> PyResult<()> {
    let Some(ty) = Gc::<objects::typeobj::Type>::downcast(base) else {
        return Ok(());
    };
    if let Some(init) = mro::lookup_name(rt, ty, Name::Init) {
        call::call_with_self(rt, init, this, args, Value::NONE)?;
    }
    Ok(())
}

/// The base class an open class extends, read from its type.
fn base_of(rt: &mut Rt, class: Value) -> PyResult<Value> {
    let ty = Gc::<objects::typeobj::Type>::downcast(class).expect("an open class is a type");
    let key = rt.name(Name::Bases);
    let bases = objects::attribute::getattr(rt, ty.value(rt), key)?;
    let bases = Gc::<objects::tuple::Tuple>::exact(bases).expect("__bases__ is a tuple");
    Ok(objects::tuple::item_at(bases, 0).unwrap_or(Value::UNDEFINED))
}

/// Milliseconds on a monotonic clock (Node's `uv_hrtime` / 1e6 in the connections list).
fn now_ms() -> f64 {
    static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
    EPOCH.elapsed().as_secs_f64() * 1000.0 + 1.0
}

/// Node's `utcDate()`: the `Date` header value, made once per second.
///
/// # Errors
/// Allocation failures.
fn utc_date(rt: &mut Rt) -> PyResult<Value> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let second = int_value(i64::try_from(seconds).unwrap_or(0));
    let cached = state_rt(rt, &DATE_VALUE);
    if !cached.is_unbound() && state_rt(rt, &DATE_SECOND) == second {
        return Ok(cached);
    }
    let text = http_date(seconds);
    let value = new_str(rt, &text)?;
    vm_of(rt).set_state(&DATE_VALUE, value);
    vm_of(rt).set_state(&DATE_SECOND, second);
    Ok(value)
}

/// `new Date(seconds * 1000).toUTCString()`.
fn http_date(seconds: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let days = seconds / 86_400;
    let rest = seconds % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = i64::try_from(days).unwrap_or(0) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{}, {day:02} {} {year} {:02}:{:02}:{:02} GMT",
        DAYS[usize::try_from(days % 7).unwrap_or(0)],
        MONTHS[usize::try_from(month - 1).unwrap_or(0)],
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
    )
}

/// Whether `text` contains `word` as a whole word, ignoring ASCII case: Node's
/// `/(?:^|\W)word(?:$|\W)/i`.
fn has_word(text: &[u8], word: &[u8]) -> bool {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    text.windows(word.len()).enumerate().any(|(at, window)| {
        window.eq_ignore_ascii_case(word)
            && (at == 0 || !is_word(text[at - 1]))
            && text.get(at + word.len()).is_none_or(|&next| !is_word(next))
    })
}

/// [`has_word`] on `ToString(value)`.
///
/// # Errors
/// What converting throws.
fn value_has_word(rt: &mut Rt, value: Value, word: &[u8]) -> PyResult<bool> {
    let text = text_of(rt, value)?;
    let mut bytes = Vec::new();
    push_latin1(&mut bytes, text);
    Ok(has_word(&bytes, word))
}

/// `text.toLowerCase()`: the string itself when it has no ASCII capitals and is ASCII.
///
/// # Errors
/// Allocation failures; what `toLowerCase` throws for a non-string.
fn lower(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if let Some(text) = Gc::<Str>::exact(value)
        && string::is_ascii(text)
    {
        let bytes = string::narrow_units(&text).expect("ASCII is narrow");
        if !bytes.iter().any(u8::is_ascii_uppercase) {
            return Ok(value);
        }
        return string::from_ascii_fn(rt, bytes.len(), |out| {
            out.copy_from_slice(bytes);
            out.make_ascii_lowercase();
        });
    }
    static TO_LOWER: Key = Key::name("toLowerCase");
    let text = js_to_string(rt, value)?;
    invoke(rt, text, &TO_LOWER, &[])
}

/// Whether the string `value` equals `text` ignoring ASCII case.
fn eq_ignore_case(value: Value, text: &str) -> bool {
    Gc::<Str>::exact(value)
        .and_then(|value| string::narrow_units(&value).map(|bytes| bytes.eq_ignore_ascii_case(text.as_bytes())))
        .unwrap_or(false)
}

/// Node's `validateHeaderName(name, label)`.
///
/// # Errors
/// `ERR_INVALID_HTTP_TOKEN`.
fn check_header_name(rt: &mut Rt, name: Value, label: Value) -> PyResult<()> {
    if Gc::<Str>::exact(name).is_some_and(parse::is_http_token) {
        return Ok(());
    }
    let label = if crate::js_runtime::js_truthy(label) { label } else { new_str(rt, "Header name")? };
    Err(throw_http(rt, "ERR_INVALID_HTTP_TOKEN", &[label, name]))
}

/// Node's `validateHeaderValue(name, value)`.
///
/// # Errors
/// `ERR_HTTP_INVALID_HEADER_VALUE`, `ERR_INVALID_CHAR`.
fn check_header_value(rt: &mut Rt, name: Value, value: Value) -> PyResult<()> {
    if value.is_undefined() {
        return Err(throw_http(rt, "ERR_HTTP_INVALID_HEADER_VALUE", &[value, name]));
    }
    if invalid_header_char(rt, value)? {
        let what = new_str(rt, "header content")?;
        return Err(throw_http(rt, "ERR_INVALID_CHAR", &[what, name]));
    }
    Ok(())
}

/// Node's `checkInvalidHeaderChar(value)`: the regex tests `ToString(value)`.
///
/// # Errors
/// What converting throws.
fn invalid_header_char(rt: &mut Rt, value: Value) -> PyResult<bool> {
    let text = text_of(rt, value)?;
    Ok(parse::has_invalid_header_char(text))
}

/// Validates a header name as `http.validateHeaderName(name[, label])` does.
#[native(js = "validateHeaderName")]
fn validate_header_name(rt: &mut Rt, name: Value, label: Value) -> PyResult<()> {
    check_header_name(rt, name, label)
}

/// Validates a header value as `http.validateHeaderValue(name, value)` does.
#[native(js = "validateHeaderValue")]
fn validate_header_value(rt: &mut Rt, name: Value, value: Value) -> PyResult<()> {
    check_header_value(rt, name, value)
}

/// Node's `_checkIsHttpToken`.
#[native(js = "_checkIsHttpToken")]
fn check_is_http_token(value: Value) -> bool {
    Gc::<Str>::exact(value).is_some_and(parse::is_http_token)
}

/// Node's `_checkInvalidHeaderChar`.
#[native(js = "_checkInvalidHeaderChar")]
fn check_invalid_header_char(rt: &mut Rt, value: Value) -> PyResult<bool> {
    invalid_header_char(rt, value)
}

/// `http.setMaxIdleHTTPParsers(max)`: how many freed parsers the pool keeps.
#[native(js = "setMaxIdleHTTPParsers")]
fn set_max_idle_http_parsers(rt: &mut Rt, max: Value) -> PyResult<()> {
    if !(max.is_int() && max.as_int() >= 1) {
        let name = new_str(rt, "max")?;
        let one = int_value(1);
        super::validate(rt, "validateInteger", &[max, name, one])?;
    }
    parser::set_max_idle(rt, max)
}

/// `http.createServer(options, requestListener)`.
#[native(js = "createServer")]
fn create_server(rt: &mut Rt, options: Value, listener: Value) -> PyResult<Value> {
    let class = Server::JS.install(vm_of(rt))?;
    crate::js_runtime::construct(rt, class, &[options, listener])
}

/// `http.request(url[, options][, cb])`.
#[native(js = "request")]
fn request(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let class = ClientRequest::JS.install(vm_of(rt))?;
    crate::js_runtime::construct(rt, class, args)
}

/// `http.get(url[, options][, cb])`: a request already ended.
#[native(js = "get")]
fn get_request(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let class = ClientRequest::JS.install(vm_of(rt))?;
    let req = crate::js_runtime::construct(rt, class, args)?;
    invoke(rt, req, &END, &[])?;
    Ok(req)
}

/// Node's `httpServerPreClose(server)`, which `https.Server.prototype.close` calls.
#[native(js = "httpServerPreClose")]
fn http_server_pre_close(rt: &mut Rt, server: Value) -> PyResult<()> {
    server::pre_close(rt, server)
}

/// `parsers.max` of `_http_common`: how many freed parsers the pool keeps.
#[native(js = "maxIdleHTTPParsers")]
fn max_idle_http_parsers(rt: &mut Rt) -> Value {
    parser::max_idle(rt)
}

/// The natives `internal:node/http` exports by name.
static FUNCTIONS: [MethodDef; 10] = [
    validate_header_name::JS,
    validate_header_value::JS,
    check_is_http_token::JS,
    check_invalid_header_char::JS,
    set_max_idle_http_parsers::JS,
    create_server::JS,
    request::JS,
    get_request::JS,
    http_server_pre_close::JS,
    max_idle_http_parsers::JS,
];

/// A native function that takes its receiver (`this`) first: a listener Node defines as a
/// plain function using `this`, made once per interpreter so `removeListener` finds it.
pub(super) struct Receiver {
    def: MethodDef,
    state: StateKey,
}

impl Receiver {
    /// `name`, whose body takes `this` as `args[0]`.
    const fn new(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> Self {
        Self {
            def: MethodDef::method(name, NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f }).with_js_receiver(),
            state: StateKey::new(name),
        }
    }

    /// This interpreter's function.
    ///
    /// # Errors
    /// Allocation failures the first time.
    pub(super) fn get(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let value = state_rt(rt, &self.state);
        if !value.is_unbound() {
            return Ok(value);
        }
        let function = objects::descr::new_native_function(rt, &self.def, Value::NONE)?;
        vm_of(rt).set_state(&self.state, function);
        Ok(function)
    }
}

/// What a [`Bound`] does when called: the closure Node would have made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(super) enum Closure {
    /// `socketOnData(server, socket, parser, state, d)`: `a` the state, `b` the parser.
    ServerData,
    /// `socketOnEnd(server, socket, parser, state)`.
    ServerEnd,
    /// `socketOnClose(socket, state)`.
    ServerClose,
    /// `socketOnDrain(socket, state)`.
    ServerDrain,
    /// `updateOutgoingData(socket, state, delta)`, a response's `_onPendingData`.
    OutgoingData,
    /// `resOnFinish(req, res, socket, state, server)`: `a` the request, `b` the response,
    /// `c` the state.
    ResponseFinish,
    /// `checkConnections` bound to the server `a`.
    CheckConnections,
    /// The agent `a`'s `free` listener.
    AgentFree,
    /// `installListeners`' `onFree`: `a` the agent, `b` the socket, `c` the options.
    SocketFree,
    /// `installListeners`' `onClose`.
    SocketClose,
    /// `installListeners`' `onTimeout`.
    SocketTimeout,
    /// `installListeners`' `onRemove`.
    SocketRemove,
    /// `installListeners`' keylog forwarder.
    SocketKeylog,
    /// `createSocket`'s `oncreate`: `a` the agent, `b` the options, `c` the callback.
    AgentCreated,
    /// `addRequest`'s socket callback: `a` the agent, `b` the request.
    AddRequestSocket,
    /// `removeSocket`'s socket callback: `a` the request.
    RetrySocket,
    /// A `createConnection` callback of a request without an agent: `a` the request.
    RequestCreated,
    /// `onSocketNT`'s `finished` callback: `a` the request, `b` the socket, `c` the error.
    RequestDestroyed,
    /// `IncomingMessage._destroy`'s `finished` callback: `a` the message, `b` the error,
    /// `c` the destroy callback; the slot holds `finished`'s cleanup.
    IncomingDestroyed,
    /// `sock.setTimeout(msecs)`: `a` the socket (or undefined: the listener's argument),
    /// `b` the delay.
    SetTimeout,
    /// `setSocketTimeout`'s deferral to `connect`: `a` the socket, `b` the delay.
    ConnectTimeout,
    /// `_deferToConnect`'s `onSocket`: `a` the request, `b` the method name, `c` the args.
    DeferToConnect,
    /// `_deferToConnect`'s `callSocketMethod`.
    CallSocketMethod,
    /// `OutgoingMessage.setTimeout`'s `socketSetTimeoutOnConnect` with the delay `b`.
    SocketSetTimeout,
    /// `OutgoingMessage.uncork`'s chunk callbacks: `a` an array of callbacks.
    Callbacks,
    /// `onFinish.bind(undefined, msg)`: `a` the message.
    Finish,
    /// `listenSocketTimeout`'s `socket` listener: `a` the request.
    ListenTimeout,
}

/// A closure as a value: what it captured and which of Node's functions it is.
#[native(module = "http", name = "bound")]
pub(super) struct Bound {
    kind: u8,
    a: Value,
    b: Value,
    c: Value,
    slot: Slot,
    fired: Cell<bool>,
}

/// A callable record standing for a closure Node makes per connection, socket or request.
#[native(js)]
impl Bound {
    /// Runs the closure.
    #[native(js = "__call__")]
    fn call(&self, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        let kind = self.closure();
        let first = arg(args, 0);
        match kind {
            Closure::ServerData => server::on_data(rt, self.a, self.b, first),
            Closure::ServerEnd => server::on_end(rt, self.a, self.b),
            Closure::ServerClose => server::on_close(rt, self.a),
            Closure::ServerDrain => server::on_drain(rt, self.a),
            Closure::OutgoingData => server::update_outgoing_data(rt, self.a, first),
            Closure::ResponseFinish => server::res_on_finish(rt, self.a, self.b, self.c),
            Closure::CheckConnections => server::check_connections(rt, self.a),
            Closure::AgentFree => agent::on_free(rt, self.a, first, arg(args, 1)),
            Closure::SocketFree | Closure::SocketClose | Closure::SocketTimeout | Closure::SocketRemove | Closure::SocketKeylog => {
                agent::socket_listener(rt, kind, self.a, self.b, self.c, first)
            }
            Closure::AgentCreated => {
                if self.fired.replace(true) {
                    return Ok(Value::UNDEFINED);
                }
                agent::on_created(rt, self.a, self.b, self.c, first, arg(args, 1))
            }
            Closure::AddRequestSocket => agent::on_request_socket(rt, self.a, self.b, first, arg(args, 1)),
            Closure::RetrySocket => agent::on_retry_socket(rt, self.a, first, arg(args, 1)),
            Closure::RequestCreated => {
                if self.fired.replace(true) {
                    return Ok(Value::UNDEFINED);
                }
                client::on_created(rt, self.a, first, arg(args, 1))
            }
            Closure::RequestDestroyed => client::on_destroyed(rt, self.a, self.b, self.c, first),
            Closure::IncomingDestroyed => {
                let cleanup = self.slot.get();
                incoming::on_destroyed(rt, self.a, self.b, self.c, cleanup, first)
            }
            Closure::SetTimeout | Closure::SocketSetTimeout => {
                let socket = if self.a.is_undefined() { first } else { self.a };
                invoke(rt, socket, &SET_TIMEOUT, &[self.b]).map(drop)
            }
            Closure::ConnectTimeout => client::set_socket_timeout(rt, if self.a.is_undefined() { first } else { self.a }, self.b),
            Closure::DeferToConnect => client::defer_on_socket(rt, self.a, self.b, self.c),
            Closure::CallSocketMethod => client::call_socket_method(rt, self.a, self.b, self.c),
            Closure::Callbacks => {
                let count = len(rt, self.a)?;
                for index in 0..count {
                    let callback = item(rt, self.a, index)?;
                    call_this(rt, callback, Value::UNDEFINED, &[first])?;
                }
                Ok(())
            }
            Closure::Finish => outgoing::on_finish(rt, self.a),
            Closure::ListenTimeout => client::on_timeout_socket(rt, first),
        }
        .map(|_| Value::UNDEFINED)
    }
}

impl Bound {
    /// The closure kind this record runs.
    fn closure(&self) -> Closure {
        // SAFETY: `kind` is only ever written from a `Closure` in `bound`.
        unsafe { core::mem::transmute::<u8, Closure>(self.kind) }
    }

    /// Stores `value` in the record `this` (a [`Bound`]).
    fn set_slot(rt: &mut Rt, this: Value, value: Value) {
        if let Some(record) = objects::native::get::<Self>(&this) {
            record.slot.set(rt, This::new(this), value);
        }
    }
}

/// A [`Bound`] closure.
///
/// # Errors
/// Allocation failures.
fn bound(rt: &mut Rt, kind: Closure, a: Value, b: Value, c: Value) -> PyResult<Value> {
    let class = Bound::JS.install(vm_of(rt))?;
    let record = Bound { kind: kind as u8, a, b, c, slot: Slot::new(Value::UNDEFINED), fired: Cell::new(false) };
    crate::binding::class_alloc(rt, class, record)
}

/// `readStart(socket)` of `_http_incoming.js`.
///
/// # Errors
/// What `resume` throws.
fn read_start(rt: &mut Rt, socket: Value) -> PyResult<()> {
    if crate::js_runtime::js_truthy(socket) && !truthy(rt, socket, &PAUSED)? && truthy(rt, socket, &READABLE)? {
        invoke(rt, socket, &RESUME, &[])?;
    }
    Ok(())
}

/// `readStop(socket)` of `_http_incoming.js`.
///
/// # Errors
/// What `pause` throws.
fn read_stop(rt: &mut Rt, socket: Value) -> PyResult<()> {
    if crate::js_runtime::js_truthy(socket) {
        invoke(rt, socket, &PAUSE, &[])?;
    }
    Ok(())
}

/// Node's `ConnResetException(message)`.
///
/// # Errors
/// What the factory throws.
fn conn_reset(rt: &mut Rt, message: &str) -> PyResult<Value> {
    let message = new_str(rt, message)?;
    helper(rt, "connResetException", &[message])
}

/// Exports the HTTP classes and functions to `internal:node/http`.
///
/// # Errors
/// Errors raised while the classes are built.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for (name, class) in [
        ("IncomingMessage", IncomingMessage::JS.install(vm)?),
        ("OutgoingMessage", OutgoingMessage::JS.install(vm)?),
        ("ServerResponse", ServerResponse::JS.install(vm)?),
        ("ClientRequest", ClientRequest::JS.install(vm)?),
        ("Agent", Agent::JS.install(vm)?),
        ("Server", Server::JS.install(vm)?),
        ("HTTPParser", parser::install(vm)?),
        ("ConnectionsList", server::ConnectionsList::JS.install(vm)?),
    ] {
        super::export(&mut vm.rt, module, name, class)?;
    }
    let rt = &mut vm.rt;
    super::export_functions(rt, module, &FUNCTIONS)?;
    let table = super::new_object(rt)?;
    for &(code, text) in STATUS_CODES {
        let text = new_str(rt, text)?;
        set(rt, table, int_value(i64::from(code)), text)?;
    }
    vm_of(rt).set_state(&STATUS_TABLE, table);
    super::export(rt, module, "STATUS_CODES", table)?;
    super::export(rt, module, "maxHeaderSize", small(MAX_HEADER_SIZE))?;
    for (name, function) in [
        ("_connectionListener", server::CONNECTION_LISTENER.get(rt)?),
        ("setupConnectionsTracking", server::SETUP_TRACKING.get(rt)?),
        ("storeHTTPOptions", server::STORE_OPTIONS.get(rt)?),
    ] {
        super::export(rt, module, name, function)?;
    }
    for (name, key) in [
        ("kOutHeaders", &OUT_HEADERS),
        ("kNeedDrain", &NEED_DRAIN),
        ("kIncomingMessage", &INCOMING_MESSAGE_KEY),
        ("kServerResponse", &SERVER_RESPONSE_KEY),
        ("kUniqueHeaders", &UNIQUE_HEADERS),
        ("kSkipPendingData", &SKIP_PENDING_DATA),
        ("kConnections", &server::CONNECTIONS),
        ("kConnectionsCheckingInterval", &server::CHECKING_INTERVAL),
        ("kHighWaterMark", &outgoing::HIGH_WATER_MARK_KEY),
    ] {
        let symbol = key.get(rt)?;
        super::export(rt, module, name, symbol)?;
    }
    Ok(())
}

/// Whether `value` is `undefined`, `null` or `false`-y in Node's `x || default` sense.
#[inline]
fn absent(value: Value) -> bool {
    !crate::js_runtime::js_truthy(value)
}

/// `value ?? fallback`.
#[inline]
fn or_nullish(value: Value, fallback: Value) -> Value {
    if is_nullish(value) { fallback } else { value }
}

#[cfg(test)]
mod tests {
    use super::{has_word, http_date};

    #[test]
    fn dates() {
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(1_795_521_600), "Tue, 24 Nov 2026 12:00:00 GMT");
    }

    #[test]
    fn words() {
        assert!(has_word(b"keep-alive, Close", b"close"));
        assert!(!has_word(b"closed", b"close"));
        assert!(has_word(b"gzip,chunked", b"chunked"));
    }
}

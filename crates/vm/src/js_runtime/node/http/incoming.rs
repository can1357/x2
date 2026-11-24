//! `IncomingMessage`, ported from Node v26's `lib/_http_incoming.js`: a request on the
//! server, a response on the client, a `Readable` the parser pushes the body into.

use abi::Value;
use objects::{Gc, PyResult, Rt, string::Str};

use super::{
    Closure, DESTROYED, Key, READABLE, SOCKET, bound, get, invoke, listener_count, number_of, prop, put, read_start,
    set, small, truthy,
};
use crate::binding::{This, native};
use crate::js_runtime::{call_this, js_truthy, new_str, vm_of};
use crate::state::VmThread;

static HEADERS_KEY: Key = Key::symbol("kHeaders");
static HEADERS_DISTINCT: Key = Key::symbol("kHeadersDistinct");
static HEADERS_COUNT: Key = Key::symbol("kHeadersCount");
static TRAILERS: Key = Key::symbol("kTrailers");
static TRAILERS_DISTINCT: Key = Key::symbol("kTrailersDistinct");
static TRAILERS_COUNT: Key = Key::symbol("kTrailersCount");
static ABORT_CONTROLLER: Key = Key::symbol("kAbortController");
static READABLE_HIGH_WATER_MARK: Key = Key::name("readableHighWaterMark");
static HIGH_WATER_MARK: Key = Key::name("highWaterMark");
static READING_MORE: Key = Key::name("readingMore");
static HTTP_VERSION_MAJOR: Key = Key::name("httpVersionMajor");
static HTTP_VERSION_MINOR: Key = Key::name("httpVersionMinor");
static HTTP_VERSION: Key = Key::name("httpVersion");
static RAW_HEADERS: Key = Key::name("rawHeaders");
static RAW_TRAILERS: Key = Key::name("rawTrailers");
static JOIN_DUPLICATE_HEADERS: Key = Key::name("joinDuplicateHeaders");
static ABORTED: Key = Key::name("aborted");
static URL: Key = Key::name("url");
static STATUS_CODE: Key = Key::name("statusCode");
static STATUS_MESSAGE: Key = Key::name("statusMessage");
static CLIENT: Key = Key::name("client");
static CONSUMING: Key = Key::name("_consuming");
static DUMPED: Key = Key::name("_dumped");
static READABLE_ENDED: Key = Key::name("readableEnded");
static ADD_HEADER_LINE: Key = Key::name("_addHeaderLine");
static ADD_HEADER_LINE_DISTINCT: Key = Key::name("_addHeaderLineDistinct");
static REMOVE_ALL_LISTENERS: Key = Key::name("removeAllListeners");
static ENDED: Key = Key::name("ended");
static END_EMITTED: Key = Key::name("endEmitted");
static CLOSED: Key = Key::name("closed");
static CLOSE_EMITTED: Key = Key::name("closeEmitted");
static CODE: Key = Key::name("code");
static SET_COOKIE: Key = Key::name("set-cookie");

/// `stream.Readable`, whatever implements it.
fn readable_base(vm: &mut VmThread) -> PyResult<Value> {
    super::super::export_of(vm, "node:stream", "Readable")
}

/// Node's `IncomingMessage`.
pub(crate) struct IncomingMessage;

#[native(js, open, module = "http", base = readable_base, fields = [
    "socket", "httpVersionMajor", "httpVersionMinor", "httpVersion", "complete", "rawHeaders", "rawTrailers",
    "joinDuplicateHeaders", "aborted", "upgrade", "url", "method", "statusCode", "statusMessage", "client",
    "_consuming", "_dumped", "req", "[kHeaders]", "[kHeadersCount]", "[kTrailers]", "[kTrailersCount]",
    "[kAbortController]",
])]
impl IncomingMessage {
    /// `new IncomingMessage(socket)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, socket: Value) -> PyResult<()> {
        init(rt, this.value(), socket)
    }

    /// `message.connection`, the socket.
    #[getter]
    fn connection(this: This, rt: &mut Rt) -> PyResult<Value> {
        prop(rt, this.value(), &SOCKET)
    }

    #[setter]
    fn set_connection(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        put(rt, this.value(), &SOCKET, value)
    }

    /// `message.headers`, made from `rawHeaders` on first use.
    #[getter]
    fn headers(this: This, rt: &mut Rt) -> PyResult<Value> {
        lazy_headers(rt, this.value(), &HEADERS_KEY, &RAW_HEADERS, &HEADERS_COUNT, false)
    }

    #[setter]
    fn set_headers(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        put(rt, this.value(), &HEADERS_KEY, value)
    }

    /// `message.headersDistinct`: every value of each header, in arrays.
    #[getter]
    fn headers_distinct(this: This, rt: &mut Rt) -> PyResult<Value> {
        lazy_headers(rt, this.value(), &HEADERS_DISTINCT, &RAW_HEADERS, &HEADERS_COUNT, true)
    }

    #[setter]
    fn set_headers_distinct(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        put(rt, this.value(), &HEADERS_DISTINCT, value)
    }

    /// `message.trailers`.
    #[getter]
    fn trailers(this: This, rt: &mut Rt) -> PyResult<Value> {
        lazy_headers(rt, this.value(), &TRAILERS, &RAW_TRAILERS, &TRAILERS_COUNT, false)
    }

    #[setter]
    fn set_trailers(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        put(rt, this.value(), &TRAILERS, value)
    }

    /// `message.trailersDistinct`.
    #[getter]
    fn trailers_distinct(this: This, rt: &mut Rt) -> PyResult<Value> {
        lazy_headers(rt, this.value(), &TRAILERS_DISTINCT, &RAW_TRAILERS, &TRAILERS_COUNT, true)
    }

    #[setter]
    fn set_trailers_distinct(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        put(rt, this.value(), &TRAILERS_DISTINCT, value)
    }

    /// `message.signal`: aborted when the message closes.
    #[getter]
    fn signal(this: This, rt: &mut Rt) -> PyResult<Value> {
        let controller = prop(rt, this.value(), &ABORT_CONTROLLER)?;
        if !controller.is_none() && !controller.is_undefined() {
            static SIGNAL: Key = Key::name("signal");
            return prop(rt, controller, &SIGNAL);
        }
        let key = ABORT_CONTROLLER.get(rt)?;
        super::helper(rt, "incomingSignal", &[this.value(), key])
    }

    /// `message.setTimeout(msecs, callback)`.
    fn set_timeout(this: This, rt: &mut Rt, msecs: Value, callback: Value) -> PyResult<This> {
        if js_truthy(callback) {
            super::listen(rt, this.value(), &super::ON, &super::TIMEOUT, callback)?;
        }
        let socket = prop(rt, this.value(), &SOCKET)?;
        invoke(rt, socket, &super::SET_TIMEOUT, &[msecs])?;
        Ok(this)
    }

    /// `_read(n)`: the parser fills the buffer; this lets the socket flow again.
    #[native(js = "_read")]
    fn read(this: This, rt: &mut Rt, _n: Value) -> PyResult<()> {
        let this = this.value();
        if !truthy(rt, this, &CONSUMING)? {
            let state = prop(rt, this, &super::READABLE_STATE)?;
            put(rt, state, &READING_MORE, Value::FALSE)?;
            put(rt, this, &CONSUMING, Value::TRUE)?;
        }
        let socket = prop(rt, this, &SOCKET)?;
        if js_truthy(socket) && truthy(rt, socket, &READABLE)? {
            read_start(rt, socket)?;
        }
        Ok(())
    }

    /// `node:stream`'s hook for a flowing switch without `resume()` (`_fastDataResume`): the
    /// body counts as consumed at once and the socket starts reading, as `_read` would.
    #[native(hidden, js = "_onFastResume")]
    fn on_fast_resume(this: This, rt: &mut Rt) -> PyResult<bool> {
        static READ_METHOD: Key = Key::name("_read");
        static RESUME_METHOD: Key = Key::name("resume");
        static READING: Key = Key::name("reading");
        static FLOWING: Key = Key::name("flowing");
        let this = this.value();
        let prototype_key = rt.name(objects::Name::Prototype);
        let class = IncomingMessage::JS.install(vm_of(rt))?;
        let prototype = get(rt, class, prototype_key)?;
        let base = readable_base(vm_of(rt))?;
        let base_prototype = get(rt, base, prototype_key)?;
        if prop(rt, this, &READ_METHOD)? != prop(rt, prototype, &READ_METHOD)?
            || prop(rt, this, &RESUME_METHOD)? != prop(rt, base_prototype, &RESUME_METHOD)?
        {
            return Ok(false);
        }
        let state = prop(rt, this, &super::READABLE_STATE)?;
        if truthy(rt, state, &READING)? {
            return Ok(false);
        }
        if !truthy(rt, this, &CONSUMING)? {
            put(rt, state, &READING_MORE, Value::FALSE)?;
            put(rt, this, &CONSUMING, Value::TRUE)?;
        }
        let socket = prop(rt, this, &SOCKET)?;
        if js_truthy(socket) && truthy(rt, socket, &READABLE)? {
            let socket_state = prop(rt, socket, &super::READABLE_STATE)?;
            if !js_truthy(socket_state) || !truthy(rt, socket_state, &FLOWING)? {
                read_start(rt, socket)?;
            }
        }
        Ok(true)
    }

    /// `IncomingMessage.prototype._fastDataResume`, which lets `node:stream` call
    /// `_onFastResume`.
    #[native(setup)]
    fn setup(rt: &mut Rt, _class: Value, prototype: Value) -> PyResult<()> {
        use crate::js_runtime::open_class::define;
        use crate::js_runtime::properties::Descriptor;
        let key = crate::js_runtime::name(rt, "_fastDataResume")?;
        define(rt, prototype, key, &Descriptor::full_data(Value::TRUE, true, false, true))
    }

    /// `_destroy(err, cb)`: aborts an unfinished message and destroys its socket.
    #[native(js = "_destroy")]
    fn destroy(this: This, rt: &mut Rt, error: Value, callback: Value) -> PyResult<()> {
        let this = this.value();
        if !truthy(rt, this, &READABLE_ENDED)? || !truthy(rt, this, &super::COMPLETE)? {
            put(rt, this, &ABORTED, Value::TRUE)?;
            static ABORTED_EVENT: Key = Key::name("aborted");
            super::emit(rt, this, &ABORTED_EVENT, &[])?;
        }
        let socket = prop(rt, this, &SOCKET)?;
        if js_truthy(socket) && !truthy(rt, socket, &DESTROYED)? && truthy(rt, this, &ABORTED)? {
            invoke(rt, socket, &super::DESTROY, &[error])?;
            let done = bound(rt, Closure::IncomingDestroyed, this, error, callback)?;
            let finished = super::super::export_of(vm_of(rt), "node:stream", "finished")?;
            let cleanup = call_this(rt, finished, Value::UNDEFINED, &[socket, done])?;
            super::Bound::set_slot(rt, done, cleanup);
        } else {
            next_error(rt, this, error, callback)?;
        }
        Ok(())
    }

    /// `_addHeaderLines(headers, n)`: the raw headers (or trailers, once complete).
    #[native(js = "_addHeaderLines")]
    fn add_header_lines(this: This, rt: &mut Rt, headers: Value, n: Value) -> PyResult<()> {
        add_header_lines(rt, this.value(), headers, n)
    }

    /// `_addHeaderLine(field, value, dest)`: Node's duplicate rules.
    #[native(js = "_addHeaderLine")]
    fn add_header_line(this: This, rt: &mut Rt, field: Value, value: Value, dest: Value) -> PyResult<()> {
        add_header_line(rt, this.value(), field, value, dest)
    }

    /// `_addHeaderLineDistinct(field, value, dest)`.
    #[native(js = "_addHeaderLineDistinct")]
    fn add_header_line_distinct(_this: This, rt: &mut Rt, field: Value, value: Value, dest: Value) -> PyResult<()> {
        let field = super::lower(rt, field)?;
        let existing = get(rt, dest, field)?;
        if js_truthy(existing) {
            super::push(rt, existing, value)
        } else {
            let values = objects::list::from_slice(rt, &[value])?;
            set(rt, dest, field, values)
        }
    }

    /// `_dumpAndCloseReadable()`.
    #[native(js = "_dumpAndCloseReadable")]
    fn dump_and_close_readable(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        put(rt, this, &DUMPED, Value::TRUE)?;
        let state = prop(rt, this, &super::READABLE_STATE)?;
        for key in [&ENDED, &END_EMITTED, &DESTROYED, &CLOSED, &CLOSE_EMITTED] {
            put(rt, state, key, Value::TRUE)?;
        }
        Ok(())
    }

    /// `_dump()`: discards the body, as `resume()` with no `data` listeners would.
    #[native(js = "_dump")]
    fn dump(this: This, rt: &mut Rt) -> PyResult<()> {
        dump(rt, this.value())
    }
}

/// Node's `IncomingMessage(socket)` on `this`.
fn init(rt: &mut Rt, this: Value, socket: Value) -> PyResult<()> {
    let options = if js_truthy(socket) {
        let options = super::super::new_object(rt)?;
        let hwm = prop(rt, socket, &READABLE_HIGH_WATER_MARK)?;
        put(rt, options, &HIGH_WATER_MARK, hwm)?;
        options
    } else {
        Value::UNDEFINED
    };
    let class = IncomingMessage::JS.install(vm_of(rt))?;
    let base = super::base_of(rt, class)?;
    super::super_init(rt, base, this, &[options])?;
    let state = prop(rt, this, &super::READABLE_STATE)?;
    put(rt, state, &READING_MORE, Value::TRUE)?;
    put(rt, this, &SOCKET, socket)?;
    put(rt, this, &HTTP_VERSION_MAJOR, Value::NONE)?;
    put(rt, this, &HTTP_VERSION_MINOR, Value::NONE)?;
    put(rt, this, &HTTP_VERSION, Value::NONE)?;
    put(rt, this, &super::COMPLETE, Value::FALSE)?;
    put(rt, this, &HEADERS_KEY, Value::NONE)?;
    put(rt, this, &HEADERS_COUNT, small(0))?;
    let raw = super::new_array(rt)?;
    put(rt, this, &RAW_HEADERS, raw)?;
    put(rt, this, &TRAILERS, Value::NONE)?;
    put(rt, this, &TRAILERS_COUNT, small(0))?;
    let raw = super::new_array(rt)?;
    put(rt, this, &RAW_TRAILERS, raw)?;
    put(rt, this, &JOIN_DUPLICATE_HEADERS, Value::FALSE)?;
    put(rt, this, &ABORTED, Value::FALSE)?;
    put(rt, this, &super::UPGRADE, Value::NONE)?;
    let empty = new_str(rt, "")?;
    put(rt, this, &URL, empty)?;
    put(rt, this, &super::METHOD, Value::NONE)?;
    put(rt, this, &STATUS_CODE, Value::NONE)?;
    put(rt, this, &STATUS_MESSAGE, Value::NONE)?;
    put(rt, this, &CLIENT, socket)?;
    put(rt, this, &CONSUMING, Value::FALSE)?;
    put(rt, this, &DUMPED, Value::FALSE)?;
    put(rt, this, &ABORT_CONTROLLER, Value::NONE)
}

/// The getter of `headers`/`trailers` (`distinct` false) or their `…Distinct` forms: the
/// object stored under `cache`, made from the first `count` entries of `raw` on first use.
fn lazy_headers(rt: &mut Rt, this: Value, cache: &'static Key, raw: &'static Key, count: &'static Key, distinct: bool) -> PyResult<Value> {
    let cached = prop(rt, this, cache)?;
    if js_truthy(cached) {
        return Ok(cached);
    }
    let dest = if distinct { super::super::new_null_object(rt)? } else { super::super::new_object(rt)? };
    put(rt, this, cache, dest)?;
    let source = prop(rt, this, raw)?;
    let count = prop(rt, this, count)?;
    let count = number_of(rt, count)?;
    let adder = if distinct { &ADD_HEADER_LINE_DISTINCT } else { &ADD_HEADER_LINE };
    let mut index = 0;
    while (index as f64) < count {
        let field = super::item(rt, source, index)?;
        let value = super::item(rt, source, index + 1)?;
        invoke(rt, this, adder, &[field, value, dest])?;
        index += 2;
    }
    Ok(dest)
}

/// Node's `_addHeaderLines(headers, n)`.
fn add_header_lines(rt: &mut Rt, this: Value, headers: Value, n: Value) -> PyResult<()> {
    if super::super::is_nullish(headers) {
        return Ok(());
    }
    let length = prop(rt, headers, &super::LENGTH)?;
    if !js_truthy(length) {
        return Ok(());
    }
    let dest = if truthy(rt, this, &super::COMPLETE)? {
        put(rt, this, &RAW_TRAILERS, headers)?;
        put(rt, this, &TRAILERS_COUNT, n)?;
        prop(rt, this, &TRAILERS)?
    } else {
        put(rt, this, &RAW_HEADERS, headers)?;
        put(rt, this, &HEADERS_COUNT, n)?;
        prop(rt, this, &HEADERS_KEY)?
    };
    if js_truthy(dest) {
        let n = number_of(rt, n)?;
        let mut index = 0;
        while (index as f64) < n {
            let field = super::item(rt, headers, index)?;
            let value = super::item(rt, headers, index + 1)?;
            invoke(rt, this, &ADD_HEADER_LINE, &[field, value, dest])?;
            index += 2;
        }
    }
    Ok(())
}

/// How a header's repeats combine (Node's `matchKnownFields` flags).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Repeat {
    /// The first value wins.
    Drop,
    /// Values join with `, `.
    Join,
    /// `cookie`: values join with `; `.
    Cookie,
    /// `set-cookie`: an array of values.
    Array,
}

/// The rule for the lowercase field `field`.
fn repeat_rule(field: &[u8]) -> Repeat {
    match field {
        b"age" | b"host" | b"from" | b"etag" | b"server" | b"referer" | b"expires" | b"location" | b"user-agent"
        | b"retry-after" | b"content-type" | b"max-forwards" | b"authorization" | b"last-modified"
        | b"content-length" | b"if-modified-since" | b"proxy-authorization" | b"if-unmodified-since" => Repeat::Drop,
        b"cookie" => Repeat::Cookie,
        b"set-cookie" => Repeat::Array,
        _ => Repeat::Join,
    }
}

/// Node's `_addHeaderLine(field, value, dest)`.
fn add_header_line(rt: &mut Rt, this: Value, field: Value, value: Value, dest: Value) -> PyResult<()> {
    let field = super::lower(rt, field)?;
    let rule = Gc::<Str>::exact(field)
        .and_then(|text| objects::string::narrow_units(&text).map(repeat_rule))
        .unwrap_or(Repeat::Join);
    match rule {
        Repeat::Join | Repeat::Cookie => {
            let existing = get(rt, dest, field)?;
            if existing.is_str() {
                let separator = new_str(rt, if rule == Repeat::Join { ", " } else { "; " })?;
                let joined = super::concat(rt, existing, separator)?;
                let joined = super::concat(rt, joined, value)?;
                set(rt, dest, field, joined)
            } else {
                set(rt, dest, field, value)
            }
        }
        Repeat::Array => {
            let key = SET_COOKIE.get(rt)?;
            let existing = get(rt, dest, key)?;
            if existing.is_undefined() {
                let values = objects::list::from_slice(rt, &[value])?;
                set(rt, dest, key, values)
            } else {
                super::push(rt, existing, value)
            }
        }
        Repeat::Drop => {
            let existing = get(rt, dest, field)?;
            if truthy(rt, this, &JOIN_DUPLICATE_HEADERS)? {
                if existing.is_undefined() {
                    set(rt, dest, field, value)
                } else {
                    let separator = new_str(rt, ", ")?;
                    let joined = super::concat(rt, existing, separator)?;
                    let joined = super::concat(rt, joined, value)?;
                    set(rt, dest, field, joined)
                }
            } else if existing.is_undefined() {
                set(rt, dest, field, value)
            } else {
                Ok(())
            }
        }
    }
}

/// Node's `_dump()`.
pub(super) fn dump(rt: &mut Rt, this: Value) -> PyResult<()> {
    if truthy(rt, this, &DUMPED)? {
        return Ok(());
    }
    put(rt, this, &DUMPED, Value::TRUE)?;
    let data = super::DATA.get(rt)?;
    let key = REMOVE_ALL_LISTENERS.get(rt)?;
    super::super::call_method(rt, this, key, &[data])?;
    invoke(rt, this, &super::RESUME, &[])?;
    Ok(())
}

/// `process.nextTick(onError, self, error, cb)`.
fn next_error(rt: &mut Rt, this: Value, error: Value, callback: Value) -> PyResult<()> {
    let tick = super::Receiver::get(&ON_ERROR, rt)?;
    super::super::next_tick(rt, tick, &[this, error, callback])
}

/// Node's `onError(self, error, cb)`: the error reaches `cb` only when someone listens.
static ON_ERROR: super::Receiver = super::Receiver::new("onError", on_error);

fn on_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    use crate::js_runtime::arg;
    let (this, error, callback) = (arg(args, 1), arg(args, 2), arg(args, 3));
    if listener_count(rt, this, &super::ERROR)? == 0.0 {
        call_this(rt, callback, Value::UNDEFINED, &[])?;
    } else {
        call_this(rt, callback, Value::UNDEFINED, &[error])?;
    }
    Ok(Value::UNDEFINED)
}

/// `_destroy`'s `finished(socket, ...)` callback.
///
/// # Errors
/// What the callbacks throw.
pub(super) fn on_destroyed(rt: &mut Rt, this: Value, error: Value, callback: Value, cleanup: Value, failure: Value) -> PyResult<()> {
    let mut failure = failure;
    if js_truthy(failure) {
        let code = prop(rt, failure, &CODE)?;
        if super::super::str_is(code, "ERR_STREAM_PREMATURE_CLOSE") {
            failure = Value::NONE;
        }
    }
    if js_truthy(cleanup) {
        call_this(rt, cleanup, Value::UNDEFINED, &[])?;
    }
    next_error(rt, this, if js_truthy(failure) { failure } else { error }, callback)
}

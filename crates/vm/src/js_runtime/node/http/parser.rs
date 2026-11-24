//! `HTTPParser`: Node's `internalBinding('http_parser')` with x2's head parser
//! ([`super::parse`]) and body framing in place of llhttp, and `_http_common.js`'s parser
//! callbacks (`parserOnHeadersComplete`, `parserOnBody`, `parserOnMessageComplete`) run in
//! Rust. The server's or the client's `onIncoming` follows the head: a parser with a server
//! connection state runs the server's, any other the client's.
//!
//! Bytes of an incomplete head, chunk-size line or trailer wait in `pending` (a Buffer) for
//! the next `execute`. The parsers form Node's pool (`parsers`, a `FreeList` of 1000).

use core::cell::Cell;

use abi::Value;
use objects::{PyResult, Rt, list};

use super::parse::{self, BODYLESS, CHUNKED, ChunkError, Framing, HeadError, KEEP_ALIVE};
use super::{
    COMPLETE, INCOMING_MESSAGE_KEY, IncomingMessage, Key, MAX_HEADER_SIZE, SERVER, SKIP_PENDING_DATA,
    client, helper, invoke, prop, put, read_start, read_stop, server, small, truthy,
};
use crate::binding::{Slot, This, native};
use crate::js_runtime::buffers::with_source;
use crate::js_runtime::{int_value, js_truthy, name, state_rt, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

static HTTP_VERSION_MAJOR: Key = Key::name("httpVersionMajor");
static HTTP_VERSION_MINOR: Key = Key::name("httpVersionMinor");
static HTTP_VERSION: Key = Key::name("httpVersion");
static JOIN_DUPLICATE_HEADERS: Key = Key::name("joinDuplicateHeaders");
static URL: Key = Key::name("url");
static ADD_HEADER_LINES: Key = Key::name("_addHeaderLines");
static STATUS_CODE: Key = Key::name("statusCode");
static STATUS_MESSAGE: Key = Key::name("statusMessage");
static DUMPED: Key = Key::name("_dumped");
static SUBARRAY: Key = Key::name("subarray");

/// The idle parsers (Node's `parsers` free list) and how many it keeps.
static POOL: StateKey = StateKey::new("js.node.http.parsers");
static POOL_MAX: StateKey = StateKey::new("js.node.http.parsersMax");

/// `HTTPParser.REQUEST`.
pub(super) const REQUEST: i64 = 1;
/// `HTTPParser.RESPONSE`.
pub(super) const RESPONSE: i64 = 2;
/// Node's `MAX_HEADER_PAIRS`.
const MAX_HEADER_PAIRS: f64 = 2000.0;

/// What `onHeadersComplete` answers: read the body; 1 (or anything else but `UPGRADE`)
/// skips it (`HEAD`, 1xx, 304).
const BODY: u8 = 0;
/// Skip the body; the rest is another protocol.
const UPGRADE: u8 = 2;

/// Where the parser is in a message.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum State {
    /// Between messages or in a head.
    Head,
    /// In a body of known length (`remaining` bytes left).
    BodyLength,
    /// Before a chunk-size line.
    ChunkSize,
    /// In a chunk (`remaining` bytes left).
    ChunkData,
    /// Before the CRLF after a chunk.
    ChunkEnd,
    /// In the trailer section.
    Trailers,
    /// In a body that ends when the connection does.
    BodyEof,
    /// Closed, failed, or switched to another protocol: further input is ignored.
    Dead,
    /// After a request with `Connection: close`: input other than empty lines is an error.
    Closed,
}

/// Node's `HTTPParser`: one message after another from a socket's bytes.
#[native(subclass, module = "http", name = "HTTPParser")]
pub(super) struct HttpParser {
    response: Cell<bool>,
    /// llhttp's lenient flags are all on (`insecureHTTPParser`).
    lenient: Cell<bool>,
    max_header_size: Cell<usize>,
    state: Cell<u8>,
    remaining: Cell<u64>,
    keep_alive: Cell<bool>,
    in_message: Cell<bool>,
    upgrade: Cell<bool>,
    idle: Cell<bool>,
    /// Bumped by `initialize` and `close`: a callback that recycled the parser ends `execute`.
    epoch: Cell<u32>,
    /// `parser.maxHeaderPairs`.
    pub(super) max_header_pairs: Cell<f64>,
    /// When the current message began (Node's `last_message_start_`), 0 between messages.
    pub(super) message_start: Cell<f64>,
    /// Whether the current message's head is complete.
    pub(super) headers_completed: Cell<bool>,
    pending: Slot,
    trailers: Slot,
    current: Slot,
    /// `parser.socket`.
    pub(super) socket: Slot,
    /// `parser.incoming`.
    pub(super) incoming: Slot,
    /// `parser.outgoing`.
    pub(super) outgoing: Slot,
    /// The server connection state whose `onIncoming` runs, undefined for a client parser.
    pub(super) state_record: Slot,
    /// The `ConnectionsList` the parser is in.
    pub(super) connections: Slot,
    /// `parser.joinDuplicateHeaders`.
    pub(super) join_duplicate_headers: Slot,
}

#[native(js)]
impl HttpParser {
    /// `new HTTPParser()`: a parser to `initialize`.
    #[constructor]
    fn new() -> Self {
        Self::fresh()
    }

    /// `parser.initialize(type, resource, maxHeaderSize, lenient, connections)`.
    fn initialize(&self, this: This, rt: &mut Rt, kind: Value, _resource: Value, max: Value, lenient: Value, connections: Value) -> PyResult<()> {
        let response = kind.is_int() && kind.as_int() == RESPONSE;
        let max = if max.is_int() && max.as_int() > 0 { usize::try_from(max.as_int()).unwrap_or(MAX_HEADER_SIZE) } else { MAX_HEADER_SIZE };
        self.reset(response, max, js_truthy(lenient));
        if !connections.is_undefined() && !connections.is_none() {
            self.message_start.set(super::now_ms());
            self.connections.set(rt, this, connections);
            server::list_push(rt, connections, this.value())?;
        }
        Ok(())
    }

    /// `parser.execute(buffer)`: the bytes parsed, or the parse error.
    fn execute(&self, this: This, rt: &mut Rt, chunk: Value) -> PyResult<Value> {
        match run(rt, this.value(), chunk)? {
            Ok(parsed) => Ok(small(parsed)),
            Err(error) => Ok(error),
        }
    }

    /// `parser.finish()`: the end of input; the error of a truncated message.
    fn finish(&self, this: This, rt: &mut Rt) -> PyResult<Value> {
        finish(rt, this.value()).map(|error| error.unwrap_or(Value::UNDEFINED))
    }

    /// `parser.close()`.
    fn close(&self) {
        self.stop();
    }

    /// `parser.free()`.
    fn free(&self) {}

    /// `parser.remove()`: leaves the server's connections list.
    fn remove(&self, this: This, rt: &mut Rt) -> PyResult<()> {
        let connections = self.connections.get();
        if !connections.is_undefined() {
            self.connections.set_immediate(Value::UNDEFINED);
            server::list_remove(rt, connections, this.value())?;
        }
        Ok(())
    }

    /// `parser.pause()`: Node pauses llhttp after a chunk; the socket is paused too.
    fn pause(&self) {}

    /// `parser.resume()`.
    fn resume(&self) {}

    /// `parser.consume(handle)`: x2's sockets deliver through `data` events.
    fn consume(&self) {}

    /// `parser.unconsume()`.
    fn unconsume(&self) {}

    /// `parser.getCurrentBuffer()`: the chunk being parsed.
    fn get_current_buffer(&self) -> Value {
        self.current.get()
    }

    /// `parser.socket`.
    #[getter]
    fn socket(&self) -> Value {
        self.socket.get()
    }

    #[setter]
    fn set_socket(&self, this: This, rt: &mut Rt, value: Value) {
        self.socket.set(rt, this, value);
    }

    /// `parser.incoming`.
    #[getter]
    fn incoming(&self) -> Value {
        self.incoming.get()
    }

    #[setter]
    fn set_incoming(&self, this: This, rt: &mut Rt, value: Value) {
        self.incoming.set(rt, this, value);
    }

    /// `parser.outgoing`.
    #[getter]
    fn outgoing(&self) -> Value {
        self.outgoing.get()
    }

    #[setter]
    fn set_outgoing(&self, this: This, rt: &mut Rt, value: Value) {
        self.outgoing.set(rt, this, value);
    }

    /// `parser.maxHeaderPairs`.
    #[getter]
    fn max_header_pairs(&self) -> Value {
        crate::js_runtime::number_value(self.max_header_pairs.get())
    }

    #[setter]
    fn set_max_header_pairs(&self, rt: &mut Rt, value: Value) -> PyResult<()> {
        self.max_header_pairs.set(super::number_of(rt, value)?);
        Ok(())
    }

    /// `parser.joinDuplicateHeaders`.
    #[getter]
    fn join_duplicate_headers(&self) -> Value {
        self.join_duplicate_headers.get()
    }

    #[setter]
    fn set_join_duplicate_headers(&self, this: This, rt: &mut Rt, value: Value) {
        self.join_duplicate_headers.set(rt, this, value);
    }
}

impl HttpParser {
    /// A parser between messages, for requests.
    fn fresh() -> Self {
        Self {
            response: Cell::new(false),
            lenient: Cell::new(false),
            max_header_size: Cell::new(MAX_HEADER_SIZE),
            state: Cell::new(State::Head as u8),
            remaining: Cell::new(0),
            keep_alive: Cell::new(true),
            in_message: Cell::new(false),
            upgrade: Cell::new(false),
            idle: Cell::new(false),
            epoch: Cell::new(0),
            max_header_pairs: Cell::new(MAX_HEADER_PAIRS),
            message_start: Cell::new(0.0),
            headers_completed: Cell::new(false),
            pending: Slot::new(Value::NONE),
            trailers: Slot::new(Value::UNDEFINED),
            current: Slot::new(Value::UNDEFINED),
            socket: Slot::new(Value::NONE),
            incoming: Slot::new(Value::NONE),
            outgoing: Slot::new(Value::NONE),
            state_record: Slot::new(Value::UNDEFINED),
            connections: Slot::new(Value::UNDEFINED),
            join_duplicate_headers: Slot::new(Value::NONE),
        }
    }

    /// The parser's state.
    fn state(&self) -> State {
        // SAFETY: `state` is only written from a `State`.
        unsafe { core::mem::transmute::<u8, State>(self.state.get()) }
    }

    fn set_state(&self, state: State) {
        self.state.set(state as u8);
    }

    /// Node's `initialize`: a fresh parser of `response`s with heads up to `max` bytes,
    /// `lenient` or strict.
    fn reset(&self, response: bool, max: usize, lenient: bool) {
        self.response.set(response);
        self.lenient.set(lenient);
        self.max_header_size.set(max);
        self.set_state(State::Head);
        self.remaining.set(0);
        self.keep_alive.set(true);
        self.in_message.set(false);
        self.upgrade.set(false);
        self.idle.set(false);
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.message_start.set(0.0);
        self.headers_completed.set(false);
        self.pending.set_immediate(Value::NONE);
        self.trailers.set_immediate(Value::UNDEFINED);
    }

    /// `close()`: no more input.
    fn stop(&self) {
        self.set_state(State::Dead);
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.pending.set_immediate(Value::NONE);
    }

    /// Whether a message has begun and not completed.
    pub(super) fn in_message(&self) -> bool {
        self.in_message.get()
    }

    /// Whether the parser still runs the `execute` that saw `epoch`.
    fn live(&self, epoch: u32) -> bool {
        self.epoch.get() == epoch && self.state() != State::Dead
    }
}

/// The parser record of `value`.
pub(super) fn record<'a>(rt: &Rt, value: &'a Value) -> Option<&'a HttpParser> {
    crate::binding::class_payload::<HttpParser>(rt, value)
}

/// Installs the class and its statics.
///
/// # Errors
/// Errors raised while the class is built.
pub(super) fn install(vm: &mut VmThread) -> PyResult<Value> {
    let class = HttpParser::JS.install(vm)?;
    let rt = &mut vm.rt;
    let ty = objects::Gc::<objects::Type>::downcast(class).expect("a class");
    // A static type refuses attribute writes: its constants go into its namespace once.
    let namespace = crate::js_runtime::type_namespace(ty);
    for (key, value) in [("REQUEST", REQUEST), ("RESPONSE", RESPONSE), ("kOnMessageBegin", 0), ("kOnHeaders", 1), ("kOnHeadersComplete", 2), ("kOnBody", 3), ("kOnMessageComplete", 4), ("kOnExecute", 5), ("kOnTimeout", 6), ("kLenientNone", 0), ("kLenientAll", 511)] {
        let key = name(rt, key)?;
        objects::dict::setitem(rt, namespace, key, int_value(value))?;
    }
    objects::slots::type_modified(rt, ty, objects::slots::Change::Attribute)?;
    Ok(class)
}

/// Node's `parsers.alloc()` then `parser.initialize(type, resource, maxHeaderSize || 0,
/// lenient, connections)`; `lenient` is the `insecureHTTPParser` option.
///
/// # Errors
/// Allocation failures.
pub(super) fn alloc(rt: &mut Rt, response: bool, max: Value, lenient: bool, connections: Value) -> PyResult<Value> {
    let pool = state_rt(rt, &POOL);
    let parser = match crate::js_runtime::js_array(rt, pool).and_then(|items| {
        let count = list::len(items);
        let last = list::item_at(items, count.checked_sub(1)?)?;
        list::truncate(items, count - 1);
        Some(last)
    }) {
        Some(parser) => parser,
        None => {
            HttpParser::JS.install(vm_of(rt))?;
            crate::binding::class_instance(rt, &HttpParser::JS, HttpParser::fresh())?
        }
    };
    let record = record(rt, &parser).expect("a parser");
    let max = if max.is_int() && max.as_int() > 0 { usize::try_from(max.as_int()).unwrap_or(MAX_HEADER_SIZE) } else { MAX_HEADER_SIZE };
    record.reset(response, max, lenient);
    if !connections.is_undefined() && !connections.is_none() {
        // A connection that sends nothing still meets the server's timeouts.
        record.message_start.set(super::now_ms());
        record.connections.set(rt, This::new(parser), connections);
        server::list_push(rt, connections, parser)?;
    }
    Ok(parser)
}

/// Node's `freeParser(parser)` for the parser itself: out of the connections list, cleaned
/// (`cleanParser`) and back in the pool while it has room.
///
/// # Errors
/// What leaving the connections list throws.
pub(super) fn free(rt: &mut Rt, parser: Value) -> PyResult<()> {
    let Some(record) = record(rt, &parser) else {
        return Ok(());
    };
    let connections = record.connections.get();
    if !connections.is_undefined() {
        record.connections.set_immediate(Value::UNDEFINED);
        server::list_remove(rt, connections, parser)?;
    }
    if record.idle.replace(true) {
        return Ok(());
    }
    record.stop();
    record.trailers.set_immediate(Value::UNDEFINED);
    record.current.set_immediate(Value::UNDEFINED);
    record.socket.set_immediate(Value::NONE);
    record.incoming.set_immediate(Value::NONE);
    record.outgoing.set_immediate(Value::NONE);
    record.state_record.set_immediate(Value::UNDEFINED);
    record.join_duplicate_headers.set_immediate(Value::NONE);
    record.max_header_pairs.set(MAX_HEADER_PAIRS);
    let mut pool = state_rt(rt, &POOL);
    if pool.is_unbound() {
        pool = list::from_slice(rt, &[])?;
        vm_of(rt).set_state(&POOL, pool);
    }
    let max = pool_limit(rt);
    let items = crate::js_runtime::js_array(rt, pool).expect("the pool is an array");
    if list::len(items) < max {
        list::append(rt, items, parser)?;
        static FREE: Key = Key::name("free");
        invoke(rt, parser, &FREE, &[])?;
    }
    Ok(())
}

/// How many freed parsers the pool keeps (1000 until `setMaxIdleHTTPParsers`).
pub(super) fn max_idle(rt: &Rt) -> Value {
    let max = state_rt(rt, &POOL_MAX);
    if max.is_unbound() { int_value(1000) } else { max }
}

/// [`max_idle`] as a count; an integer past `usize` keeps every parser.
fn pool_limit(rt: &Rt) -> usize {
    let max = max_idle(rt);
    if max.is_int() { usize::try_from(max.as_int()).unwrap_or(0) } else { usize::MAX }
}

/// `http.setMaxIdleHTTPParsers(max)`.
///
/// # Errors
/// None beyond allocation.
pub(super) fn set_max_idle(rt: &mut Rt, max: Value) -> PyResult<()> {
    vm_of(rt).set_state(&POOL_MAX, max);
    let limit = pool_limit(rt);
    let pool = state_rt(rt, &POOL);
    if let Some(items) = crate::js_runtime::js_array(rt, pool) {
        list::truncate(items, list::len(items).min(limit));
    }
    Ok(())
}

/// The bytes of a Buffer.
fn byte_length(rt: &mut Rt, data: Value) -> PyResult<usize> {
    with_source(rt, data, |_, bytes| Ok(bytes.len()))
}

/// `data.subarray(start, end)`; `data` itself when that is all of it.
fn slice(rt: &mut Rt, data: Value, start: usize, end: usize, length: usize) -> PyResult<Value> {
    if start == 0 && end == length {
        return Ok(data);
    }
    invoke(rt, data, &SUBARRAY, &[small(start), small(end)])
}

/// A message head, read out of the bytes before any callback runs.
struct HeadInfo {
    /// Bytes of the head, from where parsing started.
    size: usize,
    major: u8,
    minor: u8,
    /// The method (requests).
    method: Value,
    connect: bool,
    /// The target (requests) or the reason phrase (responses).
    text: Value,
    status: u16,
    raw: Value,
    flags: u8,
    length: Option<f64>,
}

/// What the bytes at the parser's position hold.
enum Step<T> {
    /// More bytes are needed.
    Incomplete,
    /// Malformed input: llhttp's code and reason, and the offset from the position where
    /// llhttp stops (`bytesParsed`).
    Error(&'static str, &'static str, usize),
    /// A complete item.
    Done(T),
}

impl<T> Step<T> {
    /// The step of a malformed head.
    fn fault((error, offset): parse::Fault) -> Self {
        let (code, reason) = error.describe();
        Self::Error(code, reason, offset)
    }
}

/// Reads a head from `bytes`, its strings made as the bytes are lent.
fn read_head(rt: &mut Rt, bytes: &[u8], response: bool, max: usize, lenient: bool) -> PyResult<Step<HeadInfo>> {
    let head = match parse::parse_head(bytes, response, max, lenient) {
        Ok(Some(head)) => head,
        Ok(None) => return Ok(Step::Incomplete),
        Err(fault) => return Ok(Step::fault(fault)),
    };
    let mut method = Value::UNDEFINED;
    let mut connect = false;
    let text = if response {
        objects::string::from_latin1(rt, &bytes[head.first.0..head.first.1])?
    } else {
        let token = &bytes[head.first.0..head.first.1];
        let known = parse::METHODS.iter().find(|known| known.as_bytes() == token).expect("parse_head checks the method");
        connect = *known == "CONNECT";
        method = name(rt, known)?;
        objects::string::from_latin1(rt, &bytes[head.second.0..head.second.1])?
    };
    let raw = list::with_capacity(rt, 2 * head.fields().count())?;
    let mut framing = Framing::default();
    for &field in head.fields() {
        if let Err(fault) = framing.field(bytes, field, lenient) {
            return Ok(Step::fault(fault));
        }
        let ((a, b), (c, d)) = field;
        let (name, value) = (&bytes[a..b], &bytes[c..d]);
        // SAFETY: the token predicate accepted every byte of the field name.
        let name = unsafe { objects::string::from_ascii_unchecked(rt, name)? };
        list::append(rt, raw, name)?;
        let value = if value.iter().any(|&byte| byte == b'\n' || byte == b'\r') {
            objects::string::from_latin1(rt, &unfold(value))?
        } else {
            objects::string::from_latin1(rt, value)?
        };
        list::append(rt, raw, value)?;
    }
    let mut flags = framing.finish(&head, response, lenient);
    if connect {
        flags &= !parse::INVALID_TRANSFER;
    }
    Ok(Step::Done(HeadInfo {
        size: head.body,
        major: head.major,
        minor: head.minor,
        method,
        connect,
        text,
        status: head.status,
        raw: raw.value(rt),
        flags,
        length: framing.length,
    }))
}

/// A trailer line.
enum Trailer {
    /// The empty line ending the trailers, and the bytes it took.
    End(usize),
    /// A field, and the bytes it took.
    Field(usize, Value, Value),
}

/// Reads a trailer line from `bytes`, with the rules of header lines.
fn read_trailer(rt: &mut Rt, bytes: &[u8], max: usize, lenient: bool) -> PyResult<Step<Trailer>> {
    let error = |error: HeadError, offset: usize| -> PyResult<Step<Trailer>> { Ok(Step::fault((error, offset))) };
    let incomplete = || -> PyResult<Step<Trailer>> { if bytes.len() > max { error(HeadError::Overflow, bytes.len()) } else { Ok(Step::Incomplete) } };
    match (bytes.first(), bytes.get(1)) {
        (None, _) | (Some(b'\r'), None) => return incomplete(),
        (Some(b'\r'), Some(b'\n')) => return Ok(Step::Done(Trailer::End(2))),
        (Some(b'\r' | b'\n'), _) if lenient => return Ok(Step::Done(Trailer::End(1))),
        (Some(b'\r'), _) => return error(HeadError::HeadersLf, 1),
        (Some(b'\n'), _) => return error(HeadError::FieldChar, 1),
        (Some(b' ' | b'\t'), _) => return error(HeadError::Fold, 0),
        _ => {}
    }
    let colon = bytes.iter().position(|&byte| !parse::is_token(byte)).unwrap_or(bytes.len());
    if colon == bytes.len() {
        return incomplete();
    }
    if colon == 0 || bytes[colon] != b':' {
        return error(HeadError::HeaderToken, colon);
    }
    let Some(offset) = bytes[colon..].iter().position(|&byte| byte == b'\r' || byte == b'\n') else {
        return incomplete();
    };
    let end = colon + offset;
    let next = match (bytes[end], bytes.get(end + 1)) {
        (b'\r', None) => return incomplete(),
        (b'\r', Some(b'\n')) => end + 2,
        (_, _) if lenient => end + 1,
        (b'\n', _) => return error(HeadError::ValueCr, end),
        _ => return error(HeadError::ValueLf, end + 1),
    };
    if !lenient && let Some(bad) = bytes[colon + 1..end].iter().position(|&byte| !parse::is_text(byte)) {
        return error(HeadError::HeaderValue, colon + 1 + bad);
    }
    let value = bytes[colon + 1..end].trim_ascii();
    // The trailers of a chunked message cannot reframe it.
    let name = &bytes[..colon];
    if !lenient && name.eq_ignore_ascii_case(b"content-length") {
        return error(HeadError::LengthWithTransfer, colon + 1);
    }
    if !lenient && name.eq_ignore_ascii_case(b"transfer-encoding") && !value.is_empty() {
        return error(HeadError::TransferValue, colon + 2);
    }
    // SAFETY: the token predicate accepted every byte of the field name.
    let field = unsafe { objects::string::from_ascii_unchecked(rt, &bytes[..colon])? };
    let value = objects::string::from_latin1(rt, value)?;
    Ok(Step::Done(Trailer::Field(next, field, value)))
}

/// A folded field value (the lenient mode's obsolete line folding): its lines, trimmed,
/// joined by one space.
fn unfold(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    for line in value.split(|&byte| byte == b'\n' || byte == b'\r').map(<[u8]>::trim_ascii).filter(|line| !line.is_empty()) {
        if !out.is_empty() {
            out.push(b' ');
        }
        out.extend_from_slice(line);
    }
    out
}

/// Node's parse error: `Error('Parse Error: <reason>')` with `code`, `reason` and
/// `bytesParsed`.
fn parse_error(rt: &mut Rt, parser: &HttpParser, code: &'static str, reason: &'static str, parsed: usize) -> PyResult<Value> {
    parser.set_state(State::Dead);
    parser.pending.set_immediate(Value::NONE);
    let code = crate::js_runtime::new_str(rt, code)?;
    let reason = crate::js_runtime::new_str(rt, reason)?;
    helper(rt, "parseError", &[code, reason, small(parsed)])
}

/// Node's `parser.execute(chunk)`: the bytes of `chunk` parsed (where another protocol
/// begins after an upgrade), or the parse error.
///
/// # Errors
/// What the callbacks throw.
pub(super) fn run(rt: &mut Rt, this: Value, chunk: Value) -> PyResult<Result<usize, Value>> {
    let parser = record(rt, &this).expect("execute on a parser");
    let lenient = parser.lenient.get();
    let owner = This::new(this);
    parser.current.set(rt, owner, chunk);
    let chunk_length = byte_length(rt, chunk)?;
    if parser.state() == State::Dead {
        return Ok(Ok(chunk_length));
    }
    let pending = parser.pending.get();
    let (data, base) = if pending.is_none() || pending.is_undefined() {
        (chunk, 0)
    } else {
        parser.pending.set_immediate(Value::NONE);
        let base = byte_length(rt, pending)?;
        (concat_buffers(rt, pending, chunk)?, base)
    };
    let length = base + chunk_length;
    let epoch = parser.epoch.get();
    let parsed = |at: usize| at.saturating_sub(base);
    let mut at = 0;
    while at < length {
        match parser.state() {
            State::Head => {
                if !parser.in_message.get() {
                    at = with_source(rt, data, |_, bytes| {
                        let mut at = at;
                        while at < bytes.len() && matches!(bytes[at], b'\r' | b'\n') {
                            at += 1;
                        }
                        Ok(at)
                    })?;
                    if at >= length {
                        break;
                    }
                    parser.in_message.set(true);
                    message_begin(rt, parser);
                }
                let (response, max) = (parser.response.get(), parser.max_header_size.get());
                let step = with_source(rt, data, |rt, bytes| read_head(rt, &bytes[at.min(bytes.len())..], response, max, lenient))?;
                let head = match step {
                    Step::Incomplete => {
                        let rest = slice(rt, data, at, length, length)?;
                        parser.pending.set(rt, owner, rest);
                        return Ok(Ok(chunk_length));
                    }
                    Step::Error(code, reason, offset) => return parse_error(rt, parser, code, reason, parsed(at + offset)).map(Err),
                    Step::Done(head) => head,
                };
                at += head.size;
                let stop = headers_complete(rt, this, parser, &head)?;
                if head.flags & parse::INVALID_TRANSFER != 0 && parser.live(epoch) {
                    let (code, reason) = HeadError::TransferEncoding.describe();
                    return parse_error(rt, parser, code, reason, parsed(at - 1)).map(Err);
                }
                if stop && parser.epoch.get() == epoch {
                    parser.set_state(State::Dead);
                    return Ok(Ok(parsed(at)));
                }
                if !parser.live(epoch) {
                    return Ok(Ok(chunk_length));
                }
            }
            State::BodyLength | State::ChunkData => {
                let take = usize::try_from(parser.remaining.get()).unwrap_or(usize::MAX).min(length - at);
                let piece = slice(rt, data, at, at + take, length)?;
                at += take;
                parser.remaining.set(parser.remaining.get() - take as u64);
                let done = parser.remaining.get() == 0;
                if done {
                    parser.set_state(if parser.state() == State::BodyLength { State::Head } else { State::ChunkEnd });
                }
                on_body(rt, parser, piece)?;
                if !parser.live(epoch) {
                    return Ok(Ok(chunk_length));
                }
                if done && parser.state() == State::Head && message_complete(rt, parser)? {
                    return Ok(Ok(parsed(at)));
                }
            }
            State::ChunkSize => {
                let step = with_source(rt, data, |_, bytes| {
                    Ok(match parse::chunk_line(&bytes[at.min(bytes.len())..], lenient) {
                        Ok(Some(line)) => Step::Done(line),
                        Ok(None) => Step::Incomplete,
                        Err((error, offset)) => {
                            let (code, reason) = ChunkError::describe(error);
                            Step::Error(code, reason, offset)
                        }
                    })
                })?;
                match step {
                    Step::Incomplete => {
                        let rest = slice(rt, data, at, length, length)?;
                        parser.pending.set(rt, owner, rest);
                        return Ok(Ok(chunk_length));
                    }
                    Step::Error(code, reason, offset) => return parse_error(rt, parser, code, reason, parsed(at + offset)).map(Err),
                    Step::Done((size, chunk)) => {
                        at += size;
                        if chunk == 0 {
                            parser.set_state(State::Trailers);
                        } else {
                            parser.set_state(State::ChunkData);
                            parser.remaining.set(chunk);
                        }
                    }
                }
            }
            State::ChunkEnd => {
                let step = with_source(rt, data, |_, bytes| {
                    Ok(match bytes.get(at..).unwrap_or_default() {
                        [b'\r'] => Step::Incomplete,
                        [b'\r', b'\n', ..] => Step::Done(2),
                        [b'\r' | b'\n', ..] if lenient => Step::Done(1),
                        _ if lenient => Step::Done(0),
                        [b'\n', ..] => Step::Error("HPE_CR_EXPECTED", "Missing expected CR after chunk data", 1),
                        _ => Step::Error("HPE_STRICT", "Expected LF after chunk data", 0),
                    })
                })?;
                match step {
                    Step::Incomplete => {
                        let rest = slice(rt, data, at, length, length)?;
                        parser.pending.set(rt, owner, rest);
                        return Ok(Ok(chunk_length));
                    }
                    Step::Error(code, reason, offset) => return parse_error(rt, parser, code, reason, parsed(at + offset)).map(Err),
                    Step::Done(size) => {
                        at += size;
                        parser.set_state(State::ChunkSize);
                    }
                }
            }
            State::Trailers => {
                let max = parser.max_header_size.get();
                let step = with_source(rt, data, |rt, bytes| read_trailer(rt, &bytes[at.min(bytes.len())..], max, lenient))?;
                match step {
                    Step::Incomplete => {
                        let rest = slice(rt, data, at, length, length)?;
                        parser.pending.set(rt, owner, rest);
                        return Ok(Ok(chunk_length));
                    }
                    Step::Error(code, reason, offset) => return parse_error(rt, parser, code, reason, parsed(at + offset)).map(Err),
                    Step::Done(Trailer::End(size)) => {
                        at += size;
                        parser.set_state(State::Head);
                        if message_complete(rt, parser)? {
                            return Ok(Ok(parsed(at)));
                        }
                        if !parser.live(epoch) {
                            return Ok(Ok(chunk_length));
                        }
                    }
                    Step::Done(Trailer::Field(size, field, value)) => {
                        at += size;
                        let mut trailers = parser.trailers.get();
                        if trailers.is_undefined() {
                            trailers = list::from_slice(rt, &[])?;
                            parser.trailers.set(rt, owner, trailers);
                        }
                        super::push(rt, trailers, field)?;
                        super::push(rt, trailers, value)?;
                    }
                }
            }
            State::BodyEof => {
                let piece = slice(rt, data, at, length, length)?;
                at = length;
                on_body(rt, parser, piece)?;
                if !parser.live(epoch) {
                    return Ok(Ok(chunk_length));
                }
            }
            State::Closed => {
                at = with_source(rt, data, |_, bytes| {
                    Ok(bytes.iter().skip(at).position(|&byte| !matches!(byte, b'\r' | b'\n')).map_or(bytes.len(), |n| at + n))
                })?;
                if at < length {
                    return parse_error(rt, parser, "HPE_CLOSED_CONNECTION", "Data after `Connection: close`", parsed(at + 1)).map(Err);
                }
            }
            State::Dead => break,
        }
    }
    Ok(Ok(chunk_length))
}

/// `Buffer.concat([a, b])`.
fn concat_buffers(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    helper(rt, "concatBuffers", &[a, b])
}

/// The connection's message clock starts (llhttp's `on_message_begin`).
fn message_begin(rt: &mut Rt, parser: &HttpParser) {
    let _ = rt;
    parser.message_start.set(super::now_ms());
    parser.headers_completed.set(false);
}

/// Node's `parserOnHeadersComplete`, then the framing it picked; whether parsing stops here
/// (an upgrade: the rest is another protocol).
fn headers_complete(rt: &mut Rt, this: Value, parser: &HttpParser, head: &HeadInfo) -> PyResult<bool> {
    parser.headers_completed.set(true);
    let response = parser.response.get();
    let keep_alive = head.flags & KEEP_ALIVE != 0;
    parser.keep_alive.set(keep_alive);
    let upgrade = if head.flags & parse::UPGRADE != 0 { !response || head.status == 101 } else { head.connect };
    parser.upgrade.set(upgrade);
    let socket = parser.socket.get();
    let mut class = Value::UNDEFINED;
    let mut join = Value::UNDEFINED;
    if js_truthy(socket) {
        let server = super::prop(rt, socket, &SERVER)?;
        if js_truthy(server) {
            class = prop(rt, server, &INCOMING_MESSAGE_KEY)?;
            join = prop(rt, server, &JOIN_DUPLICATE_HEADERS)?;
        }
    }
    if !js_truthy(class) {
        class = IncomingMessage::JS.install(vm_of(rt))?;
    }
    if !js_truthy(join) {
        join = parser.join_duplicate_headers.get();
    }
    let incoming = crate::js_runtime::construct(rt, class, &[socket])?;
    parser.incoming.set(rt, This::new(this), incoming);
    put(rt, incoming, &HTTP_VERSION_MAJOR, int_value(i64::from(head.major)))?;
    put(rt, incoming, &HTTP_VERSION_MINOR, int_value(i64::from(head.minor)))?;
    let version = if (head.major, head.minor) == (1, 1) {
        name(rt, "1.1")?
    } else {
        crate::js_runtime::new_str(rt, &format!("{}.{}", head.major, head.minor))?
    };
    put(rt, incoming, &HTTP_VERSION, version)?;
    put(rt, incoming, &JOIN_DUPLICATE_HEADERS, join)?;
    let url = if response { crate::js_runtime::new_str(rt, "")? } else { head.text };
    put(rt, incoming, &URL, url)?;
    put(rt, incoming, &super::UPGRADE, super::boolean(upgrade))?;
    let count = list::len(crate::js_runtime::js_array(rt, head.raw).expect("raw headers"));
    let pairs = parser.max_header_pairs.get();
    let n = if pairs > 0.0 { count.min(pairs as usize) } else { count };
    invoke(rt, incoming, &ADD_HEADER_LINES, &[head.raw, small(n)])?;
    if response {
        put(rt, incoming, &STATUS_CODE, int_value(i64::from(head.status)))?;
        put(rt, incoming, &STATUS_MESSAGE, head.text)?;
    } else {
        put(rt, incoming, &super::METHOD, head.method)?;
    }
    let state_record = parser.state_record.get();
    let action = if state_record.is_undefined() {
        client::on_incoming(rt, this, incoming, keep_alive)?
    } else {
        server::on_incoming(rt, state_record, incoming, keep_alive)?
    };
    if action == UPGRADE {
        parser.upgrade.set(true);
    }
    if head.flags & parse::INVALID_TRANSFER != 0 {
        // `execute` fails the message before any body.
        return Ok(false);
    }
    let upgrade = parser.upgrade.get();
    let skip = action != BODY || (response && head.flags & BODYLESS != 0);
    let has_body = head.flags & CHUNKED != 0 || head.length.is_some_and(|length| length > 0.0);
    if (upgrade && (head.connect || skip || !has_body)) || (response && head.status == 101) {
        parser.set_state(State::Head);
        message_complete(rt, parser)?;
        return Ok(true);
    }
    if skip {
        parser.set_state(State::Head);
        return message_complete(rt, parser);
    }
    if head.flags & CHUNKED != 0 {
        parser.set_state(State::ChunkSize);
    } else if let Some(length) = head.length.filter(|&length| length > 0.0) {
        parser.set_state(State::BodyLength);
        parser.remaining.set(length as u64);
    } else if head.flags & parse::UNFRAMED != 0 {
        parser.set_state(State::BodyEof);
    } else if head.length.is_some() || !response {
        parser.set_state(State::Head);
        return message_complete(rt, parser);
    } else {
        parser.set_state(State::BodyEof);
    }
    Ok(false)
}

/// Node's `parserOnBody`.
fn on_body(rt: &mut Rt, parser: &HttpParser, chunk: Value) -> PyResult<()> {
    let stream = parser.incoming.get();
    if stream.is_none() || stream.is_undefined() || truthy(rt, stream, &SKIP_PENDING_DATA)? {
        return Ok(());
    }
    if !truthy(rt, stream, &DUMPED)? {
        let pushed = invoke(rt, stream, &super::PUSH, &[chunk])?;
        if !js_truthy(pushed) {
            read_stop(rt, parser.socket.get())?;
        }
    }
    Ok(())
}

/// Node's `parserOnMessageComplete`, after the parser is ready for the next message;
/// whether parsing stops (the message was an upgrade).
fn message_complete(rt: &mut Rt, parser: &HttpParser) -> PyResult<bool> {
    parser.in_message.set(false);
    parser.message_start.set(0.0);
    let stop = parser.upgrade.get();
    if stop || (!parser.keep_alive.get() && parser.response.get()) {
        parser.set_state(State::Dead);
    } else if !parser.keep_alive.get() && !parser.lenient.get() {
        parser.set_state(State::Closed);
    }
    let trailers = parser.trailers.get();
    parser.trailers.set_immediate(Value::UNDEFINED);
    let stream = parser.incoming.get();
    if !stream.is_none() && !stream.is_undefined() && !truthy(rt, stream, &SKIP_PENDING_DATA)? {
        put(rt, stream, &COMPLETE, Value::TRUE)?;
        if !trailers.is_undefined() {
            let count = super::len(rt, trailers)?;
            invoke(rt, stream, &ADD_HEADER_LINES, &[trailers, small(count)])?;
        }
        invoke(rt, stream, &super::PUSH, &[Value::NONE])?;
    }
    read_start(rt, parser.socket.get())?;
    Ok(stop)
}

/// Node's `parser.finish()`: completes a body read until close; the error of a message cut
/// short.
///
/// # Errors
/// What the callbacks throw.
pub(super) fn finish(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let Some(parser) = record(rt, &this) else {
        return Ok(None);
    };
    let state = parser.state();
    parser.set_state(State::Dead);
    let truncated = match state {
        State::BodyEof => {
            message_complete(rt, parser)?;
            false
        }
        State::Dead | State::Closed => false,
        State::Head => {
            let pending = parser.pending.get();
            !pending.is_none() && !pending.is_undefined() && byte_length(rt, pending)? > 0
        }
        _ => true,
    };
    parser.pending.set_immediate(Value::NONE);
    if !truncated {
        return Ok(None);
    }
    let code = crate::js_runtime::new_str(rt, "HPE_INVALID_EOF_STATE")?;
    let reason = crate::js_runtime::new_str(rt, "Invalid EOF state")?;
    helper(rt, "parseError", &[code, reason, small(0)]).map(Some)
}

/// The parser of `socket.parser`, when there is one.
///
/// # Errors
/// What the read throws.
pub(super) fn of_socket(rt: &mut Rt, socket: Value) -> PyResult<Value> {
    if !js_truthy(socket) {
        return Ok(Value::NONE);
    }
    prop(rt, socket, &super::PARSER)
}

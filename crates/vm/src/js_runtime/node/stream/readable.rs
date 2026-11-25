//! `Readable` and `ReadableState`, ported from Node v26's `lib/internal/streams/readable.js`.
//!
//! The readable side runs in two modes. Flowing (`'data'` listeners, `resume`, `pipe`): chunks
//! are emitted as they arrive, or `flow` drains the buffer through `read()`. Paused
//! (`'readable'` and `read(n)`): chunks wait in `state.buffer` until read. `push` returns
//! false once the buffer reaches `highWaterMark`, and `_read` is called again only below it.
//!
//! The x2 hook `_fastDataResume`/`_onFastResume` (sockets and HTTP bodies) starts a paused
//! source reading at once when a `'data'` listener arrives, instead of on the next tick.

use core::cell::Cell;

use abi::Value;
use objects::{PyResult, Rt};

use super::super::{Key, get, is_native, is_nullish, next_tick, number, str_is};
use super::chunk::{self, chunk_length};
use super::{
    AUTO_DESTROY, CLOSE, CLOSE_EMITTED, CLOSED, CONSTRUCTED, DATA, DESTROY, DESTROYED, DESTROYED_KEY, EMIT_CLOSE, END, ERROR,
    ERROR_EMITTED, ERRORED, ERRORED_KEY, FINISH, LISTENER_COUNT, Native, OBJECT_MODE, OBJECT_MODE_KEY, ON, ONCE, PAUSE, PIPE,
    READ, READABLE, READABLE_STATE, REMOVE_LISTENER, RESUME, Record, SIGNAL, Stream, UNPIPE, WRITABLE, WRITABLE_STATE, adopt,
    array_clear, array_get, array_index_of, array_len, array_push, array_remove, array_set, array_unshift, attempt, call,
    default_high_water_mark, destroy, emit, eos, high_water_mark, integer, invoke, legacy, missing_state, preset_events, prop,
    put, stream_error, text, throw_stream_error,
};
use crate::binding::{Slot, This, class_alloc, native};
use crate::js_runtime::ops_helpers::{instance_of, js_strict_eq, js_truthy};
use crate::js_runtime::{arg, call_this, construct, is_callable, vm_of};

const ENDED: u32 = 1 << 9;
const END_EMITTED: u32 = 1 << 10;
const READING: u32 = 1 << 11;
const SYNC: u32 = 1 << 12;
const NEED_READABLE: u32 = 1 << 13;
const EMITTED_READABLE: u32 = 1 << 14;
const READABLE_LISTENING: u32 = 1 << 15;
const RESUME_SCHEDULED: u32 = 1 << 16;
const MULTI_AWAIT_DRAIN: u32 = 1 << 17;
const READING_MORE: u32 = 1 << 18;
const DATA_EMITTED: u32 = 1 << 19;
const DEFAULT_UTF8_ENCODING: u32 = 1 << 20;
const DECODER: u32 = 1 << 21;
const ENCODING: u32 = 1 << 22;
const HAS_FLOWING: u32 = 1 << 23;
const FLOWING: u32 = 1 << 24;
const HAS_PAUSED: u32 = 1 << 25;
const PAUSED: u32 = 1 << 26;
const DATA_LISTENING: u32 = 1 << 27;

/// `state.readable`, which only a duplex without a readable side (or the deprecated setter)
/// sets: unset, `false` or `true`.
const UNSET: u8 = 0;
const NO: u8 = 1;
const YES: u8 = 2;

static READ_METHOD: Key = Key::name("_read");
static DESTROY_METHOD: Key = Key::name("_destroy");
static CONSTRUCT_METHOD: Key = Key::name("_construct");
static CONSTRUCT: Key = Key::name("construct");
static READABLE_OBJECT_MODE: Key = Key::name("readableObjectMode");
static READABLE_HIGH_WATER_MARK: Key = Key::name("readableHighWaterMark");
static EMIT_CLOSE_KEY: Key = Key::name("emitClose");
static AUTO_DESTROY_KEY: Key = Key::name("autoDestroy");
static DEFAULT_ENCODING: Key = Key::name("defaultEncoding");
static ENCODING_KEY: Key = Key::name("encoding");
static END_KEY: Key = Key::name("end");
static WRITE_KEY: Key = Key::name("write");
static HAS_UNPIPED: Key = Key::name("hasUnpiped");
static NEED_DRAIN: Key = Key::name("needDrain");
static WRITABLE_NEED_DRAIN: Key = Key::name("writableNeedDrain");
static ERROR_EMITTED_KEY: Key = Key::name("errorEmitted");
static DRAIN: Key = Key::name("drain");
static ADD: Key = Key::name("add");
static DELETE: Key = Key::name("delete");
static CLEAR: Key = Key::name("clear");
static SIZE: Key = Key::name("size");
static TO_STRING: Key = Key::name("toString");
static FAST_DATA_RESUME: Key = Key::name("_fastDataResume");
static ON_FAST_RESUME: Key = Key::name("_onFastResume");
static ALLOW_HALF_OPEN: Key = Key::name("allowHalfOpen");
static WRITABLE_ENDED: Key = Key::name("writableEnded");
static STDOUT: Key = Key::name("stdout");
static STDERR: Key = Key::name("stderr");
static PROCESS: Key = Key::name("process");
static AUTO_DESTROY_FIELD: Key = Key::name("autoDestroy");
static FINISHED: Key = Key::name("finished");
static HIGH_WATER_MARK: Key = Key::name("highWaterMark");
static LENGTH: Key = Key::name("length");
static BUFFER: Key = Key::name("buffer");
static FLOWING_KEY: Key = Key::name("flowing");
static END_EMITTED_KEY: Key = Key::name("endEmitted");
static DATA_EMITTED_KEY: Key = Key::name("dataEmitted");
static CLOSED_KEY: Key = Key::name("closed");

/// Node's `ReadableState`: the read buffer and the `kState` flags of a readable side.
#[native(module = "stream", name = "ReadableState")]
pub(crate) struct ReadableState {
    bits: Cell<u32>,
    high_water_mark: Cell<f64>,
    length: Cell<f64>,
    buffer_index: Cell<f64>,
    readable: Cell<u8>,
    buffer: Slot,
    pipes: Slot,
    await_drain_writers: Slot,
    errored: Slot,
    default_encoding: Slot,
    decoder: Slot,
    encoding: Slot,
}

impl Record for ReadableState {
    fn bits(&self) -> &Cell<u32> {
        &self.bits
    }

    fn errored_slot(&self) -> &Slot {
        &self.errored
    }
}

/// The flags and fields of a readable side, as Node 26 exposes them on
/// `ReadableState.prototype`.
#[native(js)]
impl ReadableState {
    /// `new ReadableState(options, stream, isDuplex)`.
    #[constructor]
    fn new(rt: &mut Rt, options: Value, _stream: Value, is_duplex: Value) -> PyResult<Self> {
        Self::build(rt, options, js_truthy(is_duplex))
    }

    /// Whether chunks are arbitrary values counted one each.
    #[getter]
    fn object_mode(&self) -> bool {
        self.has(OBJECT_MODE)
    }

    #[setter]
    fn set_object_mode(&self, value: bool) {
        self.assign(OBJECT_MODE, value);
    }

    /// Whether `push(null)` was seen.
    #[getter]
    fn ended(&self) -> bool {
        self.has(ENDED)
    }

    #[setter]
    fn set_ended(&self, value: bool) {
        self.assign(ENDED, value);
    }

    /// Whether `'end'` was emitted.
    #[getter]
    fn end_emitted(&self) -> bool {
        self.has(END_EMITTED)
    }

    #[setter]
    fn set_end_emitted(&self, value: bool) {
        self.assign(END_EMITTED, value);
    }

    /// Whether a `_read` call is waiting for its `push`.
    #[getter]
    fn reading(&self) -> bool {
        self.has(READING)
    }

    #[setter]
    fn set_reading(&self, value: bool) {
        self.assign(READING, value);
    }

    /// Whether `_construct` finished.
    #[getter]
    fn constructed(&self) -> bool {
        self.has(CONSTRUCTED)
    }

    #[setter]
    fn set_constructed(&self, value: bool) {
        self.assign(CONSTRUCTED, value);
    }

    /// Whether a `_read` call is running, so events wait for a later tick.
    #[getter]
    fn sync(&self) -> bool {
        self.has(SYNC)
    }

    #[setter]
    fn set_sync(&self, value: bool) {
        self.assign(SYNC, value);
    }

    /// Whether a `'readable'` event is owed once data arrives.
    #[getter]
    fn need_readable(&self) -> bool {
        self.has(NEED_READABLE)
    }

    #[setter]
    fn set_need_readable(&self, value: bool) {
        self.assign(NEED_READABLE, value);
    }

    /// Whether a `'readable'` event is scheduled.
    #[getter]
    fn emitted_readable(&self) -> bool {
        self.has(EMITTED_READABLE)
    }

    #[setter]
    fn set_emitted_readable(&self, value: bool) {
        self.assign(EMITTED_READABLE, value);
    }

    /// Whether `'readable'` has listeners.
    #[getter]
    fn readable_listening(&self) -> bool {
        self.has(READABLE_LISTENING)
    }

    #[setter]
    fn set_readable_listening(&self, value: bool) {
        self.assign(READABLE_LISTENING, value);
    }

    /// Whether a `resume` is scheduled.
    #[getter]
    fn resume_scheduled(&self) -> bool {
        self.has(RESUME_SCHEDULED)
    }

    #[setter]
    fn set_resume_scheduled(&self, value: bool) {
        self.assign(RESUME_SCHEDULED, value);
    }

    /// Whether `'error'` was emitted.
    #[getter]
    fn error_emitted(&self) -> bool {
        self.has(ERROR_EMITTED)
    }

    #[setter]
    fn set_error_emitted(&self, value: bool) {
        self.assign(ERROR_EMITTED, value);
    }

    /// Whether `destroy` emits `'close'`.
    #[getter]
    fn emit_close(&self) -> bool {
        self.has(EMIT_CLOSE)
    }

    #[setter]
    fn set_emit_close(&self, value: bool) {
        self.assign(EMIT_CLOSE, value);
    }

    /// Whether the stream is destroyed after `'end'`.
    #[getter]
    fn auto_destroy(&self) -> bool {
        self.has(AUTO_DESTROY)
    }

    #[setter]
    fn set_auto_destroy(&self, value: bool) {
        self.assign(AUTO_DESTROY, value);
    }

    /// Whether `destroy` was called.
    #[getter]
    fn destroyed(&self) -> bool {
        self.has(DESTROYED)
    }

    #[setter]
    fn set_destroyed(&self, value: bool) {
        self.assign(DESTROYED, value);
    }

    /// Whether destruction finished.
    #[getter]
    fn closed(&self) -> bool {
        self.has(CLOSED)
    }

    #[setter]
    fn set_closed(&self, value: bool) {
        self.assign(CLOSED, value);
    }

    /// Whether `'close'` was emitted (or would have been).
    #[getter]
    fn close_emitted(&self) -> bool {
        self.has(CLOSE_EMITTED)
    }

    #[setter]
    fn set_close_emitted(&self, value: bool) {
        self.assign(CLOSE_EMITTED, value);
    }

    /// Whether `awaitDrainWriters` is a set of several pipe destinations.
    #[getter]
    fn multi_await_drain(&self) -> bool {
        self.has(MULTI_AWAIT_DRAIN)
    }

    #[setter]
    fn set_multi_await_drain(&self, value: bool) {
        self.assign(MULTI_AWAIT_DRAIN, value);
    }

    /// Whether a `maybeReadMore` is scheduled.
    #[getter]
    fn reading_more(&self) -> bool {
        self.has(READING_MORE)
    }

    #[setter]
    fn set_reading_more(&self, value: bool) {
        self.assign(READING_MORE, value);
    }

    /// Whether `'data'` was ever emitted.
    #[getter]
    fn data_emitted(&self) -> bool {
        self.has(DATA_EMITTED)
    }

    #[setter]
    fn set_data_emitted(&self, value: bool) {
        self.assign(DATA_EMITTED, value);
    }

    /// The error the stream failed with, or `null`.
    #[getter]
    fn errored(&self) -> Value {
        Record::errored(self)
    }

    #[setter]
    fn set_errored(&self, this: This, rt: &mut Rt, value: Value) {
        Record::set_errored(self, rt, this.value(), value);
    }

    /// The encoding strings are pushed in by default.
    #[getter]
    fn default_encoding(&self, rt: &mut Rt) -> PyResult<Value> {
        self.default_encoding_value(rt)
    }

    #[setter]
    fn set_default_encoding(&self, this: This, rt: &mut Rt, value: Value) {
        if str_is(value, "utf8") || str_is(value, "utf-8") {
            self.on(DEFAULT_UTF8_ENCODING);
        } else {
            self.off(DEFAULT_UTF8_ENCODING);
            self.default_encoding.set(rt, this, value);
        }
    }

    /// The `StringDecoder` of `setEncoding`, or `null`.
    #[getter]
    fn decoder(&self) -> Value {
        if self.has(DECODER) { self.decoder.get() } else { Value::NONE }
    }

    #[setter]
    fn set_decoder(&self, this: This, rt: &mut Rt, value: Value) {
        if js_truthy(value) {
            self.decoder.set(rt, this, value);
            self.on(DECODER);
        } else {
            self.off(DECODER);
        }
    }

    /// The encoding of `setEncoding`, or `null`.
    #[getter]
    fn encoding(&self) -> Value {
        self.encoding_value()
    }

    #[setter]
    fn set_encoding(&self, this: This, rt: &mut Rt, value: Value) {
        if js_truthy(value) {
            self.encoding.set(rt, this, value);
            self.on(ENCODING);
        } else {
            self.off(ENCODING);
        }
    }

    /// `true` flowing, `false` paused, `null` neither yet.
    #[getter]
    fn flowing(&self) -> Value {
        self.flowing_value()
    }

    #[setter]
    fn set_flowing(&self, value: Value) {
        self.assign_flowing(value);
    }

    /// The buffer size `push` aims for.
    #[getter]
    fn high_water_mark(&self) -> Value {
        number(self.high_water_mark.get())
    }

    #[setter]
    fn set_high_water_mark(&self, value: f64) {
        self.high_water_mark.set(value);
    }

    /// The buffered chunks (from `bufferIndex` on).
    #[getter]
    fn buffer(&self) -> Value {
        self.buffer.get()
    }

    #[setter]
    fn set_buffer(&self, this: This, rt: &mut Rt, value: Value) {
        self.buffer.set(rt, this, value);
    }

    /// The index of the first buffered chunk in `buffer`.
    #[getter]
    fn buffer_index(&self) -> Value {
        number(self.buffer_index.get())
    }

    #[setter]
    fn set_buffer_index(&self, value: f64) {
        self.buffer_index.set(value);
    }

    /// Bytes (or objects) buffered.
    #[getter]
    fn length(&self) -> Value {
        number(self.length.get())
    }

    #[setter]
    fn set_length(&self, value: f64) {
        self.length.set(value);
    }

    /// The destinations of `pipe`.
    #[getter]
    fn pipes(&self) -> Value {
        self.pipes.get()
    }

    #[setter]
    fn set_pipes(&self, this: This, rt: &mut Rt, value: Value) {
        self.pipes.set(rt, this, value);
    }

    /// The pipe destination (or set of them) whose `'drain'` the source waits for.
    #[getter]
    fn await_drain_writers(&self) -> Value {
        self.await_drain_writers.get()
    }

    #[setter]
    fn set_await_drain_writers(&self, this: This, rt: &mut Rt, value: Value) {
        self.await_drain_writers.set(rt, this, value);
    }

    /// `false` for a duplex without a readable side; `undefined` otherwise.
    #[getter]
    fn readable(&self) -> Value {
        match self.readable.get() {
            NO => Value::FALSE,
            YES => Value::TRUE,
            _ => Value::UNDEFINED,
        }
    }

    #[setter]
    fn set_readable(&self, value: Value) {
        self.readable.set(match value {
            _ if value.is_undefined() => UNSET,
            _ if js_truthy(value) => YES,
            _ => NO,
        });
    }

    /// `pipes.length` (legacy).
    #[getter]
    fn pipes_count(&self, rt: &mut Rt) -> PyResult<Value> {
        array_len(rt, self.pipes.get()).map(|n| number(n as f64))
    }

    /// Whether `pause()` was called last (legacy).
    #[getter]
    fn paused(&self) -> bool {
        self.has(PAUSED)
    }

    #[setter]
    fn set_paused(&self, value: bool) {
        self.on(HAS_PAUSED);
        self.assign(PAUSED, value);
    }
}

impl ReadableState {
    /// Node's `ReadableState(options, stream, isDuplex)`.
    ///
    /// # Errors
    /// `ERR_INVALID_ARG_VALUE` for a bad `highWaterMark`, `ERR_UNKNOWN_ENCODING`; what
    /// reading the options throws.
    pub(super) fn build(rt: &mut Rt, options: Value, is_duplex: bool) -> PyResult<Self> {
        let mut bits = EMIT_CLOSE | AUTO_DESTROY | CONSTRUCTED | SYNC;
        let given = !is_nullish(options);
        if given && js_truthy(prop(rt, options, &OBJECT_MODE_KEY)?) {
            bits |= OBJECT_MODE;
        }
        if is_duplex && given && js_truthy(prop(rt, options, &READABLE_OBJECT_MODE)?) {
            bits |= OBJECT_MODE;
        }
        let high_water_mark = if js_truthy(options) {
            high_water_mark(rt, options, &READABLE_HIGH_WATER_MARK, is_duplex, bits & OBJECT_MODE != 0)?
        } else {
            default_high_water_mark(rt, false)
        };
        let high_water_mark = crate::js_runtime::js_to_number(rt, high_water_mark)?;
        let buffer = objects::list::from_slice(rt, &[])?;
        let pipes = objects::list::from_slice(rt, &[])?;
        if js_truthy(options) && prop(rt, options, &EMIT_CLOSE_KEY)? == Value::FALSE {
            bits &= !EMIT_CLOSE;
        }
        if js_truthy(options) && prop(rt, options, &AUTO_DESTROY_KEY)? == Value::FALSE {
            bits &= !AUTO_DESTROY;
        }
        let requested = if given { prop(rt, options, &DEFAULT_ENCODING)? } else { Value::UNDEFINED };
        let mut default_encoding = Value::UNDEFINED;
        if is_nullish(requested) || str_is(requested, "utf8") || str_is(requested, "utf-8") {
            bits |= DEFAULT_UTF8_ENCODING;
        } else if chunk::is_encoding(rt, requested)? {
            default_encoding = requested;
        } else {
            return Err(throw_stream_error(rt, "errUnknownEncoding", &[requested]));
        }
        let mut decoder = Value::UNDEFINED;
        let mut encoding = Value::UNDEFINED;
        if given {
            let requested = prop(rt, options, &ENCODING_KEY)?;
            if js_truthy(requested) {
                decoder = stream_error(rt, "stringDecoder", &[requested])?;
                if js_truthy(decoder) {
                    bits |= DECODER;
                }
                encoding = requested;
                bits |= ENCODING;
            }
        }
        Ok(Self {
            bits: Cell::new(bits),
            high_water_mark: Cell::new(high_water_mark),
            length: Cell::new(0.0),
            buffer_index: Cell::new(0.0),
            readable: Cell::new(UNSET),
            buffer: Slot::new(buffer),
            pipes: Slot::new(pipes),
            await_drain_writers: Slot::new(Value::NONE),
            errored: Slot::new(Value::UNDEFINED),
            default_encoding: Slot::new(default_encoding),
            decoder: Slot::new(decoder),
            encoding: Slot::new(encoding),
        })
    }

    /// Sets or clears `bit`.
    fn assign(&self, bit: u32, value: bool) {
        if value { self.on(bit) } else { self.off(bit) }
    }

    /// The `defaultEncoding` getter.
    fn default_encoding_value(&self, rt: &mut Rt) -> PyResult<Value> {
        if self.has(DEFAULT_UTF8_ENCODING) { text(rt, "utf8") } else { Ok(self.default_encoding.get()) }
    }

    /// The `encoding` getter.
    fn encoding_value(&self) -> Value {
        if self.has(ENCODING) { self.encoding.get() } else { Value::NONE }
    }

    /// The `flowing` getter.
    fn flowing_value(&self) -> Value {
        if self.has(HAS_FLOWING) { Value::from_bool(self.has(FLOWING)) } else { Value::NONE }
    }

    /// The `flowing` setter.
    fn assign_flowing(&self, value: Value) {
        if is_nullish(value) {
            self.off(HAS_FLOWING | FLOWING);
        } else if js_truthy(value) {
            self.on(HAS_FLOWING | FLOWING);
        } else {
            self.on(HAS_FLOWING);
            self.off(FLOWING);
        }
    }

    /// `state.readable !== false`.
    fn readable_side(&self) -> bool {
        self.readable.get() != NO
    }

    /// Node's `canPushMore`.
    fn can_push_more(&self) -> bool {
        !self.has(ENDED) && (self.length.get() < self.high_water_mark.get() || self.length.get() == 0.0)
    }

    /// The `awaitDrainWriters` clear `addChunk` and `read` do once data moves.
    fn clear_await_drain(&self, rt: &mut Rt) -> PyResult<()> {
        if self.has(MULTI_AWAIT_DRAIN) {
            call(rt, self.await_drain_writers.get(), &CLEAR, &[]).map(drop)
        } else {
            self.await_drain_writers.set_immediate(Value::NONE);
            Ok(())
        }
    }
}

/// `undestroy` of the readable side.
pub(super) fn undestroy(state: &ReadableState) {
    state.on(CONSTRUCTED);
    state.off(CLOSED | CLOSE_EMITTED | DESTROYED | ERRORED | ERROR_EMITTED | READING);
    let ended = !state.readable_side();
    state.assign(ENDED, ended);
    state.assign(END_EMITTED, ended);
}

/// Duplex `readable: false`: no readable side.
pub(super) fn disable(state: &ReadableState) {
    state.readable.set(NO);
    state.on(ENDED | END_EMITTED);
}

/// Transform's `this._readableState.sync = false`.
pub(super) fn clear_sync(state: &ReadableState) {
    state.off(SYNC);
}

/// What the end-of-stream checks read of a readable side.
pub(super) struct Ends {
    /// `endEmitted`.
    pub(super) end_emitted: bool,
    /// `ended`.
    pub(super) ended: bool,
    /// `readable === false`.
    pub(super) disabled: bool,
}

/// `(state.length, state.highWaterMark)`.
pub(super) fn levels(state: &ReadableState) -> (f64, f64) {
    (state.length.get(), state.high_water_mark.get())
}

/// The end flags of a readable state record.
pub(super) fn ends(state: &ReadableState) -> Ends {
    Ends { end_emitted: state.has(END_EMITTED), ended: state.has(ENDED), disabled: !state.readable_side() }
}

/// A new `ReadableState` for `stream`.
///
/// # Errors
/// As [`ReadableState::build`].
pub(super) fn new_state(rt: &mut Rt, options: Value, is_duplex: bool) -> PyResult<Value> {
    let data = ReadableState::build(rt, options, is_duplex)?;
    let class = ReadableState::JS.install(vm_of(rt))?;
    class_alloc(rt, class, data)
}

/// `stream._readableState`.
fn state_of(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    prop(rt, stream, &READABLE_STATE)
}

/// The record a `_readableState` value must be.
fn require<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a ReadableState> {
    match objects::native::get::<ReadableState>(value) {
        Some(state) => Ok(state),
        None => Err(missing_state(rt, *value, "_readableState")),
    }
}

/// Node's `Readable`.
pub(crate) struct Readable;

#[native(js, open, module = "stream", extends = Stream, fields = ["_events", "_readableState", "_read", "_destroy", "_construct", "_eventsCount", "_maxListeners"])]
impl Readable {
    /// `new Readable(options)`, `Readable.call(this, options)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        let class = Self::JS.install(vm_of(rt))?;
        if !instance_of(rt, this.value(), class)? {
            return construct(rt, class, &[options]);
        }
        init(rt, this.value(), options)?;
        Ok(Value::UNDEFINED)
    }

    /// Destroys the stream (`destroyImpl.destroy`).
    fn destroy(this: This, rt: &mut Rt, error: Value, callback: Value) -> PyResult<This> {
        destroy::destroy(rt, this.value(), error, callback)?;
        Ok(this)
    }

    /// Resets a destroyed stream (`destroyImpl.undestroy`).
    #[native(js = "_undestroy")]
    fn undestroy(this: This, rt: &mut Rt) -> PyResult<()> {
        destroy::undestroy(rt, this.value())
    }

    /// The default `_destroy`: `cb(err)`.
    #[native(js = "_destroy")]
    fn destroy_default(this: This, rt: &mut Rt, error: Value, callback: Value) -> PyResult<()> {
        let _ = this;
        invoke(rt, callback, &[error]).map(drop)
    }

    /// Adds a chunk to the buffer (`null` ends the stream); whether more is wanted.
    fn push(this: This, rt: &mut Rt, chunk: Value, encoding: Value) -> PyResult<bool> {
        push(rt, this.value(), chunk, encoding)
    }

    /// Puts a chunk back at the front of the buffer.
    fn unshift(this: This, rt: &mut Rt, chunk: Value, encoding: Value) -> PyResult<bool> {
        unshift(rt, this.value(), chunk, encoding)
    }

    /// Whether `pause()` was called last, or the stream is paused without a `resume`.
    fn is_paused(this: This, rt: &mut Rt) -> PyResult<bool> {
        let sv = state_of(rt, this.value())?;
        let state = require(rt, &sv)?;
        Ok(state.has(PAUSED) || state.bits.get() & (HAS_FLOWING | FLOWING) == HAS_FLOWING)
    }

    /// Decodes the chunks as strings in `encoding` from now on.
    fn set_encoding(this: This, rt: &mut Rt, encoding: Value) -> PyResult<This> {
        set_encoding(rt, this.value(), encoding)?;
        Ok(this)
    }

    /// Takes `n` bytes (or the next chunk) from the buffer, or `null`.
    fn read(this: This, rt: &mut Rt, n: Value) -> PyResult<Value> {
        read(rt, this.value(), n)
    }

    /// The default `_read`: `ERR_METHOD_NOT_IMPLEMENTED`.
    #[native(js = "_read")]
    fn read_default(this: This, rt: &mut Rt, n: Value) -> PyResult<()> {
        let _ = (this, n);
        let method = text(rt, "_read()")?;
        Err(throw_stream_error(rt, "errNotImplemented", &[method]))
    }

    /// Writes the chunks to `dest` as they come, with backpressure; returns `dest`.
    fn pipe(this: This, rt: &mut Rt, dest: Value, options: Value) -> PyResult<Value> {
        pipe(rt, this.value(), dest, options)
    }

    /// Stops piping to `dest` (to every destination without one).
    fn unpipe(this: This, rt: &mut Rt, dest: Value) -> PyResult<This> {
        unpipe(rt, this.value(), dest)?;
        Ok(this)
    }

    /// `EventEmitter`'s `on`, starting the flow for `'data'` and readiness for `'readable'`.
    #[native(alias = "addListener")]
    fn on(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<Value> {
        on(rt, this.value(), event, listener)
    }

    /// `EventEmitter`'s `removeListener`, updating the listening flags.
    #[native(alias = "off")]
    fn remove_listener(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<Value> {
        let stream = this.value();
        let sv = state_of(rt, stream)?;
        let method = legacy::prototype_method(rt, &REMOVE_LISTENER)?;
        let result = call_this(rt, method, stream, &[event, listener])?;
        if str_is(event, "readable") {
            let tick = UPDATE_READABLE_LISTENING.get(rt)?;
            next_tick(rt, tick, &[stream])?;
        } else if str_is(event, "data") && listener_count(rt, stream, &DATA)? == 0.0 {
            require(rt, &sv)?.off(DATA_LISTENING);
        }
        Ok(result)
    }

    /// `EventEmitter`'s `removeAllListeners`, updating the listening flags.
    fn remove_all_listeners(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        let stream = this.value();
        let method = legacy::prototype_method(rt, &super::REMOVE_ALL_LISTENERS)?;
        let result = call_this(rt, method, stream, args)?;
        let event = arg(args, 0);
        if event.is_undefined() || str_is(event, "readable") {
            let tick = UPDATE_READABLE_LISTENING.get(rt)?;
            next_tick(rt, tick, &[stream])?;
        }
        Ok(result)
    }

    /// Switches to flowing mode.
    fn resume(this: This, rt: &mut Rt) -> PyResult<This> {
        resume(rt, this.value())?;
        Ok(this)
    }

    /// Switches out of flowing mode.
    fn pause(this: This, rt: &mut Rt) -> PyResult<This> {
        let stream = this.value();
        let sv = state_of(rt, stream)?;
        let state = require(rt, &sv)?;
        if state.has(DESTROYED) {
            return Ok(this);
        }
        if state.bits.get() & (HAS_FLOWING | FLOWING) != HAS_FLOWING {
            state.on(HAS_FLOWING);
            state.off(FLOWING);
            emit(rt, stream, &PAUSE, &[])?;
        }
        state.on(HAS_PAUSED | PAUSED);
        Ok(this)
    }

    /// Whether the stream can still be read.
    #[getter]
    fn readable(this: This, rt: &mut Rt) -> PyResult<bool> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<ReadableState>(&sv) {
            return Ok(state.readable_side() && !state.has(DESTROYED | ERROR_EMITTED | END_EMITTED));
        }
        if !js_truthy(sv) {
            return Ok(false);
        }
        Ok(prop(rt, sv, &READABLE)? != Value::FALSE
            && !js_truthy(prop(rt, sv, &DESTROYED_KEY)?)
            && !js_truthy(prop(rt, sv, &ERROR_EMITTED_KEY)?)
            && !js_truthy(prop(rt, sv, &END_EMITTED_KEY)?))
    }

    #[setter]
    fn set_readable(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<ReadableState>(&sv) {
            state.readable.set(if js_truthy(value) { YES } else { NO });
        } else if js_truthy(sv) {
            put(rt, sv, &READABLE, Value::from_bool(js_truthy(value)))?;
        }
        Ok(())
    }

    /// Whether `'data'` was ever emitted.
    #[getter]
    fn readable_did_read(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &DATA_EMITTED_KEY, None, |state| Value::from_bool(state.has(DATA_EMITTED)))
    }

    /// Whether the stream was destroyed or errored before `'end'`.
    #[getter]
    fn readable_aborted(this: This, rt: &mut Rt) -> PyResult<bool> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<ReadableState>(&sv) {
            return Ok(state.readable_side() && state.has(DESTROYED | ERRORED) && !state.has(END_EMITTED));
        }
        Ok(prop(rt, sv, &READABLE)? != Value::FALSE
            && (js_truthy(prop(rt, sv, &DESTROYED_KEY)?) || js_truthy(prop(rt, sv, &ERRORED_KEY)?))
            && !js_truthy(prop(rt, sv, &END_EMITTED_KEY)?))
    }

    /// `highWaterMark` of the readable side.
    #[getter]
    fn readable_high_water_mark(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &HIGH_WATER_MARK, None, |state| number(state.high_water_mark.get()))
    }

    /// The buffered chunks.
    #[getter]
    fn readable_buffer(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &BUFFER, Some(Value::UNDEFINED), |state| state.buffer.get())
    }

    /// `state.flowing`.
    #[getter]
    fn readable_flowing(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &FLOWING_KEY, None, ReadableState::flowing_value)
    }

    #[setter]
    fn set_readable_flowing(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<ReadableState>(&sv) {
            state.assign_flowing(value);
        } else if js_truthy(sv) {
            put(rt, sv, &FLOWING_KEY, value)?;
        }
        Ok(())
    }

    /// Bytes (or objects) buffered.
    #[getter]
    fn readable_length(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &LENGTH, None, |state| number(state.length.get()))
    }

    /// `state.objectMode`.
    #[getter]
    fn readable_object_mode(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &OBJECT_MODE_KEY, Some(Value::FALSE), |state| Value::from_bool(state.has(OBJECT_MODE)))
    }

    /// `state.encoding`.
    #[getter]
    fn readable_encoding(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &ENCODING_KEY, Some(Value::NONE), ReadableState::encoding_value)
    }

    /// `state.errored`.
    #[getter]
    fn errored(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &ERRORED_KEY, Some(Value::NONE), |state| Record::errored(state))
    }

    /// `state.closed`.
    #[getter]
    fn closed(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &CLOSED_KEY, Some(Value::FALSE), |state| Value::from_bool(state.has(CLOSED)))
    }

    /// `state.destroyed`.
    #[getter]
    fn destroyed(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &DESTROYED_KEY, Some(Value::FALSE), |state| Value::from_bool(state.has(DESTROYED)))
    }

    #[setter]
    fn set_destroyed(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<ReadableState>(&sv) {
            state.assign(DESTROYED, js_truthy(value));
        } else if js_truthy(sv) {
            put(rt, sv, &DESTROYED_KEY, value)?;
        }
        Ok(())
    }

    /// Whether `'end'` was emitted.
    #[getter]
    fn readable_ended(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &END_EMITTED_KEY, Some(Value::FALSE), |state| Value::from_bool(state.has(END_EMITTED)))
    }

    /// `Readable.ReadableState` and the `captureRejectionSymbol` method.
    #[native(setup)]
    fn setup(rt: &mut Rt, class: Value, prototype: Value) -> PyResult<()> {
        let state = ReadableState::JS.install(vm_of(rt))?;
        super::define_data(rt, class, "ReadableState", state)?;
        destroy::define_capture_rejection(rt, prototype)
    }
}

/// A `Readable` accessor that mirrors a state field: the record's field, the property `key`
/// of another state object, or `absent` (when given) without a state.
fn mirror(rt: &mut Rt, stream: Value, key: &'static Key, absent: Option<Value>, field: impl Fn(&ReadableState) -> Value) -> PyResult<Value> {
    let sv = state_of(rt, stream)?;
    if let Some(state) = objects::native::get::<ReadableState>(&sv) {
        return Ok(field(state));
    }
    match absent {
        Some(absent) if !js_truthy(sv) => Ok(absent),
        Some(_) if is_nullish(sv) => Ok(Value::UNDEFINED),
        _ => prop(rt, sv, key),
    }
}

/// Node's `Readable(options)` on an instance.
///
/// # Errors
/// What building the state, reading the options or a `signal` throws.
fn init(rt: &mut Rt, stream: Value, options: Value) -> PyResult<()> {
    static EVENTS_TEMPLATE: crate::registry::StateKey = crate::registry::StateKey::new("js.node.stream.readableEvents");
    preset_events(rt, stream, &EVENTS_TEMPLATE, &[&CLOSE, &ERROR, &DATA, &END, &READABLE])?;
    let state = new_state(rt, options, false)?;
    put(rt, stream, &READABLE_STATE, state)?;
    if js_truthy(options) {
        adopt(rt, stream, options, &[(&READ, &READ_METHOD), (&DESTROY, &DESTROY_METHOD), (&CONSTRUCT, &CONSTRUCT_METHOD)])?;
        let signal = prop(rt, options, &SIGNAL)?;
        if js_truthy(signal) {
            eos::add_abort_signal_checked(rt, signal, stream)?;
        }
    }
    legacy::init(rt, stream, options)?;
    destroy::construct_with_hook(rt, stream)
}

/// `listenerCount(event)` as a number.
fn listener_count(rt: &mut Rt, stream: Value, event: &'static Key) -> PyResult<f64> {
    let event = event.get(rt)?;
    let count = call(rt, stream, &LISTENER_COUNT, &[event])?;
    crate::js_runtime::js_to_number(rt, count)
}

/// `kOnConstructed` of the readable side.
///
/// # Errors
/// What scheduling throws.
pub(super) fn on_constructed(rt: &mut Rt, stream: Value, sv: Value) -> PyResult<()> {
    let Some(state) = objects::native::get::<ReadableState>(&sv) else {
        return Ok(());
    };
    if state.has(NEED_READABLE) {
        maybe_read_more(rt, stream, sv, state)?;
    }
    Ok(())
}

/// `Readable.prototype.push`.
///
/// # Errors
/// What `Buffer.from`, a decoder or a listener throws.
pub(super) fn push(rt: &mut Rt, stream: Value, chunk: Value, encoding: Value) -> PyResult<bool> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    if state.has(OBJECT_MODE) {
        push_object(rt, stream, sv, state, chunk, encoding)
    } else {
        push_bytes(rt, stream, sv, state, chunk, encoding)
    }
}

/// `readableAddChunkPushByteMode`.
fn push_bytes(rt: &mut Rt, stream: Value, sv: Value, state: &ReadableState, mut chunk: Value, mut encoding: Value) -> PyResult<bool> {
    if chunk.is_none() {
        state.off(READING);
        on_eof_chunk(rt, stream, state)?;
        return Ok(false);
    }
    if chunk.is_str() {
        if !js_truthy(encoding) {
            encoding = state.default_encoding_value(rt)?;
        }
        if !js_strict_eq(state.encoding_value(), encoding) {
            chunk = chunk::from_string(rt, chunk, encoding)?;
            encoding = Value::UNDEFINED;
        }
    } else if chunk::is_buffer(rt, chunk)? {
        encoding = Value::UNDEFINED;
    } else if chunk::is_view(chunk) {
        chunk = chunk::view_to_buffer(rt, chunk)?;
        encoding = Value::UNDEFINED;
    } else if !chunk.is_undefined() {
        let error = stream_error(rt, "errInvalidChunk", &[chunk])?;
        destroy::error_or_destroy_impl(rt, stream, error, false)?;
        return Ok(false);
    }
    if !js_truthy(chunk) || chunk_length(rt, chunk)? <= 0.0 {
        state.off(READING);
        maybe_read_more(rt, stream, sv, state)?;
        return Ok(state.can_push_more());
    }
    if state.has(ENDED) {
        let error = stream_error(rt, "errPushAfterEof", &[])?;
        destroy::error_or_destroy_impl(rt, stream, error, false)?;
        return Ok(false);
    }
    if state.has(DESTROYED | ERRORED) {
        return Ok(false);
    }
    state.off(READING);
    if state.has(DECODER) && !js_truthy(encoding) {
        chunk = call(rt, state.decoder.get(), &WRITE_KEY, &[chunk])?;
        if chunk_length(rt, chunk)? == 0.0 {
            maybe_read_more(rt, stream, sv, state)?;
            return Ok(state.can_push_more());
        }
    }
    add_chunk(rt, stream, sv, state, chunk, false)?;
    Ok(state.can_push_more())
}

/// `readableAddChunkPushObjectMode`.
fn push_object(rt: &mut Rt, stream: Value, sv: Value, state: &ReadableState, mut chunk: Value, encoding: Value) -> PyResult<bool> {
    if chunk.is_none() {
        state.off(READING);
        on_eof_chunk(rt, stream, state)?;
        return Ok(false);
    }
    if state.has(ENDED) {
        let error = stream_error(rt, "errPushAfterEof", &[])?;
        destroy::error_or_destroy_impl(rt, stream, error, false)?;
        return Ok(false);
    }
    if state.has(DESTROYED | ERRORED) {
        return Ok(false);
    }
    state.off(READING);
    if state.has(DECODER) && !js_truthy(encoding) {
        chunk = call(rt, state.decoder.get(), &WRITE_KEY, &[chunk])?;
    }
    add_chunk(rt, stream, sv, state, chunk, false)?;
    Ok(state.can_push_more())
}

/// `Readable.prototype.unshift`.
fn unshift(rt: &mut Rt, stream: Value, mut chunk: Value, mut encoding: Value) -> PyResult<bool> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    if chunk.is_none() {
        state.off(READING);
        on_eof_chunk(rt, stream, state)?;
        return Ok(false);
    }
    if !state.has(OBJECT_MODE) {
        if chunk.is_str() {
            if !js_truthy(encoding) {
                encoding = state.default_encoding_value(rt)?;
            }
            let current = state.encoding_value();
            if !js_strict_eq(current, encoding) {
                chunk = chunk::from_string(rt, chunk, encoding)?;
                if js_truthy(current) {
                    chunk = call(rt, chunk, &TO_STRING, &[current])?;
                }
            }
        } else if chunk::is_view(chunk) {
            chunk = chunk::view_to_buffer(rt, chunk)?;
        } else if !chunk.is_undefined() && !chunk::is_buffer(rt, chunk)? {
            let error = stream_error(rt, "errInvalidChunk", &[chunk])?;
            destroy::error_or_destroy_impl(rt, stream, error, false)?;
            return Ok(false);
        }
        if !(js_truthy(chunk) && chunk_length(rt, chunk)? > 0.0) {
            return Ok(state.can_push_more());
        }
    }
    if state.has(END_EMITTED) {
        let error = stream_error(rt, "errUnshiftAfterEnd", &[])?;
        destroy::error_or_destroy_impl(rt, stream, error, false)?;
    } else if state.has(DESTROYED | ERRORED) {
        return Ok(false);
    } else {
        add_chunk(rt, stream, sv, state, chunk, true)?;
    }
    Ok(state.can_push_more())
}

/// Node's `addChunk`: emits the chunk at once when flowing with nothing buffered, buffers it
/// otherwise.
fn add_chunk(rt: &mut Rt, stream: Value, sv: Value, state: &ReadableState, chunk: Value, front: bool) -> PyResult<()> {
    if state.bits.get() & (FLOWING | SYNC | DATA_LISTENING) == FLOWING | DATA_LISTENING && state.length.get() == 0.0 {
        state.clear_await_drain(rt)?;
        state.on(DATA_EMITTED);
        emit(rt, stream, &DATA, &[chunk])?;
    } else {
        let size = if state.has(OBJECT_MODE) { 1.0 } else { chunk_length(rt, chunk)? };
        state.length.set(state.length.get() + size);
        let buffer = state.buffer.get();
        if !front {
            array_push(rt, buffer, chunk)?;
        } else if state.buffer_index.get() > 0.0 {
            let index = state.buffer_index.get() - 1.0;
            state.buffer_index.set(index);
            array_set(rt, buffer, index as usize, chunk)?;
        } else {
            array_unshift(rt, buffer, chunk)?;
        }
        if state.has(NEED_READABLE) {
            emit_readable(rt, stream)?;
        }
    }
    maybe_read_more(rt, stream, sv, state)
}

/// `Readable.prototype.setEncoding`.
fn set_encoding(rt: &mut Rt, stream: Value, encoding: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    let decoder = stream_error(rt, "stringDecoder", &[encoding])?;
    let owner = This::new(sv);
    state.decoder.set(rt, owner, decoder);
    state.on(DECODER);
    let name = prop(rt, decoder, &ENCODING_KEY)?;
    if js_truthy(name) {
        state.encoding.set(rt, owner, name);
        state.on(ENCODING);
    } else {
        state.off(ENCODING);
    }
    let buffer = state.buffer.get();
    let mut content = text(rt, "")?;
    let count = array_len(rt, buffer)?;
    for index in state.buffer_index.get() as usize..count {
        let data = array_get(rt, buffer, index)?;
        let decoded = call(rt, decoder, &WRITE_KEY, &[data])?;
        content = chunk::concat(rt, content, decoded)?;
    }
    array_clear(rt, buffer)?;
    state.buffer_index.set(0.0);
    let size = chunk_length(rt, content)?;
    if size != 0.0 {
        array_push(rt, buffer, content)?;
    }
    state.length.set(size);
    Ok(())
}

/// The largest `highWaterMark` `read(n)` raises to.
const MAX_HWM: f64 = 1_073_741_824.0;

/// Node's `computeNewHighWaterMark`: the next power of two from `n`.
fn new_high_water_mark(rt: &mut Rt, n: f64) -> PyResult<f64> {
    if n > MAX_HWM {
        let n = number(n);
        return Err(throw_stream_error(rt, "errHwmRange", &[n]));
    }
    Ok(f64::from((n as u32).max(1).next_power_of_two()))
}

/// Node's `howMuchToRead`.
fn how_much_to_read(rt: &mut Rt, n: f64, state: &ReadableState) -> PyResult<f64> {
    let length = state.length.get();
    if n <= 0.0 || (length == 0.0 && state.has(ENDED)) {
        return Ok(0.0);
    }
    if state.has(OBJECT_MODE) {
        return Ok(1.0);
    }
    if n.is_nan() {
        if length != 0.0 && (!state.has(DECODER) || state.has(FLOWING)) {
            let first = array_get(rt, state.buffer.get(), state.buffer_index.get() as usize)?;
            return chunk_length(rt, first);
        }
        return Ok(length);
    }
    if n <= length {
        return Ok(n);
    }
    Ok(if state.has(ENDED) { length } else { 0.0 })
}

/// `read(n)`'s `n`: `NaN` for `undefined`, `parseInt(n, 10)` for a non-integer.
fn read_size(rt: &mut Rt, n: Value) -> PyResult<f64> {
    if n.is_undefined() {
        return Ok(f64::NAN);
    }
    if let Some(n) = integer(n) {
        return Ok(n);
    }
    let parsed = stream_error(rt, "parseDecimal", &[n])?;
    crate::js_runtime::js_to_number(rt, parsed)
}

/// `Readable.prototype.read`.
///
/// # Errors
/// What `_read`, a listener or building the result throws.
pub(super) fn read(rt: &mut Rt, stream: Value, n: Value) -> PyResult<Value> {
    let mut n = read_size(rt, n)?;
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    let original = n;
    if n > state.high_water_mark.get() {
        state.high_water_mark.set(new_high_water_mark(rt, n)?);
    }
    if n != 0.0 {
        state.off(EMITTED_READABLE);
    }
    let hwm = state.high_water_mark.get();
    let length = state.length.get();
    if n == 0.0
        && state.has(NEED_READABLE)
        && ((if hwm != 0.0 { length >= hwm } else { length > 0.0 }) || state.has(ENDED))
    {
        if length == 0.0 && state.has(ENDED) {
            end_readable(rt, stream)?;
        } else {
            emit_readable(rt, stream)?;
        }
        return Ok(Value::NONE);
    }
    n = how_much_to_read(rt, n, state)?;
    if n == 0.0 && state.has(ENDED) {
        if state.length.get() == 0.0 {
            end_readable(rt, stream)?;
        }
        return Ok(Value::NONE);
    }
    let length = state.length.get();
    let do_read = state.has(NEED_READABLE) || length == 0.0 || length - n < state.high_water_mark.get();
    if do_read && state.bits.get() & (READING | ENDED | DESTROYED | ERRORED | CONSTRUCTED) == CONSTRUCTED {
        state.on(READING | SYNC);
        if state.length.get() == 0.0 {
            state.on(NEED_READABLE);
        }
        let mark = number(state.high_water_mark.get());
        if let Err(error) = attempt(rt, |rt| call(rt, stream, &READ_METHOD, &[mark]))? {
            destroy::error_or_destroy_impl(rt, stream, error, false)?;
        }
        state.off(SYNC);
        if !state.has(READING) {
            n = how_much_to_read(rt, original, state)?;
        }
    }
    let result = if n > 0.0 { take_buffered(rt, n, state)? } else { Value::NONE };
    if result.is_none() {
        if state.length.get() <= state.high_water_mark.get() {
            state.on(NEED_READABLE);
        }
        n = 0.0;
    } else {
        state.length.set(state.length.get() - n);
        state.clear_await_drain(rt)?;
    }
    if state.length.get() == 0.0 {
        if !state.has(ENDED) {
            state.on(NEED_READABLE);
        }
        if original != n && state.has(ENDED) {
            end_readable(rt, stream)?;
        }
    }
    if !result.is_none() && !state.has(ERROR_EMITTED | CLOSE_EMITTED) {
        state.on(DATA_EMITTED);
        emit(rt, stream, &DATA, &[result])?;
    }
    Ok(result)
}

/// `stream.read(n)` through the property, running the native `read` directly when the
/// stream has it.
fn call_read(rt: &mut Rt, stream: Value, n: Option<Value>) -> PyResult<Value> {
    static DEF: std::sync::LazyLock<&'static objects::MethodDef> = std::sync::LazyLock::new(|| super::member(Readable::JS, "read"));
    let key = READ.get(rt)?;
    let method = get(rt, stream, key)?;
    if is_native(method, *DEF) {
        return read(rt, stream, n.unwrap_or(Value::UNDEFINED));
    }
    if !is_callable(rt, method) {
        return Err(super::super::not_a_function(rt, key));
    }
    match n {
        Some(n) => call_this(rt, method, stream, &[n]),
        None => call_this(rt, method, stream, &[]),
    }
}

/// Node's `fromList`: takes `n` bytes (characters, or one object) from the buffer.
fn take_buffered(rt: &mut Rt, mut n: f64, state: &ReadableState) -> PyResult<Value> {
    let total = state.length.get();
    if total == 0.0 {
        return Ok(Value::NONE);
    }
    let buffer = state.buffer.get();
    let mut index = state.buffer_index.get() as usize;
    let count = array_len(rt, buffer)?;
    let result;
    if state.has(OBJECT_MODE) {
        result = array_get(rt, buffer, index)?;
        array_set(rt, buffer, index, Value::NONE)?;
        index += 1;
    } else if n == 0.0 || n.is_nan() || n >= total {
        if state.has(DECODER) {
            let mut joined = text(rt, "")?;
            while index < count {
                let part = array_get(rt, buffer, index)?;
                joined = chunk::concat(rt, joined, part)?;
                array_set(rt, buffer, index, Value::NONE)?;
                index += 1;
            }
            result = joined;
        } else if count - index == 0 {
            result = chunk::alloc_unsafe(rt, 0.0)?;
        } else if count - index == 1 {
            result = array_get(rt, buffer, index)?;
            array_set(rt, buffer, index, Value::NONE)?;
            index += 1;
        } else {
            let joined = chunk::alloc_unsafe(rt, total)?;
            let mut offset = 0;
            while index < count {
                let part = array_get(rt, buffer, index)?;
                offset += chunk::copy_into(joined, offset, part);
                array_set(rt, buffer, index, Value::NONE)?;
                index += 1;
            }
            result = joined;
        }
    } else {
        let first = array_get(rt, buffer, index)?;
        let first_length = chunk_length(rt, first)?;
        if n < first_length {
            result = chunk::slice(rt, first, 0.0, Some(n))?;
            let rest = chunk::slice(rt, first, n, None)?;
            array_set(rt, buffer, index, rest)?;
        } else if n == first_length {
            result = first;
            array_set(rt, buffer, index, Value::NONE)?;
            index += 1;
        } else if state.has(DECODER) {
            let mut joined = text(rt, "")?;
            while index < count {
                let part = array_get(rt, buffer, index)?;
                let size = chunk_length(rt, part)?;
                if n > size {
                    joined = chunk::concat(rt, joined, part)?;
                    n -= size;
                    array_set(rt, buffer, index, Value::NONE)?;
                    index += 1;
                    continue;
                }
                if n == size {
                    joined = chunk::concat(rt, joined, part)?;
                    array_set(rt, buffer, index, Value::NONE)?;
                    index += 1;
                } else {
                    let head = chunk::slice(rt, part, 0.0, Some(n))?;
                    joined = chunk::concat(rt, joined, head)?;
                    let rest = chunk::slice(rt, part, n, None)?;
                    array_set(rt, buffer, index, rest)?;
                }
                break;
            }
            result = joined;
        } else {
            let joined = chunk::alloc_unsafe(rt, n)?;
            let wanted = n;
            while index < count {
                let part = array_get(rt, buffer, index)?;
                let size = chunk_length(rt, part)?;
                let offset = (wanted - n) as usize;
                chunk::copy_into(joined, offset, part);
                if n > size {
                    n -= size;
                    array_set(rt, buffer, index, Value::NONE)?;
                    index += 1;
                    continue;
                }
                if n == size {
                    array_set(rt, buffer, index, Value::NONE)?;
                    index += 1;
                } else {
                    let rest = chunk::slice(rt, part, n, None)?;
                    array_set(rt, buffer, index, rest)?;
                }
                break;
            }
            result = joined;
        }
    }
    if index == count {
        array_clear(rt, buffer)?;
        state.buffer_index.set(0.0);
    } else if index > 1024 {
        array_remove(rt, buffer, 0, index)?;
        state.buffer_index.set(0.0);
    } else {
        state.buffer_index.set(index as f64);
    }
    Ok(result)
}

/// `Readable._fromList(n, state)` (exposed for tests).
#[native(js = "fromList")]
pub(super) fn from_list(rt: &mut Rt, n: Value, state: Value) -> PyResult<Value> {
    let state_value = state;
    let state = require(rt, &state_value)?;
    let n = crate::js_runtime::js_to_number(rt, n)?;
    take_buffered(rt, n, state)
}

/// Node's `onEofChunk`.
fn on_eof_chunk(rt: &mut Rt, stream: Value, state: &ReadableState) -> PyResult<()> {
    if state.has(ENDED) {
        return Ok(());
    }
    if state.has(DECODER) {
        let rest = call(rt, state.decoder.get(), &END_KEY, &[])?;
        if js_truthy(rest) && chunk_length(rt, rest)? != 0.0 {
            array_push(rt, state.buffer.get(), rest)?;
            let size = if state.has(OBJECT_MODE) { 1.0 } else { chunk_length(rt, rest)? };
            state.length.set(state.length.get() + size);
        }
    }
    state.on(ENDED);
    if state.has(SYNC) {
        emit_readable(rt, stream)
    } else {
        state.off(NEED_READABLE);
        state.on(EMITTED_READABLE);
        emit_readable_now(rt, stream)
    }
}

/// Node's `emitReadable`: schedules a `'readable'` event.
fn emit_readable(rt: &mut Rt, stream: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    state.off(NEED_READABLE);
    if !state.has(EMITTED_READABLE) {
        state.on(EMITTED_READABLE);
        let tick = EMIT_READABLE.get(rt)?;
        next_tick(rt, tick, &[stream])?;
    }
    Ok(())
}

static EMIT_READABLE: Native = Native::new("emitReadable_", emit_readable_tick);

fn emit_readable_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    emit_readable_now(rt, arg(args, 0)).map(|()| Value::UNDEFINED)
}

/// Node's `emitReadable_`.
fn emit_readable_now(rt: &mut Rt, stream: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    if !state.has(DESTROYED | ERRORED) && (state.length.get() != 0.0 || state.has(ENDED)) {
        emit(rt, stream, &READABLE, &[])?;
        state.off(EMITTED_READABLE);
    }
    if !state.has(FLOWING | ENDED) && state.length.get() <= state.high_water_mark.get() {
        state.on(NEED_READABLE);
    }
    flow(rt, stream)
}

/// Node's `maybeReadMore`: schedules reading ahead up to `highWaterMark`.
fn maybe_read_more(rt: &mut Rt, stream: Value, sv: Value, state: &ReadableState) -> PyResult<()> {
    if state.bits.get() & (READING_MORE | READING | CONSTRUCTED) == CONSTRUCTED {
        state.on(READING_MORE);
        let tick = MAYBE_READ_MORE.get(rt)?;
        next_tick(rt, tick, &[stream, sv])?;
    }
    Ok(())
}

static MAYBE_READ_MORE: Native = Native::new("maybeReadMore_", maybe_read_more_tick);

/// Node's `maybeReadMore_`.
fn maybe_read_more_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (stream, sv) = (arg(args, 0), arg(args, 1));
    let state = require(rt, &sv)?;
    let zero = Value::int(0).expect("small");
    while !state.has(READING | ENDED)
        && (state.length.get() < state.high_water_mark.get() || (state.has(FLOWING) && state.length.get() == 0.0))
    {
        let length = state.length.get();
        call_read(rt, stream, Some(zero))?;
        if length == state.length.get() {
            break;
        }
    }
    state.off(READING_MORE);
    Ok(Value::UNDEFINED)
}

/// Node's `flow`: reads while flowing.
fn flow(rt: &mut Rt, stream: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    while state.has(FLOWING) && !call_read(rt, stream, None)?.is_none() {}
    Ok(())
}

/// Node's `endReadable`: schedules `'end'`.
fn end_readable(rt: &mut Rt, stream: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    if !state.has(END_EMITTED) {
        state.on(ENDED);
        let tick = END_READABLE.get(rt)?;
        next_tick(rt, tick, &[sv, stream])?;
    }
    Ok(())
}

static END_READABLE: Native = Native::new("endReadableNT", end_readable_tick);

/// Node's `endReadableNT`.
fn end_readable_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (sv, stream) = (arg(args, 0), arg(args, 1));
    let state = require(rt, &sv)?;
    if state.has(ERRORED | CLOSE_EMITTED | END_EMITTED) || state.length.get() != 0.0 {
        return Ok(Value::UNDEFINED);
    }
    state.on(END_EMITTED);
    emit(rt, stream, &END, &[])?;
    if js_truthy(prop(rt, stream, &WRITABLE)?) && prop(rt, stream, &ALLOW_HALF_OPEN)? == Value::FALSE {
        let tick = END_WRITABLE.get(rt)?;
        next_tick(rt, tick, &[stream])?;
    } else if state.has(AUTO_DESTROY) {
        let wv = prop(rt, stream, &WRITABLE_STATE)?;
        let auto_destroy = match objects::native::get::<super::WritableState>(&wv) {
            Some(w) => super::writable::ready_to_destroy(w),
            None if !js_truthy(wv) => true,
            None => {
                js_truthy(prop(rt, wv, &AUTO_DESTROY_FIELD)?)
                    && (js_truthy(prop(rt, wv, &FINISHED)?) || prop(rt, wv, &WRITABLE)? == Value::FALSE)
            }
        };
        if auto_destroy {
            call(rt, stream, &DESTROY, &[])?;
        }
    }
    Ok(Value::UNDEFINED)
}

static END_WRITABLE: Native = Native::new("endWritableNT", end_writable_tick);

/// Node's `endWritableNT`.
fn end_writable_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let stream = arg(args, 0);
    let writable = js_truthy(prop(rt, stream, &WRITABLE)?)
        && !js_truthy(prop(rt, stream, &WRITABLE_ENDED)?)
        && !js_truthy(prop(rt, stream, &DESTROYED_KEY)?);
    if writable {
        call(rt, stream, &END_KEY, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `Readable.prototype.on`.
fn on(rt: &mut Rt, stream: Value, event: Value, listener: Value) -> PyResult<Value> {
    let method = legacy::prototype_method(rt, &ON)?;
    let result = call_this(rt, method, stream, &[event, listener])?;
    let sv = state_of(rt, stream)?;
    if str_is(event, "data") {
        let state = require(rt, &sv)?;
        state.on(DATA_LISTENING);
        if listener_count(rt, stream, &READABLE)? > 0.0 {
            state.on(READABLE_LISTENING);
        }
        if state.bits.get() & (HAS_FLOWING | FLOWING) != HAS_FLOWING && !fast_resume(rt, stream, state)? {
            call(rt, stream, &RESUME, &[])?;
        }
    } else if str_is(event, "readable") {
        let state = require(rt, &sv)?;
        if !state.has(END_EMITTED | READABLE_LISTENING) {
            state.on(READABLE_LISTENING | NEED_READABLE | HAS_FLOWING);
            state.off(FLOWING | EMITTED_READABLE);
            if state.length.get() != 0.0 {
                emit_readable(rt, stream)?;
            } else if !state.has(READING) {
                let tick = READ_ZERO.get(rt)?;
                next_tick(rt, tick, &[stream])?;
            }
        }
    }
    Ok(result)
}

/// x2's fast start of a socket or HTTP body that gets its first `'data'` listener: when
/// the stream opts in (`_fastDataResume`) and nothing else is pending, `_onFastResume()`
/// starts reading at once and the stream flows without the `resume` tick.
fn fast_resume(rt: &mut Rt, stream: Value, state: &ReadableState) -> PyResult<bool> {
    if prop(rt, stream, &FAST_DATA_RESUME)? != Value::TRUE
        || state.has(FLOWING | READABLE_LISTENING | ENDED)
        || state.length.get() != 0.0
        || listener_count(rt, stream, &RESUME)? != 0.0
    {
        return Ok(false);
    }
    if !js_truthy(call(rt, stream, &ON_FAST_RESUME, &[])?) {
        return Ok(false);
    }
    state.on(HAS_FLOWING | FLOWING | HAS_PAUSED);
    state.off(PAUSED | SYNC);
    Ok(true)
}

static READ_ZERO: Native = Native::new("nReadingNextTick", read_zero_tick);

/// Node's `nReadingNextTick`.
fn read_zero_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let zero = Value::int(0).expect("small");
    call(rt, arg(args, 0), &READ, &[zero])?;
    Ok(Value::UNDEFINED)
}

static UPDATE_READABLE_LISTENING: Native = Native::new("updateReadableListening", update_readable_listening);

/// Node's `updateReadableListening`.
fn update_readable_listening(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let stream = arg(args, 0);
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    let listening = listener_count(rt, stream, &READABLE)? > 0.0;
    state.assign(READABLE_LISTENING, listening);
    if state.bits.get() & (HAS_PAUSED | PAUSED | RESUME_SCHEDULED) == HAS_PAUSED | RESUME_SCHEDULED {
        state.on(HAS_FLOWING | FLOWING);
    } else if state.has(DATA_LISTENING) {
        call(rt, stream, &RESUME, &[])?;
    } else if !state.has(READABLE_LISTENING) {
        state.off(HAS_FLOWING | FLOWING);
    }
    Ok(Value::UNDEFINED)
}

/// `Readable.prototype.resume`.
fn resume(rt: &mut Rt, stream: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    if state.has(DESTROYED) {
        return Ok(());
    }
    if !state.has(FLOWING) {
        state.on(HAS_FLOWING);
        state.assign(FLOWING, !state.has(READABLE_LISTENING));
        if !state.has(RESUME_SCHEDULED) {
            state.on(RESUME_SCHEDULED);
            let tick = RESUME_TICK.get(rt)?;
            next_tick(rt, tick, &[stream, sv])?;
        }
    }
    state.on(HAS_PAUSED);
    state.off(PAUSED);
    Ok(())
}

static RESUME_TICK: Native = Native::new("resume_", resume_tick);

/// Node's `resume_`.
fn resume_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (stream, sv) = (arg(args, 0), arg(args, 1));
    let state = require(rt, &sv)?;
    let zero = Value::int(0).expect("small");
    if !state.has(READING) {
        call_read(rt, stream, Some(zero))?;
    }
    state.off(RESUME_SCHEDULED);
    emit(rt, stream, &RESUME, &[])?;
    flow(rt, stream)?;
    if state.bits.get() & (FLOWING | READING) == FLOWING {
        call_read(rt, stream, Some(zero))?;
    }
    Ok(Value::UNDEFINED)
}

/// What one `pipe` call closes over (Node keeps these in the closures of `pipe`).
#[native(module = "stream", name = "Pipe")]
struct Pipe {
    src: Value,
    dest: Value,
    state: Value,
    cleaned_up: Cell<bool>,
    on_unpipe: Slot,
    on_end: Slot,
    unpipe: Slot,
    on_data: Slot,
    on_error: Slot,
    on_close: Slot,
    on_finish: Slot,
    on_drain: Slot,
}

/// The listeners a `pipe` call adds.
#[native(js)]
impl Pipe {}

/// The pipe record a handler is bound to.
fn pipe_of(record: &Value) -> &Pipe {
    objects::native::get::<Pipe>(record).expect("bound to a pipe record")
}

static PIPE_UNPIPE: Native = Native::new("onunpipe", pipe_on_unpipe).length(2);
static PIPE_END: Native = Native::new("onend", pipe_on_end);
static PIPE_UNPIPE_DEST: Native = Native::new("unpipe", pipe_unpipe);
static PIPE_DATA: Native = Native::new("ondata", pipe_on_data).length(1);
static PIPE_ERROR: Native = Native::new("onerror", pipe_on_error).length(1);
static PIPE_CLOSE: Native = Native::new("onclose", pipe_on_close);
static PIPE_FINISH: Native = Native::new("onfinish", pipe_on_finish);
static PIPE_DRAIN: Native = Native::new("pipeOnDrainFunctionResult", pipe_on_drain);

/// `Readable.prototype.pipe`.
fn pipe(rt: &mut Rt, src: Value, dest: Value, options: Value) -> PyResult<Value> {
    let sv = state_of(rt, src)?;
    let state = require(rt, &sv)?;
    let owner = This::new(sv);
    if array_len(rt, state.pipes.get())? == 1 && !state.has(MULTI_AWAIT_DRAIN) {
        state.on(MULTI_AWAIT_DRAIN);
        let current = state.await_drain_writers.get();
        let items = if js_truthy(current) { objects::list::from_slice(rt, &[current])? } else { objects::list::from_slice(rt, &[])? };
        let set = stream_error(rt, "newSet", &[items])?;
        state.await_drain_writers.set(rt, owner, set);
    }
    array_push(rt, state.pipes.get(), dest)?;
    let do_end = (!js_truthy(options) || prop(rt, options, &END_KEY)? != Value::FALSE) && !is_stdio(rt, dest)?;
    let class = Pipe::JS.install(vm_of(rt))?;
    let record = class_alloc(
        rt,
        class,
        Pipe {
            src,
            dest,
            state: sv,
            cleaned_up: Cell::new(false),
            on_unpipe: Slot::new(Value::UNDEFINED),
            on_end: Slot::new(Value::UNDEFINED),
            unpipe: Slot::new(Value::UNDEFINED),
            on_data: Slot::new(Value::UNDEFINED),
            on_error: Slot::new(Value::UNDEFINED),
            on_close: Slot::new(Value::UNDEFINED),
            on_finish: Slot::new(Value::UNDEFINED),
            on_drain: Slot::new(Value::UNDEFINED),
        },
    )?;
    let handlers = pipe_of(&record);
    let owner = This::new(record);
    for (slot, native) in [
        (&handlers.on_unpipe, &PIPE_UNPIPE),
        (&handlers.on_end, &PIPE_END),
        (&handlers.unpipe, &PIPE_UNPIPE_DEST),
        (&handlers.on_data, &PIPE_DATA),
        (&handlers.on_error, &PIPE_ERROR),
        (&handlers.on_close, &PIPE_CLOSE),
        (&handlers.on_finish, &PIPE_FINISH),
    ] {
        let function = native.bind(rt, record)?;
        slot.set(rt, owner, function);
    }
    let end_fn = if do_end { handlers.on_end.get() } else { handlers.unpipe.get() };
    if state.has(END_EMITTED) {
        next_tick(rt, end_fn, &[])?;
    } else {
        let end = END.get(rt)?;
        call(rt, src, &ONCE, &[end, end_fn])?;
    }
    let event = UNPIPE.get(rt)?;
    call(rt, dest, &ON, &[event, handlers.on_unpipe.get()])?;
    let event = DATA.get(rt)?;
    call(rt, src, &ON, &[event, handlers.on_data.get()])?;
    let event = ERROR.get(rt)?;
    legacy::prepend(rt, dest, event, handlers.on_error.get())?;
    let event = CLOSE.get(rt)?;
    call(rt, dest, &ONCE, &[event, handlers.on_close.get()])?;
    let event = FINISH.get(rt)?;
    call(rt, dest, &ONCE, &[event, handlers.on_finish.get()])?;
    emit(rt, dest, &PIPE, &[src])?;
    if prop(rt, dest, &WRITABLE_NEED_DRAIN)? == Value::TRUE {
        pipe_pause(rt, record)?;
    } else if !state.has(FLOWING) {
        call(rt, src, &RESUME, &[])?;
    }
    Ok(dest)
}

/// `dest === process.stdout || dest === process.stderr`.
fn is_stdio(rt: &mut Rt, dest: Value) -> PyResult<bool> {
    let global = crate::js_runtime::napi_api::global(vm_of(rt))?;
    let process = prop(rt, global, &PROCESS)?;
    if !process.is_heap() {
        return Ok(false);
    }
    Ok(dest == prop(rt, process, &STDOUT)? || dest == prop(rt, process, &STDERR)?)
}

/// `pipe`'s `onunpipe(readable, unpipeInfo)`.
fn pipe_on_unpipe(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let (readable, info) = (arg(args, 0), arg(args, 1));
    if readable == pipe_of(&record).src && js_truthy(info) && prop(rt, info, &HAS_UNPIPED)? == Value::FALSE {
        put(rt, info, &HAS_UNPIPED, Value::TRUE)?;
        pipe_cleanup(rt, record)?;
    }
    Ok(Value::UNDEFINED)
}

/// `pipe`'s `onend`: `dest.end()`.
fn pipe_on_end(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    call(rt, pipe_of(&record).dest, &END_KEY, &[])?;
    Ok(Value::UNDEFINED)
}

/// `pipe`'s `unpipe`: `src.unpipe(dest)`.
fn pipe_unpipe(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let pipe = pipe_of(&record);
    call(rt, pipe.src, &UNPIPE, &[pipe.dest])?;
    Ok(Value::UNDEFINED)
}

/// `pipe`'s `cleanup`: removes every listener the pipe added.
fn pipe_cleanup(rt: &mut Rt, record: Value) -> PyResult<()> {
    let pipe = pipe_of(&record);
    let (src, dest) = (pipe.src, pipe.dest);
    let remove = |rt: &mut Rt, target: Value, event: &'static Key, listener: Value| -> PyResult<()> {
        let event = event.get(rt)?;
        call(rt, target, &REMOVE_LISTENER, &[event, listener]).map(drop)
    };
    remove(rt, dest, &CLOSE, pipe.on_close.get())?;
    remove(rt, dest, &FINISH, pipe.on_finish.get())?;
    let drain = pipe.on_drain.get();
    if js_truthy(drain) {
        remove(rt, dest, &DRAIN, drain)?;
    }
    remove(rt, dest, &ERROR, pipe.on_error.get())?;
    remove(rt, dest, &UNPIPE, pipe.on_unpipe.get())?;
    remove(rt, src, &END, pipe.on_end.get())?;
    remove(rt, src, &END, pipe.unpipe.get())?;
    remove(rt, src, &DATA, pipe.on_data.get())?;
    pipe.cleaned_up.set(true);
    let drain = pipe.on_drain.get();
    if js_truthy(drain) && js_truthy(await_drain_writers(rt, pipe.state)?) {
        let wv = prop(rt, dest, &WRITABLE_STATE)?;
        if !js_truthy(wv) || js_truthy(prop(rt, wv, &NEED_DRAIN)?) {
            invoke(rt, drain, &[])?;
        }
    }
    Ok(())
}

/// `state.awaitDrainWriters` of a state value.
fn await_drain_writers(rt: &mut Rt, sv: Value) -> PyResult<Value> {
    match objects::native::get::<ReadableState>(&sv) {
        Some(state) => Ok(state.await_drain_writers.get()),
        None => {
            let key = text(rt, "awaitDrainWriters")?;
            get(rt, sv, key)
        }
    }
}

/// `pipe`'s `pause`: waits for `dest`'s `'drain'`.
fn pipe_pause(rt: &mut Rt, record: Value) -> PyResult<()> {
    let pipe = pipe_of(&record);
    let (src, dest, sv) = (pipe.src, pipe.dest, pipe.state);
    if !pipe.cleaned_up.get() {
        let state = require(rt, &sv)?;
        let pipes = state.pipes.get();
        let count = array_len(rt, pipes)?;
        if count == 1 && array_get(rt, pipes, 0)? == dest {
            state.await_drain_writers.set(rt, This::new(sv), dest);
            state.off(MULTI_AWAIT_DRAIN);
        } else if count > 1 && array_index_of(rt, pipes, dest)?.is_some() {
            call(rt, state.await_drain_writers.get(), &ADD, &[dest])?;
        }
        call(rt, src, &PAUSE, &[])?;
    }
    if !js_truthy(pipe.on_drain.get()) {
        let drain = PIPE_DRAIN.bind(rt, record)?;
        pipe.on_drain.set(rt, This::new(record), drain);
        let event = DRAIN.get(rt)?;
        call(rt, dest, &ON, &[event, drain])?;
    }
    Ok(())
}

/// `pipe`'s `ondata(chunk)`: writes to `dest`, pausing on backpressure.
fn pipe_on_data(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let dest = pipe_of(&record).dest;
    let chunk = arg(args, 0);
    let written = attempt(rt, |rt| {
        if super::writable::call_write(rt, dest, chunk)? == Value::FALSE {
            pipe_pause(rt, record)?;
        }
        Ok(())
    })?;
    if let Err(error) = written {
        call(rt, dest, &DESTROY, &[error])?;
    }
    Ok(Value::UNDEFINED)
}

/// `pipe`'s `onerror(er)`.
fn pipe_on_error(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let error = arg(args, 0);
    pipe_unpipe(rt, record, &[])?;
    let pipe = pipe_of(&record);
    let dest = pipe.dest;
    let event = ERROR.get(rt)?;
    call(rt, dest, &REMOVE_LISTENER, &[event, pipe.on_error.get()])?;
    if listener_count(rt, dest, &ERROR)? == 0.0 {
        let mut state = prop(rt, dest, &WRITABLE_STATE)?;
        if !js_truthy(state) {
            state = prop(rt, dest, &READABLE_STATE)?;
        }
        if js_truthy(state) && !js_truthy(prop(rt, state, &ERROR_EMITTED_KEY)?) {
            destroy::error_or_destroy_impl(rt, dest, error, false)?;
        } else {
            emit(rt, dest, &ERROR, &[error])?;
        }
    }
    Ok(Value::UNDEFINED)
}

/// `pipe`'s `onclose`.
fn pipe_on_close(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let pipe = pipe_of(&record);
    let event = FINISH.get(rt)?;
    call(rt, pipe.dest, &REMOVE_LISTENER, &[event, pipe.on_finish.get()])?;
    pipe_unpipe(rt, record, &[])
}

/// `pipe`'s `onfinish`.
fn pipe_on_finish(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let pipe = pipe_of(&record);
    let event = CLOSE.get(rt)?;
    call(rt, pipe.dest, &REMOVE_LISTENER, &[event, pipe.on_close.get()])?;
    pipe_unpipe(rt, record, &[])
}

/// Node's `pipeOnDrain(src, dest)` function.
fn pipe_on_drain(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let pipe = pipe_of(&record);
    let (src, dest) = (pipe.src, pipe.dest);
    let sv = state_of(rt, src)?;
    let state = require(rt, &sv)?;
    let writers = state.await_drain_writers.get();
    if writers == dest {
        state.await_drain_writers.set_immediate(Value::NONE);
    } else if state.has(MULTI_AWAIT_DRAIN) {
        call(rt, writers, &DELETE, &[dest])?;
    }
    let writers = state.await_drain_writers.get();
    let drained = !js_truthy(writers) || super::super::number_is(prop(rt, writers, &SIZE)?, 0);
    if drained && state.has(DATA_LISTENING) {
        call(rt, src, &RESUME, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `Readable.prototype.unpipe`.
fn unpipe(rt: &mut Rt, stream: Value, dest: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    let pipes = state.pipes.get();
    if array_len(rt, pipes)? == 0 {
        return Ok(());
    }
    if !js_truthy(dest) {
        let fresh = objects::list::from_slice(rt, &[])?;
        state.pipes.set(rt, This::new(sv), fresh);
        call(rt, stream, &PAUSE, &[])?;
        let count = array_len(rt, pipes)?;
        for index in 0..count {
            let each = array_get(rt, pipes, index)?;
            let info = unpipe_info(rt)?;
            emit(rt, each, &UNPIPE, &[stream, info])?;
        }
        return Ok(());
    }
    let Some(index) = array_index_of(rt, pipes, dest)? else {
        return Ok(());
    };
    array_remove(rt, pipes, index, 1)?;
    if array_len(rt, pipes)? == 0 {
        call(rt, stream, &PAUSE, &[])?;
    }
    let info = unpipe_info(rt)?;
    emit(rt, dest, &UNPIPE, &[stream, info])
}

/// `{ hasUnpiped: false }`.
fn unpipe_info(rt: &mut Rt) -> PyResult<Value> {
    let info = super::super::new_object(rt)?;
    put(rt, info, &HAS_UNPIPED, Value::FALSE)?;
    Ok(info)
}

//! `Writable` and `WritableState`, ported from Node v26's `lib/internal/streams/writable.js`.
//!
//! One `_write` (or one `_writev` of the buffered chunks) runs at a time; writes made
//! meanwhile wait in `state.buffered`. `write` returns false once `length` reaches
//! `highWaterMark`, and `'drain'` follows when it empties. Callbacks of writes that complete
//! synchronously run on the next tick, batched while the same callback repeats. `end` runs
//! `_final`, then `'prefinish'` and, a tick later, `'finish'`.

use core::cell::Cell;

use abi::Value;
use objects::{Gc, PyResult, Rt};

use super::super::{Key, get, is_native, is_nullish, next_tick, number, str_is};
use super::chunk::{self, chunk_length};
use super::{
    AUTO_DESTROY, CLOSE, CLOSE_EMITTED, CLOSED, CONSTRUCTED, DESTROY, DESTROYED, DRAIN, EMIT_CLOSE, ERROR, ERROR_EMITTED,
    ERRORED, FINISH, Native, OBJECT_MODE, OBJECT_MODE_KEY, PREFINISH, READABLE_STATE, Record, SIGNAL, Stream, WRITABLE_STATE,
    adopt, array_get, array_len, array_push, array_remove, attempt, call, default_high_water_mark, destroy, emit, eos,
    has_method, high_water_mark, invoke, is_function, legacy, missing_state, preset_events, prop, put, stream_error, text,
    throw_stream_error,
};
use crate::binding::{Slot, This, class_alloc, native};
use crate::js_runtime::ops_helpers::{instance_of, js_truthy};
use crate::js_runtime::{arg, call_this, construct, is_callable, proxy, vm_of};

const SYNC: u32 = 1 << 9;
const FINAL_CALLED: u32 = 1 << 10;
const NEED_DRAIN: u32 = 1 << 11;
const ENDING: u32 = 1 << 12;
const FINISHED: u32 = 1 << 13;
const DECODE_STRINGS: u32 = 1 << 14;
const WRITING: u32 = 1 << 15;
const BUFFER_PROCESSING: u32 = 1 << 16;
const PREFINISHED: u32 = 1 << 17;
const ALL_BUFFERS: u32 = 1 << 18;
const ALL_NOOP: u32 = 1 << 19;
const ON_FINISHED: u32 = 1 << 20;
const HAS_WRITABLE: u32 = 1 << 21;
const WRITABLE_SIDE: u32 = 1 << 22;
const CORKED: u32 = 1 << 23;
const DEFAULT_UTF8_ENCODING: u32 = 1 << 24;
const WRITE_CB: u32 = 1 << 25;
const EXPECT_WRITE_CB: u32 = 1 << 26;
const AFTER_WRITE_TICK_INFO: u32 = 1 << 27;
const AFTER_WRITE_PENDING: u32 = 1 << 28;
const BUFFERED: u32 = 1 << 29;
const ENDED: u32 = 1 << 30;

static WRITE: Key = Key::name("write");
static WRITEV: Key = Key::name("writev");
static FINAL: Key = Key::name("final");
static CONSTRUCT: Key = Key::name("construct");
static WRITE_METHOD: Key = Key::name("_write");
static WRITEV_METHOD: Key = Key::name("_writev");
static FINAL_METHOD: Key = Key::name("_final");
static DESTROY_METHOD: Key = Key::name("_destroy");
static CONSTRUCT_METHOD: Key = Key::name("_construct");
static WRITABLE_OBJECT_MODE: Key = Key::name("writableObjectMode");
static WRITABLE_HIGH_WATER_MARK: Key = Key::name("writableHighWaterMark");
static DECODE_STRINGS_KEY: Key = Key::name("decodeStrings");
static EMIT_CLOSE_KEY: Key = Key::name("emitClose");
static AUTO_DESTROY_KEY: Key = Key::name("autoDestroy");
static DEFAULT_ENCODING: Key = Key::name("defaultEncoding");
static CHUNK: Key = Key::name("chunk");
static ENCODING: Key = Key::name("encoding");
static CALLBACK: Key = Key::name("callback");
static ALL_BUFFERS_KEY: Key = Key::name("allBuffers");
static UNCORK: Key = Key::name("uncork");
static END_EMITTED: Key = Key::name("endEmitted");
static READABLE: Key = Key::name("readable");
static WRITABLE: Key = Key::name("writable");
static AUTO_DESTROY_FIELD: Key = Key::name("autoDestroy");
static ERRORED_KEY: Key = Key::name("errored");
static DESTROYED_KEY: Key = Key::name("destroyed");
static ENDING_KEY: Key = Key::name("ending");
static FINISHED_KEY: Key = Key::name("finished");
static NEED_DRAIN_KEY: Key = Key::name("needDrain");
static HIGH_WATER_MARK: Key = Key::name("highWaterMark");
static CORKED_KEY: Key = Key::name("corked");
static LENGTH: Key = Key::name("length");
static GET_BUFFER: Key = Key::name("getBuffer");
static PROTOTYPE: Key = Key::name("prototype");
static CLOSED_KEY: Key = Key::name("closed");
static UTF8: Key = Key::name("utf8");
static BUFFER: Key = Key::name("buffer");
static EMPTY: Key = Key::name("");

/// Node's `WritableState`: the write queue and the `kState` flags of a writable side.
#[native(module = "stream", name = "WritableState")]
pub(crate) struct WritableState {
    bits: Cell<u32>,
    high_water_mark: Cell<f64>,
    length: Cell<f64>,
    corked: Cell<f64>,
    writelen: Cell<f64>,
    buffered_index: Cell<f64>,
    pendingcb: Cell<f64>,
    onwrite: Slot,
    errored: Slot,
    default_encoding: Slot,
    writecb: Slot,
    after_write_tick_info: Slot,
    buffered: Slot,
    on_finished: Slot,
}

impl Record for WritableState {
    fn bits(&self) -> &Cell<u32> {
        &self.bits
    }

    fn errored_slot(&self) -> &Slot {
        &self.errored
    }
}

/// The flags and fields of a writable side, as Node 26 exposes them on
/// `WritableState.prototype`.
#[native(js)]
impl WritableState {
    /// `new WritableState(options, stream, isDuplex)`.
    #[constructor]
    fn new(rt: &mut Rt, options: Value, stream: Value, is_duplex: Value) -> PyResult<Self> {
        Self::build(rt, options, stream, js_truthy(is_duplex))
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

    /// Whether `_final` was called.
    #[getter]
    fn final_called(&self) -> bool {
        self.has(FINAL_CALLED)
    }

    #[setter]
    fn set_final_called(&self, value: bool) {
        self.assign(FINAL_CALLED, value);
    }

    /// Whether a `'drain'` is owed.
    #[getter]
    fn need_drain(&self) -> bool {
        self.has(NEED_DRAIN)
    }

    #[setter]
    fn set_need_drain(&self, value: bool) {
        self.assign(NEED_DRAIN, value);
    }

    /// Whether `end()` started.
    #[getter]
    fn ending(&self) -> bool {
        self.has(ENDING)
    }

    #[setter]
    fn set_ending(&self, value: bool) {
        self.assign(ENDING, value);
    }

    /// Whether `end()` returned.
    #[getter]
    fn ended(&self) -> bool {
        self.has(ENDED)
    }

    #[setter]
    fn set_ended(&self, value: bool) {
        self.assign(ENDED, value);
    }

    /// Whether `'finish'` was emitted.
    #[getter]
    fn finished(&self) -> bool {
        self.has(FINISHED)
    }

    #[setter]
    fn set_finished(&self, value: bool) {
        self.assign(FINISHED, value);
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

    /// Whether strings are turned into Buffers before `_write`.
    #[getter]
    fn decode_strings(&self) -> bool {
        self.has(DECODE_STRINGS)
    }

    #[setter]
    fn set_decode_strings(&self, value: bool) {
        self.assign(DECODE_STRINGS, value);
    }

    /// Whether a `_write` is in progress.
    #[getter]
    fn writing(&self) -> bool {
        self.has(WRITING)
    }

    #[setter]
    fn set_writing(&self, value: bool) {
        self.assign(WRITING, value);
    }

    /// Whether a `_write` call is running, so its callback's work waits for a tick.
    #[getter]
    fn sync(&self) -> bool {
        self.has(SYNC)
    }

    #[setter]
    fn set_sync(&self, value: bool) {
        self.assign(SYNC, value);
    }

    /// Whether the buffered writes are being written.
    #[getter]
    fn buffer_processing(&self) -> bool {
        self.has(BUFFER_PROCESSING)
    }

    #[setter]
    fn set_buffer_processing(&self, value: bool) {
        self.assign(BUFFER_PROCESSING, value);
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

    /// Whether `'prefinish'` was emitted.
    #[getter]
    fn prefinished(&self) -> bool {
        self.has(PREFINISHED)
    }

    #[setter]
    fn set_prefinished(&self, value: bool) {
        self.assign(PREFINISHED, value);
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

    /// Whether the stream is destroyed after `'finish'`.
    #[getter]
    fn auto_destroy(&self) -> bool {
        self.has(AUTO_DESTROY)
    }

    #[setter]
    fn set_auto_destroy(&self, value: bool) {
        self.assign(AUTO_DESTROY, value);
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

    /// Whether every buffered chunk is a Buffer.
    #[getter]
    fn all_buffers(&self) -> bool {
        self.has(ALL_BUFFERS)
    }

    #[setter]
    fn set_all_buffers(&self, value: bool) {
        self.assign(ALL_BUFFERS, value);
    }

    /// Whether no buffered write has a callback.
    #[getter]
    fn all_noop(&self) -> bool {
        self.has(ALL_NOOP)
    }

    #[setter]
    fn set_all_noop(&self, value: bool) {
        self.assign(ALL_NOOP, value);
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

    /// `false` for a duplex without a writable side; `undefined` otherwise.
    #[getter]
    fn writable(&self) -> Value {
        self.writable_value()
    }

    #[setter]
    fn set_writable(&self, value: Value) {
        if is_nullish(value) {
            self.off(HAS_WRITABLE | WRITABLE_SIDE);
        } else if js_truthy(value) {
            self.on(HAS_WRITABLE | WRITABLE_SIDE);
        } else {
            self.on(HAS_WRITABLE);
            self.off(WRITABLE_SIDE);
        }
    }

    /// The encoding strings are written in by default.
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

    /// The callback of the write in progress.
    #[getter]
    fn writecb(&self, rt: &mut Rt) -> PyResult<Value> {
        if self.has(WRITE_CB) { Ok(self.writecb.get()) } else { NOP.get(rt) }
    }

    #[setter]
    fn set_writecb(&self, this: This, rt: &mut Rt, value: Value) {
        self.writecb.set(rt, this, value);
        self.assign(WRITE_CB, js_truthy(value));
    }

    /// The pending batch of synchronous write callbacks, or `null`.
    #[getter]
    fn after_write_tick_info(&self) -> Value {
        if self.has(AFTER_WRITE_TICK_INFO) { self.after_write_tick_info.get() } else { Value::NONE }
    }

    #[setter]
    fn set_after_write_tick_info(&self, this: This, rt: &mut Rt, value: Value) {
        self.after_write_tick_info.set(rt, this, value);
        self.assign(AFTER_WRITE_TICK_INFO, js_truthy(value));
    }

    /// The buffered writes, `{ chunk, encoding, callback }` each.
    #[getter]
    fn buffered(&self, rt: &mut Rt) -> PyResult<Value> {
        if self.has(BUFFERED) { Ok(self.buffered.get()) } else { objects::list::from_slice(rt, &[]) }
    }

    #[setter]
    fn set_buffered(&self, this: This, rt: &mut Rt, value: Value) {
        self.buffered.set(rt, this, value);
        self.assign(BUFFERED, js_truthy(value));
    }

    /// The buffer size `write` aims for.
    #[getter]
    fn high_water_mark(&self) -> Value {
        number(self.high_water_mark.get())
    }

    #[setter]
    fn set_high_water_mark(&self, value: f64) {
        self.high_water_mark.set(value);
    }

    /// Bytes (or objects) written but not yet done.
    #[getter]
    fn length(&self) -> Value {
        number(self.length.get())
    }

    #[setter]
    fn set_length(&self, value: f64) {
        self.length.set(value);
    }

    /// How many `cork()` calls `uncork()` has yet to undo.
    #[getter]
    fn corked(&self) -> Value {
        number(self.corked.get())
    }

    #[setter]
    fn set_corked(&self, value: f64) {
        self.corked.set(value);
    }

    /// The callback given to `_write`.
    #[getter]
    fn onwrite(&self) -> Value {
        self.onwrite.get()
    }

    #[setter]
    fn set_onwrite(&self, this: This, rt: &mut Rt, value: Value) {
        self.onwrite.set(rt, this, value);
    }

    /// The size of the write in progress.
    #[getter]
    fn writelen(&self) -> Value {
        number(self.writelen.get())
    }

    #[setter]
    fn set_writelen(&self, value: f64) {
        self.writelen.set(value);
    }

    /// The index of the first waiting entry in `buffered`.
    #[getter]
    fn buffered_index(&self) -> Value {
        number(self.buffered_index.get())
    }

    #[setter]
    fn set_buffered_index(&self, value: f64) {
        self.buffered_index.set(value);
    }

    /// Write callbacks still to run; `'finish'` waits for zero.
    #[getter]
    fn pendingcb(&self) -> Value {
        number(self.pendingcb.get())
    }

    #[setter]
    fn set_pendingcb(&self, value: f64) {
        self.pendingcb.set(value);
    }

    /// The waiting writes.
    fn get_buffer(&self, rt: &mut Rt) -> PyResult<Value> {
        self.waiting(rt)
    }

    /// How many writes wait.
    #[getter]
    fn buffered_request_count(&self, rt: &mut Rt) -> PyResult<Value> {
        if !self.has(BUFFERED) {
            return Ok(Value::int(0).expect("small"));
        }
        let count = array_len(rt, self.buffered.get())? as f64 - self.buffered_index.get();
        Ok(number(count))
    }
}

impl WritableState {
    /// Node's `WritableState(options, stream, isDuplex)`.
    ///
    /// # Errors
    /// `ERR_INVALID_ARG_VALUE` for a bad `highWaterMark`, `ERR_UNKNOWN_ENCODING`; what
    /// reading the options throws.
    pub(super) fn build(rt: &mut Rt, options: Value, stream: Value, is_duplex: bool) -> PyResult<Self> {
        let mut bits = SYNC | CONSTRUCTED | EMIT_CLOSE | AUTO_DESTROY;
        let given = !is_nullish(options);
        if given && js_truthy(prop(rt, options, &OBJECT_MODE_KEY)?) {
            bits |= OBJECT_MODE;
        }
        if is_duplex && given && js_truthy(prop(rt, options, &WRITABLE_OBJECT_MODE)?) {
            bits |= OBJECT_MODE;
        }
        let high_water_mark = if js_truthy(options) {
            high_water_mark(rt, options, &WRITABLE_HIGH_WATER_MARK, is_duplex, bits & OBJECT_MODE != 0)?
        } else {
            default_high_water_mark(rt, false)
        };
        let high_water_mark = crate::js_runtime::js_to_number(rt, high_water_mark)?;
        if !js_truthy(options) || prop(rt, options, &DECODE_STRINGS_KEY)? != Value::FALSE {
            bits |= DECODE_STRINGS;
        }
        if js_truthy(options) && prop(rt, options, &EMIT_CLOSE_KEY)? == Value::FALSE {
            bits &= !EMIT_CLOSE;
        }
        if js_truthy(options) && prop(rt, options, &AUTO_DESTROY_KEY)? == Value::FALSE {
            bits &= !AUTO_DESTROY;
        }
        let requested = if js_truthy(options) { prop(rt, options, &DEFAULT_ENCODING)? } else { Value::NONE };
        let mut default_encoding = Value::UNDEFINED;
        if is_nullish(requested) || str_is(requested, "utf8") || str_is(requested, "utf-8") {
            bits |= DEFAULT_UTF8_ENCODING;
        } else if chunk::is_encoding(rt, requested)? {
            default_encoding = requested;
        } else {
            return Err(throw_stream_error(rt, "errUnknownEncoding", &[requested]));
        }
        let onwrite = ONWRITE.bind(rt, stream)?;
        bits |= ALL_BUFFERS | ALL_NOOP;
        Ok(Self {
            bits: Cell::new(bits),
            high_water_mark: Cell::new(high_water_mark),
            length: Cell::new(0.0),
            corked: Cell::new(0.0),
            writelen: Cell::new(0.0),
            buffered_index: Cell::new(0.0),
            pendingcb: Cell::new(0.0),
            onwrite: Slot::new(onwrite),
            errored: Slot::new(Value::UNDEFINED),
            default_encoding: Slot::new(default_encoding),
            writecb: Slot::new(Value::UNDEFINED),
            after_write_tick_info: Slot::new(Value::UNDEFINED),
            buffered: Slot::new(Value::NONE),
            on_finished: Slot::new(Value::UNDEFINED),
        })
    }

    /// Sets or clears `bit`.
    fn assign(&self, bit: u32, value: bool) {
        if value { self.on(bit) } else { self.off(bit) }
    }

    /// The `defaultEncoding` getter.
    fn default_encoding_value(&self, rt: &mut Rt) -> PyResult<Value> {
        if self.has(DEFAULT_UTF8_ENCODING) { UTF8.get(rt) } else { Ok(self.default_encoding.get()) }
    }

    /// The `writable` getter: `true`, `false` or `undefined`.
    fn writable_value(&self) -> Value {
        if self.has(HAS_WRITABLE) { Value::from_bool(self.has(WRITABLE_SIDE)) } else { Value::UNDEFINED }
    }

    /// `getBuffer()`: a copy of the waiting entries.
    fn waiting(&self, rt: &mut Rt) -> PyResult<Value> {
        if !self.has(BUFFERED) {
            return objects::list::from_slice(rt, &[]);
        }
        let buffered = self.buffered.get();
        let start = self.buffered_index.get() as usize;
        match Gc::<objects::list::List>::exact(buffered) {
            Some(items) => {
                let length = objects::list::len(items);
                objects::list::copy_range(rt, items, start.min(length), length.saturating_sub(start))
            }
            None => {
                let key = text(rt, "slice")?;
                super::super::call_method(rt, buffered, key, &[number(start as f64)])
            }
        }
    }

    /// Node's `resetBuffer`.
    fn reset_buffer(&self) {
        self.buffered.set_immediate(Value::NONE);
        self.buffered_index.set(0.0);
        self.on(ALL_BUFFERS | ALL_NOOP);
        self.off(BUFFERED);
    }

    /// The write callback slot cleared (`state.writecb = null`).
    fn clear_writecb(&self) {
        self.writecb.set_immediate(Value::NONE);
        self.off(WRITE_CB);
    }

    /// `state.writecb = cb` for a callback that is not `nop`.
    fn set_callback(&self, rt: &Rt, owner: Value, callback: Value) {
        self.writecb.set(rt, This::new(owner), callback);
        self.assign(WRITE_CB, js_truthy(callback));
    }
}

/// `undestroy` of the writable side.
pub(super) fn undestroy(state: &WritableState) {
    state.on(CONSTRUCTED);
    state.off(DESTROYED | CLOSED | CLOSE_EMITTED | ERRORED | ERROR_EMITTED | FINAL_CALLED | PREFINISHED);
    let ended = state.writable_value() == Value::FALSE;
    state.assign(ENDED, ended);
    state.assign(ENDING, ended);
    state.assign(FINISHED, ended);
}

/// Duplex `writable: false`: no writable side.
pub(super) fn disable(state: &WritableState) {
    state.on(HAS_WRITABLE | ENDING | ENDED | FINISHED);
    state.off(WRITABLE_SIDE);
}

/// `wState.autoDestroy && (wState.finished || wState.writable === false)`: whether the
/// writable side lets `'end'` destroy a duplex.
pub(super) fn ready_to_destroy(state: &WritableState) -> bool {
    state.has(AUTO_DESTROY) && (state.has(FINISHED) || state.writable_value() == Value::FALSE)
}

/// Whether a writable state record has ended (`state.ended`).
pub(super) fn ended(state: &WritableState) -> bool {
    state.has(ENDED)
}

/// `state.getBuffer().length > 0 || kOnFinished` before destruction: whether `destroy` owes
/// the waiting callbacks an error.
fn owes_callbacks(state: &WritableState) -> bool {
    state.has(BUFFERED | ON_FINISHED) && !state.has(DESTROYED)
}

/// A new `WritableState` for `stream`.
///
/// # Errors
/// As [`WritableState::build`].
pub(super) fn new_state(rt: &mut Rt, options: Value, stream: Value, is_duplex: bool) -> PyResult<Value> {
    let data = WritableState::build(rt, options, stream, is_duplex)?;
    let class = WritableState::JS.install(vm_of(rt))?;
    class_alloc(rt, class, data)
}

/// `stream._writableState`.
fn state_of(rt: &mut Rt, stream: Value) -> PyResult<Value> {
    prop(rt, stream, &WRITABLE_STATE)
}

/// The record a `_writableState` value must be.
fn require<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a WritableState> {
    match objects::native::get::<WritableState>(value) {
        Some(state) => Ok(state),
        None => Err(missing_state(rt, *value, "_writableState")),
    }
}

static NOP: Native = Native::new("nop", nop);

/// Node's `nop`, the write callback of writes made without one.
fn nop(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::UNDEFINED)
}

/// Node's `Writable`.
pub(crate) struct Writable;

#[native(js, open, module = "stream", extends = Stream, fields = ["_events", "_writableState", "_write", "_writev", "_destroy", "_final", "_construct", "_eventsCount", "_maxListeners"])]
impl Writable {
    /// `new Writable(options)`, `Writable.call(this, options)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        let class = Self::JS.install(vm_of(rt))?;
        if !instance_of(rt, this.value(), class)? {
            return construct(rt, class, &[options]);
        }
        init(rt, this.value(), options)?;
        Ok(Value::UNDEFINED)
    }

    /// `Writable[Symbol.hasInstance]`: also any object whose `_writableState` is a
    /// `WritableState`, so a `Duplex` is a `Writable`.
    #[native(class, hidden, js = "[Symbol.hasInstance]")]
    fn has_instance(this: This, rt: &mut Rt, object: Value) -> PyResult<bool> {
        if ordinary_has_instance(rt, this.value(), object)? {
            return Ok(true);
        }
        if this.value() != Self::JS.install(vm_of(rt))? || !js_truthy(object) {
            return Ok(false);
        }
        let state = prop(rt, object, &WRITABLE_STATE)?;
        Ok(objects::native::get::<WritableState>(&state).is_some())
    }

    /// A Writable cannot be piped from: `ERR_STREAM_CANNOT_PIPE`.
    fn pipe(this: This, rt: &mut Rt) -> PyResult<()> {
        let error = stream_error(rt, "errCannotPipe", &[])?;
        destroy::error_or_destroy_impl(rt, this.value(), error, false)
    }

    /// Writes a chunk; whether more may be written before `'drain'`.
    fn write(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<bool> {
        write(rt, this.value(), chunk, encoding, callback)
    }

    /// Buffers writes until `uncork`.
    fn cork(this: This, rt: &mut Rt) -> PyResult<()> {
        let sv = state_of(rt, this.value())?;
        let state = require(rt, &sv)?;
        state.on(CORKED);
        state.corked.set(state.corked.get() + 1.0);
        Ok(())
    }

    /// Undoes one `cork`, writing the buffer after the last.
    fn uncork(this: This, rt: &mut Rt) -> PyResult<()> {
        uncork(rt, this.value())
    }

    /// Sets the encoding strings are written in by default.
    fn set_default_encoding(this: This, rt: &mut Rt, encoding: Value) -> PyResult<This> {
        let encoding = if encoding.is_str() { stream_error(rt, "lowerCase", &[encoding])? } else { encoding };
        if !chunk::is_encoding(rt, encoding)? {
            return Err(throw_stream_error(rt, "errUnknownEncoding", &[encoding]));
        }
        let sv = state_of(rt, this.value())?;
        let state = require(rt, &sv)?;
        if str_is(encoding, "utf8") || str_is(encoding, "utf-8") {
            state.on(DEFAULT_UTF8_ENCODING);
        } else {
            state.off(DEFAULT_UTF8_ENCODING);
            state.default_encoding.set(rt, This::new(sv), encoding);
        }
        Ok(this)
    }

    /// The default `_write`: one-entry `_writev`, or `ERR_METHOD_NOT_IMPLEMENTED`.
    #[native(js = "_write")]
    fn write_default(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<()> {
        let stream = this.value();
        let writev = prop(rt, stream, &WRITEV_METHOD)?;
        if !js_truthy(writev) {
            let method = text(rt, "_write()")?;
            return Err(throw_stream_error(rt, "errNotImplemented", &[method]));
        }
        static ENTRY: crate::registry::StateKey = crate::registry::StateKey::new("js.node.writable.singleWritevEntry");
        let entry = super::super::literal(rt, &ENTRY, ["chunk", "encoding"], [chunk, encoding])?;
        let entries = objects::list::from_slice(rt, &[entry])?;
        call(rt, stream, &WRITEV_METHOD, &[entries, callback]).map(drop)
    }

    /// Ends the stream, after writing `chunk` when given; `cb` runs on `'finish'` or error.
    fn end(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<This> {
        end(rt, this.value(), chunk, encoding, callback)?;
        Ok(this)
    }

    /// Destroys the stream, failing the waiting writes.
    fn destroy(this: This, rt: &mut Rt, error: Value, callback: Value) -> PyResult<This> {
        destroy_writable(rt, this.value(), error, callback)?;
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

    /// Whether destruction finished.
    #[getter]
    fn closed(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &CLOSED_KEY, Value::FALSE, |state| Value::from_bool(state.has(CLOSED)))
    }

    /// Whether `destroy` was called.
    #[getter]
    fn destroyed(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &DESTROYED_KEY, Value::FALSE, |state| Value::from_bool(state.has(DESTROYED)))
    }

    #[setter]
    fn set_destroyed(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<WritableState>(&sv) {
            state.assign(DESTROYED, js_truthy(value));
        }
        Ok(())
    }

    /// Whether the stream can still be written.
    #[getter]
    fn writable(this: This, rt: &mut Rt) -> PyResult<bool> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<WritableState>(&sv) {
            return Ok(state.writable_value() != Value::FALSE && !state.has(ENDING | ENDED | DESTROYED | ERRORED));
        }
        Ok(js_truthy(sv) && prop(rt, sv, &WRITABLE)? != Value::FALSE)
    }

    #[setter]
    fn set_writable(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<WritableState>(&sv) {
            if js_truthy(value) {
                state.on(HAS_WRITABLE | WRITABLE_SIDE);
            } else {
                state.on(HAS_WRITABLE);
                state.off(WRITABLE_SIDE);
            }
        } else if js_truthy(sv) {
            put(rt, sv, &WRITABLE, Value::from_bool(js_truthy(value)))?;
        }
        Ok(())
    }

    /// Whether `'finish'` was emitted.
    #[getter]
    fn writable_finished(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &FINISHED_KEY, Value::FALSE, |state| Value::from_bool(state.has(FINISHED)))
    }

    /// `state.objectMode`.
    #[getter]
    fn writable_object_mode(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &OBJECT_MODE_KEY, Value::FALSE, |state| Value::from_bool(state.has(OBJECT_MODE)))
    }

    /// The waiting writes.
    #[getter]
    fn writable_buffer(this: This, rt: &mut Rt) -> PyResult<Value> {
        let sv = state_of(rt, this.value())?;
        if let Some(state) = objects::native::get::<WritableState>(&sv) {
            return state.waiting(rt);
        }
        if !js_truthy(sv) {
            return Ok(sv);
        }
        call(rt, sv, &GET_BUFFER, &[])
    }

    /// Whether `end()` was called.
    #[getter]
    fn writable_ended(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &ENDING_KEY, Value::FALSE, |state| Value::from_bool(state.has(ENDING)))
    }

    /// Whether the writer should wait for `'drain'`.
    #[getter]
    fn writable_need_drain(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &NEED_DRAIN_KEY, Value::FALSE, |state| {
            Value::from_bool(state.bits.get() & (DESTROYED | ENDING | NEED_DRAIN) == NEED_DRAIN)
        })
    }

    /// `state.highWaterMark`.
    #[getter]
    fn writable_high_water_mark(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &HIGH_WATER_MARK, Value::UNDEFINED, |state| number(state.high_water_mark.get()))
    }

    /// `state.corked`.
    #[getter]
    fn writable_corked(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &CORKED_KEY, Value::int(0).expect("small"), |state| number(state.corked.get()))
    }

    /// `state.length`.
    #[getter]
    fn writable_length(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &LENGTH, Value::UNDEFINED, |state| number(state.length.get()))
    }

    /// `state.errored`.
    #[getter]
    fn errored(this: This, rt: &mut Rt) -> PyResult<Value> {
        mirror(rt, this.value(), &ERRORED_KEY, Value::NONE, |state| Record::errored(state))
    }

    /// Whether the stream was destroyed or errored before `'finish'`.
    #[getter]
    fn writable_aborted(this: This, rt: &mut Rt) -> PyResult<bool> {
        let sv = state_of(rt, this.value())?;
        let state = require(rt, &sv)?;
        Ok(state.bits.get() & (HAS_WRITABLE | WRITABLE_SIDE) != HAS_WRITABLE && state.has(DESTROYED | ERRORED) && !state.has(FINISHED))
    }

    /// `Writable.WritableState`, `_writev = null` and the `captureRejectionSymbol` method.
    #[native(setup)]
    fn setup(rt: &mut Rt, class: Value, prototype: Value) -> PyResult<()> {
        let state = WritableState::JS.install(vm_of(rt))?;
        super::define_data(rt, class, "WritableState", state)?;
        super::define_data(rt, prototype, "_writev", Value::NONE)?;
        destroy::define_capture_rejection(rt, prototype)
    }
}

/// `OrdinaryHasInstance(constructor, object)`.
fn ordinary_has_instance(rt: &mut Rt, constructor: Value, object: Value) -> PyResult<bool> {
    if !is_callable(rt, constructor) || !object.is_heap() || object.is_str() {
        return Ok(false);
    }
    let target = prop(rt, constructor, &PROTOTYPE)?;
    let mut current = proxy::get_prototype_of(rt, object)?;
    while current.is_heap() {
        if current == target {
            return Ok(true);
        }
        current = proxy::get_prototype_of(rt, current)?;
    }
    Ok(false)
}

/// A `Writable` accessor mirroring a state field: the record's field, the property `key` of
/// another state object, or `absent` without a state.
fn mirror(rt: &mut Rt, stream: Value, key: &'static Key, absent: Value, field: impl Fn(&WritableState) -> Value) -> PyResult<Value> {
    let sv = state_of(rt, stream)?;
    if let Some(state) = objects::native::get::<WritableState>(&sv) {
        return Ok(field(state));
    }
    if !js_truthy(sv) {
        return Ok(absent);
    }
    prop(rt, sv, key)
}

/// Node's `Writable(options)` on an instance.
///
/// # Errors
/// What building the state, reading the options or a `signal` throws.
fn init(rt: &mut Rt, stream: Value, options: Value) -> PyResult<()> {
    static EVENTS_TEMPLATE: crate::registry::StateKey = crate::registry::StateKey::new("js.node.stream.writableEvents");
    preset_events(rt, stream, &EVENTS_TEMPLATE, &[&CLOSE, &ERROR, &PREFINISH, &FINISH, &DRAIN])?;
    let state = new_state(rt, options, stream, false)?;
    put(rt, stream, &WRITABLE_STATE, state)?;
    if js_truthy(options) {
        adopt(
            rt,
            stream,
            options,
            &[
                (&WRITE, &WRITE_METHOD),
                (&WRITEV, &WRITEV_METHOD),
                (&DESTROY, &DESTROY_METHOD),
                (&FINAL, &FINAL_METHOD),
                (&CONSTRUCT, &CONSTRUCT_METHOD),
            ],
        )?;
        let signal = prop(rt, options, &SIGNAL)?;
        if js_truthy(signal) {
            eos::add_abort_signal_checked(rt, signal, stream)?;
        }
    }
    legacy::init(rt, stream, options)?;
    destroy::construct_with_hook(rt, stream)
}

/// The option keys a Duplex takes for its writable side, as `(option, method)` pairs.
pub(super) fn duplex_methods() -> [(&'static Key, &'static Key); 3] {
    [(&WRITE, &WRITE_METHOD), (&WRITEV, &WRITEV_METHOD), (&FINAL, &FINAL_METHOD)]
}

/// `kOnConstructed` of the writable side.
///
/// # Errors
/// What writing the buffer or finishing throws.
pub(super) fn on_constructed(rt: &mut Rt, stream: Value, sv: Value) -> PyResult<()> {
    let Some(state) = objects::native::get::<WritableState>(&sv) else {
        return Ok(());
    };
    if !state.has(WRITING) {
        clear_buffer(rt, stream, sv, state)?;
    }
    if state.has(ENDING) {
        finish_maybe(rt, stream, sv, state, false)?;
    }
    Ok(())
}

/// `Writable.prototype.write`.
///
/// # Errors
/// `ERR_STREAM_NULL_VALUES`, `ERR_INVALID_ARG_TYPE`, `ERR_UNKNOWN_ENCODING`; what `_write`
/// throws.
pub(super) fn write(rt: &mut Rt, stream: Value, chunk: Value, encoding: Value, callback: Value) -> PyResult<bool> {
    let (encoding, callback) = if !is_nullish(encoding) && is_function(rt, encoding) { (Value::NONE, encoding) } else { (encoding, callback) };
    Ok(matches!(write_impl(rt, stream, chunk, encoding, callback)?, Ok(true)))
}

/// `dest.write(chunk)` through the property, running the native `write` directly when
/// `dest` has it.
///
/// # Errors
/// What the write throws.
pub(super) fn call_write(rt: &mut Rt, dest: Value, chunk: Value) -> PyResult<Value> {
    static DEF: std::sync::LazyLock<&'static objects::MethodDef> = std::sync::LazyLock::new(|| super::member(Writable::JS, "write"));
    let key = WRITE.get(rt)?;
    let method = get(rt, dest, key)?;
    if is_native(method, *DEF) {
        return write(rt, dest, chunk, Value::UNDEFINED, Value::UNDEFINED).map(Value::from_bool);
    }
    if !is_callable(rt, method) {
        return Err(super::super::not_a_function(rt, key));
    }
    call_this(rt, method, dest, &[chunk])
}

/// Node's `_write(stream, chunk, encoding, cb)`: the result of `writeOrBuffer`, or the
/// error a write after `end` or `destroy` failed with.
fn write_impl(rt: &mut Rt, stream: Value, mut chunk: Value, mut encoding: Value, callback: Value) -> PyResult<Result<bool, Value>> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    let callback = if is_function(rt, callback) { callback } else { NOP.get(rt)? };
    if chunk.is_none() {
        return Err(throw_stream_error(rt, "errNullValues", &[]));
    }
    if !state.has(OBJECT_MODE) {
        if !js_truthy(encoding) {
            encoding = state.default_encoding_value(rt)?;
        } else if !str_is(encoding, "buffer") && !chunk::is_encoding(rt, encoding)? {
            return Err(throw_stream_error(rt, "errUnknownEncoding", &[encoding]));
        }
        if chunk.is_str() {
            if state.has(DECODE_STRINGS) {
                chunk = chunk::from_string(rt, chunk, encoding)?;
                encoding = BUFFER.get(rt)?;
            }
        } else if chunk::is_buffer(rt, chunk)? {
            encoding = BUFFER.get(rt)?;
        } else if chunk::is_view(chunk) {
            chunk = chunk::view_to_buffer(rt, chunk)?;
            encoding = BUFFER.get(rt)?;
        } else {
            return Err(throw_stream_error(rt, "errInvalidChunk", &[chunk]));
        }
    }
    let error = if state.has(ENDING) {
        Some(stream_error(rt, "errWriteAfterEnd", &[])?)
    } else if state.has(DESTROYED) {
        let name = text(rt, "write")?;
        Some(stream_error(rt, "errDestroyed", &[name])?)
    } else {
        None
    };
    if let Some(error) = error {
        next_tick(rt, callback, &[error])?;
        destroy::error_or_destroy_impl(rt, stream, error, true)?;
        return Ok(Err(error));
    }
    state.pendingcb.set(state.pendingcb.get() + 1.0);
    write_or_buffer(rt, stream, sv, state, chunk, encoding, callback).map(Ok)
}

/// Node's `writeOrBuffer`: writes now, or buffers while a write is in progress.
fn write_or_buffer(rt: &mut Rt, stream: Value, sv: Value, state: &WritableState, chunk: Value, encoding: Value, callback: Value) -> PyResult<bool> {
    let size = if state.has(OBJECT_MODE) { 1.0 } else { chunk_length(rt, chunk)? };
    state.length.set(state.length.get() + size);
    let nop = NOP.get(rt)?;
    if state.bits.get() & (WRITING | ERRORED | CORKED | CONSTRUCTED) != CONSTRUCTED {
        if !state.has(BUFFERED) {
            state.on(BUFFERED);
            let fresh = objects::list::from_slice(rt, &[])?;
            state.buffered.set(rt, This::new(sv), fresh);
        }
        static ENTRY: crate::registry::StateKey = crate::registry::StateKey::new("js.node.writable.bufferedEntry");
        let entry = super::super::literal(rt, &ENTRY, ["chunk", "encoding", "callback"], [chunk, encoding, callback])?;
        array_push(rt, state.buffered.get(), entry)?;
        if state.has(ALL_BUFFERS) && !str_is(encoding, "buffer") {
            state.off(ALL_BUFFERS);
        }
        if state.has(ALL_NOOP) && callback != nop {
            state.off(ALL_NOOP);
        }
    } else {
        state.writelen.set(size);
        if callback != nop {
            state.set_callback(rt, sv, callback);
        }
        state.on(WRITING | SYNC | EXPECT_WRITE_CB);
        call(rt, stream, &WRITE_METHOD, &[chunk, encoding, state.onwrite.get()])?;
        state.off(SYNC);
    }
    let ok = state.length.get() < state.high_water_mark.get() || state.length.get() == 0.0;
    if !ok {
        state.on(NEED_DRAIN);
    }
    Ok(ok && !state.has(DESTROYED | ERRORED))
}

/// Node's `doWrite`.
#[expect(clippy::too_many_arguments, reason = "Node's doWrite takes these seven")]
fn do_write(rt: &mut Rt, stream: Value, sv: Value, state: &WritableState, writev: bool, size: f64, chunk: Value, encoding: Value, callback: Value) -> PyResult<()> {
    state.writelen.set(size);
    if callback != NOP.get(rt)? {
        state.set_callback(rt, sv, callback);
    }
    state.on(WRITING | SYNC | EXPECT_WRITE_CB);
    let onwrite = state.onwrite.get();
    if state.has(DESTROYED) {
        let name = text(rt, "write")?;
        let error = stream_error(rt, "errDestroyed", &[name])?;
        invoke(rt, onwrite, &[error])?;
    } else if writev {
        call(rt, stream, &WRITEV_METHOD, &[chunk, onwrite])?;
    } else {
        call(rt, stream, &WRITE_METHOD, &[chunk, encoding, onwrite])?;
    }
    state.off(SYNC);
    Ok(())
}

static ONWRITE: Native = Native::new("", onwrite);

/// Node's `onwrite(stream, er)`: the callback every `_write` gets.
fn onwrite(rt: &mut Rt, stream: Value, args: &[Value]) -> PyResult<Value> {
    let error = arg(args, 0);
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    if !state.has(EXPECT_WRITE_CB) {
        let error = stream_error(rt, "errMultipleCallback", &[])?;
        destroy::error_or_destroy_impl(rt, stream, error, false)?;
        return Ok(Value::UNDEFINED);
    }
    let sync = state.has(SYNC);
    let nop = NOP.get(rt)?;
    let callback = if state.has(WRITE_CB) { state.writecb.get() } else { nop };
    state.clear_writecb();
    state.off(WRITING | EXPECT_WRITE_CB);
    state.length.set(state.length.get() - state.writelen.get());
    state.writelen.set(0.0);
    if js_truthy(error) {
        if !state.has(ERRORED) {
            state.errored.set(rt, This::new(sv), error);
            state.on(ERRORED);
        }
        let rv = prop(rt, stream, &READABLE_STATE)?;
        if let Some(readable) = super::record(&rv) {
            if !readable.has(ERRORED) {
                readable.set_errored(rt, rv, error);
            }
        } else if js_truthy(rv) && !js_truthy(prop(rt, rv, &ERRORED_KEY)?) {
            put(rt, rv, &ERRORED_KEY, error)?;
        }
        if sync {
            let tick = ONWRITE_ERROR.get(rt)?;
            next_tick(rt, tick, &[stream, sv, error, callback])?;
        } else {
            onwrite_error(rt, stream, sv, error, callback)?;
        }
        return Ok(Value::UNDEFINED);
    }
    if state.has(BUFFERED) {
        clear_buffer(rt, stream, sv, state)?;
    }
    if !sync {
        after_write(rt, stream, sv, state, 1.0, callback)?;
        return Ok(Value::UNDEFINED);
    }
    let need_drain = state.has(NEED_DRAIN) && state.length.get() == 0.0;
    // Node tests `state[kState] & kDestroyed !== 0`, which binds as `& true`: bit 0.
    let need_tick = need_drain || state.has(OBJECT_MODE) || callback != nop;
    if callback == nop {
        if !state.has(AFTER_WRITE_PENDING) && need_tick {
            let tick = AFTER_WRITE.get(rt)?;
            next_tick(rt, tick, &[stream, sv, Value::int(1).expect("small"), callback])?;
            state.on(AFTER_WRITE_PENDING);
        } else {
            settle_one(rt, stream, sv, state)?;
        }
    } else if state.has(AFTER_WRITE_TICK_INFO)
        && let Some(info) = objects::native::get::<AfterWriteInfo>(&state.after_write_tick_info.get())
        && info.callback == callback
    {
        info.count.set(info.count.get() + 1.0);
    } else if need_tick {
        let class = AfterWriteInfo::JS.install(vm_of(rt))?;
        let info = class_alloc(rt, class, AfterWriteInfo { stream, state: sv, callback, count: Cell::new(1.0) })?;
        state.after_write_tick_info.set(rt, This::new(sv), info);
        let tick = AFTER_WRITE_TICK.get(rt)?;
        next_tick(rt, tick, &[info])?;
        state.on(AFTER_WRITE_PENDING | AFTER_WRITE_TICK_INFO);
    } else {
        settle_one(rt, stream, sv, state)?;
    }
    Ok(Value::UNDEFINED)
}

/// `state.pendingcb--` and `finishMaybe` when ending: a synchronous write done without a
/// tick.
fn settle_one(rt: &mut Rt, stream: Value, sv: Value, state: &WritableState) -> PyResult<()> {
    state.pendingcb.set(state.pendingcb.get() - 1.0);
    if state.has(ENDING) {
        finish_maybe(rt, stream, sv, state, true)?;
    }
    Ok(())
}

static ONWRITE_ERROR: Native = Native::new("onwriteError", onwrite_error_tick);

fn onwrite_error_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    onwrite_error(rt, arg(args, 0), arg(args, 1), arg(args, 2), arg(args, 3))?;
    Ok(Value::UNDEFINED)
}

/// Node's `onwriteError`.
fn onwrite_error(rt: &mut Rt, stream: Value, sv: Value, error: Value, callback: Value) -> PyResult<()> {
    let state = require(rt, &sv)?;
    state.pendingcb.set(state.pendingcb.get() - 1.0);
    invoke(rt, callback, &[error])?;
    error_buffer(rt, sv)?;
    destroy::error_or_destroy_impl(rt, stream, error, false)
}

/// Node's `afterWriteTickInfo` object: a batch of synchronous writes sharing a callback.
#[native(module = "stream", name = "AfterWriteTickInfo")]
struct AfterWriteInfo {
    stream: Value,
    state: Value,
    callback: Value,
    count: Cell<f64>,
}

/// The batch's callback and size.
#[native(js)]
impl AfterWriteInfo {
    /// The writes in the batch.
    #[getter]
    fn count(&self) -> Value {
        number(self.count.get())
    }

    /// Their callback.
    #[getter]
    fn cb(&self) -> Value {
        self.callback
    }

    /// The stream written to.
    #[getter]
    fn stream(&self) -> Value {
        self.stream
    }

    /// Its `WritableState`.
    #[getter]
    fn state(&self) -> Value {
        self.state
    }
}

static AFTER_WRITE_TICK: Native = Native::new("afterWriteTick", after_write_tick);

/// Node's `afterWriteTick`.
fn after_write_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let info = arg(args, 0);
    let Some(batch) = objects::native::get::<AfterWriteInfo>(&info) else {
        return Ok(Value::UNDEFINED);
    };
    let (stream, sv, callback, count) = (batch.stream, batch.state, batch.callback, batch.count.get());
    let state = require(rt, &sv)?;
    state.off(AFTER_WRITE_TICK_INFO);
    state.after_write_tick_info.set_immediate(Value::NONE);
    after_write(rt, stream, sv, state, count, callback)?;
    Ok(Value::UNDEFINED)
}

static AFTER_WRITE: Native = Native::new("afterWrite", after_write_from_tick);

fn after_write_from_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (stream, sv, count, callback) = (arg(args, 0), arg(args, 1), arg(args, 2), arg(args, 3));
    let state = require(rt, &sv)?;
    let count = crate::js_runtime::js_to_number(rt, count)?;
    after_write(rt, stream, sv, state, count, callback)?;
    Ok(Value::UNDEFINED)
}

/// Node's `afterWrite`: `'drain'`, then the callbacks of `count` writes.
fn after_write(rt: &mut Rt, stream: Value, sv: Value, state: &WritableState, count: f64, callback: Value) -> PyResult<()> {
    state.off(AFTER_WRITE_PENDING);
    if state.bits.get() & (ENDING | NEED_DRAIN | DESTROYED) == NEED_DRAIN && state.length.get() == 0.0 {
        state.off(NEED_DRAIN);
        emit(rt, stream, &DRAIN, &[])?;
    }
    let nop = NOP.get(rt)?;
    let mut count = count;
    while count > 0.0 {
        count -= 1.0;
        state.pendingcb.set(state.pendingcb.get() - 1.0);
        if callback != nop {
            invoke(rt, callback, &[Value::NONE])?;
        }
    }
    if state.has(DESTROYED) {
        error_buffer(rt, sv)?;
    }
    if state.has(ENDING) {
        finish_maybe(rt, stream, sv, state, true)?;
    }
    Ok(())
}

static ERROR_BUFFER: Native = Native::new("errorBuffer", error_buffer_tick);

fn error_buffer_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    error_buffer(rt, arg(args, 0))?;
    Ok(Value::UNDEFINED)
}

/// Node's `errorBuffer`: fails the waiting writes and `end` callbacks.
fn error_buffer(rt: &mut Rt, sv: Value) -> PyResult<()> {
    let state = require(rt, &sv)?;
    if state.has(WRITING) {
        return Ok(());
    }
    if state.has(BUFFERED) {
        let buffered = state.buffered.get();
        let mut index = state.buffered_index.get() as usize;
        while index < array_len(rt, buffered)? {
            let entry = array_get(rt, buffered, index)?;
            let chunk = prop(rt, entry, &CHUNK)?;
            let callback = prop(rt, entry, &CALLBACK)?;
            let size = if state.has(OBJECT_MODE) { 1.0 } else { chunk_length(rt, chunk)? };
            state.length.set(state.length.get() - size);
            let error = destroyed_error(rt, state, "write")?;
            invoke(rt, callback, &[error])?;
            index += 1;
        }
    }
    let error = destroyed_error(rt, state, "end")?;
    call_finished_callbacks(rt, state, error)?;
    state.reset_buffer();
    Ok(())
}

/// `state.errored ?? new ERR_STREAM_DESTROYED(name)`.
fn destroyed_error(rt: &mut Rt, state: &WritableState, name: &'static str) -> PyResult<Value> {
    let errored = Record::errored(state);
    if !is_nullish(errored) {
        return Ok(errored);
    }
    let name = text(rt, name)?;
    stream_error(rt, "errDestroyed", &[name])
}

/// Node's `clearBuffer`: writes the waiting chunks, through `_writev` when there are several
/// and it exists.
fn clear_buffer(rt: &mut Rt, stream: Value, sv: Value, state: &WritableState) -> PyResult<()> {
    if state.bits.get() & (DESTROYED | BUFFER_PROCESSING | CORKED | BUFFERED | CONSTRUCTED) != BUFFERED | CONSTRUCTED {
        return Ok(());
    }
    let object_mode = state.has(OBJECT_MODE);
    let buffered = state.buffered.get();
    let start = state.buffered_index.get() as usize;
    let waiting = array_len(rt, buffered)?.saturating_sub(start);
    if waiting == 0 {
        return Ok(());
    }
    let mut index = start;
    state.on(BUFFER_PROCESSING);
    if waiting > 1 && js_truthy(prop(rt, stream, &WRITEV_METHOD)?) {
        state.pendingcb.set(state.pendingcb.get() - (waiting as f64 - 1.0));
        let callback = if state.has(ALL_NOOP) {
            NOP.get(rt)?
        } else {
            let bound = objects::tuple::from_slice(rt, &[buffered, number(index as f64)])?;
            WRITEV_CALLBACK.bind(rt, bound)?
        };
        let chunks = if state.has(ALL_NOOP) && index == 0 {
            buffered
        } else {
            match Gc::<objects::list::List>::exact(buffered) {
                Some(items) => objects::list::copy_range(rt, items, index, waiting)?,
                None => {
                    let key = text(rt, "slice")?;
                    super::super::call_method(rt, buffered, key, &[number(index as f64)])?
                }
            }
        };
        put(rt, chunks, &ALL_BUFFERS_KEY, Value::from_bool(state.has(ALL_BUFFERS)))?;
        let empty = EMPTY.get(rt)?;
        do_write(rt, stream, sv, state, true, state.length.get(), chunks, empty, callback)?;
        state.reset_buffer();
    } else {
        loop {
            let entry = array_get(rt, buffered, index)?;
            let chunk = prop(rt, entry, &CHUNK)?;
            let encoding = prop(rt, entry, &ENCODING)?;
            let callback = prop(rt, entry, &CALLBACK)?;
            super::array_set(rt, buffered, index, Value::NONE)?;
            index += 1;
            let size = if object_mode { 1.0 } else { chunk_length(rt, chunk)? };
            do_write(rt, stream, sv, state, false, size, chunk, encoding, callback)?;
            if index >= array_len(rt, buffered)? || state.has(WRITING) {
                break;
            }
        }
        let count = array_len(rt, buffered)?;
        if index == count {
            state.reset_buffer();
        } else if index > 256 {
            array_remove(rt, buffered, 0, index)?;
            state.buffered_index.set(0.0);
        } else {
            state.buffered_index.set(index as f64);
        }
    }
    state.off(BUFFER_PROCESSING);
    Ok(())
}

static WRITEV_CALLBACK: Native = Native::new("", writev_callback);

/// The `_writev` callback of `clearBuffer`: calls back every write of the batch.
fn writev_callback(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    let bound = Gc::<objects::tuple::Tuple>::exact(bound).expect("bound to (buffered, start)");
    let buffered = objects::tuple::item_at(bound, 0).unwrap_or(Value::UNDEFINED);
    let start = objects::tuple::item_at(bound, 1).unwrap_or(Value::UNDEFINED);
    let mut index = crate::js_runtime::js_to_number(rt, start)? as usize;
    let error = arg(args, 0);
    while index < array_len(rt, buffered)? {
        let entry = array_get(rt, buffered, index)?;
        call(rt, entry, &CALLBACK, &[error])?;
        index += 1;
    }
    Ok(Value::UNDEFINED)
}

/// `Writable.prototype.uncork`.
fn uncork(rt: &mut Rt, stream: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    if state.corked.get() != 0.0 {
        state.corked.set(state.corked.get() - 1.0);
        if state.corked.get() == 0.0 {
            state.off(CORKED);
        }
        if !state.has(WRITING) {
            clear_buffer(rt, stream, sv, state)?;
        }
    }
    Ok(())
}

/// `Writable.prototype.end`.
fn end(rt: &mut Rt, stream: Value, mut chunk: Value, mut encoding: Value, mut callback: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    let state = require(rt, &sv)?;
    if is_function(rt, chunk) {
        callback = chunk;
        chunk = Value::NONE;
        encoding = Value::NONE;
    } else if is_function(rt, encoding) {
        callback = encoding;
        encoding = Value::NONE;
    }
    let mut error = None;
    if !is_nullish(chunk)
        && let Err(failed) = write_impl(rt, stream, chunk, encoding, Value::UNDEFINED)?
    {
        error = Some(failed);
    }
    if state.has(CORKED) {
        state.corked.set(1.0);
        call(rt, stream, &UNCORK, &[])?;
    }
    if error.is_some() {
    } else if !state.has(ENDING | ERRORED) {
        state.on(ENDING);
        finish_maybe(rt, stream, sv, state, true)?;
        state.on(ENDED);
    } else if state.has(FINISHED) {
        let name = text(rt, "end")?;
        error = Some(stream_error(rt, "errAlreadyFinished", &[name])?);
    } else if state.has(DESTROYED) {
        let name = text(rt, "end")?;
        error = Some(stream_error(rt, "errDestroyed", &[name])?);
    }
    if is_function(rt, callback) {
        if let Some(error) = error {
            next_tick(rt, callback, &[error])?;
        } else if state.has(ERRORED) {
            next_tick(rt, callback, &[state.errored.get()])?;
        } else if state.has(FINISHED) {
            next_tick(rt, callback, &[Value::NONE])?;
        } else {
            state.on(ON_FINISHED);
            if is_nullish(state.on_finished.get()) {
                let fresh = objects::list::from_slice(rt, &[])?;
                state.on_finished.set(rt, This::new(sv), fresh);
            }
            array_push(rt, state.on_finished.get(), callback)?;
        }
    }
    Ok(())
}

/// Node's `needFinish`.
fn need_finish(state: &WritableState) -> bool {
    let watched = ENDING | DESTROYED | CONSTRUCTED | FINISHED | WRITING | ERROR_EMITTED | CLOSE_EMITTED | ERRORED | BUFFERED;
    state.bits.get() & watched == ENDING | CONSTRUCTED && state.length.get() == 0.0
}

static ON_FINISH: Native = Native::new("", on_finish_callback);

/// The `_final` callback: `(err) => onFinish(stream, state, err)`.
fn on_finish_callback(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    let bound = Gc::<objects::tuple::Tuple>::exact(bound).expect("bound to (stream, state)");
    let stream = objects::tuple::item_at(bound, 0).unwrap_or(Value::UNDEFINED);
    let sv = objects::tuple::item_at(bound, 1).unwrap_or(Value::UNDEFINED);
    on_finish(rt, stream, sv, arg(args, 0))?;
    Ok(Value::UNDEFINED)
}

/// Node's `onFinish`: `_final` called back.
fn on_finish(rt: &mut Rt, stream: Value, sv: Value, error: Value) -> PyResult<()> {
    let state = require(rt, &sv)?;
    if state.has(PREFINISHED) {
        let error = if is_nullish(error) { stream_error(rt, "errMultipleCallback", &[])? } else { error };
        return destroy::error_or_destroy_impl(rt, stream, error, false);
    }
    state.pendingcb.set(state.pendingcb.get() - 1.0);
    if js_truthy(error) {
        call_finished_callbacks(rt, state, error)?;
        destroy::error_or_destroy_impl(rt, stream, error, state.has(SYNC))?;
    } else if need_finish(state) {
        state.on(PREFINISHED);
        emit(rt, stream, &PREFINISH, &[])?;
        state.pendingcb.set(state.pendingcb.get() + 1.0);
        let tick = FINISH_TICK.get(rt)?;
        next_tick(rt, tick, &[stream, sv])?;
    }
    Ok(())
}

/// Node's `prefinish`: `_final`, or `'prefinish'` at once without one.
fn prefinish(rt: &mut Rt, stream: Value, sv: Value, state: &WritableState) -> PyResult<()> {
    if state.has(PREFINISHED | FINAL_CALLED) {
        return Ok(());
    }
    if has_method(rt, stream, &FINAL_METHOD)? && !state.has(DESTROYED) {
        state.on(FINAL_CALLED | SYNC);
        state.pendingcb.set(state.pendingcb.get() + 1.0);
        let bound = objects::tuple::from_slice(rt, &[stream, sv])?;
        let callback = ON_FINISH.bind(rt, bound)?;
        if let Err(error) = attempt(rt, |rt| call(rt, stream, &FINAL_METHOD, &[callback]))? {
            on_finish(rt, stream, sv, error)?;
        }
        state.off(SYNC);
    } else {
        state.on(FINAL_CALLED | PREFINISHED);
        emit(rt, stream, &PREFINISH, &[])?;
    }
    Ok(())
}

/// Node's `finishMaybe`.
fn finish_maybe(rt: &mut Rt, stream: Value, sv: Value, state: &WritableState, sync: bool) -> PyResult<()> {
    if !need_finish(state) {
        return Ok(());
    }
    prefinish(rt, stream, sv, state)?;
    if state.pendingcb.get() == 0.0 {
        if sync {
            state.pendingcb.set(state.pendingcb.get() + 1.0);
            let tick = FINISH_MAYBE_TICK.get(rt)?;
            next_tick(rt, tick, &[stream, sv])?;
        } else if need_finish(state) {
            state.pendingcb.set(state.pendingcb.get() + 1.0);
            finish(rt, stream, state)?;
        }
    }
    Ok(())
}

static FINISH_MAYBE_TICK: Native = Native::new("", finish_maybe_tick);

/// `finishMaybe`'s deferred check.
fn finish_maybe_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (stream, sv) = (arg(args, 0), arg(args, 1));
    let state = require(rt, &sv)?;
    if need_finish(state) {
        finish(rt, stream, state)?;
    } else {
        state.pendingcb.set(state.pendingcb.get() - 1.0);
    }
    Ok(Value::UNDEFINED)
}

static FINISH_TICK: Native = Native::new("finish", finish_tick);

fn finish_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (stream, sv) = (arg(args, 0), arg(args, 1));
    let state = require(rt, &sv)?;
    finish(rt, stream, state)?;
    Ok(Value::UNDEFINED)
}

/// Node's `finish`: `'finish'`, then `autoDestroy`.
fn finish(rt: &mut Rt, stream: Value, state: &WritableState) -> PyResult<()> {
    state.pendingcb.set(state.pendingcb.get() - 1.0);
    state.on(FINISHED);
    call_finished_callbacks(rt, state, Value::NONE)?;
    emit(rt, stream, &FINISH, &[])?;
    if state.has(AUTO_DESTROY) {
        let rv = prop(rt, stream, &READABLE_STATE)?;
        let auto_destroy = match objects::native::get::<super::ReadableState>(&rv) {
            Some(readable) => {
                let ends = super::readable::ends(readable);
                readable.has(AUTO_DESTROY) && (ends.end_emitted || ends.disabled)
            }
            None if !js_truthy(rv) => true,
            None => {
                js_truthy(prop(rt, rv, &AUTO_DESTROY_FIELD)?)
                    && (js_truthy(prop(rt, rv, &END_EMITTED)?) || prop(rt, rv, &READABLE)? == Value::FALSE)
            }
        };
        if auto_destroy {
            call(rt, stream, &DESTROY, &[])?;
        }
    }
    Ok(())
}

/// Node's `callFinishedCallbacks`.
fn call_finished_callbacks(rt: &mut Rt, state: &WritableState, error: Value) -> PyResult<()> {
    if !state.has(ON_FINISHED) {
        return Ok(());
    }
    let callbacks = state.on_finished.get();
    state.on_finished.set_immediate(Value::NONE);
    state.off(ON_FINISHED);
    let count = array_len(rt, callbacks)?;
    for index in 0..count {
        let callback = array_get(rt, callbacks, index)?;
        invoke(rt, callback, &[error])?;
    }
    Ok(())
}

/// `Writable.prototype.destroy`: schedules failing the waiting callbacks, then destroys.
///
/// # Errors
/// What `destroy` throws.
pub(super) fn destroy_writable(rt: &mut Rt, stream: Value, error: Value, callback: Value) -> PyResult<()> {
    let sv = state_of(rt, stream)?;
    if let Some(state) = objects::native::get::<WritableState>(&sv)
        && owes_callbacks(state)
    {
        let tick = ERROR_BUFFER.get(rt)?;
        next_tick(rt, tick, &[sv])?;
    }
    destroy::destroy(rt, stream, error, callback)
}

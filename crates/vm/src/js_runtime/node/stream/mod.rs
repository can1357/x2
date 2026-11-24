//! Node's streams core, ported from Node v26's `lib/internal/streams/` (ADR 0200).
//!
//! The legacy `Stream`, `Readable`, `Writable`, `Duplex`, `Transform` and `PassThrough` are open
//! classes; their state lives in the sealed records `ReadableState` and `WritableState`,
//! stored in `_readableState` and `_writableState`. The records keep Node 26's `kState` bit
//! field in a `Cell<u32>` behind prototype accessors, so the state machines (`push`, `read`,
//! `flow`, `write`, `onwrite`, `finishMaybe`, …) read and write flags in place, while every
//! call Node makes through a property (`this.emit`, `this._read`, `dest.write`, a user
//! callback) still goes through lookup.
//!
//! The closures Node creates per stream (`state.onwrite`, the `pipe` handlers, `finished`'s
//! listeners, `destroy`'s callback) are native functions bound to the value they close over,
//! or callable records when they keep state of their own.
//!
//! `node:stream` (TS) adds what promises and async generators make: `Readable.from`, async
//! iteration, `pipeline`, `compose`, the operators and the WHATWG adapters. The errors and
//! string decoders the natives make come from `internal:streams`.

mod chunk;
mod destroy;
mod duplex;
mod eos;
mod legacy;
mod predicates;
mod readable;
mod writable;

use core::cell::Cell;

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, descr};

use super::{Key, call_method, get, is_native, is_nullish, set};
use crate::binding::{Member, MemberKind, OpenClass, Slot, This, native};
use crate::js_runtime::{call_this, is_callable, state_rt, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

pub(crate) use duplex::{Duplex, PassThrough, Transform};
pub(crate) use legacy::Stream;
pub(crate) use readable::{Readable, ReadableState};
pub(crate) use writable::{Writable, WritableState};

// The bits of `kState` both records share (`internal/streams/utils.js`).
const OBJECT_MODE: u32 = 1 << 0;
const ERROR_EMITTED: u32 = 1 << 1;
const AUTO_DESTROY: u32 = 1 << 2;
const EMIT_CLOSE: u32 = 1 << 3;
const DESTROYED: u32 = 1 << 4;
const CLOSED: u32 = 1 << 5;
const CLOSE_EMITTED: u32 = 1 << 6;
const ERRORED: u32 = 1 << 7;
const CONSTRUCTED: u32 = 1 << 8;

static READABLE_STATE: Key = Key::name("_readableState");
static WRITABLE_STATE: Key = Key::name("_writableState");
static EVENTS: Key = Key::name("_events");
static EMIT: Key = Key::name("emit");
static ON: Key = Key::name("on");
static ONCE: Key = Key::name("once");
static REMOVE_LISTENER: Key = Key::name("removeListener");
static LISTENER_COUNT: Key = Key::name("listenerCount");
static REMOVE_ALL_LISTENERS: Key = Key::name("removeAllListeners");
static DATA: Key = Key::name("data");
static END: Key = Key::name("end");
static ERROR: Key = Key::name("error");
static CLOSE: Key = Key::name("close");
static FINISH: Key = Key::name("finish");
static PREFINISH: Key = Key::name("prefinish");
static DRAIN: Key = Key::name("drain");
static READABLE: Key = Key::name("readable");
static WRITABLE: Key = Key::name("writable");
static PAUSE: Key = Key::name("pause");
static RESUME: Key = Key::name("resume");
static PIPE: Key = Key::name("pipe");
static UNPIPE: Key = Key::name("unpipe");
static READ: Key = Key::name("read");
static DESTROY: Key = Key::name("destroy");
static DESTROYED_KEY: Key = Key::name("destroyed");
static ERRORED_KEY: Key = Key::name("errored");
static SIGNAL: Key = Key::name("signal");
static OBJECT_MODE_KEY: Key = Key::name("objectMode");
static HIGH_WATER_MARK: Key = Key::name("highWaterMark");
static LENGTH_KEY: Key = Key::name("length");
static ENDED_KEY: Key = Key::name("ended");
static K_DESTROY: Key = Key::symbol("kDestroy");
static K_CONSTRUCT: Key = Key::symbol("kConstruct");
static K_IS_DESTROYED: Key = Key::registered("nodejs.stream.destroyed");

/// `defaultHighWaterMarkBytes` and `defaultHighWaterMarkObjectMode` (numbers), per
/// interpreter.
static DEFAULT_BYTES: StateKey = StateKey::new("js.node.stream.defaultHighWaterMarkBytes");
static DEFAULT_OBJECTS: StateKey = StateKey::new("js.node.stream.defaultHighWaterMarkObjectMode");

/// A native function the stream machinery hands to guest code: a `process.nextTick` callback
/// or a listener made once per interpreter ([`Native::get`]), or a closure bound to the value
/// it closes over ([`Native::bind`]), which its body receives first.
pub(super) struct Native {
    state: StateKey,
    def: MethodDef,
}

/// The body of a [`Native`]: the bound value and the call's arguments, which for a
/// [`Native::method`] start with the call's `this`.
type Body = fn(&mut Rt, Value, &[Value]) -> PyResult<Value>;

impl Native {
    /// A function named `name` whose body gets its bound value.
    pub(super) const fn new(name: &'static str, body: Body) -> Self {
        let entry = NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: body };
        Self { state: StateKey::new(name), def: MethodDef::method(name, entry) }
    }

    /// A function named `name` whose body gets the call's `this` as its first argument (a
    /// listener that reads its emitter).
    pub(super) const fn method(name: &'static str, body: Body) -> Self {
        let entry = NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: body };
        Self { state: StateKey::new(name), def: MethodDef::method(name, entry).with_js_receiver() }
    }

    /// The same function with the JavaScript `length` `length` (the parameters Node's
    /// closure declares, which `listener.length` shows).
    pub(super) const fn length(mut self, length: u16) -> Self {
        self.def = self.def.with_js_length(length);
        self
    }

    /// This interpreter's function object, made on first use.
    ///
    /// # Errors
    /// Allocation failures.
    pub(super) fn get(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let function = state_rt(rt, &self.state);
        if !function.is_unbound() {
            return Ok(function);
        }
        let function = descr::new_native_function(rt, &self.def, Value::NONE)?;
        vm_of(rt).set_state(&self.state, function);
        Ok(function)
    }

    /// A new function object closing over `bound`.
    ///
    /// # Errors
    /// Allocation failures.
    pub(super) fn bind(&'static self, rt: &mut Rt, bound: Value) -> PyResult<Value> {
        descr::new_native_function(rt, &self.def, bound)
    }
}

/// The function definition an open class gives the prototype key `key`: what a native
/// compares a looked-up method with before running its Rust body directly.
fn member(class: &'static OpenClass, key: &str) -> &'static MethodDef {
    class
        .prototype
        .iter()
        .find_map(|member: &'static Member| match member.kind {
            MemberKind::Method { def, .. } if member.key == key => Some(def),
            _ => None,
        })
        .expect("the open class declares this method")
}

/// `EventEmitter.prototype.emit`'s definition.
fn emit_def() -> &'static MethodDef {
    static DEF: std::sync::LazyLock<&'static MethodDef> = std::sync::LazyLock::new(|| member(super::events::EventEmitter::JS, "emit"));
    *DEF
}

/// `stream.emit(event, ...args)`, running the native `emit` directly when the stream has it.
///
/// # Errors
/// What `emit` or a listener throws.
pub(super) fn emit(rt: &mut Rt, stream: Value, event: &'static Key, args: &[Value]) -> PyResult<()> {
    let event = event.get(rt)?;
    emit_value(rt, stream, event, args)
}

/// [`emit`] of an event given as a value.
///
/// # Errors
/// What `emit` or a listener throws.
pub(super) fn emit_value(rt: &mut Rt, stream: Value, event: Value, args: &[Value]) -> PyResult<()> {
    let key = EMIT.get(rt)?;
    let method = get(rt, stream, key)?;
    if is_native(method, emit_def()) {
        return super::events::emit(rt, stream, event, args).map(drop);
    }
    if !is_callable(rt, method) {
        return Err(super::not_a_function(rt, key));
    }
    abi::rooted(rt, args.len() + 1, |rt, all| {
        all.set(0, event);
        all.copy_from_slice(1, args);
        call_this(rt, method, stream, all).map(drop)
    })
}

/// `obj[key]` for a static key.
///
/// # Errors
/// What the property read throws.
#[inline]
pub(super) fn prop(rt: &mut Rt, obj: Value, key: &'static Key) -> PyResult<Value> {
    let key = key.get(rt)?;
    get(rt, obj, key)
}

/// `obj[key] = value` for a static key.
///
/// # Errors
/// What the assignment throws.
#[inline]
pub(super) fn put(rt: &mut Rt, obj: Value, key: &'static Key, value: Value) -> PyResult<()> {
    let key = key.get(rt)?;
    set(rt, obj, key, value)
}

/// `obj[key](...args)` for a static key.
///
/// # Errors
/// What the lookup or the method throws.
#[inline]
pub(super) fn call(rt: &mut Rt, obj: Value, key: &'static Key, args: &[Value]) -> PyResult<Value> {
    let key = key.get(rt)?;
    call_method(rt, obj, key, args)
}

/// `callback(...args)` with `this` undefined.
///
/// # Errors
/// What the callback throws.
#[inline]
pub(super) fn invoke(rt: &mut Rt, callback: Value, args: &[Value]) -> PyResult<Value> {
    call_this(rt, callback, Value::UNDEFINED, args)
}

/// Whether `value` is a function (`typeof value === 'function'`).
#[inline]
pub(super) fn is_function(rt: &Rt, value: Value) -> bool {
    value.is_heap() && is_callable(rt, value)
}

/// `typeof obj[key] === 'function'`.
///
/// # Errors
/// What the property read throws.
pub(super) fn has_method(rt: &mut Rt, obj: Value, key: &'static Key) -> PyResult<bool> {
    let value = prop(rt, obj, key)?;
    Ok(is_function(rt, value))
}

/// Runs `body` as `try { … } catch (err)`: a JS exception comes back as `Ok(Err(err))`.
///
/// # Errors
/// An uncatchable exception.
pub(super) fn attempt<T>(rt: &mut Rt, body: impl FnOnce(&mut Rt) -> PyResult<T>) -> PyResult<Result<T, Value>> {
    match body(rt) {
        Ok(value) => Ok(Ok(value)),
        Err(_) => super::caught(rt).map(Err),
    }
}

/// The error `internal:streams`' factory `name(...args)` makes.
///
/// # Errors
/// Loading the module; what the factory throws.
pub(super) fn stream_error(rt: &mut Rt, name: &'static str, args: &[Value]) -> PyResult<Value> {
    crate::js_runtime::node::call_export(rt, "internal:streams", name, args)
}

/// Throws `internal:streams`' `name(...args)`.
#[cold]
pub(super) fn throw_stream_error(rt: &mut Rt, name: &'static str, args: &[Value]) -> objects::Raised {
    match stream_error(rt, name, args) {
        Ok(error) => super::throw(rt, error),
        Err(raised) => raised,
    }
}

/// `target[name] = value` as a writable, enumerable, configurable data property (the
/// statics Node assigns, such as `Readable.ReadableState`).
///
/// # Errors
/// What the definition throws.
pub(super) fn define_data(rt: &mut Rt, target: Value, name: &'static str, value: Value) -> PyResult<()> {
    use crate::js_runtime::properties::Descriptor;
    let key = text(rt, name)?;
    crate::js_runtime::open_class::define(rt, target, key, &Descriptor::full_data(value, true, true, true))
}

/// A JS string.
///
/// # Errors
/// Allocation failures.
pub(super) fn text(rt: &mut Rt, text: &'static str) -> PyResult<Value> {
    super::super::name(rt, text)
}

/// The integer `value` is (`Number.isInteger`).
pub(super) fn integer(value: Value) -> Option<f64> {
    if value.is_int() {
        return Some(value.as_int() as f64);
    }
    (value.is_float() && value.as_f64().is_finite() && value.as_f64().fract() == 0.0).then(|| value.as_f64())
}

/// What `destroy.js`, `end-of-stream.js` and the predicates read of either state record:
/// the bits both share and the `errored` value.
pub(super) trait Record {
    /// `kState`.
    fn bits(&self) -> &Cell<u32>;

    /// `kErroredValue`.
    fn errored_slot(&self) -> &Slot;

    /// Whether any of `bits` is set.
    #[inline]
    fn has(&self, bits: u32) -> bool {
        self.bits().get() & bits != 0
    }

    /// Sets `bits`.
    #[inline]
    fn on(&self, bits: u32) {
        let cell = self.bits();
        cell.set(cell.get() | bits);
    }

    /// Clears `bits`.
    #[inline]
    fn off(&self, bits: u32) {
        let cell = self.bits();
        cell.set(cell.get() & !bits);
    }

    /// The `errored` getter: the error, or `null`.
    fn errored(&self) -> Value {
        if self.has(ERRORED) { self.errored_slot().get() } else { Value::NONE }
    }

    /// The `errored` setter on the record `owner`: a truthy `error` is stored, a falsy one
    /// clears the flag.
    fn set_errored(&self, rt: &Rt, owner: Value, error: Value) {
        if crate::js_runtime::ops_helpers::js_truthy(error) {
            self.errored_slot().set(rt, This::new(owner), error);
            self.on(ERRORED);
        } else {
            self.off(ERRORED);
        }
    }
}

/// The record a state value is, readable or writable.
pub(super) fn record(value: &Value) -> Option<&dyn Record> {
    if let Some(state) = objects::native::get::<ReadableState>(value) {
        return Some(state);
    }
    objects::native::get::<WritableState>(value).map(|state| state as &dyn Record)
}

/// `stream._readableState` and `stream._writableState`.
///
/// # Errors
/// What the property reads throw.
pub(super) fn states(rt: &mut Rt, stream: Value) -> PyResult<(Value, Value)> {
    let r = prop(rt, stream, &READABLE_STATE)?;
    let w = prop(rt, stream, &WRITABLE_STATE)?;
    Ok((r, w))
}

/// `TypeError` for a stream whose state property (`name`) is not a state record.
#[cold]
pub(super) fn missing_state(rt: &mut Rt, value: Value, name: &str) -> objects::Raised {
    if is_nullish(value) {
        let shown = if value.is_undefined() { "undefined" } else { "null" };
        return crate::js_runtime::type_error(rt, format_args!("Cannot read properties of {shown} (reading 'Symbol(kState)')"));
    }
    crate::js_runtime::type_error(rt, format_args!("{name} is not a stream state"))
}

/// Node's `this._events ??= { close: undefined, … }`: an events object shaped for the
/// events a stream emits most.
///
/// # Errors
/// What reading or assigning `_events` throws.
pub(super) fn preset_events(rt: &mut Rt, stream: Value, names: &[&'static Key]) -> PyResult<()> {
    if !is_nullish(prop(rt, stream, &EVENTS)?) {
        return Ok(());
    }
    let table = super::new_object(rt)?;
    for name in names {
        put(rt, table, name, Value::UNDEFINED)?;
    }
    put(rt, stream, &EVENTS, table)
}

/// `if (typeof options[option] === 'function') stream[method] = options[option]` for each
/// pair, as the constructors take `read`, `write`, `destroy`, … from their options.
///
/// # Errors
/// What reading the options or assigning the methods throws.
pub(super) fn adopt(rt: &mut Rt, stream: Value, options: Value, pairs: &[(&'static Key, &'static Key)]) -> PyResult<()> {
    for &(option, method) in pairs {
        let value = prop(rt, options, option)?;
        if is_function(rt, value) {
            put(rt, stream, method, value)?;
        }
    }
    Ok(())
}

/// `array.length` of a JS array (a list) or array-like.
///
/// # Errors
/// What reading `length` throws.
pub(super) fn array_len(rt: &mut Rt, array: Value) -> PyResult<usize> {
    match Gc::<List>::exact(array) {
        Some(items) => Ok(list::len(items)),
        None => super::length(rt, array).map(|n| n as usize),
    }
}

/// `array[index]`.
///
/// # Errors
/// What the read throws.
pub(super) fn array_get(rt: &mut Rt, array: Value, index: usize) -> PyResult<Value> {
    match Gc::<List>::exact(array) {
        Some(items) => Ok(list::item_at(items, index).unwrap_or(Value::UNDEFINED)),
        None => get(rt, array, super::number(index as f64)),
    }
}

/// `array[index] = value` for an index inside the array.
///
/// # Errors
/// What the assignment throws.
pub(super) fn array_set(rt: &mut Rt, array: Value, index: usize, value: Value) -> PyResult<()> {
    match Gc::<List>::exact(array) {
        Some(items) if index < list::len(items) => list::setitem(rt, items, super::number(index as f64), value),
        _ => set(rt, array, super::number(index as f64), value),
    }
}

/// `array.push(value)`.
///
/// # Errors
/// What `push` throws.
pub(super) fn array_push(rt: &mut Rt, array: Value, value: Value) -> PyResult<()> {
    match Gc::<List>::exact(array) {
        Some(items) => list::append(rt, items, value),
        None => {
            let key = text(rt, "push")?;
            call_method(rt, array, key, &[value]).map(drop)
        }
    }
}

/// `array.unshift(value)`.
///
/// # Errors
/// What `unshift` throws.
pub(super) fn array_unshift(rt: &mut Rt, array: Value, value: Value) -> PyResult<()> {
    match Gc::<List>::exact(array) {
        Some(items) => list::insert(rt, items, 0, value),
        None => {
            let key = text(rt, "unshift")?;
            call_method(rt, array, key, &[value]).map(drop)
        }
    }
}

/// `array.splice(start, count)`, the result unused.
///
/// # Errors
/// What `splice` throws.
pub(super) fn array_remove(rt: &mut Rt, array: Value, start: usize, count: usize) -> PyResult<()> {
    match Gc::<List>::exact(array) {
        Some(items) => {
            let end = (start + count).min(list::len(items));
            list::replace_range_from_slice(rt, items, start.min(end), end, &[])
        }
        None => {
            let key = text(rt, "splice")?;
            let (start, count) = (super::number(start as f64), super::number(count as f64));
            call_method(rt, array, key, &[start, count]).map(drop)
        }
    }
}

/// `array.length = 0`.
///
/// # Errors
/// What the assignment throws.
pub(super) fn array_clear(rt: &mut Rt, array: Value) -> PyResult<()> {
    match Gc::<List>::exact(array) {
        Some(items) => {
            list::truncate(items, 0);
            Ok(())
        }
        None => {
            let key = text(rt, "length")?;
            set(rt, array, key, Value::int(0).expect("small"))
        }
    }
}

/// `ArrayPrototypeIndexOf(array, value)` for an object `value`.
///
/// # Errors
/// What reading the array throws.
pub(super) fn array_index_of(rt: &mut Rt, array: Value, value: Value) -> PyResult<Option<usize>> {
    let length = array_len(rt, array)?;
    for index in 0..length {
        if crate::js_runtime::ops_helpers::js_strict_eq(array_get(rt, array, index)?, value) {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// `getDefaultHighWaterMark(objectMode)`.
pub(super) fn default_high_water_mark(rt: &Rt, object_mode: bool) -> Value {
    let (key, default) = if object_mode { (&DEFAULT_OBJECTS, 16) } else { (&DEFAULT_BYTES, 65536) };
    let value = state_rt(rt, key);
    if value.is_unbound() { Value::int(default).expect("small") } else { value }
}

/// Node's `getHighWaterMark(state, options, duplexKey, isDuplex)`, `object_mode` being
/// `state.objectMode`.
///
/// # Errors
/// `ERR_INVALID_ARG_VALUE` for a negative or fractional mark; what reading the options throws.
pub(super) fn high_water_mark(rt: &mut Rt, options: Value, duplex_key: &'static Key, is_duplex: bool, object_mode: bool) -> PyResult<Value> {
    let mut mark = prop(rt, options, &HIGH_WATER_MARK)?;
    if is_nullish(mark) && is_duplex {
        mark = prop(rt, options, duplex_key)?;
    }
    if is_nullish(mark) {
        return Ok(default_high_water_mark(rt, object_mode));
    }
    match integer(mark) {
        Some(n) if n >= 0.0 => Ok(super::number(n)),
        _ => {
            let label = if is_duplex {
                let key = duplex_key.get(rt)?;
                let shown = crate::js_runtime::ops_helpers::to_text(rt, key)?;
                crate::js_runtime::new_str(rt, &format!("options.{shown}"))?
            } else {
                text(rt, "options.highWaterMark")?
            };
            Err(throw_stream_error(rt, "errHighWaterMark", &[label, mark]))
        }
    }
}

/// `getDefaultHighWaterMark(objectMode)`.
#[native(js = "getDefaultHighWaterMark")]
fn get_default_high_water_mark(rt: &mut Rt, object_mode: Value) -> Value {
    default_high_water_mark(rt, crate::js_runtime::ops_helpers::js_truthy(object_mode))
}

/// `setDefaultHighWaterMark(objectMode, value)`.
#[native(js = "setDefaultHighWaterMark")]
fn set_default_high_water_mark(rt: &mut Rt, object_mode: Value, value: Value) -> PyResult<()> {
    if !integer(value).is_some_and(|n| n >= 0.0) {
        let label = text(rt, "value")?;
        super::validate(rt, "validateInteger", &[value, label, Value::int(0).expect("small")])?;
    }
    let key = if crate::js_runtime::ops_helpers::js_truthy(object_mode) { &DEFAULT_OBJECTS } else { &DEFAULT_BYTES };
    vm_of(rt).set_state(key, value);
    Ok(())
}

/// The module functions `internal:node/stream` exports.
static FUNCTIONS: &[MethodDef] = &[
    get_default_high_water_mark::JS,
    set_default_high_water_mark::JS,
    destroy::destroyer::JS,
    destroy::error_or_destroy::JS,
    eos::finished::JS,
    eos::add_abort_signal::JS,
    eos::add_abort_signal_no_validate::JS,
    legacy::prepend_listener::JS,
    predicates::is_readable_node_stream::JS,
    predicates::is_writable_node_stream::JS,
    predicates::is_duplex_node_stream::JS,
    predicates::is_node_stream::JS,
    predicates::is_readable_stream::JS,
    predicates::is_writable_stream::JS,
    predicates::is_transform_stream::JS,
    predicates::is_web_stream::JS,
    predicates::is_iterable::JS,
    predicates::is_destroyed::JS,
    predicates::is_writable_ended::JS,
    predicates::is_writable_finished::JS,
    predicates::is_readable_ended::JS,
    predicates::is_readable_finished::JS,
    predicates::is_readable::JS,
    predicates::is_writable::JS,
    predicates::is_finished::JS,
    predicates::is_writable_errored::JS,
    predicates::is_readable_errored::JS,
    predicates::is_closed::JS,
    predicates::is_outgoing_message::JS,
    predicates::is_server_response::JS,
    predicates::is_server_request::JS,
    predicates::will_emit_close::JS,
    predicates::is_disturbed::JS,
    predicates::is_errored::JS,
    readable::from_list::JS,
];

/// Exports the stream classes, the state records and the stream functions to
/// `internal:node/stream`.
///
/// # Errors
/// Errors raised while the classes are built.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let classes: [(&'static str, &'static OpenClass); 6] = [
        ("Stream", Stream::JS),
        ("Readable", Readable::JS),
        ("Writable", Writable::JS),
        ("Duplex", Duplex::JS),
        ("Transform", Transform::JS),
        ("PassThrough", PassThrough::JS),
    ];
    for (name, class) in classes {
        let class = class.install(vm)?;
        super::export(&mut vm.rt, module, name, class)?;
    }
    let class = ReadableState::JS.install(vm)?;
    super::export(&mut vm.rt, module, "ReadableState", class)?;
    let class = WritableState::JS.install(vm)?;
    super::export(&mut vm.rt, module, "WritableState", class)?;
    super::export_functions(&mut vm.rt, module, FUNCTIONS)
}

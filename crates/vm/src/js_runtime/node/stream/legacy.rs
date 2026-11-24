//! The legacy `Stream`, ported from Node v26's `lib/internal/streams/legacy.js`: the base of
//! every stream class, an `EventEmitter` with the old `pipe` that predates `Readable`.

use core::cell::Cell;

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, PyResult, Rt};

use super::super::{Key, get, set};
use super::{CLOSE, DATA, DRAIN, END, ERROR, EVENTS, LISTENER_COUNT, Native, ON, PAUSE, PIPE, READABLE, REMOVE_LISTENER, RESUME, WRITABLE, call, emit, has_method, is_function, prop};
use crate::binding::{Slot, This, class_alloc, native};
use crate::js_runtime::ops_helpers::js_truthy;
use crate::js_runtime::{arg, call_this, proxy, state_rt, vm_of};
use crate::registry::StateKey;

static PREPEND_LISTENER: Key = Key::name("prependListener");
static IS_STDIO: Key = Key::name("_isStdio");
static END_METHOD: Key = Key::name("end");
static WRITE: Key = Key::name("write");
static DESTROY: Key = Key::name("destroy");
static UNSHIFT: Key = Key::name("unshift");

/// `Stream.prototype`, whose `on`/`removeListener` the readable side calls as Node's
/// `Stream.prototype.on.call(this, …)` does.
static PROTOTYPE: StateKey = StateKey::new("js.node.stream.Stream.prototype");

/// Node's legacy `Stream`.
pub(crate) struct Stream;

#[native(js, open, module = "stream", extends = super::super::events::EventEmitter, fields = ["_events", "_eventsCount", "_maxListeners"])]
impl Stream {
    /// `new Stream(opts)`, `Stream.call(this, opts)`: `EventEmitter.call(this, opts)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<()> {
        init(rt, this.value(), options)
    }

    /// The legacy `pipe`: writes `'data'` to `dest`, pausing on backpressure.
    fn pipe(this: This, rt: &mut Rt, dest: Value, options: Value) -> PyResult<Value> {
        pipe(rt, this.value(), dest, options)
    }

    /// The events with listeners (`undefined` entries of a preset `_events` skipped).
    fn event_names(this: This, rt: &mut Rt) -> PyResult<Value> {
        let events = prop(rt, this.value(), &EVENTS)?;
        let keys = proxy::own_keys(rt, events)?;
        let keys = keys.value(rt);
        let names = list::from_slice(rt, &[])?;
        let names_list = Gc::<List>::exact(names).expect("fresh list");
        let mut index = 0;
        while let Some(key) = Gc::<List>::exact(keys).and_then(|keys| list::item_at(keys, index)) {
            index += 1;
            let handler = get(rt, events, key)?;
            let listed = match Gc::<List>::exact(handler) {
                Some(listeners) => list::len(listeners) > 0,
                None => is_function(rt, handler),
            };
            if listed {
                list::append(rt, names_list, key)?;
            }
        }
        Ok(names)
    }

    /// Remembers `Stream.prototype`.
    #[native(setup)]
    fn setup(rt: &mut Rt, _class: Value, prototype: Value) -> PyResult<()> {
        vm_of(rt).set_state(&PROTOTYPE, prototype);
        Ok(())
    }
}

/// `Stream.call(this, options)`: `EventEmitter.call(this, options)`.
///
/// # Errors
/// What the emitter's initializer throws.
pub(super) fn init(rt: &mut Rt, stream: Value, options: Value) -> PyResult<()> {
    let class = super::super::events::EventEmitter::JS.install(vm_of(rt))?;
    call_this(rt, class, stream, &[options]).map(drop)
}

/// `Stream.prototype[key]`, looked up when called as Node does.
///
/// # Errors
/// What the lookup throws.
pub(super) fn prototype_method(rt: &mut Rt, key: &'static Key) -> PyResult<Value> {
    let prototype = state_rt(rt, &PROTOTYPE);
    let prototype = if prototype.is_unbound() {
        let class = Stream::JS.install(vm_of(rt))?;
        let key = super::text(rt, "prototype")?;
        get(rt, class, key)?
    } else {
        prototype
    };
    prop(rt, prototype, key)
}

/// Node's `prependListener(emitter, event, fn)`, for emitters without `prependListener`.
///
/// # Errors
/// What the emitter's methods throw.
pub(super) fn prepend(rt: &mut Rt, emitter: Value, event: Value, listener: Value) -> PyResult<Value> {
    if has_method(rt, emitter, &PREPEND_LISTENER)? {
        return call(rt, emitter, &PREPEND_LISTENER, &[event, listener]);
    }
    let events = prop(rt, emitter, &EVENTS)?;
    let existing = if js_truthy(events) { get(rt, events, event)? } else { Value::UNDEFINED };
    if !js_truthy(existing) {
        return call(rt, emitter, &ON, &[event, listener]);
    }
    if Gc::<List>::exact(existing).is_some() {
        return call(rt, existing, &UNSHIFT, &[listener]);
    }
    let pair = list::from_slice(rt, &[listener, existing])?;
    set(rt, events, event, pair)?;
    Ok(Value::UNDEFINED)
}

/// `prependListener(emitter, event, fn)`.
#[native(js = "prependListener")]
pub(super) fn prepend_listener(rt: &mut Rt, emitter: Value, event: Value, listener: Value) -> PyResult<Value> {
    prepend(rt, emitter, event, listener)
}

/// What one legacy `pipe` call closes over.
#[native(module = "stream", name = "LegacyPipe")]
struct LegacyPipe {
    source: Value,
    dest: Value,
    did_on_end: Cell<bool>,
    on_data: Slot,
    on_drain: Slot,
    on_end: Slot,
    on_close: Slot,
    on_source_error: Slot,
    on_dest_error: Slot,
    cleanup: Slot,
}

/// The listeners a legacy `pipe` call adds.
#[native(js)]
impl LegacyPipe {}

fn legacy_of(record: &Value) -> &LegacyPipe {
    objects::native::get::<LegacyPipe>(record).expect("bound to a legacy pipe")
}

static LEGACY_DATA: Native = Native::new("ondata", legacy_on_data);
static LEGACY_DRAIN: Native = Native::new("ondrain", legacy_on_drain);
static LEGACY_END: Native = Native::new("onend", legacy_on_end);
static LEGACY_CLOSE: Native = Native::new("onclose", legacy_on_close);
static LEGACY_SOURCE_ERROR: Native = Native::new("onerror", legacy_on_source_error);
static LEGACY_DEST_ERROR: Native = Native::new("onerror", legacy_on_dest_error);
static LEGACY_CLEANUP: Native = Native::new("cleanup", legacy_cleanup);

/// `Stream.prototype.pipe`.
fn pipe(rt: &mut Rt, source: Value, dest: Value, options: Value) -> PyResult<Value> {
    let class = LegacyPipe::JS.install(vm_of(rt))?;
    let record = class_alloc(
        rt,
        class,
        LegacyPipe {
            source,
            dest,
            did_on_end: Cell::new(false),
            on_data: Slot::new(Value::UNDEFINED),
            on_drain: Slot::new(Value::UNDEFINED),
            on_end: Slot::new(Value::UNDEFINED),
            on_close: Slot::new(Value::UNDEFINED),
            on_source_error: Slot::new(Value::UNDEFINED),
            on_dest_error: Slot::new(Value::UNDEFINED),
            cleanup: Slot::new(Value::UNDEFINED),
        },
    )?;
    let handlers = legacy_of(&record);
    let owner = This::new(record);
    for (slot, native) in [
        (&handlers.on_data, &LEGACY_DATA),
        (&handlers.on_drain, &LEGACY_DRAIN),
        (&handlers.on_end, &LEGACY_END),
        (&handlers.on_close, &LEGACY_CLOSE),
        (&handlers.on_source_error, &LEGACY_SOURCE_ERROR),
        (&handlers.on_dest_error, &LEGACY_DEST_ERROR),
        (&handlers.cleanup, &LEGACY_CLEANUP),
    ] {
        let function = native.bind(rt, record)?;
        slot.set(rt, owner, function);
    }
    let listen = |rt: &mut Rt, target: Value, event: &'static Key, listener: Value| -> PyResult<()> {
        let event = event.get(rt)?;
        call(rt, target, &ON, &[event, listener]).map(drop)
    };
    listen(rt, source, &DATA, handlers.on_data.get())?;
    listen(rt, dest, &DRAIN, handlers.on_drain.get())?;
    let end_option = if js_truthy(options) { prop(rt, options, &END_METHOD)? } else { Value::UNDEFINED };
    if !js_truthy(prop(rt, dest, &IS_STDIO)?) && end_option != Value::FALSE {
        listen(rt, source, &END, handlers.on_end.get())?;
        listen(rt, source, &CLOSE, handlers.on_close.get())?;
    }
    let event = ERROR.get(rt)?;
    prepend(rt, source, event, handlers.on_source_error.get())?;
    prepend(rt, dest, event, handlers.on_dest_error.get())?;
    let cleanup = handlers.cleanup.get();
    listen(rt, source, &END, cleanup)?;
    listen(rt, source, &CLOSE, cleanup)?;
    listen(rt, dest, &CLOSE, cleanup)?;
    emit(rt, dest, &PIPE, &[source])?;
    Ok(dest)
}

/// `ondata(chunk)`.
fn legacy_on_data(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let pipe = legacy_of(&record);
    let (source, dest) = (pipe.source, pipe.dest);
    if js_truthy(prop(rt, dest, &WRITABLE)?)
        && call(rt, dest, &WRITE, &[arg(args, 0)])? == Value::FALSE
        && js_truthy(prop(rt, source, &PAUSE)?)
    {
        call(rt, source, &PAUSE, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `ondrain()`.
fn legacy_on_drain(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let source = legacy_of(&record).source;
    if js_truthy(prop(rt, source, &READABLE)?) && js_truthy(prop(rt, source, &RESUME)?) {
        call(rt, source, &RESUME, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `onend()`: `dest.end()` once.
fn legacy_on_end(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let pipe = legacy_of(&record);
    if !pipe.did_on_end.replace(true) {
        call(rt, pipe.dest, &END_METHOD, &[])?;
    }
    Ok(Value::UNDEFINED)
}

/// `onclose()`: `dest.destroy()` once.
fn legacy_on_close(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let pipe = legacy_of(&record);
    if !pipe.did_on_end.replace(true) && has_method(rt, pipe.dest, &DESTROY)? {
        call(rt, pipe.dest, &DESTROY, &[])?;
    }
    Ok(Value::UNDEFINED)
}

fn legacy_on_source_error(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let source = legacy_of(&record).source;
    legacy_on_error(rt, record, source, arg(args, 0))
}

fn legacy_on_dest_error(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let dest = legacy_of(&record).dest;
    legacy_on_error(rt, record, dest, arg(args, 0))
}

/// `onerror(er)` on `emitter`: cleans up, then rethrows through `'error'` when nobody else
/// listens.
fn legacy_on_error(rt: &mut Rt, record: Value, emitter: Value, error: Value) -> PyResult<Value> {
    legacy_cleanup(rt, record, &[])?;
    let count = prop(rt, emitter, &LISTENER_COUNT)?;
    if count.is_heap() {
        let event = ERROR.get(rt)?;
        let count = call_this(rt, count, emitter, &[event])?;
        if super::super::number_is(count, 0) {
            emit(rt, emitter, &ERROR, &[error])?;
        }
    }
    Ok(Value::UNDEFINED)
}

/// `cleanup()`: removes every listener the pipe added.
fn legacy_cleanup(rt: &mut Rt, record: Value, _: &[Value]) -> PyResult<Value> {
    let pipe = legacy_of(&record);
    let (source, dest) = (pipe.source, pipe.dest);
    let remove = |rt: &mut Rt, target: Value, event: &'static Key, listener: Value| -> PyResult<()> {
        let event = event.get(rt)?;
        call(rt, target, &REMOVE_LISTENER, &[event, listener]).map(drop)
    };
    remove(rt, source, &DATA, pipe.on_data.get())?;
    remove(rt, dest, &DRAIN, pipe.on_drain.get())?;
    remove(rt, source, &END, pipe.on_end.get())?;
    remove(rt, source, &CLOSE, pipe.on_close.get())?;
    remove(rt, source, &ERROR, pipe.on_source_error.get())?;
    remove(rt, dest, &ERROR, pipe.on_dest_error.get())?;
    let cleanup = pipe.cleanup.get();
    remove(rt, source, &END, cleanup)?;
    remove(rt, source, &CLOSE, cleanup)?;
    remove(rt, dest, &CLOSE, cleanup)?;
    Ok(Value::UNDEFINED)
}

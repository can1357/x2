//! `EventEmitter`, ported from Node v26's `lib/events.js` (ADR 0200).
//!
//! An open class: instances are ordinary objects with Node's own properties (`_events`, a
//! null-prototype object mapping each event to its listener or an array of listeners;
//! `_eventsCount`; `_maxListeners`; `Symbol(shapeMode)`; `Symbol(kCapture)`), and every
//! method works on any receiver, including one never constructed (a mixin), as Node's do.
//!
//! Node copies a listener array before changing it while an `emit` walks it
//! (`ensureMutableListenerArray`, its `kEmitting` count). Here the arrays being walked sit on
//! a per-interpreter stack instead of carrying a symbol-keyed counter.
//!
//! The cold paths stay in TS (`internal:events`): the leak warning, the error for an
//! unhandled `error` event that is not an `Error`, and capturing a rejection.

use core::cell::Cell;

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{Gc, PyResult, Rt};

use super::{Field, Key, add_number, call_method, delete, get, is_nullish, length, new_null_object, number_is, set, str_is, validate};
use crate::binding::{Slot, This, native};
use crate::js_runtime::ops_helpers::{instance_of, js_truthy};
use crate::js_runtime::properties::Property;
use crate::js_runtime::{JS_ERROR_TYPE, call_this, exact_property_dict, is_callable, proxy, registered, state_rt, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

static EVENTS: Field = Field::new("_events");
static EVENTS_COUNT: Field = Field::new("_eventsCount");
static MAX_LISTENERS: Field = Field::new("_maxListeners");
static CAPTURE: Key = Key::symbol("kCapture");
static SHAPE_MODE: Key = Key::symbol("shapeMode");
static ERROR_MONITOR: Key = Key::symbol("events.errorMonitor");
static REJECTION: Key = Key::registered("nodejs.rejection");
static MAX_TARGET_LISTENERS: Key = Key::symbol("events.maxEventTargetListeners");
static MAX_TARGET_WARNED: Key = Key::symbol("events.maxEventTargetListenersWarned");
static ERROR: Key = Key::name("error");
static NEW_LISTENER: Key = Key::name("newListener");
static REMOVE_LISTENER: Key = Key::name("removeListener");
static LISTENER: Key = Key::name("listener");
static WARNED: Key = Key::name("warned");
static EMIT: Key = Key::name("emit");
static PREPEND: Key = Key::name("prependListener");
static ON: Key = Key::name("on");
static CAPTURE_OPTION: Key = Key::name("captureRejections");

/// `defaultMaxListeners` (a number), per interpreter.
static DEFAULT_MAX: StateKey = StateKey::new("js.node.events.defaultMaxListeners");
/// `EventEmitter.prototype`, whose `kCapture` is the default for new emitters.
static PROTOTYPE: StateKey = StateKey::new("js.node.events.prototype");
/// The listener arrays an `emit` is walking (a list used as a stack).
static EMITTING: StateKey = StateKey::new("js.node.events.emitting");

/// Node's `EventEmitter`.
pub(crate) struct EventEmitter;

#[native(js, open, module = "events", fields = ["_events", "_eventsCount", "_maxListeners", "[shapeMode]", "[kCapture]"])]
impl EventEmitter {
    /// `new EventEmitter(opts)`, `EventEmitter.call(this, opts)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, opts: Value) -> PyResult<()> {
        init(rt, this.value(), opts)
    }

    /// `EventEmitter.init`: initializes the receiver as the constructor does.
    #[native(class, js = "init")]
    fn init_receiver(this: This, rt: &mut Rt, opts: Value) -> PyResult<()> {
        init(rt, this.value(), opts)
    }

    /// Sets the receiver's listener limit.
    fn set_max_listeners(this: This, rt: &mut Rt, n: Value) -> PyResult<This> {
        if !is_count(n) {
            let label = super::super::new_str(rt, "setMaxListeners")?;
            validate(rt, "validateNumber", &[n, label, Value::int(0).expect("small")])?;
        }
        MAX_LISTENERS.set(rt, this.value(), n)?;
        Ok(this)
    }

    /// The receiver's listener limit.
    fn get_max_listeners(this: This, rt: &mut Rt) -> PyResult<Value> {
        max_listeners(rt, this.value())
    }

    /// Calls the listeners of `event` with `args`; whether there were any.
    fn emit(this: This, rt: &mut Rt, event: Value, args: &[Value]) -> PyResult<bool> {
        emit(rt, this.value(), event, args)
    }

    /// Appends `listener` to `event`'s listeners.
    #[native(alias = "on")]
    fn add_listener(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<This> {
        add_listener(rt, this.value(), event, listener, false)?;
        Ok(this)
    }

    /// Puts `listener` first among `event`'s listeners.
    fn prepend_listener(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<This> {
        add_listener(rt, this.value(), event, listener, true)?;
        Ok(this)
    }

    /// Adds a listener that removes itself before its first call.
    fn once(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<This> {
        check_listener(rt, listener)?;
        let wrapped = once_wrap(rt, this.value(), event, listener)?;
        let on = ON.get(rt)?;
        call_method(rt, this.value(), on, &[event, wrapped])?;
        Ok(this)
    }

    /// As `once`, first among the listeners.
    fn prepend_once_listener(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<This> {
        check_listener(rt, listener)?;
        let wrapped = once_wrap(rt, this.value(), event, listener)?;
        let prepend = PREPEND.get(rt)?;
        call_method(rt, this.value(), prepend, &[event, wrapped])?;
        Ok(this)
    }

    /// Removes the most recently added `listener` of `event`.
    #[native(alias = "off")]
    fn remove_listener(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<This> {
        remove_listener(rt, this.value(), event, listener)?;
        Ok(this)
    }

    /// Removes every listener of the event named by the optional argument, or of all events.
    fn remove_all_listeners(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<This> {
        remove_all_listeners(rt, this.value(), args.first().copied())?;
        Ok(this)
    }

    /// A copy of `event`'s listeners, `once` wrappers unwrapped.
    fn listeners(this: This, rt: &mut Rt, event: Value) -> PyResult<Value> {
        listeners(rt, this.value(), event, true)
    }

    /// A copy of `event`'s listeners as registered.
    fn raw_listeners(this: This, rt: &mut Rt, event: Value) -> PyResult<Value> {
        listeners(rt, this.value(), event, false)
    }

    /// How many listeners `event` has, or how many of them are `listener`.
    fn listener_count(this: This, rt: &mut Rt, event: Value, listener: Value) -> PyResult<Value> {
        listener_count(rt, this.value(), event, listener).map(|count| super::number(count as f64))
    }

    /// The events with listeners (`Reflect.ownKeys(this._events)`).
    fn event_names(this: This, rt: &mut Rt) -> PyResult<Value> {
        let count = EVENTS_COUNT.get(rt, this.value())?;
        if !greater_than_zero(count) {
            return list::from_slice(rt, &[]);
        }
        let events = EVENTS.get(rt, this.value())?;
        proxy::own_keys(rt, events).map(|keys| keys.value(rt))
    }

    /// `EventEmitter.defaultMaxListeners`.
    #[getter]
    #[native(enumerable)]
    fn default_max_listeners(rt: &mut Rt) -> Value {
        default_max(rt)
    }

    #[setter]
    fn set_default_max_listeners(rt: &mut Rt, n: Value) -> PyResult<()> {
        if !is_count(n) {
            let label = super::super::new_str(rt, "defaultMaxListeners")?;
            validate(rt, "validateNumber", &[n, label, Value::int(0).expect("small")])?;
        }
        vm_of(rt).set_state(&DEFAULT_MAX, n);
        Ok(())
    }

    /// `EventEmitter.captureRejections`: `EventEmitter.prototype[kCapture]`.
    #[getter]
    #[native(enumerable)]
    fn capture_rejections(rt: &mut Rt) -> PyResult<Value> {
        let prototype = state_rt(rt, &PROTOTYPE);
        let key = CAPTURE.get(rt)?;
        get(rt, prototype, key)
    }

    #[setter]
    fn set_capture_rejections(rt: &mut Rt, value: Value) -> PyResult<()> {
        if !value.is_bool() {
            let label = super::super::new_str(rt, "EventEmitter.captureRejections")?;
            validate(rt, "validateBoolean", &[value, label])?;
        }
        let prototype = state_rt(rt, &PROTOTYPE);
        let key = CAPTURE.get(rt)?;
        set(rt, prototype, key, value)
    }

    /// The data properties of the class and its prototype, in Node's order.
    #[native(setup)]
    fn setup(rt: &mut Rt, class: Value, prototype: Value) -> PyResult<()> {
        use crate::js_runtime::open_class::define;
        use crate::js_runtime::properties::Descriptor;
        vm_of(rt).set_state(&PROTOTYPE, prototype);
        if state_rt(rt, &DEFAULT_MAX).is_unbound() {
            vm_of(rt).set_state(&DEFAULT_MAX, Value::int(10).expect("small"));
        }
        let data = |rt: &mut Rt, target: Value, key: Value, value: Value| {
            define(rt, target, key, &Descriptor::full_data(value, true, true, true))
        };
        let key = super::super::name(rt, "EventEmitter")?;
        data(rt, class, key, class)?;
        let key = super::super::name(rt, "usingDomains")?;
        data(rt, class, key, Value::FALSE)?;
        let (key, symbol) = (super::super::name(rt, "captureRejectionSymbol")?, REJECTION.get(rt)?);
        data(rt, class, key, symbol)?;
        let (key, symbol) = (super::super::name(rt, "errorMonitor")?, ERROR_MONITOR.get(rt)?);
        data(rt, class, key, symbol)?;
        for (name, symbol) in [("kMaxEventTargetListeners", &MAX_TARGET_LISTENERS), ("kMaxEventTargetListenersWarned", &MAX_TARGET_WARNED)] {
            let (key, symbol) = (super::super::name(rt, name)?, symbol.get(rt)?);
            define(rt, class, key, &Descriptor::full_data(symbol, false, false, false))?;
        }
        let key = CAPTURE.get(rt)?;
        define(rt, prototype, key, &Descriptor::full_data(Value::FALSE, true, false, false))?;
        let key = EVENTS.key(rt)?;
        data(rt, prototype, key, Value::UNDEFINED)?;
        let key = EVENTS_COUNT.key(rt)?;
        data(rt, prototype, key, Value::int(0).expect("small"))?;
        let key = MAX_LISTENERS.key(rt)?;
        data(rt, prototype, key, Value::UNDEFINED)
    }
}

/// Exports `EventEmitter` and the event symbols to `internal:node/events`.
///
/// # Errors
/// Errors raised while the class is built.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let class = EventEmitter::JS.install(vm)?;
    let rt = &mut vm.rt;
    super::export(rt, module, "EventEmitter", class)?;
    let capture = CAPTURE.get(rt)?;
    super::export(rt, module, "kCapture", capture)?;
    let monitor = ERROR_MONITOR.get(rt)?;
    super::export(rt, module, "kErrorMonitor", monitor)?;
    let shape = SHAPE_MODE.get(rt)?;
    super::export(rt, module, "kShapeMode", shape)?;
    let class = OnceWrapper::JS.install(vm)?;
    super::export(&mut vm.rt, module, "OnceWrapper", class)
}

/// Node's `EventEmitter.init(opts)` on `this`.
fn init(rt: &mut Rt, this: Value, opts: Value) -> PyResult<()> {
    let events = EVENTS.get(rt, this)?;
    let fresh = events.is_undefined() || {
        let prototype = proxy::get_prototype_of(rt, this)?;
        events == EVENTS.get(rt, prototype)?
    };
    let shape = SHAPE_MODE.get(rt)?;
    if fresh {
        let table = new_null_object(rt)?;
        EVENTS.set(rt, this, table)?;
        EVENTS_COUNT.set(rt, this, Value::int(0).expect("small"))?;
        set(rt, this, shape, Value::FALSE)?;
    } else {
        set(rt, this, shape, Value::TRUE)?;
    }
    let max = MAX_LISTENERS.get(rt, this)?;
    if !js_truthy(max) {
        MAX_LISTENERS.set(rt, this, Value::UNDEFINED)?;
    }
    let capture_key = CAPTURE.get(rt)?;
    let requested = if is_nullish(opts) {
        Value::UNDEFINED
    } else {
        let key = CAPTURE_OPTION.get(rt)?;
        get(rt, opts, key)?
    };
    let capture = if js_truthy(requested) {
        if !requested.is_bool() {
            let label = super::super::new_str(rt, "options.captureRejections")?;
            validate(rt, "validateBoolean", &[requested, label])?;
        }
        Value::TRUE
    } else {
        let prototype = state_rt(rt, &PROTOTYPE);
        get(rt, prototype, capture_key)?
    };
    set(rt, this, capture_key, capture)
}

/// Whether `n` passes `validateNumber(n, name, 0)`: a number, not NaN, at least 0.
fn is_count(n: Value) -> bool {
    if n.is_int() {
        return n.as_int() >= 0;
    }
    n.is_float() && n.as_f64() >= 0.0
}

/// `n > 0` for the number `_eventsCount` normally is.
fn greater_than_zero(n: Value) -> bool {
    (n.is_int() && n.as_int() > 0) || (n.is_float() && n.as_f64() > 0.0)
}

fn default_max(rt: &Rt) -> Value {
    let value = state_rt(rt, &DEFAULT_MAX);
    if value.is_unbound() { Value::int(10).expect("small") } else { value }
}

/// Node's `_getMaxListeners`.
fn max_listeners(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let max = MAX_LISTENERS.get(rt, this)?;
    Ok(if max.is_undefined() { default_max(rt) } else { max })
}

/// `validateFunction(listener, 'listener')`.
fn check_listener(rt: &mut Rt, listener: Value) -> PyResult<()> {
    if is_callable(rt, listener) {
        return Ok(());
    }
    let label = super::super::new_str(rt, "listener")?;
    validate(rt, "validateFunction", &[listener, label])
}

/// `events[key]` for the `_events` object, a direct probe when it is a plain table.
fn event_get(rt: &mut Rt, events: Value, key: Value) -> PyResult<Value> {
    if let Some(table) = plain_table(rt, events, key) {
        match dict::probe_first_str(rt, table, key).or_else(|| dict::lookup_fast(rt, table, key)) {
            Some(Some(handler)) => return Ok(handler),
            Some(None) => return Ok(Value::UNDEFINED),
            None => {}
        }
    }
    get(rt, events, key)
}

/// `events[key] = value`.
fn event_set(rt: &mut Rt, events: Value, key: Value, value: Value) -> PyResult<()> {
    if let Some(table) = plain_table(rt, events, key) {
        return dict::setitem(rt, table, key, value);
    }
    set(rt, events, key, value)
}

/// `delete events[key]`.
fn event_delete(rt: &mut Rt, events: Value, key: Value) -> PyResult<()> {
    if let Some(table) = plain_table(rt, events, key) {
        return dict::delitem_if(rt, table, key, |_, _| true).map(drop);
    }
    delete(rt, events, key).map(drop)
}

/// The storage of a null-prototype `_events` object keyed by a string: its own properties
/// are the dict's entries and it inherits nothing.
fn plain_table(rt: &Rt, events: Value, key: Value) -> Option<Gc<Dict>> {
    if !key.is_str() {
        return None;
    }
    let table = exact_property_dict(rt, events)?;
    crate::js_runtime::properties::prototype(rt, table)
        .is_some_and(Value::is_none)
        .then_some(table)
}

/// Whether `value` is the `error` event name.
fn is_error_event(rt: &mut Rt, value: Value) -> PyResult<bool> {
    Ok(value == ERROR.get(rt)? || str_is(value, "error"))
}

/// Node's `EventEmitter.prototype.emit`.
pub(crate) fn emit(rt: &mut Rt, this: Value, event: Value, args: &[Value]) -> PyResult<bool> {
    let mut do_error = is_error_event(rt, event)?;
    let events = EVENTS.get(rt, this)?;
    if !events.is_undefined() {
        if do_error {
            let monitor = ERROR_MONITOR.get(rt)?;
            if !event_get(rt, events, monitor)?.is_undefined() {
                let emit = EMIT.get(rt)?;
                abi::rooted(rt, args.len() + 1, |rt, all| {
                    all.set(0, monitor);
                    all.copy_from_slice(1, args);
                    call_method(rt, this, emit, all)
                })?;
            }
            let error = ERROR.get(rt)?;
            do_error = event_get(rt, events, error)?.is_undefined();
        }
    } else if !do_error {
        return Ok(false);
    }
    if do_error {
        return Err(unhandled_error(rt, args.first().copied().unwrap_or(Value::UNDEFINED)));
    }
    let handler = event_get(rt, events, event)?;
    if handler.is_undefined() {
        return Ok(false);
    }
    if is_callable(rt, handler) {
        let result = call_this(rt, handler, this, args)?;
        if !is_nullish(result) {
            add_catch(rt, this, result, event, args)?;
        }
        return Ok(true);
    }
    emit_all(rt, this, event, handler, args)?;
    Ok(true)
}

/// Calls every listener of the array `handler`, reading its length afresh each step as Node
/// does; while it runs, the array is on the emitting stack.
fn emit_all(rt: &mut Rt, this: Value, event: Value, handler: Value, args: &[Value]) -> PyResult<()> {
    let stack = emitting(rt)?;
    list::append(rt, stack, handler)?;
    let depth = list::len(stack);
    let walked = (|| {
        let mut index = 0;
        loop {
            let listener = match Gc::<List>::exact(handler) {
                Some(items) => match list::item_at(items, index) {
                    Some(listener) => listener,
                    None => return Ok(()),
                },
                None => {
                    let length = length(rt, handler)?;
                    if index as f64 >= length {
                        return Ok(());
                    }
                    let key = super::number(index as f64);
                    get(rt, handler, key)?
                }
            };
            let result = call_this(rt, listener, this, args)?;
            if !is_nullish(result) {
                add_catch(rt, this, result, event, args)?;
            }
            index += 1;
        }
    })();
    list::truncate(stack, depth - 1);
    walked
}

/// The per-interpreter stack of listener arrays being emitted.
fn emitting(rt: &mut Rt) -> PyResult<Gc<List>> {
    let stack = state_rt(rt, &EMITTING);
    if let Some(stack) = Gc::<List>::exact(stack) {
        return Ok(stack);
    }
    let stack = list::from_slice(rt, &[])?;
    vm_of(rt).set_state(&EMITTING, stack);
    Ok(Gc::<List>::exact(stack).expect("fresh list"))
}

/// Node's `ensureMutableListenerArray`: `existing`, or a copy put in its place when an emit
/// is walking it.
fn mutable_listeners(rt: &mut Rt, events: Value, event: Value, existing: Value) -> PyResult<Value> {
    let stack = emitting(rt)?;
    // SAFETY: the slice is read before anything can allocate.
    let walked = unsafe { list::items_slice(&stack) }.contains(&existing);
    if !walked {
        return Ok(existing);
    }
    let copy = clone_listeners(rt, existing)?;
    let warned = WARNED.get(rt)?;
    if js_truthy(get(rt, existing, warned)?) {
        set(rt, copy, warned, Value::TRUE)?;
    }
    event_set(rt, events, event, copy)?;
    Ok(copy)
}

/// `ArrayPrototypeSlice(listeners)` of a listener array.
fn clone_listeners(rt: &mut Rt, listeners: Value) -> PyResult<Value> {
    match Gc::<List>::exact(listeners) {
        Some(items) => list::copy_range(rt, items, 0, list::len(items)),
        None => {
            let slice = super::super::name(rt, "slice")?;
            call_method(rt, listeners, slice, &[])
        }
    }
}

/// The length of a listener array.
fn listener_length(rt: &mut Rt, listeners: Value) -> PyResult<f64> {
    match Gc::<List>::exact(listeners) {
        Some(items) => Ok(list::len(items) as f64),
        None => length(rt, listeners),
    }
}

/// `listener.listener` without a property lookup for the common cases.
fn wrapped(rt: &mut Rt, listener: Value) -> PyResult<Value> {
    if let Some(original) = once_listener(listener)
        && objects::attrs::existing_dict(rt, listener).is_none()
    {
        return Ok(original);
    }
    if is_nullish(listener) {
        return Ok(Value::UNDEFINED);
    }
    let key = LISTENER.get(rt)?;
    get(rt, listener, key)
}

/// Node's `_addListener`.
fn add_listener(rt: &mut Rt, target: Value, event: Value, listener: Value, prepend: bool) -> PyResult<()> {
    check_listener(rt, listener)?;
    let mut events = EVENTS.get(rt, target)?;
    let mut existing = Value::UNDEFINED;
    if events.is_undefined() {
        events = new_null_object(rt)?;
        EVENTS.set(rt, target, events)?;
        EVENTS_COUNT.set(rt, target, Value::int(0).expect("small"))?;
    } else {
        let new_listener = NEW_LISTENER.get(rt)?;
        if !event_get(rt, events, new_listener)?.is_undefined() {
            let unwrapped = wrapped(rt, listener)?;
            let shown = if is_nullish(unwrapped) { listener } else { unwrapped };
            let emit = EMIT.get(rt)?;
            call_method(rt, target, emit, &[new_listener, event, shown])?;
            events = EVENTS.get(rt, target)?;
        }
        existing = event_get(rt, events, event)?;
    }
    if existing.is_undefined() {
        event_set(rt, events, event, listener)?;
        let count = EVENTS_COUNT.get(rt, target)?;
        let count = add_number(rt, count, 1)?;
        return EVENTS_COUNT.set(rt, target, count);
    }
    if is_callable(rt, existing) {
        let pair = if prepend { [listener, existing] } else { [existing, listener] };
        existing = list::from_slice(rt, &pair)?;
        event_set(rt, events, event, existing)?;
    } else {
        existing = mutable_listeners(rt, events, event, existing)?;
        match Gc::<List>::exact(existing) {
            Some(items) if prepend => list::insert(rt, items, 0, listener)?,
            Some(items) => list::append(rt, items, listener)?,
            None => {
                let method = super::super::name(rt, if prepend { "unshift" } else { "push" })?;
                call_method(rt, existing, method, &[listener])?;
            }
        }
    }
    let max = max_listeners(rt, target)?;
    let max = crate::js_runtime::js_to_number(rt, max)?;
    if max > 0.0 {
        let length = listener_length(rt, existing)?;
        let warned = WARNED.get(rt)?;
        if length > max && !js_truthy(get(rt, existing, warned)?) {
            set(rt, existing, warned, Value::TRUE)?;
            let (length, max) = (super::number(length), super::number(max));
            crate::js_runtime::node::call_export(rt, "internal:events", "warnMaxListeners", &[target, event, length, max])?;
        }
    }
    Ok(())
}

/// Node's `removeListener`.
fn remove_listener(rt: &mut Rt, this: Value, event: Value, listener: Value) -> PyResult<()> {
    check_listener(rt, listener)?;
    let events = EVENTS.get(rt, this)?;
    if events.is_undefined() {
        return Ok(());
    }
    let list_value = event_get(rt, events, event)?;
    if list_value.is_undefined() {
        return Ok(());
    }
    let remove_key = REMOVE_LISTENER.get(rt)?;
    if list_value == listener || wrapped(rt, list_value)? == listener {
        let count = EVENTS_COUNT.get(rt, this)?;
        let count = add_number(rt, count, -1)?;
        EVENTS_COUNT.set(rt, this, count)?;
        let shape = SHAPE_MODE.get(rt)?;
        if js_truthy(get(rt, this, shape)?) {
            event_set(rt, events, event, Value::UNDEFINED)?;
        } else if number_is(count, 0) {
            let fresh = new_null_object(rt)?;
            EVENTS.set(rt, this, fresh)?;
        } else {
            event_delete(rt, events, event)?;
        }
        if !event_get(rt, events, remove_key)?.is_undefined() {
            let unwrapped = wrapped(rt, list_value)?;
            let shown = if js_truthy(unwrapped) { unwrapped } else { listener };
            let emit = EMIT.get(rt)?;
            call_method(rt, this, emit, &[remove_key, event, shown])?;
        }
        return Ok(());
    }
    if is_callable(rt, list_value) {
        return Ok(());
    }
    let listeners = mutable_listeners(rt, events, event, list_value)?;
    let length = listener_length(rt, listeners)? as usize;
    let mut position = None;
    for index in (0..length).rev() {
        let candidate = element(rt, listeners, index)?;
        if candidate == listener || wrapped(rt, candidate)? == listener {
            position = Some(index);
            break;
        }
    }
    let Some(position) = position else {
        return Ok(());
    };
    match Gc::<List>::exact(listeners) {
        Some(items) => {
            let index = Value::int(position as i64).expect("small");
            list::delitem(rt, items, index)?;
        }
        None => {
            let splice = super::super::name(rt, if position == 0 { "shift" } else { "splice" })?;
            let at = super::number(position as f64);
            let one = Value::int(1).expect("small");
            let args: &[Value] = if position == 0 { &[] } else { &[at, one] };
            call_method(rt, listeners, splice, args)?;
        }
    }
    if listener_length(rt, listeners)? == 1.0 {
        let only = element(rt, listeners, 0)?;
        event_set(rt, events, event, only)?;
    }
    if !event_get(rt, events, remove_key)?.is_undefined() {
        let emit = EMIT.get(rt)?;
        call_method(rt, this, emit, &[remove_key, event, listener])?;
    }
    Ok(())
}

/// `listeners[index]` of a listener array.
fn element(rt: &mut Rt, listeners: Value, index: usize) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(listeners) {
        return Ok(list::item_at(items, index).unwrap_or(Value::UNDEFINED));
    }
    let key = super::number(index as f64);
    get(rt, listeners, key)
}

/// Node's `removeAllListeners([type])`; `event` is `None` when called without arguments.
fn remove_all_listeners(rt: &mut Rt, this: Value, event: Option<Value>) -> PyResult<()> {
    let shape = SHAPE_MODE.get(rt)?;
    let events = EVENTS.get(rt, this)?;
    if events.is_undefined() {
        return Ok(());
    }
    let remove_key = REMOVE_LISTENER.get(rt)?;
    let zero = Value::int(0).expect("small");
    if event_get(rt, events, remove_key)?.is_undefined() {
        match event {
            None => {
                let fresh = new_null_object(rt)?;
                EVENTS.set(rt, this, fresh)?;
                EVENTS_COUNT.set(rt, this, zero)?;
            }
            Some(event) if !event_get(rt, events, event)?.is_undefined() => {
                let count = EVENTS_COUNT.get(rt, this)?;
                let count = add_number(rt, count, -1)?;
                EVENTS_COUNT.set(rt, this, count)?;
                if number_is(count, 0) {
                    let fresh = new_null_object(rt)?;
                    EVENTS.set(rt, this, fresh)?;
                } else {
                    event_delete(rt, events, event)?;
                }
            }
            Some(_) => {}
        }
        return set(rt, this, shape, Value::FALSE);
    }
    let Some(event) = event else {
        let keys = proxy::own_keys(rt, events)?;
        let keys = keys.value(rt);
        let mut index = 0;
        while let Some(key) = Gc::<List>::exact(keys).and_then(|keys| list::item_at(keys, index)) {
            index += 1;
            if str_is(key, "removeListener") {
                continue;
            }
            remove_all_listeners(rt, this, Some(key))?;
        }
        remove_all_listeners(rt, this, Some(remove_key))?;
        let fresh = new_null_object(rt)?;
        EVENTS.set(rt, this, fresh)?;
        EVENTS_COUNT.set(rt, this, zero)?;
        return set(rt, this, shape, Value::FALSE);
    };
    let listeners = event_get(rt, events, event)?;
    if is_callable(rt, listeners) {
        return remove_listener(rt, this, event, listeners);
    }
    if listeners.is_undefined() {
        return Ok(());
    }
    let mut index = listener_length(rt, listeners)? as usize;
    while index > 0 {
        index -= 1;
        let listener = element(rt, listeners, index)?;
        remove_listener(rt, this, event, listener)?;
    }
    Ok(())
}

/// Node's `_listeners`.
fn listeners(rt: &mut Rt, this: Value, event: Value, unwrap: bool) -> PyResult<Value> {
    let events = EVENTS.get(rt, this)?;
    if events.is_undefined() {
        return list::from_slice(rt, &[]);
    }
    let handler = event_get(rt, events, event)?;
    if handler.is_undefined() {
        return list::from_slice(rt, &[]);
    }
    if is_callable(rt, handler) {
        let shown = if unwrap {
            let inner = wrapped(rt, handler)?;
            if js_truthy(inner) { inner } else { handler }
        } else {
            handler
        };
        return list::from_slice(rt, &[shown]);
    }
    let copy = clone_listeners(rt, handler)?;
    if unwrap && let Some(items) = Gc::<List>::exact(copy) {
        for index in 0..list::len(items) {
            let item = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
            let inner = wrapped(rt, item)?;
            if is_callable(rt, inner) {
                list::setitem(rt, items, Value::int(index as i64).expect("small"), inner)?;
            }
        }
    }
    Ok(copy)
}

/// Node's `listenerCount(type, listener)`.
fn listener_count(rt: &mut Rt, this: Value, event: Value, listener: Value) -> PyResult<usize> {
    let events = EVENTS.get(rt, this)?;
    if events.is_undefined() {
        return Ok(0);
    }
    let handler = event_get(rt, events, event)?;
    if is_callable(rt, handler) {
        if is_nullish(listener) {
            return Ok(1);
        }
        return Ok(usize::from(listener == handler || listener == wrapped(rt, handler)?));
    }
    if handler.is_undefined() {
        return Ok(0);
    }
    let length = listener_length(rt, handler)? as usize;
    if is_nullish(listener) {
        return Ok(length);
    }
    let mut matching = 0;
    for index in 0..length {
        let candidate = element(rt, handler, index)?;
        if candidate == listener || wrapped(rt, candidate)? == listener {
            matching += 1;
        }
    }
    Ok(matching)
}

/// Throws for an `error` event nobody listens to: the error itself when it is an `Error`,
/// Node's `ERR_UNHANDLED_ERROR` otherwise.
#[cold]
fn unhandled_error(rt: &mut Rt, error: Value) -> objects::Raised {
    let made = (|| {
        let class = registered(rt, &JS_ERROR_TYPE)?.value(rt);
        if instance_of(rt, error, class)? {
            return Ok(error);
        }
        crate::js_runtime::node::call_export(rt, "internal:events", "unhandledError", &[error])
    })();
    match made {
        Ok(thrown) => super::throw(rt, thrown),
        Err(raised) => raised,
    }
}

/// Node's `addCatch`: a listener returned `result`; with `kCapture` on, a rejection of it is
/// routed back to the emitter.
pub(crate) fn add_catch(rt: &mut Rt, this: Value, result: Value, event: Value, args: &[Value]) -> PyResult<()> {
    let key = CAPTURE.get(rt)?;
    if !js_truthy(get(rt, this, key)?) {
        return Ok(());
    }
    abi::rooted(rt, args.len() + 3, |rt, all| {
        all.set(0, this);
        all.set(1, result);
        all.set(2, event);
        all.copy_from_slice(3, args);
        crate::js_runtime::node::call_export(rt, "internal:events", "addCatch", all).map(drop)
    })
}

/// The state of a `once` wrapper (Node's `_onceWrap` state object).
#[native(module = "events", name = "onceWrapper")]
struct OnceState {
    /// The emitter, dropped once the wrapper fires so that a held wrapper (a cached
    /// `rawListeners()` result) does not keep it alive.
    target: Slot,
    /// The event, dropped with the target.
    event: Slot,
    /// The captured call target. Replacing or deleting the public `listener` property
    /// affects unwrapping, never which function a held wrapper invokes.
    listener: Value,
    fired: Cell<bool>,
}

/// A listener that removes itself before its first call; `wrapper.listener` is the
/// listener it wraps.
#[native(js)]
impl OnceState {
    /// Node's `onceWrapper`: removes the wrapper, then calls the listener on the target.
    #[native(js = "__call__")]
    fn call(&self, this: This, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        if self.fired.get() {
            return Ok(Value::UNDEFINED);
        }
        let (target, event) = (self.target.get(), self.event.get());
        let remove = REMOVE_LISTENER.get(rt)?;
        call_method(rt, target, remove, &[event, this.value()])?;
        self.fired.set(true);
        self.target.set_immediate(Value::UNDEFINED);
        self.event.set_immediate(Value::UNDEFINED);
        call_this(rt, self.listener, target, args)
    }
}

/// Initial value of a once wrapper's ordinary, enumerable own `listener` property.
pub(in crate::js_runtime) fn once_listener(value: Value) -> Option<Value> {
    objects::native::get::<OnceState>(&value).map(|wrapper| wrapper.listener)
}

/// The virtual data property, only before a dictionary has been published.
pub(in crate::js_runtime) fn once_listener_property(value: Value, key: Value) -> Option<Property> {
    let original = once_listener(value)?;
    str_is(key, "listener").then_some(Property::data(original, true, true, true))
}

/// Builds the complete first property table before publishing it. Readers and allocation
/// observers see either the virtual `listener` or the full table, never a missing key.
pub(in crate::js_runtime) fn materialize_once(rt: &mut Rt, wrapper: Value, listener: Value) -> PyResult<Gc<Dict>> {
    if let Some(existing) = objects::attrs::existing_dict(rt, wrapper) {
        return Ok(existing);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, wrapper);
        let value = dict::new(rt)?;
        roots.set(1, value);
        let storage = Gc::<Dict>::exact(value).expect("new dict");
        let key = LISTENER.get(rt)?;
        dict::setitem(rt, storage, key, listener)?;
        if let Some(existing) = objects::attrs::existing_dict(rt, roots[0]) {
            return Ok(existing);
        }
        let field = u32::from(rt.type_of(roots[0]).layout().dict_field);
        objects::instance::set_field(rt, roots[0], field, roots[1]);
        Ok(storage)
    })
}

/// The class of `once` wrappers, as `internal:node/events` exports it.
type OnceWrapper = OnceState;

/// Node's `_onceWrap(target, type, listener)`.
fn once_wrap(rt: &mut Rt, target: Value, event: Value, listener: Value) -> PyResult<Value> {
    let class = OnceState::JS.install(vm_of(rt))?;
    let state = OnceState {
        target: Slot::new(target),
        event: Slot::new(event),
        listener,
        fired: Cell::new(false),
    };
    crate::binding::class_alloc(rt, class, state)
}

/// The definition of `EventEmitter.prototype.emit`, which JS call sites run at the bytecode
/// level (ADR 0200; [`crate::emit`]).
pub(crate) fn emit_def() -> &'static objects::MethodDef {
    static DEF: std::sync::OnceLock<&'static objects::MethodDef> = std::sync::OnceLock::new();
    DEF.get_or_init(|| {
        EventEmitter::JS
            .prototype
            .iter()
            .find_map(|member| match member.kind {
                crate::binding::MemberKind::Method { def, .. } if member.key == "emit" => Some(def),
                _ => None,
            })
            .expect("EventEmitter.prototype.emit")
    })
}

/// The interned `_events` key.
///
/// # Errors
/// Allocation failures the first time.
pub(crate) fn events_key(rt: &mut Rt) -> PyResult<Value> {
    EVENTS.key(rt)
}

/// The handler of the string `event` in the `_events` object `events` when `events` is a
/// plain null-prototype table holding it; `None` for anything a lookup could observe.
pub(crate) fn plain_handler(rt: &Rt, events: Value, event: Value) -> Option<Value> {
    let table = plain_table(rt, events, event)?;
    dict::probe_first_str(rt, table, event).or_else(|| dict::lookup_fast(rt, table, event))?
}

/// Puts the listener array `handler` on the emitting stack while an `emit` walks it.
///
/// # Errors
/// Allocation failures.
pub(crate) fn emitting_push(rt: &mut Rt, handler: Value) -> PyResult<()> {
    let stack = emitting(rt)?;
    list::append(rt, stack, handler)
}

/// Takes the innermost listener array off the emitting stack.
pub(crate) fn emitting_pop(rt: &Rt) {
    if let Some(stack) = Gc::<List>::exact(state_rt(rt, &EMITTING)) {
        list::truncate(stack, list::len(stack).saturating_sub(1));
    }
}

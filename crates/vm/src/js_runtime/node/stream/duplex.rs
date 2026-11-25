//! `Duplex`, `Transform` and `PassThrough`, ported from Node v26's
//! `lib/internal/streams/{duplex,transform,passthrough}.js`.
//!
//! A `Duplex` is a `Readable` whose prototype also carries `Writable`'s methods and writable
//! accessors, copied as Node copies them, with both state records. A `Transform` turns each
//! written chunk into pushed output through `_transform`, holding the write callback back
//! while the readable side is full.

use abi::Value;
use objects::dict::Dict;
use objects::{Gc, PyResult, Rt};

use super::super::{Key, is_native, is_nullish, next_tick, set};
use super::{
    CLOSE, DATA, DESTROY, DESTROYED_KEY, DRAIN, END, ERROR, FINISH, HIGH_WATER_MARK, Native, OBJECT_MODE_KEY, ON, PREFINISH,
    READ, READABLE, READABLE_STATE, Readable, ReadableState, SIGNAL, WRITABLE, WRITABLE_STATE, Writable, WritableState,
    adopt, call, eos, has_method, high_water_mark, invoke, legacy, member, preset_events, prop, put, readable, writable,
};
use crate::binding::{MemberKind, This, native};
use crate::js_runtime::ops_helpers::js_truthy;
use crate::js_runtime::{arg, construct, spread_object, vm_of};

static ALLOW_HALF_OPEN: Key = Key::name("allowHalfOpen");
static READ_METHOD: Key = Key::name("_read");
static DESTROY_METHOD: Key = Key::name("_destroy");
static CONSTRUCT: Key = Key::name("construct");
static CONSTRUCT_METHOD: Key = Key::name("_construct");
static TRANSFORM: Key = Key::name("transform");
static TRANSFORM_METHOD: Key = Key::name("_transform");
static FLUSH: Key = Key::name("flush");
static FLUSH_METHOD: Key = Key::name("_flush");
static FINAL_METHOD: Key = Key::name("_final");
static PUSH: Key = Key::name("push");
static READABLE_HIGH_WATER_MARK: Key = Key::name("readableHighWaterMark");
static WRITABLE_HIGH_WATER_MARK: Key = Key::name("writableHighWaterMark");
static K_CALLBACK: Key = Key::symbol("kCallback");

/// The writable accessors Node copies onto `Duplex.prototype`.
const COPIED_ACCESSORS: [&str; 9] = [
    "writable",
    "writableHighWaterMark",
    "writableObjectMode",
    "writableBuffer",
    "writableLength",
    "writableFinished",
    "writableCorked",
    "writableEnded",
    "writableNeedDrain",
];

/// Node's `Duplex`.
pub(crate) struct Duplex;

#[native(js, open, module = "stream", extends = Readable, fields = ["_events", "_readableState", "_writableState", "allowHalfOpen", "_read", "_write", "_destroy", "_final", "_eventsCount", "_maxListeners"])]
impl Duplex {
    /// `new Duplex(options)`, `Duplex.call(this, options)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        let class = Self::JS.install(vm_of(rt))?;
        if !crate::js_runtime::ops_helpers::instance_of(rt, this.value(), class)? {
            return construct(rt, class, &[options]);
        }
        init(rt, this.value(), options)?;
        Ok(Value::UNDEFINED)
    }

    /// Whether both sides are destroyed.
    #[getter]
    fn destroyed(this: This, rt: &mut Rt) -> PyResult<bool> {
        let (r, w) = super::states(rt, this.value())?;
        if r.is_undefined() || w.is_undefined() {
            return Ok(false);
        }
        Ok(side_destroyed(rt, r)? && side_destroyed(rt, w)?)
    }

    #[setter]
    fn set_destroyed(this: This, rt: &mut Rt, value: Value) -> PyResult<()> {
        let (r, w) = super::states(rt, this.value())?;
        if js_truthy(r) && js_truthy(w) {
            put(rt, r, &DESTROYED_KEY, value)?;
            put(rt, w, &DESTROYED_KEY, value)?;
        }
        Ok(())
    }

    /// Copies `Writable.prototype`'s methods and writable accessors, as Node does.
    #[native(setup)]
    fn setup(rt: &mut Rt, _class: Value, prototype: Value) -> PyResult<()> {
        let writable = Writable::JS.install(vm_of(rt))?;
        let key = super::text(rt, "prototype")?;
        let source = super::super::get(rt, writable, key)?;
        let mut keys = vec!["_writev"];
        keys.extend(Writable::JS.prototype.iter().filter_map(|member| match member.kind {
            MemberKind::Method { enumerable: true, .. } => Some(member.key),
            _ => None,
        }));
        for name in keys {
            let key = super::text(rt, name)?;
            if !js_truthy(super::super::get(rt, prototype, key)?) {
                let value = super::super::get(rt, source, key)?;
                set(rt, prototype, key, value)?;
            }
        }
        let key = DESTROY.get(rt)?;
        let destroy = super::super::get(rt, source, key)?;
        set(rt, prototype, key, destroy)?;
        for name in COPIED_ACCESSORS {
            let accessor = Writable::JS.prototype.iter().find(|member| member.key == name).expect("Writable declares the accessor");
            if let MemberKind::Accessor { get, set, enumerable } = accessor.kind {
                let key = super::text(rt, name)?;
                crate::js_runtime::open_class::define_accessor(rt, prototype, key, get, set, enumerable)?;
            }
        }
        Ok(())
    }
}

/// `destroyed` of a state value.
fn side_destroyed(rt: &mut Rt, side: Value) -> PyResult<bool> {
    match super::record(&side) {
        Some(state) => Ok(state.has(super::DESTROYED)),
        None => Ok(js_truthy(prop(rt, side, &DESTROYED_KEY)?)),
    }
}

/// Node's `Duplex(options)` on an instance.
///
/// # Errors
/// What building the states, reading the options or a `signal` throws.
pub(super) fn init(rt: &mut Rt, stream: Value, options: Value) -> PyResult<()> {
    static EVENTS_TEMPLATE: crate::registry::StateKey = crate::registry::StateKey::new("js.node.stream.duplexEvents");
    preset_events(rt, stream, &EVENTS_TEMPLATE, &[&CLOSE, &ERROR, &PREFINISH, &FINISH, &DRAIN, &DATA, &END, &READABLE])?;
    let r = readable::new_state(rt, options, true)?;
    put(rt, stream, &READABLE_STATE, r)?;
    let w = writable::new_state(rt, options, stream, true)?;
    put(rt, stream, &WRITABLE_STATE, w)?;
    if js_truthy(options) {
        let allow = prop(rt, options, &ALLOW_HALF_OPEN)? != Value::FALSE;
        put(rt, stream, &ALLOW_HALF_OPEN, Value::from_bool(allow))?;
        if prop(rt, options, &READABLE)? == Value::FALSE
            && let Some(state) = objects::native::get::<ReadableState>(&r)
        {
            readable::disable(state);
        }
        if prop(rt, options, &WRITABLE)? == Value::FALSE
            && let Some(state) = objects::native::get::<WritableState>(&w)
        {
            writable::disable(state);
        }
        adopt(rt, stream, options, &[(&READ, &READ_METHOD)])?;
        adopt(rt, stream, options, &writable::duplex_methods()[..2])?;
        adopt(rt, stream, options, &[(&DESTROY, &DESTROY_METHOD)])?;
        adopt(rt, stream, options, &writable::duplex_methods()[2..])?;
        adopt(rt, stream, options, &[(&CONSTRUCT, &CONSTRUCT_METHOD)])?;
        let signal = prop(rt, options, &SIGNAL)?;
        if js_truthy(signal) {
            eos::add_abort_signal_checked(rt, signal, stream)?;
        }
    } else {
        put(rt, stream, &ALLOW_HALF_OPEN, Value::TRUE)?;
    }
    legacy::init(rt, stream, options)?;
    super::destroy::construct_with_hook(rt, stream)
}

/// Node's `Transform`.
pub(crate) struct Transform;

#[native(js, open, module = "stream", extends = Duplex, fields = ["_events", "_readableState", "_writableState", "allowHalfOpen", "_transform", "_flush", "_eventsCount", "_maxListeners"])]
impl Transform {
    /// `new Transform(options)`, `Transform.call(this, options)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        let class = Self::JS.install(vm_of(rt))?;
        if !crate::js_runtime::ops_helpers::instance_of(rt, this.value(), class)? {
            return construct(rt, class, &[options]);
        }
        transform_init(rt, this.value(), options)?;
        Ok(Value::UNDEFINED)
    }

    /// Node's `final(cb)`: `_flush`, then the end of the readable side.
    #[native(js = "_final")]
    fn final_(this: This, rt: &mut Rt, callback: Value) -> PyResult<()> {
        transform_final(rt, this.value(), callback)
    }

    /// The default `_transform`: `ERR_METHOD_NOT_IMPLEMENTED`.
    #[native(js = "_transform")]
    fn transform_default(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<()> {
        let _ = (this, chunk, encoding, callback);
        let method = super::text(rt, "_transform()")?;
        Err(super::throw_stream_error(rt, "errNotImplemented", &[method]))
    }

    /// Runs `_transform` on a written chunk, pushing its output.
    #[native(js = "_write")]
    fn write(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<()> {
        let stream = this.value();
        let (r, w) = super::states(rt, stream)?;
        let length = match objects::native::get::<ReadableState>(&r) {
            Some(state) => super::super::number(readable::levels(state).0),
            None => prop(rt, r, &super::LENGTH_KEY)?,
        };
        let bound = objects::tuple::from_slice(rt, &[stream, callback, r, w, length])?;
        let done = TRANSFORM_CALLBACK.bind(rt, bound)?;
        call(rt, stream, &TRANSFORM_METHOD, &[chunk, encoding, done]).map(drop)
    }

    /// Releases a write held back while the readable side was full.
    #[native(js = "_read")]
    fn read(this: This, rt: &mut Rt) -> PyResult<()> {
        let stream = this.value();
        let callback = prop(rt, stream, &K_CALLBACK)?;
        if js_truthy(callback) {
            put(rt, stream, &K_CALLBACK, Value::NONE)?;
            invoke(rt, callback, &[])?;
        }
        Ok(())
    }
}

/// Node's `Transform(options)` on an instance.
fn transform_init(rt: &mut Rt, stream: Value, options: Value) -> PyResult<()> {
    let mut options = options;
    if js_truthy(options) {
        let object_mode = js_truthy(prop(rt, stream, &OBJECT_MODE_KEY)?);
        let mark = high_water_mark(rt, options, &READABLE_HIGH_WATER_MARK, true, object_mode)?;
        if super::super::number_is(mark, 0) {
            let copy = super::super::new_object(rt)?;
            spread_object(rt, Gc::<Dict>::exact(copy).expect("fresh object"), options)?;
            put(rt, copy, &HIGH_WATER_MARK, Value::NONE)?;
            put(rt, copy, &READABLE_HIGH_WATER_MARK, mark)?;
            let writable_mark = prop(rt, options, &WRITABLE_HIGH_WATER_MARK)?;
            let writable_mark = if js_truthy(writable_mark) { writable_mark } else { Value::int(0).expect("small") };
            put(rt, copy, &WRITABLE_HIGH_WATER_MARK, writable_mark)?;
            options = copy;
        }
    }
    init(rt, stream, options)?;
    let r = prop(rt, stream, &READABLE_STATE)?;
    if let Some(state) = objects::native::get::<ReadableState>(&r) {
        readable::clear_sync(state);
    }
    put(rt, stream, &K_CALLBACK, Value::NONE)?;
    if js_truthy(options) {
        adopt(rt, stream, options, &[(&TRANSFORM, &TRANSFORM_METHOD), (&FLUSH, &FLUSH_METHOD)])?;
    }
    let event = PREFINISH.get(rt)?;
    let listener = PREFINISH_LISTENER.get(rt)?;
    call(rt, stream, &ON, &[event, listener]).map(drop)
}

/// Node's transform `final(cb)`.
fn transform_final(rt: &mut Rt, stream: Value, callback: Value) -> PyResult<()> {
    if has_method(rt, stream, &FLUSH_METHOD)? && !js_truthy(prop(rt, stream, &DESTROYED_KEY)?) {
        let bound = objects::tuple::from_slice(rt, &[stream, callback])?;
        let done = FLUSH_CALLBACK.bind(rt, bound)?;
        return call(rt, stream, &FLUSH_METHOD, &[done]).map(drop);
    }
    call(rt, stream, &PUSH, &[Value::NONE])?;
    if js_truthy(callback) {
        invoke(rt, callback, &[])?;
    }
    Ok(())
}

static FLUSH_CALLBACK: Native = Native::new("", flush_callback);

/// The `_flush` callback `(er, data)`.
fn flush_callback(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    let bound = Gc::<objects::tuple::Tuple>::exact(bound).expect("bound to (stream, cb)");
    let stream = objects::tuple::item_at(bound, 0).unwrap_or(Value::UNDEFINED);
    let callback = objects::tuple::item_at(bound, 1).unwrap_or(Value::UNDEFINED);
    let (error, data) = (arg(args, 0), arg(args, 1));
    if js_truthy(error) {
        if js_truthy(callback) {
            invoke(rt, callback, &[error])?;
        } else {
            call(rt, stream, &DESTROY, &[error])?;
        }
        return Ok(Value::UNDEFINED);
    }
    if !is_nullish(data) {
        call(rt, stream, &PUSH, &[data])?;
    }
    call(rt, stream, &PUSH, &[Value::NONE])?;
    if js_truthy(callback) {
        invoke(rt, callback, &[])?;
    }
    Ok(Value::UNDEFINED)
}

static PREFINISH_LISTENER: Native = Native::method("prefinish", prefinish);

/// Node's transform `prefinish`: runs `final` when `_final` was replaced.
fn prefinish(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    static FINAL: std::sync::LazyLock<&'static objects::MethodDef> = std::sync::LazyLock::new(|| member(Transform::JS, "_final"));
    let this = arg(args, 0);
    if !is_native(prop(rt, this, &FINAL_METHOD)?, *FINAL) {
        transform_final(rt, this, Value::UNDEFINED)?;
    }
    Ok(Value::UNDEFINED)
}

static TRANSFORM_CALLBACK: Native = Native::new("", transform_callback);

/// The `_transform` callback `(err, val)`.
fn transform_callback(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    let bound = Gc::<objects::tuple::Tuple>::exact(bound).expect("bound to (stream, cb, rState, wState, length)");
    let item = |index| objects::tuple::item_at(bound, index).unwrap_or(Value::UNDEFINED);
    let (stream, callback, r, w, length) = (item(0), item(1), item(2), item(3), item(4));
    let (error, value) = (arg(args, 0), arg(args, 1));
    if js_truthy(error) {
        invoke(rt, callback, &[error])?;
        return Ok(Value::UNDEFINED);
    }
    if !is_nullish(value) {
        call(rt, stream, &PUSH, &[value])?;
    }
    let (ended, current, mark) = match objects::native::get::<ReadableState>(&r) {
        Some(state) => {
            let (current, mark) = readable::levels(state);
            (readable::ends(state).ended, current, mark)
        }
        None => {
            let ended = js_truthy(prop(rt, r, &super::ENDED_KEY)?);
            let current = prop(rt, r, &super::LENGTH_KEY)?;
            let mark = prop(rt, r, &HIGH_WATER_MARK)?;
            (ended, crate::js_runtime::js_to_number(rt, current)?, crate::js_runtime::js_to_number(rt, mark)?)
        }
    };
    let writable_ended = match objects::native::get::<WritableState>(&w) {
        Some(state) => writable::ended(state),
        None => js_truthy(prop(rt, w, &super::ENDED_KEY)?),
    };
    if ended {
        next_tick(rt, callback, &[])?;
    } else if writable_ended || crate::js_runtime::js_to_number(rt, length)? == current || current < mark {
        invoke(rt, callback, &[])?;
    } else {
        put(rt, stream, &K_CALLBACK, callback)?;
    }
    Ok(Value::UNDEFINED)
}

/// Node's `PassThrough`.
pub(crate) struct PassThrough;

#[native(js, open, module = "stream", extends = Transform, fields = ["_events", "_readableState", "_writableState", "allowHalfOpen", "_eventsCount", "_maxListeners"])]
impl PassThrough {
    /// `new PassThrough(options)`, `PassThrough.call(this, options)`.
    #[constructor]
    fn new(this: This, rt: &mut Rt, options: Value) -> PyResult<Value> {
        let class = Self::JS.install(vm_of(rt))?;
        if !crate::js_runtime::ops_helpers::instance_of(rt, this.value(), class)? {
            return construct(rt, class, &[options]);
        }
        transform_init(rt, this.value(), options)?;
        Ok(Value::UNDEFINED)
    }

    /// Passes each chunk through: `cb(null, chunk)`.
    #[native(js = "_transform")]
    fn transform(this: This, rt: &mut Rt, chunk: Value, encoding: Value, callback: Value) -> PyResult<()> {
        let _ = (this, encoding);
        invoke(rt, callback, &[Value::NONE, chunk]).map(drop)
    }
}

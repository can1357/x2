//! JS `Promise`: the native promise state machine, its reaction jobs, thenable adoption, the
//! `Promise` statics and `Promise.prototype`, and the Python await protocol of a promise.
//!
//! A promise is an `Instance` of the static type `js.Promise` whose trailing fields hold its
//! state word, its result and its reactions, so the collector traces every managed value it
//! keeps. The first reaction is stored inline (most promises get exactly one); further ones go
//! to a flat list `[kind, a, b, c, …]`. Settling empties the reactions and enqueues one job
//! per reaction in registration order on this thread's host ([`super::host`]), so handlers
//! always run after the synchronous turn, from a microtask checkpoint.
//!
//! "Resolved" and "settled" differ as in the spec: resolving with a thenable locks the
//! promise to the thenable's outcome ([`LOCKED`]) while it stays pending, and later
//! [`resolve`]/[`reject`]/[`fulfill`] calls are ignored. Only the adoption path (the
//! resolving functions handed to the thenable, or the internal `Adopt` reaction) settles a
//! locked promise.
//!
//! Python sees a minimal view: `Promise(executor)`, `__await__`/`send`/`throw`/`close`
//! (a promise is its own stateless await iterator, registered as a [`NativeSend`], so
//! `await p`, `asyncio.create_task(p)` and `asyncio.run(p)` work) and `__repr__`. JS sees
//! `Promise.prototype` (`then`, `catch`, `finally`), a per-interpreter proto dict looked up
//! by [`js_lookup`].

use core::cell::Cell;
use core::ptr::NonNull;

use abi::{GcHeader, Value};
use compiler::Intrinsic;
use gc::Heap;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeobj::{JsVoid, Type};
use objects::{
    ErrArg, Exc, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, Rt, TypeFlags,
    attribute, call, descr, instance, mro, repr, typeops,
};

use super::asyncfn::{self, StepInput};
use super::host::{self, Job, JobKind};
use super::ops_helpers::{chain_lookup, get_prop, is_primitive, to_text};
use super::properties::{self, Attributes};
use super::{
    JS_ERROR_TYPE, JS_THROWN_VALUE_TYPE, add_natives, arg, call_this, is_callable, is_js_instance,
    js_receivers, name, new_str, put, registered, rust_text, state_rt, type_error,
    type_namespace, type_rt, vm_of, wrap_thrown_value,
};
use crate::coro::{self, NativeSend};
use crate::generator::Sent;
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;

/// JS `Promise` (and the base of `class X extends Promise`).
pub static JS_PROMISE_TYPE: TypeKey = TypeKey::new("js.Promise");
/// JS `AggregateError` (an `Error` subclass with an `errors` list).
pub static JS_AGGREGATE_ERROR_TYPE: TypeKey = TypeKey::new("js.AggregateError");
/// `Promise.prototype`: the proto dict holding `then`, `catch` and `finally`.
pub static JS_PROMISE_PROTO_KEY: StateKey = StateKey::new("js.Promise.prototype");
/// The original `Promise.prototype.then`, to tell a patched `then` from the native one.
static JS_PROMISE_THEN_KEY: StateKey = StateKey::new("js.Promise.prototype.then");
/// The types whose exact instances' `__await__` is native: the promise itself.
static PROMISE_TYPES: [&TypeKey; 1] = [&JS_PROMISE_TYPE];

/// The state word: [`PromiseState`] in bits 0-1, then the flags below.
const P_STATE: u32 = 0;
/// First reaction kind (`UNBOUND` when none) while pending; value or reason once settled.
const P_PAYLOAD: u32 = 1;
const P_R0_A: u32 = 2;
const P_R0_B: u32 = 3;
const P_R0_C: u32 = 4;
/// The subscriber's context, or, with `SPILLED`, `[context, kind, a, b, c, frame, …]`.
const P_CONTEXT: u32 = 5;
/// The coroutine or iterator a driver promise drives; `UNBOUND` otherwise.
const P_CORO: u32 = 6;
/// `__dict__`: JS expandos and subclass fields.
const P_DICT: u16 = 7;
const PROMISE_FIELDS: u16 = 8;

const STATE_MASK: i64 = 0b11;
/// A reaction or an await was ever attached.
const HANDLED: i64 = 1 << 2;
/// In the host's list of rejections to report at the end of the checkpoint.
const UNHANDLED_LISTED: i64 = 1 << 3;
/// Resolved with a thenable: still pending, but its outcome is the thenable's.
const LOCKED: i64 = 1 << 4;
/// A pending promise has additional subscribers in `P_CONTEXT`.
const SPILLED: i64 = 1 << 5;

/// Every bit a state word uses.
const WORD_MASK: i64 = (SPILLED << 1) - 1;

/// This interpreter's `Promise` as the promise operations need it, mirrored from the
/// registries at installation so an operation compares against it instead of looking the
/// type, the prototype and its `then` up again. Each mirrored object stays alive through
/// its registry entry (`JS_PROMISE_TYPE`, `JS_PROMISE_PROTO_KEY`, `JS_PROMISE_THEN_KEY`),
/// which only [`install`] writes, together with this.
pub(crate) struct PromiseRealm {
    /// The registered `Promise` type; `None` before the JS runtime is installed.
    ty: Cell<Option<Gc<Type>>>,
    /// `Promise.prototype` once [`record_then_entry`] found the native `then` in it.
    proto: Cell<Option<Gc<Dict>>>,
    /// The prototype's keys version at which entry `index` held the native `then`.
    version: Cell<u32>,
    index: Cell<u32>,
    /// The original `Promise.prototype.then`.
    then: Cell<Value>,
    /// The registered class of resolving records ([`resolving_functions`]).
    record: Cell<Option<Gc<Type>>>,
}

impl PromiseRealm {
    /// The record of an interpreter without the JS runtime.
    pub(crate) const fn new() -> Self {
        Self {
            ty: Cell::new(None),
            proto: Cell::new(None),
            version: Cell::new(0),
            index: Cell::new(0),
            then: Cell::new(Value::UNBOUND),
            record: Cell::new(None),
        }
    }

    /// Saves the realm's cached promise references for a heap image (ADR 0213).
    pub(crate) fn image_save(&self, out: &mut gc::ImageWriter) {
        out.usize(self.ty.get().map_or(0, |ty| ty.as_ptr().addr()));
        out.usize(self.proto.get().map_or(0, |proto| proto.as_ptr().addr()));
        out.u32(self.version.get());
        out.u32(self.index.get());
        out.u64(self.then.get().to_bits());
        out.usize(self.record.get().map_or(0, |record| record.as_ptr().addr()));
    }

    /// Restores what [`Self::image_save`] wrote, relocating heap addresses.
    pub(crate) fn image_load(
        &self,
        input: &mut gc::ImageReader<'_>,
        relocation: &gc::Relocation,
    ) -> Option<()> {
        let addr = |raw: usize| -> Option<Option<core::ptr::NonNull<abi::GcHeader>>> {
            if raw == 0 {
                return Some(None);
            }
            let moved = relocation.address(raw)?;
            Some(core::ptr::NonNull::new(core::ptr::with_exposed_provenance_mut(moved)))
        };
        let ty = addr(input.usize()?)?;
        let proto = addr(input.usize()?)?;
        let version = input.u32()?;
        let index = input.u32()?;
        let then = relocation.value(Value::from_bits(input.u64()?))?;
        let record = addr(input.usize()?)?;
        // SAFETY: addresses came from `image_save` and were relocated into the restored heap.
        unsafe {
            self.ty.set(ty.map(|p| Gc::<Type>::from_header(p)));
            self.proto.set(proto.map(|p| Gc::<Dict>::from_header(p)));
            self.version.set(version);
            self.index.set(index);
            self.then.set(then);
            self.record.set(record.map(|p| Gc::<Type>::from_header(p)));
        }
        Some(())
    }
}

/// The promise record of the interpreter running `rt`.
#[inline(always)]
fn realm(rt: &Rt) -> &PromiseRealm {
    // SAFETY: every runtime handed to the JS helpers is the `rt` of a live `VmThread`.
    &unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_promise
}

/// The state of a promise.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PromiseState {
    /// Not settled (possibly locked to a thenable).
    Pending = 0,
    /// Settled with a value.
    Fulfilled = 1,
    /// Settled with a reason.
    Rejected = 2,
}

impl PromiseState {
    const fn of(bits: i64) -> Self {
        match bits & STATE_MASK {
            1 => Self::Fulfilled,
            2 => Self::Rejected,
            _ => Self::Pending,
        }
    }
}

/// What a reaction does when its promise settles (stored as a small int).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReactionKind {
    /// `a` derived (promise, capability tuple or `undefined`), `b` onFulfilled, `c` onRejected.
    Then = 1,
    /// `a` the driver (promise or async generator wrapper) `asyncfn::step` resumes.
    Await = 2,
    /// `a` a promise settled with the same outcome (resolving with a native promise, `race`).
    Adopt = 3,
    /// `a` a per-await asyncio future to complete.
    Future = 4,
    /// `a` the promise `finally` returns, `b` the original state, `c` the original outcome.
    FinallyPass = 5,
    /// `a` the aggregate record of `all`/`allSettled`/`any`, `b` the index, `c` the mode.
    Combinator = 6,
    /// `a` unused: a rejected main-module evaluation is an uncaught error.
    WatchMain = 7,
    /// `a` the promise of an import, `b` its module: settled with the module once the
    /// module's evaluation fulfills (resolved, adopting a `then` export, for `import()`, `c`
    /// true; fulfilled for a static import), rejected with the evaluation's reason.
    Import = 8,
    /// Direct JS await: send the fulfillment value or throw the rejection into driver `a`;
    /// `b` the suspended coroutine `a` drives when the subscriber had it in hand (the
    /// resumption needs no lookup through `a`), else undefined.
    AwaitValue = 9,
    /// `a` the exact derived promise, `b` the cleanup to call for either outcome.
    Finally = 10,
    /// `b` onFulfilled, `c` onRejected of a `then` or `catch` whose result nothing reads:
    /// its derived promise exists only once something could tell (a rejection, or a handler
    /// returning an object), and an outcome without a handler that settles nothing visible
    /// gets no job.
    Handle = 11,
}

impl ReactionKind {
    const fn from_int(value: i64) -> Option<Self> {
        Some(match value {
            1 => Self::Then,
            2 => Self::Await,
            3 => Self::Adopt,
            4 => Self::Future,
            5 => Self::FinallyPass,
            6 => Self::Combinator,
            7 => Self::WatchMain,
            8 => Self::Import,
            9 => Self::AwaitValue,
            10 => Self::Finally,
            11 => Self::Handle,
            _ => return None,
        })
    }
}

/// A small int value.
#[inline(always)]
const fn small(value: i64) -> Value {
    Value::int(value).expect("small ints are immediate")
}

// ---------------------------------------------------------------------------------------
// The public Rust API.
// ---------------------------------------------------------------------------------------

/// Whether `value` is a `Promise` (or an instance of a subclass).
#[inline]
pub fn is_promise(rt: &Rt, value: Value) -> bool {
    value.is_obj()
        && realm(rt).ty.get().is_some_and(|base| {
            let ty = rt.type_of(value);
            ty.as_ptr() == base.as_ptr() || mro::is_subtype(ty, base)
        })
}

/// Whether `value` is an exact `Promise` (`constructor === Promise`).
#[inline]
pub(super) fn is_exact(rt: &Rt, value: Value) -> bool {
    value.is_obj()
        && realm(rt).ty.get().is_some_and(|ty| rt.type_of(value).as_ptr() == ty.as_ptr())
}

/// Whether resolving a promise with `value` adopts it without a `then` lookup: an exact
/// promise without own properties while `Promise.prototype.then` is the original
/// ([`resolve_unlocked`]'s first test). Reads only.
pub(super) fn adopts_quietly(vm: &VmThread, value: Value) -> bool {
    is_exact(&vm.rt, value) && field(&vm.rt, value, P_DICT.into()).is_unbound() && pristine_then(vm)
}

/// The realm's exact `Promise` type, once made.
pub(super) fn exact_type(rt: &Rt) -> Option<Gc<Type>> {
    realm(rt).ty.get()
}

/// The version guarding an exact Promise's native prototype lookup at a named JS cache site.
pub fn bare_promise_version(rt: &Rt, obj: Value) -> Option<u32> {
    if !is_exact(rt, obj) || !field(rt, obj, P_DICT.into()).is_unbound() {
        return None;
    }
    let ty = rt.type_of(obj);
    let version = ty.version.get();
    (version != 0 && !super::class_prototype::reparented(rt, ty)).then_some(version)
}

/// Whether `ctor` is `%Promise%` itself.
fn is_promise_ctor(rt: &Rt, ctor: Value) -> bool {
    realm(rt).ty.get().is_some_and(|ty| ty.value(rt) == ctor)
}

/// A new pending promise.
///
/// # Errors
/// Allocation failures; `SystemError` before the JS runtime is installed.
#[inline]
pub fn new_promise(vm: &mut VmThread) -> PyResult<Value> {
    let ty = match realm(&vm.rt).ty.get() {
        Some(ty) => ty,
        None => registered(&mut vm.rt, &JS_PROMISE_TYPE)?,
    };
    // An UNBOUND state word represents a pending promise with no flags.
    instance::new_fixed::<{ PROMISE_FIELDS as usize }>(&mut vm.rt, ty)
}

/// `Promise.resolve(x)` for `%Promise%`: `x` itself when it is an exact promise, else a new
/// promise resolved with `x` (adopting thenables and Python awaitables a job later).
///
/// # Errors
/// Allocation failures and uncatchable exceptions.
pub fn resolved(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    if is_exact(&vm.rt, value) {
        return Ok(value);
    }
    if !is_object(value) {
        return fulfilled(vm, value);
    }
    let p = new_promise(vm)?;
    resolve_unlocked(vm, p, value)?;
    Ok(p)
}

/// The state of promise `p`.
pub fn state(rt: &Rt, p: Value) -> PromiseState {
    PromiseState::of(bits(rt, p))
}

/// The value or reason of a settled promise; `undefined` while pending.
pub fn result(rt: &Rt, p: Value) -> Value {
    if state(rt, p) == PromiseState::Pending {
        return Value::UNDEFINED;
    }
    outcome_value(field(rt, p, P_PAYLOAD))
}

#[inline]
fn outcome_value(value: Value) -> Value {
    if value.is_unbound() { Value::UNDEFINED } else { value }
}

/// Whether `p` is resolved: settled, or locked to a thenable's outcome.
pub fn is_resolved(rt: &Rt, p: Value) -> bool {
    bits(rt, p) & (STATE_MASK | LOCKED) != 0
}

/// The spec's resolve: fulfills with a non-thenable, adopts a thenable or Python awaitable
/// (one job later), rejects on a chaining cycle. Ignored once `p` is resolved.
///
/// # Errors
/// Allocation failures and uncatchable exceptions (`KeyboardInterrupt`, `SystemExit`).
pub fn resolve(vm: &mut VmThread, p: Value, value: Value) -> PyResult<()> {
    if is_resolved(&vm.rt, p) {
        return Ok(());
    }
    resolve_unlocked(vm, p, value)
}

/// Fulfills `p` with `value` as is (no thenable adoption). Ignored once `p` is resolved.
///
/// # Errors
/// Allocation failures.
pub fn fulfill(vm: &mut VmThread, p: Value, value: Value) -> PyResult<()> {
    if is_resolved(&vm.rt, p) {
        return Ok(());
    }
    settle(vm, p, PromiseState::Fulfilled, value)
}

/// Rejects `p` with the raw JS reason `reason`. Ignored once `p` is resolved.
///
/// # Errors
/// Allocation failures.
pub fn reject(vm: &mut VmThread, p: Value, reason: Value) -> PyResult<()> {
    if is_resolved(&vm.rt, p) {
        return Ok(());
    }
    settle(vm, p, PromiseState::Rejected, reason)
}

/// Marks `p` handled: its rejection is not reported as unhandled.
pub fn mark_handled(rt: &Rt, p: Value) {
    if is_promise(rt, p) {
        let b = bits(rt, p);
        set_bits(rt, p, b | HANDLED);
    }
}

/// Marks `p` handled and enqueues the async driver's continuation when `p` settles.
///
/// # Errors
/// Allocation failures.
pub(crate) fn resume_after(vm: &mut VmThread, p: Value, driver: Value) -> PyResult<()> {
    push(
        vm,
        p,
        ReactionKind::Await,
        driver,
        Value::UNDEFINED,
        Value::UNDEFINED,
    )
}

/// Awaits `value` for the JS async function or async generator `driver` (a `YIELD … JS_AWAIT`
/// suspension): its outcome is sent or thrown into the frame from a job. Even a primitive
/// schedules one FIFO job, but doesn't need a fulfilled promise to hold it. `coro` is the
/// coroutine the driver promise `driver` drives, or undefined ([`ReactionKind::AwaitValue`]).
pub(super) fn await_value(vm: &mut VmThread, value: Value, driver: Value, coro: Value) -> PyResult<()> {
    if is_exact(&vm.rt, value) {
        return await_exact(vm, value, driver, coro);
    }
    await_other(vm, value, driver, coro)
}

/// [`await_value`] of the exact promise `p`.
#[inline]
pub(super) fn await_exact(vm: &mut VmThread, p: Value, driver: Value, coro: Value) -> PyResult<()> {
    push(vm, p, ReactionKind::AwaitValue, driver, coro, Value::UNDEFINED)
}

/// [`await_value`] of anything but an exact promise.
#[inline(never)]
fn await_other(vm: &mut VmThread, value: Value, driver: Value, coro: Value) -> PyResult<()> {
    let u = Value::UNDEFINED;
    if super::is_primitive(value) {
        return deliver_await(vm, driver, coro, true, value);
    }
    if !asyncfn::is_python_awaitable(vm, value)
        && (is_promise(&vm.rt, value) || coro::native_send(vm, value).is_none())
    {
        // `PromiseResolve` of an object: one `then` read decides a promise that is already
        // fulfilled or rejected, whose reaction job carries the outcome by itself.
        let Ok(then) = lookup_then(vm, value) else {
            let reason = caught(vm)?;
            return deliver_await(vm, driver, coro, false, reason);
        };
        if !is_callable(&vm.rt, then) {
            return deliver_await(vm, driver, coro, true, value);
        }
        return abi::rooted(&mut vm.rt, 2, |rt, roots| {
            roots.set(0, then);
            let vm = vm_of(rt);
            let p = new_promise(vm)?;
            roots.set(1, p);
            enqueue_thenable(vm, p, value, roots[0])?;
            push(vm, roots[1], ReactionKind::AwaitValue, driver, coro, u)
        });
    }
    let awaited = asyncfn::to_promise(vm, value)?;
    push(vm, awaited, ReactionKind::AwaitValue, driver, coro, u)
}

/// Enqueues the job that sends `value` into the JS frame `driver` awaits on (`fulfilled`), or
/// throws it in as the rejection reason: what an `AwaitValue` reaction does once its promise
/// settles (`coro` as the reaction's), for an outcome that needs no promise to carry it.
///
/// # Errors
/// As [`host::enqueue`].
pub(super) fn deliver_await(
    vm: &mut VmThread,
    driver: Value,
    coro: Value,
    fulfilled: bool,
    value: Value,
) -> PyResult<()> {
    let to = if fulfilled { PromiseState::Fulfilled } else { PromiseState::Rejected };
    host::enqueue(vm, Job {
        kind: JobKind::Reaction(ReactionKind::AwaitValue, to),
        v: [driver, coro, Value::UNDEFINED, value],
    })
}

/// The suspended driver awaiting this promise, if its latest reaction is an
/// await. As in JSC, a shared promise has one displayed branch: never stitch
/// independent awaiters together as if they were nested calls.
pub(super) fn stack_awaiter(rt: &Rt, p: Value) -> Option<Value> {
    if !is_promise(rt, p) {
        return None;
    }
    let word = bits(rt, p);
    if word & STATE_MASK != 0 {
        return None;
    }
    let (kind, driver) = if word & SPILLED != 0 {
        let items = Gc::<List>::exact(instance::field(rt, p, P_CONTEXT))?;
        let last = list::len(items).checked_sub(5)?;
        (item(items, last), item(items, last + 1))
    } else {
        (instance::field(rt, p, P_PAYLOAD), instance::field(rt, p, P_R0_A))
    };
    (kind == small(ReactionKind::AwaitValue as i64) || kind == small(ReactionKind::Await as i64))
        .then_some(driver)
}

/// Records the coroutine or iterator driver promise `p` drives (`UNBOUND` clears it).
pub(crate) fn set_driven(rt: &Rt, p: Value, coro: Value) {
    set_field(rt, p, P_CORO, coro);
}

/// The coroutine or iterator driver promise `p` drives; `UNBOUND` when none.
pub(crate) fn driven(rt: &Rt, p: Value) -> Value {
    field(rt, p, P_CORO)
}

/// Forgets the coroutine driver promise `p` drove.
pub(crate) fn clear_driven(rt: &Rt, p: Value) {
    set_field(rt, p, P_CORO, Value::UNBOUND);
}

/// The exception to raise for a rejection reason: an exception instance itself, anything
/// else wrapped in `JsThrownValue`.
///
/// # Errors
/// Allocation failures.
pub(crate) fn wrap_thrown(rt: &mut Rt, reason: Value) -> PyResult<Value> {
    wrap_thrown_value(rt, reason)
}

/// The JS value of a caught exception: the thrown value of a `JsThrownValue`, else the
/// exception itself.
pub(crate) fn unwrap_thrown(rt: &Rt, exception: Value) -> Value {
    if is_js_instance(rt, exception, &JS_THROWN_VALUE_TYPE) {
        return match instance::field(rt, exception, 0) {
            v if v.is_unbound() => Value::UNDEFINED,
            v => v,
        };
    }
    exception
}

/// `console.log` text of a promise: `Promise { 1 }`, `Promise { <pending> }`,
/// `Promise { <rejected> Error: x }`.
///
/// # Errors
/// Errors of inspecting the result.
pub fn inspect_text(rt: &mut Rt, p: Value) -> PyResult<String> {
    let value = result(rt, p);
    Ok(match state(rt, p) {
        PromiseState::Pending => "Promise { <pending> }".to_owned(),
        PromiseState::Fulfilled => format!("Promise {{ {} }}", super::globals::inspect(rt, value, 1)?),
        PromiseState::Rejected => {
            format!("Promise {{ <rejected> {} }}", super::globals::inspect(rt, value, 1)?)
        }
    })
}

/// A JS property of a promise: an own expando or a JS subclass member (through Python
/// attribute lookup, which binds them), else `Promise.prototype` and `Object.prototype`.
/// `send`, `throw`, `close` and `__await__` stay invisible to JS.
///
/// # Errors
/// Errors of the lookups (getters, `__eq__` of keys).
pub(crate) fn js_lookup(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Value>> {
    let own = match Gc::<Dict>::downcast(instance::field(rt, obj, u32::from(P_DICT))) {
        Some(storage) => dict::lookup(rt, storage, key)?.is_some(),
        None => false,
    };
    let mut member = false;
    if !own
        && let Some(text) = Gc::<Str>::exact(key)
        && let Some(base) = type_rt(rt, &JS_PROMISE_TYPE)
    {
        for ty in mro::mro_types(rt.type_of(obj)) {
            if ty.as_ptr() == base.as_ptr() {
                break;
            }
            if mro::own_attribute(ty, text).is_some() {
                member = true;
                break;
            }
        }
    }
    if own || member {
        return attribute::getattr_opt(rt, obj, key);
    }
    // An instance of a class extending `Promise`: its prototype views (the virtual
    // `constructor`) and then `Promise.prototype`, getters run against the instance.
    if super::class_prototype::is_js_class(rt.type_of(obj))
        && let Some(found) = super::class_prototype::instance_lookup(rt, obj, key, true)?
    {
        return Ok(found);
    }
    let proto = state_rt(rt, &JS_PROMISE_PROTO_KEY);
    super::ops_helpers::lookup_chain(rt, proto, obj, key, true)
}

/// A symbol-keyed JS property of a promise (`read` false: presence only, no getter runs): an
/// own expando or a JS subclass member, else `Promise.prototype` and `Object.prototype`
/// (`Symbol.toStringTag` is `"Promise"` there).
///
/// # Errors
/// Errors of the lookups and of getters.
pub(crate) fn js_symbol_lookup(rt: &mut Rt, obj: Value, key: Value, read: bool) -> PyResult<Option<Value>> {
    if let Some(found) = super::symbols::get(rt, obj, key)? {
        return Ok(Some(found));
    }
    let proto = state_rt(rt, &JS_PROMISE_PROTO_KEY);
    super::ops_helpers::lookup_chain(rt, proto, obj, key, read)
}

/// Supplies JS Promise methods for Python awaitables without changing Python attribute lookup.
pub(crate) fn awaitable_lookup(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Option<Value>> {
    let Some(text) = Gc::<Str>::exact(key) else {
        return Ok(None);
    };
    if !matches!(string::narrow_units(&text), Some(b"then" | b"catch" | b"finally"))
        || !asyncfn::is_python_awaitable(vm_of(rt), obj)
    {
        return Ok(None);
    }
    let proto = state_rt(rt, &JS_PROMISE_PROTO_KEY);
    chain_lookup(rt, proto, key)
}

/// Watches the evaluation promise of a TS-hosted main module: a rejection is reported as an
/// uncaught error and stops the host. Marks it handled.
///
/// # Errors
/// Allocation failures.
pub(crate) fn watch_main(vm: &mut VmThread, p: Value) -> PyResult<()> {
    let u = Value::UNDEFINED;
    push(vm, p, ReactionKind::WatchMain, u, u, u)
}

/// Settles `target`, the promise of an import, from `evaluation`, the evaluation promise of
/// `module`: once it fulfills, resolved with the module for an `import()` (`adopt`: a module
/// exporting `then` is a thenable, as the spec's `import()` resolves it) or fulfilled with it
/// for a static import; rejected with its reason. The evaluation counts as handled; an
/// unhandled rejection is reported for `target`.
///
/// # Errors
/// Allocation failures.
pub(crate) fn settle_import(
    vm: &mut VmThread,
    evaluation: Value,
    target: Value,
    module: Value,
    adopt: bool,
) -> PyResult<()> {
    let mode = Value::from_bool(adopt);
    push(vm, evaluation, ReactionKind::Import, target, module, mode)
}

/// For the host's unhandled-rejection report: true (once) when `p` was listed and is still
/// unhandled; clears the listing either way.
pub(crate) fn take_unhandled(rt: &Rt, p: Value) -> bool {
    let b = bits(rt, p);
    set_bits(rt, p, b & !UNHANDLED_LISTED);
    b & UNHANDLED_LISTED != 0 && b & HANDLED == 0
}

// ---------------------------------------------------------------------------------------
// The state machine.
// ---------------------------------------------------------------------------------------

#[inline]
fn bits(rt: &Rt, p: Value) -> i64 {
    state_word(field(rt, p, P_STATE))
}

/// The trailing fields of a promise, validated once per operation: those of an object
/// allocated with at least a promise's fields, which every promise (exact or of a
/// subclass) is. Two words, so it travels in registers.
#[derive(Clone, Copy)]
struct View {
    owner: NonNull<GcHeader>,
    slots: NonNull<Value>,
}

impl View {
    /// The view of an instance whose header caches its field count, as every promise's does.
    #[inline(always)]
    fn of(p: Value) -> Option<Self> {
        let fields = instance::cached_fields(p)?;
        (fields.len() >= PROMISE_FIELDS as usize)
            .then(|| Self { owner: fields.owner(), slots: fields.as_ptr() })
    }

    /// Field `index`, one of the `P_*` constants.
    #[inline(always)]
    fn get(self, index: usize) -> Value {
        assert!(index < PROMISE_FIELDS as usize);
        // SAFETY: the view covers `PROMISE_FIELDS` fields of a live object.
        unsafe { self.slots.add(index).read() }
    }

    /// Stores `value` into field `index` behind the barrier.
    #[inline(always)]
    fn set(self, rt: &Rt, index: usize, value: Value) {
        if value.is_heap() {
            rt.barrier_object(self.owner);
        }
        // SAFETY: the barrier ran (G3).
        unsafe { self.put(index, value) };
    }

    /// Stores `value` into field `index`.
    ///
    /// # Safety
    /// `value` is an immediate, the owner's barrier ran, or [`Self::watched`] answered
    /// false with no allocation or safepoint since.
    #[inline(always)]
    unsafe fn put(self, index: usize, value: Value) {
        assert!(index < PROMISE_FIELDS as usize);
        // SAFETY: the view covers `PROMISE_FIELDS` fields of a live object.
        unsafe { self.slots.add(index).write(value) };
    }

    /// Whether a store of a heap value must take the barrier's slow path.
    #[inline(always)]
    fn watched(self) -> bool {
        // SAFETY: the owner is a live object.
        unsafe { Heap::needs_barrier(self.owner) }
    }
}

/// Field `index` of promise `p`; as [`instance::field`] for any other value.
#[inline]
fn field(rt: &Rt, p: Value, index: u32) -> Value {
    match View::of(p) {
        Some(fields) => fields.get(index as usize),
        None => foreign_field(rt, p, index),
    }
}

#[cold]
#[inline(never)]
fn foreign_field(rt: &Rt, p: Value, index: u32) -> Value {
    instance::field(rt, p, index)
}

/// Stores into field `index` of promise `p`; as [`instance::set_field`] for any other value.
#[inline]
fn set_field(rt: &Rt, p: Value, index: u32, value: Value) {
    match View::of(p) {
        Some(fields) => fields.set(rt, index as usize, value),
        None => foreign_set_field(rt, p, index, value),
    }
}

#[cold]
#[inline(never)]
fn foreign_set_field(rt: &Rt, p: Value, index: u32, value: Value) {
    instance::set_field(rt, p, index, value);
}

#[inline]
fn state_word(word: Value) -> i64 {
    if word.is_int() { word.as_int() } else { 0 }
}

#[inline]
fn reaction_fields(rt: &mut Rt, p: Value) -> PyResult<View> {
    match View::of(p) {
        Some(fields) => Ok(fields),
        None => foreign_reaction_fields(rt, p),
    }
}

#[cold]
#[inline(never)]
fn foreign_reaction_fields(rt: &mut Rt, p: Value) -> PyResult<View> {
    rt.fields(p)
        .filter(|f| f.len() >= PROMISE_FIELDS as usize)
        .map(|f| View { owner: f.owner(), slots: f.as_ptr() })
        .ok_or_else(|| type_error(rt, "incompatible promise receiver"))
}

#[inline]
fn set_bits(rt: &Rt, p: Value, word: i64) {
    set_field(rt, p, P_STATE, small(word));
}

/// Whether a value is a JS object for resolution (`then` is looked up only on objects).
const fn is_object(value: Value) -> bool {
    value.is_heap() && !value.is_str() && !value.is_bigint()
}

/// Settles `p` (unless already settled, ignoring the lock) and enqueues its reactions.
fn settle(vm: &mut VmThread, p: Value, to: PromiseState, value: Value) -> PyResult<()> {
    let fields = reaction_fields(&mut vm.rt, p)?;
    let b = state_word(fields.get(P_STATE as usize));
    if b & STATE_MASK != 0 {
        return Ok(());
    }
    settle_pending(vm, fields, b, p, to, value)
}

/// [`settle`] for the pending promise `p` whose fields are `fields` and state word `b`, both
/// read with nothing run since.
#[inline(always)]
fn settle_pending(
    vm: &mut VmThread,
    fields: View,
    b: i64,
    p: Value,
    to: PromiseState,
    value: Value,
) -> PyResult<()> {
    let rt = &vm.rt;
    let kind = fields.get(P_PAYLOAD as usize);
    fields.set(rt, P_PAYLOAD as usize, value);
    let mut word = (b & !(STATE_MASK | LOCKED | SPILLED)) | to as i64;
    let untracked = to == PromiseState::Rejected && b & HANDLED == 0;
    if untracked {
        word |= UNHANDLED_LISTED;
    }
    fields.set(rt, P_STATE as usize, small(word));
    if untracked {
        host::track_rejection(vm, p)?;
    }
    if kind.is_unbound() {
        return Ok(());
    }
    if b & SPILLED != 0 {
        return settle_spilled(vm, fields, kind, to, value);
    }
    if let Some(job) = inline_job(fields, kind, to, value) {
        host::enqueue_reaction(vm, job, fields.get(P_CONTEXT as usize))?;
    }
    for index in [P_R0_A, P_R0_B, P_R0_C, P_CONTEXT] {
        // SAFETY: an immediate.
        unsafe { fields.put(index as usize, Value::UNBOUND) };
    }
    Ok(())
}

/// The job of the one inline reaction `kind` of the promise whose fields are `fields`,
/// settling as `to` with `value`: straight from the fields; `None` for the pass-through of
/// a fulfilled promise nobody holds ([`enqueue_reaction`]).
#[inline(always)]
fn inline_job(fields: View, kind: Value, to: PromiseState, value: Value) -> Option<Job> {
    let v = [
        fields.get(P_R0_A as usize),
        fields.get(P_R0_B as usize),
        fields.get(P_R0_C as usize),
        value,
    ];
    // (A driver's awaiter, the usual one of a promise settled from a job: no decode.)
    if kind == small(ReactionKind::AwaitValue as i64) {
        return Some(Job { kind: JobKind::Reaction(ReactionKind::AwaitValue, to), v });
    }
    let kind = kind.is_int().then(|| kind.as_int()).and_then(ReactionKind::from_int)?;
    if kind == ReactionKind::Handle
        && to == PromiseState::Fulfilled
        && fields.get(P_R0_B as usize).is_undefined()
    {
        return None;
    }
    Some(Job { kind: JobKind::Reaction(kind, to), v })
}

/// Fulfills the driver promise `p` with what its coroutine returned, as [`clear_driven`]
/// and [`resolve`] do, when that takes no allocation, safepoint or user code: `value` is no
/// object (nothing to adopt) and `p` is pending with at most its inline reaction, whose job
/// and context are returned for the caller to enqueue (`Some(None)`: nothing awaits `p`).
/// `None`, with nothing done, for anything else.
#[inline(always)]
pub(super) fn fulfill_driver(rt: &Rt, p: Value, value: Value) -> Option<Option<(Job, Value)>> {
    let fields = View::of(p)?;
    let b = state_word(fields.get(P_STATE as usize));
    if is_object(value) || b & (STATE_MASK | LOCKED | SPILLED) != 0 {
        return None;
    }
    let kind = fields.get(P_PAYLOAD as usize);
    let reaction = if kind.is_unbound() {
        None
    } else {
        inline_job(fields, kind, PromiseState::Fulfilled, value)
            .map(|job| (job, fields.get(P_CONTEXT as usize)))
    };
    fields.set(rt, P_PAYLOAD as usize, value);
    for index in [P_R0_A, P_R0_B, P_R0_C, P_CONTEXT, P_CORO] {
        // SAFETY: an immediate.
        unsafe { fields.put(index as usize, Value::UNBOUND) };
    }
    // SAFETY: an immediate.
    unsafe { fields.put(P_STATE as usize, small(b | PromiseState::Fulfilled as i64)) };
    Some(reaction)
}

/// The reactions of a promise that spilled past its inline one, settled as `to` with
/// `value`: `kind` and the fields hold the first, the list in `P_CONTEXT` its context and
/// the others.
#[cold]
#[inline(never)]
fn settle_spilled(
    vm: &mut VmThread,
    fields: View,
    kind: Value,
    to: PromiseState,
    value: Value,
) -> PyResult<()> {
    let context = fields.get(P_CONTEXT as usize);
    let more = Gc::<List>::exact(context);
    let first = [
        kind,
        fields.get(P_R0_A as usize),
        fields.get(P_R0_B as usize),
        fields.get(P_R0_C as usize),
        more.map_or(context, |items| item(items, 0)),
    ];
    enqueue_reaction(vm, first, to, value)?;
    if let Some(items) = more {
        let mut index = 1;
        while index + 4 < list::len(items) {
            let entry = [
                item(items, index),
                item(items, index + 1),
                item(items, index + 2),
                item(items, index + 3),
                item(items, index + 4),
            ];
            enqueue_reaction(vm, entry, to, value)?;
            index += 5;
        }
    }
    for index in [P_R0_A, P_R0_B, P_R0_C, P_CONTEXT] {
        fields.set(&vm.rt, index as usize, Value::UNBOUND);
    }
    Ok(())
}

/// Enqueues the job of one stored reaction `[kind, a, b, c, frame]`.
fn enqueue_reaction(vm: &mut VmThread, entry: [Value; 5], to: PromiseState, value: Value) -> PyResult<()> {
    let Some(kind) = (entry[0].is_int()).then(|| entry[0].as_int()).and_then(ReactionKind::from_int)
    else {
        return Ok(());
    };
    if kind == ReactionKind::Handle && to == PromiseState::Fulfilled && entry[2].is_undefined() {
        // The pass-through would only fulfil a promise nobody holds.
        return Ok(());
    }
    host::enqueue_reaction(
        vm,
        Job {
            kind: JobKind::Reaction(kind, to),
            v: [entry[1], entry[2], entry[3], value],
        },
        entry[4],
    )
}

/// Stores a reaction on a pending promise, or enqueues its job on a settled one.
fn push(vm: &mut VmThread, p: Value, kind: ReactionKind, a: Value, b: Value, c: Value) -> PyResult<()> {
    if push_inline(vm, p, kind, a, b, c) {
        return Ok(());
    }
    push_any(vm, p, kind, a, b, c)
}

/// [`push`] onto a pending promise with the inline reaction free, in an object whose stores
/// need no barrier call: nothing allocates or reaches a safepoint. False, with nothing
/// done, for any other promise.
#[inline(always)]
fn push_inline(vm: &VmThread, p: Value, kind: ReactionKind, a: Value, b: Value, c: Value) -> bool {
    let Some(fields) = View::of(p) else {
        return false;
    };
    let word = state_word(fields.get(P_STATE as usize));
    if word & STATE_MASK != 0 || !fields.get(P_PAYLOAD as usize).is_unbound() || fields.watched() {
        return false;
    }
    let frame = host::async_frame(vm);
    // SAFETY: the owner was not watched just above.
    unsafe {
        fields.put(P_R0_A as usize, a);
        fields.put(P_R0_B as usize, b);
        fields.put(P_R0_C as usize, c);
        fields.put(P_CONTEXT as usize, frame);
        fields.put(P_PAYLOAD as usize, small(kind as i64));
        fields.put(P_STATE as usize, small((word | HANDLED) & WORD_MASK));
    }
    true
}

/// [`await_exact`] for `driver`, driving `coro`, from a job of the running checkpoint when
/// `p` is an exact promise whose subscription takes no allocation, safepoint or barrier
/// call: pending with
/// its inline reaction free ([`push_inline`]), or settled, whose job is appended as
/// [`push_any`] enqueues it (`host::append_job`). False, with nothing done, otherwise.
#[inline]
pub(super) fn await_inline(vm: &VmThread, p: Value, driver: Value, coro: Value) -> bool {
    let u = Value::UNDEFINED;
    if !is_exact(&vm.rt, p) {
        return false;
    }
    if push_inline(vm, p, ReactionKind::AwaitValue, driver, coro, u) {
        return true;
    }
    let Some(fields) = View::of(p) else {
        return false;
    };
    let word = state_word(fields.get(P_STATE as usize));
    let to = PromiseState::of(word);
    if to == PromiseState::Pending {
        return false;
    }
    let value = outcome_value(fields.get(P_PAYLOAD as usize));
    let job = Job { kind: JobKind::Reaction(ReactionKind::AwaitValue, to), v: [driver, coro, u, value] };
    if !host::append_job(vm, job) {
        return false;
    }
    if word & HANDLED == 0 {
        // SAFETY: an immediate.
        unsafe { fields.put(P_STATE as usize, small(word | HANDLED)) };
    }
    true
}

/// Makes the fresh promise `driver` drive `coro` (as [`set_driven`]) and await the exact
/// promise `p` (as [`await_exact`], `awaiting` the reaction's coroutine) when neither takes
/// an allocation, a safepoint or a barrier call; false, with nothing done, otherwise (and
/// for any other `p`).
#[inline]
pub(super) fn drive_awaiting(vm: &VmThread, driver: Value, coro: Value, awaiting: Value, p: Value) -> bool {
    let Some(own) = View::of(driver) else {
        return false;
    };
    let u = Value::UNDEFINED;
    if own.watched()
        || !is_exact(&vm.rt, p)
        || !push_inline(vm, p, ReactionKind::AwaitValue, driver, awaiting, u)
    {
        return false;
    }
    // SAFETY: the owner was not watched just above, and nothing ran since.
    unsafe { own.put(P_CORO as usize, coro) };
    true
}

/// [`push`] in general: a settled promise (enqueues the job), one past its inline reaction
/// (spills) or a remembered one.
#[inline(never)]
fn push_any(vm: &mut VmThread, p: Value, kind: ReactionKind, a: Value, b: Value, c: Value) -> PyResult<()> {
    let fields = reaction_fields(&mut vm.rt, p)?;
    let word = state_word(fields.get(P_STATE as usize));
    if word & HANDLED == 0 {
        fields.set(&vm.rt, P_STATE as usize, small(word | HANDLED));
    }
    let to = PromiseState::of(word);
    if to != PromiseState::Pending {
        let value = outcome_value(fields.get(P_PAYLOAD as usize));
        return host::enqueue(vm, Job { kind: JobKind::Reaction(kind, to), v: [a, b, c, value] });
    }
    let frame = host::async_frame(vm);
    let rt = &mut vm.rt;
    if fields.get(P_PAYLOAD as usize).is_unbound() {
        fields.set(rt, P_R0_A as usize, a);
        fields.set(rt, P_R0_B as usize, b);
        fields.set(rt, P_R0_C as usize, c);
        fields.set(rt, P_CONTEXT as usize, frame);
        fields.set(rt, P_PAYLOAD as usize, small(kind as i64));
        return Ok(());
    }
    let context = fields.get(P_CONTEXT as usize);
    let items = if word & SPILLED != 0 {
        Gc::<List>::exact(context).expect("spilled reaction list")
    } else {
        let items = list::with_capacity(rt, 6)?;
        list::append(rt, items, context)?;
        fields.set(rt, P_CONTEXT as usize, items.value(rt));
        fields.set(rt, P_STATE as usize, small(word | HANDLED | SPILLED));
        items
    };
    list::extend_from_slice(rt, items, &[small(kind as i64), a, b, c, frame])
}

/// The spec's promise resolve functions' body, for a promise not yet settled (the lock is
/// ignored: only the owner of the resolving functions gets here).
pub(super) fn resolve_unlocked(vm: &mut VmThread, p: Value, value: Value) -> PyResult<()> {
    let view = View::of(p);
    let b = match view {
        Some(fields) => state_word(fields.get(P_STATE as usize)),
        None => bits(&vm.rt, p),
    };
    if b & STATE_MASK != 0 {
        return Ok(());
    }
    if value == p {
        let _ = type_error(&mut vm.rt, "Chaining cycle detected for promise #<Promise>");
        let reason = vm.rt.take_exception();
        return settle(vm, p, PromiseState::Rejected, reason);
    }
    if !is_object(value) {
        // Nothing ran since the state word was read: no second decode.
        return match view {
            Some(fields) => settle_pending(vm, fields, b, p, PromiseState::Fulfilled, value),
            None => settle(vm, p, PromiseState::Fulfilled, value),
        };
    }
    if fast_then(vm, value)? {
        let then = vm.state(&JS_PROMISE_THEN_KEY);
        return enqueue_thenable(vm, p, value, then);
    }
    let then = match lookup_then(vm, value) {
        Ok(then) => then,
        Err(_) => {
            let reason = caught(vm)?;
            return settle(vm, p, PromiseState::Rejected, reason);
        }
    };
    if is_callable(&vm.rt, then) {
        return enqueue_thenable(vm, p, value, then);
    }
    if !is_promise(&vm.rt, value) && asyncfn::is_python_awaitable(vm, value) {
        return enqueue_thenable(vm, p, value, Value::UNDEFINED);
    }
    settle(vm, p, PromiseState::Fulfilled, value)
}

/// Locks `p` and enqueues its `NewPromiseResolveThenableJob` (`then` `undefined` adopts a
/// Python awaitable through `asyncfn::to_promise`).
fn enqueue_thenable(vm: &mut VmThread, p: Value, thenable: Value, then: Value) -> PyResult<()> {
    let b = bits(&vm.rt, p);
    set_bits(&vm.rt, p, b | LOCKED);
    host::enqueue(
        vm,
        Job {
            kind: JobKind::ResolveThenable,
            v: [p, thenable, then, Value::UNDEFINED],
        },
    )
}

/// Whether `value` is an exact promise whose `then` is the native one (no own `then`, the
/// prototype's unpatched): its adoption skips calling `then`.
#[inline]
fn fast_then(vm: &mut VmThread, value: Value) -> PyResult<bool> {
    if !is_exact(&vm.rt, value) {
        return Ok(false);
    }
    let own = field(&vm.rt, value, P_DICT.into());
    if own.is_unbound() && pristine_then(vm) {
        return Ok(true);
    }
    unpatched_then(vm, own)
}

/// [`fast_then`] of an exact promise with expandos `own` or a prototype that changed since
/// installation: the lookups decide.
#[cold]
#[inline(never)]
fn unpatched_then(vm: &mut VmThread, own: Value) -> PyResult<bool> {
    let key = name(&mut vm.rt, "then")?;
    if let Some(own) = Gc::<Dict>::downcast(own)
        && dict::lookup(&mut vm.rt, own, key)?.is_some()
    {
        return Ok(false);
    }
    let original = vm.state(&JS_PROMISE_THEN_KEY);
    let Some(proto) = Gc::<Dict>::downcast(vm.state(&JS_PROMISE_PROTO_KEY)) else {
        return Ok(false);
    };
    Ok(dict::lookup(&mut vm.rt, proto, key)? == Some(original))
}

/// Records the native `then` slot after bootstrap has laid out the builtin prototypes.
pub(super) fn record_then_entry(vm: &mut VmThread) -> PyResult<()> {
    let proto = Gc::<Dict>::exact(vm.state(&JS_PROMISE_PROTO_KEY))
        .expect("installed Promise.prototype");
    let then = vm.state(&JS_PROMISE_THEN_KEY);
    let key = name(&mut vm.rt, "then")?;
    let Some(index) = Gc::exact(key).and_then(|key| dict::str_entry_index(proto, key)) else {
        return Ok(());
    };
    let version = dict::keys_version(&mut vm.rt, proto);
    // SAFETY: `index` was resolved against the current layout, without mutation.
    if version == 0 || unsafe { dict::value_at(proto, index) } != then {
        return Ok(());
    }
    let realm = realm(&vm.rt);
    realm.version.set(version);
    realm.index.set(index);
    realm.then.set(then);
    realm.proto.set(Some(proto));
    Ok(())
}

/// Checks the original `then` entry without hashing, calling accessors, or allocating.
#[inline]
pub(super) fn pristine_then(vm: &VmThread) -> bool {
    let realm = &vm.interpreter().js_promise;
    let Some(proto) = realm.proto.get() else {
        return false;
    };
    proto.keys_version.get() == realm.version.get()
        // SAFETY: the recorded version is nonzero and still matches, so the entry is live.
        && unsafe { dict::value_at(proto, realm.index.get()) } == realm.then.get()
}

/// `Get(value, "then")`.
fn lookup_then(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    let key = name(&mut vm.rt, "then")?;
    if is_promise(&vm.rt, value) {
        return Ok(js_lookup(&mut vm.rt, value, key)?.unwrap_or(Value::UNDEFINED));
    }
    get_prop(&mut vm.rt, value, key)
}

/// `Invoke(value, "then", on_ok, on_err)`.
fn invoke_then(vm: &mut VmThread, value: Value, on_ok: Value, on_err: Value) -> PyResult<Value> {
    let then = lookup_then(vm, value)?;
    if !is_callable(&vm.rt, then) {
        return Err(type_error(&mut vm.rt, "the value's 'then' property is not a function"));
    }
    call_this(&mut vm.rt, then, value, &[on_ok, on_err])
}

/// Whether the pending exception must not become a rejection.
fn uncatchable_pending(rt: &Rt) -> bool {
    rt.pending_matches(Exc::KeyboardInterrupt) || rt.pending_matches(Exc::SystemExit)
}

/// Takes the pending exception as a JS reason; uncatchable ones stay pending (`Err`).
pub(crate) fn caught(vm: &mut VmThread) -> PyResult<Value> {
    if uncatchable_pending(&vm.rt) {
        return Err(vm.rt.raised());
    }
    let exception = vm.rt.take_exception();
    Ok(unwrap_thrown(&vm.rt, exception))
}

// ---------------------------------------------------------------------------------------
// Jobs.
// ---------------------------------------------------------------------------------------

/// Runs a promise job (`Reaction`, `ResolveThenable`, `Settle`); the host runs the others.
/// Handler errors become rejections here; an `Err` is uncatchable or a host error.
///
/// # Errors
/// Uncatchable exceptions, and errors of capability functions and asyncio futures (the host
/// reports those as uncaught).
pub(crate) fn run_job(vm: &mut VmThread, job: &Job) -> PyResult<()> {
    let [a, b, c, value] = job.v;
    match job.kind {
        JobKind::Reaction(kind, to) => run_reaction(vm, kind, to, [a, b, c], value),
        JobKind::ResolveThenable => resolve_thenable_job(vm, a, b, c),
        JobKind::Settle(true) => resolve_unlocked(vm, a, b),
        JobKind::Settle(false) => settle(vm, a, PromiseState::Rejected, b),
        JobKind::ForwardFinally(ok) => host::enqueue(vm, Job { kind: JobKind::Settle(ok), v: job.v }),
        _ => Ok(()),
    }
}

fn run_reaction(
    vm: &mut VmThread,
    kind: ReactionKind,
    to: PromiseState,
    [a, b, c]: [Value; 3],
    value: Value,
) -> PyResult<()> {
    let fulfilled = to == PromiseState::Fulfilled;
    match kind {
        ReactionKind::Then => {
            let handler = if fulfilled { b } else { c };
            if !is_callable(&vm.rt, handler) {
                return settle_derived(vm, a, fulfilled, value);
            }
            match call_this(&mut vm.rt, handler, Value::UNDEFINED, &[value]) {
                Ok(outcome) => settle_derived(vm, a, true, outcome),
                Err(_) => {
                    let reason = caught(vm)?;
                    settle_derived(vm, a, false, reason)
                }
            }
        }
        ReactionKind::Handle => {
            let handler = if fulfilled { b } else { c };
            if !is_callable(&vm.rt, handler) {
                // Only a rejection gets here: the derived promise rejects with it, unhandled.
                return settle_unheld(vm, false, value);
            }
            match call_this(&mut vm.rt, handler, Value::UNDEFINED, &[value]) {
                // Fulfilling a promise nobody holds with a primitive shows nowhere.
                Ok(outcome) if !is_object(outcome) => Ok(()),
                Ok(outcome) => settle_unheld(vm, true, outcome),
                Err(_) => {
                    let reason = caught(vm)?;
                    settle_unheld(vm, false, reason)
                }
            }
        }
        ReactionKind::AwaitValue if fulfilled => asyncfn::step(vm, a, StepInput::Send(value)),
        ReactionKind::AwaitValue => {
            let exc = wrap_thrown(&mut vm.rt, value)?;
            asyncfn::step(vm, a, StepInput::Throw(exc))
        }
        ReactionKind::Await => asyncfn::step(vm, a, StepInput::Send(Value::NONE)),
        ReactionKind::Adopt if fulfilled => resolve_unlocked(vm, a, value),
        ReactionKind::Adopt => settle(vm, a, PromiseState::Rejected, value),
        ReactionKind::Future => complete_future(vm, a, fulfilled, value),
        ReactionKind::Finally => run_finally(vm, a, b, to, value),
        ReactionKind::FinallyPass => {
            if !fulfilled {
                return settle(vm, a, PromiseState::Rejected, value);
            }
            if b.is_int() && b.as_int() == PromiseState::Fulfilled as i64 {
                resolve_unlocked(vm, a, c)
            } else {
                settle(vm, a, PromiseState::Rejected, c)
            }
        }
        ReactionKind::Combinator => {
            let index = usize::try_from(b.as_int()).unwrap_or(0);
            combinator_step(vm, a, index, c.as_int(), to, value)
        }
        ReactionKind::WatchMain if fulfilled => Ok(()),
        ReactionKind::WatchMain => host::report_main_rejection(vm, value),
        ReactionKind::Import if fulfilled && c == Value::TRUE => resolve_unlocked(vm, a, b),
        ReactionKind::Import if fulfilled => settle(vm, a, PromiseState::Fulfilled, b),
        ReactionKind::Import => settle(vm, a, PromiseState::Rejected, value),
    }
}

/// Settles the derived promise of a [`ReactionKind::Handle`] reaction, which exists from
/// here on: resolving it with an object reads its `then`, and its rejection is tracked as
/// unhandled, exactly as for the promise `then` would have returned.
fn settle_unheld(vm: &mut VmThread, fulfilled: bool, value: Value) -> PyResult<()> {
    abi::rooted(&mut vm.rt, 1, |rt, roots| {
        roots.set(0, value);
        let vm = vm_of(rt);
        let derived = new_promise(vm)?;
        settle_derived(vm, derived, fulfilled, roots[0])
    })
}

/// `NewPromiseResolveThenableJob(p, thenable, then)`.
fn resolve_thenable_job(vm: &mut VmThread, p: Value, thenable: Value, then: Value) -> PyResult<()> {
    let u = Value::UNDEFINED;
    if then.is_undefined() {
        return match asyncfn::to_promise(vm, thenable) {
            Ok(source) => push(vm, source, ReactionKind::Adopt, p, u, u),
            Err(_) => {
                let reason = caught(vm)?;
                settle(vm, p, PromiseState::Rejected, reason)
            }
        };
    }
    if then == vm.state(&JS_PROMISE_THEN_KEY) && is_promise(&vm.rt, thenable) {
        return push(vm, thenable, ReactionKind::Adopt, p, u, u);
    }
    let (resolve_fn, reject_fn, record) = resolving_functions(vm, p)?;
    if call_this(&mut vm.rt, then, thenable, &[resolve_fn, reject_fn]).is_err() {
        let reason = caught(vm)?;
        if claim(&vm.rt, record) {
            settle(vm, p, PromiseState::Rejected, reason)?;
        }
    }
    Ok(())
}

/// Completes a per-await asyncio future from a settled promise, unless it is done
/// (cancelled by its awaiter, typically).
fn complete_future(vm: &mut VmThread, future: Value, fulfilled: bool, value: Value) -> PyResult<()> {
    let done = call_named(&mut vm.rt, future, "done", &[])?;
    if done.is_bool() && done.as_bool() {
        return Ok(());
    }
    if fulfilled {
        call_named(&mut vm.rt, future, "set_result", &[value])?;
    } else {
        let exception = wrap_thrown(&mut vm.rt, value)?;
        call_named(&mut vm.rt, future, "set_exception", &[exception])?;
    }
    Ok(())
}

/// `obj.<method>(*args)` for a static method name.
fn call_named(rt: &mut Rt, obj: Value, method: &'static str, args: &[Value]) -> PyResult<Value> {
    let key = name(rt, method)?;
    let function = attribute::getattr(rt, obj, key)?;
    call::call(rt, function, args, Value::NONE)
}

/// Settles a derived promise or capability: a capability tuple `(promise, resolve, reject)`
/// through its functions, a promise directly, `undefined` not at all.
pub(super) fn settle_derived(vm: &mut VmThread, derived: Value, fulfilled: bool, value: Value) -> PyResult<()> {
    if let Some(capability) = Gc::<Tuple>::exact(derived) {
        let function = tuple::item(capability, if fulfilled { 1 } else { 2 });
        call::call(&mut vm.rt, function, &[value], Value::NONE)?;
        return Ok(());
    }
    if !is_promise(&vm.rt, derived) {
        return Ok(());
    }
    if fulfilled {
        resolve_unlocked(vm, derived, value)
    } else {
        settle(vm, derived, PromiseState::Rejected, value)
    }
}

/// Rejects `derived` with the pending exception (the spec's `IfAbruptRejectPromise`).
fn reject_abrupt(vm: &mut VmThread, derived: Value) -> PyResult<()> {
    let reason = caught(vm)?;
    settle_derived(vm, derived, false, reason)
}

/// The promise of a derived promise or capability tuple.
fn derived_promise(derived: Value) -> Value {
    Gc::<Tuple>::exact(derived).map_or(derived, |capability| tuple::item(capability, 0))
}

// ---------------------------------------------------------------------------------------
// Resolving functions and capabilities.
// ---------------------------------------------------------------------------------------

/// The private class of a resolving-function pair's record: a fixed instance, one sized
/// allocation, whose fields are the promise, `already_resolved` and the owner thread's host.
/// Only [`resolving_functions`] makes one, and the class has no subclass, so an object of
/// this class has exactly these fields.
static RESOLVING_RECORD_TYPE: TypeKey = TypeKey::new("js.PromiseResolvingRecord");
const R_PROMISE: u32 = 0;
const R_ALREADY: u32 = 1;
const R_HOST: u32 = 2;
const RECORD_FIELDS: u16 = 3;

static RESOLVE_FN: MethodDef = MethodDef::method(
    "",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: resolving_resolve },
).with_js_length(1).with_trace(trace_resolving_resolve).with_probe(probe_resolving_resolve);
static REJECT_FN: MethodDef = MethodDef::method(
    "",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: resolving_reject },
).with_js_length(1).with_trace(trace_resolving_reject).with_probe(probe_resolving_reject);

/// `CreateResolvingFunctions(p)`: `(resolve, reject, record)`. The record remembers the
/// owner thread's host, so a call from another thread settles `p` on its owner.
pub(crate) fn resolving_functions(vm: &mut VmThread, p: Value) -> PyResult<(Value, Value, Value)> {
    let owner = host::host_value(vm)?;
    let ty = match realm(&vm.rt).record.get() {
        Some(ty) => ty,
        None => registered(&mut vm.rt, &RESOLVING_RECORD_TYPE)?,
    };
    let rt = &mut vm.rt;
    let record = instance::new_fixed::<{ RECORD_FIELDS as usize }>(rt, ty)?;
    for (index, value) in [(R_PROMISE, p), (R_ALREADY, Value::FALSE), (R_HOST, owner)] {
        // SAFETY: a record has `RECORD_FIELDS` fields.
        unsafe { instance::set_field_unchecked(rt, record, index, value) };
    }
    let resolve_fn = descr::new_native_function(rt, &RESOLVE_FN, record)?;
    let reject_fn = descr::new_native_function(rt, &REJECT_FN, record)?;
    Ok((resolve_fn, reject_fn, record))
}

/// Sets a resolving record's `already_resolved`; false when it was already set, or when
/// `record` is no record.
#[inline]
fn claim(rt: &Rt, record: Value) -> bool {
    let is_record = record.is_obj()
        && realm(rt).record.get().is_some_and(|ty| rt.type_of(record).as_ptr() == ty.as_ptr());
    // SAFETY: a record has `RECORD_FIELDS` fields.
    if !is_record || unsafe { instance::field_unchecked(record, R_ALREADY) } == Value::TRUE {
        return false;
    }
    // SAFETY: as above.
    unsafe { instance::set_field_unchecked(rt, record, R_ALREADY, Value::TRUE) };
    true
}

fn resolving_call(rt: &mut Rt, record: Value, args: &[Value], fulfil: bool) -> PyResult<Value> {
    if !claim(rt, record) {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: `claim` accepted a record, which has `RECORD_FIELDS` fields.
    let (p, owner) = unsafe { (instance::field_unchecked(record, R_PROMISE), instance::field_unchecked(record, R_HOST)) };
    let value = arg(args, 0);
    let vm = vm_of(rt);
    if host::post_to_owner(vm, owner, p, fulfil, value)? {
        return Ok(Value::UNDEFINED);
    }
    if fulfil {
        resolve_unlocked(vm, p, value)?;
    } else {
        settle(vm, p, PromiseState::Rejected, value)?;
    }
    Ok(Value::UNDEFINED)
}

fn resolving_resolve(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    resolving_call(rt, record, args, true)
}

fn resolving_reject(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    resolving_call(rt, record, args, false)
}

/// Whether queuing a job from a compiled trace reaches no guest code: no asyncio loop is
/// running, which a job queued outside a drain asks for one (`call_soon`).
fn queues_quietly(vm: &VmThread) -> bool {
    host::running_loop(vm).is_none()
}

/// Whether resolving a promise with `value` from a compiled trace reaches no guest code:
/// no `then` lookup can (a primitive, or an exact promise without own properties under the
/// native `then`), and the jobs queue quietly ([`queues_quietly`]).
fn resolves_quietly(vm: &VmThread, value: Value) -> bool {
    // A primitive never reaches `then`: its state is not read.
    queues_quietly(vm) && (!is_object(value) || needs_no_then(vm, value, pristine_then(vm)))
}

/// [`resolves_quietly`]'s condition on `value` alone, given whether `then` is the native one.
fn needs_no_then(vm: &VmThread, value: Value, pristine: bool) -> bool {
    !is_object(value) || (pristine && is_exact(&vm.rt, value) && field(&vm.rt, value, P_DICT.into()).is_unbound())
}

fn probe_resolving_resolve(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    names.is_none() && resolves_quietly(vm_of(rt), arg(args, 0))
}

fn trace_resolving_resolve(rt: &mut Rt, record: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    probe_resolving_resolve(rt, record, args, names).then(|| resolving_call(rt, record, args, true))
}

fn probe_resolving_reject(rt: &mut Rt, _: Value, _: &[Value], names: Value) -> bool {
    names.is_none() && queues_quietly(vm_of(rt))
}

fn trace_resolving_reject(rt: &mut Rt, record: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    probe_resolving_reject(rt, record, args, names).then(|| resolving_call(rt, record, args, false))
}

static CAPABILITY_EXECUTOR: MethodDef = MethodDef::method(
    "",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: capability_executor },
).with_js_length(2);

/// `GetCapabilitiesExecutor`: records the resolving functions a constructor hands it.
fn capability_executor(rt: &mut Rt, record: Value, args: &[Value]) -> PyResult<Value> {
    let items = Gc::<List>::exact(record).expect("a capability record");
    if !item(items, 0).is_undefined() || !item(items, 1).is_undefined() {
        return Err(type_error(
            rt,
            "Promise executor has already been invoked with non-undefined arguments",
        ));
    }
    list::setitem(rt, items, small(0), arg(args, 0))?;
    list::setitem(rt, items, small(1), arg(args, 1))?;
    Ok(Value::UNDEFINED)
}

/// `NewPromiseCapability(ctor)` for a constructor other than `%Promise%`: the tuple
/// `(promise, resolve, reject)`; `new ctor(executor)` follows JS `new`.
fn new_capability(vm: &mut VmThread, ctor: Value) -> PyResult<Value> {
    let rt = &mut vm.rt;
    let record = list::from_slice(rt, &[Value::UNDEFINED, Value::UNDEFINED])?;
    let executor = descr::new_native_function(rt, &CAPABILITY_EXECUTOR, record)?;
    let js_new = vm.intrinsic(Intrinsic::JsNew);
    let rt = &mut vm.rt;
    let promise = if js_new.is_unbound() {
        call::call(rt, ctor, &[executor], Value::NONE)?
    } else {
        call::call(rt, js_new, &[ctor, executor], Value::NONE)?
    };
    let items = Gc::<List>::exact(record).expect("a capability record");
    let (resolve_fn, reject_fn) = (item(items, 0), item(items, 1));
    if !is_callable(rt, resolve_fn) || !is_callable(rt, reject_fn) {
        return Err(type_error(rt, "Promise resolve or reject function is not callable"));
    }
    tuple::from_slice(rt, &[promise, resolve_fn, reject_fn])
}

/// The derived promise (or capability) of a promise made by `ctor`.
fn new_derived(vm: &mut VmThread, ctor: Value) -> PyResult<Value> {
    if is_promise_ctor(&vm.rt, ctor) {
        new_promise(vm)
    } else {
        new_capability(vm, ctor)
    }
}

/// The resolving functions of a derived promise or capability, created once per call site.
fn derived_functions(vm: &mut VmThread, derived: Value, memo: &mut Option<(Value, Value)>) -> PyResult<(Value, Value)> {
    if let Some(pair) = *memo {
        return Ok(pair);
    }
    let pair = match Gc::<Tuple>::exact(derived) {
        Some(capability) => (tuple::item(capability, 1), tuple::item(capability, 2)),
        None => {
            let (resolve_fn, reject_fn, _) = resolving_functions(vm, derived)?;
            (resolve_fn, reject_fn)
        }
    };
    *memo = Some(pair);
    Ok(pair)
}

// ---------------------------------------------------------------------------------------
// The Python view: constructor, await protocol, repr, statics.
// ---------------------------------------------------------------------------------------

/// A JS static taking any number of arguments whose `self_` is the JS `this` it is called
/// with (the constructor, possibly a subclass).
const fn class_fn(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::class_method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f }).with_js_receiver()
}

static PROMISE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: promise_new }),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: promise_init }),
    MethodDef::method("__await__", NativeFn::NoArgs(promise_await)),
    MethodDef::method("__next__", NativeFn::NoArgs(promise_next)),
    MethodDef::method("send", NativeFn::OneArg(promise_send_method)),
    MethodDef::method("throw", NativeFn::Positional { min: 1, max: 3, f: promise_throw }),
    MethodDef::method("close", NativeFn::NoArgs(promise_close)),
    MethodDef::method("__repr__", NativeFn::NoArgs(promise_repr)),
    class_fn("resolve", static_resolve).with_trace(trace_static_resolve).with_probe(probe_static_resolve),
    class_fn("reject", static_reject),
    class_fn("all", static_all),
    class_fn("allSettled", static_all_settled),
    class_fn("race", static_race).with_trace(trace_static_race).with_probe(probe_static_race),
    class_fn("any", static_any),
    class_fn("withResolvers", static_with_resolvers).with_trace(trace_static_with_resolvers).with_probe(probe_static_with_resolvers),
    class_fn("try", static_try),
];

/// A `Promise.prototype` method taking `this` plus any arguments.
const fn proto_method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f })
}

static PROTO_METHODS: &[MethodDef] = &js_receivers([
    proto_method("then", proto_then)
        .with_js_length(2)
        .with_trace(trace_then)
        .with_probe(probe_reaction)
        .with_js_void(&VOID_THEN),
    proto_method("catch", proto_catch)
        .with_trace(trace_catch)
        .with_probe(probe_reaction)
        .with_js_void(&VOID_CATCH),
    proto_method("finally", proto_finally).with_trace(trace_finally).with_probe(probe_reaction),
]);

/// Whether a `then`, `catch` or `finally` call with the window `args` (`this` first) only
/// stores a reaction, so that a compiled trace may run the method's body
/// (`MethodDef::with_trace`): `this` is an exact promise without own properties while
/// `Promise.prototype.then` is the native one, so no `then` or `constructor` lookup can
/// reach guest code, and it is still pending, so no job is queued (queuing one may ask a
/// Python event loop for a drain).
/// The receiver of such a call, validated once: the bodies below store their reaction on it
/// without the checks of the generic entries.
#[inline]
fn stores_reaction(vm: &VmThread, args: &[Value], names: Value) -> Option<Value> {
    let &this = args.first()?;
    if !names.is_none() || !is_exact(&vm.rt, this) {
        return None;
    }
    let fields = View::of(this)?;
    (fields.get(P_DICT as usize).is_unbound()
        && state_word(fields.get(P_STATE as usize)) & STATE_MASK == 0
        && pristine_then(vm))
    .then_some(this)
}

/// The probe of the trace bodies: a receiver settled or patched when a trace is recorded
/// keeps the generic call.
fn probe_reaction(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    stores_reaction(vm_of(rt), args, names).is_some()
}

fn trace_then(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let vm = vm_of(rt);
    let this = stores_reaction(vm, args, names)?;
    Some(then_exact(vm, this, arg(args, 1), arg(args, 2)))
}

fn trace_catch(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let vm = vm_of(rt);
    let this = stores_reaction(vm, args, names)?;
    Some(then_exact(vm, this, Value::UNDEFINED, arg(args, 1)))
}

fn trace_finally(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let vm = vm_of(rt);
    let this = stores_reaction(vm, args, names)?;
    Some(finally_exact(vm, this, arg(args, 1)))
}

/// Whether the derived promise of a call whose result nothing reads stays invisible:
/// nothing watches allocations (it would be missing from them) or traces calls.
fn unobserved(vm: &VmThread) -> bool {
    !vm.rt.heap().alloc_observed() && !vm.tracing_active()
}

/// `then(on_ok, on_err)` on the validated receiver `this` when nothing reads the result:
/// the handlers alone, without the derived promise ([`ReactionKind::Handle`]).
fn handle(vm: &mut VmThread, this: Value, on_ok: Value, on_err: Value) -> PyResult<Value> {
    let on_ok = if is_callable(&vm.rt, on_ok) { on_ok } else { Value::UNDEFINED };
    let on_err = if is_callable(&vm.rt, on_err) { on_err } else { Value::UNDEFINED };
    push(vm, this, ReactionKind::Handle, Value::UNDEFINED, on_ok, on_err)?;
    Ok(Value::UNDEFINED)
}

fn void_then(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    match stores_reaction(vm, args, Value::NONE) {
        Some(this) if unobserved(vm) => handle(vm, this, arg(args, 1), arg(args, 2)),
        _ => proto_then(rt, bound, args),
    }
}

fn void_catch(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    match stores_reaction(vm, args, Value::NONE) {
        Some(this) if unobserved(vm) => handle(vm, this, Value::UNDEFINED, arg(args, 1)),
        _ => proto_catch(rt, bound, args),
    }
}

fn trace_void_then(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let vm = vm_of(rt);
    let this = stores_reaction(vm, args, names).filter(|_| unobserved(vm))?;
    Some(handle(vm, this, arg(args, 1), arg(args, 2)))
}

fn trace_void_catch(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let vm = vm_of(rt);
    let this = stores_reaction(vm, args, names).filter(|_| unobserved(vm))?;
    Some(handle(vm, this, Value::UNDEFINED, arg(args, 1)))
}

static VOID_THEN: JsVoid = JsVoid { call: void_then, trace: trace_void_then };
static VOID_CATCH: JsVoid = JsVoid { call: void_catch, trace: trace_void_catch };

/// `AggregateError.prototype`'s `constructor`, `name` and `message`: writable, configurable,
/// not enumerable.
const HIDDEN: Attributes = Attributes {
    writable: true,
    enumerable: false,
    configurable: true,
};

/// `Promise.prototype[Symbol.toStringTag]`: configurable only.
const TAG: Attributes = Attributes {
    writable: false,
    enumerable: false,
    configurable: true,
};

static AGGREGATE_ERROR_METHODS: &[MethodDef] = &[MethodDef::method(
    "__init__",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: aggregate_init },
)];

/// Creates `Promise`, `Promise.prototype` and `AggregateError`, adds them to the JS globals
/// and registers the promise's native await step.
///
/// # Errors
/// Allocation and type-creation failures; `SystemError` before `Error` exists.
pub(crate) fn install(vm: &mut VmThread, globals: Gc<Dict>) -> PyResult<()> {
    let ty = super::native_expando::new_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "Promise",
            module: "js",
            doc: Some("The JavaScript Promise class."),
            layout: InstanceLayout {
                dict_field: P_DICT,
                ..instance::layout(PROMISE_FIELDS)
            },
            flags: TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
            methods: PROMISE_METHODS,
        },
        &[],
    )?;
    vm.register_type(&JS_PROMISE_TYPE, ty);
    let base = vm.rt.ty(objects::BuiltinType::Object);
    let record = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "PromiseResolvingRecord",
            module: "js",
            doc: Some("The record a promise's resolving functions share."),
            layout: instance::layout(RECORD_FIELDS),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[base],
    )?;
    vm.register_type(&RESOLVING_RECORD_TYPE, record);
    // A repeated installation keeps the earlier types and replaces the prototype.
    let realm = &vm.interpreter().js_promise;
    realm.ty.set(vm.registered_type(&JS_PROMISE_TYPE));
    realm.record.set(vm.registered_type(&RESOLVING_RECORD_TYPE));
    realm.proto.set(None);
    let rt = &mut vm.rt;
    let proto = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(proto).expect("fresh dict");
    add_natives(rt, storage, PROTO_METHODS)?;
    let class = ty.value(rt);
    put(rt, storage, "constructor", class)?;
    let tag_key = super::symbols::to_string_tag(rt);
    let tag = new_str(rt, "Promise")?;
    properties::install_data(rt, storage, tag_key, tag, TAG)?;
    let then_key = name(rt, "then")?;
    let then = dict::lookup(rt, storage, then_key)?.unwrap_or(Value::UNDEFINED);
    put(rt, type_namespace(ty), "prototype", proto)?;
    put(rt, globals, "Promise", class)?;
    vm.set_state(&JS_PROMISE_PROTO_KEY, proto);
    vm.set_state(&JS_PROMISE_THEN_KEY, then);
    let error = registered(&mut vm.rt, &JS_ERROR_TYPE)?;
    let aggregate = super::native_expando::new_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "AggregateError",
            module: "js",
            doc: None,
            layout: error.layout(),
            flags: TypeFlags::BASE_TYPE,
            methods: AGGREGATE_ERROR_METHODS,
        },
        &[error],
    )?;
    vm.register_type(&JS_AGGREGATE_ERROR_TYPE, aggregate);
    let rt = &mut vm.rt;
    let class = aggregate.value(rt);
    let prototype_key = name(rt, "prototype")?;
    let Some(error_prototype) = dict::lookup(rt, type_namespace(error), prototype_key)? else {
        return Err(rt.raise(Exc::SystemError, "Error.prototype must exist before AggregateError"));
    };
    let prototype = properties::create(rt, error_prototype)?;
    let storage = Gc::<Dict>::downcast(prototype).expect("properties::create returns a dict");
    let shown = new_str(rt, "AggregateError")?;
    let empty = new_str(rt, "")?;
    for (key, value) in [("constructor", class), ("name", shown), ("message", empty)] {
        let key = name(rt, key)?;
        properties::install_data(rt, storage, key, value, HIDDEN)?;
    }
    put(rt, type_namespace(aggregate), "prototype", prototype)?;
    put(rt, globals, "AggregateError", class)?;

    coro::register_native_send(NativeSend {
        ty: &JS_PROMISE_TYPE,
        send: native_send,
        ready: native_ready,
        awaitables: &PROMISE_TYPES,
        awaited: native_awaited,
        await_ready: native_ready,
    });
    Ok(())
}

/// `Promise.__new__(cls, ...)`: a pending promise of `cls`.
fn promise_new(rt: &mut Rt, cls: Value, _: &[Value]) -> PyResult<Value> {
    let base = registered(rt, &JS_PROMISE_TYPE)?;
    match Gc::<Type>::downcast(cls) {
        Some(ty) if mro::is_subtype(ty, base) => instance::new(rt, ty),
        _ => Err(type_error(rt, "Promise.__new__(X): X is not a subtype of Promise")),
    }
}

/// `new Promise(executor)`: runs `executor(resolve, reject)` at once; a throw rejects
/// unless already resolved.
fn promise_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let executor = arg(args, 0);
    if !is_callable(rt, executor) {
        let shown = shown(rt, executor);
        return Err(type_error(rt, format_args!("Promise resolver {shown} is not a function")));
    }
    let vm = vm_of(rt);
    let (resolve_fn, reject_fn, record) = resolving_functions(vm, this)?;
    if call_this(&mut vm.rt, executor, Value::UNDEFINED, &[resolve_fn, reject_fn]).is_err() {
        let reason = caught(vm)?;
        if claim(&vm.rt, record) {
            settle(vm, this, PromiseState::Rejected, reason)?;
        }
    }
    Ok(Value::NONE)
}

/// A value as V8 names it in "is not a function" messages.
fn shown(rt: &mut Rt, value: Value) -> String {
    if is_primitive(value) {
        return to_text(rt, value).unwrap_or_default();
    }
    if Gc::<List>::downcast(value).is_some() {
        return "[object Array]".to_owned();
    }
    "#<Object>".to_owned()
}

/// `__await__`: the promise is its own (stateless) await iterator.
fn promise_await(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn promise_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    promise_send_method(rt, this, Value::NONE)
}

fn promise_send_method(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    match native_send(rt, this, value)? {
        Sent::Yielded(v) => Ok(v),
        Sent::Returned(v) => Err(rt.raise(
            Exc::StopIteration,
            if v.is_none() { ErrArg::Empty } else { ErrArg::Value(v) },
        )),
    }
}

/// `throw(...)`: the iterator holds no state, so the exception propagates as is (a task
/// cancelled while awaiting a promise gets its `CancelledError` back).
fn promise_throw(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let exception = coro::normalize_throw(vm, args)?;
    Err(vm.rt.raise_value(exception))
}

fn promise_close(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// `<Promise pending>`, `<Promise fulfilled: 1>`, `<Promise rejected: Error('x')>`.
fn promise_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).display_name().to_string();
    let text = match state(rt, this) {
        PromiseState::Pending => format!("<{class} pending>"),
        to => {
            let value = result(rt, this);
            let shown = repr::repr(rt, value)?;
            let shown = Gc::<Str>::exact(shown).map_or_else(String::new, rust_text);
            let word = if to == PromiseState::Fulfilled { "fulfilled" } else { "rejected" };
            format!("<{class} {word}: {shown}>")
        }
    };
    new_str(rt, &text)
}

/// The await step (`SEND` delegate, `send`, `__next__`).
///
/// `undefined` (sent first only by the JS `await` lowering) always yields the promise: a JS
/// await suspends at least one job. Otherwise a settled promise returns its value or raises
/// its reason; a pending one yields a fresh future of the running asyncio loop (so each
/// Python awaiter is cancelled on its own) or, with no loop, the promise itself for a JS
/// driver.
fn native_send(rt: &mut Rt, p: Value, sent: Value) -> PyResult<Sent> {
    let vm = vm_of(rt);
    if sent.is_undefined() {
        mark_handled(&vm.rt, p);
        return Ok(Sent::Yielded(p));
    }
    match state(&vm.rt, p) {
        PromiseState::Fulfilled => {
            mark_handled(&vm.rt, p);
            Ok(Sent::Returned(result(&vm.rt, p)))
        }
        PromiseState::Rejected => {
            mark_handled(&vm.rt, p);
            let reason = result(&vm.rt, p);
            let exception = wrap_thrown(&mut vm.rt, reason)?;
            Err(vm.rt.raise_value(exception))
        }
        PromiseState::Pending => {
            let Some(lp) = host::running_loop(vm) else {
                mark_handled(&vm.rt, p);
                return Ok(Sent::Yielded(p));
            };
            let future = call_named(&mut vm.rt, lp, "create_future", &[])?;
            let u = Value::UNDEFINED;
            push(vm, p, ReactionKind::Future, future, u, u)?;
            let key = name(&mut vm.rt, "_asyncio_future_blocking")?;
            attribute::setattr(&mut vm.rt, future, key, Value::TRUE)?;
            host::attach(vm, lp)?;
            Ok(Sent::Yielded(future))
        }
    }
}

fn native_ready(rt: &Rt, p: Value) -> bool {
    is_exact(rt, p) && state(rt, p) == PromiseState::Fulfilled
}

fn native_awaited(rt: &mut Rt, p: Value) -> Option<Value> {
    if !native_ready(rt, p) {
        return None;
    }
    mark_handled(rt, p);
    Some(result(rt, p))
}

// ---------------------------------------------------------------------------------------
// Promise.prototype.
// ---------------------------------------------------------------------------------------

/// `this` of a prototype method as a promise: Python awaitables convert (cached by
/// `asyncfn::to_promise`); anything else is a `TypeError`.
fn this_promise(vm: &mut VmThread, this: Value, method: &str) -> PyResult<Value> {
    if is_promise(&vm.rt, this) {
        return Ok(this);
    }
    if asyncfn::is_python_awaitable(vm, this) {
        return asyncfn::to_promise(vm, this);
    }
    let shown = shown(&mut vm.rt, this);
    Err(type_error(
        &mut vm.rt,
        format_args!("Method Promise.prototype.{method} called on incompatible receiver {shown}"),
    ))
}

/// `PerformPromiseThen` with the derived promise of `this`'s species (a capability for a
/// subclass instance, an exact promise otherwise).
fn then_impl(vm: &mut VmThread, this: Value, on_ok: Value, on_err: Value) -> PyResult<Value> {
    if is_exact(&vm.rt, this) {
        return then_exact(vm, this, on_ok, on_err);
    }
    let ctor = vm.rt.type_of(this).value(&vm.rt);
    let derived = new_capability(vm, ctor)?;
    let on_ok = if is_callable(&vm.rt, on_ok) { on_ok } else { Value::UNDEFINED };
    let on_err = if is_callable(&vm.rt, on_err) { on_err } else { Value::UNDEFINED };
    push(vm, this, ReactionKind::Then, derived, on_ok, on_err)?;
    Ok(derived_promise(derived))
}

/// [`then_impl`] of an exact promise: an exact derived promise.
fn then_exact(vm: &mut VmThread, this: Value, on_ok: Value, on_err: Value) -> PyResult<Value> {
    let derived = new_promise(vm)?;
    let on_ok = if is_callable(&vm.rt, on_ok) { on_ok } else { Value::UNDEFINED };
    let on_err = if is_callable(&vm.rt, on_err) { on_err } else { Value::UNDEFINED };
    push(vm, this, ReactionKind::Then, derived, on_ok, on_err)?;
    Ok(derived)
}

/// `finally(on_finally)` of an exact promise whose `then` is the native one.
fn finally_exact(vm: &mut VmThread, this: Value, on_finally: Value) -> PyResult<Value> {
    if !is_callable(&vm.rt, on_finally) {
        return then_exact(vm, this, on_finally, on_finally);
    }
    let target = new_promise(vm)?;
    push(vm, this, ReactionKind::Finally, target, on_finally, Value::UNDEFINED)?;
    Ok(target)
}

fn proto_then(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let this = this_promise(vm, args[0], "then")?;
    then_impl(vm, this, arg(args, 1), arg(args, 2))
}

/// `this` of `catch`/`finally`: promises and Python awaitables as for `then`, other objects
/// as generic thenables.
#[inline]
fn generic_this(vm: &mut VmThread, this: Value, method: &str) -> PyResult<Value> {
    if is_exact(&vm.rt, this) {
        return Ok(this);
    }
    foreign_this(vm, this, method)
}

/// [`generic_this`] of anything but an exact promise.
#[inline(never)]
fn foreign_this(vm: &mut VmThread, this: Value, method: &str) -> PyResult<Value> {
    if !is_promise(&vm.rt, this) && !asyncfn::is_python_awaitable(vm, this) && is_object(this) {
        return Ok(this);
    }
    this_promise(vm, this, method)
}

/// `catch(onRejected)`: `this.then(undefined, onRejected)`.
fn proto_catch(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let this = generic_this(vm, args[0], "catch")?;
    let on_err = arg(args, 1);
    if fast_then(vm, this)? {
        return then_impl(vm, this, Value::UNDEFINED, on_err);
    }
    invoke_then(vm, this, Value::UNDEFINED, on_err)
}

static FINALLY_FULFILLED: MethodDef = MethodDef::method(
    "",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: finally_fulfilled },
).with_js_length(1);
static FINALLY_REJECTED: MethodDef = MethodDef::method(
    "",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: finally_rejected },
).with_js_length(1);

/// `finally(onFinally)`: `then(thenFinally, catchFinally)`, whose handlers call
/// `onFinally()`, wait for its result and restore the original outcome.
fn proto_finally(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let this = generic_this(vm, args[0], "finally")?;
    let on_finally = arg(args, 1);
    if fast_then(vm, this)? {
        return finally_exact(vm, this, on_finally);
    }
    let (on_ok, on_err) = if is_callable(&vm.rt, on_finally) {
        (
            descr::new_native_function(&mut vm.rt, &FINALLY_FULFILLED, on_finally)?,
            descr::new_native_function(&mut vm.rt, &FINALLY_REJECTED, on_finally)?,
        )
    } else {
        (on_finally, on_finally)
    };
    invoke_then(vm, this, on_ok, on_err)
}

/// The private native reaction: with nothing to assimilate, the pass-through and adoption
/// jobs are adjacent, neither runs guest code, and only the latter queues a settlement.
fn run_finally(vm: &mut VmThread, target: Value, cleanup: Value, to: PromiseState, original: Value) -> PyResult<()> {
    let outcome = match call_this(&mut vm.rt, cleanup, Value::UNDEFINED, &[]) {
        Ok(outcome) => outcome,
        Err(_) => return reject_abrupt(vm, target),
    };
    if !is_object(outcome) && (to == PromiseState::Rejected || !is_object(original))
        && !vm.rt.heap().alloc_observed() && !vm.tracing_active() && pristine_then(vm)
    {
        let word = bits(&vm.rt, target);
        // Python can explicitly initialize the returned promise during cleanup.
        // If it cannot adopt our result, its intermediate rejection is observable.
        if word & (STATE_MASK | LOCKED) == 0 {
            set_bits(&vm.rt, target, word | LOCKED);
            let u = Value::UNDEFINED;
            return host::enqueue(vm, Job {
                kind: JobKind::ForwardFinally(to == PromiseState::Fulfilled),
                v: [target, original, u, u],
            });
        }
    }
    match finally_outcome(vm, outcome, to, original) {
        Ok(p) => resolve_unlocked(vm, target, p),
        Err(_) => reject_abrupt(vm, target),
    }
}

/// The body of `thenFinally`/`catchFinally`: `onFinally()`, then a promise that settles
/// like `Promise.resolve(result)` rejects, or else with the original outcome.
fn finally_step(vm: &mut VmThread, on_finally: Value, to: PromiseState, value: Value) -> PyResult<Value> {
    let outcome = call_this(&mut vm.rt, on_finally, Value::UNDEFINED, &[])?;
    finally_outcome(vm, outcome, to, value)
}

fn finally_outcome(vm: &mut VmThread, outcome: Value, to: PromiseState, value: Value) -> PyResult<Value> {
    if !is_object(outcome) {
        // PromiseResolve would produce a private, already-fulfilled promise. Enqueue
        // its pass-through reaction in the same context and at the same queue position.
        let target = new_promise(vm)?;
        let job = Job {
            kind: JobKind::Reaction(ReactionKind::FinallyPass, PromiseState::Fulfilled),
            v: [target, small(to as i64), value, outcome],
        };
        host::enqueue(vm, job)?;
        return Ok(target);
    }
    let source = resolved(vm, outcome)?;
    let target = new_promise(vm)?;
    push(vm, source, ReactionKind::FinallyPass, target, small(to as i64), value)?;
    Ok(target)
}

fn finally_fulfilled(rt: &mut Rt, on_finally: Value, args: &[Value]) -> PyResult<Value> {
    finally_step(vm_of(rt), on_finally, PromiseState::Fulfilled, arg(args, 0))
}

fn finally_rejected(rt: &mut Rt, on_finally: Value, args: &[Value]) -> PyResult<Value> {
    finally_step(vm_of(rt), on_finally, PromiseState::Rejected, arg(args, 0))
}

// ---------------------------------------------------------------------------------------
// Statics.
// ---------------------------------------------------------------------------------------

/// `Promise.resolve(x)` with `this` = `ctor`.
fn resolve_with(vm: &mut VmThread, ctor: Value, value: Value) -> PyResult<Value> {
    if is_promise_ctor(&vm.rt, ctor) {
        return resolved(vm, value);
    }
    if is_promise(&vm.rt, value) && vm.rt.type_of(value).value(&vm.rt) == ctor {
        return Ok(value);
    }
    let capability = new_capability(vm, ctor)?;
    settle_derived(vm, capability, true, value)?;
    Ok(derived_promise(capability))
}

fn static_resolve(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    resolve_with(vm_of(rt), ctor, arg(args, 0))
}

/// Whether `Promise.resolve(x)` runs no guest code: `%Promise%` itself resolving quietly.
fn probe_static_resolve(rt: &mut Rt, ctor: Value, args: &[Value], names: Value) -> bool {
    let vm = vm_of(rt);
    let value = arg(args, 0);
    // A primitive fulfills the new promise in place: no `then` is read and no job queued.
    names.is_none() && is_promise_ctor(&vm.rt, ctor) && (!is_object(value) || resolves_quietly(vm, value))
}

fn trace_static_resolve(rt: &mut Rt, ctor: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    probe_static_resolve(rt, ctor, args, names).then(|| resolved(vm_of(rt), arg(args, 0)))
}

/// A new promise fulfilled with the primitive `value`: what [`resolved`] makes of one.
#[inline]
fn fulfilled(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    debug_assert!(!is_object(value));
    let p = new_promise(vm)?;
    match View::of(p) {
        // What resolving the fresh promise with a primitive stores: it has no reaction to
        // run and no rejection to track, so nothing else changes.
        Some(fields) => {
            fields.set(&vm.rt, P_PAYLOAD as usize, value);
            fields.set(&vm.rt, P_STATE as usize, small(PromiseState::Fulfilled as i64));
        }
        None => resolve_unlocked(vm, p, value)?,
    }
    Ok(p)
}

fn static_reject(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let derived = new_derived(vm, ctor)?;
    settle_derived(vm, derived, false, arg(args, 0))?;
    Ok(derived_promise(derived))
}

/// `Promise.withResolvers()`: `{ promise, resolve, reject }`.
fn static_with_resolvers(rt: &mut Rt, ctor: Value, _: &[Value]) -> PyResult<Value> {
    /// The keys shared by every `{ promise, resolve, reject }` result of this interpreter.
    static TEMPLATE: StateKey = StateKey::new("js.Promise.withResolvers.template");
    let vm = vm_of(rt);
    let derived = new_derived(vm, ctor)?;
    let (resolve_fn, reject_fn) = derived_functions(vm, derived, &mut None)?;
    super::node::literal(
        &mut vm.rt,
        &TEMPLATE,
        ["promise", "resolve", "reject"],
        [derived_promise(derived), resolve_fn, reject_fn],
    )
}

/// Whether `Promise.withResolvers()` runs no guest code: `%Promise%` itself, which
/// constructs natively.
fn probe_static_with_resolvers(rt: &mut Rt, ctor: Value, _: &[Value], names: Value) -> bool {
    names.is_none() && is_promise_ctor(rt, ctor)
}

fn trace_static_with_resolvers(rt: &mut Rt, ctor: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    probe_static_with_resolvers(rt, ctor, args, names).then(|| static_with_resolvers(rt, ctor, args))
}

/// `Promise.try(fn, ...args)`: a promise of `fn(...args)`'s result or throw.
fn static_try(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let derived = new_derived(vm, ctor)?;
    let function = arg(args, 0);
    let rest = args.get(1..).unwrap_or(&[]);
    match call_this(&mut vm.rt, function, Value::UNDEFINED, rest) {
        Ok(value) => settle_derived(vm, derived, true, value)?,
        Err(_) => reject_abrupt(vm, derived)?,
    }
    Ok(derived_promise(derived))
}

/// Iterates a JS iterable (arrays, strings, Python iterables), feeding each item to `each`.
fn for_each_item(
    vm: &mut VmThread,
    iterable: Value,
    mut each: impl FnMut(&mut VmThread, Value) -> PyResult<()>,
) -> PyResult<()> {
    let plain_object = Gc::<Dict>::downcast(iterable).is_some();
    let method = if iterable.is_none() || iterable.is_undefined() {
        None
    } else {
        super::control::iterator_property(&mut vm.rt, iterable)?
    };
    if method.is_none() && ((!iterable.is_heap() && !iterable.is_str()) || plain_object) {
        let text = if plain_object { "object".to_owned() } else { shown(&mut vm.rt, iterable) };
        return Err(type_error(
            &mut vm.rt,
            format_args!("{text} is not iterable (cannot read property Symbol(Symbol.iterator))"),
        ));
    }
    super::control::for_each_value(&mut vm.rt, iterable, method, |rt, item| each(vm_of(rt), item))
}

/// `C.resolve` for a non-`%Promise%` constructor (looked up once, as the spec does).
fn resolver_of(vm: &mut VmThread, ctor: Value) -> PyResult<Value> {
    if is_promise_ctor(&vm.rt, ctor) {
        return Ok(Value::UNDEFINED);
    }
    let key = name(&mut vm.rt, "resolve")?;
    let resolver = attribute::getattr(&mut vm.rt, ctor, key)?;
    if !is_callable(&vm.rt, resolver) {
        return Err(type_error(&mut vm.rt, "Promise resolve is not a function"));
    }
    Ok(resolver)
}

/// `C.resolve(item)`: native for `%Promise%`, else through the looked-up `resolver`.
fn resolve_item(vm: &mut VmThread, resolver: Value, entry: Value) -> PyResult<Value> {
    if resolver.is_undefined() {
        return resolved(vm, entry);
    }
    call::call(&mut vm.rt, resolver, &[entry], Value::NONE)
}

/// `Promise.all`, `allSettled` and `any`.
const ALL: i64 = 0;
const ALL_SETTLED: i64 = 1;
const ANY: i64 = 2;
/// Aggregate record: `[derived, values (or errors), remaining count]`.
const AGG_DERIVED: usize = 0;
const AGG_VALUES: usize = 1;
const AGG_REMAINING: usize = 2;
/// Element record of the generic path: `[aggregate, index, mode, already called]`.
const E_CALLED: usize = 3;

static ELEMENT_FULFILLED: MethodDef = MethodDef::method(
    "",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: element_fulfilled },
).with_js_length(1);
static ELEMENT_REJECTED: MethodDef = MethodDef::method(
    "",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: element_rejected },
).with_js_length(1);

fn combinator(vm: &mut VmThread, ctor: Value, iterable: Value, mode: i64) -> PyResult<Value> {
    let derived = new_derived(vm, ctor)?;
    let target = derived_promise(derived);
    let rt = &mut vm.rt;
    let values = list::with_capacity(rt, 0)?;
    let values_value = values.value(rt);
    let record = list::from_slice(rt, &[derived, values_value, small(1)])?;
    let aggregate = Gc::<List>::exact(record).expect("fresh list");
    let mut memo = None;
    let outcome = resolver_of(vm, ctor).and_then(|resolver| {
        for_each_item(vm, iterable, |vm, entry| {
            let index = list::len(values);
            list::append(&mut vm.rt, values, Value::UNDEFINED)?;
            let next = resolve_item(vm, resolver, entry)?;
            let remaining = item(aggregate, AGG_REMAINING).as_int() + 1;
            list::setitem(&mut vm.rt, aggregate, small(AGG_REMAINING as i64), small(remaining))?;
            let index_value = small(i64::try_from(index).unwrap_or(i64::MAX));
            if resolver.is_undefined() && fast_then(vm, next)? {
                return push(vm, next, ReactionKind::Combinator, record, index_value, small(mode));
            }
            let element = list::from_slice(&mut vm.rt, &[record, index_value, small(mode), Value::FALSE])?;
            let fulfilled = descr::new_native_function(&mut vm.rt, &ELEMENT_FULFILLED, element)?;
            let rejected = descr::new_native_function(&mut vm.rt, &ELEMENT_REJECTED, element)?;
            let (on_ok, on_err) = match mode {
                ALL => (fulfilled, derived_functions(vm, derived, &mut memo)?.1),
                ANY => (derived_functions(vm, derived, &mut memo)?.0, rejected),
                _ => (fulfilled, rejected),
            };
            invoke_then(vm, next, on_ok, on_err).map(drop)
        })
    });
    if outcome.is_err() {
        reject_abrupt(vm, derived)?;
        return Ok(target);
    }
    count_down(vm, aggregate, mode)?;
    Ok(target)
}

/// One element of `all`/`allSettled`/`any` settled.
fn combinator_step(vm: &mut VmThread, record: Value, index: usize, mode: i64, to: PromiseState, value: Value) -> PyResult<()> {
    let Some(aggregate) = Gc::<List>::exact(record) else {
        return Ok(());
    };
    let derived = item(aggregate, AGG_DERIVED);
    let fulfilled = to == PromiseState::Fulfilled;
    let entry = match (mode, fulfilled) {
        (ALL, false) => return settle_derived(vm, derived, false, value),
        (ANY, true) => return settle_derived(vm, derived, true, value),
        (ALL_SETTLED, _) => {
            let rt = &mut vm.rt;
            let entry = dict::new(rt)?;
            let storage = Gc::<Dict>::exact(entry).expect("fresh dict");
            let status = new_str(rt, if fulfilled { "fulfilled" } else { "rejected" })?;
            put(rt, storage, "status", status)?;
            put(rt, storage, if fulfilled { "value" } else { "reason" }, value)?;
            entry
        }
        _ => value,
    };
    if let Some(values) = Gc::<List>::exact(item(aggregate, AGG_VALUES)) {
        let at = small(i64::try_from(index).unwrap_or(i64::MAX));
        list::setitem(&mut vm.rt, values, at, entry)?;
    }
    count_down(vm, aggregate, mode)
}

/// Decrements the remaining count; at zero settles the aggregate.
fn count_down(vm: &mut VmThread, aggregate: Gc<List>, mode: i64) -> PyResult<()> {
    let remaining = item(aggregate, AGG_REMAINING).as_int() - 1;
    list::setitem(&mut vm.rt, aggregate, small(AGG_REMAINING as i64), small(remaining))?;
    if remaining != 0 {
        return Ok(());
    }
    let derived = item(aggregate, AGG_DERIVED);
    let values = item(aggregate, AGG_VALUES);
    if mode == ANY {
        let error = new_aggregate_error(vm, values, "All promises were rejected")?;
        return settle_derived(vm, derived, false, error);
    }
    settle_derived(vm, derived, true, values)
}

fn element_call(rt: &mut Rt, element: Value, args: &[Value], to: PromiseState) -> PyResult<Value> {
    let items = Gc::<List>::exact(element).expect("an element record");
    if item(items, E_CALLED) == Value::TRUE {
        return Ok(Value::UNDEFINED);
    }
    list::setitem(rt, items, small(E_CALLED as i64), Value::TRUE)?;
    let (record, index, mode) = (item(items, 0), item(items, 1), item(items, 2));
    let index = usize::try_from(index.as_int()).unwrap_or(0);
    combinator_step(vm_of(rt), record, index, mode.as_int(), to, arg(args, 0))?;
    Ok(Value::UNDEFINED)
}

fn element_fulfilled(rt: &mut Rt, element: Value, args: &[Value]) -> PyResult<Value> {
    element_call(rt, element, args, PromiseState::Fulfilled)
}

fn element_rejected(rt: &mut Rt, element: Value, args: &[Value]) -> PyResult<Value> {
    element_call(rt, element, args, PromiseState::Rejected)
}

fn static_all(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    combinator(vm_of(rt), ctor, arg(args, 0), ALL)
}

fn static_all_settled(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    combinator(vm_of(rt), ctor, arg(args, 0), ALL_SETTLED)
}

fn static_any(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    combinator(vm_of(rt), ctor, arg(args, 0), ANY)
}

/// `Promise.race(iterable)`: settles like the first settled item.
fn static_race(rt: &mut Rt, ctor: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let derived = new_derived(vm, ctor)?;
    let target = derived_promise(derived);
    let mut memo = None;
    let outcome = resolver_of(vm, ctor).and_then(|resolver| {
        for_each_item(vm, arg(args, 0), |vm, entry| {
            let next = resolve_item(vm, resolver, entry)?;
            if resolver.is_undefined() && fast_then(vm, next)? {
                let u = Value::UNDEFINED;
                return push(vm, next, ReactionKind::Adopt, derived, u, u);
            }
            let (resolve_fn, reject_fn) = derived_functions(vm, derived, &mut memo)?;
            invoke_then(vm, next, resolve_fn, reject_fn).map(drop)
        })
    });
    if outcome.is_err() {
        reject_abrupt(vm, derived)?;
    }
    Ok(target)
}

/// Whether `Promise.race(items)` runs no guest code: `%Promise%` itself over an array the
/// pristine array iterator walks, every item resolving quietly ([`resolves_quietly`]), so
/// each item only stores or queues an adoption.
fn probe_static_race(rt: &mut Rt, ctor: Value, args: &[Value], names: Value) -> bool {
    let vm = vm_of(rt);
    Gc::<List>::exact(arg(args, 0)).is_some_and(|items| {
        names.is_none()
            && is_promise_ctor(&vm.rt, ctor)
            && queues_quietly(vm)
            && super::control::plain_array_iteration(&vm.rt, arg(args, 0))
            && {
                let pristine = pristine_then(vm);
                (0..list::len(items)).all(|index| needs_no_then(vm, item(items, index), pristine))
            }
    })
}

fn trace_static_race(rt: &mut Rt, ctor: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    if !probe_static_race(rt, ctor, args, names) {
        return None;
    }
    let items = Gc::<List>::exact(arg(args, 0))?;
    let vm = vm_of(rt);
    Some(new_promise(vm).and_then(|target| {
        // What `static_race` does for each item the probe accepted, without the iterator.
        let u = Value::UNDEFINED;
        let outcome = (0..list::len(items)).try_for_each(|index| {
            let next = resolved(vm, item(items, index))?;
            push(vm, next, ReactionKind::Adopt, target, u, u)
        });
        if outcome.is_err() {
            reject_abrupt(vm, target)?;
        }
        Ok(target)
    }))
}

/// `new AggregateError(errors, message)`.
fn new_aggregate_error(vm: &mut VmThread, errors: Value, message: &str) -> PyResult<Value> {
    let ty = registered(&mut vm.rt, &JS_AGGREGATE_ERROR_TYPE)?;
    let class = ty.value(&vm.rt);
    let text = new_str(&mut vm.rt, message)?;
    call::call(&mut vm.rt, class, &[errors, text], Value::NONE)
}

/// `new AggregateError(errors, message?, options?)`: `Error`'s fields plus an `errors` list.
fn aggregate_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let errors = list::with_capacity(&mut vm.rt, 0)?;
    for_each_item(vm, arg(args, 0), |vm, entry| list::append(&mut vm.rt, errors, entry))?;
    let rt = &mut vm.rt;
    let error = registered(rt, &JS_ERROR_TYPE)?;
    let init_key = name(rt, "__init__")?;
    let Some(init) = dict::lookup(rt, type_namespace(error), init_key)? else {
        return Err(rt.raise(Exc::SystemError, "Error.__init__ is missing"));
    };
    call::call_with_self(rt, init, this, &[arg(args, 1), arg(args, 2)], Value::NONE)?;
    let key = name(rt, "errors")?;
    let errors_value = errors.value(rt);
    attribute::setattr(rt, this, key, errors_value)?;
    let key = name(rt, "name")?;
    let shown = new_str(rt, "AggregateError")?;
    attribute::setattr(rt, this, key, shown)?;
    Ok(Value::NONE)
}

/// Item `index` of a record list, `undefined` past the end.
fn item(items: Gc<List>, index: usize) -> Value {
    list::item_at(items, index).unwrap_or(Value::UNDEFINED)
}

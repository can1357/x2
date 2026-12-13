//! `JavaScript` async functions, `await`, async generators and `for await` iterators.
//!
//! A JS `async function` is an ordinary resumable [`GenKind::Coroutine`] whose code carries
//! `CodeFlags::JS`. `call::make_generator` hands it to `start_async_function` right after
//! binding: the body runs synchronously up to its first `await` and the call returns its
//! driver **promise**. Every later resumption is a promise job ([`step`]). Python
//! `async def` never reaches this module: its call still returns an unstarted coroutine.
//!
//! An `await` in a JS async function or async generator is one `YIELD x, dst, JS_AWAIT`: the
//! frame suspends on the operand itself and its driver awaits it ([`promise::await_value`]:
//! a primitive takes one job, anything else subscribes to its promise, [`to_promise`]), then
//! resumes the frame with the fulfillment value in `dst` or throws the reason in. The frame
//! is suspended for at least one job even on a settled promise, as JS requires. A module's
//! top-level `await` is `JsAwait(x)` (the promise of `x`) followed by the ordinary
//! `SEND`/`YIELD_DELEGATED` loop whose first sent value is `undefined`; the `JsPromise` send
//! step answers `undefined` by yielding itself, and the driver resumes the frame with `None`
//! once it settles, when the send step returns the value or raises the reason at the `SEND`.
//!
//! A JS `async function*` is wrapped in a [`JS_ASYNC_GENERATOR_TYPE`] instance: its raw
//! async generator is stepped only by this driver (never by Python's `asend` machinery), and
//! both the JS view (`next`/`return`/`throw`, promises of `{ value, done }`) and the Python
//! view (`__anext__`/`asend`/`athrow`/`aclose`, promises Python can await) queue requests on
//! it. Frames compiled from JS are therefore only ever resumed by this driver.
//!
//! Two resumptions avoid a nested interpreter activation (ADR 0196): a JS `next(v)` call on an
//! idle async generator pushes the raw generator's frame in the caller's driver
//! ([`next_in_driver`]), and a microtask that only resumes a frame runs in the persistent job
//! driver, which goes on with the following such microtasks in the same activation
//! ([`run_job_driver`]). Both finish exactly as [`step`], `resume` and `drain` do.

use abi::{Ctl, FRAME_HEADER_SLOTS, Ins, St, Value};
use objects::dict::Dict;
use objects::list::{self, List};
use objects::typeobj::Type;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, NativeSig, PyResult, Raised, Rt, SigArg, SigEffects,
    SigRet, Slot, TypeFlags, attribute,
    call, container, descr, instance, mro, number, tuple, typeops,
};

use super::host::{Job, JobKind};
use super::ops_helpers::{get_ordinary_prop, get_prop, js_truthy};
use super::promise::{self, PromiseState, ReactionKind};
use super::{
    JS_THROWN_VALUE_TYPE, arg, call_this, host, host_asyncio, is_callable, is_js_instance, name,
    registered, state_rt, type_error, vm_of,
};
use crate::coro;
use crate::generator::{self, AnyGen, GenKind, GenState, Sent, StepEnd};
use crate::operand::Operands;
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;
use compiler::Intrinsic;

/// The wrapper of a JS `async function*` object.
pub static JS_ASYNC_GENERATOR_TYPE: TypeKey = TypeKey::new("js.AsyncGenerator");
/// `JsReturnSignal`: the `BaseException` an async generator's `return(v)` raises at its
/// `yield`, so `finally` blocks run and JS `catch` cannot swallow it.
pub static JS_RETURN_SIGNAL_TYPE: TypeKey = TypeKey::new("js.ReturnSignal");
/// The `for await` adapter over a synchronous iterator.
pub static JS_ASYNC_FROM_SYNC_TYPE: TypeKey = TypeKey::new("js.AsyncFromSyncIterator");

/// The interned `"done"` and `"value"`, read by every `for await` step.
static DONE_NAME: StateKey = StateKey::new("js.asyncfn.done");
/// See [`DONE_NAME`].
static VALUE_NAME: StateKey = StateKey::new("js.asyncfn.value");

/// `JsAsyncGenerator` fields: the raw async generator.
const AG: u32 = 0;
/// The life-cycle state (`START` … `DONE`).
const STATE: u32 = 1;
/// The promise a `return(v)` awaits (`AWAIT_RETURN`, `AWAIT_YIELD_RETURN`).
const AWAITING: u32 = 2;
/// The oldest pending request, inline (almost every generator has at most one): its kind
/// (`UNBOUND` when the queue is empty), its value and its promise.
const FRONT_KIND: u32 = 3;
const FRONT_VALUE: u32 = 4;
const FRONT_PROMISE: u32 = 5;
/// The requests behind the oldest, flattened `[kind, value, promise, …]` in a list read from
/// index [`BACK_HEAD`] on; `UNBOUND` when there are none.
const BACK: u32 = 6;
/// The index in [`BACK`] of the next request.
const BACK_HEAD: u32 = 7;
/// Number of `JsAsyncGenerator` fields.
const AG_FIELDS: u16 = 8;

/// Not started: no instruction ran.
const START: i64 = 0;
/// Suspended at a `yield` (an item was delivered).
const YIELDED: i64 = 1;
/// Serving a request: running, or suspended inside an `await`.
const EXEC: i64 = 2;
/// Completed and awaiting the operand of a `return(v)` request.
const AWAIT_RETURN: i64 = 3;
/// Completed.
const DONE: i64 = 4;
/// Suspended at a `yield` and awaiting the operand of a `return(v)` request before it
/// returns from there (`AsyncGeneratorUnwrapYieldResumption`).
const AWAIT_YIELD_RETURN: i64 = 5;

/// Request kinds ([`OP_MASK`]), with the flags [`PY_VIEW`], [`DIRECT`] and [`PROJECT_ITEM`].
const NEXT: i64 = 0;
/// `return(v)` / `aclose()`.
const RETURN: i64 = 1;
/// `throw(e)` / `athrow(e)`.
const THROW: i64 = 2;
/// The bits of a request's kind.
const OP_MASK: i64 = 3;
/// The request settles the Python way: the item itself, `StopAsyncIteration` at the end.
const PY_VIEW: i64 = 4;
/// The `next()` of a `for await` step ([`request_next`]): its "promise" is the driver of the
/// awaiting frame, which gets the outcome from a job as if it awaited a promise settled with
/// it (`promise::deliver_await`), with no promise made.
const DIRECT: i64 = 8;
/// An idle native `next()` whose consumer has a raw-item continuation. Whether
/// that continuation may run is decided at settlement, not when issuing `next`.
const PROJECT_ITEM: i64 = 16;

/// The carried value of a `JsReturnSignal`.
const SIGNAL_VALUE: u32 = 0;
/// The iterator of a `JsAsyncFromSyncIterator`.
const SYNC_ITER: u32 = 0;

/// How a driver resumes the frame it drives.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StepInput {
    /// Continue with this value at the suspension point.
    Send(Value),
    /// Raise this exception instance at the suspension point.
    Throw(Value),
}

/// Creates the async generator wrapper, `JsReturnSignal` and the sync-iterator adapter, and
/// installs the `JsAwait`, `JsGetAsyncIterator` and `JsImportAsync` intrinsics. Runs after
/// `promise::install` from `ensure_installed`.
///
/// # Errors
/// Propagates type-creation and allocation failures.
pub(crate) fn install(vm: &mut VmThread) -> PyResult<()> {
    for (key, type_name, base, fields, methods) in [
        (
            &JS_ASYNC_GENERATOR_TYPE,
            "AsyncGenerator",
            BuiltinType::Object,
            AG_FIELDS,
            ASYNC_GENERATOR_METHODS,
        ),
        (&JS_RETURN_SIGNAL_TYPE, "JsReturnSignal", BuiltinType::BaseException, 1, &[][..]),
        (
            &JS_ASYNC_FROM_SYNC_TYPE,
            "AsyncFromSyncIterator",
            BuiltinType::Object,
            1,
            &[][..],
        ),
    ] {
        let base = vm.rt.ty(base);
        let mut layout = base.layout();
        layout.fields += fields;
        let create = if core::ptr::eq(key, &JS_RETURN_SIGNAL_TYPE) {
            typeops::new_static_type
        } else {
            super::native_expando::new_type
        };
        let ty = create(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: type_name,
                module: "js",
                doc: None,
                layout,
                flags: TypeFlags::NONE,
                methods,
            },
            &[base],
        )?;
        if core::ptr::eq(key, &JS_ASYNC_GENERATOR_TYPE) {
            // new_type appends the expando slot to our private fields.
            debug_assert_eq!(ty.layout().dict_field, AG_FIELDS);
        }
        vm.register_type(key, ty);
    }
    for (id, def) in [
        (Intrinsic::JsAwait, &JS_AWAIT),
        (Intrinsic::JsGetAsyncIterator, &JS_GET_ASYNC_ITERATOR),
        (Intrinsic::JsImportAsync, &JS_IMPORT_ASYNC),
    ] {
        let value = descr::new_native_function(&mut vm.rt, def, Value::NONE)?;
        vm.set_intrinsic(id, value);
    }
    let done = name(&mut vm.rt, "done")?;
    vm.set_state(&DONE_NAME, done);
    let value = name(&mut vm.rt, "value")?;
    vm.set_state(&VALUE_NAME, value);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Eager start and the driver.
// ---------------------------------------------------------------------------------------

/// What a call of a resumable JS function returns once `object` is bound: a coroutine runs
/// to its first suspension and gives its driver promise; an async generator gives its
/// wrapper; a sync generator is returned as is.
///
/// # Errors
/// Only allocation failures and uncatchable exceptions (`KeyboardInterrupt`, `SystemExit`)
/// escape: anything the body throws rejects the promise.
pub(crate) fn finish_js_resumable(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    match object.kind() {
        GenKind::Coroutine => start_async_function(vm, object),
        GenKind::AsyncGenerator => wrap_async_generator(vm, object),
        GenKind::Generator => Ok(object.value()),
    }
}

/// Starts the JS async function `object`: a pending promise drives it, and the body runs
/// synchronously up to its first `await`, `return` or `throw`.
fn start_async_function(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    let driver = promise::new_promise(vm)?;
    promise::set_driven(&vm.rt, driver, object.value());
    // Unlike a queued step, the starter already knows the driver and its frame.
    // Keep the frame observable through the promise while its body is running.
    let first = generator::send(vm, object, Value::NONE);
    finish_stepped(vm, driver, object, first, false)?;
    Ok(driver)
}

/// One resumption of what `driver` drives: the coroutine or Python await iterator of a driver
/// promise (its outcome settles the promise), or the raw generator of a `JsAsyncGenerator`.
/// A driver whose frame already finished ignores the resumption.
///
/// # Errors
/// Only uncatchable exceptions and failures of the promise machinery itself.
pub(crate) fn step(vm: &mut VmThread, driver: Value, input: StepInput) -> PyResult<()> {
    if is_js_instance(&vm.rt, driver, &JS_ASYNC_GENERATOR_TYPE) {
        let tail = async_generator_step(vm, driver, input)?;
        return serve_tail(vm, tail, false);
    }
    let driven = promise::driven(&vm.rt, driver);
    if driven.is_unbound() {
        return Ok(());
    }
    let result = match AnyGen::downcast(driven).filter(|g| g.kind() != GenKind::AsyncGenerator) {
        Some(object) => match resume_frame(vm, object, input, driver, false) {
            Stop::Outcome(result) => result,
            Stop::Awaiting(tail) => return serve_tail(vm, tail, false),
        },
        None => match input {
            StepInput::Send(value) => coro::send_iterator(vm, driven, value),
            StepInput::Throw(exception) => throw_into_iterator(vm, driven, exception),
        },
    };
    settle_step(vm, driver, result)
}

/// What a resumption of the frame (or await iterator) of the driver promise `driver` that
/// ended with `result` (not in an `await` or `for await` step) does: a return resolves the
/// promise, a raise rejects it, and another suspension subscribes the driver to what the frame
/// suspended on ([`on_yield`]).
///
/// # Errors
/// Only uncatchable exceptions and failures of the promise machinery itself.
fn settle_step(vm: &mut VmThread, driver: Value, result: PyResult<Sent>) -> PyResult<()> {
    match result {
        Ok(Sent::Returned(value)) => {
            promise::clear_driven(&vm.rt, driver);
            promise::resolve(vm, driver, value)
        }
        Ok(Sent::Yielded(yielded)) => on_yield(vm, driver, yielded),
        Err(raised) => {
            let reason = caught_reason(vm, raised)?;
            promise::clear_driven(&vm.rt, driver);
            promise::reject(vm, driver, reason)
        }
    }
}

/// A JS async generator whose queue just got a request it has to serve now: what is left
/// to do after a frame suspended in a `for await` step over it (`None`: nothing).
///
/// Serving the request resumes that generator's frame, which may suspend in its own `for
/// await` step over a third generator, and so on down a pipeline. Each driver has nothing
/// left to do once its frame suspends, so instead of resuming the next frame from inside its
/// own resumption (one more level of native stack per stage) it hands the generator back as
/// a tail call, and the entry point that started the resumption serves the tails in a loop
/// ([`serve_tail`]) before it returns.
type Tail = Option<Value>;

/// How a resumption of a JS frame by [`resume_frame`] ended.
enum Stop {
    /// It suspended in an `await` or `for await` step, which its driver now waits on, with
    /// the tail call that step left.
    Awaiting(Tail),
    /// It suspended otherwise, returned or raised.
    Outcome(PyResult<Sent>),
}

/// Resumes `object`, a native resumable, with `input`. Each time its frame suspends in a JS
/// `await` (`YIELD … JS_AWAIT`), `driver` awaits the operand ([`promise::await_value`]);
/// in a `for await` step (`YIELD … JS_AWAIT_NEXT`), it requests the next item
/// ([`request_next`]). A failure to do either is thrown back in at once.
fn resume_frame(
    vm: &mut VmThread,
    object: AnyGen,
    mut input: StepInput,
    driver: Value,
    direct_job: bool,
) -> Stop {
    loop {
        let result = match input {
            StepInput::Send(value) if direct_job => generator::send_from_direct_job(vm, object, value),
            StepInput::Send(value) => generator::send(vm, object, value),
            StepInput::Throw(exception) => generator::throw_args(vm, object, &[exception]),
        };
        match after_resumption(vm, object, result, driver) {
            Ok(stop) => return stop,
            Err(exception) => input = StepInput::Throw(exception),
        }
    }
}

/// What `driver` does once a resumption of `object` ended with `result`: in a JS `await`
/// (`YIELD … JS_AWAIT`) it awaits the operand ([`promise::await_value`]), in a `for await`
/// step (`YIELD … JS_AWAIT_NEXT`) it requests the next item ([`request_next`]); `Err` with
/// the exception to throw in when that failed. Any other outcome is returned as is.
fn after_resumption(
    vm: &mut VmThread,
    object: AnyGen,
    result: PyResult<Sent>,
    driver: Value,
) -> Result<Stop, Value> {
    if let Ok(Sent::Yielded(value)) = result
        && let Some(flag) = object.js_await_flag()
    {
        let awaited = abi::rooted(&mut vm.rt, 1, |rt, roots| {
            roots.set(0, value);
            let vm = vm_of(rt);
            use compiler::opflags::{
                YIELD_JS_AWAIT_CALL_ITEM, YIELD_JS_AWAIT_NEXT, YIELD_JS_AWAIT_NEXT_ITEM,
            };
            match flag {
                YIELD_JS_AWAIT_NEXT => request_next(vm, value, driver, false),
                YIELD_JS_AWAIT_NEXT_ITEM | YIELD_JS_AWAIT_CALL_ITEM => {
                    request_next(vm, value, driver, true)
                }
                _ => {
                    if object.kind() == GenKind::AsyncGenerator
                        && !super::is_primitive(value)
                        && let Some((kind, _, _)) = front(&vm.rt, driver)
                        && kind & PROJECT_ITEM != 0
                    {
                        // A real promise/thenable await takes the ordinary result path.
                        let ordinary = Value::int(kind & !PROJECT_ITEM).expect("small request kind");
                        instance::set_field(&vm.rt, driver, FRONT_KIND, ordinary);
                    }
                    promise::await_value(vm, value, driver, awaiting(object)).map(|()| None)
                }
            }
        });
        return match awaited {
            Ok(tail) => Ok(Stop::Awaiting(tail)),
            Err(_) => Err(vm.rt.take_exception()),
        };
    }
    Ok(Stop::Outcome(result))
}

/// The `next()` of a `for await` step of the frame `driver` drives, awaited by `driver`. A
/// JS async generator gets a request whose outcome goes straight to `driver` ([`DIRECT`]: no
/// promise, the same job), and serving it is the returned tail call. Any other async
/// iterator is stepped by [`async_next`] and the result awaited.
fn request_next(vm: &mut VmThread, iterator: Value, driver: Value, project: bool) -> PyResult<Tail> {
    if let Some(fields) = plain_generator_fields(&vm.rt, iterator)
        && super::iterators::async_generator_default_start(&vm.rt, iterator)
    {
        let mut kind = NEXT | DIRECT;
        if project && idle_raw_fields(fields).is_some() {
            kind |= PROJECT_ITEM;
        }
        push_request(&mut vm.rt, iterator, kind, Value::UNDEFINED, driver)?;
        return Ok(idle(&vm.rt, iterator).then_some(iterator));
    }
    let result = if is_js_instance(&vm.rt, iterator, &JS_ASYNC_GENERATOR_TYPE) {
        call_iterator_next(vm, iterator, None)?
    } else {
        async_next(vm, iterator, None)?
    };
    abi::rooted(&mut vm.rt, 1, |rt, roots| {
        roots.set(0, result);
        promise::await_value(vm_of(rt), result, driver, Value::UNDEFINED)
    })?;
    Ok(None)
}

/// What an await reaction of the driver of `object` carries as its coroutine
/// (`promise::ReactionKind::AwaitValue`): the object when a driver promise drives it (a
/// coroutine), undefined for the raw generator of an async generator wrapper.
#[inline(always)]
fn awaiting(object: AnyGen) -> Value {
    if object.kind() == GenKind::Coroutine { object.value() } else { Value::UNDEFINED }
}

/// The raw async generator of the JS async generator object `value` when it has no own
/// property table (so no `[[Prototype]]` override either).
#[inline]
pub(super) fn plain_raw_generator(rt: &Rt, value: Value) -> Option<AnyGen> {
    AnyGen::downcast(plain_generator_fields(rt, value)?.get(AG as usize))
}

/// [`plain_raw_generator`] of `value`, an object of the JS async generator type (which a
/// caller's type guard proved).
#[inline]
pub(super) fn plain_raw_generator_of(value: Value) -> Option<AnyGen> {
    let fields = Gc::<instance::Instance>::downcast(value)?.fields();
    if !fields.get(usize::from(AG_FIELDS)).is_unbound() {
        return None;
    }
    AnyGen::downcast(fields.get(AG as usize))
}

/// Only a pristine wrapper can bypass lookup of a potentially shadowed iterator method.
#[inline]
fn plain_generator_fields(rt: &Rt, value: Value) -> Option<objects::layout::Fields> {
    let wrapper = Gc::<instance::Instance>::downcast(value)?;
    if super::type_rt(rt, &JS_ASYNC_GENERATOR_TYPE)?.as_ptr() != wrapper.ty().as_ptr() {
        return None;
    }
    let fields = wrapper.fields();
    // This exact Instance has the expando field immediately after its private
    // fields. A materialized dictionary (even an empty one) keeps ordinary lookup.
    fields.get(usize::from(AG_FIELDS)).is_unbound().then_some(fields)
}

#[inline]
pub(crate) fn can_project_request(vm: &VmThread) -> bool {
    !vm.tracing_active() && vm.rt.th.pending_poll() == 0 && host::can_elide_await(vm)
}

/// Serves `tail` and every tail call that leaves, until none is left.
/// `from_job` is set only when the host has already finished running the JS job's frame.
fn serve_tail(vm: &mut VmThread, mut tail: Tail, from_job: bool) -> PyResult<()> {
    while let Some(this) = tail {
        tail = if idle(&vm.rt, this) { drain(vm, this, from_job)? } else { None };
    }
    Ok(())
}

/// Subscribes `driver` to what its frame suspended on.
///
/// - A promise (every JS `await`; a Python `await` of a pending promise with no loop):
///   an `Await` reaction, one job after it settles.
/// - An asyncio future (a JS-driven Python coroutine awaiting one): its done callback queues
///   the resumption.
/// - `None` (a bare `yield`, `asyncio.sleep(0)`): a macrotask resumption.
/// - Anything else is thrown back in, like asyncio's "Task got bad yield".
fn on_yield(vm: &mut VmThread, driver: Value, yielded: Value) -> PyResult<()> {
    if promise::is_promise(&vm.rt, yielded) {
        return promise::resume_after(vm, yielded, driver);
    }
    if yielded.is_none() {
        return host::enqueue_immediate_resume(vm, driver);
    }
    if blocking_future(vm, yielded)? {
        let key = name(&mut vm.rt, "_asyncio_future_blocking")?;
        attribute::setattr(&mut vm.rt, yielded, key, Value::FALSE)?;
        let wakeup = descr::new_native_function(&mut vm.rt, &FUTURE_WAKEUP, driver)?;
        call_named(&mut vm.rt, yielded, "add_done_callback", &[wakeup])?;
        return Ok(());
    }
    let shown = objects::repr::repr(&mut vm.rt, yielded)
        .ok()
        .and_then(Gc::<objects::string::Str>::downcast)
        .map_or_else(String::new, |text| text.to_string());
    let _ = vm.rt.raise(
        Exc::RuntimeError,
        format_args!("JavaScript async function got bad yield: {shown}"),
    );
    let exception = vm.rt.take_exception();
    step(vm, driver, StepInput::Throw(exception))
}

/// Whether `value`, yielded by a Python await iterator, is a future asking its driver to
/// wait (`_asyncio_future_blocking` true).
fn blocking_future(vm: &mut VmThread, value: Value) -> PyResult<bool> {
    let key = name(&mut vm.rt, "_asyncio_future_blocking")?;
    match attribute::getattr_opt(&mut vm.rt, value, key)? {
        Some(flag) if !flag.is_none() => number::truthy(&mut vm.rt, flag),
        _ => Ok(false),
    }
}

static FUTURE_WAKEUP: MethodDef =
    MethodDef::method("_js_future_wakeup", NativeFn::OneArg(future_wakeup));

/// The done callback of a future a driven frame waits on: queues the resumption.
fn future_wakeup(rt: &mut Rt, driver: Value, _future: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    host::enqueue_resume(vm, driver)?;
    host::checkpoint(vm)?;
    Ok(Value::NONE)
}

/// `iterator.throw(exception)` for an await iterator that is not a native resumable.
fn throw_into_iterator(vm: &mut VmThread, iterator: Value, exception: Value) -> PyResult<Sent> {
    let key = name(&mut vm.rt, "throw")?;
    let Some(method) = attribute::getattr_opt(&mut vm.rt, iterator, key)? else {
        return Err(vm.raise_propagating(exception));
    };
    match call::call(&mut vm.rt, method, &[exception], Value::NONE) {
        Ok(value) => Ok(Sent::Yielded(value)),
        Err(_) if vm.rt.pending_matches(Exc::StopIteration) => {
            let stop = vm.rt.take_exception();
            let key = name(&mut vm.rt, "value")?;
            Ok(Sent::Returned(attribute::getattr(&mut vm.rt, stop, key)?))
        }
        Err(raised) => Err(raised),
    }
}

/// The JS value a pending exception rejects with: the raw thrown value of a
/// `JsThrownValue`, else the exception itself. `KeyboardInterrupt` and `SystemExit` stay
/// pending and propagate instead.
fn caught_reason(vm: &mut VmThread, raised: Raised) -> PyResult<Value> {
    if vm.rt.pending_matches(Exc::KeyboardInterrupt) || vm.rt.pending_matches(Exc::SystemExit) {
        return Err(raised);
    }
    let exception = vm.rt.take_exception();
    unwrap_reason(&mut vm.rt, exception)
}

/// The raw thrown value of a `JsThrownValue`, else `exception` itself.
fn unwrap_reason(rt: &mut Rt, exception: Value) -> PyResult<Value> {
    if is_js_instance(rt, exception, &JS_THROWN_VALUE_TYPE) {
        return super::thrown_value(rt, exception);
    }
    Ok(exception)
}

/// Whether JS `catch` must let `exception` propagate: `GeneratorExit` (closing a suspended
/// frame), `KeyboardInterrupt`, `SystemExit` and `JsReturnSignal` (a JS generator's
/// `return(v)`).
pub(crate) fn is_uncatchable(rt: &Rt, exception: Value) -> bool {
    if !exception.is_heap() {
        return false;
    }
    let ty = rt.type_of(exception);
    [BuiltinType::GeneratorExit, BuiltinType::KeyboardInterrupt, BuiltinType::SystemExit]
        .into_iter()
        .any(|builtin| mro::is_subtype(ty, rt.ty(builtin)))
        || is_js_instance(rt, exception, &JS_RETURN_SIGNAL_TYPE)
}

// ---------------------------------------------------------------------------------------
// Conversion to promises.
// ---------------------------------------------------------------------------------------

/// Whether `value` is a Python awaitable `to_promise` adopts by driving or scheduling it: a
/// coroutine (or `types.coroutine` generator), an `async_generator_asend` step, an asyncio
/// future/task or any object whose type defines `__await__`. Never a `JsPromise`.
pub(crate) fn is_python_awaitable(vm: &VmThread, value: Value) -> bool {
    if !value.is_heap() || promise::is_promise(&vm.rt, value) {
        return false;
    }
    if let Some(object) = AnyGen::downcast(value) {
        return object.kind() == GenKind::Coroutine
            || object.kind() == GenKind::Generator
                && object.func().code().flags() & ITERABLE_COROUTINE != 0;
    }
    coro::asend_type(vm).is_some_and(|ty| vm.rt.type_of(value) == ty)
        || coro::is_native_awaitable(vm, value)
        || vm.rt.type_of(value).slot(Slot::Await).is_some()
}

/// `CO_ITERABLE_COROUTINE`: a generator decorated with `types.coroutine`.
const ITERABLE_COROUTINE: u32 = 0x100;

/// The promise of `value`, the one conversion behind `await`, `Promise.resolve` of Python
/// awaitables and `.then` on them.
///
/// 1. A promise: `Promise.resolve` (itself when `constructor === Promise`).
/// 2. A Python awaitable:
///    - an asyncio future (native or future-like): settled from its outcome;
///    - any other awaitable is adopted once: its promise is remembered while it lives
///      (`host::adopted`), so `c.then(a); c.then(b); await c` runs a coroutine `c` once;
///    - with an asyncio loop in play: scheduled as a real `Task` on it, then as a future;
///    - otherwise driven by the JS driver, run synchronously to its first suspension (like
///      Python's `await`).
/// 3. Anything else: `Promise.resolve` (thenables adopt through a job, values fulfil).
///
/// # Errors
/// A Python awaitable that cannot be awaited (a reused coroutine) raises synchronously.
pub(crate) fn to_promise(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    if !is_python_awaitable(vm, value) {
        // A bare await *iterator* (an `__anext__` or `__await__` result) that is a registered
        // native one (asyncio's `FutureIter`) is driven like an awaitable.
        if !promise::is_promise(&vm.rt, value) && coro::native_send(vm, value).is_some() {
            return drive_iterator(vm, value);
        }
        return promise::resolved(vm, value);
    }
    if coro::is_native_awaitable(vm, value) || is_future_like(vm, value)? {
        return future_promise(vm, value);
    }
    if let Some(adopted) = host::adopted(vm, value) {
        return Ok(adopted);
    }
    if let Some(event_loop) = host_asyncio::loop_for_python_awaitables(vm)? {
        let coroutine = AnyGen::downcast(value).is_some_and(|g| g.kind() == GenKind::Coroutine);
        let task = if coroutine {
            call_named(&mut vm.rt, event_loop, "create_task", &[value])?
        } else {
            let module = name(&mut vm.rt, "asyncio")?;
            let asyncio = crate::import::import_module(vm, module)?;
            let ensure = name(&mut vm.rt, "ensure_future")?;
            let ensure = attribute::getattr(&mut vm.rt, asyncio, ensure)?;
            let keyword = name(&mut vm.rt, "loop")?;
            let kwnames = tuple::from_slice(&mut vm.rt, &[keyword])?;
            call::call(&mut vm.rt, ensure, &[value, event_loop], kwnames)?
        };
        let adopted = future_promise(vm, task)?;
        host::remember_adoption(vm, value, adopted)?;
        return Ok(adopted);
    }
    let iterator = coro::await_iterator(vm, value)?;
    let driver = promise::new_promise(vm)?;
    promise::set_driven(&vm.rt, driver, iterator);
    host::remember_adoption(vm, value, driver)?;
    step(vm, driver, StepInput::Send(Value::NONE))?;
    Ok(driver)
}

/// A promise driving the await iterator `iterator`, run at once to its first suspension.
fn drive_iterator(vm: &mut VmThread, iterator: Value) -> PyResult<Value> {
    let driver = promise::new_promise(vm)?;
    promise::set_driven(&vm.rt, driver, iterator);
    step(vm, driver, StepInput::Send(Value::NONE))?;
    Ok(driver)
}

/// Whether `value` is a future-like object (asyncio's duck type: a non-`None`
/// `_asyncio_future_blocking`).
fn is_future_like(vm: &mut VmThread, value: Value) -> PyResult<bool> {
    let key = name(&mut vm.rt, "_asyncio_future_blocking")?;
    Ok(attribute::getattr_opt(&mut vm.rt, value, key)?.is_some_and(|flag| !flag.is_none()))
}

/// A promise settled from the asyncio future `future`: at once when it is done, else from its
/// done callback.
fn future_promise(vm: &mut VmThread, future: Value) -> PyResult<Value> {
    let target = promise::new_promise(vm)?;
    let done = call_named(&mut vm.rt, future, "done", &[])?;
    if number::truthy(&mut vm.rt, done)? {
        settle_from_future(vm, target, future)?;
    } else {
        let callback = descr::new_native_function(&mut vm.rt, &FUTURE_SETTLE, target)?;
        call_named(&mut vm.rt, future, "add_done_callback", &[callback])?;
    }
    Ok(target)
}

static FUTURE_SETTLE: MethodDef =
    MethodDef::method("_js_future_settle", NativeFn::OneArg(future_settle));

/// The done callback of [`future_promise`]: settles the promise, then runs the jobs.
fn future_settle(rt: &mut Rt, target: Value, future: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    settle_from_future(vm, target, future)?;
    host::checkpoint(vm)?;
    Ok(Value::NONE)
}

/// Settles `target` from the done future `future` (`result()`: its value, or its exception
/// or `CancelledError` as the reason).
fn settle_from_future(vm: &mut VmThread, target: Value, future: Value) -> PyResult<()> {
    match call_named(&mut vm.rt, future, "result", &[]) {
        Ok(value) => promise::resolve(vm, target, value),
        Err(raised) => {
            let reason = caught_reason(vm, raised)?;
            promise::reject(vm, target, reason)
        }
    }
}

/// `obj.<method>(*args)`.
fn call_named(rt: &mut Rt, obj: Value, method: &'static str, args: &[Value]) -> PyResult<Value> {
    let key = name(rt, method)?;
    let bound = attribute::getattr(rt, obj, key)?;
    call::call(rt, bound, args, Value::NONE)
}

// ---------------------------------------------------------------------------------------
// Intrinsics.
// ---------------------------------------------------------------------------------------

static JS_AWAIT: MethodDef = MethodDef::method("_js_await", NativeFn::OneArg(js_await));
static JS_GET_ASYNC_ITERATOR: MethodDef =
    MethodDef::method("_js_get_async_iterator", NativeFn::OneArg(js_get_async_iterator));
static JS_IMPORT_ASYNC: MethodDef = MethodDef::method(
    "_js_import_async",
    NativeFn::Positional { min: 1, max: 3, f: js_import_async },
);

/// `await x`: the promise the `await` loop delegates to, marked handled.
fn js_await(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let target = to_promise(vm, value)?;
    promise::mark_handled(&vm.rt, target);
    Ok(target)
}

/// `GetIterator(x, async)` of `for await (… of x)` and `yield*`: the iterator their steps
/// ([`async_next`]) drive. A JS async generator is its own; a Python async iterable gives its
/// validated `__aiter__()`; an object's `[Symbol.asyncIterator]()` result is used as is; any
/// other iterable is wrapped in a `JsAsyncFromSyncIterator` (`CreateAsyncFromSyncIterator`).
fn js_get_async_iterator(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    if is_js_instance(&vm.rt, value, &JS_ASYNC_GENERATOR_TYPE) {
        return Ok(value);
    }
    if value.is_none() || value.is_undefined() {
        return Err(type_error(&mut vm.rt, "value is not async iterable"));
    }
    if value.is_heap() && vm.rt.type_of(value).slot(Slot::AIter).is_some() {
        return coro::aiter(vm, value);
    }
    let key = super::symbols::iterator(&vm.rt, true);
    let method = get_prop(&mut vm.rt, value, key)?;
    if !method.is_undefined() && !method.is_none() {
        if !is_callable(&vm.rt, method) {
            return Err(type_error(&mut vm.rt, "Symbol.asyncIterator is not a function"));
        }
        let iterator = call_this(&mut vm.rt, method, value, &[])?;
        if !super::is_js_object(iterator) {
            return Err(type_error(
                &mut vm.rt,
                "Result of the Symbol.asyncIterator method is not an object",
            ));
        }
        return Ok(iterator);
    }
    let iterator = super::iterators::get_iter(&mut vm.rt, value)?;
    let ty = registered(&mut vm.rt, &JS_ASYNC_FROM_SYNC_TYPE)?;
    let adapter = instance::new(&mut vm.rt, ty)?;
    instance::set_field(&vm.rt, adapter, SYNC_ITER, iterator);
    Ok(adapter)
}

/// The original iterator wrapped by `for await` over a synchronous iterable.
pub(super) fn from_sync_iterator(rt: &Rt, value: Value) -> Option<Value> {
    is_js_instance(rt, value, &JS_ASYNC_FROM_SYNC_TYPE)
        .then(|| instance::field(rt, value, SYNC_ITER))
}

fn identity(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

// ---------------------------------------------------------------------------------------
// The async iteration steps of `for await` and `yield*` (`JsControl`).
// ---------------------------------------------------------------------------------------

/// `JsControl(AsyncNext, iterator[, received])`: `iterator.next()` (`next(received)` in a
/// `yield*`), the value the caller awaits. A JS async generator and the sync-iterator adapter
/// are stepped natively; a Python async iterator's `__anext__()` becomes a promise of
/// `{ value, done }` whose `StopAsyncIteration` is the end.
///
/// # Errors
/// A `next` that is not callable (`TypeError`) and what the step throws.
pub(super) fn async_next(
    vm: &mut VmThread,
    iterator: Value,
    received: Option<Value>,
) -> PyResult<Value> {
    if plain_generator_fields(&vm.rt, iterator).is_some() {
        return enqueue(&mut vm.rt, iterator, NEXT, received.unwrap_or(Value::UNDEFINED));
    }
    if is_js_instance(&vm.rt, iterator, &JS_ASYNC_GENERATOR_TYPE) {
        return call_iterator_next(vm, iterator, received);
    }
    if is_js_instance(&vm.rt, iterator, &JS_ASYNC_FROM_SYNC_TYPE) {
        return from_sync_next(vm, iterator, received);
    }
    if python_async_iterator(&vm.rt, iterator) {
        let step = call_named(&mut vm.rt, iterator, "__anext__", &[])?;
        let awaited = to_promise(vm, step)?;
        return then_native(vm, awaited, &PYTHON_ITEM, Some(&PYTHON_END), Value::NONE);
    }
    call_iterator_next(vm, iterator, received)
}

fn call_iterator_next(vm: &mut VmThread, iterator: Value, received: Option<Value>) -> PyResult<Value> {
    let key = name(&mut vm.rt, "next")?;
    let method = get_prop(&mut vm.rt, iterator, key)?;
    if !is_callable(&vm.rt, method) {
        return Err(type_error(&mut vm.rt, "iterator.next is not a function"));
    }
    call_this(&mut vm.rt, method, iterator, received.as_slice())
}

/// `JsControl(AsyncDone, result)`: `IteratorComplete` of an awaited `next()` result, which
/// must be an object.
///
/// # Errors
/// A result that is not an object (`TypeError`) and what reading `done` throws.
pub(super) fn async_done(rt: &mut Rt, result: Value) -> PyResult<Value> {
    check_result(rt, result)?;
    let key = interned(rt, &DONE_NAME, "done")?;
    // A plain object (every native `{ value, done }`) has no exotic `[[Get]]` to consult.
    let done = if Gc::<Dict>::downcast(result).is_some() {
        get_ordinary_prop(rt, result, key)?
    } else {
        get_prop(rt, result, key)?
    };
    Ok(Value::from_bool(js_truthy(done)))
}

/// The interned name `install` keeps under `key` (`text` itself, interned now, before then).
fn interned(rt: &mut Rt, key: &'static StateKey, text: &'static str) -> PyResult<Value> {
    match state_rt(rt, key) {
        known if known.is_unbound() => name(rt, text),
        known => Ok(known),
    }
}

/// `JsControl(AsyncAbrupt, iterator, exception)`: what a `yield*` does with the exception
/// its `yield` received. A return signal (`return(v)` on the outer generator) calls the inner
/// iterator's `return(v)`, anything else its `throw(e)`; the caller awaits the result. With no
/// such method a return signal propagates as is, and a throw closes the inner iterator and
/// raises a `TypeError`. Uncatchable host exceptions propagate, and a Python async iterator
/// gets no forwarding.
///
/// # Errors
/// As above, plus what the forwarded call throws.
pub(super) fn async_abrupt(vm: &mut VmThread, iterator: Value, exception: Value) -> PyResult<Value> {
    let returning = is_async_return(&vm.rt, exception);
    if !returning && is_uncatchable(&vm.rt, exception) {
        return Err(vm.raise_propagating(exception));
    }
    let value = if returning {
        signal_value(&vm.rt, exception)
    } else {
        unwrap_reason(&mut vm.rt, exception)?
    };
    if plain_generator_fields(&vm.rt, iterator).is_some() {
        let kind = if returning { RETURN } else { THROW };
        return enqueue(&mut vm.rt, iterator, kind, value);
    }
    if is_js_instance(&vm.rt, iterator, &JS_ASYNC_FROM_SYNC_TYPE) {
        return if returning {
            from_sync_return(vm, iterator, value)
        } else {
            from_sync_throw(vm, iterator, value)
        };
    }
    if python_async_iterator(&vm.rt, iterator) {
        return Err(vm.raise_propagating(exception));
    }
    let key = name(&mut vm.rt, if returning { "return" } else { "throw" })?;
    let method = get_prop(&mut vm.rt, iterator, key)?;
    if method.is_undefined() || method.is_none() {
        if returning {
            return Err(vm.raise_propagating(exception));
        }
        super::iterators::close_sync(vm, iterator, false)?;
        return Err(type_error(&mut vm.rt, "The iterator does not provide a 'throw' method"));
    }
    if !is_callable(&vm.rt, method) {
        let shown = if returning { "iterator.return" } else { "iterator.throw" };
        return Err(type_error(&mut vm.rt, format_args!("{shown} is not a function")));
    }
    call_this(&mut vm.rt, method, iterator, &[value])
}

/// Advances a synchronous `yield*` delegate using JavaScript `next`, not Python `send`.
pub(super) fn yield_next(vm: &mut VmThread, iterator: Value, received: Value) -> PyResult<Value> {
    if let Some((target, next)) = super::iterators::record_parts(&vm.rt, iterator) {
        return call_this(&mut vm.rt, next, target, &[received]);
    }
    let (value, done) = sync_next(vm, iterator, Some(received))?;
    super::iterator_result(&mut vm.rt, value, done)
}

/// Forwards a synchronous delegating generator's `throw` or `return`.
pub(super) fn yield_abrupt(vm: &mut VmThread, iterator: Value, exception: Value) -> PyResult<Value> {
    let returning = is_async_return(&vm.rt, exception);
    if !returning && is_uncatchable(&vm.rt, exception) {
        return Err(vm.raise_propagating(exception));
    }
    let (method, value) = if returning {
        ("return", signal_value(&vm.rt, exception))
    } else {
        ("throw", unwrap_reason(&mut vm.rt, exception)?)
    };
    if let Some((value, done)) = sync_call(vm, iterator, method, value)? {
        return super::iterator_result(&mut vm.rt, value, done);
    }
    if returning {
        return Err(vm.raise_propagating(exception));
    }
    super::iterators::close_sync(vm, iterator, false)?;
    Err(type_error(&mut vm.rt, "The iterator does not provide a 'throw' method"))
}

/// Whether `exception` is a `JsReturnSignal` (an async generator's `return(v)`).
pub(super) fn is_async_return(rt: &Rt, exception: Value) -> bool {
    is_js_instance(rt, exception, &JS_RETURN_SIGNAL_TYPE)
}

/// Raises the `JsReturnSignal` carrying `value`: the async generator unwinds through its
/// `finally` blocks and completes with `value` (`JsControl(AsyncReturn, value)`).
pub(super) fn raise_return(rt: &mut Rt, value: Value) -> Raised {
    match return_signal(rt, value) {
        Ok(signal) => rt.raise_value(signal),
        Err(raised) => raised,
    }
}

/// Requires an iterator result to be an object (`TypeError` otherwise).
fn check_result(rt: &mut Rt, result: Value) -> PyResult<()> {
    if super::is_js_object(result) {
        return Ok(());
    }
    let shown = super::ops_helpers::to_text(rt, result).unwrap_or_default();
    Err(type_error(rt, format_args!("Iterator result {shown} is not an object")))
}

/// `(value, done)` of a sync iterator result object.
fn result_parts(rt: &mut Rt, result: Value) -> PyResult<(Value, bool)> {
    check_result(rt, result)?;
    let key = interned(rt, &DONE_NAME, "done")?;
    let done = js_truthy(get_prop(rt, result, key)?);
    let key = interned(rt, &VALUE_NAME, "value")?;
    Ok((get_prop(rt, result, key)?, done))
}

/// Whether `value` is a Python async iterator (a native `__anext__`, never a JS object).
fn python_async_iterator(rt: &Rt, value: Value) -> bool {
    value.is_heap()
        && Gc::<Dict>::downcast(value).is_none()
        && !is_js_instance(rt, value, &JS_ASYNC_GENERATOR_TYPE)
        && rt
            .type_of(value)
            .slot(Slot::ANext)
            .is_some_and(|method| !method.is_none())
}

/// `awaited.then(on_fulfilled, on_rejected)` through the original `Promise.prototype.then`,
/// the handlers being native functions bound to `bound`; a missing `on_rejected` passes a
/// rejection through.
pub(super) fn then_native(
    vm: &mut VmThread,
    awaited: Value,
    on_fulfilled: &'static MethodDef,
    on_rejected: Option<&'static MethodDef>,
    bound: Value,
) -> PyResult<Value> {
    let on_fulfilled = descr::new_native_function(&mut vm.rt, on_fulfilled, bound)?;
    let on_rejected = match on_rejected {
        Some(def) => descr::new_native_function(&mut vm.rt, def, bound)?,
        None => Value::UNDEFINED,
    };
    let then = vm.state(&super::resource::NATIVE_THEN_KEY);
    call::call(&mut vm.rt, then, &[awaited, on_fulfilled, on_rejected], Value::NONE)
}

/// A promise rejected with the pending exception's JS reason.
fn rejected_with(vm: &mut VmThread, raised: Raised) -> PyResult<Value> {
    let reason = caught_reason(vm, raised)?;
    let target = promise::new_promise(vm)?;
    promise::reject(vm, target, reason)?;
    Ok(target)
}

static PYTHON_ITEM: MethodDef = MethodDef::method("item", NativeFn::OneArg(python_item));
static PYTHON_END: MethodDef = MethodDef::method("end", NativeFn::OneArg(python_end));

/// A Python async iterator's item as `{ value, done: false }`.
fn python_item(rt: &mut Rt, _: Value, item: Value) -> PyResult<Value> {
    super::iterator_result(rt, item, false)
}

/// A Python async iterator's `StopAsyncIteration` as `{ value: undefined, done: true }`; any
/// other reason propagates.
fn python_end(rt: &mut Rt, _: Value, reason: Value) -> PyResult<Value> {
    let end = rt.ty(BuiltinType::StopAsyncIteration);
    if reason.is_heap() && mro::is_subtype(rt.type_of(reason), end) {
        return super::iterator_result(rt, Value::UNDEFINED, true);
    }
    let exception = super::wrap_thrown_value(rt, reason)?;
    Err(rt.raise_value(exception))
}

// ---------------------------------------------------------------------------------------
// `%AsyncFromSyncIteratorPrototype%`.
// ---------------------------------------------------------------------------------------

/// `next(received?)` of the adapter over a sync iterator.
fn from_sync_next(vm: &mut VmThread, adapter: Value, received: Option<Value>) -> PyResult<Value> {
    let iterator = instance::field(&vm.rt, adapter, SYNC_ITER);
    match sync_next(vm, iterator, received) {
        Ok((value, done)) => continuation(vm, iterator, value, done, true),
        Err(raised) => rejected_with(vm, raised),
    }
}

/// `return(value)` of the adapter: the sync iterator's `return(value)`, else
/// `{ value, done: true }`.
fn from_sync_return(vm: &mut VmThread, adapter: Value, value: Value) -> PyResult<Value> {
    let iterator = instance::field(&vm.rt, adapter, SYNC_ITER);
    match sync_call(vm, iterator, "return", value) {
        Ok(Some((value, done))) => continuation(vm, iterator, value, done, false),
        Ok(None) => {
            let result = super::iterator_result(&mut vm.rt, value, true)?;
            promise::resolved(vm, result)
        }
        Err(raised) => rejected_with(vm, raised),
    }
}

/// `throw(value)` of the adapter: the sync iterator's `throw(value)`; without one the sync
/// iterator is closed and the promise rejects with a `TypeError`.
fn from_sync_throw(vm: &mut VmThread, adapter: Value, value: Value) -> PyResult<Value> {
    let iterator = instance::field(&vm.rt, adapter, SYNC_ITER);
    match sync_call(vm, iterator, "throw", value) {
        Ok(Some((value, done))) => continuation(vm, iterator, value, done, true),
        Ok(None) => {
            let raised = match super::iterators::close_sync(vm, iterator, false) {
                Ok(()) => type_error(&mut vm.rt, "The iterator does not provide a 'throw' method"),
                Err(raised) => raised,
            };
            rejected_with(vm, raised)
        }
        Err(raised) => rejected_with(vm, raised),
    }
}

/// One step of an adapter's sync iterator (from `iterators::get_iter`): `(value, done)`. A
/// sync generator is sent `received` (`undefined` without one; nothing when fresh), an
/// iterator record's `next` gets it as its argument, a native Python iterator ignores it.
fn sync_next(vm: &mut VmThread, iterator: Value, received: Option<Value>) -> PyResult<(Value, bool)> {
    if let Some(object) = AnyGen::downcast(iterator).filter(|g| g.kind() == GenKind::Generator) {
        let sent = if object.state() == GenState::Created {
            Value::NONE
        } else {
            received.unwrap_or(Value::UNDEFINED)
        };
        return Ok(match generator::send(vm, object, sent)? {
            Sent::Yielded(item) => (item, false),
            Sent::Returned(value) if value.is_none() && object.state() == GenState::Finished => {
                (Value::UNDEFINED, true)
            }
            Sent::Returned(value) => (value, true),
        });
    }
    if let Some((target, next)) = super::iterators::record_parts(&vm.rt, iterator) {
        let step = if is_callable(&vm.rt, next) {
            call_this(&mut vm.rt, next, target, received.as_slice())
                .and_then(|result| result_parts(&mut vm.rt, result))
        } else {
            Err(type_error(&mut vm.rt, "iterator.next is not a function"))
        };
        if !matches!(step, Ok((_, false))) {
            super::iterators::finish_record(&vm.rt, iterator);
        }
        return step;
    }
    Ok(match container::next(&mut vm.rt, iterator)? {
        Some(item) => (item, false),
        None => (Value::UNDEFINED, true),
    })
}

/// `method(value)` (`"return"` or `"throw"`) of an adapter's sync iterator as `(value,
/// done)`; `None` when it has no such method (a native Python iterator never has one).
fn sync_call(
    vm: &mut VmThread,
    iterator: Value,
    method: &'static str,
    value: Value,
) -> PyResult<Option<(Value, bool)>> {
    let target = if AnyGen::downcast(iterator).is_some_and(|g| g.kind() == GenKind::Generator) {
        iterator
    } else if let Some((target, _)) = super::iterators::record_parts(&vm.rt, iterator) {
        target
    } else {
        return Ok(None);
    };
    let key = name(&mut vm.rt, method)?;
    let function = get_prop(&mut vm.rt, target, key)?;
    if function.is_undefined() || function.is_none() {
        return Ok(None);
    }
    if !is_callable(&vm.rt, function) {
        return Err(type_error(&mut vm.rt, format_args!("iterator.{method} is not a function")));
    }
    let result = call_this(&mut vm.rt, function, target, &[value])?;
    let (value, done) = result_parts(&mut vm.rt, result)?;
    if done && super::iterators::record_parts(&vm.rt, iterator).is_some() {
        super::iterators::finish_record(&vm.rt, iterator);
    }
    Ok(Some((value, done)))
}

/// `AsyncFromSyncIteratorContinuation`: a promise of `{ value: await value, done }`, settled
/// one job after `value`'s promise. When `close_on_rejection` and not `done`, a rejection of
/// `value` closes the sync iterator before it propagates.
fn continuation(
    vm: &mut VmThread,
    iterator: Value,
    value: Value,
    done: bool,
    close_on_rejection: bool,
) -> PyResult<Value> {
    let closes = close_on_rejection && !done;
    let wrapper = match to_promise(vm, value) {
        Ok(wrapper) => wrapper,
        Err(raised) => {
            let reason = caught_reason(vm, raised)?;
            if closes {
                super::iterators::close_sync(vm, iterator, true)?;
            }
            let target = promise::new_promise(vm)?;
            promise::reject(vm, target, reason)?;
            return Ok(target);
        }
    };
    let on_fulfilled = if done { &UNWRAP_DONE } else { &UNWRAP };
    let on_rejected = closes.then_some(&CLOSE_ON_REJECTION);
    then_native(vm, wrapper, on_fulfilled, on_rejected, iterator)
}

static UNWRAP: MethodDef = MethodDef::method("unwrap", NativeFn::OneArg(unwrap));
static UNWRAP_DONE: MethodDef = MethodDef::method("unwrap", NativeFn::OneArg(unwrap_done));
static CLOSE_ON_REJECTION: MethodDef =
    MethodDef::method("closeIterator", NativeFn::OneArg(close_on_rejection));

/// `{ value, done: false }` of an awaited item.
fn unwrap(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    super::iterator_result(rt, value, false)
}

/// `{ value, done: true }` of an awaited completion value.
fn unwrap_done(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    super::iterator_result(rt, value, true)
}

/// A rejected item: closes the sync iterator (bound), then rethrows `reason`.
fn close_on_rejection(rt: &mut Rt, iterator: Value, reason: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    super::iterators::close_sync(vm, iterator, true)?;
    let exception = super::wrap_thrown_value(&mut vm.rt, reason)?;
    Err(vm.rt.raise_value(exception))
}

/// `JsImport(specifier, from, true)`: a static import in a module with a top-level await. The
/// module is loaded at once (a load error throws here) without waiting for its top-level
/// await; the importer awaits the promise this returns, fulfilled with the module (already,
/// unless that evaluation is pending) once the evaluation is.
///
/// # Errors
/// What loading the module raises, and allocation failures.
pub(super) fn import_awaitable(vm: &mut VmThread, request: [Value; 3]) -> PyResult<Value> {
    let [specifier, from, with_type] = request;
    let args = [specifier, from, Value::UNDEFINED, with_type];
    let (module, evaluation) = host::load_deferring_evaluation(vm, |vm| {
        super::import_specifier(&mut vm.rt, &args)
    })?;
    let target = promise::new_promise(vm)?;
    match evaluation {
        Some(evaluation) => promise::settle_import(vm, evaluation, target, module, false)?,
        None => promise::fulfill(vm, target, module)?,
    }
    Ok(target)
}

/// `import(specifier)`: a promise of the module, resolved once the module's top-level await
/// (if any) fulfilled, which the load does not wait for; a load error or a failed top-level
/// await rejects it (never a synchronous throw).
fn js_import_async(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let target = promise::new_promise(vm)?;
    let loaded = crate::scratch::rooted(vm, 2, |vm, roots| {
        // Unlike a static import's native arguments, these can be fresh strings from
        // an option getter or toString. Keep both alive while the resolver borrows them.
        let with_type = import_options_type(vm, arg(args, 2))?;
        roots.set(0, with_type);
        let specifier = super::js_to_string(&mut vm.rt, args[0])?;
        roots.set(1, specifier);
        let request = [specifier, arg(args, 1), Value::UNDEFINED, with_type];
        host::load_deferring_evaluation(vm, |vm| super::import_specifier(&mut vm.rt, &request))
    });
    match loaded {
        Ok((module, Some(evaluation))) => {
            promise::settle_import(vm, evaluation, target, module, true)?;
        }
        Ok((module, None)) => promise::resolve(vm, target, module)?,
        Err(raised) => {
            let reason = caught_reason(vm, raised)?;
            promise::reject(vm, target, reason)?;
        }
    }
    Ok(target)
}

/// The `type` import attribute of `import(specifier, options)`'s options: `options.with.type`
/// (or the older `options.assert.type`), `undefined` without one. A non-object options or
/// `with` value is a `TypeError`, as the specification has it.
fn import_options_type(vm: &mut VmThread, options: Value) -> PyResult<Value> {
    if options.is_undefined() {
        return Ok(Value::UNDEFINED);
    }
    if !super::is_js_object(options) {
        return Err(super::type_error(&mut vm.rt, "The second argument to import() must be an object"));
    }
    for key in ["with", "assert"] {
        let key = super::new_str(&mut vm.rt, key)?;
        let attributes = super::ops_helpers::get_prop(&mut vm.rt, options, key)?;
        if attributes.is_undefined() {
            continue;
        }
        if !super::is_js_object(attributes) {
            return Err(super::type_error(&mut vm.rt, "The 'with' option to import() must be an object"));
        }
        let type_key = super::new_str(&mut vm.rt, "type")?;
        let kind = super::ops_helpers::get_prop(&mut vm.rt, attributes, type_key)?;
        if kind.is_undefined() {
            return Ok(Value::UNDEFINED);
        }
        if !kind.is_str() {
            return Err(super::type_error(&mut vm.rt, "Import attribute values must be strings"));
        }
        return Ok(kind);
    }
    Ok(Value::UNDEFINED)
}

// ---------------------------------------------------------------------------------------
// Async generators.
// ---------------------------------------------------------------------------------------

/// Wraps the fresh raw async generator `object` of a JS `async function*` call, which
/// inherits from its function's `prototype`.
fn wrap_async_generator(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    let ty = registered(&mut vm.rt, &JS_ASYNC_GENERATOR_TYPE)?;
    let wrapper = instance::new(&mut vm.rt, ty)?;
    instance::set_field(&vm.rt, wrapper, AG, object.value());
    set_state(&vm.rt, wrapper, START);
    abi::rooted(&mut vm.rt, 1, |rt, roots| {
        roots.set(0, wrapper);
        super::iterators::adopt_async_generator_prototype(rt, object, wrapper)?;
        Ok(roots[0])
    })
}

/// Whether `value` is a JS async generator object (the wrapper type is never subclassed).
pub fn is_async_generator(rt: &Rt, value: Value) -> bool {
    value.is_obj() && super::type_rt(rt, &JS_ASYNC_GENERATOR_TYPE).is_some_and(|ty| rt.type_of(value).as_ptr() == ty.as_ptr())
}

/// The field of a JS async generator object holding its raw async generator.
pub const RAW_GENERATOR_FIELD: u32 = AG;

/// The raw async generator a JS async generator object wraps.
pub fn raw_async_generator(rt: &Rt, value: Value) -> Option<AnyGen> {
    if !is_async_generator(rt, value) {
        return None;
    }
    AnyGen::downcast(instance::field(rt, value, AG))
}

/// The typed entry of an argumentless JS request (`g.next()`, `g.return()`, `g.throw()`):
/// the receiver only, the request's value `undefined`. Serving the queue resumes the
/// generator's body, which runs JavaScript.
macro_rules! request_sig {
    ($sig:ident, $entry:ident, $kind:expr) => {
        static $sig: NativeSig = NativeSig {
            entry: $entry as *const (),
            thread: true,
            args: &[SigArg::Value],
            ret: SigRet::Value,
            effects: SigEffects::CALLBACKS.union(SigEffects::THROWS),
        };
        extern "C" fn $entry(th: *mut abi::Thread, this: Value) -> Value {
            // SAFETY: compiled code passes the running thread, with its state published.
            let rt = unsafe { Rt::from_thread(th) };
            enqueue(rt, this, $kind, Value::UNDEFINED).unwrap_or(Value::ERR)
        }
    };
}
request_sig!(NEXT_SIG, ag_next_typed, NEXT);
request_sig!(RETURN_SIG, ag_return_typed, RETURN);
request_sig!(THROW_SIG, ag_throw_typed, THROW);

/// Receiver-taking JS prototype methods; the instance descriptors below also serve Python.
pub(super) static GENERATOR_PROTO_METHODS: &[MethodDef] = &[
    MethodDef::method("next", NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: |rt, _, args| ag_next(rt, args[0], &args[1..]) })
        .with_js_receiver().with_sig(&NEXT_SIG),
    MethodDef::method("return", NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: |rt, _, args| ag_return(rt, args[0], &args[1..]) })
        .with_js_receiver().with_sig(&RETURN_SIG),
    MethodDef::method("throw", NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: |rt, _, args| ag_throw(rt, args[0], &args[1..]) })
        .with_js_receiver().with_sig(&THROW_SIG),
];

static ASYNC_GENERATOR_METHODS: &[MethodDef] = &[
    MethodDef::method("next", NativeFn::Positional { min: 0, max: 1, f: ag_next }).with_sig(&NEXT_SIG),
    MethodDef::method("return", NativeFn::Positional { min: 0, max: 1, f: ag_return })
        .with_sig(&RETURN_SIG),
    MethodDef::method("throw", NativeFn::Positional { min: 0, max: 1, f: ag_throw }).with_sig(&THROW_SIG),
    MethodDef::method("__aiter__", NativeFn::NoArgs(identity)),
    MethodDef::method("__anext__", NativeFn::NoArgs(ag_anext)),
    MethodDef::method("asend", NativeFn::OneArg(ag_asend)),
    MethodDef::method("athrow", NativeFn::Positional { min: 1, max: 3, f: ag_athrow }),
    MethodDef::method("aclose", NativeFn::NoArgs(ag_aclose)),
];

/// Whether `def` is the wrapper's `next` method, whose calls from JS code may be served in
/// the caller's driver ([`method_next_call`]).
pub(super) fn is_next_def(def: &MethodDef) -> bool {
    core::ptr::eq(def, &ASYNC_GENERATOR_METHODS[0])
}

fn ag_next(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    enqueue(rt, this, NEXT, arg(args, 0))
}
fn ag_return(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    enqueue(rt, this, RETURN, arg(args, 0))
}
fn ag_throw(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    enqueue(rt, this, THROW, arg(args, 0))
}
fn ag_anext(rt: &mut Rt, this: Value) -> PyResult<Value> {
    enqueue(rt, this, NEXT | PY_VIEW, Value::NONE)
}
fn ag_asend(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    enqueue(rt, this, NEXT | PY_VIEW, value)
}
fn ag_athrow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let exception = coro::normalize_throw(vm, args)?;
    enqueue(&mut vm.rt, this, THROW | PY_VIEW, exception)
}
fn ag_aclose(rt: &mut Rt, this: Value) -> PyResult<Value> {
    enqueue(rt, this, RETURN | PY_VIEW, Value::UNDEFINED)
}

/// Queues a request and returns its promise; serves the queue unless a request is already
/// in progress.
fn enqueue(rt: &mut Rt, this: Value, kind: i64, value: Value) -> PyResult<Value> {
    if !is_js_instance(rt, this, &JS_ASYNC_GENERATOR_TYPE) {
        return Err(type_error(rt, "receiver is not an async generator"));
    }
    let vm = vm_of(rt);
    let target = promise::new_promise(vm)?;
    push_request(&mut vm.rt, this, kind, value, target)?;
    if idle(&vm.rt, this) {
        if vm.rt.native_stack_budget() < RESUME_STACK_RESERVE {
            let serve = descr::new_native_function(&mut vm.rt, &DEFERRED_DRAIN, this)?;
            host::queue_microtask(vm, serve)?;
        } else {
            let tail = drain(vm, this, false)?;
            serve_tail(vm, tail, false)?;
        }
    }
    Ok(target)
}

/// The native stack an async generator's request needs left to resume the generator at once.
/// `next()` runs the body synchronously (`AsyncGeneratorResumeNext`), so a chain of async
/// generators each calling `next()` on the previous stage nests one interpreter entry per
/// stage (a `for await` step does not: [`Tail`]). Below this reserve the request is served
/// from the next job instead, on a fresh stack: the same order of results, one job later.
const RESUME_STACK_RESERVE: usize = 512 * 1024;

static DEFERRED_DRAIN: MethodDef =
    MethodDef::method("_js_async_generator_serve", NativeFn::NoArgs(deferred_drain));

/// The job of a request `enqueue` deferred: serves the queue unless a request is already in
/// progress (a later request may have started serving meanwhile).
fn deferred_drain(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    serve_tail(vm, Some(this), false)?;
    Ok(Value::UNDEFINED)
}

/// Whether no request of the wrapper is being served: running, suspended in an `await`, or
/// awaiting the operand of a `return(v)`.
fn idle(rt: &Rt, this: Value) -> bool {
    !matches!(state(rt, this), EXEC | AWAIT_RETURN | AWAIT_YIELD_RETURN)
}

/// The wrapper's state.
fn state(rt: &Rt, this: Value) -> i64 {
    match instance::field(rt, this, STATE) {
        v if v.is_int() => v.as_int(),
        _ => DONE,
    }
}

/// Sets the wrapper's state.
fn set_state(rt: &Rt, this: Value, value: i64) {
    instance::set_field(rt, this, STATE, Value::int(value).expect("small state"));
}

/// Replaces the inline request. These field stores cannot run user code or collect.
fn set_front(rt: &Rt, this: Value, kind: Value, value: Value, target: Value) {
    let fields = rt.fields(this).expect("async generator wrapper");
    write_front(rt, fields, kind, value, target);
}

// Reuse the checked field base across queue and state updates. Fields::set
// barriers only new heap edges (never the request kind or the cleared slots).
#[inline]
fn write_front(rt: &Rt, fields: objects::layout::Fields, kind: Value, value: Value, target: Value) {
    fields.set(rt, FRONT_VALUE as usize, value);
    fields.set(rt, FRONT_PROMISE as usize, target);
    fields.set(rt, FRONT_KIND as usize, kind);
}

/// Appends a request to the queue: inline when it is empty, else behind the others.
fn push_request(rt: &mut Rt, this: Value, kind: i64, value: Value, target: Value) -> PyResult<()> {
    let kind = Value::int(kind).expect("small request kind");
    if instance::field(rt, this, FRONT_KIND).is_unbound() {
        set_front(rt, this, kind, value, target);
        return Ok(());
    }
    let back = match Gc::<List>::exact(instance::field(rt, this, BACK)) {
        Some(back) => back,
        None => {
            let back = list::with_capacity(rt, 3)?;
            instance::set_field(rt, this, BACK, back.value(rt));
            instance::set_field(rt, this, BACK_HEAD, Value::int(0).expect("zero"));
            back
        }
    };
    list::extend_from_slice(rt, back, &[kind, value, target])
}

/// The oldest request: `(kind, value, promise)`.
fn front(rt: &Rt, this: Value) -> Option<(i64, Value, Value)> {
    let kind = instance::field(rt, this, FRONT_KIND);
    if !kind.is_int() {
        return None;
    }
    Some((
        kind.as_int(),
        instance::field(rt, this, FRONT_VALUE),
        instance::field(rt, this, FRONT_PROMISE),
    ))
}

/// Requests consumed from the head of [`BACK`] before it is compacted.
const BACK_COMPACT: usize = 3 * 32;

/// Removes the oldest request: the next one behind it moves inline.
fn pop_front(rt: &mut Rt, this: Value) -> PyResult<()> {
    let Some(back) = Gc::<List>::exact(instance::field(rt, this, BACK)) else {
        set_front(rt, this, Value::UNBOUND, Value::UNBOUND, Value::UNBOUND);
        return Ok(());
    };
    let head = usize::try_from(instance::field(rt, this, BACK_HEAD).as_int()).unwrap_or(0);
    let item = |index| list::item_at(back, head + index).unwrap_or(Value::UNBOUND);
    set_front(rt, this, item(0), item(1), item(2));
    let head = head + 3;
    if head >= list::len(back) {
        instance::set_field(rt, this, BACK, Value::UNBOUND);
        instance::set_field(rt, this, BACK_HEAD, Value::UNBOUND);
        return Ok(());
    }
    let head = if head >= BACK_COMPACT && head * 2 >= list::len(back) {
        list::replace_range_from_slice(rt, back, 0, head, &[])?;
        0
    } else {
        head
    };
    let head = i64::try_from(head).expect("list index");
    instance::set_field(rt, this, BACK_HEAD, Value::int(head).expect("list index"));
    Ok(())
}

/// Serves requests until one must wait (the frame suspends in an `await`, or a `return(v)`
/// awaits its operand) or the queue is empty; returns the tail call the frame's suspension
/// left.
fn drain(vm: &mut VmThread, this: Value, from_job: bool) -> PyResult<Tail> {
    while let Some((kind, value, target)) = front(&vm.rt, this) {
        let mut current = state(&vm.rt, this);
        if current == START && kind & OP_MASK != NEXT {
            set_state(&vm.rt, this, DONE);
            current = DONE;
        }
        if current == DONE {
            match kind & OP_MASK {
                NEXT => {
                    pop_front(&mut vm.rt, this)?;
                    settle_done(vm, target, kind, Value::UNDEFINED)?;
                }
                THROW => {
                    pop_front(&mut vm.rt, this)?;
                    reject_request(vm, target, kind, value)?;
                }
                _ => {
                    let awaited = match to_promise(vm, value) {
                        Ok(awaited) => awaited,
                        Err(raised) => {
                            let reason = caught_reason(vm, raised)?;
                            pop_front(&mut vm.rt, this)?;
                            reject_request(vm, target, kind, reason)?;
                            continue;
                        }
                    };
                    set_state(&vm.rt, this, AWAIT_RETURN);
                    instance::set_field(&vm.rt, this, AWAITING, awaited);
                    promise::resume_after(vm, awaited, this)?;
                    return Ok(None);
                }
            }
            continue;
        }
        if current != START && current != YIELDED {
            return Ok(None);
        }
        if current == YIELDED && kind & OP_MASK == RETURN {
            // The operand is awaited at the `yield`; a failed await throws there instead.
            match to_promise(vm, value) {
                Ok(awaited) => {
                    set_state(&vm.rt, this, AWAIT_YIELD_RETURN);
                    instance::set_field(&vm.rt, this, AWAITING, awaited);
                    promise::resume_after(vm, awaited, this)?;
                    return Ok(None);
                }
                Err(raised) => {
                    let reason = caught_reason(vm, raised)?;
                    let exception = super::wrap_thrown_value(&mut vm.rt, reason)?;
                    set_state(&vm.rt, this, EXEC);
                    match resume(vm, this, StepInput::Throw(exception), false)? {
                        Served::Completed => continue,
                        Served::Waiting(tail) => return Ok(tail),
                    }
                }
            }
        }
        let input = match kind & OP_MASK {
            NEXT if current == START => StepInput::Send(Value::NONE),
            NEXT => StepInput::Send(value),
            THROW => StepInput::Throw(super::wrap_thrown_value(&mut vm.rt, value)?),
            _ => StepInput::Throw(return_signal(&mut vm.rt, value)?),
        };
        set_state(&vm.rt, this, EXEC);
        if let Served::Waiting(tail) = resume(vm, this, input, from_job && kind & DIRECT != 0)? {
            return Ok(tail);
        }
    }
    Ok(None)
}

/// A resumption by a promise job: the frame's `await` settled, or the operand of a
/// `return(v)` on a completed generator did. Returns the tail call left.
fn async_generator_step(vm: &mut VmThread, this: Value, input: StepInput) -> PyResult<Tail> {
    match state(&vm.rt, this) {
        EXEC => match resume(vm, this, input, false)? {
            Served::Completed => drain(vm, this, false),
            Served::Waiting(tail) => Ok(tail),
        },
        AWAIT_RETURN => {
            let awaited = instance::field(&vm.rt, this, AWAITING);
            if promise::state(&vm.rt, awaited) == PromiseState::Pending {
                promise::resume_after(vm, awaited, this)?;
                return Ok(None);
            }
            instance::set_field(&vm.rt, this, AWAITING, Value::UNBOUND);
            set_state(&vm.rt, this, DONE);
            if let Some((kind, _, target)) = front(&vm.rt, this) {
                pop_front(&mut vm.rt, this)?;
                let outcome = promise::result(&vm.rt, awaited);
                if promise::state(&vm.rt, awaited) == PromiseState::Fulfilled {
                    settle_done(vm, target, kind, outcome)?;
                } else {
                    reject_request(vm, target, kind, outcome)?;
                }
            }
            drain(vm, this, false)
        }
        AWAIT_YIELD_RETURN => {
            let awaited = instance::field(&vm.rt, this, AWAITING);
            let settled = promise::result(&vm.rt, awaited);
            let outcome = match promise::state(&vm.rt, awaited) {
                PromiseState::Pending => {
                    promise::resume_after(vm, awaited, this)?;
                    return Ok(None);
                }
                PromiseState::Fulfilled => return_signal(&mut vm.rt, settled)?,
                PromiseState::Rejected => super::wrap_thrown_value(&mut vm.rt, settled)?,
            };
            instance::set_field(&vm.rt, this, AWAITING, Value::UNBOUND);
            set_state(&vm.rt, this, EXEC);
            match resume(vm, this, StepInput::Throw(outcome), false)? {
                Served::Completed => drain(vm, this, false),
                Served::Waiting(tail) => Ok(tail),
            }
        }
        _ => Ok(None),
    }
}

/// How [`resume`] left the oldest request.
enum Served {
    /// Answered: the queue can go on.
    Completed,
    /// Still being served: the frame suspended in an `await` or `for await` step, with the
    /// tail call that left.
    Waiting(Tail),
}

/// Resumes the raw generator for the oldest request.
fn resume(vm: &mut VmThread, this: Value, input: StepInput, direct_job: bool) -> PyResult<Served> {
    let object = AnyGen::downcast(instance::field(&vm.rt, this, AG)).expect("raw async generator");
    let result = match resume_frame(vm, object, input, this, direct_job) {
        Stop::Outcome(result) => result,
        Stop::Awaiting(tail) => return Ok(Served::Waiting(tail)),
    };
    settle_resumed(vm, this, object, result)
}

/// Answers the oldest request of `this` from a resumption of its raw generator `object` that
/// ended with `result` (not in an `await` or `for await` step).
fn settle_resumed(
    vm: &mut VmThread,
    this: Value,
    object: AnyGen,
    result: PyResult<Sent>,
) -> PyResult<Served> {
    let Some((kind, _, target)) = front(&vm.rt, this) else {
        return Ok(Served::Completed);
    };
    match result {
        Ok(Sent::Yielded(yielded)) if object.delegate().is_some() => {
            on_yield(vm, this, yielded)?;
            Ok(Served::Waiting(None))
        }
        Ok(Sent::Yielded(item)) => {
            pop_front(&mut vm.rt, this)?;
            set_state(&vm.rt, this, YIELDED);
            let kind = if kind & PROJECT_ITEM != 0 && front(&vm.rt, this).is_some() {
                kind & !PROJECT_ITEM
            } else {
                kind
            };
            settle_item(vm, target, kind, item)?;
            Ok(Served::Completed)
        }
        Ok(Sent::Returned(value)) => {
            pop_front(&mut vm.rt, this)?;
            set_state(&vm.rt, this, DONE);
            settle_done(vm, target, kind, value)?;
            Ok(Served::Completed)
        }
        Err(raised) => {
            let reason = caught_reason(vm, raised)?;
            pop_front(&mut vm.rt, this)?;
            set_state(&vm.rt, this, DONE);
            if is_js_instance(&vm.rt, reason, &JS_RETURN_SIGNAL_TYPE) {
                let value = signal_value(&vm.rt, reason);
                settle_done(vm, target, kind, value)?;
            } else {
                reject_request(vm, target, kind, reason)?;
            }
            Ok(Served::Completed)
        }
    }
}

/// Settles a request answered by a yielded item.
fn settle_item(vm: &mut VmThread, target: Value, kind: i64, item: Value) -> PyResult<()> {
    if kind & PROJECT_ITEM != 0 && super::is_primitive(item) && can_project_request(vm) {
        let u = Value::UNDEFINED;
        return host::enqueue(vm, Job { kind: JobKind::AsyncIteratorItem, v: [target, u, u, item] });
    }
    if kind & PY_VIEW == 0 {
        let result = super::iterator_result(&mut vm.rt, item, false)?;
        return fulfill_request(vm, target, kind, result);
    }
    if kind & OP_MASK == RETURN {
        let _ = vm.rt.raise(Exc::RuntimeError, "async generator ignored GeneratorExit");
        let exception = vm.rt.take_exception();
        return promise::reject(vm, target, exception);
    }
    promise::fulfill(vm, target, item)
}

/// Settles a request answered by completion with `value`.
fn settle_done(vm: &mut VmThread, target: Value, kind: i64, value: Value) -> PyResult<()> {
    if kind & PY_VIEW == 0 {
        let result = super::iterator_result(&mut vm.rt, value, true)?;
        return fulfill_request(vm, target, kind, result);
    }
    if kind & OP_MASK == RETURN {
        return promise::fulfill(vm, target, Value::NONE);
    }
    let _ = vm.rt.raise(Exc::StopAsyncIteration, objects::ErrArg::Empty);
    let exception = vm.rt.take_exception();
    promise::reject(vm, target, exception)
}

/// Fulfills the request `target` of `kind` with `value`: its promise, or the job that sends
/// `value` into a [`DIRECT`] request's driver.
fn fulfill_request(vm: &mut VmThread, target: Value, kind: i64, value: Value) -> PyResult<()> {
    if kind & DIRECT != 0 {
        return promise::deliver_await(vm, target, Value::UNDEFINED, true, value);
    }
    promise::fulfill(vm, target, value)
}

/// Rejects the request `target` of `kind` with `reason`: its promise, or the job that throws
/// `reason` into a [`DIRECT`] request's driver.
fn reject_request(vm: &mut VmThread, target: Value, kind: i64, reason: Value) -> PyResult<()> {
    if kind & DIRECT != 0 {
        return promise::deliver_await(vm, target, Value::UNDEFINED, false, reason);
    }
    promise::reject(vm, target, reason)
}

/// A new `JsReturnSignal` carrying `value`.
pub(super) fn return_signal(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let ty: Gc<Type> = registered(rt, &JS_RETURN_SIGNAL_TYPE)?;
    let class = ty.value(rt);
    let signal = call::call(rt, class, &[], Value::NONE)?;
    instance::set_field(rt, signal, SIGNAL_VALUE, value);
    Ok(signal)
}

/// The value a `JsReturnSignal` carries.
pub(super) fn signal_value(rt: &Rt, signal: Value) -> Value {
    match instance::field(rt, signal, SIGNAL_VALUE) {
        v if v.is_unbound() => Value::UNDEFINED,
        v => v,
    }
}

// ---------------------------------------------------------------------------------------
// Resumptions in the running driver (ADR 0196).
// ---------------------------------------------------------------------------------------

/// `wrapper.next(value?)` at a `CALL_METHOD_NATIVE` hit of an `AUX_ASYNC_NEXT` plan: a `next`
/// request on a JS async generator served in this driver ([`next_in_driver`]), the receiver
/// in `R[B]`; `None`, with nothing done, for any other receiver or state.
///
/// # Safety
/// `st` is the generic variant of a `CALL_METHOD_NATIVE` handler, its X word fetched, with a
/// receiver (not `NoSelf`) in `R[B]` followed by `o.c()` arguments. `projected` is the
/// verified internal `YIELD JS_AWAIT_CALL_ITEM` start in a scheduler-owned frame, if any.
pub(crate) unsafe fn method_next_call<O: Operands>(
    st: &mut St,
    o: O,
    projected: Option<*const Ins>,
) -> Option<Ctl> {
    if o.c() > 1 {
        return None;
    }
    // SAFETY: caller contract.
    let (receiver, value) = unsafe {
        let value = if o.c() == 1 {
            st.r(o.b() + 1)
        } else {
            Value::UNDEFINED
        };
        (st.r(o.b()), value)
    };
    if let Some(target) = projected
        && o.c() == 0
        // SAFETY: caller contract; `target` is the verified internal YIELD.
        && unsafe { enter_projected_next_call(st, o.a(), receiver, target) }
    {
        return Some(Ctl::Next);
    }
    // SAFETY: caller contract; the window roots both values.
    unsafe { next_in_driver(st, o, receiver, value, o.b()) }
}

/// Fused call-site protocol: `CALL_METHOD` / `JMP ordinary_await_read` / internal
/// `YIELD JS_AWAIT_CALL_ITEM`. Only the builtin `next` cache hit can enter the latter,
/// replacing the private Promise operand with the receiver. The YIELD requests `next()`
/// for its own driver at the same synchronous point, before any intervening JS runs.
///
/// # Safety
/// `st` is a generic `CALL_METHOD_NATIVE` state with X fetched and a verified `dst`;
/// `target` is the compiler's verified internal YIELD start in this same frame.
#[inline]
unsafe fn enter_projected_next_call(
    st: &mut St,
    dst: usize,
    receiver: Value,
    target: *const Ins,
) -> bool {
    // SAFETY: `st.th` is the running thread; only a shared inspection is performed.
    let vm = unsafe { VmThread::from_thread_ref(st.th) };
    // SAFETY: the generic handler's recording state may be inspected.
    if unsafe { crate::record::recording(st) }
        || plain_generator_fields(&vm.rt, receiver).and_then(idle_raw_fields).is_none()
        || !can_project_request(vm)
    {
        return false;
    }
    // SAFETY: `dst` is the verified destination, and `target` starts the internal YIELD.
    unsafe { st.w(dst, receiver) };
    st.pc = target;
    true
}

/// Serves the JS request `next(value)` on the async generator wrapper `this` in the running
/// driver, as `enqueue` and `drain` do with no request pending: the request's promise is made
/// and queued, and the raw generator's frame is pushed above the running frame
/// ([`generator::resume_for_js_call`]); leaving that frame completes the request
/// ([`finish_next_in_driver`]) and the call gives the promise.
///
/// `None`, with nothing done but perhaps an allocated promise, unless the generator is idle
/// (not started, or suspended at a `yield`, with no request pending), no recording or
/// `sys.settrace`/`sys.monitoring` is active (they see the native call) and the frame fits:
/// the native call serves the request then.
///
/// # Safety
/// `st` is a generic-variant call handler, its X word fetched; `window` is the call's verified
/// window, whose values root `this` and `value`.
pub(crate) unsafe fn next_in_driver<O: Operands>(
    st: &mut St,
    o: O,
    this: Value,
    value: Value,
    window: usize,
) -> Option<Ctl> {
    // SAFETY: caller contract: `st.th` is the running thread.
    if window < FRAME_HEADER_SLOTS || unsafe { crate::record::recording(st) } {
        return None;
    }
    {
        // SAFETY: as above; the shared borrow ends with this block.
        let vm = unsafe { VmThread::from_thread_ref(st.th) };
        if vm.tracing_active() || idle_generator(&vm.rt, this).is_none() {
            return None;
        }
    }
    // SAFETY: as above.
    unsafe { crate::slow::publish(st, o) };
    // SAFETY: as above; this borrow ends before the push.
    let vm = unsafe { VmThread::from_thread(st.th) };
    let Ok(target) = promise::new_promise(vm) else {
        return Some(Ctl::Raise);
    };
    // The allocation may have collected and run finalizers.
    let (object, current) = idle_generator(&vm.rt, this)?;
    // With no request pending the request goes inline: nothing allocates.
    if push_request(&mut vm.rt, this, NEXT, value, target).is_err() {
        return Some(Ctl::Raise);
    }
    let sent = if current == START { Value::NONE } else { value };
    set_state(&vm.rt, this, EXEC);
    // SAFETY: caller contract; the object is `Created` (sending `None`) or `Suspended`.
    if unsafe { generator::resume_for_js_call(st, o, object, sent, this, window) } {
        return Some(Ctl::Next);
    }
    // SAFETY: as above; the refused push changed nothing.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // The only request: its removal clears the inline fields and allocates nothing.
    let _ = pop_front(&mut vm.rt, this);
    set_state(&vm.rt, this, current);
    None
}

/// The raw generator of the wrapper `this` and the wrapper's state, when `this` is a JS async
/// generator with no request pending that has not started or is suspended at a `yield`.
fn idle_generator(rt: &Rt, this: Value) -> Option<(AnyGen, i64)> {
    is_js_instance(rt, this, &JS_ASYNC_GENERATOR_TYPE)
        .then(|| idle_raw_generator(rt, this))
        .flatten()
}

fn idle_raw_generator(rt: &Rt, this: Value) -> Option<(AnyGen, i64)> {
    idle_raw_fields(rt.fields(this)?)
}

fn idle_raw_fields(fields: objects::layout::Fields) -> Option<(AnyGen, i64)> {
    if fields.len() < AG_FIELDS as usize || !fields.get(FRONT_KIND as usize).is_unbound() {
        return None;
    }
    let current = fields.get(STATE as usize);
    if !current.is_int() { return None; }
    let current = current.as_int();
    let object = AnyGen::downcast(fields.get(AG as usize))?;
    let idle = match current {
        START => object.state() == GenState::Created,
        YIELDED => object.state() == GenState::Suspended,
        _ => false,
    };
    idle.then_some((object, current))
}

/// Completes the in-driver `next` request of `this` whose raw async generator `object` left
/// its frame as `end` (the exception pending for [`StepEnd::Raised`]), as `resume`, `drain`
/// and [`serve_tail`] finish a native resumption; returns the request's promise, the call's
/// result.
///
/// # Errors
/// Uncatchable exceptions and failures of the promise machinery, which the call raises.
pub(crate) fn finish_next_in_driver(
    vm: &mut VmThread,
    this: Value,
    object: AnyGen,
    end: StepEnd,
) -> PyResult<Value> {
    let target = front(&vm.rt, this).map_or(Value::UNDEFINED, |(_, _, target)| target);
    let result = sent_of(vm, end);
    finish_resumed(vm, this, object, result, false)?;
    Ok(target)
}

/// Whether a trace may end an inline async call that returns `value` by itself: resolving
/// the fresh promise with it runs nothing of the guest's (a primitive, or an exact promise
/// adopted without a `then` lookup).
pub fn returns_quietly(vm: &VmThread, value: Value) -> bool {
    super::is_primitive(value) || promise::adopts_quietly(vm, value)
}

/// Whether a trace may suspend an inline async call on `value` by itself: awaiting it only
/// stores a reaction or enqueues a job (a primitive, or an exact promise).
pub fn awaits_quietly(rt: &Rt, value: Value) -> bool {
    super::is_primitive(value) || promise::is_exact(rt, value)
}

/// The exact `Promise` type of the realm, once made.
pub fn exact_promise_type(rt: &Rt) -> Option<Gc<Type>> {
    promise::exact_type(rt)
}

/// [`finish_eager_returned`] for a trace; `None` before any effect unless
/// [`returns_quietly`].
pub fn traced_eager_returned(vm: &mut VmThread, value: Value) -> Option<PyResult<Value>> {
    returns_quietly(vm, value).then(|| finish_eager_returned(vm, value))
}

/// [`finish_eager_suspended`] for a trace that suspended `object` on `value`
/// ([`awaits_quietly`], which the trace guarded).
pub fn traced_eager_suspended(vm: &mut VmThread, object: AnyGen, value: Value) -> PyResult<Value> {
    finish_eager_suspended(vm, object, value)
}

/// The driver promise of an in-driver async call whose body returned `value` without
/// suspending: fresh (thenable adoption is observable) and resolved with it.
pub(crate) fn finish_eager_returned(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    abi::rooted(vm, 2, |vm, roots| {
        roots.set(0, value);
        let driver = promise::new_promise(vm)?;
        roots.set(1, driver);
        promise::resolve(vm, driver, roots[0])?;
        Ok(driver)
    })
}

/// The driver promise of an in-driver async call whose coroutine `object` suspended on
/// `value`: fresh, driving `object`, and subscribed to what it awaits (as [`step`] does
/// after a resumption).
pub(crate) fn finish_eager_suspended(vm: &mut VmThread, object: AnyGen, value: Value) -> PyResult<Value> {
    abi::rooted(vm, 3, |vm, roots| {
        roots.set(0, value);
        // Suspended and off the stack: only this slot holds the object until it is driven.
        roots.set(2, object.value());
        let driver = promise::new_promise(vm)?;
        roots.set(1, driver);
        subscribe_eager(vm, driver, object, roots[0])?;
        Ok(driver)
    })
}

/// The promise an in-driver async call gives once its coroutine suspends, made before the
/// suspension ([`drive_eager`], [`finish_eager_driven`]).
pub(crate) fn eager_driver(vm: &mut VmThread) -> PyResult<Value> {
    promise::new_promise(vm)
}

/// Makes the fresh promise `driver` drive the coroutine `object`, suspended at a plain
/// `await` of `value`, and await it, when that takes no allocation or safepoint
/// (`promise::drive_awaiting`); false, with nothing done, otherwise.
#[inline]
pub(crate) fn drive_eager(vm: &VmThread, driver: Value, object: AnyGen, value: Value) -> bool {
    promise::drive_awaiting(vm, driver, object.value(), awaiting(object), value)
}

/// [`finish_eager_suspended`] with the promise `driver` made beforehand.
pub(crate) fn finish_eager_driven(vm: &mut VmThread, driver: Value, object: AnyGen, value: Value) -> PyResult<()> {
    abi::rooted(vm, 3, |vm, roots| {
        roots.set(0, value);
        roots.set(1, driver);
        roots.set(2, object.value());
        subscribe_eager(vm, driver, object, value)
    })
}

/// Makes `driver` drive `object` and subscribes it to `value`, which `object` suspended
/// on; the caller roots all three.
fn subscribe_eager(vm: &mut VmThread, driver: Value, object: AnyGen, value: Value) -> PyResult<()> {
    promise::set_driven(&vm.rt, driver, object.value());
    // A plain `await` of an exact promise only subscribes the driver: what
    // `after_resumption` comes to for a coroutine, with no outcome or tail to serve.
    if promise::is_exact(&vm.rt, value)
        && object.js_await_flag() == Some(compiler::opflags::YIELD_JS_AWAIT)
    {
        if promise::await_exact(vm, value, driver, awaiting(object)).is_err() {
            let exception = vm.rt.take_exception();
            step(vm, driver, StepInput::Throw(exception))?;
        }
        return Ok(());
    }
    finish_stepped(vm, driver, object, Ok(Sent::Yielded(value)), false)
}

/// Complete an in-driver eager async-function entry. The call needs its own
/// promise even when returning another promise (thenable adoption is observable).
pub(crate) fn finish_eager_in_driver(vm: &mut VmThread, object: AnyGen, end: StepEnd) -> PyResult<Value> {
    let rejection = if matches!(end, StepEnd::Raised) {
        Some(caught_reason(vm, vm.rt.raised())?)
    } else {
        None
    };
    abi::rooted(vm, 2, |vm, roots| {
        if let Some(reason) = rejection { roots.set(0, reason); }
        let driver = promise::new_promise(vm)?;
        roots.set(1, driver);
        match end {
            StepEnd::Returned(value) => promise::resolve(vm, driver, value)?,
            StepEnd::Raised => promise::reject(vm, driver, roots[0])?,
            StepEnd::Yielded(value) => {
                promise::set_driven(&vm.rt, driver, object.value());
                finish_stepped(vm, driver, object, Ok(Sent::Yielded(value)), false)?;
            }
        }
        Ok(driver)
    })
}

/// `end` as the outcome of a resumption from Rust.
fn sent_of(vm: &VmThread, end: StepEnd) -> PyResult<Sent> {
    match end {
        StepEnd::Yielded(value) => Ok(Sent::Yielded(value)),
        StepEnd::Returned(value) => Ok(Sent::Returned(value)),
        StepEnd::Raised => Err(vm.rt.raised()),
    }
}

/// What remains of a resumption of the raw generator `object` for the oldest request of
/// `this` that ended with `result`, as the `EXEC` arm of `async_generator_step` and
/// [`step`]'s [`serve_tail`] do it: an `await` or `for await` step subscribes `this` (a failed
/// subscription is thrown in there, natively), anything else answers the request, and a
/// completed request lets the queue go on.
fn finish_resumed(
    vm: &mut VmThread,
    this: Value,
    object: AnyGen,
    result: PyResult<Sent>,
    from_job: bool,
) -> PyResult<()> {
    let served = match after_resumption(vm, object, result, this) {
        Ok(Stop::Awaiting(tail)) => Served::Waiting(tail),
        Ok(Stop::Outcome(result)) => settle_resumed(vm, this, object, result)?,
        Err(exception) => resume(vm, this, StepInput::Throw(exception), false)?,
    };
    let tail = match served {
        Served::Completed => drain(vm, this, from_job)?,
        Served::Waiting(tail) => tail,
    };
    serve_tail(vm, tail, from_job)
}

/// What remains of a resumption of the coroutine `object` of the driver promise `driver` that
/// ended with `result`, as [`step`] does it.
fn finish_stepped(
    vm: &mut VmThread,
    driver: Value,
    object: AnyGen,
    result: PyResult<Sent>,
    from_job: bool,
) -> PyResult<()> {
    if let Ok(Sent::Returned(value)) = result {
        // A return awaits nothing: the promise's settlement, as `settle_step` does it.
        promise::clear_driven(&vm.rt, driver);
        return promise::resolve(vm, driver, value);
    }
    match after_resumption(vm, object, result, driver) {
        Ok(Stop::Awaiting(tail)) => serve_tail(vm, tail, from_job),
        Ok(Stop::Outcome(result)) => settle_step(vm, driver, result),
        Err(exception) => step(vm, driver, StepInput::Throw(exception)),
    }
}

/// A microtask that only resumes a JS-driven frame with a value, and that frame: what the
/// persistent job driver runs ([`run_job_driver`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct JobResumption {
    /// The driver promise or async generator wrapper the microtask steps.
    pub(crate) driver: Value,
    /// The suspended object whose frame runs: the driver promise's coroutine, or the
    /// wrapper's raw async generator serving a request.
    pub(crate) object: AnyGen,
    /// The value sent in.
    pub(crate) sent: Value,
    /// Resume at the loop body rather than at the compiler-emitted jump to slow unpack.
    pub(crate) skip_unpack: bool,
}

/// A settled promise's reaction job and the context to run it in, not queued yet.
pub(crate) type SettledJob = (Job, Value);

/// What became of a job whose coroutine returned ([`job_returned`]) or suspended
/// ([`job_suspended`]).
pub(crate) enum JobReturned {
    /// Nothing was done: [`job_left`] settles the driver promise.
    Unsettled,
    /// The driver promise is settled; [`job_left`] goes on with the microtasks that follow.
    Settled,
    /// The driver promise is settled and the next microtask, a resumption, is popped with
    /// its context installed.
    Next(JobResumption),
}

/// The straight end of a job whose coroutine, driven by the promise `driver`, returned
/// `value` in the persistent job driver with `room` value-stack slots above its frame's
/// base and no tracing function active: no allocation, safepoint or user code
/// (`host::job_returned`).
#[inline]
pub(crate) fn job_returned(vm: &VmThread, driver: Value, value: Value, room: usize) -> JobReturned {
    host::job_returned(vm, driver, value, room)
}

/// Subscribes `driver` to the plain `await` of `value` its coroutine `object` is suspending
/// at, when that takes no allocation, safepoint or user code (`promise::await_inline`: a
/// pending exact promise with its inline reaction free); false, with nothing done,
/// otherwise.
#[inline]
pub(crate) fn job_awaits(vm: &VmThread, driver: Value, object: AnyGen, value: Value) -> bool {
    promise::await_inline(vm, value, driver, awaiting(object))
}

/// What follows a job whose coroutine suspended with its await subscribed ([`job_awaits`]),
/// given `room` as [`job_returned`]: never `Unsettled`.
#[inline]
pub(crate) fn job_suspended(vm: &VmThread, room: usize) -> JobReturned {
    host::job_suspended(vm, room)
}

/// Whether the running checkpoint goes on with the microtask that follows a job
/// (`host::job_drains`).
#[inline(always)]
pub(crate) fn job_drains(vm: &VmThread) -> bool {
    host::job_drains(vm)
}

/// [`job_returned`] without the microtask that follows, the driver promise's reaction
/// handed back unqueued (`host::job_fulfilled`).
#[inline(always)]
pub(crate) fn job_fulfilled(vm: &VmThread, driver: Value, value: Value) -> Option<Option<SettledJob>> {
    host::job_fulfilled(vm, driver, value)
}

/// Queues the reaction [`job_fulfilled`] handed back (`host::job_queued`).
#[inline(always)]
pub(crate) fn job_queued(vm: &VmThread, settled: SettledJob) {
    host::job_queued(vm, settled);
}

/// The resumption that follows a job a trace ended in place, `settled` queued behind what
/// waits, with its context installed when `claim` accepts it (`host::claimed_resumption`).
#[inline(always)]
pub(crate) fn claimed_resumption(
    vm: &VmThread,
    settled: Option<SettledJob>,
    room: usize,
    claim: impl FnOnce(&JobResumption) -> bool,
) -> Option<JobResumption> {
    host::claimed_resumption(vm, settled, room, claim)
}

/// The resumption the microtask `job` makes when the persistent job driver can run it: an
/// `Await` or fulfilled `AwaitValue` reaction, or a `Resume` job, whose driver's frame is
/// suspended (a driver promise's coroutine, or the raw generator of an async generator
/// serving a request). Any other job runs through `promise::run_job` and [`step`].
#[inline(always)]
pub(crate) fn job_resumption(rt: &Rt, job: &Job) -> Option<JobResumption> {
    // An await whose subscriber stored its coroutine: only the state is left to check (a
    // coroutine closed or resumed since is not suspended for this job).
    if job.kind == JobKind::Reaction(ReactionKind::AwaitValue, PromiseState::Fulfilled) && !job.v[1].is_undefined() {
        // SAFETY: only the subscribers of `promise::ReactionKind::AwaitValue` fill the slot,
        // with a coroutine the queue or the awaited promise kept alive since.
        let object = unsafe { AnyGen::coroutine(job.v[1]) };
        return (object.state() == GenState::Suspended)
            .then_some(JobResumption { driver: job.v[0], object, sent: job.v[3], skip_unpack: false });
    }
    looked_up_resumption(rt, job)
}

/// [`job_resumption`] for a job that names only its driver, whose frame is looked up.
#[inline(never)]
fn looked_up_resumption(rt: &Rt, job: &Job) -> Option<JobResumption> {
    let (driver, sent) = match job.kind {
        JobKind::Reaction(ReactionKind::Await, _) | JobKind::Resume => (job.v[0], Value::NONE),
        JobKind::Reaction(ReactionKind::AwaitValue, PromiseState::Fulfilled)
        | JobKind::AsyncIteratorItem => {
            (job.v[0], job.v[3])
        }
        _ => return None,
    };
    let object = suspended_driver(rt, driver)?;
    let skip_unpack = job.kind == JobKind::AsyncIteratorItem;
    (!skip_unpack || object.can_project_async_item())
        .then_some(JobResumption { driver, object, sent, skip_unpack })
}

/// A scheduler driver's suspended frame, if one can be resumed without calling user code.
#[inline]
fn suspended_driver(rt: &Rt, driver: Value) -> Option<AnyGen> {
    if !driver.is_obj() {
        return None;
    }
    // The usual drivers are of the two exact types, told apart by pointer: no MRO walk
    // decides that a plain promise is not a wrapper.
    let ty = rt.type_of(driver);
    let exact_promise = promise::is_exact(rt, driver);
    let wrapper = !exact_promise
        && (super::type_rt(rt, &JS_ASYNC_GENERATOR_TYPE).is_some_and(|known| known == ty)
            || is_js_instance(rt, driver, &JS_ASYNC_GENERATOR_TYPE));
    let object = if wrapper {
        let fields = rt.fields(driver)?;
        if fields.len() < AG_FIELDS as usize || fields.get(STATE as usize) != Value::int(EXEC).expect("small state") {
            return None;
        }
        AnyGen::downcast(fields.get(AG as usize))?
    } else if exact_promise || promise::is_promise(rt, driver) {
        AnyGen::downcast(promise::driven(rt, driver))
            .filter(|object| object.kind() != GenKind::AsyncGenerator)?
    } else {
        return None;
    };
    (object.state() == GenState::Suspended).then_some(object)
}

/// The next suspended JS frame in the await chain of the current job. The reaction
/// (or fused iterator request) owns the driver, which still owns the frame at its
/// actual `yield_pc`; stack capture needs neither copied locals nor an eager backtrace.
pub(super) fn stack_awaiter(rt: &Rt, target: Value) -> Option<(Value, AnyGen)> {
    let driver = if is_js_instance(rt, target, &JS_ASYNC_GENERATOR_TYPE) {
        let (kind, _, request) = front(rt, target)?;
        if kind & DIRECT != 0 { request } else { promise::stack_awaiter(rt, request)? }
    } else {
        promise::stack_awaiter(rt, target)?
    };
    let object = suspended_driver(rt, driver)?;
    object.func().code().has_flags(compiler::CodeFlags::JS).then_some((driver, object))
}

/// Runs the microtask `first` in a persistent job driver ([`generator::run_job_driver`]),
/// which goes on with every directly following microtask it can run; through [`step`] when
/// the frame does not fit.
///
/// # Errors
/// What [`step`] raises for a job: uncatchable exceptions and failures of the promise
/// machinery (the host reports a job's error as uncaught).
pub(crate) fn run_job_driver(vm: &mut VmThread, first: JobResumption) -> PyResult<()> {
    match generator::run_job_driver(vm, first) {
        Some(outcome) => outcome,
        None if first.skip_unpack => resume_boxed_item(vm, first.driver, first.sent),
        None => step(vm, first.driver, StepInput::Send(first.sent)),
    }
}

pub(super) fn resume_boxed_item(vm: &mut VmThread, driver: Value, item: Value) -> PyResult<()> {
    // No direct job frame was available (e.g. tracing or stack pressure). Keep the
    // same job and resume through the bytecode's ordinary iterator-result path.
    abi::rooted(&mut vm.rt, 1, |rt, roots| {
        roots.set(0, driver);
        let result = super::iterator_result(rt, item, false)?;
        step(vm_of(rt), roots[0], StepInput::Send(result))
    })
}

/// The host is idle, and the raw async generator's wrapper (when this is a persistent
/// job rather than a known direct tail) is serving a request with no exposed promise.
#[inline]
pub(crate) fn can_elide_primitive_yield(vm: &VmThread, job_driver: Option<Value>) -> bool {
    if let Some(driver) = job_driver {
        let kind = instance::field(&vm.rt, driver, FRONT_KIND);
        if !kind.is_int() || kind.as_int() & DIRECT == 0 {
            return false;
        }
    }
    !vm.tracing_active() && host::can_elide_await(vm)
}

/// Whether a `YIELD` with `flag` can end in a direct handoff ([`handoff_yield`]): a plain
/// `await`, the usual job leave, never does.
#[inline(always)]
pub(crate) const fn hands_off(flag: u32) -> bool {
    use compiler::opflags::{
        YIELD_JS_AWAIT_CALL_ITEM, YIELD_JS_AWAIT_NEXT, YIELD_JS_AWAIT_NEXT_ITEM, YIELD_VALUE,
    };
    matches!(flag, YIELD_JS_AWAIT_NEXT | YIELD_JS_AWAIT_NEXT_ITEM | YIELD_JS_AWAIT_CALL_ITEM | YIELD_VALUE)
}

/// Serves either side of a direct iterator request in the vacated job frame. A request
/// starts its producer synchronously; a projected value resumes its consumer only when
/// its delivery would be the next job. All guards precede the inline queue changes; no
/// allocation, callback or collection is allowed before the frame is installed.
pub(crate) fn handoff_yield(
    vm: &VmThread,
    driver: Value,
    object: AnyGen,
    flag: u32,
    elided_await: bool,
    value: Value,
    room: usize,
) -> Option<JobResumption> {
    use compiler::opflags::{
        YIELD_JS_AWAIT_CALL_ITEM, YIELD_JS_AWAIT_NEXT, YIELD_JS_AWAIT_NEXT_ITEM, YIELD_VALUE,
    };
    if vm.rt.th.depth >= vm.rt.th.recursion_limit() {
        return None;
    }
    let rt = &vm.rt;
    match flag {
        YIELD_JS_AWAIT_NEXT | YIELD_JS_AWAIT_NEXT_ITEM | YIELD_JS_AWAIT_CALL_ITEM => {
            let fields = plain_generator_fields(rt, value)?;
            let (producer, state) = idle_raw_fields(fields)?;
            if producer.nslots() + FRAME_HEADER_SLOTS > room {
                return None;
            }
            // Starting a DIRECT request is synchronous either way. PROJECT_ITEM
            // describes its consumer, not permission to run a job. Sample the live
            // queues and then descriptor at delivery, after the producer has run.
            let project = flag != YIELD_JS_AWAIT_NEXT;
            let kind = NEXT | DIRECT | if project { PROJECT_ITEM } else { 0 };
            let sent = if state == START { Value::NONE } else { Value::UNDEFINED };
            write_front(rt, fields, Value::int(kind).expect("small request kind"), Value::UNDEFINED, driver);
            fields.set(rt, STATE as usize, Value::int(EXEC).expect("small state"));
            host::handoff_stack_target(vm, value);
            Some(JobResumption { driver: value, object: producer, sent, skip_unpack: false })
        }
        // resume_primitive_yield already proved both facts for its adjacent value YIELD.
        YIELD_VALUE if elided_await || (object.kind() == GenKind::AsyncGenerator && super::is_primitive(value)) => {
            // Only wrappers drive raw async generators here. Another pending request
            // must be drained before the consumer runs, so leave it to settle_resumed.
            let projected = Value::int(NEXT | DIRECT | PROJECT_ITEM).expect("small request kind");
            let fields = Gc::<instance::Instance>::downcast(driver)?.fields();
            if fields.len() < AG_FIELDS as usize || fields.get(FRONT_KIND as usize) != projected
                || !fields.get(BACK as usize).is_unbound()
            {
                return None;
            }
            // A fused primitive await sampled the live queues and descriptor in this very
            // instruction. Saving its frame cannot run JS or schedule a microtask.
            let ready = if elided_await {
                vm.rt.th.pending_poll() == 0
            } else {
                can_project_request(vm)
            };
            if !ready {
                return None;
            }
            let consumer = fields.get(FRONT_PROMISE as usize);
            let object = suspended_driver(rt, consumer)?;
            if object.nslots() + FRAME_HEADER_SLOTS > room || !object.can_project_async_item() {
                return None;
            }
            write_front(rt, fields, Value::UNBOUND, Value::UNBOUND, Value::UNBOUND);
            fields.set(rt, STATE as usize, Value::int(YIELDED).expect("small state"));
            host::handoff_stack_target(vm, consumer);
            Some(JobResumption { driver: consumer, object, sent: value, skip_unpack: true })
        }
        _ => None,
    }
}

/// Finishes the microtask whose frame, the raw object `object` of `driver`, left the
/// persistent job driver as `end` (the exception pending for [`StepEnd::Raised`]; `None`
/// when `host::job_returned` finished it already), as
/// [`step`] does; then, given the `room` (value-stack slots above the frame's base) to go on
/// in place, runs the microtasks that follow up to the next one the driver can run, which
/// it pops and returns (`host::next_job_resumption`).
///
/// # Errors
/// As [`step`].
pub(crate) fn job_left(
    vm: &mut VmThread,
    driver: Value,
    object: AnyGen,
    end: Option<StepEnd>,
    room: Option<usize>,
) -> PyResult<Option<JobResumption>> {
    // Only wrapper jobs resume raw async generators; a promise driver resumes a
    // coroutine or iterator (suspended_driver). No driver subtype lookup needed.
    match end {
        None => {}
        Some(end) if object.kind() == GenKind::AsyncGenerator => {
            let result = sent_of(vm, end);
            finish_resumed(vm, driver, object, result, true)?;
        }
        Some(StepEnd::Returned(value)) => {
            // The coroutine's return settles its promise (`finish_stepped`'s first arm).
            promise::clear_driven(&vm.rt, driver);
            promise::resolve(vm, driver, value)?;
        }
        Some(end) => {
            let result = sent_of(vm, end);
            finish_stepped(vm, driver, object, result, true)?;
        }
    }
    match room {
        Some(room) => host::next_job_resumption(vm, room),
        None => Ok(None),
    }
}

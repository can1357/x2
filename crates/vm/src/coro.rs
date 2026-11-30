//! Python-visible resumable protocols and the await/async-iteration adapters.
//! Unstarted async-generator method adapters warn when the collector finalizes them.

use core::fmt;

use abi::Value;
use objects::string::Str;
use objects::tuple::Tuple;
use objects::typeops::StaticTypeSpec;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Slot, TypeFlags,
    attribute, call, container, instance, intern, mro, repr, string, tuple, typeops,
};

use crate::{StateKey, TypeKey};
use crate::generator::{self, ASYNC_HOOKS_INITED, ASYNC_RUNNING, AnyGen, GenKind, GenState, Sent};
use crate::state::VmThread;
use crate::traceback;

const WRAPPER: usize = 0;
const ASEND: usize = 1;
const ATHROW: usize = 2;
const ANEXT: usize = 3;
static WRAPPER_TYPE: TypeKey = TypeKey::new("coroutine_wrapper");
static ASEND_TYPE: TypeKey = TypeKey::new("async_generator_asend");
static ATHROW_TYPE: TypeKey = TypeKey::new("async_generator_athrow");
static ANEXT_TYPE: TypeKey = TypeKey::new("anext_awaitable");

fn protocol_key(index: usize) -> &'static TypeKey {
    [&WRAPPER_TYPE, &ASEND_TYPE, &ATHROW_TYPE, &ANEXT_TYPE][index]
}
// Adapter fields: target, initial payload/default, lifecycle, operation (athrow/aclose).
const TARGET: usize = 0;
const PAYLOAD: usize = 1;
const STATE: usize = 2;
const OP: usize = 3;
const INITIAL: i64 = 0;
const ACTIVE: i64 = 1;
const CLOSED: i64 = 2;
const THROW: i64 = 0;
const CLOSE: i64 = 1;
/// The operation field of an `asend` awaitable that `async for` made ([`async_for_asend`]):
/// the `SEND` right after takes its step, so it is never registered for its `__del__`
/// (`async_del`, which warns only about an awaitable never awaited) and nothing withdraws it.
/// Every other `asend` has `THROW` there (registered at allocation).
const ASYNC_FOR: i64 = 2;
// CPython keeps ag_closed independently of frame completion: an ignored aclose can
// leave the frame suspended, while later aclose/athrow awaitables already see it closed.
const ASYNC_CLOSED: u32 = 1 << 3;

const THROW_SIGNATURE_WARNING: &str =
    "the (type, exc, tb) signature of throw() is deprecated, use the single-arg signature instead.";
const ATHROW_SIGNATURE_WARNING: &str = "the (type, exc, tb) signature of athrow() is deprecated, use the single-arg signature instead.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Send,
    Throw,
    ThrowContinuation,
    Close,
}

impl Protocol {
    const fn operation(self) -> &'static str {
        match self {
            Self::Send => "anext",
            Self::Throw | Self::ThrowContinuation => "athrow",
            Self::Close => "aclose",
        }
    }
}

fn protocol_type(vm: &VmThread, index: usize) -> Gc<objects::Type> {
    vm.registered_type(protocol_key(index))
        .expect("coro::install registered the protocol type")
}

fn adapter(
    vm: &mut VmThread,
    index: usize,
    target: Value,
    payload: Value,
    op: i64,
) -> PyResult<Value> {
    let ty = protocol_type(vm, index);
    let value = instance::new(&mut vm.rt, ty)?;
    let fields = vm.rt.fields(value).expect("protocol adapter has fields");
    fields.set(&vm.rt, TARGET, target);
    fields.set(&vm.rt, PAYLOAD, payload);
    fields.set(&vm.rt, STATE, Value::int(INITIAL).expect("small state"));
    fields.set(&vm.rt, OP, Value::int(op).expect("small operation"));
    Ok(value)
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("protocol adapter").get(index)
}

fn state(rt: &Rt, this: Value) -> i64 {
    field(rt, this, STATE).as_int()
}
fn set_state(rt: &Rt, this: Value, value: i64) {
    rt.fields(this).expect("protocol adapter").set(
        rt,
        STATE,
        Value::int(value).expect("small state"),
    );
}
fn gen_of(value: Value) -> AnyGen {
    AnyGen::downcast(value).expect("checked resumable receiver")
}
const fn vm_of(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: these native methods are installed only on a VmThread runtime.
    unsafe { VmThread::from_rt(rt) }
}
const fn identity(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
fn deny_new(rt: &mut Rt, class: Value, _args: &[Value], _keywords: Value) -> PyResult<Value> {
    let ty = Gc::<objects::Type>::downcast(class).expect("__new__ receives its type");
    Err(rt.raise(
        Exc::TypeError,
        format_args!("cannot create '{}' instances", ty.display_name()),
    ))
}

fn stopped(rt: &mut Rt, value: Value) -> objects::Raised {
    rt.raise(
        Exc::StopIteration,
        if value.is_none() {
            ErrArg::Empty
        } else {
            ErrArg::Value(value)
        },
    )
}
fn stopped_value(rt: &mut Rt, value: Value) -> objects::Raised {
    rt.raise(Exc::StopIteration, ErrArg::Value(value))
}
fn sent_result(rt: &mut Rt, result: Sent) -> PyResult<Value> {
    match result {
        Sent::Yielded(v) => Ok(v),
        Sent::Returned(v) => Err(stopped(rt, v)),
    }
}
fn send(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let result = generator::send(vm_of(rt), gen_of(this), value)?;
    sent_result(rt, result)
}
fn next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    send(rt, this, Value::NONE)
}
fn close(rt: &mut Rt, this: Value, from_frame: bool) -> PyResult<Value> {
    generator::close_method(vm_of(rt), gen_of(this), from_frame)
}

fn arity(rt: &mut Rt, name: &str, count: usize) -> PyResult<()> {
    if count == 0 {
        Err(rt.raise(
            Exc::TypeError,
            format_args!("{name} expected at least 1 argument, got 0"),
        ))
    } else if count > 3 {
        Err(rt.raise(
            Exc::TypeError,
            format_args!("{name} expected at most 3 arguments, got {count}"),
        ))
    } else {
        Ok(())
    }
}

fn warn_legacy_throw(vm: &mut VmThread, message: &str, count: usize) -> PyResult<()> {
    if count > 1 {
        let category = vm.rt.ty(BuiltinType::DeprecationWarning).value(&vm.rt);
        vm.warn(category, message, 1)?;
    }
    Ok(())
}

/// Normalizes a validated-arity throw only when the exception reaches a frame.
///
/// As in CPython's `gen_set_exception`, an exception class that fails to instantiate (its
/// constructor raises, or returns no exception instance) is not an error of `throw()`: the
/// error `PyErr_NormalizeException` leaves becomes the exception thrown in.
pub(crate) fn normalize_throw(vm: &mut VmThread, args: &[Value]) -> PyResult<Value> {
    let first = args[0];
    let value = args.get(1).copied().unwrap_or(Value::NONE);
    let tb = args.get(2).copied().unwrap_or(Value::NONE);
    if !tb.is_none() && !vm.is_registered_exact(tb, &traceback::TRACEBACK_TYPE) {
        return Err(vm.rt.raise(
            Exc::TypeError,
            "throw() third argument must be a traceback object",
        ));
    }
    let base = vm.rt.ty(BuiltinType::BaseException);
    let exception = if let Some(ty) = Gc::<objects::Type>::downcast(first)
        && mro::is_subtype(ty, base)
    {
        if !value.is_none() && mro::is_subtype(vm.rt.type_of(value), ty) {
            value
        } else {
            match instantiate(vm, first, value) {
                Ok(exception) => exception,
                Err(_) => return Ok(vm.rt.take_exception()),
            }
        }
    } else if mro::is_subtype(vm.rt.type_of(first), base) {
        if !value.is_none() {
            return Err(vm.rt.raise(
                Exc::TypeError,
                "instance exception may not have a separate value",
            ));
        }
        first
    } else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!(
                "exceptions must be classes or instances deriving from BaseException, not {}",
                vm.rt.type_name(first)
            ),
        ));
    };
    if !tb.is_none() {
        traceback::set_exception_field(&mut vm.rt, exception, Name::Traceback, tb)?;
    }
    Ok(exception)
}

/// `_PyErr_CreateException(class, value)`: `class(*value)` for a tuple, `class()` for None,
/// else `class(value)`; a result that is no exception instance is a `TypeError`.
fn instantiate(vm: &mut VmThread, class: Value, value: Value) -> PyResult<Value> {
    let exception = if let Some(values) = Gc::<Tuple>::downcast(value) {
        let args = tuple::as_slice(&values);
        call::call(&mut vm.rt, class, args, Value::NONE)?
    } else {
        let args = [value];
        call::call(
            &mut vm.rt,
            class,
            if value.is_none() { &[] } else { &args },
            Value::NONE,
        )?
    };
    let base = vm.rt.ty(BuiltinType::BaseException);
    if !mro::is_subtype(vm.rt.type_of(exception), base) {
        let class_repr = repr::repr(&mut vm.rt, class)?;
        let class_repr = Gc::<Str>::downcast(class_repr).expect("repr returns str");
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!(
                "calling {} should have returned an instance of BaseException, not {}",
                *class_repr,
                vm.rt.type_name(exception)
            ),
        ));
    }
    Ok(exception)
}

fn throw(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    arity(rt, "throw", args.len())?;
    let vm = vm_of(rt);
    warn_legacy_throw(vm, THROW_SIGNATURE_WARNING, args.len())?;
    let result = generator::throw_args(vm, gen_of(this), args)?;
    sent_result(&mut vm.rt, result)
}

fn wrapper(rt: &mut Rt, this: Value) -> PyResult<Value> {
    adapter(vm_of(rt), WRAPPER, this, Value::NONE, THROW)
}
fn wrapper_send(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    send(rt, field(rt, this, TARGET), value)
}
fn wrapper_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    wrapper_send(rt, this, Value::NONE)
}
fn wrapper_throw(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    throw(rt, field(rt, this, TARGET), args)
}
fn wrapper_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    close(rt, field(rt, this, TARGET), false)
}

fn init_hooks(vm: &mut VmThread, object: AnyGen) -> PyResult<()> {
    if object.flags() & ASYNC_HOOKS_INITED != 0 {
        return Ok(());
    }
    object.set_flags(object.flags() | ASYNC_HOOKS_INITED);
    let (firstiter, finalizer) = vm.asyncgen_hooks();
    object.set_finalizer(&vm.rt, finalizer);
    if !firstiter.is_none() {
        call::call(&mut vm.rt, firstiter, &[object.value()], Value::NONE)?;
    }
    Ok(())
}
fn asend(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    init_hooks(vm, gen_of(this))?;
    adapter(vm, ASEND, this, value, THROW)
}
pub(crate) fn anext_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    asend(rt, this, Value::NONE)
}

/// `__anext__()` of the exact async generator `object` for an `async for` step
/// (`AITER_NEXT`): the hooks looked up once (`firstiter` may run Python), then a fresh
/// `async_generator_asend` awaitable, as [`asend`] makes, except that it is not registered
/// for finalization ([`ASYNC_FOR`]): the loop's `SEND` takes its first step at once, and
/// `async_del` has nothing to do for an awaitable that left its initial state.
pub(crate) fn async_for_asend(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    init_hooks(vm, object)?;
    let ty = protocol_type(vm, ASEND);
    let value = instance::new_unfinalized(&mut vm.rt, ty)?;
    // SAFETY: an exact `async_generator_asend`: an `Instance` with the four adapter fields.
    unsafe {
        instance::set_field_unchecked(&vm.rt, value, TARGET as u32, object.value());
        instance::set_field_unchecked(&vm.rt, value, PAYLOAD as u32, Value::NONE);
        let state = Value::int(INITIAL).expect("small state");
        instance::set_field_unchecked(&vm.rt, value, STATE as u32, state);
        let op = Value::int(ASYNC_FOR).expect("small operation");
        instance::set_field_unchecked(&vm.rt, value, OP as u32, op);
    }
    Ok(value)
}
/// Materializes the adapter for a direct async-for step when it first awaits.
pub(crate) fn active_async_for_asend(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    let value = async_for_asend(vm, object)?;
    set_asend_state(value, ACTIVE);
    Ok(value)
}

fn athrow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    // CPython 3.15 order: the signature warning, the first-iteration hook, then arity.
    warn_legacy_throw(vm, ATHROW_SIGNATURE_WARNING, args.len())?;
    init_hooks(vm, gen_of(this))?;
    arity(&mut vm.rt, "athrow", args.len())?;
    let args = tuple::from_slice(&mut vm.rt, args)?;
    adapter(vm, ATHROW, this, args, THROW)
}
fn aclose(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    init_hooks(vm, gen_of(this))?;
    adapter(vm, ATHROW, this, Value::NONE, CLOSE)
}
fn reuse(rt: &mut Rt, protocol: Protocol) -> objects::Raised {
    rt.raise(
        Exc::RuntimeError,
        if protocol == Protocol::Send {
            "cannot reuse already awaited __anext__()/asend()"
        } else {
            "cannot reuse already awaited aclose()/athrow()"
        },
    )
}
fn release(rt: &Rt, this: Value, object: AnyGen) {
    object.set_flags(object.flags() & !ASYNC_RUNNING);
    set_state(rt, this, CLOSED);
}
fn complete_step(rt: &Rt, this: Value, object: AnyGen, protocol: Protocol) {
    object.set_flags(object.flags() & !ASYNC_RUNNING);
    // CPython's athrow continuation path leaves the awaitable iterable after a
    // wrapped yield/error; its initial throw path, asend and aclose close it.
    if protocol != Protocol::ThrowContinuation {
        set_state(rt, this, CLOSED);
    }
}
/// The `asend`/`athrow` awaitable `this` leaves its initial state: its `__del__` (`async_del`,
/// which warns only about an awaitable never awaited) has nothing left to do, so the
/// collector stops keeping it for finalization.
fn left_initial(rt: &mut Rt, this: Value) {
    let vm = vm_of(rt);
    let index = if vm.is_registered_exact(this, &ASEND_TYPE) {
        if field(&vm.rt, this, OP).as_int() == ASYNC_FOR {
            return;
        }
        ASEND
    } else {
        ATHROW
    };
    let base = protocol_type(vm, index);
    objects::finalize::withdraw_native_finalizer(&mut vm.rt, this, base);
}
fn acquire(rt: &mut Rt, this: Value, object: AnyGen, operation: &str) -> PyResult<()> {
    left_initial(rt, this);
    if object.flags() & ASYNC_RUNNING != 0 || object.state() == GenState::Running {
        set_state(rt, this, CLOSED);
        return Err(rt.raise(
            Exc::RuntimeError,
            format_args!("{operation}(): asynchronous generator is already running"),
        ));
    }
    object.set_flags(object.flags() | ASYNC_RUNNING);
    set_state(rt, this, ACTIVE);
    Ok(())
}
fn async_result(
    vm: &mut VmThread,
    this: Value,
    object: AnyGen,
    result: PyResult<Sent>,
    protocol: Protocol,
) -> PyResult<Value> {
    match result {
        Ok(Sent::Yielded(value)) if object.delegate().is_some() => Ok(value),
        Ok(Sent::Yielded(value)) => {
            complete_step(&vm.rt, this, object, protocol);
            if protocol == Protocol::Close {
                Err(vm
                    .rt
                    .raise(Exc::RuntimeError, "async generator ignored GeneratorExit"))
            } else {
                Err(stopped_value(&mut vm.rt, value))
            }
        }
        Ok(Sent::Returned(_)) => {
            object.set_flags(object.flags() | ASYNC_CLOSED);
            complete_step(&vm.rt, this, object, protocol);
            if protocol == Protocol::Close {
                Err(stopped(&mut vm.rt, Value::NONE))
            } else {
                Err(vm.rt.raise(Exc::StopAsyncIteration, ErrArg::Empty))
            }
        }
        Err(raised) => {
            if vm.rt.pending_matches(Exc::StopAsyncIteration)
                || vm.rt.pending_matches(Exc::GeneratorExit)
            {
                object.set_flags(object.flags() | ASYNC_CLOSED);
            }
            complete_step(&vm.rt, this, object, protocol);
            if protocol == Protocol::Close
                && (vm.rt.catch(Exc::GeneratorExit) || vm.rt.catch(Exc::StopAsyncIteration))
            {
                Err(stopped(&mut vm.rt, Value::NONE))
            } else {
                Err(raised)
            }
        }
    }
}
fn asend_send(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let object = gen_of(field(&vm.rt, this, TARGET));
    let sent = match state(&vm.rt, this) {
        CLOSED => return Err(reuse(&mut vm.rt, Protocol::Send)),
        INITIAL => {
            acquire(&mut vm.rt, this, object, "anext")?;
            if value.is_none() {
                field(&vm.rt, this, PAYLOAD)
            } else {
                value
            }
        }
        _ => value,
    };
    let result = generator::send(vm, object, sent);
    async_result(vm, this, object, result, Protocol::Send)
}
fn asend_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    asend_send(rt, this, Value::NONE)
}

/// The `async_generator_asend` type, once [`install`] registered it.
pub fn asend_type(vm: &VmThread) -> Option<Gc<objects::Type>> {
    vm.registered_type(&ASEND_TYPE)
}

/// The async generator an exact `async_generator_asend` or `async_generator_athrow` awaitable
/// steps; `None` for anything else. Reads only (the remote-debugging walk, ADR 0122).
pub fn adapter_target(vm: &crate::Interpreter, value: Value) -> Option<Value> {
    let asend = vm.registered_type(&ASEND_TYPE);
    let athrow = vm.registered_type(&ATHROW_TYPE);
    if asend.is_none() && athrow.is_none() {
        return None;
    }
    let ty = vm.shared().type_of(value);
    if asend != Some(ty) && athrow != Some(ty) {
        return None;
    }
    vm.shared().fields(value).map(|fields| fields.get(TARGET))
}

/// The trailing fields, in field order, of an `async_generator_asend` awaitable.
///
/// The awaitable is what `asend(payload)` (`__anext__()`: `None`) makes for the async
/// generator `target`; the fields are the target, the payload, the initial state and the `throw` operation.
pub const fn fresh_asend_fields(target: Value, payload: Value) -> [Value; 4] {
    [
        target,
        payload,
        Value::int(INITIAL).expect("small state"),
        Value::int(THROW).expect("small operation"),
    ]
}

/// The trailing field of an `async_generator_asend` awaitable holding its state.
pub const ASEND_STATE_FIELD: usize = STATE;

/// The trailing field of an `async_generator_asend` awaitable holding its payload (the value
/// its first step sends when `None` is sent).
pub const ASEND_PAYLOAD_FIELD: usize = PAYLOAD;

/// What `asend()`/`__anext__()` do to an async generator before making the awaitable:
/// `sys.set_asyncgen_hooks`' hooks looked up once (the finalizer stored, `firstiter` called,
/// which may run Python).
///
/// # Errors
/// What `firstiter` raised.
pub fn init_agen_hooks(vm: &mut VmThread, object: AnyGen) -> PyResult<()> {
    init_hooks(vm, object)
}

/// The async generator `object`, resumed for a plain `asend` step, returned.
///
/// It is closed (`ASYNC_CLOSED`, as `async_result` does) and the `StopAsyncIteration` the step raises in its
/// consumer is returned, not raised (a JIT trace raises it where the consumer's handler takes
/// it).
///
/// # Errors
/// The exception's construction failed.
pub fn agen_exhausted(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    object.set_flags((object.flags() | ASYNC_CLOSED) & !ASYNC_RUNNING);
    let _ = vm.rt.raise(Exc::StopAsyncIteration, ErrArg::Empty);
    Ok(vm.rt.take_exception())
}

/// The state of an `async_generator_asend` awaitable whose step completed.
pub const fn asend_closed_state() -> Value {
    Value::int(CLOSED).expect("small state")
}

/// An `async_generator_asend` step that `SEND` can run in its own driver
/// ([`generator::resume_from_asend`]) instead of through [`asend_send`]'s nested resume.
#[derive(Clone, Copy)]
pub(crate) struct AsendStep {
    /// The async generator to resume.
    pub object: AnyGen,
    /// The value the resume sends (the awaitable's payload on its first step when `None`
    /// was sent).
    pub sent: Value,
    /// The awaitable's first step: [`asend_acquire`] must run before the resume.
    pub initial: bool,
    /// The awaitable is registered for finalization ([`ASYNC_FOR`] otherwise): its first
    /// step withdraws it.
    pub registered: bool,
}

/// The step [`asend_send`] would take for `delegate` and `sent` when it ends in a plain
/// resume of the async generator: an exact `async_generator_asend` that is not closed, over
/// an async generator that is not running (on the first step: without `ASYNC_RUNNING`) and is
/// suspended, or created with `None` to send. `None` for anything else, which the protocol
/// path handles (and raises where CPython does). Changes nothing.
pub(crate) fn asend_step(vm: &VmThread, delegate: Value, sent: Value) -> Option<AsendStep> {
    if !vm.is_registered_exact(delegate, &ASEND_TYPE) {
        return None;
    }
    // All three reads are in one native Instance. Don't redispatch to its storage
    // family's size function to find the fields for each read.
    let fields = Gc::<instance::Instance>::downcast(delegate)?.fields();
    let object = AnyGen::downcast(fields.get(TARGET))?;
    let (sent, initial) = match fields.get(STATE).as_int() {
        INITIAL if object.flags() & ASYNC_RUNNING != 0 => return None,
        INITIAL if sent.is_none() => (fields.get(PAYLOAD), true),
        INITIAL => (sent, true),
        ACTIVE => (sent, false),
        _ => return None,
    };
    let resumable = match object.state() {
        GenState::Suspended => true,
        GenState::Created => sent.is_none(),
        GenState::Running | GenState::Finished => false,
    };
    let registered = initial && fields.get(OP).as_int() != ASYNC_FOR;
    resumable.then_some(AsendStep {
        object,
        sent,
        initial,
        registered,
    })
}

/// The first step of the awaitable `asend` takes `object` (`acquire` succeeding): the async
/// generator is marked running and the awaitable active; a `registered` awaitable is
/// withdrawn from finalization.
pub(crate) fn asend_acquire(rt: &mut Rt, asend: Value, object: AnyGen, registered: bool) {
    // `asend_step` checked the exact class; unlike the generic `acquire` path its
    // __del__ is known to be the native unawaited-method warning.
    if registered {
        rt.unregister_finalizer(asend);
    }
    object.set_flags(object.flags() | ASYNC_RUNNING);
    set_asend_state(asend, ACTIVE);
}

/// The async generator resumed for the awaitable `asend` yielded a value outside a
/// delegation (`async_result`'s plain yield): the step completes and the awaitable closes;
/// the value is the `await`'s result.
#[inline(always)]
pub(crate) fn asend_yielded(asend: Value, object: AnyGen) {
    object.set_flags(object.flags() & !ASYNC_RUNNING);
    set_asend_state(asend, CLOSED);
}

#[inline(always)]
fn set_asend_state(asend: Value, state: i64) {
    let updated =
        instance::set_immediate_field(asend, STATE as u32, Value::int(state).expect("small state"));
    debug_assert!(updated, "asend adapter has a lifecycle field");
}

/// The async generator resumed for the awaitable `asend` returned (`async_result`'s return):
/// it is closed, the step completes and `StopAsyncIteration` is raised.
pub(crate) fn asend_returned(vm: &mut VmThread, asend: Value, object: AnyGen) -> objects::Raised {
    object.set_flags(object.flags() | ASYNC_CLOSED);
    complete_step(&vm.rt, asend, object, Protocol::Send);
    vm.rt.raise(Exc::StopAsyncIteration, ErrArg::Empty)
}

/// The pending exception left the async generator resumed for the awaitable `asend`
/// (`async_result`'s error, after PEP 479): a `StopAsyncIteration` or `GeneratorExit` closes
/// it, and the step completes.
pub(crate) fn asend_raised(vm: &VmThread, asend: Value, object: AnyGen) {
    finish_asend_error(vm, object);
    complete_step(&vm.rt, asend, object, Protocol::Send);
}

pub(crate) fn direct_asend_returned(vm: &mut VmThread, object: AnyGen) {
    object.set_flags((object.flags() | ASYNC_CLOSED) & !ASYNC_RUNNING);
    let _ = vm.rt.raise(Exc::StopAsyncIteration, ErrArg::Empty);
}

pub(crate) fn direct_asend_raised(vm: &VmThread, object: AnyGen) {
    finish_asend_error(vm, object);
    object.set_flags(object.flags() & !ASYNC_RUNNING);
}

fn finish_asend_error(vm: &VmThread, object: AnyGen) {
    if vm.rt.pending_matches(Exc::StopAsyncIteration) || vm.rt.pending_matches(Exc::GeneratorExit) {
        object.set_flags(object.flags() | ASYNC_CLOSED);
    }
}
fn async_del(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // Finalizers can see an allocation whose constructor did not finish.
    if field(rt, this, STATE) != Value::int(INITIAL).expect("small state")
        || !field(rt, this, OP).is_int()
    {
        return Ok(Value::NONE);
    }
    let Some(object) = AnyGen::downcast(field(rt, this, TARGET)) else {
        return Ok(Value::NONE);
    };
    let Some(qualname) = Gc::<Str>::downcast(object.qualname()) else {
        return Ok(Value::NONE);
    };
    let vm = vm_of(rt);
    let method = if vm.is_registered_exact(this, &ASEND_TYPE) {
        "asend"
    } else if field(&vm.rt, this, OP) == Value::int(CLOSE).expect("small operation") {
        "aclose"
    } else {
        "athrow"
    };
    let message = format!(
        "coroutine method '{method}' of '{}' was never awaited",
        *qualname
    );
    let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
    if vm
        .warn_with_source(category, &message, 1, object.value())
        .is_err()
    {
        // CPython reports warning-filter errors against the async generator, not
        // the adapter's generic deallocator; sys.unraisablehook.object is None.
        let context = format!(
            "Exception ignored while finalizing async generator {}",
            GenRepr(object)
        );
        traceback::write_unraisable_message(vm, Value::NONE, &context);
    }
    Ok(Value::NONE)
}

/// `close()` of an `asend`/`athrow` awaitable (CPython 3.13+): `GeneratorExit` thrown into
/// it as its `throw()` would. Ending with `StopIteration`, `StopAsyncIteration` or
/// `GeneratorExit` is a clean close; a value produced instead means the coroutine ignored it.
fn async_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if state(rt, this) == CLOSED {
        return Ok(Value::NONE);
    }
    let vm = vm_of(rt);
    let protocol = if vm.is_registered_exact(this, &ASEND_TYPE) {
        Protocol::Send
    } else {
        Protocol::Throw
    };
    let generator_exit = vm.rt.ty(BuiltinType::GeneratorExit).value(&vm.rt);
    match async_throw(&mut vm.rt, this, &[generator_exit], protocol) {
        Ok(_) => Err(vm
            .rt
            .raise(Exc::RuntimeError, "coroutine ignored GeneratorExit")),
        Err(raised) => {
            if vm.rt.catch(Exc::StopIteration)
                || vm.rt.catch(Exc::StopAsyncIteration)
                || vm.rt.catch(Exc::GeneratorExit)
            {
                Ok(Value::NONE)
            } else {
                Err(raised)
            }
        }
    }
}
fn async_throw(rt: &mut Rt, this: Value, args: &[Value], protocol: Protocol) -> PyResult<Value> {
    if state(rt, this) == CLOSED {
        return Err(reuse(rt, protocol));
    }
    let vm = vm_of(rt);
    let object = gen_of(field(&vm.rt, this, TARGET));
    let protocol = if protocol != Protocol::Send && field(&vm.rt, this, OP).as_int() == CLOSE {
        Protocol::Close
    } else {
        protocol
    };
    if state(&vm.rt, this) == INITIAL {
        acquire(&mut vm.rt, this, object, protocol.operation())?;
    }
    let validated = arity(&mut vm.rt, "throw", args.len())
        .and_then(|()| warn_legacy_throw(vm, THROW_SIGNATURE_WARNING, args.len()));
    if let Err(raised) = validated {
        release(&vm.rt, this, object);
        return Err(raised);
    }
    let result = generator::throw_args(vm, object, args);
    async_result(vm, this, object, result, protocol)
}
fn asend_throw(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    async_throw(rt, this, args, Protocol::Send)
}
fn athrow_throw(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    async_throw(rt, this, args, Protocol::Throw)
}
fn athrow_send(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    if state(&vm.rt, this) == CLOSED {
        return Err(reuse(&mut vm.rt, Protocol::Throw));
    }
    let object = gen_of(field(&vm.rt, this, TARGET));
    if object.state() == GenState::Finished {
        left_initial(&mut vm.rt, this);
        set_state(&vm.rt, this, CLOSED);
        return Err(stopped(&mut vm.rt, Value::NONE));
    }
    let protocol = if field(&vm.rt, this, OP).as_int() == CLOSE {
        Protocol::Close
    } else if state(&vm.rt, this) == ACTIVE {
        Protocol::ThrowContinuation
    } else {
        Protocol::Throw
    };
    let result = if state(&vm.rt, this) == INITIAL {
        if object.flags() & ASYNC_RUNNING != 0 || object.state() == GenState::Running {
            acquire(&mut vm.rt, this, object, protocol.operation())?;
        }
        if object.flags() & ASYNC_CLOSED != 0 {
            left_initial(&mut vm.rt, this);
            set_state(&vm.rt, this, CLOSED);
            return Err(vm.rt.raise(Exc::StopAsyncIteration, ErrArg::Empty));
        }
        if !value.is_none() {
            return Err(vm.rt.raise(
                Exc::RuntimeError,
                "can't send non-None value to a just-started coroutine",
            ));
        }
        acquire(&mut vm.rt, this, object, protocol.operation())?;
        if protocol == Protocol::Close {
            object.set_flags(object.flags() | ASYNC_CLOSED);
            if let Some(result) = generator::close_async_without_cleanup(vm, object) {
                result
            } else {
                let _ = vm.rt.raise(Exc::GeneratorExit, ErrArg::Empty);
                let exception = vm.rt.take_exception();
                generator::throw_args(vm, object, &[exception])
            }
        } else {
            let args =
                Gc::<Tuple>::downcast(field(&vm.rt, this, PAYLOAD)).expect("athrow arguments");
            generator::throw_args(vm, object, tuple::as_slice(&args))
        }
    } else {
        generator::send(vm, object, value)
    };
    async_result(vm, this, object, result, protocol)
}
fn athrow_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    athrow_send(rt, this, Value::NONE)
}

/// Returns the iterator driven by an await expression, validating `__await__` results.
pub fn await_iterator(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    if let Some(object) = AnyGen::downcast(value) {
        if object.kind() == GenKind::Coroutine {
            if object.state() == GenState::Finished {
                return Err(vm
                    .rt
                    .raise(Exc::RuntimeError, "cannot reuse already awaited coroutine"));
            }
            if object.delegate().is_some() {
                return Err(vm
                    .rt
                    .raise(Exc::RuntimeError, "coroutine is being awaited already"));
            }
            return Ok(value);
        }
        if object.kind() == GenKind::Generator && object.func().code().flags() & 0x100 != 0 {
            return Ok(value);
        }
    }
    // An explicit `await ag.__anext__()` / `await ag.asend(v)` drives the same exact
    // awaitable that async-for drives. Its immutable __await__ is identity.
    if vm.is_registered_exact(value, &ASEND_TYPE) {
        return Ok(value);
    }
    let Some(method) = vm.rt.type_of(value).slot(Slot::Await) else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!("'{}' object can't be awaited", vm.rt.type_name(value)),
        ));
    };
    let iterator = call::call_method_value(&mut vm.rt, method, value, &[], Value::NONE)?;
    let coroutine = AnyGen::downcast(iterator).is_some_and(|object| {
        object.kind() == GenKind::Coroutine
            || object.kind() == GenKind::Generator && object.func().code().flags() & 0x100 != 0
    });
    if coroutine || vm.rt.type_of(iterator).slot(Slot::Next).is_none() {
        return Err(typeops::bad_result(
            &mut vm.rt,
            value,
            "__await__",
            "an iterator",
            iterator,
        ));
    }
    Ok(iterator)
}

/// Calls the asynchronous iterator protocol and validates its result.
pub fn aiter(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    let Some(method) = vm.rt.type_of(value).slot(Slot::AIter) else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!(
                "'{}' object is not an async iterable",
                vm.rt.type_name(value)
            ),
        ));
    };
    let iterator = call::call_method_value(&mut vm.rt, method, value, &[], Value::NONE)?;
    if vm.rt.type_of(iterator).slot(Slot::ANext).is_none() {
        return Err(typeops::bad_result(
            &mut vm.rt,
            value,
            "__aiter__",
            "an async iterator",
            iterator,
        ));
    }
    Ok(iterator)
}

/// Returns an `__anext__` awaitable, optionally translating exhaustion into `default`.
pub fn anext(vm: &mut VmThread, iterator: Value, default: Option<Value>) -> PyResult<Value> {
    let Some(method) = vm.rt.type_of(iterator).slot(Slot::ANext) else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!(
                "'{}' object is not an async iterator",
                vm.rt.type_name(iterator)
            ),
        ));
    };
    let awaitable = call::call_method_value(&mut vm.rt, method, iterator, &[], Value::NONE)?;
    let Some(default) = default else {
        return Ok(awaitable);
    };
    let ty = protocol_type(vm, ANEXT);
    let wrapper = instance::new(&mut vm.rt, ty)?;
    let fields = vm.rt.fields(wrapper).expect("anext wrapper has fields");
    fields.set(&vm.rt, TARGET, awaitable);
    fields.set(&vm.rt, PAYLOAD, default);
    Ok(wrapper)
}

enum AnextStep<'a> {
    Next,
    Send(&'a [Value]),
    Throw(&'a [Value]),
    Close,
}

fn anext_step(rt: &mut Rt, this: Value, step: AnextStep<'_>) -> PyResult<Value> {
    let target = field(rt, this, TARGET);
    let coroutine = Gc::<generator::Coroutine>::downcast(target).is_some();
    // Resolve __await__ on every operation. For a native coroutine, drive the same
    // operations as coroutine_wrapper without allocating one or checking GET_AWAITABLE's
    // lifetime rules: send/throw reject reuse themselves, but close accepts it.
    let iterator = if coroutine {
        target
    } else {
        await_iterator(vm_of(rt), target)?
    };
    let result = match step {
        AnextStep::Next => raw_send_iterator(vm_of(rt), iterator, Value::NONE),
        AnextStep::Send([value]) if coroutine => send(rt, iterator, *value),
        AnextStep::Send(args) => call::call_method(rt, iterator, Name::Send, args),
        AnextStep::Throw(args) if coroutine => throw(rt, iterator, args),
        AnextStep::Throw(args) => call::call_method(rt, iterator, Name::Throw, args),
        AnextStep::Close if coroutine => close(rt, iterator, false),
        AnextStep::Close => call::call_method(rt, iterator, Name::Close, &[]),
    };
    match result {
        Err(_) if rt.catch(Exc::StopAsyncIteration) => {
            let default = field(rt, this, PAYLOAD);
            Err(stopped_value(rt, default))
        }
        other => other,
    }
}
fn anext_send(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    if let Some(args) = Gc::<Tuple>::downcast(value) {
        // CPython's PyObject_CallMethod with format "O" expands a tuple argument.
        return crate::scratch::rooted(rt, 1, |rt, roots| {
            roots.set(0, value);
            anext_step(rt, this, AnextStep::Send(tuple::as_slice(&args)))
        });
    }
    anext_step(rt, this, AnextStep::Send(core::slice::from_ref(&value)))
}
fn anext_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    anext_step(rt, this, AnextStep::Next)
}
fn anext_throw(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    anext_step(rt, this, AnextStep::Throw(args))
}
fn anext_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    anext_step(rt, this, AnextStep::Close)
}

/// The step of a native awaitable iterator type that returns its result without a
/// `StopIteration` (CPython's `am_send`).
///
/// Registered by the module that installs the type
/// ([`register_native_send`]): `SEND` and the JIT step such iterators through it.
#[derive(Clone, Copy)]
pub struct NativeSend {
    /// The iterator type.
    pub ty: &'static TypeKey,
    /// Sends a value into the iterator: what it yields, what it returns, or the error.
    pub send: fn(&mut Rt, Value, Value) -> PyResult<Sent>,
    /// True when sending `None` now returns (the awaited result is ready) without running
    /// Python or raising. Reads only.
    pub ready: fn(&Rt, Value) -> bool,
    /// The types whose exact instances' `__await__` is native, runs no Python and returns an
    /// iterator of type [`Self::ty`] (asyncio's `Future` and `Task`).
    pub awaitables: &'static [&'static TypeKey],
    /// What `await x` gives now for an exact instance of one of [`Self::awaitables`] whose
    /// result is ready: the result, with the effects `__await__` and the first send would
    /// have; `None`, with nothing done, when awaiting it would yield or raise.
    pub awaited: fn(&mut Rt, Value) -> Option<Value>,
    /// True when [`Self::awaited`] now gives the result. Reads only.
    pub await_ready: fn(&Rt, Value) -> bool,
}

/// Most [`NativeSend`] registrations.
const NATIVE_SEND_SLOTS: usize = 8;

/// The registered [`NativeSend`] steps, one per type key, in registration order
/// (process-wide: every interpreter registers the same functions for its own instance of the
/// type). Written once per slot, read without a lock.
static NATIVE_SENDS: [std::sync::OnceLock<NativeSend>; NATIVE_SEND_SLOTS] =
    [const { std::sync::OnceLock::new() }; NATIVE_SEND_SLOTS];

/// The registrations so far.
fn native_sends() -> impl Iterator<Item = &'static NativeSend> {
    NATIVE_SENDS.iter().map_while(std::sync::OnceLock::get)
}

/// Registers the native send step of the iterator type `entry.ty` (once per key).
///
/// # Panics
/// When more than [`NATIVE_SEND_SLOTS`] types register (a fixed set of native modules does).
pub fn register_native_send(entry: NativeSend) {
    for slot in &NATIVE_SENDS {
        if let Some(known) = slot.get() {
            if core::ptr::eq(known.ty, entry.ty) {
                return;
            }
            continue;
        }
        if slot.set(entry).is_ok() {
            return;
        }
        if slot
            .get()
            .is_some_and(|known| core::ptr::eq(known.ty, entry.ty))
        {
            return;
        }
    }
    panic!("more than {NATIVE_SEND_SLOTS} native send registrations");
}

/// The native send step of `iterator`, when its exact type registered one.
pub fn native_send(vm: &VmThread, iterator: Value) -> Option<NativeSend> {
    if !iterator.is_heap() {
        return None;
    }
    native_sends()
        .find(|entry| vm.is_registered_exact(iterator, entry.ty))
        .copied()
}

/// The registration listing `value`'s exact type among its `awaitables`: [`await_iterator`]
/// runs no Python for it.
pub fn native_awaitable(vm: &VmThread, value: Value) -> Option<NativeSend> {
    if !value.is_heap() {
        return None;
    }
    native_sends()
        .find(|entry| {
            entry
                .awaitables
                .iter()
                .any(|&key| vm.is_registered_exact(value, key))
        })
        .copied()
}

/// True when `value` is an exact instance of a type a registered [`NativeSend`] lists in its
/// `awaitables` ([`native_awaitable`]).
pub fn is_native_awaitable(vm: &VmThread, value: Value) -> bool {
    native_awaitable(vm, value).is_some()
}

/// The asyncio event loop running on this thread (`_asyncio._get_running_loop()`): `UNBOUND`
/// or `None` when none runs. Per thread (`registry::PER_THREAD`). `_asyncio` owns its value;
/// the key lives here so the JavaScript runtime reads it without depending on `builtins`.
pub static ASYNCIO_RUNNING_LOOP: StateKey = StateKey::new("asyncio.running_loop");
/// The asyncio task running on this thread: `UNBOUND` when none. Per thread, owned by
/// `_asyncio` like [`ASYNCIO_RUNNING_LOOP`].
pub static ASYNCIO_RUNNING_TASK: StateKey = StateKey::new("asyncio.running_task");

/// The loop an embedding host provides when `asyncio.get_running_loop()` or
/// `asyncio.get_event_loop()` finds none running on this thread: `Ok(None)` when the thread's
/// host provides none ([`register_asyncio_host_hook`]).
pub type AsyncioHostHook = fn(&mut VmThread) -> PyResult<Option<Value>>;

/// The registered [`AsyncioHostHook`] (process-wide; the hook decides per thread).
static ASYNCIO_HOST_HOOK: std::sync::OnceLock<AsyncioHostHook> = std::sync::OnceLock::new();

/// Registers the asyncio host hook. The first registration wins.
pub fn register_asyncio_host_hook(hook: AsyncioHostHook) {
    let _ = ASYNCIO_HOST_HOOK.set(hook);
}

/// The loop the host of this thread provides when no asyncio loop is running: consulted by
/// `_asyncio`'s `get_running_loop` and `get_event_loop` only after they found none, never by
/// `_get_running_loop`. `Ok(None)` without a registered hook.
///
/// # Errors
/// Propagates the hook's failure (creating the loop).
pub fn asyncio_host_loop(vm: &mut VmThread) -> PyResult<Option<Value>> {
    match ASYNCIO_HOST_HOOK.get() {
        Some(hook) => hook(vm),
        None => Ok(None),
    }
}

/// Drives an arbitrary delegation iterator without discarding `StopIteration.value`.
pub(crate) fn send_iterator(vm: &mut VmThread, iterator: Value, value: Value) -> PyResult<Sent> {
    if let Some(object) = AnyGen::downcast(iterator)
        && object.kind() != GenKind::AsyncGenerator
    {
        return generator::send(vm, object, value);
    }
    if let Some(native) = native_send(vm, iterator) {
        return (native.send)(&mut vm.rt, iterator, value);
    }
    // A builtin iterator advanced by `next` (sent `None`) never returns a value: its
    // exhaustion is `Returned(None)` without creating and matching a `StopIteration`.
    if value.is_none() && vm.rt.type_of(iterator).builtin.get().is_some() {
        return Ok(match container::next(&mut vm.rt, iterator)? {
            Some(item) => Sent::Yielded(item),
            None => Sent::Returned(Value::NONE),
        });
    }
    let result = raw_send_iterator(vm, iterator, value);
    match result {
        Ok(value) => Ok(Sent::Yielded(value)),
        Err(_) if vm.rt.pending_matches(Exc::StopIteration) => {
            let stop = vm.rt.take_exception();
            let name = intern::intern_static(&mut vm.rt, "value")?;
            let value = attribute::getattr(&mut vm.rt, stop, name)?;
            Ok(Sent::Returned(value))
        }
        Err(raised) => Err(raised),
    }
}

fn raw_send_iterator(vm: &mut VmThread, iterator: Value, value: Value) -> PyResult<Value> {
    if let Some(object) = AnyGen::downcast(iterator)
        && object.kind() != GenKind::AsyncGenerator
    {
        let result = generator::send(vm, object, value)?;
        return sent_result(&mut vm.rt, result);
    }
    if value.is_none() {
        match vm.rt.type_of(iterator).slot(Slot::Next) {
            Some(method) => call::call_method_value(&mut vm.rt, method, iterator, &[], Value::NONE),
            None => Err(vm.rt.raise(
                Exc::TypeError,
                format_args!("'{}' object is not an iterator", vm.rt.type_name(iterator)),
            )),
        }
    } else {
        let name = intern::intern_static(&mut vm.rt, "send")?;
        let method = attribute::getattr(&mut vm.rt, iterator, name)?;
        call::call(&mut vm.rt, method, &[value], Value::NONE)
    }
}

fn name(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(gen_of(this).name())
}
fn qualname(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(gen_of(this).qualname())
}
fn set_name(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value.filter(|v| rt.has_type_flags(*v, TypeFlags::STR_SUBCLASS)) else {
        return Err(rt.raise(Exc::TypeError, "__name__ must be set to a string object"));
    };
    gen_of(this).set_name(rt, value);
    Ok(())
}
fn set_qualname(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value.filter(|v| rt.has_type_flags(*v, TypeFlags::STR_SUBCLASS)) else {
        return Err(rt.raise(
            Exc::TypeError,
            "__qualname__ must be set to a string object",
        ));
    };
    gen_of(this).set_qualname(rt, value);
    Ok(())
}
fn code(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(gen_of(this).func().code().value(rt))
}
fn running(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = gen_of(this);
    Ok(Value::from_bool(
        if object.kind() == GenKind::AsyncGenerator {
            object.flags() & ASYNC_RUNNING != 0
        } else {
            object.state() == GenState::Running
        },
    ))
}
/// `gi_state`/`cr_state`/`ag_state` (CPython 3.15): the frame state, `GEN_CREATED`,
/// `GEN_RUNNING`, `GEN_SUSPENDED` or `GEN_CLOSED` with the `CORO_`/`AGEN_` prefix for the
/// other families (an async generator awaiting inside `asend` is suspended).
fn gen_state(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = gen_of(this);
    let name = match (object.kind(), object.state()) {
        (GenKind::Generator, GenState::Created) => "GEN_CREATED",
        (GenKind::Generator, GenState::Running) => "GEN_RUNNING",
        (GenKind::Generator, GenState::Suspended) => "GEN_SUSPENDED",
        (GenKind::Generator, GenState::Finished) => "GEN_CLOSED",
        (GenKind::Coroutine, GenState::Created) => "CORO_CREATED",
        (GenKind::Coroutine, GenState::Running) => "CORO_RUNNING",
        (GenKind::Coroutine, GenState::Suspended) => "CORO_SUSPENDED",
        (GenKind::Coroutine, GenState::Finished) => "CORO_CLOSED",
        (GenKind::AsyncGenerator, GenState::Created) => "AGEN_CREATED",
        (GenKind::AsyncGenerator, GenState::Running) => "AGEN_RUNNING",
        (GenKind::AsyncGenerator, GenState::Suspended) => "AGEN_SUSPENDED",
        (GenKind::AsyncGenerator, GenState::Finished) => "AGEN_CLOSED",
    };
    intern::intern_static(rt, name)
}
fn suspended(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(
        gen_of(this).state() == GenState::Suspended,
    ))
}
fn frame(rt: &mut Rt, this: Value) -> PyResult<Value> {
    traceback::generator_frame(vm_of(rt), gen_of(this))
}
fn delegate(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(gen_of(this).delegate().unwrap_or(Value::NONE))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for descriptor getters"
)]
fn origin(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(AnyGen::downcast(this).map_or(Value::NONE, |object| object.origin()))
}
// Shared native formatting avoids allocating a Python repr while an unraisable
// warning is already pending.
struct GenRepr(AnyGen);

impl fmt::Display for GenRepr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let object = self.0;
        let noun = if object.kind() == GenKind::AsyncGenerator {
            "async_generator"
        } else {
            object.kind().noun()
        };
        let qualname = Gc::<Str>::downcast(object.qualname()).expect("resumable qualname is str");
        write!(
            formatter,
            "<{noun} object {} at {:p}>",
            *qualname,
            object.value().as_ptr::<()>()
        )
    }
}

fn gen_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    string::from_str(rt, &GenRepr(gen_of(this)).to_string())
}

macro_rules! gen_methods {
    ($($extra:expr),* $(,)?) => { &[
        MethodDef::new(NativeFn::Keywords(deny_new)),
        MethodDef::getset("__name__", name, set_name),
        MethodDef::getset("__qualname__", qualname, set_qualname),
        MethodDef::method("__repr__", NativeFn::NoArgs(gen_repr)),
        $($extra,)*
    ] };
}
const GENERATOR_METHODS: &[MethodDef] = gen_methods![
    MethodDef::method("__iter__", NativeFn::NoArgs(identity)),
    MethodDef::method("__next__", NativeFn::NoArgs(next))
        .as_intrinsic(objects::Intrinsic::GeneratorNext),
    MethodDef::method("send", NativeFn::OneArg(send))
        .as_intrinsic(objects::Intrinsic::GeneratorSend),
    MethodDef::method(
        "throw",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: throw
        }
    ),
    MethodDef::method("close", NativeFn::NoArgsWithFrameOrigin(close)),
    MethodDef::getter("gi_code", code),
    MethodDef::getter("gi_running", running),
    MethodDef::getter("gi_suspended", suspended),
    MethodDef::getter("gi_state", gen_state).with_doc("state of the generator"),
    MethodDef::getter("gi_frame", frame),
    MethodDef::getter("gi_yieldfrom", delegate),
];
const COROUTINE_METHODS: &[MethodDef] = gen_methods![
    MethodDef::method("__await__", NativeFn::NoArgs(wrapper)),
    MethodDef::method("send", NativeFn::OneArg(send)),
    MethodDef::method(
        "throw",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: throw
        }
    ),
    MethodDef::method("close", NativeFn::NoArgsWithFrameOrigin(close)),
    MethodDef::getter("cr_code", code),
    MethodDef::getter("cr_running", running),
    MethodDef::getter("cr_suspended", suspended),
    MethodDef::getter("cr_state", gen_state).with_doc("state of the coroutine"),
    MethodDef::getter("cr_frame", frame),
    MethodDef::getter("cr_await", delegate),
    MethodDef::getter("cr_origin", origin),
];
const ASYNC_GENERATOR_METHODS: &[MethodDef] = gen_methods![
    MethodDef::method("__aiter__", NativeFn::NoArgs(identity)),
    MethodDef::method("__anext__", NativeFn::NoArgs(anext_method)),
    MethodDef::method("asend", NativeFn::OneArg(asend)),
    MethodDef::method(
        "athrow",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: athrow
        }
    ),
    MethodDef::method("aclose", NativeFn::NoArgs(aclose)),
    MethodDef::getter("ag_code", code),
    MethodDef::getter("ag_running", running),
    MethodDef::getter("ag_suspended", suspended),
    MethodDef::getter("ag_state", gen_state).with_doc("state of the async generator"),
    MethodDef::getter("ag_frame", frame),
    MethodDef::getter("ag_await", delegate),
];
macro_rules! adapter_methods {
    ($next:ident, $send:ident, $throw:ident, $close:ident $(, $extra:expr)*) => { &[
        MethodDef::new(NativeFn::Keywords(deny_new)),
        $( $extra, )*
        MethodDef::method("__iter__", NativeFn::NoArgs(identity)),
        MethodDef::method("__next__", NativeFn::NoArgs($next)),
        MethodDef::method("send", NativeFn::OneArg($send)),
        MethodDef::method("throw", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: $throw }),
        MethodDef::method("close", NativeFn::NoArgs($close)),
    ] };
}
const WRAPPER_METHODS: &[MethodDef] =
    adapter_methods![wrapper_next, wrapper_send, wrapper_throw, wrapper_close];
const ASEND_METHODS: &[MethodDef] = adapter_methods![
    asend_next,
    asend_send,
    asend_throw,
    async_close,
    MethodDef::method("__await__", NativeFn::NoArgs(identity)),
    MethodDef::method("__del__", NativeFn::NoArgs(async_del))
];
const ATHROW_METHODS: &[MethodDef] = adapter_methods![
    athrow_next,
    athrow_send,
    athrow_throw,
    async_close,
    MethodDef::method("__await__", NativeFn::NoArgs(identity)),
    MethodDef::method("__del__", NativeFn::NoArgs(async_del))
];
const ANEXT_METHODS: &[MethodDef] = adapter_methods![
    anext_next,
    anext_send,
    anext_throw,
    anext_close,
    MethodDef::method("__await__", NativeFn::NoArgs(identity))
];

/// Installs resumable attributes and GC-traced adapters, including unawaited-method finalizers.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    for (index, name, methods) in [
        (WRAPPER, "coroutine_wrapper", WRAPPER_METHODS),
        (ASEND, "async_generator_asend", ASEND_METHODS),
        (ATHROW, "async_generator_athrow", ATHROW_METHODS),
        (ANEXT, "anext_awaitable", ANEXT_METHODS),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "builtins",
                doc: None,
                layout: instance::layout(if index == ANEXT { 2 } else { 4 }),
                flags: TypeFlags::NONE,
                methods,
            },
            &[],
        )?;
        vm.register_type(protocol_key(index), ty);
    }
    vm.install_methods(BuiltinType::Generator, GENERATOR_METHODS)?;
    vm.install_methods(BuiltinType::Coroutine, COROUTINE_METHODS)?;
    vm.install_methods(BuiltinType::AsyncGenerator, ASYNC_GENERATOR_METHODS)
}

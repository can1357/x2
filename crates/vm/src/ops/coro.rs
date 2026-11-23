//! Generator suspension/delegation and asynchronous protocol instructions.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{Ctl, Op, St, Thread, Value};
use objects::{BuiltinType, Exc, Name, PyResult, Rt, Slot, call, to_abi, unit_to_abi};

use crate::coro;
use crate::generator::{self, ASYNC_HOOKS_INITED, ASYNC_RUNNING, AnyGen, GenKind, GenState, Sent};
use crate::operand::Operands;
use crate::slow::{branch, generic, poll, slow, slow_opt};
use crate::state::VmThread;
use crate::traceback;

/// Initializes the first sent-value register of a resumable frame.
///
/// # Safety
/// The handler-body contract applies.
#[inline(always)]
pub unsafe fn RESUME(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a verified register.
    unsafe { st.w(o.a(), Value::NONE) };
    Ctl::Next
}

/// Suspends the running resumable, preserving ordinary versus delegated yield metadata.
///
/// # Safety
/// The handler-body contract applies; this is a resumable frame.
#[inline(always)]
pub unsafe fn YIELD(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A/B are verified registers and the frame is resumable.
    unsafe { generator::suspend(st, o, st.r(o.a()), o.b()) }
}

/// Drives one delegation step, entering exact resumables without native recursion.
///
/// # Safety
/// The handler-body contract applies.
#[inline(always)]
pub unsafe fn SEND(st: &mut St, o: impl Operands) -> Ctl {
    // Narrow delegated YIELD resumes here without a backward JMP. Preserve that
    // loop's safepoint in the generator's context, before reading mutable inputs.
    poll!(st, o);
    // SAFETY: SEND has one verified X word and verified input registers.
    let (jump, delegate, sent) = unsafe { (st.fetch().x_displacement(), st.r(o.b()), st.r(o.c())) };
    if let Some(object) = AnyGen::downcast(delegate)
        && object.kind() != GenKind::AsyncGenerator
    {
        if object.state() == GenState::Suspended
            || object.state() == GenState::Created && sent.is_none()
        {
            // SAFETY: the state and first-send preconditions hold; X was fetched above.
            return unsafe { generator::resume_from_send(st, o, object, sent, o.a()) };
        }
        if object.state() == GenState::Finished && object.kind() == GenKind::Generator {
            // SAFETY: A is a verified register.
            unsafe { st.w(o.a(), Value::NONE) };
            branch!(st, o, jump);
            return Ctl::Next;
        }
    } else if sent.is_none() {
        // `yield from` a list or tuple: with nothing sent, a delegation step is the
        // iterator's `__next__` (CPython's `tp_iternext`), and exhaustion returns `None`.
        // SAFETY: the driver exclusively owns the running thread.
        let rt = unsafe { Rt::from_thread_ref(st.th) };
        if let Some(item) = super::iter_cached::exact_sequence_next(rt, delegate) {
            if let Some(value) = item {
                // SAFETY: A is a verified register; the item is written only on success.
                unsafe { st.w(o.a(), value) };
            } else {
                // SAFETY: as above.
                unsafe { st.w(o.a(), Value::NONE) };
                branch!(st, o, jump);
            }
            return Ctl::Next;
        }
    }
    // An `async_generator_asend` awaitable (an `async for` step, `await ag.asend(v)`): the
    // async generator's frame is pushed in this driver; anything else, and an awaitable step
    // that is not a plain resume, takes the protocol path.
    generic!(st, o);
    // SAFETY: the generic variant; SEND fetched its X word above.
    if let Some(ctl) = unsafe { generator::resume_from_asend(st, o, delegate, sent) } {
        return ctl;
    }
    let destination = st.base.wrapping_add(o.a());
    let returned = slow!(st, o, send_slow(st.th, delegate, sent, destination));
    if returned == Value::TRUE {
        branch!(st, o, jump);
    }
    Ctl::Next
}

/// Produces the validated iterator driven by an await expression.
///
/// # Safety
/// The handler-body contract applies.
#[inline(always)]
pub unsafe fn GET_AWAITABLE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D is a verified register.
    let value = unsafe { st.r(o.d()) };
    let iterator = slow!(st, o, await_slow(st.th, value));
    // SAFETY: A is a verified register; the slow path succeeded.
    unsafe { st.w(o.a(), iterator) };
    Ctl::Next
}

/// Starts async iteration, with async-for-specific protocol diagnostics.
///
/// # Safety
/// The handler-body contract applies.
#[inline(always)]
pub unsafe fn GET_AITER(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X site word and source register.
    let value = unsafe {
        let _site = st.fetch();
        st.r(o.d())
    };
    let iterator = slow!(st, o, aiter_slow(st.th, value));
    // SAFETY: A is a verified register and the operation succeeded.
    unsafe { st.w(o.a(), iterator) };
    Ctl::Next
}

/// Produces an async-next await iterator, jumping only on synchronous exhaustion.
///
/// # Safety
/// The handler-body contract applies.
#[inline(always)]
pub unsafe fn AITER_NEXT<O: Operands>(st: &mut St, o: O) -> Ctl {
    // There is no free opcode byte for an AITER_NEXT form. Cache the verified
    // delegation layout in the iterator site instead; a guard miss keeps the
    // original AITER_NEXT / LOAD_NONE / SEND sequence.
    let iterator = unsafe { st.r(o.b()) };
    let site = unsafe { crate::code::iter_site(st, o.c()) };
    let vm = unsafe { VmThread::from_thread_ref(st.th) };
    if !O::WIDE
        && vm.baseline_allowed
        && unsafe { (*st.th).pending_poll() } == 0
        && let Some(object) = AnyGen::downcast(iterator)
        && object.kind() == GenKind::AsyncGenerator
        && matches!(object.state(), GenState::Created | GenState::Suspended)
        && object.flags() & (ASYNC_HOOKS_INITED | ASYNC_RUNNING) == ASYNC_HOOKS_INITED
    {
        if unsafe { (*site).fusion } == 0 {
            generic!(st, o);
            unsafe { cache_async_delegation(st, o, site) };
        }
        if unsafe { (*site).fusion } == 1 {
            // The validated narrow LOAD_NONE and SEND consume three words after X.
            st.pc = st.pc.wrapping_add(4);
            return unsafe { generator::resume_from_aiter(st, o, object) };
        }
    }
    let jump = unsafe { st.fetch().x_displacement() };
    if let Some(awaitable) = slow_opt!(st, o, anext_slow(st.th, iterator)) {
        // SAFETY: A is verified; awaiting is a separate delegation loop.
        unsafe { st.w(o.a(), awaitable) };
    } else {
        branch!(st, o, jump);
    }
    Ctl::Next
}

#[cold]
#[inline(never)]
unsafe fn cache_async_delegation(
    st: &St,
    o: impl Operands,
    site: *mut crate::code::IterCache,
) {
    let vm = unsafe { VmThread::from_thread_ref(st.th) };
    let code = unsafe { crate::code::running_code(st) };
    let pc = unsafe { code.pc_of(o.start()) } as usize;
    let eligible = vm.config().quicken == crate::state::Quicken::On
        && o.a() != o.b()
        && matches!(
            code.canon().get(pc + 2..pc + 6),
            Some([none, send, _, yield_])
                if none.op_byte() == Op::LOAD_NONE as u8
                    && send.op_byte() == Op::SEND as u8
                    && yield_.op_byte() == Op::YIELD as u8
                    && send.b() == o.a()
                    && none.a() == send.a()
                    && send.c() == send.a()
                    && send.a() == send.b() + 1
                    && send.a() != o.b()
                    && yield_.a() == send.a()
                    && yield_.b() == send.a()
                    && yield_.c() == compiler::opflags::YIELD_DELEGATED as usize
        );
    unsafe { (*site).fusion = if eligible { 1 } else { 2 } };
}

/// Looks up async context methods and produces the enter await iterator atomically.
///
/// # Safety
/// The handler-body contract applies.
#[inline(always)]
pub unsafe fn ASYNC_WITH_ENTER(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D is a verified input register; A/A+1 are a verified output pair.
    let manager = unsafe { st.r(o.d()) };
    let output = st.base.wrapping_add(o.a());
    let _ = slow!(st, o, with_enter_slow(st.th, manager, output));
    Ctl::Next
}

/// Calls the saved async exit method and validates its awaitable result.
///
/// # Safety
/// The handler-body contract applies.
#[inline(always)]
pub unsafe fn ASYNC_WITH_EXIT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B/C are verified input registers.
    let (exit, exception) = unsafe { (st.r(o.b()), st.r(o.c())) };
    let result = slow!(st, o, with_exit_slow(st.th, exit, exception));
    // SAFETY: A is verified and the call succeeded.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// Cold arbitrary-iterator delegation; the boolean result says whether to jump.
///
/// # Safety
/// Thread state is published; `output` points to the verified destination register.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn send_slow(
    th: *mut Thread,
    iterator: Value,
    sent: Value,
    output: *mut Value,
) -> u64 {
    // SAFETY: the caller published this VmThread.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(coro::send_iterator(vm, iterator, sent).map(|result| {
        let (value, returned) = match result {
            Sent::Yielded(v) => (v, false),
            Sent::Returned(v) => (v, true),
        };
        // SAFETY: the output is a live stack slot, written only after success.
        unsafe { output.write(value) };
        Value::from_bool(returned)
    }))
}

/// Cold await conversion.
///
/// # Safety
/// Thread state is published by `slow!`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn await_slow(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: caller contract.
    to_abi(coro::await_iterator(
        unsafe { VmThread::from_thread(th) },
        value,
    ))
}

/// Cold async-for iterator lookup, distinct from builtin `aiter` diagnostics.
///
/// # Safety
/// Thread state is published by `slow!`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn aiter_slow(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(async_for_iterator(vm, value))
}
fn async_for_iterator(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    let ty = vm.rt.type_of(value);
    let Some(method) = ty.slot(Slot::AIter) else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!(
                "'async for' requires an object with __aiter__ method, got {}",
                vm.rt.type_name(value)
            ),
        ));
    };
    if ty == vm.rt.ty(BuiltinType::AsyncGenerator) {
        // The exact native __aiter__ is identity and its type implements __anext__.
        return Ok(value);
    }
    let iterator = call::call_method_value(&mut vm.rt, method, value, &[], Value::NONE)?;
    if vm.rt.type_of(iterator).slot(Slot::ANext).is_none() {
        return Err(vm.rt.raise(Exc::TypeError, format_args!("'async for' received an object from __aiter__ that does not implement __anext__: {}", vm.rt.type_name(iterator))));
    }
    Ok(iterator)
}

/// Cold async-next lookup, returning MISSING only for synchronous `StopAsyncIteration`.
///
/// # Safety
/// Thread state is published by `slow!`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn anext_slow(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    objects::lookup_to_abi(async_for_next(vm, iterator))
}
fn async_for_next(vm: &mut VmThread, iterator: Value) -> PyResult<Option<Value>> {
    let ty = vm.rt.type_of(iterator);
    let Some(method) = ty.slot(Slot::ANext) else {
        return Err(vm.rt.raise(
            Exc::TypeError,
            format_args!(
                "'async for' requires an iterator with __anext__ method, got {}",
                vm.rt.type_name(iterator)
            ),
        ));
    };
    // For an exact async generator the native __anext__ constructs an exact asend; its
    // __await__ returns itself. Keep the actual adapter, including its firstiter hook and
    // identity while the consumer is suspended; the `SEND` right after steps it, so it is
    // not registered for its never-awaited warning (`coro::async_for_asend`).
    let native = ty == vm.rt.ty(BuiltinType::AsyncGenerator);
    let next = if native {
        let object = generator::AnyGen::downcast(iterator).expect("exact async generator");
        coro::async_for_asend(vm, object)
    } else {
        call::call_method_value(&mut vm.rt, method, iterator, &[], Value::NONE)
    };
    let result = match next {
        Err(_) if vm.rt.catch(Exc::StopAsyncIteration) => return Ok(None),
        other => other?,
    };
    if native {
        return Ok(Some(result));
    }
    if let Ok(iterator) = coro::await_iterator(vm, result) {
        Ok(Some(iterator))
    } else {
        let cause = vm.rt.take_exception();
        let _ = vm.rt.raise(
            Exc::TypeError,
            format_args!(
                "'async for' received an invalid object from __anext__: {}",
                vm.rt.type_name(result)
            ),
        );
        let exception = vm.rt.take_exception();
        traceback::set_exception_field(&mut vm.rt, exception, Name::Cause, cause)?;
        Err(vm.rt.raise_value(exception))
    }
}

fn special(vm: &mut VmThread, manager: Value, slot: Slot) -> PyResult<Value> {
    let ty = vm.rt.type_of(manager);
    let Some(method) = ty.slot(slot) else {
        return Err(vm.rt.raise(Exc::TypeError, format_args!("'{}' object does not support the asynchronous context manager protocol (missed {} method)", vm.rt.type_name(manager), slot.dunder())));
    };
    match vm.rt.type_of(method).slot(Slot::Get) {
        Some(get) => {
            let owner = ty.value(&vm.rt);
            call::call_method_value(&mut vm.rt, get, method, &[manager, owner], Value::NONE)
        }
        None => Ok(method),
    }
}
fn with_await(vm: &mut VmThread, value: Value, method: &str) -> PyResult<Value> {
    // Only an absent await protocol gets the contextual message; errors from an existing
    // __await__ (including a non-iterator result) retain their own diagnostics.
    if vm.rt.type_of(value).slot(Slot::Await).is_none()
        && !AnyGen::downcast(value).is_some_and(|g| {
            g.kind() == GenKind::Coroutine
                || g.kind() == GenKind::Generator && g.func().code().flags() & 0x100 != 0
        })
    {
        return Err(vm.rt.raise(Exc::TypeError, format_args!("'async with' received an object from {method} that does not implement __await__: {}", vm.rt.type_name(value))));
    }
    coro::await_iterator(vm, value)
}

/// Cold async context entry; both destination slots are written together on success.
///
/// # Safety
/// Thread state is published and output points to a verified pair of stack slots.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn with_enter_slow(
    th: *mut Thread,
    manager: Value,
    output: *mut Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let result = (|| {
        let exit = special(vm, manager, Slot::AExit)?;
        let enter = special(vm, manager, Slot::AEnter)?;
        let value = call::call(&mut vm.rt, enter, &[], Value::NONE)?;
        let iterator = with_await(vm, value, "__aenter__")?;
        // SAFETY: the verified pair remains live across calls; both operations succeeded.
        unsafe {
            output.write(exit);
            output.add(1).write(iterator);
        }
        Ok(())
    })();
    unit_to_abi(result)
}

/// Cold async context exit, preserving the exception triple and validating awaitability.
///
/// # Safety
/// Thread state is published by `slow!`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn with_exit_slow(th: *mut Thread, exit: Value, exception: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let result = (|| {
        let args = if exception.is_none() {
            [Value::NONE; 3]
        } else {
            let ty = vm.rt.type_of(exception).value(&vm.rt);
            let tb = traceback::exception_field(&mut vm.rt, exception, Name::Traceback)?;
            [ty, exception, tb]
        };
        let result = call::call(&mut vm.rt, exit, &args, Value::NONE)?;
        with_await(vm, result, "__aexit__")
    })();
    to_abi(result)
}

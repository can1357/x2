//! Raising, handled exceptions, exception groups, context managers and assertions.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{Ctl, St, Thread, Value};
use compiler::opflags::{ASSERT_NO_MESSAGE, RAISE_CAUSE, RAISE_EXC, RAISE_JS};
use objects::{Exc, Rt, to_abi};

use crate::dunder;
use crate::exc;
use crate::operand::Operands;
use crate::slow::{generic, slow, truth_to_abi};
use crate::state::VmThread;
use crate::unwind;

/// Raises an explicit exception with optional cause, or reraises the handled exception.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
#[inline(always)]
pub unsafe fn RAISE(st: &mut St, o: impl Operands) -> Ctl {
    let flags = o.c() as u32;
    if flags == 0 {
        // SAFETY: st.th is the running interpreter; reading its handled stack cannot collect.
        let exception = unsafe { VmThread::from_thread(st.th) }.handled_exception();
        if !exception.is_none() {
            // The reraise unwinds out of line, in the generic variant (D8).
            generic!(st, o);
            // SAFETY: handler-body contract; bare raise preserves the current traceback.
            return unsafe { unwind::reraise(st, o, exception) };
        }
    }
    // SAFETY: present operands are verified registers; absent operands must not be read.
    let exception = if flags & RAISE_EXC != 0 {
        // SAFETY: present operands are verified registers; absent operands must not be read.
        unsafe { st.r(o.a()) }
    } else {
        Value::NONE
    };
    // SAFETY: B is a register when the cause flag is present.
    let cause = if flags & RAISE_CAUSE != 0 {
        // SAFETY: B is a register when the cause flag is present.
        unsafe { st.r(o.b()) }
    } else {
        Value::NONE
    };
    let _ = slow!(st, o, raise_slow(st.th, exception, cause, flags));
    Ctl::Raise
}

/// Reraises R[A] without adding a traceback entry or changing its context.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn RERAISE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a verified register holding an exception.
    let exception = unsafe { st.r(o.a()) };
    generic!(st, o);
    // SAFETY: handler-body contract; reraise publishes the state before unwinding.
    unsafe { unwind::reraise(st, o, exception) }
}

/// Saves the top handled exception to A, then installs the exception in D.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn EXC_ENTER(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D is a verified register and st.th is the running thread.
    let (exception, vm) = unsafe { (st.r(o.d()), VmThread::from_thread(st.th)) };
    let previous = vm.top_handled();
    vm.set_top_handled(exception);
    // SAFETY: A is a verified register; both inputs have been read (H1).
    unsafe { st.w(o.a(), previous) };
    Ctl::Next
}

/// Restores the handled exception saved in A.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn EXC_LEAVE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a verified register and st.th is the running thread.
    let (previous, vm) = unsafe { (st.r(o.a()), VmThread::from_thread(st.th)) };
    vm.set_top_handled(previous);
    Ctl::Next
}

/// Matches exception B against a class or flat tuple C, validating the entire target.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn EXC_MATCH(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B and C are verified registers (H1).
    let (exception, target) = unsafe { (st.r(o.b()), st.r(o.c())) };
    // A valid target matches by MRO reads alone; only an invalid one raises out of line.
    // SAFETY: the driver owns the runtime; the probe reads types only.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    let result = if let Some(found) = exc::matches_quick(rt, exception, target) {
        Value::from_bool(found)
    } else {
        slow!(st, o, match_slow(st.th, exception, target))
    };
    // SAFETY: A is a verified register, written only after success (H2).
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// Splits B by the except-star target C, writing matched and rest to A and A+1.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn EXC_GROUP_SPLIT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B, C and the two-output window are verified; inputs are read first.
    let (exception, target) = unsafe { (st.r(o.b()), st.r(o.c())) };
    let output = st.base.wrapping_add(o.a());
    let _ = slow!(st, o, split_slow(st.th, exception, target, output));
    Ctl::Next
}

/// Recombines exceptions raised by except-star clauses with the unmatched original tree.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn EXC_GROUP_MERGE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B and C are verified registers.
    let (original, raised) = unsafe { (st.r(o.b()), st.r(o.c())) };
    let result = slow!(st, o, merge_slow(st.th, original, raised));
    // SAFETY: A is a verified register; the operation succeeded.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// Binds exit and enter on type(D), calls enter, then writes exit/result to A/A+1. A plain
/// Python `__enter__` runs as a `CONT_WITH_ENTER` frame ([`dunder::start_with_enter`]).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn WITH_ENTER(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D and the two-output window are verified.
    let manager = unsafe { st.r(o.d()) };
    generic!(st, o);
    // SAFETY: handler-body contract; the instruction has no X word.
    if let Some(ctl) = unsafe { dunder::start_with_enter(st, o, manager, o.a()) } {
        return ctl;
    }
    let output = st.base.wrapping_add(o.a());
    let _ = slow!(st, o, enter_slow(st.th, manager, output));
    Ctl::Next
}

/// Calls the bound exit in B with the exception context in C, preserving its raw result. A
/// bound plain Python `__exit__` runs as a frame of this driver
/// ([`dunder::start_with_exit`]).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn WITH_EXIT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B and C are verified registers.
    let (exit, exception) = unsafe { (st.r(o.b()), st.r(o.c())) };
    generic!(st, o);
    // SAFETY: handler-body contract; the instruction has no X word.
    if let Some(ctl) = unsafe { dunder::start_with_exit(st, o, exit, exception, o.a()) } {
        return ctl;
    }
    let result = slow!(st, o, exit_slow(st.th, exit, exception));
    // SAFETY: A is a verified register, written after success.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// Raises the builtin `AssertionError`, with A as its argument unless `NO_MESSAGE` is set.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ASSERT_FAIL(st: &mut St, o: impl Operands) -> Ctl {
    let flags = o.d() as u32;
    // SAFETY: A is a verified register, read only when the message flag permits it.
    let message = if flags & ASSERT_NO_MESSAGE == 0 {
        // SAFETY: A is a verified register, read only when the message flag permits it.
        unsafe { st.r(o.a()) }
    } else {
        Value::NONE
    };
    let _ = slow!(st, o, assert_slow(st.th, message, flags));
    Ctl::Raise
}

/// Normalizes RAISE operands and returns ERR with the exception pending.
///
/// # Safety
/// th is the running thread with pc/base published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn raise_slow(
    th: *mut Thread,
    exception: Value,
    cause: Value,
    flags: u32,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    if flags == 0 {
        return to_abi(Err(vm
            .rt
            .raise(Exc::RuntimeError, "No active exception to reraise")));
    }
    if flags & RAISE_JS != 0 {
        let result = crate::js_runtime::wrap_thrown_value(&mut vm.rt, exception);
        return to_abi(match result {
            Ok(exception) => Err(vm.rt.raise_value(exception)),
            Err(raised) => Err(raised),
        });
    }
    let cause = (flags & RAISE_CAUSE != 0).then_some(cause);
    to_abi(exc::raise_exception(vm, exception, cause))
}

/// Validates and matches an except target.
///
/// # Safety
/// th is the running thread with pc/base published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn match_slow(th: *mut Thread, exception: Value, target: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    truth_to_abi(exc::exception_matches(vm, exception, target))
}

/// Splits a group and atomically publishes both output values after success.
///
/// # Safety
/// th is published; output points to two slots of its running frame.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn split_slow(
    th: *mut Thread,
    exception: Value,
    target: Value,
    output: *mut Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    match exc::split_group(vm, exception, target) {
        Ok((matched, rest)) => {
            // SAFETY: caller guarantees two output slots; no allocation follows these stores.
            unsafe {
                output.write(matched);
                output.add(1).write(rest);
            };
            Value::NONE.to_bits()
        }
        Err(_) => Value::ERR.to_bits(),
    }
}

/// Merges exceptions from except-star clauses.
///
/// # Safety
/// th is the running thread with pc/base published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn merge_slow(th: *mut Thread, original: Value, raised: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(exc::merge_group(vm, original, raised))
}

/// Resolves context methods and publishes the pair only after enter returned successfully.
///
/// # Safety
/// th is published; output points to two slots of its running frame.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn enter_slow(th: *mut Thread, manager: Value, output: *mut Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    match exc::enter_with(vm, manager) {
        Ok((exit, entered)) => {
            // SAFETY: caller guarantees two output slots; all fallible work is complete.
            unsafe {
                output.write(exit);
                output.add(1).write(entered);
            };
            Value::NONE.to_bits()
        }
        Err(_) => Value::ERR.to_bits(),
    }
}

/// Calls a context manager exit with the original traceback.
///
/// # Safety
/// th is the running thread with pc/base published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn exit_slow(th: *mut Thread, exit: Value, exception: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(exc::exit_with(vm, exit, exception))
}

/// Raises the builtin `AssertionError`, with or without its message argument.
///
/// # Safety
/// th is the running thread with pc/base published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn assert_slow(th: *mut Thread, message: Value, flags: u32) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(exc::assert_fail(
        vm,
        (flags & ASSERT_NO_MESSAGE == 0).then_some(message),
    ))
}

//! The slow-path convention (PLAN.md §2.7, D2, D3, D5): the only way a handler body calls
//! anything that can allocate, raise or run Python.
//!
//! # Slow paths (D3)
//!
//! A slow path is
//!
//! ```text
//! #[cold]
//! #[inline(never)]
//! pub unsafe extern "C" fn name(th: *mut Thread, …) -> u64
//! ```
//!
//! - `th` is the running thread; the slow path gets the runtime with
//!   `unsafe { Rt::from_thread(th) }` or the whole interpreter state with
//!   `unsafe { VmThread::from_thread(th) }` (one of the two, never both at once).
//! - The other parameters are `Value`s (`#[repr(transparent)]` over `u64`, so the C ABI is
//!   the raw word a JIT passes), integers, and raw pointers into the running frame
//!   (`st.base.add(i)`: stack slots never move, and the frame keeps them rooted).
//! - The result is a `Value`'s bits: the result itself; `Value::ERR` when it raised (the
//!   exception is pending on the runtime); `Value::MISSING` for a miss where the opcode
//!   defines one (no exception built); `Value::NONE` for "done" when there is no result.
//! - Convert from the `objects` error model with [`objects::to_abi`] (`PyResult<Value>`),
//!   [`objects::lookup_to_abi`] (`PyResult<Option<Value>>`, `None` → `MISSING`),
//!   [`objects::unit_to_abi`] (`PyResult<()>`) and [`truth_to_abi`] (`PyResult<bool>`).
//! - A slow path never touches `St`: it cannot change `pc`, `base` or `kbase`. Anything that
//!   moves control (calls, returns, unwinding) is done by the handler with the frame helpers
//!   in [`crate::frame`], after its slow path returned.
//!
//! Each handler package keeps its slow paths in its own files, next to the bodies that call
//! them. The ones every package shares live here.
//!
//! # Calling them (D2)
//!
//! - `slow!``(st, o, path::helper(args…))` publishes `th.pc` (the instruction's first
//!   word, `WIDE` prefix included) and `th.base`, calls the helper and evaluates to its
//!   result as a `Value`. If the helper returned `ERR` it makes the **handler** return
//!   `Ctl::Raise`, so a body never sees `ERR`.
//! - `slow_opt!` is the same for helpers with a miss: `Some(value)`, or `None` for
//!   `MISSING`.
//! - `poll!``(st, o)` is the D5 safepoint: one load of `th.poll` and a branch; when a bit
//!   is set it runs [`service_poll`] through `slow!` (collection requested by the heap,
//!   Python signal handlers, an asynchronous exception).
//! - `poll_after!``(st, o)` is the safepoint of a taken backward jump: the poll test and the
//!   loop header's hot counter ([`crate::hot`]) in one branch.
//! - `branch!``(st, o, displacement)` is the taken side of every conditional jump: the D4
//!   branch barrier, the jump, and `poll_after!` when the jump goes backwards.
//!
//! Before calling a slow path a body has read all its operands (H1) and written nothing
//! (H2). After it, the body re-reads any register it needs: the slow path may have run
//! Python code, which can rebind locals of this very frame (`LOAD_NAME` mappings, frame
//! introspection). `base` and `kbase` stay valid: the stack never moves and the code is held
//! by the frame's function.

use core::fmt;
use core::hint::cold_path;

use abi::{St, Thread, Value};
use compiler::CodeFlags;
use objects::{Exc, PyResult, Rt, to_abi, unit_to_abi};

use crate::operand::Operands;
use crate::state::VmThread;

/// D2: makes the running instruction's start and the frame's `BASE` visible to the
/// collector, the unwinder and tracebacks. Used by `slow!`; nothing else should call it.
///
/// # Safety
/// `st.th` is the running thread.
#[inline(always)]
pub unsafe fn publish(st: &St, o: impl Operands) {
    // SAFETY: the caller guarantees `st.th` is the running thread, owned by this driver.
    unsafe {
        (*st.th).pc = o.start();
        (*st.th).base = st.base;
    }
}

/// Calls a slow path under D2 and yields its result as a `Value`, returning `Ctl::Raise`
/// from the enclosing handler when it raised. See the module docs.
macro_rules! slow {
    ($st:ident, $o:ident, $call:expr) => {{
        $crate::slow::generic!($st, $o);
        // SAFETY: handler bodies receive the running thread in `st.th` (driver contract).
        unsafe { $crate::slow::publish(&*$st, $o) };
        // SAFETY: slow paths require exactly the running thread with `pc` and `base`
        // published, which the line above did; their other arguments are the handler's
        // verified operands.
        let bits: u64 = unsafe { $call };
        let value = ::abi::Value::from_bits(bits);
        if value.is_err() {
            ::core::hint::cold_path();
            return ::abi::Ctl::Raise;
        }
        value
    }};
}

/// `slow!` for helpers that report a miss: `Some(value)`, or `None` for `Value::MISSING`.
macro_rules! slow_opt {
    ($st:ident, $o:ident, $call:expr) => {{
        let value = $crate::slow::slow!($st, $o, $call);
        if value.is_missing() {
            None
        } else {
            Some(value)
        }
    }};
}

/// A D5 safepoint before the instruction's effects (`SEND`): a load and a branch on
/// `th.poll`, then [`service_poll`] when set; the fast variant bails (D8).
macro_rules! poll {
    ($st:ident, $o:ident) => {
        // SAFETY: handler bodies receive the running thread in `st.th`.
        if unsafe { (*$st.th).pending_poll() } != 0 {
            ::core::hint::cold_path();
            let _ = $crate::slow::slow!($st, $o, $crate::slow::service_poll($st.th));
        }
    };
}

/// The D5 safepoint at the end of a taken backward jump (`st.pc` is the loop header): ticks
/// the header's hot counter ([`crate::hot::tick_loop`]) and tests it together with
/// `th.poll` in one branch. When either is due, the fast variant (D8, the instruction is
/// complete) publishes `pc`/`base` and leaves with [`POLL_AFTER`]: the driver calls
/// [`crate::hot::service`] out of line and continues at `st.pc`. The generic variant calls it
/// through `slow!`.
macro_rules! poll_after {
    ($st:ident, $o:ident) => {
        // SAFETY: handler bodies run with the running frame's `KBASE`, and a jump lands on an
        // instruction start of its code.
        let hot = unsafe { $crate::hot::tick_loop($st.kbase, $st.pc) };
        // SAFETY: handler bodies receive the running thread in `st.th`.
        if (unsafe { (*$st.th).pending_poll() } != 0) | hot {
            ::core::hint::cold_path();
            if $o.fast() {
                // SAFETY: as above.
                unsafe { $crate::slow::publish(&*$st, $o) };
                return ::abi::Ctl::Exit($crate::slow::POLL_AFTER);
            }
            let _ = $crate::slow::slow!($st, $o, $crate::hot::service($st.th, $st.pc));
        }
    };
}

/// D8: in the fast variant, leave the body here and re-run the instruction in the generic
/// variant (no visible effect may precede this point); no-op in the generic variant. Put it
/// before anything a fast handler must not contain: an out-of-line call that takes `St` by
/// reference, a quickening miss, a warm-up counter update followed by a slow path.
macro_rules! generic {
    ($st:ident, $o:ident) => {
        if $o.fast() {
            return ::abi::Ctl::Exit($crate::slow::BAIL);
        }
    };
}

/// The taken side of a conditional jump: D4 barrier, the jump, and a D5 poll when the jump
/// goes backwards. Fetch the X word (if any) before computing the displacement.
macro_rules! branch {
    ($st:ident, $o:ident, $displacement:expr) => {{
        let displacement: isize = $displacement;
        ::abi::branch_barrier();
        // SAFETY: the verifier proved every jump lands on an instruction start (H3).
        unsafe { $st.jump(displacement) };
        if displacement < 0 {
            $crate::slow::poll_after!($st, $o);
        }
    }};
}

#[allow(
    clippy::redundant_pub_crate,
    reason = "macro_rules macros cannot be re-exported as pub; whether the lint fires on `use` items varies"
)]
pub(crate) use {branch, generic, poll, poll_after, slow, slow_opt};

/// `PyResult<bool>` at the C boundary: `True`, `False` or `ERR`.
#[inline]
pub const fn truth_to_abi(result: PyResult<bool>) -> u64 {
    match result {
        Ok(truth) => Value::from_bool(truth).to_bits(),
        Err(_) => {
            cold_path();
            Value::ERR.to_bits()
        }
    }
}

/// Raises `exc(message)` and returns `ERR`, for slow paths whose only job is to raise.
fn raise_word(rt: &mut Rt, exc: Exc, message: fmt::Arguments<'_>) -> u64 {
    to_abi(Err(rt.raise(exc, message)))
}

/// Services pending poll requests.
///
/// D5: services the poll bits that are set, in this order: a requested collection
/// (`POLL_GC`), queued weak-reference callbacks (`POLL_WEAKREF`), the collection hook
/// (`POLL_COLLECTED`), signal handlers (`POLL_SIGNAL`), an asynchronous exception
/// (`POLL_ASYNC_EXC`). Returns `NONE`, or `ERR` when a signal handler raised or an
/// asynchronous exception was delivered (callback and hook errors never propagate).
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn service_poll(th: *mut Thread) -> u64 {
    // SAFETY: caller contract; nothing else borrows the interpreter state during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    unit_to_abi(vm.service_eval_breaker())
}

/// CPython's message for exceeding the recursion limit.
pub const RECURSION_MESSAGE: &str = "maximum recursion depth exceeded";

/// Exit word of a fast handler body that bails to its generic variant (D8).
///
/// The driver re-runs the instruction from its first word. No `Value` has these bits (tag 15
/// is reserved); see also `dispatch::STEP_EXIT` (`u64::MAX`).
pub const BAIL: u64 = u64::MAX - 1;

/// Exit word of a fast handler body that completed its instruction with a poll or a hot
/// counter trip pending (D8).
///
/// `th.pc`/`th.base` are published (the instruction) and the driver calls
/// [`crate::hot::service`] with `st.pc`, then continues at `st.pc`.
pub const POLL_AFTER: u64 = u64::MAX - 2;

/// The pending stack overflow for the language of the frame that would exceed the limit.
#[cold]
pub(crate) fn frame_overflow(rt: &mut Rt, code: &crate::code::Code) -> objects::Raised {
    if code.has_flags(CodeFlags::JS) {
        crate::js_runtime::raise_stack_overflow(rt)
    } else {
        rt.raise(Exc::RecursionError, RECURSION_MESSAGE)
    }
}

/// Raises a stack overflow for `function`, whose frame would exceed the recursion limit
/// or does not fit the value stack (`ENTER`).
///
/// # Safety
/// As [`service_poll`]; `function` is an exact, live function.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn recursion_error(th: *mut Thread, function: Value) -> u64 {
    // SAFETY: caller contract.
    let (rt, function) = unsafe { (Rt::from_thread(th), crate::function::frame_function(function)) };
    to_abi(Err(frame_overflow(rt, &function.code())))
}

/// `SystemError` for a reserved opcode byte, or a `WIDE` prefix on `WIDE` (both rejected by
/// the verifier, so only corrupt or unverified code gets here).
///
/// # Safety
/// As [`service_poll`].
#[cold]
#[inline(never)]
pub unsafe extern "C" fn invalid_opcode(th: *mut Thread, byte: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    raise_word(
        rt,
        Exc::SystemError,
        format_args!("x2: invalid opcode byte {byte:#04x}"),
    )
}

//! Frame entry, jumps and returns (codegen.md §1.5.1, §1.5.5, §1.5.6): `ENTER`, `JMP`,
//! `BR_TRUE`, `BR_FALSE`, `RETURN`, `RETURN_NONE`, and the `WIDE` prefix.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{BranchSense, Ctl, FRAME_HEADER_SLOTS, FUNC_SLOT, St, Thread, Value};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{Gc, Rt, number};

use crate::code::running_code;
use crate::dispatch::{reserved, run_wide};
use crate::dunder::{self, TruthUse};
use crate::frame::{header, note_top, return_from};
use crate::hot::count_entry;
use crate::operand::Operands;
use crate::slow::{branch, generic, poll_after, recursion_error, slow, truth_to_abi};

/// `WIDE`: runs the prefixed instruction through its body with wide operands
/// ([`run_wide`]). A prefix on a prefix is invalid.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
#[inline(always)]
pub unsafe fn WIDE<O: Operands>(st: &mut St, o: O) -> Ctl {
    if O::WIDE {
        // SAFETY: handler-body contract.
        return unsafe { reserved(st, o) };
    }
    // The wide form is rare: it runs only in the generic variant (D8).
    generic!(st, o);
    // SAFETY: `st` is at a WIDE prefix; `o.start()` is its address.
    unsafe { run_wide(st, o.start()) }
}

/// `WIDE32`: runs the prefixed ABC instruction with full-width table operands.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
#[inline(always)]
pub unsafe fn WIDE32<O: Operands>(st: &mut St, o: O) -> Ctl {
    // SAFETY: same prefix handler contract as WIDE.
    unsafe { WIDE(st, o) }
}

/// `ENTER`: first instruction of every code object (F3). Checks that the frame and the next
/// frame's header fit the value stack (raising a stack overflow otherwise), raises the high-water
/// mark, and sets the non-parameter locals to `UNBOUND` (slot 0 of resumable, module and
/// class code is left alone: `clear_start` is at least 1 there). The hook point for tracing
/// and the function-entry hot counter (`hot::count_entry!`).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ENTER(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: every frame's `KBASE` belongs to its code.
    let code = unsafe { running_code(st) };
    let top = st.base.wrapping_add(code.framesize());
    // SAFETY: `st.th` is the running thread.
    let end = unsafe { (*st.th).stack_end };
    if top.wrapping_add(FRAME_HEADER_SLOTS) > end {
        // SAFETY: the running frame's header is complete even if its locals do not fit.
        let function = unsafe { header(st.base, FUNC_SLOT) };
        let _ = slow!(st, o, recursion_error(st.th, function));
        return Ctl::Raise;
    }
    // SAFETY: as above; no other reference to the thread is live in a handler.
    note_top(unsafe { &mut *st.th }, top);
    let first = st.base.wrapping_add(code.clear_start());
    for index in 0..code.nlocals().saturating_sub(code.clear_start()) {
        // Volatile stores: a plain loop becomes a `memset_pattern16` call (a stack frame and
        // a library call for a handful of slots); these stay inline, one store per local.
        // SAFETY: fixed slots lie inside the frame, which fits the stack (checked above).
        unsafe { first.add(index).write_volatile(Value::UNBOUND) };
    }
    count_entry!(st, o);
    Ctl::Next
}

/// `JMP sD`: `pc += D`; a backward jump polls (D5). Unconditional, so no branch barrier.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn JMP(st: &mut St, o: impl Operands) -> Ctl {
    let displacement = o.sd();
    // SAFETY: the verifier proved the target is an instruction start (H3).
    unsafe { st.jump(displacement) };
    if displacement < 0 {
        poll_after!(st, o);
    }
    Ctl::Next
}

/// The truth of a value decided without running anything: bools, `None`, immediate ints,
/// floats (`NaN` is true, as in CPython), exact big ints (always true: by V3 a `BIGINT` never
/// holds a value of the immediate range, so never zero), and exact containers by length
/// ([`container_truth`]). `None` means
/// "ask [`truth`] through `slow!`". Every handler that truth-tests uses this function first.
#[inline(always)]
pub(super) fn quick_truth(value: Value) -> Option<bool> {
    if value.is_bool() {
        Some(value.as_bool())
    } else if value.is_none() {
        Some(false)
    } else if value.is_int() {
        Some(value.as_int() != 0)
    } else if value.is_float() {
        Some(value.as_f64() != 0.0)
    } else if value.is_bigint() {
        Some(true)
    } else {
        container_truth(value)
    }
}

/// The truth of an exact `list`, `tuple`, `dict` or `str`: non-empty (their `__len__` cannot
/// be overridden); `None` for everything else.
#[inline(always)]
fn container_truth(value: Value) -> Option<bool> {
    if let Some(items) = Gc::<List>::exact(value) {
        Some(list::len(items) != 0)
    } else if let Some(text) = Gc::<Str>::exact(value) {
        Some(string::len(text) != 0)
    } else if let Some(items) = Gc::<Tuple>::exact(value) {
        Some(tuple::len(items) != 0)
    } else {
        Gc::<Dict>::exact(value).map(|map| dict::len(map) != 0)
    }
}

/// The body of `BR_TRUE`/`BR_FALSE`: jump by D when the truth of `R[A]` is `sense`. A Python
/// `__bool__`/`__len__` runs as a `CONT_TRUTH` frame whose continuation takes the branch
/// ([`dunder::start_truth`]).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
unsafe fn branch_on_truth(st: &mut St, o: impl Operands, sense: BranchSense) -> Ctl {
    // SAFETY: A is a register of the running frame (H3).
    let value = unsafe { st.r(o.a()) };
    let holds = if let Some(holds) = quick_truth(value) {
        holds
    } else {
        generic!(st, o);
        // SAFETY: handler-body contract; the instruction has no X word.
        if let Some(ctl) = unsafe { dunder::start_truth(st, o, value, TruthUse::Branch(sense)) } {
            return ctl;
        }
        slow!(st, o, truth(st.th, value)) == Value::TRUE
    };
    if holds == (sense == BranchSense::IfTrue) {
        branch!(st, o, o.sd());
    }
    Ctl::Next
}

/// `BR_TRUE A, sD`: jump by D when `R[A]` is true.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BR_TRUE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { branch_on_truth(st, o, BranchSense::IfTrue) }
}

/// `BR_FALSE A, sD`: jump by D when `R[A]` is false.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BR_FALSE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { branch_on_truth(st, o, BranchSense::IfFalse) }
}

/// Slow path of the truth test: `number::truthy` (`__bool__`, then `__len__`).
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published (`slow!`).
#[cold]
#[inline(never)]
pub unsafe extern "C" fn truth(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    truth_to_abi(number::truthy(rt, value))
}

/// `RETURN A`: returns `R[A]` (F4; `ENTRY` and `GEN` frames per [`return_from`]).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn RETURN(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a register of the running frame.
    let value = unsafe { st.r(o.a()) };
    // SAFETY: handler-body contract.
    unsafe { return_from(st, o, value) }
}

/// `RETURN_NONE`: returns `None`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn RETURN_NONE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { return_from(st, o, Value::NONE) }
}

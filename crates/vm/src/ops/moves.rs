//! Moves and constants (codegen.md §1.5.1): `NOP`, `MOVE`, `CLEAR`, `LOAD_CONST`,
//! `LOAD_SMALLINT`, `LOAD_NONE`, `LOAD_BOOL`. None of them can raise, so none calls a slow
//! path.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{Ctl, St, Value};

use crate::operand::Operands;

/// `NOP`: nothing.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
#[inline(always)]
#[expect(
    clippy::missing_const_for_fn,
    reason = "a const body would make every generated driver wrapper of it want `const` too"
)]
pub unsafe fn NOP(_st: &mut St, _o: impl Operands) -> Ctl {
    Ctl::Next
}

/// `MOVE A, D`: `R[A] = R[D]`, raw (the source may be `UNBOUND`).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn MOVE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A and D are registers of the running frame (H3).
    unsafe { st.w(o.a(), st.r(o.d())) };
    Ctl::Next
}

/// `CLEAR A, D`: `R[A .. A+D] = UNBOUND`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CLEAR(st: &mut St, o: impl Operands) -> Ctl {
    let first = st.base.wrapping_add(o.a());
    for index in 0..o.d() {
        // Volatile stores, as in `ENTER`: a plain loop becomes a `memset_pattern16` call (a
        // stack frame and a library call for a handful of slots).
        // SAFETY: the window lies inside the running frame (H3).
        unsafe { first.add(index).write_volatile(Value::UNBOUND) };
    }
    Ctl::Next
}

/// `LOAD_CONST A, D`: `R[A] = K[D]`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_CONST(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a register and D indexes the running code's constants (H3).
    unsafe { st.w(o.a(), st.k(o.d())) };
    Ctl::Next
}

/// `LOAD_SMALLINT A, sD`: `R[A]` = the exact int D (16 bits, 32 with `WIDE`; always
/// immediate).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_SMALLINT(st: &mut St, o: impl Operands) -> Ctl {
    let value = Value::int(o.sd() as i64).expect("a 32-bit immediate fits the immediate int range");
    // SAFETY: A is a register of the running frame.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `LOAD_NONE A`: `R[A] = None`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_NONE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a register of the running frame.
    unsafe { st.w(o.a(), Value::NONE) };
    Ctl::Next
}

/// `LOAD_BOOL A, D`: `R[A]` = `True` when D is 1, `False` when 0.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_BOOL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a register of the running frame.
    unsafe { st.w(o.a(), Value::from_bool(o.d() != 0)) };
    Ctl::Next
}

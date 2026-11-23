//! The interpreter dispatch ABI (PLAN.md §2.7): handler state, handler results, the
//! native threaded-handler signature and its table slot.
//!
//! Each opcode body is written once as `unsafe fn(st: &mut St) -> Ctl`. The `vm` crate wraps
//! every body twice: in a threaded handler that ends in `become` through
//! the dispatch table, and in an arm of the `loop { match }` driver.

#[cfg(not(target_family = "wasm"))]
use core::arch::asm;

use crate::ins::Ins;
use crate::thread::Thread;
use crate::value::Value;

/// A threaded handler: `(pc, base, kbase, dispatch, thread, ins)`.
///
/// `pc` points after the core word of `ins`. The preserve-none convention keeps all six in
/// callee-saved registers (x20–x25 on arm64), so they survive calls to ordinary functions.
/// Returns the driver's exit word.
#[cfg(not(target_family = "wasm"))]
pub type Handler = unsafe extern "rust-preserve-none" fn(
    *const Ins,
    *mut Value,
    *const Value,
    *const Entry,
    *mut Thread,
    Ins,
) -> u64;

/// One dispatch-table slot. A struct because a type alias cannot name itself.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Entry(pub Handler);

/// What a handler body tells its driver to do next.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Ctl {
    /// Fetch and run the instruction at `st.pc`. Calls and returns also end here, after
    /// updating `st.pc`, `st.base` and `st.kbase`.
    Next,
    /// An exception is pending in `th.exc`; run the unwinder.
    Raise,
    /// Leave the driver with this word.
    Exit(u64),
}

/// Interpreter state at an instruction boundary (D7). Both drivers keep it in registers.
#[derive(Clone, Copy, Debug)]
pub struct St {
    /// The word after the current core word, or after its X word once fetched.
    pub pc: *const Ins,
    /// `BASE` of the running frame: register `i` is `base[i]`.
    pub base: *mut Value,
    /// The running code's constants: `K[i]` is `kbase[i]`.
    pub kbase: *const Value,
    /// The running thread.
    pub th: *mut Thread,
    /// The current core word.
    pub ins: Ins,
}

impl St {
    /// Field A of the current instruction.
    #[inline(always)]
    pub const fn a(&self) -> usize {
        self.ins.a()
    }

    /// Field B of the current instruction.
    #[inline(always)]
    pub const fn b(&self) -> usize {
        self.ins.b()
    }

    /// Field C of the current instruction.
    #[inline(always)]
    pub const fn c(&self) -> usize {
        self.ins.c()
    }

    /// Field D of the current instruction, unsigned.
    #[inline(always)]
    pub const fn d(&self) -> usize {
        self.ins.d()
    }

    /// Field D of the current instruction, signed.
    #[inline(always)]
    pub const fn sd(&self) -> isize {
        self.ins.sd()
    }

    /// Register `i`.
    ///
    /// # Safety
    /// `i` is inside the running frame.
    #[inline(always)]
    pub const unsafe fn r(&self, i: usize) -> Value {
        // SAFETY: the caller guarantees slot `i` belongs to the running frame.
        unsafe { *self.base.add(i) }
    }

    /// Writes register `i`. Stack slots never need a GC barrier (G3).
    ///
    /// # Safety
    /// `i` is inside the running frame.
    #[inline(always)]
    pub const unsafe fn w(&self, i: usize, value: Value) {
        // SAFETY: the caller guarantees slot `i` belongs to the running frame.
        unsafe { *self.base.add(i) = value }
    }

    /// Constant `K[i]`.
    ///
    /// # Safety
    /// `i` is below the running code's constant count.
    #[inline(always)]
    pub const unsafe fn k(&self, i: usize) -> Value {
        // SAFETY: the caller guarantees `i` indexes the constant block.
        unsafe { *self.kbase.add(i) }
    }

    /// Reads the word at `pc` and steps past it: a handler's X word, or the next core word
    /// in a driver.
    ///
    /// # Safety
    /// `pc` points at a word of the running code.
    #[inline(always)]
    pub const unsafe fn fetch(&mut self) -> Ins {
        // SAFETY: the caller guarantees `pc` points into the code array, which the verifier
        // proved holds every X word and ends in a terminating instruction.
        unsafe {
            let word = *self.pc;
            self.pc = self.pc.add(1);
            word
        }
    }

    /// Moves `pc` by `displacement` words. Call after fetching any X word, so the jump is
    /// relative to the next instruction.
    ///
    /// # Safety
    /// The target is an instruction start in the running code (checked by the verifier).
    #[inline(always)]
    pub const unsafe fn jump(&mut self, displacement: isize) {
        // SAFETY: the caller guarantees the target stays inside the code array.
        self.pc = unsafe { self.pc.offset(displacement) };
    }
}

/// Stops LLVM from turning `if c { pc = target }` into a conditional select (D4).
///
/// It emits no instructions. A select makes PC depend on loaded data and serialises the
/// loop: measured 5.1 → 2.4 ns/iteration on the prototype loop. Call it on the taken side.
#[inline(always)]
pub fn branch_barrier() {
    #[cfg(not(target_family = "wasm"))]
    // SAFETY: an empty asm block that touches no memory, stack or flags has no effect.
    unsafe { asm!("", options(nomem, nostack, preserves_flags)) }
}

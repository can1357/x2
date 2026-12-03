//! Entering and leaving machine code (docs/contracts/jit-ir.md §7.4, §7.5).
//!
//! The trampoline [`x2_jit_enter`] and the common exit handler [`x2_jit_exit_handler`] are
//! hand-written per instruction set as naked functions.
//!
//! **Entry frame.** `x2_jit_enter(th, base, mcode, kbase) -> u64` (C ABI) keeps a frame
//! pointer chain, saves every callee-saved register on the native stack (arm64 x19–x28,
//! x29/x30, d8–d15; x86-64 rbp, rbx, r12–r15), where x2's conservative native-stack scan
//! finds them, and below them reserves [`SPILL_BYTES`] for the trace's spill slots. It pins
//! BASE (x19 / rbx) and TH (x20 / r12) and branches to `mcode` with sp (rsp) 16-byte aligned
//! at spill slot 0 and the argument registers unchanged.
//!
//! **Exit.** A trace leaves only through its exit stubs, which arrive in the exit handler with
//! the trace's sp (rsp) unchanged apart from the stub's own pushes. The handler stores every
//! GPR and FPR into an [`crate::exit::ExitState`] on the native stack, calls
//! [`crate::exit::x2_jit_exit`] with TH, the state, the trace id and the exit number. For a
//! loop or link poll that can resume in machine code, it drops the saved exit state and
//! jumps to the guarded entry with the same native frame. Otherwise it finds the entry
//! frame by sp arithmetic (it starts [`SPILL_BYTES`] above the spill base, so nested entries
//! need no saved-sp stack), restores the callee-saved registers and returns the exit word.

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(target_arch = "x86_64")]
mod x64;

#[cfg(target_arch = "aarch64")]
pub use arm64::{
    x2_jit_enter, x2_jit_enter_direct, x2_jit_exit_handler, x2_jit_job_ended,
    x2_jit_unsink_handler,
};
#[cfg(target_arch = "x86_64")]
pub use x64::{x2_jit_enter, x2_jit_enter_direct, x2_jit_exit_handler, x2_jit_unsink_handler};

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
compile_error!("the JIT runtime supports only aarch64 and x86-64");

/// Spill slots of one trace entry (8 bytes each); slot 0 belongs to the arm64 exit stubs.
pub const SPILL_SLOTS: usize = crate::ir::MAX_SPILL as usize + 1;
/// Bytes of the spill area below the entry frame.
pub const SPILL_BYTES: usize = SPILL_SLOTS * 8;

/// The absolute address of the common exit handler, for the literal of every trace's exit
/// stub block.
pub fn exit_handler_address() -> usize {
    (x2_jit_exit_handler as unsafe extern "C" fn()) as usize
}

/// The absolute address of the materialising call of side-trace heads whose parent exit has
/// sunk objects (`x2_jit_unsink_handler`).
pub fn unsink_handler_address() -> usize {
    (x2_jit_unsink_handler as unsafe extern "C" fn()) as usize
}

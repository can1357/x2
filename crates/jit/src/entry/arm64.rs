//! The arm64 entry trampoline and common exit handler (AAPCS64; docs/contracts/jit-ir.md
//! §7.4, §7.5).
//!
//! Entry frame, from the caller's sp `E` down: x29/x30 and x19–x28 at `E-96..E`, d8–d15 at
//! `E-160..E-96`, the spill area ([`super::SPILL_BYTES`]) at `S .. E-160`. The exit stub block of a trace
//! (`common: str lr, [sp]` + call of the handler, then the words `trace_id`, `nexits`, then
//! one `bl common` per exit) arrives with lr = the address of `trace_id` and `[S]` = the
//! address of stub `k` plus 4, so `k = ([S] - (lr + 12)) / 4`. The handler's
//! [`crate::exit::ExitState`] (512 bytes) lies at `S-512`; `gpr[31]` is `S`.

use core::arch::naked_asm;

use abi::{Thread, Value};

/// Enters the trace at `mcode` with BASE = `base` and TH = `th`; returns the word
/// [`crate::exit::x2_jit_exit`] produced for the exit the trace took.
///
/// # Safety
/// `mcode` is the entry of committed trace code that leaves only through its exit stubs;
/// `th` is the running thread and `base` the frame the trace starts in.
#[unsafe(naked)]
pub unsafe extern "C" fn x2_jit_enter(
    _th: *mut Thread,
    _base: *mut Value,
    _mcode: *const u8,
    _kbase: *const Value,
) -> u64 {
    naked_asm!(
        "stp x29, x30, [sp, #-96]!",
        "mov x29, sp",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "stp x23, x24, [sp, #48]",
        "stp x25, x26, [sp, #64]",
        "stp x27, x28, [sp, #80]",
        "stp d8, d9, [sp, #-64]!",
        "stp d10, d11, [sp, #16]",
        "stp d12, d13, [sp, #32]",
        "stp d14, d15, [sp, #48]",
        "sub sp, sp, #{spill}",
        "mov x19, x1",
        "mov x20, x0",
        "br x2",
        spill = const super::SPILL_BYTES,
    )
}

/// The direct entry of a trace from the threaded driver's anchor (docs/contracts/jit.md
/// §10.7), tail-called as a `rust-preserve-none` handler.
///
/// The handler's registers hold the claimed `vm::jit_api::EntrySlot` (x20, in place of `pc`),
/// BASE (x21), KBASE (x22), the dispatch table (x23) and `th` (x24); lr is the driver's
/// return address. The stub builds [`x2_jit_enter`]'s frame, so the exits leave it through
/// the trampoline epilogue unchanged. Its saved-register slots hold the dispatch table and
/// `th` (x23, x24), the engine's `running` cell (x27) and the driver's lr (x28), and its lr
/// slot holds the resume point. The other slots hold their registers as the driver left them:
/// `rust-preserve-none` callers keep nothing in them, but the epilogue reloads every slot, and
/// an unwritten one would hand the interpreter a stale stack word (an earlier trace's spill)
/// that stays a conservative root while nothing overwrites the register (d8-d15 above all,
/// which interpreter code never writes). The resume point lowers `running`, puts the driver's
/// lr back and jumps to `vm::jit_api::jit_resume` with the exit word in place of `pc`.
///
/// # Safety
/// Only the threaded anchor jumps here, with a slot it just claimed.
#[unsafe(naked)]
pub unsafe extern "C" fn x2_jit_enter_direct() {
    naked_asm!(
        "stp x29, x30, [sp, #-96]!",
        "mov x29, sp",
        "ldr x27, [x20, #{running}]",
        "stp x19, x20, [sp, #16]",
        "stp x21, x22, [sp, #32]",
        "stp x23, x24, [sp, #48]",
        "stp x25, x26, [sp, #64]",
        "stp x27, x30, [sp, #80]",
        "adr x16, 2f",
        "str x16, [sp, #8]",
        "stp d8, d9, [sp, #-64]!",
        "stp d10, d11, [sp, #16]",
        "stp d12, d13, [sp, #32]",
        "stp d14, d15, [sp, #48]",
        "sub sp, sp, #{spill}",
        "ldr w16, [x27]",
        "add w16, w16, #1",
        "str w16, [x27]",
        "ldr x16, [x20, #{mcode}]",
        "mov x19, x21",
        "mov x20, x24",
        // `blr`, not `br`: the epilogue's `ret` to label 2 is then predicted.
        "blr x16",
        "2:",
        "ldr w16, [x27]",
        "sub w16, w16, #1",
        "str w16, [x27]",
        "mov x30, x28",
        "mov x20, x0",
        "b {resume}",
        running = const core::mem::offset_of!(vm::jit_api::EntrySlot, running),
        mcode = const core::mem::offset_of!(vm::jit_api::EntrySlot, mcode),
        resume = sym vm::jit_api::jit_resume,
        spill = const super::SPILL_BYTES,
    )
}

/// Where a job-ending trace tail branches when its helper ended the job and left what
/// follows to the job driver (docs/contracts/jit.md §15.1): leaves the [`x2_jit_enter`]
/// frame with `EXIT_JOB_ENDED`, nothing written back.
///
/// # Safety
/// Never called from Rust: only a job-ending tail branches here, with sp at the spill base
/// of an entry frame `vm::generator::run_job_traces` made.
#[unsafe(naked)]
pub unsafe extern "C" fn x2_jit_job_ended() {
    naked_asm!(
        "add sp, sp, #{spill}",
        "ldp d10, d11, [sp, #16]",
        "ldp d12, d13, [sp, #32]",
        "ldp d14, d15, [sp, #48]",
        "ldp d8, d9, [sp], #64",
        "ldp x19, x20, [sp, #16]",
        "ldp x21, x22, [sp, #32]",
        "ldp x23, x24, [sp, #48]",
        "ldp x25, x26, [sp, #64]",
        "ldp x27, x28, [sp, #80]",
        "ldp x29, x30, [sp], #96",
        "mov x0, #{ended}",
        "ret",
        spill = const super::SPILL_BYTES,
        ended = const vm::jit_api::EXIT_JOB_ENDED,
    )
}

/// The common exit handler every trace's exit stubs reach; see the module docs.
///
/// # Safety
/// Never called from Rust: only exit stubs branch here, with the trace's registers live.
#[unsafe(naked)]
pub unsafe extern "C" fn x2_jit_exit_handler() {
    naked_asm!(
        "stp x0, x1, [sp, #-512]!",
        "stp x2, x3, [sp, #16]",
        "stp x4, x5, [sp, #32]",
        "stp x6, x7, [sp, #48]",
        "stp x8, x9, [sp, #64]",
        "stp x10, x11, [sp, #80]",
        "stp x12, x13, [sp, #96]",
        "stp x14, x15, [sp, #112]",
        "stp x16, x17, [sp, #128]",
        "stp x18, x19, [sp, #144]",
        "stp x20, x21, [sp, #160]",
        "stp x22, x23, [sp, #176]",
        "stp x24, x25, [sp, #192]",
        "stp x26, x27, [sp, #208]",
        "stp x28, x29, [sp, #224]",
        "add x9, sp, #512",
        "stp x30, x9, [sp, #240]",
        "stp d0, d1, [sp, #256]",
        "stp d2, d3, [sp, #272]",
        "stp d4, d5, [sp, #288]",
        "stp d6, d7, [sp, #304]",
        "stp d8, d9, [sp, #320]",
        "stp d10, d11, [sp, #336]",
        "stp d12, d13, [sp, #352]",
        "stp d14, d15, [sp, #368]",
        "stp d16, d17, [sp, #384]",
        "stp d18, d19, [sp, #400]",
        "stp d20, d21, [sp, #416]",
        "stp d22, d23, [sp, #432]",
        "stp d24, d25, [sp, #448]",
        "stp d26, d27, [sp, #464]",
        "stp d28, d29, [sp, #480]",
        "stp d30, d31, [sp, #496]",
        "mov x0, x20",
        "mov x1, sp",
        "ldr w2, [x30]",
        "ldr x3, [x9]",
        "sub x3, x3, x30",
        "sub x3, x3, #12",
        "lsr x3, x3, #2",
        "bl {exit}",
        "cbnz x1, 2f",
        "add sp, sp, #512",
        "add sp, sp, #{spill}",
        "ldp d10, d11, [sp, #16]",
        "ldp d12, d13, [sp, #32]",
        "ldp d14, d15, [sp, #48]",
        "ldp d8, d9, [sp], #64",
        "ldp x19, x20, [sp, #16]",
        "ldp x21, x22, [sp, #32]",
        "ldp x23, x24, [sp, #48]",
        "ldp x25, x26, [sp, #64]",
        "ldp x27, x28, [sp, #80]",
        "ldp x29, x30, [sp], #96",
        "ret",
        "2:",
        // Discard ExitState, not the trace's entry frame.
        "add sp, sp, #512",
        "ldr x19, [x20, #{base}]",
        "br x1",
        base = const core::mem::offset_of!(Thread, base),
        exit = sym crate::exit::x2_jit_exit,
        spill = const super::SPILL_BYTES,
    )
}

/// The materialising call at the start of a side trace's head whose parent exit has sunk
/// objects (`asm::arm64::head_unsink`), entered by `blr` with `x17` = `trace << 32 | exit`.
///
/// It saves every register into an [`crate::exit::ExitState`] below the spill base (as the
/// exit handler does; `gpr[31]` is the spill base), calls [`crate::exit::x2_jit_unsink`]
/// with TH, the state, the trace and the exit, and on 0 restores every register (lr: the
/// head's return point) and returns. Any other word is the parent exit's: it leaves the
/// entry frame with it like the exit handler.
///
/// # Safety
/// Never called from Rust: only side-trace heads call it, with the parent's registers live
/// and sp at the spill base.
#[unsafe(naked)]
pub unsafe extern "C" fn x2_jit_unsink_handler() {
    naked_asm!(
        "stp x0, x1, [sp, #-512]!",
        "stp x2, x3, [sp, #16]",
        "stp x4, x5, [sp, #32]",
        "stp x6, x7, [sp, #48]",
        "stp x8, x9, [sp, #64]",
        "stp x10, x11, [sp, #80]",
        "stp x12, x13, [sp, #96]",
        "stp x14, x15, [sp, #112]",
        "stp x16, x17, [sp, #128]",
        "stp x18, x19, [sp, #144]",
        "stp x20, x21, [sp, #160]",
        "stp x22, x23, [sp, #176]",
        "stp x24, x25, [sp, #192]",
        "stp x26, x27, [sp, #208]",
        "stp x28, x29, [sp, #224]",
        "add x9, sp, #512",
        "stp x30, x9, [sp, #240]",
        "stp d0, d1, [sp, #256]",
        "stp d2, d3, [sp, #272]",
        "stp d4, d5, [sp, #288]",
        "stp d6, d7, [sp, #304]",
        "stp d8, d9, [sp, #320]",
        "stp d10, d11, [sp, #336]",
        "stp d12, d13, [sp, #352]",
        "stp d14, d15, [sp, #368]",
        "stp d16, d17, [sp, #384]",
        "stp d18, d19, [sp, #400]",
        "stp d20, d21, [sp, #416]",
        "stp d22, d23, [sp, #432]",
        "stp d24, d25, [sp, #448]",
        "stp d26, d27, [sp, #464]",
        "stp d28, d29, [sp, #480]",
        "stp d30, d31, [sp, #496]",
        "mov x0, x20",
        "mov x1, sp",
        "lsr x2, x17, #32",
        "mov w3, w17",
        "bl {unsink}",
        "cbnz x0, 3f",
        "ldp d0, d1, [sp, #256]",
        "ldp d2, d3, [sp, #272]",
        "ldp d4, d5, [sp, #288]",
        "ldp d6, d7, [sp, #304]",
        "ldp d8, d9, [sp, #320]",
        "ldp d10, d11, [sp, #336]",
        "ldp d12, d13, [sp, #352]",
        "ldp d14, d15, [sp, #368]",
        "ldp d16, d17, [sp, #384]",
        "ldp d18, d19, [sp, #400]",
        "ldp d20, d21, [sp, #416]",
        "ldp d22, d23, [sp, #432]",
        "ldp d24, d25, [sp, #448]",
        "ldp d26, d27, [sp, #464]",
        "ldp d28, d29, [sp, #480]",
        "ldp d30, d31, [sp, #496]",
        "ldp x0, x1, [sp, #0]",
        "ldp x2, x3, [sp, #16]",
        "ldp x4, x5, [sp, #32]",
        "ldp x6, x7, [sp, #48]",
        "ldp x8, x9, [sp, #64]",
        "ldp x10, x11, [sp, #80]",
        "ldp x12, x13, [sp, #96]",
        "ldp x14, x15, [sp, #112]",
        "ldp x16, x17, [sp, #128]",
        "ldp x18, x19, [sp, #144]",
        "ldp x20, x21, [sp, #160]",
        "ldp x22, x23, [sp, #176]",
        "ldp x24, x25, [sp, #192]",
        "ldp x26, x27, [sp, #208]",
        "ldp x28, x29, [sp, #224]",
        "ldr x30, [sp, #240]",
        "add sp, sp, #512",
        "ret",
        "3:",
        "add sp, sp, #512",
        "add sp, sp, #{spill}",
        "ldp d10, d11, [sp, #16]",
        "ldp d12, d13, [sp, #32]",
        "ldp d14, d15, [sp, #48]",
        "ldp d8, d9, [sp], #64",
        "ldp x19, x20, [sp, #16]",
        "ldp x21, x22, [sp, #32]",
        "ldp x23, x24, [sp, #48]",
        "ldp x25, x26, [sp, #64]",
        "ldp x27, x28, [sp, #80]",
        "ldp x29, x30, [sp], #96",
        "ret",
        unsink = sym crate::exit::x2_jit_unsink,
        spill = const super::SPILL_BYTES,
    )
}

const _: () = assert!(
    super::SPILL_BYTES % 4096 == 0 && super::SPILL_BYTES <= 4095 << 12,
    "the trampoline reserves the spill area with one shifted immediate"
);

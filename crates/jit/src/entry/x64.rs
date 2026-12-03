//! The x86-64 entry trampoline and common exit handler (System V; docs/contracts/jit-ir.md
//! §7.4, §7.5).
//!
//! Entry frame, from the caller's rsp `E` (the return address at `E`) down: rbp at `E-8`
//! (rbp points there), rbx, r12, r13, r14, r15 at `E-16..E-48`, 8 bytes of padding, the spill
//! area at `S = E-2104 .. E-56` (`S` is 16-byte aligned). An exit stub arrives after pushing
//! the exit number and then the trace id, so `[rsp] = trace_id`, `[rsp+8] = k` and
//! `rsp + 16 = S`. The handler's [`crate::exit::ExitState`] (512 bytes) lies at `S-528`;
//! `gpr[4]` is `S`.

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
        "push rbp",
        "mov rbp, rsp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "sub rsp, {reserve}",
        "mov rbx, rsi",
        "mov r12, rdi",
        "jmp rdx",
        reserve = const RESERVE,
    )
}

/// The direct entry of a trace from the threaded driver's anchor (docs/contracts/jit.md
/// §10.7), tail-called as a `rust-preserve-none` handler.
///
/// The handler's registers hold the claimed `vm::jit_api::EntrySlot` (r12, in place of `pc`),
/// BASE (r13), KBASE (r14), the dispatch table (r15) and `th` (rdi); `[rsp]` is the driver's
/// return address. The stub builds [`x2_jit_enter`]'s frame (16-byte aligned spill base), so
/// the exits leave it through the trampoline epilogue unchanged. Its return address is the
/// resume point, and its saved-register slots hold the driver's return address (rbx), `th`
/// (r12), the engine's `running` cell (r13) and the dispatch table (r14). No callee-saved
/// register is saved: `rust-preserve-none` callers keep nothing in them. The resume point
/// lowers `running`, pushes the driver's return address back and jumps to
/// `vm::jit_api::jit_resume` with the exit word in place of `pc`.
///
/// # Safety
/// Only the threaded anchor jumps here, with a slot it just claimed.
#[unsafe(naked)]
pub unsafe extern "C" fn x2_jit_enter_direct() {
    naked_asm!(
        "pop rax",
        // `call` pushes the resume point as the frame's return address, so the epilogue's
        // `ret` to it is predicted.
        "call 3f",
        "2:",
        "dec dword ptr [r13]",
        "push rbx",
        "mov r15, r14",
        "mov rdi, r12",
        "mov r12, rax",
        "jmp {resume}",
        "3:",
        "push rbp",
        "mov rbp, rsp",
        "push rax",
        "push rdi",
        "mov r11, [r12 + {running}]",
        "push r11",
        "push r15",
        "push r15",
        "sub rsp, {reserve}",
        "inc dword ptr [r11]",
        "mov r11, [r12 + {mcode}]",
        "mov rbx, r13",
        "mov r12, rdi",
        "jmp r11",
        running = const core::mem::offset_of!(vm::jit_api::EntrySlot, running),
        mcode = const core::mem::offset_of!(vm::jit_api::EntrySlot, mcode),
        resume = sym vm::jit_api::jit_resume,
        reserve = const RESERVE,
    )
}

/// The common exit handler every trace's exit stubs reach; see the module docs.
///
/// # Safety
/// Never called from Rust: only exit stubs jump here, with the trace's registers live.
#[unsafe(naked)]
pub unsafe extern "C" fn x2_jit_exit_handler() {
    naked_asm!(
        "sub rsp, 512",
        "mov [rsp], rax",
        "mov [rsp + 8], rcx",
        "mov [rsp + 16], rdx",
        "mov [rsp + 24], rbx",
        "mov [rsp + 40], rbp",
        "mov [rsp + 48], rsi",
        "mov [rsp + 56], rdi",
        "mov [rsp + 64], r8",
        "mov [rsp + 72], r9",
        "mov [rsp + 80], r10",
        "mov [rsp + 88], r11",
        "mov [rsp + 96], r12",
        "mov [rsp + 104], r13",
        "mov [rsp + 112], r14",
        "mov [rsp + 120], r15",
        "lea rax, [rsp + 528]",
        "mov [rsp + 32], rax",
        "movsd qword ptr [rsp + 256], xmm0",
        "movsd qword ptr [rsp + 264], xmm1",
        "movsd qword ptr [rsp + 272], xmm2",
        "movsd qword ptr [rsp + 280], xmm3",
        "movsd qword ptr [rsp + 288], xmm4",
        "movsd qword ptr [rsp + 296], xmm5",
        "movsd qword ptr [rsp + 304], xmm6",
        "movsd qword ptr [rsp + 312], xmm7",
        "movsd qword ptr [rsp + 320], xmm8",
        "movsd qword ptr [rsp + 328], xmm9",
        "movsd qword ptr [rsp + 336], xmm10",
        "movsd qword ptr [rsp + 344], xmm11",
        "movsd qword ptr [rsp + 352], xmm12",
        "movsd qword ptr [rsp + 360], xmm13",
        "movsd qword ptr [rsp + 368], xmm14",
        "movsd qword ptr [rsp + 376], xmm15",
        "mov rdi, r12",
        "mov rsi, rsp",
        "mov edx, dword ptr [rsp + 512]",
        "mov ecx, dword ptr [rsp + 520]",
        "call {exit}",
        "test rdx, rdx",
        "jnz 2f",
        "add rsp, {reserve} + 528",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        "2:",
        // Discard ExitState and the two stub words, not the trace's entry frame.
        "add rsp, 528",
        "mov rbx, [r12 + {base}]",
        "jmp rdx",
        base = const core::mem::offset_of!(Thread, base),
        exit = sym crate::exit::x2_jit_exit,
        reserve = const RESERVE,
    )
}

/// The materialising call at the start of a side trace's head whose parent exit has sunk
/// objects (`asm::x64::head_unsink`).
///
/// It is entered by `call` after pushing the exit number and
/// then the trace id, so `[rsp] = return`, `[rsp+8] = trace_id`, `[rsp+16] = exit` and
/// `rsp + 24` is the spill base `S`.
///
/// It saves every register into an [`crate::exit::ExitState`] at `S-544` (`gpr[4]` is `S`),
/// calls [`crate::exit::x2_jit_unsink`] with TH, the state, the trace and the exit, and on 0
/// restores every register and returns, popping the two pushed words. Any other word is the
/// parent exit's: it leaves the entry frame with it like the exit handler.
///
/// # Safety
/// Never called from Rust: only side-trace heads call it, with the parent's registers live
/// and rsp at the spill base before the pushes.
#[unsafe(naked)]
pub unsafe extern "C" fn x2_jit_unsink_handler() {
    naked_asm!(
        "sub rsp, 520",
        "mov [rsp], rax",
        "mov [rsp + 8], rcx",
        "mov [rsp + 16], rdx",
        "mov [rsp + 24], rbx",
        "mov [rsp + 40], rbp",
        "mov [rsp + 48], rsi",
        "mov [rsp + 56], rdi",
        "mov [rsp + 64], r8",
        "mov [rsp + 72], r9",
        "mov [rsp + 80], r10",
        "mov [rsp + 88], r11",
        "mov [rsp + 96], r12",
        "mov [rsp + 104], r13",
        "mov [rsp + 112], r14",
        "mov [rsp + 120], r15",
        "lea rax, [rsp + 544]",
        "mov [rsp + 32], rax",
        "movsd qword ptr [rsp + 256], xmm0",
        "movsd qword ptr [rsp + 264], xmm1",
        "movsd qword ptr [rsp + 272], xmm2",
        "movsd qword ptr [rsp + 280], xmm3",
        "movsd qword ptr [rsp + 288], xmm4",
        "movsd qword ptr [rsp + 296], xmm5",
        "movsd qword ptr [rsp + 304], xmm6",
        "movsd qword ptr [rsp + 312], xmm7",
        "movsd qword ptr [rsp + 320], xmm8",
        "movsd qword ptr [rsp + 328], xmm9",
        "movsd qword ptr [rsp + 336], xmm10",
        "movsd qword ptr [rsp + 344], xmm11",
        "movsd qword ptr [rsp + 352], xmm12",
        "movsd qword ptr [rsp + 360], xmm13",
        "movsd qword ptr [rsp + 368], xmm14",
        "movsd qword ptr [rsp + 376], xmm15",
        "mov rdi, r12",
        "mov rsi, rsp",
        "mov edx, dword ptr [rsp + 528]",
        "mov ecx, dword ptr [rsp + 536]",
        "call {unsink}",
        "test rax, rax",
        "jnz 2f",
        "movsd xmm0, qword ptr [rsp + 256]",
        "movsd xmm1, qword ptr [rsp + 264]",
        "movsd xmm2, qword ptr [rsp + 272]",
        "movsd xmm3, qword ptr [rsp + 280]",
        "movsd xmm4, qword ptr [rsp + 288]",
        "movsd xmm5, qword ptr [rsp + 296]",
        "movsd xmm6, qword ptr [rsp + 304]",
        "movsd xmm7, qword ptr [rsp + 312]",
        "movsd xmm8, qword ptr [rsp + 320]",
        "movsd xmm9, qword ptr [rsp + 328]",
        "movsd xmm10, qword ptr [rsp + 336]",
        "movsd xmm11, qword ptr [rsp + 344]",
        "movsd xmm12, qword ptr [rsp + 352]",
        "movsd xmm13, qword ptr [rsp + 360]",
        "movsd xmm14, qword ptr [rsp + 368]",
        "movsd xmm15, qword ptr [rsp + 376]",
        "mov rcx, [rsp + 8]",
        "mov rdx, [rsp + 16]",
        "mov rbx, [rsp + 24]",
        "mov rbp, [rsp + 40]",
        "mov rsi, [rsp + 48]",
        "mov rdi, [rsp + 56]",
        "mov r8, [rsp + 64]",
        "mov r9, [rsp + 72]",
        "mov r10, [rsp + 80]",
        "mov r11, [rsp + 88]",
        "mov r12, [rsp + 96]",
        "mov r13, [rsp + 104]",
        "mov r14, [rsp + 112]",
        "mov r15, [rsp + 120]",
        "mov rax, [rsp]",
        "add rsp, 520",
        "ret 16",
        "2:",
        "add rsp, {reserve} + 544",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        unsink = sym crate::exit::x2_jit_unsink,
        reserve = const RESERVE,
    )
}

/// Bytes the trampolines reserve below their saved registers: the spill area and the
/// alignment word.
const RESERVE: usize = super::SPILL_BYTES + 8;

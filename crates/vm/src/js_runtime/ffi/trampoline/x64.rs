//! The x86-64 trampolines (System V on macOS and Linux, Microsoft x64 on Windows).

use core::arch::naked_asm;

use super::{CallFrame, Frame};

/// General registers that pass arguments: rdi, rsi, rdx, rcx, r8, r9 under System V, rcx, rdx,
/// r8, r9 under Microsoft x64.
pub(super) const GENERAL_REGISTERS: usize = if cfg!(windows) { 4 } else { 6 };
/// Bytes of one entry stub: three `movabs` and a `jmp`.
pub(super) const STUB_BYTES: usize = 32;

const _: () = assert!(size_of::<Frame>() <= 144, "x2_ffi_enter reserves 144 bytes");

/// An entry stub: r10 = `context`, r11 = `handler`, then a jump to `routine` through rax
/// (none of the three passes an argument of a non-variadic call). All three are volatile
/// under both ABIs, so the same stub serves System V and Microsoft x64.
pub(super) fn stub(routine: usize, handler: usize, context: usize) -> [u8; STUB_BYTES] {
    let [context, handler, routine] = [context, handler, routine].map(|word| (word as u64).to_le_bytes());
    let parts: [&[u8]; 7] = [
        &[0x49, 0xba], // movabs r10, context
        &context,
        &[0x49, 0xbb], // movabs r11, handler
        &handler,
        &[0x48, 0xb8], // movabs rax, routine
        &routine,
        &[0xff, 0xe0], // jmp rax
    ];
    let mut code = [0; STUB_BYTES];
    let mut at = 0;
    for part in parts {
        code[at..at + part.len()].copy_from_slice(part);
        at += part.len();
    }
    code
}

/// Calls `frame.target` with `frame`'s argument registers and stack words, then saves rax
/// and xmm0 in `frame`. The frame pointer arrives in rdi, System V's first argument.
///
/// # Safety
/// `frame` describes a call of `target` by its C signature.
#[cfg(not(windows))]
#[unsafe(naked)]
pub(super) unsafe extern "C" fn x2_ffi_call(_frame: *mut CallFrame) {
    naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "push rbx",
        "sub rsp, 8",
        "mov rbx, rdi",
        // Copy the stack words below rsp, rounded up to 16 bytes.
        "mov rcx, [rbx + 136]",
        "mov rsi, [rbx + 128]",
        "lea rax, [rcx + 1]",
        "shr rax, 1",
        "shl rax, 4",
        "sub rsp, rax",
        "mov rdi, rsp",
        "rep movsq",
        "movq xmm0, qword ptr [rbx + 64]",
        "movq xmm1, qword ptr [rbx + 72]",
        "movq xmm2, qword ptr [rbx + 80]",
        "movq xmm3, qword ptr [rbx + 88]",
        "movq xmm4, qword ptr [rbx + 96]",
        "movq xmm5, qword ptr [rbx + 104]",
        "movq xmm6, qword ptr [rbx + 112]",
        "movq xmm7, qword ptr [rbx + 120]",
        "mov rdi, [rbx]",
        "mov rsi, [rbx + 8]",
        "mov rdx, [rbx + 16]",
        "mov rcx, [rbx + 24]",
        "mov r8, [rbx + 32]",
        "mov r9, [rbx + 40]",
        "call qword ptr [rbx + 144]",
        "mov [rbx + 152], rax",
        "movq qword ptr [rbx + 160], xmm0",
        "lea rsp, [rbp - 8]",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

/// Calls `frame.target` with `frame`'s argument registers and stack words, and the 32 bytes of
/// shadow space and the stack arguments Microsoft x64 requires, then saves rax and xmm0 in
/// `frame`. The frame pointer arrives in rcx, Microsoft x64's first argument.
///
/// # Safety
/// `frame` describes a call of `target` by its C signature.
#[cfg(windows)]
#[unsafe(naked)]
pub(super) unsafe extern "C" fn x2_ffi_call(_frame: *mut CallFrame) {
    naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "push rbx",
        "push rsi",
        "push rdi",
        "mov rbx, rcx",
        // Reserve the shadow space and the stack words above it, 16-byte aligned (40 = 32 + 8
        // keeps rsp aligned at the call: three pushes leave it 8 mod 16).
        "mov rcx, [rbx + 136]",
        "mov rsi, [rbx + 128]",
        "lea r8, [rcx + 1]",
        "shr r8, 1",
        "shl r8, 4",
        "add r8, 40",
        "sub rsp, r8",
        // The stack arguments start above the 32-byte shadow space.
        "lea rdi, [rsp + 32]",
        "rep movsq",
        "movq xmm0, qword ptr [rbx + 64]",
        "movq xmm1, qword ptr [rbx + 72]",
        "movq xmm2, qword ptr [rbx + 80]",
        "movq xmm3, qword ptr [rbx + 88]",
        "mov rcx, [rbx]",
        "mov rdx, [rbx + 8]",
        "mov r8, [rbx + 16]",
        "mov r9, [rbx + 24]",
        "call qword ptr [rbx + 144]",
        "mov [rbx + 152], rax",
        "movq qword ptr [rbx + 160], xmm0",
        "lea rsp, [rbp - 24]",
        "pop rdi",
        "pop rsi",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

/// Where every entry stub jumps, with r10 = context and r11 = handler: saves the six
/// argument registers, xmm0–xmm7 and the caller's stack argument address in a [`Frame`] on
/// the stack, calls `handler(context, frame)`, and copies the handler result into both ABI return registers in
/// rax and xmm0.
///
/// # Safety
/// Reached only through a stub, as the C function its caller called.
#[cfg(not(windows))]
#[unsafe(naked)]
pub(super) unsafe extern "C" fn x2_ffi_enter() {
    naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "sub rsp, 144",
        "mov [rsp], rdi",
        "mov [rsp + 8], rsi",
        "mov [rsp + 16], rdx",
        "mov [rsp + 24], rcx",
        "mov [rsp + 32], r8",
        "mov [rsp + 40], r9",
        "mov qword ptr [rsp + 48], 0",
        "mov qword ptr [rsp + 56], 0",
        "movq qword ptr [rsp + 64], xmm0",
        "movq qword ptr [rsp + 72], xmm1",
        "movq qword ptr [rsp + 80], xmm2",
        "movq qword ptr [rsp + 88], xmm3",
        "movq qword ptr [rsp + 96], xmm4",
        "movq qword ptr [rsp + 104], xmm5",
        "movq qword ptr [rsp + 112], xmm6",
        "movq qword ptr [rsp + 120], xmm7",
        // The caller's stack arguments start above its return address.
        "lea rax, [rbp + 16]",
        "mov [rsp + 128], rax",
        "mov rdi, r10",
        "mov rsi, rsp",
        "call r11",
        "movq xmm0, rax",
        "leave",
        "ret",
    )
}

/// Where every entry stub jumps, with r10 = context and r11 = handler: saves the four
/// argument registers, xmm0–xmm3, the four unused register slots and the caller's stack
/// argument address in a [`Frame`] on the stack, calls `handler(context, frame)` with
/// Microsoft x64's shadow space reserved, and copies the handler result into both ABI return
/// registers in rax and xmm0. Callee-saved registers are never written.
///
/// # Safety
/// Reached only through a stub, as the C function its caller called.
#[cfg(windows)]
#[unsafe(naked)]
pub(super) unsafe extern "C" fn x2_ffi_enter() {
    naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        // 32 bytes of shadow space for the handler, then the 144-byte Frame: rsp stays
        // 16-byte aligned at the call (32 + 144 is a multiple of 16).
        "sub rsp, 176",
        "mov [rsp + 32], rcx",
        "mov [rsp + 40], rdx",
        "mov [rsp + 48], r8",
        "mov [rsp + 56], r9",
        "mov qword ptr [rsp + 64], 0",
        "mov qword ptr [rsp + 72], 0",
        "mov qword ptr [rsp + 80], 0",
        "mov qword ptr [rsp + 88], 0",
        "movq qword ptr [rsp + 96], xmm0",
        "movq qword ptr [rsp + 104], xmm1",
        "movq qword ptr [rsp + 112], xmm2",
        "movq qword ptr [rsp + 120], xmm3",
        "mov qword ptr [rsp + 128], 0",
        "mov qword ptr [rsp + 136], 0",
        "mov qword ptr [rsp + 144], 0",
        "mov qword ptr [rsp + 152], 0",
        // The caller's stack arguments start above its return address and 32-byte shadow space.
        "lea rax, [rbp + 48]",
        "mov [rsp + 160], rax",
        "mov rcx, r10",
        "lea rdx, [rsp + 32]",
        "call r11",
        "movq xmm0, rax",
        "leave",
        "ret",
    )
}

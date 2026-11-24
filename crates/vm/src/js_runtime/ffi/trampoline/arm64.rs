//! The arm64 trampolines (AAPCS64 on Linux and Windows; on Apple the caller lays out the
//! packed stack arguments). x18 is the platform register on Windows and is never touched:
//! the stubs use x9/x16/x17 and `x2_ffi_call` saves x19, each scratch or saved under every
//! arm64 ABI.

use core::arch::naked_asm;

use super::{CallFrame, Frame};

/// General registers that pass arguments (x0–x7).
pub(super) const GENERAL_REGISTERS: usize = 8;
/// Bytes of one entry stub: four instructions, then the routine, handler and context words.
pub(super) const STUB_BYTES: usize = 40;

const _: () = assert!(size_of::<Frame>() <= 144, "x2_ffi_enter reserves 144 bytes");

/// `ldr x<rt>, <pc + offset>` (LDR literal, 64-bit).
const fn ldr_literal(rt: u32, offset: u32) -> u32 {
    0x5800_0000 | ((offset / 4) << 5) | rt
}

/// `br x<rn>`.
const fn br(rn: u32) -> u32 {
    0xd61f_0000 | (rn << 5)
}

/// An entry stub: x16 = `handler`, x17 = `context`, then a branch to `routine` through x9
/// (all three are scratch at a C function's entry).
pub(super) fn stub(routine: usize, handler: usize, context: usize) -> [u8; STUB_BYTES] {
    let instructions = [ldr_literal(9, 16), ldr_literal(16, 20), ldr_literal(17, 24), br(9)];
    let mut code = [0; STUB_BYTES];
    let (text, data) = code.split_at_mut(16);
    for (slot, word) in text.as_chunks_mut::<4>().0.iter_mut().zip(instructions) {
        *slot = word.to_le_bytes();
    }
    for (slot, word) in data.as_chunks_mut::<8>().0.iter_mut().zip([routine, handler, context]) {
        *slot = (word as u64).to_le_bytes();
    }
    code
}

/// Calls `frame.target` with `frame`'s argument registers and stack words, then saves x0 and
/// d0 in `frame`.
///
/// # Safety
/// `frame` describes a call of `target` by its C signature.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn x2_ffi_call(_frame: *mut CallFrame) {
    naked_asm!(
        "stp x29, x30, [sp, #-32]!",
        "mov x29, sp",
        "str x19, [sp, #16]",
        "mov x19, x0",
        // Copy the stack words below sp, rounded up to 16 bytes.
        "ldr x9, [x19, #136]",
        "ldr x10, [x19, #128]",
        "add x11, x9, #1",
        "lsr x11, x11, #1",
        "mov x12, sp",
        "sub x12, x12, x11, lsl #4",
        "mov sp, x12",
        "cbz x9, 3f",
        "2:",
        "ldr x13, [x10], #8",
        "str x13, [x12], #8",
        "subs x9, x9, #1",
        "b.ne 2b",
        "3:",
        "ldp x0, x1, [x19]",
        "ldp x2, x3, [x19, #16]",
        "ldp x4, x5, [x19, #32]",
        "ldp x6, x7, [x19, #48]",
        "ldp d0, d1, [x19, #64]",
        "ldp d2, d3, [x19, #80]",
        "ldp d4, d5, [x19, #96]",
        "ldp d6, d7, [x19, #112]",
        "ldr x16, [x19, #144]",
        "blr x16",
        "str x0, [x19, #152]",
        "str d0, [x19, #160]",
        "mov sp, x29",
        "ldr x19, [sp, #16]",
        "ldp x29, x30, [sp], #32",
        "ret",
    )
}

/// Where every entry stub jumps, with x16 = handler and x17 = context: saves x0–x7, d0–d7
/// and the caller's stack argument address in a [`Frame`] on the stack, calls
/// `handler(context, frame)`, and copies the handler result into both ABI return registers in x0 and d0.
///
/// # Safety
/// Reached only through a stub, as the C function its caller called.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn x2_ffi_enter() {
    naked_asm!(
        "stp x29, x30, [sp, #-16]!",
        "mov x29, sp",
        "sub sp, sp, #144",
        "stp x0, x1, [sp]",
        "stp x2, x3, [sp, #16]",
        "stp x4, x5, [sp, #32]",
        "stp x6, x7, [sp, #48]",
        "stp d0, d1, [sp, #64]",
        "stp d2, d3, [sp, #80]",
        "stp d4, d5, [sp, #96]",
        "stp d6, d7, [sp, #112]",
        // The caller's stack arguments start at its sp.
        "add x9, x29, #16",
        "str x9, [sp, #128]",
        "mov x0, x17",
        "mov x1, sp",
        "blr x16",
        "fmov d0, x0",
        "mov sp, x29",
        "ldp x29, x30, [sp], #16",
        "ret",
    )
}

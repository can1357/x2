//! Machine-code trampolines between x2 and C for `bun:ffi` (ADR 0198); no C is compiled.
//!
//! - **Out.** [`call`] calls a C function of a declared [`Signature`] with argument slots
//!   ([`super::convert::write_slot`]): [`Placer`] assigns each argument a register or a stack
//!   offset, and `x2_ffi_call` loads them, calls, and saves both result registers.
//! - **In.** [`stubs`] writes entry stubs for C code to call (a `JSCallback`'s function
//!   pointer) or compiled x2 code (a symbol's typed entry): each loads its [`Handler`] and
//!   context and jumps to `x2_ffi_enter`, which saves the argument registers in a [`Frame`],
//!   calls `handler(context, frame)` and copies the result bits into both ABI return registers.
//!
//! Arguments follow the platform's C convention: integers, booleans and pointers in the next
//! general register (x0–x7; rdi, rsi, rdx, rcx, r8, r9 on System V, rcx, rdx, r8, r9 under
//! Microsoft x64), `f32`/`f64` in the next vector register (v0–v7; xmm0–xmm7, or xmm0–xmm3
//! under Microsoft x64). System V and AAPCS64 count the two register files on their own;
//! Microsoft x64 numbers the argument's position once and uses the general or the vector
//! register of that position. The rest go on the stack in argument order, in 8-byte slots
//! except on Apple arm64, which packs them at their natural size and alignment. A register or
//! slot defines only the low bits of a narrow integer or `bool`, so values read back are first
//! [`normalize`]d.

use std::ffi::c_void;
use std::io;

use super::convert;
use super::types::{FfiType, Signature};

#[cfg(target_arch = "aarch64")]
mod arm64;
#[cfg(target_arch = "x86_64")]
mod x64;

#[cfg(target_arch = "aarch64")]
use arm64::{GENERAL_REGISTERS, STUB_BYTES, x2_ffi_call, x2_ffi_enter, stub};
#[cfg(target_arch = "x86_64")]
use x64::{GENERAL_REGISTERS, STUB_BYTES, x2_ffi_call, x2_ffi_enter, stub};

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
compile_error!("bun:ffi's trampolines support only aarch64 and x86-64");

/// Vector registers that pass arguments: v0–v7 (xmm0–xmm7), or xmm0–xmm3 under Microsoft x64,
/// which passes only its first four argument positions in registers.
const VECTOR_REGISTERS: usize = if cfg!(all(target_arch = "x86_64", windows)) { 4 } else { 8 };

/// Whether an argument's position is numbered across the general and vector register files
/// together (Microsoft x64) rather than each file counted on its own (System V, AAPCS64).
const SHARED_REGISTER_POSITIONS: bool = cfg!(all(target_arch = "x86_64", windows));

/// Boxed typed entries reserve the first general register for the thread.
pub(super) const BOXED_ARGUMENTS: usize = GENERAL_REGISTERS - 1;

/// Whether the native ABI passes the entire signature in registers.
pub(super) fn register_only(args: &[FfiType]) -> bool {
    let mut placer = Placer::default();
    args.iter().all(|&ty| !matches!(placer.place(ty), Place::Stack { .. }))
}

/// What a stub calls: `context` is the stub's own, `frame` its caller's registers.
pub(super) type Handler = unsafe extern "C" fn(context: *const c_void, frame: *const Frame) -> u64;

/// Where one argument of a C call lives.
#[derive(Clone, Copy)]
enum Place {
    General(usize),
    Vector(usize),
    /// `size` bytes at `offset` in the stack argument area.
    Stack { offset: usize, size: usize },
}

/// Assigns the arguments of one call their [`Place`]s, in order.
#[derive(Default)]
struct Placer {
    general: usize,
    vector: usize,
    /// Bytes of the stack argument area so far.
    stack: usize,
}

impl Placer {
    fn place(&mut self, ty: FfiType) -> Place {
        let float = matches!(ty, FfiType::F32 | FfiType::F64);
        if SHARED_REGISTER_POSITIONS {
            // Microsoft x64 numbers the Nth argument's position once: it uses either the Nth
            // general register or the Nth vector register, so both files advance together.
            if self.general < GENERAL_REGISTERS {
                let position = self.general;
                self.general += 1;
                return if float { Place::Vector(position) } else { Place::General(position) };
            }
        } else if float {
            if self.vector < VECTOR_REGISTERS {
                self.vector += 1;
                return Place::Vector(self.vector - 1);
            }
        } else if self.general < GENERAL_REGISTERS {
            self.general += 1;
            return Place::General(self.general - 1);
        }
        let size = stack_size(ty);
        let offset = self.stack.next_multiple_of(size);
        self.stack = offset + size;
        Place::Stack { offset, size }
    }
}

/// The bytes a stack argument of `ty` takes: its natural size on Apple arm64, else a slot.
const fn stack_size(ty: FfiType) -> usize {
    if !cfg!(all(target_arch = "aarch64", target_vendor = "apple")) {
        return 8;
    }
    value_size(ty)
}

/// The initialized bytes of a scalar in its stack slot, excluding ABI padding.
const fn value_size(ty: FfiType) -> usize {
    match ty {
        FfiType::Char | FfiType::I8 | FfiType::U8 | FfiType::Bool => 1,
        FfiType::I16 | FfiType::U16 => 2,
        FfiType::I32 | FfiType::U32 | FfiType::F32 => 4,
        _ => 8,
    }
}

/// `raw` with only the bits a `ty` value defines, as the slot [`super::convert`] reads: a
/// narrow integer sign- or zero-extended, a `bool` 0 or 1, an `f32` its 32 bits.
fn normalize(ty: FfiType, raw: u64) -> u64 {
    match ty {
        FfiType::Char | FfiType::I8 | FfiType::U8 | FfiType::I16 | FfiType::U16 | FfiType::I32 | FfiType::U32 => {
            convert::narrow(ty, raw)
        }
        FfiType::Bool => u64::from(raw as u8 != 0),
        FfiType::F32 => u64::from(raw as u32),
        FfiType::Void => 0,
        _ => raw,
    }
}

/// The registers and stack words of an outgoing call, and its result registers. The field
/// offsets are `x2_ffi_call`'s.
#[repr(C)]
struct CallFrame {
    general: [u64; 8],
    vector: [u64; 8],
    stack: *const u64,
    stack_words: usize,
    target: usize,
    int_result: u64,
    float_result: u64,
}

const _: () = {
    assert!(core::mem::offset_of!(CallFrame, vector) == 64);
    assert!(core::mem::offset_of!(CallFrame, stack) == 128);
    assert!(core::mem::offset_of!(CallFrame, stack_words) == 136);
    assert!(core::mem::offset_of!(CallFrame, target) == 144);
    assert!(core::mem::offset_of!(CallFrame, int_result) == 152);
    assert!(core::mem::offset_of!(CallFrame, float_result) == 160);
};

/// Calls `target` with `slots`, one per argument of `signature`; the result slot.
///
/// # Safety
/// `target` is a C function taking `signature.args` and returning `signature.returns`.
pub(super) unsafe fn call(target: usize, signature: &Signature, slots: &[u64]) -> u64 {
    let mut stack = [0_u64; Signature::MAX_ARGUMENTS];
    let mut frame = CallFrame {
        general: [0; 8],
        vector: [0; 8],
        stack: core::ptr::null(),
        stack_words: 0,
        target,
        int_result: 0,
        float_result: 0,
    };
    let mut placer = Placer::default();
    for (&ty, &slot) in signature.args.iter().zip(slots) {
        match placer.place(ty) {
            Place::General(index) => frame.general[index] = slot,
            Place::Vector(index) => frame.vector[index] = slot,
            Place::Stack { offset, size } => {
                // Aligned to its size, an argument never straddles two words.
                let bits = if size == 8 { slot } else { slot & ((1 << (size * 8)) - 1) };
                stack[offset / 8] |= bits << (offset % 8 * 8);
            }
        }
    }
    frame.stack = stack.as_ptr();
    frame.stack_words = placer.stack.div_ceil(8);
    // SAFETY: the frame describes a call of `target` by its C signature (the caller's
    // guarantee); `stack` outlives the call.
    unsafe { x2_ffi_call(&raw mut frame) };
    match signature.returns {
        FfiType::F32 | FfiType::F64 => normalize(signature.returns, frame.float_result),
        returns => normalize(returns, frame.int_result),
    }
}

/// The registers a stub's caller passed, as `x2_ffi_enter` saved them. The field offsets are `x2_ffi_enter`'s.
#[repr(C)]
pub(super) struct Frame {
    general: [u64; 8],
    vector: [u64; 8],
    /// The caller's stack arguments.
    stack: *const u8,
}

const _: () = {
    assert!(core::mem::offset_of!(Frame, vector) == 64);
    assert!(core::mem::offset_of!(Frame, stack) == 128);
};

impl Frame {
    /// Reads the arguments of a call by a C function taking `args` into `slots`, normalized.
    ///
    /// # Safety
    /// The stub's caller called it as a C function taking `args`.
    pub(super) unsafe fn arguments(&self, args: &[FfiType], slots: &mut [u64]) {
        let mut placer = Placer::default();
        for (&ty, slot) in args.iter().zip(slots) {
            let raw = match placer.place(ty) {
                Place::General(index) => self.general[index],
                Place::Vector(index) => self.vector[index],
                // SAFETY: the caller passed this argument at `offset` in its stack area.
                Place::Stack { offset, .. } => unsafe {
                    let at = self.stack.add(offset);
                    match value_size(ty) {
                        1 => u64::from(at.read()),
                        2 => u64::from(at.cast::<u16>().read_unaligned()),
                        4 => u64::from(at.cast::<u32>().read_unaligned()),
                        _ => at.cast::<u64>().read_unaligned(),
                    }
                },
            };
            *slot = normalize(ty, raw);
        }
    }

    /// Registers holding the thread and boxed arguments of a typed entry.
    pub(super) fn general(&self) -> &[u64] {
        &self.general[..GENERAL_REGISTERS]
    }

}

/// Writes one entry stub per `(handler, context)` into one executable mapping that is never
/// freed (C code and compiled code keep the addresses); the stubs' addresses.
///
/// # Errors
/// Mapping or protecting the code pages failed.
pub(super) fn stubs(entries: &[(Handler, *const c_void)]) -> io::Result<Vec<usize>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let len = entries.len() * STUB_BYTES;
    let base = pal::memory::allocate_code(len)?;
    // SAFETY: `allocate_code` maps `len` fresh writable bytes for this thread.
    let code = unsafe { core::slice::from_raw_parts_mut(base.as_ptr(), len) };
    let enter = (x2_ffi_enter as *const ()).addr();
    for (chunk, &(handler, context)) in code.as_chunks_mut::<STUB_BYTES>().0.iter_mut().zip(entries) {
        *chunk = stub(enter, handler as usize, context.addr());
    }
    // SAFETY: the mapping is this thread's, written in full above.
    if let Err(error) = unsafe { pal::memory::seal_code(base, len, len) } {
        // SAFETY: nothing has seen the stubs.
        let _ = unsafe { pal::memory::release(base, len) };
        return Err(error);
    }
    Ok((0..entries.len()).map(|index| base.addr().get() + index * STUB_BYTES).collect())
}

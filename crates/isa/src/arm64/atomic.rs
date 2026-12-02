//! Encodings for acquire/release and exclusive integer buffer accesses.

use super::{EmitError, Gpr};

/// The operation selected by an acquire-release LSE read-modify-write instruction.
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum LseOp {
    /// Add the source to memory.
    Add = 0,
    /// Clear the source bits from memory.
    Clear = 1,
    /// Toggle the source bits in memory.
    Xor = 2,
    /// Set the source bits in memory.
    Set = 3,
    /// Exchange memory and the source value.
    Swap = 8,
}

/// The width and base shared by all these forms. `shift` is log2(bytes).
const fn address(shift: u32, base: Gpr) -> Result<u32, EmitError> {
    if shift > 3 {
        return Err(EmitError::Immediate);
    }
    let base = tri!(base.code_sp());
    Ok((shift << 30) | (base << 5))
}

/// Acquire load (`LDAR`, `LDARB`, `LDARH`).
pub const fn acquire_load(shift: u32, dst: Gpr, base: Gpr) -> Result<u32, EmitError> {
    Ok(0x08df_fc00 | tri!(address(shift, base)) | tri!(dst.code_zr()))
}

/// Release store (`STLR`, `STLRB`, `STLRH`).
pub const fn release_store(shift: u32, src: Gpr, base: Gpr) -> Result<u32, EmitError> {
    Ok(0x089f_fc00 | tri!(address(shift, base)) | tri!(src.code_zr()))
}

/// Acquire exclusive load (`LDAXR`).
pub const fn acquire_exclusive(shift: u32, dst: Gpr, base: Gpr) -> Result<u32, EmitError> {
    Ok(0x085f_fc00 | tri!(address(shift, base)) | tri!(dst.code_zr()))
}

/// Release exclusive store (`STLXR`); writes nonzero to `status` on failure.
pub const fn release_exclusive(shift: u32, status: Gpr, src: Gpr, base: Gpr) -> Result<u32, EmitError> {
    let status = tri!(status.code_zr());
    let src = tri!(src.code_zr());
    let addr = tri!(address(shift, base));
    if status == src || status == (addr >> 5) & 31 {
        return Err(EmitError::Register);
    }
    Ok(0x0800_fc00 | addr | (status << 16) | src)
}

/// Clear the local exclusive reservation (`CLREX`).
pub const fn clear_exclusive() -> u32 {
    0xd503_3f5f
}

/// Acquire-release LSE read-modify-write; `dst` must not discard the old value, because
/// a zero-register destination would drop acquire ordering.
pub const fn lse_rmw(op: LseOp, shift: u32, dst: Gpr, src: Gpr, base: Gpr) -> Result<u32, EmitError> {
    let dst = tri!(dst.code_zr());
    if dst == 31 {
        return Err(EmitError::Register);
    }
    let src = tri!(src.code_zr());
    Ok(0x38e0_0000 | tri!(address(shift, base)) | (src << 16) | ((op as u32) << 12) | dst)
}

/// Acquire-release LSE compare-and-exchange; `expected` becomes the old value.
pub const fn lse_cas(shift: u32, expected: Gpr, src: Gpr, base: Gpr) -> Result<u32, EmitError> {
    let expected = tri!(expected.code_zr());
    Ok(0x08e0_fc00 | tri!(address(shift, base)) | (expected << 16) | tri!(src.code_zr()))
}

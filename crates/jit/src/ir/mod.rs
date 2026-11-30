//! The trace IR (`docs/contracts/jit-ir.md`): instructions, references, types, the buffer that
//! holds a trace's IR and snapshots, its text form, a verifier and a reference interpreter.

pub mod buf;
pub mod call;
pub mod dump;
pub mod field;
pub mod inherit;
pub mod interp;
pub mod nan;
pub mod ops;
pub mod parse;
pub mod snap;
pub mod sunk;
pub mod types;
pub mod verify;

use core::hint::cold_path;

pub use buf::{CounterBound, IrBuf, IrError, RangeBound};
pub use call::{ArgKind, CallId, CallInfo, Effects, RetAbi};
pub use field::{Field, FieldKind};
pub use ops::{IrOp, OpClass, OpInfo, Operand};
pub use snap::{FrameData, SNAP_SYNC, SnapEntry, SnapShot, StoreTarget};
pub use types::IrType;

/// The bias of IR references: instructions are at and above it, constants below.
pub const REF_BIAS: u16 = 0x8000;

/// A biased IR reference (jit-ir.md §1).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
#[repr(transparent)]
pub struct IrRef(pub u16);

impl IrRef {
    /// "No operand".
    pub const NONE_OPERAND: Self = Self(0);
    /// The fixed constant `None`.
    pub const NONE: Self = Self(REF_BIAS - 1);
    /// The fixed constant `False`.
    pub const FALSE: Self = Self(REF_BIAS - 2);
    /// The fixed constant `True`.
    pub const TRUE: Self = Self(REF_BIAS - 3);
    /// The `BASE` instruction.
    pub const BASE: Self = Self(REF_BIAS);
    /// The `TH` instruction.
    pub const TH: Self = Self(REF_BIAS + 1);
    /// The first recorded instruction.
    pub const FIRST: Self = Self(REF_BIAS + 2);

    /// True for constant references (below the bias).
    #[inline]
    pub const fn is_const(self) -> bool {
        self.0 < REF_BIAS
    }

    /// The instruction number shown in dumps (`ref - REF_BIAS`), for instruction refs.
    #[inline]
    pub const fn ins_number(self) -> u16 {
        self.0.wrapping_sub(REF_BIAS)
    }

    /// The constant number shown in dumps (`REF_BIAS - ref`), for constant refs.
    #[inline]
    pub const fn const_number(self) -> u16 {
        REF_BIAS.wrapping_sub(self.0)
    }
}

/// `r` value: no register.
pub const RID_NONE: u8 = 0x80;
/// `r` value: a sunk store or allocation.
pub const RID_SINK: u8 = 0x81;
/// `r` value: a sunk allocation materialised by exits.
pub const RID_SUNK: u8 = 0x82;

/// One IR instruction or constant slot: 64 bits (jit-ir.md §1).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(C)]
pub struct IrIns {
    /// Operand 1.
    pub op1: u16,
    /// Operand 2.
    pub op2: u16,
    /// Result type and flags.
    pub t: IrType,
    /// Opcode byte ([`IrOp`]).
    pub o: u8,
    /// CSE chain link; after assembly the register (low byte) and spill slot (high byte).
    pub prev: u16,
}

const _: () = assert!(size_of::<IrIns>() == 8);

impl IrIns {
    /// An instruction with no chain link.
    pub const fn new(op: IrOp, t: IrType, op1: u16, op2: u16) -> Self {
        Self {
            op1,
            op2,
            t,
            o: op as u8,
            prev: 0,
        }
    }

    /// The opcode; `NOP` for a byte that is not an opcode (payload slots, corrupt IR).
    pub const fn op(self) -> IrOp {
        if let Some(op) = IrOp::from_u8(self.o) {
            op
        } else {
            cold_path();
            IrOp::NOP
        }
    }

    /// The slot as 64 raw bits (`op1` lowest).
    pub const fn to_bits(self) -> u64 {
        self.op1 as u64
            | ((self.op2 as u64) << 16)
            | ((self.t.0 as u64) << 32)
            | ((self.o as u64) << 40)
            | ((self.prev as u64) << 48)
    }

    /// The slot holding 64 raw bits (a constant's payload slot).
    pub const fn from_bits(bits: u64) -> Self {
        Self {
            op1: bits as u16,
            op2: (bits >> 16) as u16,
            t: IrType((bits >> 32) as u8),
            o: (bits >> 40) as u8,
            prev: (bits >> 48) as u16,
        }
    }

    /// The register assigned by the assembler (`RID_*` markers included).
    pub const fn r(self) -> u8 {
        self.prev as u8
    }

    /// The spill slot assigned by the assembler (0 = none).
    pub const fn s(self) -> u8 {
        (self.prev >> 8) as u8
    }

    /// Stores the register and spill slot (after assembly).
    pub const fn set_regsp(&mut self, r: u8, s: u8) {
        self.prev = r as u16 | ((s as u16) << 8);
    }

    /// Operand 1 as a reference.
    pub const fn ref1(self) -> IrRef {
        IrRef(self.op1)
    }

    /// Operand 2 as a reference.
    pub const fn ref2(self) -> IrRef {
        IrRef(self.op2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ins_bits_round_trip() {
        let mut ins = IrIns::new(IrOp::ADDOV, IrType::INT.guarded(), 0x8003, 0x7ffc);
        ins.prev = 0x1234;
        assert_eq!(IrIns::from_bits(ins.to_bits()), ins);
        assert_eq!(ins.op(), IrOp::ADDOV);
        ins.set_regsp(5, 3);
        assert_eq!((ins.r(), ins.s()), (5, 3));
        assert_eq!(IrIns::from_bits(u64::MAX).op(), IrOp::NOP);
    }

    #[test]
    fn fixed_refs() {
        assert!(IrRef::NONE.is_const() && !IrRef::BASE.is_const());
        assert_eq!(IrRef::NONE.const_number(), 1);
        assert_eq!(IrRef::TRUE.const_number(), 3);
        assert_eq!(IrRef::FIRST.ins_number(), 2);
    }
}

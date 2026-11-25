//! Instruction words (PLAN.md §2.6, report 08 §4.1).
//!
//! ```text
//! ABC  op | A << 8 | C << 16 | B << 24     A, B, C: 8 bits
//! AD   op | A << 8 | D << 16               D: 16 bits; AJ = AD with signed D
//! X    raw u32 payload of the previous instruction
//! ```
//!
//! `WIDE` (opcode 0) prefixes one core word and supplies the high bits of its operands:
//! for ABC, `A = Alo | Ahi << 8` and likewise B and C (16 bits each); for AD,
//! `A = Alo | Ahi << 8` and `D = Dlo | Dhi << 16` (32 bits, sign-extended from bit 31 when
//! signed). `WIDE32` uses the ABC prefix layout followed by a raw word carrying the top
//! 16 bits of B in its low half and of C in its high half. A stays 16 bits. X words are
//! never widened.

use crate::opcodes::{Op, Operands};

/// One 32-bit code word: a core instruction or an X payload.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Ins(u32);

impl Ins {
    const A_SHIFT: u32 = 8;
    const C_SHIFT: u32 = 16;
    const B_SHIFT: u32 = 24;
    const D_SHIFT: u32 = 16;
    const OP_MASK: u32 = 0xff;
    const BYTE_MASK: u32 = 0xff;

    const fn pack_abc(op: u8, a: u8, b: u8, c: u8) -> Self {
        Self(
            (op as u32)
                | ((a as u32) << Self::A_SHIFT)
                | ((c as u32) << Self::C_SHIFT)
                | ((b as u32) << Self::B_SHIFT),
        )
    }

    const fn pack_ad(op: u8, a: u8, d: u16) -> Self {
        Self((op as u32) | ((a as u32) << Self::A_SHIFT) | ((d as u32) << Self::D_SHIFT))
    }

    const fn is_abc(op: Op) -> bool {
        matches!(op.info().operands, Operands::Abc { .. })
    }

    const fn has_signed_d(op: Op) -> bool {
        match op.info().operands {
            Operands::Ad { d, .. } => d.is_signed(),
            Operands::Abc { .. } => false,
        }
    }

    // ── encoding ───────────────────────────────────────────────────────────────────

    /// An ABC instruction.
    #[inline]
    pub const fn abc(op: Op, a: u8, b: u8, c: u8) -> Self {
        debug_assert!(Self::is_abc(op), "Ins::abc with an AD opcode");
        Self::pack_abc(op as u8, a, b, c)
    }

    /// An AD instruction with unsigned D.
    #[inline]
    pub const fn ad(op: Op, a: u8, d: u16) -> Self {
        debug_assert!(!Self::is_abc(op), "Ins::ad with an ABC opcode");
        Self::pack_ad(op as u8, a, d)
    }

    /// An AD instruction with signed D: a jump displacement or signed immediate.
    #[inline]
    pub const fn aj(op: Op, a: u8, j: i16) -> Self {
        debug_assert!(Self::has_signed_d(op), "Ins::aj with an unsigned-D opcode");
        Self::pack_ad(op as u8, a, j as u16)
    }

    /// `WIDE` prefix plus core word for an ABC instruction with 16-bit operands.
    #[inline]
    pub const fn wide_abc(op: Op, a: u16, b: u16, c: u16) -> [Self; 2] {
        debug_assert!(Self::is_abc(op), "Ins::wide_abc with an AD opcode");
        [
            Self::pack_abc(
                Op::WIDE as u8,
                (a >> 8) as u8,
                (b >> 8) as u8,
                (c >> 8) as u8,
            ),
            Self::pack_abc(op as u8, a as u8, b as u8, c as u8),
        ]
    }

    /// `WIDE32` prefix, extension and core word for 32-bit B and C of an ABC instruction.
    ///
    /// The verifier requires at least one table index to exceed 16 bits; other operands
    /// must still fit the ordinary `WIDE` form.
    #[inline]
    pub const fn wide32_abc(op: Op, a: u16, b: u32, c: u32) -> [Self; 3] {
        let [prefix, core] = Self::wide_abc(op, a, b as u16, c as u16);
        [prefix.with_op(Op::WIDE32), Self::x((b >> 16) | (c & 0xffff_0000)), core]
    }

    /// `WIDE` prefix plus core word for an AD instruction with 16-bit A and 32-bit D.
    #[inline]
    pub const fn wide_ad(op: Op, a: u16, d: u32) -> [Self; 2] {
        debug_assert!(!Self::is_abc(op), "Ins::wide_ad with an ABC opcode");
        [
            Self::pack_ad(Op::WIDE as u8, (a >> 8) as u8, (d >> 16) as u16),
            Self::pack_ad(op as u8, a as u8, d as u16),
        ]
    }

    /// `WIDE` prefix plus core word for an AD instruction with 16-bit A and signed 32-bit D.
    #[inline]
    pub const fn wide_aj(op: Op, a: u16, j: i32) -> [Self; 2] {
        debug_assert!(
            Self::has_signed_d(op),
            "Ins::wide_aj with an unsigned-D opcode"
        );
        Self::wide_ad(op, a, j as u32)
    }

    /// An X payload word holding `payload` (site index, count, flags, name or constant).
    #[inline(always)]
    pub const fn x(payload: u32) -> Self {
        Self(payload)
    }

    /// An X payload word holding a signed 32-bit jump displacement.
    #[inline(always)]
    pub const fn x_jump(displacement: i32) -> Self {
        Self(displacement as u32)
    }

    /// Reinterprets a raw code word.
    #[inline(always)]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// The raw code word; for an X word, its unsigned payload.
    #[inline(always)]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// The same instruction with another opcode byte. Quickening uses this; only the low
    /// byte changes, so operands and X words stay valid.
    #[inline(always)]
    pub const fn with_op(self, op: Op) -> Self {
        Self((self.0 & !Self::OP_MASK) | op as u32)
    }

    // ── decoding ───────────────────────────────────────────────────────────────────

    /// The number of words before the core, given the first word of an instruction.
    #[inline]
    pub const fn prefix_words(self) -> usize {
        match self.op_byte() {
            byte if byte == Op::WIDE as u8 => 1,
            byte if byte == Op::WIDE32 as u8 => 2,
            _ => 0,
        }
    }

    /// The opcode byte.
    #[inline(always)]
    pub const fn op_byte(self) -> u8 {
        self.0 as u8
    }

    /// The opcode, or `None` for a reserved byte.
    #[inline(always)]
    pub const fn op(self) -> Option<Op> {
        Op::from_u8(self.op_byte())
    }

    /// Field A.
    #[inline(always)]
    pub const fn a(self) -> usize {
        ((self.0 >> Self::A_SHIFT) & Self::BYTE_MASK) as usize
    }

    /// Field B of an ABC word.
    #[inline(always)]
    pub const fn b(self) -> usize {
        (self.0 >> Self::B_SHIFT) as usize
    }

    /// Field C of an ABC word.
    #[inline(always)]
    pub const fn c(self) -> usize {
        ((self.0 >> Self::C_SHIFT) & Self::BYTE_MASK) as usize
    }

    /// Field D of an AD word, unsigned.
    #[inline(always)]
    pub const fn d(self) -> usize {
        (self.0 >> Self::D_SHIFT) as usize
    }

    /// Field D of an AD word, sign-extended from 16 bits.
    #[inline(always)]
    pub const fn sd(self) -> isize {
        ((self.0 as i32) >> Self::D_SHIFT) as isize
    }

    /// An X word read as a signed 32-bit jump displacement.
    #[inline(always)]
    pub const fn x_displacement(self) -> isize {
        self.0 as i32 as isize
    }
}

/// A `WIDE` or `WIDE32` prefix and the core word it extends, decoded together.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Wide {
    prefix: Ins,
    extension: u32,
    core: Ins,
}

impl Wide {
    /// Pairs a `WIDE` prefix with the following core word.
    #[inline]
    pub const fn new(prefix: Ins, core: Ins) -> Self {
        debug_assert!(
            prefix.op_byte() == Op::WIDE as u8,
            "Wide::new without a WIDE prefix"
        );
        Self { prefix, extension: 0, core }
    }

    /// Pairs a `WIDE32` prefix and its extension with the following core word.
    #[inline]
    pub const fn new32(prefix: Ins, extension: Ins, core: Ins) -> Self {
        debug_assert!(prefix.op_byte() == Op::WIDE32 as u8, "expected WIDE32 prefix");
        Self { prefix, extension: extension.bits(), core }
    }

    /// Splits words starting at a bytecode PC into the core, any wide operands, and prefix length.
    /// Returns `None` if the first word or part of the prefix is missing.
    #[inline]
    pub fn split(words: &[Ins]) -> Option<(Ins, Option<Self>, usize)> {
        let first = *words.first()?;
        match first.prefix_words() {
            0 => Some((first, None, 0)),
            1 => {
                let core = *words.get(1)?;
                Some((core, Some(Self::new(first, core)), 1))
            }
            _ => {
                let core = *words.get(2)?;
                Some((core, Some(Self::new32(first, words[1], core)), 2))
            }
        }
    }

    /// The number of words ahead of the core.
    pub const fn prefix_words(self) -> usize {
        self.prefix.prefix_words()
    }

    /// The core word; its opcode byte is the operation.
    #[inline]
    pub const fn core(self) -> Ins {
        self.core
    }

    /// Field A, 16 bits.
    #[inline]
    pub const fn a(self) -> usize {
        self.core.a() | (self.prefix.a() << 8)
    }

    /// Field B of an ABC instruction, 16 or 32 bits.
    #[inline]
    pub const fn b(self) -> usize {
        self.core.b() | (self.prefix.b() << 8) | (((self.extension & 0xffff) as usize) << 16)
    }

    /// Field C of an ABC instruction, 16 or 32 bits.
    #[inline]
    pub const fn c(self) -> usize {
        self.core.c() | (self.prefix.c() << 8) | ((self.extension & 0xffff_0000) as usize)
    }

    /// Field D of an AD instruction, 32 bits unsigned.
    #[inline]
    pub const fn d(self) -> usize {
        self.core.d() | (self.prefix.d() << 16)
    }

    /// Field D of an AD instruction, sign-extended from 32 bits.
    #[inline]
    pub const fn sd(self) -> isize {
        self.d() as u32 as i32 as isize
    }
}

#[cfg(test)]
mod tests {
    use super::{Ins, Wide};
    use crate::opcodes::Op;

    #[test]
    fn abc_layout_and_round_trip() {
        let ins = Ins::abc(Op::GET_ITEM, 1, 2, 3);
        assert_eq!(ins.bits(), 0x1a | (1 << 8) | (3 << 16) | (2 << 24));
        for (a, b, c) in [
            (0, 0, 0),
            (255, 255, 255),
            (1, 254, 0),
            (0, 0, 255),
            (128, 7, 99),
        ] {
            let ins = Ins::abc(Op::ADDVV, a, b, c);
            assert_eq!(ins.op(), Some(Op::ADDVV));
            let expected = (usize::from(a), usize::from(b), usize::from(c));
            assert_eq!((ins.a(), ins.b(), ins.c()), expected);
        }
    }

    #[test]
    fn ad_and_aj_round_trip() {
        let ins = Ins::ad(Op::LOAD_CONST, 9, 0xbeef);
        assert_eq!(ins.bits(), 0x04 | (9 << 8) | (0xbeef << 16));
        for d in [0, 1, 0x7fff, 0x8000, u16::MAX] {
            let ins = Ins::ad(Op::LOAD_CONST, 255, d);
            let expected = (Some(Op::LOAD_CONST), 255, usize::from(d));
            assert_eq!((ins.op(), ins.a(), ins.d()), expected);
        }
        for j in [0, 1, -1, i16::MAX, i16::MIN, -300] {
            let ins = Ins::aj(Op::JMP, 0, j);
            assert_eq!(
                (ins.op(), ins.a(), ins.sd()),
                (Some(Op::JMP), 0, isize::from(j))
            );
        }
        assert_eq!(Ins::aj(Op::LOAD_SMALLINT, 3, -2).sd(), -2);
    }

    #[test]
    fn wide_abc_round_trip() {
        for (a, b, c) in [
            (0, 0, 0),
            (256, 1, 0xffff),
            (0xffff, 0xffff, 0xffff),
            (300, 70, 9),
        ] {
            let [prefix, core] = Ins::wide_abc(Op::CALL, a, b, c);
            assert_eq!(prefix.op(), Some(Op::WIDE));
            assert_eq!(core.op(), Some(Op::CALL));
            let wide = Wide::new(prefix, core);
            let expected = (usize::from(a), usize::from(b), usize::from(c));
            assert_eq!((wide.a(), wide.b(), wide.c()), expected);
            assert_eq!(wide.core(), core);
        }
    }

    #[test]
    fn wide_ad_and_aj_round_trip() {
        for (a, d) in [(0, 0), (0xffff, u32::MAX), (256, 0x1_0000), (1, 0xffff)] {
            let [prefix, core] = Ins::wide_ad(Op::LOAD_CONST, a, d);
            let wide = Wide::new(prefix, core);
            assert_eq!((wide.a(), wide.d()), (usize::from(a), d as usize));
        }
        for j in [
            0,
            -1,
            1,
            i32::MIN,
            i32::MAX,
            -70_000,
            70_000,
            -32_769,
            32_768,
        ] {
            let [prefix, core] = Ins::wide_aj(Op::BR_TRUE, 0x1234, j);
            let wide = Wide::new(prefix, core);
            assert_eq!((wide.a(), wide.sd()), (0x1234, j as isize));
            assert_eq!(core.op(), Some(Op::BR_TRUE));
        }
        let [_, core] = Ins::wide_aj(Op::JMP, 0, -1);
        assert_eq!(core.sd(), -1, "low half alone is the narrow encoding of -1");
    }

    #[test]
    fn abc_table_indices_round_trip_with_wide32() {
        let words = Ins::wide32_abc(Op::MAKE_FUNCTION, 0xfedc, 0x9876_5432, 0xf0e1_d2c3);
        assert_eq!(words[0].op(), Some(Op::WIDE32));
        assert_eq!(words[1].bits(), 0xf0e1_9876);
        assert_eq!(Wide::split(&words[..2]), None);
        let (core, wide, prefix) = Wide::split(&words).expect("complete prefix");
        let wide = wide.expect("wide operands");
        assert_eq!(prefix, 2);
        assert_eq!(core.op(), Some(Op::MAKE_FUNCTION));
        assert_eq!((wide.a(), wide.b(), wide.c()), (0xfedc, 0x9876_5432, 0xf0e1_d2c3));
    }

    #[test]
    fn x_words_carry_raw_payloads() {
        assert_eq!(Ins::x(u32::MAX).bits(), u32::MAX);
        assert_eq!(Ins::x(7).bits(), 7);
        for j in [0, -1, i32::MIN, i32::MAX, -5] {
            assert_eq!(Ins::x_jump(j).x_displacement(), j as isize);
        }
    }

    #[test]
    fn with_op_keeps_operands() {
        let ins = Ins::abc(Op::LOAD_ATTR, 4, 5, 6);
        let quick = ins.with_op(Op::LOAD_ATTR_SLOT);
        assert_eq!(quick.op(), Some(Op::LOAD_ATTR_SLOT));
        assert_eq!((quick.a(), quick.b(), quick.c()), (4, 5, 6));
        assert_eq!(quick.with_op(Op::LOAD_ATTR), ins);
        assert_eq!(Ins::from_bits(0xe0).op(), None);
    }
}

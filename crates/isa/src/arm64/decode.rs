//! Operand decoding for x2's A64 emitter profile. Decode and format separately so target
//! inspection and raw operand consumers do not pay for an assembly listing.

use core::fmt::{self, Write as _};

use super::{DirectBranch, Gpr, Width, signed_bits as signed};
use crate::{Decoded, Text};

mod control;
mod floating;
mod integer;
mod memory;

pub use memory::Memory;

const COND: [&str; 16] = [
    "eq", "ne", "hs", "lo", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "al", "nv",
];

const fn field(word: u32, lo: u32, len: u32) -> u32 {
    (word >> lo) & ((1 << len) - 1)
}

/// A decoded architectural operand in assembly order. Register 31 is resolved to SP or ZR.
#[derive(Clone, Copy, Debug)]
pub enum Operand {
    /// General-purpose register and its W/X width.
    Gpr(Gpr, Width),
    /// Scalar SIMD/FP register (B/H/S/D/Q) and its number.
    Scalar(char, u8),
    /// A vector register and lane arrangement, for example `v2.16b`.
    Vector(u8, &'static str),
    /// A vector element, for example `v2.s[3]`.
    Lane(u8, char, u8),
    /// Consecutive vector registers in braces (numbers wrap from 31 to 0).
    List(u8, &'static str, u8),
    /// One element of a single-register list, for example `{ v2.s }[3]`.
    LaneList(u8, char, u8),
    /// A `tbl` table: `count` consecutive 16-byte registers from `first`.
    Table(u8, u8),
    /// Signed immediate or PC-relative byte displacement.
    Imm(i64),
    /// Unsigned decimal immediate, including full-width MOV constants.
    UInt(u64),
    /// A bitmask immediate displayed in hexadecimal.
    Hex(u64),
    /// Floating-point immediate.
    Float(f64),
    /// A named condition, system register, barrier option or prefetch hint.
    Name(&'static str),
    /// A shift or extension, with an optional explicit amount.
    Modifier(&'static str, Option<u32>),
    /// An effective address, including any writeback.
    Memory(Memory),
}

const fn gpr(n: u32, x: bool, sp: bool) -> Operand {
    let reg = match (n, sp) {
        (31, true) => Gpr::SP,
        (31, false) => Gpr::ZR,
        _ => Gpr(n as u8),
    };
    Operand::Gpr(reg, if x { Width::X } else { Width::W })
}

const fn scalar(n: u32, kind: char) -> Operand {
    Operand::Scalar(kind, n as u8)
}

/// Lane arrangement shared by SIMD arithmetic and interleaved structure transfers.
fn arrangement(q: bool, size: u32) -> Option<&'static str> {
    if q {
        ["16b", "8h", "4s", "2d"].get(size as usize).copied()
    } else {
        ["8b", "4h", "2s"].get(size as usize).copied()
    }
}

const fn vector(n: u32, arrangement: &'static str) -> Operand {
    Operand::Vector(n as u8, arrangement)
}

const fn lane(n: u32, element: char, index: u32) -> Operand {
    Operand::Lane(n as u8, element, index as u8)
}

const fn list(first: u32, arrangement: &'static str, count: u32) -> Operand {
    Operand::List(first as u8, arrangement, count as u8)
}

impl fmt::Display for Operand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Gpr(Gpr::SP, Width::X) => f.write_str("sp"),
            Self::Gpr(Gpr::SP, Width::W) => f.write_str("wsp"),
            Self::Gpr(Gpr::ZR, Width::X) => f.write_str("xzr"),
            Self::Gpr(Gpr::ZR, Width::W) => f.write_str("wzr"),
            Self::Gpr(reg, Width::X) => write!(f, "x{}", reg.0),
            Self::Gpr(reg, Width::W) => write!(f, "w{}", reg.0),
            Self::Scalar(kind, n) => write!(f, "{kind}{n}"),
            Self::Vector(n, arrangement) => write!(f, "v{n}.{arrangement}"),
            Self::Lane(n, element, index) => write!(f, "v{n}.{element}[{index}]"),
            Self::List(first, arrangement, count) => {
                f.write_str("{ ")?;
                for i in 0..count {
                    if i != 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "v{}.{arrangement}", first.wrapping_add(i) & 31)?;
                }
                f.write_str(" }")
            }
            Self::LaneList(n, element, index) => write!(f, "{{ v{n}.{element} }}[{index}]"),
            Self::Table(first, count) => {
                for i in 0..count {
                    f.write_str(if i == 0 { "{" } else { ", " })?;
                    write!(f, "v{}.16b", first.wrapping_add(i) & 31)?;
                }
                f.write_str("}")
            }
            Self::Imm(n) => write!(f, "#{n}"),
            Self::UInt(n) => write!(f, "#{n}"),
            Self::Hex(n) => write!(f, "#0x{n:x}"),
            Self::Float(n) => write!(f, "#{n:?}"),
            Self::Name(name) | Self::Modifier(name, None) => f.write_str(name),
            Self::Modifier(name, Some(n)) => write!(f, "{name} #{n}"),
            Self::Memory(mem) => mem.fmt(f),
        }
    }
}

/// An A64 instruction in its preferred assembly spelling, with inline operands.
#[derive(Clone, Debug)]
pub struct Instruction {
    /// Mnemonic after resolving architectural aliases.
    pub mnemonic: &'static str,
    ops: [Operand; 4],
    len: u8,
    target: Option<u64>,
}

impl Instruction {
    fn new<const N: usize>(mnemonic: &'static str, ops: [Operand; N]) -> Self {
        const {
            assert!(N <= 4);
        }
        let mut storage = [Operand::Imm(0); 4];
        storage[..N].copy_from_slice(&ops);
        Self {
            mnemonic,
            ops: storage,
            len: N as u8,
            target: None,
        }
    }

    fn with(mut self, operand: Operand) -> Self {
        self.ops[usize::from(self.len)] = operand;
        self.len += 1;
        self
    }

    /// The operands in the same order as the listing, without rendering them.
    pub fn operands(&self) -> &[Operand] {
        &self.ops[..usize::from(self.len)]
    }

    /// Absolute PC-relative target, including literal addresses and ADRP page offsets.
    pub const fn label_target(&self) -> Option<u64> {
        self.target
    }
}

impl fmt::Display for Instruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.mnemonic)?;
        for (i, operand) in self.operands().iter().enumerate() {
            f.write_str(if i == 0 { " " } else { ", " })?;
            operand.fmt(f)?;
        }
        Ok(())
    }
}

/// Decodes a supported word at `pc` without formatting. Reserved or unsupported words return `None`.
pub fn instruction(word: u32, pc: u64) -> Option<Instruction> {
    // A64 top-level encoding groups, bits [28:25].
    match field(word, 25, 4) {
        0 if word >> 16 == 0 => Some(Instruction::new("udf", [Operand::Imm(i64::from(word))])),
        8 | 9 if control::is_adr(word) => Some(control::adr(word, pc)),
        8 | 9 | 5 | 13 => integer::decode(word),
        10 | 11 => control::decode(word, pc),
        4 | 6 | 12 | 14 if control::is_literal(word) => control::literal(word, pc),
        4 | 6 | 12 | 14 => memory::decode(word),
        7 | 15 => floating::decode(word),
        _ => None,
    }
}

pub use control::relative_target;

/// Decodes and formats one word at `pc`; unsupported or reserved words are displayed as data.
pub fn decode(word: u32, pc: u64) -> Decoded {
    let mut text = Text::new();
    let target = if let Some(insn) = instruction(word, pc) {
        write!(text, "{insn}").expect("bounded A64 instruction text");
        insn.label_target()
    } else {
        write!(text, ".word 0x{word:08x}").expect("one word fits");
        None
    };
    Decoded {
        len: 4,
        text,
        target,
    }
}

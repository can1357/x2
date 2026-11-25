//! Operand decoding for the long-mode legacy and VEX forms in the instruction table.
use core::fmt;

use super::table::{Form, Kind, NOTRACK};
use super::{Cursor, Prefixes};
use crate::x64::{Base, ByteReg, Cr, Dr, Gpr, Mm, Scale, Sreg, Width, Xmm, Ymm};

/// A register operand, including its width and register file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodedRegister {
    /// Byte register, including the legacy high-byte aliases.
    Byte(ByteReg),
    /// 16-bit general-purpose register.
    Word(Gpr),
    /// 32-bit general-purpose register.
    Dword(Gpr),
    /// 64-bit general-purpose register.
    Qword(Gpr),
    /// MMX register.
    Mm(Mm),
    /// 128-bit vector register.
    Xmm(Xmm),
    /// 256-bit vector register.
    Ymm(Ymm),
    /// Segment register.
    Segment(Sreg),
    /// Control register.
    Control(Cr),
    /// Debug register.
    Debug(Dr),
}

fn segment_name(seg: Sreg) -> &'static str {
    ["es", "cs", "ss", "ds", "fs", "gs"][usize::from(seg.0)]
}

impl fmt::Display for DecodedRegister {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Byte(ByteReg::AH) => f.write_str("ah"),
            Self::Byte(ByteReg::CH) => f.write_str("ch"),
            Self::Byte(ByteReg::DH) => f.write_str("dh"),
            Self::Byte(ByteReg::BH) => f.write_str("bh"),
            Self::Byte(reg) => f.write_str(Gpr(reg.0 & 15).name8()),
            Self::Word(reg) => f.write_str(reg.name16()),
            Self::Dword(reg) => f.write_str(reg.name(Width::W32)),
            Self::Qword(reg) => f.write_str(reg.name(Width::W64)),
            Self::Mm(reg) => write!(f, "mm{}", reg.0),
            Self::Xmm(reg) => write!(f, "xmm{}", reg.0),
            Self::Ymm(reg) => write!(f, "ymm{}", reg.0),
            Self::Segment(reg) => f.write_str(segment_name(reg)),
            Self::Control(reg) => write!(f, "cr{}", reg.0),
            Self::Debug(reg) => write!(f, "dr{}", reg.0),
        }
    }
}

/// An effective address and the width of its memory access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedMemory {
    /// Size in bits; zero for an unqualified address, such as the source of LEA.
    pub bits: u16,
    /// Explicit segment override, excluding DS when it represents NOTRACK instead.
    pub segment: Option<Sreg>,
    /// Address arithmetic is truncated to 32 bits.
    pub addr32: bool,
    base: Base,
    /// Optional index register and multiplier.
    pub index: Option<(Gpr, Scale)>,
    /// Additive displacement, or the full absolute offset for MOV moffs.
    pub displacement: i64,
}

impl DecodedMemory {
    /// General-purpose base register, if present.
    pub const fn base_register(&self) -> Option<Gpr> {
        match self.base {
            Base::Reg(reg) => Some(reg),
            _ => None,
        }
    }

    /// Whether the base is RIP (EIP with a 32-bit address size).
    pub const fn is_ip_relative(&self) -> bool {
        matches!(self.base, Base::Rip)
    }

    const fn new(p: &Prefixes, form: &Form) -> Self {
        let segment = match p.segment {
            0x26 => Some(Sreg::ES),
            0x2e => Some(Sreg::CS),
            0x36 => Some(Sreg::SS),
            0x3e if form.flags & NOTRACK == 0 => Some(Sreg::DS),
            0x64 => Some(Sreg::FS),
            0x65 => Some(Sreg::GS),
            _ => None,
        };
        Self {
            bits: form.mem_bits,
            segment,
            addr32: p.addr32,
            base: Base::Absolute,
            index: None,
            displacement: 0,
        }
    }

    fn modrm(p: &Prefixes, form: &Form, c: &mut Cursor<'_>, m: u8) -> Option<Self> {
        let mode = m >> 6;
        let mut mem = Self::new(p, form);
        let rm = m & 7;
        let b = (p.rex & 1) << 3;
        if rm == 4 {
            let sib = c.byte()?;
            let base = sib & 7;
            let index = ((sib >> 3) & 7) | ((p.rex & 2) << 2);
            if index != 4 {
                let scale = [Scale::S1, Scale::S2, Scale::S4, Scale::S8][usize::from(sib >> 6)];
                mem.index = Some((Gpr(index), scale));
            }
            // mod=0 with base field 5 has no base, even with REX.B set.
            if mode != 0 || base != 5 {
                mem.base = Base::Reg(Gpr(base | b));
            }
        } else if mode == 0 && rm == 5 {
            mem.base = Base::Rip;
        } else {
            mem.base = Base::Reg(Gpr(rm | b));
        }
        mem.displacement = match (mode, mem.base) {
            (1, _) => i64::from(c.byte()?.cast_signed()),
            (2, _) | (0, Base::Absolute | Base::Rip) => i64::from(i32::from_le_bytes(c.take()?)),
            _ => 0,
        };
        Some(mem)
    }
}

impl fmt::Display for DecodedMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.bits {
            8 => "byte ptr ",
            16 => "word ptr ",
            32 => "dword ptr ",
            48 => "fword ptr ",
            64 => "qword ptr ",
            80 => "tbyte ptr ",
            128 => "xmmword ptr ",
            256 => "ymmword ptr ",
            512 => "zmmword ptr ",
            _ => "",
        })?;
        if let Some(seg) = self.segment {
            write!(f, "{}:", segment_name(seg))?;
        }
        f.write_str("[")?;
        let width = if self.addr32 { Width::W32 } else { Width::W64 };
        match self.base {
            Base::Reg(reg) => f.write_str(reg.name(width))?,
            Base::Rip => f.write_str(if self.addr32 { "eip" } else { "rip" })?,
            Base::Absolute => {}
        }
        if let Some((reg, scale)) = self.index {
            if self.base != Base::Absolute {
                f.write_str(" + ")?;
            }
            if scale != Scale::S1 {
                write!(f, "{}*", scale.factor())?;
            }
            f.write_str(reg.name(width))?;
        }
        let disp = self.displacement;
        if self.base == Base::Absolute && self.index.is_none() {
            write!(f, "{disp}")?;
        } else if disp < 0 {
            write!(f, " - {}", disp.unsigned_abs())?;
        } else if disp > 0 {
            write!(f, " + {disp}")?;
        }
        f.write_str("]")
    }
}

/// A visible operand decoded without formatting or allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    /// Padding in inline operand storage; not returned by `Instruction::operands`.
    Unused,
    /// An explicitly named register.
    Register(DecodedRegister),
    /// An effective address, including segment override and access width.
    Memory(DecodedMemory),
    /// An unsigned immediate literal.
    Unsigned(u64),
    /// A signed immediate literal.
    Signed(i64),
    /// A branch displacement relative to the end of this instruction.
    Relative(i64),
}

impl Operand {
    pub(super) const fn is_register(&self) -> bool {
        matches!(self, Self::Register(_))
    }

    pub(super) const fn target(&self, next: u64) -> Option<u64> {
        match self {
            Self::Relative(disp) => Some(next.wrapping_add_signed(*disp)),
            Self::Memory(mem) if mem.is_ip_relative() => {
                let addr = next.wrapping_add_signed(mem.displacement);
                Some(if mem.addr32 { addr & 0xffff_ffff } else { addr })
            }
            _ => None,
        }
    }
}

impl fmt::Display for Operand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Register(reg) => reg.fmt(f),
            Self::Memory(mem) => mem.fmt(f),
            Self::Unsigned(value) => value.fmt(f),
            Self::Signed(value) | Self::Relative(value) => value.fmt(f),
            Self::Unused => Ok(()),
        }
    }
}

fn byte_reg(n: u8, rex: u8) -> DecodedRegister {
    DecodedRegister::Byte(if rex == 0 && (4..8).contains(&n) {
        [ByteReg::AH, ByteReg::CH, ByteReg::DH, ByteReg::BH][usize::from(n - 4)]
    } else {
        ByteReg::low(Gpr(n))
    })
}

pub(super) fn decode(
    p: &Prefixes,
    map: u8,
    opcode: u8,
    form: &Form,
    c: &mut Cursor<'_>,
    out: &mut [Operand; 4],
) -> Option<()> {
    use DecodedRegister as R;
    use Kind::*;
    use Operand::Register;

    // For forms with a fixed trailing opcode byte (e.g. LFENCE), lookup already checked
    // that byte. Consume it here just like a variable ModRM, even for a zero-operand form.
    let m = if form.modrm { c.byte()? } else { 0 };
    let register_mode = m >> 6 == 3;
    let reg = (m >> 3 & 7) | ((p.rex & 4) << 1);
    let b = (p.rex & 1) << 3;
    let rm = (m & 7) | b;
    let op = (opcode & 7) | b;
    for (slot, &kind) in out.get_mut(..form.args.len())?.iter_mut().zip(form.args) {
        *slot = match kind {
            MEM | R8_OR_MEM | R16_OR_MEM | R32_OR_MEM | R64_OR_MEM | MM_OR_MEM | XMM_OR_MEM
            | YMM_OR_MEM
                if !register_mode =>
            {
                Operand::Memory(DecodedMemory::modrm(p, form, c, m)?)
            }
            MEM => return None,
            MEM_OFFS => {
                let mut mem = DecodedMemory::new(p, form);
                mem.displacement = if p.addr32 {
                    i64::from(u32::from_le_bytes(c.take()?))
                } else {
                    i64::from_le_bytes(c.take()?)
                };
                Operand::Memory(mem)
            }
            R8_REG => Register(byte_reg(reg, p.rex)),
            R8_OR_MEM => Register(byte_reg(rm, p.rex)),
            R8_OPCODE => Register(byte_reg(op, p.rex)),
            R16_REG => Register(R::Word(Gpr(reg))),
            R16_OR_MEM => Register(R::Word(Gpr(rm))),
            R16_OPCODE => Register(R::Word(Gpr(op))),
            R32_REG => Register(R::Dword(Gpr(reg))),
            R32_OR_MEM => Register(R::Dword(Gpr(rm))),
            R32_OPCODE => Register(R::Dword(Gpr(op))),
            R32_VVVV => Register(R::Dword(Gpr(p.v))),
            R64_REG => Register(R::Qword(Gpr(reg))),
            // MOV CR/DR ignores ModRM.mod: its r/m field always denotes a GPR.
            R64_OR_MEM | R64_RM => Register(R::Qword(Gpr(rm))),
            R64_OPCODE => Register(R::Qword(Gpr(op))),
            R64_VVVV => Register(R::Qword(Gpr(p.v))),
            MM_RM | XMM_RM | YMM_RM if !register_mode => return None,
            // MMX and segment registers have no extension bit.
            MM_REG => Register(R::Mm(Mm(reg & 7))),
            MM_OR_MEM | MM_RM => Register(R::Mm(Mm(rm & 7))),
            SEG_REG => {
                let seg = Sreg::new(reg & 7)?;
                if map == 0 && opcode == 0x8e && seg == Sreg::CS {
                    return None;
                }
                Register(R::Segment(seg))
            }
            CR_REG => Register(R::Control(Cr::new(reg)?)),
            DR_REG => Register(R::Debug(Dr::new(reg)?)),
            XMM_REG => Register(R::Xmm(Xmm(reg))),
            XMM_OR_MEM | XMM_RM => Register(R::Xmm(Xmm(rm))),
            XMM_VVVV => Register(R::Xmm(Xmm(p.v))),
            XMM_IS4 => Register(R::Xmm(Xmm(c.byte()? >> 4))),
            YMM_REG => Register(R::Ymm(Ymm(reg))),
            YMM_OR_MEM | YMM_RM => Register(R::Ymm(Ymm(rm))),
            YMM_VVVV => Register(R::Ymm(Ymm(p.v))),
            YMM_IS4 => Register(R::Ymm(Ymm(c.byte()? >> 4))),
            AL => Register(R::Byte(ByteReg::low(Gpr::RAX))),
            CL => Register(R::Byte(ByteReg::low(Gpr::RCX))),
            AX => Register(R::Word(Gpr::RAX)),
            DX => Register(R::Word(Gpr::RDX)),
            EAX => Register(R::Dword(Gpr::RAX)),
            RAX => Register(R::Qword(Gpr::RAX)),
            FS => Register(R::Segment(Sreg::FS)),
            GS => Register(R::Segment(Sreg::GS)),
            IMM8 => Operand::Unsigned(u64::from(c.byte()?)),
            IMM16 => Operand::Unsigned(u64::from(u16::from_le_bytes(c.take()?))),
            IMM8SEX16 | IMM8SEX32 | IMM8SEX64 => {
                Operand::Signed(i64::from(c.byte()?.cast_signed()))
            }
            // Listings use unsigned register-MOV literals, but signed 32-bit ALU literals.
            IMM32 if map == 0 && (0xb8..=0xbf).contains(&opcode) => {
                Operand::Unsigned(u64::from(u32::from_le_bytes(c.take()?)))
            }
            IMM32 | IMM32SEX64 => Operand::Signed(i64::from(i32::from_le_bytes(c.take()?))),
            IMM64 => Operand::Unsigned(u64::from_le_bytes(c.take()?)),
            BR64_1 => Operand::Relative(i64::from(c.byte()?.cast_signed())),
            BR64_4 => Operand::Relative(i64::from(i32::from_le_bytes(c.take()?))),
        };
    }
    Some(())
}

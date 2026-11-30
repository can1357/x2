//! Shared operand packing for the generated x86-64 forms.
use super::{Base, Gpr, Insn, Mem, Xmm};

/// A register or a memory operand in a `ModRM` r/m field. The form specifies the memory width.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegMem<R> {
    /// Register source or destination.
    Reg(R),
    /// Memory source or destination.
    Mem(Mem),
}

macro_rules! register {
    ($name:ident, $doc:literal, $valid:expr) => {
        #[doc = $doc]
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
        pub struct $name(pub(super) u8);
        impl $name {
            /// A register with this architectural encoding, if it exists.
            pub const fn new(code: u8) -> Option<Self> {
                if ($valid)(code) {
                    Some(Self(code))
                } else {
                    None
                }
            }
        }
    };
}
const fn ymm(code: u8) -> bool {
    code < 16
}
const fn mm(code: u8) -> bool {
    code < 8
}
const fn segment(code: u8) -> bool {
    code < 6
}
const fn control(code: u8) -> bool {
    matches!(code, 0 | 2 | 3 | 4 | 8)
}
const fn debug(code: u8) -> bool {
    code < 8
}
register!(Ymm, "A 256-bit vector register (ymm0–ymm15).", ymm);
register!(Mm, "An MMX register (mm0–mm7).", mm);
register!(
    Sreg,
    "A segment register (ES, CS, SS, DS, FS, GS).",
    segment
);
register!(Cr, "A control register.", control);
register!(Dr, "A debug register.", debug);

impl Sreg {
    /// Extra segment.
    pub const ES: Self = Self(0);
    /// Code segment.
    pub const CS: Self = Self(1);
    /// Stack segment.
    pub const SS: Self = Self(2);
    /// Data segment.
    pub const DS: Self = Self(3);
    /// FS segment (commonly used for thread-local storage).
    pub const FS: Self = Self(4);
    /// GS segment.
    pub const GS: Self = Self(5);
}

/// Address attributes for implicit memory operands (for example REP MOVSB).
/// A 32-bit address is truncated before applying FS/GS; no operand-size change is implied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Address {
    segment: Option<Sreg>,
    addr32: bool,
}

impl Address {
    /// Default segment, 64-bit effective address.
    pub const DEFAULT: Self = Self {
        segment: None,
        addr32: false,
    };

    /// Use 32-bit address calculations (ESI/EDI for implicit string operands).
    pub const fn addr32(mut self) -> Self {
        self.addr32 = true;
        self
    }

    /// Select a segment override. Only FS and GS have nonzero bases in long mode.
    pub const fn segment(mut self, seg: Sreg) -> Self {
        self.segment = Some(seg);
        self
    }
}

/// The offset of a MOV moffs operand. Unlike a `ModRM` address this may be a full 64 bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moffs {
    offset: u64,
    pub(super) address: Address,
}

impl Moffs {
    /// Full-width absolute address.
    pub const fn new(offset: u64) -> Self {
        Self {
            offset,
            address: Address::DEFAULT,
        }
    }

    /// 32-bit offset, stored in a 4-byte field (67 prefix).
    pub const fn new32(offset: u32) -> Self {
        Self {
            offset: offset as u64,
            address: Address::DEFAULT.addr32(),
        }
    }

    /// Select a segment override.
    pub const fn segment(mut self, seg: Sreg) -> Self {
        self.address = self.address.segment(seg);
        self
    }

    #[inline]
    pub(super) const fn write(self, s: &mut Insn) {
        if self.address.addr32 {
            s.bytes(&(self.offset as u32).to_le_bytes());
        } else {
            s.bytes(&self.offset.to_le_bytes());
        }
    }
}

/// An 8-bit register. High bytes cannot coexist with a REX prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ByteReg(pub(super) u8);
impl ByteReg {
    /// AH (bits 8–15 of RAX).
    pub const AH: Self = Self(0x84);
    /// CH (bits 8–15 of RCX).
    pub const CH: Self = Self(0x85);
    /// DH (bits 8–15 of RDX).
    pub const DH: Self = Self(0x86);
    /// BH (bits 8–15 of RBX).
    pub const BH: Self = Self(0x87);
    /// Low 8 bits of a GPR (including SPL, BPL, SIL and DIL).
    pub const fn low(gpr: Gpr) -> Self {
        Self(gpr.0 | if gpr.byte_needs_rex() { 0x40 } else { 0 })
    }
}

/// A high-byte register cannot be encoded with a REX prefix; nothing was written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HighByteWithRex;

#[derive(Clone, Copy)]
pub(super) enum Rm {
    None,
    Reg(u8),
    Mem(Mem),
    Opcode(u8),
}
macro_rules! regmem {
    ($($reg:ident),+) => {$(
        impl RegMem<$reg> {
            #[inline]
            pub(super) const fn rm(self) -> Rm {
                match self { Self::Reg(r) => Rm::Reg(r.0), Self::Mem(m) => Rm::Mem(m) }
            }
        }
    )+};
}
regmem!(Gpr, ByteReg, Xmm, Ymm, Mm);

impl Rm {
    /// REX.X/B plus byte-register constraints (bits 7 and 6).
    #[inline]
    const fn flags(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Reg(r) | Self::Opcode(r) => (r & 0xc0) | (r >> 3 & 1),
            Self::Mem(m) => {
                let b = match m.base {
                    Base::Reg(r) => r.0 >> 3,
                    _ => 0,
                };
                let x = match m.index {
                    Some((r, _)) => (r.0 >> 3) << 1,
                    None => 0,
                };
                x | b
            }
        }
    }
}

impl Insn {
    #[inline(always)]
    pub(super) const fn address(&mut self, address: Address) {
        if let Some(seg) = address.segment {
            self.byte([0x26, 0x2e, 0x36, 0x3e, 0x64, 0x65][seg.0 as usize]);
        }
        if address.addr32 {
            self.byte(0x67);
        }
    }

    #[inline(always)]
    pub(super) const fn legacy(
        &mut self,
        prefix: &[u8],
        w: bool,
        opcode: &[u8],
        reg: u8,
        rm: Rm,
    ) -> bool {
        if let Rm::Mem(m) = rm {
            self.address(m.address);
        }
        self.bytes(prefix);
        let flags = rm.flags() | (reg & 0xc0) | ((reg >> 3 & 1) << 2) | ((w as u8) << 3);
        if flags & 0x4f != 0 {
            if flags & 0x80 != 0 {
                return false;
            }
            self.byte(0x40 | (flags & 15));
        }
        self.bytes(opcode);
        if let Rm::Opcode(r) = rm {
            self.bytes[self.len - 1] |= r & 7;
        }
        self.modrm(reg, rm);
        true
    }

    #[inline(always)]
    pub(super) const fn vex(&mut self, map: u8, wlp: u8, opcode: u8, reg: u8, rm: Rm, v: u8) {
        if let Rm::Mem(m) = rm {
            self.address(m.address);
        }
        let xb = rm.flags();
        let r = (!reg & 8) << 4;
        let vlp = ((!v & 15) << 3) | wlp;
        if map == 1 && wlp & 0x80 == 0 && xb == 0 {
            self.byte(0xc5);
            self.byte(r | vlp);
        } else {
            self.byte(0xc4);
            self.byte(r | ((!xb & 3) << 5) | map);
            self.byte(vlp);
        }
        self.byte(opcode);
        self.modrm(reg, rm);
    }

    #[inline(always)]
    const fn modrm(&mut self, reg: u8, rm: Rm) {
        let reg = (reg & 7) << 3;
        match rm {
            Rm::None | Rm::Opcode(_) => (),
            Rm::Reg(r) => self.byte(0xc0 | reg | (r & 7)),
            Rm::Mem(m) => match m.base {
                Base::Rip => {
                    self.byte(reg | 5);
                    self.i32(m.disp);
                }
                Base::Absolute => {
                    self.byte(reg | 4);
                    self.byte(match m.index {
                        Some((r, scale)) => ((scale as u8) << 6) | ((r.0 & 7) << 3) | 5,
                        None => 0x25,
                    });
                    self.i32(m.disp);
                }
                Base::Reg(r) => {
                    let base = r.0 & 7;
                    let mode = if m.disp == 0 && base != 5 {
                        0
                    } else if m.disp as i8 as i32 == m.disp {
                        0x40
                    } else {
                        0x80
                    };
                    match m.index {
                        Some((i, s)) => {
                            self.byte(mode | reg | 4);
                            self.byte(((s as u8) << 6) | ((i.0 & 7) << 3) | base);
                        }
                        None if base == 4 => {
                            self.byte(mode | reg | 4);
                            self.byte(0x24);
                        }
                        None => self.byte(mode | reg | base),
                    }
                    if mode == 0x40 {
                        self.i8(m.disp as i8);
                    }
                    if mode == 0x80 {
                        self.i32(m.disp);
                    }
                }
            },
        }
    }
}

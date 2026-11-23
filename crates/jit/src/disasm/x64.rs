//! x86-64 decoder for the forms [`crate::emit::x64`] and the raw byte sequences of the trace
//! and baseline assemblers produce.
//!
//! Covered: legacy `66`/`f2`/`f3`/`2e` prefixes and REX, full ModRM/SIB
//! addressing (RIP-relative included), the integer ALU, move, extend, shift, multiply/divide,
//! bit-test and condition-code groups, rel8/rel32 and indirect branches, stack ops, multi-byte
//! NOPs, the SSE/SSE2 scalar single/double sets, SSE4.1 rounding and `popcnt`/`lzcnt`/`tzcnt`.
//! Text is LLVM's Intel syntax with relative branch displacements (`jne 16`); any other or
//! truncated byte sequence decodes as one `.byte`.

use std::fmt::Write as _;

use super::Decoded;

const GPR64: [&str; 16] = [
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15",
];
const GPR32: [&str; 16] = [
    "eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d", "r12d",
    "r13d", "r14d", "r15d",
];
const GPR16: [&str; 16] = [
    "ax", "cx", "dx", "bx", "sp", "bp", "si", "di", "r8w", "r9w", "r10w", "r11w", "r12w", "r13w",
    "r14w", "r15w",
];
const GPR8: [&str; 16] = [
    "al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil", "r8b", "r9b", "r10b", "r11b", "r12b",
    "r13b", "r14b", "r15b",
];
const GPR8_LEGACY: [&str; 4] = ["ah", "ch", "dh", "bh"];
const XMM: [&str; 16] = [
    "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8", "xmm9", "xmm10",
    "xmm11", "xmm12", "xmm13", "xmm14", "xmm15",
];
const ALU: [&str; 8] = ["add", "or", "adc", "sbb", "and", "sub", "xor", "cmp"];
const CC: [&str; 16] = [
    "o", "no", "b", "ae", "e", "ne", "be", "a", "s", "ns", "p", "np", "l", "ge", "le", "g",
];

/// Decodes the instruction at the start of `code` (non-empty), which executes at `pc`.
pub fn decode(code: &[u8], pc: u64) -> Decoded {
    let mut d = Decoder {
        code,
        pos: 0,
        rex: 0,
        opsize: false,
        rep: None,
        cs: false,
        rip: None,
    };
    match d.insn() {
        Some((text, rel)) if d.pos <= 15 => {
            let next = pc.wrapping_add(d.pos as u64);
            let target = rel.or(d.rip).map(|disp| next.wrapping_add_signed(disp));
            Decoded {
                len: d.pos,
                text,
                target,
            }
        }
        _ => Decoded::byte(code[0]),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Size {
    B,
    W,
    D,
    Q,
    X,
}

impl Size {
    const fn ptr(self) -> &'static str {
        match self {
            Self::B => "byte ptr ",
            Self::W => "word ptr ",
            Self::D => "dword ptr ",
            Self::Q => "qword ptr ",
            Self::X => "xmmword ptr ",
        }
    }
}

/// Register file an operand names.
#[derive(Clone, Copy)]
enum File {
    Gpr(Size),
    Xmm,
}

/// A decoded `ModRM` r/m operand.
enum Rm {
    Reg(u8),
    Mem(String),
}

struct Decoder<'a> {
    code: &'a [u8],
    pos: usize,
    rex: u8,
    opsize: bool,
    rep: Option<u8>,
    cs: bool,
    /// RIP-relative displacement of the memory operand, resolved against the next instruction.
    rip: Option<i64>,
}

impl Decoder<'_> {
    fn u8(&mut self) -> Option<u8> {
        let byte = *self.code.get(self.pos)?;
        self.pos += 1;
        Some(byte)
    }

    fn i8(&mut self) -> Option<i64> {
        self.u8().map(|b| i64::from(b.cast_signed()))
    }

    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let bytes = *self.code.get(self.pos..)?.first_chunk::<N>()?;
        self.pos += N;
        Some(bytes)
    }

    fn i32(&mut self) -> Option<i64> {
        self.take().map(|b| i64::from(i32::from_le_bytes(b)))
    }

    const fn w(&self) -> bool {
        self.rex & 8 != 0
    }

    /// Operand size of a full-width integer instruction.
    const fn osize(&self) -> Size {
        if self.w() {
            Size::Q
        } else if self.opsize {
            Size::W
        } else {
            Size::D
        }
    }

    fn reg_name(&self, file: File, n: u8) -> &'static str {
        let n = usize::from(n);
        match file {
            File::Xmm => XMM[n],
            File::Gpr(Size::Q) => GPR64[n],
            File::Gpr(Size::D) => GPR32[n],
            File::Gpr(Size::W) => GPR16[n],
            File::Gpr(Size::B) if self.rex == 0 && (4..8).contains(&n) => GPR8_LEGACY[n - 4],
            File::Gpr(_) => GPR8[n],
        }
    }

    /// Reads `ModRM` (+SIB, displacement); returns the extended `reg` field and the r/m operand.
    fn modrm(&mut self) -> Option<(u8, Rm)> {
        let modrm = self.u8()?;
        let md = modrm >> 6;
        let reg = ((modrm >> 3) & 7) | ((self.rex & 4) << 1);
        let rm = modrm & 7;
        if md == 3 {
            return Some((reg, Rm::Reg(rm | ((self.rex & 1) << 3))));
        }
        let mut base = None;
        let mut index = None;
        let mut scale = 1;
        let mut rip = false;
        if rm == 4 {
            let sib = self.u8()?;
            scale = 1 << (sib >> 6);
            let idx = ((sib >> 3) & 7) | ((self.rex & 2) << 2);
            if idx != 4 {
                index = Some(idx);
            }
            let b = sib & 7;
            if !(b == 5 && md == 0) {
                base = Some(b | ((self.rex & 1) << 3));
            }
        } else if rm == 5 && md == 0 {
            rip = true;
        } else {
            base = Some(rm | ((self.rex & 1) << 3));
        }
        let disp = match md {
            1 => self.i8()?,
            2 => self.i32()?,
            _ if rip || base.is_none() => self.i32()?,
            _ => 0,
        };
        let mut text = String::from(if self.cs { "cs:[" } else { "[" });
        let mut parts = 0;
        if rip {
            text.push_str("rip");
            parts += 1;
            self.rip = Some(disp);
        }
        if let Some(b) = base {
            text.push_str(GPR64[usize::from(b)]);
            parts += 1;
        }
        if let Some(i) = index {
            if parts > 0 {
                text.push_str(" + ");
            }
            if scale > 1 {
                let _ = write!(text, "{scale}*");
            }
            text.push_str(GPR64[usize::from(i)]);
            parts += 1;
        }
        if parts == 0 {
            let _ = write!(text, "{disp}");
        } else if disp != 0 {
            let sign = if disp < 0 { '-' } else { '+' };
            let _ = write!(text, " {sign} {}", disp.unsigned_abs());
        }
        text.push(']');
        Some((reg, Rm::Mem(text)))
    }

    fn rm_text(&self, rm: &Rm, file: File, size: Size) -> String {
        match rm {
            Rm::Reg(n) => self.reg_name(file, *n).to_owned(),
            Rm::Mem(m) => format!("{}{m}", size.ptr()),
        }
    }

    /// Immediate of `size` (an 8-bit field when `short`), spelled as the goldens do: byte and
    /// word immediates unsigned, wider ones signed.
    fn imm(&mut self, size: Size, short: bool) -> Option<i64> {
        Some(match (size, short) {
            (Size::B, _) => i64::from(self.u8()?),
            (_, true) => self.i8()?,
            (Size::W, false) => i64::from(u16::from_le_bytes(self.take()?)),
            _ => self.i32()?,
        })
    }

    /// `mnem reg, r/m` (or `mnem r/m, reg` when `store`).
    fn reg_rm(
        &mut self,
        mnem: &str,
        reg: File,
        rm: File,
        size: Size,
        store: bool,
    ) -> Option<String> {
        let (r, m) = self.modrm()?;
        let r = self.reg_name(reg, r);
        let m = self.rm_text(&m, rm, size);
        Some(if store {
            format!("{mnem} {m}, {r}")
        } else {
            format!("{mnem} {r}, {m}")
        })
    }

    /// Register-only, L=0 VEX forms in the 0F38 map (FMA3 and GPR-only BMI1/BMI2).
    fn vex(&mut self) -> Option<(String, Option<i64>)> {
        let (high, low) = (self.u8()?, self.u8()?);
        if high & 0x5f != 0x42 || low & 4 != 0 {
            return None;
        }
        let opcode = self.u8()?;
        let modrm = self.u8()?;
        if modrm & 0xc0 != 0xc0 {
            return None;
        }
        let reg = usize::from(((!high >> 4) & 8) | ((modrm >> 3) & 7));
        let vvvv = usize::from((!low >> 3) & 0xf);
        let rm = usize::from(((!high >> 2) & 8) | (modrm & 7));
        let gpr = if low & 0x80 == 0 { &GPR32 } else { &GPR64 };
        let text = match (opcode, low & 3) {
            (0xbb, 1) if low & 0x80 != 0 => {
                format!("vfmsub231sd {}, {}, {}", XMM[reg], XMM[vvvv], XMM[rm])
            }
            (0xf3, 0) if reg == 1 => format!("blsr {}, {}", gpr[vvvv], gpr[rm]),
            (0xf7, pp @ 1..=3) => {
                let op = ["shlx", "sarx", "shrx"][usize::from(pp - 1)];
                format!("{op} {}, {}, {}", gpr[reg], gpr[rm], gpr[vvvv])
            }
            _ => return None,
        };
        Some((text, None))
    }

    #[expect(clippy::too_many_lines, reason = "one arm per one-byte opcode group")]
    fn insn(&mut self) -> Option<(String, Option<i64>)> {
        let mut op = self.u8()?;
        loop {
            match op {
                0x66 => self.opsize = true,
                0xf2 | 0xf3 => self.rep = Some(op),
                0x2e => self.cs = true,
                _ => break,
            }
            op = self.u8()?;
        }
        if op == 0xc4 && !self.opsize && self.rep.is_none() && !self.cs {
            return self.vex();
        }
        if op & 0xf0 == 0x40 {
            self.rex = op;
            op = self.u8()?;
        }
        if self.rep.is_some() && op != 0x0f {
            return None;
        }
        let gpr = File::Gpr(self.osize());
        let byte = File::Gpr(Size::B);
        let text = match op {
            0x00..0x40 if op & 7 < 6 => {
                let mnem = ALU[usize::from(op >> 3)];
                match op & 7 {
                    0 => self.reg_rm(mnem, byte, byte, Size::B, true)?,
                    1 => self.reg_rm(mnem, gpr, gpr, self.osize(), true)?,
                    2 => self.reg_rm(mnem, byte, byte, Size::B, false)?,
                    3 => self.reg_rm(mnem, gpr, gpr, self.osize(), false)?,
                    4 => format!("{mnem} al, {}", self.imm(Size::B, false)?),
                    _ => format!(
                        "{mnem} {}, {}",
                        self.reg_name(gpr, 0),
                        self.imm(self.osize(), false)?
                    ),
                }
            }
            0x50..0x58 => format!(
                "push {}",
                GPR64[usize::from((op - 0x50) | ((self.rex & 1) << 3))]
            ),
            0x58..0x60 => format!(
                "pop {}",
                GPR64[usize::from((op - 0x58) | ((self.rex & 1) << 3))]
            ),
            0x63 if self.w() => self.reg_rm("movsxd", gpr, File::Gpr(Size::D), Size::D, false)?,
            0x68 => format!("push {}", self.i32()?),
            0x6a => format!("push {}", self.i8()?),
            0x69 | 0x6b => {
                let size = self.osize();
                let rm = self.reg_rm("imul", gpr, gpr, size, false)?;
                format!("{rm}, {}", self.imm(size, op == 0x6b)?)
            }
            0x70..0x80 => {
                let rel = self.i8()?;
                return Some((format!("j{} {rel}", CC[usize::from(op & 15)]), Some(rel)));
            }
            0x80 | 0x81 | 0x83 => {
                let size = if op == 0x80 { Size::B } else { self.osize() };
                let file = if op == 0x80 { byte } else { gpr };
                let (r, m) = self.modrm()?;
                let m = self.rm_text(&m, file, size);
                format!(
                    "{} {m}, {}",
                    ALU[usize::from(r & 7)],
                    self.imm(size, op == 0x83)?
                )
            }
            0x84 => self.reg_rm("test", byte, byte, Size::B, true)?,
            0x85 => self.reg_rm("test", gpr, gpr, self.osize(), true)?,
            0x86 | 0x87 => {
                let (file, size) = if op == 0x86 {
                    (byte, Size::B)
                } else {
                    (gpr, self.osize())
                };
                let (r, m) = self.modrm()?;
                let r = self.reg_name(file, r);
                match m {
                    Rm::Reg(m) => format!("xchg {r}, {}", self.reg_name(file, m)),
                    Rm::Mem(_) => format!("xchg {}, {r}", self.rm_text(&m, file, size)),
                }
            }
            0x88 => self.reg_rm("mov", byte, byte, Size::B, true)?,
            0x89 => self.reg_rm("mov", gpr, gpr, self.osize(), true)?,
            0x8a => self.reg_rm("mov", byte, byte, Size::B, false)?,
            0x8b => self.reg_rm("mov", gpr, gpr, self.osize(), false)?,
            0x8d => {
                let (r, m) = self.modrm()?;
                let Rm::Mem(m) = m else { return None };
                format!("lea {}, {m}", self.reg_name(gpr, r))
            }
            0x90 if self.rex & 1 == 0 => "nop".to_owned(),
            0x90..=0x97 => {
                let r = self.reg_name(gpr, (op - 0x90) | ((self.rex & 1) << 3));
                format!("xchg {}, {r}", self.reg_name(gpr, 0))
            }
            0x99 => match self.osize() {
                Size::Q => "cqo",
                Size::W => "cwd",
                _ => "cdq",
            }
            .to_owned(),
            0xa8 => format!("test al, {}", self.u8()?),
            0xa9 => {
                let size = self.osize();
                format!("test {}, {}", self.reg_name(gpr, 0), self.imm(size, false)?)
            }
            0xb0..0xb8 => {
                let r = self.reg_name(byte, (op - 0xb0) | ((self.rex & 1) << 3));
                format!("mov {r}, {}", self.u8()?)
            }
            0xb8..0xc0 => {
                let r = self.reg_name(gpr, (op - 0xb8) | ((self.rex & 1) << 3));
                match self.osize() {
                    Size::Q => format!("movabs {r}, {}", u64::from_le_bytes(self.take()?)),
                    Size::W => format!("mov {r}, {}", u16::from_le_bytes(self.take()?)),
                    _ => format!("mov {r}, {}", u32::from_le_bytes(self.take()?)),
                }
            }
            0xc0 | 0xc1 | 0xd0..0xd4 => {
                let (file, size) = if op & 1 == 0 {
                    (byte, Size::B)
                } else {
                    (gpr, self.osize())
                };
                let (r, m) = self.modrm()?;
                let mnem = match r & 7 {
                    0 => "rol",
                    1 => "ror",
                    4 => "shl",
                    5 => "shr",
                    7 => "sar",
                    _ => return None,
                };
                let m = self.rm_text(&m, file, size);
                match op {
                    0xc0 | 0xc1 => format!("{mnem} {m}, {}", self.u8()?),
                    0xd0 | 0xd1 => format!("{mnem} {m}"),
                    _ => format!("{mnem} {m}, cl"),
                }
            }
            0xc3 => "ret".to_owned(),
            0xcc => "int3".to_owned(),
            0xc6 | 0xc7 => {
                let size = if op == 0xc6 { Size::B } else { self.osize() };
                let file = if op == 0xc6 { byte } else { gpr };
                let (r, m) = self.modrm()?;
                if r & 7 != 0 {
                    return None;
                }
                let m = self.rm_text(&m, file, size);
                format!("mov {m}, {}", self.imm(size, false)?)
            }
            0xe8 | 0xe9 => {
                let rel = self.i32()?;
                let mnem = if op == 0xe8 { "call" } else { "jmp" };
                return Some((format!("{mnem} {rel}"), Some(rel)));
            }
            0xeb => {
                let rel = self.i8()?;
                return Some((format!("jmp {rel}"), Some(rel)));
            }
            0xf6 | 0xf7 => {
                let size = if op == 0xf6 { Size::B } else { self.osize() };
                let file = if op == 0xf6 { byte } else { gpr };
                let (r, m) = self.modrm()?;
                let m = self.rm_text(&m, file, size);
                let mnem = match r & 7 {
                    0 => return Some((format!("test {m}, {}", self.imm(size, false)?), None)),
                    2 => "not",
                    3 => "neg",
                    4 => "mul",
                    5 => "imul",
                    6 => "div",
                    7 => "idiv",
                    _ => return None,
                };
                format!("{mnem} {m}")
            }
            0xff => {
                let (r, m) = self.modrm()?;
                let mnem = match r & 7 {
                    2 => "call",
                    4 => "jmp",
                    _ => return None,
                };
                format!("{mnem} {}", self.rm_text(&m, File::Gpr(Size::Q), Size::Q))
            }
            0x0f => return self.two_byte(),
            _ => return None,
        };
        Some((text, None))
    }

    fn two_byte(&mut self) -> Option<(String, Option<i64>)> {
        let op = self.u8()?;
        let gpr = File::Gpr(self.osize());
        let size = self.osize();
        let xmm = File::Xmm;
        let text = match (self.rep, self.opsize, op) {
            (None, _, 0x0b) => "ud2".to_owned(),
            (None, _, 0x1f) => {
                let (r, m) = self.modrm()?;
                if r & 7 != 0 {
                    return None;
                }
                format!("nop {}", self.rm_text(&m, gpr, size))
            }
            (None, _, 0x40..0x50) => {
                let mnem = format!("cmov{}", CC[usize::from(op & 15)]);
                self.reg_rm(&mnem, gpr, gpr, size, false)?
            }
            (None, _, 0x80..0x90) => {
                let rel = self.i32()?;
                return Some((format!("j{} {rel}", CC[usize::from(op & 15)]), Some(rel)));
            }
            (None, _, 0x90..0xa0) => {
                let (_, m) = self.modrm()?;
                format!(
                    "set{} {}",
                    CC[usize::from(op & 15)],
                    self.rm_text(&m, File::Gpr(Size::B), Size::B)
                )
            }
            (None, _, 0xa3) => self.reg_rm("bt", gpr, gpr, size, true)?,
            (None, _, 0xba) => {
                let (r, m) = self.modrm()?;
                if r & 7 != 4 {
                    return None;
                }
                let m = self.rm_text(&m, gpr, size);
                format!("bt {m}, {}", self.u8()?)
            }
            (None, _, 0xaf) => self.reg_rm("imul", gpr, gpr, size, false)?,
            (None, _, 0xb6 | 0xbe) => {
                let mnem = if op == 0xb6 { "movzx" } else { "movsx" };
                self.reg_rm(mnem, gpr, File::Gpr(Size::B), Size::B, false)?
            }
            (None, _, 0xb7 | 0xbf) => {
                let mnem = if op == 0xb7 { "movzx" } else { "movsx" };
                self.reg_rm(mnem, gpr, File::Gpr(Size::W), Size::W, false)?
            }
            (None, _, 0xbc) => self.reg_rm("bsf", gpr, gpr, size, false)?,
            (None, _, 0xbd) => self.reg_rm("bsr", gpr, gpr, size, false)?,
            (None, false, 0x28) => self.reg_rm("movaps", xmm, xmm, Size::X, false)?,
            (None, false, 0x54..0x58) => {
                let mnem = ["andps", "andnps", "orps", "xorps"][usize::from(op - 0x54)];
                self.reg_rm(mnem, xmm, xmm, Size::X, false)?
            }
            (None, false, 0x2e) => self.reg_rm("ucomiss", xmm, xmm, Size::D, false)?,
            (None, false, 0x2f) => self.reg_rm("comiss", xmm, xmm, Size::D, false)?,
            (None, true, 0x54..0x58) => {
                let mnem = ["andpd", "andnpd", "orpd", "xorpd"][usize::from(op - 0x54)];
                self.reg_rm(mnem, xmm, xmm, Size::X, false)?
            }
            (None, true, _) if matches!(op, 0x14 | 0x15 | 0x51 | 0x5e) => {
                let mnem = match op {
                    0x14 => "unpcklpd",
                    0x15 => "unpckhpd",
                    0x51 => "sqrtpd",
                    _ => "divpd",
                };
                self.reg_rm(mnem, xmm, xmm, Size::X, false)?
            }
            (None, true, 0x70) => {
                let rm = self.reg_rm("pshufd", xmm, xmm, Size::X, false)?;
                format!("{rm}, {}", self.u8()?)
            }
            (None, true, 0x2e) => self.reg_rm("ucomisd", xmm, xmm, Size::Q, false)?,
            (None, true, 0x2f) => self.reg_rm("comisd", xmm, xmm, Size::Q, false)?,
            (None, true, 0x6e | 0x7e) => {
                let (mnem, file, size) = if self.w() {
                    ("movq", File::Gpr(Size::Q), Size::Q)
                } else {
                    ("movd", File::Gpr(Size::D), Size::D)
                };
                self.reg_rm(mnem, xmm, file, size, op == 0x7e)?
            }
            (None, true, 0x3a) => {
                let (mnem, size) = match self.u8()? {
                    0x0a => ("roundss", Size::D),
                    0x0b => ("roundsd", Size::Q),
                    _ => return None,
                };
                let rm = self.reg_rm(mnem, xmm, xmm, size, false)?;
                format!("{rm}, {}", self.u8()?)
            }
            (Some(0xf2), false, 0x10) => self.reg_rm("movsd", xmm, xmm, Size::Q, false)?,
            (Some(0xf2), false, 0x11) => self.reg_rm("movsd", xmm, xmm, Size::Q, true)?,
            (Some(0xf2), false, 0x2a) => {
                let int = if self.w() { Size::Q } else { Size::D };
                self.reg_rm("cvtsi2sd", xmm, File::Gpr(int), int, false)?
            }
            (Some(0xf2), false, 0x2c | 0x2d) => {
                let mnem = if op == 0x2c { "cvttsd2si" } else { "cvtsd2si" };
                let int = if self.w() { Size::Q } else { Size::D };
                self.reg_rm(mnem, File::Gpr(int), xmm, Size::Q, false)?
            }
            (Some(0xf2), false, 0x51 | 0x58 | 0x59 | 0x5c..0x60) => {
                let mnem = match op {
                    0x51 => "sqrtsd",
                    0x58 => "addsd",
                    0x59 => "mulsd",
                    0x5c => "subsd",
                    0x5d => "minsd",
                    0x5e => "divsd",
                    _ => "maxsd",
                };
                self.reg_rm(mnem, xmm, xmm, Size::Q, false)?
            }
            (Some(0xf2), false, 0x5a) => self.reg_rm("cvtsd2ss", xmm, xmm, Size::Q, false)?,
            (Some(0xf3), false, 0x10) => self.reg_rm("movss", xmm, xmm, Size::D, false)?,
            (Some(0xf3), false, 0x11) => self.reg_rm("movss", xmm, xmm, Size::D, true)?,
            (Some(0xf3), false, 0x2a) => {
                let int = if self.w() { Size::Q } else { Size::D };
                self.reg_rm("cvtsi2ss", xmm, File::Gpr(int), int, false)?
            }
            (Some(0xf3), false, 0x2c | 0x2d) => {
                let mnem = if op == 0x2c { "cvttss2si" } else { "cvtss2si" };
                let int = if self.w() { Size::Q } else { Size::D };
                self.reg_rm(mnem, File::Gpr(int), xmm, Size::D, false)?
            }
            (Some(0xf3), false, 0x5a) => self.reg_rm("cvtss2sd", xmm, xmm, Size::D, false)?,
            (Some(0xf3), false, 0x51 | 0x58 | 0x59 | 0x5c..0x60) => {
                let mnem = match op {
                    0x51 => "sqrtss",
                    0x58 => "addss",
                    0x59 => "mulss",
                    0x5c => "subss",
                    0x5d => "minss",
                    0x5e => "divss",
                    _ => "maxss",
                };
                self.reg_rm(mnem, xmm, xmm, Size::D, false)?
            }
            (Some(0xf3), false, 0xb8 | 0xbc | 0xbd) => {
                let mnem = match op {
                    0xb8 => "popcnt",
                    0xbc => "tzcnt",
                    _ => "lzcnt",
                };
                self.reg_rm(mnem, gpr, gpr, size, false)?
            }
            _ => return None,
        };
        Some((text, None))
    }
}

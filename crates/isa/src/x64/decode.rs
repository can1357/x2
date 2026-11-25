//! Single-instruction decoding for the long-mode profile in [`super::forms`].
//! Prefixes and operand bytes are read only within the architectural 15-byte limit.

use core::fmt::{self, Write as _};

use crate::{Decoded, Text};

mod operand;
mod table;

pub use operand::{DecodedMemory, DecodedRegister, Operand};
use table::Form;

struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    const fn peek(&self) -> Option<u8> {
        self.0.first().copied()
    }

    fn byte(&mut self) -> Option<u8> {
        self.0.split_off_first().copied()
    }

    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (&bytes, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(bytes)
    }
}

#[derive(Default)]
struct Prefixes {
    rex: u8,
    vex: bool,
    pp: u8,
    v: u8,
    l: u8,
    op16: bool,
    addr32: bool,
    rep: u8,
    lock: bool,
    segment: u8,
}

impl Prefixes {
    /// Returns the prefix state, opcode map and primary opcode. VEX extension bits
    /// are normalized to the REX layout so both encodings share the address decoder.
    fn read(c: &mut Cursor<'_>) -> Option<(Self, u8, u8)> {
        let mut p = Self::default();
        let opcode = loop {
            match c.byte()? {
                rex @ 0x40..=0x4f => {
                    p.rex = rex;
                    continue;
                }
                seg @ (0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65) => p.segment = seg,
                0x66 => p.op16 = true,
                0x67 => p.addr32 = true,
                0xf0 => p.lock = true,
                rep @ (0xf2 | 0xf3) => p.rep = rep,
                opcode => break opcode,
            }
            // REX is effective only when adjacent to the opcode (or its escape).
            p.rex = 0;
        };
        if opcode == 0xc4 || opcode == 0xc5 {
            if p.op16 || p.rep != 0 || p.rex != 0 || p.lock {
                return None;
            }
            let first = c.byte()?;
            let (map, last, rxb) = if opcode == 0xc4 {
                let map = first & 0x1f;
                if !(1..=3).contains(&map) {
                    return None;
                }
                (map, c.byte()?, !first >> 5)
            } else {
                (1, first, (!first >> 5) & 4)
            };
            let w = if opcode == 0xc4 { (last >> 4) & 8 } else { 0 };
            p.rex = 0x40 | w | rxb;
            p.vex = true;
            p.pp = last & 3;
            p.l = (last >> 2) & 1;
            p.v = (!last >> 3) & 15;
            return Some((p, map, c.byte()?));
        }
        p.pp = match p.rep {
            0xf3 => 2,
            0xf2 => 3,
            _ => u8::from(p.op16),
        };
        let (map, opcode) = if opcode == 0x0f {
            match c.byte()? {
                0x38 => (2, c.byte()?),
                0x3a => (3, c.byte()?),
                opcode => (1, opcode),
            }
        } else {
            (0, opcode)
        };
        Some((p, map, opcode))
    }
}

/// A decoded x86-64 instruction. Its operands and addressing information are stored inline.
pub struct Instruction {
    /// Number of encoded bytes, including prefixes (1–15).
    pub length: u8,
    form: &'static Form,
    operands: [Operand; 4],
    prefixes: Prefixes,
    map: u8,
    opcode: u8,
}

impl Instruction {
    /// Operands in Intel listing order, without formatting or allocation.
    pub fn operands(&self) -> &[Operand] {
        &self.operands[..self.form.args.len()]
    }

    /// Intel listing mnemonic, without prefixes or operands.
    pub fn mnemonic(&self) -> &'static str {
        let p = &self.prefixes;
        match (self.map, self.opcode, self.form.mnemonic) {
            (0, 0xb8..=0xbf, "mov") if p.rex & 8 != 0 => "movabs",
            (0, 0xa0..=0xa3, "mov") if !p.addr32 => "movabs",
            (3, 0x60, "pcmpestrm") if p.rex & 8 != 0 => "pcmpestrmq",
            (3, 0x61, "pcmpestri") if p.rex & 8 != 0 => "pcmpestriq",
            (3, 0x60, "vpcmpestrm") if p.rex & 8 != 0 => "vpcmpestrmq",
            (3, 0x61, "vpcmpestri") if p.rex & 8 != 0 => "vpcmpestriq",
            (_, _, mnemonic) => mnemonic,
        }
    }

    fn write_prefixes(&self, out: &mut Text) -> fmt::Result {
        let flags = self.form.flags;
        let p = &self.prefixes;
        if flags & table::STRING != 0 {
            if p.addr32 {
                out.write_str("addr32 ")?;
            }
            // STOS, SCAS and INS only access the implicit ES destination, which
            // cannot be overridden. MOVS, CMPS, LODS and OUTS have a source segment.
            if matches!(self.opcode, 0xa4..=0xa7 | 0xac..=0xad | 0x6e..=0x6f) {
                match p.segment {
                    0x64 => out.write_str("fs ")?,
                    0x65 => out.write_str("gs ")?,
                    _ => {}
                }
            }
        }
        if p.rep != 0 {
            let memory_dst = matches!(self.operands[0], Operand::Memory(_));
            let implicit_lock = self.form.mnemonic == "xchg" && memory_dst;
            let release_store = self.form.mnemonic == "mov" && memory_dst;
            let prefix = match p.rep {
                0xf2 if flags & table::XACQUIRE != 0 && (p.lock || implicit_lock) => "xacquire ",
                0xf3 if flags & table::XRELEASE != 0
                    && (p.lock || implicit_lock || release_store) =>
                {
                    "xrelease "
                }
                0xf3 if flags & table::REPNE != 0 => "repe ",
                0xf3 if flags & table::REP != 0 => "rep ",
                0xf2 if flags & table::REPNE != 0 => "repne ",
                0xf2 if flags & table::BND != 0 => "bnd ",
                _ => "",
            };
            out.write_str(prefix)?;
        }
        if p.lock {
            out.write_str("lock ")?;
        }
        if flags & table::NOTRACK != 0 && p.segment == 0x3e {
            out.write_str("notrack ")?;
        }
        Ok(())
    }

    fn write(&self, out: &mut Text) -> fmt::Result {
        self.write_prefixes(out)?;
        out.write_str(self.mnemonic())?;
        for (i, operand) in self.operands().iter().enumerate() {
            out.write_str(if i == 0 { " " } else { ", " })?;
            write!(out, "{operand}")?;
        }
        if matches!(self.form.mnemonic, "blendvps" | "blendvpd" | "pblendvb") {
            out.write_str(", xmm0")?;
        }
        Ok(())
    }
}

/// Decodes the first supported instruction without rendering it. Unsupported, overlong,
/// empty or truncated input returns `None` without consuming a partial instruction.
pub fn instruction(code: &[u8]) -> Option<Instruction> {
    let limit = code.len().min(15);
    let mut c = Cursor(&code[..limit]);
    let (p, map, opcode) = Prefixes::read(&mut c)?;
    let form = table::lookup(&p, map, opcode, c.peek())?;
    if p.lock && (form.flags & table::LOCK == 0 || c.peek()? >= 0xc0) {
        return None;
    }
    let mut operands = [Operand::Unused; 4];
    operand::decode(&p, map, opcode, form, &mut c, &mut operands)?;
    if form.mnemonic == "xchg" && operands[0].is_register() {
        // Opcode+rd exchanges list the accumulator first. ModRM exchanges list
        // reg,r/m for two registers, but retain r/m,reg for a memory exchange.
        operands.swap(0, 1);
    }
    Some(Instruction {
        length: (limit - c.0.len()) as u8,
        form,
        operands,
        prefixes: p,
        map,
        opcode,
    })
}

/// Resolves a direct branch or IP-relative memory operand at `pc` without rendering it.
pub fn relative_target(insn: &Instruction, pc: u64) -> Option<u64> {
    let next = pc.wrapping_add(u64::from(insn.length));
    insn.operands().iter().find_map(|op| op.target(next))
}

/// Decodes one instruction at `pc` or prints the first byte as data. `code` must not be empty.
pub fn decode(code: &[u8], pc: u64) -> Decoded {
    let Some(insn) = instruction(code) else {
        return Decoded::byte(code[0]);
    };
    let mut text = Text::new();
    insn.write(&mut text).expect("bounded x86 instruction text");
    Decoded {
        len: usize::from(insn.length),
        text,
        target: relative_target(&insn, pc),
    }
}

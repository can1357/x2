use core::fmt;

use super::{Instruction, Operand, arrangement, field, gpr, list, scalar, signed};
use crate::arm64::IndexExt;

/// A decoded effective address. Base register 31 is SP; index register 31 is ZR.
/// Displacements and shifts are in bytes and bits respectively, after decoding the scale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Memory {
    /// `[base, #displacement]` (no writeback).
    Offset(u8, i32),
    /// `[base, #displacement]!`.
    Pre(u8, i32),
    /// `[base], #displacement`.
    Post(u8, i32),
    /// `[base], xm` (SIMD structure load).
    PostRegister(u8, u8),
    /// `[base, index{, extend}{ #shift}]`; `Some(0)` preserves an explicit byte shift.
    Index(u8, u8, IndexExt, Option<u8>),
}

impl fmt::Display for Memory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let base = |n: u8| gpr(n.into(), true, true);
        match *self {
            Self::Offset(rn, 0) => write!(f, "[{}]", base(rn)),
            Self::Offset(rn, off) => write!(f, "[{}, #{off}]", base(rn)),
            Self::Pre(rn, off) => write!(f, "[{}, #{off}]!", base(rn)),
            Self::Post(rn, off) => write!(f, "[{}], #{off}", base(rn)),
            Self::PostRegister(rn, rm) => {
                write!(f, "[{}], {}", base(rn), gpr(rm.into(), true, false))
            }
            Self::Index(rn, rm, ext, shift) => {
                let (name, x) = match ext {
                    IndexExt::Uxtw => ("uxtw", false),
                    IndexExt::Lsl => ("lsl", true),
                    IndexExt::Sxtw => ("sxtw", false),
                    IndexExt::Sxtx => ("sxtx", true),
                };
                write!(f, "[{}, {}", base(rn), gpr(rm.into(), x, false))?;
                if ext != IndexExt::Lsl || shift.is_some() {
                    write!(f, ", {name}")?;
                }
                if let Some(shift) = shift {
                    write!(f, " #{shift}")?;
                }
                f.write_str("]")
            }
        }
    }
}

pub(super) fn decode(w: u32) -> Option<Instruction> {
    let rt = field(w, 0, 5);
    let rn = field(w, 5, 5) as u8;
    if let Some(instruction) = atomic(w, rt, rn) {
        return Some(instruction);
    }
    // LD3 (multiple structures): Q selects both total transfer length and arrangement.
    // No-writeback encodings have a fixed zero Rm; post-index Rm=31 implies a byte count.
    if w & 0xbf60_f000 == 0x0c40_4000 {
        let q = field(w, 30, 1);
        let arrangement = arrangement(q != 0, field(w, 10, 2))?;
        let mem = match (field(w, 23, 1), field(w, 16, 5)) {
            (0, 0) => Memory::Offset(rn, 0),
            (0, _) => return None,
            (_, 31) => Memory::Post(rn, 24 << q),
            (_, rm) => Memory::PostRegister(rn, rm as u8),
        };
        return Some(Instruction::new(
            "ld3",
            [list(rt, arrangement, 3), Operand::Memory(mem)],
        ));
    }
    // LD1/ST1 (single structure) and LD1R, without writeback.
    if w & 0xbfbf_2000 == 0x0d00_0000 {
        return single_structure(w, rt, rn);
    }
    match w & 0x3a00_0000 {
        0x2800_0000 => pair(w, rt, rn),
        0x3800_0000 => single(w, rt, rn),
        _ => None,
    }
}

fn atomic(w: u32, rt: u32, rn: u8) -> Option<Instruction> {
    let size = field(w, 30, 2) as usize;
    let data = gpr(rt, size == 3, false);
    let at = Operand::Memory(Memory::Offset(rn, 0));
    let mnemonics = match w & 0x3fff_fc00 {
        0x08df_fc00 => Some(["ldarb", "ldarh", "ldar", "ldar"]),
        0x089f_fc00 => Some(["stlrb", "stlrh", "stlr", "stlr"]),
        0x085f_fc00 => Some(["ldaxrb", "ldaxrh", "ldaxr", "ldaxr"]),
        _ => None,
    };
    if let Some(names) = mnemonics {
        return Some(Instruction::new(names[size], [data, at]));
    }
    let rs = field(w, 16, 5);
    match w & 0x3fe0_fc00 {
        0x0800_fc00 => {
            let name = ["stlxrb", "stlxrh", "stlxr", "stlxr"][size];
            Some(Instruction::new(name, [gpr(rs, false, false), data, at]))
        }
        0x08e0_fc00 => {
            let name = ["casalb", "casalh", "casal", "casal"][size];
            Some(Instruction::new(name, [gpr(rs, size == 3, false), data, at]))
        }
        _ if w & 0x3fe0_0c00 == 0x38e0_0000 => {
            let names = match field(w, 12, 4) {
                0 => ["ldaddalb", "ldaddalh", "ldaddal", "ldaddal"],
                1 => ["ldclralb", "ldclralh", "ldclral", "ldclral"],
                2 => ["ldeoralb", "ldeoralh", "ldeoral", "ldeoral"],
                3 => ["ldsetalb", "ldsetalh", "ldsetal", "ldsetal"],
                8 => ["swpalb", "swpalh", "swpal", "swpal"],
                _ => return None,
            };
            Some(Instruction::new(names[size], [gpr(rs, size == 3, false), data, at]))
        }
        _ => None,
    }
}

fn single_structure(w: u32, rt: u32, rn: u8) -> Option<Instruction> {
    let q = field(w, 30, 1);
    let load = field(w, 22, 1) != 0;
    let s = field(w, 12, 1);
    let size = field(w, 10, 2);
    let mem = Operand::Memory(Memory::Offset(rn, 0));
    let (element, index) = match field(w, 14, 2) {
        0 => ('b', q << 3 | s << 2 | size),
        1 if size & 1 == 0 => ('h', q << 2 | s << 1 | size >> 1),
        2 if size == 0 => ('s', q << 1 | s),
        2 if size == 1 && s == 0 => ('d', q),
        3 if load && s == 0 => {
            let list = list(rt, arrangement(q != 0, size)?, 1);
            return Some(Instruction::new("ld1r", [list, mem]));
        }
        _ => return None,
    };
    let name = if load { "ld1" } else { "st1" };
    Some(Instruction::new(name, [Operand::LaneList(rt as u8, element, index as u8), mem]))
}

fn pair(w: u32, rt: u32, rn: u8) -> Option<Instruction> {
    let size = field(w, 30, 2);
    let fp = field(w, 26, 1) != 0;
    let load = field(w, 22, 1) != 0;
    let (name, scale) = match (size, fp, load) {
        (0, false, _) => (if load { "ldp" } else { "stp" }, 2),
        (1, false, true) => ("ldpsw", 2),
        (2, false, _) | (1, true, _) => (if load { "ldp" } else { "stp" }, 3),
        _ => return None,
    };
    let off = (signed(w, 15, 7) as i32) << scale;
    let address = match field(w, 23, 2) {
        1 => Memory::Post(rn, off),
        2 => Memory::Offset(rn, off),
        3 => Memory::Pre(rn, off),
        _ => return None, // non-temporal pair, not an LDP/STP
    };
    let reg = |r| {
        if fp {
            scalar(r, 'd')
        } else {
            gpr(r, size != 0, false)
        }
    };
    Some(Instruction::new(
        name,
        [reg(rt), reg(field(w, 10, 5)), Operand::Memory(address)],
    ))
}

fn single(w: u32, rt: u32, rn: u8) -> Option<Instruction> {
    let size = field(w, 30, 2);
    let opc = field(w, 22, 2);
    let fp = field(w, 26, 1) != 0;
    let unsigned = field(w, 24, 1) != 0;
    let (data, scale, names) = if fp {
        let (kind, scale) = match (size, opc) {
            (2, 0 | 1) => ('s', 2),
            (3, 0 | 1) => ('d', 3),
            (0, 2 | 3) => ('q', 4),
            _ => return None,
        };
        (
            scalar(rt, kind),
            scale,
            if opc & 1 == 0 {
                ("str", "stur")
            } else {
                ("ldr", "ldur")
            },
        )
    } else {
        let names = match (size, opc) {
            (0, 0) => ("strb", "sturb"),
            (1, 0) => ("strh", "sturh"),
            (2 | 3, 0) => ("str", "stur"),
            (0, 1) => ("ldrb", "ldurb"),
            (1, 1) => ("ldrh", "ldurh"),
            (2 | 3, 1) => ("ldr", "ldur"),
            (0, 2 | 3) => ("ldrsb", "ldursb"),
            (1, 2 | 3) => ("ldrsh", "ldursh"),
            (2, 2) => ("ldrsw", "ldursw"),
            _ => return None,
        };
        (gpr(rt, size == 3 || opc == 2, false), size, names)
    };
    let (name, mem) = if unsigned {
        (
            names.0,
            Memory::Offset(rn, (field(w, 10, 12) << scale) as i32),
        )
    } else {
        let mode = field(w, 10, 2);
        if field(w, 21, 1) == 0 {
            let off = signed(w, 12, 9) as i32;
            match mode {
                0 => (names.1, Memory::Offset(rn, off)),
                1 => (names.0, Memory::Post(rn, off)),
                3 => (names.0, Memory::Pre(rn, off)),
                _ => return None, // unprivileged access
            }
        } else {
            if mode != 2 {
                return None;
            }
            let ext = match field(w, 13, 3) {
                2 => IndexExt::Uxtw,
                3 => IndexExt::Lsl,
                6 => IndexExt::Sxtw,
                7 => IndexExt::Sxtx,
                _ => return None,
            };
            let rm = field(w, 16, 5) as u8;
            let shift = (field(w, 12, 1) != 0).then_some(scale as u8);
            (names.0, Memory::Index(rn, rm, ext, shift))
        }
    };
    Some(Instruction::new(name, [data, Operand::Memory(mem)]))
}

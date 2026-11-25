//! Integer data processing: decode the encoding class before choosing its preferred alias.

use super::{COND, Instruction, Operand, field, gpr, signed};
use crate::arm64::{Width, decode_logical_imm};

const ADD_SUB: [&str; 4] = ["add", "adds", "sub", "subs"];
const SHIFT: [&str; 4] = ["lsl", "lsr", "asr", "ror"];
const MIN_MAX: [&str; 4] = ["smax", "umax", "smin", "umin"];

fn imm(n: u32) -> Operand {
    Operand::Imm(i64::from(n))
}

fn shifted(ins: Instruction, kind: u32, amount: u32) -> Instruction {
    if kind == 0 && amount == 0 {
        ins
    } else {
        ins.with(Operand::Modifier(SHIFT[kind as usize], Some(amount)))
    }
}

pub(super) fn decode(w: u32) -> Option<Instruction> {
    let x = w >> 31 != 0;
    let rd = field(w, 0, 5);
    let rn = field(w, 5, 5);
    let rm = field(w, 16, 5);
    match field(w, 24, 5) {
        0x11 if field(w, 23, 1) == 0 => Some(add_immediate(w, x, rd, rn)),
        0x11 if w & 0x7ff0_0000 == 0x11c0_0000 => {
            let opc = field(w, 18, 2);
            let value = if opc & 1 == 0 {
                signed(w, 10, 8)
            } else {
                i64::from(field(w, 10, 8))
            };
            Some(Instruction::new(
                MIN_MAX[opc as usize],
                [gpr(rd, x, false), gpr(rn, x, false), Operand::Imm(value)],
            ))
        }
        0x12 if field(w, 23, 1) == 0 => logical_immediate(w, x, rd, rn),
        0x12 => move_wide(w, x, rd),
        0x13 => bitfield_or_extract(w, x, rd, rn, rm),
        0x0a => logical_register(w, x, rd, rn, rm),
        0x0b => add_register(w, x, rd, rn, rm),
        0x1a => other_register(w, x, rd, rn, rm),
        0x1b if field(w, 29, 2) == 0 => multiply(w, x, rd, rn, rm),
        _ => None,
    }
}

fn add_immediate(w: u32, x: bool, rd: u32, rn: u32) -> Instruction {
    let opc = field(w, 29, 2);
    let n = field(w, 10, 12);
    let shift = field(w, 22, 1) * 12;
    let set = opc & 1 != 0;
    let dst = gpr(rd, x, !set);
    let src = gpr(rn, x, true);
    if opc == 0 && n == 0 && shift == 0 && (rd == 31 || rn == 31) {
        return Instruction::new("mov", [dst, src]);
    }
    let ins = if set && rd == 31 {
        Instruction::new(if opc == 3 { "cmp" } else { "cmn" }, [src, imm(n)])
    } else {
        Instruction::new(ADD_SUB[opc as usize], [dst, src, imm(n)])
    };
    shifted(ins, 0, shift)
}

/// A logical immediate also expressible by MOVZ or MOVN must disassemble as ORR,
/// not MOV: assembling the alias would otherwise choose a different encoding.
fn overlaps_move_wide(value: u64, width_mask: u64) -> bool {
    let one_half = |v: u64| v.leading_zeros() / 16 + v.trailing_zeros() / 16 >= 3;
    one_half(value) || one_half(!value & width_mask)
}

fn width_mask(x: bool) -> u64 {
    if x { u64::MAX } else { u64::from(u32::MAX) }
}

fn logical_immediate(w: u32, x: bool, rd: u32, rn: u32) -> Option<Instruction> {
    let width = if x { Width::X } else { Width::W };
    let value = decode_logical_imm(field(w, 10, 13), width)?;
    let opc = field(w, 29, 2);
    let dst = gpr(rd, x, opc != 3);
    let src = gpr(rn, x, false);
    Some(if opc == 3 && rd == 31 {
        Instruction::new("tst", [src, Operand::Hex(value)])
    } else if opc == 1 && rn == 31 && !overlaps_move_wide(value, width_mask(x)) {
        Instruction::new("mov", [dst, Operand::Hex(value)])
    } else {
        Instruction::new(
            ["and", "orr", "eor", "ands"][opc as usize],
            [dst, src, Operand::Hex(value)],
        )
    })
}

fn move_wide(w: u32, x: bool, rd: u32) -> Option<Instruction> {
    let opc = field(w, 29, 2);
    let shift = field(w, 21, 2) * 16;
    let n = field(w, 5, 16);
    if opc == 1 || (!x && shift >= 32) {
        return None;
    }
    let dst = gpr(rd, x, false);
    // A zero field with a nonzero shift would lose that shift in the MOV alias.
    // A 32-bit MOVN of 0xffff would instead assemble to MOVZ in the other half.
    if (n != 0 || shift == 0) && (opc == 2 || (opc == 0 && (x || n != 0xffff))) {
        let bits = u64::from(n) << shift;
        let value = if opc == 0 {
            !bits & width_mask(x)
        } else {
            bits
        };
        return Some(Instruction::new("mov", [dst, Operand::UInt(value)]));
    }
    let name = match opc {
        0 => "movn",
        2 => "movz",
        _ => "movk",
    };
    Some(shifted(Instruction::new(name, [dst, imm(n)]), 0, shift))
}

fn bitfield_or_extract(w: u32, x: bool, rd: u32, rn: u32, rm: u32) -> Option<Instruction> {
    let size = if x { 64 } else { 32 };
    let s = field(w, 10, 6);
    if (field(w, 22, 1) != 0) != x || s >= size {
        return None;
    }
    let dst = gpr(rd, x, false);
    let src = gpr(rn, x, false);
    if field(w, 23, 1) != 0 {
        if w & 0x6020_0000 != 0 {
            return None;
        }
        return Some(if rn == rm {
            Instruction::new("ror", [dst, src, imm(s)])
        } else {
            Instruction::new("extr", [dst, src, gpr(rm, x, false), imm(s)])
        });
    }
    let opc = field(w, 29, 2);
    let r = field(w, 16, 6);
    if opc == 3 || r >= size {
        return None;
    }
    if opc != 1 {
        let signed = opc == 0;
        if r == 0 {
            let extend = match (signed, x, s) {
                (true, _, 7) => Some("sxtb"),
                (true, _, 15) => Some("sxth"),
                (true, true, 31) => Some("sxtw"),
                (false, false, 7) => Some("uxtb"),
                (false, false, 15) => Some("uxth"),
                _ => None,
            };
            if let Some(name) = extend {
                return Some(Instruction::new(name, [dst, gpr(rn, false, false)]));
            }
        }
        if s == size - 1 {
            return Some(Instruction::new(
                if signed { "asr" } else { "lsr" },
                [dst, src, imm(r)],
            ));
        }
        if !signed && s + 1 == r {
            return Some(Instruction::new("lsl", [dst, src, imm(size - r)]));
        }
    }
    Some(if r > s {
        let lsb = imm(size - r);
        let width = imm(s + 1);
        if opc == 1 && rn == 31 {
            Instruction::new("bfc", [dst, lsb, width])
        } else {
            Instruction::new(
                ["sbfiz", "bfi", "ubfiz"][opc as usize],
                [dst, src, lsb, width],
            )
        }
    } else {
        Instruction::new(
            ["sbfx", "bfxil", "ubfx"][opc as usize],
            [dst, src, imm(r), imm(s - r + 1)],
        )
    })
}

fn logical_register(w: u32, x: bool, rd: u32, rn: u32, rm: u32) -> Option<Instruction> {
    let kind = field(w, 22, 2);
    let amount = field(w, 10, 6);
    if !x && amount >= 32 {
        return None;
    }
    let dst = gpr(rd, x, false);
    let src = gpr(rn, x, false);
    let rhs = gpr(rm, x, false);
    let opc = field(w, 29, 2) << 1 | field(w, 21, 1);
    let ins = match opc {
        2 if rn == 31 && kind == 0 && amount == 0 => Instruction::new("mov", [dst, rhs]),
        3 if rn == 31 => Instruction::new("mvn", [dst, rhs]),
        6 if rd == 31 => Instruction::new("tst", [src, rhs]),
        _ => Instruction::new(
            ["and", "bic", "orr", "orn", "eor", "eon", "ands", "bics"][opc as usize],
            [dst, src, rhs],
        ),
    };
    Some(shifted(ins, kind, amount))
}

fn add_register(w: u32, x: bool, rd: u32, rn: u32, rm: u32) -> Option<Instruction> {
    let opc = field(w, 29, 2);
    let kind = field(w, 22, 2);
    let extended = field(w, 21, 1) != 0;
    let set = opc & 1 != 0;
    let dst = gpr(rd, x, extended && !set);
    let src = gpr(rn, x, extended);
    let option = field(w, 13, 3);
    let rhs = gpr(rm, x && (!extended || option & 3 == 3), false);
    let ins = if set && rd == 31 {
        Instruction::new(if opc == 3 { "cmp" } else { "cmn" }, [src, rhs])
    } else if !extended && opc >= 2 && rn == 31 {
        Instruction::new(if set { "negs" } else { "neg" }, [dst, rhs])
    } else {
        Instruction::new(ADD_SUB[opc as usize], [dst, src, rhs])
    };
    if !extended {
        let amount = field(w, 10, 6);
        return (kind != 3 && (x || amount < 32)).then(|| shifted(ins, kind, amount));
    }
    let amount = field(w, 10, 3);
    if kind != 0 || amount > 4 {
        return None;
    }
    // With SP, an identity unsigned extension is printed as a shift (omitted for zero).
    if ((rd == 31 && !set) || rn == 31) && option == if x { 3 } else { 2 } {
        return Some(shifted(ins, 0, amount));
    }
    let extend = [
        "uxtb", "uxth", "uxtw", "uxtx", "sxtb", "sxth", "sxtw", "sxtx",
    ];
    Some(ins.with(Operand::Modifier(
        extend[option as usize],
        (amount != 0).then_some(amount),
    )))
}

fn other_register(w: u32, x: bool, rd: u32, rn: u32, rm: u32) -> Option<Instruction> {
    let dst = gpr(rd, x, false);
    let src = gpr(rn, x, false);
    let rhs = gpr(rm, x, false);
    let opcode = field(w, 10, 6);
    if w & 0x7fff_0000 == 0x5ac0_0000 {
        let name = match (opcode, x) {
            (0, _) => "rbit",
            (2, false) | (3, true) => "rev",
            (4, _) => "clz",
            (5, _) => "cls",
            (6, _) => "ctz",
            (7, _) => "cnt",
            (8, _) => "abs",
            _ => return None,
        };
        return Some(Instruction::new(name, [dst, src]));
    }
    if w & 0x7fe0_0000 == 0x1ac0_0000 {
        let name = match opcode {
            2 => "udiv",
            3 => "sdiv",
            8..=11 => SHIFT[(opcode - 8) as usize],
            24..=27 => MIN_MAX[(opcode - 24) as usize],
            _ => return None,
        };
        return Some(Instruction::new(name, [dst, src, rhs]));
    }
    let cond = field(w, 12, 4) as usize;
    if w & 0x3fe0_0800 == 0x1a80_0000 {
        let op = (field(w, 30, 1) << 1 | field(w, 10, 1)) as usize;
        if op != 0 && rn == rm && cond < 14 {
            let inv = Operand::Name(COND[cond ^ 1]);
            return Some(if rn == 31 && op != 3 {
                Instruction::new(if op == 1 { "cset" } else { "csetm" }, [dst, inv])
            } else {
                Instruction::new(["cinc", "cinv", "cneg"][op - 1], [dst, src, inv])
            });
        }
        return Some(Instruction::new(
            ["csel", "csinc", "csinv", "csneg"][op],
            [dst, src, rhs, Operand::Name(COND[cond])],
        ));
    }
    if w & 0x3fe0_0410 == 0x3a40_0000 {
        let name = if field(w, 30, 1) != 0 { "ccmp" } else { "ccmn" };
        let rhs = if field(w, 11, 1) != 0 { imm(rm) } else { rhs };
        return Some(Instruction::new(
            name,
            [src, rhs, imm(field(w, 0, 4)), Operand::Name(COND[cond])],
        ));
    }
    None
}

fn multiply(w: u32, x: bool, rd: u32, rn: u32, rm: u32) -> Option<Instruction> {
    let ra = field(w, 10, 5);
    let sub = field(w, 15, 1) != 0;
    let op = field(w, 21, 3);
    let dst = gpr(rd, x, false);
    let (name, alias, long) = match (op, sub, x) {
        (0, false, _) => ("madd", "mul", false),
        (0, true, _) => ("msub", "mneg", false),
        (1, false, true) => ("smaddl", "smull", true),
        (1, true, true) => ("smsubl", "smnegl", true),
        (5, false, true) => ("umaddl", "umull", true),
        (5, true, true) => ("umsubl", "umnegl", true),
        (2 | 6, false, true) if ra == 31 => {
            let name = if op == 2 { "smulh" } else { "umulh" };
            return Some(Instruction::new(
                name,
                [dst, gpr(rn, true, false), gpr(rm, true, false)],
            ));
        }
        _ => return None,
    };
    let src = gpr(rn, x && !long, false);
    let rhs = gpr(rm, x && !long, false);
    Some(if ra == 31 {
        Instruction::new(alias, [dst, src, rhs])
    } else {
        Instruction::new(name, [dst, src, rhs, gpr(ra, x, false)])
    })
}

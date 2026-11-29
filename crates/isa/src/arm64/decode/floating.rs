//! Scalar FP and Advanced SIMD data-processing forms in the x2 profile.

use super::{COND, Instruction, Operand, arrangement, field, gpr, lane, list, scalar, vector};

pub(super) fn decode(w: u32) -> Option<Instruction> {
    let rd = field(w, 0, 5);
    let rn = field(w, 5, 5);
    let rm = field(w, 16, 5);
    if w & 0x5000_0000 == 0x1000_0000 {
        scalar_fp(w, rd, rn, rm)
    } else {
        simd(w, rd, rn, rm)
    }
}

fn scalar_fp(w: u32, rd: u32, rn: u32, rm: u32) -> Option<Instruction> {
    let x = w >> 31 != 0;
    let double = field(w, 22, 1) != 0;
    let fp = |n| scalar(n, if double { 'd' } else { 's' });
    let gp = |n| gpr(n, x, false);
    // S and D share the opcodes below apart from bit 22 (bit 23 must still be zero).
    let sd = w & !0x0040_0000;
    if sd & 0xffe0_0c00 == 0x1e20_0800 {
        let names = [
            "fmul", "fdiv", "fadd", "fsub", "fmax", "fmin", "fmaxnm", "fminnm", "fnmul",
        ];
        let name = names.get(field(w, 12, 4) as usize)?;
        return Some(Instruction::new(name, [fp(rd), fp(rn), fp(rm)]));
    }
    if sd & 0xffe0_7c00 == 0x1e20_4000 {
        let name = match field(w, 15, 6) {
            0 => "fmov",
            1 => "fabs",
            2 => "fneg",
            3 => "fsqrt",
            4 if double => return Some(Instruction::new("fcvt", [scalar(rd, 's'), fp(rn)])),
            5 if !double => return Some(Instruction::new("fcvt", [scalar(rd, 'd'), fp(rn)])),
            8 => "frintn",
            9 => "frintp",
            10 => "frintm",
            11 => "frintz",
            12 => "frinta",
            14 => "frintx",
            15 => "frinti",
            _ => return None,
        };
        return Some(Instruction::new(name, [fp(rd), fp(rn)]));
    }
    if sd & 0xffe0_fc07 == 0x1e20_2000 {
        let name = if field(w, 4, 1) == 0 { "fcmp" } else { "fcmpe" };
        let rhs = match (field(w, 3, 1), rm) {
            (0, _) => fp(rm),
            (_, 0) => Operand::Float(0.0),
            _ => return None,
        };
        return Some(Instruction::new(name, [fp(rn), rhs]));
    }
    if sd & 0xffe0_0c00 == 0x1e20_0c00 {
        let cond = Operand::Name(COND[field(w, 12, 4) as usize]);
        return Some(Instruction::new("fcsel", [fp(rd), fp(rn), fp(rm), cond]));
    }
    match sd & 0xffe0_8000 {
        op @ (0x1f00_0000 | 0x1f20_8000) => {
            let name = if op == 0x1f00_0000 { "fmadd" } else { "fnmsub" };
            return Some(Instruction::new(
                name,
                [fp(rd), fp(rn), fp(rm), fp(field(w, 10, 5))],
            ));
        }
        _ => {}
    }
    if sd & 0xffe0_1fe0 == 0x1e20_1000 {
        // VFPExpandImm: a:NOT(b):Replicate(b,8):cdefgh followed by 48 zeros.
        let imm = u64::from(field(w, 13, 8));
        let exponent = if imm & 0x40 == 0 { 0x100 } else { 0xff };
        let bits = (imm & 0x80) << 56 | exponent << 54 | (imm & 0x3f) << 48;
        return Some(Instruction::new(
            "fmov",
            [fp(rd), Operand::Float(f64::from_bits(bits))],
        ));
    }
    if w & 0x7ffe_0000 == 0x1e42_0000 {
        let fbits = 64 - field(w, 10, 6);
        if !x && fbits > 32 {
            return None;
        }
        let name = if field(w, 16, 1) == 0 {
            "scvtf"
        } else {
            "ucvtf"
        };
        return Some(Instruction::new(
            name,
            [fp(rd), gp(rn), Operand::Imm(i64::from(fbits))],
        ));
    }
    if sd & 0x7fe0_fc00 == 0x1e20_0000 {
        let name = match rm {
            0b00010 => return Some(Instruction::new("scvtf", [fp(rd), gp(rn)])),
            0b00011 => return Some(Instruction::new("ucvtf", [fp(rd), gp(rn)])),
            0b00110 if x == double => return Some(Instruction::new("fmov", [gp(rd), fp(rn)])),
            0b00111 if x == double => return Some(Instruction::new("fmov", [fp(rd), gp(rn)])),
            0b00000 => "fcvtns",
            0b00001 => "fcvtnu",
            0b00100 => "fcvtas",
            0b00101 => "fcvtau",
            0b01000 => "fcvtps",
            0b01001 => "fcvtpu",
            0b10000 => "fcvtms",
            0b10001 => "fcvtmu",
            0b11000 => "fcvtzs",
            0b11001 => "fcvtzu",
            _ => return None,
        };
        return Some(Instruction::new(name, [gp(rd), fp(rn)]));
    }
    None
}

const ELEMENT: [char; 4] = ['b', 'h', 's', 'd'];

fn simd(w: u32, rd: u32, rn: u32, rm: u32) -> Option<Instruction> {
    let q = field(w, 30, 1) != 0;
    let size = field(w, 22, 2);
    let bytes = if q { "16b" } else { "8b" };
    let three =
        |name, arr| Instruction::new(name, [vector(rd, arr), vector(rn, arr), vector(rm, arr)]);
    match w & 0xbf20_fc00 {
        0x0e20_8400 => return Some(three("add", arrangement(q, size)?)),
        0x2e20_8400 => return Some(three("sub", arrangement(q, size)?)),
        0x2e20_8c00 => return Some(three("cmeq", arrangement(q, size)?)),
        0x2e20_3400 => return Some(three("cmhi", arrangement(q, size)?)),
        0x0e20_0c00 => return Some(three("sqadd", arrangement(q, size)?)),
        0x0e00_3800 => return Some(three("zip1", arrangement(q, size)?)),
        _ => {}
    }
    if w & 0xbfe0_fc00 == 0x2e60_1c00 {
        return Some(three("bsl", bytes));
    }
    if w & 0xbfff_fc00 == 0x0e20_5800 {
        return Some(Instruction::new(
            "cnt",
            [vector(rd, bytes), vector(rn, bytes)],
        ));
    }
    let reduction = match w & 0xbf3f_fc00 {
        0x0e31_b800 => Some("addv"),
        0x2e30_a800 => Some("umaxv"),
        0x2e31_a800 => Some("uminv"),
        _ => None,
    };
    if let Some(name) = reduction {
        if size >= 3 || (size == 2 && !q) {
            return None;
        }
        let arr = arrangement(q, size)?;
        return Some(Instruction::new(
            name,
            [scalar(rd, ELEMENT[size as usize]), vector(rn, arr)],
        ));
    }
    if w & 0xbfbf_fc00 == 0x2ea1_f800 {
        let arr = arrangement(q, 2 + field(w, 22, 1))?;
        return Some(Instruction::new(
            "fsqrt",
            [vector(rd, arr), vector(rn, arr)],
        ));
    }
    if w & 0xbfa0_fc00 == 0x2e20_fc00 {
        return Some(three("fdiv", arrangement(q, 2 + field(w, 22, 1))?));
    }
    if w & 0xbf80_f400 == 0x0f80_1000 {
        // Indexed S uses H:L; indexed D uses H and requires L=0.
        let h = field(w, 11, 1);
        let l = field(w, 21, 1);
        let index = if size == 2 {
            (h << 1) | l
        } else if l == 0 {
            h
        } else {
            return None;
        };
        let arr = arrangement(q, size)?;
        return Some(Instruction::new(
            "fmla",
            [
                vector(rd, arr),
                vector(rn, arr),
                lane(rm, ELEMENT[size as usize], index),
            ],
        ));
    }
    if w & 0xbfe0_9c00 == 0x0e00_0000 {
        let table = list(rn, "16b", 1 + field(w, 13, 2));
        return Some(Instruction::new(
            "tbl",
            [vector(rd, bytes), table, vector(rm, bytes)],
        ));
    }
    if w & 0xfff8_fc00 == 0x2f00_e400 {
        // Each immediate bit selects an entire byte, rather than a bit within Dd.
        let mask = field(w, 16, 3) << 5 | field(w, 5, 5);
        let value = (0..8).fold(0, |v, i| v | (u64::from(mask >> i & 1) * 0xff) << (8 * i));
        return Some(Instruction::new(
            "movi",
            [scalar(rd, 'd'), Operand::Hex(value)],
        ));
    }
    // Copy instructions encode element size in the lowest set bit of imm5,
    // and the lane number in the bits above that bit.
    let elem_size = rm.trailing_zeros();
    let &element = ELEMENT.get(elem_size as usize)?;
    let index = rm >> (elem_size + 1);
    if w & 0xbfe0_fc00 == 0x0e00_0c00 {
        return Some(Instruction::new(
            "dup",
            [
                vector(rd, arrangement(q, elem_size)?),
                gpr(rn, elem_size == 3, false),
            ],
        ));
    }
    if w & 0xbfe0_fc00 == 0x0e00_0400 {
        let arr = arrangement(q, elem_size)?;
        return Some(Instruction::new(
            "dup",
            [vector(rd, arr), lane(rn, element, index)],
        ));
    }
    if w & 0xffe0_fc00 == 0x5e00_0400 {
        return Some(Instruction::new(
            "mov",
            [scalar(rd, element), lane(rn, element, index)],
        ));
    }
    if w & 0xffe0_8400 == 0x6e00_0400 {
        let src = field(w, 11, 4) >> elem_size;
        return Some(Instruction::new(
            "mov",
            [lane(rd, element, index), lane(rn, element, src)],
        ));
    }
    if w & 0xffe0_fc00 == 0x0e00_3c00 && elem_size < 3 {
        let name = if elem_size == 2 { "mov" } else { "umov" };
        return Some(Instruction::new(
            name,
            [gpr(rd, false, false), lane(rn, element, index)],
        ));
    }
    None
}

//! Scalar FP and Advanced SIMD data-processing forms in the x2 profile.

use super::{
    COND, Instruction, Operand, arrangement, field, gpr, lane, scalar, vector,
};
use crate::arm64::{
    Fpr, VecBin, VecElem, VecNarrow, VecShiftImm, VecUn, fcvt_half, vec_bin, vec_narrow,
    vec_shift_imm, vec_un, vec_wide,
};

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
    if w & 0xbfe0_fc00 == 0x0ea0_1c00 {
        return Some(if rn == rm {
            Instruction::new("mov", [vector(rd, bytes), vector(rn, bytes)])
        } else {
            three("orr", bytes)
        });
    }
    if w & 0xbff8_fc00 == 0x0f00_e400 {
        let imm8 = field(w, 16, 3) << 5 | field(w, 5, 5);
        return Some(Instruction::new(
            "movi",
            [vector(rd, bytes), Operand::Hex(u64::from(imm8))],
        ));
    }
    if w & 0x9f80_fc00 == 0x0f00_a400 && field(w, 19, 4) != 0 {
        // SSHLL/USHLL: the highest set bit of immh selects the source size.
        let immh = field(w, 19, 4);
        let src = immh.ilog2();
        let shift = field(w, 16, 7) - (8 << src);
        let unsigned = field(w, 29, 1) != 0;
        let name = match (unsigned, q, shift) {
            (false, false, 0) => "sxtl",
            (false, true, 0) => "sxtl2",
            (true, false, 0) => "uxtl",
            (true, true, 0) => "uxtl2",
            (false, false, _) => "sshll",
            (false, true, _) => "sshll2",
            (true, false, _) => "ushll",
            (true, true, _) => "ushll2",
        };
        let insn = Instruction::new(
            name,
            [vector(rd, arrangement(true, src + 1)?), vector(rn, arrangement(q, src)?)],
        );
        return Some(if shift == 0 { insn } else { insn.with(Operand::UInt(u64::from(shift))) });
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
        let table = Operand::Table(rn as u8, (1 + field(w, 13, 2)) as u8);
        return Some(Instruction::new(
            "tbl",
            [vector(rd, bytes), table, vector(rm, bytes)],
        ));
    }
    if w & 0xbff8_fc00 == 0x2f00_e400 {
        // Each immediate bit selects an entire byte, rather than a bit within Dd.
        let mask = field(w, 16, 3) << 5 | field(w, 5, 5);
        let value = (0..8).fold(0, |v, i| v | (u64::from(mask >> i & 1) * 0xff) << (8 * i));
        let dest = if q { vector(rd, "2d") } else { scalar(rd, 'd') };
        return Some(Instruction::new("movi", [dest, Operand::Hex(value)]));
    }
    // The three- and two-register arithmetic forms.
    if let Some(insn) = vector_ops(w) {
        return Some(insn);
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
    // UMOV: `w` for B/H/S, and `x` for S (with Q) and D.
    if w & 0xbfe0_fc00 == 0x0e00_3c00 && (elem_size == 2 || (elem_size == 3) == q) {
        let name = if elem_size >= 2 { "mov" } else { "umov" };
        return Some(Instruction::new(
            name,
            [gpr(rd, q && elem_size >= 2, false), lane(rn, element, index)],
        ));
    }
    if w & 0xbfe0_fc00 == 0x0e00_2c00 && elem_size < 2 + u32::from(q) {
        return Some(Instruction::new(
            "smov",
            [gpr(rd, q, false), lane(rn, element, index)],
        ));
    }
    if w & 0xffe0_fc00 == 0x4e00_1c00 {
        return Some(Instruction::new(
            "mov",
            [lane(rd, element, index), gpr(rn, elem_size == 3, false)],
        ));
    }
    None
}

// -------------------------------------------------------------------------------------------
// The vector operations the arm64 backend emits, decoded from the same tables the encoders
// are built from.

/// The three-register forms' operand fields: `Q`, `size`, `Rm`, `Rn`, `Rd`.
const THREE_MASK: u32 = 0xbf20_fc00;
/// The two-register forms' operand fields: `Q`, `size`, `Rn`, `Rd`.
const TWO_MASK: u32 = 0xbf3f_fc00;
/// The float forms, whose one-bit `sz` field leaves bit 23 to the opcode.
const THREESZ_MASK: u32 = 0xbfa0_fc00;
/// The same for the two-register float forms.
const TWOSZ_MASK: u32 = 0xbfbf_fc00;
/// The three-register forms whose bits 23-22 are opcode rather than a lane arrangement: the
/// bitwise operations and the widening multiplies.
const THREE_FIXED_MASK: u32 = 0xbfe0_fc00;
/// The same for the two-register bitwise forms.
const TWOF_MASK: u32 = 0xbfff_fc00;
/// The narrow and half-precision conversions, whose two-bit `size`/`sz` field is part of the
/// opcode rather than a lane arrangement: `Q`, `Rn`, `Rd` are the operands.
const HALF_MASK: u32 = 0xbfef_fc00;
/// The shifted-immediate forms' operand fields: `Q`, `immh`, `immb`, `Rn`, `Rd`.
const SHF_MASK: u32 = 0xbf80_fc00;

/// The lane size of the two-bit `size` field.
const SIZES: [VecElem; 4] = [VecElem::B, VecElem::H, VecElem::S, VecElem::D];

/// The arrangement of a decoded operand.
fn lanes(q: bool, elem: VecElem) -> Option<&'static str> {
    arrangement(q, elem.log2())
}

/// Decodes the three-register, two-register, shifted-immediate and 64-bit-multiply forms.
fn vector_ops(w: u32) -> Option<Instruction> {
    let zero = Fpr::d(0)?;
    let (raw, q) = (field(w, 22, 2), field(w, 30, 1) != 0);
    let (rn, rm, rd) = (field(w, 5, 5), field(w, 16, 5), field(w, 0, 5));
    let operand = |reg: u32, elem: VecElem, full: bool| Some(vector(reg, lanes(full, elem)?));
    for op in VecBin::ALL {
        let mask = if op.float_sz() {
            THREESZ_MASK
        } else if op.has_size() {
            THREE_MASK
        } else {
            THREE_FIXED_MASK
        };
        if w & mask != vec_bin(op, VecElem::B, true, zero, zero, zero) & mask {
            continue;
        }
        let (elem, full) = if !op.has_size() {
            (VecElem::B, q)
        } else if op.float_sz() {
            (if raw & 1 == 1 { VecElem::D } else { VecElem::S }, true)
        } else {
            (SIZES[raw as usize], q)
        };
        return Some(Instruction::new(
            op.name(),
            [operand(rd, elem, full)?, operand(rn, elem, full)?, operand(rm, elem, full)?],
        ));
    }
    for op in VecUn::ALL {
        // The lane reductions name a scalar destination and are decoded above.
        if matches!(op, VecUn::Addv | VecUn::Umaxv | VecUn::Uminv) {
            continue;
        }
        let mask = if op.float_sz() {
            TWOSZ_MASK
        } else if op.has_size() {
            TWO_MASK
        } else {
            TWOF_MASK
        };
        if w & mask != vec_un(op, VecElem::B, true, zero, zero) & mask {
            continue;
        }
        let (elem, full) = if !op.has_size() {
            (VecElem::B, q)
        } else if op.float_sz() {
            (if raw & 1 == 1 { VecElem::D } else { VecElem::S }, true)
        } else {
            (SIZES[raw as usize], q)
        };
        // The pairwise-add-long forms widen: the destination holds lanes one size up.
        let (dest, source) = if matches!(op, VecUn::Saddlp | VecUn::Uaddlp) {
            (SIZES[elem.log2() as usize + 1], elem)
        } else {
            (elem, elem)
        };
        if matches!(op, VecUn::CmeqZero) {
            return Some(Instruction::new(
                op.name(),
                [operand(rd, dest, full)?, operand(rn, source, full)?, Operand::Imm(0)],
            ));
        }
        return Some(Instruction::new(
            op.name(),
            [operand(rd, dest, full)?, operand(rn, source, full)?],
        ));
    }
    // The widening multiplies (`smull`/`umull` and their `…2` halves).
    for (signed, name) in [(true, "smull"), (false, "umull")] {
        for (index, from) in SIZES.iter().copied().enumerate().take(3) {
            for high in [false, true] {
                if high != q
                    || w & THREE_FIXED_MASK
                        != vec_wide(signed, high, from, zero, zero, zero).ok()? & THREE_FIXED_MASK
                {
                    continue;
                }
                let dest = SIZES[index + 1];
                return Some(Instruction::new(
                    if high { concat2(name) } else { name },
                    [
                        vector(rd, arrangement(true, dest.log2())?),
                        vector(rn, arrangement(high, from.log2())?),
                        vector(rm, arrangement(high, from.log2())?),
                    ],
                ));
            }
        }
    }
    // The saturating narrows (`sqxtn`/`sqxtun`/`uqxtn` and their `…2` halves).
    for (kind, name) in [
        (VecNarrow::Signed, "sqxtn"),
        (VecNarrow::SignedToUnsigned, "sqxtun"),
        (VecNarrow::Unsigned, "uqxtn"),
    ] {
        for (index, from) in SIZES.iter().copied().enumerate().skip(1) {
            for high in [false, true] {
                // `Q` selects the half and is a masked-out operand bit.
                if high != q || w & HALF_MASK != vec_narrow(kind, high, from, zero, zero).ok()? & HALF_MASK {
                    continue;
                }
                let dest = SIZES[index - 1];
                return Some(Instruction::new(
                    if high { concat2(name) } else { name },
                    [
                        vector(rd, arrangement(high, dest.log2())?),
                        vector(rn, arrangement(true, from.log2())?),
                    ],
                ));
            }
        }
    }
    // `fcvtn`/`fcvtl`: only the half-precision (`sz == 1`) forms are emitted.
    for (narrow, name) in [(true, "fcvtn"), (false, "fcvtl")] {
        if w & HALF_MASK != fcvt_half(narrow, zero, zero) & HALF_MASK {
            continue;
        }
        let (dest, source) = if narrow { ("2s", "2d") } else { ("2d", "2s") };
        return Some(Instruction::new(name, [vector(rd, dest), vector(rn, source)]));
    }
    // The shifted immediates: `immh:immb` counts up from the lane width for `shl` and down
    // from twice it for the right shifts.
    let immh = field(w, 19, 4);
    if immh == 0 {
        return None;
    }
    let size = immh.ilog2();
    let esize = 8u32 << size;
    let imm = immh << 3 | field(w, 16, 3);
    for op in [VecShiftImm::Shl, VecShiftImm::Sshr, VecShiftImm::Ushr] {
        // Any in-range amount has the same fixed bits, and the right shifts reject zero.
        let canonical = vec_shift_imm(op, SIZES[size as usize], true, zero, zero, 1).ok()?;
        if w & SHF_MASK != canonical & SHF_MASK {
            continue;
        }
        let amount = match op {
            VecShiftImm::Shl => imm - esize,
            _ => 2 * esize - imm,
        };
        let name = match op {
            VecShiftImm::Shl => "shl",
            VecShiftImm::Sshr => "sshr",
            VecShiftImm::Ushr => "ushr",
        };
        return Some(Instruction::new(
            name,
            [
                vector(rd, arrangement(q, size)?),
                vector(rn, arrangement(q, size)?),
                Operand::UInt(u64::from(amount)),
            ],
        ));
    }
    None
}

/// `name` with the `…2` suffix of the high-half forms.
fn concat2(name: &'static str) -> &'static str {
    match name {
        "sqxtn" => "sqxtn2",
        "sqxtun" => "sqxtun2",
        "uqxtn" => "uqxtn2",
        "smull" => "smull2",
        "umull" => "umull2",
        _ => name,
    }
}

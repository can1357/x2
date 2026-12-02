use super::{DirectBranch, Instruction, Operand, field, gpr, scalar, signed};

const BRANCH_COND: [&str; 16] = [
    "b.eq", "b.ne", "b.hs", "b.lo", "b.mi", "b.pl", "b.vs", "b.vc", "b.hi", "b.ls", "b.ge", "b.lt",
    "b.gt", "b.le", "b.al", "b.nv",
];

fn relative(mut insn: Instruction, base: u64, offset: i64) -> Instruction {
    insn.target = Some(base.wrapping_add_signed(offset));
    insn.with(Operand::Imm(offset))
}

pub(super) const fn is_adr(w: u32) -> bool {
    w & 0x1f00_0000 == 0x1000_0000
}

/// ADRP truncates the PC to its page before adding a signed displacement in pages.
const fn adr_address(w: u32, pc: u64) -> (u64, i64) {
    let imm = (signed(w, 5, 19) << 2) | field(w, 29, 2) as i64;
    if w >> 31 == 0 {
        (pc, imm)
    } else {
        (pc & !0xfff, imm << 12)
    }
}

pub(super) fn adr(w: u32, pc: u64) -> Instruction {
    let name = if w >> 31 == 0 { "adr" } else { "adrp" };
    let (base, offset) = adr_address(w, pc);
    relative(
        Instruction::new(name, [gpr(w & 31, true, false)]),
        base,
        offset,
    )
}

pub(super) const fn is_literal(w: u32) -> bool {
    w & 0x3b00_0000 == 0x1800_0000
}

const fn literal_offset(w: u32) -> Option<i64> {
    // opc=11 denotes PRFM for an integer register and is unallocated for SIMD/FP.
    if w & 0xc400_0000 == 0xc400_0000 {
        None
    } else {
        Some(signed(w, 5, 19) << 2)
    }
}

/// Absolute destination of a direct branch, PC-relative address or literal access, without
/// constructing a listing or decoding unrelated operands. ADRP uses the containing page.
pub const fn relative_target(w: u32, pc: u64) -> Option<u64> {
    let (base, offset) = if let Some(branch) = DirectBranch::decode(w) {
        (pc, branch.offset(w))
    } else if is_adr(w) {
        adr_address(w, pc)
    } else if is_literal(w)
        && let Some(offset) = literal_offset(w)
    {
        (pc, offset)
    } else {
        return None;
    };
    Some(base.wrapping_add_signed(offset))
}

fn prefetch(op: u32) -> Operand {
    const NAMES: [[&str; 6]; 3] = [
        [
            "pldl1keep",
            "pldl1strm",
            "pldl2keep",
            "pldl2strm",
            "pldl3keep",
            "pldl3strm",
        ],
        [
            "plil1keep",
            "plil1strm",
            "plil2keep",
            "plil2strm",
            "plil3keep",
            "plil3strm",
        ],
        [
            "pstl1keep",
            "pstl1strm",
            "pstl2keep",
            "pstl2strm",
            "pstl3keep",
            "pstl3strm",
        ],
    ];
    match NAMES
        .get((op >> 3) as usize)
        .and_then(|levels| levels.get((op & 7) as usize))
    {
        Some(&name) => Operand::Name(name),
        None => Operand::UInt(op.into()),
    }
}

pub(super) fn literal(w: u32, pc: u64) -> Option<Instruction> {
    let offset = literal_offset(w)?;
    let rt = w & 31;
    let (name, dest) = match (w >> 30, field(w, 26, 1)) {
        (0, 0) => ("ldr", gpr(rt, false, false)),
        (1, 0) => ("ldr", gpr(rt, true, false)),
        (2, 0) => ("ldrsw", gpr(rt, true, false)),
        (3, 0) => ("prfm", prefetch(rt)),
        (0, _) => ("ldr", scalar(rt, 's')),
        (1, _) => ("ldr", scalar(rt, 'd')),
        (2, _) => ("ldr", scalar(rt, 'q')),
        _ => unreachable!("literal_offset rejects unallocated SIMD opc"),
    };
    Some(relative(Instruction::new(name, [dest]), pc, offset))
}

fn barrier_option(n: u32) -> Operand {
    const NAMES: [&str; 16] = [
        "", "oshld", "oshst", "osh", "", "nshld", "nshst", "nsh", "", "ishld", "ishst", "ish", "",
        "ld", "st", "sy",
    ];
    match NAMES[n as usize] {
        "" => Operand::UInt(n.into()),
        name => Operand::Name(name),
    }
}

pub(super) fn decode(w: u32, pc: u64) -> Option<Instruction> {
    let sf = w >> 31 != 0;
    let rt = gpr(w & 31, sf, false);
    if let Some(branch) = DirectBranch::decode(w) {
        let nonzero = field(w, 24, 1) != 0;
        let insn = match branch {
            DirectBranch::Unconditional => Instruction::new(if sf { "bl" } else { "b" }, []),
            DirectBranch::Conditional => Instruction::new(BRANCH_COND[(w & 15) as usize], []),
            DirectBranch::Compare => Instruction::new(if nonzero { "cbnz" } else { "cbz" }, [rt]),
            DirectBranch::Test => Instruction::new(
                if nonzero { "tbnz" } else { "tbz" },
                [
                    rt,
                    Operand::UInt(u64::from((w >> 31 << 5) | field(w, 19, 5))),
                ],
            ),
        };
        return Some(relative(insn, pc, branch.offset(w)));
    }
    let rn = field(w, 5, 5);
    let insn = match w & !0x3e0 {
        0xd61f_0000 => Instruction::new("br", [gpr(rn, true, false)]),
        0xd63f_0000 => Instruction::new("blr", [gpr(rn, true, false)]),
        0xd65f_0000 if rn == 30 => Instruction::new("ret", []),
        0xd65f_0000 => Instruction::new("ret", [gpr(rn, true, false)]),
        _ if w == 0xd503_201f => Instruction::new("nop", []),
        _ if w & 0xffe0_001f == 0xd420_0000 => {
            Instruction::new("brk", [Operand::UInt(field(w, 5, 16).into())])
        }
        0xd503_3f5f => Instruction::new("clrex", []),
        _ if w & !0xf00 == 0xd503_30bf => Instruction::new("dmb", [barrier_option(field(w, 8, 4))]),
        _ if w == 0xd503_3fdf => Instruction::new("isb", []),
        _ if w & !0xf00 == 0xd503_30df => {
            Instruction::new("isb", [Operand::UInt(field(w, 8, 4).into())])
        }
        _ if w & !31 == 0xd53b_d040 => Instruction::new(
            "mrs",
            [gpr(w & 31, true, false), Operand::Name("tpidr_el0")],
        ),
        _ => return None,
    };
    Some(insn)
}

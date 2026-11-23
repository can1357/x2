//! `AArch64` instruction encoder writing machine code backwards into a byte buffer.
//!
//! The trace assembler walks the IR from the last instruction to the first (LuaJIT's
//! `lj_asm.c` model), so [`Emitter`] fills its buffer *backwards*: every instruction word is
//! placed immediately below the previously emitted one and the cursor ([`Emitter::pos`]) moves
//! toward index 0. The finished code is `buf[pos..]`. A branch emitted at the cursor sits at
//! address [`Emitter::addr`] minus 4, so its displacement to code that is already emitted (later
//! in execution order) is known when it is encoded.
//!
//! Encoding is split in two layers. Free functions (`add_imm`, `ldst`, `b_cond`, ...) build
//! one instruction word and validate every operand, returning [`EmitError`] for an operand the
//! form cannot encode (an `sp` where only `xzr` is allowed, an immediate outside its field, a
//! misaligned or out-of-range displacement); they never produce a wrong word. [`Emitter`]
//! places words ([`Emitter::put`]), multi-instruction sequences ([`Emitter::load_imm`]) and
//! branches to absolute addresses. [`branch_target`] and [`retarget`] read and rewrite the
//! displacement of an already emitted branch (trace linking, exit patching).
//!
//! Scope: A64 integer instructions in 32- and 64-bit sizes, loads and stores of every integer
//! size and of doubles, scalar double-precision floating point (no single precision, no
//! fused multiply-add: results must match CPython's separately rounded arithmetic), and the
//! branch, system and PC-relative forms the backend needs. Register 31 is either `sp` or the
//! zero register depending on the operand: [`Gpr::SP`] and [`Gpr::ZR`] are distinct values
//! and each operand accepts only the one its encoding means. Encodings are those of the system
//! assembler (`clang -target arm64-apple-macos`), checked by the golden tests.
//!
//! A full buffer is sticky: once a word does not fit nothing more is written and
//! [`Emitter::finish`] reports [`EmitError::Full`].

use crate::target::arm64::Cssc;

/// A general-purpose register operand: `x0`-`x30`, the stack pointer or the zero register.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Gpr(u8);

impl Gpr {
    /// The stack pointer (`sp`/`wsp`), encoded as 31 where an operand allows it.
    pub const SP: Self = Self(32);
    /// The zero register (`xzr`/`wzr`), encoded as 31 where an operand allows it.
    pub const ZR: Self = Self(33);
    /// `x16` (`ip0`).
    pub const X16: Self = Self(16);
    /// `x17` (`ip1`).
    pub const X17: Self = Self(17);
    /// `x18`, the platform register (reserved on Darwin).
    pub const X18: Self = Self(18);
    /// `x19`.
    pub const X19: Self = Self(19);
    /// `x20`.
    pub const X20: Self = Self(20);
    /// `x29`, the frame pointer.
    pub const FP: Self = Self(29);
    /// `x30`, the link register.
    pub const LR: Self = Self(30);

    /// The register `x<n>` for `n` in `0..=30`.
    pub const fn x(n: u8) -> Option<Self> {
        if n <= 30 { Some(Self(n)) } else { None }
    }

    /// The 5-bit field value (31 for both `sp` and the zero register).
    pub const fn code(self) -> u32 {
        if self.0 > 30 { 31 } else { self.0 as u32 }
    }

    /// The register number `0..=30`, or `None` for `sp` and the zero register.
    pub const fn number(self) -> Option<u8> {
        if self.0 <= 30 { Some(self.0) } else { None }
    }

    const fn is_sp(self) -> bool {
        self.0 == 32
    }

    const fn is_zr(self) -> bool {
        self.0 == 33
    }
}

/// A floating-point register `d0`-`d31` (only the low 64 bits are used).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Fpr(u8);

impl Fpr {
    /// The register `d<n>` for `n` in `0..=31`.
    pub const fn d(n: u8) -> Option<Self> {
        if n <= 31 { Some(Self(n)) } else { None }
    }

    /// The 5-bit field value.
    pub const fn code(self) -> u32 {
        self.0 as u32
    }
}

/// The operand size of an integer instruction.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Width {
    /// 32-bit (`w` registers).
    W,
    /// 64-bit (`x` registers).
    X,
}

impl Width {
    const fn sf(self) -> u32 {
        match self {
            Self::W => 0,
            Self::X => 1 << 31,
        }
    }

    /// The number of bits.
    pub const fn bits(self) -> u32 {
        match self {
            Self::W => 32,
            Self::X => 64,
        }
    }
}

/// A condition code; the discriminant is the 4-bit encoding.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum Cond {
    /// Equal (`Z`).
    Eq = 0,
    /// Not equal.
    Ne = 1,
    /// Unsigned higher or same (carry set).
    Hs = 2,
    /// Unsigned lower (carry clear).
    Lo = 3,
    /// Negative.
    Mi = 4,
    /// Positive or zero.
    Pl = 5,
    /// Overflow.
    Vs = 6,
    /// No overflow.
    Vc = 7,
    /// Unsigned higher.
    Hi = 8,
    /// Unsigned lower or same.
    Ls = 9,
    /// Signed greater or equal.
    Ge = 10,
    /// Signed less than.
    Lt = 11,
    /// Signed greater than.
    Gt = 12,
    /// Signed less or equal.
    Le = 13,
    /// Always.
    Al = 14,
    /// Always (the `nv` encoding behaves as `al`).
    Nv = 15,
}

impl Cond {
    /// Every condition in encoding order.
    pub const ALL: [Self; 16] = [
        Self::Eq,
        Self::Ne,
        Self::Hs,
        Self::Lo,
        Self::Mi,
        Self::Pl,
        Self::Vs,
        Self::Vc,
        Self::Hi,
        Self::Ls,
        Self::Ge,
        Self::Lt,
        Self::Gt,
        Self::Le,
        Self::Al,
        Self::Nv,
    ];

    /// The 4-bit encoding.
    pub const fn code(self) -> u32 {
        self as u32
    }

    /// The condition with encoding `code & 15`.
    pub const fn from_code(code: u32) -> Self {
        Self::ALL[(code & 15) as usize]
    }

    /// The opposite condition (flips the low bit; `al` and `nv` swap).
    pub const fn invert(self) -> Self {
        Self::from_code(self.code() ^ 1)
    }

    /// The assembler suffix (`eq`, `hs`, ...).
    pub const fn name(self) -> &'static str {
        const NAMES: [&str; 16] = [
            "eq", "ne", "hs", "lo", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le",
            "al", "nv",
        ];
        NAMES[self as usize]
    }
}

/// A register shift; the discriminant is the 2-bit encoding.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum Shift {
    /// Logical shift left.
    Lsl = 0,
    /// Logical shift right.
    Lsr = 1,
    /// Arithmetic shift right.
    Asr = 2,
    /// Rotate right (logical instructions only).
    Ror = 3,
}

/// A register extension for add/sub (extended register); the discriminant is `option`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum Extend {
    /// Zero-extend the low byte.
    Uxtb = 0,
    /// Zero-extend the low halfword.
    Uxth = 1,
    /// Zero-extend the low word.
    Uxtw = 2,
    /// No extension (64-bit).
    Uxtx = 3,
    /// Sign-extend the low byte.
    Sxtb = 4,
    /// Sign-extend the low halfword.
    Sxth = 5,
    /// Sign-extend the low word.
    Sxtw = 6,
    /// No extension, signed (64-bit).
    Sxtx = 7,
}

/// An error from encoding or emitting code.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum EmitError {
    /// The buffer has no room for the instruction; nothing further was written.
    Full,
    /// A register operand is not allowed in that position (for example `sp` as a shifted
    /// register, or the zero register as a base).
    Register,
    /// An immediate does not fit its field or has no encoding (logical and FP immediates).
    Immediate,
    /// A branch, literal or address displacement is outside the encodable range.
    OutOfRange,
    /// A displacement is not a multiple of the instruction's scale.
    Misaligned,
}

/// An error from reading or patching an already emitted branch.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PatchError {
    /// The word at the offset is not `b`, `bl`, `b.cond`, `cbz`, `cbnz`, `tbz` or `tbnz`.
    NotBranch,
    /// The offset is misaligned or the word extends past the end of the code slice.
    OutOfBounds,
    /// The new target does not fit the branch's displacement field or is misaligned.
    OutOfRange,
}

macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(value) => value,
            Err(error) => return Err(error),
        }
    };
}

/// A register field that may be the zero register but not `sp`.
const fn rz(reg: Gpr) -> Result<u32, EmitError> {
    if reg.is_sp() {
        Err(EmitError::Register)
    } else {
        Ok(reg.code())
    }
}

/// A register field that may be `sp` but not the zero register.
const fn rs(reg: Gpr) -> Result<u32, EmitError> {
    if reg.is_zr() {
        Err(EmitError::Register)
    } else {
        Ok(reg.code())
    }
}

const fn fits_signed(value: i64, bits: u32) -> bool {
    let limit = 1i64 << (bits - 1);
    value >= -limit && value < limit
}

/// The low `bits` bits of `value`.
const fn field(value: i64, bits: u32) -> u32 {
    (value as u64 & ((1u64 << bits) - 1)) as u32
}

// -------------------------------------------------------------------------------------------
// Add and subtract.

/// The four add/subtract operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum AddSub {
    /// `add`.
    Add,
    /// `adds` (sets flags).
    Adds,
    /// `sub`.
    Sub,
    /// `subs` (sets flags).
    Subs,
}

impl AddSub {
    const fn bits(self) -> u32 {
        match self {
            Self::Add => 0,
            Self::Adds => 1 << 29,
            Self::Sub => 1 << 30,
            Self::Subs => 3 << 29,
        }
    }

    const fn sets_flags(self) -> bool {
        matches!(self, Self::Adds | Self::Subs)
    }

    /// The destination field: `sp` for the plain forms, the zero register for flag setters.
    const fn rd(self, rd: Gpr) -> Result<u32, EmitError> {
        if self.sets_flags() { rz(rd) } else { rs(rd) }
    }
}

/// `op rd, rn, #imm12{, lsl #12}` (`rn` and, without flags, `rd` may be `sp`).
pub const fn add_imm(
    op: AddSub,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    imm12: u32,
    lsl12: bool,
) -> Result<u32, EmitError> {
    if imm12 > 0xfff {
        return Err(EmitError::Immediate);
    }
    let rd = tri!(op.rd(rd));
    let rn = tri!(rs(rn));
    Ok(0x1100_0000 | w.sf() | op.bits() | (lsl12 as u32) << 22 | imm12 << 10 | rn << 5 | rd)
}

/// `op rd, rn, #imm` choosing the unshifted or `lsl #12` form; `imm` must fit one of them.
pub const fn add_imm_any(
    op: AddSub,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    imm: u64,
) -> Result<u32, EmitError> {
    if imm <= 0xfff {
        add_imm(op, w, rd, rn, imm as u32, false)
    } else if imm & 0xfff == 0 && imm >> 12 <= 0xfff {
        add_imm(op, w, rd, rn, (imm >> 12) as u32, true)
    } else {
        Err(EmitError::Immediate)
    }
}

/// `op rd, rn, rm{, shift #amount}` (no `sp`; `ror` is not allowed).
pub const fn add_shifted(
    op: AddSub,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    rm: Gpr,
    shift: Shift,
    amount: u32,
) -> Result<u32, EmitError> {
    if matches!(shift, Shift::Ror) || amount >= w.bits() {
        return Err(EmitError::Immediate);
    }
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    let rm = tri!(rz(rm));
    Ok(0x0b00_0000
        | w.sf()
        | op.bits()
        | (shift as u32) << 22
        | rm << 16
        | amount << 10
        | rn << 5
        | rd)
}

/// `op rd, rn, rm, extend{ #amount}` (`amount` 0-4; `rn` and, without flags, `rd` may be
/// `sp`; `rm` is a `w` register unless the extension is `uxtx`/`sxtx`).
pub const fn add_extended(
    op: AddSub,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    rm: Gpr,
    extend: Extend,
    amount: u32,
) -> Result<u32, EmitError> {
    if amount > 4 {
        return Err(EmitError::Immediate);
    }
    let rd = tri!(op.rd(rd));
    let rn = tri!(rs(rn));
    let rm = tri!(rz(rm));
    Ok(0x0b20_0000
        | w.sf()
        | op.bits()
        | rm << 16
        | (extend as u32) << 13
        | amount << 10
        | rn << 5
        | rd)
}

/// `cmp rn, #imm12{, lsl #12}` (`subs zr, rn, #imm`).
pub const fn cmp_imm(w: Width, rn: Gpr, imm12: u32, lsl12: bool) -> Result<u32, EmitError> {
    add_imm(AddSub::Subs, w, Gpr::ZR, rn, imm12, lsl12)
}

/// `cmn rn, #imm12{, lsl #12}` (`adds zr, rn, #imm`).
pub const fn cmn_imm(w: Width, rn: Gpr, imm12: u32, lsl12: bool) -> Result<u32, EmitError> {
    add_imm(AddSub::Adds, w, Gpr::ZR, rn, imm12, lsl12)
}

/// `cmp rn, rm{, shift #amount}`.
pub const fn cmp(w: Width, rn: Gpr, rm: Gpr, shift: Shift, amount: u32) -> Result<u32, EmitError> {
    add_shifted(AddSub::Subs, w, Gpr::ZR, rn, rm, shift, amount)
}

/// `cmn rn, rm{, shift #amount}`.
pub const fn cmn(w: Width, rn: Gpr, rm: Gpr, shift: Shift, amount: u32) -> Result<u32, EmitError> {
    add_shifted(AddSub::Adds, w, Gpr::ZR, rn, rm, shift, amount)
}

/// `neg rd, rm{, shift #amount}` (`sub rd, zr, rm`), or `negs` when `flags`.
pub const fn neg(
    w: Width,
    flags: bool,
    rd: Gpr,
    rm: Gpr,
    shift: Shift,
    amount: u32,
) -> Result<u32, EmitError> {
    let op = if flags { AddSub::Subs } else { AddSub::Sub };
    add_shifted(op, w, rd, Gpr::ZR, rm, shift, amount)
}

/// `mov rd, rn`: `add rd, rn, #0` when either is `sp`, otherwise `orr rd, zr, rn`.
pub const fn mov(w: Width, rd: Gpr, rn: Gpr) -> Result<u32, EmitError> {
    if rd.is_sp() || rn.is_sp() {
        add_imm(AddSub::Add, w, rd, rn, 0, false)
    } else {
        logical_reg(Logic::Orr, w, rd, Gpr::ZR, rn, Shift::Lsl, 0)
    }
}

// -------------------------------------------------------------------------------------------
// Logical operations.

/// The logical operations; `Bic`, `Orn`, `Eon` and `Bics` exist only in register form.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Logic {
    /// `and`.
    And,
    /// `bic` (and not).
    Bic,
    /// `orr`.
    Orr,
    /// `orn` (or not).
    Orn,
    /// `eor`.
    Eor,
    /// `eon` (exclusive or not).
    Eon,
    /// `ands` (sets flags).
    Ands,
    /// `bics` (sets flags).
    Bics,
}

impl Logic {
    /// `opc << 29 | N << 21` of the shifted-register form.
    const fn bits(self) -> u32 {
        match self {
            Self::And => 0,
            Self::Bic => 1 << 21,
            Self::Orr => 1 << 29,
            Self::Orn => 1 << 29 | 1 << 21,
            Self::Eor => 2 << 29,
            Self::Eon => 2 << 29 | 1 << 21,
            Self::Ands => 3 << 29,
            Self::Bics => 3 << 29 | 1 << 21,
        }
    }
}

/// Encodes `value` as the 13-bit `N:immr:imms` logical (bitmask) immediate of width `w`.
///
/// Returns `None` when the value has no encoding (0, all ones, or not a rotated run of ones
/// replicated across equal elements). 32-bit values must have the upper 32 bits clear.
pub const fn encode_logical_imm(value: u64, w: Width) -> Option<u32> {
    let value = match w {
        Width::X => value,
        Width::W => {
            if value >> 32 != 0 {
                return None;
            }
            value | value << 32
        }
    };
    if value == 0 || value == u64::MAX {
        return None;
    }
    // The smallest element size whose replication reproduces the value.
    let mut size = 64u32;
    while size > 2 {
        let half = size / 2;
        let mask = (1u64 << half) - 1;
        if (value & mask) != ((value >> half) & mask) {
            break;
        }
        size = half;
    }
    let mask = if size == 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    };
    let element = value & mask;
    // The rotation right that would bring a run of ones to bit 0: past the trailing zeros, or,
    // when the run wraps around bit 0, past its part at the top of the element.
    let ones = element.count_ones();
    let rotation = if element & 1 == 0 {
        element.trailing_zeros()
    } else {
        (size - (element << (64 - size)).leading_ones()) % size
    };
    if rotate_right(element, rotation, size) != (1u64 << ones) - 1 {
        return None;
    }
    // `rotation` rotates right to normalise; the instruction rotates the normalised run right
    // by immr to produce the element.
    let immr = (size - rotation) % size;
    let imms = (!(size * 2 - 1) & 0x3f) | (ones - 1);
    let n = (size == 64) as u32;
    Some(n << 12 | immr << 6 | imms)
}

const fn rotate_right(element: u64, amount: u32, size: u32) -> u64 {
    if amount == 0 {
        return element;
    }
    let mask = if size == 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    };
    ((element >> amount) | (element << (size - amount))) & mask
}

/// Decodes a 13-bit `N:immr:imms` logical immediate field for width `w`, or `None` when the
/// field is reserved.
pub const fn decode_logical_imm(bits: u32, w: Width) -> Option<u64> {
    let n = (bits >> 12) & 1;
    let immr = (bits >> 6) & 0x3f;
    let imms = bits & 0x3f;
    if matches!(w, Width::W) && n != 0 {
        return None;
    }
    let combined = n << 6 | (!imms & 0x3f);
    if combined == 0 {
        return None;
    }
    let len = combined.ilog2();
    if len == 0 {
        return None;
    }
    let size = 1u32 << len;
    let levels = size - 1;
    let s = imms & levels;
    let r = immr & levels;
    if s == levels {
        return None;
    }
    let element = rotate_right((1u64 << (s + 1)) - 1, r, size);
    let mut value = element;
    let mut width = size;
    while width < 64 {
        value |= value << width;
        width *= 2;
    }
    Some(match w {
        Width::X => value,
        Width::W => value & 0xffff_ffff,
    })
}

/// `op rd, rn, #imm` for `and`, `orr`, `eor` and `ands` (`rd` may be `sp` except for `ands`).
pub const fn logical_imm(
    op: Logic,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    imm: u64,
) -> Result<u32, EmitError> {
    let opc = match op {
        Logic::And => 0,
        Logic::Orr => 1 << 29,
        Logic::Eor => 2 << 29,
        Logic::Ands => 3 << 29,
        _ => return Err(EmitError::Immediate),
    };
    let Some(bits) = encode_logical_imm(imm, w) else {
        return Err(EmitError::Immediate);
    };
    let rd = tri!(if matches!(op, Logic::Ands) {
        rz(rd)
    } else {
        rs(rd)
    });
    let rn = tri!(rz(rn));
    Ok(0x1200_0000 | w.sf() | opc | bits << 10 | rn << 5 | rd)
}

/// `op rd, rn, rm{, shift #amount}` for every logical operation (no `sp`).
pub const fn logical_reg(
    op: Logic,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    rm: Gpr,
    shift: Shift,
    amount: u32,
) -> Result<u32, EmitError> {
    if amount >= w.bits() {
        return Err(EmitError::Immediate);
    }
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    let rm = tri!(rz(rm));
    Ok(0x0a00_0000
        | w.sf()
        | op.bits()
        | (shift as u32) << 22
        | rm << 16
        | amount << 10
        | rn << 5
        | rd)
}

/// `tst rn, #imm` (`ands zr, rn, #imm`).
pub const fn tst_imm(w: Width, rn: Gpr, imm: u64) -> Result<u32, EmitError> {
    logical_imm(Logic::Ands, w, Gpr::ZR, rn, imm)
}

/// `tst rn, rm{, shift #amount}`.
pub const fn tst(w: Width, rn: Gpr, rm: Gpr, shift: Shift, amount: u32) -> Result<u32, EmitError> {
    logical_reg(Logic::Ands, w, Gpr::ZR, rn, rm, shift, amount)
}

/// `mvn rd, rm{, shift #amount}` (`orn rd, zr, rm`).
pub const fn mvn(w: Width, rd: Gpr, rm: Gpr, shift: Shift, amount: u32) -> Result<u32, EmitError> {
    logical_reg(Logic::Orn, w, rd, Gpr::ZR, rm, shift, amount)
}

// -------------------------------------------------------------------------------------------
// Move wide and constants.

/// The move-wide operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MoveWide {
    /// `movn`: the inverted shifted immediate.
    Movn,
    /// `movz`: the shifted immediate, other bits zero.
    Movz,
    /// `movk`: replace one halfword, keep the rest.
    Movk,
}

/// `op rd, #imm16, lsl #shift` (`shift` 0 or 16, and 32 or 48 for `x`).
pub const fn move_wide(
    op: MoveWide,
    w: Width,
    rd: Gpr,
    imm16: u16,
    shift: u32,
) -> Result<u32, EmitError> {
    if shift % 16 != 0 || shift >= w.bits() {
        return Err(EmitError::Immediate);
    }
    let opc = match op {
        MoveWide::Movn => 0,
        MoveWide::Movz => 2 << 29,
        MoveWide::Movk => 3 << 29,
    };
    let rd = tri!(rz(rd));
    Ok(0x1280_0000 | w.sf() | opc | (shift / 16) << 21 | (imm16 as u32) << 5 | rd)
}

/// The instructions of a constant load, in execution order (at most four words).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ImmSequence {
    words: [u32; 4],
    len: usize,
}

impl ImmSequence {
    /// The instruction words in execution order.
    pub fn words(&self) -> &[u32] {
        &self.words[..self.len]
    }

    /// The number of instructions.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the sequence is empty (never true for a built sequence).
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    const fn push(&mut self, word: u32) {
        self.words[self.len] = word;
        self.len += 1;
    }
}

const fn halfword(value: u64, index: u32) -> u16 {
    (value >> (16 * index)) as u16
}

/// Instructions for `movz`/`movn` + `movk` with the given filler halfword (0 or 0xffff).
const fn wide_count(value: u64, filler: u16, halves: u32) -> u32 {
    let mut count = 0;
    let mut index = 0;
    while index < halves {
        if halfword(value, index) != filler {
            count += 1;
        }
        index += 1;
    }
    if count == 0 { 1 } else { count }
}

/// The shortest instruction sequence that sets `rd` to `value`.
///
/// Candidates are `movz`/`movn` followed by `movk` for the remaining halfwords (in 32-bit form
/// when the value fits 32 bits, since writing a `w` register clears the upper half), a single
/// `orr rd, zr, #bitmask` (64- or 32-bit), and `orr #bitmask` (64-bit, or 32-bit with the upper
/// half cleared) followed by `movk` for the halfwords where it differs. Ties prefer the
/// move-wide form. The bitmask search runs only when the move-wide form needs three or four
/// instructions.
pub const fn imm_sequence(rd: Gpr, value: u64) -> Result<ImmSequence, EmitError> {
    let rd_code = tri!(rz(rd));
    let mut out = ImmSequence {
        words: [0; 4],
        len: 0,
    };
    // 32-bit forms when the upper half is zero.
    let (w, halves) = if value >> 32 == 0 {
        (Width::W, 2)
    } else {
        (Width::X, 4)
    };
    let zeros = wide_count(value, 0, halves);
    let ones = wide_count(value, 0xffff, halves);
    let wide = if zeros <= ones { zeros } else { ones };
    if wide > 1 {
        if let Some(bits) = encode_logical_imm(value, Width::X) {
            out.push(0xb200_03e0 | bits << 10 | rd_code);
            return Ok(out);
        }
        if value >> 32 == 0
            && let Some(bits) = encode_logical_imm(value, Width::W)
        {
            out.push(0x3200_03e0 | bits << 10 | rd_code);
            return Ok(out);
        }
    }
    if wide > 2 {
        // `orr` with a bitmask that differs from `value` in at most `wide - 2` halfwords, then
        // `movk` for those. A bitmask agreeing with `value` outside a set of halfwords exists
        // exactly when one exists with each of those halfwords replaced by 0, 0xffff or a
        // halfword of `value`: a run of ones whose boundary lies in a replaced halfword can
        // grow or shrink to that halfword's edge, and a pattern of elements up to 32 bits
        // copies a kept halfword. Only those candidates are tried (at most 6 × 36), not the
        // 5,334 patterns.
        let choices: [u16; 6] = [
            0,
            0xffff,
            halfword(value, 0),
            halfword(value, 1),
            halfword(value, 2),
            halfword(value, 3),
        ];
        let replaced = wide - 2;
        let mut best_word = 0u32;
        let mut best_cost = wide;
        let mut best_pattern = 0u64;
        let mut set = 0u32;
        while set < 16 {
            if set.count_ones() == replaced {
                let low = set.trailing_zeros();
                let high = set.ilog2();
                let mut first = 0usize;
                while first < choices.len() {
                    let mut second = 0usize;
                    while second < choices.len() {
                        let mut candidate = (value & !(0xffff << (16 * low)))
                            | ((choices[first] as u64) << (16 * low));
                        if high != low {
                            candidate = (candidate & !(0xffff << (16 * high)))
                                | ((choices[second] as u64) << (16 * high));
                        }
                        let mut cost = 1;
                        let mut index = 0;
                        while index < 4 {
                            if halfword(candidate, index) != halfword(value, index) {
                                cost += 1;
                            }
                            index += 1;
                        }
                        if cost < best_cost {
                            // The 64-bit form, or the 32-bit form, which clears the upper half.
                            let word = if let Some(bits) = encode_logical_imm(candidate, Width::X) {
                                Some(0xb200_03e0 | bits << 10 | rd_code)
                            } else if candidate >> 32 == 0
                                && let Some(bits) = encode_logical_imm(candidate, Width::W)
                            {
                                Some(0x3200_03e0 | bits << 10 | rd_code)
                            } else {
                                None
                            };
                            if let Some(word) = word {
                                best_cost = cost;
                                best_word = word;
                                best_pattern = candidate;
                            }
                        }
                        if high == low {
                            break;
                        }
                        second += 1;
                    }
                    first += 1;
                }
            }
            set += 1;
        }
        if best_cost < wide {
            out.push(best_word);
            let mut index = 0;
            while index < 4 {
                let half = halfword(value, index);
                if halfword(best_pattern, index) != half {
                    out.push(0xf280_0000 | index << 21 | (half as u32) << 5 | rd_code);
                }
                index += 1;
            }
            return Ok(out);
        }
    }
    let filler: u16 = if zeros <= ones { 0 } else { 0xffff };
    let sf = w.sf();
    let mut first = true;
    let mut index = 0;
    while index < halves {
        let half = halfword(value, index);
        if half != filler {
            if first {
                if filler == 0 {
                    out.push(0x5280_0000 | sf | index << 21 | (half as u32) << 5 | rd_code);
                } else {
                    out.push(0x1280_0000 | sf | index << 21 | (!half as u32) << 5 | rd_code);
                }
                first = false;
            } else {
                out.push(0x7280_0000 | sf | index << 21 | (half as u32) << 5 | rd_code);
            }
        }
        index += 1;
    }
    if first {
        // Every halfword equals the filler: 0 or all ones.
        if filler == 0 {
            out.push(0x5280_0000 | sf | rd_code);
        } else {
            out.push(0x1280_0000 | sf | rd_code);
        }
    }
    Ok(out)
}

/// The fixed four-instruction `movz` + 3 × `movk` load of a 64-bit address (patchable, and
/// the contract's helper-call form with `x17`).
pub const fn imm_sequence_fixed(rd: Gpr, value: u64) -> Result<ImmSequence, EmitError> {
    let rd_code = tri!(rz(rd));
    let mut out = ImmSequence {
        words: [0; 4],
        len: 0,
    };
    out.push(0xd280_0000 | (halfword(value, 0) as u32) << 5 | rd_code);
    let mut index = 1;
    while index < 4 {
        out.push(0xf280_0000 | index << 21 | (halfword(value, index) as u32) << 5 | rd_code);
        index += 1;
    }
    Ok(out)
}

// -------------------------------------------------------------------------------------------
// Bitfield operations.

/// The bitfield-move operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Bitfield {
    /// `sbfm` (signed).
    Sbfm,
    /// `bfm` (insert, keeping other bits).
    Bfm,
    /// `ubfm` (unsigned).
    Ubfm,
}

/// `op rd, rn, #immr, #imms` (no `sp`).
pub const fn bitfield(
    op: Bitfield,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    immr: u32,
    imms: u32,
) -> Result<u32, EmitError> {
    if immr >= w.bits() || imms >= w.bits() {
        return Err(EmitError::Immediate);
    }
    let opc = match op {
        Bitfield::Sbfm => 0,
        Bitfield::Bfm => 1 << 29,
        Bitfield::Ubfm => 2 << 29,
    };
    let n = match w {
        Width::X => 1 << 22,
        Width::W => 0,
    };
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    Ok(0x1300_0000 | w.sf() | opc | n | immr << 16 | imms << 10 | rn << 5 | rd)
}

/// `extr rd, rn, rm, #lsb` (also `ror rd, rs, #lsb` with `rn == rm`).
pub const fn extr(w: Width, rd: Gpr, rn: Gpr, rm: Gpr, lsb: u32) -> Result<u32, EmitError> {
    if lsb >= w.bits() {
        return Err(EmitError::Immediate);
    }
    let n = match w {
        Width::X => 1 << 22,
        Width::W => 0,
    };
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    let rm = tri!(rz(rm));
    Ok(0x1380_0000 | w.sf() | n | rm << 16 | lsb << 10 | rn << 5 | rd)
}

/// A shift by an immediate amount: `lsl`/`lsr`/`asr` (bitfield aliases) or `ror` (`extr`).
pub const fn shift_imm(
    op: Shift,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    amount: u32,
) -> Result<u32, EmitError> {
    let bits = w.bits();
    if amount >= bits {
        return Err(EmitError::Immediate);
    }
    match op {
        Shift::Lsl => bitfield(
            Bitfield::Ubfm,
            w,
            rd,
            rn,
            (bits - amount) % bits,
            bits - 1 - amount,
        ),
        Shift::Lsr => bitfield(Bitfield::Ubfm, w, rd, rn, amount, bits - 1),
        Shift::Asr => bitfield(Bitfield::Sbfm, w, rd, rn, amount, bits - 1),
        Shift::Ror => extr(w, rd, rn, rn, amount),
    }
}

/// The bitfield extract and insert aliases.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BitfieldAlias {
    /// `ubfx`: extract unsigned.
    Ubfx,
    /// `sbfx`: extract signed.
    Sbfx,
    /// `ubfiz`: insert into zeros.
    Ubfiz,
    /// `sbfiz`: insert into zeros, sign-extended.
    Sbfiz,
    /// `bfi`: insert, keeping other bits.
    Bfi,
    /// `bfxil`: extract into the low bits, keeping other bits.
    Bfxil,
}

/// `op rd, rn, #lsb, #width` (1 <= width <= bits - lsb).
pub const fn bitfield_alias(
    op: BitfieldAlias,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    lsb: u32,
    width: u32,
) -> Result<u32, EmitError> {
    let bits = w.bits();
    if lsb >= bits || width == 0 || width > bits - lsb {
        return Err(EmitError::Immediate);
    }
    let (kind, extract) = match op {
        BitfieldAlias::Ubfx => (Bitfield::Ubfm, true),
        BitfieldAlias::Sbfx => (Bitfield::Sbfm, true),
        BitfieldAlias::Bfxil => (Bitfield::Bfm, true),
        BitfieldAlias::Ubfiz => (Bitfield::Ubfm, false),
        BitfieldAlias::Sbfiz => (Bitfield::Sbfm, false),
        BitfieldAlias::Bfi => (Bitfield::Bfm, false),
    };
    if extract {
        bitfield(kind, w, rd, rn, lsb, lsb + width - 1)
    } else {
        bitfield(kind, w, rd, rn, (bits - lsb) % bits, width - 1)
    }
}

/// The sign and zero extensions of a register.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ExtendOp {
    /// `sxtb`.
    Sxtb,
    /// `sxth`.
    Sxth,
    /// `sxtw` (64-bit only).
    Sxtw,
    /// `uxtb` (32-bit form).
    Uxtb,
    /// `uxth` (32-bit form).
    Uxth,
}

/// `op rd, wn` (width of `rd`; `sxtw` needs `x`, `uxtb`/`uxth` need `w`).
pub const fn extend(op: ExtendOp, w: Width, rd: Gpr, rn: Gpr) -> Result<u32, EmitError> {
    match (op, w) {
        (ExtendOp::Sxtb, _) => bitfield(Bitfield::Sbfm, w, rd, rn, 0, 7),
        (ExtendOp::Sxth, _) => bitfield(Bitfield::Sbfm, w, rd, rn, 0, 15),
        (ExtendOp::Sxtw, Width::X) => bitfield(Bitfield::Sbfm, w, rd, rn, 0, 31),
        (ExtendOp::Uxtb, Width::W) => bitfield(Bitfield::Ubfm, w, rd, rn, 0, 7),
        (ExtendOp::Uxth, Width::W) => bitfield(Bitfield::Ubfm, w, rd, rn, 0, 15),
        _ => Err(EmitError::Register),
    }
}

// -------------------------------------------------------------------------------------------
// Data processing (register).

/// The two-register data-processing operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum DataReg {
    /// `udiv` (division by zero gives zero).
    Udiv,
    /// `sdiv` (division by zero gives zero; `MIN / -1` gives `MIN`).
    Sdiv,
    /// `lsl` by register (`lslv`).
    Lsl,
    /// `lsr` by register (`lsrv`).
    Lsr,
    /// `asr` by register (`asrv`).
    Asr,
    /// `ror` by register (`rorv`).
    Ror,
    /// `smin`: signed minimum (`FEAT_CSSC`).
    Smin(Cssc),
    /// `smax`: signed maximum (`FEAT_CSSC`).
    Smax(Cssc),
}

/// `op rd, rn, rm`.
pub const fn data_reg(op: DataReg, w: Width, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<u32, EmitError> {
    let opcode = match op {
        DataReg::Udiv => 0x2,
        DataReg::Sdiv => 0x3,
        DataReg::Lsl => 0x8,
        DataReg::Lsr => 0x9,
        DataReg::Asr => 0xa,
        DataReg::Ror => 0xb,
        DataReg::Smin(_) => 0x1a,
        DataReg::Smax(_) => 0x18,
    };
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    let rm = tri!(rz(rm));
    Ok(0x1ac0_0000 | w.sf() | rm << 16 | opcode << 10 | rn << 5 | rd)
}

/// The one-register data-processing operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum DataReg1 {
    /// `rbit`: reverse bits.
    Rbit,
    /// `rev`: reverse bytes.
    Rev,
    /// `clz`: count leading zeros.
    Clz,
    /// `cls`: count leading sign bits.
    Cls,
}

/// `op rd, rn`.
pub const fn data_reg1(op: DataReg1, w: Width, rd: Gpr, rn: Gpr) -> Result<u32, EmitError> {
    let opcode = match (op, w) {
        (DataReg1::Rbit, _) => 0x0,
        (DataReg1::Rev, Width::W) => 0x2,
        (DataReg1::Rev, Width::X) => 0x3,
        (DataReg1::Clz, _) => 0x4,
        (DataReg1::Cls, _) => 0x5,
    };
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    Ok(0x5ac0_0000 | w.sf() | opcode << 10 | rn << 5 | rd)
}

/// The three-source multiply operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MulOp {
    /// `madd rd, rn, rm, ra` = `ra + rn * rm`.
    Madd,
    /// `msub rd, rn, rm, ra` = `ra - rn * rm`.
    Msub,
    /// `smaddl xd, wn, wm, xa` (64-bit only).
    Smaddl,
    /// `smsubl xd, wn, wm, xa` (64-bit only).
    Smsubl,
    /// `umaddl xd, wn, wm, xa` (64-bit only).
    Umaddl,
    /// `umsubl xd, wn, wm, xa` (64-bit only).
    Umsubl,
}

/// `op rd, rn, rm, ra` (`w` is the destination width; the long forms need `x`).
pub const fn mul3(
    op: MulOp,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    rm: Gpr,
    ra: Gpr,
) -> Result<u32, EmitError> {
    let bits = match (op, w) {
        (MulOp::Madd, _) => 0,
        (MulOp::Msub, _) => 1 << 15,
        (MulOp::Smaddl, Width::X) => 1 << 21,
        (MulOp::Smsubl, Width::X) => 1 << 21 | 1 << 15,
        (MulOp::Umaddl, Width::X) => 5 << 21,
        (MulOp::Umsubl, Width::X) => 5 << 21 | 1 << 15,
        _ => return Err(EmitError::Register),
    };
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    let rm = tri!(rz(rm));
    let ra = tri!(rz(ra));
    Ok(0x1b00_0000 | w.sf() | bits | rm << 16 | ra << 10 | rn << 5 | rd)
}

/// `mul rd, rn, rm` (`madd` with the zero register).
pub const fn mul(w: Width, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<u32, EmitError> {
    mul3(MulOp::Madd, w, rd, rn, rm, Gpr::ZR)
}

/// `smulh xd, xn, xm` (high 64 bits of the signed product), or `umulh` when `!signed`.
pub const fn mulh(signed: bool, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<u32, EmitError> {
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    let rm = tri!(rz(rm));
    let base = if signed { 0x9b40_7c00 } else { 0x9bc0_7c00 };
    Ok(base | rm << 16 | rn << 5 | rd)
}

// -------------------------------------------------------------------------------------------
// Conditional select and compare.

/// The conditional-select operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CondSel {
    /// `csel`: `cond ? rn : rm`.
    Csel,
    /// `csinc`: `cond ? rn : rm + 1`.
    Csinc,
    /// `csinv`: `cond ? rn : !rm`.
    Csinv,
    /// `csneg`: `cond ? rn : -rm`.
    Csneg,
}

/// `op rd, rn, rm, cond`.
pub const fn cond_select(
    op: CondSel,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    rm: Gpr,
    cond: Cond,
) -> Result<u32, EmitError> {
    let bits = match op {
        CondSel::Csel => 0x1a80_0000,
        CondSel::Csinc => 0x1a80_0400,
        CondSel::Csinv => 0x5a80_0000,
        CondSel::Csneg => 0x5a80_0400,
    };
    let rd = tri!(rz(rd));
    let rn = tri!(rz(rn));
    let rm = tri!(rz(rm));
    Ok(bits | w.sf() | rm << 16 | cond.code() << 12 | rn << 5 | rd)
}

/// `cset rd, cond` (1 if `cond` holds, else 0); `al`/`nv` are rejected.
pub const fn cset(w: Width, rd: Gpr, cond: Cond) -> Result<u32, EmitError> {
    if matches!(cond, Cond::Al | Cond::Nv) {
        return Err(EmitError::Immediate);
    }
    cond_select(CondSel::Csinc, w, rd, Gpr::ZR, Gpr::ZR, cond.invert())
}

/// `csetm rd, cond` (all ones if `cond` holds, else 0); `al`/`nv` are rejected.
pub const fn csetm(w: Width, rd: Gpr, cond: Cond) -> Result<u32, EmitError> {
    if matches!(cond, Cond::Al | Cond::Nv) {
        return Err(EmitError::Immediate);
    }
    cond_select(CondSel::Csinv, w, rd, Gpr::ZR, Gpr::ZR, cond.invert())
}

/// `cinc`/`cinv`/`cneg rd, rn, cond` (`op` = `Csinc`/`Csinv`/`Csneg`): the operation applies
/// when `cond` holds; `al`/`nv` are rejected.
pub const fn cond_op(
    op: CondSel,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    cond: Cond,
) -> Result<u32, EmitError> {
    if matches!(cond, Cond::Al | Cond::Nv) || matches!(op, CondSel::Csel) {
        return Err(EmitError::Immediate);
    }
    cond_select(op, w, rd, rn, rn, cond.invert())
}

/// The second operand of a conditional compare.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CcmpOperand {
    /// A register.
    Reg(Gpr),
    /// An unsigned 5-bit immediate.
    Imm(u32),
}

/// `ccmp rn, op2, #nzcv, cond`, or `ccmn` when `negate`: compares when `cond` holds, else
/// sets the flags to `nzcv`.
pub const fn ccmp(
    negate: bool,
    w: Width,
    rn: Gpr,
    op2: CcmpOperand,
    nzcv: u32,
    cond: Cond,
) -> Result<u32, EmitError> {
    if nzcv > 15 {
        return Err(EmitError::Immediate);
    }
    let base = if negate { 0x3a40_0000 } else { 0x7a40_0000 };
    let rn = tri!(rz(rn));
    let operand = match op2 {
        CcmpOperand::Reg(rm) => tri!(rz(rm)) << 16,
        CcmpOperand::Imm(imm) => {
            if imm > 31 {
                return Err(EmitError::Immediate);
            }
            imm << 16 | 1 << 11
        }
    };
    Ok(base | w.sf() | operand | cond.code() << 12 | rn << 5 | nzcv)
}

// -------------------------------------------------------------------------------------------
// Loads and stores.

/// The integer load and store operations, by access size and extension.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum IntMem {
    /// `strb wt`.
    Strb,
    /// `ldrb wt` (zero-extends).
    Ldrb,
    /// `ldrsb xt`.
    LdrsbX,
    /// `ldrsb wt`.
    LdrsbW,
    /// `strh wt`.
    Strh,
    /// `ldrh wt` (zero-extends).
    Ldrh,
    /// `ldrsh xt`.
    LdrshX,
    /// `ldrsh wt`.
    LdrshW,
    /// `str wt`.
    StrW,
    /// `ldr wt` (zero-extends).
    LdrW,
    /// `ldrsw xt`.
    Ldrsw,
    /// `str xt`.
    StrX,
    /// `ldr xt`.
    LdrX,
}

impl IntMem {
    /// `(log2 size, opc)`.
    const fn parts(self) -> (u32, u32) {
        match self {
            Self::Strb => (0, 0),
            Self::Ldrb => (0, 1),
            Self::LdrsbX => (0, 2),
            Self::LdrsbW => (0, 3),
            Self::Strh => (1, 0),
            Self::Ldrh => (1, 1),
            Self::LdrshX => (1, 2),
            Self::LdrshW => (1, 3),
            Self::StrW => (2, 0),
            Self::LdrW => (2, 1),
            Self::Ldrsw => (2, 2),
            Self::StrX => (3, 0),
            Self::LdrX => (3, 1),
        }
    }

    /// The access size in bytes.
    pub const fn size(self) -> u32 {
        1 << self.parts().0
    }
}

/// The double-precision load and store operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FpMem {
    /// `str dt`.
    Str,
    /// `ldr dt`.
    Ldr,
}

/// The index register of a register-offset address.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum IndexExt {
    /// `wm, uxtw`.
    Uxtw,
    /// `xm` or `xm, lsl`.
    Lsl,
    /// `wm, sxtw`.
    Sxtw,
    /// `xm, sxtx`.
    Sxtx,
}

impl IndexExt {
    const fn option(self) -> u32 {
        match self {
            Self::Uxtw => 2,
            Self::Lsl => 3,
            Self::Sxtw => 6,
            Self::Sxtx => 7,
        }
    }
}

/// A load/store address. The base may be `sp` but not the zero register.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Addr {
    /// `[base, #offset]`: unsigned offset scaled by the access size (0 to 4095 × size).
    Scaled(Gpr, i64),
    /// `[base, #offset]` with the unscaled signed 9-bit form (`ldur`/`stur`, -256 to 255).
    Unscaled(Gpr, i64),
    /// `[base, #offset]!` (pre-index, -256 to 255).
    Pre(Gpr, i64),
    /// `[base], #offset` (post-index, -256 to 255).
    Post(Gpr, i64),
    /// `[base, index{, ext}{ #amount}]`; `shift` scales the index by the access size (`S`
    /// bit; for byte accesses it selects the explicit `#0` form).
    Index(Gpr, Gpr, IndexExt, bool),
}

impl Addr {
    /// `[base, #offset]` in the scaled form when possible, else the unscaled form.
    pub const fn offset(base: Gpr, offset: i64, size: u32) -> Self {
        if offset >= 0 && offset % size as i64 == 0 && offset / (size as i64) <= 4095 {
            Self::Scaled(base, offset)
        } else {
            Self::Unscaled(base, offset)
        }
    }
}

const fn ldst_raw(
    scale: u32,
    vector: bool,
    opc: u32,
    rt: u32,
    addr: Addr,
) -> Result<u32, EmitError> {
    let base = scale << 30 | (vector as u32) << 26 | opc << 22 | rt;
    match addr {
        Addr::Scaled(rn, offset) => {
            let rn = tri!(rs(rn));
            let size = 1i64 << scale;
            if offset % size != 0 {
                return Err(EmitError::Misaligned);
            }
            if offset < 0 || offset / size > 4095 {
                return Err(EmitError::OutOfRange);
            }
            Ok(base | 0x3900_0000 | ((offset / size) as u32) << 10 | rn << 5)
        }
        Addr::Unscaled(rn, offset) | Addr::Pre(rn, offset) | Addr::Post(rn, offset) => {
            let rn = tri!(rs(rn));
            if !fits_signed(offset, 9) {
                return Err(EmitError::OutOfRange);
            }
            let mode = match addr {
                Addr::Pre(..) => 3,
                Addr::Post(..) => 1,
                _ => 0,
            };
            Ok(base | 0x3800_0000 | field(offset, 9) << 12 | mode << 10 | rn << 5)
        }
        Addr::Index(rn, rm, ext, shift) => {
            let rn = tri!(rs(rn));
            let rm = tri!(rz(rm));
            Ok(base | 0x3820_0800 | rm << 16 | ext.option() << 13 | (shift as u32) << 12 | rn << 5)
        }
    }
}

/// An integer load or store; `rt` may be the zero register. Writeback forms whose base is
/// `rt` (unpredictable for loads) are rejected for loads.
pub const fn ldst(op: IntMem, rt: Gpr, addr: Addr) -> Result<u32, EmitError> {
    let (scale, opc) = op.parts();
    let rt_code = tri!(rz(rt));
    if let Addr::Pre(rn, _) | Addr::Post(rn, _) = addr
        && opc != 0
        && rn.number().is_some()
        && rn.code() == rt_code
        && !rt.is_zr()
    {
        return Err(EmitError::Register);
    }
    ldst_raw(scale, false, opc, rt_code, addr)
}

/// A double-precision load or store.
pub const fn ldst_fp(op: FpMem, rt: Fpr, addr: Addr) -> Result<u32, EmitError> {
    let opc = match op {
        FpMem::Str => 0,
        FpMem::Ldr => 1,
    };
    ldst_raw(3, true, opc, rt.code(), addr)
}

/// The PC-relative literal loads.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Literal {
    /// `ldr wt, label`.
    W,
    /// `ldr xt, label`.
    X,
    /// `ldrsw xt, label`.
    Sw,
}

/// `ldr rt, label` with a byte displacement from the instruction (±1 MiB, multiple of 4).
pub const fn ldr_literal(kind: Literal, rt: Gpr, offset: i64) -> Result<u32, EmitError> {
    let rt = tri!(rz(rt));
    let imm = tri!(imm19(offset));
    let base = match kind {
        Literal::W => 0x1800_0000,
        Literal::X => 0x5800_0000,
        Literal::Sw => 0x9800_0000,
    };
    Ok(base | imm << 5 | rt)
}

/// `ldr dt, label` with a byte displacement from the instruction (±1 MiB, multiple of 4).
pub const fn ldr_literal_fp(rt: Fpr, offset: i64) -> Result<u32, EmitError> {
    let imm = tri!(imm19(offset));
    Ok(0x5c00_0000 | imm << 5 | rt.code())
}

/// The load and store pair operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PairOp {
    /// `stp wt, wt2`.
    StpW,
    /// `ldp wt, wt2`.
    LdpW,
    /// `ldpsw xt, xt2`.
    Ldpsw,
    /// `stp xt, xt2`.
    StpX,
    /// `ldp xt, xt2`.
    LdpX,
}

/// A pair address: base (`sp` allowed) and a signed offset, a multiple of the access size in
/// -64 to 63 × size.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PairAddr {
    /// `[base, #offset]`.
    Offset(Gpr, i64),
    /// `[base, #offset]!`.
    Pre(Gpr, i64),
    /// `[base], #offset`.
    Post(Gpr, i64),
}

const fn pair_raw(
    opc: u32,
    vector: bool,
    load: bool,
    scale: u32,
    rt: u32,
    rt2: u32,
    addr: PairAddr,
) -> Result<u32, EmitError> {
    let (rn, offset, mode) = match addr {
        PairAddr::Post(rn, offset) => (rn, offset, 1),
        PairAddr::Offset(rn, offset) => (rn, offset, 2),
        PairAddr::Pre(rn, offset) => (rn, offset, 3),
    };
    let rn = tri!(rs(rn));
    let size = 1i64 << scale;
    if offset % size != 0 {
        return Err(EmitError::Misaligned);
    }
    if !fits_signed(offset / size, 7) {
        return Err(EmitError::OutOfRange);
    }
    Ok(opc << 30
        | 0x2800_0000
        | (vector as u32) << 26
        | mode << 23
        | (load as u32) << 22
        | field(offset / size, 7) << 15
        | rt2 << 10
        | rn << 5
        | rt)
}

/// An integer load or store pair (`rt`, `rt2` may be the zero register).
pub const fn ldst_pair(op: PairOp, rt: Gpr, rt2: Gpr, addr: PairAddr) -> Result<u32, EmitError> {
    let (opc, load, scale) = match op {
        PairOp::StpW => (0, false, 2),
        PairOp::LdpW => (0, true, 2),
        PairOp::Ldpsw => (1, true, 2),
        PairOp::StpX => (2, false, 3),
        PairOp::LdpX => (2, true, 3),
    };
    let rt = tri!(rz(rt));
    let rt2 = tri!(rz(rt2));
    pair_raw(opc, false, load, scale, rt, rt2, addr)
}

/// A double-precision load or store pair.
pub const fn ldst_pair_fp(op: FpMem, rt: Fpr, rt2: Fpr, addr: PairAddr) -> Result<u32, EmitError> {
    pair_raw(
        1,
        true,
        matches!(op, FpMem::Ldr),
        3,
        rt.code(),
        rt2.code(),
        addr,
    )
}

// -------------------------------------------------------------------------------------------
// Branches and PC-relative addressing.

/// Range of `b`/`bl`: ±128 MiB.
pub const B_RANGE: i64 = 1 << 27;
/// Range of `b.cond`, `cbz`/`cbnz`, `adr` and literal loads: ±1 MiB.
pub const BCOND_RANGE: i64 = 1 << 20;
/// Range of `tbz`/`tbnz`: ±32 KiB.
pub const TB_RANGE: i64 = 1 << 15;

const fn branch_imm(offset: i64, bits: u32) -> Result<u32, EmitError> {
    if offset % 4 != 0 {
        return Err(EmitError::Misaligned);
    }
    if !fits_signed(offset / 4, bits) {
        return Err(EmitError::OutOfRange);
    }
    Ok(field(offset / 4, bits))
}

const fn imm19(offset: i64) -> Result<u32, EmitError> {
    branch_imm(offset, 19)
}

/// `b label` with a byte displacement from the instruction.
pub const fn b(offset: i64) -> Result<u32, EmitError> {
    Ok(0x1400_0000 | tri!(branch_imm(offset, 26)))
}

/// `bl label` with a byte displacement from the instruction.
pub const fn bl(offset: i64) -> Result<u32, EmitError> {
    Ok(0x9400_0000 | tri!(branch_imm(offset, 26)))
}

/// `b.cond label` with a byte displacement from the instruction.
pub const fn b_cond(cond: Cond, offset: i64) -> Result<u32, EmitError> {
    Ok(0x5400_0000 | tri!(imm19(offset)) << 5 | cond.code())
}

/// `cbz rt, label`, or `cbnz` when `nonzero`.
pub const fn cbz(nonzero: bool, w: Width, rt: Gpr, offset: i64) -> Result<u32, EmitError> {
    let rt = tri!(rz(rt));
    let imm = tri!(imm19(offset));
    Ok(0x3400_0000 | w.sf() | (nonzero as u32) << 24 | imm << 5 | rt)
}

/// `tbz rt, #bit, label`, or `tbnz` when `nonzero` (bits 32-63 need an `x` register).
pub const fn tbz(nonzero: bool, rt: Gpr, bit: u32, offset: i64) -> Result<u32, EmitError> {
    if bit > 63 {
        return Err(EmitError::Immediate);
    }
    let rt = tri!(rz(rt));
    let imm = tri!(branch_imm(offset, 14));
    Ok(0x3600_0000 | (bit >> 5) << 31 | (nonzero as u32) << 24 | (bit & 31) << 19 | imm << 5 | rt)
}

/// The register branches.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BranchReg {
    /// `br xn`.
    Br,
    /// `blr xn`.
    Blr,
    /// `ret xn`.
    Ret,
}

/// `br`/`blr`/`ret xn`.
pub const fn branch_reg(op: BranchReg, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rz(rn));
    let base = match op {
        BranchReg::Br => 0xd61f_0000,
        BranchReg::Blr => 0xd63f_0000,
        BranchReg::Ret => 0xd65f_0000,
    };
    Ok(base | rn << 5)
}

/// `adr rd, label` with a byte displacement (±1 MiB).
pub const fn adr(rd: Gpr, offset: i64) -> Result<u32, EmitError> {
    let rd = tri!(rz(rd));
    if !fits_signed(offset, 21) {
        return Err(EmitError::OutOfRange);
    }
    let imm = field(offset, 21);
    Ok(0x1000_0000 | (imm & 3) << 29 | (imm >> 2) << 5 | rd)
}

/// `adrp rd, label` with a displacement between 4 KiB pages (multiple of 4096, ±4 GiB).
pub const fn adrp(rd: Gpr, offset: i64) -> Result<u32, EmitError> {
    let rd = tri!(rz(rd));
    if offset % 4096 != 0 {
        return Err(EmitError::Misaligned);
    }
    let pages = offset / 4096;
    if !fits_signed(pages, 21) {
        return Err(EmitError::OutOfRange);
    }
    let imm = field(pages, 21);
    Ok(0x9000_0000 | (imm & 3) << 29 | (imm >> 2) << 5 | rd)
}

/// `nop`.
pub const NOP: u32 = 0xd503_201f;

/// `brk #imm16`.
pub const fn brk(imm16: u16) -> u32 {
    0xd420_0000 | (imm16 as u32) << 5
}

// -------------------------------------------------------------------------------------------
// Scalar double-precision floating point.

/// The two-source FP operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Fp2 {
    /// `fmul`.
    Fmul,
    /// `fdiv`.
    Fdiv,
    /// `fadd`.
    Fadd,
    /// `fsub`.
    Fsub,
    /// `fmax` (NaN if either is NaN).
    Fmax,
    /// `fmin` (NaN if either is NaN).
    Fmin,
    /// `fmaxnm` (number over quiet NaN).
    Fmaxnm,
    /// `fminnm` (number over quiet NaN).
    Fminnm,
    /// `fnmul` (`-(n * m)`).
    Fnmul,
}

/// `op dd, dn, dm`.
pub const fn fp2(op: Fp2, rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    0x1e60_0800 | rm.code() << 16 | (op as u32) << 12 | rn.code() << 5 | rd.code()
}

/// `fnmsub dd, dn, dm, da`: `dn * dm - da`, rounded once.
pub const fn fnmsub(rd: Fpr, rn: Fpr, rm: Fpr, ra: Fpr) -> u32 {
    0x1f60_8000 | rm.code() << 16 | ra.code() << 10 | rn.code() << 5 | rd.code()
}

/// `fsqrt vd.2d, vn.2d`: both lanes.
pub const fn fsqrt_2d(rd: Fpr, rn: Fpr) -> u32 {
    0x6ee1_f800 | rn.code() << 5 | rd.code()
}

/// `fdiv vd.2d, vn.2d, vm.2d`: both lanes.
pub const fn fdiv_2d(rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    0x6e60_fc00 | rm.code() << 16 | rn.code() << 5 | rd.code()
}

/// `mov vd.d[1], vn.d[0]`: the low lane of `vn` into the high lane of `vd`.
pub const fn ins_high(rd: Fpr, rn: Fpr) -> u32 {
    0x6e18_0400 | rn.code() << 5 | rd.code()
}

/// `mov dd, vn.d[1]`: the high lane of `vn` (the high lane of `vd` becomes zero).
pub const fn mov_high(rd: Fpr, rn: Fpr) -> u32 {
    0x5e18_0400 | rn.code() << 5 | rd.code()
}

/// The one-source FP operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Fp1 {
    /// `fmov dd, dn`.
    Fmov,
    /// `fabs`.
    Fabs,
    /// `fneg`.
    Fneg,
    /// `fsqrt`.
    Fsqrt,
    /// `frintn`: round to nearest, ties to even.
    Frintn,
    /// `frintp`: round toward +inf (`ceil`).
    Frintp,
    /// `frintm`: round toward -inf (`floor`).
    Frintm,
    /// `frintz`: round toward zero (`trunc`).
    Frintz,
    /// `frinta`: round to nearest, ties away.
    Frinta,
    /// `frintx`: current mode, signalling inexact.
    Frintx,
    /// `frinti`: current mode.
    Frinti,
}

/// `op dd, dn`.
pub const fn fp1(op: Fp1, rd: Fpr, rn: Fpr) -> u32 {
    0x1e60_4000 | fp1_opcode(op) << 15 | rn.code() << 5 | rd.code()
}

/// `fcmp dn, dm` (or `fcmp dn, #0.0` when `rm` is `None`); `fcmpe` when `signalling`.
pub const fn fcmp(signalling: bool, rn: Fpr, rm: Option<Fpr>) -> u32 {
    let (rm, zero) = match rm {
        Some(rm) => (rm.code(), 0),
        None => (0, 8),
    };
    0x1e60_2000 | rm << 16 | rn.code() << 5 | (signalling as u32) << 4 | zero
}

/// `fcsel dd, dn, dm, cond`.
pub const fn fcsel(rd: Fpr, rn: Fpr, rm: Fpr, cond: Cond) -> u32 {
    0x1e60_0c00 | rm.code() << 16 | cond.code() << 12 | rn.code() << 5 | rd.code()
}

/// The 8-bit `fmov` immediate of the double with bit pattern `bits`, if it has one
/// (±n/16 × 2^e with 16 <= n <= 31 and -3 <= e <= 4).
pub const fn fp_imm8(bits: u64) -> Option<u32> {
    if bits & 0xffff_ffff_ffff != 0 {
        return None;
    }
    let exp = (bits >> 54) & 0x1ff;
    if exp != 0x100 && exp != 0x0ff {
        return None;
    }
    let sign = (bits >> 63) as u32;
    let b = ((bits >> 62) & 1) as u32 ^ 1;
    Some(sign << 7 | b << 6 | ((bits >> 48) & 0x3f) as u32)
}

/// `fmov dd, #imm` for the double with bit pattern `bits`.
pub const fn fmov_imm(rd: Fpr, bits: u64) -> Result<u32, EmitError> {
    match fp_imm8(bits) {
        Some(imm8) => Ok(0x1e60_1000 | imm8 << 13 | rd.code()),
        None => Err(EmitError::Immediate),
    }
}

/// `movi dd, #imm` where every byte of `imm` is 0x00 or 0xff (zeroes the register for 0).
pub const fn movi(rd: Fpr, imm: u64) -> Result<u32, EmitError> {
    let mut abc = 0u32;
    let mut index = 0;
    while index < 8 {
        let byte = (imm >> (8 * index)) & 0xff;
        if byte == 0xff {
            abc |= 1 << index;
        } else if byte != 0 {
            return Err(EmitError::Immediate);
        }
        index += 1;
    }
    Ok(0x2f00_e400 | (abc >> 5) << 16 | (abc & 31) << 5 | rd.code())
}

/// The conversions between general-purpose and FP registers.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FpInt {
    /// `fcvtns`: to signed, nearest even.
    Fcvtns,
    /// `fcvtnu`: to unsigned, nearest even.
    Fcvtnu,
    /// `fcvtas`: to signed, nearest away.
    Fcvtas,
    /// `fcvtau`: to unsigned, nearest away.
    Fcvtau,
    /// `fcvtps`: to signed, toward +inf.
    Fcvtps,
    /// `fcvtpu`: to unsigned, toward +inf.
    Fcvtpu,
    /// `fcvtms`: to signed, toward -inf.
    Fcvtms,
    /// `fcvtmu`: to unsigned, toward -inf.
    Fcvtmu,
    /// `fcvtzs`: to signed, toward zero (saturating).
    Fcvtzs,
    /// `fcvtzu`: to unsigned, toward zero (saturating).
    Fcvtzu,
}

impl FpInt {
    /// The `rmode:opcode` bits of the conversion.
    const fn bits(self) -> u32 {
        match self {
            Self::Fcvtns => 0x00_0000,
            Self::Fcvtnu => 0x01_0000,
            Self::Fcvtas => 0x04_0000,
            Self::Fcvtau => 0x05_0000,
            Self::Fcvtps => 0x08_0000,
            Self::Fcvtpu => 0x09_0000,
            Self::Fcvtms => 0x10_0000,
            Self::Fcvtmu => 0x11_0000,
            Self::Fcvtzs => 0x18_0000,
            Self::Fcvtzu => 0x19_0000,
        }
    }
}

/// The opcode field of a one-source FP operation.
const fn fp1_opcode(op: Fp1) -> u32 {
    match op {
        Fp1::Fmov => 0,
        Fp1::Fabs => 1,
        Fp1::Fneg => 2,
        Fp1::Fsqrt => 3,
        Fp1::Frintn => 8,
        Fp1::Frintp => 9,
        Fp1::Frintm => 10,
        Fp1::Frintz => 11,
        Fp1::Frinta => 12,
        Fp1::Frintx => 14,
        Fp1::Frinti => 15,
    }
}

/// `op rd, dn` (`w` is the integer width; the zero register is allowed).
pub const fn fp_to_int(op: FpInt, w: Width, rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rz(rd));
    Ok(0x1e60_0000 | w.sf() | op.bits() | rn.code() << 5 | rd)
}

/// `scvtf`/`ucvtf dd, rn` for integers, or `dd, rn, #fbits` for fixed-point inputs.
/// The number of fractional bits may not exceed the width of `rn`.
pub const fn int_to_fp(
    signed: bool,
    w: Width,
    rd: Fpr,
    rn: Gpr,
    fbits: u32,
) -> Result<u32, EmitError> {
    let rn = tri!(rz(rn));
    let base = if fbits == 0 {
        0x1e60_0000
    } else if fbits <= w.bits() {
        0x1e40_0000 | (64 - fbits) << 10
    } else {
        return Err(EmitError::Immediate);
    };
    let opcode = if signed { 0x02_0000 } else { 0x03_0000 };
    Ok(base | w.sf() | opcode | rn << 5 | rd.code())
}

/// `fmov dd, xn` (bit copy).
pub const fn fmov_from_gpr(rd: Fpr, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rz(rn));
    Ok(0x9e67_0000 | rn << 5 | rd.code())
}

/// `fmov xd, dn` (bit copy).
pub const fn fmov_to_gpr(rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rz(rd));
    Ok(0x9e66_0000 | rn.code() << 5 | rd)
}

// -------------------------------------------------------------------------------------------
// Scalar single-precision floating point.

/// `op sd, sn, sm`.
pub const fn fp2_s(op: Fp2, rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    0x1e20_0800 | rm.code() << 16 | (op as u32) << 12 | rn.code() << 5 | rd.code()
}

/// `op sd, sn`.
pub const fn fp1_s(op: Fp1, rd: Fpr, rn: Fpr) -> u32 {
    0x1e20_4000 | fp1_opcode(op) << 15 | rn.code() << 5 | rd.code()
}

/// `fcmp sn, sm` (or `fcmp sn, #0.0` when `rm` is `None`); `fcmpe` when `signalling`.
pub const fn fcmp_s(signalling: bool, rn: Fpr, rm: Option<Fpr>) -> u32 {
    let (rm, zero) = match rm {
        Some(rm) => (rm.code(), 0),
        None => (0, 8),
    };
    0x1e20_2000 | rm << 16 | rn.code() << 5 | (signalling as u32) << 4 | zero
}

/// `fcsel sd, sn, sm, cond`.
pub const fn fcsel_s(rd: Fpr, rn: Fpr, rm: Fpr, cond: Cond) -> u32 {
    0x1e20_0c00 | rm.code() << 16 | cond.code() << 12 | rn.code() << 5 | rd.code()
}

/// `fcvt dd, sn`: widen single to double.
pub const fn fcvt_d_from_s(rd: Fpr, rn: Fpr) -> u32 {
    0x1e22_c000 | rn.code() << 5 | rd.code()
}

/// `fcvt sd, dn`: narrow double to single (current rounding mode).
pub const fn fcvt_s_from_d(rd: Fpr, rn: Fpr) -> u32 {
    0x1e62_4000 | rn.code() << 5 | rd.code()
}

/// `op rd, sn` (`w` is the integer width; the zero register is allowed).
pub const fn fp_s_to_int(op: FpInt, w: Width, rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rz(rd));
    Ok(0x1e20_0000 | w.sf() | op.bits() | rn.code() << 5 | rd)
}

/// `scvtf`/`ucvtf sd, rn` (the zero register is allowed).
pub const fn int_to_fp_s(signed: bool, w: Width, rd: Fpr, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rz(rn));
    let opcode = if signed { 0x02_0000 } else { 0x03_0000 };
    Ok(0x1e20_0000 | w.sf() | opcode | rn << 5 | rd.code())
}

/// `fmov sd, wn` (bit copy).
pub const fn fmov_s_from_gpr(rd: Fpr, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rz(rn));
    Ok(0x1e27_0000 | rn << 5 | rd.code())
}

/// `fmov wd, sn` (bit copy).
pub const fn fmov_s_to_gpr(rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rz(rd));
    Ok(0x1e26_0000 | rn.code() << 5 | rd)
}

/// A single-precision load or store (`ldr`/`str st`).
pub const fn ldst_fp_s(op: FpMem, rt: Fpr, addr: Addr) -> Result<u32, EmitError> {
    let opc = match op {
        FpMem::Str => 0,
        FpMem::Ldr => 1,
    };
    ldst_raw(2, true, opc, rt.code(), addr)
}

/// `ldr st, label` with a byte displacement from the instruction (±1 MiB, multiple of 4).
pub const fn ldr_literal_fp_s(rt: Fpr, offset: i64) -> Result<u32, EmitError> {
    let imm = tri!(imm19(offset));
    Ok(0x1c00_0000 | imm << 5 | rt.code())
}

// -------------------------------------------------------------------------------------------
// `NEON` helpers.

/// `cnt vd.8b, vn.8b`: per-byte population count.
pub const fn cnt_8b(rd: Fpr, rn: Fpr) -> u32 {
    0x0e20_5800 | rn.code() << 5 | rd.code()
}

/// `addv bd, vn.8b`: sum of the low eight bytes (the rest of `vd` becomes zero).
pub const fn addv_8b(rd: Fpr, rn: Fpr) -> u32 {
    0x0e31_b800 | rn.code() << 5 | rd.code()
}

/// `umov wd, vn.b[0]`: the low byte of `vn`, zero-extended.
pub const fn umov_b0(rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rz(rd));
    Ok(0x0e01_3c00 | rn.code() << 5 | rd)
}

/// `bsl vd.8b, vn.8b, vm.8b`: bits of `vn` where `vd` is set, else bits of `vm`.
pub const fn bsl_8b(rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    0x2e60_1c00 | rm.code() << 16 | rn.code() << 5 | rd.code()
}

// -------------------------------------------------------------------------------------------
// Branch inspection and patching.

/// The displacement field of a branch word: `(shift, bits)` of the signed word-offset field.
const fn branch_field(word: u32) -> Option<(u32, u32)> {
    if word & 0x7c00_0000 == 0x1400_0000 {
        Some((0, 26)) // b, bl
    } else if word & 0xff00_0010 == 0x5400_0000 || word & 0x7e00_0000 == 0x3400_0000 {
        Some((5, 19)) // b.cond; cbz, cbnz
    } else if word & 0x7e00_0000 == 0x3600_0000 {
        Some((5, 14)) // tbz, tbnz
    } else {
        None
    }
}

/// The byte displacement of the branch `word`, or `None` if it is not a patchable branch.
pub const fn branch_offset(word: u32) -> Option<i64> {
    let Some((shift, bits)) = branch_field(word) else {
        return None;
    };
    let raw = (word >> shift) & ((1 << bits) - 1);
    let signed = ((raw << (32 - bits)) as i32) >> (32 - bits);
    Some(signed as i64 * 4)
}

/// `word` with its branch displacement replaced by `offset` bytes.
pub const fn with_branch_offset(word: u32, offset: i64) -> Result<u32, PatchError> {
    let Some((shift, bits)) = branch_field(word) else {
        return Err(PatchError::NotBranch);
    };
    if offset % 4 != 0 || !fits_signed(offset / 4, bits) {
        return Err(PatchError::OutOfRange);
    }
    let mask = ((1u32 << bits) - 1) << shift;
    Ok(word & !mask | field(offset / 4, bits) << shift)
}

const fn read_word(code: &[u8], at: usize) -> Result<u32, PatchError> {
    if at % 4 != 0 || at + 4 > code.len() {
        return Err(PatchError::OutOfBounds);
    }
    Ok(u32::from_le_bytes([
        code[at],
        code[at + 1],
        code[at + 2],
        code[at + 3],
    ]))
}

/// The absolute target of the branch at `code[at..]`, where `code[0]` executes at `origin`.
pub const fn branch_target(code: &[u8], origin: u64, at: usize) -> Result<u64, PatchError> {
    let word = match read_word(code, at) {
        Ok(word) => word,
        Err(error) => return Err(error),
    };
    match branch_offset(word) {
        Some(offset) => Ok(origin.wrapping_add(at as u64).wrapping_add(offset as u64)),
        None => Err(PatchError::NotBranch),
    }
}

/// Points the branch at `code[at..]` (any patchable kind) to the absolute `target`; nothing is
/// written on error.
pub const fn retarget(
    code: &mut [u8],
    origin: u64,
    at: usize,
    target: u64,
) -> Result<(), PatchError> {
    let word = match read_word(code, at) {
        Ok(word) => word,
        Err(error) => return Err(error),
    };
    let offset = target.wrapping_sub(origin.wrapping_add(at as u64)) as i64;
    let word = match with_branch_offset(word, offset) {
        Ok(word) => word,
        Err(error) => return Err(error),
    };
    let bytes = word.to_le_bytes();
    code[at] = bytes[0];
    code[at + 1] = bytes[1];
    code[at + 2] = bytes[2];
    code[at + 3] = bytes[3];
    Ok(())
}

// -------------------------------------------------------------------------------------------
// The backwards emitter.

/// A backwards-filling `AArch64` code buffer.
pub struct Emitter<'a> {
    buf: &'a mut [u8],
    pos: usize,
    origin: u64,
    full: bool,
}

impl<'a> Emitter<'a> {
    /// An emitter over `buf`, which will execute at address `origin` (the address of
    /// `buf[0]`); the cursor starts at the end of the buffer, rounded down to 4 bytes.
    pub const fn new(buf: &'a mut [u8], origin: u64) -> Self {
        let pos = buf.len() & !3;
        Self {
            buf,
            pos,
            origin,
            full: false,
        }
    }

    /// The buffer offset of the most recently emitted word (the start of the code so far).
    pub const fn pos(&self) -> usize {
        self.pos
    }

    /// The execution address of [`Emitter::pos`]; the next word is placed at `addr() - 4`.
    pub const fn addr(&self) -> u64 {
        self.addr_of(self.pos)
    }

    /// The execution address of buffer offset `pos`.
    pub const fn addr_of(&self, pos: usize) -> u64 {
        self.origin.wrapping_add(pos as u64)
    }

    /// Whether a word has failed to fit (see [`EmitError::Full`]).
    pub const fn is_full(&self) -> bool {
        self.full
    }

    /// The code emitted so far, `buf[pos..]`.
    pub fn code(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// The whole buffer, for patching already emitted code by offset.
    pub fn buf_mut(&mut self) -> &mut [u8] {
        &mut self.buf[..]
    }

    /// Ends emission, returning the start offset of the code or [`EmitError::Full`].
    pub const fn finish(self) -> Result<usize, EmitError> {
        if self.full {
            Err(EmitError::Full)
        } else {
            Ok(self.pos)
        }
    }

    /// Places one word below the cursor.
    pub const fn put(&mut self, word: u32) {
        if self.full || self.pos < 4 {
            self.full = true;
            return;
        }
        self.pos -= 4;
        let bytes = word.to_le_bytes();
        self.buf[self.pos] = bytes[0];
        self.buf[self.pos + 1] = bytes[1];
        self.buf[self.pos + 2] = bytes[2];
        self.buf[self.pos + 3] = bytes[3];
    }

    /// Places an encoded word, or returns the encoding error without writing.
    pub const fn emit(&mut self, word: Result<u32, EmitError>) -> Result<(), EmitError> {
        match word {
            Ok(word) => {
                self.put(word);
                if self.full {
                    Err(EmitError::Full)
                } else {
                    Ok(())
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Places 8 data bytes (a literal; align first with [`Emitter::align`] for an aligned load).
    pub const fn put_u64(&mut self, value: u64) {
        self.put((value >> 32) as u32);
        self.put(value as u32);
    }

    /// Places `nop`s until the execution address of the cursor is a multiple of `align`
    /// (a power of two, at least 4).
    pub const fn align(&mut self, align: u64) {
        while !self.full && !self.addr().is_multiple_of(align) {
            self.put(NOP);
        }
    }

    /// Places `words` so that they execute in the given order.
    pub fn put_sequence(&mut self, words: &[u32]) {
        for &word in words.iter().rev() {
            self.put(word);
        }
    }

    /// Sets `rd` to `value` with the shortest sequence ([`imm_sequence`]).
    pub fn load_imm(&mut self, rd: Gpr, value: u64) -> Result<(), EmitError> {
        let sequence = imm_sequence(rd, value)?;
        self.put_sequence(sequence.words());
        if self.full {
            Err(EmitError::Full)
        } else {
            Ok(())
        }
    }

    /// Sets `rd` to `value` with the fixed `movz` + 3 × `movk` form.
    pub fn load_imm_fixed(&mut self, rd: Gpr, value: u64) -> Result<(), EmitError> {
        let sequence = imm_sequence_fixed(rd, value)?;
        self.put_sequence(sequence.words());
        if self.full {
            Err(EmitError::Full)
        } else {
            Ok(())
        }
    }

    /// The displacement from the next word (at `addr() - 4`) to `target`.
    pub const fn rel(&self, target: u64) -> i64 {
        target.wrapping_sub(self.addr().wrapping_sub(4)) as i64
    }

    /// `b target`.
    pub const fn b(&mut self, target: u64) -> Result<(), EmitError> {
        let offset = self.rel(target);
        self.emit(b(offset))
    }

    /// `bl target`.
    pub const fn bl(&mut self, target: u64) -> Result<(), EmitError> {
        let offset = self.rel(target);
        self.emit(bl(offset))
    }

    /// `b.cond target`.
    pub const fn b_cond(&mut self, cond: Cond, target: u64) -> Result<(), EmitError> {
        let offset = self.rel(target);
        self.emit(b_cond(cond, offset))
    }

    /// `cbz`/`cbnz rt, target`.
    pub const fn cbz(
        &mut self,
        nonzero: bool,
        w: Width,
        rt: Gpr,
        target: u64,
    ) -> Result<(), EmitError> {
        let offset = self.rel(target);
        self.emit(cbz(nonzero, w, rt, offset))
    }

    /// `tbz`/`tbnz rt, #bit, target`.
    pub const fn tbz(
        &mut self,
        nonzero: bool,
        rt: Gpr,
        bit: u32,
        target: u64,
    ) -> Result<(), EmitError> {
        let offset = self.rel(target);
        self.emit(tbz(nonzero, rt, bit, offset))
    }

    /// `adr rd, target`.
    pub const fn adr(&mut self, rd: Gpr, target: u64) -> Result<(), EmitError> {
        let offset = self.rel(target);
        self.emit(adr(rd, offset))
    }

    /// `adr rd, <buffer offset pos>`.
    pub const fn adr_pos(&mut self, rd: Gpr, pos: usize) -> Result<(), EmitError> {
        let target = self.addr_of(pos);
        self.adr(rd, target)
    }

    /// `ldr dt, target` (literal).
    pub const fn ldr_literal_fp(&mut self, rt: Fpr, target: u64) -> Result<(), EmitError> {
        let offset = self.rel(target);
        self.emit(ldr_literal_fp(rt, offset))
    }

    /// `ldr xt, target` (literal).
    pub const fn ldr_literal(
        &mut self,
        kind: Literal,
        rt: Gpr,
        target: u64,
    ) -> Result<(), EmitError> {
        let offset = self.rel(target);
        self.emit(ldr_literal(kind, rt, offset))
    }
}

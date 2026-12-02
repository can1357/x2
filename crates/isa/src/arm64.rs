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
//! [`a64`] exposes the complete Arm A64 instruction definitions (including scalar FP,
//! Advanced SIMD, and CSSC), regardless of the host architecture. [`encode!`] builds a word
//! from a named definition with checked field widths. The convenience functions below apply
//! additional architectural constraints, distinguish [`Gpr::SP`] from [`Gpr::ZR`], and plan
//! immediates and relocations for the JIT; they use the same definitions to produce words.
//! [`instruction`] and [`decode`] inspect the emitter profile without allocating. Raw [`a64`]
//! field constructors can encode extensions outside that profile; such words print as data.
//!
//! A full buffer is sticky: once a word does not fit nothing more is written and
//! [`Emitter::finish`] reports [`EmitError::Full`].

mod decode;
mod features;
pub use decode::{Instruction, Memory, Operand, decode, instruction, relative_target};
pub use features::{CpuFeatures, Cssc};

/// Arm's complete A64 encoding forms, grouped by instruction class and family.
/// Each leaf contains a `const fn` of the same name, in instruction-diagram field order.
pub use aarchmrs_instructions::A64 as a64;
pub use aarchmrs_types::{BitValue, InstructionCode};

/// An unsigned field of an A64 encoding. Unlike `BitValue::new_u32`, checks in release too.
/// The destination constructor infers `BITS`.
pub const fn unsigned_field<const BITS: u32>(value: u32) -> Result<BitValue<BITS>, EmitError> {
    if BITS == 0 || BITS > 32 || value > u32::MAX >> (32 - BITS) {
        Err(EmitError::Immediate)
    } else {
        Ok(BitValue::new_u32(value))
    }
}

/// A two's-complement field of an A64 encoding, checked before narrowing to `BITS`.
pub const fn signed_field<const BITS: u32>(value: i32) -> Result<BitValue<BITS>, EmitError> {
    if BITS == 0 || BITS > 32 || !fits_signed(value as i64, BITS) {
        Err(EmitError::Immediate)
    } else {
        Ok(BitValue::new_i32(value))
    }
}

/// Encode any generated A64 form with unsigned diagram fields, returning `Result<u32, EmitError>`
/// in runtime or `const` code.
///
/// Checks each field's width, not architectural feature availability, reserved operand combinations
/// or address alignment. Use the typed convenience functions below for validated byte offsets,
/// SP/ZR operands and assembler aliases. For signed fields use [`signed_field`] and the [`a64`]
/// constructor directly.
///
/// ```
/// use isa::arm64::{encode, EmitError};
/// // zip1 v0.16b, v1.16b, v2.16b (Q, size, Rm, Rn, Rd)
/// assert_eq!(encode!(simd_dp::asimdperm, ZIP1_asimdperm_only(1, 0, 2, 1, 0)), Ok(0x4e02_3820));
/// assert_eq!(encode!(simd_dp::asimdperm, ZIP1_asimdperm_only(1, 0, 32, 1, 0)), Err(EmitError::Immediate));
/// ```
#[macro_export]
macro_rules! encode_a64 {
    ($($group:ident)::+, $name:ident()) => {
        ::core::result::Result::<u32, $crate::arm64::EmitError>::Ok(
            $crate::arm64::a64::$($group)::+::$name::$name().unpack()
        )
    };
    ($($group:ident)::+, $name:ident($($arg:expr),+ $(,)?)) => {
        'encode_word: {
            ::core::result::Result::Ok($crate::arm64::a64::$($group)::+::$name::$name(
                $(match $crate::arm64::unsigned_field($arg) {
                    ::core::result::Result::Ok(field) => field,
                    ::core::result::Result::Err(error) => break 'encode_word ::core::result::Result::Err(error),
                }),+
            ).unpack())
        }
    };
}
pub use crate::encode_a64 as encode;

// Internal callers have already validated the arguments or they are known-width fields.
// Variants in one selector have the same field offsets. Pack the operands once with the
// first (widest) form; select only the constant opcode. Matching *after* packing would make
// LLVM duplicate operand computation across arms when the operation is selected at runtime.
macro_rules! form {
    ($class:ident::$family:ident, $name:ident($($arg:expr),* $(,)?)) => {
        a64::$class::$family::$name::$name($(BitValue::new_u32($arg)),*).unpack()
    };
    (@zero $arg:expr) => { 0 };
    (@opcode $class:ident::$family:ident, $name:ident($($arg:expr),* $(,)?)) => {
        const { form!($class::$family, $name($(form!(@zero $arg)),*)) }
    };
    // Width and opcode are independent dimensions. Keeping them separate lets LLVM lower
    // consecutive opcodes to arithmetic (e.g. ADD/SUB) or one indexed load instead of a
    // branch tree for the Cartesian product. Both constants come from the instruction data.
    ($class:ident::$family:ident, $args:tt, $width:expr, $op:expr => {
        $first_pat:pat => [$w0:ident, $x0:ident] $(, $pat:pat => [$w:ident, $x:ident])* $(,)?
    }) => {{
        let short = match $op {
            $first_pat => form!(@opcode $class::$family, $w0 $args),
            $($pat => form!(@opcode $class::$family, $w $args),)*
        };
        let widen = match $op {
            $first_pat => form!(@opcode $class::$family, $w0 $args) ^ form!(@opcode $class::$family, $x0 $args),
            $($pat => form!(@opcode $class::$family, $w $args) ^ form!(@opcode $class::$family, $x $args),)*
        };
        let fields = form!($class::$family, $x0 $args) ^ form!(@opcode $class::$family, $x0 $args);
        fields | (short ^ if matches!($width, Width::X) { widen } else { 0 })
    }};
    ($class:ident::$family:ident, $args:tt, $selector:expr => {
        $first_pat:pat => $first:ident $(, $pat:pat => $name:ident)* $(,)? $(; $otherwise:expr)?
    }) => {{
        let fields = form!($class::$family, $first $args)
            ^ form!(@opcode $class::$family, $first $args);
        let opcode = match $selector {
            $first_pat => form!(@opcode $class::$family, $first $args),
            $($pat => form!(@opcode $class::$family, $name $args),)*
            $(_ => $otherwise,)?
        };
        opcode | fields
    }};
}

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
    #[inline]
    pub const fn x(n: u8) -> Option<Self> {
        if n <= 30 { Some(Self(n)) } else { None }
    }

    /// The 5-bit field value (31 for both `sp` and the zero register).
    #[inline]
    pub const fn code(self) -> u32 {
        if self.0 > 30 { 31 } else { self.0 as u32 }
    }

    /// The register field for an operand where code 31 means the zero register, not `sp`.
    #[inline]
    pub const fn code_zr(self) -> Result<u32, EmitError> {
        if self.is_sp() {
            Err(EmitError::Register)
        } else {
            Ok(self.code())
        }
    }

    /// The register field for an operand where code 31 means `sp`, not the zero register.
    #[inline]
    pub const fn code_sp(self) -> Result<u32, EmitError> {
        if self.is_zr() {
            Err(EmitError::Register)
        } else {
            Ok(self.code())
        }
    }

    /// The register number `0..=30`, or `None` for `sp` and the zero register.
    #[inline]
    pub const fn number(self) -> Option<u8> {
        if self.0 <= 30 { Some(self.0) } else { None }
    }

    #[inline]
    const fn is_sp(self) -> bool {
        self.0 == 32
    }

    #[inline]
    const fn is_zr(self) -> bool {
        self.0 == 33
    }
}

/// A floating-point/SIMD register `v0`-`v31`: scalar forms use its low bits (`d`/`s`), the
/// 128-bit forms the whole `q` register.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Fpr(u8);

impl Fpr {
    /// The register `d<n>` for `n` in `0..=31`.
    #[inline]
    pub const fn d(n: u8) -> Option<Self> {
        if n <= 31 { Some(Self(n)) } else { None }
    }

    /// The 5-bit field value.
    #[inline]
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
    /// The number of bits.
    #[inline]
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

mod atomic;
pub use atomic::{
    LseOp, acquire_exclusive, acquire_load, clear_exclusive, lse_cas, lse_rmw, release_exclusive, release_store,
};

#[inline]
const fn fits_signed(value: i64, bits: u32) -> bool {
    let limit = 1i64 << (bits - 1);
    value >= -limit && value < limit
}

/// The low `bits` bits of `value`.
#[inline]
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
    const fn sets_flags(self) -> bool {
        matches!(self, Self::Adds | Self::Subs)
    }

    /// The destination field: `sp` for the plain forms, the zero register for flag setters.
    const fn rd(self, rd: Gpr) -> Result<u32, EmitError> {
        if self.sets_flags() {
            rd.code_zr()
        } else {
            rd.code_sp()
        }
    }
}

/// `op rd, rn, #imm12{, lsl #12}` (`rn` and, without flags, `rd` may be `sp`).
#[inline]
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
    let rn = tri!(rn.code_sp());
    Ok(
        form!(dpimm::addsub_imm, (lsl12 as u32, imm12, rn, rd), w, op => {
            AddSub::Add => [ADD_32_addsub_imm, ADD_64_addsub_imm],
            AddSub::Adds => [ADDS_32S_addsub_imm, ADDS_64S_addsub_imm],
            AddSub::Sub => [SUB_32_addsub_imm, SUB_64_addsub_imm],
            AddSub::Subs => [SUBS_32S_addsub_imm, SUBS_64S_addsub_imm],
        }),
    )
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
#[inline]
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
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    let rm = tri!(rm.code_zr());
    Ok(
        form!(dpreg::addsub_shift, (shift as u32, rm, amount, rn, rd), w, op => {
            AddSub::Add => [ADD_32_addsub_shift, ADD_64_addsub_shift],
            AddSub::Adds => [ADDS_32_addsub_shift, ADDS_64_addsub_shift],
            AddSub::Sub => [SUB_32_addsub_shift, SUB_64_addsub_shift],
            AddSub::Subs => [SUBS_32_addsub_shift, SUBS_64_addsub_shift],
        }),
    )
}

/// `op rd, rn, rm, extend{ #amount}` (`amount` 0-4; `rn` and, without flags, `rd` may be
/// `sp`; `rm` is a `w` register unless the extension is `uxtx`/`sxtx`).
#[inline]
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
    let rn = tri!(rn.code_sp());
    let rm = tri!(rm.code_zr());
    Ok(
        form!(dpreg::addsub_ext, (rm, extend as u32, amount, rn, rd), w, op => {
            AddSub::Add => [ADD_32_addsub_ext, ADD_64_addsub_ext],
            AddSub::Adds => [ADDS_32S_addsub_ext, ADDS_64S_addsub_ext],
            AddSub::Sub => [SUB_32_addsub_ext, SUB_64_addsub_ext],
            AddSub::Subs => [SUBS_32S_addsub_ext, SUBS_64S_addsub_ext],
        }),
    )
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

#[inline]
const fn logical_fields(
    op: Logic,
    w: Width,
    rd: u32,
    rn: u32,
    bits: u32,
) -> Result<u32, EmitError> {
    let immr = (bits >> 6) & 63;
    let imms = bits & 63;
    Ok(match w {
        Width::W => form!(dpimm::log_imm, (immr, imms, rn, rd), op => {
            Logic::And => AND_32_log_imm, Logic::Orr => ORR_32_log_imm,
            Logic::Eor => EOR_32_log_imm, Logic::Ands => ANDS_32S_log_imm;
            return Err(EmitError::Immediate)
        }),
        Width::X => form!(dpimm::log_imm, (bits >> 12, immr, imms, rn, rd), op => {
            Logic::And => AND_64_log_imm, Logic::Orr => ORR_64_log_imm,
            Logic::Eor => EOR_64_log_imm, Logic::Ands => ANDS_64S_log_imm;
            return Err(EmitError::Immediate)
        }),
    })
}

/// `op rd, rn, #imm` for `and`, `orr`, `eor` and `ands` (`rd` may be `sp` except for `ands`).
#[inline]
pub const fn logical_imm(
    op: Logic,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    imm: u64,
) -> Result<u32, EmitError> {
    if matches!(op, Logic::Bic | Logic::Orn | Logic::Eon | Logic::Bics) {
        return Err(EmitError::Immediate);
    }
    let Some(bits) = encode_logical_imm(imm, w) else {
        return Err(EmitError::Immediate);
    };
    let rd = tri!(if matches!(op, Logic::Ands) {
        rd.code_zr()
    } else {
        rd.code_sp()
    });
    let rn = tri!(rn.code_zr());
    logical_fields(op, w, rd, rn, bits)
}

/// `op rd, rn, rm{, shift #amount}` for every logical operation (no `sp`).
#[inline]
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
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    let rm = tri!(rm.code_zr());
    Ok(
        form!(dpreg::log_shift, (shift as u32, rm, amount, rn, rd), w, op => {
            Logic::And => [AND_32_log_shift, AND_64_log_shift],
            Logic::Bic => [BIC_32_log_shift, BIC_64_log_shift],
            Logic::Orr => [ORR_32_log_shift, ORR_64_log_shift],
            Logic::Orn => [ORN_32_log_shift, ORN_64_log_shift],
            Logic::Eor => [EOR_32_log_shift, EOR_64_log_shift],
            Logic::Eon => [EON_32_log_shift, EON_64_log_shift],
            Logic::Ands => [ANDS_32_log_shift, ANDS_64_log_shift],
            Logic::Bics => [BICS_32_log_shift, BICS_64_log_shift],
        }),
    )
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

#[inline]
const fn move_wide_fields(op: MoveWide, w: Width, rd: u32, imm16: u16, hw: u32) -> u32 {
    form!(dpimm::movewide, (hw, imm16 as u32, rd), w, op => {
        MoveWide::Movn => [MOVN_32_movewide, MOVN_64_movewide],
        MoveWide::Movz => [MOVZ_32_movewide, MOVZ_64_movewide],
        MoveWide::Movk => [MOVK_32_movewide, MOVK_64_movewide],
    })
}

/// `op rd, #imm16, lsl #shift` (`shift` 0 or 16, and 32 or 48 for `x`).
#[inline]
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
    Ok(move_wide_fields(
        op,
        w,
        tri!(rd.code_zr()),
        imm16,
        shift / 16,
    ))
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

/// Halfwords that no logical immediate can match. For an element at least 16 bits wide,
/// a 16-bit window on its circular run of ones has at most two transitions (including
/// the wrap from bit 15 to bit 0). Shorter elements repeat at least twice per halfword.
const fn non_bitmask_halves(value: u64) -> u32 {
    let mut mask = 0;
    let mut i = 0;
    while i < 4 {
        let h = halfword(value, i);
        if h as u8 != (h >> 8) as u8 && (h ^ h.rotate_left(1)).count_ones() > 2 {
            mask |= 1 << i;
        }
        i += 1;
    }
    mask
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
    let rd_code = tri!(rd.code_zr());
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
    let required = if wide > 2 { non_bitmask_halves(value) } else { 0 };
    if wide > 1 && required == 0 {
        if let Some(bits) = encode_logical_imm(value, Width::X) {
            out.push(tri!(logical_fields(
                Logic::Orr,
                Width::X,
                rd_code,
                31,
                bits
            )));
            return Ok(out);
        }
        if value >> 32 == 0
            && let Some(bits) = encode_logical_imm(value, Width::W)
        {
            out.push(tri!(logical_fields(
                Logic::Orr,
                Width::W,
                rd_code,
                31,
                bits
            )));
            return Ok(out);
        }
    }
    if wide > 2 && required.count_ones() <= wide - 2 {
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
            if set & required == required && set.count_ones() == replaced {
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
                                Some(tri!(logical_fields(
                                    Logic::Orr,
                                    Width::X,
                                    rd_code,
                                    31,
                                    bits
                                )))
                            } else if candidate >> 32 == 0
                                && let Some(bits) = encode_logical_imm(candidate, Width::W)
                            {
                                Some(tri!(logical_fields(
                                    Logic::Orr,
                                    Width::W,
                                    rd_code,
                                    31,
                                    bits
                                )))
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
                    out.push(move_wide_fields(
                        MoveWide::Movk,
                        Width::X,
                        rd_code,
                        half,
                        index,
                    ));
                }
                index += 1;
            }
            return Ok(out);
        }
    }
    let filler: u16 = if zeros <= ones { 0 } else { 0xffff };
    let mut first = true;
    let mut index = 0;
    while index < halves {
        let half = halfword(value, index);
        if half != filler {
            if first {
                if filler == 0 {
                    out.push(move_wide_fields(MoveWide::Movz, w, rd_code, half, index));
                } else {
                    out.push(move_wide_fields(MoveWide::Movn, w, rd_code, !half, index));
                }
                first = false;
            } else {
                out.push(move_wide_fields(MoveWide::Movk, w, rd_code, half, index));
            }
        }
        index += 1;
    }
    if first {
        // Every halfword equals the filler: 0 or all ones.
        if filler == 0 {
            out.push(move_wide_fields(MoveWide::Movz, w, rd_code, 0, 0));
        } else {
            out.push(move_wide_fields(MoveWide::Movn, w, rd_code, 0, 0));
        }
    }
    Ok(out)
}

/// The fixed four-instruction `movz` + 3 × `movk` load of a 64-bit address (patchable, and
/// the contract's helper-call form with `x17`).
pub const fn imm_sequence_fixed(rd: Gpr, value: u64) -> Result<ImmSequence, EmitError> {
    let rd_code = tri!(rd.code_zr());
    let mut out = ImmSequence {
        words: [0; 4],
        len: 0,
    };
    out.push(move_wide_fields(
        MoveWide::Movz,
        Width::X,
        rd_code,
        halfword(value, 0),
        0,
    ));
    let mut index = 1;
    while index < 4 {
        out.push(move_wide_fields(
            MoveWide::Movk,
            Width::X,
            rd_code,
            halfword(value, index),
            index,
        ));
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
#[inline]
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
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    Ok(form!(dpimm::bitfield, (immr, imms, rn, rd), w, op => {
        Bitfield::Sbfm => [SBFM_32M_bitfield, SBFM_64M_bitfield],
        Bitfield::Bfm => [BFM_32M_bitfield, BFM_64M_bitfield],
        Bitfield::Ubfm => [UBFM_32M_bitfield, UBFM_64M_bitfield],
    }))
}

/// `extr rd, rn, rm, #lsb` (also `ror rd, rs, #lsb` with `rn == rm`).
#[inline]
pub const fn extr(w: Width, rd: Gpr, rn: Gpr, rm: Gpr, lsb: u32) -> Result<u32, EmitError> {
    if lsb >= w.bits() {
        return Err(EmitError::Immediate);
    }
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    let rm = tri!(rm.code_zr());
    Ok(form!(dpimm::extract, (rm, lsb, rn, rd), w => {
        Width::X => EXTR_64_extract,
        Width::W => EXTR_32_extract,
    }))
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
#[inline]
pub const fn data_reg(op: DataReg, w: Width, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    let rm = tri!(rm.code_zr());
    Ok(form!(dpreg::dp_2src, (rm, rn, rd), w, op => {
        DataReg::Udiv => [UDIV_32_dp_2src, UDIV_64_dp_2src],
        DataReg::Sdiv => [SDIV_32_dp_2src, SDIV_64_dp_2src],
        DataReg::Lsl => [LSLV_32_dp_2src, LSLV_64_dp_2src],
        DataReg::Lsr => [LSRV_32_dp_2src, LSRV_64_dp_2src],
        DataReg::Asr => [ASRV_32_dp_2src, ASRV_64_dp_2src],
        DataReg::Ror => [RORV_32_dp_2src, RORV_64_dp_2src],
        DataReg::Smin(_) => [SMIN_32_dp_2src, SMIN_64_dp_2src],
        DataReg::Smax(_) => [SMAX_32_dp_2src, SMAX_64_dp_2src],
    }))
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
#[inline]
pub const fn data_reg1(op: DataReg1, w: Width, rd: Gpr, rn: Gpr) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    Ok(form!(dpreg::dp_1src, (rn, rd), w, op => {
        DataReg1::Rbit => [RBIT_32_dp_1src, RBIT_64_dp_1src],
        DataReg1::Rev => [REV_32_dp_1src, REV_64_dp_1src],
        DataReg1::Clz => [CLZ_32_dp_1src, CLZ_64_dp_1src],
        DataReg1::Cls => [CLS_32_dp_1src, CLS_64_dp_1src],
    }))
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
#[inline]
pub const fn mul3(
    op: MulOp,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    rm: Gpr,
    ra: Gpr,
) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    let rm = tri!(rm.code_zr());
    let ra = tri!(ra.code_zr());
    Ok(match w {
        Width::W => form!(dpreg::dp_3src, (rm, ra, rn, rd), op => {
            MulOp::Madd => MADD_32A_dp_3src, MulOp::Msub => MSUB_32A_dp_3src;
            return Err(EmitError::Register)
        }),
        Width::X => form!(dpreg::dp_3src, (rm, ra, rn, rd), op => {
            MulOp::Madd => MADD_64A_dp_3src,
            MulOp::Msub => MSUB_64A_dp_3src,
            MulOp::Smaddl => SMADDL_64WA_dp_3src,
            MulOp::Smsubl => SMSUBL_64WA_dp_3src,
            MulOp::Umaddl => UMADDL_64WA_dp_3src,
            MulOp::Umsubl => UMSUBL_64WA_dp_3src,
        }),
    })
}

/// `mul rd, rn, rm` (`madd` with the zero register).
pub const fn mul(w: Width, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<u32, EmitError> {
    mul3(MulOp::Madd, w, rd, rn, rm, Gpr::ZR)
}

/// `smulh xd, xn, xm` (high 64 bits of the signed product), or `umulh` when `!signed`.
#[inline]
pub const fn mulh(signed: bool, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    let rm = tri!(rm.code_zr());
    Ok(form!(dpreg::dp_3src, (rm, rn, rd), signed => {
        true => SMULH_64_dp_3src,
        false => UMULH_64_dp_3src,
    }))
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
#[inline]
pub const fn cond_select(
    op: CondSel,
    w: Width,
    rd: Gpr,
    rn: Gpr,
    rm: Gpr,
    cond: Cond,
) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    let rn = tri!(rn.code_zr());
    let rm = tri!(rm.code_zr());
    Ok(form!(dpreg::condsel, (rm, cond.code(), rn, rd), w, op => {
        CondSel::Csel => [CSEL_32_condsel, CSEL_64_condsel],
        CondSel::Csinc => [CSINC_32_condsel, CSINC_64_condsel],
        CondSel::Csinv => [CSINV_32_condsel, CSINV_64_condsel],
        CondSel::Csneg => [CSNEG_32_condsel, CSNEG_64_condsel],
    }))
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
#[inline]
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
    let rn = tri!(rn.code_zr());
    Ok(match op2 {
        CcmpOperand::Reg(rm) => {
            let rm = tri!(rm.code_zr());
            form!(dpreg::condcmp_reg, (rm, cond.code(), rn, nzcv), w, negate => {
                true => [CCMN_32_condcmp_reg, CCMN_64_condcmp_reg],
                false => [CCMP_32_condcmp_reg, CCMP_64_condcmp_reg],
            })
        }
        CcmpOperand::Imm(imm) => {
            if imm > 31 {
                return Err(EmitError::Immediate);
            }
            form!(dpreg::condcmp_imm, (imm, cond.code(), rn, nzcv), w, negate => {
                true => [CCMN_32_condcmp_imm, CCMN_64_condcmp_imm],
                false => [CCMP_32_condcmp_imm, CCMP_64_condcmp_imm],
            })
        }
    })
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
    const fn scale(self) -> u32 {
        match self {
            Self::Strb | Self::Ldrb | Self::LdrsbW | Self::LdrsbX => 0,
            Self::Strh | Self::Ldrh | Self::LdrshW | Self::LdrshX => 1,
            Self::StrW | Self::LdrW | Self::Ldrsw => 2,
            Self::StrX | Self::LdrX => 3,
        }
    }

    /// The access size in bytes.
    pub const fn size(self) -> u32 {
        1 << self.scale()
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

#[derive(Clone, Copy)]
enum Mem {
    Int(IntMem),
    S(FpMem),
    D(FpMem),
    Q(FpMem),
}

// Most callers know both the operation and address mode. Keep the match visible even
// across a crate boundary; otherwise its cold, unrelated modes prevent specialization.
#[inline(always)]
const fn mem_word(op: Mem, rt: u32, addr: Addr) -> Result<u32, EmitError> {
    Ok(match addr {
        Addr::Scaled(rn, offset) => {
            let rn = tri!(rn.code_sp());
            let scale = match op {
                Mem::Int(op) => op.scale(),
                Mem::S(_) => 2,
                Mem::D(_) => 3,
                Mem::Q(_) => 4,
            };
            if offset & ((1 << scale) - 1) != 0 {
                return Err(EmitError::Misaligned);
            }
            let imm = (offset as u64) >> scale;
            if imm > 4095 {
                return Err(EmitError::OutOfRange);
            }
            let imm = imm as u32;
            form!(ldst::ldst_pos, (imm, rn, rt), op => {
                Mem::Int(IntMem::Strb) => STRB_32_ldst_pos,
                Mem::Int(IntMem::Ldrb) => LDRB_32_ldst_pos,
                Mem::Int(IntMem::LdrsbX) => LDRSB_64_ldst_pos,
                Mem::Int(IntMem::LdrsbW) => LDRSB_32_ldst_pos,
                Mem::Int(IntMem::Strh) => STRH_32_ldst_pos,
                Mem::Int(IntMem::Ldrh) => LDRH_32_ldst_pos,
                Mem::Int(IntMem::LdrshX) => LDRSH_64_ldst_pos,
                Mem::Int(IntMem::LdrshW) => LDRSH_32_ldst_pos,
                Mem::Int(IntMem::StrW) => STR_32_ldst_pos,
                Mem::Int(IntMem::LdrW) => LDR_32_ldst_pos,
                Mem::Int(IntMem::Ldrsw) => LDRSW_64_ldst_pos,
                Mem::Int(IntMem::StrX) => STR_64_ldst_pos,
                Mem::Int(IntMem::LdrX) => LDR_64_ldst_pos,
                Mem::S(FpMem::Str) => STR_S_ldst_pos,
                Mem::S(FpMem::Ldr) => LDR_S_ldst_pos,
                Mem::D(FpMem::Str) => STR_D_ldst_pos,
                Mem::D(FpMem::Ldr) => LDR_D_ldst_pos,
                Mem::Q(FpMem::Str) => STR_Q_ldst_pos,
                Mem::Q(FpMem::Ldr) => LDR_Q_ldst_pos,
            })
        }
        Addr::Unscaled(rn, offset) | Addr::Pre(rn, offset) | Addr::Post(rn, offset) => {
            let rn = tri!(rn.code_sp());
            if !fits_signed(offset, 9) {
                return Err(EmitError::OutOfRange);
            }
            let imm = field(offset, 9);
            match addr {
                Addr::Pre(..) => form!(ldst::ldst_immpre, (imm, rn, rt), op => {
                    Mem::Int(IntMem::Strb) => STRB_32_ldst_immpre,
                    Mem::Int(IntMem::Ldrb) => LDRB_32_ldst_immpre,
                    Mem::Int(IntMem::LdrsbX) => LDRSB_64_ldst_immpre,
                    Mem::Int(IntMem::LdrsbW) => LDRSB_32_ldst_immpre,
                    Mem::Int(IntMem::Strh) => STRH_32_ldst_immpre,
                    Mem::Int(IntMem::Ldrh) => LDRH_32_ldst_immpre,
                    Mem::Int(IntMem::LdrshX) => LDRSH_64_ldst_immpre,
                    Mem::Int(IntMem::LdrshW) => LDRSH_32_ldst_immpre,
                    Mem::Int(IntMem::StrW) => STR_32_ldst_immpre,
                    Mem::Int(IntMem::LdrW) => LDR_32_ldst_immpre,
                    Mem::Int(IntMem::Ldrsw) => LDRSW_64_ldst_immpre,
                    Mem::Int(IntMem::StrX) => STR_64_ldst_immpre,
                    Mem::Int(IntMem::LdrX) => LDR_64_ldst_immpre,
                    Mem::S(FpMem::Str) => STR_S_ldst_immpre,
                    Mem::S(FpMem::Ldr) => LDR_S_ldst_immpre,
                    Mem::D(FpMem::Str) => STR_D_ldst_immpre,
                    Mem::D(FpMem::Ldr) => LDR_D_ldst_immpre,
                    Mem::Q(FpMem::Str) => STR_Q_ldst_immpre,
                    Mem::Q(FpMem::Ldr) => LDR_Q_ldst_immpre,
                }),
                Addr::Post(..) => form!(ldst::ldst_immpost, (imm, rn, rt), op => {
                    Mem::Int(IntMem::Strb) => STRB_32_ldst_immpost,
                    Mem::Int(IntMem::Ldrb) => LDRB_32_ldst_immpost,
                    Mem::Int(IntMem::LdrsbX) => LDRSB_64_ldst_immpost,
                    Mem::Int(IntMem::LdrsbW) => LDRSB_32_ldst_immpost,
                    Mem::Int(IntMem::Strh) => STRH_32_ldst_immpost,
                    Mem::Int(IntMem::Ldrh) => LDRH_32_ldst_immpost,
                    Mem::Int(IntMem::LdrshX) => LDRSH_64_ldst_immpost,
                    Mem::Int(IntMem::LdrshW) => LDRSH_32_ldst_immpost,
                    Mem::Int(IntMem::StrW) => STR_32_ldst_immpost,
                    Mem::Int(IntMem::LdrW) => LDR_32_ldst_immpost,
                    Mem::Int(IntMem::Ldrsw) => LDRSW_64_ldst_immpost,
                    Mem::Int(IntMem::StrX) => STR_64_ldst_immpost,
                    Mem::Int(IntMem::LdrX) => LDR_64_ldst_immpost,
                    Mem::S(FpMem::Str) => STR_S_ldst_immpost,
                    Mem::S(FpMem::Ldr) => LDR_S_ldst_immpost,
                    Mem::D(FpMem::Str) => STR_D_ldst_immpost,
                    Mem::D(FpMem::Ldr) => LDR_D_ldst_immpost,
                    Mem::Q(FpMem::Str) => STR_Q_ldst_immpost,
                    Mem::Q(FpMem::Ldr) => LDR_Q_ldst_immpost,
                }),
                _ => form!(ldst::ldst_unscaled, (imm, rn, rt), op => {
                    Mem::Int(IntMem::Strb) => STURB_32_ldst_unscaled,
                    Mem::Int(IntMem::Ldrb) => LDURB_32_ldst_unscaled,
                    Mem::Int(IntMem::LdrsbX) => LDURSB_64_ldst_unscaled,
                    Mem::Int(IntMem::LdrsbW) => LDURSB_32_ldst_unscaled,
                    Mem::Int(IntMem::Strh) => STURH_32_ldst_unscaled,
                    Mem::Int(IntMem::Ldrh) => LDURH_32_ldst_unscaled,
                    Mem::Int(IntMem::LdrshX) => LDURSH_64_ldst_unscaled,
                    Mem::Int(IntMem::LdrshW) => LDURSH_32_ldst_unscaled,
                    Mem::Int(IntMem::StrW) => STUR_32_ldst_unscaled,
                    Mem::Int(IntMem::LdrW) => LDUR_32_ldst_unscaled,
                    Mem::Int(IntMem::Ldrsw) => LDURSW_64_ldst_unscaled,
                    Mem::Int(IntMem::StrX) => STUR_64_ldst_unscaled,
                    Mem::Int(IntMem::LdrX) => LDUR_64_ldst_unscaled,
                    Mem::S(FpMem::Str) => STUR_S_ldst_unscaled,
                    Mem::S(FpMem::Ldr) => LDUR_S_ldst_unscaled,
                    Mem::D(FpMem::Str) => STUR_D_ldst_unscaled,
                    Mem::D(FpMem::Ldr) => LDUR_D_ldst_unscaled,
                    Mem::Q(FpMem::Str) => STUR_Q_ldst_unscaled,
                    Mem::Q(FpMem::Ldr) => LDUR_Q_ldst_unscaled,
                }),
            }
        }
        Addr::Index(rn, rm, ext, shift) => {
            let rn = tri!(rn.code_sp());
            let rm = tri!(rm.code_zr());
            form!(ldst::ldst_regoff, (rm, ext.option(), shift as u32, rn, rt), op => {
                Mem::Int(IntMem::Strb) => STRB_32B_ldst_regoff,
                Mem::Int(IntMem::Ldrb) => LDRB_32B_ldst_regoff,
                Mem::Int(IntMem::LdrsbX) => LDRSB_64B_ldst_regoff,
                Mem::Int(IntMem::LdrsbW) => LDRSB_32B_ldst_regoff,
                Mem::Int(IntMem::Strh) => STRH_32_ldst_regoff,
                Mem::Int(IntMem::Ldrh) => LDRH_32_ldst_regoff,
                Mem::Int(IntMem::LdrshX) => LDRSH_64_ldst_regoff,
                Mem::Int(IntMem::LdrshW) => LDRSH_32_ldst_regoff,
                Mem::Int(IntMem::StrW) => STR_32_ldst_regoff,
                Mem::Int(IntMem::LdrW) => LDR_32_ldst_regoff,
                Mem::Int(IntMem::Ldrsw) => LDRSW_64_ldst_regoff,
                Mem::Int(IntMem::StrX) => STR_64_ldst_regoff,
                Mem::Int(IntMem::LdrX) => LDR_64_ldst_regoff,
                Mem::S(FpMem::Str) => STR_S_ldst_regoff,
                Mem::S(FpMem::Ldr) => LDR_S_ldst_regoff,
                Mem::D(FpMem::Str) => STR_D_ldst_regoff,
                Mem::D(FpMem::Ldr) => LDR_D_ldst_regoff,
                Mem::Q(FpMem::Str) => STR_Q_ldst_regoff,
                Mem::Q(FpMem::Ldr) => LDR_Q_ldst_regoff,
            })
        }
    })
}

/// An integer load or store; `rt` may be the zero register. Writeback forms whose base is
/// `rt` (unpredictable for loads) are rejected for loads.
#[inline(always)]
pub const fn ldst(op: IntMem, rt: Gpr, addr: Addr) -> Result<u32, EmitError> {
    let rt_code = tri!(rt.code_zr());
    if let Addr::Pre(rn, _) | Addr::Post(rn, _) = addr
        && !matches!(
            op,
            IntMem::Strb | IntMem::Strh | IntMem::StrW | IntMem::StrX
        )
        && rn.number().is_some()
        && rn.code() == rt_code
        && !rt.is_zr()
    {
        return Err(EmitError::Register);
    }
    mem_word(Mem::Int(op), rt_code, addr)
}

/// A double-precision load or store.
#[inline(always)]
pub const fn ldst_fp(op: FpMem, rt: Fpr, addr: Addr) -> Result<u32, EmitError> {
    mem_word(Mem::D(op), rt.code(), addr)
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
#[inline]
pub const fn ldr_literal(kind: Literal, rt: Gpr, offset: i64) -> Result<u32, EmitError> {
    let rt = tri!(rt.code_zr());
    let imm = tri!(imm19(offset));
    Ok(form!(ldst::loadlit, (imm, rt), kind => {
        Literal::W => LDR_32_loadlit,
        Literal::X => LDR_64_loadlit,
        Literal::Sw => LDRSW_64_loadlit,
    }))
}

/// `ldr dt, label` with a byte displacement from the instruction (±1 MiB, multiple of 4).
pub const fn ldr_literal_fp(rt: Fpr, offset: i64) -> Result<u32, EmitError> {
    let imm = tri!(imm19(offset));
    Ok(form!(ldst::loadlit, LDR_D_loadlit(imm, rt.code())))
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

#[derive(Clone, Copy)]
enum Pair {
    Int(PairOp),
    D(FpMem),
}

#[inline(always)]
const fn pair_word(op: Pair, rt: u32, rt2: u32, addr: PairAddr) -> Result<u32, EmitError> {
    let (rn, offset) = match addr {
        PairAddr::Offset(rn, offset) | PairAddr::Post(rn, offset) | PairAddr::Pre(rn, offset) => {
            (rn, offset)
        }
    };
    let rn = tri!(rn.code_sp());
    let scale = match op {
        Pair::Int(PairOp::StpW | PairOp::LdpW | PairOp::Ldpsw) => 2,
        _ => 3,
    };
    if offset & ((1 << scale) - 1) != 0 {
        return Err(EmitError::Misaligned);
    }
    let scaled = offset >> scale;
    if !fits_signed(scaled, 7) {
        return Err(EmitError::OutOfRange);
    }
    let imm = field(scaled, 7);
    Ok(match addr {
        PairAddr::Post(..) => form!(ldst::ldstpair_post, (imm, rt2, rn, rt), op => {
            Pair::Int(PairOp::StpW) => STP_32_ldstpair_post,
            Pair::Int(PairOp::LdpW) => LDP_32_ldstpair_post,
            Pair::Int(PairOp::Ldpsw) => LDPSW_64_ldstpair_post,
            Pair::Int(PairOp::StpX) => STP_64_ldstpair_post,
            Pair::Int(PairOp::LdpX) => LDP_64_ldstpair_post,
            Pair::D(FpMem::Str) => STP_D_ldstpair_post,
            Pair::D(FpMem::Ldr) => LDP_D_ldstpair_post,
        }),
        PairAddr::Offset(..) => form!(ldst::ldstpair_off, (imm, rt2, rn, rt), op => {
            Pair::Int(PairOp::StpW) => STP_32_ldstpair_off,
            Pair::Int(PairOp::LdpW) => LDP_32_ldstpair_off,
            Pair::Int(PairOp::Ldpsw) => LDPSW_64_ldstpair_off,
            Pair::Int(PairOp::StpX) => STP_64_ldstpair_off,
            Pair::Int(PairOp::LdpX) => LDP_64_ldstpair_off,
            Pair::D(FpMem::Str) => STP_D_ldstpair_off,
            Pair::D(FpMem::Ldr) => LDP_D_ldstpair_off,
        }),
        PairAddr::Pre(..) => form!(ldst::ldstpair_pre, (imm, rt2, rn, rt), op => {
            Pair::Int(PairOp::StpW) => STP_32_ldstpair_pre,
            Pair::Int(PairOp::LdpW) => LDP_32_ldstpair_pre,
            Pair::Int(PairOp::Ldpsw) => LDPSW_64_ldstpair_pre,
            Pair::Int(PairOp::StpX) => STP_64_ldstpair_pre,
            Pair::Int(PairOp::LdpX) => LDP_64_ldstpair_pre,
            Pair::D(FpMem::Str) => STP_D_ldstpair_pre,
            Pair::D(FpMem::Ldr) => LDP_D_ldstpair_pre,
        }),
    })
}

/// An integer load or store pair (`rt`, `rt2` may be the zero register).
#[inline(always)]
pub const fn ldst_pair(op: PairOp, rt: Gpr, rt2: Gpr, addr: PairAddr) -> Result<u32, EmitError> {
    pair_word(Pair::Int(op), tri!(rt.code_zr()), tri!(rt2.code_zr()), addr)
}

/// A double-precision load or store pair.
#[inline(always)]
pub const fn ldst_pair_fp(op: FpMem, rt: Fpr, rt2: Fpr, addr: PairAddr) -> Result<u32, EmitError> {
    pair_word(Pair::D(op), rt.code(), rt2.code(), addr)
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
    Ok(form!(
        control::branch_imm,
        B_only_branch_imm(tri!(branch_imm(offset, 26)))
    ))
}

/// `bl label` with a byte displacement from the instruction.
pub const fn bl(offset: i64) -> Result<u32, EmitError> {
    Ok(form!(
        control::branch_imm,
        BL_only_branch_imm(tri!(branch_imm(offset, 26)))
    ))
}

/// `b.cond label` with a byte displacement from the instruction.
pub const fn b_cond(cond: Cond, offset: i64) -> Result<u32, EmitError> {
    Ok(form!(
        control::condbranch,
        B_only_condbranch(tri!(imm19(offset)), cond.code())
    ))
}

/// `cbz rt, label`, or `cbnz` when `nonzero`.
#[inline]
pub const fn cbz(nonzero: bool, w: Width, rt: Gpr, offset: i64) -> Result<u32, EmitError> {
    let rt = tri!(rt.code_zr());
    let imm = tri!(imm19(offset));
    Ok(form!(control::compbranch, (imm, rt), w, nonzero => {
        false => [CBZ_32_compbranch, CBZ_64_compbranch],
        true => [CBNZ_32_compbranch, CBNZ_64_compbranch],
    }))
}

/// `tbz rt, #bit, label`, or `tbnz` when `nonzero` (bits 32-63 need an `x` register).
#[inline]
pub const fn tbz(nonzero: bool, rt: Gpr, bit: u32, offset: i64) -> Result<u32, EmitError> {
    if bit > 63 {
        return Err(EmitError::Immediate);
    }
    let rt = tri!(rt.code_zr());
    let imm = tri!(branch_imm(offset, 14));
    Ok(
        form!(control::testbranch, (bit >> 5, bit & 31, imm, rt), nonzero => {
            false => TBZ_only_testbranch,
            true => TBNZ_only_testbranch,
        }),
    )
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
#[inline]
pub const fn branch_reg(op: BranchReg, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_zr());
    Ok(form!(control::branch_reg, (rn), op => {
        BranchReg::Br => BR_64_branch_reg,
        BranchReg::Blr => BLR_64_branch_reg,
        BranchReg::Ret => RET_64R_branch_reg,
    }))
}

/// `adr rd, label` with a byte displacement (±1 MiB).
pub const fn adr(rd: Gpr, offset: i64) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    if !fits_signed(offset, 21) {
        return Err(EmitError::OutOfRange);
    }
    let imm = field(offset, 21);
    Ok(form!(
        dpimm::pcreladdr,
        ADR_only_pcreladdr(imm & 3, imm >> 2, rd)
    ))
}

/// `adrp rd, label` with a displacement between 4 KiB pages (multiple of 4096, ±4 GiB).
pub const fn adrp(rd: Gpr, offset: i64) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    if offset % 4096 != 0 {
        return Err(EmitError::Misaligned);
    }
    let pages = offset / 4096;
    if !fits_signed(pages, 21) {
        return Err(EmitError::OutOfRange);
    }
    let imm = field(pages, 21);
    Ok(form!(
        dpimm::pcreladdr,
        ADRP_only_pcreladdr(imm & 3, imm >> 2, rd)
    ))
}

/// `nop`.
pub const NOP: u32 = form!(control::hints, NOP_HI_hints());

/// `brk #imm16`.
pub const fn brk(imm16: u16) -> u32 {
    form!(control::exception, BRK_EX_exception(imm16 as u32))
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
#[inline]
pub const fn fp2(op: Fp2, rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    form!(simd_dp::floatdp2, (rm.code(), rn.code(), rd.code()), op => {
        Fp2::Fmul => FMUL_D_floatdp2,
        Fp2::Fdiv => FDIV_D_floatdp2,
        Fp2::Fadd => FADD_D_floatdp2,
        Fp2::Fsub => FSUB_D_floatdp2,
        Fp2::Fmax => FMAX_D_floatdp2,
        Fp2::Fmin => FMIN_D_floatdp2,
        Fp2::Fmaxnm => FMAXNM_D_floatdp2,
        Fp2::Fminnm => FMINNM_D_floatdp2,
        Fp2::Fnmul => FNMUL_D_floatdp2,
    })
}

/// `fmadd dd, dn, dm, da`: `dn * dm + da`, rounded once.
pub const fn fmadd(rd: Fpr, rn: Fpr, rm: Fpr, ra: Fpr) -> u32 {
    form!(
        simd_dp::floatdp3,
        FMADD_D_floatdp3(rm.code(), ra.code(), rn.code(), rd.code())
    )
}

/// `fnmsub dd, dn, dm, da`: `dn * dm - da`, rounded once.
pub const fn fnmsub(rd: Fpr, rn: Fpr, rm: Fpr, ra: Fpr) -> u32 {
    form!(
        simd_dp::floatdp3,
        FNMSUB_D_floatdp3(rm.code(), ra.code(), rn.code(), rd.code())
    )
}

/// `fsqrt vd.2d, vn.2d`: both lanes.
pub const fn fsqrt_2d(rd: Fpr, rn: Fpr) -> u32 {
    form!(
        simd_dp::asimdmisc,
        FSQRT_asimdmisc_R(1, 1, rn.code(), rd.code())
    )
}

/// `fdiv vd.2d, vn.2d, vm.2d`: both lanes.
pub const fn fdiv_2d(rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    form!(
        simd_dp::asimdsame,
        FDIV_asimdsame_only(1, 1, rm.code(), rn.code(), rd.code())
    )
}

/// `dup vd.2d, vn.d[0]`: broadcast a scalar double to both lanes.
pub const fn dup_low_2d(rd: Fpr, rn: Fpr) -> u32 {
    form!(
        simd_dp::asimdins,
        DUP_asimdins_DV_v(1, 8, rn.code(), rd.code())
    )
}

/// `mov vd.d[1], vn.d[0]`: the low lane of `vn` into the high lane of `vd`.
pub const fn ins_high(rd: Fpr, rn: Fpr) -> u32 {
    form!(
        simd_dp::asimdins,
        INS_asimdins_IV_v(24, 0, rn.code(), rd.code())
    )
}

/// `mov dd, vn.d[1]`: the high lane of `vn` (the high lane of `vd` becomes zero).
pub const fn mov_high(rd: Fpr, rn: Fpr) -> u32 {
    form!(
        simd_dp::asisdone,
        DUP_asisdone_only(24, rn.code(), rd.code())
    )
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
#[inline]
pub const fn fp1(op: Fp1, rd: Fpr, rn: Fpr) -> u32 {
    form!(simd_dp::floatdp1, (rn.code(), rd.code()), op => {
        Fp1::Fmov => FMOV_D_floatdp1,
        Fp1::Fabs => FABS_D_floatdp1,
        Fp1::Fneg => FNEG_D_floatdp1,
        Fp1::Fsqrt => FSQRT_D_floatdp1,
        Fp1::Frintn => FRINTN_D_floatdp1,
        Fp1::Frintp => FRINTP_D_floatdp1,
        Fp1::Frintm => FRINTM_D_floatdp1,
        Fp1::Frintz => FRINTZ_D_floatdp1,
        Fp1::Frinta => FRINTA_D_floatdp1,
        Fp1::Frintx => FRINTX_D_floatdp1,
        Fp1::Frinti => FRINTI_D_floatdp1,
    })
}

/// `fcmp dn, dm` (or `fcmp dn, #0.0` when `rm` is `None`); `fcmpe` when `signalling`.
#[inline]
pub const fn fcmp(signalling: bool, rn: Fpr, rm: Option<Fpr>) -> u32 {
    if let Some(rm) = rm {
        form!(simd_dp::floatcmp, (rm.code(), rn.code()), signalling => {
            false => FCMP_D_floatcmp,
            true => FCMPE_D_floatcmp,
        })
    } else {
        form!(simd_dp::floatcmp, (rn.code()), signalling => {
            false => FCMP_DZ_floatcmp,
            true => FCMPE_DZ_floatcmp,
        })
    }
}

/// `fcsel dd, dn, dm, cond`.
pub const fn fcsel(rd: Fpr, rn: Fpr, rm: Fpr, cond: Cond) -> u32 {
    form!(
        simd_dp::floatsel,
        FCSEL_D_floatsel(rm.code(), cond.code(), rn.code(), rd.code())
    )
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
        Some(imm8) => Ok(form!(simd_dp::floatimm, FMOV_D_floatimm(imm8, rd.code()))),
        None => Err(EmitError::Immediate),
    }
}

/// `movi dd, #imm` where every byte of `imm` is 0x00 or 0xff (zeroes the register for 0).
pub const fn movi(rd: Fpr, imm: u64) -> Result<u32, EmitError> {
    let abc = tri!(byte_mask_bits(imm));
    Ok(form!(
        simd_dp::asimdimm,
        MOVI_asimdimm_D_ds(
            abc >> 7,
            (abc >> 6) & 1,
            (abc >> 5) & 1,
            (abc >> 4) & 1,
            (abc >> 3) & 1,
            (abc >> 2) & 1,
            (abc >> 1) & 1,
            abc & 1,
            rd.code(),
        )
    ))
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

/// `op rd, dn` (`w` is the integer width; the zero register is allowed).
#[inline]
pub const fn fp_to_int(op: FpInt, w: Width, rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    Ok(form!(simd_dp::float2int, (rn.code(), rd), w, op => {
        FpInt::Fcvtns => [FCVTNS_32D_float2int, FCVTNS_64D_float2int],
        FpInt::Fcvtnu => [FCVTNU_32D_float2int, FCVTNU_64D_float2int],
        FpInt::Fcvtas => [FCVTAS_32D_float2int, FCVTAS_64D_float2int],
        FpInt::Fcvtau => [FCVTAU_32D_float2int, FCVTAU_64D_float2int],
        FpInt::Fcvtps => [FCVTPS_32D_float2int, FCVTPS_64D_float2int],
        FpInt::Fcvtpu => [FCVTPU_32D_float2int, FCVTPU_64D_float2int],
        FpInt::Fcvtms => [FCVTMS_32D_float2int, FCVTMS_64D_float2int],
        FpInt::Fcvtmu => [FCVTMU_32D_float2int, FCVTMU_64D_float2int],
        FpInt::Fcvtzs => [FCVTZS_32D_float2int, FCVTZS_64D_float2int],
        FpInt::Fcvtzu => [FCVTZU_32D_float2int, FCVTZU_64D_float2int],
    }))
}

/// `scvtf`/`ucvtf dd, rn` for integers, or `dd, rn, #fbits` for fixed-point inputs.
/// The number of fractional bits may not exceed the width of `rn`.
#[inline]
pub const fn int_to_fp(
    signed: bool,
    w: Width,
    rd: Fpr,
    rn: Gpr,
    fbits: u32,
) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_zr());
    if fbits == 0 {
        Ok(form!(simd_dp::float2int, (rn, rd.code()), w, signed => {
            true => [SCVTF_D32_float2int, SCVTF_D64_float2int],
            false => [UCVTF_D32_float2int, UCVTF_D64_float2int],
        }))
    } else if fbits <= w.bits() {
        Ok(
            form!(simd_dp::float2fix, (64 - fbits, rn, rd.code()), w, signed => {
                true => [SCVTF_D32_float2fix, SCVTF_D64_float2fix],
                false => [UCVTF_D32_float2fix, UCVTF_D64_float2fix],
            }),
        )
    } else {
        Err(EmitError::Immediate)
    }
}

/// `fmov dd, xn` (bit copy).
pub const fn fmov_from_gpr(rd: Fpr, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_zr());
    Ok(form!(simd_dp::float2int, FMOV_D64_float2int(rn, rd.code())))
}

/// `fmov xd, dn` (bit copy).
pub const fn fmov_to_gpr(rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    Ok(form!(simd_dp::float2int, FMOV_64D_float2int(rn.code(), rd)))
}

// -------------------------------------------------------------------------------------------
// Scalar single-precision floating point.

/// `op sd, sn, sm`.
#[inline]
pub const fn fp2_s(op: Fp2, rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    form!(simd_dp::floatdp2, (rm.code(), rn.code(), rd.code()), op => {
        Fp2::Fmul => FMUL_S_floatdp2,
        Fp2::Fdiv => FDIV_S_floatdp2,
        Fp2::Fadd => FADD_S_floatdp2,
        Fp2::Fsub => FSUB_S_floatdp2,
        Fp2::Fmax => FMAX_S_floatdp2,
        Fp2::Fmin => FMIN_S_floatdp2,
        Fp2::Fmaxnm => FMAXNM_S_floatdp2,
        Fp2::Fminnm => FMINNM_S_floatdp2,
        Fp2::Fnmul => FNMUL_S_floatdp2,
    })
}

/// `op sd, sn`.
#[inline]
pub const fn fp1_s(op: Fp1, rd: Fpr, rn: Fpr) -> u32 {
    form!(simd_dp::floatdp1, (rn.code(), rd.code()), op => {
        Fp1::Fmov => FMOV_S_floatdp1,
        Fp1::Fabs => FABS_S_floatdp1,
        Fp1::Fneg => FNEG_S_floatdp1,
        Fp1::Fsqrt => FSQRT_S_floatdp1,
        Fp1::Frintn => FRINTN_S_floatdp1,
        Fp1::Frintp => FRINTP_S_floatdp1,
        Fp1::Frintm => FRINTM_S_floatdp1,
        Fp1::Frintz => FRINTZ_S_floatdp1,
        Fp1::Frinta => FRINTA_S_floatdp1,
        Fp1::Frintx => FRINTX_S_floatdp1,
        Fp1::Frinti => FRINTI_S_floatdp1,
    })
}

/// `fcmp sn, sm` (or `fcmp sn, #0.0` when `rm` is `None`); `fcmpe` when `signalling`.
#[inline]
pub const fn fcmp_s(signalling: bool, rn: Fpr, rm: Option<Fpr>) -> u32 {
    if let Some(rm) = rm {
        form!(simd_dp::floatcmp, (rm.code(), rn.code()), signalling => {
            false => FCMP_S_floatcmp,
            true => FCMPE_S_floatcmp,
        })
    } else {
        form!(simd_dp::floatcmp, (rn.code()), signalling => {
            false => FCMP_SZ_floatcmp,
            true => FCMPE_SZ_floatcmp,
        })
    }
}

/// `fcsel sd, sn, sm, cond`.
pub const fn fcsel_s(rd: Fpr, rn: Fpr, rm: Fpr, cond: Cond) -> u32 {
    form!(
        simd_dp::floatsel,
        FCSEL_S_floatsel(rm.code(), cond.code(), rn.code(), rd.code())
    )
}

/// `fcvt dd, sn`: widen single to double.
pub const fn fcvt_d_from_s(rd: Fpr, rn: Fpr) -> u32 {
    form!(simd_dp::floatdp1, FCVT_DS_floatdp1(rn.code(), rd.code()))
}

/// `fcvt sd, dn`: narrow double to single (current rounding mode).
pub const fn fcvt_s_from_d(rd: Fpr, rn: Fpr) -> u32 {
    form!(simd_dp::floatdp1, FCVT_SD_floatdp1(rn.code(), rd.code()))
}

/// `op rd, sn` (`w` is the integer width; the zero register is allowed).
#[inline]
pub const fn fp_s_to_int(op: FpInt, w: Width, rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    Ok(form!(simd_dp::float2int, (rn.code(), rd), w, op => {
        FpInt::Fcvtns => [FCVTNS_32S_float2int, FCVTNS_64S_float2int],
        FpInt::Fcvtnu => [FCVTNU_32S_float2int, FCVTNU_64S_float2int],
        FpInt::Fcvtas => [FCVTAS_32S_float2int, FCVTAS_64S_float2int],
        FpInt::Fcvtau => [FCVTAU_32S_float2int, FCVTAU_64S_float2int],
        FpInt::Fcvtps => [FCVTPS_32S_float2int, FCVTPS_64S_float2int],
        FpInt::Fcvtpu => [FCVTPU_32S_float2int, FCVTPU_64S_float2int],
        FpInt::Fcvtms => [FCVTMS_32S_float2int, FCVTMS_64S_float2int],
        FpInt::Fcvtmu => [FCVTMU_32S_float2int, FCVTMU_64S_float2int],
        FpInt::Fcvtzs => [FCVTZS_32S_float2int, FCVTZS_64S_float2int],
        FpInt::Fcvtzu => [FCVTZU_32S_float2int, FCVTZU_64S_float2int],
    }))
}

/// `scvtf`/`ucvtf sd, rn` (the zero register is allowed).
#[inline]
pub const fn int_to_fp_s(signed: bool, w: Width, rd: Fpr, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_zr());
    Ok(form!(simd_dp::float2int, (rn, rd.code()), w, signed => {
        true => [SCVTF_S32_float2int, SCVTF_S64_float2int],
        false => [UCVTF_S32_float2int, UCVTF_S64_float2int],
    }))
}

/// `fmov sd, wn` (bit copy).
pub const fn fmov_s_from_gpr(rd: Fpr, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_zr());
    Ok(form!(simd_dp::float2int, FMOV_S32_float2int(rn, rd.code())))
}

/// `fmov wd, sn` (bit copy).
pub const fn fmov_s_to_gpr(rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    Ok(form!(simd_dp::float2int, FMOV_32S_float2int(rn.code(), rd)))
}

/// A single-precision load or store (`ldr`/`str st`).
#[inline(always)]
pub const fn ldst_fp_s(op: FpMem, rt: Fpr, addr: Addr) -> Result<u32, EmitError> {
    mem_word(Mem::S(op), rt.code(), addr)
}

/// `ldr st, label` with a byte displacement from the instruction (±1 MiB, multiple of 4).
pub const fn ldr_literal_fp_s(rt: Fpr, offset: i64) -> Result<u32, EmitError> {
    let imm = tri!(imm19(offset));
    Ok(form!(ldst::loadlit, LDR_S_loadlit(imm, rt.code())))
}

// -------------------------------------------------------------------------------------------
// `NEON` helpers.

/// `cnt vd.8b, vn.8b`: per-byte population count.
pub const fn cnt_8b(rd: Fpr, rn: Fpr) -> u32 {
    form!(
        simd_dp::asimdmisc,
        CNT_asimdmisc_R(0, 0, rn.code(), rd.code())
    )
}

/// `addv bd, vn.8b`: sum of the low eight bytes (the rest of `vd` becomes zero).
pub const fn addv_8b(rd: Fpr, rn: Fpr) -> u32 {
    form!(
        simd_dp::asimdall,
        ADDV_asimdall_only(0, 0, rn.code(), rd.code())
    )
}

/// `umov wd, vn.b[0]`: the low byte of `vn`, zero-extended.
pub const fn umov_b0(rd: Gpr, rn: Fpr) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    Ok(form!(
        simd_dp::asimdins,
        UMOV_asimdins_W_w(1, rn.code(), rd)
    ))
}

/// `bsl vd.8b, vn.8b, vm.8b`: bits of `vn` where `vd` is set, else bits of `vm`.
pub const fn bsl_8b(rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    form!(
        simd_dp::asimdsame,
        BSL_asimdsame_only(0, rm.code(), rn.code(), rd.code())
    )
}

// -------------------------------------------------------------------------------------------
// 128-bit Advanced SIMD (`q` registers).

/// The element size of an Advanced SIMD lane operand.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum VecElem {
    /// 8-bit lanes (`.b`, `.16b`).
    B,
    /// 16-bit lanes (`.h`, `.8h`).
    H,
    /// 32-bit lanes (`.s`, `.4s`).
    S,
    /// 64-bit lanes (`.d`, `.2d`).
    D,
}

impl VecElem {
    /// `log2` of the lane size in bytes (the A64 `size` field).
    #[inline]
    pub const fn log2(self) -> u32 {
        match self {
            Self::B => 0,
            Self::H => 1,
            Self::S => 2,
            Self::D => 3,
        }
    }

    /// The number of lanes of this size in a 128-bit register.
    #[inline]
    pub const fn lanes(self) -> u32 {
        16 >> self.log2()
    }
}

/// The `imm5` field naming lane `index` of `elem`: the lowest set bit selects the size and the
/// higher bits hold the index.
const fn lane_imm5(elem: VecElem, index: u32) -> Result<u32, EmitError> {
    if index >= elem.lanes() {
        return Err(EmitError::Immediate);
    }
    Ok(((index << 1) | 1) << elem.log2())
}

/// A 128-bit `ldr qt` / `str qt` (unscaled, scaled, writeback and register-offset forms).
#[inline(always)]
pub const fn ldst_q(op: FpMem, rt: Fpr, addr: Addr) -> Result<u32, EmitError> {
    mem_word(Mem::Q(op), rt.code(), addr)
}

/// `ldr qt, label` with a byte displacement from the instruction (±1 MiB, multiple of 4).
pub const fn ldr_literal_q(rt: Fpr, offset: i64) -> Result<u32, EmitError> {
    let imm = tri!(imm19(offset));
    Ok(form!(ldst::loadlit, LDR_Q_loadlit(imm, rt.code())))
}

/// `mov vd.16b, vn.16b` (`orr vd.16b, vn.16b, vn.16b`): a full 128-bit register copy.
pub const fn mov_16b(rd: Fpr, rn: Fpr) -> u32 {
    form!(
        simd_dp::asimdsame,
        ORR_asimdsame_only(1, rn.code(), rn.code(), rd.code())
    )
}

/// The `abcdefgh` bits of a `movi` byte mask: bit `i` set when byte `i` of `imm` is 0xff (the
/// byte-mask immediates mask each byte, so only all-zero and all-ones bytes are encodable).
const fn byte_mask_bits(imm: u64) -> Result<u32, EmitError> {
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
    Ok(abc)
}

/// `movi vd.2d, #imm`: both 64-bit lanes set to `imm`, whose bytes are each 0x00 or 0xff.
pub const fn movi_2d(rd: Fpr, imm: u64) -> Result<u32, EmitError> {
    let abc = tri!(byte_mask_bits(imm));
    Ok(form!(
        simd_dp::asimdimm,
        MOVI_asimdimm_D2_d(
            abc >> 7,
            (abc >> 6) & 1,
            (abc >> 5) & 1,
            (abc >> 4) & 1,
            (abc >> 3) & 1,
            (abc >> 2) & 1,
            (abc >> 1) & 1,
            abc & 1,
            rd.code(),
        )
    ))
}

/// `movi vd.16b, #imm8`: every byte set to `imm8`.
pub const fn movi_16b(rd: Fpr, imm8: u8) -> u32 {
    let v = imm8 as u32;
    form!(
        simd_dp::asimdimm,
        MOVI_asimdimm_N_b(
            1,
            v >> 7,
            (v >> 6) & 1,
            (v >> 5) & 1,
            (v >> 4) & 1,
            (v >> 3) & 1,
            (v >> 2) & 1,
            (v >> 1) & 1,
            v & 1,
            rd.code(),
        )
    )
}

/// `dup vd.<T>, rn`: every lane of `elem` set to the low bits of `wn` (`xn` for `D`).
pub const fn dup_gpr(elem: VecElem, rd: Fpr, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_zr());
    let imm5 = tri!(lane_imm5(elem, 0));
    Ok(form!(simd_dp::asimdins, DUP_asimdins_DR_r(1, imm5, rn, rd.code())))
}

/// `dup vd.<T>, vn.<T>[index]`: every lane set to lane `index` of `vn`.
pub const fn dup_lane(elem: VecElem, rd: Fpr, rn: Fpr, index: u32) -> Result<u32, EmitError> {
    let imm5 = tri!(lane_imm5(elem, index));
    Ok(form!(simd_dp::asimdins, DUP_asimdins_DV_v(1, imm5, rn.code(), rd.code())))
}

/// `mov <V>d, vn.<T>[index]`: lane `index` to the scalar register (the rest of `vd` becomes
/// zero).
pub const fn mov_lane_scalar(elem: VecElem, rd: Fpr, rn: Fpr, index: u32) -> Result<u32, EmitError> {
    let imm5 = tri!(lane_imm5(elem, index));
    Ok(form!(simd_dp::asisdone, DUP_asisdone_only(imm5, rn.code(), rd.code())))
}

/// `umov wd, vn.<T>[index]` (`xd` for `D`): lane `index`, zero-extended.
pub const fn umov(elem: VecElem, rd: Gpr, rn: Fpr, index: u32) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    let imm5 = tri!(lane_imm5(elem, index));
    Ok(match elem {
        VecElem::D => form!(simd_dp::asimdins, UMOV_asimdins_X_x(index, rn.code(), rd)),
        _ => form!(simd_dp::asimdins, UMOV_asimdins_W_w(imm5, rn.code(), rd)),
    })
}

/// `smov rd, vn.<T>[index]`: lane `index`, sign-extended to `w` (`B`/`H` lanes, or `S` lanes
/// to `x`).
pub const fn smov(elem: VecElem, w: Width, rd: Gpr, rn: Fpr, index: u32) -> Result<u32, EmitError> {
    let rd = tri!(rd.code_zr());
    let imm5 = tri!(lane_imm5(elem, index));
    Ok(match (elem, w) {
        (VecElem::B | VecElem::H, Width::W) => form!(simd_dp::asimdins, SMOV_asimdins_W_w(imm5, rn.code(), rd)),
        (VecElem::B | VecElem::H | VecElem::S, Width::X) => {
            form!(simd_dp::asimdins, SMOV_asimdins_X_x(imm5, rn.code(), rd))
        }
        _ => return Err(EmitError::Register),
    })
}

/// `mov vd.<T>[index], rn` (`ins`): lane `index` set to the low bits of `wn` (`xn` for `D`).
pub const fn ins_gpr(elem: VecElem, rd: Fpr, index: u32, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_zr());
    let imm5 = tri!(lane_imm5(elem, index));
    Ok(form!(simd_dp::asimdins, INS_asimdins_IR_r(imm5, rn, rd.code())))
}

/// `mov vd.<T>[dst], vn.<T>[src]` (`ins`): one lane copied, the others kept.
pub const fn ins_lane(elem: VecElem, rd: Fpr, dst: u32, rn: Fpr, src: u32) -> Result<u32, EmitError> {
    let imm5 = tri!(lane_imm5(elem, dst));
    if src >= elem.lanes() {
        return Err(EmitError::Immediate);
    }
    let imm4 = src << elem.log2();
    Ok(form!(simd_dp::asimdins, INS_asimdins_IV_v(imm5, imm4, rn.code(), rd.code())))
}

/// `ld1r {vt.<T>}, [xn]`: one element loaded and replicated to every lane.
pub const fn ld1r(elem: VecElem, rt: Fpr, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_sp());
    Ok(form!(ldst::asisdlso, LD1R_asisdlso_R1(1, elem.log2(), rn, rt.code())))
}

/// `ld1 {vt.<T>}[index], [xn]` (`store == false`) or `st1` (`store == true`): one lane
/// to or from memory, the other lanes kept.
pub const fn ldst1_lane(store: bool, elem: VecElem, rt: Fpr, index: u32, rn: Gpr) -> Result<u32, EmitError> {
    let rn = tri!(rn.code_sp());
    if index >= elem.lanes() {
        return Err(EmitError::Immediate);
    }
    let (i, rt) = (index, rt.code());
    Ok(match (elem, store) {
        (VecElem::B, false) => form!(ldst::asisdlso, LD1_asisdlso_B1_1b(i >> 3, (i >> 2) & 1, i & 3, rn, rt)),
        (VecElem::B, true) => form!(ldst::asisdlso, ST1_asisdlso_B1_1b(i >> 3, (i >> 2) & 1, i & 3, rn, rt)),
        (VecElem::H, false) => form!(ldst::asisdlso, LD1_asisdlso_H1_1h(i >> 2, (i >> 1) & 1, i & 1, rn, rt)),
        (VecElem::H, true) => form!(ldst::asisdlso, ST1_asisdlso_H1_1h(i >> 2, (i >> 1) & 1, i & 1, rn, rt)),
        (VecElem::S, false) => form!(ldst::asisdlso, LD1_asisdlso_S1_1s(i >> 1, i & 1, rn, rt)),
        (VecElem::S, true) => form!(ldst::asisdlso, ST1_asisdlso_S1_1s(i >> 1, i & 1, rn, rt)),
        (VecElem::D, false) => form!(ldst::asisdlso, LD1_asisdlso_D1_1d(i, rn, rt)),
        (VecElem::D, true) => form!(ldst::asisdlso, ST1_asisdlso_D1_1d(i, rn, rt)),
    })
}

/// `sxtl`/`uxtl` (`sshll`/`ushll #0`) of the low (`high == false`) or high (`…2`) half: `vn`'s
/// lanes widened lane by lane from `from` (`B`, `H` or `S`) to twice their size.
pub const fn xtl(signed: bool, high: bool, from: VecElem, rd: Fpr, rn: Fpr) -> Result<u32, EmitError> {
    if matches!(from, VecElem::D) {
        return Err(EmitError::Immediate);
    }
    let (q, immh) = (high as u32, 1 << from.log2());
    Ok(if signed {
        form!(simd_dp::asimdshf, SSHLL_asimdshf_L(q, immh, 0, rn.code(), rd.code()))
    } else {
        form!(simd_dp::asimdshf, USHLL_asimdshf_L(q, immh, 0, rn.code(), rd.code()))
    })
}

// -------------------------------------------------------------------------------------------
// Advanced SIMD vector operations shared by the whole `0xFD` instruction set.

/// A three-register Advanced SIMD operation, `vd.<T> = vn.<T> op vm.<T>`, whose encoding is
/// `(Q, size, Rm, Rn, Rd)`. Bitwise operations use `16b` (`VecElem::B`); the float operations
/// use `4s`/`2d`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum VecBin {
    /// `add`.
    Add,
    /// `sub`.
    Sub,
    /// `mul`.
    Mul,
    /// `mla` (`vd += vn * vm`).
    Mla,
    /// `and`.
    And,
    /// `bic` (`vn & !vm`).
    Bic,
    /// `orr`.
    Orr,
    /// `eor`.
    Eor,
    /// `bsl` (`(vd & vn) | (!vd & vm)`).
    Bsl,
    /// `cmgt` (signed `vn > vm`).
    Cmgt,
    /// `cmge` (signed `vn >= vm`).
    Cmge,
    /// `cmeq`.
    Cmeq,
    /// `cmhi` (unsigned `vn > vm`).
    Cmhi,
    /// `cmhs` (unsigned `vn >= vm`).
    Cmhs,
    /// `sqadd` (saturating signed add).
    Sqadd,
    /// `uqadd`.
    Uqadd,
    /// `sqsub` (saturating signed subtract).
    Sqsub,
    /// `uqsub`.
    Uqsub,
    /// `smax`.
    Smax,
    /// `smin`.
    Smin,
    /// `umax`.
    Umax,
    /// `umin`.
    Umin,
    /// `urhadd` (unsigned rounded halving add).
    Urhadd,
    /// `sqrdmulh` (saturating rounding doubling multiply high).
    Sqrdmulh,
    /// `sshl` (shift left by a signed per-lane count).
    Sshl,
    /// `ushl`.
    Ushl,
    /// `addp` (pairwise add).
    Addp,
    /// `uzp1`.
    Uzp1,
    /// `uzp2`.
    Uzp2,
    /// `fadd`.
    Fadd,
    /// `fsub`.
    Fsub,
    /// `fmul`.
    Fmul,
    /// `fdiv`.
    Fdiv,
    /// `fmax` (maximum, `NaN` if either is `NaN`, `-0 < +0`).
    Fmax,
    /// `fmin`.
    Fmin,
    /// `fcmgt`.
    Fcmgt,
    /// `fcmge`.
    Fcmge,
    /// `fcmeq`.
    Fcmeq,
}

/// `op vd.<T>, vn.<T>, vm.<T>` for a three-register Advanced SIMD operation.
pub const fn vec_bin(op: VecBin, elem: VecElem, q: bool, rd: Fpr, rn: Fpr, rm: Fpr) -> u32 {
    let (q, size, rm, rn, rd) = (q as u32, elem.log2(), rm.code(), rn.code(), rd.code());
    let sz = matches!(elem, VecElem::D) as u32;
    match op {
        VecBin::Add => form!(simd_dp::asimdsame, ADD_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Sub => form!(simd_dp::asimdsame, SUB_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Mul => form!(simd_dp::asimdsame, MUL_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Mla => form!(simd_dp::asimdsame, MLA_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::And => form!(simd_dp::asimdsame, AND_asimdsame_only(q, rm, rn, rd)),
        VecBin::Bic => form!(simd_dp::asimdsame, BIC_asimdsame_only(q, rm, rn, rd)),
        VecBin::Orr => form!(simd_dp::asimdsame, ORR_asimdsame_only(q, rm, rn, rd)),
        VecBin::Eor => form!(simd_dp::asimdsame, EOR_asimdsame_only(q, rm, rn, rd)),
        VecBin::Bsl => form!(simd_dp::asimdsame, BSL_asimdsame_only(q, rm, rn, rd)),
        VecBin::Cmgt => form!(simd_dp::asimdsame, CMGT_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Cmge => form!(simd_dp::asimdsame, CMGE_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Cmeq => form!(simd_dp::asimdsame, CMEQ_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Cmhi => form!(simd_dp::asimdsame, CMHI_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Cmhs => form!(simd_dp::asimdsame, CMHS_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Sqadd => form!(simd_dp::asimdsame, SQADD_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Uqadd => form!(simd_dp::asimdsame, UQADD_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Sqsub => form!(simd_dp::asimdsame, SQSUB_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Uqsub => form!(simd_dp::asimdsame, UQSUB_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Smax => form!(simd_dp::asimdsame, SMAX_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Smin => form!(simd_dp::asimdsame, SMIN_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Umax => form!(simd_dp::asimdsame, UMAX_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Umin => form!(simd_dp::asimdsame, UMIN_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Urhadd => form!(simd_dp::asimdsame, URHADD_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Sqrdmulh => form!(simd_dp::asimdsame, SQRDMULH_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Sshl => form!(simd_dp::asimdsame, SSHL_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Ushl => form!(simd_dp::asimdsame, USHL_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Addp => form!(simd_dp::asimdsame, ADDP_asimdsame_only(q, size, rm, rn, rd)),
        VecBin::Uzp1 => form!(simd_dp::asimdperm, UZP1_asimdperm_only(q, size, rm, rn, rd)),
        VecBin::Uzp2 => form!(simd_dp::asimdperm, UZP2_asimdperm_only(q, size, rm, rn, rd)),
        VecBin::Fadd => form!(simd_dp::asimdsame, FADD_asimdsame_only(q, sz, rm, rn, rd)),
        VecBin::Fsub => form!(simd_dp::asimdsame, FSUB_asimdsame_only(q, sz, rm, rn, rd)),
        VecBin::Fmul => form!(simd_dp::asimdsame, FMUL_asimdsame_only(q, sz, rm, rn, rd)),
        VecBin::Fdiv => form!(simd_dp::asimdsame, FDIV_asimdsame_only(q, sz, rm, rn, rd)),
        VecBin::Fmax => form!(simd_dp::asimdsame, FMAX_asimdsame_only(q, sz, rm, rn, rd)),
        VecBin::Fmin => form!(simd_dp::asimdsame, FMIN_asimdsame_only(q, sz, rm, rn, rd)),
        VecBin::Fcmgt => form!(simd_dp::asimdsame, FCMGT_asimdsame_only(q, sz, rm, rn, rd)),
        VecBin::Fcmge => form!(simd_dp::asimdsame, FCMGE_asimdsame_only(q, sz, rm, rn, rd)),
        VecBin::Fcmeq => form!(simd_dp::asimdsame, FCMEQ_asimdsame_only(q, sz, rm, rn, rd)),
    }
}

impl VecBin {
    /// Every variant, in the order the decoder probes them.
    pub const ALL: [Self; 38] = [
        Self::Add, Self::Sub, Self::Mul, Self::Mla, Self::And, Self::Bic, Self::Orr, Self::Eor,
        Self::Bsl, Self::Cmgt, Self::Cmge, Self::Cmeq, Self::Cmhi, Self::Cmhs, Self::Sqadd,
        Self::Uqadd, Self::Sqsub, Self::Uqsub, Self::Smax, Self::Smin, Self::Umax, Self::Umin,
        Self::Urhadd, Self::Sqrdmulh, Self::Sshl, Self::Ushl, Self::Addp, Self::Uzp1, Self::Uzp2,
        Self::Fadd, Self::Fsub, Self::Fmul, Self::Fdiv, Self::Fmax, Self::Fmin, Self::Fcmgt,
        Self::Fcmge, Self::Fcmeq,
    ];

    /// The A64 mnemonic.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Add => "add", Self::Sub => "sub", Self::Mul => "mul", Self::Mla => "mla",
            Self::And => "and", Self::Bic => "bic", Self::Orr => "orr", Self::Eor => "eor",
            Self::Bsl => "bsl", Self::Cmgt => "cmgt", Self::Cmge => "cmge", Self::Cmeq => "cmeq",
            Self::Cmhi => "cmhi", Self::Cmhs => "cmhs", Self::Sqadd => "sqadd",
            Self::Uqadd => "uqadd", Self::Sqsub => "sqsub", Self::Uqsub => "uqsub",
            Self::Smax => "smax", Self::Smin => "smin", Self::Umax => "umax", Self::Umin => "umin",
            Self::Urhadd => "urhadd", Self::Sqrdmulh => "sqrdmulh", Self::Sshl => "sshl",
            Self::Ushl => "ushl", Self::Addp => "addp", Self::Uzp1 => "uzp1", Self::Uzp2 => "uzp2",
            Self::Fadd => "fadd", Self::Fsub => "fsub", Self::Fmul => "fmul", Self::Fdiv => "fdiv",
            Self::Fmax => "fmax", Self::Fmin => "fmin", Self::Fcmgt => "fcmgt",
            Self::Fcmge => "fcmge", Self::Fcmeq => "fcmeq",
        }
    }

    /// Whether bits 23-22 hold the lane size. The bitwise operations pack their opcode there
    /// instead, and always operate on `16b`/`8b`.
    pub const fn has_size(self) -> bool {
        !matches!(self, Self::And | Self::Bic | Self::Orr | Self::Eor | Self::Bsl)
    }

    /// Whether the float `sz` field (one bit) selects the lane size, rather than the integer
    /// `size` field (two bits).
    pub const fn float_sz(self) -> bool {
        matches!(self, Self::Fadd | Self::Fsub | Self::Fmul | Self::Fdiv | Self::Fmax | Self::Fmin
            | Self::Fcmgt | Self::Fcmge | Self::Fcmeq)
    }
}

/// A two-register Advanced SIMD operation, `vd.<T> = op vn.<T>` (`(Q, size, Rn, Rd)`, or
/// `(Q, Rn, Rd)` for a bitwise `not`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum VecUn {
    /// `abs`.
    Abs,
    /// `neg`.
    Neg,
    /// `not` (`mvn`).
    Not,
    /// `cnt` (per-byte population count).
    Cnt,
    /// `saddlp` (signed pairwise add long).
    Saddlp,
    /// `uaddlp`.
    Uaddlp,
    /// `cmeq vd.<T>, vn.<T>, #0`.
    CmeqZero,
    /// `fabs`.
    Fabs,
    /// `fneg`.
    Fneg,
    /// `fsqrt`.
    Fsqrt,
    /// `frintn` (ties to even).
    Frintn,
    /// `frintp`.
    Frintp,
    /// `frintm`.
    Frintm,
    /// `frintz`.
    Frintz,
    /// `fcvtzs` (saturating toward zero).
    Fcvtzs,
    /// `fcvtzu`.
    Fcvtzu,
    /// `scvtf`.
    Scvtf,
    /// `ucvtf`.
    Ucvtf,
    /// `addv` (sum of the lanes).
    Addv,
    /// `umaxv` (maximum lane).
    Umaxv,
    /// `uminv` (minimum lane).
    Uminv,
}

impl VecUn {
    /// Every variant, in the order the decoder probes them.
    pub const ALL: [Self; 21] = [
        Self::Abs, Self::Neg, Self::Not, Self::Cnt, Self::Saddlp, Self::Uaddlp, Self::CmeqZero,
        Self::Fabs, Self::Fneg, Self::Fsqrt, Self::Frintn, Self::Frintp, Self::Frintm,
        Self::Frintz, Self::Fcvtzs, Self::Fcvtzu, Self::Scvtf, Self::Ucvtf, Self::Addv, Self::Umaxv,
        Self::Uminv,
    ];

    /// The A64 mnemonic (`CmeqZero` is the `cmeq … #0` form).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Abs => "abs", Self::Neg => "neg", Self::Not => "not", Self::Cnt => "cnt",
            Self::Saddlp => "saddlp", Self::Uaddlp => "uaddlp", Self::CmeqZero => "cmeq",
            Self::Fabs => "fabs", Self::Fneg => "fneg", Self::Fsqrt => "fsqrt",
            Self::Frintn => "frintn", Self::Frintp => "frintp", Self::Frintm => "frintm",
            Self::Frintz => "frintz", Self::Fcvtzs => "fcvtzs", Self::Fcvtzu => "fcvtzu",
            Self::Scvtf => "scvtf", Self::Ucvtf => "ucvtf", Self::Addv => "addv",
            Self::Umaxv => "umaxv", Self::Uminv => "uminv",
        }
    }

    /// Whether bits 23-22 hold the lane size (`not` packs fixed opcode bits there).
    pub const fn has_size(self) -> bool {
        !matches!(self, Self::Not)
    }

    /// Whether the float `sz` field (one bit) selects the lane size.
    pub const fn float_sz(self) -> bool {
        matches!(self, Self::Fabs | Self::Fneg | Self::Fsqrt | Self::Frintn | Self::Frintp
            | Self::Frintm | Self::Frintz | Self::Fcvtzs | Self::Fcvtzu | Self::Scvtf | Self::Ucvtf)
    }
}

/// `op vd.<T>, vn.<T>` for a two-register Advanced SIMD operation. `elem` selects the lane
/// size (`CmeqZero`, `Saddlp`/`Uaddlp`, `Sqxtn`/`Uqxtn` use the source lanes); `q` selects the
/// 128-bit register.
pub const fn vec_un(op: VecUn, elem: VecElem, q: bool, rd: Fpr, rn: Fpr) -> u32 {
    let (q, size, rn, rd) = (q as u32, elem.log2(), rn.code(), rd.code());
    let sz = matches!(elem, VecElem::D) as u32;
    match op {
        VecUn::Abs => form!(simd_dp::asimdmisc, ABS_asimdmisc_R(q, size, rn, rd)),
        VecUn::Neg => form!(simd_dp::asimdmisc, NEG_asimdmisc_R(q, size, rn, rd)),
        VecUn::Not => form!(simd_dp::asimdmisc, NOT_asimdmisc_R(q, rn, rd)),
        VecUn::Cnt => form!(simd_dp::asimdmisc, CNT_asimdmisc_R(q, size, rn, rd)),
        VecUn::Saddlp => form!(simd_dp::asimdmisc, SADDLP_asimdmisc_P(q, size, rn, rd)),
        VecUn::Uaddlp => form!(simd_dp::asimdmisc, UADDLP_asimdmisc_P(q, size, rn, rd)),
        VecUn::CmeqZero => form!(simd_dp::asimdmisc, CMEQ_asimdmisc_Z(q, size, rn, rd)),
        VecUn::Fabs => form!(simd_dp::asimdmisc, FABS_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Fneg => form!(simd_dp::asimdmisc, FNEG_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Fsqrt => form!(simd_dp::asimdmisc, FSQRT_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Frintn => form!(simd_dp::asimdmisc, FRINTN_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Frintp => form!(simd_dp::asimdmisc, FRINTP_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Frintm => form!(simd_dp::asimdmisc, FRINTM_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Frintz => form!(simd_dp::asimdmisc, FRINTZ_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Fcvtzs => form!(simd_dp::asimdmisc, FCVTZS_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Fcvtzu => form!(simd_dp::asimdmisc, FCVTZU_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Scvtf => form!(simd_dp::asimdmisc, SCVTF_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Ucvtf => form!(simd_dp::asimdmisc, UCVTF_asimdmisc_R(q, sz, rn, rd)),
        VecUn::Addv => form!(simd_dp::asimdall, ADDV_asimdall_only(q, size, rn, rd)),
        VecUn::Umaxv => form!(simd_dp::asimdall, UMAXV_asimdall_only(q, size, rn, rd)),
        VecUn::Uminv => form!(simd_dp::asimdall, UMINV_asimdall_only(q, size, rn, rd)),
    }
}

/// How a saturating narrow treats its source and destination sign.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum VecNarrow {
    /// `sqxtn`: signed lanes saturated into a narrower signed type.
    Signed,
    /// `sqxtun`: signed lanes saturated into a narrower unsigned type.
    SignedToUnsigned,
    /// `uqxtn`: unsigned lanes saturated into a narrower unsigned type.
    Unsigned,
}

/// `sqxtn`/`sqxtun`/`uqxtn` (low, `high == false`) or the `…2` high-half forms: a saturating
/// narrow from `from`'s lanes (`H`, `S` or `D`) into half their size. The `size` field counts
/// the source width above 16 bits.
pub const fn vec_narrow(kind: VecNarrow, high: bool, from: VecElem, rd: Fpr, rn: Fpr) -> Result<u32, EmitError> {
    let size = match from {
        VecElem::H => 0,
        VecElem::S => 1,
        VecElem::D => 2,
        VecElem::B => return Err(EmitError::Immediate),
    };
    let (q, rn, rd) = (high as u32, rn.code(), rd.code());
    Ok(match kind {
        VecNarrow::Signed => form!(simd_dp::asimdmisc, SQXTN_asimdmisc_N(q, size, rn, rd)),
        VecNarrow::SignedToUnsigned => form!(simd_dp::asimdmisc, SQXTUN_asimdmisc_N(q, size, rn, rd)),
        VecNarrow::Unsigned => form!(simd_dp::asimdmisc, UQXTN_asimdmisc_N(q, size, rn, rd)),
    })
}

/// `smull`/`umull` (low, `high == false`) or `smull2`/`umull2`: widening multiply of `from`'s
/// lanes (`B`, `H` or `S`) into twice their size.
pub const fn vec_wide(signed: bool, high: bool, from: VecElem, rd: Fpr, rn: Fpr, rm: Fpr) -> Result<u32, EmitError> {
    if matches!(from, VecElem::D) {
        return Err(EmitError::Immediate);
    }
    let (q, size) = (high as u32, from.log2());
    Ok(if signed {
        form!(simd_dp::asimddiff, SMULL_asimddiff_L(q, size, rm.code(), rn.code(), rd.code()))
    } else {
        form!(simd_dp::asimddiff, UMULL_asimddiff_L(q, size, rm.code(), rn.code(), rd.code()))
    })
}

/// `f32x4.demote_f64x2_zero` (`fcvtn`) or `f64x2.promote_low_f32x4` (`fcvtl`), each moving the
/// low half and zeroing the rest.
pub const fn fcvt_half(narrow: bool, rd: Fpr, rn: Fpr) -> u32 {
    if narrow {
        form!(simd_dp::asimdmisc, FCVTN_asimdmisc_N(0, 1, rn.code(), rd.code()))
    } else {
        form!(simd_dp::asimdmisc, FCVTL_asimdmisc_L(0, 1, rn.code(), rd.code()))
    }
}

/// An immediate shift-by-vector operation: `vd.<T> = vn.<T> op #amount`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum VecShiftImm {
    /// `shl` (left).
    Shl,
    /// `sshr` (arithmetic right).
    Sshr,
    /// `ushr` (logical right).
    Ushr,
}

/// `op vd.<T>, vn.<T>, #amount`. A left shift takes `0..<lane bits>`; the right shifts take
/// `1..=<lane bits>` (their `immh:immb` field counts down from twice the lane width).
pub const fn vec_shift_imm(op: VecShiftImm, elem: VecElem, q: bool, rd: Fpr, rn: Fpr, amount: u32) -> Result<u32, EmitError> {
    let bits = 8 << elem.log2();
    let value = match op {
        VecShiftImm::Shl => bits + amount,
        VecShiftImm::Sshr | VecShiftImm::Ushr => 2 * bits - amount,
    };
    // A left shift takes `0..bits`; the right shifts also accept a full-width shift.
    let limit = if matches!(op, VecShiftImm::Shl) { bits - 1 } else { bits };
    if amount > limit {
        return Err(EmitError::Immediate);
    }
    let (q, immh, immb) = (q as u32, value >> 3, value & 7);
    let (rn, rd) = (rn.code(), rd.code());
    Ok(match op {
        VecShiftImm::Shl => form!(simd_dp::asimdshf, SHL_asimdshf_R(q, immh, immb, rn, rd)),
        VecShiftImm::Sshr => form!(simd_dp::asimdshf, SSHR_asimdshf_R(q, immh, immb, rn, rd)),
        VecShiftImm::Ushr => form!(simd_dp::asimdshf, USHR_asimdshf_R(q, immh, immb, rn, rd)),
    })
}

/// `tbl vd.16b, {vn.16b, …}, vm.16b` with a table of `count` (1 or 2) consecutive registers
/// starting at `rn`. Bytes whose index is outside the table become zero.
pub const fn tbl(count: u32, rd: Fpr, rn: Fpr, rm: Fpr) -> Result<u32, EmitError> {
    let (rn, rd, rm) = (rn.code(), rd.code(), rm.code());
    match count {
        1 => Ok(form!(simd_dp::asimdtbl, TBL_asimdtbl_L1_1(1, rm, rn, rd))),
        2 => Ok(form!(simd_dp::asimdtbl, TBL_asimdtbl_L2_2(1, rm, rn, rd))),
        _ => Err(EmitError::Immediate),
    }
}

// -------------------------------------------------------------------------------------------
// Branch inspection and patching.

/// Extract a signed field of an instruction word, sign-extending before any scaling.
const fn signed_bits(word: u32, lo: u32, len: u32) -> i64 {
    ((word << (32 - lo - len)).cast_signed() >> (32 - len)) as i64
}

#[derive(Clone, Copy)]
enum DirectBranch {
    Unconditional,
    Conditional,
    Compare,
    Test,
}

impl DirectBranch {
    const fn decode(word: u32) -> Option<Self> {
        if word & 0x7c00_0000 == 0x1400_0000 {
            Some(Self::Unconditional)
        } else if word & 0xff00_0010 == 0x5400_0000 {
            Some(Self::Conditional)
        } else if word & 0x7e00_0000 == 0x3400_0000 {
            Some(Self::Compare)
        } else if word & 0x7e00_0000 == 0x3600_0000 {
            Some(Self::Test)
        } else {
            None
        }
    }

    const fn field(self) -> (u32, u32) {
        match self {
            Self::Unconditional => (0, 26),
            Self::Conditional | Self::Compare => (5, 19),
            Self::Test => (5, 14),
        }
    }

    const fn offset(self, word: u32) -> i64 {
        let (shift, bits) = self.field();
        signed_bits(word, shift, bits) * 4
    }
}

/// The byte displacement of the branch `word`, or `None` if it is not a patchable branch.
pub const fn branch_offset(word: u32) -> Option<i64> {
    match DirectBranch::decode(word) {
        Some(branch) => Some(branch.offset(word)),
        None => None,
    }
}

/// `word` with its branch displacement replaced by `offset` bytes.
pub const fn with_branch_offset(word: u32, offset: i64) -> Result<u32, PatchError> {
    let Some(branch) = DirectBranch::decode(word) else {
        return Err(PatchError::NotBranch);
    };
    let (shift, bits) = branch.field();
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
    #[inline]
    pub const fn put(&mut self, word: u32) {
        if self.full || self.pos < 4 {
            self.full = true;
            return;
        }
        self.pos -= 4;
        // The cursor starts on a word boundary and moves in words. Index a whole word
        // for a single bounds check and store, including when the byte slice is unaligned.
        self.buf.as_chunks_mut::<4>().0[self.pos / 4] = word.to_le_bytes();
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

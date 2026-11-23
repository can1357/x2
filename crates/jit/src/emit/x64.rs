//! x86-64 instruction encoder writing machine code backwards into a byte buffer.
//!
//! The trace assembler walks the IR from the last instruction to the first (`LuaJIT`'s
//! `lj_asm.c` model), so [`Emitter`] fills its buffer *backwards*: every instruction is placed
//! immediately below the previously emitted one, and the cursor ([`Emitter::pos`]) moves toward
//! index 0. The finished code is `buf[pos..]`. Because an instruction always ends at the current
//! cursor, branch and RIP-relative displacements (both relative to the end of the instruction)
//! are known before its length is chosen, which is what lets [`Emitter::jmp`] pick the shortest
//! form without relaxation.
//!
//! Scope: 64-bit mode only, the System V register file (16 GPRs, 16 XMM registers), integer
//! operations in 32- and 64-bit sizes (plus the 8/16-bit loads and stores the backend needs),
//! SSE/SSE2 scalar single and double arithmetic, and SSE4.1 `roundss`/`roundsd` behind the
//! [`Sse41`] capability token. `popcnt`, `lzcnt` and `tzcnt` sit behind [`Popcnt`], [`Lzcnt`]
//! and [`Bmi1`]. VEX register forms are `vfmsub231sd`, `blsr` and variable integer shifts,
//! behind the [`Fma`], [`Bmi1`] and [`Bmi2`] capabilities respectively. There is no x87. Operands
//! follow Intel order: destination first.
//!
//! Encoding choices match the system assembler (`clang -masm=intel`), so the golden tests can
//! compare bytes exactly: register-register ALU forms use the `r/m, r` opcode (`01 /r`, `89 /r`,
//! `85 /r`), immediates use the sign-extended 8-bit form when it fits and the accumulator form
//! for `rax`/`eax` otherwise, `xchg` with the accumulator uses `90+r`, a shift by one uses
//! `D1 /n`, and [`Emitter::nop`] reproduces LLVM's multi-byte NOP table (at most 10 bytes per
//! instruction).
//!
//! A full buffer is sticky: once an instruction does not fit, nothing more is written and
//! [`Emitter::finish`] reports [`EmitError::Full`]. Branch range problems are reported by the
//! branch methods themselves.

use crate::target::x64::{Bmi1, Bmi2, Fma, Lzcnt, Popcnt, Sse41};

/// A general-purpose register, numbered by its hardware encoding.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Gpr(u8);

impl Gpr {
    /// `rax` (encoding 0).
    pub const RAX: Self = Self(0);
    /// `rcx` (encoding 1).
    pub const RCX: Self = Self(1);
    /// `rdx` (encoding 2).
    pub const RDX: Self = Self(2);
    /// `rbx` (encoding 3).
    pub const RBX: Self = Self(3);
    /// `rsp` (encoding 4).
    pub const RSP: Self = Self(4);
    /// `rbp` (encoding 5).
    pub const RBP: Self = Self(5);
    /// `rsi` (encoding 6).
    pub const RSI: Self = Self(6);
    /// `rdi` (encoding 7).
    pub const RDI: Self = Self(7);
    /// `r8` (encoding 8).
    pub const R8: Self = Self(8);
    /// `r9` (encoding 9).
    pub const R9: Self = Self(9);
    /// `r10` (encoding 10).
    pub const R10: Self = Self(10);
    /// `r11` (encoding 11).
    pub const R11: Self = Self(11);
    /// `r12` (encoding 12).
    pub const R12: Self = Self(12);
    /// `r13` (encoding 13).
    pub const R13: Self = Self(13);
    /// `r14` (encoding 14).
    pub const R14: Self = Self(14);
    /// `r15` (encoding 15).
    pub const R15: Self = Self(15);

    /// All sixteen registers in encoding order.
    pub const ALL: [Self; 16] = [
        Self::RAX,
        Self::RCX,
        Self::RDX,
        Self::RBX,
        Self::RSP,
        Self::RBP,
        Self::RSI,
        Self::RDI,
        Self::R8,
        Self::R9,
        Self::R10,
        Self::R11,
        Self::R12,
        Self::R13,
        Self::R14,
        Self::R15,
    ];

    /// The register with hardware encoding `code`, if `code < 16`.
    pub const fn new(code: u8) -> Option<Self> {
        if code < 16 { Some(Self(code)) } else { None }
    }

    /// The hardware encoding (0-15).
    pub const fn code(self) -> u8 {
        self.0
    }

    /// Whether the 8-bit form of this register needs a REX prefix.
    ///
    /// Without REX, byte-register encodings 4-7 name `ah`, `ch`, `dh` and `bh`; with any REX
    /// prefix they name `spl`, `bpl`, `sil` and `dil`.
    pub const fn byte_needs_rex(self) -> bool {
        self.0 & !3 == 4
    }

    /// The register's name at `width` (`rax`/`eax`, `r8`/`r8d`).
    pub const fn name(self, width: Width) -> &'static str {
        const NAMES64: [&str; 16] = [
            "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11",
            "r12", "r13", "r14", "r15",
        ];
        const NAMES32: [&str; 16] = [
            "eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d",
            "r12d", "r13d", "r14d", "r15d",
        ];
        match width {
            Width::W64 => NAMES64[self.0 as usize],
            Width::W32 => NAMES32[self.0 as usize],
        }
    }

    /// The low-byte register's name (`al`, `spl`, `r8b`).
    pub const fn name8(self) -> &'static str {
        const NAMES8: [&str; 16] = [
            "al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil", "r8b", "r9b", "r10b", "r11b",
            "r12b", "r13b", "r14b", "r15b",
        ];
        NAMES8[self.0 as usize]
    }

    /// The 16-bit register's name (`ax`, `r8w`).
    pub const fn name16(self) -> &'static str {
        const NAMES16: [&str; 16] = [
            "ax", "cx", "dx", "bx", "sp", "bp", "si", "di", "r8w", "r9w", "r10w", "r11w", "r12w",
            "r13w", "r14w", "r15w",
        ];
        NAMES16[self.0 as usize]
    }

    const fn same(self, other: Self) -> bool {
        self.0 == other.0
    }
}

/// An SSE register `xmm0`-`xmm15`, numbered by its hardware encoding.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Xmm(u8);

impl Xmm {
    /// `xmm0`.
    pub const XMM0: Self = Self(0);
    /// `xmm1`.
    pub const XMM1: Self = Self(1);
    /// `xmm2`.
    pub const XMM2: Self = Self(2);
    /// `xmm3`.
    pub const XMM3: Self = Self(3);
    /// `xmm4`.
    pub const XMM4: Self = Self(4);
    /// `xmm5`.
    pub const XMM5: Self = Self(5);
    /// `xmm6`.
    pub const XMM6: Self = Self(6);
    /// `xmm7`.
    pub const XMM7: Self = Self(7);
    /// `xmm8`.
    pub const XMM8: Self = Self(8);
    /// `xmm9`.
    pub const XMM9: Self = Self(9);
    /// `xmm10`.
    pub const XMM10: Self = Self(10);
    /// `xmm11`.
    pub const XMM11: Self = Self(11);
    /// `xmm12`.
    pub const XMM12: Self = Self(12);
    /// `xmm13`.
    pub const XMM13: Self = Self(13);
    /// `xmm14`.
    pub const XMM14: Self = Self(14);
    /// `xmm15`.
    pub const XMM15: Self = Self(15);

    /// The register with hardware encoding `code`, if `code < 16`.
    pub const fn new(code: u8) -> Option<Self> {
        if code < 16 { Some(Self(code)) } else { None }
    }

    /// The hardware encoding (0-15).
    pub const fn code(self) -> u8 {
        self.0
    }
}

/// The operand size of an integer instruction.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Width {
    /// 32-bit operation; a register result zero-extends into the full 64-bit register.
    W32,
    /// 64-bit operation (`REX.W`).
    W64,
}

impl Width {
    const fn rex_w(self) -> bool {
        matches!(self, Self::W64)
    }
}

/// The source size of a zero- or sign-extending load (`movzx`, `movsx`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Ext {
    /// 8-bit source.
    Byte,
    /// 16-bit source.
    Word,
}

/// The scale factor of a memory operand's index register.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Scale {
    /// `index * 1`.
    S1 = 0,
    /// `index * 2`.
    S2 = 1,
    /// `index * 4`.
    S4 = 2,
    /// `index * 8`.
    S8 = 3,
}

impl Scale {
    /// The scale for a factor of 1, 2, 4 or 8.
    pub const fn from_factor(factor: u8) -> Option<Self> {
        match factor {
            1 => Some(Self::S1),
            2 => Some(Self::S2),
            4 => Some(Self::S4),
            8 => Some(Self::S8),
            _ => None,
        }
    }

    /// The multiplier this scale applies (1, 2, 4 or 8).
    pub const fn factor(self) -> u8 {
        1 << (self as u8)
    }
}

/// What a memory operand's address is relative to.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Base {
    /// A base register.
    Reg(Gpr),
    /// The end of the instruction (`[rip + disp32]`).
    Rip,
    /// No base: an absolute `disp32` (sign-extended), optionally plus a scaled index.
    Absolute,
}

/// A memory operand `[base + index * scale + disp]`, `[rip + disp]` or `[disp]`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Mem {
    base: Base,
    index: Option<(Gpr, Scale)>,
    disp: i32,
}

impl Mem {
    /// `[base + disp]`; any register can be the base (`rsp`/`r12` get a SIB byte, `rbp`/`r13`
    /// a displacement byte even when `disp` is 0).
    pub const fn base(base: Gpr, disp: i32) -> Self {
        Self {
            base: Base::Reg(base),
            index: None,
            disp,
        }
    }

    /// `[base + index * scale + disp]`, or `None` when `index` is `rsp` (not encodable).
    pub const fn indexed(base: Gpr, index: Gpr, scale: Scale, disp: i32) -> Option<Self> {
        if index.same(Gpr::RSP) {
            return None;
        }
        Some(Self {
            base: Base::Reg(base),
            index: Some((index, scale)),
            disp,
        })
    }

    /// `[index * scale + disp32]` without a base, or `None` when `index` is `rsp`.
    pub const fn index_only(index: Gpr, scale: Scale, disp: i32) -> Option<Self> {
        if index.same(Gpr::RSP) {
            return None;
        }
        Some(Self {
            base: Base::Absolute,
            index: Some((index, scale)),
            disp,
        })
    }

    /// The absolute address `[disp32]` (sign-extended to 64 bits, so within the low 2 GiB or
    /// the top 2 GiB of the address space).
    pub const fn absolute(disp: i32) -> Self {
        Self {
            base: Base::Absolute,
            index: None,
            disp,
        }
    }

    /// `[rip + disp]`, relative to the end of the instruction (see [`Emitter::rip`]).
    pub const fn rip(disp: i32) -> Self {
        Self {
            base: Base::Rip,
            index: None,
            disp,
        }
    }

    /// The displacement.
    pub const fn disp(self) -> i32 {
        self.disp
    }
}

/// A condition code, numbered by its encoding in `jcc`, `setcc` and `cmovcc`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Cond {
    /// Overflow (`OF = 1`).
    O = 0,
    /// No overflow.
    No = 1,
    /// Below, unsigned less (`CF = 1`); also "carry".
    B = 2,
    /// Above or equal, unsigned (`CF = 0`).
    Ae = 3,
    /// Equal / zero (`ZF = 1`).
    E = 4,
    /// Not equal / not zero.
    Ne = 5,
    /// Below or equal, unsigned (`CF = 1 or ZF = 1`).
    Be = 6,
    /// Above, unsigned (`CF = 0 and ZF = 0`).
    A = 7,
    /// Sign (`SF = 1`).
    S = 8,
    /// No sign.
    Ns = 9,
    /// Parity even (`PF = 1`); after `ucomisd`, "unordered".
    P = 10,
    /// Parity odd; after `ucomisd`, "ordered".
    Np = 11,
    /// Less, signed (`SF != OF`).
    L = 12,
    /// Greater or equal, signed.
    Ge = 13,
    /// Less or equal, signed.
    Le = 14,
    /// Greater, signed.
    G = 15,
}

impl Cond {
    /// All conditions in encoding order.
    pub const ALL: [Self; 16] = [
        Self::O,
        Self::No,
        Self::B,
        Self::Ae,
        Self::E,
        Self::Ne,
        Self::Be,
        Self::A,
        Self::S,
        Self::Ns,
        Self::P,
        Self::Np,
        Self::L,
        Self::Ge,
        Self::Le,
        Self::G,
    ];

    /// The 4-bit encoding.
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// The condition with 4-bit encoding `code & 15`.
    pub const fn from_code(code: u8) -> Self {
        Self::ALL[(code & 15) as usize]
    }

    /// The negated condition (flips the low encoding bit).
    pub const fn invert(self) -> Self {
        Self::from_code(self.code() ^ 1)
    }

    /// The mnemonic suffix (`e`, `ne`, `ae`, ...).
    pub const fn suffix(self) -> &'static str {
        const SUFFIXES: [&str; 16] = [
            "o", "no", "b", "ae", "e", "ne", "be", "a", "s", "ns", "p", "np", "l", "ge", "le", "g",
        ];
        SUFFIXES[self as usize]
    }
}

/// A floating-point comparison `a OP b` evaluated with `ucomisd`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum FpCmp {
    /// `a < b`.
    Lt,
    /// `a <= b`.
    Le,
    /// `a > b`.
    Gt,
    /// `a >= b`.
    Ge,
    /// `a == b`.
    Eq,
    /// `a != b`.
    Ne,
}

/// How an unordered result (a NaN operand) must be handled for an [`FpBranch`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Parity {
    /// The condition code is already false on unordered input; no parity test is needed.
    Ignore,
    /// The condition code is true on unordered input but the comparison is false: test `jp`
    /// to the false path before using the condition.
    False,
    /// The condition code is false on unordered input but the comparison is true: test `jp`
    /// to the true path as well as the condition.
    True,
}

/// The flags test implementing an [`FpCmp`] after `ucomisd`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FpBranch {
    /// Whether to compare `ucomisd b, a` instead of `ucomisd a, b`.
    pub swap: bool,
    /// The condition that is true when the comparison holds (for ordered operands).
    pub cond: Cond,
    /// The treatment of unordered operands.
    pub parity: Parity,
}

/// The `ucomisd` operand order, condition and parity rule for `cmp` under IEEE semantics.
///
/// `ucomisd` sets `ZF`, `PF` and `CF` all to 1 for unordered operands. `a < b` and `a <= b`
/// therefore swap the operands and use the unsigned "above" conditions, which are false on
/// unordered input; `==` must additionally reject parity and `!=` must accept it.
pub const fn fp_branch(cmp: FpCmp) -> FpBranch {
    let (swap, cond, parity) = match cmp {
        FpCmp::Lt => (true, Cond::A, Parity::Ignore),
        FpCmp::Le => (true, Cond::Ae, Parity::Ignore),
        FpCmp::Gt => (false, Cond::A, Parity::Ignore),
        FpCmp::Ge => (false, Cond::Ae, Parity::Ignore),
        FpCmp::Eq => (false, Cond::E, Parity::False),
        FpCmp::Ne => (false, Cond::Ne, Parity::True),
    };
    FpBranch { swap, cond, parity }
}

/// The two-operand ALU group (`/digit` of opcodes `80`/`81`/`83`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Alu {
    /// `add`.
    Add = 0,
    /// `or`.
    Or = 1,
    /// `adc`.
    Adc = 2,
    /// `sbb`.
    Sbb = 3,
    /// `and`.
    And = 4,
    /// `sub`.
    Sub = 5,
    /// `xor`.
    Xor = 6,
    /// `cmp`.
    Cmp = 7,
}

/// The shift and rotate group (`/digit` of opcodes `C1`/`D1`/`D3`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Shift {
    /// `rol`.
    Rol = 0,
    /// `ror`.
    Ror = 1,
    /// `shl`.
    Shl = 4,
    /// `shr` (logical).
    Shr = 5,
    /// `sar` (arithmetic).
    Sar = 7,
}

/// Three-operand BMI2 variable shifts (`VEX.0F38 F7 /r`, distinguished by VEX.pp).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ShiftX {
    /// `shlx` (left).
    Shl = 1,
    /// `sarx` (arithmetic right).
    Sar = 2,
    /// `shrx` (logical right).
    Shr = 3,
}

/// A scalar-double SSE2 arithmetic operation (`F2 0F op`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SseOp {
    /// `sqrtsd`.
    Sqrt = 0x51,
    /// `addsd`.
    Add = 0x58,
    /// `mulsd`.
    Mul = 0x59,
    /// `subsd`.
    Sub = 0x5c,
    /// `minsd` (returns the second operand when either is NaN or both are zero).
    Min = 0x5d,
    /// `divsd`.
    Div = 0x5e,
    /// `maxsd` (returns the second operand when either is NaN or both are zero).
    Max = 0x5f,
}

/// A packed-double SSE2 operation (`66 0F op`): the bitwise ones for sign masks, and the
/// two-lane arithmetic of the paired IR operations.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PdOp {
    /// `unpcklpd` (`dst = [dst.lo, src.lo]`).
    Unpckl = 0x14,
    /// `unpckhpd` (`dst = [dst.hi, src.hi]`).
    Unpckh = 0x15,
    /// `sqrtpd`.
    Sqrt = 0x51,
    /// `divpd`.
    Div = 0x5e,
    /// `andpd`.
    And = 0x54,
    /// `andnpd` (`dst = !dst & src`).
    Andn = 0x55,
    /// `orpd`.
    Or = 0x56,
    /// `xorpd`.
    Xor = 0x57,
}

/// A packed-single SSE bitwise operation (`0F op`), used for `f32` sign masks.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PsOp {
    /// `andps`.
    And = 0x54,
    /// `andnps` (`dst = !dst & src`).
    Andn = 0x55,
    /// `orps`.
    Or = 0x56,
    /// `xorps`.
    Xor = 0x57,
}

/// The rounding mode immediate of `roundsd` (bit 3, suppressing the precision exception, is
/// always set).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Round {
    /// Round to nearest, ties to even.
    Nearest = 8,
    /// Round toward negative infinity (`floor`).
    Floor = 9,
    /// Round toward positive infinity (`ceil`).
    Ceil = 10,
    /// Round toward zero (`trunc`).
    Trunc = 11,
}

/// An error from emitting code.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum EmitError {
    /// The buffer has no room for the instruction; nothing further was written.
    Full,
    /// A branch or RIP-relative target is outside the encodable displacement range.
    OutOfRange,
}

/// An error from patching an already emitted branch.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PatchError {
    /// The bytes at the given offset are not a `jmp`, `jcc` or `call` with a relative
    /// displacement.
    NotBranch,
    /// The branch, or its displacement field, extends past the end of the code slice.
    OutOfBounds,
    /// The new target does not fit the branch's displacement size.
    OutOfRange,
}

/// The location of a `rel32` field whose target is filled in later by [`Emitter::fix`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Fixup {
    field: usize,
}

impl Fixup {
    /// The buffer offset of the 4-byte displacement field.
    pub const fn field(self) -> usize {
        self.field
    }
}

/// One instruction assembled forward before it is placed below the cursor.
struct Insn {
    bytes: [u8; 16],
    len: usize,
}

impl Insn {
    const fn new() -> Self {
        Self {
            bytes: [0; 16],
            len: 0,
        }
    }

    const fn byte(&mut self, byte: u8) {
        self.bytes[self.len] = byte;
        self.len += 1;
    }

    const fn bytes(&mut self, bytes: &[u8]) {
        let mut index = 0;
        while index < bytes.len() {
            self.byte(bytes[index]);
            index += 1;
        }
    }

    const fn i32(&mut self, value: i32) {
        self.bytes(&value.to_le_bytes());
    }

    const fn i8(&mut self, value: i8) {
        self.byte(value as u8);
    }
}

/// An r/m operand: a register (by encoding) or memory.
#[derive(Clone, Copy)]
enum Rm {
    Reg(u8),
    Mem(Mem),
}

/// Whether `value` fits a sign-extended 8-bit immediate or displacement.
const fn fits_i8(value: i64) -> bool {
    value as i8 as i64 == value
}

/// Whether `value` fits a sign-extended 32-bit immediate or displacement.
const fn fits_i32(value: i64) -> bool {
    value as i32 as i64 == value
}

/// The signed distance from `from` to `to` as a 64-bit two's-complement value.
const fn distance(from: u64, to: u64) -> i64 {
    to.wrapping_sub(from) as i64
}

/// Prefix, REX, opcode, `ModRM`, SIB and displacement of a `ModRM`-form instruction.
///
/// `prefix` is a mandatory or operand-size prefix (0 for none), `rex_w` sets `REX.W`,
/// `force_rex` emits an empty REX prefix for `spl`/`bpl`/`sil`/`dil`, `reg` is the `ModRM`
/// `reg` field (a register encoding or an opcode extension) and `rm` the operand.
const fn modrm(
    insn: &mut Insn,
    prefix: u8,
    rex_w: bool,
    force_rex: bool,
    opcode: &[u8],
    reg: u8,
    rm: Rm,
) {
    if prefix != 0 {
        insn.byte(prefix);
    }
    let (x, b) = match rm {
        Rm::Reg(code) => (0, code >> 3),
        Rm::Mem(mem) => {
            let x = match mem.index {
                Some((index, _)) => index.0 >> 3,
                None => 0,
            };
            let b = match mem.base {
                Base::Reg(base) => base.0 >> 3,
                Base::Rip | Base::Absolute => 0,
            };
            (x, b)
        }
    };
    let rex = 0x40 | ((rex_w as u8) << 3) | ((reg >> 3) << 2) | (x << 1) | b;
    if rex != 0x40 || force_rex {
        insn.byte(rex);
    }
    insn.bytes(opcode);
    let reg = (reg & 7) << 3;
    match rm {
        Rm::Reg(code) => insn.byte(0xc0 | reg | (code & 7)),
        Rm::Mem(mem) => match mem.base {
            Base::Rip => {
                insn.byte(reg | 5);
                insn.i32(mem.disp);
            }
            Base::Absolute => {
                insn.byte(reg | 4);
                match mem.index {
                    Some((index, scale)) => {
                        insn.byte(((scale as u8) << 6) | ((index.0 & 7) << 3) | 5);
                    }
                    None => insn.byte(0x25),
                }
                insn.i32(mem.disp);
            }
            Base::Reg(base) => {
                let disp = mem.disp as i64;
                let needs_disp = disp != 0 || (base.0 & 7) == 5;
                let mode = if !needs_disp {
                    0x00
                } else if fits_i8(disp) {
                    0x40
                } else {
                    0x80
                };
                match mem.index {
                    Some((index, scale)) => {
                        insn.byte(mode | reg | 4);
                        insn.byte(((scale as u8) << 6) | ((index.0 & 7) << 3) | (base.0 & 7));
                    }
                    None if (base.0 & 7) == 4 => {
                        insn.byte(mode | reg | 4);
                        insn.byte(0x24);
                    }
                    None => insn.byte(mode | reg | (base.0 & 7)),
                }
                if mode == 0x40 {
                    insn.i8(mem.disp as i8);
                } else if mode == 0x80 {
                    insn.i32(mem.disp);
                }
            }
        },
    }
}

/// Places one prefix, optional REX and opcode-plus-register byte (`push`, `pop`, `mov r, imm`).
const fn opcode_reg(insn: &mut Insn, rex_w: bool, opcode: u8, reg: Gpr) {
    let rex = 0x40 | ((rex_w as u8) << 3) | (reg.0 >> 3);
    if rex != 0x40 {
        insn.byte(rex);
    }
    insn.byte(opcode + (reg.0 & 7));
}

/// A backwards-filling x86-64 code buffer.
pub struct Emitter<'a> {
    buf: &'a mut [u8],
    pos: usize,
    origin: u64,
    full: bool,
}

impl<'a> Emitter<'a> {
    /// An emitter over `buf`, which will execute at address `origin` (the address of
    /// `buf[0]`); the cursor starts at the end of the buffer.
    pub const fn new(buf: &'a mut [u8], origin: u64) -> Self {
        let pos = buf.len();
        Self {
            buf,
            pos,
            origin,
            full: false,
        }
    }

    /// The buffer offset of the most recently emitted byte (the start of the code so far).
    pub const fn pos(&self) -> usize {
        self.pos
    }

    /// The execution address of [`Emitter::pos`]: the end of the next instruction emitted.
    pub const fn addr(&self) -> u64 {
        self.addr_of(self.pos)
    }

    /// The execution address of buffer offset `pos`.
    pub const fn addr_of(&self, pos: usize) -> u64 {
        self.origin.wrapping_add(pos as u64)
    }

    /// Whether an instruction has failed to fit (see [`EmitError::Full`]).
    pub const fn is_full(&self) -> bool {
        self.full
    }

    /// The code emitted so far, `buf[pos..]`.
    pub fn code(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// Ends emission, returning the start offset of the code or [`EmitError::Full`].
    pub const fn finish(self) -> Result<usize, EmitError> {
        if self.full {
            Err(EmitError::Full)
        } else {
            Ok(self.pos)
        }
    }

    const fn put(&mut self, insn: &Insn) {
        if self.full || insn.len > self.pos {
            self.full = true;
            return;
        }
        let start = self.pos - insn.len;
        let mut index = 0;
        while index < insn.len {
            self.buf[start + index] = insn.bytes[index];
            index += 1;
        }
        self.pos = start;
    }

    /// Runs `emit` on an emitter over the bytes `[start, end)` of this buffer, filled backwards
    /// from `end` at their execution addresses (code placed out of line, in bytes reserved
    /// earlier); returns what `emit` returned and the offset of the first byte it placed.
    ///
    /// # Errors
    /// [`EmitError::Full`] when the code does not fit `[start, end)`.
    ///
    /// # Panics
    /// When `[start, end)` is not inside the buffer.
    pub fn emit_at<R>(
        &mut self,
        start: usize,
        end: usize,
        emit: impl FnOnce(&mut Emitter<'_>) -> R,
    ) -> Result<(R, usize), EmitError> {
        let origin = self.addr_of(start);
        let mut inner = Emitter::new(&mut self.buf[start..end], origin);
        let value = emit(&mut inner);
        let first = inner.finish()?;
        Ok((value, start + first))
    }

    /// Places raw bytes (data such as an absolute address after `jmp [rip]`).
    pub const fn data(&mut self, bytes: &[u8]) {
        if self.full || bytes.len() > self.pos {
            self.full = true;
            return;
        }
        let start = self.pos - bytes.len();
        let mut index = 0;
        while index < bytes.len() {
            self.buf[start + index] = bytes[index];
            index += 1;
        }
        self.pos = start;
    }

    /// The RIP-relative operand addressing `target` from the next instruction emitted, or
    /// `None` when `target` is beyond ±2 GiB.
    ///
    /// The displacement is relative to the end of the next instruction, which is the
    /// current cursor; it must be used by the very next instruction.
    pub const fn rip(&self, target: u64) -> Option<Mem> {
        let disp = distance(self.addr(), target);
        if fits_i32(disp) {
            Some(Mem::rip(disp as i32))
        } else {
            None
        }
    }

    const fn rm_op(&mut self, prefix: u8, w: bool, force: bool, opcode: &[u8], reg: u8, rm: Rm) {
        let mut insn = Insn::new();
        modrm(&mut insn, prefix, w, force, opcode, reg, rm);
        self.put(&insn);
    }

    const fn rm_op_imm8(&mut self, prefix: u8, w: bool, opcode: &[u8], reg: u8, rm: Rm, imm: u8) {
        let mut insn = Insn::new();
        modrm(&mut insn, prefix, w, false, opcode, reg, rm);
        insn.byte(imm);
        self.put(&insn);
    }

    const fn rm_op_imm32(&mut self, w: bool, opcode: &[u8], reg: u8, rm: Rm, imm: i32) {
        let mut insn = Insn::new();
        modrm(&mut insn, 0, w, false, opcode, reg, rm);
        insn.i32(imm);
        self.put(&insn);
    }

    // ---------------------------------------------------------------------------------------
    // Moves and constant loads.

    /// `mov dst, src`.
    pub const fn mov_rr(&mut self, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0x89], src.0, Rm::Reg(dst.0));
    }

    /// `mov dst, [mem]`.
    pub const fn mov_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        self.rm_op(0, w.rex_w(), false, &[0x8b], dst.0, Rm::Mem(mem));
    }

    /// `mov [mem], src`.
    pub const fn mov_mr(&mut self, w: Width, mem: Mem, src: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0x89], src.0, Rm::Mem(mem));
    }

    /// `mov [mem], imm32` (sign-extended for 64-bit stores).
    pub const fn mov_mi(&mut self, w: Width, mem: Mem, imm: i32) {
        self.rm_op_imm32(w.rex_w(), &[0xc7], 0, Rm::Mem(mem), imm);
    }

    /// `mov byte [mem], src8`.
    pub const fn mov_mr8(&mut self, mem: Mem, src: Gpr) {
        self.rm_op(0, false, src.byte_needs_rex(), &[0x88], src.0, Rm::Mem(mem));
    }

    /// `mov word [mem], src16`.
    pub const fn mov_mr16(&mut self, mem: Mem, src: Gpr) {
        self.rm_op(0x66, false, false, &[0x89], src.0, Rm::Mem(mem));
    }

    /// `mov byte [mem], imm8`.
    pub const fn mov_mi8(&mut self, mem: Mem, imm: u8) {
        self.rm_op_imm8(0, false, &[0xc6], 0, Rm::Mem(mem), imm);
    }

    /// `mov word [mem], imm16`.
    pub const fn mov_mi16(&mut self, mem: Mem, imm: u16) {
        let mut insn = Insn::new();
        modrm(&mut insn, 0x66, false, false, &[0xc7], 0, Rm::Mem(mem));
        insn.bytes(&imm.to_le_bytes());
        self.put(&insn);
    }

    /// `mov dst32, imm32` (`B8+r`), zero-extending into the 64-bit register.
    pub const fn mov_ri32(&mut self, dst: Gpr, imm: u32) {
        let mut insn = Insn::new();
        opcode_reg(&mut insn, false, 0xb8, dst);
        insn.bytes(&imm.to_le_bytes());
        self.put(&insn);
    }

    /// `mov dst64, simm32` (`REX.W C7 /0`), sign-extending a 32-bit immediate.
    pub const fn mov_ri_sx(&mut self, dst: Gpr, imm: i32) {
        self.rm_op_imm32(true, &[0xc7], 0, Rm::Reg(dst.0), imm);
    }

    /// `movabs dst, imm64` (`REX.W B8+r`, 10 bytes).
    pub const fn mov_ri64(&mut self, dst: Gpr, imm: u64) {
        let mut insn = Insn::new();
        opcode_reg(&mut insn, true, 0xb8, dst);
        insn.bytes(&imm.to_le_bytes());
        self.put(&insn);
    }

    /// Loads the 64-bit constant `value` into `dst` with the shortest encoding.
    ///
    /// Zero becomes `xor dst32, dst32` unless `keep_flags` (it clobbers the flags, which a
    /// following `jcc` or `cmov` may still need); values up to `u32::MAX` use the
    /// zero-extending `mov r32, imm32`; values that are sign-extended 32-bit integers use
    /// `mov r64, simm32`; everything else uses `movabs`.
    pub const fn load_imm(&mut self, dst: Gpr, value: u64, keep_flags: bool) {
        if value == 0 && !keep_flags {
            self.alu_rr(Alu::Xor, Width::W32, dst, dst);
        } else if value <= u32::MAX as u64 {
            self.mov_ri32(dst, value as u32);
        } else if fits_i32(value as i64) {
            self.mov_ri_sx(dst, value as i64 as i32);
        } else {
            self.mov_ri64(dst, value);
        }
    }

    /// `movzx dst, src8/src16`.
    pub const fn movzx_rr(&mut self, w: Width, dst: Gpr, ext: Ext, src: Gpr) {
        let (opcode, force) = match ext {
            Ext::Byte => (0xb6, src.byte_needs_rex()),
            Ext::Word => (0xb7, false),
        };
        self.rm_op(0, w.rex_w(), force, &[0x0f, opcode], dst.0, Rm::Reg(src.0));
    }

    /// `movzx dst, byte/word [mem]`.
    pub const fn movzx_rm(&mut self, w: Width, dst: Gpr, ext: Ext, mem: Mem) {
        let opcode = match ext {
            Ext::Byte => 0xb6,
            Ext::Word => 0xb7,
        };
        self.rm_op(0, w.rex_w(), false, &[0x0f, opcode], dst.0, Rm::Mem(mem));
    }

    /// `movsx dst, src8/src16`.
    pub const fn movsx_rr(&mut self, w: Width, dst: Gpr, ext: Ext, src: Gpr) {
        let (opcode, force) = match ext {
            Ext::Byte => (0xbe, src.byte_needs_rex()),
            Ext::Word => (0xbf, false),
        };
        self.rm_op(0, w.rex_w(), force, &[0x0f, opcode], dst.0, Rm::Reg(src.0));
    }

    /// `movsx dst, byte/word [mem]`.
    pub const fn movsx_rm(&mut self, w: Width, dst: Gpr, ext: Ext, mem: Mem) {
        let opcode = match ext {
            Ext::Byte => 0xbe,
            Ext::Word => 0xbf,
        };
        self.rm_op(0, w.rex_w(), false, &[0x0f, opcode], dst.0, Rm::Mem(mem));
    }

    /// `movsxd dst64, src32`.
    pub const fn movsxd_rr(&mut self, dst: Gpr, src: Gpr) {
        self.rm_op(0, true, false, &[0x63], dst.0, Rm::Reg(src.0));
    }

    /// `movsxd dst64, dword [mem]`.
    pub const fn movsxd_rm(&mut self, dst: Gpr, mem: Mem) {
        self.rm_op(0, true, false, &[0x63], dst.0, Rm::Mem(mem));
    }

    /// `lea dst, [mem]`.
    pub const fn lea(&mut self, w: Width, dst: Gpr, mem: Mem) {
        self.rm_op(0, w.rex_w(), false, &[0x8d], dst.0, Rm::Mem(mem));
    }

    /// `xchg a, b` (`90+r` when exactly one operand is the accumulator).
    ///
    /// `xchg rax, rax` is the one-byte `nop`; `xchg eax, eax` must use `87 /r` because it
    /// zero-extends `rax`.
    pub const fn xchg_rr(&mut self, w: Width, a: Gpr, b: Gpr) {
        let a_acc = a.same(Gpr::RAX);
        let b_acc = b.same(Gpr::RAX);
        if a_acc != b_acc {
            let other = if a_acc { b } else { a };
            let mut insn = Insn::new();
            opcode_reg(&mut insn, w.rex_w(), 0x90, other);
            self.put(&insn);
        } else if a_acc && w.rex_w() {
            let mut insn = Insn::new();
            insn.byte(0x90);
            self.put(&insn);
        } else {
            self.rm_op(0, w.rex_w(), false, &[0x87], a.0, Rm::Reg(b.0));
        }
    }

    /// `push src` (64-bit).
    pub const fn push_r(&mut self, src: Gpr) {
        let mut insn = Insn::new();
        opcode_reg(&mut insn, false, 0x50, src);
        self.put(&insn);
    }

    /// `pop dst` (64-bit).
    pub const fn pop_r(&mut self, dst: Gpr) {
        let mut insn = Insn::new();
        opcode_reg(&mut insn, false, 0x58, dst);
        self.put(&insn);
    }

    /// `push simm` with the shortest encoding (`6A ib` or `68 id`).
    pub const fn push_imm(&mut self, imm: i32) {
        if fits_i8(imm as i64) {
            let mut insn = Insn::new();
            insn.byte(0x6a);
            insn.i8(imm as i8);
            self.put(&insn);
        } else {
            self.push_i32(imm);
        }
    }

    /// `push simm32` always in the 5-byte `68 id` form (fixed-size exit stubs).
    pub const fn push_i32(&mut self, imm: i32) {
        let mut insn = Insn::new();
        insn.byte(0x68);
        insn.i32(imm);
        self.put(&insn);
    }

    // ---------------------------------------------------------------------------------------
    // Integer arithmetic and logic.

    /// `op dst, src` for the ALU group (`add`, `or`, `adc`, `sbb`, `and`, `sub`, `xor`, `cmp`).
    pub const fn alu_rr(&mut self, op: Alu, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(
            0,
            w.rex_w(),
            false,
            &[((op as u8) << 3) | 1],
            src.0,
            Rm::Reg(dst.0),
        );
    }

    /// `op dst, [mem]`.
    pub const fn alu_rm(&mut self, op: Alu, w: Width, dst: Gpr, mem: Mem) {
        self.rm_op(
            0,
            w.rex_w(),
            false,
            &[((op as u8) << 3) | 3],
            dst.0,
            Rm::Mem(mem),
        );
    }

    /// `op [mem], src`.
    pub const fn alu_mr(&mut self, op: Alu, w: Width, mem: Mem, src: Gpr) {
        self.rm_op(
            0,
            w.rex_w(),
            false,
            &[((op as u8) << 3) | 1],
            src.0,
            Rm::Mem(mem),
        );
    }

    /// `op dst, simm32` with the shortest encoding (`83 /n ib`, the accumulator form, or
    /// `81 /n id`).
    pub const fn alu_ri(&mut self, op: Alu, w: Width, dst: Gpr, imm: i32) {
        if fits_i8(imm as i64) {
            self.rm_op_imm8(
                0,
                w.rex_w(),
                &[0x83],
                op as u8,
                Rm::Reg(dst.0),
                imm as i8 as u8,
            );
        } else if dst.same(Gpr::RAX) {
            let mut insn = Insn::new();
            if w.rex_w() {
                insn.byte(0x48);
            }
            insn.byte(((op as u8) << 3) | 5);
            insn.i32(imm);
            self.put(&insn);
        } else {
            self.rm_op_imm32(w.rex_w(), &[0x81], op as u8, Rm::Reg(dst.0), imm);
        }
    }

    /// `op [mem], simm32` with the shortest encoding (`83 /n ib` or `81 /n id`).
    pub const fn alu_mi(&mut self, op: Alu, w: Width, mem: Mem, imm: i32) {
        if fits_i8(imm as i64) {
            self.rm_op_imm8(
                0,
                w.rex_w(),
                &[0x83],
                op as u8,
                Rm::Mem(mem),
                imm as i8 as u8,
            );
        } else {
            self.rm_op_imm32(w.rex_w(), &[0x81], op as u8, Rm::Mem(mem), imm);
        }
    }

    /// `op byte [mem], imm8` (`80 /n ib`).
    pub const fn alu_mi8(&mut self, op: Alu, mem: Mem, imm: u8) {
        self.rm_op_imm8(0, false, &[0x80], op as u8, Rm::Mem(mem), imm);
    }

    /// `test a, b`.
    pub const fn test_rr(&mut self, w: Width, a: Gpr, b: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0x85], b.0, Rm::Reg(a.0));
    }

    /// `test [mem], src`.
    pub const fn test_mr(&mut self, w: Width, mem: Mem, src: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0x85], src.0, Rm::Mem(mem));
    }

    /// `test reg, simm32` (`A9 id` for the accumulator, else `F7 /0 id`).
    pub const fn test_ri(&mut self, w: Width, reg: Gpr, imm: i32) {
        if reg.same(Gpr::RAX) {
            let mut insn = Insn::new();
            if w.rex_w() {
                insn.byte(0x48);
            }
            insn.byte(0xa9);
            insn.i32(imm);
            self.put(&insn);
        } else {
            self.rm_op_imm32(w.rex_w(), &[0xf7], 0, Rm::Reg(reg.0), imm);
        }
    }

    /// `test [mem], simm32` (`F7 /0 id`).
    pub const fn test_mi(&mut self, w: Width, mem: Mem, imm: i32) {
        self.rm_op_imm32(w.rex_w(), &[0xf7], 0, Rm::Mem(mem), imm);
    }

    /// `test byte [mem], imm8` (`F6 /0 ib`).
    pub const fn test_mi8(&mut self, mem: Mem, imm: u8) {
        self.rm_op_imm8(0, false, &[0xf6], 0, Rm::Mem(mem), imm);
    }

    const fn group3(&mut self, digit: u8, w: Width, reg: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0xf7], digit, Rm::Reg(reg.0));
    }

    /// `not reg`.
    pub const fn not_r(&mut self, w: Width, reg: Gpr) {
        self.group3(2, w, reg);
    }

    /// `neg reg`.
    pub const fn neg_r(&mut self, w: Width, reg: Gpr) {
        self.group3(3, w, reg);
    }

    /// `mul src`: unsigned `rdx:rax = rax * src`.
    pub const fn mul_r(&mut self, w: Width, src: Gpr) {
        self.group3(4, w, src);
    }

    /// `div src`: unsigned `rax = rdx:rax / src`, `rdx = remainder`.
    pub const fn div_r(&mut self, w: Width, src: Gpr) {
        self.group3(6, w, src);
    }

    /// `idiv src`: signed `rax = rdx:rax / src` (truncating), `rdx = remainder`.
    pub const fn idiv_r(&mut self, w: Width, src: Gpr) {
        self.group3(7, w, src);
    }

    /// `cqo`: sign-extends `rax` into `rdx:rax`.
    pub const fn cqo(&mut self) {
        let mut insn = Insn::new();
        insn.bytes(&[0x48, 0x99]);
        self.put(&insn);
    }

    /// `cdq`: sign-extends `eax` into `edx:eax`.
    pub const fn cdq(&mut self) {
        let mut insn = Insn::new();
        insn.byte(0x99);
        self.put(&insn);
    }

    /// `imul dst, src` (two-operand, truncating; `OF` reports overflow).
    pub const fn imul_rr(&mut self, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0x0f, 0xaf], dst.0, Rm::Reg(src.0));
    }

    /// `imul dst, [mem]`.
    pub const fn imul_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        self.rm_op(0, w.rex_w(), false, &[0x0f, 0xaf], dst.0, Rm::Mem(mem));
    }

    /// `imul dst, src, simm32` (`6B /r ib` or `69 /r id`).
    pub const fn imul_rri(&mut self, w: Width, dst: Gpr, src: Gpr, imm: i32) {
        self.imul_imm(w, dst, Rm::Reg(src.0), imm);
    }

    /// `imul dst, [mem], simm32`.
    pub const fn imul_rmi(&mut self, w: Width, dst: Gpr, mem: Mem, imm: i32) {
        self.imul_imm(w, dst, Rm::Mem(mem), imm);
    }

    const fn imul_imm(&mut self, w: Width, dst: Gpr, rm: Rm, imm: i32) {
        if fits_i8(imm as i64) {
            self.rm_op_imm8(0, w.rex_w(), &[0x6b], dst.0, rm, imm as i8 as u8);
        } else {
            self.rm_op_imm32(w.rex_w(), &[0x69], dst.0, rm, imm);
        }
    }

    /// `op reg, 1` (`D1 /n`).
    pub const fn shift_r1(&mut self, op: Shift, w: Width, reg: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0xd1], op as u8, Rm::Reg(reg.0));
    }

    /// `op reg, imm8` (`C1 /n ib`; a count of 1 uses the shorter `D1 /n`).
    pub const fn shift_ri(&mut self, op: Shift, w: Width, reg: Gpr, count: u8) {
        if count == 1 {
            self.shift_r1(op, w, reg);
        } else {
            self.rm_op_imm8(0, w.rex_w(), &[0xc1], op as u8, Rm::Reg(reg.0), count);
        }
    }

    /// `op reg, cl` (`D3 /n`).
    pub const fn shift_cl(&mut self, op: Shift, w: Width, reg: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0xd3], op as u8, Rm::Reg(reg.0));
    }

    /// Register-only, L=0, three-byte VEX in the 0F38 opcode map. The prefix stores the
    /// inverted high bits of the `ModRM` operands and the inverted four-bit `vvvv` operand.
    const fn vex_0f38_rrr(&mut self, w: Width, pp: u8, opcode: u8, reg: u8, vvvv: u8, rm: u8) {
        let mut insn = Insn::new();
        insn.byte(0xc4);
        insn.byte((((reg >> 3) ^ 1) << 7) | 0x42 | (((rm >> 3) ^ 1) << 5));
        insn.byte(((w.rex_w() as u8) << 7) | ((!vvvv & 0xf) << 3) | pp);
        insn.byte(opcode);
        insn.byte(0xc0 | ((reg & 7) << 3) | (rm & 7));
        self.put(&insn);
    }

    /// `blsr dst, src` (BMI1): clears the lowest set bit (`src & (src - 1)`).
    pub const fn blsr(&mut self, _: Bmi1, w: Width, dst: Gpr, src: Gpr) {
        self.vex_0f38_rrr(w, 0, 0xf3, 1, dst.0, src.0);
    }

    /// `shlx`/`shrx`/`sarx dst, value, count` (BMI2): like a raw shift by `cl`, but
    /// accepts any count register and does not write flags.
    pub const fn shiftx_rrr(
        &mut self,
        _: Bmi2,
        op: ShiftX,
        w: Width,
        dst: Gpr,
        value: Gpr,
        count: Gpr,
    ) {
        self.vex_0f38_rrr(w, op as u8, 0xf7, dst.0, count.0, value.0);
    }

    /// `bt reg, imm8`: `CF` = bit `bit` of `reg`.
    pub const fn bt_ri(&mut self, w: Width, reg: Gpr, bit: u8) {
        self.rm_op_imm8(0, w.rex_w(), &[0x0f, 0xba], 4, Rm::Reg(reg.0), bit);
    }

    /// `bt reg, bit`: `CF` = bit `bit mod width` of `reg`.
    pub const fn bt_rr(&mut self, w: Width, reg: Gpr, bit: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0x0f, 0xa3], bit.0, Rm::Reg(reg.0));
    }

    /// `bsf dst, src`: index of the lowest set bit (`ZF` when `src` is 0, `dst` undefined).
    pub const fn bsf(&mut self, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0x0f, 0xbc], dst.0, Rm::Reg(src.0));
    }

    /// `bsr dst, src`: index of the highest set bit (`ZF` when `src` is 0, `dst` undefined).
    pub const fn bsr(&mut self, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(0, w.rex_w(), false, &[0x0f, 0xbd], dst.0, Rm::Reg(src.0));
    }

    /// `popcnt dst, src`: the number of set bits.
    pub const fn popcnt_rr(&mut self, _: Popcnt, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(0xf3, w.rex_w(), false, &[0x0f, 0xb8], dst.0, Rm::Reg(src.0));
    }

    /// `lzcnt dst, src`: the number of leading zero bits (the width when `src` is 0).
    pub const fn lzcnt_rr(&mut self, _: Lzcnt, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(0xf3, w.rex_w(), false, &[0x0f, 0xbd], dst.0, Rm::Reg(src.0));
    }

    /// `tzcnt dst, src` (BMI1): the number of trailing zero bits (the width when `src` is 0).
    pub const fn tzcnt_rr(&mut self, _: Bmi1, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(0xf3, w.rex_w(), false, &[0x0f, 0xbc], dst.0, Rm::Reg(src.0));
    }

    /// `setcc dst8`: the low byte of `dst` becomes 1 when `cc` holds, else 0.
    pub const fn setcc(&mut self, cc: Cond, dst: Gpr) {
        self.rm_op(
            0,
            false,
            dst.byte_needs_rex(),
            &[0x0f, 0x90 | cc.code()],
            0,
            Rm::Reg(dst.0),
        );
    }

    /// `cmovcc dst, src`.
    pub const fn cmov_rr(&mut self, cc: Cond, w: Width, dst: Gpr, src: Gpr) {
        self.rm_op(
            0,
            w.rex_w(),
            false,
            &[0x0f, 0x40 | cc.code()],
            dst.0,
            Rm::Reg(src.0),
        );
    }

    /// `cmovcc dst, [mem]` (the load happens even when `cc` is false).
    pub const fn cmov_rm(&mut self, cc: Cond, w: Width, dst: Gpr, mem: Mem) {
        self.rm_op(
            0,
            w.rex_w(),
            false,
            &[0x0f, 0x40 | cc.code()],
            dst.0,
            Rm::Mem(mem),
        );
    }

    // ---------------------------------------------------------------------------------------
    // Control flow.

    const fn rel(&self, target: u64) -> i64 {
        distance(self.addr(), target)
    }

    /// `jmp target` with the shortest encoding (`EB rel8` or `E9 rel32`).
    pub const fn jmp(&mut self, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if fits_i8(rel) {
            let mut insn = Insn::new();
            insn.byte(0xeb);
            insn.i8(rel as i8);
            self.put(&insn);
            Ok(())
        } else {
            self.jmp32(target)
        }
    }

    /// `jmp target` always as `E9 rel32` (patchable).
    pub const fn jmp32(&mut self, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if !fits_i32(rel) {
            return Err(EmitError::OutOfRange);
        }
        let mut insn = Insn::new();
        insn.byte(0xe9);
        insn.i32(rel as i32);
        self.put(&insn);
        Ok(())
    }

    /// `jcc target` with the shortest encoding (`7x rel8` or `0F 8x rel32`).
    pub const fn jcc(&mut self, cc: Cond, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if fits_i8(rel) {
            let mut insn = Insn::new();
            insn.byte(0x70 | cc.code());
            insn.i8(rel as i8);
            self.put(&insn);
            Ok(())
        } else {
            self.jcc32(cc, target)
        }
    }

    /// `jcc target` always as `0F 8x rel32` (patchable).
    pub const fn jcc32(&mut self, cc: Cond, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if !fits_i32(rel) {
            return Err(EmitError::OutOfRange);
        }
        let mut insn = Insn::new();
        insn.bytes(&[0x0f, 0x80 | cc.code()]);
        insn.i32(rel as i32);
        self.put(&insn);
        Ok(())
    }

    /// `call target` (`E8 rel32`); out of range callers use `mov r11, imm64; call r11`.
    pub const fn call(&mut self, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if !fits_i32(rel) {
            return Err(EmitError::OutOfRange);
        }
        let mut insn = Insn::new();
        insn.byte(0xe8);
        insn.i32(rel as i32);
        self.put(&insn);
        Ok(())
    }

    const fn branch_fixup(&mut self, opcode: &[u8]) -> Fixup {
        let mut insn = Insn::new();
        insn.bytes(opcode);
        insn.i32(0);
        self.put(&insn);
        Fixup {
            field: self.pos + opcode.len(),
        }
    }

    /// `jmp rel32` to a target that is not emitted yet; resolve it with [`Emitter::fix`].
    pub const fn jmp32_fixup(&mut self) -> Fixup {
        self.branch_fixup(&[0xe9])
    }

    /// `jcc rel32` to a target that is not emitted yet; resolve it with [`Emitter::fix`].
    pub const fn jcc32_fixup(&mut self, cc: Cond) -> Fixup {
        self.branch_fixup(&[0x0f, 0x80 | cc.code()])
    }

    /// `call rel32` to a target that is not known yet; resolve it with [`Emitter::fix`].
    pub const fn call_fixup(&mut self) -> Fixup {
        self.branch_fixup(&[0xe8])
    }

    /// Points the `rel32` branch at `fixup` to `target`.
    pub const fn fix(&mut self, fixup: Fixup, target: u64) -> Result<(), EmitError> {
        if self.full {
            return Err(EmitError::Full);
        }
        let end = self.addr_of(fixup.field + 4);
        let rel = distance(end, target);
        if !fits_i32(rel) {
            return Err(EmitError::OutOfRange);
        }
        let bytes = (rel as i32).to_le_bytes();
        let mut index = 0;
        while index < 4 {
            self.buf[fixup.field + index] = bytes[index];
            index += 1;
        }
        Ok(())
    }

    /// `jmp reg`.
    pub const fn jmp_r(&mut self, reg: Gpr) {
        self.rm_op(0, false, false, &[0xff], 4, Rm::Reg(reg.0));
    }

    /// `jmp qword [mem]`.
    pub const fn jmp_m(&mut self, mem: Mem) {
        self.rm_op(0, false, false, &[0xff], 4, Rm::Mem(mem));
    }

    /// `call reg`.
    pub const fn call_r(&mut self, reg: Gpr) {
        self.rm_op(0, false, false, &[0xff], 2, Rm::Reg(reg.0));
    }

    /// `call qword [mem]`.
    pub const fn call_m(&mut self, mem: Mem) {
        self.rm_op(0, false, false, &[0xff], 2, Rm::Mem(mem));
    }

    /// `ret`.
    pub const fn ret(&mut self) {
        let mut insn = Insn::new();
        insn.byte(0xc3);
        self.put(&insn);
    }

    /// `int3`.
    pub const fn int3(&mut self) {
        let mut insn = Insn::new();
        insn.byte(0xcc);
        self.put(&insn);
    }

    /// `ud2` (guaranteed invalid opcode).
    pub const fn ud2(&mut self) {
        let mut insn = Insn::new();
        insn.bytes(&[0x0f, 0x0b]);
        self.put(&insn);
    }

    /// `len` bytes of padding as multi-byte NOPs, in the system assembler's `.nops` layout:
    /// 10-byte NOPs first, then one NOP for the remainder (`len % 10`).
    pub const fn nop(&mut self, len: usize) {
        const NOPS: [&[u8]; 11] = [
            &[],
            &[0x90],
            &[0x66, 0x90],
            &[0x0f, 0x1f, 0x00],
            &[0x0f, 0x1f, 0x40, 0x00],
            &[0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00],
            &[0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x2e, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        ];
        // Emission runs backwards, so the trailing remainder is placed first.
        let rest = len % 10;
        if rest > 0 {
            self.data(NOPS[rest]);
        }
        let mut tens = len / 10;
        while tens > 0 {
            self.data(NOPS[10]);
            tens -= 1;
        }
    }

    // ---------------------------------------------------------------------------------------
    // SSE2 scalar double.

    const fn sse(&mut self, prefix: u8, w: bool, op: u8, reg: u8, rm: Rm) {
        self.rm_op(prefix, w, false, &[0x0f, op], reg, rm);
    }

    /// `movsd dst, src` (merges into the low lane; see [`Emitter::movaps_rr`] for a full copy).
    pub const fn movsd_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(0xf2, false, 0x10, dst.0, Rm::Reg(src.0));
    }

    /// `movsd dst, qword [mem]` (zeroes the upper lane).
    pub const fn movsd_rm(&mut self, dst: Xmm, mem: Mem) {
        self.sse(0xf2, false, 0x10, dst.0, Rm::Mem(mem));
    }

    /// `movsd qword [mem], src`.
    pub const fn movsd_mr(&mut self, mem: Mem, src: Xmm) {
        self.sse(0xf2, false, 0x11, src.0, Rm::Mem(mem));
    }

    /// `movaps dst, src`: a full register copy without a dependency on `dst`.
    pub const fn movaps_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(0, false, 0x28, dst.0, Rm::Reg(src.0));
    }

    /// `movq dst, src64` (GPR to XMM bits).
    pub const fn movq_xr(&mut self, dst: Xmm, src: Gpr) {
        self.sse(0x66, true, 0x6e, dst.0, Rm::Reg(src.0));
    }

    /// `movq dst64, src` (XMM bits to GPR).
    pub const fn movq_rx(&mut self, dst: Gpr, src: Xmm) {
        self.sse(0x66, true, 0x7e, src.0, Rm::Reg(dst.0));
    }

    /// `movd dst, src32`.
    pub const fn movd_xr(&mut self, dst: Xmm, src: Gpr) {
        self.sse(0x66, false, 0x6e, dst.0, Rm::Reg(src.0));
    }

    /// `movd dst32, src`.
    pub const fn movd_rx(&mut self, dst: Gpr, src: Xmm) {
        self.sse(0x66, false, 0x7e, src.0, Rm::Reg(dst.0));
    }

    /// `opsd dst, src` (`addsd`, `subsd`, `mulsd`, `divsd`, `sqrtsd`, `minsd`, `maxsd`).
    pub const fn sse_rr(&mut self, op: SseOp, dst: Xmm, src: Xmm) {
        self.sse(0xf2, false, op as u8, dst.0, Rm::Reg(src.0));
    }

    /// `opsd dst, qword [mem]`.
    pub const fn sse_rm(&mut self, op: SseOp, dst: Xmm, mem: Mem) {
        self.sse(0xf2, false, op as u8, dst.0, Rm::Mem(mem));
    }

    /// `oppd dst, src` (`andpd`, `andnpd`, `orpd`, `xorpd`, `unpcklpd`, `unpckhpd`, `sqrtpd`,
    /// `divpd`).
    pub const fn pd_rr(&mut self, op: PdOp, dst: Xmm, src: Xmm) {
        self.sse(0x66, false, op as u8, dst.0, Rm::Reg(src.0));
    }

    /// `oppd dst, xmmword [mem]` (the memory operand must be 16-byte aligned).
    pub const fn pd_rm(&mut self, op: PdOp, dst: Xmm, mem: Mem) {
        self.sse(0x66, false, op as u8, dst.0, Rm::Mem(mem));
    }

    /// `pshufd dst, src, imm8` (SSE2): each two-bit selector picks a dword from `src`.
    pub const fn pshufd_rr(&mut self, dst: Xmm, src: Xmm, lanes: u8) {
        self.rm_op_imm8(0x66, false, &[0x0f, 0x70], dst.0, Rm::Reg(src.0), lanes);
    }

    /// `xorps dst, src` (the shortest way to zero an XMM register).
    pub const fn xorps_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(0, false, 0x57, dst.0, Rm::Reg(src.0));
    }

    /// `ucomisd a, b` (quiet compare; see [`fp_branch`]).
    pub const fn ucomisd_rr(&mut self, a: Xmm, b: Xmm) {
        self.sse(0x66, false, 0x2e, a.0, Rm::Reg(b.0));
    }

    /// `ucomisd a, qword [mem]`.
    pub const fn ucomisd_rm(&mut self, a: Xmm, mem: Mem) {
        self.sse(0x66, false, 0x2e, a.0, Rm::Mem(mem));
    }

    /// `comisd a, b` (signalling compare).
    pub const fn comisd_rr(&mut self, a: Xmm, b: Xmm) {
        self.sse(0x66, false, 0x2f, a.0, Rm::Reg(b.0));
    }

    /// `comisd a, qword [mem]`.
    pub const fn comisd_rm(&mut self, a: Xmm, mem: Mem) {
        self.sse(0x66, false, 0x2f, a.0, Rm::Mem(mem));
    }

    /// `cvtsi2sd dst, src32/src64`.
    pub const fn cvtsi2sd_rr(&mut self, w: Width, dst: Xmm, src: Gpr) {
        self.sse(0xf2, w.rex_w(), 0x2a, dst.0, Rm::Reg(src.0));
    }

    /// `cvtsi2sd dst, dword/qword [mem]`.
    pub const fn cvtsi2sd_rm(&mut self, w: Width, dst: Xmm, mem: Mem) {
        self.sse(0xf2, w.rex_w(), 0x2a, dst.0, Rm::Mem(mem));
    }

    /// `cvttsd2si dst, src` (truncating; out of range gives the "integer indefinite" value).
    pub const fn cvttsd2si_rr(&mut self, w: Width, dst: Gpr, src: Xmm) {
        self.sse(0xf2, w.rex_w(), 0x2c, dst.0, Rm::Reg(src.0));
    }

    /// `cvttsd2si dst, qword [mem]`.
    pub const fn cvttsd2si_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        self.sse(0xf2, w.rex_w(), 0x2c, dst.0, Rm::Mem(mem));
    }

    /// `cvtsd2si dst, src` (rounding by `MXCSR`, round-to-nearest-even by default).
    pub const fn cvtsd2si_rr(&mut self, w: Width, dst: Gpr, src: Xmm) {
        self.sse(0xf2, w.rex_w(), 0x2d, dst.0, Rm::Reg(src.0));
    }

    /// `cvtsd2si dst, qword [mem]`.
    pub const fn cvtsd2si_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        self.sse(0xf2, w.rex_w(), 0x2d, dst.0, Rm::Mem(mem));
    }

    /// `roundsd dst, src, imm8` (SSE4.1; `imm` is a [`Round`] value or any raw immediate).
    pub const fn roundsd_rr(&mut self, _: Sse41, dst: Xmm, src: Xmm, imm: u8) {
        self.rm_op_imm8(0x66, false, &[0x0f, 0x3a, 0x0b], dst.0, Rm::Reg(src.0), imm);
    }

    /// `vfmsub231sd dst, a, b` (FMA3): `dst = a * b - dst`, rounded once.
    pub const fn vfmsub231sd_rrr(&mut self, _: Fma, dst: Xmm, a: Xmm, b: Xmm) {
        self.vex_0f38_rrr(Width::W64, 1, 0xbb, dst.0, a.0, b.0);
    }

    /// `roundsd dst, qword [mem], imm8` (SSE4.1).
    pub const fn roundsd_rm(&mut self, _: Sse41, dst: Xmm, mem: Mem, imm: u8) {
        self.rm_op_imm8(0x66, false, &[0x0f, 0x3a, 0x0b], dst.0, Rm::Mem(mem), imm);
    }

    // ---------------------------------------------------------------------------------------
    // SSE scalar single.

    /// `movss dst, src` (merges into the low lane; see [`Emitter::movaps_rr`] for a full copy).
    pub const fn movss_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(0xf3, false, 0x10, dst.0, Rm::Reg(src.0));
    }

    /// `movss dst, dword [mem]` (zeroes the upper lanes).
    pub const fn movss_rm(&mut self, dst: Xmm, mem: Mem) {
        self.sse(0xf3, false, 0x10, dst.0, Rm::Mem(mem));
    }

    /// `movss dword [mem], src`.
    pub const fn movss_mr(&mut self, mem: Mem, src: Xmm) {
        self.sse(0xf3, false, 0x11, src.0, Rm::Mem(mem));
    }

    /// `opss dst, src` (`addss`, `subss`, `mulss`, `divss`, `sqrtss`, `minss`, `maxss`).
    pub const fn ss_rr(&mut self, op: SseOp, dst: Xmm, src: Xmm) {
        self.sse(0xf3, false, op as u8, dst.0, Rm::Reg(src.0));
    }

    /// `opss dst, dword [mem]`.
    pub const fn ss_rm(&mut self, op: SseOp, dst: Xmm, mem: Mem) {
        self.sse(0xf3, false, op as u8, dst.0, Rm::Mem(mem));
    }

    /// `opps dst, src` (`andps`, `andnps`, `orps`, `xorps`).
    pub const fn ps_rr(&mut self, op: PsOp, dst: Xmm, src: Xmm) {
        self.sse(0, false, op as u8, dst.0, Rm::Reg(src.0));
    }

    /// `opps dst, xmmword [mem]` (the memory operand must be 16-byte aligned).
    pub const fn ps_rm(&mut self, op: PsOp, dst: Xmm, mem: Mem) {
        self.sse(0, false, op as u8, dst.0, Rm::Mem(mem));
    }

    /// `ucomiss a, b` (quiet compare; see [`fp_branch`]).
    pub const fn ucomiss_rr(&mut self, a: Xmm, b: Xmm) {
        self.sse(0, false, 0x2e, a.0, Rm::Reg(b.0));
    }

    /// `ucomiss a, dword [mem]`.
    pub const fn ucomiss_rm(&mut self, a: Xmm, mem: Mem) {
        self.sse(0, false, 0x2e, a.0, Rm::Mem(mem));
    }

    /// `comiss a, b` (signalling compare).
    pub const fn comiss_rr(&mut self, a: Xmm, b: Xmm) {
        self.sse(0, false, 0x2f, a.0, Rm::Reg(b.0));
    }

    /// `cvtss2sd dst, src` (widening; exact).
    pub const fn cvtss2sd_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(0xf3, false, 0x5a, dst.0, Rm::Reg(src.0));
    }

    /// `cvtsd2ss dst, src` (narrowing; rounding by `MXCSR`).
    pub const fn cvtsd2ss_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(0xf2, false, 0x5a, dst.0, Rm::Reg(src.0));
    }

    /// `cvtsi2ss dst, src32/src64`.
    pub const fn cvtsi2ss_rr(&mut self, w: Width, dst: Xmm, src: Gpr) {
        self.sse(0xf3, w.rex_w(), 0x2a, dst.0, Rm::Reg(src.0));
    }

    /// `cvtsi2ss dst, dword/qword [mem]`.
    pub const fn cvtsi2ss_rm(&mut self, w: Width, dst: Xmm, mem: Mem) {
        self.sse(0xf3, w.rex_w(), 0x2a, dst.0, Rm::Mem(mem));
    }

    /// `cvttss2si dst, src` (truncating; out of range gives the "integer indefinite" value).
    pub const fn cvttss2si_rr(&mut self, w: Width, dst: Gpr, src: Xmm) {
        self.sse(0xf3, w.rex_w(), 0x2c, dst.0, Rm::Reg(src.0));
    }

    /// `cvttss2si dst, dword [mem]`.
    pub const fn cvttss2si_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        self.sse(0xf3, w.rex_w(), 0x2c, dst.0, Rm::Mem(mem));
    }

    /// `cvtss2si dst, src` (rounding by `MXCSR`, round-to-nearest-even by default).
    pub const fn cvtss2si_rr(&mut self, w: Width, dst: Gpr, src: Xmm) {
        self.sse(0xf3, w.rex_w(), 0x2d, dst.0, Rm::Reg(src.0));
    }

    /// `cvtss2si dst, dword [mem]`.
    pub const fn cvtss2si_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        self.sse(0xf3, w.rex_w(), 0x2d, dst.0, Rm::Mem(mem));
    }

    /// `roundss dst, src, imm8` (SSE4.1; `imm` is a [`Round`] value or any raw immediate).
    pub const fn roundss_rr(&mut self, _: Sse41, dst: Xmm, src: Xmm, imm: u8) {
        self.rm_op_imm8(0x66, false, &[0x0f, 0x3a, 0x0a], dst.0, Rm::Reg(src.0), imm);
    }

    /// `roundss dst, dword [mem], imm8` (SSE4.1).
    pub const fn roundss_rm(&mut self, _: Sse41, dst: Xmm, mem: Mem, imm: u8) {
        self.rm_op_imm8(0x66, false, &[0x0f, 0x3a, 0x0a], dst.0, Rm::Mem(mem), imm);
    }
}

/// The kind and displacement field of a relative branch.
struct BranchField {
    field: usize,
    wide: bool,
}

/// Decodes the relative branch starting at `code[at]`.
fn branch_field(code: &[u8], at: usize) -> Result<BranchField, PatchError> {
    let Some(&first) = code.get(at) else {
        return Err(PatchError::OutOfBounds);
    };
    let branch = match first {
        0xe8 | 0xe9 => BranchField {
            field: at + 1,
            wide: true,
        },
        0xeb | 0x70..=0x7f => BranchField {
            field: at + 1,
            wide: false,
        },
        0x0f => match code.get(at + 1) {
            Some(0x80..=0x8f) => BranchField {
                field: at + 2,
                wide: true,
            },
            Some(_) => return Err(PatchError::NotBranch),
            None => return Err(PatchError::OutOfBounds),
        },
        _ => return Err(PatchError::NotBranch),
    };
    let size = if branch.wide { 4 } else { 1 };
    if branch.field + size > code.len() {
        return Err(PatchError::OutOfBounds);
    }
    Ok(branch)
}

/// The absolute target of the relative `jmp`, `jcc` or `call` at `code[at]`, where `code[0]`
/// executes at `origin`.
pub fn branch_target(code: &[u8], origin: u64, at: usize) -> Result<u64, PatchError> {
    let branch = branch_field(code, at)?;
    let (rel, end) = if branch.wide {
        let mut bytes = [0; 4];
        bytes.copy_from_slice(&code[branch.field..branch.field + 4]);
        (i64::from(i32::from_le_bytes(bytes)), branch.field + 4)
    } else {
        (i64::from(code[branch.field] as i8), branch.field + 1)
    };
    Ok(origin.wrapping_add(end as u64).wrapping_add(rel as u64))
}

/// Retargets the relative `jmp`, `jcc` or `call` at `code[at]` to `target`, where `code[0]`
/// executes at `origin`.
///
/// Used for trace linking and exit patching: a `rel32` branch reaches ±2 GiB, a `rel8`
/// branch ±127 bytes; a target outside the branch's range leaves the code unchanged and
/// returns [`PatchError::OutOfRange`].
pub fn retarget(code: &mut [u8], origin: u64, at: usize, target: u64) -> Result<(), PatchError> {
    let branch = branch_field(code, at)?;
    let size = if branch.wide { 4 } else { 1 };
    let end = origin.wrapping_add((branch.field + size) as u64);
    let rel = distance(end, target);
    if branch.wide {
        let Ok(rel) = i32::try_from(rel) else {
            return Err(PatchError::OutOfRange);
        };
        code[branch.field..branch.field + 4].copy_from_slice(&rel.to_le_bytes());
    } else {
        let Ok(rel) = i8::try_from(rel) else {
            return Err(PatchError::OutOfRange);
        };
        code[branch.field] = rel.cast_unsigned();
    }
    Ok(())
}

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
//! [`forms`] exposes the complete targeted 64-bit instruction forms, including SSE/SSE2,
//! SSE4.1, AVX, FMA3, BMI1/2, POPCNT and LZCNT. These are statically specialized, with
//! no instruction-table lookup or allocation. The methods below select among those same
//! forms for the JIT (including shortest immediate and displacement choices).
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

mod codec;
pub use codec::{Address, ByteReg, Cr, Dr, HighByteWithRex, Mm, Moffs, RegMem, Sreg, Ymm};
#[rustfmt::skip]
pub mod forms;
#[cfg(test)]
#[rustfmt::skip]
mod oracle;

mod decode;
mod features;
pub use decode::{
    DecodedMemory, DecodedRegister, Instruction, Operand, decode, instruction, relative_target,
};
pub use features::{Avx, Bmi1, Bmi2, CpuFeatures, Fma, Lzcnt, Popcnt, Sse41};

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
    address: Address,
    base: Base,
    index: Option<(Gpr, Scale)>,
    disp: i32,
}

impl Mem {
    /// `[base + disp]`; any register can be the base (`rsp`/`r12` get a SIB byte, `rbp`/`r13`
    /// a displacement byte even when `disp` is 0).
    pub const fn base(base: Gpr, disp: i32) -> Self {
        Self {
            address: Address::DEFAULT,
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
            address: Address::DEFAULT,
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
            address: Address::DEFAULT,
            base: Base::Absolute,
            index: Some((index, scale)),
            disp,
        })
    }

    /// The absolute address `[disp32]` (sign-extended to 64 bits, so within the low 2 GiB or
    /// the top 2 GiB of the address space).
    pub const fn absolute(disp: i32) -> Self {
        Self {
            address: Address::DEFAULT,
            base: Base::Absolute,
            index: None,
            disp,
        }
    }

    /// `[rip + disp]`, relative to the end of the instruction (see [`Emitter::rip`]).
    pub const fn rip(disp: i32) -> Self {
        Self {
            address: Address::DEFAULT,
            base: Base::Rip,
            index: None,
            disp,
        }
    }

    /// Use 32-bit effective-address arithmetic (including EIP instead of RIP for a relative address).
    pub const fn addr32(mut self) -> Self {
        self.address = self.address.addr32();
        self
    }

    /// Select a segment override (for example, `FS` for a TLS access).
    pub const fn segment(mut self, segment: Sreg) -> Self {
        self.address = self.address.segment(segment);
        self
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
    #[inline]
    const fn new() -> Self {
        Self {
            bytes: [0; 16],
            len: 0,
        }
    }

    #[inline]
    const fn byte(&mut self, byte: u8) {
        self.bytes[self.len] = byte;
        self.len += 1;
    }

    // Prefix, opcode and immediate lengths are constants at the generated form callsite.
    // Inlining makes a 32-bit displacement a single unaligned word store.
    #[inline(always)]
    const fn bytes(&mut self, bytes: &[u8]) {
        let tail = self.bytes.split_at_mut(self.len).1;
        tail.split_at_mut(bytes.len()).0.copy_from_slice(bytes);
        self.len += bytes.len();
    }

    #[inline(always)]
    const fn i32(&mut self, value: i32) {
        self.bytes(&value.to_le_bytes());
    }

    #[inline]
    const fn i8(&mut self, value: i8) {
        self.byte(value as u8);
    }
}

/// Whether `value` fits a sign-extended 8-bit immediate or displacement.
#[inline]
const fn fits_i8(value: i64) -> bool {
    value as i8 as i64 == value
}

/// Whether `value` fits a sign-extended 32-bit immediate or displacement.
#[inline]
const fn fits_i32(value: i64) -> bool {
    value as i32 as i64 == value
}

/// The signed distance from `from` to `to` as a 64-bit two's-complement value.
#[inline]
const fn distance(from: u64, to: u64) -> i64 {
    to.wrapping_sub(from) as i64
}

// The width and opcode are selected statically at most lowering sites. Keep the
// selection here rather than duplicating REX/prefix knowledge in the JIT.
macro_rules! width {
    ($e:expr, $w:expr, $r32:ident, $r64:ident, $($arg:expr),+) => {
        match $w {
            Width::W32 => forms::$r32($e, $($arg),+),
            Width::W64 => forms::$r64($e, $($arg),+),
        }
    };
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
    #[inline]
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
    #[inline]
    pub const fn pos(&self) -> usize {
        self.pos
    }

    /// The execution address of [`Emitter::pos`]: the end of the next instruction emitted.
    #[inline]
    pub const fn addr(&self) -> u64 {
        self.addr_of(self.pos)
    }

    /// The execution address of buffer offset `pos`.
    #[inline]
    pub const fn addr_of(&self, pos: usize) -> u64 {
        self.origin.wrapping_add(pos as u64)
    }

    /// Whether an instruction has failed to fit (see [`EmitError::Full`]).
    #[inline]
    pub const fn is_full(&self) -> bool {
        self.full
    }

    /// The code emitted so far, `buf[pos..]`.
    pub fn code(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// Ends emission, returning the start offset of the code or [`EmitError::Full`].
    #[inline]
    pub const fn finish(self) -> Result<usize, EmitError> {
        if self.full {
            Err(EmitError::Full)
        } else {
            Ok(self.pos)
        }
    }

    #[inline(always)]
    const fn put(&mut self, insn: &Insn) {
        if self.full || insn.len > self.pos {
            self.full = true;
            return;
        }
        let start = self.pos - insn.len;
        let dst = self.buf.split_at_mut(self.pos).0.split_at_mut(start).1;
        let src = insn.bytes.split_at(insn.len).0;
        // An instruction fits in 15 bytes. Two possibly overlapping, unaligned stores
        // copy it exactly, without writing beyond the cursor or calling variable-size
        // memcpy for every ModRM displacement or optional REX prefix.
        if src.len() >= 8 {
            *dst.first_chunk_mut::<8>().unwrap() = *src.first_chunk::<8>().unwrap();
            *dst.last_chunk_mut::<8>().unwrap() = *src.last_chunk::<8>().unwrap();
        } else if src.len() >= 4 {
            *dst.first_chunk_mut::<4>().unwrap() = *src.first_chunk::<4>().unwrap();
            *dst.last_chunk_mut::<4>().unwrap() = *src.last_chunk::<4>().unwrap();
        } else if src.len() >= 2 {
            *dst.first_chunk_mut::<2>().unwrap() = *src.first_chunk::<2>().unwrap();
            *dst.last_chunk_mut::<2>().unwrap() = *src.last_chunk::<2>().unwrap();
        } else if !src.is_empty() {
            dst[0] = src[0];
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

    #[inline]
    const fn alu_store(&mut self, op: Alu, w: Width, rm: RegMem<Gpr>, src: Gpr) {
        match op {
            Alu::Add => width!(self, w, add_rm32_r32, add_rm64_r64, rm, src),
            Alu::Or => width!(self, w, or_rm32_r32, or_rm64_r64, rm, src),
            Alu::Adc => width!(self, w, adc_rm32_r32, adc_rm64_r64, rm, src),
            Alu::Sbb => width!(self, w, sbb_rm32_r32, sbb_rm64_r64, rm, src),
            Alu::And => width!(self, w, and_rm32_r32, and_rm64_r64, rm, src),
            Alu::Sub => width!(self, w, sub_rm32_r32, sub_rm64_r64, rm, src),
            Alu::Xor => width!(self, w, xor_rm32_r32, xor_rm64_r64, rm, src),
            Alu::Cmp => width!(self, w, cmp_rm32_r32, cmp_rm64_r64, rm, src),
        }
    }

    #[inline]
    const fn alu_load(&mut self, op: Alu, w: Width, dst: Gpr, rm: RegMem<Gpr>) {
        match op {
            Alu::Add => width!(self, w, add_r32_rm32, add_r64_rm64, dst, rm),
            Alu::Or => width!(self, w, or_r32_rm32, or_r64_rm64, dst, rm),
            Alu::Adc => width!(self, w, adc_r32_rm32, adc_r64_rm64, dst, rm),
            Alu::Sbb => width!(self, w, sbb_r32_rm32, sbb_r64_rm64, dst, rm),
            Alu::And => width!(self, w, and_r32_rm32, and_r64_rm64, dst, rm),
            Alu::Sub => width!(self, w, sub_r32_rm32, sub_r64_rm64, dst, rm),
            Alu::Xor => width!(self, w, xor_r32_rm32, xor_r64_rm64, dst, rm),
            Alu::Cmp => width!(self, w, cmp_r32_rm32, cmp_r64_rm64, dst, rm),
        }
    }

    #[inline]
    const fn alu_small(&mut self, op: Alu, w: Width, rm: RegMem<Gpr>, imm: i8) {
        match op {
            Alu::Add => width!(self, w, add_rm32_imm8, add_rm64_imm8, rm, imm),
            Alu::Or => width!(self, w, or_rm32_imm8, or_rm64_imm8, rm, imm),
            Alu::Adc => width!(self, w, adc_rm32_imm8, adc_rm64_imm8, rm, imm),
            Alu::Sbb => width!(self, w, sbb_rm32_imm8, sbb_rm64_imm8, rm, imm),
            Alu::And => width!(self, w, and_rm32_imm8, and_rm64_imm8, rm, imm),
            Alu::Sub => width!(self, w, sub_rm32_imm8, sub_rm64_imm8, rm, imm),
            Alu::Xor => width!(self, w, xor_rm32_imm8, xor_rm64_imm8, rm, imm),
            Alu::Cmp => width!(self, w, cmp_rm32_imm8, cmp_rm64_imm8, rm, imm),
        }
    }

    #[inline]
    const fn alu_large(&mut self, op: Alu, w: Width, rm: RegMem<Gpr>, imm: i32) {
        match op {
            Alu::Add => width!(self, w, add_rm32_imm32, add_rm64_imm32, rm, imm as _),
            Alu::Or => width!(self, w, or_rm32_imm32, or_rm64_imm32, rm, imm as _),
            Alu::Adc => width!(self, w, adc_rm32_imm32, adc_rm64_imm32, rm, imm as _),
            Alu::Sbb => width!(self, w, sbb_rm32_imm32, sbb_rm64_imm32, rm, imm as _),
            Alu::And => width!(self, w, and_rm32_imm32, and_rm64_imm32, rm, imm as _),
            Alu::Sub => width!(self, w, sub_rm32_imm32, sub_rm64_imm32, rm, imm as _),
            Alu::Xor => width!(self, w, xor_rm32_imm32, xor_rm64_imm32, rm, imm as _),
            Alu::Cmp => width!(self, w, cmp_rm32_imm32, cmp_rm64_imm32, rm, imm as _),
        }
    }

    #[inline]
    const fn alu_acc(&mut self, op: Alu, w: Width, imm: i32) {
        match op {
            Alu::Add => width!(self, w, add_eax_imm32, add_rax_imm32, imm as _),
            Alu::Or => width!(self, w, or_eax_imm32, or_rax_imm32, imm as _),
            Alu::Adc => width!(self, w, adc_eax_imm32, adc_rax_imm32, imm as _),
            Alu::Sbb => width!(self, w, sbb_eax_imm32, sbb_rax_imm32, imm as _),
            Alu::And => width!(self, w, and_eax_imm32, and_rax_imm32, imm as _),
            Alu::Sub => width!(self, w, sub_eax_imm32, sub_rax_imm32, imm as _),
            Alu::Xor => width!(self, w, xor_eax_imm32, xor_rax_imm32, imm as _),
            Alu::Cmp => width!(self, w, cmp_eax_imm32, cmp_rax_imm32, imm as _),
        }
    }

    #[inline]
    const fn cmov(&mut self, cc: Cond, w: Width, dst: Gpr, rm: RegMem<Gpr>) {
        match cc {
            Cond::O => width!(self, w, cmovo_r32_rm32, cmovo_r64_rm64, dst, rm),
            Cond::No => width!(self, w, cmovno_r32_rm32, cmovno_r64_rm64, dst, rm),
            Cond::B => width!(self, w, cmovb_r32_rm32, cmovb_r64_rm64, dst, rm),
            Cond::Ae => width!(self, w, cmovae_r32_rm32, cmovae_r64_rm64, dst, rm),
            Cond::E => width!(self, w, cmove_r32_rm32, cmove_r64_rm64, dst, rm),
            Cond::Ne => width!(self, w, cmovne_r32_rm32, cmovne_r64_rm64, dst, rm),
            Cond::Be => width!(self, w, cmovbe_r32_rm32, cmovbe_r64_rm64, dst, rm),
            Cond::A => width!(self, w, cmova_r32_rm32, cmova_r64_rm64, dst, rm),
            Cond::S => width!(self, w, cmovs_r32_rm32, cmovs_r64_rm64, dst, rm),
            Cond::Ns => width!(self, w, cmovns_r32_rm32, cmovns_r64_rm64, dst, rm),
            Cond::P => width!(self, w, cmovp_r32_rm32, cmovp_r64_rm64, dst, rm),
            Cond::Np => width!(self, w, cmovnp_r32_rm32, cmovnp_r64_rm64, dst, rm),
            Cond::L => width!(self, w, cmovl_r32_rm32, cmovl_r64_rm64, dst, rm),
            Cond::Ge => width!(self, w, cmovge_r32_rm32, cmovge_r64_rm64, dst, rm),
            Cond::Le => width!(self, w, cmovle_r32_rm32, cmovle_r64_rm64, dst, rm),
            Cond::G => width!(self, w, cmovg_r32_rm32, cmovg_r64_rm64, dst, rm),
        }
    }

    /// Emit a fixed-size short conditional branch with this signed displacement.
    #[inline]
    pub const fn jcc_rel8(&mut self, cc: Cond, rel: i8) {
        match cc {
            Cond::O => forms::jo_rel8_64(self, rel),
            Cond::No => forms::jno_rel8_64(self, rel),
            Cond::B => forms::jb_rel8_64(self, rel),
            Cond::Ae => forms::jae_rel8_64(self, rel),
            Cond::E => forms::je_rel8_64(self, rel),
            Cond::Ne => forms::jne_rel8_64(self, rel),
            Cond::Be => forms::jbe_rel8_64(self, rel),
            Cond::A => forms::ja_rel8_64(self, rel),
            Cond::S => forms::js_rel8_64(self, rel),
            Cond::Ns => forms::jns_rel8_64(self, rel),
            Cond::P => forms::jp_rel8_64(self, rel),
            Cond::Np => forms::jnp_rel8_64(self, rel),
            Cond::L => forms::jl_rel8_64(self, rel),
            Cond::Ge => forms::jge_rel8_64(self, rel),
            Cond::Le => forms::jle_rel8_64(self, rel),
            Cond::G => forms::jg_rel8_64(self, rel),
        }
    }

    /// Emit a fixed-size near conditional branch with this signed displacement.
    #[inline]
    pub const fn jcc_rel32(&mut self, cc: Cond, rel: i32) {
        match cc {
            Cond::O => forms::jo_rel32_64(self, rel),
            Cond::No => forms::jno_rel32_64(self, rel),
            Cond::B => forms::jb_rel32_64(self, rel),
            Cond::Ae => forms::jae_rel32_64(self, rel),
            Cond::E => forms::je_rel32_64(self, rel),
            Cond::Ne => forms::jne_rel32_64(self, rel),
            Cond::Be => forms::jbe_rel32_64(self, rel),
            Cond::A => forms::ja_rel32_64(self, rel),
            Cond::S => forms::js_rel32_64(self, rel),
            Cond::Ns => forms::jns_rel32_64(self, rel),
            Cond::P => forms::jp_rel32_64(self, rel),
            Cond::Np => forms::jnp_rel32_64(self, rel),
            Cond::L => forms::jl_rel32_64(self, rel),
            Cond::Ge => forms::jge_rel32_64(self, rel),
            Cond::Le => forms::jle_rel32_64(self, rel),
            Cond::G => forms::jg_rel32_64(self, rel),
        }
    }

    #[inline]
    const fn sse_op(&mut self, op: SseOp, dst: Xmm, rm: RegMem<Xmm>) {
        match op {
            SseOp::Sqrt => forms::sqrtsd_xmm_xmmm64(self, dst, rm),
            SseOp::Add => forms::addsd_xmm_xmmm64(self, dst, rm),
            SseOp::Mul => forms::mulsd_xmm_xmmm64(self, dst, rm),
            SseOp::Sub => forms::subsd_xmm_xmmm64(self, dst, rm),
            SseOp::Min => forms::minsd_xmm_xmmm64(self, dst, rm),
            SseOp::Div => forms::divsd_xmm_xmmm64(self, dst, rm),
            SseOp::Max => forms::maxsd_xmm_xmmm64(self, dst, rm),
        }
    }

    #[inline]
    const fn ss_op(&mut self, op: SseOp, dst: Xmm, rm: RegMem<Xmm>) {
        match op {
            SseOp::Sqrt => forms::sqrtss_xmm_xmmm32(self, dst, rm),
            SseOp::Add => forms::addss_xmm_xmmm32(self, dst, rm),
            SseOp::Mul => forms::mulss_xmm_xmmm32(self, dst, rm),
            SseOp::Sub => forms::subss_xmm_xmmm32(self, dst, rm),
            SseOp::Min => forms::minss_xmm_xmmm32(self, dst, rm),
            SseOp::Div => forms::divss_xmm_xmmm32(self, dst, rm),
            SseOp::Max => forms::maxss_xmm_xmmm32(self, dst, rm),
        }
    }

    #[inline]
    const fn pd_op(&mut self, op: PdOp, dst: Xmm, rm: RegMem<Xmm>) {
        match op {
            PdOp::Unpckl => forms::unpcklpd_xmm_xmmm128(self, dst, rm),
            PdOp::Unpckh => forms::unpckhpd_xmm_xmmm128(self, dst, rm),
            PdOp::Sqrt => forms::sqrtpd_xmm_xmmm128(self, dst, rm),
            PdOp::Div => forms::divpd_xmm_xmmm128(self, dst, rm),
            PdOp::And => forms::andpd_xmm_xmmm128(self, dst, rm),
            PdOp::Andn => forms::andnpd_xmm_xmmm128(self, dst, rm),
            PdOp::Or => forms::orpd_xmm_xmmm128(self, dst, rm),
            PdOp::Xor => forms::xorpd_xmm_xmmm128(self, dst, rm),
        }
    }

    #[inline]
    const fn ps_op(&mut self, op: PsOp, dst: Xmm, rm: RegMem<Xmm>) {
        match op {
            PsOp::And => forms::andps_xmm_xmmm128(self, dst, rm),
            PsOp::Andn => forms::andnps_xmm_xmmm128(self, dst, rm),
            PsOp::Or => forms::orps_xmm_xmmm128(self, dst, rm),
            PsOp::Xor => forms::xorps_xmm_xmmm128(self, dst, rm),
        }
    }

    // ---------------------------------------------------------------------------------------
    // Moves and constant loads.

    /// `mov dst, src`.
    #[inline]
    pub const fn mov_rr(&mut self, w: Width, dst: Gpr, src: Gpr) {
        width!(self, w, mov_rm32_r32, mov_rm64_r64, RegMem::Reg(dst), src);
    }

    /// `mov dst, [mem]`.
    #[inline]
    pub const fn mov_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        width!(self, w, mov_r32_rm32, mov_r64_rm64, dst, RegMem::Mem(mem));
    }

    /// `mov [mem], src`.
    #[inline]
    pub const fn mov_mr(&mut self, w: Width, mem: Mem, src: Gpr) {
        width!(self, w, mov_rm32_r32, mov_rm64_r64, RegMem::Mem(mem), src);
    }

    /// `mov [mem], imm32` (sign-extended for 64-bit stores).
    #[inline]
    pub const fn mov_mi(&mut self, w: Width, mem: Mem, imm: i32) {
        width!(
            self,
            w,
            mov_rm32_imm32,
            mov_rm64_imm32,
            RegMem::Mem(mem),
            imm as _
        );
    }

    /// `mov byte [mem], src8`.
    #[inline]
    pub const fn mov_mr8(&mut self, mem: Mem, src: Gpr) {
        let _ = forms::mov_rm8_r8(self, RegMem::Mem(mem), ByteReg::low(src));
    }

    /// `mov word [mem], src16`.
    #[inline]
    pub const fn mov_mr16(&mut self, mem: Mem, src: Gpr) {
        forms::mov_rm16_r16(self, RegMem::Mem(mem), src);
    }

    /// `mov byte [mem], imm8`.
    #[inline]
    pub const fn mov_mi8(&mut self, mem: Mem, imm: u8) {
        let _ = forms::mov_rm8_imm8(self, RegMem::Mem(mem), imm);
    }

    /// `mov word [mem], imm16`.
    #[inline]
    pub const fn mov_mi16(&mut self, mem: Mem, imm: u16) {
        forms::mov_rm16_imm16(self, RegMem::Mem(mem), imm);
    }

    /// `mov dst32, imm32` (`B8+r`), zero-extending into the 64-bit register.
    #[inline]
    pub const fn mov_ri32(&mut self, dst: Gpr, imm: u32) {
        forms::mov_r32_imm32(self, dst, imm);
    }

    /// `mov dst64, simm32` (`REX.W C7 /0`), sign-extending a 32-bit immediate.
    #[inline]
    pub const fn mov_ri_sx(&mut self, dst: Gpr, imm: i32) {
        forms::mov_rm64_imm32(self, RegMem::Reg(dst), imm);
    }

    /// `movabs dst, imm64` (`REX.W B8+r`, 10 bytes).
    #[inline]
    pub const fn mov_ri64(&mut self, dst: Gpr, imm: u64) {
        forms::mov_r64_imm64(self, dst, imm);
    }

    /// Loads the 64-bit constant `value` into `dst` with the shortest encoding.
    ///
    /// Zero becomes `xor dst32, dst32` unless `keep_flags` (it clobbers the flags, which a
    /// following `jcc` or `cmov` may still need); values up to `u32::MAX` use the
    /// zero-extending `mov r32, imm32`; values that are sign-extended 32-bit integers use
    /// `mov r64, simm32`; everything else uses `movabs`.
    #[inline]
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
    #[inline]
    pub const fn movzx_rr(&mut self, w: Width, dst: Gpr, ext: Ext, src: Gpr) {
        match ext {
            Ext::Byte => {
                let _ = width!(
                    self,
                    w,
                    movzx_r32_rm8,
                    movzx_r64_rm8,
                    dst,
                    RegMem::Reg(ByteReg::low(src))
                );
            }
            Ext::Word => width!(
                self,
                w,
                movzx_r32_rm16,
                movzx_r64_rm16,
                dst,
                RegMem::Reg(src)
            ),
        }
    }

    /// `movzx dst, byte/word [mem]`.
    #[inline]
    pub const fn movzx_rm(&mut self, w: Width, dst: Gpr, ext: Ext, mem: Mem) {
        match ext {
            Ext::Byte => {
                let _ = width!(self, w, movzx_r32_rm8, movzx_r64_rm8, dst, RegMem::Mem(mem));
            }
            Ext::Word => width!(
                self,
                w,
                movzx_r32_rm16,
                movzx_r64_rm16,
                dst,
                RegMem::Mem(mem)
            ),
        }
    }

    /// `movsx dst, src8/src16`.
    #[inline]
    pub const fn movsx_rr(&mut self, w: Width, dst: Gpr, ext: Ext, src: Gpr) {
        match ext {
            Ext::Byte => {
                let _ = width!(
                    self,
                    w,
                    movsx_r32_rm8,
                    movsx_r64_rm8,
                    dst,
                    RegMem::Reg(ByteReg::low(src))
                );
            }
            Ext::Word => width!(
                self,
                w,
                movsx_r32_rm16,
                movsx_r64_rm16,
                dst,
                RegMem::Reg(src)
            ),
        }
    }

    /// `movsx dst, byte/word [mem]`.
    #[inline]
    pub const fn movsx_rm(&mut self, w: Width, dst: Gpr, ext: Ext, mem: Mem) {
        match ext {
            Ext::Byte => {
                let _ = width!(self, w, movsx_r32_rm8, movsx_r64_rm8, dst, RegMem::Mem(mem));
            }
            Ext::Word => width!(
                self,
                w,
                movsx_r32_rm16,
                movsx_r64_rm16,
                dst,
                RegMem::Mem(mem)
            ),
        }
    }

    /// `movsxd dst64, src32`.
    #[inline]
    pub const fn movsxd_rr(&mut self, dst: Gpr, src: Gpr) {
        forms::movsxd_r64_rm32(self, dst, RegMem::Reg(src));
    }

    /// `movsxd dst64, dword [mem]`.
    #[inline]
    pub const fn movsxd_rm(&mut self, dst: Gpr, mem: Mem) {
        forms::movsxd_r64_rm32(self, dst, RegMem::Mem(mem));
    }

    /// `lea dst, [mem]`.
    #[inline]
    pub const fn lea(&mut self, w: Width, dst: Gpr, mem: Mem) {
        width!(self, w, lea_r32_m, lea_r64_m, dst, mem);
    }

    /// `xchg a, b` (`90+r` when exactly one operand is the accumulator).
    ///
    /// `xchg rax, rax` is the one-byte `nop`; `xchg eax, eax` must use `87 /r` because it
    /// zero-extends `rax`.
    #[inline]
    pub const fn xchg_rr(&mut self, w: Width, a: Gpr, b: Gpr) {
        let a_acc = a.same(Gpr::RAX);
        let b_acc = b.same(Gpr::RAX);
        if a_acc != b_acc {
            let other = if a_acc { b } else { a };
            width!(self, w, xchg_r32_eax, xchg_r64_rax, other);
        } else if a_acc && w.rex_w() {
            forms::nopd(self);
        } else {
            width!(self, w, xchg_rm32_r32, xchg_rm64_r64, RegMem::Reg(b), a);
        }
    }

    /// `push src` (64-bit).
    #[inline]
    pub const fn push_r(&mut self, src: Gpr) {
        forms::push_r64(self, src);
    }

    /// `pop dst` (64-bit).
    #[inline]
    pub const fn pop_r(&mut self, dst: Gpr) {
        forms::pop_r64(self, dst);
    }

    /// `push simm` with the shortest encoding (`6A ib` or `68 id`).
    #[inline]
    pub const fn push_imm(&mut self, imm: i32) {
        if fits_i8(imm as i64) {
            forms::pushq_imm8(self, imm as i8);
        } else {
            self.push_i32(imm);
        }
    }

    /// `push simm32` always in the 5-byte `68 id` form (fixed-size exit stubs).
    #[inline]
    pub const fn push_i32(&mut self, imm: i32) {
        forms::pushq_imm32(self, imm);
    }

    // ---------------------------------------------------------------------------------------
    // Integer arithmetic and logic.

    /// `op dst, src` for the ALU group (`add`, `or`, `adc`, `sbb`, `and`, `sub`, `xor`, `cmp`).
    #[inline]
    pub const fn alu_rr(&mut self, op: Alu, w: Width, dst: Gpr, src: Gpr) {
        self.alu_store(op, w, RegMem::Reg(dst), src);
    }

    /// `op dst, [mem]`.
    #[inline]
    pub const fn alu_rm(&mut self, op: Alu, w: Width, dst: Gpr, mem: Mem) {
        self.alu_load(op, w, dst, RegMem::Mem(mem));
    }

    /// `op [mem], src`.
    #[inline]
    pub const fn alu_mr(&mut self, op: Alu, w: Width, mem: Mem, src: Gpr) {
        self.alu_store(op, w, RegMem::Mem(mem), src);
    }

    /// `op dst, simm32` with the shortest encoding (`83 /n ib`, the accumulator form, or
    /// `81 /n id`).
    #[inline]
    pub const fn alu_ri(&mut self, op: Alu, w: Width, dst: Gpr, imm: i32) {
        if fits_i8(imm as i64) {
            self.alu_small(op, w, RegMem::Reg(dst), imm as i8);
        } else if dst.same(Gpr::RAX) {
            self.alu_acc(op, w, imm);
        } else {
            self.alu_large(op, w, RegMem::Reg(dst), imm);
        }
    }

    /// `op [mem], simm32` with the shortest encoding (`83 /n ib` or `81 /n id`).
    #[inline]
    pub const fn alu_mi(&mut self, op: Alu, w: Width, mem: Mem, imm: i32) {
        if fits_i8(imm as i64) {
            self.alu_small(op, w, RegMem::Mem(mem), imm as i8);
        } else {
            self.alu_large(op, w, RegMem::Mem(mem), imm);
        }
    }

    /// `op byte [mem], imm8` (`80 /n ib`).
    #[inline]
    pub const fn alu_mi8(&mut self, op: Alu, mem: Mem, imm: u8) {
        match op {
            Alu::Add => {
                let _ = forms::add_rm8_imm8(self, RegMem::Mem(mem), imm);
            }
            Alu::Or => {
                let _ = forms::or_rm8_imm8(self, RegMem::Mem(mem), imm);
            }
            Alu::Adc => {
                let _ = forms::adc_rm8_imm8(self, RegMem::Mem(mem), imm);
            }
            Alu::Sbb => {
                let _ = forms::sbb_rm8_imm8(self, RegMem::Mem(mem), imm);
            }
            Alu::And => {
                let _ = forms::and_rm8_imm8(self, RegMem::Mem(mem), imm);
            }
            Alu::Sub => {
                let _ = forms::sub_rm8_imm8(self, RegMem::Mem(mem), imm);
            }
            Alu::Xor => {
                let _ = forms::xor_rm8_imm8(self, RegMem::Mem(mem), imm);
            }
            Alu::Cmp => {
                let _ = forms::cmp_rm8_imm8(self, RegMem::Mem(mem), imm);
            }
        }
    }

    /// `test a, b`.
    #[inline]
    pub const fn test_rr(&mut self, w: Width, a: Gpr, b: Gpr) {
        width!(self, w, test_rm32_r32, test_rm64_r64, RegMem::Reg(a), b);
    }

    /// `test [mem], src`.
    #[inline]
    pub const fn test_mr(&mut self, w: Width, mem: Mem, src: Gpr) {
        width!(self, w, test_rm32_r32, test_rm64_r64, RegMem::Mem(mem), src);
    }

    /// `test reg, simm32` (`A9 id` for the accumulator, else `F7 /0 id`).
    #[inline]
    pub const fn test_ri(&mut self, w: Width, reg: Gpr, imm: i32) {
        if reg.same(Gpr::RAX) {
            width!(self, w, test_eax_imm32, test_rax_imm32, imm as _);
        } else {
            width!(
                self,
                w,
                test_rm32_imm32,
                test_rm64_imm32,
                RegMem::Reg(reg),
                imm as _
            );
        }
    }

    /// `test [mem], simm32` (`F7 /0 id`).
    #[inline]
    pub const fn test_mi(&mut self, w: Width, mem: Mem, imm: i32) {
        width!(
            self,
            w,
            test_rm32_imm32,
            test_rm64_imm32,
            RegMem::Mem(mem),
            imm as _
        );
    }

    /// `test byte [mem], imm8` (`F6 /0 ib`).
    #[inline]
    pub const fn test_mi8(&mut self, mem: Mem, imm: u8) {
        let _ = forms::test_rm8_imm8(self, RegMem::Mem(mem), imm);
    }

    /// `not reg`.
    #[inline]
    pub const fn not_r(&mut self, w: Width, reg: Gpr) {
        width!(self, w, not_rm32, not_rm64, RegMem::Reg(reg));
    }

    /// `neg reg`.
    #[inline]
    pub const fn neg_r(&mut self, w: Width, reg: Gpr) {
        width!(self, w, neg_rm32, neg_rm64, RegMem::Reg(reg));
    }

    /// Reverse the bytes of a 32- or 64-bit register with `bswap`.
    #[inline]
    pub const fn bswap(&mut self, w: Width, reg: Gpr) {
        width!(self, w, bswap_r32, bswap_r64, reg);
    }

    /// Reverse the low two bytes with `ror reg16, 8`, leaving the other bytes alone.
    #[inline]
    pub const fn bswap16(&mut self, reg: Gpr) {
        forms::ror_rm16_imm8(self, RegMem::Reg(reg), 8);
    }

    /// `mul src`: unsigned `rdx:rax = rax * src`.
    #[inline]
    pub const fn mul_r(&mut self, w: Width, src: Gpr) {
        width!(self, w, mul_rm32, mul_rm64, RegMem::Reg(src));
    }

    /// `div src`: unsigned `rax = rdx:rax / src`, `rdx = remainder`.
    #[inline]
    pub const fn div_r(&mut self, w: Width, src: Gpr) {
        width!(self, w, div_rm32, div_rm64, RegMem::Reg(src));
    }

    /// `idiv src`: signed `rax = rdx:rax / src` (truncating), `rdx = remainder`.
    #[inline]
    pub const fn idiv_r(&mut self, w: Width, src: Gpr) {
        width!(self, w, idiv_rm32, idiv_rm64, RegMem::Reg(src));
    }

    /// `cqo`: sign-extends `rax` into `rdx:rax`.
    #[inline]
    pub const fn cqo(&mut self) {
        forms::cqo(self);
    }

    /// `cdq`: sign-extends `eax` into `edx:eax`.
    #[inline]
    pub const fn cdq(&mut self) {
        forms::cdq(self);
    }

    /// `imul dst, src` (two-operand, truncating; `OF` reports overflow).
    #[inline]
    pub const fn imul_rr(&mut self, w: Width, dst: Gpr, src: Gpr) {
        width!(self, w, imul_r32_rm32, imul_r64_rm64, dst, RegMem::Reg(src));
    }

    /// `imul dst, [mem]`.
    #[inline]
    pub const fn imul_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        width!(self, w, imul_r32_rm32, imul_r64_rm64, dst, RegMem::Mem(mem));
    }

    /// `imul dst, src, simm32` (`6B /r ib` or `69 /r id`).
    #[inline]
    pub const fn imul_rri(&mut self, w: Width, dst: Gpr, src: Gpr, imm: i32) {
        self.imul_imm(w, dst, RegMem::Reg(src), imm);
    }

    /// `imul dst, [mem], simm32`.
    #[inline]
    pub const fn imul_rmi(&mut self, w: Width, dst: Gpr, mem: Mem, imm: i32) {
        self.imul_imm(w, dst, RegMem::Mem(mem), imm);
    }

    #[inline]
    const fn imul_imm(&mut self, w: Width, dst: Gpr, rm: RegMem<Gpr>, imm: i32) {
        if fits_i8(imm as i64) {
            width!(
                self,
                w,
                imul_r32_rm32_imm8,
                imul_r64_rm64_imm8,
                dst,
                rm,
                imm as i8
            );
        } else {
            width!(
                self,
                w,
                imul_r32_rm32_imm32,
                imul_r64_rm64_imm32,
                dst,
                rm,
                imm as _
            );
        }
    }

    /// `op reg, 1` (`D1 /n`).
    #[inline]
    pub const fn shift_r1(&mut self, op: Shift, w: Width, reg: Gpr) {
        match op {
            Shift::Rol => width!(self, w, rol_rm32_1, rol_rm64_1, RegMem::Reg(reg)),
            Shift::Ror => width!(self, w, ror_rm32_1, ror_rm64_1, RegMem::Reg(reg)),
            Shift::Shl => width!(self, w, shl_rm32_1, shl_rm64_1, RegMem::Reg(reg)),
            Shift::Shr => width!(self, w, shr_rm32_1, shr_rm64_1, RegMem::Reg(reg)),
            Shift::Sar => width!(self, w, sar_rm32_1, sar_rm64_1, RegMem::Reg(reg)),
        }
    }

    /// `op reg, imm8` (`C1 /n ib`; a count of 1 uses the shorter `D1 /n`).
    #[inline]
    pub const fn shift_ri(&mut self, op: Shift, w: Width, reg: Gpr, count: u8) {
        if count == 1 {
            self.shift_r1(op, w, reg);
            return;
        }
        match op {
            Shift::Rol => width!(
                self,
                w,
                rol_rm32_imm8,
                rol_rm64_imm8,
                RegMem::Reg(reg),
                count
            ),
            Shift::Ror => width!(
                self,
                w,
                ror_rm32_imm8,
                ror_rm64_imm8,
                RegMem::Reg(reg),
                count
            ),
            Shift::Shl => width!(
                self,
                w,
                shl_rm32_imm8,
                shl_rm64_imm8,
                RegMem::Reg(reg),
                count
            ),
            Shift::Shr => width!(
                self,
                w,
                shr_rm32_imm8,
                shr_rm64_imm8,
                RegMem::Reg(reg),
                count
            ),
            Shift::Sar => width!(
                self,
                w,
                sar_rm32_imm8,
                sar_rm64_imm8,
                RegMem::Reg(reg),
                count
            ),
        }
    }

    /// `op reg, cl` (`D3 /n`).
    #[inline]
    pub const fn shift_cl(&mut self, op: Shift, w: Width, reg: Gpr) {
        match op {
            Shift::Rol => width!(self, w, rol_rm32_cl, rol_rm64_cl, RegMem::Reg(reg)),
            Shift::Ror => width!(self, w, ror_rm32_cl, ror_rm64_cl, RegMem::Reg(reg)),
            Shift::Shl => width!(self, w, shl_rm32_cl, shl_rm64_cl, RegMem::Reg(reg)),
            Shift::Shr => width!(self, w, shr_rm32_cl, shr_rm64_cl, RegMem::Reg(reg)),
            Shift::Sar => width!(self, w, sar_rm32_cl, sar_rm64_cl, RegMem::Reg(reg)),
        }
    }

    /// `blsr dst, src` (BMI1): clears the lowest set bit (`src & (src - 1)`).
    #[inline]
    pub const fn blsr(&mut self, cap: Bmi1, w: Width, dst: Gpr, src: Gpr) {
        width!(
            self,
            w,
            blsr_r32_rm32,
            blsr_r64_rm64,
            cap,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `shlx`/`shrx`/`sarx dst, value, count` (BMI2): like a raw shift by `cl`, but
    /// accepts any count register and does not write flags.
    #[inline]
    pub const fn shiftx_rrr(
        &mut self,
        cap: Bmi2,
        op: ShiftX,
        w: Width,
        dst: Gpr,
        value: Gpr,
        count: Gpr,
    ) {
        match op {
            ShiftX::Shl => width!(
                self,
                w,
                shlx_r32_rm32_r32,
                shlx_r64_rm64_r64,
                cap,
                dst,
                RegMem::Reg(value),
                count
            ),
            ShiftX::Shr => width!(
                self,
                w,
                shrx_r32_rm32_r32,
                shrx_r64_rm64_r64,
                cap,
                dst,
                RegMem::Reg(value),
                count
            ),
            ShiftX::Sar => width!(
                self,
                w,
                sarx_r32_rm32_r32,
                sarx_r64_rm64_r64,
                cap,
                dst,
                RegMem::Reg(value),
                count
            ),
        }
    }

    /// `bt reg, imm8`: `CF` = bit `bit` of `reg`.
    #[inline]
    pub const fn bt_ri(&mut self, w: Width, reg: Gpr, bit: u8) {
        width!(self, w, bt_rm32_imm8, bt_rm64_imm8, RegMem::Reg(reg), bit);
    }

    /// `bt reg, bit`: `CF` = bit `bit mod width` of `reg`.
    #[inline]
    pub const fn bt_rr(&mut self, w: Width, reg: Gpr, bit: Gpr) {
        width!(self, w, bt_rm32_r32, bt_rm64_r64, RegMem::Reg(reg), bit);
    }

    /// `bsf dst, src`: index of the lowest set bit (`ZF` when `src` is 0, `dst` undefined).
    #[inline]
    pub const fn bsf(&mut self, w: Width, dst: Gpr, src: Gpr) {
        width!(self, w, bsf_r32_rm32, bsf_r64_rm64, dst, RegMem::Reg(src));
    }

    /// `bsr dst, src`: index of the highest set bit (`ZF` when `src` is 0, `dst` undefined).
    #[inline]
    pub const fn bsr(&mut self, w: Width, dst: Gpr, src: Gpr) {
        width!(self, w, bsr_r32_rm32, bsr_r64_rm64, dst, RegMem::Reg(src));
    }

    /// `popcnt dst, src`: the number of set bits.
    #[inline]
    pub const fn popcnt_rr(&mut self, cap: Popcnt, w: Width, dst: Gpr, src: Gpr) {
        width!(
            self,
            w,
            popcnt_r32_rm32,
            popcnt_r64_rm64,
            cap,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `lzcnt dst, src`: the number of leading zero bits (the width when `src` is 0).
    #[inline]
    pub const fn lzcnt_rr(&mut self, cap: Lzcnt, w: Width, dst: Gpr, src: Gpr) {
        width!(
            self,
            w,
            lzcnt_r32_rm32,
            lzcnt_r64_rm64,
            cap,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `tzcnt dst, src` (BMI1): the number of trailing zero bits (the width when `src` is 0).
    #[inline]
    pub const fn tzcnt_rr(&mut self, cap: Bmi1, w: Width, dst: Gpr, src: Gpr) {
        width!(
            self,
            w,
            tzcnt_r32_rm32,
            tzcnt_r64_rm64,
            cap,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `setcc dst8`: the low byte of `dst` becomes 1 when `cc` holds, else 0.
    #[inline]
    pub const fn setcc(&mut self, cc: Cond, dst: Gpr) {
        match cc {
            Cond::O => {
                let _ = forms::seto_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::No => {
                let _ = forms::setno_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::B => {
                let _ = forms::setb_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::Ae => {
                let _ = forms::setae_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::E => {
                let _ = forms::sete_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::Ne => {
                let _ = forms::setne_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::Be => {
                let _ = forms::setbe_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::A => {
                let _ = forms::seta_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::S => {
                let _ = forms::sets_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::Ns => {
                let _ = forms::setns_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::P => {
                let _ = forms::setp_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::Np => {
                let _ = forms::setnp_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::L => {
                let _ = forms::setl_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::Ge => {
                let _ = forms::setge_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::Le => {
                let _ = forms::setle_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
            Cond::G => {
                let _ = forms::setg_rm8(self, RegMem::Reg(ByteReg::low(dst)));
            }
        }
    }

    /// `cmovcc dst, src`.
    #[inline]
    pub const fn cmov_rr(&mut self, cc: Cond, w: Width, dst: Gpr, src: Gpr) {
        self.cmov(cc, w, dst, RegMem::Reg(src));
    }

    /// `cmovcc dst, [mem]` (the load happens even when `cc` is false).
    #[inline]
    pub const fn cmov_rm(&mut self, cc: Cond, w: Width, dst: Gpr, mem: Mem) {
        self.cmov(cc, w, dst, RegMem::Mem(mem));
    }

    // ---------------------------------------------------------------------------------------
    // Control flow.

    #[inline]
    const fn rel(&self, target: u64) -> i64 {
        distance(self.addr(), target)
    }

    /// `jmp target` with the shortest encoding (`EB rel8` or `E9 rel32`).
    #[inline]
    pub const fn jmp(&mut self, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if fits_i8(rel) {
            forms::jmp_rel8_64(self, rel as i8);
            Ok(())
        } else {
            self.jmp32(target)
        }
    }

    /// `jmp target` always as `E9 rel32` (patchable).
    #[inline]
    pub const fn jmp32(&mut self, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if !fits_i32(rel) {
            return Err(EmitError::OutOfRange);
        }
        forms::jmp_rel32_64(self, rel as i32);
        Ok(())
    }

    /// `jcc target` with the shortest encoding (`7x rel8` or `0F 8x rel32`).
    #[inline]
    pub const fn jcc(&mut self, cc: Cond, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if fits_i8(rel) {
            self.jcc_rel8(cc, rel as i8);
            Ok(())
        } else {
            self.jcc32(cc, target)
        }
    }

    /// `jcc target` always as `0F 8x rel32` (patchable).
    #[inline]
    pub const fn jcc32(&mut self, cc: Cond, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if !fits_i32(rel) {
            return Err(EmitError::OutOfRange);
        }
        self.jcc_rel32(cc, rel as i32);
        Ok(())
    }

    /// `call target` (`E8 rel32`); out of range callers use `mov r11, imm64; call r11`.
    #[inline]
    pub const fn call(&mut self, target: u64) -> Result<(), EmitError> {
        let rel = self.rel(target);
        if !fits_i32(rel) {
            return Err(EmitError::OutOfRange);
        }
        forms::call_rel32_64(self, rel as i32);
        Ok(())
    }

    /// `jmp rel32` to a target that is not emitted yet; resolve it with [`Emitter::fix`].
    #[inline]
    pub const fn jmp32_fixup(&mut self) -> Fixup {
        let end = self.pos;
        forms::jmp_rel32_64(self, 0);
        Fixup {
            field: end.saturating_sub(4),
        }
    }

    /// `jcc rel32` to a target that is not emitted yet; resolve it with [`Emitter::fix`].
    #[inline]
    pub const fn jcc32_fixup(&mut self, cc: Cond) -> Fixup {
        let end = self.pos;
        self.jcc_rel32(cc, 0);
        Fixup {
            field: end.saturating_sub(4),
        }
    }

    /// `call rel32` to a target that is not known yet; resolve it with [`Emitter::fix`].
    #[inline]
    pub const fn call_fixup(&mut self) -> Fixup {
        let end = self.pos;
        forms::call_rel32_64(self, 0);
        Fixup {
            field: end.saturating_sub(4),
        }
    }

    /// Points the `rel32` branch at `fixup` to `target`.
    #[inline]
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
    #[inline]
    pub const fn jmp_r(&mut self, reg: Gpr) {
        forms::jmp_rm64(self, RegMem::Reg(reg));
    }

    /// `jmp qword [mem]`.
    #[inline]
    pub const fn jmp_m(&mut self, mem: Mem) {
        forms::jmp_rm64(self, RegMem::Mem(mem));
    }

    /// `call reg`.
    #[inline]
    pub const fn call_r(&mut self, reg: Gpr) {
        forms::call_rm64(self, RegMem::Reg(reg));
    }

    /// `call qword [mem]`.
    #[inline]
    pub const fn call_m(&mut self, mem: Mem) {
        forms::call_rm64(self, RegMem::Mem(mem));
    }

    /// `ret`.
    #[inline]
    pub const fn ret(&mut self) {
        forms::retnq(self);
    }

    /// `int3`.
    #[inline]
    pub const fn int3(&mut self) {
        forms::int3(self);
    }

    /// `ud2` (guaranteed invalid opcode).
    #[inline]
    pub const fn ud2(&mut self) {
        forms::ud2(self);
    }

    /// `len` bytes of padding as multi-byte NOPs, in the system assembler's `.nops` layout:
    /// 10-byte NOPs first, then one NOP for the remainder (`len % 10`).
    #[inline]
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

    /// `movsd dst, src` (merges into the low lane; see [`Emitter::movaps_rr`] for a full copy).
    #[inline]
    pub const fn movsd_rr(&mut self, dst: Xmm, src: Xmm) {
        forms::movsd_xmm_xmmm64(self, dst, RegMem::Reg(src));
    }

    /// `movsd dst, qword [mem]` (zeroes the upper lane).
    #[inline]
    pub const fn movsd_rm(&mut self, dst: Xmm, mem: Mem) {
        forms::movsd_xmm_xmmm64(self, dst, RegMem::Mem(mem));
    }

    /// `movsd qword [mem], src`.
    #[inline]
    pub const fn movsd_mr(&mut self, mem: Mem, src: Xmm) {
        forms::movsd_xmmm64_xmm(self, RegMem::Mem(mem), src);
    }

    /// `movaps dst, src`: a full register copy without a dependency on `dst`.
    #[inline]
    pub const fn movaps_rr(&mut self, dst: Xmm, src: Xmm) {
        forms::movaps_xmm_xmmm128(self, dst, RegMem::Reg(src));
    }

    /// `movq dst, src64` (GPR to XMM bits).
    #[inline]
    pub const fn movq_xr(&mut self, dst: Xmm, src: Gpr) {
        forms::movq_xmm_rm64(self, dst, RegMem::Reg(src));
    }

    /// `movq dst64, src` (XMM bits to GPR).
    #[inline]
    pub const fn movq_rx(&mut self, dst: Gpr, src: Xmm) {
        forms::movq_rm64_xmm(self, RegMem::Reg(dst), src);
    }

    /// `movd dst, src32`.
    #[inline]
    pub const fn movd_xr(&mut self, dst: Xmm, src: Gpr) {
        forms::movd_xmm_rm32(self, dst, RegMem::Reg(src));
    }

    /// `movd dst32, src`.
    #[inline]
    pub const fn movd_rx(&mut self, dst: Gpr, src: Xmm) {
        forms::movd_rm32_xmm(self, RegMem::Reg(dst), src);
    }

    /// `opsd dst, src` (`addsd`, `subsd`, `mulsd`, `divsd`, `sqrtsd`, `minsd`, `maxsd`).
    #[inline]
    pub const fn sse_rr(&mut self, op: SseOp, dst: Xmm, src: Xmm) {
        self.sse_op(op, dst, RegMem::Reg(src));
    }

    /// `opsd dst, qword [mem]`.
    #[inline]
    pub const fn sse_rm(&mut self, op: SseOp, dst: Xmm, mem: Mem) {
        self.sse_op(op, dst, RegMem::Mem(mem));
    }

    /// `oppd dst, src` (`andpd`, `andnpd`, `orpd`, `xorpd`, `unpcklpd`, `unpckhpd`, `sqrtpd`,
    /// `divpd`).
    #[inline]
    pub const fn pd_rr(&mut self, op: PdOp, dst: Xmm, src: Xmm) {
        self.pd_op(op, dst, RegMem::Reg(src));
    }

    /// `oppd dst, xmmword [mem]` (the memory operand must be 16-byte aligned).
    #[inline]
    pub const fn pd_rm(&mut self, op: PdOp, dst: Xmm, mem: Mem) {
        self.pd_op(op, dst, RegMem::Mem(mem));
    }

    /// `pshufd dst, src, imm8` (SSE2): each two-bit selector picks a dword from `src`.
    #[inline]
    pub const fn pshufd_rr(&mut self, dst: Xmm, src: Xmm, lanes: u8) {
        forms::pshufd_xmm_xmmm128_imm8(self, dst, RegMem::Reg(src), lanes);
    }

    /// `xorps dst, src` (the shortest way to zero an XMM register).
    #[inline]
    pub const fn xorps_rr(&mut self, dst: Xmm, src: Xmm) {
        forms::xorps_xmm_xmmm128(self, dst, RegMem::Reg(src));
    }

    /// `ucomisd a, b` (quiet compare; see [`fp_branch`]).
    #[inline]
    pub const fn ucomisd_rr(&mut self, a: Xmm, b: Xmm) {
        forms::ucomisd_xmm_xmmm64(self, a, RegMem::Reg(b));
    }

    /// `ucomisd a, qword [mem]`.
    #[inline]
    pub const fn ucomisd_rm(&mut self, a: Xmm, mem: Mem) {
        forms::ucomisd_xmm_xmmm64(self, a, RegMem::Mem(mem));
    }

    /// `comisd a, b` (signalling compare).
    #[inline]
    pub const fn comisd_rr(&mut self, a: Xmm, b: Xmm) {
        forms::comisd_xmm_xmmm64(self, a, RegMem::Reg(b));
    }

    /// `comisd a, qword [mem]`.
    #[inline]
    pub const fn comisd_rm(&mut self, a: Xmm, mem: Mem) {
        forms::comisd_xmm_xmmm64(self, a, RegMem::Mem(mem));
    }

    /// `cvtsi2sd dst, src32/src64`.
    #[inline]
    pub const fn cvtsi2sd_rr(&mut self, w: Width, dst: Xmm, src: Gpr) {
        width!(
            self,
            w,
            cvtsi2sd_xmm_rm32,
            cvtsi2sd_xmm_rm64,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `cvtsi2sd dst, dword/qword [mem]`.
    #[inline]
    pub const fn cvtsi2sd_rm(&mut self, w: Width, dst: Xmm, mem: Mem) {
        width!(
            self,
            w,
            cvtsi2sd_xmm_rm32,
            cvtsi2sd_xmm_rm64,
            dst,
            RegMem::Mem(mem)
        );
    }

    /// `cvttsd2si dst, src` (truncating; out of range gives the "integer indefinite" value).
    #[inline]
    pub const fn cvttsd2si_rr(&mut self, w: Width, dst: Gpr, src: Xmm) {
        width!(
            self,
            w,
            cvttsd2si_r32_xmmm64,
            cvttsd2si_r64_xmmm64,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `cvttsd2si dst, qword [mem]`.
    #[inline]
    pub const fn cvttsd2si_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        width!(
            self,
            w,
            cvttsd2si_r32_xmmm64,
            cvttsd2si_r64_xmmm64,
            dst,
            RegMem::Mem(mem)
        );
    }

    /// `cvtsd2si dst, src` (rounding by `MXCSR`, round-to-nearest-even by default).
    #[inline]
    pub const fn cvtsd2si_rr(&mut self, w: Width, dst: Gpr, src: Xmm) {
        width!(
            self,
            w,
            cvtsd2si_r32_xmmm64,
            cvtsd2si_r64_xmmm64,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `cvtsd2si dst, qword [mem]`.
    #[inline]
    pub const fn cvtsd2si_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        width!(
            self,
            w,
            cvtsd2si_r32_xmmm64,
            cvtsd2si_r64_xmmm64,
            dst,
            RegMem::Mem(mem)
        );
    }

    /// `roundsd dst, src, imm8` (SSE4.1; `imm` is a [`Round`] value or any raw immediate).
    #[inline]
    pub const fn roundsd_rr(&mut self, cap: Sse41, dst: Xmm, src: Xmm, imm: u8) {
        forms::roundsd_xmm_xmmm64_imm8(self, cap, dst, RegMem::Reg(src), imm);
    }

    /// `vfmsub231sd dst, a, b` (FMA3): `dst = a * b - dst`, rounded once.
    #[inline]
    pub const fn vfmsub231sd_rrr(&mut self, cap: Fma, dst: Xmm, a: Xmm, b: Xmm) {
        forms::vfmsub231sd_xmm_xmm_xmmm64(self, cap, dst, a, RegMem::Reg(b));
    }

    /// `roundsd dst, qword [mem], imm8` (SSE4.1).
    #[inline]
    pub const fn roundsd_rm(&mut self, cap: Sse41, dst: Xmm, mem: Mem, imm: u8) {
        forms::roundsd_xmm_xmmm64_imm8(self, cap, dst, RegMem::Mem(mem), imm);
    }

    // ---------------------------------------------------------------------------------------
    // SSE scalar single.

    /// `movss dst, src` (merges into the low lane; see [`Emitter::movaps_rr`] for a full copy).
    #[inline]
    pub const fn movss_rr(&mut self, dst: Xmm, src: Xmm) {
        forms::movss_xmm_xmmm32(self, dst, RegMem::Reg(src));
    }

    /// `movss dst, dword [mem]` (zeroes the upper lanes).
    #[inline]
    pub const fn movss_rm(&mut self, dst: Xmm, mem: Mem) {
        forms::movss_xmm_xmmm32(self, dst, RegMem::Mem(mem));
    }

    /// `movss dword [mem], src`.
    #[inline]
    pub const fn movss_mr(&mut self, mem: Mem, src: Xmm) {
        forms::movss_xmmm32_xmm(self, RegMem::Mem(mem), src);
    }

    /// `opss dst, src` (`addss`, `subss`, `mulss`, `divss`, `sqrtss`, `minss`, `maxss`).
    #[inline]
    pub const fn ss_rr(&mut self, op: SseOp, dst: Xmm, src: Xmm) {
        self.ss_op(op, dst, RegMem::Reg(src));
    }

    /// `opss dst, dword [mem]`.
    #[inline]
    pub const fn ss_rm(&mut self, op: SseOp, dst: Xmm, mem: Mem) {
        self.ss_op(op, dst, RegMem::Mem(mem));
    }

    /// `opps dst, src` (`andps`, `andnps`, `orps`, `xorps`).
    #[inline]
    pub const fn ps_rr(&mut self, op: PsOp, dst: Xmm, src: Xmm) {
        self.ps_op(op, dst, RegMem::Reg(src));
    }

    /// `opps dst, xmmword [mem]` (the memory operand must be 16-byte aligned).
    #[inline]
    pub const fn ps_rm(&mut self, op: PsOp, dst: Xmm, mem: Mem) {
        self.ps_op(op, dst, RegMem::Mem(mem));
    }

    /// `ucomiss a, b` (quiet compare; see [`fp_branch`]).
    #[inline]
    pub const fn ucomiss_rr(&mut self, a: Xmm, b: Xmm) {
        forms::ucomiss_xmm_xmmm32(self, a, RegMem::Reg(b));
    }

    /// `ucomiss a, dword [mem]`.
    #[inline]
    pub const fn ucomiss_rm(&mut self, a: Xmm, mem: Mem) {
        forms::ucomiss_xmm_xmmm32(self, a, RegMem::Mem(mem));
    }

    /// `comiss a, b` (signalling compare).
    #[inline]
    pub const fn comiss_rr(&mut self, a: Xmm, b: Xmm) {
        forms::comiss_xmm_xmmm32(self, a, RegMem::Reg(b));
    }

    /// `cvtss2sd dst, src` (widening; exact).
    #[inline]
    pub const fn cvtss2sd_rr(&mut self, dst: Xmm, src: Xmm) {
        forms::cvtss2sd_xmm_xmmm32(self, dst, RegMem::Reg(src));
    }

    /// `cvtsd2ss dst, src` (narrowing; rounding by `MXCSR`).
    #[inline]
    pub const fn cvtsd2ss_rr(&mut self, dst: Xmm, src: Xmm) {
        forms::cvtsd2ss_xmm_xmmm64(self, dst, RegMem::Reg(src));
    }

    /// `cvtsi2ss dst, src32/src64`.
    #[inline]
    pub const fn cvtsi2ss_rr(&mut self, w: Width, dst: Xmm, src: Gpr) {
        width!(
            self,
            w,
            cvtsi2ss_xmm_rm32,
            cvtsi2ss_xmm_rm64,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `cvtsi2ss dst, dword/qword [mem]`.
    #[inline]
    pub const fn cvtsi2ss_rm(&mut self, w: Width, dst: Xmm, mem: Mem) {
        width!(
            self,
            w,
            cvtsi2ss_xmm_rm32,
            cvtsi2ss_xmm_rm64,
            dst,
            RegMem::Mem(mem)
        );
    }

    /// `cvttss2si dst, src` (truncating; out of range gives the "integer indefinite" value).
    #[inline]
    pub const fn cvttss2si_rr(&mut self, w: Width, dst: Gpr, src: Xmm) {
        width!(
            self,
            w,
            cvttss2si_r32_xmmm32,
            cvttss2si_r64_xmmm32,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `cvttss2si dst, dword [mem]`.
    #[inline]
    pub const fn cvttss2si_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        width!(
            self,
            w,
            cvttss2si_r32_xmmm32,
            cvttss2si_r64_xmmm32,
            dst,
            RegMem::Mem(mem)
        );
    }

    /// `cvtss2si dst, src` (rounding by `MXCSR`, round-to-nearest-even by default).
    #[inline]
    pub const fn cvtss2si_rr(&mut self, w: Width, dst: Gpr, src: Xmm) {
        width!(
            self,
            w,
            cvtss2si_r32_xmmm32,
            cvtss2si_r64_xmmm32,
            dst,
            RegMem::Reg(src)
        );
    }

    /// `cvtss2si dst, dword [mem]`.
    #[inline]
    pub const fn cvtss2si_rm(&mut self, w: Width, dst: Gpr, mem: Mem) {
        width!(
            self,
            w,
            cvtss2si_r32_xmmm32,
            cvtss2si_r64_xmmm32,
            dst,
            RegMem::Mem(mem)
        );
    }

    /// `roundss dst, src, imm8` (SSE4.1; `imm` is a [`Round`] value or any raw immediate).
    #[inline]
    pub const fn roundss_rr(&mut self, cap: Sse41, dst: Xmm, src: Xmm, imm: u8) {
        forms::roundss_xmm_xmmm32_imm8(self, cap, dst, RegMem::Reg(src), imm);
    }

    /// `roundss dst, dword [mem], imm8` (SSE4.1).
    #[inline]
    pub const fn roundss_rm(&mut self, cap: Sse41, dst: Xmm, mem: Mem, imm: u8) {
        forms::roundss_xmm_xmmm32_imm8(self, cap, dst, RegMem::Mem(mem), imm);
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

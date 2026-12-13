//! The IR opcode table (jit-ir.md §3): [`for_each_irop!`](crate::for_each_irop) feeds every
//! consumer, [`IrOp`] and [`OpInfo`] are generated from it.

/// Calls `$callback!` with the IR opcode table.
///
/// Rows are `$(#[$attr])* $num:literal $name:ident [$class, $op1, $op2 $(, $flag)*]`: the
/// opcode number, its mnemonic, its [`OpClass`](crate::ir::OpClass), the modes of its two
/// operands ([`Operand`](crate::ir::Operand)) and its flags (`C` commutative, `W` guard bit
/// allowed, `M` guard bit mandatory, `T` two-slot constant; `SINK` has a snapshot
/// materializer, `GC` may collect, `HELPER` calls through `CallInfo`, `STORE` writes a
/// scalar memory location).
#[macro_export]
macro_rules! for_each_irop {
    ($callback:ident) => {
        $callback! {
            /// Guard `a < b` (int and raw signed, ptr unsigned, flt ordered).
            0 LT [Guard, Ref, Ref, M],
            /// Guard `a >= b`.
            1 GE [Guard, Ref, Ref, M],
            /// Guard `a <= b`.
            2 LE [Guard, Ref, Ref, M],
            /// Guard `a > b`.
            3 GT [Guard, Ref, Ref, M],
            /// Guard unsigned `a < b`; flt: unordered or less.
            4 ULT [Guard, Ref, Ref, M],
            /// Guard unsigned `a >= b`; flt: unordered or greater-equal.
            5 UGE [Guard, Ref, Ref, M],
            /// Guard unsigned `a <= b`; flt: unordered or less-equal.
            6 ULE [Guard, Ref, Ref, M],
            /// Guard unsigned `a > b`; flt: unordered or greater.
            7 UGT [Guard, Ref, Ref, M],
            /// Guard equality (bits; flt IEEE).
            8 EQ [Guard, Ref, Ref, M, C],
            /// Guard inequality.
            9 NE [Guard, Ref, Ref, M, C],
            /// Bounds guard: index op2 below length op1, unsigned.
            10 ABC [Guard, Ref, Ref, M],
            /// Guard that a helper result is not `Value::ERR`.
            11 ERRCHK [Guard, Ref, No, M],
            /// Guard that the thread's poll word is zero.
            12 POLL [Guard, No, No, M],
            /// Nothing.
            13 NOP [Struct, No, No],
            /// The loop frame's BASE; op1 parent trace, op2 parent exit.
            14 BASE [Struct, Lit, Lit],
            /// The running thread.
            15 TH [Struct, No, No],
            /// Separates the pre-roll from the loop body.
            16 LOOP [Struct, No, No, M],
            /// Loop-carried value: op1 takes op2's value at the back edge.
            17 PHI [Struct, Ref, Ref],
            /// Keeps op1 alive.
            18 USE [Store, Ref, No],
            /// Assembler register rename of op1 effective up to snapshot op2.
            19 RENAME [Struct, Ref, Lit],
            /// The fixed constants `None`, `False`, `True`.
            20 KPRI [Const, No, No],
            /// A 32-bit raw constant in `op1 | op2 << 16`.
            21 K32 [Const, Cst, Cst],
            /// An int constant; the payload slot holds the unshifted value.
            22 KINT [Const, No, No, T],
            /// A float constant; the payload slot holds canonical f64 bits.
            23 KFLT [Const, No, No, T],
            /// A heap object constant; the payload slot holds its address.
            24 KOBJ [Const, No, No, T],
            /// A raw address constant.
            25 KPTR [Const, No, No, T],
            /// A boxed `Value` constant.
            26 KVAL [Const, No, No, T],
            /// A raw 64-bit integer constant.
            27 KI64 [Const, No, No, T],
            /// `a + b` (int without overflow, flt, f32, i64, ptr + i64).
            28 ADD [Pure, Ref, Ref, C],
            /// `a - b`.
            29 SUB [Pure, Ref, Ref],
            /// `a * b` (flt, f32, wrapping i64, or wrapping shifted int).
            30 MUL [Pure, Ref, Ref, C],
            /// IEEE `a / b` (flt, f32).
            31 DIV [Pure, Ref, Ref],
            /// `-a`; an `int` carries the guard bit only when the operand can be `INT_MIN`.
            32 NEG [Pure, Ref, No, W],
            /// `abs(a)`; an `int` carries the guard bit only when the operand can be `INT_MIN`.
            33 ABS [Pure, Ref, No, W],
            /// Python `min(a, b)`: `b < a ? b : a`.
            34 MIN [Pure, Ref, Ref],
            /// Python `max(a, b)`: `b > a ? b : a`.
            35 MAX [Pure, Ref, Ref],
            /// Float function op2 of a: floor, ceil, trunc, sqrt, f32 (round to binary32); an
            /// `f32` operand and result only for sqrt.
            36 FPMATH [Pure, Ref, Lit],
            /// `a + b` on `int` or `i64`, guarded against leaving the type's range.
            37 ADDOV [Pure, Ref, Ref, M, C],
            /// `a - b` on `int` or `i64`, guarded against leaving the type's range.
            38 SUBOV [Pure, Ref, Ref, M],
            /// `a * b` on `int` or `i64`, guarded against leaving the type's range.
            39 MULOV [Pure, Ref, Ref, M, C],
            /// Python `a // b` on `int` or `i64`, guarded against a zero divisor and overflow.
            40 FLOORDIV [Pure, Ref, Ref, M],
            /// Python `a % b` on `int` or `i64`, guarded against a zero divisor.
            41 MOD [Pure, Ref, Ref, M],
            /// `a & b`.
            42 BAND [Pure, Ref, Ref, C],
            /// `a | b`.
            43 BOR [Pure, Ref, Ref, C],
            /// `a ^ b`.
            44 BXOR [Pure, Ref, Ref, C],
            /// `~a`.
            45 BNOT [Pure, Ref, No],
            /// Raw `a << (b & 63)`.
            46 BSHL [Pure, Ref, Ref],
            /// Raw logical `a >> (b & 63)`.
            47 BSHR [Pure, Ref, Ref],
            /// Raw arithmetic `a >> (b & 63)`.
            48 BSAR [Pure, Ref, Ref],
            /// Python `a << b` on `int` or `i64` (count `i64`), guarded against negative counts and
            /// overflow.
            49 PSHL [Pure, Ref, Ref, M],
            /// Python `a >> b` on `int` or `i64` (count `i64`), guarded against negative counts.
            50 PSAR [Pure, Ref, Ref, M],
            /// Conversion; op2 is `src | dst << 5`.
            51 CONV [Pure, Ref, Lit, W],
            /// Boxes a typed value into `val`.
            52 BOX [Pure, Ref, No],
            /// Unboxes a `val`; op2 `1` accepts a bool as int.
            53 UNBOX [Pure, Ref, Lit, W],
            /// Address of field op2 of object op1.
            54 FREF [Addr, Ref, Lit],
            /// Address `op1 + 8 * op2`.
            55 AREF [Addr, Ref, Ref],
            /// Address of instance inline value op2 of op1.
            56 IREF [Addr, Ref, Lit],
            /// Frame slot op1 relative to the loop BASE, flags op2.
            57 SLOAD [Load, Lit, Lit, W],
            /// Field op2 of object op1.
            58 FLOAD [Load, Ref, Lit, W],
            /// The value at an `AREF`.
            59 ALOAD [Load, Ref, No, W],
            /// The value at an `IREF`.
            60 ILOAD [Load, Ref, No, W],
            /// Raw memory at op1 with width and flags op2.
            61 XLOAD [Load, Ref, Lit, W],
            /// Stores op2 into the field at `FREF` op1.
            62 FSTORE [Store, Ref, Ref, STORE],
            /// Stores op2 at `AREF` op1.
            63 ASTORE [Store, Ref, Ref, STORE],
            /// Stores op2 at `IREF` op1.
            64 ISTORE [Store, Ref, Ref, STORE],
            /// Stores op2 at raw address op1.
            65 XSTORE [Store, Ref, Ref, STORE],
            /// Write barrier on owner op1.
            66 OBAR [Store, Ref, No],
            /// A new exact tuple of op1 items (guard: fails when the allocation fails).
            67 NEWTUPLE [Alloc, Lit, No, M, SINK, GC],
            /// A new exact list of op1 items (guard: fails when the allocation fails).
            68 NEWLIST [Alloc, Lit, No, M, SINK, GC],
            /// A new instance of type op1 with op2 inline slots (guard: fails when the
            /// allocation fails).
            69 NEWOBJ [Alloc, Ref, Lit, M, SINK, GC],
            /// Argument list cell: previous arguments op1, next argument op2.
            70 CARG [Pure, Ref, Ref],
            /// Pure helper call op2 with arguments op1.
            71 CALLN [Pure, Ref, Lit, HELPER],
            /// Helper call op2 that only reads memory.
            72 CALLL [Load, Ref, Lit, HELPER],
            /// Helper call op2 that allocates.
            73 CALLA [Alloc, Ref, Lit, HELPER, GC],
            /// Helper call op2 with stores.
            74 CALLS [Store, Ref, Lit, HELPER, GC],
            /// Runs one interpreter instruction at word offset op1 (a `K32`) of the snapshot's
            /// innermost frame. Inside inlined frames op2 is the distance in words to the
            /// instruction the recorded step went on at; 0 in the loop frame.
            75 CALLG [Store, Ref, Lit, GC],
            /// A new exact iterator over list or tuple op1 (op2: 0 list, 1 tuple), at index 0,
            /// or an exhausted `range_iterator` of step 1 whose current value and remaining
            /// count the next stores set (op2 [`NEWITER_RANGE`], op1 the type's constant);
            /// guard: fails when the allocation fails.
            76 NEWITER [Alloc, Ref, Lit, M, SINK, GC],
            /// A fresh exact str with the contents of the rooted exact str constant op1.
            77 NEWSTR [Alloc, Ref, No, M, SINK, GC],
            /// Snapshot-only exact str described by a compact plan's five-argument CARG chain.
            78 VSTR [Alloc, Ref, No, SINK],
            /// Indexed write barrier on an exact list or dict. Op2 is the physical entry
            /// index, or `CARG(index, val)` when the stored boxed word needs a heap-tag test.
            79 ABAR [Store, Ref, Ref],
            /// Guarded identity probe of dict entries op1; op2 chains indices, boxed key,
            /// hash, mask and layout. Yields the entry index (or bucket for deletion) as `i64`.
            80 DPROBE [Load, Ref, Ref, M],
            /// A new function object: `helpers::make_function` with the five arguments of
            /// the `CARG` chain op1 (the code constant, the spec, the parent function, two
            /// window values); guard: fails when the allocation fails.
            81 NEWFUNC [Alloc, Ref, No, M, SINK, GC],
            /// The rounding error of the `flt` product `a * b`, exactly: `fma(a, b, -(a * b))`.
            82 MULERR [Pure, Ref, Ref, C],
            /// The square roots of the `flt` values a and b in one packed operation: the
            /// result is `sqrt(a)`; `sqrt(b)` is the result of the `FHI` right after it.
            83 FSQRT2 [Pure, Ref, Ref],
            /// The quotients of two pairs of `flt` values in one packed operation: op1
            /// `CARG n1 n2` holds the dividends, op2 `CARG d1 d2` the divisors. The result is
            /// `n1 / d1`; `n2 / d2` is the result of the `FHI` right after it.
            84 FDIV2 [Pure, Ref, Ref],
            /// The second result of the paired operation op1 (`FSQRT2`, `FDIV2`), which is
            /// the instruction right before it.
            85 FHI [Pure, Ref, No],
            /// Reverse the boxed list items between pointers op1 (inclusive) and op2
            /// (exclusive). The recorder supplies in-bounds addresses and a write barrier.
            86 LREV [Store, Ref, Ref],
            /// High 64 bits of the unsigned 128-bit product of two i64 words.
            87 UMULH [Pure, Ref, Ref, C],
            /// An exact dict built from op2 ordered (constant str key, value) pairs in the
            /// CARG chain op1, rooted at KPRI none. Fails before publication on allocation failure.
            88 NEWDICT [Alloc, Ref, Lit, M, SINK, GC],
            /// An exact Python method binding function constant op1 to heap receiver op2.
            /// The allocation is sinkable; allocation failure exits at `LOAD_ATTR`.
            89 NEWMETHOD [Alloc, Ref, Ref, M, SINK, GC],
            /// An exact compact JS dict of op2 slots, initialized to None, with the
            /// immutable literal template op1. Its guarded fixed-slot stores can be replayed on exit.
            90 NEWCOMPACTDICT [Alloc, Ref, Lit, M, SINK, GC],
            /// A new heap integer of type op1 (a `KOBJ`: the JavaScript `BigInt` type) holding
            /// 0 inline; the `FSTORE`s of `int.low` and `int.high` after it set its payload
            /// (guard: fails when the allocation fails).
            91 NEWBIGINT [Alloc, Ref, No, M, SINK, GC],
            /// Linear probe of JS collection entries op1; op2 chains slots, boxed key, hash,
            /// nonzero mask and layout. Yields the entry index or -1; in bucket mode, the hit
            /// bucket or complement of the empty bucket. The layout's [`TableProbeMatch`]
            /// decides a hit: identity-only tags compare bits, a string hash collision exits
            /// for content equality, and a hash-decided probe takes the first equal hash.
            92 TPROBE [Load, Ref, Ref, M],
            /// With the CPU sampler's request pending (`--cpu-prof`), takes its sample at the
            /// trace's sample site op1 ([`IrBuf::sample_sites`](crate::ir::IrBuf)): a frame
            /// change of the inlined frames, recorded only while the sampler runs.
            93 PROF [Store, Lit, No],
            /// Leading zero bits in the low op2 bits (32 or 64) of an `i64`; zero yields op2.
            94 CLZ [Pure, Ref, Lit],
            /// Trailing zero bits in the low op2 bits (32 or 64) of an `i64`; zero yields op2.
            95 CTZ [Pure, Ref, Lit],
            /// A fresh empty closure cell of the builtin class op1. `cell.contents` stores
            /// initialize and update it; a failed allocation retries its original bytecode.
            96 NEWCELL [Alloc, Ref, No, M, SINK, GC],
            /// Population count of the set bits of an `i64` (op2 is 64).
            97 POPCNT [Pure, Ref, Lit],
            /// Round a `flt` to binary32 and return its raw `u32` bits.
            98 F32PACK [Pure, Ref, No],
            /// Widen binary32 bits to a `flt` (a NaN keeps its sign and payload, quieted).
            99 F32UNPACK [Pure, Ref, No],
            /// Numeric equality as an unboxed boolean (IEEE equality for `flt`).
            100 CMPEQ [Pure, Ref, Ref, C],
            /// Numeric inequality as an unboxed boolean (true for unordered floats).
            101 CMPNE [Pure, Ref, Ref, C],
            /// Signed integer or ordered float less-than as an unboxed boolean.
            102 CMPLT [Pure, Ref, Ref],
            /// Signed integer or ordered float less-or-equal as an unboxed boolean.
            103 CMPLE [Pure, Ref, Ref],
            /// The first value of the `CARG` pair op2 when the unboxed boolean op1 holds, else
            /// the second; both have the result's type. Both values are computed before it.
            104 SELECT [Pure, Ref, Ref],
            /// Reverse the bytes of a raw 16-, 32- or 64-bit word, including binary64 bits.
            105 BSWAP [Pure, Ref, No],
            /// JavaScript `ToUint32` of a `flt`: truncate and take its low 32 bits.
            106 FTOI32 [Pure, Ref, No],
            /// Sequentially consistent load of raw integer width `t` at op1.
            107 ATLOAD [Store, Ref, No],
            /// Sequentially consistent store of raw integer op2 at op1.
            108 ATSTORE [Store, Ref, Ref],
            /// Sequentially consistent fetch-add of op2 at op1; returns the old element.
            109 ATADD [Store, Ref, Ref],
            /// Sequentially consistent fetch-subtract of op2 at op1; returns the old element.
            110 ATSUB [Store, Ref, Ref],
            /// Sequentially consistent fetch-and of op2 at op1; returns the old element.
            111 ATAND [Store, Ref, Ref],
            /// Sequentially consistent fetch-or of op2 at op1; returns the old element.
            112 ATOR [Store, Ref, Ref],
            /// Sequentially consistent fetch-xor of op2 at op1; returns the old element.
            113 ATXOR [Store, Ref, Ref],
            /// Sequentially consistent exchange of op2 at op1; returns the old element.
            114 ATXCHG [Store, Ref, Ref],
            /// Sequentially consistent compare-and-exchange at op1, with expected and
            /// replacement in the `CARG` pair op2; returns the old element.
            115 ATCAS [Store, Ref, Ref],
            /// Relaxed store of an `i64` to a naturally aligned atomic word at op1.
            116 XASTORE [Store, Ref, Ref, STORE],
            /// Zeroed fixed-length typed view of a constant class and inline storage recipe.
            117 NEWTYPED [Alloc, Ref, Lit, M, SINK, GC],
            /// Short width-1 string of an exact class and a length/ASCII recipe.
            118 NEWSTRJOIN [Alloc, Ref, Lit, M, SINK, GC],
            /// A RegExp `exec` match array, made again from the three-argument `CARG` chain
            /// op1 (the compiled payload constant, the string subject, the boxed integer
            /// `lastIndex` the search started from; `vm::js_runtime::regexp_match_array_at`)
            /// when it escapes or an exit materialises it. The trace reads its groups, index,
            /// input and length from the positions `js_regexp_find` left instead; guard: fails
            /// when the allocation fails.
            119 NEWMATCH [Alloc, Ref, No, M, SINK, GC],
            /// Guard an in-bounds exact list's writable own indexed element. Reads its
            /// auxiliary word and, only if sparse, its capacity, items pointer and hole bit.
            120 LPRESENT [Load, Ref, Ref, M],
        }
    };
}

/// How an instruction relates to optimisation (jit-ir.md §3).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum OpClass {
    /// Guard compare: no result, always guarded, CSE-able.
    Guard,
    /// Pure computation: CSE and DCE.
    Pure,
    /// Address computation: pure.
    Addr,
    /// Memory load: CSE subject to forwarding.
    Load,
    /// Store or other side effect: never removed.
    Store,
    /// Allocation: never CSE'd, removable when unused.
    Alloc,
    /// Constant.
    Const,
    /// Structural (BASE, TH, LOOP, PHI, RENAME, NOP).
    Struct,
}

/// The mode of one operand field.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Operand {
    /// An IR reference.
    Ref,
    /// A literal below `REF_BIAS`.
    Lit,
    /// Constant payload bits (`K32`).
    Cst,
    /// Unused: must be zero.
    No,
}

/// Opcode flag: the operands commute.
pub const OPF_C: u8 = 0x01;
/// Opcode flag: the guard bit is allowed.
pub const OPF_W: u8 = 0x02;
/// Opcode flag: the guard bit is mandatory.
pub const OPF_M: u8 = 0x04;
/// Opcode flag: a two-slot constant.
pub const OPF_T: u8 = 0x08;

/// Flag names used by the table macro.
mod flag {
    pub const C: u8 = super::OPF_C;
    pub const W: u8 = super::OPF_W;
    pub const M: u8 = super::OPF_M;
    pub const T: u8 = super::OPF_T;
    pub const SINK: u8 = 1 << 4;
    pub const GC: u8 = 1 << 5;
    pub const HELPER: u8 = 1 << 6;
    pub const STORE: u8 = 1 << 7;
}

/// What the table says about one opcode.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct OpInfo {
    /// The optimisation class.
    pub class: OpClass,
    /// Mode of op1.
    pub op1: Operand,
    /// Mode of op2.
    pub op2: Operand,
    /// `OPF_*` bits.
    pub flags: u8,
}

impl OpInfo {
    /// True when the operands commute.
    pub const fn commutative(self) -> bool {
        self.flags & OPF_C != 0
    }

    /// True when the instruction may carry the guard bit.
    pub const fn guard_allowed(self) -> bool {
        self.flags & (OPF_W | OPF_M) != 0
    }

    /// True when the instruction must carry the guard bit.
    pub const fn guard_required(self) -> bool {
        self.flags & OPF_M != 0
    }

    /// True for two-slot constants.
    pub const fn two_slot(self) -> bool {
        self.flags & OPF_T != 0
    }

    /// True when an identical earlier instruction may replace this one.
    pub const fn cse(self) -> bool {
        matches!(
            self.class,
            OpClass::Guard | OpClass::Pure | OpClass::Addr | OpClass::Load
        )
    }

    /// True when the instruction must stay even if its result is unused.
    pub const fn side_effect(self) -> bool {
        matches!(self.class, OpClass::Store)
    }
}

/// Generates [`IrOp`] and its tables from [`for_each_irop!`](crate::for_each_irop).
macro_rules! irop_enum {
    ($( $(#[$attr:meta])* $num:literal $name:ident [$class:ident, $a:ident, $b:ident $(, $flag:ident)*] ),* $(,)?) => {
        /// An IR opcode (jit-ir.md §3.1).
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
        #[repr(u8)]
        pub enum IrOp {
            $( $(#[$attr])* $name = $num, )*
        }

        impl IrOp {
            /// Every opcode in numeric order.
            pub const ALL: [Self; Self::COUNT] = [$(Self::$name,)*];
            /// Number of opcodes.
            pub const COUNT: usize = [$(stringify!($name),)*].len();

            /// The opcode numbered `byte`.
            pub const fn from_u8(byte: u8) -> Option<Self> {
                match byte {
                    $( $num => Some(Self::$name), )*
                    _ => None,
                }
            }

            /// The mnemonic.
            pub const fn name(self) -> &'static str {
                match self {
                    $( Self::$name => stringify!($name), )*
                }
            }

            /// The table row (a table load where inlined: every pass asks it per instruction).
            #[inline]
            pub const fn info(self) -> OpInfo {
                match self {
                    $( Self::$name => OpInfo {
                        class: OpClass::$class,
                        op1: Operand::$a,
                        op2: Operand::$b,
                        flags: 0 $(| flag::$flag)*,
                    }, )*
                }
            }
        }
    };
}

for_each_irop!(irop_enum);

impl IrOp {
    /// The opcode with mnemonic `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|op| op.name() == name)
    }

    /// True for the ten compare guards `LT` through `NE`.
    pub const fn is_compare(self) -> bool {
        (self as u8) <= Self::NE as u8
    }

    /// Comparison guard with the same predicate as this value-producing comparison.
    pub(crate) const fn predicate(self) -> Option<Self> {
        match self {
            Self::CMPEQ => Some(Self::EQ),
            Self::CMPNE => Some(Self::NE),
            Self::CMPLT => Some(Self::LT),
            Self::CMPLE => Some(Self::LE),
            _ => None,
        }
    }

    /// True for the eight ordered compares `LT` through `UGT`.
    pub const fn is_ordering(self) -> bool {
        (self as u8) <= Self::UGT as u8
    }

    /// The compare that holds exactly when this int (or raw, or bit) compare fails: `op ^ 1`.
    pub const fn negate_int(self) -> Option<Self> {
        if self.is_compare() {
            Self::from_u8(self as u8 ^ 1)
        } else {
            None
        }
    }

    /// The compare that holds exactly when this flt compare fails: `op ^ 5` for the
    /// orderings, `op ^ 1` for `EQ`/`NE`.
    pub const fn negate_flt(self) -> Option<Self> {
        if self.is_ordering() {
            Self::from_u8(self as u8 ^ 5)
        } else {
            self.negate_int()
        }
    }

    /// The compare with its operands swapped (`a < b` ⇔ `b > a`): `op ^ 3` for orderings.
    pub const fn swapped(self) -> Option<Self> {
        if self.is_ordering() {
            Self::from_u8(self as u8 ^ 3)
        } else if self.is_compare() {
            Some(self)
        } else {
            None
        }
    }

    /// The store matching a load (`FLOAD`→`FSTORE`, …, `XLOAD`→`XSTORE`).
    pub const fn store_of(self) -> Option<Self> {
        match self {
            Self::FLOAD | Self::ALOAD | Self::ILOAD | Self::XLOAD => Self::from_u8(self as u8 + 4),
            _ => None,
        }
    }

    /// The sink pass can move this allocation into exit snapshots.
    pub const fn is_sinkable(self) -> bool {
        self.info().flags & flag::SINK != 0
    }


    /// Execution may trigger a collection, invalidating a preceding write barrier.
    pub const fn may_collect(self) -> bool {
        self.info().flags & flag::GC != 0
    }

    /// A runtime boundary for frame and thread memory, including non-allocating helpers.
    pub const fn is_call_point(self) -> bool {
        self.may_collect() || self.is_call()
    }

    /// A scalar memory store whose operands are the destination and the stored value.
    pub const fn is_memory_store(self) -> bool {
        self.info().flags & flag::STORE != 0
    }

    /// A sequentially consistent access to an aligned buffer element; an ordering barrier.
    pub const fn is_atomic(self) -> bool {
        matches!(self, Self::ATLOAD | Self::ATSTORE | Self::ATADD | Self::ATSUB | Self::ATAND
            | Self::ATOR | Self::ATXOR | Self::ATXCHG | Self::ATCAS)
    }

    /// True for helper calls (`CALLN` through `CALLS`).
    pub const fn is_call(self) -> bool {
        self.info().flags & flag::HELPER != 0
    }
}

/// Outcome guarded by a `DPROBE`. An absence probe succeeds only on an empty bucket.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum DictProbeKind {
    /// Return the physical entry index on an identity hit.
    Entry,
    /// Return the bucket on an identity hit, for deletion.
    Bucket,
    /// Return the EMPTY sentinel on a complete miss; exit on any possible match.
    Absent,
}

/// Compile-time table layout of a `DPROBE`.
#[derive(Clone, Copy)]
pub(crate) struct DictProbeLayout {
    /// Log2 of the number of bytes in an index-table slot.
    pub width_log: u8,
    /// Whether entries hold an explicit hash word before the key and value.
    pub general: bool,
    /// On success, returns the entry index, its bucket, or the table's EMPTY sentinel.
    pub kind: DictProbeKind,
}

impl DictProbeLayout {
    pub const fn for_table(slots: usize, general: bool, kind: DictProbeKind) -> Option<Self> {
        let width_log = match slots {
            1..=256 => 0,
            257..=65_536 => 1,
            65_537..=4_294_967_296 => 2,
            _ => return None,
        };
        Some(Self {
            width_log,
            general,
            kind,
        })
    }

    pub const fn bits(self) -> u32 {
        self.width_log as u32 | ((self.general as u32) << 2) | ((self.kind as u32) << 3)
    }

    pub const fn width(self) -> u32 {
        1 << self.width_log
    }

    pub const fn dummy(self) -> u32 {
        (u32::MAX >> (32 - 8 * self.width())) - 1
    }

    pub const fn bucket_type(self) -> crate::ir::IrType {
        use crate::ir::IrType;
        match self.width_log {
            0 => IrType::U8,
            1 => IrType::U16,
            _ => IrType::U32,
        }
    }

    pub const fn slot_bounds(self) -> (i64, i64) {
        let upper = 1_i64 << (8 * self.width());
        let lower = if self.width_log == 0 {
            0
        } else {
            // The preceding encoding has half as many bits.
            1_i64 << (4 * self.width())
        };
        (lower, upper)
    }
}

/// The operands encoded by `DPROBE`'s `CARG` chain.
pub(crate) struct DictProbeArgs {
    pub indices: crate::ir::IrRef,
    pub key: crate::ir::IrRef,
    pub hash: crate::ir::IrRef,
    pub mask: crate::ir::IrRef,
    pub layout: DictProbeLayout,
}

impl DictProbeArgs {
    pub fn decode(buf: &crate::ir::IrBuf, tail: crate::ir::IrRef) -> Option<Self> {
        use crate::ir::IrType;

        let tail = buf.ins(tail);
        let mask = buf.ins(tail.ref1());
        let hash = buf.ins(mask.ref1());
        let key = buf.ins(hash.ref1());
        let flags = tail.ref2();
        if tail.op() != IrOp::CARG
            || mask.op() != IrOp::CARG
            || hash.op() != IrOp::CARG
            || key.op() != IrOp::CARG
            || buf.ty(key.ref1()).base() != IrType::PTR
            || buf.ty(key.ref2()).base() != IrType::VAL
            || buf.ty(hash.ref2()).base() != IrType::I64
            || buf.ty(mask.ref2()).base() != IrType::I64
            || buf.op(flags) != IrOp::K32
            || buf.ty(flags) != IrType::U32
        {
            return None;
        }
        let bits = buf.const_raw(flags)?;
        if bits & 3 == 3 {
            return None;
        }
        let layout = DictProbeLayout {
            width_log: (bits & 3) as u8,
            general: bits & 4 != 0,
            kind: match bits >> 3 {
                0 => DictProbeKind::Entry,
                1 => DictProbeKind::Bucket,
                2 => DictProbeKind::Absent,
                _ => return None,
            },
        };
        Some(Self {
            indices: key.ref1(),
            key: key.ref2(),
            hash: hash.ref2(),
            mask: mask.ref2(),
            layout,
        })
    }
}

/// The stride and word offsets of the VM's JS collection entry.
#[derive(Clone, Copy)]
pub(crate) struct TableProbeLayout {
    pub stride_log: u8,
    pub key_offset: u8,
    pub hash_offset: u8,
    /// How an entry is found to hold the query.
    pub matching: TableProbeMatch,
    /// Return the bucket on a hit, its one's complement on an empty bucket.
    pub bucket: bool,
}

/// How `TPROBE` decides that an entry holds the query.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TableProbeMatch {
    /// Equal hashes and equal key bits; equal hashes with different key bits exit (a string
    /// whose content needs comparing).
    Exact = 0,
    /// Bit equality decides SameValueZero for this guarded query tag.
    Identity = 1,
    /// The first entry with the query's hash, whose key the trace checks afterwards (a
    /// `BigInt`, which a distinct object of the same value equals). Never exits.
    Hash = 2,
}

impl TableProbeLayout {
    pub fn new(stride: i64, key: i64, hash: i64, matching: TableProbeMatch, bucket: bool) -> Option<Self> {
        let stride = u64::try_from(stride).ok()?;
        let key_offset = u8::try_from(key).ok()?;
        let hash_offset = u8::try_from(hash).ok()?;
        if !stride.is_power_of_two()
            || key_offset == hash_offset
            || [key_offset, hash_offset]
                .into_iter()
                .any(|offset| !offset.is_multiple_of(8) || u64::from(offset) + 8 > stride)
            || stride > 256
        {
            return None;
        }
        Some(Self {
            stride_log: stride.trailing_zeros() as u8,
            key_offset,
            hash_offset,
            matching,
            bucket,
        })
    }

    pub const fn bits(self) -> u32 {
        self.stride_log as u32 | ((self.key_offset as u32) << 8) | ((self.hash_offset as u32) << 16)
            | ((self.matching as u32) << 24) | ((self.bucket as u32) << 26)
    }

    fn decode(bits: u64) -> Option<Self> {
        if bits >> 27 != 0 || bits & 0xff > 8 {
            return None;
        }
        let matching = match bits >> 24 & 3 {
            0 => TableProbeMatch::Exact,
            1 => TableProbeMatch::Identity,
            2 => TableProbeMatch::Hash,
            _ => return None,
        };
        Self::new(1 << (bits & 0xff), (bits >> 8 & 0xff) as i64, (bits >> 16 & 0xff) as i64,
            matching, bits & (1 << 26) != 0)
    }
}

/// The operands encoded by `TPROBE`'s `CARG` chain.
pub(crate) struct TableProbeArgs {
    pub slots: crate::ir::IrRef,
    pub key: crate::ir::IrRef,
    pub hash: crate::ir::IrRef,
    pub mask: crate::ir::IrRef,
    pub layout: TableProbeLayout,
}

impl TableProbeArgs {
    pub fn decode(buf: &crate::ir::IrBuf, tail: crate::ir::IrRef) -> Option<Self> {
        use crate::ir::IrType;

        let tail = buf.ins(tail);
        let mask = buf.ins(tail.ref1());
        let hash = buf.ins(mask.ref1());
        let key = buf.ins(hash.ref1());
        let layout = tail.ref2();
        if tail.op() != IrOp::CARG
            || mask.op() != IrOp::CARG
            || hash.op() != IrOp::CARG
            || key.op() != IrOp::CARG
            || buf.ty(key.ref1()).base() != IrType::PTR
            || buf.ty(key.ref2()).base() != IrType::VAL
            || buf.ty(hash.ref2()).base() != IrType::I64
            || buf.ty(mask.ref2()).base() != IrType::I64
            || buf.op(layout) != IrOp::K32
            || buf.ty(layout) != IrType::U32
        {
            return None;
        }
        Some(Self {
            slots: key.ref1(),
            key: key.ref2(),
            hash: hash.ref2(),
            mask: mask.ref2(),
            layout: TableProbeLayout::decode(buf.const_raw(layout)?)?,
        })
    }
}

/// `SLOAD` flag: tag check and unbox (with the guard bit).
pub const SLOAD_TYPECHECK: u16 = 0x01;
/// `SLOAD` flag: the trace never writes the slot.
pub const SLOAD_READONLY: u16 = 0x02;
/// `SLOAD` flag: inherited from the parent trace's exit.
pub const SLOAD_PARENT: u16 = 0x04;
/// `SLOAD` flag with `PARENT`: side-head scratch for a sunk object, not a frame binding.
pub const SLOAD_INHERIT: u16 = 0x08;
/// `SLOAD` flag: a bool is accepted as an int.
pub const SLOAD_INTS: u16 = 0x10;
/// `SLOAD` flag: the collector can clear this JS fixed slot. Keep the load before any
/// collecting allocation; a backend must not fold it into a later memory operand.
pub const SLOAD_GC_LOCAL: u16 = 0x20;
/// `SLOAD` flag: inherited `INT` value is proved to fit in a signed 32-bit integer (`BoxType::I32`).
pub const SLOAD_I32: u16 = 0x40;
/// All `SLOAD` flags.
pub const SLOAD_MASK: u16 = 0x7f;

/// `XLOAD` width mask: `0` u8, `1` u16, `2` u32, `3` u64.
pub const XLOAD_WIDTH: u16 = 0x03;
/// `XLOAD` flag: never CSE'd or forwarded.
pub const XLOAD_VOLATILE: u16 = 0x04;
/// `XLOAD` flag: read-only memory.
pub const XLOAD_READONLY: u16 = 0x08;
/// `XLOAD` flag: the 64-bit word is a `Value` (typed and guarded like `SLOAD`).
pub const XLOAD_VALUE: u16 = 0x10;
/// `XLOAD` flag: relaxed read of a naturally aligned atomic `i64`; requires `VOLATILE`.
pub const XLOAD_ATOMIC: u16 = 0x20;
/// `XLOAD` flag: a runtime switch only guest code flips (the heap's allocation-observer
/// flag): reused until a `CALLG` or a helper with `Effects::PYTHON`, whatever is stored.
pub const XLOAD_GUEST: u16 = 0x40;
/// All `XLOAD` flags.
pub const XLOAD_MASK: u16 = 0x7f;

/// `UNBOX` op2: accept a bool as an int.
pub const UNBOX_INTS: u16 = 1;

/// `FPMATH` function: floor.
pub const FPM_FLOOR: u16 = 0;
/// `FPMATH` function: ceil.
pub const FPM_CEIL: u16 = 1;
/// `FPMATH` function: truncation toward zero.
pub const FPM_TRUNC: u16 = 2;
/// `FPMATH` function: square root.
pub const FPM_SQRT: u16 = 3;
/// `FPMATH` function: round to the nearest binary32 (ties to even) and widen back, i.e.
/// `F32UNPACK (F32PACK x)` in one op. A NaN stays a NaN (quieted, with its sign and the
/// payload bits binary32 keeps); a `flt` may hold any NaN (jit-ir.md §2).
pub const FPM_F32: u16 = 4;
/// `NEWITER` kind: a `range_iterator` (0 and 1 are the list and tuple iterators).
pub const NEWITER_RANGE: u16 = 2;
/// Names of the `FPMATH` functions, by number.
pub const FPM_NAMES: [&str; 5] = ["floor", "ceil", "trunc", "sqrt", "f32"];

/// The `CONV` mode converting `src` to `dst`.
pub const fn conv_mode(src: crate::ir::IrType, dst: crate::ir::IrType) -> u16 {
    (src.base().0 as u16) | ((dst.base().0 as u16) << 5)
}

/// The source type of a `CONV` mode.
pub const fn conv_src(mode: u16) -> crate::ir::IrType {
    crate::ir::IrType((mode & 0x1f) as u8)
}

/// The destination type of a `CONV` mode.
pub const fn conv_dst(mode: u16) -> crate::ir::IrType {
    crate::ir::IrType(((mode >> 5) & 0x1f) as u8)
}

/// Whether a `CONV` mode is one of the allowed pairs (jit-ir.md §3.2), and whether it needs the
/// guard bit: `Some(true)` mandatory guard, `Some(false)` no guard, `None` not allowed.
pub const fn conv_guard(mode: u16) -> Option<bool> {
    if mode >> 10 != 0 {
        return None;
    }
    let (src, dst) = (conv_src(mode).0, conv_dst(mode).0);
    match (src, dst) {
        (5 | 16, 6) | (4 | 17..=20, 5) | (5 | 14 | 17..=20, 16) | (16, 17..=20) | (6, 21) | (21, 6) => {
            Some(false)
        }
        (6 | 16, 5) => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbering_is_dense_and_named() {
        for (index, op) in IrOp::ALL.iter().enumerate() {
            assert_eq!(*op as usize, index);
            assert_eq!(IrOp::from_u8(index as u8), Some(*op));
            assert_eq!(IrOp::from_name(op.name()), Some(*op));
        }
        assert_eq!(IrOp::from_u8(IrOp::COUNT as u8), None);
    }

    #[test]
    fn compare_flips() {
        assert_eq!(IrOp::LT.negate_int(), Some(IrOp::GE));
        assert_eq!(IrOp::LE.negate_int(), Some(IrOp::GT));
        assert_eq!(IrOp::ULT.negate_int(), Some(IrOp::UGE));
        assert_eq!(IrOp::EQ.negate_int(), Some(IrOp::NE));
        assert_eq!(IrOp::LT.negate_flt(), Some(IrOp::UGE));
        assert_eq!(IrOp::GE.negate_flt(), Some(IrOp::ULT));
        assert_eq!(IrOp::LE.negate_flt(), Some(IrOp::UGT));
        assert_eq!(IrOp::GT.negate_flt(), Some(IrOp::ULE));
        assert_eq!(IrOp::NE.negate_flt(), Some(IrOp::EQ));
        assert_eq!(IrOp::LT.swapped(), Some(IrOp::GT));
        assert_eq!(IrOp::GE.swapped(), Some(IrOp::LE));
        assert_eq!(IrOp::ULE.swapped(), Some(IrOp::UGE));
        assert_eq!(IrOp::ADD.negate_int(), None);
    }

    #[test]
    fn loads_and_stores_line_up() {
        assert_eq!(IrOp::FLOAD.store_of(), Some(IrOp::FSTORE));
        assert_eq!(IrOp::ALOAD.store_of(), Some(IrOp::ASTORE));
        assert_eq!(IrOp::ILOAD.store_of(), Some(IrOp::ISTORE));
        assert_eq!(IrOp::XLOAD.store_of(), Some(IrOp::XSTORE));
        assert_eq!(IrOp::SLOAD.store_of(), None);
    }

    #[test]
    fn table_rows() {
        let add = IrOp::ADDOV.info();
        assert!(add.commutative() && add.guard_required() && add.cse());
        assert!(IrOp::KINT.info().two_slot() && !IrOp::K32.info().two_slot());
        assert!(IrOp::ASTORE.info().side_effect());
        assert!(!IrOp::NEWLIST.info().cse());
        assert_eq!(IrOp::SLOAD.info().op1, Operand::Lit);
        assert!(IrOp::NEG.info().guard_allowed() && !IrOp::NEG.info().guard_required());
    }

    #[test]
    fn conv_modes() {
        use crate::ir::IrType as T;
        let mode = conv_mode(T::INT, T::FLT);
        assert_eq!(conv_src(mode), T::INT);
        assert_eq!(conv_dst(mode), T::FLT);
        assert_eq!(conv_guard(mode), Some(false));
        assert_eq!(conv_guard(conv_mode(T::FLT, T::INT)), Some(true));
        assert_eq!(conv_guard(conv_mode(T::I64, T::INT)), Some(true));
        assert_eq!(conv_guard(conv_mode(T::U32, T::I64)), Some(false));
        assert_eq!(conv_guard(conv_mode(T::I64, T::U16)), Some(false));
        assert_eq!(conv_guard(conv_mode(T::I64, T::U8)), Some(false));
        assert_eq!(conv_guard(conv_mode(T::STR, T::INT)), None);
    }
}

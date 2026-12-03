//! The opcode table (PLAN.md §2.6, report 08 §4.4): one declarative list that every crate
//! derives its opcode knowledge from.
//!
//! [`for_each_op!`](crate::for_each_op) holds the list. This module feeds it to an internal
//! macro that generates [`Op`], [`Op::from_u8`], [`Op::name`], [`Op::info`] and
//! [`Op::canonical`]. The `vm` crate feeds the same list to its own macro to generate one
//! handler per opcode and both dispatch tables; the `compiler` crate generates its
//! disassembler rows the same way.
//!
//! Numbering:
//!
//! ```text
//! 00        WIDE prefix
//! 01-67     core opcodes, 67 = ENTER (PLAN §2.6 change 1)
//! 68-6d     t-strings and PEP 649 annotation scopes (PLAN §2.6 change 3)
//! 6e-6f     `super().name` without a `super` object (CPython's `LOAD_SUPER_ATTR`)
//! 70-bc     arithmetic: VV 70-7c, VK 80-8c, KV 90-9c, in-place VV a0-ac, in-place VK b0-bc;
//!           af STORE_ATTR_POLY (a quickened form: be-df is full)
//!           7d-7f, 8d-8f, 9d-9f and ad: `JavaScript`/`TypeScript` operations (ae spare)
//! be-df     quickened forms, runtime only (cf and de-df requested by the inline-cache
//!           contract, `docs/contracts/caches.md` §3; c6-ce by the vm for module methods, str
//!           iteration, namespace and polymorphic attributes, native methods, properties and
//!           generators; be-c5 for builtin getset loads, builtin type calls, keyword calls,
//!           str items, native iterators, polymorphic methods and list/dict stores; bd spare)
//! e0-ef     reserved for JIT entry forms
//! f0-f5     quickened JavaScript forms (runtime only)
//! f6        CMP_K: value-producing Python comparison with a constant operand
//! f7-f8     quickened JavaScript immediate add/subtract
//! f9-fa     quickened in-place add/subtract with a constant integer one
//! fb        CALL_METHOD_LEAF: quickened native method call whose hit calls nothing
//! fc        WIDE32: full-width ABC table operands
//! fd-ff     reserved for instrumentation
//! ```
//!
//! Every number not in the table is reserved and invalid; the verifier rejects it.

use core::ops::RangeInclusive;

/// Opcode bytes reserved for JIT entry forms; no [`Op`] uses them.
pub const JIT_OPCODES: RangeInclusive<u8> = 0xe0..=0xef;
/// Anchor byte of a compiled loop (JIT): patched over a loop header.
pub const JLOOP: u8 = 0xe0;
/// Anchor byte of a compiled function entry (JIT): patched over `ENTER`.
pub const JENTER: u8 = 0xe1;
/// Remaining opcode bytes reserved for instrumentation; no [`Op`] uses them.
pub const INSTRUMENTATION_OPCODES: RangeInclusive<u8> = 0xfd..=0xff;

/// `JS_BR_CMP` C bit 4: `B` is an index into `K` instead of a register.
pub const JS_BR_CMP_CONST: u32 = 1 << 4;

/// How an instruction touches a frame slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Access {
    /// The slot is an input.
    Read,
    /// The slot receives a result.
    Write,
    /// The slot is an input and is overwritten (checked locals, `IMPORT_FROM`).
    ReadWrite,
}

/// Length of a register window, in frame slots starting at the operand.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Span {
    /// Exactly this many slots.
    Fixed(u8),
    /// As many slots as the instruction's [`Role::Count`] operand.
    Count,
    /// Twice the [`Role::Count`] operand: key/value pairs.
    Pairs,
    /// `UNPACK_EX`: the core count, one starred list, then the X-word count.
    UnpackEx,
    /// A call frame (PLAN §2.5 F2): header slots `B-4..B` with the callee at `B-2`, then
    /// [`Role::Count`] arguments from `B`.
    Call,
    /// `CALL_METHOD` (F6): a call frame whose first argument slot holds the receiver or
    /// `NoSelf`, followed by [`Role::Count`] explicit arguments.
    CallMethod,
    /// `CALL_EX`: a call frame header only; arguments come from the packs.
    CallEx,
}

/// Which per-code inline-cache array a site index selects (PLAN §2.6).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum SiteKind {
    /// Attribute sites: loads, stores, deletes and method lookups share one array.
    Attr,
    /// Global-name sites.
    Global,
    /// Call sites.
    Call,
    /// Subscript sites.
    Item,
    /// Iterator sites.
    Iter,
}

/// What one operand field (A, B, C, D or an X word) means.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Role {
    /// Must be zero.
    Unused,
    /// `WIDE` only: high bits of the next instruction's matching field.
    High,
    /// One frame slot.
    Reg(Access),
    /// A contiguous run of frame slots starting at the operand.
    Window(Access, Span),
    /// Index into the code object's constants `K`.
    Const,
    /// Index into the code object's interned names.
    Name,
    /// Index into the code object's cell descriptors.
    Cell,
    /// Index into the inline-cache array of the given kind.
    Site(SiteKind),
    /// Signed immediate: 16 bits in D, 32 with `WIDE`.
    Imm,
    /// Unsigned element or argument count.
    Count,
    /// Opcode-specific flag bits or selector; the verifier knows the valid values.
    Flags,
    /// Signed displacement in words from the next instruction: 16 bits in D, 32 with `WIDE`
    /// or in an X word.
    Jump,
}

impl Role {
    /// Whether an ABC operand can address a full-width table index.
    pub const fn is_table_index(self) -> bool {
        matches!(self, Self::Const | Self::Name | Self::Cell | Self::Site(_))
    }

    /// True when the field is sign-extended on decode.
    pub const fn is_signed(self) -> bool {
        matches!(self, Self::Imm | Self::Jump)
    }
}

/// The core word's format and the role of each field.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Operands {
    /// `op | A << 8 | C << 16 | B << 24`, each field 8 bits (16 with `WIDE`).
    Abc {
        /// Role of A.
        a: Role,
        /// Role of B.
        b: Role,
        /// Role of C.
        c: Role,
    },
    /// `op | A << 8 | D << 16`; D is 16 bits (32 with `WIDE`), signed when its role is.
    Ad {
        /// Role of A.
        a: Role,
        /// Role of D.
        d: Role,
    },
}

/// Static layout of one opcode: operand roles and the optional X word.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct OpInfo {
    /// Format and roles of the core word.
    pub operands: Operands,
    /// Role of the single X payload word, if the opcode has one.
    pub x: Option<Role>,
}

/// Builtins `LOAD_COMMON_CONST` loads without a shadowable name lookup. Ids match CPython
/// 3.14's `opcode._common_constants`.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CommonConst {
    /// `AssertionError`.
    AssertionError = 0,
    /// `NotImplementedError`, raised by `__annotate__` for unsupported formats.
    NotImplementedError = 1,
    /// `tuple`.
    Tuple = 2,
    /// `all`.
    All = 3,
    /// `any`.
    Any = 4,
}

impl CommonConst {
    /// The constant with id `id`, or `None` when the id is out of range.
    #[inline(always)]
    pub const fn from_u8(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::AssertionError),
            1 => Some(Self::NotImplementedError),
            2 => Some(Self::Tuple),
            3 => Some(Self::All),
            4 => Some(Self::Any),
            _ => None,
        }
    }
}

// Role shorthands for the table below.
const Z: Role = Role::Unused;
const HI: Role = Role::High;
const R: Role = Role::Reg(Access::Read);
const W: Role = Role::Reg(Access::Write);
const RW: Role = Role::Reg(Access::ReadWrite);
const K: Role = Role::Const;
const N: Role = Role::Name;
const U: Role = Role::Cell;
const IMM: Role = Role::Imm;
const CNT: Role = Role::Count;
const FLG: Role = Role::Flags;
const J: Role = Role::Jump;
const I_ATTR: Role = Role::Site(SiteKind::Attr);
const I_GLOBAL: Role = Role::Site(SiteKind::Global);
const I_CALL: Role = Role::Site(SiteKind::Call);
const I_ITEM: Role = Role::Site(SiteKind::Item);
const I_ITER: Role = Role::Site(SiteKind::Iter);
const RB: Role = Role::Window(Access::Read, Span::Count);
const WB: Role = Role::Window(Access::Write, Span::Count);
const RB_PAIRS: Role = Role::Window(Access::Read, Span::Pairs);
const W_PAIR: Role = Role::Window(Access::Write, Span::Fixed(2));
const W_METHOD: Role = Role::Window(Access::Write, Span::Fixed(3));
const R_PACKS: Role = Role::Window(Access::Read, Span::Fixed(2));
const R_INTERP: Role = Role::Window(Access::Read, Span::Fixed(3));
const RW_IMPORT: Role = Role::Window(Access::ReadWrite, Span::Fixed(2));
const WB_UNPACK_EX: Role = Role::Window(Access::Write, Span::UnpackEx);
const CALL_ARGS: Role = Role::Window(Access::Read, Span::Call);
const METHOD_ARGS: Role = Role::Window(Access::Read, Span::CallMethod);
const EX_ARGS: Role = Role::Window(Access::Read, Span::CallEx);

/// The opcode list: the single source of truth for every opcode's number, mnemonic,
/// operand roles, X word and quickening family.
///
/// `for_each_op!(my_macro)` expands to `my_macro! { rows }`, one row per opcode in
/// ascending numeric order:
///
/// ```text
/// /// doc comment
/// 0x63 CALL [ABC(W, CALL_ARGS, CNT) + I_CALL],
/// 0xd4 CALL_PY_EXACT [ABC(W, CALL_ARGS, CNT) + I_CALL => CALL],
/// ```
///
/// A consumer matches rows with
/// `$( $(#[$attr:meta])* $num:literal $name:ident [ $($layout:tt)* ] ),* $(,)?`.
/// `$name` is the `Op` variant and the mnemonic. The bracketed layout is the format
/// (`ABC` or `AD`) with role shorthands private to `abi`, an optional `+ x_role`, and for
/// quickened opcodes `=> CANONICAL`; consumers that need roles call [`Op::info`](crate::Op::info)
/// instead of reading the tokens.
#[macro_export]
macro_rules! for_each_op {
    ($callback:ident) => {
        $callback! {
            /// Prefix: supplies the high bits of the next instruction's operands.
            0x00 WIDE [ABC(HI, HI, HI)],
            /// Deliberate alignment or debugger point.
            0x01 NOP [AD(Z, Z)],
            /// `R[A] = R[D]` for a source the compiler proved initialized.
            0x02 MOVE [AD(W, R)],
            /// Sets `D` slots from `A` to Unbound.
            0x03 CLEAR [AD(WB, CNT)],
            /// `R[A] = K[D]`.
            0x04 LOAD_CONST [AD(W, K)],
            /// `R[A]` = the exact int D (signed).
            0x05 LOAD_SMALLINT [AD(W, IMM)],
            /// `R[A] = None`.
            0x06 LOAD_NONE [AD(W, Z)],
            /// `R[A]` = `True` when D is 1, `False` when 0.
            0x07 LOAD_BOOL [AD(W, FLG)],
            /// `R[A] = R[D]`, raising `UnboundLocalError` when the local is unbound.
            0x08 LOAD_LOCAL [AD(W, R)],
            /// Deletes local `R[A]`, raising when it is already unbound.
            0x09 DELETE_LOCAL [AD(RW, Z)],
            /// `R[A]` = contents of cell D, raising when empty.
            0x0a LOAD_CELL [AD(W, U)],
            /// Stores `R[D]` into cell A (with GC barrier).
            0x0b STORE_CELL [AD(U, R)],
            /// Empties cell A, raising when already empty.
            0x0c DELETE_CELL [AD(U, Z)],
            /// `R[A]` = the cell object D itself, for building closures.
            0x0d CELL_REF [AD(W, U)],
            /// Replaces local `R[A]` with a cell; flags say whether to keep its value.
            0x0e MAKE_CELL [AD(RW, FLG)],
            /// `R[A]` = function from child code `K[B]` and spec `K[C]` (defaults, annotations,
            /// `__annotate__`, cells).
            0x0f MAKE_FUNCTION [ABC(W, K, K)],
            /// `R[A]` = global or builtin named by global site D.
            0x10 LOAD_GLOBAL [AD(W, I_GLOBAL)],
            /// Stores `R[A]` to the global named by global site D.
            0x11 STORE_GLOBAL [AD(R, I_GLOBAL)],
            /// Deletes the global named by global site D.
            0x12 DELETE_GLOBAL [AD(Z, I_GLOBAL)],
            /// `R[A]` = name D from locals mapping, globals, then builtins.
            0x13 LOAD_NAME [AD(W, N)],
            /// Stores `R[A]` as name D in the locals mapping.
            0x14 STORE_NAME [AD(R, N)],
            /// Deletes name D from the locals mapping.
            0x15 DELETE_NAME [AD(Z, N)],
            /// `R[A] = R[B].name`, name from attribute site C.
            0x16 LOAD_ATTR [ABC(W, R, I_ATTR)],
            /// `R[B].name = R[A]`, name from attribute site C.
            0x17 STORE_ATTR [ABC(R, R, I_ATTR)],
            /// `del R[A].name`, name from attribute site C.
            0x18 DELETE_ATTR [ABC(R, Z, I_ATTR)],
            /// Method lookup on `R[B]`: callable to `R[A]`, receiver or `NoSelf` to `R[A+2]`
            /// (F6); `R[A+1]` is left for the call header.
            0x19 LOAD_METHOD [ABC(W_METHOD, R, I_ATTR)],
            /// `R[A] = R[B][R[C]]`.
            0x1a GET_ITEM [ABC(W, R, R) + I_ITEM],
            /// `R[B][R[C]] = R[A]`.
            0x1b SET_ITEM [ABC(R, R, R) + I_ITEM],
            /// `del R[A][R[B]]`.
            0x1c DEL_ITEM [ABC(R, R, Z) + I_ITEM],
            /// `R[A] = R[B][K[C]]`.
            0x1d GET_ITEM_K [ABC(W, R, K) + I_ITEM],
            /// `R[B][K[C]] = R[A]`.
            0x1e SET_ITEM_K [ABC(R, R, K) + I_ITEM],
            /// `R[A] = +R[D]`.
            0x1f POS [AD(W, R)],
            /// `R[A] = -R[D]`.
            0x20 NEG [AD(W, R)],
            /// `R[A] = ~R[D]`.
            0x21 INVERT [AD(W, R)],
            /// `R[A] = not R[D]`.
            0x22 NOT [AD(W, R)],
            /// `R[A] = bool(R[D])` without a shadowable name lookup.
            0x23 BOOL [AD(W, R)],
            /// `R[A] = R[B] == R[C]`, keeping the rich-comparison result.
            0x24 CMP_EQ [ABC(W, R, R)],
            /// `R[A] = R[B] != R[C]`.
            0x25 CMP_NE [ABC(W, R, R)],
            /// `R[A] = R[B] < R[C]`.
            0x26 CMP_LT [ABC(W, R, R)],
            /// `R[A] = R[B] <= R[C]`.
            0x27 CMP_LE [ABC(W, R, R)],
            /// `R[A] = R[B] > R[C]`.
            0x28 CMP_GT [ABC(W, R, R)],
            /// `R[A] = R[B] >= R[C]`.
            0x29 CMP_GE [ABC(W, R, R)],
            /// `R[A] = R[B] is R[C]`.
            0x2a CMP_IS [ABC(W, R, R)],
            /// `R[A] = R[B] is not R[C]`.
            0x2b CMP_IS_NOT [ABC(W, R, R)],
            /// `R[A] = R[B] in R[C]`.
            0x2c CMP_IN [ABC(W, R, R)],
            /// `R[A] = R[B] not in R[C]`.
            0x2d CMP_NOT_IN [ABC(W, R, R)],
            /// Jump by D when `R[A]` is true.
            0x2e BR_TRUE [AD(R, J)],
            /// Jump by D when `R[A]` is false.
            0x2f BR_FALSE [AD(R, J)],
            /// Jump by D; backward jumps poll.
            0x30 JMP [AD(Z, J)],
            /// Compare `R[A]` with `R[B]` as `CmpFlags` C says and jump by X when taken.
            0x31 BR_CMP_VV [ABC(R, R, FLG) + J],
            /// Compare `R[A]` with `K[B]` as `CmpFlags` C says and jump by X when taken.
            0x32 BR_CMP_VK [ABC(R, K, FLG) + J],
            /// `R[A] = iter(R[D])`.
            0x33 GET_ITER [AD(W, R) + I_ITER],
            /// `R[A] = next(R[B])` and jump by X (back to the loop body); falls through when the
            /// iterator is exhausted. Sits at the bottom of a `for` loop, so it is the back-edge.
            0x34 ITER_NEXT [ABC(W, R, I_ITER) + J],
            /// `R[A] = aiter(R[D])`.
            0x35 GET_AITER [AD(W, R) + I_ITER],
            /// `R[A]` = the await iterator of `anext(R[B])`; jumps by X only when `anext` raises
            /// `StopAsyncIteration` synchronously. The awaiting is the delegation loop that follows.
            0x36 AITER_NEXT [ABC(W, R, I_ITER) + J],
            /// Yields `R[A]`; on resume the sent value goes to `R[B]`.
            0x37 YIELD [ABC(R, W, FLG)],
            /// `R[A]` = the awaitable's iterator for `R[D]`.
            0x38 GET_AWAITABLE [AD(W, R)],
            /// Sends `R[C]` into delegate `R[B]`; on completion stores the result in `R[A]` and
            /// jumps by X.
            0x39 SEND [ABC(W, R, R) + J],
            /// Generator or coroutine resume point; the sent value goes to `R[A]`.
            0x3a RESUME [AD(W, FLG)],
            /// Returns `R[A]`.
            0x3b RETURN [AD(R, Z)],
            /// Returns `None`.
            0x3c RETURN_NONE [AD(Z, Z)],
            /// `raise R[A] from R[B]`; flags say which operands are present.
            0x3d RAISE [ABC(R, R, FLG)],
            /// Re-raises the exception state in `R[A]`.
            0x3e RERAISE [AD(R, FLG)],
            /// Enters an exception handler: saves the previous handled exception to `R[A]` and
            /// makes `R[D]` (where the unwinder stored the exception) the handled one.
            0x3f EXC_ENTER [AD(W, R)],
            /// Restores the handled exception saved in `R[A]`.
            0x40 EXC_LEAVE [AD(R, Z)],
            /// `R[A]` = whether exception `R[B]` matches `except R[C]`.
            0x41 EXC_MATCH [ABC(W, R, R)],
            /// `except*` split of `R[B]` by `R[C]`: match to `R[A]`, rest to `R[A+1]`.
            0x42 EXC_GROUP_SPLIT [ABC(W_PAIR, R, R)],
            /// Merges re-raised `R[C]` into original group `R[B]`, result to `R[A]`.
            0x43 EXC_GROUP_MERGE [ABC(W, R, R)],
            /// `with` entry on `R[D]`: exit callable to `R[A]`, entered value to `R[A+1]`.
            0x44 WITH_ENTER [AD(W_PAIR, R)],
            /// Calls exit `R[B]` with exception context `R[C]`; raw result to `R[A]`.
            0x45 WITH_EXIT [ABC(W, R, R)],
            /// `async with` entry on `R[D]`: exit callable to `R[A]`, the await iterator of
            /// `__aenter__()` to `R[A+1]`.
            0x46 ASYNC_WITH_ENTER [AD(W_PAIR, R)],
            /// Calls async exit `R[B]` with context `R[C]`; the result's await iterator to `R[A]`.
            0x47 ASYNC_WITH_EXIT [ABC(W, R, R)],
            /// `R[A]` = list of the C slots from `R[B]`.
            0x48 BUILD_LIST [ABC(W, RB, CNT)],
            /// `R[A]` = tuple of the C slots from `R[B]`.
            0x49 BUILD_TUPLE [ABC(W, RB, CNT)],
            /// `R[A]` = set of the C slots from `R[B]`.
            0x4a BUILD_SET [ABC(W, RB, CNT)],
            /// `R[A]` = dict of the C key/value pairs from `R[B]`.
            0x4b BUILD_DICT [ABC(W, RB_PAIRS, CNT)],
            /// `R[A]` = concatenation of the C exact strings from `R[B]`.
            0x4c BUILD_STR [ABC(W, RB, CNT)],
            /// `R[A]` = slice of the C (2 or 3) slots from `R[B]`.
            0x4d BUILD_SLICE [ABC(W, RB, CNT)],
            /// Appends `R[D]` to comprehension list `R[A]`.
            0x4e LIST_APPEND [AD(R, R)],
            /// Adds `R[D]` to comprehension set `R[A]`.
            0x4f SET_ADD [AD(R, R)],
            /// `R[A][R[B]] = R[C]` on a comprehension dict.
            0x50 DICT_SET [ABC(R, R, R)],
            /// `R[A].extend(R[D])` for `*` in displays.
            0x51 LIST_EXTEND [AD(R, R)],
            /// `R[A].update(R[D])` for `*` in set displays.
            0x52 SET_UPDATE [AD(R, R)],
            /// `R[A].update(R[D])` for `**` in dict displays.
            0x53 DICT_UPDATE [AD(R, R)],
            /// Merges `**R[D]` into call keywords `R[A]`: string keys, no duplicates.
            0x54 DICT_MERGE [AD(R, R)],
            /// Unpacks exactly C items of `R[B]` into the slots from `R[A]`.
            0x55 UNPACK [ABC(WB, R, CNT)],
            /// Starred unpack of `R[B]`: C items, a list, then X items into slots from `R[A]`.
            0x56 UNPACK_EX [ABC(WB_UNPACK_EX, R, CNT) + CNT],
            /// `R[A] = format(R[B], R[C])`; X holds the conversion and has-spec flags.
            0x57 FORMAT_VALUE [ABC(W, R, R) + FLG],
            /// `R[A] = __import__(name X, fromlist R[B], level C >> 2)`; `C & 3` is the PEP 810
            /// mode: 0 plain, 1 `lazy`, 2 forced eager.
            0x58 IMPORT_NAME [ABC(W, R, FLG) + N],
            /// `R[A]` = attribute D of the module staged in `R[A+1]`.
            0x59 IMPORT_FROM [AD(RW_IMPORT, N)],
            /// `from R[A] import *` into the locals mapping.
            0x5a IMPORT_STAR [AD(R, Z)],
            /// `R[A]` = builtins `__build_class__`, through global site D.
            0x5b LOAD_BUILD_CLASS [AD(W, I_GLOBAL)],
            /// Raises `AssertionError(R[A])`; a flag marks an omitted message.
            0x5c ASSERT_FAIL [AD(R, FLG)],
            /// `R[A]` = whether `R[D]` is eligible for a sequence pattern.
            0x5d MATCH_SEQUENCE [AD(W, R)],
            /// `R[A]` = whether `R[D]` is eligible for a mapping pattern.
            0x5e MATCH_MAPPING [AD(W, R)],
            /// `R[A]` = tuple of `R[B]`'s values for keys `R[C]`, or `None`.
            0x5f MATCH_KEYS [ABC(W, R, R)],
            /// `R[A]` = class-pattern attributes of `R[B]` against class `R[C]` and spec `K[X]`,
            /// or `None`.
            0x60 MATCH_CLASS [ABC(W, R, R) + K],
            /// `R[A] = len(R[D])` without a shadowable name lookup.
            0x61 GET_LEN [AD(W, R)],
            /// Copies C slots from `R[B]` to `R[A]`, overlap-safe.
            0x62 COPY_RANGE [ABC(WB, RB, CNT)],
            /// Calls the frame at B with C positional arguments; result to `R[A]`.
            0x63 CALL [ABC(W, CALL_ARGS, CNT) + I_CALL],
            /// Calls with C values, the trailing ones named by the call site's keyword tuple.
            0x64 CALL_KW [ABC(W, CALL_ARGS, CNT) + I_CALL],
            /// Calls a `LOAD_METHOD` result: receiver or `NoSelf` at B, C explicit arguments.
            0x65 CALL_METHOD [ABC(W, METHOD_ARGS, CNT) + I_CALL],
            /// Calls the frame at B with `*R[C]` and `**R[C+1]`.
            0x66 CALL_EX [ABC(W, EX_ARGS, R_PACKS) + I_CALL],
            /// First instruction of every code object: stack check, locals to Unbound (F3).
            0x67 ENTER [AD(Z, Z)],
            /// `R[A]` = `Template` of the strings tuple `K[X]` and the C interpolations from
            /// `R[B]`.
            0x68 BUILD_TEMPLATE [ABC(W, RB, CNT) + K],
            /// `R[A]` = `Interpolation(R[B], R[B+1], conversion C, R[B+2])`: value, expression
            /// text, format spec (`''` when absent). C: 0 none, 1 `s`, 2 `r`, 3 `a`.
            0x69 BUILD_INTERPOLATION [ABC(W, R_INTERP, FLG)],
            /// `R[A]` = the current locals mapping (class bodies capture it for PEP 649).
            0x6a LOAD_LOCALS [AD(W, Z)],
            /// `R[A]` = name C from mapping `R[B]`, else globals, else builtins.
            0x6b LOAD_FROM_DICT_OR_GLOBALS [ABC(W, R, N)],
            /// `R[A]` = name X from mapping `R[B]`, else the contents of cell C.
            0x6c LOAD_FROM_DICT_OR_DEREF [ABC(W, R, U) + N],
            /// `R[A]` = the builtin selected by `CommonConst` id D.
            0x6d LOAD_COMMON_CONST [AD(W, FLG)],
            /// `R[A]` = attribute C of `super(…)` without building it: `R[B]` is the loaded
            /// `super`, `R[B+1]` and `R[B+2]` the class and object (`__class__` and the first
            /// argument for `super()`). X: 0 for `super()`, 1 for `super(R[B+1], R[B+2])`.
            0x6e LOAD_SUPER_ATTR [ABC(W, R_INTERP, I_ATTR) + FLG],
            /// `LOAD_SUPER_ATTR` for a method call (F6): the callable to `R[A]` and the object
            /// or `NoSelf` to `R[A+2]`, as `LOAD_METHOD` leaves them.
            0x6f LOAD_SUPER_METHOD [ABC(W_METHOD, R_INTERP, I_ATTR) + FLG],
            /// `R[A] = R[B] + R[C]`.
            0x70 ADDVV [ABC(W, R, R)],
            /// `R[A] = R[B] - R[C]`.
            0x71 SUBVV [ABC(W, R, R)],
            /// `R[A] = R[B] * R[C]`.
            0x72 MULVV [ABC(W, R, R)],
            /// `R[A] = R[B] @ R[C]`.
            0x73 MATMULVV [ABC(W, R, R)],
            /// `R[A] = R[B] / R[C]`.
            0x74 TRUEDIVVV [ABC(W, R, R)],
            /// `R[A] = R[B] // R[C]`.
            0x75 FLOORDIVVV [ABC(W, R, R)],
            /// `R[A] = R[B] % R[C]`.
            0x76 MODVV [ABC(W, R, R)],
            /// `R[A] = R[B] ** R[C]`.
            0x77 POWVV [ABC(W, R, R)],
            /// `R[A] = R[B] << R[C]`.
            0x78 LSHIFTVV [ABC(W, R, R)],
            /// `R[A] = R[B] >> R[C]`.
            0x79 RSHIFTVV [ABC(W, R, R)],
            /// `R[A] = R[B] & R[C]`.
            0x7a ANDVV [ABC(W, R, R)],
            /// `R[A] = R[B] ^ R[C]`.
            0x7b XORVV [ABC(W, R, R)],
            /// `R[A] = R[B] | R[C]`.
            0x7c ORVV [ABC(W, R, R)],
            /// `R[A]` = `JavaScript` binary operator X (`JS_OP_*`) applied to `R[B]` and `R[C]`.
            0x7d JS_BINOP [ABC(W, R, R) + FLG],
            /// `R[A]` = `JavaScript` binary operator X (`JS_OP_*`) applied to `R[B]` and `K[C]`;
            /// X bit 5 puts the constant on the left.
            0x7e JS_BINOP_K [ABC(W, R, K) + FLG],
            /// `R[A]` = `JavaScript` unary operator C (`JS_UNARY_*`) applied to `R[B]`.
            0x7f JS_UNARY [ABC(W, R, FLG)],
            /// `R[A] = R[B] + K[C]`.
            0x80 ADDVK [ABC(W, R, K)],
            /// `R[A] = R[B] - K[C]`.
            0x81 SUBVK [ABC(W, R, K)],
            /// `R[A] = R[B] * K[C]`.
            0x82 MULVK [ABC(W, R, K)],
            /// `R[A] = R[B] @ K[C]`.
            0x83 MATMULVK [ABC(W, R, K)],
            /// `R[A] = R[B] / K[C]`.
            0x84 TRUEDIVVK [ABC(W, R, K)],
            /// `R[A] = R[B] // K[C]`.
            0x85 FLOORDIVVK [ABC(W, R, K)],
            /// `R[A] = R[B] % K[C]`.
            0x86 MODVK [ABC(W, R, K)],
            /// `R[A] = R[B] ** K[C]`.
            0x87 POWVK [ABC(W, R, K)],
            /// `R[A] = R[B] << K[C]`.
            0x88 LSHIFTVK [ABC(W, R, K)],
            /// `R[A] = R[B] >> K[C]`.
            0x89 RSHIFTVK [ABC(W, R, K)],
            /// `R[A] = R[B] & K[C]`.
            0x8a ANDVK [ABC(W, R, K)],
            /// `R[A] = R[B] ^ K[C]`.
            0x8b XORVK [ABC(W, R, K)],
            /// `R[A] = R[B] | K[C]`.
            0x8c ORVK [ABC(W, R, K)],
            /// Jump by X when the `JavaScript` truthiness of `R[A]` equals B (1: truthy, 0: falsy).
            0x8d JS_BR_TRUTHY [ABC(R, FLG, Z) + J],
            /// Compare `R[A]` with `R[B]` as `JavaScript` comparison C says
            /// (`JS_BR_CMP_* << 1 | sense`) and jump by X when taken. C bit 4 selects
            /// `K[B]` instead of `R[B]`; bit 5 then puts the constant on the left.
            0x8e JS_BR_CMP [ABC(R, R, FLG) + J],
            /// `R[A]` = `JavaScript` property `R[B].name`, name from attribute site C; a miss
            /// yields `undefined`.
            0x8f JS_GET_PROP [ABC(W, R, I_ATTR)],
            /// `R[A] = K[C] + R[B]`.
            0x90 ADDKV [ABC(W, R, K)],
            /// `R[A] = K[C] - R[B]`.
            0x91 SUBKV [ABC(W, R, K)],
            /// `R[A] = K[C] * R[B]`.
            0x92 MULKV [ABC(W, R, K)],
            /// `R[A] = K[C] @ R[B]`.
            0x93 MATMULKV [ABC(W, R, K)],
            /// `R[A] = K[C] / R[B]`.
            0x94 TRUEDIVKV [ABC(W, R, K)],
            /// `R[A] = K[C] // R[B]`.
            0x95 FLOORDIVKV [ABC(W, R, K)],
            /// `R[A] = K[C] % R[B]`.
            0x96 MODKV [ABC(W, R, K)],
            /// `R[A] = K[C] ** R[B]`.
            0x97 POWKV [ABC(W, R, K)],
            /// `R[A] = K[C] << R[B]`.
            0x98 LSHIFTKV [ABC(W, R, K)],
            /// `R[A] = K[C] >> R[B]`.
            0x99 RSHIFTKV [ABC(W, R, K)],
            /// `R[A] = K[C] & R[B]`.
            0x9a ANDKV [ABC(W, R, K)],
            /// `R[A] = K[C] ^ R[B]`.
            0x9b XORKV [ABC(W, R, K)],
            /// `R[A] = K[C] | R[B]`.
            0x9c ORKV [ABC(W, R, K)],
            /// `JavaScript` property store `R[B].name = R[A]`, name from attribute site C; on a
            /// field site (`Sites::fields`) it defines the class field instead of assigning.
            0x9d JS_SET_PROP [ABC(R, R, I_ATTR)],
            /// `JavaScript` method lookup on `R[B]`: callable to `R[A]`, receiver or `NoSelf` to
            /// `R[A+2]` (F6), as `LOAD_METHOD` leaves them; name from attribute site C.
            0x9e JS_LOAD_METHOD [ABC(W_METHOD, R, I_ATTR)],
            /// `R[A]` = `JavaScript` element `R[B][R[C]]`; a miss yields `undefined`.
            0x9f JS_GET_ELEM [ABC(W, R, R) + I_ITEM],
            /// `R[A] = R[B] += R[C]` (`__iadd__` first).
            0xa0 IADDVV [ABC(W, R, R)],
            /// `R[A] = R[B] -= R[C]`.
            0xa1 ISUBVV [ABC(W, R, R)],
            /// `R[A] = R[B] *= R[C]`.
            0xa2 IMULVV [ABC(W, R, R)],
            /// `R[A] = R[B] @= R[C]`.
            0xa3 IMATMULVV [ABC(W, R, R)],
            /// `R[A] = R[B] /= R[C]`.
            0xa4 ITRUEDIVVV [ABC(W, R, R)],
            /// `R[A] = R[B] //= R[C]`.
            0xa5 IFLOORDIVVV [ABC(W, R, R)],
            /// `R[A] = R[B] %= R[C]`.
            0xa6 IMODVV [ABC(W, R, R)],
            /// `R[A] = R[B] **= R[C]`.
            0xa7 IPOWVV [ABC(W, R, R)],
            /// `R[A] = R[B] <<= R[C]`.
            0xa8 ILSHIFTVV [ABC(W, R, R)],
            /// `R[A] = R[B] >>= R[C]`.
            0xa9 IRSHIFTVV [ABC(W, R, R)],
            /// `R[A] = R[B] &= R[C]`.
            0xaa IANDVV [ABC(W, R, R)],
            /// `R[A] = R[B] ^= R[C]`.
            0xab IXORVV [ABC(W, R, R)],
            /// `R[A] = R[B] |= R[C]`.
            0xac IORVV [ABC(W, R, R)],
            /// `JavaScript` element store `R[B][R[C]] = R[A]`.
            0xad JS_SET_ELEM [ABC(R, R, R) + I_ITEM],
            /// Fresh exact dict with ordered keys from `K[X]` and values `R[B..B+C]`.
            0xae BUILD_DICT_SHAPE [ABC(W, RB, CNT) + K],
            /// Quickened `STORE_ATTR`: 2–4-way polymorphic cache keyed by the receiver's type
            /// version, each entry an inline-value or slot-field store (ADR 0018's entries).
            /// In the last spare byte of the arithmetic block: the quickened range is full.
            0xaf STORE_ATTR_POLY [ABC(R, R, I_ATTR) => STORE_ATTR],
            /// `R[A] = R[B] += K[C]` (`__iadd__` first).
            0xb0 IADDVK [ABC(W, R, K)],
            /// `R[A] = R[B] -= K[C]`.
            0xb1 ISUBVK [ABC(W, R, K)],
            /// `R[A] = R[B] *= K[C]`.
            0xb2 IMULVK [ABC(W, R, K)],
            /// `R[A] = R[B] @= K[C]`.
            0xb3 IMATMULVK [ABC(W, R, K)],
            /// `R[A] = R[B] /= K[C]`.
            0xb4 ITRUEDIVVK [ABC(W, R, K)],
            /// `R[A] = R[B] //= K[C]`.
            0xb5 IFLOORDIVVK [ABC(W, R, K)],
            /// `R[A] = R[B] %= K[C]`.
            0xb6 IMODVK [ABC(W, R, K)],
            /// `R[A] = R[B] **= K[C]`.
            0xb7 IPOWVK [ABC(W, R, K)],
            /// `R[A] = R[B] <<= K[C]`.
            0xb8 ILSHIFTVK [ABC(W, R, K)],
            /// `R[A] = R[B] >>= K[C]`.
            0xb9 IRSHIFTVK [ABC(W, R, K)],
            /// `R[A] = R[B] &= K[C]`.
            0xba IANDVK [ABC(W, R, K)],
            /// `R[A] = R[B] ^= K[C]`.
            0xbb IXORVK [ABC(W, R, K)],
            /// `R[A] = R[B] |= K[C]`.
            0xbc IORVK [ABC(W, R, K)],
            /// Try `len([pure_int for x in range_object if x & (1 << bit)])`.
            /// A is the evaluated callable; B is the iterable. C is `bit | (46 - item_bits) << 6`;
            /// `item_bits` bounds the magnitude of x for the compiler's proof of `pure_int`.
            /// On a hit replace A with the count and jump by X. On a miss leave A alone.
            0xbd TRY_COUNT_RANGE_BIT [ABC(RW, R, FLG) + J],
            /// Quickened `LOAD_ATTR`: a builtin getset descriptor read through its native getter.
            0xbe LOAD_ATTR_GETSET [ABC(W, R, I_ATTR) => LOAD_ATTR],
            /// Quickened `CALL`: an exact builtin type constructed through its direct native
            /// entry.
            0xbf CALL_BUILTIN_TYPE [ABC(W, CALL_ARGS, CNT) + I_CALL => CALL],
            /// Quickened `CALL_KW`: a Python function entered with a cached keyword permutation.
            0xc0 CALL_KW_PY_EXACT [ABC(W, CALL_ARGS, CNT) + I_CALL => CALL_KW],
            /// Quickened `GET_ITEM`: exact str indexed by a small int.
            0xc1 GET_ITEM_STR_INT [ABC(W, R, R) + I_ITEM => GET_ITEM],
            /// Quickened `ITER_NEXT`: exact native iterator advanced through its next hook.
            0xc2 ITER_NEXT_NATIVE [ABC(W, R, I_ITER) + J => ITER_NEXT],
            /// Quickened `LOAD_METHOD`: up to four receiver types cached per site.
            0xc3 LOAD_METHOD_POLY [ABC(W_METHOD, R, I_ATTR) => LOAD_METHOD],
            /// Quickened `SET_ITEM`: exact dict with a key hashed without running Python.
            0xc4 SET_ITEM_DICT [ABC(R, R, R) + I_ITEM => SET_ITEM],
            /// Quickened `SET_ITEM`: exact list with a small-int index.
            0xc5 SET_ITEM_LIST_INT [ABC(R, R, R) + I_ITEM => SET_ITEM],
            /// Quickened `LOAD_METHOD`: module attribute guarded by the namespace keys version;
            /// writes the value and `NoSelf`.
            0xc6 LOAD_METHOD_MODULE [ABC(W_METHOD, R, I_ATTR) => LOAD_METHOD],
            /// Quickened `ITER_NEXT`: exact str iterator yielding the shared one-character
            /// strings.
            0xc7 ITER_NEXT_STR [ABC(W, R, I_ITER) + J => ITER_NEXT],
            /// Quickened `STORE_ATTR`: store into the receiver's materialised `__dict__`, guarded
            /// by type version plus namespace keys version.
            0xc8 STORE_ATTR_NAMESPACE [ABC(R, R, I_ATTR) => STORE_ATTR],
            /// Quickened `LOAD_ATTR`: entry of the receiver's materialised `__dict__`, guarded by
            /// type version plus namespace keys version.
            0xc9 LOAD_ATTR_NAMESPACE [ABC(W, R, I_ATTR) => LOAD_ATTR],
            /// Quickened `LOAD_ATTR`: 2–4-way polymorphic cache keyed by the receiver's type
            /// version.
            0xca LOAD_ATTR_POLY [ABC(W, R, I_ATTR) => LOAD_ATTR],
            /// Quickened `CALL_METHOD`: method-descriptor call guarded by descriptor identity
            /// and the receiver's exact type, calling the native method body directly.
            0xcb CALL_METHOD_NATIVE [ABC(W, METHOD_ARGS, CNT) + I_CALL => CALL_METHOD],
            /// Quickened `STORE_ATTR`: type-version guard, then the Python property setter runs
            /// as an ordinary frame in the current driver.
            0xcc STORE_ATTR_PROPERTY [ABC(R, R, I_ATTR) => STORE_ATTR],
            /// Quickened `LOAD_ATTR`: type-version guard, then the Python property getter runs
            /// as an ordinary frame in the current driver.
            0xcd LOAD_ATTR_PROPERTY [ABC(W, R, I_ATTR) => LOAD_ATTR],
            /// Quickened `ITER_NEXT`: exact generator, resumed in the current driver.
            0xce ITER_NEXT_GEN [ABC(W, R, I_ITER) + J => ITER_NEXT],
            /// Quickened `LOAD_ATTR`: attribute found on the type with no instance shadowing;
            /// type-version guard, value cached in the site.
            0xcf LOAD_ATTR_CLASS [ABC(W, R, I_ATTR) => LOAD_ATTR],
            /// Quickened `LOAD_ATTR`: guarded slot load at a cached offset.
            0xd0 LOAD_ATTR_SLOT [ABC(W, R, I_ATTR) => LOAD_ATTR],
            /// Quickened `LOAD_ATTR`: guarded load from the instance's inline values.
            0xd1 LOAD_ATTR_DICT [ABC(W, R, I_ATTR) => LOAD_ATTR],
            /// Quickened `STORE_ATTR`: guarded slot store with barrier.
            0xd2 STORE_ATTR_SLOT [ABC(R, R, I_ATTR) => STORE_ATTR],
            /// Quickened `LOAD_GLOBAL`: dict identity and keys-version guard, then reload.
            0xd3 LOAD_GLOBAL_CACHED [AD(W, I_GLOBAL) => LOAD_GLOBAL],
            /// Quickened `CALL`: exact Python function with matching positional arity.
            0xd4 CALL_PY_EXACT [ABC(W, CALL_ARGS, CNT) + I_CALL => CALL],
            /// Quickened `CALL`: exact native function.
            0xd5 CALL_NATIVE [ABC(W, CALL_ARGS, CNT) + I_CALL => CALL],
            /// Quickened `CALL_METHOD`: exact Python function callee.
            0xd6 CALL_METHOD_PY_EXACT [ABC(W, METHOD_ARGS, CNT) + I_CALL => CALL_METHOD],
            /// Quickened `GET_ITEM`: exact list indexed by an immediate int.
            0xd7 GET_ITEM_LIST_INT [ABC(W, R, R) + I_ITEM => GET_ITEM],
            /// Quickened `GET_ITEM`: exact tuple indexed by an immediate int.
            0xd8 GET_ITEM_TUPLE_INT [ABC(W, R, R) + I_ITEM => GET_ITEM],
            /// Quickened `ITER_NEXT`: exact list iterator.
            0xd9 ITER_NEXT_LIST [ABC(W, R, I_ITER) + J => ITER_NEXT],
            /// Quickened `ITER_NEXT`: exact tuple iterator.
            0xda ITER_NEXT_TUPLE [ABC(W, R, I_ITER) + J => ITER_NEXT],
            /// Quickened `ITER_NEXT`: exact range iterator.
            0xdb ITER_NEXT_RANGE [ABC(W, R, I_ITER) + J => ITER_NEXT],
            /// Quickened `LOAD_METHOD`: plain function found on the type, no bound object.
            0xdc LOAD_METHOD_FUNC [ABC(W_METHOD, R, I_ATTR) => LOAD_METHOD],
            /// Quickened `GET_ITEM`: exact dict with guarded key.
            0xdd GET_ITEM_DICT [ABC(W, R, R) + I_ITEM => GET_ITEM],
            /// Quickened `STORE_ATTR`: guarded store into the instance's inline values.
            0xde STORE_ATTR_DICT [ABC(R, R, I_ATTR) => STORE_ATTR],
            /// Quickened `LOAD_ATTR`: module attribute; namespace keys-version guard and
            /// cached entry index.
            0xdf LOAD_ATTR_MODULE [ABC(W, R, I_ATTR) => LOAD_ATTR],
            /// Quickened JavaScript property load: guarded live instance or dict entry.
            0xf0 JS_GET_PROP_CACHED [ABC(W, R, I_ATTR) => JS_GET_PROP],
            /// Quickened JavaScript property overwrite: guarded instance or dict entry.
            0xf1 JS_SET_PROP_CACHED [ABC(R, R, I_ATTR) => JS_SET_PROP],
            /// Quickened JavaScript method load, including guarded prototype entries.
            0xf2 JS_LOAD_METHOD_CACHED [ABC(W_METHOD, R, I_ATTR) => JS_LOAD_METHOD],
            /// Quickened JavaScript element load: array index or guarded dict key.
            0xf3 JS_GET_ELEM_CACHED [ABC(W, R, R) + I_ITEM => JS_GET_ELEM],
            /// Quickened JavaScript element overwrite: array index or guarded dict key.
            0xf4 JS_SET_ELEM_CACHED [ABC(R, R, R) + I_ITEM => JS_SET_ELEM],
            /// Quickened JavaScript binary operation on immediate numbers.
            0xf5 JS_BINOP_NUMERIC [ABC(W, R, R) + FLG => JS_BINOP],
            /// Compare `R[B]` and `K[C]` into `R[A]` without coercing the result.
            /// X is the comparison id, with bit 4 set for `K[C] op R[B]`.
            0xf6 CMP_K [ABC(W, R, K) + FLG],
            /// Quickened JavaScript addition on two immediate integers.
            0xf7 JS_BINOP_INT_ADD [ABC(W, R, R) + FLG => JS_BINOP],
            /// Quickened JavaScript subtraction on two immediate integers.
            0xf8 JS_BINOP_INT_SUB [ABC(W, R, R) + FLG => JS_BINOP],
            /// In-place addition with immutable K[C] known to be exactly integer one.
            0xf9 IADDVK_ONE [ABC(W, R, K) => IADDVK],
            /// In-place subtraction with immutable K[C] known to be exactly integer one.
            0xfa ISUBVK_ONE [ABC(W, R, K) => ISUBVK],
            /// Quickened `CALL_METHOD`: a `CALL_METHOD_NATIVE` site whose builtin method has a
            /// leaf that calls nothing (`list.append`, a Map or Set lookup or store, an array
            /// push or pop, a code unit read). The fast variant is that leaf alone; what it
            /// declines runs as `CALL_METHOD_NATIVE` on the same site.
            0xfb CALL_METHOD_LEAF [ABC(W, METHOD_ARGS, CNT) + I_CALL => CALL_METHOD],
            /// Prefix: supplies high bits of the following ABC instruction and carries an extension word.
            0xfc WIDE32 [ABC(HI, HI, HI)],
        }
    };
}

/// Generates [`Op`] and its metadata from the rows of [`for_each_op!`].
macro_rules! define_ops {
    (@operands ABC $a:expr, $b:expr, $c:expr) => {
        Operands::Abc { a: $a, b: $b, c: $c }
    };
    (@operands AD $a:expr, $d:expr) => {
        Operands::Ad { a: $a, d: $d }
    };
    (@x) => {
        None
    };
    (@x $x:expr) => {
        Some($x)
    };
    (@canonical $name:ident) => {
        Self::$name
    };
    (@canonical $name:ident $canonical:ident) => {
        Self::$canonical
    };
    (
        $(
            $(#[$attr:meta])*
            $num:literal $name:ident [
                $format:ident ( $($role:expr),+ ) $(+ $x:expr)? $(=> $canonical:ident)?
            ]
        ),* $(,)?
    ) => {
        /// An opcode: the low byte of an instruction's core word.
        #[repr(u8)]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
        #[expect(non_camel_case_types, reason = "variants spell the disassembler mnemonics")]
        #[allow(
            clippy::upper_case_acronyms,
            reason = "variants spell the disassembler mnemonics; fires only for some names"
        )]
        pub enum Op {
            $( $(#[$attr])* $name = $num, )*
        }

        impl Op {
            /// Every opcode, in ascending numeric order.
            pub const ALL: &'static [Self] = &[$(Self::$name),*];

            /// The opcode with byte `byte`, or `None` for reserved bytes.
            #[inline]
            pub const fn from_u8(byte: u8) -> Option<Self> {
                match byte {
                    $($num => Some(Self::$name),)*
                    _ => None,
                }
            }

            /// The mnemonic, as the disassembler prints it.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$name => stringify!($name),)*
                }
            }

            /// [`Op::info`] of every opcode by byte; reserved bytes hold an all-unused layout.
            const INFO: [OpInfo; 256] = {
                let unused = Operands::Ad {
                    a: Role::Unused,
                    d: Role::Unused,
                };
                let mut table = [OpInfo {
                    operands: unused,
                    x: None,
                }; 256];
                $(table[$num] = OpInfo {
                    operands: define_ops!(@operands $format $($role),+),
                    x: define_ops!(@x $($x)?),
                };)*
                table
            };

            /// Operand roles and X word of this opcode.
            #[inline]
            pub const fn info(self) -> OpInfo {
                Self::INFO[self as usize]
            }

            /// The canonical opcode of this opcode's quickening family: itself for every
            /// opcode that can appear in canonical code.
            pub const fn canonical(self) -> Self {
                match self {
                    $(Self::$name => define_ops!(@canonical $name $($canonical)?),)*
                }
            }
        }
    };
}

for_each_op!(define_ops);

impl Op {
    /// The opcode named `name`, as printed by [`Op::name`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|op| op.name() == name)
    }

    /// The decoded core layout, including any operand role selected by C flags.
    #[inline]
    pub const fn operands_for_c(self, c: u32) -> Operands {
        if matches!(self, Self::JS_BR_CMP) && c & JS_BR_CMP_CONST != 0 {
            Operands::Abc { a: R, b: K, c: FLG }
        } else {
            self.info().operands
        }
    }

    /// Number of X payload words after the core word (0 or 1).
    #[inline]
    pub const fn x_words(self) -> usize {
        self.info().x.is_some() as usize
    }

    /// Total words of the instruction without a `WIDE` prefix.
    #[inline]
    pub const fn words(self) -> usize {
        1 + self.x_words()
    }

    /// True for runtime-only quickened forms, which never appear in canonical code.
    #[inline]
    pub const fn is_quickened(self) -> bool {
        self as u8 != self.canonical() as u8
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Access, CommonConst, INSTRUMENTATION_OPCODES, JIT_OPCODES, Op, Operands, Role, SiteKind,
        Span,
    };

    fn roles(op: Op) -> Vec<Role> {
        let info = op.info();
        let mut roles = match info.operands {
            Operands::Abc { a, b, c } => vec![a, b, c],
            Operands::Ad { a, d } => vec![a, d],
        };
        roles.extend(info.x);
        roles
    }

    #[test]
    fn numbers_are_unique_and_round_trip() {
        assert!(Op::ALL.windows(2).all(|pair| pair[0] < pair[1]));
        for &op in Op::ALL {
            assert_eq!(Op::from_u8(op as u8), Some(op));
            assert_eq!(Op::from_name(op.name()), Some(op));
            assert_eq!(format!("{op:?}"), op.name());
        }
        let assigned = (0..=u8::MAX).filter(|&b| Op::from_u8(b).is_some()).count();
        assert_eq!(assigned, Op::ALL.len());
        assert_eq!(Op::from_name("NO_SUCH_OP"), None);
    }

    #[test]
    fn table_has_every_opcode_of_the_plan() {
        // Every byte below e0, six JS quickened forms, the canonical CMP_K, the four
        // quickened integer add/subtract forms at f7-fa, the leaf method call at fb,
        // and the 32-bit ABC table-operand prefix at fc.
        assert_eq!(Op::ALL.len(), 0xe0 + 6 + 1 + 4 + 2);
        for (byte, op) in [
            (0x7d, Op::JS_BINOP),
            (0x7e, Op::JS_BINOP_K),
            (0x7f, Op::JS_UNARY),
            (0x8d, Op::JS_BR_TRUTHY),
            (0x8e, Op::JS_BR_CMP),
            (0x8f, Op::JS_GET_PROP),
            (0x9d, Op::JS_SET_PROP),
            (0x9e, Op::JS_LOAD_METHOD),
            (0x9f, Op::JS_GET_ELEM),
            (0xad, Op::JS_SET_ELEM),
            (0xae, Op::BUILD_DICT_SHAPE),
        ] {
            assert_eq!(Op::from_u8(byte), Some(op), "{byte:#04x}");
            assert!(!op.is_quickened(), "{op:?}");
        }
        assert_eq!(Op::from_u8(0xbd), Some(Op::TRY_COUNT_RANGE_BIT));
        assert_eq!(Op::from_u8(0xf6), Some(Op::CMP_K));
        for byte in 0x00..=0x6f {
            assert!(Op::from_u8(byte).is_some(), "{byte:#04x}");
        }
        assert_eq!(Op::from_u8(0x67), Some(Op::ENTER));
        assert_eq!(Op::from_u8(0x68), Some(Op::BUILD_TEMPLATE));
        assert_eq!(Op::from_u8(0x69), Some(Op::BUILD_INTERPOLATION));
        assert_eq!(Op::from_u8(0x6e), Some(Op::LOAD_SUPER_ATTR));
        assert_eq!(Op::from_u8(0x6f), Some(Op::LOAD_SUPER_METHOD));
        assert_eq!(Op::from_u8(0x66), Some(Op::CALL_EX));
        assert_eq!(Op::from_u8(0xdd), Some(Op::GET_ITEM_DICT));
        for byte in 0xbe..=0xdf {
            assert!(Op::from_u8(byte).is_some(), "{byte:#04x}");
        }
        assert_eq!(Op::from_u8(0xbf), Some(Op::CALL_BUILTIN_TYPE));
        assert_eq!(Op::from_u8(0xc5), Some(Op::SET_ITEM_LIST_INT));
        assert_eq!(Op::from_u8(0xc6), Some(Op::LOAD_METHOD_MODULE));
        assert_eq!(Op::from_u8(0xc7), Some(Op::ITER_NEXT_STR));
        assert_eq!(Op::from_u8(0xc8), Some(Op::STORE_ATTR_NAMESPACE));
        assert_eq!(Op::from_u8(0xc9), Some(Op::LOAD_ATTR_NAMESPACE));
        assert_eq!(Op::from_u8(0xca), Some(Op::LOAD_ATTR_POLY));
        assert_eq!(Op::from_u8(0xcb), Some(Op::CALL_METHOD_NATIVE));
        assert_eq!(Op::from_u8(0xcc), Some(Op::STORE_ATTR_PROPERTY));
        assert_eq!(Op::from_u8(0xcd), Some(Op::LOAD_ATTR_PROPERTY));
        assert_eq!(Op::from_u8(0xce), Some(Op::ITER_NEXT_GEN));
        assert_eq!(Op::from_u8(0xcf), Some(Op::LOAD_ATTR_CLASS));
        assert_eq!(Op::from_u8(0xde), Some(Op::STORE_ATTR_DICT));
        assert_eq!(Op::from_u8(0xdf), Some(Op::LOAD_ATTR_MODULE));
    }

    #[test]
    fn reserved_ranges_are_empty() {
        assert_eq!(Op::from_u8(0xf7), Some(Op::JS_BINOP_INT_ADD));
        assert_eq!(Op::from_u8(0xf8), Some(Op::JS_BINOP_INT_SUB));
        assert_eq!(Op::from_u8(0xf9), Some(Op::IADDVK_ONE));
        assert_eq!(Op::from_u8(0xfa), Some(Op::ISUBVK_ONE));
        let reserved = [JIT_OPCODES, INSTRUMENTATION_OPCODES];
        for range in reserved {
            for byte in range {
                assert_eq!(Op::from_u8(byte), None, "{byte:#04x}");
            }
        }
    }

    #[test]
    fn arithmetic_families_are_complete() {
        let names = [
            "ADD", "SUB", "MUL", "MATMUL", "TRUEDIV", "FLOORDIV", "MOD", "POW", "LSHIFT", "RSHIFT",
            "AND", "XOR", "OR",
        ];
        let forms = [
            (0x70, "", "VV"),
            (0x80, "", "VK"),
            (0x90, "", "KV"),
            (0xa0, "I", "VV"),
            (0xb0, "I", "VK"),
        ];
        for (base, prefix, suffix) in forms {
            for (offset, name) in (0_u8..).zip(names) {
                let op = Op::from_u8(base + offset).unwrap();
                assert_eq!(op.name(), format!("{prefix}{name}{suffix}"));
                let rhs = if suffix == "VV" {
                    Role::Reg(Access::Read)
                } else {
                    Role::Const
                };
                let expected = Operands::Abc {
                    a: Role::Reg(Access::Write),
                    b: Role::Reg(Access::Read),
                    c: rhs,
                };
                assert_eq!(op.info().operands, expected, "{op:?}");
                assert_eq!(op.words(), 1);
            }
        }
    }

    #[test]
    fn quickened_forms_share_their_canonical_layout() {
        for &op in Op::ALL {
            let canonical = op.canonical();
            assert_eq!(op.info(), canonical.info(), "{op:?}");
            assert!(!canonical.is_quickened(), "{op:?}");
            assert_eq!(
                op.is_quickened(),
                (0xbe..=0xdf).contains(&(op as u8))
                    || (0xf0..=0xf5).contains(&(op as u8))
                    || (0xf7..=0xfb).contains(&(op as u8))
                    || op == Op::STORE_ATTR_POLY,
                "{op:?}"
            );
        }
        assert_eq!(Op::LOAD_ATTR_SLOT.canonical(), Op::LOAD_ATTR);
        assert_eq!(Op::LOAD_ATTR_POLY.canonical(), Op::LOAD_ATTR);
        assert_eq!(Op::STORE_ATTR_POLY.canonical(), Op::STORE_ATTR);
        assert_eq!(Op::LOAD_ATTR_NAMESPACE.canonical(), Op::LOAD_ATTR);
        assert_eq!(Op::STORE_ATTR_NAMESPACE.canonical(), Op::STORE_ATTR);
        assert_eq!(Op::LOAD_GLOBAL_CACHED.canonical(), Op::LOAD_GLOBAL);
        assert_eq!(Op::CALL_METHOD_PY_EXACT.canonical(), Op::CALL_METHOD);
        assert_eq!(Op::CALL_METHOD_NATIVE.canonical(), Op::CALL_METHOD);
        assert_eq!(Op::CALL_METHOD_LEAF.canonical(), Op::CALL_METHOD);
        assert_eq!(Op::ITER_NEXT_RANGE.canonical(), Op::ITER_NEXT);
        assert_eq!(Op::ITER_NEXT_GEN.canonical(), Op::ITER_NEXT);
        assert_eq!(Op::ITER_NEXT_STR.canonical(), Op::ITER_NEXT);
        assert_eq!(Op::ITER_NEXT_STR.info(), Op::ITER_NEXT_LIST.info());
        assert_eq!(Op::LOAD_ATTR_PROPERTY.canonical(), Op::LOAD_ATTR);
        assert_eq!(Op::STORE_ATTR_PROPERTY.canonical(), Op::STORE_ATTR);
        assert_eq!(Op::LOAD_METHOD_FUNC.canonical(), Op::LOAD_METHOD);
        assert_eq!(Op::LOAD_METHOD_MODULE.canonical(), Op::LOAD_METHOD);
        assert_eq!(Op::LOAD_METHOD_MODULE.info(), Op::LOAD_METHOD_FUNC.info());
        assert_eq!(Op::GET_ITEM_DICT.canonical(), Op::GET_ITEM);
        assert_eq!(Op::LOAD_ATTR_CLASS.canonical(), Op::LOAD_ATTR);
        assert_eq!(Op::STORE_ATTR_DICT.canonical(), Op::STORE_ATTR);
        assert_eq!(Op::LOAD_ATTR_MODULE.canonical(), Op::LOAD_ATTR);
        for (op, canonical) in [
            (Op::LOAD_ATTR_GETSET, Op::LOAD_ATTR),
            (Op::CALL_BUILTIN_TYPE, Op::CALL),
            (Op::CALL_KW_PY_EXACT, Op::CALL_KW),
            (Op::GET_ITEM_STR_INT, Op::GET_ITEM),
            (Op::ITER_NEXT_NATIVE, Op::ITER_NEXT),
            (Op::LOAD_METHOD_POLY, Op::LOAD_METHOD),
            (Op::SET_ITEM_DICT, Op::SET_ITEM),
            (Op::SET_ITEM_LIST_INT, Op::SET_ITEM),
        ] {
            assert_eq!(op.canonical(), canonical, "{op:?}");
            assert_eq!(op.info(), canonical.info(), "{op:?}");
            assert_eq!(op.words(), canonical.words(), "{op:?}");
        }
        assert_eq!(Op::from_u8(0xbe), Some(Op::LOAD_ATTR_GETSET));
        assert_eq!(Op::from_u8(0xc3), Some(Op::LOAD_METHOD_POLY));
        assert_eq!(Op::from_u8(0xc4), Some(Op::SET_ITEM_DICT));
    }

    #[test]
    fn x_words_match_the_report() {
        let two_word = [
            Op::GET_ITEM,
            Op::SET_ITEM,
            Op::DEL_ITEM,
            Op::GET_ITEM_K,
            Op::SET_ITEM_K,
            Op::BR_CMP_VV,
            Op::BR_CMP_VK,
            Op::GET_ITER,
            Op::ITER_NEXT,
            Op::GET_AITER,
            Op::AITER_NEXT,
            Op::SEND,
            Op::UNPACK_EX,
            Op::FORMAT_VALUE,
            Op::IMPORT_NAME,
            Op::MATCH_CLASS,
            Op::CALL,
            Op::CALL_KW,
            Op::CALL_METHOD,
            Op::CALL_EX,
            Op::BUILD_TEMPLATE,
            Op::LOAD_FROM_DICT_OR_DEREF,
            Op::LOAD_SUPER_ATTR,
            Op::LOAD_SUPER_METHOD,
            Op::TRY_COUNT_RANGE_BIT,
            Op::JS_BINOP,
            Op::CMP_K,
            Op::JS_BINOP_K,
            Op::JS_BR_TRUTHY,
            Op::JS_BR_CMP,
            Op::JS_GET_ELEM,
            Op::JS_SET_ELEM,
            Op::BUILD_DICT_SHAPE,
        ];
        for &op in Op::ALL.iter().filter(|op| !op.is_quickened()) {
            assert_eq!(
                op.words(),
                1 + usize::from(two_word.contains(&op)),
                "{op:?}"
            );
        }
        for op in [Op::CALL, Op::CALL_KW, Op::CALL_METHOD, Op::CALL_EX] {
            assert_eq!(op.info().x, Some(Role::Site(SiteKind::Call)));
        }
        for op in [
            Op::BR_CMP_VV,
            Op::BR_CMP_VK,
            Op::ITER_NEXT,
            Op::AITER_NEXT,
            Op::SEND,
            Op::JS_BR_TRUTHY,
            Op::JS_BR_CMP,
        ] {
            assert_eq!(op.info().x, Some(Role::Jump));
        }
        for op in [Op::JS_BINOP, Op::JS_BINOP_K, Op::CMP_K] {
            assert_eq!(op.info().x, Some(Role::Flags), "{op:?}");
        }
        for op in [Op::JS_GET_ELEM, Op::JS_SET_ELEM] {
            assert_eq!(op.info().x, Some(Role::Site(SiteKind::Item)), "{op:?}");
        }
        for op in [
            Op::LOAD_ATTR,
            Op::STORE_ATTR,
            Op::LOAD_METHOD,
            Op::LOAD_GLOBAL,
            Op::JS_GET_PROP,
            Op::JS_SET_PROP,
            Op::JS_LOAD_METHOD,
        ] {
            assert_eq!(op.words(), 1, "{op:?}: hot named ops stay one word");
        }
    }

    #[test]
    fn roles_are_consistent() {
        for &op in Op::ALL {
            let all = roles(op);
            let core = match op.info().operands {
                Operands::Abc { .. } => &all[..3],
                Operands::Ad { .. } => &all[..2],
            };
            let counts = core.iter().filter(|&&r| r == Role::Count).count();
            assert!(counts <= 1, "{op:?}");
            for role in core {
                if let Role::Window(_, span) = role {
                    let needs_count = !matches!(span, Span::Fixed(_) | Span::CallEx);
                    assert!(!needs_count || counts == 1, "{op:?}");
                }
            }
            if let Operands::Abc { a, b, c } = op.info().operands {
                assert!(!a.is_signed() && !b.is_signed() && !c.is_signed(), "{op:?}");
            }
            let high = all.iter().filter(|&&r| r == Role::High).count();
            assert_eq!(high > 0, matches!(op, Op::WIDE | Op::WIDE32), "{op:?}");
        }
        assert_eq!(Op::UNPACK_EX.info().x, Some(Role::Count));
        for op in [Op::LOAD_SUPER_ATTR, Op::LOAD_SUPER_METHOD] {
            assert_eq!(op.info().x, Some(Role::Flags), "{op:?}");
        }
        assert_eq!(
            Op::LOAD_SUPER_METHOD.info().operands,
            Operands::Abc {
                a: Role::Window(Access::Write, Span::Fixed(3)),
                b: Role::Window(Access::Read, Span::Fixed(3)),
                c: Role::Site(SiteKind::Attr),
            }
        );
        assert_eq!(
            Op::LOAD_SMALLINT.info().operands,
            Operands::Ad {
                a: Role::Reg(Access::Write),
                d: Role::Imm
            }
        );
        assert_eq!(
            Op::JMP.info().operands,
            Operands::Ad {
                a: Role::Unused,
                d: Role::Jump
            }
        );
    }

    #[test]
    fn common_const_ids() {
        for id in 0..5 {
            assert_eq!(CommonConst::from_u8(id).map(|c| c as u8), Some(id));
        }
        assert_eq!(CommonConst::from_u8(5), None);
    }
}

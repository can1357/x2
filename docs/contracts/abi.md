# Shared ABI: the `abi` crate

Covers the `crates/abi` interfaces implementing PLAN.md §2.2 (values), §2.3 (heap header), §2.5 (frame header words), §2.6 (instruction words and opcode table) and §2.7 (dispatch ABI and thread state).

Crates that must obey this contract: all of them. `abi` has no dependencies; every other crate depends on it.

This page lists every public item with its signature. Everything is re-exported at the crate root (`abi::Value`, `abi::Op`, `abi::for_each_op!`, …); the modules themselves are private. The bit-level rules behind the items are in [value.md](value.md), [heap-gc.md](heap-gc.md), [frames-calls.md](frames-calls.md), [bytecode.md](bytecode.md) and [dispatch.md](dispatch.md).

Crate attributes: `#![feature(explicit_tail_calls, rust_preserve_none_cc)]`. A crate that defines threaded handlers needs the same two features.

## 1. `Value` (PLAN §2.2)

```rust
#[derive(Clone, Copy, PartialEq, Eq)] #[repr(transparent)]
pub struct Value(/* private u64 */);
```

`==` on `Value` is bit equality, which is Python's `is` (V6), never Python's `==`. `Debug` prints the decoded value (`Value::int(3)`, `Value::NONE`, `Value::heap(List, 0x…)`). Rule V8: no crate other than `abi` shifts or masks a `Value`; use these accessors.

### Kind

```rust
#[repr(u8)] #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Kind { Float = 0, Int = 1, Bool = 2, None = 3, Special = 4,
                Obj = 8, Str = 9, List = 10, Dict = 11, Tuple = 12, BigInt = 13, Func = 14 }
```

The discriminant is the NaN-box tag `k`; `Float` has no tag. Tags 5–7 and 15 are reserved. `Str`, `List`, `Dict`, `Tuple`, `BigInt` and `Func` mean the type is *exactly* that builtin (V2). Instances of subclasses, types, modules and all other objects use `Obj`.

| Item | Meaning |
|---|---|
| `pub const fn Kind::from_tag(tag: u8) -> Option<Kind>` | Kind for a tag `k`; `None` for 0, 5–7, 15 and above. |
| `pub const fn Kind::is_heap(self) -> bool` | True for `Obj` through `Func`. |

### Constants

| Item | Value / meaning |
|---|---|
| `pub const NAN_BASE: u64` | `0xfff8_0000_0000_0000`, base of the tagged space |
| `pub const TAGGED_MIN: u64` | `0xfff8_8000_0000_0000`; every word below is a float |
| `pub const HEAP_MIN: u64` | `0xfffc_0000_0000_0000`; every word at or above is a heap pointer (V1) |
| `pub const PAYLOAD_MASK: u64` | `0x7fff_ffff_ffff`, the 47 payload bits |
| `pub const INT_MIN: i64` | `-2**46`, smallest immediate int |
| `pub const INT_MAX: i64` | `2**46 - 1`, largest immediate int |
| `pub const CANON_NAN: u64` | `0x7ff8_0000_0000_0000`; every NaN is reduced to this, sign kept (V5) |
| `pub const NONE: Value` | `None` |
| `pub const FALSE: Value` / `TRUE: Value` | `False` / `True` |
| `pub const UNBOUND: Value` | Special 0: unassigned local, cell or global; never reaches Python |
| `pub const NO_SELF: Value` | Special 1: `LOAD_METHOD` found no receiver (F6); never reaches Python |
| `pub const MISSING: Value` | Special 2: lookup found nothing, no exception allocated; never reaches Python |
| `pub const ERR: Value` | Special 3: a helper raised, the exception is in `th.exc`; never reaches Python |
| `pub const ELLIPSIS: Value` | Special 4: `Ellipsis` |
| `pub const NOT_IMPLEMENTED: Value` | Special 5: `NotImplemented` |

All are associated constants: `Value::NONE`, `Value::INT_MAX`, ….

### Raw bits, kind, identity

| Signature | Meaning |
|---|---|
| `pub const fn to_bits(self) -> u64` | Raw word, for opaque storage and transport. |
| `pub const fn from_bits(bits: u64) -> Value` | Reinterprets a raw word. A reserved tag makes `kind()` panic. |
| `pub const fn kind(self) -> Kind` | Kind of the value; panics on a reserved tag. |
| `pub const fn is_kind(self, kind: Kind) -> bool` | One compare of `bits >> 47` for a constant `kind` (the V2 exact-type check). |
| `pub const fn id(self) -> u128` | `id()`: the address for heap values; for immediates `bits << 4 \| 1`, which has a nonzero low nibble, so it never equals an address. Immediate ids exceed 64 bits. |

### Floats

| Signature | Meaning |
|---|---|
| `pub const fn from_f64(f: f64) -> Value` | Boxes a float, canonicalising NaN (V5). Every float from outside arithmetic must come through here. |
| `pub const fn is_float(self) -> bool` | `bits < TAGGED_MIN`. |
| `pub const fn as_f64(self) -> f64` | The float; debug-asserts `is_float`. |

### Ints and bools

All `int_*` operations accept ints *or* bools (`bool ⊂ int`) and return an `Int`. On `None`, take the bigint slow path, never float (V4).

| Signature | Meaning |
|---|---|
| `pub const fn int(i: i64) -> Option<Value>` | Immediate int, `None` outside `[INT_MIN, INT_MAX]`. |
| `pub const fn is_int(self) -> bool` | Immediate int, not bool. |
| `pub const fn is_int_or_bool(self) -> bool` | Int or bool in one compare. |
| `pub const fn as_int(self) -> i64` | Sign-extended payload of an int or bool (`True` is 1). |
| `pub const fn int_add(self, other: Value) -> Option<Value>` | `+`, CPU overflow flag on the shifted payloads. |
| `pub const fn int_sub(self, other: Value) -> Option<Value>` | `-`. |
| `pub const fn int_mul(self, other: Value) -> Option<Value>` | `*`, `checked_mul` then a range check. |
| `pub const fn int_neg(self) -> Option<Value>` | Unary `-`; `None` only for `INT_MIN`. |
| `pub const fn int_lt(self, other: Value) -> bool` | `<`. |
| `pub const fn int_le(self, other: Value) -> bool` | `<=`. |
| `pub const fn int_eq(self, other: Value) -> bool` | `==` on payloads, so `True == 1` (bit equality says no). |
| `pub const fn int_cmp(self, other: Value) -> core::cmp::Ordering` | Three-way comparison. |
| `pub const fn from_bool(b: bool) -> Value` | `True` / `False`. |
| `pub const fn is_bool(self) -> bool` | `True` or `False`. |
| `pub const fn as_bool(self) -> bool` | Truth of a bool; debug-asserts `is_bool`. |

### None and specials

`pub const fn is_none(self) -> bool`, `is_special(self) -> bool` (any `Kind::Special`), `is_unbound`, `is_no_self`, `is_missing`, `is_err`, `is_ellipsis`, `is_not_implemented`. Each takes `(self)`, returns `bool` and is a single compare.

### Heap values

| Signature | Meaning |
|---|---|
| `pub fn heap<T>(kind: Kind, ptr: *mut T) -> Value` | Boxes an object pointer and exposes its provenance. Debug-asserts a heap kind and an address below `2**47` that is 16-byte aligned (V7). |
| `pub const fn is_heap(self) -> bool` | `bits >= HEAP_MIN`. |
| `pub const fn addr(self) -> usize` | Address of a heap value. |
| `pub fn as_ptr<T>(self) -> *mut T` | Pointer rebuilt with `core::ptr::with_exposed_provenance_mut`. |
| `pub const fn is_obj / is_str / is_list / is_dict / is_tuple / is_bigint / is_func(self) -> bool` | Exact-kind tests. |

## 2. Heap header (PLAN §2.3)

```rust
#[repr(C)] #[derive(Debug)]
pub struct GcHeader { /* ty: *mut OpaqueType, gc: GcFlags, kind: ObjKind, layout: u16, aux: u32 */ }
```

16 bytes with alignment 8, checked at compile time. The fields are private; `kind` and `layout` never change after allocation.

| Item | Meaning |
|---|---|
| `pub const SIZE: usize` | 16; object payloads start at this offset. |
| `pub const TY_OFFSET: usize` | 0 |
| `pub const GC_OFFSET: usize` | 8: the byte the write barrier tests (`ldrb` + `tbnz`) |
| `pub const KIND_OFFSET: usize` | 9 |
| `pub const LAYOUT_OFFSET: usize` | 10 |
| `pub const AUX_OFFSET: usize` | 12 |
| `pub const fn new(ty: *mut OpaqueType, kind: ObjKind, layout: u16, aux: u32) -> GcHeader` | New header with no GC flags set. |
| `pub const fn ty(&self) -> *mut OpaqueType` | The Python type. |
| `pub const fn set_ty(&mut self, ty: *mut OpaqueType)` | `__class__` assignment; the caller runs the barrier. |
| `pub const fn kind(&self) -> ObjKind` | Scanner family. |
| `pub const fn flags(&self) -> GcFlags` / `set_flags(&mut self, flags: GcFlags)` | Collector state bits. |
| `pub const fn layout(&self) -> u16` | Size or layout class. |
| `pub const fn aux(&self) -> u32` / `set_aux(&mut self, aux: u32)` | Type-local word. It must never hide a pointer from the tracer. |

`pub struct OpaqueType` cannot be constructed. It stands in for `objects`' type object: cast `*mut OpaqueType` to the real type.

### GcFlags

```rust
#[repr(transparent)] #[derive(Clone, Copy, PartialEq, Eq, Default, Debug, Hash)]
pub struct GcFlags(/* private u8 */);
```

| Item | Meaning |
|---|---|
| `pub const EMPTY: GcFlags` | No bits set: a fresh object. |
| `pub const WATCH: GcFlags` | bit 0: stores into this owner take the barrier slow path |
| `pub const OLD: GcFlags` | bit 1: survived a minor collection |
| `pub const REMEMBERED: GcFlags` | bit 2: old owner already in the remembered set |
| `pub const FINALIZED: GcFlags` | bit 3: `__del__` has run (it runs at most once) |
| `pub const MARK: GcFlags` | bit 4: found reachable in the current cycle |
| `pub const INERT_FINALIZER: GcFlags` | bit 5: registered native finalizer currently has no work (gc.md, “Inert batches”) |
| `pub const fn from_bits(bits: u8) -> GcFlags` / `bits(self) -> u8` | Raw byte. |
| `pub const fn contains(self, flags: GcFlags) -> bool` | All bits of `flags` are set. |
| `pub const fn with(self, flags: GcFlags) -> GcFlags` | Sets bits. |
| `pub const fn without(self, flags: GcFlags) -> GcFlags` | Clears bits. |

### ObjKind

`#[repr(u8)] #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)] pub enum ObjKind`: the scanner family, i.e. the storage layout and therefore which trace function runs. Discriminants start at 1, so a zeroed header is invalid. Bytes 31–255 are free for new families.

| # | Variant | # | Variant | # | Variant |
|---|---|---|---|---|---|
| 1 | `Str` | 10 | `Slice` | 19 | `Generator` |
| 2 | `Bytes` | 11 | `Cell` | 20 | `Coroutine` |
| 3 | `BigInt` | 12 | `Function` | 21 | `AsyncGenerator` |
| 4 | `List` | 13 | `NativeFunction` | 22 | `Exception` (any `BaseException` instance) |
| 5 | `Tuple` | 14 | `BoundMethod` | 23 | `SeqIter` (list, tuple, str, bytes) |
| 6 | `Dict` | 15 | `Code` | 24 | `RangeIter` |
| 7 | `Set` | 16 | `Type` | 25 | `DictIter` (keys, values, items) |
| 8 | `FrozenSet` | 17 | `Instance` | 26 | `SetIter` |
| 9 | `Range` | 18 | `Module` | 27 | `ByteArray` (storage outside the heap) |
| 28 | `WeakRef` (untraced target word cleared by the weak sweep, traced callback) | 29 | `Native` (payload starts with a static operations table: trace, release; `memoryview` and native-module objects) | 30 | `Buffer` (raw storage owned by another object: list items, dict tables, string builders; traced by its owner, never by itself; allocated by `gc::Heap::alloc_buffer`; never boxed as a Python value) |

| Item | Meaning |
|---|---|
| `pub const ALL: [ObjKind; 30]` | Every family in discriminant order. |
| `pub const fn from_u8(byte: u8) -> Option<ObjKind>` | Decodes a header byte. |
| `pub const fn exact_value_kind(self) -> Kind` | Value tag for an object of this family whose type is exactly the builtin: `Str→Str`, `List→List`, `Dict→Dict`, `Tuple→Tuple`, `BigInt→BigInt`, `Function→Func`, everything else `Obj`. |
| `pub const fn for_exact_value_kind(kind: Kind) -> Option<ObjKind>` | The inverse: the family every value of a dedicated tag points at; `None` for `Obj` and immediates. |

**ObjKind versus the Value tag.** `ObjKind` describes storage; the tag describes exactness. A `Value` tagged `Str` always points at an `ObjKind::Str` object whose type is exactly `str`. An instance of `class S(str)` has `Str` storage but is tagged `Obj`, as is every family without a dedicated tag. Choose the tag at allocation: `Value::heap(if exact { family.exact_value_kind() } else { Kind::Obj }, ptr)`.

## 3. Frame header words (PLAN §2.5)

| Item | Meaning |
|---|---|
| `pub const CALLER_BASE_SLOT: isize` | −4: caller's `BASE` (`CallerBase`) |
| `pub const RET_SLOT: isize` | −3: resume PC and frame kind (`FrameRet`) |
| `pub const FUNC_SLOT: isize` | −2: the function being run (a normal `Value`) |
| `pub const INFO_SLOT: isize` | −1: `FrameInfo` |
| `pub const FRAME_HEADER_SLOTS: usize` | 4 |

The three raw words keep bit 63 clear, so the stack scan reads them as floats (F1). Their constructors **panic** if bit 63 would be set, in release builds too. `from_value` re-checks only in debug builds, keeping the call/return path free of a panic branch. Store the words with `.to_value()` and read them back with `from_value`. All of these are `#[inline(always)]`.

```rust
#[repr(u8)] #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum FrameKind { Py = 0, Entry = 1, Gen = 2, Cont = 3 }
```

`Py`: return into Python code. `Entry`: return to Rust (`vm::call`, F5). `Gen`: generator or coroutine frame (F8). `Cont`: reserved for Phase 8 continuation frames.

| Signature | Meaning |
|---|---|
| `pub fn FrameRet::new(pc: *const Ins, kind: FrameKind) -> FrameRet` | Packs the PC (exposing its provenance) with the kind in the low 2 bits. `pc` may be null. |
| `pub unsafe fn FrameRet::new_unchecked(pc: *const Ins, kind: FrameKind) -> FrameRet` | As `new` with only a `debug_assert!` (no release panic branch, so hot frame pushes need no stack frame). Safety: `pc` is null or 4-byte aligned and below `2**63`. |
| `pub const fn FrameRet::kind(self) -> FrameKind` | Frame kind. |
| `pub fn FrameRet::pc(self) -> *const Ins` | Resume PC. |
| `pub fn CallerBase::new(base: *mut Value) -> CallerBase` | Packs the caller's `BASE`. |
| `pub unsafe fn CallerBase::new_unchecked(base: *mut Value) -> CallerBase` | As `new` with only a `debug_assert!`. Safety: `base` is below `2**63` (any value-stack address). |
| `pub fn CallerBase::base(self) -> *mut Value` | Caller's `BASE`. |
| `pub const MAX_NARGS: u32` (on `FrameInfo`) | `2**31 - 1` |
| `pub const fn FrameInfo::new(ret_dst: u16, flags: u16, nargs: u32) -> FrameInfo` | `ret_dst` in bits 0–15, `flags` in 16–31, `nargs` in 32–62. Panics if `nargs > MAX_NARGS`; the check compiles away for `u16` counts. |
| `pub const fn FrameInfo::new_unchecked(ret_dst: u16, flags: u16, nargs: u16) -> FrameInfo` | As `new` for a `u16` count: never panics (a `u16` count cannot reach bit 63; debug builds assert the checked condition). |
| `pub const fn FrameInfo::ret_dst(self) -> usize` | Caller register receiving the result (F4). |
| `pub const fn FrameInfo::flags(self) -> u16` | Call flags; their meaning belongs to `vm`. |
| `pub const fn FrameInfo::nargs(self) -> usize` | Arguments passed. |
| `pub const fn to_value(self) -> Value` / `pub const fn from_value(value: Value) -> Self` | On all three types. |

## 4. Instruction words (PLAN §2.6)

```rust
#[repr(transparent)] #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Ins(/* private u32 */);
```

```text
ABC  op | A << 8 | C << 16 | B << 24     A, B, C: 8 bits
AD   op | A << 8 | D << 16               D: 16 bits, signed when its role is Imm or Jump ("AJ")
X    raw u32 payload of the previous instruction
WIDE prefix (opcode 00) in the core word's layout: ABC → A,B,C = lo | hi << 8 (16 bits);
     AD → A = lo | hi << 8, D = Dlo | Dhi << 16 (32 bits, sign-extended from bit 31 when signed).
WIDE32 prefix (opcode fc) as ABC WIDE, plus a raw word before the core carrying the top
     16 bits of B in its low half and of C in its high half. Only table indices widen to 32 bits.
     A stays 16 bits. X words are never widened. One prefix at most.
```

| Signature | Meaning |
|---|---|
| `pub const fn abc(op: Op, a: u8, b: u8, c: u8) -> Ins` | ABC word; debug-asserts that `op` is ABC. |
| `pub const fn ad(op: Op, a: u8, d: u16) -> Ins` | AD word with unsigned D. |
| `pub const fn aj(op: Op, a: u8, j: i16) -> Ins` | AD word with signed D (jump or immediate); debug-asserts the D role is signed. |
| `pub const fn wide_abc(op: Op, a: u16, b: u16, c: u16) -> [Ins; 2]` | `[WIDE prefix, core]`. |
| `pub const fn wide32_abc(op: Op, a: u16, b: u32, c: u32) -> [Ins; 3]` | `[WIDE32 prefix, extension, core]`. |
| `pub const fn wide_ad(op: Op, a: u16, d: u32) -> [Ins; 2]` | `[WIDE prefix, core]`. |
| `pub const fn wide_aj(op: Op, a: u16, j: i32) -> [Ins; 2]` | `[WIDE prefix, core]`, signed 32-bit D. |
| `pub const fn x(payload: u32) -> Ins` | X word: site index, count, flags, name or constant. |
| `pub const fn x_jump(displacement: i32) -> Ins` | X word: signed jump. |
| `pub const fn from_bits(bits: u32) -> Ins` / `bits(self) -> u32` | Raw word; `bits` is also an X word's unsigned payload. |
| `pub const fn with_op(self, op: Op) -> Ins` | Replaces only the opcode byte (quickening). |
| `pub const fn prefix_words(self) -> usize` | Words before the core when this is the first word: 0, 1 (`WIDE`) or 2 (`WIDE32`). |
| `pub const fn op_byte(self) -> u8` | Opcode byte. |
| `pub const fn op(self) -> Option<Op>` | Opcode; `None` for a reserved byte. |
| `pub const fn a(self) -> usize` / `b` / `c` / `d` | Unsigned fields. |
| `pub const fn sd(self) -> isize` | D sign-extended from 16 bits. |
| `pub const fn x_displacement(self) -> isize` | X word read as a signed 32-bit jump. |

`#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)] pub struct Wide` decodes a prefix and core together:

| Signature | Meaning |
|---|---|
| `pub const fn new(prefix: Ins, core: Ins) -> Wide` | Debug-asserts that `prefix` is `WIDE`. |
| `pub const fn new32(prefix: Ins, extension: Ins, core: Ins) -> Wide` | Debug-asserts that `prefix` is `WIDE32`. |
| `pub fn split(words: &[Ins]) -> Option<(Ins, Option<Wide>, usize)>` | Core, any wide operands, and number of words before the core; `None` if the first word, prefix or core is truncated. |
| `pub const fn prefix_words(self) -> usize` | Words before the core: 1 or 2. |
| `pub const fn core(self) -> Ins` | Core word; its opcode byte is the operation. |
| `pub const fn a(self) -> usize` / `b` / `c` | 16-bit A, 16- or 32-bit B and C. |
| `pub const fn d(self) -> usize` | 32-bit unsigned D. |
| `pub const fn sd(self) -> isize` | D sign-extended from 32 bits. |

Jumps (D, WIDE D, or an X word) count words from the *next* instruction: after any prefix, the core word, and any X word. PC means the first word of an instruction, including any prefix.

## 5. Opcode table

### Types

```rust
#[repr(u8)] #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum Op { WIDE = 0x00, NOP = 0x01, /* … one variant per row of §5.3 */ }
```

Variants are spelled as mnemonics (`Op::LOAD_CONST`, `Op::ADDVV`); `Debug` prints the mnemonic.

| Signature | Meaning |
|---|---|
| `pub const ALL: &'static [Op]` | Every opcode in ascending numeric order. |
| `pub const fn from_u8(byte: u8) -> Option<Op>` | `None` for reserved bytes. |
| `pub fn from_name(name: &str) -> Option<Op>` | Inverse of `name`. |
| `pub const fn name(self) -> &'static str` | Mnemonic. |
| `pub const fn info(self) -> OpInfo` | Operand roles and X word. |
| `pub const fn canonical(self) -> Op` | Canonical opcode of the quickening family (itself unless quickened). |
| `pub const fn is_quickened(self) -> bool` | True for runtime-only specializations (`op.canonical() != op`). |
| `pub const fn x_words(self) -> usize` | 0 or 1. |
| `pub const fn words(self) -> usize` | `1 + x_words()`, without a prefix. |
| `pub const JIT_OPCODES: RangeInclusive<u8>` | `0xe0..=0xef`, reserved for JIT entry forms |
| `pub const INSTRUMENTATION_OPCODES: RangeInclusive<u8>` | `0xfd..=0xff`, reserved for instrumentation |

```rust
pub struct OpInfo { pub operands: Operands, pub x: Option<Role> }
pub enum Operands { Abc { a: Role, b: Role, c: Role }, Ad { a: Role, d: Role } }
pub enum Role { Unused, High, Reg(Access), Window(Access, Span), Const, Name, Cell,
                Site(SiteKind), Imm, Count, Flags, Jump }
pub enum Access { Read, Write, ReadWrite }
pub enum Span { Fixed(u8), Count, Pairs, UnpackEx, Call, CallMethod, CallEx }
pub enum SiteKind { Attr, Global, Call, Item, Iter }
#[repr(u8)] pub enum CommonConst { AssertionError = 0, NotImplementedError = 1, Tuple = 2, All = 3, Any = 4 }
```

All derive `Clone, Copy, PartialEq, Eq, Debug, Hash`. `pub const fn Role::is_signed(self) -> bool` is true for `Imm` and `Jump`. `pub const fn CommonConst::from_u8(id: u8) -> Option<CommonConst>` decodes `LOAD_COMMON_CONST`'s D; the ids follow CPython 3.14's `opcode._common_constants`.

### 5.1 Operand-role vocabulary

| Role | Shorthand in the table | Meaning | Verifier checks |
|---|---|---|---|
| `Unused` | `Z` | field must be zero | == 0 |
| `High` | `HI` | `WIDE` only: high bits of the next core's field | no chain of prefixes |
| `Reg(Read)` | `R` | one frame slot, input | < framesize |
| `Reg(Write)` | `W` | one frame slot, result | < framesize |
| `Reg(ReadWrite)` | `RW` | input and overwritten (checked locals) | < framesize |
| `Window(a, Fixed(n))` | `W_PAIR` (W,2), `W_METHOD` (W,3), `R_PACKS` (R,2), `R_INTERP` (R,3), `RW_IMPORT` (RW,2) | `n` slots from the operand | window in frame |
| `Window(a, Count)` | `RB` (R), `WB` (W) | as many slots as the `Count` operand | window in frame |
| `Window(Read, Pairs)` | `RB_PAIRS` | 2 × `Count` slots, key/value pairs | window in frame |
| `Window(Write, UnpackEx)` | `WB_UNPACK_EX` | core count + 1 starred list + X count | window in frame |
| `Window(Read, Call)` | `CALL_ARGS` | call frame at B: header `B-4..B` (callee at `B-2`), then `Count` arguments | header and args in frame; nothing live at or above `B-4` (F2) |
| `Window(Read, CallMethod)` | `METHOD_ARGS` | call frame with receiver-or-`NoSelf` at B, then `Count` explicit arguments | as above |
| `Window(Read, CallEx)` | `EX_ARGS` | call frame header only; args come from the packs | as above |
| `Const` | `K` | index into `K` | < constant count |
| `Name` | `N` | index into interned names | < name count |
| `Cell` | `U` | index into cell descriptors | < cell count |
| `Site(kind)` | `I_ATTR`, `I_GLOBAL`, `I_CALL`, `I_ITEM`, `I_ITER` | index into that kind's inline-cache array | < site count of that kind |
| `Imm` | `IMM` | signed immediate (16 bits, 32 with WIDE) | none |
| `Count` | `CNT` | unsigned count; at most one per core word | window fits |
| `Flags` | `FLG` | opcode-specific flags or selector | valid bits per opcode |
| `Jump` | `J` | signed displacement in words from the next instruction | lands on an instruction start |

Implicit slots that the roles show as windows:
- `LOAD_METHOD` and `LOAD_SUPER_METHOD` write `R[A]` and `R[A+2]` and leave `R[A+1]` for the call header (F6).
- `IMPORT_FROM` reads the module from `R[A+1]` and writes `R[A]`.
- `EXC_GROUP_SPLIT`, `WITH_ENTER` and `ASYNC_WITH_ENTER` write `R[A]` and `R[A+1]`.

The `BR_CMP_*` C field is a [`CmpFlags`](#55-br_cmp-comparison-flags) byte; see §5.5.

### 5.2 Numbering

```text
00        WIDE
01-67     core opcodes (report 08 §4.4) + ENTER at 67
68-6d     t-strings and PEP 649 annotation scopes       6e-6f  super attribute loads
70-7c VV  80-8c VK  90-9c KV  a0-ac in-place VV  b0-bc in-place VK   (arithmetic)
be-df     quickened, runtime only; same layout as canonical (cf, de, df: docs/contracts/caches.md §3; be-ce: vm); bd spare
e0-ef     JIT_OPCODES (reserved)       f0-f5  JS quickened forms
f6        CMP_K (value comparison)      f7-f8  JS_BINOP_INT_ADD/SUB
f9-fa     IADDVK_ONE/ISUBVK_ONE         fb     CALL_METHOD_LEAF
fc        WIDE32
fd-ff     INSTRUMENTATION_OPCODES (reserved)
```

Every byte not in §5.3 is reserved and rejected. Quickening rewrites only the opcode byte, and only within a family (`op.canonical()`).

### 5.3 Every opcode

Layout column: format, roles of A,B,C or A,D, then `+ x_role` for the X word, then `=> CANONICAL` for quickened forms.

| Hex | Op | Layout | Meaning |
|---|---|---|---|
| `00` | `WIDE` | `ABC(HI, HI, HI)` | Prefix: supplies the high bits of the next instruction's operands. |
| `01` | `NOP` | `AD(Z, Z)` | Deliberate alignment or debugger point. |
| `02` | `MOVE` | `AD(W, R)` | `R[A] = R[D]` for a source the compiler proved initialized. |
| `03` | `CLEAR` | `AD(WB, CNT)` | Sets `D` slots from `A` to Unbound. |
| `04` | `LOAD_CONST` | `AD(W, K)` | `R[A] = K[D]`. |
| `05` | `LOAD_SMALLINT` | `AD(W, IMM)` | `R[A]` = the exact int D (signed). |
| `06` | `LOAD_NONE` | `AD(W, Z)` | `R[A] = None`. |
| `07` | `LOAD_BOOL` | `AD(W, FLG)` | `R[A]` = `True` when D is 1, `False` when 0. |
| `08` | `LOAD_LOCAL` | `AD(W, R)` | `R[A] = R[D]`, raising `UnboundLocalError` when the local is unbound. |
| `09` | `DELETE_LOCAL` | `AD(RW, Z)` | Deletes local `R[A]`, raising when it is already unbound. |
| `0a` | `LOAD_CELL` | `AD(W, U)` | `R[A]` = contents of cell D, raising when empty. |
| `0b` | `STORE_CELL` | `AD(U, R)` | Stores `R[D]` into cell A (with GC barrier). |
| `0c` | `DELETE_CELL` | `AD(U, Z)` | Empties cell A, raising when already empty. |
| `0d` | `CELL_REF` | `AD(W, U)` | `R[A]` = the cell object D itself, for building closures. |
| `0e` | `MAKE_CELL` | `AD(RW, FLG)` | Replaces local `R[A]` with a cell; flags say whether to keep its value. |
| `0f` | `MAKE_FUNCTION` | `ABC(W, K, K)` | `R[A]` = function from child code `K[B]` and spec `K[C]` (defaults, annotations, `__annotate__`, cells). |
| `10` | `LOAD_GLOBAL` | `AD(W, I_GLOBAL)` | `R[A]` = global or builtin named by global site D. |
| `11` | `STORE_GLOBAL` | `AD(R, I_GLOBAL)` | Stores `R[A]` to the global named by global site D. |
| `12` | `DELETE_GLOBAL` | `AD(Z, I_GLOBAL)` | Deletes the global named by global site D. |
| `13` | `LOAD_NAME` | `AD(W, N)` | `R[A]` = name D from locals mapping, globals, then builtins. |
| `14` | `STORE_NAME` | `AD(R, N)` | Stores `R[A]` as name D in the locals mapping. |
| `15` | `DELETE_NAME` | `AD(Z, N)` | Deletes name D from the locals mapping. |
| `16` | `LOAD_ATTR` | `ABC(W, R, I_ATTR)` | `R[A] = R[B].name`, name from attribute site C. |
| `17` | `STORE_ATTR` | `ABC(R, R, I_ATTR)` | `R[B].name = R[A]`, name from attribute site C. |
| `18` | `DELETE_ATTR` | `ABC(R, Z, I_ATTR)` | `del R[A].name`, name from attribute site C. |
| `19` | `LOAD_METHOD` | `ABC(W_METHOD, R, I_ATTR)` | Method lookup on `R[B]`: callable to `R[A]`, receiver or `NoSelf` to `R[A+2]` (F6); `R[A+1]` is left for the call header. |
| `1a` | `GET_ITEM` | `ABC(W, R, R) + I_ITEM` | `R[A] = R[B][R[C]]`. |
| `1b` | `SET_ITEM` | `ABC(R, R, R) + I_ITEM` | `R[B][R[C]] = R[A]`. |
| `1c` | `DEL_ITEM` | `ABC(R, R, Z) + I_ITEM` | `del R[A][R[B]]`. |
| `1d` | `GET_ITEM_K` | `ABC(W, R, K) + I_ITEM` | `R[A] = R[B][K[C]]`. |
| `1e` | `SET_ITEM_K` | `ABC(R, R, K) + I_ITEM` | `R[B][K[C]] = R[A]`. |
| `1f` | `POS` | `AD(W, R)` | `R[A] = +R[D]`. |
| `20` | `NEG` | `AD(W, R)` | `R[A] = -R[D]`. |
| `21` | `INVERT` | `AD(W, R)` | `R[A] = ~R[D]`. |
| `22` | `NOT` | `AD(W, R)` | `R[A] = not R[D]`. |
| `23` | `BOOL` | `AD(W, R)` | `R[A] = bool(R[D])` without a shadowable name lookup. |
| `24` | `CMP_EQ` | `ABC(W, R, R)` | `R[A] = R[B] == R[C]`, keeping the rich-comparison result. |
| `25` | `CMP_NE` | `ABC(W, R, R)` | `R[A] = R[B] != R[C]`. |
| `26` | `CMP_LT` | `ABC(W, R, R)` | `R[A] = R[B] < R[C]`. |
| `27` | `CMP_LE` | `ABC(W, R, R)` | `R[A] = R[B] <= R[C]`. |
| `28` | `CMP_GT` | `ABC(W, R, R)` | `R[A] = R[B] > R[C]`. |
| `29` | `CMP_GE` | `ABC(W, R, R)` | `R[A] = R[B] >= R[C]`. |
| `2a` | `CMP_IS` | `ABC(W, R, R)` | `R[A] = R[B] is R[C]`. |
| `2b` | `CMP_IS_NOT` | `ABC(W, R, R)` | `R[A] = R[B] is not R[C]`. |
| `2c` | `CMP_IN` | `ABC(W, R, R)` | `R[A] = R[B] in R[C]`. |
| `2d` | `CMP_NOT_IN` | `ABC(W, R, R)` | `R[A] = R[B] not in R[C]`. |
| `2e` | `BR_TRUE` | `AD(R, J)` | Jump by D when `R[A]` is true. |
| `2f` | `BR_FALSE` | `AD(R, J)` | Jump by D when `R[A]` is false. |
| `30` | `JMP` | `AD(Z, J)` | Jump by D; backward jumps poll. |
| `31` | `BR_CMP_VV` | `ABC(R, R, FLG) + J` | Compare `R[A]` with `R[B]` as `CmpFlags` C says and jump by X when taken. |
| `32` | `BR_CMP_VK` | `ABC(R, K, FLG) + J` | Compare `R[A] op K[B]` (or `K[B] op R[A]` with `KLeft`) and jump by X when taken. |
| `33` | `GET_ITER` | `AD(W, R) + I_ITER` | `R[A] = iter(R[D])`. |
| `34` | `ITER_NEXT` | `ABC(W, R, I_ITER) + J` | `R[A] = next(R[B])` and jump by X (back to the loop body); falls through when the iterator is exhausted. It sits at the bottom of a `for` loop and is its back-edge (PLAN §2.6). |
| `35` | `GET_AITER` | `AD(W, R) + I_ITER` | `R[A] = aiter(R[D])`. |
| `36` | `AITER_NEXT` | `ABC(W, R, I_ITER) + J` | `R[A]` = the await iterator of `anext(R[B])`; jumps by X only when `anext` raises `StopAsyncIteration` synchronously. The awaiting is the delegation loop that follows (codegen.md §1.10). |
| `37` | `YIELD` | `ABC(R, W, FLG)` | Yields `R[A]`; on resume the sent value goes to `R[B]`. |
| `38` | `GET_AWAITABLE` | `AD(W, R)` | `R[A]` = the awaitable's iterator for `R[D]`. |
| `39` | `SEND` | `ABC(W, R, R) + J` | Sends `R[C]` into delegate `R[B]`; on completion stores the result in `R[A]` and jumps by X. |
| `3a` | `RESUME` | `AD(W, FLG)` | Generator or coroutine resume point; the sent value goes to `R[A]`. |
| `3b` | `RETURN` | `AD(R, Z)` | Returns `R[A]`. |
| `3c` | `RETURN_NONE` | `AD(Z, Z)` | Returns `None`. |
| `3d` | `RAISE` | `ABC(R, R, FLG)` | `raise R[A] from R[B]`; flags say which operands are present. |
| `3e` | `RERAISE` | `AD(R, FLG)` | Re-raises the exception state in `R[A]`. |
| `3f` | `EXC_ENTER` | `AD(W, R)` | Enters an exception handler: saves the previous handled exception to `R[A]` and makes `R[D]` (where the unwinder stored the exception) the handled one. |
| `40` | `EXC_LEAVE` | `AD(R, Z)` | Restores the handled exception saved in `R[A]`. |
| `41` | `EXC_MATCH` | `ABC(W, R, R)` | `R[A]` = whether exception `R[B]` matches `except R[C]`. |
| `42` | `EXC_GROUP_SPLIT` | `ABC(W_PAIR, R, R)` | `except*` split of `R[B]` by `R[C]`: match to `R[A]`, rest to `R[A+1]`. |
| `43` | `EXC_GROUP_MERGE` | `ABC(W, R, R)` | Merges re-raised `R[C]` into original group `R[B]`, result to `R[A]`. |
| `44` | `WITH_ENTER` | `AD(W_PAIR, R)` | `with` entry on `R[D]`: exit callable to `R[A]`, entered value to `R[A+1]`. |
| `45` | `WITH_EXIT` | `ABC(W, R, R)` | Calls exit `R[B]` with exception context `R[C]`; raw result to `R[A]`. |
| `46` | `ASYNC_WITH_ENTER` | `AD(W_PAIR, R)` | `async with` entry on `R[D]`: exit callable to `R[A]`, the await iterator of `__aenter__()` to `R[A+1]`. |
| `47` | `ASYNC_WITH_EXIT` | `ABC(W, R, R)` | Calls async exit `R[B]` with context `R[C]`; the result's await iterator to `R[A]`. |
| `48` | `BUILD_LIST` | `ABC(W, RB, CNT)` | `R[A]` = list of the C slots from `R[B]`. |
| `49` | `BUILD_TUPLE` | `ABC(W, RB, CNT)` | `R[A]` = tuple of the C slots from `R[B]`. |
| `4a` | `BUILD_SET` | `ABC(W, RB, CNT)` | `R[A]` = set of the C slots from `R[B]`. |
| `4b` | `BUILD_DICT` | `ABC(W, RB_PAIRS, CNT)` | `R[A]` = dict of the C key/value pairs from `R[B]`. |
| `4c` | `BUILD_STR` | `ABC(W, RB, CNT)` | `R[A]` = concatenation of the C exact strings from `R[B]`. |
| `4d` | `BUILD_SLICE` | `ABC(W, RB, CNT)` | `R[A]` = slice of the C (2 or 3) slots from `R[B]`. |
| `4e` | `LIST_APPEND` | `AD(R, R)` | Appends `R[D]` to comprehension list `R[A]`. |
| `4f` | `SET_ADD` | `AD(R, R)` | Adds `R[D]` to comprehension set `R[A]`. |
| `50` | `DICT_SET` | `ABC(R, R, R)` | `R[A][R[B]] = R[C]` on a comprehension dict. |
| `51` | `LIST_EXTEND` | `AD(R, R)` | `R[A].extend(R[D])` for `*` in displays. |
| `52` | `SET_UPDATE` | `AD(R, R)` | `R[A].update(R[D])` for `*` in set displays. |
| `53` | `DICT_UPDATE` | `AD(R, R)` | `R[A].update(R[D])` for `**` in dict displays. |
| `54` | `DICT_MERGE` | `AD(R, R)` | Merges `**R[D]` into call keywords `R[A]`: string keys, no duplicates. |
| `55` | `UNPACK` | `ABC(WB, R, CNT)` | Unpacks exactly C items of `R[B]` into the slots from `R[A]`. |
| `56` | `UNPACK_EX` | `ABC(WB_UNPACK_EX, R, CNT) + CNT` | Starred unpack of `R[B]`: C items, a list, then X items into slots from `R[A]`. |
| `57` | `FORMAT_VALUE` | `ABC(W, R, R) + FLG` | `R[A] = format(R[B], R[C])`; X holds the conversion and has-spec flags. |
| `58` | `IMPORT_NAME` | `ABC(W, R, R) + N` | `R[A] = __import__(name X, level R[B], fromlist R[C])`. |
| `59` | `IMPORT_FROM` | `AD(RW_IMPORT, N)` | `R[A]` = attribute D of the module staged in `R[A+1]`. |
| `5a` | `IMPORT_STAR` | `AD(R, Z)` | `from R[A] import *` into the locals mapping. |
| `5b` | `LOAD_BUILD_CLASS` | `AD(W, I_GLOBAL)` | `R[A]` = builtins `__build_class__`, through global site D. |
| `5c` | `ASSERT_FAIL` | `AD(R, FLG)` | Raises `AssertionError(R[A])`; a flag marks an omitted message. |
| `5d` | `MATCH_SEQUENCE` | `AD(W, R)` | `R[A]` = whether `R[D]` is eligible for a sequence pattern. |
| `5e` | `MATCH_MAPPING` | `AD(W, R)` | `R[A]` = whether `R[D]` is eligible for a mapping pattern. |
| `5f` | `MATCH_KEYS` | `ABC(W, R, R)` | `R[A]` = tuple of `R[B]`'s values for keys `R[C]`, or `None`. |
| `60` | `MATCH_CLASS` | `ABC(W, R, R) + K` | `R[A]` = class-pattern attributes of `R[B]` against class `R[C]` and spec `K[X]`, or `None`. |
| `61` | `GET_LEN` | `AD(W, R)` | `R[A] = len(R[D])` without a shadowable name lookup. |
| `62` | `COPY_RANGE` | `ABC(WB, RB, CNT)` | Copies C slots from `R[B]` to `R[A]`, overlap-safe. |
| `63` | `CALL` | `ABC(W, CALL_ARGS, CNT) + I_CALL` | Calls the frame at B with C positional arguments; result to `R[A]`. |
| `64` | `CALL_KW` | `ABC(W, CALL_ARGS, CNT) + I_CALL` | Calls with C values, the trailing ones named by the call site's keyword tuple. |
| `65` | `CALL_METHOD` | `ABC(W, METHOD_ARGS, CNT) + I_CALL` | Calls a `LOAD_METHOD` result: receiver or `NoSelf` at B, C explicit arguments. |
| `66` | `CALL_EX` | `ABC(W, EX_ARGS, R_PACKS) + I_CALL` | Calls the frame at B with `*R[C]` and `**R[C+1]`. |
| `67` | `ENTER` | `AD(Z, Z)` | First instruction of every code object: stack check, locals to Unbound (F3). |
| `68` | `BUILD_TEMPLATE` | `ABC(W, RB, CNT) + K` | `R[A]` = `Template` of the strings tuple `K[X]` and the C interpolations from `R[B]`. |
| `69` | `BUILD_INTERPOLATION` | `ABC(W, R_INTERP, FLG)` | `R[A]` = `Interpolation(R[B], R[B+1], conversion C, R[B+2])`: value, expression text, format spec (`''` when absent). C: 0 none, 1 `s`, 2 `r`, 3 `a`. |
| `6a` | `LOAD_LOCALS` | `AD(W, Z)` | `R[A]` = the current locals mapping (class bodies capture it for PEP 649). |
| `6b` | `LOAD_FROM_DICT_OR_GLOBALS` | `ABC(W, R, N)` | `R[A]` = name C from mapping `R[B]`, else globals, else builtins. |
| `6c` | `LOAD_FROM_DICT_OR_DEREF` | `ABC(W, R, U) + N` | `R[A]` = name X from mapping `R[B]`, else the contents of cell C. |
| `6d` | `LOAD_COMMON_CONST` | `AD(W, FLG)` | `R[A]` = the builtin selected by `CommonConst` id D. |
| `6e` | `LOAD_SUPER_ATTR` | `ABC(W, R_INTERP, I_ATTR) + FLG` | `R[A]` = attribute C of `super(…)` without building it: `R[B]` the loaded `super`, `R[B+1]`/`R[B+2]` the class and object (`__class__` and the first argument for `super()`); X 0 = `super()`, 1 = `super(R[B+1], R[B+2])`. |
| `6f` | `LOAD_SUPER_METHOD` | `ABC(W_METHOD, R_INTERP, I_ATTR) + FLG` | As `LOAD_SUPER_ATTR` for a method call: callable to `R[A]`, object or `NoSelf` to `R[A+2]` (F6). |
| `70` | `ADDVV` | `ABC(W, R, R)` | `R[A] = R[B] + R[C]`. |
| `71` | `SUBVV` | `ABC(W, R, R)` | `R[A] = R[B] - R[C]`. |
| `72` | `MULVV` | `ABC(W, R, R)` | `R[A] = R[B] * R[C]`. |
| `73` | `MATMULVV` | `ABC(W, R, R)` | `R[A] = R[B] @ R[C]`. |
| `74` | `TRUEDIVVV` | `ABC(W, R, R)` | `R[A] = R[B] / R[C]`. |
| `75` | `FLOORDIVVV` | `ABC(W, R, R)` | `R[A] = R[B] // R[C]`. |
| `76` | `MODVV` | `ABC(W, R, R)` | `R[A] = R[B] % R[C]`. |
| `77` | `POWVV` | `ABC(W, R, R)` | `R[A] = R[B] ** R[C]`. |
| `78` | `LSHIFTVV` | `ABC(W, R, R)` | `R[A] = R[B] << R[C]`. |
| `79` | `RSHIFTVV` | `ABC(W, R, R)` | `R[A] = R[B] >> R[C]`. |
| `7a` | `ANDVV` | `ABC(W, R, R)` | `R[A] = R[B] & R[C]`. |
| `7b` | `XORVV` | `ABC(W, R, R)` | `R[A] = R[B] ^ R[C]`. |
| `7c` | `ORVV` | `ABC(W, R, R)` | `R[A] = R[B] \| R[C]`. |
| `80` | `ADDVK` | `ABC(W, R, K)` | `R[A] = R[B] + K[C]`. |
| `81` | `SUBVK` | `ABC(W, R, K)` | `R[A] = R[B] - K[C]`. |
| `82` | `MULVK` | `ABC(W, R, K)` | `R[A] = R[B] * K[C]`. |
| `83` | `MATMULVK` | `ABC(W, R, K)` | `R[A] = R[B] @ K[C]`. |
| `84` | `TRUEDIVVK` | `ABC(W, R, K)` | `R[A] = R[B] / K[C]`. |
| `85` | `FLOORDIVVK` | `ABC(W, R, K)` | `R[A] = R[B] // K[C]`. |
| `86` | `MODVK` | `ABC(W, R, K)` | `R[A] = R[B] % K[C]`. |
| `87` | `POWVK` | `ABC(W, R, K)` | `R[A] = R[B] ** K[C]`. |
| `88` | `LSHIFTVK` | `ABC(W, R, K)` | `R[A] = R[B] << K[C]`. |
| `89` | `RSHIFTVK` | `ABC(W, R, K)` | `R[A] = R[B] >> K[C]`. |
| `8a` | `ANDVK` | `ABC(W, R, K)` | `R[A] = R[B] & K[C]`. |
| `8b` | `XORVK` | `ABC(W, R, K)` | `R[A] = R[B] ^ K[C]`. |
| `8c` | `ORVK` | `ABC(W, R, K)` | `R[A] = R[B] \| K[C]`. |
| `90` | `ADDKV` | `ABC(W, R, K)` | `R[A] = K[C] + R[B]`. |
| `91` | `SUBKV` | `ABC(W, R, K)` | `R[A] = K[C] - R[B]`. |
| `92` | `MULKV` | `ABC(W, R, K)` | `R[A] = K[C] * R[B]`. |
| `93` | `MATMULKV` | `ABC(W, R, K)` | `R[A] = K[C] @ R[B]`. |
| `94` | `TRUEDIVKV` | `ABC(W, R, K)` | `R[A] = K[C] / R[B]`. |
| `95` | `FLOORDIVKV` | `ABC(W, R, K)` | `R[A] = K[C] // R[B]`. |
| `96` | `MODKV` | `ABC(W, R, K)` | `R[A] = K[C] % R[B]`. |
| `97` | `POWKV` | `ABC(W, R, K)` | `R[A] = K[C] ** R[B]`. |
| `98` | `LSHIFTKV` | `ABC(W, R, K)` | `R[A] = K[C] << R[B]`. |
| `99` | `RSHIFTKV` | `ABC(W, R, K)` | `R[A] = K[C] >> R[B]`. |
| `9a` | `ANDKV` | `ABC(W, R, K)` | `R[A] = K[C] & R[B]`. |
| `9b` | `XORKV` | `ABC(W, R, K)` | `R[A] = K[C] ^ R[B]`. |
| `9c` | `ORKV` | `ABC(W, R, K)` | `R[A] = K[C] \| R[B]`. |
| `a0` | `IADDVV` | `ABC(W, R, R)` | `R[A] = R[B] += R[C]` (`__iadd__` first). |
| `a1` | `ISUBVV` | `ABC(W, R, R)` | `R[A] = R[B] -= R[C]`. |
| `a2` | `IMULVV` | `ABC(W, R, R)` | `R[A] = R[B] *= R[C]`. |
| `a3` | `IMATMULVV` | `ABC(W, R, R)` | `R[A] = R[B] @= R[C]`. |
| `a4` | `ITRUEDIVVV` | `ABC(W, R, R)` | `R[A] = R[B] /= R[C]`. |
| `a5` | `IFLOORDIVVV` | `ABC(W, R, R)` | `R[A] = R[B] //= R[C]`. |
| `a6` | `IMODVV` | `ABC(W, R, R)` | `R[A] = R[B] %= R[C]`. |
| `a7` | `IPOWVV` | `ABC(W, R, R)` | `R[A] = R[B] **= R[C]`. |
| `a8` | `ILSHIFTVV` | `ABC(W, R, R)` | `R[A] = R[B] <<= R[C]`. |
| `a9` | `IRSHIFTVV` | `ABC(W, R, R)` | `R[A] = R[B] >>= R[C]`. |
| `aa` | `IANDVV` | `ABC(W, R, R)` | `R[A] = R[B] &= R[C]`. |
| `ab` | `IXORVV` | `ABC(W, R, R)` | `R[A] = R[B] ^= R[C]`. |
| `ac` | `IORVV` | `ABC(W, R, R)` | `R[A] = R[B] \|= R[C]`. |
| `b0` | `IADDVK` | `ABC(W, R, K)` | `R[A] = R[B] += K[C]` (`__iadd__` first). |
| `b1` | `ISUBVK` | `ABC(W, R, K)` | `R[A] = R[B] -= K[C]`. |
| `b2` | `IMULVK` | `ABC(W, R, K)` | `R[A] = R[B] *= K[C]`. |
| `b3` | `IMATMULVK` | `ABC(W, R, K)` | `R[A] = R[B] @= K[C]`. |
| `b4` | `ITRUEDIVVK` | `ABC(W, R, K)` | `R[A] = R[B] /= K[C]`. |
| `b5` | `IFLOORDIVVK` | `ABC(W, R, K)` | `R[A] = R[B] //= K[C]`. |
| `b6` | `IMODVK` | `ABC(W, R, K)` | `R[A] = R[B] %= K[C]`. |
| `b7` | `IPOWVK` | `ABC(W, R, K)` | `R[A] = R[B] **= K[C]`. |
| `b8` | `ILSHIFTVK` | `ABC(W, R, K)` | `R[A] = R[B] <<= K[C]`. |
| `b9` | `IRSHIFTVK` | `ABC(W, R, K)` | `R[A] = R[B] >>= K[C]`. |
| `ba` | `IANDVK` | `ABC(W, R, K)` | `R[A] = R[B] &= K[C]`. |
| `bb` | `IXORVK` | `ABC(W, R, K)` | `R[A] = R[B] ^= K[C]`. |
| `bc` | `IORVK` | `ABC(W, R, K)` | `R[A] = R[B] \|= K[C]`. |
| `be` | `LOAD_ATTR_GETSET` | `ABC(W, R, I_ATTR) => LOAD_ATTR` | Quickened `LOAD_ATTR`: a builtin getset descriptor read through its native getter. |
| `bf` | `CALL_BUILTIN_TYPE` | `ABC(W, CALL_ARGS, CNT) + I_CALL => CALL` | Quickened `CALL`: an exact builtin type constructed through its direct native entry. |
| `c0` | `CALL_KW_PY_EXACT` | `ABC(W, CALL_ARGS, CNT) + I_CALL => CALL_KW` | Quickened `CALL_KW`: a Python function entered with a cached keyword permutation. |
| `c1` | `GET_ITEM_STR_INT` | `ABC(W, R, R) + I_ITEM => GET_ITEM` | Quickened `GET_ITEM`: exact str indexed by a small int. |
| `c2` | `ITER_NEXT_NATIVE` | `ABC(W, R, I_ITER) + J => ITER_NEXT` | Quickened `ITER_NEXT`: exact native iterator advanced through its next hook. |
| `c3` | `LOAD_METHOD_POLY` | `ABC(W_METHOD, R, I_ATTR) => LOAD_METHOD` | Quickened `LOAD_METHOD`: up to four receiver types cached per site. |
| `c4` | `SET_ITEM_DICT` | `ABC(R, R, R) + I_ITEM => SET_ITEM` | Quickened `SET_ITEM`: exact dict, or a subclass instance with dict's `__setitem__`, with a key hashed without running Python. |
| `c5` | `SET_ITEM_LIST_INT` | `ABC(R, R, R) + I_ITEM => SET_ITEM` | Quickened `SET_ITEM`: exact list with a small-int index. |
| `c6` | `LOAD_METHOD_MODULE` | `ABC(W_METHOD, R, I_ATTR) => LOAD_METHOD` | Quickened `LOAD_METHOD`: module attribute guarded by the namespace keys version; writes the value and `NoSelf`. |
| `c7` | `ITER_NEXT_STR` | `ABC(W, R, I_ITER) + J => ITER_NEXT` | Quickened `ITER_NEXT`: exact str iterator yielding the shared one-character strings. |
| `c8` | `STORE_ATTR_NAMESPACE` | `ABC(R, R, I_ATTR) => STORE_ATTR` | Quickened `STORE_ATTR`: store into the receiver's materialised `__dict__`, guarded by type version plus namespace keys version. |
| `c9` | `LOAD_ATTR_NAMESPACE` | `ABC(W, R, I_ATTR) => LOAD_ATTR` | Quickened `LOAD_ATTR`: entry of the receiver's materialised `__dict__`, guarded by type version plus namespace keys version. |
| `ca` | `LOAD_ATTR_POLY` | `ABC(W, R, I_ATTR) => LOAD_ATTR` | Quickened `LOAD_ATTR`: 2–4-way polymorphic cache keyed by the receiver's type version. |
| `cb` | `CALL_METHOD_NATIVE` | `ABC(W, METHOD_ARGS, CNT) + I_CALL => CALL_METHOD` | Quickened `CALL_METHOD`: method-descriptor call guarded by descriptor identity and the receiver's exact type, calling the native method body directly. |
| `cc` | `STORE_ATTR_PROPERTY` | `ABC(R, R, I_ATTR) => STORE_ATTR` | Quickened `STORE_ATTR`: type-version guard, then the Python property setter runs as an ordinary frame in the current driver. |
| `cd` | `LOAD_ATTR_PROPERTY` | `ABC(W, R, I_ATTR) => LOAD_ATTR` | Quickened `LOAD_ATTR`: type-version guard, then the Python property getter runs as an ordinary frame in the current driver. |
| `ce` | `ITER_NEXT_GEN` | `ABC(W, R, I_ITER) + J => ITER_NEXT` | Quickened `ITER_NEXT`: exact generator, resumed in the current driver. |
| `cf` | `LOAD_ATTR_CLASS` | `ABC(W, R, I_ATTR) => LOAD_ATTR` | Quickened `LOAD_ATTR`: attribute found on the type with no instance shadowing; type-version guard, value cached in the site. |
| `d0` | `LOAD_ATTR_SLOT` | `ABC(W, R, I_ATTR) => LOAD_ATTR` | Quickened `LOAD_ATTR`: guarded slot load at a cached offset. |
| `d1` | `LOAD_ATTR_DICT` | `ABC(W, R, I_ATTR) => LOAD_ATTR` | Quickened `LOAD_ATTR`: guarded load from the instance's inline values. |
| `d2` | `STORE_ATTR_SLOT` | `ABC(R, R, I_ATTR) => STORE_ATTR` | Quickened `STORE_ATTR`: guarded slot store with barrier. |
| `d3` | `LOAD_GLOBAL_CACHED` | `AD(W, I_GLOBAL) => LOAD_GLOBAL` | Quickened `LOAD_GLOBAL`: dict identity and keys-version guard, then reload. |
| `d4` | `CALL_PY_EXACT` | `ABC(W, CALL_ARGS, CNT) + I_CALL => CALL` | Quickened `CALL`: exact Python function with matching positional arity. |
| `d5` | `CALL_NATIVE` | `ABC(W, CALL_ARGS, CNT) + I_CALL => CALL` | Quickened `CALL`: exact native function. |
| `d6` | `CALL_METHOD_PY_EXACT` | `ABC(W, METHOD_ARGS, CNT) + I_CALL => CALL_METHOD` | Quickened `CALL_METHOD`: exact Python function callee. |
| `d7` | `GET_ITEM_LIST_INT` | `ABC(W, R, R) + I_ITEM => GET_ITEM` | Quickened `GET_ITEM`: exact list indexed by an immediate int. |
| `d8` | `GET_ITEM_TUPLE_INT` | `ABC(W, R, R) + I_ITEM => GET_ITEM` | Quickened `GET_ITEM`: exact tuple indexed by an immediate int. |
| `d9` | `ITER_NEXT_LIST` | `ABC(W, R, I_ITER) + J => ITER_NEXT` | Quickened `ITER_NEXT`: exact list iterator. |
| `da` | `ITER_NEXT_TUPLE` | `ABC(W, R, I_ITER) + J => ITER_NEXT` | Quickened `ITER_NEXT`: exact tuple iterator. |
| `db` | `ITER_NEXT_RANGE` | `ABC(W, R, I_ITER) + J => ITER_NEXT` | Quickened `ITER_NEXT`: exact range iterator. |
| `dc` | `LOAD_METHOD_FUNC` | `ABC(W_METHOD, R, I_ATTR) => LOAD_METHOD` | Quickened `LOAD_METHOD`: plain function found on the type, no bound object. |
| `dd` | `GET_ITEM_DICT` | `ABC(W, R, R) + I_ITEM => GET_ITEM` | Quickened `GET_ITEM`: exact dict, or a subclass instance with dict's `__getitem__`, with guarded key. |
| `de` | `STORE_ATTR_DICT` | `ABC(R, R, I_ATTR) => STORE_ATTR` | Quickened `STORE_ATTR`: guarded store into the instance's inline values. |
| `df` | `LOAD_ATTR_MODULE` | `ABC(W, R, I_ATTR) => LOAD_ATTR` | Quickened `LOAD_ATTR`: module attribute; namespace keys-version guard and cached entry index. |
| `af` | `STORE_ATTR_POLY` | `ABC(R, R, I_ATTR) => STORE_ATTR` | Quickened `STORE_ATTR`: 2–4-way polymorphic cache keyed by the receiver's type version, each entry an inline-value or slot-field store (in the arithmetic block's last spare byte: be–df is full). |
| `f6` | `CMP_K` | `ABC(W, R, K) + FLG` | Store `R[B] op K[C]` (or `K[C] op R[B]` with `KLeft`) in `R[A]`; X is the comparison flags byte with branch sense clear. Rich results are not coerced. |

### 5.4 Consuming `for_each_op!`

```rust
#[macro_export]
macro_rules! for_each_op { ($callback:ident) => { $callback! { /* rows */ } } }
```

`for_each_op!(my_macro)` expands to `my_macro! { rows }`, one row per opcode in ascending order:

```text
/// doc comment (becomes #[doc = "…"])
0x63 CALL [ABC(W, CALL_ARGS, CNT) + I_CALL],
```

Match rows with `$( $(#[$attr:meta])* $num:literal $name:ident [ $($layout:tt)* ] ),* $(,)?`. Treat the bracketed layout as opaque: its shorthands are private to `abi`. Read roles with `Op::info()`. `$name` is the `Op` variant. macro_rules cannot build new identifiers, so name generated items after the mnemonic itself.

**`vm`: one threaded handler per opcode, the table, and the match driver.** Bodies live in a module `ops` as `unsafe fn LOAD_CONST(st: &mut St) -> Ctl`, and so on.

```rust
use abi::{Ctl, Entry, Ins, Op, St, Thread, Value, for_each_op};

macro_rules! dispatch {
    ($( $(#[$attr:meta])* $num:literal $name:ident [ $($layout:tt)* ] ),* $(,)?) => {
        #[expect(non_snake_case, reason = "handlers are named after mnemonics")]
        mod threaded {
            use super::*;
            $(
                pub unsafe extern "rust-preserve-none" fn $name(
                    pc: *const Ins, base: *mut Value, kbase: *const Value,
                    dispatch: *const Entry, th: *mut Thread, ins: Ins,
                ) -> u64 {
                    let mut st = St { pc, base, kbase, th, ins };
                    // SAFETY: drivers only enter with verified code and a live frame.
                    unsafe {
                        match super::ops::$name(&mut st) {
                            Ctl::Next => {
                                let next = st.fetch();
                                become ((*dispatch.add(usize::from(next.op_byte()))).0)(
                                    st.pc, st.base, st.kbase, dispatch, st.th, next)
                            }
                            Ctl::Raise => super::unwind_threaded(st, dispatch),
                            Ctl::Exit(word) => word,
                        }
                    }
                }
            )*
        }

        pub static THREADED: [Entry; 256] = {
            let mut table = [Entry(invalid_opcode); 256];
            $( table[$num] = Entry(threaded::$name); )*
            table
        };

        /// Body of the `loop { match }` driver for one fetched instruction.
        unsafe fn step(st: &mut St) -> Ctl {
            // SAFETY: as for the threaded handlers.
            unsafe {
                match st.ins.op() {
                    $( Some(Op::$name) => ops::$name(st), )*
                    None => invalid_opcode_ctl(st),
                }
            }
        }
    };
}
for_each_op!(dispatch);
```

**`compiler`: per-opcode help text for the disassembler**, taken from the row docs:

```rust
macro_rules! op_docs {
    ($( $(#[doc = $doc:literal])* $num:literal $name:ident [ $($layout:tt)* ] ),* $(,)?) => {
        pub const fn op_doc(op: abi::Op) -> &'static str {
            match op { $( abi::Op::$name => concat!($($doc),*), )* }
        }
    };
}
abi::for_each_op!(op_docs);
```

The disassembler formats operands from `op.info()`: for example `Role::Const` prints `K[i]` and the constant's repr, and `Role::Jump` prints the absolute target.

### 5.5 `BR_CMP` comparison flags

```text
flags = id | k_left << 4 | sense << 7
id: CmpOp in bits 0–3 (0..=9)
bit 4 set: the constant is the left operand (invalid for BR_CMP_VV)
bits 5–6: zero
bit 7 set: branch when the comparison is false (invalid for CMP_K)
```

```rust
#[repr(u8)] #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CmpOp { Eq = 0, Ne = 1, Lt = 2, Le = 3, Gt = 4, Ge = 5, Is = 6, IsNot = 7, In = 8, NotIn = 9 }

#[repr(u8)] #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CmpOrdering { Less = 0, Equal = 1, Greater = 2, Unordered = 3 }

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum BranchSense { IfTrue, IfFalse }

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct CmpFlags { /* private: op, sense, constant_left */ }
```

| Signature | Meaning |
|---|---|
| `pub const CmpOp::ALL: [CmpOp; 10]` | All ids in order. |
| `pub const fn CmpOp::from_u8(id: u8) -> Option<CmpOp>` | `None` above 9. |
| `pub const fn CmpOp::name(self) -> &'static str` | `EQ`, `NE`, `LT`, `LE`, `GT`, `GE`, `IS`, `IS_NOT`, `IN`, `NOT_IN`. |
| `pub fn CmpOp::from_name(name: &str) -> Option<CmpOp>` | Inverse of `name`. |
| `pub const fn CmpOp::is_ordering(self) -> bool` | True for `Eq`…`Ge`, the ids decided by an ordering outcome. |
| `pub const fn CmpOp::accepts(self, outcome: CmpOrdering) -> bool` | `MASK[id] >> outcome & 1` with `MASK` = EQ `0b0010`, NE `0b1101`, LT `0b0001`, LE `0b0011`, GT `0b0100`, GE `0b0110`. No branch on the id. `Unordered` (NaN) satisfies only `NE`. Ordering ids only (debug-asserted). |
| `pub const CmpOrdering::ALL: [CmpOrdering; 4]` | Outcomes in mask-bit order. |
| `pub const fn CmpOrdering::from_ordering(ordering: core::cmp::Ordering) -> CmpOrdering` | From a total comparison such as `Value::int_cmp`. |
| `pub const fn CmpOrdering::of_f64(a: f64, b: f64) -> CmpOrdering` | IEEE comparison; `Unordered` when either is NaN. |
| `pub const fn CmpFlags::new(op: CmpOp, sense: BranchSense) -> CmpFlags` | Flags to encode. |
| `pub const fn CmpFlags::to_u8(self) -> u8` | The C byte. |
| `pub const fn CmpFlags::from_u8(byte: u8) -> Option<CmpFlags>` | Decodes the flags byte; `None` if bits 5–6 are set or the id is above 9. |
| `pub const fn CmpFlags::with_constant_left(self) -> CmpFlags` / `constant_left(self) -> bool` | Select or query constant-left operand order. |
| `pub const fn CmpFlags::op(self) -> CmpOp` / `sense(self) -> BranchSense` | Parts. |
| `pub const fn CmpFlags::taken(self, outcome: CmpOrdering) -> bool` | Fast path: `op.accepts(outcome) ^ (sense == IfFalse)`. |
| `pub const fn CmpFlags::branches_on(self, truth: bool) -> bool` | Generic path: whether the branch is taken given the Python truth of the comparison's result. |

Standalone `CMP_*` opcodes keep the rich-comparison result; only the branch forms truth-test it.

```rust
// compiler: `if a < b:` jumps over the body when the test fails.
let c = CmpFlags::new(CmpOp::Lt, BranchSense::IfFalse).to_u8();
code.push(Ins::abc(Op::BR_CMP_VV, a, b, c));
code.push(Ins::x_jump(else_pc - (code.len() as i32 + 1)));

// vm: BR_CMP_VV body (flags were checked by the verifier).
let (x, y) = unsafe { (st.r(st.a()), st.r(st.b())) };
let displacement = unsafe { st.fetch() }.x_displacement();
let flags = CmpFlags::from_u8(st.c() as u8).unwrap();
let taken = if flags.op().is_ordering() && x.is_int() && y.is_int() {
    flags.taken(CmpOrdering::from_ordering(x.int_cmp(y)))
} else if flags.op().is_ordering() && x.is_float() && y.is_float() {
    flags.taken(CmpOrdering::of_f64(x.as_f64(), y.as_f64()))
} else {
    match slow_compare_truth(st, flags.op(), x, y) {   // vm helper, None when it raised
        Some(truth) => flags.branches_on(truth),
        None => return Ctl::Raise,
    }
};
if taken {
    branch_barrier();
    unsafe { st.jump(displacement) };
}
```

## 6. Dispatch ABI (PLAN §2.7)

```rust
pub type Handler = unsafe extern "rust-preserve-none" fn(
    *const Ins,   // pc: after the core word
    *mut Value,   // base
    *const Value, // kbase
    *const Entry, // dispatch table
    *mut Thread,  // th
    Ins,          // ins: the core word
) -> u64;         // the driver's exit word

#[derive(Clone, Copy)] #[repr(transparent)]
pub struct Entry(pub Handler);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Ctl { Next, Raise, Exit(u64) }

#[derive(Clone, Copy, Debug)]
pub struct St { pub pc: *const Ins, pub base: *mut Value, pub kbase: *const Value,
                pub th: *mut Thread, pub ins: Ins }
```

- `Ctl::Next`: fetch the instruction at `st.pc`. Calls and returns also end here, after updating `pc`, `base` and `kbase`.
- `Ctl::Raise`: an exception is pending in `th.exc`; run the unwinder.
- `Ctl::Exit(word)`: leave the driver.

| Signature (on `St`) | Meaning |
|---|---|
| `pub const fn a(&self) -> usize` / `b` / `c` / `d` | Fields of `st.ins`. |
| `pub const fn sd(&self) -> isize` | Signed D. |
| `pub const unsafe fn r(&self, i: usize) -> Value` | Register `i`; must be in the frame. |
| `pub const unsafe fn w(&self, i: usize, value: Value)` | Writes register `i`; stack writes never need a barrier (G3). |
| `pub const unsafe fn k(&self, i: usize) -> Value` | Constant `K[i]`. |
| `pub const unsafe fn fetch(&mut self) -> Ins` | Reads the word at `pc` and steps past it: the handler's X word, or the driver's next core word. |
| `pub const unsafe fn jump(&mut self, displacement: isize)` | `pc += displacement`. Call it after fetching the X word. |
| `pub fn branch_barrier()` | Empty `asm!` on the taken side of a conditional PC change, so the branch stays a branch and does not become a `csel`/`cmov` (D4). |

Slow paths (D3) are `#[cold] #[inline(never)] extern "C" fn(th: *mut Thread, …) -> u64`; `vm` defines them. D2 (save `th.pc` and `th.base` before anything that can allocate, raise or run Python) belongs to `vm`'s `slow!` macro, because only the handler knows where its instruction started.

## 7. Thread

```rust
#[repr(C)] #[derive(Debug)]
pub struct Thread {
    pub pc: *const Ins,          // start of the current instruction, saved before slow calls (D2)
    pub base: *mut Value,        // BASE of the running frame, saved with pc
    pub poll: AtomicU32,         // safepoint request bits, tested on every backward jump (D5)
    pub depth: u32,              // Python frames on the value stack (frame push ++, frame pop --)
    pub exc: Value,              // pending exception while a helper returns Value::ERR; NONE otherwise (GC root)
    pub stack_start: *mut Value, // first value-stack slot
    pub stack_end: *mut Value,   // one past the last usable slot; guard page starts here; ENTER checks it
    pub high_water: *mut Value,  // highest slot used; GC refills [top, high_water) with None (F1)
    pub recursion_limit: u32,    // cached interpreter limit (sys.setrecursionlimit)
    /* private */ extra_roots: *mut RootRange,
    /* private */ runtime: *mut (),
    /* private */ vm: *mut (),
    /* private */ interp: *mut (),
}
```

| Item | Meaning |
|---|---|
| `pub const POLL_GC: u32` | bit 0: the collector requested a safepoint |
| `pub const POLL_SIGNAL: u32` | bit 1: Python signal handlers must run |
| `pub const POLL_ASYNC_EXC: u32` | bit 2: an asynchronous exception was delivered |
| `pub const POLL_QUEUES_DUE: u32` | bit 3: the work `POLL_WEAKREF` requested must not wait for JIT trace code to leave (it waited through further collections) |
| `pub const POLL_WEAKREF: u32` | bit 16: requests the "collector queues" service (Phase 7, [gc.md](gc.md)): queued weak-reference callbacks run first, then finalizers. Outside `TRACE_POLL_BITS`: trace code does not leave for it ([jit.md](jit.md) §10.5 "Determinism") |
| `pub const POLL_COLLECTED: u32` | bit 4: a collection finished and its statistics await the collection hook |
| `pub const POLL_GIL: u32` | bit 5: another thread has waited a switch interval for the GIL |
| `pub const POLL_REMOTE: u32` | bit 6: `sys.remote_exec` posted a script for the main thread |
| `pub const POLL_PENDING_CALL: u32` | bit 7: run C pending calls on the main thread |
| `pub const POLL_CPU_PROFILE: u32` | bit 8: sample the main VM thread's published stack |
| `pub const POLL_STACK_SAMPLE: u32` | bit 9: the thread's stack sampler (`bun:jsc`) records its published stack |
| `pub const TRACE_POLL_BITS: u32` | `0xffff`, the low halfword: the bits JIT trace code (a loop's `POLL`, fast exit blocks) leaves for |
| `pub const DEFAULT_RECURSION_LIMIT: u32` | 1000, as in CPython |
| `pub const fn new(stack_start: *mut Value, stack_end: *mut Value) -> Thread` | No frame running: `base = high_water = stack_start`, `exc = NONE`, no poll bits set. |
| `pub fn request_poll(&self, bits: u32)` | Sets bits (relaxed `fetch_or`); safe from signal handlers and other threads. |
| `pub fn pending_poll(&self) -> u32` | One relaxed load. |
| `pub fn clear_poll(&self, bits: u32)` | Clears bits. |
| `pub const fn extra_roots(&self) -> *mut RootRange` | Head of the extra-root list, or null. |
| `pub const unsafe fn link_roots(&mut self, range: *mut RootRange)` | Links at the head; `range` must stay at its address until unlinked. |
| `pub const unsafe fn unlink_roots(&mut self, range: *mut RootRange)` | Unlinks from anywhere in the list. |
| `pub unsafe fn report_scratch_roots(&self, visit: impl FnMut(&[Value]))` | Visits the active `rooted` windows, innermost first; the scanner must exclude writes to those windows. |
| `pub const fn exchange_execution(&mut self, other: &mut Thread)` | Swaps the fields of one execution on a value stack — `pc`, `base`, `depth`, the stack bounds, `high_water` and both root lists — with `other`'s; `exc`, `poll`, the recursion limit and the links stay with the OS thread (execution contexts, ADR 0179). |

`#[repr(C)] #[derive(Debug)] pub struct RootRange`: an intrusive doubly linked node covering a run of `Value`s in Rust-owned memory that the collector treats as roots (G1).

| Signature | Meaning |
|---|---|
| `pub const fn new(start: *const Value, len: usize) -> RootRange` | Unlinked node. |
| `pub const fn set(&mut self, start: *const Value, len: usize)` | Update after the covered memory moved or resized. |
| `pub const fn start(&self) -> *const Value` / `len(&self) -> usize` / `is_empty(&self) -> bool` | Covered run. |
| `pub const fn next(&self) -> *mut RootRange` | Next node, null at the end. |

`rooted(cx, len, body)` and its fallible form `try_rooted(cx, len, body)` provide scoped
`RootSlots` to `body` for a running `RootContext`. The first 16 slots fit in the stack
path; larger windows use Rust heap storage. A scope initializes only the requested slots
to `None` and puts them on a separate LIFO list. Scratch scopes pop this list on return or
unwind; explicitly linked `RootRange` nodes may outlive the scopes that created them.
`RootSlots` dereferences to `&[Value]` without a copy; writing or obtaining the underlying
`Cell<Value>`s requires a mutable borrow of the handle (not of the values). The
`RootContext` implementation must always resolve the same live thread across the scope.

**Context links.** Once `Thread` reaches its final address the embedder can install its
runtime, VM and shared interpreter links with `Thread::link`. Handlers and slow paths use
the typed accessors from `objects` and `vm`; the ABI leaves the pointed-to types opaque.
The links do not change during a GIL hand-off. The poll word and recursion limit have
thread-relative offsets and remain directly readable by generated code. Setting the recursion
limit refreshes every attached block under the interpreter GIL.

## 8. Usage examples

In these examples, names under `vm::`, `gc::` and `objects::` (`slow!`, `slow_truth`, `gc::barrier`, `objects::List`, `objects::trace_fields`) stand for those crates' own APIs. Only the `abi` items are fixed by this contract.

### A handler body (`vm`)

```rust
#[inline(always)]
unsafe fn ADDVK(st: &mut St) -> Ctl {
    // SAFETY: verified operands: B is in the frame, C indexes K.
    let (x, y) = unsafe { (st.r(st.b()), st.k(st.c())) };
    if x.is_int() && y.is_int() && let Some(sum) = x.int_add(y) {
        // SAFETY: A is a verified register.
        unsafe { st.w(st.a(), sum) };
        return Ctl::Next;
    }
    if x.is_float() && y.is_float() {
        // SAFETY: as above.
        unsafe { st.w(st.a(), Value::from_f64(x.as_f64() + y.as_f64())) };
        return Ctl::Next;
    }
    let r = slow!(st, binary_add(st.th, x.to_bits(), y.to_bits())); // vm macro: saves pc/base (D2)
    if Value::from_bits(r).is_err() { return Ctl::Raise; }
    // SAFETY: as above.
    unsafe { st.w(st.a(), Value::from_bits(r)) };
    Ctl::Next
}

#[inline(always)]
unsafe fn BR_TRUE(st: &mut St) -> Ctl {
    // SAFETY: verified register and jump target.
    unsafe {
        let v = st.r(st.a());
        let truth = if v.is_bool() {
            v.as_bool()
        } else {
            match slow_truth(st, v) {   // vm helper: saves pc/base, None when it raised
                Some(truth) => truth,
                None => return Ctl::Raise,
            }
        };
        if truth {
            branch_barrier();
            st.jump(st.sd());           // AJ: D is relative to the next instruction
        }
    }
    Ctl::Next
}
```

A handler with an X word calls `st.fetch()` before `st.jump(…)`, so the displacement counts from after the X word.

### A GC trace function (`gc`)

```rust
use abi::{GcHeader, ObjKind, Value};

/// Visit every Value an object holds. `mark` receives only heap values.
unsafe fn trace(obj: *mut GcHeader, mark: &mut impl FnMut(*mut GcHeader)) {
    // SAFETY: `obj` is a live, initialised object; layouts come from `objects`.
    unsafe {
        mark((*obj).ty().cast());                       // the type is always traced first
        let mut visit = |v: Value| if v.is_heap() { mark(v.as_ptr::<GcHeader>()) };
        match (*obj).kind() {
            ObjKind::Str | ObjKind::Bytes | ObjKind::BigInt => {} // pointer-free payload
            ObjKind::Cell => visit(*obj.add(1).cast::<Value>()),  // payload at GcHeader::SIZE
            ObjKind::List => {
                let list = obj.cast::<objects::List>();
                for i in 0..(*list).len { visit(*(*list).items.add(i)); }
            }
            other => objects::trace_fields(obj, other, &mut visit),
        }
    }
}

/// Conservative native-stack candidate: a NaN-boxed pointer or a raw address.
fn candidate(word: u64) -> usize {
    let v = Value::from_bits(word);
    if v.is_heap() { v.addr() } else { word as usize }
}

/// Precise roots registered by Rust code (G1).
unsafe fn scan_extra_roots(th: &abi::Thread, visit: &mut impl FnMut(Value)) {
    let mut node = th.extra_roots();
    while !node.is_null() {
        // SAFETY: linked nodes stay valid until unlinked.
        let range = unsafe { &*node };
        for i in 0..range.len() { visit(unsafe { *range.start().add(i) }); }
        node = range.next();
    }
}
```

### A container storing values (`objects`)

```rust
use abi::{GcHeader, Kind, ObjKind, Value};

#[repr(C)]
pub struct List { header: GcHeader, pub len: usize, pub cap: usize, pub items: *mut Value }

/// Boxes a freshly allocated list; `tag` is `Kind::Obj` for instances of list subclasses.
pub fn box_list(p: *mut List, tag: Kind) -> Value {
    debug_assert!(tag == ObjKind::List.exact_value_kind() || tag == Kind::Obj);
    Value::heap(tag, p)                       // exact list → Kind::List; subclass → Kind::Obj
}

pub unsafe fn list_set(list: *mut List, i: usize, v: Value) {
    // SAFETY: caller checked bounds; `items` is re-derived from the owner (G2).
    unsafe { *(*list).items.add(i) = v; }
    gc::barrier(list.cast());                 // every heap store (G3)
}
```

A Rust helper that needs temporary values across allocations uses scoped root slots (G1):

```rust
abi::rooted(rt, n, |rt, slots| {
    for (index, input) in inputs.enumerate() {
        slots.set(index, convert(rt, input)?);
    }
    tuple::from_slice(rt, slots)
})
```

### A bytecode emitter call (`compiler`)

```rust
use abi::{BranchSense, CmpFlags, CmpOp, Ins, Op};

fn emit_abc(code: &mut Vec<Ins>, op: Op, a: u16, b: u16, c: u16) {
    match (u8::try_from(a), u8::try_from(b), u8::try_from(c)) {
        (Ok(a), Ok(b), Ok(c)) => code.push(Ins::abc(op, a, b, c)),
        _ => code.extend(Ins::wide_abc(op, a, b, c)),
    }
}

// `x + 1` with x in r5, result in r7, constant 1 at K[3]:
emit_abc(&mut code, Op::ADDVK, 7, 5, 3);
// `while i < n` back-edge: BR_CMP_VV i, n, LT + X:J32 to the loop head.
let lt = CmpFlags::new(CmpOp::Lt, BranchSense::IfTrue);
code.push(Ins::abc(Op::BR_CMP_VV, i, n, lt.to_u8()));
let next_pc = code.len() as i32 + 1;          // after the X word
code.push(Ins::x_jump(loop_head - next_pc));
// Call site 12, callee staged at r10, 2 positional args at r12..r14, result to r9:
code.push(Ins::abc(Op::CALL, 9, 12, 2));
code.push(Ins::x(12));
assert_eq!(Op::CALL.words(), 2);
```

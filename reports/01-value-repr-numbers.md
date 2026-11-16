# 01 — Value representation and numbers

## 1. TL;DR

Ranked for an interpreter, not for a future tracing compiler. Expected wins below are hypotheses unless identified as measured.

1. **Immediate exact integers with checked arithmetic → eliminate allocation/GC traffic in counters, indices and ordinary arithmetic → moderate implementation cost.** Use full signed `i64`, promoting to bigint, never to float. LuaJIT's equivalent is only signed `i32` and promotes to binary64 (`lj_obj.h:962-977`; `vm_arm64.dasc:2816-2843`; `lj_meta.c:203-228`).
2. **One explicit type word and a pointer-preserving payload → cheap exact-builtin guards, full binary64/i64, straightforward precise roots → 16 rather than 8 bytes per value.** This is the recommendation, not a claim that density is unimportant. Measured raw scans cost **1.97×** as much for 16-byte slots; checked integer scans were approximately tied (§6).
3. **Separate tiny arithmetic paths from Python protocol dispatch → short predictable common paths → code duplication and mandatory exact-type guards.** Borrow LuaJIT's cold-fallback shape, not its string coercion or float-on-overflow semantics (`vm_x64.dasc:3403-3516`; `lj_meta.c:203-239`).
4. **Use hardware overflow flags → one arithmetic instruction plus a rarely taken branch → preserve original operands and GC roots for promotion.** AArch64: `adds; b.vs`; x86-64: `add; jo`. LuaJIT already uses the 32-bit versions (`vm_arm64.dasc:2829-2834`; `vm_x64.dasc:3424-3454`).
5. **Locale-free parsing with machine-integer fast paths and a correct rare fallback → avoid libc variability and common-input overhead → grammar normalization plus adversarial-input tests.** Borrow the structure, not LuaJIT's old base-100 converter wholesale (`lj_strscan.c:17-59,222-265,499-532`).
6. **Shortest-roundtrip conversion into caller-owned storage → correct Python `repr` without intermediate heap buffers → use a proven digit engine and Python-specific presentation.** LuaJIT's `%g`/14-digit default is explicitly insufficient (`lj_strfmt_num.c:624-629`; `lj_strfmt.h:67-72`).
7. **Shared integer/float/bool hashing and exact mixed comparisons → avoid wrong dict lookup and equality results → cold helpers for wide values.** LuaJIT's i32-to-double comparison is exact only because every i32 fits binary64 (`vm_arm64.dasc:2437-2454`).
8. **Keep the 8-byte NaN-box design fully specified and layout access centralized → credible density upgrade if real Python workloads justify it → address-space, provenance and smaller-integer constraints.** The measured bandwidth loss is real; the evidence does not yet show a whole-interpreter loss large enough to choose those constraints now.

**Interpreter-wide decision:** `#[repr(C)] Value { payload: Payload, tag: u64 }`, size 16, alignment 8, offsets 0/8; `Payload` is a union of `i64`, `f64`, native GC pointer, and `u64`. This is the single recommended baseline. The eight-byte format in §4 is a specified alternative, not a second supported runtime mode.

## 2. How LuaJIT does it

All bare `file:line` references below are relative to `LuaJIT-2.1/src/` in the supplied checkout. Instruction counts describe source-level assembly instructions, not cycles or decoded micro-operations.

### 2.1 Actual TValue and references

`TValue` is an eight-byte-aligned union, not a pointer to a separately allocated number. It overlays `uint64_t`, `lua_Number`, GC reference, integer/tag fields, frame data and two 32-bit words (`lj_obj.h:174-208`). Its fundamental size remains eight bytes with GC64; GC64 does **not** mean a 16-byte value (`lj_obj.h:174-208,243-255`).

Relevant layouts, condensed without changing field widths (`lj_obj.h:20-61,174-208`):

```c
struct MRef { /* GC64: */ uint64_t ptr64; /* else uint32_t ptr32 */ };
struct GCRef { /* GC64: */ uint64_t gcptr64; /* else uint32_t gcptr32 */ };
union TValue {
  uint64_t u64;
  double n;
  /* GC64: GCRef gcr; int64_t it64; */
  struct { int32_t i; uint32_t it; };  /* little-endian drawing */
  /* Non-GC64: low word is also a 32-bit GCRef. */
};
```

The common GC header is `GCRef nextgc; uint8_t marked; uint8_t gct`; its first field grows in GC64. The nearby “occupies 6 bytes” comment describes the 32-bit-reference case, not a literal GC64 header size (`lj_obj.h:54-64`). GC memory allocation and object-header policy otherwise belong to slice 04.

**Non-GC64, 32-bit GC references:**

```text
63                              32 31                              0
+---------------------------------+---------------------------------+
| itype (u32), for nonnumbers      | payload: i32 / GCRef32 / unused |
+---------------------------------+---------------------------------+
|                     IEEE-754 binary64, for numbers                 |
+-------------------------------------------------------------------+
```

The type word overlaps a double's most significant word. Values above `0xfff80000` in that word are reserved NaN encodings. Tags are small negative 32-bit integers to permit compact sign-extended immediate compares. A double is recognized by an ordering comparison, not a separate stored float tag (`lj_obj.h:226-241,263-289,782-814`). On a 64-bit host with GC64 disabled, references still occupy 32 bits and `checkptrGC` requires the lower 31-bit address range; light userdata has a distinct segmented representation (`lj_def.h:99-110`; `lj_obj.h:281-285,793-797`). “32-bit mode” therefore needs to distinguish pointer-reference mode from host instruction width.

**GC64:**

```text
63           51 50       47 46                                     0
+--------------+-----------+----------------------------------------+
| 1111111111111| tag nibble| GC pointer47 / zero-extended i32 / ones |
+--------------+-----------+----------------------------------------+
|                         raw binary64                             |
+------------------------------------------------------------------+

GC pointer:  u64(pointer) | (u64(internal_tag) << 47)
integer:     (u64(LJ_TISNUM) << 47) | u32(integer)
nil:         0xffff_ffff_ffff_ffff
false:       ~(1u64 << 47)
true:        ~(2u64 << 47)
```

The diagram and primitive bit patterns follow `lj_obj.h:243-255,263-295,857-866,962-966`. The sign plus exponent and quiet-NaN bit consume the fixed upper 13 ones. The next four bits encode the tag; the low 47 bits are payload. Although GC64's payload has 47 bits, **LuaJIT's immediate integer remains signed i32**, zero-extended as a bit pattern, not signed i47 (`lj_obj.h:247-254,950-977`).

Exact tag constants are `nil=~0u`, `false=~1u`, `true=~2u`, light userdata `~3u`, string `~4u`, upvalue `~5u`, thread `~6u`, prototype `~7u`, function `~8u`, trace `~9u`, cdata `~10u`, table `~11u`, userdata `~12u`, numeric marker `~13u` (`lj_obj.h:263-279`). GC64 shifting truncates these 32-bit negative values into the high 17 bits; arithmetic right shift reconstructs their signed form for testing (`lj_obj.h:782-786`; `vm_x64.dasc:276-304`).

Primitive tags are ordered so truthiness is a range test; numeric tags are ordered so integer is equality to the numeric marker, double is below it, and either numeric kind is at or below it. GC-kind detection is another arithmetic range test. This ordering avoids switches and multiple unrelated comparisons (`lj_obj.h:256-260,281-289,802-820`).

**NaNs are a representation invariant, not free spare storage.** The source assumes the VM's canonical NaN does not overlap tags and defines it as `0xfff8_0000_0000_0000`; accepting arbitrary externally supplied negative NaN payloads without checking that invariant would be unsafe (`lj_obj.h:228-232,950-953`; `lj_strscan.c:387-402`). Python's design must explicitly choose how arbitrary float bit patterns enter the runtime.

### 2.2 What “one compare” actually costs

With a separate 32-bit tag word, an exact-type test can directly compare the tag memory operand to an immediate. With GC64, “one comparison” does **not** imply one total instruction: extraction and branching remain (`lj_obj.h:782-814`; `vm_x64.dasc:276-309`).

Actual x64 GC64 numeric helper (`vm_x64.dasc:299-309`):

```asm
mov ITYPE, reg
sar ITYPE, 47
cmp ITYPEd, LJ_TISNUM
jne integer_miss           ; jae for double-only; ja for either number
```

The compare itself uses the short negative tag constant; the sequence still needs scratch-register space and a shift dependency. Pointer extraction uses `shl 17; shr 17`, and pointer tagging uses a 64-bit immediate materialization plus `or`, not a magically free cast (`vm_x64.dasc:258-273`). A loaded, already-validated float is just a register bit transfer to XMM (`movq`) or a direct scalar FP memory load; storing it needs no tag insertion (`vm_x64.dasc:3390-3417,3470-3472`).

Actual arm64 integer test and pointer test (`vm_arm64.dasc:277-305`):

```asm
cmp TISNUMhi, reg, lsr #32  ; i32 payload's upper 32 bits are fixed
bne integer_miss

asr ITYPE, reg, #47
cmn ITYPE, #-tp
and reg, reg, #LJ_GCVMASK   ; scheduled between compare and branch
bne wrong_pointer_kind
```

AArch64 folds a shift into the compare's operand for integers because all 15 upper payload bits are zero. The VM dedicates registers to numeric/nil constants; `add_TISNUM` then tags a zero-extended integer with one `add` (`vm_arm64.dasc:307-316`). For a validated pointer, masking is one logical instruction on this architecture. None of these scalar representations allocates a numeric box; “boxing” here means assembling tag bits, not allocating (`lj_obj.h:930-977`; `vm_arm64.dasc:313-316,2832-2835`).

The eight-byte slot gives eight values per 64-byte cache-line-sized window versus four for a 16-byte format. This is arithmetic about layout, not an assertion about the host's actual hardware cache-line size. It reduces traffic for stacks, arrays, hash entries and value copies; it also keeps each VM value in one general register (`lj_obj.h:174-208`; `vm_arm64.dasc:277-305,2816-2843`).

### 2.3 Number modes: the question's x64 premise needs correction

The architecture enum distinguishes single-only, single-default/dual-optional, dual-only, and dual-default/single-optional modes (`lj_arch.h:43-47`). In this checkout:

| Architecture | Number mode default/support | GC64 policy | Evidence |
|---|---|---|---|
| x86 | single default; dual selectable | not enabled by its architecture block | `lj_arch.h:188-200` |
| x86-64 | single default; **dual selectable** with `LUAJIT_NUMMODE=2` | enabled unless explicitly disabled; macOS requires it | `lj_arch.h:203-220,575-586` |
| ARM32 | dual only | 32-bit references | `lj_arch.h:245-264` |
| AArch64 | dual only | enabled | `lj_arch.h:278-305` |
| MIPS32/64 | dual only | GC64 for MIPS64 | `lj_arch.h:453-468` |

So “dual-number mode is not on x64” is false: the x64 handlers contain complete conditional integer implementations. It is not the **default** (`vm_x64.dasc:3420-3497`; `lj_arch.h:215,575-586`). GC64 and dual-number mode are independent decisions (`lj_arch.h:575-611`).

What the source proves about motivation: all-double x64 arithmetic is particularly compact—tag guards plus scalar SSE arithmetic, potentially with a memory source—while dual mode needs integer guards, overflow exits and retagging (`vm_x64.dasc:3383-3497`). ARM64's implementation explicitly exploits native integer flags and efficient integer tagging (`vm_arm64.dasc:2816-2843`). [INFERENCE] Avoiding integer/FP conversions and software-FP costs on some older targets helps explain dual mode; mature SSE throughput and fewer mixed-numeric branches help explain the x86 defaults. **The inspected files do not document a historical benchmark or universally valid reason for those defaults.** Do not turn this inference into a claim that Python should use all doubles.

GC64 expands GC addresses from a low-address 31-bit constraint to a low 47-bit constraint, not arbitrary native 64-bit addresses (`lj_def.h:49-52,106-110`; `lj_obj.h:291-295`). That is a real allocator/virtual-address contract, even on a 64-bit CPU.

### 2.4 Integer arithmetic, overflow and comparison

The arithmetic families specialize variable/constant and variable/variable source locations at VM generation time. `ADDVN` fetches a stack operand plus numeric constant; `ADDVV` fetches two stack operands; the arithmetic template otherwise shares its implementation (`vm_arm64.dasc:2765-2805`; `vm_x64.dasc:3383-3467`). This saves repeated runtime decoding and dispatch decisions, but opcode design is slice 08's responsibility.

AArch64 integer add/sub use **32-bit** flag-setting arithmetic; multiply uses signed widening multiply followed by a sign-extension consistency test (`vm_arm64.dasc:2816-2834`):

```asm
adds CARG1w, CARG1w, CARG2w
bvs vmeta_arith_vv
add CARG1, CARG1, TISNUM
str CARG1, [BASE, RA, lsl #3]

smull CARG1, CARG1w, CARG2w
cmp CARG1, CARG1, sxtw
mov CARG1w, CARG1w
bne vmeta_arith_vv
```

x64 dual arithmetic uses `add`/`sub`/`imul` on the low 32-bit registers and `jo` before integer tagging. Its overflow entry reloads bytecode operand indices so the slow helper sees the original stack operands, not a destroyed intermediate (`vm_x64.dasc:1004-1038,3420-3467`).

On overflow or mixed numeric inputs, `lj_meta_arith` first converts integer operands to double and numeric strings through the scanner, computes `lj_vm_foldarith`, and writes a double result. If coercion fails, it searches the left then right metamethod and arranges a call (`lj_meta.c:203-239`). This is *numeric promotion to floating point*, not arbitrary precision. The source stack operands surviving the hot path are crucial to both correctness and recovery.

Arm64 has an explicit FP variant reached after an integer guard miss; it verifies double operands before using FP arithmetic, with mixed cases falling back (`vm_arm64.dasc:2838-2856`). Single-mode x64 avoids that integer-first branch family entirely (`vm_x64.dasc:3482-3497`).

LuaJIT compares two i32 values directly; mixed integer/double comparison converts the i32 to double, which is exact because the full signed-i32 range fits the binary64 significand. It must still handle unordered FP comparisons correctly (`vm_arm64.dasc:2407-2463`; `vm_x64.dasc:2975-3034`). Extending the same algorithm to full Python i64/bigint is wrong.

Unary minus handles two Lua-specific numeric details: negating integer zero produces float `-0.0`; negating `INT32_MIN` produces double `2^31`. x64 branches to constants; AArch64 uses conditional selects after `negs` (`vm_x64.dasc:3302-3328`; `vm_arm64.dasc:2697-2713`). Python integer `-0` must remain integer zero, whereas float `-0.0` must keep its sign.

### 2.5 Modulo, division and power

Arm64 integer modulo rejects zero from its fast helper path, performs unsigned magnitude division/remainder, then corrects the remainder for operand signs (`vm_arm64.dasc:2162-2181,2825-2827`). The C `lj_vm_modi` expresses the same nonzero-divisor assumption and sign correction (`lj_vmmath.c:77-91`). x64 `MODVV` instead routes through its FP modulo path even when optional dual mode exists (`vm_x64.dasc:3505-3517`).

Float modulo is `x - floor(x/y)*y`: AArch64 uses `fdiv; frintm; fmul; fsub`; x64 synthesizes flooring using SSE and the `2^52` rounding trick. The C constant-folder deliberately separates multiplication from subtraction to prevent FMA changing rounding (`vm_arm64.dasc:2808-2814`; `vm_x64.dasc:2636-2667`; `lj_vmmath.c:44-64`).

`DIV*` uses floating division; `POW` calls the C math `pow` routine. AArch64 explicitly notes missing partial integer arithmetic for power (`vm_arm64.dasc:2868-2878`; `vm_x64.dasc:3502-3529`). Neither behavior is a Python integer-division/power implementation.

### 2.6 Light userdata is not a free arbitrary pointer

GC64 heap pointers must fit 47 bits. Arbitrary 64-bit light userdata is instead segmented: low 39 address bits plus an 8-bit segment index fit the 47-bit payload; the upper address component lives in a side table (`lj_obj.h:298-302,835-850`). Interning searches/grows that table and reserves the final segment to avoid an iterator-marker collision (`lj_udata.c:37-59`). Decoding therefore includes a side-table load, unlike ordinary GC pointer masking. Python need not inherit this mechanism: no CPython C API compatibility is required, and foreign handles can be ordinary heap wrapper objects.

### 2.7 String → number: what is actually implemented

LuaJIT's comments claim less than 3 KB x64 `-Os` code, no dynamic allocation and roughly 600 bytes of stack for its scanner. Those are **upstream claims, not measurements from this machine** (`lj_strscan.c:17-46`). Its portability rationale explicitly includes locale, hex syntax, rounding bugs, and nonstandard NaNs from libc `strtod` (`lj_strscan.c:17-32`).

The algorithm is not Eisel–Lemire, Grisu or Ryū. It first scans syntax, digit count, decimal point, sign and exponent while accumulating a small integer; short decimal integer inputs return directly. Decimal input otherwise becomes a fixed circular base-100 buffer: 512 bytes, at most 800 significant decimal digits retained, with excess nonzero digits summarized for rounding (`lj_strscan.c:48-71,183-221,375-532`).

For integer-looking decimals, up to 20 digits can take a `u64` accumulation route, with explicit range checks for the requested result format. Other cases scale base-100 digits up/down in factors of `2^6` until roughly 17–18 integral decimal digits remain, gather a sticky bit, convert the extracted integer and rescale with `ldexp` (`lj_strscan.c:222-265,276-333`). Division by 100 in the scaling loop is synthesized with a multiply/shift constant (`lj_strscan.c:279-291`).

Subnormal results need a special pre-rounding step to avoid double rounding when the extracted integer is converted and then rescaled; overflow/underflow are classified early (`lj_strscan.c:76-101,271-274`). Hex conversion accumulates up to 16 hex digits and summarizes later nonzero digits; binary/octal have their own bounded paths (`lj_strscan.c:105-179,338-372`).

The lexer and runtime conversion share this converter with different option flags. The lexer strips underscores while collecting the token; it selects integer-or-number according to dual mode. Runtime `lj_strscan_num` forces double and the dual-number wrapper can retag an exact i32 (`lj_lex.c:94-119`; `lj_strscan.c:535-553`; `lj_strscan.h:12-16`). Reuse the arithmetic conversion core; do not share permissive runtime grammar blindly with Python literals.

### 2.8 Number → string: not shortest-roundtrip by default

LuaJIT's formatter uses an `nd[64]` base-`10^9` extended decimal representation. Integral doubles fit exactly; the bounded fractional representation is sized for high-precision printf-style output, not a public arbitrary-precision decimal object (`lj_strfmt_num.c:99-117`). It shifts powers of two in chunks, using 64-bit intermediates, estimates decimal digit counts with a leading-bit approximation plus correction, and emits nine-digit blocks with fixed reciprocal arithmetic (`lj_strfmt_num.c:55-95,120-213`).

Rounding is explicitly ties-to-even. For low precision it can rescale by a precomputed power of ten, convert an interval around the rescaled value, and reject that shortcut if ±2 ULP perturbations cross an output rounding boundary. That avoids expensive exact conversion when the rounded digits are insensitive to the scale error (`lj_strfmt_num.c:248-311,414-484`). Special values and hexadecimal `%a` have separate paths (`lj_strfmt_num.c:316-404`).

Most importantly, `lj_strfmt_num` requests `STRFMT_G14`, i.e. 14 significant decimal digits. This is **not** a general binary64 shortest-roundtrip algorithm (`lj_strfmt_num.c:624-629`; `lj_strfmt.h:67-72`). Measured here: `tostring(1/3)` is `0.33333333333333`, and reparsing it does not equal the original. Python must not copy that default.

## 3. Python semantic gaps

### 3.1 Integers and numeric protocols

* Python integers have unbounded precision; float promotion destroys exactness at `2^53+1`, and often sooner than a Python program expects. Promotion must allocate a bigint result only when necessary, preserving integer type. Python's documented numeric model is the reference: [numeric types](https://docs.python.org/3.12/library/stdtypes.html#numeric-types-int-float-complex).
* An immediate i32 is too narrow for timestamp arithmetic, 64-bit masks and large indices. Signed47 NaN-boxing is markedly better but still boxes values starting at `2^46`; full i64 covers the much larger interval through `2^63-1`. None of these finite widths removes the bigint path.
* `bool` has its own exact type and two singleton identities but participates as 0/1 in integer arithmetic and hashing. `True + True` returns integer 2; bitwise operations on two bools have bool-specific result rules. Exact-type guards must not indiscriminately treat user int subclasses as immediate builtin integers ([boolean type](https://docs.python.org/3.12/library/stdtypes.html#boolean-type-bool)).
* Python does not convert `"2" + 3` to numeric addition. Binary special-method resolution includes reflected operations and proper-subclass precedence; it must honor `NotImplemented`. LuaJIT's left-then-right metamethod/coercion code is not reusable policy ([numeric emulation](https://docs.python.org/3.12/reference/datamodel.html#emulating-numeric-types)).
* User int/float subclasses stay heap objects with class-specific identity and overrides. Immediate tags designate **exact builtins** only. This leaves more specialization room than testing an arbitrary class hierarchy on every add.

### 3.2 Floor division, modulo, power, zero

For signed integers, native division truncates toward zero, whereas Python requires the floor quotient and a remainder with the divisor's sign. Given checked nonzero `b`, calculate truncating `(q,r)` then, if `r != 0 && sign(r) != sign(b)`, set `q -= 1; r += b`. Treat `MIN / -1` separately: the quotient promotes to bigint, the remainder is integer zero; never execute a trapping host division or Rust's overflowing division first.

Float `%` cannot be implemented as the LuaJIT expression `a-floor(a/b)*b` if the goal is CPython-compatible numerical behavior. CPython uses `fmod`, adjusts the nonzero remainder's sign, and forces zero remainder to have the divisor's sign. Float `//`/`divmod` share a corrected quotient and snap it to an integral value; zero divisors raise `ZeroDivisionError` rather than returning IEEE infinities. Primary implementation: [CPython 3.12 `float_rem`, `_float_div_mod`, `float_floor_div`](https://github.com/python/cpython/blob/3.12/Objects/floatobject.c#L649-L741).

Integer exponentiation with nonnegative exponent returns exact integer; negative exponent invokes float behavior subject to Python rules. Three-argument `pow` needs modular arithmetic, including the specified negative-exponent modular-inverse behavior. Negative-base fractional power and complex results need Python protocol/math policy, not an unconditional libc `pow` ([`pow`](https://docs.python.org/3.12/library/functions.html#pow)). These are cold numeric helpers, not added work on ordinary integer add.

### 3.3 Exact mixed comparison and hashing

`9007199254740993 == 9007199254740992.0` must be false. Blindly converting an i64 to binary64 can claim equality. Compare by sign, exponent/bit length and exact significand alignment, or use a bounded integer conversion whose range and fractional checks have already succeeded. CPython explicitly documents the precision hazards in its implementation ([`float_richcompare`](https://github.com/python/cpython/blob/3.12/Objects/floatobject.c#L406-L595)).

All equal numeric keys must have equal hashes: `hash(1) == hash(1.0) == hash(True)`, and `0.0`, `-0.0`, `0`, `False` must agree. Do not hash the value tag or raw float bits for numeric keys. Choose the documented rational-number reduction modulo `P=2^61-1` for both targets, including bigint limbs, binary64's exact rational value, sign, infinity and `-1 -> -2` normalization ([numeric hashing specification](https://docs.python.org/3.12/library/stdtypes.html#hashing-of-numeric-types)). No string-style hash randomization is inserted independently into these numeric hashes.

NaN is unequal even to itself at the language numeric-comparison level. Containers still require their identity shortcut before equality where specified; identity and numeric equality are different APIs ([sequence/container comparison rules](https://docs.python.org/3.12/reference/expressions.html#value-comparisons)). A shared constant hash for canonical immediate NaNs is correct though collision-heavy; per-object CPython NaN hashes are not an invariant we must duplicate.

### 3.4 Float text and identity

Python repr needs shortest correctly roundtripping digits, then Python's formatting rules, not 14 or always-17 significant digits. The normal CPython path requests dtoa mode 0; its renderer uses scientific notation below `1e-4` or at/above `1e16`, adds `.0` to non-exponential integral floats, and spells `nan`/`inf` specially ([`float_repr`](https://github.com/python/cpython/blob/3.12/Objects/floatobject.c#L389-L403), [renderer](https://github.com/python/cpython/blob/3.12/Python/pystrtod.c#L948-L1125), [mode-0 specification](https://github.com/python/cpython/blob/3.12/Python/dtoa.c#L2211-L2244)). Preserve `-0.0`.

Python permits reuse of equal immutable objects; it does not mandate CPython's allocation identity for every builtin arithmetic result ([data model](https://docs.python.org/3.12/reference/datamodel.html#objects-values-and-types)). The baseline therefore deliberately canonicalizes **identity**, not equality, for immediate builtin numerics by `(exact tag, payload bits)`. Copies preserve identity; float `+0.0` and `-0.0` can have distinct identities; equal integers of the same immediate value share identity. This differs from CPython's incidental `is` results. Heap subclasses always use heap identity. Do not promise CPython allocation-identity parity while recommending unboxed numerics.

Repeated identical NaN payloads consequently share immediate identity, while numerical `nan == nan` stays false; container identity shortcuts must consult the former API. If preserving distinct allocation identities of every NaN becomes an explicit compatibility requirement, NaNs need a heap form. The recommended 16-byte format preserves all incoming float bits; the eight-byte alternative must canonicalize tag-colliding NaNs or heap-box exceptional bit patterns.

## 4. Proposed design for our Rust interpreter

### 4.1 Recommended ABI and bit diagram

**Uncompiled design sketch**; the simpler `Payload`/`Value` structural shape was compiled in the measurement program, not this complete interpreter API.

```rust
#[repr(C)]
#[derive(Copy, Clone)]
pub union Payload {
    pub int: i64,
    pub float: f64,
    pub object: *mut GcHeader,
    pub bits: u64,
}
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Value {
    pub payload: Payload, // offset 0, exactly 8 bytes
    pub tag: u64,         // offset 8, exactly 8 bytes
}
// GcHeader is defined by slice 04, not by this report.
const NONE: u64 = 0;
const BOOL: u64 = 1;
const SMALL_INT: u64 = 2;
const FLOAT: u64 = 3;
const ELLIPSIS: u64 = 4;
const NOT_IMPLEMENTED: u64 = 5;
const UNBOUND: u64 = 6; // internal; never a Python-visible object
const HEAP_BIT: u64 = 0x100;
// Heap tags = HEAP_BIT | kind, where kind is a fixed u8 code.
// BigInt, str, bytes, list, tuple, dict, set, instance, function, ...
```

```text
Value, little-endian target memory, size16 align8:
byte offset  0                                                   7
             +---------------------------------------------------+
             | i64 / exact binary64 bits / native GC pointer      |
             +---------------------------------------------------+
byte offset  8                                                  15
             | tag:u64; currently all valid codes fit 9 bits      |
             +---------------------------------------------------+

None:     payload=0,   tag=0
False:    payload=0,   tag=1
True:     payload=1,   tag=1
SmallInt: payload=i64, tag=2, range [-2^63, 2^63-1]
Float:    payload=f64, tag=3, includes signed zero and all NaN bits
Heap:     payload=actual pointer, tag=0x100|kind
```

Use a `u64` tag, not a speculative `u32 tag + u32 aux` cache. Splitting the word saves **zero bytes** with an eight-byte payload; a cached hash, class epoch or refcount in copied values creates coherence problems, while a 32-bit identity token adds a side-table lifetime problem. Those belong in objects/caches, not every copied slot. Keep unused tag bits zero and the accessor boundary private, so a future demonstrably useful `aux` can be introduced without changing width. GC marking/movement state is never copied into this word.

Immediate construction performs no allocation. `Value::as_exact_i64`, `as_exact_float`, `as_gc_ptr`, `is_heap`, `numeric_eq`, `identity_eq`, `numeric_hash`, and `visit_gc_ptr_mut` are the abstraction boundary. Dispatch handlers alone may use published field offsets. Containers, parser constants and protocol helpers must not transmute values or assume a slot fits `u64`.

Use the heap-kind tag as an immutable cache of the object's builtin layout kind, not its mutable user class. `Instance` stays `Instance` when `__class__` changes; inspect the header/class where Python semantics require it. A tag test for exact `SmallInt`/`Float` cannot accidentally bypass a subclass override.

### 4.2 Fully specified eight-byte NaN-box alternative

This alternative deliberately uses **signed47**, not an imaginary full i64 in a 47-bit payload. It is LuaJIT-inspired rather than LuaJIT's exact i32 tag ordering.

```text
63           51 50       47 46                                     0
+--------------+-----------+----------------------------------------+
| 1111111111111| k=1..15   | payload47                              |
+--------------+-----------+----------------------------------------+
Tagged word = 0xfff8_0000_0000_0000 | (k << 47) | payload
TAGGED_MIN  = 0xfff8_8000_0000_0000
PAYLOAD_MASK= 0x0000_7fff_ffff_ffff
k=1: signed47 int, two's-complement payload, [-2^46, 2^46-1]
k=2: native low47 GC pointer; dynamic kind is in the object header
k=3: None, payload0
k=4: bool, payload0/1
k=5: Ellipsis, payload0
k=6: NotImplemented, payload0
k=7: internal Unbound, payload0
k=8..15: reserved; invalid until assigned
All remaining words: raw float, provided tag-colliding NaNs are normalized
Canonical NaN ingress: 0x7ff8_0000_0000_0000
Float test: word < TAGGED_MIN, unsigned
Int decode: ((word << 17) as i64) >> 17
Int encode: TAGGED_MIN | ((i as u64) & PAYLOAD_MASK)
```

Pointers have no embedded per-kind tags in this alternative; exact heap-kind checks need a header read. BigInts, including every integer outside signed47, use `k=2`; a pointer's payload is an address only if the provenance strategy below is implemented. `None`/bool never allocate. Signed i48 **does not fit** alongside this four-bit subtype field; gaining a bit needs a different tag budget.

An i32 variant could fix bits46..32 to zero, use the low32 signed payload, and gain LuaJIT's shifted-upper-word integer test. That variant promotes to bigint at `2^31`; it is strictly a different range/performance choice, not the proposed alternative. Signed47 loses that cheap upper32 test but greatly reduces promotions.

This NaN design must normalize *all* ingress paths and arithmetic results that might carry a colliding NaN, including FFI, binary unpacking and math helpers. If byte-exact NaN payload roundtrip through binary packing is required, add a heap `RawFloat` kind for colliding bit patterns rather than silently destroying bits. No extra tag is needed: `k=2` already supports it. The 16-byte baseline needs neither workaround.

### 4.3 Storage and register costs, side by side

The dict figures are illustrative contracts, not a claim about slice 03's chosen table format. Assume a dense entry with cached `u64 hash`, `Value key`, `Value value`; exclude shared headers, capacities and index/control arrays.

| Item | NaN-box 8B | Recommended 16B |
|---|---:|---:|
| Frame/register slot | 8 | 16 |
| General list/tuple element | 8 | 16 |
| Key+value alone | 16 | 32 |
| `hash + key + value` dense entry, align8 | 24 | 40 |
| 10M-value dense array | 80,000,000 B | 160,000,000 B |
| Fully live arbitrary value in GP registers | 1 register | payload+tag: 2 registers |
| Known-type payload after guard | 1 register | 1 register; tag can be constant/dead |
| Two independent arbitrary values | 2 registers | up to 4; AArch64 `ldp` loads two at once |
| Heap pointer decode | mask + provenance recovery | native pointer, no mask |
| Immediate integer range | signed47 | signed64 |

AArch64 `ldp`/`stp` count as **one instruction**, not two. They still transfer 16 bytes and consume/produce two registers; instruction count is not byte bandwidth. x86-64 may fold a payload load into `add`/`addsd`, which must also be counted honestly.

### 4.4 Checked integer-add fast paths on both architectures

**Uncompiled assembly sketches.** Operand addresses `a,b,d` and cached tag constants are already available; exclude bytecode decode, address calculation and dispatch. No safepoint occurs before publishing a complete result. Promotion reloads original operands from their rooted source slots; destination aliasing a source is permitted because stores occur only after all checks.

Recommended AArch64, **9 instructions**, including both guards and the result store:

```asm
ldp x0, x2, [a]            // payload, tag
ldp x1, x3, [b]
cmp x2, #2
b.ne numeric_slow
cmp x3, #2
b.ne numeric_slow
adds x0, x0, x1
b.vs bigint_add_originals
stp x0, xSmallIntTag, [d]  // resident xSmallIntTag=2
```

Recommended x86-64, **9 instructions**:

```asm
cmp qword ptr [a+8], 2
jne numeric_slow
cmp qword ptr [b+8], 2
jne numeric_slow
mov rax, [a]
add rax, [b]
jo bigint_add_originals
mov [d], rax
mov qword ptr [d+8], 2
```

Signed47 alternative AArch64, **15 instructions**, resident `xIntTag=TAGGED_MIN`:

```asm
ldr x0, [a]
ldr x1, [b]
asr x2, x0, #47
cmn x2, #15               // signed top17 of k=1 is -15
b.ne numeric_slow
asr x2, x1, #47
cmn x2, #15
b.ne numeric_slow
lsl x0, x0, #17           // signed47 scaled into signed64
lsl x1, x1, #17
adds x0, x0, x1
b.vs bigint_add_originals // scaled overflow == signed47 overflow
lsr x0, x0, #17
orr x0, x0, xIntTag
str x0, [d]
```

Signed47 alternative x86-64, **17 instructions**, resident `rIntTag`:

```asm
mov rax, [a]
mov rdx, [b]
mov rcx, rax
sar rcx, 47
cmp ecx, -15
jne numeric_slow
mov rcx, rdx
sar rcx, 47
cmp ecx, -15
jne numeric_slow
shl rax, 17
shl rdx, 17
add rax, rdx
jo bigint_add_originals
shr rax, 17
or rax, rIntTag
mov [d], rax
```

The scaled-add trick avoids a separate post-add signed47 range check. Do not unbox both values to ordinary i64, use `adds`, and assume its overflow flag catches signed47 overflow—it does not. The result must fit the **representation's** integer range, not merely the host register.

Full-i64 multiplication uses `mul`/`smulh` and a signed-high consistency check on AArch64, `imul; jo` on x86-64, or Rust `checked_mul`. Subtract and negate also check overflow; `-i64::MIN` promotes. Use stable `checked_add/sub/mul/neg`, not unchecked signed arithmetic and a later test. Installed `core/src/num/int_macros.rs:661-671,939-949` confirms the checked APIs; no nightly-only Rust feature is needed.

### 4.5 Float-add sequences and type-check cost

**Uncompiled sketches**, same exclusions; neither path allocates. Recommended AArch64, **11 instructions**:

```asm
ldp x0, x2, [a]
ldp x1, x3, [b]
cmp x2, #3
b.ne numeric_slow
cmp x3, #3
b.ne numeric_slow
fmov d0, x0
fmov d1, x1
fadd d0, d0, d1
fmov x0, d0
stp x0, xFloatTag, [d]     // resident xFloatTag=3
```

Signed47 NaN alternative AArch64, **10 instructions before any required NaN normalization**:

```asm
ldr x0, [a]
ldr x1, [b]
cmp x0, xIntTag            // first reserved word
b.hs numeric_slow
cmp x1, xIntTag
b.hs numeric_slow
fmov d0, x0
fmov d1, x1
fadd d0, d0, d1
str d0, [d]
```

Recommended x86-64, **8 instructions**:

```asm
cmp qword ptr [a+8], 3
jne numeric_slow
cmp qword ptr [b+8], 3
jne numeric_slow
movsd xmm0, [a]
addsd xmm0, [b]
movsd [d], xmm0
mov qword ptr [d+8], 3
```

NaN alternative x86-64, **10 instructions before NaN normalization**:

```asm
mov rax, [a]
mov rdx, [b]
cmp rax, rIntTag
jae numeric_slow
cmp rdx, rIntTag
jae numeric_slow
movq xmm0, rax
movq xmm1, rdx
addsd xmm0, xmm1
movsd [d], xmm0
```

| Operation, including two guards/store | 8B AArch64 | 16B AArch64 | 8B x64 | 16B x64 |
|---|---:|---:|---:|---:|
| signed-immediate add, overflow to bigint | 15 | 9 | 17 | 9 |
| double add, excluding NaN normalization | 10 | 11 | 10 | 8 |

These are straightforward baselines, not lower bounds or benchmarked handlers. Constant propagation, known-type opcodes and retaining decoded operands can remove guards/loads in either design. Hoisted tag masks or memory-tag tests may improve NaN-box sequences; they cost registers/code and must be compared in the complete dispatch loop. AArch64's 16-byte load being one instruction is already reflected above.

### 4.6 Bigint, exact comparisons and shared numeric helpers

Use immutable sign/magnitude bigints with little-endian `u32` limbs. The allocation is one GC object containing the GC-owned header, body metadata and trailing initialized limbs; no separately allocated `Vec` buffer. Body sketch: `#[repr(C)] BigIntBody { nlimbs: u32, negative: u8, reserved: [u8;3] }`, followed by `nlimbs` limbs. Header/body alignment and allocation-size overflow checking are slice 04 contracts. `nlimbs>0`, top limb nonzero, reserved bytes zero; any result fitting i64 canonicalizes to `SmallInt`.

On i64 add/sub/mul overflow, recompute exactly in i128 and allocate final result limbs directly (up to four u32 limbs). Do not allocate temporary operand bigints or copy two boxed operands merely to produce a small result. Larger bigint operations use borrowed limb slices rooted across allocation and write directly into a single result allocation. An unpublished object cannot be observed at a safepoint with uninitialized traced fields. Convert minimum signed values using unsigned magnitude operations, never `abs(i64::MIN)`.

For exact bigint-vs-float comparison, decode finite binary64 as signed `M * 2^E`, where `M` has at most 53 bits (subnormal exponent handled separately). Compare signs and effective bit lengths first. If those match, compare bigint limbs against `M` shifted by `E`; for negative `E`, compare `bigint << -E` to `M` virtually without allocating. Reverse magnitude ordering for two negatives. Handle NaN and infinity before this process. i64 comparison can use the same bounded limb/bit algorithm with two stack limbs, or a safe range-checked fast helper.

For mixed arithmetic, unlike comparisons, int-to-float rounding is intentional. Check range overflow before conversion of a huge bigint; do not conflate comparison exactness with arithmetic conversion rules. Integer true division needs a correctly rounded bigint-ratio helper so huge operands with a finite quotient do not fail merely because either operand alone overflows binary64.

Numeric hashes reduce unsigned magnitude modulo `2^61-1`, then apply sign and `-1 -> -2`. A binary64 `M*2^E` reduces by a modular power-of-two shift; because `2^61 == 1 mod P`, exponent reduction/rotation suffices and needs no bigint allocation. bool hashes as integer 0/1. Numeric equal-key lookup calls shared equality after hash match; it must never use raw tag/payload equality as a numeric equivalence test.

### 4.7 Parsing and printing implementation choice

Share an internal conversion service with parser/runtime but separate validated grammars: Python decimal literals, prefixed integer bases and underscores; runtime `int` bases/sign/whitespace/Unicode decimal digits; runtime float decimal/sign/special values and valid underscore placements. Preserve explicit lengths; embedded NUL is not a terminator. Parsing never converts an integer literal to float on overflow.

Accumulate integer magnitude with checked multiply-add; permit magnitude `2^63` only for a negative i64 result. On overflow, continue into limb accumulation without rescanning already consumed digits. Power-of-two bases pack bits; decimal bigints consume chunks such as `10^9`. Honor Python's configurable integer-string conversion digit limits rather than accepting attacker-controlled unbounded quadratic decimal work ([integer-string conversion limitation](https://docs.python.org/3.12/library/stdtypes.html#integer-string-conversion-length-limitation)).

After grammar/Unicode normalization, use stable Rust `str::parse::<f64>()` behind a private conversion interface. The installed implementation documents machine fast paths, Eisel–Lemire extended arithmetic and a correct slow decimal fallback, not libc `strtod` (`core/src/num/imp/dec2flt/mod.rs:1-50,205-254` in the installed sysroot). Its internal modules are **unstable implementation detail**; call only the stable public parser. Python-specific `fromhex` is a separate exact hex path, not the ordinary decimal float constructor.

For shortest decimal output, use a proven Ryū binary64 digit engine with a Python rendering layer, not Rust's default `Display` or Ryū's default presentation blindly. Ryū computes the roundtrip interval with even-bound acceptance and shortest digit removal ([implementation](https://github.com/dtolnay/ryu/blob/master/src/d2s.rs), [algorithm and correctness-proof reference](https://github.com/ulfjack/ryu)). Feed its decimal significand/exponent into a caller-owned stack buffer: Python exponent threshold `e < -4 || e >=16`, lowercase `e`, explicit exponent sign, at least two exponent digits, `.0` for non-exponential integral output, preserved minus-zero, `nan` without sign, and signed infinities.

Shortest roundtrip alone is not the complete compatibility assertion: equidistant shortest candidates must select the closest decimal, ties even, consistent with CPython's mode-0 oracle. Differential tests compare **exact output bytes**, not merely reparsing equality. If the selected digit engine fails that policy on a tie, correct the digit-selection layer; never silently fall back to 17 digits. Fixed-width/precision formatting uses a distinct correctly rounded implementation; shortest repr does not implement Python's format mini-language by itself.

### 4.8 Precise GC, aliasing and provenance: compare all three families

**16-byte baseline:** scan only tags with `HEAP_BIT`; read/write the union's pointer member. Non-pointer payload bits are never interpreted as addresses. Copy `Value` as `Value`, preserving pointer provenance; do not serialize all slots through `u64` and then reconstruct pointers. Moving GC updates the pointer field through the root visitor. Raw pointer payloads do not imply a safe Rust `&mut` may coexist with aliases. Use short-lived references or `UnsafeCell`-mediated object mutation and never retain a borrowed object/slot reference across collection, callback or stack growth.

**NaN-boxed `u64`:** `ptr.addr()` gives an address, not permission to dereference an integer converted back into a pointer. `with_addr` needs a retained pointer whose provenance covers the original allocation. A single genuine GC arena allocation can supply an arena base plus decoded offset; an arbitrary unrelated allocator pointer cannot supply provenance for every object. Multiple arenas need provenance lookup/handles, adding a lookup or constrained address partition. A bare `u64` cannot remember arbitrary pointer provenance by itself.

An alternative is explicit `expose_provenance` plus `with_exposed_provenance_mut`, with audited allocator exposure and a restricted platform contract. That is **Exposed Provenance**, not Strict Provenance, and does not become Miri-friendly merely because the address fits 47 bits. Or store a tagged actual pointer in a union and use `map_addr`; then pointer-valued slots must remain pointer-typed when copied, even though their physical bits look like a NaN word. This requires a carefully specified unsafe representation, not `Value(u64)` with a renamed getter.

**Low-bit pointer tagging:** with eight-byte object alignment, three low bits can encode kind classes. A signed61 integer uses a three-bit tag and range `[-2^60,2^60-1]`; bool/None use reserved immediate words. Full binary64 then generally needs heap boxing, a second word, or another escape representation. An eight-byte boxed-float slot is not an eight-byte *total float*: add the float object/header, allocation and pointer chase. This is unattractive for mixed float Python workloads despite excellent integer range.

Pointer-valued low-bit tags can preserve provenance by keeping an actual pointer and applying `map_addr(|a| a|tag)` / `map_addr(|a| a&!7)`. Never dereference while tagged; inspect tag before reading a union's pointer payload. A word stored only as `usize` does not retain this benefit. Precise GC scans pointer tags and rewrites tagged pointers after a move; scanning low-bit-tagged values conservatively as plain addresses is incorrect.

These APIs were verified in the installed sysroot: `core/src/ptr/mut_ptr.rs:142-226` marks `addr`, `with_addr`, `map_addr`, `expose_provenance` stable since Rust **1.84**; `core/src/ptr/mod.rs:275-395` explains Strict versus Exposed Provenance. No nightly-only feature is required for the recommended layout. Inline/global asm has separate optimizer and provenance boundaries: keep scalar arithmetic asm isolated; perform pointer-bearing `Value` copies in audited pointer-preserving Rust, and do not claim that Miri validates hand-written VM assembly.

**Identity/id:** expose `identity_eq` separately from numeric equality. For immediates, canonical `(tag,bits)` identifies the immutable builtin object; for heap objects, use stable GC identity, not a movable address. `id()` may return a namespaced arbitrary-precision integer encoding immediate identity; it need not equal a pointer. Moving-GC heap IDs live in the collector's stable identity mechanism. No per-value aux token is required, and subclass identity remains distinct.

## 5. Cross-subsystem contracts

* **04 GC/allocator:** `Value` size16/align8, pointer at0/tag at8; tag bit8 denotes a traced heap payload, all high tag bits zero. Heap-kind codes are immutable and shared centrally. The collector owns the actual `GcHeader`, object alignment, stable heap IDs and root publication. Values in unbound slots are valid nonpointer sentinels, never uninitialized bytes. A moved object changes only the pointer member, not kind or scalar payload interpretation.
* **04 barriers:** immediates, including all ordinary i64/float/bool/None, require no pointer barrier. Bigint/other heap stores use the collector's existing owner+child barrier API. Constructors cannot trigger GC between exposing a heap tag and initializing the pointer. No assumption that copying a tag performs a barrier.
* **05 dispatch:** asm knows 16-byte slot stride and offsets, but builds use centrally generated constants. Exact builtin guards are cheap; overflow/nonnumeric exits publish original operands and PC. Keep one safepoint discipline. No hotcount is required for value representation; a future JIT can specialize/eliminate tags without changing public values.
* **06 calls/frames:** stack slots are complete `Value`s; no collection between a partial payload/tag write. Reentrancy/stack relocation invalidates raw slot addresses. Root ranges and live VM-register values must be explicit before allocating promotion/conversion/protocol calls. Frame metadata is not itself a fake pointer-tagged `Value` unless the scanner is separately told about it.
* **03 dicts/attributes:** numeric hashing/equality/identity helpers are shared, including bool/float/bigint equal-key behavior and NaN identity shortcut. A heap tag caches builtin layout kind only; subclass/MRO/descriptor machinery still owns protocol dispatch. Under the 8B alternative dense hash+key+value entries would be24B instead of40B; controls/indices remain separate costs.
* **02 strings:** number formatting returns initialized bytes into a caller-owned buffer; allocate the final Unicode string once. Decimal parsing consumes validated ASCII views or normalized scratch, not interned numeric strings. String interning is neither required nor consulted for numeric equality or conversion.
* **07 frontend:** integer constants retain exact arbitrary precision; syntax validation precedes the shared converter. `-0` integer versus `-0.0` float, underscores, bases and imaginary syntax remain lexical/semantic distinctions, not guesses from the numeric result.
* **08 bytecode:** constants are typed Values; i64/bigint/float are not interchangeable numeric constants. The constant table is traced. Specialized integer opcodes may omit guards only with an explicit validated type guarantee/deoptimization contract, not because a constant's textual spelling looks integral.
* **All owners:** no container/compiler/protocol helper does ad-hoc bit casts, pointer integerization or copies through `Vec<u64>`. Required layout-agnostic interfaces are scalar constructors/accessors, exact-kind tests, value copies, roots/barriers, identity, numeric equality/hash, and conversion services. Only the central representation module, generated asm offsets and specialized handlers change in a later layout switch.

## 6. Risks & validation plan

### 6.1 Measurements actually run

Host identified by `sysctl -n machdep.cpu.brand_string`: **Apple M4 Max**. Rust reported `rustc 1.102.0-nightly (f5cedb83a 2026-11-07)`. These are local single-process microbenchmarks, not universal speedups. Scratch sources/binaries/assembly were removed after recording results.

**8B versus16B scan:** compile/run command:

```sh
rustc -C opt-level=3 -C target-cpu=native --emit=asm,link \
  /tmp/value-numbers-scratch/layout.rs -o /tmp/value-numbers-scratch/layout
/tmp/value-numbers-scratch/layout
```

Both vectors had10,000,000 elements, initialized to `i %1024`, one before the other. Narrow values used `TAGGED_MIN | payload`; wide used `Payload{int:i},tag:2`. A warm checked sum asserted equal checksums **5,114,877,120**. Nine timed rounds alternated narrow-first/wide-first; `black_box` covered input and output; timings used `Instant`. Checked loops tested tags, unboxed, and used `checked_add`; raw loops used wrapping payload accumulation and were eligible for vectorization. No allocation was included in timing.

| Kernel | 8B median ms (min–max) |16B median ms (min–max)|16B/8B median|
|---|---:|---:|---:|
| Checked tagged integer sum |3.469 (3.341–4.012)|3.385 (2.576–4.081)|0.976|
| Raw payload scan |0.900 (0.885–0.997)|1.774 (1.650–1.850)|1.971|

The assembly was inspected: narrow checked loop used `ldr; asr; cmn; b.ne; lsl; adds ... asr#17; b.vs`; wide used tag `ldr/cmp/b.ne`, payload `ldur`, `adds/b.vs`, and a separate pointer increment. Thus this measurement does **not** prove the wide checked scan is faster: noise overlaps, loop scheduling differs, and this sum has an unboxed i64 accumulator rather than boxing every intermediate. It does show why a 2× byte-count argument alone is not an instruction-bound arithmetic prediction. Raw narrow assembly used vector loads; raw timings are a vectorized traversal throughput demonstration, not a pure DRAM-bandwidth measurement. Resident working sets and cache state were not controlled.

Reproducible kernel definitions (compiled benchmark used these exact algorithms; timing harness as described above):

```rust
#[repr(C)] #[derive(Clone,Copy)]
union Payload { int:i64, float:f64, ptr:*mut u8 }
#[repr(C)] #[derive(Clone,Copy)]
struct Wide { payload:Payload, tag:u64 }
const SMALL:u64=0xfff8_8000_0000_0000;
#[inline(never)] fn sum_narrow(a:&[u64])->i64 {
    let mut sum=0i64;
    for &x in a {
        if x>>47 != SMALL>>47 { panic!("tag") }
        let i=((x<<17) as i64)>>17;
        sum=sum.checked_add(i).unwrap();
    } sum
}
#[inline(never)] fn sum_wide(a:&[Wide])->i64 {
    let mut sum=0i64;
    for x in a {
        if x.tag!=2 { panic!("tag") }
        sum=sum.checked_add(unsafe{x.payload.int}).unwrap();
    } sum
}
#[inline(never)] fn raw_narrow(a:&[u64])->u64 {
    a.iter().fold(0u64,|s,x|s.wrapping_add(*x))
}
#[inline(never)] fn raw_wide(a:&[Wide])->u64 {
    a.iter().fold(0u64,|s,x|s.wrapping_add(unsafe{x.payload.int} as u64))
}
```

**LuaJIT parsing/formatting:** from `src/`, ran `./luajit /tmp/value-numbers-scratch/numbers.lua`; script disabled JIT, performed five samples per case, explicitly collected between samples, used `os.clock`, and retained the final value/string. Each successful sample performed **1,000** calls to `tonumber(s)` or `tostring(x)` in a Lua loop. Repeated strings are interned; therefore formatting includes repeated-string intern lookup and is not a unique-string allocation benchmark.

| Input / operation | median ms per1,000 calls |
|---|---:|
| parse `123` |0.011|
| parse `1.5` |0.018|
| parse `1e6` |0.017|
| parse `-0` |0.012|
| parse `1.2345678901234567` |0.214|
| parse `1e-308` |23.346|
| parse `1e308` |35.455|
| format integer123 |0.011|
| format1.5 |0.022|
| format1/3 |0.046|
| format1e-308 |0.559|
| format1e308 |0.337|

A first trial at1,000,000 iterations/sample exceeded its120-second deadline and produced no retained complete output; it is **not** a completed timing result. The reduced trial above completed. `os.clock` granularity/loop overhead makes the small-input nanosecond interpretation weak; the extreme-exponent slow path difference is large and directly observed.

Harness algorithm, sufficient to reproduce each case:

```lua
jit.off()
local N=1000
local ts={}
for j=1,5 do
  collectgarbage('collect')
  local t=os.clock()
  local answer
  for i=1,N do answer=tonumber('1e308') end -- substitute each case
  ts[j]=(os.clock()-t)*1000
  assert(answer)
end
table.sort(ts); print(ts[3],ts[1],ts[5])
```

Additional commands actually run:

```sh
./luajit -e 'print(jit.arch,jit.version); print(tostring(1/3),string.format("%.17g",1/3))'
./luajit -bl -e 'local a,b=2147483647,1; return a+b,a%b,a^b,a+0.5'
```

Observed `arm64`, `LuaJIT 2.1.1794386141`; one-third printed `0.33333333333333` versus `0.33333333333333331` at17 digits. Bytecode included `KNUM 2147483647`, `KSHORT 1`, `ADDVV`, `MODVV`, `POW`, `ADDVN 0.5`; numeric constants and instructions are not evidence of Python bigint support. Separate script observations: reparsed `tostring(1/3)` compared false; `9007199254740992+1 ==9007199254740992` compared true; `tonumber('-0')` printed `-0`, reciprocal `-inf`.

### 6.2 Validation before freezing the representation

1. **Representation:** property-test constructors/copies/GC visitation for every tag and random scalar bit patterns; check size/alignment/offsets on both targets. Exercise null-like payloads, all NaN classes, signed zero, i64 extrema, malformed internal tags and scanner sentinels. Use Miri for Rust-only pointer-bearing paths, not assembly claims.
2. **Overflow:** benchmark sums/products staying inside i32, signed47 and i64, then crossing each boundary and oscillating back. Count allocations/bytes, branch misses and GC time. Add independent checks for `MIN/-1`, negation, left shifts, huge exponents and cancellation to a demoted small integer.
3. **Numeric semantics:** differential test CPython for int/float equality/order near every power of two, `2^53±k`, infinities/subnormals/NaNs; compare numeric hashes across bool/i64/bigint/integral floats. Exercise `dict`/`set` key replacement and NaN identity shortcuts, not just standalone operators.
4. **Floor arithmetic:** exhaust a manageable integer rectangle over positive/negative divisors; fuzz floats using adjacent representable values around exact multiples, tiny divisors, signed zeros and infinities. Compare `%`, `//`, `divmod`, exceptions and sign bits to the chosen Python3.12 compatibility oracle.
5. **Text:** compare exact `repr` bytes against CPython on random binary64 bits, powers of ten/two and their neighbors, shortest-decimal ties, subnormals, signed zeros and special values. Test locale independence, Unicode normalization, embedded NUL, huge exponents/digit strings, valid/invalid underscore placement and bigint parsing limits. Measure common input classes separately from adversarial extremes.
6. **Layout benchmark:** repeat scans at small/L1-ish, medium and multi-hundred-MB footprints, randomized pointer walks, dict probe chains, list construction/filtering, Python numeric loops and recursive call-heavy programs. Run complete interpreter dispatch on both AArch64 and x64, not isolated instruction-count arithmetic. Measure wall time, resident bytes, cache/TLB behavior and register spills; publish CPU/compiler/flags and interleaved distributions.
7. **Unsafe boundary:** moving-GC tests relocate BigInt/objects during promotion, callbacks and exception construction. Ensure no raw stack/limb reference survives a safepoint; copy through typed `Value`, not integer serialization. Under an exposed-provenance experiment document allocator exposure and platform/address restrictions explicitly.

**Explicit switch gate:** move to the specified 8-byte NaN format if representative end-to-end Python benchmarks show **at least10% geometric-mean runtime improvement**, or **at least20% peak/RSS saving with no more than3% geometric-mean runtime regression**, with no important individual workload regressing more than10%. These are proposed engineering decision thresholds, not measured outcomes. Also require demonstrated low47 allocator/provenance strategy, correct NaN ingress/packing policy, and measured acceptable signed47-bigint promotion frequency. A raw scan's1.97× gain alone does not meet that gate.

The representation module, root visitor, builtin predicates, numeric helpers, generic containers and compiler constants must remain accessor-driven from the beginning; only deliberately layout-specific dispatch assembly and generated offset constants may hard-code16-byte stride. This makes the switch a contained cutover rather than a second permanent representation convention.

# 08 — Bytecode format and opcode set

## 1. TL;DR

Ranked by expected payoff for this Python interpreter; wins below are predictions unless explicitly measured.

1. **Register bytecode with explicit destinations** → remove operand-stack traffic and many dispatches → modest compiler liveness/allocation work; registers are frame slots, not hardware registers.
2. **Constant-operand arithmetic and indexing** → `x + 1` needs no literal-materialization instruction or temporary slot → preserve operand order and Python's reflected/in-place protocols; more handlers.
3. **One-word named lookup with an explicit side-cache index** → compact hot instruction stream, direct cache addressing → name lives in immutable cache-site metadata, not in the instruction; guards/invalidation remain mandatory.
4. **Parse-time specialization plus guarded runtime quickening** → exploit both known literals and observed shapes/callees → two orthogonal specialization axes; opcode families must retain identical lengths and semantic origins.
5. **Fused comparison/truth-test/branch** → avoid a materialized comparison result on builtin fast paths and simplify control metadata → rich comparisons may return objects and invoke Python during truth conversion.
6. **32-bit common instructions, uncommon `WIDE`, fixed per-op payloads** → one fetch/decode for most operations without an eight-byte tax everywhere → variable logical lengths require a verifier and carefully specified PCs.
7. **Separate attribute/global/call site namespaces** → reduce attribute-site `WIDE` prefixes by about 11× in the measured stdlib corpus → separate cache bases; no per-PC cache lookup.
8. **Out-of-line exception and source-position tables** → no successful-path setup/teardown instructions merely for protected regions → frequent exceptional paths still need fast handler lookup and precise origin PCs.
9. **Preserve semantic bytecode and cheap entry/backedge hooks** → future JIT and tracing do not depend on runtime patch history → canonical code plus a mutable execution copy, and explicit deoptimization contracts.

**Decisions:** host-endian `u32` execution words, LuaJIT-style `OP|A|C|B` bit placement; one `WIDE` prefix, never chains; named lookup sites contain the interned-name constant index; sparse per-kind side caches; opcode-only quickening; no numerical-`for` opcode inferred from Python syntax.

## 2. How LuaJIT does it

All `file:line` references in this section are relative to `LuaJIT-2.1/src/` in the supplied checkout, not to another LuaJIT release.

### 2.1 Instruction bits and cheap extraction

`BCIns`, `BCPos`, and `BCReg` are `uint32_t`; `BCLine` is `int32_t` (`lj_obj.h:151-154`). The actual register fields are narrower than their C working types.

```text
bits    31..........24 23..........16 15...........8 7............0
ABC           B              C              A             OP
AD                   D                      A             OP
AJ             D = displacement + 0x8000     A             OP
```

Instructions are always four bytes and stored in host byte order (`lj_bc.h:12-22`). A/B/C are eight bits; D is sixteen; `bc_j = (instruction >> 16) - 0x8000` (`lj_bc.h:24-39`). Composition is shifts/ORs, not a C bitfield layout (`lj_bc.h:52-57`). The displacement is measured in instruction words from the already advanced PC; the VM applies the bias and multiplies by four (`vm_arm64.dasc:4023-4028`).

**Why B is high:** `bc_b(i)` is just `i >> 24`; D is just `i >> 16`, while C needs a mask (`lj_bc.h:33-39`). On x64, dispatch has already shifted the loaded word by sixteen, so ABC handlers split the resulting low/high bytes with two `movzx` operations. AD handlers need no further operand decode (`vm_x64.dasc:202-219`). This layout makes the common AD decode and the two interpretations of the upper half share work; it does not magically eliminate every mask in ABC handlers.

The x64 front end is literally:

```asm
; vm_x64.dasc:211-219, DynASM register aliases retained
mov RCd, [PC]
movzx RAd, RCH
movzx OP, RCL
add PC, 4
shr RCd, 16
jmp aword [DISPATCH+OP*8]
; ins_ABC, vm_x64.dasc:206
movzx RBd, RCH
movzx RCd, RCL
```

The ARM64 equivalent extracts A and D while the handler address load is in flight:

```asm
; vm_arm64.dasc:223-237
ldr INSw, [PC], #4
add TMP1, GL, INS, uxtb #3
 ubfx RA, INS, #8, #8
ldr TMP0, [TMP1, #GG_G2DISP]
 ubfx RC, INS, #16, #16
br_auth TMP0
```

ARM64 also defines RB/RC extraction with `ubfx` and a byte-index-to-byte-offset `ubfiz` helper (`vm_arm64.dasc:223-227`). This is **operand predecode**, not an explicit hardware `prfm` claim. The footer fetches/decodes the *next* instruction before entering its handler; the current handler consumes predecoded A/D and extracts B/C only when required (`vm_x64.dasc:202-225`, `vm_arm64.dasc:223-244`). Short dependency chains and overlapping decode with dispatch-table loads matter more here than the spelling of the C accessor.

Both ports normally replicate the dispatch footer at handlers; their comments explicitly acknowledge lower branch unpredictability versus higher instruction-cache use (`vm_x64.dasc:221-238`, `vm_arm64.dasc:240-255`). Dispatch implementation itself belongs to slice 05.

### 2.2 Metadata is generated from the opcode declaration

`BCDEF` is the single opcode list: `(name, A-mode, B-mode, C-or-D-mode, metamethod)` (`lj_bc.h:59-71`). `BCMode` is not a runtime type-checking system; it describes how tooling/compiler/recorder should interpret fields (`lj_bc.h:247-264`).

| Mode | Meaning |
|---|---|
| `none` | absent operand; a missing B means the upper half is D |
| `dst`, `var` | register destination, register source |
| `base`, `rbase` | start of a register window/range; specialized use depends on opcode |
| `uv` | upvalue index |
| `lit`, `lits` | unsigned literal, signed literal |
| `pri` | encoded primitive nil/false/true type |
| `num`, `str` | numeric constant, string GC constant |
| `tab`, `func`, `cdata` | table template, child prototype, cdata constant |
| `jump` | biased branch displacement |

A occupies three metadata bits, B four, C/D four, and the metamethod occupies the remaining upper bits of a `uint16_t`. `bcmode_hasd` tests whether B-mode is absent (`lj_bc.h:255-264`). `lj_bc.c:9-13` includes the generated `lj_bcdef.h`; `host/buildvm_lib.c:445-452` emits the `lj_bc_mode[] = { BCDEF(BCMODE), ... }` definition. Handler offsets and operand modes are distinct tables (`lj_bc.h:276-277`).

**Full opcode inventory in this checkout: 104 entries**, counted with `awk '/^  _\(/ {n++} END {print n}' lj_bc.h` (output `104`). Below, `-` means absent B and therefore AD; names in the same row have the listed common modes unless noted.

| Opcodes | A | B | C/D | Source |
|---|---|---|---|---|
| `ISLT ISGE ISLE ISGT ISEQV ISNEV` | var | - | var | `lj_bc.h:73-79` |
| `ISEQS ISNES` | var | - | str | `lj_bc.h:80-81` |
| `ISEQN ISNEN` | var | - | num | `lj_bc.h:82-83` |
| `ISEQP ISNEP` | var | - | pri | `lj_bc.h:84-85` |
| `ISTC ISFC` | dst | - | var | `lj_bc.h:88-89` |
| `IST ISF` | none | - | var | `lj_bc.h:90-91` |
| `ISTYPE ISNUM` | var | - | lit | `lj_bc.h:92-93` |
| `MOV NOT UNM LEN` | dst | - | var | `lj_bc.h:96-99` |
| `ADDVN SUBVN MULVN DIVVN MODVN` | dst | var | num | `lj_bc.h:102-106` |
| `ADDNV SUBNV MULNV DIVNV MODNV` | dst | var | num | `lj_bc.h:108-112` |
| `ADDVV SUBVV MULVV DIVVV MODVV POW` | dst | var | var | `lj_bc.h:114-120` |
| `CAT` | dst | rbase | rbase | `lj_bc.h:121` |
| `KSTR KCDATA KSHORT KNUM KPRI` | dst | - | str/cdata/lits/num/pri respectively | `lj_bc.h:124-128` |
| `KNIL` | base | - | base | `lj_bc.h:129` |
| `UGET` | dst | - | uv | `lj_bc.h:132` |
| `USETV USETS USETN USETP` | uv | - | var/str/num/pri respectively | `lj_bc.h:133-136` |
| `UCLO` | rbase | - | jump | `lj_bc.h:137` |
| `FNEW` | dst | - | func | `lj_bc.h:138` |
| `TNEW TDUP` | dst | - | lit/tab respectively | `lj_bc.h:141-142` |
| `GGET GSET` | dst/var respectively | - | str | `lj_bc.h:143-144` |
| `TGETV TGETR` | dst | var | var | `lj_bc.h:145,148` |
| `TGETS TGETB` | dst | var | str/lit respectively | `lj_bc.h:146-147` |
| `TSETV TSETR` | var | var | var | `lj_bc.h:149,153` |
| `TSETS TSETB` | var | var | str/lit respectively | `lj_bc.h:150-151` |
| `TSETM` | base | - | num | `lj_bc.h:152` |
| `CALLM CALL ITERC ITERN VARG` | base | lit | lit | `lj_bc.h:156-157,160-162` |
| `CALLMT CALLT` | base | - | lit | `lj_bc.h:158-159` |
| `ISNEXT` | base | - | jump | `lj_bc.h:163` |
| `RETM RET RET0 RET1` | base/rbase/rbase/rbase | - | lit | `lj_bc.h:166-169` |
| `FORI JFORI FORL IFORL ITERL IITERL` | base | - | jump | `lj_bc.h:172-180` |
| `JFORL JITERL` | base | - | lit | `lj_bc.h:177,181` |
| `LOOP ILOOP JMP` | rbase | - | jump | `lj_bc.h:183-187` |
| `JLOOP` | rbase | - | lit | `lj_bc.h:185` |
| `BNOT` | dst | - | var | `lj_bc.h:190` |
| `BAND BOR BXOR BSHL BSHR BSAR` | dst | var | var | `lj_bc.h:191-196` |
| `FUNCF IFUNCF FUNCV IFUNCV FUNCC FUNCCW` | rbase | - | none | `lj_bc.h:199-206` |
| `JFUNCF JFUNCV` | rbase | - | lit | `lj_bc.h:201,204` |

Suffixes describe **operand location/type**, not an inferred type for every variable: V = slot, S = string constant, N = number constant, P = primitive, B = unsigned-byte literal, M = multiple arguments/results (`lj_bc.h:63-69`). In `SUBNV`, B is still the variable slot and C the constant index; the handler reverses which is the semantic left operand (`vm_arm64.dasc:2780-2797`).

Numeric fast paths still guard register tags, and in dual-number mode may guard both values. x64 selects register versus KBASE addressing at handler-generation time (`vm_x64.dasc:3381-3437`); ARM64's generated `ins_arithload` selects those sources without a runtime operand-kind branch (`vm_arm64.dasc:2765-2797`). Static specialization saves operand-materialization work, not Python/Lua dynamic semantics by fiat.

### 2.3 Opcode ordering is executable design

Comparison pairs are adjacent and aligned so `op ^ 1` inverts the branch condition; static assertions enforce it (`lj_bc.h:216-223`). The parser actually patches the preceding comparison with XOR one (`lj_parse.c:737-742`). Arithmetic groups have identical add/sub/mul/div/mod order and constant offsets between VN/NV/VV (`lj_bc.h:101-120`); the parser selects a group by subtracting enum offsets (`lj_parse.c:853-873`). The metamethod enum has matching arithmetic order (`lj_obj.h:557-563`). This removes mapping tables and lets generated handlers share source templates; it also makes careless enum insertion a correctness bug.

`bc_isret` recognizes exactly `RETM`, `RET`, `RET0`, `RET1`; tail-call recognition is separately `CALLMT`/`CALLT` plus those returns (`lj_bc.h:266-274`). Do not copy an assumption that every transfer out of a Python frame is a return, or that tail calls are ordinary Python returns.

The triplets `FORL/IFORL/JFORL`, `ITERL/IITERL/JITERL`, `LOOP/ILOOP/JLOOP`, and `FUNCF/IFUNCF/JFUNCF` have enforced `+1/+2` relationships (`lj_bc.h:228-237`). Ordinary forms perform hotness work, I forms interpret without it, J forms enter compiled traces; D changes from branch/extent to a trace number where declared (`lj_bc.h:175-185,199-204`). ARM64's FORL emits `hotloop` then falls through to IFORL logic (`vm_arm64.dasc:3860-3884`); FUNCF similarly emits `hotcall` before IFUNCF entry (`vm_arm64.dasc:4032-4061`). `LOOP` is explicitly **not a branch**: its operands describe recorder scope/extent and it detects a hot loop (`vm_arm64.dasc:3986-3999`). `JLOOP` indexes the trace table and branches to machine code (`vm_arm64.dasc:4001-4020`). These are JIT hooks, not prerequisites for an interpreter-only register VM.

### 2.4 Comparisons already consume the following JMP

LuaJIT's source bytecode uses `ISxx` followed by `JMP` (`lj_parse.c:885-929`). That is not necessarily two interpreter dispatches. For x64 integer relational comparisons, the handler advances PC across JMP, uses its D displacement if selected, then executes `ins_next` (`vm_x64.dasc:2976-3000`). The equality handler likewise reads the following JMP's displacement (`vm_x64.dasc:3037-3056`). ARM64 preloads the JMP displacement, advances PC, selects the target, and then dispatches (`vm_arm64.dasc:2471-2495`).

Thus the pair is a **bytecode-level two-word pattern, VM-level macrofusion**. Our explicit two-word comparison-branch cannot claim a dispatch saving over this LuaJIT implementation. It buys a single verified semantic instruction and simpler exception/JIT/source metadata. Compared with a naive separate comparison-result and conditional-branch interpreter it can save a result slot write/read and a dispatch; that is a proposed-design comparison, not a measured LuaJIT speedup.

### 2.5 Prototype packing and constants

The relevant real layout is (`lj_obj.h:372-396`):

```c
typedef struct GCproto {
  GCHeader;
  uint8_t numparams, framesize;
  MSize sizebc;
#if LJ_GC64
  uint32_t unused_gc64;
#endif
  GCRef gclist;
  MRef k, uv;
  MSize sizekgc, sizekn, sizept;
  uint8_t sizeuv, flags;
  uint16_t trace;
  GCRef chunkname;
  BCLine firstline, numline;
  MRef lineinfo, uvinfo, varinfo;
} GCproto;
```

`proto_bc(pt)` is literally `(char *)pt + sizeof(GCproto)` (`lj_obj.h:416-423`). Finishing compilation calculates one allocation containing header, bytecode, GC constants, alignment, numeric constants, upvalue descriptors, line map, and names/ranges (`lj_parse.c:1726-1754`). The constant pointer points into the middle: `GCRef` entries occupy negative indexes; numeric `TValue` entries occupy nonnegative indexes (`lj_obj.h:367-369,381,416-420`; `lj_parse.c:1511-1519,1541-1551`). String operand `k` becomes GC index `~k`, i.e. `-k-1`; the disassembler makes that transformation explicitly (`jit/bc.lua:77-88`).

This packs code and immutable per-function data together, reduces allocations, and lets one dedicated KBASE address both constant categories. It does not guarantee that all constants fit a cache line or that GC and numeric entries have the same width in every build. ARM64 reserves x20 for KBASE (`vm_arm64.dasc:32`) and its function entry loads KBASE from the prototype (`vm_arm64.dasc:4045-4051`).

`uv` contains semantic `uint16_t` capture descriptors: local-slot flag `0x8000`, immutable flag `0x4000`, otherwise parent-upvalue index (`lj_obj.h:382,413-414,424`; `lj_parse.c:1495-1501`). **`uvinfo` is different:** debugging upvalue names, stored as NUL-terminated strings before variable-name/range data (`lj_obj.h:394`; `lj_parse.c:1613-1626`). A design must not confuse debug names with closure capture operands.

Lineinfo is one unsigned offset-from-firstline per non-header instruction: one byte if the function's line span is <256, two if <65536, else four (`lj_parse.c:1567-1606`). It is not a signed adjacent-instruction delta stream. Readers select the same width from `numline` (`lj_debug.c:122-132`). The representation gives O(1) lookup, at the cost of widening the entire map when one function spans many lines.

### 2.6 Which specializations the parser really emits

* Literal materialization: signed-16-bit integers use `KSHORT`; other numbers use `KNUM`; strings `KSTR`; nil/booleans primitive forms; a preceding relocatable result can have its destination patched instead of emitting a move (`lj_parse.c:537-574`).
* Binary add/sub/mul/div/mod: a right numeric constant with index <=255 selects VN. A left numeric constant with index <=255 selects NV when the right operand is not constant. Otherwise operands are materialized in registers and VV is used (`lj_parse.c:845-882`). POW and bitwise operations use register operands in this code path (`lj_parse.c:849-858`).
* Equality: primitive/string/numeric constants choose P/S/N forms; otherwise V. Relational comparisons use variable operands and may swap the source operands while selecting the corresponding internal comparison (`lj_parse.c:885-925`). This is Lua-specific reasoning, not permission to reorder arbitrary Python rich-comparison calls.
* Table keys: literal integers in 0..255 become B operands; string constants with pool index <=255 become S operands; everything else is put in a slot (`lj_parse.c:1793-1823`). Loads and stores select TGETB/TGETS/TGETV and TSETB/TSETS/TSETV (`lj_parse.c:475-485,674-689`).
* Upvalue writes select P/S/N/V from the literal expression kind (`lj_parse.c:656-668`). Method lookup uses TGETS only when its string index fits; otherwise it materializes the key and uses TGETV (`lj_parse.c:697-712`).

The limit is often **constant-pool index**, not numeric literal magnitude. A function with many constants can lose a specialized form even when its literal is `1`. This motivates retaining an escape encoding rather than letting incidental pool order permanently worsen a large Python function.

### 2.7 Dump format is not an in-memory object image

`lj_bcdump.h:14-32` defines `ESC 'L' 'J' version flags`, length-delimited prototypes, 32-bit instruction words, 16-bit capture descriptors, tagged GC constants, compact numeric constants, and optional debug bytes. Counts use ULEB128. Compatibility flags include endianness, stripped debug data, FFI, frame layout, and bitops; version is 2, and private modifications must use version >=0x80 (`lj_bcdump.h:35-58`).

The writer omits the function-header instruction and writes child prototypes before parents (`lj_bcwrite.c:292-298,327-339`). It **unpatches** I/J loop instructions in the output, recovering trace start instructions where necessary, rather than serializing live trace references (`lj_bcwrite.c:301-314`). This is the right precedent: persist semantic bytecode and semantic metadata, never process-local cache guards or JIT pointers.

### 2.8 Real bytecode listings from this checkout

Command, executed inside `LuaJIT-2.1/src/`:

```sh
./luajit -bl -e 'local function f(x,t) local y=x+1; local z=2-x; if y==3 then t.answer=y end; return t[1],t.answer,z end; local s=0; for i=1,3 do s=s+i end; return f(s,{})'
```

Observed output (prototype address headings omitted; instruction text unchanged):

```text
0001    ADDVN    2   0   0  ; 1
0002    SUBNV    3   0   1  ; 2
0003    ISNEN    2   2      ; 3
0004    JMP      4 => 0006
0005    TSETS    2   1   0  ; "answer"
0006 => TGETB    4   1   1
0007    TGETS    5   1   0  ; "answer"
0008    MOV      6   3
0009    RET      4   4

0001    FNEW     0   0      ; 0x0100ee8a40:1
0002    KSHORT   1   0
0003    KSHORT   2   1
0004    KSHORT   3   3
0005    KSHORT   4   1
0006    FORI     2 => 0009
0007 => ADDVV    1   1   5
0008    FORL     2 => 0007
0009 => MOV      2   0
0010    MOV      4   1
0011    TNEW     5   0
0012    UCLO     0 => 0013
0013 => CALLT    2   3
```

`x+1` is one four-byte ADDVN, not KSHORT plus ADDVV; the first constant's pool index is zero, not its value. The comparison/JMP pair and byte-key versus named-key accesses are visible. These are instruction-count observations, not timing measurements.

Second command:

```sh
./luajit -bl -e 'local u=0; local function f(x,...) u=42; u="ok"; u=true; if x==nil then return print(u,...) end; if x=="ok" then return true end; return false end; return f'
```

Observed nested-function output:

```text
0001    USETN    0   0      ; u ; 42
0002    USETS    0   0      ; u ; "ok"
0003    USETP    0   2      ; u
0004    ISNEP    0   0
0005    JMP      1 => 0010
0006    GGET     1   1      ; "print"
0007    UGET     3   0      ; u
0008    VARG     4   0   1
0009    CALLMT   1   1
0010 => ISNES    0   0      ; "ok"
0011    JMP      1 => 0014
0012    KPRI     1   2
0013    RET1     1   2
0014 => KPRI     1   1
0015    RET1     1   2
```

## 3. Python semantic gaps

### 3.1 Register versus stack: useful evidence, not an inherited speedup

CPython documents two-byte instructions since 3.6; its 3.12 disassembler describes operand-stack operations, hidden CACHE words, adaptive disassembly, and jump offsets after cache entries: [Python 3.12 `dis`](https://docs.python.org/3.12/library/dis.html). Stack bytecode is a compact compiler target, but `return x + 1` commonly needs explicit loads before the operation and a return; our slot-based representation can address the local and constant directly. Exact savings depend on the chosen compiler and tracing semantics, not just the word “register.”

The primary study [Shi, Casey, Ertl, Gregg, *Virtual Machine Showdown: Stack Versus Registers*, TACO 2008](https://www.complang.tuwien.ac.at/andi/tuonly/SkriptVMShowdown.pdf), §1.2, reports >46% fewer executed VM instructions with ~26% larger register bytecode, and approximately one extra bytecode-related CPU load per eliminated instruction. §4.7 reports AMD64 mean speedups of 1.48× for switch dispatch and 1.15× for inline threading; Core2's corresponding means are 1.65× and 1.15×. These are historical JVM experiments, not Python, Rust, or Apple Silicon measurements; their register translation includes optimizations and their hardware/dispatch design strongly changes the outcome.

Python arithmetic, descriptors, and calls may dominate dispatch. With 16-byte Values, eliminating one temporary slot write/read removes up to 32 bytes of slot traffic rather than 16 bytes with eight-byte Values; actual hardware traffic depends on cache residency and compiler register retention. Conversely, retaining more live register slots grows frame/cache footprint by 2×. These are byte counts, not measured speedups.

### 3.2 Static specialization is not adaptive specialization

[PEP 659](https://peps.python.org/pep-0659/) describes replacing operations with adaptive forms, specializing after counters warm, guarding specialized handlers, decrementing confidence on misses, and reverting to adaptive forms. It places ancillary 16-bit cache entries directly after the instruction. It preserves the 16-bit user-visible instruction format for tracing compatibility. The PEP's reported 10–60% speedups are implementation-development estimates, not a portable promise or a measurement made here.

LuaJIT's `ADDVN` is chosen from source literal shape (`lj_parse.c:845-882`); it does not establish that `x` is a number. PEP-659-style specialization can subsequently establish guarded runtime facts such as exact integer operands or an attribute layout. We should combine the ideas, not replace one with the other. PEP 659 explicitly records that its earlier separate-array design was rejected because inline caches were faster and simpler there; our choice of side caches therefore needs measurement, not an assertion that CPython chose wrongly.

### 3.3 Semantics that prohibit copying particular tricks

* **Numeric constants:** arbitrary-size Python integers are not raw machine doubles. Checked small-int arithmetic must promote to bigint; Python bool remains distinct; true/floor division, modulo, shift counts, negative powers, and zero division have their own rules. Preserve the constant's exact Python type. See [numeric emulation](https://docs.python.org/3.12/reference/datamodel.html#emulating-numeric-types).
* **Reflected/in-place operations:** `1 + x` cannot generally become `x + 1`; subtype priority and `NotImplemented` matter. `x += y` first tries the in-place protocol and may mutate. Constant variants select storage, never commute semantics. See the same [data-model section](https://docs.python.org/3.12/reference/datamodel.html#emulating-numeric-types).
* **Comparisons:** `__ne__` is not generally logical-not `__eq__`; `__ge__` is not logical-not `__lt__`; comparisons may return non-bool objects. NaNs also invalidate simple mathematical complement assumptions. A branch-sense bit may negate the *truth of the same comparison result*, not change the comparison method. See [rich comparisons](https://docs.python.org/3.12/reference/datamodel.html#object.__lt__) and [truth testing](https://docs.python.org/3.12/reference/datamodel.html#object.__bool__). LuaJIT's own floating comparison handlers explicitly handle unordered cases (`vm_x64.dasc:3030-3034`, `vm_arm64.dasc:2450-2466`).
* **Truth tests:** Python can call `__bool__` or `__len__`; short-circuit expressions return an operand, not necessarily bool. Fusing is safe only if the result is used solely for that branch and all truth-conversion side effects remain ordered.
* **Attribute versus item:** `obj.x` requires descriptors, MRO, custom attribute hooks, and invalidation; it is not just `table["x"]`. A literal-name opcode is still useful, but its cache must guard Python lookup semantics. Special-method lookup has different rules from normal attribute lookup: [special-method lookup](https://docs.python.org/3.12/reference/datamodel.html#special-method-lookup).
* **Global versus local:** loads can raise `NameError`/`UnboundLocalError`; globals fall back to builtins, class bodies use a possibly custom namespace mapping, and `exec` cannot be treated as a fixed-slot global dictionary access. Keep checked user-local loads distinct from compiler-proven temporary moves. See [execution model](https://docs.python.org/3.12/reference/executionmodel.html).
* **Iteration:** Python `for` invokes iterable/iterator protocols; source spelling `range(...)` can name a replacement. Do not compile arbitrary `for` into Lua numeric FORI/FORL. Exact range-iterator quickening is possible only after the real iterable/iterator has been produced and guarded.
* **Calls:** Python returns one object; tuples are objects, not Lua multiple results. Keywords, positional-only arguments, `*`/`**`, descriptors, generators, tracing, and exception origins rule out adopting Lua's multiple-result and general tail-call opcodes unchanged.
* **Exceptions:** StopIteration from iterator advancement has a local meaning, but the same exception from a loop body does not. AttributeError swallowed by `getattr`/`hasattr` and KeyError caught in Python remain observable semantic operations. A stop path must not accidentally catch an exception from a later operation.
* **Debugging:** line-only maps do not provide Python 3.11+ fine-grained expression locations. [PEP 657](https://peps.python.org/pep-0657/) specifies start/end columns and end lines; [PEP 626](https://peps.python.org/pep-0626/) specifies accurate tracing. Explicit fused instructions need a deliberate trace-visible expansion policy.

Python leaves extra room because there is no C-API compatibility requirement: bytecode need not imitate CPython, objects can move under a precise tracing GC, private NoSelf/unbound sentinels need not be Python objects, and normal calls can stay entirely in our VM's frame protocol. None of that permits skipping language-visible dynamic lookup.

## 4. Proposed design for our Rust interpreter

All Rust and asm below are **uncompiled design sketches**. They use ordinary Rust representation/raw-pointer features; no claim depends on an unverified nightly feature. Value width is a contract parameter, not hard-coded to eight bytes.

### 4.1 Word encodings, lengths, PC rules, and WIDE

```rust
#[repr(transparent)]
struct Ins(u32);
// ABC = op | (a << 8) | (c << 16) | (b << 24)
// AD  = op | (a << 8) | (d << 16)
// AJ  = AD, but D is two's-complement signed displacement, not LuaJIT bias.
#[repr(C)]
struct SiteDesc { aux_index: u32 } // immutable; name or keyword-tuple index
#[repr(C, align(8))]
struct InlineCache {
    aux_index: u32, // immutable after initialization; survives every reset
    family: u16,
    state: u8,
    budget: u8,
    guard0: u64,
    guard1: u64,
    data: u64,
} // 32 bytes, no Value-sized field
```

`ABC` fields are eight bits; `AD` has A8/D16. Unused bits must be zero. `X` denotes a raw `u32` payload word; it is data belonging to the preceding instruction, not an opcode. Instructions have statically specified payload counts, never a payload-count field. Serialized words are little-endian; a loader converts once to aligned host-endian execution words.

`WIDE` is opcode `00`, encoded like ABC with high operand bytes. For a following ABC instruction: `A=Alo|(Ahi<<8)`, likewise B/C. For AD/AJ: `A=Alo|(Ahi<<8)`, `D=Dlo|(prefix_upper16<<16)`. AJ sign-extends the combined 32 bits; without WIDE it sign-extends sixteen. WIDE never changes raw X payloads. Only one prefix is allowed. WIDE extends flag fields mechanically too, but the verifier rejects unsupported nonzero flag bits.

**Dispatch choice:** a separate, uncommon WIDE handler fetches the following core word, constructs extended operands in the usual working registers, and **re-dispatches through the same opcode table**. Do not double the entire opcode space. Ordinary dispatch must finish all normal A/B/C/D extraction before entering a handler; WIDE must supply exactly that same decoded-register convention, so the target handler does not truncate fields again. See slice 05 for the hardware-register assignment. This costs an extra fetch and an extra indirect dispatch only on prefixed instructions.

**PC convention:** `origin_pc` is the word offset of the logical instruction's start, including WIDE if present. On handler entry, `pc` points immediately after the core word. Each handler statically knows its X count: a one-word handler fetches none; CALL loads one X and adds four bytes; BR_CMP loads one X and adds four. **There is no runtime length-decode table on the hot path.** Metadata tables serve verifier/disassembler/JIT, not sequential dispatch. A prefix handler retains the original origin while advancing past its two core words.

`next_pc` means after prefix/core/all payloads. Every relative branch is measured in words from that full next_pc. AJ uses signed16/signed32; explicit branch X is signed32 regardless of WIDE. Save origin before any operation that can throw, suspend, invoke Python, or collect. Continuations retain both origin and next_pc, rather than trying to reconstruct a variable-width instruction backward.

The verifier rejects payload/prefix-interior targets, missing payloads, WIDE chains, invalid operands/windows, invalid constant/name/site kinds, and incompatible site reuse. Instruction boundaries are established once at load/finalization. Frame register operands have a 16-bit encoded maximum after WIDE; direct windows are checked for overflow. Extremely large dynamic argument lists use CALL_EX rather than requiring a literal argument count to fit a field. Resource limits must be explicit errors, never truncated operands.

### 4.2 Cache placement and namespace decision

**Pick side caches, with an index operand, and put named-op semantic name indexes in the cache's immutable header.** `LOAD_ATTR A,B,C` carries attribute-site C; `attr_cache[C].aux_index` identifies the interned string in `Code.names`. The immutable `SiteDesc` is the canonical source of that index; the execution cache copies it once. No PC-to-cache mapping load is required. `LOAD_GLOBAL A,D` analogously uses `global_cache[D]`.

Evaluated alternatives:

| Choice | Named hot instruction | Address/name dependencies | Decision |
|---|---|---|---|
| PC-indexed cache pointer/map | potentially one word | extra dependent map lookup, or a dense cache slot per instruction | reject initially |
| In-stream mutable cache words | core plus family-sized data | excellent proximity; code scan and branch positions include cache data | benchmark challenger, not selected |
| One X packing `name16 | cache16<<16` | two words, no WIDE for 16-bit sites | one extra stream fetch/PC bump; limited name index, needs a long escape | reject initially |
| Name32 X plus C/D site | two words | preserves full name space, but still fetches name every execution | reject initially |
| Site-only core; immutable name in side-cache header | **one word**, plus WIDE only on large operands/sites | direct cache address; name loaded from that already-addressed entry on generic/miss paths | **selected** |

The tradeoff is real: a miss now reads name metadata from the side cache instead of adjacent code; cache locality may outweigh the saved instruction fetch on some machines. Specialized slot loads normally need the guard/payload, not the name; only fallback resolves the name. Do not claim that this beats PEP 659 without the validation below.

Use separate contiguous **attribute**, **global**, **call**, **item**, and **iterator** namespaces. Opcode determines the base; there is no encoded kind and no namespace-selection search. The attribute namespace is shared by loads/stores/deletes/method lookup, not one namespace per opcode. Calls carry their call-site ID in X. Iterator sites use C where possible. Keep bases in the code runtime; slice 05 decides which deserve resident hardware registers.

Each site costs four immutable descriptor bytes plus a 32-byte mutable slot once the code runtime is instantiated. Names remain GC roots in `Code.names`, not weak cache payloads. `aux_index` means a name index for named sites, a constant index for CALL_KW's keyword-name tuple, or `u32::MAX` when absent. Cache reset clears guards/state/data but never this semantic header. Cold executable code pays this runtime allocation when first entered; cold serialized code contains only descriptors, not initialized guards.

Guards/data contain versioned IDs, offsets, or explicitly managed weak handles; never an unregistered raw GC pointer. The tables/GC owners determine exact interpretations, invalidation, weak processing, and any larger polymorphic records. Start monomorphic, then stop specializing megamorphic sites rather than growing an unbounded cache. All five namespaces have independently declared counts, making malformed cross-kind indexes rejectable.

### 4.3 Concrete stdlib evidence for 8-bit fields

Requested experiment, run once with `/opt/homebrew/bin/python3` (CPython 3.15.2). The temporary script was `/tmp/bytecode-design-scratch/census.py`, invoked as:

```sh
python3 /tmp/bytecode-design-scratch/census.py
```

Method: recursively compile every local stdlib `.py`, including test sources, excluding `site-packages` and `__pycache__`; `compile(bytes, path, 'exec', dont_inherit=True, optimize=0)`; recursively visit nested `CodeType` constants. No module executes. `dis.get_instructions(adaptive=False, show_caches=False)` excludes CACHE and EXTENDED_ARG from counts. Attribute/method operations are LOAD_ATTR/LOAD_METHOD/LOAD_SUPER_ATTR/STORE_ATTR/DELETE_ATTR; globals are LOAD_GLOBAL/STORE_GLOBAL/DELETE_GLOBAL; calls are every CALL-prefixed operation. Quantiles use sorted index `floor((N-1)*q)`.

For a unified namespace, allocate site ordinals in bytecode order across these three kinds and count attributes with ordinal >=256; for per-kind namespaces, count attribute ordinals >=256. Globals have D16, calls X32, so their counts do not directly force an eight-bit site prefix. Register proxy is exactly `co_nlocals+co_stacksize`, **not** our compiler's measured register allocation.

“Loop weighted” is a transparent dynamic-ish heuristic, not execution profiling: find every backward jump interval, weight an instruction by `10^min(containing_intervals,2)`. This models neither real trip counts nor call frequencies. Report static share as well; a real dynamic share cannot be inferred from disassembly.

Script summary output (paths shortened only in the explanatory text, not numerical values):

```text
python: 3.15.2 (main, Oct 25 2026, 16:57:51) [Clang 21.0.0 (clang-2100.3.34.2)]
root: /opt/homebrew/opt/python@3.15/Frameworks/Python.framework/Versions/3.15/lib/python3.15
files_compiled=2051 failures=11 code_objects=97271 instructions=4948390 sites=1235565 loop_weight_units=72115156
attr: total=481381 p50=2 p90=13 p95=19 p99=39 p99.9=89 max=395
  bins[0,1-15,16-63,64-255,256,257+]=[29577, 60441, 6982, 265, 0, 6]
global_: total=251161 p50=1 p90=7 p95=11 p99=25 p99.9=68 max=294
  bins[0,1-15,16-63,64-255,256,257+]=[43821, 50933, 2399, 117, 0, 1]
call: total=503023 p50=2 p90=13 p95=19 p99=42 p99.9=110 max=506
  bins[0,1-15,16-63,64-255,256,257+]=[26227, 63750, 6929, 352, 0, 13]
stack: total=464911 p50=4 p90=9 p95=10 p99=14 p99.9=25 max=54
locals: total=238569 p50=2 p90=5 p95=7 p99=13 p99.9=23 max=800
regproxy: total=703480 p50=6 p90=14 p95=16 p99=24 p99.9=38 max=803
  bins[0,1-15,16-63,64-255,256,257+]=[0, 91306, 5958, 6, 0, 1]
single_site_namespace: affected_objects=80 (0.082244%) wide_attr_sites=3109 attr_share=0.645850% all_instruction_share=0.062829% site_share=0.251626% loop_weighted_instruction_share=0.072789% affected_object_instruction_share=1.674262%
  combined_site_or_register_proxy: objects=81 (0.083273%) instruction_share=1.706737% loop_weight_share=2.841580%
kind_site_namespace: affected_objects=6 (0.006168%) wide_attr_sites=279 attr_share=0.057958% all_instruction_share=0.005638% site_share=0.022581% loop_weighted_instruction_share=0.000499% affected_object_instruction_share=0.203602%
  combined_site_or_register_proxy: objects=7 (0.007196%) instruction_share=0.236077% loop_weight_share=0.020392%
regproxy_gt256: objects=1 (0.001028%) instruction_share=0.032475% loop_weight_share=0.002228%
call_nargs_max= 24 call_nargs_gt255= 0
global_site_count_gt65536= 0
counted_attribute_ops= {'DELETE_ATTR': 682, 'LOAD_ATTR': 457008, 'LOAD_SUPER_ATTR': 1367, 'STORE_ATTR': 22324}
counted_global_ops= {'DELETE_GLOBAL': 35, 'LOAD_GLOBAL': 250449, 'STORE_GLOBAL': 677}
counted_call_ops= {'CALL': 461324, 'CALL_FUNCTION_EX': 3103, 'CALL_INTRINSIC_1': 6078, 'CALL_INTRINSIC_2': 170, 'CALL_KW': 32348}
```

Eleven files failed compilation; the reported failure sample contains SyntaxError fixtures, and source warnings were printed for intentional test cases. This is a single installed 3.15 corpus, not a 3.12 corpus or production workload sample. CALL_INTRINSIC operations slightly overcount our call sites; LOAD_SUPER_ATTR is conservatively counted as an attribute site. Item/iterator caches are not in this three-kind comparison. Our compiler may inline, fuse, or allocate differently, especially for cells; the register proxy can overestimate or underestimate actual operand widths.

The largest attribute object is `test/test_str.py:1090:StrTest.test_format` (395); the largest global/call object is `test/test_float.py:1262:HexFloatTestCase.test_from_hex` (294 globals/506 calls); the register-proxy maximum 803 comes from a deliberately huge-local function in `test/test_traceback.py:4903`. Per-kind namespaces reduce prefix sites 3109→279 and affected objects 80→6 without changing word width. **Choose per-kind namespaces**; do not introduce a 64-bit instruction format to optimize six test-heavy outliers.

The affected-object instruction share is not the fraction of instructions that actually need WIDE; both are supplied to avoid conflating them. For register operands we cannot count actual wide instructions without our compiler, only affected proxy objects. No measured runtime speedup or true dynamic opcode frequency is claimed.

### 4.4 Complete proposed opcode table and encoding contract

Notation: `W` destination slot, `R` source slot, `L` checked language-local slot, `U` cell index, `K` immutable Value/metadata constant index, `N` interned-name index, `I_kind` cache-site index, `n` count, `s` signed immediate, `f` flags, `J` relative displacement. `Rbase/Wbase` indicate contiguous windows; implicit output ranges are verified. Modes follow **encoded A,B,C order**, although C precedes B in the word's bit layout. AD lists A,D. All lengths below count core+X words **without** WIDE; a prefix adds exactly one word. Reserved opcodes are invalid, not no-ops.

| Hex | Opcode | Encoding and modes | Words | Semantics / payload |
|---|---|---|---:|---|
| 00 | WIDE | prefix Ahi,Bhi,Chi / Ahi,Dhi | +1 | extend exactly the next core; slow re-dispatch |
| 01 | NOP | AD 0,0 | 1 | deliberate compiler/debugger alignment point only |
| 02 | MOVE | AD W,R | 1 | compiler-proven initialized source; handles aliasing |
| 03 | CLEAR | AD Wbase,n | 1 | clear dead/unbound range to nonpointer Unbound |
| 04 | LOAD_CONST | AD W,K | 1 | exact immutable Python value |
| 05 | LOAD_SMALLINT | AD W,s | 1 | signed16, or signed32 with WIDE; exact int, not bool |
| 06 | LOAD_NONE | AD W,0 | 1 | None singleton |
| 07 | LOAD_BOOL | AD W,0/1 | 1 | exact bool |
| 08 | LOAD_LOCAL | AD W,L | 1 | checked binding; raises UnboundLocalError |
| 09 | DELETE_LOCAL | AD L,0 | 1 | checked delete, then Unbound |
| 0a | LOAD_CELL | AD W,U | 1 | checked dereference |
| 0b | STORE_CELL | AD U,R | 1 | binding plus GC barrier |
| 0c | DELETE_CELL | AD U,0 | 1 | checked dereference delete |
| 0d | CELL_REF | AD W,U | 1 | private cell reference for closure assembly |
| 0e | MAKE_CELL | AD L,f | 1 | replace captured binding with cell; preserve/unbound by flag |
| 0f | MAKE_FUNCTION | ABC W,Kchild,Kspec | 1 | spec describes register inputs for defaults/annotations/cells |
| 10 | LOAD_GLOBAL | AD W,I_global | **1** | site's immutable aux is N; globals then builtins |
| 11 | STORE_GLOBAL | AD R,I_global | 1 | site's N; dictionary mutation/invalidation |
| 12 | DELETE_GLOBAL | AD 0,I_global | 1 | site's N; NameError when absent |
| 13 | LOAD_NAME | AD W,N | 1 | dynamic locals/class namespace, then global/builtins |
| 14 | STORE_NAME | AD R,N | 1 | mapping assignment; class/exec semantics |
| 15 | DELETE_NAME | AD 0,N | 1 | mapping delete |
| 16 | LOAD_ATTR | ABC W,R,I_attr | **1** | cache aux=N; normal attribute protocol |
| 17 | STORE_ATTR | ABC Rvalue,Robj,I_attr | **1** | cache aux=N; descriptor/setattr protocol |
| 18 | DELETE_ATTR | ABC Robj,0,I_attr | 1 | cache aux=N; delattr protocol |
| 19 | LOAD_METHOD | ABC Wpair,Robj,I_attr | **1** | outputs callable, receiver-or-NoSelf; normal lookup semantics |
| 1a | GET_ITEM | ABC W,Robj,Rkey + X:I_item | 2 | dynamic subscription; site payload |
| 1b | SET_ITEM | ABC Rvalue,Robj,Rkey + X:I_item | 2 | dynamic item assignment |
| 1c | DEL_ITEM | ABC Robj,Rkey,0 + X:I_item | 2 | dynamic item deletion |
| 1d | GET_ITEM_K | ABC W,Robj,Kkey + X:I_item | 2 | exact constant key; no key temporary |
| 1e | SET_ITEM_K | ABC Rvalue,Robj,Kkey + X:I_item | 2 | exact constant key |
| 1f | POS | AD W,R | 1 | unary plus protocol |
| 20 | NEG | AD W,R | 1 | unary minus; checked int promotion |
| 21 | INVERT | AD W,R | 1 | bitwise inversion protocol |
| 22 | NOT | AD W,R | 1 | truth conversion then exact bool negation |
| 23 | BOOL | AD W,R | 1 | truth conversion; compiler-only, not a shadowable bool call |
| 24 | CMP_EQ | ABC W,Rlhs,Rrhs | 1 | rich comparison, preserve non-bool result |
| 25 | CMP_NE | ABC W,Rlhs,Rrhs | 1 | independent __ne__ semantics |
| 26 | CMP_LT | ABC W,Rlhs,Rrhs | 1 | rich comparison |
| 27 | CMP_LE | ABC W,Rlhs,Rrhs | 1 | rich comparison |
| 28 | CMP_GT | ABC W,Rlhs,Rrhs | 1 | rich comparison |
| 29 | CMP_GE | ABC W,Rlhs,Rrhs | 1 | rich comparison |
| 2a | CMP_IS | ABC W,Rlhs,Rrhs | 1 | identity, exact bool |
| 2b | CMP_IS_NOT | ABC W,Rlhs,Rrhs | 1 | negated identity |
| 2c | CMP_IN | ABC W,Ritem,Rcontainer | 1 | membership protocol, exact bool |
| 2d | CMP_NOT_IN | ABC W,Ritem,Rcontainer | 1 | membership then bool negation |
| 2e | BR_TRUE | AJ R,J | **1** | branch on Python truth; signed16/32 |
| 2f | BR_FALSE | AJ R,J | **1** | branch on false truth; does not rewrite comparison kind |
| 30 | JMP | AJ 0,J | 1 | backward targets also poll/hotcount |
| 31 | BR_CMP_VV | ABC Rlhs,Rrhs,f + X:J32 | **2** | comparison ID and branch sense in C |
| 32 | BR_CMP_VK | ABC Rlhs,Krhs,f + X:J32 | **2** | known rhs constant; same protocol/order |
| 33 | GET_ITER | AD W,R + X:I_iter | **2** | iterable protocol, creates/returns real iterator |
| 34 | ITER_NEXT | ABC W,Riter,I_iter + X:J32 | **2** | local exhaustion branch, otherwise one result |
| 35 | GET_AITER | AD W,R + X:I_iter | **2** | asynchronous iterable protocol |
| 36 | AITER_NEXT | ABC W,Riter,I_iter + X:J32 | **2** | await next result; only StopAsyncIteration takes exit |
| 37 | YIELD | ABC Rvalue,Wrecv,f | 1 | save suspension; on resume receive sent value or throw |
| 38 | GET_AWAITABLE | AD W,R | 1 | validate/obtain await iterator |
| 39 | SEND | ABC W,Rdelegate,Rsend + X:J32 | 2 | yield-from/await protocol; done branch yields return value |
| 3a | RESUME | AD Wrecv,f | 1 | generator/coroutine entry resume mode; honors pending throw/close |
| 3b | RETURN | AD R,0 | 1 | one Python result |
| 3c | RETURN_NONE | AD 0,0 | 1 | implicit None |
| 3d | RAISE | ABC Rexc,Rcause,f | 1 | normalize exception; explicit-cause bit distinguishes omission |
| 3e | RERAISE | AD Rstate,f | 1 | preserve exception/traceback origin according to flags |
| 3f | EXC_ENTER | AD Wsaved,Wexception | 1 | install pending exception context; save previous context token |
| 40 | EXC_LEAVE | AD Rsaved,0 | 1 | restore previous handled-exception context |
| 41 | EXC_MATCH | ABC W,Rexc,Rtype | 1 | except matching, not general isinstance call |
| 42 | EXC_GROUP_SPLIT | ABC Wpair,Rexc,Rtype | 1 | matched/remainder and provenance for except* |
| 43 | EXC_GROUP_MERGE | ABC W,Roriginal,Rraised | 1 | combine reraised/new pieces preserving provenance |
| 44 | WITH_ENTER | AD Wpair,Rmanager | 1 | type-special lookup; exit callable then entered value |
| 45 | WITH_EXIT | ABC W,Rexit,Rcontext | 1 | invoke exit with normal/exception context; return raw result |
| 46 | ASYNC_WITH_ENTER | AD Wpair,Rmanager | 1 | asynchronous enter plus await continuation |
| 47 | ASYNC_WITH_EXIT | ABC W,Rexit,Rcontext | 1 | await exit result; truth test only on suppression path |
| 48 | BUILD_LIST | ABC W,Rbase,n | 1 | copy n evaluated elements in order |
| 49 | BUILD_TUPLE | ABC W,Rbase,n | 1 | tuple allocation, not Lua multiple return |
| 4a | BUILD_SET | ABC W,Rbase,n | 1 | insert/hash in source order |
| 4b | BUILD_DICT | ABC W,Rpairbase,n | 1 | n adjacent key/value pairs, source insertion order |
| 4c | BUILD_STR | ABC W,Rbase,n | 1 | concatenate already-formatted exact strings |
| 4d | BUILD_SLICE | ABC W,Rbase,2/3 | 1 | start/stop[/step], with None for omission |
| 4e | LIST_APPEND | AD Rlist,Rvalue | 1 | compiler-proven fresh comprehension builder |
| 4f | SET_ADD | AD Rset,Rvalue | 1 | compiler-proven set builder |
| 50 | DICT_SET | ABC Rdict,Rkey,Rvalue | 1 | compiler-proven dict builder |
| 51 | LIST_EXTEND | AD Rlist,Riterable | 1 | iteration and errors at source expansion point |
| 52 | SET_UPDATE | AD Rset,Riterable | 1 | set-display expansion |
| 53 | DICT_UPDATE | AD Rdict,Rmapping | 1 | display expansion; later values replace earlier |
| 54 | DICT_MERGE | AD Rdict,Rmapping | 1 | keyword expansion: require string keys, reject duplicates |
| 55 | UNPACK | ABC Wbase,R,n | 1 | exact count; do not consume one extra element incorrectly |
| 56 | UNPACK_EX | ABC Wbase,R,nbefore + X:nafter | 2 | starred target receives list; counts verified |
| 57 | FORMAT_VALUE | ABC W,Rvalue,Rspec + X:f | 2 | conversion bits plus has-spec bit; Python formatting protocol |
| 58 | IMPORT_NAME | ABC W,Rlevel,Rfromlist + X:N | 2 | current __import__ semantics; source name |
| 59 | IMPORT_FROM | AD W,N | 1 | module is in W's designated adjacent input slot per compiler spec |
| 5a | IMPORT_STAR | AD Rmodule,0 | 1 | import into dynamic namespace |
| 5b | LOAD_BUILD_CLASS | AD W,I_global | 1 | builtin namespace __build_class__, not ordinary global shadowing |
| 5c | ASSERT_FAIL | AD Rmessage,f | 1 | omitted-message flag; raise AssertionError |
| 5d | MATCH_SEQUENCE | AD W,Rsubject | 1 | pattern eligibility, not arbitrary iteration |
| 5e | MATCH_MAPPING | AD W,Rsubject | 1 | mapping-pattern eligibility |
| 5f | MATCH_KEYS | ABC W,Rmapping,Rkeys | 1 | tuple of values or None for no match; propagate other errors |
| 60 | MATCH_CLASS | ABC W,Rsubject,Rclass + X:Kspec | 2 | positional count/attribute names; tuple or None |
| 61 | GET_LEN | AD W,R | 1 | implicit special-method length, e.g. sequence patterns |
| 62 | COPY_RANGE | ABC Wbase,Rbase,n | 1 | overlap-safe staging copy, not heap allocation |
| 63 | CALL | ABC Wreturn,Rargbase,npos + X:I_call | **2** | positional call; explicit destination |
| 64 | CALL_KW | ABC Wreturn,Rargbase,ntotal + X:I_call | **2** | aux=keyword-name tuple K; trailing values are keywords |
| 65 | CALL_METHOD | ABC Wreturn,Rargbase,nexplicit + X:I_call | **2** | receiver-or-NoSelf in first staged slot |
| 66 | CALL_EX | ABC Wreturn,Rargbase,Rpackbase + X:I_call | **2** | iterable positional pack and mapping/NoKeywords pack |

`IMPORT_FROM`'s adjacent input is specified as slot `A+1`: compiler stages the module there and opcode writes A; this is checked like other implicit windows. Function specs, class-pattern specs, and keyword tuples are immutable compiler metadata, not arbitrary Python objects with user hooks. Class statements lower through LOAD_BUILD_CLASS plus normal calls to the runtime's full `__build_class__` implementation; metaclass preparation and class-body mappings are not bypassed. Decorators, comprehensions, and `super()` lower through these ordinary primitives and normal semantic helpers.

Arithmetic families below are a complete expansion rule, not unspecified opcodes. Each row declares **five concrete opcodes**. All are one-word ABC; WIDE adds one word if any field is large. VV/IVV modes are `(W,R,R)`; VK/IVK are `(W,R,K)`; KV is also encoded `(W,R,K)` but computes **K op R**. IVV/IVK use `__iop__` first then correct binary fallback. K is the exact immutable literal Value; this includes bigint/float/string/bytes as applicable, never a promise that the variable has that type.

| Operation | VV opcode | VK opcode | KV opcode | IVV opcode | IVK opcode |
|---|---|---|---|---|---|
| ADD | 70 ADDVV | 80 ADDVK | 90 ADDKV | a0 IADDVV | b0 IADDVK |
| SUB | 71 SUBVV | 81 SUBVK | 91 SUBKV | a1 ISUBVV | b1 ISUBVK |
| MUL | 72 MULVV | 82 MULVK | 92 MULKV | a2 IMULVV | b2 IMULVK |
| MATMUL | 73 MATMULVV | 83 MATMULVK | 93 MATMULKV | a3 IMATMULVV | b3 IMATMULVK |
| TRUEDIV | 74 TRUEDIVVV | 84 TRUEDIVVK | 94 TRUEDIVKV | a4 ITRUEDIVVV | b4 ITRUEDIVVK |
| FLOORDIV | 75 FLOORDIVVV | 85 FLOORDIVVK | 95 FLOORDIVKV | a5 IFLOORDIVVV | b5 IFLOORDIVVK |
| MOD | 76 MODVV | 86 MODVK | 96 MODKV | a6 IMODVV | b6 IMODVK |
| POW | 77 POWVV | 87 POWVK | 97 POWKV | a7 IPOWVV | b7 IPOWVK |
| LSHIFT | 78 LSHIFTVV | 88 LSHIFTVK | 98 LSHIFTKV | a8 ILSHIFTVV | b8 ILSHIFTVK |
| RSHIFT | 79 RSHIFTVV | 89 RSHIFTVK | 99 RSHIFTKV | a9 IRSHIFTVV | b9 IRSHIFTVK |
| AND | 7a ANDVV | 8a ANDVK | 9a ANDKV | aa IANDVV | ba IANDVK |
| XOR | 7b XORVV | 8b XORVK | 9b XORKV | ab IXORVV | bb IXORVK |
| OR | 7c ORVV | 8c ORVK | 9c ORKV | ac IORVV | bc IORVK |

No runtime arithmetic type quickening is required initially: these handlers contain exact builtin small-int/float fast paths plus generic protocol fallback. This avoids per-arithmetic-site cache state and type-specialization opcode explosion while retaining literal specialization. Shared generated handler templates need not duplicate large slow paths. Three-argument `pow` remains a normal builtin call; no separate opcode is necessary.

Runtime-only quickened opcodes are fully specified as equal-layout replacements, not persistent bytecode:

| Hex | Quickened opcode | Canonical opcode | Words | Guarded interpretation |
|---|---|---|---:|---|
| d0 | LOAD_ATTR_SLOT | 16 | 1 | exact allowed type/shape/version; field offset |
| d1 | LOAD_ATTR_DICT | 16 | 1 | guarded instance dict/key-layout path |
| d2 | STORE_ATTR_SLOT | 17 | 1 | valid writable slot/descriptor behavior plus barrier |
| d3 | LOAD_GLOBAL_CACHED | 10 | 1 | globals/builtins identity/version and slot |
| d4 | CALL_PY_EXACT | 63 | 2 | exact callable code/signature and argument shape |
| d5 | CALL_NATIVE | 63 | 2 | exact runtime-native callable/arity |
| d6 | CALL_METHOD_PY_EXACT | 65 | 2 | method staging plus exact callee/receiver convention |
| d7 | GET_ITEM_LIST_INT | 1a | 2 | exact list/exact supported int key; checked bounds |
| d8 | GET_ITEM_TUPLE_INT | 1a | 2 | exact tuple/exact supported int key |
| d9 | ITER_NEXT_LIST | 34 | 2 | exact list-iterator type; Python mutation semantics |
| da | ITER_NEXT_TUPLE | 34 | 2 | exact tuple-iterator type |
| db | ITER_NEXT_RANGE | 34 | 2 | exact range iterator; checked index/promotion |
| dc | LOAD_METHOD_FUNC | 19 | 1 | guarded ordinary function descriptor, no observable bound object |
| dd | GET_ITEM_DICT | 1a | 2 | exact dict, matching key/cache guards |

All other opcodes are reserved and rejected. There are no Lua-style multiple-result or general tail-call instructions, no I/J triplets, and no implicit numerical FOR. Entry counters live in the runtime header; backwards JMP/BR/ITER edges can update side hotness state without changing semantic branch operands.

**Why each hot extension word exists:** CALL* already needs destination, argument base, and count/pack base in A/B/C; X supplies a full call-site ID without a dependent PC map. CALL_KW's keyword tuple is in the site header, avoiding a second X. BR_CMP needs two operands and comparison/sense flags; its single X carries a full signed32 target, giving both senses and all relations one layout. ITER_NEXT/AITER_NEXT use A/B/C for destination, iterator, and site; their X is the signed32 exhaustion target. GET_ITER/GET_AITER use A/D for destination/source; X supplies their site. GET_ITEM* needs three values/constant operands, so X carries its site. LOAD_ATTR, STORE_ATTR, LOAD_METHOD, and LOAD_GLOBAL have **no** extension fetch; named semantic metadata is in the site. WIDE adds a fetch/re-dispatch only when operands/sites exceed the common ranges.

### 4.5 Compare/branch, call, and iterator execution sketches

For BR_CMP, C low bits choose IDs `0..9 = EQ,NE,LT,LE,GT,GE,IS,IS_NOT,IN,NOT_IN`; bit7 means branch on false, not true. Bits4..6 are zero. Standalone CMP opcodes preserve rich-comparison results; only branch forms truth-convert. `a < b < c` retains `b` across the first branch, evaluates `c` only afterward, and preserves rich-comparison result semantics when the whole chain is a value expression.

```text
BR_CMP_VK A,B,C; delta32:
    next_pc = pc_after_core + 1 word
    save origin/next_pc before any slow operation
    result = python_compare(R[A], K[B], comparison_id(C))
    taken = python_truth(result) XOR sense_false(C)
    pc = next_pc + (taken ? sign_extend(delta32) : 0)
```

Builtin comparison paths need not materialize a Python bool object or temporary slot. Rich-result/truth-test paths may allocate and invoke Python twice; transient results must be rooted across truth conversion. Both failure phases report the comparison instruction's origin. We pick explicit fusion over LuaJIT's ISxx+JMP adjacency because verifier/source/JIT ownership is simpler, **not** because LuaJIT dispatches JMP separately.

CALL uses the frame owner's contract: B is the callee argument base; callable is at B-2, B-1 is raw frame metadata, and the reserved raw header precedes them. A is the explicit return destination. Positional arguments occupy the half-open slot range `[B,B+C)`. Reserve the entire frame/header region before staging and keep it disjoint from caller live slots except approved disposable inputs. Header cost is 32 bytes with eight-byte Values or 48 with sixteen-byte Values; raw metadata is never GC-scanned.

CALL_METHOD stages callable at B-2, receiver-or-NoSelf at B, explicit arguments at B+1 onward, and C counts only explicit arguments. Bound path has C+1 actual arguments; NoSelf path compacts C explicit arguments down once before entry. LOAD_METHOD may take this path only when lookup semantics make avoiding bound-object allocation unobservable; generic descriptor results become callable+NoSelf. CALL_KW uses C total supplied values and its immutable keyword tuple to identify trailing keyword values. CALL_EX takes positional iterable at R[C] and mapping/NoKeywords at R[C+1]; prior expansion builders preserve source-order side effects and duplicate-key errors.

ITER_NEXT consumes only iterator-next exhaustion, stores the yielded object in A on success, and jumps on legitimate end. Other exceptions use the ordinary unwinder. Specialized range iterators arise from guarded runtime objects, not a privileged meaning of the identifier `range`. List iteration must retain Python's actual mutation behavior, not snapshot or hash-iterator behavior by accident. AITER_NEXT, SEND, and asynchronous with operations carry continuation state in frames, never a raw pointer into a growable stack.

### 4.6 Code/metadata layout, exceptions, and source positions

```rust
#[repr(C)]
struct CodeHeader {
    gc: GcHeader, // exact header supplied by slice 04
    word_count: u32, nregs: u32, nparams: u32, flags: u32,
    const_count: u32, name_count: u32, cell_count: u32,
    const_off: u32, names_off: u32, cells_off: u32,
    exception_off: u32, exception_count: u32,
    position_off: u32, position_bytes: u32,
    site_desc_off: [u32; 5], site_count: [u32; 5],
}
#[repr(C)]
struct CellDesc { source: u32, flags: u16, reserved: u16 }
#[repr(C)]
struct ExceptionEntry {
    start: u32, end: u32, target: u32, cleanup_map: u32,
    exception_dst: u16, state_dst: u16, flags: u32,
} // 24 bytes; ranges are [start,end), logical-origin word PCs
```

Place aligned canonical words inline after CodeHeader, followed by immutable constants, interned-name references, capture descriptors, SiteDesc arrays, exception entries, and source-position data. A runtime execution object owns the mutable word copy and cache arrays. Use relative offsets for immutable sections; all arithmetic and alignments checked before allocation. Code is a real rooted GC object; execution copies do not duplicate ownership of Value constants. GC moving code must update runtime code handles; an active interpreter either pins the code or reloads its code pointer after safepoints.

Choose a unified `Value` constant array, not LuaJIT's negative-GC/positive-number split. Python constants include bigint/string/tuple/bytes/code/spec objects, so classification does not give a clean raw-number-versus-GC split. One K index and tag-directed GC scan are boring and sufficient. Names get a separate interned-reference array because all named-site aux fields refer to it. `Value` alignment and slot stride are parameters: constants occupy `8*nconst` or `16*nconst`, frames `8*nregs` or `16*nregs`; do not emit literal `lsl #3` everywhere until the representation is chosen. For 16-byte Values, AArch64 addressing uses scale4 or paired field loads, and x64 cannot use a scale16 indexed address without an extra address calculation. Cache slots remain 32 bytes in either case.

Capture descriptors distinguish parent cell versus current local cell, not Lua's open-pointer slot lifetime scheme. Debug upvalue names are separate optional metadata; dropping names must not change closures. MAKE_FUNCTION's immutable spec identifies evaluated default/annotation registers and the cell-reference window; it does not evaluate Python defaults late.

Exception regions are sorted with explicit nesting/parent indexing in a cold auxiliary search structure. Successful execution does not push/pop a handler block merely for entering a protected region. On error, use origin_pc to find the innermost applicable entry, clear dead slots via cleanup_map, populate exception/state slots, and transfer to target. Except/finally/with state is explicit in frame/context objects; returns and breaks crossing finally are compiler-lowered through cleanup paths, not silently direct RETURN/JMP. Frequent caught exceptions still pay allocation/normalization and handler lookup as applicable; consider a last-region cache only if measured and semantically safe.

Line/position table: delta-coded runs keyed by logical origin PCs, with line/end-line/column/end-column and an artificial/no-line flag. Add a checkpoint every 32 logical instructions for bounded traceback lookup. No map entries are required for raw X words; WIDE and its core share one origin. This avoids Lua's whole-map widening on a long source span while supporting PEP-657-like positions. Debuggers and the JIT operate on canonical semantic PCs; quickening never renumbers them. Instrumented execution can switch to canonical handlers, and disable fusions whose internal trace events cannot be reproduced by the chosen tracing API.

### 4.7 Quickening policy and safety invariants

1. Canonical code is immutable, verified, and serialized. Allocate the execution copy and per-kind caches on first execution, not at source parsing. Parse-time VK/KV/IVK and named-site selection are already present in canonical code.
2. Only explicit cache-bearing sites initially adapt. Initialize a small countdown, e.g. 8 successful generic executions; this is a tunable policy, not a measured optimum. Populate guards/payload first, then install a supported quickened opcode from the table.
3. A specialized handler checks guards **before** any Python-visible effect. A miss executes the canonical semantic operation exactly once, using the same origin and next_pc; decay confidence and eventually revert the opcode. Repeatedly unstable sites become generic for a cooldown period. Preserve semantic aux fields across every state change.
4. Opcode replacement changes only low eight bits of the **core** word. WIDE, operands, X count, branch endpoints, and exception/source mappings stay unchanged. Family metadata defines the canonical opcode; never infer a family's identity by an unverified enum subtraction.
5. Execute each code-runtime copy under one exclusive VM execution owner. A GIL-like ownership token is sufficient initially; do not mix Rust ordinary reads with concurrent atomic patching. Multiple independent runtimes have independent mutable copies/caches. A future free-threaded runtime needs immutable published versions or uniformly atomic instruction access, not “aligned writes are probably safe.” Reentrant execution under the same owner may update a site only after publishing consistent cache state.
6. Specialized operations that can invoke Python keep all operands/transient results rooted, publish frame origin/continuation state, and reload movable frame/code pointers after return. No `&mut` into a Value stack or cache may survive arbitrary reentrant Python/GC code.
7. Future JIT reads canonical instructions, their site descriptors, and optional profiles; it does not decode whatever quickened opcode happens to be installed. Traces guard the same assumptions and deopt to semantic origin PCs with recoverable live slots. Entry/backedge counters are separate state; do not overwrite branch displacements with trace IDs.

## 5. Cross-subsystem contracts

* **01, values/numbers:** frame slots and K constants contain complete Values; opcodes promise no particular pointer/tag packing. Exact builtin fast paths must distinguish bool/subclasses and preserve full-int overflow promotion. Eight-/sixteen-byte stride affects code generation and frame footprint but not encoding. Private Unbound/NoSelf/NoKeywords states are precise-GC-safe and cannot escape as Python results.
* **02, strings/buffers:** Code.names contains rooted interned identifier strings; cache aux uses name indexes, not raw string addresses. BUILD_STR receives already formatted strings and can size once; it cannot use Lua's byte-indexing semantics for Python Unicode. FORMAT_VALUE preserves user conversion/format hooks and order.
* **03, tables/attributes:** each named site gets immutable name identity plus mutable guard/data. Define type/layout/dict/builtin versioning, descriptor/MRO invalidation, weak-handle lifetime, and whether LOAD_METHOD can safely avoid binding. Class-body LOAD_NAME remains a mapping protocol operation, not a global cache shortcut. Dict insertion order is preserved by BUILD_DICT/update operations.
* **04, GC/memory:** code constants/names/specs/cell descriptors are rooted by code/function objects; side caches have documented weak/ID semantics. Slot writes into heap containers/cells and new functions use required barriers. Exception cleanup maps clear dead pointer slots. Raw frame words and cache numeric payloads are not scanned as Values. No interior stack reference survives a potential growth/collection point.
* **05, dispatch:** low-byte opcode and predecoded operands; statically known payload count in each handler; WIDE re-dispatches existing table with fully widened working operands. Named ops choose cache base from opcode. Save origin_pc before fallible/reentrant work, and never dispatch payload words. Our instruction width is independent of whether handlers use Rust, unsafe Rust, or assembly.
* **06, calls/control:** explicit destination and word-offset PCs; B is argument base with callable B-2 and reserved header; method receiver/NoSelf and keyword tuple contract as above. Single Python result only. Continuation protocol covers suspension, truth conversion after rich comparison, async iteration/with, and SEND throw/close. Exception tables use logical instruction origins and half-open ranges. No inferred range-FOR or general tail-call opcodes.
* **07, parser/compiler:** allocate slots with liveness and source-order side effects, emit literal storage variants without commuting operations, keep user-local checked loads, reserve staging/header windows, and assign per-kind site IDs. Perform branch relaxation after register/site assignment: promote AJ to WIDE when necessary, recompute offsets until stable, then freeze source/exception maps. Keep compound statements' cleanup paths explicit. Function/class metadata and captures are semantic, not debug-only.
* **08, persistent bytecode/JIT boundary:** format version covers opcode numbers, payload counts, Value-constant serialization, site descriptors, and source/exception schemas. Persist no quickened opcode/cache state. A loader verifies before exposing unchecked dispatch. Disassembler prints total words, logical origin, extension data, site kind/index, resolved name, and optionally cache state separately.

## 6. Risks & validation plan

Only the two LuaJIT listings, opcode count, and compile-only stdlib census above were run. No interpreter was built; no runtime speed claim below is already verified. The temporary census script must be deleted after recording its output.

| Claim/risk | Specific experiment | Measurements / correctness criterion |
|---|---|---|
| Register representation reduces dispatch/slot traffic | compile identical Python kernels into minimal stack and proposed slot IR: `a=b+c`, polynomial, call-heavy recursive function, descriptor-heavy loop | dispatched instructions, logical words fetched, cycles, load/store counts, frame bytes; same semantic traces |
| Constant operands help independently of numeric typing | compare LOAD_CONST+ADDVV versus ADDVK for `x+1`, `1-x`, bigint carry, float, subclass/reflected and NotImplemented cases | saved dispatch/slot writes; no reordered hooks; all type/error results equal |
| Literal pool/field limits create cliffs | generate 255/256/257 constants, attributes, calls, locals; AJ displacements around ±32768; nested prefix/payload branches | exact encoding boundaries, WIDE frequency/dispatch cost, no truncated operands or interior branch targets |
| Named side caches beat extra stream words | one-word site-only versus packed name16/cache16 X versus CPython-like in-stream data, same handlers/cache policy | cold-start time, warm cycles/lookup, I/D-cache misses, memory/code bytes; test both ARM64 and x64 |
| Per-kind namespaces are worth extra bases | replay corpus plus generated mixed global/call/attribute functions with unified/per-kind sites | dynamic WIDE executions and base-load overhead; not just code-object fraction |
| Opcode quickening lowers warm lookup/call cost | stable object fields/globals/callees, then alternating shapes and monkey-patched descriptors/builtins | specialization delay, guard hit/miss counts, deopts, warmup cost, no stale results or duplicate side effects |
| Fused compare handles Python semantics | bool/int/float/NaN plus rich results whose __bool__ mutates/raises; independent __ne__/__ge__; chained comparisons | same method and truth-call order, exactly once; exception/source origin correct |
| ITER_NEXT catches only the right stop | custom iterator returning/raising, loop body raising StopIteration, mutable list iteration, replaced range, enormous range endpoints | correct propagation/exhaustion; range fast path only exact guarded iterator |
| Calls honor window/header agreement | positional/keyword/default/posonly/kwonly/*/**/bound/unbound/native calls under forced stack growth | result destination, aliasing, duplicate-key timing, no metadata scanning or dangling pointers |
| Out-of-line exception tables help real Python control flow | many successful protected operations versus repeated caught KeyError/AttributeError/StopIteration; nested finally/with/except* | normal-path dispatches, handler-search cycles, traceback accuracy, cleanup and exception-context restoration |
| Width-sensitive layout assumptions are safe | run every microbenchmark with Value8 and Value16, forcing moving GC at each helper boundary | frame/cache footprint, addressing instructions, root correctness, identical Python behavior |
| Decoder and quickening are memory-safe | property/fuzz verified bytecode: all opcodes/prefixes/payloads/windows/targets; reentrant mutation at every cache miss | invalid code rejected before dispatch; no out-of-bounds read, data race, stale cache pointer, or partial patch |
| Source tables remain useful with fusion | expression-level traceback, line stepping, exception tracing, suspended generator traceback before/after quickening | canonical logical origins stable, PEP-626/657-like information preserved to intended API contract |

Benchmark cold and warm separately, include code/runtime/cache allocation memory, and report distributions rather than only an arithmetic hot loop. A 32-byte side slot per cached site is not free: this design is justified only if dispatch/lookup wins survive that footprint and named-miss locality cost. Keep the bytecode semantic and the cache representation replaceable so a losing placement experiment does not require changing Python behavior.

# 00 — Synthesis: LuaJIT 2.1 tricks for a Rust Python interpreter

> **Superseded in part.** After this file was written x2 chose an 8-byte NaN-boxed Value, nightly Rust, PyPy-style finalization and a single mutator. The contracts in `../docs/contracts/` (`value.md` for the Value) are the current design. They replace §3.1 below (the value is 8 bytes, and exact builtin kind lives in the NaN-box tag), scans the native stack conservatively instead of using handle scopes (§3.2), and simplifies frames and generators (§3.5). The rest still applies.

This file reconciles reports 01–08 into one design. The per-area reports hold the evidence: `file:line` citations into `LuaJIT-2.1/src`, CPython sources and PEPs, and the commands behind every measurement. Measurements were taken on the dev machine: Apple M4 Max, `rustc 1.102.0-nightly (2026-11-07)`, LuaJIT `2.1.1794386141` with `jit.off()` unless noted.

| Report | Area | Headline |
|---|---|---|
| [01](01-value-repr-numbers.md) | Values, numbers | 16-byte `{payload, tag}`; full-i64 small ints → bigint; 8-byte NaN-box specified as a gated alternative |
| [02](02-strings.md) | Strings, buffers | Flat PEP 393 strings with inline payload and cached keyed hash; intern names only; N-ary exact-size builder |
| [03](03-tables-dicts.md) | Dicts, lists, attributes | Compact ordered dict; separate list/tuple/set; shared-key inline attributes; versioned attribute/global caches |
| [04](04-gc-memory.md) | GC, allocator | Pure tracing, nonmoving size-class arenas, in-place generational + incremental major, owner-only barrier |
| [05](05-dispatch.md) | Dispatch | `become` + `extern "rust-preserve-none"` threaded handlers; 2.05× faster than `match` on a dispatch-bound loop |
| [06](06-calls-control.md) | Calls, control, exceptions | Contiguous frames, exact-arity call specialization, exception tables + VM-local error edge, heap generator frames |
| [07](07-parsing.md) | Front end | Arena AST + symtable, then one ExpDesc-style register-allocating codegen pass |
| [08](08-bytecode.md) | Bytecode | 32-bit `OP|A|C|B`, one-word attr/global ops, per-kind side caches, opcode-only quickening |

## 1. What to take from LuaJIT, ranked

| # | LuaJIT trick | Evidence | Our form | Report |
|---|---|---|---|---|
| 1 | Interpreter state pinned in registers; dispatch footer replicated in every handler | `vm_arm64.dasc:230-243`: 6-instruction `ins_NEXT` | Threaded Rust handlers with `(pc, base, kbase, dispatch, thread)` as preserve-none args: x20–x24 on arm64, r12–r15 + rdi on x86-64. Measured 0.310 ns/op vs 0.635 for `match` | 05 |
| 2 | Register bytecode; result written directly to its destination slot | `lj_parse.c:538-636` ExpDesc discharge; MOV is 8 instructions, ADDVV 18 executed on arm64 | Same model: ExpDesc delays materialization, temporaries are a watermark over a permanent locals prefix | 07, 08 |
| 3 | Type check = one compare on the tag word | `lj_obj.h:784-803` `itype` | The Value tag encodes **exact builtin kind** (§3.1). `ldp` brings payload + tag in one instruction; exact list/int/str check is `cmp tag, #imm` with no header load | 01, §3.1 |
| 4 | Variants specialized on operand type, chosen at parse time (`ADDVN`, `TGETS`, `KSHORT`) | `lj_bc.h`, `lj_parse.c:845-882` | `*_VK`/`*_K` constant-operand forms, `LOAD_SMALLINT`, `GET_ITEM_K`, plus PEP 659-style runtime quickening on the same opcode families | 08 |
| 5 | Comparison consumes the following jump: one dispatch | `vm_arm64.dasc:2407-2430`; ISLT+JMP 18 instructions | `BR_CMP_VV/VK` with a signed-32 displacement word; truth-test branches `BR_TRUE/FALSE` | 06, 08 |
| 6 | Hash probe inlined in the handler, keyed by a precomputed ID, pointer-equality key compare | `vm_arm64.dasc:3223-3241` (TGETS 30 instructions incl. dispatch). It uses `GCstr.sid`, not the content hash (`lj_tab.h:41-43`) | First compact-dict probe inline for interned names, generic probe out of line; attribute/global hits skip hashing entirely via side caches | 03 |
| 7 | Negative metamethod cache (`nomm`, 1 byte) | `lj_meta.h:19-22`, `lj_obj.h:557-574` | Per-type protocol flags + type version tags; IC hit is "type version + layout" (§3.4) | 03 |
| 8 | N-ary concat (`CAT`) sized once | Measured 40.7 ns for 8-operand CAT vs 114 ns for 7 binary CATs (2.8×) | `BUILD_STRING n` for f-strings; exact-size `join` | 02 |
| 9 | Frames contiguous on one value stack; call = rebase, no allocation | `lj_frame.h:35-50` (16-byte GC64 header) | Same, with a 32/48-byte header carrying explicit `return_dst`/`resume_pc` so RETURN never decodes the caller instruction | 06 |
| 10 | Fast functions: asm fast path, one-way fallback | `lj_ff.h`, `.ffunc_*` in `vm_*.dasc` | Identity-guarded `CALL_BUILTIN` for a profiled set (`len`, `isinstance`, `type`, container methods) | 06 |
| 11 | Swappable dispatch table for hooks | `lj_dispatch.c` static/dynamic tables | Normal + traced tables; switching adds zero instructions to normal dispatch | 05 |
| 12 | Backward container barrier: re-gray the owner, don't inspect the stored value | `vm_arm64.dasc:344-351,3310-3329` | Owner-only barrier, `ldrb`+`tbnz` on a WATCH header bit; stack slots barrier-free | 04 |
| 13 | Byte-class lexer table, one reusable token buffer | `lj_char.h:11-38`, `lj_lex.c:346-364` | Same, plus Python's indentation/f-string mode stack. LuaJIT parses at 97.9 MiB/s (5.9 M lines/s) | 07 |
| 14 | Template tables (`TDUP`) and size hints from the parser | `lj_parse.c:1858-1956`, `lj_tab.c:168-210` | Size hints for list/dict/set displays; prehashed constant-key templates only where no user `__hash__`/`__eq__` can run | 03 |

## 2. What not to copy

| LuaJIT practice | Why it fails for Python | Evidence |
|---|---|---|
| Intern every string | Python strings can be huge and short-lived; global churn | 02: re-interning a 64 KiB string costs 1,239 ns |
| Sparse sampled string hash | Adversarial equal-sample strings; Python requires keyed hashing | 02: a chain is rehashed densely only past `LJ_STR_MAXCOLL`=32 weighted collisions (`lj_str.c:126,331-346`); observed switch at the 17th colliding string |
| Mixed array/hash table, boundary-search `#` | Python needs an ordered dict, an O(1)-length list, and `None` is a value | 03, `lj_tab.c:591-614,652-670` |
| Dual-number ints: i32 overflowing to double | Python ints are exact; overflow must go to bigint | 01, `lj_meta.c:203-228` |
| `%.14g` number printing | `tostring(1/3)` doesn't round-trip; Python `repr` must be shortest round-trip | 01, `lj_strfmt_num.c:624-629` |
| `lj_strscan` for float parsing | Extreme exponents are slow: `1e308` takes 35.5 µs per call | 01 |
| Platform (DWARF) unwinding for errors | A caught `error()` cost **15.4 µs** vs 5.5 ns for a call; Python raises constantly | 06, `lj_err.c:437-495,746-761` |
| General tail-call elimination | Changes Python frames and tracebacks | 06, 07 |
| `FORI/FORL` from syntax | `range` can be rebound; quicken on the actual exact-range iterator instead | 06, 08 |
| Open upvalues pointing into the stack | Use heap cells chosen by the compiler; nothing points into a growable stack | 04, 06, 07 |
| Single-pass source → bytecode | Python locality is decided by bindings anywhere in the function | 07 |
| Split negative-GC/positive-number constant array | Python constants aren't cleanly raw-number vs GC | 08 |
| Hotcount instructions in interpreter loops | 7 arm64 instructions per loop header that only feed a tracer | 05 |

## 3. Reconciled contracts

### 3.1 Value (01, amended)

`#[repr(C)] Value { payload: union { i64, f64, *mut GcHeader, u64 }, tag: u64 }`, 16 bytes, align 8, payload at offset 0. This is the baseline. The NaN-boxed signed-47 layout in 01 §4.2 is the only alternative. Switch to it only if end-to-end benchmarks show ≥10% geomean speedup, or ≥20% RSS saving with ≤3% slowdown. Every module except dispatch handlers goes through accessors, so a switch stays contained.

**Integration decision: exact builtin-ness goes in the tag.** Verified on CPython 3.15.2: `__class__` assignment raises `TypeError` for exact list → subclass, subclass → list, and int subclass → int. Among builtins, only `ModuleType` allows it (exact module ↔ module subclass both succeed). So, apart from modules, an object's exactness never changes, and the tag can carry it:

```text
tag bits 0-7  kind       (NONE=0 BOOL=1 INT=2 FLOAT=3 ELLIPSIS=4 NOTIMPL=5 UNBOUND=6 NOSELF=7; heap kinds ≥ 16)
tag bit  8    HEAP
tag bit  9    SUB        (instance of a subclass/user class with that layout family; always set for modules)
exact list    tag == HEAP|LIST                 one cmp against an immediate
list-like     (tag & ~SUB) == HEAP|LIST        family test for scanners/slow paths
int-or-bool   tag - 1 <= 1 (unsigned)          Python's bool ⊂ int in one compare
```

This puts the LuaJIT `itype` single compare on every exact-type fast path. The header `kind` byte (04 §4.1) stays as the scanner family. 04's "exact" high bit in the header is dropped: code holding only a pointer compares `ty` instead. `UNBOUND` and `NOSELF` are internal tags that never escape to Python (06, 08).

### 3.2 Object header and GC (04)

- Header: `GcHeader { ty: *mut PyType, gc: u8, kind: u8, layout: u16, aux: u32 }`, 16 bytes. This replaces the placeholder headers in 02 (`allocation_bytes` moves to arena/large-object metadata, as 02 allowed) and 03.
- Collector: pure tracing, **nonmoving**. 08 §3.3's "objects can move" is superseded. `id()` is the address.
- Allocation: size-class arenas with side mark bitmaps (from the unshipped LuaJIT 3.0 design, not 2.1's dlmalloc).
- Generations: young collection promotes survivors in place; incremental major with a final root remark; while a major cycle runs, allocation goes straight to old.
- Barriers: owner-only, one WATCH-bit check; stack writes are barrier-free; captured variables use heap cells.
- Roots: precise tag-based scanning of initialized frame slots; nothing conservative on the native stack.
- User-visible difference from CPython: files and sockets are not closed when they go out of scope. `with`/`close()` is the contract, as on PyPy. Finalizers and weakref callbacks run deferred, at safe points (04 §4.6).

### 3.3 Bytecode and dispatch (05 + 08)

- Words: host-endian `u32`, `OP|A|C|B` / `OP|A|D`, signed displacements. Each opcode has a fixed number of payload `X` words; there is no length-decode table on the hot path.
- **WIDE: conflict resolved in favour of 05.** 08 proposed having WIDE re-dispatch into normal handlers with predecoded operands in registers. That clashes with handlers that decode fields from the instruction word. Instead, WIDE runs the operation's full semantic body through the `vm_slow` bridge with u32 operands. 08's census justifies this: only 6 of 97,271 stdlib code objects (0.006%) need WIDE for attribute sites under per-kind namespaces, and 1 needs more than 256 registers.
- Handler signature: `(pc, base, kbase, dispatch, thread)`, measured by 05. **To measure:** a sixth `ins: u32` argument, so the next handler doesn't reload `pc[-1]` on its critical path. LuaJIT keeps `INS`, `RA` and `RC` in registers. Check where preserve-none places a sixth argument on both ISAs before adopting it.
- Slow-path bridge: `extern "C" fn vm_slow(thread, request) -> status`. Indices only, never stack pointers. Callers publish `fault_pc`/`next_pc` and reload state afterwards. Measured lower bound: 13 instructions on arm64, 19 on x86-64.
- Panics: `panic=abort` in the fast runtime. Python exceptions are status returns, never Rust unwinding.
- Stable fallback: the `match` backend is kept as a correctness oracle and for when nightly features break. Both backends must pass the same differential tests.

### 3.4 Inline caches (03 + 08, amended)

- Placement: side caches in five per-kind namespaces (attr, global, call, item, iter), each indexed by an explicit operand. The semantic name lives in each cache record's immutable `aux_index`, so `LOAD_ATTR A,B,C` and `LOAD_GLOBAL A,D` are one word.
- **Record size: per-namespace, not 08's uniform 32 bytes.** The attribute record needs `type_version`, the layout, a slot offset and a 16-byte `class_value`.
- **Pointers: caches may hold raw object pointers.** With a nonmoving GC, caches are traced as strong roots of the code-runtime object and cleared on invalidation. This replaces 08's "never a raw GC pointer" rule.
- **Attribute guard: cut from 4 checks to 2.** 03's sketch guarded the type pointer, type epoch, a global protocol epoch, and the layout.
  - Type versions should be globally unique u32 values, as CPython's `tp_version_tag` is, so one version compare replaces the pointer + epoch pair.
  - Specialize instance-slot loads only when the MRO lookup finds nothing, or finds an object of an immutable type. Then no descriptor reclassification can happen without bumping the receiver's version, so the global protocol epoch drops off the hot path.
  - For user-defined descriptor classes, store and guard that class's version as well, as 03's `descriptor_type_epoch` field already does.
  - Hit path: tag check → load `ty` → version compare → layout compare → `ldp` the slot → Missing check → `stp`. Roughly 14 instructions before dispatch, against LuaJIT's TGETS at 30 including dispatch.
- Global caches guard dict identity + keys version, then reload the live value (03 §4.7, CPython `LOAD_GLOBAL_*`). Values are never cached.

### 3.5 Frames, calls, exceptions, generators (06)

- Frame header: callable at `BASE-2`, raw metadata at `BASE-1`, plus a link prefix holding `caller_base`, `resume_pc`, `return_dst` and flags. 32 bytes with 8-byte Values, 48 with 16-byte; the walker never scans metadata as Values.
- Calls: exact positional arity, guarded by function version, takes a fast path where argument slots become locals. The full binder is the cold fallback. `LOAD_METHOD` produces `(callable, receiver | NOSELF)` with no bound-method allocation.
- Exceptions: 08's 24-byte `ExceptionEntry` table, looked up by `origin_pc`. Raising is a VM-local error edge; protected regions cost nothing on the success path.
- Missing values: internal `Found/Missing/Error` and `Yield/Done/Error` results, so `dict.get`, `getattr(x, n, d)`, `hasattr` and builtin-iterator exhaustion skip exception objects where semantics allow.
- Generators: one heap-owned frame each, with no per-generator stack. Synchronous calls from a generator run on the thread's frame buffer.

### 3.6 Strings (02, amended)

- Layout: flat strings with header + inline payload in canonical latin1/UCS-2/UCS-4 width, a zero-unit terminator, and a cached hash where -1 means unknown.
- Interning: compiler names, attribute and global operands, and `sys.intern` only, through a weak canonical table.
- **Hash: SipHash-1-3, not 02's 2-4.** CPython has used `siphash13` since 3.11 (`sys.hash_info.algorithm` on 3.15.2). It's keyed, computed lazily and cached. 02's validation plan still decides whether the cost is acceptable.
- Concatenation: `BUILD_STRING` and `join` size exactly once. `s += x` loops are treated as a separate problem; we don't promise linear time.

### 3.7 Front end (07)

The pipeline is decode → lexer with modes → arena AST → future/symtable pass → bounded constant folding → ExpDesc register codegen with block-ID fixups → checked assembly → verifier (08). Cells are decided by the compiler. Disk caches hold canonical bytecode only, with no quickened state.

## 4. Measurements collected

| Measurement | Result | Report |
|---|---|---|
| 5-opcode dispatch loop: `match` / preserve-none threaded / hand asm | 0.635 / 0.310 / 0.311 ns/op | 05 |
| LuaJIT arm64 executed instructions: MOV / ADDVV (int) / TGETS hit / ISLT+JMP / CALL / RET1 | 8 / 18 / 30 / 18 / 17 / 25 | 05 |
| Slow-path publish + C call + reload, success path | 13 instructions (arm64), 19 (x86-64) | 05 |
| 10M-value scan, raw: 8 B vs 16 B | 0.900 vs 1.774 ms (1.97×) | 01 |
| 10M-value checked int sum: 8 B vs 16 B | 3.469 vs 3.385 ms (noise overlaps) | 01 |
| LuaJIT `tonumber`: `"123"` / `"1e308"` | 11 ns / 35.5 µs per call | 01 |
| LuaJIT call / successful pcall / caught error / resume+yield | 5.51 / 8.34 / 15,378 / 16.9 ns | 06 |
| 8-operand CAT vs 7 binary CATs | 40.7 vs 114 ns | 02 |
| `s = s..chunk` per op at 1k / 16k iterations | 455 / 8,637 ns (quadratic) | 02 |
| LuaJIT parse + compile throughput | 97.9 MiB/s, 5.92 M lines/s | 07 |
| Stdlib census: attr sites per code object p50/p99/max | 2 / 39 / 395 | 08 |
| Code objects needing WIDE (attr sites): unified vs per-kind namespaces | 80 vs 6 of 97,271 | 08 |
| LuaJIT 200k temp tables, auto GC vs GC stopped (median) | 4.67 vs 2.88 ms | 04 |

## 5. Build order and gates

1. **Value, header, arena allocator, stop-the-world precise GC.** Gate: property tests over every tag, Miri on the Rust-only pointer paths, GC-at-every-allocation stress.
2. **Front end to canonical bytecode + verifier.** Gate: differential bytecode-semantics tests against CPython 3.12+; parse throughput tracked against LuaJIT's 97.9 MiB/s.
3. **`match` backend**, including frames, calls, exception tables and generators. This is the semantic oracle.
4. **Threaded backend** (`become` + preserve-none). Gate: reproduce ≈2× on the dispatch microbenchmark, identical results to (3) on the full test suite, and inspected codegen for the hottest handlers on both ISAs.
5. **Side caches + quickening**: attr, global, call, iter. Gate: per-site hit rates and benchmark deltas with caches off vs on.
6. **Generational + incremental GC with the WATCH barrier.** Gate: barrier-stress tests; pause-time distributions.
7. **Compact dict, shared-key attributes, `BUILD_STRING`, numeric fast paths.** Each gated by the micro-benchmarks listed in its report's §6.
8. **8-byte NaN-box experiment** against the §3.1 switch gate.

## 6. Decisions that need the user

- **Nightly Rust.** The recommended backend depends on `explicit_tail_calls` and `rust_preserve_none_cc`. Both compile and run on the installed nightly; a 100 M-deep mutual `become` chain ran without stack growth. The stable fallback costs ~2× on dispatch-bound code, or build-time asm.
- **Finalization.** No prompt close on scope exit (PyPy semantics). Matching CPython here would require reference counting.
- **Threading.** 04 and 08 assume one mutator per interpreter (GIL-like). Free-threading would change barriers, cache publication and quickening.
- **Value width.** 16 bytes, unless the gate in §3.1 says otherwise.

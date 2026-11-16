# 05 — Interpreter loop and dispatch mechanics

## 1. TL;DR

Ranked for the proposed Python interpreter, not for a Lua clone:

1. **Guaranteed tail-threaded Rust handlers, with `extern "rust-preserve-none"`** → primary recommendation: remove the shared decode/control-flow bottleneck while retaining Rust implementations → two nightly-only features and compiler-codegen dependence. On this Apple M4 Max, the measured five-opcode loop took **0.310404 ns/op**, versus **0.634821 ns/op** for the optimized `match` implementation: 2.05× throughput in this deliberately dispatch-dominated workload, not a predicted Python speedup.
2. **Pass PC/BASE/KBASE/DISPATCH as separate scalar handler arguments** → keep live state in registers instead of a context-pointer load chain → one exact handler signature, a verified target-specific lowering, and explicit reload rules after helpers. The tested preserve-none ABI placed its first five arguments in ARM64 x20–x24; on x86-64 its first four used r12–r15 and its fifth used rdi.
3. **Normal/hooked dispatch tables and owner-thread pointer switching** → no hook-enabled test in every ordinary handler → table lifetime/ownership protocol and dedicated hook redispatch. An unused hook facility adds **zero instructions per ordinary dispatch** beyond the normal opcode/table-load/branch sequence; an asynchronously polled table pointer would not be free.
4. **Out-of-line, typed slow-path bridges with explicit status returns** → hot handlers stay small; Python exceptions do not unwind native interpreter frames → publish exact roots and logical PC, then reload any relocatable state. ARM64 preserve-none state in x20–x24 survives ordinary C calls; register survival does not imply pointer validity after allocation/reentry.
5. **Specialize decoding at handler boundaries** → avoid unpacking unused B/C fields and expose independent load/decode work → fixed bytecode contract plus a separate WIDE decoder. LuaJIT's ARM64 footer is six real instructions; our extra payloads and precise fault-PC contract must not accidentally turn every footer into a generic decoder.
6. **Keep an optimized `match` backend as the stable reference and emergency backend** → portable correctness oracle and resilience to nightly feature removal → measured synthetic throughput loss of roughly 2× here; the loss with substantial Python operations is unknown. Removing `become` and trusting ordinary recursion is not an acceptable fallback.
7. **Build-time generated assembly, not runtime assembly, if real handlers justify it** → exact register allocation and footer placement without LLVM tail merging → two ISA implementations, unwind/CFI/PAC/BTI integration, and a generator. Hand assembly measured **0.310503 ns/op**, indistinguishable at this experiment's resolution from threaded Rust: no current evidence to pay that maintenance cost first.
8. **Reserve loop/call observability hooks, but omit JIT hotcounts initially** → later tiering without reformatting the interpreter → small metadata contract now; counters can be selected through alternate table entries later. LuaJIT's counters feed tracing and cost seven ARM64 instructions at a counted loop header, so they are not an interpreter-first free win (`vm_arm64.dasc:321-338`, `lj_vm.S:842-857`).

**Scope and evidence.** LuaJIT references below are relative to `LuaJIT-2.1/src/`, except explicitly named `LuaJIT-2.1/dynasm/` files. All opcode counts are for the supplied, already-built ARM64 VM. Runtime timings are my own standalone micro-interpreter measurements. Proposed interpreter layouts/algorithms are **uncompiled sketches**, unless explicitly identified as compiled probes. No LuaJIT source was modified and no proposed Python interpreter was built.

## 2. How LuaJIT does it

### 2.1 Register machine with a private interpreter ABI

LuaJIT fixes its VM register roles in the assembly source, rather than hoping that a C compiler keeps an aggregate context resident. The mappings below are direct declarations, not inferred from register names (`vm_arm64.dasc:18-78`, `vm_x64.dasc:15-80`).

| Role | ARM64 | x86-64 SysV / POSIX | Consequence |
|---|---|---|---|
| BASE | x19 | rdx | ARM64 callee-saved; x64 deliberately caller-clobbered and refetched |
| KBASE | x20 | r15 | Constants reachable without repeatedly traversing the current function |
| PC | x21 | rbx | Points to the next instruction after fetch |
| Global / dispatch anchor | x22 = global_State | r14 = dispatch table | Related fields use constant displacements |
| Current Lua state | x23 | native-frame SAVE_L / temporary register | ARM64 avoids repeated state-pointer fetches |
| Cached numeric tags | x24, x25; nil x26 | synthesized/tested through temporaries | Trade register capacity for cheaper common type tests |
| RA | x27 | rcx | Decoded A; caller-save on x64 |
| RB | x17 | rbp | B decoded only by handlers needing it |
| RC / RD | x28 | rax | Combined D initially; split or masked when needed |
| Raw instruction | x16 | initially eax | Retained on ARM64 for later B decode |

ARM64 x18 is explicitly forbidden because platforms reserve it. x29 remains the frame pointer. LuaJIT saves the native callee-saved integer and floating-point registers once at VM entry, using a 208-byte native frame, instead of making each opcode a platform-ABI function (`vm_arm64.dasc:18-25,106-179`).

Windows x64 is a separate mapping: KBASE=rdi, PC=rsi, DISPATCH=rbx, reflecting that platform's nonvolatile-register set; the SysV mapping must not be copied into a Windows trampoline (`vm_x64.dasc:22-35,104-195`).

This is valuable for short Python handlers too: BASE → frame slot and KBASE → constant become one address dependency each. A context-pointer design instead risks loading the context field before loading the operand. Whether LLVM actually introduces those loads must be checked in generated code, not assumed.

### 2.2 Six-instruction dispatch, replicated at handler tails

ARM64's normal footer is exactly this source macro (`vm_arm64.dasc:223-254`):

```asm
ldr  w16, [x21], #4                 // instruction + advance PC
add  x9, x22, w16, uxtb #3          // opcode * sizeof(handler)
ubfx x27, x16, #8, #8               // A; independent of handler-table load
ldr  x8, [x9, #GG_G2DISP]            // selected handler
ubfx x28, x16, #16, #16             // D = B:C; B/C split deferred
br   x8
```

The built VM really contains those six instructions; for example, `_lj_BC_MOV` is two slot-copy instructions followed by this footer (`lj_vm.S:192-194`). In this build, GG_G2DISP is 0xf98. The `ldr` of the instruction, index formation, handler load, and branch are the principal dispatch dependency chain. A/D extraction is interleaved with it; the source's ragged indentation intentionally depicts dependencies (`vm_arm64.dasc:13-14,230-237`).

The x64 footer uses eax/ah/al to exploit the byte layout: load instruction, zero-extend A from ah and opcode from al, advance PC, shift D down, and indirect jump (`vm_x64.dasc:223-244`). It also consists of six instructions, but an x64 memory-indirect `jmp` combines table access and control transfer in one architectural instruction. Instruction counts alone therefore do not compare ISA throughput.

The choice is **replicated dispatch**, not one shared dispatcher: every `ins_next` expansion gets its own indirect-branch site. Both source files retain an inactive common-dispatch alternative and explicitly identify its I-cache versus branch-predictability tradeoff (`vm_arm64.dasc:240-254`, `vm_x64.dasc:246-263`). Separate branch PCs can expose predecessor-opcode context to the predictor; a shared branch mixes successors of all opcodes. Modern hardware may use longer history, so this is a mechanism, not a portable percentage guarantee.

Do not repeat LuaJIT's old Core2/P4 slowdown comment as an Apple Silicon result. Those numbers are historical source comments, not measurements performed here (`vm_x64.dasc:253-255`).

There is **no explicit software-prefetch instruction in these normal footer macros**. Their useful early work is instruction loading and operand decoding interleaved with the dispatch-table dependency chain. Do not misdescribe this as a universal one-bytecode-ahead prefetch pipeline (`vm_arm64.dasc:230-237`, `vm_x64.dasc:235-242`).

Handler bodies frequently need only a fragment of the full decode. MOV uses RA and D directly; ADDVV extracts B from the retained instruction and masks C; KSHORT sign-extends D. This avoids paying ABC decode for every AD instruction (`vm_arm64.dasc:2681-2686,2754-2765,2967-2973`).

### 2.3 The generated ARM64 handlers, not just macro counts

I counted each `.long` machine word between handler symbols in the supplied `lj_vm.S`, and disassembled the existing `lj_vm.o` with `/usr/bin/objdump`. ARM64 has fixed four-byte instructions. These counts exclude the footer that dispatched **into** the named handler, and include its outgoing dispatch where present. Static span means all words under that symbol, including alternate paths; dynamic path means one specifically stated execution path.

| Handler | Static words / bytes | Executed common path | Qualification / evidence |
|---|---:|---:|---|
| MOV | 8 / 32 | 8 | 2 copy + 6 dispatch; `lj_vm.S:192-194` |
| KSHORT | 9 / 36 | 9 | sign extend + tag add + store + 6; `lj_vm.S:423-426` |
| ADDVV | 27 / 108 | 18 | two tagged ints, no overflow; `lj_vm.S:334-341` |
| TGETS | 37 / 148 | 30 | table type, first hash node matches, non-nil result; `lj_vm.S:567-577` |
| ISLT + following JMP | 32 / 128 | 18 | two ints; comparison handler consumes JMP; `lj_vm.S:11-19` |
| standalone JMP | 8 / 32 | 8 | target computation + dispatch; `lj_vm.S:913-915` |
| FORL prefix only | 7 / 28 | 7 | hotcounter non-underflow; falls through, no footer; `lj_vm.S:842-844` |
| IFORL | 35 / 140 | 21 | positive integer step, no overflow; `lj_vm.S:848-857` |
| FORL + IFORL | 42 / 168 | 28 | counted positive-integer loop, no underflow; same spans |
| CALL | 17 / 68 | 17 | callable is function; stops at callee-header dispatch; `lj_vm.S:681-686` |
| RET1 | 28 / 112 | 25 | ordinary Lua caller, no extra nil results required; `lj_vm.S:804-811` |

CALL's count does not include FUNCF argument/frame setup, and RET1 does not include a return to a native caller. They are not total Python call/return cost estimates. Source contracts distinguish the call-header dispatch from normal dispatch (`vm_arm64.dasc:258-275,3508-3523,3816-3850`).

Here is ADDVV's executed integer path, decoded from generated words; omitted alternate words are still included in the static table above (`lj_vm.S:334-341`, source `vm_arm64.dasc:2816-2844,2859-2861`):

```asm
ubfx x17, x16, #24, #8
and  x28, x28, #255
ldr  x0, [x19, x17, lsl #3]
ldr  x1, [x19, x28, lsl #3]
cmp  x25, x0, lsr #32
b.ne fp_or_meta
cmp  x25, x1, lsr #32
b.ne fp_or_meta
adds w0, w0, w1
b.vs vmeta_arith_vv
add  x0, x0, x24
str  x0, [x19, x27, lsl #3]
// six-instruction ins_NEXT
```

For ISLT+JMP, the comparison handler reads the **following JMP's D**, advances over it, computes its biased target, and selects PC using condition flags. There is one dispatch, not a dispatch to a separate JMP handler (`vm_arm64.dasc:2407-2430`). Thus a raw-bytecode ns/op denominator that counts two logical encoded words can exaggerate dispatch efficiency; this report's benchmark uses five actually dispatched opcodes per iteration.

The first-hit TGETS path includes cached hash/ID loads, pointer-key comparison, nil detection, a slot store, and six dispatch instructions. Its 30 versus MOV's 8 shows why dispatch-only speedups shrink once meaningful object work dominates (`vm_arm64.dasc:3219-3253`, `lj_vm.S:567-577`). This report does not import Lua's table fast path into Python; that belongs to slice 03.

Counting/disassembly commands, with no rebuild:

```sh
objdump --macho --disassemble --no-show-raw-insn \
  LuaJIT-2.1/src/lj_vm.o > /tmp/dispatch-scratch/luajit-disasm.txt
# Python: for each '_lj_BC_NAME:' through next symbol, count comma-separated
# words on .long lines. Dynamic counts follow the disassembled branch path.
```

### 2.4 One nearby allocation, two dispatch tables

The real allocation layout is (`lj_dispatch.h:73-139`):

```c
typedef uint16_t HotCount;
typedef struct GG_State {
  lua_State L;
  global_State g;
  // target-specific padding/GOT on some other architectures
  jit_State J;                     // when LJ_HASJIT
  HotCount hotcount[64];            // when LJ_HASJIT
  ASMFunction dispatch[GG_LEN_DDISP + GG_LEN_SDISP];
  BCIns bcff[57];
} GG_State;
```

The pointer type is `typedef void (*ASMFunction)(void)` (`lj_obj.h:157`); this is an address carrier, not evidence that jumping between handlers obeys the C function ABI. `GG_LEN_DDISP = BC__MAX + 57`; the static table has BC_FUNCF entries, not a complete second copy of all call-header/fast-function entries (`lj_dispatch.h:87-92`).

A standalone C layout probe, compiled against these headers, printed the following host configuration. These are **measured layouts**, not stable external ABI promises:

```text
LJ_GC64=1  sizeof(TValue)=8  sizeof(lua_State)=96
sizeof(global_State)=744  sizeof(jit_State)=3120  sizeof(GG_State)=6376
offsetof(GG_State): L=0 g=96 J=840 hotcount=3960 dispatch=4088 bcff=6144
dynamic entries=161  static entries=96
lua_State: base=32 top=40 cframe=80 glref=16
global_State: hookmask=145 vmstate=184
```

Command: `clang -O2 -I LuaJIT-2.1/src /tmp/dispatch-scratch/layout.c -o /tmp/dispatch-scratch/layout && /tmp/dispatch-scratch/layout`, where the probe printed `sizeof`/`offsetof` for the fields above. Struct definitions are `lj_obj.h:635-666,692-708`; GG offsets are defined through `offsetof`, not handwritten numbers (`lj_dispatch.h:119-136`). The measured dispatch-minus-global offset, 4088−96=3992=0xf98, matches the generated ARM64 footer.

This locality saves register/address-formation work, not a magical guarantee that all global state fits one cache line. The measured GG_State is 6376 bytes. ARM64 anchors x22 at global_State and uses a positive displacement to dispatch; x64 anchors r14 at dispatch and uses relative offsets back to g/J/hotcounts (`vm_arm64.dasc:34,230-236`, `vm_x64.dasc:321-345`).

`lj_dispatch_init` initializes normal and static instruction entries from generated code offsets, initializes call/fast-function entries, and replaces selected JIT-counting handlers with their noncounting variants while JIT is off (`lj_dispatch.c:60-82`). The static table is a redispatch target, **not completely immutable**: counting loop entries inside it are themselves updated with mode changes (`lj_dispatch.c:129-151`).

`lj_dispatch_update` derives a mode from JIT state, recording, profiling and hook masks. Instruction hooks can replace every dynamic instruction entry with a shared hook/recording trampoline; return/call hooks override their respective subsets. Turning instruction interception off copies the static instruction table back to the dynamic table (`lj_dispatch.c:98-213`). The normal footer pays no mode-test branch.

The ARM64 hook bridge publishes BASE, calls `lj_dispatch_ins(L, PC)`, reloads BASE, reloads the current instruction at PC−4, decodes it, then jumps through the **static** table to execute it exactly once. Its saved PC has a special previous-PC contract for line-hook accounting (`vm_arm64.dasc:1882-1914`). Profiling similarly calls out and redispatches after clearing the profiling hook (`vm_arm64.dasc:2011-2022`). A naive hooked handler that jumps back through the same hooked dynamic entry would recurse forever.

### 2.5 Hotcounts are a tracing hook, not the interpreter loop itself

There are 64 hashed 16-bit counters. The hash is `(pc >> 2) & 63`; loops decrement by 2, calls by 1; starting values derive from the hotloop parameter (`lj_dispatch.h:73-85,138-141`, `lj_dispatch.c:85-95`). ARM64 forms the byte offset as `(PC >> 1) & 126`, performs a halfword load/sub/store, and branches on unsigned underflow (`vm_arm64.dasc:321-338`).

Collisions are deliberately tolerated: this is a compact sampling/trigger structure, not exact per-loop instrumentation. Underflow publishes PC, BASE and top and calls `lj_trace_hot`; it does not itself execute compiled code (`vm_arm64.dasc:1916-1931`). Table selection removes counting when the JIT is off or recording (`lj_dispatch.c:129-151`). Keep the structural hook, not compulsory counters, for our interpreter-first implementation.

### 2.6 Slow paths: register preservation and root publication are different

LuaJIT's ARM64 arithmetic bridge performs the following state preparation before a normal C call (`vm_arm64.dasc:883-906`):

```asm
add x2, x19, x17, lsl #3          // rb address
add x3, x19, x28, lsl #3          // rc address
uxtb w4, w16                     // opcode
add x1, x19, x27, lsl #3          // destination
str x19, [x23, #32]              // L->base in this build
mov x0, x23                     // L
str x21, [sp, #8]                // SAVE_PC in the native C frame
bl  lj_meta_arith
cbz x0, cont_nop                 // done, otherwise arrange metamethod call
```

**Correction to a common shorthand:** BASE is stored in L, but this SAVE_PC is stored in the VM's **native C frame**, not a `lua_State.savedpc` member. The ARM64 frame declaration puts SAVE_PC at sp+8; lua_State has cframe but no savedpc field (`vm_arm64.dasc:106-123`, `lj_obj.h:692-708`).

ARM64 BASE/KBASE/PC/GL/L and RA/RC are all in C nonvolatile registers. A C call preserves their bits without explicit per-value spills. This particular arithmetic bridge does not blindly reload BASE after every call; different bridges follow the helper's mutation contract. CAT and hook bridges explicitly reload L->base, and VARG's stack-growth path rebases live addresses using saved deltas (`vm_arm64.dasc:2884-2897,1900-1909,3738-3751`).

On x64, BASE=rdx is volatile. The arithmetic bridge saves L in nonvolatile rbp, publishes L->base and SAVE_PC, calls `lj_meta_arith`, then reloads BASE from L->base. It dispatches directly on completion or constructs the metamethod continuation (`vm_x64.dasc:1032-1072`). Thus LuaJIT does not use a universal “spill all state / restore all state” helper ABI.

For Python we should be stricter: helpers may allocate, move the value stack, mutate execution state, or enter Python. Even a bit-preserved x19 cannot remain a valid BASE after stack relocation. Root publication, pointer invalidation and reload requirements belong in the helper contract, separately from platform calling-convention preservation.

### 2.7 DynASM generates this VM at build time

LuaJIT's interpreter is not runtime-assembled afresh for each process. The build invokes DynASM on the selected `vm_*.dasc`, producing `host/buildvm_arch.h`; host/buildvm then emits the VM assembly/object and generated bytecode offsets (`Makefile:403-451,488-489,675-696`). Its JIT's runtime assembler is a different concern.

Typed assembly operands are connected to C layout through DynASM `.type`: the ARM64 backend emits macros such as `#define Dt1(_V) (int)(ptrdiff_t)&(((lua_State *)0)_V)` and `Dt2` for global_State (`host/buildvm_arch.h:6295-6335`; generator `LuaJIT-2.1/dynasm/dasm_arm64.lua:1160-1185`). A `.dasc` `L->base` operand becomes a C-computed offset fed into `dasm_put`, rather than a duplicated assembly integer.

Host/buildvm selects the architecture encoder, initializes action lists, calls `build_backend`, links labels, encodes into a byte buffer, collects per-opcode offsets and symbols, and emits assembly (`host/buildvm.c:40-75,175-244`). The generated backend iterates through BC__MAX handlers (`host/buildvm_arch.h:11042-11058`). Encoder put/link/encode passes are `LuaJIT-2.1/dynasm/dasm_arm64.h:218,347,414`.

The ARM64 textual `lj_vm.S` mostly contains `.long` instruction words because buildvm already encoded them; it retains symbols and relocation/unwind material for the system assembler/linker. The emitter writes four instruction words per source line (`host/buildvm_asm.c:92-107,240-282`). Read `.dasc` for intent, generated words/disassembly for actual instruction count, and buildvm for ABI metadata. All three matter.

## 3. Python semantic gaps

* **Python's operation cost distribution is wider.** Arbitrary-precision integers, rich comparisons, descriptors and user-defined arithmetic frequently require substantial slow work. A 2× improvement on an increment-only dispatch loop does not make these operations 2× faster. Conversely, local loads/stores, small-int operations and loop dispatch still leave valuable dispatch-dominated regions. This is a workload inference, not a claim about CPython/PyPy internals.
* **Full i64 versus LuaJIT's int32 fast arithmetic.** The shown ADDVV uses `adds w0`, tags the result and leaves overflow to a fallback (`vm_arm64.dasc:2816-2844`). Our small-int semantics require checked full-width addition and bigint promotion; no overflow-to-float shortcut. Separate bool tags must survive fast-path checks even though bool participates in Python numeric protocols.
* **Values may be 8 or 16 bytes.** LuaJIT's current generated slot addressing scales by three (`lj_vm.S:192-194`). An 8-byte value needs one load/store for MOV. A 16-byte payload+tag value needs two words each; ARM64 can use LDP/STP after address formation, but register-offset LDP/STP is not the same addressing form as LuaJIT's scaled LDR/STR. Decode/dispatch remains the same size; slot addressing, arithmetic guards, cache footprint and register pressure do not.
* **Frequent exceptions are not Rust panics.** StopIteration, missing attributes and failed dictionary probes must use status/continuation protocols. Native unwinding per Python exception would defeat the bounded interpreter-frame design, and cannot safely cross arbitrary handwritten asm without correct unwind metadata.
* **Precise tracebacks require the logical instruction start.** The agreed bytecode uses optional WIDE prefixes and opcode-specific raw payload words. PC after fetch is not always `fault_pc + 4`; hook/error attribution must include WIDE's start and skip payloads. LuaJIT's common `PC-4` redispatch recipe must not be copied unchanged (`vm_arm64.dasc:1903-1909`).
* **Hooks can mutate program state.** A debugger/profile callback can execute Python, raise, change tracing configuration, or cause stack/GC movement. We must preserve the original logical instruction and reload mutable execution pointers before executing it. A hook-active recursion guard must not accidentally suppress normal exception semantics.
* **Coroutines/generators require heap-persistent state.** Pinned registers are a cache of a resumable frame, never the authoritative suspended representation. Tail-threading native handler calls does not implement generator suspension by itself.
* **No C-API compatibility gives extra room.** We can choose one explicit status-returning slow ABI, side-cache ownership, precise root publication and nonrecursive Python-to-Python calls instead of matching another implementation's native frame conventions. This is a design opportunity, not an assertion about another VM's internals.

## 4. Proposed design for our Rust interpreter

### 4.1 Alternatives, ranked after measurement

| Option | State residency and control | Recommendation |
|---|---|---|
| (b) `become` + preserve-none handlers | Scalar ABI arguments remain assigned across identical-signature tail jumps; compiler handles ordinary helper calls | **Primary fast backend**; pin tested nightly and audit focused codegen on upgrades |
| (a) `match` loop | LLVM may keep scalar locals, but chooses branch tree/jump table and may merge tails | **Required stable reference/fallback**, not presumed fast or presumed slow on all workloads |
| (e) build.rs-generated assembly | Exact private ABI, replicated footers and emitted layout constants | Second fast backend only if real benchmarks expose a material Rust-codegen gap |
| (c) handwritten `global_asm!` / naked functions | Same exact private ABI, manually maintained ISA code | Good prototype and narrow stubs; avoid handwritten duplication of the entire opcode set |
| (d) runtime assembly via dynasm-rs | Same machine code can be generated, with process-time relocation | Not justified for a fixed interpreter; reserve for a later JIT or runtime specialization need |

A safe slice-indexed `match` loop can add bytecode/slot bounds checks when the compiler cannot prove index validity. A verified-code backend can use raw pointers/unchecked slots in a narrow unsafe core; our measured match backend already did so, so its deficit is **not** a slice-bounds-check artifact. A match can lower to a branch tree, one jump table, or duplicated dispatches; do not claim all match loops have one indirect branch. The measured six-arm match lowered to a branch tree.

LLVM may merge identical handler suffixes or otherwise change branch-site structure. Function-per-handler + explicit tail calls constrains stack behavior, not permanent code identity or exact scheduling. Identical-code folding/linker settings and target CFI can also change the footprint. Treat codegen inspection and a small dispatch benchmark as compiler-upgrade acceptance criteria, not an assumption frozen in source.

For build-time assembly, use Rust `offset_of!`/`size_of` constants in `global_asm!` operands where practical; have build.rs generate ISA text and opcode lists, not execute a host binary and mistake host offsets for a cross target's layout. A dedicated shared `#[repr(C)]` ABI module should define the authoritative fields. Neither runtime nor build-time generation inherently improves the dispatch mechanism over the measured threaded code.

Runtime assembly also needs executable-memory allocation, write/execute transitions, instruction-cache coherency and code-pointer validation. Apple deployment restrictions are a platform-integration risk to investigate, not a measured claim here. Ahead-of-time assembly needs no executable-memory allocator for the interpreter.

### 4.2 Feature and guarantee verification, including debug and x86-64

Actual compiler: `rustc 1.102.0-nightly (f5cedb83a 2026-11-07)`, host aarch64-apple-darwin, LLVM 23.1.5. The active dated toolchain is nightly-2026-11-08. Both required features are **nightly-only**:

```rust
#![feature(explicit_tail_calls, rust_preserve_none_cc)]
#![allow(incomplete_features)]
type Handler = unsafe extern "rust-preserve-none" fn(
    *const u32, *mut Value, *const Value, *const HandlerEntry, *mut Thread
) -> u64;
```

The spelling `extern "preserve_none"` was rejected as an invalid ABI; `extern "rust-preserve-none"` without its feature gate produced E0658. The feature-gated spelling compiled and ran. `extern "tail"` also exists behind `rust_tail_cc`; I measured it, but it gave no material optimized leaf-handler advantage here. Official feature entries: [explicit_tail_calls](https://doc.rust-lang.org/nightly/unstable-book/language-features/explicit-tail-calls.html), [rust_preserve_none_cc](https://doc.rust-lang.org/nightly/unstable-book/language-features/rust-preserve-none-cc.html).

The installed source `$(rustc --print sysroot)/lib/rustlib/src/rust/library/core/src/keyword_docs.rs:1278-1380` documents bounded stack growth, matching caller/callee ABI/signature/return, no varargs, and restrictions around closures and track_caller. `become` is a **required tail call**, not an optimization hint dependent on `-O`. A mismatched-signature probe failed compilation with `error: mismatched signatures`, rather than silently becoming a recursive ordinary call. Supported-target restrictions/compiler bugs remain nightly risks; this is not a universal guarantee that any signature on any target compiles.

Compiled `-C opt-level=0` ARM64 and x86-64-unknown-linux-gnu leaf probes both ended in an indirect jump with no recursive call. The full unoptimized micro-interpreter completed nine rounds of 1,000,001-op runs per backend with identical checksums on the host. A requested low stack limit was rejected by macOS with `Invalid argument` before launch; the successful run used the normal process stack, so it is not evidence for that rejected limit.

Exact compiled preserve-none leaf source was the following, using five scalar arguments and raw verified bytecode pointers:

```rust
unsafe extern "rust-preserve-none" fn inc(
    pc: *const u32, n: u64, a: u64, t: *const (), s: *const u32
) -> u64 {
    let a = a.wrapping_add(1);
    let op = unsafe { pc.read() };
    let f = unsafe { (t as *const H).add(op as usize).read() };
    unsafe { become f(pc.add(1), n, a, t, s) }
}
```

Observed optimized code (ARM64 from the benchmark; x86 from the separate cross-compile):

```asm
// aarch64-apple-darwin: pc=x20 n=x21 a=x22 table=x23 start=x24
add x22, x22, #1
ldr w8, [x20], #4
ldr x0, [x23, x8, lsl #3]
br  x0

# x86_64-unknown-linux-gnu: pc=r12 n=r13 a=r14 table=r15 start=rdi
movq %r15, %rax
incq %r14
movl (%r12), %ecx
addq $4, %r12
jmpq *(%rax,%rcx,8)
```

Cross-compile command: `rustc -O -C panic=abort --edition=2024 --crate-type=lib --emit=asm --target x86_64-unknown-linux-gnu /tmp/dispatch-scratch/leaf.rs -o /tmp/dispatch-scratch/leaf-x86.s`. Removing `-O` and adding `-C opt-level=0` produced a five-instruction x86 handler ending in `jmpq *%rax`; native ARM64 debug produced five instructions ending in `br x0`. x86 output was not executed on this ARM64 host.

**Stack traces and panic policy.** Replaced tail callers are absent from native backtraces; Python frames/tracebacks must come from VM metadata. An actual `panic=unwind` probe with a preserve-none handler tail-calling a panicking preserve-none handler was caught by an outer `catch_unwind`; its symbolized backtrace contained the panicking handler but not the replaced tail caller. Therefore do not claim this ABI intrinsically disables unwinding. Locals are dropped before the tail transfer, as documented in the installed keyword docs.

Production design: Python exceptions return explicit status; interpreter panics are bugs. Prefer `panic=abort` for the fast runtime unless an embedding boundary deliberately catches panics outside the pure-Rust interpreter. Never let a panic cross an asm/private-ABI bridge without a fully designed unwind path. Ordinary `extern "C"` boundaries are non-unwinding boundaries; see the [Rust unwinding reference](https://doc.rust-lang.org/reference/items/functions.html#unwinding). A Rust helper body may be written in Rust, but assembly calls its `extern "C"` trampoline, not the unspecified Rust ABI.

If either nightly feature is renamed/removed, the nightly backend must fail its feature probe/build rather than silently emit ordinary recursive calls. Switch to the stable match backend. That costs no semantic redesign, but this experiment shows about 2.05× dispatch-loop time; real Python regression remains unmeasured. A stable assembly backend can later recover exact threading at the engineering cost stated above. Naked functions were separately compiled and executed on the available `+stable` compiler, which reported 1.99.0; this verifies availability there, not on every historical stable release.

### 4.3 Register-pinning plan and the slow-path ABI

**Threaded Rust:** pass `(pc, base, kbase, dispatch, thread)` as the five scalar arguments, always in the same order/type/return signature. Keep handler-local operands scalar and short-lived; no owned guards, references into movable stacks or aggregate state passed by value across `become`. Register locations below are verified current lowering, not a stable Rust ABI promise.

| State | ARM64 threaded | x86-64 SysV threaded | Future fixed-asm mapping |
|---|---|---|---|
| PC | x20 | r12 | ARM x21; x64 r13 |
| BASE | x21 | r13 | ARM x19; x64 r12 |
| KBASE | x22 | r14 | ARM x20; x64 r14 |
| DISPATCH | x23 | r15 | ARM x22; x64 r15 |
| Thread | x24 | rdi | ARM x23; x64 rbx |
| Current logical start | reconstruct/publish at slow boundary | same | ARM x25 if necessary; x64 native-frame spill if necessary |

ARM64's five threaded state registers are all ordinary C callee-saved. x86-64's first four are C callee-saved, but Thread in rdi is not: the compiled helper-call probe copied it into rbx and back. Do not promise all preserve-none arguments survive every platform ABI call.

**Measured minimal helper-call boundary, not a full GC protocol:** a five-argument handler called an opaque `extern "C" fn slow(thread) -> u64`, then used all state to continue. ARM64 generated `stp x29,x30,[sp,#-16]!; mov x29,sp; mov x0,x24; bl slow; ...; ldp x29,x30,[sp],#16; br ...`: three native-frame-maintenance instructions, one argument move and the call, with **zero interpreter-state spills**. x86 used one push/pop pair for call alignment and `mov rdi,rbx` / `mov rbx,rdi`, plus the call; PC/BASE/KBASE/DISPATCH stayed in r12–r15.

**Measured publication/reload lower-bound probe:** publishing four pointer fields `(pc,base,kbase,dispatch)`, calling an opaque C helper returning status, reloading all four and redispatching produced **13 executed ARM64 instructions** on success: two STPs + two LDPs for state, three native-frame instructions, argument move, call, status branch, and three dispatch instructions. The analogous x86 success path had **19 instructions**, including four stores/four loads and Thread's rbx shuttle. These counts include outgoing dispatch, exclude helper work, and use pointer fields solely to isolate ABI cost. The final index-based, rooted Python boundary needs additional arithmetic/metadata; 13/19 are not advertised as full slow-operation costs.

Concrete public slow ABI and layout sketch, **not compiled**:

```rust
#[repr(u32)]
enum VmStatus { Continue = 0, Raise = 1, Suspend = 2, Exit = 3 }
#[repr(C)]
struct SlowRequest { opcode: u32, a: u32, b: u32, c: u32 }
#[repr(C)]
struct ExecPublished {
    // Stack-relative indices, never raw stack pointers retained by helpers.
    base_index: u32,
    live_end: u32,
    fault_pc: u32,           // logical instruction start, including WIDE
    next_pc: u32,            // after prefix/header/all payload words
    code_owner: *mut Code,   // collector-visible owner; roots instruction bytes
    dispatch: *const HandlerEntry,
}
#[repr(C)]
struct Thread {
    stack: *mut Value,
    stack_capacity: u32,
    active_frame: u32,
    exec: ExecPublished,
    // Actual GC-root/exception representation supplied by slices 04/06.
}
unsafe extern "C" fn vm_slow(
    thread: *mut Thread, request: *const SlowRequest
) -> u32;                   // VmStatus; no Rust enum/Result across asm ABI
```

`Code`, `Value` and `HandlerEntry` above denote the actual types owned by neighbouring slices, not proposed duplicate definitions. For the Rust-threaded backend, `HandlerEntry` wraps a real preserve-none function pointer; for a private asm backend it contains a code address and is never invoked as a Rust Handler. Generate each backend's table separately—no transmute pretending the ABIs match.

Boundary algorithm:

1. Decode/finish all payload reads needed by the operation. Compute the logical fault start, next_pc, base_index and live_end before any allocation/reentry. Fast handlers know normal instruction width. WIDE takes a separate uncommon decoder: it publishes its prefix start and decoded u32 operands, then invokes the same operation's full Rust semantic slow body through vm_slow; it does not tail-enter an ordinary 8-bit handler and lose the prefix identity. This deliberately makes extended-register operations slower without taxing normal footers. Do not add an unconditional current-PC store to every ordinary footer.
2. Materialize every live GC value into a published frame slot/root handle. The collector scans Values plus explicit owner roots, not arbitrary native integer registers. Interior pointers into a container or value stack cannot span a potentially moving helper.
3. Write ExecPublished and construct a request containing **indices**, not operand addresses. Mark this activation parked/published under the GC contract. Release Rust references/borrows into the value stack before calling.
4. ARM64 call uses x0=Thread, x1=&request and w0=status on return; reserve aligned native scratch space. SysV x64 uses rdi=Thread, rsi=&request and eax=status, with 16-byte call alignment. Windows x64 needs rcx/rdx and shadow space: a separate trampoline.
5. On every helper capable of relocation/reentry, reload stack + base_index to reconstruct BASE; recover PC and KBASE from code_owner/next_pc and reload the selected dispatch pointer. Even callee-saved raw pointers are stale if owners moved. Return Raise/Suspend/Exit to the control-flow owner or tail-transfer to that backend's dedicated status handler.
6. A certified nonallocating, nonreentrant numeric helper may have a narrower no-reload contract, but must not be mislabeled merely because its current implementation does not allocate. Keep this classification explicit and small.

In a private-asm backend the fixed register mapping uses only standard C nonvolatile registers for the five state pointers on both primary targets. The entry trampoline saves them once; x29/rbp/frame and LR/return-address metadata must remain unwindable or the runtime must prohibit unwinding across the region. BTI/CET/PAC landing/branch forms are target-specific obligations, not decoration; LuaJIT itself has explicit PAC/BTI macros (`vm_arm64.dasc:82-103`, `vm_x64.dasc:199-207`).

For 8-byte Values a MOV can remain one scalar load/store; for 16-byte Values use `ldp/stp` with computed addresses on ARM64, or two GPR moves/vector moves on x64 according to alignment. Arithmetic tags consume extra loads/registers with Value16. No slow ABI passes Values in platform argument registers; requests name rooted slots, so value-width changes do not change its external signature.

### 4.4 Hooks and profiling without normal-path checks

Uncompiled table-layout sketch:

```rust
#[repr(C, align(64))]
struct HandlerTables {
    normal: [HandlerEntry; 256],
    traced: [HandlerEntry; 256],
    // Additional counted/tiering tables only when a consumer exists.
}
```

At 8-byte code addresses each table is 2048 bytes; both are 4096 bytes irrespective of Value width. Unknown opcode entries go to an invalid-bytecode trap, not uninitialized addresses. Payload words are never dispatched. The executing thread owns a cached pointer to one immutable table; mode changes occur on that thread at an explicit slow boundary, which updates Thread.exec.dispatch and the threaded argument/pinned register before resuming.

Normal tail dispatch remains `load opcode; load handler[opcode]; branch`. Having a traced table allocated but unused adds **no per-opcode instructions**, no mode branch and no pointer reload. It does consume data storage and one pinned dispatch argument that normal threading already needs. A one-time mode switch costs a pointer update/reload, not 256 per-opcode checks.

Hook handlers publish the logical instruction start, call the hook slow bridge, reload execution state and tail-call the **normal** table entry for the same logical instruction exactly once. WIDE's normal entry is the uncommon extended decoder described above; it executes the prefixed operation through its semantic slow body, not through dynamic dispatch of its second word. Restart it from saved fault_pc with the hook already delivered for that logical operation. Never redispatch a payload word or deliver two events for a prefixed instruction.

A profiler on another thread cannot magically alter a dispatch pointer already cached in x23/r15. It requests a mode change at an agreed safepoint/interrupt poll; sampling can read parked PC metadata separately. If immediate global per-opcode changes are required, loading an atomic table pointer each footer adds at least one load/dependency (and any acquire-ordering cost). That is a different design with a measurable normal-path tax. Do not call it zero overhead.

### 4.5 Own measurement and reproducibility

Machine: Apple M4 Max, ARM64; OS reported Darwin 27.2.0. No affinity or performance counters were used. Compiler and flags were as above. The program has `[INC, XOR(0x55), ADD(3), ROL(7), DECJNZ, HALT]`; DECJNZ returns PC to the first instruction while its counter is nonzero. Arithmetic wraps u64. Each timed run executes `20,000,000 * 5 + 1 = 100,000,001` dispatched instructions. There are no Python objects, allocations, type checks, GC, helper calls or operand-slot loads in this loop.

Five implementations share the same stream and checksum. The match backend uses raw pointers and unreachable invalid-opcode arms. Tail backends use one function per opcode and expand opcode-load/table-load/`become` at each tail; function tables pass through black_box. Assembly pins PC/accumulator/counter/table/start in x19–x23, saves/restores those registers once and uses the same load/table-load/BR dispatch. Timings include one entry/exit cost; it is amortized over 100 million instructions. Tail variants enter INC directly after the entry stub; the other backends dispatch that first INC, a one-dispatch difference per run, not per iteration.

The harness checked all implementations for counters 1,2,3,101,1000 against the match result, warmed each for 100,000 loops, then collected nine trials with a rotating backend order. Every timed result matched checksum **3118380742167947119**. Raw trial samples were retained only in scratch during analysis; the summary below is the actual output.

| Backend | Minimum ns/op | Median ns/op | Maximum ns/op |
|---|---:|---:|---:|
| `match` | 0.618171 | **0.634821** | 0.672672 |
| `become`, C ABI | 0.307931 | **0.311002** | 0.313169 |
| `become`, rust-preserve-none | 0.306715 | **0.310404** | 0.313897 |
| `become`, tail ABI | 0.308236 | **0.309647** | 0.317592 |
| pinned-register global_asm | 0.309497 | **0.310503** | 0.310832 |

The 0.0001 ns/op differences among the optimized threaded/asm variants are not evidence of a meaningful winner. Preserve-none wins the architecture recommendation because of the measured helper-boundary/register behavior and state growth headroom, **not** because its leaf-loop median beats assembly by 0.000099 ns/op.

The optimized match actually emitted conditional comparisons, a conditional select for INC/XOR and direct branches back to the shared fetch. It did **not** emit a jump table. Thus this experiment supports “the tested LLVM match lowering is slower on this workload,” not “every computed goto beats every jump table by 2×.” No causal branch-misprediction count was measured.

Commands actually used:

```sh
mkdir -p /tmp/dispatch-scratch
rustc -O -C target-cpu=native -C panic=abort --edition=2024 \
  --emit=asm,link /tmp/dispatch-scratch/bench.rs -o /tmp/dispatch-scratch/bench
/tmp/dispatch-scratch/bench 20000000 | tee /tmp/dispatch-scratch/results.txt
rustc -C opt-level=0 -A unsafe_op_in_unsafe_fn --edition=2024 \
  /tmp/dispatch-scratch/bench.rs -o /tmp/dispatch-scratch/bench-debug
/tmp/dispatch-scratch/bench-debug 200000
```

Core benchmark source sufficient to reconstruct the implementations, with the timer protocol above (**this code was compiled in expanded form**, not a new interpreter proposal):

```rust
const CODE: [u32; 6] = [0, 1, 2, 3, 4, 5];
unsafe fn match_run(s: *const u32, mut n: u64, mut a: u64) -> u64 {
    let mut pc = s;
    loop {
        let op = unsafe { pc.read() }; pc = unsafe { pc.add(1) };
        match op {
            0 => a = a.wrapping_add(1),
            1 => a ^= 0x55,
            2 => a = a.wrapping_add(3),
            3 => a = a.rotate_left(7),
            4 => { n -= 1; if n != 0 { pc = s; } }
            5 => return a,
            _ => unsafe { std::hint::unreachable_unchecked() },
        }
    }
}
// One module per ABI, all functions #[inline(never)].
// H = unsafe extern ABI fn(*const u32,u64,u64,*const (),*const u32)->u64
macro_rules! next {
    ($pc:expr,$n:expr,$a:expr,$t:expr,$s:expr) => {{
        let pc = $pc;
        let op = unsafe { pc.read() };
        let f = unsafe { ($t as *const H).add(op as usize).read() };
        unsafe { become f(pc.add(1), $n, $a, $t, $s) }
    }};
}
// inc: next!(pc,n,a.wrapping_add(1),t,s)
// xor: next!(pc,n,a ^ 0x55,t,s)
// add: next!(pc,n,a.wrapping_add(3),t,s)
// rot: next!(pc,n,a.rotate_left(7),t,s)
// dec: next!(if n>1 {s} else {pc},n-1,a,t,s)
// halt: return a
// TABLE = [inc,xor,add,rot,dec,halt]; opaque via black_box(TABLE.as_ptr()).
// Entry: inc(s.add(1),n,123,table,s).
```

The exact assembly loop body used this footer and operations (entry saved x19–x23/LR and initialized x22 to its table):

```asm
.macro next
  ldr w8, [x19], #4
  ldr x9, [x22, x8, lsl #3]
  br x9
.endmacro
Linc: add x20,x20,#1; next
Lxor: mov x10,#0x55; eor x20,x20,x10; next
Ladd: add x20,x20,#3; next
Lrot: ror x20,x20,#57; next
Ldec: subs x21,x21,#1; csel x19,x23,x19,ne; next
// Lhalt copies x20 to x0, restores entry saves and returns.
```

The source excerpt is deliberately the dispatch kernel, not a claim to preserve a standalone benchmark file after cleanup. All throwaway sources, binaries, disassemblies and result files were under `/tmp/dispatch-scratch` and removed after extracting this report.

## 5. Cross-subsystem contracts

* **01 Values/numbers:** no assumed NaN box. Slot scale is 3 for Value8, 4 for Value16; copying/tag guards differ. Bytecode, dispatch-table layout and slow ABI are independent of Value width. Arithmetic helpers return status and place results in rooted destination slots; no boxed return-value ABI sneaks into handler signatures.
* **02 Strings:** code constants and interned names remain reachable through code_owner/constant-pool roots. KBASE may only be cached across a helper if its owner/address-stability contract permits; rederive it after moving GC. Dispatch does not require pointer equality for arbitrary Python strings.
* **03 Lookup/caches:** inline-cache hit bodies may be short Rust handlers; miss paths use the same publication bridge. Invalidation/quickening preserves bytecode width and cannot make payload data dispatchable. All object mutation barriers remain operation responsibilities, not generic footer work.
* **04 GC/allocator:** collect only at documented safepoints, with precise frame roots published. No hidden GC references survive only in arbitrary native temporaries. Saved indices survive stack growth; code_owner, exception and frame owners are explicit roots. Nonmoving code/constant storage can simplify KBASE/PC caches but must be stated, not assumed from C callee-save registers.
* **06 Calls/control:** adopt its stack-relative header and nonrecursive Python→Python calls. Its BASE−2 callable Value, BASE−1 raw frame info and preceding 16-byte control header occupy 32 bytes with Value8 or 48 with Value16. Those raw words must not be scanned as Values. Rebuild BASE after stack growth/helper safepoints; status transfers into its exception/suspension machinery without native unwinding.
* **07 Front end:** deliver verified opcode/slot/payload/branch structure before entering unchecked dispatch. External/untrusted serialized bytecode is validated before execution; executing arbitrary opcode pointers is not a parser error mechanism.
* **08 Bytecode:** honor its u32 OP/A/C/B packing, uncommon WIDE prefix, raw payload lengths and side-cache indices. Saved fault_pc names the logical start including WIDE; next_pc skips all payloads. Hook/slow bridges cannot assume PC−4. Quickening is opcode-only within equal-width families under exclusive execution-copy ownership; our mode tables operate on the current opcode, not stale normal-family assumptions.
* **Global state:** avoid copying all of LuaJIT GG_State just to gain one-register addressing. Keep compact execution data and immutable mode tables near each other if measurement benefits, but give per-thread cached dispatch ownership and tables explicit lifetimes. Per-interpreter hooks must not accidentally become process-global mutable state.

## 6. Risks & validation plan

These are future validations, not unperformed results presented as evidence:

1. **Real Python work may erase the synthetic win.** Benchmark local copies, full-i64 checked ADD, mixed numeric ADD, bigint promotion, descriptor misses and exception-heavy iteration in both fast backends. Report dispatched instructions and Python operations separately; do not count consumed payloads/fused words as dispatches.
2. **Representative predictor behaviour.** Compare the five-op cycle with random legal opcode streams, structured diamonds, mixed calls/returns and 1/8/32 KiB handler working sets. Measure branch misses and I-cache misses where platform counters are available. Include a true LLVM jump-table match workload; today's branch-tree result is insufficient to establish jump-table cost.
3. **Value8 versus Value16.** Repeat MOV/ADD/load-constant tests over working sets spanning cache levels; inspect actual addressing/LDP-STP/vector code. Measure both instruction traffic and twice-sized value stacks; the footer's equal width does not imply equal total performance.
4. **Helper density.** Make a controlled handler call an opaque helper every 1/16/256/4096 operations; vary no-allocation, stack growth, GC and Python reentry. Check the predicted zero ARM64 state spills and x86 Thread shuttle against resulting code. Compare full index/root publication against the 13/19-instruction pointer-probe lower bound.
5. **Nightly/codegen drift.** On every toolchain upgrade, compile leaf and helper probes for aarch64 and x86-64 at opt-level 0 and release; require tail branches, bounded stack, correct nonvolatile preservation and no accidental per-op aggregate copies. Both features are unstable; maintain the match backend continuously.
6. **Unwinding correctness.** Exercise handler panic with panic=unwind only in the pure-Rust backend and catch at the deliberate outer boundary; exercise panic=abort separately. Validate Python traceback identity across tail transfers, helper calls, WIDE instructions and generator suspension. Do not use Rust backtrace frames as Python frame records.
7. **Moving state/roots.** Force stack relocation and GC on every slow boundary; verify result destinations and all live roots after reentry. Use sanitizers/Miri for the Rust unsafe core where supported, plus backend-differential execution. A preserved stale pointer is a correctness bug regardless of benchmark speed.
8. **Hooks and table ownership.** Test hooks off, count, line, call/return, hook reentry, hook exception and callback-triggered mode changes. Verify one event per logical prefixed instruction and exactly one execution of the underlying operation. Compare hooks-off normal-table throughput against a build with hook code absent; test requested asynchronous transitions at safepoints, never racing raw table writes.
9. **Asm security/platform details.** Before shipping an asm backend, validate stack alignment, CFI/unwind descriptions, PAC/BTI/CET landing rules and real profiling/backtrace tools on both targets. Generated raw branch targets must be valid code pointers; allocate no writable-executable interpreter buffer merely to imitate LuaJIT.

**Bottom line:** begin with a stable, scalar-local match interpreter and the same-semantics nightly preserve-none/become fast backend. The fast backend is the shipping performance recommendation for a nightly-pinned project. Preserve a sharply specified slow boundary and mode-table contract from the start. The current measurements justify threading, but do not justify replacing maintainable Rust handlers with an entire handwritten/runtime-assembled VM.

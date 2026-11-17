# JIT study: LuaJIT 2.1's trace compiler, mapped onto x2

Status: design study (JitStudy, 2026-11-17). Input for implementation slicing.
Conventions: **[FACT]** = read from source (file:lines cited); **[PROPOSAL]** = design for x2;
**[INFERENCE]** = believed true, not verified by reading or running. Paths: LuaJIT files are
under `LuaJIT-2.1/src/`, x2 paths are repository-relative. Line counts are `wc -l`.

---------------------------------------------------------------------------------------------

## 0. Sizes

| LuaJIT file | lines | role |
|---|---:|---|
| lj_jit.h / lj_ir.h / lj_ircall.h / lj_iropt.h | 529 / 615 / 353 / 168 | state, IR format, helper-call table, opt API |
| lj_ir.c | 487 | IR buffer, constants, `lj_ir_emit`, `lj_ir_call` |
| lj_record.c / lj_ffrecord.c | 2976 / 1670 | bytecode → IR recorder; builtin ("fast function") recorders (65 `recff_*`) |
| lj_snap.c / lj_snap.h | 1034 / 35 | snapshots: capture, purge/shrink, replay, restore, unsink |
| lj_opt_fold.c | 2666 | FOLD (380 `LJFOLD` patterns → ~160 handlers) + ABC elim + CSE |
| lj_opt_loop.c / lj_opt_mem.c / lj_opt_dce.c / lj_opt_narrow.c / lj_opt_sink.c | 453 / 1018 / 75 / 614 / 258 | loop peeling, alias analysis+FWD+DSE, DCE, narrowing, allocation sinking |
| lj_trace.c | 1013 | trace state machine, penalties, flush, exit entry |
| lj_asm.c | 2644 | backward assembler core, register allocator, snapshots, PHIs |
| lj_asm_arm64.h / lj_asm_x86.h | 2101 / 3165 | ISA backends |
| lj_emit_arm64.h / lj_emit_x86.h | 480 / 590 | encoders |
| lj_target*.h (generic/arm64/x86) | 164 / 351 / 361 | registers, exit state, opcodes |
| lj_mcode.c / lj_dispatch.c | 470 / 569 | machine-code areas; dispatch modes + hot counters |
| vm_arm64.dasc / vm_x64.dasc (JIT parts) | ~250 each | `vm_hotloop`, `vm_exit_handler`, `vm_exit_interp`, `BC_JLOOP` |

Total trace compiler ≈ 20k lines of C plus ~500 lines of interpreter assembly.

| x2 file | lines | role |
|---|---:|---|
| crates/vm/src/record.rs | 942 | text recorder (Phase 9) |
| crates/vm/src/hot.rs | 270 | hot counters, trips |
| crates/vm/src/dispatch.rs | 1046 | drivers + 6 dispatch tables |
| crates/vm/src/state.rs | 1378 | `VmThread`, `refresh_dispatch` |
| crates/vm/src/slow.rs | 250 | slow-path convention, `BAIL`/`POLL_AFTER` |
| crates/vm/src/code.rs | 1902 | `Code`, K block, loops, live tops, hot slots |
| crates/abi/src/{value,dispatch,opcodes,header}.rs | 892 / 157 / 1070 / 441 | NaN-box, handler ABI, opcode table, object header |
| docs/contracts/jit.md / jit-room.md | 337 / 24 | readiness contract |

---------------------------------------------------------------------------------------------

## 1. LuaJIT pipeline as built [FACT]

### 1.1 Hot counting and dispatch switching (lj_dispatch.c, vm_*.dasc)

- 64 *hashed* u16 counters in `GG_State.hotcount`, index `(pc>>2) & 63` (lj_dispatch.h:75-80,
  126-128): collisions are allowed. Initialised to `hotloop*HOTCOUNT_LOOP-1` (=111;
  lj_dispatch.c:86-95). Loops tick by 2 (`HOTCOUNT_LOOP`), calls by 1 (`HOTCOUNT_CALL`).
- The tick lives only in the *counting* variants `FORL/ITERL/ITERN/LOOP/FUNCF`; the
  `I*` variants (`IFORL`, `ILOOP`, …) do not count. arm64 macro `hotloop`: `ldrh; subs; strh;
  blo ->vm_hotloop` (vm_arm64.dasc:325-333); underflow calls `lj_trace_hot` (lj_trace.c:781-797),
  which re-arms and enters `LJ_TRACE_START` unless recording or inside a GC/vmevent hook.
- `lj_dispatch_update` (lj_dispatch.c:106-218) recomputes `DISPMODE_{JIT,REC,INS,CALL,RET,PROF}`
  and rewrites the dispatch table in place: JIT on and not recording → counting ops; recording →
  *every* instruction entry = `lj_vm_record` (which calls `lj_trace_ins`), and counting ops are
  replaced by non-counting ones so nothing re-triggers while recording.

### 1.2 Trace lifecycle (lj_trace.c)

State enum (lj_jit.h:144-153): `IDLE`, `ACTIVE=0x10`, `RECORD`, `RECORD_1ST`, `START`, `END`,
`ASM`, `ERR`. `trace_state` (lj_trace.c:680-766) is a protected-call loop:

| State | Action |
|---|---|
| START | `trace_start` (419-497): PROTO_NOJIT → blacklist lazily; already `JLOOP` → ignore; `trace_findfree` (full → `lj_trace_flushall`); reset `J->cur`; `lj_record_setup`; `lj_dispatch_update` |
| RECORD | `lj_record_ins` once per interpreted instruction (`lj_trace_ins`, 770-779) |
| END | if the trace links to itself at frame depth 0: `lj_opt_dce`, then `lj_opt_loop` (failure → keep recording, "unroll via recording"); then `lj_opt_split` (32-bit only), `lj_opt_sink` (720-741) |
| ASM | `lj_asm_trace`, `trace_stop` (patch bytecode, link), `lj_dispatch_update` |
| ERR | `trace_abort` (585-664): free mcode reservation; MCODELM → retry ASM in a new area; penalise start PC; DOWNREC → restart as down-recursion root |

- **Penalties/blacklist** (380-411): 64-slot penalty cache keyed by PC; first abort sets the PC's
  hotcount to `PENALTY_MIN=72`, each further abort doubles it plus 4 random bits; above
  `PENALTY_MAX=60000` the instruction is rewritten to its `I*` form (`blacklist_pc`) and the
  proto flagged `PROTO_ILOOP` (lj_jit.h:303-312). Side-trace aborts self-link the parent exit
  (blacklist that exit).
- **trace_stop** (499-568) patches by start op: `FORL/LOOP/ITERL/FUNCF` → `J*` op with the trace
  number in D (`setbc_op(pc, op+BC_JLOOP-BC_LOOP); setbc_d(pc, traceno)`), FORL also patches
  its FORI to JFORI; `ITERN/RET*` → whole instruction `JLOOP`; side trace (`startins=BC_JMP`) →
  `lj_asm_patchexit(parent, exitno, mcode)` and `snap->count = SNAPCOUNT_DONE`; stitched →
  `link` of the previous trace. Then `lj_mcode_commit`.
- **Link types** (lj_jit.h:236-247): NONE, ROOT (jump to another root trace), LOOP (self),
  TAILREC, UPREC, DOWNREC, INTERP (exit to interpreter), RETURN (return to interpreter),
  STITCH.
- **Side traces**: every exit counts in `SnapShot.count` (lj_jit.h:180-189); `trace_hotside`
  (799-812) starts a side trace when `++count >= hotexit` (10); `lj_record_setup` (2859-2976)
  replays the parent snapshot (`lj_snap_replay`) and gives up with LJ_TRLINK_INTERP after
  `maxside`=100 children or `hotexit+tryside` attempts.
- **Flush** (204-304): unpatch restores `startins` (`trace_unpatch`), unchains roots from the
  proto; `lj_trace_flushall` drops every trace, clears penalties, frees all mcode, invalidates
  exit-stub groups. Triggers: trace table full, mcode limit, `jit.flush()`.
- Limits (lj_jit.h:108-127): maxtrace 1000, maxrecord 4000 IR, maxirconst 500, maxside 100,
  maxsnap 500, hotloop 56, hotexit 10, tryside 4, instunroll 4, loopunroll 15, callunroll 3,
  recunroll 2, sizemcode 64 KB, maxmcode 2 MB. Opt levels: `-O1` FOLD+CSE+DCE, `-O2` +NARROW+LOOP,
  `-O3` (default) +FWD+DSE+ABC+SINK+FUSE (lj_jit.h:77-102).

### 1.3 IR format (lj_ir.h, lj_ir.c)

- **IRIns = 64 bits** (lj_ir.h:547-590): `op1:u16 | op2:u16 | t:u8 | o:u8 | prev:u16`; `prev`
  (CSE chain link) is reused as `r:u8, s:u8` (register, spill slot) by the assembler. 64-bit
  constants (KNUM, KINT64, KGC/KPTR on GC64) take a second slot.
- **Biased refs** (455-470): `REF_BIAS=0x8000`; constants grow *downwards* from
  `REF_BIAS-1` (`REF_NIL`, `REF_FALSE`, `REF_TRUE` fixed), instructions grow upwards from
  `REF_BASE=REF_BIAS` (the `BASE` instruction) / `REF_FIRST`. `irref_isk(ref) = ref < REF_BIAS`;
  literals are also `< REF_BIAS`, so CSE (max operand), DCE (marks only `>= REF_BIAS`) and loop
  substitution work without consulting operand modes (471-480).
- **TRef** (486-545): 32-bit `irt:8 | flags:8 | ref:16`, the recorder's slot currency; flags
  `TREF_FRAME`, `TREF_CONT`, `TREF_KEYINDEX` survive into snapshot entries.
- **Types** (320-349): NIL FALSE TRUE LIGHTUD STR P32 THREAD PROTO FUNC P64 CDATA TAB UDATA FLOAT
  NUM I8 U8 I16 U16 INT U32 I64 U64 SOFTFP; flag bits `IRT_MARK 0x20` (misc), `IRT_ISPHI 0x40`,
  `IRT_GUARD 0x80`. A guard is any instruction whose `t` has the guard bit — loads with
  `IRT_GUARD` are *typechecked loads*.
- **Modes** (lj_ir.h IRDEF column 2; lj_ir.c:48): C(ommutative), N(ormal), R(ef), A(lloc),
  L(oad), S(tore), W (non-weak guard); `ir_sideeff` (600-606) keeps S and guarded W ops alive.
- **CSE chains**: `J->chain[op]` heads a per-opcode linked list via `prev`; `lj_ir_emit`
  (lj_ir.c:117-130) links every new instruction.
- **Opcodes** (101, lj_ir.h:14-140), grouped:
  - guards/compares: `LT GE LE GT ULT UGE ULE UGT EQ NE` (ordered so `^1` flips sense and `^4`
    swaps ordered/unordered), `ABC` (bounds), `RETF` (return-to-frame guard);
  - misc: `NOP BASE PVAL GCSTEP HIOP LOOP USE PHI RENAME PROF`;
  - constants: `KPRI KINT KGC KPTR KKPTR KNULL KNUM KINT64 KSLOT`;
  - bit: `BNOT BSWAP BAND BOR BXOR BSHL BSHR BSAR BROL BROR`;
  - arith: `ADD SUB MUL DIV MOD POW NEG ABS LDEXP MIN MAX FPMATH`, overflow `ADDOV SUBOV MULOV`;
  - refs: `AREF HREFK HREF NEWREF UREFO UREFC FREF TMPREF STRREF LREF`;
  - loads/stores (same order): `ALOAD HLOAD ULOAD FLOAD XLOAD SLOAD VLOAD ALEN` /
    `ASTORE HSTORE USTORE FSTORE XSTORE`;
  - allocations: `SNEW XSNEW TNEW TDUP CNEW CNEWI`; buffers `BUFHDR BUFPUT BUFSTR`;
  - barriers `TBAR OBAR XBAR`; conversions `CONV TOBIT TOSTR STRTO`;
  - calls `CALLN CALLA CALLL CALLS CALLXS CARG` (helper table: 108 `IRCALLDEF` entries with
    flags `CCI_L` implicit `lua_State`, `CCI_T` may throw, `CCI_NOFPRCLOBBER`, op class
    N/A/L/S; lj_ircall.h:13-60).
- SLOAD flags (lj_ir.h:233-239): PARENT (coalesce with parent trace), FRAME, TYPECHECK,
  CONVERT, READONLY, INHERIT, KEYINDEX.

### 1.4 Recording (lj_record.c)

- **Slot map**: `J->slot[]` of TRefs, `J->base = J->slot + J->baseslot` (current frame),
  `J->maxslot`. `getslot(s)` = existing TRef or `sload` (192-212): emits
  `SLOAD slot, TYPECHECK` with `IRT_GUARD` and the *runtime* type of the slot, canonicalising
  nil/false/true to constant TRefs. Every first read of a slot is a type guard; later reads are
  free.
- `lj_record_ins` (2221-2790) records **before** execution, reading runtime operand values from
  `L->base`; outcomes it cannot know yet are fixed up at the start of the *next* instruction
  via `J->postproc` (`LJ_POST_FIXCOMP/FIXGUARD/FIXBOOL/FIXCONST`, 2231-2290; lj_jit.h:156-164),
  e.g. comparisons emit a pending guard whose sense is flipped once the branch outcome is known.
- **Calls are inlined**: `rec_call_setup` (832-863) ensures TRefs for callee+args, resolves
  `__call`, specialises the callee (`rec_call_specialize`, 797-830: guard `EQ fn, KGC fn`, or
  guard the prototype for closure-polymorphic functions); `lj_record_call` bumps
  `framedepth`, `base += func+1+LJ_FR2`, marks the frame slot `TREF_FRAME` (865-875). No IR
  is emitted for the frame itself: frames exist only as snapshot frame links.
- **Returns** (`lj_record_ret`, 924-1070): results renamed into the caller's slots;
  `framedepth--`; returning below the start frame → stop with LJ_TRLINK_RETURN, or a guard on
  the return PC (`RETF`) for up-recursion; down-recursion detection.
- **Loops**: `rec_setup_root` (2794-2857) computes `bc_min/bc_extent` (the loop body range);
  leaving it at depth 0 aborts (`LLEAVE`, 2302-2305). `rec_loop_interp` (631-660): reaching the
  start PC at depth 0 → `lj_record_stop(LJ_TRLINK_LOOP)`; entering an inner loop in a root trace
  → abort `LINNER` unless the inner loop has a low trip count (penalty history), then unrolled
  up to `loopunroll`. `rec_loop_jit` (662-675): a root trace hitting a compiled loop aborts; a
  side trace links to it (LJ_TRLINK_ROOT).
- `lj_record_stop` (300-322): snapshot at the loop PC, `canonicalize_slots` unless loop opt
  will run.
- Aborts: NYI bytecodes (`UCLO`, `FNEW`, …, 2763-2768), `maxrecord`/`maxirconst` (2783-2786),
  stack overflow, blacklisted `I*` ops, unsupported builtins (`recff_nyi`), type instability
  in loop opt (`TYPEINS`), guard that always fails (`GFAIL`).
- **lj_ffrecord.c**: one recorder per builtin (`recff_*`, 65 of them) — math functions become
  `FPMATH`/`CALLN`, `string.byte/sub/len` become loads, `pairs/next` become `ITERN`
  sequences; anything else aborts.

### 1.5 Snapshots (lj_snap.c)

- `SnapShot` (lj_jit.h:180-189): `mapofs:u32, ref:u16` (first IR ref covered), `mcofs:u16`,
  `nslots, topslot, nent, count:u8`. `SnapEntry` = `slot:8 | flags:8 | ref:16`
  (`SNAP_FRAME, SNAP_CONT, SNAP_NORESTORE, SNAP_SOFTFPNUM, SNAP_KEYINDEX`; 193-216); after the
  `nent` entries come the frame links (FR2: one 64-bit `pc<<8 | baseslot`).
- **Capture** (`lj_snap_add`, 181-201 → `snapshot_stack` 161-178): only slots with a TRef are
  stored (sparse); an unmodified non-inherited `SLOAD` of its own slot is omitted; READONLY
  or non-parent SLOADs get `NORESTORE` (63-108). Frame links: current PC first, then each Lua
  frame's return PC / continuation (110-159). **Merging**: if no instruction (or no guard,
  `mergesnap`) was emitted since the last snapshot, it is overwritten instead of appended.
- **Purge/shrink** (208-385): `snap_usedef` is a bytecode use-def scan (dead-slot analysis)
  that drops slots dead at the snapshot PC — what x2's live sets precompute.
- **Restore** (`lj_snap_restore`, 940-1034): grow the stack to `topslot`; for each entry not
  `NORESTORE`: constants via `lj_ir_kvalue`, else `snap_restoreval` (698-765) reads the IR's
  register (`ExitState.gpr/fpr`) or spill slot (`ExitState.spill`), retagging by IR type;
  renamed refs are resolved with a bloom filter + `RENAME` scan (387-445); `RID_SUNK`
  allocations are rebuilt by `snap_unsink` (833-938: `lj_tab_new/dup`, then replay sunk
  stores). Returns the resume PC; `L->base` adjusted by the frame link.
- **Replay** (508-692): a side trace starts by re-emitting the parent snapshot as
  `SLOAD …, PARENT|INHERIT` (or constants), so its IR begins with the parent's state.

### 1.6 Optimisations, in pipeline order

1. **On the fly while recording** — every `emitir` goes through `lj_opt_fold`
   (lj_opt_fold.c:2537-2611): key = `op<<17 | op(left)<<10 | op(right)`, semi-perfect hash over
   380 patterns, from most to least specific, with `any` wildcards; handlers return a ref,
   `NEXTFOLD`, `RETRYFOLD`, `KINTFOLD`, `FAILFOLD` (guard always fails → abort), `DROPFOLD`.
   Rules = constant folding, algebraic simplification, reassociation, `CONV` chains, and the
   memory ops: loads dispatch to `lj_opt_fwd_*` (2397-2470), stores to `lj_opt_dse_*`.
   Unmatched → **CSE** (`lj_opt_cse`, 2614-2640): walk `chain[op]` while `ref > max(op1,op2)`
   (refs are SSA-ordered, so the walk stops early), compare `op12`.
2. **Alias analysis / FWD / DSE** (lj_opt_mem.c): `aa_ahref` (104-160) disambiguates array/hash
   refs (different keys, different tables, fresh allocations via `aa_escape`), `fwd_ahload`
   (162-256) forwards the last aliasing store or a load from a fresh `TNEW/TDUP`;
   `lj_opt_dse_ahstore` (352-) kills an earlier store to the same ref with no intervening
   load; same for fields (`fwd_fload` 615, `dse_fstore` 647), upvalues (514/547), raw memory
   (`fwd_xload` 850, `dse_xstore` 918).
3. **ABC elimination** in FOLD (1889-1960): `abc_fwd` (ABC of `i+k` reuses an existing ABC),
   `abc_k` (keep the max constant index), `abc_invar` (drop invariant ABC inside the loop).
4. **Narrowing** (lj_opt_narrow.c, rationale 22-~200): Lua numbers are doubles; FP ops whose
   operands came from integers are back-propagated to integer ops with overflow checks
   (`lj_opt_narrow_convert` 405, `_arith` 526, `_forl` 590). Not needed by x2 (int and float
   are distinct Python types).
5. **DCE** (lj_opt_dce.c:21-73): mark snapshot refs, propagate backwards, NOP unmarked
   side-effect-free instructions (run before loop opt).
6. **Loop optimisation** (lj_opt_loop.c, rationale 24-91, `loop_unroll` 265-382):
   emit `LOOP`, then re-emit every recorded instruction with operands substituted through
   `subst[]` back into FOLD/CSE/FWD. The first copy is the *pre-roll* (one iteration, holds
   all invariant code and guards); the second is the loop body containing only variant work —
   this is LICM that respects guard control dependencies for free. Operands whose substitute
   differs from the original and lies before `LOOP` become PHI candidates; type mismatch across
   the back edge → `TYPEINS` (int↔num conversions inserted when possible); snapshots are
   copy-substituted too (`loop_subst_snap` 208-263). `loop_emit_phi` (104-206) drops redundant
   PHIs and emits the rest *after* the loop body. Failure undoes (`loop_undo`) and recording
   continues (an unrolled iteration), up to `instunroll`.
7. **Allocation/store sinking** (lj_opt_sink.c, 236-255): mark every allocation that escapes
   (stored into a non-sinkable object, passed to a call, used by a guard, PHI-mismatched;
   `sink_mark_ins` 82-141, `sink_remark_phi` 155-171); sweep tags the rest and their stores with
   `RID_SINK`; the allocation then exists only in snapshots and is rebuilt on exit.
8. **Split** (32-bit only), then assembly; DCE again in the assembler ("Dead-code
   elimination can be soooo easy", lj_asm.c:2574).

### 1.7 Assembler (lj_asm.c)

- **Backward linear pass** (`lj_asm_trace`, 2472-2644): machine code is generated from the last
  IR instruction to the first, into memory growing *down* (`as->mcp`). Order: reserve mcode
  (`lj_mcode_reserve`), `asm_setup_target` (exit stubs), `asm_tail_prep`, `asm_setup_regsp`
  (2189-2467: clear r/s, propagate hints, e.g. call results → `RID_RET`, PHI pairs), tail
  (`asm_tail_link` for non-loops), then for each instruction: `asm_snap_prev` (crossing a
  snapshot boundary records `mcofs`), skip if unused and side-effect free, `asm_snap_prep` for
  guards, `asm_ir`. Finally GC check, `ra_evictk`, head (`asm_head_root` / `asm_head_side`),
  `asm_phi_fixup`. The loop retries when RENAMEs grew the IR or x86 wants loop realignment.
- **Register allocation** is done during this backward pass, i.e. *uses are seen before
  definitions*: `ra_alloc1(ref)` gives a use a register (live range starts at its last use);
  `ra_dest(ir)` at the definition frees it. State (41-110): `freeset`, `modset` (regs written in
  the loop), `weakset` (snapshot-only refs), `phiset`, `cost[reg] = (ref, blended cost)`.
  `ra_allocref` (670-712): use the hint if free; invariants prefer unmodified regs; prefer
  callee-saved regs; else `ra_evict` (501-522) the lowest-cost register, preferring weak refs.
  Eviction is `ra_restore` (468-487): constants are **rematerialised** (`ra_rematk`, 372-427:
  KNUM/KINT64/KGC/KPTR/BASE reloaded instead of spilled), everything else gets a spill slot
  (`ra_spill`, 429-451: 32-bit slots, 64-bit values on even slots, ≤256 slots → SPILLOV) and a
  reload is emitted *at the use* (backwards: after the definition in program order).
  `ra_allock` (595-650) shares registers holding equal constants.
- **Snapshots in the assembler** (923-1103): at each guard, every ref of its snapshot must be in
  a register or spill slot at the exit; `asm_snap_alloc1` gives free registers marked *weak*
  (or a spill slot if none), sunk allocations recursively allocate their stored values. All
  guards of one snapshot share one exit number, so a register renamed between them forces a
  spill (`asm_snap_checkrename`, 1043-1054). `ra_rename` (734-764) records `RENAME` IR so
  restore can find the right register per snapshot.
- **PHIs/loops**: `asm_loop` (1687-1707) at `LOOP`: GC check, `asm_phi_shuffle` (1492-1567:
  resolve register mismatches between the PHI's left (pre-roll) and right (loop-carried)
  values, breaking cycles via a free register), `asm_phi_copyspill`, `asm_loop_fixup`
  (back-branch). The allocator tries to give both PHI operands the same register so the
  shuffle is usually empty.
- **Exit stubs and guards**: see §2; a guard is a conditional branch to the snapshot's exit stub.
  Loop inversion: the last guard before the back edge is inverted to branch to the loop start
  and fall through to the exit (`as->invmcp`, `loopinv`).
- **Tail** (`asm_tail_link`, 2132-2186): for links to the interpreter, load the resume PC and
  MULTRES into fixed registers; store all modified slots (`asm_stack_restore`); adjust BASE;
  root traces that add frames check stack space (`asm_stack_check`). `asm_tail_fixup` jumps to
  the linked trace or `lj_vm_exit_interp`.
- **Patching** (`lj_asm_patchexit`, arm64 2047-2101, x86 3127-3165): scan the parent's mcode for
  branches to exit stub N and retarget them to the side trace (out-of-range short branches keep
  the stub, whose long branch is patched instead); never patch the GC-check exit.

### 1.8 Machine-code management (lj_mcode.c)

- Areas of `sizemcode` (64 KB) chained by an `MCLink` header (`mcode_allocarea`, 370-398); code
  is generated top-down, x86 exit stub groups bottom-up (`lj_mcode_commitbot`).
- **Placement** (262-365): targets with `LJ_TARGET_JUMPRANGE` (x64 31 = ±2 GB, arm64 27 =
  ±128 MB; lj_arch.h:211,299) keep all areas within one range so traces, stubs and the VM can
  branch to each other directly: first try just below the last area, then 64 KB-aligned random
  probes; first area near `lj_vm_exit_handler` — except on macOS, where the hint is randomised
  away from the binary (316-338), so far targets go through `k64` constants in the global
  state (arm64 `ldr lr, [GL, K64_VXH]; blr lr`).
- **W^X** (214-260): default `MCPROT_GEN = RW` while assembling, `MCPROT_RUN = RX` after
  `lj_mcode_commit/abort`; patching flips one area (`lj_mcode_patch`, 428-458). macOS hardened
  runtime: `mmap(MAP_JIT)` + `pthread_jit_write_protect_np(0/1)` instead of `mprotect`
  (117-160). Icache: `sys_icache_invalidate` on Apple arm64, `__clear_cache` elsewhere, no-op on
  x86 (42-58). Too-long trace → MCODEOV; total > maxmcode → MCODEAL → flush all.

### 1.9 Entry and exit

- **Entry** `BC_JLOOP` (vm_arm64.dasc:4001-4021; vm_x64.dasc:4749-4807): load
  `J->trace[D]->mcode`, store BASE to `g->jit_base`, `L` to `g->tmpbuf.L`, `sub sp,#16`
  (SPS_FIXED spill area) and `br` — the trace inherits the interpreter's pinned BASE/GL
  registers; x64 Windows saves extra callee-saved regs. The trace runs on the interpreter's C
  stack frame.
- **Exit stubs**: arm64 per trace, at the end of its mcode: `str lr,[sp]; bl vm_exit_handler;
  movz w0,#traceno; bl <stub0>; bl <stub0>; …` — stub *k* is one `bl` back to the common
  prologue, so `lr` encodes *k* (lj_asm_arm64.h:51-77). x64: shared groups of 32 stubs
  (`push imm8; jmp short` chains, then `push high byte; jmp vm_exit_handler`), trace number in
  `g->vmstate` (lj_asm_x86.h:9-73; lj_target_x86.h:156-166).
- **vm_exit_handler** (arm64 2033-2083, x64 2449-2498): push all GPRs and FPRs into an
  `ExitState {fpr[], gpr[], spill[256]}` on the C stack (lj_target_arm64.h:100-104), compute
  exit number, set `J->exitno/parent/L`, `L->base = jit_base`, clear `jit_base`, call
  `lj_trace_exit(J, ex)`.
- **lj_trace_exit** (lj_trace.c:886-976): `lj_snap_restore` under a protected call (errors →
  negative code), vmevent, GC step if the exit was due to GC, `trace_hotside` (side-trace
  trigger), returns MULTRES or `-17` "static dispatch" (forces the original instruction for
  `ITERN/RET` roots to guarantee forward progress).
- **vm_exit_interp** (arm64 2085-2140): reload BASE/PC/KBASE from the restored frame and
  dispatch the resume instruction (function headers too). A trace that *finishes* normally
  (LJ_TRLINK_INTERP/RETURN) jumps here directly after storing slots.

---------------------------------------------------------------------------------------------

## 2. Per-ISA specifics [FACT unless marked]

| Aspect | arm64 (lj_asm_arm64.h 2101, lj_emit_arm64.h 480, lj_target_arm64.h 351) | x86-64 (lj_asm_x86.h 3165, lj_emit_x86.h 590, lj_target_x86.h 361) |
|---|---|---|
| Pinned / fixed regs | BASE=x19, LPC=x21, GL=x22, TMP=lr(x30); `RSET_FIXED` = x18 (Darwin platform reg), fp, lr, sp, GL (lj_target_arm64.h:29-61) | BASE=rdx, LPC=rbx, DISPATCH=r14 (excluded from allocation under GC64); RET=rax; all others allocatable except rsp (lj_target_x86.h:37-70) |
| Scratch (caller-saved) | x0-x17, d0-d7 + d16-d31; args x0-x7/d0-d7 (68-77) | SysV: rax rcx rdx rsi rdi r8-r11 + all xmm; args rdi rsi rdx rcx r8 r9 / xmm0-7 (96-106) |
| Operand form | 3-operand; immediate `K12` add/sub, `K13` logical masks; `asm_fuseopm` folds shifted/extended register operands and constants into the instruction (228-272) | 2-operand: `ra_left` moves the left operand into the destination (lj_asm.c:801-848); ModRM fusion `asm_fuseload` folds SLOAD/FLOAD/ALOAD/HLOAD/XLOAD/KNUM into the arithmetic/compare's memory operand (438-527) |
| Addressing | base+imm12 (scaled), base+reg(lsl #3); `asm_fuseahuref/fusexref` (178-353) | base+index*scale+disp32, RIP-relative constants; `asm_fusearef` etc. (171-397) |
| Other fusion | `madd/fmadd` (355-375), and+shift / or+shift (377-433), cmp #0 + b.cc → `cbz/cbnz`, and-with-power-of-2 + cmp → `tbz/tbnz` (1665-1728) | none comparable; `lea` for add-with-constant |
| Flags | explicit `adds/subs` set flags; `flagmcp` drops a `cmp x,#0` after a flag-setting op (`asm_intop_s`, 1409-1417) | every ALU op sets flags; same `flagmcp` trick |
| Constants | `emit_loadk` (238-289): MOVZ/MOVN + MOVK per non-trivial 16-bit chunk, or ORR-immediate (K13), or `emit_kdelta` (add/sub from a register already holding a nearby constant, incl. GL-relative), or ADRP; KNUM from GL-relative `k64` slots or `fmov` immediate (310-340) | `mov r32, imm32` (zero-extends), `mov r64, imm64`; KNUM via RIP-relative `movsd` from the IR constant slot (`asm_fuseloadk64`, 398-436) — hence the "IR is immovable" rule (lj_asm.c:2508-2512) |
| Guard branch | `b.cc` (±1 MB), `cbz/cbnz` (±1 MB), `tbz/tbnz` (±32 KB; falls back to `b.cc` if out of range) to the per-trace stub (85-133) | `jcc rel32` to the shared stub group (75-94); RIP fixups for pending fused loads |
| Overflow guards | `adds/subs` + `b.vs` (1391-1407); MULOV = `smull` + `cmp x, w, sxtw` + `b.ne` (1427-1440) | `add/sub/imul` + `jo` (2131-2144) |
| FP | FPRs d0-d31; `fcmp`/`fcmp #0.0`, unordered via condition-code mapping (1642-1663); `fmadd` fusion under `JIT_F_OPT_FMA` | SSE2 `ucomisd`; unordered → parity flag, `VCC_P` needs an extra `jp` (2379-2400), loop inversion with `loopinv==2` |
| Loop branch | always `b` back; inverted guard patched (`asm_loop_fixup`, 1874-1888) | small loops realigned to 16 bytes and use short jumps → assembly retried (2851-2894) |
| Exit stubs | per trace, 1 instruction each (51-79) | shared groups of 32 (`EXITSTUBS_PER_GROUP`), 4 bytes each |
| Calls | `bl` if within ±128 MB else load address + `blr`; args per AAPCS64; Darwin varargs on stack (1980-2023) | `call rel32` if within ±2 GB else `mov r, imm64; call r` |

---------------------------------------------------------------------------------------------

## 3. Mapping to x2 [PROPOSAL unless marked FACT]

### 3.1 Mechanism map

| LuaJIT | x2 today [FACT] | x2 JIT [PROPOSAL] |
|---|---|---|
| 64 hashed hotcounts, `vm_hotloop` | exact u16 counter per loop header (`hot::loop_slots`, hot.rs:45-66), entry counter in `kbase[-8]`; tick in `poll_after!` (slow.rs:120-140) and `count_entry!`; trip → `hot::service` → `loop_trip` (hot.rs:167-244) | `loop_trip`/`entry_trip` call `JitEngine::trip(vm, code, header, latch, base)`; counters unchanged. Penalty/blacklist: per-(code, header) state in the engine; blacklisting = never start again (no bytecode rewrite needed, the hot path is identical) |
| `lj_dispatch_update`, `lj_vm_record` | `refresh_dispatch` picks TRACING > RECORDING > STEPPING > COUNTING > STRESS > THREADED (state.rs:557-592); `RECORDING` entries call `record::before`, run the **generic** body, `record::after` (dispatch.rs:476-525) | keep the table; `record::before/after` become calls through a `RecordSink` (text recorder = one sink, IR recorder = another). No `postproc` needed: `after` sees the outcome |
| `BC_JLOOP`/`BC_JFUNCF` with traceno in D | 0xe0-0xee reserved, 0xef = `LAZY_ENTRY` (opcodes.rs:30-31; code.rs:1235); contract: byte rewrite at the header / `ENTER`, operands stay canonical (jit.md:286-306) | `JLOOP=0xe0`, `JENTER=0xe1` handlers in **every** table; trace found in a side table keyed by PC (operands can't carry a trace number). §3.2 |
| `lj_snap_restore` + `vm_exit_interp` | `--step-reenter` proves re-entry at every boundary is exact (jit-room.md item 2) | exit = restore snapshot into frame slots, publish `(th.pc, th.base)`, continue the driver at that boundary (§3.6) |
| `snap_usedef` | `compiler::live_sets` exact per instruction; fixed slots always live (codegen.md:174-204) | snapshot entries = live set of the snapshot PC (per frame); no use-def scan needed |
| CCallInfo table | slow paths `extern "C" fn(th, …) -> u64`, `ERR`/`MISSING` sentinels (slow.rs:1-50, dispatch.md D3) | IR `CALL*` to a helper table with x2-specific effect flags (§3.7) |
| guards via type tags | `Kind` tags, `Type.version`, `Dict.keys_version`, `Function.version`, site records (jit.md:136-150; caches.md:28-130) | guard values copied from the site record *at record time* become IR constants |
| `jit_base`, `L->base` | `th.pc`, `th.base` published before slow calls (D2) | same; traces publish them before `ALLOC`/`RAISE` helper calls |
| trace roots in `GCtrace` | non-moving heap, conservative native stack (heap-gc.md:19) | trace holds a root range for embedded objects (§3.8) |

### 3.2 Entering: `J*` bytes, side table, interaction with quickening

- **Side table** `JitState.entries: HashMap<*const Ins, Entry { trace: TraceId, saved: u8 }>`
  per thread. Loop entry happens once per loop execution, not per iteration, so a hash lookup
  (~5-10 ns) is acceptable for v1. (LuaJIT stores traceno in D; x2 cannot, the canonical
  handler must still run the instruction from its operands.)
- `JLOOP`/`JENTER` handler (one body, two bytes so `--cache-stats` can tell them apart):
  look up the entry; if the engine allows entering (not inhibited, stress coin, depth/stack
  precheck) enter the trace (§3.3); otherwise run the instruction as `saved` by re-dispatching
  `table[saved]` with `ins` whose byte is replaced (`become` in threaded; `match` driver: the
  `RESERVED` arm calls the engine, then runs `generic_by_byte(saved)`).
- Tables: THREADED/STRESS/COUNTING entries enter traces (STRESS flips the coin to refuse);
  STEPPING, RECORDING and TRACING entries **never** enter, they run `saved` (tracing must see
  every instruction; recording through a compiled header aborts like LuaJIT's `rec_loop_jit`
  for root traces).
- **Quickening hazard [FACT]**: `quicken::rewrite` writes the core word's byte
  (quicken.rs:216-233) and `miss` returns early when the byte is not an `Op` (quicken.rs:295-301).
  If the saved instruction quickens while patched, `install` would overwrite the `J*` byte.
  Proposal: `rewrite` checks `JIT_OPCODES.contains(byte)` and then updates `Entry.saved` via an
  engine hook instead of the word. Recorder, verifier, disassembler read `canon` and never see
  `J*` (jit.md:301-306) [FACT].
- `WIDE`-prefixed headers: v1 does not compile them (rare: >255 registers).
- Unpatching = restore `saved` into the word (trace flush, invalidation).

### 3.3 Register conventions and entry/exit protocol

**FACT — handler ABI.** `Handler = extern "rust-preserve-none" fn(pc, base, kbase, dispatch,
th, ins) -> u64` (crates/abi/src/dispatch.rs:14-26). Verified on the release binary
(`otool -tV target/release/x2`, `threaded::IADDVK`): **x20=pc, x21=base, x22=kbase,
x23=dispatch, x24=th, w25=ins**; the next dispatch is
`ldr w25,[x20],#4; and x8,x25,#0xff; ldr x0,[x23,x8,lsl #3]; br x0`, and the int add is
`lsl #17; adds; b.vs; orr NAN_INT, x, lsr #17`. On x86-64 LLVM's preserve_none passes
arguments in r12, r13, r14, r15, rdi, rsi, … → **pc=r12, base=r13, kbase=r14, dispatch=r15,
th=rdi, ins=esi** [INFERENCE: confirm with `cargo x asm` on an x86-64 build].

**v1 — uniform trampoline (both drivers).** `JitEngine::enter(th, pc, base) -> u64` calls
`x2_jit_enter(th, base, mcode, kbase)` (hand-written, `global_asm!`, ~40 lines per ISA): C ABI;
saves callee-saved regs (arm64 x19-x28, d8-d15; x64 rbx rbp r12-r15), stores its `sp` into
`JitState.entry_sp`, loads the trace's pinned registers and branches to mcode. Trace pinned
registers: arm64 **BASE=x19, TH=x20** (x18 never touched: Darwin), x64 **BASE=rbx, TH=r12**
[PROPOSAL; callee-saved so helper calls preserve them]. All exits go through the common exit
handler, which after `jit_exit` resets `sp = entry_sp`, restores callee-saved regs and returns
`STEP_EXIT` (or `ERR`-style "raise pending") to the J handler, which then

- threaded: `become dispatch[th.pc]` with `base = th.base`, `kbase = kbase_of(base)`
  (exactly what `execute` does after a step exit, dispatch.rs:911-936), or tail-calls
  `raised` for a pending exception;
- match: returns `Ctl::Next`/`Ctl::Raise` with `st` refreshed from `th`.

Cost: one call/return frame per trace *entry*, nothing per iteration. Traces are callable from
Rust unit tests (`enter` is an ordinary function), which is the main reason to start here.

**v2 — direct threaded entry (optimisation, after M3).** `JLOOP` `become`s straight into mcode
with the six handler registers (pc, base, kbase, dispatch, th, ins); the trace keeps BASE/TH
where they arrive (x21/x24; r13/rdi→moved to a callee-saved reg), keeps DISPATCH (x23/r15),
treats pc/kbase/ins as free. Exits call Rust restore (C ABI; x19-x28 survive) and then perform
the threaded tail themselves: `mov x20, pc; mov x21, base; ldr x22, [func.kbase]; ldr w25,[x20],#4;
…; br x0`. LuaJIT's model (`JLOOP` → `br`, `vm_exit_interp` → dispatch). The match driver keeps
v1.

**Exit stubs [PROPOSAL]**: per-trace stub block at the end of the trace's mcode on both ISAs
(LuaJIT arm64 layout: `str lr,[sp]; bl exit_handler; movz w0,#trace_id; bl …` × nexits; x64:
`push imm32 exitno; jmp common_t` × nexits, `common_t: push imm32 trace_id; jmp
exit_handler`), avoiding x64's shared groups and the global `vmstate` coupling. Exit handler
(`global_asm!`, ~70 lines per ISA): save GPRs/FPRs to an `ExitState { gpr[32], fpr[32],
spill: *const u8 }` on the native stack, call `extern "C" fn x2_jit_exit(th, ex, trace,
exitno) -> u64`.

### 3.4 IR for x2

Keep LuaJIT's format: 64-bit `IrIns {op1:u16, op2:u16, t:u8, o:u8, prev|r,s:u16}`, biased refs
with constants below `REF_BIAS`, per-op CSE chains, guard bit in `t`, a second slot for 64-bit
constants. Rust: `#[repr(C)] struct IrIns` + `for_each_irop!` table (name, mode, op1/op2 kinds)
generating `IrOp`, mode table, dump names — the same pattern as `abi::for_each_op!`.

**Types (5 bits) and machine representation**

| IRT | Python | Register contents | Box to `Value` | Unbox (guarded) from `Value` bits |
|---|---|---|---|---|
| `NONE` | None | (constant only) | `0xfff9_8000_0000_0000` | `cmp v, #NONE` |
| `FALSE`,`TRUE` | bool | constant; dynamic results as `BOOL` | — | — |
| `BOOL` | bool | 0/1 in GPR | `orr TAG_BOOL, b` | `lsr #47` == bool tag, `and #1` |
| `INT` | int (immediate) | **payload << 17** (left-aligned, V4) | `orr TAG_INT, x, lsr #17` (1 insn) | tag check (`add t, K, v, lsr #47; cmp t, #2` covers int+bool, as the interpreter does), `lsl #17` |
| `FLT` | float | f64 in FPR | `fmov` (canonical NaNs only arise as canonical: inputs are canonical, hardware default NaNs are 0x7ff8…/0xfff8… which are floats under `TAGGED_MIN`) [INFERENCE: audit every FP op for payload-carrying NaNs] | `cmp v, TAGGED_MIN; b.hs exit; fmov d, v` |
| `STR LIST DICT TUPLE BIGINT FUNC` | exact builtin kinds | raw address (47 bits) | `orr TAG_k, p` | `lsr #47; cmp #tag_k`, `and #PAYLOAD_MASK` |
| `OBJ` | any other heap object | raw address | `orr TAG_OBJ, p` | tag check; its type is a separate guard (`FLOAD ty` + version) |
| `VAL` | unknown, passed through | NaN-boxed bits | identity | — |
| `PTR`, `I64`, `U32`, `U16`, `U8` | raw pointers / fields / versions | raw | not boxable (never in snapshots except PTR-as-frame data) | — |

Why left-aligned INT: add/sub/compare need no fix-up and overflow is the CPU V/OF flag (as the
interpreter's `int_add`, value.rs:279-287); and/or/xor work unchanged (low 17 bits stay 0); MUL
is `asr t, b, #17; mul; smulh; cmp hi, lo, asr #63` (arm64) / `sar; imul; jo` (x64); indexing
needs one `asr #17`. Every int47 converts to f64 exactly, so `int op float` is `scvtf` + FP op
with no guard. `VAL` is the key difference from LuaJIT: values the trace only moves (stored,
returned, passed as arguments, compared by identity) need no type guard, matching the
recorder's "pass through unguarded" rule (jit.md:235-241).

**Opcodes (~95)**

| Group | Ops |
|---|---|
| guards/compares | `LT GE LE GT ULT UGE ULE UGT EQ NE` (LuaJIT order, `^1` flips sense, `^4` unordered for FLT), `ABC` (bounds: `idx <u len`) |
| misc | `NOP BASE LOOP PHI USE RENAME POLL` (`POLL` = load `th.poll`, guard 0, exit with service), `TH` (pinned thread pointer) |
| constants | `KPRI` (None/True/False/UNBOUND/NO_SELF/MISSING), `KINT` (shifted int47), `KFLT`, `KOBJ` (heap pointer + kind; rooted), `KPTR` (non-GC address: cache record, slot pointer, `*const Ins`), `KVAL` (raw `Value` bits), `KI64`, `KSLOT` |
| int | `ADD SUB MUL NEG` + `ADDOV SUBOV MULOV NEGOV`, `FLOORDIV MOD` (inline sequences with Python sign fix-up; divisor≠0 guard emitted separately), `BAND BOR BXOR BNOT BSHL(OV) BSAR`, `MIN MAX`, raw `ADDP` for pointer arithmetic |
| float | `FADD FSUB FMUL FDIV FNEG FABS FMIN FMAX FSQRT FPMATH(lit fn)`, `FMOD FPOW` → helper calls |
| conversions | `CONV` (INT→FLT, BOOL→INT, FLT→INT guarded exactness), `BOX` (t → VAL), `UNBOX` (VAL → t, guard), `TYPEOF` (OBJ → type pointer, = `FLOAD obj, HDR_TY`) |
| refs | `SREF` (frame slot address), `FREF obj, field`, `AREF items, idx` (×8), `IREF obj, idx` (instance inline value) |
| loads | `SLOAD slot, flags` (typed; guard = typecheck+unbox; flags PARENT/INHERIT/READONLY), `FLOAD obj, field` (named field table like `IRFLDEF`: `HDR_TY HDR_GC TYPE_VERSION LIST_LEN LIST_ITEMS TUPLE_LEN TUPLE_ITEM0 DICT_KEYS_VERSION FUNC_VERSION FUNC_CODE FUNC_CLOSURE CELL_VALUE RANGEIT_{CUR,STOP,STEP} SEQIT_{INDEX,SEQ} …`), `ALOAD aref`, `ILOAD iref`, `XLOAD ptr, flags` (raw memory: cache fields, `GlobalCache.slot` value, `th` fields) |
| stores | `ASTORE ISTORE FSTORE XSTORE` (same order as loads, LuaJIT `IRDELTA_L2S`) |
| barrier | `OBAR owner` (inline `ldrb [owner,#8]; tbnz #0` → out-of-line helper; gc.md:62-88) |
| allocation (sinkable) | `NEWOBJ type, ninline` (instance with inline values), `NEWTUPLE n`, `NEWLIST n`, `NEWCELL`, `NEWRANGEIT`; non-sunk ones lower to `CALLA` of the allocator |
| calls | `CARG` chains, `CALLN` (pure: no alloc/raise/GC), `CALLA` (may allocate → GC; publishes pc/base), `CALLR` (may raise: result `ERR` → raise-exit), `CALLG` (generic interpreter step, §4.1), `CALLS` (side effects on visible memory) |

Snapshots are side data as in LuaJIT (`SnapShot` + `SnapEntry` map; §3.6).

### 3.5 Recorder and per-opcode lowering

The IR recorder runs at the same hooks as the text recorder (`record::before`/`after`,
record.rs:611-940) and reuses its termination rules (jit.md:166-184; `MAX_DEPTH`=3,
`MAX_INSTRUCTIONS`=1000; record.rs:47-50). `before`: decode canonical instruction, take the
snapshot (state *before* the instruction: exit PC = the instruction, jit.md:269-276), read site
records for guard constants, emit pre-guards. `after`: emit the operation using the observed
outcome (branch direction, result kind, overflow did not happen). Slot map exactly as LuaJIT:
`slot[]` of TRefs over a linear slot space starting at the loop frame, `base` offset per
inlined frame (F2 zero-copy calls: callee `BASE = caller BASE + B`, frames-calls.md:21).

| Bytecode (canonical / quickened form in place) | IR |
|---|---|
| `MOVE COPY_RANGE LOAD_CONST LOAD_SMALLINT LOAD_NONE LOAD_BOOL CLEAR NOP` | slot renames / constants; no code |
| `LOAD_LOCAL DELETE_LOCAL` (checked locals) | `NE slot, UNBOUND` guard |
| arithmetic VV/VK/KV and in-place forms, int×int | `INT` ops with `*OV` guards (`no int overflow`), divisor guard for `// %` |
| … float/int mixes | `CONV` + `F*`; `/` → `FDIV` + `NE div, 0.0` guard |
| … other kinds (str `+`, bigint, instances) | `CALLR` helper for exact str/list concat; else `CALLG` |
| `CMP_*`, `BR_CMP_VV/VK`, `BR_TRUE/FALSE`, `NOT`, `BOOL` | typed compare guard in the observed direction (`branch taken (exit: pc OTHER)`); truth of known kinds inline (int≠0, flt≠0.0, len≠0 for exact containers, `quick_truth`, ops/control.rs:93-126); unknown → `CALLG` |
| `CMP_IS(_NOT)` | `EQ/NE` on boxed bits (or typed refs of the same kind) |
| `JMP` back to header | `LOOP` + `POLL` |
| `LOAD_GLOBAL_CACHED` | `XLOAD globals.keys_version` guard (`EQ K`) [+ builtins version], `XLOAD KPTR(slot)` value (live value reloaded, caches.md:89-96) |
| `LOAD_ATTR_DICT / _SLOT / _NAMESPACE / _CLASS / _MODULE / _POLY` | `TYPEOF` → `FLOAD TYPE_VERSION` `EQ K` (versions are globally unique, caches.md:84-88, so one compare proves the type), then `ILOAD`/`FLOAD field` + `NE UNBOUND`, or `KOBJ cached` (class attribute), module: keys-version guard + `XLOAD` |
| `STORE_ATTR_DICT / _SLOT` | same guards, `ISTORE/FSTORE` + `OBAR` |
| `LOAD_METHOD_FUNC / _POLY / _MODULE` | type-version guard + shadow guard (`attrs::method_hit` checks), method = `KOBJ`; no bound method object (F6) |
| `GET_ITEM_LIST_INT / TUPLE_INT` | kind guard, `FLOAD LEN`, index normalisation (negative → +len), `ABC`, `FLOAD ITEMS`, `ALOAD` → `VAL` (or typed with guard when the next use needs it) |
| `SET_ITEM_LIST_INT` | same + `ASTORE` + `OBAR list` |
| `GET_ITEM_DICT`, `SET_ITEM_DICT`, `GET_ITEM_STR_INT` | `CALLR`/`CALLA` helpers (hashing of exact str/int keys never runs Python) |
| `GET_ITER` on range/list/tuple | `NEWRANGEIT`/`CALLA`; sinkable when the iterator dies in the trace |
| `ITER_NEXT_RANGE` | `FLOAD CUR, STOP, STEP` (iterator object loop-invariant → hoisted), compare guard (exit = exhaustion), `FSTORE CUR+STEP`, item = `CUR` as `INT` |
| `ITER_NEXT_LIST / _TUPLE` | `FLOAD SEQIT_INDEX`, `FLOAD seq LEN` (tuple: invariant), guard `idx < len`, `ALOAD`, `FSTORE idx+1` |
| `ITER_NEXT_NATIVE` (enumerate, zip, dict, map …) | v1: `CALLA iternext` → `VAL`/`MISSING` guard; v2: inline `enumerate`/`zip` as inner-iterator step + `NEWTUPLE` (sunk by the following `UNPACK`) |
| `ITER_NEXT_GEN`, `YIELD`, `SEND` | abort (as LuaJIT: coroutines NYI) |
| `UNPACK` of exact tuple/list | length guard + loads; of a `NEWTUPLE` in the trace: forwarded, no loads |
| `CALL_PY_EXACT / CALL_METHOD_PY_EXACT / CALL_KW_PY_EXACT` | inline: guard callee `EQ KOBJ` + `FLOAD FUNC_VERSION EQ K` (defaults/kwdefaults/code assignment bump it, caches.md:97-98); defaults = constants of the guarded tuple; keyword permutation (`CallCache.perm`) is a record-time slot rename; push virtual frame (`base += B`); callee `ENTER` = UNBOUND constants for non-parameter locals |
| `RETURN / RETURN_NONE` in an inlined frame | rename result into caller's `ret_dst`, pop virtual frame; in the loop frame → abort (`loop frame left`) |
| `CALL_NATIVE` / `CALL_METHOD_NATIVE` / `CALL_BUILTIN_TYPE` | whitelist recorders (LuaJIT `lj_ffrecord.c` analog): `len`, `abs`, `min/max` (numbers), `math.*` → `FPMATH`/`CALLN`, `isinstance` (type guard → constant), `list.append` (`CALLA`, or inline when capacity allows), `float()/int()` conversions; others `CALLG` |
| class call with Python `__init__` (`CONT_INIT`) | `NEWOBJ` + inlined `__init__` frame whose `STORE_ATTR_DICT` become `ISTORE`s into the new object (sinkable) |
| `LOAD_CELL / STORE_CELL` | `FLOAD/FSTORE CELL_VALUE` (+ `OBAR`), cell identity constant under the function guard |
| `BUILD_TUPLE / BUILD_LIST` small | `NEWTUPLE/NEWLIST` + stores (sinkable) |
| `BUILD_STR`, `FORMAT_VALUE`, `MAKE_FUNCTION`, `IMPORT_*`, `RAISE`, `EXC_*`, `WITH_*`, `MATCH_*` | `CALLG` (or abort when inside an inlined frame, §4.1) |
| `ENTER` (function traces) | stack/recursion pre-check at trace entry |

### 3.6 Snapshots, exits and re-entry for x2 frames

**Snapshot contents.** `SnapShot { mapofs, ref, mcofs, nent, nframes, count, pc: u32
(word offset in the innermost frame's code) }` and entries `slot:u16 | flags:u8 | ref:u16` (x2
frames can exceed 255 slots; `SnapEntry` becomes u64 or `slot` is limited to 65535 relative to
the loop frame [PROPOSAL: 64-bit entries `slot:24 flags:8 ref:16 spare:16`]). Per inlined frame
a frame record `{ slot offset of callee BASE, function: KOBJ ref, ret: *const Ins (after the
call's X word), info: FrameInfo(ret_dst, flags, nargs) }`. Slots included: the live set
(codegen.md:174-204) of the snapshot PC for the innermost frame and, for each caller, the live set
of its resume PC minus `ret_dst` — `record::snapshot` computes the same frame chain today with
live tops (record.rs:481-511). Fixed slots `0..nlocals` are always in the set but unmodified
`SLOAD`s get `NORESTORE` (LuaJIT rule, lj_snap.c:85-100). Constants restore without registers.
Sunk allocations are referenced like LuaJIT's `RID_SUNK`.

**Restore (`x2_jit_exit`)**, generalising jit.md §6 (259-284):
1. for the loop frame and each inlined frame: write the four header words exactly as
   `frame::enter_py` would (`CallerBase`, `FrameRet(ret, PY)`, function, `FrameInfo`; F2/F4,
   frame.rs:1-60) and the live slots, boxing by IR type from `ExitState` registers/spills
   (RENAME-aware like `snap_restoreval`); unsink allocations (allocate, fill, `OBAR` not needed:
   young);
2. `th.depth += nframes`; raise the high-water mark (`frame::note_top`) to the innermost frame's
   top; the stack and recursion checks were done at trace entry for the trace's maximum depth
   (`base + topslot*8 + 4 <= stack_end`, `depth + maxframes <= recursion_limit`; LuaJIT's
   `asm_stack_check`);
3. publish `th.pc = code.at(snap.pc)`, `th.base = innermost BASE`;
4. bookkeeping: `count++`, hot exit → schedule a side trace at that PC; `POLL` exit → call
   `service_poll` (else the J handler would re-enter the trace forever; LuaJIT does the same
   for GC exits, lj_trace.c:956-959); raise-exit → leave the pending exception and return the
   "raise" word so the driver unwinds from `th.pc` (the instruction that raised, with the
   pre-instruction state: identical to the interpreter's `slow!` returning `ERR`).

**Re-entry** = the driver continues at `(th.pc, th.base)` with `kbase_of(base)`: the
interpreter re-executes the guarded instruction (guards precede visible effects, D8). This is
the `--step-reenter` property, so exits need no per-opcode logic.

**Generator frames**: a loop inside a running generator body is an ordinary stack frame (the
image is copied onto the stack on resume, F8, frames-calls.md:27), so traces work unchanged;
the slot-0 generator object is a fixed slot. A `YIELD` in the loop body aborts (`loop frame
left`, jit.md:172).

**Side traces**: start recording at the exit PC with the parent snapshot replayed. v1
simplification: the side-trace head contains the parent snapshot's stores (generated from the
parent's register/spill map, like `asm_stack_restore`), the side trace body `SLOAD`s from the
frame — no register coalescing (`asm_head_side` is LuaJIT's hardest part, lj_asm.c:1942-2112).
Patch the parent's exit branch (arm64 `b.cond` ±1 MB or the stub's `b`; x64 `jcc rel32`) as
`lj_asm_patchexit`.

### 3.7 Helper calls (slow-path C ABI) and state sync

Every slow path is already `extern "C" fn(th, …) -> u64` (dispatch.md D3) — the IR calls them
directly. The helper table (`helpers.rs`, LuaJIT `IRCALLDEF` analog) declares per helper:
`fn` pointer, argument IR types, result type (`VAL`, `INT`, `FLT`, `I64`), and effects:

| Class | May | Trace emits around the call |
|---|---|---|
| `N` pure | nothing | plain call; caller-saved regs evicted (`ra_evictset(RSET_SCRATCH)`) |
| `A` alloc | allocate → minor/major GC; no Python, no raise except `MemoryError` | publish `th.pc` (constant `*const Ins` of the instruction, or of the innermost *real* frame's current call when inside inlined frames) and `th.base` (loop frame); result `ERR` → raise-exit |
| `R` raise | raise (TypeError, ZeroDivision, …) | as `A`; `ERR` → raise-exit |
| `G` generic/reenter | run Python, read/write any frame or object, change dispatch mode | §4.1 `CALLG` protocol |

Why `A` is safe without writing frame slots: the GC's precise scan uses `live_top(th.pc)` of the
published frame (vm.md:208-236); every slot the trace will still `SLOAD` is live at that PC
(liveness), stale slots hold values "written since the last collection or reported", and values
only in trace registers/spill slots are found by the conservative scan, which accepts raw
addresses as well as NaN-boxed words (heap-gc.md:19; callee-saved regs spilled by ADR 0001).
Inlined frames do not exist in memory, so the scanner overwrites their area with `None`
harmlessly — the trace never loads slots it did not write there. Finalizers/weakref callbacks
run only at polls (gc.md (d)), never inside an allocation, so `A` helpers run no Python.

### 3.8 GC interaction

- **Constants embedded in mcode** (`KOBJ`: types, functions, defaults, cached methods, interned
  strings): each trace owns a `Box<[Value]>` registered as a `RootRange` on the thread
  (`Thread::link_roots`, thread.rs:9-60, 167-190) — or traced through a `Gc<TraceObj>` heap
  object referenced from the code's side table. The trace also roots its code objects
  (`startpt` analog).
- **Write barrier** in traces: `OBAR owner` after every heap-reference store into a heap object
  (gc.md G3, 62-88): `ldrb w,[owner,#8]; tbnz w,#0,slow` / `test byte [owner+8],1; jnz slow`,
  slow = out-of-line call to the remembered-set append (never collects, never runs Python,
  so no exit or state sync). FOLD: drop `OBAR` on an allocation of this trace with no
  allocation/`A`/`G` call in between (gc.md "initialising stores"); CSE `OBAR` on the same owner
  until the next `A`/`G` call or `LOOP` (LuaJIT `barrier_tab` rule, lj_opt_fold.c:2443-2452). Stack
  slot stores need none (G3).
- **Poll**: `POLL` at the loop back edge (after `LOOP` body, before the back branch): `ldr w,
  [th, #poll]; cbnz w, exit_loopsnap` (D5; `Thread.poll` at offset 16, thread.rs:79-104).
  Collections otherwise happen only inside `A` helpers.
- Conservative scan floor: traces run below the driver's native frame, so a collection inside a
  helper sees the trace's spill area (it lies between the helper frame and the stack base)
  [INFERENCE: holds as long as the spill area is on the native stack, which §3.3 guarantees].

### 3.9 Invalidation

No global flush for semantic changes: every speculation is a guard on data that changes when
the assumption breaks (versions, tags, identities; caches.md:84-104). Remaining cases:

| Event | Action |
|---|---|
| `sys.settrace` / `setprofile` / `sys.monitoring` on (`VmThread::set_tracing`, state.rs:594-599) | set `JitState.inhibit`; J handlers stop entering; any running trace exits right after the `CALLG` that ran the Python code (check `inhibit` after every `G` call) — such calls are the only way Python runs from a trace |
| `--deopt-stress` | STRESS-table J entries refuse to enter on the coin; recorder unaffected |
| code object unloaded | traces rooted → never collected in v1; flush-all when `maxtrace`/`maxmcode` hit (LuaJIT behaviour) |
| `Function.__code__`/defaults change, class mutation, dict key changes | version guards fail → exits → hot exits → side traces or re-record; after N failures blacklist the trace's start (penalty) and unpatch |
| frame introspection writes (`f_locals` proxy writes fast locals, PEP 667) | only possible inside `G` calls: the slot map is cleared after every `G` call (all later reads re-`SLOAD` with guards) |
| `--jit-stress` | §5.5 |

### 3.10 Platform

- **macOS arm64**: `mmap(PROT_READ|PROT_WRITE|PROT_EXEC, MAP_PRIVATE|MAP_ANON|MAP_JIT)`;
  `pthread_jit_write_protect_np(0)` before writing / patching, `(1)` after (per thread — the
  VmThread's own OS thread); `sys_icache_invalidate(start, len)` after writing. Ad-hoc signed
  dev builds need no entitlement; hardened-runtime builds need
  `com.apple.security.cs.allow-jit` (jit.md:316-322). Mirrors lj_mcode.c:117-160.
- **Linux**: `mmap(RW)` → write → `mprotect(RX)`; arm64 `__clear_cache` (or `dc cvau`/`ic ivau`
  loop); x86 nothing.
- **Placement / ranges**: arm64 `b/bl` ±128 MB, `b.cond/cbz` ±1 MB, `tbz` ±32 KB; x64 rel32
  ±2 GB. Keep all mcode areas in one ±128 MB window (LuaJIT `mcode_setrange`) so traces link
  directly; call Rust helpers and the exit handler through absolute addresses (`movz/movk ×4;
  blr` or a per-area literal pool; x64 `mov rax, imm64; call rax`) — macOS will not place memory
  near the binary (lj_mcode.c:316-318). Exit stubs at the end of each trace keep guard branches
  short.
- **x86-64 under Rosetta 2**: `cargo test -p jit --target x86_64-apple-darwin` runs the test
  binary translated; RWX/`mprotect` JIT code is supported by Rosetta (it retranslates written
  pages) [INFERENCE]; restrict the encoder to SSE2–SSE4.1 (no AVX dependence) and keep
  performance gates on native hardware (Linux x86-64 box) since Rosetta timings are not
  representative.

---------------------------------------------------------------------------------------------

## 4. Why Python is harder than Lua here, and v1 answers [PROPOSAL]

### 4.1 Generic fallback for every opcode: `CALLG` (interpreter step from a trace)

LuaJIT aborts on anything it cannot record (NYI). Python has ~200 opcodes with protocol
fallbacks; aborting on each would keep most real loops out of traces. x2 has a unique tool:
`--step-reenter` proves that running *one* instruction through the stepping handler and
re-entering is exact (jit-room.md item 2). Proposal:

- `CALLG pc` = sync, then `extern "C" fn x2_jit_step(th, pc, base) -> u64`, which runs exactly
  one instruction through its `STEPPING` handler (dispatch.rs:526-561: publishes the next
  boundary and returns `STEP_EXIT`), and returns.
- **Sync before**: write back every live register of the loop frame into its slots (the live set
  at `pc`), publish `th.pc/base`. v1 only allows `CALLG` at depth 0 (no inlined frames);
  inside inlined frames the recorder aborts (`NYI generic in inlined frame`) — v2 materialises
  the inlined frames (the same code as exit restore) and continues.
- **Check after**: guard `th.pc == next pc expected` and `th.base == loop base`; mismatch (it
  called into a Python frame, raised and unwound, jumped) → *sync exit*: state is already in
  memory, so the exit restores nothing and resumes at `(th.pc, th.base)`. Also guard
  `JitState.inhibit == 0`.
- **Reload after**: clear the slot map; later reads re-`SLOAD` (type-guarded) — the step may
  have rebound any local (slow.rs:40-45 rule "re-read any register after a slow path").
- Cost: one memory round trip of the live registers + one stepping call; acceptable for cold
  instructions inside otherwise hot loops; penalise traces whose `CALLG`s dominate.

### 4.2 Exceptions

Exit before any raising operation: guards (`no int overflow`, `divisor nonzero`, bounds, type)
are emitted before the effect, so the interpreter re-executes and raises with the correct PC,
traceback and handler (jit.md:279-284). Helpers that raise return `ERR` → raise-exit (§3.6
step 4). Compiled code never unwinds (panic = abort in release, Cargo.toml:159-163; helpers
never unwind across mcode). `try` blocks inside traces need nothing: the exit PC lies inside
the region and the unwinder finds the handler.

### 4.3 Calls

- Exact-arity Python functions: inlined (§3.5), ≤ 3 levels (recorder `MAX_DEPTH`).
- Defaults: constants from the version-guarded function; `CALL_KW_PY_EXACT`: record-time
  permutation. `*args/**kwargs`, `CALL_EX`, binder paths (F7): v1 `CALLG` at depth 0
  (the call itself then pushes a frame → sync exit; the callee's own loops get their own traces).
- Closures: cells are objects reached from the guarded function's closure tuple → constants;
  values via `FLOAD CELL_VALUE` each access.
- Generator *creation* (`call::generator_from_window`): `CALLA`; *resumption*: abort.
- Recursion: no down-/up-recursion traces in v1 (inner backward jump in a recursive callee
  aborts as "inner loop"); recursive calls deeper than `MAX_DEPTH` abort.
- Bound methods: `LOAD_METHOD_*` + `CALL_METHOD_*` never materialise them (F6); a `method`
  object called via `CALL_PY_EXACT` (`PY_BOUND` plan) unpacks `__func__`/`__self__` with guards.

### 4.4 Attribute lookup

The quickened form in place *is* the type profile: the recorder emits the guards of the form
(`site attr#i type_version=V`, jit.md:229-234), never re-implements MRO lookup. Megamorphic
(canonical form after warm-up) → `CALLG` (attribute load can run descriptors/`__getattr__`).
Properties (`LOAD_ATTR_PROPERTY`): inline the getter as a frame (it is a plain Python function
of arity 1). `__slots__`: `FLOAD` of the field.

### 4.5 `for` over iterators

range/list/tuple: fully inlined (§3.5), iterator state via `FLOAD/FSTORE` (the per-iteration
store of the index is cheap; v2 could virtualise it into the snapshot). `ITER_NEXT` jumps
*backwards* to the body (codegen.md:327), so the trace header is the body's first instruction
and the exhaustion path is the guard's exit. `dict` iteration: `CALLA` (dict iterators check
for mutation themselves). `enumerate/zip`: v1 helper, v2 inline + tuple sinking (key for
nbody's `for k, d in enumerate((dx, dy, dz))`, phase9-recordings.md:31-42). Generators: abort.

### 4.6 Integers

Immediate ints are 47-bit (value.rs:100-103); overflow → exit, the interpreter promotes to
bigint (V3: a BIGINT never holds an immediate-range value). A loop whose values really grow
keeps exiting → side trace with `BIGINT` kind → its arithmetic is `CALLA` helpers. Bool
operands are ints (`is_int_or_bool`, one compare, value.rs:262-267): `CONV BOOL→INT` is free
(`lsl #17`).

### 4.7 `is` and truthiness

`is` = bit equality of `Value`s (V6) → compare boxed words (typed operands of different kinds
fold to a constant). Truthiness: inline for int/float/bool/None/exact containers
(`quick_truth`), `CALLG` otherwise (`__bool__`/`__len__` may run Python).

### 4.8 Strings

Strings are immutable heap objects; concatenation/formatting allocate → `CALLA/CALLR`
helpers. `str` equality with interned constants: pointer compare first, `CALLN` compare
otherwise. `GET_ITEM_STR_INT`, `ITER_NEXT_STR`: helpers (UTF-8 indexing, unicode crate).

### 4.9 Class instantiation

`C(a, b)` with a Python `__init__` is a `CONT_INIT` continuation in the interpreter
(vm.md §3.1). In the trace: guard the class's version and `CallCache.init` identity,
`NEWOBJ` (instance with inline values for the class's split keys, caches.md:106-110), inline
`__init__` (depth +1), its `STORE_ATTR_DICT`s become `ISTORE`s into the new object. If the
object does not escape the trace (temporary vectors, as in raytrace/nbody/float_ops) allocation
sinking deletes it and exits rebuild it (`snap_unsink` analog). Finalizer registration
(`__del__`) and weakrefs disable sinking (allocation must be real).

### 4.10 Things Lua does not have that the snapshot must respect

Fixed slots are always live (introspection; codegen.md:186-195); `UNBOUND` locals in inlined
frames must be restored; the K-block/function per frame (header `func` slot) must be restored
for `kbase_of`; `th.depth` must count inlined frames on exit; module/class bodies (no
`OPTIMIZED`, `LOAD_NAME` via a mapping) → v1 does not compile loops in code without
`OPTIMIZED` (module-level loops are common in scripts: v2 via `LOAD_NAME` = dict lookup helper
with keys-version guard).

---------------------------------------------------------------------------------------------

## 5. Slicing proposal [PROPOSAL]

### 5.1 New crate `crates/jit` (depends on abi, gc, objects, vm, compiler)

`vm` cannot depend on `jit`. `vm` defines a trait in one new file and calls it through a
`&'static dyn JitEngine` stored in `VmThread`; `cli` registers the engine at start-up (as
builtins are registered: one line in `crates/cli/src/main.rs`).

| Module | Contents | est. Rust LOC | LuaJIT counterpart |
|---|---|---:|---|
| `ir/mod.rs, ir/ops.rs, ir/types.rs, ir/buf.rs` | `IrIns`, refs, `for_each_irop!`, modes, types, buffer, constant interning (`lj_ir_k*`), CSE chains, `emit` | 1500 | lj_ir.h, lj_ir.c |
| `ir/dump.rs, ir/parse.rs` | text format (dump and parse, for golden tests; `-jdump` analog) | 700 | jit/dump.lua |
| `ir/interp.rs` | **reference IR interpreter** (executes IR + guards + snapshots on a fake frame) — oracle for every pass and backend | 900 | — |
| `ir/verify.rs` | SSA/type/mode checks after each pass (debug) | 300 | `rec_check_ir` |
| `opt/fold.rs` | FOLD rules (rule table macro), CSE, ABC elimination | 2500 | lj_opt_fold.c |
| `opt/mem.rs` | alias analysis, load forwarding, DSE, `OBAR` rules | 1100 | lj_opt_mem.c |
| `opt/loop.rs` | copy-substitution, PHIs, snapshot substitution, undo | 600 | lj_opt_loop.c |
| `opt/dce.rs, opt/sink.rs` | DCE; allocation/store sinking | 500 | lj_opt_dce.c, lj_opt_sink.c |
| `snap.rs` | snapshot build/merge/purge with live sets, frame records | 700 | lj_snap.c (capture part) |
| `record/mod.rs` | recorder state machine, slot map, frames, termination, `RecordSink` impl | 1800 | lj_record.c core |
| `record/arith.rs, record/control.rs` | arithmetic, compares, branches, truthiness, `LOOP`/`POLL` | 1200 | lj_record.c arith/comp |
| `record/access.rs` | globals, attributes, items, cells | 1400 | lj_record.c index |
| `record/calls.rs` | inlining, returns, class instantiation, native whitelist | 1600 | lj_record.c calls + lj_ffrecord.c |
| `record/iter.rs, record/generic.rs` | iterators; `CALLG` protocol | 900 | — |
| `helpers.rs` | helper table + effect flags | 500 | lj_ircall.h |
| `asm/mod.rs, asm/ra.rs, asm/snap.rs, asm/phi.rs` | backward pass, register allocator, snapshot allocation, PHI shuffle, RENAME, `Backend` trait | 2600 | lj_asm.c |
| `asm/arm64.rs, emit/arm64.rs, target/arm64.rs` | arm64 backend, encoder, regs, ExitState, exit stubs, patching | 3600 | lj_asm_arm64.h, lj_emit_arm64.h, lj_target_arm64.h |
| `asm/x64.rs, emit/x64.rs, target/x64.rs` | x86-64 backend, encoder | 4200 | lj_asm_x86.h, lj_emit_x86.h, lj_target_x86.h |
| `entry/arm64.s, entry/x64.s` (via `global_asm!`) | `x2_jit_enter`, `x2_jit_exit_handler` | 250 | vm_*.dasc JIT parts |
| `mcode.rs` | areas, ranges, W^X, icache, patch transactions | 500 | lj_mcode.c |
| `exit.rs` | snapshot restore into x2 frames, unsink, exit counters, raise/poll exits | 900 | lj_snap.c restore, lj_trace_exit |
| `trace.rs` | lifecycle, penalties, side traces, linking, J-byte patching, flush | 1000 | lj_trace.c |
| `engine.rs` | `JitEngine` impl, options, stats, `--jit-dump` | 500 | lib_jit.c |

Total ≈ 30k lines (LuaJIT ≈ 20k C; Rust plus tests infrastructure is larger).

### 5.2 Hooks outside `crates/jit` (one owner: the Runtime slice)

| File | Change |
|---|---|
| `crates/abi/src/opcodes.rs` | `pub const JLOOP: u8 = 0xe0; pub const JENTER: u8 = 0xe1;` (not `Op`s) |
| `crates/vm/src/jit_api.rs` (new) | `trait JitEngine { trip, enter, record_sink, on_quicken_rewrite, inhibit, … }`; `pub` re-exports of the helpers traces call (slow paths, allocators, `frame::*` header constructors, `stepping` entry) so `jit` needs no other vm visibility changes |
| `crates/vm/src/dispatch.rs` | `JLOOP/JENTER` entries in every table (THREADED/STRESS/COUNTING enter; STEPPING/RECORDING/TRACING run `saved`), match-driver arm, `x2_jit_step` (one instruction through `STEPPING`) |
| `crates/vm/src/record.rs` | `RecordSink` trait; text recorder becomes one implementation; `before/after` call the active sink |
| `crates/vm/src/hot.rs` | `loop_trip`/`entry_trip` call the engine when present |
| `crates/vm/src/state.rs` | `jit: Option<&'static dyn JitEngine>`, `JitState` pointer, `VmConfig` flags (`--jit`, `--jit-stress`, `--jit-dump`, `--jit-hot-exit`), inhibit on `set_tracing` |
| `crates/vm/src/quicken.rs` | `rewrite`: J byte → update saved byte through the engine |
| `crates/cli/src/main.rs`, `xtask` | flag parsing, engine registration; `cargo x corpus --jit/--jit-stress`, `cargo x jit-golden` |
| `docs/contracts/jit.md` | new §§ for the IR, helpers, exits (contract owner: IR slice) |

### 5.3 Waves and owners (≈10 engineers, disjoint files)

**Wave 0 (2-3 days, 2 people, blocks everyone):** IR contract (`docs/contracts/jit-ir.md`:
opcode table, types, value representation, snapshot format, helper flags, `Backend` trait,
`ExitState` layout, `JitEngine` trait) + `ir/mod.rs…buf.rs` + `ir/dump.rs/parse.rs`.

**Wave 1 (parallel; each slice owns only its files):**

| # | Slice | Files | Depends on |
|---|---|---|---|
| 1 | IR core follow-up | `ir/interp.rs`, `ir/verify.rs` | W0 |
| 2 | FOLD + CSE + ABC | `opt/fold.rs` | W0 (tests via `ir/parse`, `ir/interp`) |
| 3 | Memory opts, DCE, sinking | `opt/mem.rs`, `opt/dce.rs`, `opt/sink.rs` | W0 |
| 4 | Loop opt + snapshots | `opt/loop.rs`, `snap.rs` | W0 |
| 5 | Recorder core/arith/control + vm `RecordSink` | `record/mod.rs`, `record/arith.rs`, `record/control.rs`, `vm/src/record.rs` | W0, `JitEngine` trait |
| 6 | Recorder access/calls/iter/generic + helper table | `record/access.rs`, `record/calls.rs`, `record/iter.rs`, `record/generic.rs`, `helpers.rs` | W0; slot-map API of #5 (agreed in W0) |
| 7 | arm64 encoder + backend | `emit/arm64.rs`, `asm/arm64.rs`, `target/arm64.rs`, `entry/arm64` | `Backend` trait |
| 8 | x86-64 encoder + backend | `emit/x64.rs`, `asm/x64.rs`, `target/x64.rs`, `entry/x64` | `Backend` trait |
| 9 | Assembler core / register allocator | `asm/mod.rs`, `asm/ra.rs`, `asm/snap.rs`, `asm/phi.rs` | `Backend` trait (tests with a mock backend that prints pseudo-assembly, then arm64) |
| 10 | Runtime: mcode, exits, trace lifecycle, engine, all vm/abi/cli hooks, stress modes | `mcode.rs`, `exit.rs`, `trace.rs`, `engine.rs`, `vm/src/{jit_api,dispatch,hot,state,quicken}.rs`, `abi/src/opcodes.rs`, cli, xtask | W0 |

Encoders (7, 8) start immediately with their oracle harness (no IR needed); 9 and 7 converge
at M1; 5/6 produce IR dumps checked by `ir/interp` long before machine code exists.

**Wave 2:** v2 items — side-trace register coalescing, direct threaded entry, `enumerate/zip`
inlining, `CALLG` inside inlined frames, function traces (`JENTER`), module-level loops.

### 5.4 Unit-test strategy per module

| Module | Tests |
|---|---|
| `emit/arm64`, `emit/x64` | Table-driven: every emitted form × representative operands (all registers incl. x18/r12/r13 special cases, immediates at encoding boundaries) → bytes compared with goldens produced by the **system assembler as oracle** (`clang -c -target arm64-apple-macos` / `-target x86_64-apple-macos -masm=intel` on generated `.s`, or `llvm-mc -show-encoding`); goldens checked in, regenerated by `cargo x jit-golden`, so CI needs no clang. Branch-range edge cases (imm19/imm14/imm26, rel8/rel32). |
| `ir/*` | dump→parse round trip; verifier negative tests |
| `opt/fold` | golden IR text in → IR text out per rule; differential: random small IR programs through `ir/interp` before/after FOLD must agree on results and on which snapshot exits |
| `opt/mem`, `opt/loop`, `opt/sink`, `opt/dce` | same golden + differential scheme; loop opt also checks PHI count and that the body has no invariant guards |
| `snap` | live-set filtering, merge rules, frame records vs `record::snapshot` text on recorded kernels |
| `record/*` | run Python snippets under `--jit-dump=ir` (record only, no asm): golden IR; cross-check guards against the Phase 9 text recorder for the five kernels (phase9-recordings.md); `ir/interp` replays the recorded trace on the frame captured at recording start and must reproduce the interpreter's slot values after one iteration |
| `asm/*` + backend | IR → mcode → **executed natively** via `x2_jit_enter` against a synthetic frame; result compared with `ir/interp`; all guards exercised by forcing each exit; register-pressure tests (more live values than registers → spills, rematerialisation); PHI cycle tests. arm64 natively; x86-64 with `cargo test -p jit --target x86_64-apple-darwin` (Rosetta 2) plus a Linux x86-64 CI job |
| `mcode` | allocate/write/execute/patch cycles; W^X state after every transaction; range constraint |
| `exit` | construct frames + `ExitState`, restore, compare stack words, headers, `th.depth`, high water with what `frame::enter_py` + interpreter produce |
| `trace` | lifecycle unit tests with a stub recorder/assembler: penalties → blacklist, side-trace trigger at `hotexit`, flush/unpatch restores bytes |
| end to end | `cargo x corpus --jit` and `--jit-stress`, both drivers, both ISAs; output identical to the interpreter (the corpus' oracle outputs) |

### 5.5 Milestones and gates

| M | Content | Gate (measurable) |
|---|---|---|
| M0 | encoders + mcode | both encoders pass oracle goldens (≥ 500 forms each); a hand-assembled function (`add x0,x0,x1; ret` / x64 equivalent) allocated with W^X, executed, patched, re-executed on arm64 and under Rosetta |
| M1 | hand-built IR → mcode | `count_loop` written as IR by hand (SLOADs, ADDOV×2, LT, LOOP, PHI, POLL) assembles and runs through `x2_jit_enter` on a synthetic frame; every guard's exit restores the expected frame; both ISAs |
| M2 | first real trace | `bench/count_loop.py` under `--jit`: one trace, `end loop closed`, output identical, loop runs in mcode (exit count 1); ≥ 4× faster than the threaded interpreter (threaded 2.7-3.6 ns/iteration, ADR 0019); `cargo x corpus --jit` green (everything else falls back); `--step-reenter`, `--deopt-stress`, settrace tests green with `--jit` |
| M3 | float kernels | nbody, spectral_norm, float loops in fannkuch: FLT unboxing, list item loads/stores with `OBAR`, side traces, ABC, loop PHIs; gate: ≥ 3× on nbody and spectral_norm vs threaded; `--jit-stress` corpus green for int/float-only programs |
| M4 | attribute/call kernels | method_calls, attr_access, float_ops (`normalize`/`maximize` inlined), richards (polymorphic → side traces), raytrace: inlined frames in snapshots, `LOAD_ATTR_*`, `CALL_*_PY_EXACT`, class instantiation + sinking; gate: geomean of these ≥ 2× vs threaded, no kernel < 0.98× |
| M5 | `--jit-stress` everywhere | whole corpus under `--jit-stress` on both drivers and both ISAs; suite geomean ≥ 2×, no kernel slower than 0.98× of threaded |

**`--jit-stress` definition**: hot thresholds 1 (record every loop on its first back edge),
`hotexit` 1, J handlers refuse entry on a seeded coin, and at compile time a seeded random
subset of guards is emitted as *unconditional* exits. Exits are exact by construction, so any
output difference is a bug in recording, snapshots, restore or re-entry — the `--step-reenter`
of the JIT.

### 5.6 Open decisions to settle in Wave 0

1. INT representation (left-aligned `<<17` recommended, §3.4) — affects constants, snapshots,
   every backend op.
2. 64-bit `SnapEntry` (x2 frames > 255 slots) vs a slot limit.
3. Trace roots: `RootRange` per trace vs a GC heap object per trace (needed later to free traces
   with their code objects).
4. v1 trampoline entry (recommended) vs direct threaded entry from day one.
5. Pinned trace registers: arm64 BASE=x19/TH=x20 under v1; v2 keeps x21/x24 as they arrive.
6. Whether `CALLG` at depth > 0 (frame materialisation) is in M4 or deferred.
7. x86-64 preserve_none argument registers — confirm before writing `entry/x64` and v2.

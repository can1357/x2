# 04 — GC, allocation, object headers, and stack memory

All local citations are relative to `LuaJIT-2.1/src/` in the supplied checkout.
The examined runtime reports `LuaJIT 2.1.1794386141`, `arm64`, `ffi.abi('gc64') == true`.
This report distinguishes shipped 2.1 mechanisms, an unshipped 3.0 proposal, and our proposed design.
Performance projections for our interpreter are **[INFERENCE]**, not measurements of an implementation.

## 1. TL;DR

Ranked by expected payoff for this interpreter:

1. **Precisely tagged roots and barrier-free register-stack writes** → avoid GC work on the commonest assignments and avoid conservative retention → strict safepoint, initialization, and native-root discipline. Copy the principle, not Lua's frame encoding (`lj_gc.c:292-320,346-352`).
2. **Pure tracing, stable-address heap objects** → no INCREF/DECREF traffic on every move, straightforward cycles and `id()` → delayed reclamation/finalization and fragmentation management. LuaJIT's collector is tracing/nonrelocating in the inspected implementation (`lj_gc.c:405-427,884-896`); Python explicitly permits delayed collection [P1].
3. **Integrated, size-segregated arenas with side bitmaps** → cheap fixed-size allocation, linear sweep, fewer metadata cache misses → OS mapping and fragmentation policy. Borrow from the *proposed* 3.0 design [L3], not a claim about 2.1's dlmalloc-derived allocator (`lj_alloc.c:1-18,392-440,1270-1348`).
4. **Owner-only backward barriers on mutable containers** → one hot header-byte check, no dependent load from the stored value → occasional rescanning and remembered-set bookkeeping (`vm_arm64.dasc:344-351,3310-3329`; `vm_x64.dasc:4023-4044`).
5. **Nonmoving young generation plus incremental major tracing** → collect short-lived allocations without repeatedly walking a persistent heap → old-to-young remembered owners and survival-sensitive policy. This is our design; shipped 2.1 has one incremental collector, not generations (`lj_gc.h:12-14`; `lj_gc.c:661-724`).
6. **GC budgeting at allocation/call/backedge safepoints** → amortize work without taxing every opcode → heap-headroom accounting and an explicitly non-real-time final remark. LuaJIT uses allocation thresholds/debt and coarse work estimates (`lj_gc.c:728-756`; `vm_arm64.dasc:3128-3160`).
7. **Pointer-free payload segregation and bounded-size work units** → skip string/bytes/bigint data during graph traversal; constrain ordinary incremental work → distinguish raw buffers from Python objects whose type is itself a GC reference (`lj_gc.c:64-88`; contrast Python objects [P1]).
8. **Rooted finalizer/callback queues, with intact graphs retained until a later cycle** → safe `__del__`, resurrection, weakrefs, and generators without reference counting → callbacks are deferred and not latency-bounded. LuaJIT's reinsert-before-callback pattern is useful, but userdata-only finalization is insufficient (`lj_gc.c:142-168,504-575`; [P2], [P3]).
9. **Pooled growable slot stacks, indices rather than durable interior pointers** → cheap calls and stack growth without one allocation per frame → native helpers must reload bases; suspended frames need ownership (`lj_state.c:63-86,110-152`; `lj_func.c:84-108`).

**Recommendation:** pure tracing; single mutator per interpreter; nonmoving size-class arenas; stop-the-world young collections promoting survivors in place; incremental major mark/sweep with a final root remark; no reference counting on ordinary Python references. During a major cycle, first empty the young generation and then allocate directly into old space until the cycle completes. This deliberately avoids a copying nursery and simultaneous nursery/major tracing machinery. Explicit `close()`/`with` is the prompt-resource contract, not destruction-on-scope-exit [P1].

## 2. How LuaJIT does it

### 2.1 Object headers are small but intrusive

The actual common declaration is (`lj_obj.h:54-64`):

```c
#define GCHeader GCRef nextgc; uint8_t marked; uint8_t gct
```

`GCRef` is 32 bits in non-GC64 and 64 bits in GC64 (`lj_obj.h:54-60`).
Thus the comment “occupies 6 bytes” describes the non-GC64 field prefix, not a universal GC64 header size.
On this host, the GC64 prefix has fields at offsets 0, 8, and 9; subsequent type-specific bytes reuse offsets 10 and 11.
The enclosing structure's alignment supplies any remaining padding (`lj_obj.h:306-313,499-513`).

Representative layouts, abbreviated from the actual declarations:

```c
GCstr:   GCHeader; uint8_t reserved, hashalg; uint32_t sid, hash, len;
GCtab:   GCHeader; uint8_t nomm; int8_t colo;
         MRef array; GCRef gclist, metatable; MRef node;
         uint32_t asize, hmask; MRef freetop;  /* GC64 */
GCupval: GCHeader; uint8_t closed, immutable;
         union { TValue tv; struct { GCRef prev, next; }; };
         MRef v; uint32_t dhash;
```

Sources: `lj_obj.h:306-313,433-446,499-513`.
`nextgc` links ownership/sweep structures; `gclist` is a separate gray-work link for traversable types (`lj_gc.c:84-88,405-427`).
Not every type carries `gclist`: strings and cdata have no traversable Lua child graph; upvalues have specialized handling (`lj_gc.c:58-88`).
`GChead` overlays common offsets, with assertions for shared environment/metatable positions (`lj_obj.h:731-747`).
This lets GC/metamethod machinery avoid another indirection or a large virtual descriptor for every small Lua object.
The cost is intrusive pointer writes and pointer-chasing during sweeping (`lj_gc.c:405-427`).

Measured by compiling a tiny C program against the supplied, unmodified headers:

| Quantity | arm64 GC64 result |
|---|---:|
| `sizeof(TValue)`, `sizeof(GCRef)` | 8, 8 |
| `sizeof(GCstr)`, `sizeof(GCtab)` | 24, 64 |
| `sizeof(GCupval)`, `sizeof(GCudata)` | 48, 48 |
| `sizeof(GCcdata)`, `sizeof(GCfuncL)` | 16, 48 |
| `sizeof(lua_State)`, `sizeof(GCState)` | 96, 104 |
| `offsetof(GCtab, marked/gct/array/gclist)` | 8 / 9 / 16 / 24 |
| `offsetof(GCupval, tv/v)` | 16 / 32 |

The probe printed `LJ_GC64=1 LJ_FR2=1`.
Command: `clang -I /tmp/tmpd-20261116-123111/LuaJIT-2.1/src /tmp/ljgc-memory-scratch/layout.c -o /tmp/ljgc-memory-scratch/layout && /tmp/ljgc-memory-scratch/layout`.
The probe used `sizeof`/`offsetof`, not reconstructed FFI declarations.

### 2.2 Tri-color marking, two whites, and coarse incremental work

The state order is `pause → propagate → atomic → sweepstring → sweep → finalize` (`lj_gc.h:12-14`).
The `marked` byte packs white0=1, white1=2, black=4, finalized/weak-key=8, weak-value/cdata-finalizer=16, fixed=32, super-fixed=64 (`lj_gc.h:17-28`).
Gray means neither white bit nor black is set (`lj_gc.h:34-36`).
The two white bits encode allocation/sweep epochs: `otherwhite` identifies the old-white population after the flip (`lj_gc.h:38-44`; `lj_gc.c:653-657`).
New GC objects are linked into the global ownership list and assigned current white (`lj_gc.c:884-896`).
They are not automatically strong roots merely because that ownership list is called `gc.root`; actual root marking is explicit (`lj_gc.c:93-112`).

Marking clears white; tables/functions/threads/prototypes/traces enter a gray list; userdata immediately becomes black while its limited outgoing references are marked (`lj_gc.c:58-88`).
Leaf strings/cdata avoid a work-list round trip (`lj_gc.c:80-88`).
A propagation step blackens and dispatches one object by type, returning an approximate cost based on its storage (`lj_gc.c:324-362`).
Table scans touch its full array allocation and nonempty hash nodes, not just a compact live-entry vector (`lj_gc.c:205-220`).
Large individual objects therefore defeat a strict step-latency interpretation.

Cycle roots include the main thread, its environment, VM thread, registry, and the indexed GC-root array (`lj_gc.c:93-112`).
The atomic phase remarks open upvalues, weak tables, running thread, special roots, current trace, and the gray-again list, then preserves finalizable userdata and clears weak tables (`lj_gc.c:621-650`).
It flips white and records a live-memory estimate before sweeping (`lj_gc.c:653-657`).
This entire transition is not split into a real-time bounded number of pointer visits.

Sweeping walks intrusive lists through a pointer-to-link, preserving current-white/marked objects and dispatching dead objects to per-type free functions (`lj_gc.c:381-427`).
It recolors survivors while walking them (`lj_gc.c:412-418`).
String interning buckets are swept separately, one whole bucket chain per collector step; the bucket's low hash-algorithm bit is preserved (`lj_gc.c:431-453,680-688`).
Ordinary sweep handles at most 40 list entries per step, but an entry for a thread triggers a complete sweep of its open-upvalue list (`lj_gc.c:33-34,410-411,690-705`).
Consequently “incremental” means amortized interleaving, not hard latency bounds.

### 2.3 Allocation accounting drives collection without per-opcode GC

`GCState` keeps total bytes, threshold, current-white/state, sweep cursor, root/gray/grayagain/weak/finalizer lists, debt, estimate, step multiplier, and pause ratio (`lj_obj.h:594-619`).
`lj_mem_realloc` accounts `total = total - old_size + new_size`; `lj_mem_newgco` increments bytes directly (`lj_gc.c:869-896`).
Freeing decrements the same counter (`lj_gc.h:133-137`).
This is requested/accounted memory, not a measurement of mmap reservation, allocator fragmentation, or RSS.

The ordinary check is an unlikely `total >= threshold` test (`lj_gc.h:68-75`).
The work quantum is 1024 nominal bytes, with `(1024/100)*stepmul` budget; zero budget means effectively unbounded (`lj_gc.c:32,728-739`).
Allocation overshoot increases debt; after a slice, threshold becomes `total+1024` or `total` depending on debt (`lj_gc.c:738-756`).
At cycle completion, threshold is `(estimate/100)*pause` (`lj_gc.c:742-746`).
Defaults are pause=200 and stepmul=200 (`luaconf.h:93-94`).
These are heuristics over mixed work units: a string-bucket sweep costs 10, an ordinary batch 400, and a finalizer 100 regardless of callback execution time (`lj_gc.c:32-35,680-719`).
They must not be interpreted as measured CPU nanoseconds.

ARM64 places `total` next to `threshold`, permitting a paired load (`vm_arm64.dasc:1036-1042,3128-3136`):

```asm
ldp CARG3, CARG4, GL->gc.total
cmp CARG3, CARG4
bhs slow_gc
```

`TNEW`/`TDUP` save BASE/PC, run `lj_gc_step_fixtop` when needed, then allocate; BASE is reloaded afterward (`vm_arm64.dasc:3128-3160`).
X64 uses a load, memory compare, and conditional branch with the same fixtop protocol (`vm_x64.dasc:3796-3852`).
`CAT` is an important exception to an overly simplistic “all checks are in asm” story: both VMs call `lj_meta_cat`; that helper checks GC **after** completing concatenation, after the result occupies a stack slot (`vm_x64.dasc:3498-3517`; `vm_arm64.dasc:2879-2897`; `lj_meta.c:381-385`).
This ordering protects the newly created result and amortizes work across concatenation pieces.

The JIT-specific GC entry reconstructs interpreter base/top, performs steps, and requests exit before atomic/finalization (`lj_gc.c:768-777`).
Atomic/finalizers explicitly refuse to run with `jit_base` active (`lj_gc.c:672-675,708-712`).
Keep a future root-publication/safepoint hook, but do not import trace-specific state or inhibit ordinary interpreter collection merely to imitate this implementation.

### 2.4 Owner-only backward table barriers

The C backward barrier clears black and links the table onto `grayagain` (`lj_gc.h:87-98`).
There are conditional value-white variants, but the any-value variant checks only owner black (`lj_gc.h:101-109`).
The VM deliberately uses that cheaper conservative test even when storing a number or nil (`vm_x64.dasc:4043-4044`; `vm_arm64.dasc:3328-3329`).
Thus no tag decode, pointer extraction, or dependent load from the newly stored value is necessary on the common table-store path.

ARM64 existing-array-slot store, with lookup/metamethod work omitted (`vm_arm64.dasc:3310-3329`):

```asm
ldrb TMP2w, TAB:CARG2->marked
str  TMP0, [CARG3]
tbnz TMP2w, #2, slow_barrier
```

The inline slow macro is (`vm_arm64.dasc:344-351`):

```asm
ldr  tmp, GL->gc.grayagain
and  mark, mark, #~LJ_GC_BLACK
str  tab, GL->gc.grayagain
strb mark, tab->marked
str  tmp, tab->gclist
```

X64 uses a memory test/branch; its slow macro uses one byte AND and three moves (`vm_x64.dasc:378-382,4023-4044`).
This amortizes repeated writes: once gray, further writes need no requeue until the object is black again.
It exchanges a possible extra table scan for cheaper every-store dependency chains.
The safety argument is conservative: reexamining an owner that did not receive a white child cannot lose reachability.
This is not the same as an old-to-young generational barrier; 2.1 does not have that generation boundary (`lj_gc.h:12-14`; `lj_gc.c:661-724`).

### 2.5 Forward barriers and upvalues are deliberately different

For non-table objects, the C barrier checks black parent plus white child (`lj_gc.h:111-118`).
`lj_gc_barrierf` marks the new child during propagation/atomic; during sweeping it whitens the parent to avoid repeated barriers (`lj_gc.c:808-820`).
Closed-upvalue barriers receive the value's address and recover the owner mark byte by a compile-time offset (`lj_gc.c:823-832`).
That saves passing another pointer at an assembly call boundary.

X64 `USETV` stores through `uv->v`, skips the barrier for an open upvalue, then checks closed-owner black, value collectability, and child white (`vm_x64.dasc:3672-3709`).
ARM64 combines black/closed/collectable conditions with flag-setting conditional compares, then checks child white before calling `lj_gc_barrieruv` (`vm_arm64.dasc:3011-3039`).
`USETS` already knows the source is a string; `USETN`/`USETP` require no collectable-child barrier (`vm_x64.dasc:3712-3758`; `vm_arm64.dasc:3041-3093`).
This specialization matters when cells are small and rarely updated: marking one child is cheaper than rescanning a large owner.

Open upvalues are sorted by descending stack address in a per-thread chain and also belong to a global doubly-linked list (`lj_func.c:27-67`).
Finding an existing dead-colored upvalue resurrects it by flipping white (`lj_func.c:43-49`).
Closing a range removes matching upvalues from the open chain; dead ones are freed, survivors are unlinked from the global open list and closed (`lj_func.c:84-108`).
Closing copies the value into the upvalue object, repoints `v`, inserts it into ordinary GC ownership, and repairs its color/barrier (`lj_gc.c:835-853`).
Open upvalues stay gray and are remarked atomically, which also covers values whose source thread is otherwise dead (`lj_gc.c:76-79,116-125,625`).
This sophistication exists because an upvalue may directly reference movable stack storage.

### 2.6 Stack storage is precise, relocatable, and deliberately gray

`lua_State` stores stack/base/top/maxstack, size, environment, gray link, open-upvalue list, and C-frame chain (`lj_obj.h:692-706`).
Initial stack allocation initializes every slot to nil (`lj_state.c:173-184`).
Growth tries doubling, subject to the maximum, and reserves extra error-handler capacity on overflow (`lj_state.c:110-152`).
Resizing uses realloc and adjusts BASE, TOP, JIT base if applicable, and every open-upvalue pointer (`lj_state.c:63-86`).
Newly added slots are cleared to nil before exposure (`lj_state.c:78-80`).
This is why a helper cannot retain an arbitrary `TValue*` over a possible stack relocation.

GC scans tagged values in `[stack + 1 + LJ_FR2, top)` (`lj_gc.c:309-314`).
Frame-chain inspection determines the storage required to preserve all frames and Lua frame sizes; it is not a per-PC register-liveness bitmap (`lj_gc.c:292-305`).
During atomic traversal, slots from top through allocated stack end are reset to nil (`lj_gc.c:314-318`).
This prevents unmarked stale pointers beyond top from becoming dangerous when those registers are later reused.
Threads remain gray and are added to `grayagain` after traversal (`lj_gc.c:346-352`).
Therefore ordinary register writes need no heap-style insertion barrier: the root set will be revisited at the mark/sweep boundary.

Stack shrinking is conservative: only when usage is below a quarter and the allocation exceeds a minimum, halving it and avoiding active-trace stacks (`lj_state.c:98-106`).
Metamethod calls reserve unchecked extra slots so they can stage arguments without relocating pointers; the later function header checks capacity (`lj_state.c:42-60`; `lj_def.h:72`).
Borrow the reserve-before-staging discipline, not Lua's particular five-slot estimate: Python calls/descriptors can stage very different argument shapes.

### 2.7 Weak references and finalizers are Lua-shaped

Table `__mode` selects weak keys/values; weak tables are linked separately and retained gray (`lj_gc.c:174-203,331-334`).
The scanner marks whichever parts are strong and visits only nonempty hash nodes (`lj_gc.c:205-220`).
Atomic weak processing clears slots whose weak target is white (`lj_gc.c:457-500,649-650`).
Strings are a special exception: a would-be weak string reference marks the string and is not cleared (`lj_gc.c:459-464`).
This is not a Python `weakref.ref` implementation.

The table scanner independently skips weak keys and marks strong values; there is no ephemeron fixed-point in this code (`lj_gc.c:211-219`).
A weak-key entry whose value strongly refers back to the key can keep that key alive; the experiment below observed exactly that.
This behavior should not be described as universally “correct weak maps”: the intended abstraction determines whether ephemerons are required.
Python `WeakKeyDictionary` is built from weakrefs/callbacks, not specified here as an ephemeron map [P3].

Unreachable userdata with `__gc` moves to a circular pending-finalizer list and is marked finalized before the callback (`lj_gc.c:142-168`).
Atomic processing marks the pending objects and their reachable graphs before weak clearing/sweep (`lj_gc.c:128-139,645-650`).
A finalized userdata is reinserted into ordinary ownership and whitened **before** invoking `__gc` (`lj_gc.c:538-575`).
This makes resurrection safe and prevents an ordinary second finalization via the finalized bit.
Cdata uses a separate finalizer table and flag (`lj_gc.c:549-565,587-604`).

The callback runs on the VM thread through a protected call; hooks/new traces are disabled, GC steps are suppressed by raising the threshold, and callback errors are reported through the finalizer-error event (`lj_gc.c:504-534`).
The collector handles at most one pending finalizer per ordinary finalization step, but a callback is arbitrary code (`lj_gc.c:708-719`).
Shutdown explicitly retries finalization while guarding against endlessly spawning finalizers (`lj_state.c:331-362`).
These are reentrancy and shutdown policy choices, not deterministic lexical destruction.

### 2.8 The allocator is customized dlmalloc, not 3.0 arenas

The source explicitly warns it is a heavily customized dlmalloc derivative (`lj_alloc.c:1-18`).
Defaults are 8-byte alignment, 128-KiB growth granularity, 2-MiB trim threshold, and a 128-KiB direct-mapping threshold (`lj_alloc.c:38-44`).
Chunks carry a size/in-use word and a previous-size footer field; free chunks reuse payload space for doubly-linked bin links (`lj_alloc.c:392-440`).
Ordinary chunk accounting has one word of effective overhead; directly mapped chunks require more (`lj_alloc.c:408-416`).
Small objects use 32 bins at eight-byte spacing; larger sizes use 32 tree bins (`lj_alloc.c:521-540`).
The state includes bitmaps for nonempty bins, a designated-victim chunk, and a top chunk (`lj_alloc.c:530-543`).

Small allocation first looks for exact/near-exact bin fits, then other bins, designated victim, tree fits, or top splitting (`lj_alloc.c:1270-1348`).
Bitmap-first selection avoids linearly testing empty bins; the top/dv paths reuse hot state and avoid OS calls.
Freeing coalesces adjacent chunks and reinserts them into bins; realloc tries shrinking or extending into top before malloc-copy-free (`lj_alloc.c:1353-1470`).
The allocator is pluggable through `allocf`; GC accounting wraps it rather than making it GC-aware (`lj_gc.c:869-896`; `lj_obj.h:635-638`).

When system allocation is needed, sufficiently large requests try direct mmap, otherwise the allocator requests another granularity-rounded segment (`lj_alloc.c:983-1002`).
It is not true that every request above 128 KiB necessarily performs mmap: reusable existing chunks may satisfy it first (`lj_alloc.c:1309-1348,983-993`).
State destruction unmaps its segments (`lj_alloc.c:1257-1267`).

On 64-bit POSIX builds the allocator probes for an allowed address range: GC64 uses 47 address bits, x64 non-GC64 31, other non-GC64 32 (`lj_alloc.c:99-108`).
Unacceptable mappings are unmapped; retries combine linear/no-hint/random probing with an explicit attempt limit (`lj_alloc.c:228-274`).
This restriction belongs to reference/value encoding, not to tracing GC itself.
Our non-NaN-boxed representation need not inherit it; an 8-byte compressed-pointer encoding must explicitly negotiate such a restriction with allocation.

### 2.9 The unshipped LuaJIT 3.0 GC proposal

Canonical historical page: <https://wiki.luajit.org/New-Garbage-Collector>.
It currently redirected to the project homepage during retrieval; readable archived copies are [L3] and [L4].
[L4] explicitly identifies its source as the archived LuaJIT wiki and warns that it is a slightly modified copy.
The LuaJIT tracking issue labels this “3.0” [L5].
**This collector never shipped in upstream 2.1:** the supplied 2.1 implementation still uses the intrusive tri-color/dual-white collector and independent allocator described above (`lj_gc.h:12-44`; `lj_gc.c:405-427`; `lj_alloc.c:1-18`).
The following are proposal details, not measured performance results or hidden features of the current binary.

- **Arenas:** aligned power-of-two blocks, proposed range 64 KiB–1 MiB; 16-byte cells; variable-size blocks span cells. Arena address comes from masking an interior pointer [L3, “Arenas”].
- **Metadata:** 1/64 of arena space, approximately 1.56%, holds separate block/mark bitmaps and other metadata. Traversable/nontraversable arenas are segregated; huge blocks live separately with metadata in an address-keyed table [L3, “Overview”, “Block & Mark Bitmaps”, “Huge Blocks”].
- **Differential block encoding:** `(block,mark) = 00` extent, `01` free-block start, `10` white-block start, `11` black-block start. Changing a block state requires changing only its first cell's bits [L3, “Block & Mark Bitmaps”].
- **Quad-color:** the mark bitmap records white/black; one inline gray bit records dirty status. Newly allocated traversable objects start light-gray `(unmarked,gray)`; marking makes them dark-gray `(marked,gray)` and queued; scanning clears gray to produce black [L3, “Quad-Color…”].
- **Cheap barrier:** check only the inline gray bit. A write to non-gray makes it gray; black owners become queued dark-gray, white owners merely become light-gray. The hot test avoids a metadata load and the need to distinguish white from black [L3, “Quad-Color…”, “Write Barrier”].
- **Sequential store buffer:** record triggered owners sequentially, then batch-convert them into per-arena cell indices. The buffer always reserves one free entry so overflow handling follows the append [L3, “Sequential Store Buffer”].
- **Local marking:** per-arena gray stacks hold compact cell indices; prioritize arenas with larger pending stacks, then drain an arena locally. This trades global linked-object order for locality [L3, “Gray Stack”, “Gray Queue”].
- **Adaptive allocation:** bump allocation while contiguous space is plentiful; bounded-search segregated best-fit/first-fit allocation under fragmentation pressure; return to bump allocation when pressure drops [L3, “Block Allocator”].
- **Metadata-only sweep:** with old bitmap words `B,M`, major sweep computes `B'=B&M; M'=B^M`; minor sweep `B'=B&M; M'=B|M`. Derive both from the old words, not from an overwritten `B` [L3, “Bitmap Tricks”].
- **Generations:** minor cycles retain old black marks and revisit dirty/new objects; majors reset survivors. Automatic switching is proposed based on death rates, not a fixed copying nursery [L3, “Generational GC”].

The proposal's 128-bit sweep example covers 128 cells = 2 KiB of data per bitmap operation, not 128 bytes of object data [L3, “Bitmap Tricks”].
The strongest transferable idea is removing whole-heap pointer chasing and sweep-time object-payload reads.
Do not treat the quoted 1.5% as total runtime overhead: it excludes object headers, external work stacks, allocator slack, huge-object tables, and Python-specific type/weakref/finalizer state.
The archived document contains empty sections for stacks, strings, weak tables, finalizers, and object layout [L3, “Special Considerations”, “Object Layout”]; it is not a complete Python-ready collector design.

### 2.10 Observed interpreter-only allocation and finalization behavior

Command, from the LuaJIT `src` directory: `./luajit /tmp/ljgc-memory-scratch/probe.lua`.
The script called `jit.off()`, then for each sample ran a full collection and allocated 200,000 temporary `{i,i+1}` tables, checking `t[1] == i`.
It reported process CPU time from `os.clock()` for the loop only; the final full collection was **outside** the timed region.
With GC stopped it restarted GC before the final full collection.

| Condition | Five CPU times, seconds | Accounted memory increase before final full GC |
|---|---|---:|
| automatic GC | .004887, .004852, .004501, .004665, .004667 | 22.258 KiB each |
| stopped GC | .003155, .002883, .002497, .002590, .002970 | 17,187.500 KiB each |

The medians are .004667 and .002883 seconds; this is **not** a fair end-to-end throughput ratio because stopped-GC reclamation is excluded.
All ten post-full-GC deltas printed 0.000 KiB.
The stopped-GC delta implies 88 accounted bytes/table for this particular literal shape; it is not RSS, allocator chunk size, or a general table-size formula.
The result demonstrates that frequent reclamation controls temporary allocation growth and has observable loop-time cost here; it does not identify which GC optimization would improve a Python runtime.

A `newproxy(true)` finalizer incremented a counter and saved its own argument globally.
After one full collection the output was `finalized_first 1 resurrected true`; after clearing that global and collecting twice more it was `finalized_again 1`.
A weak-key table containing `w[k] = {back=k}` printed `weak_key_retained_via_value true` after full collection.
These are behavioral observations, not proofs of arbitrary resurrection/weak-table cases.
All scratch sources, binaries, and downloaded temporary material were deleted after recording these results.

## 3. Python semantic gaps

### Lifetime and identity

Python permits delayed or omitted collection, and recommends explicit closure of external resources [P1].
Nevertheless code written assuming CPython often expects dropping its last reference to close a file promptly; pure tracing deliberately does **not** preserve that implementation-level timing.
A tracing-GC runtime must document that distinction and implement `with`/`try-finally`/`close()` correctly.
Provide at most one best-effort pressure-triggered collection/callback drain before retrying a failed OS-resource acquisition, subject to a retry/cooldown budget; do not repeatedly full-collect on every open.
That fallback cannot guarantee a user finalizer finishes or releases anything, and its pause is not bounded.
PyPy explicitly documents that files/sockets are not promptly closed, buffered output can remain unwritten, and descriptor limits can be reached [P5].
Its advice is to fix explicit closure; PyPy warns that naive descriptor-pressure full-GC retries can consume an arbitrarily large fraction of runtime [P5].
PyPy3 recommends `-Walways` and, when necessary, `gc.collect()` to expose `ResourceWarning`; its warning includes the file/socket creation stack [P5].
Our matching mitigation is a `ResourceWarning` when GC must close an unclosed wrapper, with a creation location retained in diagnostic mode; respect warning filters and make “always warn” available [P6].
Track counts of outstanding OS handles separately from heap bytes and offer a diagnostic threshold; this is not a substitute for alias/reachability tracking.
**User-visible difference:** returning from `def f(): x = open(...)` or dropping the last apparent socket alias does not necessarily flush/close it; `with`/explicit `close()` does.
**No eager lifetime path even for exact builtin file/socket objects.** Exact-type guards may call a nonoverridable low-level close routine promptly once death is established, but do not establish death at scope exit.
Builtin OS-handle release can run immediately after the relevant weakref/finalization phase, rather than waiting for later storage reclamation; subclasses retain ordinary Python finalizer behavior.
An optional future escape-proven, unaliased ownership optimization would need a proof covering containers, callbacks, exceptions, and frame exposure; it is not part of this design.
Do not silently add a “resource reference count” to arbitrary file aliases: aliases can be stored in any container, so correct last-owner tracking would infect essentially all reference stores.

Python identity is stable during an object's lifetime; only CPython specifically equates `id()` with an address [P1].
Moving GC is legal with a stable identity token or handle, but maintaining such identities and rewriting roots/edges is additional machinery.
Nonmoving allocation gives direct pointers and address-derived IDs without that machinery.
It does not eliminate the need to preserve immediate-number identity where observable; slice 01 must define boxing/materialization semantics independently of GC.

### Finalization is not userdata-only

Python instances, generators with `finally`, and coroutine-related cleanup can require user code during death processing [P2].
A mutable class can acquire/change `__del__`; deciding finalizability solely once at instance allocation is unsound unless class mutation updates all affected instances.
Discover finalizers through current type metadata for unreachable user objects, using conservative “may finalize” classification for mutable heap types.
Resurrection must preserve the entire referenced graph, not just the object header.
A once-finalized bit must survive resurrection; arbitrary finalizer ordering is not a topological destruction guarantee [P2].

Weakrefs are separate Python objects: callback and cached hash state are strong contents, referent is a weak edge, and user callbacks run newest-to-oldest for one target [P3].
Callback exceptions are unraisable, not propagated through the bytecode operation that happened to trigger GC [P3].
PEP 442's cyclic-isolate ordering clears weakrefs/calls callbacks before finalizers, then checks resurrection before breaking graph references [P2].
Our tracing design need not break object fields at all; retaining finalizer graphs until a later collection avoids zombie partial objects.
It must still give weakref death notification before its chosen finalizer batch and never make an already-cleared weakref point to a resurrected object.
Do not promise CPython's immediate acyclic-deallocation timing or a globally specified callback order across unrelated targets.

### Python objects have more outgoing edges

A Python object's type can itself be a heap object; marking only list elements/string payload would miss its class, descriptors, MRO, or associated shape.
“Immutable payload” is not “no GC references”: a Python string object still has its type relationship, and subclasses may carry attributes.
Intern caches must be explicitly strong, weak, or immortal; an unbounded strong cache makes otherwise collectible objects permanent.
Weak mappings with application-level value→key backreferences need a stated policy; copying Lua's weak-table scanner does not magically supply ephemerons.
Exceptions and tracebacks retain frames and their locals [P1]; treating frequent control-flow exceptions as unrooted machine flags would be unsafe once exposed.

### RC, tracing, or hybrid?

**RC plus cycle tracing:** best match for CPython-like ordinary finalization timing, but adds count updates on reference transfers and needs a separate cycle algorithm; CPython's combination is documented in [P1].
For an assembly interpreter with tagged immediates, checking whether every moved value needs count maintenance is an extra common-path dependency **[INFERENCE]**.
It also forces decisions about recursive destruction, destructor reentry, and deferred decrements; none is free merely because cycles are uncommon.

**Moving generational tracing:** PyPy demonstrates this viable Python design: its default incminimark has a bump nursery, copies survivors to old arenas/malloc, and incrementally traces majors [P4].
Its documentation explicitly says latency targets are not guarantees and reports workload-dependent pauses; these are PyPy documentation claims, not measurements here [P4].
It removes RC traffic but requires movable-pointer/root/identity handling.

**Hybrid RC/tracing:** worthwhile only if prompt finalization is a hard compatibility requirement that justifies ubiquitous reference bookkeeping.
A hybrid where only “special” objects count aliases is not generally sound without tracking indirect reachability; a tracing pass is still needed when an ordinary container holding the resource dies.
Reference-counted raw byte buffers or OS handles owned by one traced wrapper are a separate implementation detail, not Python object RC.

**Chosen:** nonmoving generational tracing. This optimizes the interpreter-first contract and avoids both RC traffic and movement plumbing, accepting delayed cleanup as Python permits.
A user requirement for CPython-exact prompt destruction would change this decision, not be papered over by arbitrary GC frequency.

## 4. Proposed design for our Rust interpreter

All Rust/assembly below is a **design sketch, not compiled**.
No recommendation depends on nightly Rust, explicit tail calls, special calling conventions, or unstable compiler attributes.
The collector uses stable-language `#[repr(C)]`, raw pointers, OS mapping wrappers, and externally assembled handlers if chosen by slice 05.

### 4.1 Header, descriptors, and side metadata

```rust
#[repr(C)]
pub struct GcHeader {
    pub ty: *mut PyType, // traced Python type; points to descriptor-bearing object
    pub gc: u8,         // WATCH / OLD / REMEMBERED / FINALIZED / PENDING
    pub kind: u8,       // low 7 bits storage family; high bit exact-builtin cache
    pub layout: u16,    // size/layout class; large objects use side descriptor
    pub aux: u32,       // type-local flags or compact shape index; no GC pointer
}                       // 16 bytes, alignment 8 on both target ABIs

#[repr(C)]
pub struct ListObject {
    pub h: GcHeader,
    pub len: usize,
    pub capacity: usize,
    pub elements: *mut Value, // raw owned allocation, not separately Python-visible
}

#[repr(C)]
pub struct CellObject {
    pub h: GcHeader,
    pub value: Value, // Unbound or any initialized Python value
}
```

`PyType` carries the fixed Rust scanner/deallocator operations plus Python class state; scan `h.ty` before type-specific fields.
`kind & 0x7f` and `layout` describe immutable allocation layout; compatible `__class__` assignment changes `ty` through a barrier, not that scanner family or allocation size.
The `kind` high bit means the current type is exactly the builtin type associated with that family; subclasses clear it. Update this cache atomically with `ty` in a no-safepoint sequence.
A type scanner must visit every strong `Value`/object-pointer field, including MRO, shapes, attributes, code constants, exceptions, and buffer-owning wrappers.
`aux` never conceals a pointer from the tracer; store pointer-bearing extensions in explicitly traced fields/side tables.
A pointer-free builtin payload can skip payload scanning, but its header/type edge still follows the object contract.
Raw bytes/bigint digits can live in truly nontraversable pools.

Per arena retain allocation, major-mark, major-black, and minor-mark bitmaps plus free-slot state; these are distinct from the header's hot barrier byte.
Use fixed slot sizes within an arena, so sweeping computes slot addresses and dead slots directly from bitmaps, with no `nextgc` link per object.
Keep rare weakref/finalizer registries out of every ordinary object header.
Large allocations have side descriptors with allocation epoch, size, scanner, and owner; inline no extra huge-object link in normal objects.
Do not claim the proposed metadata has the wiki's exact 1.5% overhead: bitmap counts and fixed-slot class metadata differ.

**Decision: keep the redundant builtin-kind byte.** LuaJIT's compact `gct` supports byte tests (`lj_obj.h:63`; `vm_arm64.dasc:3019-3026`); a Python type pointer alone otherwise needs an address comparison.
Keep canonical builtin type pointers in a strongly rooted fixed-offset table in the pinned global/VM-state register; do not bake ASLR-sensitive heap addresses into executable code.
After proving the Value contains a heap object, a pointer-only exact-list check would be:
```asm
// ARM64; xGL is pinned global state.
ldr xwant, [xGL, #BUILTIN_LIST_OFFSET]
ldr xhave, [xobj, #0]
cmp xhave, xwant
b.ne list_slow
// x86-64; rGL is pinned global state (no memory-to-memory cmp).
mov rtmp, [rGL + BUILTIN_LIST_OFFSET]
cmp [robj + 0], rtmp
jne list_slow
```
Instead compare the cached complete kind byte, where `EXACT_LIST = 0x80 | LIST_FAMILY`:
```asm
// ARM64
ldrb wtmp, [xobj, #9]
cmp wtmp, #EXACT_LIST
b.ne list_slow
// x86-64
cmp byte ptr [robj + 9], EXACT_LIST
jne list_slow
```
This saves the builtin-table load/register and compares a small immediate; it does not remove the original object-header load.
The byte still shares the 16-byte header rather than enlarging it; scanners dispatch on its family bits and validate `ty`/exactness consistency in debug mode.
Builtin int/float immediates use their Value tags instead; boxed bigint and heap builtin objects use the header rule. Arbitrary user-class identity still compares `ty`.
The cached exactness byte is never trusted before pointer-tag validation and must not mistake a builtin subclass for an exact builtin.
Both sketches are uncompiled; a concrete register assignment belongs to slice 05.

### 4.2 Allocation and accounting

Request 256-KiB aligned arena mappings initially; alignment comes from an OS wrapper that overmaps/trims where necessary and obeys the actual OS page size.
Do not hard-code 4-KiB pages on Apple Silicon.
Use class sizes in multiples of 16 bytes through 256 bytes, then a bounded geometric class table through 8 KiB; larger objects/buffers use page-run allocations.
These are starting parameters to tune, not measured optima.
Use per-class local bump ranges for virgin slots, then a free-slot bitmap and word `trailing_zeros` selection for holes.
Allocate no linked free-node object and zero no whole arena unnecessarily: initialize required headers and all scanner-visible slots before publication.
Return completely empty arena mappings or decommit page-aligned ranges; nonmoving GC cannot release scattered live pages by wishing away fragmentation.

Account separately: requested logical bytes, committed class bytes, mapped address space, external buffers, GC metadata, and finalizer-retained bytes.
GC trigger/headroom uses committed/external growth as well as logical allocation; otherwise a single huge bytes buffer can evade pressure accounting.
A large resized buffer may move; its owning Python object must not.
A resizing list/dict publishes the new backing pointer only after the buffer is fully initialized; no borrowed element pointer survives a resize/reentrant call.
Reserve scanner work-queue capacity when adding slots/mappings, before exposing more managed objects.
Barrier enqueue must neither allocate nor invoke Python; a preallocated ring/arena-index worklist has capacity for one pending entry per live allocation, with deduplication.
Memory failure occurs on the allocation slow path, where all roots are already published and emergency exception storage exists.

### 4.3 Generation and major-cycle algorithm

1. In ordinary mode allocate new objects in young-class arenas; young/old arena cohorts need not be physically contiguous.
2. Minor collection pauses the mutator, scans interpreter/native roots and remembered old owners, traces young edges, and sweeps only young slots.
3. Promote every survivor **in place** to old. Reset remembered owners afterward because there are no remaining young objects; future old stores must be watched again.
4. Old→old edges need not be traced recursively for a minor. Old objects are retained regardless of current reachability until a major; their remembered young children can consequently survive an extra cycle.
5. Trigger a major from old-growth/headroom/survival statistics. First complete a minor, so the young generation is empty. Disable young allocation for the duration of this major.
6. Clear/recycle major side bitmaps, publish all roots, and mark the strong graph incrementally. New allocations go directly old and are enqueued on publication during mark.
7. Use owner regray insertion barriers during marking. Roots/register stacks are rescanned in a final stop-the-world remark; drain all pending dirty work before fixing the death set.
8. Discover weak/finalizer candidates, preserve pending-finalizer graphs, and complete marking before sweeping. Perform arena sweep incrementally; allocations during sweep use already-swept arenas or new arenas, never unprocessed dead-slot state.
9. Sweep the fixed candidate population, return to ordinary mode, and dispatch rooted weak/finalizer callbacks at safe bytecode boundaries. New allocations resume young; retained finalizer graphs are reclaimable by a later cycle.

During active major marking there are no young objects, so remembering an old owner is conservative bookkeeping for the next young epoch, not a second live collection algorithm.
This intentionally sacrifices nursery efficiency during a major in exchange for fewer cross-collector invariants.
If workloads spend almost all their time in major collection, the headroom/pacing design is failing; measure that before adding simultaneous nursery/major machinery.
Do not take the proposal's adaptive generational claims as evidence for this different promotion policy.

Use initial young budget of 1–4 MiB and major start around 1.5–2× the last measured live old footprint, also honoring absolute memory limits.
Charge pointer slots visited, bitmap words processed, and external bytes allocated separately; calibrate their work weights from benchmarks.
Run slices at allocating handlers/calls/backedges, with a cheap epoch/debt poll on long nonallocating loops.
A live stack can shrink without further allocations; eventually reaching a safepoint must still permit collection.
Large table scans use chunk cursors; mutations of already scanned portions invalidate/restart the cursor or dirty corresponding cards.
For a coarse owner-only implementation, mark the owner black/watchable before a chunk, record a restart flag on any triggering store, and restart from zero when resumed.
Queue deduplication must **not** discard that restart flag just because a chunk task is already pending.
The final remark can finish a repeatedly dirtied object atomically; this is not a hard-real-time collector.

### 4.4 One hot byte check for both barrier purposes

Maintain a cached `WATCH` bit at header offset 8.
Its conservative invariant is:

```text
WATCH must be set if OLD && !REMEMBERED,
                   or owner is major-black in the active mark epoch.
WATCH may additionally be set; false positives are safe.
```

The mark/black state is authoritative in side bitmaps, not inferred from stale inline color bits.
A scanner sets side-black and WATCH before exposing mutator execution after scanning an owner/chunk.
A slow store remembers an unremembered old owner once, and regrays a major-black owner once; it then recomputes WATCH.
Remembered owners may have WATCH cleared until a scanner blackens them again.
At minor completion, clear REMEMBERED and set WATCH on each remembered/promoted owner; no full-heap walk is needed.
Before sweeping dead objects, remove/compact remembered/worklist entries referring to the candidate dead population.
Otherwise an old remembered pointer could outlive a freed/reused slot.

ARM64 fast path, assuming the destination address and owner are already known:

```asm
// Value8: xvalue contains one tagged word.
str   xvalue, [xslot]
ldrb  wtmp, [xowner, #8]
tbnz  wtmp, #WATCH_BIT, .Lstore_slow
// No allocation, safepoint, Python call, or collector interleaving here.
```

For the 16-byte representation use `stp xpayload, xtag, [xslot]`; the header load/branch is identical.
If slot addressing is indexed, form a byte address first; do not assume an ARM64 paired store supports every scaled register-index addressing mode.
X64 sketch:

```asm
mov   [rslot], rvalue        // Value8; two stores or a 16-byte move for Value16
 test byte ptr [rowner+8], WATCH_MASK
jnz   store_slow
```

Slow path algorithm, not a Rust-compilable implementation:

```text
if old(owner) and not remembered(owner):
    set REMEMBERED; append owner to the infallible remembered queue
if major_marking and side_black(owner):
    clear side_black; set scan-restart if needed
    enqueue-or-retain owner task, with queue deduplication
WATCH := (old and not remembered) or (major_marking and side_black)
return directly to handler continuation, without a safepoint
```

For object fields, dict keys/values, list elements, cells, type-pointer replacement, and raw-buffer writes, pass the **Python owner**, never the backing allocation address.
Bulk stores run one owner barrier before an indivisible no-safepoint batch, or repeat it at each resumable chunk boundary.
Even a nonpointer value store may run the cheap owner check; skipping it only when the handler statically proves “cannot install a reference” is an optional opcode specialization.
Do not copy `uv->closed` tests if all Python cells are always heap cells.
A forward child-marking barrier for cells is an alternative to measure, not required by this unified owner design.
The two-instruction ARM64 barrier **check** is `ldrb+tbnz`; payload store, slow bookkeeping, remembered-owner rescanning, and register preservation are extra costs.

### 4.5 Values, frame roots, and stack memory

Both choices work with precise tracing:

| Contract | 8-byte tagged Value | 16-byte payload+tag Value |
|---|---|---|
| Slot storage | 8 bytes, one word store | 16 bytes, paired/two-word store |
| 64-byte line capacity | 8 values | 4 values |
| Pointer classification | decode tag bits, then recover pointer | load/check tag, use payload pointer |
| Owner-only barrier | unchanged | unchanged |
| List backing bytes | `8*capacity` | `16*capacity` |
| Cell object rounded to 16-byte class | 32 bytes | 32 bytes |
| Active-frame scan traffic | at least 8 bytes/slot | up to 16 bytes/slot; tag-first can skip nonpointer payload loads |

The cell sizes follow the proposed 16-byte header and allocator rounding, not current LuaJIT sizes.
A double-width slot is not assumed atomically published; the single-mutator/no-safepoint store invariant makes tearing unobservable to GC.
Concurrent tracing would require a different protocol and is out of scope for this design.
An 8-byte representation must expose an exact pointer predicate and any address-range constraints to the allocator.
A 16-byte representation must keep pointer provenance in its payload union and not casually round-trip pointer payloads through arithmetic integers.
Arena-address calculations use the agreed raw-pointer/address API; Rust references are not retained across collection/reallocation.

```rust
#[repr(C)]
pub struct FrameRecord {
    pub prev_index: u32,
    pub base_slot: u32,
    pub initialized_slots: u32,
    pub pc: u32,             // safepoint/restart convention agreed with bytecode
    pub code: *mut CodeObject,
    pub globals: *mut DictObject,
    pub closure: *mut TupleObject,
}
```

Frame records and Value slots live in pooled growable per-thread vectors, not one heap allocation per ordinary Python call.
Indices survive vector relocation; a handler reloads cached base pointers after any helper that can grow/reenter.
Frame-associated exception/continuation/await state is explicitly rooted in the owning frame/thread record even if omitted from this minimal layout.
An uninitialized Python local is an immediate `Unbound` value, never uninitialized Rust memory.
All scanner-visible slots are initialized before raising `initialized_slots` or linking the frame.
Frame creation reserves call/exception scratch capacity before staging arguments.
Dropping a frame unlinks it and invalidates/clears its former logical slots; a later frame initializes before publication.
A generator/suspended coroutine owns a separately traced saved frame/slot segment; capture/detach and resume publish roots without a gap.

**Precise-root safepoint contract:**

1. Save current code/PC, frame chain, initialized slot ranges, thread exception state, active call arguments, and temporary root-chain head.
2. Every GC pointer in an asm temporary that remains live across the safepoint must also be in a published typed slot or explicit native-root entry.
3. Scan all initialized/live logical frame slots by tag, plus each frame's pointer fields and all native roots; never conservatively scan arbitrary Rust/C stack words.
4. Root pending return values and pending exceptions before any fallible/reentrant allocation, including a caller whose callee frame is about to be removed.
5. At the major mark/sweep boundary rescan active and suspended reachable frame owners/root ranges and drain dirty-owner work before declaring any object dead.
6. After a helper reload frame/slot bases; neither a `&mut Value` nor an element/stack raw pointer may outlive a possible relocation/reentrant operation.

Heap cells are allocated when a Python variable is known to be captured, rather than borrowing open stack-slot pointers.
That spends a cell allocation but removes Lua's open-upvalue relocation/global-list protocol and makes suspended frame ownership clearer.
The compiler/frame owner must agree which locals are cells; GC does not infer this by scanning machine registers.
Do not aggressively discard visible locals just because compiler dataflow says their next read is absent: `locals()`, debugger/frame exposure, and traceback retention require a separately specified visibility policy.
Dead compiler-only temporaries can be cleared, and dead slot ranges excluded, without conservatively retaining stale object pointers.

### 4.6 Finalizers, weakrefs, resurrection, and emergency paths

Finalization strategy is tracing-native rather than “run destructors while freeing memory”:

1. Finish strong marking and final root remark. Identify the unmarked candidate population, including potentially finalizable user objects using current type metadata.
2. For unmarked weak targets, clear live weakref objects before reclamation and queue their callbacks newest-first per target. Do not invoke callbacks for weakref objects that are themselves unreachable. Callback closures are strong fields of their weakref objects.
3. Set pending/finalized state for finalizer candidates and strongly trace each candidate's full graph into a retained set. Root callback/finalizer queue entries independently of incidental native locals.
4. Sweep other dead objects only after this preservation closure is complete. Neither an eventual `__del__` nor weak callback can observe freed fields in a retained graph.
5. After sweep, run weak callbacks and then `__del__`/generator-close callbacks at a safe interpreter boundary. Save/restore the active Python exception, protect reentry, and report exceptions through an unraisable-exception path.
6. Remove temporary queue roots after each callback batch. Resurrected objects survive through ordinary roots; already-cleared weakrefs stay cleared and the finalized bit prevents a second `__del__`.
7. Reclaim nonresurrected finalized objects and their otherwise-dead graphs in a subsequent collection. No field-clearing/zombie phase is necessary; this deliberately delays storage reclamation rather than attempting immediate recursive disposal.

The preserved graph means a weakref to an object that is later resurrected can already be dead; document this death-notification policy rather than claiming exact CPython acyclic timing.
New objects created by callbacks belong to a later allocation epoch, not the fixed candidate set being swept.
During a callback batch defer nested automatic GC and coalesce explicit nested collection requests; enforce heap limits and permit allocation failure rather than recursively finalizing half-processed objects.
The pending queue roots still protect all remaining candidates during arbitrary Python reentry.
Minor collection applies the same young-target rules and promotes retained/finalizable young graphs; old candidates await a major.
A resource-pressure collection drains its safe callback batch before retrying an OS acquisition; user code can still retain/resurrect the resource or fail to close it.
Shutdown runs explicitly registered exit finalizers in the promised library order, while treating general `__del__` ordering as unspecified; `weakref.finalize` documents reverse-creation shutdown order [P3].
No callback runs inside an assembly store barrier, allocator metadata update, or while holding a nonreentrant arena lock.

### 4.7 Unsafe invariants that must be testable

- One mutator per heap; cross-thread Python object publication uses a defined owning-thread/safepoint protocol, not unsynchronized raw pointer sharing.
- Every allocated slot's layout agrees with its scanner, allocation bitmap, and class size until death; user `__class__` changes cannot change that layout.
- Managed object addresses never change, even when their backing arrays move.
- Every strong edge is scanned or protected by the barrier/root protocol; weak edges are identified explicitly.
- Header/type/backing-buffer publication cannot be interrupted by GC before initialization; constructors either reserve first or use explicit rooted partially-initialized states.
- No helper may collect implicitly while the caller assumes raw registers are roots; allocation slow paths have declared safepoint effects.
- Barrier worklists are infallible and deduplicated without losing chunk-rescan state; dead slot addresses are removed before reuse.
- Full root remark and all dirty work precede sweep. Finalizer retention and weak clearing precede freeing their target population.
- Side mark/black state is epoch-correct; WATCH may overapproximate but must never be falsely clear when an insertion/remembered barrier is required.
- Scanners and sweep destructors do not execute Python; Rust destructors for arena payloads must not recursively call back into the interpreter.

## 5. Cross-subsystem contracts

**01 — Values/numbers:** export `is_gc_pointer`, exact pointer extraction, and all immediate tags including `Unbound`. Numeric payload buffers are raw allocations accounted to their owner; bigint objects still mark their type. Decide immediate-value identity/materialization independently. Provide both 8/16-byte slot sizes to asm generators; if pointer encoding limits address bits, allocator failure/probing policy is part of that ABI.

**02 — Strings/buffers:** identify strong/weak/immortal intern tables and root temporary builders. Resizing buffers may move only raw storage; Python-visible object identity remains stable. Embedded attributes/type edges make a subclassed string object traversable even if character data is pointer-free. Report external capacity changes to GC pressure accounting.

**03 — Containers/classes:** every mutable pointer installation, including keys, descriptors, MRO/type/shape changes, cell values, and attribute storage, takes the Python owner barrier. Raw backing buffers cannot bypass it. Scanner iteration tolerates tombstones and scans only initialized entries. Specify weak-container semantics and callback unlink behavior; do not assume Lua's string-special-cased weak tables.

**05 — Dispatch:** use the fixed header offset/WATCH bit and no-safepoint barrier slow ABI. Save roots before GC/allocation helpers, reload moved stack bases afterward, and include backedge/call polls so debt is eventually serviced. Future JIT entry must expose reconstruction maps before collection; no JIT-specific GC scaffolding is needed now.

**06 — Frames/control:** agree frame/slot ownership, PC convention, initialized ranges, native-root ABI, exception/traceback roots, generator detach/resume, emergency error slots, and suspension safepoints. Return/error objects stay rooted while frames unlink. No open upvalue pointer into relocatable storage under this proposed heap-cell design.

**07/08 — Compiler/bytecode:** know captured-cell variables and maximum ordinary frame slots; initialize Unbound values; annotate instructions/helpers that allocate, reenter, or suspend. Maintain precise temporary liveness without discarding introspectable local state. A pointer-creating opcode is not necessarily the only safepoint; long loops need bounded poll distance.

**Allocator/GC internal ABI:** type/layout fields and WATCH offset are frozen across Rust and both asm targets; queue capacity is reserved before allocation publication; large-object maps and backing buffers participate in both tracing/accounting; arena generations and allocation epochs remain stable across incremental sweep.

## 6. Risks & validation plan

These are proposed validation runs, **not executed measurements** of our nonexistent interpreter.
The only experiments actually run are listed in §2.10 and the header probe in §2.1.

| Claim/risk | Concrete experiment | Required observations |
|---|---|---|
| No RC traffic pays off | 100M local moves, list reads, argument passing; tagged int/object mixtures | instructions/op, loads/stores, branch misses; separate dispatch cost from collection |
| Arena allocation wins | 32/48/64-byte object churn; fixed live fractions 0%, 1%, 50%, 95%; compare system malloc | cycles/allocation, committed bytes, RSS, mmap count, per-class slack |
| Nonmoving fragmentation acceptable | retain one random object per arena while churning the rest; mixed variable-size buffers | RSS/live ratio, empty arenas returned, tail latency of reuse; expose worst case rather than hiding it |
| Minor collections avoid old scans | 1M-entry persistent graph plus ephemeral expression/call temporaries | young bytes scanned, old owners visited, promotion ratio, major frequency |
| WATCH amortizes writes | repeat stores into one old owner vs 1M distinct owners; nil/int/young/old values | fast/slow barrier counts, cache misses, bytes rescanned; test both value widths |
| Missing generational edge | old list/dict/cell/type gains only reference to a young object immediately before minor | target survives; negative control without edge dies; randomized mutation schedules |
| Incremental insertion sound | force a safepoint after every handler and between container scan chunks; mutate scanned prefixes | no reachable object freed, chunk-restart flags observed, queue dedup preserves work |
| Root publication precise | hold sole object reference in each temp/argument/result/exception slot; force collection at every helper | object survives exactly while published; no conservative native-stack rescue |
| Stack relocation safe | deep recursion with cells, descriptor calls, tracing hooks, generator suspension, traceback retention | no stale BASE/slot pointers; exposed locals retain values; capacity high-watermark behavior |
| Deferred finalization safe | mutually cyclic `__del__`; graph resurrection; weak callback mutates classes/containers; generators with `finally` | once-only finalization, intact graph access, weakrefs remain dead, unraisable exceptions preserve active error |
| Weakref ordering correct | three refs per target; drop middle ref; mix reachable/unreachable callback cycles | newest-live callback first; no callback for dead weakref; cached weakref hash behavior |
| Pressure policy useful | repeatedly open resources without closing; separate `with` and bare-alias variants | explicit close immediate; best-effort pressure GC bounded by policy; no fake prompt-lifetime promise |
| Pacing finishes | burst allocation then nonallocating loop; repeatedly dirtied huge dict; finalizer allocating faster than GC | debt progression, max pause, major occupancy fraction, predictable memory-limit exception |
| Finalizer retention cost | large graph held by one unreachable finalizable node | retained bytes reported separately; reclaimed after later collection absent resurrection |
| Value-width tradeoff | identical list/dict/frame scan workloads built with Value8 and Value16 | bandwidth, LLC/L1 misses, branch misses, alloc bytes/op; no assumed 2× wall-time factor |
| Metadata-only sweep wins | large heap of unreferenced leaf buffers with hot mutator data | object-data cache lines touched by sweep, bitmap bandwidth, user-data cache eviction |

Use ASan-compatible OS allocations, debug scanner verification, arena poison on free, allocation-epoch assertions, and a slow full-graph oracle in development builds.
Randomize collection points and compare reachable sets against the oracle after each completed strong-mark boundary, before adding weak/finalizer policy.
Do not rely on memory sanitizers alone: a missed barrier can appear to work until the freed slot is reused with another layout.
Benchmark total CPU **including** eventual reclamation, peak committed/RSS, pause distributions, and resource behavior; report JIT/interpreter mode explicitly.
The wiki's ultra-fast-sweep/barrier claims are hypotheses to validate in our workload, not permission to omit Python type edges or resurrection rules.

### Reference URLs

- **[L3]** Archived LuaJIT wiki, “New Garbage Collector”: <http://yanl.cc/luajit-wiki/New-Garbage-Collector.html>. Historical canonical URL: <https://wiki.luajit.org/New-Garbage-Collector>.
- **[L4]** Tarantool's explicitly labeled copy, with web-archive provenance: <https://github.com/tarantool/tarantool/wiki/LuaJIT-3.0-new-Garbage-Collector>.
- **[L5]** LuaJIT upstream tracking issue #38, “New Garbage Collector”: <https://github.com/LuaJIT/LuaJIT/issues/38>.
- **[P1]** Python data model, object lifetime/identity/resources: <https://docs.python.org/3/reference/datamodel.html#objects-values-and-types>.
- **[P2]** PEP 442, safe object finalization, cyclic-isolate ordering, resurrection: <https://peps.python.org/pep-0442/>.
- **[P3]** Python weakref semantics and `weakref.finalize`: <https://docs.python.org/3/library/weakref.html>.
- **[P4]** PyPy GC documentation, incminimark strategy and latency caveats: <https://doc.pypy.org/en/latest/gc_info.html>.
- **[P5]** PyPy GC-related compatibility differences, file/socket closure, resource diagnostics, and pressure-GC warning: <https://doc.pypy.org/en/latest/cpython_differences.html#differences-related-to-garbage-collection-strategies>.
- **[P6]** Python `ResourceWarning`, resource-usage warnings: <https://docs.python.org/3/library/exceptions.html#ResourceWarning>.

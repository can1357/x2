# `gc` crate contract

The heap and garbage collector of x2: what `objects`, `vm` and `builtins` code against. It implements PLAN.md §2.3 (heap and GC) and the value-stack part of §2.5 (rule F1). The rules in [heap-gc.md](heap-gc.md) apply unchanged; this file says how to obey them with this crate's API. Everything named here is exported from the crate root (`gc::…`).

## Model in one paragraph

Tracing, non-moving, generational mark-sweep with one mutator at a time per heap: the thread holding the GIL (ADR 0088); a parked thread's saved state and native-stack range are roots. Every object starts with an `abi::GcHeader`, is 16-byte aligned and lies below `2**47`, so it fits a NaN-boxed `abi::Value` (rule V7). Objects of at most 8192 bytes (header included) live in size-class arenas carved from one address-space reservation, with side allocation, mark, age and freeze bitmaps; bigger objects of at most 256 KiB (whole pages) share 2 MiB pool chunks, and the rest get their own mapping. Objects never move. Generations are in place: minors free young garbage and promote most ordinary survivors. Eligible leaves can stay young for one more minor; newly discovered finalizers and their otherwise-dead referents also stay young. Major collections mark incrementally and finish stop-the-world. Collection happens only on the allocation slow path (when the nursery or the object threshold runs out, at every allocation in stress mode, or to avoid running out of memory) or when `Heap::collect` / `Heap::collect_young` is called (rule G4). Roots are the embedder's precise roots, reported through a `RootSource`, a conservative scan of the native stack and callee-saved registers, the frozen objects and the finalizer queue.

An allocation-triggered or explicit collection spills the mutator's callee-saved
registers at entry, before the allocator or collector touches a grant. The scan
skips the allocator's and collector's frames: their registers and spills can hold
addresses of slots without making them live. An explicit native floor can further
restrict the stack frames scanned, but the entry register snapshot is still read.
OOM retry keeps the original allocation entry boundary and reports its pending type
separately, as other allocation-triggered collections do. Parked-thread scans are unchanged.

## Phase 7 design: generations, write barrier, incremental marking, finalizers

This section is the Phase 7 contract. Store-path owners (objects, vm, builtins) code against it now; the API tables below list the exact signatures once they land.

### (a) In-place generations

- **Young and old.** New objects are *young*. A minor normally promotes reachable young objects; a major promotes all survivors. Promotion changes age in place: objects never move.
  - Old-generation membership lives in a side `old` bitmap per arena (a flag per large object), mirrored by `GcFlags::OLD` in the header.
  - A leaf kept young in an arena records its first survival in `GcFlags::AGED` (bit 7 of the existing GC byte). Fresh allocations clear it. Promotion clears `AGED` and sets `OLD | WATCH`; the minor walk sets the side age bit at promotion, and the major sweep sets it after remark. The verifier rejects `OLD | AGED`.
- **Minor collection.**
  - Marks only young objects. Its roots are:
    - the precise roots (`RootSource::report`, the whole value stack);
    - the conservative native stack and registers;
    - objects already on the finalizer queue when marking starts;
    - the children of every fully remembered old object, and the dirty cards of partially dirty old containers.
  - Old objects are treated as live and are not traced (sticky marks).
  - **Eligible leaves stay young once.** In an arena, only objects whose constructor certified `NO_FIELDS` may age. The collector still traces their exact header type. It enables arena aging for a later minor when a byte-paced sample finds that ordinary marking reached certified arena leaves amounting to at least one eighth of all young candidates by object count. Once enabled, it disables aging below one sixteenth; the gap avoids switching on every sample near the threshold. In the 262,144-entry string ring, roughly half or more of young candidates survived and many died before their next minor; in the 1,024-entry ring fewer than 1% survived, so there was little old-generation work to save by rescanning survivors. Forced and stress collections do not train the policy.
    - *Large objects.* A minor that starts with a large byte string, str or big int allocated since the last sweep (`LargeObjects::start_aging`) can also keep such a leaf young on its first ordinary survival. This lets a loop replacing a multi-megabyte string free each superseded result young rather than waiting for a major.
    - *Roots.* `Roots::stable_values` reports roots that the source reports again at every collection while it holds them (including `Roots::value_stack`). Other precise roots pin eligible leaves they reach directly, so those leaves promote immediately: a source may report a constant or cached name only once in a minor.
    - *Old owners.* When a leaf stays young, the next minor replays the remembered owners and newly promoted owners that can still refer to it (`Heap::held`), including owners that may receive an elided store after the minor. Old weak-key tables settled by the minor are replayed too. Whole owners are watched again, so later stores take their barriers as usual. If replaying whole owners would exceed 4,096 entries (`HELD_LIMIT`), the minor promotes the leaves instead. A major clears the held list; `discard_unpublished_bytes` removes a discarded owner. Dirty cards that may still refer to a young leaf stay in the dirty log. Tags are invalidated before rebuilding that log, so a cached barrier hit can never stand in for an unrecorded card.
    - *Pacing.* A leaf kept young counts as a young survivor, not a promotion. If the next ordinary minor walk reaches it again, it promotes; if that minor finds it unreachable, it can free it without a major.
  - **Finalizers.** A registered finalizer object reached by ordinary marking promotes, even if it is a leaf. After the weak sweep, newly discovered finalizer objects and their otherwise-dead referents are rescued and remain young without advancing their age. Once the queue drains, the next minor can free them if they are unreachable.
  - Old roots cost nothing: `Roots::value`/`object` drop, in a minor, any old root (outside a major cycle, where minors never run, the header's `OLD` flag is the side bitmaps' age). An arena object's age is read from its arena descriptor, which answers at once for an arena holding no young object, or from the age bitmap; only a large object's is read from its header. The runtime's roots are mostly old and scattered, and their headers would each cost a cache miss: this cut a JS minor's root report by about a quarter. The runtime's method cache reports only the young names it stored since the previous collection, and the subclass table skips minors when no class was added (an empty `gc.collect(0)`: 38.6 → 15.2 µs, after `import asyncio` 61 → 19 µs). The interned-string table likewise reports only the `intern_static` results cached since the previous collection (all of them in a major); a JS program's minor no longer walks its thousands of static spellings (binarytrees: about 30,000 of a minor's 75,000 fixed cycles). The conservative stack scan rejects a word with one range test unless it, or the address it NaN-boxes, lies between the lowest and highest heap address (arena reservation and large mappings), before any arena or large-object lookup.
  - It sweeps only arenas used for allocation or still holding young survivors, plus the large objects.
  - Remembered owners and dirty cards are traced before finalizer discovery. The minor consumes those entries, retaining the replay described above where a leaf can still be young.
- **Major collection.** Marks everything and frees every unmarked object, young or old; survivors are old. It runs incrementally (part (c)) unless forced:
  - forced by `collect()`;
  - forced by running out of memory;
  - forced when the reservation fills.
- **Triggers** (all on the allocation slow path; the fast path only checks and advances the cursor):
  - **Minor.**
    - When the bytes allocated since the last collection, plus external bytes noted since, would pass the active nursery budget (starts at 2 MiB by default; see [Collection triggers](#collection-triggers)).
    - Or when the optional object cap is reached after an explicit `gc.set_threshold` request for tighter pacing.
  - **Turn end.** An event loop tells the heap when a turn ends (`Heap::note_turn`; the JS host calls it after its job queues drain, before the next timers, IO callbacks and immediates) and calls `Heap::collect_at_turn` when that says so. The rules below hold in *burst mode* alone. A turn that allocated at least an eighth of the nursery budget enters it: at such a turn's end much of the nursery has just died. Four smaller turns in a row leave it and drop what the rules left pending (a cycle or a budget asked of the turn's end, the turn-sized budget). Where every turn is small a turn's end is always near and tells the heap nothing: it then collects by its budget and limits alone, as a heap without an event loop, and `note_turn` only counts the turn's bytes (two loads, a subtraction, a store and a compare). Turns before the first collection never count: start-up runs in a nursery of its own size. A turn's bytes are the growth of `bytes_allocated` over it, which counts cursor grants whole and falls when their unused parts are refunded; a turn that allocated less than was refunded in it counts as empty, and the test for a burst subtracts the grants still unused (a refill that takes a fresh 256 KiB arena is no burst).
    - **Minor at a turn's end.** In burst mode the heap runs a minor at a turn's end when automatic collection is on, no major cycle is in progress, and the next turn would not fit: the bytes allocated since the last collection plus those of the turn that just ended pass the nursery budget, with at least an eighth of the budget in use. What the turn allocated is mostly dead there, so the minor marks roots only and the next turn starts with an empty nursery; otherwise the budget runs out inside a later turn's burst, whose objects are all live then and get promoted for nothing. The minor is an automatic one in every respect: a sample for the budget when the allocation path's would be, with the turn's bytes as the pending allocation. A program with one burst turn pays one such minor (20k promises created at once: 31 minors instead of 30); programs of small turns and programs without an event loop pay none.
    - **Major cycle at a turn's end.** A heap in burst mode that was told of a turn's end since its last-but-one major collection starts its major cycle at a turn's end: inside a turn the cycle starts only past four times the growth (with the default, 3× what the last major left instead of 1.5×), and a minor that leaves old bytes past the ordinary limit asks the next turn's end to run it, whatever the nursery holds then. There the turn's burst is dead, so the cycle marks the live heap alone; a cycle that starts inside a turn also marks the pending burst, measures it as live (which raises the next limit) and keeps what the turn allocates while it marks. When the last major left at most 64 MiB the cycle runs in that one pause (about 13 ms per 50 MiB of live objects, so up to about 17 ms: longer than a marking slice, as short as a minor that keeps a burst) and trains the nursery ceiling and the growth like any automatic cycle; a larger heap gets the incremental cycle. Two majors in a row without a turn's end in between return the heap to the ordinary limit.
    - **Turn-sized budget.** A budget minor inside a turn that keeps at least as much as it frees found the turn's burst live. The turn's end then holds the nursery budget at the bytes that turn allocated plus an eighth, as a floor under the ceiling and the pause ceiling, if that fits the live bytes the last major left plus the premature promotions the majors measured (never past four times `max_budget_bytes`). With the budget above the burst no minor runs inside such a turn, and the turn's-end minor frees the burst unmarked. Four turn's-end checks in a row after turns under half the floor end it. A turn too long to hold is handled by the next rule.
    - **Burst-sized budget for a long turn.** A turn too long to hold may still open with a burst that dies inside it (50k updates queued, then delivered one by one): a first minor that runs before the burst died keeps all of it, and one that runs after it keeps none. When majors measured premature promotion, the end of such a turn (too long to hold, with a budget minor that kept at least as much as it freed) holds the budget at the live bytes the last major left plus that measure, never past four times `max_budget_bytes`: the same bytes a turn may take to be held whole, as a floor under the ceiling and the pause ceiling. Every later turn's end restores the floor from the live bytes and the measure as they are then, so it follows both down. It ends, and the budget returns to the ceiling, when four turn's-end checks in a row follow turns under half of it, when burst mode ends, when the turns fit a turn-sized budget, and when the share of the measure in it falls under 4 MiB. That share is the measure itself, halved by a first minor of a turn that took longer than the 12 ms minor target, and less an eighth for each automatic major after which the minors had promoted under 4 MiB: a nursery that holds the burst promotes as little as one with no burst to hold, so nothing but a smaller budget tells them apart. A turn's first minor that keeps most again restores the whole measure; one that keeps most at the whole measure ends the floor until a major measures more premature bytes, since no budget the nursery may have holds that burst. Without a measure, or after that, a turn too long to hold starts the next one at half the ceiling: its first minor finds the burst live at any budget, and promotes less of it at a small one; the samples inside the turn grow the budget back. pi's fan-out with a handler allocates 576 MiB per turn on a 52 MiB heap, and the 50k updates the turn opens with stay pending for its first 65 to 80 MiB: a first minor after 30, 48 or 64 MiB promoted 21, 34 or 44 MiB of them, one after 80 MiB or more 0.6 MiB. The majors measured 56 MiB of premature promotion, so the floor is 107 MiB. Per 50k updates the minors then promote 3k to 6k objects instead of 130k to 250k: 3.3 ms of pauses instead of 11 ms with an explicit collection between batches (peak RSS 383 MB against 380 MB) and instead of 23 to 26 ms without (434 MB against 409 MB), and 36.0k instructions per update instead of 38.5k.
    - **Measured** on pi's event fan-out without explicit collections, per 50k updates. Without a handler (75 MiB and 50k pending updates per turn): from a minor promoting about 450k objects and a major in most turns (15 ms of pauses, 13.3k instructions per update) to one 0.2 ms minor that promotes nothing from the sixth batch on, peak RSS 400 MB against 480 MB. With a handler (588 MiB per turn, too long to hold): 9–14 minors and a major at the turn's end in about half the batches, the same in every run, 20–22 ms of pauses and peak RSS 394–398 MB, against 8–21 minors and 0–2 majors starting inside the burst, 30 ms and 441–488 MB.
  - **Major cycle start.** At the end of a minor, when old bytes (heap + external) exceed `max(major_floor, old_after_last_major × (100 + major_growth_percent) / 100)`.
    - `major_growth_percent` defaults to 50, so above the floor the old-space trigger stays at 1.5× its last measured live size.
    - `major_floor` is at least the starting nursery and normally 16 MiB. JS/TS main programs use a 128 MiB startup floor until a major frees at least one eighth of the old managed bytes, or an explicit growth-policy request restores normal pacing. While it holds, the growth above it is doubled (2 × `major_growth_percent`). This avoids repeatedly tracing a growing module graph; nursery adaptation does not move the floor.
    - **Backoff.** From the second automatic major in a row that frees less than one eighth of the old managed bytes, each doubles the growth the next cycle waits for, at most twice (4 × `major_growth_percent`: with the default, a cycle starts at 3× what the last major left). The doubled growth applies only while the automatic minors since the last major promoted at least half of the young bytes they examined, so a program that turns to churning short-lived objects is back at the ordinary limit at once. An automatic major that frees an eighth, or an explicit growth-policy request, restores the ordinary growth. Explicit collections do not train it, except that an automatic cycle one of them supersedes counts as a major that freed nothing. The larger of this factor and the startup doubling applies. A burst that keeps what it allocates until it ends is then not marked in full halfway for no garbage.
    - A second start condition paces old large leaf objects (byte strings, strs, big ints) and external memory by the marking work a major costs rather than by their own volume ("Collection triggers", Nov 18).
  - **During a major cycle,** no minors run. Byte and object allocation limits trigger marking slices instead; normal small allocations buy about 4 ms of marking per slice (see below).
- **Expected effect** (measurement owed by Main, I cannot run benchmarks):
  - Short-lived objects die in minors without tracing the old heap.
  - Old-heap growth drops from 2× to 1.5× live.
  - binary_trees' 221 MiB is dominated by per-instance dicts (each `Tree` node is an instance + dict + entry buffer) and the 2× growth policy. This phase addresses the second; Phase 8's inline instance values address the first.
- **Historical experiment: one survival for traced objects (wave after Gate 5).** Measured with the release binary (`x2 --gc-stats`, repeated on a quiet machine; `/usr/bin/time -l` for peak RSS; CPython 3.14.6 RSS for comparison):

  | Kernel | minors / majors / slices | promoted objects | total pause (user time) | peak RSS x2 / CPython |
  |---|---|---|---|---|
  | deltablue | 219 / 4 / 3 | 162,703 (743 per minor) | 24 ms (0.56 s) | 15.8 / 18.2 MiB |
  | raytrace | 61 / 13 / 13 | 5,689 | 19 ms (0.38 s) | 20.9 / 23.6 MiB |
  | binary_trees | 44 / 7 / 27 | 1,807,117 | 50 ms (0.20 s) | 51.5 / 64.1 MiB |
  | float_ops | 33 / 11 / 61 | 1,444,422 | 48 ms (0.30 s) | 37.7 / 48.7 MiB |

  Promoting at the second survival would only help objects that are alive at one minor and dead at the next one, about one nursery (4 MiB) of allocation later. On deltablue and raytrace little is promoted at all, so there is nothing to gain. On binary_trees most promotions are the stretch tree (depth 18, about 512k nodes), the long-lived tree and the depth-16 temporaries (about 8 MiB each). All of these span two minors and would be promoted anyway. The age only saves the half-built depth-14 temporaries (2 MiB each), roughly 15–30% of the promoted volume. On float_ops each round's 80,000 points stay alive about 1.3 nurseries, so most of them reach a second minor too. The cost side is fixed: every survivor is marked twice; old→young edges must stay remembered across minors, which ends the "no young object after a minor" invariant the barrier, the remembered set, the minor sweep scope (young arenas only) and the verifier rely on; and the arenas holding aged survivors join the next minor's sweep. With at most a third fewer promotions on one kernel and new invariants on every collector path, neither time nor memory improves clearly, so the one-survival policy stays. Where these kernels' collector time actually goes is marking: the majors' slices mark the live old data and the minors mark the young survivors (see "Collector cost" below), so the cost per marked object is the lever, not the promotion age.
- **Collector cost (same wave).** The pauses quoted above came from a loaded machine: pauses are wall-clock (`Instant`), and other jobs preempted the process. Repeated runs give binary_trees `max_pause_us` about 6,000 and `total_pause_us` about 50,000 (user 0.20 s, 25%), and float_ops about 2,000–3,300 and 48,000 (user 0.30 s, 16%). Every pause above 1 ms is a marking slice, a final remark or the full collection at exit (`finalize_at_exit`); the exit collection is the 6 ms pause on binary_trees. A profile of binary_trees (1 ms samples) puts about 18% of the run in the collector: marking slices 96 samples, minors 52, final remarks 32, the full sweep about 9. The remark rescans only the roots, the marked remembered owners and the objects allocated during the cycle, and the slices do most of the marking, so the cost is per object marked. Inside the mark loop, the age test and the mark were two separate arena lookups, each with an integer division by the slot size. Every object also pushed its type, which was popped, looked up twice and found marked again, once per object of that type: every `Tree` node in binary_trees. Changes:
  - one lookup per marked object (`mark_unless_old` on arenas and large objects);
  - slot index by multiplication: each arena keeps `ceil(2**32 / slot size)`, exact for every offset in a `2**18`-byte chunk (proof in `Arena::slot_of`, exhaustive test);
  - marking remembers the most recently reported type per storage family, so interleaved objects of the same builtin types do not repeatedly push those type edges (the first push is pending or already marked; a different subclass pointer is still reported);
  - large-object marking rejects addresses outside every mapping without a map lookup.

  Expected effect: about 35–45% fewer instructions per marked object, so the collector drops from about 18–25% to about 12–16% of binary_trees and from 16% to about 11% of float_ops. Pauses scale down by the same factor, and no pause above 10 ms remains (the exit collection was the largest at 6 ms). Peak memory is unchanged: neither the triggers nor the policy moved. **Major trigger kept at 1.5×.** A survival-adaptive growth (2× after a major that kept more than 80% of the old bytes) would skip about two of binary_trees' seven majors, the ones during the construction of the stretch and long-lived trees. It would also leave the limit at twice the dead stretch tree when that tree dies, which would let the old space reach about 64 MiB before the next major, against CPython's 64 MiB peak RSS. The memory target rules it out.
- **Allocation slow path (same wave).** The slow path runs once per cursor refill (at most 64 slots of a class). It used to count the slots of all 36 cursors twice per refill: once to size the refill and once to trim afterwards. The heap now keeps an upper bound on what the cursors hold. Every refill raises it, an exact count lowers it again, and emptying the cursors zeroes it. Far from a trigger the bound settles both checks, so a refill no longer scans the cursors; near a trigger the exact count runs as before, so the triggers stay exact. Expected effect: `Heap::alloc_slow`, 1–2.5% of deltablue and fannkuch samples, drops to roughly half. The fast path is unchanged (class lookup, cursor pop, header write, two counters). Buffers cannot grow in place: a small buffer fills a fixed-size slot and its neighbours are other objects' slots. Under the current list growth (`n + n/8 + 6`, rounded to 4) the next capacity almost never fits the slack of the current slot. That slack (for example 38 values in the 320-byte class where 32 were asked for) would only help if the container sized its capacity to the slot, which is a container-side change.

- **Historical experiment: general aging measured and removed (wave 2).** A switchable mode promoted at the second minor survival (aged bitmap per arena, remembered owners kept across minors for referents that stayed young, weak tables and the C API's binding list kept entries whose objects stayed young). Measured on x2-w4, user seconds / peak RSS MiB, `--jit=off` and `--jit=on`:

  | Kernel | CPython | one survival (off / on) | ageing (off / on) |
  | --- | --- | --- | --- |
  | float_ops | 0.65 / 49.3 | 0.31 / 35.9, 0.07 / 42.0 | 0.32 / 38.2, 0.09 / 45.2 |
  | binary_trees | 0.49 / 65.2 | 0.21 / 45.1, 0.09 / 45.6 | 0.21 / 46.6, 0.10 / 53.8 |
  | raytrace | 0.57 / 24.6 | 0.36 / 25.4, 0.11 / 27.1 | 0.36 / 25.3, crash |
  | deltablue | 0.62 / 19.2 | 0.44 / 16.6, 0.34 / 18.3 | 0.46 / 17.9, 0.34 / 18.1 |

  richards and chaos were equal. No kernel got faster, and peak RSS grew by 1.5–8 MiB, so the one-survival policy stays and the mode is gone. Its only defect found was in the arena lists: a minor re-listed an arena holding aged objects as young while also leaving it on `available`, so the next minor could close it (or list it twice) with its chunk still on `available`, and `refill` handed out a closed or foreign arena (raytrace `--jit=on` SIGSEGV writing `Arena::young` through a null descriptor; `--gc-verify` "invalid kind byte 0"). The JIT, `--no-quicken` and the extend-heavy loop only changed allocation timing. Without ageing an arena is never on both lists (`Arenas::sweep` doc).

### (b) The write barrier (`GcFlags::WATCH`)

- **Invariant.** `WATCH` is set ⇔ the object is `OLD` and not `REMEMBERED`. Young objects never have `WATCH`, so stores into them stay on the fast path.
- **Inline check.** `Heap::barrier(&self, owner: NonNull<GcHeader>)` is `#[inline(always)]`: load the `gc` byte at `GcHeader::GC_OFFSET` (8), test bit 0 (`WATCH`), and only if set call the `#[cold]` slow path. On arm64 that is `ldrb w, [owner, #8]; tbnz w, #0, slow`; on x86-64 `test byte [owner+8], 1; jnz slow`.
  - `Rt::barrier` / `Rt::barrier_object` / `ValueCell::set` in the objects crate already call it, so they inherit the check with no change.
  - The interpreter's store handlers call the same function; there is no separate asm form, and the compiler inlines it.
- **Whole-owner barrier.** Sets `REMEMBERED`, clears `WATCH`, and appends the owner to the remembered set. A minor scans the entire owner; major remark scans it only if marked. This supersedes any partial writes, including when a resize publishes a new backing buffer.
- **Indexed barrier.** `Heap::barrier_range(owner, extent, slots)` records logical item positions (list indices, ordered dict entry indices, or set buckets), never backing pointers. Below 1,024 entries or for a write spanning at least half the table it uses the whole-owner barrier. Otherwise it tracks 128-entry cards in sparse bitmaps. Partial owners **keep `WATCH`**: the next indexed write may dirty another card and an unindexed write must still be able to force a full scan. Collection clips cards to the current extent; ordinary marking, referent queries and the cyclic census still see the whole object.
- **Which stores need it: rule G3.** A new heap edge requires an indexed or whole-owner barrier with no allocation, Python call or safepoint between barrier and store. Copying only immediates introduces no edge. Moving a live entry must cover its destination even if the entry already belonged to this owner; changing storage or reindexing can always use the full barrier. `owner` is the object owning the field, never a buffer address. This covers:
  - container items and buffers (list, tuple, dict, set), including buffer copies on resize, sort, reverse and slice assignment;
  - instance trailing fields and `__slots__`;
  - cells;
  - generator/coroutine frame images;
  - function fields (defaults, closure, annotations, globals);
  - bound methods and iterators;
  - exception fields (args, traceback, cause, context);
  - type slot tables, type dicts, MRO and bases;
  - module dicts;
  - code constants and inline caches;
  - the header type pointer (`__class__` assignment, `set_ty`).

  **Initialising stores.** Stores into an object with no allocation since its own `alloc` need no barrier: it is still young and nothing can collect in between. Once the constructor has allocated anything else, a minor collection may have promoted the half-built object, so every later heap store into it needs the barrier. One `barrier(owner)` after the last such store, before the next allocation, is enough.
- **Barrier tests in fast handlers.** A leaf handler can skip logging a proven immediate. For a heap store, `Heap::needs_barrier(owner)` may be tested before any visible effect: if `WATCH` is set it must arrange the appropriate barrier, or bail to the generic writer. A clear `WATCH` remains sufficient only until the next allocation, collection or safepoint.
- **Not needed:**
  - immediates (`ValueCell::set_immediate`);
  - value-stack slots (always rescanned);
  - weak-table clearing in `sweep_weak` (immediates only);
  - stores into Rust-heap memory registered as roots.
- **What exists today.** About 60 `barrier` calls across `objects` (list, dict, set, tuple, layout `ValueCell`, typeobj, typeops, descr, native, registry), `vm` (cells, code constants, generator images, function, `__class__` assignment) and some `builtins` (io, itertools, intrinsics). Until now the barrier was a no-op, so a missing call cost nothing. From this phase on, a missing call is a use-after-free that `--gc-verify` reports. The per-owner list of missing call sites follows in the Phase 7 report.

### (c) Incremental major marking

- **Colours.** White = unmarked; gray = pushed on the mark stack, not yet marked; black = marked and traced (marking an object and tracing it happen together, atomically with respect to the mutator). The side mark bitmap is the authority.
- **Cycle start.**
  - **Automatic cycle:** first completes a minor, leaving the remembered set empty. Then it pushes the precise roots, the conservative native stack and registers, the frozen objects and the finalizer queue.
- **Slices.** Each normal slice earns `max(1024, 4 × objects allocated, live_objects × bytes / nursery_budget)` fresh marks from allocation since the preceding slice, including pending and external bytes. To spread this work out without letting allocation outpace marking, the collector moves the *next trigger*: after a nonterminal slice it estimates how many fresh marks fit in 4 ms from actual work and wall time, including duplicate edges and tracing. It triggers again when either the byte or object rate would earn that much work, and never waits longer than a quarter nursery. This is a soft target: a single large allocation pays its share at once, so programs growing large buffers do not build marking debt while minors are suspended. Stress mode uses slices of 16.
- **Invariant kept by the barrier.** A new edge from a black object to a white object not on the mark stack is covered by a remembered owner or by a dirty card. Young objects become `OLD | WATCH` when marked. Target age alone does not make a pointer store safe to skip during incremental marking.
  - **Weak reads need no read barrier.** A referent read from a weak reference and stored anywhere is caught: in a root or a young object (both rescanned at remark), or in an old object (remembered).
- **Remark (stop-the-world, once the mark stack is empty).** Rescans:
  - the precise roots and the value stack;
  - the conservative native stack and registers, read fresh at this point;
  - the children of every *marked* remembered owner, and the dirty cards of *marked* partially dirty owners;
  - every marked object allocated during the cycle.

  Each remark runs without allocation or Python code. If a normal allocation-triggered
  remark discovers more than one slice of fresh objects, it may return the remaining
  gray stack to incremental marking once. Remembered owners stay remembered, and new
  partial writes dirty cards again. A fresh remark must complete before any weak
  processing or sweeping; it cannot defer a second time. Bulk allocations, stress
  steps and explicit collections finish synchronously.
- **End of cycle, still stop-the-world, in order:**
  1. weak sweep (part (d));
  2. finalizer discovery and resurrection (part (d));
  3. sweep of every arena;
  4. promotion of all survivors;
  5. the remembered set is emptied, with `WATCH` set again on its surviving owners;
  6. `collection_finished`.
- **Floating garbage.** Marks are never taken back during a cycle: an object marked by a slice survives that cycle even if the mutator drops its last reference afterwards, and is freed by the next collection that marks from scratch (the next major, or any `collect()`).
- **Forced cycles.**
  - `collect()` and an out-of-memory retry run a whole major stop-the-world. If a cycle is in progress, they finish it first.
  - `gc.disable()` stops slices as well; an active cycle simply waits.
- **Frozen objects.** They are old, so minors skip them; majors still trace them as roots. Skipping them in majors too needs a persistent dirty set and is left for later.

#### Thread boundary for marking

Today every walk, including an incremental slice, runs on the collecting mutator
while it holds the interpreter's GIL. The GIL may belong to a different thread
at the next collection. A `TraceFn` is **not** a worker-thread callback:
`objects::cobject::CObject::trace` can call an extension's `tp_traverse` and
update the C API's cycle state on the interpreter thread. Likewise,
`objects::native::NativeObject` does not require its payload to be `Send` or
`Sync`. Moving just the gray stack to a helper does not transfer these rights.

`WATCH` and dirty cards preserve *reachability between safepoints*. They do not
synchronize memory accesses. For example, `List::trace` uses the length and
items pointer to form a slice; `list::sort` replaces the pointer and length in
separate stores and can run its barrier **after** those stores. A concurrent
reader could combine the old length with the empty backing. Even atomic mark
bits or a correct final remark cannot make this read safe.

**Design for a parallel major (not implemented).** Keep the mutator stopped
during each parallel interval. This avoids a second write barrier and preserves
the present meaning of a successful `needs_barrier` test.

1. The GIL owner publishes the allocation cursors and collects roots on the
   normal stack boundary. Parked threads contribute their saved state as today;
   a marker's stack is never a conservative root. The owner keeps the GIL.
2. Separate *worker-readable* scans from ordinary `KindOps::trace`. Opt in by
   registration, not by testing a kind number: embedders supply the callbacks.
   The opt-in must cover the **whole** scan (including type layout, subclass
   trailing fields, auxiliary buffers and shared owners). It must need no TLS,
   native hooks or mutable side state, and must permit simultaneous readers.
   All other callbacks, including native and C payloads, stay on the GIL owner.
3. Lend a bounded view of published, immovable allocations, not `&Heap`. Never
   dereference an unvalidated edge. Give each mark word a single writer (route
   candidates by arena) or an exclusively atomic claim operation. A worker's
   private stack and any edges in transit are gray. Do not race a header
   promotion with another object's scan of its owner, type or shared template:
   defer the `OLD | WATCH` header updates until all readers join, before the
   mutator can resume. Keep the side age unchanged until major sweep as today.
   Unsupported scans can return the **unclaimed** owner to the serial gray stack.
4. Stop issuing work at the fresh-object slice budget. Join and account for all
   outstanding packets, including a packet whose sender has not yet published
   its children. Run opaque callbacks without workers accessing the heap. Each
   claimed object's header type and strong edges must be reported before the
   next verifier, safepoint or weak processing; only unclaimed work may carry
   over on the ordinary gray stack. The normal remembered sets, dirty cards and
   marked-young remark still apply between intervals. Never let a worker retain
   an address across a pause: e.g. `discard_unpublished_bytes` may remove a gray
   address and reissue its slot immediately.
5. On the GIL owner, complete remark and settle ephemerons to a fixed point;
   preserve the existing weak sweep, finalizer discovery, resurrection and
   sweep order. The same join rule applies on force, OOM, unwind or teardown.
   Failed worker startup must leave its packet with the owner. A panic during
   scanning must not turn a partially scanned claim black: either replay it
   before resuming, or prevent reuse of the incomplete heap. A worker scoped
   to a pause cannot be inherited across a guest `fork`; a persistent worker
   would additionally need a child-side reset before use.

This is parallel *stop-the-world* work, not concurrent marking. Allowing
mutation while workers run would separately require a publication and
retirement protocol for resizable storage, uninitialized allocations, and
every VM/JIT/C writer; changing header or bitmap accesses alone is insufficient.

### (d) Finalizer and weak-reference queues

- **Registration.** An object that needs work when it dies calls `Heap::register_finalizer(object)`, normally right after allocation. Registration is idempotent: registering again (the class gained `__del__` later, `__class__` was assigned to a class with `__del__`) does nothing, because a side bit per object (next to the mark bits) records it; registering an object already `FINALIZED` does nothing either. Each object is queued at most once in its lifetime. This covers:
  - instances whose class has `__del__` (the objects crate registers at allocation, and, as CPython does, also registers existing instances when a class gains `__del__` later and objects whose `__class__` is set to a class with `__del__`; `register_finalizer` is idempotent);
  - suspended generators/coroutines with an active `try`/`with`;
  - coroutines never awaited;
  - unclosed io objects (`ResourceWarning`);
  - PEP 688 buffer exporters (`__release_buffer__`).

  The heap keeps registered objects in a young list (scanned by minors) and an old list (scanned by majors).
- **Discovery,** after marking (after remark for majors), in this order:
  1. **Weak sweep** (`RootSource::sweep_weak`) with the *pre-resurrection* liveness. Weak references to everything unreachable are cleared, including objects about to be resurrected, as CPython's `handle_weakrefs` does before finalizers.
  2. **Every registered object found dead** is moved onto the finalizer queue, all in this same collection, and gets `GcFlags::FINALIZED`. Then each queued object is marked and traced: it and everything it reaches survive this collection, which is the resurrection.
     - **Queue order: referrers before referents.** If dead object A reaches dead object B through the dead subgraph (directly or through unregistered dead objects), A is queued before B. A `TextIOWrapper` is queued before its `BufferedWriter`, which is queued before its `FileIO`; in `a = A(B())`, `A`'s `__del__` runs before `B`'s, as CPython's reference counting does.
     - **Cycles.** The objects of one strongly connected set (a cycle) are queued together, in registration order.
     - **Ties.** Among sets free to go next, the one holding the earliest registration goes first, so unrelated objects keep registration order.
     - The order is deterministic: it depends only on registration order and on the order trace functions report references.
     - **Cost.** When every dead object a newly dead registered object refers to is unregistered and refers to nothing (no trace function: strings, numbers, bytes), no registered object reaches another and the order is registration order: one trace per dead registered object, no walk. Otherwise one depth-first walk of the dead subgraph (iterative Tarjan) that leaves out the unregistered dead objects that refer to nothing, since they lead to no registered object (a stream's read chunk, its name, decoded text): each object's children are traced once; the walk's state is one address→index map and flat arrays of 32-bit indices (low links, components, child lists), about 40–60 bytes per object, released when the order is computed.
  3. **Sweep.**
- **Inert batches.** A closed or detached socket with the original native `__del__` remains registered, but that callback has no work. If *every* newly dead registered object is inert, the sweep frees them without queuing callbacks. In a mixed batch all participate normally: another finalizer can resurrect a closed socket, observe `gc.is_finalized()`, or give it a new descriptor. Reinitialization, `__class__` assignment and replacing an inherited native `__del__` invalidate the hint. The shutdown loop's test for work is unchanged.
- **Running finalizers.** Queued objects are roots until popped. The heap never runs them. `collection_finished` sees `HeapStats::finalizers_pending > 0`, and the embedder requests `Thread::POLL_WEAKREF`, the single "collector queues" poll bit (no separate finalizer bit).
  - At the next safe point the vm runs weak-reference callbacks first, then pops finalizers one by one with `Heap::pop_finalizer()`. Each popped object stays alive through the native local that holds it.
  - Per object, the vm dispatches on its kind/type: call `__del__`, close the generator, emit the coroutine `RuntimeWarning`, emit `ResourceWarning` and close, or release the buffer.
  - Errors go to `sys.unraisablehook` ("Exception ignored in: …"), as in CPython.
  - **Interrupted code stays untouched.** A finalizer or weak callback runs at whatever point the collection happened, possibly inside code iterating its own globals; CPython would have run it where the last reference dropped. `objects::finalize::finalize` and `Rt::service_weakref_callbacks` bracket the work with `Rt::enter_finalizer`/`leave_finalizer`, which record the interrupted frame (`Rt::finalizer_frame`). A warning attributed to that frame or an older one keeps its filename, line and module, but `_warnings` records it in a per-runtime registry (one dict per filename) instead of creating or updating the frame's `__warningregistry__`.
- **Once only.** A finalized object is never queued again (PEP 442). If its finalizer resurrected it, it lives on as an ordinary object; when it dies again it is simply freed.
- **Withdrawal.** An owner whose object's state makes its finalizer a no-op calls `Heap::unregister_finalizer(object)` (objects: `Rt::unregister_finalizer`, `finalize::withdraw_native_finalizer` for native `__del__`s, which keeps a subclass's own `__del__`): one side bit is cleared, the registration list drops the entry at the next collection that looks at it, and a dead withdrawn object is freed by the first collection that finds it instead of being resurrected with what it reaches. Users: finished generators and coroutines, asend/athrow awaitables past their first step, asyncio futures without an unretrieved exception and tasks no longer pending, released memoryviews, closed io streams (a successful `close()` of a Python subclass of the io base classes whose `closed` is IOBase's own flag, of a `FileIO`, or of a `BufferedReader`/`Writer`/`Random` or `TextIOWrapper` whose layers below are all closed that way, each read through its own native `closed`, while their `__del__` is IOBase's: that finalizer would only read `closed`. Only `__init__` reopens a native layer; it registers that layer again and, once a stream has withdrawn over a native layer, runs a full collection and registers every stream over the reopened layer again, so their finalizers see it open as CPython's do (`builtins::stdlib::io::closed_until_reinit`, `reregister_streams_over`)), exact `BytesIO` and `StringIO` from construction (that finalizer would only drop their own buffer). It may be registered again later.
- **At exit.** A native CLI JS/TS main skips the exit collection and finalizer queues after exit hooks (see `vm.md` §14). Otherwise the vm runs `collect()`, services the queues, then calls `Heap::queue_all_finalizers()` and services again. It queues every registered, not yet finalized, not withdrawn object referrers first over everything they reach (as `finalization_order` does for dead objects): an object goes before the registered objects it reaches unless they reach it back, so a text wrapper flushes into its buffered writer and that into its file before the file closes (CPython's reference counting tears them down in that order); unrelated objects and the members of one cycle keep registration order, and objects in between (not registered) go as soon as nothing reaches them, never holding back what they lead to. The vm calls `Heap::queue_exit_finalizers(first, roots, fence)` instead, in two stages as CPython's `finalize_modules`: the objects bound to module globals (import order, then global-name order) take the place of their registration, and the registered objects the `sys` and `builtins` dicts reach (fenced at `sys.modules` and the `sys` entries CPython clears first) stay registered; after the vm set `sys.stdout`/`sys.stderr` to `None`, `queue_all_finalizers` queues those. Corpus: `t5/exit_finalization/`, `t6/cpython_suite_e/exit_del_order.py`.
- **Weak tables in minors.** `sweep_weak` runs after every minor and major. In a minor, `Liveness` reports old objects as live.
- **Weak tables and resurrection.** Because finalizers resurrect after the weak sweep, a weak table must not keep any pointer to an object it judged dead, even though that object may stay allocated for one more cycle. That includes the target word of a *dropped* weakref object, which a finalizer may resurrect. Clear it to `None` too.

### (e) Gate 7: verifier and statistics

- **Verify mode.** `HeapConfig::verify` / `Heap::set_verify(bool)` (CLI `--gc-verify`) runs `verify()` at these points and panics with the first `VerifyError`:
  - before and after every minor;
  - after every marking slice;
  - before and after remark.

  Besides the existing checks, `verify` now checks:
  - **(1) Generational:** every old, non-`REMEMBERED` object has `WATCH` and no old object has `AGED`. An old owner's edges to young objects must be covered by the whole-owner set, the held-owner replay, or dirty cards; a missed target is `VerifyError::UnrecordedEdge`. Every `REMEMBERED` object is in the whole-owner set.
  - **(2) During marking:** the tri-colour invariant of (c) (`VerifyError::LostEdge`).
- **Statistics,** added to `HeapStats`:
  - `minor_collections`, `major_collections`, `mark_slices`, `promoted_objects`, `finalizers_queued`, `finalizers_pending`;
  - `committed_bytes` and `peak_committed_bytes`: committed arena chunks plus large mappings, including caches, the heap's share of RSS.

  **Function space.** The function entries (`Heap::alloc_function_uninit`, `try_alloc_function_granted`, and compiled code through `function_cursor_addr`) allocate `ObjKind::Function` objects in arenas of their own: a cursor per size class of their own, held apart from the two release-policy rows, and separate free-slot lists per size class. `vm::function` and the JIT's inline `NEWFUNC` use them; the generic entries take no part (they test no kind), so a function allocated through one lands in the shared arenas: the space holds only functions, not every function. A program makes them among the short-lived objects that use them but touches them far less, so in a shared arena they spread the hot objects over more cache lines: pi's event fan-out allocates three 80-byte functions among six 80-byte promises per update, and with both in one size class its no-handler phase took 25–28 ms of CPU per 50k updates against 22–24 ms with the functions apart (drain 15–17 ms against 12–14 ms, at the same instruction count). Sweeping, the census and verification read the space from the arena, so nothing else distinguishes it.

  **Placement.** A sweep lists every arena it leaves with free slots by size class and occupancy band (quarters of its slots in use). An exhausted cursor takes further free slots of its own arena, then a listed arena under a quarter in use, then an empty chunk (cached, or newly committed), so objects allocated together fill long free runs next to each other. The holes of denser arenas scatter them between old objects: on pi's event fan-out (519k live objects in 54 MB, the hot promises and closures in the size class of the long-lived functions) filling them first cost about 3% of the cycles of the no-handler phase and 2–8% of the handler phase on a busy machine. They are passed over only while the free bytes of all listed dense arenas stay within one eighth of the committed arena bytes (pi's handler phase spent 3% fewer cycles than at a sixteenth for 1.6% more peak RSS; at a quarter deltablue's peak RSS grew 14%); past that a cursor fills the emptiest dense arena of its class before it takes an empty chunk. Unused holes therefore cost at most one eighth of the arena memory on top of the empty-chunk cache below (a cursor takes an empty chunk past the bound only when its own class has no listed dense arena).

  Up to one nursery's worth of empty chunks stay committed with their descriptors and side bitmaps unpublished until reuse or trimming. A same-class refill clears and reuses those bitmaps; another class gets fresh bitmaps, so neither can publish stale objects. Poisoning sweeps poison any cached chunk uniformly, including unused slots and padding, because another size class may take it. An explicit Python full collection or allocation-failure retry releases the cached chunks. See [ADR 0174](../adr/0174-arena-reuse-and-refill-runs.md).

  Large objects of at most 256 KiB of whole pages live in 2 MiB pool chunks (`large/pool.rs`), placed by a page bitmap at the first free run in address order, so a program replacing them (a list growing past the small classes, chunked reads, pickle loads) reuses resident pages without a mapping, an unmapping or a fresh-page fault per object. A buffer reserves the free pages after it up to its reservation (below) to grow into; other placements skip reserved pages while a chunk has other room and take them before a new chunk is mapped. Freed pages stay resident for the next placements, zeroed only for zeroed allocations. They share the 1 MiB budget below with the mapping cache: whenever that is trimmed, the highest chunks give their idle pages back first (`MADV_DONTNEED` on Linux, decommitted elsewhere) until it holds, and a chunk found empty is unmapped. Chunks never use transparent huge pages, which would make their untouched pages resident. `HeapStats::committed_bytes` counts idle pool pages with the caches.

  Bigger large objects' mappings freed by a sweep are kept for reuse (`large.rs`): a new one takes the smallest cached mapping that fits (one more than twice too big gives its tail back first) and zeroes only the pages its previous object touched. The cache holds up to 64 MiB of touched pages in mappings within that limit (the oldest go first), so a loop replacing multi-megabyte objects (`b * n`, `s * n`, a list's storage) reuses every mapping a sweep freed instead of faulting in fresh pages, plus the single biggest mapping past the limit; each sweep first trims it and the idle pool pages to 1 MiB (the most recently freed mappings first), and so does every fresh mapping or chunk and every `note_external_alloc`, and committing new arena pages trims the mappings likewise: beyond 1 MiB they hold only pages that were resident before the latest sweep, so the cache never raises the peak. `collect_with_native_floor` (`gc.collect()`) empties it and gives back every idle pool page.

  `collections` = minor + major. `pause_histogram` bins every pause: minor, slice, and remark-plus-sweep. The benchmark runner records `pause_histogram`, `peak_committed_bytes` and process `ru_maxrss` per benchmark. `x2 --gc-stats` prints these heap figures at exit as one `gc-stats …` stderr line (vm.md §2).

## Barrier elision across a minor

A minor normally promotes the objects the mutator can reach before finalizer discovery. If an eligible leaf stays young, the collector keeps enough whole owners and dirty cards for the next minor to find it again, including a reference that an elided store makes into a newly promoted owner. This preserves the `Heap::needs_barrier` contract: a store needs no barrier when its owner is young or already remembered, and that answer holds until the next allocation, collection step or safepoint. The elision sites:

- **Interpreter and runtime stores into fresh objects** (`vm` handlers building tuples, lists, dicts, functions, cells, frames and generators; `objects` constructors such as `tuple::from_slice`, `list`/`dict` growth and `string::accumulate::append`, which writes its buffer pointer into the new `Str` it just allocated): the owner was allocated by the same code, so it is young unless an allocation in between ran a collection step.
- **Cached and fused handlers** testing `needs_barrier` once per instruction (`vm::ops::items_cached`, `objects::list` `copy_needs_barrier`, `objects::dict`, `objects::instance`, `vm::generator`).
- **The JIT**: FOLD drops an `OBAR` on an object the trace allocated (`NEWTUPLE`, `NEWLIST`, `NEWOBJ`, `NEWITER`, `NEWCOMPACTDICT`) with no intervening collecting instruction or `LOOP` (`opt::fold::barrier_new`); CSE drops one when no store since the last collection point or the last `OBAR` on the object may write a reference into it (`opt::mem::barrier_needed`); sunk allocations are written by the unsink call into fresh objects, and the fast exit paths write delayed stores without a barrier into objects whose `WATCH` they check (`asm/x64.rs`, `asm/arm64.rs`, `exit.rs`).
- **The C API**: its own blocks have no write barrier (the final phase of every major re-traverses them, `capi::cycles`); its stores into x2 objects go through `objects` functions, so the rules above apply to them.

Each of these is sound as long as the owner was young at the store or remembered since its last minor, and code that held both owner and value across an allocation (its own, or a callee's) re-tests or calls the barrier. If code holds both owner and value across a minor, both are ordinary roots or reachable from them. They promote together unless the value is a leaf that stays young; in that case the replay covers the edge. Finalizer rescue only reaches objects the ordinary walk missed. Publishing a rescued object from a callback is a new store and obeys the usual barrier.

A broader exception failed on Nov 18. From 05:00 to 06:53 a minor kept young the large buffers and byte strings that only roots reached (capped at one nursery per minor, uncapped from 05:57). A string's append buffer, kept young as a root-only object while its owner `Str` was promoted, then lost its last recorded referrer and was freed by the next minor while the string was alive: json_encode under the JIT crashed layout-dependently on arm64 from x2-w35, and on Linux from w51. The rule was removed. `gc` tests `a_store_elided_across_a_minor_keeps_its_value_alive` (a store without a barrier into an owner allocated before a minor, of a large buffer only a root held across it) and `large_buffers_alive_at_a_minor_are_promoted` fail on that logic.

## Scratch memory for short-lived Rust allocations

`gc` declares the process's global allocator, `ScratchAlloc`: the system allocator, except inside `gc::scratch(|| work)`. There, the calling thread's allocations of at most 64 KiB (alignment at most 4 KiB) are bumped through 1 MiB chunks of one 64 MiB address range reserved by the first scope. Each chunk counts its live blocks; when the scope that filled it has moved on and its last block is freed, its pages are dropped (`MADV_DONTNEED`) and the chunk is free again. A block may outlive its scope (it keeps its chunk resident) and may be freed by any thread; `realloc` of a scratch block moves it to whatever allocator the current context picks. Outside a scope every call is forwarded unchanged; the cost is a thread-local depth test per allocation and an address-range test per free.

The first `Heap::new` of the process also fixes glibc's mmap threshold at its initial 128 KiB (`mallopt(M_MMAP_THRESHOLD)`, Linux glibc only). glibc otherwise raises it to each freed mapped block's size, up to 32 MiB, and the brk heap then keeps the pages of the multi-megabyte temporaries it serves after they are freed. IoPerf micro peaks (w54-linux, MB): serial 185 → 169, bytes_slice 146 → 112, textio 222 → 202, ints_struct 69 → 60; `import asyncio` 31.4 → 30.5 MiB. Instructions retired are unchanged.

Use it around work that allocates many small blocks that die soon while long-lived blocks are allocated around them: in the malloc heap those blocks leave holes that only later requests of fitting sizes reuse. The one user is the decoding of cached code units (`vm::source`): the decoded `CodeUnit` lives only until `vm::code::load` has copied it into the code objects' blocks.

## Public API

### `Heap`: one per interpreter, passed explicitly; there is no global heap. `!Send`, `!Sync`.

| Signature | Meaning |
|---|---|
| `fn new(config: HeapConfig) -> Result<Heap, HeapError>` | Creates an empty heap and reserves its arena address space below `2**47`. On Unix it maps only the first 1 GiB and claims the rest: the module's own later mappings avoid the claim, and the arenas map more of it in place as they need it, at least doubling the mapped part each time (macOS charges each reservation by its size, about 0.8 µs per GiB to map and again at exit). A foreign mapping inside the claim ends the reservation at the mapped part: past it, arenas report `ReservationFull`. Windows and Emscripten map the whole reservation at once. |
| `fn register_kind(&mut self, kind: ObjKind, ops: KindOps)` | Registers how objects of `kind` are traced, sized and released. Panics if `kind` is already registered. |
| `const unsafe fn set_root_source(&mut self, source: Option<NonNull<dyn RootSource>>)` | Installs (or removes, with `None`) the embedder's roots. Safety: while installed, `source` stays valid and nothing else touches it during `alloc`, `collect` and `verify`. |
| `fn alloc(&mut self, kind: ObjKind, ty: *mut OpaqueType, size: usize) -> Result<NonNull<GcHeader>, HeapError>` | `#[inline(always)]`. Allocates `size` bytes (header included), zeroed after the header. Header gets `ty`, `kind`, empty `GcFlags`, the size class as `layout` (`u16::MAX` for large objects), and `aux = 0`. Fast path: bump the next slot pointer in the class cursor, write the header, clear `size` rounded up to 16 bytes; the collection triggers are checked only when the cursor runs dry, which may collect first. |
| `unsafe fn alloc_uninit(&mut self, kind: ObjKind, ty: *mut OpaqueType, size: usize) -> Result<NonNull<GcHeader>, HeapError>` | `#[inline(always)]`. `alloc` without clearing the payload: the bytes after the header are whatever a dead object left. Safety: before the next call that can allocate on this heap (or collect or verify), the caller initialises every byte the kind's trace and size functions read, and until then the object is reachable from nothing another function could trace. For constructors that write every field anyway (tuples, strings, floats, bound methods). |
| `unsafe fn alloc_unreleased(&mut self, kind: ObjKind, ty: *mut OpaqueType, size: usize) -> Result<NonNull<GcHeader>, HeapError>` | `#[inline(always)]`. `alloc` that leaves a small object's release bit clear, so the sweep frees it without calling its kind's release function; with an allocation observer installed the bit is set as usual. Safety: until the object dies, nothing gives it memory the release function would have to free (an `int` with inline digits). |
| `fn alloc_buffer(&mut self, bytes: usize) -> Result<NonNull<u8>, HeapError>` | Allocates an uninitialised, 16-byte aligned buffer of `bytes` bytes for another object's out-of-line storage: a heap object of kind `ObjKind::Buffer` (registered by the heap itself), counted as heap allocation, freed when no traced object reports it. See [the buffer rule](#rules-callers-must-obey). |
| `unsafe fn resize_buffer(&mut self, buffer: NonNull<u8>, used: usize, new_bytes: usize) -> Result<NonNull<u8>, HeapError>` | A large buffer (above `MAX_SMALL_SIZE`) reserves twice its pages of address space (eight times when it is the replacement of a buffer that outgrew its slot or reservation: a buffer that keeps growing then stops moving): in its own mapping (just under 2 MiB while the buffer is under 1 MiB, so that no transparent huge page makes 2 MiB resident for it), or in a pool chunk the free pages after it up to that size (up to 256 KiB, while no other placement needs them); while `new_bytes` fits that reservation (in a pool chunk: the unused pages after it, up to 256 KiB) it grows in place and `buffer` itself comes back, contents untouched, the newly used pages counted as allocation (no copy, no dead buffer: a growing list leaves garbage only once per doubling, not at every 1.125x step). Otherwise allocates a buffer of `new_bytes` and copies the first `min(used, new_bytes)` bytes of `buffer` into it; the old buffer dies once nothing reports it; an old large buffer left behind is made young again so the next minor frees it (see *Moved buffers* under the rules). Safety: `buffer` came from `alloc_buffer`/`resize_buffer`, stays alive across the call (its owner is rooted, or a local holds it), and holds `used` bytes. The caller stores the result into the owner and runs `barrier(owner)`. A small buffer whose size-class slot already holds `new_bytes` is returned in place too. Freed large objects' pages stay in their pool chunk and bigger ones' mappings are kept for reuse (a reused one is zeroed only for zeroed allocations), as *Statistics* describes; every explicit full collection (`collect_with_native_floor`) gives them back. |
| `fn collect(&mut self)` | `gc.collect()`: runs a full, stop-the-world major collection now (explicit safepoint), finishing a major cycle in progress first. Panics if called from inside a collection, or if a reachable object's kind is unregistered. |
| `fn collect_with_native_floor(&mut self, floor: *const u8) -> usize` | `collect()` for an explicit `gc.collect()` from Python: the conservative native-stack scan covers only `[floor, stack base)` plus a fresh spill of the current callee-saved registers. Null, or any `floor` not on the current thread's stack above the collector's frame, means the full scan. Pass a `NativeFloor::address()`. See the soundness condition under [Rules](#rules-callers-must-obey). Returns the cyclic-garbage census (below, *Introspection*). |
| `unsafe fn collect_at_native_floor(&mut self, floor: *const u8)` | An ordinary full collection with the same current-thread stack restriction and safety rule, without the explicit cyclic-garbage census or large-cache release. `BytesIO.write` uses it only at a proven direct bytecode call before acquiring the source export. |
| `struct NativeFloor` (`#[repr(C)]`) | A snapshot of the callee-saved registers, kept as a local of a long-lived native frame. |
| `#[inline(never)] fn NativeFloor::capture() -> NativeFloor` | Captures the callee-saved registers as the caller holds them (ADR 0001's spill, both ISAs). |
| `const fn NativeFloor::address(&self) -> *const u8` | The snapshot's own address: the floor. Valid while the snapshot stays in the frame that captured it. |
| `fn set_stack_base(&mut self, base: usize)` | Records `base` as the calling thread's native stack base, so the collector's own native scan reaches up to it without asking the system: the embedder calls it when another OS thread takes over the interpreter (docs/design/threads.md §3.4). |
| `fn current_stack_base() -> usize` (free function) | The calling thread's native stack base, asked from the system; a thread records it once when it starts running Python. |
| `fn collect_young(&mut self)` | `gc.collect(0)`: runs a minor collection now, or finishes the major cycle in progress. Panics as `collect`. |
| `fn barrier(&self, owner: NonNull<GcHeader>)` | Write barrier (rule G3): call it just before or just after every store of a heap reference into a heap object, with no allocation in between. Inline `WATCH` test on the owner's header; the cold path remembers the owner. Debug builds assert `owner` is the start of a live heap object. See [(b)](#b-the-write-barrier-gcflagswatch). |
| `unsafe fn needs_barrier(owner: NonNull<GcHeader>) -> bool` | `#[inline(always)]`, associated (no `&self`): the barrier's own test, `WATCH` in `owner`'s `gc` byte. Safety: `owner` is the start of a live heap object. For leaf fast handlers that bail on it (see [(b)](#b-the-write-barrier-gcflagswatch), "Barrier tests in fast handlers"). |
| `fn object_containing(&self, addr: usize) -> Option<NonNull<GcHeader>>` | The allocated object whose slot contains `addr` (any interior byte), or `None` for free slots, arena tails and foreign memory. |
| `const fn note_external_alloc(&mut self, bytes: usize)` | Records memory a live object obtained outside the heap; it counts against the collection budget. |
| `const fn note_external_free(&mut self, bytes: usize)` | Records that a live object gave back memory it owned outside the heap. |
| `const fn collect_at_status(&self) -> Option<(NonZeroU64, bool)>` | The configured one-shot collection ordinal and whether it ran, or `None` outside that diagnostic mode. |
| `fn set_stress(&mut self, stress: Stress)` | Switches stress mode at run time. |
| `const fn set_major_growth_percent(&mut self, percent: u32)` | `gc.set_threshold`'s second value: how far the old generation may grow past its size after the last major before the next major cycle starts. Takes effect at the next minor. |
| `const fn major_growth_percent(&self) -> u32` | The current major growth policy. |
| `const fn set_verify(&mut self, enabled: bool)` | Switches verify mode (`--gc-verify`, Gate 7): `verify` runs before and after every minor, after every marking slice and around every major's final phase, and the first error panics. |
| `const fn stress(&self) -> Stress` | Whether stress mode is on. |
| `fn set_automatic_collection(&mut self, enabled: bool)` | `gc.enable()` / `gc.disable()`: turns normal automatic triggers (nursery, object threshold, stress mode, marking slices) on or off. See [Collection triggers](#collection-triggers). |
| `const fn automatic_collection(&self) -> bool` | `gc.isenabled()`. |
| `fn set_startup_nursery(&mut self, bytes: usize)` | Until the first collection, the nursery budget is at least `bytes`; afterwards the adaptive budget applies alone. No effect on a fixed nursery. See [Collection triggers](#collection-triggers). |
| `fn set_allocation_threshold(&mut self, threshold: usize)` | Run a minor collection at the first allocation after `threshold` heap objects were allocated since the last collection, in addition to the nursery. `0` turns off every automatic trigger except stress mode. Default `usize::MAX` (nursery only); see the Python threshold mapping under [Collection triggers](#collection-triggers). |
| `const fn allocation_threshold(&self) -> usize` | The current object threshold. |
| `fn allocations_since_collection(&self) -> usize` | `gc.get_count()`: objects allocated since the last collection finished. |
| `fn bytes_since_collection(&self) -> usize` | Heap bytes allocated since the last collection finished, counted like `bytes_allocated`. |
| `fn visit_objects(&self, visitor: impl FnMut(NonNull<GcHeader>))` | `gc.get_objects()`: calls `visitor` once with every allocated object, in unspecified order. See [Introspection](#introspection-for-the-python-gc-module). |
| `fn visit_referents(&self, object: NonNull<GcHeader>, visitor: impl FnMut(NonNull<GcHeader>))` | `gc.get_referents()`: calls `visitor` with every heap object `object` refers to, as its kind's trace function reports them (report order, repeats kept). The header's `ty` is not included. Panics if `object` is not the start of an allocated object, or if its kind is unregistered. |
| `fn freeze(&mut self)` | `gc.freeze()`: every allocated object becomes a permanent root until `unfreeze`. |
| `fn unfreeze(&mut self)` | `gc.unfreeze()`: frozen objects become collectable again. |
| `const fn frozen_objects(&self) -> usize` | `gc.get_freeze_count()`: objects frozen by the last `freeze`; exact, because frozen objects are never freed. |
| `fn is_frozen(&self, object: NonNull<GcHeader>) -> bool` | Whether `object` was covered by the last `freeze` (and not since unfrozen), so `gc.get_objects()` can leave frozen objects out as CPython does. Panics if `object` is not the start of an allocated object. |
| `fn register_finalizer(&mut self, object: NonNull<GcHeader>)` | Asks for `object` to be queued for finalization when a collection finds it dead. Idempotent: a second registration, or one for an object already `FINALIZED`, does nothing. Panics if `object` is not the start of an allocated object. See [(d)](#d-finalizer-and-weak-reference-queues). |
| `fn pop_finalizer(&mut self) -> Option<NonNull<GcHeader>>` | Takes the oldest queued object. It stays allocated while the caller holds it. |
| `fn finalizers_pending(&self) -> usize` | Objects queued and not popped yet. |
| `fn queue_all_finalizers(&mut self)` | Shutdown: queues every registered, not yet finalized, not withdrawn object, alive or not, referrers first (see (d) "At exit"). |
| `fn queue_exit_finalizers(&mut self, first: &[NonNull<GcHeader>], roots: &[NonNull<GcHeader>], fence: &[NonNull<GcHeader>])` | Shutdown's first stage: as `queue_all_finalizers`, with `first` ahead of the other unrelated objects and the registered objects `roots` reach (not entering `fence`) left registered (see (d) "At exit"). |
| `fn unregister_finalizer(&mut self, object: NonNull<GcHeader>)` | Withdraws `object` from finalization (see (d) "Withdrawal"); it may be registered again. Panics if `object` is not the start of an allocated object. |
| `fn verify(&self) -> Result<(), VerifyError>` | Walks the whole heap and returns the first broken invariant, generational and incremental invariants included. Never allocates or collects. |
| `fn stats(&self) -> HeapStats` | An exact snapshot of allocation and collection counters (unused grants do not count). |
| `fn usage(&self) -> HeapUsage` | Where the heap's memory lies now: per size class the arenas open and the bytes of their allocated slots, the large objects and their mappings, the large-mapping cache, and the Rust-heap bytes of the arena bookkeeping and of the mark stack and remembered set (`_x2.heap_census()`). |
| `fn allocated_size(&self, object) -> Option<usize>` | The bytes `object`'s slot occupies (its size class, or a large object's pages); `None` if it is not an allocated object. |

Dropping a `Heap` runs the release function of every object still allocated, exactly once, then unmaps everything. Remove the root source before freeing it.

### Configuration and statistics

| Item | Meaning |
|---|---|
| `struct HeapConfig { reserve_bytes: usize, budget_bytes: usize, max_budget_bytes: usize, major_growth_percent: u32, stress: bool, collect_at: Option<NonZeroU64>, verify: bool }` | `reserve_bytes`: address space for small-object arenas, which costs nothing until used (the small-object heap cannot outgrow it). `budget_bytes`: starting and minimum nursery size. `max_budget_bytes`: maximum nursery size; no greater than `budget_bytes` makes it fixed. `major_growth_percent`: how far the old generation may grow past its size after the last major before the next major cycle starts. `stress`: start in stress mode. `collect_at`: replace automatic pacing with one collection at an absolute allocation ordinal (see [Collection triggers](#collection-triggers)). `verify`: start in verify mode. |
| `impl Default for HeapConfig` | `reserve_bytes` = 64 GiB, `budget_bytes` = 2 MiB, `max_budget_bytes` = 64 MiB. A positive `X2_NURSERY_KB` sets both budgets to that size in KiB. `major_growth_percent` = 50, `stress` = false, `collect_at` = `None`, `verify` = false. |
| `enum Stress { Off, On }` | Argument of `set_stress`. `On` runs a collection step at every allocation: a minor, or a 16-object marking slice during a major cycle; every eighth minor starts a major cycle. |
| `struct HeapStats` | Counters; all fields are `pub` and the struct is `Copy`. |
| `HeapStats::bytes_allocated: u64` | Bytes handed out since creation: slot sizes for small objects, whole pages for large ones. |
| `HeapStats::objects_allocated: u64` | Objects allocated since creation. |
| `HeapStats::external_bytes: usize` | Bytes live objects own outside the heap: `note_external_alloc` minus `note_external_free` minus what release functions returned. |
| `HeapStats::collections: u64` | Collections completed: minor plus major. |
| `HeapStats::minor_collections`, `major_collections`, `mark_slices: u64` | Minor collections, major collections completed (incremental or not), and marking slices run. |
| `HeapStats::minor_collections_since_major: u64` | Minor collections since the last major collection finished. |
| `HeapStats::minor_objects_collected`, `major_objects_collected: u64` | Objects freed by minor and by major collections so far, excluding immediate retirement. |
| `HeapStats::promoted_objects: u64` | Young objects that survived a collection and became old, so far. |
| `HeapStats::finalizers_queued: u64`, `finalizers_pending: usize` | Objects queued for finalization so far, and those not popped yet. |
| `HeapStats::committed_bytes`, `peak_committed_bytes: usize` | Memory committed (arena chunks plus large mappings) now, and its peak: the heap's share of RSS. |
| `HeapStats::objects_collected: u64` | Objects freed by collections or immediate retirement. |
| `HeapStats::bytes_collected: u64` | Bytes those objects occupied, counted like `bytes_allocated`. |
| `HeapStats::live_objects: usize`, `live_bytes: usize` | Objects left after the last collection and their heap bytes, including young finalizer survivors. Only the old portion counts towards the major trigger. |
| `HeapStats::last_pause`, `max_pause`, `total_pause: Duration` | The last pause (minor, slice, or major final phase), the longest pause, and the sum of all pauses. |
| `HeapStats::pause_histogram: [u64; PAUSE_BUCKETS]` | Every pause, binned. Bucket `i` counts pauses of `2**i` to `2**(i+1)` µs. Bucket 0 also counts shorter pauses; the last bucket also counts longer ones. |
| `const PAUSE_BUCKETS: usize = 32` | Histogram length. |
| `struct HeapUsage { class_arenas, class_used_bytes: [usize; 36], large_objects, large_bytes, large_cached_bytes, side_bytes, collector_bytes }` | [`Heap::usage`]'s figures. A major collection ends by giving back mark-stack capacity above 1,024 references (8 KiB), so its deepest marking does not stay resident. |

### Kinds

| Item | Meaning |
|---|---|
| `struct KindOps { trace: Option<TraceFn>, size: SizeFn, release: Option<ReleaseFn> }` | Per-kind behaviour (`Clone + Copy`). `trace: None` means the type pointer is the only reference. `release: None` means the kind owns no outside memory. |
| `type TraceFn = unsafe fn(NonNull<GcHeader>, &mut Tracer)` | Reports every outgoing reference of a live object except `header.ty`, which the collector traces itself. Must not allocate, run Python code or write to the heap. |
| `type SizeFn = unsafe fn(NonNull<GcHeader>) -> usize` | The object's byte size, header included, never more than it was allocated with. Used by the verifier. |
| `type ReleaseFn = unsafe fn(NonNull<GcHeader>) -> usize` | Frees the dying object's memory outside the heap and returns how many bytes that was. Called exactly once per object, when it is swept or the heap is dropped. Other heap objects may already be gone: read only the dying object and its own buffers. Must not allocate on the heap or run Python code. |
| `struct Tracer` (`Default`) | Sink for references. |
| `const fn Tracer::new() -> Tracer` | An empty tracer. |
| `Tracer::value(&mut self, value: Value)` | Reports `value` if it is a heap value; immediates are ignored. |
| `Tracer::shared_owner(&mut self, value: Value)` | Reports an immutable shared owner, such as a compact dict's key template. Repeated reports of the same owner can share one work item within a mark walk; other walks see every edge. |
| `Tracer::values(&mut self, values: &[Value])` | Reports every heap value in the slice: the plain loop, one test per value. |
| `Tracer::items(&mut self, values: &[Value])` | `values` for a container's items (a list's). A run of at least 32 that starts with an immediate is scanned with skips: at an immediate followed by at least `SKIP_BLOCK` (16) values, the whole blocks after it that hold no heap value (each tested branch-free, out of line) are skipped, so a list of ints, floats or `None` costs a vectorized scan; when the next block mixes both kinds, its values take the plain loop before another test. Anything else takes `values` after one length test per call. |
| `fn any_heap(values: &[Value]) -> bool`, `fn any_heap_in::<WORDS, FROM>(entries: &[[Value; WORDS]]) -> bool` | That block test, for trace functions of tables: words `FROM..` of each entry (a dict's key and value after its hash word, a set's key). The dict and set trace functions, for tables of at least 32 entries, skip a block of entries holding only immediates (an int-keyed table of numbers, empty and deleted buckets) and take their exact per-entry path otherwise, at once for a block whose first entry holds a heap key or value. |
| `Tracer::object<T>(&mut self, object: *mut T)` | Reports an object pointer; null is ignored. |
| `Tracer::buffer<T>(&mut self, buffer: *const T)` | Reports a heap buffer by the pointer `alloc_buffer`/`resize_buffer` returned, keeping it alive; null is ignored. The values kept in it are reported separately (`values`). |
| `Tracer::pop(&mut self) -> Option<NonNull<GcHeader>>` | Takes the most recently reported reference. The collector uses it; kind unit tests use it to inspect what a trace function reports. |

Every reported reference must be the start of a heap object. The collector silently ignores pointers outside the heap; `verify` reports them as `BadReference`.

### Roots

| Item | Meaning |
|---|---|
| `trait RootSource { fn report(&mut self, roots: &mut Roots<'_>); fn sweep_weak(&mut self, liveness: &Liveness<'_>); fn collection_finished(&mut self, _stats: &HeapStats) {} }` | Implemented by the interpreter's shared root source, which reports all stable thread blocks. A minor calls `report` at its start; a major cycle calls it at its start and again in its final phase (`verify` calls it too). Every minor and major then calls `sweep_weak` once marking is complete and before anything is freed, and `collection_finished` after the sweep with the updated counters (default: does nothing). None of them may allocate, collect or run Python code. See [Weak tables](#weak-tables-ordering-guarantees) and [Introspection](#introspection-for-the-python-gc-module). |
| `struct ValueStack { start: *mut Value, top: *mut Value, high_water: *mut Value }` | A value stack as rule F1 describes it (`Clone + Copy`). |
| `unsafe fn Roots::value_stack(&mut self, stack: ValueStack)` | Marks the heap values in `[start, top)`, then writes `Value::NONE` into `[top, high_water)`. Safety: `start <= top <= high_water` lie in one live, aligned, writable `Value` array that is not otherwise borrowed, and `[start, top)` holds valid values. |
| `fn Roots::stable_values(&mut self, values: &[Value])` | Reports roots the source reports again at every collection while it holds them (`value_stack` reports through it). Unlike other precise roots, they do not force eligible leaves to promote on their first minor survival. |
| `fn Liveness::is_object_young(&self, object: NonNull<GcHeader>) -> bool` | `is_young` for an object pointer: whether a live object still belongs to the young generation, including leaves kept young by aging and objects kept young by finalizer rescue. |
| `fn Roots::value(&mut self, value: Value)` | Reports one root value. |
| `unsafe fn Roots::conservative(&mut self, range: Range<usize>)` | Reports every object an aligned word of `range` points into, as a raw address (interior pointers included) or a NaN-boxed value, skipping words inside the `Heap`: the native stack of a thread parked away from the interpreter, from the floor it published to its stack base (docs/design/threads.md §6). Safety: the range is mapped, readable and written by nobody during the collection. |
| `const fn Roots::kind(&self) -> CollectionKind` | Whether a minor or a major collection asks for roots (the verifier asks as a major). A source may skip roots that can only keep old objects alive when the kind is `Minor`; the C API uses it to scan new bindings and those retained young for finalization. |
| `fn Roots::values(&mut self, values: &[Value])` | Reports root values held outside the value stack (globals, extra roots, scratch windows). |
| `fn Roots::object<T>(&mut self, object: *mut T)` | Reports a root object pointer; null is ignored. |
| `enum CollectionKind { Minor, Major }`, `const fn Liveness::kind(&self) -> CollectionKind` | Whether the collection whose weak sweep is running is minor or major. In a `Minor`, old objects are live. Pre-finalizer weak tables forget young entries after checking them (dead entries are removed before rescue); post-finalizer tables must recheck entries whose surviving objects stayed young. A `Major` must visit every entry. No minor runs during an incremental major cycle, whose sweep (also when finished by `collect_young`) is `Major`. |
| `fn Liveness::is_live(&self, value: Value) -> bool` | Whether `value` survives this collection: marked, or old in a minor. Immediates always do. |
| `fn Liveness::is_object_live(&self, object: NonNull<GcHeader>) -> bool` | The same for an object pointer. Pointers outside the heap count as live. |

### Errors

| Item | Meaning |
|---|---|
| `enum HeapError { Os { bytes, errno }, AddressSpace { bytes }, ReservationFull { reserved }, TooLarge { bytes } }` | Why memory could not be obtained: the OS refused; no mapping fit below `2**47`; the arena reservation is full; or the size overflows page rounding. `Display + Error`. `alloc` collects once before returning any of them except `TooLarge` (returned at once). Treat every variant as `MemoryError`. |
| `enum VerifyError { InvalidKind { object, byte }, UnregisteredKind { object, kind }, Oversized { object, size, capacity }, BadReference { object, target }, BadRoot { target }, BadFlags { object, flags }, UnrecordedEdge { object, target }, LostEdge { object, target } }` | The first broken invariant `verify` found (addresses as `usize`). `BadFlags`: `OLD`/`WATCH`/`REMEMBERED` disagree with the object's age or the remembered set. `UnrecordedEdge`: an old, unremembered object refers to a young one (a store skipped the barrier). `LostEdge`: during a major cycle, a marked, unremembered object refers to one neither marked nor on the mark stack. `Display + Error`. |

## Collection triggers

An automatic collection step runs on the allocation slow path when a trigger is due:

- **Nursery:** the allocation would take the heap bytes allocated, plus the external bytes noted, since the last collection past the active nursery budget. Due: a minor collection. Before the first collection the budget is at least the start-up nursery `set_startup_nursery(bytes)` grants (8 MiB once the JS runtime installs, so a small JS program's start, about 3 MiB of permanent types, prototypes and library modules, runs without a collection; ADR 0215); a fixed nursery (`X2_NURSERY_KB`) ignores it.
- **Object threshold:** `allocation_threshold()` objects have already been allocated since the last collection. Due: a minor collection.
- **During a major cycle:** when the next marking slice's byte or object allowance runs out (see [Incremental major marking](#c-incremental-major-marking)). Emptying the mark stack initiates remark (which may defer once).
- **Major cycle start:** after a minor, when old bytes plus external bytes exceed `max(major_floor, starting nursery, size after the last major × (100 + major_growth_percent) / 100)`. The general floor is 16 MiB (128 MiB during high-survival JS/TS startup, with the growth doubled while it holds; see above). `set_major_growth_percent` sets the growth factor and restores the ordinary floor. From the second in a row, automatic majors that free under an eighth of the old managed bytes double the growth for the next cycle, at most twice, while minors keep at least half of the young bytes they examine and until a major frees an eighth (see above). A/B on omp's launch proxies (Nov 25, against main d7f1f14d, medians of three alternating runs, together with the leaf-trigger and nursery-sampling rules below): `omp models find flash` 2 majors → 0 and 116 → 34 minors, instructions −4.1%, peak RSS +3.3%; `omp --mode rpc` reading an empty stdin 2 → 0 majors and 129 → 25 minors, instructions −6.7%, peak +2.7%; the TUI launched under a pty and exited after 6 s, 3 → 2 majors and 89 → 38 minors, instructions −1.1%, peak +2.1%; total GC pause −47..−53% on the two non-interactive proxies and −7% on the TUI (the larger nursery and the garbage the deferred majors keep cost the peak). An earlier measurement on 7ad64cc7 showed that without the nursery-sampling rule both peaks stay at main's and the launch proxy saves only 22% of its GC samples. deltablue, richards, binary_trees, json_encode, dict_churn, a steady-state loop over 100 MB of live data, a growing live heap of 1.2 M objects and two loops replacing a 16 MiB buffer 150 times: instructions and peak within ±0.3%, collection counts identical.
- **Major cycle start, leaf memory:** after a minor, when the old large objects of kinds `Str`, `Bytes` and `BigInt` (no references in their content: *leaf* objects) plus external bytes exceed what the last major left of them plus `max(4 × starting nursery, the old bytes besides them that a major would mark now, (major_growth_percent / 2)% of them)`. This independent trigger can start a major below the general floor and does not move with nursery adaptation. Leaf memory costs a major no marking, so a major is due once it can free at least as many leaf bytes as it marks; growing live leaf or external memory still gets majors 1.25× apart. A minor that starts a major before an allocation of the active nursery budget or more finishes the cycle at once (that allocation's slice would finish it anyway), so the garbage it finds is freed before the allocation adds to the peak. A/B on one tree (Nov 18, `--jit=off --baseline=off`): the 20 kernels' instructions within ±0.1% (interpreter and JIT) and their collection counts identical; IoPerf's pickle loop 182 → 114 MB peak (CPython 78), micro peaks serial 216 → 168, fileio 100 → 55, bytes_slice 143 → 83, textio 202 → 182, zipf 104 → 74, mmapf 65 → 41, compress 83 → 65 MB; micro instructions +0.7–7.3% where the extra majors run (bytes_build +7.3%, zipf +6.8%, serial +5.5%, bytes_slice +2.2%, fileio +2.2%, textio +1.8%), −0.9..−1.8% on bytes_search and bytesio.

**Adaptive nursery.** Only an automatic minor whose pending allocation would exceed the
budget (heap plus external bytes, as the nursery trigger counts them) contributes a sample,
and only if heap allocations already filled at least half the budget and the pending
allocation is smaller than the budget.
The budget doubles after two consecutive samples that freed at least half of the young bytes
they examined: every minor pays its root scan and sweep even when most objects die young.
A sample that kept more than half doubles it at once, and while such samples last the
budget may pass the ceiling, up to the live bytes the last automatic major left (never
past four times `max_budget_bytes`): the survivors are marked once whatever the budget, the ones that die
before a later minor are then never marked, and a nursery that mostly survives adds little
garbage to the peak. The first sample that frees half returns the budget to the ceiling.
Every major, automatic or explicit, measures premature promotion: when at least half of the
bytes the minors promoted since the previous major are dead already (at least 4 MiB
promoted), the largest such amount is remembered, and a major that finds most of them live
halves it. While a measure stands, a sample that keeps more than half takes the budget at
once to the live bytes plus the measure, less what the minors promoted since the last major
(old and young bytes together stay within twice the live size plus the measure), and an
explicit major refreshes the live size. pi's fan-out with a handler holds 57 MiB of pending
updates on a 51 MiB heap and collects explicitly between batches: with doubling alone a
batch that started at a 26 MiB budget promoted the burst in two minors (49 MiB) and one at
54 MiB in one (38 MiB), both past the major limit, so a major started inside the burst
(100 MiB marked, 0.1 MiB freed) and reset the ceiling for the next batch, and runs either
stayed in that cycle or never entered it. With the measure the second minor falls after the
burst: every run settles within three batches on one burst minor (16 or 26 MiB promoted)
and no major.
On pi's event fan-out (50k pending async calls that settle after the burst) four minors
promoting 585k objects became one promoting about 358k with the budget held to
`max_budget_bytes` and none past it (JSC collects nothing in that burst either: 72 MiB over
a 48 MiB heap). Growth reads byte counts only, so
identical runs grow the nursery at the same collections. Until Dec 3 a sample that promoted
less than an eighth counted only when the minor took at least one sixteenth of the time
since the preceding collection. Allocation-heavy programs sat on that threshold (deltablue:
70 of 85 minors within 0.7–1.4× of it), so identical runs collected on different schedules:
`bench/binary_trees.py` took three schedules and 7.1% of instruction spread over seven
launches, one collection schedule and 0.1% since. A/B on Dec 3 (against main 5e4868d9, medians of
seven alternating launches, the 20 kernels and 10 allocation-heavy micro programs):
instructions −0.2% geomean and none above +0.3%, list_comprehension −3.9%, dict_churn −2.6%,
json_encode −2.1% with about a third of the minors (550 → 185); peak footprint +2 to +4 MiB
on twelve programs whose budget now reaches the ceiling; five runs of binary_trees in one
process +5.0% (3667 → 3850 M instructions). A sampled pause longer than 12 ms instead halves the
budget (never below its minimum); a sample over 6 ms
disallows growth, even on old deaths at the next major, until a shorter sample. A sample
that kept more than half of its young bytes is exempt from both: half the budget would
repeat the same marking sooner, not shorten it, so only a pause over 24 ms stops its growth.
Low survival does not shrink a budget at or under the ceiling: only a long pause, a lower
ceiling after a major, or the end of mostly surviving samples takes budget away. An automatic
major also doubles the budget when automatic minors promoted at least one current nursery
since the last major and the sweep frees at least half that many bytes of old objects.
This promotion counter includes intervals triggered partly by external allocations:
the promoted objects and their eventual old deaths are measured heap bytes regardless.
Old deaths are a proxy for premature promotion, not a per-object record of when they were
promoted. Forced majors discard the accumulated promotion sample without resizing.
The default starting budget is 2 MiB and its initial ceiling is 6 MiB. The nursery's
unswept garbage counts toward `process.memoryUsage().heapUsed`, so the ceiling keeps
small heaps small without cutting into an interactive frame's lifetime: at 4 MiB a
streaming TUI promoted about 17% of its allocation and ran majors in its short render
windows. At 6 MiB most objects died young, without raising average `heapUsed`.
After an automatic major the ceiling is the larger of one quarter of the surviving
managed heap and 6 MiB plus a churn allowance, clamped to the configured minimum and
maximum (2 and 64 MiB by default). The allowance is zero unless the nursery has already
reached 6 MiB and both the bytes promoted since the last major and the old bytes freed
by this major are at least 6 MiB. It is then the smaller of those counts: neither rapid
promotion of a live graph nor dropping a long-lived graph by itself earns a larger
nursery. This lets a large array repeatedly overwritten with newly concatenated strings
keep more replacements young until they die. The allowance is recomputed at every
automatic major, and pause limits still constrain growth. This policy was measured on
retained concatenation into 1,024- and 262,144-entry arrays, a streaming loop replacing
short-lived rendered rows, and the Python `binary_trees`, `dict_churn`,
`list_comprehension`, `deltablue` and `raytrace` kernels.
`X2_NURSERY_KB` fixes the budget and disables adaptation.
`--gc-stress`, `--gc-at`, explicit collections, and the object cap keep their own triggers.

`import gc` reports CPython's default thresholds `(2000, 10, 10)` without changing heap
pacing. `gc.set_threshold(n, …)` stores the supplied signed C integers, leaving omitted
thresholds alone. Its first argument maps to heap pacing as follows:

| `n` | Normal automatic collection |
|---|---|
| `n >= 2000` | Byte nursery only. Restoring the defaults removes any explicit object cap. |
| `0 < n < 2000` | Byte nursery plus a cap of `n` heap allocations since the last collection. The cap counts all heap allocations, not CPython's tracked allocations minus deallocations. |
| `n == 0` | Off, without changing `gc.isenabled()`. Explicit and out-of-memory collections still work. |
| `n < 0` | Byte nursery plus a one-allocation cap. |

The second threshold sets old-space growth (five percentage points per unit, clamped
at zero for a negative argument); the third is stored but does not affect the tracing heap.

How the settings combine:

| State | Automatic collection steps |
|---|---|
| `automatic_collection() == false` | None, slices included. Allocation is counted as usual. |
| enabled, `stress() == Stress::On` | At every allocation. |
| enabled, `allocation_threshold() == 0` | None (stress mode still collects). |
| enabled otherwise | As listed above. |

- **One-shot diagnostic (`HeapConfig.collect_at`, CLI `--gc-at=N`):** replace normal pacing
  with a full collection immediately before the Nth heap allocation. The absolute ordinal
  starts at 1 at heap creation, including interpreter bootstrap, small and large objects,
  GC-managed buffers and JIT-inline allocations. In-place buffer growth and off-heap
  allocations do not advance it. Explicit collections do not reset it. The collection
  takes the ordinary allocator's slow path with its full root set, and remains armed
  regardless of `gc.disable()` or `gc.set_threshold()`. Normal pacing stays off before and
  after it (including if N is never reached). The CLI rejects combining it with `--gc-stress`.
- **Explicit collections:** `collect()` and `collect_young()` always run, whatever the settings.
- **Out-of-memory collection:** an allocation that cannot get memory runs `collect()` once and retries before returning `HeapError`, also while automatic collection is disabled.
- **Re-enabling normal pacing:** turning collection back on, or raising the threshold, measures again from the last collection. If a normal trigger was passed in the meantime, the next allocation collects.
- **Fast path cost:** the settings only move two limits on counters the allocator already keeps (`bytes_allocated`, `objects_allocated`). The fast path stays two increments and two compares whatever is configured.

## Weak tables: ordering guarantees

Weak tables (the interned strings, weak references) are swept by `RootSource::sweep_weak`. Within one collection:

1. **Marking is complete before the hook.** An object is live if it is reachable from the precise roots (`report`), from a frozen object, or from a conservative native-stack or register word. Weak-table entries are never roots, so an object reachable only through weak tables is dead.
2. **The hook runs exactly once per collection, minor or major,** after marking and before any object is freed or any release function runs. Nothing is allocated, and no Python code runs, between the hook and the sweep. In a minor, old objects count as live.
3. **`Liveness` answers are final.** `is_live` / `is_object_live` give the same answer for the whole call. A live object survives this collection. A dead object is freed in this collection unless a registered finalizer object reaches it ([(d)](#d-finalizer-and-weak-reference-queues)); either way no weak table may keep a pointer to it, including the target word of a dropped weakref object.
4. **Dead objects are intact during the hook.** Their headers and fields can be read, and so can the objects they refer to, even if those are dead too.
5. **No resurrection.** The hook must drop every reference it holds to a dead object, and must not store one anywhere: nothing can mark it any more, so a kept pointer dangles. Weak-reference callbacks therefore cannot receive the dead referent. They receive the (live) weak-reference object, as in CPython.
6. **Clearing is barrier-free.** The hook may write immediates (`None`, a cleared flag) into live objects, such as a weakref's referent field. These stores need no `barrier` call: they remove an edge. The hook must not store heap references.
7. **Queued callbacks need rooting.** A weakref whose referent died, and which is itself live and has a callback, is queued by the hook, for example in a Rust `Vec`. From then on the queue is ordinary Rust memory (rule G1): `report` must report every queued weakref until its callback has run. The queue is served at the next safe point, not inside the collection; `collection_finished` is where to set the poll flag. A weakref that is itself dead gets no callback, as in CPython. Finalizers share the service: the `POLL_WEAKREF` poll runs the collector queues, weak callbacks first, then `pop_finalizer` until empty.
8. **Release functions run after the hook,** in unspecified order, while other dead objects may already be gone.
9. **Death is not prompt.** A stale native-stack word can keep any object alive for another collection. Weak references die at some collection after the referent became unreachable, not necessarily the next one, so code that needs a referent to die should call `gc.collect()` from a shallow frame.

## Introspection for the Python `gc` module

- **`visit_objects` (`gc.get_objects`):** visits every allocated object. That means every survivor of the last collection (frozen ones included) and everything allocated since.
  - It includes objects that became unreachable but have not been collected yet. Handing these out is safe: everything an allocated object refers to is itself allocated, so reviving one never exposes freed memory.
  - It includes objects whose constructor has not finished. Their fields are zero or complete, as the allocation rules require.
  - It includes internal objects (code, cells, iterators, types). The client filters by kind or type what it exposes to Python.
- **Visitor rules:**
  - Both visitors borrow the heap, so the visitor cannot allocate or collect.
  - The pointers stay valid only while that borrow lasts. To use them after the next allocation, the client must root them. Either register them as extra roots before allocating the result list, or count first, allocate a list of that capacity, and fill it in a second pass. The second pass sees only objects that still exist.
- **`visit_referents` (`gc.get_referents`):**
  - Applies the object's registered trace function, so it sees exactly the edges the collector follows, inline trailing items included.
  - Pointers that are not the start of an allocated object are skipped.
  - The header's `ty` is not reported: the collector traces it separately, and CPython's `get_referents` includes the type only for instances of heap types. The client adds `ty` where CPython would.
  - To turn a header into a `Value`, use the objects crate: only it knows which exact-kind tag the object takes.
- **Referrers (`gc.get_referrers`):** `visit_objects` and, for each object, `visit_referents` comparing against the targets. This is one full-heap pass that allocates nothing on the heap.
- **Counts:**
  - `gc.get_count()` = `allocations_since_collection()`.
  - `gc.get_stats()` reports collections and objects freed by each generation's collector; immediate retirement is not a collection.
  - `gc.collect()`'s return value is CPython's count, not the objects freed: the dead objects that lie on a reference cycle among the dead objects or are reachable from one, counting only Python objects that refer to something (CPython frees acyclic garbage by reference counting, and its cycle collector tracks containers only). `collect_with_native_floor` takes this census (`heap/cycles.rs`) between the final marking and the sweep of each major collection it runs, before the dead registered objects are kept for finalization (CPython counts the garbage it finalizes and frees in one collection; an object counted that way and kept for a cycle is not counted again, `census_counted`): the strongly connected components of the dead objects' reference graph (type pointers included) by an iterative Tarjan, then a walk from the cyclic ones. It walks the heap like the sweep and the dead objects' edges; automatic collections never take it. A program without reference cycles gets 0 (numpy's `assert_no_gc_cycles`). The `"stop"` callback's `collected` is the same number; `gc.get_stats()` keeps counting freed objects.
  - **Borrowed references** (`Tracer::borrowed`): reported like `Tracer::value` for marking, ignored by the census. Generators, coroutines and async generators report their frame object and frame slots this way (a never-started coroutine's slots stay strong), so an abandoned generator is not cyclic garbage (ADR 0074). A type may report its trailing fields to the census differently from marking (`Type::census_fields`): a generator's frame object reports the generator's locals in place of the generator, as CPython's frame object does not own its generator and takes over its locals when the generator is freed, so a generator suspended inside `except` whose locals keep the exception counts the exception, its traceback and the frame (3, as CPython), not the generator.
  - **`DEBUG_SAVEALL`** (`Heap::set_save_cyclic_garbage`, `Heap::take_saved_garbage`): an explicit collection takes the census right after the final marking instead, marks what it counts (and what that refers to) live and roots it in the heap until the embedder takes it for `gc.garbage`; weak references to it are not cleared and its finalizers do not run (ADR 0074). Automatic collections ignore the setting.
  - **Fixpoint.** A full `gc.collect()` (generation 1 or 2) repeats collect + `service_collector_queues` (weak callbacks, finalizers, `Rt::service_capi`) while a pass queued finalizers (`HeapStats::finalizers_queued` grew: resurrected objects, among them C API companions whose `tp_dealloc` runs in their finalizer) or the C API's service released C objects (`Rt::capi_releases()` grew; `CapiHooks::service` returns whether it did), at most 16 passes. A C object that held the last reference to an x2 object releases it only when deallocated after a pass, so each level of such a chain needs one more pass; after one `gc.collect()` everything is gone that CPython's reference counting plus one cycle collection would have freed. The return value sums the passes' censuses.
- **`gc.callbacks`:** the collector never runs Python code. For an explicit `gc.collect()`, the module calls the `"start"` callbacks before `collect()` and the `"stop"` callbacks after it. For automatic collections, `RootSource::collection_finished` records the counters and sets the poll flag, and the next safe point runs `"start"` then `"stop"` with that collection's figures. If several automatic collections ran before the safe point, the client reports one pair per collection or one combined pair, using the cumulative counters.
- **Freezing (`gc.freeze` / `gc.unfreeze` / `gc.get_freeze_count`):**
  - `freeze()` marks every currently allocated object as frozen (one bit per slot in the arena's side bitmaps; a flag for large objects).
  - Frozen objects are pushed as roots at the start of every collection. They, and everything reachable from them, survive until `unfreeze()`.
  - They are still traced each collection, which is what keeps them sound with today's no-op barrier: a frozen object may later be made to point at a new object.
  - Objects allocated after `freeze()` are not frozen; calling `freeze()` again adds them. Call `collect()` first, as CPython's documentation advises, so garbage is not frozen.
  - `visit_objects` includes frozen objects. `gc.get_objects()` skips those for which `is_frozen` is true, matching CPython's permanent generation.

## Registering a kind

```rust
use core::ptr::NonNull;
use abi::{GcHeader, ObjKind, Value};
use gc::{Heap, KindOps, Tracer};

#[repr(C)]
struct List {
    header: GcHeader,
    len: usize,
    cap: usize,
    items: *mut Value, // from `Heap::alloc_buffer`: room for `cap` values, or null
}

unsafe fn trace_list(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    // SAFETY: registered for lists only; `items` holds `len` initialised values.
    let list = unsafe { object.cast::<List>().as_ref() };
    tracer.buffer(list.items); // keeps the buffer alive; null is ignored
    if !list.items.is_null() {
        tracer.values(unsafe { core::slice::from_raw_parts(list.items, list.len) });
    }
}

unsafe fn size_list(_: NonNull<GcHeader>) -> usize {
    size_of::<List>()
}

fn register(heap: &mut Heap) {
    // A heap buffer needs no release function: it dies with the list.
    heap.register_kind(
        ObjKind::List,
        KindOps { trace: Some(trace_list), size: size_list, release: None },
    );
}
```

Register every kind before the first allocation of that kind. An object of an unregistered kind that is reachable at collection time makes `collect` panic. Kinds with a release function cost a little more per allocation and per death: only their objects are visited by the sweep.

## Allocating and initialising an object

```rust
let obj = heap.alloc(ObjKind::List, list_type, size_of::<List>())?; // may collect; zeroed
let items = heap.alloc_buffer(cap * size_of::<Value>())?;          // may collect; `obj` is rooted by the local
let list = obj.cast::<List>();
unsafe {
    items.cast::<Value>().as_ptr().copy_from_nonoverlapping(source, len); // fill before publishing
    (*list.as_ptr()).items = items.cast().as_ptr();
    (*list.as_ptr()).len = len;
    (*list.as_ptr()).cap = cap;
}
heap.barrier(obj); // an allocation ran since `alloc`, so `obj` may be old already
```

- With `alloc`, the memory after the header is zero. A zero `Value` is the float `0.0`, so a fresh object is already safe to trace. Null pointers, zero lengths and `0.0` fields are all valid for a trace function.
- With `alloc_uninit`, nothing is cleared: write every field the trace and size functions read before anything can allocate, collect or verify. Use it where the constructor writes all fields immediately; never hold such an object across an allocation half-written.
- `bytes::from_filled` allocates exact `bytes` and roots the unpublished object while its fill callback can release the GIL or reenter Python. Full results finish in place. After copying a short result into right-sized bytes (or on error), `Heap::discard_unpublished_bytes` reclaims the unused slot or returns its mapping to the usual large-object cache if it fits the nursery. Bigger requests keep their normal sweep-time reuse: retiring them earlier would let the next allocation's collection trim their mapping from the cache. The post-allocation checkpoint credits only allocation pressure still counted in the current collection or marking-slice interval; the cumulative allocation statistics stay unchanged and reclaimed objects count in the cumulative freed totals. Only exact bytes never published to Python or native consumers can use this API.
- Between `alloc` returning and the object being fully initialised, it may only be in a state its trace function handles. The simplest rule: perform no heap allocation (and therefore no collection) until every traced field is consistent. If a constructor must allocate in between (for example a tuple of fresh objects), keep the half-built object in a native local or on the value stack. Its fields must stay traceable at every allocation point: zeroed, or set to finished values.
- Values that will be stored into the new object must be rooted while they are allocated: in a local, on the value stack, or already inside a rooted object.
- `ty` is traced like any other reference. Pass a heap-allocated type object, or null only for objects that are never reachable from Python (bootstrap and tests).
- Allocate an out-of-line buffer, fill it, and only then publish it in the owner, behind the barrier. Grow or shrink with `resize_buffer` and publish the result the same way.

## Inline allocation in compiled code

The JIT allocates small objects without a call (jit-ir.md §3.6, `jit::asm::inline_alloc_plan`). This section is the contract between that code and the heap; the exact instruction recipe is the doc of `Heap::cursor_addr`.

- **Contiguous grants.** Each small size class has an independent cursor per release policy. `Heap::cursor_addr(class, kind)` selects it. Load its `top` and compare it unsigned with `limit`. If `top < limit`, use `top` as the object's address and advance it by `class.bytes()`. Otherwise pop from the sparse free mask, setting its allocation and release bits as required, or call the helper if that mask is empty. Write the header and payload before the next GC point. Both trace backends lower this sequence, and the baseline tier uses it through the runtime allocator. Cursor addresses are stable, but their fields must be reloaded after any call.
- **Refill and counters.** When a cursor's grant runs out, the slow path can grant up to 512 consecutive free slots, stopping at a live object or the remaining byte/object allowance. When only a short run is available near the start of a bitmap word, a sparse grant can cover several holes at once. The slow path charges the whole grant up front. Exact counters, including `gc.get_count()`, subtract the unconsumed tail, which is refunded when the grant is retired. Stress and allocation observers grant one slot. `--gc-at=N` forces allocation N through the slow path and collects once.
- **Publication.** A grant's consumed prefix is allocated even before it reaches the side allocation and release bitmaps. Collection and freeze retire grants before marking or promotion; explicit collection snapshots the mutator before retirement so allocator and collector frames are not roots. Otherwise, the allocator publishes the prefix on refill or before changing an individual slot's bits. Read-only visitors, verification, and interior-pointer lookup include the unflushed prefix and never see the unused tail as an object. Pointer bumps do not write bitmaps, and neither fast path writes allocation counters.
- **Allocation colour and barrier state.** A fresh object is young and unmarked ("white"), exactly as `Heap::alloc` makes it: no `WATCH`, no `REMEMBERED`, nothing in the side mark bitmaps. Incremental marking keeps young objects allocated during a cycle white until reached ((c)), so the inline path writes no mark bit. Stores into the fresh object need no barrier until the next GC point (an allocation or any collecting call); the JIT's `barrier_new` fold relies on this (§(b)).
- **Safepoints.** The inline path contains no safepoint and cannot collect; collection happens only on the slow path, which is an ordinary allocating helper call (a GC point with live call-clobbered registers preserved on the native stack, jit-ir.md §6.2).
- **Half-initialised objects.** Between advancing `top` and the last payload store the object is reachable from nothing but a register: the slot's previous contents are garbage, but no collection can start before the payload is complete because there is no GC point in between. The code writes, before the next GC point, every word the kind's trace and size functions read: the header (type, kind, layout, `aux`), and the constructor's payload (a tuple's length and items; a list's struct words and inline items, as `objects::list::fresh_layout` lists them; an instance's `aux` counts, the bound inline slots and the trailing fields, as `objects::instance::fresh_layout` and `FreshLayout::aux` give them). The conservative stack scan treats the object like any other: once complete it is a valid object start (in a published bitmap or consumed prefix) and is kept alive by the register or spill slot holding it.
- **Excluded.** Types with a finalizer (`TypeFlags::HAS_FINALIZER`, which `finish_object` registers) always take the helper: registration is not inlined. Weak references need nothing at allocation (they are found by address in the weak tables, which the sweep clears for dead slots), so weakref-capable types are not excluded. Objects with out-of-line buffers (lists of more than `INLINE_MAX` items) and large objects take the helper.

## Rules callers must obey

- **G1** No `Value` or object pointer lives in Rust heap memory (`Vec`, `Box`, `HashMap`) unless a heap object owns that memory and its trace function reports it, or the embedder reports it from `RootSource::report` (including extra roots and scratch windows). Rust heap memory is never scanned.
- **G1 and scratch slots.** Use `abi::rooted` for temporary writable roots across a call that can collect. It keeps up to 16 slots on the stack and registers them on a per-thread LIFO list until scope exit. `RootSlots` stores through `Cell<Value>` and lends zero-copy `&[Value]` windows only while writes are excluded. The collector can read the linked slots even during a callback; lending their storage as `&mut [Value]` or `&mut Value` is not sound.
- **G1 and frames.** A frame's header words and saved slots (a `CONT` frame's, a join-fed `GEN` frame's parts list and parked error) are roots only while the frame is linked into the chain `frame::report_stack` walks from the published `th.base`; the moment it is popped they are ordinary slots of the caller, reported only below the caller's live top and only when its collector set marks them live, and otherwise overwritten with `None`. A value read out of a popped frame's slot and still needed across an allocation must be rooted again first (Nov 18: `vm::generator::deliver_join` read the join's parts list after `frame::leave` and lost its items in the collection `join_parts` triggered).
- **G1 and the high-water mark.** `report_stack` keeps F1's promise (every slot holds a value written since the last collection, one that collection reported, or `None`) only for slots below `th.high_water`: it clears dead slots up to the mark and never looks above it. So whatever writes a value-stack slot raises the mark over it first, and whatever makes a frame current raises it to the frame's whole top, `BASE + max(framesize, nargs)` (`frame::frame_top`), because the code running there (the interpreter, or a trace entered there) writes any of its slots without raising it: frame pushes (`note_top`), `ENTER`'s work for a function-entry trace, every exit that writes inlined frames (`ExitSnapshot::top` covers each frame's top), and call and up-recursion links (`trace::frames_top`). A collection lowers the mark only to the highest top of any frame on the stack, since a return never raises it. The one exception is a side-trace head (Nov 18; raising there cost fib 2.3% of its instructions): it writes its parent exit's inlined-frame and inherit slots above the loop frame (`ExitSnapshot::head_extent`) without raising the mark, and every collection also clears the `JitEngine::stack_margin` slots above the mark it finds (the largest head extent assembled so far, at most `trace::HEAD_MARGIN_MAX` = 256; a head that writes further raises the mark itself). That is sound because the loop frame is on the stack when the head writes, so the mark is at least its BASE until the next collection, which therefore clears every such slot; nothing reads them after a collection point (the inherit loads come first, `ir::verify::verify_inherit_loads` in debug builds; jit-ir.md §6.2), and a head makes no call that can collect after its first store (target/scratch/HeadMargin/proof.md). A value left above the mark survives a collection that neither clears nor reports it; once its object is freed, a frame pushed over the slot later hands it to the collector as a temporary its collector set reports before the frame's code wrote it (a trace keeps such values in registers, and an instruction's outputs are reported before it writes them). Nov 18: deltablue under `--jit=on --gc-verify` failed with `a root refers to …, which is not a live object` at some environment sizes (x2-w38 and w42–w46, every Linux build still on the box, w67–w72): links into `Constraint.inputs`'s entry trace raised the mark only to the slots live at its word 1, its loop trace left list iterators above it, and `Constraint.recalculate`'s comprehension trace later published `LIST_APPEND r9, r13` with `r13` in a register; a build without `--gc-verify` marks through such a slot into the freed slot, resurrecting it with its stale contents (and what they point to) or, in a decommitted arena or unmapped large object, faulting. `--gc-verify` names a bad root's source (`Roots::label`: frame, slot, pc, or the root table).
- **G1 and interior pointers.** The conservative scan resolves any address inside an allocated slot to that slot's object, for every kind: a small object's slot or a large object's slot (`Heap::object_containing`). So a pointer into an object's own storage (a `Str`'s inline units, a tuple's inline items) keeps that object alive and traced. A pointer into an out-of-line buffer (a list's or dict's items, a string's append `Backing`, bigint limbs: kind `Buffer`) keeps only the buffer's memory: `Buffer` has no trace function, so the values in it are not marked, and its owner is not kept alive either. Code that holds such a pointer across a call that can allocate must root the owning object.
- **G2** No pointer into a resizable backing buffer (list items, dict entries) is held across a call that can allocate or run Python code. Re-derive it from the owner. See the buffer rule below.
- **G3** Every store of a `Value` or object pointer into a heap object is followed by `heap.barrier(owner)`, where `owner` is the object that owns the field, never the buffer address. Stack-slot writes need no barrier. Do the store and the barrier with no allocation in between.
- **G4** Collection happens only inside `alloc` (slow path) and `collect`. Any call that can allocate can collect; nothing else can. Root sources, weak hooks, trace and release functions must not allocate; `alloc` and `collect` panic when called during a collection.
- **Allocation during a collection.** Code the collector calls (trace and release functions, root sources, weak hooks, the code objects' lazily built collector live sets) may use the system allocator: the collector itself does (mark stack, remembered set, `Analyses`). It must not allocate on the GC heap (`alloc_slow` asserts) or run Python.
- **Buffer rule.** Out-of-line buffers (list items, dict entries and tables, bigint limbs, string builders) come from `Heap::alloc_buffer` / `resize_buffer`. The owner's trace function reports the buffer (`Tracer::buffer`) and the `Value`s in it (`Tracer::values`); the buffer dies with its owner, with no release function. Publishing a new buffer pointer in an owner is a heap store: run `barrier(owner)`. Buffers from the system allocator remain possible for memory the collector need not count (then the owner frees them in its release function and reports their size with `note_external_alloc` / `note_external_free`), but cost a release call per dead owner. The conservative scan recognises only addresses inside heap slots, so a pointer into such a buffer keeps nothing alive: neither the buffer's owner nor the buffer. Hold the owner, not the buffer.
- **Native locals are roots.** Any aligned word on the native stack or in a callee-saved register that points anywhere inside an allocated object, as a raw address or as a NaN-boxed `Value`, keeps that object alive. Rust helpers may therefore keep `Value`s and object pointers in locals across allocations. Values in Rust heap memory are not covered (G1).
- **Moved buffers.** A buffer has exactly one owner, so once `resize_buffer` has copied a large buffer the owner reports only the copy; nothing in the heap may keep a pointer into the old one (rule G2: storage pointers are reacquired after any call that can allocate; JIT helpers that can reallocate kill forwarded buffer pointers). `resize_buffer` therefore demotes an old large buffer it leaves behind to young (`LargeObjects::demote`: not frozen, not registered, not marked by a major cycle in progress, whose sweep keeps it and makes it old again, so it keeps `OLD`/`WATCH` and dies at the next major (float_ops under `--gc-verify` failed with inconsistent flags after the cycle on Nov 18); `OLD`/`WATCH` cleared; the live counts keep it until the next major recounts, so a pinned buffer cannot postpone majors), and the next minor frees it unless a native frame still points into it, which the conservative scan treats like any interior pointer: then it survives that minor and becomes old again, as before. This frees a growing list's dead storage after one nursery instead of at the next major (raytrace: the ~4.7 MB copy of `pixels`) without the use-after-free an immediate unmap would risk for a stale native pointer. Small buffers are not demoted: their arena would have to join the young list (see *Ageing measured and removed*).
- **Buffer extents.** A large buffer grown with `try_grow_buffer` stays where it is, so every pointer into it stays valid; `alloc_growable_buffer` reserves eight times its pages for such growth (just under 2 MiB while it is smaller than 1 MiB). An owner that reads only a prefix of a buffer reports it with `Tracer::buffer_extent(buffer, bytes)`; during a major cycle's marking the heap records those reports, and before the sweep it gives back (`decommit`) the pages of a live large buffer with its own mapping past the greatest extent reported for it, when that frees at least 64 KiB. An owner that may read or write further reports an extent covering the whole buffer (`usize::MAX`: all of it). Every owner of a buffer that any owner reports with an extent reports it with an extent too: `Tracer::buffer` reports are not recorded, so a buffer reported both ways is trimmed to the extents. No code may read a buffer past the extent its live owners report; a conservative root into a buffer does not count as an owner. Minors record nothing. Append buffers of accumulated `str`s use this: the latest string of a buffer reports all of it, older strings and the owners of shared slices only their own units.
- **Several threads (ADR 0088, docs/design/threads.md §6).** Only the thread holding the GIL allocates, stores, runs barriers or collects, so allocation, the barrier and the cursors are unchanged (no per-thread allocation buffers). The protocol for the others:
  - **Publication.** Before a thread releases the GIL it publishes, in its thread state, `park_low`: the address of a `NativeFloor` captured in a frame that stays suspended until it holds the GIL again (`VmThread::allow_threads`, the forced switch, a C API call scope). Its callee-saved registers are spilled there. It also publishes `stack_base`, recorded once when the thread is bound. The GIL mutex orders both before any collection on another thread. Code below the floor (the blocking call, C code without the GIL) holds no `Value` that is not also held above it (release rule R1). Bytes it reads or writes there must come from a pinned export (`objects::buffer::BufferView::detach` → `PinnedView`, released after the re-take), never from an unpinned buffer: another thread may resize or free it meanwhile.
  - **Roots.** The root source reports, for every parked thread, its saved runtime and VM fields, its value stack (cleared above the live set of its saved `pc`, like the running thread's), and `Roots::conservative(park_low..stack_base)`. The collecting thread's own scan runs to the base set by `Heap::set_stack_base` at each thread switch. Minors, a major's start and its final remark all call `report`, so a parked stack changed between slices is rescanned (stack stores have no barrier). The verifier's report (`Roots::is_verify`) covers parked threads too, so `--gc-stress` and `--gc-verify` hold with several threads.
  - **Suspended execution contexts (ADR 0179).** A thread block may hold executions suspended by greenlet-style C code (`vm::exec`). The root source reports, for every block, each suspended context's value stack (through `frame::report_stack` on its saved fields, cleared above the live set of its saved `pc`), its bottom handled exception and `contextvars` context, and `Roots::conservative` over the heap copy of the native-stack slice registered for it (`PyX2Exec_SetStackCopy`), from the driver floor the execution had when suspended upward (the whole copy if a trace was running): below the floor lie only the switching call and C code, which hold no sole `Value` (vm.md §13), and whose stale words would keep the suspended greenlet itself alive; plus the bottom handled exception of the block's running context. Its saved scratch and extra root lists are not walked: their nodes lie in native frames that are either still in place above the running stack pointer (the collecting thread's own scan) or inside a registered copy. Its saved trace shadow frames' values are reported with it. A context's values are roots until it is freed; a context orphaned by its thread's end while holding a suspended execution on its own value stack stays reported from the interpreter's orphan list (`Threads::orphans`) until freed, the others drop their values.
  - **Finalizers and weak-reference callbacks** stay queued in the heap and run on whichever thread services the next poll, with that thread's state active (`Rt::enter_finalizer` is per thread).
  - Unit tests: `every_parked_mutator_is_a_root_in_minors_and_majors`, `the_final_remark_rescans_every_parked_mutator`, `a_conservative_range_keeps_what_its_words_point_into`.
- **Stale native words may retain dead objects (accepted deviation from CPython).** The scan cannot tell a live native local from a stale word: a value written by a native call that has finished (its returned `Value`, a native callee's arguments, a temporary of the driver) and left in a stack slot or spill area of a still-live Rust frame (uninitialised padding of a large frame, a slot reused by a later call at the same depth) keeps its object alive. Bound: at most what those words reach; released as soon as the words are overwritten or their frames return. Observable effect: an explicit `gc.collect()` (for example inside an `__exit__` or a generator resumed from Rust, which run in a nested driver above such frames) may report fewer collected objects than CPython until the words are gone. Interpreter frames are not affected: their registers are reported precisely (codegen.md §1.3.1, collector sets). Not mitigated by scrubbing: zeroing even 4 KB of native stack per Rust-to-Python activation doubled the cost of native-to-Python calls (measured, `sorted(key=f)`, `map`, Python `__lt__`/`__hash__`), and did not reach words inside the caller's own live frames.
- **Native floor (`collect_with_native_floor`, `collect_at_native_floor`).** The frames between the current stack pointer and `floor` are not scanned; only a fresh spill of the registers and `[floor, stack base)` are. A frame above the floor may keep a heap value in a callee-saved register that a deeper frame, below the floor, saved in its prologue; so `floor` must be the address of a `NativeFloor` captured by the long-lived frame (the interpreter's nested-run function) when it started and kept as its local for the whole run: the snapshot holds those register values inside the scanned range. That frame must not keep, below the snapshot, the sole reference to an object it still uses. This is sound only if no frame below `floor` holds the sole reference to an object still in use: everything those frames will touch after the call must also be reachable from a precise root (value stack, `extra_roots`, runtime fields) or from a frame at or above `floor`. This lets the native `gc.collect` skip stale spills in the driver and call path (`e['k'] = C(); gc.collect(); len(e)` gives 0, as in CPython). A proven immediate bytecode invocation of `BytesIO.write` can use `collect_at_native_floor` before acquiring the source export; the mere existence of a driver floor is not proof for arbitrary native callers or a trace's interpreter step. Implicit collections do not use the driver floor.
- **Precise references are exact.** Every reference a trace function or root source reports is the start of an allocated object, or null/immediate. Interior pointers are allowed only on the native stack.
- **Value stack (F1).** Every word in `[start, top)` is a valid `Value` bit pattern. Raw frame-header words keep bit 63 clear, so they read as floats. After a collection, `[top, high_water)` holds `None`; the embedder may lower its own `high_water` to `top`.
- **Release order.** Release functions run while other dead objects are being reclaimed. They read only their own object and its buffers.

## Describing roots (embedder)

```rust
struct ThreadRoots { /* stack region, base, framesize lookup, globals, extra_roots, intern table */ }

impl gc::RootSource for ThreadRoots {
    fn report(&mut self, roots: &mut gc::Roots<'_>) {
        let stack = gc::ValueStack { start: self.stack_start, top: self.current_top(), high_water: self.high_water };
        unsafe { roots.value_stack(stack) }; // F1: scans [start, top), clears [top, high_water)
        roots.values(&self.extra_roots);
        roots.object(self.builtins_module);
    }
    fn sweep_weak(&mut self, liveness: &gc::Liveness<'_>) {
        self.interned.retain(|&s| liveness.is_live(s)); // weak: never reported from `report`
    }
}

let roots: *mut ThreadRoots = /* owned by the thread state, stable address */;
unsafe { heap.set_root_source(Some(NonNull::new_unchecked(roots as *mut dyn gc::RootSource))) };
```

The source must keep a stable address and must not be borrowed elsewhere while `alloc`, `collect` or `verify` run. Weak entries (the interned-string table) are not reported as roots. `sweep_weak` drops entries whose objects are not live; those objects are still readable during the hook and are freed right after it.

## Weak tables: what Phase 7 keeps and requires

The weak-reference table (`objects::weakref`, [objects-api.md §14.1](objects-api.md)) relies on the ordering guarantees above, and on these:

- **Objects never move.** The table is keyed by referent address.
- **Weak words are untraced.** `WeakRef.target` is never reported by a trace function, so the verifier never follows it.
- **Minor sweeps revisit live young referents.** The young list includes new entries and entries whose referents survived the previous minor but stayed young. A minor drops dead entries and keeps young survivors on the list (`Liveness::is_object_young`). A major visits every entry and empties the list. The `WeakRef` objects themselves trace their callbacks and cannot age: once a live referent's entry leaves the young list, no surviving weak-reference object in it can die in a minor.
- **Other tables.** The string intern table likewise keeps surviving young entries for the next minor (`Liveness::is_young`). The decimal string cache and registered-symbol registry are strong roots, not weak tables. Unregistered symbols have traced fields and do not age; JS weak keys, targets and tokens reject primitive strings. An ephemeron value can be an aged leaf, so its entry remains on the young-work list while either its key or value is young. The C API's binding sweep similarly retains live young bindings for the next minor. N-API weak handles target objects or symbols, not primitive strings.
- **Callback order is registration order, never address order.** The weak-reference table visits its referents in the order their entries were made (the young list in a minor, `WeakTable::order` in a major), so the callbacks of objects dying in one collection queue in creation order, the same in every run (`corpus/t6/gc_order/weakref_callback_order.py`: twelve hash seeds, CPython's order).
- **No read barrier is needed.** A referent read through `WeakRef::target` during a major cycle and stored anywhere is rescanned in the final phase: a root or young object directly, an old object through the remembered set ([(c)](#c-incremental-major-marking)).
- **`sweep_weak` runs in the final, stop-the-world phase** of a major cycle, after the last marking increment and before sweeping.
- **Resurrection.** The weak sweep sees liveness before finalizer resurrection, so weak references to an object with a finalizer, or reachable only from one, are cleared before the finalizer runs, as CPython's `handle_weakrefs` does for cyclic garbage. The table must also write `None` into the target of every weakref object it drops as dead, because a finalizer can resurrect that weakref object.

## Ephemeron tables (weak keys)

A weak-key table (JavaScript `WeakMap`/`WeakSet`, `objects::native::NativeObject::WEAK_KEYS`) keeps a value alive only while its key is live by another path, and never keeps a key alive. Its trace function reports it with `Tracer::ephemerons(owner, &EphemeronOps)` and leaves its keys and values out. Only marking records it; the census, the verifier and `gc.get_referents` see none of its entries.

- **Settling.** After every complete drain of the mark stack, the collector calls `EphemeronOps::trace` on each table reported in this collection. It reports the value of every entry whose key `Liveness` reports live and whose value it does not report live yet. The collector marks what is reported with the same walk and repeats until a round reports nothing, so chains through several tables reach a fixed point. That covers the minor mark, its finalizer rescue, the major final mark, `DEBUG_SAVEALL`'s save, and the major finalizer rescue. Incremental marking slices only collect the tables. A table mutated after it was traced is remembered by its barrier and traced again in the final phase.
- **Sweeping.** After `sweep_after_finalizers`, and before any object is freed, `EphemeronOps::sweep` drops every entry whose key died, so no entry outlives its key's slot. The tables are then forgotten. `abandon_major` forgets them too.
- **Minor collections.** Old keys count as live. An old table that receives a young key or value runs the owner's barrier, so the minor traces it as a remembered owner. If ordinary marking keeps leaves young, the minor replays settled old tables at the next minor; if the finalizer rescue walk keeps objects young, it runs the barrier for every settled table. In both cases the next minor can settle and sweep entries with surviving young keys or values again.

## Stress mode and the verifier

- Start stressed with `HeapConfig { stress: true, ..Default::default() }`, or switch at any time with `heap.set_stress(Stress::On)` / `heap.set_stress(Stress::Off)`. In stress mode every `alloc` runs a collection step first (a minor, or a small marking slice while a major cycle runs; every eighth minor starts a cycle), which exposes missing roots and barriers at the allocation that loses them. The CLI's `--gc-stress` maps to this. Every gate from Phase 2 on runs with it. Stress mode is an automatic trigger, so a program that calls `gc.disable()` runs unstressed until `gc.enable()`.
- `heap.verify()` checks:
  - every precise root is the start of an allocated object;
  - every allocated object has a valid, registered kind whose `size` fits its slot;
  - every type pointer and traced reference is the start of an allocated object;

  - the generational and incremental invariants of [(e)](#e-gate-7-verifier-and-statistics).
  - while every sweep so far has poisoned (below), every free arena slot holds only zeros or the poison byte (`VerifyError::FreedSlotWritten`: a write through a dangling reference).
- **Poisoning** (debug builds, and verify mode when it is on from the start): every sweep fills each slot it frees, and each dead large object's bytes, with `arena::POISON` (0xcb) after the release function ran. A dangling reference then reads kind 0xcb (unregistered: the next trace or verify fails) and a type pointer 0xcbcb… (non-canonical: a dereference traps), instead of the stale object it used to see. A closed arena is decommitted, so reads of it trap in every mode. Proof that it catches a missed root (Nov 18): a build restoring the unrooted pre-07:16 `deliver_join` crashed `bench/json_encode.py` under `--jit=on --baseline=off --gc-verify` at 41 of 41 `tools/envscan.py` sizes and passed all 41 without `--gc-verify`; the fixed build passes all 41 with it.

  It returns the first violation as a `VerifyError`. It costs a walk of the whole heap. Verify mode (`HeapConfig::verify`, `set_verify`) runs it around every collection step; it can also be called between mutator steps. It calls `RootSource::report`, which clears stale stack slots just as a collection would.
- **What `--gc-stress` cannot find.** Stress mode collects before every allocation, so it may
  promote a young object while its root is still in place. A minor cannot detect the missed
  root when native code later drops it and keeps only a pointer into the object's buffer
  (`deliver_join`, Nov 18). `tools/envscan.py` varies the stack layout and with it the
  ordinary collection schedule. `--gc-at=N` chooses the collection point directly.
  Sweep a fixed allocation stream with, for example:
  `tools/gc_at_sweep.py target/release/x2 test.py --start 1 --stop 1000`.
  Each ordinal runs in a fresh process with `--gc-verify --gc-stats`. The driver checks the
  exit report `gc-at ordinal=N allocations=M fired=true|false`: the control run must not
  reach its ordinal, and every requested test run must reach its own. The sweep stops on a
  missing or invalid report, an unreached ordinal, a failed exit, a timeout, or stdout
  different from the control. Use a deterministic script whose stdout does not depend on
  when GC runs. To exercise
  compiled code, supply `--flags="--jit=on --baseline=on"` (the driver defaults to the
  interpreter). The range includes startup; changing flags, inputs or thread scheduling
  can change which allocation an ordinal names.
- `crates/gc/tests/stress_mutator.rs` is the reference use: a fixed-seed random mutator under stress mode, verifying after every step.

## Header usage

- `gc` byte: owned by the collector and written through raw pointers; code outside `gc` never writes it or holds a Rust reference to it.
  - `WATCH` is set exactly on old objects that are not `REMEMBERED`; the barrier tests it.
  - `OLD` is set when an object is first marked.
  - `REMEMBERED` is set while the object is in the remembered set.
  - `FINALIZED` is set when an object is queued for finalization.
  - `MARK` is unused: mark, age and freeze state live in side bitmaps (small objects) and the large-object table.
- `layout`: written by `alloc` (the size-class index, or `u16::MAX` for large objects). Do not change it.
- `aux`: zero at allocation; free for the object's own use (never a hidden pointer).

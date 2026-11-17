# Allocation sinking across trace links

Note for scheduling; not implemented. Background: `docs/design/typed-storage.md` §6, the sink
pass and unsink protocol (jit-ir.md §5.6), links (jit.md §14, §14.2, §15).

## 1. The problem, measured

The sink pass removes an allocation only when nothing but snapshots and stores into sunk
objects use it, and a trace's last snapshot (the one its tail links through) marks every
value it holds. So an object built in one trace and used in the next is always allocated,
even when the next trace only reads its fields and the object never reaches the interpreter.

nbody on x2-w8 after the enumerate work: `seqiter::new` 8–12 %, `range::new` +
`make_iter` ~8 %, list slice copies ~4 %, plus GC from these. All of them come from
`advance`'s entry trace (an `Entry` root at pc 0, 134k runs) building the iterator of
`bodies[i + 1:]` and of `range(len(bodies))` and then linking (`Link::Stop`, §14.2) into the
loop trace at the inner header, which steps them with `FLOAD`/`FSTORE seqit.index`. The
sinkable iterator op (`NEWITER`) removes the iterators of inner loops unrolled into one trace
(nbody −19.9 % instructions) but not these.

## 2. Which links

| Link | Producer → consumer | Today |
|---|---|---|
| parent exit → side trace | the side trace starts from the parent's exit snapshot | the side trace's head materialises the exit's sunk objects (`head_unsink`), then records on real objects |
| root tail → root (`Link::Stop`, nested loops, entry → loop) | the producer's last snapshot is written to the frame; the consumer's entry `SLOAD`s it | the last snapshot's values escape |
| side trace tail → root / loop | same as above | same |
| stitch | the producer ends at a call it cannot inline | the call needs real objects anyway; out of scope |

The win is in the second and third rows: the consumer is a loop trace entered both from the
interpreter (real objects) and from a producer that could hand over a virtual one.

## 3. Design

**Virtual slots in a link signature.** A link carries, per frame slot that holds a sunk
allocation at the producer's tail, a shape: the allocation kind and class, and the field set
it writes (`seqit.sequence`/`seqit.index`, `rangeit.current`/`step`/`remaining`, a tuple's
items). The producer's tail stores the field values to a fixed per-link spill area instead of
materialising the object. The consumer is compiled once per entry shape:

- **Interpreter entry** (the anchor, unchanged): the slot holds a real object. The entry
  guards its type and loads the fields into the same values the virtual entry uses
  (`FLOAD seqit.sequence`, `seqit.index`, ...).
- **Virtual entry** (a second entry point of the same machine code, jumped to by producers
  with that shape): the fields come from the spill area; the slot holds nothing.

After the entry, the loop body works on the fields only. This needs "stores delayed to exits"
(the open §7 item) for the iterator's state: the loop keeps `index` in a register (a `PHI`)
and writes it back only where the object is observable.

**Exits in between.** Every consumer snapshot that refers to the slot gets the virtual
object as a `SINK` entry whose stores are the current field values (registers, spill slots or
constants). The exit materialises it exactly as today's sunk objects (jit-ir.md §5.6:
allocate, replay stores, barrier). Entered from the interpreter, the object already exists:
there the snapshot must write the fields back into that object instead of allocating a new
one (identity). So a virtual slot has two exit forms, chosen by the entry taken, which means
two snapshot variants (simplest: a per-trace flag word set by the entry, read by the exit
handler) or one restore that allocates only when the slot is empty.

**Loop end and side traces.** The consumer's loop-back keeps the fields in `PHI`s. A side
trace started from a consumer exit inherits the virtual object like today's
parent-exit sinking: replay the allocation into the side trace's IR (LuaJIT `snap_replay`
re-emits the parent's sunk allocations) instead of `head_unsink`, so it can stay virtual
there too.

**GC.** While virtual, the fields live in registers and spill slots of the trace frame,
which the conservative native-stack scan already covers; the sequence a virtual iterator
points at is such a field, so it stays rooted. Nothing is in the heap to barrier.

## 4. Work and owners

1. Link signatures and the second entry point: `compile.rs`/`engine.rs` (VmJit), both
   backends' entry and tail code (VmCore, VmJit).
2. Recorder: when closing with `Link::Stop` into a trace that accepts the shape, emit the
   tail stores to the spill area instead of marking the slot; record the consumer's entry
   with field values instead of a typed `SLOAD` + loads (record/mod.rs, VmRec).
3. Sink pass: the last snapshot no longer marks a virtual slot's allocation (opt/sink.rs,
   JitStudy); delayed stores of iterator state (same pass family).
4. Exit handler: the two exit forms (exit.rs, trace.rs, asm/snap.rs).
5. Tests: differential fuzzing over nested loops with iterators and `range`, identity tests
   (`it is it` before and after an exit), `--jit-stress`/`--gc-stress`.

Expected gain: nbody 15–25 % (the iterator and range allocations plus their GC share), any
nested loop over `range`/lists in a function called often (raytrace, chaos inner loops);
measure before building the virtual entry by counting `new_iter`/`range_new` calls per
second in the consumer's producers.

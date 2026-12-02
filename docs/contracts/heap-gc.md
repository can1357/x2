# Heap and garbage collection

Covers PLAN.md §2.3: heap and garbage collection.

Crates that must obey this contract: `abi`, `gc`, `objects`, `vm`, `builtins`, and any crate allocating or retaining objects.

Supporting research: `reports/04-gc-memory.md` §4. PLAN.md wins wherever research disagrees.

Header, 16 bytes, at the start of every heap object (report 04 §4.1):

```rust
#[repr(C)]
pub struct GcHeader { ty: *mut Type, gc: u8, kind: u8, layout: u16, aux: u32 }
```

- `kind` is the scanner family (which trace function). `ty` is the Python type. `gc` holds mark/old/remembered/WATCH/finalized bits.
- Size-class arenas with side mark bitmaps; large objects in a side table. Objects never move.
- **Roots, precise:** the value stack (§2.5), globals of the interpreter state, code constants and caches (traced via their owning `Code`), interned-string table (weak; `intern_static`'s cached spellings are strong), and Values held by live heap objects.
- **Roots, conservative:** the native stack and spilled registers. A word is a candidate if, read as a raw address or as a NaN-boxed pointer, it falls inside an allocated arena slot; the slot's object is then marked. This replaces report 04's handle scopes. Reason: dozens of subagents will write Rust helpers that hold `Value`s in locals across allocations; conservative native scanning removes that whole bug class and costs nothing in a non-moving collector (JavaScriptCore uses the same split).
- **G1** No `Value` or object pointer may live in Rust heap memory (`Vec`, `Box`, `HashMap`) unless a GC object owns that memory and traces it, or the embedder reports it from `RootSource::report`.
  Use `abi::rooted` for writable scratch slots: the collector may read registered storage during a call that can collect, so that call must not hold an exclusive borrow of the values.
- **G2** No pointer into a resizable backing buffer (list items, dict entries) is held across a call that can allocate or run Python code. Re-derive it from the owner.
- **G3** Every store of a `Value` into a heap object goes through `Heap::barrier(owner)` (crate `gc`) from day one. It is a no-op until Phase 7. Stack-slot writes never need it.
- **G4** Collection happens only inside allocation slow paths and explicit safepoints (`poll!`, §2.7).
- Automatic pacing starts with a 2 MiB nursery. Young survival and old deaths can grow it up to 6 MiB, or a quarter of the live heap a major measured (at most 64 MiB); a sampled minor over 12 ms contracts it. Major marking adjusts the allocation interval to target 4 ms slices without dropping work owed by bulk allocations. The general old-space trigger has a 16 MiB floor; large leaf and external memory have a separate trigger. See [Collection triggers](gc.md#collection-triggers) for the fixed-size override and diagnostic modes.
- Empty arena chunks can stay committed for reuse, but have no descriptor or objects until reopened. Cursor refills reserve contiguous free runs. The consumed prefix is visible to lookups and heap walks before its bits are published; the unused tail is not an object.
- `--gc-stress` collects at every allocation. Every gate from Phase 2 on runs with it.
- Phase 2 ships stop-the-world mark-sweep. Phase 7 adds in-place generations, incremental major marking and the `ldrb`+`tbnz` WATCH barrier (report 04 §4.3-4.4).
- Finalizers and weakref callbacks run deferred at safepoints (report 04 §4.6).

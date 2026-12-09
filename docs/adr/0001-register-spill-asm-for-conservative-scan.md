# 0001 — Register-spill assembly for the conservative stack scan

## Context

x2 limits hand-written assembly to the branch barrier of the dispatch loop. The collector treats the native stack and registers as conservative GC roots. A pointer that lives only in a callee-saved register at the moment a collection starts is invisible to a stack walk unless the registers are first written to memory. `getcontext` is unavailable on macOS, and `setjmp` cannot be called soundly from Rust.

## Decision

`crates/gc/src/native_stack.rs` contains one `#[inline(never)]` function that stores the callee-saved registers into a buffer on its own stack frame with `core::arch::asm!` (aarch64: x19–x30 and d8–d15; x86-64: rbx, rbp, r12–r15) and runs the conservative scan from that buffer up to the thread's stack base. No other assembly is added.

## Evidence

The threaded interpreter keeps `pc`, `base`, `kbase`, the dispatch table, the thread pointer and the current instruction in x20–x25 on aarch64 (`blueprint/proto.rs`, verified from the generated assembly). Those registers are callee-saved under the C ABI, so a slow path may leave them in registers across the call that triggers a collection.

## Follow-up: native floor (generational collector)

The same register-spill assembly, now a private `#[inline(always)]` helper in `crates/gc/src/native_stack.rs`, has a second caller: `gc::NativeFloor::capture()`, an `#[inline(never)]` function that stores the callee-saved registers, as its caller holds them, into a `#[repr(C)]` snapshot returned to that caller.

`Heap::collect_with_native_floor(floor)` scans only `[floor, stack base)` plus a fresh spill of the current registers, so stale copies of dead temporaries in the frames below `floor` keep nothing alive (an explicit `gc.collect()` from Python). A value that a frame above the floor keeps in a callee-saved register may have been saved by the prologue of a deeper frame, below the floor. The interpreter therefore keeps a `NativeFloor` captured at the start of its nested-run function as a local for the whole run and passes `NativeFloor::address()` as the floor, so the snapshot lies inside the scanned range. No new assembly is added; the instruction sequences are unchanged.

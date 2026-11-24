# Handler bodies and dispatch drivers

Covers PLAN.md §2.7: handler bodies and dispatch drivers.

Crates that must obey this contract: `abi`, `vm`, and crates providing slow-path helpers.

Supporting research: `reports/05-dispatch.md` §4; compiled seed: `blueprint/proto.rs`. PLAN.md wins wherever research disagrees.

Write each opcode **once** as `#[inline(always)] unsafe fn op_xxx(st: &mut St) -> Ctl`, with `St { pc, base, kbase, th, ins }`. The opcode macro generates two drivers from the same bodies (`blueprint/proto.rs` does exactly this and runs):

- **threaded:** one `extern "rust-preserve-none"` function per opcode taking `(pc, base, kbase, dispatch, thread, ins)`, ending in `become` through the dispatch table. On arm64 these six sit in x20–x25 and survive calls to ordinary functions.
- **match:** a `loop { match }`. It is the oracle, the debugger-friendly driver, and the fallback if a nightly feature breaks.

`Ctl` = `Next`, `Raise`, `Exit(status)`. Calls and returns just update `st.base/kbase/pc` and return `Next`.

Rules:

- **D1** `--driver=match|threaded` selects at startup. Every gate runs the corpus under both.
- **D2** Before a handler calls anything that can allocate, raise or run Python, it stores `th.pc` (start of the current instruction) and `th.base`. Wrap this in one `slow!(st, helper(args…))` macro and use nothing else.
- **D3** Slow paths are `#[cold] #[inline(never)] extern "C" fn(th: *mut Thread, …) -> u64`. This signature is also what a JIT will call.
- **D4** A handler that conditionally changes `pc` must compile to a conditional branch, not a conditional select. Call `abi::branch_barrier()` on the taken side. Measured on the prototype loop: 5.1 ns/iteration with `csel`, 2.4 with a branch. `cargo x asm <handler>` shows the code; the Phase 5 gate greps branch handlers for `csel`/`cmov` on the PC register.
- **D5** Every taken backward jump runs `poll!()`: one load and branch on `th.poll`, which carries GC requests, signals and async exceptions.
- **D6** Hooks and profiling swap the dispatch-table pointer; no per-instruction flag checks. `--step-reenter` uses a table whose handlers leave the driver after every instruction and re-enter (§2.10).
- **D7** No interpreter state lives in handler locals across instructions. Everything is in `St`, the frame slots, or the heap.

On a successful narrow `JS_LOAD_METHOD_CACHED`, plain threaded dispatch may
stage the following non-raising argument loads (`MOVE`, `LOAD_CONST`,
`LOAD_SMALLINT`, `LOAD_BOOL`, `LOAD_NONE`) and transfer directly to a matching
`CALL_METHOD_NATIVE` or `CALL_METHOD_PY_EXACT`. The load still happens before
the arguments, and the call sees the real receiver, callable, verified
argument window, and call PC. The stage walk stops **before** an anchored
instruction or a dispatch entry that is not the plain threaded entry. Code
that can invoke a getter, throw, or evaluate an argument with side effects is
never skipped. No extra bytecode or independently invalidated callee is stored.

Measured anchors on the dev machine (Apple M4 Max), loop `s = 0; i = 0; while i < N: s += 1; i += 1`:

| Implementation | ns/iteration |
|---|---|
| CPython 3.14.6 | 14.0 |
| LuaJIT 2.1 `-joff` | 6.1 |
| `blueprint/proto.rs`, match driver | 2.1–2.8 |
| `blueprint/proto.rs`, threaded driver | 1.8–2.2 |

The prototype has no polls, no generic fallbacks and no real compare protocol, so treat it as a floor. On this loop the two drivers are within noise of each other; the 2× threaded advantage in report 05 came from a loop with no memory traffic. The default driver is chosen by benchmark at the Phase 5 gate.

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
`CALL_METHOD_NATIVE`, `CALL_METHOD_LEAF` or `CALL_METHOD_PY_EXACT`. The load still happens before
the arguments, and the call sees the real receiver, callable, verified
argument window, and call PC. The stage walk stops **before** an anchored
instruction or a dispatch entry that is not the plain threaded entry. Code
that can invoke a getter, throw, or evaluate an argument with side effects is
never skipped. No extra bytecode or independently invalidated callee is stored.

The fast variants of `JS_GET_PROP_CACHED` and `JS_SET_PROP_CACHED` are leaves (no frame,
no call, no panic branch). They serve the site's mirrored first way (caches.md, "JS site
fields"): an inline instance value under its type version, with the other classes of a
polymorphic site found by a scan of its plans, and an exact dict's slot under its string
layout. A load also serves a certified plain-table entry, an array length, the length of
a string without astral code points, an absent name on the trained literal layout, a class
data static and a keys-guarded dict entry; a store also serves a plain-table entry and a
keys-guarded dict entry. Every other way (namespace instances, native objects, getters,
add-property transitions, a watched owner taking a heap value) and every miss bails to the
generic variant before any effect; that variant tries all ways and only then counts a
miss. `JS_LOAD_METHOD_CACHED` reads the mirrored method first (a type's method, or the
value slot of a keys-guarded holder: the receiver dict, `Array.prototype` or
`String.prototype`) but is not a leaf: other prototype and native-receiver ways call out
and stay in the fast variant so the call that follows can be staged.

A fast variant is a leaf only while every function it reaches is inlined, and with
separate codegen units the optimizer inlines a function without an inline attribute in
one build and not in the next. A leaf variant therefore calls only private always-inline
helpers of `ops::js_cache` and functions of other crates that carry an inline attribute:
`#[inline(always)]` wherever the body is not trivial or the function is generic (`Gc::eq`,
`Dict::value_ptr`, `Str::ucs4`), plain `#[inline]` for the one-load accessors every
handler uses (`Rt::type_of`, `string::len`, `list::len`, `VmThread::state`). A new callee
needs an attribute or a call-free body, and the result is checked in the release
disassembly of every fast variant (no `bl`, no `sub sp`): a rebuild can move a callee out
of line in a handler the change never touched.

The threaded fast handlers of `JS_UNARY`, `JS_BINOP_K`, `JS_BR_CMP` and
`JS_BINOP_NUMERIC` run only a hot body (`ops::js::hot`): numbers, no call, no
other path, so the handler has no frame and nothing to spill around its dispatch.
Anything else bails before any effect to the opcode's **warm** handler
(`dispatch::warm`), a threaded handler running the full fast body, whose own bail
is the generic variant. The hot bodies decide `++`/`--` on an int staying in the
47-bit immediate range or a float; every operator but `%` on two floats (and `**`,
`in`, `instanceof`) on two numbers, an int sum leaving the immediate range
excepted; and the numeric comparisons. `JS_BINOP_NUMERIC`'s hot body tests the
operand types first and then admits them with one bit test of the site's action
(`Int`/`IntMul` for two ints, `Float` for two floats, `Number` for any numbers), so
a hit takes no switch on the action.

Plain threaded dispatch also runs a following `JS_BR_CMP`'s hot body inside
`JS_UNARY` and `LOAD_CELL`: the next word is an unanchored `JS_BR_CMP` and its
dispatch entry is the plain threaded one. The compare sees its own PC, so its
bail (to the warm `JS_BR_CMP`), poll and raise continuations are those of a
separately dispatched `JS_BR_CMP`. `JS_BINOP_K` does not fuse: the successor test
and the registers the fused compare holds live cost its hit path more than the
dispatch they save.

The warm fast variants of these handlers and the fast variant of `JS_BINOP` are
leaves too (no frame, no call). They also decide strict equality of identical
words, of pairs with an immediate and of strings of at most 16 bytes; a float
remainder and a strict comparison of longer strings, heap ints or `BigInt`s bail
to the generic variant before any effect.
On two immediate ints:

- `JS_UNARY` `++`/`--` and `JS_BINOP_K` `x + k`, `k + x`, `x - k` add with the
  overflow flag. A result outside the 47-bit immediate range is a float, made by
  the generic variant (`JS_UNARY`) or the general operator path (`JS_BINOP_K`),
  never by a select on the hit path.
- The hot `JS_BR_CMP` compares the operands (ints as their payloads shifted to
  the top of the word, no sign extension) into less, equal, greater or unordered
  and tests bit `C & (JS_BR_CMP_MAX | JS_BR_CMP_CONST_LEFT)` of that relation's
  constant mask, which holds the comparison, the branch sense and the operand
  order together. The warm one tests one bit of a constant table indexed by
  `(C & JS_BR_CMP_MAX) * 3 + ordering` (`ordering` 0, 1, 2 for less, equal,
  greater).

Measured anchors on the dev machine (Apple M4 Max), loop `s = 0; i = 0; while i < N: s += 1; i += 1`:

| Implementation | ns/iteration |
|---|---|
| CPython 3.14.6 | 14.0 |
| LuaJIT 2.1 `-joff` | 6.1 |
| `blueprint/proto.rs`, match driver | 2.1–2.8 |
| `blueprint/proto.rs`, threaded driver | 1.8–2.2 |

The prototype has no polls, no generic fallbacks and no real compare protocol, so treat it as a floor. On this loop the two drivers are within noise of each other; the 2× threaded advantage in report 05 came from a loop with no memory traffic. The default driver is chosen by benchmark at the Phase 5 gate.

`CALL_METHOD_LEAF` is the one fast handler whose bail does not go to its own generic
variant: it continues in the `CALL_METHOD_NATIVE` fast handler (`bail_target!`), which is kept
out of line so the leaf handler has no frame.

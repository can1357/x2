# 0060 — JIT runtime: a per-thread engine object, anchor bytes with a saved byte, exits found by stack arithmetic

## Context

PLAN-2 phase 13 adds the runtime that enters compiled traces and restores their exits, before
any recorder or assembler exists. `vm` cannot depend on the `jit` crate; the interpreter's hot
paths must not pay for a JIT that is off (the default); `--step-reenter`, `--deopt-stress`,
`--cache-stats` and `sys.settrace` must keep their exact behaviour; LuaJIT's design (trace
table, penalties, blacklisting, `J*` bytecodes, exit stubs and `lj_vm_exit_handler`) is the
model. jit.md §7 sketched `J*` forms that declare a canonical opcode in the opcode table, like
quickened forms.

## Decision

- **Engine storage.** A thread owns at most one engine, `Box<dyn vm::jit_api::JitEngine>`,
  stored as a raw pointer (`VmThread::set_jit_engine`), freed and flushed when the thread
  drops. Methods take `&self`: an engine is re-entered when a trace calls Python that reaches
  another anchor, trip or exit while the outer entry is on the native stack, which rules out
  `&mut` access through the thread. Only cold paths read the pointer (trips, anchors,
  quickening of an anchored word, tracing switches, the recording state, root scans).
- **Anchors keep canonical operands and a saved byte.** Instead of one `J*` opcode per
  canonical opcode (jit.md §7's first sketch), two bytes exist: `JLOOP` (0xe0) over a loop
  header and `JENTER` (0xe1) over `ENTER`. The engine keeps the byte it replaced, possibly a
  quickened form, in its anchor side table; the anchor runs it when it does not enter
  (declined, stepping, recording, stress coin), and quickening updates the saved byte rather
  than the word. Two bytes cover every anchor, the opcode table needs no new rows, and
  unpatching is restoring one byte.
- **Resume through the driver.** A trace that leaves at an instruction boundary returns
  `STEP_EXIT` to the driver, which re-enters at `(th.pc, th.base)` with the thread's current
  table and key; a trace can run Python that switches tracing or recording on, so the anchor
  never continues through a dispatch table it was entered with.
- **Exit frame by stack arithmetic.** `x2_jit_enter` reserves a fixed 2048-byte spill area
  directly below its saved registers, and traces never move sp. The exit handler stores the
  `ExitState` below the spill area and finds the entry frame at spill base + 2048, so nested
  entries need no saved-sp field on the thread.
- **Deferred flush.** A flush while a trace is on the native stack unpatches every anchor at
  once and frees machine code when the outermost entry returns.
- **Blacklisting by address.** As LuaJIT keys penalties by bytecode address, blacklisted
  anchors are a set of execution-copy addresses (with the hot counter set to 65535), not a
  bytecode rewrite.
- **W^X per host.** macOS arm64 uses `MAP_JIT` with per-thread write protection; macOS x86-64
  (Rosetta 2, probed to accept both `MAP_JIT` and `mprotect`) and Linux use RX mappings that
  are `mprotect`ed RW during writes.

## Consequences

- With the JIT off the dispatch tables have two more entries and nothing else changes.
- Declined entries cost one side-table lookup; a trace exit costs one driver re-entry.
- A code object allocated at the address of a freed, blacklisted one inherits the blacklist
  (speed only).
- An `enter` runs on the native stack of the interpreter; deep Python recursion through
  traces is bounded by the same recursion and native-stack limits as the interpreter.

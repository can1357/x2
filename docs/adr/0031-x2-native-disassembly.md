# 0031 — x2-native disassembly through `_x2`; stdlib `dis` keeps failing clearly

## Context

ADR 0011 keeps CPython bytecode off x2 code objects (`co_code` is opaque `NOP` units;
`_varname_from_oparg` raises `NotImplementedError`), so the unmodified stdlib `dis.dis(f)` fails, and lists an x2-native disassembler as future
work. Users and the Phase 9 recorder work need to see x2's register bytecode, its quickened
forms and its liveness from Python, without a source file at hand.

## Decision

- A native module `_x2` (`crates/builtins/src/stdlib/x2_introspect.rs`) provides
  `dis(x, /, *, file=None, adaptive=False)`, `code_info(code)`, `live_sets(code)`,
  `cache_stats()` and `gc_stats()`. `dis` walks objects like `dis.dis` (bound methods to
  their function, functions and generators to their code, classes and modules to every
  member with code, sorted, under `Disassembly of NAME:`) and prints the exact
  `x2 --dump=bc` format: the compiler's instruction listing is generic over
  `compiler::Listing`, implemented for `CodeUnit` and for loaded code objects. With
  `adaptive=True` each site-bearing instruction gets `| EXEC_OPNAME STATE misses=N respecs=N`
  from the execution copy and its inline-cache record.
- (Superseded by ADR 0081: `dis.disassemble` and `dis.Bytecode.dis` now print x2 listings.) The stdlib `dis` stays unmodified and keeps failing with `NotImplementedError`; the message
  becomes `CPython bytecode is not available for x2 code objects; use _x2.dis() to
  disassemble x2 bytecode`, so the failure names the working replacement.

## Evidence

The alternatives that make `dis.dis(f)` "succeed" all print something other than what
`dis` documents: `dis` decodes `co_code` with CPython's opcode tables (`_opcode` describes
those truthfully, ADR 0011), so any non-CPython `co_code` misdecodes silently, and patching
`dis.dis` after import needs an import-system hook that rewrites a stdlib module's globals,
which makes `dis.dis` differ from `dis.Bytecode`, `dis.get_instructions`, `dis.show_code` and
`dis.code_info` (all still `co_code`-based) and hides a semantic difference behind a
same-named function. A program that disassembles cannot produce CPython's output on x2 in
any case, so the useful behaviour is a clear error that names the replacement.

## Consequences

- `_x2` is x2-only: portable programs probe it with `try: import _x2`.
- `_x2.dis` output is byte-identical to `x2 --dump=bc` for the instruction lines and the
  tables; constants print as `repr()` of the loaded values (`<code QUALNAME>` for code,
  `spec{...}` for `MAKE_FUNCTION` specs), and call sites omit `kw=K..` (the loaded record
  holds the names tuple, not its constant index).
- Tests asserting the old `NotImplementedError` text change with it
  (`crates/vm/tests/calls.rs`, `crates/builtins/tests/stdlib_opcode.rs`).

## Alternatives rejected

- (b1) Translating x2 bytecode into CPython-shaped `co_code`: a second back end, wrong
  semantics for every consumer that executes or rewrites bytecode.
- (b2) Replacing `dis.dis` at import: partial (only one entry point), and invisible.
- Leaving the ADR 0011 message unchanged: users would not discover `_x2`.

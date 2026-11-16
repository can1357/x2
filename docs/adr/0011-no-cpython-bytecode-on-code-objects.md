# 0011 — Code objects expose no CPython bytecode

## Context

x2 executes its own register bytecode (PLAN.md §2.6). CPython code objects expose
`co_code`, `_co_code_adaptive` and `co_lnotab`, and the standard library's `dis`, `inspect` and
some third-party code read them. Producing CPython bytecode would mean a second compiler
back end whose output is never executed.

## Decision

`co_code`, `_co_code_adaptive` and `co_lnotab` raise
`NotImplementedError: CPython bytecode is not available for x2 code objects`. `co_lnotab` first
issues CPython's `DeprecationWarning` (`co_lnotab is deprecated, use co_lines instead.`).
`co_lines()` and `co_positions()` are real: one entry per x2 code word, so `tb_lasti // 2` and
`f_lasti // 2` index them. The native `_opcode` module describes CPython 3.14.6's opcode tables
truthfully (from the oracle and `pycore_opcode_metadata.h`), so the unmodified `opcode` and
`dis` modules import. `dis` of x2 code fails with the `NotImplementedError` above, not
with a wrong disassembly.

## Evidence

Returning an empty `co_code` or `co_lnotab` would let `dis` and line-table consumers produce
silently wrong output. The error names the missing facility.

## Consequences

- Programs that only import `dis`/`inspect` work; programs that disassemble fail clearly.
- An x2-native `dis` (over `x2 --dis` output) is future work.
- JIT and speed phases: quickening rewrites only the execution copy (`Code::words`); no
  Python-visible attribute reveals it, so no compatibility constraint applies to the copy.

## Alternatives rejected

- Emitting CPython bytecode alongside x2's: a second back end kept in sync forever.
- Exposing x2 words as `co_code`: CPython-format consumers would misdecode them silently.
- Leaving the attributes out: `AttributeError` from deep inside the standard library is less
  clear than the explicit error.

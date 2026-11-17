# 0036 — `code.replace` keeps the register frame layout

## Context

`types.coroutine` (and through it `asyncio`, `pdb`, `doctest`, `unittest`) calls
`co.replace(co_flags=co.co_flags | 0x100)`; `modulefinder` replaces `co_consts` and
`co_filename`; `copy.replace(code, ...)` calls `code.__replace__`. CPython's `replace` builds a
new code object from its CPython bytecode and tables, and accepts almost any combination
(it validates only counts it can check). x2 code objects carry register bytecode whose
instructions index the constant block, the names tuple, frame slots and inline-cache sites
directly (ADR 0011: there is no CPython bytecode to rebuild from).

## Decision

`code.replace(**kwargs)` and `code.__replace__` return a fresh code object that runs:
the canonical words are copied, the execution copy is rebuilt from them, inline-cache sites and
hot counters start cold, and the slot-name, cell, exception, live-top, position and loop tables
are copied (`vm::code::replace`). Argument parsing and CPython's own checks
(`must be str/tuple/bytes`, `cannot be interpreted as an integer`, `C int` overflow,
`co_firstlineno must be a positive integer`, `co_varnames is too small`,
`co_nlocals != len(co_varnames)`, `non-string found in code slot`, unknown keywords,
positional arguments) give CPython's messages. Replaced:

- `co_name`, `co_qualname`, `co_filename`, `co_firstlineno`;
- `co_flags`, except the bits that change the frame layout or the call protocol
  (`OPTIMIZED`, `NEWLOCALS`, `VARARGS`, `VARKEYWORDS`, `GENERATOR`, `COROUTINE`,
  `ASYNC_GENERATOR`): changing one raises `ValueError: code.replace(): x2 cannot change the
  co_flags bits 0x… of an existing code object`;
- `co_consts` of the same length, where a nested code object stays a code object with as
  many free variables and a keyword-name or template-strings tuple stays a tuple of as many
  `str` (the runtime reads those structurally); any other length raises `ValueError`;
- `co_names`, `co_varnames`, `co_freevars`, `co_cellvars` renamed in place (same lengths);
  renaming a `co_names` entry renames the attribute, global and name references that use it;
- `co_argcount`, `co_posonlyargcount`, `co_kwonlyargcount`, `co_nlocals` only with their
  current values (CPython's checks run first); `co_stacksize` is accepted and ignored (x2
  frames are sized by the compiler).

`co_code` is accepted when it is the opaque bytecode this code object hands out (ADR 0011),
other bytecode raises ADR 0011's `NotImplementedError`; `co_linetable` and
`co_exceptiontable` are accepted when empty (what compiled code reports), others raise
`NotImplementedError: co_linetable: CPython line and exception tables are not available for
x2 code objects`. `types.CodeType(...)` runs CPython's argument checks, then builds a
stand-in for empty or all-zero bytecode, applies the fields as this `replace` does to the code
object that recently handed out opaque bytecode, and otherwise raises ADR 0011's
`NotImplementedError`.

## Evidence

Every stdlib caller found (`types.coroutine`, `modulefinder`) stays inside these limits.
Changing the layout bits or the counts would need a recompilation from source, which the
code object no longer has.

## Consequences

- `asyncio`, `doctest`, `pdb`, `unittest` import and run.
- Bytecode-rewriting libraries (`bytecode`, coverage tools that patch `co_code`) fail with a
  clear error instead of producing a code object that misbehaves.
- Code objects compare by fields as in CPython (`co.replace() == co` is `True`); see
  `docs/builtin-attribute-gaps.md` for what stands in for the bytecode and tables.

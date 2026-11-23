# 0011 — Code objects expose no CPython bytecode

> Amended by ADR 0094: `_varname_from_oparg`, the `co_lines()` unit (two bytes per word) and `dis`/`modulefinder` on x2 code. Amended by ADR 0181: `_x2.cpython_code` twins report CPython bytecode and round-trip their fields in-process.

## Context

x2 executes its own register bytecode (PLAN.md §2.6). CPython code objects expose
`co_code`, `_co_code_adaptive` and `co_lnotab`, and the standard library's `dis`, `inspect` and
some third-party code read them. Producing CPython bytecode would mean a second compiler
back end whose output is never executed.

## Decision

`co_code` and `_co_code_adaptive` of compiled code return x2's **opaque bytecode**: every
payload byte is the argument of a CPython `NOP` unit (opcode 25 in 3.15), and the payload is
`b"x2\x01"`, the canonical x2 code words (little-endian, never quickened) and a 64-bit
FNV-1a digest of the frame layout, cells and exception table. Two code objects have equal
`co_code` exactly when they execute the same instructions the same way, so identity checks
on bytecode work as on CPython (hypothesis's `is_identity_function` and lambda keys compare
`co_code`; its peephole normaliser sees only `NOP`s and leaves the bytes alone). A CPython
decoder reads only `NOP`s from it: no jumps, imports or stores.

Compiled code's `co_linetable` uses CPython's location format with full-location and
no-location entries. It describes the positions shown by `co_positions()`, including
inherited positions for positionless jumps, with one unit per x2 code word rather than
per opaque `NOP`. `tb_lasti // 2` and `f_lasti // 2` index these positions, and `co_lines()`
reports the same starting lines in two-byte ranges. `co_exceptiontable` is `b""` because
x2's exception handlers follow its own execution model; `co_lnotab` is gone in CPython
3.15. The native `_opcode` module describes CPython 3.15.2's opcode tables truthfully.
The stdlib `dis` presents x2's actual instructions in CPython's vocabulary (ADR 0094).

Bytecode round trips:
- `code.replace(co_code=c.co_code, co_linetable=c.co_linetable)` accepts the bytes this code
  object hands out. Empty line and exception tables still change nothing for compiled code.
  Other bytecode or tables raise `NotImplementedError`.
- `types.CodeType(...)` whose `co_code` is opaque bytecode one of the 64 code objects whose
  `co_code` was read most recently handed out builds that code object with the given fields,
  exactly as `replace` would (the `types.CodeType(*[getattr(c, name) for name in ...])` idiom).
  The registry holds those 64 code objects strongly, oldest dropped first.
- Twins have a separate bounded registry (ADR 0181). Neither registry travels across
  processes. Serializers sending x2 code by value should use `marshal` (ADR 0079), not
  treat `co_code` as a self-contained executable payload.

## Evidence

Returning an empty `co_code` would make every function's bytecode equal. Exposing raw x2
words would let CPython decoders misread jumps and imports. `NOP` units carrying the words
keep equality exact and decode to nothing; `dis` names the missing facility.

## Consequences

- `types.CodeType(...)` with **empty or all-zero** bytecode (Cython's limited-API code
  objects pass zeroed `CACHE` words sized to their line table; and the C API's `PyCode_NewEmpty`/
  `PyUnstable_Code_New*`) builds a stand-in (`vm::code::new_stand_in`): CPython's argument
  checks, then a compiled `def` with the requested parameters whose body raises
  `SystemError`; its attributes report the given fields, `co_lines()`/`co_positions()`
  decode the given line table over the given bytecode as CPython does (nothing for empty
  bytecode; ADR 0181), and frames and tracebacks made for it show `co_firstlineno`.
  `PyCode_NewEmpty` gives CPython's bytecode (`RESUME`, a cache unit,
  `LOAD_COMMON_CONSTANT AssertionError`, `RAISE_VARARGS 1`) and one-entry line table, so the
  `traceback` module finds positions for frames C helpers make with it (numba's
  `traceback_add`). The stand-in exposes its original location and exception bytes without
  re-encoding them. Cython creates every function's code object this way. Other foreign
  bytecode keeps the `NotImplementedError`. `code.replace(co_firstlineno=N)` moves every
  position by the change, as CPython's relative line table does (Cython's traceback frames
  rely on it).
- Programs that only import `dis`/`inspect` work; programs that disassemble fail clearly.
- `modulefinder`'s bytecode scan finds no imports in x2 code (it reads only `NOP`s).
- An x2-native `dis` is ADR 0031 (`_x2.dis`) and ADR 0081 (stdlib `dis` prints it).
- JIT and speed phases: quickening rewrites only the execution copy (`Code::words`); no
  Python-visible attribute reveals it, so no compatibility constraint applies to the copy.

## Alternatives rejected

- Emitting CPython bytecode alongside x2's: a second back end kept in sync forever.
- Exposing raw x2 words as `co_code`: CPython-format consumers would misdecode them silently.
- Raising from `co_code` (this ADR's first decision): every library that compares bytecode for
  identity (hypothesis) failed.
- A weak registry for the `types.CodeType` round trip: the weak-reference type lives in the
  builtins crate; a bounded strong registry is simpler and the idiom reads `co_code` right
  before building.
- Leaving the attributes out: `AttributeError` from deep inside the standard library is less
  clear than the explicit error.

# 0011 — Code objects expose no CPython bytecode

> Amended: ordinary x2 code uses the self-contained `x2w\x02` field protocol instead of
> the `x2\x01` digest and 64-entry registry. ADR 0094 added `_varname_from_oparg`, the
> two-byte `co_lines()` unit and `dis`/`modulefinder` support. ADR 0181 adds CPython twins.

## Context

x2 executes its own register bytecode (`docs/contracts/bytecode.md`). CPython code objects expose
`co_code`, `_co_code_adaptive` and `co_lnotab`, and the standard library's `dis`, `inspect` and
some third-party code read them. Producing CPython bytecode would mean a second compiler
back end whose output is never executed.

## Decision

`co_code` and `_co_code_adaptive` of compiled code return x2's **opaque bytecode**: every
payload byte is the argument of a CPython `NOP` unit (opcode 25 in 3.15). A CPython decoder
sees only `NOP`s, not jumps, imports or stores. Equality compares canonical instructions
and the shape of their execution tables, not the spellings of names or public constant
values. `lambda x: x` has the same `co_code` as `lambda y: y`, and `lambda x: x + 1` as
`lambda y: y + 2`. Referencing two distinct attribute or global names gives a different
site layout from referencing the same name twice. Code-object equality also compares the
public fields, including class-pattern keyword tuples exposed in `co_consts`.

### Wire format

After removing the NOP opcode bytes, the payload is, in order (integers are little-endian
`u32` unless noted, and tables have a `u32` entry count before the entries):

1. `b"x2w\x02"`, `compiler::cache::magic()` (`u64`), then the table of canonical `Ins`
   words, never quickened, then (since `x2w\x05`) the membership regions of
   [ADR 0230](0230-dis-presents-lowered-membership.md), four words each. `dis.findlabels`
   reads this prefix.
2. Positional, positional-only and keyword-only argument counts, execution-layout flags,
   internal fixed-slot count, frame size, docstring K index, parameter base and namespace
   slot (`0xffffffff` for an absent docstring or namespace).
3. The direct name-operand map (`N` index to `co_names` position, `0xffffffff` for a
   hole), the fixed-slot map (a `co_varnames` position, a `co_cellvars` position with its
   high bit set, or `0xffffffff` for a hidden slot), and the cell descriptors (`u8`
   source tag: slot = 0, closure = 1, lazy slot = 2, captured value = 3; then source index and public cell
   or free-variable position).
4. Attribute and global site tables (each name a `co_names` position; `0xffffffff`
   denotes an unused attribute site or a global `LOAD_BUILD_CLASS` site, `0xfffffffe`
   an unused global site); then call sites (keyword tuple's K index or `0xffffffff`),
   the subscript site count, and iterator sites (`u8`: for = 0, async for = 1,
   yield from = 2).
5. Exception entries (start word, exclusive end word, handler word, exception register).
6. K layout, one tagged descriptor per slot. Tag `0` takes the next `co_consts` value.
   Tag `1` is a private function spec (`u8` input flags, base, closure count). Tag `2`
   is a private dict shape (table of key K indices). Tag `3` is a class pattern
   (positional count and keyword count, taking the public keyword tuple).
   Tags `4` and `5` are template-string and call-keyword tuples (their length, taking
   the public tuple). Tag `6` is a private intrinsic (`u8` intrinsic ID).

The payload contains no Python names or public constant values. The constructor obtains
positions from `co_linetable` and derives loop targets and live tops from the verified
code, rather than receiving another copy of those tables.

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
- `types.CodeType(...)` reconstructs executable x2 code from the opaque payload and the
  other fields, including in a fresh process with matching build magic. It checks the
  format, build magic, field consistency and structurally read constants, and runs
  `compiler::verify` including live tops before allocating the execution block. This lets
  field-based serializers such as cloudpickle send functions by value, even when an
  ordinary `co_consts` entry cannot be marshalled. The constructor rejects malformed,
  truncated and other-build payloads, but verification is not a security boundary against
  well-formed hostile instruction streams, as with CPython's `CodeType` and pickle.
  This is not a stable cross-build bytecode format.
- Twins report actual CPython instructions and still have a separate bounded registry for
  in-process copies (ADR 0181). Their cross-process path remains `marshal` (ADR 0079).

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
- CPython-format decoders cannot inspect ordinary x2 instructions. `_x2.dis` (ADR 0031)
  and the stdlib `dis` and `modulefinder` integrations (ADR 0094) use the actual x2 words.
- JIT and speed phases: quickening rewrites only the execution copy (`Code::words`); no
  Python-visible attribute reveals it, so no compatibility constraint applies to the copy.

## Alternatives rejected

- Emitting CPython bytecode alongside x2's: a second back end kept in sync forever.
- Exposing raw x2 words as `co_code`: CPython-format consumers would misdecode them silently.
- Raising from `co_code` (this ADR's first decision): every library that compares bytecode for
  identity (hypothesis) failed.
- A process-local registry for ordinary `types.CodeType` round trips: it cannot reconstruct
  functions in another interpreter or after the original object is evicted.
- Leaving the attributes out: `AttributeError` from deep inside the standard library is less
  clear than the explicit error.

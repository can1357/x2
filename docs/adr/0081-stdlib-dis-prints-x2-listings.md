# 0081 — The stdlib `dis` prints x2 listings

> Superseded by ADR 0094: `dis.dis` prints the CPython-vocabulary view of x2 code; `_x2.dis` keeps the register listing.

## Context

ADR 0011 keeps CPython bytecode off x2 code objects; ADR 0031 added `_x2.dis` and kept the
unmodified stdlib `dis.dis(f)` failing with `NotImplementedError` (raised by
`code._varname_from_oparg`), rejecting a patch of `dis` at import because it covered one entry
point only and hid the difference. Users still reach for `dis.dis`, `dis.distb`, `python -c
"import dis; dis.dis(...)"` and `dis.Bytecode(f).dis()`; a listing of what x2 actually executes
is more useful than an error, and every printing entry point of `dis` funnels through two
functions.

## Decision

- After the native source loader executes the pinned stdlib's `dis.py` (`loader_exec_module`
  in `crates/vm/src/import.rs`, matched by path), it calls `_x2._install_dis(module)`.
- `_install_dis` replaces `dis.disassemble` with a native that prints the `_x2.dis` listing
  (the `x2 --dump=bc` format) of that one code object, and `dis.Bytecode.dis` with a
  `functools.partialmethod` returning the same listing for `self.codeobj`. Everything else
  in `dis` is CPython's code: `dis.dis` (functions, methods, generators, classes, modules,
  source strings, `depth`), `distb`, `disco` and `_disassemble_recursive`, whose recursion
  prints CPython's `Disassembly of <code object …>:` headers between nested listings.
  `adaptive=True` shows the quickened forms as `_x2.dis(adaptive=True)` does; `lasti`,
  `show_caches`, `show_offsets` and `show_positions` are accepted and do not change the
  listing (x2 instructions have no CPython offsets or caches).
- `dis.get_instructions`, iterating a `dis.Bytecode` and `dis.findlabels` on x2 bytecode keep
  ADR 0011's behaviour: `Instruction` objects describe CPython opcodes, which x2 code does not
  contain, so `_varname_from_oparg` still raises `NotImplementedError`.
- `dis.show_code`/`dis.code_info` were never affected (they read code attributes only).

## Evidence

CPython 3.15.2's `dis.dis`, `distb`, `disco` and `_disassemble_recursive` all print through
`disassemble`; `Bytecode.dis` is the only other printer. Both read `co._varname_from_oparg`
before decoding, which is why the unmodified module failed before printing anything.

## Consequences

- `dis.dis(f)` output on x2 is the x2 register listing, never CPython opcode text; programs
  that parse `dis` output cannot work on x2 in any case.
- `x2 -m dis file.py` prints x2 listings too: `runpy` would execute a fresh copy of `dis.py`
  as `__main__`, bypassing the loader hook, so the launcher (`crates/vm/src/program.rs`)
  imports the patched `dis` and calls its `main()` after setting what `runpy` sets
  (`sys.argv[0]`, `__main__.__spec__`/`__file__`, so `argparse` prints `x2 -m dis`). A
  `dis` that shadows the stdlib's runs through `runpy` as usual.
- Importing `dis` imports `functools` and `_x2`.
- Supersedes ADR 0031's "the stdlib `dis` stays unmodified" bullet; `_x2.dis` is unchanged.

## Alternatives rejected

- A built-in `dis` module wrapping the stdlib file: shows in `sys.builtin_module_names` and
  changes `dis.__spec__`.
- Translating x2 bytecode into CPython-shaped `co_code` (ADR 0031 (b1)).
- Synthesising `Instruction` objects from x2 instructions: their `opcode`/`opname` fields
  would name CPython opcodes that do not exist in x2 code, or x2 names `dis.opmap` lacks.

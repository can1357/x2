# 0181 — CPython bytecode twins for code that foreign tools read

> Amends ADR 0011: code objects still hand out x2's opaque bytecode; a twin made on request
> reports CPython's. Amended to cover field and marshal round trips (ADR 0079) and name-only
> replacements.
> Amended for ADR 0011's self-contained ordinary `co_code`: only twins use the local
> registry, and a field round trip may supply a different `co_filename`.

## Context

numba compiles Python functions by reading their CPython bytecode, not by running it
(`docs/design/numba.md`). Its front end decodes `co_code`, reads the exception table
through `dis`, simulates CPython's stack machine, and pattern-matches the exact instruction
shapes CPython 3.13–3.15 emit: comprehensions, `for` loops, calls, `with` blocks. It also
expects `co_consts`, `co_names`, `co_varnames`, `co_cellvars` and `co_freevars` to line up
with the instruction arguments. x2's code objects carry register bytecode, and `co_code`
is opaque (ADR 0011), so to numba every function is empty.

The instruction shapes are where approximation fails. CPython's output depends on its
whole back half: code generation, then the control-flow-graph optimiser (constant folding,
jump threading, superinstructions, `LOAD_FAST_BORROW`, `NOT_TAKEN`, cold-block placement,
line propagation), then the assembler. A "CPython-like" emitter would differ in ways numba's
matchers do not tolerate, and nothing would say where. A port can be checked against
CPython byte for byte.

## Decision

1. **Emitter.** `compiler::cpython` compiles one function-like scope of x2's AST, using
   x2's symbol table (which mirrors `symtable.c`), into the code object CPython 3.15.2
   builds for the same source. It is a stage-by-stage port of CPython's code generator
   over x2's AST (`codegen.c`, plus the code-unit parts of `compile.c`) and of its
   optimiser and assembler (`flowgraph.c`, `assemble.c`, `instruction_sequence.c`, all in
   full). The opcode tables come from CPython's generated headers
   (`tools/gen_cpython_opcodes.py`). The native `_opcode` module reads the same tables.
   - **Constant folding.** The ported size checks run in Rust; the operation itself goes
     through `cpython::Fold`. The runtime implements `Fold` with Python's own arithmetic,
     so folded constants are the values CPython folds.
   - **Unsupported constructs.** Constructs the port does not cover fail with
     `EmitError::Unsupported`; nothing is approximated.
   - **Separate from x2's compiler.** The emitter is not part of x2's own compilation.
     Its sources do not feed the bytecode-cache magic (`crates/compiler/build.rs`).
2. **Verification.** `crates/compiler/tests/cpython_emit.rs` emits every function of the
   corpus `crates/compiler/tests/cpython/*.py` and compares, field by field, with goldens
   CPython 3.15.2 writes (`tools/cpython_emit_golden.py write`). Mismatches are failures.
   `tools/cpython_emit_golden.py diff` shows both disassemblies.
3. **Twins.** `_x2.cpython_code(code)` returns a twin of a function's code object.
   - **What a twin runs.** It is a copy of `code`, as `code.replace()` makes, so it runs
     x2's instructions and can be assigned to `__code__`.
   - **What it reports.** Its attributes are the emitted CPython code object: `co_code`,
     `_co_code_adaptive`, `co_consts`, `co_names`, `co_varnames`, `co_cellvars`,
     `co_freevars`, `co_nlocals`, `co_stacksize`, `co_linetable`, `co_exceptiontable`,
     `co_lines()` and `co_positions()` (decoded from the CPython line table), and
     `_varname_from_oparg`.
   - **Nested code objects.** These are in `co_consts` and are twins of the nested x2 code
     objects.
   - **Caching.** The twin is cached on the original: every call returns the same twin,
     and a twin's twin is itself.
   - **Storage.** A twin keeps its fields the way a stand-in does (ADR 0011: the
     `types.CodeType` fields in constructor order), followed by the original code object,
     which marks it as a twin. Field-based equality, hashing and `dis` routing to CPython's
     decoders are shared with stand-ins.
   - **Field round trips.** Reading a twin's `co_code` registers the twin in a separate
     per-interpreter registry of the 64 most recently read twins. `types.CodeType(...)`
     matches the reported fields except `co_filename` and copies the matched twin with
     its native body and the requested filename. Raw CPython bytecode is still not
     executable on its own and does not use the ordinary x2 field protocol.
   - **Marshal round trips.** `marshal` writes the reported fields and the original code
     object. It validates and reloads the native body without needing source, an emitter
     run, or the in-process registry (ADR 0079).
4. **Source.** The twin is compiled from what the code was compiled from.
   - **Files.** Code read from a file is recompiled from `co_filename`, decoded as the
     importer decodes it, with the options of the running interpreter.
   - **Main program text.** The `-c` command and stdin program always keep their decoded text.
   - **Strings and AST objects.** Once a consumer calls `_x2.keep_compiled_sources()`,
     `compile()`, `exec()` and `eval()` keep their input with the code. Text is kept with
     its mode and options; an AST object is kept as its converted arena and symbol table.
     Every code object of the compilation shares the record (`vm::code::retain`), and
     nested code objects receive it as they load. Before that call these dynamic
     compilations do not keep their inputs.
   - **Freshness check.** When emitting, the recompiled unit for the function must equal
     its native source code object (`code::to_unit`, with frozenset items compared as sets).
   - **Name-only replacements.** `code.replace(co_names=...)` retains the original native
     code as its verified source. It can reuse that source's CPython twin and substitute the
     changed names by their original spelling, not by their index: the two compilers need
     not order their name tables alike. The native and CPython instruction streams are
     left intact, and only their operands' name-table entries change.
   - **Explicit failure.** On a cache miss a file edited since import, a code object
     changed beyond name substitutions, or string or AST code compiled before sources were
     kept fails with an explicit error. numba is never handed bytecode for different code.
   - **Missing nested code.** A code object CPython makes and x2 does not (a class's
     `__annotate__`) is twinned over a stand-in.
5. **numba.** The wheel index's numba patch hands `FunctionIdentity.from_function`
   `_x2.cpython_code(...)` under x2, and calls `_x2.keep_compiled_sources()` when numba is
   imported. Its vendored cloudpickle uses `marshal` for x2 code objects, including
   twins, so dispatcher and lifted IR pickles can be loaded in another process or after
   the field cache has been evicted. CPython keeps the stock cloudpickle reducer.

## Consequences

- Code objects keep ADR 0011's behaviour; only twins report CPython bytecode. Tracebacks,
  `f_lasti`, `sys.monitoring` offsets and `dis` of ordinary code are unchanged.
- **Running a twin.** A frame running a twin reports x2 offsets in `f_lasti` and
  `tb_lasti`, while the twin's `co_positions()` describe CPython bytecode, so a traceback
  through a twin gets its line from x2's positions but may misplace the carets. numba
  never runs twins. Mapping x2 offsets to the CPython instruction with the same position is
  open.
- **Replacing a twin.** An unchanged `twin.replace()` retains the native body and reported
  fields without consulting the registry. Arbitrary edits to the reported bytecode are
  not executable; the normal `types.CodeType` restrictions still apply.
- **Memory once sources are kept.** After `_x2.keep_compiled_sources()`, each string
  compilation keeps its text and each AST compilation its arena, for as long as its code
  objects live. This is about what CPython keeps as bytecode.
- **Cost.** The first twin of a function reads, parses and compiles its file, then emits.
  Later calls return the cached twin.
- **Maintenance.** The emitter follows x2's CPython pin. A new pin regenerates
  `opcode.rs` and the goldens, and the corpus shows what changed.

## Alternatives rejected

- **CPython bytecode for every code object.** `f_lasti`, `tb_lasti`, `co_positions()` and
  monitoring offsets would all have to move to CPython offsets, for every function, before
  the emitter covered every construct.
- **Switching an existing code object's attributes in place.** Others may already have read
  the old values, and the user's own function would get traceback positions for bytecode it
  does not run.
- **An approximate emitter (no optimiser port).** Its shapes would drift from CPython's
  where numba matches them, and no test could say where.
- **Patching numba's front end to read x2's bytecode, or synthesising stack bytecode from
  x2's register words.** Both lose CPython's shapes and fork numba (`docs/design/numba.md`).
- **Re-parsing without a freshness check.** That would silently compile stale source.

## Evidence

- `cargo test -p compiler --test cpython_emit`: the corpus results are recorded in
  `docs/design/numba.md` stage by stage.

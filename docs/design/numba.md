# numba on x2: scope and progress

numba 0.68.1 does not run on x2. This note sizes what would make it run, so the work can be
decided. Sources studied: the numba 0.68.1 sdist and CPython 3.15.2's compiler sources.

## Why it cannot run today

numba never executes `co_code`, but it reads it:
- **Decoding:** `dis._unpack_opargs` turns `co_code` into instructions (`numba/core/bytecode.py:162-207`).
- **Simulation:** `numba/core/byteflow.py` runs CPython's stack machine symbolically to build numba's own IR (`interpreter.py`, more than 50 opcode handlers).
- **Other code-object fields:** `co_exceptiontable` (through `dis.Bytecode.exception_entries`), the line table, and `co_consts`, `co_names`, `co_varnames`, `co_cellvars`, `co_freevars`, which must line up with the opcode arguments.
- **Instruction shapes:** it expects the shapes CPython 3.13–3.15 emit, not just any valid stack program. One example is the `BUILD_LIST/SWAP/FOR_ITER/END_FOR/SWAP` comprehension pattern in `bytecode.py:429-640`. It tolerates some aliases (`LOAD_FAST_BORROW*`, `NOT_TAKEN`) and computes stack effects itself.

x2's code objects carry no CPython bytecode (ADR 0011). `co_code` is an opaque blob encoded as `NOP`s, so numba sees an empty program. x2's `dis` patch (ADR 0094) only patches listing; it doesn't touch `_unpack_opargs`, and its view drops the register operands, so it cannot stand in for `co_code`.

After bytecode, numba also needs:
1. **The monitoring C API.** `PyMonitoring_EnterScope`, `PyMonitoring_ExitScope` and `_PyMonitoring_Fire*`, used by `_dispatcher.cpp`'s 3.13+ path. Done (stage 0): `crates/capi/src/monitoring.rs`, ADR 0180. These were the only C API symbols numba's extensions import that x2 did not export.
2. **`_PySet_NextEntry` through `internal/pycore_setobject.h`** (`_typeof.cpp`). x2 exports the function but ships no `internal/` headers. Done (stage 0): `tools/wheels/patches/numba-0.68.1.patch` declares the prototype under `X2_CAPI`.
3. **The cached unicode hash.** `_helperlib.c` reads `PyASCIIObject.hash` directly; under x2's headers it must use `_PyX2_UnicodeCachedHash`. Done (stage 0): the same patch.
4. **Every C API symbol numba's generated LLVM code calls**, exported and resolvable by llvmlite. Reference counting goes through `Py_IncRef`/`Py_DecRef` calls, never through inline `ob_refcnt` writes, so x2's object heads suffice.
5. **numpy's C ABI and numba's NRT array model.** numpy already builds and runs on x2.

## Options

| Option | Size | Verdict |
|---|---|---|
| (a) A CPython 3.15 stack-bytecode emitter in x2's compiler, run lazily for the functions numba compiles (and their nested scopes). It reuses x2's AST and symbol table. | A few thousand lines of Rust | Recommended |
| (b) Port CPython's compiler (`codegen.c` 6,688 lines, `flowgraph.c` 4,250, `assemble.c` 804, `compile.c` 1,808, `instruction_sequence.c` 490, constant folding 996) | 12–18k lines of Rust | Byte-identical output, but a permanent second backend that has to track every CPython release (ADR 0011 rejected this) |
| (c) An existing pure-Python AST → CPython bytecode compiler | none exists for 3.13+ | `bytecode` only assembles, `python-compiler` targets Python 2, `xdis` only disassembles |
| (d) Patch numba's front end (`byteflow.py` 2,473 lines, `interpreter.py` 3,646 lines) to read x2 bytecode | medium | A deep fork tied to numba's version; rejected |

The main risk of (a) is that the coverage numba's pattern matchers demand grows toward CPython's full optimiser output. The mitigation is to test the emitter against numba's own `ByteCode` and `Flow` from the first stage, and to fail explicitly on constructs numba does not support.

## Staged plan for (a)

| Stage | Work | Effort |
|---|---|---|
| 0 | Build numba's C extensions against x2's headers; list the exact compile/link failures and the patch set. | days |
| 1 | Emitter MVP: functions, names, attributes, subscripts, calls, arithmetic, comparisons, bool ops, `if`/`while`/`for`, `return`. Validated by numba's `ByteCode` + `Flow`. | 1–2 months |
| 2 | The rest of the front end: exception table, line table and positions, comprehensions, generators, closures, `with`, `raise`. Code objects with emitted bytecode use CPython's `dis` decoders. | 1–2 months |
| 3 | Monitoring C API, the set and unicode patches; `import numba` and `@njit` dispatch work. | 2–4 weeks |
| 4 | Symbol export for generated code, `numba_*`/`NRT_*` wiring, refcount checks. | 2–4 weeks |
| 5 | numpy/NRT array model, `_typeof` fast paths, numba's test tiers. | 1–3 months |

Total: roughly 4–9 engineering months. PyPy and GraalPy do not support numba either.

## Decision and progress (Nov 23)

Option (a) was taken (ADR 0181). The optimiser and assembler are ported in full rather than
approximated, so the output is checked byte for byte against CPython instead of against
numba's tolerance. The code generator is ported over x2's AST and symbol table.

- **Stage 0, done.** The numba wheel patch (`tools/wheels/patches/numba-0.68.1.patch`)
  covers the set header and the unicode hash, plus the `_x2.cpython_code` hook in
  `FunctionIdentity.from_function`. The monitoring C API is ADR 0180, and `_Py_HashSecret`
  is exported. `import numba` works.
- **Stages 1 and 2, emitter.** `crates/compiler/src/cpython/` contains:
  - `codegen/`, a port of `codegen.c` and `compile.c` for function scopes. It covers every
    statement and expression a function body can hold: comprehensions (PEP 709), closures,
    generators, `async`, `try`/`try*`/`with`, classes, `match`, PEP 695 generics, and
    `from __future__ import annotations` (via a port of `ast_unparse.c`).
  - `flowgraph.rs`, `assemble.rs` and `linetable.rs` (encoder and decoder), ported in full.
  - `opcode.rs`, generated from CPython's headers. `_opcode` reads the same tables.

  Twins (`vm::code::cpython_code`) recompile the function's file and check it against the
  live code. They fold constants with the runtime's arithmetic.
- **Verification.**
  - `cargo test -p compiler --test cpython_emit`: 22 corpus files, every code object
    byte-identical to CPython 3.15.2.
  - `x2 tools/cpython_emit_golden.py twins`: the same corpus through the runtime.
  - `tools/cpython_emit_golden.py sweep`: every root function is twinned and compared with
    CPython. numba 0.68.1's sources match on 18,991 of 18,991 functions; the full stdlib,
    `test/` included, on 60,895 of 60,895.
  - The numba wheel in x2's index builds, and its smoke test (`@njit` over a NumPy array,
    `@vectorize`) prints what CPython prints.
- **numba's suite (Nov 23).** Of 20 test modules, 13 give the same results as CPython,
  about 5,600 tests among them. The open failures are listed in `TODO.md` §1 (numba): reflected-list
  unboxing, cross-process dispatcher pickling, `frombuffer`, jitclass, withlifting and
  parfors workers.
- **Open.**
  - Code numba builds with `exec()`/`compile()` is twinned from kept sources
    (`_x2.keep_compiled_sources()`).
  - Generated code embeds object addresses that numba takes from `id()`. x2's `id()` is
    not the C API address, so the wheel patch has `numba.core.utils.object_address` ask
    ctypes for the `PyObject *` instead.
  - Array expressions, `literal_unroll`, jitclass and `parallel=True` with `prange` print
    what CPython prints.
  - `f_lasti` of frames running a twin is not mapped.
  - The rest is stages 4 and 5 below.

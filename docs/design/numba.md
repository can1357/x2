# numba on x2: scope and progress

numba 0.68.1 runs on x2 using CPython bytecode twins (ADR 0181). This note records the
design choices and remaining differences against CPython 3.15.2.

## Why ordinary x2 code objects are not enough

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
- **Initial suite comparison (Nov 23).** Of 20 test modules, 13 gave the same results as
  CPython, about 5,600 tests among them. Remaining work is listed in `TODO.md` §1 (numba).
- Code numba builds with `exec()`/`compile()` is twinned from kept sources
  (`_x2.keep_compiled_sources()`). The command-line program (`-c` or stdin) retains its
  text from the start, so a numba import in that program need not have run at compile time.
- Generated code embeds object addresses that numba takes from `id()`. x2's `id()` is
  not the C API address, so the wheel patch has `numba.core.utils.object_address` ask
  ctypes for the `PyObject *` instead.
- Array expressions, `literal_unroll`, jitclass and `parallel=True` with `prange` print
  what CPython prints. `f_lasti` of frames running a twin is not mapped.

## NRT lifetimes

The box and `MemInfo` counts are numba's native counts; `sys.getrefcount` reports Python
object references, not those counts. C references are still counted on x2. However, a C
object bound to a Python value waits for tracing GC once its C count reaches zero. The
collector runs its `tp_dealloc`, which may then release the NRT owner or trigger another
Python finalizer ([C API contract §5](../contracts/capi.md#5-crossings)). x2 cannot promise
that a Python `del`, an unused expression result or a vanished temporary ends the
lifetime immediately without accounting for Python references. No numba test is disabled.

The following tests pass unchanged on CPython 3.15.2. Each passed on x2 in an
experimental copy with only `gc.collect()` added at the disposal points below, leaving
the assertions and leak counters in place:

| numba test | Original x2 observation and collection point |
|---|---|
| `test_jitclasses.TestJitClass.test_deferred_type` | `second.next.data` produces a temporary jitclass `Box`. `first_meminfo.refcount` stays 4 instead of 3 until `box_dealloc` releases the temporary's NRT reference. Collect after the expression, before the final ownership count (after more temporary boxes), and after deleting `second` and its wrapper. |
| `test_jitclasses.TestJitClass.test_jitclass_usage_from_python` | After `del other, other_meminfo`, the duplicate `Box` and `MemInfo` still own two NRT references (4 instead of 2). Collect before the ownership assertion. |
| `test_array_methods.TestArrayMethods.test_array_view` | After `del got`, the ndarray's base `MemInfo` still owns a native allocation (1 allocated, 0 freed). Collect before `memory_leak_teardown()` in `check()`. |
| `test_nrt.TestNrtMemInfo.test_meminfo_refct_1`, `test_meminfo_refct_2`, `test_fake_memoryview` | `Dummy.alive` is still 1 after dropping the `MemInfo` or the memoryview pinning it. `MemInfo_dealloc` releases NRT's C reference to `Dummy`; `Dummy.__del__` also waits for collection. Collect before the final `Dummy.alive == 0` assertion. |
| `test_nrt_refct.TestNrtRefCt.test_invalid_computation_of_lifetime` | 2 allocations, 1 free. The ignored ndarray return still owns its `MemInfo`. Collect after the call and before taking the second NRT stats snapshot. |

Other failures required implementation fixes:

- **`test_np_frombuffer`, `test_np_frombuffer_dtype`, `test_np_frombuffer_dtype_str`.**
  `PyObject_GetBuffer` owns `view.obj`; numba's `NRT_adapt_buffer_from_python` creates
  a `MemInfo` with an additional `Py_INCREF(view.obj)`, then `PyBuffer_Release` drops
  the export's reference. That one remaining C reference was invisible to
  `sys.getrefcount` (2 instead of the initial estimate plus 1), even after the tests'
  own collections. Its count now contributes to the estimate (ADR 0047). The retained
  reference is released by NRT's `pyobject_dtor` when the returned array and its
  `MemInfo` are collected.
- **`test_nrt_nested_gen_refct`.** The expected failure is numba's: the compiled
  nested generator leaves an extra native owner of its input ndarray. A standalone
  probe after `gc.collect()` reported CPython counts 3 and 4, and before the fix x2
  reported 2 and 2 even though its C mirrors had counts 0 and 1. The missing C count
  hid the bug and produced an unexpected success.
- **`test_nrt.TestNrtStatistics.test_stats_env_var_explicit_on`.** The test's `-c`
  subprocess compiles its program before the import of numba can enable source retention.
  The compiler now retains the decoded main program in that case and for stdin programs
  (ADR 0181).
- **`test_nrt.TestTracemalloc.test_snapshot`.** numba configures NRT to allocate with
  `PyMem_RawMalloc`. Before that allocator was traced on x2, the largest recorded
  line in the live-array snapshot was only 2,281 bytes rather than at least 1,000,000.
  RAW allocations on the tracing thread now appear in domain 0 (ADR 0024), and the
  first half of the test sees the native allocation on the right line. The test's other
  snapshot takes place immediately after discarding an array; it still saw 1,000,270 bytes
  instead of fewer than 10,000. Collecting in `release_memory()` before returning makes
  that assertion pass too.

Unmodified suite, same numba 0.68.1 on x2 and CPython 3.15.2 (215 tests, nine skipped);
all eight remaining x2 failures are the timing checks above:

| Module | Tests | x2 before | x2 after | CPython |
|---|---:|---|---|---|
| `test_jitclasses` | 55 | 2 failures | 2 failures | no failures |
| `test_array_methods` | 85 | 4 failures | 1 failure | no failures |
| `test_generators` | 45 | 1 unexpected success | 1 expected failure | 1 expected failure |
| `test_nrt` | 26 | 5 failures | 4 failures | no failures |
| `test_nrt_refct` | 4 | 1 failure | 1 failure | no failures |

## Code round trips

- `test_withlifting` matches CPython after the vendored cloudpickle started using x2's
  marshal format for code, including twins (ADR 0181).
- The same change fixes all three dispatcher spawn tests; the child has no handed-out
  bytecode registry from the parent. `TestDispatcher.test_serialization` still expects
  `Dispatcher._memo` (a `WeakValueDictionary`) to evict an entry immediately after its
  last strong reference is removed by `Dispatcher._recent.clear()`. The unmodified test
  fails at that assertion; inserting `gc.collect()` immediately after the clear makes
  the whole test pass. CPython deallocates at the last reference; tracing GC only clears
  the weak reference at collection. No numba test or x2 lifetime rule is changed.
- `test_parfors` uses two different mutations to exercise `prange`. A `co_names`-only
  substitution (all `range` references) now twins and compiles the replaced function.
  The selective helper writes a new `LOAD_GLOBAL` operand byte into CPython `co_code`.
  x2 does not execute CPython instructions, and the opaque x2 `co_code` layout holds
  different instructions and offsets; `code.replace()` cannot apply that mutation
  (ADR 0011). The two workers went from 56 errors to seven, all at that byte patch.
  As a check, deriving the selected `range` spans from the original CPython
  `LOAD_GLOBAL` instructions and recompiling the same source with only those names
  changed makes all 61 worker tests match CPython (three skips, no failures; the test
  assertions are unchanged). The adapter is not shipped: this is a limitation of
  the test's construction, not the `prange` API.
- **List typing.** numba interns bound methods with weak references. When it refines a
  receiver type, its copied bound method can survive until x2's tracing GC runs. A later
  lookup can reuse that copy, whose method template captured the old receiver; using it
  can omit an integer-to-float cast before native list storage. CPython usually frees the
  copy immediately, but explicitly retaining it reproduces the bug on CPython too. The
  wheel patch makes both bound-method template factories use the active template's
  receiver. No C API or collection semantics change.
- **Cache across x2 builds.** numba's on-disk cache (`cache=True`) pickles code objects in
  x2's marshal format, which belongs to one x2 build. The wheel patch adds x2's import
  magic (`importlib.util.MAGIC_NUMBER`, which follows the compiler) to the cache index
  version. An index written by another build is then stale and recompiled, instead of
  failing with `bad marshal data`.

## Suite status (Nov 23)

23 numba test modules, run on x2 and on CPython 3.15.2 with the same numba:
- 17 modules give the same results.
- 16 tests differ, all by design:
  - 9 expect an object to be freed at its last reference. They pass when a
    `gc.collect()` is added (§ NRT lifetimes, Code round trips).
  - 7 parfors worker cases patch CPython `co_code` bytes directly (ADR 0011).

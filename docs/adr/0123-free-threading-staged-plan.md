# 0123 — Free threading: a build variant in stages; the default build answers as CPython's GIL build and loads `abi3t`

## Context

TODO §1 (FT): x2 runs OS threads under one GIL per interpreter (ADR 0088); interpreters run in
parallel (ADR 0089). Quickening and inline caches rewrite `Code::words` in place, the collector
and the JIT assume one mutator at a time, `Py_GIL_DISABLED` headers are an `#error` (ADR 0055)
and ADR 0078 refused `abi3t` binaries by name. `-X gil=0` and `PYTHON_GIL=0` were silently
accepted, so x2 claimed a choice it does not offer. The user will not accept a slower
single-threaded interpreter by default.

## Decision

1. **Plan** (`docs/design/free-threading.md` §3–§5): parallel threads within one interpreter
   come as a **build variant** (cargo feature `free-threading`, ABI tag `x2-315t-<multiarch>`),
   like CPython's `t` build, never as a runtime mode of the default build, because their costs
   sit in Rust natives (container locks, publication order, atomic method cache) that no
   dispatch table can switch off. Stages: 1 per-thread thread blocks (also in the default
   build), 2 per-thread allocation and barrier buffers, 3 stop-the-world handshakes, 4 container
   locks, 5 thread-local code copies (CPython 3.14's thread-local bytecode), 6 JIT and baseline,
   7 types/method cache/interning, 8 free-threaded C API.
2. **The default build answers truthfully** (stage 0): `-X gil` and `PYTHON_GIL` behave as in
   CPython 3.15.2's default build (`1` accepted; `0` is `Fatal Python error: config_read_gil:
   Disabling the GIL is not supported by this build`; other values `PYTHON_GIL / -X gil must be
   "0" or "1"`; the variable after `PYTHONHASHSEED` and before `-X gil`, which comes before the
   other `-X` checks except `utf8`). `sys._is_gil_enabled()`, `sys.flags.gil`, `sysconfig` and
   the C API (`PyMutex_*` real locks; `PyCriticalSection*` empty, as CPython's default build;
   `Py_mod_gil` accepted, not recorded) already matched.
3. **`abi3t` binaries load** (amends ADR 0078 §1 and §7's reason): `EXTENSION_SUFFIXES` gains
   `.abi3t-<multiarch>.so` and `.abi3t.so` after the `abi3` suffixes, CPython's default-build
   order; such files are stable-ABI files (`Py_mod_abi` must declare `PyABIInfo_STABLE`).
   `.cpython-315t-*.so` stays refused before `dlopen`, its message naming free-threaded CPython.
4. **GIL hold time:** `os.urandom` and `FileIO.readall` fill their result in place with the GIL
   released (design §6.3).

## Evidence

- Oracle probes (3.15.2, macOS): the `-X gil`/`PYTHON_GIL` matrix and error precedence; `nm` of
  `libpython3.15.dylib` for the exported lock and critical-section symbols;
  `Python/critical_section.c`, `Python/initconfig.c` (`config_read_gil`),
  `Objects/moduleobject.c` (`md_requires_gil` only under `Py_GIL_DISABLED`).
- An `abi3t` PEP 793 module compiled with the oracle's headers gives the oracle's output on
  x2-w33 (`target/scratch/FreeThread/abi3t/`).
- C tests (`capi/tools/test.py`, x2-w41-linux, default/jit/gc-stress): `t_ft_locks` (a
  `PyMutex` held across a GIL release by four contending threads, the critical-section macros and
  functions, `Py_mod_gil`) and `abi3/t_stable_abi3t` give the oracle's output.
- Thread scaling on the build box (design §7): CPU-bound Python ×0.9–1.06 on four threads in both
  implementations; a four-interpreter pool ×3.5–4.0 on x2; `os.urandom` ×0.88 and file reads
  ×1.57 on x2 against CPython's ×3.97 and ×3.37 before this change.

## Consequences

Programs and build tools that probe for a free-threaded interpreter get the default build's
answers. `abi3t` wheels (cryptography 50's `cp315-abi3.abi3t`) can load once installers offer
them (`tools/build_pip_wheel.py` still offers `abi3` tags only). No free-threaded variant exists
yet; stage 1 is the next step.

# Architecture decision records

An ADR is written before a contract change lands. Deviations from the core design require an ADR, as do external crates outside the pre-approved list (a bigint crate behind x2's own `BigInt`, `unicode-ident`, `unicode-normalization`, `libc`, `memchr`, a shortest-round-trip float-digit crate) and the choice of the default interpreter driver.

## Numbering and format

Use `docs/adr/NNNN-title.md`, with a four-digit sequential number starting at `0001` and a descriptive hyphenated title.

```markdown
# NNNN — Title

## Context

The problem, constraints and relevant existing contract.

## Decision

The chosen change.

## Evidence

The oracle observations, measurements or other evidence supporting it.
```

## Index

| Number | Decision | Record |
|---|---|---|
| 0001 | Register-spill assembly for the conservative stack scan | [0001](0001-register-spill-asm-for-conservative-scan.md) |
| 0002 | Canonical front-end dumps instead of `ast.dump()` text | [0002](0002-canonical-front-end-dumps.md) |
| 0003 | Handler bodies take their operands as a parameter (`WIDE` reuses them) | [0003](0003-handler-bodies-take-operands.md) |
| 0004 | Native functions use the objects crate's `NativeFn` signature | [0004](0004-native-function-signature.md) |
| 0005 | Frame top is `BASE + max(framesize, nargs)`; 16-byte exception entries | [0005](0005-frame-top-and-exception-entries.md) |
| 0006 | `Thread.depth` counts Python frames at every frame push | [0006](0006-recursion-depth-counts-python-frames.md) |
| 0007 | Suspended generators are not closed at exit before the finalizer queue | [0007](0007-generators-not-finalized-at-exit.md) |
| 0008 | Native standard-library modules are lazily initialised Rust modules | [0008](0008-native-stdlib-modules-in-builtins.md) |
| 0009 | Weak references on a tracing collector | [0009](0009-weak-references-and-deferred-finalisation.md) |
| 0010 | One generic family for Rust-owned native objects | [0010](0010-generic-native-object-family.md) |
| 0011 | Code objects expose no CPython bytecode | [0011](0011-no-cpython-bytecode-on-code-objects.md) |
| 0012 | Scope of the `sys` module | [0012](0012-sys-module-scope.md) |
| 0013 | The `gc` module on a non-generational tracing collector | [0013](0013-gc-module-on-a-tracing-collector.md) |
| 0014 | The import system and the standard library | [0014](0014-import-system.md) |
| 0015 | No `parking_lot` rule for mutexes | [0015](0015-mutex-lint-removed.md) |
| 0016 | Use xutf for text scanning | [0016](0016-xutf-scanners.md) |
| 0017 | Quickened forms outside the `0xd0–0xdd` range | [0017](0017-quickened-opcode-range.md) |
| 0018 | Polymorphic attribute load sites | [0018](0018-polymorphic-attribute-sites.md) |
| 0019 | The threaded driver is the default | [0019](0019-default-driver-threaded.md) |
| 0022 | Polymorphic method sites (`LOAD_METHOD_POLY`) | [0022](0022-polymorphic-method-sites.md) |
| 0023 | Feeding generators to native consumers in one activation; only the live image prefix is initialised | [0023](0023-generator-feed-and-live-image.md) |
| 0024 | `faulthandler`, `_tracemalloc`, `mmap` and `_scproxy` on x2's runtime | [0024](0024-faulthandler-tracemalloc-mmap-scproxy.md) |
| 0026 | Hot counters addressed by header address; two more K-block header words | [0026](0026-hot-counter-slots.md) |
| 0027 | Tracing and monitoring on a stepping dispatch table | [0027](0027-tracing-and-monitoring.md) |
| 0028 | Command line, frozen importlib bootstrap, no bytecode cache | [0028](0028-command-line-frozen-bootstrap-and-no-bytecode-cache.md) |
| 0029 | Interactive mode, `site` at start-up, and `getpath` | [0029](0029-interactive-mode-site-and-getpath.md) |
| 0030 | Collector-driven callbacks wait while `gc.disable()` is in effect | [0030](0030-collector-callbacks-wait-while-gc-disabled.md) |
| 0031 | x2-native disassembly through `_x2`; stdlib `dis` keeps failing clearly | [0031](0031-x2-native-disassembly.md) |
| 0032 | Native `_socket` and `select` on a single mutator | [0032](0032-native-socket-and-select.md) |
| 0033 | An on-disk cache of x2 bytecode | [0033](0033-code-cache.md) |
| 0034 | Native `zlib`: compressed bytes may differ from zlib's (superseded by 0086) | [0034](0034-native-zlib-compressed-bytes-differ.md) |
| 0035 | Text and numeric accelerators: `unicodedata`, `_json`, `_csv`, `cmath`, `_statistics`, `_queue` | [0035](0035-text-and-numeric-accelerators.md) |
| 0036 | `code.replace` keeps the frame layout | [0036](0036-code-replace-keeps-the-frame-layout.md) |
| 0037 | Code objects: one block for the tables, cache arrays on first execution | [0037](0037-lazy-code-execution-state.md) |
| 0040 | Unicode 17.0.0: grapheme, block and XID tables; identifiers from the `unicode` crate | [0040](0040-unicode-17-grapheme-and-xid-tables.md) |
| 0041 | Explicit lazy imports (PEP 810): a port of CPython 3.15.2's runtime, `IMPORT_NAME` mode bits | [0041](0041-explicit-lazy-imports.md) |
| 0042 | Python 3.15 front end: lazy-import syntax, comprehension unpacking, new diagnostics | [0042](0042-python-315-front-end.md) |
| 0043 | Python 3.15 native modules m–z: profilers without `_lsprof`/`_remote_debugging`, `mmap.set_name` | [0043](0043-python-315-native-modules-m-z.md) |
| 0044 | `frame.f_locals` is a write-through `FrameLocalsProxy` (PEP 667) | [0044](0044-frame-locals-proxy.md) |
| 0045 | `frozendict` globals in `eval`/`exec`: a private dict copy, the frozendict as locals | [0045](0045-frozendict-globals-in-eval-exec.md) |
| 0046 | Python 3.15 native modules a–l: a native `OrderedDict`, collector statistics, fault dumps | [0046](0046-python-315-native-modules-a-l.md) |
| 0047 | `sys` introspection without reference counts or pymalloc (`getrefcount`, `_is_immortal`, …) | [0047](0047-sys-without-reference-counts.md) |
| 0048 | A native `_ctypes` over the system libffi: storage info in `Type::native_data`, `py_object` as C API mirrors | [0048](0048-native-ctypes.md) |
| 0049 | `_bz2` and `_lzma` over the system libbzip2 and liblzma | [0049](0049-bz2-and-lzma-over-system-libraries.md) |
| 0050 | C API reference counts count C references only | [0050](0050-capi-reference-counts-count-c-references-only.md) |
| 0051 | C API: deferred deallocation of Python-visible C objects; cycles through C objects collected by trial deletion (untracked/non-GC objects excepted) | [0051](0051-capi-deferred-deallocation-and-cycle-leaks.md) |
| 0052 | C API: ints and floats get a fresh C object per crossing | [0052](0052-capi-identity-of-crossed-immediates.md) |
| 0053 | `PyTupleObject` keeps CPython's layout | [0053](0053-capi-tuple-layout-kept.md) |
| 0054 | C API memory and object allocation: head blocks, process-wide allocators, finalizer flags | [0054](0054-capi-memory-and-allocation.md) |
| 0055 | The C API headers: CPython 3.15.2's, patched to opaque x2 layouts | [0055](0055-capi-patched-headers.md) |
| 0056 | Which extension binaries x2 loads | [0056](0056-capi-extension-abi.md) |
| 0057 | Exporting the C API from the `x2` executable | [0057](0057-capi-symbol-export.md) |
| 0058 | C API containers: unfilled list slots, frozenset filling, macro stores | [0058](0058-capi-container-deviations.md) |
| 0059 | C API callables: message attribution, synthesized method definitions, static docs | [0059](0059-capi-callables.md) |
| 0060 | JIT runtime: a per-thread engine object, anchor bytes with a saved byte, exits found by stack arithmetic | [0060](0060-jit-runtime-engine-anchors-exits.md) |
| 0061 | The IR recorder core: loop closing, specialised truthiness, numeric-loop JIT limits | [0061](0061-ir-recorder-core.md) |
| 0062 | The loop optimiser: copy-substitution without int/float conversion | [0062](0062-loop-optimiser.md) |
| 0063 | Inlined Python calls in the recorder: limits and checks at trace entry | [0063](0063-inlined-python-calls.md) |
| 0070 | C API text and buffers: fresh-string mutation, capsule finalizers, deferred C releases | [0070](0070-capi-text-buffer-deviations.md) |
| 0071 | C API runtime: one interpreter, synthesized code objects, no finalization from C | [0071](0071-capi-runtime-deviations.md) |
| 0072 | C API type bridge: x2's solid base, names of spec-made types, no `tp_mro` on heap types | [0072](0072-capi-type-bridge-deviations.md) |
| 0073 | C API: ndarray.resize(refcheck=True) refuses arrays visible to Python | [0073](0073-capi-numpy-resize-refcheck.md) |
| 0074 | `gc.collect()` counts cyclic garbage; `DEBUG_SAVEALL` keeps it in `gc.garbage` | [0074](0074-gc-collect-count-and-debug-saveall.md) |
| 0075 | Traceback frames keep their frames' locals: entries copy a popped frame's slots, frame objects are made when `tb_frame` is read; CPython `RERAISE` positions | [0075](0075-traceback-frames-keep-their-locals.md) |
| 0076 | Native `_lsprof` over `sys.monitoring` | [0076](0076-native-lsprof-over-sys-monitoring.md) |
| 0077 | A native `_sqlite3` over the system libsqlite3 | [0077](0077-native-sqlite3.md) |
| 0078 | Stable-ABI (`abi3`) binaries built for CPython load on x2 | [0078](0078-capi-stable-abi-binaries.md) |
| 0079 | `marshal` writes x2 code objects; `sys.implementation.cache_tag` is `x2-315` | [0079](0079-marshal-code-objects-and-cache-tag.md) |
| 0080 | No typed list storage or typed instance slots: values are already unboxed | [0080](0080-no-typed-list-or-slot-storage.md) |
| 0081 | The stdlib `dis` prints x2 listings (supersedes part of 0031; superseded by 0094) | [0081](0081-stdlib-dis-prints-x2-listings.md) |
| 0082 | CPython's C stdlib modules (`_ssl`, ...) ship as `.x2-315-*.so` files built from vendored sources by `crates/vm/build_cext.rs`; absent libraries skip the module | [0082](0082-cpython-c-stdlib-modules.md) |
| 0083 | Baseline tier: per-function template compiler keeping interpreter frames; entered through engine anchors; own machine-code area | [0083](0083-baseline-template-tier.md) |
| 0084 | `readline`, `_curses`, `_curses_panel` from CPython's sources (system libedit/ncurses); `input()` and the basic REPL read terminals through `PyOS_Readline`; `LC_CTYPE` set at start-up | [0084](0084-readline-and-curses.md) |
| 0085 | Trace dependencies: class, dict-keys and function versions are invalidation dependencies of traces at the start of entry, stitch and side traces (entry patching, unlinking) instead of version guards | [0085](0085-trace-dependencies-and-invalidation.md) |
| 0086 | `zlib`, `_zstd` and `_dbm` over the system libz, libzstd and ndbm (supersedes 0034) | [0086](0086-zlib-zstd-dbm-over-system-libraries.md) |
| 0087 | `_symtable` and `_sysconfig` in Rust, `_datetime.fromisoformat` ported from C; `_decimal`, `_elementtree`, `xxsubtype`, `_xxtestfuzz` from CPython C (bundled libmpdec/expat fallback); `_zoneinfo`, `_asyncio` refused | [0087](0087-stdlib-accelerators-and-test-modules.md) |
| 0088 | OS threads under a GIL: per-thread state swapped into the interpreter's active slot; release points behave as Python calls; parked stacks scanned; one JIT engine | [0088](0088-os-threads-under-a-gil.md) |
| 0089 | Subinterpreters: one `VmThread` per interpreter (own heap, types, GIL) in a process registry, entered on the calling OS thread; values cross as owned Rust data; signals, `faulthandler`, `syslog` and the C API main-interpreter-only (supersedes 0071 §1 for the Python API) | [0089](0089-subinterpreters-one-vmthread-per-interpreter.md) |
| 0090 | Type-unstable root loops record up to 4 more iterations through the header (LuaJIT `instunroll`) instead of keeping a one-iteration trace (supersedes part of 0062) | [0090](0090-type-unstable-loops-unroll.md) |
| 0091 | `SEND` on an `async_generator_asend` pushes the async generator's frame in the consumer's driver; `deliver`/unwinder apply `async_result` | [0091](0091-asend-steps-in-the-driver.md) |
| 0092 | Recursion through `yield from` on fresh generators runs on real `GEN` frames: generator call links (`gen_push`, BASE reloaded from `th.base`), `GEN`-frame return links (`gen_retire` + `DownRec`), continuations at the `SEND` target | [0092](0092-generator-call-links.md) |
| 0093 | `all`/`any`/`sum` of a generator expression are recorded with the body inlined and no generator object; exits re-run the whole expression from its `GET_ITER` | [0093](0093-inlined-generator-expression-consumers.md) |
| 0094 | `dis` presents x2 code in CPython's instruction vocabulary: one numbering with `opcode`, offsets in `f_lasti` units, `co_lines()` two bytes per word, `_varname_from_oparg`, `modulefinder` scans (supersedes 0081, amends 0011) | [0094](0094-dis-views-x2-code-in-cpython-opnames.md) |
| 0110 | C types over x2's Python `tzinfo`: C-block instances, a static face for the datetime capsule types, C writes to `fold` synced at the next crossing; `_zoneinfo` from CPython C | [0110](0110-capi-tzinfo-subclasses-and-zoneinfo.md) |
| 0111 | `_asyncio` ported to Rust (`Future`, `Task`, per-thread running loop/task, weak task registry); CPython's C module refused by measurement (supersedes part of 0087) | [0111](0111-native-asyncio-accelerator.md) |
| 0112 | Use `num-integer` for single-pass bigint division | [0112](0112-single-pass-bigint-division.md) |
| 0113 | C API per interpreter: one binding per interpreter (state, runtime, per-interpreter contents of static C memory swapped at hand-over) and one C API lock joined to the GILs of the interpreters that load extensions; init functions run in the main interpreter (supersedes 0089 §5) | [0113](0113-capi-per-interpreter-bindings.md) |
| 0114 | `vm::coro::NativeSend`: native awaitable iterators (asyncio `FutureIter`) step without `StopIteration` (CPython `am_send`); recorded awaits of done futures, fresh async generators, `asend()`/`__anext__()` calls and `StopAsyncIteration` at exhaustion | [0114](0114-native-send-and-async-generator-recording.md) |
| 0115 | A native module imported again (after `del sys.modules[name]`) keeps the types registered under its `TypeKey`s and the interpreter-wide settings; module state is fresh | [0115](0115-native-module-reimport-keeps-registered-types.md) |
| 0116 | The native file loaders become `importlib.machinery`'s classes when `_frozen_importlib_external` loads (CPython's bases and MRO, `super()` for subclasses); the default file finder imports sourceless `.pyc` files of x2's format | [0116](0116-native-file-loaders-are-machinery-classes.md) |
| 0118 | pyexpat's allocation tracker (`SetAllocTracker*`) measures x2's parser storage (held input bytes, decoded characters and offsets, expanded entity text) against libexpat's thresholds, not libexpat's allocation sizes | [0118](0118-pyexpat-allocation-tracker-over-own-storage.md) |
| 0119 | C API mirrors of a C call's argument tuple and keyword dict are freed when the call returns (no deviation; the early free of objects C hands over is withdrawn) | [0119](0119-capi-temporary-mirrors.md) |
| 0120 | A resize (`bytearray`, `array.array`, `io.BytesIO`, `mmap`, `ctypes.resize`) that finds buffer exports first collects (young, then full) so views no one can reach give their exports back, as CPython's reference counts do (deviation: a view kept only by cyclic garbage no longer blocks) | [0120](0120-resize-checks-collect-unreachable-exports.md) |
| 0121 | Proposed: asyncio task steps without native frames (`Context.run` as a `CONT_CONTEXT` continuation frame, the coroutine resumed as a `GEN` frame with `INFO_TASK_RESUMER`), so the recorder can inline them (no deviation) | [0121](0121-frameless-asyncio-task-steps.md) |
| 0122 | `sys.remote_exec` and `_remote_debugging` (sampling profiler, `asyncio ps`/`pstree`, asyncio REPL, `pdb -p`) between x2 processes over a per-process Unix socket served by a listener thread that reads the interpreter under the GIL (deviation: samples are taken at safe points; x2 and CPython cannot attach to each other) | [0122](0122-remote-debugging-over-a-cooperative-channel.md) |
| 0123 | Free threading comes as a build variant in stages (never a runtime mode of the default build); the default build answers `-X gil`/`PYTHON_GIL` as CPython's GIL build, loads `abi3t` binaries (amends 0078) and refuses `cpython-315t` ones; `os.urandom` and `FileIO.readall` fill their result with the GIL released | [0123](0123-free-threading-staged-plan.md) |
| 0124 | `_tkinter` (Tcl/Tk found as CPython's configure finds it), `_testmultiphase` and `_testsinglephase` from CPython's unmodified C; x2's extension directory precedes the stdlib's `lib-dynload` on `sys.path`; `_testinternalcapi` stays absent (CPython internals; tests gate on the module, so a subset would turn skips into errors) | [0124](0124-tkinter-and-cpython-test-extension-modules.md) |
| 0125 | C API per-object cost: a C call's result whose mirror was bound during the call is freed when it is converted, `PyLong_From*`/`PyFloat_FromDouble` immediates nobody else saw are freed at count 0, extension blocks leave the binding map (deviation: an uncounted C pointer to a returned object dangles) | [0125](0125-capi-per-object-cost.md) |
| 0160 | Half-integer float powers are correctly rounded, not the C library's | [0160](0160-half-integer-float-powers.md) |
| 0161 | A nest of short loops is recorded in the trace of the loop around it | [0161](0161-loop-nests-in-one-trace.md) |
| 0162 | A self call is inlined below the unroll depth in every kind of trace, the unroll depth is 3 (LuaJIT: 2; 5 since its 2026-11-30 amendment), and the anchor of a stitch trace outside loop headers closes no recording that falls into it | [0162](0162-recursion-unrolling-and-continuation-anchors.md) |
| 0165 | x2 ships its own json package and linecache module (embedded sources, written to the user cache, found before the standard library's) | [0165](0165-own-json-package.md) |
| 0166 | The tracing JIT and the baseline tier are on by default on arm64 and x86-64 (`--jit=off`, `--baseline=off` switch them off; `VmConfig::default()` keeps both off); tools and gates name their tiers (`run.py --mode`, `bench.py` `nojit`/`jit`/`baseline`/`default`) | [0166](0166-tracing-jit-and-baseline-tier-on-by-default.md) |
| 0168 | zmij replaces ryu for the shortest float repr | [0168](0168-zmij-for-float-repr.md) |
| 0169 | The default multiprocessing start method can be chosen from outside the program (`-X mp_start_method`, `X2_MP_START_METHOD`); without it x2 keeps CPython 3.15's | [0169](0169-default-multiprocessing-start-method-setting.md) |
| 0171 | A trace computes independent square roots and divisions two at a time (paired IR operations with scalar results; no vector types) | [0171](0171-paired-square-roots-and-divisions.md) |
| 0172 | Qualify CPython-layout objects and installer input tags before admitting stock `cp315` wheels; no loader or tag change yet | [0172](0172-cp315-wheel-qualification.md) |
| 0173 | FT1: stable per-thread runtime blocks, targeted eval breakers, and shared interpreter state under the existing GIL (amends 0088, 0089, 0113 and 0123) | [0173](0173-stable-thread-blocks-under-the-gil.md) |
| 0174 | Cache empty committed arena chunks and use contiguous pointer-bump grants in the runtime and both JIT backends | [0174](0174-arena-reuse-and-refill-runs.md) |
| 0175 | x2's importer passes every `packaging.tags` module (standalone or vendored) to the owned `_x2_tags`, which makes `generic_tags` offer `cp315-abi3` … `cp32-abi3` to the running x2; replaces ADR 0078 decision 7's patched pip wheel | [0175](0175-stable-abi-tags-for-packaging.md) |
| 0176 | Relocatable installation from `cargo x dist` (`bin/`, `lib/python3.15` copy of the pin, `lib/x2/lib-dynload`, `include/python3.15`); the stdlib is `X2_STDLIB`, else the installation found by its `lib/x2/bootstrap-digest` landmark from the resolved binary or a `--copies` venv's `home`, else the pin; the frozen bootstrap runs when the landmark's digest matches the build's; `_sysconfigdata` names the installation's headers and drops `WHEEL_PKG_DIR` (amends 0078) | [0176](0176-relocatable-installation.md) |
| 0177 | x2's own wheel index for projects that ship only `cp315-cp315` wheels: `tools/wheels/build.py` builds, delocates, smoke-tests against the oracle and publishes a static PEP 503 index; `cargo x dist --wheel-index URL` writes the installation's `pip.conf` (`extra-index-url`, `prefer-binary`), which `_x2_venv` copies into new venvs; hosting open | [0177](0177-x2-wheel-index.md) |
| 0178 | A spec-made type (`PyType_FromSpec*`/`FromMetaclass`/`FromSlots`) with no requested metaclass whose bases derive one with its own `tp_new` (an `abc.ABCMeta` base: Cython's limited-API `cdef class X(CBase, Mapping)`) is an instance of `type`, as the static type of CPython's Cython builds, where CPython 3.15 raises `TypeError`; a requested one is still refused | [0178](0178-spec-types-over-bases-with-custom-metaclass-new.md) |
| 0179 | greenlet runs on suspendable execution contexts: a per-greenlet value stack and swap set exchanged by `PyX2Exec_Switch` before greenlet's own `slp_switch`; suspended contexts and their spilled C-stack copies (above the saved driver floor) are collection roots; greenlet backend as a source patch | [0179](0179-greenlet-execution-contexts.md) |
| 0180 | The `sys.monitoring` C API (`PyMonitoring_EnterScope`, `_PyMonitoring_Fire*Event`) follows CPython over the public tools 0–5; the `sys.setprofile`/`sys.settrace` adapters take no events fired from C; `C_RETURN`/`C_RAISE` states follow `CALL`, `BRANCH` either direction | [0180](0180-monitoring-c-api.md) |
| 0181 | numba-style readers of CPython bytecode get a twin: `_x2.cpython_code(code)` copies a function's code object (same x2 body) and makes it report the code object CPython 3.15.2 builds for the same source, emitted by `compiler::cpython` (a port of `codegen.c` over x2's AST and symbol table, and of `flowgraph.c`/`assemble.c` in full, checked byte for byte against CPython goldens); the source is the code's file, recompiled and required to match the live code; ordinary code objects keep ADR 0011's opaque bytecode (amends 0011) | [0181](0181-cpython-bytecode-twins.md) |
| 0182 | The JIT and Wasm use allocation-free machine instruction codecs from `isa` | [0182](0182-native-instruction-codecs.md) |
| 0183 | Deliver native `node:fs` results through the JS host's event loop; use system dispatch on Darwin and bundled libuv on Linux | [0183](0183-filesystem-completion-on-the-js-host.md) |
| 0184 | Let compiled code call natives through a declared typed signature (`NativeSig`) instead of `CALLG`; `bun:ffi` is the first user | [0184](0184-typed-native-calls.md) |
| 0185 | Each JS host owns a reactor (kqueue/epoll) waking the loop for descriptor readiness and child exit (pidfd / `NOTE_EXIT`), run as macrotasks in the poll phase; `Bun.spawn`, `Bun.Terminal`, `FileSink` and IPC build on it | [0185](0185-descriptor-readiness-on-the-js-host.md) |
| 0186 | `Intl` runs on ICU4C as Bun links it: the system `libicucore` on macOS, a pinned static ICU on Linux, through `crates/icu` and a port of JSC's Intl | [0186](0186-intl-over-icu4c.md) |
| 0187 | Node-API lives in `crates/napi` over a `vm::js_runtime::napi_api` facade, exporting every `napi_*`/`node_api_*` function Bun 1.4.4 exports and the real libuv to addons, with handles rooted per thread and finalizers on x2's collector | [0187](0187-node-api.md) |
| 0188 | Products with both operands of at least 32 limbs, squares, powers, divisions by at least 64 limbs and decimal conversion run x2 kernels on limb slices (scratch Karatsuba/Toom-3, a number-theoretic transform, Burnikel–Ziegler division, divide-and-conquer decimal text and parsing); `num-bigint` stays the storage and the small-operand path (amends 0112) | [0188](0188-x2-bigint-kernels.md) |
| 0189 | Web streams, `Blob`/`File`, `Headers`, `FormData` and `Response` live in the TypeScript library over shared internal records and immutable blob stores (file-backed stores plug in later); `structuredClone` asks registered host cloners; Brotli comes from the system libbrotli through `internal:brotli`, linked like libzstd | [0189](0189-web-streams-and-brotli.md) |
| 0190 | `node:net`, `node:http`, `node:stream` and `node:dns` run on the host reactor: sockets from `internal:net` watched like pipes, heads parsed natively (`parseHead`), bodies framed and streams ported from Node 26 in TypeScript, `getaddrinfo` without the interpreter lock | [0190](0190-node-networking-on-the-host-reactor.md) |
| 0191 | Classify a builtin's callback once per call (inline `return x OP y` bodies, reused entry frames through `vm::call::RepeatedJsCall`) and sort JS arrays with the shared adaptive timsort (`objects::list::timsort_by`) | [0191](0191-classified-callbacks-and-shared-timsort.md) |
| 0192 | JSON encoders share one output writer (`json::Text`); strings remember that they need no JSON escape; `JSON.parse` and Python's scanner cache object layouts by key identity | [0192](0192-json-encoder-output-and-layout-caches.md) |
| 0193 | Bind an array pattern to an array literal from its element registers behind `JsControl(ArrayIntact)`, and answer the destructuring checks (`BindStart` of a dense array, `ArrayIntact`) inline in the interpreter and baseline tier (`NATIVE_JS_CONTROL`) | [0193](0193-array-literal-destructuring-without-the-array.md) |
| 0194 | `node:worker_threads` workers are subinterpreters with their own GIL made through `_interpreters`; messages are `internal:serialize` bytes on reactor-watched channels; `SharedArrayBuffer` bytes live in an `Arc` store shared across interpreters, with hardware `Atomics` and a process-wide waiter list | [0194](0194-worker-threads-as-subinterpreters.md) |
| 0195 | The code cache opens a source once, canonicalizes its directory once per thread and reads an entry's header and key before its blob; fresh units load without a blob round trip and are verified in release builds only where they persist | [0195](0195-cheaper-code-cache-lookup-and-fresh-unit-loading.md) |
| 0196 | A JS `ag.next(v)` on an idle async generator runs its frame in the caller's driver (`INFO_JS_ASYNC_RESUMER`); microtasks that resume frames run back to back in one persistent job driver (`INFO_JOB_RESUMER`); no baseline anchor right before a coroutine's `YIELD` | [0196](0196-js-async-resumptions-in-the-driver.md) |
| 0197 | `bumpalo` (the one crate §2's list does not pre-approve) for a per-parse arena owned by `ts::compile_module`: AST nodes and unshared token text are arena-allocated and freed in one step, the arena never escapes `crates/ts`, and identifiers borrow the source where they can | [0197](0197-arena-allocated-typescript-parse-trees.md) |
| 0198 | Bind existing C symbols and JavaScript callbacks with native ABI trampolines; never compile C at runtime | [0198](0198-ffi-trampolines-without-tinycc.md) |
| 0201 | `#[native]` on a function, struct or impl block exports Rust to Python and/or JS as `MethodDef`s and native-payload classes on x2's own call window, with an unboxed typed entry for pure scalar functions; `syn`/`quote`/`proc-macro2` for the host-only `crates/pybi` | [0201](0201-native-rust-bindings.md) |
| 0202 | Every JS thread's host does its I/O on one libuv loop (the default loop on the main thread, like Node): `uv_poll_t` descriptor watches, child exits through the reactor's poller under one more poll handle, filesystem work and Node-API on the same loop, one unreferenced `uv_async_t` as the waker, and a wait that references the wake handle so an unreferenced-only loop still polls (Windows waits on the loop's completion port) | [0202](0202-libuv-loop-on-every-platform.md) |
| 0203 | A crash handler in `x2`: on a fatal signal a report on stderr (native, JIT and guest frames intertwined, registers, machine code, bytecode), a minidump and a protobuf JIT record; sent signals and `faulthandler`'s deliberate crashes stay quiet (`pal::signal::sent`); `rustc-demangle` for Rust symbol names, `gimli` for Linux CFI unwinding | [0203](0203-crash-handler.md) |
| 0204 | Shared Python and JavaScript natives inspect and control the JIT, capture and reinstall root IR, assemble verified bytecode and read hardware counters; callbacks run at VM polls | [0204](0204-introspection.md) |
| 0205 | Per-binding writable static data for multi-phase extensions without `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED` (including `Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED` and Cython modules such as numpy) in non-checking subinterpreters: pristine snapshot at `dlopen` (Mach-O `__DATA,__data`/`__bss`/`__common`, ELF `.data`/`.bss`), promoted into ADR 0113 regions and return-address-scoped C API lock pinning while GIL-released | [0205](0205-per-binding-static-data-for-non-checking-subinterpreters.md) |
| 0206 | `_x2.interrupt(id)` raises `KeyboardInterrupt` in the outermost active `_interpreters.exec`/`call` thread of subinterpreter `id`, generalizing ADR 0194's stop-request machinery with a one-shot `KeyboardInterrupt` kind, `WaitWord` wakes for `park`-based natives and a lazy wake pipe for blocking POSIX syscalls (no process-global signals; C extensions with the GIL released interrupt on return to a poll) | [0206](0206-subinterpreter-interrupt.md) |
| 0207 | `_x2.private_os_state(*, cwd=None, environ=None)` gives a subinterpreter its own working directory and environment for `posix`, `io`, imports and child processes without changing the process's (per-thread OS directory, C-level environment and C extensions: ADR 0208) | [0207](0207-subinterpreter-private-os-state.md) |
| 0208 | Subinterpreters with `_x2.private_os_state` reach C code: every thread running one has its directory as its own OS working directory (`unshare(CLONE_FS)` + `fchdir` on Linux, `pthread_fchdir_np` on macOS), kept at each GIL take by generation; the private environment becomes a mutex-guarded C-level `environ` that extensions reach through import slots rebound after `dlopen` (`getenv`/`setenv`/`unsetenv`/`putenv`, Linux `secure_getenv`/`clearenv`); `resolve_at` and the explicit child-process directory removed; `os.execv` no longer changes the process directory | [0208](0208-private-os-state-for-c-code.md) |
| 0209 | `_x2.interrupt` also ends blocking system calls: an armed target thread (C code between `PyEval_SaveThread` and `PyEval_RestoreThread`, `release::syscall`/`interruptible` natives such as `fcntl.flock`/`lockf`) receives `SIGURG` kicks (no `SA_RESTART`, resent every 50 ms while pending) that x2's handler swallows and never forwards to Python handlers; `PyErr_CheckSignals`/`PyOS_InterruptOccurred` deliver the pending interrupt; `os.system` in an interruptible thread spawns the shell with `posix_spawn` in its own process group, killed on interrupt | [0209](0209-thread-directed-interrupt-wakeup.md) |
| 0210 | Use Lightning CSS for Bun.build stylesheet syntax, scoping and printing; retain resolution and emission in the linker | [0210](0210-bundler-css-frontend.md) |
| 0211 | A GIL waiter that lost the race for a release is handed the next one; `waitpid(WNOHANG)` and socket receives/`sendall` chunks tried first with `MSG_DONTWAIT` keep the GIL | [0211](0211-gil-hand-off-and-calls-that-keep-it.md) |
| 0212 | Start-up link layout: on macOS libSystem imports bind to the sub-libraries that define them (SDK stubs checked against the host's export tries with `dyld_info`, `X2_LIBSYSTEM_BINDING=umbrella` for `cargo x dist`/`pgo`), and the functions start-up enters come first in the text section (`crates/cli/startup-order/<target>.txt`, `tools/startup_order/generate.py`; on Linux with LLD or GNU ld 2.43+, not mold); no Linux relocation flags | [0212](0212-start-up-link-layout.md) |
| 0213 | A heap image of the start-up state (runtime, builtins, `site`, the JS context; per profile, also for subinterpreters and workers) is cached on disk per build and environment and restored by mapping, with static and heap relocation, rehashing under the process hash key, recorded process effects and refresh hooks; the cold start-up stays the fallback and the validation reference | [0213](0213-start-up-heap-image.md) |
| 0214 | Library gates: `-X x2_leaves=off` (or `X2_LEAVES=off`) leaves the `_x2_*` leaf accelerators out of the native-module table; `import_*` micro rows run as fresh processes charged beyond the bare start; `cargo x cpython-suite` runs `Lib/test` at the pin against the oracle with per-module remainder files | [0214](0214-library-gates-leaves-switch-cold-rows-cpython-suite.md) |
| 0215 | Start-up work deferred to first use: a JS main's `site` runs before its first Python import, `node:process` loads `py:time`/mock clock/Node-API on first use, an 8 MiB first nursery once the JS runtime installs, `LC_CTYPE` set before the first locale-dependent or native code, the remote-debugging socket bound on the listener thread (inspectors retry young processes), frozen-stdlib specs by one `stat`, sparse `tsconfig` probes, the current directory and executable path read once, the standalone check from the mapped image | [0215](0215-start-up-work-deferred-to-first-use.md) |
| 0216 | `re` compiles patterns through the leaf `_x2_re.compile_source` (CPython's `re._parser`/`re._compiler` in Rust, declining wherever they raise or warn) from an owned `re/__init__.py` that executes CPython's; every regex front end runs a pattern's portable tier until its work (`regex::tier::WARM_WORK` steps) or one long search pays for the compiled tier | [0216](0216-native-re-compiler-and-regex-tier-policy.md) |
| 0217 | Native library modules: a `LibraryPort` registered under a pinned standard-library module's name runs in the source loader's `exec_module` in place of the file (spec, `__file__`, `__path__` and `sys.modules` as for the source; `reload` reruns it on the same object; `get_code`/`runpy` keep the source); implementation imports through a native module `__getattr__`/`__dir__`; `-X native_stdlib=on\|off\|NAME,...` (`X2_NATIVE_STDLIB`) per interpreter, no ports with `X2_STDLIB` or an unpinned library; precompiled members (`stdlib/<dir>/members.py`) built and verified by `build.rs`, instantiated with the module dict as globals and the upstream file's name and lines | [0217](0217-native-library-modules.md) |
| 0218 | Python classes from Rust: `#[native(py, open)]` builds a ported class as its class statement does (bases, metaclass, `__prepare__`, `__set_name__`, `__init_subclass__`); methods are `any_receiver` method descriptors bound through the upstream signature with Python's messages; protocol calls through a per-interpreter cache of the interpreter's attribute plans keyed by type version; module globals through a cell on the dict's keys version | [0218](0218-python-classes-from-rust.md) |
| 0219 | `_datetime` is a port of `_datetimemodule.c`: static types whose state is packed into leading instance fields in the order of CPython's `data` bytes (`capi::datetime_fields`), Python called where the C code calls it, 3.15's clinic messages, typed entries on binary special methods and field readers | [0219](0219-native-datetime-types.md) |
| 0223 | A native whose boxed body runs no Python declares itself a leaf (`MethodDef::as_leaf(effects)`) and traces call it through one shared trampoline with the call effects its declared effects map to; native slots and the first acting step of an operator's protocol on a native special method are called from traces the same way instead of the generic step | [0223](0223-leaf-declarations-and-native-special-methods-in-traces.md) |
| 0225 | Where the build finds no static OpenSSL archive (Linux), `internal:openssl` loads the shared libcrypto on first use through a table of `dlsym`-resolved entry points (`entry_points!`), so start-up never maps it; `_ssl`'s copy is the same image; macOS with the static archives keeps linking it in | [0225](0225-openssl-loaded-on-first-use.md) |
| 0226 | Rejected: recursive calls inside a trace as native calls and returns (re-entrant function traces); the arm64 checkpoint measured merkletrees, binarytrees and fib slower or level, because one call costs about 95 instructions against the 60–80 today's link and stitch write-back costs | [0226](0226-recursion-in-one-trace.md) |
| 0228 | A ported module's network classes stay the members file's upstream class statements, and the port replaces their hot methods in place with `method_descriptor`s over `#[native(py, open)]` definitions (`stdlib::port::methods::install`), so namespace order, class attributes, `__classcell__` and the Python subclasses that follow stay the source's | [0228](0228-native-methods-in-precompiled-classes.md) |
| 0229 | Scalar-replace function-local tuples whose only reads are definitely bound literal subscripts or fixed unpacking; frame locals reconstruct fresh tuples and only accept writes of the recorded arity | [0229](0229-virtual-tuple-locals.md) |
| 0230 | Keep lowering `x in (a, b)` to compare chains; code objects record each lowered region (listings, code cache, `marshal`, `co_code`, `code.replace`) and `dis` presents it as CPython's `BUILD_TUPLE n`, `CONTAINS_OP` and conditional jump | [0230](0230-dis-presents-lowered-membership.md) |

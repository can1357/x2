# 0205 — Per-binding writable static data for extensions in non-checking subinterpreters

## Context

ADR 0113 gave every interpreter that uses the C API its own binding and swapped statically
allocated CPython-ABI memory (static types, `PyExc_*`, `datetime`, `_PyArg_Parser`) when the
C API lock passes between bindings. Multi-phase extensions declaring
`Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED` (such as numpy's `_multiarray_umath`,
`_umath_linalg`, `lapack_lite` and `_pocketfft_umath`) remained unusable in multiple
interpreters even when a subinterpreter opts out of the extension check
(`check_multi_interp_extensions=False`, e.g. `_interpreters.new_config('legacy')`, or
`_imp._override_multi_interp_extensions_check(-1)`): CPython allows such a module to load
there, but numpy's own once-per-process guard (`static int module_loaded`) immediately fails
the second import, and its C globals (`npy_interned_str`, `npy_static_pydata`,
`npy_static_cdata`) would alias objects across interpreter heaps. Likewise, Cython 3.x
multi-phase extensions declare `Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED` explicitly when
`CYTHON_USE_MODULE_STATE` is enabled (e.g. `_bounded_integers.pyx.c:24041`), and omit
`Py_mod_multiple_interpreters` (defaulting to `Py_MOD_MULTIPLE_INTERPRETERS_SUPPORTED`, short
of `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED`) when `CYTHON_USE_MODULE_STATE` is disabled (as
under x2's headers for `numpy.random.*`), while keeping both a static single-interpreter
check (`___Pyx_check_single_interpreter`) and cached `PyObject*` globals in their static data
segments.

Default behaviour for checking (isolated) subinterpreters and for single-phase extensions
(ADR 0113 §5, §9) must stay unchanged.

## Decision

1. **Pristine image snapshot at `dlopen`.** In `crates/capi/src/dynload.rs`, right after
   `dlopen` and `dlsym` find `PyInit_*` or `PyModExport_*` — after dynamic relocations and
   static constructors have run, and before any module hook executes — `crates/capi/src/image.rs`
   identifies the loaded image from the hook symbol (`dladdr`) and snapshots its writable
   static data sections once per image base (`dli_fbase`), along with its executable code
   ranges:
   - **macOS (Mach-O 64-bit):** walks the in-memory `mach_header_64` load commands, computes
     the ASLR slide from `__TEXT`, and snapshots `__DATA,__data`, `__DATA,__bss` and
     `__DATA,__common` (excluding `__la_symbol_ptr`, `__thread_vars` and `__thread_bss`).
   - **Linux (ELF 64-bit):** locates the load bias, `PF_X` segments and `PT_GNU_RELRO` via
     `dl_iterate_phdr`, then reads the ELF64 section headers from the shared object file named
     by `dladdr` and snapshots writable `SHF_ALLOC | SHF_WRITE` `.data` and `.bss` sections
     (`SHT_PROGBITS` / `SHT_NOBITS`), excluding `PT_GNU_RELRO`, GOT/PLT, init/fini arrays and
     TLS templates (`SHF_TLS`).

2. **Candidate tracking and promotion to per-binding regions in non-checking subinterpreters.**
   Any multi-phase extension whose `Py_mod_multiple_interpreters` level is short of
   `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED` (both `Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED`
   and `Py_MOD_MULTIPLE_INTERPRETERS_SUPPORTED` / omitted-slot modules) is eligible for
   promotion:
   - **Candidate registration (any binding, including main):** when such a module is created in
     main or a checking subinterpreter, `binding::register_candidate_image` publishes its
     executable code ranges into the lock-free `CODE_RANGES` table marked as *candidate* (not
     yet promoted). When a thread detaches from candidate code (`PyEval_SaveThread` et al.),
     its binding increments an atomic `candidate_detached` counter — even before any
     subinterpreter or C API lock exists — and decrements it on restore. Processes with no
     candidate images keep `CODE_RANGES` null and pay a single atomic load.
   - **Promotion wait (before touching live memory):** when a non-checking subinterpreter
     (`!checks_extensions(vm)`) creates such a module, `binding::promote_image` checks whether
     any other live binding has `candidate_detached > 0`. While any other binding does,
     `promote_image` marks a promotion in progress (`PROMOTING`), releases its GIL and the C
     API lock (`vm.allow_threads`) so the detached thread can restore without deadlocking,
     waits until other bindings' counts reach zero, retakes the GIL and C API lock, and
     rechecks. New candidate detaches seeing `PROMOTING > 0` yield the GIL until promotion
     completes so a tight GIL-released loop cannot starve promotion. Because every bound
     interpreter's GIL is joined to the C API lock once promotion runs, holding the C API lock
     with all other bindings' counts at zero makes check-then-promote atomic.
   - **Per-binding region promotion:** before `Py_mod_create` / `Py_mod_exec` runs,
     `binding::promote_image` promotes that image's snapshotted writable data sections into
     ADR 0113 §3 regions and flips its `CODE_RANGES` entries from candidate to promoted:
     - Each binding tracks which image bases it has already created a module from
       (`loaded_images`). Bindings that already used the image keep its current live bytes
       (with any previously registered static-type or `_PyArg_Parser` sub-regions inside the
       image overlaid from each binding's saved copies).
     - A binding that has never used the image starts from the pristine snapshot bytes; for a
       `PyModuleDef` module, `PyModuleDef_Init` re-initializes the binding's fresh copy of
       `m_base`.
     - Active byte-copy regions stay pairwise disjoint: any narrower static-type or
       `_PyArg_Parser` region inside a promoted image section is absorbed and tombstoned (its
       static-type address remains in a separate `static_types` list so `binding::destroy`
       still drops its `TypeRecord`). Later `binding::region` registrations inside a promoted
       section record static-type addresses without adding overlapping byte copies.
     - If the promoting subinterpreter is the process's first C API binding (for example a
       PEP 793 `PyModExport_*` module), promotion creates and joins the C API lock so pinning
       works immediately.
   - Checking subinterpreters (the default isolated configuration) and single-phase modules
     are completely unchanged.

3. **Pinning the C API lock while GIL-released.** After promotion, code running inside a
   per-binding image with the GIL released (`Py_BEGIN_ALLOW_THREADS` → `PyEval_SaveThread`) may
   read its static data sections without holding the GIL, so no other binding's bytes may be
   swapped in underneath it. `vm::gil::Gil` adds a binding-scoped pin (`pinned_token`,
   `pin_count`):
   - While `pin_count > 0`, the C API lock is released as usual (and the interpreter's own GIL
     is released), so other threads of the *same* binding — including `PyGILState_Ensure` from
     helper or sibling threads — can still take both the interpreter GIL and the C API lock
     without deadlocking. Only takes from *other* bindings wait until `pin_count` returns to 0.
     Forced handover on the C API lock skips waiting while `pin_count > 0` so a yielding
     sibling thread never blocks behind another binding waiting on the pin.
   - **Caller-scoped classification:** on Unix arm64 (`x30`) and x86-64 (`[rsp]`),
     `PyEval_SaveThread`, `PyEval_ReleaseThread`, `PyEval_ReleaseLock` and `PyThreadState_Swap`
     capture the caller's return address in a two-instruction assembly trampoline and classify
     it against the lock-free `CODE_RANGES` table (`binding::classify_code`: `Promoted` pins
     the C API lock, `Candidate` counts `candidate_detached`, `None` does neither). Rust
     `allow_threads` calls (e.g. `time.sleep`, sockets) and detaches from subinterpreter-safe
     extensions (e.g. `_ssl`, `_sqlite3`) neither count nor pin. Other architectures fall back
     to classifying all C detaches by whether any promoted or candidate image exists.
   - Re-acquiring the GIL inside a candidate or pinned detach via `PyGILState_Ensure` remembers
     the caller tag on the thread record and re-classifies it on the matching
     `PyGILState_Release` (so a candidate detach whose image was promoted meanwhile pins on
     re-detach).
   - **Fairness / handover under tight pinned loops:** while `pin_count > 0`, `Gil::release`
     does not wake other-binding waiters (which cannot acquire while pinned). A waiter from
     another binding measures its total wait against the switch interval; once exceeded, it
     sets a persistent `handover_requested` flag on the C API lock (mirrored in a lock-free
     `AtomicBool` for the uncontended fast path) and calls `request_drop()`. The pinned
     binding honours the request in two places: (a) on `unpin` (when `pin_count` drops to 0)
     and on re-taking the C API lock, it re-arms its eval breaker if `handover_requested` is
     still set, and (b) before pinning in `save_thread` (`PyEval_SaveThread` et al.), if
     `joined_handover_requested()` is true (and `pin_count == 0`), it releases unpinned with
     `forced = true` (`VmThread::detach_forced`), waits for the waiter to take the lock,
     retakes, and then pins and detaches. The request is cleared once a different binding
     acquires the lock (or when no waiters remain).

4. **Interpreter end.** Per ADR 0113 §7, when a bound subinterpreter ends, `module::finalize_all`
   runs `m_clear` and `m_free` while that binding's data is in place, `binding::destroy` drops
   its static-type records, restores pristine bytes into live memory, leaves the C API lock,
   and drops the `Binding` (freeing all of that binding's region copies).

## Consequences

- Multi-phase extensions with process-global C state (including numpy's `_multiarray_umath`,
  `linalg`, `fft` and Cython-generated `numpy.random.*`) load and run concurrently across
  non-checking subinterpreters and the main interpreter, while checking subinterpreters keep
  CPython 3.15's exact refusal behaviour.
- **Blocking under pin:** a long GIL-released C call inside a per-binding image (e.g. a large
  BLAS matmul) blocks other C API-bound interpreters from taking the C API lock until it
  returns, though it does not block other interpreters' pure-Python code (interpreters without
  a C API binding keep their own GIL) or sibling threads of the same binding.
- **Deadlock hazard under pin:** a pinned GIL-released wait inside per-binding image code on
  something another C API-bound interpreter must do (for example a C-level lock, a pipe or
  socket fed by that interpreter, or a `nogil` Cython wait) deadlocks, because that other
  interpreter cannot take the C API lock until the wait ends.
- **Deviation from CPython (split state for `SUPPORTED` modules):** because promotion applies
  to every multi-phase module short of `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED` (including
  `Py_MOD_MULTIPLE_INTERPRETERS_SUPPORTED` / omitted-slot modules), an extension that
  legitimately shares process-global C state across interpreters under that level gets
  per-binding split static data when loaded in a non-checking subinterpreter.
- **Memory on subinterpreter teardown:** heap memory reachable only from one binding's copy of
  an extension's static globals leaks when that subinterpreter ends unless the module's
  `m_free` / `m_clear` frees it.
- **Static constructors:** heap allocations made by C/C++ static constructors during `dlopen`
  happen before the pristine snapshot, so pointers to them are shared by all bindings' copies.
- **Thread-local storage:** ELF `.tdata`/`.tbss` and Mach-O `__thread_vars`/`__thread_bss` are
  not swapped between bindings.
- **numpy's `_reload_guard` warning:** numpy emits its own `UserWarning` when imported in a
  subinterpreter; x2 leaves this behaviour untouched.
- Each promoted image adds the size of its writable static data sections (~185 KiB for
  `_multiarray_umath`) to each C API switch and to each binding that uses it.

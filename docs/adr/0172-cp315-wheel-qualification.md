# 0172 — Qualify a CPython 3.15 input ABI before admitting `cp315` wheels

## Decision

Running unmodified `cp315-cp315` wheels is a goal, reversing the earlier **permanent** refusal of version-specific CPython binaries. The refusal in ADR 0056 remains the correct **current behavior**. A wheel tag applies to every wheel with that tag, not just the four applications in the acceptance suite. A list of exported symbols, a successful `dlopen`, or even a NumPy import does not establish ABI compatibility. Do not expose an opt-in tag or accept renamed stock modules as a shortcut.

A candidate representation is a real CPython-layout C object for every value exposed to a full-ABI extension. A second, periodically refreshed copy of writable state is not that representation. A C write can be followed by a callback into Python before the outer C call returns; a C extension can keep a reference, a slot function or a pointer into a still-live object across calls. Reads and writes must already agree at those boundaries. The stable ABI and the ABI for extensions built from x2's headers remain separate contracts.

## What the stock wheels already do

The [header-family audit, wheel hashes, source references and disassembly witnesses](../design/cp315-abi-audit.md) are the evidence for this decision.

The survey used the non-yanked `cp315-cp315` files in the [NumPy 2.5.5](https://pypi.org/pypi/numpy/2.5.5/json), [pandas 3.1.1](https://pypi.org/pypi/pandas/3.1.1/json), [SciPy 1.18.1](https://pypi.org/pypi/scipy/1.18.1/json) and [Pillow 13.0.0](https://pypi.org/pypi/pillow/13.0.0/json) release manifests. Ten archive digests matched PyPI. No modules were executed. For Linux, intersecting `nm -D --undefined-only` of **every** `.cpython-315-x86_64-linux-gnu.so` with `nm -D --defined-only target/frozen/compat-gBPD06/x2` left **zero missing `Py*` or `_Py*` symbols for all four**. This does not check non-Python dependencies, function behavior or layouts.

| Package | Extension modules per wheel | Distinct Python imports (Linux) | Stock code that bypasses the x2 headers |
|---|---:|---:|---|
| NumPy | 19 | 405 | `_multiarray_umath:array_scalar` passes the inline bytes payload to `PyArray_Scalar`. Cython `mtrand` writes through `PyList_New`'s `ob_item`, chooses a Unicode data address from state bits, and uses MRO and vectorcall fields. The twentieth Linux `.so` is a bundled library, not an extension. |
| pandas | 45 | 333 | `_libs/hashtable` reads multiple 30-bit int digits on arm64. On Linux it reads **and clears** `PyThreadState.current_exception`, follows `exc_info` and reads the exception's traceback. Having the correct field offset in a shell while the VM owns a different exception state cannot work. |
| SciPy | 106 | 375 | Cython `_ufuncs` reads long digits and writes list items. pybind11 `_distance_pybind` passes `tstate->interp` to `PyInterpreterState_GetDict`, requiring the actual per-interpreter dictionary, not a pointer-sized placeholder. |
| Pillow | 8 | 104 | Handwritten `_imaging` `_getpixel` reads tuple items and float payloads; `_putdata` reads the address of inline bytes and dereferences a list's item pointer. |

For example, in Linux pandas `hashtable`, `llvm-objdump -d --start-address=0xa2c00 --stop-address=0xa2c60` shows the call to `PyThreadState_GetUnchecked`, load at `+0x88` and store of NULL back through that pointer. NumPy Linux `_multiarray_umath` checks the bytes-subclass flag, compares size and passes `op+0x20` at `0x1fe76a`; SciPy `_distance_pybind` follows the result of `PyThreadState_GetUnchecked` at `0x5b63e` to `+0x10` before calling `PyInterpreterState_GetDict`. These are positive witnesses with known bases, **not** a complete disassembly proof. Merely matching a displacement such as `+0x20` would also match stack slots and extension-owned structs. The Cython wheels embed runtime code (3.3.1 in NumPy/pandas, 3.2.9 in SciPy); upgrading Cython in the venv cannot replace it.

The exact Linux filenames use `manylinux_2_27_x86_64.manylinux_2_28_x86_64`, except pandas (`2_24`/`2_28`). Darwin has NumPy 11/14, pandas 11, SciPy 12/14 and Pillow 11 arm64 wheels. SciPy's `macosx_12_0_arm64` wheel contains load commands requiring 12.3. NumPy/SciPy's lower macOS wheels use bundled BLAS, their 14.0 wheels use Accelerate; Pillow ships codec libraries. The sampled Darwin bindings use dynamic lookup for Python symbols; none of the surveyed extensions links libpython. No OS floor or dependency closure is certified by this inspection.

## Representation gates

1. **Start with the head and lifetime rules.** Qualify the actual GIL-build `PyObject` and `PyVarObject`, immortal values, inline reference operations, type/size reads, `tp_dealloc`, resurrection, and borrowed references across collection. C-owned references are roots even where C increments inline; an x2 owner must prevent C freeing its storage. A compact header inside an extension's own static object cannot rely on an x2 prefix. GC/managed-dict/weakref accesses *before* `op` must not alias x2's private `MirrorHead`. Establish the allocation/free and tracing rules for C-owned blocks, static objects and subtypes before changing their allocators.
2. **Immutable contents.** Materialize the entire stock payload, not just its sample or helper view: all base-2³⁰ digits, byte contents and terminator, PEP 393 flags, width, inline data and UTF-8 cache, tuple items and hash. Account for builder APIs that fill a not-yet-published object, subtype allocation sizes and reference transfer. Validate raw-pointer lifetimes and every reader, including inline macros compiled with pristine headers. Floats/complexes, statics and already-materialized argument tuples are starting points, not proof for other kinds.
3. **Writable containers.** A list's `ob_item` is a live `PyObject **`, not an array of tagged `Value`s or a snapshot of pins. Give C-visible lists a single authority for size/items/storage. Interpreter and both tiers must follow it or deopt **before** using the old representation. Handle inline stores, resize/reallocation, callbacks, item ownership, cycles and claimed uniqueness. Apply the same rule to bytearray storage and exports, dict and set size/table state, cells, exception fields, managed dicts and weakrefs. A crossing-only refresh is insufficient.
4. **Types, calls and interpreter state.** Verify full static/heap types, `tp_flags`, bases, slots, vectorcall offsets and actual callable pointers, direct descriptor/method fields, module definitions and buffers, the datetime capsule and payloads, and any interpreter/thread/frame/code fields used by the wheels. Struct size/offset agreement does not supply the missing contents or behavior. CPython-private dependencies are not covered by a public-header probe. A private read that x2 cannot satisfy is a blocker, not a reason to fill the field with zero.
5. **Demonstrate each conversion while the loader stays closed.** Compare the same *pristine-header* C field/inline probes with the pinned CPython oracle, including negative cases (mutation, reentry, retained pointers, GC, lost ownership), not just x2 helper paths or `sizeof` tests. Keep source-build and `abi3`/`abi3t` suites green. Measure capibench instruction counts before/after; a read made cheaper by moving maintenance to every Python/JIT write is not a free improvement.

### First converted payload: integers

`crates/capi/src/long.rs` now sizes and fills the whole variable-length base-2³⁰ magnitude;
wide `PyLong_Export` borrows those digits and owns a reference until release. The allocated
extent bounds C-primary construction. The sign/count and cached-small-int bit distinguish
the stock int and bool statics. `t_numbers` links the same `t_numbers_stock.c` object
compiled against the pinned pristine headers into both test modules; the rest of each
module uses the headers of its target. This gates actual stock inline reads, subtype
allocation, multi-digit values, export lifetime and ownership across a callback on both
platforms. A separate control reading only the first digit of `±(2**30+17)` (no
`_PyLong_New` dependency) read 0 on `compat-gBPD06` and 17 on both CPython and the
converted Linux build. This is a per-type result for x2's allocator: an exact C integer
converted to an immediate `Value` still cannot keep a distinct C address through a Python
round trip. It does not qualify a
wheel or justify exposing CPython's suffix.

Separate Linux x86-64 and macOS arm64 runs of a pristine-header TU confirmed the stock compact inlines,
signed multi-limb values, Python and C int subclasses, and wide exported digits retained
through collection. It also distinguished the remaining identity case without dereferencing
a stale pointer: `_PyLong_New(1)` filled with 1301, then `PyModule_AddObjectRef` followed
by a borrowed dict lookup. With the original C reference still live, CPython returned
the same address; x2 returned another. A four-digit value retained its address on both.

### Bytes: choose backing before pointers escape

`ctypes.c_char_p(payload)` and `memoryview(payload)[1:]` can retain the data address
before an extension ever sees `payload`. With both owners live, a pristine-header probe
compared that earlier address, `PyBytes_AsString`, a direct `Py_buffer.buf` and the
sliced buffer (offset one) to stock `PyBytes_AS_STRING`. All four comparisons passed on
CPython and failed on x2 on both native platforms (`compat-idlefd-Ky6lrj` and
`compat-idlefd-arm64-fTPEtE`). Identity and the contents read through
the two valid exports survived a Python callback and collection on **both** runtimes.
The issue is the address, not corruption of the previously acquired data.

Copying immutable contents into a mirror on first C crossing cannot change an address
already observed by C or ctypes. Qualification requires stock-capable backing at or
before the first raw-pointer exposure, including native ctypes and buffer exports, or
a single physical layout from allocation. Construction writes, the trailing NUL, existing
leases and JIT data loads must follow that authority. No bytes mirror change was applied.
The Linux drivers and TUs for bytes and longs are in
`target/scratch/compat-verification/abi-invariants`; these are isolated probes with
test-only names, not retagged wheels.

### Tuple: ownership before the hash slot

On Linux `compat-idlefd-Ky6lrj`, a pristine-header probe constructed a fresh nonempty
tuple with one C reference and called `PyList_Append`. CPython reported a raw count of
2 while the list held it; x2 still reported 1. Stock C code would treat the shared
tuple as unique. A separate probe recorded the tuple's address as a `uintptr_t`,
returned the tuple to Python, kept other same-size tuples' C mirrors alive, collected,
and compared the address on the next C call. CPython returned the original address;
x2 did not, although the Python tuple stayed alive. No saved pointer was dereferenced.
Without the intervening live mirrors, allocator reuse masked the difference.

For a fresh single-item tuple the raw `ob_hash` was −1 on CPython, 1 (the capacity)
on x2. After Python hashed the tuple, the C cache matched only on CPython. The item's
`__hash__` ran once in both. Replacing the capacity field alone would not make the
publication or lifetime cases safe. A cutover must retain backing across **borrowed**
publication and return, preserve the GC's separately known hidden struct-sequence
extent, and update the cache only after successful hashing, without eager callbacks.
Probe sources and drivers: `target/scratch/compat-qualification-Ky6lrj/payload-probes`
on the box. The source-build optimization in ADR 0125 is still active.

## Loader, pip and platforms

Keep `sys.implementation.name = 'x2'`, the `x2-315` bytecode cache tag, and x2's own `SOABI`, `EXT_SUFFIX`, headers and source-build tags. An extra **input** ABI would not make extensions linked to `_PyX2_*` suitable **outputs** for CPython. Do not rename CPython files, change extension precedence globally, or claim to be CPython for dependency markers.

Stock pip 26.2.2 uses `TargetPython.get_sorted_tags()` → `pip._internal.utils.compatibility_tags.get_supported()`, with its own vendored packaging 26.2. Like packaging's `sys_tags()`, it takes the CPython branch only when the interpreter short name is `cp`. Generic ABI derivation reads `EXT_SUFFIX`; giving it a CPython spelling with identity `x2` would yield `x2315-cp315`, not `cp315-cp315`. Conversely, changing `sys.implementation.name` would enable the whole CPython family, change markers and drop normal discovery of x2's own ABI. Changing stand-alone `packaging` would not change pip's vendored resolver. x2's importer adjusts every `packaging.tags` module it loads, stock pip's vendored copy included, to offer `cp3X-abi3` tags (ADR 0175, which replaced the patched pip wheel `tools/build_pip_wheel.py` built); that adds no full-ABI tag.

After qualification, one native capability should govern both finder and direct-spec admission. Keep x2's suffix first; admit only the exact matching `.cpython-315-…so` before the stable suffixes. Reject incompatible versions and `cp315t` before `dlopen`, naming the offending tag. No untagged `.so` admission. Initial targets are GIL, LP64 Linux x86-64 GNU/glibc (the 2.27/2.28 manylinux wheels) and native macOS arm64 (11.0/14.0 wheels). The latter uses `-undefined dynamic_lookup` against x2's executable, not `libpython`. Do not infer compatibility on musl, Linux arm64, Rosetta or free-threaded builds. A test on newer glibc/macOS is not a test of the deployment floor. Retain platform/deployment-tag order within the qualified set.

A narrow addition to x2's `packaging.tags` adjustment (ADR 0175) could exercise those exact tags after the capability is real, without changing output build tags or admitting `cp315-none`, other full ABIs, or untested stable wheels. That would qualify pip **on x2** only. Stock pip needs upstream support for an additional implementation-provided input ABI in its tag selection; `--implementation cp`, `--target`, or a patched installer is not a demonstration of that endpoint.

The Linux 3.15.2 installation bundles a different stock pip (26.3). On frozen `compat-gBPD06`, loading that exact wheel from `ensurepip/_bundled` under `-S` gave first tag `x2315-x2_315_x86_64_linux_gnu-linux_x86_64` and no `cp315-cp315` in `get_supported()`. A stock-suffixed finder probe was refused with the named ABI before opening its file.

## Verified installer boundary

Both reviewed bundled-pip versions (26.2.2 on macOS, 26.3 on Linux) used the narrow stable-ABI
addition of the patched pip wheel (since replaced by ADR 0175). Probes through pip's actual resolver retained x2's own
tag first and `cp314-abi3` in the supported set, without adding `cp315-cp315` or `abi3t`.
In a fresh Linux x2 venv the 13 pinned `abi3` wheel smokes matched CPython and exited zero.
This is evidence for ADR 0078, **not** for stock full-ABI wheels.
## Acceptance

For each qualified platform, create a fresh x2 venv and record the filename, URL and digest selected by `pip install --only-binary=:all:` (no `--abi`/`--platform` override), plus imported extension paths. Reject sdists, repacks, pure wheels and stable-ABI substitutes as evidence for the `cp315-cp315` claim. Run NumPy smoke and its 137-module gate in interpreter, JIT and default modes, the environment scans with GC verification, then representative pandas, SciPy and Pillow suites against CPython. Preserve source builds, all C/Cython/abi3 suites and the 13 stable-ABI wheels. No loader change follows automatically from a single package passing.

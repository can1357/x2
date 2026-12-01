# 0212 — Start-up link layout: libSystem imports bound to their sub-libraries, start-up code ordered first

## Context

Every PLB program runs as a fresh process, so dynamic linking and the first touch of code pages
are part of each time (start-up analysis of the HEAD binary, Apple M4 Max, macOS 27.2):

- **macOS binds.** `x2` imports 635 symbols from libSystem. ld records each as `libSystem/<name>`,
  and dyld resolves it by searching libSystem's export trie and then each of its 39 re-exported
  libraries in order (`libsystem_kernel`, which supplies 185 of them, is the 32nd). That is 45%
  of `x2 --version` (2.84 ms): a C binary with the same 635 imports takes 2.43 ms through the
  umbrella and 1.21 ms with the sub-libraries linked directly (1.07 ms with none). Lazy binding
  does not help (dyld4 binds eagerly). Each linked but unused dylib costs dyld ≈6 µs (a C binary
  with all 39 sub-libraries linked: 1.37 ms; dead-stripped to the 4 it uses: 1.14 ms).
- **Code pages.** Start-up touches 50 code pages (16 KiB) for `--version`, 429 for `empty.py` and
  522 for `empty.js`, out of 1,538 in `__text` (`tools/startup_order/trace.c` on the HEAD binary).
  Each first touch is a page fault: ≈0.8–1 µs (a C binary touching 429 pages of a large `__TEXT`
  section: +0.35–0.45 ms over touching none); macOS maps no neighbouring pages on a fault, so
  only fewer distinct pages help, not adjacency. The 2,945 functions those runs enter (union of
  the workloads) total 2.2 MiB, 137 pages.
- **Linux** (x86-64 and aarch64, glibc). `x2` is linked `-no-pie` (build.rs), so it has no relative
  relocations to apply or pack. rustc links with `-z relro -z now` and calls imports through the
  GOT (`R_X86_64_GLOB_DAT`, not PLT slots; a test binary has 61 `GLOB_DAT` against 4
  `JUMP_SLOT`), so lazy binding would defer almost nothing. ELF has no umbrella libraries, but
  the dynamic loader is most of `x2 --version` on the build box (Xeon, Fedora 44, glibc 2.43):
  4.92 M instructions, of which ≈3 M are `ld.so` relocation and symbol lookup. Almost all of
  that is `libstdc++.so.6`, which only ICU's C++ needs: its 2,954 symbol relocations (2,793
  `R_X86_64_64` for vtables and typeinfo, 1,103 `JUMP_SLOT`, 509 `GLOB_DAT`; it is not linked
  `-Bsymbolic`) are each looked up through the global scope, `x2` first. A C program that only
  links `libstdc++.so` takes 2.58 M instructions against 0.11 M without it, and a C++ program
  using what ICU uses (vtables, `dynamic_cast`, `std::mutex`, `std::condition_variable`,
  `std::call_once`) 2.61 M with the shared library and 0.21 M with `-static-libstdc++`.
  `x2`'s own ≈1,400 symbol relocations (`R_X86_64_64` and `GLOB_DAT` to libc and friends) cost
  ≈0.5 M; libcrypto (ADR 0225) ≈0.5 M. The kernel maps up to 16 neighbouring 4 KiB page-cache
  pages per file fault (`fault_around_bytes`, 64 KiB), so scattered code costs about one fault
  per 64 KiB window touched: ≈1.8 µs each on the build box (Xeon, Linux 7.3; a C binary touching
  193 windows of a large text section: 350–380 µs, 22 windows: 42–44 µs). On the build box's
  binary (mold-linked) start-up enters functions in 31 windows for `--version` and 193 for
  `empty.py`; the JIT workloads below 244 (`jit.py`) and 291 (`jit.js`).

## Decision

1. **Direct libSystem binding on macOS** (`crates/cli/build/libsystem.rs`). The build script reads
   the SDK's `usr/lib/libSystem.B.tbd` (`SDKROOT`, else `xcrun --sdk macosx --show-sdk-path`) for
   the libraries it re-exports for the target architecture and links each one's stub
   (`usr/lib/system/<name>.tbd`) besides libSystem, with `-Wl,-dead_strip_dylibs` so only those
   that define an import stay as dependents. ld then records each import against the defining
   library (`libsystem_kernel/_read`); dyld finds it with one trie lookup.
   - **Build check.** A sub-library is linked only if the build host's copy exports every symbol
     its SDK stub lists for the target (`exports` and `reexports`, without `$ld$` directives):
     `dyld_info -exports <install name>` reads the library's export trie, re-exports included,
     from the shared cache. A library that fails stays behind the umbrella, with a Cargo warning
     naming the symbols. Symbols no library of the host exports (an SDK newer than the host) do
     not count: the umbrella would not find them either. On macOS 27.2 with its SDK all 39 pass,
     and every one of x2's 545 libSystem symbols has a defining sub-library (`_memcpy` binds to
     `libsystem_c`, which re-exports it from `libsystem_platform`).
     Missing or non-v4 stubs, a missing SDK and cross builds (`TARGET` ≠ `HOST`, such as the
     x86-64 build under Rosetta) keep the umbrella. The check reruns when the SDK's umbrella stub,
     `SDKROOT` or `/System/Library/CoreServices/SystemVersion.plist` (an OS update) changes.
   - **Switch.** `X2_LIBSYSTEM_BINDING` = `direct` (default) or `umbrella`. `cargo x dist` and
     `cargo x pgo` set `umbrella` unless the variable is already set, so a distributed binary
     keeps the binding every macOS release honours; the dist owner opts in with
     `X2_LIBSYSTEM_BINDING=direct cargo x dist`. tools/wheels builds packages, not `x2`.
2. **Start-up order** (`crates/cli/build/startup_order.rs`). `crates/cli/startup-order/<target>.txt`
   lists the functions start-up enters, in first-entry order; the build script passes it as
   `-Wl,-order_file` (ld64 and mold's Mach-O linker). On Linux the form depends on the linker,
   which the build script finds the way rustc does: it asks rustc for the link command of an
   empty program with this build's flags and linker (`--print link-args`, which shows rustc's
   default `-B…/gcc-ld -fuse-ld=lld` on x86-64 as well as `-Clinker`, `-fuse-ld=` and `-B`
   choices) and runs that driver with those arguments and `-Wl,--version`:
   - LLD (rustc's default on x86-64 Linux): `--symbol-ordering-file` with
     `--no-warn-symbol-ordering`.
   - GNU ld with `--section-ordering-file` (binutils 2.43+): a script fragment
     `.text : { *(.text.<symbol>) … }`, which places those function sections (rustc and the `cc`
     crate compile with function sections) first in `.text`.
   - mold (the build box's own configuration) and others take no order: the build prints a
     Cargo warning and links unordered. Cross builds (`TARGET` ≠ `HOST`) are not probed.
   - **Generator.** `python3 tools/startup_order/generate.py [--x2 BIN] [--target TRIPLE]` builds
     `tools/startup_order/trace.c` (an injected library that makes `x2`'s code pages
     inaccessible and records each address where execution enters a page, keeping only the last
     page open per thread, two on x86-64, where an instruction can straddle a page boundary;
     it keeps the program from installing SIGSEGV/SIGBUS handlers or blocking those signals),
     runs `--version`, `-S empty.py`, `empty.py`, `hello.py`, `empty.js`,
     `hello.js` and `hello.ts`, then the JIT workloads in `tools/startup_order/workloads/`:
     `compile.py` (one small integer loop, a typical first compile), `jit.py` (root and side
     traces, baseline-compiled functions) and their JavaScript twins, each also with
     `--jit=off --baseline=off`. It maps the addresses to functions with `nm`; a workload's
     compilation set is what it enters that its JIT-off run does not (recorder, optimizer,
     assembler, baseline compiler, installers, what compiled code calls). The list is a sequence
     of blocks arranged so that Python start-up, JavaScript start-up, each language's first
     compile (`compile.py`, `compile.js`) and JavaScript's compilations each occupy one
     contiguous range (the block order is in `generate.py`'s docstring). A callee that sits on its caller's page is
     not seen, so entries of the existing list whose page the run touched are kept, each after
     the first traced function on its page: regenerate with a binary linked with the current
     list (twice after large changes).
   - **The first trace compile.** On the HEAD binary it costs ≈530 µs and ≈137 code-page faults
     (later compiles 80–140 µs). The functions only the JIT runs span 192 pages in a
     `traces3`-style run and 177 in `textwrap.wrap`'s; laid out by the list they span 87 and 103
     (≈50% fewer, by simulation over the HEAD symbol sizes). Faults are not most of the cost: with
     the whole text section mapped in advance (`madvise(MADV_WILLNEED)` before `main`) the first
     compile still takes ≈410 µs with 9–18 faults.
   - **First compile, by block.** A process's first trace compile (a small integer loop, measured in-process with `_x2.instructions()` and `getrusage`) on a later HEAD:
     2.2 M instructions, 125 faults; with the whole text mapped in advance, 1.6 M and 20. The
     text pages it touches beyond a JIT-on run that compiles nothing: 97 on HEAD, 71 with the
     first-entry list, 57 with the blocks (by simulation over the HEAD binary's symbol sizes and
     the tracer's page entries); its functions total 622 KiB, 39 pages, the floor. An explicit
     baseline compile (`_jit.compile_baseline`): 30 → 25 pages, 7 of them its introspection entry,
     which no workload runs. Expected: the first compile's ≈125 faults → ≈85, ≈0.3 M fewer
     instructions [INFERENCE].
   - **Fresh code pages are not worth more.** Across the first compile, `mincore` of `x2`'s
     anonymous mappings shows one new resident page in each JIT reservation (the 16 MiB baseline
     and 32 MiB trace regions): two faults. A larger first mapping, a pre-touched `MAP_JIT`
     range or one region for both tiers would save at most those two (≈2 µs). The other
     ≈18 non-text faults of the first compile are in memory the JIT allocates through `malloc`
     and the GC heap, outside the link layout.
   - **No pre-fault of the JIT's code.** A background thread that maps the JIT range when a
     loop reaches half its hot threshold was measured on a C model (60 text pages): starting the
     thread costs the caller ≈10 µs, and with less than ≈100 µs between the start and the main
     thread's own touches it is slower than plain faults (52–113 µs against 36–50 µs, the two
     threads contending for the same pages). Half of Python's 56-edge threshold is a few
     microseconds of interpretation, so it would be a loss; a synchronous `madvise` costs as much
     as the faults it saves (47–92 µs for 70 pages).
   - Lists for `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu` are checked in. The Linux
     one comes from the build box (the tracer injected with `LD_PRELOAD`), from a Mac:
     `tools/remote.py cargo build --release -p cli`, then
     `tools/remote.py --pull crates/cli/startup-order/x86_64-unknown-linux-gnu.txt python3 tools/startup_order/generate.py --x2 target/release/x2`.
   - **Staleness.** Linkers ignore names the binary does not define, so a stale list places fewer
     functions and never fails a link. Symbol names carry the crate's Cargo metadata hash, which
     depends on the profile: the list matches the profile it was generated from (`release`, which
     `cargo x dist` also builds) and only partly matches others (`pgo`).
3. **Static libstdc++ on GNU/Linux** (`crates/icu/build.rs`). ICU's C++ runtime comes from
   `libstdc++.a` linked into `x2` (`-l:libstdc++.a`, after ICU's archives): the archive named by
   `X2_LIBSTDCXX`, else the one the C++ compiler reports (`-print-file-name=libstdc++.a`).
   Without one, or with `X2_LIBSTDCXX=shared`, `libstdc++.so` is linked as before. The build log
   names the mode either way (a Cargo warning from `icu`). Where the archive is:
   Debian and Ubuntu ship it in `libstdc++-<N>-dev`, which the C++ compiler pulls in; Fedora
   and RHEL in `libstdc++-static`, which is not installed by default (the build box falls back
   without `X2_LIBSTDCXX`). The runtime's symbols stay out of `x2`'s dynamic symbol table (it is
   the `--dynamic-list` of the C API and Node-API), so a C++ extension or Node addon that loads
   `libstdc++.so.6` binds to that library, not to `x2`'s copy; the two runtimes share no objects,
   since ICU's C++ types never cross its C API. Licence: libstdc++ is GPLv3 with the GCC Runtime
   Library Exception, which permits linking it into a binary under any licence when it is
   compiled by GCC or a compatible compiler without a non-GPL plugin, as here.
4. **No other Linux flag changes.** `-z pack-relative-relocs` has nothing to pack in a
   position-dependent executable; `-Bsymbolic` and protected visibility do nothing for an
   executable, whose references to its own symbols the static linker already resolves; `-z
   lazy` defers only `x2`'s 105 PLT slots (and gives up full RELRO), while the libraries it
   loads choose their own binding (Fedora's are `BIND_NOW`: relinking a test with `-z lazy`
   changed nothing); the dynamic symbol table is already the C API and Node-API lists; the hash
   table is GNU hash only.

## Consequences

- macOS: `dyld_info -fixups x2 | grep -c ' libSystem/'` drops from 635 to 0 and the binary
  depends on the 14 sub-libraries it binds to besides libSystem; `x2 --version` is expected
  ≈1.0–1.3 ms faster (2.84 → ≈1.5–1.8 ms best-of-N in a `posix_spawn` harness), as is every other
  launch. A C binary with x2's 635 libSystem binds linked this way: 2.46–2.71 ms → 1.50 ms.
- `-dead_strip_dylibs` also drops `libiconv.2.dylib`, which `x2` links but never binds to: an
  extension that left `iconv_*`
  undefined for flat-namespace lookup would no longer find them in the process (CPython's own
  `python3` does not provide them either).
- A binary built with direct binding fails to launch on a macOS that moved one of its imports to
  another sub-library ("symbol not found"). The check makes this a property of the build host's
  OS: fine for binaries run where they are built, which is why distributed builds default to the
  umbrella.
- Start-up order: expected ≈300 fewer page faults for `empty.py` and `empty.js` (≈0.25 ms each),
  ≈45 for `--version` (≈0.04 ms) [INFERENCE from the fault cost and the traced function sizes].
  On Linux with LLD or GNU ld, simulated over the build box binary's symbol sizes with the
  checked-in list: `--version` 31 → 1 fault-around windows (≈0.05 ms), `empty.py` 193 → 22
  (≈0.3 ms), `jit.py` 244 → 56 and `jit.js` 291 → 83 (≈0.35 ms each) [INFERENCE: window counts
  simulated, fault cost measured; the workloads are the list's own, so other programs gain
  less]. A mold-linked build gains nothing.
- Linux: static libstdc++, measured on the build box (`perf stat -r 30`, `instructions:u`; the
  same tree built both ways): `x2 --version` 4.92 M → 1.75 M instructions, empty `.py`
  21.80 M → 18.62 M (wall 9.64 → 8.60 ms), empty `.js` 38.68 M → 35.50 M (14.84 → 13.06 ms);
  `ld.so`'s symbol relocations 3,967 → 1,178. The dynamic symbol table is unchanged apart from
  libstdc++'s own imports. A C extension, a C++ extension (exceptions, RTTI, `iostream`, bound to
  `libstdc++.so.6`), x2's own C modules (`sqlite3`, `ssl`, `_ctypes`, `decimal`), a C++
  Node-API addon and ICU through `Intl` behave the same with both binaries. A machine without
  `libstdc++.a` builds the old way and says so in the build log.
- Symbol renames erode the order list until it is regenerated; layout never changes behavior.

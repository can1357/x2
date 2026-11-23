# ADR 0186: `Intl` over ICU4C, as Bun links it

## Context

Bun 1.4.4 implements `Intl` (ECMA-402) with JavaScriptCore, whose `Intl*` classes are a thin
layer of option processing and locale negotiation over ICU's C API. The roadmap
(`docs/roadmap/bun-compat.md`) requires x2 to print what Bun prints, across locales, time
zones and options. Bun's ICU differs by platform:

- macOS: the system `/usr/lib/libicucore.A.dylib` (Apple's ICU, 78.1 on the reference machine),
  with the data in `/usr/share/icu/icudt78l.dat`.
- Linux and Windows: ICU 78.3 (oven-sh/WebKit `icu/source.json`), linked statically. Its
  data is ICU's full package without converters, transliterators, StringPrep profiles,
  confusables, character names and most rule-based number formats (WebKit's `Dockerfile`).

The alternatives considered:

- **ICU4X** (crates 2.3 are in the registry): no list, relative-time, display-name, unit,
  currency, compact or duration formatting outside `icu_experimental`, and its date-time
  pattern selection is not ICU4C's `DateTimePatternGenerator`, so arbitrary option bags format
  differently. Byte parity is out of reach; the compiled data adds 10–20 MB.
- **Own algorithms over CLDR JSON**: a reimplementation of ICU; it would never match.

## Decision

1. x2 ports JSC's `Intl` (oven-sh/WebKit d6375c72, the revision Bun 1.4.4 builds) and calls
   the same ICU C functions with the same arguments, so ICU produces the output.
   - The class layer (option reads in JSC's order, locale negotiation, resolved options, the
     constructor shapes) is TypeScript in `lib/ts/internal/intl.ts` and `lib/ts/internal/intl/`.
   - ICU calls are natives of the `internal:icu` module (`crates/vm/src/js_runtime/intl/`). Each
     native has a typed entry (ADR 0184), takes converted primitives, never runs guest code, and
     answers `undefined` on ICU failure so the JS side throws JSC's message for that call site.
   - The global `Intl` is lazy: nothing loads until a program uses it.
2. The `icu` crate (`crates/icu`) declares the C API by hand: the functions JSC uses, ICU's
   enums as `i32` constants, opaque handles. There is no bindgen and no C++.
3. macOS links the system `libicucore`. Apple ships no headers, but its unrenamed C symbols are
   the stable API JSC itself uses there. The binary grows by nothing, the library is already in
   the dyld shared cache, and output matches Bun's on the same machine.
4. Elsewhere `crates/icu/build.rs` builds ICU 78.3 from its source release:
   - It compiles `common` and `i18n` with the `cc` crate (now with its `parallel` feature, which
     adds `jobserver` as a build dependency) into static libraries, with `U_DISABLE_RENAMING`
     and Bun's `UCONFIG_NO_LEGACY_CONVERSION`.
   - It filters `icudt78l.dat` as Bun does (a Rust rewrite of the package's table of contents,
     equivalent to `icupkg -r`).
   - It embeds the package under ICU's entry point `icudt78_dat` with `.incbin`.
   - The source is not vendored. `build.rs` downloads the pinned tarball once into a cache
     (`X2_ICU_CACHE`, default `$XDG_CACHE_HOME/x2` or `~/.cache/x2`) and checks its SHA-256.
     `X2_ICU_SOURCE` names a local tarball or extracted tree for offline builds.
   - `X2_ICU_STATIC=1` selects this path on macOS too, to test it there.
5. Platform behavior JSC selects by build follows Bun's build. One example: Bun on macOS
   resolves primary time zone names with `ucal_getCanonicalTimeZoneID` only, while Linux asks
   `ucal_getIanaTimeZoneID` first.
6. The default locale is `en-US`, because Bun's runtime never adopts the environment's locale.
   The default time zone is ICU's host zone; writes to `process.env.TZ` and bun:jsc
   `setTimeZone` override it. `Date` takes its local offsets and zone names from the same ICU
   calendar, as JSC's `DateCache` does.

## Consequences

- Output matches Bun's wherever both link the same ICU. Bun's own Linux snapshots
  (`test/js/web/intl`) are pinned to ICU 78.3 and skipped on macOS, and x2's are the same.
- Linux and Windows builds compile about 450 C++ files once, and the binary grows by the ICU
  code (about 4 MB) plus the filtered data (about 30 MB, uncompressed).
- The first build needs network access unless `X2_ICU_SOURCE` is set.
- A JSC upgrade in Bun means re-porting the changed `Intl*` files. An ICU or CLDR upgrade means
  changing the pin in `build.rs`; the system library on macOS moves with the OS, as Bun's does.

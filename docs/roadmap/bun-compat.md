# Bun compatibility roadmap

Goal: run omp ([oh-my-pi](https://github.com/can1357/oh-my-pi)) and its test suite on `x2` with Bun's semantics, measured by
Bun's own test suite. The reference is Bun 1.4.4 (tag `bun-v1.4.4`, commit `38afee6c`). The
inventories behind every number here are in `target/bun-api/`. `surface.json` is Bun's
runtime and declared surface: 111,263 (module, path) items across 97 modules. `used.json` is
what omp's 7,320 source files reference: 2,296 items, about 783k references, and all of them
exist in Bun.

## Rules

- **A namespace is all or nothing.** Starting work on a module (`node:fs`, `bun`, `bun:sqlite`, …)
  commits to the whole module. It is done when two things hold:
  - x2 exposes every **runtime** export Bun 1.4.4 has for it (every path in `surface.json`
    tagged `runtime`), with Bun's behavior.
  - Every borrowed test file for it passes, apart from a reviewed `xfail` list.
  An export that exists in x2 but has unimplemented branches counts as missing.
  Subpath modules (`node:fs/promises`, `node:stream/web`) go with their parent.
- **Globals go by class.** Touching a global class or function finishes that class: every static
  member, prototype member and accessor. The global object as a whole is not gated.
- **Tests come from upstream, pinned.** Use:
  - Bun's tests: `test/js/node/<module>`, `test/js/bun/<feature>`, `test/js/web/<feature>`,
    `test/napi`, `test/js/sql`, `test/js/valkey`, `test/bundler`.
  - Node's own tests that Bun vendors (`test/js/node/test/{parallel,sequential}`, 3,747 files).
    Bun only vendors the ones that pass on Bun, so each one is a requirement, not a stretch goal.
  - test262, for the ECMAScript built-ins, which Bun's suite does not cover.
- **Every native is JIT-visible.** A native function or accessor ships with a fast-call
  declaration (see "JIT-visible natives"), or with a one-line reason it cannot have one (it
  runs JS callbacks or inspects frames). This applies equally to natives that already exist.
- **xfail entries name a reason.** Valid reasons:
  - The test checks JSC/Bun internals with no x2 meaning (`bun:internal-for-testing`,
    JSC heap object counts).
  - The test needs another platform (Windows).
  - The test is about the Bun CLI outside the runtime (`bun install`, `bun create`).
  A missing feature is never a valid reason.

## Measuring

`cargo x bun-compat [namespace ...]`, built in P0, reports two numbers per namespace:

- **Surface coverage:** x2's runtime export paths, enumerated by
  `target/bun-api/x2-enum.js`, against Bun's `runtime` paths, with the list of what is missing.
- **Test results:** pass / fail / xfail of the borrowed files, run under x2.

A namespace is complete at 100% surface coverage and 0 failures. Completed namespaces join the
regression gate, so later work cannot break them. The current build fails to start any JS
program (`TypeError: cannot create 'js.RegExp' instances`, from in-flight work). Coverage for
the "partial" rows below will be measured once P0 lands.

## JIT-visible natives (applies to every phase)

**Today.** A trace reaches a native in one of four ways:

- **Generic `CALLG`, the full switch.** The backend writes every snapshot slot back,
  publishes `th.pc`/`th.base`, and the interpreter steps the `CALL`; after it, every value is
  reloaded (`docs/design/jit-c-calls.md` §1).
- **`MethodDef.trace` through `TRACE_NATIVE`.** A non-reentrant body called from the trace,
  still with boxed `Value`s and a dispatch inside the helper.
- **Hand-written lowerings.** `MethodDef.intrinsic` and `JsLeaf`
  (`crates/vm/src/js_runtime/trace_leaf.rs`) turn a recognized builtin into IR.
- **`TRACE_FOREIGN`/`TRACE_CDIRECT`** for C API functions.

None of the JS runtime's roughly 250 native definitions has a trace body. Apart from the 30
`JsLeaf` builtins (Math, a few Array/String/Object methods, Map/Set get/set/has), every JS
native call from a trace pays the full `CALLG` switch.

**How JSC and Bun avoid it.**
- **Intrinsics:** JSC's DFG/FTL have per-builtin lowerings, the equivalent of `JsLeaf`.
- **DOMJIT:** a native carries a typed signature (unboxed int32/double/cell/typed-array
  arguments) and declared heap effects. The optimizing tiers then call the C function directly
  and can common-subexpression-eliminate or hoist it. Bun extended DOMJIT with typed-array
  arguments and more effect kinds, and first used it for `bun:ffi`'s `ptr()` and
  `TextEncoder.encodeInto` ([Bun v0.1.9](https://bun.com/blog/release-notes/bun-v0.1.9)).
- **Builtins written in JS:** inlined like user code.
- **`bun:ffi`:** generates C and compiles it at run time into one binding per symbol that
  converts between JS and C values ([bun:ffi](https://bun.com/reference/bun/ffi)).

**x2's contract: one declarative native signature.** Built in P1 and used by every phase
after it.
- A `MethodDef` (function, method or accessor) may carry a `NativeSig`. It has three parts:
  - **Argument kinds:** `i32`/`u32` (ToInt32/ToUint32 of a number), `i64`, `f64`, `bool`,
    `ptr`, exact `str`, a typed-array or ArrayBuffer `(data, len)` pair, or a boxed `Value`.
  - **A result kind.**
  - **An effect set:** pure / reads heap regions / writes heap regions / allocates / may throw.
    "Runs JS" or "inspects the frame" is not allowed in a fast call.
- It also carries a typed entry point with the C ABI over the unboxed values.
- **Recorder.** At a guarded callee with a `NativeSig` whose argument types the trace already
  knows (or guards), it emits one typed call IR instruction instead of `CALLG`: no write-back,
  no `pc` publication unless the effects need it, and the result unboxed.
  - Pure and reads-only calls take part in CSE and loop-invariant hoisting by their regions.
  - A throwing call exits through its snapshot as `ERRCHK` does today.
- **Baseline tier.** It checks the argument tags inline and calls the typed entry directly; any
  other tags take the generic path.
- **Interpreter.** It keeps calling the boxed body. The typed entry and the boxed body must
  agree, and a test runs both on every tier.
- **`JsLeaf` and `intrinsic` stay** for builtins that lower to IR operations (`Math.sqrt` is
  `FPM_SQRT`, not a call). Leaves that are only a call move to `NativeSig`.

**Retrofit (part of P1).** The existing JS natives get signatures, in order of omp's use:

| Group | omp refs |
|---|---|
| `Array` | 87k |
| `String` | 44k |
| `Promise` | 42k |
| `JSON` | 18k |
| `Map` | 16k |
| `Math` | 15k |
| `Date` | 14k |
| `Set` | 10k |
| `Object` | 8k |
| `Number` | 6k |
| typed arrays | 5.5k |
| `RegExp` | 4k |
| `TextEncoder`/`TextDecoder` and `Buffer` | 6.9k |

The natives behind `lib/ts/node` and `lib/ts/internal` get them too: the TypeScript code is
traced like user code, but the Rust natives it calls are not.

**Evidence per native group.** For a JS micro snippet (`bench/micro/*.js`), `cargo x profile`
must show the call in the trace listing as a typed call, not `CALLG` or `TRACE_NATIVE`. Its
`cargo x micro --lang=js` ratio is recorded in the namespace's completion note.

## P0 — Test harness and gates

Everything after this depends on running Bun's tests under x2.

| Namespace | Bun runtime paths | omp items / refs | Tests |
|---|---|---|---|
| `bun:test` | 407 | 114 / 340,596 (3,676 imports) | `test/js/bun/test` 93, `test/cli/test` 18 |

1. **`bun:test`, complete.** This covers:
   - `describe`/`test`/`it` with `.each`, `.only`, `.skip`, `.todo`, `.if`, `.failing` and
     `.concurrent`; hooks; timeouts.
   - `expect` with every matcher, asymmetric matchers, `.resolves`/`.rejects`/`.not`,
     `expect.extend`, `expect.assertions`, snapshots (file and inline) and `expectTypeOf`.
   - `mock`/`jest.fn`/`spyOn`/`mock.module`/`mock.restore`, fake timers and `setSystemTime`.
   - The `bun test` runner: discovery honoring bunfig `[test]`, `-t` filters, `--bail`,
     `--timeout`, preloads, reporter output and exit codes.
2. **Harness shims.**
   - `test/harness.ts`: `bunExe`, `bunEnv`, `tempDir`, `tempDirWithFiles`, `isWindows`, …
     `bunExe()` resolves to a Bun-compatible front end of x2: `<exe> file`, `run`, `-e`,
     `test`, plus the env and argv Bun's tests rely on.
   - Node's `test/common` (`mustCall`, `mustNotCall`, fixtures) must load unchanged.
3. **Fetching.** `corpus/tools/bun_suite.py` fetches `test/` at the pinned commit into
   `target/corpus-cache/bun/<rev>/`, the same way `micro_plb.py` fetches PLB. It keeps one
   manifest per namespace (test files and fixtures), with xfail lists in `corpus/bun/*.xfail`.
4. **`cargo x bun-compat`.** The two reports above, plus the regression gate.

**How it is exposed.** `x2` takes Bun's commands when the first argument is one of them:
`x2 test [flags] [filters|paths]` is `bun test`, `x2 run FILE`, `x2 -e CODE` and `x2 -p
CODE` behave as Bun's, and `x2 FILE.js` runs a file (crates/cli/src/main.rs). `bun:test` is
`lib/ts/bun/test.ts` over `lib/ts/internal/bun/test/*` (the runner is `cli.ts`, `collect.ts`
and `run.ts`); the error printer is `lib/ts/internal/bun/print-error.ts`. Test files see
`describe`, `test`, `expect` and Bun's other injected names as non-enumerable globals, where
Bun's transpiler binds only the names a test file uses. `--isolate` runs each file in a worker
`x2 test` process and sums their results; `--randomize` reproduces Bun's order for a seed
(`internal/bun/test/random.ts`); under `GITHUB_ACTIONS` the reporter writes Bun's `::group::`
and `::error` workflow commands. `x2 test` does not provide `--coverage`, `--changed`,
`--parallel` or `--timings` (they need a coverage profiler, git and a worker pool) and refuses
them. `cargo x bun-compat` runs each file with the environment Bun's CI gives it (forced
colors, `GITHUB_ACTIONS`, `CI`, a temporary directory of its own). A `node:` namespace also
borrows the Node tests Bun vendors in `test/js/node/test/{parallel,sequential}` (by file-name
prefix, `bun_suite.NODE_TESTS`); they run as Bun's runner runs them, `x2 run <gating flags of
the file's "// Flags:" line> FILE` (`x2 test` for `node:test` files), and exit status 0
passes. `--markdown PATH` writes the passing files and every failure's first error line.
`bun_suite.py` takes Bun's test-file rule literally, which finds 80 files in
`test/js/bun/test`. An xfail file is named
after its namespace with `:` written as `-` (`corpus/bun/bun-test.xfail`); each entry ends
with `# <reason>: <detail>`, `<reason>` being `jsc-internals`, `windows` or `bun-cli`.
5. **omp's dependency closure.** Extend `target/bun-api/pi-usage.ts` to the npm packages omp
   loads at runtime (OpenTelemetry, zod, …). New namespaces found there join their phase.

## P1 — `bun:ffi` and the native-call contract

`bun:ffi` comes first because a user-declared C signature is exactly the `NativeSig` contract
with nothing in between. It forces the typed call IR, the effect model and the baseline path
into existence on a small namespace with an exact oracle: the C function's result.

| Namespace | Bun runtime paths | omp items / refs | Tests |
|---|---|---|---|
| `bun:ffi` | 181 | 21 / 170 | `test/js/bun/ffi` 6, plus `js/bun/jsc` DOMJIT cases that use `ptr` |

1. **`NativeSig` and the typed call.**
   - In the JIT: the IR instruction, its effects in the optimizer (CSE, loop-invariant
     hoisting, deferred stores, write-back elision), arm64/x64 lowering for the C calling
     convention, and `--jit-dump` listing support.
   - The baseline tier's direct-call path.
   - An ADR and a contract section in `docs/contracts/jit.md`.
2. **`dlopen`/`CFunction`/`linkSymbols`.**
   - Compiled code calls C symbols directly when both the declared signature and guarded
     values permit it. Otherwise, a boxed typed entry marshals the values when they fit in
     registers; larger signatures take the generic call path. Node-API types are rejected.
   - Interpreter and generic calls go through one hand-written call trampoline: Rust converts
     the boxed arguments and the asm routine `x2_ffi_call` places them per the platform C
     calling convention. No C is compiled at run time (ADR 0198).
3. **Pointers and memory.**
   - `ptr`, `read.*` (`u8` … `f64`, `ptr`, `intptr`), `toArrayBuffer`, `toBuffer` and `CString`
     are natives with signatures. In traces, `read.*` becomes an IR load and `ptr` a field read
     of the typed array's data pointer (Bun's DOMJIT case).
4. **`JSCallback`.**
   - Each callback gets a small machine-code entry stub that jumps into a shared asm
     trampoline, which hands the registers to Rust (ADR 0198); `threadsafe` callbacks go
     through the JS host; `close()`.
   - Callback functions can't take fast calls, because they run JS.
5. **`cc`, `viewSource`, `FFIType`, `suffix`.** x2 compiles no C: after Bun's option
   checks `cc` always throws `ERR_FFI_CC_DISABLED`, as `bun --no-ffi-cc` does (ADR 0198).
   `viewSource` shows symbol declarations or notes that callbacks have no C source.

**Gate.** `test/js/bun/ffi` passes on all three tiers. A loop calling a `dlopen`ed `add(i32, i32)`
shows the typed call in the trace listing, with nothing written back. On `cargo x micro`, FFI
calls and `read.*` must not be slower than Bun's.

## P2 — Loader and language (no namespace; Bun's module semantics)

omp cannot load without these:

- **`import.meta`.** `dir` (451 uses), `url` (94), `main` (61), `path` (15), `resolve` (8),
  `dirname`/`filename` (5), plus `file`, `require` and `env`.
- **Import attributes and loaders.** `with { type: "text" }` (507), `"json"` (49), `"file"` (4),
  and bunfig `[loader]` mappings (`.md`, `.py`, `.lark` → text).
- **bunfig.toml.** `[loader]`, `[test]`, `[run]`.
- **ESM semantics.** Live bindings. x2 currently copies values for re-exports and `export … from`.
  Cyclic module graphs, ESM/CJS interop as Bun does it (`require` of ESM, `module.exports` ↔
  `default`), and dynamic `import()`.
- **Type-only requests.** `export { type T } from "m"` has no runtime dependency;
  `export {} from "m"` still evaluates `m`, and a mixed re-export links its value names.
- **Runtime plugins.** File dispatch starts when a file-namespace hook or virtual factory
  can use it. Named-namespace hooks alone do not intercept disk files. Registration and
  `clearAll()` take effect immediately; no resolution answers are cached.
- **Resolution.**
  - `node_modules` with the hoisted linker, workspaces, `package.json` `exports`/`imports`
    with the `bun` condition.
  - `tsconfig` `paths`/`baseUrl`, extension rules, `.tsx`/JSX (126 omp files).
  - `Bun.resolve`/`resolveSync` semantics.
- **Gate tests:**
  - `test/js/bun/{resolve 41, module-graph 8, import-attributes 1, typescript 1, plugin 2}`
  - `test/bundler/transpiler` 25 (transpiler semantics only)
  - the runtime subset of `test/cli/run` 44
  - the matching cases from `test/regression/issue` (432 files, triaged per namespace)

## P3 — Foundation namespaces

Every later namespace depends on these. In the tables below:

- **Tests** = Bun's own files / vendored Node files.
- **x2 today**: "partial" means a module file exists in `lib/ts/node`; its coverage is not yet
  measured.

| Namespace | Bun runtime paths | omp items | omp refs | Tests | x2 today |
|---|---|---|---|---|---|
| `node:events` | 195 | 3 | 13 | 1 / 9 | partial |
| `node:buffer` | 603 | (global `Buffer`: 33) | (5,418) | 0 / 64 | partial |
| `node:string_decoder` | 17 | 0 | 0 | 1 / 3 | — |
| `node:util` + `util/types` | 430 + 89 | 12 | 525 | 19 / 28 | partial |
| `node:path` + `posix` + `win32` | 120 ×3 | 15 | 17,601 | 19 / 19 | partial |
| `node:os` | 297 | 30 | 2,231 | 1 / 5 | partial |
| `node:url` | 127 | 2 | 142 | 18 / 15 | partial |
| `node:querystring` | 15 | 0 | 0 | 0 / 4 | partial |
| `node:punycode` | 17 | 0 | 0 | 0 / 1 | partial |
| `node:assert` + `assert/strict` | 172 + 132 | 9 | 101 | 6 / 18 | partial |
| `node:timers` + `timers/promises` | 27 + 13 | 7 | 197 | 1 / 60 | partial |
| `node:process` (and the `process` global) | 885 | (global: 36) | (16,125) | 19 / 85 | partial |
| `node:console` (and `console`) | 219 | 3 | 3 | 3 / 16 | — |
| `node:diagnostics_channel` | 27 | 0 | 0 | 1 / 35 | — |
| `node:module` | 379 | 3 | 26 | 8 / 27 | partial |

## P4 — Native addons, filesystem, streams, terminal

omp loads `@oh-my-pi/pi-natives`, an N-API addon, from 360 files, so it cannot start until
Node-API works.

**N-API (an ABI, not a namespace).**
- The Node-API C ABI over x2's object model, like the CPython C API in `crates/capi`.
- `process.dlopen`, `require("*.node")`, the libuv subset addons call (`uv_*`), finalizers and
  references, thread-safe functions on the JS host.
- Gate: `test/napi` (66 node-napi-tests plus `napi.test.ts`, `uv.test.ts`,
  `napi-finalizer-delete-ref`, `napi-value-ffi`), run against the real `pi-natives` build.

| Namespace | Bun runtime paths | omp items | omp refs | Tests | x2 today |
|---|---|---|---|---|---|
| `node:fs` | 674 | 117 | 7,399 | 26 / 340 | partial (ADR 0183: async completion; the callback `watch`/`watchFile`/`unwatchFile` and the `utimes`/`futimes`/`lutimes` family, sync and callback forms) |
| `node:fs/promises` | 213 | 47 | 6,921 | 26 / 34 | 213/213 runtime paths on Darwin; `cargo x bun-compat node:fs/promises` runs the 46 pinned filesystem cases (ADR 0183) |
| `node:stream` + `promises` + `web` + `consumers` | 721 + 5 + 171 + 13 | 30 | 372 | 3 / 234 | — |
| `node:zlib` | 657 | 20 | 82 | 9 / 62 | partial |
| `node:readline` + `readline/promises` | 118 + 48 | 17 | 118 | 7 / 22 | — |
| `node:tty` | 141 | 12 | 220 | 0 / 3 | partial (`isatty`, `ReadStream` and `WriteStream`, which `process.stdin` and `process.stdout`/`stderr` are on a terminal) |

The web streams globals (`ReadableStream`, `WritableStream`, `TransformStream`, the reader,
writer and controller classes, the queuing strategies, `CompressionStream`,
`TextEncoderStream`) are finished class-complete here. They share their implementation with
`node:stream/web`.

Done ahead of P4 with the Fetch body classes they need (ADR 0189): the streams, `TextEncoderStream`/
`TextDecoderStream`, `CompressionStream`/`DecompressionStream` (gzip, deflate, deflate-raw, brotli,
zstd), `Blob`, `File`, `Headers`, `FormData` and `Response` live in `lib/ts/internal`
(`webstreams/`, `blob.ts`, `fetch/`), re-exported by `internal:web`. `crates/cli/tests/data/web_streams/`
compares them with recorded Bun output on all three tiers. `Request`/`fetch` reuse
`internal:fetch/body` unchanged; `Bun.file` adds a file-backed `BlobStore`.

## P5 — The `bun` namespace (the `Bun` global and `import … from "bun"`)

The largest namespace: 874 runtime paths under 120 top-level names, 2,809 with the declared
types. omp uses 309 items with 17,410 references, plus 11,343 references to `Bun` itself. Under
the all-or-nothing rule this includes the bundler, the SQL/S3/Redis clients and WebView. The
milestones below are ordered by omp's use. The namespace is done only after the last one.

| Milestone | Members | omp refs | Tests |
|---|---|---|---|
| a. Files | `file`/`BunFile`, `write`, `FileSink`, `stdin`/`stdout`/`stderr`, `mmap`, `ArrayBufferSink`, `readableStreamTo*`, `concatArrayBuffers`, `peek` | ~6,000 | `js/bun/io` 3, file cases in `js/bun/util` |
| b. Processes | `spawn`/`spawnSync`/`Subprocess`/`SyncSubprocess`, `$` (the whole Bun shell language), `which`, `Terminal`, `argv`, `main`, `cwd`, `env`, `isMainThread` | ~5,300 | `js/bun/spawn` 47, `js/bun/shell` 44, `js/bun/terminal` 3 |
| c. Utilities | `sleep`/`sleepSync`, `nanoseconds`, `stripANSI`, `stringWidth`, `sliceAnsi`, `wrapAnsi`, `color`, `enableANSIColors`, `inspect`, `deepEquals`, `deepMatch`, `escapeHTML`, `hash`/`CryptoHasher`/`SHA*`/`MD4`/`MD5`/`sha`, `password`, `randomUUIDv5`/`v7`, `Glob`, `semver`, `gzipSync` and the other `*Sync`/zstd codecs, `fileURLToPath`/`pathToFileURL`, `indexOfLine`, `allocUnsafe`, `gc`, `shrink`, `generateHeapSnapshot`, `version`/`revision`, `unsafe`, `openInEditor` | ~3,200 | `js/bun/util` 62, `js/bun/glob` 6, `js/bun/crypto` 3, `js/bun/console` 4, `js/bun/bun-object` 2, `js/bun/gc` 2, `js/bun/perf` 2 |
| d. Data formats | `YAML`, `TOML`, `JSON5`, `JSONC`, `JSONL`, `XML`, `markdown`, `Image`, `Archive` | ~760 | `js/bun/{yaml 3, toml 2, json5 2, jsonc 3, jsonl 1, xml 2, md 6, image 4, ini 1}` |
| e. Servers and sockets | `serve`/`Server`/`ServerWebSocket` (routes, static files, WebSocket upgrade, TLS), `listen`/`connect` (TCP, TLS, Unix), `udpSocket`, `dns`, `fetch` extensions, `FetchSession`, `Cookie`/`CookieMap`, `CSRF`, `cron`, `secrets` | ~1,700 | `js/bun/http` 74, `js/bun/websocket` 12, `js/bun/net` 11, `js/bun/udp` 3, `js/bun/dns` 3, `js/bun/cookie` 5, `js/bun/cron` 4 |
| f. Clients | `SQL`/`sql`/`postgres`, `RedisClient`/`redis`, `S3Client`/`s3` | ~80 | `js/sql` 89, `js/valkey` 15, `js/bun/s3` 22 |
| g. Toolchain | `Transpiler`, `build` (bundler: JS, CSS, HTML, `--compile`, plugins, `ModuleGraph`, `embeddedFiles`, `isStandaloneExecutable`), `plugin`, `registerMacro`, `FileSystemRouter`, `resolve`/`resolveSync`, `WebView`, `FFI` | ~330 | `js/bun/{transpiler 11, css 20, module-graph 8, sourcemap 5, compile 2, plugin 2, webview 5}`, `bundler/*` (~100 files) |

The CLI version gate uses `Bun.semver.order`; both `order` and `satisfies` are available
through `Bun.semver` and the named `bun` export. Configuration readers also have `JSONC`,
`YAML` and `TOML`, and session logs `JSONL` (`parse`, `parseChunk`). TOML date/time values use
Python's date/time types, not JS Temporal. These exports do not mark the `bun` namespace
complete.

`YAML.parse` scans ordinary block mappings and sequences with single-line scalars directly
into JS objects and arrays. If the whole document does not match, the general YAML grammar
handles it, including flow collections, aliases, tags, multiline content and diagnostics.
Both paths use the same native plain-scalar resolver.

`Bun.hash` and `Bun.hash.wyhash` share a seeded native Wyhash implementation with the
test runner. The offline package cache uses a different, older Wyhash algorithm; the two
are not interchangeable.

`Bun.deepEquals` and the named `deepEquals` export are the same native function. A named
import binds to the native module so it sees replacements without resolving the re-export
on every call. The comparator walks
plain data, cycles, Map/Set entries and private binary views directly. Non-enumerable
symbol data properties of an ordinary record are skipped in enumeration, but still answer
a loose lookup from a visible symbol on the other side. Comparisons that need JS property
access or Python equality use the shared semantic comparator. `bun:test`
still interprets asymmetric matchers. Run `target/release/x2 bench/bun_deep_equals.js`
to time equal and late-unequal pairs without including object construction.

`Bun.build` can minify JavaScript, run per-build JS plugins, split ESM entry points and
dynamic imports, bundle CSS Modules and HTML entry points, and emit Wasm as a binary asset.
`compile` targets the running x2 platform on macOS and Linux; it does not produce another
platform's executable or JavaScriptCore bytecode. JS plugins support virtual namespaces and
deferred loads, not native `onBeforeParse` add-ons. This is not a full Bun bundler conformance claim.

Milestones e and f depend on P7's socket reactor; g is a bundler implementation and the single
largest work item in this roadmap. Of e, `Bun.serve` runs over `node:http` on that reactor:
`fetch`/`error` handlers, streamed request and response bodies, `idleTimeout`, Unix sockets and
the `Server` members except WebSockets; `websocket`, `routes`, `static` and `tls` throw
`ERR_NOT_IMPLEMENTED` (internal:bun/serve).

## P6 — `bun:` modules

| Namespace | Bun runtime paths | omp items / refs | Tests | Notes |
|---|---|---|---|---|
| `bun:sqlite` | 131 | 22 / 4,657 | `js/bun/sqlite` 3 | Built on the SQLite engine behind x2's `_sqlite3` |
| `bun:jsc` | 75 | 21 / 38 | `js/bun/jsc` 18, `jsc-stress` 3 | `serialize`/`deserialize` (structured clone), `heapStats`, `memoryUsage`, `setTimeZone`, `drainMicrotasks`, `profile`, … Each JSC concept gets a defined x2 meaning; only internals with no counterpart are xfailed |

**`bun:jsc` in x2** (lib/ts/bun/jsc.ts, natives in `internal:jsc`, crates/vm/src/js_runtime/jsc.rs;
guest fixtures in `crates/cli/tests/data/bun_jsc/`, sampling-report checks in `crates/cli/tests/bun_jsc.rs`). The module doc defines each export; in short:

- **GC and heap.** `gcAndSweep`/`fullGC` run a full collection of crates/gc, `edenGC` a minor
  one; all return `heapSize()`, the live heap bytes. `heapStats()` comes from
  `_x2.heap_census()` (objects by x2 type name, slot and buffer bytes) and the collector's
  committed and external bytes. Protected objects are x2's permanent roots: the global object
  and `sys.modules`. `memoryUsage()` is RSS now and at peak, the collector's committed bytes now
  and at peak, and major page faults. JSC's `mimalloc` statistics have no counterpart.
- **Tiers.** Traces of the tracing JIT stand for DFG/FTL compiles: `numberOfDFGCompiles` counts
  installed traces of a function's code, `reoptimizationRetryCount` its recording/install aborts,
  `totalCompileTime` the milliseconds spent optimizing and assembling them (the engine's per-code
  `CodeCounters`). `noFTL` = no traces in that code (`JitPolicy::NO_TRACE`), `noInline` = never
  inlined into another trace, `noOSRExitFuzzing` = exempt from `--deopt-stress`,
  `optimizeNextInvocation` = the next call trips the entry hot counter.
- **Values.** `serialize`/`deserialize` (internal:serialize) write and read JSC's
  SerializedScriptValue v14 wire format, byte-identical to Bun's for the shared types.
  `isRope` = a string built by concatenation. `jscDescribe`/`jscDescribeArray` describe the x2
  object (type, address, size). `setTimeZone` validates the zone, sets `TZ` and runs `tzset`.
  `drainMicrotasks` is a microtask checkpoint. `get`/`setRandomSeed` restart `Math.random`.
- **Sampling profiler.** One sampler per thread (`vm::stack_sampler`), shared by `profile` and
  `startSamplingProfiler` like JSC's per-VM one: a timer posts a poll bit
  (`POLL_STACK_SAMPLE`) and the thread records its stack at the next safepoint, nothing while
  the event loop idles. `samplingProfilerStackTraces()` drains (JSC's `stackTracesAsJSON`
  clears), `profile` pauses and clears after its callback. Reports keep JSC's layout without its
  tier breakdown, frames have category `x2`.
- **Absent facilities, as in a JSC build without them:** `startRemoteDebugger` throws (no remote
  inspector), `codeCoverageForFile` throws "No source for file", `bytecodeOrderStats` and
  `percentAvailableMemoryInUse` return null, `releaseWeakRefs` has no kept WeakRef targets.

xfail candidates, reason "JSC internals": `heapStats-mimalloc.test.ts` (mimalloc statistics and
dumps), `bun-jsc.test.ts` › "JsRef::Weak liveness" (`bun:internal-for-testing` cell addresses),
› "sampling profiler report at exit" › `BUN_JSC_samplingProfilerPath` (a JSC option read at
start-up; the `startSamplingProfiler(dir)` case passes), `common-strings.test.ts` (JSC's common
string table), `exception-checks.test.ts` (JSC debug-build exception-check validation);
`native-constructor-identity.test.ts` needs Windows. Not xfail, owned elsewhere:
`bun-jsc.test.ts` › "setTimeZone" reads `Intl.DateTimeFormat` (x2 has no `Intl` yet); the
CryptoKey serialize/deserialize cases need CryptoKey records (`CryptoKeyTag`) from the WebCrypto
implementation; the RegExp case also runs `node:v8`, whose `serialize`/`deserialize` should wrap
internal:serialize.

## P7 — Networking

**Prerequisite (done):** the JS host loop waits on sockets: ADR 0185's reactor watches them like
pipes and terminals, and ADR 0190 puts `node:net`, `node:http`, `node:stream` and `node:dns` on it
(`internal:net` natives, a native HTTP head parser, Node 26's stream and HTTP state machines in
TypeScript; probes in `crates/cli/tests/data/node_http/` match Node's output). Left in those modules:
`BlockList`, `SocketAddress`, handle passing, `resetAndDestroy`, `reusePort`, the c-ares resolver
(`dns.resolve*`, `Resolver`, `lookupService`), `http.WebSocket`, proxies from the environment and
`writeEarlyHints`.

| Namespace | Bun runtime paths | omp items | omp refs | Tests | x2 today |
|---|---|---|---|---|---|
| `node:net` | 296 | 37 | 1,331 | 10 / 152 | partial |
| `node:dns` (+ `dns/promises`) | 261 | 0 | 0 | 5 / 25 | partial (`lookup`) |
| `node:tls` | 345 | 25 | 60 | 28 / 191 | partial (OpenSSL client/server, socket upgrade and certificate verification) |
| `node:http` | 701 | 14 | 43 | 38 / 434 | partial |
| `node:https` | 118 | 2 | 2 | 0 / 79 | partial (TLS over the HTTP parser and Agent pool) |
| `node:http2` | 730 | 31 | 225 | 10 / 261 | partial (client: `connect`, sessions, streams, RFC 9113 framing, HPACK; no server) |

`node:tls` reuses up to 16 SSL contexts for matching protocol and verification policies.
Custom CA, certificate, key or passphrase options always get a private context. Hostname
verification and SNI are per connection. On macOS, `rootCertificates` enumerates the
same default CA store used by the default client context. Linux and Windows retain
Python's additional platform-specific root certificate sources.

The fetch globals are finished class-complete in this phase:

- `fetch`, `Request`, `Response` (7,674 refs), `Headers`, `FormData`, `Blob`/`File`
- `AbortController`/`AbortSignal` (8,780)
- `WebSocket` (435), `EventSource`, `URL`/`URLSearchParams`/`URLPattern`

The `WebSocket` client (internal:websocket, over node:net/node:tls) has Bun's options object
(`protocols`, `headers`, `proxy` through `CONNECT`, `tls`), `nodebuffer` binary messages,
`ping`/`pong`/`terminate` and `ping`/`pong` events; it offers no extensions (no
permessage-deflate). `EventSource` and `URLPattern` are missing.

The `node:http2` client is complete for h2c (prior knowledge) and h2 over TLS: `connect`
(including a caller's `createConnection`), `ClientHttp2Session`, `request()` streams,
RFC 9113 framing (DATA, HEADERS/CONTINUATION, SETTINGS, PING, GOAWAY, RST_STREAM,
WINDOW_UPDATE, padding, ignored unknown types), HPACK with the static and dynamic tables
and Huffman decoding, and both directions of flow control. The server side
(`createServer`, `createSecureServer`, `performServerHandshake`) throws
`ERR_NOT_IMPLEMENTED` instead of handing back a server that never answers, server push is
refused with RST_STREAM, and `request()` takes a headers object only.
`tests/ts/node/http2-client.test.ts` drives it against a raw frame server with fixed byte
vectors and prints identical stdout under Node and x2.

Web tests: `js/web/{fetch 73, websocket 33, request 4, abort 3, url 3, urlpattern 1}`.

## P8 — Processes, isolation, introspection

| Namespace | Bun runtime paths | omp items | omp refs | Tests | x2 today |
|---|---|---|---|---|---|
| `node:child_process` | 51 | 15 | 81 | 10 / 106 | partial |
| `node:worker_threads` | 146 | 5 | 70 | 9 / 112 | partial |
| `node:async_hooks` | 169 | 4 | 96 | 5 / 25 | partial |
| `node:vm` | 83 | 14 | 186 | 7 / 100 | — |
| `node:v8` | 65 | 1 | 1 | 4 / 13 | — |
| `node:perf_hooks` | 195 | 1 | 2 | 1 / 15 | partial |
| `node:inspector` + `inspector/promises` | 165 + 163 | 7 | 11 | 2 / 8 | — |

- **`node:worker_threads`** (ADR 0194): workers are subinterpreters with their own GIL;
  `Worker` (messages, transfer lists, `online`/`message`/`error`/`exit`, `terminate`,
  `ref`/`unref`), `parentPort`, `workerData`, `threadId`, `isMainThread`, `SHARE_ENV` and the
  environment data exist, with `SharedArrayBuffer` memory and `Atomics.wait`/`notify` shared
  across workers and worker output relayed through the parent. `MessageChannel` endpoints
  transfer in worker messages or `structuredClone`, preserving pending messages;
  `receiveMessageOnPort` polls one message without running the event loop. The web `Worker`
  global wraps a worker in an EventTarget (`open`/`message`/`error`/`close` events), and a
  worker's scope has Bun's `self`, `postMessage` and `onmessage`. Still missing:
  `BroadcastChannel`, `eval` workers, the worker stdio streams, `Worker`'s `preload` option and
  the scope's `unhandledrejection` event.
  Web tests: `js/web/{workers 15, broadcastchannel 4}`.
- **`node:async_hooks`**: `AsyncLocalStorage` and `AsyncResource` capture a per-thread context.
  Promise reactions and `await` capture it at subscription, timers and I/O watches at creation.
  Microtasks, immediates and `nextTick` callbacks also restore their scheduler's context. Like
  Bun 1.4.4, `createHook` delivers `init` for `TickObject`, not for every promise or resource.
- **`node:vm`** means separate realms: each context gets its own global object and copies of
  the built-ins.
- **`node:inspector`** means the Chrome DevTools Protocol: debugger, profiler and heap
  profiler sessions. It is the costliest namespace per omp reference (7 items), so it goes last.

## P9 — Crypto

| Namespace | Bun runtime paths | omp items | omp refs | Tests | x2 today |
|---|---|---|---|---|---|
| `node:crypto` | 592 | 18 | 155 | 22 / 121 | partial (hashes, HMAC, random) |

- **Algorithms:** ciphers and AEADs, `KeyObject` and every key format, sign/verify (RSA,
  RSA-PSS, ECDSA, Ed25519/Ed448), DH/ECDH/X25519, scrypt/pbkdf2/hkdf/argon2, `X509Certificate`,
  `generateKeyPair*`, prime generation.
- **Web Crypto:** `crypto.subtle` and the `crypto`/`Crypto`/`CryptoKey` globals (570 refs).
  `crypto.subtle` (internal:crypto/subtle) has SHA digests, HMAC keys, AES (GCM, CBC, CTR, KW)
  and RSA (RSASSA-PKCS1-v1_5, RSA-PSS, RSA-OAEP) over libcrypto (`internal:openssl`); the EC,
  Ed25519 and KDF algorithms reject with `NotSupportedError`.
- **Implementation:** shares primitives with x2's `ssl`/`hashlib` implementations.
- **Tests:** `js/web/crypto` 2, `js/bun/crypto` 3.

## Globals track (runs alongside the phases, class-complete)

- **ECMAScript built-ins.** omp references 573 items, 316k times:
  - The heaviest: `Array`, `String`, `Promise`, `JSON`, `Map`, `Error`, `Math`, `Date`, `Set`,
    `Object`, `Number`, typed arrays, `RegExp`, `Reflect`, `Intl` (238 refs), `WeakRef`,
    `FinalizationRegistry`, `Proxy`, `Atomics`, `DisposableStack`.
  - Gate: test262 at a pinned revision, per built-in, plus `js/web/{intl 1, temporal 1}`.
- **Web platform.** omp references 600 items, 42k times. Classes not already listed in a phase:
  - Encoding and events: `TextEncoder`/`TextDecoder`, `EventTarget`/`Event`/`CustomEvent`/
    `MessageEvent`/`ErrorEvent`/`CloseEvent`, `DOMException`.
  - Timers and scheduling: `performance`/`Performance`, `setTimeout` and the other timers,
    `queueMicrotask`.
  - Other: `atob`/`btoa`, `navigator`, `WebAssembly`, `HTMLRewriter` (a Bun global).
  - Gate: `js/web/{timers 10, encoding 8, console 4, html 5, util 1}`.
- **Out of scope: DOM and browser-only classes** (`Element`, `document`, `window`, canvas,
  observers, storage). omp references them only in code that runs in a browser (`collab-web`,
  `browser-relay`, the stats client, `python/robomp/web`), never in Bun.

## Out of scope

- The Bun CLI as a toolchain: `bun install` (`test/cli/install` 113), `create`, `init`,
  `update`, `lint`/`format`/`check`, and Bake (`test/bake`). omp's dependencies come from its
  existing `node_modules`.
- Windows: there is no Windows host port (ADR 0183).

## Milestones

| Milestone | Done when |
|---|---|
| M1 | P0 and P1 complete: Bun's and Node's tests run under x2; `bun:test` and `bun:ffi` pass their suites; typed native calls in every tier; existing JS natives retrofitted with signatures |
| M2 | P2 and P3 complete: omp's `utils`, `tui` and `catalog` package tests pass |
| M3 | P4 and P5 a–d complete: `omp --help` and offline sessions run on x2 |
| M4 | P5 e, P7, P9 and the fetch globals complete: omp talks to model APIs over HTTP/1.1, HTTP/2 and TLS |
| M5 | P5 f–g, P6 and P8 complete: a root `bun test` of omp passes under x2 |

Within a phase, namespaces are independent and can proceed in parallel. Across phases, the
dependencies run in phase order, except that the globals track runs alongside all of them.

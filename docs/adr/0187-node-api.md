# ADR 0187: Node-API over the JS runtime

## Context

omp loads `@oh-my-pi/pi-natives`, a napi-rs addon, from 360 files; Bun's `test/napi` gates
the Node-API work of the Bun compatibility roadmap (P4, "N-API is an ABI, not a namespace").
An addon is a shared library that resolves `napi_*`, `node_api_*` and `uv_*` in the host
executable and drives the host through them; napi-rs looks every symbol up with `dlsym`.
x2's JS values live on a precise, tracing, non-moving collector, its JS runtime sits in
`crates/vm`, and C code already reaches x2 through `crates/capi` (mirrors, pins, a root list).

## Decision

1. **A crate, `crates/napi`, over a facade.** The C functions (every one Bun 1.4.4 exports)
   live in `crates/napi`; the JS operations they need are `vm::js_runtime::napi_api`, which
   keeps JavaScript's semantics by calling the paths compiled JS takes. What has a natural
   JavaScript spelling (property descriptors, key enumeration, typed-array and `Buffer`
   construction, dates, symbols, errors, `process.dlopen`'s checks) is self-hosted in
   `internal:napi`. The runtime reaches the crate through `vm::js_runtime::NapiHooks`,
   registered by `napi::install()`; `bun:ffi` uses the same table.
2. **Handles are arena slots.** A `napi_value` points at a slot of a per-thread arena of boxed
   chunks, each with a root range over its live prefix. Closing a scope restores its
   parent mark and shortens the ranges without tracing or clearing dead slots; escapable
   scopes reserve their slot in the parent first, as V8 does. Every call into C opens a scope.
3. **Statuses and exceptions follow Node.** Each function records its status for
   `napi_get_last_error_info`; a JS throw under a call becomes the env's pending exception,
   which the functions that may run JS refuse to run past (Node's `NAPI_PREAMBLE`) and which
   is thrown into JS when the C callback returns.
4. **Functions are JS functions.** `napi_create_function` and `napi_define_class` make a
   function with `internal:napi`'s `makeFunction`, which hands its receiver and arguments to
   one native trampoline with the C callback's record: such functions bind `this` (sloppy, as
   V8 calls API functions), hold properties and a `prototype` like any JS function. `new` on
   one reaches the construct hook (`js_new`), which passes `new.target`. A class is such a
   function whose prototype carries the instance properties. The runtime knows these
   closures by their code: a call runs the C callback through the call hook
   (`napi_api::direct_call`) with the receiver and arguments as bound, without the
   wrapper's frame and rest array, and a trace records it as a generic step pinned to the
   function. The wrapper's body, which does the same through a native trampoline, serves
   any other entry.
5. **Lifetimes ride the collector's ephemerons.** A `napi_ref` roots its value while counted;
   at zero it is listed in a per-thread native object whose weak-key sweep clears it when the
   value dies. Finalizers (wraps, `napi_add_finalizer`, externals, external buffers and
   strings) hang off an attachments object an ephemeron table maps the target to; its
   `__del__` runs the finalizers at the next safe point after the target died (an
   experimental module's finalizers run with Node's GC-time restrictions). Deleting a
   reference cancels its finalizer. At exit, cleanup hooks run in reverse order, then each
   env's teardown runs the finalizers of what is still alive, newest first, and its instance
   data's, with JS no longer callable.
6. **Real libuv.** Each JS thread with an addon has a libuv loop: `uv_default_loop()` on the
   main thread, as `napi_get_uv_event_loop` returns in Node, a loop of its own elsewhere. It is
   the host's own loop since ADR 0202 (all of that thread's I/O runs on it): the host runs it
   once per turn, its next timer bounds the host's wait, and its live handles keep the program
   running. Async work is `uv_queue_work` (libuv's pool, `UV_THREADPOOL_SIZE`), thread-safe
   functions are `uv_async_t`s, as in Node's `node_api.cc`. The executable exports all of
   libuv 1.53's functions, so addons get Node's behavior where Bun 1.4.4 has crashing stubs
   for all but 58 of them (`uv_stub.test.ts` expects those crashes; x2 matches Node there).
   `libuv-sys2`, already linked on Linux for the filesystem pool, is now linked on every POSIX
   target.
7. **Loading as Bun does.** `process.dlopen` (and `require` of `.node`) runs
   `napi_register_module_v1` (version from `node_api_module_get_api_version_v1`, else 8) or
   the registrations `napi_module_register` made while the library loaded, replayed when the
   same library is opened again. An ESM `import` of a `.node` file loads it through `require`, with the exports as the default export; Bun refuses it with a `TypeError`, x2 does not.
   `--no-addons` (`set_addons_disabled`) makes loading throw `ERR_DLOPEN_DISABLED`.
8. **Symbols.** `napi/tools/exports.py` writes `crates/napi/src/exports.rs` (`KEEP`) and `napi/exports.{darwin,dynlist}`, which
   `crates/cli/build.rs` merges with the C API's list into the executable's export list.

## Consequences

- Addons built against Node's headers (node-gyp, napi-rs, node-addon-api) load unchanged.
- `class X extends nativeFunction` depends on the JS runtime supporting `extends` of ordinary
  functions; until it does, subclassing a Node-API function or class throws.
- Node-API natives carry no `NativeSig`: every one runs addon code.
- `napi/tools/fixtures.py` builds Bun's `test/napi` fixtures and compares x2 with Node and
  Bun probe by probe; `crates/cli/tests/napi.rs` covers each tier.

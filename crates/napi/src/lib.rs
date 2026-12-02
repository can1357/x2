//! Node-API for x2: the `napi_*` / `node_api_*` C functions Bun 1.4.4 exports, over the JS
//! runtime of `vm::js_runtime`, plus libuv for the addons that drive the event loop.
//!
//! An addon is a shared library `process.dlopen` (and so `require("x.node")`) loads
//! ([`module`]; an `import` of one throws Bun's `TypeError`); it reaches x2 only through the exported functions here, which the
//! `x2` executable exports (`napi/exports.darwin`, `napi/exports.dynlist`, kept alive by
//! [`exports::KEEP`]). The pieces:
//!
//! - [`env`]: a `napi_env` per loaded module and realm thread; `napi_value`s are slots of the
//!   thread's handle arena, a root range the collector scans, opened and closed with handle
//!   scopes; the last-error record and the pending exception of Node's semantics.
//! - [`value`], [`object`], [`buffer`], [`error`], [`promise`]: the JS operations, each with
//!   the argument checks and statuses Node's `js_native_api_v8.cc` gives.
//! - [`lifetime`]: references (strong while counted, weak at zero, cleared by the
//!   collector's weak sweep), wraps, type tags and finalizers (run after their object died, at
//!   the next safe point), instance data, cleanup hooks and the env teardown at exit.
//! - [`work`]: async work on libuv's thread pool, thread-safe functions (posted from any
//!   thread to the JS host), callback scopes and async contexts, and the thread's libuv loop
//!   (`napi_get_uv_event_loop`, `uv_default_loop` on the main thread): the JS host's own loop
//!   (ADR 0202), on which all of that thread's I/O runs.
//!
//! [`install`] registers the runtime hooks (`vm::js_runtime::NapiHooks`).

#![allow(non_camel_case_types, clippy::missing_safety_doc)]

pub mod buffer;
pub mod env;
pub mod error;
pub mod exports;
pub mod lifetime;
pub mod module;
pub mod object;
pub mod promise;
pub mod value;
pub mod work;

use vm::js_runtime::NapiHooks;

pub use env::{Env, napi_env, napi_status, napi_value};

/// The `napi_status` codes (`js_native_api_types.h`).
#[allow(missing_docs, reason = "the codes of `napi_status`, one to one with js_native_api_types.h")]
pub mod status {
    use super::napi_status;
    pub const OK: napi_status = 0;
    pub const INVALID_ARG: napi_status = 1;
    pub const OBJECT_EXPECTED: napi_status = 2;
    pub const STRING_EXPECTED: napi_status = 3;
    pub const NAME_EXPECTED: napi_status = 4;
    pub const FUNCTION_EXPECTED: napi_status = 5;
    pub const NUMBER_EXPECTED: napi_status = 6;
    pub const BOOLEAN_EXPECTED: napi_status = 7;
    pub const ARRAY_EXPECTED: napi_status = 8;
    pub const GENERIC_FAILURE: napi_status = 9;
    pub const PENDING_EXCEPTION: napi_status = 10;
    pub const CANCELLED: napi_status = 11;
    pub const ESCAPE_CALLED_TWICE: napi_status = 12;
    pub const HANDLE_SCOPE_MISMATCH: napi_status = 13;
    pub const CALLBACK_SCOPE_MISMATCH: napi_status = 14;
    pub const QUEUE_FULL: napi_status = 15;
    pub const CLOSING: napi_status = 16;
    pub const BIGINT_EXPECTED: napi_status = 17;
    pub const DATE_EXPECTED: napi_status = 18;
    pub const ARRAYBUFFER_EXPECTED: napi_status = 19;
    pub const DETACHABLE_ARRAYBUFFER_EXPECTED: napi_status = 20;
    pub const WOULD_DEADLOCK: napi_status = 21;
    pub const NO_EXTERNAL_BUFFERS_ALLOWED: napi_status = 22;
    pub const CANNOT_RUN_JS: napi_status = 23;
    /// The last code ([`CANNOT_RUN_JS`]).
    pub const LAST: napi_status = CANNOT_RUN_JS;
}

/// The highest Node-API version x2 implements, as Bun 1.4.4 (`napi_get_version`).
pub const NAPI_VERSION: u32 = 10;
/// `NAPI_VERSION_EXPERIMENTAL`: a module built with `NAPI_EXPERIMENTAL`.
pub const NAPI_VERSION_EXPERIMENTAL: i32 = i32::MAX;

static HOOKS: NapiHooks = NapiHooks {
    load_addon: module::load_addon,
    construct: object::construct_hook,
    call: object::call_hook,
};

/// Registers Node-API with the JS runtime: `process.dlopen`, `require` of `.node` files,
/// and `new` on Node-API functions. Call once at startup.
pub fn install() {
    vm::js_runtime::set_napi_hooks(&HOOKS);
}

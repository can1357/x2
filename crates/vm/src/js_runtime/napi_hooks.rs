//! The Node-API entry points the JS runtime calls (`crates/napi` registers them).
//!
//! `crates/napi` builds on this crate, so the runtime reaches it through this table: the
//! CommonJS loader and `process.dlopen` load `.node` addons (an ESM `import` of one is
//! refused, as in Bun) through
//! [`NapiHooks::load_addon`], `new` on a function made by `napi_create_function` or
//! `napi_define_class` runs its C callback through [`NapiHooks::construct`], and a call of
//! one through [`NapiHooks::call`]. Before
//! the table is registered (an embedding without `crates/napi`), addons fail to load with
//! `ERR_DLOPEN_FAILED`.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use abi::Value;
use objects::{PyResult, Rt};

use crate::VmThread;

/// The Node-API operations the runtime calls.
pub struct NapiHooks {
    /// `process.dlopen(module, filename, flags)`: `dlopen`s the addon at `filename`, then
    /// runs `napi_register_module_v1` (or the module `napi_module_register` registered while
    /// loading) with `module.exports`; a result other than `exports` replaces
    /// `module.exports`.
    pub load_addon: fn(vm: &mut VmThread, module: Value, filename: &str, flags: i32) -> PyResult<()>,
    /// `new` on a Node-API function: runs the C callback `record` describes with the fresh
    /// receiver `this` and `new_target` (the constructor `new` was applied to); the result is
    /// the callback's value (`new` keeps `this` unless it is an object).
    pub construct: fn(rt: &mut Rt, record: Value, this: Value, new_target: Value, args: &[Value]) -> PyResult<Value>,
    /// A call of a Node-API function: runs the C callback `record` describes with the
    /// receiver the call bound (`undefined` for a plain call) and the call's arguments.
    pub call: fn(rt: &mut Rt, record: Value, this: Value, args: &[Value]) -> PyResult<Value>,
}

static HOOKS: OnceLock<&'static NapiHooks> = OnceLock::new();

/// Set by `--no-addons`: process-wide, so worker realms inherit it.
static ADDONS_DISABLED: AtomicBool = AtomicBool::new(false);

/// Bun's `--no-addons`: from now on `process.dlopen` and `require("*.node")` throw
/// `ERR_DLOPEN_DISABLED` ("Cannot load native addon because loading addons is disabled."),
/// in this realm and every worker realm.
pub fn set_addons_disabled(_vm: &mut VmThread) {
    ADDONS_DISABLED.store(true, Ordering::Relaxed);
}

/// Whether `--no-addons` was given.
#[must_use]
pub fn addons_disabled() -> bool {
    ADDONS_DISABLED.load(Ordering::Relaxed)
}

/// Registers the Node-API implementation; later registrations are ignored.
pub fn set_napi_hooks(hooks: &'static NapiHooks) {
    let _ = HOOKS.set(hooks);
}

/// The registered Node-API implementation, if any.
#[must_use]
pub fn napi_hooks() -> Option<&'static NapiHooks> {
    HOOKS.get().copied()
}

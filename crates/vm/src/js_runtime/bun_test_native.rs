//! `internal:bun-test-native`: the natives `bun:test` needs that JavaScript cannot express.
//!
//! - `promiseState(p)`: `[state, result]` of a promise without waiting for it (`0` pending,
//!   `1` fulfilled, `2` rejected). Bun's runner advances synchronously past a test whose
//!   promise is already settled, and `expect(p).resolves`/`.rejects` read a settled promise
//!   synchronously (`JSPromise::status`). Reading a rejected promise marks it handled, as
//!   Bun's `set_handled` does, so the host does not also report it as unhandled. A value that
//!   is not a promise reads as fulfilled with itself.
//! - `setDateNow(ms)`: what `Date.now()`, `new Date()` and `Date()` read on this thread from
//!   now on (Bun's `JSGlobalObject::overridenDateNow`, written by `setSystemTime` and the fake
//!   timers); `NaN` or a non-number restores the real clock. `Date` stays the same object,
//!   which JavaScript cannot achieve by replacing it.
//! - `setBunTestAliases(enabled)`: whether this thread resolves the bare specifiers `bun test`
//!   aliases to `bun:test` (`@jest/globals`, `vitest`; Bun's `BUN_TEST_EXTRA_ALIAS_KVS`, active
//!   under `rewrite_jest_for_tests`). `x2 test` turns it on; the module loader reads it through
//!   [`bun_test_aliases`].
//! - `waitForPromise(p)`: runs the event loop until `p` settles (Bun's `waitForPromise`:
//!   `expect(p).resolves`/`.rejects`, async `expect.extend` matchers, `toThrow` of an async
//!   function), nested inside the running job, then returns `promiseState(p)`; still `0` when
//!   nothing could settle it, the host is exiting, or an asyncio loop runs on this thread.

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, list};

use crate::registry::StateKey;
use crate::state::VmThread;

use super::{add_natives, date, host, promise, vm_of};

static MODULE: StateKey = StateKey::new("js.bun_test_native");

/// `promiseState` reads the promise, marks it handled (a write) and allocates the result pair.
static PROMISE_STATE_SIG: NativeSig = NativeSig {
    entry: promise_state_typed as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::Value,
    effects: SigEffects::READS
        .union(SigEffects::WRITES)
        .union(SigEffects::ALLOCATES)
        .union(SigEffects::THROWS),
};

/// `setDateNow` writes this thread's clock override, which `Date` reads.
static SET_DATE_NOW_SIG: NativeSig = NativeSig {
    entry: set_date_now_typed as *const (),
    thread: false,
    args: &[SigArg::F64],
    ret: SigRet::Void,
    effects: SigEffects::WRITES,
};

/// `setBunTestAliases` writes this thread's alias flag.
static SET_BUN_TEST_ALIASES_SIG: NativeSig = NativeSig {
    entry: set_bun_test_aliases_typed as *const (),
    thread: false,
    args: &[SigArg::Bool],
    ret: SigRet::Void,
    effects: SigEffects::WRITES,
};

thread_local! {
    static BUN_TEST_ALIASES: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether this thread runs `x2 test`, whose module resolution maps `@jest/globals` and
/// `vitest` to `bun:test`.
pub(crate) fn bun_test_aliases() -> bool {
    BUN_TEST_ALIASES.get()
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("promiseState", NativeFn::JsOneArg(promise_state)).with_sig(&PROMISE_STATE_SIG),
    MethodDef::method("setDateNow", NativeFn::JsOneArg(set_date_now)).with_sig(&SET_DATE_NOW_SIG),
    MethodDef::method("setBunTestAliases", NativeFn::JsOneArg(set_bun_test_aliases))
        .with_sig(&SET_BUN_TEST_ALIASES_SIG),
    // No `NativeSig`: runs the event loop, so arbitrary JS callbacks run during the call.
    MethodDef::method("waitForPromise", NativeFn::JsOneArg(wait_for_promise)),
];

/// The module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let value = dict::new(&mut vm.rt)?;
    vm.set_state(&MODULE, value);
    add_natives(&mut vm.rt, Gc::<Dict>::exact(value).expect("fresh dict"), FUNCTIONS)?;
    Ok(value)
}

/// `[state, result]` of `p` (see the module documentation).
fn state_pair(rt: &mut Rt, p: Value) -> PyResult<Value> {
    if !promise::is_promise(rt, p) {
        return list::from_slice(rt, &[Value::int(1).expect("small ints are immediate"), p]);
    }
    let code = match promise::state(rt, p) {
        promise::PromiseState::Pending => 0,
        promise::PromiseState::Fulfilled => 1,
        promise::PromiseState::Rejected => {
            promise::mark_handled(rt, p);
            2
        }
    };
    let result = promise::result(rt, p);
    let code = Value::int(code).expect("small ints are immediate");
    list::from_slice(rt, &[code, result])
}

fn promise_state(rt: &mut Rt, _: Value, p: Value) -> PyResult<Value> {
    state_pair(rt, p)
}

fn wait_for_promise(rt: &mut Rt, _: Value, p: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    if promise::is_promise(&vm.rt, p) && promise::state(&vm.rt, p) == promise::PromiseState::Pending {
        host::drive_until_settled(vm, p)?;
    }
    state_pair(&mut vm.rt, p)
}

/// The typed entry of `promiseState`: the same as the boxed body; `Value::ERR` with the
/// exception pending when the pair cannot be allocated.
extern "C" fn promise_state_typed(th: *mut Thread, p: Value) -> Value {
    // SAFETY: compiled code passes the running VM thread, which no other reference uses
    // during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    state_pair(&mut vm.rt, p).unwrap_or(Value::ERR)
}

/// `setDateNow(ms)`: a number overrides the clock `Date` reads; anything else (and `NaN`)
/// restores the real clock.
fn set_date_now(_: &mut Rt, _: Value, ms: Value) -> PyResult<Value> {
    let ms = if ms.is_float() {
        ms.as_f64()
    } else if ms.is_int() {
        ms.as_int() as f64
    } else {
        f64::NAN
    };
    date::set_now_override(ms);
    Ok(Value::UNDEFINED)
}

/// The typed entry of `setDateNow`: compiled code passes only numbers, which the boxed body
/// stores unchanged.
extern "C" fn set_date_now_typed(ms: f64) {
    date::set_now_override(ms);
}

/// `setBunTestAliases(enabled)`: JavaScript truthiness of `enabled`.
fn set_bun_test_aliases(_: &mut Rt, _: Value, enabled: Value) -> PyResult<Value> {
    BUN_TEST_ALIASES.set(super::ops_helpers::js_truthy(enabled));
    Ok(Value::UNDEFINED)
}

/// The typed entry of `setBunTestAliases`: compiled code passes an exact boolean.
extern "C" fn set_bun_test_aliases_typed(enabled: bool) {
    BUN_TEST_ALIASES.set(enabled);
}

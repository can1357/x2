//! `internal:jsc`: the natives behind `bun:jsc` (lib/ts/bun/jsc.ts) and the structured
//! serializer (lib/ts/internal/serialize.ts).
//!
//! - `isOrdinaryObject(value)`: whether the serializer writes `value` as a plain object (an
//!   ordinary dictionary or an instance of JS classes only), as `structuredClone` decides;
//! - `isConcatenation(value)`: whether `value` is a string built by concatenation, x2's
//!   counterpart of a JSC rope;
//! - `tracesInstalled(fn)`, `traceAborts(fn)`, `compileTime(fn)`: the JIT engine's tallies
//!   for traces anchored in `fn`'s code (`vm::jit_api::CodeCounters`; zeros for a value
//!   without code or without an engine), compile time in milliseconds;
//! - `addJitPolicy(fn, bits)`: adds `vm::code::JitPolicy` bits to `fn`'s code;
//! - `tripNextEntry(fn)`: makes `fn`'s next call trip its entry counter;
//! - `getRandomSeed()`, `setRandomSeed(seed)`: the 32-bit seed of `Math.random`'s sequence
//!   (the caller converts the seed with `ToUint32`).
//!
//! Every function has a typed entry (ADR 0184); none runs JS code.

use abi::{Thread, Value, rooted};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet};

use super::{add_natives, globals, number_value, structured_clone};
use crate::code::{Code, JitPolicy};
use crate::function::Function;
use crate::jit_api::{CodeCounters, code_counters};
use crate::registry::StateKey;
use crate::state::VmThread;

static JSC_MODULE: StateKey = StateKey::new("js.library.jsc");

static IS_ORDINARY_OBJECT: NativeSig = NativeSig {
    entry: is_ordinary_object_typed as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::Bool,
    effects: SigEffects::READS,
};

static IS_CONCATENATION: NativeSig = NativeSig {
    entry: is_concatenation_typed as *const (),
    thread: false,
    args: &[SigArg::Value],
    ret: SigRet::Bool,
    effects: SigEffects::PURE,
};

static TRACES_INSTALLED: NativeSig = NativeSig {
    entry: traces_installed_typed as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::F64,
    effects: SigEffects::READS,
};

static TRACE_ABORTS: NativeSig = NativeSig {
    entry: trace_aborts_typed as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::F64,
    effects: SigEffects::READS,
};

static COMPILE_TIME: NativeSig = NativeSig {
    entry: compile_time_typed as *const (),
    thread: true,
    args: &[SigArg::Value],
    ret: SigRet::F64,
    effects: SigEffects::READS,
};

static ADD_JIT_POLICY: NativeSig = NativeSig {
    entry: add_jit_policy_typed as *const (),
    thread: false,
    args: &[SigArg::Value, SigArg::U8],
    ret: SigRet::Bool,
    effects: SigEffects::WRITES,
};

static TRIP_NEXT_ENTRY: NativeSig = NativeSig {
    entry: trip_next_entry_typed as *const (),
    thread: false,
    args: &[SigArg::Value],
    ret: SigRet::Bool,
    effects: SigEffects::WRITES,
};

static GET_RANDOM_SEED: NativeSig = NativeSig {
    entry: get_random_seed_typed as *const (),
    thread: false,
    args: &[],
    ret: SigRet::U32,
    effects: SigEffects::READS.union(SigEffects::WRITES),
};

static SET_RANDOM_SEED: NativeSig = NativeSig {
    entry: set_random_seed_typed as *const (),
    thread: false,
    args: &[SigArg::U32],
    ret: SigRet::Void,
    effects: SigEffects::WRITES,
};

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("isOrdinaryObject", NativeFn::JsOneArg(is_ordinary_object))
        .with_sig(&IS_ORDINARY_OBJECT),
    MethodDef::method("isConcatenation", NativeFn::JsOneArg(is_concatenation))
        .with_sig(&IS_CONCATENATION),
    MethodDef::method("tracesInstalled", NativeFn::JsOneArg(traces_installed))
        .with_sig(&TRACES_INSTALLED),
    MethodDef::method("traceAborts", NativeFn::JsOneArg(trace_aborts)).with_sig(&TRACE_ABORTS),
    MethodDef::method("compileTime", NativeFn::JsOneArg(compile_time)).with_sig(&COMPILE_TIME),
    MethodDef::method("addJitPolicy", NativeFn::JsTwoArgs(add_jit_policy))
        .with_sig(&ADD_JIT_POLICY),
    MethodDef::method("tripNextEntry", NativeFn::JsOneArg(trip_next_entry))
        .with_sig(&TRIP_NEXT_ENTRY),
    MethodDef::method("getRandomSeed", NativeFn::JsNoArgs(get_random_seed))
        .with_sig(&GET_RANDOM_SEED),
    MethodDef::method("setRandomSeed", NativeFn::JsOneArg(set_random_seed))
        .with_sig(&SET_RANDOM_SEED),
];

/// The `internal:jsc` module object (a dict, cached per interpreter).
///
/// # Errors
/// Allocation failures.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&JSC_MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    rooted(vm, 1, |vm, roots| {
        let value = dict::new(&mut vm.rt)?;
        roots.set(0, value);
        add_natives(&mut vm.rt, Gc::<Dict>::exact(value).expect("fresh dict"), FUNCTIONS)?;
        vm.set_state(&JSC_MODULE, value);
        Ok(value)
    })
}

/// The code object of a plain function value.
fn code_of(value: Value) -> Option<Gc<Code>> {
    Gc::<Function>::exact(value).map(|function| function.code())
}

/// The engine's tallies for `value`'s code; zeros for anything else.
fn counters(vm: &VmThread, value: Value) -> CodeCounters {
    code_of(value).map_or_else(CodeCounters::default, |code| code_counters(vm, code))
}

fn ordinary(rt: &Rt, value: Value) -> bool {
    structured_clone::is_ordinary_dict(rt, value) || structured_clone::is_class_instance(rt, value)
}

fn is_ordinary_object(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(Value::from_bool(ordinary(rt, value)))
}

extern "C" fn is_ordinary_object_typed(th: *mut Thread, value: Value) -> bool {
    // SAFETY: compiled code passes the running thread.
    ordinary(&unsafe { VmThread::from_thread_ref(th) }.rt, value)
}

fn concatenation(value: Value) -> bool {
    Gc::<Str>::exact(value).is_some_and(string::is_concatenation)
}

fn is_concatenation(_: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(Value::from_bool(concatenation(value)))
}

extern "C" fn is_concatenation_typed(value: Value) -> bool {
    concatenation(value)
}

fn installed(vm: &VmThread, value: Value) -> f64 {
    counters(vm, value).installed as f64
}

fn traces_installed(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    // SAFETY: JS natives run with the `rt` of a live `VmThread`.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    Ok(number_value(installed(vm, value)))
}

extern "C" fn traces_installed_typed(th: *mut Thread, value: Value) -> f64 {
    // SAFETY: compiled code passes the running thread.
    installed(unsafe { VmThread::from_thread_ref(th) }, value)
}

fn aborts(vm: &VmThread, value: Value) -> f64 {
    counters(vm, value).aborts as f64
}

fn trace_aborts(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    // SAFETY: JS natives run with the `rt` of a live `VmThread`.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    Ok(number_value(aborts(vm, value)))
}

extern "C" fn trace_aborts_typed(th: *mut Thread, value: Value) -> f64 {
    // SAFETY: compiled code passes the running thread.
    aborts(unsafe { VmThread::from_thread_ref(th) }, value)
}

fn millis(vm: &VmThread, value: Value) -> f64 {
    counters(vm, value).compile_nanos as f64 / 1e6
}

fn compile_time(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    // SAFETY: JS natives run with the `rt` of a live `VmThread`.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    Ok(number_value(millis(vm, value)))
}

extern "C" fn compile_time_typed(th: *mut Thread, value: Value) -> f64 {
    // SAFETY: compiled code passes the running thread.
    millis(unsafe { VmThread::from_thread_ref(th) }, value)
}

fn add_policy(value: Value, bits: u8) -> bool {
    code_of(value).is_some_and(|code| {
        code.add_jit_policy(JitPolicy(bits));
        true
    })
}

fn add_jit_policy(_: &mut Rt, _: Value, value: Value, bits: Value) -> PyResult<Value> {
    let bits = if bits.is_int() { bits.as_int() } else { 0 };
    Ok(Value::from_bool(add_policy(value, u8::try_from(bits).unwrap_or(0))))
}

extern "C" fn add_jit_policy_typed(value: Value, bits: u8) -> bool {
    add_policy(value, bits)
}

fn trip(value: Value) -> bool {
    code_of(value).is_some_and(|code| {
        code.trip_next_entry();
        true
    })
}

fn trip_next_entry(_: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(Value::from_bool(trip(value)))
}

extern "C" fn trip_next_entry_typed(value: Value) -> bool {
    trip(value)
}

fn get_random_seed(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(number_value(f64::from(globals::random_seed())))
}

extern "C" fn get_random_seed_typed() -> u32 {
    globals::random_seed()
}

fn set_random_seed(_: &mut Rt, _: Value, seed: Value) -> PyResult<Value> {
    let seed = if seed.is_int() { seed.as_int() as u32 } else { 0 };
    globals::set_random_seed(seed);
    Ok(Value::UNDEFINED)
}

extern "C" fn set_random_seed_typed(seed: u32) {
    globals::set_random_seed(seed);
}

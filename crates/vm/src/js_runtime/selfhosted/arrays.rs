//! The default-species adapter around the trusted array callback loops. The native
//! method retains its public identity, initial checks and short/exotic fast paths.

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt};

use super::{CallbackKernel, SelectedKernel, kernel_native};
use crate::js_runtime::native_entry::{V2, V3, positional, value_entry, value_sig};
use crate::js_runtime::ops_helpers::{MAX_ARRAY_LENGTH, resize_list, set_index};
use crate::js_runtime::{arg, int_value, type_error};
use crate::registry::StateKey;

const MODULE: &str = "internal:callback-array";
static FILTER_ONE: StateKey = StateKey::new("js.array_kernel_filter_one");

/// Prepare on reuse outside the recorder, which must not run guest code just
/// to discover a builtin's implementation.
pub(in crate::js_runtime) fn warm_filter_one(rt: &mut Rt) -> PyResult<()> {
    let state = super::state_rt(rt, &FILTER_ONE);
    if state.is_unbound() {
        super::vm_of(rt).set_state(&FILTER_ONE, Value::TRUE);
        return Ok(());
    }
    let module = super::library::intrinsic(super::vm_of(rt), MODULE)?;
    let key = super::name(rt, "filterOne")?;
    let body = objects::attribute::getattr(rt, module, key)?;
    let function = Gc::<crate::function::Function>::exact(body).expect("trusted filter body");
    crate::function::prepare(super::vm_of(rt), function)?;
    super::vm_of(rt).set_state(&FILTER_ONE, body);
    Ok(())
}

pub(in crate::js_runtime) fn filter_one(rt: &Rt) -> Option<Value> {
    let body = super::state_rt(rt, &FILTER_ONE);
    body.is_func().then_some(body)
}
static MAP: CallbackKernel = CallbackKernel::new(MODULE, "map");
static FILTER: CallbackKernel = CallbackKernel::new(MODULE, "filter");
static FOR_EACH: CallbackKernel = CallbackKernel::new(MODULE, "forEach");
static TEST: CallbackKernel = CallbackKernel::new(MODULE, "test");
static FIND: CallbackKernel = CallbackKernel::new(MODULE, "find");
static REDUCE: CallbackKernel = CallbackKernel::new(MODULE, "reduce");
static DEFINE: StateKey = StateKey::new("js.array_kernel_define");
static DEFINE_SIG: NativeSig = value_sig(define_entry as *const (), V3);
static DEFINE_DEF: MethodDef = positional("defineResultIndex", 3, define)
    .with_sig(&DEFINE_SIG).as_intrinsic(objects::Intrinsic::JsDefineResultIndex);
value_entry!(define_entry, define, out, index, value);

static APPEND: StateKey = StateKey::new("js.array_kernel_append");
static APPEND_SIG: NativeSig = value_sig(append_entry as *const (), V2);
static APPEND_DEF: MethodDef = positional("appendResult", 2, append)
    .with_sig(&APPEND_SIG).as_intrinsic(objects::Intrinsic::JsAppendResult);
value_entry!(append_entry, append, out, value);

fn append(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [array, value] = *args else { return Err(type_error(rt, "Invalid result append arguments")); };
    let Some(out) = Gc::<List>::exact(array) else { return Err(type_error(rt, "Invalid result array")); };
    append_result(rt, out, value)?;
    Ok(Value::UNDEFINED)
}

/// Both filter drivers create at most one own element per visited index, so the
/// captured source length bounds the result. Only grow after a positive decision.
#[inline]
pub(in crate::js_runtime) fn append_result(rt: &mut Rt, out: Gc<List>, value: Value) -> PyResult<()> {
    if list::len(out) == list::capacity(out) {
        list::reserve_js_push(rt, out, 1)?;
    }
    list::append(rt, out, value)
}

fn define(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [array, index, value] = *args else { return Err(type_error(rt, "Invalid result index arguments")); };
    let Some(out) = Gc::<List>::exact(array) else { return Err(type_error(rt, "Invalid result array")); };
    if !index.is_int() || !(0..MAX_ARRAY_LENGTH as i64).contains(&index.as_int()) {
        return Err(type_error(rt, "Invalid result index"));
    }
    // The caller creates a private, fresh array, inaccessible to the callback.
    // Create the own element without calling an inherited setter on Array.prototype.
    set_index(rt, out, index.as_int() as usize, value)?;
    Ok(Value::UNDEFINED)
}

fn select(rt: &mut Rt, args: &[Value], len: usize, kernel: &'static CallbackKernel) -> PyResult<Option<SelectedKernel>> {
    if !args[0].is_list() { return Ok(None); }
    kernel.select(rt, arg(args, 1), arg(args, 2), len)
}

pub(in crate::js_runtime) fn collect(rt: &mut Rt, args: &[Value], len: usize, filter: bool) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, if filter { &FILTER } else { &MAP })? else { return Ok(None); };
    let (key, def) = if filter { (&APPEND, &APPEND_DEF) } else { (&DEFINE, &DEFINE_DEF) };
    let put = kernel_native(rt, key, def)?;
    let out = list::with_capacity(rt, if filter { 0 } else { len })?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        kernel.call(rt, &[args[0], int_value(len as i64), args[1], roots[0], put])?;
        if !filter { resize_list(rt, out, len)?; }
        Ok(Some(roots[0]))
    })
}

pub(in crate::js_runtime) fn foreach(rt: &mut Rt, args: &[Value], len: usize) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, &FOR_EACH)? else { return Ok(None); };
    kernel.call(rt, &[args[0], int_value(len as i64), args[1]]).map(Some)
}

pub(in crate::js_runtime) fn find(rt: &mut Rt, args: &[Value], len: usize, reverse: bool, index: bool) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, &FIND)? else { return Ok(None); };
    kernel.call(rt, &[args[0], int_value(len as i64), args[1], Value::from_bool(reverse), Value::from_bool(index)]).map(Some)
}

pub(in crate::js_runtime) fn test(rt: &mut Rt, args: &[Value], len: usize, wanted: bool) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, &TEST)? else { return Ok(None); };
    kernel.call(rt, &[args[0], int_value(len as i64), args[1], Value::from_bool(wanted)]).map(Some)
}

pub(in crate::js_runtime) fn reduce(rt: &mut Rt, args: &[Value], remaining: &core::ops::Range<usize>, reverse: bool, acc: Value) -> PyResult<Option<Value>> {
    let Some(kernel) = REDUCE.select(rt, args[1], Value::UNDEFINED, remaining.len())? else { return Ok(None); };
    kernel.call(rt, &[args[0], int_value(remaining.start as i64), int_value(remaining.end as i64), Value::from_bool(reverse), args[1], acc]).map(Some)
}

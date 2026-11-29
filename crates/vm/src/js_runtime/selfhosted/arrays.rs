//! The default-species adapter around the trusted array callback loops. The native
//! method retains its public identity, initial checks and short/exotic fast paths.

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt};

use super::{CallbackKernel, SelectedKernel, kernel_native};
use crate::js_runtime::native_entry::{V1, V2, V3, callback_sig, positional, value_entry, value_sig};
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
static MAP: CallbackKernel = CallbackKernel::array(MODULE, "map");
static FILTER: CallbackKernel = CallbackKernel::array(MODULE, "filter");
static FLAT_MAP: CallbackKernel = CallbackKernel::array(MODULE, "flatMap");
static FOR_EACH: CallbackKernel = CallbackKernel::array(MODULE, "forEach");
static TEST: CallbackKernel = CallbackKernel::array(MODULE, "test");
static FIND: CallbackKernel = CallbackKernel::array(MODULE, "find");
static REDUCE: CallbackKernel = CallbackKernel::array(MODULE, "reduce");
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

static IS_ARRAY: StateKey = StateKey::new("js.array_kernel_is_array");
static IS_ARRAY_SIG: NativeSig = value_sig(is_array_entry as *const (), V1);
static IS_ARRAY_DEF: MethodDef = positional("isMappedArray", 1, is_array)
    .with_sig(&IS_ARRAY_SIG).as_intrinsic(objects::Intrinsic::IsArray);
value_entry!(is_array_entry, is_array, value);

static FLATTEN: StateKey = StateKey::new("js.array_kernel_flatten");
static FLATTEN_SIG: NativeSig = callback_sig(flatten_entry as *const (), V2);
static FLATTEN_DEF: MethodDef = positional("flattenMappedArray", 2, flatten)
    .with_sig(&FLATTEN_SIG);
value_entry!(flatten_entry, flatten, out, value);

/// Whether this definition is the private writer after a flatMap callback.
pub fn is_flat_map_writer(def: &MethodDef) -> bool {
    core::ptr::eq(def, &FLATTEN_DEF)
}

fn is_array(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    crate::js_runtime::proxy::is_array(rt, args[0]).map(Value::from_bool)
}

fn flatten(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    // Only the private flatMap kernel supplies this fresh result and an IsArray hit.
    let out = Gc::<List>::exact(args[0]).expect("private flatMap result");
    crate::js_runtime::protos::flatten_mapped_array(rt, out, args[1])?;
    Ok(Value::UNDEFINED)
}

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

pub(in crate::js_runtime) fn flat_map(rt: &mut Rt, args: &[Value], len: usize) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, &FLAT_MAP)? else { return Ok(None); };
    let append = kernel_native(rt, &APPEND, &APPEND_DEF)?;
    let is_array = kernel_native(rt, &IS_ARRAY, &IS_ARRAY_DEF)?;
    let flatten = kernel_native(rt, &FLATTEN, &FLATTEN_DEF)?;
    let out = list::with_capacity(rt, 0)?.value(rt);
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out);
        kernel.call(rt, &[args[0], int_value(len as i64), args[1], out, append, is_array, flatten])?;
        Ok(Some(out))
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

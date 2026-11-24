//! The default-species adapter around the trusted array callback loops. The native
//! method retains its public identity, initial checks and short/exotic fast paths.

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt};

use super::{CallbackKernel, direct_callback, kernel_native};
use crate::js_runtime::native_entry::{V3, positional, value_entry, value_sig};
use crate::js_runtime::ops_helpers::{MAX_ARRAY_LENGTH, resize_list, set_index};
use crate::js_runtime::{arg, int_value, type_error};
use crate::registry::StateKey;

const MODULE: &str = "internal:callback-array";
static MAP: CallbackKernel = CallbackKernel::new(MODULE, "map");
static FILTER: CallbackKernel = CallbackKernel::new(MODULE, "filter");
static FOR_EACH: CallbackKernel = CallbackKernel::new(MODULE, "forEach");
static TEST: CallbackKernel = CallbackKernel::new(MODULE, "test");
static FIND: CallbackKernel = CallbackKernel::new(MODULE, "find");
static REDUCE: CallbackKernel = CallbackKernel::new(MODULE, "reduce");
static DEFINE: StateKey = StateKey::new("js.array_kernel_define");
static DEFINE_SIG: NativeSig = value_sig(define_entry as *const (), V3);
static DEFINE_DEF: MethodDef = positional("defineResultIndex", 3, define).with_sig(&DEFINE_SIG);
value_entry!(define_entry, define, out, index, value);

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

pub(in crate::js_runtime) fn eligible(rt: &Rt, args: &[Value], len: usize) -> bool {
    args[0].is_list() && direct_callback(rt, arg(args, 1), arg(args, 2), len)
}

pub(in crate::js_runtime) fn collect(rt: &mut Rt, args: &[Value], len: usize, filter: bool) -> PyResult<Value> {
    let put = kernel_native(rt, &DEFINE, &DEFINE_DEF)?;
    let out = list::with_capacity(rt, if filter { 0 } else { len })?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        let kernel = if filter { &FILTER } else { &MAP };
        kernel.call(rt, &[args[0], int_value(len as i64), args[1], roots[0], put])?;
        if !filter { resize_list(rt, out, len)?; }
        Ok(roots[0])
    })
}

pub(in crate::js_runtime) fn foreach(rt: &mut Rt, args: &[Value], len: usize) -> PyResult<Value> {
    FOR_EACH.call(rt, &[args[0], int_value(len as i64), args[1]])
}

pub(in crate::js_runtime) fn find(rt: &mut Rt, args: &[Value], len: usize, reverse: bool, index: bool) -> PyResult<Value> {
    FIND.call(rt, &[args[0], int_value(len as i64), args[1], Value::from_bool(reverse), Value::from_bool(index)])
}

pub(in crate::js_runtime) fn test(rt: &mut Rt, args: &[Value], len: usize, wanted: bool) -> PyResult<Value> {
    TEST.call(rt, &[args[0], int_value(len as i64), args[1], Value::from_bool(wanted)])
}

pub(in crate::js_runtime) fn reduce(rt: &mut Rt, args: &[Value], remaining: core::ops::Range<usize>, reverse: bool, acc: Value) -> PyResult<Value> {
    REDUCE.call(rt, &[args[0], int_value(remaining.start as i64), int_value(remaining.end as i64), Value::from_bool(reverse), args[1], acc])
}

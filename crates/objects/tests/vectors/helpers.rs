//! Helpers for area files: calling methods and builtin types by name from Rust.

#![allow(
    dead_code,
    reason = "area files added by the type owners use what the core area does not"
)]

use abi::Value;
use objects::attribute::getattr;
use objects::call::call;
use objects::{BuiltinType, PyResult, Rt, string, tuple};

use crate::support::with_roots;

/// `receiver.name(*args)`.
pub fn call_method(rt: &mut Rt, receiver: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let method = getattr(rt, receiver, name)?;
    call(rt, method, args, Value::NONE)
}

/// `receiver.name(*args, **keywords)`.
pub fn call_method_kw(
    rt: &mut Rt,
    receiver: Value,
    name: &str,
    args: &[Value],
    keywords: &[(&str, Value)],
) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let method = getattr(rt, receiver, name)?;
    call_kw(rt, method, args, keywords)
}

/// `builtin(*args)`: calls a builtin type (its constructor).
pub fn call_type(rt: &mut Rt, builtin: BuiltinType, args: &[Value]) -> PyResult<Value> {
    let ty = rt.ty(builtin).value(rt);
    call(rt, ty, args, Value::NONE)
}

/// `callable(*args, **keywords)`, building the vectorcall layout with rooted temporaries.
pub fn call_kw(
    rt: &mut Rt,
    callable: Value,
    args: &[Value],
    keywords: &[(&str, Value)],
) -> PyResult<Value> {
    let total = args.len() + keywords.len();
    // Slots: positional args, keyword values, then the keyword-name strings.
    with_roots(rt, total + keywords.len(), |rt, slots| {
        slots[..args.len()].copy_from_slice(args);
        for (index, &(name, value)) in keywords.iter().enumerate() {
            slots[args.len() + index] = value;
            slots[total + index] = string::from_str(rt, name)?;
        }
        let kwnames = if keywords.is_empty() {
            Value::NONE
        } else {
            tuple::from_slice(rt, &slots[total..])?
        };
        call(rt, callable, &slots[..total], kwnames)
    })
}

//! Numeric constructors and rounding; arithmetic operators belong to the core area.

use abi::Value;
use objects::call::call_slot;
use objects::{BuiltinType, Exc, PyResult, Rt, Slot};

use crate::helpers::{call_method, call_type};
use crate::registry::Registry;

/// Registers every numeric-package vector operation.
pub fn register(registry: &mut Registry) {
    registry.add("bit_length", 1, |rt, a| {
        let cls = rt.ty(BuiltinType::Int).value(rt);
        call_method(rt, cls, "bit_length", a)
    });
    registry.add("int", 1, |rt, a| call_type(rt, BuiltinType::Int, a));
    registry.add("float", 1, |rt, a| call_type(rt, BuiltinType::Float, a));
    registry.add("int_parse", 2, |rt, a| call_type(rt, BuiltinType::Int, a));
    registry.add("round", 1, |rt, a| round(rt, a[0], &[]));
    registry.add("round_ndigits", 2, |rt, a| round(rt, a[0], &a[1..]));
}

fn round(rt: &mut Rt, value: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = call_slot(rt, Slot::Round, value, args)? { return Ok(result); }
    Err(rt.raise(Exc::TypeError, format!("type {} doesn't define __round__ method", rt.type_name(value))))
}

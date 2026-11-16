//! Slice normalization, list mutation and stable keyed sorting vectors.
use abi::Value;
use objects::container;
use objects::descr;
use objects::{BuiltinType, MethodDef, NativeFn, PyResult, Rt};

use crate::helpers::{call_method, call_method_kw, call_type};
use crate::registry::Registry;

/// Registers every operation assigned to the sequences work package.
pub fn register(registry: &mut Registry) {
    registry.add("slice", 4, |rt, args| {
        let slice = call_type(rt, BuiltinType::Slice, &args[1..])?;
        container::getitem(rt, args[0], slice)
    });
    registry.add("slice_indices", 4, |rt, args| {
        let slice = call_type(rt, BuiltinType::Slice, &args[..3])?;
        call_method(rt, slice, "indices", &args[3..])
    });
    registry.add("list_assign", 5, |rt, args| {
        let result = call_method(rt, args[0], "copy", &[])?;
        let slice = call_type(rt, BuiltinType::Slice, &args[1..4])?;
        container::setitem(rt, result, slice, args[4])?;
        Ok(result)
    });
    registry.add("list_delete", 4, |rt, args| {
        let result = call_method(rt, args[0], "copy", &[])?;
        let slice = call_type(rt, BuiltinType::Slice, &args[1..])?;
        container::delitem(rt, result, slice)?;
        Ok(result)
    });
    registry.add("sorted_pairs", 2, |rt, args| {
        let result = call_type(rt, BuiltinType::List, &args[..1])?;
        let key = descr::new_native_function(rt, &PAIR_KEY, Value::NONE)?;
        call_method_kw(rt, result, "sort", &[], &[("key", key), ("reverse", args[1])])?;
        Ok(result)
    });
}

fn pair_key(rt: &mut Rt, _this: Value, pair: Value) -> PyResult<Value> {
    container::getitem(rt, pair, Value::int(0).expect("zero is immediate"))
}
static PAIR_KEY: MethodDef = MethodDef::method("pair_key", NativeFn::OneArg(pair_key));

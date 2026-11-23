//! Descriptor storage for type-specific exception members.

use abi::Value;

use crate::error::{Exc, PyResult};
use crate::int;
use crate::runtime::Rt;
use crate::typeobj::TypeFlags;

use super::{receiver, small_int};

pub(super) fn get<const INDEX: usize>(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = receiver(this).detail(INDEX).get();
    Ok(if value.is_unbound() {
        Value::NONE
    } else {
        value
    })
}

pub(super) fn set<const INDEX: usize>(
    rt: &mut Rt,
    this: Value,
    value: Option<Value>,
) -> PyResult<()> {
    let instance = receiver(this);
    instance
        .detail(INDEX)
        .set(rt, instance, value.unwrap_or(Value::UNBOUND));
    Ok(())
}

pub(super) fn get_numeric<const INDEX: usize>(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = receiver(this).detail(INDEX).get();
    Ok(if value.is_unbound() {
        small_int(0)
    } else {
        value
    })
}

pub(super) fn set_numeric<const INDEX: usize>(
    rt: &mut Rt,
    this: Value,
    value: Option<Value>,
) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::TypeError, "can't delete numeric/char attribute"));
    };
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "an integer is required"));
    }
    let value = int::to_exact(rt, value)?;
    let Some(value) = int::to_isize(value) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    };
    let value = int::from_i64(rt, value as i64)?;
    let instance = receiver(this);
    instance.detail(INDEX).set(rt, instance, value);
    Ok(())
}

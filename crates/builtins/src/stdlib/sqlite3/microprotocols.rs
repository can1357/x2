//! `microprotocols.c`: the PEP 246 adapter registry (`sqlite3.adapters`) and `adapt`.

use abi::Value;
use objects::{Exc, Gc, PyResult, Rt, attribute, call, dict, tuple};

use super::{ADAPTERS, DbError, name, raise, state};

/// The adapter registry.
fn adapters(rt: &mut Rt) -> Gc<dict::Dict> {
    Gc::<dict::Dict>::downcast(state(rt, &ADAPTERS)).expect("_sqlite3 adapters")
}

/// `pysqlite_microprotocols_add`: `adapters[(type, proto)] = cast`.
pub(super) fn add(rt: &mut Rt, ty: Value, protocol: Value, cast: Value) -> PyResult<()> {
    let key = tuple::from_slice(rt, &[ty, protocol])?;
    let adapters = adapters(rt);
    dict::setitem(rt, adapters, key, cast)
}

/// Calls `method(argument)`; `None` when it returns `None` or raises `TypeError`.
fn try_adapter(rt: &mut Rt, method: Value, argument: Value) -> PyResult<Option<Value>> {
    match call::call(rt, method, &[argument], Value::NONE) {
        Ok(adapted) if adapted.is_none() => Ok(None),
        Ok(adapted) => Ok(Some(adapted)),
        Err(_) if rt.catch(Exc::TypeError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// `pysqlite_microprotocols_adapt`: the registered adapter, then `proto.__adapt__(obj)`,
/// then `obj.__conform__(proto)`, then `alt`; `ProgrammingError("can't adapt")` without
/// one.
pub(super) fn adapt(
    rt: &mut Rt,
    object: Value,
    protocol: Value,
    alternative: Option<Value>,
) -> PyResult<Value> {
    let ty = rt.type_of(object).value(rt);
    let key = tuple::from_slice(rt, &[ty, protocol])?;
    let adapters = adapters(rt);
    if let Some(adapter) = dict::lookup(rt, adapters, key)? {
        return call::call(rt, adapter, &[object], Value::NONE);
    }
    let adapt_name = name(rt, "__adapt__")?;
    if let Some(method) = attribute::getattr_opt(rt, protocol, adapt_name)?
        && let Some(adapted) = try_adapter(rt, method, object)?
    {
        return Ok(adapted);
    }
    let conform_name = name(rt, "__conform__")?;
    if let Some(method) = attribute::getattr_opt(rt, object, conform_name)?
        && let Some(adapted) = try_adapter(rt, method, protocol)?
    {
        return Ok(adapted);
    }
    match alternative {
        Some(alternative) => Ok(alternative),
        None => Err(raise(rt, DbError::ProgrammingError, "can't adapt")),
    }
}

//! Text conversions: `repr`, `str`, `ascii` and `format`.
//!
//! **Fast dispatch:** exact `str`, the ints, `float`, `list`, `tuple` and `dict` go to their
//! modules; `None`, `True`, `False`, `Ellipsis`, `NotImplemented` and `undefined` return
//! interned names.
//! Everything else calls `__repr__` / `__str__` / `__format__` and checks that the result
//! is a `str` (subclasses allowed, as in CPython).
//!
//! **Recursion.** Container reprs guard themselves with [`Rt::repr_guard`] (which also checks
//! the native stack); the generic path checks the native stack once per level.
//!
//! Per-type entry points used here: `string::{repr, ascii_escape, format}`,
//! `int::{repr, format}`, `float::{repr, format}`, `list::repr`, `tuple::repr`, `dict::repr`.

use abi::{Kind, Value};

use crate::call::call_method_value;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::list::{self, List};
use crate::names::{Name, Slot};
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::{float, int, typeops};

/// `repr(value)`.
pub fn repr(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if let Some(text) = immediate_text(rt, value) {
        return Ok(text);
    }
    match value.kind() {
        Kind::Int | Kind::BigInt => return int::repr(rt, value),
        Kind::Float => return float::repr(rt, value.as_f64()),
        _ => {}
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        return string::repr(rt, text);
    }
    if let Some(items) = Gc::<List>::exact(value) {
        return list::repr(rt, items);
    }
    if let Some(items) = Gc::<Tuple>::exact(value) {
        return tuple::repr(rt, items);
    }
    if let Some(map) = Gc::<Dict>::exact(value) {
        return dict::repr(rt, map);
    }
    rt.check_native_stack(" while getting the repr of an object")?;
    text_slot(rt, value, Slot::Repr)
}

/// `str(value)`.
pub fn to_str(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_str() {
        return Ok(value);
    }
    if let Some(text) = immediate_text(rt, value) {
        return Ok(text);
    }
    match value.kind() {
        Kind::Int | Kind::BigInt => return int::repr(rt, value),
        Kind::Float => return float::repr(rt, value.as_f64()),
        _ => {}
    }
    rt.check_native_stack(" while getting the str of an object")?;
    text_slot(rt, value, Slot::Str)
}

/// `ascii(value)`: `repr(value)` with every non-ASCII character escaped.
pub fn ascii(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let result = repr(rt, value)?;
    let text = Gc::<Str>::downcast(result).expect("repr returns a str");
    // `PyObject_ASCII`: an ASCII repr is returned as it is (a str subclass stays one).
    if string::is_ascii(text) {
        return Ok(result);
    }
    string::ascii_escape(rt, text)
}

/// `format(value, spec)`; `spec` must be a `str`.
pub fn format(rt: &mut Rt, value: Value, spec: Value) -> PyResult<Value> {
    let Some(spec_text) = Gc::<Str>::downcast(spec) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "format() argument 2 must be str, not {}",
                rt.arg_type_name(spec)
            ),
        ));
    };
    match value.kind() {
        Kind::Int | Kind::Bool | Kind::BigInt => return int::format(rt, value, spec_text),
        Kind::Float => return float::format(rt, value.as_f64(), spec_text),
        _ => {}
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        if string::len(spec_text) == 0 {
            return Ok(value);
        }
        return string::format(rt, text, spec_text);
    }
    let Some(method) = crate::mro::lookup_name_cached(rt, rt.type_of(value), crate::Name::Format) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("Type {} doesn't define __format__", rt.type_name(value)),
        ));
    };
    let result = call_method_value(rt, method, value, &[spec], Value::NONE)?;
    if Gc::<Str>::downcast(result).is_some() {
        return Ok(result);
    }
    Err(typeops::bad_result(
        rt,
        value,
        "__format__",
        "a str",
        result,
    ))
}

/// The canonical text of `None`, `True`, `False`, `Ellipsis`, `NotImplemented` and `undefined`.
const fn immediate_text(rt: &Rt, value: Value) -> Option<Value> {
    let name = match value.kind() {
        Kind::None => Name::NoneText,
        Kind::Bool if value.as_bool() => Name::TrueText,
        Kind::Bool => Name::FalseText,
        Kind::Special if value.is_ellipsis() => Name::EllipsisText,
        Kind::Special if value.is_not_implemented() => Name::NotImplementedText,
        Kind::Special if value.is_undefined() => Name::UndefinedText,
        _ => return None,
    };
    Some(rt.name(name))
}

/// Calls `__repr__` or `__str__` and checks for a `str` result.
fn text_slot(rt: &mut Rt, value: Value, slot: Slot) -> PyResult<Value> {
    let Some(method) = rt.type_of(value).slot(slot) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("'{}' object has no {}", rt.type_name(value), slot.dunder()),
        ));
    };
    let result = call_method_value(rt, method, value, &[], Value::NONE)?;
    if Gc::<Str>::downcast(result).is_some() {
        return Ok(result);
    }
    Err(typeops::bad_result(
        rt,
        value,
        slot.dunder(),
        "a str",
        result,
    ))
}

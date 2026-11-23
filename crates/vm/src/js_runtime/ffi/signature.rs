//! Reading `{ args, returns, threadsafe, ptr }` declarations and symbol tables, with Bun's
//! messages (`generateSymbolForFunction`, `generateSymbols`).

use abi::Value;
use objects::list::{self, List};
use objects::string::Str;
use objects::{Gc, PyResult, Rt};

use super::super::ops_helpers::{get_prop, js_to_int32, js_to_string};
use super::super::properties;
use super::super::{bigint, is_js_object, name, own_keys, rust_text};
use super::types::{FfiType, Signature};
use super::{ErrorKind, invalid_arguments, throw};

/// One declared symbol: its signature and, when the declaration had one, its `ptr`.
pub(super) struct Declaration {
    pub(super) signature: Signature,
    pub(super) address: Option<usize>,
}

/// One entry of a symbol table: the property name and its declaration.
pub(super) struct Symbol {
    pub(super) name: String,
    pub(super) declaration: Declaration,
}

/// JSC's `isAnyInt`: an int32, or a double holding an integer of at most 52 bits (not -0).
fn any_int(value: Value) -> bool {
    if value.is_int() {
        return true;
    }
    if !value.is_float() {
        return false;
    }
    let float = value.as_f64();
    float.trunc() == float
        && float.abs() <= 4_503_599_627_370_496.0
        && !(float == 0.0 && float.is_sign_negative())
}

/// An own property, read through its getter; `None` when absent.
pub(super) fn get_own(rt: &mut Rt, object: Value, key: &'static str) -> PyResult<Option<Value>> {
    let key = name(rt, key)?;
    match properties::reflect_own(rt, object, key)? {
        Some(property) => property.read(rt, object).map(Some),
        None => Ok(None),
    }
}

/// A property (own or inherited) that is neither `undefined` nor `null` (Bun's `getTruthy`).
pub(super) fn get_present(rt: &mut Rt, object: Value, key: &'static str) -> PyResult<Option<Value>> {
    let key = name(rt, key)?;
    let value = get_prop(rt, object, key)?;
    Ok((!value.is_undefined() && !value.is_none()).then_some(value))
}

/// The elements of a JS array, holes read as `undefined`.
pub(super) fn array_items(items: Gc<List>) -> Vec<Value> {
    (0..list::len(items)).map(|index| list::item_at(items, index).unwrap_or(Value::UNDEFINED)).collect()
}

/// Bun's `asPtrAddress` of a number: its integer part as an address, 0 when it is none.
pub(super) fn number_address(value: Value) -> usize {
    let float = if value.is_int() { value.as_int() as f64 } else { value.as_f64() };
    if float >= 1.0 && float < 18_446_744_073_709_551_616.0 { float as u64 as usize } else { 0 }
}

/// A BigInt's value when it lies in `low..=usize::MAX`; `None` outside it or for non-BigInts.
pub(super) fn bigint_address(value: Value, low: u64) -> Option<usize> {
    let integer = bigint::integer(value)?;
    let big = objects::int::to_big(integer);
    let unsigned = u64::try_from(&big).ok()?;
    (unsigned >= low).then_some(unsigned as usize)
}

/// A type tag (`args` element or `returns`): a number naming a code, else a type name.
fn type_tag(rt: &mut Rt, value: Value, returns: bool) -> PyResult<FfiType> {
    if any_int(value) {
        let code = js_to_int32(rt, value)?;
        return FfiType::from_code(code).ok_or_else(|| throw(rt, ErrorKind::Error, None, "invalid ABI type"));
    }
    let text = if returns {
        let text = js_to_string(rt, value)?;
        Gc::<Str>::exact(text).map(rust_text).unwrap_or_default()
    } else {
        let Some(text) = Gc::<Str>::exact(value) else {
            return Err(throw(rt, ErrorKind::Error, None, "param must be a string (type name) or number"));
        };
        rust_text(text)
    };
    FfiType::from_label(&text).ok_or_else(|| {
        let what = if returns { "return type" } else { "type" };
        throw(rt, ErrorKind::TypeError, Some("ERR_INVALID_ARG_VALUE"), &format!("Unknown {what} {text}"))
    })
}

/// Reads one declaration (Bun's `generateSymbolForFunction`).
///
/// # Errors
/// Bun's errors for malformed declarations; getters' exceptions.
pub(super) fn declaration(rt: &mut Rt, value: Value) -> PyResult<Declaration> {
    let mut args = Vec::new();
    if let Some(declared) = get_own(rt, value, "args")? {
        let Some(items) = Gc::<List>::exact(declared) else {
            return Err(throw(rt, ErrorKind::Error, None, "Expected an object with \"args\" as an array"));
        };
        for item in array_items(items) {
            if item.is_undefined() || item.is_none() {
                return Err(throw(rt, ErrorKind::Error, None, "param must be a string (type name) or number"));
            }
            args.push(type_tag(rt, item, false)?);
        }
    }
    let threadsafe = match get_present(rt, value, "threadsafe")? {
        Some(flag) => super::super::ops_helpers::js_truthy(flag),
        None => false,
    };
    let returns = match get_present(rt, value, "returns")? {
        Some(tag) => type_tag(rt, tag, true)?,
        None => FfiType::Void,
    };
    match returns {
        FfiType::NapiEnv => {
            return Err(throw(
                rt,
                ErrorKind::Error,
                None,
                "Cannot return napi_env to JavaScript: a napi_env is an in-parameter for cc()-compiled C, never a return value",
            ));
        }
        FfiType::Buffer => {
            return Err(throw(
                rt,
                ErrorKind::Error,
                None,
                "Cannot return a buffer to JavaScript (since byteLength and byteOffset are unknown)",
            ));
        }
        FfiType::BufferLength => {
            return Err(throw(
                rt,
                ErrorKind::Error,
                None,
                "buffer_length is an argument-only type; it cannot be a return type",
            ));
        }
        _ => {}
    }
    let mut address = None;
    let key = name(rt, "ptr")?;
    let declared = get_prop(rt, value, key)?;
    if declared.is_int() || declared.is_float() {
        let number = number_address(declared);
        if number > 0 {
            address = Some(number);
        }
    } else if bigint::integer(declared).is_some() {
        match bigint_address(declared, 1) {
            Some(found) => address = Some(found),
            None => return Err(invalid_arguments(rt, "ptr is out of range.")),
        }
    }
    Ok(Declaration { signature: Signature { args, returns, threadsafe }, address })
}

/// Reads a symbol table (Bun's `generateSymbols`): every own enumerable string key with a
/// non-empty name, in property order.
///
/// # Errors
/// `TypeError` (`ERR_INVALID_ARG_VALUE`) for a non-object entry; [`declaration`]'s errors.
pub(super) fn symbols(rt: &mut Rt, table: Value) -> PyResult<Vec<Symbol>> {
    let keys = own_keys(rt, table)?;
    let mut symbols = Vec::with_capacity(list::len(keys));
    for key in array_items(keys) {
        let Some(text) = Gc::<Str>::exact(key) else {
            continue;
        };
        let symbol_name = rust_text(text);
        if symbol_name.is_empty() {
            continue;
        }
        let value = get_prop(rt, table, key)?;
        if !is_js_object(value) {
            return Err(throw(
                rt,
                ErrorKind::TypeError,
                Some("ERR_INVALID_ARG_VALUE"),
                &format!("Expected an object for key \"{symbol_name}\""),
            ));
        }
        let declaration = declaration(rt, value)?;
        symbols.push(Symbol { name: symbol_name, declaration });
    }
    Ok(symbols)
}

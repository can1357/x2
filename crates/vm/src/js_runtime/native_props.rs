//! The JavaScript own properties of native functions: `length` and `name` (non-writable,
//! non-enumerable, configurable, as for every built-in function) and whatever JS code
//! stores or defines on them; and those of `RegExp` instances (not of subclasses): their
//! `lastIndex` (writable, non-enumerable, non-configurable) and their expandos.
//!
//! A native function keeps these in an ordinary property dict in its JS-properties slot
//! (`objects::descr::native_js_properties`), allocated only when JS code first stores,
//! defines, deletes or seals one; until then `length` and `name` are read from the
//! definition. Python's attribute protocol never sees the dict: setting an attribute of a
//! builtin from Python still raises, and Python attributes (`__name__`, …) stay reachable
//! from JS below the own properties, as before.
//!
//! A `RegExp` keeps `lastIndex` in a field until JS code first stores another key, defines,
//! deletes or seals one, or asks whether it can be extended
//! ([`regexp::materialize`](super::regexp::materialize)); then its instance dict, which holds
//! `lastIndex` from then on, is its property dict. Without the dict its method loads need no
//! shadow check.

use abi::{Value, rooted};
use objects::descr;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::typeobj::{MethodDef, MethodKind};
use objects::{Gc, NativeFn, PyResult, Rt};

use super::ops_helpers::MAX_CHAIN;
use super::properties::{self, Outcome, Property};
use super::{JS_FUNCTION_PROTO_KEY, call_this, int_value, name, new_str, object_literal, state_rt, str_is};

/// The property dict of a native function that has one.
pub(super) fn storage(rt: &Rt, function: Value) -> Option<Gc<Dict>> {
    descr::native_js_properties(function)
        .and_then(Gc::<Dict>::exact)
        .or_else(|| super::regexp::property_storage(rt, function))
}

/// Whether `value` keeps its own properties here: a native function or a `RegExp`.
pub(super) fn applies(rt: &Rt, value: Value) -> bool {
    descr::native_def(value).is_some() || super::regexp::is_plain(rt, value)
}

/// The JS `length` of a native function's definition: its explicit
/// [`MethodDef::js_length`], else the arity its body declares.
fn default_length(def: &MethodDef) -> i64 {
    if let Some(length) = def.js_length {
        return i64::from(length);
    }
    let (MethodKind::Method(body) | MethodKind::StaticMethod(body) | MethodKind::ClassMethod(body)) = def.kind else {
        return 0;
    };
    match body {
        NativeFn::OneArg(_) | NativeFn::OneArgWithFrameOrigin(_) | NativeFn::JsOneArg(_) => 1,
        NativeFn::JsTwoArgs(_) => 2,
        NativeFn::Positional { min, .. } => i64::from(min),
        NativeFn::NoArgs(_) | NativeFn::JsNoArgs(_) | NativeFn::Keywords(_) | NativeFn::Foreign(_) => 0,
    }
}

/// Gives the native function `function` its property dict holding `length` and `name`, in
/// that order (the order `Object.getOwnPropertyNames` reports).
pub(super) fn install(rt: &mut Rt, function: Value, function_name: Value, length: Value) -> PyResult<Gc<Dict>> {
    rooted(rt, 4, |rt, roots| {
        roots.set(0, function);
        roots.set(1, function_name);
        roots.set(2, length);
        let created = dict::new(rt)?;
        roots.set(3, created);
        let storage = Gc::<Dict>::exact(created).expect("a fresh dict");
        let key = name(rt, "length")?;
        properties::save(rt, storage, key, Property::data(length, false, false, true))?;
        let key = name(rt, "name")?;
        properties::save(rt, storage, key, Property::data(function_name, false, false, true))?;
        descr::set_native_js_properties(rt, function, created);
        Ok(storage)
    })
}

/// The property dict of `value` when it is a native function, created with the default
/// `length` and `name` on first need; `None` for every other value.
pub(super) fn materialize(rt: &mut Rt, value: Value) -> PyResult<Option<Gc<Dict>>> {
    let Some(def) = descr::native_def(value) else {
        return super::regexp::materialize(rt, value);
    };
    if let Some(existing) = storage(rt, value) {
        return Ok(Some(existing));
    }
    if let Some(target) = super::proxy::bound_target(value) {
        return bound_storage(rt, value, target).map(Some);
    }
    let length = int_value(default_length(def));
    let function_name = rooted(rt, 1, |rt, roots| {
        roots.set(0, value);
        new_str(rt, def.name)
    })?;
    let storage = install(rt, value, function_name, length)?;
    if let Some(export) = super::host::promisified_timer(def) {
        install_promisify_custom(rt, storage, export)?;
    }
    Ok(Some(storage))
}

/// The property dict of the native function `value` when it has one or must: a global
/// timer's own `util.promisify.custom` property exists from the start, so its dict is
/// created on the first look at its own properties.
pub(super) fn own_storage(rt: &mut Rt, value: Value) -> PyResult<Option<Gc<Dict>>> {
    if let Some(existing) = storage(rt, value) {
        return Ok(Some(existing));
    }
    match descr::native_def(value) {
        Some(def) if super::host::promisified_timer(def).is_some() => materialize(rt, value),
        _ => Ok(None),
    }
}

/// Gives a global timer's property dict its `Symbol.for("nodejs.util.promisify.custom")`
/// property, as Bun does: an enumerable, non-configurable getter returning the
/// `node:timers/promises` export `export`, which it loads on first read.
fn install_promisify_custom(rt: &mut Rt, storage: Gc<Dict>, export: &'static str) -> PyResult<()> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, storage.value(rt));
        let export = new_str(rt, export)?;
        roots.set(1, export);
        let getter = descr::new_native_function(rt, &PROMISIFIED_GET, export)?;
        roots.set(2, getter);
        let key = super::symbols::for_key(rt, "nodejs.util.promisify.custom")?;
        properties::save(rt, storage, key, Property::accessor_pair(roots[2], Value::UNDEFINED, true, false))
    })
}

/// The getter of a global timer's `util.promisify.custom` property, bound to the name of
/// its `node:timers/promises` export.
static PROMISIFIED_GET: MethodDef = MethodDef::method("get", NativeFn::NoArgs(promisified_get));

fn promisified_get(rt: &mut Rt, export: Value) -> PyResult<Value> {
    let module = super::library::load(super::vm_of(rt), "node:timers/promises")?;
    objects::attribute::getattr(rt, module, export)
}

/// The property dict of a callable proxy bound to a receiver for a method call
/// (`proxy::bind_method`): the proxy's own `name` and `length`, read through it.
fn bound_storage(rt: &mut Rt, bound: Value, target: Value) -> PyResult<Gc<Dict>> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, bound);
        roots.set(1, target);
        let key = name(rt, "length")?;
        let length = super::ops_helpers::get_prop(rt, target, key)?;
        roots.set(2, length);
        let key = name(rt, "name")?;
        let function_name = super::ops_helpers::get_prop(rt, target, key)?;
        install(rt, roots[0], function_name, roots[2])
    })
}

/// The answer of [`own`].
#[derive(Clone, Copy)]
pub(super) enum Own {
    /// The value is not a native function, or a `RegExp` without that own property.
    NotNative,
    /// A native function without that own property.
    Absent,
    /// A native function's or a `RegExp`'s own property.
    Present(Property),
}

/// `[[GetOwnProperty]]` of a native function or a `RegExp`.
pub(super) fn own(rt: &mut Rt, value: Value, key: Value) -> PyResult<Own> {
    let Some(def) = descr::native_def(value) else {
        if let Some(property) = super::regexp::own_last_index(rt, value, key) {
            return Ok(Own::Present(property));
        }
        // Absent keys go on to the `RegExp` prototype chain.
        return Ok(match super::regexp::property_storage(rt, value) {
            Some(storage) => properties::own(rt, storage, key)?.map_or(Own::NotNative, Own::Present),
            None => Own::NotNative,
        });
    };
    let found = if let Some(storage) = own_storage(rt, value)? {
        properties::own(rt, storage, key)?
    } else if let Some(target) = super::proxy::bound_target(value) {
        let storage = bound_storage(rt, value, target)?;
        properties::own(rt, storage, key)?
    } else if let Some(text) = Gc::<Str>::exact(key) {
        if str_is(text, "length") {
            Some(Property::data(int_value(default_length(def)), false, false, true))
        } else if str_is(text, "name") {
            Some(Property::data(new_str(rt, def.name)?, false, false, true))
        } else {
            None
        }
    } else {
        None
    };
    Ok(found.map_or(Own::Absent, Own::Present))
}

/// Whether `key` names a property every native function has until deleted.
fn is_default_key(key: Value) -> bool {
    Gc::<Str>::exact(key).is_some_and(|text| str_is(text, "length") || str_is(text, "name"))
}

/// `[[Set]]` with the native function `function` as its own receiver: `false` for every
/// other value. Inherited properties come from `Function.prototype`'s chain.
///
/// # Errors
/// Throws a `TypeError` for a refused assignment (read-only or getter-only properties, a
/// non-extensible function) and propagates setter errors.
pub(super) fn set(rt: &mut Rt, function: Value, key: Value, value: Value) -> PyResult<bool> {
    if descr::native_def(function).is_none() {
        return set_regexp(rt, function, key, value);
    }
    let outcome = rooted(rt, 3, |rt, roots| {
        roots.set(0, function);
        roots.set(1, key);
        roots.set(2, value);
        assign(rt, function, key, value)
    })?;
    properties::strict(rt, outcome)?;
    Ok(true)
}

/// `[[Set]]` with a `RegExp` as its own receiver, for its own properties: `false` for an
/// inherited or new key, which the ordinary path stores in the dict this creates.
fn set_regexp(rt: &mut Rt, re: Value, key: Value, value: Value) -> PyResult<bool> {
    if super::regexp::store_last_index(rt, re, key, value) {
        return Ok(true);
    }
    rooted(rt, 3, |rt, roots| {
        roots.set(0, re);
        roots.set(1, key);
        roots.set(2, value);
        let Some(storage) = super::regexp::materialize(rt, re)? else {
            return Ok(false);
        };
        let Some(property) = properties::own(rt, storage, roots[1])? else {
            return Ok(false);
        };
        let outcome = if property.accessor() {
            if property.setter().is_undefined() {
                Err("Cannot set a property which has only a getter")
            } else {
                call_this(rt, property.setter(), roots[0], &[roots[2]])?;
                Ok(())
            }
        } else if property.writable() {
            dict::set_js_property(rt, storage, roots[1], roots[2])?;
            Ok(())
        } else {
            Err("Cannot assign to read-only property")
        };
        properties::strict(rt, outcome)?;
        Ok(true)
    })
}

fn assign(rt: &mut Rt, function: Value, key: Value, value: Value) -> PyResult<Outcome> {
    let mut found = match own(rt, function, key)? {
        Own::Present(property) => Some(property),
        Own::NotNative | Own::Absent => None,
    };
    if found.is_none() {
        let mut current = state_rt(rt, &JS_FUNCTION_PROTO_KEY);
        for _ in 0..MAX_CHAIN {
            let Some(link) = Gc::<Dict>::downcast(current) else {
                break;
            };
            if let Some(property) = properties::own(rt, link, key)? {
                found = Some(property);
                break;
            }
            current = properties::prototype_or_default(rt, link);
        }
        if found.is_some_and(|property| !property.accessor() && property.writable()) {
            found = None;
        }
    }
    if let Some(property) = found {
        if property.accessor() {
            if property.setter().is_undefined() {
                return Ok(Err("Cannot set a property which has only a getter"));
            }
            call_this(rt, property.setter(), function, &[value])?;
            return Ok(Ok(()));
        }
        if !property.writable() {
            return Ok(Err("Cannot assign to read-only property"));
        }
    }
    let storage = materialize(rt, function)?.expect("a native function");
    if properties::own(rt, storage, key)?.is_none() && !properties::extensible(rt, storage) {
        return Ok(Err("Cannot add property to a non-extensible object"));
    }
    dict::set_js_property(rt, storage, key, value)?;
    Ok(Ok(()))
}

/// `[[Delete]]` of a native function's own property: `None` for every other value.
///
/// # Errors
/// Throws a `TypeError` for a non-configurable property.
pub(super) fn delete(rt: &mut Rt, function: Value, key: Value) -> PyResult<Option<()>> {
    if !applies(rt, function) {
        return Ok(None);
    }
    let regexp = descr::native_def(function).is_none();
    let default_key = if regexp { super::regexp::own_last_index(rt, function, key).is_some() } else { is_default_key(key) };
    if storage(rt, function).is_none() && !default_key {
        return Ok(Some(()));
    }
    let storage = rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        materialize(rt, function)
    })?
    .expect("a native function or RegExp");
    properties::delete(rt, storage, key).map(Some)
}

/// Appends the native function's or `RegExp`'s own string keys to `out` (non-enumerable
/// ones only when `enumerable_only` is false).
pub(super) fn append_own_keys(rt: &mut Rt, function: Value, out: Gc<List>, enumerable_only: bool) -> PyResult<()> {
    if let Some(storage) = storage(rt, function) {
        object_literal::visit_dict_keys(rt, storage, false, |rt, original, key| {
            if !enumerable_only || properties::own(rt, storage, original)?.is_some_and(Property::enumerable) {
                list::append(rt, out, key)?;
            }
            Ok(())
        })?;
    } else if !enumerable_only && descr::native_def(function).is_none() {
        let key = name(rt, "lastIndex")?;
        list::append(rt, out, key)?;
    } else if !enumerable_only {
        for key in ["length", "name"] {
            let key = name(rt, key)?;
            list::append(rt, out, key)?;
        }
    }
    Ok(())
}

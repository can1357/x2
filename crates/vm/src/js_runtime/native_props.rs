//! Ordinary JS own properties beside native payloads. Native functions, RegExp
//! and other receivers keep their descriptor table lazy. Indexed string wrapper
//! properties and unmaterialized arguments retain their own exotic semantics.
//! Generic internal methods must use the native object, never the backing dict,
//! as the receiver of an accessor. Python builtins keep their Python protocol.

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
        .or_else(|| super::native_expando::storage(rt, function))
}

/// Whether `value` keeps its own properties here: a native function or a `RegExp`.
pub(super) fn applies(rt: &Rt, value: Value) -> bool {
    descr::native_def(value).is_some() || super::regexp::is_plain(rt, value) || super::native_expando::accepts(rt, value)
}

/// The ordinary property of a native builtin (not a virtual own property).
/// A missing sidecar means no overrides and must not materialize one on read.
#[inline]
pub(super) fn expando_own(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<Property>> {
    if !object.is_obj() { return Ok(None); }
    match super::native_expando::storage(rt, object) {
        Some(storage) => properties::own(rt, storage, key),
        None => Ok(super::node::events::once_listener_property(object, key)),
    }
}

/// String exotic indexed characters and length are permanent own properties, not
/// writable expandos; compatible redefinitions leave them virtual.
pub(super) fn boxed_property(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<Property>> {
    let Some(text) = Gc::<Str>::exact(key) else { return Ok(None); };
    let length = str_is(text, "length");
    let index = if length { None } else { super::ops_helpers::canonical_index(key) };
    if !length && index.is_none() { return Ok(None); }
    let Some(data) = super::globals::string_object_data(rt, object) else { return Ok(None); };
    if let Some(index) = index {
        return Ok(objects::string::utf16_char_at(rt, data, index)?
            .map(|ch| Property::data(ch, false, true, false)));
    }
    Ok(Some(Property::data(int_value(objects::string::utf16_len(data) as i64), false, false, false)))
}

/// The JS `length` of a native function's definition: its explicit
/// [`MethodDef::js_length`], else the arity its body declares.
pub(super) fn default_length(def: &MethodDef) -> i64 {
    if let Some(length) = def.js_length {
        return i64::from(length);
    }
    let (MethodKind::Method(body) | MethodKind::StaticMethod(body) | MethodKind::ClassMethod(body)) = def.kind else {
        return 0;
    };
    match body {
        NativeFn::OneArg(_) | NativeFn::OneArgWithFrameOrigin(_) | NativeFn::JsOneArg(_) => 1,
        NativeFn::JsTwoArgs(_) => 2,
        NativeFn::Positional { min, .. } | NativeFn::PositionalWithFrameOrigin { min, .. } => {
            i64::from(min)
        }
        NativeFn::NoArgs(_)
        | NativeFn::NoArgsWithFrameOrigin(_)
        | NativeFn::JsNoArgs(_)
        | NativeFn::Keywords(_)
        | NativeFn::Foreign(_) => 0,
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
        if let Some(items) = super::arguments::items(rt, value) {
            return super::arguments::materialize(rt, value, items).map(Some);
        }
        if super::native_expando::accepts(rt, value) {
            return super::native_expando::materialize(rt, value);
        }
        return super::regexp::materialize(rt, value);
    };
    if let Some(existing) = storage(rt, value) {
        return Ok(Some(existing));
    }
    if let Some(target) = super::proxy::bound_target(value) {
        return bound_storage(rt, value, target).map(Some);
    }
    let (function_name, length) = rooted(rt, 1, |rt, roots| {
        roots.set(0, value);
        if let Some(defaults) = super::protos::bound_name_length(rt, roots[0])? {
            return Ok(defaults);
        }
        Ok((new_str(rt, def.name)?, int_value(default_length(def))))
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
    if let Some(property) = expando_own(rt, value, key)? {
        return Ok(Own::Present(property));
    }
    intrinsic_own(rt, value, key)
}

/// The remaining native virtual properties, after checking the ordinary sidecar.
pub(super) fn intrinsic_own(rt: &mut Rt, value: Value, key: Value) -> PyResult<Own> {
    let Some(def) = descr::native_def(value) else {
        if let Some(items) = super::arguments::items(rt, value) {
            let property = match super::native_expando::storage(rt, value) {
                Some(_) => None,
                None => super::arguments::virtual_own(rt, items, key)?,
            };
            return Ok(property.map_or(Own::NotNative, Own::Present));
        }
        if let Some(property) = boxed_property(rt, value, key)? {
            return Ok(Own::Present(property));
        }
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
        let length = str_is(text, "length");
        if !length && !str_is(text, "name") {
            None
        } else if let Some((function_name, bound_length)) = super::protos::bound_name_length(rt, value)? {
            // A function `bind` made, its own derived from its target's when first read.
            Some(Property::data(if length { bound_length } else { function_name }, false, false, true))
        } else if length {
            Some(Property::data(int_value(default_length(def)), false, false, true))
        } else {
            Some(Property::data(new_str(rt, def.name)?, false, false, true))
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
    if super::native_expando::accepts(rt, function) {
        if super::globals::add_error_property(rt, function, key, value)? {
            return Ok(true);
        }
        // OrdinarySet follows the object's actual prototype and runs an inherited
        // setter with the JS object (not its backing dictionary) as receiver.
        if !super::proxy::set(rt, function, key, value, function)? {
            return Err(super::type_error(rt, "Attempted to assign to a readonly or non-extensible object"));
        }
        return Ok(true);
    }
    if descr::native_def(function).is_none() {
        return set_regexp(rt, function, key, value);
    }
    if super::native_expando::prototype_override(rt, function).is_some() {
        // OrdinarySet along the replaced `[[Prototype]]`.
        if !super::proxy::set(rt, function, key, value, function)? {
            return Err(super::type_error(rt, "Attempted to assign to a readonly or non-extensible object"));
        }
        return Ok(true);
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

/// Before expansion, `lastIndex` stays in its native slot. Everything else
/// follows ordinary descriptor-aware `[[Set]]`, including non-extensible misses.
fn set_regexp(rt: &mut Rt, re: Value, key: Value, value: Value) -> PyResult<bool> {
    if super::regexp::store_last_index(rt, re, key, value) { return Ok(true); }
    if !super::regexp::is_plain(rt, re) { return Ok(false); }
    if !super::proxy::set(rt, re, key, value, re)? {
        return Err(super::type_error(rt, "Attempted to assign to a readonly or non-extensible object"));
    }
    Ok(true)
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

/// Native host bindings without an ES prototype view can expose a true setter
/// through their native type (stream state fields, for example). Never call a
/// getter to discover it, and never treat a Python `object` dunder as a JS setter.
pub(super) fn inherited_host_set(
    rt: &mut Rt, object: Value, key: Value, value: Value, receiver: Value,
) -> Option<PyResult<bool>> {
    let descriptor = host_member(rt, object, key)?;
    match descr::native_def(descriptor)?.kind {
        MethodKind::Getter(_) => Some(Ok(false)),
        MethodKind::GetSet(..) | MethodKind::ForeignGetSet(..) => {
            Some(objects::slots::descr_set(rt, descriptor, receiver, Some(value)).map(|()| true))
        }
        _ => None,
    }
}

/// Whether [`inherited_host_set`] intercepts a store of `key` into `object`: a native
/// getter or accessor of `key` on its native type.
pub(super) fn inherited_host_member(rt: &Rt, object: Value, key: Value) -> bool {
    host_member(rt, object, key).and_then(descr::native_def).is_some_and(|def| {
        matches!(def.kind, MethodKind::Getter(_) | MethodKind::GetSet(..) | MethodKind::ForeignGetSet(..))
    })
}

/// The member `key` of the native types of `object` (one without an ES prototype view)
/// that [`inherited_host_set`] consults.
fn host_member(rt: &Rt, object: Value, key: Value) -> Option<Value> {
    let class = rt.type_of(object);
    if !class.js_native_expando.get() || super::class_prototype::has_view(class) { return None; }
    let name = Gc::<Str>::exact(key)?;
    objects::mro::mro_types(class)
        .take_while(|base| base.js_native_expando.get())
        .find_map(|base| objects::mro::own_attribute(base, name))
}

/// `[[Delete]]` of an ordinary property of a native builtin. Reflect.deleteProperty
/// returns false on a locked property; the strict delete opcode throws instead.
fn remove_expando(rt: &mut Rt, object: Value, key: Value) -> PyResult<Outcome> {
    if boxed_property(rt, object, key)?.is_some() { return Ok(Err("Unable to delete property")); }
    if let Some(items) = super::arguments::items(rt, object)
        && super::native_expando::storage(rt, object).is_none()
        && super::arguments::virtual_own(rt, items, key)?.is_some()
    {
        let storage = super::arguments::materialize(rt, object, items)?;
        return properties::remove(rt, storage, key);
    }
    if super::globals::is_stack_key(key) {
        super::globals::materialize_stack(rt, object)?;
    }
    if super::native_expando::storage(rt, object).is_none()
        && super::node::events::once_listener_property(object, key).is_some()
    {
        let storage = super::native_expando::materialize(rt, object)?.expect("callable listener wrapper");
        return properties::remove(rt, storage, key);
    }
    match super::native_expando::storage(rt, object) {
        Some(storage) => properties::remove(rt, storage, key),
        None => Ok(Ok(())),
    }
}

/// `[[Delete]]`: return the refusal separately from exceptions so strict
/// deletion and `Reflect.deleteProperty` can apply their different contracts.
pub(super) fn remove(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<Outcome>> {
    if super::native_expando::accepts(rt, object) {
        return remove_expando(rt, object, key).map(Some);
    }
    if !applies(rt, object) { return Ok(None); }
    let default_key = if descr::native_def(object).is_some() {
        is_default_key(key)
    } else {
        super::regexp::own_last_index(rt, object, key).is_some()
    };
    if storage(rt, object).is_none() && !default_key { return Ok(Some(Ok(()))); }
    rooted(rt, 2, |rt, roots| {
        roots.set(0, object);
        roots.set(1, key);
        let storage = materialize(rt, object)?.expect("native function or RegExp");
        properties::remove(rt, storage, key).map(Some)
    })
}

/// Appends the own string keys of `object`, a receiver keeping its ordinary own properties in
/// the dict `storage` beside a native payload (a native expando, an instance of a class
/// extending a builtin), to `out` in JS order: a `String` object's indices, then the
/// storage's integer keys ascending, its other strings in insertion order (an error's stack
/// slot standing for its stack properties) and the `String` object's `length` after the
/// integer keys (non-enumerable ones only when `enumerable_only` is false).
pub(super) fn append_storage_keys(
    rt: &mut Rt, object: Value, storage: Option<Gc<Dict>>, out: Gc<List>, enumerable_only: bool,
) -> PyResult<()> {
    let boxed = super::globals::string_object_data(rt, object);
    let units = boxed.map_or(0, objects::string::utf16_len);
    for index in 0..units {
        let key = super::ops_helpers::integer_to_string(rt, index as i64)?;
        list::append(rt, out, key)?;
    }
    // Numeric expandos sort before the string wrapper's virtual `length`.
    let mut length_pending = boxed.is_some() && !enumerable_only;
    if let Some(storage) = storage {
        object_literal::visit_native_keys(rt, storage, |rt, original, key| {
            if !key.is_str() {
                if !enumerable_only && super::globals::is_stack_slot_primary(rt, original)
                    && let Some(names) = super::globals::virtual_stack_keys(rt, storage)?
                {
                    for name in names { list::append(rt, out, name)?; }
                }
                return Ok(());
            }
            if boxed.is_some() {
                let index = super::ops_helpers::canonical_index(key);
                if index.is_some_and(|i| i < units) || Gc::<Str>::exact(key).is_some_and(|s| str_is(s, "length")) {
                    return Ok(());
                }
                if length_pending && index.is_none_or(|i| i >= u32::MAX as usize) {
                    let length = name(rt, "length")?;
                    list::append(rt, out, length)?;
                    length_pending = false;
                }
            }
            if !enumerable_only || properties::own(rt, storage, original)?.is_some_and(Property::enumerable) {
                list::append(rt, out, key)?;
            }
            Ok(())
        })?;
    }
    if length_pending {
        let length = name(rt, "length")?;
        list::append(rt, out, length)?;
    }
    Ok(())
}

/// Appends the native function's or `RegExp`'s own string keys to `out` (non-enumerable
/// ones only when `enumerable_only` is false).
pub(super) fn append_own_keys(rt: &mut Rt, function: Value, out: Gc<List>, enumerable_only: bool) -> PyResult<()> {
    if super::native_expando::accepts(rt, function) {
        let storage = super::native_expando::storage(rt, function);
        if storage.is_none() && super::node::events::once_listener(function).is_some() {
            let listener = name(rt, "listener")?;
            return list::append(rt, out, listener);
        }
        return append_storage_keys(rt, function, storage, out, enumerable_only);
    }
    if let Some(storage) = storage(rt, function) {
        object_literal::visit_dict_keys(rt, storage, false, |rt, original, key| {
            if !enumerable_only || properties::own(rt, storage, original)?.is_some_and(Property::enumerable) {
                list::append(rt, out, key)?;
            }
            Ok(())
        })?;
    } else if !enumerable_only && super::regexp::is_plain(rt, function) {
        let key = name(rt, "lastIndex")?;
        list::append(rt, out, key)?;
    } else if !enumerable_only && descr::native_def(function).is_some() {
        for key in ["length", "name"] {
            let key = name(rt, key)?;
            list::append(rt, out, key)?;
        }
    }
    Ok(())
}

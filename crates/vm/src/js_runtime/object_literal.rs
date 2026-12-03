//! Object literal operations that are not calls to user-visible `Object` methods.

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::runtime::{is_lazy_import, try_rooted};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, mro, slots};

use super::{
    JS_OBJECT_PROTO_KEY, canonical_index, is_js_object, is_proto_dict, js_to_string, name,
    new_proto_dict_rt, ops_helpers, properties, spread_object, state_rt, vm_of,
};
use crate::function::{self, Function, FunctionField};

pub(super) static SPREAD: MethodDef = MethodDef::method(
    "_js_object_spread",
    NativeFn::Positional { min: 2, max: 2, f: spread },
).with_trace(trace_spread);
pub(super) static DEFINE: MethodDef = MethodDef::method(
    "_js_object_define",
    NativeFn::Positional { min: 4, max: 4, f: define },
).with_trace(trace_define);
pub(super) static WITH_PROTO: MethodDef = MethodDef::method(
    "_js_object_with_proto",
    NativeFn::Positional { min: 2, max: 2, f: with_proto },
);

/// `(object, slots)`: the entries of the fresh literal `object` at the constant indices
/// `slots` are accessors, whose halves the literal's values already hold
/// ([`properties::define_accessors`]).
pub(super) static ACCESSORS: MethodDef = MethodDef::method(
    "_js_object_accessors",
    NativeFn::Positional { min: 2, max: 2, f: accessors },
).with_trace(trace_accessors).with_probe(probe_accessors);

/// Whether the window is the compiler's: [`accessors`] then only rewrites entries of the
/// fresh literal.
fn probe_accessors(_: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    let &[object, slots] = args else { return false };
    names.is_none() && Gc::<Dict>::downcast(object).is_some() && Gc::<objects::tuple::Tuple>::exact(slots).is_some()
}

fn trace_accessors(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    probe_accessors(rt, this, args, names).then(|| accessors(rt, this, args))
}

fn accessors(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let object = args[0];
    let target = Gc::<Dict>::downcast(object).expect("object literal is a dict");
    let indices = Gc::<objects::tuple::Tuple>::exact(args[1]).expect("accessor slots are a constant tuple");
    let mut slots = [0; dict::MAX_SHARED_ACCESSORS];
    let count = objects::tuple::len(indices).min(slots.len());
    for (slot, index) in slots.iter_mut().zip(objects::tuple::as_slice(&indices)) {
        *slot = index.as_int() as usize;
    }
    properties::define_accessors(rt, target, &slots[..count])?;
    Ok(object)
}

/// `CreateDataPropertyOrThrow`: replaces an own accessor, never calls a setter.
fn create_data(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    properties::define_data(rt, target, key, value)
}

/// Canonical integer keys precede all other strings; `2**32 - 1` is not an index.
fn array_index(key: Value) -> Option<u32> {
    canonical_index(key)
        .and_then(|index| u32::try_from(index).ok())
        .filter(|&index| index != u32::MAX)
}

/// Snapshot the keys, not the values: a getter can delete or redefine a later property.
/// Keep both the original keys (Python interop) and their JS string forms rooted.
pub(super) fn visit_dict_keys(
    rt: &mut Rt,
    storage: Gc<Dict>,
    include_symbol: bool,
    visit: impl FnMut(&mut Rt, Value, Value) -> PyResult<()>,
) -> PyResult<()> {
    visit_keys::<true>(rt, storage, include_symbol, visit)
}

/// Visit JS-native string keys in the same numeric/insertion order. Provide
/// opaque host keys verbatim at their insertion position, without coercing
/// them (an Error's stack marker stands for several non-enumerable names).
pub(super) fn visit_native_keys(
    rt: &mut Rt, storage: Gc<Dict>, visit: impl FnMut(&mut Rt, Value, Value) -> PyResult<()>,
) -> PyResult<()> {
    visit_keys::<false>(rt, storage, false, visit)
}

fn visit_keys<const COERCE: bool>(
    rt: &mut Rt, storage: Gc<Dict>, include_symbol: bool,
    mut visit: impl FnMut(&mut Rt, Value, Value) -> PyResult<()>,
) -> PyResult<()> {
    if let Some(keys) = dict::ordered_literal_keys(storage) {
        return rooted(rt, 1, |rt, roots| {
            // The first visit may run a getter that replaces the original template.
            roots.set(0, keys.value(rt));
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(keys, &mut cursor) {
                visit(rt, key, key)?;
            }
            Ok(())
        });
    }
    let count = dict::len(storage);
    try_rooted(rt, 2 * count, |rt, roots| {
        let mut cursor = 0;
        for i in 0..count {
            let (key, _) = dict::next_item(storage, &mut cursor).expect("snapshot of unmutated dict");
            roots.set(i, key);
        }
        let mut indices = Vec::new();
        for i in 0..count {
            let original = roots[i];
            if super::symbols::is_symbol_value(original) {
                roots.set(count + i, Value::NONE);
                continue;
            }
            let key = if COERCE { js_to_string(rt, original)? } else { original };
            roots.set(count + i, key);
            if let Some(index) = array_index(key) {
                indices.push((index, i));
            }
        }
        indices.sort_unstable();
        for (_, i) in indices {
            visit(rt, roots[i], roots[count + i])?;
        }
        for i in 0..count {
            let key = roots[count + i];
            if !key.is_none() && array_index(key).is_none() {
                visit(rt, roots[i], key)?;
            }
        }
        if include_symbol {
            for i in 0..count {
                let key = roots[i];
                if super::symbols::is_symbol_value(key) {
                    visit(rt, key, key)?;
                }
            }
        }
        Ok(())
    })
}

fn spread(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, source) = (args[0], args[1]);
    let target = Gc::<Dict>::downcast(object).expect("object spread target is a dict");
    if source.is_none() || source.is_undefined() {
        return Ok(object);
    }
    if let Some(storage) = Gc::<Dict>::downcast(source) {
        spread_dict(rt, target, source, storage)?;
    } else if let Some(items) = Gc::<List>::exact(source) && list::js_properties(items).is_none() {
        rooted(rt, 1, |rt, roots| {
            for i in 0..list::len(items) {
                if !list::has_own_index(items, i) {
                    continue;
                }
                let value = list::item_at(items, i).expect("spread from an existing array index");
                let key = ops_helpers::integer_to_string(rt, i as i64)?;
                roots.set(0, key);
                create_data(rt, target, key, value)?;
            }
            Ok(())
        })?;
    } else if let Some(text) = Gc::<Str>::exact(source) {
        spread_string(rt, target, text)?;
    } else if !ops_helpers::is_primitive(source) {
        spread_object(rt, target, source)?;
    }
    Ok(object)
}

pub(super) fn spread_dict(rt: &mut Rt, target: Gc<Dict>, source: Value, storage: Gc<Dict>) -> PyResult<()> {
    // Ordinary string-keyed dictionaries without descriptors have neither a callback, a
    // hidden key, nor a reordering step.
    if let Some(result) = spread_plain(rt, target, storage) {
        return result;
    }
    rooted(rt, 1, |rt, roots| {
        visit_dict_keys(rt, storage, true, |rt, original, key| {
            // A getter may have deleted or hidden a later key.
            let Some(property) = properties::own(rt, storage, original)? else { return Ok(()) };
            if !property.enumerable() {
                return Ok(());
            }
            let value = property.read(rt, source)?;
            roots.set(0, value);
            create_data(rt, target, key, value)
        })
    })
}

/// Described non-enumerable keys a raw copy skips; more decline to the generic path.
const MAX_HIDDEN: usize = 8;

/// A dict whose raw entries, strings before symbols, are precisely CopyDataProperties'
/// enumerable own keys once [`Plain::hidden`] are skipped: no index key (those enumerate
/// first), accessor, virtual `@@iterator` or lazy import (each needs an observable read).
struct Plain {
    hidden: [Value; MAX_HIDDEN],
    hidden_len: usize,
    symbols: bool,
    /// Some symbol key is not hidden: a copy must carry it after the strings.
    visible_symbols: bool,
    /// String keys, hidden ones included.
    strings: usize,
}

impl Plain {
    fn copies(&self, key: Value, excluded: &[Value]) -> bool {
        // Symbols match by identity alone; only two strings need comparing by content.
        !self.hidden[..self.hidden_len].iter().chain(excluded)
            .any(|&skip| skip == key || (skip.is_str() && key.is_str() && super::js_strict_eq(key, skip)))
    }

    /// The exact count of string keys a spread copies.
    fn copied_strings(&self) -> usize {
        self.strings - self.hidden[..self.hidden_len].iter().filter(|key| key.is_str()).count()
    }
}

fn plain_source(rt: &Rt, source: Gc<Dict>) -> Option<Plain> {
    let mut plain = Plain {
        hidden: [Value::NONE; MAX_HIDDEN], hidden_len: 0, symbols: false, visible_symbols: false, strings: 0,
    };
    if dict::metadata(source).is_none() && dict::ordered_literal_keys(source).is_some() {
        plain.strings = dict::len(source);
        return Some(plain);
    }
    let described = properties::enumerable_data(source, |key| {
        let Some(slot) = plain.hidden.get_mut(plain.hidden_len) else { return false };
        *slot = key;
        plain.hidden_len += 1;
        true
    });
    if !described { return None; }
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(source, &mut cursor) {
        if is_lazy_import(value) { return None; }
        if key.is_str() {
            if array_index(key).is_some() { return None; }
            plain.strings += 1;
        } else if super::ordinary_symbol_key(rt, key) {
            plain.symbols = true;
            plain.visible_symbols |= !plain.hidden[..plain.hidden_len].contains(&key);
        } else {
            return None;
        }
    }
    Some(plain)
}

/// Copies a [`plain_source`] view into `target` without reading through descriptors.
fn copy_plain(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>, plain: &Plain, excluded: &[Value]) -> PyResult<()> {
    for symbols in [false, true] {
        if symbols && !plain.symbols { break; }
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(source, &mut cursor) {
            if key.is_str() != symbols && plain.copies(key, excluded) {
                create_data(rt, target, key, value)?;
            }
        }
    }
    Ok(())
}

fn spread_plain(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>) -> Option<PyResult<()>> {
    if rt.heap().alloc_observed() || target == source || dict::metadata(target).is_some()
        || !dict::has_only_exact_str_keys(&target) || dict::watchers(target) != 0
    { return None; }
    let plain = plain_source(rt, source)?;
    Some((|| {
        // Descriptors that hide nothing (a frozen or sealed row) leave the raw entries exact.
        let raw = plain.hidden_len == 0 && !plain.symbols;
        if raw && dict::seed_literal_spread(rt, target, source)? {
            return Ok(());
        }
        // Memo-tagged or frozen rows (descriptors, hidden keys) and rest results (no shared
        // layout): one sized table instead of a transition or rehash per key.
        if !plain.visible_symbols
            && dict::seed_spread_entries(rt, target, source, plain.copied_strings(), |key| {
                key.is_str() && plain.copies(key, &[])
            })?
        {
            return Ok(());
        }
        copy_plain(rt, target, source, &plain, &[])
    })())
}

fn trace_spread(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[object, source] = args else { return None };
    if !names.is_none() { return None; }
    let target = Gc::<Dict>::exact(object)?;
    if source.is_none() || source.is_undefined() { return Some(Ok(object)); }
    spread_plain(rt, target, Gc::<Dict>::exact(source)?).map(|r| r.map(|()| object))
}

/// The compiler has already prepared the exclusion tuple. String and symbol entries
/// need no ToPropertyKey callbacks, and a plain source needs no getters. All
/// other states decline before allocating the result.
pub(super) fn trace_rest(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[source, excluded] = args else { return None };
    if !names.is_none() || rt.heap().alloc_observed() { return None; }
    let source = Gc::<Dict>::exact(source)?;
    let excluded = Gc::<objects::tuple::Tuple>::exact(excluded)?;
    let excluded = objects::tuple::as_slice(&excluded);
    if !excluded.iter().all(|&key| key.is_str() || super::symbols::is_symbol_value(key)) { return None; }
    let plain = plain_source(rt, source)?;
    Some(rooted(rt, 1, |rt, roots| {
        let out = dict::new_dynamic_with_type(rt, rt.ty(objects::BuiltinType::Dict))?;
        roots.set(0, out.value(rt));
        let seeded = !plain.visible_symbols
            && dict::seed_spread_entries(rt, out, source, plain.strings, |key| key.is_str() && plain.copies(key, excluded))?;
        if !seeded {
            copy_plain(rt, out, source, &plain, excluded)?;
        }
        Ok(out.value(rt))
    }))
}

/// The source layout fixes every name; the root prototype's keys version also
/// changes on descriptor edits. Together these prove that raw copying into an
/// empty ordinary target agrees with [[Set]], not merely CreateDataProperty.
pub(super) fn assign_literal(rt: &mut Rt, target: Value, source: Value) -> PyResult<bool> {
    let (Some(dst), Some(src)) = (Gc::<Dict>::exact(target), Gc::<Dict>::exact(source)) else { return Ok(false) };
    let shape = src.shape.get();
    if shape == 0 || dst.shape.get() == 0 || dict::len(dst) != 0 || rt.heap().alloc_observed()
        || dict::ordered_literal_keys(src).is_none()
    { return Ok(false); }
    let Some(proto) = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY)) else { return Ok(false) };
    let version = dict::keys_version(rt, proto);
    if version == 0 { return Ok(false); }
    let proof = (shape, version);
    if vm_of(rt).interpreter().js_assign_layout.get() != proof {
        if !dict::has_only_exact_str_keys(&proto) { return Ok(false); }
        if dict::metadata(proto).is_some() {
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(src, &mut cursor) {
                if properties::descriptor_table(rt, proto, Some(key)).is_none() { return Ok(false); }
            }
        }
        vm_of(rt).interpreter().js_assign_layout.set(proof);
    }
    // The only aliased case that reached here is empty assigning to empty.
    dict::seed_literal_spread(rt, dst, src)
}

fn spread_string(rt: &mut Rt, target: Gc<Dict>, text: Gc<Str>) -> PyResult<()> {
    rooted(rt, 2, |rt, roots| {
        let mut index = 0;
        for point in string::code_points(text) {
            let pair;
            let units = if point <= 0xffff {
                core::slice::from_ref(&point)
            } else {
                pair = [0xd800 + ((point - 0x10000) >> 10), 0xdc00 + (point & 0x3ff)];
                &pair
            };
            for &unit in units {
                let key = ops_helpers::integer_to_string(rt, index)?;
                roots.set(0, key);
                let value = string::from_code_points(rt, &[unit])?;
                roots.set(1, value);
                create_data(rt, target, key, value)?;
                index += 1;
            }
        }
        Ok(())
    })
}

fn with_proto(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, proto) = (args[0], args[1]);
    if !proto.is_none() && !is_js_object(proto) {
        return Ok(object);
    }
    let storage = Gc::<Dict>::downcast(object).expect("object literal is a dict");
    // Already a `JsProtoDict`, or carrying descriptors that a raw copy would drop.
    if is_proto_dict(rt, object) || dict::metadata(storage).is_some() {
        properties::set_prototype(rt, storage, proto)?;
        return Ok(object);
    }
    if proto == state_rt(rt, &JS_OBJECT_PROTO_KEY) {
        return Ok(object);
    }
    let target = new_proto_dict_rt(rt, proto)?;
    copy_literal(rt, object, target)
}

/// Copy raw own entries (only unpublished literals enter here, so no getter or setter runs).
fn copy_literal(rt: &mut Rt, source: Value, target: Value) -> PyResult<Value> {
    let source = Gc::<Dict>::downcast(source).expect("object definition source is a dict");
    let storage = Gc::<Dict>::downcast(target).expect("object definition target is a dict");
    rooted(rt, 1, |rt, roots| {
        roots.set(0, target);
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(source, &mut cursor) {
            properties::store_js(rt, storage, key, value)?;
        }
        Ok(target)
    })
}

fn define(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, key, value, flags) = (args[0], args[1], args[2], args[3].as_int());
    if key.is_str() || super::symbols::is_symbol_value(key) {
        return define_property(rt, object, key, value, flags);
    }
    rooted(rt, 1, |rt, roots| {
        let key = properties::key(rt, key)?;
        roots.set(0, key);
        define_property(rt, object, key, value, flags)
    })
}

fn trace_define(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[object, key, value, flags] = args else { return None };
    if !names.is_none() || !key.is_str() || flags != Value::int(0)? || rt.heap().alloc_observed() {
        return None;
    }
    let target = Gc::<Dict>::exact(object)?;
    if dict::metadata(target).is_some() || !dict::has_only_exact_str_keys(&target) || dict::watchers(target) != 0 {
        return None;
    }
    Some(create_data(rt, target, key, value).map(|()| object))
}

/// [`define`]'s flag bit for a class field: `object` is any receiver, not a literal.
const FIELD: i64 = 8;

/// A class field, `CreateDataPropertyOrThrow(object, key, value)`: the own data property is
/// defined without consulting the prototype chain, so a member of the class (or of a base)
/// that would intercept an assignment, an accessor or a read-only value, is shadowed. On an
/// ordinary instance whose class intercepts nothing the assignment does the same, through
/// the instance's inline storage.
pub(super) fn define_field(rt: &mut Rt, object: Value, key: Value, value: Value) -> PyResult<()> {
    if let Some(name) = Gc::<Str>::exact(key)
        && super::class_prototype::ordinary_instance(rt, object)
        && ops_helpers::uses_python_methods(rt, object)
        && super::globals::store_key(key).is_none()
        && !rt.type_of(object).has_flags(TypeFlags::CUSTOM_SETATTR)
        && !mro::lookup_cached(rt, rt.type_of(object), name).is_some_and(|member| slots::is_data_descriptor(rt, member))
    {
        return ops_helpers::set_prop(rt, object, key, value);
    }
    // A symbol-keyed field of such an instance likewise: defining it through the
    // descriptor protocol would retire the inline storage of every instance of the class.
    if super::symbols::stores_raw(rt, object, key) && !rt.type_of(object).has_flags(TypeFlags::CUSTOM_SETATTR) {
        return super::symbols::set(rt, object, key, value);
    }
    let outcome = super::proxy::create_data_property(rt, object, key, value)?;
    properties::strict(rt, outcome)
}

fn define_property(rt: &mut Rt, object: Value, key: Value, value: Value, flags: i64) -> PyResult<Value> {
    if flags & FIELD != 0 {
        return define_field(rt, object, key, value).map(|()| object);
    }
    let kind = flags & 3;
    if flags & 4 != 0
        && let Some(function) = Gc::<Function>::exact(value)
    {
        let key_name = if super::symbols::is_symbol_value(key) {
            super::symbols::function_name(rt, key)?
        } else {
            key
        };
        let key_name = if kind == 0 {
            key_name
        } else {
            rooted(rt, 1, |rt, roots| {
                roots.set(0, key_name);
                let prefix = name(rt, if kind == 1 { "get " } else { "set " })?;
                string::concat(rt, Gc::<Str>::exact(prefix).unwrap(), Gc::<Str>::exact(key_name).unwrap())
            })?
        };
        function::set_field(vm_of(rt), function, FunctionField::Name, key_name)?;
    }
    if flags == 4
        && let Some(class) = Gc::<Type>::downcast(value)
        && super::class_prototype::uses_class_prototype_protocol(rt, value)
    {
        let inferred = if super::symbols::is_symbol_value(key) {
            super::symbols::function_name(rt, key)?
        } else {
            key
        };
        super::class_prototype::set_inferred_name(rt, class, inferred)?;
    }
    let target = Gc::<Dict>::downcast(object).expect("object definition target is a dict");
    if kind == 0 {
        create_data(rt, target, key, value)?;
    } else {
        properties::define_accessor_half(rt, target, key, value, kind == 2)?;
    }
    Ok(object)
}

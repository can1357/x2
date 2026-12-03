//! Callback-free named reads across ordinary JS dictionary layouts.

use core::cell::Cell;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, Rt};

use crate::state::NameSlot;

use super::{JS_BUILTINS_KEY, JS_OBJECT_PROTO_KEY, exact_js_dict, properties, vm_of};

const ABSENT: u32 = u32::MAX;
const SLOTS: usize = 4096;

/// An own named data property of an exact dict. Accessors, exotics, lazy values
/// and key comparisons requiring guest code leave lookup to the caller.
#[inline]
pub fn named_own_data(rt: &mut Rt, object: Value, key: Value) -> Option<Value> {
    named_own(rt, Gc::<Dict>::exact(object)?, Gc::<Str>::exact(key)?).flatten()
}

/// `Get` on ordinary dictionary layers without invoking user code. Only slots and
/// own absences are cached: each prototype edge is read live, so changing any
/// intermediate link cannot make a previous `undefined` result survive.
#[inline]
pub fn named_property(rt: &mut Rt, object: Value, key: Value) -> Option<Value> {
    let map = exact_js_dict(rt, object)?;
    let key = Gc::<Str>::exact(key)?;
    if let Some(value) = named_own(rt, map, key)? { return Some(value); }
    let interp = vm_of(rt).interpreter();
    if object == interp.state(&JS_BUILTINS_KEY) { return None; }
    let root = interp.state(&JS_OBJECT_PROTO_KEY);
    if object == root { return Some(Value::UNDEFINED); }
    // Shared accessor descriptors hold no `[[Prototype]]` override (`properties::prototype`).
    if object.is_dict()
        && (dict::metadata(map).is_none() || map.shape.plain_table() || map.shape.strings() != 0
            || dict::metadata_shared(map))
    {
        let root = Gc::<Dict>::exact(root)?;
        return Some(named_own(rt, root, key)?.unwrap_or(Value::UNDEFINED));
    }
    named_inherited(rt, map, key, root)
}

#[cold]
fn named_inherited(rt: &mut Rt, mut map: Gc<Dict>, key: Gc<Str>, root: Value) -> Option<Value> {
    // Bound the leaf's work; long chains and exotic layers use the canonical walk.
    for _ in 0..4 {
        let parent = properties::prototype(rt, map).unwrap_or(root);
        if parent.is_none() { return Some(Value::UNDEFINED); }
        map = exact_js_dict(rt, parent)?;
        if let Some(value) = named_own(rt, map, key)? { return Some(value); }
        if parent == root { return Some(Value::UNDEFINED); }
    }
    None
}

#[inline(always)]
fn named_own(rt: &mut Rt, map: Gc<Dict>, key: Gc<Str>) -> Option<Option<Value>> {
    if let Some(index) = dict::shared_string_index(rt, map, key) {
        // Compact shapes are cleared on a lazy import or a string descriptor edit.
        if map.shape.strings() != 0 {
            // SAFETY: this shape fixes the ordinal of each live own string slot.
            return Some(index.map(|i| unsafe { dict::inline_value_at(map, i as u32) }));
        }
        return checked_value(rt, map, index.map_or(ABSENT, |i| i as u32));
    }
    let own = map.keys_version.get();
    // An accessor literal has no keys version of its own: all receivers of its template
    // share one layout (`dict::shared_layout_version`), which names the entry as well.
    let shared = if own == dict::KEYS_UNCACHEABLE { dict::shared_layout_version(map) } else { 0 };
    let version = if shared != 0 { shared } else { own };
    if version != 0 && version != dict::KEYS_UNCACHEABLE {
        let key = key.value(rt);
        let epoch = rt.heap().collection_count();
        if let Some(cache) = vm_of(rt).interpreter().js_named.get() {
            let entry = cache[slot(key, version)].get();
            if entry.version == version && entry.name == key.to_bits() && entry.epoch == epoch {
                if shared != 0 && entry.index != ABSENT {
                    // SAFETY: a receiver of the layout keeps one value word, inline or in
                    // its buffer, for each entry of its template, which the version names.
                    // None is a lazy import (`dict::shared_layout_owner`).
                    return Some(Some(unsafe { dict::shared_layout_value(map, entry.index) }));
                }
                return checked_value(rt, map, entry.index);
            }
        }
    }
    fill(rt, map, key, version)
}

#[inline(always)]
const fn slot(key: Value, version: u32) -> usize {
    ((key.addr() >> 4) ^ (version as usize).wrapping_mul(0x9e37_79b9)) & (SLOTS - 1)
}

#[inline(always)]
fn checked_value(rt: &Rt, map: Gc<Dict>, index: u32) -> Option<Option<Value>> {
    if index == ABSENT { return Some(None); }
    // SAFETY: the current layout or keys version pins this initialized data slot.
    let value = unsafe { dict::value_at(map, index) };
    (!rt.is_lazy_import(value)).then_some(Some(value))
}

#[cold]
fn fill(rt: &mut Rt, map: Gc<Dict>, key: Gc<Str>, version: u32) -> Option<Option<Value>> {
    if version == 0 && !map.shape.plain_table() && dict::learn_plain_table(rt, map)
        && let Some(index) = dict::shared_string_index(rt, map, key)
    {
        return checked_value(rt, map, index.map_or(ABSENT, |i| i as u32));
    }
    let key = key.value(rt);
    let index = match dict::find_fast(rt, map, key)? {
        Some(index) if !properties::is_accessor(rt, map, key) => u32::try_from(index).ok().filter(|&i| i != ABSENT)?,
        Some(_) => return None,
        None => ABSENT,
    };
    let value = checked_value(rt, map, index)?;
    let version = match dict::shared_layout_version(map) {
        0 => dict::keys_version(rt, map),
        shared => shared,
    };
    if version != 0 {
        let epoch = rt.heap().collection_count();
        let cache = vm_of(rt).interpreter().js_named.get_or_init(|| {
            vec![Cell::new(NameSlot::EMPTY); SLOTS].into_boxed_slice()
        });
        // Versions pin entries and named descriptors; the epoch protects only the weak key
        // identity against reuse. No object, backing pointer, or property value is retained.
        cache[slot(key, version)].set(NameSlot { name: key.to_bits(), epoch, version, index });
    }
    Some(value)
}

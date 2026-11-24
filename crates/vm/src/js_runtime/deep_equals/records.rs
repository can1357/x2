//! `compareObjects`'s structure fast path: only own, enumerable data properties.
//! An array-index name selects a different TS algorithm (including inherited keys),
//! even on a compact literal. Never use a structural mismatch until both key sets
//! are known to be eligible. `child` is speculative too: no guest calls or mutation.

use abi::Value;
use objects::dict::{self, Dict};
use objects::runtime::is_lazy_import;
use objects::string::Str;
use objects::{Gc, Rt};

use crate::js_runtime::{JS_BUILTINS_KEY, control, ops_helpers, state_rt, symbols};


/// Validate without coercion, returning whether a symbol pass is needed. Python dict
/// keys need not be JS property keys; enumeration might call their conversion hooks.
fn validate(dict: Gc<Dict>) -> Option<bool> {
    let mut cursor = 0;
    let mut has_symbols = false;
    while let Some((key, value)) = dict::next_item(dict, &mut cursor) {
        if is_lazy_import(value) {
            return None;
        }
        if let Some(text) = Gc::<Str>::exact(key) {
            if ops_helpers::property_index(text).is_some() {
                return None;
            }
        } else if symbols::is_symbol_value(key) {
            has_symbols = true;
        } else {
            return None;
        }
    }
    Some(has_symbols)
}

/// Both sets of keys were validated, so strings compare by content and symbols by
/// identity. Never ask a Python key for its hash or equality.
fn lookup(dict: Gc<Dict>, key: Value) -> Option<Value> {
    if let Some(text) = Gc::<Str>::exact(key) {
        return dict::get_str(dict, text);
    }
    let mut cursor = 0;
    while let Some((candidate, value)) = dict::next_item(dict, &mut cursor) {
        if candidate == key {
            return Some(value);
        }
    }
    None
}

fn keys_present(source: Gc<Dict>, target: Gc<Dict>, strict: bool) -> bool {
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(source, &mut cursor) {
        if (strict || !value.is_undefined()) && lookup(target, key).is_none() {
            return false;
        }
    }
    true
}

pub(super) fn compare(
    rt: &Rt,
    a: Value,
    b: Value,
    strict: bool,
    mut child: impl FnMut(Value, Value) -> Option<bool>,
) -> Option<bool> {
    let left = Gc::<Dict>::exact(a)?;
    let right = Gc::<Dict>::exact(b)?;

    let shape = left.shape.get();
    if shape != 0 && shape == right.shape.get() {
        // Only compact allocations have a shape. The JS global and the synthetic
        // iterator prototypes are born ordinary (`globals::install`, `protos::install`)
        // and never become compact. Overrides/descriptors on an exact dict materialize
        // it; JsProtoDict is a subtype, excluded above. Lazy imports clear the shape.
        // The shared shape fixes every string key's spelling and insertion order.
        let count = dict::len(left) as u32; // nonzero compact shapes fit MAX_INLINE_VALUES
        for i in 0..count {
            // SAFETY: a nonzero shape is a dense inline layout with `count` live slots.
            let key = unsafe { dict::key_at(left, i) };
            if ops_helpers::property_index(Gc::<Str>::exact(key)?).is_some() {
                return None;
            }
        }
        for i in 0..count {
            // SAFETY: the matching shapes pin identical dense slots; `child` never
            // calls into the guest or mutates either dictionary during the traversal.
            let (x, y) = unsafe { (dict::inline_value_at(left, i), dict::inline_value_at(right, i)) };
            if x != y && !child(x, y)? {
                return Some(false);
            }
        }
        return Some(true);
    }

    let global = state_rt(rt, &JS_BUILTINS_KEY);
    if a == global || b == global || dict::metadata(left).is_some() || dict::metadata(right).is_some()
        || control::prototype_iterator_slot(rt, left).is_some()
        || control::prototype_iterator_slot(rt, right).is_some()
    {
        // Descriptors, prototype overrides, lazily exposed globals, and the synthetic
        // @@iterator of builtin prototypes do not reduce to raw entries.
        return None;
    }
    // Both objects have the same intrinsic class. Bun's strict plain-object path
    // does not read guest-visible `Object.prototype.constructor` or `Object.name`.
    let symbols = validate(left)?;
    validate(right)?;
    if strict && dict::len(left) != dict::len(right) {
        return Some(false);
    }
    // The TS comparator checks *all* required keys in both directions before
    // comparing any children. Equal cardinalities plus inclusion suffice in strict
    // mode; loose mode ignores an extra undefined on either side, but not null.
    if !keys_present(left, right, strict) || !strict && !keys_present(right, left, false) {
        return Some(false);
    }
    // Object.keys order, then Object.getOwnPropertySymbols order, irrespective of
    // interleaving in the backing table. No materialized pairs or key snapshots.
    for symbol_pass in [false, true] {
        if symbol_pass && !symbols {
            break;
        }
        let mut cursor = 0;
        while let Some((key, x)) = dict::next_item(left, &mut cursor) {
            if key.is_str() == symbol_pass {
                continue;
            }
            if let Some(y) = lookup(right, key) && !child(x, y)? {
                return Some(false);
            }
        }
    }
    Some(true)
}

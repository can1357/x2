//! `compareObjects`'s structure fast path: only own, enumerable data properties.
//! An array-index name selects a different TS algorithm (including inherited keys),
//! even on a compact literal. Never use a structural mismatch until both key sets
//! are known to be eligible. `child` is speculative too: no guest calls or mutation.

use abi::Value;
use objects::dict::{self, Dict};
use objects::runtime::is_lazy_import;
use objects::string::Str;
use objects::{Gc, Rt};

use crate::js_runtime::{JS_BUILTINS_KEY, control, ops_helpers, properties, state_rt, symbols};


/// Validate without coercion and count the enumerable entries. A Python dict key
/// need not be a JS property key; enumerating it could call a conversion hook.
fn validate(dict: Gc<Dict>) -> Option<Record> {
    // A metadata entry must only hide an own symbol's data value. In particular
    // decline prototype overrides, accessors and the hidden-builtin marker.
    let hidden = dict::metadata(dict);
    if let Some(meta) = hidden {
        let mut cursor = 0;
        while let Some((key, flags)) = dict::next_item(meta, &mut cursor) {
            if !symbols::is_symbol_value(key) || !flags.is_int()
                || flags.as_int() as u32 & (properties::ENUMERABLE | properties::ACCESSOR) != 0
            {
                return None;
            }
        }
    }
    let mut count = dict::len(dict);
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
            if hidden.is_some_and(|meta| lookup(meta, key).is_some()) {
                count -= 1;
            } else {
                has_symbols = true;
            }
        } else {
            return None;
        }
    }
    Some(Record { dict, hidden, count, has_symbols })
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

#[derive(Clone, Copy)]
struct Record {
    dict: Gc<Dict>,
    hidden: Option<Gc<Dict>>,
    count: usize,
    has_symbols: bool,
}

impl Record {
    fn enumerable(self, key: Value) -> bool {
        key.is_str() || self.hidden.is_none_or(|meta| lookup(meta, key).is_none())
    }

    fn next(self, cursor: &mut usize) -> Option<(Value, Value)> {
        while let Some((k, v)) = dict::next_item(self.dict, cursor) {
            if self.enumerable(k) { return Some((k, v)); }
        }
        None
    }
}

fn keys_present(source: Record, target: Record, strict: bool, limit: usize) -> bool {
    let mut cursor = 0;
    let mut required = 0;
    while let Some((key, value)) = source.next(&mut cursor) {
        if !strict && value.is_undefined() { continue; }
        required += 1;
        if required > limit || lookup(target.dict, key).is_none() || strict && !target.enumerable(key) {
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
    if a == global || b == global
        || control::prototype_iterator_slot(rt, left).is_some()
        || control::prototype_iterator_slot(rt, right).is_some()
    {
        // Lazily exposed globals and a builtin's synthetic @@iterator are not raw entries.
        return None;
    }
    // Both objects have the same intrinsic class. Bun's strict plain-object path
    // does not read guest-visible `Object.prototype.constructor` or `Object.name`.
    let left = validate(left)?;
    let right = validate(right)?;
    if strict && left.count != right.count {
        return Some(false);
    }
    // Data records constructed from the same schema usually have the same ordered
    // string keys, even when they aren't compact literals. Two lockstep walks then
    // replace the per-field hash lookups. Prove all names first, before any child.
    if left.count == right.count && !left.has_symbols && !right.has_symbols {
        let (mut a, mut b) = (0, 0);
        let same_keys = (0..left.count).all(|_| {
            let (x, _) = left.next(&mut a).expect("validated key count");
            let (y, _) = right.next(&mut b).expect("validated key count");
            x == y || objects::string::eq(Gc::<Str>::exact(x).expect("string key"), Gc::<Str>::exact(y).expect("string key"))
        });
        if same_keys {
            let (mut a, mut b) = (0, 0);
            while let Some((_, x)) = left.next(&mut a) {
                let (_, y) = right.next(&mut b).expect("matching keys");
                if x != y && !child(x, y)? { return Some(false); }
            }
            return Some(true);
        }
    }
    // The TS comparator checks *all* required keys in both directions before
    // comparing any children. Equal cardinalities plus inclusion suffice in strict
    // mode; loose mode ignores an extra undefined on either side, but not null.
    if !keys_present(left, right, strict, usize::MAX) || !strict && !keys_present(right, left, false, left.count) {
        return Some(false);
    }
    // Object.keys order, then Object.getOwnPropertySymbols order, irrespective of
    // interleaving in the backing table. No materialized pairs or key snapshots.
    for symbol_pass in [false, true] {
        if symbol_pass && !left.has_symbols {
            break;
        }
        let mut cursor = 0;
        while let Some((key, x)) = left.next(&mut cursor) {
            if key.is_str() == symbol_pass {
                continue;
            }
            if let Some(y) = lookup(right.dict, key) && x != y && !child(x, y)? {
                return Some(false);
            }
        }
    }
    Some(true)
}

//! Static object literals: precompute the probe table once; never share mutable storage.

use core::mem;
use core::ptr;
use std::collections::HashMap;

use abi::Value;

use super::{
    Dict, FrozenDict, KEYS_UNCACHEABLE, MODE_COLLISIONS, allocate_table, frozen, index_width,
    new_with_type, reserve_strings, setitem,
};
use crate::string::{self, Str};
use crate::{BuiltinType, Exc, Gc, PyResult, Rt, intern};

/// Bound the retained spelling data as well as the number of IDs. These are optimization
/// hints: a layout that doesn't fit still gets a fully functional template and dictionary.
const MAX_SHAPE_WORDS: usize = 1 << 20;

#[derive(Default)]
pub(crate) struct ShapeIds {
    ids: HashMap<Box<[u32]>, u16>,
    words: usize,
    scratch: Vec<u32>,
}

impl ShapeIds {
    /// Intern the *ordered*, length-prefixed spellings. Do not key on GC
    /// addresses (interned names can die) or hashes alone (two names can collide).
    fn intern(&mut self, table: Gc<Dict>) -> u16 {
        let count = table.used.get();
        if count == 0 || count > MAX_SHAPE_WORDS {
            return 0;
        }
        let names = (0..count).map(|i| {
            Gc::<Str>::exact(table.entry_unhashed(i).key).expect("dense string literal template")
        });
        let Some(words) = names.clone().try_fold(count, |n, key| {
            n.checked_add(string::len(key)).filter(|&n| n <= MAX_SHAPE_WORDS)
        }) else {
            return 0;
        };
        let key = &mut self.scratch;
        key.clear();
        if key.try_reserve_exact(words).is_err() {
            return 0;
        }
        for name in names {
            // Even the whole layout fits in MAX_SHAPE_WORDS.
            key.push(string::len(name) as u32);
            key.extend(string::code_points(name));
        }
        if let Some(&id) = self.ids.get(key.as_slice()) {
            return id;
        }
        let Ok(id) = u16::try_from(self.ids.len() + 1) else {
            return 0;
        };
        if self.words + words > MAX_SHAPE_WORDS || self.ids.try_reserve(1).is_err() {
            return 0;
        }
        self.words += words;
        self.ids.insert(mem::take(key).into_boxed_slice(), id);
        id
    }
}

/// Builds an exact frozen template from already rooted, ordered, distinct string keys.
/// Its values are `None`; its string entries are dense, starting at zero. Only its shape ID
/// (not its keys version) is shared with other literals of the same layout.
pub fn literal_template(
    rt: &mut Rt,
    names: impl ExactSizeIterator<Item = Value>,
) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::FrozenDict);
    let template = frozen::allocate(rt, ty)?;
    let table = FrozenDict::table(template);
    reserve_strings(rt, table, names.len())?;
    for (i, name) in names.enumerate() {
        let Some(text) = Gc::<Str>::exact(name) else {
            return Err(rt.raise(Exc::SystemError, "non-string object literal key"));
        };
        let name = if string::is_interned(text) {
            name
        } else {
            intern::intern(rt, text)?
        };
        setitem(rt, table, name, Value::NONE)?;
        if table.used.get() == i {
            return Err(rt.raise(Exc::SystemError, "duplicate object literal key"));
        }
    }
    table
        .shape
        .set(rt.shared.get_mut().literal_shapes.intern(table));
    Ok(template.value(rt))
}

/// Instantiates already rooted values in an exact mutable dict with independent storage. Check
/// the format even for a `FrozenDict`: a Python-created one may have general keys, holes
/// from a table clone, or a different arity. A dense exact-string table works without an
/// assigned shape (including when the runtime's ID budget is exhausted).
pub fn from_literal_template(
    rt: &mut Rt,
    template: Gc<FrozenDict>,
    values: &[Value],
) -> PyResult<Value> {
    let source = FrozenDict::table(template);
    let count = values.len();
    if template.ty() != rt.ty(BuiltinType::FrozenDict)
        || source.general()
        || source.entries_len.get() != count
        || source.used.get() != count
    {
        return Err(rt.raise(Exc::SystemError, "invalid object literal template"));
    }
    let ty = rt.ty(BuiltinType::Dict);
    let dict = new_with_type(rt, ty)?;
    if count != 0 {
        let slots = source.slots.get();
        let width = index_width(slots);
        let (entries, indices) = allocate_table(rt, slots, 2, width)?;
        let collisions = source.mode.get() & MODE_COLLISIONS;
        let flags = if collisions == 0 { 0 } else { slots };
        // SAFETY: both tables have `slots` buckets of this width. When collisions are
        // tracked, the preceding flag bytes are initialized too and copied with them.
        unsafe {
            ptr::copy_nonoverlapping(
                source.indices.get().sub(flags),
                indices.as_ptr().sub(flags),
                flags + slots * width,
            );
        }
        let mut lazy = false;
        let keys = source.entries.get();
        for (i, &value) in values.iter().enumerate() {
            // SAFETY: checked above that the source holds `count` dense two-word entries.
            // The destination has identical capacity; no allocation until fully published.
            unsafe {
                let pair = entries.as_ptr().add(i * 2);
                pair.write(keys.add(i * 2).read());
                pair.add(1).write(value);
            }
            lazy |= rt.is_lazy_import(value);
        }
        dict.indices.set(indices.as_ptr());
        dict.entries.set(entries.as_ptr());
        dict.slots.set(slots);
        dict.mode.set(collisions);
        dict.entries_len.set(count);
        dict.used.set(count);
        dict.usable.set(source.usable.get());
        if lazy {
            dict.keys_version.set(KEYS_UNCACHEABLE);
        } else {
            dict.shape.set(source.shape.get());
        }
        // Installing a new buffer requires a full-owner barrier, not a per-entry barrier.
        rt.barrier(dict);
    }
    Ok(dict.value(rt))
}

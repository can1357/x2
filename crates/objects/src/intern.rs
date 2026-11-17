//! Runtime-owned weak string interning; entries never keep their strings alive.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use abi::Value;
use gc::{CollectionKind, Liveness};

use crate::string::{self, Str};
use crate::{ErrArg, Exc, Gc, PyResult, Rt};

/// Capacity the young list keeps across a collection.
const YOUNG_RETAINED: usize = 256;

/// A weak table of exact strings, keyed by their cached keyed content hash.
///
/// Keyed 64-bit hashes almost never collide, so the main map holds one string per hash in a
/// 16-byte entry (the table is a resident cost of every interpreter); later strings with the
/// same hash wait in `collisions`, oldest first, and the oldest moves up when the main
/// entry dies.
#[derive(Default)]
pub struct Interned {
    buckets: HashMap<i64, Value>,
    collisions: HashMap<i64, Vec<Value>>,
    /// Entries added since the last collection, with their hashes. Every older entry
    /// survived a collection, so it is old and a minor collection cannot free it.
    young: Vec<(i64, Value)>,
}

impl Interned {
    /// Create an empty table without allocating.
    pub fn new() -> Self {
        Self {
            buckets: HashMap::new(),
            collisions: HashMap::new(),
            young: Vec::new(),
        }
    }

    /// Count canonical strings, including all entries in collision buckets.
    pub(crate) fn count(&self) -> usize {
        self.buckets.len() + self.collisions.values().map(Vec::len).sum::<usize>()
    }

    /// The canonical string with `hash` that `matches` accepts, oldest first.
    fn find(&self, hash: i64, mut matches: impl FnMut(Value) -> bool) -> Option<Value> {
        let &first = self.buckets.get(&hash)?;
        if matches(first) {
            return Some(first);
        }
        self.collisions
            .get(&hash)?
            .iter()
            .copied()
            .find(|&value| matches(value))
    }

    /// Removes the dead entry `value` with `hash`, moving the oldest collision up.
    fn remove(&mut self, hash: i64, value: Value) {
        if self.buckets.get(&hash) == Some(&value) {
            match self.collisions.get_mut(&hash) {
                Some(values) => {
                    let next = values.remove(0);
                    if values.is_empty() {
                        self.collisions.remove(&hash);
                    }
                    self.buckets.insert(hash, next);
                }
                None => {
                    self.buckets.remove(&hash);
                }
            }
        } else if let Some(values) = self.collisions.get_mut(&hash) {
            values.retain(|&entry| entry != value);
            if values.is_empty() {
                self.collisions.remove(&hash);
            }
        }
    }

    /// Remove dead weak entries before their storage is reclaimed by the collector. A minor
    /// collection visits only the entries added since the last collection; a major visits all.
    pub fn sweep(&mut self, liveness: &Liveness<'_>) {
        if liveness.kind() == CollectionKind::Minor {
            let young = core::mem::take(&mut self.young);
            for &(hash, value) in &young {
                if !liveness.is_live(value) {
                    self.remove(hash, value);
                }
            }
            // Keep the allocation; `clear` below empties it.
            self.young = young;
        } else {
            self.collisions.retain(|_, values| {
                values.retain(|&value| liveness.is_live(value));
                !values.is_empty()
            });
            let collisions = &mut self.collisions;
            self.buckets.retain(|hash, value| {
                if liveness.is_live(*value) {
                    return true;
                }
                let Some(values) = collisions.get_mut(hash) else {
                    return false;
                };
                *value = values.remove(0);
                if values.is_empty() {
                    collisions.remove(hash);
                }
                true
            });
        }
        // Every survivor of a collection is old. Start-up interns thousands of names at once;
        // keep only a small young list afterwards instead of that peak's capacity.
        self.young.clear();
        self.young.shrink_to(YOUNG_RETAINED);
    }
}

/// Intern a static UTF-8 spelling, returning the canonical exact string.
pub fn intern_static(rt: &mut Rt, spelling: &'static str) -> PyResult<Value> {
    if spelling.is_ascii() {
        let hash = crate::hashing::hash_bytes(rt, spelling.as_bytes());
        let found = rt.interned.find(hash, |value| {
            let text = Gc::<Str>::downcast(value).expect("interned string");
            string::code_points(text).eq(spelling.bytes().map(u32::from))
        });
        if let Some(value) = found {
            return Ok(value);
        }
        let value = string::from_str(rt, spelling)?;
        return insert(rt, Gc::downcast(value).expect("string constructor"), hash);
    }
    let value = string::from_str(rt, spelling)?;
    intern(rt, Gc::downcast(value).expect("string constructor"))
}

/// Return the canonical exact string and ensure its content hash is cached.
pub fn intern(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    let value = string::exact(rt, text)?;
    let text = Gc::<Str>::downcast(value).expect("exact string copy");
    let hash = string::hash(rt, text);
    let found = rt.interned.find(hash, |candidate| {
        let other = Gc::<Str>::downcast(candidate).expect("interned string");
        string::eq(text, other)
    });
    if let Some(value) = found {
        return Ok(value);
    }
    insert(rt, text, hash)
}

fn insert(rt: &mut Rt, text: Gc<Str>, hash: i64) -> PyResult<Value> {
    let value = text.value(rt);
    rt.interned
        .buckets
        .try_reserve(1)
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    if rt.interned.young.try_reserve(1).is_err() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    if let Entry::Vacant(slot) = rt.interned.buckets.entry(hash) {
        slot.insert(value);
    } else {
        let collisions = &mut rt.interned.collisions;
        if collisions.try_reserve(1).is_err() {
            return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
        }
        let values = collisions.entry(hash).or_default();
        if values.try_reserve(1).is_err() {
            if values.is_empty() {
                collisions.remove(&hash);
            }
            return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
        }
        values.push(value);
    }
    rt.interned.young.push((hash, value));
    string::mark_interned(text, hash);
    Ok(value)
}

//! Runtime-owned weak string interning; entries never keep their strings alive.

use std::collections::HashMap;
use std::collections::TryReserveError;
use std::collections::hash_map::Entry;

use abi::Value;
use gc::{CollectionKind, Liveness};

use crate::string::{self, Str};
use crate::{ErrArg, Exc, Gc, PyResult, Rt};

/// Capacity the young list keeps across a collection.
const YOUNG_RETAINED: usize = 256;

/// The canonical strings of one content hash: almost always exactly one (keyed 64-bit hashes
/// rarely collide), kept inline so an interned string costs only its map entry.
enum Bucket {
    /// The only string with this hash.
    One(Value),
    /// Strings whose hashes collide, oldest first.
    Many(Box<[Value]>),
}

impl Bucket {
    /// The strings, oldest first.
    fn as_slice(&self) -> &[Value] {
        match self {
            Self::One(value) => core::slice::from_ref(value),
            Self::Many(values) => values,
        }
    }

    /// Adds `value` after the strings already there.
    fn push(&mut self, value: Value) -> Result<(), TryReserveError> {
        let old = self.as_slice();
        let mut values = Vec::new();
        values.try_reserve_exact(old.len() + 1)?;
        values.extend_from_slice(old);
        values.push(value);
        *self = Self::Many(values.into_boxed_slice());
        Ok(())
    }

    /// Keeps the strings `keep` accepts; false when none is left.
    fn retain(&mut self, mut keep: impl FnMut(Value) -> bool) -> bool {
        match self {
            Self::One(value) => keep(*value),
            Self::Many(values) => {
                let kept: Vec<Value> =
                    values.iter().copied().filter(|&value| keep(value)).collect();
                *self = match kept.len() {
                    0 => return false,
                    1 => Self::One(kept[0]),
                    _ => Self::Many(kept.into_boxed_slice()),
                };
                true
            }
        }
    }
}

/// A weak table of exact strings, bucketed by their cached keyed content hash.
#[derive(Default)]
pub struct Interned {
    buckets: HashMap<i64, Bucket>,
    /// Entries added since the last collection, with their hashes. Every older entry
    /// survived a collection, so it is old and a minor collection cannot free it.
    young: Vec<(i64, Value)>,
}

impl Interned {
    /// Create an empty table without allocating.
    pub fn new() -> Self {
        Self {
            buckets: HashMap::new(),
            young: Vec::new(),
        }
    }

    /// Count canonical strings, including all entries in collision buckets.
    pub(crate) fn count(&self) -> usize {
        self.buckets.values().map(|bucket| bucket.as_slice().len()).sum()
    }

    /// Remove dead weak entries before their storage is reclaimed by the collector. A minor
    /// collection visits only the entries added since the last collection; a major visits all.
    pub fn sweep(&mut self, liveness: &Liveness<'_>) {
        if liveness.kind() == CollectionKind::Minor {
            for &(hash, value) in &self.young {
                if liveness.is_live(value) {
                    continue;
                }
                let Some(bucket) = self.buckets.get_mut(&hash) else {
                    continue;
                };
                if !bucket.retain(|entry| entry != value) {
                    self.buckets.remove(&hash);
                }
            }
        } else {
            self.buckets
                .retain(|_, bucket| bucket.retain(|value| liveness.is_live(value)));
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
        if let Some(bucket) = rt.interned.buckets.get(&hash) {
            for &value in bucket.as_slice() {
                let text = Gc::<Str>::downcast(value).expect("interned string");
                if string::code_points(text).eq(spelling.bytes().map(u32::from)) {
                    return Ok(value);
                }
            }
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
    if let Some(bucket) = rt.interned.buckets.get(&hash) {
        for &candidate in bucket.as_slice() {
            let other = Gc::<Str>::downcast(candidate).expect("interned string");
            if string::eq(text, other) {
                return Ok(candidate);
            }
        }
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
    match rt.interned.buckets.entry(hash) {
        Entry::Vacant(slot) => {
            slot.insert(Bucket::One(value));
        }
        Entry::Occupied(mut slot) => {
            if slot.get_mut().push(value).is_err() {
                return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
            }
        }
    }
    rt.interned.young.push((hash, value));
    string::mark_interned(text, hash);
    Ok(value)
}

//! Runtime-owned weak string interning; entries never keep their strings alive.

use std::collections::HashMap;

use abi::Value;
use gc::{CollectionKind, Liveness};

use crate::string::{self, Str};
use crate::{ErrArg, Exc, Gc, PyResult, Rt};

/// A weak table of exact strings, bucketed by their cached keyed content hash.
#[derive(Default)]
pub struct Interned {
    buckets: HashMap<i64, Vec<Value>>,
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
        self.buckets.values().map(Vec::len).sum()
    }

    /// Remove dead weak entries before their storage is reclaimed by the collector. A minor
    /// collection visits only the entries added since the last collection; a major visits all.
    pub fn sweep(&mut self, liveness: &Liveness<'_>) {
        if liveness.kind() == CollectionKind::Minor {
            for &(hash, value) in &self.young {
                if liveness.is_live(value) {
                    continue;
                }
                let Some(values) = self.buckets.get_mut(&hash) else {
                    continue;
                };
                values.retain(|&entry| entry != value);
                if values.is_empty() {
                    self.buckets.remove(&hash);
                }
            }
        } else {
            self.buckets.retain(|_, values| {
                values.retain(|&value| liveness.is_live(value));
                !values.is_empty()
            });
        }
        // Every survivor of a collection is old.
        self.young.clear();
    }
}

/// Intern a static UTF-8 spelling, returning the canonical exact string.
pub fn intern_static(rt: &mut Rt, spelling: &'static str) -> PyResult<Value> {
    if spelling.is_ascii() {
        let hash = crate::hashing::hash_bytes(rt, spelling.as_bytes());
        if let Some(values) = rt.interned.buckets.get(&hash) {
            for &value in values {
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
    if let Some(values) = rt.interned.buckets.get(&hash) {
        for &candidate in values {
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
    let bucket = rt.interned.buckets.entry(hash).or_default();
    if bucket.try_reserve(1).is_err() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    bucket.push(value);
    rt.interned.young.push((hash, value));
    string::mark_interned(text, hash);
    Ok(value)
}

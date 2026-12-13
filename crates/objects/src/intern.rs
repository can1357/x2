//! Runtime-owned weak string interning; entries never keep their strings alive, except the
//! cached results of [`intern_static`].

use core::hash::{BuildHasherDefault, Hasher};
use core::hint::cold_path;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use abi::Value;
use gc::{CollectionKind, Liveness, Roots};

use crate::string::{self, Str};
use crate::{ErrArg, Exc, Gc, PyResult, Rt};

/// Capacity the young list keeps across a collection.
const YOUNG_RETAINED: usize = 256;

/// Entries the canonical strings' map and young list first make room for: about what an
/// interpreter's start-up interns (1,300 names without `site`, 2,200 with it, 3,700 for a
/// JS main), so the table is sized once instead of doubling through a dozen sizes and
/// leaving each smaller one behind as freed, dirty memory.
const INITIAL_ENTRIES: usize = 2048;

/// [`INITIAL_ENTRIES`] for the statically spelled names: room for 1,792 (the table they fill
/// at start-up).
const INITIAL_STATICS: usize = 1024;

/// Reserves room for one more entry in `map`, `initial` at once when it never had room.
fn reserve_one<K: core::hash::Hash + Eq, V, S: core::hash::BuildHasher>(
    map: &mut HashMap<K, V, S>,
    initial: usize,
) -> bool {
    map.try_reserve(if map.capacity() == 0 { initial } else { 1 }).is_ok()
}

/// [`reserve_one`] for a young list.
fn reserve_young<T>(young: &mut Vec<T>, initial: usize) -> bool {
    young.try_reserve(if young.capacity() == 0 { initial } else { 1 }).is_ok()
}

/// A weak table of exact strings, keyed by their cached keyed content hash.
///
/// Keyed 64-bit hashes almost never collide, so the main map holds one string per hash in a
/// 16-byte entry (the table is a resident cost of every interpreter); later strings with the
/// same hash wait in `collisions`, oldest first, and the oldest moves up when the main
/// entry dies.
#[derive(Default)]
pub struct Interned {
    buckets: HashMap<i64, Value, BuildHasherDefault<ContentHasher>>,
    collisions: HashMap<i64, Vec<Value>, BuildHasherDefault<ContentHasher>>,
    /// Entries added since the last collection, with their hashes, and the large strs a
    /// minor kept young once (`gc.md`). Every other entry survived a collection, so it is old
    /// and a minor collection cannot free it.
    young: Vec<(i64, Value)>,
    /// [`intern_static`]'s results by spelling address, with the spelling's length: CPython's
    /// statically allocated identifiers. Strong roots, so the canonical string stays in the
    /// weak table; a program has a fixed, small set of static spellings.
    statics: HashMap<usize, (usize, Value), BuildHasherDefault<AddressHasher>>,
    /// The `statics` values added since the last collection. Every older one was reported
    /// as a root to a collection and is old, so a minor collection reports only these.
    young_statics: Vec<Value>,
}

/// Hashes a key that is a string's keyed content hash already: it is used as it is, as a
/// dict uses it (hashing it again with a seeded hasher costs a SipHash round per lookup).
#[derive(Default)]
struct ContentHasher(u64);

impl Hasher for ContentHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(byte);
        }
    }

    fn write_i64(&mut self, hash: i64) {
        self.0 = hash as u64;
    }
}

/// Hashes a spelling address: no seed is needed, the keys are not attacker controlled.
#[derive(Default)]
struct AddressHasher(u64);

impl Hasher for AddressHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_usize(&mut self, address: usize) {
        let mixed = (address as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ (mixed >> 29);
    }
}

impl Interned {
    /// Create an empty table without allocating.
    pub fn new() -> Self {
        Self {
            buckets: HashMap::default(),
            collisions: HashMap::default(),
            young: Vec::new(),
            statics: HashMap::default(),
            young_statics: Vec::new(),
        }
    }

    /// Reports the cached static spellings, which are strong: in a minor collection only
    /// those added since the last collection, since the rest are old.
    pub(crate) fn report(&self, roots: &mut Roots<'_>) {
        if roots.kind() == CollectionKind::Minor {
            roots.values(&self.young_statics);
            return;
        }
        for &(_, value) in self.statics.values() {
            roots.value(value);
        }
    }

    /// The canonical strings, and the cached static spellings as `(spelling address, length,
    /// string)`, for a heap image (ADR 0213).
    pub(crate) fn image_contents(&self) -> (Vec<Value>, Vec<(usize, usize, Value)>) {
        let strings = self
            .buckets
            .values()
            .copied()
            .chain(self.collisions.values().flatten().copied())
            .collect();
        let statics = self
            .statics
            .iter()
            .map(|(&address, &(length, value))| (address, length, value))
            .collect();
        (strings, statics)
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
            let mut young = core::mem::take(&mut self.young);
            young.retain(|&(hash, value)| {
                if !liveness.is_live(value) {
                    self.remove(hash, value);
                    return false;
                }
                // A large str a minor keeps young once is visited again by the next.
                liveness.is_young(value)
            });
            self.young = young;
        } else {
            self.young.clear();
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
        // Every other survivor of a collection is old. Start-up interns thousands of names at
        // once; keep only a small young list afterwards instead of that peak's capacity.
        self.young.shrink_to(YOUNG_RETAINED);
        // The collection reported every young static as a root, so all of them are old now.
        self.young_statics.clear();
        self.young_statics.shrink_to(YOUNG_RETAINED);
    }
}

/// Rebuilds the table of a restored heap image (ADR 0213): enters each canonical string of
/// `strings` (whose cached hashes were reset) under the runtime's hash key, and records the
/// cached static spellings `statics` (`(spelling address in this process, length, string)`).
///
/// # Errors
/// `MemoryError` when the table cannot grow.
pub(crate) fn image_restore(
    rt: &mut Rt,
    strings: &[Value],
    statics: &[(usize, usize, Value)],
) -> PyResult<()> {
    for &value in strings {
        let text = Gc::<Str>::downcast(value).expect("an interned string");
        let hash = string::hash(rt, text);
        insert(rt, text, hash)?;
    }
    let table = &mut rt.shared_mut().interned;
    if table.statics.try_reserve(statics.len()).is_err() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    for &(address, length, value) in statics {
        table.statics.insert(address, (length, value));
    }
    Ok(())
}

/// Looks up a previously interned static spelling without allocating or raising.
#[inline]
pub fn static_value(rt: &Rt, spelling: &'static str) -> Option<Value> {
    let (length, value) = rt.shared().interned.statics.get(&(spelling.as_ptr() as usize))?;
    (*length == spelling.len()).then_some(*value)
}

/// Intern a static UTF-8 spelling, returning the canonical exact string.
pub fn intern_static(rt: &mut Rt, spelling: &'static str) -> PyResult<Value> {
    let address = spelling.as_ptr() as usize;
    if let Some(value) = static_value(rt, spelling) {
        return Ok(value);
    }
    let value = intern_str(rt, spelling)?;
    let interned = &mut rt.shared_mut().interned;
    if reserve_one(&mut interned.statics, INITIAL_STATICS)
        && reserve_young(&mut interned.young_statics, INITIAL_STATICS)
    {
        interned.statics.insert(address, (spelling.len(), value));
        interned.young_statics.push(value);
    } else {
        cold_path();
    }
    Ok(value)
}

/// Interns UTF-8 text, looking up ASCII spellings before allocating a string.
pub fn intern_str(rt: &mut Rt, spelling: &str) -> PyResult<Value> {
    if spelling.is_ascii() {
        // SAFETY: checked above.
        return unsafe { intern_ascii(rt, spelling.as_bytes()) };
    }
    let value = string::from_str(rt, spelling)?;
    intern(rt, Gc::downcast(value).expect("string constructor"))
}

/// Intern validated ASCII without constructing an intermediate string on a hit.
///
/// # Safety
/// Every byte in `bytes` must be ASCII.
pub unsafe fn intern_ascii(rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
    let hash = crate::hashing::hash_bytes(rt, bytes);
    if let Some(value) = find_latin1(rt, bytes, hash) {
        return Ok(value);
    }
    let observed = rt.heap().alloc_observed();
    // SAFETY: caller contract.
    let value = unsafe { string::from_ascii_unchecked(rt, bytes) }?;
    // An allocation observer can have interned this spelling while creating the str.
    if observed && let Some(other) = find_latin1(rt, bytes, hash) {
        return Ok(other);
    }
    insert(rt, Gc::downcast(value).expect("string constructor"), hash)
}

/// Looks up already-interned Latin-1 units using their keyed hash. No allocation,
/// interning or guest code; an arbitrary input spelling need not enter the table.
pub(crate) fn find_latin1(rt: &Rt, bytes: &[u8], hash: i64) -> Option<Value> {
    rt.shared().interned.find(hash, |value| {
        let text = Gc::<Str>::downcast(value).expect("interned string");
        string::narrow_units(&text).map_or_else(
            || string::code_points(text).eq(bytes.iter().copied().map(u32::from)),
            |units| units == bytes,
        )
    })
}

/// Look up the canonical spelling without inserting/allocating (e.g. for a bounded
/// dynamic shape edge keyed by an interned name).
pub(crate) fn existing(rt: &Rt, text: Gc<Str>) -> Option<Value> {
    if string::is_interned(text) {
        return Some(text.value(rt));
    }
    rt.shared().interned.find(string::hash(rt, text), |candidate| {
        string::eq(text, Gc::<Str>::downcast(candidate).expect("interned string"))
    })
}

/// Return the canonical exact string and ensure its content hash is cached.
pub fn intern(rt: &mut Rt, text: Gc<Str>) -> PyResult<Value> {
    let value = string::exact(rt, text)?;
    let text = Gc::<Str>::downcast(value).expect("exact string copy");
    let hash = string::hash(rt, text);
    let found = rt.shared().interned.find(hash, |candidate| {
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
    let table = &mut rt.shared_mut().interned;
    if !reserve_one(&mut table.buckets, INITIAL_ENTRIES)
        || !reserve_young(&mut table.young, INITIAL_ENTRIES)
    {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    if let Entry::Vacant(slot) = table.buckets.entry(hash) {
        slot.insert(value);
    } else {
        let collisions = &mut table.collisions;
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
    table.young.push((hash, value));
    string::mark_interned(text, hash);
    Ok(value)
}

//! Fast hash tables for internal keys, and an index over keys stored elsewhere.
//!
//! Use for tables that do not depend on iteration order or require a keyed hash. [`FastHasher`] is not collision-resistant against crafted input.

use core::hash::{BuildHasherDefault, Hash, Hasher};
use std::collections::{HashMap, HashSet};

/// Odd 64-bit multiplier of the mix (the fractional part of the golden ratio).
const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// Added after each mix, so a run of zero words does not stay at zero.
const INCREMENT: u64 = 0x243f_6a88_85a3_08d3;

/// A fast non-cryptographic hasher: one folded 64×64→128-bit multiply per eight input bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct FastHasher(u64);

impl FastHasher {
    #[inline]
    fn mix(&mut self, word: u64) {
        let product = u128::from(self.0 ^ word) * u128::from(MULTIPLIER);
        self.0 = ((product as u64) ^ ((product >> 64) as u64)).wrapping_add(INCREMENT);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.mix(u64::from_le_bytes(*chunk));
        }
        // Two fixed-width loads may overlap: their common bytes are ORed at the same
        // shift. This leaves all unused bits zero without a variable-sized memcpy
        // for the tail of every identifier. Neither load can cross the end of `rest`.
        let n = rest.len();
        let tail = if let (Some(first), Some(last)) = (rest.first_chunk::<4>(), rest.last_chunk()) {
            let lo = u64::from(u32::from_le_bytes(*first));
            let hi = u64::from(u32::from_le_bytes(*last));
            lo | (hi << ((n - 4) * 8))
        } else if let (Some(first), Some(last)) = (rest.first_chunk::<2>(), rest.last_chunk()) {
            let lo = u64::from(u16::from_le_bytes(*first));
            let hi = u64::from(u16::from_le_bytes(*last));
            lo | (hi << ((n - 2) * 8))
        } else {
            u64::from(rest.first().copied().unwrap_or(0))
        };
        // The length in the top byte keeps `"a"` and `"a\0"` apart.
        self.mix(tail | ((n as u64) << 60));
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.mix(u64::from(value));
    }

    #[inline]
    fn write_u16(&mut self, value: u16) {
        self.mix(u64::from(value));
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.mix(u64::from(value));
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.mix(value);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.mix(value as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Builds [`FastHasher`]s.
pub type FastBuild = BuildHasherDefault<FastHasher>;

/// A `HashMap` hashed with [`FastHasher`].
pub type FastMap<K, V> = HashMap<K, V, FastBuild>;

/// A `HashSet` hashed with [`FastHasher`].
pub type FastSet<T> = HashSet<T, FastBuild>;

/// The [`FastHasher`] hash of `value`.
#[inline]
pub fn hash_of<T: Hash + ?Sized>(value: &T) -> u64 {
    let mut hasher = FastHasher::default();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Hash of a standalone spelling (not a field in a composite key). `write`
/// already distinguishes the final byte count, so no `str::hash` terminator is needed.
#[inline]
pub fn hash_text(text: &str) -> u64 {
    let mut hasher = FastHasher::default();
    hasher.write(text.as_bytes());
    hasher.finish()
}

/// An open-addressing hash index over entries the caller stores itself (by position in a
/// vector), so each key is kept once: the index holds only a 32-bit hash and the position.
///
/// Callers hash keys consistently and insert a key only after [`IndexTable::find`] missed it.
#[derive(Clone, Debug, Default)]
pub struct IndexTable {
    /// `(hash, entry)` per slot, `entry == EMPTY` when free; empty or a power of two long.
    slots: Vec<(u32, u32)>,
    len: usize,
}

impl IndexTable {
    const EMPTY: u32 = u32::MAX;

    /// An empty index (no allocation until the first insert).
    pub const fn new() -> Self {
        Self { slots: Vec::new(), len: 0 }
    }

    /// Removes the indexed entries without releasing their backing storage.
    pub fn clear(&mut self) {
        if self.len != 0 {
            self.slots.fill((0, Self::EMPTY));
            self.len = 0;
        }
    }

    const fn short(hash: u64) -> u32 {
        (hash ^ (hash >> 32)) as u32
    }

    /// The entry stored under `hash` for which `matches` holds.
    #[inline]
    pub fn find(&self, hash: u64, matches: impl FnMut(u32) -> bool) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        let at = self.probe(Self::short(hash), matches);
        let entry = self.slots[at].1;
        (entry != Self::EMPTY).then_some(entry)
    }

    /// The live entry, or `new` after publishing it in the vacancy that proved the miss.
    /// The caller appends its key iff this returns `new`.
    #[inline]
    pub fn intern(&mut self, hash: u64, new: u32, matches: impl FnMut(u32) -> bool) -> u32 {
        let short = Self::short(hash);
        if !self.slots.is_empty() {
            let at = self.probe(short, matches);
            let entry = self.slots[at].1;
            if entry != Self::EMPTY {
                return entry;
            }
            if (self.len + 1) * 4 <= self.slots.len() * 3 {
                assert_ne!(new, Self::EMPTY);
                self.slots[at] = (short, new);
                self.len += 1;
                return new;
            }
        }
        self.insert(hash, new);
        new
    }

    #[inline]
    fn probe(&self, short: u32, mut matches: impl FnMut(u32) -> bool) -> usize {
        let mask = self.slots.len() - 1;
        let mut at = short as usize & mask;
        loop {
            let (stored, entry) = self.slots[at];
            if entry == Self::EMPTY || (stored == short && matches(entry)) {
                return at;
            }
            at = (at + 1) & mask;
        }
    }

    /// Records `entry` (below `u32::MAX`) under `hash`.
    pub fn insert(&mut self, hash: u64, entry: u32) {
        assert_ne!(entry, Self::EMPTY, "index table entries are below u32::MAX");
        // Keep the load at most 3/4 so linear probes stay short.
        if (self.len + 1) * 4 > self.slots.len() * 3 {
            self.grow();
        }
        Self::place(&mut self.slots, Self::short(hash), entry);
        self.len += 1;
    }

    fn grow(&mut self) {
        let capacity = (self.slots.len() * 2).max(16);
        let old = std::mem::replace(&mut self.slots, vec![(0, Self::EMPTY); capacity]);
        for (short, entry) in old {
            if entry != Self::EMPTY {
                Self::place(&mut self.slots, short, entry);
            }
        }
    }

    const fn place(slots: &mut [(u32, u32)], short: u32, entry: u32) {
        let mask = slots.len() - 1;
        let mut at = short as usize & mask;
        while slots[at].1 != Self::EMPTY {
            at = (at + 1) & mask;
        }
        slots[at] = (short, entry);
    }
}

#[cfg(test)]
mod tests {
    use std::hash::Hasher;

    use super::{FastHasher, IndexTable, hash_of};

    #[test]
    fn byte_hash_mixes_zero_padded_little_endian_tails() {
        let bytes: Vec<u8> = (0..40u8).map(|byte| byte.wrapping_mul(173)).collect();
        for start in 0..8 {
            for end in start..=bytes.len() {
                let input = &bytes[start..end];
                let mut expected = FastHasher::default();
                let (words, rest) = input.as_chunks::<8>();
                for word in words {
                    expected.mix(u64::from_le_bytes(*word));
                }
                let mut tail = [0; 8];
                tail[..rest.len()].copy_from_slice(rest);
                tail[7] = (rest.len() as u8) << 4;
                expected.mix(u64::from_le_bytes(tail));
                let mut actual = FastHasher::default();
                actual.write(input);
                assert_eq!(actual.finish(), expected.finish());
            }
        }
    }

    #[test]
    fn the_index_finds_every_entry_across_growth() {
        let keys: Vec<String> = (0..1000).map(|i| format!("name{i}")).collect();
        let mut index = IndexTable::default();
        for (entry, key) in (0..).zip(&keys) {
            let hash = hash_of(key.as_str());
            assert_eq!(index.find(hash, |at| keys[at as usize] == *key), None);
            index.insert(hash, entry);
        }
        for (entry, key) in (0..).zip(&keys) {
            let hash = hash_of(key.as_str());
            assert_eq!(
                index.find(hash, |at| keys[at as usize] == *key),
                Some(entry)
            );
        }
        let missing = hash_of("missing");
        assert_eq!(
            index.find(missing, |at| keys[at as usize] == "missing"),
            None
        );
    }

    #[test]
    fn short_strings_differing_in_trailing_zeros_hash_apart() {
        assert_ne!(hash_of(b"a".as_slice()), hash_of(b"a\0".as_slice()));
        assert_ne!(hash_of(&[0_u8; 0][..]), hash_of(&[0_u8; 1][..]));
    }
}

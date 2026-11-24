//! The per-unit constant pool and names table, both deduplicated by exact value.

use std::borrow::Borrow;
use std::hash::Hash;

use frontend::hash::{IndexTable, hash_of};

use crate::code::{CodeUnit, ConstIdx, Constant, NameIdx};

/// Tiny functions need only a handful of names and constants. Probe those few
/// indices directly, then promote to the ordinary hash index on the first miss
/// that no longer fits. Code constants appended by `add_code` are not indexed.
#[derive(Debug, Default)]
struct PoolIndex {
    small: [u32; 6],
    used: usize,
    table: IndexTable,
}

impl PoolIndex {
    fn intern<T, Q>(&mut self, items: &[T], key: &Q) -> u32
    where
        T: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let stored = |i: u32| -> &Q { items[i as usize].borrow() };
        if self.used <= self.small.len() {
            for &i in &self.small[..self.used] {
                if stored(i) == key {
                    return i;
                }
            }
            let next = u32::try_from(items.len()).expect("pool index fits u32");
            if self.used < self.small.len() {
                self.small[self.used] = next;
                self.used += 1;
                return next;
            }
            for &i in &self.small {
                self.table.insert(hash_of(stored(i)), i);
            }
            self.used += 1;
            self.table.insert(hash_of(key), next);
            return next;
        }
        let hash = hash_of(key);
        if let Some(i) = self.table.find(hash, |i| stored(i) == key) {
            return i;
        }
        let next = u32::try_from(items.len()).expect("pool index fits u32");
        self.table.insert(hash, next);
        next
    }

    fn clear(&mut self, len: usize) {
        if self.used > self.small.len() {
            if len > 1024 {
                self.table = IndexTable::default();
            } else {
                self.table.clear();
            }
        }
        self.used = 0;
    }
}

/// Constants of one code unit plus its nested code units.
#[derive(Debug, Default)]
pub struct ConstPool {
    items: Vec<Constant>,
    /// Positions in `items` of the constants [`ConstPool::add`] shares.
    index: PoolIndex,
    children: Vec<CodeUnit>,
}

impl ConstPool {
    /// The index of `constant`, adding it on first use. Equality is by kind and exact value.
    pub fn add(&mut self, constant: Constant) -> ConstIdx {
        let at = self.index.intern(&self.items, &constant);
        if at as usize == self.items.len() {
            self.items.push(constant);
        }
        ConstIdx::new(at)
    }

    /// Adds a nested code unit; code units are never shared.
    pub fn add_code(&mut self, code: CodeUnit) -> ConstIdx {
        let child = u32::try_from(self.children.len()).expect("fewer than 2**32 nested code units");
        self.children.push(code);
        self.push(Constant::Code(child))
    }

    fn push(&mut self, constant: Constant) -> ConstIdx {
        let index =
            ConstIdx::new(u32::try_from(self.items.len()).expect("fewer than 2**32 constants"));
        self.items.push(constant);
        index
    }

    /// Constant `index`.
    pub fn get(&self, index: ConstIdx) -> &Constant {
        &self.items[index.index()]
    }

    /// Number of constants.
    pub const fn len(&self) -> usize {
        self.items.len()
    }

    /// Hands the items and children to the finished unit, retaining only the hash index.
    pub fn take_parts(&mut self) -> (Vec<Constant>, Vec<CodeUnit>) {
        self.index.clear(self.items.len());
        (
            std::mem::take(&mut self.items),
            std::mem::take(&mut self.children),
        )
    }
}

/// Interned identifiers of one code unit.
#[derive(Debug, Default)]
pub struct NamePool {
    names: Vec<Box<str>>,
    /// Positions in `names`.
    index: PoolIndex,
}

impl NamePool {
    /// Reserves space for names known before emission (frame slots).
    pub fn reserve(&mut self, count: usize) {
        if count != 0 {
            self.names.reserve(count.saturating_add(4).max(8));
        }
    }

    /// The index of `name`, adding it on first use.
    #[inline]
    pub fn intern(&mut self, name: &str) -> NameIdx {
        let at = self.index.intern(&self.names, name);
        if at as usize == self.names.len() {
            self.names.push(name.into());
        }
        NameIdx::new(at)
    }

    /// Number of names.
    pub const fn len(&self) -> usize {
        self.names.len()
    }

    /// Hands the names to the finished unit, retaining only the hash index.
    pub fn take_names(&mut self) -> Vec<Box<str>> {
        self.index.clear(self.names.len());
        std::mem::take(&mut self.names)
    }
}

#[cfg(test)]
mod tests {
    use frontend::ast::{PyStr, PyString};

    use super::{ConstPool, NamePool};
    use crate::code::{Constant, Int};

    #[test]
    fn numbers_are_distinct_by_kind_and_bits() {
        let mut pool = ConstPool::default();
        let one = pool.add(Constant::Int(Int::Small(1)));
        let one_float = pool.add(Constant::float(1.0));
        let truth = pool.add(Constant::Bool(true));
        assert_ne!(one, one_float);
        assert_ne!(one, truth);
        assert_ne!(one_float, truth);
        let zero = pool.add(Constant::float(0.0));
        let negative_zero = pool.add(Constant::float(-0.0));
        assert_ne!(zero, negative_zero);
        assert_eq!(pool.add(Constant::Int(Int::Small(1))), one);
        assert_eq!(pool.add(Constant::float(-0.0)), negative_zero);
        assert_ne!(
            pool.add(Constant::complex(0.0, 1.0)),
            pool.add(Constant::complex(-0.0, 1.0))
        );
        assert_eq!(pool.len(), 7);
    }

    #[test]
    fn strings_and_tuples_are_shared() {
        let mut pool = ConstPool::default();
        let a = pool.add(Constant::str(PyStr::new("abc")));
        assert_eq!(pool.add(Constant::str(PyStr::new("abc"))), a);
        let bytes = pool.add(Constant::Bytes(b"abc".as_slice().into()));
        assert_ne!(bytes, a);
        let one = pool.add(Constant::Int(Int::Small(1)));
        let inner = pool.add(Constant::Tuple([one, a].into()));
        let outer = pool.add(Constant::Tuple([inner, one].into()));
        let inner_again = pool.add(Constant::Tuple([one, a].into()));
        assert_eq!(inner_again, inner);
        assert_eq!(pool.add(Constant::Tuple([inner_again, one].into())), outer);
        assert_ne!(pool.add(Constant::Tuple([a, one].into())), inner);
        assert_ne!(pool.add(Constant::FrozenSet([one, a].into())), inner);
        let truth = pool.add(Constant::Bool(true));
        let true_tuple = pool.add(Constant::Tuple([truth, a].into()));
        assert_ne!(true_tuple, inner);
    }

    #[test]
    fn surrogates_survive() {
        let mut pool = ConstPool::default();
        let mut text = PyString::new();
        text.push_code_point(0xd800);
        let lone = pool.add(Constant::Str(text.clone()));
        assert_eq!(pool.add(Constant::Str(text)), lone);
        assert_ne!(pool.add(Constant::str(PyStr::new("\u{fffd}"))), lone);
    }

    #[test]
    fn short_and_long_names_survive_promotion_and_reuse() {
        let mut names = NamePool::default();
        let spellings = ["", "a", "a\0", "界", "p", "q", "ééééééééééé", "éééééééééééé"];
        for _ in 0..2 {
            for (index, name) in spellings.iter().enumerate() {
                assert_eq!(names.intern(name).index(), index);
            }
            for (index, name) in spellings.iter().enumerate().rev() {
                assert_eq!(names.intern(name).index(), index);
            }
            let owned = names.take_names();
            assert!(owned.iter().zip(spellings).all(|(actual, expected)| &**actual == expected));
        }
    }

    #[test]
    fn names_are_interned() {
        let mut names = NamePool::default();
        let x = names.intern("x");
        assert_eq!(names.intern("x"), x);
        assert_ne!(names.intern("y"), x);
        assert_eq!(&*names.take_names()[x.index()], "x");
        assert_eq!(names.intern("y"), x, "indices restart for the next unit");
    }
}

//! The per-unit constant pool and names table, both deduplicated by exact value.

use frontend::hash::{IndexTable, hash_of};

use crate::code::{CodeUnit, ConstIdx, Constant, NameIdx};

/// Constants of one code unit plus its nested code units.
#[derive(Debug, Default)]
pub struct ConstPool {
    items: Vec<Constant>,
    /// Positions in `items` of the constants [`ConstPool::add`] shares.
    index: IndexTable,
    children: Vec<CodeUnit>,
}

impl ConstPool {
    /// Starts an empty constant pool backed by a recycled hash index.
    pub fn with_index(index: IndexTable) -> Self {
        Self {
            index,
            ..Self::default()
        }
    }

    /// The index of `constant`, adding it on first use. Equality is by kind and exact value.
    pub fn add(&mut self, constant: Constant) -> ConstIdx {
        let hash = hash_of(&constant);
        if let Some(at) = self
            .index
            .find(hash, |at| self.items[at as usize] == constant)
        {
            return ConstIdx::new(at);
        }
        let index = self.push(constant);
        self.index.insert(hash, index.index() as u32);
        index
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

    /// The constants and nested units in index order, and the index for the next pool.
    pub fn into_parts(self) -> (Vec<Constant>, Vec<CodeUnit>, IndexTable) {
        let index = recycle_index(self.index, self.items.len());
        (self.items, self.children, index)
    }
}

/// Interned identifiers of one code unit.
#[derive(Debug, Default)]
pub struct NamePool {
    names: Vec<Box<str>>,
    /// Positions in `names`.
    index: IndexTable,
}

impl NamePool {
    /// Starts an empty name pool backed by a recycled hash index.
    pub fn with_index(index: IndexTable) -> Self {
        Self {
            names: Vec::new(),
            index,
        }
    }

    /// The index of `name`, adding it on first use.
    pub fn intern(&mut self, name: &str) -> NameIdx {
        let hash = hash_of(name);
        if let Some(at) = self
            .index
            .find(hash, |at| *self.names[at as usize] == *name)
        {
            return NameIdx::new(at);
        }
        let at = u32::try_from(self.names.len()).expect("fewer than 2**32 names");
        self.names.push(name.into());
        self.index.insert(hash, at);
        NameIdx::new(at)
    }

    /// Number of names.
    pub const fn len(&self) -> usize {
        self.names.len()
    }

    /// The names in index order and the cleared index for the next pool.
    pub fn into_parts(self) -> (Vec<Box<str>>, IndexTable) {
        let index = recycle_index(self.index, self.names.len());
        (self.names, index)
    }
}

fn recycle_index(mut index: IndexTable, len: usize) -> IndexTable {
    if len > 1024 {
        return IndexTable::default();
    }
    index.clear();
    index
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
    fn names_are_interned() {
        let mut names = NamePool::default();
        let x = names.intern("x");
        assert_eq!(names.intern("x"), x);
        assert_ne!(names.intern("y"), x);
        assert_eq!(&*names.into_parts().0[x.index()], "x");
    }
}

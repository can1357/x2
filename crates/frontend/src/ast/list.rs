//! Child lists: contiguous runs in per-element-type side vectors.
//!
//! A parser builds a list by pushing items onto a per-type scratch stack and
//! then moving the run into permanent storage, so building nested lists of
//! the same type works as long as they are finished innermost first.

use std::fmt;
use std::marker::PhantomData;
use std::ops::Range;

/// Handle to a run of `T` children stored in the [`Ast`](super::Ast).
pub struct List<T> {
    start: u32,
    len: u32,
    item: PhantomData<fn() -> T>,
}

impl<T> List<T> {
    /// The empty list; never touches storage.
    pub const EMPTY: Self = Self {
        start: 0,
        len: 0,
        item: PhantomData,
    };

    /// Number of items.
    pub const fn len(self) -> usize {
        self.len as usize
    }

    /// Whether the list has no items.
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    const fn range(self) -> Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

impl<T> Clone for List<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for List<T> {}

impl<T> PartialEq for List<T> {
    fn eq(&self, other: &Self) -> bool {
        self.start == other.start && self.len == other.len
    }
}

impl<T> Eq for List<T> {}

impl<T> fmt::Debug for List<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "List[{}..+{}]", self.start, self.len)
    }
}

/// An open list: where its items start on the scratch stack. Finish it with `Ast::end`.
#[must_use = "an open list must be finished with `Ast::end`"]
pub struct Mark<T> {
    at: u32,
    item: PhantomData<fn() -> T>,
}

impl<T> fmt::Debug for Mark<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mark[{}]", self.at)
    }
}

/// Sizes of one [`ListArena`] at a checkpoint.
#[derive(Clone, Copy, Debug)]
pub struct ArenaSizes {
    items: u32,
    scratch: u32,
}

/// Permanent storage and scratch stack for every list of one element type.
#[derive(Debug)]
pub struct ListArena<T> {
    items: Vec<T>,
    scratch: Vec<T>,
}

impl<T> Default for ListArena<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            scratch: Vec::new(),
        }
    }
}

impl<T: Copy> ListArena<T> {
    pub(super) const fn begin(&self) -> Mark<T> {
        Mark {
            at: self.scratch.len() as u32,
            item: PhantomData,
        }
    }

    pub(super) fn push(&mut self, item: T) {
        self.scratch.push(item);
    }

    pub(super) fn end(&mut self, mark: Mark<T>) -> List<T> {
        let at = mark.at as usize;
        debug_assert!(
            at <= self.scratch.len(),
            "lists of one type must finish innermost first"
        );
        if at == self.scratch.len() {
            return List::EMPTY;
        }
        let start = self.items.len();
        self.items.extend(self.scratch.drain(at..));
        Self::handle(start, self.items.len() - start)
    }

    pub(super) fn alloc(&mut self, items: &[T]) -> List<T> {
        if items.is_empty() {
            return List::EMPTY;
        }
        let start = self.items.len();
        self.items.extend_from_slice(items);
        Self::handle(start, items.len())
    }

    /// Current sizes of the storage and the scratch stack, for [`ListArena::rollback`].
    pub(super) const fn sizes(&self) -> ArenaSizes {
        ArenaSizes {
            items: self.items.len() as u32,
            scratch: self.scratch.len() as u32,
        }
    }

    /// Reserves room for `items` more stored items and `scratch` more open ones.
    pub(super) fn reserve(&mut self, items: usize, scratch: usize) {
        self.items.reserve(items);
        self.scratch.reserve(scratch);
    }

    /// Drop every list and open item added since `sizes` was taken.
    pub(super) fn rollback(&mut self, sizes: ArenaSizes) {
        self.items.truncate(sizes.items as usize);
        self.scratch.truncate(sizes.scratch as usize);
    }

    pub(super) fn get(&self, list: List<T>) -> &[T] {
        &self.items[list.range()]
    }

    pub(super) fn get_mut(&mut self, list: List<T>) -> &mut [T] {
        &mut self.items[list.range()]
    }

    fn handle(start: usize, len: usize) -> List<T> {
        let start = u32::try_from(start).expect("AST list storage exceeds u32 indices");
        let len = u32::try_from(len).expect("AST list exceeds u32 items");
        assert!(
            start.checked_add(len).is_some(),
            "AST list storage exceeds u32 indices"
        );
        List {
            start,
            len,
            item: PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_lists_of_one_type_finish_innermost_first() {
        let mut arena = ListArena::<u32>::default();
        let outer = arena.begin();
        arena.push(1);
        let inner = arena.begin();
        arena.push(10);
        arena.push(11);
        let inner = arena.end(inner);
        arena.push(2);
        let outer = arena.end(outer);
        assert_eq!(arena.get(inner), &[10, 11]);
        assert_eq!(arena.get(outer), &[1, 2]);
    }

    #[test]
    fn empty_lists_take_no_storage() {
        let mut arena = ListArena::<u32>::default();
        let mark = arena.begin();
        assert_eq!(arena.end(mark), List::EMPTY);
        assert_eq!(arena.alloc(&[]), List::EMPTY);
        assert!(arena.get(List::EMPTY).is_empty());
        assert!(arena.items.is_empty());
    }

    #[test]
    fn alloc_and_mutate() {
        let mut arena = ListArena::<u32>::default();
        let list = arena.alloc(&[4, 5, 6]);
        arena.get_mut(list)[1] = 50;
        assert_eq!(arena.get(list), &[4, 50, 6]);
        assert_eq!(list.len(), 3);
    }
}

//! `WebAssembly` tables of `funcref` or `externref` slots ([`TableEntry`]).
//!
//! A table's storage is allocated once for its largest possible size (its declared maximum,
//! capped at [`MAX_TABLE_ELEMS`]) and never reallocated, so the [`TableDesc::base`] copies held
//! in the `VmCtx` of every instance sharing the table stay valid across `table.grow`. The
//! untouched capacity is plain virtual memory until a growth writes it.

use core::cell::RefCell;
use core::{fmt, ptr};
use std::rc::Rc;

use super::InstanceInner;
use crate::runtime::vmctx::{TableDesc, TableEntry};
use crate::types::{Limits, LinkError, TableType, Trap, TrapCode, ValType, WasmError};

/// Largest element count of any table (32 MiB of slots); larger maxima are capped and growth
/// past it fails with `-1`.
pub const MAX_TABLE_ELEMS: u32 = 1 << 20;

/// A table: its element type, slots, and declared maximum.
pub struct Table {
    elem_type: ValType,
    /// Slots; the capacity is fixed at creation and never exceeded, so the buffer never moves.
    entries: Vec<TableEntry>,
    max: Option<u32>,
    /// Instances that stored references here into a table they import: a slot may name
    /// one of their functions, whose code and context must stay as long as the table does,
    /// even after the instance itself is dropped or fails to instantiate.
    retained: Vec<Rc<InstanceInner>>,
}

impl fmt::Debug for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Table")
            .field("elem_type", &self.elem_type)
            .field("len", &self.entries.len())
            .field("max", &self.max)
            .field("retained", &self.retained.len())
            .finish()
    }
}

fn oob() -> Trap {
    Trap::new(TrapCode::TableOutOfBounds)
}

/// The range `offset .. offset + len` if it lies within `size` elements.
const fn checked_range(offset: u32, len: u32, size: usize) -> Option<(usize, usize)> {
    let (start, len) = (offset as usize, len as usize);
    match start.checked_add(len) {
        Some(end) if end <= size => Some((start, end)),
        _ => None,
    }
}

impl Table {
    /// A table of type `ty` with `ty.limits.min` null slots.
    pub fn new(ty: TableType) -> Result<Self, WasmError> {
        let Limits { min, max } = ty.limits;
        let capacity = max.unwrap_or(MAX_TABLE_ELEMS).min(MAX_TABLE_ELEMS);
        if min > capacity {
            return Err(WasmError::Link(LinkError::ResourceExhausted(
                format!("table of {min} elements (at most {capacity})").into(),
            )));
        }
        let mut entries = Vec::<TableEntry>::new();
        if entries.try_reserve_exact(capacity as usize).is_err() {
            return Err(WasmError::Link(LinkError::ResourceExhausted(
                format!("table storage for {capacity} elements").into(),
            )));
        }
        entries.resize(min as usize, TableEntry::NULL);
        Ok(Self {
            elem_type: ty.elem,
            entries,
            max,
            retained: Vec::new(),
        })
    }

    /// Keeps `instance` alive with this table: it wrote references into it.
    pub(super) fn retain(&mut self, instance: &Rc<InstanceInner>) {
        if !self.retained.iter().any(|kept| Rc::ptr_eq(kept, instance)) {
            self.retained.push(Rc::clone(instance));
        }
    }

    /// Element type (`funcref` or `externref`).
    pub const fn elem_type(&self) -> ValType {
        self.elem_type
    }

    /// Current element count.
    pub const fn len(&self) -> u32 {
        self.entries.len() as u32
    }

    /// Whether the table has no elements.
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Declared maximum element count.
    pub const fn max(&self) -> Option<u32> {
        self.max
    }

    /// The live view AOT code reads (`call_indirect`, `table.size`, and private `table.get`).
    ///
    /// The pointer stays valid for the table's lifetime; AOT code only reads through it and
    /// every write goes through this type's methods.
    pub const fn as_desc(&self) -> TableDesc {
        TableDesc {
            base: self.entries.as_ptr().cast_mut(),
            len: self.len(),
            max: match self.max {
                Some(max) => max,
                None => u32::MAX,
            },
        }
    }

    /// The slots.
    pub const fn entries(&self) -> &[TableEntry] {
        self.entries.as_slice()
    }

    /// The slot at `idx`, or an out-of-bounds trap.
    pub fn get(&self, idx: u32) -> Result<TableEntry, Trap> {
        self.entries.get(idx as usize).copied().ok_or_else(oob)
    }

    /// Stores `entry` at `idx`, or traps.
    pub fn set(&mut self, idx: u32, entry: TableEntry) -> Result<(), Trap> {
        let slot = self.entries.get_mut(idx as usize).ok_or_else(oob)?;
        *slot = entry;
        Ok(())
    }

    /// `table.grow`: appends `delta` copies of `init`, returning the previous length, or `-1`
    /// (changing nothing) past the maximum.
    pub fn grow(&mut self, delta: u32, init: TableEntry) -> i32 {
        let old = self.len();
        let Some(new) = old.checked_add(delta) else {
            return -1;
        };
        // Never past the fixed capacity: the buffer must not move.
        if new as usize > self.entries.capacity() || self.max.is_some_and(|max| new > max) {
            return -1;
        }
        self.entries.resize(new as usize, init);
        old as i32
    }

    /// `table.fill`: stores `val` into `len` slots at `dst`; traps (writing nothing) if out of
    /// bounds.
    pub fn fill(&mut self, dst: u32, val: TableEntry, len: u32) -> Result<(), Trap> {
        let (start, end) = checked_range(dst, len, self.entries.len()).ok_or_else(oob)?;
        self.entries[start..end].fill(val);
        Ok(())
    }

    /// `table.copy` within this table (the ranges may overlap); traps (writing nothing) if
    /// either range is out of bounds.
    pub fn copy_within(&mut self, dst: u32, src: u32, len: u32) -> Result<(), Trap> {
        let size = self.entries.len();
        let (src_start, src_end) = checked_range(src, len, size).ok_or_else(oob)?;
        let (dst_start, _) = checked_range(dst, len, size).ok_or_else(oob)?;
        self.entries.copy_within(src_start..src_end, dst_start);
        Ok(())
    }

    /// `table.copy`: copies `len` slots from `src_table[src..]` to `dst_table[dst..]`, which
    /// may be the same table with overlapping ranges; traps (writing nothing) if either range
    /// is out of bounds.
    ///
    /// # Panics
    /// If either table is already borrowed.
    pub fn copy(
        dst_table: &RefCell<Self>,
        dst: u32,
        src_table: &RefCell<Self>,
        src: u32,
        len: u32,
    ) -> Result<(), Trap> {
        if ptr::eq(dst_table, src_table) {
            return dst_table.borrow_mut().copy_within(dst, src, len);
        }
        let mut dst_table = dst_table.borrow_mut();
        let src_table = src_table.borrow();
        let (src_start, src_end) =
            checked_range(src, len, src_table.entries.len()).ok_or_else(oob)?;
        let (dst_start, dst_end) =
            checked_range(dst, len, dst_table.entries.len()).ok_or_else(oob)?;
        dst_table.entries[dst_start..dst_end].copy_from_slice(&src_table.entries[src_start..src_end]);
        Ok(())
    }

    /// `table.init`: copies `segment[src .. src + len]` to `dst`; traps (writing nothing) if
    /// either range is out of bounds.
    pub fn init(&mut self, dst: u32, src: u32, len: u32, segment: &[TableEntry]) -> Result<(), Trap> {
        let (src_start, src_end) = checked_range(src, len, segment.len()).ok_or_else(oob)?;
        let (dst_start, dst_end) = checked_range(dst, len, self.entries.len()).ok_or_else(oob)?;
        self.entries[dst_start..dst_end].copy_from_slice(&segment[src_start..src_end]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(min: u32, max: Option<u32>) -> Table {
        Table::new(TableType {
            elem: ValType::ExternRef,
            limits: Limits { min, max },
        })
        .unwrap()
    }

    fn ext(handle: u64) -> TableEntry {
        TableEntry::externref(handle)
    }

    fn handles(table: &Table) -> Vec<u64> {
        table.entries().iter().map(TableEntry::to_raw).collect()
    }

    #[test]
    fn new_get_set() {
        let mut t = table(3, Some(5));
        assert_eq!(t.len(), 3);
        assert_eq!(t.max(), Some(5));
        assert_eq!(t.elem_type(), ValType::ExternRef);
        assert!(t.get(0).unwrap().is_null());
        t.set(2, ext(7)).unwrap();
        assert_eq!(t.get(2).unwrap().to_raw(), 7);
        assert_eq!(t.get(3).unwrap_err().code, TrapCode::TableOutOfBounds);
        assert!(t.set(3, ext(1)).is_err());
        let desc = t.as_desc();
        assert_eq!((desc.len, desc.max), (3, 5));
        assert_eq!(desc.base.cast_const(), t.entries().as_ptr());
    }

    #[test]
    fn grow_respects_max_and_keeps_base() {
        let mut t = table(1, Some(4));
        let base = t.as_desc().base;
        assert_eq!(t.grow(2, ext(9)), 1);
        assert_eq!(handles(&t), [0, 9, 9]);
        assert_eq!(t.grow(2, ext(1)), -1);
        assert_eq!(t.grow(1, ext(1)), 3);
        assert_eq!(t.grow(0, ext(1)), 4);
        assert_eq!(t.as_desc().base, base);
        assert_eq!(t.grow(u32::MAX, ext(1)), -1);

        let mut unbounded = table(0, None);
        assert_eq!(unbounded.as_desc().max, u32::MAX);
        let base = unbounded.as_desc().base;
        assert_eq!(unbounded.grow(1000, ext(2)), 0);
        assert_eq!(unbounded.as_desc().base, base);
        assert_eq!(unbounded.grow(MAX_TABLE_ELEMS, ext(2)), -1);
    }

    #[test]
    fn oversized_tables_are_rejected() {
        assert!(Table::new(TableType {
            elem: ValType::FuncRef,
            limits: Limits {
                min: MAX_TABLE_ELEMS + 1,
                max: None,
            },
        })
        .is_err());
    }

    #[test]
    fn fill_copy_init() {
        let mut t = table(6, None);
        t.fill(1, ext(5), 3).unwrap();
        assert_eq!(handles(&t), [0, 5, 5, 5, 0, 0]);
        assert!(t.fill(4, ext(1), 3).is_err());
        assert!(t.fill(6, ext(1), 0).is_ok());
        assert!(t.fill(7, ext(1), 0).is_err());

        let segment: Vec<TableEntry> = (1..=6).map(ext).collect();
        t.init(0, 0, 6, &segment).unwrap();
        assert!(t.init(0, 5, 2, &segment).is_err());
        assert!(t.init(5, 0, 2, &segment).is_err());
        assert_eq!(handles(&t), [1, 2, 3, 4, 5, 6]);

        let cell = RefCell::new(t);
        // Same table, forward and backward overlap.
        Table::copy(&cell, 2, &cell, 0, 4).unwrap();
        assert_eq!(handles(&cell.borrow()), [1, 2, 1, 2, 3, 4]);
        Table::copy(&cell, 0, &cell, 2, 4).unwrap();
        assert_eq!(handles(&cell.borrow()), [1, 2, 3, 4, 3, 4]);
        assert!(Table::copy(&cell, 0, &cell, 3, 4).is_err());

        let other = RefCell::new(table(2, None));
        Table::copy(&other, 0, &cell, 4, 2).unwrap();
        assert_eq!(handles(&other.borrow()), [3, 4]);
        assert!(Table::copy(&other, 1, &cell, 0, 2).is_err());
        assert_eq!(handles(&other.borrow()), [3, 4]);
    }
}

//! Mutable Python sequences with traced, amortised-growth item storage.
use core::cell::Cell;
use core::cmp::Ordering;
use core::hint::cold_path;
use core::ops::Range;
use core::ptr::{self, NonNull};
use core::slice::from_raw_parts_mut;

use abi::{GcHeader, Kind, ObjKind, Value};
use gc::{Heap, Tracer};

use crate::call;
use crate::compare::{self, RichOp};
use crate::container;
use crate::error::{ErrArg, Exc, PyResult};
use crate::int;
use crate::layout::{Gc, HeapObject, copy_values};
use crate::names::Slot;
use crate::number;
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::seqiter;
use crate::set;
use crate::slice::{self, Slice};
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type};
use crate::typeops;

mod holes;
pub use holes::{BITMAP_PAST_CAP, COUNT_PAST_CAP, delete_js_index, has_holes, has_own_index, hole_count, resize_js};

/// A list and its item storage.
///
/// `items` points either at a garbage-collected heap buffer of `cap` values that only this
/// list reports, or at the inline area of `inline` values that directly follows the struct
/// in the list's own allocation. Lists whose size is known when they are created (slices,
/// concatenations, literals, copies) get inline storage up to [`INLINE_MAX`] items, which
/// saves the buffer object; growth past it moves the items to a buffer.
#[repr(C)]
pub struct List {
    header: GcHeader,
    len: Cell<usize>,
    cap: Cell<usize>,
    items: Cell<*mut Value>,
    sorting: Cell<bool>,
    modified: Cell<bool>,
    /// This item's buffer includes a JS presence bitmap (in the existing flag padding).
    /// The count can drop to zero, at which point all dense paths are valid again.
    bitmap: Cell<bool>,
    /// Capacity of the inline area after the struct, in values; 0 for most lists.
    inline: Cell<u32>,
}

/// Some indices below `len` are absent. An in-bounds JS read needs to test only this
/// bit: named properties and element writability do not affect present data elements.
pub const JS_HOLES: u32 = 1;
/// The backing holds the JS own-properties slot after the items: own named properties or a
/// `[[Prototype]]` other than `Array.prototype` may then shadow the prototype's members.
pub const JS_PROPERTIES: u32 = 2;
/// Some JS element or the length is not writable, or the array is not extensible: element
/// stores and appends must take the attribute-checking path.
pub const JS_LOCKED: u32 = 4;

/// The largest inline item area: small enough that lists stay small heap objects.
const INLINE_MAX: usize = 32;

// SAFETY: header first, zero-valid cells, the heap buffer and every initialised element
// are traced; `size` covers the inline area, so trailing fields follow it.
unsafe impl HeapObject for List {
    const KIND: ObjKind = ObjKind::List;
    fn trace(&self, tracer: &mut Tracer) {
        if let Some(slot) = self.properties_slot() {
            // SAFETY: the optional backing contains an initialized property at this slot.
            tracer.value(unsafe { slot.read() });
        }
        if !self.uses_inline() {
            // Reported even when empty: a reserved buffer must outlive the next append.
            tracer.buffer(self.items.get());
        }
        let slots = tracer.item_range(self.len.get());
        if !slots.is_empty() {
            // SAFETY: the requested range lies within the initialised, non-null storage.
            tracer.items(unsafe {
                core::slice::from_raw_parts(self.items.get().add(slots.start), slots.len())
            });
        }
    }
    fn size(&self) -> usize {
        size_of::<Self>() + self.inline.get() as usize * size_of::<Value>()
    }
}

impl List {
    /// An optional extra Value immediately after `cap` item words. It is never exposed
    /// in the list's item range and is traced independently of item cards.
    fn properties_slot(&self) -> Option<*mut Value> {
        (self.header.aux() & JS_PROPERTIES != 0)
            .then(|| self.items.get().wrapping_add(self.cap.get()))
    }

    /// Byte offset of the length word, for machine code (the baseline tier).
    pub const LEN_OFFSET: usize = core::mem::offset_of!(Self, len);
    /// Byte offset of the items pointer, for machine code (the baseline tier).
    pub const ITEMS_OFFSET: usize = core::mem::offset_of!(Self, items);
    /// Byte offset of the capacity word, for machine code (the baseline tier).
    pub const CAP_OFFSET: usize = core::mem::offset_of!(Self, cap);
    /// Byte offset of the `sorting` flag (a store must then mark the list modified).
    pub const SORTING_OFFSET: usize = core::mem::offset_of!(Self, sorting);
    /// Byte offset of the immutable `u32` inline-area capacity the list's content size scales
    /// with, for machine code locating a list subclass instance's trailing fields.
    pub const INLINE_OFFSET: usize = core::mem::offset_of!(Self, inline);

    /// The address of the inline item area; compared only, never dereferenced through it.
    fn inline_address(&self) -> usize {
        (&raw const *self).addr() + size_of::<Self>()
    }

    /// True when `items` points at the inline area rather than at a heap buffer.
    fn uses_inline(&self) -> bool {
        self.inline.get() != 0 && self.items.get().addr() == self.inline_address()
    }
}

/// A pointer to the inline item area of `list`, with the provenance of its allocation.
const fn inline_items(list: Gc<List>) -> *mut Value {
    list.as_ptr().wrapping_add(1).cast::<Value>()
}

/// The JS array's own-properties object (named properties and attribute overrides, which
/// the JS runtime manages), if set.
pub fn js_properties(list: Gc<List>) -> Option<Value> {
    // SAFETY: a non-null property buffer always holds one initialized value.
    list.properties_slot().map(|slot| unsafe { slot.read() })
}

/// Assigns or removes the JS array's own-properties object without changing any element.
/// Ordinary lists pay no allocation or layout overhead for it.
pub fn set_js_properties(rt: &mut Rt, list: Gc<List>, value: Option<Value>) -> PyResult<()> {
    if let Some(value) = value {
        if list.properties_slot().is_none() && !list.bitmap.get() {
            holes::reserve_backing(rt, list, list.cap.get(), false)?;
        }
        // SAFETY: the backing allocation includes one Value after the capacity. Initialize
        // it before publishing the trace flag; there is no intervening safepoint.
        unsafe {
            list.items.get().add(list.cap.get()).write(value);
            (*list.header_ptr().as_ptr()).set_aux(list.header().aux() | JS_PROPERTIES);
        }
        rt.barrier(list);
    } else {
        // SAFETY: clear only the type-local flag; the dead slot is no longer traced.
        unsafe { (*list.header_ptr().as_ptr()).set_aux(list.header().aux() & !JS_PROPERTIES) };
    }
    Ok(())
}

/// A new exact empty list with room for `count` items whose JS own-properties object is
/// `properties` from the start ([`set_js_properties`]): one heap buffer of `count` item
/// words plus the properties slot, so neither the inline items nor a later reallocation that
/// [`set_js_properties`] would make for them is paid (an `exec` match array: its groups, then
/// `index`, `input` and `groups`).
///
/// The caller keeps `properties` reachable while this allocates: the buffer is no root.
///
/// # Errors
/// Allocation failures.
pub fn with_js_properties(rt: &mut Rt, count: usize, properties: Value) -> PyResult<Gc<List>> {
    let total = count.checked_add(1).ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    // Allocated before its owner, as `with_capacity` does: pinned by this frame meanwhile.
    let buffer = rt.heap_buffer::<Value>(total)?;
    // SAFETY: the word past the capacity is the properties slot; it is written before the flag
    // that makes the collector trace it is published, with no safepoint in between.
    unsafe { buffer.as_ptr().add(count).write(properties) };
    let list = empty(rt)?;
    list.items.set(buffer.as_ptr());
    list.cap.set(count);
    // SAFETY: just this type-local header word of the fresh list, under the GIL.
    unsafe { (*list.header_ptr().as_ptr()).set_aux(list.header().aux() | JS_PROPERTIES) };
    rt.barrier(list);
    Ok(list)
}

/// Whether JS element stores and appends must check attributes (see [`set_js_locked`]).
#[inline(always)]
pub const fn is_js_locked(list: Gc<List>) -> bool {
    list.header().aux() & JS_LOCKED != 0
}

/// Marks or clears that some JS element or the length is read-only or the array is not
/// extensible. Only the JS runtime's attribute-checking paths may then store elements.
pub fn set_js_locked(list: Gc<List>, locked: bool) {
    let aux = list.header().aux();
    let aux = if locked { aux | JS_LOCKED } else { aux & !JS_LOCKED };
    // SAFETY: just this type-local header word, under the GIL (no outstanding borrow).
    unsafe { (*list.header_ptr().as_ptr()).set_aux(aux) };
}

/// Registers list storage and its Python namespace.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<List>();
    rt.set_builtin_layout(
        BuiltinType::List,
        InstanceLayout {
            basic_size: size_of::<List>() as u32,
            ..InstanceLayout::family(ObjKind::List)
        },
    );
    rt.set_builtin_methods(BuiltinType::List, METHODS);
    Ok(())
}

/// Allocates an empty list, including instances of a list subclass.
pub fn new_empty(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Gc<List>> {
    rt.alloc(ty, size_of::<List>())
}

/// Allocates a new exact empty list.
pub(crate) fn empty(rt: &mut Rt) -> PyResult<Gc<List>> {
    let ty = rt.ty(BuiltinType::List);
    new_empty(rt, ty)
}

/// Allocates a new exact empty list with room for `count` items: inline storage when
/// `count <= INLINE_MAX` (one heap object instead of two), a heap buffer otherwise.
///
/// Out-of-line storage is allocated before its owner. A buffer larger than the nursery
/// collects before it is allocated; were the owner allocated first, that collection would
/// promote the still-empty owner, and the barrier for the new buffer would then remember it,
/// so every later minor would keep the buffer (and trace its items) through that old owner
/// even after the list is dropped. Allocated first, the buffer is pinned by this native
/// frame (the conservative stack scan) while the owner is allocated, and both stay young.
pub fn with_capacity(rt: &mut Rt, count: usize) -> PyResult<Gc<List>> {
    if count == 0 {
        return empty(rt);
    }
    if count > INLINE_MAX {
        let cap = grown_capacity(rt, count)?;
        let buffer = rt.heap_buffer::<Value>(cap)?;
        let list = empty(rt)?;
        list.items.set(buffer.as_ptr());
        list.cap.set(cap);
        // The list was allocated last, so no collection can have promoted it.
        return Ok(list);
    }
    let ty = rt.ty(BuiltinType::List);
    // SAFETY: every field the trace and size functions read is written below, before
    // anything can allocate; the inline area past `len` is never read.
    let list =
        unsafe { rt.alloc_uninit::<List>(ty, size_of::<List>() + count * size_of::<Value>())? };
    let fields = list.as_ptr();
    // SAFETY: the fresh object's fields are written in place without reading the old bytes
    // (which need not be valid `bool`s).
    unsafe {
        (&raw mut (*fields).len).write(Cell::new(0));
        (&raw mut (*fields).cap).write(Cell::new(count));
        (&raw mut (*fields).items).write(Cell::new(inline_items(list)));
        (&raw mut (*fields).sorting).write(Cell::new(false));
        (&raw mut (*fields).modified).write(Cell::new(false));
        (&raw mut (*fields).bitmap).write(Cell::new(false));
        (&raw mut (*fields).inline).write(Cell::new(count as u32));
    }
    Ok(list)
}

/// The number of 8-byte words of a list's struct after its header.
pub const LIST_WORDS: usize = (size_of::<List>() - GcHeader::SIZE) / size_of::<u64>();

const ITEMS_WORD: usize = (List::ITEMS_OFFSET - GcHeader::SIZE) / size_of::<u64>();
const _: () = assert!((List::ITEMS_OFFSET - GcHeader::SIZE).is_multiple_of(size_of::<u64>()));

/// What a new exact list of `count` `None` items holds ([`from_slice`] of `count` `None`s),
/// for compiled code that inlines the allocation (docs/contracts/gc.md "Inline allocation in
/// compiled code").
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FreshList {
    /// Allocation size in bytes, header included.
    pub size: usize,
    /// The struct's words after the header, at byte offsets `GcHeader::SIZE + 8 * i`.
    pub words: [u64; LIST_WORDS],
    /// The index in `words` of the items pointer when it points into the object: that word
    /// holds the inline area's offset, to which the list's address is added.
    pub items_word: Option<usize>,
    /// Byte offset of the inline item area, `count` words each holding `None`.
    pub items_offset: usize,
}

/// The [`FreshList`] of `count` items; `None` when the list needs a heap buffer.
pub fn fresh_layout(count: usize) -> Option<FreshList> {
    if count > INLINE_MAX {
        return None;
    }
    let inline = if count == 0 { 0 } else { size_of::<List>() };
    let mut image = core::mem::MaybeUninit::<List>::uninit();
    let fields = image.as_mut_ptr();
    // SAFETY: initialize the whole local image in place, including padding, then write
    // its fields (`sorting` and `modified` stay zero).
    unsafe {
        fields.cast::<u8>().write_bytes(0, size_of::<List>());
        (&raw mut (*fields).len).write(Cell::new(count));
        (&raw mut (*fields).cap).write(Cell::new(count));
        (&raw mut (*fields).items).write(Cell::new(ptr::without_provenance_mut(inline)));
        (&raw mut (*fields).inline).write(Cell::new(count as u32));
    }
    let mut words = [0_u64; LIST_WORDS];
    for (index, word) in words.iter_mut().enumerate() {
        // SAFETY: the image is initialised (zeroed, then fields written), so every byte,
        // padding included, is readable; the word lies inside the struct.
        *word = unsafe {
            fields
                .cast::<u8>()
                .add(GcHeader::SIZE + 8 * index)
                .cast::<u64>()
                .read_unaligned()
        };
    }
    let items_word = (count != 0).then_some(ITEMS_WORD);
    Some(FreshList {
        size: size_of::<List>() + count * size_of::<Value>(),
        words,
        items_word,
        items_offset: inline,
    })
}

/// Copies an already rooted slice into a new exact list.
pub fn from_slice(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    let list = with_capacity(rt, values.len())?;
    if !values.is_empty() {
        // SAFETY: fresh buffer has capacity for all source values; they do not overlap.
        unsafe { copy_values(values.as_ptr(), list.items.get(), values.len()) };
        list.len.set(values.len());
    }
    // with_capacity always constructs an exact list, with no safepoint before the copy.
    Ok(Value::heap(Kind::List, list.as_ptr()))
}

/// A new exact list of `count` items, item `i` being `item(i)`.
///
/// For `[x] * n` and the uniform results of `Array.from({length: n}, () => 4)`. `item` must
/// neither allocate nor reach a safepoint: the items are stored without a barrier into the
/// list allocated last.
pub fn from_fn(rt: &mut Rt, count: usize, mut item: impl FnMut(usize) -> Value) -> PyResult<Gc<List>> {
    let list = with_capacity(rt, count)?;
    if count != 0 {
        // SAFETY: the new, distinct list has room for `count` items.
        let items = unsafe { from_raw_parts_mut(list.items.get().cast::<core::mem::MaybeUninit<Value>>(), count) };
        for (index, slot) in items.iter_mut().enumerate() {
            slot.write(item(index));
        }
        list.len.set(count);
    }
    // The owner was allocated last and cannot have been promoted.
    Ok(list)
}

/// Returns the current list length without invoking Python.
#[inline]
pub fn len(list: Gc<List>) -> usize {
    list.len.get()
}

/// Number of allocated item slots, including space that an append can publish without growth.
#[inline]
pub fn capacity(list: Gc<List>) -> usize {
    list.cap.get()
}

/// The current items of `list`, borrowed for a native pass over them.
///
/// # Safety
/// Nothing may change `list` while the slice is in use: no Python code runs and no list
/// operation is applied to it (allocating is fine: objects never move).
#[inline]
pub unsafe fn items_slice(list: &Gc<List>) -> &[Value] {
    let length = len(*list);
    if length == 0 {
        return &[];
    }
    // SAFETY: `length` items are initialised in the current storage, which the caller
    // keeps unchanged for the borrow.
    unsafe { core::slice::from_raw_parts(list.items.get(), length) }
}

/// Records the heap value written by a compiled indexed store, whether or not length is published.
#[inline(always)]
pub fn barrier_at(rt: &Rt, list: Gc<List>, index: usize) {
    barrier_range(rt, list, index..index + 1);
}

#[inline(always)]
fn barrier_range(rt: &Rt, list: Gc<List>, slots: Range<usize>) {
    rt.barrier_cached(list, len(list).max(slots.end), slots);
}

#[inline(always)]
fn barrier_item(rt: &Rt, list: Gc<List>, index: usize, value: Value) {
    if value.is_heap() {
        barrier_at(rt, list, index);
    }
}

/// Does a copy of these values need a barrier? Don't scan the payload of an unwatched list.
fn copy_needs_barrier(list: Gc<List>, slots: Range<usize>) -> bool {
    // SAFETY: `list` is a live list object.
    if slots.is_empty() || !unsafe { Heap::needs_barrier(list.header_ptr()) } {
        return false;
    }
    // SAFETY: the writes and length change are complete, and nothing runs during the scan.
    let items = unsafe { items_slice(&list) };
    items[slots].iter().any(|value| value.is_heap())
}

/// Barrier for a copy or permutation. A moved reference may lie outside its original card.
fn barrier_items(rt: &Rt, list: Gc<List>, slots: Range<usize>) {
    if copy_needs_barrier(list, slots.clone()) {
        barrier_range(rt, list, slots);
    }
}

/// Reverses the `count` items from `lo` in place (`a[lo:lo + n] = a[lo:lo + n][::-1]`); the
/// part of the range past the end is ignored. One barrier covers the permutation.
pub fn reverse_range(rt: &Rt, list: Gc<List>, lo: usize, count: usize) {
    let hi = lo.saturating_add(count).min(len(list));
    if hi.saturating_sub(lo) >= 2 {
        reverse_items(rt, list, lo, hi);
    }
}

/// `list[start:stop] = list[start:stop][::-1]` in place, for parts that [`unit_part`] takes.
///
/// Inlined into the trace helper: the ranges compiled code reverses are a few items long
/// (fannkuch's flips), where calls, clamping twice and the vectorised `<[T]>::reverse`
/// set-up cost more than the swaps.
#[inline]
pub fn reverse_unit_slice(rt: &Rt, list: Gc<List>, start: Value, stop: Value) {
    let (lo, count) = unit_bounds(start, stop, len(list));
    if count >= 2 {
        reverse_items(rt, list, lo, lo + count);
    }
}

/// Reverses the items `lo..hi` in place, `lo + 2 <= hi <= len(list)`, behind one barrier.
#[inline(always)]
fn reverse_items(rt: &Rt, list: Gc<List>, lo: usize, hi: usize) {
    debug_assert!(lo + 2 <= hi && hi <= len(list), "unclamped list range");
    holes::reverse(list, lo, hi);
    let items = list.items.get();
    // SAFETY: `lo < hi <= len`, so both cursors stay inside the initialised items until they
    // meet, and nothing runs during the swaps.
    unsafe {
        let mut low = items.add(lo);
        let mut high = items.add(hi - 1);
        while low < high {
            let value = low.read();
            low.write(high.read());
            high.write(value);
            low = low.add(1);
            high = high.sub(1);
        }
    }
    // SAFETY: `list` is a live list object.
    if unsafe { Heap::needs_barrier(list.header_ptr()) } {
        barrier_items(rt, list, lo..hi);
    }
    changed(list);
}

/// `(first index, count)` of `start:stop` with step 1 over `len` items, for parts that are
/// immediate ints or `None`, clamped as `slice.indices` clamps them.
#[inline]
pub fn unit_bounds(start: Value, stop: Value, len: usize) -> (usize, usize) {
    debug_assert!(unit_part(start) && unit_part(stop), "parts need Python");
    let signed_len = i64::try_from(len).unwrap_or(i64::MAX);
    let bound = |part: Value, default: usize| {
        if part.is_none() {
            return default;
        }
        let index = part.as_int();
        let index = if index < 0 {
            index.saturating_add(signed_len)
        } else {
            index
        };
        index.clamp(0, signed_len) as usize
    };
    let (lo, hi) = (bound(start, 0), bound(stop, len));
    (lo, hi.saturating_sub(lo))
}

/// True for a slice part that [`unit_bounds`] takes: an immediate int (not a bool) or `None`.
#[inline]
pub const fn unit_part(part: Value) -> bool {
    part.is_int() || part.is_none()
}

/// Copies an item out of current storage, or returns None past its current end.
#[inline]
pub fn item_at(list: Gc<List>, index: usize) -> Option<Value> {
    if index >= len(list) {
        return None;
    }
    // SAFETY: index was checked against the current initialised length.
    Some(unsafe { list.items.get().add(index).read() })
}

/// Removes and returns the last item of a list that has no JS holes, keeping the storage;
/// `None` for an empty list.
///
/// Calls nothing: with no hole map there is nothing to update but the length (the
/// interpreter's `Array.prototype.pop` leaf).
#[inline(always)]
pub fn pop_dense(list: Gc<List>) -> Option<Value> {
    debug_assert!(!has_holes(list), "pop_dense on a list with holes");
    let last = len(list).checked_sub(1)?;
    // SAFETY: `last` is below the initialised length.
    let value = unsafe { list.items.get().add(last).read() };
    list.len.set(last);
    changed(list);
    Some(value)
}

/// Drops the items from `length` on, keeping the storage (`del list[length:]` without
/// Python); a list no longer than `length` is left as it is.
pub fn truncate(list: Gc<List>, length: usize) {
    if length < len(list) {
        holes::replace(list, length, len(list), 0);
        list.len.set(length);
        changed(list);
    }
}

/// Truncates or grows to `length`, filling all newly exposed slots with `value`.
pub fn resize_filled(rt: &mut Rt, list: Gc<List>, length: usize, value: Value) -> PyResult<()> {
    let old = len(list);
    if length <= old {
        truncate(list, length);
        return Ok(());
    }
    reserve(rt, list, length)?;
    // SAFETY: reserve supplied the newly exposed slots, and nothing calls user code.
    unsafe { core::slice::from_raw_parts_mut(list.items.get().add(old), length - old) }.fill(value);
    list.len.set(length);
    if value.is_heap() {
        barrier_range(rt, list, old..length);
    }
    changed(list);
    Ok(())
}

/// The position that the immediate-int subscript `index` selects in `list` now.
///
/// Returns `None` when `index` is not an immediate int (bools included) or is out of range;
/// a negative index counts from the end once, as `list[index]` does.
#[inline(always)]
pub fn index_for(list: Gc<List>, index: Value) -> Option<usize> {
    if !index.is_int() {
        return None;
    }
    small_index(index, len(list))
}

/// Stores `value` at `index` of `list` behind the barrier, as `list[index] = value` does once
/// the index is known to be in range.
///
/// The barrier runs before the store (rule G3 allows either order), so a caller that has
/// already tested the owner's `WATCH` bit lets the compiler drop the barrier's slow path.
///
/// # Safety
/// `index < len(list)` (for example from [`index_for`] with no call in between).
#[inline(always)]
pub unsafe fn set_item_unchecked(rt: &Rt, list: Gc<List>, index: usize, value: Value) {
    holes::publish(list, index);
    barrier_item(rt, list, index, value);
    // SAFETY: `index` is below the current initialised length (caller contract).
    unsafe { list.items.get().add(index).write(value) };
    changed(list);
}

/// [`set_item_unchecked`] without the barrier, for leaf handlers that tested it unneeded.
///
/// As [`crate::dict::store_first_unwatched`] does for dicts, the handler keeps no call and no stack frame.
///
/// # Safety
/// `index < len(list)` (for example from [`index_for`] with no call in between), and the
/// store needs no barrier (the caller has tested [`Rt::needs_indexed_barrier`]), with
/// nothing run since that test.
#[inline(always)]
pub unsafe fn set_item_unwatched(list: Gc<List>, index: usize, value: Value) {
    holes::publish(list, index);
    // SAFETY: `index` is below the current initialised length (caller contract).
    unsafe { list.items.get().add(index).write(value) };
    changed(list);
}

/// [`append_within_capacity`] without the barrier, for leaf handlers that tested it unneeded.
///
/// `false`, with nothing changed, when the storage is full (or not
/// allocated) or the list is being sorted.
///
/// # Safety
/// The store needs no barrier: `value` is not a heap reference or `list`'s header lacks
/// `WATCH` (`Heap::needs_barrier`), with nothing run since that test.
#[inline(always)]
pub unsafe fn append_unwatched(list: Gc<List>, value: Value) -> bool {
    let length = len(list);
    if length >= list.cap.get() || list.sorting.get() {
        return false;
    }
    // SAFETY: `length < cap`, so the slot lies in the current storage (a nonzero capacity
    // always has storage); nothing runs between reading the length and the store.
    unsafe { list.items.get().add(length).write(value) };
    list.len.set(length + 1);
    changed(list);
    true
}

#[inline(always)]
fn changed(list: Gc<List>) {
    if list.sorting.get() {
        cold_path();
        list.modified.set(true);
    }
}

/// The capacity storage for `required` items gets: CPython's over-allocation, or exactly
/// `required` where that would overflow; `MemoryError` past the largest possible list.
fn grown_capacity(rt: &mut Rt, required: usize) -> PyResult<usize> {
    if required > isize::MAX as usize / size_of::<Value>() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    Ok(required
        .checked_add(required / 8)
        .and_then(|n| n.checked_add(6))
        .map(|n| n & !3)
        .filter(|&n| n <= isize::MAX as usize / size_of::<Value>())
        .unwrap_or(required))
}

fn reserve(rt: &mut Rt, list: Gc<List>, required: usize) -> PyResult<()> {
    if required <= list.cap.get() {
        return Ok(());
    }
    if has_holes(list) || list.properties_slot().is_some() {
        return holes::reserve_backing(rt, list, required, has_holes(list));
    }
    if list.items.get().is_null() && required <= list.inline.get() as usize {
        // A cleared list takes its inline area back.
        list.items.set(inline_items(list));
        list.cap.set(list.inline.get() as usize);
        changed(list);
        return Ok(());
    }
    let cap = grown_capacity(rt, required)?;
    // Keep Python's visible over-allocation schedule. Small GC buffers that
    // grow one item at a time can share a power-of-two slot through several
    // logical growth steps instead of leaving a dead buffer in each size class.
    let bytes = GcHeader::SIZE + cap * size_of::<Value>();
    let backing_cap = if required == len(list) + 1 && gc::SizeClass::for_size(bytes).is_some() {
        (bytes.next_power_of_two() - GcHeader::SIZE) / size_of::<Value>()
    } else {
        cap
    };
    reserve_dense(rt, list, cap, backing_cap)
}

/// Move the initialized dense prefix, keeping any Python-visible logical capacity
/// distinct from the size of its backing allocation.
fn reserve_dense(rt: &mut Rt, list: Gc<List>, cap: usize, backing_cap: usize) -> PyResult<()> {
    let buffer = match NonNull::new(list.items.get()) {
        Some(_) if list.uses_inline() => {
            let buffer = rt.heap_buffer::<Value>(backing_cap)?;
            // SAFETY: the fresh buffer holds cap >= len values and does not overlap the
            // inline area; no Python ran since len was read.
            unsafe { ptr::copy_nonoverlapping(list.items.get(), buffer.as_ptr(), len(list)) };
            buffer
        }
        // SAFETY: the list reports this buffer of `len` initialised items.
        Some(old) => unsafe { rt.resize_heap_buffer(old, len(list), backing_cap)? },
        None => rt.heap_buffer(backing_cap)?,
    };
    // A fully dense old buffer can discard its unused bitmap on growth.
    holes::discard(list);
    list.items.set(buffer.as_ptr());
    list.cap.set(cap);
    rt.barrier(list);
    changed(list);
    Ok(())
}

/// Reserves for a JavaScript push. Grow from the old capacity rather than from the
/// requested length, so a bulk push does not reserve another half of its argument range.
#[inline]
pub fn reserve_js_push(rt: &mut Rt, list: Gc<List>, count: usize) -> PyResult<()> {
    let capacity = list.cap.get();
    if count <= capacity - len(list) {
        return Ok(());
    }
    let max = (isize::MAX as usize - GcHeader::SIZE) / size_of::<Value>();
    let required = len(list).checked_add(count)
        .filter(|&n| n <= max)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let preferred = capacity.saturating_add(capacity / 2);
    let target = required.max(if preferred <= max { preferred } else { 0 });
    if has_holes(list) || list.properties_slot().is_some()
        || list.items.get().is_null() && list.inline.get() != 0
    {
        return reserve(rt, list, target);
    }
    // Size the backing in bytes, including its header. Small dense arrays can use
    // every slot of a power-of-two GC buffer. Do not cross into large mappings
    // just for spare capacity while the required length still fits an arena slot.
    let bytes = GcHeader::SIZE + required * size_of::<Value>();
    let cap = if let Some(class) = gc::SizeClass::for_size(bytes) {
        let size = if count == 1 || count <= capacity { bytes.next_power_of_two() } else { class.bytes() };
        (size - GcHeader::SIZE) / size_of::<Value>()
    } else {
        target
    };
    reserve_dense(rt, list, cap, cap)
}

/// Appends one value, growing storage geometrically.
///
/// The common case, a free slot in the current storage, is a capacity compare and a store
/// inlined into the caller; growth takes the out-of-line path.
#[inline]
pub fn append(rt: &mut Rt, list: Gc<List>, value: Value) -> PyResult<()> {
    if append_within_capacity(rt, list, value) {
        return Ok(());
    }
    append_growing(rt, list, value)
}

/// [`append`]'s inlined case, a store into spare capacity: `false`, with nothing changed,
/// when the storage is full (or not allocated) or the list is being sorted.
///
/// The barrier runs before the store (rule G3 allows either order).
#[inline(always)]
fn append_within_capacity(rt: &Rt, list: Gc<List>, value: Value) -> bool {
    let length = len(list);
    if length >= list.cap.get() || list.sorting.get() {
        return false;
    }
    barrier_item(rt, list, length, value);
    // SAFETY: `length < cap`, so the slot lies in the current storage (a nonzero capacity
    // always has storage); nothing runs between reading the length and the store.
    unsafe { list.items.get().add(length).write(value) };
    list.len.set(length + 1);
    changed(list);
    true
}

/// True when `def`, defined by `owner`, is `list.append`, for call sites that specialise a
/// cached `list.append` method.
///
/// By owner and name: the address of a `MethodDef` is not an
/// identity, since a build without LTO may give each codegen unit its own copy of `METHODS`.
#[inline]
pub fn is_append(def: &MethodDef, owner: Gc<Type>) -> bool {
    owner.builtin.get() == Some(BuiltinType::List) && def.name == "append"
}

/// [`append`] when the storage is full (or not allocated yet): grows it, then stores.
#[cold]
#[inline(never)]
fn append_growing(rt: &mut Rt, list: Gc<List>, value: Value) -> PyResult<()> {
    let length = len(list);
    let required = length
        .checked_add(1)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, required)?;
    // SAFETY: reserve provided the slot, and no Python ran between length and store.
    unsafe { list.items.get().add(length).write(value) };
    list.len.set(required);
    barrier_item(rt, list, length, value);
    changed(list);
    Ok(())
}

/// Inserts a value using `PyList_Insert`'s negative-index and endpoint clamping.
pub fn insert(rt: &mut Rt, list: Gc<List>, index: isize, value: Value) -> PyResult<()> {
    let old = len(list);
    let index = if index < 0 {
        index.saturating_add(old as isize).max(0) as usize
    } else {
        (index as usize).min(old)
    };
    let required = old
        .checked_add(1)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, required)?;
    holes::replace(list, index, index, 1);
    // SAFETY: reserve covers the shifted overlapping tail and new slot; no Python ran.
    unsafe {
        ptr::copy(
            list.items.get().add(index),
            list.items.get().add(index + 1),
            old - index,
        );
        list.items.get().add(index).write(value);
    }
    list.len.set(required);
    barrier_items(rt, list, index..required);
    changed(list);
    Ok(())
}

/// Extends a list from any iterable, preserving values yielded before an exception.
pub fn extend(rt: &mut Rt, list: Gc<List>, iterable: Value) -> PyResult<()> {
    if let Some(other) = Gc::<List>::exact(iterable) {
        return copy_into(rt, list, other);
    }
    if let Some(other) = Gc::<Tuple>::exact(iterable) {
        return extend_from_slice(rt, list, tuple::as_slice(&other));
    }
    if let Some(count) = set::exact_len(rt, iterable) {
        return extend_from_set(rt, list, iterable, count);
    }
    let iterator = container::iter(rt, iterable)?;
    extend_iterator(rt, list, iterable, iterator)
}

/// Appends the `count` members of the exact set or frozenset `iterable` in iteration order,
/// without an iterator (CPython's `list_extend_set`).
fn extend_from_set(rt: &mut Rt, list: Gc<List>, iterable: Value, count: usize) -> PyResult<()> {
    let old = len(list);
    let total = old
        .checked_add(count)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, total)?;
    // SAFETY: `iterable` is a set (`exact_len`), whose table is not the list's storage;
    // `reserve` made room for `count` items after the first `old`, and no Python ran since.
    let written = unsafe { set::copy_members(iterable, list.items.get().add(old), count) };
    if written != 0 {
        let total = old + written;
        list.len.set(total);
        barrier_items(rt, list, old..total);
        changed(list);
    }
    Ok(())
}

/// Appends `values` to `list` without a temporary list (a tuple's items, an unpickler's
/// stack).
///
/// Growing the list may collect, so `values` must be rooted storage that a
/// collection does not move or change, outside the list's own buffer.
pub fn extend_from_slice(rt: &mut Rt, list: Gc<List>, values: &[Value]) -> PyResult<()> {
    let count = values.len();
    let old = len(list);
    let total = old
        .checked_add(count)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, total)?;
    if count != 0 {
        // SAFETY: the values cannot overlap the reserved list slots.
        unsafe { copy_values(values.as_ptr(), list.items.get().add(old), count) };
        list.len.set(total);
        barrier_items(rt, list, old..total);
        changed(list);
    }
    Ok(())
}

/// Extends a list directly from native float data, with one reservation and no
/// boxed-value scratch buffer. `number` only decodes the already-available input.
pub fn extend_floats(
    rt: &mut Rt,
    list: Gc<List>,
    count: usize,
    mut number: impl FnMut(usize) -> f64,
) -> PyResult<()> {
    let old = len(list);
    let total = old.checked_add(count)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, total)?;
    let items = list.items.get();
    for i in 0..count {
        // SAFETY: reserved capacity covers all these unpublished slots. This
        // writes only immediate floats, so there are no GC edges to remember.
        unsafe { items.add(old + i).write(Value::from_f64(number(i))) };
    }
    if count != 0 {
        list.len.set(total);
        changed(list);
    }
    Ok(())
}

/// Replaces the already clamped range `start..end` with rooted `values` from outside
/// this list's storage. Moves the surviving tail at most once, behind one barrier.
pub fn replace_range_from_slice(
    rt: &mut Rt,
    list: Gc<List>,
    start: usize,
    end: usize,
    values: &[Value],
) -> PyResult<()> {
    let old = len(list);
    assert!(start <= end && end <= old, "unclamped list range");
    if start == end && values.is_empty() {
        return Ok(());
    }
    let tail = old - end;
    let new_len = (old - (end - start))
        .checked_add(values.len())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, new_len)?;
    holes::replace(list, start, end, values.len());
    let dest = start + values.len();
    let move_tail = tail != 0 && dest != end;
    let items = list.items.get();
    if move_tail {
        // SAFETY: the initialised source and reserved destination may overlap.
        unsafe { ptr::copy(items.add(end), items.add(dest), tail) };
    }
    if !values.is_empty() {
        // SAFETY: the input is outside this buffer and the destination is reserved.
        unsafe { copy_values(values.as_ptr(), items.add(start), values.len()) };
    }
    list.len.set(new_len);
    let barrier_end = if move_tail { new_len } else { dest };
    barrier_items(rt, list, start..barrier_end);
    changed(list);
    Ok(())
}

/// Extends from an already acquired iterator, preserving the iterable's length-hint protocol.
pub fn extend_iterator(
    rt: &mut Rt,
    list: Gc<List>,
    iterable: Value,
    iterator: Value,
) -> PyResult<()> {
    let hint = container::length_hint(rt, iterable, 8)? as usize;
    // `list_extend_iter`: when `len + hint` would pass `PY_SSIZE_T_MAX` the hint is ignored
    // (it may lie; a true one runs out of memory in the loop), else room is made for it.
    let current = len(list);
    if current <= isize::MAX as usize - hint {
        reserve(rt, list, current + hint)?;
    } else {
        cold_path();
    }
    // A generator runs to exhaustion in one driver activation, appending as it yields.
    if let Some(result) = container::consume(rt, iterator, &mut AppendSink(list)) {
        return result.map(drop);
    }
    while let Some(value) = container::next(rt, iterator)? {
        append(rt, list, value)?;
    }
    Ok(())
}

/// The [`container::GeneratorSink`] of `list.extend(generator)`: appends every item.
struct AppendSink(Gc<List>);

impl container::GeneratorSink for AppendSink {
    fn accept(&mut self, rt: &mut Rt, item: Value) -> PyResult<container::SinkStep> {
        append(rt, self.0, item)?;
        Ok(container::SinkStep::Next)
    }
}

/// Converts a sequence subscript without retaining a potentially mutable buffer.
pub(crate) fn subscript(rt: &mut Rt, key: Value, name: &str) -> PyResult<isize> {
    if !key.is_int_or_bool() && !key.is_bigint() && rt.type_of(key).slot(Slot::Index).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name} indices must be integers or slices, not {}",
                rt.type_name(key)
            ),
        ));
    }
    number::index_isize(rt, key, Some(Exc::IndexError))
}

/// Normalises an already converted index against the latest sequence length.
pub(crate) fn normal_index(index: isize, length: usize) -> Option<usize> {
    let index = if index < 0 {
        index.checked_add(length as isize)?
    } else {
        index
    };
    usize::try_from(index).ok().filter(|&i| i < length)
}

/// The position an immediate-int subscript selects, `None` when it is out of range
/// (a negative index counts from the end, once).
#[inline(always)]
pub(crate) fn small_index(key: Value, length: usize) -> Option<usize> {
    debug_assert!(key.is_int());
    let index = key.as_int();
    let index = if index < 0 {
        index + length as i64
    } else {
        index
    };
    (0..length as i64)
        .contains(&index)
        .then_some(index as usize)
}

/// Gets one item or a copied slice.
pub fn getitem(rt: &mut Rt, list: Gc<List>, key: Value) -> PyResult<Value> {
    if key.is_int() {
        return match small_index(key, len(list)) {
            // SAFETY: the index is within the current initialised length.
            Some(index) => Ok(unsafe { list.items.get().add(index).read() }),
            None => Err(rt.raise(Exc::IndexError, "list index out of range")),
        };
    }
    if let Some(key) = Gc::<Slice>::downcast(key) {
        let (start, stop, step) = slice::unpack(rt, key)?;
        return copy_slice(rt, list, start, stop, step);
    }
    let index = subscript(rt, key, "list")?;
    let index = normal_index(index, len(list))
        .ok_or_else(|| rt.raise(Exc::IndexError, "list index out of range"))?;
    Ok(item_at(list, index).expect("checked list index"))
}

/// `list[start:stop:step]` of an exact list without building the slice object: the
/// interpreter passes the parts from its registers (`None` for an omitted part).
pub fn get_slice(
    rt: &mut Rt,
    list: Gc<List>,
    start: Value,
    stop: Value,
    step: Value,
) -> PyResult<Value> {
    if step.is_none() && unit_part(start) && unit_part(stop) {
        let (lo, count) = unit_bounds(start, stop, len(list));
        return copy_range(rt, list, lo, count);
    }
    let (start, stop, step) = slice::unpack_parts(rt, start, stop, step)?;
    copy_slice(rt, list, start, stop, step)
}

/// `list[start:stop:step] = value` of an exact list without building the slice object.
pub fn set_slice(
    rt: &mut Rt,
    list: Gc<List>,
    start: Value,
    stop: Value,
    step: Value,
    value: Value,
) -> PyResult<()> {
    let parts = slice::unpack_parts(rt, start, stop, step)?;
    assign_parts(rt, list, parts, Some(value))
}

/// A new exact list of the items an unpacked slice selects.
fn copy_slice(
    rt: &mut Rt,
    list: Gc<List>,
    start: isize,
    stop: isize,
    step: isize,
) -> PyResult<Value> {
    let (start, _, step, count) = slice::normalize(start, stop, step, len(list));
    if step == 1 {
        // A selection with step 1 starts at a normalised, non-negative index.
        return copy_range(rt, list, start as usize, count);
    }
    let result = with_capacity(rt, count)?;
    let value = Value::heap(Kind::List, result.as_ptr());
    if count == 0 {
        return Ok(value);
    }
    // The slice bounds were normalised against the current length, and nothing below
    // runs Python, so the source storage is read directly after the allocation (G2).
    let source = list.items.get();
    let target = result.items.get();
    // Normalised bounds keep every visited index in range, so plain machine arithmetic
    // suffices; the index is advanced only after a read.
    let mut index = start;
    for offset in 0..count {
        // SAFETY: every normalised index is in bounds; the result has room for count.
        unsafe { target.add(offset).write(source.add(index as usize).read()) };
        index = index.wrapping_add(step);
    }
    result.len.set(count);
    // The copy cannot collect, so the result is still young.
    Ok(value)
}

/// A new exact list of the `count` items of `list` from `lo` (`list[lo:lo + count]`), the
/// bounds already clamped to its current length.
///
/// Nothing between the caller's clamping and the copy runs Python (allocation does not), so
/// the source storage is read directly after the allocation (G2).
pub fn copy_range(rt: &mut Rt, list: Gc<List>, lo: usize, count: usize) -> PyResult<Value> {
    debug_assert!(lo + count <= len(list), "unclamped list range");
    let result = with_capacity(rt, count)?;
    if count != 0 {
        // SAFETY: `lo..lo + count` lies in the source's initialised items; the result has
        // room for `count`; the two storages belong to different objects.
        unsafe { copy_values(list.items.get().add(lo), result.items.get(), count) };
        result.len.set(count);
    }
    // This is an exact list, still young because nothing collected after reserving it.
    Ok(Value::heap(Kind::List, result.as_ptr()))
}

fn assign_slice(
    rt: &mut Rt,
    list: Gc<List>,
    key: Gc<Slice>,
    replacement: Option<Value>,
) -> PyResult<()> {
    // Conversion of the slice runs before iteration of the RHS, like CPython.
    let parts = slice::unpack(rt, key)?;
    assign_parts(rt, list, parts, replacement)
}

fn assign_parts(
    rt: &mut Rt,
    list: Gc<List>,
    (start, stop, step): (isize, isize, isize),
    replacement: Option<Value>,
) -> PyResult<()> {
    // An exact list other than the target is read in place: nothing below runs Python, so
    // it cannot change, and its storage never aliases the target's.
    let direct = replacement
        .and_then(Gc::<List>::exact)
        .filter(|&source| source != list);
    let saved = match direct {
        Some(source) => source,
        None => empty(rt)?,
    };
    if direct.is_none()
        && let Some(replacement) = replacement
    {
        if replacement == list.value(rt) {
            copy_into(rt, saved, list)?;
        } else if replacement.is_list() || replacement.is_tuple() {
            extend(rt, saved, replacement)?;
        } else {
            let iterator = match container::iter(rt, replacement) {
                Ok(iterator) => iterator,
                Err(_) if rt.catch(Exc::TypeError) => {
                    return Err(rt.raise(Exc::TypeError, "must assign iterable to extended slice"));
                }
                Err(raised) => return Err(raised),
            };
            extend_iterator(rt, saved, replacement, iterator)?;
        }
    }
    let old = len(list);
    let (start, stop, step, count) = slice::normalize(start, stop, step, old);
    let inserted = len(saved);
    if step != 1 && replacement.is_some() && inserted != count {
        return Err(rt.raise(
            Exc::ValueError,
            format!(
                "attempt to assign sequence of size {inserted} to extended slice of size {count}"
            ),
        ));
    }
    if step == 1 {
        let start = start as usize;
        let stop = (stop as usize).max(start);
        let new_len = old
            .checked_sub(stop - start)
            .and_then(|n| n.checked_add(inserted))
            .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        reserve(rt, list, new_len)?;
        holes::replace(list, start, stop, inserted);
        let tail_start = start + inserted;
        let move_tail = tail_start != stop && stop != old;
        if move_tail {
            // SAFETY: both source and destination fit the resized buffer, and may overlap.
            unsafe {
                ptr::copy(
                    list.items.get().add(stop),
                    list.items.get().add(tail_start),
                    old - stop,
                );
            };
        }
        if inserted != 0 {
            // SAFETY: saved is a distinct list with inserted initialised values.
            unsafe { copy_values(saved.items.get(), list.items.get().add(start), inserted) };
        }
        list.len.set(new_len);
        let end = if move_tail { new_len } else { tail_start };
        barrier_items(rt, list, start..end);
    } else if replacement.is_some() {
        if count == 0 {
            return Ok(());
        }
        // SAFETY: the source is distinct from `list` and unchanged during these stores.
        let values = unsafe { items_slice(&saved) };
        let sparse = holes::has_holes(list);
        // SAFETY: the target is live. No collection can turn WATCH on during the loop.
        let watched = unsafe { Heap::needs_barrier(list.header_ptr()) };
        // SAFETY: normalization placed all `values.len()` destination slots in bounds.
        unsafe {
            match (sparse, watched) {
                (false, false) => assign_stride::<false, false>(rt, list, start, step, values),
                (false, true) => assign_stride::<false, true>(rt, list, start, step, values),
                (true, false) => assign_stride::<true, false>(rt, list, start, step, values),
                (true, true) => assign_stride::<true, true>(rt, list, start, step, values),
            }
        }
    } else if count != 0 {
        // The selected indices are `low + k * stride` for `k < count`, all inside the list
        // (the slice was adjusted to it), so word-sized unsigned arithmetic is exact.
        let stride = step.unsigned_abs();
        let low = if step < 0 {
            start as usize - (count - 1) * stride
        } else {
            start as usize
        };
        holes::delete_stride(list, low, stride, count);
        let mut write = low;
        for read in low..old {
            let relative = read - low;
            let selected = relative % stride == 0 && relative / stride < count;
            if !selected {
                // SAFETY: compacting initialised elements within the same buffer.
                unsafe {
                    let value = list.items.get().add(read).read();
                    list.items.get().add(write).write(value);
                }
                write += 1;
            }
        }
        list.len.set(write);
        barrier_items(rt, list, low..write);
    }
    if count != 0 || inserted != 0 {
        changed(list);
    }
    Ok(())
}

/// # Safety
/// All `values.len()` slots starting at `index` with stride `step` must be in bounds.
#[inline]
unsafe fn assign_stride<const SPARSE: bool, const WATCHED: bool>(
    rt: &Rt,
    list: Gc<List>,
    mut index: isize,
    step: isize,
    values: &[Value],
) {
    let items = list.items.get();
    for &value in values {
        let slot = index as usize;
        if SPARSE {
            holes::publish(list, slot);
        }
        // SAFETY: caller contract.
        unsafe { items.add(slot).write(value) };
        if WATCHED {
            barrier_item(rt, list, slot, value);
        }
        index = index.wrapping_add(step);
    }
}

/// Stores a repeated value without allocating its source list or slice key. A false
/// result leaves the list untouched so the caller can run the ordinary operation.
pub fn fill_slice(
    list: Gc<List>,
    [start, stop, step]: [Value; 3],
    value: Value,
    repeats: Value,
) -> bool {
    if value.is_heap()
        || !repeats.is_int()
        || ![start, stop, step].into_iter().all(|v| v.is_int() || v.is_none())
    {
        return false;
    }
    let step = if step.is_none() {
        1
    } else {
        slice::clamp_immediate(step).max(-isize::MAX)
    };
    if step == 0 {
        return false;
    }
    let start = if start.is_none() {
        if step < 0 { isize::MAX } else { 0 }
    } else {
        slice::clamp_immediate(start)
    };
    let stop = if stop.is_none() {
        if step < 0 { isize::MIN } else { isize::MAX }
    } else {
        slice::clamp_immediate(stop)
    };
    let old = len(list);
    let (mut index, _, step, count) = slice::normalize(start, stop, step, old);
    if !isize::try_from(repeats.as_int()).is_ok_and(|repeats| repeats.max(0) as usize == count) {
        return false;
    }
    if count == 0 {
        return true;
    }

    let items = list.items.get();
    if holes::has_holes(list) {
        for _ in 0..count {
            let slot = index as usize;
            holes::publish(list, slot);
            // SAFETY: normalization places every element of the slice in bounds.
            unsafe { items.add(slot).write(value) };
            index = index.wrapping_add(step);
        }
    } else {
        for _ in 0..count {
            // SAFETY: normalization places every element of the slice in bounds.
            unsafe { items.add(index as usize).write(value) };
            index = index.wrapping_add(step);
        }
    }
    changed(list);
    true
}

/// Assigns an item or any contiguous/extended slice.
pub fn setitem(rt: &mut Rt, list: Gc<List>, key: Value, value: Value) -> PyResult<()> {
    if key.is_int() {
        let Some(index) = small_index(key, len(list)) else {
            return Err(rt.raise(Exc::IndexError, "list assignment index out of range"));
        };
        // SAFETY: the index is in the current buffer and no callback intervenes.
        unsafe { set_item_unchecked(rt, list, index, value) };
        return Ok(());
    }
    if let Some(key) = Gc::<Slice>::downcast(key) {
        return assign_slice(rt, list, key, Some(value));
    }
    let index = subscript(rt, key, "list")?;
    let index = normal_index(index, len(list))
        .ok_or_else(|| rt.raise(Exc::IndexError, "list assignment index out of range"))?;
    // SAFETY: index is in the current buffer and no callback intervenes.
    unsafe { set_item_unchecked(rt, list, index, value) };
    Ok(())
}

/// Deletes an item or any contiguous/extended slice.
pub fn delitem(rt: &mut Rt, list: Gc<List>, key: Value) -> PyResult<()> {
    if let Some(key) = Gc::<Slice>::downcast(key) {
        return assign_slice(rt, list, key, None);
    }
    let index = subscript(rt, key, "list")?;
    let index = normal_index(index, len(list))
        .ok_or_else(|| rt.raise(Exc::IndexError, "list assignment index out of range"))?;
    delete_at(rt, list, index);
    Ok(())
}

/// Removes and returns the first item, moving the remaining items in one copy.
pub fn pop_front(rt: &Rt, list: Gc<List>) -> Option<Value> {
    let value = item_at(list, 0)?;
    delete_at(rt, list, 0);
    Some(value)
}

fn delete_at(rt: &Rt, list: Gc<List>, index: usize) {
    let old = len(list);
    holes::replace(list, index, index + 1, 0);
    // SAFETY: index < old; the overlapping tail is initialised and stays in bounds.
    unsafe {
        ptr::copy(
            list.items.get().add(index + 1),
            list.items.get().add(index),
            old - index - 1,
        );
    };
    list.len.set(old - 1);
    barrier_items(rt, list, index..old - 1);
    changed(list);
}

/// Tests membership, rereading current storage after every equality callback.
pub fn contains(rt: &mut Rt, list: Gc<List>, value: Value) -> PyResult<bool> {
    let mut index = 0;
    while let Some(item) = item_at(list, index) {
        if compare::eq(rt, item, value)? {
            return Ok(true);
        }
        index += 1;
    }
    Ok(false)
}

/// Creates a forward iterator over the live list.
pub fn iter(rt: &mut Rt, list: Gc<List>) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::ListIterator);
    let sequence = list.value(rt);
    seqiter::new(rt, ty, sequence)
}

/// Renders a list with CPython's recursive-list marker.
pub fn repr(rt: &mut Rt, list: Gc<List>) -> PyResult<Value> {
    if let Some(result) = rt.repr_guard(list.value(rt), |rt| {
        let mut points = vec![u32::from(b'[')];
        let mut index = 0;
        while let Some(item) = item_at(list, index) {
            if index != 0 {
                points.extend([u32::from(b','), u32::from(b' ')]);
            }
            let text = repr::repr(rt, item)?;
            points.extend(string::code_points(
                Gc::<Str>::downcast(text).expect("repr string"),
            ));
            index += 1;
        }
        points.push(u32::from(b']'));
        string::from_code_points(rt, &points)
    })? {
        return Ok(result);
    }
    string::from_str(rt, "[...]")
}

/// Performs lexicographic comparison, preserving non-boolean ordering results.
pub fn compare(rt: &mut Rt, a: Gc<List>, b: Gc<List>, op: RichOp) -> PyResult<Value> {
    if matches!(op, RichOp::Eq | RichOp::Ne) && len(a) != len(b) {
        return Ok(Value::from_bool(op == RichOp::Ne));
    }
    let mut index = 0;
    loop {
        let (Some(x), Some(y)) = (item_at(a, index), item_at(b, index)) else {
            return Ok(Value::from_bool(op.holds(len(a).cmp(&len(b)))));
        };
        if !compare::eq(rt, x, y)? {
            // CPython checks the index against both lengths again after __eq__, which can
            // mutate either list: past the end of one, the lengths decide, even for ==.
            let (Some(x), Some(y)) = (item_at(a, index), item_at(b, index)) else {
                return Ok(Value::from_bool(op.holds(len(a).cmp(&len(b)))));
            };
            if matches!(op, RichOp::Eq | RichOp::Ne) {
                return Ok(Value::from_bool(op == RichOp::Ne));
            }
            return compare::rich_compare(rt, x, y, op);
        }
        index += 1;
    }
}

/// Concatenates two lists into a new exact list.
pub fn concat(rt: &mut Rt, a: Gc<List>, b: Gc<List>) -> PyResult<Value> {
    let total = len(a)
        .checked_add(len(b))
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let out = with_capacity(rt, total)?;
    copy_into(rt, out, a)?;
    copy_into(rt, out, b)?;
    Ok(out.value(rt))
}

fn copy_into(rt: &mut Rt, output: Gc<List>, source: Gc<List>) -> PyResult<()> {
    let count = len(source);
    let old = len(output);
    let total = old
        .checked_add(count)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, output, total)?;
    if count != 0 {
        // SAFETY: reserve covers the output range; copy also permits self-extension.
        unsafe { ptr::copy(source.items.get(), output.items.get().add(old), count) };
        output.len.set(total);
        barrier_items(rt, output, old..total);
        changed(output);
    }
    Ok(())
}

/// Empty backing for an array that retains its JS properties slot, or null. Allocate
/// before replacing anything, so failure preserves the array and its property.
fn empty_backing(rt: &mut Rt, list: Gc<List>) -> PyResult<*mut Value> {
    let Some(property) = js_properties(list) else { return Ok(ptr::null_mut()) };
    if list.cap.get() == 0 {
        return Ok(list.items.get());
    }
    let buffer = rt.heap_buffer::<Value>(1)?;
    // SAFETY: the empty array's property slot is word zero of its new buffer.
    unsafe { buffer.as_ptr().write(property) };
    Ok(buffer.as_ptr())
}

fn clear(rt: &mut Rt, list: Gc<List>) -> PyResult<()> {
    let backing = empty_backing(rt, list)?;
    holes::discard(list);
    let old = list.items.replace(backing);
    list.cap.set(0);
    list.len.set(0);
    if !backing.is_null() {
        rt.barrier(list);
    }
    if !old.is_null() {
        changed(list);
    }
    Ok(())
}

/// Before a callback-capable sort, detach inline storage so it can change owner.
fn detach_for_sort(rt: &mut Rt, list: Gc<List>) -> PyResult<usize> {
    let cap = list.cap.get();
    if !list.uses_inline() {
        if list.bitmap.get() || list.properties_slot().is_some() {
            return Ok(cap); // metadata already reserves an extra word after capacity
        }
        if len(list) < cap {
            return Ok(cap - 1); // spare word, if JS properties are installed by a callback
        }
    }
    // Reserve one word beyond the items even on a full buffer: a comparison/key callback
    // may install JS properties on the temporarily empty array. Restoring its
    // contents and its *latest* property must not need a fallible allocation afterward.
    let buffer = rt.heap_buffer::<Value>(cap + 1)?;
    // SAFETY: distinct buffer, enough for every initialized source item.
    unsafe { ptr::copy_nonoverlapping(list.items.get(), buffer.as_ptr(), len(list)) };
    list.items.set(buffer.as_ptr());
    rt.barrier(list);
    Ok(cap)
}

fn repeat_inplace(rt: &mut Rt, list: Gc<List>, multiplier: Value) -> PyResult<()> {
    let count = number::index_isize(rt, multiplier, Some(Exc::OverflowError))?;
    repeat_count(rt, list, count)
}

fn repeat_count(rt: &mut Rt, list: Gc<List>, count: isize) -> PyResult<()> {
    if count <= 0 {
        return clear(rt, list);
    }
    let old = len(list);
    let total = old
        .checked_mul(count as usize)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, total)?;
    let items = list.items.get();
    if old == 1 {
        // SAFETY: reserve covers `total` slots; the single source item is initialised.
        unsafe {
            let value = items.read();
            core::slice::from_raw_parts_mut(items.add(1), total - 1).fill(value);
        }
    } else {
        // Doubling copies, as CPython's `_Py_memory_repeat`: each pass copies everything
        // filled so far, so there are O(log count) memcpys and no per-item division.
        let mut filled = old;
        while filled < total {
            let chunk = filled.min(total - filled);
            // SAFETY: `0..filled` is initialised, `filled..filled + chunk` lies within the
            // reserved storage, and the two ranges are disjoint.
            unsafe { ptr::copy_nonoverlapping(items, items.add(filled), chunk) };
            filled += chunk;
        }
    }
    list.len.set(total);
    if total != old {
        // All appended runs have the same contents: inspect just the first one.
        if copy_needs_barrier(list, old..2 * old) {
            barrier_range(rt, list, old..total);
        }
        changed(list);
    }
    Ok(())
}

/// Sorts `list` in place as CPython's `list.sort` does: its timsort (`listsort`), making the
/// same comparisons in the same order, with keys held in traced temporary lists.
pub fn sort(rt: &mut Rt, list: Gc<List>, key: Value, reverse: bool) -> PyResult<()> {
    if len(list) == 0 || (key.is_none() && len(list) == 1) {
        return Ok(());
    }
    if sort_uniform(list, key, reverse) {
        // No user code ran; the permutation can move edges across cards.
        rt.barrier(list);
        return Ok(());
    }
    let values = empty(rt)?;
    let property_cap = detach_for_sort(rt, list)?;
    let backing = empty_backing(rt, list)?;
    // Transfer the items so comparisons see an empty list, but keep any existing own
    // JS properties on the original array. Python sorts actual values; every resulting
    // slot is present, including any `undefined` read from a former JavaScript hole.
    holes::discard(list);
    values.items.set(list.items.replace(backing));
    values.cap.set(list.cap.replace(0));
    values.len.set(list.len.replace(0));
    rt.barrier(values);
    if !backing.is_null() {
        rt.barrier(list);
    }
    let prior_sorting = list.sorting.replace(true);
    let prior_modified = list.modified.replace(false);
    let result = sort_saved(rt, values, key, reverse);
    let modified = list.modified.get();
    let property = js_properties(list);
    holes::discard(list);
    let items = values.items.replace(ptr::null_mut());
    let cap = values.cap.replace(0);
    list.items.set(items);
    if let Some(property) = property {
        // SAFETY: detach_for_sort guaranteed this slot in the transferred allocation.
        unsafe { items.add(property_cap).write(property) };
        list.cap.set(property_cap);
    } else {
        list.cap.set(cap);
    }
    list.len.set(values.len.replace(0));
    rt.barrier(list);
    list.sorting.set(prior_sorting);
    list.modified
        .set(prior_modified || (prior_sorting && modified));
    result?;
    if modified {
        return Err(rt.raise(Exc::ValueError, "list modified during sort"));
    }
    Ok(())
}

/// `x < y` for sorting: immediate ints, floats and exact strings compare without the
/// generic protocol.
#[inline]
fn sort_less(rt: &mut Rt, x: Value, y: Value) -> PyResult<bool> {
    if x.is_int() && y.is_int() {
        return Ok(x.int_cmp(y) == Ordering::Less);
    }
    if x.is_float() && y.is_float() {
        return Ok(x.as_f64() < y.as_f64());
    }
    if let (Some(a), Some(b)) = (Gc::<Str>::exact(x), Gc::<Str>::exact(y)) {
        return Ok(string::compare(a, b) == Ordering::Less);
    }
    compare::compare_bool(rt, x, y, RichOp::Lt)
}

/// Sorts `values` in place when there is no key function and every item is an immediate
/// int or every item is an exact `str`: no comparison can run Python or fail, so the
/// standard library's sorts apply directly. Strings use a stable sort, reversed by flipping
/// the comparison so equal strings keep their order as CPython's `reverse=True` does.
/// Returns false, having changed nothing, for any other list.
fn sort_uniform(values: Gc<List>, key: Value, reverse: bool) -> bool {
    let count = len(values);
    if !key.is_none() || count < 2 {
        return false;
    }
    // SAFETY: `values` is the sort's private list of `count` initialised items; nothing
    // below allocates on the managed heap or runs Python. The caller applies the full
    // permutation barrier before the next safepoint.
    let items = unsafe { from_raw_parts_mut(values.items.get(), count) };
    if sort_ints(items, reverse) {
        return true;
    }
    if items.iter().all(|item| item.is_str()) {
        let text = |item: &Value| Gc::<Str>::exact(*item).expect("exact str");
        if reverse {
            items.sort_by(|a, b| string::compare(text(b), text(a)));
        } else {
            items.sort_by(|a, b| string::compare(text(a), text(b)));
        }
        return true;
    }
    false
}

/// Sorts `items` when every one is an immediate int. Ints that compare equal are
/// indistinguishable, so an unstable sort is exact for them. Returns false, having changed
/// nothing, for any other items.
fn sort_ints(items: &mut [Value], reverse: bool) -> bool {
    if !items.iter().all(|item| item.is_int()) {
        return false;
    }
    if !sort_dense_ints(items, reverse) {
        items.sort_unstable_by_key(|item| item.as_int());
        if reverse {
            items.reverse();
        }
    }
    true
}

/// Sorts `list` in place by numeric value, ascending or (`reverse`) descending, when it has
/// no JS holes and every item is an immediate int or a float other than NaN.
///
/// Items that compare equal with different representations (`0` and `-0.0`, `1` and `1.0`)
/// keep their relative order, as a stable sort leaves them. Returns false, having changed
/// nothing, for any other list.
///
/// No comparison runs code or fails and nothing is allocated on the managed heap, so nothing
/// observes the list while it is permuted; its items are not heap references, so the collector
/// reads none of them and the stores need no barrier.
pub fn sort_numbers(list: Gc<List>, reverse: bool) -> bool {
    /// A float without a fraction equals an immediate int only up to this magnitude.
    const INT_SPAN: f64 = -(Value::INT_MIN as f64);
    let count = len(list);
    if has_holes(list) {
        return false;
    }
    if count == 0 {
        return true;
    }
    // SAFETY: `count` initialised items; nothing below allocates on the managed heap, runs
    // code or touches `list` otherwise.
    let items = unsafe { from_raw_parts_mut(list.items.get(), count) };
    if sort_ints(items, reverse) {
        return true;
    }
    // Two numbers that compare equal have the same bits unless one is a float equal to an
    // immediate int: either zero, or the float form of an int.
    let mut aliased = false;
    for item in &*items {
        if item.is_int() {
            continue;
        }
        if !item.is_float() || item.as_f64().is_nan() {
            return false;
        }
        let float = item.as_f64();
        aliased |= float.abs() <= INT_SPAN && float.trunc() == float;
    }
    let number = |item: &Value| if item.is_int() { item.as_int() as f64 } else { item.as_f64() };
    if aliased {
        items.sort_by(|a, b| {
            let order = number(a).partial_cmp(&number(b)).expect("NaN excluded");
            if reverse { order.reverse() } else { order }
        });
    } else if reverse {
        // Without NaN and `-0.0` the total order is the numeric one, and its ties are
        // indistinguishable.
        items.sort_unstable_by(|a, b| number(b).total_cmp(&number(a)));
    } else {
        items.sort_unstable_by(|a, b| number(a).total_cmp(&number(b)));
    }
    true
}

/// Counting sort for large, dense ranges of immediate ints. Its scratch space is at
/// most the size of the item array; a sparse range or failed reservation stays in place
/// for the comparison sort. Equal immediate ints have identical Python identities.
fn sort_dense_ints(items: &mut [Value], reverse: bool) -> bool {
    if items.len() < 256 || u32::try_from(items.len()).is_err() {
        return false;
    }
    let first = items[0].as_int();
    let last = items[items.len() - 1].as_int();
    let limit = items.len().saturating_mul(2);
    if first.abs_diff(last) >= limit as u64 {
        return false;
    }
    let descending = first > last;
    if items.is_sorted_by(|a, b| {
        if descending {
            b.int_le(*a)
        } else {
            a.int_le(*b)
        }
    }) {
        if reverse != descending && first != last {
            items.reverse();
        }
        return true;
    }
    let (lo, hi) = items.iter().fold((first, first), |(lo, hi), v| {
        let n = v.as_int();
        (lo.min(n), hi.max(n))
    });
    if hi.abs_diff(lo) >= limit as u64 {
        return false;
    }
    let span = (hi - lo + 1) as usize;
    let mut counts = Vec::new();
    if counts.try_reserve_exact(span).is_err() {
        return false;
    }
    counts.resize(span, 0_u32);
    for item in &*items {
        counts[(item.as_int() - lo) as usize] += 1;
    }
    // A range of mostly distinct keys has many one-item runs: write those
    // scalars directly, rather than invoking a variable-length fill for each.
    fn emit(items: &mut [Value], lo: i64, counts: impl Iterator<Item = (usize, u32)>) {
        let mut rest = items;
        for (offset, count) in counts {
            if count == 0 {
                continue;
            }
            let value = Value::int(lo + offset as i64).expect("key between observed immediate ints");
            if count == 1 {
                *rest.split_off_first_mut().expect("counts cover input") = value;
            } else {
                rest.split_off_mut(..count as usize).expect("counts cover input").fill(value);
            }
        }
    }
    let counts = counts.into_iter().enumerate();
    if reverse {
        emit(items, lo, counts.rev());
    } else {
        emit(items, lo, counts);
    }
    true
}

fn sort_saved(rt: &mut Rt, values: Gc<List>, key: Value, reverse: bool) -> PyResult<()> {
    let count = len(values);
    let keys = if key.is_none() {
        values
    } else {
        let keys = empty(rt)?;
        reserve(rt, keys, count)?;
        for index in 0..count {
            let value = item_at(values, index).expect("saved list length");
            let value = call::call(rt, key, &[value], Value::NONE)?;
            append(rt, keys, value)?;
        }
        keys
    };
    if count < 2 {
        return Ok(());
    }
    let order = sort_order(rt, keys);
    let values = (keys != values).then_some(values);
    let mut merge = Merge::new(rt, PyOrder(order), keys, values)?;
    // Reverse sorts stay stable by reversing, sorting forward and reversing back.
    if reverse {
        reverse_range(rt, keys, 0, count);
        if let Some(values) = values {
            reverse_range(rt, values, 0, count);
        }
    }
    let result = merge.sort(rt);
    if reverse {
        reverse_range(rt, values.unwrap_or(keys), 0, count);
    }
    result
}

/// CPython's `MAX_MINRUN`: the longest run binary insertion extends a short natural run to.
const MAX_MINRUN: usize = 64;
/// CPython's `MIN_GALLOP`: wins in a row of one run before a merge starts galloping.
const MIN_GALLOP: usize = 7;

/// How the sort compares two keys, chosen once before sorting as CPython does.
#[derive(Clone, Copy)]
enum KeyOrder {
    /// Keys of mixed types: the full protocol (`safe_object_compare`).
    Mixed,
    /// Keys that all had one type: that type's own `__lt__` first (`unsafe_object_compare`).
    SameType,
}

/// The comparison of one sort: of the keys, or, when every key is a non-empty exact tuple,
/// of their first unequal items, item 0 by `first` (`unsafe_tuple_compare`).
#[derive(Clone, Copy)]
struct SortOrder {
    keys: KeyOrder,
    tuples: Option<KeyOrder>,
}

/// CPython's pre-sort check over `keys` (at least one).
fn sort_order(rt: &Rt, keys: Gc<List>) -> SortOrder {
    // SAFETY: nothing below runs Python or changes the list.
    let items = unsafe { items_slice(&keys) };
    let nonempty_tuple = |key: Value| Gc::<Tuple>::exact(key).filter(|t| tuple::len(*t) > 0);
    let mut in_tuples = nonempty_tuple(items[0]).is_some();
    let first = match nonempty_tuple(items[0]) {
        Some(tuple) => tuple::item(tuple, 0),
        None => items[0],
    };
    let key_type = rt.type_of(first);
    let mut same = true;
    for &key in items {
        let key = if in_tuples {
            let Some(tuple) = nonempty_tuple(key) else {
                in_tuples = false;
                same = false;
                break;
            };
            tuple::item(tuple, 0)
        } else {
            key
        };
        if rt.type_of(key) != key_type {
            same = false;
            if !in_tuples {
                break;
            }
        }
    }
    let keys_order = if same {
        KeyOrder::SameType
    } else {
        KeyOrder::Mixed
    };
    let tuples = in_tuples.then(|| {
        if key_type == rt.ty(BuiltinType::Tuple) {
            KeyOrder::Mixed
        } else {
            keys_order
        }
    });
    SortOrder {
        keys: keys_order,
        tuples,
    }
}

/// The strict order a timsort ([`timsort_by`]) compares keys with.
pub trait SortLess {
    /// Find runs, size the minimum run and choose merges as CPython's original listsort
    /// did and V8's `Array.prototype.sort` (a port of it) still does: strictly descending
    /// runs, one minimum run length for the whole sort, `merge_collapse`'s run-length
    /// invariants. Otherwise as the current listsort: descending runs that keep equal
    /// items, a minimum length per run, powersort merges. A consistent order sorts the same
    /// either way; an inconsistent one (a JS comparator answering `NaN` for some pairs)
    /// gets the permutation of the chosen algorithm.
    const CLASSIC: bool = false;

    /// `x < y`. It may run user code and fail; an inconsistent answer leaves the keys in
    /// some permutation, never out of bounds.
    ///
    /// # Errors
    /// Whatever the comparison raises; the sort stops there.
    fn less(&self, rt: &mut Rt, x: Value, y: Value) -> PyResult<bool>;
}

/// Python's `<` as `list.sort` compares keys: [`SortOrder`], chosen once before sorting.
struct PyOrder(SortOrder);

impl SortLess for PyOrder {
    #[inline]
    fn less(&self, rt: &mut Rt, x: Value, y: Value) -> PyResult<bool> {
        match self.0.tuples {
            None => key_less(rt, self.0.keys, x, y),
            Some(first) => tuple_less(rt, first, x, y),
        }
    }
}

/// Sorts the private lists `keys` (and `values`, permuted in lockstep) by `order`.
///
/// The same stable, adaptive timsort as `list.sort` (natural runs, binary insertion up to
/// the minimum run, powersort merging, galloping), so a sorted or reversed input costs
/// `n - 1` comparisons.
///
/// The lists must be exact, hole-free lists of equal length that no other code can reach
/// while the sort runs (`order` can run user code, which must not see or resize them); the
/// caller keeps them reachable (rooted or conservatively scanned) for the whole call. On an
/// error the lists hold some permutation of their items.
///
/// # Errors
/// What `order` raises, or `MemoryError` for the merge scratch space.
pub fn timsort_by(
    rt: &mut Rt,
    keys: Gc<List>,
    values: Option<Gc<List>>,
    order: impl SortLess,
) -> PyResult<()> {
    debug_assert!(values.is_none_or(|values| len(values) == len(keys)));
    if len(keys) < 2 {
        return Ok(());
    }
    Merge::new(rt, order, keys, values)?.sort(rt)
}

/// `x < y` under `order` for two keys.
fn key_less(rt: &mut Rt, order: KeyOrder, x: Value, y: Value) -> PyResult<bool> {
    match order {
        KeyOrder::Mixed => sort_less(rt, x, y),
        KeyOrder::SameType if (x.is_int() && y.is_int()) || (x.is_float() && y.is_float()) => {
            sort_less(rt, x, y)
        }
        KeyOrder::SameType => compare::own_type_less(rt, x, y),
    }
}

/// `x < y` for two non-empty exact tuples: `==` finds the first unequal position; a shorter
/// prefix is smaller; position 0 compares under `first`, later ones by the full protocol.
fn tuple_less(rt: &mut Rt, first: KeyOrder, x: Value, y: Value) -> PyResult<bool> {
    let a = Gc::<Tuple>::exact(x).expect("tuple sort key");
    let b = Gc::<Tuple>::exact(y).expect("tuple sort key");
    let (a_len, b_len) = (tuple::len(a), tuple::len(b));
    let mut index = 0;
    while index < a_len && index < b_len {
        if !compare::eq(rt, tuple::item(a, index), tuple::item(b, index))? {
            break;
        }
        index += 1;
    }
    if index >= a_len || index >= b_len {
        return Ok(a_len < b_len);
    }
    let (p, q) = (tuple::item(a, index), tuple::item(b, index));
    if index == 0 {
        key_less(rt, first, p, q)
    } else {
        compare::compare_bool(rt, p, q, RichOp::Lt)
    }
}

/// Which arrays a sort position refers to: the sorted keys and values, or the merge
/// scratch space.
#[derive(Clone, Copy)]
enum Area {
    Main,
    Temp,
}

/// A pending run: `len` sorted items from `base`, and its powersort node level.
#[derive(Clone, Copy)]
struct Run {
    base: usize,
    len: usize,
    power: u32,
}

/// How a merge loop ended without an error.
enum MergeEnd {
    /// Everything left is in place but the scratch remainder copied back at the end.
    Done,
    /// One item of the scratch run is left; it belongs after (`merge_lo`) or before
    /// (`merge_hi`) the rest of the other run.
    LastOne,
}

/// The positions of a merge in progress (`merge_hi` counts down and may pass below 0).
struct MergeCursor {
    dest: isize,
    a: isize,
    b: isize,
    na: usize,
    nb: usize,
}

/// CPython's `MergeState`: the timsort of `keys` (and `values` in lockstep) over private,
/// traced lists, comparing by `order`. The scratch lists are as long as their initialised
/// storage, so the collector sees every item a merge holds only there.
struct Merge<L: SortLess> {
    order: L,
    keys: Gc<List>,
    values: Option<Gc<List>>,
    temp_keys: Gc<List>,
    temp_values: Option<Gc<List>>,
    min_gallop: usize,
    count: usize,
    pending: Vec<Run>,
    minrun_current: usize,
    minrun_shift: u32,
    minrun_mask: usize,
    /// The one minimum run length of a [`SortLess::CLASSIC`] sort.
    minrun_fixed: usize,
}

/// `ptr::copy` of `count` items: the merge loops move one item per comparison, where a
/// `memmove` call costs more than the move.
///
/// # Safety
/// As `ptr::copy`.
#[inline(always)]
const unsafe fn copy_items(src: *const Value, dst: *mut Value, count: usize) {
    // SAFETY: caller contract.
    unsafe {
        if count == 1 {
            dst.write(src.read());
        } else {
            ptr::copy(src, dst, count);
        }
    }
}

/// A merge position as an index; merge positions are never negative when used.
#[inline]
const fn at(index: isize) -> usize {
    debug_assert!(index >= 0, "negative merge position");
    index as usize
}

impl<L: SortLess> Merge<L> {
    fn new(
        rt: &mut Rt,
        order: L,
        keys: Gc<List>,
        values: Option<Gc<List>>,
    ) -> PyResult<Self> {
        let count = len(keys);
        let temp_keys = empty(rt)?;
        let temp_values = match values {
            Some(_) => Some(empty(rt)?),
            None => None,
        };
        let mut minrun_shift = 0;
        while count >> minrun_shift >= MAX_MINRUN {
            minrun_shift += 1;
        }
        // The classic minimum run: the top six bits of the length, plus one if any bit
        // below them is set (`merge_compute_minrun`, V8's `ComputeMinRunLength`).
        let minrun_fixed = (count >> minrun_shift) + usize::from(count & ((1 << minrun_shift) - 1) != 0);
        Ok(Self {
            order,
            keys,
            values,
            temp_keys,
            temp_values,
            min_gallop: MIN_GALLOP,
            count,
            pending: Vec::new(),
            minrun_current: 0,
            minrun_shift,
            minrun_mask: (1 << minrun_shift) - 1,
            minrun_fixed,
        })
    }

    /// The whole sort (`list_sort_impl` after the pre-sort check); `count >= 2`.
    fn sort(&mut self, rt: &mut Rt) -> PyResult<()> {
        let mut lo = 0;
        let mut remaining = self.count;
        while remaining > 0 {
            let mut n = if L::CLASSIC {
                self.count_run_classic(rt, lo, remaining)?
            } else {
                self.count_run(rt, lo, remaining)?
            };
            let minrun = if L::CLASSIC { self.minrun_fixed } else { self.minrun_next() };
            if n < minrun {
                let force = remaining.min(minrun);
                self.binary_sort(rt, lo, force, n)?;
                n = force;
            }
            if !L::CLASSIC {
                self.found_new_run(rt, n)?;
            }
            self.pending.push(Run {
                base: lo,
                len: n,
                power: 0,
            });
            if L::CLASSIC {
                self.merge_collapse(rt)?;
            }
            lo += n;
            remaining -= n;
        }
        self.merge_force_collapse(rt)
    }

    const fn lists(&self, area: Area) -> (Gc<List>, Option<Gc<List>>) {
        match area {
            Area::Main => (self.keys, self.values),
            Area::Temp => (self.temp_keys, self.temp_values),
        }
    }

    fn key(&self, area: Area, index: usize) -> Value {
        let (keys, _) = self.lists(area);
        debug_assert!(index < len(keys), "sort key index out of range");
        // SAFETY: sort positions lie inside the initialised storage of the private lists,
        // which no Python code can reach or resize.
        unsafe { keys.items.get().add(index).read() }
    }

    #[inline]
    fn less(&self, rt: &mut Rt, x: Value, y: Value) -> PyResult<bool> {
        self.order.less(rt, x, y)
    }

    /// Copies `count` keys (and values) from `from` in `src` to `to` in `dst`; the ranges
    /// may overlap.
    fn copy(&self, rt: &Rt, (dst, to): (Area, usize), (src, from): (Area, usize), count: usize) {
        if count == 0 {
            return;
        }
        let (dst_keys, dst_values) = self.lists(dst);
        let (src_keys, src_values) = self.lists(src);
        debug_assert!(to + count <= len(dst_keys) && from + count <= len(src_keys));
        // SAFETY: both ranges lie inside initialised storage of the private lists.
        unsafe { copy_items(src_keys.items.get().add(from), dst_keys.items.get().add(to), count) };
        barrier_items(rt, dst_keys, to..to + count);
        if let (Some(dst_values), Some(src_values)) = (dst_values, src_values) {
            // SAFETY: the value lists are as long as the key lists.
            unsafe {
                copy_items(src_values.items.get().add(from), dst_values.items.get().add(to), count);
            }
            barrier_items(rt, dst_values, to..to + count);
        }
    }

    /// Reverses `count` main items from `lo`.
    fn reverse(&self, rt: &Rt, lo: usize, count: usize) {
        reverse_range(rt, self.keys, lo, count);
        if let Some(values) = self.values {
            reverse_range(rt, values, lo, count);
        }
    }

    /// Moves the main item at `from` to `to <= from`, shifting the ones between up a slot.
    fn move_down(&self, rt: &Rt, to: usize, from: usize) {
        for list in [Some(self.keys), self.values].into_iter().flatten() {
            debug_assert!(to <= from && from < len(list));
            // SAFETY: `to..=from` lies inside the initialised storage of a private list.
            unsafe {
                let base = list.items.get();
                let item = base.add(from).read();
                ptr::copy(base.add(to), base.add(to + 1), from - to);
                base.add(to).write(item);
            }
            barrier_items(rt, list, to..from + 1);
        }
    }

    /// Makes the scratch lists hold at least `need` items (`merge_getmem`); their contents
    /// are not kept.
    fn scratch(&self, rt: &mut Rt, need: usize) -> PyResult<()> {
        for list in [Some(self.temp_keys), self.temp_values]
            .into_iter()
            .flatten()
        {
            if need <= len(list) {
                continue;
            }
            list.len.set(0);
            reserve(rt, list, need)?;
            for index in 0..need {
                // SAFETY: `reserve` made room for `need` items.
                unsafe { list.items.get().add(index).write(Value::NONE) };
            }
            list.len.set(need);
        }
        Ok(())
    }

    const fn minrun_next(&mut self) -> usize {
        self.minrun_current += self.count;
        let minrun = self.minrun_current >> self.minrun_shift;
        self.minrun_current &= self.minrun_mask;
        minrun
    }

    /// Stable binary insertion sort of the `n` main items from `lo`, of which the first
    /// `ok` are sorted (`binarysort`).
    fn binary_sort(&self, rt: &mut Rt, lo: usize, n: usize, ok: usize) -> PyResult<()> {
        for ok in ok.max(1)..n {
            let pivot = self.key(Area::Main, lo + ok);
            let (mut left, mut right) = (0, ok);
            while left < right {
                let middle = usize::midpoint(left, right);
                if self.less(rt, pivot, self.key(Area::Main, lo + middle))? {
                    right = middle;
                } else {
                    left = middle + 1;
                }
            }
            self.move_down(rt, lo + left, lo + ok);
        }
        Ok(())
    }

    /// The length of the run starting at main position `lo`, at most `remaining`, made
    /// ascending in place (`count_run`, with descending runs that may hold equal items).
    fn count_run(&self, rt: &mut Rt, lo: usize, remaining: usize) -> PyResult<usize> {
        let key = |index: usize| self.key(Area::Main, lo + index);
        let mut n = 1;
        while n < remaining {
            if self.less(rt, key(n), key(n - 1))? {
                break;
            }
            n += 1;
        }
        if n == remaining {
            return Ok(n);
        }
        if n > 1 {
            if self.less(rt, key(0), key(n - 1))? {
                return Ok(n);
            }
            self.reverse(rt, lo, n);
        }
        n += 1;
        // The most recent `equal + 1` items are all equal; they are reversed in place when
        // the descending run moves past them, so the final reversal restores their order.
        let mut equal = 0;
        while n < remaining {
            if self.less(rt, key(n), key(n - 1))? {
                if equal > 0 {
                    self.reverse(rt, lo + n - (equal + 1), equal + 1);
                    equal = 0;
                }
            } else if self.less(rt, key(n - 1), key(n))? {
                break;
            } else {
                equal += 1;
            }
            n += 1;
        }
        if equal > 0 {
            self.reverse(rt, lo + n - (equal + 1), equal + 1);
        }
        self.reverse(rt, lo, n);
        while n < remaining {
            if self.less(rt, key(n), key(n - 1))? {
                break;
            }
            n += 1;
        }
        Ok(n)
    }

    /// The length of the run starting at main position `lo`, at most `remaining`, made
    /// ascending in place: the classic `count_run` (V8's `CountAndMakeRun`), whose
    /// descending runs are strictly descending.
    fn count_run_classic(&self, rt: &mut Rt, lo: usize, remaining: usize) -> PyResult<usize> {
        if remaining == 1 {
            return Ok(1);
        }
        let key = |index: usize| self.key(Area::Main, lo + index);
        let descending = self.less(rt, key(1), key(0))?;
        let mut n = 2;
        while n < remaining && self.less(rt, key(n), key(n - 1))? == descending {
            n += 1;
        }
        if descending {
            self.reverse(rt, lo, n);
        }
        Ok(n)
    }

    /// Where `key` belongs in the `n` sorted items from `base` of `area`, left of any equal
    /// item, searching from `hint` (`gallop_left`).
    fn gallop_left(
        &self,
        rt: &mut Rt,
        key: Value,
        (area, base): (Area, usize),
        n: usize,
        hint: usize,
    ) -> PyResult<usize> {
        let item = |index: isize| self.key(area, base + at(index));
        let (n, hint) = (n as isize, hint as isize);
        let mut last = 0;
        let mut ofs = 1;
        if self.less(rt, item(hint), key)? {
            let max = n - hint;
            while ofs < max {
                if self.less(rt, item(hint + ofs), key)? {
                    last = ofs;
                    ofs = (ofs << 1) + 1;
                } else {
                    break;
                }
            }
            ofs = ofs.min(max);
            last += hint;
            ofs += hint;
        } else {
            let max = hint + 1;
            while ofs < max {
                if self.less(rt, item(hint - ofs), key)? {
                    break;
                }
                last = ofs;
                ofs = (ofs << 1) + 1;
            }
            ofs = ofs.min(max);
            (last, ofs) = (hint - ofs, hint - last);
        }
        last += 1;
        while last < ofs {
            let middle = last + ((ofs - last) >> 1);
            if self.less(rt, item(middle), key)? {
                last = middle + 1;
            } else {
                ofs = middle;
            }
        }
        Ok(at(ofs))
    }

    /// Like [`Self::gallop_left`], but right of any equal item (`gallop_right`).
    fn gallop_right(
        &self,
        rt: &mut Rt,
        key: Value,
        (area, base): (Area, usize),
        n: usize,
        hint: usize,
    ) -> PyResult<usize> {
        let item = |index: isize| self.key(area, base + at(index));
        let (n, hint) = (n as isize, hint as isize);
        let mut last = 0;
        let mut ofs = 1;
        if self.less(rt, key, item(hint))? {
            let max = hint + 1;
            while ofs < max {
                if self.less(rt, key, item(hint - ofs))? {
                    last = ofs;
                    ofs = (ofs << 1) + 1;
                } else {
                    break;
                }
            }
            ofs = ofs.min(max);
            (last, ofs) = (hint - ofs, hint - last);
        } else {
            let max = n - hint;
            while ofs < max {
                if self.less(rt, key, item(hint + ofs))? {
                    break;
                }
                last = ofs;
                ofs = (ofs << 1) + 1;
            }
            ofs = ofs.min(max);
            last += hint;
            ofs += hint;
        }
        last += 1;
        while last < ofs {
            let middle = last + ((ofs - last) >> 1);
            if self.less(rt, key, item(middle))? {
                ofs = middle;
            } else {
                last = middle + 1;
            }
        }
        Ok(at(ofs))
    }

    /// Merges the `na` main items from `a` with the `nb` from `b = a + na`, `na <= nb`,
    /// through scratch space for the first run (`merge_lo`). On an error every item is
    /// still present once.
    fn merge_lo(&mut self, rt: &mut Rt, a: usize, na: usize, b: usize, nb: usize) -> PyResult<()> {
        self.scratch(rt, na)?;
        self.copy(rt, (Area::Temp, 0), (Area::Main, a), na);
        let mut c = MergeCursor {
            dest: a as isize,
            a: 0,
            b: b as isize,
            na,
            nb,
        };
        self.copy(rt, (Area::Main, at(c.dest)), (Area::Main, at(c.b)), 1);
        c.dest += 1;
        c.b += 1;
        c.nb -= 1;
        let end = if c.nb == 0 {
            Ok(MergeEnd::Done)
        } else if c.na == 1 {
            Ok(MergeEnd::LastOne)
        } else {
            self.merge_lo_loop(rt, &mut c)
        };
        if matches!(end, Ok(MergeEnd::LastOne)) {
            self.copy(rt, (Area::Main, at(c.dest)), (Area::Main, at(c.b)), c.nb);
            self.copy(
                rt,
                (Area::Main, at(c.dest) + c.nb),
                (Area::Temp, at(c.a)),
                1,
            );
            return Ok(());
        }
        self.copy(rt, (Area::Main, at(c.dest)), (Area::Temp, at(c.a)), c.na);
        end.map(|_| ())
    }

    fn merge_lo_loop(&mut self, rt: &mut Rt, c: &mut MergeCursor) -> PyResult<MergeEnd> {
        let mut min_gallop = self.min_gallop;
        loop {
            let mut a_wins = 0;
            let mut b_wins = 0;
            loop {
                let (kb, ka) = (self.key(Area::Main, at(c.b)), self.key(Area::Temp, at(c.a)));
                if self.less(rt, kb, ka)? {
                    self.copy(rt, (Area::Main, at(c.dest)), (Area::Main, at(c.b)), 1);
                    c.dest += 1;
                    c.b += 1;
                    b_wins += 1;
                    a_wins = 0;
                    c.nb -= 1;
                    if c.nb == 0 {
                        return Ok(MergeEnd::Done);
                    }
                    if b_wins >= min_gallop {
                        break;
                    }
                } else {
                    self.copy(rt, (Area::Main, at(c.dest)), (Area::Temp, at(c.a)), 1);
                    c.dest += 1;
                    c.a += 1;
                    a_wins += 1;
                    b_wins = 0;
                    c.na -= 1;
                    if c.na == 1 {
                        return Ok(MergeEnd::LastOne);
                    }
                    if a_wins >= min_gallop {
                        break;
                    }
                }
            }
            min_gallop += 1;
            loop {
                min_gallop -= usize::from(min_gallop > 1);
                self.min_gallop = min_gallop;
                let kb = self.key(Area::Main, at(c.b));
                let k = self.gallop_right(rt, kb, (Area::Temp, at(c.a)), c.na, 0)?;
                a_wins = k;
                if k > 0 {
                    self.copy(rt, (Area::Main, at(c.dest)), (Area::Temp, at(c.a)), k);
                    c.dest += k as isize;
                    c.a += k as isize;
                    c.na -= k;
                    if c.na == 1 {
                        return Ok(MergeEnd::LastOne);
                    }
                    // Impossible for a consistent comparison, but it may not be one.
                    if c.na == 0 {
                        return Ok(MergeEnd::Done);
                    }
                }
                self.copy(rt, (Area::Main, at(c.dest)), (Area::Main, at(c.b)), 1);
                c.dest += 1;
                c.b += 1;
                c.nb -= 1;
                if c.nb == 0 {
                    return Ok(MergeEnd::Done);
                }
                let ka = self.key(Area::Temp, at(c.a));
                let k = self.gallop_left(rt, ka, (Area::Main, at(c.b)), c.nb, 0)?;
                b_wins = k;
                if k > 0 {
                    self.copy(rt, (Area::Main, at(c.dest)), (Area::Main, at(c.b)), k);
                    c.dest += k as isize;
                    c.b += k as isize;
                    c.nb -= k;
                    if c.nb == 0 {
                        return Ok(MergeEnd::Done);
                    }
                }
                self.copy(rt, (Area::Main, at(c.dest)), (Area::Temp, at(c.a)), 1);
                c.dest += 1;
                c.a += 1;
                c.na -= 1;
                if c.na == 1 {
                    return Ok(MergeEnd::LastOne);
                }
                if a_wins < MIN_GALLOP && b_wins < MIN_GALLOP {
                    break;
                }
            }
            min_gallop += 1;
            self.min_gallop = min_gallop;
        }
    }

    /// Merges the `na` main items from `a` with the `nb` from `b = a + na`, `na >= nb`,
    /// from the right, through scratch space for the second run (`merge_hi`). On an error
    /// every item is still present once.
    fn merge_hi(&mut self, rt: &mut Rt, a: usize, na: usize, b: usize, nb: usize) -> PyResult<()> {
        self.scratch(rt, nb)?;
        self.copy(rt, (Area::Temp, 0), (Area::Main, b), nb);
        let base_a = a;
        let mut c = MergeCursor {
            dest: (b + nb - 1) as isize,
            a: (a + na - 1) as isize,
            b: nb as isize - 1,
            na,
            nb,
        };
        self.copy(rt, (Area::Main, at(c.dest)), (Area::Main, at(c.a)), 1);
        c.dest -= 1;
        c.a -= 1;
        c.na -= 1;
        let end = if c.na == 0 {
            Ok(MergeEnd::Done)
        } else if c.nb == 1 {
            Ok(MergeEnd::LastOne)
        } else {
            self.merge_hi_loop(rt, base_a, &mut c)
        };
        if matches!(end, Ok(MergeEnd::LastOne)) {
            let na = c.na as isize;
            self.copy(
                rt,
                (Area::Main, at(c.dest + 1 - na)),
                (Area::Main, at(c.a + 1 - na)),
                c.na,
            );
            c.dest -= na;
            self.copy(rt, (Area::Main, at(c.dest)), (Area::Temp, at(c.b)), 1);
            return Ok(());
        }
        if c.nb > 0 {
            let start = c.dest - (c.nb as isize - 1);
            self.copy(rt, (Area::Main, at(start)), (Area::Temp, 0), c.nb);
        }
        end.map(|_| ())
    }

    fn merge_hi_loop(
        &mut self,
        rt: &mut Rt,
        base_a: usize,
        c: &mut MergeCursor,
    ) -> PyResult<MergeEnd> {
        let mut min_gallop = self.min_gallop;
        loop {
            let mut a_wins = 0;
            let mut b_wins = 0;
            loop {
                let (kb, ka) = (self.key(Area::Temp, at(c.b)), self.key(Area::Main, at(c.a)));
                if self.less(rt, kb, ka)? {
                    self.copy(rt, (Area::Main, at(c.dest)), (Area::Main, at(c.a)), 1);
                    c.dest -= 1;
                    c.a -= 1;
                    a_wins += 1;
                    b_wins = 0;
                    c.na -= 1;
                    if c.na == 0 {
                        return Ok(MergeEnd::Done);
                    }
                    if a_wins >= min_gallop {
                        break;
                    }
                } else {
                    self.copy(rt, (Area::Main, at(c.dest)), (Area::Temp, at(c.b)), 1);
                    c.dest -= 1;
                    c.b -= 1;
                    b_wins += 1;
                    a_wins = 0;
                    c.nb -= 1;
                    if c.nb == 1 {
                        return Ok(MergeEnd::LastOne);
                    }
                    if b_wins >= min_gallop {
                        break;
                    }
                }
            }
            min_gallop += 1;
            loop {
                min_gallop -= usize::from(min_gallop > 1);
                self.min_gallop = min_gallop;
                let kb = self.key(Area::Temp, at(c.b));
                let k = c.na - self.gallop_right(rt, kb, (Area::Main, base_a), c.na, c.na - 1)?;
                a_wins = k;
                if k > 0 {
                    c.dest -= k as isize;
                    c.a -= k as isize;
                    self.copy(
                        rt,
                        (Area::Main, at(c.dest + 1)),
                        (Area::Main, at(c.a + 1)),
                        k,
                    );
                    c.na -= k;
                    if c.na == 0 {
                        return Ok(MergeEnd::Done);
                    }
                }
                self.copy(rt, (Area::Main, at(c.dest)), (Area::Temp, at(c.b)), 1);
                c.dest -= 1;
                c.b -= 1;
                c.nb -= 1;
                if c.nb == 1 {
                    return Ok(MergeEnd::LastOne);
                }
                let ka = self.key(Area::Main, at(c.a));
                let k = c.nb - self.gallop_left(rt, ka, (Area::Temp, 0), c.nb, c.nb - 1)?;
                b_wins = k;
                if k > 0 {
                    c.dest -= k as isize;
                    c.b -= k as isize;
                    self.copy(
                        rt,
                        (Area::Main, at(c.dest + 1)),
                        (Area::Temp, at(c.b + 1)),
                        k,
                    );
                    c.nb -= k;
                    if c.nb == 1 {
                        return Ok(MergeEnd::LastOne);
                    }
                    // Impossible for a consistent comparison, but it may not be one.
                    if c.nb == 0 {
                        return Ok(MergeEnd::Done);
                    }
                }
                self.copy(rt, (Area::Main, at(c.dest)), (Area::Main, at(c.a)), 1);
                c.dest -= 1;
                c.a -= 1;
                c.na -= 1;
                if c.na == 0 {
                    return Ok(MergeEnd::Done);
                }
                if a_wins < MIN_GALLOP && b_wins < MIN_GALLOP {
                    break;
                }
            }
            min_gallop += 1;
            self.min_gallop = min_gallop;
        }
    }

    /// Merges pending runs `i` and `i + 1` (`merge_at`).
    fn merge_at(&mut self, rt: &mut Rt, i: usize) -> PyResult<()> {
        let Run {
            base: a, len: na, ..
        } = self.pending[i];
        let Run {
            base: b, len: nb, ..
        } = self.pending[i + 1];
        self.pending[i].len = na + nb;
        self.pending.remove(i + 1);
        // Items of the first run before the second run's first item are in place already.
        let kb = self.key(Area::Main, b);
        let k = self.gallop_right(rt, kb, (Area::Main, a), na, 0)?;
        let (a, na) = (a + k, na - k);
        if na == 0 {
            return Ok(());
        }
        // So are items of the second run after the first run's last item.
        let ka = self.key(Area::Main, a + na - 1);
        let nb = self.gallop_left(rt, ka, (Area::Main, b), nb, nb - 1)?;
        if nb == 0 {
            return Ok(());
        }
        if na <= nb {
            self.merge_lo(rt, a, na, b, nb)
        } else {
            self.merge_hi(rt, a, na, b, nb)
        }
    }

    /// Applies the powersort strategy for a new run of `n2` items (`found_new_run`).
    fn found_new_run(&mut self, rt: &mut Rt, n2: usize) -> PyResult<()> {
        let Some(&top) = self.pending.last() else {
            return Ok(());
        };
        let power = powerloop(top.base, top.len, n2, self.count);
        while self.pending.len() > 1 && self.pending[self.pending.len() - 2].power > power {
            self.merge_at(rt, self.pending.len() - 2)?;
        }
        if let Some(last) = self.pending.last_mut() {
            last.power = power;
        }
        Ok(())
    }

    /// Merges pending runs until their lengths satisfy the classic invariants
    /// (`merge_collapse` with its 2015 correction, V8's `MergeCollapse`): each run is longer
    /// than the next, and longer than the next two together.
    fn merge_collapse(&mut self, rt: &mut Rt) -> PyResult<()> {
        // Whether the three runs ending at `n` keep the second invariant.
        let established =
            |runs: &[Run], n: usize| n < 2 || runs[n - 2].len > runs[n - 1].len + runs[n].len;
        while self.pending.len() > 1 {
            let mut n = self.pending.len() - 2;
            if !established(&self.pending, n + 1) || !established(&self.pending, n) {
                if self.pending[n - 1].len < self.pending[n + 1].len {
                    n -= 1;
                }
            } else if self.pending[n].len > self.pending[n + 1].len {
                break;
            }
            self.merge_at(rt, n)?;
        }
        Ok(())
    }

    /// Merges every pending run into one (`merge_force_collapse`).
    fn merge_force_collapse(&mut self, rt: &mut Rt) -> PyResult<()> {
        while self.pending.len() > 1 {
            let mut n = self.pending.len() - 2;
            if n > 0 && self.pending[n - 1].len < self.pending[n + 1].len {
                n -= 1;
            }
            self.merge_at(rt, n)?;
        }
        Ok(())
    }
}

/// The powersort level of the run of `n1` items at `s1` followed by one of `n2` items, in a
/// list of `n` (`powerloop`).
const fn powerloop(s1: usize, n1: usize, n2: usize, n: usize) -> u32 {
    let mut result = 0;
    let mut a = 2 * s1 + n1;
    let mut b = a + n1 + n2;
    loop {
        result += 1;
        if a >= n {
            a -= n;
            b -= n;
        } else if b >= n {
            break;
        }
        a <<= 1;
        b <<= 1;
    }
    result
}

fn receiver(value: Value) -> Gc<List> {
    Gc::downcast(value).expect("list descriptor receiver")
}
fn length_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, len(receiver(this)) as i64)
}
fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    repr(rt, receiver(this))
}
fn sizeof_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let list = receiver(this);
    let bytes = typeops::allocation_size(rt, this) + list.cap.get() * size_of::<Value>();
    int::from_i64(rt, bytes as i64)
}
fn iter_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iter(rt, receiver(this))
}
fn reverse_iter_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::ListReverseIterator);
    seqiter::new(rt, ty, this)
}
fn getitem_method(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    getitem(rt, receiver(this), key)
}
fn setitem_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    setitem(rt, receiver(this), args[0], args[1])?;
    Ok(Value::NONE)
}
fn delitem_method(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    delitem(rt, receiver(this), key)?;
    Ok(Value::NONE)
}
fn contains_method(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    contains(rt, receiver(this), value).map(Value::from_bool)
}
fn append_method(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    append(rt, receiver(this), value)?;
    Ok(Value::NONE)
}
fn extend_method(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    extend(rt, receiver(this), value)?;
    Ok(Value::NONE)
}
fn clear_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    clear(rt, receiver(this))?;
    Ok(Value::NONE)
}
fn copy_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = receiver(this);
    let out = with_capacity(rt, len(source))?;
    copy_into(rt, out, source)?;
    Ok(out.value(rt))
}
fn reverse_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let list = receiver(this);
    reverse_range(rt, list, 0, len(list));
    Ok(Value::NONE)
}
fn insert_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let index = number::index_isize(rt, args[0], Some(Exc::OverflowError))?;
    insert(rt, receiver(this), index, args[1])?;
    Ok(Value::NONE)
}
fn pop_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let index = if args.is_empty() {
        -1
    } else {
        number::index_isize(rt, args[0], Some(Exc::OverflowError))?
    };
    let list = receiver(this);
    if len(list) == 0 {
        return Err(rt.raise(Exc::IndexError, "pop from empty list"));
    }
    let index = normal_index(index, len(list))
        .ok_or_else(|| rt.raise(Exc::IndexError, "pop index out of range"))?;
    let value = item_at(list, index).expect("pop index");
    delete_at(rt, list, index);
    Ok(value)
}
fn remove_method(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let list = receiver(this);
    let mut index = 0;
    while let Some(item) = item_at(list, index) {
        if compare::eq(rt, item, value)? {
            if index < len(list) {
                delete_at(rt, list, index);
            }
            return Ok(Value::NONE);
        }
        index += 1;
    }
    Err(rt.raise(Exc::ValueError, "list.remove(x): x not in list"))
}
fn count_method(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let list = receiver(this);
    let (mut count, mut index) = (0_i64, 0);
    while let Some(item) = item_at(list, index) {
        if compare::eq(rt, item, value)? {
            count += 1;
        }
        index += 1;
    }
    int::from_i64(rt, count)
}
/// Converts optional index-method bounds before consulting mutable sequence lengths.
pub(crate) fn search_bounds(rt: &mut Rt, args: &[Value]) -> PyResult<(isize, isize)> {
    let convert = |rt: &mut Rt, value: Value| {
        if !value.is_int_or_bool()
            && !value.is_bigint()
            && rt.type_of(value).slot(Slot::Index).is_none()
        {
            return Err(rt.raise(
                Exc::TypeError,
                "slice indices must be integers or have an __index__ method",
            ));
        }
        number::index_isize(rt, value, None)
    };
    let start = if args.len() > 1 {
        convert(rt, args[1])?
    } else {
        0
    };
    let stop = if args.len() > 2 {
        convert(rt, args[2])?
    } else {
        isize::MAX
    };
    Ok((start, stop))
}
fn index_method(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (start, stop) = search_bounds(rt, args)?;
    let list = receiver(this);
    let length = len(list) as isize;
    let mut index = if start < 0 {
        start.saturating_add(length).max(0) as usize
    } else {
        start as usize
    };
    let stop = if stop < 0 {
        stop.saturating_add(length).max(0) as usize
    } else {
        stop as usize
    };
    while index < stop {
        let Some(item) = item_at(list, index) else {
            break;
        };
        if compare::eq(rt, item, args[0])? {
            return int::from_i64(rt, index as i64);
        }
        index += 1;
    }
    Err(rt.raise(Exc::ValueError, "list.index(x): x not in list"))
}
fn add_method(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(other) = Gc::<List>::downcast(other) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "can only concatenate list (not \"{}\") to list",
                rt.type_name(other)
            ),
        ));
    };
    concat(rt, receiver(this), other)
}
fn iadd_method(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    extend(rt, receiver(this), other)?;
    Ok(this)
}
fn mul_method(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?;
    repeat(rt, receiver(this), count)
}

/// Allocates a new exact list containing `count` copies of `source`.
pub fn repeat(rt: &mut Rt, source: Gc<List>, count: isize) -> PyResult<Value> {
    let length = len(source);
    if count <= 0 || length == 0 {
        return Ok(empty(rt)?.value(rt));
    }
    if length == 1 {
        // SAFETY: source has one initialized item.
        let value = unsafe { source.items.get().read() };
        return Ok(from_fn(rt, count as usize, |_| value)?.value(rt));
    }
    let total = length
        .checked_mul(count as usize)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let out = with_capacity(rt, total)?;
    copy_into(rt, out, source)?;
    repeat_count(rt, out, count)?;
    Ok(out.value(rt))
}
fn imul_method(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    repeat_inplace(rt, receiver(this), count)?;
    Ok(this)
}
fn new_method(rt: &mut Rt, class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("list class");
    Ok(new_empty(rt, class)?.value(rt))
}
fn init_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<Tuple>::downcast(names).map_or(0, tuple::len);
    // `list___init__`: keywords are refused only when the class keeps list's `__new__`; a
    // subclass with its own `__new__` may pass extra keywords, which are ignored.
    let ty = rt.type_of(this);
    let list = rt.ty(BuiltinType::List);
    if keywords != 0 && (ty == list || ty.slot(Slot::New) == list.slot(Slot::New)) {
        return Err(rt.raise(Exc::TypeError, "list() takes no keyword arguments"));
    }
    let args = &args[..args.len() - keywords];
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("list expected at most 1 argument, got {}", args.len()),
        ));
    }
    clear(rt, receiver(this))?;
    if let Some(&iterable) = args.first() {
        extend(rt, receiver(this), iterable)?;
    }
    Ok(Value::NONE)
}
fn sort_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let names = Gc::<Tuple>::downcast(names);
    let count = names.map_or(0, tuple::len);
    let positional = args.len() - count;
    if args.len() > 2 {
        let kind = if positional == 0 { "keyword " } else { "" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "sort() takes at most 2 {kind}arguments ({} given)",
                args.len()
            ),
        ));
    }
    if positional != 0 {
        return Err(rt.raise(Exc::TypeError, "sort() takes no positional arguments"));
    }
    let (mut key, mut reverse) = (Value::NONE, Value::FALSE);
    for index in 0..count {
        let name = tuple::item_at(names.expect("keyword names"), index).expect("keyword index");
        let text = Gc::<Str>::downcast(name).expect("keyword string");
        let text = text.to_string();
        match text.as_str() {
            "key" => key = args[index],
            "reverse" => reverse = args[index],
            _ => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("sort() got an unexpected keyword argument '{text}'"),
                ));
            }
        }
    }
    let reverse = number::truthy(rt, reverse)?;
    sort(rt, receiver(this), key, reverse)?;
    Ok(Value::NONE)
}
macro_rules! comparisons {
    ($($function:ident: $op:ident),*) => { $(fn $function(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
        let Some(other) = Gc::<List>::downcast(other) else { return Ok(Value::NOT_IMPLEMENTED); };
        compare(rt, receiver(this), other, RichOp::$op)
    })* };
}
comparisons!(eq_method: Eq, ne_method: Ne, lt_method: Lt, le_method: Le, gt_method: Gt, ge_method: Ge);

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new_method)),
    MethodDef::method("__init__", NativeFn::Keywords(init_method)),
    MethodDef::method("__len__", NativeFn::NoArgs(length_method)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof_method)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_method)),
    MethodDef::method("__reversed__", NativeFn::NoArgs(reverse_iter_method)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem_method)).as_method_descriptor(),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: setitem_method,
        },
    ),
    MethodDef::method("__delitem__", NativeFn::OneArg(delitem_method)),
    MethodDef::method("__contains__", NativeFn::OneArg(contains_method)),
    MethodDef::method("__add__", NativeFn::OneArg(add_method)).as_sequence_slot(),
    MethodDef::method("__iadd__", NativeFn::OneArg(iadd_method)).as_sequence_slot(),
    MethodDef::method("__mul__", NativeFn::OneArg(mul_method)).as_sequence_slot(),
    MethodDef::method("__rmul__", NativeFn::OneArg(mul_method)).as_sequence_slot(),
    MethodDef::method("__imul__", NativeFn::OneArg(imul_method)).as_sequence_slot(),
    MethodDef::method("__eq__", NativeFn::OneArg(eq_method)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne_method)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt_method)),
    MethodDef::method("__le__", NativeFn::OneArg(le_method)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt_method)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge_method)),
    MethodDef::none("__hash__"),
    MethodDef::method("append", NativeFn::OneArg(append_method)),
    MethodDef::method("extend", NativeFn::OneArg(extend_method)),
    MethodDef::method("clear", NativeFn::NoArgs(clear_method)),
    MethodDef::method("copy", NativeFn::NoArgs(copy_method)),
    MethodDef::method("reverse", NativeFn::NoArgs(reverse_method)),
    MethodDef::method(
        "insert",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: insert_method,
        },
    ),
    MethodDef::method(
        "pop",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: pop_method,
        },
    ),
    MethodDef::method("remove", NativeFn::OneArg(remove_method)),
    MethodDef::method("count", NativeFn::OneArg(count_method)),
    MethodDef::method(
        "index",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: index_method,
        },
    )
    .as_intrinsic(crate::Intrinsic::SequenceIndex),
    MethodDef::method("sort", NativeFn::Keywords(sort_method)),
];

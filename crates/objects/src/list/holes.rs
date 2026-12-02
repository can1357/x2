//! JavaScript holes. Values remain ordinary Python-visible `undefined`s. Only a list
//! that has had a hole needs its bitmap: one count and one bit per capacity slot,
//! trailing its existing GC item buffer. All bits beyond `len` are zero (present), so
//! an ordinary append needs no extra work. `header.aux & JS_HOLES` means actual holes exist.

use core::ptr;

use super::{List, changed, grown_capacity, len};
use crate::{ErrArg, Exc, Gc, PyResult, Rt};
use abi::Value;

// The count and bitmap occupy Value-sized slots, independent of pointer width.
const BITS: usize = u64::BITS as usize;
/// The hole count's word, in `Value` words from the items pointer past the item capacity (after
/// the JS properties word), of a list that [`has_holes`]: what a compiled hole fill updates.
pub const COUNT_PAST_CAP: usize = 1;
/// The first bitmap word (holding the bits of items 0 to 63, bit `i % 64` set for a hole), in
/// `Value` words from the items pointer past the capacity, of a list that [`has_holes`]: what a
/// compiled hole test reads.
pub const BITMAP_PAST_CAP: usize = COUNT_PAST_CAP + 1;
const _: () = {
    assert!(size_of::<u64>() == size_of::<Value>());
    assert!(align_of::<u64>() <= align_of::<Value>());
};

/// Whether JS indexed reads need to distinguish holes from own `undefined` values.
#[inline(always)]
pub const fn has_holes(list: Gc<List>) -> bool {
    list.header().aux() & super::JS_HOLES != 0
}

/// The number of holes below the length of `list`.
pub fn hole_count(list: Gc<List>) -> usize {
    if has_holes(list) { Map::of(list).count } else { 0 }
}

/// Whether `index` is an own element, as opposed to a hole or an out-of-range index.
#[inline(always)]
pub fn has_own_index(list: Gc<List>, index: usize) -> bool {
    index < len(list) && (!has_holes(list) || !Map::of(list).get(index))
}

#[inline]
fn set_sparse(list: Gc<List>, sparse: bool) {
    let aux = (list.header().aux() & !super::JS_HOLES) | u32::from(sparse);
    // SAFETY: just this type-local header word, under the GIL (no outstanding borrow).
    unsafe { (*list.header_ptr().as_ptr()).set_aux(aux) };
}

/// The bitmap lives in the same nonmoving GC buffer as the values. No map view survives
/// a collection or list mutation other than the bit operations within `edit`.
struct Map {
    header: *mut u64,
    count: usize,
}

impl Map {
    #[inline]
    fn of(list: Gc<List>) -> Self {
        debug_assert!(list.bitmap.get());
        // SAFETY: after `cap` item words, the backing stores the optional JS properties Value,
        // then this initialized count and bitmap.
        unsafe {
            let header = list.items.get().add(list.cap.get() + COUNT_PAST_CAP).cast::<u64>();
            Self { header, count: header.read() as usize }
        }
    }

    #[inline]
    const fn word(&self, i: usize) -> *mut u64 {
        // SAFETY: callers only access indices below the buffer's capacity.
        unsafe { self.header.add(1 + i / BITS) }
    }

    const fn get(&self, i: usize) -> bool {
        // SAFETY: `word` is initialized and within this view's bitmap.
        unsafe { self.word(i).read() & (1 << (i % BITS)) != 0 }
    }

    const fn mask(&mut self, i: usize, mask: u64, hole: bool) {
        let word = self.word(i);
        // SAFETY: `word` is live and exclusively modified under the GIL.
        unsafe {
            let old = word.read();
            if hole {
                self.count += (mask & !old).count_ones() as usize;
                word.write(old | mask);
            } else {
                self.count -= (mask & old).count_ones() as usize;
                word.write(old & !mask);
            }
        }
    }

    const fn put(&mut self, i: usize, hole: bool) {
        self.mask(i, 1 << (i % BITS), hole);
    }

    fn fill(&mut self, mut start: usize, end: usize, hole: bool) {
        while start < end {
            let offset = start % BITS;
            let n = (end - start).min(BITS - offset);
            self.mask(start, (u64::MAX >> (BITS - n)) << offset, hole);
            start += n;
        }
    }

    fn copy(&mut self, src: usize, dst: usize, n: usize) {
        if src < dst {
            for i in (0..n).rev() {
                self.put(dst + i, self.get(src + i));
            }
        } else if src > dst {
            for i in 0..n {
                self.put(dst + i, self.get(src + i));
            }
        }
    }

    fn finish(self, list: Gc<List>) {
        // SAFETY: this view refers to list's current buffer; there were no safepoints.
        unsafe { self.header.write(self.count as u64) };
        set_sparse(list, self.count != 0);
    }
}

/// Installs/grows the combined backing buffer before changing any observable items. On
/// failure the old list (including its bitmap) is intact. A formerly sparse buffer with
/// a zero count can be reused without allocation when holes appear again.
pub(super) fn reserve_backing(
    rt: &mut Rt,
    list: Gc<List>,
    required: usize,
    bitmap: bool,
) -> PyResult<()> {
    let old_cap = list.cap.get();
    if required <= old_cap && (list.bitmap.get() || !bitmap && list.properties_slot().is_some()) {
        return Ok(());
    }
    let cap = if required <= old_cap { old_cap } else { grown_capacity(rt, required)? };
    let words = cap.div_ceil(BITS);
    let extra = if bitmap { 2 + words } else { 1 };
    let total = cap.checked_add(extra).ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let buffer = rt.heap_buffer::<Value>(total)?.as_ptr();
    // SAFETY: the fresh allocation has cap Value words, one JS properties word, and
    // optionally a count and `words` bitmap words. Copy only the initialized items.
    unsafe {
        if len(list) != 0 {
            ptr::copy_nonoverlapping(list.items.get(), buffer, len(list));
        }
        buffer.add(cap).write(super::js_properties(list).unwrap_or(Value::MISSING));
        if bitmap {
            let header = buffer.add(cap + COUNT_PAST_CAP).cast::<u64>();
            if list.bitmap.get() {
                let map = Map::of(list);
                let old_words = old_cap.div_ceil(BITS);
                ptr::copy_nonoverlapping(map.header, header, old_words + 1);
                header.add(1 + old_words).write_bytes(0, words - old_words);
            } else {
                header.write_bytes(0, 1 + words);
            }
        }
    }
    list.items.set(buffer);
    list.cap.set(cap);
    list.bitmap.set(bitmap);
    rt.barrier(list);
    Ok(())
}

/// JS `delete array[index]`: does not change length or shift any following index.
pub fn delete_js_index(rt: &mut Rt, list: Gc<List>, index: usize) -> PyResult<()> {
    if !has_own_index(list, index) {
        return Ok(());
    }
    reserve_backing(rt, list, len(list), true)?;
    let mut map = Map::of(list);
    // SAFETY: `index` was in range and allocation runs no Python.
    unsafe { list.items.get().add(index).write(Value::UNDEFINED) };
    map.put(index, true);
    map.finish(list);
    changed(list);
    Ok(())
}

/// Sets JavaScript `array.length`, creating absent properties (not own `undefined`s)
/// when growing. Only the committed live values are visited by GC.
pub fn resize_js(rt: &mut Rt, list: Gc<List>, length: usize) -> PyResult<()> {
    let old = len(list);
    if length <= old {
        super::truncate(list, length);
        return Ok(());
    }
    reserve_backing(rt, list, length, true)?;
    // SAFETY: storage was reserved for `length`, and the new range isn't published yet.
    unsafe { core::slice::from_raw_parts_mut(list.items.get().add(old), length - old) }.fill(Value::UNDEFINED);
    let mut map = Map::of(list);
    map.fill(old, length, true);
    map.finish(list);
    list.len.set(length);
    changed(list);
    Ok(())
}

#[inline(always)]
pub(super) fn publish(list: Gc<List>, index: usize) {
    if has_holes(list) {
        let mut map = Map::of(list);
        map.put(index, false);
        map.finish(list);
    }
}

pub(super) fn discard(list: Gc<List>) {
    if list.bitmap.get() {
        list.bitmap.set(false);
        set_sparse(list, false);
    }
}

pub(super) fn reverse(list: Gc<List>, lo: usize, hi: usize) {
    if has_holes(list) {
        let mut map = Map::of(list);
        for i in 0..(hi - lo) / 2 {
            let (a, b) = (lo + i, hi - i - 1);
            let (left, right) = (map.get(a), map.get(b));
            map.put(a, right);
            map.put(b, left);
        }
        // Swapping preserves the count.
    }
}

/// Moves the surviving tail and marks newly inserted Python/JS argument values present.
/// Any released slots become present-by-default for subsequent appends.
pub(super) fn replace(list: Gc<List>, lo: usize, hi: usize, inserted: usize) {
    if has_holes(list) {
        let old = len(list);
        let new_end = lo + inserted;
        let mut map = Map::of(list);
        map.copy(hi, new_end, old - hi);
        map.fill(lo, new_end, false);
        map.fill(new_end + old - hi, old, false);
        map.finish(list);
    }
}

pub(super) fn delete_stride(list: Gc<List>, low: usize, stride: usize, count: usize) {
    if has_holes(list) {
        let old = len(list);
        let mut map = Map::of(list);
        let mut dst = low;
        for src in low..old {
            let relative = src - low;
            if !relative.is_multiple_of(stride) || relative / stride >= count {
                map.put(dst, map.get(src));
                dst += 1;
            }
        }
        map.fill(dst, old, false);
        map.finish(list);
    }
}

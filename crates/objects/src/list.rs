//! Mutable Python sequences with traced, amortised-growth item storage.
use core::cell::Cell;
use core::ptr::{self, NonNull};

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::call;
use crate::compare::{self, RichOp};
use crate::container;
use crate::error::{ErrArg, Exc, PyResult};
use crate::int;
use crate::layout::{Gc, HeapObject, release_buffer};
use crate::names::Slot;
use crate::number;
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::seqiter;
use crate::slice::{self, Slice};
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type};
use crate::typeops;

/// A list and its exclusively owned out-of-line item buffer.
#[repr(C)]
pub struct List {
    header: GcHeader,
    len: Cell<usize>,
    cap: Cell<usize>,
    items: Cell<*mut Value>,
    sorting: Cell<bool>,
    modified: Cell<bool>,
}

// SAFETY: header first, zero-valid cells, and every initialised buffer element is traced.
unsafe impl HeapObject for List {
    const KIND: ObjKind = ObjKind::List;
    const OWNS_EXTERNAL: bool = true;
    fn trace(&self, tracer: &mut Tracer) {
        if self.len.get() != 0 {
            // SAFETY: len items are initialised in the owned buffer.
            tracer.values(unsafe { core::slice::from_raw_parts(self.items.get(), self.len.get()) });
        }
    }
    unsafe fn release(&self) -> usize {
        match NonNull::new(self.items.get()) {
            // SAFETY: buffer was allocated with this capacity and is exclusively owned.
            Some(buffer) => unsafe { release_buffer(buffer, self.cap.get()) },
            None => 0,
        }
    }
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

/// Copies an already rooted slice into a new exact list.
pub fn from_slice(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    let list = empty(rt)?;
    reserve(rt, list, values.len())?;
    if !values.is_empty() {
        // SAFETY: fresh buffer has capacity for all source values; they do not overlap.
        unsafe { ptr::copy_nonoverlapping(values.as_ptr(), list.items.get(), values.len()) };
        list.len.set(values.len());
        rt.barrier(list);
    }
    Ok(list.value(rt))
}

/// Returns the current list length without invoking Python.
#[inline]
pub fn len(list: Gc<List>) -> usize {
    list.len.get()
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

fn changed(list: Gc<List>) {
    if list.sorting.get() {
        list.modified.set(true);
    }
}

fn reserve(rt: &mut Rt, list: Gc<List>, required: usize) -> PyResult<()> {
    if required <= list.cap.get() {
        return Ok(());
    }
    if required > isize::MAX as usize / size_of::<Value>() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    let cap = required
        .checked_add(required / 8)
        .and_then(|n| n.checked_add(6))
        .map(|n| n & !3)
        .filter(|&n| n <= isize::MAX as usize / size_of::<Value>())
        .unwrap_or(required);
    let buffer = match NonNull::new(list.items.get()) {
        // SAFETY: list exclusively owns its allocation of cap items.
        Some(old) => unsafe { rt.buffer_resize(old, list.cap.get(), cap)? },
        None => rt.buffer_alloc(cap)?,
    };
    list.items.set(buffer.as_ptr());
    list.cap.set(cap);
    changed(list);
    Ok(())
}

/// Appends one value, growing storage geometrically.
pub fn append(rt: &mut Rt, list: Gc<List>, value: Value) -> PyResult<()> {
    let length = len(list);
    let required = length
        .checked_add(1)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, required)?;
    // SAFETY: reserve provided the slot, and no Python ran between length and store.
    unsafe { list.items.get().add(length).write(value) };
    list.len.set(required);
    rt.barrier(list);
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
    rt.barrier(list);
    changed(list);
    Ok(())
}

/// Extends a list from any iterable, preserving values yielded before an exception.
pub fn extend(rt: &mut Rt, list: Gc<List>, iterable: Value) -> PyResult<()> {
    if let Some(other) = Gc::<List>::exact(iterable) {
        return copy_into(rt, list, other);
    }
    if let Some(other) = Gc::<Tuple>::exact(iterable) {
        let count = tuple::len(other);
        let old = len(list);
        let total = old
            .checked_add(count)
            .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        reserve(rt, list, total)?;
        for index in 0..count {
            // SAFETY: reserve covers the full appended range; tuple reads cannot run Python.
            unsafe {
                list.items
                    .get()
                    .add(old + index)
                    .write(tuple::item(other, index));
            };
        }
        list.len.set(total);
        rt.barrier(list);
        if count != 0 {
            changed(list);
        }
        return Ok(());
    }
    let iterator = container::iter(rt, iterable)?;
    extend_iterator(rt, list, iterable, iterator)
}

/// Extends from an already acquired iterator, preserving the iterable's length-hint protocol.
pub(crate) fn extend_iterator(
    rt: &mut Rt,
    list: Gc<List>,
    iterable: Value,
    iterator: Value,
) -> PyResult<()> {
    let hint = container::length_hint(rt, iterable, 8)? as usize;
    let required = len(list)
        .checked_add(hint)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, required)?;
    while let Some(value) = container::next(rt, iterator)? {
        append(rt, list, value)?;
    }
    Ok(())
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

fn slice_parts(
    rt: &mut Rt,
    list: Gc<List>,
    key: Gc<Slice>,
) -> PyResult<(isize, isize, isize, usize)> {
    let (start, stop, step) = slice::unpack(rt, key)?;
    Ok(slice::normalize(start, stop, step, len(list)))
}

/// Gets one item or a copied slice.
pub fn getitem(rt: &mut Rt, list: Gc<List>, key: Value) -> PyResult<Value> {
    if let Some(key) = Gc::<Slice>::downcast(key) {
        let (start, _, step, count) = slice_parts(rt, list, key)?;
        let result = empty(rt)?;
        reserve(rt, result, count)?;
        for offset in 0..count {
            let index = (start as i128 + offset as i128 * step as i128) as usize;
            let value = item_at(list, index).expect("normalised slice in bounds");
            append(rt, result, value)?;
        }
        return Ok(result.value(rt));
    }
    let index = subscript(rt, key, "list")?;
    let index = normal_index(index, len(list))
        .ok_or_else(|| rt.raise(Exc::IndexError, "list index out of range"))?;
    Ok(item_at(list, index).expect("checked list index"))
}

fn assign_slice(
    rt: &mut Rt,
    list: Gc<List>,
    key: Gc<Slice>,
    replacement: Option<Value>,
) -> PyResult<()> {
    // Conversion of the slice runs before iteration of the RHS, like CPython.
    let (start, stop, step) = slice::unpack(rt, key)?;
    let saved = empty(rt)?;
    if let Some(replacement) = replacement {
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
        if stop != old {
            // SAFETY: both source and destination fit the resized buffer, and may overlap.
            unsafe {
                ptr::copy(
                    list.items.get().add(stop),
                    list.items.get().add(start + inserted),
                    old - stop,
                );
            };
        }
        if inserted != 0 {
            // SAFETY: saved is a distinct list with inserted initialised values.
            unsafe {
                ptr::copy_nonoverlapping(saved.items.get(), list.items.get().add(start), inserted);
            };
        }
        list.len.set(new_len);
    } else if replacement.is_some() {
        for offset in 0..count {
            let index = (start as i128 + offset as i128 * step as i128) as usize;
            let value = item_at(saved, offset).expect("equal slice lengths");
            // SAFETY: adjusted extended slice is in bounds.
            unsafe { list.items.get().add(index).write(value) };
        }
    } else if count != 0 {
        let low = if step < 0 {
            start as i128 + (count - 1) as i128 * step as i128
        } else {
            start as i128
        };
        let stride = (step as i128).abs();
        let mut write = 0;
        for read in 0..old {
            let relative = read as i128 - low;
            let selected =
                relative >= 0 && relative % stride == 0 && relative / stride < count as i128;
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
    }
    rt.barrier(list);
    if count != 0 || inserted != 0 {
        changed(list);
    }
    Ok(())
}

/// Assigns an item or any contiguous/extended slice.
pub fn setitem(rt: &mut Rt, list: Gc<List>, key: Value, value: Value) -> PyResult<()> {
    if let Some(key) = Gc::<Slice>::downcast(key) {
        return assign_slice(rt, list, key, Some(value));
    }
    let index = subscript(rt, key, "list")?;
    let index = normal_index(index, len(list))
        .ok_or_else(|| rt.raise(Exc::IndexError, "list assignment index out of range"))?;
    // SAFETY: index is in the current buffer and no callback intervenes.
    unsafe { list.items.get().add(index).write(value) };
    rt.barrier(list);
    changed(list);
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

fn delete_at(rt: &Rt, list: Gc<List>, index: usize) {
    let old = len(list);
    // SAFETY: index < old; the overlapping tail is initialised and stays in bounds.
    unsafe {
        ptr::copy(
            list.items.get().add(index + 1),
            list.items.get().add(index),
            old - index - 1,
        );
    };
    list.len.set(old - 1);
    rt.barrier(list);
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
            if matches!(op, RichOp::Eq | RichOp::Ne) {
                return Ok(Value::from_bool(op == RichOp::Ne));
            }
            // CPython fetches the pair again after __eq__, because it can mutate either list.
            if let (Some(x), Some(y)) = (item_at(a, index), item_at(b, index)) {
                return compare::rich_compare(rt, x, y, op);
            }
            return Ok(Value::from_bool(op.holds(len(a).cmp(&len(b)))));
        }
        index += 1;
    }
}

/// Concatenates two lists into a new exact list.
pub fn concat(rt: &mut Rt, a: Gc<List>, b: Gc<List>) -> PyResult<Value> {
    let total = len(a)
        .checked_add(len(b))
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let out = empty(rt)?;
    reserve(rt, out, total)?;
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
        rt.barrier(output);
        changed(output);
    }
    Ok(())
}

fn clear(rt: &mut Rt, list: Gc<List>) {
    let old = list.items.replace(ptr::null_mut());
    let cap = list.cap.replace(0);
    list.len.set(0);
    if let Some(old) = NonNull::new(old) {
        changed(list);
        // SAFETY: detached allocation is exclusively owned and no longer traced.
        unsafe { rt.buffer_free(old, cap) };
    }
}

fn repeat_inplace(rt: &mut Rt, list: Gc<List>, multiplier: Value) -> PyResult<()> {
    let count = number::index_isize(rt, multiplier, Some(Exc::OverflowError))?;
    repeat_count(rt, list, count)
}

fn repeat_count(rt: &mut Rt, list: Gc<List>, count: isize) -> PyResult<()> {
    if count <= 0 {
        clear(rt, list);
        return Ok(());
    }
    let old = len(list);
    let total = old
        .checked_mul(count as usize)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    reserve(rt, list, total)?;
    for index in old..total {
        // SAFETY: old > 0 whenever this loop runs; reserve covers the output.
        unsafe {
            let value = list.items.get().add(index % old).read();
            list.items.get().add(index).write(value);
        }
    }
    list.len.set(total);
    rt.barrier(list);
    if total != old {
        changed(list);
    }
    Ok(())
}

/// Stable bottom-up merge sort with keys held in traced temporary lists.
pub fn sort(rt: &mut Rt, list: Gc<List>, key: Value, reverse: bool) -> PyResult<()> {
    if len(list) == 0 || (key.is_none() && len(list) == 1) {
        return Ok(());
    }
    let values = empty(rt)?;
    // Transfer ownership, so comparisons observe an empty list without hiding its old values.
    values.items.set(list.items.replace(ptr::null_mut()));
    values.cap.set(list.cap.replace(0));
    values.len.set(list.len.replace(0));
    rt.barrier(values);
    let prior_sorting = list.sorting.replace(true);
    let prior_modified = list.modified.replace(false);
    let result = sort_saved(rt, values, key, reverse);
    let modified = list.modified.get();
    clear(rt, list);
    list.items.set(values.items.replace(ptr::null_mut()));
    list.cap.set(values.cap.replace(0));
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
    let work_values = empty(rt)?;
    copy_into(rt, work_values, values)?;
    let work_keys = if key.is_none() {
        work_values
    } else {
        let work_keys = empty(rt)?;
        copy_into(rt, work_keys, keys)?;
        work_keys
    };
    let mut width = 1;
    while width < count {
        let mut base = 0;
        while base < count {
            let mid = base.saturating_add(width).min(count);
            let end = mid.saturating_add(width).min(count);
            let (mut left, mut right) = (base, mid);
            for out in base..end {
                let take_right = if left == mid {
                    true
                } else if right == end {
                    false
                } else {
                    let x = item_at(keys, right).expect("right key");
                    let y = item_at(keys, left).expect("left key");
                    // Choosing the left item on ties preserves stability in either direction.
                    if reverse {
                        compare::compare_bool(rt, y, x, RichOp::Lt)?
                    } else {
                        compare::compare_bool(rt, x, y, RichOp::Lt)?
                    }
                };
                let source = if take_right {
                    let i = right;
                    right += 1;
                    i
                } else {
                    let i = left;
                    left += 1;
                    i
                };
                let value = item_at(values, source).expect("merge value");
                let key = item_at(keys, source).expect("merge key");
                // SAFETY: output indexes lie in preinitialised, fixed-length work buffers.
                unsafe { work_values.items.get().add(out).write(value) };
                rt.barrier(work_values);
                if work_keys != work_values {
                    // SAFETY: same fixed-size work buffer invariant as the value store.
                    unsafe { work_keys.items.get().add(out).write(key) };
                    rt.barrier(work_keys);
                }
            }
            base = end;
        }
        // SAFETY: buffers are distinct, fully initialised, and count values long.
        unsafe { ptr::copy_nonoverlapping(work_values.items.get(), values.items.get(), count) };
        rt.barrier(values);
        if keys != values {
            // SAFETY: separate, fully initialised key buffers of the same count.
            unsafe { ptr::copy_nonoverlapping(work_keys.items.get(), keys.items.get(), count) };
            rt.barrier(keys);
        }
        width = width.saturating_mul(2);
    }
    Ok(())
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
    clear(rt, receiver(this));
    Ok(Value::NONE)
}
fn copy_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let out = empty(rt)?;
    copy_into(rt, out, receiver(this))?;
    Ok(out.value(rt))
}
fn reverse_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let list = receiver(this);
    let length = len(list);
    for index in 0..length / 2 {
        // SAFETY: both positions are initialised, with no intervening callback.
        unsafe {
            ptr::swap(
                list.items.get().add(index),
                list.items.get().add(length - index - 1),
            );
        }
    }
    rt.barrier(list);
    if length > 1 {
        changed(list);
    }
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
    let out = if count <= 0 {
        empty(rt)?.value(rt)
    } else {
        copy_method(rt, this)?
    };
    repeat_count(rt, receiver(out), count)?;
    Ok(out)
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
    if !names.is_none() && Gc::<Tuple>::downcast(names).is_some_and(|t| tuple::len(t) != 0) {
        return Err(rt.raise(Exc::TypeError, "list() takes no keyword arguments"));
    }
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("list expected at most 1 argument, got {}", args.len()),
        ));
    }
    clear(rt, receiver(this));
    if let Some(&iterable) = args.first() {
        extend(rt, receiver(this), iterable)?;
    }
    Ok(Value::NONE)
}
fn sort_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let names = Gc::<Tuple>::downcast(names);
    let count = names.map_or(0, tuple::len);
    let positional = args.len() - count;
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
                    format!("'{text}' is an invalid keyword argument for sort()"),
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
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem_method)),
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
    ),
    MethodDef::method("sort", NativeFn::Keywords(sort_method)),
];

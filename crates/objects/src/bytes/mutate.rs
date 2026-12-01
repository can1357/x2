//! Subscripts and mutation, with conversion callbacks completed before buffer access.

use core::hint::black_box;
use core::iter::successors;
use core::ptr::{self, NonNull};
use core::slice::from_raw_parts_mut;

use abi::Value;

use crate::slice::{self, Slice};
use crate::string::Str;
use crate::{BuiltinType, Exc, Gc, PyResult, Rt, Slot, TypeFlags, int, number};

use super::{
    ByteArray, Collect, View, array_new, build, byte, check_exports, check_resize, iterable_bytes,
    receiver, reserve, ssize,
};

fn array(this: Value) -> Gc<ByteArray> {
    Gc::<ByteArray>::downcast(this).expect("array receiver")
}
fn normalized(index: isize, len: usize) -> Option<usize> {
    let index = if index < 0 {
        len.checked_sub(index.unsigned_abs())?
    } else {
        index as usize
    };
    (index < len).then_some(index)
}
fn index_arg(rt: &mut Rt, this: Value, key: Value) -> PyResult<isize> {
    if !key.is_int_or_bool() && !key.is_bigint() && rt.type_of(key).slot(Slot::Index).is_none() {
        let name = if matches!(receiver(this), View::Array(_)) {
            "bytearray"
        } else {
            "byte"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{name} indices must be integers or slices, not {}",
                rt.type_name(key)
            ),
        ));
    }
    number::index_isize(rt, key, Some(Exc::IndexError))
}
fn positions(start: isize, step: isize, count: usize, len: usize) -> impl Iterator<Item = usize> {
    successors(Some(start), move |i| i.checked_add(step))
        .take(count)
        .filter_map(move |i| usize::try_from(i).ok().filter(|n| *n < len))
}
pub(super) fn getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    if let Some(slice) = Gc::<Slice>::downcast(key) {
        let (start, stop, step) = slice::unpack(rt, slice)?;
        let (start, _, step, count) = slice::normalize(start, stop, step, receiver(this).len());
        let view = receiver(this);
        if step == 1 {
            // A contiguous slice (`normalize` clamps `start` into range when `count > 0`).
            let start = start.max(0) as usize;
            return super::result_like(rt, this, &view.data()[start..start + count]);
        }
        return build(rt, this, count, |out| {
            for (slot, index) in out
                .iter_mut()
                .zip(positions(start, step, count, view.len()))
            {
                *slot = view.data()[index];
            }
        });
    }
    let index = if key.is_int_or_bool() && let Ok(index) = isize::try_from(key.as_int()) {
        index
    } else {
        index_arg(rt, this, key)?
    };
    let view = receiver(this);
    let Some(index) = normalized(index, view.len()) else {
        let msg = if matches!(view, View::Array(_)) {
            "bytearray index out of range"
        } else {
            "index out of range"
        };
        return Err(rt.raise(Exc::IndexError, msg));
    };
    Ok(Value::int(i64::from(view.data()[index])).expect("byte fits"))
}
/// `b[key] = value`; `from_frame` as for [`delitem`].
pub(super) fn setitem(rt: &mut Rt, this: Value, args: &[Value], from_frame: bool) -> PyResult<Value> {
    let obj = array(this);
    let key = args[0];
    let value = args[1];
    // The slice assignments that change the size, which check exports: certified ones
    // collect obsolete views first. The replacement is a rooted argument's content or a Rust
    // buffer; past the conversions the body holds nothing else.
    let certify = |rt: &mut Rt, bounds: (isize, isize, isize, usize), replacement: usize| {
        let (start, stop, step, _) = bounds;
        let resizes = if step == 1 {
            (stop.max(start) - start) as usize != replacement
        } else {
            replacement == 0
        };
        if resizes {
            // SAFETY: as above; the certificate is the dispatch's.
            unsafe { super::check_exports_from_frame(rt, obj, from_frame) }
        } else {
            Ok(())
        }
    };
    if let Some(slice) = Gc::<Slice>::downcast(key) {
        let (start, stop, step) = slice::unpack(rt, slice)?;
        if let Some(other) = Gc::<ByteArray>::downcast(value).filter(|v| *v != obj) {
            // CPython takes a distinct bytearray's native contents, even for a subclass.
            let bounds = slice::normalize(start, stop, step, obj.len.get());
            certify(rt, bounds, View::Array(other).data().len())?;
            let result = assign_slice(rt, obj, bounds, View::Array(other).data());
            black_box(other);
            result?;
            return Ok(Value::NONE);
        }
        if value.is_int_or_bool()
            || value.is_bigint()
            || value.is_float()
            || rt.type_of(value).slot(Slot::Int).is_some()
            || rt.type_of(value).slot(Slot::Float).is_some()
            || rt.type_of(value).slot(Slot::Index).is_some()
            || Gc::<Str>::downcast(value).is_some()
        {
            return Err(rt.raise(
                Exc::TypeError,
                "can assign only bytes, buffers, or iterables of ints in range(0, 256)",
            ));
        }
        if rt.is_exact(value, BuiltinType::Bytes) {
            let (start, stop, step) = slice::unpack(rt, slice)?;
            let bounds = slice::normalize(start, stop, step, obj.len.get());
            certify(rt, bounds, receiver(value).data().len())?;
            assign_slice(rt, obj, bounds, receiver(value).data())?;
        } else {
            // Self-assignment needs a snapshot before the second index conversion.
            let replacement = iterable_bytes(rt, value, Collect::Array)?;
            let (start, stop, step) = slice::unpack(rt, slice)?;
            let bounds = slice::normalize(start, stop, step, obj.len.get());
            certify(rt, bounds, replacement.len())?;
            assign_slice(rt, obj, bounds, &replacement)?;
        }
        return Ok(Value::NONE);
    }
    let index = index_arg(rt, this, key)?;
    let b = byte(rt, value)?;
    let Some(index) = normalized(index, obj.len.get()) else {
        return Err(rt.raise(Exc::IndexError, "bytearray index out of range"));
    };
    // SAFETY: current index is in bounds and there are no remaining callbacks.
    unsafe { obj.data.get().add(index).write(b) };
    Ok(Value::NONE)
}
fn assign_slice(
    rt: &mut Rt,
    obj: Gc<ByteArray>,
    (start, stop, step, count): (isize, isize, isize, usize),
    replacement: &[u8],
) -> PyResult<()> {
    if step == 1 {
        return splice(
            rt,
            obj,
            start as usize,
            stop.max(start) as usize,
            replacement,
        );
    }
    if replacement.is_empty() {
        return delete_selected(rt, obj, start, step, count);
    }
    if replacement.len() != count {
        return Err(rt.raise(
            Exc::ValueError,
            format_args!(
                "attempt to assign bytes of size {} to extended slice of size {count}",
                replacement.len()
            ),
        ));
    }
    for (i, &b) in positions(start, step, count, obj.len.get()).zip(replacement) {
        // SAFETY: the bounds reflect the current length after all callbacks.
        unsafe { obj.data.get().add(i).write(b) };
    }
    Ok(())
}

/// Rebuilds a nonempty, substantially smaller payload without changing the old one on OOM.
fn rebuild_shorter(
    rt: &mut Rt,
    obj: Gc<ByteArray>,
    len: usize,
    fill: impl FnOnce(*mut u8),
) -> PyResult<()> {
    let cap = len + 1;
    let base = rt.buffer_alloc::<u8>(cap)?.as_ptr();
    fill(base);
    obj.replace_storage(rt, base, cap);
    obj.set_len(len);
    Ok(())
}

/// Applies a shrinking splice after the export check. Prefix splices consume headroom;
/// the unread suffix and its NUL stay in place. When occupancy falls below a quarter,
/// release excess storage rather than keeping a large allocation for a small remainder.
fn shrink_splice(
    rt: &mut Rt,
    obj: Gc<ByteArray>,
    start: usize,
    stop: usize,
    replacement: &[u8],
    len: usize,
) -> PyResult<()> {
    if len == 0 {
        obj.discard(rt);
        return Ok(());
    }
    let old_len = obj.len.get();
    let data = obj.data.get();
    let cap = obj.cap.get();
    if len < cap / 4 {
        let head = data.addr() - obj.base.get().addr();
        if stop == old_len && head <= len {
            // A tail-only shrink can retain the window at its current offset. Bound the
            // retained dead prefix too; otherwise rebuild from the small live spans.
            let base = NonNull::new(obj.base.get()).expect("nonempty window has storage");
            let new_cap = head + len + 1;
            // SAFETY: the retained prefix fits; failure does not change the allocation.
            let base = unsafe { rt.buffer_resize(base, cap, new_cap)? };
            obj.base.set(base.as_ptr());
            obj.cap.set(new_cap);
            // SAFETY: head is within the resized allocation.
            obj.data.set(unsafe { base.as_ptr().add(head) });
        } else {
            return rebuild_shorter(rt, obj, len, |dest| {
                // SAFETY: the three source spans remain valid until copying finishes;
                // dest is a fresh len + 1 byte allocation.
                unsafe {
                    ptr::copy_nonoverlapping(data, dest, start);
                    ptr::copy_nonoverlapping(
                        replacement.as_ptr(),
                        dest.add(start),
                        replacement.len(),
                    );
                    ptr::copy_nonoverlapping(
                        data.add(stop),
                        dest.add(start + replacement.len()),
                        old_len - stop,
                    );
                }
            });
        }
    }
    if stop == old_len {
        obj.set_len(len);
    } else if start == 0 {
        // SAFETY: consume the removed bytes; the logical end and NUL do not change.
        obj.data.set(unsafe { data.add(old_len - len) });
        obj.len.set(len);
    } else {
        // SAFETY: both spans are in the current window. Move the NUL along with the tail.
        unsafe {
            ptr::copy(
                data.add(stop),
                data.add(start + replacement.len()),
                old_len - stop + 1,
            );
        }
        obj.len.set(len);
    }
    write_replacement(obj, start, replacement);
    Ok(())
}

fn write_replacement(obj: Gc<ByteArray>, start: usize, replacement: &[u8]) {
    if !replacement.is_empty() {
        // SAFETY: replacement is independent of the now-sized destination.
        unsafe {
            ptr::copy_nonoverlapping(
                replacement.as_ptr(),
                obj.data.get().add(start),
                replacement.len(),
            );
        }
    }
}

fn splice(
    rt: &mut Rt,
    obj: Gc<ByteArray>,
    start: usize,
    stop: usize,
    replacement: &[u8],
) -> PyResult<()> {
    let old_len = obj.len.get();
    let len = (old_len - (stop - start))
        .checked_add(replacement.len())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    if len < old_len {
        check_exports(rt, obj)?;
        return shrink_splice(rt, obj, start, stop, replacement, len);
    }
    if len > old_len {
        reserve(rt, obj, len)?;
        if stop != old_len {
            // SAFETY: reserve provided room for the right shift.
            unsafe {
                let data = obj.data.get();
                ptr::copy(
                    data.add(stop),
                    data.add(start + replacement.len()),
                    old_len - stop,
                );
            }
        }
        obj.set_len(len);
    }
    write_replacement(obj, start, replacement);
    Ok(())
}

fn delete_selected(
    rt: &mut Rt,
    obj: Gc<ByteArray>,
    start: isize,
    step: isize,
    count: usize,
) -> PyResult<()> {
    check_exports(rt, obj)?;
    let (start, step) = if step < 0 && count != 0 {
        (
            (start as i128 + step as i128 * (count - 1) as i128) as isize,
            step.saturating_neg(),
        )
    } else {
        (start, step)
    };
    let old_len = obj.len.get();
    if count == 0 {
        return Ok(());
    }
    if step == 1 {
        let start = start as usize;
        return splice(rt, obj, start, start + count, &[]);
    }
    let len = old_len - count;
    if len == 0 {
        obj.discard(rt);
        return Ok(());
    }
    let data = obj.data.get();
    let retain = |dest: *mut u8| {
        let mut selected = positions(start, step, count, old_len).peekable();
        let mut write = 0;
        for read in 0..old_len {
            if selected.peek() == Some(&read) {
                selected.next();
            } else {
                // SAFETY: dest is fresh or equals data, with write <= read.
                unsafe { dest.add(write).write(data.add(read).read()) };
                write += 1;
            }
        }
    };
    if len < obj.cap.get() / 4 {
        rebuild_shorter(rt, obj, len, retain)
    } else {
        retain(data);
        obj.set_len(len);
        Ok(())
    }
}

/// `del b[key]`; `from_frame` certifies a direct call from a bytecode call window or slow
/// path ([`crate::descr::call_slot_from_frame`]), as for [`resize`].
pub(super) fn delitem(rt: &mut Rt, this: Value, key: Value, from_frame: bool) -> PyResult<Value> {
    let obj = array(this);
    // SAFETY (each check below): past the key's conversion this body holds only its
    // receiver and Rust integers; the certificate is the dispatch's.
    if let Some(slice) = Gc::<Slice>::downcast(key) {
        let (start, stop, step) = slice::unpack(rt, slice)?;
        let (start, stop, step, count) = slice::normalize(start, stop, step, obj.len.get());
        if step == 1 {
            let start = (start.max(0) as usize).min(obj.len.get());
            let stop = (stop.max(start as isize) as usize).min(obj.len.get());
            if start != stop {
                // SAFETY: as above.
                unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
                splice(rt, obj, start, stop, &[])?;
            }
        } else {
            // SAFETY: as above.
            unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
            delete_selected(rt, obj, start, step, count)?;
        }
    } else {
        let index = index_arg(rt, this, key)?;
        let Some(index) = normalized(index, obj.len.get()) else {
            return Err(rt.raise(Exc::IndexError, "bytearray index out of range"));
        };
        // SAFETY: as above.
        unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
        splice(rt, obj, index, index + 1, &[])?;
    }
    Ok(Value::NONE)
}
/// `bytearray.append(item)`; `from_frame` as for [`resize`].
pub(super) fn append(rt: &mut Rt, this: Value, item: Value, from_frame: bool) -> PyResult<Value> {
    let b = byte(rt, item)?;
    let obj = array(this);
    let n = obj.len.get();
    let Some(needed) = n.checked_add(1) else {
        return Err(rt.raise(Exc::MemoryError, ""));
    };
    // SAFETY: past `item.__index__()` this body holds only its receiver and a byte; the
    // certificate is the dispatch's.
    unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    reserve(rt, obj, needed)?;
    // SAFETY: reserve ensures room and no callbacks intervene.
    unsafe { obj.data.get().add(n).write(b) };
    obj.set_len(needed);
    Ok(Value::NONE)
}
pub(super) fn trace_append(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[item] = args else {
        return None;
    };
    // With exports the resize may be refused: the trace declines, so the interpreter's
    // certified call collects obsolete views first (ADR 0120).
    (names.is_none() && item.is_int_or_bool() && !super::has_exports(this))
        .then(|| append(rt, this, item, false))
}

/// `bytearray.extend(items)`; `from_frame` as for [`resize`].
pub(super) fn extend(rt: &mut Rt, this: Value, items: Value, from_frame: bool) -> PyResult<Value> {
    let obj = array(this);
    if items == this {
        if obj.len.get() != 0 {
            // SAFETY: this body holds only its receiver; the certificate is the dispatch's.
            unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
        }
        repeat_array(rt, obj, 2)?;
        return Ok(Value::NONE);
    }
    if rt.is_exact(items, BuiltinType::Bytes) || rt.is_exact(items, BuiltinType::ByteArray) {
        if super::len(items).is_some_and(|len| len != 0) {
            // SAFETY: the bytes to append live in `items`, an argument the call window
            // roots; nothing else is held. The certificate is the dispatch's.
            unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
        }
        extend_buffer(rt, obj, items, Some(obj.len.get()))?;
        return Ok(Value::NONE);
    }
    if super::has_buffer(rt, items)? {
        // Unlike +=, extend fixes its insertion position before acquiring the buffer.
        extend_buffer(rt, obj, items, Some(obj.len.get()))?;
        return Ok(Value::NONE);
    }
    // CPython's `bytearray_extend` rewords two `TypeError`s: an object that is not
    // iterable, and a `str` (iterable, but of strings).
    let iterable = {
        let ty = rt.type_of(items);
        ty.slot(Slot::Iter).is_some_and(|method| !method.is_none())
            || ty.slot(Slot::GetItem).is_some()
    };
    if !iterable {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("can't extend bytearray with {}", rt.type_name(items)),
        ));
    }
    let data = match iterable_bytes(rt, items, Collect::Extend) {
        Err(_) if rt.has_type_flags(items, TypeFlags::STR_SUBCLASS) && rt.catch(Exc::TypeError) => {
            return Err(rt.raise(Exc::TypeError, "expected iterable of integers; got: 'str'"));
        }
        other => other?,
    };
    let n = obj.len.get();
    if !data.is_empty() {
        // SAFETY: the collected bytes are a Rust vector; past the iteration this body holds
        // only its receiver and argument. The certificate is the dispatch's.
        unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    }
    splice(rt, obj, n, n, &data)?;
    Ok(Value::NONE)
}
/// `b += items` (`sq_inplace_concat`); `from_frame` as for [`delitem`].
pub(super) fn iadd(rt: &mut Rt, this: Value, items: Value, from_frame: bool) -> PyResult<Value> {
    let obj = array(this);
    if (rt.is_exact(items, BuiltinType::Bytes)
        || (rt.is_exact(items, BuiltinType::ByteArray) && items != this))
        && super::len(items).is_some_and(|len| len != 0)
    {
        // SAFETY: the bytes to append live in the rooted argument; nothing else is held.
        // The certificate is the dispatch's.
        unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    }
    extend_buffer(rt, obj, items, None)?;
    Ok(this)
}

pub(super) fn append_data(rt: &mut Rt, obj: Gc<ByteArray>, data: &[u8]) -> PyResult<()> {
    let pos = obj.len.get();
    let room = obj.cap.get() - (obj.data.get().addr() - obj.base.get().addr());
    // Never exported and the bytes and terminator fit after the window: no resize check or
    // reservation is needed, as `reserve` would find.
    if !data.is_empty() && obj.exports.get().is_null() && pos + data.len() < room {
        // SAFETY: the window has room for `data` and the terminator past `pos`; `data`
        // belongs to another object (callers exclude `obj` itself), so it cannot overlap.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), obj.data.get().add(pos), data.len()) };
        obj.set_len(pos + data.len());
        return Ok(());
    }
    splice(rt, obj, pos, pos, data)
}

/// Keep an export (including a Python-provided alias of obj) pinned through the splice.
fn extend_buffer(
    rt: &mut Rt,
    obj: Gc<ByteArray>,
    items: Value,
    insert_at: Option<usize>,
) -> PyResult<()> {
    if rt.is_exact(items, BuiltinType::Bytes)
        || (rt.is_exact(items, BuiltinType::ByteArray) && items != obj.value(rt))
    {
        let result = append_data(rt, obj, receiver(items).data());
        black_box(items);
        return result;
    }
    let Ok(pin) = crate::buffer::get(rt, items, super::BufferFlags::SIMPLE)
        .map(crate::buffer::BufferView::detach)
    else {
        rt.clear_exception();
        return Err(if insert_at.is_some() {
            rt.raise(
                Exc::TypeError,
                format_args!("can't set bytearray slice from {}", rt.type_name(items)),
            )
        } else {
            rt.raise(
                Exc::TypeError,
                format_args!(
                    "can't concat {} to {}",
                    rt.type_name(items),
                    rt.type_name(obj.value(rt))
                ),
            )
        });
    };
    let pos = insert_at.unwrap_or(usize::MAX).min(obj.len.get());
    let span = pin.as_raw().expect("SIMPLE requires a contiguous buffer");
    // SAFETY: the pin roots the exporter and prevents resizing. Nonempty aliases of obj
    // fail the export check before splice writes; an empty insertion does not write.
    let result = splice(rt, obj, pos, pos, unsafe { span.as_slice() });
    pin.release(rt);
    result
}
/// `b *= count` (`sq_inplace_repeat`); `from_frame` as for [`delitem`].
pub(super) fn imul(rt: &mut Rt, this: Value, count: Value, from_frame: bool) -> PyResult<Value> {
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?.max(0) as usize;
    let obj = array(this);
    // Only a representable size change checks exports (an overflow is a `MemoryError`).
    if obj
        .len
        .get()
        .checked_mul(count)
        .is_some_and(|len| isize::try_from(len).is_ok() && len != obj.len.get())
    {
        // SAFETY: past the conversion this body holds only its receiver and Rust integers;
        // the certificate is the dispatch's.
        unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    }
    repeat_array(rt, obj, count)?;
    Ok(this)
}
fn repeat_array(rt: &mut Rt, obj: Gc<ByteArray>, count: usize) -> PyResult<()> {
    let n = obj.len.get();
    let len = n
        .checked_mul(count)
        .filter(|n| isize::try_from(*n).is_ok())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    if len != n {
        reserve(rt, obj, len)?;
        if len == 0 {
            obj.discard(rt);
        } else {
            // SAFETY: the reserved window holds `len` bytes, its first `n` initialised.
            unsafe { super::fill_repeated(obj.data.get(), len, n) };
            obj.set_len(len);
        }
    }
    Ok(())
}
/// `bytearray.insert(index, item)`; `from_frame` as for [`resize`].
pub(super) fn insert(rt: &mut Rt, this: Value, args: &[Value], from_frame: bool) -> PyResult<Value> {
    let index = ssize(rt, args[0])?;
    let b = byte(rt, args[1])?;
    let obj = array(this);
    // SAFETY: past the conversions this body holds only its receiver and Rust integers;
    // the certificate is the dispatch's.
    unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    let len = obj.len.get();
    let index = if index < 0 {
        len.saturating_sub(index.unsigned_abs())
    } else {
        (index as usize).min(len)
    };
    splice(rt, obj, index, index, &[b])?;
    Ok(Value::NONE)
}
/// `bytearray.pop([index])`; `from_frame` as for [`resize`].
pub(super) fn pop(rt: &mut Rt, this: Value, args: &[Value], from_frame: bool) -> PyResult<Value> {
    let index = if args.is_empty() {
        -1
    } else {
        ssize(rt, args[0])?
    };
    let obj = array(this);
    if obj.len.get() == 0 {
        return Err(rt.raise(Exc::IndexError, "pop from empty bytearray"));
    }
    let Some(index) = normalized(index, obj.len.get()) else {
        return Err(rt.raise(Exc::IndexError, "pop index out of range"));
    };
    // SAFETY: past the conversion this body holds only its receiver and Rust integers; the
    // certificate is the dispatch's.
    unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    // SAFETY: validated current index.
    let b = unsafe { obj.data.get().add(index).read() };
    splice(rt, obj, index, index + 1, &[])?;
    Ok(Value::int(i64::from(b)).expect("byte fits"))
}
/// `bytearray.remove(item)`; `from_frame` as for [`resize`].
pub(super) fn remove(rt: &mut Rt, this: Value, item: Value, from_frame: bool) -> PyResult<Value> {
    let b = byte(rt, item)?;
    let obj = array(this);
    let view = receiver(this);
    let Some(index) = view.data().iter().position(|&x| x == b) else {
        return Err(rt.raise(Exc::ValueError, "value not found in bytearray"));
    };
    // SAFETY: past the conversion this body holds only its receiver and Rust integers; the
    // certificate is the dispatch's.
    unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    splice(rt, obj, index, index + 1, &[])?;
    Ok(Value::NONE)
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn reverse(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let obj = array(this);
    let len = obj.len.get();
    if len != 0 {
        // SAFETY: unique mutator access; no callbacks, and all len bytes are initialized.
        unsafe { from_raw_parts_mut(obj.data.get(), len) }.reverse();
    }
    Ok(Value::NONE)
}
/// `bytearray.clear()`; `from_frame` as for [`resize`].
pub(super) fn clear(rt: &mut Rt, this: Value, from_frame: bool) -> PyResult<Value> {
    let obj = array(this);
    if obj.len.get() != 0 {
        // SAFETY: this body holds only its receiver; the certificate is the dispatch's.
        unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    }
    check_resize(rt, obj, 0)?;
    obj.discard(rt);
    Ok(Value::NONE)
}
/// `bytearray.resize(size)`; `from_frame` certifies a direct call from a bytecode call
/// window ([`crate::typeobj::NativeFn::OneArgWithFrameOrigin`]).
pub(super) fn resize(rt: &mut Rt, this: Value, size: Value, from_frame: bool) -> PyResult<Value> {
    let n = ssize(rt, size)?;
    if n < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format_args!("Can only resize to positive sizes, got {n}"),
        ));
    }
    let n = n as usize;
    let obj = array(this);
    let old = obj.len.get();
    if n == old {
        return Ok(Value::NONE);
    }
    // SAFETY: past `size.__index__()` this body holds only its receiver and Rust integers;
    // the certificate is the dispatch's.
    unsafe { super::check_exports_from_frame(rt, obj, from_frame) }?;
    if n > old {
        reserve(rt, obj, n)?;
        // SAFETY: newly exposed bytes lie inside capacity and contain no references.
        unsafe { ptr::write_bytes(obj.data.get().add(old), 0, n - old) };
        obj.set_len(n);
    } else {
        check_exports(rt, obj)?;
        shrink_splice(rt, obj, n, old, &[], n)?;
    }
    Ok(Value::NONE)
}
pub(super) fn copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = array_new(rt, rt.ty(BuiltinType::ByteArray), receiver(this).data());
    black_box(this);
    result
}
pub(super) fn alloc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, array(this).cap.get() as i64)
}
/// `bytearray.take_bytes(n=None, /)`: removes the first `n` bytes (all when `None`; a
/// negative `n` counts from the end) and returns them as `bytes`.
pub(super) fn take_bytes(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let obj = array(this);
    let size = obj.len.get();
    let count = match args.first().copied() {
        None => size,
        Some(n) if n.is_none() => size,
        Some(n) => {
            let n = if n.is_int() && let Ok(index) = isize::try_from(n.as_int()) {
                index
            } else {
                if rt.type_of(n).slot(Slot::Index).is_none() {
                    return Err(rt.raise(Exc::TypeError, "n must be an integer or None"));
                }
                number::index_isize(rt, n, Some(Exc::IndexError))?
            };
            let size = obj.len.get();
            let adjusted = if n < 0 { n + size as isize } else { n };
            if adjusted < 0 || adjusted as usize > size {
                return Err(rt.raise(
                    Exc::IndexError,
                    format_args!("can't take {adjusted} bytes outside size {size}"),
                ));
            }
            adjusted as usize
        }
    };
    let size = obj.len.get();
    check_exports(rt, obj)?;
    let result = super::from_bytes(rt, &View::Array(obj).data()[..count])?;
    if count != 0 {
        shrink_splice(rt, obj, 0, count, &[], size - count)?;
    }
    black_box(obj);
    Ok(result)
}

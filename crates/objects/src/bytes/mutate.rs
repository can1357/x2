//! Subscripts and mutation, with conversion callbacks completed before buffer access.

use core::hint::black_box;
use core::iter::successors;
use core::ptr;
use core::slice::from_raw_parts_mut;

use abi::Value;

use crate::slice::{self, Slice};
use crate::string::Str;
use crate::{BuiltinType, Exc, Gc, PyResult, Rt, Slot, TypeFlags, int, number};

use super::{
    ByteArray, Collect, View, array_new, buffer, build, byte, check_exports, check_resize,
    iterable_bytes, receiver, reserve, shrink, ssize,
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
            return build(rt, this, count, |out| {
                out.copy_from_slice(&view.data()[start..start + count]);
            });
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
    let index = index_arg(rt, this, key)?;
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
pub(super) fn setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let obj = array(this);
    let key = args[0];
    let value = args[1];
    if let Some(slice) = Gc::<Slice>::downcast(key) {
        let (start, stop, step) = slice::unpack(rt, slice)?;
        let initial = slice::normalize(start, stop, step, obj.len.get());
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
        let replacement = iterable_bytes(rt, value, Collect::Array)?;
        let (start, stop, step, count) =
            if Gc::<ByteArray>::downcast(value).is_some_and(|v| v != obj) {
                initial
            } else {
                let (start, stop, step) = slice::unpack(rt, slice)?;
                slice::normalize(start, stop, step, obj.len.get())
            };
        if step != 1 && replacement.is_empty() {
            delete_selected(rt, obj, start, step, count)?;
            shrink(rt, obj)?;
        } else if step == 1 {
            let start = (start.max(0) as usize).min(obj.len.get());
            let stop = (stop.max(start as isize) as usize).min(obj.len.get());
            splice(rt, obj, start, stop, &replacement)?;
        } else {
            if replacement.len() != count {
                return Err(rt.raise(
                    Exc::ValueError,
                    format_args!(
                        "attempt to assign bytes of size {} to extended slice of size {count}",
                        replacement.len()
                    ),
                ));
            }
            for (i, &b) in positions(start, step, count, obj.len.get()).zip(&replacement) {
                // SAFETY: positions revalidated against current length after all callbacks.
                unsafe { obj.data.get().add(i).write(b) };
            }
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
fn splice(
    rt: &mut Rt,
    obj: Gc<ByteArray>,
    start: usize,
    stop: usize,
    replacement: &[u8],
) -> PyResult<()> {
    let old_len = obj.len.get();
    let len = old_len
        .checked_sub(stop - start)
        .and_then(|n| n.checked_add(replacement.len()))
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    reserve(rt, obj, len)?;
    // SAFETY: current capacity covers the new length; overlapping tail movement uses copy.
    unsafe {
        if old_len > stop {
            ptr::copy(
                obj.data.get().add(stop),
                obj.data.get().add(start + replacement.len()),
                old_len - stop,
            );
        }
        if !replacement.is_empty() {
            ptr::copy_nonoverlapping(
                replacement.as_ptr(),
                obj.data.get().add(start),
                replacement.len(),
            );
        }
    }
    obj.len.set(len);
    if len < old_len {
        shrink(rt, obj)?;
    }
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
    let mut selected = positions(start, step, count, obj.len.get()).peekable();
    let mut write = 0;
    for read in 0..obj.len.get() {
        if selected.peek() == Some(&read) {
            selected.next();
        } else {
            // SAFETY: read is in bounds and write <= read; no callbacks occur.
            unsafe {
                obj.data
                    .get()
                    .add(write)
                    .write(obj.data.get().add(read).read());
            };
            write += 1;
        }
    }
    obj.len.set(write);
    Ok(())
}

pub(super) fn delitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let obj = array(this);
    if let Some(slice) = Gc::<Slice>::downcast(key) {
        let (start, stop, step) = slice::unpack(rt, slice)?;
        let (start, stop, step, count) = slice::normalize(start, stop, step, obj.len.get());
        if step == 1 {
            let start = (start.max(0) as usize).min(obj.len.get());
            let stop = (stop.max(start as isize) as usize).min(obj.len.get());
            if start != stop {
                splice(rt, obj, start, stop, &[])?;
            }
        } else {
            delete_selected(rt, obj, start, step, count)?;
            shrink(rt, obj)?;
        }
    } else {
        let index = index_arg(rt, this, key)?;
        let Some(index) = normalized(index, obj.len.get()) else {
            return Err(rt.raise(Exc::IndexError, "bytearray index out of range"));
        };
        splice(rt, obj, index, index + 1, &[])?;
    }
    Ok(Value::NONE)
}
pub(super) fn append(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let b = byte(rt, item)?;
    let obj = array(this);
    let n = obj.len.get();
    let Some(needed) = n.checked_add(1) else {
        return Err(rt.raise(Exc::MemoryError, ""));
    };
    reserve(rt, obj, needed)?;
    // SAFETY: reserve ensures room and no callbacks intervene.
    unsafe { obj.data.get().add(n).write(b) };
    obj.len.set(n + 1);
    Ok(Value::NONE)
}
pub(super) fn extend(rt: &mut Rt, this: Value, items: Value) -> PyResult<Value> {
    if super::has_buffer(rt, items)? {
        iadd(rt, this, items)?;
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
    let obj = array(this);
    let n = obj.len.get();
    splice(rt, obj, n, n, &data)?;
    Ok(Value::NONE)
}
pub(super) fn iadd(rt: &mut Rt, this: Value, items: Value) -> PyResult<Value> {
    let view = buffer(rt, items)?;
    let obj = array(this);
    let n = obj.len.get();
    if items == this {
        let data = iterable_bytes(rt, items, Collect::Array)?;
        splice(rt, obj, n, n, &data)?;
    } else {
        let result = splice(rt, obj, n, n, view.data());
        black_box(view);
        result?;
    }
    Ok(this)
}
pub(super) fn imul(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?.max(0) as usize;
    let obj = array(this);
    let n = obj.len.get();
    let len = n
        .checked_mul(count)
        .filter(|n| isize::try_from(*n).is_ok())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    if len == n {
        return Ok(this);
    }
    reserve(rt, obj, len)?;
    if n != 0 {
        for i in 1..count {
            // SAFETY: destination chunks do not overlap the initialized first chunk.
            unsafe { ptr::copy_nonoverlapping(obj.data.get(), obj.data.get().add(i * n), n) };
        }
    }
    obj.len.set(len);
    shrink(rt, obj)?;
    Ok(this)
}
pub(super) fn insert(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let index = ssize(rt, args[0])?;
    let b = byte(rt, args[1])?;
    let obj = array(this);
    let len = obj.len.get();
    let index = if index < 0 {
        len.saturating_sub(index.unsigned_abs())
    } else {
        (index as usize).min(len)
    };
    splice(rt, obj, index, index, &[b])?;
    Ok(Value::NONE)
}
pub(super) fn pop(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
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
    // SAFETY: validated current index.
    let b = unsafe { obj.data.get().add(index).read() };
    splice(rt, obj, index, index + 1, &[])?;
    Ok(Value::int(i64::from(b)).expect("byte fits"))
}
pub(super) fn remove(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let b = byte(rt, item)?;
    let obj = array(this);
    let view = receiver(this);
    let Some(index) = view.data().iter().position(|&x| x == b) else {
        return Err(rt.raise(Exc::ValueError, "value not found in bytearray"));
    };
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
pub(super) fn clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let obj = array(this);
    check_resize(rt, obj, 0)?;
    obj.len.set(0);
    shrink(rt, obj)?;
    Ok(Value::NONE)
}
pub(super) fn resize(rt: &mut Rt, this: Value, size: Value) -> PyResult<Value> {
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
    reserve(rt, obj, n)?;
    if n > old {
        // SAFETY: newly exposed bytes lie inside capacity and contain no references.
        unsafe { ptr::write_bytes(obj.data.get().add(old), 0, n - old) };
    }
    obj.len.set(n);
    shrink(rt, obj)?;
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
            if rt.type_of(n).slot(Slot::Index).is_none() {
                return Err(rt.raise(Exc::TypeError, "n must be an integer or None"));
            }
            let n = number::index_isize(rt, n, Some(Exc::IndexError))?;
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
    let taken = receiver(this).data()[..count].to_vec();
    let result = super::from_bytes(rt, &taken)?;
    // SAFETY: both ranges lie inside the array's `size` initialized bytes, `ptr::copy`
    // allows them to overlap, and no callback runs between the length read and the move.
    unsafe { ptr::copy(obj.data.get().add(count), obj.data.get(), size - count) };
    obj.len.set(size - count);
    shrink(rt, obj)?;
    Ok(result)
}

//! Memoryview subscripts and writes, with conversion callbacks completed before raw access.

use core::ptr;

use abi::Value;

use crate::slice::Slice;
use crate::tuple::{self, Tuple};
use crate::{Exc, Gc, PyResult, Raised, Rt, Slot, number, slice};

use super::{
    BufferExport, BufferFlags, MemoryView, Order, element, from_visible_export, receiver,
    with_export,
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Access {
    Read,
    Write,
}

enum Selection {
    Element(isize),
    View(Value, Value, BufferExport),
}

fn indexable(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || value.is_bigint() || rt.type_of(value).slot(Slot::Index).is_some()
}

fn invalid(rt: &mut Rt) -> Raised {
    rt.raise(Exc::TypeError, "memoryview: invalid slice key")
}

fn slice_assignment(rt: &mut Rt) -> Raised {
    rt.raise(
        Exc::NotImplementedError,
        "memoryview slice assignments are currently restricted to ndim = 1",
    )
}

fn dimension_index(
    rt: &mut Rt,
    view: &MemoryView,
    key: Value,
    dimension: usize,
) -> PyResult<usize> {
    let index = if key.is_int_or_bool() && let Ok(index) = isize::try_from(key.as_int()) {
        index
    } else {
        let index = number::index_isize(rt, key, Some(Exc::IndexError))?;
        view.live(rt)?; // __index__ can release the view.
        index
    };
    let length = view.export.shape[dimension] as isize;
    let index = if index < 0 {
        index.saturating_add(length)
    } else {
        index
    };
    if index < 0 || index >= length {
        return Err(rt.raise(
            Exc::IndexError,
            format!("index out of bounds on dimension {}", dimension + 1),
        ));
    }
    Ok(index as usize)
}

fn selection(rt: &mut Rt, this: Value, key: Value, access: Access) -> PyResult<Selection> {
    let view = receiver(&this);
    view.live(rt)?;
    let ndim = view.export.shape.len();
    if ndim == 1 && key.is_int_or_bool() {
        let index = dimension_index(rt, view, key, 0)?;
        return Ok(Selection::Element(
            view.export.offset + index as isize * view.export.strides[0],
        ));
    }
    if ndim == 0 {
        if let Some(tuple) = Gc::<Tuple>::downcast(key)
            && tuple::len(tuple) == 0
        {
            return Ok(Selection::Element(view.export.offset));
        }
        if key.is_ellipsis() {
            return Ok(if access == Access::Read {
                Selection::View(view.owner.get(), view.visible.get(), view.export.clone())
            } else {
                Selection::Element(view.export.offset)
            });
        }
        return Err(rt.raise(Exc::TypeError, "invalid indexing of 0-dim memory"));
    }
    if let Some(slice) = Gc::<Slice>::downcast(key) {
        if access == Access::Write && ndim != 1 {
            return Err(slice_assignment(rt));
        }
        // Reads create a pinned subview before converting slice bounds. Writes do not:
        // CPython permits a bound's __index__ to release and resize the destination.
        let mut export = if access == Access::Read {
            Some(view.export.clone())
        } else {
            None
        };
        let owner = view.owner.get();
        let visible = view.visible.get();
        let (start, _, step, count) = slice::resolve(rt, slice, view.export.shape[0])?;
        if access == Access::Write {
            view.live(rt)?;
            export = Some(view.export.clone());
        }
        let mut export = export.expect("selected view");
        narrow(&mut export, start, step, count);
        return Ok(Selection::View(owner, visible, export));
    }
    if let Some(tuple) = Gc::<Tuple>::downcast(key) {
        // `is_multiindex`, then `is_multislice`, as `memory_subscript`/`memory_ass_sub`.
        let count = tuple::len(tuple);
        let all_indices = (0..count).all(|i| indexable(rt, tuple::item(tuple, i)));
        if !all_indices {
            if count != 0
                && (0..count).all(|i| Gc::<Slice>::downcast(tuple::item(tuple, i)).is_some())
            {
                return Err(if access == Access::Read {
                    rt.raise(
                        Exc::NotImplementedError,
                        "multi-dimensional slicing is not implemented",
                    )
                } else {
                    slice_assignment(rt)
                });
            }
            return Err(invalid(rt));
        }
        if count < ndim {
            return Err(rt.raise(Exc::NotImplementedError, "sub-views are not implemented"));
        }
        if count > ndim {
            return Err(rt.raise(
                Exc::TypeError,
                format!("cannot index {ndim}-dimension view with {count}-element tuple"),
            ));
        }
        let mut offset = view.export.offset;
        for dimension in 0..count {
            let index = dimension_index(rt, view, tuple::item(tuple, dimension), dimension)?;
            offset += index as isize * view.export.strides[dimension];
        }
        return Ok(Selection::Element(offset));
    }
    if !indexable(rt, key) {
        return Err(invalid(rt));
    }
    if ndim > 1 {
        return Err(rt.raise(
            Exc::NotImplementedError,
            if access == Access::Read {
                "multi-dimensional sub-views are not implemented"
            } else {
                "sub-views are not implemented"
            },
        ));
    }
    let index = dimension_index(rt, view, key, 0)?;
    Ok(Selection::Element(
        view.export.offset + index as isize * view.export.strides[0],
    ))
}

/// Narrows the first dimension of `export` to the `count` elements from `start` by `step`.
fn narrow(export: &mut BufferExport, start: isize, step: isize, count: usize) {
    if count != 0 {
        export.offset = export
            .offset
            .wrapping_add(start.wrapping_mul(export.strides[0]));
    }
    export.shape[0] = count;
    export.strides[0] = export.strides[0].wrapping_mul(step);
    export.nbytes = export.shape.iter().product::<usize>() * export.itemsize;
}

/// `this[slice]` of a live view with dimensions, for a slice whose parts are small ints or
/// `None`: no conversion callback can run, so the subview is built straight from the parent,
/// sharing its acquisition. `None` leaves every other case to [`selection`].
fn plain_slice(rt: &mut Rt, this: Value, slice: Gc<Slice>) -> Option<PyResult<Value>> {
    let view = receiver(&this);
    let (start, stop, step) = slice::parts(slice);
    let plain = |part: Value| part.is_int() || part.is_none();
    if view.released.get()
        || view.export.shape.is_empty()
        || !(plain(start) && plain(stop) && plain(step))
    {
        return None;
    }
    let (start, stop, step) = match slice::unpack_parts(rt, start, stop, step) {
        Ok(bounds) => bounds,
        Err(error) => return Some(Err(error)),
    };
    let (start, _, step, count) = slice::normalize(start, stop, step, view.export.shape[0]);
    let mut export = view.export.clone();
    narrow(&mut export, start, step, count);
    Some(from_visible_export(
        rt,
        view.owner.get(),
        view.visible.get(),
        export,
    ))
}

pub(super) fn getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    if let Some(slice) = Gc::<Slice>::downcast(key)
        && let Some(result) = plain_slice(rt, this, slice)
    {
        return result;
    }
    match selection(rt, this, key, Access::Read)? {
        Selection::View(owner, visible, export) => from_visible_export(rt, owner, visible, export),
        Selection::Element(offset) => {
            let view = receiver(&this);
            view.live(rt)?;
            let format = element::supported(rt, &view.export.format)?;
            // SAFETY: the converted index was bounds-checked and the live view pins storage.
            unsafe { element::unpack(rt, format, view.export.data.as_ptr().offset(offset)) }
        }
    }
}

pub(super) fn ordinal(rt: &mut Rt, this: Value, index: usize) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    let format = element::supported(rt, &view.export.format)?;
    // SAFETY: callers keep index below the logical element count; live view owns the lease.
    unsafe {
        element::unpack(
            rt,
            format,
            view.export
                .data
                .as_ptr()
                .offset(view.export.element_offset(index, Order::C)),
        )
    }
}

pub(super) fn setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    if view.export.readonly {
        return Err(rt.raise(Exc::TypeError, "cannot modify read-only memory"));
    }
    let key = args[0];
    let value = args[1];
    match selection(rt, this, key, Access::Write)? {
        Selection::Element(offset) => {
            let format = element::supported(rt, &view.export.format)?;
            let data = element::pack(rt, format, value)?;
            view.live(rt)?;
            // SAFETY: callbacks completed and the view is still live; one converted element
            // fits the indexed location, and the stack-local data cannot overlap it.
            unsafe {
                ptr::copy_nonoverlapping(
                    data.as_ptr(),
                    view.export.data.as_ptr().offset(offset),
                    format.size(),
                );
            };
        }
        Selection::View(_, _, target) => {
            if target.shape.len() != 1 {
                return Err(rt.raise(
                    Exc::NotImplementedError,
                    "memoryview slice assignments are currently restricted to ndim = 1",
                ));
            }
            with_export(rt, value, BufferFlags::FULL_RO, |rt, source| {
                view.live(rt)?;
                let left_format = target.format.strip_prefix('@').unwrap_or(&target.format);
                let right_format = source.format.strip_prefix('@').unwrap_or(&source.format);
                if target.shape != source.shape
                    || target.itemsize != source.itemsize
                    || left_format != right_format
                {
                    return Err(rt.raise(
                        Exc::ValueError,
                        "memoryview assignment: lvalue and rvalue have different structures",
                    ));
                }
                if target.contiguous(Order::C) && source.contiguous(Order::C) {
                    // SAFETY: both leases pin spans of the same byte length; copy is memmove and
                    // deliberately supports aliasing source/destination views of one exporter.
                    unsafe {
                        ptr::copy(
                            source.data.as_ptr().offset(source.offset),
                            target.data.as_ptr().offset(target.offset),
                            target.nbytes,
                        );
                    };
                } else {
                    let data = source.copy(rt, Order::C)?;
                    for index in 0..target.elements() {
                        // SAFETY: the gathered source is independent of the target, and every
                        // strided destination element is covered by the pinned export contract.
                        unsafe {
                            ptr::copy_nonoverlapping(
                                data.as_ptr().add(index * target.itemsize),
                                target
                                    .data
                                    .as_ptr()
                                    .offset(target.element_offset(index, Order::C)),
                                target.itemsize,
                            );
                        };
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(Value::NONE)
}

// Do not cache an export address in a trace: aliases may mutate it, and release
// invalidates it even when the receiver and index have not changed.
pub(super) fn trace_getitem(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[key] = args else { return None };
    (names.is_none() && key.is_int()).then(|| getitem(rt, this, key))
}

pub(super) fn trace_setitem(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[key, value] = args else { return None };
    let numeric = value.is_int_or_bool() || value.is_float();
    (names.is_none() && key.is_int() && numeric).then(|| setitem(rt, this, args))
}

pub(super) fn delitem(rt: &mut Rt, this: Value, _key: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    // CPython's `memory_ass_sub` checks read-only views before rejecting deletion.
    if view.export.readonly {
        return Err(rt.raise(Exc::TypeError, "cannot modify read-only memory"));
    }
    Err(rt.raise(Exc::TypeError, "cannot delete memory"))
}

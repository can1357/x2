//! The Python memoryview namespace and its argument/shape rules.

use std::rc::Rc;

use abi::{Value, rooted};

use crate::list::{self, List};
use crate::string::Str;
use crate::tuple::{self, Tuple};
use crate::{
    Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, TypeFlags, attribute, call, compare,
    hashing, int, intern, number, seqiter, string,
};

use super::{
    BufferExport, BufferFlags, ExportCounter, MemoryView, Order, acquire, element,
    from_visible_export, indexing, memoryview, receiver,
};

fn new(rt: &mut Rt, _cls: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let bound = int::bind(rt, "memoryview", ["object"], 0, 1, 1, args, names)?;
    memoryview(rt, bound[0])
}

fn repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    string::from_str(
        rt,
        &format!(
            "<{}memory at 0x{:x}>",
            if view.released.get() { "released " } else { "" },
            this.addr()
        ),
    )
}

fn len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    let Some(&length) = view.export.shape.first() else {
        return Err(rt.raise(Exc::TypeError, "0-dim memory has no length"));
    };
    int::from_i128(rt, length as i128)
}

fn trace_len(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    (names.is_none() && args.is_empty()).then(|| len(rt, this))
}

fn iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    if view.export.shape.is_empty() {
        return Err(rt.raise(Exc::TypeError, "invalid indexing of 0-dim memory"));
    }
    seqiter::new_sequence_iterator(rt, this)
}

fn object(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    Ok(view.visible.get())
}
fn readonly(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    Ok(Value::from_bool(view.export.readonly))
}
fn nbytes(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    int::from_i128(rt, view.export.nbytes as i128)
}
fn itemsize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    int::from_i128(rt, view.export.itemsize as i128)
}
fn ndim(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    int::from_i64(rt, view.export.shape.len() as i64)
}
fn format(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    string::from_str(rt, &view.export.format)
}
fn c_contiguous(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    Ok(Value::from_bool(view.export.contiguous(Order::C)))
}
fn f_contiguous(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    Ok(Value::from_bool(view.export.contiguous(Order::F)))
}
fn contiguous(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    Ok(Value::from_bool(
        view.export.contiguous(Order::C) || view.export.contiguous(Order::F),
    ))
}

fn numbers(rt: &mut Rt, values: impl ExactSizeIterator<Item = i128>) -> PyResult<Value> {
    let count = values.len();
    rooted(rt, count, |rt, slots| {
        for (slot, value) in slots.cells().iter().zip(values) {
            slot.set(int::from_i128(rt, value)?);
        }
        tuple::from_slice(rt, slots)
    })
}

fn shape(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    numbers(rt, view.export.shape.iter().map(|&n| n as i128))
}
fn strides(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    numbers(rt, view.export.strides.iter().map(|&n| n as i128))
}
fn suboffsets(rt: &mut Rt, this: Value) -> PyResult<Value> {
    receiver(&this).live(rt)?;
    Ok(rt.shared.get_mut().consts.empty_tuple)
}

fn release_view(rt: &mut Rt, this: Value) -> PyResult<()> {
    let view = receiver(&this);
    if view.released.get() {
        return Ok(());
    }
    let python = !view.export.python.is_empty();
    let shared = view
        .export
        .lease
        .borrow()
        .as_ref()
        .is_some_and(|lease| Rc::strong_count(lease) > 1);
    if view.active_exports() != 0 || (shared && python) {
        // A tracing runtime may still own an unreachable slice/export temporary. Reclaim
        // those before explicit release, which fails while views of this one remain, and
        // before a Python exporter's `__release_buffer__` would run in CPython. A native
        // exporter's pins held by dead slices need no collection here: its resize checks
        // collect before refusing (`ExportCounter::held`).
        rt.collect();
    }
    let count = view.active_exports();
    if count != 0 {
        return Err(rt.raise(
            Exc::BufferError,
            format!(
                "memoryview has {count} exported buffer{}",
                if count == 1 { "" } else { "s" }
            ),
        ));
    }
    view.released.set(true);
    view.export.release(rt);
    view.owner.set_immediate(Value::NONE);
    view.visible.set_immediate(Value::NONE);
    // A released view has nothing left to finalize.
    rt.unregister_finalizer(this);
    if python {
        rt.collect();
    }
    Ok(())
}
/// The finalizer of a registered memoryview found dead (`crate::finalize`): releases its
/// export as `release()` does, so a Python exporter's `__release_buffer__` runs once the last
/// view sharing the export is gone. No export-count check and no collections: the collector
/// already found the view, and every view made from it, unreachable.
pub fn finalize(rt: &mut Rt, this: Value) {
    let view = receiver(&this);
    if view.released.replace(true) {
        return;
    }
    view.export.release(rt);
    view.owner.set_immediate(Value::NONE);
    view.visible.set_immediate(Value::NONE);
}
pub(super) fn release(rt: &mut Rt, this: Value) -> PyResult<Value> {
    release_view(rt, this)?;
    Ok(Value::NONE)
}
fn enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    receiver(&this).live(rt)?;
    Ok(this)
}
fn exit(rt: &mut Rt, this: Value, _args: &[Value]) -> PyResult<Value> {
    release(rt, this)
}

fn toreadonly(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    let mut export = view.export.clone();
    export.readonly = true;
    from_visible_export(rt, view.owner.get(), view.visible.get(), export)
}

fn order_argument(rt: &mut Rt, value: Value) -> PyResult<Option<Gc<Str>>> {
    if value.is_missing() || value.is_none() {
        return Ok(None);
    }
    Gc::<Str>::downcast(value).map(Some).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "tobytes() argument 'order' must be str or None, not {}",
                rt.type_name(value)
            ),
        )
    })
}

fn order(rt: &mut Rt, text: Option<Gc<Str>>, export: &BufferExport) -> PyResult<Order> {
    let Some(text) = text else {
        return Ok(Order::C);
    };
    match text.to_string().as_str() {
        "C" => Ok(Order::C),
        "F" => Ok(Order::F),
        "A" => Ok(if export.contiguous(Order::F) {
            Order::F
        } else {
            Order::C
        }),
        _ => Err(rt.raise(Exc::ValueError, "order must be 'C', 'F' or 'A'")),
    }
}

fn tobytes(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let view = receiver(&this);
    let bound = int::bind(rt, "tobytes", ["order"], 0, 1, 0, args, names)?;
    let argument = order_argument(rt, bound[0])?;
    view.live(rt)?;
    let order = order(rt, argument, &view.export)?;
    if order == Order::C
        && let Some(data) = view.export.span()
    {
        return crate::bytes::from_bytes(rt, data);
    }
    let data = view.export.copy(rt, order)?;
    crate::bytes::from_bytes(rt, &data)
}

fn list_dimension(
    rt: &mut Rt,
    view: &MemoryView,
    dimension: usize,
    offset: isize,
    format: element::Format,
) -> PyResult<Value> {
    rt.check_native_stack(" while converting memoryview to list")?;
    if dimension == view.export.shape.len() {
        // SAFETY: recursively computed offsets select one element in live pinned storage.
        return unsafe { element::unpack(rt, format, view.export.data.as_ptr().offset(offset)) };
    }
    let result = list::from_slice(rt, &[])?;
    let target = Gc::<List>::exact(result).expect("new exact list");
    for index in 0..view.export.shape[dimension] {
        let value = list_dimension(
            rt,
            view,
            dimension + 1,
            offset + index as isize * view.export.strides[dimension],
            format,
        )?;
        list::append(rt, target, value)?;
    }
    Ok(result)
}
fn tolist(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    let format = element::supported(rt, &view.export.format)?;
    list_dimension(rt, view, 0, view.export.offset, format)
}

fn hex(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    // The view counts as exported while the separator's methods run (CPython gh-143195):
    // `release()` from them raises `BufferError`.
    let _pin = ExportCounter::pin(view.exports());
    let data = tobytes(rt, this, &[], Value::NONE)?;
    // Reuse bytes.hex's one implementation of separator validation and signed grouping.
    let name = intern::intern_static(rt, "hex")?;
    let method = attribute::getattr(rt, data, name)?;
    call::call(rt, method, args, names)
}

fn cast(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let view = receiver(&this);
    let bound = int::bind(rt, "cast", ["format", "shape"], 0, 2, 1, args, names)?;
    let Some(text) = Gc::<Str>::downcast(bound[0]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "cast() argument 'format' must be str, not {}",
                rt.arg_type_name(bound[0])
            ),
        ));
    };
    view.live(rt)?;
    if !view.export.contiguous(Order::C) {
        return Err(rt.raise(
            Exc::TypeError,
            "memoryview: casts are restricted to C-contiguous views",
        ));
    }
    let text = text.to_string();
    let Some(format) = element::Format::parse(&text) else {
        return Err(rt.raise(
            Exc::ValueError,
            "memoryview: destination format must be a native format prefixed with an optional '@'",
        ));
    };
    if !format.byte()
        && !element::Format::parse(&view.export.format).is_some_and(element::Format::byte)
    {
        return Err(rt.raise(
            Exc::TypeError,
            "memoryview: cannot cast between two non-byte formats",
        ));
    }
    if !view.export.nbytes.is_multiple_of(format.size()) {
        return Err(rt.raise(
            Exc::TypeError,
            "memoryview: length is not a multiple of itemsize",
        ));
    }
    let shape = if bound[1].is_missing() {
        vec![view.export.nbytes / format.size()]
    } else {
        if view.export.shape.contains(&0) || view.export.strides.contains(&0) {
            return Err(rt.raise(
                Exc::TypeError,
                "memoryview: cannot cast view with zeros in shape or strides",
            ));
        }
        cast_shape(rt, bound[1])?
    };
    if view.export.shape.len() != 1 && shape.len() != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            "memoryview: cast must be 1D -> ND or ND -> 1D",
        ));
    }
    let mut count = 1_usize;
    for &dimension in &shape {
        count = count
            .checked_mul(dimension)
            .filter(|&n| isize::try_from(n).is_ok())
            .ok_or_else(|| {
                rt.raise(
                    Exc::ValueError,
                    "memoryview.cast(): product(shape) > SSIZE_MAX",
                )
            })?;
    }
    let bytes = count
        .checked_mul(format.size())
        .filter(|&n| isize::try_from(n).is_ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::ValueError,
                "memoryview.cast(): product(shape) > SSIZE_MAX",
            )
        })?;
    if bytes != view.export.nbytes {
        return Err(rt.raise(
            Exc::TypeError,
            "memoryview: product(shape) * itemsize != buffer size",
        ));
    }
    let mut export = view.export.clone();
    export.itemsize = format.size();
    export.format = text.into();
    export.shape = shape.into();
    export.strides.resize(export.shape.len(), 0);
    let mut stride = export.itemsize;
    for dimension in (0..export.shape.len()).rev() {
        export.strides[dimension] = stride as isize;
        stride *= export.shape[dimension];
    }
    from_visible_export(rt, view.owner.get(), view.visible.get(), export)
}

fn cast_shape(rt: &mut Rt, source: Value) -> PyResult<Vec<usize>> {
    let list = Gc::<List>::downcast(source);
    let tuple = Gc::<Tuple>::downcast(source);
    let count = if let Some(list) = list {
        list::len(list)
    } else if let Some(tuple) = tuple {
        tuple::len(tuple)
    } else {
        return Err(rt.raise(Exc::TypeError, "shape must be a list or a tuple"));
    };
    if count > 64 {
        return Err(rt.raise(
            Exc::ValueError,
            "memoryview: number of dimensions must not exceed 64",
        ));
    }
    let mut shape = Vec::with_capacity(count);
    for index in 0..count {
        let value = if let Some(list) = list {
            list::item_at(list, index).expect("shape list unchanged")
        } else {
            tuple::item(tuple.expect("shape tuple"), index)
        };
        if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
            return Err(rt.raise(
                Exc::TypeError,
                "memoryview.cast(): elements of shape must be integers",
            ));
        }
        let Some(value) = int::to_i64(value) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            ));
        };
        if value <= 0 {
            return Err(rt.raise(
                Exc::ValueError,
                "memoryview.cast(): elements of shape must be integers > 0",
            ));
        }
        shape.push(value as usize);
    }
    Ok(shape)
}

fn hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(&this);
    if let Some(hash) = view.hash.get() {
        return int::from_i64(rt, hash);
    }
    view.live(rt)?;
    if !view.export.readonly {
        return Err(rt.raise(Exc::ValueError, "cannot hash writable memoryview object"));
    }
    if !element::Format::parse(&view.export.format).is_some_and(element::Format::byte) {
        return Err(rt.raise(
            Exc::ValueError,
            "memoryview: hashing is restricted to formats 'B', 'b' or 'c'",
        ));
    }
    {
        // The view counts as exported while the exporter's `__hash__` runs (CPython
        // gh-142664): `release()` from it raises `BufferError`.
        let _pin = ExportCounter::pin(view.exports());
        hashing::hash(rt, view.visible.get())?;
    }
    view.live(rt)?;
    let hash = if let Some(data) = view.export.span() {
        hashing::hash_bytes(rt, data)
    } else {
        let data = view.export.copy(rt, Order::C)?;
        hashing::hash_bytes(rt, &data)
    };
    view.hash.set(Some(hash));
    int::from_i64(rt, hash)
}

fn equal(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if !super::pep688::supports(rt, other)? {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let left = receiver(&this);
    if left.released.get()
        || crate::native::get::<MemoryView>(&other).is_some_and(|v| v.released.get())
    {
        return Ok(Value::from_bool(this == other));
    }
    let Ok(right) = acquire(rt, other, BufferFlags::FULL_RO) else {
        rt.clear_exception();
        return Ok(Value::FALSE);
    };
    super::with_acquired_export(rt, other, right, |rt, right| {
        if left.released.get() {
            return Ok(Value::FALSE);
        }
        if left.export.shape != right.shape {
            return Ok(Value::FALSE);
        }
        let (Some(a), Some(b)) = (
            element::Format::parse(&left.export.format),
            element::Format::parse(&right.format),
        ) else {
            return Ok(Value::FALSE);
        };
        for index in 0..left.export.elements() {
            // SAFETY: the shape matched; both exports pin and bound this logical element.
            let x = unsafe {
                element::unpack(
                    rt,
                    a,
                    left.export
                        .data
                        .as_ptr()
                        .offset(left.export.element_offset(index, Order::C)),
                )?
            };
            // SAFETY: the right descriptor's shape and native format cover the element.
            let y = unsafe {
                element::unpack(
                    rt,
                    b,
                    right
                        .data
                        .as_ptr()
                        .offset(right.element_offset(index, Order::C)),
                )?
            };
            let result = compare::rich_compare(rt, x, y, RichOp::Eq)?;
            if !number::truthy(rt, result)? {
                return Ok(Value::FALSE);
            }
        }
        Ok(Value::TRUE)
    })
}
fn not_equal(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let result = equal(rt, this, other)?;
    if result.is_not_implemented() {
        Ok(result)
    } else {
        Ok(Value::from_bool(!result.as_bool()))
    }
}
const fn unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

fn count(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let view = receiver(&this);
    view.live(rt)?;
    if view.export.shape.is_empty() {
        return Err(rt.raise(Exc::TypeError, "invalid indexing of 0-dim memory"));
    }
    if view.export.shape.len() != 1 {
        return Err(rt.raise(
            Exc::NotImplementedError,
            "multi-dimensional sub-views are not implemented",
        ));
    }
    let mut found = 0;
    for index in 0..view.export.shape[0] {
        let item = indexing::ordinal(rt, this, index)?;
        let result = compare::rich_compare(rt, item, value, RichOp::Eq)?;
        if number::truthy(rt, result)? {
            found += 1;
        }
    }
    int::from_i64(rt, found)
}

fn bound_index(rt: &mut Rt, value: Value) -> PyResult<isize> {
    if !value.is_int_or_bool()
        && !value.is_bigint()
        && rt.type_of(value).slot(crate::Slot::Index).is_none()
    {
        return Err(rt.raise(
            Exc::TypeError,
            "slice indices must be integers or have an __index__ method",
        ));
    }
    number::index_isize(rt, value, None)
}
fn clipped_index(index: isize, length: usize) -> usize {
    let index = if index < 0 {
        index.saturating_add(length as isize)
    } else {
        index
    };
    index.clamp(0, length as isize) as usize
}
fn index(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let view = receiver(&this);
    let start = if args.len() > 1 {
        bound_index(rt, args[1])?
    } else {
        0
    };
    let stop = if args.len() > 2 {
        bound_index(rt, args[2])?
    } else {
        isize::MAX
    };
    view.live(rt)?;
    if view.export.shape.is_empty() {
        return Err(rt.raise(Exc::TypeError, "invalid lookup on 0-dim memory"));
    }
    if view.export.shape.len() != 1 {
        return Err(rt.raise(
            Exc::NotImplementedError,
            "multi-dimensional lookup is not implemented",
        ));
    }
    let length = view.export.shape[0];
    let start = clipped_index(start, length);
    let stop = clipped_index(stop, length);
    for ordinal in start..stop {
        let item = indexing::ordinal(rt, this, ordinal)?;
        let result = compare::rich_compare(rt, item, args[0], RichOp::Eq)?;
        if number::truthy(rt, result)? {
            return int::from_i128(rt, ordinal as i128);
        }
    }
    Err(rt.raise(Exc::ValueError, "memoryview.index(x): x not found"))
}

pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__len__", NativeFn::NoArgs(len)).with_trace(trace_len),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter)),
    MethodDef::method("__getitem__", NativeFn::OneArg(indexing::getitem))
        .as_intrinsic(crate::Intrinsic::BufferItem)
        .with_trace(indexing::trace_getitem),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: indexing::setitem,
        },
    )
    .as_intrinsic(crate::Intrinsic::BufferItem)
    .with_trace(indexing::trace_setitem),
    MethodDef::method("__delitem__", NativeFn::OneArg(indexing::delitem)),
    MethodDef::method("__eq__", NativeFn::OneArg(equal)),
    MethodDef::method("__ne__", NativeFn::OneArg(not_equal)),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash)),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter)),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: exit,
        },
    ),
    MethodDef::method("__buffer__", NativeFn::OneArg(super::dunder_buffer)),
    MethodDef::method(
        "__release_buffer__",
        NativeFn::OneArg(super::dunder_release_buffer),
    ),
    MethodDef::method("release", NativeFn::NoArgs(release)),
    MethodDef::method("toreadonly", NativeFn::NoArgs(toreadonly)),
    MethodDef::method("tobytes", NativeFn::Keywords(tobytes)),
    MethodDef::method("tolist", NativeFn::NoArgs(tolist)),
    MethodDef::method("hex", NativeFn::Keywords(hex)),
    MethodDef::method("cast", NativeFn::Keywords(cast)),
    MethodDef::method("count", NativeFn::OneArg(count)),
    MethodDef::method(
        "index",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: index,
        },
    ),
    MethodDef::getter("obj", object),
    MethodDef::getter("nbytes", nbytes),
    MethodDef::getter("readonly", readonly),
    MethodDef::getter("format", format),
    MethodDef::getter("itemsize", itemsize),
    MethodDef::getter("ndim", ndim),
    MethodDef::getter("shape", shape),
    MethodDef::getter("strides", strides),
    MethodDef::getter("suboffsets", suboffsets),
    MethodDef::getter("contiguous", contiguous),
    MethodDef::getter("c_contiguous", c_contiguous),
    MethodDef::getter("f_contiguous", f_contiguous),
];

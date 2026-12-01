//! The container protocols: `len`, iteration, item get/set/delete and containment.
//!
//! **Fast dispatch** on the exact `str`, `list`, `tuple` and `dict` tags goes straight to
//! the owning module; `next` recognises the builtin iterator families (`SeqIter`,
//! `RangeIter`, `DictIter`, `SetIter`), which cannot be subclassed. Everything else goes
//! through the type's slots.
//!
//! **Exhaustion is not an exception.** [`next`] returns `Ok(None)` when an iterator is done;
//! a `StopIteration` raised by a user `__next__` is caught and turned into `None`.
//!
//! Per-type entry points used here: `string::{len, getitem, contains, iter}`,
//! `list::{len, getitem, setitem, delitem, contains, iter}`,
//! `tuple::{len, getitem, contains, iter}`,
//! `dict::{len, getitem, setitem, delitem, contains, iter}`,
//! `seqiter::{iter_next, new_sequence_iterator}`, `range::iter_next`, `dict::iter_next`,
//! `set::iter_next`.

use core::hint::cold_path;
use core::ptr::NonNull;

use abi::{ObjKind, Value};

use crate::attribute::getattr_opt;
use crate::bytes;
use crate::call::{call, call_method_value};
use crate::compare::eq;
use crate::dict::{self, Dict, DictIter};
use crate::error::{ErrArg, Exc, PyResult, Raised};
use crate::int;
use crate::layout::{Gc, family_of};
use crate::list::{self, List};
use crate::names::{Name, Slot};
use crate::number::{index_isize, truthy};
use crate::range::{self, RangeIter};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::seqiter::{self, SeqIter};
use crate::set::{self, SetIter};
use crate::slots;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{Type, TypeFlags};
use crate::typeops;

/// `len(obj)`.
pub fn len(rt: &mut Rt, obj: Value) -> PyResult<usize> {
    if let Some(text) = Gc::<Str>::exact(obj) {
        return Ok(string::len(text));
    }
    if let Some(items) = Gc::<List>::exact(obj) {
        return Ok(list::len(items));
    }
    if let Some(items) = Gc::<Tuple>::exact(obj) {
        return Ok(tuple::len(items));
    }
    if let Some(map) = Gc::<Dict>::exact(obj) {
        return Ok(dict::len(map));
    }
    if bytes::exact_type(rt, obj).is_some() {
        return Ok(bytes::len(obj).expect("exact byte sequence"));
    }
    if let Some(map) = dict::base_slot(rt, obj, Slot::Len) {
        return Ok(dict::len(map));
    }
    let Some(method) = rt.type_of(obj).slot(Slot::Len) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("object of type '{}' has no len()", rt.type_name(obj)),
        ));
    };
    let length = call_method_value(rt, method, obj, &[], Value::NONE)?;
    length_result(rt, length)
}

/// Validates what `__len__` returned: an index-like value that fits `isize` and is not
/// negative.
///
/// The sign is checked first, as in CPython's `slot_sq_length`: a hugely negative length is a
/// `ValueError`, not an `OverflowError`.
pub fn length_result(rt: &mut Rt, length: Value) -> PyResult<usize> {
    let length = crate::number::index(rt, length)?;
    if int::is_negative(length) {
        return Err(rt.raise(Exc::ValueError, "__len__() should return >= 0"));
    }
    let length = index_isize(rt, length, Some(Exc::OverflowError))?;
    Ok(length.unsigned_abs())
}

/// Returns Python's validated length hint, preserving a signed default when absent.
pub fn length_hint(rt: &mut Rt, obj: Value, default: isize) -> PyResult<isize> {
    if rt.type_of(obj).slot(Slot::Len).is_some() {
        match len(rt, obj) {
            Ok(length) => return Ok(length as isize),
            Err(_) if rt.catch(Exc::TypeError) => {}
            Err(raised) => return Err(raised),
        }
    }
    // Binding a descriptor is lookup, not the method call: its exceptions must propagate.
    let Some(method) = slots::lookup_special(rt, obj, Name::LengthHint)? else {
        return Ok(default);
    };
    let result = match call(rt, method, &[], Value::NONE) {
        Ok(result) => result,
        Err(_) if rt.catch(Exc::TypeError) => return Ok(default),
        Err(raised) => return Err(raised),
    };
    if result.is_not_implemented() {
        return Ok(default);
    }
    if !rt.has_type_flags(result, TypeFlags::INT_SUBCLASS) {
        return Err(typeops::bad_result(
            rt,
            obj,
            "__length_hint__",
            "an int",
            result,
        ));
    }
    let exact = int::to_exact(rt, result)?;
    let Some(length) = int::to_isize(exact) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    };
    if length < 0 {
        return Err(negative_length_hint(rt, obj));
    }
    Ok(length)
}

/// `ValueError: T.__length_hint__() must return a non-negative int` (CPython 3.15), with
/// `T` the fully qualified type of `obj`.
pub(crate) fn negative_length_hint(rt: &mut Rt, obj: Value) -> Raised {
    let ty = rt.type_of(obj);
    let owner = match typeops::fully_qualified_name(rt, ty) {
        Ok(owner) => owner,
        Err(raised) => return raised,
    };
    rt.raise(
        Exc::ValueError,
        format_args!("{owner}.__length_hint__() must return a non-negative int"),
    )
}

/// Iteration for native consumers (`sum`, `min`, `all`, …).
///
/// Iteration for native consumers (`sum`, `min`, `all`, …): exact lists and tuples are read
/// in place by index, exactly as their iterators would read them (a list's current length
/// is re-read at every step); anything else goes through [`iter`] and [`next`].
///
/// Lives in Rust locals only, where the conservative stack scan keeps its values alive.
#[derive(Clone, Copy, Debug)]
pub enum Items {
    /// An exact list and the index of its next item.
    List(Gc<List>, usize),
    /// An exact tuple and the index of its next item.
    Tuple(Gc<Tuple>, usize),
    /// The iterator of any other iterable.
    Iterator(Value),
}

impl Items {
    /// Starts iterating `iterable`; `iter(iterable)`'s errors propagate.
    pub fn new(rt: &mut Rt, iterable: Value) -> PyResult<Self> {
        if let Some(items) = Gc::<List>::exact(iterable) {
            return Ok(Self::List(items, 0));
        }
        if let Some(items) = Gc::<Tuple>::exact(iterable) {
            return Ok(Self::Tuple(items, 0));
        }
        iter(rt, iterable).map(Self::Iterator)
    }

    /// The next item, `Ok(None)` when exhausted (as [`next`]).
    #[inline]
    pub fn next(&mut self, rt: &mut Rt) -> PyResult<Option<Value>> {
        let (item, index) = match self {
            Self::List(items, index) => (list::item_at(*items, *index), index),
            Self::Tuple(items, index) => (tuple::item_at(*items, *index), index),
            Self::Iterator(iterator) => return next(rt, *iterator),
        };
        if item.is_some() {
            *index += 1;
        }
        Ok(item)
    }
}

/// Validates what `iterable.__iter__()` returned: an object with `__next__`.
pub fn iter_result(rt: &mut Rt, iterable: Value, iterator: Value) -> PyResult<Value> {
    if rt.type_of(iterator).slot(Slot::Next).is_none() {
        cold_path();
        return Err(typeops::bad_result(
            rt,
            iterable,
            "__iter__",
            "an iterator",
            iterator,
        ));
    }
    Ok(iterator)
}

/// `iter(obj)`: `__iter__`, or a sequence iterator over `__getitem__`.
pub fn iter(rt: &mut Rt, obj: Value) -> PyResult<Value> {
    if let Some(text) = Gc::<Str>::exact(obj) {
        return string::iter(rt, text);
    }
    if obj.is_list() {
        return seqiter::new(rt, rt.ty(BuiltinType::ListIterator), obj);
    }
    if obj.is_tuple() {
        return seqiter::new(rt, rt.ty(BuiltinType::TupleIterator), obj);
    }
    if let Some(map) = Gc::<Dict>::exact(obj) {
        return dict::iter(rt, map);
    }
    if bytes::exact_type(rt, obj).is_some() {
        return bytes::iter(rt, obj);
    }
    // Builtin iterators and generators (none can be subclassed) are their own iterators:
    // `__iter__` returns self, as CPython's `tp_iter` does without a call.
    if Gc::<SeqIter>::downcast(obj).is_some()
        || Gc::<RangeIter>::downcast(obj).is_some()
        || Gc::<DictIter>::downcast(obj).is_some()
        || Gc::<SetIter>::downcast(obj).is_some()
        || family_of(obj) == Some(ObjKind::Generator)
    {
        return Ok(obj);
    }
    let ty = rt.type_of(obj);
    // A native iterator type with a `Type::iternext` body (`enumerate`, `zip`, `map`, …) is
    // its own iterator (CPython's `PyObject_SelfIter`); the hook is never inherited, so a
    // subclass that overrides `__iter__` takes the slot below.
    if ty.iternext.get().is_some() {
        return Ok(obj);
    }
    match ty.slot(Slot::Iter) {
        Some(method) if !method.is_none() => {
            let iterator = call_method_value(rt, method, obj, &[], Value::NONE)?;
            iter_result(rt, obj, iterator)
        }
        None if sequence_item(ty) => seqiter::new_sequence_iterator(rt, obj),
        _ => Err(rt.raise(
            Exc::TypeError,
            format_args!("'{}' object is not iterable", ty.display_name()),
        )),
    }
}

/// `next(iterator)`; `Ok(None)` when the iterator is exhausted.
pub fn next(rt: &mut Rt, iterator: Value) -> PyResult<Option<Value>> {
    let result = if let Some(result) = next_builtin(rt, iterator) {
        result
    } else {
        let Some(method) = rt.type_of(iterator).slot(Slot::Next) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("'{}' object is not an iterator", rt.type_name(iterator)),
            ));
        };
        call_method_value(rt, method, iterator, &[], Value::NONE).map(Some)
    };
    match result {
        Ok(item) => Ok(item),
        Err(_) if rt.catch(Exc::StopIteration) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// Advances a builtin or native iterator directly; `None` for any other iterator.
///
/// Covers the builtin iterator families (sequence, range, dict and set iterators),
/// generators and exact instances of types with a native next body ([`Type::iternext`]:
/// `enumerate`, `zip`, `map`, `filter`, `reversed`); any other iterator needs its `__next__`
/// slot.
///
/// `Ok(None)` is exhaustion; a generator returning a value other than `None` leaves
/// `StopIteration(value)` pending as the error, which [`next`] catches and callers that
/// must keep it (`zip`, `map`, `enumerate`) propagate.
#[inline]
pub fn next_builtin(rt: &mut Rt, iterator: Value) -> Option<PyResult<Option<Value>>> {
    if let Some(it) = Gc::<SeqIter>::downcast(iterator) {
        return Some(seqiter::iter_next(rt, it));
    }
    if let Some(it) = Gc::<RangeIter>::downcast(iterator) {
        return Some(range::iter_next(rt, it));
    }
    if let Some(it) = Gc::<DictIter>::downcast(iterator) {
        return Some(dict::iter_next(rt, it));
    }
    if let Some(it) = Gc::<SetIter>::downcast(iterator) {
        return Some(set::iter_next(rt, it));
    }
    if family_of(iterator) == Some(ObjKind::Generator)
        && let Some(hook) = rt.shared.get().generator_next_hook
    {
        return Some(hook(rt, iterator));
    }
    let ty = rt.type_of(iterator);
    if let Some(native) = ty.iternext.get() {
        return Some(native(rt, iterator));
    }
    if let Some(fast) = ty.iternext_fast.get()
        && let Some(item) = fast(rt, iterator)
    {
        return Some(item.map(Some));
    }
    None
}

/// What a [`GeneratorSink`] did with one yielded item.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SinkStep {
    /// Taken; the generator is resumed for the next item.
    Next,
    /// Taken; consumption stops and the generator stays suspended at this `yield`.
    Stop,
    /// Not taken: the item needs the general protocol. The generator stays suspended at this
    /// `yield` and the item is handed back ([`Consumed::Declined`]).
    Decline,
}

/// A native consumer fed inside a generator's own frame, at each `yield`, while the
/// generator is running (objects-api §17.6).
///
/// `accept` must not run Python code (no user dunders, `__hash__`, `__eq__` or calls). It may
/// allocate and raise: the error propagates, and the generator stays suspended at that
/// `yield` with the item consumed, as with a per-item `next`. It roots any value it keeps
/// across allocations.
pub trait GeneratorSink {
    /// Takes, stops at or declines one yielded `item`.
    fn accept(&mut self, rt: &mut Rt, item: Value) -> PyResult<SinkStep>;

    /// Stable storage for a sum's native integer accumulator, even when it is inactive.
    /// A trace must check `active` before each update; a generic offer can change modes.
    fn int_sum(&mut self) -> Option<&mut IntSum> {
        None
    }

    /// The float sum a trace may add the next float item into in place, when taking a float
    /// item would do just that (`sum()` of floats); `None` otherwise.
    fn float_sum(&mut self) -> Option<NonNull<FloatSum>> {
        None
    }
}

/// The signed 64-bit accumulator on a summing sink's native stack. While active,
/// adding an exact integer in place without overflow is equivalent to accepting it.
#[repr(C)]
pub struct IntSum {
    /// The total, authoritative only while `active`.
    pub total: i64,
    /// Whether the sum is in signed 64-bit mode.
    pub active: bool,
}

/// The running sum of a [`GeneratorSink`] that adds float items with Neumaier's compensation.
///
/// `total` is the float total (the compensated sum's high part) and `low` the compensation,
/// both float `Value`s. The sink keeps it in its own state on the consuming native frame's
/// stack, which the conservative native-stack scan covers, so a trace that writes new floats
/// into it in place needs no write barrier (floats are not heap references).
#[repr(C)]
pub struct FloatSum {
    /// The float total.
    pub total: Value,
    /// The compensation added at the end, when finite and nonzero.
    pub low: Value,
}

/// How [`consume`] ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Consumed {
    /// The generator returned (its return value is dropped, as `next` plus catching
    /// `StopIteration` drops it).
    Exhausted,
    /// The sink answered [`SinkStep::Stop`].
    Stopped,
    /// The sink answered [`SinkStep::Decline`] for this item.
    Declined(Value),
}

/// Feeds `sink` from `iterator` in one driver activation when it is a generator the vm can
/// run that way; `None` (nothing happened) otherwise, and the caller iterates with [`next`].
#[inline]
pub fn consume(
    rt: &mut Rt,
    iterator: Value,
    sink: &mut dyn GeneratorSink,
) -> Option<PyResult<Consumed>> {
    if family_of(iterator) == Some(ObjKind::Generator)
        && let Some(hook) = rt.shared.get().generator_consume_hook
    {
        return hook(rt, iterator, sink);
    }
    None
}

/// Whether instances of `ty` are sequences for the `__getitem__` fallbacks of iteration and
/// containment.
///
/// CPython's `PySequence_Check` (a `sq_item`): a `__getitem__` that does not come from a C
/// type's `mp_subscript` alone ([`TypeFlags::NO_SEQUENCE_ITEM`]).
pub fn sequence_item(ty: Gc<Type>) -> bool {
    ty.slot(Slot::GetItem).is_some() && !ty.has_flags(TypeFlags::NO_SEQUENCE_ITEM)
}

/// `obj[key]`.
pub fn getitem(rt: &mut Rt, obj: Value, key: Value) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(obj) {
        return list::getitem(rt, items, key);
    }
    if let Some(map) = Gc::<Dict>::exact(obj) {
        return dict::getitem(rt, map, key);
    }
    if let Some(items) = Gc::<Tuple>::exact(obj) {
        return tuple::getitem(rt, items, key);
    }
    if let Some(text) = Gc::<Str>::exact(obj) {
        return string::getitem(rt, text, key);
    }
    if bytes::exact_type(rt, obj).is_some() {
        return bytes::getitem(rt, obj, key);
    }
    if let Some(map) = dict::base_slot(rt, obj, Slot::GetItem) {
        return dict::getitem(rt, map, key);
    }
    if let Some(method) = rt.type_of(obj).slot(Slot::GetItem) {
        return call_method_value(rt, method, obj, &[key], Value::NONE);
    }
    if let Some(class) = Gc::<Type>::downcast(obj) {
        // `type[int]`: CPython special-cases `type` itself (it has no `__class_getitem__`;
        // a metaclass stays unsubscriptable).
        if class == rt.ty(BuiltinType::Type)
            && let Some(hook) = rt.shared.get().generic_alias_hook
        {
            return hook(rt, obj, key);
        }
        // `PyObject_GetItem`: a `__class_getitem__` of None makes the class unsubscriptable.
        let name = rt.name(Name::ClassGetItem);
        if let Some(method) = getattr_opt(rt, obj, name)?
            && !method.is_none()
        {
            return call(rt, method, &[key], Value::NONE);
        }
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("type '{}' is not subscriptable", class.display_name()),
        ));
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!("'{}' object is not subscriptable", rt.type_name(obj)),
    ))
}

/// `obj[key] = value`.
pub fn setitem(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<()> {
    // SAFETY: no certificate is claimed.
    unsafe { setitem_impl::<false>(rt, obj, key, value) }
}

/// [`setitem`] from a bytecode slow path (`SET_ITEM`): a native `__setitem__` gets the
/// call-window certificate ([`crate::descr::call_slot_from_frame`]), so a resizing slice
/// assignment collects obsolete views from the driver floor up.
///
/// # Safety
/// As for [`crate::descr::call_slot_from_frame`]: the published frame roots `obj`, `key` and
/// `value`, and the caller holds nothing else.
pub unsafe fn setitem_from_frame(rt: &mut Rt, obj: Value, key: Value, value: Value) -> PyResult<()> {
    // SAFETY: caller contract.
    unsafe { setitem_impl::<true>(rt, obj, key, value) }
}

/// # Safety
/// When `FROM_FRAME`, as for [`setitem_from_frame`].
unsafe fn setitem_impl<const FROM_FRAME: bool>(
    rt: &mut Rt,
    obj: Value,
    key: Value,
    value: Value,
) -> PyResult<()> {
    if let Some(items) = Gc::<List>::exact(obj) {
        return list::setitem(rt, items, key, value);
    }
    if let Some(map) = Gc::<Dict>::exact(obj) {
        return dict::setitem(rt, map, key, value);
    }
    if let Some(map) = dict::base_slot(rt, obj, Slot::SetItem) {
        return dict::setitem(rt, map, key, value);
    }
    let ty = rt.type_of(obj);
    if let Some(method) = ty.slot(Slot::SetItem) {
        if FROM_FRAME {
            // SAFETY: caller contract.
            return unsafe { crate::descr::call_slot_from_frame(rt, method, obj, &[key, value]) }
                .map(drop);
        }
        return call_method_value(rt, method, obj, &[key, value], Value::NONE).map(drop);
    }
    if ty.has_flags(TypeFlags::HEAP_TYPE) && ty.slot(Slot::DelItem).is_some() {
        // A class with only `__delitem__` still has CPython's assignment slot, whose call
        // of `__setitem__` fails with the bare name.
        let name = rt.name(Slot::SetItem.name());
        return Err(rt.raise(Exc::AttributeError, ErrArg::Value(name)));
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "'{}' object does not support item assignment",
            rt.type_name(obj)
        ),
    ))
}

/// `del obj[key]`.
pub fn delitem(rt: &mut Rt, obj: Value, key: Value) -> PyResult<()> {
    // SAFETY: no certificate is claimed.
    unsafe { delitem_impl::<false>(rt, obj, key) }
}

/// [`delitem`] from a bytecode slow path (`DEL_ITEM`), as [`setitem_from_frame`].
///
/// # Safety
/// The published frame roots `obj` and `key`, and the caller holds nothing else.
pub unsafe fn delitem_from_frame(rt: &mut Rt, obj: Value, key: Value) -> PyResult<()> {
    // SAFETY: caller contract.
    unsafe { delitem_impl::<true>(rt, obj, key) }
}

/// # Safety
/// When `FROM_FRAME`, as for [`delitem_from_frame`].
unsafe fn delitem_impl<const FROM_FRAME: bool>(rt: &mut Rt, obj: Value, key: Value) -> PyResult<()> {
    if let Some(items) = Gc::<List>::exact(obj) {
        return list::delitem(rt, items, key);
    }
    if let Some(map) = Gc::<Dict>::exact(obj) {
        return dict::delitem(rt, map, key);
    }
    let ty = rt.type_of(obj);
    if let Some(method) = ty.slot(Slot::DelItem) {
        if FROM_FRAME {
            // SAFETY: caller contract.
            return unsafe { crate::descr::call_slot_from_frame(rt, method, obj, &[key]) }
                .map(drop);
        }
        return call_method_value(rt, method, obj, &[key], Value::NONE).map(drop);
    }
    if ty.has_flags(TypeFlags::HEAP_TYPE) && ty.slot(Slot::SetItem).is_some() {
        // A class with only `__setitem__` still has CPython's assignment slot, whose call
        // of `__delitem__` fails with the bare name.
        let name = rt.name(Slot::DelItem.name());
        return Err(rt.raise(Exc::AttributeError, ErrArg::Value(name)));
    }
    // CPython's `PyObject_DelItem`: an index on a type with a sequence slot table goes
    // through `PySequence_DelItem`, whose message is "doesn't"; anything else "does not".
    let index =
        key.is_int_or_bool() || key.is_bigint() || rt.type_of(key).slot(Slot::Index).is_some();
    let sequence = ty.has_flags(TypeFlags::HEAP_TYPE)
        || ty.slot(Slot::Len).is_some()
        || ty.slot(Slot::Contains).is_some();
    let verb = if index && sequence {
        "doesn't"
    } else {
        "does not"
    };
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "'{}' object {verb} support item deletion",
            rt.type_name(obj)
        ),
    ))
}

/// `item in container`: `__contains__`, else a scan of `iter(container)` comparing each
/// element `x` with `x == item` (identity first).
pub fn contains(rt: &mut Rt, container: Value, item: Value) -> PyResult<bool> {
    if let Some(items) = Gc::<List>::exact(container) {
        return list::contains(rt, items, item);
    }
    if let Some(map) = Gc::<Dict>::exact(container) {
        return dict::contains(rt, map, item);
    }
    if let Some(items) = Gc::<Tuple>::exact(container) {
        return tuple::contains(rt, items, item);
    }
    if let Some(text) = Gc::<Str>::exact(container) {
        return string::contains(rt, text, item);
    }
    if let Some(found) = set::contains_exact(rt, container, item) {
        return found;
    }
    if let Some(map) = dict::base_slot(rt, container, Slot::Contains) {
        return dict::contains(rt, map, item);
    }
    let ty = rt.type_of(container);
    if let Some(method) = ty.slot(Slot::Contains) {
        if method.is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("'{}' object is not a container", ty.display_name()),
            ));
        }
        let result = call_method_value(rt, method, container, &[item], Value::NONE)?;
        return truthy(rt, result);
    }
    // `__iter__ = None` blocks the `__getitem__` fallback too.
    let iterable = ty
        .slot(Slot::Iter)
        .map_or_else(|| sequence_item(ty), |method| !method.is_none());
    if !iterable {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "argument of type '{}' is not a container or iterable",
                ty.display_name()
            ),
        ));
    }
    let iterator = iter(rt, container)?;
    while let Some(element) = next(rt, iterator)? {
        if eq(rt, element, item)? {
            return Ok(true);
        }
    }
    Ok(false)
}

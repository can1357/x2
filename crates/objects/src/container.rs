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

use abi::{ObjKind, Value};

use crate::attribute::getattr_opt;
use crate::call::{call, call_method_value};
use crate::compare::eq;
use crate::dict::{self, Dict, DictIter};
use crate::error::{Exc, PyResult};
use crate::int;
use crate::layout::{Gc, family_of};
use crate::list::{self, List};
use crate::names::{Name, Slot};
use crate::number::{index_isize, truthy};
use crate::range::{self, RangeIter};
use crate::runtime::Rt;
use crate::seqiter::{self, SeqIter};
use crate::set::{self, SetIter};
use crate::slots;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{Type, TypeFlags};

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
pub fn length_result(rt: &mut Rt, length: Value) -> PyResult<usize> {
    let length = index_isize(rt, length, Some(Exc::OverflowError))?;
    match usize::try_from(length) {
        Ok(length) => Ok(length),
        Err(_) => Err(rt.raise(Exc::ValueError, "__len__() should return >= 0")),
    }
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
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "__length_hint__ must be an integer, not {}",
                rt.type_name(result)
            ),
        ));
    }
    let exact = int::to_exact(rt, result)?;
    let Some(length) = int::to_i64(exact).and_then(|length| isize::try_from(length).ok()) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    };
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "__length_hint__() should return >= 0"));
    }
    Ok(length)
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

/// Validates what `__iter__` returned: an object with `__next__`.
pub fn iter_result(rt: &mut Rt, iterator: Value) -> PyResult<Value> {
    if rt.type_of(iterator).slot(Slot::Next).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "iter() returned non-iterator of type '{}'",
                rt.type_name(iterator)
            ),
        ));
    }
    Ok(iterator)
}

/// `iter(obj)`: `__iter__`, or a sequence iterator over `__getitem__`.
pub fn iter(rt: &mut Rt, obj: Value) -> PyResult<Value> {
    if let Some(text) = Gc::<Str>::exact(obj) {
        return string::iter(rt, text);
    }
    if let Some(items) = Gc::<List>::exact(obj) {
        return list::iter(rt, items);
    }
    if let Some(items) = Gc::<Tuple>::exact(obj) {
        return tuple::iter(rt, items);
    }
    if let Some(map) = Gc::<Dict>::exact(obj) {
        return dict::iter(rt, map);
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
    match ty.slot(Slot::Iter) {
        Some(method) if !method.is_none() => {
            let iterator = call_method_value(rt, method, obj, &[], Value::NONE)?;
            iter_result(rt, iterator)
        }
        None if ty.slot(Slot::GetItem).is_some() => seqiter::new_sequence_iterator(rt, obj),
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

/// Advances the builtin iterator families (sequence, range, dict and set iterators) and
/// generators directly; `None` for any other iterator, which needs its `__next__` slot.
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
        && let Some(hook) = rt.generator_next_hook
    {
        return Some(hook(rt, iterator));
    }
    None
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
    if let Some(method) = rt.type_of(obj).slot(Slot::GetItem) {
        return call_method_value(rt, method, obj, &[key], Value::NONE);
    }
    if let Some(class) = Gc::<Type>::downcast(obj) {
        let name = rt.name(Name::ClassGetItem);
        if let Some(method) = getattr_opt(rt, obj, name)? {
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
    if let Some(items) = Gc::<List>::exact(obj) {
        return list::setitem(rt, items, key, value);
    }
    if let Some(map) = Gc::<Dict>::exact(obj) {
        return dict::setitem(rt, map, key, value);
    }
    if let Some(method) = rt.type_of(obj).slot(Slot::SetItem) {
        return call_method_value(rt, method, obj, &[key, value], Value::NONE).map(drop);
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
    if let Some(items) = Gc::<List>::exact(obj) {
        return list::delitem(rt, items, key);
    }
    if let Some(map) = Gc::<Dict>::exact(obj) {
        return dict::delitem(rt, map, key);
    }
    if let Some(method) = rt.type_of(obj).slot(Slot::DelItem) {
        return call_method_value(rt, method, obj, &[key], Value::NONE).map(drop);
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "'{}' object does not support item deletion",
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
    let ty = rt.type_of(container);
    if let Some(method) = ty.slot(Slot::Contains) {
        let result = call_method_value(rt, method, container, &[item], Value::NONE)?;
        return truthy(rt, result);
    }
    let iterable = ty.slot(Slot::Iter).is_some_and(|method| !method.is_none());
    if !iterable && ty.slot(Slot::GetItem).is_none() {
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

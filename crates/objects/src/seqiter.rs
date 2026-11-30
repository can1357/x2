//! Live sequence iterators and callable-with-sentinel iteration.
use core::cell::Cell;
use core::hint::cold_path;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::attribute;
use crate::bytes;
use crate::call;
use crate::compare;
use crate::container;
use crate::error::{ErrArg, Exc, PyResult};
use crate::instance::Instance;
use crate::int;
use crate::intern;
use crate::layout::{Gc, HeapObject, ValueCell, object_of};
use crate::list::{self, List};
use crate::names::Slot;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type, TypeFlags};

/// A sequence owner and the next index; a None owner records permanent exhaustion.
#[repr(C)]
pub struct SeqIter {
    header: GcHeader,
    sequence: ValueCell,
    index: Cell<usize>,
}
// SAFETY: header first, zero-valid state and the only reference is traced.
unsafe impl HeapObject for SeqIter {
    const KIND: ObjKind = ObjKind::SeqIter;
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.sequence.get());
    }
}

impl SeqIter {
    /// Byte offset of the source value, for machine code (the baseline tier).
    pub const SEQUENCE_OFFSET: usize = core::mem::offset_of!(Self, sequence);
    /// Byte offset of the next index, for machine code (the baseline tier).
    pub const INDEX_OFFSET: usize = core::mem::offset_of!(Self, index);
}

/// Registers all sequence iterator namespaces and the callable iterator's two fields.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<SeqIter>();
    for id in [
        BuiltinType::ListIterator,
        BuiltinType::ListReverseIterator,
        BuiltinType::TupleIterator,
        BuiltinType::StrAsciiIterator,
        BuiltinType::StrIterator,
        BuiltinType::BytesIterator,
        BuiltinType::ByteArrayIterator,
        BuiltinType::SeqIterator,
    ] {
        rt.set_builtin_layout(
            id,
            InstanceLayout {
                basic_size: size_of::<SeqIter>() as u32,
                ..InstanceLayout::family(ObjKind::SeqIter)
            },
        );
        rt.set_builtin_methods(id, METHODS);
    }
    rt.set_builtin_layout(
        BuiltinType::CallableIterator,
        InstanceLayout {
            basic_size: size_of::<Instance>() as u32,
            fields: 2,
            ..InstanceLayout::family(ObjKind::Instance)
        },
    );
    rt.set_builtin_methods(BuiltinType::CallableIterator, CALLABLE_METHODS);
    Ok(())
}

/// Constructs a sequence iterator of the requested builtin iterator type.
pub fn new(rt: &mut Rt, ty: Gc<Type>, seq: Value) -> PyResult<Value> {
    let index = if ty.builtin.get() == Some(BuiltinType::ListReverseIterator) {
        let list = Gc::<List>::downcast(seq).expect("reverse list iterator source");
        list::len(list).wrapping_sub(1)
    } else {
        0
    };
    // SAFETY: both fields, all the content there is, are written below before anything can
    // allocate.
    let iterator: Gc<SeqIter> = unsafe { rt.alloc_uninit(ty, size_of::<SeqIter>())? };
    let fields = iterator.as_ptr();
    // SAFETY: fresh object; its fields are written in place without reading the old bytes.
    unsafe {
        (&raw mut (*fields).sequence).write(ValueCell::new(seq));
        (&raw mut (*fields).index).write(Cell::new(index));
    }
    // No safepoint between allocation and initialization: the iterator is still young.
    Ok(iterator.value(rt))
}

/// Constructs an iterator using the source's integer __getitem__ protocol.
pub fn new_sequence_iterator(rt: &mut Rt, seq: Value) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::SeqIterator);
    new(rt, ty, seq)
}

/// Constructs iter(callable, sentinel), rejecting a noncallable immediately.
pub fn new_callable_iterator(rt: &mut Rt, callable: Value, sentinel: Value) -> PyResult<Value> {
    if rt.type_of(callable).slot(Slot::Call).is_none() && !callable.is_func() {
        return Err(rt.raise(Exc::TypeError, "iter(v, w): v must be callable"));
    }
    let iterator: Gc<Instance> =
        rt.alloc(rt.ty(BuiltinType::CallableIterator), size_of::<Instance>())?;
    iterator.fields().set(rt, 0, callable);
    iterator.fields().set(rt, 1, sentinel);
    Ok(iterator.value(rt))
}

/// Advances an already-guarded `list_iterator` without allocating or invoking Python.
///
/// # Panics
/// Panics if the caller passes an iterator of the wrong kind or with an invalid source.
#[inline]
pub fn list_next(iterator: Gc<SeqIter>) -> Option<Value> {
    debug_assert_eq!(iterator.ty().builtin.get(), Some(BuiltinType::ListIterator));
    next_item(iterator, list::item_at)
}

/// Advances an already-guarded `tuple_iterator` without allocating or invoking Python.
///
/// # Panics
/// Panics if the caller passes an iterator of the wrong kind or with an invalid source.
#[inline]
pub fn tuple_next(iterator: Gc<SeqIter>) -> Option<Value> {
    debug_assert_eq!(
        iterator.ty().builtin.get(),
        Some(BuiltinType::TupleIterator)
    );
    next_item(iterator, tuple::item_at)
}

#[inline]
fn next_item<T: HeapObject>(
    iterator: Gc<SeqIter>,
    get: impl FnOnce(Gc<T>, usize) -> Option<Value>,
) -> Option<Value> {
    let sequence = iterator.sequence.get();
    let index = iterator.index.get();
    if sequence.is_none() || index == usize::MAX {
        cold_path();
        return None;
    }
    debug_assert!(
        Gc::<T>::downcast(sequence).is_some(),
        "guarded iterator source family"
    );
    // SAFETY: a list or tuple iterator's source is set at creation to an object of that
    // family and is only ever replaced by `None`, excluded above.
    let owner = unsafe { Gc::<T>::from_header(object_of(sequence).unwrap_unchecked()) };
    let item = get(owner, index);
    if item.is_some() {
        iterator.index.set(index + 1);
    } else {
        iterator.sequence.set_immediate(Value::NONE);
    }
    item
}

/// Advances a `str` iterator over a Latin-1 string without allocating.
///
/// The item is the
/// shared one-character string. `None` is a guard miss (another iterator kind, a wider
/// string, or singletons not yet created), so the caller takes [`iter_next`]; `Some(None)`
/// is exhaustion, after which the iterator has released its string as `iter_next` does.
#[inline]
pub fn str_next(rt: &Rt, iterator: Gc<SeqIter>) -> Option<Option<Value>> {
    if !matches!(
        iterator.ty().builtin.get(),
        Some(BuiltinType::StrAsciiIterator | BuiltinType::StrIterator)
    ) {
        return None;
    }
    let sequence = iterator.sequence.get();
    let index = iterator.index.get();
    if sequence.is_none() || index == usize::MAX {
        cold_path();
        return Some(None);
    }
    let text = Gc::<Str>::downcast(sequence)?;
    let Some(unit) = string::latin1_unit(text, index)? else {
        iterator.sequence.set_immediate(Value::NONE);
        return Some(None);
    };
    let item = rt.shared.get().consts.latin1_chars[usize::from(unit)];
    if item.is_unbound() {
        cold_path();
        return None;
    }
    iterator.index.set(index + 1);
    Some(Some(item))
}

/// Advances a builtin sequence iterator, retaining errors but discarding exhausted owners.
pub fn iter_next(rt: &mut Rt, iterator: Gc<SeqIter>) -> PyResult<Option<Value>> {
    let kind = iterator.ty().builtin.get();
    match kind {
        Some(BuiltinType::ListIterator) => return Ok(list_next(iterator)),
        Some(BuiltinType::TupleIterator) => return Ok(tuple_next(iterator)),
        Some(BuiltinType::StrAsciiIterator | BuiltinType::StrIterator) => {
            if let Some(item) = str_next(rt, iterator) {
                return Ok(item);
            }
        }
        _ => {}
    }
    let seq = iterator.sequence.get();
    if seq.is_none() {
        cold_path();
        return Ok(None);
    }
    let index = iterator.index.get();
    if index == usize::MAX {
        return Ok(None);
    }
    let reverse = kind == Some(BuiltinType::ListReverseIterator);
    let item = match kind {
        Some(BuiltinType::ListReverseIterator) => list::item_at(
            Gc::<List>::downcast(seq).expect("list iterator source"),
            index,
        ),
        Some(BuiltinType::StrAsciiIterator | BuiltinType::StrIterator) => string::item_at(
            rt,
            Gc::<Str>::downcast(seq).expect("str iterator source"),
            index,
        )?,
        Some(BuiltinType::BytesIterator | BuiltinType::ByteArrayIterator) => {
            bytes::item_at(seq, index)
        }
        _ => {
            if index > isize::MAX as usize {
                return Err(rt.raise(Exc::OverflowError, "iter index too large"));
            }
            let key = int::from_i64(rt, index as i64)?;
            match container::getitem(rt, seq, key) {
                Ok(item) => Some(item),
                Err(_) if rt.catch(Exc::IndexError) || rt.catch(Exc::StopIteration) => None,
                Err(raised) => return Err(raised),
            }
        }
    };
    if item.is_some() {
        iterator.index.set(if reverse {
            index.wrapping_sub(1)
        } else {
            index + 1
        });
    } else {
        iterator.sequence.set_immediate(Value::NONE);
    }
    Ok(item)
}

/// Advances a callable iterator; sentinel equality runs with the sentinel on the left.
pub fn callable_next(rt: &mut Rt, iterator: Value) -> PyResult<Option<Value>> {
    let fields = rt.fields(iterator).expect("callable iterator fields");
    let callable = fields.get(0);
    if callable.is_none() {
        return Ok(None);
    }
    let result = match call::call(rt, callable, &[], Value::NONE) {
        Ok(value) => value,
        Err(_) if rt.catch(Exc::StopIteration) => {
            fields.set(rt, 0, Value::NONE);
            fields.set(rt, 1, Value::NONE);
            return Ok(None);
        }
        Err(raised) => return Err(raised),
    };
    // The call exhausted this iterator reentrantly (gh-101892): CPython's cleared
    // `it_sentinel` makes the result count as exhaustion.
    if fields.get(0).is_none() {
        return Ok(None);
    }
    if compare::eq(rt, fields.get(1), result)? {
        fields.set(rt, 0, Value::NONE);
        fields.set(rt, 1, Value::NONE);
        return Ok(None);
    }
    Ok(Some(result))
}

const fn iterator_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
fn next_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iter_next(
        rt,
        Gc::<SeqIter>::downcast(this).expect("sequence iterator receiver"),
    )?
    .ok_or_else(|| rt.raise(Exc::StopIteration, ErrArg::Empty))
}
fn callable_next_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    callable_next(rt, this)?.ok_or_else(|| rt.raise(Exc::StopIteration, ErrArg::Empty))
}
fn hint_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let iterator = Gc::<SeqIter>::downcast(this).expect("sequence iterator receiver");
    let seq = iterator.sequence.get();
    if seq.is_none() {
        return int::from_i64(rt, 0);
    }
    let index = iterator.index.get();
    if iterator.ty() == rt.ty(BuiltinType::ListReverseIterator) {
        let length = list::len(Gc::<List>::downcast(seq).expect("list source"));
        let hint = if index < length { index + 1 } else { 0 };
        return int::from_i64(rt, hint as i64);
    }
    let length = if let Some(length) = sequence_length(iterator.ty().builtin.get(), seq) {
        length
    } else {
        if rt.type_of(seq).slot(Slot::Len).is_none() {
            return Ok(Value::NOT_IMPLEMENTED);
        }
        container::len(rt, seq)?
    };
    int::from_i64(rt, length.saturating_sub(iterator.index.get()) as i64)
}
fn sequence_length(kind: Option<BuiltinType>, sequence: Value) -> Option<usize> {
    match kind {
        Some(BuiltinType::ListIterator | BuiltinType::ListReverseIterator) => Some(list::len(
            Gc::<List>::downcast(sequence).expect("list source"),
        )),
        Some(BuiltinType::TupleIterator) => Some(tuple::len(
            Gc::<Tuple>::downcast(sequence).expect("tuple source"),
        )),
        Some(BuiltinType::StrAsciiIterator | BuiltinType::StrIterator) => Some(string::len(
            Gc::<Str>::downcast(sequence).expect("str source"),
        )),
        Some(BuiltinType::BytesIterator | BuiltinType::ByteArrayIterator) => bytes::len(sequence),
        _ => None,
    }
}

/// Resolves a canonical builtin through the runtime's module import hook.
pub(crate) fn pickle_builtin(rt: &mut Rt, name: &'static str) -> PyResult<Value> {
    let module = rt.import_module("builtins")?;
    let name = intern::intern_static(rt, name)?;
    attribute::getattr(rt, module, name)
}

fn reduce_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let iterator = Gc::<SeqIter>::downcast(this).expect("sequence iterator receiver");
    let reverse = iterator.ty() == rt.ty(BuiltinType::ListReverseIterator);
    // Import and attribute lookup can reenter Python and change the iterator's state.
    let constructor = pickle_builtin(rt, if reverse { "reversed" } else { "iter" })?;
    let sequence = iterator.sequence.get();
    let index = iterator.index.get();
    if !sequence.is_none() && index != usize::MAX {
        let args = tuple::from_slice(rt, &[sequence])?;
        let state = int::from_i64(rt, index as i64)?;
        return tuple::from_slice(rt, &[constructor, args, state]);
    }
    let empty = match iterator.ty().builtin.get() {
        Some(BuiltinType::ListIterator | BuiltinType::ListReverseIterator) => {
            list::from_slice(rt, &[])?
        }
        Some(BuiltinType::StrAsciiIterator | BuiltinType::StrIterator) => {
            rt.shared.get_mut().consts.empty_str
        }
        _ => rt.shared.get_mut().consts.empty_tuple,
    };
    let args = tuple::from_slice(rt, &[empty])?;
    tuple::from_slice(rt, &[constructor, args])
}

fn setstate_method(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    if !rt.has_type_flags(state, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "an integer is required"));
    }
    let state = int::to_exact(rt, state)?;
    let Some(mut state) = int::to_i64(state) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    };
    let iterator = Gc::<SeqIter>::downcast(this).expect("sequence iterator receiver");
    let sequence = iterator.sequence.get();
    if !sequence.is_none() {
        let kind = iterator.ty().builtin.get();
        if matches!(
            kind,
            Some(BuiltinType::ListIterator | BuiltinType::ListReverseIterator)
        ) {
            state = state.max(-1);
        } else {
            state = state.max(0);
        }
        if let Some(length) = sequence_length(kind, sequence) {
            let limit = if kind == Some(BuiltinType::ListReverseIterator) {
                length as i64 - 1
            } else {
                length as i64
            };
            state = state.min(limit);
        }
        iterator.index.set(state as usize);
    }
    Ok(Value::NONE)
}

fn callable_reduce_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let constructor = pickle_builtin(rt, "iter")?;
    let fields = rt.fields(this).expect("callable iterator fields");
    let callable = fields.get(0);
    let args = if callable.is_none() {
        let empty = rt.shared.get_mut().consts.empty_tuple;
        tuple::from_slice(rt, &[empty])?
    } else {
        tuple::from_slice(rt, &[callable, fields.get(1)])?
    };
    tuple::from_slice(rt, &[constructor, args])
}

/// Rejects direct construction of an internal builtin iterator type.
pub(crate) fn forbidden_new(
    rt: &mut Rt,
    class: Value,
    _args: &[Value],
    _names: Value,
) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("iterator class");
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot create '{}' instances", class.display_name()),
    ))
}
static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forbidden_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(next_method)),
    MethodDef::method("__length_hint__", NativeFn::NoArgs(hint_method)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce_method)),
    MethodDef::method("__setstate__", NativeFn::OneArg(setstate_method)),
];
static CALLABLE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forbidden_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(callable_next_method)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(callable_reduce_method)),
];

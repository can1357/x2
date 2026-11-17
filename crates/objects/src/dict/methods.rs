use abi::Value;

use crate::attribute;
use crate::container::{self, Consumed, GeneratorSink, SinkStep};
use crate::int;
use crate::list::{self, List};
use crate::tuple::{self, Tuple};
use crate::{
    BuiltinType, ErrArg, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, call, typeops,
};

use super::frozen;
use super::{
    Dict, DictEvent, DictIter, EMPTY, Entry, EntryKind, Exc, IterEntry, Location, Probe, clear,
    container_hash, contains, delitem, direct_source, eq, getitem, index_width, insert_absent,
    iter, iter_entry, iter_next, iter_value, iterator_reduction, len, locate, lookup, new,
    new_iter, new_with_type, next_entry, next_key_hash, notify, pop_key, rebuild, remove_at, repr,
    setitem, setitem_known_hash, storage, store_entry, views,
};

/// Dictionary methods installed at bootstrap.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(dict_new)),
    MethodDef::method("__init__", NativeFn::Keywords(dict_init)),
    MethodDef::method("__len__", NativeFn::NoArgs(length)),
    MethodDef::method("__getitem__", NativeFn::OneArg(get_item)).as_method_descriptor(),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: set_item,
        },
    ),
    MethodDef::method("__delitem__", NativeFn::OneArg(del_item)),
    MethodDef::method("__contains__", NativeFn::OneArg(has_key)).as_method_descriptor(),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
    MethodDef::method("__reversed__", NativeFn::NoArgs(reverse)),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof_method)),
    MethodDef::method("__eq__", NativeFn::OneArg(equal)),
    MethodDef::method("__ne__", NativeFn::OneArg(not_equal)),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)),
    MethodDef::none("__hash__"),
    MethodDef::method(
        "get",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: get,
        },
    ),
    MethodDef::method(
        "setdefault",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: setdefault,
        },
    ),
    MethodDef::method(
        "pop",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: pop,
        },
    ),
    MethodDef::method("popitem", NativeFn::NoArgs(popitem)),
    MethodDef::method("clear", NativeFn::NoArgs(clear_method)),
    MethodDef::method("copy", NativeFn::NoArgs(copy)),
    MethodDef::method("update", NativeFn::Keywords(update_method)),
    MethodDef::class_method(
        "fromkeys",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: fromkeys,
        },
    ),
    MethodDef::method("keys", NativeFn::NoArgs(keys)),
    MethodDef::method("values", NativeFn::NoArgs(values)),
    MethodDef::method("items", NativeFn::NoArgs(items)),
    MethodDef::method("__or__", NativeFn::OneArg(union)),
    MethodDef::method("__ror__", NativeFn::OneArg(reflected_union)),
    MethodDef::method("__ior__", NativeFn::OneArg(inplace_union)),
];

/// `frozendict` methods installed at bootstrap, in CPython's namespace order; the
/// read-only ones are the dict implementations, which take either table.
pub(super) static FROZEN_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(frozen::frozen_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(frozen::frozen_repr)),
    MethodDef::method("__hash__", NativeFn::NoArgs(frozen::frozen_hash)),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)),
    MethodDef::method("__eq__", NativeFn::OneArg(equal)),
    MethodDef::method("__ne__", NativeFn::OneArg(not_equal)),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
    MethodDef::method("__or__", NativeFn::OneArg(union)),
    MethodDef::method("__ror__", NativeFn::OneArg(reflected_union)),
    MethodDef::method("__len__", NativeFn::NoArgs(length)),
    MethodDef::method("__getitem__", NativeFn::OneArg(get_item)).as_method_descriptor(),
    MethodDef::method("__contains__", NativeFn::OneArg(has_key)).as_method_descriptor(),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof_method)),
    MethodDef::method(
        "get",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: get,
        },
    ),
    MethodDef::method("keys", NativeFn::NoArgs(keys)),
    MethodDef::method("items", NativeFn::NoArgs(items)),
    MethodDef::method("values", NativeFn::NoArgs(values)),
    MethodDef::class_method(
        "fromkeys",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: frozen::frozen_fromkeys,
        },
    ),
    MethodDef::method("copy", NativeFn::NoArgs(frozen::frozen_copy)),
    MethodDef::method("__reversed__", NativeFn::NoArgs(reverse)),
    MethodDef::method(
        "__getnewargs__",
        NativeFn::NoArgs(frozen::frozen_getnewargs),
    ),
];

/// Methods shared by forward and reverse dictionary iterators.
pub(super) static ITER_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(next)),
    MethodDef::method("__length_hint__", NativeFn::NoArgs(length_hint)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(iter_reduce)),
];

/// The table of a dict or frozendict receiver (the descriptor checked its type).
fn receiver(this: Value) -> Gc<Dict> {
    storage(this).expect("dict descriptor checked receiver")
}

fn dict_new(rt: &mut Rt, cls: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(cls).expect("__new__ class checked");
    let dict = new_with_type(rt, ty)?;
    Ok(dict.value(rt))
}

fn dict_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    update_args(rt, receiver(this), args, names, "dict")?;
    Ok(Value::NONE)
}

fn sizeof_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let dict = receiver(this);
    let size = typeops::allocation_size(rt, this)
        + dict.slots.get() * index_width(dict.slots.get())
        + dict.entries_cap.get() * dict.entry_words() * size_of::<Value>();
    int::from_i128(rt, size as i128)
}

fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, len(receiver(this)) as i64)
}
fn get_item(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    getitem(rt, receiver(this), key)
}
fn set_item(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    setitem(rt, receiver(this), args[0], args[1])?;
    Ok(Value::NONE)
}
fn del_item(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    delitem(rt, receiver(this), key)?;
    Ok(Value::NONE)
}
fn has_key(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    Ok(Value::from_bool(contains(rt, receiver(this), key)?))
}
fn iterate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iter(rt, receiver(this))
}
fn reverse(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iter(rt, receiver(this), BuiltinType::DictReverseKeyIterator)
}
fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    repr(rt, receiver(this))
}
fn equal(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    match storage(other) {
        Some(other) => Ok(Value::from_bool(eq(rt, receiver(this), other)?)),
        None => Ok(Value::NOT_IMPLEMENTED),
    }
}
fn not_equal(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    match equal(rt, this, other)? {
        Value::TRUE => Ok(Value::FALSE),
        Value::FALSE => Ok(Value::TRUE),
        other => Ok(other),
    }
}
const fn unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

fn get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    Ok(lookup(rt, receiver(this), args[0])?
        .unwrap_or_else(|| args.get(1).copied().unwrap_or(Value::NONE)))
}

fn setdefault(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let dict = receiver(this);
    let key = args[0];
    let hash = container_hash(rt, key, "dict key")?;
    let vacant = locate(rt, dict, key, hash)?;
    if let Location::Found { entry, .. } = vacant {
        return Ok(dict.entry_unhashed(entry).value);
    }
    let default = args.get(1).copied().unwrap_or(Value::NONE);
    insert_absent(rt, dict, key, default, hash, vacant)?;
    Ok(default)
}

fn pop(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    match pop_key(rt, receiver(this), args[0])? {
        Some(value) => Ok(value),
        None => args
            .get(1)
            .copied()
            .ok_or_else(|| rt.raise(Exc::KeyError, args[0])),
    }
}

fn popitem(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let dict = receiver(this);
    if len(dict) == 0 {
        return Err(rt.raise(Exc::KeyError, "popitem(): dictionary is empty"));
    }
    let mut index = dict.entries_len.get();
    loop {
        index -= 1;
        let entry = dict.entry(rt, index);
        if entry.key.is_missing() {
            continue;
        }
        let mut probe = Probe::new(entry.hash, dict.slots.get());
        while dict.bucket(probe.slot) != index {
            probe.advance();
        }
        let old = remove_at(rt, dict, probe.slot, index);
        dict.entries_len.set(index);
        return tuple::from_slice(rt, &[old.key, old.value]);
    }
}

fn clear_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    clear(rt, receiver(this));
    Ok(Value::NONE)
}

/// Copies ordered entries without invoking key hash or equality callbacks.
pub(super) fn copy_dict(rt: &mut Rt, source: Gc<Dict>) -> PyResult<Value> {
    let result = new(rt)?;
    copy_entries(rt, receiver(result), source, CopyMode::Copy)?;
    Ok(result)
}

enum CopyMode {
    Copy,
    Merge,
}

fn copy_entries(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>, mode: CopyMode) -> PyResult<()> {
    if len(source) == 0 {
        return Ok(());
    }
    let kind = if source.general() {
        EntryKind::General
    } else {
        EntryKind::Strings
    };
    let clone_table = match mode {
        CopyMode::Copy => len(source) >= source.entries_len.get() * 2 / 3,
        CopyMode::Merge => {
            len(source) == source.entries_len.get()
                && (source.slots.get() == 8 || len(source) > source.slots.get() / 3)
        }
    };
    if clone_table {
        let source_value = source.value(rt);
        notify(rt, target, DictEvent::Cloned, source_value, Value::UNBOUND);
        // These fast paths preserve consumed append credits. copy() can also preserve
        // holes; merging into an empty dict only clones appropriately sized dense tables.
        rebuild(rt, target, source.slots.get(), kind)?;
        let slots = source.slots.get();
        // SAFETY: both tables have `slots` buckets, the same entry layout (`kind`) and room
        // for `entries_len` entries (the same capacity); the buffers are distinct. Holes copy
        // as holes, keeping the source's append credits.
        unsafe {
            core::ptr::copy_nonoverlapping(
                source.entries.get(),
                target.entries.get(),
                source.entries_len.get() * source.entry_words(),
            );
            core::ptr::copy_nonoverlapping(
                source.indices.get(),
                target.indices.get(),
                slots * index_width(slots),
            );
        }
        rt.barrier(target);
        target.entries_len.set(source.entries_len.get());
        target.used.set(len(source));
        target.usable.set(source.usable.get());
        return Ok(());
    }
    let mut slots = 8_usize;
    while slots / 3 * 2 + slots % 3 * 2 / 3 < len(source) {
        slots *= 2;
    }
    rebuild(rt, target, slots, kind)?;
    for index in 0..source.entries_len.get() {
        let entry = source.entry(rt, index);
        if !entry.key.is_missing() {
            append_unique(rt, target, entry);
        }
    }
    Ok(())
}

fn append_unique(rt: &mut Rt, target: Gc<Dict>, entry: Entry) {
    notify(rt, target, DictEvent::Added, entry.key, entry.value);
    let index = target.entries_len.get();
    let mut probe = Probe::new(entry.hash, target.slots.get());
    while target.bucket(probe.slot) != EMPTY {
        probe.advance();
    }
    store_entry(rt, target, index, entry);
    target.set_bucket(probe.slot, index);
    target.entries_len.set(index + 1);
    target.used.set(index + 1);
    target.usable.set(target.usable.get() - 1);
    target.changed(rt);
}

fn copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    copy_dict(rt, receiver(this))
}

/// Copies `source`'s ordered entries into the empty table `target` without callbacks.
pub(super) fn copy_into(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>) -> PyResult<()> {
    copy_entries(rt, target, source, CopyMode::Copy)
}

pub(super) fn update_args(
    rt: &mut Rt,
    dict: Gc<Dict>,
    args: &[Value],
    names: Value,
    name: &str,
) -> PyResult<()> {
    let kw = Gc::<Tuple>::downcast(names);
    let nkw = kw.map_or(0, tuple::len);
    let positional = args.len() - nkw;
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected at most 1 argument, got {positional}"),
        ));
    }
    if positional == 1 {
        update(rt, dict, args[0])?;
    }
    if let Some(kw) = kw {
        for index in 0..nkw {
            setitem(rt, dict, tuple::item(kw, index), args[positional + index])?;
        }
    }
    Ok(())
}

fn update_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    update_args(rt, receiver(this), args, names, "update")?;
    Ok(Value::NONE)
}

/// Merges a dictionary retaining builtin iteration, checking size after each callback.
pub(super) fn merge_dict(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>) -> PyResult<()> {
    if source == target {
        return Ok(());
    }
    if len(target) == 0 {
        return copy_entries(rt, target, source, CopyMode::Merge);
    }
    let size = len(source);
    let mut cursor = 0;
    while let Some(entry) = next_entry(source, &mut cursor) {
        let hash = source.entry_hash(rt, entry);
        setitem_known_hash(rt, target, entry.key, entry.value, hash)?;
        if len(source) != size {
            return Err(rt.raise(Exc::RuntimeError, "dict mutated during update"));
        }
    }
    Ok(())
}

/// Merges through one previously resolved `keys` method and per-key subscriptions.
pub(super) fn merge_keys(
    rt: &mut Rt,
    target: Gc<Dict>,
    source: Value,
    keys: Value,
) -> PyResult<()> {
    let keys = call::call(rt, keys, &[], Value::NONE)?;
    let keys = if keys.is_list() {
        keys
    } else {
        let iterable = if keys.is_tuple() {
            keys
        } else {
            match container::iter(rt, keys) {
                Ok(iterator) => iterator,
                Err(_) if rt.catch(Exc::TypeError) => {
                    // CPython 3.15's `method_output_as_list`.
                    let owner = typeops::fully_qualified_name(rt, rt.type_of(source))?;
                    let result = typeops::fully_qualified_name(rt, rt.type_of(keys))?;
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!("{owner}.keys() must return an iterable, not {result}"),
                    ));
                }
                Err(error) => return Err(error),
            }
        };
        let values = list::from_slice(rt, &[])?;
        list::extend(
            rt,
            Gc::<List>::downcast(values).expect("new keys list"),
            iterable,
        )?;
        values
    };
    let iterator = container::iter(rt, keys)?;
    while let Some(key) = container::next(rt, iterator)? {
        let value = container::getitem(rt, source, key)?;
        setitem(rt, target, key, value)?;
    }
    Ok(())
}

/// Merges a mapping or an iterable of key-value pairs.
pub(super) fn update(rt: &mut Rt, target: Gc<Dict>, source: Value) -> PyResult<()> {
    if let Some(source) = direct_source(rt, source) {
        return merge_dict(rt, target, source);
    }
    let keys_name = rt.name(Name::Keys);
    if let Some(keys) = attribute::getattr_opt(rt, source, keys_name)? {
        return merge_keys(rt, target, source, keys);
    }
    let iterator = container::iter(rt, source)?;
    let mut sink = PairSink { target, ordinal: 0 };
    // A generator of exact 2-tuples with immediate-number or exact-string keys runs in one
    // driver activation; a declined pair takes the general step, then the generator resumes.
    loop {
        match container::consume(rt, iterator, &mut sink) {
            None => break,
            Some(Ok(Consumed::Exhausted | Consumed::Stopped)) => return Ok(()),
            Some(Ok(Consumed::Declined(pair))) => {
                merge_pair(rt, target, pair, sink.ordinal)?;
                sink.ordinal += 1;
            }
            Some(Err(raised)) => return Err(raised),
        }
    }
    let mut ordinal = sink.ordinal;
    while let Some(pair) = container::next(rt, iterator)? {
        merge_pair(rt, target, pair, ordinal)?;
        ordinal += 1;
    }
    Ok(())
}

/// Stores one element of a key-value pair sequence: element `ordinal` must be a 2-item
/// iterable.
fn merge_pair(rt: &mut Rt, target: Gc<Dict>, pair: Value, ordinal: usize) -> PyResult<()> {
    let pair = if pair.is_list() || pair.is_tuple() {
        pair
    } else {
        // `PySequence_Fast(item, "object is not iterable")`; a `TypeError` gets CPython's
        // note naming the element.
        let converted = (|| {
            let iterator = match container::iter(rt, pair) {
                Ok(iterator) => iterator,
                Err(_) if rt.catch(Exc::TypeError) => {
                    return Err(rt.raise(Exc::TypeError, "object is not iterable"));
                }
                Err(error) => return Err(error),
            };
            let values = list::from_slice(rt, &[])?;
            list::extend(
                rt,
                Gc::<List>::downcast(values).expect("new list"),
                iterator,
            )?;
            Ok(values)
        })();
        match converted {
            Ok(values) => values,
            Err(raised) if !rt.pending_matches(Exc::TypeError) => return Err(raised),
            Err(_) => {
                return Err(crate::typeops::add_note(rt, |_| {
                    Ok(format!(
                        "Cannot convert dictionary update sequence element #{ordinal} to a sequence"
                    ))
                }));
            }
        }
    };
    let count = container::len(rt, pair)?;
    if count != 2 {
        return Err(rt.raise(
            Exc::ValueError,
            format!(
                "dictionary update sequence element #{ordinal} has length {count}; 2 is required"
            ),
        ));
    }
    let zero = Value::int(0).expect("immediate constant");
    let one = Value::int(1).expect("immediate constant");
    let key = container::getitem(rt, pair, zero)?;
    let value = container::getitem(rt, pair, one)?;
    setitem(rt, target, key, value)?;
    Ok(())
}

/// The [`GeneratorSink`] of `dict(pairs)`/`dict.update(pairs)` fed by a generator: exact
/// 2-tuples whose key hashes and compares without Python.
struct PairSink {
    target: Gc<Dict>,
    ordinal: usize,
}

impl GeneratorSink for PairSink {
    fn accept(&mut self, rt: &mut Rt, pair: Value) -> PyResult<SinkStep> {
        let Some(pair_tuple) = Gc::<Tuple>::exact(pair).filter(|items| tuple::len(*items) == 2)
        else {
            return Ok(SinkStep::Decline);
        };
        let (key, value) = (tuple::item(pair_tuple, 0), tuple::item(pair_tuple, 1));
        match super::set_fast(rt, self.target, key, value) {
            Some(result) => {
                result?;
                self.ordinal += 1;
                Ok(SinkStep::Next)
            }
            None => Ok(SinkStep::Decline),
        }
    }
}

fn fromkeys(rt: &mut Rt, cls: Value, args: &[Value]) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(cls).expect("classmethod receiver");
    let result = typeops::call_type(rt, ty, &[], Value::NONE)?;
    let default = args.get(1).copied().unwrap_or(Value::NONE);
    if let Some(target) = Gc::<Dict>::exact(result)
        && len(target) == 0
        && let Some(size) = sized_key_source(rt, args[0])
    {
        // CPython's `_PyDict_FromKeys` for an exact dict from an exact dict, set or
        // frozenset: one resize for the source's size, then the source's stored hashes.
        rebuild(rt, target, presize_slots(size), EntryKind::General)?;
        let source = args[0];
        let mut cursor = 0;
        if let Some(keys) = Gc::<Dict>::exact(source) {
            while let Some((key, hash)) = next_key_hash(rt, keys, &mut cursor) {
                setitem_known_hash(rt, target, key, default, hash)?;
            }
        } else {
            while let Some((key, hash)) = crate::set::next_entry(source, &mut cursor) {
                setitem_known_hash(rt, target, key, default, hash)?;
            }
        }
        return Ok(result);
    }
    let iterator = container::iter(rt, args[0])?;
    // An exact dict stores directly; a subclass may override `__setitem__`.
    let exact = Gc::<Dict>::exact(result);
    while let Some(key) = container::next(rt, iterator)? {
        match exact {
            Some(target) => setitem(rt, target, key, default)?,
            None => container::setitem(rt, result, key, default)?,
        }
    }
    Ok(result)
}

/// The size of `source` when it is an exact dict, set or frozenset (`dict.fromkeys`'s
/// presized sources).
fn sized_key_source(rt: &Rt, source: Value) -> Option<usize> {
    if let Some(keys) = Gc::<Dict>::exact(source) {
        return Some(len(keys));
    }
    if rt.is_exact(source, BuiltinType::Set) || rt.is_exact(source, BuiltinType::FrozenSet) {
        return crate::set::len_any(source);
    }
    None
}

/// CPython's `estimate_log2_keysize` as a bucket count: the smallest table (at least 8
/// buckets) whose usable two thirds hold `size` entries with room to spare.
fn presize_slots(size: usize) -> usize {
    let wanted = size.saturating_mul(3).saturating_add(1) / 2;
    let bits = usize::BITS - wanted.leading_zeros();
    1_usize << bits.max(3)
}

fn keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    views::new(rt, receiver(this), BuiltinType::DictKeys)
}
fn values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    views::new(rt, receiver(this), BuiltinType::DictValues)
}
fn items(rt: &mut Rt, this: Value) -> PyResult<Value> {
    views::new(rt, receiver(this), BuiltinType::DictItems)
}

fn union(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(right) = storage(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    // CPython's `frozendict_or`: an empty exact operand returns the other one unchanged.
    if rt.is_exact(this, BuiltinType::FrozenDict) {
        if len(receiver(this)) == 0 && rt.is_exact(other, BuiltinType::FrozenDict) {
            return Ok(other);
        }
        if len(right) == 0
            && (rt.is_exact(other, BuiltinType::FrozenDict)
                || rt.is_exact(other, BuiltinType::Dict))
        {
            return Ok(this);
        }
    }
    merge(rt, receiver(this), other)
}
fn reflected_union(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(left) = storage(other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    merge(rt, left, this)
}
/// `left | right`: a copy of `left` updated from `right`, an exact frozendict when `left`
/// is a frozendict table and an exact dict otherwise.
fn merge(rt: &mut Rt, left: Gc<Dict>, right: Value) -> PyResult<Value> {
    let result = copy_dict(rt, left)?;
    update(rt, receiver(result), right)?;
    if frozen::is_frozen(left) {
        return frozen::frozen_from_dict(rt, receiver(result));
    }
    Ok(result)
}
fn inplace_union(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    update(rt, receiver(this), other)?;
    Ok(this)
}

const fn iter_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
fn next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let it = Gc::<DictIter>::downcast(this).expect("iterator descriptor receiver");
    iter_next(rt, it)?.ok_or_else(|| rt.raise(Exc::StopIteration, ErrArg::Empty))
}
fn iter_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let it = Gc::<DictIter>::downcast(this).expect("dict iterator receiver");
    let items = list::from_slice(rt, &[])?;
    let output = Gc::<List>::downcast(items).expect("reduction list");
    if let Some(dict) = storage(it.dict.get()) {
        if it.failed.get() || len(dict) != it.size.get() {
            return Err(rt.raise(
                Exc::RuntimeError,
                "dictionary changed size during iteration",
            ));
        }
        if it.remaining.get() < 0 {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            ));
        }
        let ty = it.ty().builtin.get().expect("dict iterator type");
        let mut cursor = it.cursor.get();
        let mut remaining = it.remaining.get();
        loop {
            match iter_entry(dict, ty, &mut cursor, &mut remaining) {
                IterEntry::Item(entry) => {
                    let value = iter_value(rt, ty, entry)?;
                    list::append(rt, output, value)?;
                }
                IterEntry::End => break,
                IterEntry::KeysChanged => {
                    return Err(rt.raise(
                        Exc::RuntimeError,
                        "dictionary keys changed during iteration",
                    ));
                }
            }
        }
    }
    iterator_reduction(rt, items)
}

fn length_hint(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let it = Gc::<DictIter>::downcast(this).expect("iterator descriptor receiver");
    let count = storage(it.dict.get())
        .filter(|d| len(*d) == it.size.get() && !it.failed.get())
        .map_or(0, |_| it.remaining.get());
    // CPython converts dict iterator hints as unsigned, even after reverse overproduction.
    int::from_i128(rt, count as usize as i128)
}

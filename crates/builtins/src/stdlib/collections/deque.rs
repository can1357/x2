//! A GC-traced, geometrically grown ring: both endpoint operations are amortised O(1).

use super::*;
use objects::list::List;
use objects::{ErrArg, RichOp, TypeFlags, compare, list, mro, repr, string, typeops};

const STORAGE: usize = 0;
const HEAD: usize = 1;
const LENGTH: usize = 2;
const MAXLEN: usize = 3;
const EPOCH: usize = 4;
const SOURCE: usize = 0;
const POSITION: usize = 1;
const REMAINING: usize = 2;
const EXPECTED: usize = 3;

/// Installs the deque and its two native iterator types.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for (key, name, fields, flags, methods) in [
        (
            &DEQUE,
            "deque",
            5,
            TypeFlags::BASE_TYPE
                .union(TypeFlags::SEQUENCE)
                .union(TypeFlags::SUPPORTS_WEAKREF),
            METHODS,
        ),
        (
            &DEQUE_ITERATOR,
            "_deque_iterator",
            4,
            TypeFlags::NONE,
            ITER_METHODS,
        ),
        (
            &DEQUE_REVERSE_ITERATOR,
            "_deque_reverse_iterator",
            4,
            TypeFlags::NONE,
            REVERSE_METHODS,
        ),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "collections",
                doc: if core::ptr::eq(key, &DEQUE) {
                    Some("A list-like sequence optimized for data accesses near its endpoints.")
                } else {
                    None
                },
                layout: instance::layout(fields),
                flags,
                methods,
            },
            &[],
        )?;
        vm.register_type(key, ty);
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
    }
    Ok(())
}

const fn small(value: usize) -> Value {
    Value::int(value as i64).expect("allocated ring indices fit immediate ints")
}

/// The ring index or count in field `index` of the deque behind `state`.
fn counter(state: Fields, index: usize) -> usize {
    let value = state.get(index);
    debug_assert!(value.is_int(), "ring counters are immediate ints");
    value.as_int() as usize
}

fn unsigned(rt: &Rt, this: Value, index: usize) -> usize {
    counter(fields(rt, this), index)
}

pub(super) fn length(rt: &Rt, this: Value) -> usize {
    unsigned(rt, this, LENGTH)
}

/// The storage of the deque behind `state`; its length is the ring's capacity.
fn ring(state: Fields) -> Gc<List> {
    Gc::<List>::exact(state.get(STORAGE)).expect("deque storage")
}

fn capacity(rt: &Rt, this: Value) -> usize {
    list::len(ring(fields(rt, this)))
}

/// The storage position `index` places after `head` in a ring of `capacity`.
#[inline]
fn position(head: usize, index: usize, capacity: usize) -> usize {
    let position = head + index;
    if position < capacity {
        position
    } else {
        position % capacity
    }
}

/// Item `index` of the deque behind `state`.
fn ring_item(state: Fields, index: usize) -> Value {
    let values = ring(state);
    let physical = position(counter(state, HEAD), index, list::len(values));
    list::item_at(values, physical).expect("occupied ring position")
}

/// Stores `value` as item `index` of the deque behind `state`.
fn ring_store(rt: &Rt, state: Fields, index: usize, value: Value) {
    let values = ring(state);
    let physical = position(counter(state, HEAD), index, list::len(values));
    // SAFETY: `position` is below the capacity, which is the length of the storage.
    unsafe { list::set_item_unchecked(rt, values, physical, value) };
}

fn item(rt: &Rt, this: Value, index: usize) -> Value {
    ring_item(fields(rt, this), index)
}

fn store(rt: &Rt, this: Value, index: usize, value: Value) {
    ring_store(rt, fields(rt, this), index, value);
}

/// Invalidates the iterators of the deque behind `state`.
fn advance_epoch(rt: &Rt, state: Fields) {
    // Epochs are non-allocating immediates, including after an impractically long run.
    let epoch = state.get(EPOCH).as_int();
    let next = (epoch + 1) & ((1_i64 << 40) - 1);
    state.set(rt, EPOCH, Value::int(next).expect("deque epoch fits an immediate"));
}

fn changed(rt: &Rt, this: Value) {
    advance_epoch(rt, fields(rt, this));
}

fn check_epoch(rt: &mut Rt, this: Value, epoch: Value) -> PyResult<()> {
    if field(rt, this, EPOCH) == epoch {
        Ok(())
    } else {
        Err(rt.raise(Exc::RuntimeError, "deque mutated during iteration"))
    }
}

/// Makes room for one more item in the deque behind `state`.
fn reserve(rt: &mut Rt, state: Fields) -> PyResult<()> {
    let count = counter(state, LENGTH);
    if count < list::len(ring(state)) {
        return Ok(());
    }
    let cap = count.saturating_mul(2).max(16);
    if cap > isize::MAX as usize / size_of::<Value>() || cap as u64 >= (1_u64 << 46) {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    let values = list::from_slice(rt, &[])?;
    let values_list = Gc::<List>::exact(values).expect("new list");
    for i in 0..cap {
        let value = if i < count {
            ring_item(state, i)
        } else {
            Value::NONE
        };
        list::append(rt, values_list, value)?;
    }
    state.set(rt, STORAGE, values);
    state.set(rt, HEAD, small(0));
    Ok(())
}

fn new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let this = new_instance(rt, class)?;
    let values = list::from_slice(rt, &[])?;
    set(rt, this, STORAGE, values);
    for index in [HEAD, LENGTH, EPOCH] {
        set(rt, this, index, small(0));
    }
    set(rt, this, MAXLEN, Value::NONE);
    Ok(this)
}

fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keys = Gc::<tuple::Tuple>::downcast(names);
    let keywords = keys.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if keywords > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("deque() takes at most 2 keyword arguments ({keywords} given)"),
        ));
    }
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("deque() takes at most 2 arguments ({} given)", args.len()),
        ));
    }
    let mut iterable = args.first().copied().filter(|_| positional > 0);
    let mut maxlen = args.get(1).copied().filter(|_| positional > 1);
    for i in 0..keywords {
        let name = tuple::item(keys.expect("keyword tuple"), i);
        let slot = if crate::module::name_is(name, "iterable") {
            &mut iterable
        } else if crate::module::name_is(name, "maxlen") {
            &mut maxlen
        } else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "deque() got an unexpected keyword argument '{}'",
                    *Gc::<string::Str>::downcast(name).expect("keyword")
                ),
            ));
        };
        if slot.is_some() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for deque() given by name ('{}') and position ({})",
                    *Gc::<string::Str>::downcast(name).expect("keyword"),
                    if crate::module::name_is(name, "iterable") {
                        1
                    } else {
                        2
                    }
                ),
            ));
        }
        *slot = Some(args[positional + i]);
    }
    let limit = match maxlen.filter(|value| !value.is_none()) {
        None => Value::NONE,
        Some(value) => {
            if !value.is_int_or_bool()
                && !value.is_bigint()
                && rt.type_of(value).slot(Slot::Index).is_none()
            {
                return Err(rt.raise(Exc::TypeError, "an integer is required"));
            }
            let value = ssize(rt, value)?;
            if value < 0 {
                return Err(rt.raise(Exc::ValueError, "maxlen must be non-negative"));
            }
            int::from_i64(rt, value as i64)?
        }
    };
    set(rt, this, MAXLEN, limit);
    clear(rt, this)?;
    if let Some(iterable) = iterable {
        extend(rt, this, iterable)?;
    }
    Ok(Value::NONE)
}

#[derive(Clone, Copy)]
enum End {
    Left,
    Right,
}

fn push(rt: &mut Rt, this: Value, value: Value, end: End) -> PyResult<Value> {
    let state = fields(rt, this);
    let limit = state.get(MAXLEN);
    if !limit.is_none() {
        if limit == small(0) {
            advance_epoch(rt, state);
            return Ok(Value::NONE);
        }
        if counter(state, LENGTH) == int::to_i64(limit).expect("maxlen") as usize {
            take(
                rt,
                this,
                if matches!(end, End::Left) {
                    End::Right
                } else {
                    End::Left
                },
            )?;
        }
    }
    reserve(rt, state)?;
    let count = counter(state, LENGTH);
    if matches!(end, End::Left) {
        let capacity = list::len(ring(state));
        let head = position(counter(state, HEAD), capacity - 1, capacity);
        state.set(rt, HEAD, small(head));
        ring_store(rt, state, 0, value);
    } else {
        ring_store(rt, state, count, value);
    }
    state.set(rt, LENGTH, small(count + 1));
    advance_epoch(rt, state);
    Ok(Value::NONE)
}

fn take(rt: &mut Rt, this: Value, end: End) -> PyResult<Value> {
    let state = fields(rt, this);
    let count = counter(state, LENGTH);
    if count == 0 {
        return Err(rt.raise(Exc::IndexError, "pop from an empty deque"));
    }
    let values = ring(state);
    let capacity = list::len(values);
    let head = counter(state, HEAD);
    let index = if matches!(end, End::Left) {
        0
    } else {
        count - 1
    };
    let physical = position(head, index, capacity);
    let value = list::item_at(values, physical).expect("occupied ring position");
    // SAFETY: `item_at` found `physical` below the length of the storage.
    unsafe { list::set_item_unchecked(rt, values, physical, Value::NONE) };
    if matches!(end, End::Left) {
        state.set(rt, HEAD, small(position(head, 1, capacity)));
    }
    state.set(rt, LENGTH, small(count - 1));
    advance_epoch(rt, state);
    Ok(value)
}

fn append(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    push(rt, this, value, End::Right)
}

/// `deque.append(value)` on a deque, for native callers ([`super::deque_append`]).
pub(super) fn append_value(rt: &mut Rt, this: Value, value: Value) -> PyResult<()> {
    push(rt, this, value, End::Right).map(drop)
}
fn appendleft(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    push(rt, this, value, End::Left)
}
fn pop(rt: &mut Rt, this: Value) -> PyResult<Value> {
    take(rt, this, End::Right)
}
pub(super) fn popleft(rt: &mut Rt, this: Value) -> PyResult<Value> {
    take(rt, this, End::Left)
}

/// The trace bodies (`MethodDef::with_trace`) of the endpoint operations and `__len__`: none
/// runs Python (items are stored and taken, never compared) and every one either completes or
/// raises before its first effect (`pop from an empty deque`).
fn trace_append(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[item] = args else {
        return None;
    };
    names.is_none().then(|| append(rt, this, item))
}
fn trace_appendleft(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[item] = args else {
        return None;
    };
    names.is_none().then(|| appendleft(rt, this, item))
}
fn trace_pop(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    (args.is_empty() && names.is_none()).then(|| pop(rt, this))
}
fn trace_popleft(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    (args.is_empty() && names.is_none()).then(|| popleft(rt, this))
}
fn trace_len(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    (args.is_empty() && names.is_none()).then(|| len(rt, this))
}

pub(super) fn clear(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if length(rt, this) != 0 {
        let values = list::from_slice(rt, &[])?;
        set(rt, this, STORAGE, values);
        set(rt, this, HEAD, small(0));
        set(rt, this, LENGTH, small(0));
        changed(rt, this);
    }
    Ok(Value::NONE)
}

fn snapshot(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let values = list::from_slice(rt, &[])?;
    let result = Gc::<List>::exact(values).expect("new list");
    list::extend(rt, result, this)?;
    Ok(values)
}

fn extend_end(rt: &mut Rt, this: Value, source: Value, end: End) -> PyResult<Value> {
    let source = if source == this {
        snapshot(rt, this)?
    } else {
        source
    };
    if let Some(result) = extend_exact(rt, this, source, end) {
        return result;
    }
    let iterator = container::iter(rt, source)?;
    while let Some(value) = container::next(rt, iterator)? {
        push(rt, this, value, end)?;
    }
    Ok(Value::NONE)
}
fn extend(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    extend_end(rt, this, source, End::Right)
}
fn extendleft(rt: &mut Rt, this: Value, source: Value) -> PyResult<Value> {
    extend_end(rt, this, source, End::Left)
}

fn trace_extend(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[source] = args else {
        return None;
    };
    if !names.is_none() {
        return None;
    }
    extend_exact(rt, this, source, End::Right)
}

fn extend_exact(rt: &mut Rt, this: Value, source: Value, end: End) -> Option<PyResult<Value>> {
    let result = if let Some(items) = Gc::<tuple::Tuple>::exact(source) {
        tuple::as_slice(&items)
            .iter()
            .try_for_each(|&item| push(rt, this, item, end).map(drop))
    } else {
        let items = Gc::<List>::exact(source).filter(|&items| !list::has_holes(items))?;
        (0..list::len(items)).try_for_each(|index| {
            let item = list::item_at(items, index).expect("unchanged list");
            push(rt, this, item, end).map(drop)
        })
    };
    Some(result.map(|()| Value::NONE))
}

fn len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let count = length(rt, this);
    int::from_i128(rt, count as i128)
}
fn maxlen(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, MAXLEN))
}

fn index_value(rt: &mut Rt, value: Value) -> PyResult<isize> {
    if !value.is_int_or_bool()
        && !value.is_bigint()
        && rt.type_of(value).slot(Slot::Index).is_none()
    {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "sequence index must be integer, not '{}'",
                rt.type_name(value)
            ),
        ));
    }
    number::index_isize(rt, value, Some(Exc::IndexError))
}
fn subscript(rt: &mut Rt, this: Value, value: Value) -> PyResult<usize> {
    let index = index_value(rt, value)?;
    let count = length(rt, this) as isize;
    let index = if index < 0 {
        index.saturating_add(count)
    } else {
        index
    };
    if index < 0 || index >= count {
        Err(rt.raise(Exc::IndexError, "deque index out of range"))
    } else {
        Ok(index as usize)
    }
}
fn getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let index = subscript(rt, this, key)?;
    Ok(item(rt, this, index))
}
fn setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let index = subscript(rt, this, args[0])?;
    store(rt, this, index, args[1]);
    Ok(Value::NONE)
}
fn delete_at(rt: &mut Rt, this: Value, index: usize) -> PyResult<()> {
    let count = length(rt, this);
    // Move the nearer half, preserving endpoint complexity for del d[0]/d[-1].
    if index < count / 2 {
        for i in (1..=index).rev() {
            let value = item(rt, this, i - 1);
            store(rt, this, i, value);
        }
        take(rt, this, End::Left)?;
    } else {
        for i in index..count - 1 {
            let value = item(rt, this, i + 1);
            store(rt, this, i, value);
        }
        take(rt, this, End::Right)?;
    }
    Ok(())
}
fn delitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let index = subscript(rt, this, key)?;
    delete_at(rt, this, index)?;
    Ok(Value::NONE)
}

fn insert(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let index = ssize(rt, args[0])?;
    let count = length(rt, this);
    if field(rt, this, MAXLEN) != Value::NONE && field(rt, this, MAXLEN) == small(count) {
        return Err(rt.raise(Exc::IndexError, "deque already at its maximum size"));
    }
    let index = if index < 0 {
        index.saturating_add(count as isize).max(0) as usize
    } else {
        (index as usize).min(count)
    };
    if index < count / 2 {
        push(rt, this, args[1], End::Left)?;
        for i in 0..index {
            let value = item(rt, this, i + 1);
            store(rt, this, i, value);
        }
    } else {
        push(rt, this, args[1], End::Right)?;
        for i in (index..count).rev() {
            let value = item(rt, this, i);
            store(rt, this, i + 1, value);
        }
    }
    store(rt, this, index, args[1]);
    Ok(Value::NONE)
}

fn reverse(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let count = length(rt, this);
    for i in 0..count / 2 {
        let a = item(rt, this, i);
        let b = item(rt, this, count - 1 - i);
        store(rt, this, i, b);
        store(rt, this, count - 1 - i, a);
    }
    // CPython deliberately does not invalidate iterators for reverse or assignment.
    Ok(Value::NONE)
}
fn rotate(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let n = if let Some(value) = args.first() {
        ssize(rt, *value)?
    } else {
        1
    };
    let count = length(rt, this);
    if count <= 1 {
        return Ok(Value::NONE);
    }
    let mut n = n % count as isize;
    if n > count as isize / 2 {
        n -= count as isize;
    }
    if n < -(count as isize / 2) {
        n += count as isize;
    }
    if count == capacity(rt, this) {
        let head = (unsigned(rt, this, HEAD) as isize - n).rem_euclid(count as isize);
        set(rt, this, HEAD, small(head as usize));
        changed(rt, this);
        return Ok(Value::NONE);
    }
    if n >= 0 {
        for _ in 0..n {
            let value = take(rt, this, End::Right)?;
            push(rt, this, value, End::Left)?;
        }
    } else {
        for _ in 0..-n {
            let value = take(rt, this, End::Left)?;
            push(rt, this, value, End::Right)?;
        }
    }
    changed(rt, this);
    Ok(Value::NONE)
}

enum Search {
    Count,
    Contains,
    Remove,
    Index,
}
fn search(
    rt: &mut Rt,
    this: Value,
    value: Value,
    start: usize,
    stop: usize,
    mode: Search,
) -> PyResult<Value> {
    let epoch = field(rt, this, EPOCH);
    let mut count = 0;
    for i in start..stop.min(length(rt, this)) {
        let candidate = item(rt, this, i);
        let equal = compare::eq(rt, candidate, value)?;
        if equal {
            match mode {
                Search::Contains => return Ok(Value::TRUE),
                Search::Index => return int::from_i128(rt, i as i128),
                Search::Count | Search::Remove => {}
            }
        }
        if field(rt, this, EPOCH) != epoch {
            return Err(rt.raise(
                if matches!(mode, Search::Remove) {
                    Exc::IndexError
                } else {
                    Exc::RuntimeError
                },
                "deque mutated during iteration",
            ));
        }
        if equal {
            if matches!(mode, Search::Remove) {
                delete_at(rt, this, i)?;
                return Ok(Value::NONE);
            }
            count += 1;
        }
    }
    match mode {
        Search::Count => int::from_i128(rt, count),
        Search::Contains => Ok(Value::FALSE),
        Search::Index => Err(rt.raise(Exc::ValueError, "deque.index(x): x not in deque")),
        Search::Remove => Err(rt.raise(Exc::ValueError, "deque.remove(x): x not in deque")),
    }
}
fn count(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let stop = length(rt, this);
    search(rt, this, value, 0, stop, Search::Count)
}
fn contains(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let stop = length(rt, this);
    search(rt, this, value, 0, stop, Search::Contains)
}
fn remove(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let stop = length(rt, this);
    search(rt, this, value, 0, stop, Search::Remove)
}
fn index_bound(rt: &mut Rt, value: Option<Value>, default: isize) -> PyResult<isize> {
    let Some(value) = value else {
        return Ok(default);
    };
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
}

fn index(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let start = index_bound(rt, args.get(1).copied(), 0)?;
    let stop = index_bound(rt, args.get(2).copied(), isize::MAX)?;
    let count = length(rt, this) as isize;
    let bound = |value: isize| {
        if value < 0 {
            value.saturating_add(count).max(0) as usize
        } else {
            value as usize
        }
    };
    search(rt, this, args[0], bound(start), bound(stop), Search::Index)
}

fn is_deque(rt: &mut Rt, value: Value) -> bool {
    let base = registered(rt, &DEQUE);
    mro::is_subtype(rt.type_of(value), base)
}
fn compare_deques(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !is_deque(rt, other) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if matches!(op, RichOp::Eq | RichOp::Ne) {
        if this == other {
            return Ok(Value::from_bool(matches!(op, RichOp::Eq)));
        }
        if length(rt, this) != length(rt, other) {
            return Ok(Value::from_bool(matches!(op, RichOp::Ne)));
        }
    }
    let a = container::iter(rt, this)?;
    let b = container::iter(rt, other)?;
    loop {
        let x = container::next(rt, a)?;
        let y = container::next(rt, b)?;
        match (x, y) {
            (Some(x), Some(y)) => {
                if !compare::eq(rt, x, y)? {
                    return compare::compare_bool(rt, x, y, op).map(Value::from_bool);
                }
            }
            (x, y) => {
                let result = match op {
                    RichOp::Lt => y.is_some(),
                    RichOp::Le => x.is_none(),
                    RichOp::Eq => x.is_none() && y.is_none(),
                    RichOp::Ne => x.is_some() || y.is_some(),
                    RichOp::Gt => x.is_some(),
                    RichOp::Ge => y.is_none(),
                };
                return Ok(Value::from_bool(result));
            }
        }
    }
}
fn eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_deques(rt, this, other, RichOp::Eq)
}
fn ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_deques(rt, this, other, RichOp::Ne)
}
fn lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_deques(rt, this, other, RichOp::Lt)
}
fn le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_deques(rt, this, other, RichOp::Le)
}
fn gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_deques(rt, this, other, RichOp::Gt)
}
fn ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare_deques(rt, this, other, RichOp::Ge)
}

fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = rt.repr_guard(this, |rt| {
        let values = list::from_slice(rt, &[])?;
        let values_list = Gc::<List>::exact(values).expect("new list");
        list::extend(rt, values_list, this)?;
        let limit = field(rt, this, MAXLEN);
        let name = type_name(rt, this);
        let text = repr::repr(rt, values)?;
        let text = Gc::<string::Str>::downcast(text).expect("repr string");
        let limit_text = if limit.is_none() {
            None
        } else {
            let rendered = int::repr(rt, limit)?;
            Some(Gc::<string::Str>::downcast(rendered).expect("integer repr"))
        };
        let extra = limit_text.map_or(0, |text| 9 + string::len(text));
        let mut output = repr_start(name, string::len(text) + extra);
        append_text(&mut output, text);
        if let Some(limit) = limit_text {
            output.extend(", maxlen=".bytes().map(u32::from));
            append_text(&mut output, limit);
        }
        output.push(u32::from(')'));
        string::from_code_points(rt, &output)
    })?;
    match result {
        Some(value) => Ok(value),
        None => string::from_str(rt, "[...]"),
    }
}
fn copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let limit = field(rt, this, MAXLEN);
    let result = if limit.is_none() {
        call::call(rt, class, &[this], Value::NONE)?
    } else {
        call::call(rt, class, &[this, limit], Value::NONE)?
    };
    if !is_deque(rt, result) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{}() must return a deque, not {}",
                rt.type_name(this),
                rt.type_name(result)
            ),
        ));
    }
    Ok(result)
}
fn add(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if !is_deque(rt, other) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "can only concatenate deque (not \"{}\") to deque",
                rt.type_name(other)
            ),
        ));
    }
    let result = copy(rt, this)?;
    extend(rt, result, other)?;
    Ok(result)
}
fn iadd(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    extend(rt, this, other)?;
    Ok(this)
}
fn repeat(rt: &mut Rt, this: Value, count: isize) -> PyResult<Value> {
    if count == 1 || length(rt, this) == 0 {
        return Ok(this);
    }
    if count <= 0 {
        clear(rt, this)?;
        return Ok(this);
    }
    let original = length(rt, this);
    let limit = field(rt, this, MAXLEN);
    if original == 1 {
        let value = item(rt, this, 0);
        let count = if limit.is_none() {
            count as usize
        } else {
            (count as usize).min(int::to_i64(limit).expect("maxlen") as usize)
        };
        changed(rt, this);
        for _ in 1..count {
            append(rt, this, value)?;
        }
        return Ok(this);
    }
    original
        .checked_mul(count as usize)
        .filter(|&n| isize::try_from(n).is_ok())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let source = list::from_slice(rt, &[])?;
    let values = Gc::<List>::exact(source).expect("new list");
    list::extend(rt, values, this)?;
    let count = if limit.is_none() {
        count as usize
    } else {
        (count as usize).min((int::to_i64(limit).expect("maxlen") as usize).div_ceil(original))
    };
    for _ in 1..count {
        extend(rt, this, source)?;
    }
    Ok(this)
}
fn imul(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let count = number::index_isize(rt, value, Some(Exc::OverflowError))?;
    repeat(rt, this, count)
}
fn mul(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let count = number::index_isize(rt, value, Some(Exc::OverflowError))?;
    let result = copy(rt, this)?;
    repeat(rt, result, count)
}
fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = state(rt, this)?;
    let iterator = container::iter(rt, this)?;
    let class = rt.type_of(this).value(rt);
    let limit = field(rt, this, MAXLEN);
    let empty = rt.shared().consts.empty_tuple;
    let args = if limit.is_none() {
        empty
    } else {
        tuple::from_slice(rt, &[empty, limit])?
    };
    tuple::from_slice(rt, &[class, args, state, iterator])
}
fn sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // Account for the ring's actual traced storage, rather than pretending to use CPython blocks.
    let fields = rt.type_of(this).layout().fields as usize;
    let size = size_of::<objects::instance::Instance>()
        + fields * size_of::<Value>()
        + size_of::<List>()
        + capacity(rt, this) * size_of::<Value>();
    int::from_i128(rt, size as i128)
}

fn make_iterator(
    rt: &mut Rt,
    source: Value,
    key: &'static TypeKey,
    skip: usize,
) -> PyResult<Value> {
    let class = registered(rt, key).value(rt);
    let result = new_instance(rt, class)?;
    set(rt, result, SOURCE, source);
    let count = length(rt, source);
    let skip = skip.min(count);
    let position = if core::ptr::eq(key, &DEQUE_REVERSE_ITERATOR) {
        count - skip
    } else {
        skip
    };
    set(rt, result, POSITION, small(position));
    set(rt, result, REMAINING, small(count - skip));
    set(rt, result, EXPECTED, field(rt, source, EPOCH));
    Ok(result)
}
fn iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    make_iterator(rt, this, &DEQUE_ITERATOR, 0)
}
fn reversed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    make_iterator(rt, this, &DEQUE_REVERSE_ITERATOR, 0)
}
fn iterator_new(
    rt: &mut Rt,
    _: Value,
    args: &[Value],
    names: Value,
    key: &'static TypeKey,
) -> PyResult<Value> {
    // CPython's tp_new parses only the positional tuple, silently ignoring keywords.
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let args = &args[..args.len() - keywords];
    if args.is_empty() {
        return Err(rt.raise(
            Exc::TypeError,
            "function takes at least 1 argument (0 given)",
        ));
    }
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("function takes at most 2 arguments ({} given)", args.len()),
        ));
    }
    if !is_deque(rt, args[0]) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "argument 1 must be collections.deque, not {}",
                rt.type_name(args[0])
            ),
        ));
    }
    let skip = if let Some(value) = args.get(1) {
        ssize(rt, *value)?.max(0) as usize
    } else {
        0
    };
    make_iterator(rt, args[0], key, skip)
}
fn forward_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    iterator_new(rt, class, args, names, &DEQUE_ITERATOR)
}
fn reverse_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    iterator_new(rt, class, args, names, &DEQUE_REVERSE_ITERATOR)
}
const fn iterator_self(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
fn next(rt: &mut Rt, this: Value, end: End) -> PyResult<Value> {
    let source = field(rt, this, SOURCE);
    if matches!(end, End::Right) && unsigned(rt, this, REMAINING) == 0 {
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    }
    let expected = field(rt, this, EXPECTED);
    if let Err(error) = check_epoch(rt, source, expected) {
        set(rt, this, REMAINING, small(0));
        return Err(error);
    }
    let remaining = unsigned(rt, this, REMAINING);
    if remaining == 0 {
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    }
    let position = unsigned(rt, this, POSITION);
    let index = if matches!(end, End::Right) {
        position - 1
    } else {
        position
    };
    let result = item(rt, source, index);
    set(
        rt,
        this,
        POSITION,
        small(if matches!(end, End::Right) {
            position - 1
        } else {
            position + 1
        }),
    );
    set(rt, this, REMAINING, small(remaining - 1));
    Ok(result)
}
fn forward_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    next(rt, this, End::Left)
}
fn reverse_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    next(rt, this, End::Right)
}
fn length_hint(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, REMAINING))
}
fn iterator_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, SOURCE);
    let consumed = length(rt, source) as i128 - unsigned(rt, this, REMAINING) as i128;
    let consumed = int::from_i128(rt, consumed)?;
    let class = rt.type_of(this).value(rt);
    let args = tuple::from_slice(rt, &[source, consumed])?;
    tuple::from_slice(rt, &[class, args])
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::method("__len__", NativeFn::NoArgs(len)).with_trace(trace_len),
    MethodDef::getter("maxlen", maxlen),
    MethodDef::method("append", NativeFn::OneArg(append)).with_trace(trace_append),
    MethodDef::method("appendleft", NativeFn::OneArg(appendleft)).with_trace(trace_appendleft),
    MethodDef::method("pop", NativeFn::NoArgs(pop)).with_trace(trace_pop),
    MethodDef::method("popleft", NativeFn::NoArgs(popleft)).with_trace(trace_popleft),
    MethodDef::method("clear", NativeFn::NoArgs(clear)),
    MethodDef::method("extend", NativeFn::OneArg(extend)).with_trace(trace_extend),
    MethodDef::method("extendleft", NativeFn::OneArg(extendleft)),
    MethodDef::method("reverse", NativeFn::NoArgs(reverse)),
    MethodDef::method(
        "rotate",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: rotate,
        },
    ),
    MethodDef::method(
        "insert",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: insert,
        },
    ),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem)),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: setitem,
        },
    ),
    MethodDef::method("__delitem__", NativeFn::OneArg(delitem)),
    MethodDef::method("count", NativeFn::OneArg(count)),
    MethodDef::method("__contains__", NativeFn::OneArg(contains)),
    MethodDef::method("remove", NativeFn::OneArg(remove)),
    MethodDef::method(
        "index",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: index,
        },
    ),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt)),
    MethodDef::method("__le__", NativeFn::OneArg(le)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge)),
    MethodDef::none("__hash__"),
    MethodDef::method("copy", NativeFn::NoArgs(copy)),
    MethodDef::method("__copy__", NativeFn::NoArgs(copy)),
    MethodDef::method("__add__", NativeFn::OneArg(add)).as_sequence_slot(),
    MethodDef::method("__iadd__", NativeFn::OneArg(iadd)).as_sequence_slot(),
    MethodDef::method("__mul__", NativeFn::OneArg(mul)).as_sequence_slot(),
    MethodDef::method("__rmul__", NativeFn::OneArg(mul)).as_sequence_slot(),
    MethodDef::method("__imul__", NativeFn::OneArg(imul)).as_sequence_slot(),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter)),
    MethodDef::method("__reversed__", NativeFn::NoArgs(reversed)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof)),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(alias)),
];
static ITER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(forward_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(forward_next)),
    MethodDef::method("__length_hint__", NativeFn::NoArgs(length_hint)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(iterator_reduce)),
];
static REVERSE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(reverse_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(reverse_next)),
    MethodDef::method("__length_hint__", NativeFn::NoArgs(length_hint)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(iterator_reduce)),
];

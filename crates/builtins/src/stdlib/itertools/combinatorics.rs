use super::*;

fn indices(rt: &mut Rt, count: usize, value: impl Fn(usize) -> i64) -> PyResult<Value> {
    try_rooted(rt, count, |rt, values| {
        for (index, slot) in values.cells().iter().enumerate() {
            slot.set(integer(rt, value(index))?);
        }
        list::from_slice(rt, values)
    })
}

fn get_index(values: Gc<list::List>, index: usize) -> usize {
    int::to_i64(list::item_at(values, index).expect("index array")).expect("machine integer")
        as usize
}

fn put_index(values: Gc<list::List>, index: usize, value: usize) {
    assert!(index < list::len(values), "index array");
    let value = Value::int(value as i64).expect("a position is a small integer");
    // SAFETY: in range (checked); an immediate needs no barrier.
    unsafe { list::set_item_unwatched(values, index, value) };
}

/// The result tuple of `length` items picked by `item`; pairs and triples skip the rooted
/// scratch (the items stay reachable from the pools while the tuple is allocated).
fn selection(rt: &mut Rt, length: usize, item: impl Fn(usize) -> Value) -> PyResult<Option<Value>> {
    match length {
        2 => tuple::from_slice(rt, &[item(0), item(1)]),
        3 => tuple::from_slice(rt, &[item(0), item(1), item(2)]),
        _ => try_rooted(rt, length, |rt, values| {
            for (index, value) in values.cells().iter().enumerate() {
                value.set(item(index));
            }
            tuple::from_slice(rt, values)
        }),
    }
    .map(Some)
}

enum CombinationKind {
    Distinct,
    Replacement,
}

fn combination_new(
    rt: &mut Rt,
    class: Value,
    args: &[Value],
    names: Value,
    kind: CombinationKind,
) -> PyResult<Value> {
    let name = match kind {
        CombinationKind::Distinct => "combinations",
        CombinationKind::Replacement => "combinations_with_replacement",
    };
    let [source, length] = bind(rt, name, args, names, ["iterable", "r"], 2, 2)?;
    let length = ssize(rt, length)?;
    // Argument Clinic's `allow_negative=False` refuses it before the iterable is consumed.
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "r cannot be negative"));
    }
    let pool = typeops::sequence_tuple(rt, source)?;
    let size = tuple::len(as_tuple(pool));
    let positions = indices(rt, length as usize, |index| match kind {
        CombinationKind::Distinct => index as i64,
        CombinationKind::Replacement => 0,
    })?;
    let done = match kind {
        CombinationKind::Distinct => length as usize > size,
        CombinationKind::Replacement => size == 0 && length != 0,
    };
    let length = integer(rt, length)?;
    construct(
        rt,
        class,
        &[
            pool,
            positions,
            length,
            Value::FALSE,
            Value::from_bool(done),
        ],
    )
}

fn combinations_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    combination_new(rt, class, args, names, CombinationKind::Distinct)
}

fn cwr_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    combination_new(rt, class, args, names, CombinationKind::Replacement)
}

fn combination_step(rt: &mut Rt, this: Value, kind: CombinationKind) -> PyResult<Option<Value>> {
    let fields = rt.fields(this).expect("itertools instance");
    if fields.get(D) == Value::TRUE {
        return Ok(None);
    }
    let pool = as_tuple(fields.get(S));
    let positions = as_list(fields.get(A));
    let length = int::to_i64(fields.get(B)).expect("machine-sized iterator index") as usize;
    let size = tuple::len(pool);
    if fields.get(C) == Value::TRUE {
        let pivot = (0..length).rev().find(|&index| {
            let maximum = match kind {
                CombinationKind::Distinct => index + size - length,
                CombinationKind::Replacement => size - 1,
            };
            get_index(positions, index) != maximum
        });
        let Some(pivot) = pivot else {
            fields.set(rt, D, Value::TRUE);
            return Ok(None);
        };
        let next = get_index(positions, pivot) + 1;
        for index in pivot..length {
            let value = match kind {
                CombinationKind::Distinct => next + index - pivot,
                CombinationKind::Replacement => next,
            };
            put_index(positions, index, value);
        }
    }
    fields.set(rt, C, Value::TRUE);
    selection(rt, length, |index| tuple::item(pool, get_index(positions, index)))
}

pub(super) fn combinations_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    combination_step(rt, this, CombinationKind::Distinct)
}

pub(super) fn cwr_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    combination_step(rt, this, CombinationKind::Replacement)
}

fn combinations_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let step = combinations_step(rt, this);
    finish(rt, step)
}

fn cwr_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let step = cwr_step(rt, this);
    finish(rt, step)
}

fn permutations_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, length] = bind(rt, "permutations", args, names, ["iterable", "r"], 1, 2)?;
    let pool = typeops::sequence_tuple(rt, source)?;
    let size = tuple::len(as_tuple(pool));
    let length = default(length, Value::NONE);
    let length = if length.is_none() {
        size as i64
    } else {
        if !rt.has_type_flags(length, TypeFlags::INT_SUBCLASS) {
            return Err(rt.raise(Exc::TypeError, "Expected int as r"));
        }
        ssize(rt, length)?
    };
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "r must be non-negative"));
    }
    let positions = indices(rt, size, |index| index as i64)?;
    let cycles = indices(rt, length as usize, |index| size as i64 - index as i64)?;
    let done = Value::from_bool(length as usize > size);
    let length = integer(rt, length)?;
    construct(
        rt,
        class,
        &[pool, positions, cycles, length, Value::FALSE, done],
    )
}

fn permutations_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let step = permutations_step(rt, this);
    finish(rt, step)
}

pub(super) fn permutations_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let fields = rt.fields(this).expect("itertools instance");
    if fields.get(E) == Value::TRUE {
        return Ok(None);
    }
    let pool = as_tuple(fields.get(S));
    let positions = as_list(fields.get(A));
    let cycles = as_list(fields.get(B));
    let size = tuple::len(pool);
    let length = int::to_i64(fields.get(C)).expect("machine-sized iterator index") as usize;
    if fields.get(D) == Value::TRUE {
        let mut advanced = false;
        for index in (0..length).rev() {
            let cycle = get_index(cycles, index) - 1;
            put_index(cycles, index, cycle);
            if cycle == 0 {
                let first = get_index(positions, index);
                for next in index..size - 1 {
                    let value = get_index(positions, next + 1);
                    put_index(positions, next, value);
                }
                put_index(positions, size - 1, first);
                put_index(cycles, index, size - index);
            } else {
                let other = size - cycle;
                let left = get_index(positions, index);
                let right = get_index(positions, other);
                put_index(positions, index, right);
                put_index(positions, other, left);
                advanced = true;
                break;
            }
        }
        if !advanced {
            fields.set(rt, E, Value::TRUE);
            return Ok(None);
        }
    }
    fields.set(rt, D, Value::TRUE);
    selection(rt, length, |index| tuple::item(pool, get_index(positions, index)))
}

fn product_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (count, repeat) = one_keyword(
        rt,
        "product",
        "repeat",
        args,
        names,
        Value::int(1).expect("one"),
    )?;
    let repeat = ssize(rt, repeat)?;
    if repeat < 0 {
        return Err(rt.raise(Exc::ValueError, "repeat argument cannot be negative"));
    }
    let repeat = repeat as usize;
    if repeat != 0 && count > (isize::MAX as usize) / size_of::<usize>() / repeat {
        return Err(rt.raise(Exc::OverflowError, "repeat argument too large"));
    }
    let length = count * repeat;
    let pools = try_rooted(rt, length, |rt, values| {
        if repeat != 0 {
            for (slot, &arg) in values.cells().iter().zip(&args[..count]) {
                slot.set(typeops::sequence_tuple(rt, arg)?);
            }
            for index in count..length {
                values.set(index, values[index - count]);
            }
        }
        tuple::from_slice(rt, values)
    })?;
    let positions = indices(rt, length, |_| 0)?;
    construct(rt, class, &[pools, positions, Value::FALSE, Value::FALSE])
}

fn product_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let step = product_step(rt, this);
    finish(rt, step)
}

pub(super) fn product_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let fields = rt.fields(this).expect("itertools instance");
    if fields.get(C) == Value::TRUE {
        return Ok(None);
    }
    let pools = as_tuple(fields.get(S));
    let positions = as_list(fields.get(A));
    let length = tuple::len(pools);
    if fields.get(B) == Value::TRUE {
        let mut advanced = false;
        for index in (0..length).rev() {
            let next = get_index(positions, index) + 1;
            let pool = as_tuple(tuple::item(pools, index));
            if next == tuple::len(pool) {
                put_index(positions, index, 0);
            } else {
                put_index(positions, index, next);
                advanced = true;
                break;
            }
        }
        if !advanced {
            fields.set(rt, C, Value::TRUE);
            return Ok(None);
        }
    } else if (0..length).any(|index| tuple::len(as_tuple(tuple::item(pools, index))) == 0) {
        fields.set(rt, C, Value::TRUE);
        return Ok(None);
    }
    fields.set(rt, B, Value::TRUE);
    selection(rt, length, |index| {
        tuple::item(as_tuple(tuple::item(pools, index)), get_index(positions, index))
    })
}

pub(super) static COMBINATIONS_METHODS: &[MethodDef] =
    iterator_methods!(combinations_new, combinations_next);
pub(super) static CWR_METHODS: &[MethodDef] = iterator_methods!(cwr_new, cwr_next);
pub(super) static PERMUTATIONS_METHODS: &[MethodDef] =
    iterator_methods!(permutations_new, permutations_next);
pub(super) static PRODUCT_METHODS: &[MethodDef] = iterator_methods!(product_new, product_next);

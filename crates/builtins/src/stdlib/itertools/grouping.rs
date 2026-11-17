use super::*;

fn groupby_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, key] = bind(rt, "groupby", args, names, ["iterable", "key"], 1, 2)?;
    let source = container::iter(rt, source)?;
    construct(
        rt,
        class,
        &[
            source,
            default(key, Value::NONE),
            Value::MISSING,
            Value::MISSING,
            Value::MISSING,
            Value::MISSING,
        ],
    )
}

fn groupby_step(rt: &mut Rt, this: Value) -> PyResult<()> {
    let item = container::next(rt, field(rt, this, S))?.ok_or_else(|| stop(rt))?;
    let key_function = field(rt, this, A);
    let key = if key_function.is_none() {
        item
    } else {
        call::call(rt, key_function, &[item], Value::NONE)?
    };
    set(rt, this, B, item);
    set(rt, this, C, key);
    Ok(())
}

fn grouper_create(rt: &mut Rt, parent: Value, target: Value) -> PyResult<Value> {
    let result = make(rt, &GROUPER_TYPE, &[parent, target])?;
    set(rt, parent, E, result);
    Ok(result)
}

fn groupby_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    set(rt, this, E, Value::MISSING);
    loop {
        let current = field(rt, this, C);
        let target = field(rt, this, D);
        if current != Value::MISSING
            && (target == Value::MISSING
                || !compare::compare_bool(rt, target, current, RichOp::Eq)?)
        {
            break;
        }
        groupby_step(rt, this)?;
    }
    let target = field(rt, this, C);
    set(rt, this, D, target);
    let group = grouper_create(rt, this, target)?;
    tuple::from_slice(rt, &[field(rt, this, C), group])
}

fn grouper_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    positional(rt, class, "_grouper", args, names, 2, 2)?;
    let parent_type = registered(rt, &GROUPBY_TYPE);
    if !mro::is_subtype(rt.type_of(args[0]), parent_type) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "_grouper() argument 1 must be itertools.groupby, not {}",
                rt.type_name(args[0])
            ),
        ));
    }
    grouper_create(rt, args[0], args[1])
}

fn grouper_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let parent = field(rt, this, S);
    if field(rt, parent, E) != this {
        return Err(stop(rt));
    }
    if field(rt, parent, B) == Value::MISSING {
        groupby_step(rt, parent)?;
    }
    // Equality may call Python and recursively advance either iterator. Keep the
    // exact comparison operands rooted, then read the live cursor afterwards.
    let target = field(rt, this, A);
    let current = field(rt, parent, C);
    if !compare::compare_bool(rt, target, current, RichOp::Eq)? {
        return Err(stop(rt));
    }
    let item = field(rt, parent, B);
    set(rt, parent, B, Value::MISSING);
    set(rt, parent, C, Value::MISSING);
    if item == Value::MISSING {
        Err(stop(rt))
    } else {
        Ok(item)
    }
}

// The same chunk size as CPython. Each cursor keeps only its current chunk alive;
// chunks hold forward links, never backward links or a list of all consumers.
const LINK_CELLS: usize = 57;

fn tee_data(rt: &mut Rt, source: Value) -> PyResult<Value> {
    let saved = list::from_slice(rt, &[])?;
    make(
        rt,
        &TEE_DATA_TYPE,
        &[source, saved, Value::NONE, Value::FALSE],
    )
}

fn tee_data_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    positional(rt, class, "teedataobject", args, names, 3, 3)?;
    let Some(values) = Gc::<list::List>::downcast(args[1]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "teedataobject() argument 2 must be list, not {}",
                rt.type_name(args[1])
            ),
        ));
    };
    let length = list::len(values);
    let next_type = registered(rt, &TEE_DATA_TYPE);
    let next_valid =
        args[2].is_none() || (length == LINK_CELLS && rt.type_of(args[2]) == next_type);
    if length > LINK_CELLS || !next_valid {
        return Err(rt.raise(Exc::ValueError, "Invalid arguments"));
    }
    let saved = with_values(rt, length, |rt, slots| {
        for (index, slot) in slots.iter_mut().enumerate() {
            *slot = list::item_at(values, index).expect("saved value");
        }
        list::from_slice(rt, slots)
    })?;
    construct(rt, class, &[args[0], saved, args[2], Value::FALSE])
}

fn tee_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    make(rt, &TEE_TYPE, &[field(rt, this, S), field(rt, this, A)])
}

fn tee_from_iterable(rt: &mut Rt, source: Value) -> PyResult<Value> {
    let source = container::iter(rt, source)?;
    let tee_type = registered(rt, &TEE_TYPE);
    if mro::is_subtype(rt.type_of(source), tee_type) {
        return tee_copy(rt, source);
    }
    let data = tee_data(rt, source)?;
    make(rt, &TEE_TYPE, &[data, Value::int(0).expect("zero")])
}

fn tee_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    positional(rt, class, "_tee", args, names, 1, 1)?;
    tee_from_iterable(rt, args[0])
}

fn tee_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut data = field(rt, this, S);
    let mut index = index_field(rt, this, A) as usize;
    if index >= LINK_CELLS {
        let mut next = field(rt, data, B);
        if next.is_none() {
            next = tee_data(rt, field(rt, data, S))?;
            set(rt, data, B, next);
        }
        data = next;
        index = 0;
        set(rt, this, S, data);
        set_index(rt, this, A, 0)?;
    }
    let saved = as_list(field(rt, data, A));
    let item = if let Some(item) = list::item_at(saved, index) {
        item
    } else {
        if field(rt, data, C) == Value::TRUE {
            return Err(rt.raise(Exc::RuntimeError, "cannot re-enter the tee iterator"));
        }
        set(rt, data, C, Value::TRUE);
        let result = container::next(rt, field(rt, data, S));
        set(rt, data, C, Value::FALSE);
        let item = result?.ok_or_else(|| stop(rt))?;
        list::append(rt, saved, item)?;
        item
    };
    // Read after fetching: recursive consumers can advance this cursor while
    // reading an already buffered item (only source reentry is prohibited).
    set_index(rt, this, A, index_field(rt, this, A) + 1)?;
    Ok(item)
}

fn tee_function(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if keyword_count(names) != 0 {
        return Err(rt.raise(Exc::TypeError, "itertools.tee() takes no keyword arguments"));
    }
    let count = args.len();
    if !(1..=2).contains(&count) {
        let qualifier = if count == 0 {
            "at least 1 argument"
        } else {
            "at most 2 arguments"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("tee expected {qualifier}, got {count}"),
        ));
    }
    let copies = if count == 1 { 2 } else { ssize(rt, args[1])? };
    if copies < 0 {
        return Err(rt.raise(Exc::ValueError, "n cannot be negative"));
    }
    with_values(rt, copies as usize, |rt, values| {
        if !values.is_empty() {
            let source = container::iter(rt, args[0])?;
            values[0] = tee_from_iterable(rt, source)?;
            for index in 1..values.len() {
                values[index] = tee_copy(rt, values[index - 1])?;
            }
        }
        tuple::from_slice(rt, values)
    })
}

pub(super) static GROUPBY_METHODS: &[MethodDef] = iterator_methods!(groupby_new, groupby_next);
pub(super) static GROUPER_METHODS: &[MethodDef] = iterator_methods!(grouper_new, grouper_next);
pub(super) static TEE_METHODS: &[MethodDef] = iterator_methods!(
    tee_new,
    tee_next,
    MethodDef::method("__copy__", NativeFn::NoArgs(tee_copy))
        .with_doc("Returns an independent iterator."),
);
pub(super) static TEE_DATA_METHODS: &[MethodDef] =
    &[MethodDef::new(NativeFn::Keywords(tee_data_new))];
pub(super) static TEE_FUNCTION: MethodDef =
    MethodDef::method("tee", NativeFn::Keywords(tee_function)).with_doc(documentation::TEE);

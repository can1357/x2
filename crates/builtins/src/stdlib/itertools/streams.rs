use super::*;

fn accumulate_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, function, initial] = bind(
        rt,
        "accumulate",
        args,
        names,
        ["iterable", "func", "initial"],
        1,
        2,
    )?;
    let source = container::iter(rt, source)?;
    construct(
        rt,
        class,
        &[
            source,
            default(function, Value::NONE),
            Value::MISSING,
            default(initial, Value::NONE),
        ],
    )
}

pub(super) fn accumulate_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let fields = rt.fields(this).expect("itertools instance");
    let initial = fields.get(C);
    if !initial.is_none() {
        fields.set(rt, B, initial);
        fields.set(rt, C, Value::NONE);
        return Ok(Some(initial));
    }
    let Some(item) = step_raw(rt, fields.get(S))? else {
        return Ok(None);
    };
    let total = fields.get(B);
    let function = fields.get(A);
    let result = if total == Value::MISSING {
        item
    } else if function.is_none() {
        number::binary_op(rt, BinOp::Add, total, item)?
    } else {
        call::call(rt, function, &[total, item], Value::NONE)?
    };
    fields.set(rt, B, result);
    Ok(Some(result))
}

fn accumulate_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let step = accumulate_step(rt, this);
    finish(rt, step)
}

fn batched_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, size, strict] = bind(
        rt,
        "batched",
        args,
        names,
        ["iterable", "n", "strict"],
        2,
        2,
    )?;
    let size = ssize(rt, size)?;
    let strict = number::truthy(rt, default(strict, Value::FALSE))?;
    if size < 1 {
        return Err(rt.raise(Exc::ValueError, "n must be at least one"));
    }
    let source = container::iter(rt, source)?;
    let size = integer(rt, size)?;
    construct(rt, class, &[source, size, Value::from_bool(strict)])
}

fn batched_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, S);
    if source.is_none() {
        return Err(stop(rt));
    }
    let size = index_field(rt, this, A) as usize;
    try_rooted(rt, size, |rt, values| {
        for index in 0..size {
            match container::next(rt, source) {
                Ok(Some(value)) => values.set(index, value),
                Err(error) => {
                    set(rt, this, S, Value::NONE);
                    return Err(error);
                }
                Ok(None) => {
                    if index == 0 || field(rt, this, B) == Value::TRUE {
                        set(rt, this, S, Value::NONE);
                        return Err(if index == 0 {
                            stop(rt)
                        } else {
                            rt.raise(Exc::ValueError, "batched(): incomplete batch")
                        });
                    }
                    return tuple::from_slice(rt, &values[..index]);
                }
            }
        }
        tuple::from_slice(rt, values)
    })
}

fn chain_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let count = positional(rt, class, "chain", args, names, 0, usize::MAX)?;
    let sources = tuple::from_slice(rt, &args[..count])?;
    let source = container::iter(rt, sources)?;
    construct(rt, class, &[source, Value::NONE])
}

fn chain_from_iterable(rt: &mut Rt, class: Value, source: Value) -> PyResult<Value> {
    let source = container::iter(rt, source)?;
    construct(rt, class, &[source, Value::NONE])
}

pub(super) fn chain_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let fields = rt.fields(this).expect("itertools instance");
    loop {
        let source = fields.get(S);
        if source.is_none() {
            return Ok(None);
        }
        if fields.get(A).is_none() {
            let iterable = match container::next(rt, source) {
                Ok(Some(value)) => value,
                Ok(None) => {
                    fields.set(rt, S, Value::NONE);
                    return Ok(None);
                }
                Err(error) => {
                    fields.set(rt, S, Value::NONE);
                    return Err(error);
                }
            };
            let active = match container::iter(rt, iterable) {
                Ok(value) => value,
                Err(error) => {
                    fields.set(rt, S, Value::NONE);
                    return Err(error);
                }
            };
            fields.set(rt, A, active);
        }
        if let Some(item) = container::next(rt, fields.get(A))? {
            return Ok(Some(item));
        }
        fields.set(rt, A, Value::NONE);
    }
}

fn chain_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let step = chain_step(rt, this);
    finish(rt, step)
}

fn chain_generic(rt: &mut Rt, class: Value, argument: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, argument)
}

fn compress_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, selectors] = bind(rt, "compress", args, names, ["data", "selectors"], 2, 2)?;
    let data = container::iter(rt, data)?;
    let selectors = container::iter(rt, selectors)?;
    construct(rt, class, &[data, selectors])
}

fn compress_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let data = field(rt, this, S);
    let selectors = field(rt, this, A);
    loop {
        let item = next_raw(rt, data)?;
        let selector = next_raw(rt, selectors)?;
        if number::truthy(rt, selector)? {
            return Ok(item);
        }
    }
}

fn numeric(rt: &Rt, value: Value) -> bool {
    let ty = rt.type_of(value);
    ty.slot(Slot::Int).is_some()
        || ty.slot(Slot::Float).is_some()
        || ty.slot(Slot::Index).is_some()
        || mro::is_subtype(ty, rt.ty(BuiltinType::Complex))
}

fn count_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [start, step] = bind(rt, "count", args, names, ["start", "step"], 0, 2)?;
    let start = default(start, Value::int(0).expect("zero"));
    let step = default(step, Value::int(1).expect("one"));
    if !numeric(rt, start) || !numeric(rt, step) {
        return Err(rt.raise(Exc::TypeError, "a number is required"));
    }
    let is_long = |value| rt.has_type_flags(value, TypeFlags::INT_SUBCLASS);
    let fast = is_long(start)
        && is_long(step)
        && int::to_i64(step) == Some(1)
        && int::to_i64(start).is_some_and(|value| value < i64::MAX);
    let start = if fast {
        number::index(rt, start)?
    } else {
        start
    };
    construct(rt, class, &[start, step, Value::from_bool(fast)])
}

fn count_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let current = field(rt, this, S);
    if field(rt, this, B) == Value::TRUE {
        let current_index = int::to_i64(current).expect("fast count integer");
        if current_index < i64::MAX {
            let next = integer(rt, current_index + 1)?;
            set(rt, this, S, next);
            return Ok(current);
        }
        set(rt, this, B, Value::FALSE);
    }
    let next = number::binary_op(rt, BinOp::Add, current, field(rt, this, A))?;
    set(rt, this, S, next);
    Ok(current)
}

// CPython's _PyType_Name uses the last component of tp_name, for static types
// and heap subclasses alike. Display a view rather than allocating a substring.
struct IteratorTypeName(Gc<string::Str>);

impl core::fmt::Display for IteratorTypeName {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let start = string::code_points(self.0)
            .enumerate()
            .rfind(|&(_, point)| point == u32::from(b'.'))
            .map_or(0, |(index, _)| index + 1);
        for point in string::code_points(self.0).skip(start) {
            let character = char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER);
            core::fmt::Write::write_char(formatter, character)?;
        }
        Ok(())
    }
}

fn iterator_type_name(rt: &Rt, this: Value) -> IteratorTypeName {
    let name = Gc::downcast(rt.type_of(this).name.get()).expect("iterator type name");
    IteratorTypeName(name)
}

fn representation(rt: &mut Rt, value: Value) -> PyResult<Gc<string::Str>> {
    let value = repr::repr(rt, value)?;
    Ok(Gc::downcast(value).expect("repr returns str"))
}

fn count_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = iterator_type_name(rt, this);
    let current = representation(rt, field(rt, this, S))?;
    let step = field(rt, this, A);
    let output = if rt.has_type_flags(step, TypeFlags::INT_SUBCLASS) && int::to_i64(step) == Some(1)
    {
        format!("{name}({})", *current)
    } else {
        let step = representation(rt, step)?;
        format!("{name}({}, {})", *current, *step)
    };
    string::from_str(rt, &output)
}

fn cycle_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    positional(rt, class, "cycle", args, names, 1, 1)?;
    let source = container::iter(rt, args[0])?;
    let saved = list::from_slice(rt, &[])?;
    construct(rt, class, &[source, saved, Value::int(0).expect("zero")])
}

fn cycle_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, S);
    if !source.is_none() {
        if let Some(item) = container::next(rt, source)? {
            list::append(rt, as_list(field(rt, this, A)), item)?;
            return Ok(item);
        }
        set(rt, this, S, Value::NONE);
    }
    let saved = as_list(field(rt, this, A));
    let length = list::len(saved);
    if length == 0 {
        return Err(stop(rt));
    }
    let index = index_field(rt, this, B) as usize;
    let item = list::item_at(saved, index).expect("cycle index");
    set_index(rt, this, B, ((index + 1) % length) as i64)?;
    Ok(item)
}

fn predicate_new(
    rt: &mut Rt,
    class: Value,
    args: &[Value],
    names: Value,
    name: &str,
) -> PyResult<Value> {
    positional(rt, class, name, args, names, 2, 2)?;
    let source = container::iter(rt, args[1])?;
    let result = construct(rt, class, &[source, args[0]])?;
    if matches!(name, "dropwhile" | "takewhile") {
        set(rt, result, B, Value::FALSE);
    }
    Ok(result)
}

fn dropwhile_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    predicate_new(rt, class, args, names, "dropwhile")
}

fn takewhile_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    predicate_new(rt, class, args, names, "takewhile")
}

fn filterfalse_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    predicate_new(rt, class, args, names, "filterfalse")
}

fn dropwhile_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, S);
    loop {
        let item = next_raw(rt, source)?;
        if field(rt, this, B) == Value::TRUE {
            return Ok(item);
        }
        let result = call::call(rt, field(rt, this, A), &[item], Value::NONE)?;
        if !number::truthy(rt, result)? {
            set(rt, this, B, Value::TRUE);
            return Ok(item);
        }
    }
}

fn takewhile_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if field(rt, this, B) == Value::TRUE {
        return Err(stop(rt));
    }
    let item = next_raw(rt, field(rt, this, S))?;
    let result = call::call(rt, field(rt, this, A), &[item], Value::NONE)?;
    if number::truthy(rt, result)? {
        return Ok(item);
    }
    set(rt, this, B, Value::TRUE);
    Err(stop(rt))
}

fn filterfalse_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, S);
    loop {
        let item = next_raw(rt, source)?;
        let predicate = field(rt, this, A);
        let result = if predicate.is_none() || predicate == rt.ty(BuiltinType::Bool).value(rt) {
            item
        } else {
            call::call(rt, predicate, &[item], Value::NONE)?
        };
        if !number::truthy(rt, result)? {
            return Ok(item);
        }
    }
}

const ISLICE_STOP: &str =
    "Stop argument for islice() must be None or an integer: 0 <= x <= sys.maxsize.";
const ISLICE_INDICES: &str =
    "Indices for islice() must be None or an integer: 0 <= x <= sys.maxsize.";
const ISLICE_STEP: &str = "Step for islice() must be a positive integer or None.";

fn slice_index(rt: &mut Rt, value: Value, fallback: i64) -> i64 {
    if value.is_none() {
        return fallback;
    }
    if let Ok(value) = ssize(rt, value) {
        value
    } else {
        rt.clear_exception();
        -1
    }
}

fn islice_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let count = positional(rt, class, "islice", args, names, 2, 4)?;
    let start = if count == 2 {
        0
    } else {
        slice_index(rt, args[1], 0)
    };
    let stop_arg = args[if count == 2 { 1 } else { 2 }];
    let end = slice_index(rt, stop_arg, -1);
    if !stop_arg.is_none() && end == -1 {
        return Err(rt.raise(Exc::ValueError, ISLICE_STOP));
    }
    if start < 0 || end < -1 {
        return Err(rt.raise(Exc::ValueError, ISLICE_INDICES));
    }
    let step = if count == 4 {
        slice_index(rt, args[3], 1)
    } else {
        1
    };
    if step < 1 {
        return Err(rt.raise(Exc::ValueError, ISLICE_STEP));
    }
    let source = container::iter(rt, args[0])?;
    let start = integer(rt, start)?;
    let end = integer(rt, end)?;
    let step = integer(rt, step)?;
    construct(
        rt,
        class,
        &[source, start, end, step, Value::int(0).expect("zero")],
    )
}

pub(super) fn islice_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let fields = rt.fields(this).expect("itertools instance");
    let source = fields.get(S);
    if source.is_none() {
        return Ok(None);
    }
    let index = |value| int::to_i64(value).expect("machine-sized iterator index");
    let end = index(fields.get(B));
    let step = index(fields.get(C));
    let mut count_value = fields.get(D);
    let mut next_value = fields.get(A);
    let result = (|| {
        let mut count = index(count_value);
        let mut next = index(next_value);
        loop {
            let skip = count < next;
            if !skip && end != -1 && count >= end {
                return Ok(None);
            }

            let Some(item) = step_raw(rt, source)? else {
                return Ok(None);
            };
            // Source callbacks can re-enter this islice. Publish each consumed item
            // before advancing again, and only decode a counter again if it changed.
            let fields = rt.fields(this).expect("itertools instance");
            let current_count = fields.get(D);
            let current_next = fields.get(A);
            if current_count != count_value {
                count = index(current_count);
            }
            count += 1;
            if let Some(value) = Value::int(count) {
                count_value = value;
                fields.set(rt, D, value);
            } else {
                count_value = integer(rt, count)?;
                set(rt, this, D, count_value);
            }

            if current_next != next_value {
                next_value = current_next;
                next = index(current_next);
            }
            if skip {
                continue;
            }
            let new_next = next
                .checked_add(step)
                .filter(|next| end == -1 || *next <= end)
                .unwrap_or(end);
            if new_next != next {
                set_index(rt, this, A, new_next)?;
            }
            return Ok(Some(item));
        }
    })();
    if !matches!(result, Ok(Some(_))) {
        set(rt, this, S, Value::NONE);
    }
    result
}

fn islice_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let step = islice_step(rt, this);
    finish(rt, step)
}

fn pairwise_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    positional(rt, class, "pairwise", args, names, 1, 1)?;
    let source = container::iter(rt, args[0])?;
    construct(rt, class, &[source, Value::MISSING])
}

fn pairwise_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut source = field(rt, this, S);
    if source.is_none() {
        return Err(stop(rt));
    }
    let mut old = field(rt, this, A);
    if old == Value::MISSING {
        old = match next_raw(rt, source) {
            Ok(value) => value,
            Err(error) => {
                set(rt, this, S, Value::NONE);
                set(rt, this, A, Value::MISSING);
                return Err(error);
            }
        };
        set(rt, this, A, old);
        source = field(rt, this, S);
        if source.is_none() {
            set(rt, this, A, Value::MISSING);
            return Err(stop(rt));
        }
    }
    let new = match next_raw(rt, source) {
        Ok(value) => value,
        Err(error) => {
            set(rt, this, S, Value::NONE);
            set(rt, this, A, Value::MISSING);
            return Err(error);
        }
    };
    let result = tuple::from_slice(rt, &[old, new]);
    set(rt, this, A, new);
    result
}

fn repeat_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [element, times] = bind(rt, "repeat", args, names, ["object", "times"], 1, 2)?;
    let times = if times == Value::MISSING {
        -1
    } else {
        ssize(rt, times)?.max(0)
    };
    let times = integer(rt, times)?;
    construct(rt, class, &[element, times])
}

pub(super) fn repeat_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let count = index_field(rt, this, A);
    if count == 0 {
        return Ok(None);
    }
    if count > 0 {
        set_index(rt, this, A, count - 1)?;
    }
    Ok(Some(field(rt, this, S)))
}

fn repeat_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    repeat_step(rt, this)?.ok_or_else(|| stop(rt))
}

fn repeat_hint(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if index_field(rt, this, A) == -1 {
        Err(rt.raise(Exc::TypeError, "len() of unsized object"))
    } else {
        Ok(field(rt, this, A))
    }
}

fn repeat_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = iterator_type_name(rt, this);
    let element = representation(rt, field(rt, this, S))?;
    let count = index_field(rt, this, A);
    let output = if count < 0 {
        format!("{name}({})", *element)
    } else {
        format!("{name}({}, {count})", *element)
    };
    string::from_str(rt, &output)
}

fn starmap_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    predicate_new(rt, class, args, names, "starmap")
}

fn starmap_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let args = next_raw(rt, field(rt, this, S))?;
    let args = typeops::sequence_tuple(rt, args)?;
    let args = as_tuple(args);
    call::call(rt, field(rt, this, A), tuple::as_slice(&args), Value::NONE)
}

fn zip_longest_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (count, fill) = one_keyword(rt, "zip_longest", "fillvalue", args, names, Value::NONE)?;
    let sources = list::from_slice(rt, &[])?;
    for &arg in &args[..count] {
        let source = container::iter(rt, arg)?;
        list::append(rt, as_list(sources), source)?;
    }
    let active = integer(rt, count as i64)?;
    construct(rt, class, &[sources, fill, active])
}

fn zip_longest_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if index_field(rt, this, B) == 0 {
        return Err(stop(rt));
    }
    let sources = as_list(field(rt, this, S));
    try_rooted(rt, list::len(sources), |rt, values| {
        for (index, value) in values.cells().iter().enumerate() {
            let source = list::item_at(sources, index).expect("source index");
            if source.is_none() {
                value.set(field(rt, this, A));
                continue;
            }
            match container::next(rt, source) {
                Ok(Some(item)) => value.set(item),
                Err(error) => {
                    set_index(rt, this, B, 0)?;
                    return Err(error);
                }
                Ok(None) => {
                    let active = index_field(rt, this, B) - 1;
                    set_index(rt, this, B, active)?;
                    if active == 0 {
                        return Err(stop(rt));
                    }
                    let index = integer(rt, index as i64)?;
                    list::setitem(rt, sources, index, Value::NONE)?;
                    value.set(field(rt, this, A));
                }
            }
        }
        tuple::from_slice(rt, values)
    })
}

pub(super) static ACCUMULATE_METHODS: &[MethodDef] =
    iterator_methods!(accumulate_new, accumulate_next);
pub(super) static BATCHED_METHODS: &[MethodDef] = iterator_methods!(batched_new, batched_next);
pub(super) static CHAIN_METHODS: &[MethodDef] = iterator_methods!(
    chain_new,
    chain_next,
    MethodDef::class_method("from_iterable", NativeFn::OneArg(chain_from_iterable))
        .with_doc(documentation::FROM_ITERABLE),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(chain_generic)),
);
pub(super) static COMPRESS_METHODS: &[MethodDef] = iterator_methods!(compress_new, compress_next);
pub(super) static COUNT_METHODS: &[MethodDef] = iterator_methods!(
    count_new,
    count_next,
    MethodDef::method("__repr__", NativeFn::NoArgs(count_repr)),
);
pub(super) static CYCLE_METHODS: &[MethodDef] = iterator_methods!(cycle_new, cycle_next);
pub(super) static DROPWHILE_METHODS: &[MethodDef] =
    iterator_methods!(dropwhile_new, dropwhile_next);
pub(super) static TAKEWHILE_METHODS: &[MethodDef] =
    iterator_methods!(takewhile_new, takewhile_next);
pub(super) static FILTERFALSE_METHODS: &[MethodDef] =
    iterator_methods!(filterfalse_new, filterfalse_next);
pub(super) static ISLICE_METHODS: &[MethodDef] = iterator_methods!(islice_new, islice_next);
pub(super) static PAIRWISE_METHODS: &[MethodDef] = iterator_methods!(pairwise_new, pairwise_next);
pub(super) static REPEAT_METHODS: &[MethodDef] = iterator_methods!(
    repeat_new,
    repeat_next,
    MethodDef::method("__length_hint__", NativeFn::NoArgs(repeat_hint)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repeat_repr)),
);
pub(super) static STARMAP_METHODS: &[MethodDef] = iterator_methods!(starmap_new, starmap_next);
pub(super) static ZIP_LONGEST_METHODS: &[MethodDef] =
    iterator_methods!(zip_longest_new, zip_longest_next);

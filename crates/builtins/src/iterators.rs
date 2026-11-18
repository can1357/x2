//! Lazy builtin iterator types; their private state uses GC-traced `Instance` fields.

use abi::{RootRange, Value};
use objects::tuple::{self, Tuple};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BinOp, ErrArg, Exc, Gc, IterNextFn, IterNextIntoFn, MethodDef, NativeFn, PyResult, Raised, Rt,
    Slot, Type, TypeFlags, call, container, instance, int, number, string,
};
use vm::{TypeKey, VmThread};

/// Registry identity of the builtin `enumerate` type.
pub static ENUMERATE_TYPE: TypeKey = TypeKey::new("enumerate");
/// Registry identity of the builtin `zip` type.
pub static ZIP_TYPE: TypeKey = TypeKey::new("zip");
// `map` and `filter` loops call their Python function as a frame of the interpreter
// (`vm::dunder::iter_call`), which knows the two types and their fields: `SOURCE` and `AUX`
// below are `MAP_SOURCES_FIELD`/`FILTER_SOURCE_FIELD` and `MAP_FUNCTION_FIELD`/
// `FILTER_PREDICATE_FIELD`.
pub use vm::dunder::{FILTER_TYPE, MAP_TYPE};
/// Registry identity of the builtin `reversed` type.
pub static REVERSED_TYPE: TypeKey = TypeKey::new("reversed");

// Field zero is the iterator (or iterator tuple, or reversed sequence). Field one is
// the count, callable, or reverse index; zip uses it for strict, map uses field two.
const SOURCE: usize = 0;
const AUX: usize = 1;
const STRICT: usize = 2;

/// Adds the five subclassable iterator types to the builtins module.
///
/// Each exact type also gets its native next body as `Type::iternext` (and, for the two
/// whose items are fresh tuples, the row writer `Type::iternext_into`), so `for` loops
/// (`ITER_NEXT_NATIVE`) and native consumers (`container::next`) skip the `__next__` call.
/// Subclasses never inherit them: they may override `__next__`.
pub fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for (key, name, fields, methods, doc, next, into) in [
        (
            &ENUMERATE_TYPE,
            "enumerate",
            2,
            ENUMERATE_METHODS,
            "Return an enumerate object.",
            enumerate_next as IterNextFn,
            Some(enumerate_into as IterNextIntoFn),
        ),
        (
            &ZIP_TYPE,
            "zip",
            2,
            ZIP_METHODS,
            "Iterate over tuples from the input iterables, optionally requiring equal lengths.",
            zip_next as IterNextFn,
            Some(zip_into as IterNextIntoFn),
        ),
        (
            &MAP_TYPE,
            "map",
            3,
            MAP_METHODS,
            "Apply a function to each set of input items, optionally requiring equal lengths.",
            map_next as IterNextFn,
            None,
        ),
        (
            &FILTER_TYPE,
            "filter",
            2,
            FILTER_METHODS,
            "Return the items of iterable for which function(item) is true.",
            filter_next as IterNextFn,
            None,
        ),
        (
            &REVERSED_TYPE,
            "reversed",
            2,
            REVERSED_METHODS,
            "Return a reverse iterator over the values of the given sequence.",
            reversed_next as IterNextFn,
            None,
        ),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "builtins",
                doc: Some(doc),
                layout: instance::layout(fields),
                flags: TypeFlags::BASE_TYPE,
                methods,
            },
            &[],
        )?;
        ty.iternext.set(Some(next));
        ty.iternext_into.set(into);
        vm.register_type(key, ty);
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
    }
    Ok(())
}

// The iterator objects are instances (`instance::layout`): their fields are read and written
// in place, without the general field-table decode of `Rt::fields` on every step.
#[expect(
    clippy::cast_possible_truncation,
    reason = "field indices are the small constants of this module"
)]
fn field(rt: &Rt, this: Value, index: usize) -> Value {
    instance::field(rt, this, index as u32)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "field indices are the small constants of this module"
)]
fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    instance::set_field(rt, this, index as u32, value);
}

fn construct(rt: &mut Rt, class: Value, source: Value, aux: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ checks the class");
    let result = instance::new(rt, class)?;
    set(rt, result, SOURCE, source);
    set(rt, result, AUX, aux);
    Ok(result)
}

fn keyword_names(names: Value) -> Option<Gc<Tuple>> {
    Gc::<Tuple>::downcast(names)
}

fn keyword_count(names: Value) -> usize {
    keyword_names(names).map_or(0, tuple::len)
}

fn named(value: Value, name: &str) -> bool {
    Gc::<string::Str>::downcast(value)
        .is_some_and(|value| string::code_points(value).eq(name.bytes().map(u32::from)))
}

fn keyword_text(value: Value) -> Gc<string::Str> {
    Gc::<string::Str>::downcast(value).expect("call machinery validates keyword names")
}

fn exhausted(rt: &mut Rt) -> Raised {
    rt.raise(Exc::StopIteration, ErrArg::Empty)
}

// The Python-level `__next__` of a native next body: exhaustion becomes a fresh
// `StopIteration()`, as CPython's `tp_iternext` returning NULL without an exception.
fn or_stop(rt: &mut Rt, result: PyResult<Option<Value>>) -> PyResult<Value> {
    match result? {
        Some(item) => Ok(item),
        None => Err(exhausted(rt)),
    }
}

// Unlike container::next, this retains a user StopIteration's arguments: `Ok(None)` is
// a clean exhaustion only. These wrappers propagate a raised StopIteration unchanged
// unless strict checking consumes it.
fn source_next(rt: &mut Rt, source: Value) -> PyResult<Option<Value>> {
    if let Some(result) = container::next_builtin(rt, source) {
        return result;
    }
    let method = rt
        .type_of(source)
        .slot(Slot::Next)
        .expect("iter() validated __next__");
    call::call_method_value(rt, method, source, &[], Value::NONE).map(Some)
}

const fn iterator_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

// Keep common small zip/map calls entirely on the stack. Large arities need a rooted
// buffer, but neither its allocation nor its rooting is repeated for each input item.
fn with_values<R>(
    rt: &mut Rt,
    count: usize,
    body: impl FnOnce(&mut Rt, &mut [Value]) -> PyResult<R>,
) -> PyResult<R> {
    let mut local = [Value::NONE; 8];
    let mut heap;
    let values = if count <= local.len() {
        &mut local[..count]
    } else {
        heap = vec![Value::NONE; count];
        &mut heap[..]
    };
    let mut roots = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: the range and its fixed-length storage live until unlinked below.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = body(rt, values);
    // SAFETY: linked above; every error path also reaches this unlink.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

fn enumerate_arity(rt: &mut Rt, count: usize) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!("enumerate() takes at most 2 arguments ({count} given)"),
    )
}

fn invalid_enumerate_keyword(rt: &mut Rt, name: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "'{}' is an invalid keyword argument for enumerate()",
            *keyword_text(name)
        ),
    )
}

fn enumerate_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("__new__ class");
    // CPython uses vectorcall only on exact enumerate. Without a separate type-call
    // hook, direct enumerate.__new__(enumerate, bad arguments) also gets this parser
    // (and hence vectorcall wording), an intentional integration-approved deviation.
    let (iterable, start) = if ty.has_flags(TypeFlags::HEAP_TYPE) {
        enumerate_subclass_args(rt, args, names)?
    } else {
        enumerate_exact_args(rt, args, names)?
    };
    // __index__ precedes __iter__, including when either raises or has side effects.
    let count = number::index(rt, start)?;
    let source = container::iter(rt, iterable)?;
    construct(rt, class, source, count)
}

fn enumerate_exact_args(rt: &mut Rt, args: &[Value], names: Value) -> PyResult<(Value, Value)> {
    if args.len() > 2 {
        return Err(enumerate_arity(rt, args.len()));
    }
    if args.is_empty() {
        return Err(rt.raise(
            Exc::TypeError,
            "enumerate() missing required argument 'iterable'",
        ));
    }
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    let mut iterable = args.first().copied().filter(|_| positional != 0);
    let mut start = if positional == 2 {
        args[1]
    } else {
        Value::int(0).expect("zero")
    };
    if let Some(names) = keyword_names(names) {
        for i in 0..keywords {
            let name = tuple::item(names, i);
            if positional == 0 && named(name, "iterable") {
                iterable = Some(args[positional + i]);
            } else if args.len() == 2 && positional < 2 && named(name, "start") {
                start = args[positional + i];
            } else {
                return Err(invalid_enumerate_keyword(rt, name));
            }
        }
    }
    let iterable = iterable.ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            "enumerate() missing required argument 'iterable'",
        )
    })?;
    Ok((iterable, start))
}

fn enumerate_subclass_args(rt: &mut Rt, args: &[Value], names: Value) -> PyResult<(Value, Value)> {
    if args.len() > 2 {
        return Err(enumerate_arity(rt, args.len()));
    }
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    let lookup = |name: &str| {
        keyword_names(names).and_then(|names| {
            (0..keywords)
                .find(|&i| named(tuple::item(names, i), name))
                .map(|i| args[positional + i])
        })
    };
    let keyword_iterable = lookup("iterable");
    if positional != 0 && keyword_iterable.is_some() {
        return Err(rt.raise(
            Exc::TypeError,
            "argument for enumerate() given by name ('iterable') and position (1)",
        ));
    }
    let iterable = if positional != 0 {
        Some(args[0])
    } else {
        keyword_iterable
    }
    .ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            "enumerate() missing required argument 'iterable' (pos 1)",
        )
    })?;
    let start = if positional == 2 {
        args[1]
    } else {
        lookup("start").unwrap_or(Value::int(0).expect("zero"))
    };
    if let Some(names) = keyword_names(names) {
        for i in 0..keywords {
            let name = tuple::item(names, i);
            if !named(name, "iterable") && !named(name, "start") {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "enumerate() got an unexpected keyword argument '{}'",
                        *keyword_text(name)
                    ),
                ));
            }
        }
    }
    Ok((iterable, start))
}

/// Advances an `enumerate` into `out` (`[count, item]`, rooted by the caller, so both stay
/// alive while the next count is allocated); false once the source is exhausted.
fn enumerate_step(rt: &mut Rt, this: Value, out: &mut [Value]) -> PyResult<bool> {
    let source = field(rt, this, SOURCE);
    let Some(item) = source_next(rt, source)? else {
        return Ok(false);
    };
    out[1] = item;
    // Read after next(): the source may have re-entered this enumerate.
    let count = field(rt, this, AUX);
    out[0] = count;
    let one = Value::int(1).expect("one");
    let immediate = if count.is_int() {
        count.int_add(one)
    } else {
        None
    };
    let next = match immediate {
        Some(value) => value,
        None => number::binary_op(rt, BinOp::Add, count, one)?,
    };
    set(rt, this, AUX, next);
    Ok(true)
}

fn enumerate_next(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    with_values(rt, 2, |rt, values| {
        if !enumerate_step(rt, this, values)? {
            return Ok(None);
        }
        tuple::from_slice(rt, values).map(Some)
    })
}

fn enumerate_into(rt: &mut Rt, this: Value, out: &mut [Value]) -> Option<PyResult<bool>> {
    if out.len() != 2 {
        return None;
    }
    Some(enumerate_step(rt, this, out))
}

fn enumerate_dunder_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = enumerate_next(rt, this);
    or_stop(rt, result)
}

fn strict_args(rt: &mut Rt, name: &str, args: &[Value], names: Value) -> PyResult<(usize, Value)> {
    let keywords = keyword_count(names);
    if keywords > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at most 1 keyword argument ({keywords} given)"),
        ));
    }
    let positional = args.len() - keywords;
    if let Some(names) = keyword_names(names).filter(|_| keywords != 0) {
        let key = tuple::item(names, 0);
        if !named(key, "strict") {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() got an unexpected keyword argument '{}'",
                    *keyword_text(key)
                ),
            ));
        }
    }
    let strict = if keywords != 0 {
        Value::from_bool(number::truthy(rt, args[positional])?)
    } else {
        Value::FALSE
    };
    Ok((positional, strict))
}

fn iterators(rt: &mut Rt, inputs: &[Value]) -> PyResult<Value> {
    with_values(rt, inputs.len(), |rt, values| {
        for (slot, &input) in values.iter_mut().zip(inputs) {
            *slot = container::iter(rt, input)?;
        }
        tuple::from_slice(rt, values)
    })
}

fn zip_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (positional, strict) = strict_args(rt, "zip", args, names)?;
    let sources = iterators(rt, &args[..positional])?;
    construct(rt, class, sources, strict)
}

fn map_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (positional, strict) = strict_args(rt, "map", args, names)?;
    if positional < 2 {
        return Err(rt.raise(Exc::TypeError, "map() must have at least two arguments."));
    }
    let sources = iterators(rt, &args[1..positional])?;
    let result = construct(rt, class, sources, args[0])?;
    set(rt, result, STRICT, strict);
    Ok(result)
}

fn mismatch(rt: &mut Rt, name: &str, index: usize, relation: &str) -> Raised {
    let previous = if index == 1 {
        "argument 1".to_owned()
    } else {
        format!("arguments 1-{index}")
    };
    rt.raise(
        Exc::ValueError,
        format!(
            "{name}() argument {} is {relation} than {previous}",
            index + 1
        ),
    )
}

// Both types have precisely the same strict-consumption protocol. Importantly there
// is no sticky exhausted flag: even after a mismatch, subsequent next() calls advance
// the original iterators again, as CPython does. `Ok(true)` fills `values` (a rooted
// buffer, possibly partly written on any other outcome); `Ok(false)` is a clean
// exhaustion.
fn row(
    rt: &mut Rt,
    sources: Gc<Tuple>,
    strict: Value,
    name: &str,
    values: &mut [Value],
) -> PyResult<bool> {
    if values.is_empty() {
        return Ok(false);
    }
    for i in 0..values.len() {
        match source_next(rt, tuple::item(sources, i)) {
            Ok(Some(value)) => values[i] = value,
            Ok(None) if strict == Value::FALSE => return Ok(false),
            Err(raised) if strict == Value::FALSE => return Err(raised),
            Err(raised) if !rt.catch(Exc::StopIteration) => return Err(raised),
            Ok(None) | Err(_) => {
                if i != 0 {
                    return Err(mismatch(rt, name, i, "shorter"));
                }
                for j in 1..values.len() {
                    if container::next(rt, tuple::item(sources, j))?.is_some() {
                        return Err(mismatch(rt, name, j, "longer"));
                    }
                }
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn zip_next(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let sources = Gc::<Tuple>::downcast(field(rt, this, SOURCE)).expect("zip iterators tuple");
    let strict = field(rt, this, AUX);
    with_values(rt, tuple::len(sources), |rt, values| {
        if !row(rt, sources, strict, "zip", values)? {
            return Ok(None);
        }
        tuple::from_slice(rt, values).map(Some)
    })
}

// The caller roots `out`, so the row is gathered there directly.
fn zip_into(rt: &mut Rt, this: Value, out: &mut [Value]) -> Option<PyResult<bool>> {
    let sources = Gc::<Tuple>::downcast(field(rt, this, SOURCE)).expect("zip iterators tuple");
    if out.len() != tuple::len(sources) {
        return None;
    }
    let strict = field(rt, this, AUX);
    Some(row(rt, sources, strict, "zip", out))
}

fn zip_dunder_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = zip_next(rt, this);
    or_stop(rt, result)
}

fn map_next(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let sources = Gc::<Tuple>::downcast(field(rt, this, SOURCE)).expect("map iterators tuple");
    let strict = field(rt, this, STRICT);
    with_values(rt, tuple::len(sources), |rt, values| {
        if !row(rt, sources, strict, "map", values)? {
            return Ok(None);
        }
        let callable = field(rt, this, AUX);
        call::call(rt, callable, values, Value::NONE).map(Some)
    })
}

fn map_dunder_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = map_next(rt, this);
    or_stop(rt, result)
}

fn positional_only(
    rt: &mut Rt,
    class: Value,
    name: &str,
    args: &[Value],
    names: Value,
    expected: usize,
) -> PyResult<usize> {
    let keywords = keyword_count(names);
    // CPython permits extra keywords on subclasses with a custom __init__.
    if keywords != 0 {
        let class = Gc::<Type>::downcast(class).expect("__new__ class");
        let object = rt.ty(objects::BuiltinType::Object);
        if class.slot(Slot::Init) == object.slot(Slot::Init) {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() takes no keyword arguments"),
            ));
        }
    }
    let positional = args.len() - keywords;
    if positional != expected {
        let noun = if expected == 1 {
            "argument"
        } else {
            "arguments"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected {expected} {noun}, got {positional}"),
        ));
    }
    Ok(positional)
}

fn filter_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    positional_only(rt, class, "filter", args, names, 2)?;
    let source = container::iter(rt, args[1])?;
    construct(rt, class, source, args[0])
}

fn filter_next(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let source = field(rt, this, SOURCE);
    let predicate = field(rt, this, AUX);
    // The item stays rooted while the predicate and `__bool__` run.
    with_values(rt, 1, |rt, slot| {
        loop {
            let Some(item) = source_next(rt, source)? else {
                return Ok(None);
            };
            slot[0] = item;
            let truth = if predicate.is_none()
                || predicate == rt.ty(objects::BuiltinType::Bool).value(rt)
            {
                item
            } else {
                call::call(rt, predicate, &[item], Value::NONE)?
            };
            if number::truthy(rt, truth)? {
                return Ok(Some(item));
            }
        }
    })
}

fn filter_dunder_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = filter_next(rt, this);
    or_stop(rt, result)
}

fn reversed_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    positional_only(rt, class, "reversed", args, names, 1)?;
    let source = args[0];
    let ty = rt.type_of(source);
    if let Some(method) = ty.slot(Slot::Reversed) {
        if rt.type_of(method).has_flags(TypeFlags::METHOD_DESCRIPTOR) {
            return call::call_method_value(rt, method, source, &[], Value::NONE);
        }
        let owner = ty.value(rt);
        let bound = objects::slots::descr_get(rt, method, Some(source), owner)?;
        // A descriptor returning None disables reversal just like a literal None.
        if !bound.is_none() {
            return call::call(rt, bound, &[], Value::NONE);
        }
    } else if container::sequence_item(ty) {
        let length = container::len(rt, source)?;
        let index = int::from_i64(rt, length as i64 - 1)?;
        return construct(rt, class, source, index);
    }
    Err(rt.raise(
        Exc::TypeError,
        format!("'{}' object is not reversible", rt.type_name(source)),
    ))
}

fn clear_reverse(rt: &Rt, this: Value) {
    set(rt, this, SOURCE, Value::NONE);
    set(rt, this, AUX, Value::int(-1).expect("minus one"));
}

fn reversed_next(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let source = field(rt, this, SOURCE);
    let index = field(rt, this, AUX);
    if source.is_none() || int::is_negative(index) {
        clear_reverse(rt, this);
        return Ok(None);
    }
    match container::getitem(rt, source, index) {
        Ok(value) => {
            let position = int::to_i64(index).expect("reverse index fits isize");
            let next = int::from_i64(rt, position - 1)?;
            set(rt, this, AUX, next);
            Ok(Some(value))
        }
        Err(_) if rt.catch(Exc::IndexError) || rt.catch(Exc::StopIteration) => {
            clear_reverse(rt, this);
            Ok(None)
        }
        Err(raised) => {
            clear_reverse(rt, this);
            Err(raised)
        }
    }
}

fn reversed_dunder_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = reversed_next(rt, this);
    or_stop(rt, result)
}

fn reversed_hint(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, SOURCE);
    if source.is_none() {
        return Ok(Value::int(0).expect("zero"));
    }
    let length = container::len(rt, source)?;
    let index = int::to_i64(field(rt, this, AUX)).expect("reverse index fits isize");
    let hint = if index >= 0 && (index as usize) < length {
        index + 1
    } else {
        0
    };
    int::from_i64(rt, hint)
}

const REDUCE_DOC: &str = "__reduce__($self, /)\n--\n\nReturn state information for pickling.";
const SETSTATE_DOC: &str =
    "__setstate__($self, object, /)\n--\n\nSet state information for unpickling.";

/// `(type(this), args)`, or `(type(this), args, state)` with a state, `args` built from
/// `items` in rooted storage.
fn reduce_value(
    rt: &mut Rt,
    this: Value,
    items: &[Value],
    state: Option<Value>,
) -> PyResult<Value> {
    with_values(rt, 3, |rt, values| {
        values[0] = rt.type_of(this).value(rt);
        values[1] = tuple::from_slice(rt, items)?;
        match state {
            Some(state) => {
                values[2] = state;
                tuple::from_slice(rt, values)
            }
            None => tuple::from_slice(rt, &values[..2]),
        }
    })
}

/// The source tuple of a `zip` or `map` as a slice-friendly vector, with `first` in front.
fn sources_with(rt: &Rt, this: Value, first: Option<Value>) -> Vec<Value> {
    let sources = Gc::<Tuple>::downcast(field(rt, this, SOURCE)).expect("iterators tuple");
    first
        .into_iter()
        .chain((0..tuple::len(sources)).map(|i| tuple::item(sources, i)))
        .collect()
}

fn enumerate_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let items = [field(rt, this, SOURCE), field(rt, this, AUX)];
    reduce_value(rt, this, &items, None)
}

fn zip_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let items = sources_with(rt, this, None);
    let state = (field(rt, this, AUX) == Value::TRUE).then_some(Value::TRUE);
    with_values(rt, items.len(), |rt, values| {
        values.copy_from_slice(&items);
        reduce_value(rt, this, values, state)
    })
}

fn zip_setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    let strict = number::truthy(rt, state)?;
    set(rt, this, AUX, Value::from_bool(strict));
    Ok(Value::NONE)
}

fn map_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let items = sources_with(rt, this, Some(field(rt, this, AUX)));
    let state = (field(rt, this, STRICT) == Value::TRUE).then_some(Value::TRUE);
    with_values(rt, items.len(), |rt, values| {
        values.copy_from_slice(&items);
        reduce_value(rt, this, values, state)
    })
}

fn map_setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    let strict = number::truthy(rt, state)?;
    set(rt, this, STRICT, Value::from_bool(strict));
    Ok(Value::NONE)
}

fn filter_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let items = [field(rt, this, AUX), field(rt, this, SOURCE)];
    reduce_value(rt, this, &items, None)
}

fn reversed_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let source = field(rt, this, SOURCE);
    let index = field(rt, this, AUX);
    if source.is_none() || int::is_negative(index) {
        // CPython's `reversed_reduce`: an exhausted iterator rebuilds as `reversed(())`.
        return with_values(rt, 1, |rt, values| {
            values[0] = objects::tuple::from_slice(rt, &[])?;
            reduce_value(rt, this, values, None)
        });
    }
    reduce_value(rt, this, &[source], Some(index))
}

fn reversed_setstate(rt: &mut Rt, this: Value, state: Value) -> PyResult<Value> {
    let Some(index) = int::to_i64(state) else {
        return Err(rt.raise(Exc::TypeError, "an integer is required"));
    };
    let source = field(rt, this, SOURCE);
    if !source.is_none() {
        let length = container::len(rt, source)? as i64;
        let index = index.clamp(-1, length - 1);
        let index = int::from_i64(rt, index)?;
        set(rt, this, AUX, index);
    }
    Ok(Value::NONE)
}

static ENUMERATE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(enumerate_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(enumerate_dunder_next)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(enumerate_reduce)).with_doc(REDUCE_DOC),
];
static ZIP_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(zip_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(zip_dunder_next)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(zip_reduce)).with_doc(REDUCE_DOC),
    MethodDef::method("__setstate__", NativeFn::OneArg(zip_setstate)).with_doc(SETSTATE_DOC),
];
static MAP_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(map_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(map_dunder_next)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(map_reduce)).with_doc(REDUCE_DOC),
    MethodDef::method("__setstate__", NativeFn::OneArg(map_setstate)).with_doc(SETSTATE_DOC),
];
static FILTER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(filter_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(filter_dunder_next)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(filter_reduce)).with_doc(REDUCE_DOC),
];
static REVERSED_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(reversed_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(reversed_dunder_next)),
    MethodDef::method("__length_hint__", NativeFn::NoArgs(reversed_hint)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reversed_reduce)).with_doc(REDUCE_DOC),
    MethodDef::method("__setstate__", NativeFn::OneArg(reversed_setstate)).with_doc(SETSTATE_DOC),
];

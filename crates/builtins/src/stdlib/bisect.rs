//! Native bisection with CPython's argument binding, comparison order and insertion rules.

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Slot, TypeFlags, attribute,
    call, compare, container, int, intern, list, number, string, tuple,
};
use vm::VmThread;

#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}

struct Arguments {
    sequence: Value,
    item: Value,
    lo: isize,
    hi: isize,
    key: Value,
}

fn bind(rt: &mut Rt, name: &str, args: &[Value], names: Value) -> PyResult<Arguments> {
    // Argument Clinic's fast path: no keywords and an acceptable positional count.
    let values = if names.is_none() && (2..=4).contains(&args.len()) {
        Value::padded(args)
    } else {
        bind_slow(rt, name, args, names)?
    };
    convert(rt, values)
}

/// The keyword (or erroneous) binding of `bind`: CPython's `_PyArg_UnpackKeywords`.
#[cold]
#[inline(never)]
fn bind_slow(rt: &mut Rt, name: &str, args: &[Value], names: Value) -> PyResult<[Value; 5]> {
    let names = Gc::<tuple::Tuple>::downcast(names);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > 5 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at most 5 arguments ({} given)", args.len()),
        ));
    }
    if positional > 4 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at most 4 positional arguments ({positional} given)"),
        ));
    }
    let parameters = ["a", "x", "lo", "hi", "key"];
    for (i, &parameter) in parameters.iter().enumerate().take(2).skip(positional) {
        if !(0..keywords).any(|j| {
            crate::module::name_is(tuple::item(names.expect("keyword tuple"), j), parameter)
        }) {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameter,
                    i + 1
                ),
            ));
        }
    }
    let mut values = Value::padded(&args[..positional]);
    for i in 0..keywords {
        let keyword = tuple::item(names.expect("keyword tuple"), i);
        let Some(index) = parameters
            .iter()
            .position(|parameter| crate::module::name_is(keyword, parameter))
        else {
            let keyword = Gc::<string::Str>::downcast(keyword).expect("keyword string");
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() got an unexpected keyword argument '{}'", *keyword),
            ));
        };
        if index < positional {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {name}() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        values[index] = args[positional + i];
    }
    Ok(values)
}

/// Converts the bound `[a, x, lo, hi, key]` (absent ones `MISSING`).
fn convert(rt: &mut Rt, values: [Value; 5]) -> PyResult<Arguments> {
    let [sequence, item, lo, hi, key] = values;
    let lo = if lo == Value::MISSING {
        0
    } else {
        let lo = number::index(rt, lo)?;
        let lo = int::to_i64(lo).ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })? as isize;
        // Argument Clinic's `allow_negative=False` rejects it before `hi` is converted.
        if lo < 0 {
            return Err(rt.raise(Exc::ValueError, "lo cannot be negative"));
        }
        lo
    };
    let hi = if hi == Value::MISSING || hi.is_none() {
        -1
    } else {
        if !rt.has_type_flags(hi, TypeFlags::INT_SUBCLASS)
            && rt.type_of(hi).slot(Slot::Index).is_none()
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument should be integer or None, not '{}'",
                    rt.type_name(hi)
                ),
            ));
        }
        number::index_isize(rt, hi, Some(Exc::OverflowError))?
    };
    Ok(Arguments {
        sequence,
        item,
        lo,
        hi,
        key: if key == Value::MISSING {
            Value::NONE
        } else {
            key
        },
    })
}

enum Indexer {
    List(Gc<list::List>),
    Tuple(Gc<tuple::Tuple>),
    Generic,
}

impl Indexer {
    fn item(&self, rt: &mut Rt, sequence: Value, index: isize) -> PyResult<Value> {
        match *self {
            Self::List(list) => list::item_at(list, index as usize)
                .ok_or_else(|| rt.raise(Exc::IndexError, "list index out of range")),
            Self::Tuple(tuple) => {
                if index as usize >= tuple::len(tuple) {
                    return Err(rt.raise(Exc::IndexError, "tuple index out of range"));
                }
                Ok(tuple::item(tuple, index as usize))
            }
            Self::Generic => {
                let index = int::from_i64(rt, index as i64)?;
                container::getitem(rt, sequence, index)
            }
        }
    }
}

fn validate_sequence(rt: &mut Rt, sequence: Value) -> PyResult<()> {
    let ty = rt.type_of(sequence);
    // Heap classes defining/inheriting __getitem__ acquire sq_item in CPython,
    // even when they derive from dict. Static mapping-only types do not.
    if ty.has_flags(TypeFlags::MAPPING)
        && !ty.has_flags(TypeFlags::HEAP_TYPE)
        && !ty.has_flags(TypeFlags::SEQUENCE)
    {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{} is not a sequence", rt.type_name(sequence)),
        ));
    }
    if ty.slot(Slot::GetItem).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "'{}' object does not support indexing",
                rt.type_name(sequence)
            ),
        ));
    }
    Ok(())
}

fn less_than(rt: &mut Rt, a: Value, b: Value, fast: &mut bool) -> PyResult<bool> {
    if *fast {
        // The native exact scalar/container protocols cannot decline a same-type
        // comparison. Reuse their shared fast dispatch without bound-method work.
        if a.is_int_or_bool()
            || a.is_bigint()
            || a.is_float()
            || rt.is_exact(a, BuiltinType::Str)
            || rt.is_exact(a, BuiltinType::List)
            || rt.is_exact(a, BuiltinType::Tuple)
        {
            return compare::compare_bool(rt, a, b, RichOp::Lt);
        }
        if let Some(method) = rt.type_of(a).slot(Slot::Lt) {
            let result = call::call_method_value(rt, method, a, &[b], Value::NONE)?;
            if !result.is_not_implemented() {
                return number::truthy(rt, result);
            }
            // CPython first invokes tp_richcompare directly. Its first decline
            // retries via rich comparison, including a second __lt__ call, then
            // permanently disables the direct path for the rest of this search.
            *fast = false;
        }
    }
    compare::compare_bool(rt, a, b, RichOp::Lt)
}

fn search(rt: &mut Rt, args: &Arguments, item: Value, side: Side) -> PyResult<isize> {
    let mut lo = args.lo;
    let mut hi = args.hi;
    // An exact list or tuple can fail neither the length nor the sequence check, so only
    // other sequences need CPython's order (`PySequence_Size`, then `sq_item`).
    let indexer = if let Some(list) = Gc::<list::List>::exact(args.sequence) {
        if hi == -1 {
            hi = list::len(list) as isize;
        }
        Indexer::List(list)
    } else if let Some(tuple) = Gc::<tuple::Tuple>::exact(args.sequence) {
        if hi == -1 {
            hi = tuple::len(tuple) as isize;
        }
        Indexer::Tuple(tuple)
    } else {
        if hi == -1 {
            hi = container::len(rt, args.sequence)? as isize;
        }
        validate_sequence(rt, args.sequence)?;
        Indexer::Generic
    };
    let context = match side {
        Side::Left => " in _bisect.bisect_left",
        Side::Right => " in _bisect.bisect_right",
    };
    rt.check_native_stack(context)?;
    let item_type = rt.type_of(item);
    let mut fast = true;
    while lo < hi {
        // Unsigned arithmetic matches CPython's overflow-safe midpoint, including
        // enormous virtual sequences with bounds close to Py_ssize_t's maximum.
        let middle = usize::midpoint(lo as usize, hi as usize) as isize;
        let mut element = indexer.item(rt, args.sequence, middle)?;
        if !args.key.is_none() {
            element = rt.call(args.key, &[element])?;
        }
        let (a, b) = match side {
            Side::Left => (element, item),
            Side::Right => (item, element),
        };
        // Immediate float or int/bool pairs: the comparison can neither decline nor raise,
        // so `fast` keeps its value either way.
        let smaller = if a.is_float() && b.is_float() {
            a.as_f64() < b.as_f64()
        } else if a.is_int_or_bool() && b.is_int_or_bool() {
            a.int_cmp(b).is_lt()
        } else {
            let same_type = rt.type_of(element) == item_type;
            let mut direct = fast && same_type;
            let smaller = less_than(rt, a, b, &mut direct)?;
            // A different element type must not disable a later same-type fast path.
            if same_type && !direct {
                fast = false;
            }
            smaller
        };
        match (side, smaller) {
            (Side::Left, true) | (Side::Right, false) => lo = middle + 1,
            _ => hi = middle,
        }
    }
    Ok(lo)
}

fn bisect(rt: &mut Rt, name: &str, args: &[Value], names: Value, side: Side) -> PyResult<Value> {
    if let Some(result) = trace_bisect(rt, args, names, side) {
        return result;
    }
    let args = bind(rt, name, args, names)?;
    let index = search(rt, &args, args.item, side)?;
    int::from_i64(rt, index as i64)
}

// Update both bounds as selections. Float equality and unordered compares retain the
// strict `<` of bisect_left, and the negated `<` (not `>=`) of bisect_right.
fn float_position(
    mut hi: usize,
    mut item_at: impl FnMut(usize) -> Option<Value>,
    item: f64,
    side: Side,
) -> Option<usize> {
    let mut lo = 0;
    while lo < hi {
        let mid = lo.midpoint(hi);
        let element = item_at(mid)?;
        if !element.is_float() {
            return None;
        }
        let element = element.as_f64();
        #[expect(
            clippy::neg_cmp_op_on_partial_ord,
            reason = "`bisect_right` tests `not item < element`, which is true for a NaN"
        )]
        let advance = match side {
            Side::Left => element < item,
            Side::Right => !(item < element),
        };
        lo = if advance { mid + 1 } else { lo };
        hi = if advance { hi } else { mid };
    }
    Some(lo)
}

fn trace_bisect(rt: &mut Rt, args: &[Value], names: Value, side: Side) -> Option<PyResult<Value>> {
    let &[sequence, item] = args else {
        return None;
    };
    if !names.is_none() || !item.is_float() {
        return None;
    }
    let item = item.as_f64();
    let index = if let Some(items) = Gc::<list::List>::exact(sequence) {
        float_position(list::len(items), |i| list::item_at(items, i), item, side)?
    } else {
        let items = Gc::<tuple::Tuple>::exact(sequence)?;
        let items = tuple::as_slice(&items);
        float_position(items.len(), |i| items.get(i).copied(), item, side)?
    };
    Some(int::from_i64(rt, index as i64))
}

fn trace_left(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    trace_bisect(rt, args, names, Side::Left)
}

fn trace_right(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    trace_bisect(rt, args, names, Side::Right)
}

fn insort(rt: &mut Rt, name: &str, args: &[Value], names: Value, side: Side) -> PyResult<Value> {
    let args = bind(rt, name, args, names)?;
    // key(x) precedes the sequence length lookup (a negative lo fails while binding).
    let probe = if args.key.is_none() {
        args.item
    } else {
        rt.call(args.key, &[args.item])?
    };
    let index = search(rt, &args, probe, side)?;
    if let Some(sequence) = Gc::<list::List>::exact(args.sequence) {
        list::insert(rt, sequence, index, args.item)?;
    } else {
        let name = intern::intern_static(rt, "insert")?;
        let method = attribute::getattr(rt, args.sequence, name)?;
        let index = int::from_i64(rt, index as i64)?;
        rt.call(method, &[index, args.item])?;
    }
    Ok(Value::NONE)
}

fn bisect_left(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    bisect(rt, "bisect_left", args, names, Side::Left)
}
fn bisect_right(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    bisect(rt, "bisect_right", args, names, Side::Right)
}
fn insort_left(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    insort(rt, "insort_left", args, names, Side::Left)
}
fn insort_right(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    insort(rt, "insort_right", args, names, Side::Right)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("bisect_left", NativeFn::Keywords(bisect_left)).with_trace(trace_left),
    MethodDef::method("bisect_right", NativeFn::Keywords(bisect_right)).with_trace(trace_right),
    MethodDef::method("insort_left", NativeFn::Keywords(insort_left)),
    MethodDef::method("insort_right", NativeFn::Keywords(insort_right)),
];

/// Creates `_bisect`, the native accelerator re-exported by `bisect`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "_bisect")?;
    let module = vm::module::new(&mut vm.rt, name)?.value(&vm.rt);
    let doc = string::from_str(
        &mut vm.rt,
        "Bisection algorithms.\n\nThis module provides support for maintaining a list in sorted order without\nhaving to sort the list after each insertion. For long lists of items with\nexpensive comparison operations, this can be an improvement over the more\ncommon approach.\n",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    Ok(module)
}

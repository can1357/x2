//! Builtin functions backed by the shared Python object protocols.
use core::hint::cold_path;
use core::ptr::NonNull;

use abi::{FUNC_SLOT, Kind, Value};
use num_bigint::BigInt;
use objects::container::{IntSum, Items};
use objects::dict::{self, Dict};
use objects::typeops::StaticTypeSpec;
use objects::{
    BinOp, BuiltinType, Consumed, Exc, FloatSum, Gc, Intrinsic, MethodDef, Name, NativeFn,
    PyResult, RichOp, Rt, SinkStep, Slot, Type, TypeFlags, UnaryOp, attribute, bytes, call,
    compare, container, descr, hashing, instance, int, list, mro, number, repr, seqiter, string,
    tuple, typeops,
};
use vm::{TypeKey, VmThread, frame, function};

const fn boolean(value: bool) -> Value {
    if value { Value::TRUE } else { Value::FALSE }
}
/// `PyCallable_Check`: whether `value` can be called.
pub(crate) fn callable(rt: &Rt, value: Value) -> bool {
    rt.type_of(value).slot(Slot::Call).is_some() || value.is_func()
}
fn keyword_count(names: Value) -> usize {
    Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len)
}

// Keyword names are Python strings; copy only their text, never a borrowed heap buffer.
fn name_text(value: Value) -> String {
    Gc::<string::Str>::downcast(value)
        .expect("keyword string")
        .to_string()
}
fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    positional_only: usize,
    required: usize,
) -> PyResult<[Value; N]> {
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    if args.len() > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    #[expect(
        clippy::needless_range_loop,
        reason = "preserve indexed bounds checks and short-circuit evaluation order"
    )]
    for i in positional..required {
        let present = i >= positional_only
            && (0..keywords).any(|k| {
                crate::module::name_is(
                    tuple::item(
                        Gc::<tuple::Tuple>::downcast(names).expect("keyword tuple"),
                        k,
                    ),
                    parameters[i],
                )
            });
        if !present {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[i],
                    i + 1
                ),
            ));
        }
    }
    let mut result = Value::padded::<N>(&args[..positional]);
    for i in 0..keywords {
        let key = tuple::item(
            Gc::<tuple::Tuple>::downcast(names).expect("keyword tuple"),
            i,
        );
        let Some(index) = parameters
            .iter()
            .position(|parameter| crate::module::name_is(key, parameter))
            .filter(|index| *index >= positional_only)
        else {
            let key = name_text(key);
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() got an unexpected keyword argument '{key}'"),
            ));
        };
        if result[index] != Value::MISSING {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {name}() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        result[index] = args[positional + i];
    }
    for i in 0..required {
        if result[i] == Value::MISSING {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[i],
                    i + 1
                ),
            ));
        }
    }
    Ok(result)
}
fn abs(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    number::unary_op(rt, UnaryOp::Abs, value)
}
fn repr_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    repr::repr(rt, value)
}
fn ascii(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    repr::ascii(rt, value)
}
fn len(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let n = container::len(rt, value)?;
    // Lengths are at most `isize::MAX`, so the immediate form almost always applies.
    int::from_i64(rt, n as i64)
}
fn hash(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let n = hashing::hash(rt, value)?;
    int::from_i64(rt, n)
}
fn id(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    // SAFETY: builtins run only in a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let result = int::from_i128(&mut vm.rt, value.id() as i128)?;
    crate::sys::audit(vm, "builtins.id", &[result])?;
    Ok(result)
}
fn callable_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(boolean(callable(rt, value)))
}
enum Fold {
    All,
    Any,
}
fn truth_fold(rt: &mut Rt, value: Value, mode: Fold) -> PyResult<Value> {
    let stop = matches!(mode, Fold::Any);
    let mut items = Items::new(rt, value)?;
    if let Items::Iterator(iterator) = items {
        // A generator runs in one driver activation while its items' truth needs no Python.
        loop {
            match container::consume(rt, iterator, &mut TruthSink { stop }) {
                None => break,
                Some(Ok(Consumed::Exhausted)) => return Ok(boolean(!stop)),
                Some(Ok(Consumed::Stopped)) => return Ok(boolean(stop)),
                Some(Ok(Consumed::Declined(item))) => {
                    if number::truthy(rt, item)? == stop {
                        return Ok(boolean(stop));
                    }
                }
                Some(Err(raised)) => {
                    cold_path();
                    return Err(raised);
                }
            }
        }
    }
    while let Some(item) = items.next(rt)? {
        if number::truthy(rt, item)? == stop {
            return Ok(boolean(stop));
        }
    }
    Ok(boolean(!stop))
}
/// The [`objects::GeneratorSink`] of `any`/`all`: stops at the first item whose truth is
/// `stop`; declines items whose truth would need Python (`__bool__`, `__len__`).
struct TruthSink {
    stop: bool,
}

impl objects::GeneratorSink for TruthSink {
    fn accept(&mut self, _rt: &mut Rt, item: Value) -> PyResult<SinkStep> {
        Ok(match native_truth(item) {
            Some(truth) if truth == self.stop => SinkStep::Stop,
            Some(_) => SinkStep::Next,
            None => SinkStep::Decline,
        })
    }
}

/// `bool(value)` when it needs no Python: `None`, bools, numbers, exact `str`, `list`,
/// `tuple` and `dict` (by length); `None` for anything else.
fn native_truth(value: Value) -> Option<bool> {
    match value.kind() {
        Kind::Bool => Some(value.as_bool()),
        Kind::None => Some(false),
        Kind::Int => Some(value.as_int() != 0),
        Kind::Float => Some(value.as_f64() != 0.0),
        Kind::BigInt => Some(true),
        Kind::Str => Gc::<string::Str>::exact(value).map(|text| string::len(text) != 0),
        Kind::List => Gc::<list::List>::exact(value).map(|items| list::len(items) != 0),
        Kind::Tuple => Gc::<tuple::Tuple>::exact(value).map(|items| tuple::len(items) != 0),
        Kind::Dict => {
            Gc::<objects::dict::Dict>::exact(value).map(|map| objects::dict::len(map) != 0)
        }
        _ => None,
    }
}

fn all(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    truth_fold(rt, value, Fold::All)
}
fn any(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    truth_fold(rt, value, Fold::Any)
}
fn radix(rt: &mut Rt, value: Value, base: u32, prefix: &str) -> PyResult<Value> {
    let value = number::index(rt, value)?;
    let sign = if int::is_negative(value) { "-" } else { "" };
    string::from_str(
        rt,
        &format!("{sign}{prefix}{}", int::radix_text(value, base)),
    )
}
fn bin(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    radix(rt, value, 2, "0b")
}
fn oct(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    radix(rt, value, 8, "0o")
}
fn hex(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    radix(rt, value, 16, "0x")
}
fn chr(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let value = number::index(rt, value)?;
    let Some(n) = int::to_i64(value).filter(|n| (0..0x110000).contains(n)) else {
        return Err(rt.raise(Exc::ValueError, "chr() arg not in range(0x110000)"));
    };
    string::from_code_points(rt, &[n as u32])
}
fn ord(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        let n = string::len(text);
        if n == 1 {
            return int::from_i64(rt, i64::from(string::code_point_at(text, 0)));
        }
        return Err(rt.raise(
            Exc::TypeError,
            format!("ord() expected a character, but string of length {n} found"),
        ));
    }
    if let Some(data) = bytes::as_vec(value) {
        if data.len() == 1 {
            return int::from_i64(rt, i64::from(data[0]));
        }
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "ord() expected a character, but string of length {} found",
                data.len()
            ),
        ));
    }
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "ord() expected string of length 1, but {} found",
            rt.type_name(value)
        ),
    ))
}
fn divmod(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    number::binary_op(rt, BinOp::DivMod, args[0], args[1])
}
fn isinstance(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(found) = typeops::isinstance_quick(rt, args[0], args[1]) {
        return Ok(boolean(found));
    }
    typeops::isinstance(rt, args[0], args[1]).map(boolean)
}
fn issubclass(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    typeops::issubclass(rt, args[0], args[1]).map(boolean)
}
fn getattr(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if args.len() == 3 {
        Ok(attribute::getattr_opt(rt, args[0], args[1])?.unwrap_or(args[2]))
    } else {
        attribute::getattr(rt, args[0], args[1])
    }
}
fn hasattr(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    attribute::getattr_opt(rt, args[0], args[1]).map(|value| boolean(value.is_some()))
}
// A probe computes the current plan but doesn't execute any descriptor.
fn plain_attribute(rt: &mut Rt, obj: Value, name: Value) -> Option<Value> {
    use objects::attrs::LoadPlan;

    if rt.type_of(obj).slot(Slot::GetAttribute)
        == rt.ty(BuiltinType::Module).slot(Slot::GetAttribute)
    {
        return None;
    }
    let value = match objects::attrs::probe_load(rt, obj, name).ok()? {
        LoadPlan::InlineValue { index, .. } => objects::instance::inline_value(obj, index)?,
        LoadPlan::Field { field, .. } => rt.fields(obj)?.get(field as usize),
        LoadPlan::DictValue {
            type_version,
            keys_version,
            index,
        } => objects::attrs::dict_value(rt, obj, type_version, keys_version, index)?,
        LoadPlan::ClassValue { value, .. } | LoadPlan::TypeAttribute { value, .. } => value,
        _ => return None,
    };
    (!value.is_unbound() && !rt.is_lazy_import(value)).then_some(value)
}

fn trace_getattr(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[obj, name, ..] = args else {
        return None;
    };
    if !names.is_none() || args.len() > 3 {
        return None;
    }
    plain_attribute(rt, obj, name).map(Ok)
}

fn trace_hasattr(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[obj, name] = args else {
        return None;
    };
    if !names.is_none() {
        return None;
    }
    plain_attribute(rt, obj, name).map(|_| Ok(Value::TRUE))
}

fn trace_sorted(
    rt: &mut Rt,
    bound: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let keys = Gc::<tuple::Tuple>::exact(names);
    match args {
        [_] if names.is_none() => {}
        [_, reverse]
            if reverse.is_bool()
                && keys.is_some_and(|keys| {
                    let names = tuple::as_slice(&keys);
                    names.len() == 1 && crate::module::name_is(names[0], "reverse")
                }) => {}
        _ => return None,
    }
    let leaf = |value: Value| value.is_str() || value.is_int_or_bool() || value.is_float();
    let comparable = if let Some(items) = Gc::<list::List>::exact(args[0]) {
        (0..list::len(items)).all(|index| list::item_at(items, index).is_some_and(leaf))
    } else {
        let items = Gc::<tuple::Tuple>::exact(args[0])?;
        tuple::as_slice(&items).iter().copied().all(leaf)
    };
    comparable.then(|| sorted(rt, bound, args, names))
}

fn setattr(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    attribute::setattr(rt, args[0], args[1], args[2])?;
    Ok(Value::NONE)
}
fn delattr(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    attribute::delattr(rt, args[0], args[1])?;
    Ok(Value::NONE)
}
fn iter(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if args.len() == 1 {
        container::iter(rt, args[0])
    } else {
        if !callable(rt, args[0]) {
            return Err(rt.raise(Exc::TypeError, "iter(v, w): v must be callable"));
        }
        seqiter::new_callable_iterator(rt, args[0], args[1])
    }
}
fn next(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let iterator = args[0];
    let ty = rt.type_of(iterator);
    // Exact native iterators expose the body used by their __next__ wrapper. Only
    // clean exhaustion creates a fresh StopIteration; keep a nested iterator's error.
    let result = if let Some(step) = ty.iternext.get() {
        match step(rt, iterator) {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {
                return args.get(1).copied()
                    .ok_or_else(|| rt.raise(Exc::StopIteration, objects::ErrArg::Empty));
            }
            Err(raised) => Err(raised),
        }
    } else {
        let Some(method) = ty.slot(Slot::Next) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("'{}' object is not an iterator", rt.type_name(iterator)),
            ));
        };
        call::call_method_value(rt, method, iterator, &[], Value::NONE)
    };
    match result {
        Err(_) if args.len() == 2 && rt.catch(Exc::StopIteration) => Ok(args[1]),
        result => result,
    }
}
/// Sorted names from an object's __dir__; the scope builtin owns zero-argument dir.
pub fn dir_object(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let method = objects::slots::lookup_special(rt, value, objects::Name::Dir)?
        .ok_or_else(|| rt.raise(Exc::TypeError, "object does not provide __dir__"))?;
    let names = call::call(rt, method, &[], Value::NONE)?;
    let result = list::from_slice(rt, &[])?;
    let list = Gc::<list::List>::downcast(result).expect("list");
    list::extend(rt, list, names)?;
    list::sort(rt, list, Value::NONE, false)?;
    Ok(result)
}
fn format(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let spec = args
        .get(1)
        .copied()
        .unwrap_or_else(|| rt.shared().consts.empty_str);
    repr::format(rt, args[0], spec)
}
fn pow(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [base, exp, modulus] = bind(rt, "pow", args, names, ["base", "exp", "mod"], 0, 2)?;
    number::power(
        rt,
        base,
        exp,
        if modulus == Value::MISSING {
            Value::NONE
        } else {
            modulus
        },
    )
}
fn round(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, digits] = bind(rt, "round", args, names, ["number", "ndigits"], 0, 1)?;
    let Some(method) = objects::mro::lookup_name_cached(rt, rt.type_of(value), objects::Name::Round) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "type {} doesn't define __round__ method",
                rt.type_name(value)
            ),
        ));
    };
    if digits == Value::MISSING || digits.is_none() {
        call::call_method_value(rt, method, value, &[], Value::NONE)
    } else {
        call::call_method_value(rt, method, value, &[digits], Value::NONE)
    }
}
fn sorted(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let positional = args.len() - keyword_count(names);
    if positional != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("sorted expected 1 argument, got {positional}"),
        ));
    }
    let [_, key, reverse] = bind(
        rt,
        "sort",
        args,
        names,
        ["iterable", "key", "reverse"],
        1,
        1,
    )?;
    let result = list::from_slice(rt, &[])?;
    let list = Gc::<list::List>::downcast(result).expect("list");
    list::extend(rt, list, args[0])?;
    let reverse = reverse != Value::MISSING && number::truthy(rt, reverse)?;
    list::sort(
        rt,
        list,
        if key == Value::MISSING {
            Value::NONE
        } else {
            key
        },
        reverse,
    )?;
    Ok(result)
}
/// Reduces the current slots without building an iterator. A subclass's iteration can differ.
///
/// # Safety
/// `reduce` must neither run Python nor mutate the sequence while borrowing the slots.
#[inline]
unsafe fn with_sequence<T>(source: Value, reduce: impl FnOnce(&[Value]) -> T) -> Option<T> {
    if let Some(list) = Gc::<list::List>::exact(source) {
        // SAFETY: the caller prevents mutation during the borrow.
        Some(reduce(unsafe { list::items_slice(&list) }))
    } else {
        Gc::<tuple::Tuple>::exact(source).map(|tuple| reduce(tuple::as_slice(&tuple)))
    }
}

/// Strict comparisons keep the first equal item, including its type and the sign of zero.
/// Every immediate integer is exactly representable in binary64.
fn sequence_extreme<const MAX: bool>(items: &[Value]) -> Option<Value> {
    let (&first, mut rest) = items.split_first()?;
    let mut best = first;
    if first.is_int() {
        while let Some((&item, tail)) = rest.split_first() {
            if !item.is_int() {
                break;
            }
            if if MAX { best.int_lt(item) } else { item.int_lt(best) } {
                best = item;
            }
            rest = tail;
        }
        if rest.is_empty() {
            return Some(best);
        }
    }
    let number = |v: Value| {
        if v.is_float() {
            Some(v.as_f64())
        } else if v.is_int() {
            Some(v.as_int() as f64)
        } else {
            None
        }
    };
    let mut extreme = number(best)?;
    for &item in rest {
        let n = number(item)?;
        if if MAX { n > extreme } else { n < extreme } {
            (best, extreme) = (item, n);
        }
    }
    Some(best)
}

fn extrema(rt: &mut Rt, args: &[Value], names: Value, op: RichOp, name: &str) -> PyResult<Value> {
    let positional = args.len() - keyword_count(names);
    let (key, default) = if positional == 0 || keyword_count(names) != 0 {
        extrema_options(rt, args, names, positional, name)?
    } else {
        (Value::NONE, Value::MISSING)
    };
    if positional == 1 && keyword_count(names) == 0 {
        // SAFETY: the reduction only compares immediates and declines all other values.
        let best = unsafe {
            with_sequence(args[0], |items| {
                if op == RichOp::Gt {
                    sequence_extreme::<true>(items)
                } else {
                    sequence_extreme::<false>(items)
                }
            })
        };
        if let Some(Some(best)) = best {
            return Ok(best);
        }
    }
    let mut extreme = Extreme {
        op,
        best: Value::MISSING,
        best_key: Value::NONE,
    };
    if positional == 1 {
        let source = if key.is_none() {
            dict_source(rt, args[0])
        } else {
            None
        };
        let mut items = if let Some((table, values)) = source {
            // An exact dict or dict view is read in place while its items compare natively.
            let scanned = scan_dict(rt, table, values, |_, item| Ok(extreme.take_native(item)))?;
            let Some((item, taken)) = scanned else {
                return extreme.finish(rt, default, name);
            };
            let items = items_after(rt, args[0], taken + 1)?;
            extreme.consider(rt, key, item)?;
            items
        } else {
            Items::new(rt, args[0])?
        };
        if key.is_none()
            && let Items::Iterator(iterator) = items
        {
            // A generator runs in one driver activation while its items compare without
            // Python (exact ints with ints, floats with floats).
            loop {
                match container::consume(rt, iterator, &mut extreme) {
                    None => break,
                    Some(Ok(Consumed::Exhausted | Consumed::Stopped)) => {
                        return extreme.finish(rt, default, name);
                    }
                    Some(Ok(Consumed::Declined(item))) => extreme.consider(rt, key, item)?,
                    Some(Err(raised)) => return Err(raised),
                }
            }
        }
        while let Some(item) = items.next(rt)? {
            extreme.consider(rt, key, item)?;
        }
    } else {
        // The arguments are rooted by the caller and immutable: no tuple is needed.
        for &item in &args[..positional] {
            extreme.consider(rt, key, item)?;
        }
    }
    extreme.finish(rt, default, name)
}

/// `min`/`max`'s `key=`/`default=` and argument errors (`key`, `default`), out of line: the
/// plain calls in hot code take none of it.
#[cold]
#[inline(never)]
fn extrema_options(
    rt: &mut Rt,
    args: &[Value],
    names: Value,
    positional: usize,
    name: &str,
) -> PyResult<(Value, Value)> {
    if positional == 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected at least 1 argument, got 0"),
        ));
    }
    let mut key = Value::NONE;
    let mut default = Value::MISSING;
    for i in 0..keyword_count(names) {
        let text = name_text(tuple::item(
            Gc::<tuple::Tuple>::downcast(names).expect("keywords"),
            i,
        ));
        match text.as_str() {
            "key" => key = args[positional + i],
            "default" => default = args[positional + i],
            _ => {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name}() got an unexpected keyword argument '{text}'"),
                ));
            }
        }
    }
    if positional > 1 && default != Value::MISSING {
        return Err(rt.raise(
            Exc::TypeError,
            format!("Cannot specify a default for {name}() with multiple positional arguments"),
        ));
    }
    Ok((key, default))
}

/// The running result of `min`/`max`: the best item so far and its key.
struct Extreme {
    op: RichOp,
    best: Value,
    best_key: Value,
}

impl Extreme {
    /// The native comparison of `item_key` with the best key, when it needs no Python:
    /// `Some(better)`; `None` when the general comparison is needed.
    fn native_better(&self, item_key: Value) -> Option<bool> {
        if self.best == Value::MISSING {
            Some(true)
        } else if item_key.is_int() && self.best_key.is_int() {
            Some(self.op.holds(item_key.int_cmp(self.best_key)))
        } else if item_key.is_float() && self.best_key.is_float() {
            Some(self.op.holds_f64(item_key.as_f64(), self.best_key.as_f64()))
        } else {
            None
        }
    }

    /// Takes `item` (no key function) when it compares natively; `false`, with nothing
    /// changed, when the general comparison is needed.
    fn take_native(&mut self, item: Value) -> bool {
        match self.native_better(item) {
            Some(better) => {
                if better {
                    self.best = item;
                    self.best_key = item;
                }
                true
            }
            None => false,
        }
    }

    /// Considers `item` (its key from `key` unless `key` is `None`).
    fn consider(&mut self, rt: &mut Rt, key: Value, item: Value) -> PyResult<()> {
        let item_key = if key.is_none() {
            item
        } else {
            call::call(rt, key, &[item], Value::NONE)?
        };
        let better = match self.native_better(item_key) {
            Some(better) => better,
            None => compare::compare_bool(rt, item_key, self.best_key, self.op)?,
        };
        if better {
            self.best = item;
            self.best_key = item_key;
        }
        Ok(())
    }

    /// The result: the best item, else `default`, else `ValueError`.
    fn finish(&self, rt: &mut Rt, default: Value, name: &str) -> PyResult<Value> {
        if self.best != Value::MISSING {
            Ok(self.best)
        } else if default != Value::MISSING {
            Ok(default)
        } else {
            Err(rt.raise(
                Exc::ValueError,
                format!("{name}() iterable argument is empty"),
            ))
        }
    }
}

/// `min`/`max` without a key, fed by a generator: takes items that compare natively.
impl objects::GeneratorSink for Extreme {
    fn accept(&mut self, _rt: &mut Rt, item: Value) -> PyResult<SinkStep> {
        Ok(if self.take_native(item) {
            SinkStep::Next
        } else {
            SinkStep::Decline
        })
    }
}
fn max(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    extrema(rt, args, names, RichOp::Gt, "max")
}
fn min(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    extrema(rt, args, names, RichOp::Lt, "min")
}
#[derive(Default)]
struct Compensated {
    high: f64,
    low: f64,
}
impl Compensated {
    fn add(&mut self, value: f64) {
        let next = self.high + value;
        self.low += if self.high.abs() >= value.abs() {
            (self.high - next) + value
        } else {
            (value - next) + self.high
        };
        self.high = next;
    }
    fn value(&self) -> f64 {
        if self.low != 0.0 && self.low.is_finite() {
            self.high + self.low
        } else {
            self.high
        }
    }
}
fn sum_complex_accum(
    rt: &mut Rt,
    mut items: Items,
    mut real: Compensated,
    mut imag: Compensated,
) -> PyResult<Value> {
    while let Some(item) = items.next(rt)? {
        if rt.is_exact(item, BuiltinType::Complex) {
            let (r, i) = objects::complex::parts(rt, item).expect("complex");
            real.add(r);
            imag.add(i);
        } else if item.is_float() {
            real.add(item.as_f64());
        } else if item.is_int_or_bool() || item.is_bigint() {
            let exact = number::index(rt, item)?;
            real.add(int::to_f64(rt, exact)?);
        } else {
            let mut total = objects::complex::new(rt, real.value(), imag.value())?;
            total = number::binary_op(rt, BinOp::Add, total, item)?;
            while let Some(item) = items.next(rt)? {
                total = number::binary_op(rt, BinOp::Add, total, item)?;
            }
            return Ok(total);
        }
    }
    objects::complex::new(rt, real.value(), imag.value())
}
fn sum(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if args.len() == keyword_count(names) {
        return Err(rt.raise(
            Exc::TypeError,
            "sum() takes at least 1 positional argument (0 given)",
        ));
    }
    let [iterable, start] = bind(rt, "sum", args, names, ["iterable", "start"], 1, 1)?;
    let total = if start == Value::MISSING {
        Value::int(0).expect("zero")
    } else {
        start
    };
    let ty = rt.type_of(total);
    let message = if mro::is_subtype(ty, rt.ty(BuiltinType::Str)) {
        Some("sum() can't sum strings [use ''.join(seq) instead]")
    } else if mro::is_subtype(ty, rt.ty(BuiltinType::Bytes)) {
        Some("sum() can't sum bytes [use b''.join(seq) instead]")
    } else if mro::is_subtype(ty, rt.ty(BuiltinType::ByteArray)) {
        Some("sum() can't sum bytearray [use b''.join(seq) instead]")
    } else {
        None
    };
    if let Some(message) = message {
        cold_path();
        return Err(rt.raise(Exc::TypeError, message));
    }
    // SAFETY: only exact primitive numbers are converted or added while the slots are
    // borrowed. A declined element goes through the ordinary iterator after the borrow ends.
    if let Some(result) = unsafe { with_sequence(iterable, |items| sequence_sum(rt, total, items)) }
        && let Some(result) = result?
    {
        return Ok(result);
    }
    let mut state = SumState {
        sum: FloatSum {
            total,
            low: Value::from_f64(0.0),
        },
        ints: IntSum {
            total: if total.is_int() { total.as_int() } else { 0 },
            active: total.is_int(),
        },
        wide: None,
    };
    let mut items = if let Some((table, values)) = dict_source(rt, iterable) {
        // An exact dict or dict view is read in place while its items add without Python.
        let Some((item, taken)) = scan_dict(rt, table, values, |rt, item| state.native(rt, item))?
        else {
            return state.finish(rt);
        };
        let items = items_after(rt, iterable, taken + 1)?;
        if let Some(result) = state.general(rt, item, items)? {
            return Ok(result);
        }
        items
    } else {
        Items::new(rt, iterable)?
    };
    if let Items::Iterator(iterator) = items {
        // A generator runs in one driver activation for as long as its items add without
        // Python; a declined item takes the general step, then the generator resumes.
        loop {
            match container::consume(rt, iterator, &mut state) {
                None => break,
                Some(Ok(Consumed::Exhausted | Consumed::Stopped)) => return state.finish(rt),
                Some(Ok(Consumed::Declined(item))) => {
                    if let Some(result) = state.general(rt, item, items)? {
                        return Ok(result);
                    }
                }
                Some(Err(raised)) => {
                    cold_path();
                    return Err(raised);
                }
            }
        }
    }
    while let Some(item) = items.next(rt)? {
        if state.native(rt, item)? {
            continue;
        }
        if let Some(result) = state.general(rt, item, items)? {
            return Ok(result);
        }
    }
    state.finish(rt)
}

/// CPython first accumulates exact ints in a `Py_ssize_t`. If an integer overflows
/// that phase, later floats take ordinary addition, not the compensated float loop.
fn sequence_sum(rt: &mut Rt, start: Value, mut items: &[Value]) -> PyResult<Option<Value>> {
    if start.is_float() {
        return sum_float_slice::<true>(rt, start.as_f64(), items);
    }
    if !start.is_int_or_bool() && !start.is_bigint() {
        return Ok(None);
    }
    if !start.is_bool()
        && let Some(mut total) = int::to_i64(start).and_then(|v| isize::try_from(v).ok())
    {
        while let Some((&item, rest)) = items.split_first() {
            let integer = if item.is_int_or_bool() {
                Some(item.as_int())
            } else if item.is_bigint() {
                int::to_i64(item)
            } else if item.is_float() {
                return sum_float_slice::<true>(rt, total as f64 + item.as_f64(), rest);
            } else {
                return Ok(None);
            };
            let Some(next) = integer.and_then(|n| isize::try_from(n).ok())
                .and_then(|n| total.checked_add(n))
            else {
                return sum_large_slice(rt, total as i128, None, items);
            };
            total = next;
            items = rest;
        }
        return int::from_i64(rt, total as i64).map(Some);
    }
    if items.is_empty() {
        return Ok(Some(start));
    }
    match int::operand_small(start) {
        Some(n) => sum_large_slice(rt, n, None, items),
        None => sum_large_slice(rt, 0, Some(int::to_big(start)), items),
    }
}

/// The ordinary-addition phase can still accumulate exact integers without boxing
/// every partial sum. Allocate digits only when an addend or total outgrows i128.
fn sum_large_slice(
    rt: &mut Rt,
    mut small: i128,
    mut big: Option<BigInt>,
    mut items: &[Value],
) -> PyResult<Option<Value>> {
    while let Some((&item, tail)) = items.split_first() {
        items = tail;
        if item.is_float() {
            let n = match &big {
                Some(n) => int::big_to_f64(rt, n)?,
                None => small as f64,
            };
            return sum_float_slice::<false>(rt, n + item.as_f64(), tail);
        }
        if !item.is_int_or_bool() && !item.is_bigint() {
            return Ok(None);
        }
        if let Some(n) = int::operand_small(item) {
            if let Some(total) = &mut big {
                *total += n;
            } else if let Some(total) = small.checked_add(n) {
                small = total;
            } else {
                big = Some(BigInt::from(small) + n);
            }
        } else {
            let total = big.get_or_insert_with(|| BigInt::from(small));
            int::with_big(item, |n| *total += n);
        }
    }
    match big {
        Some(n) => int::from_big(rt, n).map(Some),
        None => int::from_i128(rt, small).map(Some),
    }
}

fn sum_float_slice<const COMPENSATE: bool>(
    rt: &mut Rt, start: f64, items: &[Value],
) -> PyResult<Option<Value>> {
    let mut sum = Compensated { high: start, low: 0.0 };
    for &item in items {
        let n = if item.is_float() {
            item.as_f64()
        } else if item.is_int_or_bool() {
            item.as_int() as f64
        } else if item.is_bigint() {
            int::to_f64(rt, item)?
        } else {
            return Ok(None);
        };
        if COMPENSATE {
            sum.add(n);
        } else {
            sum.high += n;
        }
    }
    Ok(Some(Value::from_f64(if COMPENSATE { sum.value() } else { sum.high })))
}

/// The table an exact `dict`, `dict_keys` or `dict_values` iterates, and whether it yields
/// the values (`true`) or the keys; `None` for anything else.
fn dict_source(rt: &Rt, iterable: Value) -> Option<(Gc<Dict>, bool)> {
    if let Some(table) = Gc::<Dict>::exact(iterable) {
        return Some((table, false));
    }
    let values = if rt.is_exact(iterable, BuiltinType::DictValues) {
        true
    } else if rt.is_exact(iterable, BuiltinType::DictKeys) {
        false
    } else {
        return None;
    };
    let owner = rt.fields(iterable)?.get(0);
    dict::storage(owner).map(|table| (table, values))
}

/// Feeds the keys (or values) of `table`, in iteration order, to `take` while it accepts
/// them without running Python; returns the first declined item and how many were taken
/// before it, or `None` when every item was taken. A size change raises as the dict
/// iterator would.
fn scan_dict(
    rt: &mut Rt,
    table: Gc<Dict>,
    values: bool,
    mut take: impl FnMut(&mut Rt, Value) -> PyResult<bool>,
) -> PyResult<Option<(Value, usize)>> {
    let size = dict::len(table);
    let mut cursor = 0;
    let mut taken = 0;
    while let Some((key, value)) = dict::next_item(table, &mut cursor) {
        let item = if values { value } else { key };
        if !take(rt, item)? {
            return Ok(Some((item, taken)));
        }
        if dict::len(table) != size {
            return Err(rt.raise(
                Exc::RuntimeError,
                "dictionary changed size during iteration",
            ));
        }
        taken += 1;
    }
    Ok(None)
}

/// `iter(iterable)` advanced past its first `count` items (which the caller already
/// consumed in place).
fn items_after(rt: &mut Rt, iterable: Value, count: usize) -> PyResult<Items> {
    let mut items = Items::new(rt, iterable)?;
    for _ in 0..count {
        items.next(rt)?;
    }
    Ok(items)
}

/// The running total of `sum()`: the value, plus the compensation of a float total.
struct SumState {
    /// The total (`sum.total`) and, for a float total, its compensation (`sum.low`), which a
    /// trace adds float items into in place ([`objects::GeneratorSink::float_sum`]).
    sum: FloatSum,
    /// An active 64-bit total stays unboxed across the immediate-int boundary, including
    /// when a fed trace updates it in place. `sum.total` is stale until `settle`.
    ints: IntSum,
    /// An integer total beyond 64 bits. Exclusive with `ints.active`.
    wide: Option<i128>,
}

impl SumState {
    /// Boxes a native integer accumulator back into `sum.total`.
    fn settle(&mut self, rt: &mut Rt) -> PyResult<()> {
        if self.ints.active {
            self.sum.total = int::from_i64(rt, self.ints.total)?;
            self.ints.active = false;
        } else if let Some(wide) = self.wide.take() {
            self.sum.total = int::from_i128(rt, wide)?;
        }
        Ok(())
    }

    /// Adds two signed 64-bit integers without boxing, promoting on overflow.
    fn add_i64(&mut self, total: i64, item: i64) {
        if let Some(next) = total.checked_add(item) {
            self.ints = IntSum {
                total: next,
                active: true,
            };
        } else {
            cold_path();
            self.ints.active = false;
            self.wide = Some(i128::from(total) + i128::from(item));
        }
    }

    /// Adds `item` when that needs no Python (exact ints, bools and floats); `false`, with
    /// nothing changed, otherwise.
    #[inline]
    fn native(&mut self, rt: &mut Rt, item: Value) -> PyResult<bool> {
        if self.ints.active && item.is_int_or_bool() {
            self.add_i64(self.ints.total, item.as_int());
            return Ok(true);
        }
        self.native_rest(rt, item)
    }

    /// [`Self::native`] past an immediate int added to the running machine-int total.
    #[inline(never)]
    fn native_rest(&mut self, rt: &mut Rt, item: Value) -> PyResult<bool> {
        let number = |value: Value| value.is_int_or_bool() || value.is_bigint();
        if number(item)
            && let Some(item) = int::to_i64(item)
        {
            if self.ints.active {
                self.add_i64(self.ints.total, item);
                return Ok(true);
            }
            if let Some(wide) = self.wide {
                if let Some(next) = wide.checked_add(i128::from(item)) {
                    if let Ok(total) = i64::try_from(next) {
                        self.wide = None;
                        self.ints = IntSum {
                            total,
                            active: true,
                        };
                    } else {
                        self.wide = Some(next);
                    }
                    return Ok(true);
                }
            } else if number(self.sum.total)
                && let Some(total) = int::to_i64(self.sum.total)
            {
                self.add_i64(total, item);
                return Ok(true);
            }
        }
        self.settle(rt)?;
        let total = self.sum.total;
        if total.is_float() && (item.is_float() || number(item)) {
            let y = if item.is_float() {
                item.as_f64()
            } else {
                let exact = number::index(rt, item)?;
                int::to_f64(rt, exact)?
            };
            let mut compensation = Compensated {
                high: total.as_f64(),
                low: self.sum.low.as_f64(),
            };
            compensation.add(y);
            self.sum.total = Value::from_f64(compensation.high);
            self.sum.low = Value::from_f64(compensation.low);
            return Ok(true);
        }
        if number(total) && number(item) {
            self.sum.total = add_ints(rt, total, item)?;
            return Ok(true);
        }
        if number(total) && item.is_float() {
            // Use the normal exact int + float operation, including its rounding and overflow,
            // without suspending a fed generator at the transition to a float accumulator.
            self.sum.total = number::binary_op(rt, BinOp::Add, total, item)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Adds `item` by the general protocol (after [`Self::native`] declined it); `Some` when
    /// a complex total took over the rest of `items` and produced the result.
    fn general(&mut self, rt: &mut Rt, item: Value, items: Items) -> PyResult<Option<Value>> {
        self.settle(rt)?;
        let total = self.sum.total;
        if rt.is_exact(total, BuiltinType::Complex) {
            let (real, imag) = objects::complex::parts(rt, total).expect("complex");
            if rt.is_exact(item, BuiltinType::Complex)
                || item.is_float()
                || item.is_int_or_bool()
                || item.is_bigint()
            {
                let mut r = Compensated {
                    high: real,
                    low: 0.0,
                };
                let mut i = Compensated {
                    high: imag,
                    low: 0.0,
                };
                if let Some((a, b)) = objects::complex::parts(rt, item)
                    .filter(|_| rt.is_exact(item, BuiltinType::Complex))
                {
                    r.add(a);
                    i.add(b);
                } else {
                    r.add(if item.is_float() {
                        item.as_f64()
                    } else {
                        let exact = number::index(rt, item)?;
                        int::to_f64(rt, exact)?
                    });
                }
                // Keep the compensated components when continuing through the iterator.
                return sum_complex_accum(rt, items, r, i).map(Some);
            }
        }
        if total.is_float() {
            let compensation = Compensated {
                high: total.as_f64(),
                low: self.sum.low.as_f64(),
            };
            self.sum.total = Value::from_f64(compensation.value());
            self.sum.low = Value::from_f64(0.0);
        }
        let total = self.sum.total;
        self.sum.total = if (total.is_int_or_bool() || total.is_bigint())
            && (item.is_int_or_bool() || item.is_bigint())
        {
            add_ints(rt, total, item)?
        } else {
            number::binary_op(rt, BinOp::Add, total, item)?
        };
        Ok(None)
    }

    /// The final total, with a float total's compensation applied.
    fn finish(&mut self, rt: &mut Rt) -> PyResult<Value> {
        self.settle(rt)?;
        Ok(if self.sum.total.is_float() {
            let compensation = Compensated {
                high: self.sum.total.as_f64(),
                low: self.sum.low.as_f64(),
            };
            Value::from_f64(compensation.value())
        } else {
            self.sum.total
        })
    }
}

impl objects::GeneratorSink for SumState {
    fn accept(&mut self, rt: &mut Rt, item: Value) -> PyResult<SinkStep> {
        Ok(if self.native(rt, item)? {
            SinkStep::Next
        } else {
            SinkStep::Decline
        })
    }

    fn int_sum(&mut self) -> Option<&mut IntSum> {
        Some(&mut self.ints)
    }

    fn float_sum(&mut self) -> Option<NonNull<FloatSum>> {
        (!self.ints.active && self.wide.is_none() && self.sum.total.is_float())
            .then(|| NonNull::from(&mut self.sum))
    }
}

/// `a + b` for two exact ints or bools, as `sum()` adds them: immediates without
/// allocating, anything larger through the native `int` addition (no Python).
fn add_ints(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    let immediate = |value: Value| {
        if value.is_bool() {
            Value::int(i64::from(value.as_bool()))
        } else {
            Some(value).filter(|value| value.is_int())
        }
    };
    if let (Some(a), Some(b)) = (immediate(a), immediate(b))
        && let Some(value) = a.int_add(b)
    {
        return Ok(value);
    }
    number::binary_op(rt, BinOp::Add, a, b)
}
fn aiter(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    // SAFETY: builtins run only in a VmThread runtime.
    vm::coro::aiter(unsafe { VmThread::from_rt(rt) }, value)
}
fn anext(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    // SAFETY: builtins run only in a VmThread runtime.
    vm::coro::anext(
        unsafe { VmThread::from_rt(rt) },
        args[0],
        args.get(1).copied(),
    )
}
fn breakpoint(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: builtins run only in a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let modules =
        Gc::<objects::dict::Dict>::downcast(vm.modules()).expect("sys.modules dictionary");
    let sys_name = string::from_str(&mut vm.rt, "sys")?;
    let sys = objects::dict::lookup(&mut vm.rt, modules, sys_name)?
        .ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys.breakpointhook"))?;
    let hook_name = string::from_str(&mut vm.rt, "breakpointhook")?;
    let hook = attribute::getattr_opt(&mut vm.rt, sys, hook_name)?
        .ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys.breakpointhook"))?;
    crate::sys::audit(vm, "builtins.breakpoint", &[hook])?;
    call::call(&mut vm.rt, hook, args, names)
}

/// Add the non-scope builtin functions to the builtins module.
pub fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for definition in FUNCTIONS {
        let function = descr::new_native_function(&mut vm.rt, definition, module)?;
        crate::module::add(vm, module, definition.name, function)?;
    }
    vm.rt.set_caller_globals_hook(caller_globals);
    install_sentinel(vm, module)
}
static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("abs", NativeFn::OneArg(abs)),
    MethodDef::method("all", NativeFn::OneArg(all)),
    MethodDef::method("any", NativeFn::OneArg(any)),
    MethodDef::method("ascii", NativeFn::OneArg(ascii)),
    MethodDef::method("bin", NativeFn::OneArg(bin)),
    MethodDef::method("oct", NativeFn::OneArg(oct)),
    MethodDef::method("hex", NativeFn::OneArg(hex)),
    MethodDef::method("callable", NativeFn::OneArg(callable_fn)),
    MethodDef::method("chr", NativeFn::OneArg(chr)).as_intrinsic(Intrinsic::ByteCharacter),
    MethodDef::method("ord", NativeFn::OneArg(ord)).as_intrinsic(Intrinsic::Ord),
    MethodDef::method("len", NativeFn::OneArg(len)).as_intrinsic(Intrinsic::Len),
    MethodDef::method("hash", NativeFn::OneArg(hash)),
    MethodDef::method("id", NativeFn::OneArg(id)),
    MethodDef::method("repr", NativeFn::OneArg(repr_fn)),
    MethodDef::method("aiter", NativeFn::OneArg(aiter)),
    MethodDef::method(
        "divmod",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: divmod,
        },
    ),
    MethodDef::method(
        "isinstance",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: isinstance,
        },
    )
    .as_intrinsic(Intrinsic::IsInstance),
    MethodDef::method(
        "issubclass",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: issubclass,
        },
    ),
    MethodDef::method(
        "getattr",
        NativeFn::Positional {
            min: 2,
            max: 3,
            f: getattr,
        },
    )
    .with_trace(trace_getattr),
    MethodDef::method(
        "hasattr",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: hasattr,
        },
    )
    .with_trace(trace_hasattr),
    MethodDef::method(
        "setattr",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: setattr,
        },
    ),
    MethodDef::method(
        "delattr",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: delattr,
        },
    ),
    MethodDef::method(
        "iter",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: iter,
        },
    ),
    MethodDef::method(
        "next",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: next,
        },
    )
    .as_intrinsic(Intrinsic::Next),
    MethodDef::method(
        "format",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: format,
        },
    ),
    MethodDef::method(
        "anext",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: anext,
        },
    ),
    MethodDef::method("pow", NativeFn::Keywords(pow)),
    MethodDef::method("round", NativeFn::Keywords(round)),
    MethodDef::method("sorted", NativeFn::Keywords(sorted)).with_trace(trace_sorted),
    MethodDef::method("max", NativeFn::Keywords(max)).as_intrinsic(Intrinsic::Extremum),
    MethodDef::method("min", NativeFn::Keywords(min)).as_intrinsic(Intrinsic::Extremum),
    MethodDef::method("sum", NativeFn::Keywords(sum)).as_intrinsic(Intrinsic::Sum),
    MethodDef::method("breakpoint", NativeFn::Keywords(breakpoint)),
];

/// Registry identity of the builtin `sentinel` type (PEP 661).
pub static SENTINEL_TYPE: TypeKey = TypeKey::new("sentinel");

// Fields of a sentinel: its name, its repr (`None` for the name) and its `__module__`
// (unset after `del`).
const SENTINEL_NAME: usize = 0;
const SENTINEL_REPR: usize = 1;
const SENTINEL_MODULE: usize = 2;

/// Creates the final `sentinel` type and adds it to the builtins module.
fn install_sentinel(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "sentinel",
            module: "builtins",
            doc: Some(
                "sentinel(name, /, *, repr=None)\n--\n\nCreate a unique sentinel object with \
                 the given name.",
            ),
            layout: instance::layout(3),
            flags: TypeFlags::NONE,
            methods: SENTINEL_METHODS,
        },
        &[],
    )?;
    vm.register_type(&SENTINEL_TYPE, ty);
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "sentinel", value)
}

static SENTINEL_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(sentinel_new)),
    MethodDef::method("__repr__", NativeFn::NoArgs(sentinel_repr)),
    MethodDef::method("__hash__", NativeFn::NoArgs(sentinel_hash)),
    MethodDef::method("__lt__", NativeFn::OneArg(sentinel_unordered)),
    MethodDef::method("__le__", NativeFn::OneArg(sentinel_unordered)),
    MethodDef::method("__eq__", NativeFn::OneArg(sentinel_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(sentinel_ne)),
    MethodDef::method("__gt__", NativeFn::OneArg(sentinel_unordered)),
    MethodDef::method("__ge__", NativeFn::OneArg(sentinel_unordered)),
    MethodDef::method("__or__", NativeFn::OneArg(sentinel_or)),
    MethodDef::method("__ror__", NativeFn::OneArg(sentinel_ror)),
    MethodDef::method("__copy__", NativeFn::NoArgs(sentinel_self)),
    MethodDef::method("__deepcopy__", NativeFn::OneArg(sentinel_deepcopy)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(sentinel_name)),
    MethodDef::getter("__name__", sentinel_name).as_member(),
    MethodDef::getset("__module__", sentinel_module, sentinel_set_module).as_member(),
];

/// `sentinel(name, /, *, repr=None)`: `__module__` is the calling code's `__name__`.
fn sentinel_new(rt: &mut Rt, cls: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = keyword_count(kwnames);
    let positional = args.len() - keywords;
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "sentinel() takes at most 2 arguments ({} given)",
                args.len()
            ),
        ));
    }
    if positional != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("sentinel() takes exactly 1 positional argument ({positional} given)"),
        ));
    }
    let mut shown = Value::NONE;
    if let Some(names) = Gc::<tuple::Tuple>::downcast(kwnames) {
        for index in 0..keywords {
            let keyword = tuple::item(names, index);
            let is_repr =
                Gc::<string::Str>::downcast(keyword).is_some_and(|name| name.to_string() == "repr");
            if !is_repr {
                let keyword = repr::repr(rt, keyword)?;
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "sentinel() got an unexpected keyword argument {}",
                        *Gc::<string::Str>::downcast(keyword).expect("repr is a str")
                    ),
                ));
            }
            shown = args[positional + index];
        }
    }
    let name = args[0];
    if !rt.has_type_flags(name, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "sentinel() argument 1 must be str, not {}",
                rt.type_name(name)
            ),
        ));
    }
    if !shown.is_none() && !rt.has_type_flags(shown, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "sentinel() argument 'repr' must be str or None, not {}",
                rt.type_name(shown)
            ),
        ));
    }
    let ty = Gc::<Type>::downcast(cls).expect("__new__ class checked");
    let module = caller_module_name(rt)?;
    let this = instance::new(rt, ty)?;
    let fields = rt.fields(this).expect("sentinel fields");
    fields.set(rt, SENTINEL_NAME, name);
    fields.set(rt, SENTINEL_REPR, shown);
    fields.set(rt, SENTINEL_MODULE, module);
    Ok(this)
}

/// `__name__` of the calling Python code's globals, `None` when they have none.
fn caller_module_name(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: the runtime has a complete published frame or the sentinel frame.
    let function = unsafe { frame::header(rt.thread().base, FUNC_SLOT) };
    if function.to_bits() == 0 {
        return string::from_str(rt, "__main__");
    }
    let Some(globals) = caller_globals(rt) else {
        return Ok(Value::NONE);
    };
    let key = rt.name(Name::DunderName);
    Ok(dict::lookup(rt, globals, key)?.unwrap_or(Value::NONE))
}

/// The globals of the innermost running Python frame (`PyEval_GetGlobals`); `None` on the
/// sentinel frame or when the frame's globals are not an exact dict. Installed as the
/// runtime's [`objects::CallerGlobalsHook`].
fn caller_globals(rt: &Rt) -> Option<Gc<Dict>> {
    // SAFETY: the runtime has a complete published frame or the sentinel frame.
    let function = unsafe { frame::header(rt.thread().base, FUNC_SLOT) };
    if function.to_bits() == 0 {
        return None;
    }
    // SAFETY: non-sentinel frames hold an exact Function in their function slot.
    let globals = unsafe { function::frame_function(function) }.globals();
    Gc::<Dict>::exact(globals)
}

fn sentinel_field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("sentinel fields").get(index)
}

fn sentinel_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let shown = sentinel_field(rt, this, SENTINEL_REPR);
    Ok(if shown.is_none() {
        sentinel_field(rt, this, SENTINEL_NAME)
    } else {
        shown
    })
}

fn sentinel_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(sentinel_field(rt, this, SENTINEL_NAME))
}

/// Identity hash, as `object.__hash__`.
fn sentinel_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let object = rt.ty(BuiltinType::Object);
    let method = object.slot(Slot::Hash).expect("object.__hash__");
    call::call_method_value(rt, method, this, &[], Value::NONE)
}

fn sentinel_eq(_rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    Ok(if this == other {
        Value::TRUE
    } else {
        Value::NOT_IMPLEMENTED
    })
}

fn sentinel_ne(_rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    Ok(if this == other {
        Value::FALSE
    } else {
        Value::NOT_IMPLEMENTED
    })
}

const fn sentinel_unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

/// `sentinel | other`: a `typing.Union`.
fn sentinel_or(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    crate::generics::union(rt, this, other)
}

/// `other | sentinel`: a `typing.Union`.
fn sentinel_ror(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    crate::generics::union(rt, other, this)
}

/// `copy.copy(sentinel)`: the sentinel itself.
const fn sentinel_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

/// `copy.deepcopy(sentinel, memo)`: the sentinel itself.
const fn sentinel_deepcopy(_rt: &mut Rt, this: Value, _memo: Value) -> PyResult<Value> {
    Ok(this)
}

/// `sentinel.__module__`; `AttributeError` once deleted.
fn sentinel_module(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let module = sentinel_field(rt, this, SENTINEL_MODULE);
    if module.is_unbound() {
        return Err(rt.raise(
            Exc::AttributeError,
            format_args!(
                "'{}' object has no attribute '__module__'",
                rt.type_name(this)
            ),
        ));
    }
    Ok(module)
}

/// Sets or deletes `sentinel.__module__`; deleting an unset one raises `AttributeError`.
fn sentinel_set_module(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    if value.is_none() && sentinel_field(rt, this, SENTINEL_MODULE).is_unbound() {
        return Err(rt.raise(Exc::AttributeError, "__module__"));
    }
    rt.fields(this).expect("sentinel fields").set(
        rt,
        SENTINEL_MODULE,
        value.unwrap_or(Value::UNBOUND),
    );
    Ok(())
}

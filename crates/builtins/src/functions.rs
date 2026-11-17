//! Builtin functions backed by the shared Python object protocols.
use abi::{FUNC_SLOT, Kind, Value};
use objects::container::Items;
use objects::dict::{self, Dict};
use objects::typeops::StaticTypeSpec;
use objects::{
    BinOp, BuiltinType, Consumed, Exc, Gc, Intrinsic, MethodDef, Name, NativeFn, PyResult, RichOp,
    Rt, SinkStep, Slot, Type, TypeFlags, UnaryOp, attribute, bytes, call, compare, container,
    descr, hashing, instance, int, list, mro, number, repr, seqiter, string, tuple, typeops,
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
                name_text(tuple::item(
                    Gc::<tuple::Tuple>::downcast(names).expect("keyword tuple"),
                    k,
                )) == parameters[i]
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
    let mut result = [Value::MISSING; N];
    result[..positional].copy_from_slice(&args[..positional]);
    for i in 0..keywords {
        let key = name_text(tuple::item(
            Gc::<tuple::Tuple>::downcast(names).expect("keyword tuple"),
            i,
        ));
        let Some(index) = parameters
            .iter()
            .position(|parameter| *parameter == key)
            .filter(|index| *index >= positional_only)
        else {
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
                Some(Err(raised)) => return Err(raised),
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
    if let Some(found) = exact_isinstance(rt, args[0], args[1]) {
        return Ok(boolean(found));
    }
    typeops::isinstance(rt, args[0], args[1]).map(boolean)
}

/// `isinstance` without Python for an instance of a builtin with a dedicated value tag
/// (whose `__class__` is always its type) against a class or a flat tuple of classes whose
/// metaclass is exactly `type` (so no `__instancecheck__` override applies); `None` when
/// the general protocol is needed.
fn exact_isinstance(rt: &Rt, instance: Value, cls: Value) -> Option<bool> {
    // CPython's `PyObject_IsInstance` answers `type(inst) is cls` before anything else.
    if Gc::<Type>::downcast(cls).is_some_and(|class| rt.type_of(instance) == class) {
        return Some(true);
    }
    if instance.kind() == Kind::Obj {
        return None;
    }
    let metatype = rt.ty(BuiltinType::Type);
    let class_of = |candidate: Value| {
        Gc::<Type>::downcast(candidate).filter(|_| rt.type_of(candidate) == metatype)
    };
    let ty = rt.type_of(instance);
    if let Some(class) = class_of(cls) {
        return Some(mro::is_subtype(ty, class));
    }
    // Like CPython's `object_recursive_isinstance`, the first matching entry answers; an
    // entry before it that is not a plain class sends the whole check to the protocol.
    let classes = Gc::<tuple::Tuple>::exact(cls)?;
    for index in 0..tuple::len(classes) {
        if mro::is_subtype(ty, class_of(tuple::item(classes, index))?) {
            return Some(true);
        }
    }
    Some(false)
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
    // Call the slot directly: next(it) must preserve StopIteration.value.
    let Some(method) = rt.type_of(args[0]).slot(Slot::Next) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!("'{}' object is not an iterator", rt.type_name(args[0])),
        ));
    };
    match call::call_method_value(rt, method, args[0], &[], Value::NONE) {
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
    let spec = args.get(1).copied().unwrap_or(rt.consts.empty_str);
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
    let Some(method) = rt.type_of(value).slot(Slot::Round) else {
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
fn extrema(rt: &mut Rt, args: &[Value], names: Value, op: RichOp, name: &str) -> PyResult<Value> {
    let positional = args.len() - keyword_count(names);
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
    let mut extreme = Extreme {
        op,
        best: Value::MISSING,
        best_key: Value::NONE,
    };
    if positional == 1 {
        let mut items = Items::new(rt, args[0])?;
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
        Ok(match self.native_better(item) {
            Some(better) => {
                if better {
                    self.best = item;
                    self.best_key = item;
                }
                SinkStep::Next
            }
            None => SinkStep::Decline,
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
        return Err(rt.raise(Exc::TypeError, message));
    }
    let mut items = Items::new(rt, iterable)?;
    let mut state = SumState {
        total,
        compensation: Compensated::default(),
    };
    if let Items::Iterator(iterator) = items {
        // A generator runs in one driver activation for as long as its items add without
        // Python; a declined item takes the general step, then the generator resumes.
        loop {
            match container::consume(rt, iterator, &mut state) {
                None => break,
                Some(Ok(Consumed::Exhausted | Consumed::Stopped)) => return Ok(state.finish()),
                Some(Ok(Consumed::Declined(item))) => {
                    if let Some(result) = state.general(rt, item, items)? {
                        return Ok(result);
                    }
                }
                Some(Err(raised)) => return Err(raised),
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
    Ok(state.finish())
}

/// The running total of `sum()`: the value, plus the compensation of a float total.
struct SumState {
    total: Value,
    compensation: Compensated,
}

impl SumState {
    /// Adds `item` when that needs no Python (exact ints, bools and floats); `false`, with
    /// nothing changed, otherwise.
    fn native(&mut self, rt: &mut Rt, item: Value) -> PyResult<bool> {
        let total = self.total;
        if total.is_int()
            && item.is_int()
            && let Some(value) = total.int_add(item)
        {
            self.total = value;
            return Ok(true);
        }
        let number = |value: Value| value.is_int_or_bool() || value.is_bigint();
        if total.is_float() && (item.is_float() || number(item)) {
            let y = if item.is_float() {
                item.as_f64()
            } else {
                let exact = number::index(rt, item)?;
                int::to_f64(rt, exact)?
            };
            self.compensation.high = total.as_f64();
            self.compensation.add(y);
            self.total = Value::from_f64(self.compensation.high);
            return Ok(true);
        }
        if number(total) && number(item) {
            self.total = add_ints(rt, total, item)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Adds `item` by the general protocol (after [`Self::native`] declined it); `Some` when
    /// a complex total took over the rest of `items` and produced the result.
    fn general(&mut self, rt: &mut Rt, item: Value, items: Items) -> PyResult<Option<Value>> {
        let total = self.total;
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
            self.compensation.high = total.as_f64();
            self.total = Value::from_f64(self.compensation.value());
            self.compensation = Compensated::default();
        }
        let total = self.total;
        self.total = if (total.is_int_or_bool() || total.is_bigint())
            && (item.is_int_or_bool() || item.is_bigint())
        {
            add_ints(rt, total, item)?
        } else {
            number::binary_op(rt, BinOp::Add, total, item)?
        };
        Ok(None)
    }

    /// The final total, with a float total's compensation applied.
    fn finish(&self) -> Value {
        if self.total.is_float() {
            let compensation = Compensated {
                high: self.total.as_f64(),
                low: self.compensation.low,
            };
            Value::from_f64(compensation.value())
        } else {
            self.total
        }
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
    MethodDef::method("chr", NativeFn::OneArg(chr)),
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
    ),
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
    ),
    MethodDef::method(
        "hasattr",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: hasattr,
        },
    ),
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
    ),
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
    MethodDef::method("sorted", NativeFn::Keywords(sorted)),
    MethodDef::method("max", NativeFn::Keywords(max)),
    MethodDef::method("min", NativeFn::Keywords(min)),
    MethodDef::method("sum", NativeFn::Keywords(sum)),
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
    let function = unsafe { frame::header(rt.th.base, FUNC_SLOT) };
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
    let function = unsafe { frame::header(rt.th.base, FUNC_SLOT) };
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

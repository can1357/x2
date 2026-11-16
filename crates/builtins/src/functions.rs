//! Builtin functions backed by the shared Python object protocols.
use abi::{Kind, Value};
use objects::container::Items;
use objects::{
    BinOp, BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Slot, Type, UnaryOp,
    attribute, bytes, call, compare, container, descr, hashing, int, list, mro, number, repr,
    seqiter, string, tuple, typeops,
};
use vm::VmThread;

const fn boolean(value: bool) -> Value {
    if value { Value::TRUE } else { Value::FALSE }
}
fn callable(rt: &Rt, value: Value) -> bool {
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
    int::from_i128(rt, n as i128)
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
    while let Some(item) = items.next(rt)? {
        if number::truthy(rt, item)? == stop {
            return Ok(boolean(stop));
        }
    }
    Ok(boolean(!stop))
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
    let classes = Gc::<tuple::Tuple>::exact(cls)?;
    let mut found = false;
    for index in 0..tuple::len(classes) {
        found |= mro::is_subtype(ty, class_of(tuple::item(classes, index))?);
    }
    Some(found)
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
    let mut best = Value::MISSING;
    let mut best_key = Value::NONE;
    let mut consider = |rt: &mut Rt, item: Value| -> PyResult<()> {
        let item_key = if key.is_none() {
            item
        } else {
            call::call(rt, key, &[item], Value::NONE)?
        };
        let better = if best == Value::MISSING {
            true
        } else if item_key.is_int() && best_key.is_int() {
            op.holds(item_key.int_cmp(best_key))
        } else if item_key.is_float() && best_key.is_float() {
            op.holds_f64(item_key.as_f64(), best_key.as_f64())
        } else {
            compare::compare_bool(rt, item_key, best_key, op)?
        };
        if better {
            best = item;
            best_key = item_key;
        }
        Ok(())
    };
    if positional == 1 {
        let mut items = Items::new(rt, args[0])?;
        while let Some(item) = items.next(rt)? {
            consider(rt, item)?;
        }
    } else {
        // The arguments are rooted by the caller and immutable: no tuple is needed.
        for &item in &args[..positional] {
            consider(rt, item)?;
        }
    }
    if best != Value::MISSING {
        Ok(best)
    } else if default != Value::MISSING {
        Ok(default)
    } else {
        Err(rt.raise(
            Exc::ValueError,
            format!("{name}() iterable argument is empty"),
        ))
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
    let mut total = if start == Value::MISSING {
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
    let mut compensation = Compensated::default();
    while let Some(item) = items.next(rt)? {
        if total.is_int()
            && item.is_int()
            && let Some(value) = total.int_add(item)
        {
            total = value;
            continue;
        }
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
                return sum_complex_accum(rt, items, r, i);
            }
        }
        if total.is_float()
            && (item.is_float()
                || item.is_int()
                || item.is_bigint()
                || item == Value::TRUE
                || item == Value::FALSE)
        {
            let y = if item.is_float() {
                item.as_f64()
            } else {
                let exact = number::index(rt, item)?;
                int::to_f64(rt, exact)?
            };
            compensation.high = total.as_f64();
            compensation.add(y);
            total = Value::from_f64(compensation.high);
        } else {
            if total.is_float() {
                compensation.high = total.as_f64();
                total = Value::from_f64(compensation.value());
                compensation = Compensated::default();
            }
            if total.is_int_or_bool() && item.is_int_or_bool() {
                let a = if total.is_bool() {
                    Value::int(i64::from(total.as_bool())).expect("bool")
                } else {
                    total
                };
                let b = if item.is_bool() {
                    Value::int(i64::from(item.as_bool())).expect("bool")
                } else {
                    item
                };
                if let Some(value) = a.int_add(b) {
                    total = value;
                    continue;
                }
            }
            total = number::binary_op(rt, BinOp::Add, total, item)?;
        }
    }
    if total.is_float() {
        compensation.high = total.as_f64();
        total = Value::from_f64(compensation.value());
    }
    Ok(total)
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
    Ok(())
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
    MethodDef::method("ord", NativeFn::OneArg(ord)),
    MethodDef::method("len", NativeFn::OneArg(len)),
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

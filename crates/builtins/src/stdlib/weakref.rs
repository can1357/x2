//! Native weak references and transparent weak proxies for the unchanged Python library.

mod runtime;

use abi::Value;
use objects::dict::Dict;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BinOp, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Slot, Type, TypeFlags, UnaryOp,
    attribute, call, compare, container, dict, hashing, int, number, repr, string, tuple,
};
use vm::{TypeKey, VmThread};

/// Registry identity of `weakref.ReferenceType` (also exported as `ref`).
pub static REFERENCE_TYPE: TypeKey = TypeKey::new("weakref.ReferenceType");
/// Registry identity of non-callable weak proxies.
pub static PROXY_TYPE: TypeKey = TypeKey::new("weakref.ProxyType");
/// Registry identity of callable weak proxies.
pub static CALLABLE_PROXY_TYPE: TypeKey = TypeKey::new("weakref.CallableProxyType");

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: native builtins are entered only through a VmThread runtime.
    unsafe { VmThread::from_rt(rt) }
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    vm(rt)
        .registered_type(key)
        .expect("_weakref has been initialized")
}

fn is_reference(rt: &mut Rt, value: Value) -> bool {
    let base = registered(rt, &REFERENCE_TYPE);
    objects::mro::is_subtype(rt.type_of(value), base)
}

fn is_proxy(rt: &mut Rt, value: Value) -> bool {
    let vm = vm(rt);
    vm.is_registered_exact(value, &PROXY_TYPE)
        || vm.is_registered_exact(value, &CALLABLE_PROXY_TYPE)
}

/// Returns a live reference's referent, or `None` after weak sweeping cleared it.
/// The caller must pass a weak reference or proxy, never an arbitrary object.
pub fn deref(rt: &Rt, reference: Value) -> Option<Value> {
    runtime::target(rt, reference)
}

fn require_target(rt: &mut Rt, reference: Value) -> PyResult<Value> {
    deref(rt, reference).ok_or_else(|| {
        rt.raise(
            Exc::ReferenceError,
            "weakly-referenced object no longer exists",
        )
    })
}

fn unwrap_proxy(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if is_proxy(rt, value) {
        require_target(rt, value)
    } else {
        Ok(value)
    }
}

/// Constructs an exact reference, reusing the canonical callback-less reference.
/// `_weakref` must have been initialized in this interpreter first.
pub fn new_ref(rt: &mut Rt, referent: Value, callback: Value) -> PyResult<Value> {
    let class = registered(rt, &REFERENCE_TYPE);
    reference_of_type(rt, class, referent, callback)
}

fn reference_of_type(
    rt: &mut Rt,
    class: Gc<Type>,
    referent: Value,
    callback: Value,
) -> PyResult<Value> {
    let exact = class == registered(rt, &REFERENCE_TYPE);
    if exact
        && callback.is_none()
        && let Some(reference) = runtime::basic_ref(rt, referent)
    {
        return Ok(reference);
    }
    runtime::allocate(rt, class, referent, callback)
}

fn positional_arity(rt: &mut Rt, name: &str, count: usize) -> PyResult<()> {
    if count < 1 {
        Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected at least 1 argument, got {count}"),
        ))
    } else if count > 2 {
        Err(rt.raise(
            Exc::TypeError,
            format!("{name} expected at most 2 arguments, got {count}"),
        ))
    } else {
        Ok(())
    }
}

fn keywords(names: Value) -> usize {
    Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len)
}

fn reference_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // __new__ deliberately ignores keyword arguments. ref.__init__ rejects them;
    // subclasses overriding __init__ can accept their own keywords (e.g. KeyedRef).
    let positional = args.len() - keywords(names);
    positional_arity(rt, "__new__", positional)?;
    reference_of_type(
        rt,
        Gc::<Type>::downcast(class).expect("__new__ validated class"),
        args[0],
        args.get(1)
            .copied()
            .filter(|_| positional == 2)
            .unwrap_or(Value::NONE),
    )
}

fn reference_init(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if keywords(names) != 0 {
        return Err(rt.raise(Exc::TypeError, "ref() takes no keyword arguments"));
    }
    positional_arity(rt, "__init__", args.len())?;
    Ok(Value::NONE)
}

fn reference_call(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if keywords(names) != 0 {
        return Err(rt.raise(Exc::TypeError, "weakref() takes no keyword arguments"));
    }
    if !args.is_empty() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("weakref expected 0 arguments, got {}", args.len()),
        ));
    }
    Ok(deref(rt, this).unwrap_or(Value::NONE))
}

fn reference_callback(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(runtime::callback(this))
}

fn reference_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if let Some(cached) = runtime::hash(this) {
        return int::from_i64(rt, cached);
    }
    let referent =
        deref(rt, this).ok_or_else(|| rt.raise(Exc::TypeError, "weak object has gone away"))?;
    let hash = hashing::hash(rt, referent)?;
    runtime::set_hash(this, hash);
    int::from_i64(rt, hash)
}

fn reference_compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !is_reference(rt, other) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    match (deref(rt, this), deref(rt, other)) {
        (Some(left), Some(right)) => compare::rich_compare(rt, left, right, op),
        _ => Ok(boolean(if matches!(op, RichOp::Eq) {
            this == other
        } else {
            this != other
        })),
    }
}

fn reference_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    reference_compare(rt, this, other, RichOp::Eq)
}

fn reference_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    reference_compare(rt, this, other, RichOp::Ne)
}

const fn reference_order(_: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

fn reference_class_getitem(rt: &mut Rt, class: Value, argument: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, argument)
}

fn reference_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let text = match deref(rt, this) {
        Some(target) => {
            // Special lookup considers the type, not an instance __name__ field.
            let suffix = if let Some(name) =
                objects::slots::lookup_special(rt, target, objects::Name::DunderName)?
                && let Some(name) = Gc::<string::Str>::downcast(name)
            {
                format!(" ({})", *name)
            } else {
                String::new()
            };
            format!(
                "<weakref at {:#x}; to '{}' at {:#x}{suffix}>",
                this.id(),
                rt.type_name(target),
                target.id()
            )
        }
        None => format!("<weakref at {:#x}; dead>", this.id()),
    };
    string::from_str(rt, &text)
}

/// Reports callback errors without leaking a pending exception into the safe point.
pub(super) fn callback_error(rt: &mut Rt, callback: Value, kind: &str) {
    let exception = rt.take_exception();
    let representation = if let Ok(value) = repr::repr(rt, callback) {
        Gc::<string::Str>::downcast(value)
            .expect("repr string")
            .to_string()
    } else {
        rt.clear_exception();
        "<object repr() failed>".to_owned()
    };
    let message = format!("Exception ignored while calling {kind} callback {representation}");
    rt.report_unraisable(exception, Value::NONE, &message);
}

fn run_callback(rt: &mut Rt, reference: Value, callback: Value) {
    if call::call(rt, callback, &[reference], Value::NONE).is_err() {
        callback_error(rt, callback, "weakref");
    }
}

fn proxy(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if keywords(names) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            "_weakref.proxy() takes no keyword arguments",
        ));
    }
    positional_arity(rt, "proxy", args.len())?;
    let target = args[0];
    let callback = args.get(1).copied().unwrap_or(Value::NONE);
    let callable = target.is_func() || rt.type_of(target).slot(Slot::Call).is_some();
    let class = registered(
        rt,
        if callable {
            &CALLABLE_PROXY_TYPE
        } else {
            &PROXY_TYPE
        },
    );
    if callback.is_none()
        && let Some(reference) = runtime::basic_proxy(rt, target)
    {
        return Ok(reference);
    }
    runtime::allocate(rt, class, target, callback)
}

fn proxy_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("type receiver");
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot create '{}' instances", class.display_name()),
    ))
}

fn proxy_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let text = match deref(rt, this) {
        Some(target) => format!(
            "<weakproxy at {:#x}; to '{}' at {:#x}>",
            this.id(),
            rt.type_name(target),
            target.id(),
        ),
        None => format!("<weakproxy at {:#x}; dead>", this.id()),
    };
    string::from_str(rt, &text)
}

fn proxy_getattr(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    let name = unwrap_proxy(rt, name)?;
    attribute::getattr(rt, target, name)
}

fn proxy_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    attribute::setattr(rt, target, args[0], args[1])?;
    Ok(Value::NONE)
}

fn proxy_delattr(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    attribute::delattr(rt, target, name)?;
    Ok(Value::NONE)
}

fn proxy_call(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    call::call(rt, target, args, names)
}

const fn boolean(value: bool) -> Value {
    if value { Value::TRUE } else { Value::FALSE }
}

macro_rules! unary {
    ($($name:ident => $body:path),* $(,)?) => {
        $(fn $name(rt: &mut Rt, this: Value) -> PyResult<Value> {
            let target = require_target(rt, this)?;
            $body(rt, target)
        })*
    };
}

unary! {
    proxy_str => repr::to_str,
    proxy_iter => container::iter,
    proxy_int => number::to_int,
    proxy_float => number::to_float,
    proxy_index => number::index,
}

fn proxy_bool(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    number::truthy(rt, target).map(boolean)
}

fn proxy_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    let len = container::len(rt, target)?;
    int::from_i128(rt, len as i128)
}

fn proxy_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    let Some(method) = rt.type_of(target).slot(Slot::Next) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!("'{}' object is not an iterator", rt.type_name(target)),
        ));
    };
    call::call_method_value(rt, method, target, &[], Value::NONE)
}

fn proxy_getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    let key = unwrap_proxy(rt, key)?;
    container::getitem(rt, target, key)
}

fn proxy_setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    container::setitem(rt, target, args[0], args[1])?;
    Ok(Value::NONE)
}

fn proxy_delitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    container::delitem(rt, target, key)?;
    Ok(Value::NONE)
}

fn proxy_contains(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    container::contains(rt, target, item).map(boolean)
}

fn proxy_bytes(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    call::call_method(rt, target, objects::Name::Bytes, &[])
}

fn proxy_reversed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let target = require_target(rt, this)?;
    call::call_method(rt, target, objects::Name::Reversed, &[])
}

macro_rules! comparisons {
    ($($name:ident => $op:ident),* $(,)?) => {
        $(fn $name(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            let left = require_target(rt, this)?;
            let right = unwrap_proxy(rt, other)?;
            compare::rich_compare(rt, left, right, RichOp::$op)
        })*
    };
}

comparisons! {
    proxy_lt => Lt, proxy_le => Le, proxy_eq => Eq,
    proxy_ne => Ne, proxy_gt => Gt, proxy_ge => Ge,
}

macro_rules! arithmetic {
    ($($forward:ident, $reverse:ident, $inplace:ident => $op:ident);* $(;)?) => {
        $(fn $forward(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            let left = require_target(rt, this)?;
            let right = unwrap_proxy(rt, other)?;
            number::binary_op(rt, BinOp::$op, left, right)
        }
        fn $reverse(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            let right = require_target(rt, this)?;
            let left = unwrap_proxy(rt, other)?;
            number::binary_op(rt, BinOp::$op, left, right)
        }
        fn $inplace(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            let left = require_target(rt, this)?;
            let right = unwrap_proxy(rt, other)?;
            number::inplace_op(rt, BinOp::$op, left, right)
        })*
    };
}

arithmetic! {
    proxy_add, proxy_radd, proxy_iadd => Add;
    proxy_sub, proxy_rsub, proxy_isub => Sub;
    proxy_mul, proxy_rmul, proxy_imul => Mul;
    proxy_matmul, proxy_rmatmul, proxy_imatmul => MatMul;
    proxy_truediv, proxy_rtruediv, proxy_itruediv => TrueDiv;
    proxy_floordiv, proxy_rfloordiv, proxy_ifloordiv => FloorDiv;
    proxy_mod, proxy_rmod, proxy_imod => Mod;
    proxy_lshift, proxy_rlshift, proxy_ilshift => LShift;
    proxy_rshift, proxy_rrshift, proxy_irshift => RShift;
    proxy_and, proxy_rand, proxy_iand => And;
    proxy_xor, proxy_rxor, proxy_ixor => Xor;
    proxy_or, proxy_ror, proxy_ior => Or;
}

fn proxy_divmod(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let left = require_target(rt, this)?;
    let right = unwrap_proxy(rt, other)?;
    number::binary_op(rt, BinOp::DivMod, left, right)
}

fn proxy_rdivmod(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let right = require_target(rt, this)?;
    let left = unwrap_proxy(rt, other)?;
    number::binary_op(rt, BinOp::DivMod, left, right)
}

fn proxy_pow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let left = require_target(rt, this)?;
    let right = unwrap_proxy(rt, args[0])?;
    let modulus = unwrap_proxy(rt, args.get(1).copied().unwrap_or(Value::NONE))?;
    number::power(rt, left, right, modulus)
}

fn proxy_rpow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let right = require_target(rt, this)?;
    let left = unwrap_proxy(rt, args[0])?;
    let modulus = unwrap_proxy(rt, args.get(1).copied().unwrap_or(Value::NONE))?;
    number::power(rt, left, right, modulus)
}

fn proxy_ipow(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let left = require_target(rt, this)?;
    let right = unwrap_proxy(rt, other)?;
    number::inplace_op(rt, BinOp::Pow, left, right)
}

macro_rules! unary_numbers {
    ($($name:ident => $op:ident),* $(,)?) => {
        $(fn $name(rt: &mut Rt, this: Value) -> PyResult<Value> {
            let target = require_target(rt, this)?;
            number::unary_op(rt, UnaryOp::$op, target)
        })*
    };
}

unary_numbers! { proxy_neg => Neg, proxy_pos => Pos, proxy_abs => Abs, proxy_invert => Invert }

fn getweakrefcount(rt: &mut Rt, _: Value, target: Value) -> PyResult<Value> {
    let count = runtime::count(rt, target);
    int::from_i128(rt, count as i128)
}

fn getweakrefs(rt: &mut Rt, _: Value, target: Value) -> PyResult<Value> {
    runtime::references(rt, target)
}

fn remove_dead_weakref(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(mapping) = Gc::<Dict>::downcast(args[0]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "_remove_dead_weakref() argument 1 must be dict, not {}",
                rt.type_name(args[0])
            ),
        ));
    };
    // The predicate sees the current entry after hashing/equality have finished,
    // with no Python code between the predicate and the actual deletion.
    let reference_type = registered(rt, &REFERENCE_TYPE);
    let mut invalid = false;
    dict::delitem_if(rt, mapping, args[1], |rt, value| {
        if objects::mro::is_subtype(rt.type_of(value), reference_type) {
            deref(rt, value).is_none()
        } else {
            invalid = true;
            false
        }
    })?;
    if invalid {
        return Err(rt.raise(Exc::TypeError, "not a weakref"));
    }
    Ok(Value::NONE)
}

static REFERENCE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(reference_new)),
    MethodDef::method("__init__", NativeFn::Keywords(reference_init)),
    MethodDef::method("__call__", NativeFn::Keywords(reference_call)),
    MethodDef::method("__repr__", NativeFn::NoArgs(reference_repr)),
    MethodDef::method("__hash__", NativeFn::NoArgs(reference_hash)),
    MethodDef::method("__lt__", NativeFn::OneArg(reference_order)),
    MethodDef::method("__le__", NativeFn::OneArg(reference_order)),
    MethodDef::method("__gt__", NativeFn::OneArg(reference_order)),
    MethodDef::method("__ge__", NativeFn::OneArg(reference_order)),
    MethodDef::method("__eq__", NativeFn::OneArg(reference_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(reference_ne)),
    MethodDef::getter("__callback__", reference_callback),
    MethodDef::class_method(
        "__class_getitem__",
        NativeFn::OneArg(reference_class_getitem),
    ),
];

macro_rules! proxy_methods {
    ($($extra:expr),* $(,)?) => { &[
        MethodDef::new(NativeFn::Keywords(proxy_new)),
        MethodDef::method("__repr__", NativeFn::NoArgs(proxy_repr)),
        MethodDef::method("__str__", NativeFn::NoArgs(proxy_str)),
        MethodDef::method("__getattribute__", NativeFn::OneArg(proxy_getattr)),
        MethodDef::method("__setattr__", NativeFn::Positional { min: 2, max: 2, f: proxy_setattr }),
        MethodDef::method("__delattr__", NativeFn::OneArg(proxy_delattr)),
        MethodDef::method("__lt__", NativeFn::OneArg(proxy_lt)),
        MethodDef::method("__le__", NativeFn::OneArg(proxy_le)),
        MethodDef::method("__eq__", NativeFn::OneArg(proxy_eq)),
        MethodDef::method("__ne__", NativeFn::OneArg(proxy_ne)),
        MethodDef::method("__gt__", NativeFn::OneArg(proxy_gt)),
        MethodDef::method("__ge__", NativeFn::OneArg(proxy_ge)),
        MethodDef::method("__iter__", NativeFn::NoArgs(proxy_iter)),
        MethodDef::method("__next__", NativeFn::NoArgs(proxy_next)),
        MethodDef::method("__bool__", NativeFn::NoArgs(proxy_bool)),
        MethodDef::method("__len__", NativeFn::NoArgs(proxy_len)),
        MethodDef::method("__getitem__", NativeFn::OneArg(proxy_getitem)),
        MethodDef::method("__setitem__", NativeFn::Positional { min: 2, max: 2, f: proxy_setitem }),
        MethodDef::method("__delitem__", NativeFn::OneArg(proxy_delitem)),
        MethodDef::method("__contains__", NativeFn::OneArg(proxy_contains)),
        MethodDef::method("__bytes__", NativeFn::NoArgs(proxy_bytes)),
        MethodDef::method("__reversed__", NativeFn::NoArgs(proxy_reversed)),
        MethodDef::method("__neg__", NativeFn::NoArgs(proxy_neg)),
        MethodDef::method("__pos__", NativeFn::NoArgs(proxy_pos)),
        MethodDef::method("__abs__", NativeFn::NoArgs(proxy_abs)),
        MethodDef::method("__invert__", NativeFn::NoArgs(proxy_invert)),
        MethodDef::method("__int__", NativeFn::NoArgs(proxy_int)),
        MethodDef::method("__float__", NativeFn::NoArgs(proxy_float)),
        MethodDef::method("__index__", NativeFn::NoArgs(proxy_index)),
        MethodDef::method("__add__", NativeFn::OneArg(proxy_add)),
        MethodDef::method("__radd__", NativeFn::OneArg(proxy_radd)),
        MethodDef::method("__iadd__", NativeFn::OneArg(proxy_iadd)),
        MethodDef::method("__sub__", NativeFn::OneArg(proxy_sub)),
        MethodDef::method("__rsub__", NativeFn::OneArg(proxy_rsub)),
        MethodDef::method("__isub__", NativeFn::OneArg(proxy_isub)),
        MethodDef::method("__mul__", NativeFn::OneArg(proxy_mul)),
        MethodDef::method("__rmul__", NativeFn::OneArg(proxy_rmul)),
        MethodDef::method("__imul__", NativeFn::OneArg(proxy_imul)),
        MethodDef::method("__matmul__", NativeFn::OneArg(proxy_matmul)),
        MethodDef::method("__rmatmul__", NativeFn::OneArg(proxy_rmatmul)),
        MethodDef::method("__imatmul__", NativeFn::OneArg(proxy_imatmul)),
        MethodDef::method("__truediv__", NativeFn::OneArg(proxy_truediv)),
        MethodDef::method("__rtruediv__", NativeFn::OneArg(proxy_rtruediv)),
        MethodDef::method("__itruediv__", NativeFn::OneArg(proxy_itruediv)),
        MethodDef::method("__floordiv__", NativeFn::OneArg(proxy_floordiv)),
        MethodDef::method("__rfloordiv__", NativeFn::OneArg(proxy_rfloordiv)),
        MethodDef::method("__ifloordiv__", NativeFn::OneArg(proxy_ifloordiv)),
        MethodDef::method("__mod__", NativeFn::OneArg(proxy_mod)),
        MethodDef::method("__rmod__", NativeFn::OneArg(proxy_rmod)),
        MethodDef::method("__imod__", NativeFn::OneArg(proxy_imod)),
        MethodDef::method("__divmod__", NativeFn::OneArg(proxy_divmod)),
        MethodDef::method("__rdivmod__", NativeFn::OneArg(proxy_rdivmod)),
        MethodDef::method("__pow__", NativeFn::Positional { min: 1, max: 2, f: proxy_pow }),
        MethodDef::method("__rpow__", NativeFn::Positional { min: 1, max: 2, f: proxy_rpow }),
        MethodDef::method("__ipow__", NativeFn::OneArg(proxy_ipow)),
        MethodDef::method("__lshift__", NativeFn::OneArg(proxy_lshift)),
        MethodDef::method("__rlshift__", NativeFn::OneArg(proxy_rlshift)),
        MethodDef::method("__ilshift__", NativeFn::OneArg(proxy_ilshift)),
        MethodDef::method("__rshift__", NativeFn::OneArg(proxy_rshift)),
        MethodDef::method("__rrshift__", NativeFn::OneArg(proxy_rrshift)),
        MethodDef::method("__irshift__", NativeFn::OneArg(proxy_irshift)),
        MethodDef::method("__and__", NativeFn::OneArg(proxy_and)),
        MethodDef::method("__rand__", NativeFn::OneArg(proxy_rand)),
        MethodDef::method("__iand__", NativeFn::OneArg(proxy_iand)),
        MethodDef::method("__xor__", NativeFn::OneArg(proxy_xor)),
        MethodDef::method("__rxor__", NativeFn::OneArg(proxy_rxor)),
        MethodDef::method("__ixor__", NativeFn::OneArg(proxy_ixor)),
        MethodDef::method("__or__", NativeFn::OneArg(proxy_or)),
        MethodDef::method("__ror__", NativeFn::OneArg(proxy_ror)),
        MethodDef::method("__ior__", NativeFn::OneArg(proxy_ior)),
        MethodDef::none("__hash__"),
        $($extra,)*
    ] };
}

static PROXY_METHODS: &[MethodDef] = proxy_methods![];
static CALLABLE_PROXY_METHODS: &[MethodDef] = proxy_methods![MethodDef::method(
    "__call__",
    NativeFn::Keywords(proxy_call)
),];

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("proxy", NativeFn::Keywords(proxy))
        .with_doc("Create a proxy object that weakly references 'object'.\n\n'callback', if given, is called with a reference to the\nproxy when 'object' is about to be finalized."),
    MethodDef::method("getweakrefcount", NativeFn::OneArg(getweakrefcount))
        .with_doc("Return the number of weak references to 'object'."),
    MethodDef::method("getweakrefs", NativeFn::OneArg(getweakrefs))
        .with_doc("Return a list of all weak reference objects pointing to 'object'."),
    MethodDef::method("_remove_dead_weakref", NativeFn::Positional { min: 2, max: 2, f: remove_dead_weakref })
        .with_doc("Atomically remove key from dict if it points to a dead weakref."),
];

/// Creates the complete `_weakref` module and installs its collector callback service.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_weakref")?;
    runtime::install(&mut vm.rt, run_callback);
    for (key, name, flags, methods) in [
        (
            &REFERENCE_TYPE,
            "ReferenceType",
            TypeFlags::BASE_TYPE,
            REFERENCE_METHODS,
        ),
        (
            &PROXY_TYPE,
            "ProxyType",
            TypeFlags::default(),
            PROXY_METHODS,
        ),
        (
            &CALLABLE_PROXY_TYPE,
            "CallableProxyType",
            TypeFlags::default(),
            CALLABLE_PROXY_METHODS,
        ),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "weakref",
                doc: None,
                layout: runtime::layout(),
                flags,
                methods,
            },
            &[],
        )?;
        vm.register_type(key, ty);
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
        if core::ptr::eq(key, &REFERENCE_TYPE) {
            crate::module::add(vm, module, "ref", value)?;
        }
    }
    for def in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    let doc = string::from_str(&mut vm.rt, "Weak-reference support module.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

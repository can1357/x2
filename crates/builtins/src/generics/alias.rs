use super::*;
use objects::{attrs, compare, hashing, int};
const ORIGIN: usize = 0;
const ARGS: usize = 1;
const PARAMETERS: usize = 2;
const UNPACKED: usize = 3;

pub(super) fn new(rt: &mut Rt, origin: Value, args: Value) -> PyResult<Value> {
    let ty = with_vm(rt, |vm| registered(vm, &GENERIC_ALIAS))?;
    allocate(rt, ty, origin, args, Value::FALSE)
}
fn allocate(
    rt: &mut Rt,
    ty: Gc<Type>,
    origin: Value,
    args: Value,
    unpacked: Value,
) -> PyResult<Value> {
    let args = tuple_of(rt, args)?;
    let parameters = Value::MISSING;
    let value = instance::new(rt, ty)?;
    let f = fields(rt, value);
    f.set(rt, ORIGIN, origin);
    f.set(rt, ARGS, args);
    f.set(rt, PARAMETERS, parameters);
    f.set(rt, UNPACKED, unpacked);
    Ok(value)
}
fn construct(rt: &mut Rt, ty: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if !names.is_none()
        && let Some(names) = Gc::<tuple::Tuple>::downcast(names)
        && tuple::len(names) > 0
    {
        return Err(rt.raise(Exc::TypeError, "GenericAlias() takes no keyword arguments"));
    }
    if args.len() != 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("GenericAlias expected 2 arguments, got {}", args.len()),
        ));
    }
    allocate(
        rt,
        Gc::<Type>::downcast(ty).expect("class"),
        args[0],
        args[1],
        Value::FALSE,
    )
}
fn class_getitem(rt: &mut Rt, origin: Value, args: Value) -> PyResult<Value> {
    new(rt, origin, args)
}
fn origin(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(fields(rt, this).get(ORIGIN))
}
fn args(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(fields(rt, this).get(ARGS))
}
fn params(rt: &mut Rt, this: Value) -> PyResult<Value> {
    parameters_for(rt, this)
}
fn unpacked(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(fields(rt, this).get(UNPACKED))
}
fn unpacked_tuple(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = fields(rt, this);
    if f.get(UNPACKED) == Value::TRUE && f.get(ORIGIN) == rt.ty(BuiltinType::Tuple).value(rt) {
        Ok(f.get(ARGS))
    } else {
        Ok(Value::NONE)
    }
}
fn getitem(rt: &mut Rt, this: Value, supplied: Value) -> PyResult<Value> {
    let f = fields(rt, this);
    let origin = f.get(ORIGIN);
    let parameters = parameters_for(rt, this)?;
    let args = f.get(ARGS);
    let unpacked = f.get(UNPACKED);
    let args = substitute(rt, this, parameters, supplied, args)?;
    let ty = rt.type_of(this);
    allocate(rt, ty, origin, args, unpacked)
}
fn call_origin(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let origin = fields(rt, this).get(ORIGIN);
    let result = call::call(rt, origin, args, names)?;
    let name = intern::intern_static(rt, "__orig_class__")?;
    match attribute::setattr(rt, result, name, this) {
        Ok(()) => {}
        Err(_) if rt.catch(Exc::AttributeError) || rt.catch(Exc::TypeError) => {}
        Err(error) => return Err(error),
    }
    Ok(result)
}
fn getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let key = text(name);
    if matches!(
        key.as_str(),
        "__origin__"
            | "__args__"
            | "__parameters__"
            | "__unpacked__"
            | "__typing_unpacked_tuple_args__"
            | "__mro_entries__"
            | "__reduce__"
            | "__reduce_ex__"
            | "__copy__"
            | "__deepcopy__"
            | "__class__"
            // `attr_blocked`: never the origin's `__bases__` (issubclass needs a class).
            | "__bases__"
    ) {
        if let Some(value) = attrs::generic_getattr(rt, this, name)? {
            return Ok(value);
        }
        return Err(attrs::attribute_error(
            rt,
            this,
            name,
            format!("'types.GenericAlias' object has no attribute '{key}'"),
        ));
    }
    let origin = fields(rt, this).get(ORIGIN);
    attribute::getattr(rt, origin, name)
}
fn repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    rt.check_native_stack(" while getting the repr of an object")?;
    let f = fields(rt, this);
    let mut output = if f.get(UNPACKED) == Value::TRUE {
        String::from("*")
    } else {
        String::new()
    };
    output.push_str(&render(rt, f.get(ORIGIN))?);
    output.push('[');
    let args = Gc::<tuple::Tuple>::downcast(f.get(ARGS)).expect("args");
    if tuple::len(args) == 0 {
        output.push_str("()");
    }
    for index in 0..tuple::len(args) {
        if index != 0 {
            output.push_str(", ");
        }
        output.push_str(&render(rt, tuple::item(args, index))?);
    }
    output.push(']');
    string::from_str(rt, &output)
}
fn eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if !with_vm(rt, |vm| is_kind(vm, other, &GENERIC_ALIAS))? {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let a = fields(rt, this);
    let b = fields(rt, other);
    Ok(Value::from_bool(
        a.get(UNPACKED) == b.get(UNPACKED)
            && compare::eq(rt, a.get(ORIGIN), b.get(ORIGIN))?
            && compare::eq(rt, a.get(ARGS), b.get(ARGS))?,
    ))
}
fn ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let result = eq(rt, this, other)?;
    Ok(if result.is_not_implemented() {
        result
    } else {
        Value::from_bool(!result.as_bool())
    })
}
fn hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = fields(rt, this);
    let a = hashing::hash(rt, f.get(ORIGIN))?;
    let b = hashing::hash(rt, f.get(ARGS))?;
    int::from_i64(rt, hashing::reserve(a ^ b))
}
fn mro_entries(rt: &mut Rt, this: Value, _: Value) -> PyResult<Value> {
    let origin = fields(rt, this).get(ORIGIN);
    tuple::from_slice(rt, &[origin])
}
fn instancecheck(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "isinstance() argument 2 cannot be a parameterized generic",
    ))
}
fn subclasscheck(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "issubclass() argument 2 cannot be a parameterized generic",
    ))
}
fn iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = fields(rt, this);
    let ty = rt.type_of(this);
    let value = allocate(rt, ty, f.get(ORIGIN), f.get(ARGS), Value::TRUE)?;
    let values = tuple::from_slice(rt, &[value])?;
    container::iter(rt, values)
}
/// `__reduce__`: `(type(self), (origin, args))`; a starred alias reduces to `(next, (it,))`
/// where `it` yields the starred alias and pickles through the plain one, as CPython's
/// alias iterator does (here `map(next, map(iter, (GenericAlias(origin, args),)))`).
fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = fields(rt, this);
    let (origin, args, unpacked) = (f.get(ORIGIN), f.get(ARGS), f.get(UNPACKED));
    let ty = rt.type_of(this);
    if unpacked == Value::TRUE {
        let name = intern::intern_static(rt, "next")?;
        let builtins = with_vm(rt, |vm| vm.builtins());
        let namespace = Gc::<objects::dict::Dict>::exact(builtins).expect("builtins dict");
        let next = objects::dict::lookup(rt, namespace, name)?.expect("builtins.next");
        let name = intern::intern_static(rt, "iter")?;
        let builtin_iter = objects::dict::lookup(rt, namespace, name)?.expect("builtins.iter");
        let name = intern::intern_static(rt, "map")?;
        let map = objects::dict::lookup(rt, namespace, name)?.expect("builtins.map");
        let plain = allocate(rt, ty, origin, args, Value::FALSE)?;
        let plains = tuple::from_slice(rt, &[plain])?;
        let iterators = call::call(rt, map, &[builtin_iter, plains], Value::NONE)?;
        let iterator = call::call(rt, map, &[next, iterators], Value::NONE)?;
        let inner = tuple::from_slice(rt, &[iterator])?;
        return tuple::from_slice(rt, &[next, inner]);
    }
    let inner = tuple::from_slice(rt, &[origin, args])?;
    let class = ty.value(rt);
    tuple::from_slice(rt, &[class, inner])
}
fn dir(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let origin = fields(rt, this).get(ORIGIN);
    let names = crate::functions::dir_object(rt, origin)?;
    let values = Gc::<list::List>::downcast(names).expect("dir list");
    for name in [
        "__origin__",
        "__args__",
        "__parameters__",
        "__unpacked__",
        "__typing_unpacked_tuple_args__",
        "__mro_entries__",
    ] {
        let value = intern::intern_static(rt, name)?;
        if !list::contains(rt, values, value)? {
            list::append(rt, values, value)?;
        }
    }
    Ok(names)
}
pub(super) static CLASS_GETITEM: &[MethodDef] = &[MethodDef::class_method(
    "__class_getitem__",
    NativeFn::OneArg(class_getitem),
)];
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(construct)),
    MethodDef::getter("__origin__", origin),
    MethodDef::getter("__args__", args),
    MethodDef::getter("__parameters__", params),
    MethodDef::getter("__unpacked__", unpacked),
    MethodDef::getter("__typing_unpacked_tuple_args__", unpacked_tuple),
    MethodDef::method("__getattribute__", NativeFn::OneArg(getattribute)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem)),
    MethodDef::method("__call__", NativeFn::Keywords(call_origin)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash)),
    MethodDef::method("__or__", NativeFn::OneArg(union::or)),
    MethodDef::method("__ror__", NativeFn::OneArg(union::ror)),
    MethodDef::method("__mro_entries__", NativeFn::OneArg(mro_entries)),
    MethodDef::method("__instancecheck__", NativeFn::OneArg(instancecheck)),
    MethodDef::method("__subclasscheck__", NativeFn::OneArg(subclasscheck)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter)),
    MethodDef::method("__dir__", NativeFn::NoArgs(dir)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
];

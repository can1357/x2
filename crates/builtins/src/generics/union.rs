use super::*;
use objects::{compare, hashing, int};
const ARGS: usize = 1;
const PARAMETERS: usize = 2;
/// The hashable arguments as a frozenset (`unionobject.hashable_args`).
const HASHABLE: usize = 3;
/// The unhashable arguments as a tuple, or `None` (`unionobject.unhashable_args`).
const UNHASHABLE: usize = 4;
/// The number of fields of a union instance.
pub(super) const FIELDS: u16 = 5;

/// `unionbuilder`: the arguments in order, with the hashable ones in a set and the others in
/// a list, so duplicates are found by hash first and by `==` only among unhashable ones.
struct Builder {
    args: Gc<list::List>,
    hashable: Value,
    unhashable: Gc<list::List>,
}
fn builder(rt: &mut Rt) -> PyResult<Builder> {
    let args = empty_list(rt)?;
    let hashable = objects::set::new(rt)?;
    let unhashable = empty_list(rt)?;
    Ok(Builder {
        args,
        hashable,
        unhashable,
    })
}
/// Whether `items` holds a value equal to `value` (`PySequence_Contains`).
fn contains(rt: &mut Rt, items: Value, value: Value) -> PyResult<bool> {
    let iterator = container::iter(rt, items)?;
    while let Some(item) = container::next(rt, iterator)? {
        if item == value || compare::eq(rt, item, value)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// CPython's `is_unionable`: `None`, a type, a sentinel, a generic alias, a union or a
/// `TypeAliasType` (exactly).
fn is_unionable(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if value.is_none() || Gc::<Type>::downcast(value).is_some() {
        return Ok(true);
    }
    if with_vm(rt, |vm| is_kind(vm, value, &GENERIC_ALIAS))?
        || with_vm(rt, |vm| is_kind(vm, value, &UNION))?
        || with_vm(rt, |vm| {
            is_kind(vm, value, &crate::functions::SENTINEL_TYPE)
        })?
    {
        return Ok(true);
    }
    let alias = with_vm(rt, |vm| vm.registered_type(&crate::intrinsics::ALIAS_TYPE));
    Ok(alias.is_some_and(|alias| rt.type_of(value) == alias))
}
/// `_Py_union_type_or`, the `|` of types, generic aliases, sentinels and type aliases: a
/// union of two unionable operands without `typing._type_check`, else `NotImplemented`.
pub(super) fn or(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    if !is_unionable(rt, left)? || !is_unionable(rt, right)? {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    build(rt, &[left, right], false)
}
pub(super) fn ror(rt: &mut Rt, right: Value, left: Value) -> PyResult<Value> {
    or(rt, left, right)
}
/// `_Py_union_from_tuple((left, right))`, the `|` of unions, type variables and forward
/// references: every operand goes through `typing._type_check`.
pub(super) fn checked_or(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    build(rt, &[left, right], true)
}
fn checked_ror(rt: &mut Rt, right: Value, left: Value) -> PyResult<Value> {
    checked_or(rt, left, right)
}
/// CPython's `type_check`: unionable values as they are, anything else through
/// `typing._type_check` (which turns strings into forward references).
fn type_check(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if is_unionable(rt, value)? {
        return Ok(value);
    }
    let check = crate::intrinsics::typing_function(rt, "_type_check")?;
    let message = string::from_str(rt, "Union[arg, ...]: each arg must be a type.")?;
    call::call(rt, check, &[value, message], Value::NONE)
}
/// `unionbuilder_add_single`: unions contribute their arguments, duplicates are dropped.
fn append(rt: &mut Rt, builder: &Builder, value: Value, checked: bool) -> PyResult<()> {
    let value = if value.is_none() {
        rt.ty(BuiltinType::NoneType).value(rt)
    } else {
        value
    };
    if with_vm(rt, |vm| is_kind(vm, value, &UNION))? {
        let args = Gc::<tuple::Tuple>::downcast(fields(rt, value).get(ARGS)).expect("args");
        for i in 0..tuple::len(args) {
            append(rt, builder, tuple::item(args, i), checked)?;
        }
        return Ok(());
    }
    let value = if checked {
        type_check(rt, value)?
    } else {
        value
    };
    // `unionbuilder_add_single_unchecked`.
    if hashing::hash(rt, value).is_ok() {
        if objects::set::contains_any(rt, builder.hashable, value)? {
            return Ok(());
        }
        objects::set::add_any(rt, builder.hashable, value)?;
    } else {
        rt.clear_exception();
        let unhashable = builder.unhashable.value(rt);
        if contains(rt, unhashable, value)? {
            return Ok(());
        }
        list::append(rt, builder.unhashable, value)?;
    }
    list::append(rt, builder.args, value)
}
fn build(rt: &mut Rt, args: &[Value], checked: bool) -> PyResult<Value> {
    let builder = builder(rt)?;
    for &arg in args {
        append(rt, &builder, arg, checked)?;
    }
    finish(rt, &builder)
}
/// `make_union`: the single argument itself, or a union of them.
fn finish(rt: &mut Rt, builder: &Builder) -> PyResult<Value> {
    let values = builder.args;
    if list::len(values) == 0 {
        return Err(rt.raise(Exc::TypeError, "Cannot take a Union of no types."));
    }
    if list::len(values) == 1 {
        return Ok(list::item_at(values, 0).expect("item"));
    }
    let args = as_tuple(rt, values)?;
    let frozenset = rt.ty(BuiltinType::FrozenSet).value(rt);
    let hashable = call::call(rt, frozenset, &[builder.hashable], Value::NONE)?;
    let unhashable = if list::len(builder.unhashable) == 0 {
        Value::NONE
    } else {
        as_tuple(rt, builder.unhashable)?
    };
    let params = Value::MISSING;
    let ty = with_vm(rt, |vm| registered(vm, &UNION))?;
    let value = instance::new(rt, ty)?;
    let f = fields(rt, value);
    let origin = ty.value(rt);
    f.set(rt, 0, origin);
    f.set(rt, ARGS, args);
    f.set(rt, PARAMETERS, params);
    f.set(rt, HASHABLE, hashable);
    f.set(rt, UNHASHABLE, unhashable);
    Ok(value)
}
fn construct(rt: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "cannot create 'typing.Union' instances"))
}
fn class_getitem(rt: &mut Rt, _: Value, item: Value) -> PyResult<Value> {
    let args = tuple_of(rt, item)?;
    let args = Gc::<tuple::Tuple>::downcast(args).expect("tuple");
    let builder = builder(rt)?;
    for index in 0..tuple::len(args) {
        append(rt, &builder, tuple::item(args, index), true)?;
    }
    finish(rt, &builder)
}
fn args(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(fields(rt, this).get(ARGS))
}
fn params(rt: &mut Rt, this: Value) -> PyResult<Value> {
    parameters_for(rt, this)
}
fn origin(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(fields(rt, this).get(0))
}
fn name(rt: &mut Rt, _: Value) -> PyResult<Value> {
    intern::intern_static(rt, "Union")
}
fn getitem(rt: &mut Rt, this: Value, supplied: Value) -> PyResult<Value> {
    let f = fields(rt, this);
    let params = parameters_for(rt, this)?;
    let args = substitute(rt, this, params, supplied, f.get(ARGS))?;
    let builder = builder(rt)?;
    let args = Gc::<tuple::Tuple>::downcast(args).expect("args");
    for index in 0..tuple::len(args) {
        append(rt, &builder, tuple::item(args, index), true)?;
    }
    finish(rt, &builder)
}
fn repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    rt.check_native_stack(" while getting the repr of an object")?;
    let args = Gc::<tuple::Tuple>::downcast(fields(rt, this).get(ARGS)).expect("args");
    let mut output = String::new();
    for index in 0..tuple::len(args) {
        if index != 0 {
            output.push_str(" | ");
        }
        let arg = tuple::item(args, index);
        if arg == rt.ty(BuiltinType::NoneType).value(rt) {
            output.push_str("None");
        } else {
            output.push_str(&render(rt, arg)?);
        }
    }
    string::from_str(rt, &output)
}
/// `unions_equal`: equal hashable sets, and the same unhashable arguments both ways.
fn eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if !with_vm(rt, |vm| is_kind(vm, other, &UNION))? {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let (a, b) = (fields(rt, this), fields(rt, other));
    if !compare::eq(rt, a.get(HASHABLE), b.get(HASHABLE))? {
        return Ok(Value::FALSE);
    }
    let (left, right) = (a.get(UNHASHABLE), b.get(UNHASHABLE));
    match (
        Gc::<tuple::Tuple>::downcast(left),
        Gc::<tuple::Tuple>::downcast(right),
    ) {
        (Some(items_a), Some(items_b)) => {
            if tuple::len(items_a) != tuple::len(items_b) {
                return Ok(Value::FALSE);
            }
            for (items, other_items) in [(items_a, right), (items_b, left)] {
                for index in 0..tuple::len(items) {
                    if !contains(rt, other_items, tuple::item(items, index))? {
                        return Ok(Value::FALSE);
                    }
                }
            }
            Ok(Value::TRUE)
        }
        (None, None) => Ok(Value::TRUE),
        _ => Ok(Value::FALSE),
    }
}
fn ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let result = eq(rt, this, other)?;
    Ok(if result.is_not_implemented() {
        result
    } else {
        Value::from_bool(!result.as_bool())
    })
}
/// `union_hash`: the hash of the hashable arguments' frozenset; a union with unhashable
/// arguments raises their error (or `union contains N unhashable elements`).
fn hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = fields(rt, this);
    if let Some(items) = Gc::<tuple::Tuple>::downcast(f.get(UNHASHABLE)) {
        for index in 0..tuple::len(items) {
            hashing::hash(rt, tuple::item(items, index))?;
        }
        return Err(rt.raise(
            Exc::TypeError,
            format!("union contains {} unhashable elements", tuple::len(items)),
        ));
    }
    let hash = hashing::hash(rt, f.get(HASHABLE))?;
    int::from_i64(rt, hash)
}
fn instancecheck(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let args = Gc::<tuple::Tuple>::downcast(fields(rt, this).get(ARGS)).expect("args");
    for index in 0..tuple::len(args) {
        if typeops::isinstance(rt, value, tuple::item(args, index))? {
            return Ok(Value::TRUE);
        }
    }
    Ok(Value::FALSE)
}
fn subclasscheck(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let args = Gc::<tuple::Tuple>::downcast(fields(rt, this).get(ARGS)).expect("args");
    for index in 0..tuple::len(args) {
        if typeops::issubclass(rt, value, tuple::item(args, index))? {
            return Ok(Value::TRUE);
        }
    }
    Ok(Value::FALSE)
}
fn mro_entries(rt: &mut Rt, this: Value, _: Value) -> PyResult<Value> {
    let representation = repr(rt, this)?;
    Err(rt.raise(
        Exc::TypeError,
        format!("Cannot subclass {}", text(representation)),
    ))
}
pub(super) fn install_forward(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "ForwardRef",
            module: "typing",
            doc: None,
            layout: instance::layout(1),
            flags: TypeFlags::NONE,
            methods: FORWARD_METHODS,
        },
        &[],
    )?;
    vm.register_type(&FORWARD_REF, ty);
    Ok(())
}
fn forward(rt: &mut Rt, arg: Value) -> PyResult<Value> {
    let ty = with_vm(rt, |vm| registered(vm, &FORWARD_REF))?;
    let value = instance::new(rt, ty)?;
    fields(rt, value).set(rt, 0, arg);
    Ok(value)
}
fn forward_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if Gc::<string::Str>::downcast(args[0]).is_none() {
        return Err(rt.raise(Exc::TypeError, "Forward reference must be a string"));
    }
    forward(rt, args[0])
}
fn forward_arg(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(fields(rt, this).get(0))
}
fn forward_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let arg = fields(rt, this).get(0);
    let representation = objects::repr::repr(rt, arg)?;
    string::from_str(rt, &format!("ForwardRef({})", text(representation)))
}
fn forward_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if rt.type_of(this) != rt.type_of(other) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let a = fields(rt, this).get(0);
    let b = fields(rt, other).get(0);
    compare::eq(rt, a, b).map(Value::from_bool)
}
fn forward_hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let arg = fields(rt, this).get(0);
    let hash = hashing::hash(rt, arg)?;
    int::from_i64(rt, hash)
}
static FORWARD_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional {
        min: 1,
        max: 1,
        f: forward_new,
    }),
    MethodDef::getter("__forward_arg__", forward_arg),
    MethodDef::method("__repr__", NativeFn::NoArgs(forward_repr)),
    MethodDef::method("__eq__", NativeFn::OneArg(forward_eq)),
    MethodDef::method("__hash__", NativeFn::NoArgs(forward_hash)),
    MethodDef::method("__or__", NativeFn::OneArg(checked_or)),
    MethodDef::method("__ror__", NativeFn::OneArg(checked_ror)),
];
pub(super) static TYPE_METHODS: &[MethodDef] = &[
    MethodDef::method("__or__", NativeFn::OneArg(or)),
    MethodDef::method("__ror__", NativeFn::OneArg(ror)),
];
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(construct)),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem)),
    MethodDef::getter("__args__", args),
    MethodDef::getter("__parameters__", params),
    MethodDef::getter("__origin__", origin),
    MethodDef::getter("__name__", name),
    MethodDef::getter("__qualname__", name),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash)),
    MethodDef::method("__or__", NativeFn::OneArg(checked_or)),
    MethodDef::method("__ror__", NativeFn::OneArg(checked_ror)),
    MethodDef::method("__instancecheck__", NativeFn::OneArg(instancecheck)),
    MethodDef::method("__subclasscheck__", NativeFn::OneArg(subclasscheck)),
    MethodDef::method("__mro_entries__", NativeFn::OneArg(mro_entries)),
];

//! Runtime generic aliases and PEP 604 unions, using typing's substitution protocols.
use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, call,
    container, descr, dict, instance, intern, list, mro, slots, string, tuple, typeops,
};
use vm::{TypeKey, VmThread};
/// Per-interpreter `GenericAlias` type.
pub static GENERIC_ALIAS: TypeKey = TypeKey::new("types.GenericAlias");
/// Per-interpreter typing.Union type (also types.UnionType).
pub static UNION: TypeKey = TypeKey::new("typing.Union");
/// Per-interpreter forward-reference type used by typing.Union subscriptions.
pub static FORWARD_REF: TypeKey = TypeKey::new("typing.ForwardRef");
/// Per-interpreter opaque capsule type exported by the native _types module.
pub static CAPSULE: TypeKey = TypeKey::new("PyCapsule");
mod alias;
mod native_types;
mod union;

fn text(value: Value) -> String {
    Gc::<string::Str>::downcast(value).map_or_else(String::new, |s| s.to_string())
}
fn attr(rt: &mut Rt, value: Value, name: &'static str) -> PyResult<Option<Value>> {
    let name = intern::intern_static(rt, name)?;
    attribute::getattr_opt(rt, value, name)
}
fn with_vm<T>(rt: &mut Rt, body: impl FnOnce(&mut VmThread) -> T) -> T {
    // SAFETY: all generic native entry points are installed on VmThread runtimes.
    body(unsafe { VmThread::from_rt(rt) })
}
fn registered(vm: &mut VmThread, key: &'static TypeKey) -> PyResult<Gc<Type>> {
    vm.registered_type(key).ok_or_else(|| {
        vm.rt
            .raise(Exc::SystemError, "generic types have not been installed")
    })
}
/// Construct a generic alias from an origin and one argument or an argument tuple.
pub fn alias(rt: &mut Rt, origin: Value, args: Value) -> PyResult<Value> {
    alias::new(rt, origin, args)
}
/// `left | right` for types, generic aliases, sentinels and type aliases (CPython's
/// `_Py_union_type_or`): a union, or `NotImplemented` unless both operands are unionable.
pub fn union(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    union::or(rt, left, right)
}
/// `left | right` for type variables (`Union[left, right]`): each operand is checked with
/// `typing._type_check`, so strings become forward references.
pub fn checked_union(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    union::checked_or(rt, left, right)
}
fn is_kind(vm: &mut VmThread, value: Value, key: &'static TypeKey) -> PyResult<bool> {
    let ty = registered(vm, key)?;
    Ok(mro::is_subtype(vm.rt.type_of(value), ty))
}
fn fields(rt: &Rt, value: Value) -> objects::Fields {
    rt.fields(value).expect("generic object fields")
}
fn tuple_of(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if Gc::<tuple::Tuple>::downcast(value).is_some() {
        Ok(value)
    } else {
        tuple::from_slice(rt, &[value])
    }
}
fn empty_list(rt: &mut Rt) -> PyResult<Gc<list::List>> {
    let value = list::from_slice(rt, &[])?;
    Ok(Gc::downcast(value).expect("list"))
}
fn as_tuple(rt: &mut Rt, values: Gc<list::List>) -> PyResult<Value> {
    let value = values.value(rt);
    typeops::sequence_tuple(rt, value)
}
fn append_unique(rt: &mut Rt, values: Gc<list::List>, value: Value) -> PyResult<()> {
    for index in 0..list::len(values) {
        if list::item_at(values, index) == Some(value) {
            return Ok(());
        }
    }
    list::append(rt, values, value)
}
fn parameters_for(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let f = fields(rt, value);
    let cached = f.get(2);
    if !cached.is_missing() {
        return Ok(cached);
    }
    let result = parameters(rt, f.get(1))?;
    f.set(rt, 2, result);
    Ok(result)
}
fn parameters(rt: &mut Rt, args: Value) -> PyResult<Value> {
    let values = empty_list(rt)?;
    collect_parameters(rt, args, values)?;
    as_tuple(rt, values)
}
fn collect_parameters(rt: &mut Rt, args: Value, values: Gc<list::List>) -> PyResult<()> {
    rt.check_native_stack(" while collecting type parameters")?;
    let args = Gc::<tuple::Tuple>::downcast(args).expect("args tuple");
    for index in 0..tuple::len(args) {
        let arg = tuple::item(args, index);
        if Gc::<Type>::downcast(arg).is_some() {
            continue;
        }
        if attr(rt, arg, "__typing_subst__")?.is_some() {
            append_unique(rt, values, arg)?;
        } else if let Some(nested) = attr(rt, arg, "__parameters__")? {
            if let Some(nested) = Gc::<tuple::Tuple>::downcast(nested) {
                for index in 0..tuple::len(nested) {
                    append_unique(rt, values, tuple::item(nested, index))?;
                }
            }
        } else if let Some(items) = Gc::<list::List>::downcast(arg) {
            let items = as_tuple(rt, items)?;
            collect_parameters(rt, items, values)?;
        } else if Gc::<tuple::Tuple>::downcast(arg).is_some() {
            collect_parameters(rt, arg, values)?;
        }
    }
    Ok(())
}
fn render(rt: &mut Rt, value: Value) -> PyResult<String> {
    if value.is_ellipsis() {
        return Ok("...".into());
    }
    if value == rt.ty(BuiltinType::NoneType).value(rt) {
        return Ok("None".into());
    }
    if with_vm(rt, |vm| is_kind(vm, value, &GENERIC_ALIAS))?
        || with_vm(rt, |vm| is_kind(vm, value, &UNION))?
    {
        let representation = objects::repr::repr(rt, value)?;
        return Ok(text(representation));
    }
    if let Some(items) = Gc::<list::List>::downcast(value) {
        let result = rt.repr_guard(value, |rt| {
            // `ga_repr_items_list` reads the length once; an item removed by a `__repr__`
            // callback raises `IndexError` like `PyList_GetItemRef`.
            let mut output = String::from("[");
            for index in 0..list::len(items) {
                if index != 0 {
                    output.push_str(", ");
                }
                let Some(item) = list::item_at(items, index) else {
                    return Err(rt.raise(Exc::IndexError, "list index out of range"));
                };
                output.push_str(&render(rt, item)?);
            }
            output.push(']');
            string::from_str(rt, &output)
        })?;
        return Ok(result.map_or_else(|| "[...]".into(), text));
    }
    // `_Py_typing_type_repr`: anything with `__origin__` and `__args__` looks like a generic
    // alias (`typing.List[int]`) and shows its repr; a class shows `module.qualname`.
    if attr(rt, value, "__origin__")?.is_some() && attr(rt, value, "__args__")?.is_some() {
        let representation = objects::repr::repr(rt, value)?;
        return Ok(text(representation));
    }
    if let Some(name) = attr(rt, value, "__qualname__")?
        && let Some(module) = attr(rt, value, "__module__")?
        && !module.is_none()
    {
        let name = objects::repr::to_str(rt, name)?;
        if module.is_str() && text(module) == "builtins" {
            return Ok(text(name));
        }
        let module = objects::repr::to_str(rt, module)?;
        return Ok(format!("{}.{}", text(module), text(name)));
    }
    let value = objects::repr::repr(rt, value)?;
    Ok(text(value))
}
fn substitute(
    rt: &mut Rt,
    owner: Value,
    params: Value,
    supplied: Value,
    args: Value,
) -> PyResult<Value> {
    let params = Gc::<tuple::Tuple>::downcast(params).expect("parameters");
    if tuple::len(params) == 0 {
        let representation = objects::repr::repr(rt, owner)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("{} is not a generic class", text(representation)),
        ));
    }
    let supplied = tuple_of(rt, supplied)?;
    let mut supplied = unpack_args(rt, supplied)?;
    for index in 0..tuple::len(params) {
        let parameter = tuple::item(params, index);
        if let Some(prepare) = attr(rt, parameter, "__typing_prepare_subst__")? {
            supplied = call::call(rt, prepare, &[owner, supplied], Value::NONE)?;
        }
    }
    let supplied_tuple = Gc::<tuple::Tuple>::downcast(supplied).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            "type substitution arguments must be a tuple",
        )
    })?;
    let count = tuple::len(params);
    let actual = tuple::len(supplied_tuple);
    let representation = objects::repr::repr(rt, owner)?;
    let representation = text(representation);
    if actual != count {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "Too {} arguments for {representation}; actual {actual}, expected {}{count}",
                if actual > count { "many" } else { "few" },
                if actual < count { "at least " } else { "" }
            ),
        ));
    }
    substitute_args(rt, args, params, supplied_tuple)
}
/// `_unpack_args`: splices the arguments of each unpacked tuple (`*tuple[int, str]`,
/// `Unpack[tuple[int]]`) into the supplied tuple unless the tuple ends with `...`.
fn unpack_args(rt: &mut Rt, supplied: Value) -> PyResult<Value> {
    let items = Gc::<tuple::Tuple>::downcast(supplied).expect("supplied tuple");
    let result = empty_list(rt)?;
    for index in 0..tuple::len(items) {
        let item = tuple::item(items, index);
        if Gc::<Type>::downcast(item).is_none()
            && let Some(args) = attr(rt, item, "__typing_unpacked_tuple_args__")?
            && let Some(args) = Gc::<tuple::Tuple>::downcast(args)
            && !(tuple::len(args) > 0 && tuple::item(args, tuple::len(args) - 1).is_ellipsis())
        {
            let args = args.value(rt);
            list::extend(rt, result, args)?;
            continue;
        }
        list::append(rt, result, item)?;
    }
    as_tuple(rt, result)
}
fn substitute_args(
    rt: &mut Rt,
    args: Value,
    params: Gc<tuple::Tuple>,
    supplied: Gc<tuple::Tuple>,
) -> PyResult<Value> {
    rt.check_native_stack(" while substituting type parameters")?;
    let result = empty_list(rt)?;
    let args = Gc::<tuple::Tuple>::downcast(args).expect("args");
    for index in 0..tuple::len(args) {
        let argument = tuple::item(args, index);
        if let Some(index) =
            (0..tuple::len(params)).find(|index| tuple::item(params, *index) == argument)
        {
            let replacement = tuple::item(supplied, index);
            let replacement = if let Some(subst) = attr(rt, argument, "__typing_subst__")? {
                call::call(rt, subst, &[replacement], Value::NONE)?
            } else {
                replacement
            };
            list::append(rt, result, replacement)?;
        } else if let Some(items) = Gc::<list::List>::downcast(argument) {
            let nested = as_tuple(rt, items)?;
            let nested = substitute_args(rt, nested, params, supplied)?;
            let values = empty_list(rt)?;
            list::extend(rt, values, nested)?;
            let value = values.value(rt);
            list::append(rt, result, value)?;
        } else if Gc::<tuple::Tuple>::downcast(argument).is_some() {
            let replacement = substitute_args(rt, argument, params, supplied)?;
            list::append(rt, result, replacement)?;
        } else if let Some(nested) = attr(rt, argument, "__parameters__")? {
            if let Some(nested) =
                Gc::<tuple::Tuple>::downcast(nested).filter(|p| tuple::len(*p) > 0)
            {
                let replacements = empty_list(rt)?;
                for j in 0..tuple::len(nested) {
                    let parameter = tuple::item(nested, j);
                    let replacement = (0..tuple::len(params))
                        .find(|k| tuple::item(params, *k) == parameter)
                        .map_or(parameter, |k| tuple::item(supplied, k));
                    list::append(rt, replacements, replacement)?;
                }
                let replacements = as_tuple(rt, replacements)?;
                let replacement = container::getitem(rt, argument, replacements)?;
                let variadic = attr(rt, argument, "__typing_is_unpacked_typevartuple__")?
                    .is_some_and(|value| value == Value::TRUE);
                if variadic {
                    list::extend(rt, result, replacement)?;
                } else {
                    list::append(rt, result, replacement)?;
                }
            } else {
                list::append(rt, result, argument)?;
            }
        } else {
            list::append(rt, result, argument)?;
        }
    }
    as_tuple(rt, result)
}
fn install_on(rt: &mut Rt, ty: Gc<Type>, definitions: &'static [MethodDef]) -> PyResult<()> {
    let namespace = Gc::<dict::Dict>::downcast(ty.dict.get()).expect("type dict");
    for definition in definitions {
        let name = intern::intern_static(rt, definition.name)?;
        let value = descr::from_method_def(rt, ty, definition)?;
        dict::setitem(rt, namespace, name, value)?;
    }
    slots::type_modified(rt, ty, slots::Change::Hierarchy)
}
/// Install `GenericAlias`, Union, and the builtin generic/union operators.
pub fn install(vm: &mut VmThread, builtins: Value) -> PyResult<()> {
    let generic = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "GenericAlias",
            module: "types",
            doc: Some("Represent a PEP 585 generic type."),
            layout: instance::layout(4),
            flags: TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
            methods: alias::METHODS,
        },
        &[],
    )?;
    let union = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "Union",
            module: "typing",
            doc: Some("Union type; Union[X, Y] means either X or Y."),
            layout: instance::layout(4),
            flags: TypeFlags::SUPPORTS_WEAKREF,
            methods: union::METHODS,
        },
        &[],
    )?;
    vm.register_type(&GENERIC_ALIAS, generic);
    vm.rt.set_generic_alias_hook(alias::new);
    vm.register_type(&UNION, union);
    union::install_forward(vm)?;
    native_types::install(vm)?;
    for builtin in [
        BuiltinType::List,
        BuiltinType::Tuple,
        BuiltinType::Dict,
        BuiltinType::Set,
        BuiltinType::FrozenSet,
        BuiltinType::FrozenDict,
        BuiltinType::Slice,
        BuiltinType::MappingProxy,
        BuiltinType::MemoryView,
        BuiltinType::ClassMethod,
        BuiltinType::StaticMethod,
        BuiltinType::BaseExceptionGroup,
        BuiltinType::ExceptionGroup,
        BuiltinType::Generator,
        BuiltinType::Coroutine,
        BuiltinType::AsyncGenerator,
    ] {
        vm.install_methods(builtin, alias::CLASS_GETITEM)?;
    }
    for key in [
        &vm::template::TEMPLATE_TYPE,
        &vm::template::INTERPOLATION_TYPE,
    ] {
        let ty = vm.registered_type(key).ok_or_else(|| {
            vm.rt.raise(
                Exc::SystemError,
                "template types must be installed before generics",
            )
        })?;
        install_on(&mut vm.rt, ty, alias::CLASS_GETITEM)?;
    }
    let enumerate = attr(&mut vm.rt, builtins, "enumerate")?
        .and_then(Gc::<Type>::downcast)
        .ok_or_else(|| {
            vm.rt.raise(
                Exc::SystemError,
                "iterator types must be installed before generics",
            )
        })?;
    install_on(&mut vm.rt, enumerate, alias::CLASS_GETITEM)?;
    vm.install_methods(BuiltinType::Type, union::TYPE_METHODS)
}

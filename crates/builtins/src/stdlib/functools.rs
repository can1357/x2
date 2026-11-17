//! Native CPython 3.14 `_functools` accelerators.
//!
//! `functools.py` supplies the public decorators, including `partialmethod`; its
//! partials, descriptor binding, cache wrappers and Placeholder are backed here.
//! Mutable Python state belongs to traced instances or the interpreter registry.

use abi::{RootRange, Value};
use objects::{
    BuiltinType, Exc, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, RichOp, Rt, Slot, Type,
    TypeFlags, attribute, attrs, compare, descr, dict, hashing, instance, int, intern, mro, number,
    repr, string, tuple, typeops,
};
use vm::{StateKey, TypeKey, VmThread};

mod lru;
mod partial;

/// Registry identity of `functools.partial`.
pub static PARTIAL_TYPE: TypeKey = TypeKey::new("functools.partial");
/// Registry identity of the Placeholder singleton's type.
pub static PLACEHOLDER_TYPE: TypeKey = TypeKey::new("functools._PlaceholderType");
/// Registry identity of comparator key wrappers.
pub static KEY_WRAPPER_TYPE: TypeKey = TypeKey::new("functools.KeyWrapper");
/// Registry identity of the native cache wrapper.
pub static LRU_CACHE_TYPE: TypeKey = TypeKey::new("functools._lru_cache_wrapper");
/// Registry identity of private LRU links.
pub static LRU_LINK_TYPE: TypeKey = TypeKey::new("functools._lru_list_elem");

static PLACEHOLDER: StateKey = StateKey::new("_functools.Placeholder");
static KEYWORD_MARK: StateKey = StateKey::new("_functools.keyword_marker");

/// Creates `_functools`, registering every native type and per-interpreter singleton.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_functools")?;
    let doc = string::from_str(&mut vm.rt, "Tools that operate on functions.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    install_type(
        vm,
        &PLACEHOLDER_TYPE,
        "_PlaceholderType",
        instance::layout(0),
        TypeFlags::NONE,
        PLACEHOLDER_METHODS,
        Some(
            "The type of the Placeholder singleton.\n\nUsed as a placeholder for partial arguments.",
        ),
    )?;
    let placeholder_class = registered(vm, &PLACEHOLDER_TYPE);
    let placeholder = instance::new(&mut vm.rt, placeholder_class)?;
    vm.set_state(&PLACEHOLDER, placeholder);
    crate::module::add(vm, module, "Placeholder", placeholder)?;
    let placeholder_type = registered(vm, &PLACEHOLDER_TYPE).value(&vm.rt);
    crate::module::add(vm, module, "_PlaceholderType", placeholder_type)?;
    let marker_class = vm.rt.ty(BuiltinType::Object);
    let marker = instance::new(&mut vm.rt, marker_class)?;
    vm.set_state(&KEYWORD_MARK, marker);
    let key_class = install_type(
        vm,
        &KEY_WRAPPER_TYPE,
        "KeyWrapper",
        instance::layout(2),
        TypeFlags::NONE,
        KEY_METHODS,
        None,
    )?;
    install_member(
        &mut vm.rt,
        key_class,
        "obj",
        1,
        descr::MemberAccess::ReadWrite,
        Some("Value wrapped by a key function."),
    )?;
    partial::install(vm, module)?;
    lru::install(vm, module)?;
    for method in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(module)
}

fn registered(vm: &VmThread, key: &'static TypeKey) -> Gc<Type> {
    vm.registered_type(key).expect("_functools initialized")
}
fn native_type(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native functools entry points run only inside VmThread runtimes.
    registered(unsafe { VmThread::from_rt(rt) }, key)
}
fn state(rt: &mut Rt, key: &'static StateKey) -> Value {
    // SAFETY: native functools entry points run only inside VmThread runtimes.
    unsafe { VmThread::from_rt(rt) }.state(key)
}
fn install_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    layout: InstanceLayout,
    flags: TypeFlags,
    methods: &'static [MethodDef],
    doc: Option<&'static str>,
) -> PyResult<Gc<Type>> {
    let class = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name,
            module: "functools",
            doc,
            layout,
            flags,
            methods,
        },
        &[],
    )?;
    vm.register_type(key, class);
    Ok(class)
}
fn install_member(
    rt: &mut Rt,
    class: Gc<Type>,
    name: &'static str,
    index: u16,
    access: descr::MemberAccess,
    doc: Option<&'static str>,
) -> PyResult<()> {
    let name = intern::intern_static(rt, name)?;
    let doc = match doc {
        Some(doc) => string::from_str(rt, doc)?,
        None => Value::NONE,
    };
    let member = descr::new_native_member(rt, class, name, index, access, doc)?;
    let namespace = Gc::<dict::Dict>::exact(class.dict.get()).expect("type namespace");
    dict::setitem(rt, namespace, name, member)
}
fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("functools instance").get(index)
}
fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("functools instance")
        .set(rt, index, value);
}
fn new_instance(rt: &mut Rt, class: Value) -> PyResult<Value> {
    instance::new(rt, Gc::<Type>::downcast(class).expect("__new__ class"))
}
fn callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(Slot::Call).is_some()
}
fn keyword_count(names: Value) -> usize {
    Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len)
}
fn keyword(names: Value, index: usize) -> Value {
    tuple::item(
        Gc::<tuple::Tuple>::downcast(names).expect("keyword names"),
        index,
    )
}
fn named(value: Value, name: &str) -> bool {
    crate::module::name_is(value, name)
}
fn text(value: Value) -> String {
    Gc::<string::Str>::downcast(value)
        .expect("Python string")
        .to_string()
}
fn with_values<T>(
    rt: &mut Rt,
    count: usize,
    body: impl FnOnce(&mut Rt, &mut [Value]) -> PyResult<T>,
) -> PyResult<T> {
    let mut local = [Value::NONE; 16];
    let mut heap;
    let values = if count <= local.len() {
        &mut local[..count]
    } else {
        heap = vec![Value::NONE; count];
        &mut heap[..]
    };
    let mut roots = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: fixed-length storage and the root record live until unlinked below.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = body(rt, values);
    // SAFETY: linked above, with every fallible path returning through here.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}
fn parse<const N: usize>(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    positional_only: usize,
    required: usize,
) -> PyResult<[Value; N]> {
    let count = keyword_count(names);
    let positional = args.len() - count;
    if args.len() > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes at most {N} {}argument{} ({} given)",
                if positional == 0 { "keyword " } else { "" },
                if N == 1 { "" } else { "s" },
                args.len()
            ),
        ));
    }
    if positional < positional_only {
        return Err(rt.raise(Exc::TypeError, format!("{function}() takes at least {positional_only} positional arguments ({positional} given)")));
    }
    let mut result = [Value::MISSING; N];
    result[..positional].copy_from_slice(&args[..positional]);
    // PyArg parsers diagnose missing required arguments before unknown keywords.
    #[expect(
        clippy::needless_range_loop,
        reason = "preserve indexed bounds checks and short-circuit evaluation order"
    )]
    for i in positional..required {
        if !(0..count).any(|k| named(keyword(names, k), parameters[i])) {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{function}() missing required argument '{}' (pos {})",
                    parameters[i],
                    i + 1
                ),
            ));
        }
    }
    for k in 0..count {
        let name = keyword(names, k);
        let Some(index) = parameters.iter().enumerate().find_map(|(i, parameter)| {
            (i >= positional_only && named(name, parameter)).then_some(i)
        }) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{function}() got an unexpected keyword argument '{}'",
                    text(name)
                ),
            ));
        };
        if !result[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {function}() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        result[index] = args[positional + k];
    }
    Ok(result)
}
fn bind_descriptor(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if args[0].is_none() {
        Ok(this)
    } else {
        descr::new_bound_method(rt, this, args[0])
    }
}
fn generic_getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    if let Some(value) = attrs::generic_getattr(rt, this, name)? {
        Ok(value)
    } else {
        let message = format!(
            "'{}' object has no attribute '{}'",
            rt.type_name(this),
            text(name)
        );
        Err(attrs::attribute_error(rt, this, name, message))
    }
}
fn generic_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    attrs::generic_setattr(rt, this, args[0], Some(args[1]))?;
    Ok(Value::NONE)
}
fn generic_delattr(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    attrs::generic_setattr(rt, this, name, None)?;
    Ok(Value::NONE)
}
fn namespace_get(rt: &mut Rt, this: Value) -> PyResult<Value> {
    attrs::dict_get(rt, this)
}
fn namespace_set(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    if value.is_none() {
        return Err(rt.raise(Exc::TypeError, "cannot delete __dict__"));
    }
    attrs::dict_set(rt, this, value)
}
fn placeholder_new(rt: &mut Rt, _: Value, args: &[Value], _: Value) -> PyResult<Value> {
    if !args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "PlaceholderType takes no arguments"));
    }
    Ok(state(rt, &PLACEHOLDER))
}
fn placeholder_repr(rt: &mut Rt, _: Value) -> PyResult<Value> {
    string::from_str(rt, "Placeholder")
}
fn reduce(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [function, source, initial] = parse(
        rt,
        "reduce",
        args,
        names,
        ["function", "iterable", "initial"],
        2,
        2,
    )?;
    let iterator = match objects::container::iter(rt, source) {
        Err(_) if rt.catch(Exc::TypeError) => {
            return Err(rt.raise(Exc::TypeError, "reduce() arg 2 must support iteration"));
        }
        result => result?,
    };
    let mut result = initial;
    while let Some(item) = objects::container::next(rt, iterator)? {
        result = if result.is_missing() {
            item
        } else {
            rt.call(function, &[result, item])?
        };
    }
    if result.is_missing() {
        Err(rt.raise(
            Exc::TypeError,
            "reduce() of empty iterable with no initial value",
        ))
    } else {
        Ok(result)
    }
}
fn cmp_to_key(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [compare] = parse(rt, "cmp_to_key", args, names, ["mycmp"], 0, 1)?;
    let class = native_type(rt, &KEY_WRAPPER_TYPE);
    let result = instance::new(rt, class)?;
    set(rt, result, 0, compare);
    Ok(result)
}
fn key_call(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [object] = parse(rt, "K", args, names, ["obj"], 0, 1)?;
    let class = rt.type_of(this);
    let result = instance::new(rt, class)?;
    set(rt, result, 0, field(rt, this, 0));
    set(rt, result, 1, object);
    Ok(result)
}
fn key_signature(rt: &mut Rt, _: Value) -> PyResult<Value> {
    string::from_str(rt, "(obj)")
}
fn key_compare(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if rt.type_of(this) != rt.type_of(other) {
        return Err(rt.raise(Exc::TypeError, "other argument must be K instance"));
    }
    let left = field(rt, this, 1);
    let right = field(rt, other, 1);
    if left.is_unbound() || right.is_unbound() {
        return Err(rt.raise(Exc::AttributeError, "object"));
    }
    let result = rt.call(field(rt, this, 0), &[left, right])?;
    compare::rich_compare(rt, result, Value::int(0).expect("zero"), op)
}
fn key_lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    key_compare(rt, this, other, RichOp::Lt)
}
fn key_le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    key_compare(rt, this, other, RichOp::Le)
}
fn key_eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    key_compare(rt, this, other, RichOp::Eq)
}
fn key_ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    key_compare(rt, this, other, RichOp::Ne)
}
fn key_gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    key_compare(rt, this, other, RichOp::Gt)
}
fn key_ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    key_compare(rt, this, other, RichOp::Ge)
}

static PLACEHOLDER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(placeholder_new)).with_doc("__new__($type, *args, **kwargs)\n--\n\nCreate and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(placeholder_repr)).with_doc("__repr__($self, /)\n--\n\nReturn repr(self)."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(placeholder_repr)),
];
static KEY_METHODS: &[MethodDef] = &[
    MethodDef::method("__call__", NativeFn::Keywords(key_call))
        .with_doc("__call__($self, /, *args, **kwargs)\n--\n\nCall self as a function."),
    MethodDef::method("__getattribute__", NativeFn::OneArg(generic_getattribute))
        .with_doc("__getattribute__($self, name, /)\n--\n\nReturn getattr(self, name)."),
    MethodDef::getter("__text_signature__", key_signature),
    MethodDef::method("__lt__", NativeFn::OneArg(key_lt))
        .with_doc("__lt__($self, value, /)\n--\n\nReturn self<value."),
    MethodDef::method("__le__", NativeFn::OneArg(key_le))
        .with_doc("__le__($self, value, /)\n--\n\nReturn self<=value."),
    MethodDef::method("__eq__", NativeFn::OneArg(key_eq))
        .with_doc("__eq__($self, value, /)\n--\n\nReturn self==value."),
    MethodDef::method("__ne__", NativeFn::OneArg(key_ne))
        .with_doc("__ne__($self, value, /)\n--\n\nReturn self!=value."),
    MethodDef::method("__gt__", NativeFn::OneArg(key_gt))
        .with_doc("__gt__($self, value, /)\n--\n\nReturn self>value."),
    MethodDef::method("__ge__", NativeFn::OneArg(key_ge))
        .with_doc("__ge__($self, value, /)\n--\n\nReturn self>=value."),
    MethodDef::none("__hash__"),
];
static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("reduce", NativeFn::Keywords(reduce)).with_doc("reduce($module, function, iterable, /,\n       initial=functools._initial_missing)\n--\n\nApply a function of two arguments cumulatively to the items of an iterable, from left to right.\n\nThis effectively reduces the iterable to a single value.  If initial is\npresent, it is placed before the items of the iterable in the\ncalculation, and serves as a default when the iterable is empty.\n\nFor example, reduce(lambda x, y: x+y, [1, 2, 3, 4, 5])\ncalculates ((((1 + 2) + 3) + 4) + 5)."),
    MethodDef::method("cmp_to_key", NativeFn::Keywords(cmp_to_key)).with_doc("cmp_to_key($module, /, mycmp)\n--\n\nConvert a cmp= function into a key= function.\n\n  mycmp\n    Function that compares two objects."),
];

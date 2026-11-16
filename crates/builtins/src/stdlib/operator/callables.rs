use super::*;
use objects::typeops::StaticTypeSpec;
use objects::{
    BuiltinType, Slot, Type, TypeFlags, attribute, call, descr, dict, instance, intern, repr,
    typeops,
};
use vm::TypeKey;

/// Per-interpreter identity of `operator.attrgetter`.
pub static ATTRGETTER_TYPE: TypeKey = TypeKey::new("operator.attrgetter");
/// Per-interpreter identity of `operator.itemgetter`.
pub static ITEMGETTER_TYPE: TypeKey = TypeKey::new("operator.itemgetter");
/// Per-interpreter identity of `operator.methodcaller`.
pub static METHODCALLER_TYPE: TypeKey = TypeKey::new("operator.methodcaller");

// Getters: constructor arguments, then compiled attribute paths (attrgetter only).
// Methodcaller: method name, positional/keyword values, keyword names, positional count.
const ARGUMENTS: usize = 0;
const PATHS: usize = 1;
const METHOD_NAME: usize = 0;
const METHOD_VALUES: usize = 1;
const METHOD_KEYWORDS: usize = 2;
const METHOD_POSITIONALS: usize = 3;

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this)
        .expect("operator callable fields")
        .get(index)
}
fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("operator callable fields")
        .set(rt, index, value);
}
fn tuple_value(value: Value) -> Gc<tuple::Tuple> {
    Gc::<tuple::Tuple>::downcast(value).expect("operator callable tuple")
}
fn construct(rt: &mut Rt, class: Value) -> PyResult<Value> {
    instance::new(
        rt,
        Gc::<Type>::downcast(class).expect("__new__ validates class"),
    )
}
fn initialize(rt: &Rt, result: Gc<tuple::Tuple>, index: usize, value: Value) {
    // SAFETY: every caller owns a fresh construction-private tuple. No Python
    // callback receives the tuple until its final element has been initialized.
    unsafe { tuple::set_initial_item(rt, result, index, value) };
}

fn getter_arguments(rt: &mut Rt, name: &str, args: &[Value], names: Value) -> PyResult<()> {
    no_keywords(rt, name, names)?;
    if args.is_empty() {
        return Err(rt.raise(Exc::TypeError, format!("{name} expected 1 argument, got 0")));
    }
    Ok(())
}

fn attrgetter_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    getter_arguments(rt, "attrgetter", args, names)?;
    let normalized = tuple::new_uninitialized(rt, args.len())?;
    let paths = tuple::new_uninitialized(rt, args.len())?;
    for (i, &argument) in args.iter().enumerate() {
        let Some(text) = Gc::<string::Str>::downcast(argument) else {
            return Err(rt.raise(Exc::TypeError, "attribute name must be a string"));
        };
        let dots = string::code_points(text)
            .filter(|&point| point == u32::from(b'.'))
            .count();
        if dots == 0 {
            // CPython's internal interner leaves str subclasses alone. In
            // particular their overridden repr survives in repr and reduce.
            let name = if rt.is_exact(argument, BuiltinType::Str) {
                intern::intern(rt, text)?
            } else {
                argument
            };
            initialize(rt, normalized, i, name);
            initialize(rt, paths, i, name);
            continue;
        }
        let path = tuple::new_uninitialized(rt, dots + 1)?;
        let mut start = 0;
        let mut component = 0;
        for end in 0..string::len(text) {
            if string::code_point_at(text, end) == u32::from(b'.') {
                let name = string::substring(rt, text, start, end)?;
                let name = intern::intern(rt, Gc::downcast(name).expect("substring"))?;
                initialize(rt, path, component, name);
                start = end + 1;
                component += 1;
            }
        }
        let name = string::substring(rt, text, start, string::len(text))?;
        let name = intern::intern(rt, Gc::downcast(name).expect("substring"))?;
        initialize(rt, path, component, name);
        let normalized_name = string::substring(rt, text, 0, string::len(text))?;
        initialize(rt, normalized, i, normalized_name);
        initialize(rt, paths, i, path.value(rt));
    }
    let result = construct(rt, class)?;
    set(rt, result, ARGUMENTS, normalized.value(rt));
    set(rt, result, PATHS, paths.value(rt));
    let entry = int::from_i128(rt, attrgetter_call as *const () as usize as i128)?;
    set(rt, result, 2, entry);
    Ok(result)
}
fn itemgetter_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    getter_arguments(rt, "itemgetter", args, names)?;
    let arguments = tuple::from_slice(rt, args)?;
    let result = construct(rt, class)?;
    set(rt, result, ARGUMENTS, arguments);
    let entry = int::from_i128(rt, itemgetter_call as *const () as usize as i128)?;
    set(rt, result, 1, entry);
    Ok(result)
}
fn methodcaller_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let positional = args.len() - keyword_count(names);
    if positional == 0 {
        return Err(rt.raise(
            Exc::TypeError,
            "methodcaller needs at least one argument, the method name",
        ));
    }
    let Some(name) = Gc::<string::Str>::downcast(args[0]) else {
        return Err(rt.raise(Exc::TypeError, "method name must be a string"));
    };
    let name = if rt.is_exact(args[0], BuiltinType::Str) {
        intern::intern(rt, name)?
    } else {
        args[0]
    };
    let values = tuple::from_slice(rt, &args[1..])?;
    let positionals = int::from_i128(rt, (positional - 1) as i128)?;
    let result = construct(rt, class)?;
    set(rt, result, METHOD_NAME, name);
    set(rt, result, METHOD_VALUES, values);
    set(rt, result, METHOD_KEYWORDS, names);
    set(rt, result, METHOD_POSITIONALS, positionals);
    let address = if args.len() < 8 {
        methodcaller_call as *const () as usize
    } else {
        0
    };
    let entry = int::from_i128(rt, address as i128)?;
    set(rt, result, 4, entry);
    Ok(result)
}

fn operand(rt: &mut Rt, name: &str, args: &[Value], names: Value) -> PyResult<Value> {
    no_keywords(rt, name, names)?;
    arity(rt, name, args.len(), 1, 1)?;
    Ok(args[0])
}
fn dotted_getattr(rt: &mut Rt, mut object: Value, path: Value) -> PyResult<Value> {
    if let Some(path) = Gc::<tuple::Tuple>::downcast(path) {
        for i in 0..tuple::len(path) {
            object = attribute::getattr(rt, object, tuple::item(path, i))?;
        }
        Ok(object)
    } else {
        attribute::getattr(rt, object, path)
    }
}
fn attrgetter_call(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let object = operand(rt, "attrgetter", args, names)?;
    let paths = tuple_value(field(rt, this, PATHS));
    if tuple::len(paths) == 1 {
        return dotted_getattr(rt, object, tuple::item(paths, 0));
    }
    let result = tuple::new_uninitialized(rt, tuple::len(paths))?;
    for i in 0..tuple::len(paths) {
        let value = dotted_getattr(rt, object, tuple::item(paths, i))?;
        initialize(rt, result, i, value);
    }
    Ok(result.value(rt))
}
fn itemgetter_call(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let object = operand(rt, "itemgetter", args, names)?;
    let items = tuple_value(field(rt, this, ARGUMENTS));
    if tuple::len(items) == 1 {
        return container::getitem(rt, object, tuple::item(items, 0));
    }
    let result = tuple::new_uninitialized(rt, tuple::len(items))?;
    for i in 0..tuple::len(items) {
        let value = container::getitem(rt, object, tuple::item(items, i))?;
        initialize(rt, result, i, value);
    }
    Ok(result.value(rt))
}
fn methodcaller_call(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let values = tuple_value(field(rt, this, METHOD_VALUES));
    // CPython has vectorcall only below eight stored arguments. Its vectorcall
    // checks arity before keywords, whereas the large-argument call slot does
    // those checks in the opposite order.
    if tuple::len(values) + 1 < 8 {
        arity(rt, "methodcaller", args.len() - keyword_count(names), 1, 1)?;
    }
    let object = operand(rt, "methodcaller", args, names)?;
    let name = field(rt, this, METHOD_NAME);
    let method = attribute::getattr(rt, object, name)?;
    let names = field(rt, this, METHOD_KEYWORDS);
    rt.call_kw(method, tuple::as_slice(&values), names)
}

fn append_text(points: &mut Vec<u32>, text: &str) {
    points.extend(text.chars().map(u32::from));
}
fn append_repr(rt: &mut Rt, points: &mut Vec<u32>, value: Value) -> PyResult<()> {
    let representation = repr::repr(rt, value)?;
    points.extend(string::code_points(
        Gc::downcast(representation).expect("repr string"),
    ));
    Ok(())
}
fn recursive_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let recursive = format!("{}(...)", rt.type_name(this));
    string::from_str(rt, &recursive)
}
fn getter_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = rt.repr_guard(this, |rt| {
        let args = tuple_value(field(rt, this, ARGUMENTS));
        let mut points = Vec::new();
        append_text(&mut points, &rt.type_name(this).to_string());
        if tuple::len(args) == 1 {
            points.push(u32::from(b'('));
            append_repr(rt, &mut points, tuple::item(args, 0))?;
            points.push(u32::from(b')'));
        } else {
            let arguments = args.value(rt);
            append_repr(rt, &mut points, arguments)?;
        }
        string::from_code_points(rt, &points)
    })?;
    match result {
        Some(value) => Ok(value),
        None => recursive_repr(rt, this),
    }
}
fn methodcaller_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = rt.repr_guard(this, |rt| {
        let values = tuple_value(field(rt, this, METHOD_VALUES));
        let positional = int::to_i64(field(rt, this, METHOD_POSITIONALS))
            .expect("stored argument count") as usize;
        let names = field(rt, this, METHOD_KEYWORDS);
        let mut arguments = Vec::new();
        // Evaluate argument reprs before the method-name repr, as CPython does.
        for i in 0..tuple::len(values) {
            if i != 0 {
                append_text(&mut arguments, ", ");
            }
            if i >= positional {
                let name = tuple::item(tuple_value(names), i - positional);
                arguments.extend(string::code_points(
                    Gc::downcast(name).expect("keyword name"),
                ));
                arguments.push(u32::from(b'='));
            }
            append_repr(rt, &mut arguments, tuple::item(values, i))?;
        }
        let mut points = Vec::new();
        append_text(&mut points, &rt.type_name(this).to_string());
        points.push(u32::from(b'('));
        let name = field(rt, this, METHOD_NAME);
        append_repr(rt, &mut points, name)?;
        if tuple::len(values) != 0 {
            append_text(&mut points, ", ");
            points.extend(arguments);
        }
        points.push(u32::from(b')'));
        string::from_code_points(rt, &points)
    })?;
    match result {
        Some(value) => Ok(value),
        None => recursive_repr(rt, this),
    }
}
fn getter_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let arguments = field(rt, this, ARGUMENTS);
    tuple::from_slice(rt, &[class, arguments])
}
fn methodcaller_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let name = field(rt, this, METHOD_NAME);
    let values = tuple_value(field(rt, this, METHOD_VALUES));
    let names = field(rt, this, METHOD_KEYWORDS);
    let positional =
        int::to_i64(field(rt, this, METHOD_POSITIONALS)).expect("stored argument count") as usize;
    if keyword_count(names) == 0 {
        let args = tuple::new_uninitialized(rt, positional + 1)?;
        initialize(rt, args, 0, name);
        for i in 0..positional {
            initialize(rt, args, i + 1, tuple::item(values, i));
        }
        let arguments = args.value(rt);
        return tuple::from_slice(rt, &[class, arguments]);
    }
    // Import the public module each time, honoring replacement of functools.partial.
    let module = rt.import_module("functools")?;
    let partial_name = intern::intern_static(rt, "partial")?;
    let partial = attribute::getattr(rt, module, partial_name)?;
    let args = tuple::new_uninitialized(rt, keyword_count(names) + 2)?;
    initialize(rt, args, 0, class);
    initialize(rt, args, 1, name);
    for i in 0..keyword_count(names) {
        initialize(rt, args, i + 2, tuple::item(values, positional + i));
    }
    let constructor = rt.call_kw(partial, tuple::as_slice(&args), names)?;
    let positionals = tuple::from_slice(rt, &tuple::as_slice(&values)[..positional])?;
    tuple::from_slice(rt, &[constructor, positionals])
}
fn signature(rt: &mut Rt, _: Value) -> PyResult<Value> {
    string::from_str(rt, "(obj, /)")
}
fn getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let method = rt
        .ty(BuiltinType::Object)
        .slot(Slot::GetAttribute)
        .expect("object.__getattribute__");
    call::call_method_value(rt, method, this, &[name], Value::NONE)
}

static ATTRGETTER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(attrgetter_new)),
    MethodDef::method("__call__", NativeFn::Keywords(attrgetter_call))
        .with_doc("Call self as a function."),
    MethodDef::method("__repr__", NativeFn::NoArgs(getter_repr)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(getter_reduce))
        .with_doc("Return state information for pickling"),
    MethodDef::method("__getattribute__", NativeFn::OneArg(getattribute)),
    MethodDef::getter("__text_signature__", signature),
];
static ITEMGETTER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(itemgetter_new)),
    MethodDef::method("__call__", NativeFn::Keywords(itemgetter_call))
        .with_doc("Call self as a function."),
    MethodDef::method("__repr__", NativeFn::NoArgs(getter_repr)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(getter_reduce))
        .with_doc("Return state information for pickling"),
    MethodDef::method("__getattribute__", NativeFn::OneArg(getattribute)),
    MethodDef::getter("__text_signature__", signature),
];
static METHODCALLER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(methodcaller_new)),
    MethodDef::method("__call__", NativeFn::Keywords(methodcaller_call))
        .with_doc("Call self as a function."),
    MethodDef::method("__repr__", NativeFn::NoArgs(methodcaller_repr)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(methodcaller_reduce))
        .with_doc("Return state information for pickling"),
    MethodDef::method("__getattribute__", NativeFn::OneArg(getattribute)),
    MethodDef::getter("__text_signature__", signature),
];

/// Creates and registers the module's three immutable callable types.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for (key, name, fields, methods, doc) in [
        (
            &ATTRGETTER_TYPE,
            "attrgetter",
            3,
            ATTRGETTER_METHODS,
            "attrgetter(attr, /, *attrs)\n--\n\nReturn a callable object that fetches the given attribute(s) from its operand.\nAfter f = attrgetter('name'), the call f(r) returns r.name.\nAfter g = attrgetter('name', 'date'), the call g(r) returns (r.name, r.date).\nAfter h = attrgetter('name.first', 'name.last'), the call h(r) returns\n(r.name.first, r.name.last).",
        ),
        (
            &ITEMGETTER_TYPE,
            "itemgetter",
            2,
            ITEMGETTER_METHODS,
            "itemgetter(item, /, *items)\n--\n\nReturn a callable object that fetches the given item(s) from its operand.\nAfter f = itemgetter(2), the call f(r) returns r[2].\nAfter g = itemgetter(2, 5, 3), the call g(r) returns (r[2], r[5], r[3])",
        ),
        (
            &METHODCALLER_TYPE,
            "methodcaller",
            5,
            METHODCALLER_METHODS,
            "methodcaller(name, /, *args, **kwargs)\n--\n\nReturn a callable object that calls the given method on its operand.\nAfter f = methodcaller('name'), the call f(r) returns r.name().\nAfter g = methodcaller('name', 'date', foo=1), the call g(r) returns\nr.name('date', foo=1).",
        ),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "operator",
                doc: Some(doc),
                layout: instance::layout(fields),
                flags: TypeFlags::IMMUTABLE,
                methods,
            },
            &[],
        )?;
        vm.register_type(key, ty);
        // The address member is a real readonly member_descriptor, matching
        // CPython's descriptor kind and its \"readonly attribute\" setter error.
        let member_name = intern::intern_static(&mut vm.rt, "__vectorcalloffset__")?;
        let member = descr::new_native_member(
            &mut vm.rt,
            ty,
            member_name,
            fields - 1,
            descr::MemberAccess::ReadOnly,
            Value::NONE,
        )?;
        let namespace = Gc::<dict::Dict>::downcast(ty.dict.get()).expect("type namespace");
        dict::setitem(&mut vm.rt, namespace, member_name, member)?;
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
    }
    Ok(())
}

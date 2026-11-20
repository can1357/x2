//! Native partial application; the unchanged Python partialmethod uses this type.
//!
//! CPython's `__vectorcalloffset__` C-ABI detail is intentionally not exposed:
//! this runtime dispatches native calls through rooted argument slices.

use super::*;

const FUNC: usize = 0;
const ARGS: usize = 1;
const KEYWORDS: usize = 2;
const PLACEHOLDERS: usize = 3;
const DICT: usize = 4;

/// Installs the partial type and its native data members.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let layout = InstanceLayout {
        dict_field: DICT as u16,
        ..instance::layout(5)
    };
    let class = install_type(
        vm,
        &PARTIAL_TYPE,
        "partial",
        layout,
        TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
        METHODS,
        Some(
            "partial(func, /, *args, **keywords)\n--\n\nCreate a new function with partial application of the given arguments\nand keywords.",
        ),
    )?;
    for (name, index, doc) in [
        (
            "func",
            FUNC,
            Some("function object to use in future partial calls"),
        ),
        (
            "args",
            ARGS,
            Some("tuple of arguments to future partial calls"),
        ),
        (
            "keywords",
            KEYWORDS,
            Some("dictionary of keyword arguments to future partial calls"),
        ),
    ] {
        install_member(
            &mut vm.rt,
            class,
            name,
            index as u16,
            descr::MemberAccess::ReadOnly,
            doc,
        )?;
    }
    let value = class.value(&vm.rt);
    crate::module::add(vm, module, "partial", value)
}

fn placeholder_count(args: Gc<tuple::Tuple>, placeholder: Value) -> usize {
    tuple::as_slice(&args)
        .iter()
        .filter(|&&value| value == placeholder)
        .count()
}
fn store(
    rt: &mut Rt,
    this: Value,
    function: Value,
    args: Value,
    keywords: Value,
    namespace: Value,
    count: usize,
) -> PyResult<()> {
    let count = int::from_i128(rt, count as i128)?;
    set(rt, this, FUNC, function);
    set(rt, this, ARGS, args);
    set(rt, this, KEYWORDS, keywords);
    set(rt, this, PLACEHOLDERS, count);
    set(rt, this, DICT, namespace);
    Ok(())
}
fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    if positional == 0 {
        return Err(rt.raise(Exc::TypeError, "type 'partial' takes at least one argument"));
    }
    let mut function = args[0];
    if !callable(rt, function) {
        return Err(rt.raise(Exc::TypeError, "the first argument must be callable"));
    }
    let placeholder = state(rt, &PLACEHOLDER);
    let incoming = &args[1..positional];
    if incoming.last() == Some(&placeholder) {
        return Err(rt.raise(Exc::TypeError, "trailing Placeholders are not allowed"));
    }
    if args[positional..].contains(&placeholder) {
        return Err(rt.raise(
            Exc::TypeError,
            "Placeholder cannot be passed as a keyword argument",
        ));
    }
    let base_class = native_type(rt, &PARTIAL_TYPE);
    let flatten = mro::is_subtype(rt.type_of(function), base_class)
        && attrs::existing_dict(rt, function).is_none();
    let (bound, kw) = if flatten {
        let bound = field(rt, function, ARGS);
        let kw = field(rt, function, KEYWORDS);
        function = field(rt, function, FUNC);
        (
            Some(Gc::<tuple::Tuple>::downcast(bound).expect("partial args")),
            Some(kw),
        )
    } else {
        (None, None)
    };
    let bound_len = bound.map_or(0, tuple::len);
    let count = bound.map_or(0, |bound| placeholder_count(bound, placeholder));
    let length = bound_len + incoming.len().saturating_sub(count);
    let merged = if incoming.is_empty() {
        bound.map_or_else(|| rt.shared().consts.empty_tuple, |bound| bound.value(rt))
    } else if bound.is_none() {
        tuple::from_slice(rt, incoming)?
    } else {
        rooted(rt, length, |rt, values| {
            let mut consumed = 0;
            for (index, output) in values.cells()[..bound_len].iter().enumerate() {
                let value = tuple::item(bound.expect("bound partial"), index);
                output.set(if value == placeholder && consumed < incoming.len() {
                    let value = incoming[consumed];
                    consumed += 1;
                    value
                } else {
                    value
                });
            }
            values.copy_from_slice(bound_len, &incoming[consumed..]);
            tuple::from_slice(rt, values)
        })?
    };
    let kw = match kw {
        Some(kw) => dict::copy(
            rt,
            Gc::<dict::Dict>::downcast(kw).expect("partial keywords"),
        )?,
        None => dict::new(rt)?,
    };
    let mapping = Gc::<dict::Dict>::exact(kw).expect("keyword dict");
    for index in 0..keywords {
        dict::setitem(rt, mapping, keyword(names, index), args[positional + index])?;
    }
    let this = new_instance(rt, class)?;
    let count = placeholder_count(
        Gc::<tuple::Tuple>::downcast(merged).expect("merged args"),
        placeholder,
    );
    store(rt, this, function, merged, kw, Value::UNBOUND, count)?;
    Ok(this)
}
fn invoke(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    let count = int::to_i64(field(rt, this, PLACEHOLDERS)).expect("placeholder count") as usize;
    if positional < count {
        return Err(rt.raise(Exc::TypeError, format!("missing positional arguments in 'partial' call; expected at least {count}, got {positional}")));
    }
    let stored_kw =
        Gc::<dict::Dict>::downcast(field(rt, this, KEYWORDS)).expect("partial keywords");
    if dict::len(stored_kw) == 0 {
        return call_merged(rt, this, args, names, count);
    }
    let merged = dict::copy(rt, stored_kw)?;
    let merged_dict = Gc::<dict::Dict>::exact(merged).expect("merged keywords");
    for index in 0..keywords {
        dict::setitem(
            rt,
            merged_dict,
            keyword(names, index),
            args[positional + index],
        )?;
    }
    let kwcount = dict::len(merged_dict);
    rooted(rt, positional + kwcount * 2, |rt, values| {
        values.copy_from_slice(0, &args[..positional]);
        let mut cursor = 0;
        let mut index = 0;
        while let Some((key, value)) = dict::next_item(merged_dict, &mut cursor) {
            if Gc::<string::Str>::downcast(key).is_none() {
                return Err(rt.raise(Exc::TypeError, "keywords must be strings"));
            }
            values.set(positional + index, value);
            values.set(positional + kwcount + index, key);
            index += 1;
        }
        let names = tuple::from_slice(rt, &values[positional + kwcount..])?;
        call_merged(rt, this, &values[..positional + kwcount], names, count)
    })
}
fn call_merged(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
    count: usize,
) -> PyResult<Value> {
    let stored = Gc::<tuple::Tuple>::downcast(field(rt, this, ARGS)).expect("partial args");
    let function = field(rt, this, FUNC);
    if tuple::len(stored) == 0 {
        return rt.call_kw(function, args, names);
    }
    let placeholder = state(rt, &PLACEHOLDER);
    let bound_len = tuple::len(stored);
    rooted(rt, bound_len + args.len() - count, |rt, values| {
        let mut consumed = 0;
        for (index, output) in values.cells()[..bound_len].iter().enumerate() {
            let value = tuple::item(stored, index);
            output.set(if count != 0 && value == placeholder {
                let value = args[consumed];
                consumed += 1;
                value
            } else {
                value
            });
        }
        values.copy_from_slice(bound_len, &args[consumed..]);
        rt.call_kw(function, values, names)
    })
}
fn append_text(output: &mut Vec<u32>, value: Value) {
    output.extend(string::code_points(
        Gc::<string::Str>::downcast(value).expect("text"),
    ));
}
fn append_repr(rt: &mut Rt, output: &mut Vec<u32>, value: Value) -> PyResult<()> {
    append_text(output, repr::repr(rt, value)?);
    Ok(())
}
fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = rt.repr_guard(this, |rt| {
        // Snapshot the three references: repr callbacks may replace partial state.
        let function = field(rt, this, FUNC);
        let args = Gc::<tuple::Tuple>::downcast(field(rt, this, ARGS)).expect("partial args");
        let keywords =
            Gc::<dict::Dict>::downcast(field(rt, this, KEYWORDS)).expect("partial keywords");
        let mut suffix = Vec::new();
        for index in 0..tuple::len(args) {
            suffix.extend([44, 32]);
            append_repr(rt, &mut suffix, tuple::item(args, index))?;
        }
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(keywords, &mut cursor) {
            suffix.extend([44, 32]);
            append_text(&mut suffix, repr::to_str(rt, key)?);
            suffix.push(61);
            append_repr(rt, &mut suffix, value)?;
        }
        // PyType_GetModuleName/PyType_GetQualName bypass metaclass attribute hooks.
        let class = rt.type_of(this);
        let module_name = rt.name(objects::Name::Module);
        let namespace = Gc::<dict::Dict>::exact(class.dict.get()).expect("type namespace");
        let module = dict::lookup(rt, namespace, module_name)?.expect("type module");
        let name = class.qualname.get();
        let mut output = Vec::new();
        append_text(&mut output, repr::to_str(rt, module)?);
        output.push(46);
        append_text(&mut output, repr::to_str(rt, name)?);
        output.push(40);
        append_repr(rt, &mut output, function)?;
        output.extend(suffix);
        output.push(41);
        string::from_code_points(rt, &output)
    })?;
    match result {
        Some(value) => Ok(value),
        None => string::from_str(rt, "..."),
    }
}
fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let function = field(rt, this, FUNC);
    let args = tuple::from_slice(rt, &[function])?;
    let namespace = field(rt, this, DICT);
    let state_items = [
        function,
        field(rt, this, ARGS),
        field(rt, this, KEYWORDS),
        if namespace.is_unbound() {
            Value::NONE
        } else {
            namespace
        },
    ];
    let state = tuple::from_slice(rt, &state_items)?;
    let class = rt.type_of(this).value(rt);
    tuple::from_slice(rt, &[class, args, state])
}
fn setstate(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let Some(items) = Gc::<tuple::Tuple>::downcast(value).filter(|items| tuple::len(*items) == 4)
    else {
        return Err(rt.raise(Exc::TypeError, "invalid partial state"));
    };
    let function = tuple::item(items, 0);
    let args = tuple::item(items, 1);
    let kw = tuple::item(items, 2);
    let namespace = tuple::item(items, 3);
    if !callable(rt, function)
        || Gc::<tuple::Tuple>::downcast(args).is_none()
        || (!kw.is_none() && Gc::<dict::Dict>::downcast(kw).is_none())
        || (!namespace.is_none() && Gc::<dict::Dict>::downcast(namespace).is_none())
    {
        return Err(rt.raise(Exc::TypeError, "invalid partial state"));
    }
    let placeholder = state(rt, &PLACEHOLDER);
    let stored = Gc::<tuple::Tuple>::downcast(args).expect("validated args");
    if tuple::len(stored) != 0 && tuple::item(stored, tuple::len(stored) - 1) == placeholder {
        return Err(rt.raise(Exc::TypeError, "trailing Placeholders are not allowed"));
    }
    let count = placeholder_count(stored, placeholder);
    let args = if rt.is_exact(args, BuiltinType::Tuple) {
        args
    } else {
        typeops::sequence_tuple(rt, args)?
    };
    let kw = if kw.is_none() {
        dict::new(rt)?
    } else if rt.is_exact(kw, BuiltinType::Dict) {
        kw
    } else {
        dict::copy(rt, Gc::<dict::Dict>::downcast(kw).expect("dict"))?
    };
    store(
        rt,
        this,
        function,
        args,
        kw,
        if namespace.is_none() {
            Value::UNBOUND
        } else {
            namespace
        },
        count,
    )?;
    Ok(Value::NONE)
}
fn class_getitem(rt: &mut Rt, class: Value, item: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, item)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)).with_doc("__new__($type, *args, **kwargs)\n--\n\nCreate and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__getattribute__", NativeFn::OneArg(generic_getattribute)).with_doc("__getattribute__($self, name, /)\n--\n\nReturn getattr(self, name)."),
    MethodDef::method("__setattr__", NativeFn::Positional { min: 2, max: 2, f: generic_setattr }).with_doc("__setattr__($self, name, value, /)\n--\n\nImplement setattr(self, name, value)."),
    MethodDef::method("__delattr__", NativeFn::OneArg(generic_delattr)).with_doc("__delattr__($self, name, /)\n--\n\nImplement delattr(self, name)."),
    MethodDef::method("__call__", NativeFn::Keywords(invoke)).with_doc("__call__($self, /, *args, **kwargs)\n--\n\nCall self as a function."),
    MethodDef::method("__get__", NativeFn::Positional { min: 1, max: 2, f: bind_descriptor }).with_doc("__get__($self, instance, owner=None, /)\n--\n\nReturn an attribute of instance, which is of type owner."),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)).with_doc("__repr__($self, /)\n--\n\nReturn repr(self)."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
    MethodDef::method("__setstate__", NativeFn::OneArg(setstate)),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem)).with_doc("partial is generic over the wrapped function's return type"),
    MethodDef::getset("__dict__", namespace_get, namespace_set),
];

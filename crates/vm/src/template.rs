//! PEP 750's immutable, identity-compared template and interpolation objects.

use core::fmt::Write as _;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, TypeFlags, instance, intern, repr,
};

use crate::{TypeKey, VmThread, scratch};

/// Registry identity for Template; the generics installer adds `__class_getitem__`.
pub static TEMPLATE_TYPE: TypeKey = TypeKey::new("string.templatelib.Template");
/// Registry identity for Interpolation; the generics installer adds `__class_getitem__`.
pub static INTERPOLATION_TYPE: TypeKey = TypeKey::new("string.templatelib.Interpolation");
static ITERATOR_TYPE: TypeKey = TypeKey::new("string.templatelib.TemplateIter");

const STRINGS: usize = 0;
const INTERPOLATIONS: usize = 1;
const ITER_TEMPLATE: usize = 0;
const ITER_INDEX: usize = 1;

static TEMPLATE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(template_new)),
    MethodDef::getset("strings", strings, readonly),
    MethodDef::getset("interpolations", interpolations, readonly),
    MethodDef::getter("values", values),
    MethodDef::method("__iter__", NativeFn::NoArgs(template_iter)),
    MethodDef::method("__add__", NativeFn::OneArg(template_add)),
    MethodDef::method("__repr__", NativeFn::NoArgs(template_repr)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(template_reduce)),
];
static INTERPOLATION_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(interpolation_new)),
    MethodDef::getset("value", value, readonly),
    MethodDef::getset("expression", expression, readonly),
    MethodDef::getset("conversion", conversion, readonly),
    MethodDef::getset("format_spec", format_spec, readonly),
    MethodDef::method("__repr__", NativeFn::NoArgs(interpolation_repr)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(interpolation_reduce)),
];
static ITER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(iter_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iter_next)),
];

fn registered_type(rt: &mut Rt, key: &'static TypeKey) -> Value {
    // SAFETY: native methods and construction entry points run only in a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.registered_type(key)
        .expect("template::install ran")
        .value(&vm.rt)
}

fn field(rt: &Rt, object: Value, index: usize) -> Value {
    rt.fields(object)
        .expect("templatelib instances have fixed fields")
        .get(index)
}

fn alloc(rt: &mut Rt, ty: Value, fields: &[Value]) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(ty).expect("templatelib types are installed");
    let object = instance::new(rt, ty)?;
    let target = rt
        .fields(object)
        .expect("templatelib instances have fields");
    for (index, &value) in fields.iter().enumerate() {
        target.set(rt, index, value);
    }
    Ok(object)
}

/// Creates an interpolation from compiler-validated source metadata without converting its value.
pub fn new_interpolation(
    rt: &mut Rt,
    value: Value,
    expression: Value,
    conversion: Value,
    format_spec: Value,
) -> PyResult<Value> {
    let ty = registered_type(rt, &INTERPOLATION_TYPE);
    alloc(rt, ty, &[value, expression, conversion, format_spec])
}

/// Creates a template from the compiler's canonical strings tuple and interpolation window.
pub fn new_template(rt: &mut Rt, strings: Value, interpolations: &[Value]) -> PyResult<Value> {
    let ty = registered_type(rt, &TEMPLATE_TYPE);
    let interpolations = tuple::from_slice(rt, interpolations)?;
    alloc(rt, ty, &[strings, interpolations])
}

fn strings(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, STRINGS))
}
fn interpolations(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, INTERPOLATIONS))
}
fn value(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, 0))
}
fn expression(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, 1))
}
fn conversion(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, 2))
}
fn format_spec(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, 3))
}

fn readonly(rt: &mut Rt, _this: Value, _value: Option<Value>) -> PyResult<()> {
    Err(rt.raise(Exc::AttributeError, "readonly attribute"))
}

fn values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let items = Gc::<Tuple>::exact(field(rt, this, INTERPOLATIONS)).expect("interpolations tuple");
    scratch::rooted(rt, tuple::len(items), |rt, slots| {
        for (index, slot) in slots.cells().iter().enumerate() {
            slot.set(field(rt, tuple::item(items, index), 0));
        }
        tuple::from_slice(rt, slots)
    })
}

fn keyword_count(kwnames: Value) -> usize {
    Gc::<Tuple>::downcast(kwnames).map_or(0, tuple::len)
}

fn interpolation_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = keyword_count(kwnames);
    let positional = args.len() - keywords;
    if args.len() > 4 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "Interpolation() takes at most 4 arguments ({} given)",
                args.len()
            ),
        ));
    }
    let names = ["value", "expression", "conversion", "format_spec"];
    let mut fields = [
        Value::MISSING,
        rt.shared().consts.empty_str,
        Value::NONE,
        rt.shared().consts.empty_str,
    ];
    fields[..positional].copy_from_slice(&args[..positional]);
    let mut provided = [false; 4];
    provided[..positional].fill(true);
    let mut unexpected = None;
    if let Some(keys) = Gc::<Tuple>::downcast(kwnames) {
        for offset in 0..keywords {
            let key = tuple::item(keys, offset);
            let key_text = Gc::<Str>::downcast(key).expect("keyword names are strings");
            if let Some(index) = names
                .iter()
                .position(|name| string::code_points(key_text).eq(name.bytes().map(u32::from)))
            {
                if provided[index] {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!(
                            "argument for Interpolation() given by name ('{}') and position ({})",
                            names[index],
                            index + 1
                        ),
                    ));
                }
                fields[index] = args[positional + offset];
                provided[index] = true;
            } else if unexpected.is_none() {
                unexpected = Some(key);
            }
        }
    }
    if !provided[0] {
        return Err(rt.raise(
            Exc::TypeError,
            "Interpolation() missing required argument 'value' (pos 1)",
        ));
    }
    if let Some(name) = unexpected {
        let name = Gc::<Str>::downcast(name)
            .expect("keyword names are strings")
            .to_string();
        let candidates = names.map(str::to_owned);
        return Err(match crate::call::suggestion(&name, &candidates) {
            Some(close) => rt.raise(Exc::TypeError, format_args!("Interpolation() got an unexpected keyword argument '{name}'. Did you mean '{close}'?")),
            None => rt.raise(Exc::TypeError, format_args!("Interpolation() got an unexpected keyword argument '{name}'")),
        });
    }
    for index in 1..4 {
        if index == 2 && fields[index].is_none() {
            continue;
        }
        if !rt.has_type_flags(fields[index], TypeFlags::STR_SUBCLASS) {
            let type_name = if fields[index].is_none() {
                "None".to_owned()
            } else {
                rt.type_name(fields[index]).to_string()
            };
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "Interpolation() argument '{}' must be str, not {type_name}",
                    names[index]
                ),
            ));
        }
        if index == 2 {
            let text = Gc::<Str>::downcast(fields[index]).expect("str subclass");
            if string::len(text) != 1
                || ![u32::from(b's'), u32::from(b'a'), u32::from(b'r')]
                    .contains(&string::code_point_at(text, 0))
            {
                return Err(rt.raise(
                    Exc::ValueError,
                    "Interpolation() argument 'conversion' must be one of 's', 'a' or 'r'",
                ));
            }
        }
    }
    alloc(rt, class, &fields)
}

fn template_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if keyword_count(kwnames) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            "Template.__new__ only accepts *args arguments",
        ));
    }
    let interpolation_type = registered_type(rt, &INTERPOLATION_TYPE);
    let count = args
        .iter()
        .filter(|&&item| rt.type_of(item).value(rt) == interpolation_type)
        .count();
    scratch::rooted(rt, 2 * count + 1, |rt, slots| {
        slots.set(0, rt.shared().consts.empty_str);
        let mut index = 0;
        let mut adjacent = false;
        for &item in args {
            if rt.has_type_flags(item, TypeFlags::STR_SUBCLASS) {
                let text = if adjacent {
                    concat_strings(rt, slots[index], item)?
                } else {
                    item
                };
                slots.set(index, text);
                adjacent = true;
            } else if rt.type_of(item).value(rt) == interpolation_type {
                slots.set(count + 1 + index, item);
                index += 1;
                slots.set(index, rt.shared().consts.empty_str);
                adjacent = false;
            } else {
                return Err(rt.raise(Exc::TypeError, format_args!("Template.__new__ *args need to be of type 'str' or 'Interpolation', got {}", rt.type_name(item))));
            }
        }
        let strings = tuple::from_slice(rt, &slots[..=count])?;
        let interpolations = tuple::from_slice(rt, &slots[count + 1..])?;
        alloc(rt, class, &[strings, interpolations])
    })
}

fn concat_strings(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    string::concat(
        rt,
        Gc::<Str>::downcast(left).expect("str"),
        Gc::<Str>::downcast(right).expect("str"),
    )
}

fn template_add(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if rt.type_of(this) != rt.type_of(other) {
        return Err(rt.raise(Exc::TypeError, format_args!("can only concatenate string.templatelib.Template (not \"{}\") to string.templatelib.Template", rt.type_name(other))));
    }
    let left_strings = Gc::<Tuple>::exact(field(rt, this, STRINGS)).expect("strings tuple");
    let right_strings = Gc::<Tuple>::exact(field(rt, other, STRINGS)).expect("strings tuple");
    let left = Gc::<Tuple>::exact(field(rt, this, INTERPOLATIONS)).expect("interpolations tuple");
    let right = Gc::<Tuple>::exact(field(rt, other, INTERPOLATIONS)).expect("interpolations tuple");
    let nleft = tuple::len(left);
    let count = nleft + tuple::len(right);
    scratch::rooted(rt, 2 * count + 1, |rt, slots| {
        for (index, slot) in slots.cells()[..nleft].iter().enumerate() {
            slot.set(tuple::item(left_strings, index));
        }
        let joined = concat_strings(
            rt,
            tuple::item(left_strings, nleft),
            tuple::item(right_strings, 0),
        )?;
        slots.set(nleft, joined);
        for index in 1..tuple::len(right_strings) {
            slots.set(nleft + index, tuple::item(right_strings, index));
        }
        for index in 0..nleft {
            slots.set(count + 1 + index, tuple::item(left, index));
        }
        for index in 0..tuple::len(right) {
            slots.set(count + 1 + nleft + index, tuple::item(right, index));
        }
        let strings = tuple::from_slice(rt, &slots[..=count])?;
        new_template(rt, strings, &slots[count + 1..])
    })
}

fn template_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let strings = repr::repr(rt, field(rt, this, STRINGS))?;
    let strings = Gc::<Str>::downcast(strings).expect("repr is str");
    let interpolations = repr::repr(rt, field(rt, this, INTERPOLATIONS))?;
    let interpolations = Gc::<Str>::downcast(interpolations).expect("repr is str");
    string::from_str(
        rt,
        &format!(
            "Template(strings={}, interpolations={})",
            *strings, *interpolations
        ),
    )
}

fn interpolation_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut text = String::from("Interpolation(");
    for index in 0..4 {
        if index != 0 {
            text.push_str(", ");
        }
        let item = repr::repr(rt, field(rt, this, index))?;
        let item = Gc::<Str>::downcast(item).expect("repr is str");
        write!(&mut text, "{}", *item).expect("formatting into a String cannot fail");
    }
    text.push(')');
    string::from_str(rt, &text)
}

/// `Template.__reduce__()`: `(string.templatelib._template_unpickle, (strings, interpolations))`.
fn template_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let module = rt.import_module("string.templatelib")?;
    let name = intern::intern_static(rt, "_template_unpickle")?;
    let unpickle = objects::attribute::getattr(rt, module, name)?;
    let fields = [field(rt, this, STRINGS), field(rt, this, INTERPOLATIONS)];
    let args = tuple::from_slice(rt, &fields)?;
    tuple::from_slice(rt, &[unpickle, args])
}

/// `Interpolation.__reduce__()`: `(type(self), (value, expression, conversion, format_spec))`.
fn interpolation_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let fields: [Value; 4] = core::array::from_fn(|index| field(rt, this, index));
    let args = tuple::from_slice(rt, &fields)?;
    tuple::from_slice(rt, &[class, args])
}

fn template_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = registered_type(rt, &ITERATOR_TYPE);
    alloc(rt, ty, &[this, Value::int(0).expect("zero fits")])
}
fn iter_new(rt: &mut Rt, _class: Value, _args: &[Value], _kw: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "cannot create 'string.templatelib.TemplateIter' instances",
    ))
}
const fn iter_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
fn iter_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let template = field(rt, this, ITER_TEMPLATE);
    if template.is_none() {
        return Err(rt.raise(Exc::StopIteration, objects::ErrArg::Empty));
    }
    let strings = Gc::<Tuple>::exact(field(rt, template, STRINGS)).expect("strings tuple");
    let items =
        Gc::<Tuple>::exact(field(rt, template, INTERPOLATIONS)).expect("interpolations tuple");
    let mut index = field(rt, this, ITER_INDEX).as_int() as usize;
    let end = tuple::len(strings) + tuple::len(items);
    while index < end {
        let current = index;
        index += 1;
        let item = if current & 1 == 0 {
            tuple::item(strings, current / 2)
        } else {
            tuple::item(items, current / 2)
        };
        rt.fields(this).expect("iterator fields").set(
            rt,
            ITER_INDEX,
            Value::int(index as i64).expect("tuple size fits immediate"),
        );
        if current & 1 != 0 || string::len(Gc::<Str>::downcast(item).expect("str")) != 0 {
            return Ok(item);
        }
    }
    rt.fields(this)
        .expect("iterator fields")
        .set(rt, ITER_TEMPLATE, Value::NONE);
    Err(rt.raise(Exc::StopIteration, objects::ErrArg::Empty))
}

fn make_type(
    rt: &mut Rt,
    name: &'static str,
    doc: Option<&'static str>,
    fields: u16,
    methods: &'static [MethodDef],
) -> PyResult<Value> {
    let ty = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name,
            module: "string.templatelib",
            doc,
            layout: instance::layout(fields),
            flags: TypeFlags::NONE,
            methods,
        },
        &[],
    )?;
    Ok(ty.value(rt))
}

/// Installs the three native types; the real `string.templatelib` source module obtains
/// Template and Interpolation from t-string literals, exactly as in CPython.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    let template = make_type(
        &mut vm.rt,
        "Template",
        Some("Template object"),
        2,
        TEMPLATE_METHODS,
    )?;
    let interpolation = make_type(
        &mut vm.rt,
        "Interpolation",
        Some("Interpolation object"),
        4,
        INTERPOLATION_METHODS,
    )?;
    let iterator = make_type(&mut vm.rt, "TemplateIter", None, 2, ITER_METHODS)?;
    for (key, value) in [
        (&TEMPLATE_TYPE, template),
        (&INTERPOLATION_TYPE, interpolation),
        (&ITERATOR_TYPE, iterator),
    ] {
        vm.register_type(key, Gc::<Type>::downcast(value).expect("created a type"));
    }
    scratch::rooted(vm, 4, |vm, slots| {
        for (slot, name) in
            slots
                .cells()
                .iter()
                .zip(["value", "expression", "conversion", "format_spec"])
        {
            slot.set(intern::intern_static(&mut vm.rt, name)?);
        }
        let args = tuple::from_slice(&mut vm.rt, slots)?;
        let ty = Gc::<Type>::downcast(interpolation).expect("Interpolation type");
        let ns = Gc::<Dict>::exact(ty.dict.get()).expect("type namespace");
        let key = vm.rt.name(Name::MatchArgs);
        dict::setitem(&mut vm.rt, ns, key, args)
    })?;
    Ok(())
}

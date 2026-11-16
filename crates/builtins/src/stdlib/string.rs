//! Native replacement-field iterators used by the unchanged Python `string` module.

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, format, instance, int, string,
    tuple,
};
use vm::{TypeKey, VmThread};

/// Identity of CPython's replacement-field iterator type.
pub static FORMATTER_ITERATOR: TypeKey = TypeKey::new("formatteriterator");
/// Identity of CPython's field-name component iterator type.
pub static FIELD_NAME_ITERATOR: TypeKey = TypeKey::new("fieldnameiterator");

const SOURCE: usize = 0;
const CURSOR: usize = 1;

/// Builds `_string`, registering its two private iterator types.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    for (key, name, methods) in [
        (&FORMATTER_ITERATOR, "formatteriterator", FORMATTER_METHODS),
        (&FIELD_NAME_ITERATOR, "fieldnameiterator", FIELD_METHODS),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "builtins",
                doc: None,
                layout: instance::layout(2),
                flags: TypeFlags::NONE,
                methods,
            },
            &[],
        )?;
        vm.register_type(key, ty);
    }
    let module = crate::module::new(vm, "_string")?;
    let doc = string::from_str(&mut vm.rt, "string helper module")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for def in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    Ok(module)
}

fn iterator(rt: &mut Rt, key: &'static TypeKey, source: Value, cursor: usize) -> PyResult<Value> {
    // SAFETY: native functions are only entered with the runtime of a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(key).expect("_string initialized");
    let result = instance::new(&mut vm.rt, ty)?;
    let position = int::from_i128(&mut vm.rt, cursor as i128)?;
    let fields = vm.rt.fields(result).expect("formatter iterator fields");
    fields.set(&vm.rt, SOURCE, source);
    fields.set(&vm.rt, CURSOR, position);
    Ok(result)
}

fn require_string(rt: &mut Rt, value: Value) -> PyResult<Gc<string::Str>> {
    Gc::<string::Str>::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!("expected str, got {}", rt.type_name(value)),
        )
    })
}

fn formatter_parser(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    require_string(rt, value)?;
    iterator(rt, &FORMATTER_ITERATOR, value, 0)
}

fn formatter_field_name_split(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let source = require_string(rt, value)?;
    let (first, cursor) = format::formatter_field_name_first(rt, source)?;
    let rest = iterator(rt, &FIELD_NAME_ITERATOR, value, cursor)?;
    tuple::from_slice(rt, &[first, rest])
}

const fn iterator_self(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn advance(
    rt: &mut Rt,
    this: Value,
    parse: fn(&mut Rt, Gc<string::Str>, &mut usize) -> PyResult<Option<Value>>,
) -> PyResult<Value> {
    let fields = rt.fields(this).expect("formatter iterator fields");
    let source = Gc::<string::Str>::downcast(fields.get(SOURCE)).expect("source str");
    let mut cursor = int::to_i64(fields.get(CURSOR)).expect("code-point position") as usize;
    let result = parse(rt, source, &mut cursor);
    let position = int::from_i128(rt, cursor as i128)?;
    rt.fields(this)
        .expect("formatter iterator fields")
        .set(rt, CURSOR, position);
    match result? {
        Some(value) => Ok(value),
        None => Err(rt.raise(Exc::StopIteration, ErrArg::Empty)),
    }
}

fn formatter_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    advance(rt, this, format::formatter_parser_next)
}

fn field_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    advance(rt, this, format::formatter_field_name_next)
}

fn no_new(rt: &mut Rt, cls: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ty = Gc::<objects::Type>::downcast(cls).expect("__new__ validates class");
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot create '{}' instances", ty.display_name()),
    ))
}

static FORMATTER_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(formatter_next)),
];

static FIELD_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_new)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(field_next)),
];

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("formatter_parser", NativeFn::OneArg(formatter_parser)),
    MethodDef::method(
        "formatter_field_name_split",
        NativeFn::OneArg(formatter_field_name_split),
    ),
];

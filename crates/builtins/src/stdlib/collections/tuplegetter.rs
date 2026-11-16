//! Data descriptor for namedtuple fields.

use super::*;
use objects::{TypeFlags, repr, string, typeops};

const INDEX: usize = 0;
const DOC: usize = 1;

/// Installs the data descriptor used by the unchanged namedtuple factory.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "_tuplegetter",
            module: "collections",
            doc: None,
            layout: instance::layout(2),
            flags: TypeFlags::NONE,
            methods: METHODS,
        },
        &[],
    )?;
    vm.register_type(&TUPLEGETTER, ty);
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "_tuplegetter", value)
}

fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if Gc::<tuple::Tuple>::downcast(names).is_some_and(|names| tuple::len(names) != 0) {
        return Err(rt.raise(Exc::TypeError, "_tuplegetter() takes no keyword arguments"));
    }
    if args.len() != 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("_tuplegetter expected 2 arguments, got {}", args.len()),
        ));
    }
    let index = ssize(rt, args[0])?;
    let this = new_instance(rt, class)?;
    let index = int::from_i64(rt, index as i64)?;
    set(rt, this, INDEX, index);
    set(rt, this, DOC, args[1]);
    Ok(this)
}
fn get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let owner = args[0];
    if owner.is_none() {
        return Ok(this);
    }
    let index = field(rt, this, INDEX);
    let Some(tuple) = Gc::<tuple::Tuple>::downcast(owner) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "descriptor for index '{}' for tuple subclasses doesn't apply to '{}' object",
                int::to_i64(index).expect("tuplegetter index"),
                rt.type_name(owner)
            ),
        ));
    };
    let index = int::to_i64(index).expect("tuplegetter index");
    if index < 0 || index as usize >= tuple::len(tuple) {
        return Err(rt.raise(Exc::IndexError, "tuple index out of range"));
    }
    Ok(tuple::item(tuple, index as usize))
}
fn assign(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Err(rt.raise(Exc::AttributeError, "can't set attribute"))
}
fn delete(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::AttributeError, "can't delete attribute"))
}
fn doc(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = field(rt, this, DOC);
    Ok(if value == Value::MISSING {
        Value::NONE
    } else {
        value
    })
}
fn set_doc(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    set(rt, this, DOC, value.unwrap_or(Value::MISSING));
    Ok(())
}
fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let doc = field(rt, this, DOC);
    let doc = if doc == Value::MISSING {
        string::from_str(rt, "<NULL>")?
    } else {
        repr::repr(rt, doc)?
    };
    let doc = Gc::<string::Str>::downcast(doc).expect("repr string");
    let index = field(rt, this, INDEX);
    let index = int::repr(rt, index)?;
    let index = Gc::<string::Str>::downcast(index).expect("integer repr");
    let name = type_name(rt, this);
    let mut output = repr_start(name, string::len(index) + string::len(doc) + 2);
    append_text(&mut output, index);
    output.extend([u32::from(','), u32::from(' ')]);
    append_text(&mut output, doc);
    output.push(u32::from(')'));
    string::from_code_points(rt, &output)
}
fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let doc = field(rt, this, DOC);
    if doc == Value::MISSING {
        return Err(rt.raise(Exc::SystemError, "NULL object passed to Py_BuildValue"));
    }
    let index = field(rt, this, INDEX);
    let args = tuple::from_slice(rt, &[index, doc])?;
    tuple::from_slice(rt, &[class, args])
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method(
        "__get__",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: get,
        },
    ),
    MethodDef::method(
        "__set__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: assign,
        },
    ),
    MethodDef::method("__delete__", NativeFn::OneArg(delete)),
    MethodDef::getset("__doc__", doc, set_doc),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
];

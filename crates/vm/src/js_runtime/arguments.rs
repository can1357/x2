//! Unmapped `arguments` values, copied once from the original rooted call inputs.

use abi::Value;
use objects::list::{self, List};
use objects::typeobj::Type;
use objects::{BuiltinType, Gc, MethodDef, PyResult, Rt, TypeFlags, typeops};

use super::{int_value, type_error, type_rt, vm_of};
use crate::TypeKey;

static TYPE: TypeKey = TypeKey::new("js.Arguments");
static METHODS: &[MethodDef] = &[
    MethodDef::getter("length", length),
    MethodDef::getter("callee", restricted),
];

fn install(rt: &mut Rt) -> PyResult<Gc<Type>> {
    let base = rt.ty(BuiltinType::List);
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "Arguments",
            module: "js",
            doc: None,
            layout: base.layout(),
            flags: TypeFlags::NONE,
            methods: METHODS,
        },
        &[base],
    )?;
    vm_of(rt).register_type(&TYPE, ty);
    Ok(ty)
}

/// Collects explicit arguments before defaults, rest binding, or local assignments.
pub(crate) fn original_arguments(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    let ty = type_rt(rt, &TYPE).map_or_else(|| install(rt), Ok)?;
    let args = list::new_empty(rt, ty)?;
    list::extend_from_slice(rt, args, values)?;
    Ok(args.value(rt))
}

#[inline]
pub(super) fn items(rt: &Rt, value: Value) -> Option<Gc<List>> {
    if !value.is_obj() {
        return None;
    }
    let items = Gc::<List>::downcast(value)?;
    (type_rt(rt, &TYPE) == Some(rt.type_of(value))).then_some(items)
}

pub(super) fn is_array(rt: &Rt, value: Value) -> bool {
    value.is_list() || (Gc::<List>::downcast(value).is_some() && items(rt, value).is_none())
}

fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let items = items(rt, this).ok_or_else(|| type_error(rt, "Invalid arguments receiver"))?;
    Ok(int_value(
        i64::try_from(list::len(items)).unwrap_or(i64::MAX),
    ))
}

fn restricted(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Err(type_error(
        rt,
        "'callee' may not be accessed on strict mode arguments",
    ))
}

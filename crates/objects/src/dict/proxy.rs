use abi::Value;

use crate::attribute;
use crate::call;
use crate::compare;
use crate::container;
use crate::hashing;
use crate::instance;
use crate::int;
use crate::list::List;
use crate::number::{self, BinOp};
use crate::repr;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Slot};

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(construct)),
    MethodDef::method("__len__", NativeFn::NoArgs(length)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem)),
    MethodDef::method("__contains__", NativeFn::OneArg(contains)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
    MethodDef::method("__reversed__", NativeFn::NoArgs(reverse)),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::method("__str__", NativeFn::NoArgs(to_str)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash)),
    MethodDef::method("__eq__", NativeFn::OneArg(equal)),
    MethodDef::method("__ne__", NativeFn::OneArg(not_equal)),
    MethodDef::method("__lt__", NativeFn::OneArg(less)),
    MethodDef::method("__le__", NativeFn::OneArg(less_equal)),
    MethodDef::method("__gt__", NativeFn::OneArg(greater)),
    MethodDef::method("__ge__", NativeFn::OneArg(greater_equal)),
    MethodDef::method("__or__", NativeFn::OneArg(union)),
    MethodDef::method("__ror__", NativeFn::OneArg(reflected_union)),
    MethodDef::method("__ior__", NativeFn::OneArg(inplace_union)),
    MethodDef::method(
        "get",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: get,
        },
    ),
    MethodDef::method("copy", NativeFn::NoArgs(copy)),
    MethodDef::method("keys", NativeFn::NoArgs(keys)),
    MethodDef::method("values", NativeFn::NoArgs(values)),
    MethodDef::method("items", NativeFn::NoArgs(items)),
];

/// Records the mappingproxy layout and method table.
pub(super) fn init(rt: &mut Rt) {
    rt.set_builtin_layout(BuiltinType::MappingProxy, instance::layout(1));
    rt.set_builtin_methods(BuiltinType::MappingProxy, METHODS);
}

/// Wraps a mapping in a live read-only proxy.
pub(super) fn new(rt: &mut Rt, mapping: Value) -> PyResult<Value> {
    let value = {
        let mapping_arg_0 = rt.ty(BuiltinType::MappingProxy);
        instance::new(rt, mapping_arg_0)
    }?;
    rt.fields(value)
        .expect("mappingproxy fields")
        .set(rt, 0, mapping);
    Ok(value)
}

fn source(rt: &Rt, this: Value) -> Value {
    rt.fields(this).expect("mappingproxy fields").get(0)
}
fn unwrap(rt: &Rt, value: Value) -> Value {
    if rt.is_exact(value, BuiltinType::MappingProxy) {
        source(rt, value)
    } else {
        value
    }
}

fn construct(rt: &mut Rt, _cls: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let nkw = Gc::<Tuple>::downcast(names).map_or(0, tuple::len);
    if nkw != 0 {
        return Err(rt.raise(Exc::TypeError, "mappingproxy() takes no keyword arguments"));
    }
    if args.len() != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "mappingproxy() takes exactly 1 argument ({} given)",
                args.len()
            ),
        ));
    }
    let mapping = args[0];
    if rt.type_of(mapping).slot(Slot::GetItem).is_none()
        || Gc::<List>::downcast(mapping).is_some()
        || Gc::<Tuple>::downcast(mapping).is_some()
    {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "mappingproxy() argument must be a mapping, not {}",
                rt.type_name(mapping)
            ),
        ));
    }
    new(rt, mapping)
}

fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let length = {
        let mapping_arg_0 = source(rt, this);
        container::len(rt, mapping_arg_0)
    }?;
    int::from_i64(rt, length as i64)
}
fn getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    {
        let mapping_arg_0 = source(rt, this);
        let mapping_arg_1 = key;
        container::getitem(rt, mapping_arg_0, mapping_arg_1)
    }
}
fn contains(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    Ok(Value::from_bool({
        let mapping_arg_0 = source(rt, this);
        let mapping_arg_1 = key;
        container::contains(rt, mapping_arg_0, mapping_arg_1)
    }?))
}
fn iterate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    {
        let mapping_arg_0 = source(rt, this);
        container::iter(rt, mapping_arg_0)
    }
}
fn reverse(rt: &mut Rt, this: Value) -> PyResult<Value> {
    method(rt, this, "__reversed__", &[])
}
fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let guarded = rt.repr_guard(this, |rt| {
        let rendered = {
            let mapping_arg_0 = source(rt, this);
            repr::repr(rt, mapping_arg_0)
        }?;
        let mut text: Vec<u32> = "mappingproxy(".chars().map(u32::from).collect();
        text.extend(string::code_points(
            Gc::<Str>::downcast(rendered).expect("repr string"),
        ));
        text.push(u32::from(')'));
        string::from_code_points(rt, &text)
    })?;
    match guarded {
        Some(value) => Ok(value),
        None => string::from_str(rt, "mappingproxy({...})"),
    }
}
fn to_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    {
        let mapping_arg_0 = source(rt, this);
        repr::to_str(rt, mapping_arg_0)
    }
}
fn hash(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let hash = {
        let mapping_arg_0 = source(rt, this);
        hashing::hash(rt, mapping_arg_0)
    }?;
    int::from_i64(rt, hash)
}
/// `mappingproxy_richcompare`: `==`/`!=` compare the wrapped mapping with `b`; an exact dict
/// is copied first unless `b` is a dict, frozendict or mappingproxy, so `b.__eq__` cannot
/// mutate it (a type's namespace). Orderings are `NotImplemented`.
fn comparison(rt: &mut Rt, a: Value, b: Value, op: RichOp) -> PyResult<Value> {
    if !matches!(op, RichOp::Eq | RichOp::Ne) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let mapping = source(rt, a);
    let mapping = match Gc::<super::Dict>::exact(mapping) {
        Some(dict)
            if !rt.is_exact(b, BuiltinType::Dict)
                && !rt.is_exact(b, BuiltinType::FrozenDict)
                && !rt.is_exact(b, BuiltinType::MappingProxy) =>
        {
            super::copy(rt, dict)?
        }
        _ => mapping,
    };
    compare::rich_compare(rt, mapping, b, op)
}
fn equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Eq)
}
fn not_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Ne)
}
fn less(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Lt)
}
fn less_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Le)
}
fn greater(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Gt)
}
fn greater_equal(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    comparison(rt, a, b, RichOp::Ge)
}
fn union(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    {
        let mapping_arg_0 = BinOp::Or;
        let mapping_arg_1 = source(rt, a);
        let mapping_arg_2 = unwrap(rt, b);
        number::binary_op(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
}
fn reflected_union(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    {
        let mapping_arg_0 = BinOp::Or;
        let mapping_arg_1 = unwrap(rt, b);
        let mapping_arg_2 = source(rt, a);
        number::binary_op(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
}
fn inplace_union(rt: &mut Rt, _a: Value, _b: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "'|=' is not supported by mappingproxy; use '|' instead",
    ))
}

fn method(rt: &mut Rt, this: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let source = source(rt, this);
    let name = string::from_str(rt, name)?;
    let method = attribute::getattr(rt, source, name)?;
    call::call(rt, method, args, Value::NONE)
}
fn get(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    method(rt, this, "get", args)
}
fn copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    method(rt, this, "copy", &[])
}
fn keys(rt: &mut Rt, this: Value) -> PyResult<Value> {
    method(rt, this, "keys", &[])
}
fn values(rt: &mut Rt, this: Value) -> PyResult<Value> {
    method(rt, this, "values", &[])
}
fn items(rt: &mut Rt, this: Value) -> PyResult<Value> {
    method(rt, this, "items", &[])
}

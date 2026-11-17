use abi::Value;

use crate::compare;
use crate::container;
use crate::instance;
use crate::int;
use crate::list::{self, List};
use crate::number::{self, BinOp};
use crate::repr;
use crate::set::{self, FrozenSet, Set};
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Type};

use super::{Dict, contains, len, lookup, new_iter, proxy, storage};

macro_rules! table {
    ($name:ident, [$($extra:expr),* $(,)?]) => {
        static $name: &[MethodDef] = &[
            MethodDef::new(NativeFn::Keywords(cannot_create)),
            MethodDef::method("__len__", NativeFn::NoArgs(length)),
            MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
            MethodDef::method("__reversed__", NativeFn::NoArgs(reverse)),
            MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
            MethodDef::getter("mapping", mapping),
            $($extra,)*
        ];
    };
}

macro_rules! set_table {
    ($name:ident) => {
        table!(
            $name,
            [
                MethodDef::none("__hash__"),
                MethodDef::method("__contains__", NativeFn::OneArg(has)),
                MethodDef::method("__eq__", NativeFn::OneArg(equal)),
                MethodDef::method("__ne__", NativeFn::OneArg(not_equal)),
                MethodDef::method("__lt__", NativeFn::OneArg(less)),
                MethodDef::method("__le__", NativeFn::OneArg(less_equal)),
                MethodDef::method("__gt__", NativeFn::OneArg(greater)),
                MethodDef::method("__ge__", NativeFn::OneArg(greater_equal)),
                MethodDef::method("__or__", NativeFn::OneArg(union)),
                MethodDef::method("__ror__", NativeFn::OneArg(union)),
                MethodDef::method("__and__", NativeFn::OneArg(intersection)),
                MethodDef::method("__rand__", NativeFn::OneArg(intersection)),
                MethodDef::method("__sub__", NativeFn::OneArg(difference)),
                MethodDef::method("__rsub__", NativeFn::OneArg(reflected_difference)),
                MethodDef::method("__xor__", NativeFn::OneArg(symmetric_difference)),
                MethodDef::method("__rxor__", NativeFn::OneArg(symmetric_difference)),
                MethodDef::method("isdisjoint", NativeFn::OneArg(isdisjoint)),
            ]
        );
    };
}

set_table!(KEY_METHODS);
set_table!(ITEM_METHODS);
table!(VALUE_METHODS, []);

/// Records layouts and method tables for the three live view types.
pub(super) fn init(rt: &mut Rt) {
    for (id, methods) in [
        (BuiltinType::DictKeys, KEY_METHODS),
        (BuiltinType::DictValues, VALUE_METHODS),
        (BuiltinType::DictItems, ITEM_METHODS),
    ] {
        rt.set_builtin_layout(id, instance::layout(1));
        rt.set_builtin_methods(id, methods);
    }
}

/// Allocates a live view retaining the source dictionary.
pub(super) fn new(rt: &mut Rt, dict: Gc<Dict>, ty: BuiltinType) -> PyResult<Value> {
    let ty = rt.ty(ty);
    new_view(rt, dict, ty)
}

/// A live view of type `ty` over `dict`: `dict_keys`, `dict_values`, `dict_items` or a
/// static subtype of one with the same layout (`_collections`' `odict_keys`, …).
pub fn new_view(rt: &mut Rt, dict: Gc<Dict>, ty: Gc<Type>) -> PyResult<Value> {
    let result = instance::new(rt, ty)?;
    rt.fields(result)
        .expect("view fields")
        .set(rt, 0, dict.value(rt));
    Ok(result)
}

/// Which builtin view `value` is: the nearest of `dict_keys`, `dict_values` and
/// `dict_items` on its base chain, so view subtypes behave as their base.
fn view_kind(rt: &Rt, value: Value) -> Option<BuiltinType> {
    let mut ty = Some(rt.type_of(value));
    while let Some(current) = ty {
        if let Some(
            kind @ (BuiltinType::DictKeys | BuiltinType::DictValues | BuiltinType::DictItems),
        ) = current.builtin.get()
        {
            return Some(kind);
        }
        ty = current.base.get();
    }
    None
}

fn receiver(rt: &Rt, this: Value) -> Gc<Dict> {
    storage(rt.fields(this).expect("view fields").get(0)).expect("view dictionary")
}

fn cannot_create(rt: &mut Rt, cls: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let cls = Gc::<Type>::downcast(cls).expect("__new__ class");
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot create '{}' instances", cls.display_name()),
    ))
}
fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    {
        let mapping_arg_0 = len(receiver(rt, this)) as i64;
        int::from_i64(rt, mapping_arg_0)
    }
}

enum Direction {
    Forward,
    Reverse,
}

fn iterator_type(rt: &Rt, this: Value, direction: Direction) -> BuiltinType {
    match (view_kind(rt, this), direction) {
        (Some(BuiltinType::DictValues), Direction::Forward) => BuiltinType::DictValueIterator,
        (Some(BuiltinType::DictValues), Direction::Reverse) => {
            BuiltinType::DictReverseValueIterator
        }
        (Some(BuiltinType::DictItems), Direction::Forward) => BuiltinType::DictItemIterator,
        (Some(BuiltinType::DictItems), Direction::Reverse) => BuiltinType::DictReverseItemIterator,
        (_, Direction::Forward) => BuiltinType::DictKeyIterator,
        (_, Direction::Reverse) => BuiltinType::DictReverseKeyIterator,
    }
}
fn iterate(rt: &mut Rt, this: Value) -> PyResult<Value> {
    {
        let mapping_arg_0 = receiver(rt, this);
        let mapping_arg_1 = iterator_type(rt, this, Direction::Forward);
        new_iter(rt, mapping_arg_0, mapping_arg_1)
    }
}
fn reverse(rt: &mut Rt, this: Value) -> PyResult<Value> {
    {
        let mapping_arg_0 = receiver(rt, this);
        let mapping_arg_1 = iterator_type(rt, this, Direction::Reverse);
        new_iter(rt, mapping_arg_0, mapping_arg_1)
    }
}

fn view_contains(rt: &mut Rt, this: Value, key: Value) -> PyResult<bool> {
    let dict = receiver(rt, this);
    if view_kind(rt, this) == Some(BuiltinType::DictKeys) {
        return contains(rt, dict, key);
    }
    let Some(pair) = Gc::<Tuple>::downcast(key).filter(|t| tuple::len(*t) == 2) else {
        return Ok(false);
    };
    match lookup(rt, dict, tuple::item(pair, 0))? {
        Some(value) => compare::eq(rt, value, tuple::item(pair, 1)),
        None => Ok(false),
    }
}
fn has(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    Ok(Value::from_bool(view_contains(rt, this, key)?))
}

fn mapping(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let dict = receiver(rt, this).value(rt);
    proxy::new(rt, dict)
}

fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let guarded = rt.repr_guard(this, |rt| {
        let list = list::from_slice(rt, &[])?;
        list::extend(rt, Gc::<List>::downcast(list).expect("new list"), this)?;
        let rendered = repr::repr(rt, list)?;
        let mut text: Vec<u32> = format!("{}(", rt.type_name(this))
            .chars()
            .map(u32::from)
            .collect();
        text.extend(string::code_points(
            Gc::<Str>::downcast(rendered).expect("repr string"),
        ));
        text.push(u32::from(')'));
        string::from_code_points(rt, &text)
    })?;
    match guarded {
        Some(value) => Ok(value),
        None => string::from_str(rt, "..."),
    }
}

fn setlike(rt: &Rt, value: Value) -> bool {
    Gc::<Set>::downcast(value).is_some()
        || Gc::<FrozenSet>::downcast(value).is_some()
        || matches!(
            view_kind(rt, value),
            Some(BuiltinType::DictKeys | BuiltinType::DictItems)
        )
}

fn subset(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    let iterator = container::iter(rt, a)?;
    while let Some(value) = container::next(rt, iterator)? {
        if !container::contains(rt, b, value)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn comparison(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    if !setlike(rt, other) {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let a = len(receiver(rt, this));
    let b = container::len(rt, other)?;
    let value = match op {
        RichOp::Eq | RichOp::Ne => {
            let equal = a == b && subset(rt, this, other)?;
            equal == (op == RichOp::Eq)
        }
        RichOp::Lt => a < b && subset(rt, this, other)?,
        RichOp::Le => a <= b && subset(rt, this, other)?,
        RichOp::Gt => a > b && subset(rt, other, this)?,
        RichOp::Ge => a >= b && subset(rt, other, this)?,
    };
    Ok(Value::from_bool(value))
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

fn add_iterable(rt: &mut Rt, target: Gc<Set>, iterable: Value) -> PyResult<()> {
    let iterator = container::iter(rt, iterable)?;
    while let Some(value) = container::next(rt, iterator)? {
        set::add(rt, target, value)?;
    }
    Ok(())
}

fn make_set(rt: &mut Rt, iterable: Value) -> PyResult<Value> {
    let result = set::new(rt)?;
    add_iterable(rt, Gc::<Set>::downcast(result).expect("new set"), iterable)?;
    Ok(result)
}

fn union(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let result = make_set(rt, this)?;
    add_iterable(rt, Gc::<Set>::downcast(result).expect("new set"), other)?;
    Ok(result)
}

fn intersection(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let result = set::new(rt)?;
    let result_set = Gc::<Set>::downcast(result).expect("new set");
    let iterator = container::iter(rt, other)?;
    while let Some(value) = container::next(rt, iterator)? {
        if view_contains(rt, this, value)? {
            set::add(rt, result_set, value)?;
        }
    }
    Ok(result)
}

fn difference(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let a = make_set(rt, this)?;
    let b = make_set(rt, other)?;
    number::inplace_op(rt, BinOp::Sub, a, b)
}
fn reflected_difference(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let a = make_set(rt, other)?;
    let b = make_set(rt, this)?;
    number::inplace_op(rt, BinOp::Sub, a, b)
}

fn symmetric_difference(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    if view_kind(rt, this) == Some(BuiltinType::DictItems)
        && view_kind(rt, other) == Some(BuiltinType::DictItems)
    {
        let result = set::new(rt)?;
        let target = Gc::<Set>::downcast(result).expect("new set");
        for (a, b) in [(this, other), (other, this)] {
            let iterator = container::iter(rt, a)?;
            while let Some(value) = container::next(rt, iterator)? {
                if !view_contains(rt, b, value)? {
                    set::add(rt, target, value)?;
                }
            }
        }
        return Ok(result);
    }
    let a = make_set(rt, this)?;
    let b = make_set(rt, other)?;
    number::binary_op(rt, BinOp::Xor, a, b)
}

fn isdisjoint(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let iterator = container::iter(rt, other)?;
    while let Some(value) = container::next(rt, iterator)? {
        if view_contains(rt, this, value)? {
            return Ok(Value::FALSE);
        }
    }
    Ok(Value::TRUE)
}

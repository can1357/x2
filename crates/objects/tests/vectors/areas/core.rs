//! Operator and protocol operations: each one is a shared cross-type entry point, so the
//! type owners make them pass by implementing their per-type entry points.

use abi::Value;
use objects::compare::rich_compare;
use objects::container::{contains, getitem, len};
use objects::hashing::hash;
use objects::number::{binary_op, power, truthy, unary_op};
use objects::repr::{ascii, format, repr, to_str};
use objects::{BinOp, PyResult, RichOp, Rt, UnaryOp, int};

use crate::registry::Registry;

/// Registers the core operations.
pub fn register(registry: &mut Registry) {
    registry.add("add", 2, |rt, a| binary_op(rt, BinOp::Add, a[0], a[1]));
    registry.add("sub", 2, |rt, a| binary_op(rt, BinOp::Sub, a[0], a[1]));
    registry.add("mul", 2, |rt, a| binary_op(rt, BinOp::Mul, a[0], a[1]));
    registry.add("truediv", 2, |rt, a| binary_op(rt, BinOp::TrueDiv, a[0], a[1]));
    registry.add("floordiv", 2, |rt, a| binary_op(rt, BinOp::FloorDiv, a[0], a[1]));
    registry.add("mod", 2, |rt, a| binary_op(rt, BinOp::Mod, a[0], a[1]));
    registry.add("divmod", 2, |rt, a| binary_op(rt, BinOp::DivMod, a[0], a[1]));
    registry.add("pow", 2, |rt, a| power(rt, a[0], a[1], Value::NONE));
    registry.add("pow_mod", 3, |rt, a| power(rt, a[0], a[1], a[2]));
    registry.add("lshift", 2, |rt, a| binary_op(rt, BinOp::LShift, a[0], a[1]));
    registry.add("rshift", 2, |rt, a| binary_op(rt, BinOp::RShift, a[0], a[1]));
    registry.add("and", 2, |rt, a| binary_op(rt, BinOp::And, a[0], a[1]));
    registry.add("or", 2, |rt, a| binary_op(rt, BinOp::Or, a[0], a[1]));
    registry.add("xor", 2, |rt, a| binary_op(rt, BinOp::Xor, a[0], a[1]));
    registry.add("percent_format", 2, |rt, a| binary_op(rt, BinOp::Mod, a[0], a[1]));
    registry.add("eq", 2, |rt, a| rich_compare(rt, a[0], a[1], RichOp::Eq));
    registry.add("ne", 2, |rt, a| rich_compare(rt, a[0], a[1], RichOp::Ne));
    registry.add("lt", 2, |rt, a| rich_compare(rt, a[0], a[1], RichOp::Lt));
    registry.add("le", 2, |rt, a| rich_compare(rt, a[0], a[1], RichOp::Le));
    registry.add("gt", 2, |rt, a| rich_compare(rt, a[0], a[1], RichOp::Gt));
    registry.add("ge", 2, |rt, a| rich_compare(rt, a[0], a[1], RichOp::Ge));
    registry.add("contains", 2, |rt, a| contains(rt, a[0], a[1]).map(Value::from_bool));
    registry.add("getitem", 2, |rt, a| getitem(rt, a[0], a[1]));
    registry.add("invert", 1, |rt, a| unary_op(rt, UnaryOp::Invert, a[0]));
    registry.add("neg", 1, |rt, a| unary_op(rt, UnaryOp::Neg, a[0]));
    registry.add("abs", 1, |rt, a| unary_op(rt, UnaryOp::Abs, a[0]));
    registry.add("bool", 1, |rt, a| truthy(rt, a[0]).map(Value::from_bool));
    registry.add("hash", 1, |rt, a| {
        let value = hash(rt, a[0])?;
        int::from_i64(rt, value)
    });
    registry.add("numeric_hash_equal", 3, numeric_hash_equal);
    registry.add("repr", 1, |rt, a| repr(rt, a[0]));
    registry.add("ascii", 1, |rt, a| ascii(rt, a[0]));
    registry.add("str", 1, |rt, a| to_str(rt, a[0]));
    registry.add("format", 2, |rt, a| format(rt, a[0], a[1]));
    registry.add("len", 1, |rt, a| {
        let length = len(rt, a[0])?;
        int::from_i64(rt, length as i64)
    });
}

/// `hash(a) == hash(b) == hash(c)`.
fn numeric_hash_equal(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let first = hash(rt, args[0])?;
    let second = hash(rt, args[1])?;
    let third = hash(rt, args[2])?;
    Ok(Value::from_bool(first == second && second == third))
}

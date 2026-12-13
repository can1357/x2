//! Exits that compute a sunk output of a fused big-int region again (jit-ir.md §2.1 "Fused
//! big-int regions", §5.6): the region's nodes up to the output's, one by one through the
//! interpreter's exact-int kernels, on the operands the exit reads.

use abi::Value;
use objects::Rt;
use objects::int::fused::{MAX_NODES, Op, Shape, Src};
use objects::numeric::{
    exact_int_add_abi, exact_int_and_abi, exact_int_lshift_abi, exact_int_or_abi, exact_int_sub_abi, exact_int_xor_abi,
};

/// Node `node` of `shape` on the operands `args` (exact Python ints: the region's call
/// succeeded on them). The bits of the value; `Value::ERR` with the exception pending when
/// an allocation fails; `Value::UNBOUND` when an operand is not an exact int or the shape
/// is invalid (no exception).
pub(crate) fn node_value(rt: &mut Rt, shape: &Shape, args: &[Value], node: u8) -> u64 {
    let last = usize::from(node);
    if last >= shape.nodes.len() || args.len() < usize::from(shape.values) {
        return Value::UNBOUND.to_bits();
    }
    // The native stack roots the intermediates across allocations (conservative scan).
    let mut nodes = [Value::UNBOUND; MAX_NODES];
    for (at, n) in shape.nodes[..=last].iter().enumerate() {
        let get = |src: Src, nodes: &[Value; MAX_NODES]| match src {
            Src::Input(k) => match usize::from(k).checked_sub(usize::from(shape.values)) {
                None => Some(args[usize::from(k)]),
                Some(c) => Value::int(*shape.consts.get(c)?),
            },
            Src::Node(m) => Some(nodes[usize::from(m)]),
        };
        let a = get(n.a, &nodes);
        let b = if n.op == Op::Shl { Value::int(i64::from(n.shift)) } else { get(n.b, &nodes) };
        let (Some(a), Some(b)) = (a, b) else {
            return Value::UNBOUND.to_bits();
        };
        if !(a.is_int() || a.is_bigint()) || !(b.is_int() || b.is_bigint()) {
            return Value::UNBOUND.to_bits();
        }
        let bits = match n.op {
            Op::And => exact_int_and_abi(rt, a, b),
            Op::Or => exact_int_or_abi(rt, a, b),
            Op::Xor => exact_int_xor_abi(rt, a, b),
            Op::Add => exact_int_add_abi(rt, a, b),
            Op::Sub => exact_int_sub_abi(rt, a, b),
            Op::Shl => exact_int_lshift_abi(rt, a, b),
        };
        let v = Value::from_bits(bits);
        if v == Value::ERR || v == Value::UNBOUND {
            return bits;
        }
        nodes[at] = v;
    }
    core::hint::black_box(&nodes);
    nodes[last].to_bits()
}

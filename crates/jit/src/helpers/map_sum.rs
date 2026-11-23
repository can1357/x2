//! Native kernels for `sum(map(f, xs))`. The opcode describes the *whole* callback,
//! proved by the recorder, not a bytecode program to dispatch for each element.

use abi::{Op, Thread, Value};
use objects::{Gc, list, tuple};

/// Bound time spent without polling and the integer accumulator's range: 1,024 signed
/// 47-bit callback results sum exactly in i64. Larger sources take the ordinary iterator.
const MAX_ITEMS: usize = 1024;

/// Never calls Python, allocates, or advances a Python-visible cursor. Both at recording
/// and at execution, reject the entire operation on the first unsupported item or result.
pub(crate) fn fold(source: Value, body: Op, literal: i64) -> Option<Value> {
    let (list, tuple);
    let items = if let Some(seq) = Gc::<list::List>::exact(source) {
        list = seq;
        // SAFETY: we hold the GIL and this scan neither mutates nor re-enters Python/GC.
        unsafe { list::items_slice(&list) }
    } else {
        tuple = Gc::<tuple::Tuple>::exact(source)?;
        tuple::as_slice(&tuple)
    };
    if items.len() > MAX_ITEMS || !(Value::INT_MIN..=Value::INT_MAX).contains(&literal) {
        return None;
    }
    // Both arithmetic operands fit 47 bits, so only multiplication can overflow i64.
    match body {
        Op::RETURN => scan(items, Some),
        Op::NEG => scan(items, |x| Some(-x)),
        Op::ADDVK => scan(items, |x| Some(x + literal)),
        Op::SUBVK => scan(items, |x| Some(x - literal)),
        Op::SUBKV => scan(items, |x| Some(literal - x)),
        Op::MULVK => scan(items, |x| x.checked_mul(literal)),
        Op::ADDVV => scan(items, |x| Some(x + x)),
        Op::MULVV => scan(items, |x| x.checked_mul(x)),
        _ => None,
    }
}

fn scan(items: &[Value], apply: impl Fn(i64) -> Option<i64>) -> Option<Value> {
    let mut sum = 0;
    for &item in items {
        if !item.is_int() {
            return None;
        }
        let mapped = apply(item.as_int())?;
        if !(Value::INT_MIN..=Value::INT_MAX).contains(&mapped) {
            return None;
        }
        sum += mapped;
    }
    Value::int(sum)
}

/// `MAP_SUM`; `MISSING` always resumes at map construction. The trace reserves value
/// stack room for the callback; check the changeable recursion limit and observation
/// hooks here. Near the native stack limit, leave the nested driver's F5 check to it.
///
/// # Safety
/// `th` is the running thread and `source` is a live value of this trace.
pub(super) unsafe extern "C" fn run(th: *mut Thread, source: Value, op: i64, literal: i64) -> u64 {
    // SAFETY: caller contract. The borrowed runtime is used only to check thread state.
    let rt = unsafe { super::runtime(th) };
    if rt.th.depth >= rt.th.recursion_limit()
        || rt.th.pending_poll() & Thread::TRACE_POLL_BITS != 0
        || rt.native_stack_budget() < 64 * 1024
        || vm::tracemalloc::is_tracing()
        || super::tool_active(rt)
    {
        return Value::MISSING.to_bits();
    }
    u8::try_from(op)
        .ok()
        .and_then(Op::from_u8)
        .and_then(|body| fold(source, body, literal))
        .unwrap_or(Value::MISSING)
        .to_bits()
}

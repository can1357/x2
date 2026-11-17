//! Display windows and incremental unpacking.

use abi::{CommonConst, Op};
use frontend::ast::{Expr, ExprId};

use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::names::Access;
use crate::operand::{Count, Flags, Reg};

use super::{expr, expr_to};

/// Evaluates consecutive elements and emits a builder over their register window.
pub(super) fn window(cx: &mut Compiler<'_>, elements: &[ExprId], op: Op) -> ExprDesc {
    // `BUILD_SET` hashes, which may run Python that rebinds a later local through
    // `frame.f_locals` before the builder reads it; only the non-reentrant builders read in place.
    if op != Op::BUILD_SET
        && let Some(first) = local_run(cx, elements)
    {
        return ExprDesc::Reloc(cx.emit().abc(
            op,
            Reg::PENDING,
            first,
            Count(elements.len() as u32),
        ));
    }
    let start = cx.regs().top();
    for &element in elements {
        let dst = cx.regs().alloc();
        expr_to(cx, element, dst);
    }
    cx.regs().release_to(start);
    ExprDesc::Reloc(
        cx.emit()
            .abc(op, Reg::PENDING, start, Count(elements.len() as u32)),
    )
}

/// The first slot when every element is a fast local proven bound and the locals occupy
/// consecutive slots in element order (`(dx, dy, dz)`, `[a]`): the builder then reads its
/// window in place instead of copying each local into temporaries.
///
/// Reading a bound local has no effect and cannot raise, so reading them all at the builder
/// is the same as reading them one by one; no walrus can rebind one in between because every
/// element is a bare name.
fn local_run(cx: &mut Compiler<'_>, elements: &[ExprId]) -> Option<Reg> {
    let ast = cx.ast;
    let mut first: Option<Reg> = None;
    for (offset, &element) in elements.iter().enumerate() {
        let Expr::Name { id, .. } = ast[element] else {
            return None;
        };
        if &ast[id] == "__debug__" {
            return None;
        }
        let Access::Fast(reg) = cx.resolve(id).access else {
            return None;
        };
        if !cx.emit().is_bound(reg) {
            return None;
        }
        let start = *first.get_or_insert(reg);
        if reg.index() != start.index() + offset as u32 {
            return None;
        }
    }
    first
}

/// Builds a list, tuple or set, including iterable unpacking.
pub(super) fn sequence(cx: &mut Compiler<'_>, elements: &[ExprId], op: Op) -> ExprDesc {
    let ast = cx.ast;
    let Some(first_star) = elements
        .iter()
        .position(|&id| matches!(ast[id], Expr::Starred { .. }))
    else {
        return window(cx, elements, op);
    };
    let build = if op == Op::BUILD_TUPLE {
        Op::BUILD_LIST
    } else {
        op
    };
    let initial = window(cx, &elements[..first_star], build);
    let result = cx.materialize_next_reg(initial);
    for &element in &elements[first_star..] {
        let (value, update) = match ast[element] {
            Expr::Starred { value, .. } => (
                value,
                if build == Op::BUILD_SET {
                    Op::SET_UPDATE
                } else {
                    Op::LIST_EXTEND
                },
            ),
            _ => (
                element,
                if build == Op::BUILD_SET {
                    Op::SET_ADD
                } else {
                    Op::LIST_APPEND
                },
            ),
        };
        append(cx, result, value, update);
    }
    if op == Op::BUILD_TUPLE {
        let mut call = cx.open_call();
        cx.emit().ad(
            Op::LOAD_COMMON_CONST,
            call.callee(),
            Flags(CommonConst::Tuple as u32),
        );
        let argument = cx.call_arg(&mut call);
        cx.materialize_reg(ExprDesc::Slot(result), argument);
        let tuple = cx.finish_call(call, &[]);
        cx.regs().free(result);
        tuple
    } else {
        ExprDesc::Temp(result)
    }
}

/// Evaluates and consumes one incremental container operand.
pub(super) fn append(cx: &mut Compiler<'_>, result: Reg, id: ExprId, op: Op) {
    let value = expr(cx, id);
    let value = cx.materialize_any_reg(value);
    cx.release(value);
    cx.emit().ad(op, result, value.reg());
}

/// Evaluates a run of key/value pairs before hashing its keys.
pub(super) fn pairs(cx: &mut Compiler<'_>, keys: &[Option<ExprId>], values: &[ExprId]) -> ExprDesc {
    let start = cx.regs().top();
    for (&key, &value) in keys.iter().zip(values) {
        let slot = cx.regs().alloc();
        expr_to(cx, key.expect("a plain dictionary entry has a key"), slot);
        let slot = cx.regs().alloc();
        expr_to(cx, value, slot);
    }
    cx.regs().release_to(start);
    ExprDesc::Reloc(cx.emit().abc(
        Op::BUILD_DICT,
        Reg::PENDING,
        start,
        Count(keys.len() as u32),
    ))
}

/// Builds a dictionary, merging unpacked mappings between ordinary pair runs.
pub(super) fn dict(cx: &mut Compiler<'_>, keys: &[Option<ExprId>], values: &[ExprId]) -> ExprDesc {
    let first_unpack = keys.iter().position(Option::is_none).unwrap_or(keys.len());
    let initial = pairs(cx, &keys[..first_unpack], &values[..first_unpack]);
    if first_unpack == keys.len() {
        return initial;
    }
    let result = cx.materialize_next_reg(initial);
    let mut index = first_unpack;
    while index < keys.len() {
        if keys[index].is_none() {
            append(cx, result, values[index], Op::DICT_UPDATE);
            index += 1;
        } else {
            let count = keys[index..].iter().take_while(|key| key.is_some()).count();
            if count == 1 {
                let key = expr(cx, keys[index].expect("a plain entry"));
                let key = cx.pin(key);
                let value = expr(cx, values[index]);
                let (key, value) = cx.both_in_regs(key, value);
                cx.release_all(&[key, value]);
                cx.emit().abc(Op::DICT_SET, result, key.reg(), value.reg());
            } else {
                // CPython hashes a whole run only after evaluating all its pairs.
                let additions = pairs(
                    cx,
                    &keys[index..index + count],
                    &values[index..index + count],
                );
                let additions = cx.materialize_any_reg(additions);
                cx.release(additions);
                cx.emit().ad(Op::DICT_UPDATE, result, additions.reg());
            }
            index += count;
        }
    }
    ExprDesc::Temp(result)
}

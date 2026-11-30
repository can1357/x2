//! The deliberately bounded literal folding of codegen §2.2.1.

use core::hint::cold_path;

use abi::Op;
use frontend::ast::{Expr, ExprId, List, UnaryOp};

use crate::code::{ConstIdx, Constant, Int};
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::folding;

/// Folds only literals, recursively literal tuples, numeric unary operations, and binary
/// operations and subscripts of foldable operands.
pub(super) fn literal(cx: &mut Compiler<'_>, id: ExprId) -> Option<ExprDesc> {
    // Too deep to fold: lowering the expression reports the overflow.
    if cx.stack_exhausted() {
        cold_path();
        return None;
    }
    let ast = cx.ast;
    match ast[id] {
        Expr::Constant { value, .. } => Some(cx.literal(value)),
        Expr::Tuple { elts, .. } => {
            let items = items(cx, elts)?;
            Some(cx.constant(Constant::Tuple(items)))
        }
        // CPython 3.14 folds a slice whose parts are all literals (not unary expressions:
        // `a[::-1]` keeps BUILD_SLICE) into a slice constant.
        Expr::Slice { lower, upper, step } => {
            let parts = [lower, upper, step];
            if parts
                .iter()
                .flatten()
                .any(|&part| !matches!(ast[part], Expr::Constant { .. }))
            {
                return None;
            }
            let [start, stop, step] = parts.map(|part| {
                let value = part.map_or(ExprDesc::None, |part| {
                    let Expr::Constant { value, .. } = ast[part] else {
                        unreachable!("checked above")
                    };
                    cx.literal(value)
                });
                cx.konst(value).expect("a literal has a constant")
            });
            Some(cx.constant(Constant::Slice { start, stop, step }))
        }
        // CPython's flowgraph folds a constant `BINARY_OP` (arithmetic and subscripts) before
        // it folds the tuple holding it: `(1 + 2,)` is the constant `(3,)`.
        Expr::BinOp { left, op, right } => {
            let left = literal(cx, left)?;
            let left = cx.konst(left)?;
            let right = literal(cx, right)?;
            let right = cx.konst(right)?;
            let emit = &cx.unit().emit;
            let folded = folding::binary(op, emit.constant_at(left), emit.constant_at(right))?;
            Some(match folded {
                Constant::Int(value) => cx.int(value),
                other => cx.constant(other),
            })
        }
        Expr::Subscript { value, slice, .. } => {
            let object = literal(cx, value)?;
            let key = literal(cx, slice)?;
            cx.fold_subscript(object, key)
        }
        Expr::UnaryOp { op, operand } if op != UnaryOp::Not => {
            let value = literal(cx, operand)?;
            let value = cx.konst(value)?;
            let folded = match (op, cx.unit().emit.constant_at(value)) {
                (UnaryOp::UAdd, Constant::Int(value)) => return Some(cx.int(value.clone())),
                (UnaryOp::USub, Constant::Int(value)) => return Some(cx.int(value.negated())),
                (UnaryOp::Invert, Constant::Int(value)) => return Some(cx.int(invert(value))),
                (UnaryOp::UAdd, Constant::Float(_) | Constant::Complex { .. }) => {
                    return Some(ExprDesc::Const(value));
                }
                (UnaryOp::USub, Constant::Float(bits)) => Constant::float(-f64::from_bits(*bits)),
                (UnaryOp::USub, Constant::Complex { real, imag }) => {
                    Constant::complex(-f64::from_bits(*real), -f64::from_bits(*imag))
                }
                _ => return None,
            };
            Some(cx.constant(folded))
        }
        _ => None,
    }
}

/// Interns each literal element, or declines folding without emitting instructions.
pub(super) fn items(cx: &mut Compiler<'_>, elts: List<ExprId>) -> Option<Box<[ConstIdx]>> {
    let ast = cx.ast;
    ast[elts]
        .iter()
        .map(|&id| {
            let value = literal(cx, id)?;
            cx.konst(value)
        })
        .collect()
}

/// A terminal membership display can be a tuple/frozenset constant: no element
/// executes Python and no container construction is emitted at the use site.
pub(super) fn membership_literal(cx: &mut Compiler<'_>, id: ExprId) -> Option<ExprDesc> {
    let constant = match cx.ast[id] {
        Expr::List { elts, .. } => Constant::Tuple(items(cx, elts)?),
        Expr::Set { elts } => Constant::FrozenSet(items(cx, elts)?),
        _ => return None,
    };
    Some(cx.constant(constant))
}

/// A list display that is only iterated (`for x in [a, b]`) or searched (`x in [a, b]`)
/// becomes a tuple, a constant one when its items are literals, as CPython's flowgraph does
/// (`optimize_lists_and_sets`); `None` for anything else, or a display with a starred item.
pub(super) fn tuple_for_list(cx: &mut Compiler<'_>, id: ExprId) -> Option<ExprDesc> {
    let ast = cx.ast;
    let Expr::List { elts, .. } = ast[id] else {
        return None;
    };
    if ast[elts]
        .iter()
        .any(|&element| matches!(ast[element], Expr::Starred { .. }))
    {
        return None;
    }
    if let Some(items) = items(cx, elts) {
        return Some(cx.constant(Constant::Tuple(items)));
    }
    Some(super::display::sequence(cx, &ast[elts], Op::BUILD_TUPLE))
}

fn invert(value: &Int) -> Int {
    let Int::Big {
        negative,
        magnitude,
    } = value
    else {
        let Int::Small(value) = value else {
            unreachable!()
        };
        return Int::Small(!value);
    };
    let mut limbs = magnitude.to_vec();
    if *negative {
        for limb in &mut limbs {
            let (next, borrow) = limb.overflowing_sub(1);
            *limb = next;
            if !borrow {
                break;
            }
        }
        Int::from_limbs(&limbs)
    } else {
        let mut carry = true;
        for limb in &mut limbs {
            let (next, overflow) = limb.overflowing_add(1);
            *limb = next;
            carry = overflow;
            if !carry {
                break;
            }
        }
        if carry {
            limbs.push(1);
        }
        Int::from_limbs(&limbs).negated()
    }
}

//! Python expressions and condition-context lowering (codegen §2.2).

mod calls;
mod display;
mod fold;
mod strings;
mod super_attr;

use abi::{BranchSense, Op};
use frontend::ast::{BoolOp, CmpOp, Expr, ExprId, Keyword, List, Name, UnaryOp};

use crate::code::{Constant, IterSite, Location};
use crate::desc::ExprDesc;
use crate::driver::{Compiler, UnitKind};
use crate::names::Access;
use crate::operand::{Count, Flags, Label, Reg};
use crate::opflags::YIELD_VALUE;
use crate::regs::CallWindow;
use crate::{definition, stmt, warnings};

/// Lowers an expression, retaining its value in a descriptor.
pub fn expr(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc {
    if cx.stack_exhausted() {
        cx.overflow();
        return ExprDesc::None;
    }
    let ast = cx.ast;
    let location = cx.set_location(ast.span(id));
    let value = lower(cx, id);
    cx.restore_location(location);
    value
}

fn lower(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc {
    if let Some(value) = fold::literal(cx, id) {
        return value;
    }
    let ast = cx.ast;
    match ast[id] {
        Expr::Constant { value, .. } => cx.literal(value),
        Expr::Name { id, .. } => cx.load_name(id),
        Expr::Attribute { value, attr, .. } => {
            if let Some(call) = super_attr::optimizable(cx, value, attr) {
                return super_attr::load_attr(cx, call, attr);
            }
            let object = expr(cx, value);
            cx.load_attr(object, attr)
        }
        Expr::Subscript { value, slice, .. } => {
            if let Some(message) = warnings::subscripter(ast, value) {
                cx.warn(ast.span(value), &message);
            }
            if let Some(message) = warnings::index(ast, value, slice) {
                cx.warn(ast.span(value), &message);
            }
            let object = expr(cx, value);
            let object = cx.pin(object);
            let key = expr(cx, slice);
            cx.get_item(object, key)
        }
        Expr::Slice { lower, upper, step } => slice(cx, lower, upper, step),
        Expr::BinOp { left, op, right } => {
            let left = expr(cx, left);
            let left = cx.pin(left);
            let right = expr(cx, right);
            cx.binary(op, left, right)
        }
        Expr::UnaryOp { op, operand } => {
            if op == UnaryOp::Not
                && let Some((left, inverse, right)) = negatable_comparison(cx, operand)
            {
                // CPython's flowgraph rewrites `IS_OP`/`CONTAINS_OP` + `UNARY_NOT` into the
                // inverted operation: `not (x is y)` is `x is not y`, `not (x in y)` is
                // `x not in y` (their results are always bools).
                compare_warning(cx, operand);
                let location = cx.set_location(ast.span(operand));
                let left = expr(cx, left);
                let left = cx.pin(left);
                let right = fold::comparator(cx, right, inverse);
                let result = cx.compare(inverse, left, right);
                cx.restore_location(location);
                return result;
            }
            if op == UnaryOp::Not {
                // CPython's flowgraph folds `UNARY_NOT` pairs: `not not x` is `bool(x)`
                // (`TO_BOOL`), so a chain of `not`s is one truth test.
                let mut inner = operand;
                let mut negate = true;
                while let Expr::UnaryOp {
                    op: UnaryOp::Not,
                    operand: next,
                } = ast[inner]
                {
                    inner = next;
                    negate = !negate;
                }
                let value = expr(cx, inner);
                return if negate {
                    cx.unary(UnaryOp::Not, value)
                } else {
                    cx.coerce_bool(value)
                };
            }
            let operand = expr(cx, operand);
            cx.unary(op, operand)
        }
        Expr::Compare {
            left,
            ops,
            comparators,
        } => {
            compare_warning(cx, id);
            comparison(cx, left, ops, comparators)
        }
        Expr::BoolOp { op, values } => {
            let join = cx.begin_join();
            let (last, initial) = ast[values]
                .split_last()
                .expect("a boolean operation has operands");
            for &value in initial {
                let value = expr(cx, value);
                cx.join_if(&join, value, short_circuit(op));
            }
            let last = expr(cx, *last);
            cx.end_join(join, last)
        }
        Expr::IfExp { test, body, orelse } => {
            let join = cx.begin_join();
            let otherwise = cx.label();
            branch(cx, test, BranchSense::IfFalse, otherwise);
            let value = expr(cx, body);
            cx.join_exit(&join, value);
            cx.bind(otherwise);
            let value = expr(cx, orelse);
            cx.end_join(join, value)
        }
        Expr::NamedExpr { target, value } => named(cx, target, value),
        Expr::Tuple { elts, .. } => tuple_of(cx, elts),
        Expr::List { elts, .. } => display::sequence(cx, &ast[elts], Op::BUILD_LIST),
        Expr::Set { elts } => display::sequence(cx, &ast[elts], Op::BUILD_SET),
        Expr::Dict { keys, values } => display::dict(cx, &ast[keys], &ast[values]),
        Expr::JoinedStr { values } => strings::joined(cx, values),
        Expr::FormattedValue {
            value,
            conversion,
            format_spec,
        } => strings::formatted(cx, value, conversion, format_spec),
        Expr::TemplateStr { values } => strings::template(cx, values),
        Expr::Interpolation {
            value,
            str: text,
            conversion,
            format_spec,
        } => strings::interpolation(cx, value, text, conversion, format_spec),
        Expr::Call {
            func,
            args,
            keywords,
        } => {
            if let Some(message) = warnings::caller(ast, func) {
                cx.warn(ast.span(func), &message);
            }
            calls::call(cx, func, args, keywords)
        }
        Expr::Lambda { .. } => definition::lambda(cx, id),
        Expr::ListComp { .. }
        | Expr::SetComp { .. }
        | Expr::DictComp { .. }
        | Expr::GeneratorExp { .. } => definition::comprehension(cx, id),
        Expr::Await { value } => {
            let value = expr(cx, value);
            let value = cx.materialize_any_reg(value);
            cx.release(value);
            let delegate = cx.regs().alloc();
            cx.emit().ad(Op::GET_AWAITABLE, delegate, value.reg());
            cx.delegate(delegate)
        }
        Expr::YieldFrom { value } => {
            if !cx.unit().kind.is_function_like() {
                cx.fail(ast.span(id), "'yield from' outside function");
                return ExprDesc::None;
            }
            if cx.unit().kind == UnitKind::AsyncFunction {
                cx.fail(ast.span(id), "'yield from' inside async function");
                return ExprDesc::None;
            }
            let value = expr(cx, value);
            let iterator = cx.get_iter(value, IterSite::YieldFrom);
            cx.delegate(iterator.reg)
        }
        Expr::Yield { value } => {
            if !cx.unit().kind.is_function_like() {
                cx.fail(ast.span(id), "'yield' outside function");
                return ExprDesc::None;
            }
            let value = value.map_or(ExprDesc::None, |value| expr(cx, value));
            let value = cx.materialize_any_reg(value);
            cx.release(value);
            let sent = cx.regs().alloc();
            cx.emit()
                .abc(Op::YIELD, value.reg(), sent, Flags(YIELD_VALUE));
            ExprDesc::Temp(sent)
        }
        Expr::Starred { .. } => {
            cx.fail(ast.span(id), "can't use starred expression here");
            ExprDesc::None
        }
    }
}

/// Lowers the iterable of a `for` statement: a list display without starred items is built
/// as a tuple ([`fold::tuple_for_list`]).
pub fn iterable(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc {
    match fold::tuple_for_list(cx, id) {
        Some(tuple) => tuple,
        None => expr(cx, id),
    }
}

/// Lowers an expression into a fresh temporary or a reserved call-window slot.
pub fn expr_to(cx: &mut Compiler<'_>, id: ExprId, dst: Reg) {
    let value = expr(cx, id);
    // A constant or a name is loaded only now: at the expression's own position, as CPython
    // emits it (a call argument on its own line gets a line event).
    let location = cx.set_location(cx.ast.span(id));
    cx.materialize_reg(value, dst);
    cx.restore_location(location);
}

/// For a single identity or membership comparison `left op right`, its operands and the
/// inverse operation (`is` ↔ `is not`, `in` ↔ `not in`); `None` for anything else.
fn negatable_comparison(cx: &Compiler<'_>, id: ExprId) -> Option<(ExprId, CmpOp, ExprId)> {
    let ast = cx.ast;
    let Expr::Compare {
        left,
        ops,
        comparators,
    } = ast[id]
    else {
        return None;
    };
    let &[op] = &ast[ops] else {
        return None;
    };
    let inverse = match op {
        CmpOp::Is => CmpOp::IsNot,
        CmpOp::IsNot => CmpOp::Is,
        CmpOp::In => CmpOp::NotIn,
        CmpOp::NotIn => CmpOp::In,
        _ => return None,
    };
    Some((left, inverse, ast[comparators][0]))
}

/// `codegen_check_compare`: warns once per comparison about `is` with a literal.
fn compare_warning(cx: &mut Compiler<'_>, id: ExprId) {
    if let Some(message) = warnings::compare(cx.ast, id) {
        cx.warn(cx.ast.span(id), &message);
    }
}

/// Jumps directly when an expression's truth matches `sense`, without boxing a boolean.
pub fn branch(cx: &mut Compiler<'_>, id: ExprId, sense: BranchSense, target: Label) {
    if cx.stack_exhausted() {
        cx.overflow();
        return;
    }
    let ast = cx.ast;
    let location = cx.set_location(ast.span(id));
    match ast[id] {
        Expr::UnaryOp {
            op: UnaryOp::Not,
            operand,
        } => branch(cx, operand, flipped(sense), target),
        Expr::BoolOp { op, values } => {
            let (last, initial) = ast[values]
                .split_last()
                .expect("a boolean operation has operands");
            if short_circuit(op) == sense {
                for &value in &ast[values] {
                    branch(cx, value, sense, target);
                }
            } else {
                let done = cx.label();
                for &value in initial {
                    branch(cx, value, flipped(sense), done);
                }
                branch(cx, *last, sense, target);
                cx.bind(done);
            }
        }
        Expr::Compare {
            left,
            ops,
            comparators,
        } => {
            compare_warning(cx, id);
            branch_comparison(cx, left, ops, comparators, sense, target);
        }
        Expr::IfExp { test, body, orelse } => {
            let otherwise = cx.label();
            let done = cx.label();
            branch(cx, test, BranchSense::IfFalse, otherwise);
            branch(cx, body, sense, target);
            // CPython's jump over the `else` arm has no position (`NO_LOCATION`).
            let location = cx.emit().set_location(Location::NONE);
            cx.jump(done);
            cx.emit().set_location(location);
            cx.bind(otherwise);
            branch(cx, orelse, sense, target);
            cx.bind(done);
        }
        _ => {
            let value = expr(cx, id);
            cx.branch_truth(value, sense, target);
        }
    }
    cx.restore_location(location);
}

/// Stages positionals, an optional injected name and keywords, then finishes the call.
pub fn call_args(
    cx: &mut Compiler<'_>,
    call: CallWindow,
    args: List<ExprId>,
    injected: Option<Name>,
    keywords: List<Keyword>,
) -> ExprDesc {
    calls::arguments(cx, call, args, injected, keywords)
}

/// Builds a tuple, folding recursively literal elements into one constant.
pub fn tuple_of(cx: &mut Compiler<'_>, elts: List<ExprId>) -> ExprDesc {
    if let Some(items) = fold::items(cx, elts) {
        return cx.constant(Constant::Tuple(items));
    }
    let ast = cx.ast;
    display::sequence(cx, &ast[elts], Op::BUILD_TUPLE)
}

fn named(cx: &mut Compiler<'_>, target: ExprId, value: ExprId) -> ExprDesc {
    let ast = cx.ast;
    let Expr::Name { id, .. } = ast[target] else {
        unreachable!("walrus targets are names")
    };
    let value = expr(cx, value);
    if let Access::Fast(slot) = cx.resolve(id).access {
        stmt::store(cx, target, value);
        ExprDesc::Slot(slot)
    } else {
        let value = cx.materialize_next_reg(value);
        stmt::store(cx, target, ExprDesc::Slot(value));
        ExprDesc::Temp(value)
    }
}

fn slice(
    cx: &mut Compiler<'_>,
    lower: Option<ExprId>,
    upper: Option<ExprId>,
    step: Option<ExprId>,
) -> ExprDesc {
    let start = cx.regs().top();
    let bounds = [lower, upper, step];
    let count = if step.is_some() { 3 } else { 2 };
    for &bound in &bounds[..count] {
        let dst = cx.regs().alloc();
        if let Some(bound) = bound {
            expr_to(cx, bound, dst);
        } else {
            cx.materialize_reg(ExprDesc::None, dst);
        }
    }
    cx.regs().release_to(start);
    ExprDesc::Reloc(
        cx.emit()
            .abc(Op::BUILD_SLICE, Reg::PENDING, start, Count(count as u32)),
    )
}

fn comparison(
    cx: &mut Compiler<'_>,
    left: ExprId,
    ops: List<CmpOp>,
    comparators: List<ExprId>,
) -> ExprDesc {
    let ast = cx.ast;
    if ast[ops].len() == 1 {
        let left = expr(cx, left);
        let left = cx.pin(left);
        let right = fold::comparator(cx, ast[comparators][0], ast[ops][0]);
        return cx.compare(ast[ops][0], left, right);
    }
    let join = cx.begin_join();
    let mut left = expr(cx, left);
    left = cx.pin(left);
    let last = ast[ops].len() - 1;
    for (index, (&op, &id)) in ast[ops].iter().zip(&ast[comparators]).enumerate() {
        let right = if index == last {
            fold::comparator(cx, id, op)
        } else {
            expr(cx, id)
        };
        let right = cx.pin(right);
        let result = cx.compare(op, borrowed(left), borrowed(right));
        if index == last {
            let result = cx.end_join(join, result);
            cx.release_all(&[left, right]);
            return result;
        }
        cx.join_if(&join, result, BranchSense::IfFalse);
        left = retain_right(cx, left, right);
    }
    unreachable!("a comparison has at least one operator")
}

fn branch_comparison(
    cx: &mut Compiler<'_>,
    left: ExprId,
    ops: List<CmpOp>,
    comparators: List<ExprId>,
    sense: BranchSense,
    target: Label,
) {
    let ast = cx.ast;
    let last = ast[ops].len() - 1;
    let failed = (sense == BranchSense::IfTrue && last != 0).then(|| cx.label());
    let mut left = expr(cx, left);
    left = cx.pin(left);
    for (index, (&op, &id)) in ast[ops].iter().zip(&ast[comparators]).enumerate() {
        let right = if index == last {
            fold::comparator(cx, id, op)
        } else {
            expr(cx, id)
        };
        let right = cx.pin(right);
        if index == last {
            cx.branch_compare(op, borrowed(left), borrowed(right), sense, target);
            cx.release_all(&[left, right]);
        } else {
            cx.branch_compare(
                op,
                borrowed(left),
                borrowed(right),
                BranchSense::IfFalse,
                failed.unwrap_or(target),
            );
            left = retain_right(cx, left, right);
        }
    }
    if let Some(failed) = failed {
        cx.bind(failed);
    }
}

const fn borrowed(value: ExprDesc) -> ExprDesc {
    match value {
        ExprDesc::Temp(reg) => ExprDesc::Slot(reg),
        other => other,
    }
}

fn retain_right(cx: &mut Compiler<'_>, left: ExprDesc, right: ExprDesc) -> ExprDesc {
    if let ExprDesc::Temp(old) = left {
        if let ExprDesc::Temp(new) = right {
            cx.emit().ad(Op::MOVE, old, new);
            cx.regs().free(new);
            return ExprDesc::Temp(old);
        }
        cx.regs().free(old);
    }
    right
}

const fn short_circuit(op: BoolOp) -> BranchSense {
    match op {
        BoolOp::And => BranchSense::IfFalse,
        BoolOp::Or => BranchSense::IfTrue,
    }
}

const fn flipped(sense: BranchSense) -> BranchSense {
    match sense {
        BranchSense::IfTrue => BranchSense::IfFalse,
        BranchSense::IfFalse => BranchSense::IfTrue,
    }
}

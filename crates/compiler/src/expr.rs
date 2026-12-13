//! Python expressions and condition-context lowering (codegen §2.2).

mod calls;
mod display;
mod fold;
mod strings;
mod super_attr;

use core::hint::cold_path;

use abi::{BranchSense, Op};
use frontend::ast::{BoolOp, CmpOp, Expr, ExprId, Keyword, List, Name, UnaryOp};

use crate::code::{Constant, IterSite, Location};
use crate::desc::{ExprDesc, JoinBuilder};
use crate::driver::{Compiler, UnitKind};
use crate::names::Access;
use crate::operand::{Count, Flags, Label, Reg};
use crate::opflags::YIELD_VALUE;
use crate::regs::CallWindow;
use crate::{definition, stmt, warnings};

/// Lowers an expression, retaining its value in a descriptor.
pub fn expr(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc {
    operand(cx, id, None, false)
}

/// Evaluates `id`, snapshotting `earlier` (a borrowed local) before the first
/// possibly effectful operation. Folded literals and fast-name reads need no copy.
/// A terminal membership comparator may fold a list/set into an immutable constant.
fn operand(
    cx: &mut Compiler<'_>,
    id: ExprId,
    earlier: Option<&mut ExprDesc>,
    membership: bool,
) -> ExprDesc {
    if cx.stack_exhausted() {
        cold_path();
        cx.overflow();
        return ExprDesc::None;
    }
    let ast = cx.ast;
    let location = cx.set_location(ast.span(id));
    let literal = fold::literal(cx, id).or_else(|| {
        if membership {
            fold::membership_literal(cx, id)
        } else {
            None
        }
    });
    let value = if let Some(literal) = literal {
        literal
    } else if let Expr::Name { id: name, .. } = ast[id] {
        if &ast[name] == "__debug__" {
            ExprDesc::Bool(cx.optimize() == 0)
        } else {
            let resolved = cx.resolve(name);
            if let Some(first) = earlier
                && !matches!(resolved.access, Access::Fast(_))
            {
                snapshot_before(cx, first, location);
            }
            cx.load_resolved(resolved)
        }
    } else {
        if let Some(first) = earlier
            && !inert_slice(cx, id)
        {
            snapshot_before(cx, first, location);
        }
        if membership
            && let Expr::List { elts, .. } = ast[id]
            && !ast[elts].iter().any(|&elt| matches!(ast[elt], Expr::Starred { .. }))
        {
            display::sequence(cx, &ast[elts], Op::BUILD_TUPLE)
        } else {
            lower(cx, id)
        }
    };
    cx.restore_location(location);
    value
}

/// Slice construction does not apply `__index__`: constant and fast-local bounds
/// are only staged. Calls, computed bounds and namespace lookups are not inert.
fn inert_slice(cx: &Compiler<'_>, id: ExprId) -> bool {
    let Expr::Slice { lower, upper, step } = cx.ast[id] else {
        return false;
    };
    [lower, upper, step].into_iter().flatten().all(|bound| {
        match cx.ast[bound] {
            Expr::Constant { .. } => true,
            Expr::Name { id, .. } => matches!(cx.resolve(id).access, Access::Fast(_)),
            _ => false,
        }
    })
}

/// Attribute the snapshot to the enclosing operation, not the right operand:
/// a line event on entry to the latter should see the snapshot already taken.
fn snapshot_before(cx: &mut Compiler<'_>, value: &mut ExprDesc, location: Location) {
    let next = cx.emit().set_location(location);
    *value = ExprDesc::Temp(cx.materialize_next_reg(*value));
    cx.restore_location(next);
}

fn lower(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc {
    let ast = cx.ast;
    match ast[id] {
        // The stack-budget check in the speculative folder may decline even a literal.
        Expr::Constant { value, .. } => cx.literal(value),
        Expr::Name { .. } => unreachable!("handled by operand"),
        Expr::Attribute { value, attr, .. } => {
            if let Some(call) = super_attr::optimizable(cx, value, attr) {
                return super_attr::load_attr(cx, call, attr);
            }
            let object = expr(cx, value);
            cx.load_attr(object, attr)
        }
        Expr::Subscript { value, slice, .. } => {
            if let Expr::Name { id, .. } = ast[value]
                && let Some(tuple) = cx.virtual_tuple(id)
                && let Some(index) = crate::scan::index(ast, slice)
            {
                cx.check_virtual_read(tuple);
                let component = tuple.first + index.rem_euclid(tuple.len as i32) as u32;
                return ExprDesc::Reloc(cx.emit().ad(Op::MOVE, Reg::PENDING, Reg::new(component)));
            }
            if let Some(message) = warnings::subscripter(ast, value) {
                cx.warn(ast.span(value), &message);
            }
            if let Some(message) = warnings::index(ast, value, slice) {
                cold_path();
                cx.warn(ast.span(value), &message);
            }
            let object = expr(cx, value);
            let (object, key) = operands(cx, object, slice, false);
            cx.get_item(object, key)
        }
        Expr::Slice { lower, upper, step } => slice(cx, lower, upper, step),
        Expr::BinOp { left, op, right } => {
            let left = expr(cx, left);
            let (left, right) = operands(cx, left, right, false);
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
                let result = terminal_comparison(cx, inverse, left, right, None);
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
            cx.join_exit(&join, value, Some(Location::NONE));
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
                cold_path();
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
                cold_path();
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
                cold_path();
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
        cold_path();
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

/// A pending result is placed first; a borrowed local can stay in its slot until
/// `operand` knows whether evaluating the right operand can overwrite it.
fn operands(
    cx: &mut Compiler<'_>,
    left: ExprDesc,
    id: ExprId,
    membership: bool,
) -> (ExprDesc, ExprDesc) {
    let mut left = pin_operand(cx, left);
    let earlier = matches!(left, ExprDesc::Slot(_)).then_some(&mut left);
    let right = operand(cx, id, earlier, membership);
    (left, right)
}

fn pin_operand(cx: &mut Compiler<'_>, value: ExprDesc) -> ExprDesc {
    match value {
        slot @ ExprDesc::Slot(_) => slot,
        other => cx.pin(other),
    }
}

enum ComparisonRight<'a> {
    Value(ExprDesc),
    MembershipDisplay(&'a [ExprId]),
}

/// Only the last comparator can disappear: a middle comparator is also the
/// left operand of the next link and that link can observe the container.
fn terminal_operands<'a>(
    cx: &mut Compiler<'a>,
    op: CmpOp,
    left: ExprDesc,
    id: ExprId,
) -> (ExprDesc, ComparisonRight<'a>) {
    let membership = matches!(op, CmpOp::In | CmpOp::NotIn);
    let ast = cx.ast;
    if membership
        && let Expr::Tuple { elts, .. } | Expr::List { elts, .. } = ast[id]
        && (1..=8).contains(&ast[elts].len())
        && !ast[elts]
            .iter()
            .any(|&item| matches!(ast[item], Expr::Starred { .. }))
    {
        let left = pin_operand(cx, left);
        let right = if let Some(items) = fold::items(cx, elts) {
            ComparisonRight::Value(cx.constant(Constant::Tuple(items)))
        } else {
            ComparisonRight::MembershipDisplay(&ast[elts])
        };
        return (left, right);
    }
    let (left, right) = operands(cx, left, id, membership);
    (left, ComparisonRight::Value(right))
}

/// Tests a staged display in order, as sequence containment does: identity
/// first, then the truth of `item == needle` with the item on the left. Returns
/// the instruction index of the chain, which the caller records as a membership
/// region once its result is placed.
fn branch_membership_display(
    cx: &mut Compiler<'_>,
    needle: ExprDesc,
    items: &[ExprId],
    sense: BranchSense,
    target: Label,
) -> u32 {
    // All values must survive later element evaluation and any earlier equality
    // callbacks, which can rebind their source locals through frame.f_locals.
    let needle = keep_middle(cx, needle);
    let start = cx.regs().top();
    for &item in items {
        let dst = cx.regs().alloc();
        expr_to(cx, item, dst);
    }

    let matched = if sense == BranchSense::IfTrue {
        target
    } else {
        cx.label()
    };
    let chain = cx.emit().position();
    for index in 0..items.len() {
        let item = ExprDesc::Slot(start.offset(index as u32));
        cx.branch_compare(
            CmpOp::Is,
            item,
            borrowed(needle),
            BranchSense::IfTrue,
            matched,
        );
        let (sense, target) = if index + 1 == items.len() {
            (sense, target)
        } else {
            (BranchSense::IfTrue, matched)
        };
        cx.branch_compare(CmpOp::Eq, item, borrowed(needle), sense, target);
    }
    if sense == BranchSense::IfFalse {
        cx.bind(matched);
    }

    cx.regs().release_to(start);
    cx.release(needle);
    chain
}

fn terminal_comparison(
    cx: &mut Compiler<'_>,
    op: CmpOp,
    left: ExprDesc,
    id: ExprId,
    join: Option<JoinBuilder>,
) -> ExprDesc {
    let (left, right) = terminal_operands(cx, op, left, id);
    match right {
        ComparisonRight::Value(right) => {
            let result = cx.compare(op, left, right);
            if let Some(join) = join {
                cx.end_join(join, result)
            } else {
                result
            }
        }
        ComparisonRight::MembershipDisplay(items) => {
            let matched = cx.label();
            let chain = branch_membership_display(cx, left, items, BranchSense::IfTrue, matched);
            let join = join.unwrap_or_else(|| cx.begin_join());
            let negated = op == CmpOp::NotIn;
            cx.join_exit(&join, ExprDesc::Bool(negated), None);
            cx.bind(matched);
            let result = cx.end_join(join, ExprDesc::Bool(!negated));
            cx.emit().membership(chain, items.len() as u32, negated, false);
            result
        }
    }
}

/// A middle operand survives both a potentially effectful comparison/truth test and
/// evaluation of the next operand. Re-read neither the expression nor its local slot.
fn keep_middle(cx: &mut Compiler<'_>, value: ExprDesc) -> ExprDesc {
    if let ExprDesc::Slot(_) = value {
        ExprDesc::Temp(cx.materialize_next_reg(value))
    } else {
        cx.pin(value)
    }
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
        return terminal_comparison(cx, ast[ops][0], left, ast[comparators][0], None);
    }
    let join = cx.begin_join();
    let mut left = expr(cx, left);
    let last = ast[ops].len() - 1;
    for (index, (&op, &id)) in ast[ops].iter().zip(&ast[comparators]).enumerate() {
        if index == last {
            return terminal_comparison(cx, op, left, id, Some(join));
        }
        let (pinned, right) = operands(cx, left, id, false);
        left = pinned;
        let right = keep_middle(cx, right);
        let result = cx.compare(op, borrowed(left), borrowed(right));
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
    for (index, (&op, &id)) in ast[ops].iter().zip(&ast[comparators]).enumerate() {
        if index == last {
            let (left, right) = terminal_operands(cx, op, left, id);
            match right {
                ComparisonRight::Value(right) => cx.branch_compare(op, left, right, sense, target),
                ComparisonRight::MembershipDisplay(items) => {
                    let sense = if op == CmpOp::NotIn {
                        flipped(sense)
                    } else {
                        sense
                    };
                    let chain = branch_membership_display(cx, left, items, sense, target);
                    cx.emit()
                        .membership(chain, items.len() as u32, op == CmpOp::NotIn, true);
                }
            }
        } else {
            let (pinned, right) = operands(cx, left, id, false);
            left = pinned;
            let right = keep_middle(cx, right);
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

//! Statement lowering, assignment targets and rotated Python control flow.

use abi::{BranchSense, Op};
use frontend::ast::{Alias, Expr, ExprId, List, Name, Operator, PyStr, Stmt, StmtId};
use frontend::scope::ScopeFlags;

use crate::code::{CodeFlags, Constant, Int, Intrinsic, IterSite, Location};
use crate::desc::ExprDesc;
use crate::driver::{BlockKind, Compiler, UnitKind};
use crate::names::Access;
use crate::operand::{Count, Flags, Reg};
use crate::opflags::{
    ASSERT_NO_MESSAGE, IMPORT_EAGER, IMPORT_LAZY, IMPORT_LEVEL_SHIFT, IMPORT_PLAIN,
};
use crate::{definition, exception, expr, pattern, warnings};

/// Lowers statements in source order, preserving their source positions.
pub fn body(cx: &mut Compiler<'_>, stmts: List<StmtId>) {
    unit_body(cx, stmts, false);
}

/// Lowers the body of a module, class or function: [`body`] without its first statement when
/// `docstring` says it is the unit's docstring, which the unit stores or drops but never
/// executes, so it marks no line. As in CPython, a module or class skips a leading string
/// literal at every optimization level, a function only while it keeps docstrings (at `-OO`
/// the string is a constant expression statement and marks its line).
pub fn unit_body(cx: &mut Compiler<'_>, stmts: List<StmtId>, docstring: bool) {
    let ast = cx.ast;
    let statements = &ast[stmts][usize::from(docstring)..];
    for (i, &stmt) in statements.iter().enumerate() {
        statement(cx, stmt, statements.get(i + 1).copied());
    }
}

/// Assigns a value to any Python assignment target, consuming the descriptor.
pub fn store(cx: &mut Compiler<'_>, target: ExprId, value: ExprDesc) {
    let ast = cx.ast;
    let location = cx.set_location(ast.span(target));
    match ast[target] {
        Expr::Name { id, .. } => {
            cx.store_name(id, value);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_name_write(id);
            }
        }
        Expr::Attribute {
            value: object,
            attr,
            ..
        } => {
            let value = cx.pin(value);
            let object_value = expr::expr(cx, object);
            cx.store_attr(object_value, attr, value);
            cx.note_attribute_store(object, attr);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_expr_mutation(object);
            }
        }
        Expr::Subscript {
            value: object_expr,
            slice,
            ..
        } => {
            let value = cx.pin(value);
            let object = expr::expr(cx, object_expr);
            let object = cx.pin(object);
            let key = expr::expr(cx, slice);
            cx.store_item(object, key, value);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_expr_mutation(object_expr);
            }
        }
        Expr::Tuple { elts, .. } | Expr::List { elts, .. } => unpack_store(cx, target, elts, value),
        Expr::Starred { .. } => {
            cx.fail(
                ast.span(target),
                "starred assignment target must be in a list or tuple",
            );
            cx.discard(value);
        }
        _ => {
            cx.fail(ast.span(target), "can't assign to expression");
            cx.discard(value);
        }
    }
    cx.restore_location(location);
}

fn statement(cx: &mut Compiler<'_>, stmt: StmtId, next: Option<StmtId>) {
    let ast = cx.ast;
    cx.set_location(ast.span(stmt));
    if marks_line(cx, stmt) {
        cx.emit().line_nop();
    }
    match ast[stmt] {
        Stmt::Expr { value } => expression_statement(cx, value),
        Stmt::Assign { targets, value } => assign(cx, targets, value, next),
        Stmt::AugAssign { target, op, value } => augmented(cx, target, op, value),
        Stmt::AnnAssign { .. } => annotated(cx, stmt),
        Stmt::Delete { targets } => {
            for &target in &ast[targets] {
                delete(cx, target);
            }
        }
        Stmt::Assert { test, msg } => assertion(cx, stmt, test, msg),
        Stmt::Return { value } => return_statement(cx, stmt, value),
        Stmt::Import { names, is_lazy } => imports(cx, names, is_lazy),
        Stmt::ImportFrom {
            module,
            names,
            level,
            is_lazy,
        } => import_from(cx, module, names, level, is_lazy),
        Stmt::If {
            test,
            body: suite,
            orelse,
        } => if_statement(cx, test, suite, orelse),
        Stmt::While {
            test,
            body: suite,
            orelse,
        } => while_statement(cx, test, suite, orelse),
        Stmt::For {
            target,
            iter,
            body: suite,
            orelse,
        } => for_statement(cx, target, iter, suite, orelse),
        Stmt::AsyncFor {
            target,
            iter,
            body: suite,
            orelse,
        } => async_for(cx, target, iter, suite, orelse),
        Stmt::Break | Stmt::Continue => loop_exit(cx, stmt),
        Stmt::FunctionDef { .. } | Stmt::AsyncFunctionDef { .. } => {
            definition::function_def(cx, stmt);
        }
        Stmt::ClassDef { .. } => definition::class_def(cx, stmt),
        Stmt::TypeAlias { .. } => definition::type_alias(cx, stmt),
        Stmt::Try { .. } | Stmt::TryStar { .. } => exception::try_stmt(cx, stmt),
        Stmt::With { .. } | Stmt::AsyncWith { .. } => exception::with_stmt(cx, stmt),
        Stmt::Raise { .. } => exception::raise_stmt(cx, stmt),
        Stmt::Match { .. } => pattern::match_stmt(cx, stmt),
        Stmt::Global { .. } | Stmt::Nonlocal { .. } | Stmt::Pass => {}
    }
}

/// Whether `stmt` starts with a line marker (`NOP`): the statements that can leave their line
/// without an instruction, exactly where CPython keeps a `NOP` (`pass`, a constant expression
/// statement, `try:`, an `if` or `while` whose test is a constant), or a `LOAD_FAST`/`POP_TOP`
/// x2 does not need (a name expression statement). The emitter drops a marker whose
/// neighbour is on the same line.
fn marks_line(cx: &Compiler<'_>, stmt: StmtId) -> bool {
    let ast = cx.ast;
    match ast[stmt] {
        Stmt::Pass | Stmt::Try { .. } | Stmt::TryStar { .. } => true,
        // A name may load nothing (a bound local is already in its register).
        Stmt::Expr { value } => {
            matches!(ast[value], Expr::Constant { .. } | Expr::Name { .. })
                && !(cx.interactive() && cx.unit().kind == UnitKind::Module)
        }
        // Every literal has a known truth value: the test folds away.
        Stmt::If { test, .. } | Stmt::While { test, .. } => {
            matches!(ast[test], Expr::Constant { .. })
        }
        _ => false,
    }
}

fn expression_statement(cx: &mut Compiler<'_>, value: ExprId) {
    if cx.interactive() && cx.unit().kind == UnitKind::Module {
        let mut call = cx.open_call();
        let display = cx.constant(Constant::Intrinsic(Intrinsic::PrintExpr));
        cx.materialize_reg(display, call.callee());
        let arg = cx.call_arg(&mut call);
        expr::expr_to(cx, value, arg);
        let result = cx.finish_call(call, &[]);
        cx.discard(result);
    } else if !matches!(cx.ast[value], Expr::Constant { .. }) {
        let joins = ends_at_join(cx, value);
        let value = expr::expr(cx, value);
        cx.discard(value);
        if joins
            && matches!(
                cx.emit().last_op(),
                Some(Op::CALL | Op::CALL_KW | Op::CALL_METHOD | Op::CALL_EX)
            )
            && cx.emit().jumped_to_here()
        {
            // CPython discards the value of an `and`/`or`/conditional expression at their
            // join, where its `POP_TOP` has no line: the instruction after a call that ends
            // the last arm is not on the call's line, so `breakpoint()` there stops on the
            // next line (the tracer's event for a call's consumer, `trace::instruction_events`).
            let location = cx.emit().set_location(Location::NONE);
            cx.emit().ad(Op::NOP, (), ());
            cx.restore_location(location);
        }
    }
}

/// Whether CPython's code for the expression `value` ends at a join a jump enters: an
/// `and`/`or` with a value before the last that is not a constant, or a conditional
/// expression whose test is not one (CPython folds branches on constants away).
fn ends_at_join(cx: &Compiler<'_>, value: ExprId) -> bool {
    let ast = cx.ast;
    let constant = |id: ExprId| matches!(ast[id], Expr::Constant { .. });
    match ast[value] {
        Expr::BoolOp { values, .. } => ast[values]
            .split_last()
            .is_some_and(|(_, rest)| !rest.iter().all(|&id| constant(id))),
        Expr::IfExp { test, .. } => !constant(test),
        _ => false,
    }
}

fn assign(cx: &mut Compiler<'_>, targets: List<ExprId>, value: ExprId, next: Option<StmtId>) {
    let ast = cx.ast;
    if let [target] = ast[targets]
        && virtual_assign(cx, target, value)
    {
        return;
    }
    // Opt in only the empty local display immediately followed by a literal-key store
    // to that local. This is a capacity hint, NOT a fused store: arbitrary RHS calls,
    // rebinding the receiver, or replacing a key constant still run the original ops.
    if let Expr::Dict { keys, .. } = ast[value]
        && keys.is_empty()
        && let [target] = ast[targets]
        && let Expr::Name { id, .. } = ast[target]
        && let Some(Stmt::Assign { targets: stores, .. }) = next.map(|stmt| &ast[stmt])
        && let [item] = ast[*stores]
        && let Expr::Subscript { value: receiver, slice, .. } = ast[item]
        && matches!(ast[receiver], Expr::Name { id: other, .. } if ast[other] == ast[id])
        && let Expr::Constant { value: key, .. } = ast[slice]
        && let frontend::ast::Constant::Str(key) = ast.constant(key)
        && crate::cache::interned_literal(key.as_bytes())
        && let Access::Fast(slot) = cx.resolve(id).access
    {
        let location = cx.set_location(ast.span(value));
        let empty = cx.emit().constant(Constant::DictShape(Box::new([])));
        let build = cx.emit().abcx(Op::BUILD_DICT_SHAPE, Reg::PENDING, slot, Count(0), empty);
        cx.restore_location(location);
        store(cx, target, ExprDesc::Reloc(build));
        return;
    }
    if let [target] = ast[targets]
        && let Expr::Name { id, .. } = ast[target]
        && let Expr::IfExp { test, body, orelse } = ast[value]
        && let Access::Fast(slot) = cx.resolve(id).access
    {
        // `x = a if c else b` writes `x` as each arm's last instruction (no join temporary):
        // the test and the arm are evaluated before the write, and nothing after it can raise.
        let location = cx.set_location(ast.span(value));
        let otherwise = cx.label();
        let end = cx.label();
        expr::branch(cx, test, BranchSense::IfFalse, otherwise);
        expr::expr_to(cx, body, slot);
        // CPython's jump over the `else` arm has no position (`NO_LOCATION`).
        let arm = cx.emit().set_location(Location::NONE);
        cx.jump(end);
        cx.emit().set_location(arm);
        cx.bind(otherwise);
        expr::expr_to(cx, orelse, slot);
        cx.bind(end);
        cx.restore_location(location);
        return;
    }
    if let [target] = ast[targets] {
        if let (Expr::Tuple { elts: left, .. }, Expr::Tuple { elts: right, .. }) =
            (ast[target], ast[value])
            && left.len() == right.len()
            && ast[left]
                .iter()
                .chain(&ast[right])
                .all(|&id| !matches!(ast[id], Expr::Starred { .. }))
        {
            parallel_assign(cx, left, right);
            return;
        }
        let value_span = ast.span(value);
        let value = expr::expr(cx, value);
        // A literal assigned to a non-local name is loaded where the store needs it; CPython
        // loads it at its own position (the store keeps the target's), as `co_positions` and
        // code equality see.
        let value = if let Expr::Name { id, .. } = ast[target]
            && !matches!(cx.resolve(id).access, Access::Fast(_))
            && matches!(
                value,
                ExprDesc::None | ExprDesc::Bool(_) | ExprDesc::SmallInt(_) | ExprDesc::Const(_)
            ) {
            let location = cx.set_location(value_span);
            let value = cx.materialize_any_reg(value);
            cx.restore_location(location);
            value
        } else {
            value
        };
        store(cx, target, value);
        return;
    }
    let value = expr::expr(cx, value);
    let value = cx.materialize_next_reg(value);
    for &target in &ast[targets] {
        store(cx, target, ExprDesc::Slot(value));
    }
    cx.regs().free(value);
}

fn virtual_assign(cx: &mut Compiler<'_>, target: ExprId, value: ExprId) -> bool {
    let ast = cx.ast;
    if let Expr::Name { id, .. } = ast[target]
        && let Some(tuple) = cx.virtual_tuple(id)
        && let Expr::Tuple { elts, .. } = ast[value]
    {
        let values = cx.regs().top();
        for &elt in &ast[elts] {
            let dst = cx.regs().alloc();
            expr::expr_to(cx, elt, dst);
        }
        let location = cx.set_location(ast.span(target));
        // Component zero publishes the binding; no earlier move makes an unbound local visible.
        for index in (0..tuple.len).rev() {
            cx.emit().ad(Op::MOVE, Reg::new(tuple.first + index), values.offset(index));
        }
        cx.restore_location(location);
        cx.regs().release_to(values);
        return true;
    }
    if let Expr::Name { id, .. } = ast[value]
        && let Some(tuple) = cx.virtual_tuple(id)
        && let Expr::Tuple { elts, .. } | Expr::List { elts, .. } = ast[target]
    {
        cx.check_virtual_read(tuple);
        let mark = cx.regs().top();
        let values = cx.regs().reserve(tuple.len);
        let location = cx.set_location(ast.span(value));
        for index in 0..tuple.len {
            cx.emit().ad(Op::MOVE, values.offset(index), Reg::new(tuple.first + index));
        }
        cx.restore_location(location);
        for (index, &elt) in ast[elts].iter().enumerate() {
            store(cx, elt, ExprDesc::Slot(values.offset(index as u32)));
        }
        cx.regs().release_to(mark);
        return true;
    }
    false
}

/// `t1, …, tn = e1, …, en`: every value is evaluated before any target is assigned.
///
/// When the targets are distinct fast locals no store can raise, so the order of the stores
/// is unobservable: the last value is computed straight into its target, and an earlier value
/// that is a local read in place (one no later store or the direct write can change) is
/// stored from where it is. `a, b = b, a` is `MOVE t, b; MOVE b, a; MOVE a, t`.
fn parallel_assign(cx: &mut Compiler<'_>, left: List<ExprId>, right: List<ExprId>) {
    let ast = cx.ast;
    let locals = distinct_locals(cx, left);
    let mark = cx.regs().top();
    let mut values = Vec::with_capacity(ast[right].len());
    for (index, &item) in ast[right].iter().enumerate() {
        let Some(locals) = locals.as_deref() else {
            let slot = cx.regs().alloc();
            expr::expr_to(cx, item, slot);
            values.push(ExprDesc::Slot(slot));
            continue;
        };
        let last = locals.len() - 1;
        if index == last {
            expr::expr_to(cx, item, locals[last]);
            continue;
        }
        let value = expr::expr(cx, item);
        let value = match cx.pin(value) {
            // A local stays where it is unless the direct write or an earlier store changes it.
            ExprDesc::Slot(reg) if locals[..index].contains(&reg) || reg == locals[last] => {
                let slot = cx.regs().alloc();
                cx.materialize_reg(ExprDesc::Slot(reg), slot);
                ExprDesc::Slot(slot)
            }
            // A pinned temporary is released with the others at the end, not by its store.
            ExprDesc::Temp(reg) => ExprDesc::Slot(reg),
            // Literals and untouched locals are stored from where they are.
            pinned => pinned,
        };
        values.push(value);
    }
    for (&target, value) in ast[left].iter().zip(values) {
        store(cx, target, value);
    }
    cx.regs().release_to(mark);
}

/// The slots of `targets` when every one is a fast local and no two are the same.
fn distinct_locals(cx: &Compiler<'_>, targets: List<ExprId>) -> Option<Vec<Reg>> {
    let ast = cx.ast;
    let mut locals = Vec::with_capacity(ast[targets].len());
    for &target in &ast[targets] {
        let Expr::Name { id, .. } = ast[target] else {
            return None;
        };
        let Access::Fast(reg) = cx.resolve(id).access else {
            return None;
        };
        if locals.contains(&reg) {
            return None;
        }
        locals.push(reg);
    }
    Some(locals)
}

fn unpack_store(cx: &mut Compiler<'_>, target: ExprId, elts: List<ExprId>, value: ExprDesc) {
    let ast = cx.ast;
    let mut star = None;
    for (index, &element) in ast[elts].iter().enumerate() {
        if matches!(ast[element], Expr::Starred { .. }) {
            if star.is_some() {
                cx.fail(
                    ast.span(target),
                    "multiple starred expressions in assignment",
                );
                cx.discard(value);
                return;
            }
            // `unpack_helper`: CPython's `UNPACK_EX` packs both counts into one oparg
            // (at most 255 before the star, fewer than `INT_MAX >> 8` after it).
            if index >= 1 << 8 || ast[elts].len() - index > 0x7f_ffff {
                cx.fail(
                    ast.span(target),
                    "too many expressions in star-unpacking assignment",
                );
                cx.discard(value);
                return;
            }
            star = Some(index);
        }
    }
    let value = cx.materialize_any_reg(value);
    cx.release(value);
    if star.is_none()
        && let Some(first) = consecutive_locals(cx, elts)
    {
        // UNPACK writes its window only after fetching every item, so unpacking straight
        // into the targets assigns none of them when it fails, as CPython's stores would.
        cx.emit()
            .abc(Op::UNPACK, first, value.reg(), Count(elts.len() as u32));
        return;
    }
    let mark = cx.regs().top();
    let window = cx.regs().reserve(elts.len() as u32);
    if let Some(star) = star {
        cx.emit().abcx(
            Op::UNPACK_EX,
            window,
            value.reg(),
            Count(star as u32),
            Count((elts.len() - star - 1) as u32),
        );
    } else {
        cx.emit()
            .abc(Op::UNPACK, window, value.reg(), Count(elts.len() as u32));
    }
    for (index, &target) in ast[elts].iter().enumerate() {
        let target = match ast[target] {
            Expr::Starred { value, .. } => value,
            _ => target,
        };
        store(cx, target, ExprDesc::Slot(window.offset(index as u32)));
    }
    cx.regs().release_to(mark);
}

/// The first slot when every target is a distinct fast local and their slots are consecutive
/// in target order, so one `UNPACK` can write them all.
fn consecutive_locals(cx: &Compiler<'_>, elts: List<ExprId>) -> Option<Reg> {
    let ast = cx.ast;
    let mut first = None;
    for (index, &element) in ast[elts].iter().enumerate() {
        let Expr::Name { id, .. } = ast[element] else {
            return None;
        };
        let Access::Fast(reg) = cx.resolve(id).access else {
            return None;
        };
        let first = *first.get_or_insert(reg);
        if reg != first.offset(index as u32) {
            return None;
        }
    }
    first
}

fn augmented(cx: &mut Compiler<'_>, target: ExprId, op: Operator, rhs: ExprId) {
    let ast = cx.ast;
    match ast[target] {
        Expr::Name { id, .. } => {
            let left = cx.load_name(id);
            let left = cx.pin(left);
            let right = expr::expr(cx, rhs);
            let value = cx.inplace(op, left, right);
            cx.store_name(id, value);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_name_write(id);
            }
        }
        Expr::Attribute {
            value: object_expr,
            attr,
            ..
        } => {
            let object = expr::expr(cx, object_expr);
            let object = cx.pin(object);
            let object = cx.materialize_any_reg(object);
            let location = cx.set_location(ast.span(target));
            let left = cx.load_attr(ExprDesc::Slot(object.reg()), attr);
            let left = cx.pin(left);
            cx.restore_location(location);
            let right = expr::expr(cx, rhs);
            let value = cx.inplace(op, left, right);
            let value = cx.pin(value);
            let location = cx.set_location(ast.span(target));
            cx.store_attr(ExprDesc::Slot(object.reg()), attr, value);
            cx.restore_location(location);
            cx.release(object);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_expr_mutation(object_expr);
            }
        }
        Expr::Subscript {
            value: object_expr,
            slice,
            ..
        } => {
            let object = expr::expr(cx, object_expr);
            let object = cx.pin(object);
            let object = cx.materialize_any_reg(object);
            let key = expr::expr(cx, slice);
            let key = cx.pin(key);
            let location = cx.set_location(ast.span(target));
            let left = cx.get_item(ExprDesc::Slot(object.reg()), borrowed(key));
            let left = cx.pin(left);
            cx.restore_location(location);
            let right = expr::expr(cx, rhs);
            let value = cx.inplace(op, left, right);
            let value = cx.pin(value);
            let location = cx.set_location(ast.span(target));
            cx.store_item(ExprDesc::Slot(object.reg()), borrowed(key), value);
            cx.restore_location(location);
            cx.release_all(&[object, key]);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_expr_mutation(object_expr);
            }
        }
        _ => cx.fail(
            ast.span(target),
            "illegal expression for augmented assignment",
        ),
    }
}

const fn borrowed(value: ExprDesc) -> ExprDesc {
    match value {
        ExprDesc::Temp(reg) => ExprDesc::Slot(reg),
        other => other,
    }
}

fn annotated(cx: &mut Compiler<'_>, stmt: StmtId) {
    let ast = cx.ast;
    let Stmt::AnnAssign {
        target,
        value,
        simple,
        ..
    } = ast[stmt]
    else {
        unreachable!("annotated assignment")
    };
    if let Some(value) = value {
        let value = expr::expr(cx, value);
        store(cx, target, value);
    } else {
        match ast[target] {
            Expr::Attribute { value, .. } => discard_expr(cx, value),
            Expr::Subscript { value, slice, .. } => {
                discard_expr(cx, value);
                annotation_key(cx, slice);
            }
            _ => {}
        }
    }
    if simple
        && cx.future_annotations()
        && matches!(cx.unit().kind, UnitKind::Module | UnitKind::Class)
    {
        definition::future_annotation(cx, stmt);
    } else if simple
        && cx
            .scope()
            .flags
            .contains(ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS)
        && let Some(index) = cx.annotation_index(stmt)
    {
        let set = if cx.unit().kind == UnitKind::Class {
            let cell = cx
                .cell("__conditional_annotations__")
                .expect("conditional annotation cell");
            ExprDesc::Reloc(cx.emit().ad(Op::LOAD_CELL, Reg::PENDING, cell))
        } else {
            let name = ast
                .lookup_name("__conditional_annotations__")
                .expect("conditional annotation name");
            cx.load_name(name)
        };
        let set = cx.materialize_any_reg(set);
        let index = cx.int(Int::Small(i64::from(index)));
        let index = cx.materialize_any_reg(index);
        cx.release_all(&[set, index]);
        cx.emit().ad(Op::SET_ADD, set.reg(), index.reg());
    }
}

fn discard_expr(cx: &mut Compiler<'_>, id: ExprId) {
    let value = expr::expr(cx, id);
    cx.discard(value);
}

// Annotation-only subscriptions visit tuple components and slice bounds without building
// their key. A starred component is illegal even though ordinary subscriptions accept it.
fn annotation_key(cx: &mut Compiler<'_>, id: ExprId) {
    let ast = cx.ast;
    match ast[id] {
        Expr::Tuple { elts, .. } => {
            for &elt in &ast[elts] {
                annotation_key(cx, elt);
            }
        }
        Expr::Slice { lower, upper, step } => {
            for bound in [lower, upper, step].into_iter().flatten() {
                discard_expr(cx, bound);
            }
        }
        Expr::Starred { .. } => cx.fail(ast.span(id), "can't use starred expression here"),
        _ => discard_expr(cx, id),
    }
}

fn delete(cx: &mut Compiler<'_>, target: ExprId) {
    let ast = cx.ast;
    let location = cx.set_location(ast.span(target));
    match ast[target] {
        Expr::Name { id, .. } => {
            cx.delete_name(id);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_name_delete(id);
            }
        }
        Expr::Attribute { value, attr, .. } => {
            let object = expr::expr(cx, value);
            cx.delete_attr(object, attr);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_expr_mutation(value);
            }
        }
        Expr::Subscript { value, slice, .. } => {
            let object = expr::expr(cx, value);
            let object = cx.pin(object);
            let key = expr::expr(cx, slice);
            cx.delete_item(object, key);
            if cx.ui_pubsub() {
                cx.emit_ui_pub_expr_mutation(value);
            }
        }
        Expr::Tuple { elts, .. } | Expr::List { elts, .. } => {
            for &elt in &ast[elts] {
                delete(cx, elt);
            }
        }
        _ => cx.fail(ast.span(target), "cannot delete expression"),
    }
    cx.restore_location(location);
}

fn assertion(cx: &mut Compiler<'_>, stmt: StmtId, test: ExprId, message: Option<ExprId>) {
    if let Some(warning) = warnings::assertion(cx.ast, test) {
        cx.warn(cx.ast.span(stmt), warning);
    }
    if cx.optimize() >= 1 {
        return;
    }
    let ok = cx.label();
    expr::branch(cx, test, BranchSense::IfTrue, ok);
    // The raise carries the test's position, as CPython's `RAISE_VARARGS` does
    // (`LOC(s->v.Assert.test)`), so tracebacks underline the failed condition.
    if let Some(message) = message {
        let value = expr::expr(cx, message);
        let value = cx.materialize_any_reg(value);
        cx.release(value);
        let previous = cx.set_location(cx.ast.span(test));
        cx.emit().ad(Op::ASSERT_FAIL, value.reg(), Flags(0));
        cx.restore_location(previous);
    } else {
        let scratch = cx.regs().alloc();
        let previous = cx.set_location(cx.ast.span(test));
        cx.emit()
            .ad(Op::ASSERT_FAIL, scratch, Flags(ASSERT_NO_MESSAGE));
        cx.restore_location(previous);
        cx.regs().free(scratch);
    }
    cx.bind(ok);
}

fn return_statement(cx: &mut Compiler<'_>, stmt: StmtId, value: Option<ExprId>) {
    if !return_allowed(cx.unit().kind) {
        cx.fail(cx.ast.span(stmt), "'return' outside function");
        return;
    }
    if value.is_some() && cx.unit().flags.contains(CodeFlags::ASYNC_GENERATOR) {
        cx.fail(cx.ast.span(stmt), "'return' with value in async generator");
        return;
    }
    let mut value = value.map_or(ExprDesc::None, |value| expr::expr(cx, value));
    if cx
        .blocks()
        .iter()
        .any(|block| !matches!(block.kind, BlockKind::Loop { .. }))
        && value != ExprDesc::None
    {
        value = ExprDesc::Temp(cx.materialize_next_reg(value));
    } else {
        value = cx.pin(value);
    }
    if cx.leaves_except_star(0) {
        cx.release(value);
        cx.fail(cx.ast.span(stmt), EXCEPT_STAR_EXIT);
        return;
    }
    let artificial = unwind_mark(cx, stmt, 0);
    cx.leave_blocks(0);
    after_unwind(cx, stmt, artificial);
    cx.return_value(value);
}

/// Before a `return`, `break` or `continue` leaves the blocks from index `keep` up: CPython
/// marks the statement's line first (a line marker the emitter drops when an instruction of
/// the line is next to it), so the line is reported before the cleanups run. Returns whether
/// a `finally` body or a context manager's exit runs, after which the exit instruction has
/// no position of its own (the emitter gives it the cleanup's last line).
fn unwind_mark(cx: &mut Compiler<'_>, stmt: StmtId, keep: usize) -> bool {
    let blocks = cx.blocks().get(keep..).unwrap_or_default();
    let cleans = blocks
        .iter()
        .any(|block| !matches!(block.kind, BlockKind::Loop { .. }));
    let artificial = blocks.iter().any(|block| {
        matches!(
            block.kind,
            BlockKind::Finally { .. } | BlockKind::With { .. }
        )
    });
    if cleans {
        cx.set_location(cx.ast.span(stmt));
        cx.emit().line_nop();
    }
    artificial
}

/// The position of the jump or return that ends a `return`, `break` or `continue` once its
/// cleanups ran ([`unwind_mark`]).
fn after_unwind(cx: &mut Compiler<'_>, stmt: StmtId, artificial: bool) {
    if artificial {
        cx.emit().set_location(Location::NONE);
    } else {
        cx.set_location(cx.ast.span(stmt));
    }
}

const fn return_allowed(kind: UnitKind) -> bool {
    matches!(
        kind,
        UnitKind::Function | UnitKind::AsyncFunction | UnitKind::Lambda
    )
}

fn imports(cx: &mut Compiler<'_>, names: List<Alias>, is_lazy: bool) {
    let ast = cx.ast;
    let mode = import_mode(cx, is_lazy, false);
    for alias in &ast[names] {
        let mark = cx.regs().top();
        let pair = cx.regs().reserve(2);
        let module = cx.mangled(alias.name);
        import_module(cx, pair.offset(1), &module, 0, mode, ExprDesc::None);
        let result = if alias.asname.is_some() {
            let mut parts = ast[alias.name].split('.').skip(1).peekable();
            let mut result = pair.offset(1);
            while let Some(part) = parts.next() {
                let name = cx.emit().name(part);
                cx.emit().ad(Op::IMPORT_FROM, pair, name);
                result = pair;
                if parts.peek().is_some() {
                    cx.emit().ad(Op::MOVE, pair.offset(1), pair);
                }
            }
            result
        } else {
            pair.offset(1)
        };
        let name = alias.asname.unwrap_or_else(|| {
            let head = ast[alias.name].split('.').next().expect("a module name");
            ast.lookup_name(head)
                .expect("the symbol table interned the import binding")
        });
        cx.store_name(name, ExprDesc::Slot(result));
        cx.regs().release_to(mark);
    }
}

/// The PEP 810 mode of an import statement, as CPython's compiler chooses it.
fn import_mode(cx: &Compiler<'_>, is_lazy: bool, star: bool) -> u32 {
    if is_lazy {
        IMPORT_LAZY
    } else if star || cx.unit().kind != UnitKind::Module || cx.unit().try_depth > 0 {
        IMPORT_EAGER
    } else {
        IMPORT_PLAIN
    }
}

fn import_module(
    cx: &mut Compiler<'_>,
    dst: Reg,
    module: &str,
    level: u32,
    mode: u32,
    fromlist: ExprDesc,
) {
    let mark = cx.regs().top();
    let from_reg = cx.regs().alloc();
    cx.materialize_reg(fromlist, from_reg);
    let module = cx.emit().name(module);
    // A level beyond the operand range saturates, and the emitter reports the limit.
    let flags = Flags(level.saturating_mul(1 << IMPORT_LEVEL_SHIFT) | mode);
    cx.emit()
        .abcx(Op::IMPORT_NAME, dst, from_reg, flags, module);
    cx.regs().release_to(mark);
}

fn import_from(
    cx: &mut Compiler<'_>,
    module: Option<Name>,
    names: List<Alias>,
    level: u32,
    is_lazy: bool,
) {
    let ast = cx.ast;
    let star = ast[names].iter().any(|alias| &ast[alias.name] == "*");
    let mode = import_mode(cx, is_lazy, star);
    let mark = cx.regs().top();
    let pair = cx.regs().reserve(2);
    let entries = ast[names]
        .iter()
        .map(|alias| {
            cx.emit()
                .constant(Constant::str(PyStr::new(&ast[alias.name])))
        })
        .collect();
    let fromlist = cx.constant(Constant::Tuple(entries));
    let module = module.map(|name| cx.mangled(name));
    import_module(
        cx,
        pair.offset(1),
        module.as_deref().unwrap_or(""),
        level,
        mode,
        fromlist,
    );
    if star {
        cx.emit().ad(Op::IMPORT_STAR, pair.offset(1), ());
    } else {
        for alias in &ast[names] {
            let text = cx.mangled(alias.name);
            let name = cx.emit().name(&text);
            cx.emit().ad(Op::IMPORT_FROM, pair, name);
            cx.store_name(alias.asname.unwrap_or(alias.name), ExprDesc::Slot(pair));
        }
    }
    cx.regs().release_to(mark);
}

fn if_statement(cx: &mut Compiler<'_>, test: ExprId, suite: List<StmtId>, orelse: List<StmtId>) {
    let otherwise = cx.label();
    expr::branch(cx, test, BranchSense::IfFalse, otherwise);
    body(cx, suite);
    let end = if orelse.is_empty() {
        None
    } else {
        let end = cx.label();
        // CPython's jump over the `else` has no line of its own: it continues the line of
        // the instruction before it (not of a dead statement compiled last).
        let location = cx.emit().set_location(Location::NONE);
        cx.jump(end);
        cx.emit().set_location(location);
        Some(end)
    };
    cx.bind(otherwise);
    body(cx, orelse);
    if let Some(end) = end {
        cx.bind(end);
    }
}

fn literal_truth(cx: &mut Compiler<'_>, test: ExprId) -> Option<bool> {
    let Expr::Constant { value, .. } = cx.ast[test] else {
        return None;
    };
    let value = cx.literal(value);
    cx.truth(value)
}

fn while_statement(cx: &mut Compiler<'_>, test: ExprId, suite: List<StmtId>, orelse: List<StmtId>) {
    let truth = literal_truth(cx, test);
    let location = cx.set_location(cx.ast.span(test));
    let end = cx.label();
    let condition = (truth != Some(true)).then(|| cx.label());
    // The jump into the test at the bottom has no counterpart in CPython, which tests at the
    // top: the test reports the line.
    if truth == Some(false) {
        let condition = condition.expect("a nonconstant-true loop has a condition label");
        cx.emit().jump_hidden(condition);
    }
    let top = cx.loop_label();
    let next = condition.unwrap_or(top);
    if truth.is_none() {
        cx.emit().jump_hidden(next);
    }
    cx.bind(top);
    cx.push_block(BlockKind::Loop {
        continue_to: next,
        break_to: end,
    });
    cx.restore_location(location);
    body(cx, suite);
    cx.pop_block();
    if truth == Some(true) {
        // The back edge carries the `while` line: each iteration reports it, as CPython's loop
        // top does.
        cx.restore_location(location);
        cx.jump(top);
    } else {
        cx.bind(next);
        cx.restore_location(location);
        expr::branch(cx, test, BranchSense::IfTrue, top);
    }
    body(cx, orelse);
    cx.bind(end);
}

fn for_statement(
    cx: &mut Compiler<'_>,
    target: ExprId,
    iterable: ExprId,
    suite: List<StmtId>,
    orelse: List<StmtId>,
) {
    let mark = cx.regs().top();
    // CPython's `codegen_for` places `GET_ITER` and `FOR_ITER` at the iterable: an error
    // from `__iter__` or `__next__` points at that expression.
    let location = cx.set_location(cx.ast.span(iterable));
    let value = expr::iterable(cx, iterable);
    let iter = cx.get_iter(value, IterSite::For);
    cx.restore_location(location);
    let fast = match cx.ast[target] {
        Expr::Name { id, .. } => match cx.resolve(id).access {
            Access::Fast(slot) => Some(slot),
            _ => None,
        },
        _ => None,
    };
    let item = fast.unwrap_or_else(|| cx.regs().alloc());
    let end = cx.label();
    let loop_ = cx.begin_for(iter, item);
    cx.push_block(BlockKind::Loop {
        continue_to: loop_.next(),
        break_to: end,
    });
    if fast.is_none() {
        store(cx, target, ExprDesc::Slot(item));
    }
    body(cx, suite);
    cx.pop_block();
    cx.set_location(cx.ast.span(iterable));
    cx.end_for(loop_);
    cx.restore_location(location);
    body(cx, orelse);
    cx.bind(end);
    cx.regs().release_to(mark);
}

fn async_for(
    cx: &mut Compiler<'_>,
    target: ExprId,
    iterable: ExprId,
    suite: List<StmtId>,
    orelse: List<StmtId>,
) {
    let mark = cx.regs().top();
    let location = cx.set_location(cx.ast.span(iterable));
    let value = expr::expr(cx, iterable);
    cx.restore_location(location);
    let iter = cx.get_iter(value, IterSite::AsyncFor);
    let exc = cx.regs().alloc();
    let top = cx.loop_label();
    let handler = cx.label();
    let exhausted = cx.label();
    let end = cx.label();
    cx.bind(top);
    let delegate = cx.regs().alloc();
    cx.aiter_next(iter, delegate, exhausted);
    let region = cx.push_handler(handler, exc);
    let value = cx.delegate(delegate);
    cx.pop_handler(region);
    store(cx, target, value);
    cx.push_block(BlockKind::Loop {
        continue_to: top,
        break_to: end,
    });
    body(cx, suite);
    cx.pop_block();
    // The back edge has no line of its own (CPython's `JUMP_BACKWARD_NO_INTERRUPT`).
    cx.emit().set_location(Location::NONE);
    cx.jump(top);
    cx.bind(handler);
    cx.restore_location(location);
    let class = cx.constant(Constant::Intrinsic(Intrinsic::StopAsyncIteration));
    let class = cx.materialize_any_reg(class);
    cx.emit().abc(Op::EXC_MATCH, class.reg(), exc, class.reg());
    let unmatched = cx.label();
    cx.branch_truth(borrowed(class), BranchSense::IfFalse, unmatched);
    cx.jump(exhausted);
    cx.bind(unmatched);
    cx.emit().ad(Op::RERAISE, exc, Flags(0));
    cx.release(class);
    cx.bind(exhausted);
    body(cx, orelse);
    cx.bind(end);
    cx.regs().release_to(mark);
}

/// CPython's error for a `break`, `continue` or `return` leaving an `except*` clause.
const EXCEPT_STAR_EXIT: &str = "'break', 'continue' and 'return' cannot appear in an except* block";

fn loop_exit(cx: &mut Compiler<'_>, stmt: StmtId) {
    let is_break = matches!(cx.ast[stmt], Stmt::Break);
    let found = cx
        .blocks()
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, block)| match block.kind {
            BlockKind::Loop {
                continue_to,
                break_to,
            } => Some((index, if is_break { break_to } else { continue_to })),
            _ => None,
        });
    let keep = found.map_or(0, |(index, _)| index + 1);
    if cx.leaves_except_star(keep) {
        cx.fail(cx.ast.span(stmt), EXCEPT_STAR_EXIT);
    } else if let Some((index, target)) = found {
        let artificial = unwind_mark(cx, stmt, index + 1);
        cx.leave_blocks(index + 1);
        after_unwind(cx, stmt, artificial);
        cx.jump(target);
    } else {
        cx.fail(
            cx.ast.span(stmt),
            if is_break {
                "'break' outside loop"
            } else {
                "'continue' not properly in loop"
            },
        );
    }
}

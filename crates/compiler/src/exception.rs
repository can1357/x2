//! Exception regions, handled-exception restoration and structured cleanup lowering.

use abi::{BranchSense, Op};
use frontend::ast::{CmpOp, ExceptHandler, List, Name, Stmt, StmtId, WithItem};

use crate::code::Location;
use crate::desc::ExprDesc;
use crate::driver::{BlockKind, Compiler};
use crate::operand::{Count, Flags, Label, Reg};
use crate::opflags::{RAISE_CAUSE, RAISE_EXC};
use crate::{expr, stmt};

#[derive(Clone, Copy)]
enum Clauses {
    Ordinary,
    Group,
}

#[derive(Clone, Copy)]
enum WithKind {
    Synchronous,
    Asynchronous,
}

impl WithKind {
    const fn enter(self) -> Op {
        match self {
            Self::Synchronous => Op::WITH_ENTER,
            Self::Asynchronous => Op::ASYNC_WITH_ENTER,
        }
    }

    const fn exit(self) -> Op {
        match self {
            Self::Synchronous => Op::WITH_EXIT,
            Self::Asynchronous => Op::ASYNC_WITH_EXIT,
        }
    }

    fn await_result(self, cx: &mut Compiler<'_>, result: Reg) {
        if matches!(self, Self::Asynchronous) {
            let _ = cx.delegate(result);
        }
    }
}

/// Lowers a `try` or `try*`, including its `else` and duplicated `finally` paths.
pub fn try_stmt(cx: &mut Compiler<'_>, id: StmtId) {
    let ast = cx.ast;
    let (body, handlers, orelse, finalbody, clauses) = match ast[id] {
        Stmt::Try {
            body,
            handlers,
            orelse,
            finalbody,
        } => (body, handlers, orelse, finalbody, Clauses::Ordinary),
        Stmt::TryStar {
            body,
            handlers,
            orelse,
            finalbody,
        } => (body, handlers, orelse, finalbody, Clauses::Group),
        _ => unreachable!("try_stmt receives a try statement"),
    };
    if ast[finalbody].is_empty() {
        try_except(cx, body, handlers, orelse, clauses);
        return;
    }

    let exception = cx.regs().alloc();
    let exceptional = cx.label();
    let end = cx.label();
    cx.push_block(BlockKind::Finally { body: finalbody });
    let region = cx.push_handler(exceptional, exception);
    cx.unit_mut().try_depth += 1;
    try_except(cx, body, handlers, orelse, clauses);
    cx.unit_mut().try_depth -= 1;
    cx.pop_handler(region);
    cx.pop_block();
    stmt::body(cx, finalbody);
    let location = no_location(cx);
    cx.emit().jump_hidden(end);
    cx.bind(exceptional);
    finally_handler(cx, exception, finalbody);
    cx.restore_location(location);
    cx.regs().free(exception);
    cx.bind(end);
}

/// Drops the position of the instructions that follow: generated code gets CPython's
/// `NO_LOCATION`, which the emitter then fills in from a single predecessor (a handler's
/// entry and cleanup keep none). Returns the previous location.
fn no_location(cx: &mut Compiler<'_>) -> Location {
    cx.emit().set_location(Location::NONE)
}

fn try_except(
    cx: &mut Compiler<'_>,
    body: List<StmtId>,
    handlers: List<ExceptHandler>,
    orelse: List<StmtId>,
    clauses: Clauses,
) {
    let ast = cx.ast;
    if ast[handlers].is_empty() {
        stmt::body(cx, body);
        return;
    }
    let exception = cx.regs().alloc();
    let exceptional = cx.label();
    let after = cx.label();
    let region = cx.push_handler(exceptional, exception);
    cx.unit_mut().try_depth += 1;
    stmt::body(cx, body);
    cx.unit_mut().try_depth -= 1;
    cx.pop_handler(region);
    stmt::body(cx, orelse);
    let location = no_location(cx);
    cx.emit().jump_hidden(after);
    cx.bind(exceptional);

    let saved = cx.regs().alloc();
    let cleanup_exception = cx.regs().alloc();
    let cleanup = cx.label();
    cx.emit().ad(Op::EXC_ENTER, saved, exception);
    // This block records the depth outside the cleanup region. Nonlocal exits must
    // not catch their own EXC_LEAVE or exception-name deletion a second time.
    cx.push_block(BlockKind::Handler { saved, name: None });
    if matches!(clauses, Clauses::Group) {
        cx.mark_except_star();
    }
    let region = cx.push_handler(cleanup, cleanup_exception);
    cx.unit_mut().try_depth += 1;
    let merged = match clauses {
        Clauses::Ordinary => {
            ordinary_clauses(cx, handlers, exception, saved, after);
            None
        }
        Clauses::Group => Some(group_clauses(cx, handlers, exception)),
    };
    cx.unit_mut().try_depth -= 1;
    cx.pop_handler(region);
    cx.pop_block();
    if let Some(merged) = merged {
        let done = cx.label();
        branch_none(cx, merged, done);
        leave_exception(cx, saved);
        reraise(cx, merged);
        cx.bind(done);
        leave_exception(cx, saved);
        cx.emit().jump_hidden(after);
    }
    cx.bind(cleanup);
    leave_exception(cx, saved);
    reraise(cx, cleanup_exception);
    cx.restore_location(location);
    cx.regs().release_to(saved);
    cx.regs().free(exception);
    cx.bind(after);
}

fn ordinary_clauses(
    cx: &mut Compiler<'_>,
    handlers: List<ExceptHandler>,
    exception: Reg,
    saved: Reg,
    after: Label,
) {
    let ast = cx.ast;
    for handler in &ast[handlers] {
        let location = cx.set_location(handler.span);
        let next = cx.label();
        if handler.type_.is_none() {
            // CPython's bare `except:` pops the exception on its own line.
            cx.emit().line_nop();
        }
        if let Some(class) = handler.type_ {
            let value = expr::expr(cx, class);
            let value = cx.materialize_any_reg(value);
            cx.release(value);
            let matched = cx.regs().alloc();
            cx.emit()
                .abc(Op::EXC_MATCH, matched, exception, value.reg());
            cx.branch_truth(ExprDesc::Temp(matched), BranchSense::IfFalse, next);
        }
        set_handler_name(cx, handler.name);
        if let Some(name) = handler.name {
            cx.store_name(name, ExprDesc::Slot(exception));
            named_clause(cx, *handler, saved, after);
        } else {
            stmt::body(cx, handler.body);
            no_location(cx);
            leave_exception(cx, saved);
            cx.emit().jump_hidden(after);
        }
        set_handler_name(cx, None);
        cx.bind(next);
        cx.restore_location(location);
    }
    reraise(cx, exception);
}

fn named_clause(cx: &mut Compiler<'_>, handler: ExceptHandler, saved: Reg, after: Label) {
    let exception = cx.regs().alloc();
    let cleanup = cx.label();
    let region = cx.push_handler(cleanup, exception);
    stmt::body(cx, handler.body);
    cx.pop_handler(region);
    no_location(cx);
    leave_exception(cx, saved);
    clear_name(cx, handler.name);
    cx.emit().jump_hidden(after);
    cx.bind(cleanup);
    clear_name(cx, handler.name);
    reraise(cx, exception);
    cx.regs().free(exception);
}

fn group_clauses(cx: &mut Compiler<'_>, handlers: List<ExceptHandler>, exception: Reg) -> Reg {
    let ast = cx.ast;
    // CPython starts collecting at the first clause's `except*` line.
    let first = ast[handlers]
        .first()
        .map(|handler| cx.set_location(handler.span));
    let raised = cx.regs().alloc();
    cx.emit().abc(Op::BUILD_LIST, raised, raised, Count(0));
    let matched = cx.regs().reserve(2);
    let rest = matched.offset(1);
    cx.emit().ad(Op::MOVE, rest, exception);
    if let Some(location) = first {
        cx.restore_location(location);
    }
    for handler in &ast[handlers] {
        let location = cx.set_location(handler.span);
        let next = cx.label();
        let class = expr::expr(cx, handler.type_.expect("except* has a type"));
        let class = cx.materialize_any_reg(class);
        cx.release(class);
        cx.emit()
            .abc(Op::EXC_GROUP_SPLIT, matched, rest, class.reg());
        branch_none(cx, matched, next);
        if let Some(name) = handler.name {
            cx.store_name(name, ExprDesc::Slot(matched));
        }
        set_handler_name(cx, handler.name);
        let clause_exception = cx.regs().alloc();
        let failed = cx.label();
        let region = cx.push_handler(failed, clause_exception);
        stmt::body(cx, handler.body);
        cx.pop_handler(region);
        no_location(cx);
        clear_name(cx, handler.name);
        cx.jump(next);
        cx.bind(failed);
        clear_name(cx, handler.name);
        cx.emit().ad(Op::LIST_APPEND, raised, clause_exception);
        cx.regs().free(clause_exception);
        set_handler_name(cx, None);
        cx.bind(next);
        cx.restore_location(location);
    }
    cx.emit().ad(Op::LIST_APPEND, raised, rest);
    let merged = cx.regs().alloc();
    cx.emit()
        .abc(Op::EXC_GROUP_MERGE, merged, exception, raised);
    merged
}

fn finally_handler(cx: &mut Compiler<'_>, exception: Reg, body: List<StmtId>) {
    let saved = cx.regs().alloc();
    let cleanup_exception = cx.regs().alloc();
    let cleanup = cx.label();
    cx.emit().ad(Op::EXC_ENTER, saved, exception);
    cx.push_block(BlockKind::Handler { saved, name: None });
    let region = cx.push_handler(cleanup, cleanup_exception);
    cx.unit_mut().try_depth += 1;
    // CPython compiles this copy of the `finally` body without warnings.
    cx.begin_quiet();
    stmt::body(cx, body);
    cx.end_quiet();
    cx.unit_mut().try_depth -= 1;
    cx.pop_handler(region);
    cx.pop_block();
    no_location(cx);
    leave_exception(cx, saved);
    reraise(cx, exception);
    cx.bind(cleanup);
    leave_exception(cx, saved);
    reraise(cx, cleanup_exception);
    cx.regs().release_to(saved);
}

/// Lowers a `with` or `async with`, nesting multiple items left to right.
pub fn with_stmt(cx: &mut Compiler<'_>, id: StmtId) {
    let ast = cx.ast;
    let (items, body, kind) = match ast[id] {
        Stmt::With { items, body } => (items, body, WithKind::Synchronous),
        Stmt::AsyncWith { items, body } => (items, body, WithKind::Asynchronous),
        _ => unreachable!("with_stmt receives a with statement"),
    };
    with_items(cx, &ast[items], body, kind);
}

fn with_items(cx: &mut Compiler<'_>, items: &[WithItem], body: List<StmtId>, kind: WithKind) {
    let Some((item, remaining)) = items.split_first() else {
        stmt::body(cx, body);
        return;
    };
    let location = cx.set_location(cx.ast.span(item.context_expr));
    let manager = expr::expr(cx, item.context_expr);
    let manager = cx.materialize_any_reg(manager);
    cx.release(manager);
    let exit = cx.regs().reserve(2);
    let entered = exit.offset(1);
    cx.emit().ad(kind.enter(), exit, manager.reg());
    kind.await_result(cx, entered);
    let context_location = cx.emit().set_location(location);

    let exception = cx.regs().alloc();
    let exceptional = cx.label();
    let end = cx.label();
    let block = BlockKind::With {
        exit,
        asynchronous: matches!(kind, WithKind::Asynchronous),
        location: context_location,
    };
    cx.push_block(block);
    let region = cx.push_handler(exceptional, exception);
    if let Some(target) = item.optional_vars {
        stmt::store(cx, target, ExprDesc::Slot(entered));
    }
    with_items(cx, remaining, body, kind);
    cx.pop_handler(region);
    cx.pop_block();
    exit_block(cx, block);
    let location = no_location(cx);
    cx.emit().jump_hidden(end);
    cx.bind(exceptional);
    cx.emit().set_location(context_location);
    with_handler(cx, kind, exit, exception, end);
    cx.restore_location(location);
    cx.regs().release_to(exit);
    cx.bind(end);
}

fn with_handler(cx: &mut Compiler<'_>, kind: WithKind, exit: Reg, exception: Reg, end: Label) {
    let saved = cx.regs().alloc();
    let cleanup_exception = cx.regs().alloc();
    let cleanup = cx.label();
    let suppressed = cx.label();
    cx.emit().ad(Op::EXC_ENTER, saved, exception);
    cx.push_block(BlockKind::Handler { saved, name: None });
    let region = cx.push_handler(cleanup, cleanup_exception);
    let result = match kind {
        // The result replaces the bound `__exit__` (see `exit_block`).
        WithKind::Synchronous => {
            cx.emit().abc(Op::WITH_EXIT, exit, exit, exception);
            ExprDesc::Slot(exit)
        }
        WithKind::Asynchronous => {
            let result = cx.regs().alloc();
            cx.emit().abc(Op::ASYNC_WITH_EXIT, result, exit, exception);
            kind.await_result(cx, result);
            ExprDesc::Temp(result)
        }
    };
    cx.branch_truth(result, BranchSense::IfTrue, suppressed);
    reraise(cx, exception);
    cx.pop_handler(region);
    cx.pop_block();
    cx.bind(suppressed);
    leave_exception(cx, saved);
    cx.emit().jump_hidden(end);
    cx.bind(cleanup);
    let location = no_location(cx);
    leave_exception(cx, saved);
    reraise(cx, cleanup_exception);
    cx.restore_location(location);
    cx.regs().release_to(saved);
}

/// Lowers a bare `raise`, an exception, or an exception with an explicit cause.
pub fn raise_stmt(cx: &mut Compiler<'_>, id: StmtId) {
    let Stmt::Raise { exc, cause } = cx.ast[id] else {
        unreachable!("raise_stmt receives raise")
    };
    let mark = cx.regs().top();
    let Some(exception) = exc else {
        let scratch = cx.regs().alloc();
        cx.emit().abc(Op::RAISE, scratch, scratch, Flags(0));
        cx.regs().release_to(mark);
        return;
    };
    let exception = expr::expr(cx, exception);
    let exception = cx.pin(exception);
    let exception = cx.materialize_any_reg(exception);
    let (cause, flags) = if let Some(cause) = cause {
        let cause = expr::expr(cx, cause);
        let cause = cx.materialize_any_reg(cause);
        (cause.reg(), RAISE_EXC | RAISE_CAUSE)
    } else {
        (exception.reg(), RAISE_EXC)
    };
    cx.emit()
        .abc(Op::RAISE, exception.reg(), cause, Flags(flags));
    cx.regs().release_to(mark);
}

/// Emits one non-loop block's normal exit for `return`, `break` or `continue`.
pub fn exit_block(cx: &mut Compiler<'_>, block: BlockKind) {
    match block {
        BlockKind::Finally { body } => stmt::body(cx, body),
        BlockKind::With {
            exit,
            asynchronous,
            location,
        } => {
            let previous = cx.emit().set_location(location);
            let kind = if asynchronous {
                WithKind::Asynchronous
            } else {
                WithKind::Synchronous
            };
            let result = cx.regs().alloc();
            cx.emit().ad(Op::LOAD_NONE, result, ());
            // A synchronous exit's result replaces the bound `__exit__`, as CPython pops it:
            // a dead register would keep the context manager alive until the slot is reused.
            let destination = if asynchronous { result } else { exit };
            cx.emit().abc(kind.exit(), destination, exit, result);
            kind.await_result(cx, result);
            cx.regs().free(result);
            cx.restore_location(previous);
        }
        BlockKind::Handler { saved, name } => {
            leave_exception(cx, saved);
            clear_name(cx, name);
        }
        BlockKind::Loop { .. } => unreachable!("loop blocks have no normal cleanup"),
    }
}

fn clear_name(cx: &mut Compiler<'_>, name: Option<Name>) {
    if let Some(name) = name {
        cx.store_name(name, ExprDesc::None);
        cx.delete_name(name);
    }
}

fn set_handler_name(cx: &mut Compiler<'_>, name: Option<Name>) {
    let block = cx
        .unit_mut()
        .blocks
        .last_mut()
        .expect("an exception handler block is open");
    let BlockKind::Handler { name: current, .. } = &mut block.kind else {
        unreachable!("the open block is a handler")
    };
    *current = name;
}

fn leave_exception(cx: &mut Compiler<'_>, saved: Reg) {
    cx.emit().ad(Op::EXC_LEAVE, saved, ());
}

fn reraise(cx: &mut Compiler<'_>, exception: Reg) {
    cx.emit().ad(Op::RERAISE, exception, Flags(0));
}

fn branch_none(cx: &mut Compiler<'_>, value: Reg, target: Label) {
    cx.branch_compare(
        CmpOp::Is,
        ExprDesc::Slot(value),
        ExprDesc::None,
        BranchSense::IfTrue,
        target,
    );
}

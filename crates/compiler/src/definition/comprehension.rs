//! List, set and dict comprehensions and generator expressions (codegen.md §2.2.8).
//!
//! A comprehension the symbol table inlined (PEP 709: `COMP_INLINED`, list/set/dict
//! comprehensions outside class-visible annotation scopes) runs in the current unit: its
//! variables reuse frame slots of the unit, saved before and restored after, also when an
//! exception leaves it. Generator expressions and the comprehensions CPython does not inline
//! are nested functions taking the first iterator as their only parameter `.0`. Either way
//! the first iterable is evaluated in the enclosing scope.

use abi::{BranchSense, Op};
use frontend::ast::{
    Ast, Comprehension as Clause, Constant as Literal, Expr, ExprId, List, Name, Operator, UnaryOp,
};
use frontend::scope::{ScopeFlags, ScopeId, ScopeKey, SymbolFlags, SymbolScope};

use crate::call::Iter;
use crate::code::{Constant, Intrinsic, IterSite};
use crate::desc::ExprDesc;
use crate::driver::{Compiler, SavedSlot};
use crate::names::Access;
use crate::operand::{Count, Flags, Label, Reg};
use crate::opflags::YIELD_VALUE;
use crate::{expr, stmt};

/// Which comprehension, with its element expressions.
#[derive(Clone, Copy, Debug)]
enum Kind {
    /// A list or set comprehension: `build` makes the empty result, `add` adds an element
    /// and `extend` adds the items of a starred one (PEP 798).
    Collection {
        build: Op,
        add: Op,
        extend: Op,
        element: ExprId,
    },
    /// A dict comprehension; no `value` for `{**key for ...}` (PEP 798).
    Dict { key: ExprId, value: Option<ExprId> },
    /// A generator expression.
    Generator(ExprId),
}

impl Kind {
    /// The kind of comprehension `id` and its clauses.
    fn of(cx: &Compiler<'_>, id: ExprId) -> (Self, List<Clause>) {
        match cx.ast[id] {
            Expr::ListComp { elt, generators } => (
                Self::Collection {
                    build: Op::BUILD_LIST,
                    add: Op::LIST_APPEND,
                    extend: Op::LIST_EXTEND,
                    element: elt,
                },
                generators,
            ),
            Expr::SetComp { elt, generators } => (
                Self::Collection {
                    build: Op::BUILD_SET,
                    add: Op::SET_ADD,
                    extend: Op::SET_UPDATE,
                    element: elt,
                },
                generators,
            ),
            Expr::DictComp {
                key,
                value,
                generators,
            } => (Self::Dict { key, value }, generators),
            Expr::GeneratorExp { elt, generators } => (Self::Generator(elt), generators),
            other => panic!("{other:?} is not a comprehension"),
        }
    }

    /// Where each element goes; a list, set or dict comprehension first builds its empty
    /// result into a new temporary.
    fn sink(self, cx: &mut Compiler<'_>) -> Sink {
        match self {
            Self::Collection {
                build,
                add,
                extend,
                element,
            } => Sink::Add {
                op: add,
                extend,
                result: empty(cx, build),
                element,
            },
            Self::Dict { key, value } => Sink::Insert {
                result: empty(cx, Op::BUILD_DICT),
                key,
                value,
            },
            Self::Generator(element) => Sink::Yield(element),
        }
    }
}

/// `BUILD_LIST r, r, #0` (or `BUILD_SET`, `BUILD_DICT`) into a new temporary `r`.
fn empty(cx: &mut Compiler<'_>, build: Op) -> Reg {
    let result = cx.regs().alloc();
    cx.emit().abc(build, result, result, Count(0));
    result
}

/// What the innermost loop body does with each element.
#[derive(Clone, Copy, Debug)]
enum Sink {
    /// `LIST_APPEND`/`SET_ADD result, element`; `LIST_EXTEND`/`SET_UPDATE result, value`
    /// for a starred `*value`.
    Add {
        op: Op,
        extend: Op,
        result: Reg,
        element: ExprId,
    },
    /// `DICT_SET result, key, value`, the key evaluated first; `DICT_UPDATE result, key`
    /// without a value.
    Insert {
        result: Reg,
        key: ExprId,
        value: Option<ExprId>,
    },
    /// `YIELD element`, the sent value discarded; a starred `*value` yields each item of
    /// `iter(value)` in turn (a plain loop, not `yield from`).
    Yield(ExprId),
}

impl Sink {
    /// The result register of a list, set or dict comprehension.
    const fn result(self) -> Option<Reg> {
        match self {
            Self::Add { result, .. } | Self::Insert { result, .. } => Some(result),
            Self::Yield(_) => None,
        }
    }
}

/// A comprehension or generator expression.
pub fn comprehension(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc {
    let ast = cx.ast;
    let symbols = cx.symbols;
    let scope = symbols
        .scope_for(ScopeKey::Comprehension(id))
        .expect("the symbol table has a scope per comprehension");
    let flags = symbols[scope].flags;
    let location = cx.set_location(ast.span(id));
    let value = if flags.contains(ScopeFlags::COMP_INLINED) {
        inlined(cx, id, scope)
    } else {
        nested(cx, id, flags.contains(ScopeFlags::COROUTINE))
    };
    cx.restore_location(location);
    value
}

/// For a target of magnitude < 2^n, bound every intermediate magnitude by 2^(degree*n + bits)
/// (exclusive). Only total operations on exact ints are admitted: no name other than the target,
/// no call, allocation, protocol dispatch, or exception may disappear.
fn int_bound(ast: &Ast, id: ExprId, target: Name) -> Option<(u32, u32)> {
    match ast[id] {
        Expr::Name { id, .. } if id == target => Some((1, 0)),
        Expr::Constant { value, .. } => {
            let Literal::Int(value) = ast.constant(value) else {
                return None;
            };
            Some((0, value.to_u64()?.bit_width()))
        }
        Expr::UnaryOp {
            op: UnaryOp::UAdd | UnaryOp::USub,
            operand,
        } => int_bound(ast, operand, target),
        Expr::BinOp { left, op, right } => {
            let (a, b) = int_bound(ast, left, target)?;
            let (c, d) = int_bound(ast, right, target)?;
            match op {
                Operator::Mult => Some((a.checked_add(c)?, b.checked_add(d)?)),
                Operator::Add
                | Operator::Sub
                | Operator::BitAnd
                | Operator::BitOr
                | Operator::BitXor => Some((a.max(c), b.max(d).checked_add(1)?)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Emits a guarded, constant-time count for `len([pure_int for x in iterable if x & bit])`.
/// Save the actual callable before evaluating the iterable. A guard miss (including tracing)
/// runs the normal comprehension and calls that same callable with the resulting list.
pub fn try_count_list(cx: &mut Compiler<'_>, func: ExprId, id: ExprId) -> Option<ExprDesc> {
    let ast = cx.ast;
    let Expr::ListComp { elt, generators } = ast[id] else {
        return None;
    };
    let &[first] = &ast[generators] else {
        return None;
    };
    let &[pred] = &ast[first.ifs] else {
        return None;
    };
    let Expr::Name { id: target, .. } = ast[first.target] else {
        return None;
    };
    let Expr::BinOp {
        left,
        op: Operator::BitAnd,
        right,
    } = ast[pred]
    else {
        return None;
    };
    let mask = if matches!(ast[left], Expr::Name { id, .. } if id == target) {
        right
    } else if matches!(ast[right], Expr::Name { id, .. } if id == target) {
        left
    } else {
        return None;
    };
    let Expr::Constant { value, .. } = ast[mask] else {
        return None;
    };
    let Literal::Int(mask) = ast.constant(value) else {
        return None;
    };
    let mask = mask.to_u64()?;
    if first.is_async || !mask.is_power_of_two() || mask > abi::Value::INT_MAX as u64 {
        return None;
    }
    let (degree, bits) = int_bound(ast, elt, target)?;
    let available = 46u32.checked_sub(bits)?;
    let item_bits = available.checked_div(degree).unwrap_or(46);
    let scope = cx.symbols.scope_for(ScopeKey::Comprehension(id))?;
    if !cx.symbols[scope].flags.contains(ScopeFlags::COMP_INLINED) {
        return None;
    }
    cx.push_inlined(scope);
    let isolated = matches!(cx.resolve(target).access, Access::Fast(_));
    cx.pop_inlined();
    if !isolated {
        return None;
    }

    let result = cx.regs().alloc();
    expr::expr_to(cx, func, result);
    let mut call = cx.open_call();
    let arg = cx.call_arg(&mut call);
    let iterable = cx.regs().alloc();
    // Keep the source line originally marked by BUILD_LIST before the first iterable. Same-line
    // markers are dropped by layout. The probe itself belongs to the original GET_ITER line.
    let location = cx.set_location(ast.span(id));
    cx.emit().line_nop();
    let comp_location = cx.set_location(ast.span(first.iter));
    expr::expr_to(cx, first.iter, iterable);
    let done = cx.label();
    cx.emit().abcx(
        Op::TRY_COUNT_RANGE_BIT,
        result,
        iterable,
        Flags(((46 - item_bits) << 6) | mask.trailing_zeros()),
        done,
    );
    cx.materialize_reg(ExprDesc::Slot(result), call.callee());
    // Install the list in the argument slot. GET_ITER can overwrite the iterable temporary,
    // preserving its ordinary lifetime even when Python supplies an unrelated iterator.
    cx.emit().abc(Op::BUILD_LIST, arg, arg, Count(0));
    let iter = located_iter(cx, first, ExprDesc::Temp(iterable));
    cx.restore_location(comp_location);
    let sink = Sink::Add {
        op: Op::LIST_APPEND,
        extend: Op::LIST_EXTEND,
        result: arg,
        element: elt,
    };
    inlined_loop(cx, scope, generators, iter, sink);
    cx.restore_location(location);
    let call = cx.finish_call(call, &[]);
    cx.materialize_reg(call, result);
    cx.bind(done);
    Some(ExprDesc::Temp(result))
}

/// An inlined comprehension:
///
/// ```text
///       BUILD_LIST r, r, #0              (BUILD_SET, BUILD_DICT)
///       GET_ITER it, <first iterable>    in the enclosing scope
///       MOVE s, x; CLEAR x, #1           per variable x [MAKE_CELL x, 0 for a cell]
///       [region -> H exc e]
///       … loops, innermost LIST_APPEND r, v …
///       [end region]
///       MOVE x, s                        per variable, in reverse
///       JMP end
/// H:    MOVE x, s …; RERAISE e, 0
/// end:
/// ```
fn inlined(cx: &mut Compiler<'_>, id: ExprId, scope: ScopeId) -> ExprDesc {
    let ast = cx.ast;
    let (kind, clauses) = Kind::of(cx, id);
    let sink = kind.sink(cx);
    let iter = outermost_iter(cx, ast[clauses][0]);
    inlined_loop(cx, scope, clauses, iter, sink);
    ExprDesc::Temp(
        sink.result()
            .expect("an inlined comprehension builds a list, set or dict"),
    )
}

fn inlined_loop(
    cx: &mut Compiler<'_>,
    scope: ScopeId,
    clauses: List<Clause>,
    iter: Iter,
    sink: Sink,
) {
    cx.push_inlined(scope);
    let saved = isolate(cx, scope);
    if saved.is_empty() {
        clause(cx, clauses, 0, Some(iter), sink);
        cx.pop_inlined();
    } else {
        let exc = cx.regs().alloc();
        let handler = cx.label();
        let region = cx.push_handler(handler, exc);
        clause(cx, clauses, 0, Some(iter), sink);
        cx.pop_handler(region);
        // The exception register is released first so the saved temporaries go LIFO; the
        // handler below allocates nothing, so both keep their values until it is done.
        cx.regs().free(exc);
        for &slot in saved.iter().rev() {
            cx.restore_slot(slot);
        }
        cx.pop_inlined();
        let end = cx.label();
        cx.jump(end);
        cx.bind(handler);
        for slot in saved.iter().rev() {
            cx.reload_slot(slot);
        }
        cx.emit().ad(Op::RERAISE, exc, Flags(0));
        cx.bind(end);
    }
    cx.regs().free(iter.reg);
}

/// Saves and clears the frame slot of every variable comprehension `scope` binds, so the
/// comprehension starts with them unbound and the enclosing values survive; a variable
/// that is a cell gets a fresh cell (CPython's `LOAD_FAST_AND_CLEAR` + `MAKE_CELL`).
///
/// A captured variable whose name is free in the enclosing unit has no slot: it is that
/// closure cell (CPython reuses it, so the comprehension rebinds the outer variable) and is
/// left alone.
fn isolate(cx: &mut Compiler<'_>, scope: ScopeId) -> Vec<SavedSlot> {
    let symbols = cx.symbols;
    let mut saved = Vec::new();
    for symbol in symbols[scope].symbols() {
        let local = matches!(symbol.scope, SymbolScope::Local | SymbolScope::Cell);
        if !local || symbol.flags.contains(SymbolFlags::DEF_PARAM) {
            continue;
        }
        let (slot, cell) = match cx.resolve(symbol.name).access {
            Access::Fast(slot) => (slot, false),
            Access::Cell(_) => match cell_slot(cx, symbol.name) {
                Some(slot) => (slot, true),
                None => continue,
            },
            other => unreachable!("comprehension variable resolved to {other:?}"),
        };
        saved.push(cx.save_slot(slot));
        cx.emit().ad(Op::CLEAR, slot, Count(1));
        if cell {
            cx.emit().ad(Op::MAKE_CELL, slot, Flags(0));
        }
    }
    saved
}

/// The frame slot holding the cell of comprehension variable `name`: its slot in the
/// enclosing scope or the hidden slot the unit layout gave it; `None` when the variable is a
/// closure cell of the unit.
fn cell_slot(cx: &Compiler<'_>, name: Name) -> Option<Reg> {
    let unit = cx.unit();
    cx.scope()
        .lookup(name)
        .and_then(|symbol| symbol.slot)
        .map(|slot| Reg::new(unit.slot_base + slot))
        .or_else(|| unit.hidden.get(&cx.ast[name]).copied())
}

/// A comprehension CPython does not inline: a nested function, called with the iterator of
/// the first iterable.
///
/// ```text
///       MAKE_FUNCTION f, <code>, spec      into the call window's callee slot
///       GET_ITER B, <first iterable>       straight into the argument slot
///       CALL dst, B, #1
///       [GET_AWAITABLE d, dst; delegate]   an async list, set or dict comprehension
/// ```
fn nested(cx: &mut Compiler<'_>, id: ExprId, asynchronous: bool) -> ExprDesc {
    let ast = cx.ast;
    let (kind, clauses) = Kind::of(cx, id);
    let mut call = cx.open_call();
    let function = cx.begin_function();
    let code = cx.nested_unit(ScopeKey::Comprehension(id), |cx| {
        nested_body(cx, id, kind, clauses);
    });
    let function = cx.finish_function(function, code);
    cx.materialize_reg(function, call.callee());
    let first = ast[clauses][0];
    let iter = if matches!(kind, Kind::Generator(_)) {
        // CPython 3.15 takes the first iterator in the new generator's frame before it
        // starts, so a failure is reported at the call: the whole expression.
        let iterable = expr::expr(cx, first.iter);
        let location = cx.set_location(ast.span(id));
        let iter = cx.get_iter(iterable, purpose(first));
        cx.restore_location(location);
        iter
    } else {
        outermost_iter(cx, first)
    };
    // The iterator is already where the only argument goes: hand its register to the window.
    cx.regs().free(iter.reg);
    let argument = cx.call_arg(&mut call);
    assert_eq!(
        argument, iter.reg,
        "the first iterator lands in the argument slot"
    );
    let result = cx.finish_call(call, &[]);
    if !asynchronous || matches!(kind, Kind::Generator(_)) {
        return result;
    }
    let awaitable = cx.materialize_next_reg(result);
    cx.emit().ad(Op::GET_AWAITABLE, awaitable, awaitable);
    cx.delegate(awaitable)
}

/// The body of a nested comprehension's unit: the loops over `.0`, then `return` of the
/// result (a generator expression returns `None`).
fn nested_body(cx: &mut Compiler<'_>, id: ExprId, kind: Kind, clauses: List<Clause>) {
    let ast = cx.ast;
    let span = ast.span(id);
    cx.set_location(span);
    let sink = kind.sink(cx);
    let source = iterator_parameter(cx);
    let iter = cx.iter_in(source, purpose(ast[clauses][0]));
    clause(cx, clauses, 0, Some(iter), sink);
    cx.set_location(span);
    if let Some(result) = sink.result() {
        cx.return_value(ExprDesc::Temp(result));
    }
}

/// The slot of a nested comprehension's parameter `.0`, the first iterator.
fn iterator_parameter(cx: &Compiler<'_>) -> Reg {
    let unit = cx.unit();
    let scope = cx.scope();
    let parameter = scope.varnames[0];
    let slot = scope
        .lookup(parameter)
        .and_then(|symbol| symbol.slot)
        .expect("`.0` is a fast local");
    Reg::new(unit.slot_base + slot)
}

/// How a clause iterates.
const fn purpose(clause: Clause) -> IterSite {
    if clause.is_async {
        IterSite::AsyncFor
    } else {
        IterSite::For
    }
}

/// Evaluates the first iterable in the enclosing scope and takes its iterator.
fn outermost_iter(cx: &mut Compiler<'_>, clause: Clause) -> Iter {
    let iterable = expr::expr(cx, clause.iter);
    located_iter(cx, clause, iterable)
}

/// `GET_ITER`/`GET_AITER` of `iterable`, attributed to the clause's iterable.
fn located_iter(cx: &mut Compiler<'_>, clause: Clause, iterable: ExprDesc) -> Iter {
    let ast = cx.ast;
    let location = cx.set_location(ast.span(clause.iter));
    let iter = cx.get_iter(iterable, purpose(clause));
    cx.restore_location(location);
    iter
}

/// Clause `index` and everything inside it. `outermost` is the first clause's iterator,
/// already taken; later clauses evaluate their iterable on every pass of the enclosing loop.
fn clause(
    cx: &mut Compiler<'_>,
    clauses: List<Clause>,
    index: usize,
    outermost: Option<Iter>,
    sink: Sink,
) {
    if cx.ast[clauses][index].is_async {
        async_clause(cx, clauses, index, outermost, sink);
    } else {
        sync_clause(cx, clauses, index, outermost, sink);
    }
}

/// The clauses after `index`, or the element once they are all open.
fn inner(cx: &mut Compiler<'_>, clauses: List<Clause>, index: usize, sink: Sink) {
    if index < clauses.len() {
        clause(cx, clauses, index, None, sink);
    } else {
        element(cx, sink);
    }
}

/// A `for` clause in the rotated loop shape (`begin_for`/`end_for`); its `if`s skip to the
/// `ITER_NEXT` at the bottom.
fn sync_clause(
    cx: &mut Compiler<'_>,
    clauses: List<Clause>,
    index: usize,
    outermost: Option<Iter>,
    sink: Sink,
) {
    let ast = cx.ast;
    let current = ast[clauses][index];
    if outermost.is_none()
        && let Some(only) = single_item(cx, current.iter)
    {
        // CPython's fast path for `for y in [f(x)]`: bind the one item, no loop.
        let item = expr::expr(cx, only);
        stmt::store(cx, current.target, item);
        let skip = cx.label();
        conditions(cx, current.ifs, skip);
        inner(cx, clauses, index + 1, sink);
        cx.bind(skip);
        return;
    }
    let iter = if let Some(iter) = outermost {
        iter
    } else {
        let iterable = expr::expr(cx, current.iter);
        located_iter(cx, current, iterable)
    };
    let (item, temporary) = loop_item(cx, current.target);
    let l = cx.begin_for(iter, item);
    if temporary {
        stmt::store(cx, current.target, ExprDesc::Slot(item));
    }
    conditions(cx, current.ifs, l.next());
    inner(cx, clauses, index + 1, sink);
    let location = cx.set_location(ast.span(current.iter));
    cx.end_for(l);
    cx.restore_location(location);
    if temporary {
        cx.regs().free(item);
    }
    if outermost.is_none() {
        cx.regs().free(iter.reg);
    }
}

/// An `async for` clause (the shape of codegen.md §2.3.10): each step awaits `anext()`,
/// and `StopAsyncIteration` from the await ends the loop.
///
/// ```text
/// top:  AITER_NEXT d, it -> exit
///       [region -> H exc]  delegate(d)  [end region]
///       target ← d; ifs -> top; … inner …
///       JMP top
/// H:    LOAD_CONST c, StopAsyncIteration; EXC_MATCH c, exc, c; BR_FALSE c -> re; JMP exit
/// re:   RERAISE exc, 0
/// exit:
/// ```
fn async_clause(
    cx: &mut Compiler<'_>,
    clauses: List<Clause>,
    index: usize,
    outermost: Option<Iter>,
    sink: Sink,
) {
    let ast = cx.ast;
    let current = ast[clauses][index];
    let iter = if let Some(iter) = outermost {
        iter
    } else {
        let iterable = expr::expr(cx, current.iter);
        located_iter(cx, current, iterable)
    };
    let exc = cx.regs().alloc();
    let top = cx.loop_label();
    let exit = cx.label();
    let handler = cx.label();
    cx.bind(top);
    let awaitable = cx.regs().alloc();
    cx.aiter_next(iter, awaitable, exit);
    let region = cx.push_handler(handler, exc);
    let item = cx.delegate(awaitable);
    cx.pop_handler(region);
    stmt::store(cx, current.target, item);
    conditions(cx, current.ifs, top);
    inner(cx, clauses, index + 1, sink);
    cx.jump(top);
    cx.bind(handler);
    end_async_for(cx, exc, exit);
    cx.bind(exit);
    cx.regs().free(exc);
    if outermost.is_none() {
        cx.regs().free(iter.reg);
    }
}

/// The handler of an `async for` step: `StopAsyncIteration` leaves the loop, anything else
/// propagates.
fn end_async_for(cx: &mut Compiler<'_>, exc: Reg, exit: Label) {
    let matched = cx.regs().alloc();
    let class = cx
        .emit()
        .constant(Constant::Intrinsic(Intrinsic::StopAsyncIteration));
    cx.emit().ad(Op::LOAD_CONST, matched, class);
    cx.emit().abc(Op::EXC_MATCH, matched, exc, matched);
    let reraise = cx.label();
    cx.branch_truth(ExprDesc::Temp(matched), BranchSense::IfFalse, reraise);
    cx.jump(exit);
    cx.bind(reraise);
    cx.emit().ad(Op::RERAISE, exc, Flags(0));
}

/// The item of `for y in [e]` / `for y in (e,)` (not starred), for CPython's fast path.
fn single_item(cx: &Compiler<'_>, iterable: ExprId) -> Option<ExprId> {
    let ast = cx.ast;
    let (Expr::List { elts, .. } | Expr::Tuple { elts, .. }) = ast[iterable] else {
        return None;
    };
    let &[only] = &ast[elts] else { return None };
    (!matches!(ast[only], Expr::Starred { .. })).then_some(only)
}

/// Where a loop delivers its items: a plain fast-local target's own slot, else a new
/// temporary (`true`) the body stores from.
fn loop_item(cx: &mut Compiler<'_>, target: ExprId) -> (Reg, bool) {
    if let Expr::Name { id, .. } = cx.ast[target]
        && let Access::Fast(slot) = cx.resolve(id).access
    {
        return (slot, false);
    }
    (cx.regs().alloc(), true)
}

/// A clause's `if`s: each false one jumps to `skip`.
fn conditions(cx: &mut Compiler<'_>, ifs: List<ExprId>, skip: Label) {
    let ast = cx.ast;
    for &condition in &ast[ifs] {
        expr::branch(cx, condition, BranchSense::IfFalse, skip);
    }
}

/// The innermost body: add the element to the result, or yield it.
fn element(cx: &mut Compiler<'_>, sink: Sink) {
    let ast = cx.ast;
    match sink {
        Sink::Add {
            op,
            extend,
            result,
            element,
        } => {
            let (op, operand) = match ast[element] {
                Expr::Starred { value, .. } => (extend, value),
                _ => (op, element),
            };
            let value = expr::expr(cx, operand);
            let location = cx.set_location(ast.span(element));
            let value = cx.materialize_any_reg(value);
            cx.release(value);
            cx.emit().ad(op, result, value.reg());
            cx.restore_location(location);
        }
        Sink::Insert {
            result,
            key,
            value: None,
        } => {
            let mapping = expr::expr(cx, key);
            let location = cx.set_location(ast.span(key));
            let mapping = cx.materialize_any_reg(mapping);
            cx.release(mapping);
            cx.emit().ad(Op::DICT_UPDATE, result, mapping.reg());
            cx.restore_location(location);
        }
        Sink::Insert {
            result,
            key,
            value: Some(value),
        } => {
            let key_value = expr::expr(cx, key);
            let key_value = cx.pin(key_value);
            let item = expr::expr(cx, value);
            let location = cx.set_location(ast.span(key).to(ast.span(value)));
            let (key_value, item) = cx.both_in_regs(key_value, item);
            cx.release_all(&[key_value, item]);
            cx.emit()
                .abc(Op::DICT_SET, result, key_value.reg(), item.reg());
            cx.restore_location(location);
        }
        Sink::Yield(element) => {
            if let Expr::Starred { value, .. } = ast[element] {
                yield_each(cx, element, value);
                return;
            }
            let value = expr::expr(cx, element);
            let location = cx.set_location(ast.span(element));
            let value = cx.materialize_any_reg(value);
            cx.release(value);
            let sent = cx.regs().alloc();
            cx.emit()
                .abc(Op::YIELD, value.reg(), sent, Flags(YIELD_VALUE));
            cx.regs().free(sent);
            cx.restore_location(location);
        }
    }
}

/// A generator expression's starred element `*value`: `for item in value: yield item`, the
/// sent values discarded (CPython 3.15 loops; it does not delegate like `yield from`).
fn yield_each(cx: &mut Compiler<'_>, element: ExprId, value: ExprId) {
    let ast = cx.ast;
    let iterable = expr::expr(cx, value);
    let location = cx.set_location(ast.span(element));
    let iter = cx.get_iter(iterable, IterSite::For);
    let item = cx.regs().alloc();
    let l = cx.begin_for(iter, item);
    let sent = cx.regs().alloc();
    cx.emit().abc(Op::YIELD, item, sent, Flags(YIELD_VALUE));
    cx.regs().free(sent);
    cx.end_for(l);
    cx.regs().free(item);
    cx.regs().free(iter.reg);
    cx.restore_location(location);
}

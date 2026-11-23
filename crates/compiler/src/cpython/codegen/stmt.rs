//! Statements and function definitions: `codegen_visit_stmt` and its helpers in
//! `Python/codegen.c` (control flow and frame-block unwinding, `try`, `with`, imports,
//! assignments, `def` and `lambda` with defaults, annotations and closures).

use frontend::ast::{
    Alias, Arg, Arguments, ArgumentsId, ExceptHandler, Expr, ExprContext, ExprId, List, PyString,
    Stmt, StmtId, WithItem,
};
use frontend::scope::{ScopeFlags, ScopeKey};

use super::expr::clean_doc;
use super::unit::{FBlock, FBlockDatum, FBlockType, ScopeType, UnitInfo, function_like};
use super::{CodeObject, Codegen, Dict, NameOp, R, oparg};
use crate::code::Int;
use crate::cpython::Const;
use crate::cpython::opcode::Opcode;
use crate::cpython::seq::{Label, Loc};

impl Codegen<'_> {
    /// `codegen_visit_stmt`.
    pub(super) fn visit_stmt(&mut self, s: StmtId) -> R {
        let ast = self.ast;
        let loc = self.sloc(s);
        match ast[s] {
            Stmt::FunctionDef { .. } => return self.function(s, false),
            Stmt::AsyncFunctionDef { .. } => return self.function(s, true),
            Stmt::ClassDef { .. } => return self.class(s),
            Stmt::TypeAlias { .. } => return self.typealias(s),
            Stmt::Match { subject, cases } => {
                return self.conditional_block(|c| c.match_(subject, cases));
            }
            Stmt::Return { value } => return self.return_(s, value),
            Stmt::Delete { targets } => self.visit_exprs(targets)?,
            Stmt::Assign { targets, value } => {
                self.visit_expr(value)?;
                let targets = &ast[targets];
                for (i, &target) in targets.iter().enumerate() {
                    if i + 1 < targets.len() {
                        self.addop_i(Opcode::COPY, 1, loc);
                    }
                    self.visit_expr(target)?;
                }
            }
            Stmt::AugAssign { target, op, value } => {
                return self.augassign(loc, target, op, value);
            }
            Stmt::AnnAssign {
                target,
                annotation,
                value,
                simple,
            } => return self.annassign(s, loc, target, annotation, value, simple),
            Stmt::For { .. } => return self.conditional_block(|c| c.for_(s)),
            Stmt::AsyncFor { .. } => return self.conditional_block(|c| c.async_for(s)),
            Stmt::While { test, body, orelse } => {
                return self.conditional_block(|c| c.while_(loc, test, body, orelse));
            }
            Stmt::If { test, body, orelse } => {
                return self.conditional_block(|c| c.if_(test, body, orelse));
            }
            Stmt::Raise { exc, cause } => {
                let mut n = 0;
                if let Some(exc) = exc {
                    self.visit_expr(exc)?;
                    n += 1;
                    if let Some(cause) = cause {
                        self.visit_expr(cause)?;
                        n += 1;
                    }
                }
                self.addop_i(Opcode::RAISE_VARARGS, n, loc);
            }
            Stmt::Try {
                body,
                handlers,
                orelse,
                finalbody,
            } => {
                let parts = TryParts {
                    loc,
                    body,
                    handlers,
                    orelse,
                    finalbody,
                };
                return self.conditional_block(|c| {
                    if finalbody.is_empty() {
                        c.try_except(&parts)
                    } else {
                        c.try_finally(&parts, false)
                    }
                });
            }
            Stmt::TryStar {
                body,
                handlers,
                orelse,
                finalbody,
            } => {
                let parts = TryParts {
                    loc,
                    body,
                    handlers,
                    orelse,
                    finalbody,
                };
                return self.conditional_block(|c| {
                    if finalbody.is_empty() {
                        c.try_star_except(&parts)
                    } else {
                        c.try_finally(&parts, true)
                    }
                });
            }
            Stmt::Assert { test, msg } => return self.assert(loc, test, msg),
            Stmt::Import { names, is_lazy } => return self.import(loc, names, is_lazy),
            Stmt::ImportFrom {
                module,
                names,
                level,
                is_lazy,
            } => {
                let module = module.map_or("", |module| &ast[module]);
                return self.import_from(loc, module, names, level, is_lazy);
            }
            Stmt::Global { .. } | Stmt::Nonlocal { .. } => {}
            Stmt::Expr { value } => return self.stmt_expr(loc, value),
            Stmt::Pass => self.addop(Opcode::NOP, loc),
            Stmt::Break => return self.break_(loc),
            Stmt::Continue => return self.continue_(loc),
            Stmt::With { items, body } => {
                return self.conditional_block(|c| c.with(items, body, 0));
            }
            Stmt::AsyncWith { items, body } => {
                return self.conditional_block(|c| c.async_with(items, body, 0));
            }
        }
        Ok(())
    }

    /// `VISIT_SEQ(c, stmt, ...)`.
    pub(super) fn visit_stmts(&mut self, body: List<StmtId>) -> R {
        let ast = self.ast;
        for &s in &ast[body] {
            self.visit_stmt(s)?;
        }
        Ok(())
    }

    /// `CODEGEN_COND_BLOCK`: `f` inside `_PyCompile_EnterConditionalBlock`.
    fn conditional_block(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.um().in_conditional_block += 1;
        let result = f(self);
        self.um().in_conditional_block -= 1;
        result
    }

    /// `codegen_stmt_expr`.
    fn stmt_expr(&mut self, loc: Loc, value: ExprId) -> R {
        if self.is_constant(value) {
            self.addop(Opcode::NOP, loc);
            return Ok(());
        }
        self.visit_expr(value)?;
        self.addop(Opcode::POP_TOP, Loc::NONE);
        Ok(())
    }

    // ── frame-block unwinding ───────────────────────────────────────────────

    /// `codegen_unwind_fblock`: the code leaving block `info`; keeps the top of the stack when
    /// `preserve_tos`.
    fn unwind_fblock(&mut self, loc: &mut Loc, info: &FBlock, preserve_tos: bool) -> R {
        match info.kind {
            FBlockType::WhileLoop
            | FBlockType::ExceptionHandler
            | FBlockType::ExceptionGroupHandler
            | FBlockType::AsyncComprehensionGenerator
            | FBlockType::InlinedComprehension
            | FBlockType::StopIteration => {}
            FBlockType::ForLoop => {
                if preserve_tos {
                    self.addop_i(Opcode::SWAP, 3, *loc);
                }
                self.addop(Opcode::POP_TOP, *loc);
                self.addop(Opcode::POP_TOP, *loc);
            }
            FBlockType::AsyncForLoop => {
                if preserve_tos {
                    self.addop_i(Opcode::SWAP, 2, *loc);
                }
                self.addop(Opcode::POP_TOP, *loc);
            }
            FBlockType::TryExcept => self.addop(Opcode::POP_BLOCK, *loc),
            FBlockType::FinallyTry => {
                self.addop(Opcode::POP_BLOCK, *loc);
                if preserve_tos {
                    self.push_fblock(
                        *loc,
                        FBlockType::PopValue,
                        Label::NONE,
                        Label::NONE,
                        FBlockDatum::None,
                    )?;
                }
                let FBlockDatum::Finally(body) = info.datum else {
                    unreachable!("a finally block has its body")
                };
                self.visit_stmts(body)?;
                if preserve_tos {
                    self.pop_fblock(FBlockType::PopValue, Label::NONE);
                }
                *loc = Loc::NONE;
            }
            FBlockType::FinallyEnd => {
                if preserve_tos {
                    self.addop_i(Opcode::SWAP, 2, *loc);
                }
                self.addop(Opcode::POP_TOP, *loc);
                if preserve_tos {
                    self.addop_i(Opcode::SWAP, 2, *loc);
                }
                self.addop(Opcode::POP_BLOCK, *loc);
                self.addop(Opcode::POP_EXCEPT, *loc);
            }
            FBlockType::With | FBlockType::AsyncWith => {
                *loc = info.loc;
                self.addop(Opcode::POP_BLOCK, *loc);
                if preserve_tos {
                    self.addop_i(Opcode::SWAP, 3, *loc);
                    self.addop_i(Opcode::SWAP, 2, *loc);
                }
                self.call_exit_with_nones(*loc);
                if info.kind == FBlockType::AsyncWith {
                    self.addop_i(Opcode::GET_AWAITABLE, 2, *loc);
                    self.addop(Opcode::PUSH_NULL, *loc);
                    self.load_const(Const::None, *loc);
                    self.add_yield_from(*loc, true);
                }
                self.addop(Opcode::POP_TOP, *loc);
                *loc = Loc::NONE;
            }
            FBlockType::HandlerCleanup => {
                let name = match info.datum {
                    FBlockDatum::Name(name) => Some(name),
                    _ => None,
                };
                if name.is_some() {
                    self.addop(Opcode::POP_BLOCK, *loc);
                }
                if preserve_tos {
                    self.addop_i(Opcode::SWAP, 2, *loc);
                }
                self.addop(Opcode::POP_BLOCK, *loc);
                self.addop(Opcode::POP_EXCEPT, *loc);
                if let Some(name) = name {
                    let ast = self.ast;
                    self.load_const(Const::None, *loc);
                    self.nameop(*loc, &ast[name], ExprContext::Store);
                    self.nameop(*loc, &ast[name], ExprContext::Del);
                }
            }
            FBlockType::PopValue => {
                if preserve_tos {
                    self.addop_i(Opcode::SWAP, 2, *loc);
                }
                self.addop(Opcode::POP_TOP, *loc);
            }
        }
        Ok(())
    }

    /// `codegen_unwind_fblock_stack`: unwinds every block, or (when `want_loop`) up to the
    /// innermost loop, which it returns.
    fn unwind_fblock_stack(
        &mut self,
        loc: &mut Loc,
        preserve_tos: bool,
        want_loop: bool,
    ) -> R<Option<FBlock>> {
        let Some(top) = self.top_fblock() else {
            return Ok(None);
        };
        if top.kind == FBlockType::ExceptionGroupHandler {
            return Err(Self::error(
                *loc,
                "'break', 'continue' and 'return' cannot appear in an except* block",
            ));
        }
        if want_loop
            && matches!(
                top.kind,
                FBlockType::WhileLoop | FBlockType::ForLoop | FBlockType::AsyncForLoop
            )
        {
            return Ok(Some(top));
        }
        self.pop_fblock(top.kind, top.block);
        self.unwind_fblock(loc, &top, preserve_tos)?;
        let found = self.unwind_fblock_stack(loc, preserve_tos, want_loop)?;
        self.push_fblock(top.loc, top.kind, top.block, top.exit, top.datum)?;
        Ok(found)
    }

    /// `codegen_return`.
    fn return_(&mut self, s: StmtId, value: Option<ExprId>) -> R {
        let mut loc = self.sloc(s);
        let preserve_tos = value.is_some_and(|value| !self.is_constant(value));
        if !function_like(self.ste().kind) {
            return Err(Self::error(loc, "'return' outside function"));
        }
        if value.is_some()
            && self.ste_has(ScopeFlags::COROUTINE)
            && self.ste_has(ScopeFlags::GENERATOR)
        {
            return Err(Self::error(loc, "'return' with value in async generator"));
        }
        match value {
            Some(value) if preserve_tos => self.visit_expr(value)?,
            Some(value) => {
                loc = self.eloc(value);
                self.addop(Opcode::NOP, loc);
            }
            None => {}
        }
        let stmt_loc = self.sloc(s);
        if value.is_none_or(|value| self.eloc(value).line != stmt_loc.line) {
            loc = stmt_loc;
            self.addop(Opcode::NOP, loc);
        }
        self.unwind_fblock_stack(&mut loc, preserve_tos, false)?;
        match value {
            None => self.load_const(Const::None, loc),
            Some(value) if !preserve_tos => {
                let value = self.constant_of(value).expect("a constant return value");
                self.load_const(value, loc);
            }
            Some(_) => {}
        }
        self.addop(Opcode::RETURN_VALUE, loc);
        Ok(())
    }

    /// `codegen_break`.
    fn break_(&mut self, mut loc: Loc) -> R {
        let origin = loc;
        self.addop(Opcode::NOP, loc);
        let Some(the_loop) = self.unwind_fblock_stack(&mut loc, false, true)? else {
            return Err(Self::error(origin, "'break' outside loop"));
        };
        self.unwind_fblock(&mut loc, &the_loop, false)?;
        self.addop_j(Opcode::JUMP, the_loop.exit, loc);
        Ok(())
    }

    /// `codegen_continue`.
    fn continue_(&mut self, mut loc: Loc) -> R {
        let origin = loc;
        self.addop(Opcode::NOP, loc);
        let Some(the_loop) = self.unwind_fblock_stack(&mut loc, false, true)? else {
            return Err(Self::error(origin, "'continue' not properly in loop"));
        };
        self.addop_j(Opcode::JUMP, the_loop.block, loc);
        Ok(())
    }

    // ── control flow ────────────────────────────────────────────────────────

    /// `codegen_if`.
    fn if_(&mut self, test: ExprId, body: List<StmtId>, orelse: List<StmtId>) -> R {
        let end = self.new_label();
        let next = if orelse.is_empty() {
            end
        } else {
            self.new_label()
        };
        self.jump_if(test, next, false)?;
        self.visit_stmts(body)?;
        if !orelse.is_empty() {
            self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
            self.use_label(next);
            self.visit_stmts(orelse)?;
        }
        self.use_label(end);
        Ok(())
    }

    /// `codegen_for`.
    fn for_(&mut self, s: StmtId) -> R {
        let Stmt::For {
            target,
            iter,
            body,
            orelse,
        } = self.ast[s]
        else {
            unreachable!("a for statement")
        };
        let loc = self.sloc(s);
        let start = self.new_label();
        let body_label = self.new_label();
        let cleanup = self.new_label();
        let end = self.new_label();
        self.push_fblock(loc, FBlockType::ForLoop, start, end, FBlockDatum::None)?;
        self.visit_expr(iter)?;
        let loc = self.eloc(iter);
        self.addop_i(Opcode::GET_ITER, 0, loc);
        self.use_label(start);
        self.addop_j(Opcode::FOR_ITER, cleanup, loc);
        let target_loc = self.eloc(target);
        self.addop(Opcode::NOP, target_loc);
        self.use_label(body_label);
        self.visit_expr(target)?;
        self.visit_stmts(body)?;
        self.addop_j(Opcode::JUMP, start, Loc::NONE);
        self.use_label(cleanup);
        self.addop(Opcode::END_FOR, Loc::NONE);
        self.addop(Opcode::POP_ITER, Loc::NONE);
        self.pop_fblock(FBlockType::ForLoop, start);
        self.visit_stmts(orelse)?;
        self.use_label(end);
        Ok(())
    }

    /// `codegen_async_for`.
    fn async_for(&mut self, s: StmtId) -> R {
        let Stmt::AsyncFor {
            target,
            iter,
            body,
            orelse,
        } = self.ast[s]
        else {
            unreachable!("an async for statement")
        };
        let loc = self.sloc(s);
        let start = self.new_label();
        let send = self.new_label();
        let except = self.new_label();
        let end = self.new_label();
        self.visit_expr(iter)?;
        let iter_loc = self.eloc(iter);
        self.addop(Opcode::GET_AITER, iter_loc);
        self.use_label(start);
        self.push_fblock(loc, FBlockType::AsyncForLoop, start, end, FBlockDatum::None)?;
        self.addop_j(Opcode::SETUP_FINALLY, except, loc);
        self.addop(Opcode::GET_ANEXT, loc);
        self.addop(Opcode::PUSH_NULL, loc);
        self.load_const(Const::None, loc);
        self.use_label(send);
        self.add_yield_from(loc, true);
        self.addop(Opcode::POP_BLOCK, loc);
        self.addop(Opcode::NOT_TAKEN, loc);
        self.visit_expr(target)?;
        self.visit_stmts(body)?;
        self.addop_j(Opcode::JUMP, start, Loc::NONE);
        self.pop_fblock(FBlockType::AsyncForLoop, start);
        self.use_label(except);
        self.addop_j(Opcode::END_ASYNC_FOR, send, iter_loc);
        self.visit_stmts(orelse)?;
        self.use_label(end);
        Ok(())
    }

    /// `codegen_while`.
    fn while_(&mut self, loc: Loc, test: ExprId, body: List<StmtId>, orelse: List<StmtId>) -> R {
        let top = self.new_label();
        let end = self.new_label();
        let anchor = self.new_label();
        self.use_label(top);
        self.push_fblock(loc, FBlockType::WhileLoop, top, end, FBlockDatum::None)?;
        self.jump_if(test, anchor, false)?;
        self.visit_stmts(body)?;
        self.addop_j(Opcode::JUMP, top, Loc::NONE);
        self.pop_fblock(FBlockType::WhileLoop, top);
        self.use_label(anchor);
        self.visit_stmts(orelse)?;
        self.use_label(end);
        Ok(())
    }

    // ── try ─────────────────────────────────────────────────────────────────

    /// `codegen_pop_except_and_reraise`.
    fn pop_except_and_reraise(&mut self, loc: Loc) {
        self.addop_i(Opcode::COPY, 3, loc);
        self.addop(Opcode::POP_EXCEPT, loc);
        self.addop_i(Opcode::RERAISE, 1, loc);
    }

    /// `codegen_try_finally` and `codegen_try_star_finally`.
    fn try_finally(&mut self, parts: &TryParts, star: bool) -> R {
        let loc = parts.loc;
        let body = self.new_label();
        let end = self.new_label();
        let exit = self.new_label();
        let cleanup = self.new_label();
        self.addop_j(Opcode::SETUP_FINALLY, end, loc);
        self.use_label(body);
        self.push_fblock(
            loc,
            FBlockType::FinallyTry,
            body,
            end,
            FBlockDatum::Finally(parts.finalbody),
        )?;
        if parts.handlers.is_empty() {
            self.visit_stmts(parts.body)?;
        } else if star {
            self.try_star_except(parts)?;
        } else {
            self.try_except(parts)?;
        }
        self.addop(Opcode::POP_BLOCK, Loc::NONE);
        self.pop_fblock(FBlockType::FinallyTry, body);
        self.visit_stmts(parts.finalbody)?;
        self.addop_j(Opcode::JUMP_NO_INTERRUPT, exit, Loc::NONE);
        self.use_label(end);
        self.addop_j(Opcode::SETUP_CLEANUP, cleanup, Loc::NONE);
        self.addop(Opcode::PUSH_EXC_INFO, Loc::NONE);
        self.push_fblock(
            Loc::NONE,
            FBlockType::FinallyEnd,
            end,
            Label::NONE,
            FBlockDatum::None,
        )?;
        self.visit_stmts(parts.finalbody)?;
        self.pop_fblock(FBlockType::FinallyEnd, end);
        self.addop_i(Opcode::RERAISE, 0, Loc::NONE);
        self.use_label(cleanup);
        self.pop_except_and_reraise(Loc::NONE);
        self.use_label(exit);
        Ok(())
    }

    /// `name = None; del name` after an `except ... as name` body (artificial).
    fn clear_handler_name(&mut self, name: &str) {
        self.load_const(Const::None, Loc::NONE);
        self.nameop(Loc::NONE, name, ExprContext::Store);
        self.nameop(Loc::NONE, name, ExprContext::Del);
    }

    /// `codegen_try_except`.
    fn try_except(&mut self, parts: &TryParts) -> R {
        let ast = self.ast;
        let loc = parts.loc;
        let body = self.new_label();
        let mut except = self.new_label();
        let end = self.new_label();
        let cleanup = self.new_label();
        self.addop_j(Opcode::SETUP_FINALLY, except, loc);
        self.use_label(body);
        self.push_fblock(
            loc,
            FBlockType::TryExcept,
            body,
            Label::NONE,
            FBlockDatum::None,
        )?;
        self.visit_stmts(parts.body)?;
        self.pop_fblock(FBlockType::TryExcept, body);
        self.addop(Opcode::POP_BLOCK, Loc::NONE);
        self.visit_stmts(parts.orelse)?;
        self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
        let handlers = &ast[parts.handlers];
        let n = handlers.len();
        self.use_label(except);
        self.addop_j(Opcode::SETUP_CLEANUP, cleanup, Loc::NONE);
        self.addop(Opcode::PUSH_EXC_INFO, Loc::NONE);
        self.push_fblock(
            loc,
            FBlockType::ExceptionHandler,
            Label::NONE,
            Label::NONE,
            FBlockDatum::None,
        )?;
        for (i, handler) in handlers.iter().enumerate() {
            let hloc = self.loc(handler.span);
            if handler.type_.is_none() && i + 1 < n {
                return Err(Self::error(hloc, "default 'except:' must be last"));
            }
            except = self.new_label();
            if let Some(type_) = handler.type_ {
                self.visit_expr(type_)?;
                self.addop(Opcode::CHECK_EXC_MATCH, hloc);
                self.addop_j(Opcode::POP_JUMP_IF_FALSE, except, hloc);
            }
            if let Some(name) = handler.name {
                let name_text = &ast[name];
                let cleanup_end = self.new_label();
                let cleanup_body = self.new_label();
                self.nameop(hloc, name_text, ExprContext::Store);
                self.addop_j(Opcode::SETUP_CLEANUP, cleanup_end, hloc);
                self.use_label(cleanup_body);
                self.push_fblock(
                    hloc,
                    FBlockType::HandlerCleanup,
                    cleanup_body,
                    Label::NONE,
                    FBlockDatum::Name(name),
                )?;
                self.visit_stmts(handler.body)?;
                self.pop_fblock(FBlockType::HandlerCleanup, cleanup_body);
                self.addop(Opcode::POP_BLOCK, Loc::NONE);
                self.addop(Opcode::POP_BLOCK, Loc::NONE);
                self.addop(Opcode::POP_EXCEPT, Loc::NONE);
                self.clear_handler_name(name_text);
                self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
                self.use_label(cleanup_end);
                self.clear_handler_name(name_text);
                self.addop_i(Opcode::RERAISE, 1, Loc::NONE);
            } else {
                let cleanup_body = self.new_label();
                self.addop(Opcode::POP_TOP, hloc);
                self.use_label(cleanup_body);
                self.push_fblock(
                    hloc,
                    FBlockType::HandlerCleanup,
                    cleanup_body,
                    Label::NONE,
                    FBlockDatum::None,
                )?;
                self.visit_stmts(handler.body)?;
                self.pop_fblock(FBlockType::HandlerCleanup, cleanup_body);
                self.addop(Opcode::POP_BLOCK, Loc::NONE);
                self.addop(Opcode::POP_EXCEPT, Loc::NONE);
                self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
            }
            self.use_label(except);
        }
        self.pop_fblock(FBlockType::ExceptionHandler, Label::NONE);
        self.addop_i(Opcode::RERAISE, 0, Loc::NONE);
        self.use_label(cleanup);
        self.pop_except_and_reraise(Loc::NONE);
        self.use_label(end);
        Ok(())
    }

    /// `codegen_try_star_except`.
    fn try_star_except(&mut self, parts: &TryParts) -> R {
        let ast = self.ast;
        let loc = parts.loc;
        let body = self.new_label();
        let mut except = self.new_label();
        let orelse = self.new_label();
        let end = self.new_label();
        let cleanup = self.new_label();
        let reraise_star = self.new_label();
        self.addop_j(Opcode::SETUP_FINALLY, except, loc);
        self.use_label(body);
        self.push_fblock(
            loc,
            FBlockType::TryExcept,
            body,
            Label::NONE,
            FBlockDatum::None,
        )?;
        self.visit_stmts(parts.body)?;
        self.pop_fblock(FBlockType::TryExcept, body);
        self.addop(Opcode::POP_BLOCK, Loc::NONE);
        self.addop_j(Opcode::JUMP_NO_INTERRUPT, orelse, Loc::NONE);
        let handlers: &[ExceptHandler] = &ast[parts.handlers];
        let n = handlers.len();
        self.use_label(except);
        self.addop_j(Opcode::SETUP_CLEANUP, cleanup, Loc::NONE);
        self.addop(Opcode::PUSH_EXC_INFO, Loc::NONE);
        self.push_fblock(
            loc,
            FBlockType::ExceptionGroupHandler,
            Label::NONE,
            Label::NONE,
            FBlockDatum::None,
        )?;
        for (i, handler) in handlers.iter().enumerate() {
            let hloc = self.loc(handler.span);
            except = self.new_label();
            let except_with_error = self.new_label();
            let no_match = self.new_label();
            if i == 0 {
                self.addop_i(Opcode::BUILD_LIST, 0, hloc);
                self.addop_i(Opcode::COPY, 2, hloc);
            }
            if let Some(type_) = handler.type_ {
                self.visit_expr(type_)?;
                self.addop(Opcode::CHECK_EG_MATCH, hloc);
                self.addop_i(Opcode::COPY, 1, hloc);
                self.addop_j(Opcode::POP_JUMP_IF_NONE, no_match, hloc);
            }
            let cleanup_end = self.new_label();
            let cleanup_body = self.new_label();
            match handler.name {
                Some(name) => self.nameop(hloc, &ast[name], ExprContext::Store),
                None => self.addop(Opcode::POP_TOP, hloc),
            }
            self.addop_j(Opcode::SETUP_CLEANUP, cleanup_end, hloc);
            self.use_label(cleanup_body);
            let datum = handler.name.map_or(FBlockDatum::None, FBlockDatum::Name);
            self.push_fblock(
                hloc,
                FBlockType::HandlerCleanup,
                cleanup_body,
                Label::NONE,
                datum,
            )?;
            self.visit_stmts(handler.body)?;
            self.pop_fblock(FBlockType::HandlerCleanup, cleanup_body);
            self.addop(Opcode::POP_BLOCK, Loc::NONE);
            if let Some(name) = handler.name {
                self.clear_handler_name(&ast[name]);
            }
            self.addop_j(Opcode::JUMP_NO_INTERRUPT, except, Loc::NONE);
            self.use_label(cleanup_end);
            if let Some(name) = handler.name {
                self.clear_handler_name(&ast[name]);
            }
            self.addop_i(Opcode::LIST_APPEND, 3, Loc::NONE);
            self.addop(Opcode::POP_TOP, Loc::NONE);
            self.addop_j(Opcode::JUMP_NO_INTERRUPT, except_with_error, Loc::NONE);
            self.use_label(except);
            self.addop(Opcode::NOP, Loc::NONE);
            self.addop_j(Opcode::JUMP_NO_INTERRUPT, except_with_error, Loc::NONE);
            self.use_label(no_match);
            self.addop(Opcode::POP_TOP, hloc);
            self.use_label(except_with_error);
            if i + 1 == n {
                self.addop_i(Opcode::LIST_APPEND, 1, Loc::NONE);
                self.addop_j(Opcode::JUMP_NO_INTERRUPT, reraise_star, Loc::NONE);
            }
        }
        self.pop_fblock(FBlockType::ExceptionGroupHandler, Label::NONE);
        let reraise = self.new_label();
        self.use_label(reraise_star);
        self.addop_i(
            Opcode::CALL_INTRINSIC_2,
            oparg::INTRINSIC_PREP_RERAISE_STAR,
            Loc::NONE,
        );
        self.addop_i(Opcode::COPY, 1, Loc::NONE);
        self.addop_j(Opcode::POP_JUMP_IF_NOT_NONE, reraise, Loc::NONE);
        self.addop(Opcode::POP_TOP, Loc::NONE);
        self.addop(Opcode::POP_BLOCK, Loc::NONE);
        self.addop(Opcode::POP_EXCEPT, Loc::NONE);
        self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
        self.use_label(reraise);
        self.addop(Opcode::POP_BLOCK, Loc::NONE);
        self.addop_i(Opcode::SWAP, 2, Loc::NONE);
        self.addop(Opcode::POP_EXCEPT, Loc::NONE);
        self.addop_i(Opcode::RERAISE, 0, Loc::NONE);
        self.use_label(cleanup);
        self.pop_except_and_reraise(Loc::NONE);
        self.use_label(orelse);
        self.visit_stmts(parts.orelse)?;
        self.use_label(end);
        Ok(())
    }

    // ── with ────────────────────────────────────────────────────────────────

    /// `codegen_call_exit_with_nones`.
    fn call_exit_with_nones(&mut self, loc: Loc) {
        self.load_const(Const::None, loc);
        self.load_const(Const::None, loc);
        self.load_const(Const::None, loc);
        self.addop_i(Opcode::CALL, 3, loc);
    }

    /// `codegen_with_except_finish`.
    fn with_except_finish(&mut self, cleanup: Label) {
        let suppress = self.new_label();
        self.addop(Opcode::TO_BOOL, Loc::NONE);
        self.addop_j(Opcode::POP_JUMP_IF_TRUE, suppress, Loc::NONE);
        self.addop_i(Opcode::RERAISE, 2, Loc::NONE);
        self.use_label(suppress);
        self.addop(Opcode::POP_TOP, Loc::NONE);
        self.addop(Opcode::POP_BLOCK, Loc::NONE);
        self.addop(Opcode::POP_EXCEPT, Loc::NONE);
        self.addop(Opcode::POP_TOP, Loc::NONE);
        self.addop(Opcode::POP_TOP, Loc::NONE);
        self.addop(Opcode::POP_TOP, Loc::NONE);
        let exit = self.new_label();
        self.addop_j(Opcode::JUMP_NO_INTERRUPT, exit, Loc::NONE);
        self.use_label(cleanup);
        self.pop_except_and_reraise(Loc::NONE);
        self.use_label(exit);
    }

    /// `codegen_with_inner`: item `pos` of a `with` statement and what it encloses.
    fn with(&mut self, items: List<WithItem>, body: List<StmtId>, pos: usize) -> R {
        let item = self.ast[items][pos];
        let block = self.new_label();
        let fin = self.new_label();
        let exit = self.new_label();
        let cleanup = self.new_label();
        self.visit_expr(item.context_expr)?;
        let loc = self.eloc(item.context_expr);
        self.addop_i(Opcode::COPY, 1, loc);
        self.addop_i(Opcode::LOAD_SPECIAL, oparg::SPECIAL_EXIT, loc);
        self.addop_i(Opcode::SWAP, 2, loc);
        self.addop_i(Opcode::SWAP, 3, loc);
        self.addop_i(Opcode::LOAD_SPECIAL, oparg::SPECIAL_ENTER, loc);
        self.addop_i(Opcode::CALL, 0, loc);
        self.addop_j(Opcode::SETUP_WITH, fin, loc);
        self.use_label(block);
        self.push_fblock(loc, FBlockType::With, block, fin, FBlockDatum::None)?;
        match item.optional_vars {
            Some(target) => self.visit_expr(target)?,
            None => self.addop(Opcode::POP_TOP, loc),
        }
        if pos + 1 == items.len() {
            self.visit_stmts(body)?;
        } else {
            self.with(items, body, pos + 1)?;
        }
        self.addop(Opcode::POP_BLOCK, Loc::NONE);
        self.pop_fblock(FBlockType::With, block);
        self.call_exit_with_nones(loc);
        self.addop(Opcode::POP_TOP, loc);
        self.addop_j(Opcode::JUMP, exit, loc);
        self.use_label(fin);
        self.addop_j(Opcode::SETUP_CLEANUP, cleanup, loc);
        self.addop(Opcode::PUSH_EXC_INFO, loc);
        self.addop(Opcode::WITH_EXCEPT_START, loc);
        self.with_except_finish(cleanup);
        self.use_label(exit);
        Ok(())
    }

    /// `codegen_async_with_inner`.
    fn async_with(&mut self, items: List<WithItem>, body: List<StmtId>, pos: usize) -> R {
        let item = self.ast[items][pos];
        let block = self.new_label();
        let fin = self.new_label();
        let exit = self.new_label();
        let cleanup = self.new_label();
        self.visit_expr(item.context_expr)?;
        let loc = self.eloc(item.context_expr);
        self.addop_i(Opcode::COPY, 1, loc);
        self.addop_i(Opcode::LOAD_SPECIAL, oparg::SPECIAL_AEXIT, loc);
        self.addop_i(Opcode::SWAP, 2, loc);
        self.addop_i(Opcode::SWAP, 3, loc);
        self.addop_i(Opcode::LOAD_SPECIAL, oparg::SPECIAL_AENTER, loc);
        self.addop_i(Opcode::CALL, 0, loc);
        self.addop_i(Opcode::GET_AWAITABLE, 1, loc);
        self.addop(Opcode::PUSH_NULL, loc);
        self.load_const(Const::None, loc);
        self.add_yield_from(loc, true);
        self.addop_j(Opcode::SETUP_WITH, fin, loc);
        self.use_label(block);
        self.push_fblock(loc, FBlockType::AsyncWith, block, fin, FBlockDatum::None)?;
        match item.optional_vars {
            Some(target) => self.visit_expr(target)?,
            None => self.addop(Opcode::POP_TOP, loc),
        }
        if pos + 1 == items.len() {
            self.visit_stmts(body)?;
        } else {
            self.async_with(items, body, pos + 1)?;
        }
        self.pop_fblock(FBlockType::AsyncWith, block);
        self.addop(Opcode::POP_BLOCK, loc);
        self.call_exit_with_nones(loc);
        self.addop_i(Opcode::GET_AWAITABLE, 2, loc);
        self.addop(Opcode::PUSH_NULL, loc);
        self.load_const(Const::None, loc);
        self.add_yield_from(loc, true);
        self.addop(Opcode::POP_TOP, loc);
        self.addop_j(Opcode::JUMP, exit, loc);
        self.use_label(fin);
        self.addop_j(Opcode::SETUP_CLEANUP, cleanup, loc);
        self.addop(Opcode::PUSH_EXC_INFO, loc);
        self.addop(Opcode::WITH_EXCEPT_START, loc);
        self.addop_i(Opcode::GET_AWAITABLE, 2, loc);
        self.addop(Opcode::PUSH_NULL, loc);
        self.load_const(Const::None, loc);
        self.add_yield_from(loc, true);
        self.with_except_finish(cleanup);
        self.use_label(exit);
        Ok(())
    }

    // ── simple statements ───────────────────────────────────────────────────

    /// `codegen_assert`.
    fn assert(&mut self, loc: Loc, test: ExprId, msg: Option<ExprId>) -> R {
        if self.options.optimize > 0 {
            return Ok(());
        }
        let end = self.new_label();
        self.jump_if(test, end, true)?;
        self.addop_i(
            Opcode::LOAD_COMMON_CONSTANT,
            oparg::CONSTANT_ASSERTIONERROR,
            loc,
        );
        if let Some(msg) = msg {
            self.visit_expr(msg)?;
            self.addop_i(Opcode::CALL, 0, loc);
        }
        let test_loc = self.eloc(test);
        self.addop_i(Opcode::RAISE_VARARGS, 1, test_loc);
        self.use_label(end);
        Ok(())
    }

    /// `codegen_augassign`.
    fn augassign(
        &mut self,
        stmt_loc: Loc,
        target: ExprId,
        op: frontend::ast::Operator,
        value: ExprId,
    ) -> R {
        let ast = self.ast;
        let loc = self.eloc(target);
        match ast[target] {
            Expr::Attribute {
                value: object,
                attr,
                ..
            } => {
                self.visit_expr(object)?;
                self.addop_i(Opcode::COPY, 1, loc);
                let loc = self.update_start_location_to_match_attr(loc, target);
                self.addop_name(NameOp::Op(Opcode::LOAD_ATTR), Dict::Names, &ast[attr], loc);
            }
            Expr::Subscript {
                value: object,
                slice,
                ..
            } => {
                self.visit_expr(object)?;
                if self.is_two_element_slice(slice) {
                    self.slice_two_parts(slice)?;
                    self.addop_i(Opcode::COPY, 3, loc);
                    self.addop_i(Opcode::COPY, 3, loc);
                    self.addop_i(Opcode::COPY, 3, loc);
                    self.addop(Opcode::BINARY_SLICE, loc);
                } else {
                    self.visit_expr(slice)?;
                    self.addop_i(Opcode::COPY, 2, loc);
                    self.addop_i(Opcode::COPY, 2, loc);
                    self.addop_i(Opcode::BINARY_OP, oparg::NB_SUBSCR, loc);
                }
            }
            Expr::Name { id, .. } => self.nameop(loc, &ast[id], ExprContext::Load),
            _ => {
                return Err(Self::error(
                    loc,
                    "invalid node type for augmented assignment",
                ));
            }
        }
        self.visit_expr(value)?;
        self.addop_binary(stmt_loc, op, true);
        match ast[target] {
            Expr::Attribute { attr, .. } => {
                let loc = self.update_start_location_to_match_attr(loc, target);
                self.addop_i(Opcode::SWAP, 2, loc);
                self.addop_name(NameOp::Op(Opcode::STORE_ATTR), Dict::Names, &ast[attr], loc);
            }
            Expr::Subscript { slice, .. } => {
                if self.is_two_element_slice(slice) {
                    self.addop_i(Opcode::SWAP, 4, loc);
                    self.addop_i(Opcode::SWAP, 3, loc);
                    self.addop_i(Opcode::SWAP, 2, loc);
                    self.addop(Opcode::STORE_SLICE, loc);
                } else {
                    self.addop_i(Opcode::SWAP, 3, loc);
                    self.addop_i(Opcode::SWAP, 2, loc);
                    self.addop(Opcode::STORE_SUBSCR, loc);
                }
            }
            Expr::Name { id, .. } => self.nameop(loc, &ast[id], ExprContext::Store),
            _ => unreachable!("checked above"),
        }
        Ok(())
    }

    /// `codegen_check_ann_expr`.
    fn check_ann_expr(&mut self, e: ExprId) -> R {
        self.visit_expr(e)?;
        let loc = self.eloc(e);
        self.addop(Opcode::POP_TOP, loc);
        Ok(())
    }

    /// `codegen_check_ann_subscr`.
    fn check_ann_subscr(&mut self, e: ExprId) -> R {
        let ast = self.ast;
        match ast[e] {
            Expr::Slice { lower, upper, step } => {
                for part in [lower, upper, step].into_iter().flatten() {
                    self.check_ann_expr(part)?;
                }
                Ok(())
            }
            Expr::Tuple { elts, .. } => {
                for &elt in &ast[elts] {
                    self.check_ann_subscr(elt)?;
                }
                Ok(())
            }
            _ => self.check_ann_expr(e),
        }
    }

    /// `codegen_annassign`: the assignment, then for a simple name in a module or class body
    /// the annotation (stored, or deferred to `__annotate__`), else the evaluation of an
    /// attribute or subscript target's parts.
    fn annassign(
        &mut self,
        s: StmtId,
        loc: Loc,
        target: ExprId,
        annotation: ExprId,
        value: Option<ExprId>,
        simple: bool,
    ) -> R {
        let module_or_class = matches!(self.u().scope_type, ScopeType::Module | ScopeType::Class);
        let future_annotations = self.options.future & oparg::CO_FUTURE_ANNOTATIONS != 0;
        let ast = self.ast;
        if let Some(value) = value {
            self.visit_expr(value)?;
            self.visit_expr(target)?;
        }
        match ast[target] {
            Expr::Name { id, .. } if simple && module_or_class && future_annotations => {
                self.visit_annexpr(annotation);
                self.addop_name(
                    NameOp::Op(Opcode::LOAD_NAME),
                    Dict::Names,
                    "__annotations__",
                    loc,
                );
                let mangled = self.maybe_mangle(&ast[id]).into_owned();
                self.load_const(Const::str(&mangled), loc);
                self.addop(Opcode::STORE_SUBSCR, loc);
            }
            Expr::Name { .. } => {
                if simple
                    && module_or_class
                    && let Some(index) = self.add_deferred_annotation(s)
                {
                    if self.u().scope_type == ScopeType::Class {
                        self.addop_n(
                            Opcode::LOAD_DEREF,
                            Dict::Cellvars,
                            "__conditional_annotations__",
                            loc,
                        );
                    } else {
                        self.addop_n(
                            Opcode::LOAD_NAME,
                            Dict::Names,
                            "__conditional_annotations__",
                            loc,
                        );
                    }
                    self.load_const(Const::Int(Int::Small(index)), loc);
                    self.addop_i(Opcode::SET_ADD, 1, loc);
                    self.addop(Opcode::POP_TOP, loc);
                }
            }
            Expr::Attribute { value: object, .. } => {
                if value.is_none() {
                    self.check_ann_expr(object)?;
                }
            }
            Expr::Subscript {
                value: object,
                slice,
                ..
            } => {
                if value.is_none() {
                    self.check_ann_expr(object)?;
                    self.check_ann_subscr(slice)?;
                }
            }
            _ => {
                return Err(Self::error(
                    loc,
                    "invalid node type for annotated assignment",
                ));
            }
        }
        Ok(())
    }

    /// `codegen_import_as`: binds `asname` to the submodule `name` names.
    fn import_as(&mut self, loc: Loc, name: &str, asname: &str) {
        let mut parts = name.split('.');
        parts.next();
        let attrs: Vec<&str> = parts.collect();
        if attrs.is_empty() {
            self.nameop(loc, asname, ExprContext::Store);
            return;
        }
        for (i, attr) in attrs.iter().enumerate() {
            self.addop_n(Opcode::IMPORT_FROM, Dict::Names, attr, loc);
            if i + 1 == attrs.len() {
                break;
            }
            self.addop_i(Opcode::SWAP, 2, loc);
            self.addop(Opcode::POP_TOP, loc);
        }
        self.nameop(loc, asname, ExprContext::Store);
        self.addop(Opcode::POP_TOP, loc);
    }

    /// `codegen_validate_lazy_import`.
    fn validate_lazy_import(&self, loc: Loc) -> R {
        if self.u().scope_type != ScopeType::Module {
            return Err(Self::error(
                loc,
                "lazy imports only allowed in module scope",
            ));
        }
        Ok(())
    }

    /// The low bits of `IMPORT_NAME`'s argument: 1 lazy, 2 forced eager, 0 default.
    fn import_mode(&self, loc: Loc, is_lazy: bool, star: bool) -> R<i32> {
        if is_lazy {
            self.validate_lazy_import(loc)?;
            return Ok(1);
        }
        Ok(
            if self.in_exception_handler() || self.u().scope_type != ScopeType::Module || star {
                2
            } else {
                0
            },
        )
    }

    /// `codegen_import`.
    fn import(&mut self, loc: Loc, names: List<Alias>, is_lazy: bool) -> R {
        let ast = self.ast;
        for alias in &ast[names] {
            let name = &ast[alias.name];
            self.load_const(Const::Int(Int::Small(0)), loc);
            self.load_const(Const::None, loc);
            let mode = self.import_mode(loc, is_lazy, false)?;
            self.addop_name_custom(Opcode::IMPORT_NAME, Dict::Names, name, 2, mode, loc);
            if let Some(asname) = alias.asname {
                self.import_as(loc, name, &ast[asname]);
            } else {
                let base = name.split('.').next().unwrap_or(name);
                self.nameop(loc, base, ExprContext::Store);
            }
        }
        Ok(())
    }

    /// `codegen_from_import`.
    fn import_from(
        &mut self,
        loc: Loc,
        module: &str,
        names: List<Alias>,
        level: u32,
        is_lazy: bool,
    ) -> R {
        let ast = self.ast;
        let aliases = &ast[names];
        self.load_const(Const::Int(Int::Small(i64::from(level))), loc);
        let tuple = aliases
            .iter()
            .map(|alias| Const::str(&ast[alias.name]))
            .collect();
        self.load_const(Const::Tuple(tuple), loc);
        let star = aliases.first().is_some_and(|alias| &ast[alias.name] == "*");
        if is_lazy && star {
            return Err(Self::error(loc, "cannot lazy import *"));
        }
        let mode = self.import_mode(loc, is_lazy, star)?;
        self.addop_name_custom(Opcode::IMPORT_NAME, Dict::Names, module, 2, mode, loc);
        for (i, alias) in aliases.iter().enumerate() {
            let name = &ast[alias.name];
            if i == 0 && name.starts_with('*') {
                debug_assert_eq!(aliases.len(), 1);
                self.addop_i(Opcode::CALL_INTRINSIC_1, oparg::INTRINSIC_IMPORT_STAR, loc);
                self.addop(Opcode::POP_TOP, Loc::NONE);
                return Ok(());
            }
            self.addop_name(NameOp::Op(Opcode::IMPORT_FROM), Dict::Names, name, loc);
            let store = alias.asname.map_or(name, |asname| &ast[asname]);
            self.nameop(loc, store, ExprContext::Store);
        }
        self.addop(Opcode::POP_TOP, loc);
        Ok(())
    }

    // ── functions ───────────────────────────────────────────────────────────

    /// `codegen_decorators`.
    fn decorators(&mut self, decorators: List<ExprId>) -> R {
        self.visit_exprs(decorators)
    }

    /// `codegen_apply_decorators`.
    fn apply_decorators(&mut self, decorators: List<ExprId>) {
        let ast = self.ast;
        for &decorator in ast[decorators].iter().rev() {
            let loc = self.eloc(decorator);
            self.addop_i(Opcode::CALL, 0, loc);
        }
    }

    /// `codegen_kwonlydefaults`: pushes a dict of the keyword-only defaults; whether it did.
    fn kwonlydefaults(&mut self, loc: Loc, args: &Arguments) -> R<bool> {
        let ast = self.ast;
        let mut count = 0;
        for (arg, default) in ast[args.kwonlyargs].iter().zip(&ast[args.kw_defaults]) {
            if let Some(default) = *default {
                count += 1;
                let mangled = self.maybe_mangle(&ast[arg.arg]).into_owned();
                self.load_const(Const::str(&mangled), loc);
                self.visit_expr(default)?;
            }
        }
        if count > 0 {
            self.addop_i(Opcode::BUILD_MAP, count, loc);
        }
        Ok(count > 0)
    }

    /// `codegen_default_arguments`: pushes the defaults tuple and kwdefaults dict; the
    /// `MAKE_FUNCTION_*` flags for them.
    fn default_arguments(&mut self, loc: Loc, args: ArgumentsId) -> R<i32> {
        let ast = self.ast;
        let args = ast[args];
        let mut funcflags = 0;
        if !args.defaults.is_empty() {
            self.visit_exprs(args.defaults)?;
            self.addop_i(Opcode::BUILD_TUPLE, args.defaults.len() as i32, loc);
            funcflags |= oparg::MAKE_FUNCTION_DEFAULTS;
        }
        if self.kwonlydefaults(loc, &args)? {
            funcflags |= oparg::MAKE_FUNCTION_KWDEFAULTS;
        }
        Ok(funcflags)
    }

    /// `codegen_argannotation`.
    fn argannotation(&mut self, loc: Loc, name: &str, annotation: Option<ExprId>) -> R<u32> {
        let ast = self.ast;
        let Some(annotation) = annotation else {
            return Ok(0);
        };
        let mangled = self.maybe_mangle(name).into_owned();
        self.load_const(Const::str(&mangled), loc);
        if self.options.future & oparg::CO_FUTURE_ANNOTATIONS != 0 {
            self.visit_annexpr(annotation);
        } else if let Expr::Starred { value, .. } = ast[annotation] {
            self.visit_expr(value)?;
            self.addop_i(Opcode::UNPACK_SEQUENCE, 1, loc);
        } else {
            self.visit_expr(annotation)?;
        }
        Ok(1)
    }

    /// `codegen_visit_annexpr`: an annotation as its source text.
    fn visit_annexpr(&mut self, annotation: ExprId) {
        let loc = self.eloc(annotation);
        let mut text = PyString::new();
        for cp in self.expr_as_unicode(annotation) {
            text.push_code_point(cp);
        }
        self.load_const(Const::Str(text), loc);
    }

    /// `codegen_argannotations`.
    fn argannotations(&mut self, loc: Loc, args: List<Arg>) -> R<u32> {
        let ast = self.ast;
        let mut count = 0;
        for arg in &ast[args] {
            count += self.argannotation(loc, &ast[arg.arg], arg.annotation)?;
        }
        Ok(count)
    }

    /// Whether a `def` has any annotation (`ste_annotations_used` of its `__annotate__`).
    fn annotations_used(&self, args: &Arguments, returns: Option<ExprId>) -> bool {
        let ast = self.ast;
        let annotated = |list: List<Arg>| ast[list].iter().any(|arg| arg.annotation.is_some());
        returns.is_some()
            || annotated(args.posonlyargs)
            || annotated(args.args)
            || annotated(args.kwonlyargs)
            || args.vararg.is_some_and(|arg| arg.annotation.is_some())
            || args.kwarg.is_some_and(|arg| arg.annotation.is_some())
    }

    /// `codegen_function_annotations`: builds the `__annotate__` function of `def` `s`; the
    /// `MAKE_FUNCTION_ANNOTATE` flag if there is one.
    fn function_annotations(
        &mut self,
        loc: Loc,
        s: StmtId,
        args: ArgumentsId,
        returns: Option<ExprId>,
    ) -> R<i32> {
        let ast = self.ast;
        let args = ast[args];
        if !self.annotations_used(&args, returns) {
            return Ok(0);
        }
        let ste = self
            .table
            .scope_for(ScopeKey::Annotations(s))
            .expect("a def has an annotation scope");
        self.setup_annotations_scope(loc, ste, "__annotate__");
        let mut count = 0;
        count += self.argannotations(loc, args.posonlyargs)?;
        count += self.argannotations(loc, args.args)?;
        if let Some(vararg) = args.vararg {
            count += self.argannotation(loc, &ast[vararg.arg], vararg.annotation)?;
        }
        count += self.argannotations(loc, args.kwonlyargs)?;
        if let Some(kwarg) = args.kwarg {
            count += self.argannotation(loc, &ast[kwarg.arg], kwarg.annotation)?;
        }
        count += self.argannotation(loc, "return", returns)?;
        self.addop_i(Opcode::BUILD_MAP, count as i32, loc);
        self.finish_annotations_scope(loc)?;
        Ok(oparg::MAKE_FUNCTION_ANNOTATE)
    }

    /// `codegen_setup_annotations_scope` with `codegen_emit_annotations_prologue`: enters
    /// annotation scope `ste` named `name`.
    pub(super) fn setup_annotations_scope(
        &mut self,
        loc: Loc,
        ste: frontend::scope::ScopeId,
        name: &str,
    ) {
        let info = UnitInfo {
            posonlyargcount: 1,
            ..UnitInfo::new(name, ScopeType::Annotations, loc.line)
        };
        self.enter_scope(info, ste);
        debug_assert!(!self.has_docstring());
        self.addop_i(Opcode::LOAD_FAST, 0, loc);
        self.load_const(
            Const::Int(Int::Small(oparg::ANNOTATE_FORMAT_VALUE_WITH_FAKE_GLOBALS)),
            loc,
        );
        self.addcompare(loc, frontend::ast::CmpOp::Gt);
        let body = self.new_label();
        self.addop_j(Opcode::POP_JUMP_IF_FALSE, body, loc);
        self.addop_i(
            Opcode::LOAD_COMMON_CONSTANT,
            oparg::CONSTANT_NOTIMPLEMENTEDERROR,
            loc,
        );
        self.addop_i(Opcode::RAISE_VARARGS, 1, loc);
        self.use_label(body);
    }

    /// `codegen_finish_annotations_scope`: the `__annotate__` function, its parameter named
    /// `format`.
    pub(super) fn finish_annotations_scope(&mut self, loc: Loc) -> R {
        self.addop(Opcode::RETURN_VALUE, loc);
        let mut co = self.optimize_and_assemble(true)?;
        if let Some(first) = co.localsplus.first_mut() {
            first.0 = "format".into();
        }
        self.make_closure(loc, co, 0)
    }

    /// `codegen_function`: a nested `def`, stored in its name.
    fn function(&mut self, s: StmtId, is_async: bool) -> R {
        let ast = self.ast;
        let (Stmt::FunctionDef {
            name,
            args,
            decorator_list,
            returns,
            type_params,
            ..
        }
        | Stmt::AsyncFunctionDef {
            name,
            args,
            decorator_list,
            returns,
            type_params,
            ..
        }) = ast[s]
        else {
            unreachable!("a function definition")
        };
        debug_assert_eq!(is_async, matches!(ast[s], Stmt::AsyncFunctionDef { .. }));
        self.decorators(decorator_list)?;
        let loc = self.sloc(s);
        let is_generic = !type_params.is_empty();
        let mut funcflags = self.default_arguments(loc, args)?;
        let mut num_typeparam_args = 0;
        if is_generic {
            if funcflags & oparg::MAKE_FUNCTION_DEFAULTS != 0 {
                num_typeparam_args += 1;
            }
            if funcflags & oparg::MAKE_FUNCTION_KWDEFAULTS != 0 {
                num_typeparam_args += 1;
            }
            if num_typeparam_args == 2 {
                self.addop_i(Opcode::SWAP, 2, loc);
            }
            self.enter_type_params_scope(s, num_typeparam_args);
            self.type_params(s, type_params)?;
            for i in 0..num_typeparam_args {
                self.addop_i(Opcode::LOAD_FAST, i as i32, loc);
            }
        }
        funcflags |= self.function_annotations(loc, s, args, returns)?;
        let co = self.function_body_code(s)?;
        self.make_closure(loc, co, funcflags)?;
        if is_generic {
            self.addop_i(Opcode::SWAP, 2, loc);
            self.addop_i(
                Opcode::CALL_INTRINSIC_2,
                oparg::INTRINSIC_SET_FUNCTION_TYPE_PARAMS,
                loc,
            );
            let co = self.optimize_and_assemble(false)?;
            self.make_closure(loc, co, 0)?;
            if num_typeparam_args > 0 {
                self.addop_i(Opcode::SWAP, num_typeparam_args as i32 + 1, loc);
                self.addop_i(Opcode::CALL, num_typeparam_args as i32 - 1, loc);
            } else {
                self.addop(Opcode::PUSH_NULL, loc);
                self.addop_i(Opcode::CALL, 0, loc);
            }
        }
        self.apply_decorators(decorator_list);
        self.nameop(loc, &ast[name], ExprContext::Store);
        Ok(())
    }

    /// The code object of `def` `s`: `codegen_function_body` before `codegen_make_closure`.
    pub(super) fn function_body_code(&mut self, s: StmtId) -> R<CodeObject> {
        let ste = self
            .table
            .scope_for(ScopeKey::Function(s))
            .expect("a def has a scope");
        let info = self.unit_info(ste).expect("a function scope");
        let (Stmt::FunctionDef { body, .. } | Stmt::AsyncFunctionDef { body, .. }) = self.ast[s]
        else {
            unreachable!("a function definition")
        };
        self.enter_scope(info, ste);
        self.emit_function_body(body)?;
        self.optimize_and_assemble(true)
    }

    /// `codegen_emit_function_body`, with `astfold_body`'s docstring removal at `-OO`.
    fn emit_function_body(&mut self, body: List<StmtId>) -> R {
        let ast = self.ast;
        let stmts = &ast[body];
        let mut first = 0;
        let removed_docstring = self.options.optimize >= 2 && self.docstring(stmts).is_some();
        if self.has_docstring() {
            let doc = self
                .docstring(stmts)
                .expect("a scope with a docstring has one");
            let loc = self.sloc(stmts[0]);
            let doc = clean_doc(doc)
                .ok_or_else(|| Self::unsupported_at(loc, "docstring with lone surrogates"))?;
            self.um().metadata.add_const(doc);
            first = 1;
        }
        let start = self.new_label();
        self.use_label(start);
        let add_stopiteration_handler =
            self.ste_has(ScopeFlags::COROUTINE) || self.ste_has(ScopeFlags::GENERATOR);
        if add_stopiteration_handler {
            self.push_fblock(
                Loc::NONE,
                FBlockType::StopIteration,
                start,
                Label::NONE,
                FBlockDatum::None,
            )?;
        }
        if removed_docstring {
            first = self.removed_docstring_prelude(stmts)?;
        }
        for &s in &stmts[first..] {
            self.visit_stmt(s)?;
        }
        if add_stopiteration_handler {
            self.wrap_in_stopiteration_handler();
            self.pop_fblock(FBlockType::StopIteration, start);
        }
        Ok(())
    }

    /// `astfold_body`'s docstring removal at `-OO`: the code for what replaces the removed
    /// docstring, and the index of the first statement left to visit.
    pub(super) fn removed_docstring_prelude(&mut self, stmts: &[StmtId]) -> R<usize> {
        let ast = self.ast;
        if stmts.len() == 1 {
            // `remove_docstring` replaces a lone docstring with `pass`.
            let doc = self.sloc(stmts[0]);
            let pass = Loc {
                line: doc.line,
                end_line: doc.line,
                col: doc.col,
                end_col: doc.col + 4,
            };
            self.addop(Opcode::NOP, pass);
            return Ok(1);
        }
        if self.docstring(&stmts[1..]).is_some()
            && let Stmt::Expr { value } = ast[stmts[1]]
        {
            // A string that would become the docstring is wrapped in a one-value
            // `JoinedStr`, which compiles to the string itself.
            self.visit_expr(value)?;
            self.addop(Opcode::POP_TOP, Loc::NONE);
            return Ok(2);
        }
        Ok(1)
    }

    /// `codegen_wrap_in_stopiteration_handler`: a generator's body under a handler that
    /// turns an escaping `StopIteration` into `RuntimeError`.
    pub(super) fn wrap_in_stopiteration_handler(&mut self) {
        let handler = self.new_label();
        let seq = &mut self.um().seq;
        let mut resume = seq
            .instrs
            .iter()
            .position(|instr| instr.opcode == Opcode::RETURN_GENERATOR)
            .expect("a generator starts with RETURN_GENERATOR");
        resume += 1;
        debug_assert_eq!(seq.instrs[resume].opcode, Opcode::POP_TOP);
        resume += 1;
        debug_assert!(resume < seq.instrs.len());
        seq.insert(resume, Opcode::SETUP_CLEANUP, handler.0, Loc::NONE);
        self.load_const(Const::None, Loc::NONE);
        self.addop(Opcode::RETURN_VALUE, Loc::NONE);
        self.use_label(handler);
        self.addop_i(
            Opcode::CALL_INTRINSIC_1,
            oparg::INTRINSIC_STOPITERATION_ERROR,
            Loc::NONE,
        );
        self.addop_i(Opcode::RERAISE, 1, Loc::NONE);
    }

    /// `codegen_lambda`.
    pub(super) fn lambda(&mut self, e: ExprId) -> R {
        let Expr::Lambda { args, .. } = self.ast[e] else {
            unreachable!("a lambda")
        };
        let loc = self.eloc(e);
        let funcflags = self.default_arguments(loc, args)?;
        let co = self.lambda_code(e)?;
        self.make_closure(loc, co, funcflags)
    }

    /// The code object of `lambda` `e`.
    pub(super) fn lambda_code(&mut self, e: ExprId) -> R<CodeObject> {
        let Expr::Lambda { body, .. } = self.ast[e] else {
            unreachable!("a lambda")
        };
        let ste = self
            .table
            .scope_for(ScopeKey::Lambda(e))
            .expect("a lambda has a scope");
        let info = self.unit_info(ste).expect("a lambda scope");
        self.enter_scope(info, ste);
        debug_assert!(!self.has_docstring());
        self.visit_expr(body)?;
        if self.ste_has(ScopeFlags::GENERATOR) {
            self.optimize_and_assemble(false)
        } else {
            let loc = self.eloc(body);
            self.addop(Opcode::RETURN_VALUE, loc);
            self.optimize_and_assemble(true)
        }
    }
}

/// The parts of a `try` or `try*` statement.
struct TryParts {
    /// The statement's location.
    loc: Loc,
    /// The protected block.
    body: List<StmtId>,
    /// The `except` clauses.
    handlers: List<ExceptHandler>,
    /// The `else` clause.
    orelse: List<StmtId>,
    /// The `finally` clause.
    finalbody: List<StmtId>,
}

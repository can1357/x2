//! Statement lowering: declarations, control flow, exceptions, enums, namespaces, modules.
//!
//! Loops are laid out with the test at the bottom (one conditional branch per iteration,
//! a `JS_BR_CMP` for a comparison) and every header made with `Emitter::loop_label`, so
//! the code unit's loop table names it for the tracing JIT. `break`, `continue` and
//! `return` leaving a `try` run its `finally` body inline with the handlers that were
//! active outside it, as the Python compiler does.

use abi::Op;
use compiler::build::{Count, Emitter, Flags, Label, Reg, Scratch, SlotSet, UnitMeta};
use compiler::opflags::{JS_BR_CMP_SEQ, JS_BR_IF_TRUE, JS_OP_ADD, RAISE_EXC};
use compiler::{CodeFlags, Constant, FunctionInputs, FunctionSpec, Int, Intrinsic, IterSite, Location};

use super::{Block, BlockKind, Callee, ClassRef, Cx, EnumCtx, Storage, Val, number_constant};
use crate::ast::{
    CatchClause, EnumMember, ExportDecl, Expr, ForEachLeft, ForInit, ImportSpecifier, Pattern,
    Span, Stmt, SwitchCase, VarDeclarator, VarKind,
};
use crate::scope::{BlockKey, EnumValue};

/// The left side of a `for…in`/`for…of`.
type ForLeft<'a> = &'a ForEachLeft;

impl<'a> Cx<'a> {
    // ── blocks and hoisting ────────────────────────────────────────────────────

    pub(crate) fn stmts(&mut self, stmts: &'a [Stmt]) {
        for stmt in stmts {
            self.stmt(stmt);
        }
    }

    /// Enters block scope `key` whose statements are `stmts`: fresh cells for its captured
    /// bindings, `undefined` for its enums and namespaces, its function declarations.
    pub(crate) fn enter_block(&mut self, key: BlockKey, stmts: &'a [Stmt]) {
        if let Some(bindings) = self.t.blocks.get(&key) {
            self.fresh_cells(bindings);
            self.init_scope_bindings(bindings);
        }
        self.hoist_functions(stmts);
    }

    /// `stmts` in block scope `key`.
    pub(crate) fn scoped(&mut self, key: BlockKey, stmts: &'a [Stmt]) {
        self.enter_block(key, stmts);
        self.stmts(stmts);
    }

    /// Creates the functions declared directly in `stmts` (hoisted to the scope's start).
    pub(crate) fn hoist_functions(&mut self, stmts: &'a [Stmt]) {
        for stmt in stmts {
            let (decl_start, name, params, body, line, default) = match stmt {
                Stmt::FuncDecl(decl) => (
                    decl.span.start,
                    &*decl.name,
                    &decl.params,
                    &decl.body,
                    decl.span.line,
                    false,
                ),
                Stmt::Export(ExportDecl::Named { decl: Some(decl), .. }, _) => {
                    let Stmt::FuncDecl(decl) = &**decl else {
                        continue;
                    };
                    (
                        decl.span.start,
                        &*decl.name,
                        &decl.params,
                        &decl.body,
                        decl.span.line,
                        false,
                    )
                }
                Stmt::Export(ExportDecl::DefaultFunc(func), _) => (
                    func.span.start,
                    func.name.as_deref().unwrap_or("default"),
                    &func.params,
                    &func.body,
                    func.span.line,
                    true,
                ),
                _ => continue,
            };
            self.set_loc(stmt.span());
            let value = self.alloc();
            self.func_decl_value(decl_start, name, params, body, line, value);
            if let Some(&binding) = self.t.decls.get(&decl_start) {
                self.store_binding(binding, value);
            }
            if default {
                self.store_global(value, "default");
            }
            self.free_reg(value);
        }
    }

    /// Runs the module's `import` declarations (hoisted before everything else).
    pub(crate) fn module_imports(&mut self, stmts: &'a [Stmt]) {
        let t = self.t;
        for stmt in stmts {
            let Stmt::Import(decl) = stmt else { continue };
            let bindings = t.imports.get(&decl.span.start).map_or(&[][..], Vec::as_slice);
            let used = |binding: usize| t.bindings[binding].referenced;
            if !decl.specifiers.is_empty() && !bindings.iter().any(|&binding| used(binding)) {
                continue;
            }
            self.set_loc(decl.span);
            let module = self.alloc();
            self.import_module(&decl.source, module);
            for (specifier, &binding) in decl.specifiers.iter().zip(bindings) {
                if !used(binding) {
                    continue;
                }
                match specifier {
                    ImportSpecifier::Namespace(_) => self.store_binding(binding, module),
                    ImportSpecifier::Default(_) => {
                        let value = self.alloc();
                        self.get_prop(value, module, "default");
                        let keep = self.label();
                        self.branch_undefined(value, false, keep);
                        self.e().ad(Op::MOVE, value, module);
                        self.bind(keep);
                        self.store_binding(binding, value);
                        self.free_reg(value);
                    }
                    ImportSpecifier::Named { imported, .. } => {
                        let value = self.alloc();
                        self.get_prop(value, module, imported);
                        self.store_binding(binding, value);
                        self.free_reg(value);
                    }
                }
            }
            self.free_reg(module);
        }
    }

    // ── statements ─────────────────────────────────────────────────────────────

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn stmt(&mut self, stmt: &'a Stmt) {
        if !matches!(stmt, Stmt::FuncDecl(_) | Stmt::Import(_) | Stmt::Block(..)) {
            self.set_loc(stmt.span());
        }
        match stmt {
            Stmt::Block(body, span) => self.scoped(BlockKey::Block(span.start), body),
            Stmt::VarDecl { kind, decls, .. } => self.var_decls(*kind, decls),
            Stmt::FuncDecl(_) | Stmt::Import(_) | Stmt::Empty(_) => {}
            Stmt::Debugger(_) => {
                self.e().line_nop();
            }
            Stmt::ClassDecl(decl) => {
                let value = self.alloc();
                let class = ClassRef {
                    span: decl.span,
                    name: &decl.name,
                    super_class: decl.super_class.as_deref(),
                    members: &decl.members,
                };
                self.class_to(class, value);
                if let Some(&binding) = self.t.decls.get(&decl.span.start) {
                    self.store_binding(binding, value);
                }
                self.free_reg(value);
            }
            Stmt::EnumDecl { members, span, .. } => self.enum_decl(members, *span),
            Stmt::NamespaceDecl { name, body, span } => self.namespace_decl(name, body, *span),
            Stmt::Export(decl, span) => self.export(decl, *span),
            Stmt::Expr(expr, _) => self.expr_discard(expr),
            Stmt::Return(value, span) => self.return_stmt(value.as_ref(), *span),
            Stmt::Throw(value, _) => {
                let value = self.expr(value);
                let wrapped = self.alloc();
                self.call_with(
                    Callee::Intrinsic(Intrinsic::JsThrowWrap),
                    &[value.reg],
                    wrapped,
                );
                self.e()
                    .abc(Op::RAISE, wrapped, wrapped, Flags(RAISE_EXC));
                self.free_reg(wrapped);
                self.free(value);
            }
            Stmt::Break(label, span) => self.jump_out(label.as_deref(), true, *span),
            Stmt::Continue(label, span) => self.jump_out(label.as_deref(), false, *span),
            Stmt::Labeled { .. } => self.labeled(stmt),
            Stmt::If {
                test,
                consequent,
                alternate,
                ..
            } => {
                let otherwise = self.label();
                self.branch(test, false, otherwise);
                self.stmt(consequent);
                if let Some(alternate) = alternate {
                    let end = self.label();
                    let location = self.e().set_location(Location::NONE);
                    self.jump(end);
                    self.e().set_location(location);
                    self.bind(otherwise);
                    self.stmt(alternate);
                    self.bind(end);
                } else {
                    self.bind(otherwise);
                }
            }
            Stmt::While { .. }
            | Stmt::DoWhile { .. }
            | Stmt::For { .. }
            | Stmt::ForIn { .. }
            | Stmt::ForOf { .. } => self.loop_stmt(stmt, Vec::new()),
            Stmt::Switch {
                discriminant,
                cases,
                span,
            } => self.switch(discriminant, cases, *span, Vec::new()),
            Stmt::Try {
                block,
                handler,
                finalizer,
                span,
            } => self.try_stmt(block, handler.as_ref(), finalizer.as_deref(), *span),
        }
    }

    pub(crate) fn var_decls(&mut self, kind: VarKind, decls: &'a [VarDeclarator]) {
        for decl in decls {
            self.set_loc(decl.span);
            match (&decl.pat, &decl.init) {
                (Pattern::Ident(name, span), Some(init)) => {
                    match self.t.refs.get(&span.start).copied() {
                        Some(binding) => self.assign_binding(binding, init, Some(name)),
                        None => {
                            let value = self.alloc();
                            self.expr_named(init, value, Some(name));
                            self.store_global(value, name);
                            self.free_reg(value);
                        }
                    }
                }
                (Pattern::Ident(name, span), None) => {
                    if kind != VarKind::Var {
                        match self.t.refs.get(&span.start).copied() {
                            Some(binding) => self.init_undefined(binding),
                            None => {
                                let value = self.alloc();
                                self.load_undefined(value);
                                self.store_global(value, name);
                                self.free_reg(value);
                            }
                        }
                    }
                }
                (pat, Some(init)) => {
                    let value = self.alloc();
                    self.expr_to(init, value);
                    self.bind_pattern(pat, value, true);
                    self.free_reg(value);
                }
                (pat, None) => {
                    let value = self.alloc();
                    self.load_undefined(value);
                    self.bind_pattern(pat, value, true);
                    self.free_reg(value);
                }
            }
        }
    }

    // ── structured exits ───────────────────────────────────────────────────────

    pub(crate) fn push_block(&mut self, kind: BlockKind<'a>) {
        let handlers = self.unit().emit.handler_depth();
        self.u().blocks.push(Block { kind, handlers });
    }

    pub(crate) fn pop_block(&mut self) {
        self.u().blocks.pop();
    }

    /// Emits the cleanups of the blocks from index `keep` up, innermost first, each with
    /// the exception regions and blocks active outside it.
    pub(crate) fn leave_blocks(&mut self, keep: usize) {
        let mut index = self.unit().blocks.len();
        while index > keep && self.is_reachable() {
            index -= 1;
            let block = self.unit().blocks[index].clone();
            if matches!(
                block.kind,
                BlockKind::Loop { .. } | BlockKind::Breakable { .. }
            ) {
                continue;
            }
            let suspended = self.e().suspend_handlers(block.handlers);
            let inner = self.u().blocks.split_off(index);
            match block.kind {
                BlockKind::Finally { body, key } => self.scoped(BlockKey::Finally(key), body),
                BlockKind::Handler(saved) => {
                    self.e().ad(Op::EXC_LEAVE, saved, ());
                }
                BlockKind::Loop { .. } | BlockKind::Breakable { .. } => {}
            }
            let blocks = &mut self.u().blocks;
            blocks.truncate(index);
            blocks.extend(inner);
            self.e().resume_handlers(suspended);
        }
    }

    fn jump_out(&mut self, label: Option<&str>, is_break: bool, span: Span) {
        let found = self
            .unit()
            .blocks
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, block)| match &block.kind {
                BlockKind::Loop { cont, brk, labels } => {
                    let named = label.is_none_or(|label| labels.iter().any(|&own| own == label));
                    named.then_some((index, if is_break { *brk } else { *cont }))
                }
                BlockKind::Breakable {
                    brk,
                    labels,
                    switch,
                } if is_break => {
                    let named =
                        label.map_or(*switch, |label| labels.iter().any(|&own| own == label));
                    named.then_some((index, *brk))
                }
                _ => None,
            });
        let Some((index, target)) = found else {
            let message = match (is_break, label) {
                (true, Some(label)) => format!("Undefined label '{label}'"),
                (false, Some(label)) => format!("Undefined loop label '{label}'"),
                (true, None) => "Illegal break statement".into(),
                (false, None) => "Illegal continue statement: no surrounding iteration statement".into(),
            };
            self.fail(message, span);
            return;
        };
        self.leave_blocks(index + 1);
        if self.is_reachable() {
            self.set_loc(span);
            self.jump(target);
        }
    }

    fn return_stmt(&mut self, value: Option<&'a Expr>, span: Span) {
        let cleanups = self.unit().blocks.iter().any(|block| {
            matches!(
                block.kind,
                BlockKind::Finally { .. } | BlockKind::Handler(_)
            )
        });
        if self.kind() == crate::scope::FuncKind::Constructor {
            if let Some(value) = value {
                self.expr_discard(value);
            }
            self.leave_blocks(0);
            if self.is_reachable() {
                self.set_loc(span);
                self.e().ad(Op::RETURN_NONE, (), ());
            }
            return;
        }
        let value = match value {
            Some(value) if cleanups => {
                let reg = self.alloc();
                self.expr_to(value, reg);
                Val { reg, temp: true }
            }
            Some(value) => self.expr(value),
            None => {
                let reg = self.alloc();
                self.load_undefined(reg);
                Val { reg, temp: true }
            }
        };
        self.leave_blocks(0);
        if self.is_reachable() {
            self.set_loc(span);
            self.e().ad(Op::RETURN, value.reg, ());
        }
        self.free(value);
    }

    fn labeled(&mut self, stmt: &'a Stmt) {
        let mut labels = Vec::new();
        let mut body = stmt;
        while let Stmt::Labeled { label, body: inner, .. } = body {
            labels.push(&**label);
            body = &**inner;
        }
        match body {
            Stmt::While { .. }
            | Stmt::DoWhile { .. }
            | Stmt::For { .. }
            | Stmt::ForIn { .. }
            | Stmt::ForOf { .. } => {
                self.set_loc(body.span());
                self.loop_stmt(body, labels);
            }
            Stmt::Switch {
                discriminant,
                cases,
                span,
            } => {
                self.set_loc(*span);
                self.switch(discriminant, cases, *span, labels);
            }
            _ => {
                let end = self.label();
                self.push_block(BlockKind::Breakable {
                    brk: end,
                    labels,
                    switch: false,
                });
                self.stmt(body);
                self.pop_block();
                self.bind(end);
            }
        }
    }

    // ── loops ──────────────────────────────────────────────────────────────────

    fn loop_stmt(&mut self, stmt: &'a Stmt, labels: Vec<&'a str>) {
        match stmt {
            Stmt::While { test, body, .. } => self.while_loop(test, body, labels),
            Stmt::DoWhile { body, test, .. } => {
                let top = self.e().loop_label();
                let cont = self.label();
                let end = self.label();
                self.bind(top);
                self.push_block(BlockKind::Loop {
                    cont,
                    brk: end,
                    labels,
                });
                self.stmt(body);
                self.pop_block();
                self.bind(cont);
                self.set_loc(test.span());
                self.branch(test, true, top);
                self.bind(end);
            }
            Stmt::For {
                init,
                test,
                update,
                body,
                span,
            } => self.for_loop(init.as_ref(), test.as_ref(), update.as_ref(), body, *span, labels),
            Stmt::ForIn {
                left, right, body, span,
            } => self.for_each(left, right, body, *span, true, labels),
            Stmt::ForOf {
                is_await,
                left,
                right,
                body,
                span,
            } => {
                if *is_await {
                    self.for_await(left, right, body, *span, labels);
                } else {
                    self.for_each(left, right, body, *span, false, labels);
                }
            }
            _ => unreachable!("loop_stmt takes a loop"),
        }
    }

    fn while_loop(&mut self, test: &'a Expr, body: &'a Stmt, labels: Vec<&'a str>) {
        let forever = matches!(test, Expr::Bool(true, _));
        let end = self.label();
        let top = self.e().loop_label();
        let cond = if forever { top } else { self.label() };
        if !forever {
            self.e().jump_hidden(cond);
        }
        self.bind(top);
        self.push_block(BlockKind::Loop {
            cont: cond,
            brk: end,
            labels,
        });
        self.stmt(body);
        self.pop_block();
        self.set_loc(test.span());
        if forever {
            self.jump(top);
        } else {
            self.bind(cond);
            self.branch(test, true, top);
        }
        self.bind(end);
    }

    fn for_loop(
        &mut self,
        init: Option<&'a ForInit>,
        test: Option<&'a Expr>,
        update: Option<&'a Expr>,
        body: &'a Stmt,
        span: Span,
        labels: Vec<&'a str>,
    ) {
        self.enter_block(BlockKey::For(span.start), &[]);
        match init {
            Some(ForInit::VarDecl { kind, decls, .. }) => self.var_decls(*kind, decls),
            Some(ForInit::Expr(expr)) => self.expr_discard(expr),
            None => {}
        }
        let top = self.e().loop_label();
        let cond = self.label();
        let cont = self.label();
        let end = self.label();
        self.e().jump_hidden(cond);
        self.bind(top);
        self.push_block(BlockKind::Loop {
            cont,
            brk: end,
            labels,
        });
        self.stmt(body);
        self.pop_block();
        self.bind(cont);
        if let Some(bindings) = self.t.per_iter.get(&span.start) {
            // A fresh cell per iteration, holding the value the update continues from.
            for &binding in bindings {
                let Some(cell) = self.cell_of(binding) else {
                    continue;
                };
                let slot = Reg::new(self.t.bindings[binding].slot);
                let value = self.alloc();
                self.e().ad(Op::LOAD_CELL, value, cell);
                self.e().ad(Op::MAKE_CELL, slot, Flags(0));
                self.e().ad(Op::STORE_CELL, cell, value);
                self.free_reg(value);
            }
        }
        if let Some(update) = update {
            self.set_loc(update.span());
            self.expr_discard(update);
        }
        self.bind(cond);
        match test {
            Some(test) => {
                self.set_loc(test.span());
                self.branch(test, true, top);
            }
            None => self.jump(top),
        }
        self.bind(end);
    }

    /// The register a `for…in`/`for…of` can deliver each item straight into: the slot of
    /// an uncaptured, unexported local declared by the loop head.
    fn direct_item(&mut self, left: ForLeft<'a>) -> Option<Reg> {
        let (ForEachLeft::VarDecl { pat, .. } | ForEachLeft::Pattern(pat)) = left;
        let Pattern::Ident(_, span) = pat else {
            return None;
        };
        let binding = *self.t.refs.get(&span.start)?;
        let entry = &self.t.bindings[binding];
        let assigns_read_only =
            matches!(left, ForEachLeft::Pattern(_)) && entry.kind.is_read_only();
        if !entry.mirrors.is_empty() || entry.ns_mirror.is_some() || assigns_read_only {
            return None;
        }
        match self.storage(binding) {
            Storage::Slot(slot) => Some(slot),
            _ => None,
        }
    }

    fn assign_left(&mut self, left: ForLeft<'a>, item: Reg) {
        match left {
            ForEachLeft::VarDecl { pat, .. } => self.bind_pattern(pat, item, true),
            ForEachLeft::Pattern(pat) => self.bind_pattern(pat, item, false),
        }
    }

    fn for_each(
        &mut self,
        left: ForLeft<'a>,
        right: &'a Expr,
        body: &'a Stmt,
        span: Span,
        keys: bool,
        labels: Vec<&'a str>,
    ) {
        let mark = self.regs().top();
        self.set_loc(right.span());
        let iterable = if keys {
            let list = self.alloc();
            let object = self.expr(right);
            self.call_with(Callee::Intrinsic(Intrinsic::JsEnumKeys), &[object.reg], list);
            self.free(object);
            Val { reg: list, temp: true }
        } else {
            self.expr(right)
        };
        self.free(iterable);
        let iterator = self.alloc();
        let site = self.e().iter_site(IterSite::For);
        self.e().adx(Op::GET_ITER, iterator, iterable.reg, site);
        let direct = self.direct_item(left);
        let item = direct.unwrap_or_else(|| self.alloc());
        let end = self.label();
        let body_label = self.e().loop_label();
        let next = self.label();
        self.e().jump_hidden(next);
        self.bind(body_label);
        self.e().mark_bound(item);
        self.push_block(BlockKind::Loop {
            cont: next,
            brk: end,
            labels,
        });
        self.enter_block(BlockKey::ForEach(span.start), &[]);
        if direct.is_none() {
            self.assign_left(left, item);
        }
        self.stmt(body);
        self.pop_block();
        self.bind(next);
        self.set_loc(right.span());
        self.e()
            .abcx(Op::ITER_NEXT, item, iterator, site, body_label);
        self.bind(end);
        self.regs().release_to(mark);
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn for_await(
        &mut self,
        left: ForLeft<'a>,
        right: &'a Expr,
        body: &'a Stmt,
        span: Span,
        labels: Vec<&'a str>,
    ) {
        let mark = self.regs().top();
        self.set_loc(right.span());
        let iterable = self.expr(right);
        self.free(iterable);
        let iterator = self.alloc();
        let site = self.e().iter_site(IterSite::AsyncFor);
        self.e().adx(Op::GET_AITER, iterator, iterable.reg, site);
        let exception = self.alloc();
        let top = self.e().loop_label();
        let handler = self.label();
        let exhausted = self.label();
        let end = self.label();
        self.bind(top);
        let delegate = self.alloc();
        self.e()
            .abcx(Op::AITER_NEXT, delegate, iterator, site, exhausted);
        let region = self.e().push_handler(handler, exception);
        self.delegate(delegate);
        self.e().pop_handler(region);
        self.push_block(BlockKind::Loop {
            cont: top,
            brk: end,
            labels,
        });
        self.enter_block(BlockKey::ForEach(span.start), &[]);
        self.assign_left(left, delegate);
        self.stmt(body);
        self.pop_block();
        self.free_reg(delegate);
        self.e().set_location(Location::NONE);
        self.jump(top);
        self.bind(handler);
        self.set_loc(right.span());
        let class = self.alloc();
        self.load_const(class, Constant::Intrinsic(Intrinsic::StopAsyncIteration));
        self.e().abc(Op::EXC_MATCH, class, exception, class);
        let unmatched = self.label();
        self.e().ad(Op::BR_FALSE, class, unmatched);
        self.jump(exhausted);
        self.bind(unmatched);
        self.e().ad(Op::RERAISE, exception, Flags(0));
        self.free_reg(class);
        self.bind(exhausted);
        self.bind(end);
        self.regs().release_to(mark);
    }

    // ── switch ─────────────────────────────────────────────────────────────────

    fn switch(
        &mut self,
        discriminant: &'a Expr,
        cases: &'a [SwitchCase],
        span: Span,
        labels: Vec<&'a str>,
    ) {
        let value = self.alloc();
        self.expr_to(discriminant, value);
        self.enter_block(BlockKey::Switch(span.start), &[]);
        for case in cases {
            self.hoist_functions(&case.body);
        }
        let targets: Vec<Label> = cases.iter().map(|_| self.e().label()).collect();
        let end = self.label();
        let mut default = None;
        for (case, &target) in cases.iter().zip(&targets) {
            match &case.test {
                Some(test) => {
                    self.set_loc(case.span);
                    let test = self.expr(test);
                    let flags = (JS_BR_CMP_SEQ << 1) | 1;
                    self.e()
                        .abcx(Op::JS_BR_CMP, value, test.reg, Flags(flags), target);
                    self.free(test);
                }
                None => default = Some(target),
            }
        }
        self.jump(default.unwrap_or(end));
        self.push_block(BlockKind::Breakable {
            brk: end,
            labels,
            switch: true,
        });
        for (case, &target) in cases.iter().zip(&targets) {
            self.bind(target);
            self.stmts(&case.body);
        }
        self.pop_block();
        self.bind(end);
        self.free_reg(value);
    }

    // ── exceptions ─────────────────────────────────────────────────────────────

    fn try_stmt(
        &mut self,
        block: &'a [Stmt],
        handler: Option<&'a CatchClause>,
        finalizer: Option<&'a [Stmt]>,
        span: Span,
    ) {
        let Some(finalizer) = finalizer else {
            self.try_catch(block, handler, span);
            return;
        };
        let exception = self.alloc();
        let exceptional = self.label();
        let end = self.label();
        self.push_block(BlockKind::Finally {
            body: finalizer,
            key: span.start,
        });
        let region = self.e().push_handler(exceptional, exception);
        self.try_catch(block, handler, span);
        self.e().pop_handler(region);
        self.pop_block();
        self.scoped(BlockKey::Finally(span.start), finalizer);
        let location = self.e().set_location(Location::NONE);
        self.e().jump_hidden(end);
        self.bind(exceptional);
        let saved = self.alloc();
        let cleanup_exception = self.alloc();
        let cleanup = self.label();
        self.e().ad(Op::EXC_ENTER, saved, exception);
        self.push_block(BlockKind::Handler(saved));
        let region = self.e().push_handler(cleanup, cleanup_exception);
        self.scoped(BlockKey::Finally(span.start), finalizer);
        self.e().pop_handler(region);
        self.pop_block();
        self.e().set_location(Location::NONE);
        self.e().ad(Op::EXC_LEAVE, saved, ());
        self.e().ad(Op::RERAISE, exception, Flags(0));
        self.bind(cleanup);
        self.e().ad(Op::EXC_LEAVE, saved, ());
        self.e().ad(Op::RERAISE, cleanup_exception, Flags(0));
        self.regs().release_to(saved);
        self.e().set_location(location);
        self.free_reg(exception);
        self.bind(end);
    }

    fn try_catch(&mut self, block: &'a [Stmt], handler: Option<&'a CatchClause>, span: Span) {
        let Some(handler) = handler else {
            self.scoped(BlockKey::Try(span.start), block);
            return;
        };
        let exception = self.alloc();
        let exceptional = self.label();
        let after = self.label();
        let region = self.e().push_handler(exceptional, exception);
        self.scoped(BlockKey::Try(span.start), block);
        self.e().pop_handler(region);
        let location = self.e().set_location(Location::NONE);
        self.e().jump_hidden(after);
        self.bind(exceptional);
        let saved = self.alloc();
        let cleanup_exception = self.alloc();
        let cleanup = self.label();
        self.e().ad(Op::EXC_ENTER, saved, exception);
        self.push_block(BlockKind::Handler(saved));
        let region = self.e().push_handler(cleanup, cleanup_exception);
        self.set_loc(handler.span);
        self.enter_block(BlockKey::Catch(handler.span.start), &handler.body);
        if let Some(param) = &handler.param {
            let value = self.alloc();
            self.call_with(
                Callee::Intrinsic(Intrinsic::JsUnwrapExc),
                &[exception],
                value,
            );
            self.bind_pattern(param, value, true);
            self.free_reg(value);
        }
        self.stmts(&handler.body);
        self.e().pop_handler(region);
        self.pop_block();
        self.e().set_location(Location::NONE);
        self.e().ad(Op::EXC_LEAVE, saved, ());
        self.e().jump_hidden(after);
        self.bind(cleanup);
        self.e().ad(Op::EXC_LEAVE, saved, ());
        self.e().ad(Op::RERAISE, cleanup_exception, Flags(0));
        self.regs().release_to(saved);
        self.e().set_location(location);
        self.free_reg(exception);
        self.bind(after);
    }

    // ── enums and namespaces ───────────────────────────────────────────────────

    /// Loads `binding` (an enum or namespace object, merged with an earlier declaration)
    /// into `object`, creating and storing a new object when it is still `undefined`.
    fn merged_object(&mut self, binding: usize, object: Reg) {
        self.load_binding_to(binding, object);
        let done = self.label();
        self.branch_nullish(object, false, done);
        self.e().abc(Op::BUILD_DICT, object, object, Count(0));
        self.store_binding(binding, object);
        self.bind(done);
    }

    fn enum_decl(&mut self, members: &'a [EnumMember], span: Span) {
        let Some(&binding) = self.t.decls.get(&span.start) else {
            return;
        };
        let object = self.alloc();
        self.merged_object(binding, object);
        let t = self.t;
        let values = t.enum_values.get(&span.start);
        let ctx = EnumCtx {
            object,
            members: Vec::new(),
        };
        self.with_enum(ctx, |cx| {
            let mut previous: Option<&str> = None;
            for (index, member) in members.iter().enumerate() {
                cx.set_loc(member.span);
                let value = cx.alloc();
                let known = values.and_then(|values| values.get(index)).and_then(Option::as_ref);
                let numeric = match known {
                    Some(EnumValue::Num(number)) => {
                        cx.load_const(value, number_constant(*number));
                        true
                    }
                    Some(EnumValue::Str(text)) => {
                        cx.load_const(value, Constant::Str(text.clone()));
                        false
                    }
                    None => {
                        match (&member.init, previous) {
                            (Some(init), _) => cx.expr_to(init, value),
                            (None, Some(previous)) => {
                                cx.get_prop(value, object, previous);
                                let one = cx.e().constant(Constant::Int(Int::Small(1)));
                                cx.e()
                                    .abcx(Op::JS_BINOP_K, value, value, one, Flags(JS_OP_ADD));
                            }
                            (None, None) => cx.load_int(value, 0),
                        }
                        true
                    }
                };
                cx.set_prop(value, object, &member.name);
                if numeric {
                    let key = cx.alloc();
                    cx.load_str(key, &member.name);
                    cx.set_elem(key, object, value);
                    cx.free_reg(key);
                }
                cx.free_reg(value);
                if let Some(ctx) = cx.u().enum_ctx.as_mut() {
                    ctx.members.push(member.name.clone());
                }
                previous = Some(&*member.name);
            }
        });
        self.free_reg(object);
    }

    fn namespace_decl(&mut self, name: &str, body: &'a [Stmt], span: Span) {
        let (Some(&binding), Some(&func)) = (
            self.t.decls.get(&span.start),
            self.t.func_of.get(&span.start),
        ) else {
            return;
        };
        let object = self.alloc();
        self.merged_object(binding, object);
        let function = self.alloc();
        self.make_function(func, name, super::Body::Namespace(body), function, span.line);
        let result = self.alloc();
        self.call_with(Callee::Reg(function), &[object], result);
        self.free_reg(result);
        self.free_reg(function);
        self.free_reg(object);
    }

    // ── modules ────────────────────────────────────────────────────────────────

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn export(&mut self, decl: &'a ExportDecl, span: Span) {
        match decl {
            ExportDecl::Named {
                decl: Some(decl), ..
            } => self.stmt(decl),
            ExportDecl::Named {
                decl: None,
                specifiers,
                source: Some(source),
            } => {
                let module = self.alloc();
                self.import_module(source, module);
                for specifier in specifiers {
                    let value = self.alloc();
                    self.get_prop(value, module, &specifier.local);
                    self.store_global(value, &specifier.exported);
                    self.free_reg(value);
                }
                self.free_reg(module);
            }
            ExportDecl::Named { .. } | ExportDecl::DefaultFunc(_) => {}
            ExportDecl::DefaultExpr(expr) => {
                let value = self.alloc();
                self.expr_named(expr, value, Some("default"));
                self.store_global(value, "default");
                self.free_reg(value);
            }
            ExportDecl::DefaultClass(class) => {
                let value = self.alloc();
                let name = class.name.as_deref().unwrap_or("default");
                self.class_to(
                    ClassRef {
                        span: class.span,
                        name,
                        super_class: class.super_class.as_deref(),
                        members: &class.members,
                    },
                    value,
                );
                if let Some(&binding) = self.t.decls.get(&class.span.start) {
                    self.store_binding(binding, value);
                }
                self.store_global(value, "default");
                self.free_reg(value);
            }
            ExportDecl::All {
                alias: Some(alias),
                source,
            } => {
                let module = self.alloc();
                self.import_module(source, module);
                self.store_global(module, alias);
                self.free_reg(module);
            }
            ExportDecl::All {
                alias: None,
                source,
            } => self.export_star(source, span),
        }
    }

    /// `export * from "m"`: copies every export of `m` but `default` (and dunder names)
    /// into this module's namespace, found through a function's `__globals__`.
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn export_star(&mut self, source: &str, span: Span) {
        let mark = self.regs().top();
        let module = self.alloc();
        self.import_module(source, module);
        let globals = self.alloc();
        let mut emit = Emitter::new(SlotSet::empty(0), SlotSet::empty(0), Scratch::default());
        emit.set_location(Location::line(span.line));
        emit.ad(Op::ENTER, (), ());
        emit.ad(Op::RETURN_NONE, (), ());
        let (probe, _) = emit.finish(UnitMeta {
            name: "<export*>".into(),
            qualname: "<export*>".into(),
            filename: self.filename.into(),
            first_line: span.line,
            flags: CodeFlags::OPTIMIZED | CodeFlags::NEWLOCALS | CodeFlags::JS,
            argcount: 0,
            posonly: 0,
            kwonly: 0,
            nlocals: 0,
            framesize: 0,
            slot_names: Vec::new(),
            docstring: None,
        });
        let code = self.e().code(probe);
        let base = self.regs().top();
        let spec = self.e().constant(Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base: base.index(),
            cells: 0,
        }));
        self.e().abc(Op::MAKE_FUNCTION, globals, code, spec);
        self.get_prop(globals, globals, "__globals__");
        let keys = self.alloc();
        self.call_with(Callee::Intrinsic(Intrinsic::JsEnumKeys), &[module], keys);
        self.free_reg(keys);
        let iterator = self.alloc();
        let site = self.e().iter_site(IterSite::For);
        self.e().adx(Op::GET_ITER, iterator, keys, site);
        let key = self.alloc();
        let body = self.e().loop_label();
        let next = self.label();
        self.e().jump_hidden(next);
        self.bind(body);
        let skip = self.alloc();
        self.load_str(skip, "default");
        let flags = (JS_BR_CMP_SEQ << 1) | 1;
        self.e().abcx(Op::JS_BR_CMP, key, skip, Flags(flags), next);
        self.load_str(skip, "__");
        let dunder = self.alloc();
        self.call_method_regs(key, "startsWith", &[skip], dunder);
        self.e()
            .abcx(Op::JS_BR_TRUTHY, dunder, Flags(JS_BR_IF_TRUE), (), next);
        self.free_reg(dunder);
        self.free_reg(skip);
        let value = self.alloc();
        self.get_elem(value, module, key);
        self.set_elem(value, globals, key);
        self.free_reg(value);
        self.bind(next);
        self.e().abcx(Op::ITER_NEXT, key, iterator, site, body);
        self.regs().release_to(mark);
    }
}

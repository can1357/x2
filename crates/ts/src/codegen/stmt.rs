//! Statement lowering: declarations, control flow, exceptions, enums, namespaces, modules.
//!
//! Loops are laid out with the test at the bottom (one conditional branch per iteration,
//! a `JS_BR_CMP` for a comparison) and every header made with `Emitter::loop_label`, so
//! the code unit's loop table names it for the tracing JIT. `break`, `continue` and
//! `return` leaving a `try` run its `finally` body inline with the handlers that were
//! active outside it, as the Python compiler does.

use std::cmp::Ordering;

use abi::{BranchSense, CmpFlags, CmpOp, Op};
use compiler::build::{Count, Flags, Label, Reg};
use compiler::opflags::{
    JS_BR_CMP_SEQ, JS_OP_ADD, JsControlOp, JsPrivateOp, MAKE_CELL_LAZY_NEXT,
    RAISE_EXC, RAISE_JS,
};
use compiler::{Constant, Int, Intrinsic, IterSite, Location};
use fast_hash::FastMap;

use super::{Block, BlockKind, Callee, ClassRef, Cx, Storage, Val, number_constant};
use crate::ast::{
    ArrayPatElem, CatchClause, EnumMember, ExportDecl, Expr, ForEachLeft, ForInit, Pattern,
    Span, Stmt, SwitchCase, VarDeclarator, VarKind,
};
use crate::ast::ImportSpecifier;
use crate::scope::{self, BlockKey, EnumValue};

/// One module request ([`Cx::module_requests`]): an `import` or `export … from` statement.
pub(super) struct ModuleRequest<'a> {
    /// The originating declaration, including synthesized JSX imports.
    stmt: &'a Stmt<'a>,
    /// The module specifier.
    source: &'a str,
    /// The `type` import attribute.
    with_type: Option<&'a str>,
    /// The names this module imports from it (`default` for a default import).
    import_checks: Vec<&'a str>,
    /// The names this module re-exports from it with `export { … } from`.
    reexport_checks: Vec<&'a str>,
}

/// The left side of a `for…in`/`for…of`.
type ForLeft<'a> = &'a ForEachLeft<'a>;

/// This order is private to the switch table; it never coerces the discriminant.
/// Keep it in sync with the VM helper's literal order.
const fn switch_rank(key: &Constant) -> Option<u8> {
    Some(match key {
        Constant::Undefined => 0,
        Constant::None => 1,
        Constant::Bool(_) => 2,
        Constant::Int(Int::Small(_)) => 3,
        Constant::Float(bits) if !f64::from_bits(*bits).is_nan() => 3,
        Constant::Str(_) => 4,
        _ => return None,
    })
}

fn switch_order(a: &Constant, b: &Constant) -> Ordering {
    let rank = switch_rank(a).cmp(&switch_rank(b));
    if rank != Ordering::Equal {
        return rank;
    }
    let number = |key: &Constant| match key {
        Constant::Int(Int::Small(n)) => *n as f64,
        Constant::Float(bits) => f64::from_bits(*bits),
        _ => unreachable!("numeric switch key"),
    };
    match (a, b) {
        (Constant::Str(a), Constant::Str(b)) => a.as_py_str().code_points().cmp(b.as_py_str().code_points()),
        (Constant::Bool(a), Constant::Bool(b)) => a.cmp(b),
        (Constant::Int(_) | Constant::Float(_), _) => number(a).partial_cmp(&number(b)).expect("non-NaN case"),
        _ => Ordering::Equal,
    }
}

/// A byte header for switches whose case ordinals are uniquely determined by
/// their string lengths or initial units. Entry 0 means miss; other entries
/// index the keys following the header (the VM still checks string equality).
fn switch_string_index(run: &[(Constant, Label, Span)]) -> Option<Constant> {
    if run.len() > 255 || !run.iter().all(|(key, _, _)| matches!(key, Constant::Str(s) if s.as_py_str().as_bytes().is_ascii())) {
        return None;
    }
    for initial in [false, true] {
        let mut slots = [0u8; 256];
        let mut lo = usize::MAX;
        let mut hi = 0;
        let unique = run.iter().enumerate().all(|(index, (key, _, _))| {
            let Constant::Str(s) = key else { unreachable!() };
            let bytes = s.as_py_str().as_bytes();
            let unit = if initial {
                let Some(&first) = bytes.first() else { return false };
                usize::from(first)
            } else { bytes.len() };
            if unit >= slots.len() || slots[unit] != 0 { return false; }
            slots[unit] = (index + 1) as u8;
            lo = lo.min(unit);
            hi = hi.max(unit);
            true
        });
        if unique && hi - lo < 4 * run.len() {
            let mut header = Vec::with_capacity(3 + hi - lo);
            header.extend([u8::from(initial), lo as u8]);
            header.extend_from_slice(&slots[lo..=hi]);
            return Some(Constant::Bytes(header.into_boxed_slice()));
        }
    }
    None
}

/// How a `for…of`/`for await…of` loop closes its iterator: see [`Cx::iteration`] and
/// [`Cx::iterator_exits`].
struct IteratorClose {
    /// The iterator.
    iterator: Reg,
    /// Whether it is async (`for await…of`).
    is_async: bool,
    /// The exception escaping the protected iteration.
    exception: Reg,
    /// The handler of the protected iteration.
    exceptional: Label,
    /// `break`'s target: closes the iterator, then leaves the loop.
    brk: Label,
}

impl<'a> Cx<'a> {
    // ── blocks and hoisting ────────────────────────────────────────────────────

    /// The statement list of a scope. From its first `using` declaration on, the list runs
    /// as a [`Cx::using_scope`].
    pub(crate) fn stmts(&mut self, stmts: &'a [Stmt<'a>]) {
        let first = stmts.iter().position(|stmt| using_kind(stmt).is_some());
        let Some(first) = first else {
            for stmt in stmts {
                self.stmt(stmt);
            }
            return;
        };
        let (before, rest) = stmts.split_at(first);
        for stmt in before {
            self.stmt(stmt);
        }
        let is_async = rest
            .iter()
            .any(|stmt| using_kind(stmt) == Some(VarKind::AwaitUsing));
        self.using_scope(is_async, rest[0].span(), |cx| {
            for stmt in rest {
                cx.stmt(stmt);
            }
        });
    }

    /// Runs `body`, the extent of a scope with `using` declarations (`is_async` with
    /// `await using` ones; `span` locates the disposal), with the scope's disposal stack:
    ///
    /// ```text
    /// stack = []                                  BUILD_LIST
    /// <body>                                      region → exceptional; leaving: dispose
    /// JsDispose(stack, undefined, is_async)       [await it unless `undefined`]
    /// exceptional:                                EXC_ENTER, region → cleanup
    ///     JsDispose(stack, exception, is_async)   [await it unless `undefined`]
    ///     EXC_LEAVE; RERAISE exception
    /// ```
    ///
    /// The using declarations push onto `stack` (`Intrinsic::JsAddDisposable`); `break`,
    /// `continue` and `return` dispose through [`BlockKind::Dispose`]. The pending
    /// exception is the raw one the handler caught (uncatchable ones included); a disposer
    /// error replaces it (`SuppressedError`, made by the runtime), else it is re-raised.
    pub(crate) fn using_scope(&mut self, is_async: bool, span: Span, body: impl FnOnce(&mut Self)) {
        let stack = self.alloc();
        self.e().abc(Op::BUILD_LIST, stack, stack, Count(0));
        let exception = self.alloc();
        let exceptional = self.label();
        let end = self.label();
        self.push_block(BlockKind::Dispose { stack, is_async });
        let region = self.e().push_handler(exceptional, exception);
        let unwound = self.unwound_by(body);
        self.e().pop_handler(region);
        self.pop_block();
        let location = self.set_loc(span);
        if self.is_reachable() {
            self.dispose(stack, None, is_async);
            self.e().jump_hidden(end);
        }
        self.bind(exceptional);
        self.clear_lexicals(unwound.into_iter());
        self.cleanup_handler(exception, span, |cx| {
            cx.dispose(stack, Some(exception), is_async);
        });
        self.e().set_location(location);
        self.free_reg(exception);
        self.bind(end);
        self.free_reg(stack);
    }

    /// The handler a protected region's exception lands in (bound by the caller), running
    /// `cleanup` (located at `span`) with the raw pending exception, uncatchable ones
    /// included:
    ///
    /// ```text
    /// EXC_ENTER saved, exception; region → failed
    /// <cleanup>
    /// EXC_LEAVE saved; RERAISE exception
    /// failed:                                     the cleanup's error replaces it
    ///     EXC_LEAVE saved; RERAISE cleanup_exception
    /// ```
    fn cleanup_handler(&mut self, exception: Reg, span: Span, cleanup: impl FnOnce(&mut Self)) {
        let saved = self.alloc();
        let cleanup_exception = self.alloc();
        let failed = self.label();
        self.e().set_location(Location::NONE);
        self.e().ad(Op::EXC_ENTER, saved, exception);
        let region = self.e().push_handler(failed, cleanup_exception);
        self.set_loc(span);
        cleanup(self);
        self.e().pop_handler(region);
        self.e().set_location(Location::NONE);
        self.e().ad(Op::EXC_LEAVE, saved, ());
        self.e().ad(Op::RERAISE, exception, Flags(0));
        self.bind(failed);
        self.e().ad(Op::EXC_LEAVE, saved, ());
        self.e().ad(Op::RERAISE, cleanup_exception, Flags(0));
        self.regs().release_to(saved);
    }

    /// Disposes the resources on `stack` (`Intrinsic::JsDispose`) with the pending
    /// exception, or `undefined` for a normal completion; in an `await using` scope, awaits
    /// the promise it returns (it returns `undefined` when no Await is due).
    fn dispose(&mut self, stack: Reg, pending: Option<Reg>, is_async: bool) {
        self.staged_cleanup(Intrinsic::JsDispose, stack, pending, is_async);
    }

    /// Closes a `for…of`/`for await…of` loop's `iterator` (`Intrinsic::JsCloseIterator`)
    /// with the raw pending exception, or `undefined` for a `break`, `return` or other
    /// jump out; for an async iterator, awaits the promise it returns (it returns
    /// `undefined` when no Await is due). With a pending exception, a failing close does
    /// not replace it.
    fn close_iterator(&mut self, iterator: Reg, pending: Option<Reg>, is_async: bool) {
        self.staged_cleanup(Intrinsic::JsCloseIterator, iterator, pending, is_async);
    }

    /// `intrinsic(subject, pending ?? undefined, is_async)`, awaiting its result when
    /// `is_async` and it is not `undefined`.
    fn staged_cleanup(
        &mut self,
        intrinsic: Intrinsic,
        subject: Reg,
        pending: Option<Reg>,
        is_async: bool,
    ) {
        let result = self.alloc();
        let args = self.regs().reserve(2);
        let pending = pending.unwrap_or_else(|| {
            self.load_undefined(args);
            args
        });
        self.e()
            .ad(Op::LOAD_BOOL, args.offset(1), Flags(u32::from(is_async)));
        self.call_with(
            Callee::Intrinsic(intrinsic),
            &[subject, pending, args.offset(1)],
            result,
        );
        self.regs().release_to(args);
        if is_async {
            let done = self.label();
            self.branch_undefined(result, true, done);
            self.js_await(result, result);
            self.bind(done);
        }
        self.free_reg(result);
    }

    /// The disposal stack of the innermost scope with `using` declarations.
    fn using_stack(&self) -> Option<Reg> {
        self.unit()
            .blocks
            .iter()
            .rev()
            .find_map(|block| match block.kind {
                BlockKind::Dispose { stack, .. } => Some(stack),
                _ => None,
            })
    }

    /// Registers `R[value]` for disposal on the innermost `using` scope's stack
    /// (`Intrinsic::JsAddDisposable`, which checks the value and reads its disposer once);
    /// `R[value]` keeps the value.
    fn add_disposable(&mut self, value: Reg, is_async: bool, span: Span) {
        let Some(stack) = self.using_stack() else {
            self.fail("internal error: a `using` declaration outside a `using` scope", span);
            return;
        };
        let flag = self.alloc();
        self.e()
            .ad(Op::LOAD_BOOL, flag, Flags(u32::from(is_async)));
        self.call_with(
            Callee::Intrinsic(Intrinsic::JsAddDisposable),
            &[stack, value, flag],
            value,
        );
        self.free_reg(flag);
    }

    /// `using x = r, …;` / `await using x = r, …;`: each value registered for disposal,
    /// then bound, in order.
    fn using_decls(&mut self, kind: VarKind, decls: &'a [VarDeclarator<'a>]) {
        for decl in decls {
            self.set_loc(decl.span);
            let Pattern::Ident(name, span) = &decl.pat else {
                self.fail("a `using` declaration cannot destructure its value", decl.span);
                return;
            };
            let value = self.alloc();
            match &decl.init {
                Some(init) => self.expr_named(init, value, Some(name)),
                None => self.load_undefined(value),
            }
            self.add_disposable(value, kind == VarKind::AwaitUsing, decl.span);
            match self.t.refs.get(span.start) {
                Some(binding) => self.store_binding(binding, value),
                None => self.store_global(value, name),
            }
            self.free_reg(value);
        }
    }

    /// Enters block scope `key` whose statements are `stmts`: fresh cells for its captured
    /// bindings, `undefined` for its enums and namespaces, its function declarations.
    pub(crate) fn enter_block(&mut self, key: BlockKey, stmts: &'a [Stmt<'a>]) {
        if let Some(bindings) = self.t.blocks.get(&key) {
            self.fresh_cells(bindings);
            self.init_scope_bindings(bindings);
        }
        self.hoist_functions(stmts);
    }

    /// Only the *binding* dies here. A function local, namespace property or captured
    /// cell is not a reusable lexical register (direct eval captures its environment).
    fn lexical_slots(&self, key: BlockKey) -> impl Iterator<Item = u32> + use<'a> {
        let t = self.t;
        let func = self.func();
        t.blocks.get(&key).into_iter().flatten().filter_map(move |&id| {
            let b = &t.bindings[id];
            (b.owner == func && (b.capture.is_none() || b.by_value) && !b.global && b.ns_mirror.is_none()
                && b.mirrors.is_empty()
                && matches!(b.kind, scope::BindKind::Let | scope::BindKind::Const | scope::BindKind::Class | scope::BindKind::Function))
                .then_some(b.slot)
        })
    }

    /// Coalesce consecutive expired registers; CLEAR writes UNBOUND and invalidates
    /// the emitter's boundness proof, just like the initial ENTER.
    fn clear_lexicals(&mut self, slots: impl Iterator<Item = u32>) {
        let mut slots = slots.peekable();
        let loc = self.e().set_location(Location::NONE);
        while let Some(first) = slots.next() {
            let mut count = 1;
            while slots.next_if_eq(&(first + count)).is_some() { count += 1; }
            self.e().ad(Op::CLEAR, Reg::new(first), Count(count));
        }
        self.e().set_location(loc);
    }

    /// A normal fallthrough and a structured jump both end these bindings.
    fn lexical_scope(&mut self, key: BlockKey, body: impl FnOnce(&mut Self)) {
        if self.lexical_slots(key).next().is_none() {
            body(self);
            return;
        }
        let slots = self.lexical_slots(key);
        if let Some(unwind) = &mut self.u().unwind_slots {
            unwind.extend(slots);
        }
        self.push_block(BlockKind::Lexical(key));
        body(self);
        self.pop_block();
        if self.is_reachable() {
            self.clear_lexicals(self.lexical_slots(key));
        }
    }

    /// Any instruction in `body` can transfer directly to its handler, bypassing
    /// lexical fallthroughs. Clear exactly scopes introduced in that region on
    /// the exceptional edge. Enclosing scopes remain live during the handler.
    fn unwound_by(&mut self, body: impl FnOnce(&mut Self)) -> Vec<u32> {
        let outer = self.u().unwind_slots.replace(Vec::new());
        body(self);
        let mut slots = std::mem::replace(&mut self.u().unwind_slots, outer).expect("protected region");
        slots.sort_unstable();
        slots.dedup();
        if let Some(outer) = &mut self.u().unwind_slots { outer.extend_from_slice(&slots); }
        slots
    }

    /// `stmts` in block scope `key`.
    pub(crate) fn scoped(&mut self, key: BlockKey, stmts: &'a [Stmt<'a>]) {
        self.lexical_scope(key, |cx| {
            cx.enter_block(key, stmts);
            cx.stmts(stmts);
        });
    }

    /// Creates the functions declared directly in `stmts` (hoisted to the scope's start).
    pub(crate) fn hoist_functions(&mut self, stmts: &'a [Stmt<'a>]) {
        for stmt in stmts {
            let (span, name, params, body, default) = match stmt {
                Stmt::FuncDecl(decl) => (
                    decl.span,
                    decl.name,
                    &decl.params,
                    &decl.body,
                    false,
                ),
                Stmt::Export(ExportDecl::Named { decl: Some(decl), .. }, _) => {
                    let Stmt::FuncDecl(decl) = &**decl else {
                        continue;
                    };
                    (
                        decl.span,
                        decl.name,
                        &decl.params,
                        &decl.body,
                        false,
                    )
                }
                Stmt::Export(ExportDecl::DefaultFunc(func), _) => (
                    func.span,
                    func.name.unwrap_or("default"),
                    &func.params,
                    &func.body,
                    true,
                ),
                _ => continue,
            };
            self.set_loc(stmt.span());
            let value = self.alloc();
            self.func_decl_value(span, name, params, body, value);
            if let Some(binding) = self.t.decls.get(span.start) {
                self.store_binding(binding, value);
            }
            if default {
                self.store_global(value, "default");
            }
            self.free_reg(value);
        }
    }

    /// The module's requests in source order ([`ModuleRequest`]): each `import` declaration
    /// that runs (in `TypeScript`, one whose specifiers are all unused is elided, as `tsc`
    /// and Bun elide it) and each `export … from`.
    pub(super) fn module_requests(&self, stmts: &'a [Stmt<'a>]) -> Vec<ModuleRequest<'a>> {
        let t = self.t;
        let typescript = crate::Dialect::of_filename(self.filename) == crate::Dialect::TypeScript;
        let mut requests = Vec::new();
        for stmt in stmts {
            match stmt {
                Stmt::Import(decl) => {
                    let bindings = t.imports.get(&decl.span.start).map_or(&[][..], Vec::as_slice);
                    let used = |binding: usize| t.bindings[binding].referenced;
                    if typescript && !decl.specifiers.is_empty() && !bindings.iter().any(|&binding| used(binding)) {
                        continue;
                    }
                    let mut checks = Vec::new();
                    for (index, specifier) in decl.specifiers.iter().enumerate() {
                        if typescript && bindings.get(index).is_some_and(|&binding| !used(binding)) {
                            continue;
                        }
                        match specifier {
                            ImportSpecifier::Default(_) => checks.push("default"),
                            ImportSpecifier::Named { imported, .. } => checks.push(&**imported),
                            ImportSpecifier::Namespace(_) => {}
                        }
                    }
                    requests.push(ModuleRequest {
                        stmt,
                        source: decl.source,
                        with_type: decl.with_type,
                        import_checks: checks,
                        reexport_checks: Vec::new(),
                    });
                }
                Stmt::Export(
                    ExportDecl::Named { decl: None, specifiers, source: Some(source), with_type },
                    _,
                ) => requests.push(ModuleRequest {
                    stmt,
                    source,
                    with_type: with_type.as_deref(),
                    import_checks: Vec::new(),
                    reexport_checks: specifiers.iter().map(|specifier| specifier.local).collect(),
                }),
                Stmt::Export(ExportDecl::All { source, with_type, .. }, _) => requests.push(ModuleRequest {
                    stmt,
                    source,
                    with_type: with_type.as_deref(),
                    import_checks: Vec::new(),
                    reexport_checks: Vec::new(),
                }),
                _ => {}
            }
        }
        requests
    }

    /// The module record's prologue: `JsImport("internal:module", meta)` registers the
    /// module's export table before any of its imports runs, so a cyclic importer already
    /// sees every export name. `meta` is the constant tuple
    /// `(local, indirect, stars, requests, flags)`:
    ///
    /// - `local`: the exported names stored as module globals (declarations, `export { a as
    ///   b }` mirrors, `default`);
    /// - `indirect`: `(exported, request, imported)` for `export { a as b } from`, `export *
    ///   as ns from` (`imported` is `None`: the namespace) and `export { x }` of an imported
    ///   binding;
    /// - `stars`: the requests of `export * from`;
    /// - `requests`: `(specifier, type, imported names, re-exported names)` per request, the
    ///   names the link step checks exist;
    /// - `flags`: bit 0 when the module's code names an undeclared `require` or runs a direct
    ///   `eval` ([`scope::ScopeTable::names_require`]), which Bun gives an ES module.
    pub(super) fn module_prologue(&mut self, stmts: &'a [Stmt<'a>], requests: &[ModuleRequest<'a>]) {
        let t = self.t;
        let body_bindings = &t.funcs[scope::MODULE].body_bindings;
        let mut binding_map: Option<FastMap<&'a str, scope::BindingId>> = None;
        let mut module_binding = |name: &str| {
            if body_bindings.len() > 16 {
                let map = binding_map.get_or_insert_with(|| {
                    let mut map = FastMap::with_capacity_and_hasher(body_bindings.len(), Default::default());
                    for &binding in body_bindings {
                        let entry = &t.bindings[binding];
                        if entry.owner == scope::MODULE {
                            map.entry(&*entry.name).or_insert(binding);
                        }
                    }
                    map
                });
                map.get(name).copied()
            } else {
                body_bindings
                    .iter()
                    .copied()
                    .find(|&binding| *t.bindings[binding].name == *name && t.bindings[binding].owner == scope::MODULE)
            }
        };
        // Local names imported, with their request and imported name (`None`: namespace).
        let mut imported: Vec<(&'a str, usize, Option<&'a str>)> = Vec::new();
        for (request, entry) in requests.iter().enumerate() {
            let Stmt::Import(decl) = entry.stmt else { continue };
            for specifier in decl.specifiers {
                match specifier {
                    ImportSpecifier::Default(local) => imported.push((*local, request, Some("default"))),
                    ImportSpecifier::Namespace(local) => imported.push((*local, request, None)),
                    ImportSpecifier::Named { imported: name, local } => imported.push((*local, request, Some(*name))),
                }
            }
        }
        let mut imported_map: Option<FastMap<&'a str, (usize, Option<&'a str>)>> = None;
        let mut local: Vec<&'a str> = Vec::new();
        let mut indirect: Vec<(&'a str, usize, Option<&'a str>)> = Vec::new();
        let mut stars: Vec<usize> = Vec::new();
        let mut names = Vec::new();
        // Exactly the `export … from` declarations below have requests, in statement order.
        let mut reexport_requests = requests.iter().enumerate()
            .filter_map(|(index, entry)| matches!(entry.stmt, Stmt::Export(..)).then_some(index));
        for stmt in stmts {
            let Stmt::Export(decl, _) = stmt else { continue };
            match decl {
                ExportDecl::Named { decl: Some(decl), .. } => {
                    names.clear();
                    scope::declared_names(decl, &mut names);
                    for &name in &names {
                        if module_binding(name).is_some_and(|binding| t.bindings[binding].global) {
                            local.push(name);
                        }
                    }
                }
                ExportDecl::Named { decl: None, specifiers, source: None, .. } => {
                    for specifier in *specifiers {
                        let found_import = if imported.len() > 16 {
                            let map = imported_map.get_or_insert_with(|| {
                                let mut map = FastMap::with_capacity_and_hasher(imported.len(), Default::default());
                                for &(local, request, name) in &imported {
                                    map.entry(local).or_insert((request, name));
                                }
                                map
                            });
                            map.get(specifier.local).copied()
                        } else {
                            imported
                                .iter()
                                .find(|(name, _, _)| *name == &*specifier.local)
                                .map(|&(_, request, name)| (request, name))
                        };
                        if let Some((request, name)) = found_import {
                            indirect.push((specifier.exported, request, name));
                        } else if module_binding(specifier.local).is_some() {
                            local.push(specifier.exported);
                        }
                    }
                }
                ExportDecl::Named { decl: None, specifiers, source: Some(_), .. } => {
                    let request = reexport_requests.next().expect("export from has a request");
                    for specifier in *specifiers {
                        indirect.push((specifier.exported, request, Some(specifier.local)));
                    }
                }
                ExportDecl::All { alias, .. } => {
                    let request = reexport_requests.next().expect("export from has a request");
                    match alias {
                        Some(alias) => indirect.push((&**alias, request, None)),
                        None => stars.push(request),
                    }
                }
                ExportDecl::DefaultExpr(_) | ExportDecl::DefaultFunc(_) | ExportDecl::DefaultClass(_) => {
                    local.push("default");
                }
                ExportDecl::Declare(_) => {}
            }
        }
        local.sort_unstable();
        local.dedup();
        let local = local.into_iter().map(|name| self.str_const(name)).collect();
        let local = self.e().constant(Constant::Tuple(local));
        let indirect = indirect
            .into_iter()
            .map(|(exported, request, name)| {
                let fields = [
                    self.str_const(exported),
                    self.e().constant(Constant::Int(Int::Small(request as i64))),
                    match name {
                        Some(name) => self.str_const(name),
                        None => self.e().constant(Constant::None),
                    },
                ];
                self.e().constant(Constant::Tuple(fields.into()))
            })
            .collect();
        let indirect = self.e().constant(Constant::Tuple(indirect));
        let stars = stars.into_iter().map(|request| self.e().constant(Constant::Int(Int::Small(request as i64)))).collect();
        let stars = self.e().constant(Constant::Tuple(stars));
        let requests = requests
            .iter()
            .map(|request| {
                let names = |cx: &mut Self, names: &[&str]| {
                    let names = names.iter().map(|name| cx.str_const(name)).collect();
                    cx.e().constant(Constant::Tuple(names))
                };
                let fields = [
                    self.str_const(request.source),
                    match request.with_type {
                        Some(kind) => self.str_const(kind),
                        None => self.e().constant(Constant::None),
                    },
                    names(self, &request.import_checks),
                    names(self, &request.reexport_checks),
                ];
                self.e().constant(Constant::Tuple(fields.into()))
            })
            .collect();
        let requests = self.e().constant(Constant::Tuple(requests));
        let flags = i64::from(t.names_require || !t.direct_evals.is_empty());
        let flags = self.e().constant(Constant::Int(Int::Small(flags)));
        let meta = self.e().constant(Constant::Tuple([local, indirect, stars, requests, flags].into()));
        let args = self.regs().reserve(2);
        self.load_str(args, "internal:module");
        self.e().ad(Op::LOAD_CONST, args.offset(1), meta);
        let result = self.alloc();
        self.call_with(Callee::Intrinsic(Intrinsic::JsImport), &[args, args.offset(1)], result);
        self.free_reg(result);
        self.regs().release_to(args);
    }

    /// Runs the module's requests in source order before evaluating its body: each module is
    /// imported, then linked into this module's record (`JsImport("internal:link", module,
    /// index)`, which checks the names this module imports from it and records it for the
    /// re-exports and `export *` that go through it). A local import binding holds the
    /// imported namespace; its reads look the name up there, so they are live.
    pub(super) fn module_imports(&mut self, requests: Vec<ModuleRequest<'a>>) {
        let t = self.t;
        for (index, request) in requests.into_iter().enumerate() {
            let stmt = request.stmt;
            self.set_loc(stmt.span());
            let module = self.alloc();
            self.import_module_with(request.source, request.with_type, module);
            let args = self.regs().reserve(3);
            self.load_str(args, "internal:link");
            self.e().ad(Op::MOVE, args.offset(1), module);
            self.load_int(args.offset(2), index as i64);
            let linked = self.alloc();
            self.call_with(
                Callee::Intrinsic(Intrinsic::JsImport),
                &[args, args.offset(1), args.offset(2)],
                linked,
            );
            self.free_reg(linked);
            self.regs().release_to(args);
            if let Stmt::Import(decl) = stmt {
                let bindings = t.imports.get(&decl.span.start).map_or(&[][..], Vec::as_slice);
                for (&binding, specifier) in bindings.iter().zip(decl.specifiers) {
                    if !t.bindings[binding].referenced {
                        continue;
                    }
                    // A local import binds where the export lives, not the value it holds
                    // now: each read performs the property lookup, so it stays live.
                    let imported = match specifier {
                        ImportSpecifier::Default(_) => Some("default"),
                        ImportSpecifier::Named { imported, .. } => Some(*imported),
                        ImportSpecifier::Namespace(_) => None,
                    };
                    let Some(imported) = imported else {
                        self.store_binding_storage(binding, module);
                        continue;
                    };
                    let args = self.regs().reserve(3);
                    self.load_str(args, "internal:binding");
                    self.e().ad(Op::MOVE, args.offset(1), module);
                    self.load_str(args.offset(2), imported);
                    let holder = self.alloc();
                    self.call_with(
                        Callee::Intrinsic(Intrinsic::JsImport),
                        &[args, args.offset(1), args.offset(2)],
                        holder,
                    );
                    self.store_binding_storage(binding, holder);
                    self.free_reg(holder);
                    self.regs().release_to(args);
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
    pub(crate) fn stmt(&mut self, stmt: &'a Stmt<'a>) {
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
                    name: decl.name,
                    source_name: Some(decl.name),
                    super_class: decl.super_class,
                    members: decl.members,
                };
                self.class_to(class, value);
                if let Some(binding) = self.t.decls.get(decl.span.start) {
                    self.store_binding(binding, value);
                }
                self.free_reg(value);
            }
            Stmt::EnumDecl { members, span, .. } => self.enum_decl(members, *span),
            Stmt::NamespaceDecl { name, body, span } => self.namespace_decl(name, body, *span),
            Stmt::Export(decl, _) => self.export(decl),
            Stmt::Expr(expr, _) => self.expr_discard(expr),
            Stmt::Return(value, span) => self.return_stmt(value.as_ref(), *span),
            Stmt::Throw(value, _) => {
                let value = self.expr(value);
                self.e()
                    .abc(Op::RAISE, value.reg, value.reg, Flags(RAISE_EXC | RAISE_JS));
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

    pub(crate) fn var_decls(&mut self, kind: VarKind, decls: &'a [VarDeclarator<'a>]) {
        if kind.is_using() {
            self.using_decls(kind, decls);
            return;
        }
        for decl in decls {
            self.set_loc(decl.span);
            match (&decl.pat, &decl.init) {
                (Pattern::Ident(name, span), Some(init)) => {
                    if let Some(binding) = self.t.refs.get(span.start) {
                        self.assign_binding(binding, init, Some(name));
                    } else {
                        let value = self.alloc();
                        self.expr_named(init, value, Some(name));
                        self.store_global(value, name);
                        self.free_reg(value);
                    }
                }
                (Pattern::Ident(name, span), None) => {
                    if kind != VarKind::Var {
                        if let Some(binding) = self.t.refs.get(span.start) {
                            self.init_undefined(binding);
                        } else {
                            let value = self.alloc();
                            self.load_undefined(value);
                            self.store_global(value, name);
                            self.free_reg(value);
                        }
                    }
                }
                (pat, Some(init)) if self.bind_literal(pat, init, true) => {}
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
            if let BlockKind::Lexical(key) = block.kind {
                self.clear_lexicals(self.lexical_slots(key));
                continue;
            }
            let suspended = self.e().suspend_handlers(block.handlers);
            let inner = self.u().blocks.split_off(index);
            match block.kind {
                BlockKind::Finally { body, key } => self.scoped(BlockKey::Finally(key), body),
                BlockKind::Handler { saved, param } => self.leave_handler(saved, param),
                BlockKind::Dispose { stack, is_async } => self.dispose(stack, None, is_async),
                BlockKind::Iterator { iterator, is_async } => {
                    self.close_iterator(iterator, None, is_async);
                }
                BlockKind::Loop { .. } | BlockKind::Breakable { .. } | BlockKind::Lexical(_) => unreachable!(),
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
                    let named = label.is_none_or(|label| labels.contains(&label));
                    named.then_some((index, if is_break { *brk } else { *cont }))
                }
                BlockKind::Breakable {
                    brk,
                    labels,
                    switch,
                } if is_break => {
                    let named =
                        label.map_or(*switch, |label| labels.contains(&label));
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

    fn return_stmt(&mut self, value: Option<&'a Expr<'a>>, span: Span) {
        let cleanups = self.unit().blocks.iter().any(|block| {
            matches!(
                block.kind,
                BlockKind::Finally { .. }
                    | BlockKind::Handler { .. }
                    | BlockKind::Dispose { .. }
                    | BlockKind::Iterator { .. }
            )
        });
        if self.kind() == crate::scope::FuncKind::Constructor {
            // Save the expression before finally blocks run; they can change its source slot.
            let result = value.map(|value| {
                let reg = self.alloc();
                self.expr_to(value, reg);
                reg
            });
            self.leave_blocks(0);
            if self.is_reachable() {
                self.set_loc(span);
                self.ctor_return(result);
            }
            if let Some(reg) = result {
                self.free_reg(reg);
            }
            return;
        }
        let value = match value {
            // An async generator's `return v` is `return await v`.
            Some(value) if self.in_async_generator() => {
                let reg = self.alloc();
                self.expr_to(value, reg);
                self.js_await(reg, reg);
                Val { reg, temp: true }
            }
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
        // With no intervening cleanup the frame itself is leaving. The return
        // operand may be a lexical slot; never clear it before RETURN reads it.
        if cleanups { self.leave_blocks(0); }
        if self.is_reachable() {
            self.set_loc(span);
            self.e().ad(Op::RETURN, value.reg, ());
        }
        self.free(value);
    }

    fn labeled(&mut self, stmt: &'a Stmt<'a>) {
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

    fn loop_stmt(&mut self, stmt: &'a Stmt<'a>, labels: Vec<&'a str>) {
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
            } => self.lexical_scope(BlockKey::For(span.start), |cx| {
                cx.for_loop(init.as_ref(), *test, *update, body, *span, labels);
            }),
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

    fn while_loop(&mut self, test: &'a Expr<'a>, body: &'a Stmt<'a>, labels: Vec<&'a str>) {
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
        init: Option<&'a ForInit<'a>>,
        test: Option<&'a Expr<'a>>,
        update: Option<&'a Expr<'a>>,
        body: &'a Stmt<'a>,
        span: Span,
        labels: Vec<&'a str>,
    ) {
        self.enter_loop_head(BlockKey::For(span.start), None);
        match init {
            Some(ForInit::VarDecl {
                kind,
                decls,
                span: head,
            }) if kind.is_using() => {
                // The head's resources live until the loop ends.
                self.using_scope(*kind == VarKind::AwaitUsing, *head, |cx| {
                    cx.var_decls(*kind, decls);
                    cx.for_loop_rest(test, update, body, span, labels);
                });
                return;
            }
            Some(ForInit::VarDecl { kind, decls, .. }) => self.var_decls(*kind, decls),
            Some(ForInit::Expr(expr)) => self.expr_discard(expr),
            None => {}
        }
        self.for_loop_rest(test, update, body, span, labels);
    }

    /// A `for (;;)` loop after its head's declarations.
    fn for_loop_rest(
        &mut self,
        test: Option<&'a Expr<'a>>,
        update: Option<&'a Expr<'a>>,
        body: &'a Stmt<'a>,
        span: Span,
        labels: Vec<&'a str>,
    ) {
        // Initializer closures belong to the initializer's environment, not to the first
        // test/body's environment. An uncaptured-at-runtime binding stays raw here.
        self.next_loop_cells(span);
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
        self.next_loop_cells(span);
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

    fn enter_loop_head(&mut self, key: BlockKey, initialized: Option<Reg>) {
        self.enter_block(key, &[]);
        if let Some(bindings) = self.t.blocks.get(&key) {
            for &binding in bindings {
                let entry = &self.t.bindings[binding];
                if entry.capture.is_none() && !entry.global && entry.owner == self.func() {
                    let slot = Reg::new(entry.slot);
                    if initialized != Some(slot) {
                        self.e().ad(Op::CLEAR, slot, Count(1));
                    }
                }
            }
        }
    }

    fn next_loop_cells(&mut self, span: Span) {
        if let Some(bindings) = self.t.per_iter.get(&span.start) {
            for &binding in bindings {
                let entry = &self.t.bindings[binding];
                let slot = Reg::new(entry.slot);
                self.e().ad(Op::MAKE_CELL, slot, Flags(MAKE_CELL_LAZY_NEXT));
            }
        }
    }

    /// The register a `for…in`/`for…of` can deliver each item straight into: the slot of
    /// an uncaptured, unexported local declared by the loop head.
    fn direct_item(&mut self, left: ForLeft<'a>) -> Option<Reg> {
        let (ForEachLeft::VarDecl { pat, .. } | ForEachLeft::Pattern(pat)) = left;
        let Pattern::Ident(_, span) = pat else {
            return None;
        };
        let binding = self.t.refs.get(span.start)?;
        let entry = &self.t.bindings[binding];
        if !entry.mirrors.is_empty() || entry.ns_mirror.is_some()
            || (matches!(left, ForEachLeft::Pattern(_))
                && (entry.kind.is_read_only() || !self.unit().emit.is_bound(Reg::new(entry.slot))))
        {
            return None;
        }
        match self.storage(binding) {
            Storage::Slot(slot) => Some(slot),
            _ => None,
        }
    }

    /// Only these two stores, and the lexical resets they overwrite, may be skipped
    /// by the interpreter. Do not skip disposal, export mirrors, cells, defaults,
    /// assignment references or nested patterns (any of them can expose the row).
    fn entry_pair(&mut self, left: ForLeft<'a>, scope: BlockKey) -> Option<[Reg; 2]> {
        let (pat, decl) = match left {
            ForEachLeft::VarDecl { kind, pat, .. } if !kind.is_using() => (pat, true),
            ForEachLeft::Pattern(pat) => (pat, false),
            _ => return None,
        };
        let Pattern::Array { elems, .. } = pat else { return None };
        let [Some(first), Some(second)] = *elems else { return None };
        let mut slot = |elem: &ArrayPatElem<'a>| {
            let ArrayPatElem::Elem { pat: Pattern::Ident(_, span), default: None } = elem else { return None };
            let binding = self.t.refs.get(span.start)?;
            let entry = &self.t.bindings[binding];
            if !entry.mirrors.is_empty() || entry.ns_mirror.is_some() || (!decl && entry.kind.is_read_only()) {
                return None;
            }
            match self.storage(binding) {
                Storage::Slot(slot) if decl || self.unit().emit.is_bound(slot) => Some(slot),
                _ => None,
            }
        };
        let slots = [slot(first)?, slot(second)?];
        if slots[0] == slots[1] || self.t.blocks.get(&scope).is_some_and(|bindings| bindings.iter().any(|&id| {
            let entry = &self.t.bindings[id];
            entry.capture.is_some() || entry.global || !slots.contains(&Reg::new(entry.slot))
        })) {
            return None;
        }
        Some(slots)
    }

    fn assign_left(&mut self, left: ForLeft<'a>, item: Reg) {
        match left {
            ForEachLeft::VarDecl { pat, .. } => self.bind_pattern(pat, item, true),
            ForEachLeft::Pattern(pat) => self.bind_pattern(pat, item, false),
        }
    }

    /// One iteration of a `for…in`/`for…of`: `R[item]` assigned to `left` (unless it was
    /// delivered straight into the binding, `direct`), then `body`. A `using` left is
    /// registered for disposal in a [`Cx::using_scope`] of its own, left at the end of the
    /// iteration.
    fn for_each_body(&mut self, left: ForLeft<'a>, item: Reg, direct: bool, body: &'a Stmt<'a>) {
        match left {
            ForEachLeft::VarDecl { kind, pat, span } if kind.is_using() => {
                let is_async = *kind == VarKind::AwaitUsing;
                self.using_scope(is_async, *span, |cx| {
                    cx.add_disposable(item, is_async, *span);
                    if !direct {
                        cx.bind_pattern(pat, item, true);
                    }
                    cx.stmt(body);
                });
            }
            _ => {
                if !direct {
                    self.assign_left(left, item);
                }
                self.stmt(body);
            }
        }
    }

    fn for_each(
        &mut self,
        left: ForLeft<'a>,
        right: &'a Expr<'a>,
        body: &'a Stmt<'a>,
        span: Span,
        keys: bool,
        labels: Vec<&'a str>,
    ) {
        let mark = self.regs().top();
        self.set_loc(right.span());
        self.enter_loop_head(BlockKey::ForEach(span.start), None);
        let iterator = self.alloc();
        let iterable = self.expr(right);
        let op = if keys { JsControlOp::Enum } else { JsControlOp::LoopIter };
        self.control(op, &[iterable.reg], iterator);
        self.free(iterable);
        let site = self.e().iter_site(IterSite::For);
        let direct = self.direct_item(left);
        let pair = if keys { None } else { self.entry_pair(left, BlockKey::ForEach(span.start)) };
        let item = direct.unwrap_or_else(|| self.alloc());
        // `for…in` iterates its own key list: nothing to close.
        let close = (!keys).then(|| self.iterator_close(iterator, false));
        let end = self.label();
        let body_label = self.e().loop_label();
        let next = self.label();
        self.e().jump_hidden(next);
        self.bind(body_label);
        self.e().mark_bound(item);
        let unwound = self.iteration(close.as_ref(), next, end, labels, |cx| cx.lexical_scope(BlockKey::ForEach(span.start), |cx| {
            cx.enter_loop_head(BlockKey::ForEach(span.start), direct);
            if let Some([first, second]) = pair {
                cx.assign_left(left, item);
                let initialized = cx.label();
                cx.bind(initialized);
                cx.e().js_entry_pair(site, first, second, initialized);
                cx.stmt(body);
            } else {
                cx.for_each_body(left, item, direct.is_some(), body);
            }
        }));
        self.bind(next);
        self.set_loc(right.span());
        self.e()
            .abcx(Op::ITER_NEXT, item, iterator, site, body_label);
        if let Some(close) = close {
            self.iterator_exits(close, end, right.span(), unwound);
        }
        self.bind(end);
        self.regs().release_to(mark);
    }

    /// The closing state of a `for…of`/`for await…of` loop's iterator, made before the
    /// loop by [`Cx::iterator_close`].
    fn iterator_close(&mut self, iterator: Reg, is_async: bool) -> IteratorClose {
        IteratorClose {
            iterator,
            is_async,
            exception: self.alloc(),
            exceptional: self.label(),
            brk: self.label(),
        }
    }

    /// One iteration's block (`cont` and `end` the loop's `continue` and exit targets):
    /// with `close`, `body` is protected and runs beneath a [`BlockKind::Iterator`], and
    /// `break` goes to `close.brk`; [`Cx::iterator_exits`] emits both.
    fn iteration(
        &mut self,
        close: Option<&IteratorClose>,
        cont: Label,
        end: Label,
        labels: Vec<&'a str>,
        body: impl FnOnce(&mut Self),
    ) -> Vec<u32> {
        let Some(close) = close else {
            self.push_block(BlockKind::Loop {
                cont,
                brk: end,
                labels,
            });
            body(self);
            self.pop_block();
            return Vec::new();
        };
        // Beneath the loop block: `continue` to this loop leaves the iterator open, every
        // other jump out closes it with the handlers active outside the protected body.
        self.push_block(BlockKind::Iterator {
            iterator: close.iterator,
            is_async: close.is_async,
        });
        let region = self.e().push_handler(close.exceptional, close.exception);
        self.push_block(BlockKind::Loop {
            cont,
            brk: close.brk,
            labels,
        });
        let unwound = self.unwound_by(body);
        self.pop_block();
        self.e().pop_handler(region);
        self.pop_block();
        unwound
    }

    /// The closing paths of a `for…of`/`for await…of` loop, after its iteration step
    /// (exhaustion and `next` failures leave the iterator alone); `end` follows them:
    ///
    /// ```text
    ///     JMP end
    /// exceptional:                                    an assignment, body or disposal throw
    ///     <cleanup_handler: JsCloseIterator(iterator, exception, is_async)>
    /// brk:                                            `break` (after the iteration's disposal)
    ///     JsCloseIterator(iterator, undefined, is_async)  [await it unless `undefined`]
    /// ```
    ///
    /// Jumps out further and `return` close inline through [`BlockKind::Iterator`]. A close
    /// on a normal exit runs outside the protected body, so its error propagates instead of
    /// closing again.
    fn iterator_exits(&mut self, close: IteratorClose, end: Label, span: Span, unwound: Vec<u32>) {
        if self.is_reachable() {
            self.e().jump_hidden(end);
        }
        self.bind(close.exceptional);
        self.clear_lexicals(unwound.into_iter());
        self.cleanup_handler(close.exception, span, |cx| {
            cx.close_iterator(close.iterator, Some(close.exception), close.is_async);
        });
        self.bind(close.brk);
        self.set_loc(span);
        if self.is_reachable() {
            self.close_iterator(close.iterator, None, close.is_async);
        }
    }

    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    fn for_await(
        &mut self,
        left: ForLeft<'a>,
        right: &'a Expr<'a>,
        body: &'a Stmt<'a>,
        span: Span,
        labels: Vec<&'a str>,
    ) {
        let mark = self.regs().top();
        self.set_loc(right.span());
        self.enter_loop_head(BlockKey::ForEach(span.start), None);
        let iterable = self.expr(right);
        self.free(iterable);
        let iterator = self.alloc();
        self.call_with(
            Callee::Intrinsic(Intrinsic::JsGetAsyncIterator),
            &[iterable.reg],
            iterator,
        );
        let close = self.iterator_close(iterator, true);
        let top = self.e().loop_label();
        let exhausted = self.label();
        let end = self.label();
        self.bind(top);
        // `next()`, its result awaited, `done` then `value` read: the steps run outside the
        // protected body, so their errors leave the iterator open.
        let delegate = self.alloc();
        let projected = if self.awaits_in_driver() {
            let unpack = self.label();
            let item = self.e().loop_label();
            let flags = Flags(compiler::opflags::YIELD_JS_AWAIT_NEXT_ITEM);
            self.e().abc(Op::YIELD, iterator, delegate, flags);
            self.jump(unpack);
            self.bind(item);
            Some((unpack, item))
        } else {
            self.control(JsControlOp::AsyncNext, &[iterator], delegate);
            self.js_await(delegate, delegate);
            self.unpack_async_item(delegate, exhausted);
            None
        };
        let unwound = self.iteration(Some(&close), top, end, labels, |cx| cx.lexical_scope(BlockKey::ForEach(span.start), |cx| {
            cx.enter_loop_head(BlockKey::ForEach(span.start), None);
            cx.for_each_body(left, delegate, false, body);
        }));
        self.e().set_location(Location::NONE);
        self.jump(top);
        if let Some((unpack, item)) = projected {
            self.bind(unpack);
            self.set_loc(right.span());
            self.unpack_async_item(delegate, exhausted);
            self.jump(item);
        }
        self.free_reg(delegate);
        self.iterator_exits(close, end, right.span(), unwound);
        self.bind(exhausted);
        self.bind(end);
        self.regs().release_to(mark);
    }

    /// Unpacks an ordinary iterator result, which can run user code or throw.
    fn unpack_async_item(&mut self, result: Reg, exhausted: Label) {
        let done = self.alloc();
        self.control(JsControlOp::AsyncDone, &[result], done);
        self.e().ad(Op::BR_TRUE, done, exhausted);
        self.free_reg(done);
        self.get_prop(result, result, "value");
    }

    /// Supplies the typed operation directly in the intrinsic call window.
    pub(crate) fn control(&mut self, op: JsControlOp, args: &[Reg], dst: Reg) {
        self.selector_call(Intrinsic::JsControl, op as i64, args, dst);
    }

    /// `R[dst]` = `JsPrivate(selector, args…)`: encode the lexical operation and element slot.
    pub(crate) fn private_op(&mut self, op: JsPrivateOp, slot: u32, args: &[Reg], dst: Reg) {
        self.selector_call(Intrinsic::JsPrivate, op.selector(slot), args, dst);
    }

    /// `R[dst]` = `intrinsic(op, args…)` for a native helper selecting its operation by
    /// its first argument.
    fn selector_call(&mut self, intrinsic: Intrinsic, op: i64, args: &[Reg], dst: Reg) {
        let mut window = self.regs().open_call();
        self.load_const(window.callee(), Constant::Intrinsic(intrinsic));
        let command = self.regs().call_arg(&mut window);
        self.load_int(command, op);
        for &arg in args {
            let slot = self.regs().call_arg(&mut window);
            self.e().ad(Op::MOVE, slot, arg);
        }
        let site = self.e().call_site(None);
        self.e().abcx(Op::CALL, dst, window.base(), Count(args.len() as u32 + 1), site);
        self.regs().close_call(window);
    }

    // ── switch ─────────────────────────────────────────────────────────────────

    fn switch(
        &mut self,
        discriminant: &'a Expr<'a>,
        cases: &'a [SwitchCase<'a>],
        span: Span,
        labels: Vec<&'a str>,
    ) {
        let value = self.alloc();
        self.expr_to(discriminant, value);
        self.lexical_scope(BlockKey::Switch(span.start), |cx| cx.switch_cases(value, cases, span, labels));
        self.free_reg(value);
    }

    fn switch_cases(&mut self, value: Reg, cases: &'a [SwitchCase<'a>], span: Span, labels: Vec<&'a str>) {
        self.enter_block(BlockKey::Switch(span.start), &[]);
        for case in cases {
            self.hoist_functions(case.body);
        }
        let targets: Vec<Label> = cases.iter().map(|_| self.e().label()).collect();
        let end = self.label();
        let default = cases.iter().zip(&targets).find_map(|(case, &target)| {
            case.test.is_none().then_some(target)
        });
        // A failed static run continues at the next effectful case, not the default. A
        // default label interrupts neither evaluation nor run formation.
        let mut run = Vec::new();
        for (case, &target) in cases.iter().zip(&targets) {
            let Some(test) = &case.test else { continue };
            if let Some(literal) = self.constant_of(test)
                && switch_rank(&literal).is_some()
            {
                run.push((literal, target, case.span));
            } else {
                self.switch_literals(value, &mut run);
                self.set_loc(case.span);
                let test = self.expr(test);
                self.e().abcx(Op::JS_BR_CMP, value, test.reg, Flags((JS_BR_CMP_SEQ << 1) | 1), target);
                self.free(test);
            }
        }
        self.switch_literals(value, &mut run);
        self.jump(default.unwrap_or(end));
        self.push_block(BlockKind::Breakable {
            brk: end,
            labels,
            switch: true,
        });
        for (case, &target) in cases.iter().zip(&targets) {
            self.bind(target);
            self.stmts(case.body);
        }
        self.pop_block();
        self.bind(end);
    }

    fn switch_literals(&mut self, value: Reg, run: &mut Vec<(Constant, Label, Span)>) {
        if run.len() < 4 {
            for (literal, target, span) in run.drain(..) {
                self.set_loc(span);
                let test = self.alloc();
                self.load_const(test, literal);
                self.e().abcx(Op::JS_BR_CMP, value, test, Flags((JS_BR_CMP_SEQ << 1) | 1), target);
                self.free_reg(test);
            }
            return;
        }
        self.set_loc(run[0].2);
        // Stable sorting and keeping the first equal key preserve first-duplicate matching.
        run.sort_by(|a, b| switch_order(&a.0, &b.0));
        run.dedup_by(|next, previous| switch_order(&next.0, &previous.0) == Ordering::Equal);
        let keys = self.alloc();
        let items = switch_string_index(run).into_iter().chain(run.iter().map(|(key, _, _)| key.clone()))
            .map(|key| self.e().constant(key)).collect();
        self.load_const(keys, Constant::Tuple(items));
        let ordinal = self.alloc();
        self.control(JsControlOp::Switch, &[value, keys], ordinal);
        let miss = self.label();
        self.switch_branch(CmpOp::Lt, ordinal, 0, miss);
        self.switch_ordinals(ordinal, 0, run);
        self.bind(miss);
        self.regs().release_to(keys);
        run.clear();
    }

    fn switch_ordinals(&mut self, value: Reg, base: usize, run: &[(Constant, Label, Span)]) {
        if run.len() == 1 {
            self.jump(run[0].1);
            return;
        }
        let mid = run.len() / 2;
        let lower = self.label();
        self.switch_branch(CmpOp::Lt, value, (base + mid) as i64, lower);
        self.switch_ordinals(value, base + mid, &run[mid..]);
        self.bind(lower);
        self.switch_ordinals(value, base, &run[..mid]);
    }

    fn switch_branch(&mut self, cmp: CmpOp, value: Reg, limit: i64, target: Label) {
        let k = self.e().constant(Constant::Int(Int::Small(limit)));
        let flags = Flags(u32::from(CmpFlags::new(cmp, BranchSense::IfTrue).to_u8()));
        self.e().abcx(Op::BR_CMP_VK, value, k, flags, target);
    }

    // ── exceptions ─────────────────────────────────────────────────────────────

    fn try_stmt(
        &mut self,
        block: &'a [Stmt<'a>],
        handler: Option<&'a CatchClause<'a>>,
        finalizer: Option<&'a [Stmt<'a>]>,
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
        let unwound = self.unwound_by(|cx| cx.try_catch(block, handler, span));
        self.e().pop_handler(region);
        self.pop_block();
        self.scoped(BlockKey::Finally(span.start), finalizer);
        let location = self.e().set_location(Location::NONE);
        self.e().jump_hidden(end);
        self.bind(exceptional);
        self.clear_lexicals(unwound.into_iter());
        let saved = self.alloc();
        let cleanup_exception = self.alloc();
        let cleanup = self.label();
        self.e().ad(Op::EXC_ENTER, saved, exception);
        self.push_block(BlockKind::Handler { saved, param: None });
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

    /// Leaves an exception handler: `EXC_LEAVE` restores the previously handled exception
    /// from `saved`. A `catch` clause first empties its parameter's register `param`: the
    /// binding is out of scope from here on, so the caught value neither stays reachable
    /// through a dead register nor has to exist for a trace that elided the throw (jit.md
    /// §11 "Elided exceptions").
    fn leave_handler(&mut self, saved: Reg, param: Option<Reg>) {
        if let Some(param) = param {
            self.e().ad(Op::CLEAR, param, Count(1));
        }
        self.e().ad(Op::EXC_LEAVE, saved, ());
    }

    fn try_catch(&mut self, block: &'a [Stmt<'a>], handler: Option<&'a CatchClause<'a>>, span: Span) {
        let Some(handler) = handler else {
            self.scoped(BlockKey::Try(span.start), block);
            return;
        };
        let exception = self.alloc();
        let exceptional = self.label();
        let after = self.label();
        let region = self.e().push_handler(exceptional, exception);
        let unwound = self.unwound_by(|cx| cx.scoped(BlockKey::Try(span.start), block));
        self.e().pop_handler(region);
        let location = self.e().set_location(Location::NONE);
        self.e().jump_hidden(after);
        self.bind(exceptional);
        self.clear_lexicals(unwound.into_iter());
        let saved = self.alloc();
        let cleanup_exception = self.alloc();
        let cleanup = self.label();
        let param = match &handler.param {
            Some(Pattern::Ident(_, span)) => self.t.refs.get(span.start).and_then(|binding| {
                match self.storage(binding) {
                    Storage::Slot(slot) => Some(slot),
                    _ => None,
                }
            }),
            _ => None,
        };
        self.e().ad(Op::EXC_ENTER, saved, exception);
        self.push_block(BlockKind::Handler { saved, param });
        let region = self.e().push_handler(cleanup, cleanup_exception);
        self.set_loc(handler.span);
        let key = BlockKey::Catch(handler.span.start);
        let unwound = self.unwound_by(|cx| cx.lexical_scope(key, |cx| {
            cx.enter_block(key, handler.body);
            // Unwrap even without a binding: JS must not catch GeneratorExit,
            // KeyboardInterrupt, SystemExit or an async generator's return signal.
            let value = cx.alloc();
            cx.call_with(Callee::Intrinsic(Intrinsic::JsUnwrapExc), &[exception], value);
            if let Some(param) = &handler.param {
                cx.bind_pattern(param, value, true);
            }
            cx.free_reg(value);
            cx.stmts(handler.body);
        }));
        self.e().pop_handler(region);
        self.pop_block();
        self.e().set_location(Location::NONE);
        self.leave_handler(saved, param);
        self.e().jump_hidden(after);
        self.bind(cleanup);
        self.clear_lexicals(unwound.into_iter());
        self.leave_handler(saved, param);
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

    fn enum_decl(&mut self, members: &'a [EnumMember<'a>], span: Span) {
        let Some(binding) = self.t.decls.get(span.start) else {
            return;
        };
        let object = self.alloc();
        self.merged_object(binding, object);
        let t = self.t;
        let values = t.enum_values.get(&span.start);
        let mut previous: Option<&str> = None;
        for (index, member) in members.iter().enumerate() {
            self.set_loc(member.span);
            let value = self.alloc();
            let known = values.and_then(|values| values.get(index)).and_then(Option::as_ref);
            let numeric = match known {
                Some(EnumValue::Num(number)) => {
                    self.load_const(value, number_constant(*number));
                    true
                }
                Some(EnumValue::Str(text)) => {
                    self.load_const(value, Constant::Str(text.clone()));
                    false
                }
                None => {
                    // Member names in the initializer resolve (in scope analysis) to
                    // properties of the enum object.
                    match (&member.init, previous) {
                        (Some(init), _) => self.expr_to(init, value),
                        (None, Some(previous)) => {
                            self.get_prop(value, object, previous);
                            let one = self.e().constant(Constant::Int(Int::Small(1)));
                            self.e()
                                .abcx(Op::JS_BINOP_K, value, value, one, Flags(JS_OP_ADD));
                        }
                        (None, None) => self.load_int(value, 0),
                    }
                    true
                }
            };
            self.set_prop(value, object, member.name);
            if numeric {
                let key = self.alloc();
                self.load_str(key, member.name);
                self.set_elem(key, object, value);
                self.free_reg(key);
            }
            self.free_reg(value);
            previous = Some(member.name);
        }
        self.free_reg(object);
    }

    fn namespace_decl(&mut self, name: &str, body: &'a [Stmt<'a>], span: Span) {
        let (Some(binding), Some(func)) = (
            self.t.decls.get(span.start),
            self.t.func_of.get(span.start),
        ) else {
            return;
        };
        let object = self.alloc();
        self.merged_object(binding, object);
        let function = self.alloc();
        self.make_function(func, name, super::Body::Namespace(body), function, span);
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
    fn export(&mut self, decl: &'a ExportDecl<'a>) {
        match decl {
            ExportDecl::Named {
                decl: Some(decl), ..
            } => self.stmt(decl),
            // Re-exports are linked by the module prologue and `module_imports`.
            ExportDecl::Named { .. }
            | ExportDecl::All { .. }
            | ExportDecl::DefaultFunc(_)
            | ExportDecl::Declare(_) => {}
            ExportDecl::DefaultExpr(expr) => {
                let value = self.alloc();
                self.expr_named(expr, value, Some("default"));
                self.store_global(value, "default");
                self.free_reg(value);
            }
            ExportDecl::DefaultClass(class) => {
                let value = self.alloc();
                let name = class.name.unwrap_or("default");
                self.class_to(
                    ClassRef {
                        span: class.span,
                        name,
                        source_name: class.name,
                        super_class: class.super_class,
                        members: class.members,
                    },
                    value,
                );
                if let Some(binding) = self.t.decls.get(class.span.start) {
                    self.store_binding(binding, value);
                }
                self.store_global(value, "default");
                self.free_reg(value);
            }
        }
    }
}

/// The kind of a `using`/`await using` declaration statement.
const fn using_kind(stmt: &Stmt) -> Option<VarKind> {
    match stmt {
        Stmt::VarDecl { kind, .. } if kind.is_using() => Some(*kind),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use compiler::{CodeUnit, Constant, Intrinsic};

    use crate::Mode;

    /// The unit named `qualname` in the tree under `root`.
    fn find<'u>(root: &'u CodeUnit, qualname: &str) -> &'u CodeUnit {
        let mut pending = vec![root];
        while let Some(unit) = pending.pop() {
            if &*unit.qualname == qualname {
                return unit;
            }
            pending.extend(&unit.children);
        }
        panic!("no unit `{qualname}`");
    }

    fn uses(unit: &CodeUnit, intrinsic: Intrinsic) -> bool {
        unit.consts
            .iter()
            .any(|constant| matches!(constant, Constant::Intrinsic(own) if *own == intrinsic))
    }

    /// Whether `unit` awaits: `YIELD … JS_AWAIT`/`JS_AWAIT_NEXT` in a function, `JsAwait` in
    /// a module.
    fn awaits(unit: &CodeUnit) -> bool {
        use compiler::opflags::{YIELD_JS_AWAIT, YIELD_JS_AWAIT_NEXT, YIELD_JS_AWAIT_NEXT_ITEM};
        uses(unit, Intrinsic::JsAwait)
            || compiler::decode(&unit.code).expect("decodable code").iter().any(|ins| {
                ins.op == abi::Op::YIELD
                    && [YIELD_JS_AWAIT, YIELD_JS_AWAIT_NEXT, YIELD_JS_AWAIT_NEXT_ITEM]
                        .map(i64::from)
                        .contains(&ins.fields[2].value)
            })
    }

    #[test]
    fn disjoint_blocks_share_slots_for_settled_bindings() {
        let root = crate::compile(
            "function f(n) {
                if (n) { const a = n; const b = a; n = b; }
                else { const c = n; { const d = c; n = d; } }
                { n = early; let early = 1; }
                { const kept = n; return () => kept + late; let late = 2; }
             }",
            "shared.js",
            Mode::Module,
            crate::Dialect::JavaScript,
        ).expect("blocks compile");
        let f = find(&root, "f");
        let names: Vec<_> = f.slot_names.iter().map(|&id| f.name(id)).collect();
        // A name read before its declaration can raise, so its slot stays its own; a cell
        // does too. `c` and `kept` take `a`'s slot, `d` takes `b`'s.
        assert_eq!(names, ["n", "early", "late", "a", "b"]);
    }

    #[test]
    fn captured_slots_follow_the_resumable_call_prefix() {
        let root = crate::compile(
            "async function f(a, ...rest) {
                let local = a;
                return () => [this, a, rest, arguments, local];
             }",
            "slots.js",
            Mode::Module,
            crate::Dialect::JavaScript,
        ).expect("resumable closure compiles");
        let f = find(&root, "f");
        let names: Vec<_> = f.slot_names.iter().map(|&id| f.name(id)).collect();
        assert_eq!(names, [".generator", "this", "a", "rest", "arguments", "local"]);
        for (slot, name) in names.iter().enumerate().skip(1) {
            assert!(f.cells.iter().any(|cell| {
                cell.source == compiler::CellSource::Slot(slot as u32) && f.name(cell.name) == *name
            }), "missing cell for {name}");
        }
    }

    #[test]
    fn projected_awaits_keep_their_verified_jump_shapes() {
        use abi::{Ins, Op};
        use compiler::opflags::{YIELD_JS_AWAIT_CALL_ITEM, YIELD_JS_AWAIT_NEXT_ITEM};

        let unit = crate::compile(
            "async function f(g) {
                try { return (await g.next()).value; } finally {}
             }
             async function loop(g) {
                for await (const v of g) return v;
             }
             async function unmarked(g) {
                return (await g.next(1)).value + (await g.next()).done;
             }",
            "projected.js",
            Mode::Module,
            crate::Dialect::JavaScript,
        ).expect("projected awaits compile");

        for (name, expected) in [("f", YIELD_JS_AWAIT_CALL_ITEM), ("loop", YIELD_JS_AWAIT_NEXT_ITEM)] {
            let code = find(&unit, name);
            let code_words = compiler::decode(&code.code).expect("valid code");
            let (i, marked) = code_words.iter().enumerate().find(|(_, ins)| {
                ins.op == Op::YIELD && ins.value(2) == expected
            }).expect("projected await");
            assert_eq!(code.code[marked.next as usize].op(), Some(Op::JMP));
            checked_corruption(code, marked.next);
            if expected == YIELD_JS_AWAIT_CALL_ITEM {
                let ordinary = &code_words[i - 1];
                assert_eq!(ordinary.next, marked.pc);
                assert_eq!(ordinary.op, Op::JMP);
                checked_corruption(code, ordinary.pc);
            }
        }
        let unmarked = find(&unit, "unmarked");
        assert!(compiler::decode(&unmarked.code).unwrap().iter().all(|ins| {
            ins.op != Op::YIELD || !matches!(ins.value(2), YIELD_JS_AWAIT_CALL_ITEM | YIELD_JS_AWAIT_NEXT_ITEM)
        }));

        fn checked_corruption(code: &CodeUnit, at: u32) {
            let mut corrupted = code.clone();
            corrupted.code[at as usize] = Ins::ad(Op::NOP, 0, 0);
            let error = compiler::verify(&corrupted).expect_err("lost jump must be rejected");
            assert!(error.to_string().contains("projected"), "{error}");
        }
    }

    /// Every exit of a `using` scope (fallthrough, `return`, `break`, `continue`, `throw`,
    /// a failing initializer, generator and async suspension) compiles to verified code.
    #[test]
    fn using_scopes_compile() {
        let source = "
            function exits(xs: Disposable[], n: number) {
                using a = r(), u = null;
                outer: {
                    using b = r();
                    for (let i = 0; i < n; i++) {
                        using c = r();
                        if (i == 0) continue;
                        if (i == 1) break outer;
                        if (i == 2) throw new Error('t');
                        if (i == 3) return i;
                        break;
                    }
                }
                for (using x of xs) {
                    if (n) continue;
                    break;
                }
                for (using h = r(), m = null; n < 3; n++) {}
                try {
                    using t = r();
                } finally {
                    using f = r();
                }
                switch (n) {
                    case 1: {
                        using s = r();
                    }
                }
                using get = () => a;
                return log.push('body');
            }
            function noUsing() { const using = 1; return using; }
            function* gen() {
                using g = r(), y = yield 1;
                yield 2;
            }
            async function asyncScopes(xs: AsyncDisposable[]) {
                {
                    if (xs) return 0;
                    await using x = null;
                }
                using s = r();
                await using d = r(), e = r();
                for (await using v of xs) {
                    if (v) continue;
                }
                for await (using w of xs) {}
                return 1;
            }
            async function* asyncGen() {
                await using a = r();
                yield 1;
            }
            class C {
                static {
                    using s = r();
                }
                constructor() {
                    using c = r();
                }
            }
            using top = r();
            await using topAsync = r();
        ";
        let unit = crate::compile(source, "using.ts", Mode::Module, crate::Dialect::TypeScript)
            .unwrap_or_else(|error| panic!("{error}"));
        for name in ["exits", "gen", "asyncScopes", "asyncGen", "C.__init__", "<module>"] {
            let code = find(&unit, name);
            assert!(uses(code, Intrinsic::JsAddDisposable), "{name}: no JsAddDisposable");
            assert!(uses(code, Intrinsic::JsDispose), "{name}: no JsDispose");
            assert!(!code.exceptions.is_empty(), "{name}: no exception region");
        }
        for name in ["asyncScopes", "asyncGen", "<module>"] {
            assert!(awaits(find(&unit, name)), "{name}: disposal not awaited");
        }
        for name in ["exits", "gen", "C.__init__"] {
            assert!(!awaits(find(&unit, name)), "{name}: sync disposal awaited");
        }
        assert!(!uses(find(&unit, "noUsing"), Intrinsic::JsDispose));
        assert!(unit.flags.contains(compiler::CodeFlags::COROUTINE));
    }

    /// Every abrupt exit of a `for…of`/`for await…of` (`break`, labelled jumps through
    /// nested loops, `return`, throws, generator suspension) compiles to verified code that
    /// closes the iterator; `for…in` never closes.
    #[test]
    fn iterator_closing_compiles() {
        let source = "
            function exits(xs: Iterable<any>, n: number) {
                outer: for (const x of xs) {
                    inner: for (let [a, b] of xs) {
                        for (using u of xs) {
                            for (const y of xs) {
                                if (y) continue;
                                if (a) continue inner;
                                if (b) continue outer;
                                if (n == 1) break inner;
                                if (n == 2) break outer;
                                if (n == 3) throw new Error('t');
                                if (n == 4) return y;
                                switch (n) { case 5: break; }
                                block: { if (n == 6) break block; }
                                try { break; } finally { n++; }
                            }
                        }
                    }
                }
                lone: { for (const z of xs) break lone; }
            }
            function keysOnly(o: object) {
                for (const k in o) { if (k) break; }
            }
            function* gen(xs: Iterable<number>) {
                for (const x of xs) yield x;
            }
            async function asyncLoops(xs: AsyncIterable<any>) {
                for await (const x of xs) {
                    if (x) break;
                    for (await using y of [x]) return y;
                }
                for await (using w of xs) { if (w) continue; break; }
            }
            class C {
                constructor(xs: number[]) {
                    for (const x of xs) return;
                }
            }
        ";
        let unit = crate::compile(source, "iterators.ts", Mode::Module, crate::Dialect::TypeScript)
            .unwrap_or_else(|error| panic!("{error}"));
        for name in ["exits", "gen", "asyncLoops", "C.__init__"] {
            let code = find(&unit, name);
            assert!(uses(code, Intrinsic::JsCloseIterator), "{name}: no JsCloseIterator");
            assert!(!code.exceptions.is_empty(), "{name}: no exception region");
        }
        assert!(!uses(find(&unit, "keysOnly"), Intrinsic::JsCloseIterator));
        assert!(!awaits(find(&unit, "exits")), "sync close awaited");
        assert!(awaits(find(&unit, "asyncLoops")));
    }

    #[test]
    fn using_bindings_are_lexical() {
        for source in [
            "{ using x = null; let x; }",
            "{ function x() {} using x = null; }",
            "function f(y) { using x = null, x = null; }",
            "let d; let d;",
            "let z; { var z; }",
        ] {
            assert!(crate::compile(source, "a.ts", Mode::Module, crate::Dialect::TypeScript).is_err(), "{source:?} should be rejected");
        }
        for source in [
            "{ using x = null; } { using x = null; }",
            "using x = null; { using x = null; }",
            "for (using x of []) {} for (using x of []) {}",
            // Assigning a `using` binding throws `TypeError` when it runs.
            "function f() { using x = null; return () => { x = 1; }; }",
            "try {} catch (e) { var e = 1; }",
            "class C {} namespace C { export const v = 1; }",
        ] {
            crate::compile(source, "b.ts", Mode::Module, crate::Dialect::TypeScript).unwrap_or_else(|error| panic!("{source:?}: {error}"));
        }
        crate::compile(
            "{ using x = null; } let using = 1; using += 1;",
            "c.ts",
            Mode::Script,
            crate::Dialect::TypeScript,
        )
            .unwrap_or_else(|error| panic!("{error}"));
    }
}

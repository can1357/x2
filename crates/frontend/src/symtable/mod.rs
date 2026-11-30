//! Python's two-pass symbol analysis, including lazy annotation and type scopes.

mod analyze;
mod expression;

#[cfg(test)]
mod options_tests;

#[cfg(test)]
mod tests;

use core::hint::cold_path;

use crate::ast::{
    Alias, Arg, Arguments, Ast, Constant, Expr, ExprContext, ExprId, Keyword, List, Mod, Name,
    Stmt, StmtId, TypeParam,
};
use fast_hash::{FastMap, FastSet};
use crate::scope::{Scope, ScopeFlags, ScopeId, ScopeKey, ScopeKind, SymbolFlags, SymbolTable};
use crate::token::Span;
use crate::{SyntaxError, SyntaxErrorKind};

type Result<T, E = SyntaxError> = std::result::Result<T, E>;

/// Compile-time features inherited by symbol analysis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SymtableOptions {
    /// Defer annotations as strings, also enabled by the module's own future import.
    pub future_annotations: bool,
    /// Permit asynchronous execution directly in the module scope.
    pub top_level_await: bool,
}

#[derive(Default)]
struct Block {
    directives: FastMap<Name, Span>,
    annotations: Option<ScopeId>,
    conditional: bool,
    /// Inside a `try` statement of this scope (any clause), for the PEP 810 lazy-import check.
    in_try: bool,
    unevaluated: bool,
    iter_target: bool,
    iter_expression: usize,
    mangle_only: Option<ScopeId>,
    mangled_names: FastSet<Name>,
    key: Option<ScopeKey>,
    /// What a type-variable scope evaluates, for its error messages (`ste_scope_info`).
    scope_info: Option<&'static str>,
}

struct Builder<'a> {
    ast: &'a mut Ast,
    table: SymbolTable,
    blocks: Vec<Block>,
    stack: Vec<ScopeId>,
    private: Option<Name>,
    future_annotations: bool,
    top_level_await: bool,
    future_statements: FastSet<StmtId>,
    mangled: FastMap<(Name, Name), Name>,
    /// The native-stack address nested expressions may not pass ([`crate::stack::limit`]).
    stack_limit: usize,
}

/// Analyze an arena AST into Python 3.15 scopes and resolved frame slots.
pub fn build(ast: &mut Ast) -> Result<SymbolTable> {
    build_with_options(ast, SymtableOptions::default())
}

/// Analyze scopes with inherited future features and top-level asynchronous execution.
pub fn build_with_options(ast: &mut Ast, options: SymtableOptions) -> Result<SymbolTable> {
    let mut builder = Builder {
        ast,
        table: SymbolTable::default(),
        blocks: Vec::new(),
        stack: Vec::new(),
        private: None,
        future_annotations: options.future_annotations,
        top_level_await: options.top_level_await,
        future_statements: FastSet::default(),
        mangled: FastMap::default(),
        stack_limit: crate::stack::limit(),
    };
    let top = builder.ast.intern("top");
    builder.enter(ScopeKey::Module, ScopeKind::Module, top, 0)?;
    match builder.ast.root() {
        Mod::Module { body } | Mod::Interactive { body } => {
            builder.futures(body)?;
            builder.docstring(body);
            builder.statements(body)?;
        }
        Mod::Expression { body } => builder.expression(body)?,
        Mod::FunctionType { argtypes, returns } => {
            builder.expressions(argtypes)?;
            builder.expression(returns)?;
        }
    }
    builder.analyze()?;
    builder.slots();
    Ok(builder.table)
}

impl Builder<'_> {
    fn current(&self) -> ScopeId {
        *self.stack.last().expect("module scope is always present")
    }

    fn error(&self, span: Span, message: &str) -> SyntaxError {
        SyntaxError::new(
            SyntaxErrorKind::Syntax,
            message,
            self.ast.line(span.lo),
            span,
        )
        .without_source_text()
    }

    fn enter(
        &mut self,
        key: ScopeKey,
        kind: ScopeKind,
        name: Name,
        offset: u32,
    ) -> Result<ScopeId> {
        let parent = self.stack.last().copied();
        let mut scope = Scope::new(
            kind,
            name,
            if parent.is_some() {
                self.ast.line(offset)
            } else {
                0
            },
            parent,
        );
        let mut block = Block {
            key: Some(key),
            ..Block::default()
        };
        if let Some(parent) = parent {
            scope.nested = self.table[parent].nested || function_like(self.table[parent].kind);
            if kind == ScopeKind::Function && self.table[parent].kind == ScopeKind::Class {
                scope.flags |= ScopeFlags::METHOD;
            }
            block.iter_expression = self.blocks[parent.index()].iter_expression;
            if kind != ScopeKind::Class {
                block.mangle_only = self.blocks[parent.index()].mangle_only;
                scope.mangle_only = block.mangle_only;
            }
        }
        let id = self.table.add(key, scope);
        self.blocks.push(block);
        if let Some(parent) = parent
            && !(self.future_annotations && kind == ScopeKind::Annotation)
        {
            self.table[parent].children.push(id);
        }
        self.stack.push(id);
        if matches!(
            kind,
            ScopeKind::Annotation | ScopeKind::TypeAlias | ScopeKind::TypeVariable
        ) {
            self.synthetic(
                ".format",
                SymbolFlags::DEF_PARAM | SymbolFlags::USE,
                Span::empty(offset),
            )?;
        }
        Ok(id)
    }

    fn leave(&mut self) {
        self.stack.pop();
    }

    fn mangle(&mut self, name: Name) -> Name {
        let Some(class) = self.private else {
            return name;
        };
        if let Some(owner) = self.blocks[self.current().index()].mangle_only
            && !self.blocks[owner.index()].mangled_names.contains(&name)
        {
            return name;
        }
        let text = &self.ast[name];
        if !text.starts_with("__") || text.ends_with("__") || text.contains('.') {
            return name;
        }
        if let Some(&mangled) = self.mangled.get(&(class, name)) {
            return mangled;
        }
        let class_text = self.ast[class].trim_start_matches('_');
        if class_text.is_empty() {
            cold_path();
            return name;
        }
        let text = format!("_{class_text}{text}");
        let mangled = self.ast.intern(&text);
        self.mangled.insert((class, name), mangled);
        mangled
    }

    fn check_name(&self, name: Name, span: Span, context: ExprContext) -> Result<()> {
        if &self.ast[name] == "__debug__" {
            cold_path();
            match context {
                ExprContext::Store => return Err(self.error(span, "cannot assign to __debug__")),
                ExprContext::Del => return Err(self.error(span, "cannot delete __debug__")),
                ExprContext::Load => {}
            }
        }
        Ok(())
    }

    fn define(&mut self, name: Name, flags: SymbolFlags, span: Span) -> Result<()> {
        let id = self.current();
        if flags.intersects(SymbolFlags::DEF_BOUND) {
            self.check_name(name, span, ExprContext::Store)?;
        }
        if flags.contains(SymbolFlags::DEF_TYPE_PARAM)
            && let Some(owner) = self.blocks[id.index()].mangle_only
        {
            self.blocks[owner.index()].mangled_names.insert(name);
            if !self.table[owner].mangled_names.contains(&name) {
                self.table[owner].mangled_names.push(name);
            }
        }
        let mangled = self.mangle(name);
        let old = self.table[id]
            .lookup(mangled)
            .map_or(SymbolFlags::empty(), |symbol| symbol.flags);
        // CPython names the parameter as written, before mangling.
        if flags.contains(SymbolFlags::DEF_PARAM) && old.contains(SymbolFlags::DEF_PARAM) {
            cold_path();
            let message = format!(
                "duplicate parameter '{}' in function definition",
                &self.ast[name]
            );
            return Err(self.error(span, &message));
        }
        if flags.contains(SymbolFlags::DEF_TYPE_PARAM) && old.contains(SymbolFlags::DEF_TYPE_PARAM)
        {
            let message = format!("duplicate type parameter '{}'", &self.ast[name]);
            return Err(self.error(span, &message));
        }
        self.define_at(id, mangled, flags, span)
    }

    fn define_at(&mut self, id: ScopeId, name: Name, flags: SymbolFlags, span: Span) -> Result<()> {
        let old = self.table[id]
            .lookup(name)
            .map_or(SymbolFlags::empty(), |symbol| symbol.flags);
        let mut combined = old | flags;
        if self.blocks[id.index()].iter_target {
            if combined.intersects(SymbolFlags::DEF_GLOBAL | SymbolFlags::DEF_NONLOCAL) {
                cold_path();
                let message = format!(
                    "comprehension inner loop cannot rebind assignment expression target '{}'",
                    &self.ast[name]
                );
                return Err(self.error(span, &message));
            }
            combined |= SymbolFlags::DEF_COMP_ITER;
        }
        self.table[id].entry(name).flags = combined;
        if flags.contains(SymbolFlags::DEF_PARAM) {
            self.table[id].varnames.push(name);
        } else if flags.contains(SymbolFlags::DEF_GLOBAL) {
            self.table[ScopeId::MODULE].entry(name).flags |= flags;
        }
        Ok(())
    }

    fn synthetic(&mut self, text: &str, flags: SymbolFlags, span: Span) -> Result<()> {
        let name = self.ast.intern(text);
        self.define(name, flags, span)
    }

    fn flags(&mut self, name: Name) -> SymbolFlags {
        let name = self.mangle(name);
        self.table[self.current()]
            .lookup(name)
            .map_or(SymbolFlags::empty(), |symbol| symbol.flags)
    }

    fn docstring(&mut self, body: List<StmtId>) {
        if let Some(&first) = self.ast[body].first()
            && let Stmt::Expr { value } = self.ast[first]
            && let Expr::Constant { value, .. } = self.ast[value]
            && matches!(self.ast.constant(value), Constant::Str(_))
        {
            let current = self.current();
            self.table[current].flags |= ScopeFlags::HAS_DOCSTRING;
        }
    }

    fn futures(&mut self, body: List<StmtId>) -> Result<()> {
        let index = if let Some(&first) = self.ast[body].first()
            && let Stmt::Expr { value } = self.ast[first]
            && let Expr::Constant { value, .. } = self.ast[value]
            && matches!(self.ast.constant(value), Constant::Str(_))
        {
            1
        } else {
            0
        };
        for index in index..body.len() {
            let statement = self.ast[body][index];
            let Stmt::ImportFrom {
                module: Some(module),
                level: 0,
                names,
                ..
            } = self.ast[statement]
            else {
                break;
            };
            if &self.ast[module] != "__future__" {
                break;
            }
            self.future_statements.insert(statement);
            for i in 0..names.len() {
                let alias = self.ast[names][i];
                match &self.ast[alias.name] {
                    "annotations" => self.future_annotations = true,
                    "nested_scopes" | "generators" | "division" | "absolute_import"
                    | "with_statement" | "print_function" | "unicode_literals"
                    | "barry_as_FLUFL" | "generator_stop" => {}
                    "braces" => return Err(self.error(alias.span, "not a chance")),
                    other => {
                        let message = format!("future feature {other} is not defined");
                        return Err(self.error(alias.span, &message));
                    }
                }
            }
        }
        Ok(())
    }

    fn statements(&mut self, body: List<StmtId>) -> Result<()> {
        for index in 0..body.len() {
            self.statement(self.ast[body][index])?;
        }
        Ok(())
    }

    fn statement(&mut self, id: StmtId) -> Result<()> {
        let span = self.ast.span(id);
        match self.ast[id] {
            Stmt::FunctionDef {
                name,
                args,
                body,
                decorator_list,
                returns,
                type_params,
            }
            | Stmt::AsyncFunctionDef {
                name,
                args,
                body,
                decorator_list,
                returns,
                type_params,
            } => {
                self.define(name, SymbolFlags::DEF_LOCAL, span)?;
                let args = self.ast[args];
                self.defaults(args)?;
                self.expressions(decorator_list)?;
                if !type_params.is_empty() {
                    self.type_parameters(id, name, type_params, Some(args))?;
                }
                self.function_annotations(id, args, returns)?;
                let function =
                    self.enter(ScopeKey::Function(id), ScopeKind::Function, name, span.lo)?;
                if matches!(self.ast[id], Stmt::AsyncFunctionDef { .. }) {
                    self.table[function].flags |= ScopeFlags::COROUTINE;
                }
                self.docstring(body);
                self.parameters(args)?;
                self.statements(body)?;
                self.leave();
                if !type_params.is_empty() {
                    self.leave();
                }
            }
            Stmt::ClassDef {
                name,
                bases,
                keywords,
                body,
                decorator_list,
                type_params,
            } => {
                self.define(name, SymbolFlags::DEF_LOCAL, span)?;
                self.expressions(decorator_list)?;
                let private = self.private;
                if !type_params.is_empty() {
                    // Generic-class headers mangle only their own type parameters.
                    self.enter_type_parameters(id, name, None)?;
                    self.private = Some(name);
                    let current = self.current();
                    self.blocks[current.index()].mangle_only = Some(current);
                    self.table[current].mangle_only = Some(current);
                    self.visit_type_parameters(id, type_params)?;
                }
                self.expressions(bases)?;
                self.keywords(keywords)?;
                self.enter(ScopeKey::Class(id), ScopeKind::Class, name, span.lo)?;
                self.private = Some(name);
                if !type_params.is_empty() {
                    self.synthetic("__type_params__", SymbolFlags::DEF_LOCAL, span)?;
                    self.synthetic(".type_params", SymbolFlags::USE, span)?;
                }
                self.docstring(body);
                self.statements(body)?;
                self.leave();
                if !type_params.is_empty() {
                    self.leave();
                }
                self.private = private;
            }
            Stmt::TypeAlias {
                name,
                type_params,
                value,
            } => {
                self.expression(name)?;
                let Expr::Name { id: name, .. } = self.ast[name] else {
                    unreachable!("type alias target is a name")
                };
                let in_class = self.table[self.current()].kind == ScopeKind::Class;
                if !type_params.is_empty() {
                    self.type_parameters(id, name, type_params, None)?;
                }
                let alias =
                    self.enter(ScopeKey::TypeAlias(id), ScopeKind::TypeAlias, name, span.lo)?;
                if in_class {
                    self.class_visible(alias, self.ast.span(value))?;
                }
                self.expression(value)?;
                self.leave();
                if !type_params.is_empty() {
                    self.leave();
                }
            }
            Stmt::Return { value } => self.optional_expression(value)?,
            Stmt::Delete { targets } => self.expressions(targets)?,
            Stmt::Assign { targets, value } => {
                self.expressions(targets)?;
                self.expression(value)?;
            }
            Stmt::AugAssign { target, value, .. } => {
                self.expression(target)?;
                self.expression(value)?;
            }
            Stmt::AnnAssign {
                target,
                annotation,
                value,
                simple,
            } => {
                if let Expr::Name { id: name, .. } = self.ast[target] {
                    let flags = self.flags(name);
                    if simple
                        && self.current() != ScopeId::MODULE
                        && flags.intersects(SymbolFlags::DEF_GLOBAL | SymbolFlags::DEF_NONLOCAL)
                    {
                        let kind = if flags.contains(SymbolFlags::DEF_GLOBAL) {
                            "global"
                        } else {
                            "nonlocal"
                        };
                        let message =
                            format!("annotated name '{}' can't be {kind}", &self.ast[name]);
                        return Err(self.error(span, &message));
                    }
                    if simple {
                        self.define(
                            name,
                            SymbolFlags::DEF_LOCAL | SymbolFlags::DEF_ANNOT,
                            self.ast.span(target),
                        )?;
                    } else if value.is_some() {
                        self.define(name, SymbolFlags::DEF_LOCAL, self.ast.span(target))?;
                    }
                } else {
                    self.expression(target)?;
                }
                self.variable_annotation(id, annotation)?;
                self.optional_expression(value)?;
            }
            Stmt::For {
                target,
                iter,
                body,
                orelse,
            }
            | Stmt::AsyncFor {
                target,
                iter,
                body,
                orelse,
            } => {
                if matches!(self.ast[id], Stmt::AsyncFor { .. }) {
                    self.require_coroutine(span, "'async for' outside async function")?;
                }
                self.expression(target)?;
                self.expression(iter)?;
                self.conditional_bodies(body, orelse)?;
            }
            Stmt::While { test, body, orelse } | Stmt::If { test, body, orelse } => {
                self.expression(test)?;
                self.conditional_bodies(body, orelse)?;
            }
            Stmt::With { items, body } | Stmt::AsyncWith { items, body } => {
                if matches!(self.ast[id], Stmt::AsyncWith { .. }) {
                    self.require_coroutine(span, "'async with' outside async function")?;
                }
                let current = self.current();
                let old = self.blocks[current.index()].conditional;
                self.blocks[current.index()].conditional = true;
                for i in 0..items.len() {
                    let item = self.ast[items][i];
                    self.expression(item.context_expr)?;
                    self.optional_expression(item.optional_vars)?;
                }
                self.statements(body)?;
                self.blocks[current.index()].conditional = old;
            }
            Stmt::Match { subject, cases } => {
                self.expression(subject)?;
                let current = self.current();
                let old = self.blocks[current.index()].conditional;
                self.blocks[current.index()].conditional = true;
                for i in 0..cases.len() {
                    let case = self.ast[cases][i];
                    self.pattern(case.pattern)?;
                    self.optional_expression(case.guard)?;
                    self.statements(case.body)?;
                }
                self.blocks[current.index()].conditional = old;
            }
            Stmt::Raise { exc, cause } => {
                self.optional_expression(exc)?;
                self.optional_expression(cause)?;
            }
            Stmt::Try {
                body,
                handlers,
                orelse,
                finalbody,
            }
            | Stmt::TryStar {
                body,
                handlers,
                orelse,
                finalbody,
            } => {
                let current = self.current();
                let old = self.blocks[current.index()].conditional;
                self.blocks[current.index()].conditional = true;
                let in_try = core::mem::replace(&mut self.blocks[current.index()].in_try, true);
                self.statements(body)?;
                for i in 0..handlers.len() {
                    let handler = self.ast[handlers][i];
                    self.optional_expression(handler.type_)?;
                    if let Some(name) = handler.name {
                        self.define(name, SymbolFlags::DEF_LOCAL, handler.span)?;
                        self.table[current].unbinds.push(name);
                    }
                    self.statements(handler.body)?;
                }
                self.statements(orelse)?;
                self.statements(finalbody)?;
                self.blocks[current.index()].in_try = in_try;
                self.blocks[current.index()].conditional = old;
            }
            Stmt::Assert { test, msg } => {
                self.expression(test)?;
                self.optional_expression(msg)?;
            }
            Stmt::Import { names, is_lazy } => {
                if is_lazy {
                    self.check_lazy_import("lazy import", names, span)?;
                }
                self.imports(names)?;
            }
            Stmt::ImportFrom {
                names,
                module,
                level,
                is_lazy,
            } => {
                if is_lazy {
                    self.check_lazy_import("lazy from ... import", names, span)?;
                }
                self.imports(names)?;
                if level == 0
                    && module.is_some_and(|module| &self.ast[module] == "__future__")
                    && !self.future_statements.contains(&id)
                {
                    return Err(self.error(
                        span,
                        "from __future__ imports must occur at the beginning of the file",
                    ));
                }
            }
            Stmt::Global { names } => self.directives(names, SymbolFlags::DEF_GLOBAL, span)?,
            Stmt::Nonlocal { names } => self.directives(names, SymbolFlags::DEF_NONLOCAL, span)?,
            Stmt::Expr { value } => self.expression(value)?,
            Stmt::Pass | Stmt::Break | Stmt::Continue => {}
        }
        Ok(())
    }

    fn conditional_bodies(&mut self, body: List<StmtId>, orelse: List<StmtId>) -> Result<()> {
        let current = self.current();
        let old = self.blocks[current.index()].conditional;
        self.blocks[current.index()].conditional = true;
        self.statements(body)?;
        self.statements(orelse)?;
        self.blocks[current.index()].conditional = old;
        Ok(())
    }

    fn directives(&mut self, names: List<Name>, flag: SymbolFlags, span: Span) -> Result<()> {
        for i in 0..names.len() {
            let name = self.ast[names][i];
            let old = self.flags(name);
            if old.intersects(
                SymbolFlags::DEF_PARAM
                    | SymbolFlags::DEF_LOCAL
                    | SymbolFlags::USE
                    | SymbolFlags::DEF_ANNOT,
            ) {
                let kind = if flag.contains(SymbolFlags::DEF_GLOBAL) {
                    "global"
                } else {
                    "nonlocal"
                };
                let text = &self.ast[name];
                let message = if old.contains(SymbolFlags::DEF_PARAM) {
                    format!("name '{text}' is parameter and {kind}")
                } else if old.contains(SymbolFlags::USE) {
                    format!("name '{text}' is used prior to {kind} declaration")
                } else if old.contains(SymbolFlags::DEF_ANNOT) {
                    format!("annotated name '{text}' can't be {kind}")
                } else {
                    format!("name '{text}' is assigned to before {kind} declaration")
                };
                return Err(self.error(span, &message));
            }
            self.define(name, flag, span)?;
            let name = self.mangle(name);
            let current = self.current();
            self.blocks[current.index()]
                .directives
                .entry(name)
                .or_insert(span);
        }
        Ok(())
    }

    /// PEP 810: a lazy import must be at module level outside every `try`, and not `*`.
    fn check_lazy_import(&self, what: &str, names: List<Alias>, span: Span) -> Result<()> {
        let current = self.current();
        let place = if self.blocks[current.index()].in_try {
            Some("try/except blocks")
        } else {
            match self.table[current].kind {
                ScopeKind::Function => Some("functions"),
                ScopeKind::Class => Some("classes"),
                _ => None,
            }
        };
        if let Some(place) = place {
            return Err(self.error(span, &format!("{what} not allowed inside {place}")));
        }
        if self.ast[names]
            .iter()
            .any(|alias| &self.ast[alias.name] == "*")
        {
            return Err(self.error(span, "lazy from ... import * is not allowed"));
        }
        Ok(())
    }

    fn imports(&mut self, names: List<Alias>) -> Result<()> {
        for i in 0..names.len() {
            let alias = self.ast[names][i];
            let name = alias.asname.unwrap_or(alias.name);
            if &self.ast[name] == "*" {
                if self.table[self.current()].kind != ScopeKind::Module {
                    return Err(self.error(alias.span, "import * only allowed at module level"));
                }
            } else {
                let name = if let Some(dot) = self.ast[name].find('.') {
                    let text = self.ast[name][..dot].to_owned();
                    self.ast.intern(&text)
                } else {
                    name
                };
                self.define(name, SymbolFlags::DEF_IMPORT, alias.span)?;
            }
        }
        Ok(())
    }

    fn defaults(&mut self, args: Arguments) -> Result<()> {
        self.expressions(args.defaults)?;
        for i in 0..args.kw_defaults.len() {
            self.optional_expression(self.ast[args.kw_defaults][i])?;
        }
        Ok(())
    }

    fn parameters(&mut self, args: Arguments) -> Result<()> {
        for list in [args.posonlyargs, args.args, args.kwonlyargs] {
            for i in 0..list.len() {
                let arg = self.ast[list][i];
                self.define(arg.arg, SymbolFlags::DEF_PARAM, arg.span)?;
            }
        }
        if let Some(arg) = args.vararg {
            self.define(arg.arg, SymbolFlags::DEF_PARAM, arg.span)?;
            let current = self.current();
            self.table[current].flags |= ScopeFlags::VARARGS;
        }
        if let Some(arg) = args.kwarg {
            self.define(arg.arg, SymbolFlags::DEF_PARAM, arg.span)?;
            let current = self.current();
            self.table[current].flags |= ScopeFlags::VARKEYWORDS;
        }
        Ok(())
    }

    fn class_visible(&mut self, id: ScopeId, span: Span) -> Result<()> {
        self.table[id].flags |= ScopeFlags::CAN_SEE_CLASS_SCOPE;
        self.synthetic("__classdict__", SymbolFlags::USE, span)
    }

    fn argument_annotations(&mut self, args: List<Arg>) -> Result<()> {
        for i in 0..args.len() {
            self.optional_expression(self.ast[args][i].annotation)?;
        }
        Ok(())
    }

    fn function_annotations(
        &mut self,
        owner: StmtId,
        args: Arguments,
        returns: Option<ExprId>,
    ) -> Result<()> {
        let parent = self.current();
        let visible = self.table[parent].kind == ScopeKind::Class
            || self.table[parent]
                .flags
                .contains(ScopeFlags::CAN_SEE_CLASS_SCOPE);
        let span = self.ast.span(owner);
        let name = self.ast.intern("__annotate__");
        let id = self.enter(
            ScopeKey::Annotations(owner),
            ScopeKind::Annotation,
            name,
            span.lo,
        )?;
        if visible {
            self.class_visible(id, span)?;
        }
        self.argument_annotations(args.posonlyargs)?;
        self.argument_annotations(args.args)?;
        if let Some(arg) = args.vararg {
            self.optional_expression(arg.annotation)?;
        }
        if let Some(arg) = args.kwarg {
            self.optional_expression(arg.annotation)?;
        }
        self.argument_annotations(args.kwonlyargs)?;
        self.optional_expression(returns)?;
        self.leave();
        Ok(())
    }

    fn variable_annotation(&mut self, owner: StmtId, annotation: ExprId) -> Result<()> {
        let parent = self.current();
        let kind = self.table[parent].kind;
        let span = self.ast.span(annotation);
        if (kind == ScopeKind::Module
            || (kind == ScopeKind::Class && self.blocks[parent.index()].conditional))
            && !self.table[parent]
                .flags
                .contains(ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS)
        {
            self.table[parent].flags |= ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS;
            self.synthetic("__conditional_annotations__", SymbolFlags::USE, span)?;
        }
        let annotation_scope = if let Some(id) = self.blocks[parent.index()].annotations {
            self.stack.push(id);
            id
        } else {
            let key = match kind {
                ScopeKind::Module => ScopeKey::ModuleAnnotations,
                ScopeKind::Class => {
                    let Some(ScopeKey::Class(statement)) = self.blocks[parent.index()].key else {
                        unreachable!("class scope has an AST key")
                    };
                    ScopeKey::Annotations(statement)
                }
                _ => ScopeKey::Annotations(owner),
            };
            let name = self.ast.intern("__annotate__");
            let id = self.enter(key, ScopeKind::Annotation, name, span.lo)?;
            self.blocks[parent.index()].annotations = Some(id);
            if kind == ScopeKind::Class && !self.future_annotations {
                self.table[parent].flags |= ScopeFlags::NEEDS_CLASSDICT;
                self.class_visible(id, span)?;
            }
            id
        };
        self.blocks[annotation_scope.index()].unevaluated = kind == ScopeKind::Function;
        self.expression(annotation)?;
        self.blocks[annotation_scope.index()].unevaluated = false;
        self.leave();
        Ok(())
    }

    fn enter_type_parameters(
        &mut self,
        owner: StmtId,
        name: Name,
        args: Option<Arguments>,
    ) -> Result<()> {
        let parent = self.current();
        let span = self.ast.span(owner);
        let id = self.enter(
            ScopeKey::TypeParams(owner),
            ScopeKind::TypeParameters,
            name,
            span.lo,
        )?;
        if self.table[parent].kind == ScopeKind::Class {
            self.class_visible(id, span)?;
        }
        if matches!(self.ast[owner], Stmt::ClassDef { .. }) {
            for text in [".type_params", ".generic_base"] {
                self.synthetic(text, SymbolFlags::DEF_LOCAL | SymbolFlags::USE, span)?;
            }
        }
        if let Some(args) = args {
            // CPython's ASDL defaults sequence is non-null even when it is empty.
            self.synthetic(".defaults", SymbolFlags::DEF_PARAM, span)?;
            if self.ast[args.kw_defaults].iter().any(Option::is_some) {
                self.synthetic(".kwdefaults", SymbolFlags::DEF_PARAM, span)?;
            }
        }
        Ok(())
    }

    fn type_parameters(
        &mut self,
        owner: StmtId,
        name: Name,
        params: List<TypeParam>,
        args: Option<Arguments>,
    ) -> Result<()> {
        self.enter_type_parameters(owner, name, args)?;
        self.visit_type_parameters(owner, params)
    }

    fn visit_type_parameters(&mut self, owner: StmtId, params: List<TypeParam>) -> Result<()> {
        for i in 0..params.len() {
            let parameter = self.ast[params][i];
            let name = parameter.name();
            self.define(
                name,
                SymbolFlags::DEF_LOCAL | SymbolFlags::DEF_TYPE_PARAM,
                parameter.span(),
            )?;
            if &self.ast[name] == "__classdict__" {
                return Err(self.error(
                    parameter.span(),
                    "reserved name '__classdict__' cannot be used for type parameter",
                ));
            }
            let index = u32::try_from(i).expect("type parameter index fits u32");
            if let TypeParam::TypeVar {
                bound: Some(bound), ..
            } = parameter
            {
                let info = if matches!(self.ast[bound], Expr::Tuple { .. }) {
                    "a TypeVar constraint"
                } else {
                    "a TypeVar bound"
                };
                self.type_variable(ScopeKey::TypeParamBound { owner, index }, name, bound, info)?;
            }
            if let Some(default) = parameter.default_value() {
                let info = match parameter {
                    TypeParam::TypeVar { .. } => "a TypeVar default",
                    TypeParam::ParamSpec { .. } => "a ParamSpec default",
                    TypeParam::TypeVarTuple { .. } => "a TypeVarTuple default",
                };
                self.type_variable(
                    ScopeKey::TypeParamDefault { owner, index },
                    name,
                    default,
                    info,
                )?;
            }
        }
        Ok(())
    }

    fn type_variable(
        &mut self,
        key: ScopeKey,
        name: Name,
        value: ExprId,
        info: &'static str,
    ) -> Result<()> {
        let parent = self.current();
        let span = self.ast.span(value);
        let id = self.enter(key, ScopeKind::TypeVariable, name, span.lo)?;
        self.blocks[id.index()].scope_info = Some(info);
        if self.table[parent]
            .flags
            .contains(ScopeFlags::CAN_SEE_CLASS_SCOPE)
        {
            self.class_visible(id, span)?;
        }
        self.expression(value)?;
        self.leave();
        Ok(())
    }

    fn allows_top_level_await(&self) -> bool {
        self.top_level_await && self.table[self.current()].kind == ScopeKind::Module
    }

    fn require_coroutine(&mut self, span: Span, message: &str) -> Result<()> {
        let current = self.current();
        if self.allows_top_level_await() {
            self.table[current].flags |= ScopeFlags::COROUTINE;
        }
        if !self.table[current].flags.contains(ScopeFlags::COROUTINE) {
            return Err(self.error(span, message));
        }
        Ok(())
    }

    fn keywords(&mut self, keywords: List<Keyword>) -> Result<()> {
        for i in 0..keywords.len() {
            let keyword = self.ast[keywords][i];
            if let Some(name) = keyword.arg {
                self.check_name(name, keyword.span, ExprContext::Store)?;
            }
        }
        for i in 0..keywords.len() {
            self.expression(self.ast[keywords][i].value)?;
        }
        Ok(())
    }
}

const fn function_like(kind: ScopeKind) -> bool {
    !matches!(kind, ScopeKind::Module | ScopeKind::Class)
}

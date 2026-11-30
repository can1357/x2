//! Expression scopes, comprehension bindings and structural-pattern captures.

use core::hint::cold_path;

use crate::ast::{Comprehension, Expr, ExprContext, ExprId, List, Pattern, PatternId};
use crate::scope::{ScopeFlags, ScopeId, ScopeKey, ScopeKind, SymbolFlags};
use crate::token::Span;

use super::{Builder, Result, function_like};

impl Builder<'_> {
    pub(super) fn expressions(&mut self, values: List<ExprId>) -> Result<()> {
        for i in 0..values.len() {
            self.expression(self.ast[values][i])?;
        }
        Ok(())
    }

    pub(super) fn optional_expression(&mut self, value: Option<ExprId>) -> Result<()> {
        if let Some(value) = value {
            self.expression(value)?;
        }
        Ok(())
    }

    pub(super) fn expression(&mut self, id: ExprId) -> Result<()> {
        if crate::stack::below(self.stack_limit) {
            cold_path();
            return Err(crate::stack::compile_overflow());
        }
        let span = self.ast.span(id);
        let current = self.current();
        match self.ast[id] {
            Expr::BoolOp { values, .. }
            | Expr::JoinedStr { values }
            | Expr::TemplateStr { values } => {
                self.expressions(values)?;
            }
            Expr::NamedExpr { target, value } => {
                self.reject_lazy_expression(span, "named expression")?;
                if self.blocks[current.index()].iter_expression > 0 {
                    return Err(self.error(span, "assignment expression cannot be used in a comprehension iterable expression"));
                }
                if self.table[current]
                    .flags
                    .contains(ScopeFlags::COMPREHENSION)
                {
                    self.walrus_scope(target)?;
                } else if let Expr::Name { id: name, .. } = self.ast[target] {
                    self.table[current].walrus_targets.push(name);
                }
                self.expression(value)?;
                self.expression(target)?;
            }
            Expr::BinOp { left, right, .. } => {
                self.expression(left)?;
                self.expression(right)?;
            }
            Expr::UnaryOp { operand, .. } => self.expression(operand)?,
            Expr::Lambda { args, body } => {
                let args = self.ast[args];
                self.defaults(args)?;
                let name = self.ast.intern("<lambda>");
                self.enter(ScopeKey::Lambda(id), ScopeKind::Function, name, span.lo)?;
                self.parameters(args)?;
                self.expression(body)?;
                self.leave();
            }
            Expr::IfExp { test, body, orelse } => {
                self.expression(test)?;
                self.expression(body)?;
                self.expression(orelse)?;
            }
            Expr::Dict { keys, values } => {
                for i in 0..keys.len() {
                    self.optional_expression(self.ast[keys][i])?;
                }
                self.expressions(values)?;
            }
            Expr::Set { elts } | Expr::List { elts, .. } | Expr::Tuple { elts, .. } => {
                self.expressions(elts)?;
            }
            Expr::ListComp { elt, generators }
            | Expr::SetComp { elt, generators }
            | Expr::GeneratorExp { elt, generators } => {
                self.comprehension(id, generators, elt, None)?;
            }
            Expr::DictComp {
                key,
                value,
                generators,
            } => self.comprehension(id, generators, key, value)?,
            Expr::Await { value } => {
                self.reject_lazy_expression(span, "await expression")?;
                if !self.allows_top_level_await() {
                    if !function_like(self.table[current].kind) {
                        return Err(self.error(span, "'await' outside function"));
                    }
                    if !self.table[current]
                        .flags
                        .intersects(ScopeFlags::COROUTINE | ScopeFlags::COMPREHENSION)
                    {
                        cold_path();
                        return Err(self.error(span, "'await' outside async function"));
                    }
                }
                self.expression(value)?;
                self.table[current].flags |= ScopeFlags::COROUTINE;
            }
            Expr::Yield { value } => {
                self.reject_lazy_expression(span, "yield expression")?;
                self.optional_expression(value)?;
                self.mark_yield(span)?;
            }
            Expr::YieldFrom { value } => {
                self.reject_lazy_expression(span, "yield expression")?;
                self.expression(value)?;
                self.mark_yield(span)?;
            }
            Expr::Compare {
                left, comparators, ..
            } => {
                self.expression(left)?;
                self.expressions(comparators)?;
            }
            Expr::Call {
                func,
                args,
                keywords,
            } => {
                self.expression(func)?;
                self.expressions(args)?;
                self.keywords(keywords)?;
            }
            Expr::FormattedValue {
                value, format_spec, ..
            }
            | Expr::Interpolation {
                value, format_spec, ..
            } => {
                self.expression(value)?;
                self.optional_expression(format_spec)?;
            }
            Expr::Constant { .. } => {}
            Expr::Attribute { value, attr, ctx } => {
                self.check_name(attr, span, ctx)?;
                self.expression(value)?;
            }
            Expr::Subscript { value, slice, .. } => {
                self.expression(value)?;
                self.expression(slice)?;
            }
            Expr::Starred { value, .. } => self.expression(value)?,
            Expr::Name { id: name, ctx } => {
                if !self.blocks[current.index()].unevaluated {
                    self.check_name(name, span, ctx)?;
                    if ctx == ExprContext::Del {
                        self.table[current].unbinds.push(name);
                    }
                    let flag = if ctx == ExprContext::Load {
                        SymbolFlags::USE
                    } else {
                        SymbolFlags::DEF_LOCAL
                    };
                    self.define(name, flag, span)?;
                    if ctx == ExprContext::Load
                        && function_like(self.table[current].kind)
                        && &self.ast[name] == "super"
                    {
                        self.synthetic("__class__", SymbolFlags::USE, span)?;
                    }
                }
            }
            Expr::Slice { lower, upper, step } => {
                self.optional_expression(lower)?;
                self.optional_expression(upper)?;
                self.optional_expression(step)?;
            }
        }
        Ok(())
    }

    /// CPython's `symtable_raise_if_annotation_block`: `what` (`yield expression`, …) is not
    /// allowed in annotation and type scopes.
    fn reject_lazy_expression(&self, span: Span, what: &str) -> Result<()> {
        let current = self.current();
        let message = match self.table[current].kind {
            ScopeKind::Annotation => format!("{what} cannot be used within an annotation"),
            ScopeKind::TypeAlias => format!("{what} cannot be used within a type alias"),
            ScopeKind::TypeParameters => {
                format!("{what} cannot be used within the definition of a generic")
            }
            ScopeKind::TypeVariable => format!(
                "{what} cannot be used within {}",
                self.blocks[current.index()]
                    .scope_info
                    .expect("type-variable scopes record what they evaluate")
            ),
            ScopeKind::Module | ScopeKind::Function | ScopeKind::Class => return Ok(()),
        };
        Err(self.error(span, &message))
    }

    fn mark_yield(&mut self, span: Span) -> Result<()> {
        let current = self.current();
        self.table[current].flags |= ScopeFlags::GENERATOR;
        if self.table[current]
            .flags
            .contains(ScopeFlags::COMPREHENSION)
        {
            let message = match &self.ast[self.table[current].name] {
                "<listcomp>" => "'yield' inside list comprehension",
                "<setcomp>" => "'yield' inside set comprehension",
                "<dictcomp>" => "'yield' inside dict comprehension",
                _ => "'yield' inside generator expression",
            };
            return Err(self.error(span, message));
        }
        // Placement outside functions is a later compiler check, not a symtable check.
        Ok(())
    }

    fn walrus_scope(&mut self, target: ExprId) -> Result<()> {
        let Expr::Name { id: raw_name, .. } = self.ast[target] else {
            unreachable!("walrus target is a name")
        };
        let name = self.mangle(raw_name);
        let span = self.ast.span(target);
        let current = self.current();
        for i in (0..self.stack.len()).rev() {
            let scope = self.stack[i];
            let flags = self.table[scope]
                .lookup(name)
                .map_or(SymbolFlags::empty(), |symbol| symbol.flags);
            if self.table[scope].flags.contains(ScopeFlags::COMPREHENSION) {
                if flags.contains(SymbolFlags::DEF_COMP_ITER | SymbolFlags::DEF_LOCAL) {
                    let message = format!(
                        "assignment expression cannot rebind comprehension iteration variable '{}'",
                        &self.ast[raw_name]
                    );
                    return Err(self.error(span, &message));
                }
                self.table[scope].walrus_targets.push(raw_name);
                continue;
            }
            match self.table[scope].kind {
                ScopeKind::Function => {
                    let directive = if flags.contains(SymbolFlags::DEF_GLOBAL) {
                        SymbolFlags::DEF_GLOBAL
                    } else {
                        SymbolFlags::DEF_NONLOCAL
                    };
                    self.define_at(current, name, directive, span)?;
                    self.blocks[current.index()]
                        .directives
                        .entry(name)
                        .or_insert(span);
                    self.define_at(scope, name, SymbolFlags::DEF_LOCAL, span)?;
                    self.table[scope].walrus_targets.push(raw_name);
                    return Ok(());
                }
                ScopeKind::Module => {
                    self.define_at(current, name, SymbolFlags::DEF_GLOBAL, span)?;
                    self.blocks[current.index()]
                        .directives
                        .entry(name)
                        .or_insert(span);
                    self.define_at(ScopeId::MODULE, name, SymbolFlags::DEF_GLOBAL, span)?;
                    self.table[ScopeId::MODULE].walrus_targets.push(raw_name);
                    return Ok(());
                }
                ScopeKind::Class => {
                    return Err(self.error(span, "assignment expression within a comprehension cannot be used in a class body"));
                }
                ScopeKind::TypeParameters => {
                    return Err(self.error(span, "assignment expression within a comprehension cannot be used within the definition of a generic"));
                }
                ScopeKind::TypeAlias => {
                    return Err(self.error(span, "assignment expression within a comprehension cannot be used in a type alias"));
                }
                ScopeKind::TypeVariable => {
                    return Err(self.error(span, "assignment expression within a comprehension cannot be used in a TypeVar bound"));
                }
                ScopeKind::Annotation => {}
            }
        }
        unreachable!("scope stack contains a module")
    }

    fn comprehension(
        &mut self,
        id: ExprId,
        generators: List<Comprehension>,
        elt: ExprId,
        value: Option<ExprId>,
    ) -> Result<()> {
        let span = self.ast.span(id);
        let parent = self.current();
        let first = self.ast[generators][0];
        self.blocks[parent.index()].iter_expression += 1;
        self.expression(first.iter)?;
        self.blocks[parent.index()].iter_expression -= 1;
        let name = self.ast.intern(match self.ast[id] {
            Expr::ListComp { .. } => "<listcomp>",
            Expr::SetComp { .. } => "<setcomp>",
            Expr::DictComp { .. } => "<dictcomp>",
            _ => "<genexpr>",
        });
        let generator = matches!(self.ast[id], Expr::GeneratorExp { .. });
        let scope = self.enter(
            ScopeKey::Comprehension(id),
            ScopeKind::Function,
            name,
            span.lo,
        )?;
        self.table[scope].flags |= ScopeFlags::COMPREHENSION;
        if first.is_async {
            self.table[scope].flags |= ScopeFlags::COROUTINE;
        }
        self.synthetic(".0", SymbolFlags::DEF_PARAM, span)?;
        self.blocks[scope.index()].iter_target = true;
        self.expression(first.target)?;
        self.blocks[scope.index()].iter_target = false;
        self.expressions(first.ifs)?;
        for i in 1..generators.len() {
            let clause = self.ast[generators][i];
            self.blocks[scope.index()].iter_target = true;
            self.expression(clause.target)?;
            self.blocks[scope.index()].iter_target = false;
            self.blocks[scope.index()].iter_expression += 1;
            self.expression(clause.iter)?;
            self.blocks[scope.index()].iter_expression -= 1;
            self.expressions(clause.ifs)?;
            if clause.is_async {
                self.table[scope].flags |= ScopeFlags::COROUTINE;
            }
        }
        self.optional_expression(value)?;
        self.expression(elt)?;
        if generator {
            self.table[scope].flags |= ScopeFlags::GENERATOR;
        }
        let asynchronous = self.table[scope].flags.contains(ScopeFlags::COROUTINE) && !generator;
        self.leave();
        if asynchronous {
            if !self.table[parent]
                .flags
                .intersects(ScopeFlags::COROUTINE | ScopeFlags::COMPREHENSION)
                && !self.allows_top_level_await()
            {
                return Err(self.error(
                    span,
                    "asynchronous comprehension outside of an asynchronous function",
                ));
            }
            self.table[parent].flags |= ScopeFlags::COROUTINE;
        }
        Ok(())
    }

    pub(super) fn pattern(&mut self, id: PatternId) -> Result<()> {
        let span = self.ast.span(id);
        match self.ast[id] {
            Pattern::MatchValue { value } => self.expression(value)?,
            Pattern::MatchSingleton { .. } => {}
            Pattern::MatchSequence { patterns } | Pattern::MatchOr { patterns } => {
                self.patterns(patterns)?;
            }
            Pattern::MatchMapping {
                keys,
                patterns,
                rest,
            } => {
                self.expressions(keys)?;
                self.patterns(patterns)?;
                if let Some(name) = rest {
                    self.define(name, SymbolFlags::DEF_LOCAL, span)?;
                }
            }
            Pattern::MatchClass {
                cls,
                patterns,
                kwd_attrs,
                kwd_patterns,
            } => {
                self.expression(cls)?;
                self.patterns(patterns)?;
                for i in 0..kwd_attrs.len() {
                    self.check_name(
                        self.ast[kwd_attrs][i],
                        self.ast.span(self.ast[kwd_patterns][i]),
                        ExprContext::Store,
                    )?;
                }
                self.patterns(kwd_patterns)?;
            }
            Pattern::MatchStar { name } => {
                if let Some(name) = name {
                    self.define(name, SymbolFlags::DEF_LOCAL, span)?;
                }
            }
            Pattern::MatchAs { pattern, name } => {
                if let Some(pattern) = pattern {
                    self.pattern(pattern)?;
                }
                if let Some(name) = name {
                    self.define(name, SymbolFlags::DEF_LOCAL, span)?;
                }
            }
        }
        Ok(())
    }

    fn patterns(&mut self, patterns: List<PatternId>) -> Result<()> {
        for i in 0..patterns.len() {
            self.pattern(self.ast[patterns][i])?;
        }
        Ok(())
    }
}

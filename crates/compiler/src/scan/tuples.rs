use std::borrow::Cow;

use fast_hash::FastMap;
use frontend::ast::{
    ArgumentsId, Ast, Constant, Expr, ExprContext, ExprId, Keyword, List, Name, Pattern,
    PatternId, Stmt, StmtId, UnaryOp,
};
use frontend::scope::{Scope, SymbolFlags, SymbolScope};

use crate::names::mangle;

const MAX_ARITY: u32 = 8;

/// The signed integer literal used as a tuple component index.
pub(crate) fn index(ast: &Ast, expr: ExprId) -> Option<i32> {
    let (sign, expr) = match ast[expr] {
        Expr::UnaryOp { op: UnaryOp::USub, operand } => (-1, operand),
        _ => (1, expr),
    };
    let Expr::Constant { value, .. } = ast[expr] else {
        return None;
    };
    let Constant::Int(value) = ast.constant(value) else {
        return None;
    };
    Some(sign * i32::try_from(value.to_u64()?).ok()?)
}

/// Symbol-table slots and arities with no uses beyond tuple construction and component reads.
pub(crate) fn virtual_tuples(
    ast: &Ast,
    scope: &Scope,
    private: Option<&str>,
    body: List<StmtId>,
    stack_limit: usize,
    mut eligible: impl FnMut(Name) -> bool,
) -> Vec<(u32, u32)> {
    let mut scan = Scan {
        ast,
        private,
        stack_limit,
        complete: true,
        shapes: FastMap::default(),
    };
    for symbol in scope.symbols() {
        if let Some(slot) = symbol.slot
            && symbol.scope == SymbolScope::Local
            && !symbol.flags.intersects(
                SymbolFlags::DEF_PARAM | SymbolFlags::DEF_IMPORT | SymbolFlags::DEF_ANNOT
                    | SymbolFlags::DEF_COMP_CELL,
            )
            && eligible(symbol.name)
        {
            scan.shapes.insert(symbol.name, Shape { slot, ..Shape::default() });
        }
    }
    if scan.shapes.is_empty() {
        return Vec::new();
    }
    for &name in &scope.walrus_targets {
        scan.reject(name);
    }
    scan.body(body);
    if !scan.complete {
        return Vec::new();
    }
    let mut tuples: Vec<_> = scan.shapes.into_values().filter_map(|shape| {
        let len = shape.binding?;
        (len >= shape.minimum && shape.unpack.is_none_or(|unpack| len == unpack))
            .then_some((shape.slot, len))
    }).collect();
    tuples.sort_unstable();
    tuples
}

#[derive(Default)]
struct Shape {
    slot: u32,
    binding: Option<u32>,
    minimum: u32,
    unpack: Option<u32>,
}

struct Scan<'a> {
    ast: &'a Ast,
    private: Option<&'a str>,
    stack_limit: usize,
    complete: bool,
    shapes: FastMap<Name, Shape>,
}

impl Scan<'_> {
    fn name(&self, name: Name) -> Option<Name> {
        match mangle(self.private, &self.ast[name]) {
            Cow::Borrowed(_) => Some(name),
            Cow::Owned(text) => self.ast.lookup_name(&text),
        }
    }

    fn reject(&mut self, name: Name) {
        if let Some(name) = self.name(name) {
            self.shapes.remove(&name);
        }
    }

    fn shape(&mut self, name: Name) -> Option<&mut Shape> {
        let name = self.name(name)?;
        self.shapes.get_mut(&name)
    }

    fn descend(&mut self) -> bool {
        if self.complete && frontend::stack::below(self.stack_limit) {
            self.complete = false;
        }
        self.complete && !self.shapes.is_empty()
    }

    fn body(&mut self, body: List<StmtId>) {
        for &stmt in &self.ast[body] {
            if !self.descend() {
                break;
            }
            self.stmt(stmt);
        }
    }

    fn exprs(&mut self, exprs: List<ExprId>) {
        for &expr in &self.ast[exprs] {
            self.expr(expr);
        }
    }

    fn optional(&mut self, expr: Option<ExprId>) {
        if let Some(expr) = expr {
            self.expr(expr);
        }
    }

    fn keywords(&mut self, keywords: List<Keyword>) {
        for keyword in &self.ast[keywords] {
            self.expr(keyword.value);
        }
    }

    fn defaults(&mut self, args: ArgumentsId) {
        let args = self.ast[args];
        self.exprs(args.defaults);
        for &expr in &self.ast[args.kw_defaults] {
            self.optional(expr);
        }
    }

    fn unstarred_len(&self, elts: List<ExprId>) -> Option<u32> {
        let len = elts.len();
        ((1..=MAX_ARITY as usize).contains(&len)
            && !self.ast[elts].iter().any(|&elt| matches!(self.ast[elt], Expr::Starred { .. })))
            .then_some(len as u32)
    }

    fn assign(&mut self, targets: List<ExprId>, value: ExprId) {
        let ast = self.ast;
        if let [target] = ast[targets] {
            if let Expr::Name { id, .. } = ast[target]
                && let Expr::Tuple { elts, .. } = ast[value]
                && let Some(len) = self.unstarred_len(elts)
            {
                if let Some(shape) = self.shape(id)
                    && shape.binding.replace(len).is_some_and(|other| other != len)
                {
                    self.reject(id);
                }
                self.exprs(elts);
                return;
            }
            if let Expr::Name { id, .. } = ast[value]
                && let Expr::Tuple { elts, .. } | Expr::List { elts, .. } = ast[target]
                && let Some(len) = self.unstarred_len(elts)
            {
                if let Some(shape) = self.shape(id)
                    && shape.unpack.replace(len).is_some_and(|other| other != len)
                {
                    self.reject(id);
                }
                self.exprs(elts);
                return;
            }
        }
        self.expr(value);
        self.exprs(targets);
    }

    fn stmt(&mut self, stmt: StmtId) {
        match self.ast[stmt] {
            Stmt::FunctionDef { name, args, decorator_list, .. }
            | Stmt::AsyncFunctionDef { name, args, decorator_list, .. } => {
                self.reject(name);
                self.exprs(decorator_list);
                self.defaults(args);
            }
            Stmt::ClassDef { name, bases, keywords, decorator_list, type_params, .. } => {
                self.reject(name);
                self.exprs(decorator_list);
                if type_params.is_empty() {
                    self.exprs(bases);
                    self.keywords(keywords);
                }
            }
            Stmt::Assign { targets, value } => self.assign(targets, value),
            Stmt::Delete { targets } => self.exprs(targets),
            Stmt::AugAssign { target, value, .. } => {
                self.expr(target);
                self.expr(value);
            }
            Stmt::AnnAssign { target, value, .. } => {
                self.expr(target);
                self.optional(value);
            }
            Stmt::TypeAlias { name, .. } => self.expr(name),
            Stmt::For { target, iter, body, orelse }
            | Stmt::AsyncFor { target, iter, body, orelse } => {
                self.expr(target);
                self.expr(iter);
                self.body(body);
                self.body(orelse);
            }
            Stmt::If { test, body, orelse } | Stmt::While { test, body, orelse } => {
                self.expr(test);
                self.body(body);
                self.body(orelse);
            }
            Stmt::With { items, body } | Stmt::AsyncWith { items, body } => {
                for item in &self.ast[items] {
                    self.expr(item.context_expr);
                    self.optional(item.optional_vars);
                }
                self.body(body);
            }
            Stmt::Try { body, handlers, orelse, finalbody }
            | Stmt::TryStar { body, handlers, orelse, finalbody } => {
                self.body(body);
                for handler in &self.ast[handlers] {
                    self.optional(handler.type_);
                    if let Some(name) = handler.name { self.reject(name); }
                    self.body(handler.body);
                }
                self.body(orelse);
                self.body(finalbody);
            }
            Stmt::Match { subject, cases } => {
                self.expr(subject);
                for case in &self.ast[cases] {
                    self.pattern(case.pattern);
                    self.optional(case.guard);
                    self.body(case.body);
                }
            }
            Stmt::Assert { test, msg } => {
                self.expr(test);
                self.optional(msg);
            }
            Stmt::Raise { exc, cause } => {
                self.optional(exc);
                self.optional(cause);
            }
            Stmt::Return { value } => self.optional(value),
            Stmt::Expr { value } => self.expr(value),
            Stmt::Import { .. } | Stmt::ImportFrom { .. } | Stmt::Global { .. }
            | Stmt::Nonlocal { .. } | Stmt::Pass | Stmt::Break | Stmt::Continue => {}
        }
    }

    fn expr(&mut self, expr: ExprId) {
        if !self.descend() {
            return;
        }
        let ast = self.ast;
        match ast[expr] {
            Expr::Name { id, .. } => self.reject(id),
            Expr::Subscript { value, slice, ctx } => {
                if ctx == ExprContext::Load
                    && let Expr::Name { id, .. } = ast[value]
                    && let Some(k) = index(ast, slice)
                    && (-(MAX_ARITY as i32)..MAX_ARITY as i32).contains(&k)
                {
                    if let Some(shape) = self.shape(id) {
                        shape.minimum = shape.minimum.max(if k < 0 { (-k) as u32 } else { k as u32 + 1 });
                    }
                } else {
                    self.expr(value);
                    self.expr(slice);
                }
            }
            Expr::Constant { .. } => {}
            Expr::List { elts, .. } | Expr::Tuple { elts, .. } | Expr::Set { elts }
            | Expr::BoolOp { values: elts, .. } | Expr::JoinedStr { values: elts }
            | Expr::TemplateStr { values: elts } => self.exprs(elts),
            Expr::UnaryOp { operand: value, .. } | Expr::Attribute { value, .. }
            | Expr::Starred { value, .. } | Expr::Await { value } | Expr::YieldFrom { value } => self.expr(value),
            Expr::NamedExpr { target: left, value: right } | Expr::BinOp { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::IfExp { test, body, orelse } => {
                self.expr(test);
                self.expr(body);
                self.expr(orelse);
            }
            Expr::Dict { keys, values } => {
                for &key in &ast[keys] { self.optional(key); }
                self.exprs(values);
            }
            Expr::Compare { left, comparators, .. } => {
                self.expr(left);
                self.exprs(comparators);
            }
            Expr::Call { func, args, keywords } => {
                self.expr(func);
                self.exprs(args);
                self.keywords(keywords);
            }
            Expr::FormattedValue { value, format_spec, .. } | Expr::Interpolation { value, format_spec, .. } => {
                self.expr(value);
                self.optional(format_spec);
            }
            Expr::Slice { lower, upper, step } => {
                self.optional(lower);
                self.optional(upper);
                self.optional(step);
            }
            Expr::Yield { value } => self.optional(value),
            Expr::Lambda { args, .. } => self.defaults(args),
            Expr::ListComp { generators, .. } | Expr::SetComp { generators, .. }
            | Expr::DictComp { generators, .. } | Expr::GeneratorExp { generators, .. } => {
                self.expr(ast[generators][0].iter);
            }
        }
    }

    fn pattern(&mut self, pattern: PatternId) {
        if !self.descend() {
            return;
        }
        let (patterns, keywords, name) = match self.ast[pattern] {
            Pattern::MatchValue { value } => return self.expr(value),
            Pattern::MatchSingleton { .. } => return,
            Pattern::MatchSequence { patterns } | Pattern::MatchOr { patterns } => (patterns, List::EMPTY, None),
            Pattern::MatchMapping { keys, patterns, rest } => {
                self.exprs(keys);
                (patterns, List::EMPTY, rest)
            }
            Pattern::MatchClass { cls, patterns, kwd_patterns, .. } => {
                self.expr(cls);
                (patterns, kwd_patterns, None)
            }
            Pattern::MatchStar { name } => (List::EMPTY, List::EMPTY, name),
            Pattern::MatchAs { pattern, name } => {
                if let Some(pattern) = pattern { self.pattern(pattern); }
                (List::EMPTY, List::EMPTY, name)
            }
        };
        for &child in self.ast[patterns].iter().chain(&self.ast[keywords]) {
            self.pattern(child);
        }
        if let Some(name) = name { self.reject(name); }
    }
}

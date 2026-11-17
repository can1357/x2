//! Facts about a unit's code that emission needs before it reaches the code that causes them.
//!
//! - Names a statement can unbind (`del x`, `except … as x`) keep their slots out of the
//!   stable set, so loop headers and handlers never assume them bound.
//! - Names a walrus assigns make `pin` copy their slot instead of reading it in place.
//!
//! The scan covers the unit's own code: nested `def`, `class` and `lambda` bodies are
//! skipped (their decorators, defaults and bases run in this unit), comprehensions are
//! included because a walrus inside one binds this unit's name.

use frontend::ast::{
    ArgumentsId, Ast, Comprehension, Expr, ExprId, Keyword, List, Mod, Name, Stmt, StmtId,
};
use frontend::scope::ScopeKey;

/// Names of one unit that statements unbind or a walrus assigns, unmangled.
#[derive(Debug, Default)]
pub struct Facts {
    /// Targets of `del` and `except … as`.
    pub unbound: Vec<Name>,
    /// Targets of `:=`.
    pub walrus: Vec<Name>,
    /// Whether an expression nested past the native-stack limit cut the scan short.
    pub overflow: bool,
}

/// The facts of the unit compiled for `key`.
pub fn facts(ast: &Ast, key: ScopeKey) -> Facts {
    let mut scan = Scan {
        ast,
        facts: Facts::default(),
        stack_limit: frontend::stack::limit(),
    };
    match key {
        ScopeKey::Module => match ast.root() {
            Mod::Module { body } | Mod::Interactive { body } => scan.stmts(body),
            Mod::Expression { body } => scan.expr(body),
            Mod::FunctionType { .. } => {}
        },
        ScopeKey::Function(stmt) | ScopeKey::Class(stmt) => match ast[stmt] {
            Stmt::FunctionDef { body, .. }
            | Stmt::AsyncFunctionDef { body, .. }
            | Stmt::ClassDef { body, .. } => {
                scan.stmts(body);
            }
            _ => {}
        },
        ScopeKey::Lambda(lambda) => {
            if let Expr::Lambda { body, .. } = ast[lambda] {
                scan.expr(body);
            }
        }
        ScopeKey::Comprehension(comprehension) => scan.expr(comprehension),
        ScopeKey::TypeParams(_)
        | ScopeKey::TypeAlias(_)
        | ScopeKey::ModuleAnnotations
        | ScopeKey::Annotations(_)
        | ScopeKey::TypeParamBound { .. }
        | ScopeKey::TypeParamDefault { .. } => {}
    }
    scan.facts
}

struct Scan<'a> {
    ast: &'a Ast,
    facts: Facts,
    /// The native-stack address nested expressions may not pass.
    stack_limit: usize,
}

impl Scan<'_> {
    fn stmts(&mut self, list: List<StmtId>) {
        let ast = self.ast;
        for &stmt in &ast[list] {
            self.stmt(stmt);
        }
    }

    fn exprs(&mut self, list: List<ExprId>) {
        let ast = self.ast;
        for &expr in &ast[list] {
            self.expr(expr);
        }
    }

    fn optional(&mut self, expr: Option<ExprId>) {
        if let Some(expr) = expr {
            self.expr(expr);
        }
    }

    fn keywords(&mut self, list: List<Keyword>) {
        let ast = self.ast;
        for keyword in &ast[list] {
            self.expr(keyword.value);
        }
    }

    /// Defaults are evaluated where the function is defined.
    fn defaults(&mut self, args: ArgumentsId) {
        let ast = self.ast;
        let args = ast[args];
        self.exprs(args.defaults);
        for &default in &ast[args.kw_defaults] {
            self.optional(default);
        }
    }

    fn comprehensions(&mut self, list: List<Comprehension>) {
        let ast = self.ast;
        for generator in &ast[list] {
            self.expr(generator.target);
            self.expr(generator.iter);
            self.exprs(generator.ifs);
        }
    }

    fn deleted(&mut self, target: ExprId) {
        let ast = self.ast;
        match ast[target] {
            Expr::Name { id, .. } => self.facts.unbound.push(id),
            Expr::Tuple { elts, .. } | Expr::List { elts, .. } => {
                for &element in &ast[elts] {
                    self.deleted(element);
                }
            }
            _ => self.expr(target),
        }
    }

    fn stmt(&mut self, stmt: StmtId) {
        let ast = self.ast;
        match ast[stmt] {
            Stmt::FunctionDef {
                args,
                decorator_list,
                ..
            }
            | Stmt::AsyncFunctionDef {
                args,
                decorator_list,
                ..
            } => {
                self.exprs(decorator_list);
                self.defaults(args);
            }
            Stmt::ClassDef {
                bases,
                keywords,
                decorator_list,
                ..
            } => {
                self.exprs(decorator_list);
                self.exprs(bases);
                self.keywords(keywords);
            }
            Stmt::Return { value } => self.optional(value),
            Stmt::Delete { targets } => {
                for &target in &ast[targets] {
                    self.deleted(target);
                }
            }
            Stmt::Assign { targets, value } => {
                self.exprs(targets);
                self.expr(value);
            }
            Stmt::AugAssign { target, value, .. } => {
                self.expr(target);
                self.expr(value);
            }
            Stmt::AnnAssign { target, value, .. } => {
                self.expr(target);
                self.optional(value);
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
                self.expr(target);
                self.expr(iter);
                self.stmts(body);
                self.stmts(orelse);
            }
            Stmt::While { test, body, orelse } | Stmt::If { test, body, orelse } => {
                self.expr(test);
                self.stmts(body);
                self.stmts(orelse);
            }
            Stmt::With { items, body } | Stmt::AsyncWith { items, body } => {
                for item in &ast[items] {
                    self.expr(item.context_expr);
                    self.optional(item.optional_vars);
                }
                self.stmts(body);
            }
            Stmt::Match { subject, cases } => {
                self.expr(subject);
                for case in &ast[cases] {
                    self.optional(case.guard);
                    self.stmts(case.body);
                }
            }
            Stmt::Raise { exc, cause } => {
                self.optional(exc);
                self.optional(cause);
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
                self.stmts(body);
                for handler in &ast[handlers] {
                    self.optional(handler.type_);
                    if let Some(name) = handler.name {
                        self.facts.unbound.push(name);
                    }
                    self.stmts(handler.body);
                }
                self.stmts(orelse);
                self.stmts(finalbody);
            }
            Stmt::Assert { test, msg } => {
                self.expr(test);
                self.optional(msg);
            }
            Stmt::Expr { value } => self.expr(value),
            Stmt::TypeAlias { .. }
            | Stmt::Import { .. }
            | Stmt::ImportFrom { .. }
            | Stmt::Global { .. }
            | Stmt::Nonlocal { .. }
            | Stmt::Pass
            | Stmt::Break
            | Stmt::Continue => {}
        }
    }

    fn expr(&mut self, expr: ExprId) {
        if frontend::stack::below(self.stack_limit) {
            self.facts.overflow = true;
            return;
        }
        let ast = self.ast;
        match ast[expr] {
            Expr::NamedExpr { target, value } => {
                if let Expr::Name { id, .. } = ast[target] {
                    self.facts.walrus.push(id);
                }
                self.expr(value);
            }
            Expr::BoolOp { values: elts, .. }
            | Expr::Set { elts }
            | Expr::JoinedStr { values: elts }
            | Expr::TemplateStr { values: elts }
            | Expr::List { elts, .. }
            | Expr::Tuple { elts, .. } => self.exprs(elts),
            Expr::BinOp { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::UnaryOp { operand: value, .. }
            | Expr::Await { value }
            | Expr::YieldFrom { value }
            | Expr::Attribute { value, .. }
            | Expr::Starred { value, .. } => self.expr(value),
            Expr::Lambda { args, .. } => self.defaults(args),
            Expr::IfExp { test, body, orelse } => {
                self.expr(test);
                self.expr(body);
                self.expr(orelse);
            }
            Expr::Dict { keys, values } => {
                for &key in &ast[keys] {
                    self.optional(key);
                }
                self.exprs(values);
            }
            Expr::ListComp { elt, generators }
            | Expr::SetComp { elt, generators }
            | Expr::GeneratorExp { elt, generators } => {
                self.expr(elt);
                self.comprehensions(generators);
            }
            Expr::DictComp {
                key,
                value,
                generators,
            } => {
                self.expr(key);
                self.optional(value);
                self.comprehensions(generators);
            }
            Expr::Yield { value } => self.optional(value),
            Expr::Compare {
                left, comparators, ..
            } => {
                self.expr(left);
                self.exprs(comparators);
            }
            Expr::Call {
                func,
                args,
                keywords,
            } => {
                self.expr(func);
                self.exprs(args);
                self.keywords(keywords);
            }
            Expr::FormattedValue {
                value, format_spec, ..
            }
            | Expr::Interpolation {
                value, format_spec, ..
            } => {
                self.expr(value);
                self.optional(format_spec);
            }
            Expr::Subscript { value, slice, .. } => {
                self.expr(value);
                self.expr(slice);
            }
            Expr::Slice { lower, upper, step } => {
                self.optional(lower);
                self.optional(upper);
                self.optional(step);
            }
            Expr::Constant { .. } | Expr::Name { .. } => {}
        }
    }
}

/// The annotated assignments of a module or class body whose target is a simple name, in
/// source (pre-order) order: their positions are the indices `__conditional_annotations__`
/// records and the scope's `__annotate__` tests. Nested `def`/`class` bodies are skipped.
pub fn annotations(ast: &Ast, body: List<StmtId>) -> Vec<StmtId> {
    let mut found = Vec::new();
    collect_annotations(ast, body, &mut found);
    found
}

fn collect_annotations(ast: &Ast, body: List<StmtId>, found: &mut Vec<StmtId>) {
    for &stmt in &ast[body] {
        match ast[stmt] {
            Stmt::AnnAssign { simple: true, .. } => found.push(stmt),
            Stmt::For { body, orelse, .. }
            | Stmt::AsyncFor { body, orelse, .. }
            | Stmt::While { body, orelse, .. }
            | Stmt::If { body, orelse, .. } => {
                collect_annotations(ast, body, found);
                collect_annotations(ast, orelse, found);
            }
            Stmt::With { body, .. } | Stmt::AsyncWith { body, .. } => {
                collect_annotations(ast, body, found);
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
                collect_annotations(ast, body, found);
                for handler in &ast[handlers] {
                    collect_annotations(ast, handler.body, found);
                }
                collect_annotations(ast, orelse, found);
                collect_annotations(ast, finalbody, found);
            }
            Stmt::Match { cases, .. } => {
                for case in &ast[cases] {
                    collect_annotations(ast, case.body, found);
                }
            }
            _ => {}
        }
    }
}

//! The `SyntaxWarning`s CPython 3.15 issues while compiling.
//!
//! They are PEP 765's control flow in `finally` (`Python/ast_preprocess.c`) and the literal
//! checks of `Python/codegen.c` (`is` with a literal, an always-true `assert`, calling or
//! subscripting a literal).
//!
//! CPython runs these on its preprocessed AST, which in 3.15 folds only `__debug__` (and
//! `'%s' % (…)` into an f-string, which these checks do not model); every other operand is
//! seen as written.

use frontend::CompileWarning;
use frontend::ast::{Ast, CmpOp, Constant, Expr, ExprContext, ExprId, List, Mod, Stmt, StmtId};

/// PEP 765's warnings for `return`, `break` and `continue` that leave a `finally` block.
///
/// They come in source order; CPython issues them before building the symbol table.
pub fn preprocess_warnings(ast: &Ast) -> Vec<CompileWarning> {
    let mut walk = FinallyWalk {
        ast,
        contexts: Vec::new(),
        warnings: Vec::new(),
    };
    if let Mod::Module { body } | Mod::Interactive { body } = ast.root() {
        walk.body(body);
    }
    walk.warnings
}

/// The innermost construct that decides whether a jump leaves a `finally` block.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Context {
    Finally,
    Function,
    Loop,
}

struct FinallyWalk<'a> {
    ast: &'a Ast,
    contexts: Vec<Context>,
    warnings: Vec<CompileWarning>,
}

impl FinallyWalk<'_> {
    fn body(&mut self, body: List<StmtId>) {
        let ast = self.ast;
        for &statement in &ast[body] {
            self.statement(statement);
        }
    }

    fn within(&mut self, context: Context, body: List<StmtId>) {
        self.contexts.push(context);
        self.body(body);
        self.contexts.pop();
    }

    fn statement(&mut self, id: StmtId) {
        let ast = self.ast;
        match ast[id] {
            Stmt::FunctionDef { body, .. } | Stmt::AsyncFunctionDef { body, .. } => {
                self.within(Context::Function, body);
            }
            Stmt::ClassDef { body, .. } => self.body(body),
            Stmt::For { body, orelse, .. }
            | Stmt::AsyncFor { body, orelse, .. }
            | Stmt::While { body, orelse, .. } => {
                self.within(Context::Loop, body);
                self.body(orelse);
            }
            Stmt::If { body, orelse, .. } => {
                self.body(body);
                self.body(orelse);
            }
            Stmt::With { body, .. } | Stmt::AsyncWith { body, .. } => self.body(body),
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
                self.body(body);
                for handler in &ast[handlers] {
                    self.body(handler.body);
                }
                self.body(orelse);
                self.within(Context::Finally, finalbody);
            }
            Stmt::Match { cases, .. } => {
                for case in &ast[cases] {
                    self.body(case.body);
                }
            }
            Stmt::Return { .. } => self.jump(id, "return"),
            Stmt::Break => self.jump(id, "break"),
            Stmt::Continue => self.jump(id, "continue"),
            _ => {}
        }
    }

    /// CPython looks only at the innermost context: a jump directly inside `finally`.
    fn jump(&mut self, id: StmtId, keyword: &str) {
        if self.contexts.last() == Some(&Context::Finally) {
            let span = self.ast.span(id);
            let line = self.ast.line(span.lo);
            self.warnings.push(CompileWarning::new(
                format!("'{keyword}' in a 'finally' block"),
                line,
                span,
                false,
            ));
        }
    }
}

/// The constant an operand is at code generation: a literal, or `__debug__`.
fn constant(ast: &Ast, id: ExprId) -> Option<Constant<'_>> {
    match ast[id] {
        Expr::Constant { value, .. } => Some(ast.constant(value)),
        Expr::Name {
            id: name,
            ctx: ExprContext::Load,
        } if &ast[name] == "__debug__" => Some(Constant::Bool(true)),
        _ => None,
    }
}

/// The type name of a constant (`tp_name`).
const fn constant_type(value: &Constant<'_>) -> &'static str {
    match value {
        Constant::None => "NoneType",
        Constant::Bool(_) => "bool",
        Constant::Ellipsis => "ellipsis",
        Constant::Int(_) => "int",
        Constant::Float(_) => "float",
        Constant::Complex(_) => "complex",
        Constant::Str(_) => "str",
        Constant::Bytes(_) => "bytes",
    }
}

/// CPython's `infer_type`: the type an expression certainly has, by its form.
fn infer_type(ast: &Ast, id: ExprId) -> Option<&'static str> {
    if let Some(value) = constant(ast, id) {
        return Some(constant_type(&value));
    }
    Some(match ast[id] {
        Expr::Tuple { .. } => "tuple",
        Expr::List { .. } | Expr::ListComp { .. } => "list",
        Expr::Dict { .. } | Expr::DictComp { .. } => "dict",
        Expr::Set { .. } | Expr::SetComp { .. } => "set",
        Expr::GeneratorExp { .. } => "generator",
        Expr::Lambda { .. } => "function",
        Expr::TemplateStr { .. } | Expr::Interpolation { .. } => "string.templatelib.Template",
        Expr::JoinedStr { .. } | Expr::FormattedValue { .. } => "str",
        _ => return None,
    })
}

/// `check_is_arg`: false for a literal other than `None`, `True`, `False` and `...`, and for
/// a tuple of literals.
fn is_arg(ast: &Ast, id: ExprId) -> bool {
    if let Expr::Tuple { elts, .. } = ast[id] {
        return !ast[elts]
            .iter()
            .all(|&elt| matches!(ast[elt], Expr::Constant { .. }));
    }
    match constant(ast, id) {
        None => true,
        Some(value) => matches!(
            value,
            Constant::None | Constant::Bool(_) | Constant::Ellipsis
        ),
    }
}

/// `codegen_check_compare`: the warning for the first `is`/`is not` of comparison `id`
/// with a literal operand.
pub fn compare(ast: &Ast, id: ExprId) -> Option<String> {
    let Expr::Compare {
        left,
        ops,
        comparators,
    } = ast[id]
    else {
        return None;
    };
    let mut left_ok = is_arg(ast, left);
    let mut left_expr = left;
    for (&op, &right) in ast[ops].iter().zip(&ast[comparators]) {
        let right_ok = is_arg(ast, right);
        if matches!(op, CmpOp::Is | CmpOp::IsNot) && !(left_ok && right_ok) {
            let literal = if left_ok { right } else { left_expr };
            let name = infer_type(ast, literal).unwrap_or("object");
            return Some(if op == CmpOp::Is {
                format!("\"is\" with '{name}' literal. Did you mean \"==\"?")
            } else {
                format!("\"is not\" with '{name}' literal. Did you mean \"!=\"?")
            });
        }
        left_ok = right_ok;
        left_expr = right;
    }
    None
}

/// `codegen_assert`: an `assert` of a non-empty tuple always passes.
pub fn assertion(ast: &Ast, test: ExprId) -> Option<&'static str> {
    match ast[test] {
        Expr::Tuple { elts, .. } if !elts.is_empty() => {
            Some("assertion is always true, perhaps remove parentheses?")
        }
        _ => None,
    }
}

/// `check_caller`: calling a literal or display.
pub fn caller(ast: &Ast, func: ExprId) -> Option<String> {
    let callable = constant(ast, func).is_none()
        && !matches!(
            ast[func],
            Expr::Tuple { .. }
                | Expr::List { .. }
                | Expr::ListComp { .. }
                | Expr::Dict { .. }
                | Expr::DictComp { .. }
                | Expr::Set { .. }
                | Expr::SetComp { .. }
                | Expr::GeneratorExp { .. }
                | Expr::JoinedStr { .. }
                | Expr::TemplateStr { .. }
                | Expr::FormattedValue { .. }
                | Expr::Interpolation { .. }
        );
    if callable {
        return None;
    }
    let name = infer_type(ast, func)?;
    Some(format!(
        "'{name}' object is not callable; perhaps you missed a comma?"
    ))
}

/// `check_subscripter`: subscripting a literal or display that has no `__getitem__`.
pub fn subscripter(ast: &Ast, value: ExprId) -> Option<String> {
    let unsubscriptable = match constant(ast, value) {
        Some(constant) => matches!(
            constant,
            Constant::None
                | Constant::Ellipsis
                | Constant::Bool(_)
                | Constant::Int(_)
                | Constant::Float(_)
                | Constant::Complex(_)
        ),
        None => matches!(
            ast[value],
            Expr::Set { .. }
                | Expr::SetComp { .. }
                | Expr::GeneratorExp { .. }
                | Expr::TemplateStr { .. }
                | Expr::Interpolation { .. }
                | Expr::Lambda { .. }
        ),
    };
    if !unsubscriptable {
        return None;
    }
    let name = infer_type(ast, value)?;
    Some(format!(
        "'{name}' object is not subscriptable; perhaps you missed a comma?"
    ))
}

/// `check_index`: a sequence literal indexed by a literal that is not an integer.
pub fn index(ast: &Ast, value: ExprId, slice: ExprId) -> Option<String> {
    let index_type = infer_type(ast, slice)?;
    if matches!(index_type, "int" | "bool") {
        return None;
    }
    let sequence = match constant(ast, value) {
        Some(constant) => matches!(constant, Constant::Str(_) | Constant::Bytes(_)),
        None => matches!(
            ast[value],
            Expr::Tuple { .. }
                | Expr::List { .. }
                | Expr::ListComp { .. }
                | Expr::JoinedStr { .. }
                | Expr::FormattedValue { .. }
        ),
    };
    if !sequence {
        return None;
    }
    let name = infer_type(ast, value)?;
    Some(format!(
        "{name} indices must be integers or slices, not {index_type}; perhaps you missed a comma?"
    ))
}

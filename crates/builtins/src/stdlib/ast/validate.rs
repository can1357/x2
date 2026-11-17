//! Structural invariants from CPython's `PyAST_Validate`.

use super::*;
use frontend::ast::*;

/// A validation traversal that reports errors through the originating runtime.
pub(super) struct Validator<'a> {
    pub(super) rt: &'a mut Rt,
    pub(super) ast: &'a Ast,
}

/// An arena child whose required expression context can be checked recursively.
pub(super) trait Validate: Copy {
    fn validate(self, cx: &mut Validator<'_>, context: ExprContext) -> PyResult<()>;
}

/// Checks the root and every reachable node before code generation.
pub(super) fn validate(rt: &mut Rt, ast: &Ast) -> PyResult<()> {
    ast.root()
        .validate(&mut Validator { rt, ast }, ExprContext::Load)
}

impl<T: ListItem + Validate> Validate for List<T> {
    fn validate(self, cx: &mut Validator<'_>, context: ExprContext) -> PyResult<()> {
        let ast = cx.ast;
        for &value in &ast[self] {
            value.validate(cx, context)?;
        }
        Ok(())
    }
}

impl<T: Validate> Validate for Option<T> {
    fn validate(self, cx: &mut Validator<'_>, context: ExprContext) -> PyResult<()> {
        if let Some(value) = self {
            value.validate(cx, context)?;
        }
        Ok(())
    }
}

impl Validate for ArgumentsId {
    fn validate(self, cx: &mut Validator<'_>, context: ExprContext) -> PyResult<()> {
        let args = cx.ast[self];
        args.validate(cx, context)
    }
}

impl Validator<'_> {
    pub(super) fn nonempty<T: ListItem>(
        &mut self,
        values: List<T>,
        field: &str,
        owner: &str,
    ) -> PyResult<()> {
        if self.ast[values].is_empty() {
            return Err(self
                .rt
                .raise(Exc::ValueError, format!("empty {field} on {owner}")));
        }
        Ok(())
    }

    fn invalid(&mut self, message: &'static str) -> PyResult<()> {
        Err(self.rt.raise(Exc::ValueError, message))
    }

    fn name(&mut self, name: Name) -> PyResult<()> {
        let name = &self.ast[name];
        if matches!(name, "None" | "True" | "False") {
            return Err(self.rt.raise(
                Exc::ValueError,
                format!("identifier field can't represent '{name}' constant"),
            ));
        }
        Ok(())
    }

    /// CPython 3.15's `validate_import_names`: non-empty, and no alias spelled as a keyword
    /// constant.
    fn import_names(&mut self, names: List<Alias>, owner: &'static str) -> PyResult<()> {
        self.nonempty(names, "names", owner)?;
        let ast = self.ast;
        for alias in &ast[names] {
            self.name(alias.name)?;
            if let Some(asname) = alias.asname {
                self.name(asname)?;
            }
        }
        Ok(())
    }

    fn capture(&mut self, name: Option<Name>) -> PyResult<()> {
        if let Some(name) = name {
            if &self.ast[name] == "_" {
                return self.invalid("can't capture name '_' in patterns");
            }
            self.name(name)?;
        }
        Ok(())
    }

    pub(super) fn check_arguments(&mut self, args: Arguments) -> PyResult<()> {
        if self.ast[args.defaults].len()
            > self.ast[args.posonlyargs].len() + self.ast[args.args].len()
        {
            return self.invalid("more positional defaults than args on arguments");
        }
        if self.ast[args.kw_defaults].len() != self.ast[args.kwonlyargs].len() {
            return self
                .invalid("length of kwonlyargs is not the same as kw_defaults on arguments");
        }
        Ok(())
    }

    pub(super) fn check_expr(&mut self, node: Expr, context: ExprContext) -> PyResult<()> {
        let actual = match node {
            Expr::Name { id, ctx } => {
                self.name(id)?;
                Some(ctx)
            }
            Expr::Attribute { ctx, .. }
            | Expr::Subscript { ctx, .. }
            | Expr::Starred { ctx, .. }
            | Expr::List { ctx, .. }
            | Expr::Tuple { ctx, .. } => Some(ctx),
            _ => None,
        };
        if let Some(actual) = actual {
            if actual != context {
                return Err(self.rt.raise(
                    Exc::ValueError,
                    format!(
                        "expression must have {} context but has {} instead",
                        context.name(),
                        actual.name()
                    ),
                ));
            }
        } else if context != ExprContext::Load {
            return Err(self.rt.raise(
                Exc::ValueError,
                format!(
                    "expression which can't be assigned to in {} context",
                    context.name()
                ),
            ));
        }
        match node {
            Expr::BoolOp { values, .. } if self.ast[values].len() < 2 => {
                self.invalid("BoolOp with less than 2 values")
            }
            Expr::Dict { keys, values } if self.ast[keys].len() != self.ast[values].len() => {
                self.invalid("Dict doesn't have the same number of keys as values")
            }
            Expr::Compare { comparators, .. } if self.ast[comparators].is_empty() => {
                self.invalid("Compare with no comparators")
            }
            Expr::Compare {
                comparators, ops, ..
            } if self.ast[comparators].len() != self.ast[ops].len() => {
                self.invalid("Compare has a different number of comparators and operands")
            }
            Expr::ListComp { generators, .. }
            | Expr::SetComp { generators, .. }
            | Expr::DictComp { generators, .. }
            | Expr::GeneratorExp { generators, .. }
                if self.ast[generators].is_empty() =>
            {
                self.invalid("comprehension with no generators")
            }
            Expr::NamedExpr { target, .. } if !matches!(self.ast[target], Expr::Name { .. }) => {
                Err(self
                    .rt
                    .raise(Exc::TypeError, "NamedExpr target must be a Name"))
            }
            _ => Ok(()),
        }
    }

    pub(super) fn check_stmt(&mut self, node: Stmt, _: ExprContext) -> PyResult<()> {
        match node {
            Stmt::FunctionDef { body, name, .. } => {
                self.nonempty(body, "body", "FunctionDef")?;
                self.name(name)
            }
            Stmt::AsyncFunctionDef { body, name, .. } => {
                self.nonempty(body, "body", "AsyncFunctionDef")?;
                self.name(name)
            }
            Stmt::ClassDef { body, name, .. } => {
                self.nonempty(body, "body", "ClassDef")?;
                self.name(name)
            }
            Stmt::Assign { targets, .. } => self.nonempty(targets, "targets", "Assign"),
            Stmt::Delete { targets } => self.nonempty(targets, "targets", "Delete"),
            Stmt::For { body, .. } => self.nonempty(body, "body", "For"),
            Stmt::AsyncFor { body, .. } => self.nonempty(body, "body", "AsyncFor"),
            Stmt::While { body, .. } => self.nonempty(body, "body", "While"),
            Stmt::If { body, .. } => self.nonempty(body, "body", "If"),
            Stmt::With { items, body } => {
                self.nonempty(items, "items", "With")?;
                self.nonempty(body, "body", "With")
            }
            Stmt::AsyncWith { items, body } => {
                self.nonempty(items, "items", "AsyncWith")?;
                self.nonempty(body, "body", "AsyncWith")
            }
            Stmt::Match { cases, .. } => self.nonempty(cases, "cases", "Match"),
            Stmt::Raise {
                exc: None,
                cause: Some(_),
            } => self.invalid("Raise with cause but no exception"),
            Stmt::AnnAssign {
                target,
                simple: true,
                ..
            } if !matches!(self.ast[target], Expr::Name { .. }) => Err(self
                .rt
                .raise(Exc::TypeError, "AnnAssign with simple non-Name target")),
            Stmt::TypeAlias { name, .. } if !matches!(self.ast[name], Expr::Name { .. }) => {
                Err(self
                    .rt
                    .raise(Exc::TypeError, "TypeAlias with non-Name name"))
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
                let owner = if matches!(node, Stmt::Try { .. }) {
                    "Try"
                } else {
                    "TryStar"
                };
                self.nonempty(body, "body", owner)?;
                if self.ast[handlers].is_empty() && self.ast[finalbody].is_empty() {
                    return Err(self.rt.raise(
                        Exc::ValueError,
                        format!("{owner} has neither except handlers nor finalbody"),
                    ));
                }
                if self.ast[handlers].is_empty() && !self.ast[orelse].is_empty() {
                    return Err(self.rt.raise(
                        Exc::ValueError,
                        format!("{owner} has orelse but no except handlers"),
                    ));
                }
                let ast = self.ast;
                for handler in &ast[handlers] {
                    if let Some(name) = handler.name {
                        self.name(name)?;
                    }
                }
                Ok(())
            }
            Stmt::Import { names, .. } => self.import_names(names, "Import"),
            Stmt::ImportFrom { level, .. } if level > i32::MAX as u32 => {
                self.invalid("Negative ImportFrom level")
            }
            Stmt::ImportFrom { names, .. } => self.import_names(names, "ImportFrom"),
            Stmt::Global { names } => self.nonempty(names, "names", "Global"),
            Stmt::Nonlocal { names } => self.nonempty(names, "names", "Nonlocal"),
            _ => Ok(()),
        }
    }

    pub(super) fn check_pattern(&mut self, node: Pattern, context: ExprContext) -> PyResult<()> {
        match node {
            Pattern::MatchValue { value } => self.literal_pattern(value),
            Pattern::MatchMapping {
                keys,
                patterns,
                rest,
            } => {
                if self.ast[keys].len() != self.ast[patterns].len() {
                    return self
                        .invalid("MatchMapping doesn't have the same number of keys as patterns");
                }
                self.capture(rest)?;
                let ast = self.ast;
                for &key in &ast[keys] {
                    if !matches!(ast[key], Expr::Constant { value, .. } if matches!(ast.constant(value), Constant::None | Constant::Bool(_)))
                    {
                        self.literal_pattern(key)?;
                    }
                }
                Ok(())
            }
            Pattern::MatchClass {
                cls,
                kwd_attrs,
                kwd_patterns,
                ..
            } => {
                if self.ast[kwd_attrs].len() != self.ast[kwd_patterns].len() {
                    return self.invalid(
                        "MatchClass doesn't have the same number of keyword attributes as patterns",
                    );
                }
                let mut node = cls;
                loop {
                    match self.ast[node] {
                        Expr::Name { .. } => break,
                        Expr::Attribute { value, .. } => node = value,
                        _ => {
                            return self.invalid(
                                "MatchClass cls field can only contain Name or Attribute nodes.",
                            );
                        }
                    }
                }
                let ast = self.ast;
                for &name in &ast[kwd_attrs] {
                    self.name(name)?;
                }
                Ok(())
            }
            Pattern::MatchStar { .. } if context != ExprContext::Store => {
                self.invalid("can't use MatchStar here")
            }
            Pattern::MatchStar { name } => self.capture(name),
            Pattern::MatchAs { pattern, name } => {
                self.capture(name)?;
                if pattern.is_some() && name.is_none() {
                    return self
                        .invalid("MatchAs must specify a target name if a pattern is given");
                }
                Ok(())
            }
            Pattern::MatchOr { patterns } if self.ast[patterns].len() < 2 => {
                self.invalid("MatchOr requires at least 2 patterns")
            }
            _ => Ok(()),
        }
    }

    fn literal_pattern(&mut self, value: ExprId) -> PyResult<()> {
        let valid = match self.ast[value] {
            Expr::Constant { value, .. } => {
                if matches!(
                    self.ast.constant(value),
                    Constant::None | Constant::Bool(_) | Constant::Ellipsis
                ) {
                    return self.invalid("unexpected constant inside of a literal pattern");
                }
                true
            }
            Expr::Attribute { .. } | Expr::JoinedStr { .. } | Expr::TemplateStr { .. } => true,
            Expr::UnaryOp {
                op: UnaryOp::USub,
                operand,
            } => {
                matches!(self.ast[operand], Expr::Constant { value, .. } if matches!(self.ast.constant(value), Constant::Int(_) | Constant::Float(_) | Constant::Complex(_)))
            }
            Expr::BinOp {
                op: Operator::Add | Operator::Sub,
                left,
                right,
            } => {
                let real = match self.ast[left] {
                    Expr::Constant { value, .. } => matches!(
                        self.ast.constant(value),
                        Constant::Int(_) | Constant::Float(_)
                    ),
                    Expr::UnaryOp {
                        op: UnaryOp::USub,
                        operand,
                    } => {
                        matches!(self.ast[operand], Expr::Constant { value, .. } if matches!(self.ast.constant(value), Constant::Int(_) | Constant::Float(_)))
                    }
                    _ => false,
                };
                real && matches!(self.ast[right], Expr::Constant { value, .. } if matches!(self.ast.constant(value), Constant::Complex(_)))
            }
            _ => false,
        };
        if !valid {
            return self.invalid("patterns may only match literals and attribute lookups");
        }
        Ok(())
    }
}

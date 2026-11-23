//! PEP 695 type parameters and `type` statements: `codegen_type_params`,
//! `codegen_type_param_bound_or_default` and `codegen_typealias` of `Python/codegen.c`, and
//! the type-parameter scope entry shared by generic functions and classes.

use frontend::ast::{Expr, ExprContext, ExprId, List, Stmt, StmtId, TypeParam};
use frontend::scope::ScopeKey;

use super::{Codegen, R, oparg};
use crate::code::Int;
use crate::cpython::Const;
use crate::cpython::opcode::Opcode;

impl Codegen<'_> {
    /// Enters the type-parameter scope of generic `def`, `class` or `type` statement `s`
    /// (`<generic parameters of NAME>`), with `argcount` arguments (a function's defaults).
    pub(super) fn enter_type_params_scope(&mut self, s: StmtId, argcount: u32) {
        let ste = self
            .table
            .scope_for(ScopeKey::TypeParams(s))
            .expect("a generic definition has a type-parameter scope");
        let mut info = self.unit_info(ste).expect("a type-parameter scope");
        info.argcount = argcount;
        info.lineno = match self.ast[s] {
            Stmt::TypeAlias { .. } => self.sloc(s).line,
            _ => self.definition_firstlineno(s),
        };
        self.enter_scope(info, ste);
    }

    /// `codegen_type_params`: builds the type parameters of `s`, binds each, and leaves their
    /// tuple on the stack.
    pub(super) fn type_params(&mut self, s: StmtId, type_params: List<TypeParam>) -> R {
        let ast = self.ast;
        let params = &ast[type_params];
        let mut seen_default = false;
        for (index, &param) in params.iter().enumerate() {
            let loc = self.loc(param.span());
            let name = &ast[param.name()];
            let index = index as u32;
            let bound_key = ScopeKey::TypeParamBound { owner: s, index };
            let default_key = ScopeKey::TypeParamDefault { owner: s, index };
            self.load_const(Const::str(name), loc);
            let allow_starred = match param {
                TypeParam::TypeVar { bound, .. } => {
                    if let Some(bound) = bound {
                        self.type_param_bound_or_default(bound, name, bound_key, false)?;
                        let intrinsic = if matches!(ast[bound], Expr::Tuple { .. }) {
                            oparg::INTRINSIC_TYPEVAR_WITH_CONSTRAINTS
                        } else {
                            oparg::INTRINSIC_TYPEVAR_WITH_BOUND
                        };
                        self.addop_i(Opcode::CALL_INTRINSIC_2, intrinsic, loc);
                    } else {
                        self.addop_i(Opcode::CALL_INTRINSIC_1, oparg::INTRINSIC_TYPEVAR, loc);
                    }
                    false
                }
                TypeParam::TypeVarTuple { .. } => {
                    self.addop_i(Opcode::CALL_INTRINSIC_1, oparg::INTRINSIC_TYPEVARTUPLE, loc);
                    true
                }
                TypeParam::ParamSpec { .. } => {
                    self.addop_i(Opcode::CALL_INTRINSIC_1, oparg::INTRINSIC_PARAMSPEC, loc);
                    false
                }
            };
            if let Some(default) = param.default_value() {
                seen_default = true;
                self.type_param_bound_or_default(default, name, default_key, allow_starred)?;
                self.addop_i(
                    Opcode::CALL_INTRINSIC_2,
                    oparg::INTRINSIC_SET_TYPEPARAM_DEFAULT,
                    loc,
                );
            } else if seen_default {
                return Err(Self::error(
                    loc,
                    format!("non-default type parameter '{name}' follows default type parameter"),
                ));
            }
            self.addop_i(Opcode::COPY, 1, loc);
            self.nameop(loc, name, ExprContext::Store);
        }
        let first = self.loc(params[0].span());
        self.addop_i(Opcode::BUILD_TUPLE, params.len() as i32, first);
        Ok(())
    }

    /// `codegen_type_param_bound_or_default`: the lazily evaluated bound, constraints or
    /// default `e` of type parameter `name`, as a function.
    fn type_param_bound_or_default(
        &mut self,
        e: ExprId,
        name: &str,
        key: ScopeKey,
        allow_starred: bool,
    ) -> R {
        let loc = self.eloc(e);
        self.load_const(Const::Tuple(Box::new([Const::Int(Int::Small(1))])), loc);
        let ste = self
            .table
            .scope_for(key)
            .expect("a type parameter's bound or default has a scope");
        self.setup_annotations_scope(loc, ste, name);
        match self.ast[e] {
            Expr::Starred { value, .. } if allow_starred => {
                self.visit_expr(value)?;
                self.addop_i(Opcode::UNPACK_SEQUENCE, 1, loc);
            }
            _ => self.visit_expr(e)?,
        }
        self.addop(Opcode::RETURN_VALUE, loc);
        let co = self.optimize_and_assemble(true)?;
        self.make_closure(loc, co, oparg::MAKE_FUNCTION_DEFAULTS)
    }

    /// `codegen_typealias`: a `type` statement, stored in its name.
    pub(super) fn typealias(&mut self, s: StmtId) -> R {
        let ast = self.ast;
        let Stmt::TypeAlias {
            name,
            type_params,
            value,
        } = ast[s]
        else {
            unreachable!("a type statement")
        };
        let Expr::Name { id, .. } = ast[name] else {
            unreachable!("a type alias is named")
        };
        let name = &ast[id];
        let loc = self.sloc(s);
        let is_generic = !type_params.is_empty();
        if is_generic {
            self.enter_type_params_scope(s, 0);
            self.load_const(Const::str(name), loc);
            self.type_params(s, type_params)?;
        } else {
            self.load_const(Const::str(name), loc);
            self.load_const(Const::None, loc);
        }
        // `codegen_typealias_body`.
        self.load_const(Const::Tuple(Box::new([Const::Int(Int::Small(1))])), loc);
        let ste = self
            .table
            .scope_for(ScopeKey::TypeAlias(s))
            .expect("a type statement has a value scope");
        self.setup_annotations_scope(loc, ste, name);
        self.visit_expr(value)?;
        self.addop(Opcode::RETURN_VALUE, loc);
        let co = self.optimize_and_assemble(false)?;
        self.make_closure(loc, co, oparg::MAKE_FUNCTION_DEFAULTS)?;
        self.addop_i(Opcode::BUILD_TUPLE, 3, loc);
        self.addop_i(Opcode::CALL_INTRINSIC_1, oparg::INTRINSIC_TYPEALIAS, loc);
        if is_generic {
            let co = self.optimize_and_assemble(false)?;
            self.make_closure(loc, co, 0)?;
            self.addop(Opcode::PUSH_NULL, loc);
            self.addop_i(Opcode::CALL, 0, loc);
        }
        self.nameop(loc, name, ExprContext::Store);
        Ok(())
    }
}

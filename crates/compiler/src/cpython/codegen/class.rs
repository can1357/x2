//! Class definitions: `codegen_class`, `codegen_class_body`, `codegen_body` and the deferred
//! annotations of `Python/codegen.c`, with the class bookkeeping of `Python/compile.c`
//! (`__static_attributes__`, deferred and conditional annotations).

use frontend::ast::{Expr, ExprContext, ExprId, List, Stmt, StmtId};
use frontend::scope::{ScopeFlags, ScopeKey};

use super::expr::clean_doc;
use super::unit::{ScopeType, mangle};
use super::{Codegen, Dict, NameOp, R, oparg};
use crate::code::Int;
use crate::cpython::Const;
use crate::cpython::opcode::Opcode;
use crate::cpython::seq::Loc;

impl Codegen<'_> {
    /// `codegen_class`: a nested `class` statement, stored in its name.
    pub(super) fn class(&mut self, s: StmtId) -> R {
        let ast = self.ast;
        let Stmt::ClassDef {
            name,
            bases,
            keywords,
            decorator_list,
            type_params,
            ..
        } = ast[s]
        else {
            unreachable!("a class definition")
        };
        self.visit_exprs(decorator_list)?;
        let loc = self.sloc(s);
        let is_generic = !type_params.is_empty();
        if is_generic {
            self.enter_type_params_scope(s, 0);
            self.type_params(s, type_params)?;
            self.nameop(loc, ".type_params", ExprContext::Store);
        }
        self.class_body(s)?;
        if is_generic {
            self.nameop(loc, ".type_params", ExprContext::Load);
            self.addop_i(
                Opcode::CALL_INTRINSIC_1,
                oparg::INTRINSIC_SUBSCRIPT_GENERIC,
                loc,
            );
            self.nameop(loc, ".generic_base", ExprContext::Store);
            self.call_helper(loc, 2, bases, Some(".generic_base"), keywords)?;
            let co = self.optimize_and_assemble(false)?;
            self.make_closure(loc, co, 0)?;
            self.addop(Opcode::PUSH_NULL, loc);
            self.addop_i(Opcode::CALL, 0, loc);
        } else {
            self.call_helper(loc, 2, bases, None, keywords)?;
        }
        for &decorator in ast[decorator_list].iter().rev() {
            let loc = self.eloc(decorator);
            self.addop_i(Opcode::CALL, 0, loc);
        }
        self.nameop(loc, &ast[name], ExprContext::Store);
        Ok(())
    }

    /// `codegen_class_body`: the class body's function, then `__build_class__`, the function
    /// and the name on the stack.
    fn class_body(&mut self, s: StmtId) -> R {
        let ast = self.ast;
        let Stmt::ClassDef {
            name,
            body,
            type_params,
            ..
        } = ast[s]
        else {
            unreachable!("a class definition")
        };
        let ste = self
            .table
            .scope_for(ScopeKey::Class(s))
            .expect("a class has a scope");
        let info = self.unit_info(ste).expect("a class scope");
        let firstlineno = info.lineno;
        self.enter_scope(info, ste);
        let loc = Loc::line(firstlineno);
        self.nameop(loc, "__name__", ExprContext::Load);
        self.nameop(loc, "__module__", ExprContext::Store);
        let qualname = Const::str(&self.u().metadata.qualname);
        self.load_const(qualname, loc);
        self.nameop(loc, "__qualname__", ExprContext::Store);
        self.load_const(Const::Int(Int::Small(i64::from(firstlineno))), loc);
        self.nameop(loc, "__firstlineno__", ExprContext::Store);
        if !type_params.is_empty() {
            // `codegen_set_type_params_in_class`.
            self.nameop(loc, ".type_params", ExprContext::Load);
            self.nameop(loc, "__type_params__", ExprContext::Store);
        }
        let needs_classdict = self.ste_has(ScopeFlags::NEEDS_CLASSDICT);
        if needs_classdict {
            self.addop(Opcode::LOAD_LOCALS, loc);
            self.addop_n(Opcode::STORE_DEREF, Dict::Cellvars, "__classdict__", loc);
        }
        if self.ste_has(ScopeFlags::HAS_CONDITIONAL_ANNOTATIONS) {
            self.addop_i(Opcode::BUILD_SET, 0, loc);
            self.addop_n(
                Opcode::STORE_DEREF,
                Dict::Cellvars,
                "__conditional_annotations__",
                loc,
            );
        }
        self.body(s, loc, body)?;
        let attributes = self
            .u()
            .static_attributes
            .iter()
            .flatten()
            .map(|attribute| Const::str(attribute))
            .collect();
        self.load_const(Const::Tuple(attributes), Loc::NONE);
        self.nameop(Loc::NONE, "__static_attributes__", ExprContext::Store);
        if needs_classdict {
            let cell = self.lookup_cellvar("__classdict__", loc)?;
            self.addop_i(Opcode::LOAD_CLOSURE, cell, Loc::NONE);
            self.nameop(Loc::NONE, "__classdictcell__", ExprContext::Store);
        }
        if self.ste_has(ScopeFlags::NEEDS_CLASS_CLOSURE) {
            let cell = self.lookup_cellvar("__class__", loc)?;
            self.addop_i(Opcode::LOAD_CLOSURE, cell, Loc::NONE);
            self.addop_i(Opcode::COPY, 1, Loc::NONE);
            self.nameop(Loc::NONE, "__classcell__", ExprContext::Store);
        } else {
            self.load_const(Const::None, Loc::NONE);
        }
        self.addop(Opcode::RETURN_VALUE, Loc::NONE);
        let co = self.optimize_and_assemble(true)?;
        let loc = self.sloc(s);
        self.addop(Opcode::LOAD_BUILD_CLASS, loc);
        self.addop(Opcode::PUSH_NULL, loc);
        self.make_closure(loc, co, 0)?;
        self.load_const(Const::str(&ast[name]), loc);
        Ok(())
    }

    /// `_PyCompile_LookupCellvar`.
    fn lookup_cellvar(&self, name: &str, loc: Loc) -> R<i32> {
        self.u()
            .metadata
            .cellvars
            .get(name)
            .map(|at| at as i32)
            .ok_or_else(|| Self::unsupported_at(loc, "a class cell the symbol table lacks"))
    }

    /// `codegen_body` for the body of class `s`: the docstring into `__doc__`, the statements,
    /// then the `__annotate__` function of the deferred annotations.
    fn body(&mut self, s: StmtId, loc: Loc, body: List<StmtId>) -> R {
        let ast = self.ast;
        if self.options.future & oparg::CO_FUTURE_ANNOTATIONS != 0 && self.annotates(body) {
            self.addop(Opcode::SETUP_ANNOTATIONS, loc);
        }
        let stmts = &ast[body];
        if stmts.is_empty() {
            return Ok(());
        }
        let mut first = 0;
        if self.has_docstring() {
            let doc = self
                .docstring(stmts)
                .expect("a scope with a docstring has one");
            let Stmt::Expr { value } = ast[stmts[0]] else {
                unreachable!("a docstring statement")
            };
            let value_loc = self.eloc(value);
            let doc = clean_doc(doc)
                .ok_or_else(|| Self::unsupported_at(value_loc, "docstring with lone surrogates"))?;
            self.load_const(doc, value_loc);
            self.nameop(Loc::NONE, "__doc__", ExprContext::Store);
            first = 1;
        } else if self.options.optimize >= 2 && self.docstring(stmts).is_some() {
            first = self.removed_docstring_prelude(stmts)?;
        }
        for &stmt in &stmts[first..] {
            self.visit_stmt(stmt)?;
        }
        if self.options.future & oparg::CO_FUTURE_ANNOTATIONS == 0 {
            self.process_deferred_annotations(s, loc)?;
        }
        Ok(())
    }

    /// `ste_annotations_used` of a class body: whether an annotated assignment runs in the
    /// body itself (nested functions and classes excluded).
    fn annotates(&self, body: List<StmtId>) -> bool {
        let ast = self.ast;
        ast[body].iter().any(|&s| match ast[s] {
            Stmt::AnnAssign { .. } => true,
            Stmt::For { body, orelse, .. }
            | Stmt::AsyncFor { body, orelse, .. }
            | Stmt::While { body, orelse, .. }
            | Stmt::If { body, orelse, .. } => self.annotates(body) || self.annotates(orelse),
            Stmt::With { body, .. } | Stmt::AsyncWith { body, .. } => self.annotates(body),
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
                self.annotates(body)
                    || ast[handlers]
                        .iter()
                        .any(|handler| self.annotates(handler.body))
                    || self.annotates(orelse)
                    || self.annotates(finalbody)
            }
            Stmt::Match { cases, .. } => ast[cases].iter().any(|case| self.annotates(case.body)),
            _ => false,
        })
    }

    /// `_PyCompile_AddDeferredAnnotation`: records annotated assignment `s`; its
    /// conditional-annotation index if it is conditionally executed.
    pub(super) fn add_deferred_annotation(&mut self, s: StmtId) -> Option<i64> {
        let u = self.um();
        let index = if u.scope_type == ScopeType::Module || u.in_conditional_block > 0 {
            let index = u.next_conditional_annotation_index;
            u.next_conditional_annotation_index += 1;
            Some(index)
        } else {
            None
        };
        u.deferred_annotations.push((s, index.unwrap_or(-1)));
        index
    }

    /// `codegen_process_deferred_annotations` for a class body `s`: its `__annotate__`
    /// function, stored as `__annotate_func__`.
    fn process_deferred_annotations(&mut self, s: StmtId, loc: Loc) -> R {
        let deferred = std::mem::take(&mut self.um().deferred_annotations);
        if deferred.is_empty() {
            return Ok(());
        }
        let ast = self.ast;
        let ste = self
            .table
            .scope_for(ScopeKey::Annotations(s))
            .expect("an annotated class body has an annotation scope");
        let scope_type = self.u().scope_type;
        self.setup_annotations_scope(loc, ste, "__annotate__");
        self.addop_i(Opcode::BUILD_MAP, 0, loc);
        for (st, index) in deferred {
            let Stmt::AnnAssign {
                target, annotation, ..
            } = ast[st]
            else {
                unreachable!("a deferred annotation")
            };
            let Expr::Name { id, .. } = ast[target] else {
                unreachable!("a simple annotation target")
            };
            let mangled = mangle(self.u().private.as_deref(), &ast[id]).into_owned();
            let st_loc = self.sloc(st);
            let not_set = self.new_label();
            if index != -1 {
                self.load_const(Const::Int(Int::Small(index)), st_loc);
                if scope_type == ScopeType::Class {
                    self.addop_name(
                        NameOp::Op(Opcode::LOAD_DEREF),
                        Dict::Freevars,
                        "__conditional_annotations__",
                        st_loc,
                    );
                } else {
                    self.addop_name(
                        NameOp::Op(Opcode::LOAD_GLOBAL),
                        Dict::Names,
                        "__conditional_annotations__",
                        st_loc,
                    );
                }
                self.addop_i(Opcode::CONTAINS_OP, 0, st_loc);
                self.addop_j(Opcode::POP_JUMP_IF_FALSE, not_set, st_loc);
            }
            self.visit_expr(annotation)?;
            self.addop_i(Opcode::COPY, 2, st_loc);
            self.load_const(Const::str(&mangled), st_loc);
            self.addop(Opcode::STORE_SUBSCR, loc);
            self.use_label(not_set);
        }
        self.finish_annotations_scope(loc)?;
        let name = if scope_type == ScopeType::Class {
            "__annotate_func__"
        } else {
            "__annotate__"
        };
        self.nameop(loc, name, ExprContext::Store);
        Ok(())
    }

    /// `_PyCompile_MaybeAddStaticAttributeToClass`: `self.name = ...` in a method records
    /// `name` in the innermost enclosing class.
    pub(super) fn maybe_add_static_attribute(&mut self, e: ExprId) {
        let ast = self.ast;
        let Expr::Attribute {
            value,
            attr,
            ctx: ExprContext::Store,
        } = ast[e]
        else {
            return;
        };
        if !matches!(ast[value], Expr::Name { id, .. } if &ast[id] == "self") {
            return;
        }
        let enclosing = self.units.len() - 1;
        if let Some(class) = self.units[..enclosing]
            .iter_mut()
            .rev()
            .find(|unit| unit.scope_type == ScopeType::Class)
            && let Some(attributes) = &mut class.static_attributes
        {
            attributes.insert(ast[attr].into());
        }
    }
}

//! Calls: `codegen_call` and its helpers in `Python/codegen.c` (method calls, `super()`
//! attribute loads, the builtin `all`/`any`/`tuple`/`list`/`set` generator-argument
//! optimisation, keyword and starred argument forms).

use frontend::ast::{Expr, ExprContext, ExprId, Keyword, List};
use frontend::scope::{ScopeFlags, ScopeId, ScopeKey, SymbolFlags, SymbolScope};

use super::{Codegen, Dict, NameOp, R, oparg};
use crate::cpython::Const;
use crate::cpython::opcode::Opcode;
use crate::cpython::seq::{Label, Loc};

impl Codegen<'_> {
    /// `codegen_call`.
    pub(super) fn call(&mut self, e: ExprId) -> R {
        let Expr::Call {
            func,
            args,
            keywords,
        } = self.ast[e]
        else {
            unreachable!("a call")
        };
        self.validate_keywords(keywords)?;
        if self.maybe_optimize_method_call(e)? {
            return Ok(());
        }
        let skip_normal_call = self.new_label();
        self.visit_expr(func)?;
        self.maybe_optimize_function_call(e, skip_normal_call)?;
        let loc = self.eloc(func);
        self.addop(Opcode::PUSH_NULL, loc);
        let loc = self.eloc(e);
        let result = self.call_helper(loc, 0, args, None, keywords);
        self.use_label(skip_normal_call);
        result
    }

    /// `codegen_validate_keywords`: a keyword may appear once.
    fn validate_keywords(&self, keywords: List<Keyword>) -> R {
        let ast = self.ast;
        let keywords = &ast[keywords];
        for (i, key) in keywords.iter().enumerate() {
            let Some(name) = key.arg else { continue };
            if let Some(other) = keywords[i + 1..]
                .iter()
                .find(|other| other.arg == Some(name))
            {
                return Err(Self::error(
                    self.loc(other.span),
                    format!("keyword argument repeated: {}", &ast[name]),
                ));
            }
        }
        Ok(())
    }

    /// `is_import_originated`: whether `e` is a name the module binds by `import`.
    fn is_import_originated(&self, e: ExprId) -> bool {
        let Expr::Name { id, .. } = self.ast[e] else {
            return false;
        };
        self.table[ScopeId::MODULE]
            .lookup(id)
            .is_some_and(|symbol| symbol.flags.contains(SymbolFlags::DEF_IMPORT))
    }

    /// `can_optimize_super_call`: whether attribute `attr` is `super().name` or
    /// `super(a, b).name` with the builtin `super` and a usable `__class__` cell.
    pub(super) fn can_optimize_super_call(&self, attr: ExprId) -> bool {
        let ast = self.ast;
        let Expr::Attribute {
            value,
            attr: attr_name,
            ..
        } = ast[attr]
        else {
            return false;
        };
        let Expr::Call {
            func,
            args,
            keywords,
        } = ast[value]
        else {
            return false;
        };
        let Expr::Name { id: super_name, .. } = ast[func] else {
            return false;
        };
        if &ast[super_name] != "super" || &ast[attr_name] == "__class__" || !keywords.is_empty() {
            return false;
        }
        if self.symbol("super").scope != Some(SymbolScope::GlobalImplicit) {
            return false;
        }
        if self.table[ScopeId::MODULE].lookup(super_name).is_some() {
            return false;
        }
        let args = &ast[args];
        if args.len() == 2 {
            return args
                .iter()
                .all(|&arg| !matches!(ast[arg], Expr::Starred { .. }));
        }
        if !args.is_empty() {
            return false;
        }
        let metadata = &self.u().metadata;
        if metadata.argcount == 0 && metadata.posonlyargcount == 0 {
            return false;
        }
        self.get_ref_type("__class__") == Some(SymbolScope::Free)
    }

    /// `load_args_for_super`: `super`, then the class and instance arguments of call `e`.
    pub(super) fn load_args_for_super(&mut self, e: ExprId) -> R {
        let ast = self.ast;
        let Expr::Call { func, args, .. } = ast[e] else {
            unreachable!("a super() call")
        };
        let Expr::Name { id, .. } = ast[func] else {
            unreachable!("super")
        };
        let loc = self.eloc(e);
        let func_loc = self.eloc(func);
        self.nameop(func_loc, &ast[id], ExprContext::Load);
        let args = &ast[args];
        if args.len() == 2 {
            self.visit_expr(args[0])?;
            self.visit_expr(args[1])?;
            return Ok(());
        }
        debug_assert_eq!(self.get_ref_type("__class__"), Some(SymbolScope::Free));
        self.nameop(loc, "__class__", ExprContext::Load);
        let first = self.u().metadata.varnames.names()[0].clone();
        self.nameop(loc, &first, ExprContext::Load);
        Ok(())
    }

    /// `maybe_optimize_function_call`: inlines `all`, `any`, `tuple`, `list` or `set` of a
    /// generator expression behind a check that the name is the builtin.
    fn maybe_optimize_function_call(&mut self, e: ExprId, end: Label) -> R<bool> {
        let ast = self.ast;
        let Expr::Call {
            func,
            args,
            keywords,
        } = ast[e]
        else {
            unreachable!("a call")
        };
        let Expr::Name { id, .. } = ast[func] else {
            return Ok(false);
        };
        let args = &ast[args];
        if args.len() != 1 || !keywords.is_empty() {
            return Ok(false);
        }
        let generator_exp = args[0];
        if !matches!(ast[generator_exp], Expr::GeneratorExp { .. }) {
            return Ok(false);
        }
        let generator_entry = self
            .table
            .scope_for(ScopeKey::Comprehension(generator_exp))
            .expect("generator expressions have scopes");
        if self.table[generator_entry]
            .flags
            .contains(ScopeFlags::COROUTINE)
        {
            return Ok(false);
        }
        let loc = self.eloc(func);
        let mut optimized = false;
        let skip_optimization = self.new_label();
        let (const_oparg, initial_res, continue_jump) = match &ast[id] {
            "all" => (
                oparg::CONSTANT_BUILTIN_ALL,
                true,
                Some(Opcode::POP_JUMP_IF_TRUE),
            ),
            "any" => (
                oparg::CONSTANT_BUILTIN_ANY,
                false,
                Some(Opcode::POP_JUMP_IF_FALSE),
            ),
            "tuple" => (oparg::CONSTANT_BUILTIN_TUPLE, false, None),
            "list" => (oparg::CONSTANT_BUILTIN_LIST, false, None),
            "set" => (oparg::CONSTANT_BUILTIN_SET, false, None),
            _ => (-1, false, None),
        };
        if const_oparg != -1 {
            let builds_list = const_oparg == oparg::CONSTANT_BUILTIN_TUPLE
                || const_oparg == oparg::CONSTANT_BUILTIN_LIST;
            let builds_set = const_oparg == oparg::CONSTANT_BUILTIN_SET;
            self.addop_i(Opcode::COPY, 1, loc);
            self.addop_i(Opcode::LOAD_COMMON_CONSTANT, const_oparg, loc);
            self.addcompare(loc, frontend::ast::CmpOp::Is);
            self.addop_j(Opcode::POP_JUMP_IF_FALSE, skip_optimization, loc);
            self.addop(Opcode::POP_TOP, loc);
            if builds_list {
                self.addop_i(Opcode::BUILD_LIST, 0, loc);
            } else if builds_set {
                self.addop_i(Opcode::BUILD_SET, 0, loc);
            }
            self.visit_expr(generator_exp)?;
            let start = self.new_label();
            let cleanup = self.new_label();
            self.addop(Opcode::PUSH_NULL, loc);
            self.use_label(start);
            self.addop_j(Opcode::FOR_ITER, cleanup, loc);
            if builds_list {
                self.addop_i(Opcode::LIST_APPEND, 3, loc);
                self.addop_j(Opcode::JUMP, start, loc);
            } else if builds_set {
                self.addop_i(Opcode::SET_ADD, 3, loc);
                self.addop_j(Opcode::JUMP, start, loc);
            } else {
                self.addop(Opcode::TO_BOOL, loc);
                let jump = continue_jump.expect("all and any continue on a jump");
                self.addop_j(jump, start, loc);
            }
            self.addop(Opcode::POP_ITER, Loc::NONE);
            if !builds_list && !builds_set {
                self.load_const(Const::Bool(!initial_res), loc);
            }
            self.addop_j(Opcode::JUMP, end, loc);
            self.use_label(cleanup);
            self.addop(Opcode::END_FOR, Loc::NONE);
            self.addop(Opcode::POP_ITER, Loc::NONE);
            if const_oparg == oparg::CONSTANT_BUILTIN_TUPLE {
                self.addop_i(
                    Opcode::CALL_INTRINSIC_1,
                    oparg::INTRINSIC_LIST_TO_TUPLE,
                    loc,
                );
            } else if !builds_list && !builds_set {
                self.load_const(Const::Bool(initial_res), loc);
            }
            optimized = true;
            self.addop_j(Opcode::JUMP, end, loc);
        }
        self.use_label(skip_optimization);
        Ok(optimized)
    }

    /// `maybe_optimize_method_call`: `obj.name(args)` as `LOAD_ATTR` (method form) and
    /// `CALL`, when no argument is starred.
    fn maybe_optimize_method_call(&mut self, e: ExprId) -> R<bool> {
        let ast = self.ast;
        let Expr::Call {
            func: meth,
            args,
            keywords,
        } = ast[e]
        else {
            unreachable!("a call")
        };
        let Expr::Attribute {
            value,
            attr,
            ctx: ExprContext::Load,
        } = ast[meth]
        else {
            return Ok(false);
        };
        if self.is_import_originated(value) {
            return Ok(false);
        }
        let (argsl, kwdsl) = (args.len(), keywords.len());
        if argsl + kwdsl + usize::from(kwdsl != 0) >= oparg::STACK_USE_GUIDELINE {
            return Ok(false);
        }
        if ast[args]
            .iter()
            .any(|&arg| matches!(ast[arg], Expr::Starred { .. }))
            || ast[keywords].iter().any(|kw| kw.arg.is_none())
        {
            return Ok(false);
        }
        let mut loc = self.eloc(meth);
        if self.can_optimize_super_call(meth) {
            self.load_args_for_super(value)?;
            let op = if self.call_arg_count(value) > 0 {
                NameOp::LoadSuperMethod
            } else {
                NameOp::LoadZeroSuperMethod
            };
            self.addop_name(op, Dict::Names, &ast[attr], loc);
            loc = self.update_start_location_to_match_attr(loc, meth);
            self.addop(Opcode::NOP, loc);
        } else {
            self.visit_expr(value)?;
            loc = self.update_start_location_to_match_attr(loc, meth);
            self.addop_name(NameOp::LoadMethod, Dict::Names, &ast[attr], loc);
        }
        self.visit_exprs(args)?;
        let call_loc = self.update_start_location_to_match_attr(self.eloc(e), meth);
        if kwdsl > 0 {
            for kw in &ast[keywords] {
                self.visit_expr(kw.value)?;
            }
            self.call_simple_kw_helper(loc, keywords);
            self.addop_i(Opcode::CALL_KW, (argsl + kwdsl) as i32, call_loc);
        } else {
            self.addop_i(Opcode::CALL, argsl as i32, call_loc);
        }
        Ok(true)
    }

    /// `codegen_call_simple_kw_helper`: the tuple of keyword names before `CALL_KW`.
    fn call_simple_kw_helper(&mut self, loc: Loc, keywords: List<Keyword>) {
        let ast = self.ast;
        let names = ast[keywords]
            .iter()
            .map(|kw| Const::str(&ast[kw.arg.expect("a named keyword")]))
            .collect();
        self.load_const(Const::Tuple(names), loc);
    }

    /// `codegen_subkwargs`: a dict of the named keywords `begin..end`.
    fn subkwargs(&mut self, loc: Loc, keywords: &[Keyword], begin: usize, end: usize) -> R {
        let ast = self.ast;
        let n = end - begin;
        debug_assert!(n > 0);
        let big = n * 2 > oparg::STACK_USE_GUIDELINE;
        if big {
            self.addop_i(Opcode::BUILD_MAP, 0, Loc::NONE);
        }
        for kw in &keywords[begin..end] {
            let name = kw.arg.expect("a named keyword");
            self.load_const(Const::str(&ast[name]), loc);
            self.visit_expr(kw.value)?;
            if big {
                self.addop_i(Opcode::MAP_ADD, 1, Loc::NONE);
            }
        }
        if !big {
            self.addop_i(Opcode::BUILD_MAP, n as i32, loc);
        }
        Ok(())
    }

    /// `codegen_call_helper_impl`: the arguments and the call, `n` of them already pushed,
    /// `injected_arg` loaded after the positional ones.
    pub(super) fn call_helper(
        &mut self,
        loc: Loc,
        n: usize,
        args: List<ExprId>,
        injected_arg: Option<&str>,
        keywords: List<Keyword>,
    ) -> R {
        let ast = self.ast;
        self.validate_keywords(keywords)?;
        let (elts, kws) = (&ast[args], &ast[keywords]);
        let (nelts, nkwelts) = (elts.len(), kws.len());
        let simple = nelts + nkwelts * 2 <= oparg::STACK_USE_GUIDELINE
            && !elts
                .iter()
                .any(|&elt| matches!(ast[elt], Expr::Starred { .. }))
            && kws.iter().all(|kw| kw.arg.is_some());
        if simple {
            for &elt in elts {
                self.visit_expr(elt)?;
            }
            let mut nelts = nelts;
            if let Some(name) = injected_arg {
                self.nameop(loc, name, ExprContext::Load);
                nelts += 1;
            }
            if nkwelts > 0 {
                for kw in kws {
                    self.visit_expr(kw.value)?;
                }
                self.call_simple_kw_helper(loc, keywords);
                self.addop_i(Opcode::CALL_KW, (n + nelts + nkwelts) as i32, loc);
            } else {
                self.addop_i(Opcode::CALL, (n + nelts) as i32, loc);
            }
            return Ok(());
        }
        // `ex_call`: positional arguments as a tuple, keywords as a dict.
        if n == 0
            && nelts == 1
            && let Expr::Starred { value, .. } = ast[elts[0]]
        {
            self.visit_expr(value)?;
        } else {
            self.starunpack_helper(
                loc,
                args,
                injected_arg,
                n,
                [Opcode::BUILD_LIST, Opcode::LIST_APPEND, Opcode::LIST_EXTEND],
                true,
            )?;
        }
        if nkwelts > 0 {
            let mut have_dict = false;
            let mut nseen = 0;
            for (i, kw) in kws.iter().enumerate() {
                if kw.arg.is_none() {
                    if nseen > 0 {
                        self.subkwargs(loc, kws, i - nseen, i)?;
                        if have_dict {
                            self.addop_i(Opcode::DICT_MERGE, 1, loc);
                        }
                        have_dict = true;
                        nseen = 0;
                    }
                    if !have_dict {
                        self.addop_i(Opcode::BUILD_MAP, 0, loc);
                        have_dict = true;
                    }
                    self.visit_expr(kw.value)?;
                    self.addop_i(Opcode::DICT_MERGE, 1, loc);
                } else {
                    nseen += 1;
                }
            }
            if nseen > 0 {
                self.subkwargs(loc, kws, nkwelts - nseen, nkwelts)?;
                if have_dict {
                    self.addop_i(Opcode::DICT_MERGE, 1, loc);
                }
            }
        } else {
            self.addop(Opcode::PUSH_NULL, loc);
        }
        self.addop(Opcode::CALL_FUNCTION_EX, loc);
        Ok(())
    }
}

//! Comprehensions and generator expressions: `codegen_comprehension` and its helpers in
//! `Python/codegen.c`, with the inlined-comprehension scope handling (PEP 709) of
//! `Python/compile.c`.

use frontend::ast::{Comprehension, Expr, ExprId, List, Name};
use frontend::scope::{ScopeFlags, ScopeId, ScopeKey, SymbolFlags, SymbolScope};

use super::unit::{FBlockDatum, FBlockType, ScopeType, Sym, function_like};
use super::{CodeObject, Codegen, Dict, NameOp, R};
use crate::cpython::Const;
use crate::cpython::opcode::Opcode;
use crate::cpython::seq::{Label, Loc};

/// The kind of comprehension (`COMP_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompKind {
    /// `COMP_GENEXP`.
    GenExp,
    /// `COMP_LISTCOMP`.
    ListComp,
    /// `COMP_SETCOMP`.
    SetComp,
    /// `COMP_DICTCOMP`.
    DictComp,
}

/// Where the iterable of a comprehension's first `for` is (`IterStackPosition`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IterPos {
    /// `ITERABLE_IN_LOCAL`: in argument `.0` (or, for inner loops, still to evaluate).
    InLocal,
    /// `ITERABLE_ON_STACK`.
    OnStack,
    /// `ITERATOR_ON_STACK`.
    IteratorOnStack,
}

/// `_PyCompile_InlinedComprehensionState`.
#[derive(Default)]
struct InlinedState {
    /// `pushed_locals`: the names saved on the stack.
    pushed_locals: Vec<Name>,
    /// `temp_symbols`: the outer symbols the comprehension's replaced.
    temp_symbols: Vec<(Name, Sym)>,
    /// `fast_hidden`: names made fast locals for the comprehension.
    fast_hidden: Vec<Name>,
    /// `cleanup`: the handler restoring the saved names.
    cleanup: Option<Label>,
}

/// The parts of a comprehension expression.
struct CompParts {
    /// The `for`/`if` clauses.
    generators: List<Comprehension>,
    /// The element (the key of a dict comprehension).
    elt: ExprId,
    /// The value of a dict comprehension; `None` for `{**m for ...}` and other kinds.
    val: Option<ExprId>,
}

impl Codegen<'_> {
    /// The clauses, element and value of comprehension `e`.
    fn comp_parts(&self, e: ExprId) -> CompParts {
        match self.ast[e] {
            Expr::GeneratorExp { elt, generators }
            | Expr::ListComp { elt, generators }
            | Expr::SetComp { elt, generators } => CompParts {
                generators,
                elt,
                val: None,
            },
            Expr::DictComp {
                key,
                value,
                generators,
            } => CompParts {
                generators,
                elt: key,
                val: value,
            },
            _ => unreachable!("a comprehension"),
        }
    }

    /// The symbol-table entry of comprehension `e`.
    fn comp_scope(&self, e: ExprId) -> ScopeId {
        self.table
            .scope_for(ScopeKey::Comprehension(e))
            .expect("comprehensions have scopes")
    }

    /// `codegen_comprehension` (and `codegen_genexp`, `codegen_listcomp`, ...).
    pub(super) fn comprehension(&mut self, e: ExprId, kind: CompKind) -> R {
        let ast = self.ast;
        let entry = self.comp_scope(e);
        let flags = self.table[entry].flags;
        let loc = self.eloc(e);
        let parts = self.comp_parts(e);
        let outermost = ast[parts.generators][0];
        if flags.contains(ScopeFlags::COMP_INLINED) {
            self.visit_expr(outermost.iter)?;
            let state = self.push_inlined_comprehension_state(loc, entry)?;
            if kind != CompKind::GenExp {
                self.comprehension_init_container(loc, kind, true);
            }
            self.comprehension_generator(loc, &parts, 0, 0, kind, IterPos::OnStack)?;
            self.pop_inlined_comprehension_state(loc, state);
            return Ok(());
        }
        let co = self.comprehension_code(e)?;
        self.make_closure(loc, co, 0)?;
        self.visit_expr(outermost.iter)?;
        self.addop_i(Opcode::CALL, 0, loc);
        if flags.contains(ScopeFlags::COROUTINE) && kind != CompKind::GenExp {
            self.addop_i(Opcode::GET_AWAITABLE, 0, loc);
            self.addop(Opcode::PUSH_NULL, loc);
            self.load_const(Const::None, loc);
            self.add_yield_from(loc, true);
        }
        Ok(())
    }

    /// The code object of a comprehension that is not inlined: the scope part of
    /// `codegen_comprehension`.
    pub(super) fn comprehension_code(&mut self, e: ExprId) -> R<CodeObject> {
        let ast = self.ast;
        let kind = match ast[e] {
            Expr::GeneratorExp { .. } => CompKind::GenExp,
            Expr::ListComp { .. } => CompKind::ListComp,
            Expr::SetComp { .. } => CompKind::SetComp,
            _ => CompKind::DictComp,
        };
        let entry = self.comp_scope(e);
        let info = self
            .unit_info(entry)
            .expect("a comprehension with its own scope");
        debug_assert_eq!(info.scope_type, ScopeType::Comprehension);
        let loc = self.eloc(e);
        let parts = self.comp_parts(e);
        let outermost = ast[parts.generators][0];
        self.enter_scope(info, entry);
        let iter_pos = if kind == CompKind::GenExp {
            // `GET_ITER` goes before `RETURN_GENERATOR`.
            let iter_loc = self.eloc(outermost.iter);
            let seq = &mut self.um().seq;
            seq.insert(
                0,
                Opcode::RESUME,
                super::oparg::RESUME_AT_GEN_EXPR_START,
                Loc::NONE,
            );
            seq.insert(1, Opcode::LOAD_FAST, 0, iter_loc);
            if outermost.is_async {
                seq.insert(2, Opcode::GET_AITER, 0, iter_loc);
            } else {
                seq.insert(2, Opcode::GET_ITER, 0, iter_loc);
            }
            IterPos::IteratorOnStack
        } else {
            IterPos::InLocal
        };
        if kind != CompKind::GenExp {
            self.comprehension_init_container(loc, kind, false);
        }
        self.comprehension_generator(loc, &parts, 0, 0, kind, iter_pos)?;
        if kind == CompKind::GenExp {
            self.wrap_in_stopiteration_handler();
        } else {
            self.addop(Opcode::RETURN_VALUE, loc);
        }
        self.optimize_and_assemble(true)
    }

    /// `codegen_comprehension_init_container`.
    fn comprehension_init_container(&mut self, loc: Loc, kind: CompKind, inlined: bool) {
        let op = match kind {
            CompKind::ListComp => Opcode::BUILD_LIST,
            CompKind::SetComp => Opcode::BUILD_SET,
            CompKind::DictComp => Opcode::BUILD_MAP,
            CompKind::GenExp => unreachable!("generator expressions build no container"),
        };
        self.addop_i(op, 0, loc);
        if inlined {
            self.addop_i(Opcode::SWAP, 2, loc);
        }
    }

    /// `codegen_comprehension_generator`.
    fn comprehension_generator(
        &mut self,
        loc: Loc,
        parts: &CompParts,
        gen_index: usize,
        depth: i32,
        kind: CompKind,
        iter_pos: IterPos,
    ) -> R {
        if self.ast[parts.generators][gen_index].is_async {
            self.async_comprehension_generator(loc, parts, gen_index, depth, kind, iter_pos)
        } else {
            self.sync_comprehension_generator(loc, parts, gen_index, depth, kind, iter_pos)
        }
    }

    /// The element code after the last `for` of a comprehension: yield, append or add.
    fn comprehension_element(&mut self, parts: &CompParts, depth: i32, kind: CompKind) -> R<Loc> {
        let ast = self.ast;
        let elt = parts.elt;
        let mut elt_loc = self.eloc(elt);
        match kind {
            CompKind::GenExp => {
                if let Expr::Starred { value, .. } = ast[elt] {
                    let unpack_start = self.new_label();
                    let unpack_end = self.new_label();
                    self.visit_expr(value)?;
                    self.addop_i(Opcode::GET_ITER, 0, elt_loc);
                    self.use_label(unpack_start);
                    self.addop_j(Opcode::FOR_ITER, unpack_end, elt_loc);
                    self.addop_yield(elt_loc);
                    self.addop(Opcode::POP_TOP, elt_loc);
                    self.addop_j(Opcode::JUMP, unpack_start, Loc::NONE);
                    self.use_label(unpack_end);
                    self.addop(Opcode::END_FOR, Loc::NONE);
                    self.addop(Opcode::POP_ITER, Loc::NONE);
                } else {
                    self.visit_expr(elt)?;
                    self.addop_yield(elt_loc);
                    self.addop(Opcode::POP_TOP, elt_loc);
                }
            }
            CompKind::ListComp | CompKind::SetComp => {
                let (one, many) = if kind == CompKind::ListComp {
                    (Opcode::LIST_APPEND, Opcode::LIST_EXTEND)
                } else {
                    (Opcode::SET_ADD, Opcode::SET_UPDATE)
                };
                if let Expr::Starred { value, .. } = ast[elt] {
                    self.visit_expr(value)?;
                    self.addop_i(many, depth + 1, elt_loc);
                } else {
                    self.visit_expr(elt)?;
                    self.addop_i(one, depth + 1, elt_loc);
                }
            }
            CompKind::DictComp => match parts.val {
                None => {
                    self.visit_expr(elt)?;
                    self.addop_i(Opcode::DICT_UPDATE, depth + 1, elt_loc);
                }
                Some(val) => {
                    self.visit_expr(elt)?;
                    self.visit_expr(val)?;
                    let val_loc = self.eloc(val);
                    elt_loc = Loc {
                        line: elt_loc.line,
                        end_line: val_loc.end_line,
                        col: elt_loc.col,
                        end_col: val_loc.end_col,
                    };
                    self.addop_i(Opcode::MAP_ADD, depth + 1, elt_loc);
                }
            },
        }
        Ok(elt_loc)
    }

    /// `codegen_sync_comprehension_generator`.
    fn sync_comprehension_generator(
        &mut self,
        loc: Loc,
        parts: &CompParts,
        gen_index: usize,
        mut depth: i32,
        kind: CompKind,
        iter_pos: IterPos,
    ) -> R {
        let ast = self.ast;
        let mut start = Some(self.new_label());
        let if_cleanup = self.new_label();
        let anchor = self.new_label();
        let generators = &ast[parts.generators];
        let generator = generators[gen_index];
        if iter_pos == IterPos::InLocal {
            if gen_index == 0 {
                debug_assert_eq!(self.u().metadata.argcount, 1);
                self.addop_i(Opcode::LOAD_FAST, 0, loc);
            } else {
                // `for y in [f(x)]`: a single-item list or tuple binds without a loop.
                let elts = match ast[generator.iter] {
                    Expr::List { elts, .. } | Expr::Tuple { elts, .. } => &ast[elts],
                    _ => &[],
                };
                if let [elt] = *elts
                    && !matches!(ast[elt], Expr::Starred { .. })
                {
                    self.visit_expr(elt)?;
                    start = None;
                }
                if start.is_some() {
                    self.visit_expr(generator.iter)?;
                }
            }
        }
        if let Some(start) = start {
            let iter_loc = self.eloc(generator.iter);
            if iter_pos != IterPos::IteratorOnStack {
                self.addop_i(Opcode::GET_ITER, 0, iter_loc);
                depth += 1;
            }
            self.use_label(start);
            depth += 1;
            self.addop_j(Opcode::FOR_ITER, anchor, iter_loc);
        }
        self.visit_expr(generator.target)?;
        for &test in &ast[generator.ifs] {
            self.jump_if(test, if_cleanup, false)?;
        }
        let gen_index = gen_index + 1;
        if gen_index < generators.len() {
            self.comprehension_generator(loc, parts, gen_index, depth, kind, IterPos::InLocal)?;
        }
        let elt_loc = if gen_index >= generators.len() {
            self.comprehension_element(parts, depth, kind)?
        } else {
            self.eloc(parts.elt)
        };
        self.use_label(if_cleanup);
        if let Some(start) = start {
            self.addop_j(Opcode::JUMP, start, elt_loc);
            self.use_label(anchor);
            self.addop(Opcode::END_FOR, Loc::NONE);
            self.addop(Opcode::POP_ITER, Loc::NONE);
        }
        Ok(())
    }

    /// `codegen_async_comprehension_generator`.
    fn async_comprehension_generator(
        &mut self,
        loc: Loc,
        parts: &CompParts,
        gen_index: usize,
        mut depth: i32,
        kind: CompKind,
        iter_pos: IterPos,
    ) -> R {
        let ast = self.ast;
        let start = self.new_label();
        let send = self.new_label();
        let except = self.new_label();
        let if_cleanup = self.new_label();
        let generators = &ast[parts.generators];
        let generator = generators[gen_index];
        if iter_pos == IterPos::InLocal {
            if gen_index == 0 {
                debug_assert_eq!(self.u().metadata.argcount, 1);
                self.addop_i(Opcode::LOAD_FAST, 0, loc);
            } else {
                self.visit_expr(generator.iter)?;
            }
        }
        if iter_pos != IterPos::IteratorOnStack {
            let iter_loc = self.eloc(generator.iter);
            self.addop(Opcode::GET_AITER, iter_loc);
        }
        self.use_label(start);
        self.push_fblock(
            loc,
            FBlockType::AsyncComprehensionGenerator,
            start,
            Label::NONE,
            FBlockDatum::None,
        )?;
        self.addop_j(Opcode::SETUP_FINALLY, except, loc);
        self.addop(Opcode::GET_ANEXT, loc);
        self.addop(Opcode::PUSH_NULL, loc);
        self.load_const(Const::None, loc);
        self.use_label(send);
        self.add_yield_from(loc, true);
        self.addop(Opcode::POP_BLOCK, loc);
        self.visit_expr(generator.target)?;
        for &test in &ast[generator.ifs] {
            self.jump_if(test, if_cleanup, false)?;
        }
        depth += 1;
        let gen_index = gen_index + 1;
        if gen_index < generators.len() {
            self.comprehension_generator(loc, parts, gen_index, depth, kind, IterPos::InLocal)?;
        }
        let elt_loc = if gen_index >= generators.len() {
            self.comprehension_element(parts, depth, kind)?
        } else {
            self.eloc(parts.elt)
        };
        self.use_label(if_cleanup);
        self.addop_j(Opcode::JUMP, start, elt_loc);
        self.pop_fblock(FBlockType::AsyncComprehensionGenerator, start);
        self.use_label(except);
        self.addop_j(Opcode::END_ASYNC_FOR, send, loc);
        Ok(())
    }

    /// `push_inlined_comprehension_state`: `_PyCompile_TweakInlinedComprehensionScopes` then
    /// `codegen_push_inlined_comprehension_locals`.
    fn push_inlined_comprehension_state(&mut self, loc: Loc, comp: ScopeId) -> R<InlinedState> {
        let mut state = InlinedState::default();
        self.tweak_inlined_comprehension_scopes(comp, &mut state);
        self.push_inlined_comprehension_locals(loc, comp, &mut state)?;
        Ok(state)
    }

    /// `_PyCompile_TweakInlinedComprehensionScopes`: while the comprehension compiles, its
    /// names take their in-comprehension scopes, and in non-function scopes its bound names
    /// become fast locals.
    fn tweak_inlined_comprehension_scopes(&mut self, comp: ScopeId, state: &mut InlinedState) {
        let ast = self.ast;
        let in_class_block = self.in_class_block() && self.u().in_inlined_comp == 0;
        self.um().in_inlined_comp += 1;
        let function_like = function_like(self.ste().kind);
        let table = self.table;
        for symbol in table[comp].symbols() {
            let name = symbol.name;
            let scope = symbol.scope;
            let inner = Sym {
                flags: symbol.flags,
                scope: Some(scope),
            };
            let outer = self.symbol_of(self.u(), name);
            let outsc = outer.scope;
            if (Some(scope) != outsc
                && scope != SymbolScope::Free
                && !(scope == SymbolScope::Cell && outsc == Some(SymbolScope::Free)))
                || in_class_block
            {
                state.temp_symbols.push((name, outer));
                self.um().overrides.insert(name, inner);
            }
            let binds = symbol.flags.contains(SymbolFlags::DEF_LOCAL)
                && !symbol.flags.contains(SymbolFlags::DEF_NONLOCAL);
            if (binds || in_class_block) && !function_like {
                let fasthidden = &mut self.um().metadata.fasthidden;
                let text = &ast[name];
                if fasthidden.get(text).copied() != Some(true) {
                    fasthidden.insert(text.into(), true);
                    state.fast_hidden.push(name);
                }
            }
        }
    }

    /// `codegen_push_inlined_comprehension_locals`: saves the outer values of the names the
    /// comprehension binds and installs the handler that restores them.
    fn push_inlined_comprehension_locals(
        &mut self,
        loc: Loc,
        comp: ScopeId,
        state: &mut InlinedState,
    ) -> R {
        let ast = self.ast;
        // Computed after the tweak entered the comprehension, as CPython does.
        let in_class_block = self.in_class_block() && self.u().in_inlined_comp == 0;
        let table = self.table;
        for symbol in table[comp].symbols() {
            let name = symbol.name;
            let outsc = self.symbol_of(self.u(), name).scope;
            let binds = symbol.flags.contains(SymbolFlags::DEF_LOCAL)
                && !symbol.flags.contains(SymbolFlags::DEF_NONLOCAL);
            if binds || in_class_block {
                let text = &ast[name];
                self.addop_name(
                    NameOp::Op(Opcode::LOAD_FAST_AND_CLEAR),
                    Dict::Varnames,
                    text,
                    loc,
                );
                if symbol.scope == SymbolScope::Cell {
                    let dict = if outsc == Some(SymbolScope::Free) {
                        Dict::Freevars
                    } else {
                        Dict::Cellvars
                    };
                    self.addop_name(NameOp::Op(Opcode::MAKE_CELL), dict, text, loc);
                }
                state.pushed_locals.push(name);
            }
        }
        if !state.pushed_locals.is_empty() {
            self.addop_i(Opcode::SWAP, state.pushed_locals.len() as i32 + 1, loc);
            let cleanup = self.new_label();
            state.cleanup = Some(cleanup);
            self.push_fblock(
                loc,
                FBlockType::InlinedComprehension,
                cleanup,
                Label::NONE,
                FBlockDatum::None,
            )?;
            self.addop_j(Opcode::SETUP_FINALLY, cleanup, loc);
        }
        Ok(())
    }

    /// `restore_inlined_comprehension_locals`.
    fn restore_inlined_comprehension_locals(&mut self, loc: Loc, state: &InlinedState) {
        let ast = self.ast;
        self.addop_i(Opcode::SWAP, state.pushed_locals.len() as i32 + 1, loc);
        for &name in state.pushed_locals.iter().rev() {
            self.addop_name(
                NameOp::Op(Opcode::STORE_FAST_MAYBE_NULL),
                Dict::Varnames,
                &ast[name],
                loc,
            );
        }
    }

    /// `pop_inlined_comprehension_state`: `codegen_pop_inlined_comprehension_locals` then
    /// `_PyCompile_RevertInlinedComprehensionScopes`.
    fn pop_inlined_comprehension_state(&mut self, loc: Loc, state: InlinedState) {
        if let Some(cleanup) = state.cleanup {
            self.addop(Opcode::POP_BLOCK, Loc::NONE);
            self.pop_fblock(FBlockType::InlinedComprehension, cleanup);
            let end = self.new_label();
            self.addop_j(Opcode::JUMP_NO_INTERRUPT, end, Loc::NONE);
            self.use_label(cleanup);
            self.addop_i(Opcode::SWAP, 2, Loc::NONE);
            self.addop(Opcode::POP_TOP, Loc::NONE);
            self.restore_inlined_comprehension_locals(loc, &state);
            self.addop_i(Opcode::RERAISE, 0, Loc::NONE);
            self.use_label(end);
            self.restore_inlined_comprehension_locals(loc, &state);
        }
        let ast = self.ast;
        let u = self.um();
        u.in_inlined_comp -= 1;
        for (name, outer) in state.temp_symbols {
            u.overrides.insert(name, outer);
        }
        for name in state.fast_hidden {
            u.metadata.fasthidden.insert(ast[name].into(), false);
        }
    }
}

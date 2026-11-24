//! Direct `eval(…)` calls and the code units of source compiled at run time.
//!
//! A direct eval call (`scope::EvalSite`) evaluates to
//! `Intrinsic::JsDirectEval(callee, env, …args)`. `env` is a tuple: the call site's
//! `scope::describe`d environment, then the cell of every binding it lists with a cell, in
//! order (`CELL_REF`, as a closure is built). The intrinsic runs the code when `callee` is
//! the realm's `eval` and calls `callee(…args)` otherwise.

use abi::Op;
use compiler::build::{Count, ScratchStack};
use compiler::{CodeUnit, Intrinsic};

use super::expr::Item;
use super::{Body, Cx};
use crate::CompileError;
use crate::ast::{CallArg, Expr, Span, Stmt};
use crate::scope::{self, BindingId, FuncId, ScopeTable};

impl<'a> Cx<'a> {
    /// Whether `callee` is the `eval` of a direct eval call.
    pub(crate) fn is_direct_eval(&self, callee: &Expr) -> bool {
        matches!(callee, Expr::Ident(_, span) if self.t.direct_evals.contains_key(&span.start))
    }

    /// `R[dst] = JsDirectEval(eval, env, …args)` for the direct eval call of `callee`.
    pub(crate) fn direct_eval_call(&mut self, callee: &'a Expr<'a>, args: &'a [CallArg<'a>], dst: compiler::build::Reg) {
        let t = self.t;
        let Expr::Ident(_, span) = callee else {
            unreachable!("a direct eval's callee is an identifier")
        };
        let site = &t.direct_evals[&span.start];
        let descriptor = scope::describe(t, site);
        let free = &t.funcs[site.scope].free;
        let env = self.alloc();
        let count = free.len() as u32 + 1;
        let block = self.regs().reserve(count);
        self.load_str(block, &descriptor);
        for (index, &binding) in free.iter().enumerate() {
            let slot = block.offset(index as u32 + 1);
            match self.cell_of(binding) {
                Some(cell) => {
                    self.e().ad(Op::CELL_REF, slot, cell);
                }
                None => {
                    let name = &t.bindings[binding].name;
                    self.fail(
                        format!("internal error: no cell for `{name}` at a direct eval"),
                        *span,
                    );
                }
            }
        }
        self.e().abc(Op::BUILD_TUPLE, env, block, Count(count));
        self.regs().release_to(block);
        let window = self.regs().open_call();
        self.load_const(
            window.callee(),
            compiler::Constant::Intrinsic(Intrinsic::JsDirectEval),
        );
        let items = Self::items_of(&[Item::Expr(callee), Item::Reg(env)], args);
        self.finish_plain_call(window, &items, dst);
        self.free_reg(env);
    }
}

/// Compiles the analyzed eval code `body` (statements of the eval body scope `func` in
/// `table`, parsed from `source`) to its code unit, named `<eval>`. `home` is the home
/// object `super` uses. `strict` is the eval code's own strictness, read from the directive
/// prologue before the completion rewrite wrapped it in a store.
pub(crate) fn compile_eval_unit(
    body: &[Stmt],
    table: &ScopeTable,
    func: FuncId,
    home: Option<BindingId>,
    source: &str,
    filename: &str,
    strict: bool,
) -> Result<CodeUnit, CompileError> {
    let mut cx = Cx {
        t: table,
        source,
        filename,
        lower_callable_source: false,
        commonjs: false,
        esm: false,
        base_strict: strict,
        active: None,
        cells: vec![(FuncId::MAX, compiler::CellIdx::new(0)); table.capture_count as usize],
        outer_cells: Vec::new(),
        scratch: ScratchStack::default(),
        error: None,
        classes: home.into_iter().collect(),
        lazy: None,
        root_nested: false,
        root_qualname: None,
    };
    let unit = cx.compile_unit(
        func,
        "<eval>",
        Body::Function { head: super::FunctionHead::Function(None), params: &[], body },
        Span::new(0, 0, 1, 1),
    );
    match cx.error {
        Some(error) => Err(error),
        None => Ok(unit),
    }
}

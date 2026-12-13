//! Source compiled at run time: `eval` code and `Function` constructor bodies.
//!
//! Dynamic source is always `JavaScript` (`TypeScript` syntax in it is a syntax error) with
//! the script goal, compiled with the same strict semantics as every other unit. The code
//! compiles to the body of an arrow-like function nested in its environment (see
//! `scope::analyze_eval`): the runtime creates that function with the environment cells
//! [`EvalCode::cells`] selects as its closure and calls it with no arguments. It returns
//! the completion value of the statement list, as `eval` reports it.
//!
//! - Direct eval code runs in the environment its call site described
//!   (`scope::describe`): every binding visible at the call, `this`, `arguments` and the
//!   home object of `super`.
//! - Indirect eval code and `Function` code run in the global environment
//!   ([`GLOBAL_ENVIRONMENT`], whose one cell holds the global `this`). Unless the eval code
//!   starts with a `"use strict"` directive, its top-level `var` and function declarations
//!   are properties of the global object ([`EvalCode::global_vars`]).

use std::rc::Rc;

use bumpalo::collections::Vec as BumpVec;
use compiler::CodeUnit;

use crate::ast::{
    AssignOp, AssignTarget, Expr, Pattern, Program, Span, Stmt, TypeHint, VarDeclarator, VarKind,
};
use crate::scope::{self, Outer};
use crate::{CompileError, Dialect, Mode, codegen, parser};
use parser::ParseArena;

/// The file name of dynamically compiled code.
pub const FILENAME: &str = "<eval>";

/// The environment of indirect eval and `Function` code: one cell, holding the global
/// object as `this`, outside any function.
///
/// (The flags line: inside a function, then the `new.target`, `this`, `arguments` and home
/// entries.)
pub const GLOBAL_ENVIRONMENT: &str = "0\t-\t0\t-\t-\n0\tt\t-\t-\t0\tthis\n";

/// Where dynamic code runs.
#[derive(Clone, Copy, Debug)]
pub enum Scope<'e> {
    /// Direct eval code, in the environment its call site described.
    Direct(&'e str),
    /// Indirect eval code, in [`GLOBAL_ENVIRONMENT`].
    Global,
}

/// Compiled dynamic code.
#[derive(Debug)]
pub struct EvalCode {
    /// The body unit: called with no arguments, it returns the completion value.
    pub unit: CodeUnit,
    /// For each closure entry of the unit, the index of the environment cell it receives.
    pub cells: Vec<u32>,
    /// The global object properties the code declares with `var` or `function`: those it
    /// lacks are defined as `undefined` before the body runs.
    pub global_vars: Vec<Rc<str>>,
    /// Persistent top-level lexical declarations of a Script, with `true` for `const`.
    pub global_lexicals: Vec<(Rc<str>, bool)>,
}

/// Compiles eval code `source` for `scope`.
///
/// # Errors
/// A syntax error in `source` (including `TypeScript` syntax), or a malformed environment.
pub fn compile_eval(source: &str, scope: Scope<'_>) -> Result<EvalCode, CompileError> {
    let arena = crate::ParseScratch::new(source.len());
    let program = parser::parse(source, &arena, Mode::Script, Dialect::JavaScript)?;
    let (environment, global) = match scope {
        Scope::Direct(environment) => (environment, false),
        Scope::Global => (GLOBAL_ENVIRONMENT, !codegen::has_use_strict(source, program.body)),
    };
    compile_program(program, source, &arena, environment, global, None)
}

/// Compiles a `node:vm` Script without running it. Unlike indirect eval, a Script
/// introduces global declarations even in strict mode and keeps lexical declarations
/// in the context's declarative environment.
pub fn compile_script(source: &str, filename: &str) -> Result<(EvalCode, bool), CompileError> {
    let arena = crate::ParseScratch::new(source.len());
    let program = parser::parse(source, &arena, Mode::Script, Dialect::JavaScript)?;
    let strict = codegen::has_use_strict(source, program.body);
    let code = compile_program(program, source, &arena, GLOBAL_ENVIRONMENT, true, Some(filename))?;
    Ok((code, strict))
}

/// Compiles the function `CreateDynamicFunction` makes from the parameter text `params`
/// and the body text `body`.
///
/// Code for the global environment whose completion value is the function, named
/// `anonymous`, with source text `function anonymous(<params>\n) {\n<body>\n}`.
///
/// Each part must parse alone (as the parameters of a function with an empty body, and as
/// the body of a function without parameters) so that neither closes the other early.
///
/// # Errors
/// A syntax error in either part or in the whole function.
pub fn compile_function(params: &str, body: &str) -> Result<EvalCode, CompileError> {
    compile_function_kind("function", params, body)
}

/// [`compile_function`] for the function kind `keyword` spells: `function`, `function*`
/// (`GeneratorFunction`), `async function` (`AsyncFunction`) or `async function*`
/// (`AsyncGeneratorFunction`), compiling `keyword anonymous(params\n) {\nbody\n}`.
pub fn compile_function_kind(keyword: &str, params: &str, body: &str) -> Result<EvalCode, CompileError> {
    let wrap = |params: &str, body: &str| format!("({keyword} anonymous({params}\n) {{\n{body}\n}})");
    let mut arena = crate::ParseScratch::new(params.len().saturating_add(body.len()));
    function_expression(&wrap(params, ""), &arena)?;
    function_expression(&wrap("", body), &arena)?;
    arena.reset();
    let source = wrap(params, body);
    let mut program = function_expression(&source, &arena)?;
    if let [Stmt::Expr(Expr::FuncExpr(func), span)] = program.body {
        // `anonymous` is the function's name, not a binding its body sees.
        let mut func = **func;
        func.name = None;
        program.body = arena.alloc_slice_copy(&[Stmt::Expr(Expr::FuncExpr(arena.alloc(func)), *span)]);
    }
    let mut code = compile_program(program, &source, &arena, GLOBAL_ENVIRONMENT, false, None)?;
    if let Some(function) = code.unit.children.first_mut() {
        function.name = "anonymous".into();
        function.qualname = "anonymous".into();
    }
    Ok(code)
}

/// Parses `source`, which must be exactly one parenthesized function expression.
fn function_expression<'a>(source: &'a str, arena: &'a ParseArena) -> Result<Program<'a>, CompileError> {
    let program = parser::parse(source, arena, Mode::Script, Dialect::JavaScript)?;
    let end = source.len() as u32 - 1;
    match program.body {
        [Stmt::Expr(Expr::FuncExpr(func), _)] if func.span.start == 1 && func.span.end == end => {
            Ok(program)
        }
        _ => Err(CompileError::new("Function arguments or body do not form a function", 1, 1)),
    }
}

fn compile_program<'a>(
    mut program: Program<'a>,
    source: &str,
    arena: &'a ParseArena,
    environment: &str,
    global_vars: bool,
    script_filename: Option<&str>,
) -> Result<EvalCode, CompileError> {
    let outer: Outer = scope::parse_outer(environment)
        .ok_or_else(|| CompileError::new("internal compiler error: malformed eval environment", 1, 1))?;
    // Read the strictness before the completion rewrite turns the leading directive into a
    // store; a direct eval's caller's strictness is not carried into the code unit.
    let strict = codegen::has_use_strict(source, program.body);
    let mut completion = Completion {
        next: source.len() as u32 + 1,
        arena,
    };
    program.body = completion.body(program.body);
    let analysis = scope::analyze_eval(&program, &outer, global_vars, script_filename.is_some())?;
    let unit = codegen::dynamic::compile_eval_unit(
        program.body,
        &analysis.table,
        analysis.body,
        analysis.home,
        source,
        script_filename.unwrap_or(FILENAME),
        strict,
    )?;
    let unit = crate::verified(unit)?;
    Ok(EvalCode {
        unit,
        cells: analysis.cells,
        global_vars: analysis.global_vars,
        global_lexicals: analysis.global_lexicals,
    })
}

/// The hidden variable holding the completion value.
const COMPLETION: &str = ".completion";

/// Rewrites a statement list to track its completion value in [`COMPLETION`]: each
/// expression statement stores its value, and each statement whose completion is
/// `UpdateEmpty(…, undefined)` (`if`, loops, `switch`, `try`) first stores `undefined`,
/// so an empty result leaves `undefined` and a value its body produces replaces it. A
/// `finally` block's normal completion is discarded, so it is left alone. Synthesized
/// nodes get spans past the end of the source, unique among the tree's keys.
struct Completion<'a> {
    next: u32,
    arena: &'a ParseArena,
}

impl<'a> Completion<'a> {
    const fn span(&mut self, at: Span) -> Span {
        let span = Span::new(self.next, self.next, at.line, at.col);
        self.next += 1;
        span
    }

    /// `var .completion;`, the rewritten statements, `return .completion;`.
    fn body(&mut self, stmts: &[Stmt<'a>]) -> &'a [Stmt<'a>] {
        let start = Span::new(0, 0, 1, 1);
        let end = stmts.last().map_or(start, Stmt::span);
        let name = self.span(start);
        let decl = self.span(start);
        let mut body = BumpVec::new_in(self.arena);
        body.push(Stmt::VarDecl {
            kind: VarKind::Var,
            decls: self.arena.alloc_slice_copy(&[VarDeclarator {
                pat: Pattern::Ident(COMPLETION, name),
                init: None,
                type_hint: TypeHint::Unknown,
                span: name,
            }]),
            span: decl,
        });
        self.extend_list(&mut body, stmts);
        let value = Expr::Ident(COMPLETION, self.span(end));
        let ret = self.span(end);
        body.push(Stmt::Return(Some(value), ret));
        body.into_bump_slice()
    }

    /// `.completion = value`.
    fn store(&mut self, value: Expr<'a>, at: Span) -> Expr<'a> {
        // A store to a name would name an anonymous function or class after it.
        let value = match value {
            Expr::FuncExpr(_) | Expr::Arrow { .. } | Expr::ClassExpr(_) => {
                let undefined = Expr::Undefined(self.span(at));
                Expr::Sequence(self.arena.alloc_slice_copy(&[undefined, value]), self.span(at))
            }
            value => value,
        };
        let target = self.span(at);
        Expr::Assign {
            op: AssignOp::Assign,
            left: self.arena.alloc(AssignTarget::Ident(COMPLETION, target)),
            right: self.arena.alloc(value),
            span: self.span(at),
        }
    }

    /// `.completion = undefined;`
    fn reset(&mut self, at: Span) -> Stmt<'a> {
        let undefined = Expr::Undefined(self.span(at));
        let store = self.store(undefined, at);
        Stmt::Expr(store, self.span(at))
    }

    fn list(&mut self, stmts: &[Stmt<'a>]) -> &'a [Stmt<'a>] {
        let mut out = BumpVec::with_capacity_in(stmts.len(), self.arena);
        self.extend_list(&mut out, stmts);
        out.into_bump_slice()
    }

    fn extend_list(&mut self, out: &mut BumpVec<'a, Stmt<'a>>, stmts: &[Stmt<'a>]) {
        for &stmt in stmts {
            if resets(&stmt) {
                out.push(self.reset(stmt.span()));
                out.push(self.compound(stmt));
            } else {
                out.push(self.simple(stmt));
            }
        }
    }

    /// A statement in a single-statement position (`if` branch, loop body).
    fn child(&mut self, stmt: &'a Stmt<'a>) -> &'a Stmt<'a> {
        if resets(stmt) {
            let at = stmt.span();
            let reset = self.reset(at);
            let compound = self.compound(*stmt);
            self.arena.alloc(Stmt::Block(self.arena.alloc_slice_copy(&[reset, compound]), self.span(at)))
        } else {
            self.arena.alloc(self.simple(*stmt))
        }
    }

    fn simple(&mut self, stmt: Stmt<'a>) -> Stmt<'a> {
        match stmt {
            Stmt::Expr(expr, span) => {
                let store = self.store(expr, span);
                Stmt::Expr(store, span)
            }
            Stmt::Block(body, span) => Stmt::Block(self.list(body), span),
            Stmt::Labeled { label, body, span } => Stmt::Labeled {
                label,
                body: self.child(body),
                span,
            },
            stmt => stmt,
        }
    }

    /// A statement [`resets`] holds, its parts rewritten (the reset itself is the caller's).
    fn compound(&mut self, stmt: Stmt<'a>) -> Stmt<'a> {
        match stmt {
            Stmt::Labeled { label, body, span } => Stmt::Labeled {
                label,
                body: self.arena.alloc(self.compound(*body)),
                span,
            },
            Stmt::If {
                test,
                consequent,
                alternate,
                span,
            } => Stmt::If {
                test,
                consequent: self.child(consequent),
                alternate: alternate.map(|alternate| self.child(alternate)),
                span,
            },
            Stmt::While { test, body, span } => Stmt::While {
                test,
                body: self.child(body),
                span,
            },
            Stmt::DoWhile { body, test, span } => Stmt::DoWhile {
                body: self.child(body),
                test,
                span,
            },
            Stmt::For {
                init,
                test,
                update,
                body,
                span,
            } => Stmt::For {
                init,
                test,
                update,
                body: self.child(body),
                span,
            },
            Stmt::ForIn {
                left,
                right,
                body,
                span,
            } => Stmt::ForIn {
                left,
                right,
                body: self.child(body),
                span,
            },
            Stmt::ForOf {
                is_await,
                left,
                right,
                body,
                span,
            } => Stmt::ForOf {
                is_await,
                left,
                right,
                body: self.child(body),
                span,
            },
            Stmt::Switch {
                discriminant,
                cases,
                span,
            } => Stmt::Switch {
                discriminant,
                cases: self.arena.alloc_slice_fill_iter(cases.iter().map(|case| crate::ast::SwitchCase {
                    body: self.list(case.body),
                    ..*case
                })),
                span,
            },
            Stmt::Try {
                block,
                handler,
                finalizer,
                span,
            } => Stmt::Try {
                block: self.list(block),
                handler: handler.map(|mut handler| {
                    handler.body = self.list(handler.body);
                    handler
                }),
                finalizer,
                span,
            },
            stmt => stmt,
        }
    }
}

/// Whether `stmt`'s completion is `UpdateEmpty(…, undefined)` (through labels).
fn resets(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Labeled { body, .. } => resets(body),
        Stmt::If { .. }
        | Stmt::While { .. }
        | Stmt::DoWhile { .. }
        | Stmt::For { .. }
        | Stmt::ForIn { .. }
        | Stmt::ForOf { .. }
        | Stmt::Switch { .. }
        | Stmt::Try { .. } => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use compiler::{CodeUnit, Constant, Intrinsic};

    use super::{Scope, compile_eval, compile_function};
    use crate::scope::{self, BindKind};
    use crate::{Dialect, Mode};

    fn uses(unit: &CodeUnit, intrinsic: Intrinsic) -> bool {
        unit.consts
            .iter()
            .any(|constant| matches!(constant, Constant::Intrinsic(own) if *own == intrinsic))
            || unit.children.iter().any(|child| uses(child, intrinsic))
    }

    fn module(source: &str) -> CodeUnit {
        crate::compile(source, "m.js", Mode::Module, Dialect::JavaScript).expect("compiles")
    }

    /// Only a non-optional call of the unshadowed name `eval` is direct.
    #[test]
    fn direct_eval_sites() {
        assert!(uses(&module("function f(s) { let x = 1; return eval(s); }"), Intrinsic::JsDirectEval));
        assert!(uses(&module("eval(...['1'], 2);"), Intrinsic::JsDirectEval));
        for indirect in [
            "(0, eval)('1');",
            "eval?.('1');",
            "const e = eval; e('1');",
            "globalThis.eval('1');",
            "eval`1`;",
            "function f(e) { const eval2 = e; return eval2('1'); }",
        ] {
            assert!(!uses(&module(indirect), Intrinsic::JsDirectEval), "{indirect}");
        }
    }

    /// A direct eval site describes every visible binding, `this` and `arguments`, and the
    /// eval code compiled for that description takes exactly the cells it uses.
    #[test]
    fn direct_environment() {
        let source = "const k = 1; function f(a) { let b = 2; { let shadow = 3; return eval(a); } }";
        let arena = crate::parser::ParseArena::new();
        let program = crate::parser::parse(source, &arena, Mode::Module, Dialect::JavaScript).expect("parses");
        let table = scope::analyze(&program, Mode::Module).expect("analyzes");
        assert_eq!(table.direct_evals.len(), 1);
        let site = table.direct_evals.values().next().expect("one site");
        let description = scope::describe(&table, site);
        let outer = scope::parse_outer(&description).expect("round trips");
        let names: Vec<&str> = outer
            .entries
            .iter()
            .filter(|entry| entry.visible)
            .map(|entry| &*entry.name)
            .collect();
        for name in ["a", "b", "f", "k", "shadow"] {
            assert!(names.contains(&name), "{name} in {names:?}");
        }
        let this = outer.this.expect("a function's this");
        assert_eq!(outer.entries[this].kind, BindKind::This);
        assert!(outer.arguments.is_some());
        assert!(outer.in_function);
        let new_target = outer.new_target.expect("a constructible function's new.target");
        assert_eq!(outer.entries[new_target].kind, BindKind::Hidden);
        let code = compile_eval("b + shadow", Scope::Direct(&description)).expect("compiles");
        assert_eq!(code.cells.len(), 2);
        let code = compile_eval("1", Scope::Direct(&description)).expect("compiles");
        assert!(code.cells.is_empty());
    }

    /// Dynamic source is `JavaScript` and must parse as a whole.
    #[test]
    fn syntax_errors() {
        for source in ["let x: number = 1", "return 1", "import x from 'y'", "let x = ;"] {
            assert!(compile_eval(source, Scope::Global).is_err(), "{source}");
        }
        for (params, body) in [
            ("a) { return 1; } (function (", ""),
            ("/*", "*/ return 1"),
            ("", "}); (function () {"),
            ("a b", ""),
            ("x: number", "return x"),
        ] {
            assert!(compile_function(params, body).is_err(), "{params:?} {body:?}");
        }
        let function = compile_function("a, b = 2", "return a + b").expect("compiles");
        assert_eq!(&*function.unit.children[0].name, "anonymous");
    }

    /// Non-strict indirect eval code declares its top-level `var`s and functions on the
    /// global object; lexical declarations and strict code keep theirs.
    #[test]
    fn global_declarations() {
        let code = compile_eval("var a = 1; let b; function c() {} { var d; }", Scope::Global)
            .expect("compiles");
        let mut names: Vec<&str> = code.global_vars.iter().map(|name| &**name).collect();
        names.sort_unstable();
        assert_eq!(names, ["a", "c", "d"]);
        let strict = compile_eval("'use strict'; var a = 1;", Scope::Global).expect("compiles");
        assert!(strict.global_vars.is_empty());
    }
}

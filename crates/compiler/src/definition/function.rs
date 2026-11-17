//! `def`, `async def` and `lambda` (codegen.md §2.2.7, §2.4.1, §2.4.2, §2.4.4, §2.4.5).
//!
//! CPython's order of evaluation: decorators (outermost first), positional defaults,
//! keyword-only defaults, the `__annotate__` function, the function object; then the
//! decorators are applied innermost first and the result is bound. Each decorator is
//! evaluated into the callee slot of its own call window, each window opened above the
//! reserved argument slot of the previous one, so finishing the windows innermost first
//! applies them. Generator, coroutine and async-generator bodies need nothing here: the
//! symbol table's flags make the code resumable and the core emits `RESUME`.

use abi::Op;
use frontend::ast::{Arguments, Expr, ExprId, List, Name, PyStr, Stmt, StmtId, TypeParam};
use frontend::scope::ScopeKey;
use frontend::token::Span;

use super::annotate::function_annotations;
use super::docstring::doc_constant;
use super::{namespace, type_params};
use crate::closure::{FunctionBuilder, FunctionInput};
use crate::code::{CodeUnit, Constant};
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::operand::{Count, Reg};
use crate::regs::CallWindow;
use crate::{expr, stmt};

/// The type-parameter scope's parameter receiving the positional defaults.
const DEFAULTS: &str = ".defaults";
/// The type-parameter scope's parameter receiving the keyword-only defaults.
const KWDEFAULTS: &str = ".kwdefaults";

/// The parts of a `def` or `async def` statement.
#[derive(Clone, Copy, Debug)]
struct Def {
    name: Name,
    args: Arguments,
    body: List<StmtId>,
    decorators: List<ExprId>,
    type_params: List<TypeParam>,
}

impl Def {
    fn of(cx: &Compiler<'_>, stmt: StmtId) -> Self {
        let ast = cx.ast;
        match ast[stmt] {
            Stmt::FunctionDef {
                name,
                args,
                body,
                decorator_list,
                type_params,
                ..
            }
            | Stmt::AsyncFunctionDef {
                name,
                args,
                body,
                decorator_list,
                type_params,
                ..
            } => Self {
                name,
                args: ast[args],
                body,
                decorators: decorator_list,
                type_params,
            },
            other => panic!("{other:?} is not a def"),
        }
    }
}

/// A decorator evaluated into the callee slot of its call window, its argument slot
/// reserved for the decorated value.
#[derive(Debug)]
pub struct Decorator {
    call: CallWindow,
    argument: Reg,
    span: Span,
}

/// `def` or `async def`: the function object, decorated, bound to its name.
pub fn function_def(cx: &mut Compiler<'_>, stmt: StmtId) {
    let ast = cx.ast;
    let def = Def::of(cx, stmt);
    let decorators = open_decorators(cx, def.decorators);
    let function = if def.type_params.is_empty() {
        plain(cx, stmt, def)
    } else {
        generic(cx, stmt, def)
    };
    let function = apply_decorators(cx, decorators, function);
    let location = cx.set_location(ast.span(stmt));
    cx.store_name(def.name, function);
    cx.restore_location(location);
}

/// `lambda`: a function whose body returns one expression; defaults as for `def`, no
/// annotations, no docstring.
pub fn lambda(cx: &mut Compiler<'_>, id: ExprId) -> ExprDesc {
    let ast = cx.ast;
    let Expr::Lambda { args, body } = ast[id] else {
        panic!("{:?} is not a lambda", ast[id]);
    };
    let location = cx.set_location(ast.span(id));
    let mut function = cx.begin_function();
    default_inputs(cx, &mut function, ast[args]);
    let code = cx.nested_unit(ScopeKey::Lambda(id), |cx| {
        cx.set_location(ast.span(body));
        let value = expr::expr(cx, body);
        cx.return_value(value);
    });
    let function = cx.finish_function(function, code);
    cx.restore_location(location);
    function
}

/// Evaluates `decorators` in source order, each into the callee slot of a new call window.
pub fn open_decorators(cx: &mut Compiler<'_>, decorators: List<ExprId>) -> Vec<Decorator> {
    let ast = cx.ast;
    ast[decorators]
        .iter()
        .map(|&decorator| {
            let mut call = cx.open_call();
            expr::expr_to(cx, decorator, call.callee());
            let argument = cx.call_arg(&mut call);
            Decorator {
                call,
                argument,
                span: ast.span(decorator),
            }
        })
        .collect()
}

/// Calls the decorators opened by [`open_decorators`] on `value`, innermost first; each call
/// carries its decorator's position.
pub fn apply_decorators(
    cx: &mut Compiler<'_>,
    decorators: Vec<Decorator>,
    value: ExprDesc,
) -> ExprDesc {
    decorators
        .into_iter()
        .rev()
        .fold(value, |value, decorator| {
            cx.materialize_reg(value, decorator.argument);
            let location = cx.set_location(decorator.span);
            let decorated = cx.finish_call(decorator.call, &[]);
            cx.restore_location(location);
            decorated
        })
}

/// A function without type parameters: `MAKE_FUNCTION` with its defaults and annotations.
fn plain(cx: &mut Compiler<'_>, stmt: StmtId, def: Def) -> ExprDesc {
    let mut function = cx.begin_function();
    default_inputs(cx, &mut function, def.args);
    annotate_input(cx, &mut function, stmt);
    let code = body_code(cx, stmt, def.body);
    cx.finish_function(function, code)
}

/// A generic function: its `TypeParams` unit, called at once with the defaults evaluated
/// here, creates the type parameters and returns the function.
///
/// The unit takes one argument per parameter the symbol table gave it, in order: `.defaults`
/// (always present, as in CPython; `None` when the function has no positional defaults) and
/// `.kwdefaults` (only when some keyword-only parameter has a default).
fn generic(cx: &mut Compiler<'_>, stmt: StmtId, def: Def) -> ExprDesc {
    let ast = cx.ast;
    let symbols = cx.symbols;
    let scope = symbols
        .scope_for(ScopeKey::TypeParams(stmt))
        .expect("a generic def has a type-parameter scope");
    let mut call = cx.open_call();
    for &parameter in &symbols[scope].varnames {
        let slot = cx.call_arg(&mut call);
        match &ast[parameter] {
            DEFAULTS if def.args.defaults.is_empty() => cx.materialize_reg(ExprDesc::None, slot),
            DEFAULTS => {
                let defaults = expr::tuple_of(cx, def.args.defaults);
                cx.materialize_reg(defaults, slot);
            }
            KWDEFAULTS => kw_defaults(cx, def.args, slot),
            other => panic!("unexpected parameter `{other}` of a type-parameter scope"),
        }
    }
    let function = cx.begin_function();
    let code = cx.nested_unit(ScopeKey::TypeParams(stmt), |cx| generic_body(cx, stmt, def));
    let generic = cx.finish_function(function, code);
    cx.materialize_reg(generic, call.callee());
    cx.finish_call(call, &[])
}

/// The body of a generic function's `TypeParams` unit.
///
/// ```text
/// … each type parameter created and bound (type_params::declare) …
/// MAKE_FUNCTION f, <code>, spec{[DEFAULTS|KWDEFAULTS|]ANNOTATE?|TYPE_PARAMS}
/// RETURN f
/// ```
fn generic_body(cx: &mut Compiler<'_>, stmt: StmtId, def: Def) {
    let ast = cx.ast;
    cx.set_location(ast.span(stmt));
    type_params::declare(cx, stmt, def.type_params);
    let mut function = cx.begin_function();
    if !def.args.defaults.is_empty() {
        let slot = cx.function_input(&mut function, FunctionInput::Defaults);
        let defaults = load_hidden(cx, DEFAULTS);
        cx.materialize_reg(defaults, slot);
    }
    if has_kw_defaults(cx, def.args) {
        let slot = cx.function_input(&mut function, FunctionInput::KwDefaults);
        let kw_defaults = load_hidden(cx, KWDEFAULTS);
        cx.materialize_reg(kw_defaults, slot);
    }
    annotate_input(cx, &mut function, stmt);
    let slot = cx.function_input(&mut function, FunctionInput::TypeParams);
    let params = type_params::tuple(cx, def.type_params);
    cx.materialize_reg(params, slot);
    let code = body_code(cx, stmt, def.body);
    let made = cx.finish_function(function, code);
    cx.return_value(made);
}

/// Loads a parameter the symbol table made up (`.defaults`, `.kwdefaults`).
fn load_hidden(cx: &mut Compiler<'_>, text: &str) -> ExprDesc {
    let name = namespace::synthetic(cx, text);
    cx.load_name(name)
}

/// The `Defaults` and `KwDefaults` inputs of a `def` or `lambda`, when present.
fn default_inputs(cx: &mut Compiler<'_>, function: &mut FunctionBuilder, args: Arguments) {
    if !args.defaults.is_empty() {
        let slot = cx.function_input(function, FunctionInput::Defaults);
        let defaults = expr::tuple_of(cx, args.defaults);
        cx.materialize_reg(defaults, slot);
    }
    if has_kw_defaults(cx, args) {
        let slot = cx.function_input(function, FunctionInput::KwDefaults);
        kw_defaults(cx, args, slot);
    }
}

/// Whether some keyword-only parameter has a default.
fn has_kw_defaults(cx: &Compiler<'_>, args: Arguments) -> bool {
    cx.ast[args.kw_defaults].iter().any(Option::is_some)
}

/// The dict of keyword-only defaults into `dst`: keys are the (mangled) parameter names, in
/// parameter order, each value evaluated after its key.
fn kw_defaults(cx: &mut Compiler<'_>, args: Arguments, dst: Reg) {
    let ast = cx.ast;
    let defaulted: Vec<(Name, ExprId)> = ast[args.kwonlyargs]
        .iter()
        .zip(&ast[args.kw_defaults])
        .filter_map(|(parameter, default)| default.map(|default| (parameter.arg, default)))
        .collect();
    let count = u32::try_from(defaulted.len()).expect("parameter counts fit u32");
    let pairs = cx.regs().reserve(2 * count);
    for (index, (name, default)) in (0..).zip(defaulted) {
        let key = cx.mangled(name);
        let key = cx.constant(Constant::str(PyStr::new(&key)));
        cx.materialize_reg(key, pairs.offset(2 * index));
        expr::expr_to(cx, default, pairs.offset(2 * index + 1));
    }
    cx.emit().abc(Op::BUILD_DICT, dst, pairs, Count(count));
    cx.regs().release_to(pairs);
}

/// The `Annotate` input: the `__annotate__` function, when anything is annotated.
fn annotate_input(cx: &mut Compiler<'_>, function: &mut FunctionBuilder, stmt: StmtId) {
    let Some(code) = function_annotations(cx, stmt) else {
        return;
    };
    let slot = cx.function_input(function, FunctionInput::Annotate);
    let annotate = cx.begin_function();
    let annotate = cx.finish_function(annotate, code);
    cx.materialize_reg(annotate, slot);
}

/// The code of a `def` body; a leading string literal is the docstring, which the body does
/// not lower (at `-OO` it lowers as a constant expression statement, as in CPython).
fn body_code(cx: &mut Compiler<'_>, stmt: StmtId, body: List<StmtId>) -> CodeUnit {
    cx.nested_unit(ScopeKey::Function(stmt), |cx| {
        let docstring = cx.docstring(body);
        if let Some((_, doc)) = docstring {
            let doc = doc_constant(cx, doc);
            cx.set_docstring(doc);
        }
        stmt::unit_body(cx, body, docstring.is_some());
    })
}

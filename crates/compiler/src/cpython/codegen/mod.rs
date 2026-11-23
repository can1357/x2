//! AST to instruction sequence: a port of `Python/codegen.c`, the code-unit machinery of
//! `Python/compile.c` (units, scopes, names, constants, frame blocks) and the parts of
//! `Python/ast_preprocess.c` that change bytecode, for function-like scopes (ADR 0181).
//!
//! CPython compiles a module top-down and builds a function's code object when it meets the
//! `def`. Here the target scope is compiled directly: its enclosing scopes are stacked as empty
//! units first ([`Codegen::enter_ancestors`]), so qualified names, name mangling and lookups see
//! what CPython's compiler stack holds at that point. `ast_preprocess.c`'s rewrites (`__debug__`
//! folding, `%`-format to f-string, docstring removal at `-OO`) are applied where the code
//! generator inspects the tree, without copying it.

mod call;
mod class;
mod comprehension;
mod expr;
mod generic;
mod pattern;
mod stmt;
mod unit;
mod unparse;

use frontend::ast::{
    Ast, ConstId, Constant, Expr, ExprContext, ExprId, Mod, PyStr, PyString, Stmt, StmtId,
};
use frontend::scope::{ScopeFlags, ScopeId, ScopeKey, SymbolTable};
use frontend::token::Span;

use super::opcode::Opcode;
use super::seq::{Label, Loc};
use super::{CodeObject, Const, EmitError, Fold, NoFold, Options, kind};
use crate::code::Int;
use unit::{ScopeType, Unit};

/// Result of a code generation step.
type R<T = ()> = Result<T, EmitError>;

/// Oparg values the code generator uses (`pycore_opcode_utils.h`, `pycore_intrinsics.h`,
/// `opcode.h`, `ceval.h`, `pycore_ceval.h`).
mod oparg {
    /// `MAKE_FUNCTION_DEFAULTS`.
    pub const MAKE_FUNCTION_DEFAULTS: i32 = 0x01;
    /// `MAKE_FUNCTION_KWDEFAULTS`.
    pub const MAKE_FUNCTION_KWDEFAULTS: i32 = 0x02;
    /// `MAKE_FUNCTION_ANNOTATIONS`.
    pub const MAKE_FUNCTION_ANNOTATIONS: i32 = 0x04;
    /// `MAKE_FUNCTION_CLOSURE`.
    pub const MAKE_FUNCTION_CLOSURE: i32 = 0x08;
    /// `MAKE_FUNCTION_ANNOTATE`.
    pub const MAKE_FUNCTION_ANNOTATE: i32 = 0x10;

    /// `CONSTANT_ASSERTIONERROR`.
    pub const CONSTANT_ASSERTIONERROR: i32 = 0;
    /// `CONSTANT_NOTIMPLEMENTEDERROR`.
    pub const CONSTANT_NOTIMPLEMENTEDERROR: i32 = 1;
    /// `CONSTANT_BUILTIN_TUPLE`.
    pub const CONSTANT_BUILTIN_TUPLE: i32 = 2;
    /// `CONSTANT_BUILTIN_ALL`.
    pub const CONSTANT_BUILTIN_ALL: i32 = 3;
    /// `CONSTANT_BUILTIN_ANY`.
    pub const CONSTANT_BUILTIN_ANY: i32 = 4;
    /// `CONSTANT_BUILTIN_LIST`.
    pub const CONSTANT_BUILTIN_LIST: i32 = 5;
    /// `CONSTANT_BUILTIN_SET`.
    pub const CONSTANT_BUILTIN_SET: i32 = 6;

    /// `RESUME_AT_FUNC_START`.
    pub const RESUME_AT_FUNC_START: i32 = 0;
    /// `RESUME_AFTER_YIELD`.
    pub const RESUME_AFTER_YIELD: i32 = 1;
    /// `RESUME_AFTER_YIELD_FROM`.
    pub const RESUME_AFTER_YIELD_FROM: i32 = 2;
    /// `RESUME_AFTER_AWAIT`.
    pub const RESUME_AFTER_AWAIT: i32 = 3;
    /// `RESUME_AT_GEN_EXPR_START`.
    pub const RESUME_AT_GEN_EXPR_START: i32 = 4;

    /// `GET_ITER_YIELD_FROM`.
    pub const GET_ITER_YIELD_FROM: i32 = 1;

    /// `INTRINSIC_IMPORT_STAR`.
    pub const INTRINSIC_IMPORT_STAR: i32 = 2;
    /// `INTRINSIC_STOPITERATION_ERROR`.
    pub const INTRINSIC_STOPITERATION_ERROR: i32 = 3;
    /// `INTRINSIC_ASYNC_GEN_WRAP`.
    pub const INTRINSIC_ASYNC_GEN_WRAP: i32 = 4;
    /// `INTRINSIC_UNARY_POSITIVE`.
    pub const INTRINSIC_UNARY_POSITIVE: i32 = 5;
    /// `INTRINSIC_LIST_TO_TUPLE`.
    pub const INTRINSIC_LIST_TO_TUPLE: i32 = 6;
    /// `INTRINSIC_TYPEVAR`.
    pub const INTRINSIC_TYPEVAR: i32 = 7;
    /// `INTRINSIC_PARAMSPEC`.
    pub const INTRINSIC_PARAMSPEC: i32 = 8;
    /// `INTRINSIC_TYPEVARTUPLE`.
    pub const INTRINSIC_TYPEVARTUPLE: i32 = 9;
    /// `INTRINSIC_SUBSCRIPT_GENERIC`.
    pub const INTRINSIC_SUBSCRIPT_GENERIC: i32 = 10;
    /// `INTRINSIC_TYPEALIAS`.
    pub const INTRINSIC_TYPEALIAS: i32 = 11;
    /// `INTRINSIC_PREP_RERAISE_STAR` (binary).
    pub const INTRINSIC_PREP_RERAISE_STAR: i32 = 1;
    /// `INTRINSIC_TYPEVAR_WITH_BOUND` (binary).
    pub const INTRINSIC_TYPEVAR_WITH_BOUND: i32 = 2;
    /// `INTRINSIC_TYPEVAR_WITH_CONSTRAINTS` (binary).
    pub const INTRINSIC_TYPEVAR_WITH_CONSTRAINTS: i32 = 3;
    /// `INTRINSIC_SET_FUNCTION_TYPE_PARAMS` (binary).
    pub const INTRINSIC_SET_FUNCTION_TYPE_PARAMS: i32 = 4;
    /// `INTRINSIC_SET_TYPEPARAM_DEFAULT` (binary).
    pub const INTRINSIC_SET_TYPEPARAM_DEFAULT: i32 = 5;

    /// `FVC_STR`.
    pub const FVC_STR: i32 = 1;
    /// `FVC_REPR`.
    pub const FVC_REPR: i32 = 2;
    /// `FVC_ASCII`.
    pub const FVC_ASCII: i32 = 3;

    /// `SPECIAL___ENTER__`.
    pub const SPECIAL_ENTER: i32 = 0;
    /// `SPECIAL___EXIT__`.
    pub const SPECIAL_EXIT: i32 = 1;
    /// `SPECIAL___AENTER__`.
    pub const SPECIAL_AENTER: i32 = 2;
    /// `SPECIAL___AEXIT__`.
    pub const SPECIAL_AEXIT: i32 = 3;

    /// `NB_SUBSCR`.
    pub const NB_SUBSCR: i32 = 26;

    /// `_Py_ANNOTATE_FORMAT_VALUE_WITH_FAKE_GLOBALS`.
    pub const ANNOTATE_FORMAT_VALUE_WITH_FAKE_GLOBALS: i64 = 2;

    /// `_PY_STACK_USE_GUIDELINE`: above this many items, displays and calls are built
    /// incrementally.
    pub const STACK_USE_GUIDELINE: usize = 30;
    /// `CO_MAXBLOCKS`: the static block nesting limit.
    pub const CO_MAXBLOCKS: usize = 21;
    /// `CO_FUTURE_BARRY_AS_BDFL`: `from __future__ import barry_as_FLUFL`.
    pub const CO_FUTURE_BARRY_AS_BDFL: u32 = 0x40_0000;
    /// `CO_FUTURE_ANNOTATIONS`: `from __future__ import annotations`.
    pub const CO_FUTURE_ANNOTATIONS: u32 = 0x100_0000;
}

/// The name table an instruction's argument indexes (the `u_*` dict of `ADDOP_N`/`ADDOP_NAME`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dict {
    /// `u_names`.
    Names,
    /// `u_varnames`.
    Varnames,
    /// `u_cellvars`.
    Cellvars,
    /// `u_freevars`.
    Freevars,
}

/// The opcode of `codegen_addop_name`, including its pseudo-opcodes for method and `super`
/// forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameOp {
    /// A real opcode (`LOAD_ATTR` and `LOAD_SUPER_ATTR` get their shifted forms).
    Op(Opcode),
    /// `LOAD_METHOD`: `LOAD_ATTR` with the method bit.
    LoadMethod,
    /// `LOAD_SUPER_METHOD`.
    LoadSuperMethod,
    /// `LOAD_ZERO_SUPER_ATTR`.
    LoadZeroSuperAttr,
    /// `LOAD_ZERO_SUPER_METHOD`.
    LoadZeroSuperMethod,
}

/// The code generator: CPython's `struct _PyCompiler` with its unit stack.
struct Codegen<'a> {
    /// The tree.
    ast: &'a Ast,
    /// Its symbol table.
    table: &'a SymbolTable,
    /// `c_filename`.
    filename: &'a str,
    /// `c_optimize` and the `__future__` flags.
    options: Options,
    /// The runtime's constant arithmetic.
    fold: &'a mut dyn Fold,
    /// The construct that opens each scope, by scope index (the inverse of
    /// `SymbolTable::keys`).
    keys: Vec<Option<ScopeKey>>,
    /// `c_stack` plus the current unit `c->u` (last).
    units: Vec<Unit>,
}

/// Compiles the function-like scope `scope` and the scopes nested in it ([`super::emit`]).
pub(super) fn compile_scope(
    ast: &Ast,
    table: &SymbolTable,
    scope: ScopeId,
    filename: &str,
    options: Options,
    fold: &mut dyn Fold,
) -> Result<CodeObject, EmitError> {
    let future = future_from_ast(ast)?;
    let options = Options {
        future: options.future | future,
        ..options
    };
    let mut c = Codegen::new(ast, table, filename, options, fold);
    let line = table[scope].lineno;
    let target = c.keys[scope.index()];
    let inlined = table[scope].flags.contains(ScopeFlags::COMP_INLINED);
    match target {
        Some(ScopeKey::Function(s)) => {
            c.enter_ancestors(scope)?;
            c.function_body_code(s)
        }
        Some(ScopeKey::Lambda(e)) => {
            c.enter_ancestors(scope)?;
            c.lambda_code(e)
        }
        Some(ScopeKey::Comprehension(e)) if !inlined => {
            c.enter_ancestors(scope)?;
            c.comprehension_code(e)
        }
        _ => Err(unsupported(
            "a scope that is not a function, lambda or generator expression",
            line,
        )),
    }
}

/// The `(co_qualname, co_firstlineno)` of function-like scope `scope` ([`super::scope_identity`]).
pub(super) fn scope_identity(
    ast: &Ast,
    table: &SymbolTable,
    scope: ScopeId,
) -> Option<(Box<str>, u32)> {
    let mut fold = NoFold;
    let mut c = Codegen::new(ast, table, "", Options::default(), &mut fold);
    let info = c.unit_info(scope)?;
    if !matches!(
        info.scope_type,
        ScopeType::Function
            | ScopeType::AsyncFunction
            | ScopeType::Lambda
            | ScopeType::Comprehension
    ) {
        return None;
    }
    let lineno = u32::try_from(info.lineno).ok()?;
    c.enter_ancestors(scope).ok()?;
    c.enter_unit(info, scope);
    Some((c.u().metadata.qualname.clone(), lineno))
}

/// `_PyFuture_FromAST`: the `CO_FUTURE_*` features the leading `from __future__ import`
/// statements of the module (after its docstring) turn on; CPython ORs them into the
/// compiler flags, so they reach code generation and every code object's `co_flags`.
fn future_from_ast(ast: &Ast) -> Result<u32, EmitError> {
    let (Mod::Module { body } | Mod::Interactive { body }) = ast.root() else {
        return Ok(0);
    };
    let mut features = 0;
    let body = &ast[body];
    let docstring = body.first().is_some_and(|&first| {
        matches!(ast[first], Stmt::Expr { value } if matches!(ast[value],
            Expr::Constant { value, .. } if matches!(ast.constant(value), Constant::Str(_))))
    });
    for &s in &body[usize::from(docstring)..] {
        let Stmt::ImportFrom {
            module: Some(module),
            names,
            level: 0,
            ..
        } = ast[s]
        else {
            break;
        };
        if &ast[module] != "__future__" {
            break;
        }
        for alias in &ast[names] {
            let line = ast.line(alias.span.lo);
            features |= match &ast[alias.name] {
                "nested_scopes" | "generators" | "division" | "absolute_import"
                | "with_statement" | "print_function" | "unicode_literals" | "generator_stop" => 0,
                "barry_as_FLUFL" => oparg::CO_FUTURE_BARRY_AS_BDFL,
                "annotations" => oparg::CO_FUTURE_ANNOTATIONS,
                "braces" => {
                    return Err(EmitError::Syntax {
                        message: "not a chance".into(),
                        line,
                    });
                }
                feature => {
                    return Err(EmitError::Syntax {
                        message: format!("future feature {feature} is not defined").into(),
                        line,
                    });
                }
            };
        }
    }
    Ok(features)
}

/// An [`EmitError::Unsupported`] for `what` at `line`.
fn unsupported(what: &str, line: u32) -> EmitError {
    EmitError::Unsupported {
        what: what.into(),
        line,
    }
}

/// The `str` constant of a Python string value.
fn py_str_const(text: PyStr<'_>) -> Const {
    let mut value = PyString::new();
    value.push_py_str(text);
    Const::Str(value)
}

impl<'a> Codegen<'a> {
    /// A compiler for `ast` with no unit entered (`new_compiler`).
    fn new(
        ast: &'a Ast,
        table: &'a SymbolTable,
        filename: &'a str,
        options: Options,
        fold: &'a mut dyn Fold,
    ) -> Self {
        let mut keys = vec![None; table.scopes.len()];
        for (&key, &id) in &table.keys {
            keys[id.index()] = Some(key);
        }
        Self {
            ast,
            table,
            filename,
            options: Options {
                optimize: options.optimize.min(2),
                future: options.future,
            },
            fold,
            keys,
            units: Vec::new(),
        }
    }

    // ── errors ──────────────────────────────────────────────────────────────

    /// A `SyntaxError` raised by the code generator (`_PyCompile_Error`).
    fn error(loc: Loc, message: impl Into<Box<str>>) -> EmitError {
        EmitError::Syntax {
            message: message.into(),
            line: u32::try_from(loc.line).unwrap_or(0),
        }
    }

    /// A construct outside the port, at `loc`.
    fn unsupported_at(loc: Loc, what: &str) -> EmitError {
        unsupported(what, u32::try_from(loc.line).unwrap_or(0))
    }

    // ── locations ───────────────────────────────────────────────────────────

    /// `SRC_LOCATION_FROM_AST` of a node with span `span`.
    fn loc(&self, span: Span) -> Loc {
        let (start, end) = self.ast.positions(span);
        Loc {
            line: start.line as i32,
            end_line: end.line as i32,
            col: start.col as i32,
            end_col: end.col as i32,
        }
    }

    /// `LOC(e)` of an expression.
    fn eloc(&self, e: ExprId) -> Loc {
        self.loc(self.ast.span(e))
    }

    /// `LOC(s)` of a statement.
    fn sloc(&self, s: StmtId) -> Loc {
        self.loc(self.ast.span(s))
    }

    // ── instructions ────────────────────────────────────────────────────────

    /// `codegen_addop_noarg`.
    fn addop(&mut self, opcode: Opcode, loc: Loc) {
        self.um().seq.addop(opcode, 0, loc);
    }

    /// `codegen_addop_i`.
    fn addop_i(&mut self, opcode: Opcode, oparg: i32, loc: Loc) {
        self.um().seq.addop(opcode, oparg, loc);
    }

    /// `codegen_addop_j`: a jump or block push to `target`.
    fn addop_j(&mut self, opcode: Opcode, target: Label, loc: Loc) {
        debug_assert!(target.is_set());
        self.um().seq.addop(opcode, target.0, loc);
    }

    /// `NEW_JUMP_TARGET_LABEL`.
    fn new_label(&mut self) -> Label {
        self.um().seq.new_label()
    }

    /// `USE_LABEL`.
    fn use_label(&mut self, label: Label) {
        self.um().seq.use_label(label);
    }

    /// `codegen_addop_load_const`.
    fn load_const(&mut self, value: Const, loc: Loc) {
        let index = self.um().metadata.add_const(value);
        self.addop_i(Opcode::LOAD_CONST, index as i32, loc);
    }

    /// `_PyCompile_DictAddObj` on one of the unit's name tables: the argument CPython stores
    /// for `name` (free variables count after the cell variables, `dictbytype`'s offset).
    fn dict_add(&mut self, dict: Dict, name: &str) -> i32 {
        let metadata = &mut self.um().metadata;
        let index = match dict {
            Dict::Names => metadata.names.add(name),
            Dict::Varnames => metadata.varnames.add(name),
            Dict::Cellvars => metadata.cellvars.add(name),
            Dict::Freevars => match metadata.freevars.get(name) {
                Some(at) => metadata.cellvars.len() as u32 + at,
                // A new entry gets the dict's size, without the cell offset.
                None => metadata.freevars.add(name),
            },
        };
        index as i32
    }

    /// `ADDOP_N`: `opcode` with the index of `name` (unmangled) in `dict`.
    fn addop_n(&mut self, opcode: Opcode, dict: Dict, name: &str, loc: Loc) {
        let arg = self.dict_add(dict, name);
        self.addop_i(opcode, arg, loc);
    }

    /// `codegen_addop_name_custom`: `opcode` with `(index << shift) | low` for the mangled name.
    fn addop_name_custom(
        &mut self,
        opcode: Opcode,
        dict: Dict,
        name: &str,
        shift: u32,
        low: i32,
        loc: Loc,
    ) {
        let mangled = self.maybe_mangle(name).into_owned();
        let arg = self.dict_add(dict, &mangled);
        self.addop_i(opcode, (arg << shift) | low, loc);
    }

    /// `codegen_addop_name`.
    fn addop_name(&mut self, op: NameOp, dict: Dict, name: &str, loc: Loc) {
        let (opcode, shift, low) = match op {
            NameOp::Op(Opcode::LOAD_ATTR) => (Opcode::LOAD_ATTR, 1, 0),
            NameOp::Op(Opcode::LOAD_SUPER_ATTR) => (Opcode::LOAD_SUPER_ATTR, 2, 2),
            NameOp::Op(opcode) => (opcode, 0, 0),
            NameOp::LoadMethod => (Opcode::LOAD_ATTR, 1, 1),
            NameOp::LoadSuperMethod => (Opcode::LOAD_SUPER_ATTR, 2, 3),
            NameOp::LoadZeroSuperAttr => (Opcode::LOAD_SUPER_ATTR, 2, 0),
            NameOp::LoadZeroSuperMethod => (Opcode::LOAD_SUPER_ATTR, 2, 1),
        };
        self.addop_name_custom(opcode, dict, name, shift, low, loc);
    }

    // ── constants ───────────────────────────────────────────────────────────

    /// The value of a pooled literal.
    fn constant(&self, id: ConstId) -> Const {
        match self.ast.constant(id) {
            Constant::None => Const::None,
            Constant::Bool(value) => Const::Bool(value),
            Constant::Ellipsis => Const::Ellipsis,
            Constant::Int(literal) => Const::Int(Int::from_literal(literal)),
            Constant::Float(value) => Const::Float(value.to_bits()),
            Constant::Complex(imag) => Const::Complex {
                real: 0f64.to_bits(),
                imag: imag.to_bits(),
            },
            Constant::Str(text) => py_str_const(text),
            Constant::Bytes(bytes) => Const::Bytes(bytes.into()),
        }
    }

    /// Whether `e` reads `__debug__`, which `ast_preprocess.c` replaces by a constant.
    fn is_debug_name(&self, e: ExprId) -> bool {
        matches!(self.ast[e], Expr::Name { id, ctx: ExprContext::Load } if &self.ast[id] == "__debug__")
    }

    /// Whether `e` is a `Constant` node after `ast_preprocess.c` (`e->kind == Constant_kind`).
    fn is_constant(&self, e: ExprId) -> bool {
        matches!(self.ast[e], Expr::Constant { .. }) || self.is_debug_name(e)
    }

    /// The value of `e` if [`Self::is_constant`].
    fn constant_of(&self, e: ExprId) -> Option<Const> {
        match self.ast[e] {
            Expr::Constant { value, .. } => Some(self.constant(value)),
            _ if self.is_debug_name(e) => Some(Const::Bool(self.options.optimize == 0)),
            _ => None,
        }
    }

    /// The string of a `str` constant expression (`PyUnicode_CheckExact` on a constant).
    fn str_constant(&self, e: ExprId) -> Option<PyStr<'a>> {
        let ast = self.ast;
        match ast[e] {
            Expr::Constant { value, .. } => match ast.constant(value) {
                Constant::Str(text) => Some(text),
                _ => None,
            },
            _ => None,
        }
    }

    /// `_PyAST_GetDocString`: the string of a body that starts with a string expression.
    fn docstring(&self, body: &[StmtId]) -> Option<PyStr<'a>> {
        let &first = body.first()?;
        match self.ast[first] {
            frontend::ast::Stmt::Expr { value } => self.str_constant(value),
            _ => None,
        }
    }

    // ── closures ────────────────────────────────────────────────────────────

    /// `codegen_make_closure`: the function object for `co`, with the attributes `flags`
    /// says are on the stack.
    fn make_closure(&mut self, loc: Loc, co: CodeObject, mut flags: i32) -> R {
        let nfree = co.freevars().count();
        if nfree > 0 {
            for (name, bits) in &co.localsplus {
                if bits & kind::FREE != 0 {
                    let arg = self.lookup_arg(name, loc)?;
                    self.addop_i(Opcode::LOAD_CLOSURE, arg, loc);
                }
            }
            flags |= oparg::MAKE_FUNCTION_CLOSURE;
            self.addop_i(Opcode::BUILD_TUPLE, nfree as i32, loc);
        }
        self.load_const(Const::Code(Box::new(co)), loc);
        self.addop(Opcode::MAKE_FUNCTION, loc);
        for flag in [
            oparg::MAKE_FUNCTION_CLOSURE,
            oparg::MAKE_FUNCTION_ANNOTATIONS,
            oparg::MAKE_FUNCTION_ANNOTATE,
            oparg::MAKE_FUNCTION_KWDEFAULTS,
            oparg::MAKE_FUNCTION_DEFAULTS,
        ] {
            if flags & flag != 0 {
                self.addop_i(Opcode::SET_FUNCTION_ATTRIBUTE, flag, loc);
            }
        }
        Ok(())
    }
}

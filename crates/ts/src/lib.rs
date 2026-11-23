//! `TypeScript` and `JavaScript` front end and bytecode compiler for x2.
//!
//! Source text flows through four stages, each in its own module:
//!
//! 1. the lexer turns the text into a `Vec` of [`token::Token`]s;
//! 2. the parser builds an [`ast::Program`], erasing every `TypeScript` type
//!    construct on the way, or rejecting it in a [`Dialect::JavaScript`] file;
//! 3. the scope analyzer resolves bindings: `var`/function hoisting, block-scoped
//!    `let`/`const`, closure captures, `this` usage, module exports;
//! 4. the code generator lowers the tree to a `compiler::CodeUnit` with the `JS_*`
//!    opcodes and `CodeFlags::JS`.
//!
//! Every stage reports a rejected program as a [`CompileError`].

pub mod ast;
pub mod codegen;
pub mod dynamic;
pub mod lexer;
pub mod parser;
pub mod scope;
pub mod token;

use std::error::Error;
use std::fmt;

use token::Span;

/// A `TypeScript`/`JavaScript` syntax or compile error at a 1-based line and column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileError {
    /// What went wrong, without location.
    pub message: Box<str>,
    /// 1-based line of the offending source.
    pub line: u32,
    /// 1-based column (in `char`s) of the offending source.
    pub column: u32,
}

impl CompileError {
    /// An error with `message` at the start of `span`.
    pub fn at(message: impl Into<Box<str>>, span: Span) -> Self {
        Self {
            message: message.into(),
            line: span.line,
            column: span.col,
        }
    }
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (line {}, column {})", self.message, self.line, self.column)
    }
}

impl Error for CompileError {}

/// How a source file is compiled.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    /// An ES module, in either [`Dialect`] (every source file): `import`, `export` and
    /// top-level `await` are allowed.
    #[default]
    Module,
    /// A script (REPL input, `eval`-style evaluation): no `import`/`export`.
    Script,
}

/// Which language a source file is written in, independent of its [`Mode`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Dialect {
    /// `TypeScript` (`.ts`, `.mts`, `.cts`): `JavaScript` plus type syntax, which the
    /// parser erases or lowers.
    #[default]
    TypeScript,
    /// `JavaScript` (`.js`, `.mjs`, `.cjs`): every `TypeScript`-only construct (type
    /// annotations, type parameters and arguments, type assertions, `enum`, `namespace`,
    /// `declare`, type-only imports and exports, …) is a syntax error.
    JavaScript,
}

impl Dialect {
    /// The dialect of a file named `filename`: [`Dialect::JavaScript`] for a `.js`,
    /// `.mjs` or `.cjs` extension in any ASCII case, else [`Dialect::TypeScript`].
    #[must_use]
    pub fn of_filename(filename: &str) -> Self {
        let extension = filename.rsplit_once('.').map_or("", |(_, extension)| extension);
        if ["js", "mjs", "cjs"].iter().any(|js| extension.eq_ignore_ascii_case(js)) {
            Self::JavaScript
        } else {
            Self::TypeScript
        }
    }
}

/// Compiles `TypeScript` or `JavaScript` source text, read from `filename`, into a verified
/// module `CodeUnit`.
///
/// The unit and all its nested units pass `compiler::verify`; a unit that does not is a
/// code generator bug, reported as a `CompileError` rather than handed to the runtime.
pub fn compile(
    source: &str,
    filename: &str,
    mode: Mode,
    dialect: Dialect,
) -> Result<compiler::CodeUnit, CompileError> {
    let program = parser::parse(source, mode, dialect)?;
    let unit = codegen::compile_program(&program, source, filename, mode)?;
    verified(unit)
}

/// `unit` once it passes `compiler::verify`; a failure is a code generator bug.
fn verified(unit: compiler::CodeUnit) -> Result<compiler::CodeUnit, CompileError> {
    compiler::verify(&unit).map_err(|error| CompileError {
        message: format!("internal compiler error: invalid bytecode: {error}").into(),
        line: 1,
        column: 1,
    })?;
    Ok(unit)
}

/// Compiles a source file read from `filename` as a module ([`Mode::Module`]) in the
/// dialect of its name ([`Dialect::of_filename`]), as the module system Node gives it.
///
/// `.cjs` and `.cts` files are CommonJS, and ES module syntax in them is a syntax error;
/// `.js` and `.ts` files are CommonJS unless they contain ES module syntax (an `import`
/// or `export` declaration, `import.meta` or a top-level `await`), Node's module syntax
/// detection for files without a `package.json` `"type"`; every other file (`.mjs`,
/// `.mts`, built-in library modules) is an ES module. A CommonJS unit carries
/// `CodeFlags::JS_COMMONJS` ([`codegen::compile_analyzed`]).
///
/// # Errors
/// A rejected program.
pub fn compile_module(source: &str, filename: &str) -> Result<compiler::CodeUnit, CompileError> {
    let mode = Mode::Module;
    let program = parser::parse(source, mode, Dialect::of_filename(filename))?;
    let table = scope::analyze(&program, mode)?;
    let commonjs = is_commonjs(&program, &table, filename)?;
    verified(codegen::compile_analyzed(&program, &table, source, filename, commonjs)?)
}

/// Whether `program`, read from `filename`, is a CommonJS module ([`compile_module`]).
fn is_commonjs(
    program: &ast::Program,
    table: &scope::ScopeTable,
    filename: &str,
) -> Result<bool, CompileError> {
    let extension = filename.rsplit_once('.').map_or("", |(_, extension)| extension);
    let is = |names: [&str; 2]| names.iter().any(|name| extension.eq_ignore_ascii_case(name));
    let declaration = program
        .body
        .iter()
        .find(|stmt| matches!(stmt, ast::Stmt::Import(_) | ast::Stmt::Export(..)));
    let top_level_await = table.funcs[scope::MODULE].is_async;
    if is(["cjs", "cts"]) {
        if let Some(stmt) = declaration {
            let message = if matches!(stmt, ast::Stmt::Import(_)) {
                "Cannot use import statement outside a module"
            } else {
                "Unexpected token 'export'"
            };
            return Err(CompileError::at(message, stmt.span()));
        }
        if program.uses_import_meta {
            return Err(CompileError::at(
                "Cannot use 'import.meta' outside a module",
                Span::new(0, 0, 1, 1),
            ));
        }
        if top_level_await {
            return Err(CompileError::at(
                "await is only valid in async functions and the top level bodies of modules",
                Span::new(0, 0, 1, 1),
            ));
        }
        return Ok(true);
    }
    let module_syntax = declaration.is_some() || program.uses_import_meta || top_level_await;
    Ok(is(["js", "ts"]) && !module_syntax)
}

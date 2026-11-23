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
    let unit = codegen::compile_program(&program, filename, mode)?;
    compiler::verify(&unit).map_err(|error| CompileError {
        message: format!("internal compiler error: invalid bytecode: {error}").into(),
        line: 1,
        column: 1,
    })?;
    Ok(unit)
}

/// [`compile`] for an ES module or `TypeScript` file ([`Mode::Module`]) in the dialect
/// of its `filename` ([`Dialect::of_filename`]).
pub fn compile_module(source: &str, filename: &str) -> Result<compiler::CodeUnit, CompileError> {
    compile(source, filename, Mode::Module, Dialect::of_filename(filename))
}

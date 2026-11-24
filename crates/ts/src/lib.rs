//! `TypeScript` and `JavaScript` front end and bytecode compiler for x2.
//!
//! Source text flows through four stages, each in its own module:
//!
//! 1. the lexer turns the text into an arena-backed vector of [`token::Token`]s;
//! 2. the parser builds an [`ast::Program`], erasing every `TypeScript` type
//!    construct on the way, or rejecting it in a [`Dialect::JavaScript`] file;
//! 3. the scope analyzer resolves bindings: `var`/function hoisting, block-scoped
//!    `let`/`const`, closure captures, `this` usage, module exports;
//! 4. the code generator lowers the tree to a `compiler::CodeUnit` with the `JS_*`
//!    opcodes and `CodeFlags::JS`.
//!
//! Every stage reports a rejected program as a [`CompileError`].
//!
//! JSX (`.tsx`, `.jsx` and `.js` files, see [`parses_jsx`]) never reaches the later stages:
//! the lexer lexes elements whole and the parser lowers each one to the call Bun's runtime
//! transpiler emits for it ([`JsxOptions`]), importing the runtime's functions under
//! hidden names.

pub mod ast;
pub mod codegen;
pub mod dynamic;
pub mod emit_js;
mod jsx_entities;
pub mod lexer;
pub mod parser;
pub mod scope;
pub mod token;

use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::ops::{Deref, DerefMut};

use token::Span;

// Keep one bounded parse arena per thread. Taking it out of the slot makes nested
// compiles independent; the first arena returned fills the slot.
thread_local! {
    static PARSE_SCRATCH: RefCell<Option<parser::ParseArena>> = const { RefCell::new(None) };
}

struct ParseScratch(Option<parser::ParseArena>);

impl ParseScratch {
    fn new() -> Self {
        let arena = PARSE_SCRATCH
            .try_with(|slot| slot.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
            .ok()
            .flatten()
            .unwrap_or_default();
        Self(Some(arena))
    }
}

impl Deref for ParseScratch {
    type Target = parser::ParseArena;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("parse scratch present")
    }
}

impl DerefMut for ParseScratch {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("parse scratch present")
    }
}

impl Drop for ParseScratch {
    fn drop(&mut self) {
        let Some(mut arena) = self.0.take() else { return };
        // Do not retain a large one-off parse on a long-lived worker thread.
        if arena.allocated_bytes() > 2 * 1024 * 1024 {
            return;
        }
        arena.reset();
        let _ = PARSE_SCRATCH.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                if slot.is_none() {
                    *slot = Some(arena);
                }
            }
        });
    }
}

#[cfg(test)]
mod scratch_tests {
    use super::*;

    #[test]
    fn scratch_is_reentrant_and_discards_large_arenas() {
        PARSE_SCRATCH.with(|slot| *slot.borrow_mut() = None);
        let outer = ParseScratch::new();
        outer.alloc_slice_fill_copy(128, 1u8);
        let inner = ParseScratch::new();
        inner.alloc_slice_fill_copy(256, 2u8);
        drop(inner);
        drop(outer);
        let reused = ParseScratch::new();
        assert!(reused.allocated_bytes() > 0);
        reused.alloc_slice_fill_copy(3 * 1024 * 1024, 0u8);
        drop(reused);
        PARSE_SCRATCH.with(|slot| assert!(slot.borrow().is_none()));
    }
}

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
    /// `TypeScript` (`.ts`, `.mts`, `.cts`, `.tsx`): `JavaScript` plus type syntax, which the
    /// parser erases or lowers.
    #[default]
    TypeScript,
    /// `JavaScript` (`.js`, `.mjs`, `.cjs`, `.jsx`): every `TypeScript`-only construct (type
    /// annotations, type parameters and arguments, type assertions, `enum`, `namespace`,
    /// `declare`, type-only imports and exports, …) is a syntax error.
    JavaScript,
}

impl Dialect {
    /// The dialect of a file named `filename`: [`Dialect::JavaScript`] for a `.js`,
    /// `.mjs`, `.cjs` or `.jsx` extension in any ASCII case, else [`Dialect::TypeScript`].
    #[must_use]
    pub fn of_filename(filename: &str) -> Self {
        let extension = filename.rsplit_once('.').map_or("", |(_, extension)| extension);
        if ["js", "mjs", "cjs", "jsx"].iter().any(|js| extension.eq_ignore_ascii_case(js)) {
            Self::JavaScript
        } else {
            Self::TypeScript
        }
    }
}

/// Whether a file named `filename` may contain JSX: a `.tsx`, `.jsx` or `.js` extension in
/// any ASCII case, the files Bun's `tsx`, `jsx` and `js` loaders take. Elsewhere (`.ts`,
/// `.mts`, `.cts`, `.mjs`, `.cjs`) `<` keeps its `TypeScript`/`JavaScript` meaning.
#[must_use]
pub fn parses_jsx(filename: &str) -> bool {
    let extension = filename.rsplit_once('.').map_or("", |(_, extension)| extension);
    ["tsx", "jsx", "js"].iter().any(|jsx| extension.eq_ignore_ascii_case(jsx))
}

/// The functions JSX elements compile to.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum JsxRuntime {
    /// React 17's automatic runtime: `jsx`/`jsxs` (production) or `jsxDEV` (development)
    /// and `Fragment`, imported from `<import source>/jsx-runtime` or
    /// `<import source>/jsx-dev-runtime`; `createElement` from the import source itself for
    /// an element with a `key` after a spread.
    #[default]
    Automatic,
    /// `React.createElement(type, props, ...children)` and `React.Fragment` (the
    /// [`JsxOptions::factory`] and [`JsxOptions::fragment`]), whatever they name in scope.
    Classic,
}

/// How a file's JSX compiles, before its pragma comments
/// ([`lexer::JsxPragmas`]) adjust it; [`Default`] is Bun's runtime default (the automatic
/// runtime in development, importing from `react`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct JsxOptions {
    /// Automatic or classic.
    pub runtime: JsxRuntime,
    /// Whether the automatic runtime calls `jsxDEV` (from `jsx-dev-runtime`) rather than
    /// `jsx`/`jsxs` (from `jsx-runtime`).
    pub development: bool,
    /// The classic runtime's element factory, as its `.`-separated parts (never empty).
    pub factory: Vec<Box<str>>,
    /// The classic runtime's fragment, as its `.`-separated parts (never empty).
    pub fragment: Vec<Box<str>>,
    /// The package the automatic runtime imports from (`jsxImportSource`).
    pub import_source: Box<str>,
}

impl Default for JsxOptions {
    fn default() -> Self {
        Self {
            runtime: JsxRuntime::Automatic,
            development: true,
            factory: vec!["React".into(), "createElement".into()],
            fragment: vec!["React".into(), "Fragment".into()],
            import_source: "react".into(),
        }
    }
}

impl JsxOptions {
    /// The `.`-separated parts of a factory or fragment such as `"React.createElement"`,
    /// empty parts dropped; `None` when none is left (`""`, `"."`).
    #[must_use]
    pub fn member_parts(text: &str) -> Option<Vec<Box<str>>> {
        let parts: Vec<Box<str>> = text.split('.').filter(|part| !part.is_empty()).map(Into::into).collect();
        (!parts.is_empty()).then_some(parts)
    }

    /// Bun's `RUNTIME_MAP`: the runtime a `jsx` compiler option or `@jsxRuntime` pragma
    /// names (`classic`, `react`, `automatic`, `react-jsx`, `react-jsxdev`), with the
    /// development mode it implies, if any.
    #[must_use]
    pub fn runtime_named(name: &str) -> Option<(JsxRuntime, Option<bool>)> {
        Some(match name {
            "classic" | "react" => (JsxRuntime::Classic, None),
            "automatic" => (JsxRuntime::Automatic, None),
            "react-jsx" => (JsxRuntime::Automatic, Some(false)),
            "react-jsxdev" => (JsxRuntime::Automatic, Some(true)),
            _ => return None,
        })
    }

    /// The options with the file's pragmas applied, as Bun applies them after parsing:
    /// `@jsx`, `@jsxFrag`, `@jsxImportSource`, then `@jsxRuntime` (which may also set
    /// the development mode). An unusable argument leaves its option alone.
    #[must_use]
    pub fn with_pragmas(&self, pragmas: &lexer::JsxPragmas) -> Self {
        let mut options = self.clone();
        if let Some(parts) = pragmas.factory.as_deref().and_then(Self::member_parts) {
            options.factory = parts;
        }
        if let Some(parts) = pragmas.fragment.as_deref().and_then(Self::member_parts) {
            options.fragment = parts;
        }
        if let Some(source) = &pragmas.import_source {
            options.import_source.clone_from(source);
        }
        if let Some((runtime, development)) = pragmas.runtime.as_deref().and_then(Self::runtime_named) {
            options.runtime = runtime;
            if let Some(development) = development {
                options.development = development;
            }
        }
        options
    }

    /// Bytes that differ between options compiling JSX differently, for code cache keys.
    #[must_use]
    pub fn fingerprint(&self) -> Vec<u8> {
        let mut bytes = vec![u8::from(self.runtime == JsxRuntime::Classic), u8::from(self.development)];
        for parts in [&self.factory, &self.fragment] {
            for part in parts {
                bytes.extend_from_slice(part.as_bytes());
                bytes.push(b'.');
            }
            bytes.push(0);
        }
        bytes.extend_from_slice(self.import_source.as_bytes());
        bytes
    }
}

/// Compiles `TypeScript` or `JavaScript` source text, read from `filename`, into a module
/// `CodeUnit`.
///
/// Debug builds check that the unit and all its nested units pass `compiler::verify`;
/// release builds leave the verifier to the code cache's write path, as the Python compiler
/// does.
pub fn compile(
    source: &str,
    filename: &str,
    mode: Mode,
    dialect: Dialect,
) -> Result<compiler::CodeUnit, CompileError> {
    let arena = ParseScratch::new();
    let program = parser::parse(source, &arena, mode, dialect)?;
    let unit = codegen::compile_program(&program, source, filename, mode)?;
    verified(unit)
}

/// `unit`, checked by `compiler::verify` in debug builds: a failure is a code generator bug,
/// reported as a `CompileError` rather than handed to the runtime.
///
/// Release builds skip it, as Python's `driver::compile` does: the verifier would cost
/// several percent of every compile, and a unit is verified where it outlives the process,
/// before the code cache writes it (`vm::source`) or a build embeds it.
fn verified(unit: compiler::CodeUnit) -> Result<compiler::CodeUnit, CompileError> {
    if cfg!(debug_assertions) {
        compiler::verify(&unit).map_err(|error| CompileError {
            message: format!("internal compiler error: invalid bytecode: {error}").into(),
            line: 1,
            column: 1,
        })?;
    }
    Ok(unit)
}

/// Compiles a source file read from `filename` as a module ([`Mode::Module`]) in the
/// dialect of its name ([`Dialect::of_filename`]), as the module system Node gives it.
///
/// `.cjs` and `.cts` files are CommonJS, and ES module syntax in them is a syntax error.
/// Every other file is an ES module exactly when it has ES module syntax (an `import`
/// declaration, a top-level `export` declaration, even a type-only one, or a top-level
/// `await`), whatever its extension or `package.json` `"type"`: Bun's module type.
/// `import.meta` works in CommonJS files too. A CommonJS unit carries
/// `CodeFlags::JS_COMMONJS` ([`codegen::compile_analyzed`]).
///
/// JSX in a file [`parses_jsx`] admits compiles as `jsx` says (after the file's pragmas);
/// the automatic runtime's imports count as ES module syntax.
///
/// # Errors
/// A rejected program.
pub fn compile_module(
    source: &str,
    filename: &str,
    jsx: &JsxOptions,
) -> Result<compiler::CodeUnit, CompileError> {
    compile_module_with_dialect(source, filename, Dialect::of_filename(filename), parses_jsx(filename).then_some(jsx))
}

/// Compiles an in-memory module under its actual module ID, with the syntax selected by its
/// loader rather than inferred from that ID (which need not be a filesystem path).
///
/// # Errors
/// A rejected program.
pub fn compile_module_with_dialect(
    source: &str,
    filename: &str,
    dialect: Dialect,
    jsx: Option<&JsxOptions>,
) -> Result<compiler::CodeUnit, CompileError> {
    let mode = Mode::Module;
    let arena = ParseScratch::new();
    let program = parser::parse_with_jsx(source, &arena, mode, dialect, jsx)?;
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
    let module_syntax = declaration.is_some() || program.has_export || top_level_await;
    if is(["cjs", "cts"]) {
        if let Some(stmt) = declaration {
            let message = if matches!(stmt, ast::Stmt::Import(_)) {
                "Cannot use import statement outside a module"
            } else {
                "Unexpected token 'export'"
            };
            return Err(CompileError::at(message, stmt.span()));
        }
        if top_level_await {
            return Err(CompileError::at(
                "await is only valid in async functions and the top level bodies of modules",
                Span::new(0, 0, 1, 1),
            ));
        }
        return Ok(true);
    }
    Ok(!module_syntax)
}

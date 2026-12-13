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
use std::sync::Arc;

use token::Span;

// Keep one bounded parse arena per thread. Taking it out of the slot makes nested
// compiles independent; the first arena returned fills the slot.
thread_local! {
    static PARSE_SCRATCH: RefCell<Option<parser::ParseArena>> = const { RefCell::new(None) };
}

/// Arena bytes a parse takes per source byte (tokens, tree and synthesized text), rounded
/// up: 6.5 KB of plain JS fills about 490 KB.
const ARENA_BYTES_PER_SOURCE_BYTE: usize = 80;
/// The smallest fresh arena chunk. Above `gc::scratch`'s largest block and glibc's mmap
/// threshold, the chunk is its own mapping: it neither pins a scratch chunk nor sits in
/// the malloc heap, and its pages are touched (bumpalo fills downward from the end) only
/// as far as parses reach.
const ARENA_MIN_CHUNK: usize = 128 * 1024;
/// The largest arena a thread keeps between compiles. Reusing it, a compile writes to
/// pages that are already resident instead of faulting in a fresh mapping each time.
const ARENA_RETAIN_LIMIT: usize = 1024 * 1024;

struct ParseScratch(Option<parser::ParseArena>);

impl ParseScratch {
    fn new(source_bytes: usize) -> Self {
        let arena = PARSE_SCRATCH
            .try_with(|slot| slot.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                let estimate = source_bytes.saturating_mul(ARENA_BYTES_PER_SOURCE_BYTE);
                // bumpalo rounds a chunk and its footer up to whole pages: a page less
                // keeps the largest first chunk within the retain limit.
                parser::ParseArena::with_capacity(estimate.clamp(ARENA_MIN_CHUNK, ARENA_RETAIN_LIMIT - 4096))
            });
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
        // `reset` keeps only the newest, largest chunk.
        arena.reset();
        if arena.allocated_bytes() > ARENA_RETAIN_LIMIT {
            return;
        }
        let _ = PARSE_SCRATCH.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut()
                && slot.is_none()
            {
                *slot = Some(arena);
            }
        });
    }
}

/// A `TypeScript`/`JavaScript` syntax or compile error at a 1-based line and column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileError(Box<Diagnostic>);

/// Message and source location of a failed compile. Keeping the record off the
/// success path lets the scanner and grammar pass small `Result`s in registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// What went wrong, without location.
    pub message: Box<str>,
    /// 1-based line of the offending source.
    pub line: u32,
    /// 1-based column (in `char`s) of the offending source.
    pub column: u32,
}

impl Deref for CompileError {
    type Target = Diagnostic;

    fn deref(&self) -> &Diagnostic {
        &self.0
    }
}

impl CompileError {
    /// Takes the diagnostic and its owned message without copying either.
    pub fn into_diagnostic(self) -> Diagnostic {
        *self.0
    }

    #[cold]
    fn new(message: impl Into<Box<str>>, line: u32, column: u32) -> Self {
        Self(Box::new(Diagnostic { message: message.into(), line, column }))
    }

    /// An error with `message` at the start of `span`.
    #[cold]
    pub fn at(message: impl Into<Box<str>>, span: Span) -> Self {
        Self::new(message, span.line, span.col)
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
/// any ASCII case, the files Bun's `tsx`, `jsx` and `js` loaders take.
///
/// Elsewhere (`.ts`, `.mts`, `.cts`, `.mjs`, `.cjs`) `<` keeps its `TypeScript`/`JavaScript`
/// meaning.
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

    /// Bun's `RUNTIME_MAP`.
    ///
    /// The runtime a `jsx` compiler option or `@jsxRuntime` pragma names (`classic`, `react`,
    /// `automatic`, `react-jsx`, `react-jsxdev`), with the development mode it implies, if
    /// any.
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
    let arena = ParseScratch::new(source.len());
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
        compiler::verify(&unit).map_err(|error| {
            CompileError::new(format!("internal compiler error: invalid bytecode: {error}"), 1, 1)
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
/// `await`), whatever its extension or `package.json` `"type"`: Bun's module type, so a
/// syntax-free `.mjs` file is sloppy CommonJS with `module`, `exports` and `require`.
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

/// Compiles a source file read from `filename` as a script ([`Mode::Script`]).
///
/// The dialect follows [`Dialect::of_filename`], top-level declarations are stored as
/// globals, and any trailing expression statement is returned as the completion value.
/// JSX in a file [`parses_jsx`] admits compiles as `jsx` says (after the file's pragmas).
///
/// # Errors
/// A rejected program.
pub fn compile_script(
    source: &str,
    filename: &str,
    jsx: &JsxOptions,
) -> Result<compiler::CodeUnit, CompileError> {
    compile_script_with_dialect(
        source,
        filename,
        Dialect::of_filename(filename),
        parses_jsx(filename).then_some(jsx),
    )
}

/// [`compile_script`] with explicit dialect and JSX options.
///
/// # Errors
/// A rejected program.
pub fn compile_script_with_dialect(
    source: &str,
    filename: &str,
    dialect: Dialect,
    jsx: Option<&JsxOptions>,
) -> Result<compiler::CodeUnit, CompileError> {
    let mode = Mode::Script;
    let arena = ParseScratch::new(source.len());
    let program = parser::parse_source(source, &arena, mode, dialect, jsx, None)?;
    let table = scope::analyze(&program, mode)?;
    verified(codegen::compile_script_analyzed(&program, &table, source, filename)?)
}

/// One outer closure binding captured by a [`LazyJsUnit`], in closure order.
#[derive(Clone, Debug)]
pub struct LazyCapture {
    /// Binding name in the enclosing lexical environment.
    pub name: Box<str>,
    /// Original binding kind (`Let`, `Const`, `Var`, `Function`, `FuncName`, `Import`, ...).
    pub kind: scope::BindKind,
    /// Export name when this binding is a live ES module import (`table.import_values`).
    pub import_name: Option<Box<str>>,
    /// Export alias globals mirrored on writes (`export { x as y }`).
    pub mirrors: Box<[Box<str>]>,
    /// The closure holds the binding's value, not a cell (`scope::Binding::by_value`).
    pub by_value: bool,
    /// Its index in the closure tuple: its position among the captures, or its index in the
    /// creating function's shared environment (`scope::FuncScope::env_layout`).
    pub index: u32,
}

/// Syntax form of a [`LazyJsUnit`]'s source slice.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LazyFuncForm {
    /// `[async] function[*] [name](...) { ... }`
    Function,
    /// `[async] (...) => ...`
    Arrow,
    /// `[static] [async] [*] [get|set] name(...) { ... }`
    ClassMethod,
    /// `[async] [*] [get|set] name(...) { ... }`
    ObjectMethod,
}

/// A deferred plain-JS inner function compiled on first invocation via [`compile_lazy_function`].
#[derive(Clone, Debug)]
pub struct LazyJsUnit {
    /// Shared module source text.
    pub source: Arc<str>,
    /// Start byte offset in `source`.
    pub start: u32,
    /// End byte offset in `source`.
    pub end: u32,
    /// 1-based line of `start` in `source`.
    pub first_line: u32,
    /// 1-based char column of `start` in `source`.
    pub first_col: u32,
    /// `co_name`.
    pub name: Box<str>,
    /// `co_qualname`.
    pub qualname: Box<str>,
    /// Shared `co_filename`.
    pub filename: Arc<str>,
    /// Positional parameter slots (`this` included when present).
    pub argcount: u32,
    /// Exact final `co_flags` (including `CodeFlags::JS_FUNCTION_METADATA`).
    pub flags: compiler::CodeFlags,
    /// Formal JavaScript `Function.prototype.length`.
    pub js_length: u32,
    /// Function scope kind.
    pub kind: scope::FuncKind,
    /// Syntax form of `&source[start..end]`.
    pub form: LazyFuncForm,
    /// Whether the enclosing module is CommonJS.
    pub commonjs: bool,
    /// Whether the function is strict-mode code: its enclosing code is strict, its own
    /// body opens with `"use strict"`, or it is a class member.
    pub strict: bool,
    /// Whether this function is nested inside a non-module scope (`CodeFlags::NESTED`).
    pub is_nested: bool,
    /// The closure captures, each naming its closure tuple entry.
    pub captures: Box<[LazyCapture]>,
    /// Private module-level primitive constants folded inside this function.
    pub module_constants: Box<[(Box<str>, compiler::Constant)]>,
}

impl LazyJsUnit {
    /// The original JavaScript source slice of this function.
    #[must_use]
    pub fn source_slice(&self) -> &str {
        &self.source[self.start as usize..self.end as usize]
    }
}

/// Output of [`compile_module_lazy`] or [`compile_lazy_function`].
#[derive(Clone, Debug)]
pub struct LazyModule {
    /// Root code unit (stub children with `code.is_empty()` index `lazy_units` by `framesize`).
    pub unit: compiler::CodeUnit,
    /// Deferred inner plain-JS functions referenced by stub children in `unit`.
    pub lazy_units: Vec<LazyJsUnit>,
}

/// Compiles a source file as a module, deferring bytecode generation of eligible plain-JS
/// inner functions until first invocation.
///
/// Lexing, parsing and scope analysis still run eagerly, so all syntax/early errors, strict
/// mode, hoisting, and captures stay identical.
///
/// # Errors
/// A rejected program.
pub fn compile_module_lazy(
    source: &str,
    filename: &str,
    jsx: &JsxOptions,
) -> Result<LazyModule, CompileError> {
    compile_module_lazy_with_dialect(
        source,
        filename,
        Dialect::of_filename(filename),
        parses_jsx(filename).then_some(jsx),
    )
}

/// [`compile_module_lazy`] with explicit dialect and JSX options.
///
/// # Errors
/// A rejected program.
pub fn compile_module_lazy_with_dialect(
    source: &str,
    filename: &str,
    dialect: Dialect,
    jsx: Option<&JsxOptions>,
) -> Result<LazyModule, CompileError> {
    let mode = Mode::Module;
    let arena = ParseScratch::new(source.len());
    let program = parser::parse_source(source, &arena, mode, dialect, jsx, None)?;
    let table = scope::analyze(&program, mode)?;
    let commonjs = is_commonjs(&program, &table, filename)?;
    let allow_lazy = dialect == Dialect::JavaScript && !program.lower_callable_source;
    let mut module = codegen::compile_analyzed_lazy(
        &program,
        &table,
        source,
        filename,
        commonjs,
        allow_lazy,
    )?;
    if module.lazy_units.is_empty() {
        module.unit = verified(module.unit)?;
    }
    Ok(module)
}

/// Compiles one deferred [`LazyJsUnit`] on first invocation.
///
/// # Errors
/// A rejected function or code-unit limit error.
pub fn compile_lazy_function(lazy: &LazyJsUnit) -> Result<LazyModule, CompileError> {
    let slice = lazy.source_slice();
    let arena = ParseScratch::new(slice.len());
    let parsed = parser::parse_lazy_function(
        slice,
        lazy.first_line,
        lazy.first_col,
        lazy.form,
        &arena,
    )?;
    let (span, params, scope_body, is_async, is_generator, codegen_body) = match parsed {
        parser::ParsedLazyFunc::Function {
            name,
            params,
            body,
            is_async,
            is_generator,
            span,
        } => (
            span,
            params,
            scope::LazyBody::Stmts(body),
            is_async,
            is_generator,
            codegen::Body::Function {
                head: codegen::FunctionHead::Function(name),
                params,
                body,
            },
        ),
        parser::ParsedLazyFunc::Arrow {
            params,
            body,
            is_async,
            span,
        } => {
            let (scope_body, codegen_body) = match body {
                ast::ArrowBody::Expr(expr) => (
                    scope::LazyBody::Expr(expr),
                    codegen::Body::Arrow { params, body: expr },
                ),
                ast::ArrowBody::Block(stmts) => (
                    scope::LazyBody::Stmts(stmts),
                    codegen::Body::Function {
                        head: codegen::FunctionHead::Arrow,
                        params,
                        body: stmts,
                    },
                ),
            };
            (span, params, scope_body, is_async, false, codegen_body)
        }
        parser::ParsedLazyFunc::Method {
            key,
            kind,
            params,
            body,
            is_async,
            is_generator,
            span,
        } => (
            span,
            params,
            scope::LazyBody::Stmts(body),
            is_async,
            is_generator,
            codegen::Body::Function {
                head: codegen::FunctionHead::Method(arena.alloc(key), kind),
                params,
                body,
            },
        ),
    };
    let analyzed = scope::analyze_lazy(
        lazy.kind,
        span.start,
        params,
        scope_body,
        is_async,
        is_generator,
        &lazy.captures,
        &lazy.module_constants,
    )?;
    let mut module = codegen::compile_lazy_unit(
        lazy,
        &analyzed.table,
        analyzed.func,
        codegen_body,
        span,
    )?;
    if module.lazy_units.is_empty() {
        module.unit = verified(module.unit)?;
    }
    Ok(module)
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
    let arena = ParseScratch::new(source.len());
    let program = parser::parse_source(source, &arena, mode, dialect, jsx, None)?;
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
    if module_syntax && let Some(span) = program.top_level_return {
        return Err(CompileError::at("`return` is only valid inside a function", span));
    }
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

#[cfg(test)]
mod scratch_tests {
    use super::*;

    #[test]
    fn scratch_is_reentrant_and_discards_large_arenas() {
        PARSE_SCRATCH.with(|slot| *slot.borrow_mut() = None);
        let outer = ParseScratch::new(128);
        outer.alloc_slice_fill_copy(128, 1u8);
        let inner = ParseScratch::new(256);
        inner.alloc_slice_fill_copy(256, 2u8);
        drop(inner);
        drop(outer);
        let reused = ParseScratch::new(0);
        assert!(reused.allocated_bytes() > 0);
        reused.alloc_slice_fill_copy(3 * 1024 * 1024, 0u8);
        drop(reused);
        PARSE_SCRATCH.with(|slot| assert!(slot.borrow().is_none()));
        // The largest fresh arena is still kept.
        drop(ParseScratch::new(usize::MAX));
        PARSE_SCRATCH.with(|slot| assert!(slot.borrow().is_some()));
    }

    #[test]
    fn file_goal_controls_top_level_return() {
        let jsx = JsxOptions::default();
        let code = compile_module("return 1;", "entry.js", &jsx).unwrap();
        assert!(code.flags.contains(compiler::CodeFlags::JS_COMMONJS));
        let error = compile_module("return 1;\nexport {};", "entry.js", &jsx).err().unwrap();
        assert_eq!(error.message.as_ref(), "`return` is only valid inside a function");
        assert_eq!((error.line, error.column), (1, 1));
    }

    #[test]
    fn commonjs_wrapper_is_controlled_by_observable_uses() {
        let jsx = JsxOptions::default();
        for (source, binds_wrapper) in [
            ("console.log('hello');", false),
            ("let require = 1; const module = 2; console.log(require + module);", false),
            ("function f() { var __filename; return () => this; } f();", false),
            ("function exports() {} exports();", false),
            ("(() => () => this)();", true),
            ("function f() { return __dirname; }", true),
            ("module.exports = 2;", true),
            ("exports.foo = 3;", true),
            ("console.log(__filename);", true),
            ("require('node:fs');", true),
            ("function f() { return eval('require'); }", true),
            ("void import('./other.cjs');", true),
        ] {
            let code = compile_module(source, "entry.cjs", &jsx).unwrap();
            assert!(code.flags.contains(compiler::CodeFlags::JS_COMMONJS));
            let has_prologue = code.consts.iter().any(|constant| {
                matches!(constant, compiler::Constant::Str(value)
                    if value.as_py_str().as_bytes() == b"internal:commonjs")
            });
            assert_eq!(has_prologue, binds_wrapper, "{source}");
        }
        assert!(compile_module("with ({}) {}", "entry.cjs", &jsx).is_err());
    }
}

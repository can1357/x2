//! Python 3.15 front end: source bytes → tokens → arena AST → symbol table.
//!
//! The pipeline and every type shared between its stages are specified in
//! `docs/contracts/frontend.md`:
//!
//! - [`lex::decode`] turns file bytes into the decoded source every later
//!   stage and every span refers to; [`lex::tokenize`] produces [`token::Token`]s.
//! - [`parse::parse`] builds an [`ast::Ast`] for one [`ast::Mode`].
//! - [`symtable::build`] fills a [`scope::SymbolTable`].
//! - [`dump`] prints the canonical `tokens`, `ast`, `ast-pos` and `sym` dumps
//!   that `corpus/oracles/dump.py` prints from CPython.
//!
//! Every stage reports a rejected source as a [`SyntaxError`], and the warnings CPython
//! issues while compiling as [`CompileWarning`]s
//! ([`parse::parse_with_warnings`]; the compiler adds its own).

pub mod ast;
pub mod dump;
pub mod hash;
pub mod lex;
pub mod parse;
pub mod scope;
pub mod stack;
pub mod symtable;
pub mod token;

use std::cell::Cell;
use std::error::Error;
use std::fmt;

use token::Span;

/// CPython's default `sys.get_int_max_str_digits()` (`sys.int_info.default_max_str_digits`).
pub const DEFAULT_INT_MAX_STR_DIGITS: usize = 4300;

thread_local! {
    /// The digit limit of decimal integer literals ([`with_int_max_str_digits`]).
    static INT_MAX_STR_DIGITS: Cell<usize> = const { Cell::new(DEFAULT_INT_MAX_STR_DIGITS) };
}

/// Runs `body` with decimal integer literals limited to `limit` digits (0: no limit).
///
/// CPython's parser converts literals under the interpreter's `sys.get_int_max_str_digits()`;
/// outside this call the default limit applies.
pub fn with_int_max_str_digits<T>(limit: usize, body: impl FnOnce() -> T) -> T {
    let saved = INT_MAX_STR_DIGITS.replace(limit);
    let result = body();
    INT_MAX_STR_DIGITS.set(saved);
    result
}

/// How the message of [`int_literal_too_long`] starts.
const DIGIT_LIMIT_PREFIX: &str = "Exceeds the limit (";

/// CPython's `SyntaxError` message for a nonzero decimal integer literal of `digits` digits
/// (underscores not counted) when they exceed the current limit.
fn int_literal_too_long(digits: usize) -> Option<String> {
    let limit = INT_MAX_STR_DIGITS.get();
    (limit != 0 && digits > limit).then(|| {
        format!(
            "{DIGIT_LIMIT_PREFIX}{limit} digits) for integer string conversion: value has \
             {digits} digits; use sys.set_int_max_str_digits() to increase the limit - \
             Consider hexadecimal for huge integer literals to avoid decimal conversion \
             limits."
        )
    })
}

/// Python exception class raised for a rejected source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SyntaxErrorKind {
    /// `SyntaxError`
    Syntax,
    /// `IndentationError`
    Indentation,
    /// `TabError`
    Tab,
    /// `MemoryError`: the parser ran out of native stack ([`stack::parser_overflow`]).
    Memory,
    /// `RecursionError`: a pass after parsing ran out of native stack
    /// ([`stack::compile_overflow`]).
    Recursion,
}

impl SyntaxErrorKind {
    /// The Python class name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Syntax => "SyntaxError",
            Self::Indentation => "IndentationError",
            Self::Tab => "TabError",
            Self::Memory => "MemoryError",
            Self::Recursion => "RecursionError",
        }
    }

    /// Whether the class is `SyntaxError` or a subclass, whose instances carry a location;
    /// `MemoryError` and `RecursionError` carry only the message.
    pub const fn is_syntax(self) -> bool {
        matches!(self, Self::Syntax | Self::Indentation | Self::Tab)
    }
}

/// A source rejected by decoding, lexing, parsing or the symtable pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    /// Exception class.
    pub kind: SyntaxErrorKind,
    /// Message as CPython words it, e.g. `invalid syntax`.
    pub message: Box<str>,
    /// The `lineno` CPython reports; 0 where CPython reports none (NUL bytes, bad cookie).
    pub line: u32,
    /// Offending source range in the decoded source; empty when there is none.
    pub span: Span,
    /// Whether CPython attaches the offending line of the compiled text (`SyntaxError.text`).
    ///
    /// True for decoding, tokenizer and parser errors. Future-statement, symbol-table and
    /// compiler errors read the line from the file named by the filename instead
    /// (`PyErr_ProgramTextObject`), so a source without such a file (`-c`, `compile` of a
    /// string, `exec`) gets `text = None` and no caret line.
    pub source_text: bool,
    /// Whether the error is one of CPython's tokenizer errors (`_PyTokenizer_syntaxerror`):
    /// those report `end_offset == offset` for an empty span and a `text` without its newline.
    pub tokenizer: bool,
    /// The last token the parser's first pass read, when CPython's tokenizer had reached the
    /// end of the input there (its `E_EOF` state): `PyCF_ALLOW_INCOMPLETE_INPUT` then
    /// reports `incomplete input` at that token instead of this error. The span is empty for
    /// the end marker and the tokens synthesized after the last line.
    pub end_of_input: Option<Span>,
}

impl SyntaxError {
    /// An error of class `kind` with `message` at `span`, reported on `line`.
    pub fn new(kind: SyntaxErrorKind, message: impl Into<Box<str>>, line: u32, span: Span) -> Self {
        Self {
            kind,
            message: message.into(),
            line,
            span,
            source_text: true,
            tokenizer: false,
            end_of_input: None,
        }
    }

    /// The same error, raised by the tokenizer (see [`SyntaxError::tokenizer`]).
    #[must_use]
    pub const fn from_tokenizer(mut self) -> Self {
        self.tokenizer = true;
        self
    }

    /// Whether this is the error for a decimal integer literal over the digit limit
    /// ([`with_int_max_str_digits`]), which CPython reports with no column (offset 0).
    pub fn is_digit_limit(&self) -> bool {
        self.message.starts_with(DIGIT_LIMIT_PREFIX)
    }

    /// The same error, raised after parsing: its text comes from the file, not the source.
    #[must_use]
    pub const fn without_source_text(mut self) -> Self {
        self.source_text = false;
        self
    }
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} (line {})",
            self.kind.name(),
            self.message,
            self.line
        )
    }
}

impl Error for SyntaxError {}

/// A `SyntaxWarning` CPython issues while compiling a source.
///
/// The caller hands it to `warnings.warn_explicit` and raises [`CompileWarning::error`]
/// instead when the filters turn it into an exception.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileWarning {
    /// The warning text.
    pub message: Box<str>,
    /// The `lineno` given to `warnings.warn_explicit`.
    pub line: u32,
    /// The `SyntaxError` raised in its place when the warning is turned into an error.
    pub error: SyntaxError,
    /// Whether it is an invalid escape sequence (a `DeprecationWarning` below 3.12).
    ///
    /// That category applies when `ast.parse` targets a `feature_version` below 3.12.
    pub escape: bool,
}

impl CompileWarning {
    /// A warning whose error form has the same message, at `span` on `line`.
    ///
    /// `source_text` is as for [`SyntaxError::source_text`].
    pub fn new(message: impl Into<Box<str>>, line: u32, span: Span, source_text: bool) -> Self {
        let message = message.into();
        let mut error = SyntaxError::new(SyntaxErrorKind::Syntax, message.clone(), line, span);
        error.source_text = source_text;
        Self {
            message,
            line,
            error,
            escape: false,
        }
    }
}

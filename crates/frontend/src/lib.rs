//! Python 3.14 front end: source bytes → tokens → arena AST → symbol table.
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
//! Every stage reports a rejected source as a [`SyntaxError`].

pub mod ast;
pub mod dump;
pub mod lex;
pub mod parse;
pub mod scope;
pub mod symtable;
pub mod token;

use std::error::Error;
use std::fmt;

use token::Span;

/// Python exception class raised for a rejected source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SyntaxErrorKind {
    /// `SyntaxError`
    Syntax,
    /// `IndentationError`
    Indentation,
    /// `TabError`
    Tab,
}

impl SyntaxErrorKind {
    /// The Python class name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Syntax => "SyntaxError",
            Self::Indentation => "IndentationError",
            Self::Tab => "TabError",
        }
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
}

impl SyntaxError {
    /// An error of class `kind` with `message` at `span`, reported on `line`.
    pub fn new(kind: SyntaxErrorKind, message: impl Into<Box<str>>, line: u32, span: Span) -> Self {
        Self {
            kind,
            message: message.into(),
            line,
            span,
        }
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

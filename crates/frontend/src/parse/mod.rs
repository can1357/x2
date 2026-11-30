//! Recursive-descent parser for CPython 3.15's PEG grammar (`Grammar/python.gram`).
//!
//! [`parse`] lexes the decoded source, runs the start rule of a [`Mode`] and
//! returns the arena [`Ast`]. Every grammar rule is a method on `Parser`:
//! statements in `stmt.rs`, expressions in `expr.rs`, string and number
//! literals in `literal.rs`, `match` patterns in `pattern.rs`; this file holds
//! the token cursor, backtracking and error construction they share.
//!
//! # Error lines
//!
//! CPython parses a rejected file twice. The first pass runs without the
//! `invalid_*` rules and remembers the furthest token any rule looked at
//! (`p->tokens[p->fill - 1]`). The second pass enables the `invalid_*` rules;
//! the first one that matches raises its own error. If none matches, the
//! error is a generic `invalid syntax` at the furthest token of the first
//! pass. This parser makes one pass and reproduces the lines CPython reports
//! with three kinds of error, chosen at the raise site:
//!
//! 1. **Generic** (`invalid syntax`, the `GENERIC` message): a token the
//!    grammar does not accept here. Raise it with `Parser::invalid_syntax`,
//!    `Parser::expect`, `Parser::identifier` or `error_here(GENERIC)`;
//!    where it was raised does not matter. [`parse`] moves every generic
//!    error to the furthest token that `Parser::peek`/`Parser::nth` ever
//!    returned (`Parser::restore` never lowers it), and turns it into
//!    CPython's `IndentationError` when that token is an `INDENT`
//!    (`unexpected indent`) or `DEDENT` (`unexpected unindent`). So lookahead
//!    must not peek further than CPython's grammar would.
//! 2. **Furthest-token errors**: an `invalid_*` rule that raises with
//!    `RAISE_SYNTAX_ERROR`/`RAISE_INDENTATION_ERROR` (no explicit location),
//!    e.g. `expected ':'` before a `NEWLINE` or `expected an indented block`.
//!    Raise them with `Parser::furthest_error`.
//! 3. **Known-location errors**: an `invalid_*` rule that names a node or
//!    token (`RAISE_SYNTAX_ERROR_KNOWN_LOCATION`, `_KNOWN_RANGE`,
//!    `_STARTING_FROM`, `RAISE_SYNTAX_ERROR_INVALID_TARGET`) and forced tokens
//!    (`&&':'`, raised at the token found instead). Raise them with
//!    `Parser::error` on that node's span, or `Parser::error_here` for
//!    the current token. Their message must not be `GENERIC`.
//!
//! Specific errors (kinds 2 and 3) are raised at the point where the valid
//! grammar fails, which is where CPython's second pass reaches the matching
//! `invalid_*` rule; never raise one for input the valid grammar accepts
//! through another alternative. When a rule tries alternatives with
//! `Parser::snapshot`/`Parser::restore` and all of them fail, report the
//! first alternative's error if it is specific (the second pass meets it
//! first), else the last one's (`prefer_specific`).
//!
//! Tokens synthesized at the end of the input (`NEWLINE`, `DEDENT`,
//! `ENDMARKER` at `src.len()`) sit on the last line that holds a character,
//! as in CPython's tokenizer.
//!
//! # Lexical errors
//!
//! CPython tokenizes lazily, so a tokenizer error competes with parser
//! errors. [`parse`] parses the tokens before the first lexical error
//! ([`lex::tokenize_prefix`]; its last token is a synthetic `ENDMARKER`) and
//! then picks the error CPython reports (`first_error`):
//!
//! - The parser read the synthetic `ENDMARKER` (it asked for the token where
//!   the lexer stopped) or parsed everything: the lexical error.
//! - Otherwise the parser failed first, and CPython's `_PyPegen_set_syntax_error`
//!   decides. `unexpected indent`/`unexpected unindent` win outright.
//!   CPython then tokenizes the rest of the file, and a tokenizer error that
//!   raises an exception replaces the parser error, unless it occurs inside
//!   an f/t-string. Errors the tokenizer only signals through `tok->done`
//!   (`IndentationError`, `TabError`, line continuation, EOF) and characters
//!   no token spells (`$`) never replace it, nor does the decimal digit limit
//!   (a parser action). A bracket left open at the end of the file replaces it
//!   only if the parser's furthest token is on a later line than the bracket.

mod expr;
mod invalid;
mod literal;
mod pattern;
mod stmt;

pub use literal::take_named_escape;

use core::hint::cold_path;
use std::cell::Cell;
use std::mem;

use unicode::normalization::{Form, Version, normalize};

use crate::ast::{
    Ast, Checkpoint, Constant, Expr, Mod, Mode, Name, Stmt, StmtId, TypeCommentOwner,
};
use crate::lex::{self, Lexed};
use crate::token::{Keyword, Span, Token, TokenKind};
use crate::{CompileWarning, SyntaxError, SyntaxErrorKind};

/// Result of a grammar rule.
type PResult<T> = Result<T, SyntaxError>;

/// Message of CPython's generic syntax error; [`parse`] re-locates errors carrying it.
const GENERIC: &str = "invalid syntax";

/// Generic error at an `INDENT` token.
const UNEXPECTED_INDENT: &str = "unexpected indent";

/// Generic error at a `DEDENT` token.
const UNEXPECTED_UNINDENT: &str = "unexpected unindent";

/// Lexer messages for errors CPython's tokenizer signals through `tok->done`
/// (or that are not tokenizer errors at all), which only surface when the
/// parser asks for the offending token.
const DEFERRED_LEXICAL: [&str; 4] = [
    GENERIC,
    "unexpected character after line continuation character",
    "unexpected EOF while parsing",
    "unexpected EOF in multi-line statement",
];

/// Lexer message for a bracket still open at the end of the file.
const UNCLOSED_BRACKET: &str = "unclosed bracket";

/// How a lexical error competes with a parser error found before it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LexicalPrecedence {
    /// Raised as an exception: replaces the parser error.
    Raised,
    /// A bracket open at the end of the file: replaces the parser error only
    /// when the parser got past the bracket's line.
    Unclosed,
    /// Reported only when the parser reaches it.
    Deferred,
}

impl LexicalPrecedence {
    fn of(error: &SyntaxError) -> Self {
        if error.kind != SyntaxErrorKind::Syntax
            || DEFERRED_LEXICAL.contains(&&*error.message)
            || error.is_digit_limit()
        {
            Self::Deferred
        } else if &*error.message == UNCLOSED_BRACKET {
            Self::Unclosed
        } else {
            Self::Raised
        }
    }
}

/// `__future__` features CPython 3.15 knows (`__future__.all_feature_names`).
const FUTURE_FEATURES: [&str; 10] = [
    "nested_scopes",
    "generators",
    "division",
    "absolute_import",
    "with_statement",
    "print_function",
    "unicode_literals",
    "barry_as_FLUFL",
    "generator_stop",
    "annotations",
];

/// Decoded source → arena AST for one parse mode (lexes internally).
pub fn parse(src: &str, mode: Mode) -> Result<Ast, SyntaxError> {
    parse_with_warnings(src, mode).0
}

/// [`parse`], also returning the warnings the tokenizer and parser issue.
///
/// They are CPython's (invalid escape sequences, numbers touching a keyword,
/// `from . lazy import`), in CPython's order; on failure, the ones issued before the error.
pub fn parse_with_warnings(
    src: &str,
    mode: Mode,
) -> (Result<Ast, SyntaxError>, Vec<CompileWarning>) {
    parse_with_options(src, mode, false)
}

/// [`parse_with_warnings`], optionally keeping `# type:` comments (`ast.parse(..., type_comments=True)`).
///
/// With `type_comments` the grammar accepts CPython's `TYPE_COMMENT` positions (after an
/// assignment, a `for`/`with` header, a `def` header and its parameters); a type comment
/// anywhere else is a syntax error, and the tree records them with
/// [`Ast::type_comment`] and [`Ast::type_ignores`].
pub fn parse_with_options(
    src: &str,
    mode: Mode,
    type_comments: bool,
) -> (Result<Ast, SyntaxError>, Vec<CompileWarning>) {
    let (Lexed { tokens, error: lexical, type_ignores }, lines, ascii_names) =
        lex::for_parser(src, type_comments);
    let lexical = lexical.map(|error| bare_continuation(src, mode, &tokens, error));
    literal::reset_named_escape();
    let mut parser = Parser::new(src, tokens, mode, lines, ascii_names);
    let result = match (parser.start(mode), lexical) {
        (Ok(root), None) => {
            parser.ast.set_root(root);
            parser.ast.set_type_ignores(type_ignores);
            check_future_imports(&parser.ast)
        }
        (Ok(_), Some(lexical)) => Err(lexical),
        (Err(error), None) => Err(SyntaxError {
            end_of_input: parser.end_of_input(),
            ..parser.locate(error)
        }),
        (Err(error), Some(lexical)) => {
            // A bracket left open is the only lexical error CPython's tokenizer reports at
            // the end of the input; it stops at the others.
            let end_of_input = if &*lexical.message == UNCLOSED_BRACKET {
                parser.end_of_input()
            } else {
                None
            };
            Err(SyntaxError {
                end_of_input,
                ..parser.first_error(error, lexical)
            })
        }
    };
    let warnings = mem::take(&mut parser.warnings);
    (result.map(|()| parser.ast), warnings)
}

/// The lexer's error for a `\` continuing the last line of `src`, which it reads as `exec`
/// input does, with a newline CPython adds after it (`unexpected EOF while parsing`, or the
/// open bracket's error). Other input gets no newline: the `\` is followed by nothing,
/// `unexpected character after line continuation character`.
fn bare_continuation(src: &str, mode: Mode, tokens: &[Token], error: SyntaxError) -> SyntaxError {
    if mode == Mode::Module
        || !src.ends_with('\\')
        || !matches!(
            &*error.message,
            "unexpected EOF while parsing" | UNCLOSED_BRACKET
        )
    {
        return error;
    }
    let at = src.len() - 1;
    let last_token = tokens
        .iter()
        .filter(|token| !token.span.is_empty())
        .map(|token| token.span.hi as usize)
        .max()
        .unwrap_or(0)
        .min(at);
    // A comment on the last line holds the `\`: no continuation.
    let gap = &src[last_token..at];
    if gap
        .rsplit('\n')
        .next()
        .is_some_and(|line| line.contains('#'))
    {
        return error;
    }
    let line = u32::try_from(src[..at].matches('\n').count() + 1).unwrap_or(u32::MAX);
    // CPython reports it one column further on a line that continues the one before it.
    let line_start = src[..at].rfind('\n').map_or(0, |newline| newline + 1);
    let continued = src[..line_start].ends_with("\\\n");
    SyntaxError::new(
        SyntaxErrorKind::Syntax,
        "unexpected character after line continuation character",
        line,
        Span::empty((at + usize::from(continued)) as u32),
    )
}

/// The token cursor and the tree under construction.
struct Parser<'src> {
    src: &'src str,
    /// All names the lexer emitted were ASCII already; no NFKC check needed.
    ascii_names: bool,
    tokens: Vec<Token>,
    pos: usize,
    ast: Ast,
    /// Index of the furthest token `peek`/`nth` returned: CPython's `p->fill - 1`.
    furthest: Cell<usize>,
    /// Index of the furthest token a [`Parser::second_pass`] rule read: CPython's second
    /// pass raises a tokenizer error as soon as it fetches the offending token.
    second_furthest: usize,
    /// Whether `from __future__ import barry_as_FLUFL` was parsed: `<>` is then `!=`, and
    /// `!=` an error (CPython's `PyPARSE_BARRY_AS_BDFL`).
    barry: bool,
    /// Whether the source is `exec` input, which CPython tokenizes with a final newline
    /// added: its last token never makes the tokenizer look past the end.
    exec_input: bool,
    /// Reused buffer for joining dotted names.
    buffer: String,
    /// Warnings issued so far, in CPython's order (first pass only, one per location).
    warnings: Vec<CompileWarning>,
    /// Escape warnings of the string group being parsed, issued when it completes.
    deferred: Vec<CompileWarning>,
    /// Nesting of [`Parser::second_pass`] rules, which issue no warnings (CPython's
    /// `p->call_invalid_rules`).
    quiet: u32,
    /// The native-stack address nested rules may not pass ([`crate::stack::limit`]).
    stack_limit: usize,
}

/// Saved parser position for backtracking.
#[derive(Clone, Copy, Debug)]
struct Snapshot {
    pos: usize,
    ast: Checkpoint,
}

impl<'src> Parser<'src> {
    fn new(src: &'src str, tokens: Vec<Token>, mode: Mode, lines: crate::token::LineIndex, ascii_names: bool) -> Self {
        debug_assert!(
            tokens
                .last()
                .is_some_and(|token| token.kind == TokenKind::EndMarker)
        );
        let mut ast = Ast::with_lines(lines);
        ast.reserve(tokens.len());
        Self {
            src,
            ascii_names,
            tokens,
            pos: 0,
            ast,
            furthest: Cell::new(0),
            second_furthest: 0,
            barry: false,
            exec_input: mode == Mode::Module,
            buffer: String::new(),
            warnings: Vec::new(),
            deferred: Vec::new(),
            quiet: 0,
            stack_limit: crate::stack::limit(),
        }
    }

    /// `MemoryError` once nested expression rules exhaust the native stack, as CPython's
    /// parser raises past `MAXSTACK` levels.
    #[inline(always)]
    fn nested_rule(&self) -> PResult<()> {
        if crate::stack::below(self.stack_limit) {
            cold_path();
            Err(crate::stack::parser_overflow())
        } else {
            Ok(())
        }
    }

    /// The current token; `ENDMARKER` repeats at the end.
    #[inline]
    fn peek(&self) -> Token {
        // bump stops on the final sentinel. Only lookahead, not the cursor
        // itself, can point beyond it.
        if self.pos > self.furthest.get() {
            self.furthest.set(self.pos);
        }
        self.tokens[self.pos]
    }

    /// The token `n` places ahead; `nth(0) == peek()`.
    fn nth(&self, n: usize) -> Token {
        let index = (self.pos + n).min(self.tokens.len() - 1);
        if index > self.furthest.get() {
            self.furthest.set(index);
        }
        self.tokens[index]
    }

    /// Whether the current token has kind `kind`.
    fn at(&self, kind: TokenKind) -> bool {
        self.peek().kind == kind
    }

    /// Whether the current token is the `NAME` spelling `kw`.
    fn at_keyword(&self, kw: Keyword) -> bool {
        self.peek().keyword == Some(kw)
    }

    /// Consume and return the current token.
    fn bump(&mut self) -> Token {
        let token = self.peek();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        token
    }

    /// Consume the current token if it has kind `kind`.
    fn eat(&mut self, kind: TokenKind) -> Option<Token> {
        self.at(kind).then(|| self.bump())
    }

    /// Consume the current token if it is the keyword `kw`.
    fn eat_keyword(&mut self, kw: Keyword) -> Option<Token> {
        self.at_keyword(kw).then(|| self.bump())
    }

    /// Consume a token of kind `kind` or fail with the generic error.
    fn expect(&mut self, kind: TokenKind) -> PResult<Token> {
        self.eat(kind).ok_or_else(|| self.invalid_syntax())
    }

    /// Consume the keyword `kw` or fail with the generic error.
    fn expect_keyword(&mut self, kw: Keyword) -> PResult<Token> {
        self.eat_keyword(kw).ok_or_else(|| self.invalid_syntax())
    }

    /// A forced token (`&&'x'` in the grammar): consume it or fail with
    /// `expected <spelling>` at the token found instead.
    fn expect_forced(&mut self, kind: TokenKind, spelling: &str) -> PResult<Token> {
        self.eat(kind)
            .ok_or_else(|| self.error_here(&format!("expected {spelling}")))
    }

    /// End of the last consumed token, skipping `NEWLINE`/`INDENT`/`DEDENT`
    /// like CPython's `_PyPegen_get_last_nonnwhitespace_token`.
    fn prev_hi(&self) -> u32 {
        self.tokens[..self.pos]
            .iter()
            .rev()
            .find(|token| {
                !matches!(
                    token.kind,
                    TokenKind::Newline
                        | TokenKind::Indent
                        | TokenKind::Dedent
                        | TokenKind::EndMarker
                )
            })
            .map_or(0, |token| token.span.hi)
    }

    /// The span from `lo` to the end of the last consumed token.
    fn span_from(&self, lo: u32) -> Span {
        Span::new(lo, self.prev_hi().max(lo))
    }

    /// `tc=[TYPE_COMMENT]`: consume a type comment if one is next.
    fn type_comment(&mut self) -> Option<Token> {
        self.eat(TokenKind::TypeComment)
    }

    /// Record the text of a consumed type comment as `owner`'s `type_comment`.
    fn attach_type_comment(&mut self, owner: TypeCommentOwner, comment: Option<Token>) {
        if let Some(comment) = comment {
            let text = self.text(comment.span);
            self.ast.set_type_comment(owner, text);
        }
    }

    /// Source text of `span`.
    fn text(&self, span: Span) -> &'src str {
        span.text(self.src)
    }

    /// Save the position and the arena sizes before a speculative parse.
    const fn snapshot(&self) -> Snapshot {
        Snapshot {
            pos: self.pos,
            ast: self.ast.checkpoint(),
        }
    }

    /// Return to `snapshot`, dropping every node built since.
    fn restore(&mut self, snapshot: Snapshot) {
        self.pos = snapshot.pos;
        self.ast.rollback(snapshot.ast);
    }

    /// Runs `rule`, an `invalid_*` alternative CPython tries only in its second pass, from
    /// `at`, and returns its error if it matched. The furthest token stays where the first
    /// pass left it; the position afterwards is unspecified, so the caller must fail.
    fn second_pass(
        &mut self,
        at: Snapshot,
        rule: impl FnOnce(&mut Self) -> Option<SyntaxError>,
    ) -> Option<SyntaxError> {
        let furthest = self.furthest.get();
        self.restore(at);
        self.quiet += 1;
        let error = rule(self);
        self.quiet -= 1;
        self.second_furthest = self.second_furthest.max(self.furthest.get());
        self.furthest.set(furthest);
        error
    }

    /// Records `warning` unless a second-pass rule is running or it was already issued for
    /// the same location (backtracking may parse a literal twice).
    fn warn(&mut self, warning: CompileWarning) {
        if self.quiet == 0
            && !self.warnings.iter().any(|seen| {
                seen.error.span == warning.error.span && seen.message == warning.message
            })
        {
            self.warnings.push(warning);
        }
    }

    /// A `SyntaxError` reported at `span` (CPython's known-location errors).
    fn error(&self, span: Span, message: &str) -> SyntaxError {
        SyntaxError::new(
            SyntaxErrorKind::Syntax,
            message,
            self.offset_line(span.lo),
            span,
        )
    }

    /// A `SyntaxError` reported at the current token.
    fn error_here(&self, message: &str) -> SyntaxError {
        self.error(self.peek().span, message)
    }

    /// An error of class `kind` at the furthest token read so far, as
    /// CPython's `RAISE_SYNTAX_ERROR`/`RAISE_INDENTATION_ERROR` report it.
    fn furthest_error(&self, kind: SyntaxErrorKind, message: &str) -> SyntaxError {
        let token = self.tokens[self.furthest.get()];
        SyntaxError::new(kind, message, self.offset_line(token.span.lo), token.span)
    }

    /// CPython's generic `invalid syntax`; [`parse`] re-locates it to the furthest token.
    fn invalid_syntax(&self) -> SyntaxError {
        self.furthest_error(SyntaxErrorKind::Syntax, GENERIC)
    }

    /// Consume a `NAME` that is not a hard keyword and intern its NFKC form.
    fn identifier(&mut self) -> PResult<(Name, Span)> {
        let token = self.peek();
        if token.kind != TokenKind::Name || token.keyword.is_some_and(|kw| !kw.is_soft()) {
            cold_path();
            return Err(self.invalid_syntax());
        }
        self.bump();
        let text = self.text(token.span);
        let name = if self.ascii_names || text.is_ascii() {
            self.ast.intern(text)
        } else {
            let points: Vec<u32> = text.chars().map(u32::from).collect();
            let mut normalized = Vec::with_capacity(points.len());
            normalize(Form::Nfkc, Version::Current, &points, &mut normalized);
            let normalized: String = normalized.into_iter().filter_map(char::from_u32).collect();
            self.ast.intern(&normalized)
        };
        Ok((name, token.span))
    }

    /// Line CPython reports for a source offset: tokens synthesized at the
    /// very end of the input sit on the last line holding a character.
    fn offset_line(&self, offset: u32) -> u32 {
        let at_end = offset > 0 && offset as usize == self.src.len();
        self.ast.line(if at_end { offset - 1 } else { offset })
    }

    /// Move a generic error to the furthest token, as CPython reports it.
    fn locate(&self, error: SyntaxError) -> SyntaxError {
        if !is_generic(&error) {
            return error;
        }
        let token = self.tokens[self.furthest.get()];
        let line = self.offset_line(token.span.lo);
        match token.kind {
            TokenKind::Indent => SyntaxError::new(
                SyntaxErrorKind::Indentation,
                UNEXPECTED_INDENT,
                line,
                token.span,
            ),
            TokenKind::Dedent => SyntaxError::new(
                SyntaxErrorKind::Indentation,
                UNEXPECTED_UNINDENT,
                line,
                token.span,
            ),
            _ => SyntaxError::new(SyntaxErrorKind::Syntax, GENERIC, line, token.span),
        }
    }

    /// The error CPython reports when parsing the tokens before the lexical
    /// error `lexical` failed with `error` (see "Lexical errors" above).
    fn first_error(&self, error: SyntaxError, lexical: SyntaxError) -> SyntaxError {
        let furthest = self.furthest.get();
        let first_pass = furthest + 1 == self.tokens.len() || self.touches_end(furthest);
        if first_pass || self.second_furthest + 1 == self.tokens.len() {
            // CPython's tokenizer passes a character no token starts with to the parser as an
            // error token, so a rule naming the next token (`f-string: expecting '='…`) wins.
            if is_generic(&lexical) && !is_generic(&error) && error.span.lo == lexical.span.lo {
                return error;
            }
            // Only the first pass reaching the end of the input makes it incomplete.
            return if first_pass {
                lexical
            } else {
                self.settled(lexical)
            };
        }
        // A second-pass rule that read the token ending the input left CPython's tokenizer
        // at the end, so its full-source check never reports the open bracket.
        if !is_generic(&error)
            && LexicalPrecedence::of(&lexical) == LexicalPrecedence::Unclosed
            && self.touches_end(self.second_furthest)
        {
            return error;
        }
        let error = self.locate(error);
        if error.kind == SyntaxErrorKind::Indentation
            && matches!(&*error.message, UNEXPECTED_INDENT | UNEXPECTED_UNINDENT)
        {
            return error;
        }
        // A non-printable character is a tokenizer error CPython raises once its full-source
        // check reaches it (`invalid non-printable character U+0001`).
        let non_printable = is_generic(&lexical)
            && self
                .src
                .get(lexical.span.lo as usize..)
                .and_then(|tail| tail.chars().next())
                .is_some_and(|character| {
                    character != '\n' && !unicode::isprintable(u32::from(character))
                });
        let precedence = if non_printable {
            LexicalPrecedence::Raised
        } else {
            LexicalPrecedence::of(&lexical)
        };
        let replaces = match precedence {
            LexicalPrecedence::Raised => !self.ends_inside_string(),
            LexicalPrecedence::Unclosed => {
                self.offset_line(self.tokens[furthest].span.lo) > lexical.line
            }
            LexicalPrecedence::Deferred => false,
        };
        if replaces {
            self.settled(lexical)
        } else {
            error
        }
    }

    /// Whether CPython's tokenizer is at the end of the input once it returned token `index`.
    ///
    /// It is after the end marker and the dedents closing the last line. To find where a
    /// name, number or operator ends it reads the next character, so a token ending the
    /// input takes it there too, except in `exec` input (tokenized with a newline added);
    /// a string's closing quote and a newline end their token without reading further.
    fn touches_end(&self, index: usize) -> bool {
        let Some(token) = self.tokens.get(index) else {
            return false;
        };
        let end = self.src.len();
        match token.kind {
            TokenKind::EndMarker => index + 1 == self.tokens.len(),
            TokenKind::Dedent => token.span.lo as usize >= end,
            TokenKind::Newline => {
                !self.exec_input && token.span.is_empty() && token.span.lo as usize >= end
            }
            TokenKind::String
            | TokenKind::FstringEnd
            | TokenKind::TstringEnd
            | TokenKind::Indent => false,
            _ => !self.exec_input && token.span.hi as usize == end,
        }
    }

    /// The token the first pass stopped at, when the tokenizer was at the end of the input
    /// there (see [`SyntaxError::end_of_input`]).
    fn end_of_input(&self) -> Option<Span> {
        let index = self.furthest.get();
        if self.touches_end(index) {
            Some(self.tokens[index].span)
        } else {
            None
        }
    }

    /// `lexical` reported after the first pass failed before reaching it: a bracket still
    /// open is then `'(' was never closed`, which is not incomplete input.
    fn settled(&self, lexical: SyntaxError) -> SyntaxError {
        if &*lexical.message != UNCLOSED_BRACKET {
            return lexical;
        }
        let Some(bracket) = self
            .src
            .get(lexical.span.lo as usize..)
            .and_then(|tail| tail.chars().next())
        else {
            return lexical;
        };
        SyntaxError {
            message: format!("'{bracket}' was never closed").into(),
            ..lexical
        }
    }

    /// Whether the token prefix stops inside an f-string or t-string.
    fn ends_inside_string(&self) -> bool {
        let depth = self
            .tokens
            .iter()
            .fold(0_i32, |depth, token| match token.kind {
                TokenKind::FstringStart | TokenKind::TstringStart => depth + 1,
                TokenKind::FstringEnd | TokenKind::TstringEnd => depth - 1,
                _ => depth,
            });
        depth > 0
    }
}

/// Whether `error` is CPython's generic `invalid syntax`.
fn is_generic(error: &SyntaxError) -> bool {
    error.kind == SyntaxErrorKind::Syntax && &*error.message == GENERIC
}

/// The error to report when two alternatives both failed: the first one's if
/// it is specific (CPython's second pass reaches it first), else the second's.
fn prefer_specific(first: SyntaxError, second: SyntaxError) -> SyntaxError {
    if is_generic(&first) { second } else { first }
}

/// The checks `ast.parse` applies after parsing (`_PyFuture_FromAST`): the
/// leading `from __future__ import` statements, after an optional docstring,
/// may only name known features.
fn check_future_imports(ast: &Ast) -> Result<(), SyntaxError> {
    let (Mod::Module { body } | Mod::Interactive { body }) = ast.root() else {
        return Ok(());
    };
    let statements = &ast[body];
    let skip = usize::from(
        statements
            .first()
            .is_some_and(|&statement| is_docstring(ast, statement)),
    );
    for &statement in &statements[skip..] {
        let Stmt::ImportFrom {
            module: Some(module),
            names,
            level: 0,
            ..
        } = ast[statement]
        else {
            break;
        };
        if &ast[module] != "__future__" {
            break;
        }
        for alias in &ast[names] {
            let feature = &ast[alias.name];
            if FUTURE_FEATURES.contains(&feature) {
                continue;
            }
            let message = if feature == "braces" {
                "not a chance".to_owned()
            } else {
                format!("future feature {feature} is not defined")
            };
            return Err(SyntaxError::new(
                SyntaxErrorKind::Syntax,
                message,
                ast.line(alias.span.lo),
                alias.span,
            )
            .without_source_text());
        }
    }
    Ok(())
}

/// Whether `statement` is a docstring: an expression statement holding a `str` constant.
fn is_docstring(ast: &Ast, statement: StmtId) -> bool {
    let Stmt::Expr { value } = ast[statement] else {
        return false;
    };
    matches!(ast[value], Expr::Constant { value, .. } if matches!(ast.constant(value), Constant::Str(_)))
}

#[cfg(test)]
mod tests {
    use crate::dump::{DumpKind, dump};

    fn error_line(source: &str) -> String {
        dump(DumpKind::Ast, source.as_bytes())
    }

    #[test]
    fn type_comments_attach_where_cpython_accepts_them() {
        use crate::ast::{Mod, Mode, Stmt, TypeCommentOwner, TypeIgnore};

        let source = "x = 1  # type: int\ndef f(a,  # type: str\n      b):\n    # type: (...) -> None\n    pass  # type: ignore[misc]\n";
        let ast = super::parse_with_options(source, Mode::Module, true)
            .0
            .expect("valid source");
        let Mod::Module { body } = ast.root() else {
            panic!("module root");
        };
        let assign = ast[body][0];
        let def = ast[body][1];
        assert_eq!(
            ast.type_comment(TypeCommentOwner::Stmt(assign)),
            Some("int")
        );
        assert_eq!(ast.span(assign).hi, 18);
        assert_eq!(
            ast.type_comment(TypeCommentOwner::Stmt(def)),
            Some("(...) -> None")
        );
        let Stmt::FunctionDef { args, .. } = ast[def] else {
            panic!("function definition");
        };
        let params = &ast[ast[args].args];
        assert_eq!(
            ast.type_comment(TypeCommentOwner::Arg(params[0].span.lo)),
            Some("str")
        );
        assert_eq!(
            ast.type_comment(TypeCommentOwner::Arg(params[1].span.lo)),
            None
        );
        assert_eq!(
            ast.type_ignores(),
            [TypeIgnore {
                line: 5,
                tag: "[misc]".into()
            }]
        );
        for (source, line) in [
            ("# type: int\nx = 1\n", 1),
            ("if x:  # type: int\n    pass\n", 1),
            ("def f(a  # type: int\n, b): pass\n", 2),
        ] {
            let error = super::parse_with_options(source, Mode::Module, true)
                .0
                .expect_err(source);
            assert_eq!(
                (&*error.message, error.line),
                ("invalid syntax", line),
                "{source:?}"
            );
        }
        let error =
            super::parse_with_options("def f(*, # type: int\n a): pass\n", Mode::Module, true)
                .0
                .expect_err("bare star");
        assert_eq!(&*error.message, "bare * has associated type comment");
        assert!(
            super::parse_with_options("x = 1  # type: int\n", Mode::Module, false)
                .0
                .is_ok()
        );
    }

    #[test]
    fn generic_errors_sit_on_the_furthest_token() {
        // The decorator list ends at `x`, two lines below the last decorator.
        assert_eq!(error_line("@d\n\nx = 1\n"), "SyntaxError line=3\n");
        // `match(x)` parses as a call; the failure is on line 2.
        assert_eq!(error_line("match(x)\nfoo bar\n"), "SyntaxError line=2\n");
        assert_eq!(error_line("x = (1 +\n)\n"), "SyntaxError line=2\n");
    }

    #[test]
    fn indentation_tokens_become_indentation_errors() {
        assert_eq!(
            error_line("value = 1\n    other = 2\n"),
            "SyntaxError line=2\n"
        );
    }

    #[test]
    fn end_of_input_tokens_sit_on_the_last_line() {
        assert_eq!(error_line("if x:\n"), "SyntaxError line=1\n");
        assert_eq!(error_line("if x:"), "SyntaxError line=1\n");
        assert_eq!(error_line("if x:\n\n# c\n"), "SyntaxError line=3\n");
        assert_eq!(error_line("if x:   \n  \n"), "SyntaxError line=2\n");
    }

    #[test]
    fn future_imports_are_checked_after_parsing() {
        assert_eq!(
            error_line("from __future__ import braces\n"),
            "SyntaxError line=1\n"
        );
        assert_eq!(
            error_line("\"doc\"\nfrom __future__ import (annotations,\n braces)\n"),
            "SyntaxError line=3\n"
        );
        assert_eq!(
            error_line("from __future__ import nonexistent\n"),
            "SyntaxError line=1\n"
        );
        // Only the leading run of future imports is checked.
        assert_eq!(
            dump(DumpKind::Ast, b"x = 1\nfrom __future__ import braces\n")
                .lines()
                .next(),
            Some("Module")
        );
        assert_eq!(
            dump(
                DumpKind::Ast,
                b"from __future__ import annotations\nimport x\nfrom __future__ import braces\n"
            )
            .lines()
            .next(),
            Some("Module")
        );
    }

    #[test]
    fn lexical_and_parser_errors_compete_like_cpython() {
        let cases = [
            // The parser reaches the lexical error first.
            ("value = \u{20ac}\na b\n", 1),
            ("value = 'never closed\nother = 1\na b\n", 1),
            ("if value:\n    other = 1\n  bad = 2\na b\n", 3),
            // A tokenizer error raised as an exception replaces an earlier parser error.
            ("a b\nvalue = 1\nother = \u{20ac}\n", 3),
            ("a b\nvalue = 'never closed\n", 2),
            ("a b\nvalue = 1)\n", 2),
            ("if value:\n\nlast = 'never closed\n", 3),
            ("value = a b 'never closed\n", 1),
            // Errors CPython only signals when the parser asks for the token do not.
            ("a b\nif value:\n    other = 1\n  bad = 2\n", 1),
            ("a b\nvalue = 1 \\ other\n", 1),
            ("a b\nvalue = $\n", 1),
            // Nor do errors inside an f-string, nor any error after an unexpected indent.
            ("a b\nvalue = f'{item'\n", 1),
            ("value = 1\n    other = 2\nlast = 'never closed\n", 2),
            // An unclosed bracket wins only once the parser got past its line.
            ("a b\n\nvalue = (\n    1,\n", 1),
            ("value = (\n\n    1 2\n", 1),
            ("value = a b (\n", 1),
        ];
        for (source, line) in cases {
            assert_eq!(
                error_line(source),
                format!("SyntaxError line={line}\n"),
                "{source:?}"
            );
        }
    }
}

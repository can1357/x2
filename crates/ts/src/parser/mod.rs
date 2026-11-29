//! Recursive-descent parser from tokens to the [`ast`](crate::ast) tree.
//!
//! The parser walks the lexer's token vector by index: speculative parses (arrow
//! heads, generic calls `f<T>(x)`, generic arrows `<T>(x: T) => x`) save the index
//! and rewind it in O(1). Statements live in `stmt`, expressions in `expr`, and the
//! `TypeScript` type grammar (parsed only to be erased) in `types`.
//!
//! Automatic semicolon insertion follows `ECMAScript`: a missing `;` is accepted
//! before `}`, at end of input, or after a line break, and the restricted
//! productions (`return`, `throw`, `break`, `continue`, postfix `++`/`--`, `=>`)
//! never span a line break.

mod expr;
mod jsx;
pub(crate) mod minify;
mod stmt;
mod types;

use bumpalo::collections::Vec as BumpVec;

/// Storage for the source-borrowing syntax tree and synthesized token text of one parse.
pub use bumpalo::Bump as ParseArena;

use crate::ast::{Program, Stmt};
use crate::token::{self, Span, Token, TokenKind};
use crate::{CompileError, Dialect, JsxOptions, Mode};

/// The result of a parsing step.
type PResult<T> = Result<T, CompileError>;

// Only dropless values go into the tree; bumpalo need not visit them at teardown.
fn node<T: Copy>(arena: &ParseArena, value: T) -> &T {
    arena.alloc(value)
}

/// Parses a whole source file into a [`Program`]: every `TypeScript` type construct is
/// erased in [`Dialect::TypeScript`] and rejected in [`Dialect::JavaScript`].
///
/// Both ECMAScript parse goals reject a `return` outside a function.
pub fn parse<'a>(source: &'a str, arena: &'a ParseArena, mode: Mode, dialect: Dialect) -> Result<Program<'a>, CompileError> {
    parse_with_jsx(source, arena, mode, dialect, None)
}

/// Parsed AST of a single lazily compiled JS function.
pub(crate) enum ParsedLazyFunc<'a> {
    Function {
        name: Option<&'a str>,
        params: &'a [crate::ast::Param<'a>],
        body: &'a [Stmt<'a>],
        is_async: bool,
        is_generator: bool,
        span: Span,
    },
    Arrow {
        params: &'a [crate::ast::Param<'a>],
        body: crate::ast::ArrowBody<'a>,
        is_async: bool,
        span: Span,
    },
    Method {
        key: crate::ast::PropKey<'a>,
        kind: crate::ast::MethodKind,
        params: &'a [crate::ast::Param<'a>],
        body: &'a [Stmt<'a>],
        is_async: bool,
        is_generator: bool,
        span: Span,
    },
}

/// Parses one lazily compiled plain-JS function slice starting at 1-based
/// `(first_line, first_col)`.
pub(crate) fn parse_lazy_function<'a>(
    source: &'a str,
    first_line: u32,
    first_col: u32,
    form: crate::LazyFuncForm,
    arena: &'a ParseArena,
) -> Result<ParsedLazyFunc<'a>, CompileError> {
    let tokens = crate::lexer::lex_at(source, first_line, first_col, arena)?;
    let mut parser = Parser::new(tokens, arena, Mode::Module, Dialect::JavaScript);
    parser.in_async = false;
    parser.in_generator = false;
    parser.in_function = false;
    let parsed = match form {
        crate::LazyFuncForm::Function => match parser.parse_function_expr()? {
            crate::ast::Expr::FuncExpr(func) => ParsedLazyFunc::Function {
                name: func.name,
                params: func.params,
                body: func.body,
                is_async: func.is_async,
                is_generator: func.is_generator,
                span: func.span,
            },
            _ => unreachable!("parse_function_expr returns FuncExpr"),
        },
        crate::LazyFuncForm::Arrow => match parser.parse_assignment()? {
            crate::ast::Expr::Arrow {
                params,
                body,
                is_async,
                span,
            } => ParsedLazyFunc::Arrow {
                params,
                body,
                is_async,
                span,
            },
            _ => return Err(parser.error_here("expected arrow function")),
        },
        crate::LazyFuncForm::ClassMethod => match parser.parse_class_member()? {
            Some(crate::ast::ClassMember::Method {
                key,
                kind,
                params,
                body,
                is_async,
                is_generator,
                span,
                ..
            }) => ParsedLazyFunc::Method {
                key,
                kind,
                params,
                body,
                is_async,
                is_generator,
                span,
            },
            _ => return Err(parser.error_here("expected class method")),
        },
        crate::LazyFuncForm::ObjectMethod => match parser.parse_object_prop()? {
            crate::ast::ObjectProp::Method {
                key,
                kind,
                params,
                body,
                is_async,
                is_generator,
                span,
            } => ParsedLazyFunc::Method {
                key,
                kind,
                params,
                body,
                is_async,
                is_generator,
                span,
            },
            _ => return Err(parser.error_here("expected object method")),
        },
    };
    if !parser.at(&TokenKind::Eof) {
        return Err(parser.error_here(format!(
            "unexpected token {} after lazy function",
            parser.peek()
        )));
    }
    Ok(parsed)
}

/// [`parse`], with JSX lowered as `jsx` says (after the file's pragma comments) when it is
/// `Some`; the automatic runtime's imports open the module body.
pub fn parse_with_jsx<'a>(
    source: &'a str,
    arena: &'a ParseArena,
    mode: Mode,
    dialect: Dialect,
    jsx: Option<&JsxOptions>,
) -> Result<Program<'a>, CompileError> {
    let program = parse_source(source, arena, mode, dialect, jsx, None)?;
    if let Some(span) = program.top_level_return {
        return Err(CompileError::at("`return` is only valid inside a function", span));
    }
    Ok(program)
}

/// Parse before the loader selects CommonJS or ESM. Module mode records top-level
/// returns so the caller can reject them if there is no CommonJS wrapper.
/// Source output also accepts CommonJS returns (including eval cell fragments).
pub(crate) fn parse_source<'a>(
    source: &'a str,
    arena: &'a ParseArena,
    mode: Mode,
    dialect: Dialect,
    jsx: Option<&JsxOptions>,
    output_attributes: Option<&mut Vec<Span>>,
) -> Result<Program<'a>, CompileError> {
    let mut parser = match jsx {
        None => Parser::new(crate::lexer::lex(source, arena)?, arena, mode, dialect),
        Some(options) => {
            let lexed = crate::lexer::lex_jsx(source, dialect == Dialect::TypeScript, arena)?;
            let mut parser = Parser::new(lexed.tokens, arena, mode, dialect);
            parser.jsx_enabled = true;
            // Most .js files contain no JSX. They still obey JSX grammar at `<`,
            // but need neither lowered imports nor copies of the factory names.
            if lexed.has_element || !lexed.jsx_failures.is_empty() {
                parser.jsx = Some(jsx::JsxState::new(
                    arena,
                    options.with_pragmas(&lexed.pragmas),
                    lexed.jsx_failures,
                    u32::try_from(source.len()).unwrap_or(u32::MAX),
                ));
            }
            parser
        }
    };
    // The bytecode backend needs only the loader's `type` attribute. Source output
    // must also preserve attributes it doesn't interpret for downstream resolvers.
    parser.in_function = output_attributes.is_some();
    parser.output_attributes = output_attributes.as_ref().map(|_| Vec::new());
    let mut body = parser.parse_program_body()?;
    if let Some(state) = &parser.jsx {
        let mut imports = state.imports();
        if !imports.is_empty() {
            imports.extend(body);
            body = imports;
        }
    }
    if let Some(attributes) = output_attributes {
        *attributes = parser.output_attributes.take().unwrap_or_default();
    }
    Ok(Program {
        body: body.into_bump_slice(),
        is_module: mode == Mode::Module,
        has_export: parser.has_export,
        top_level_return: parser.top_level_return,
        lower_callable_source: dialect == Dialect::TypeScript || parser.jsx.is_some_and(|jsx| jsx.parsed_element),
    })
}

/// A label in scope, for validating `break label` / `continue label`.
struct Label<'a> {
    name: &'a str,
    /// Whether the label (possibly through further labels) names a loop.
    is_loop: bool,
}

/// The flags that change when entering a function, class body, or namespace.
#[derive(Clone, Copy)]
struct Context {
    in_async: bool,
    in_generator: bool,
    in_function: bool,
    in_loop: bool,
    in_switch: bool,
    in_class: bool,
    in_namespace: bool,
    no_in: bool,
}

/// A saved parser position for speculative parsing.
#[derive(Clone, Copy)]
struct Checkpoint {
    pos: usize,
    cover_init: usize,
    value_refs: usize,
    minify_marks: usize,
}

/// The parser state.
struct Parser<'a> {
    arena: &'a ParseArena,
    tokens: &'a [Token<'a>],
    current: &'a Token<'a>,
    pos: usize,
    mode: Mode,
    dialect: Dialect,
    /// `await` is an operator (async function or module top level).
    in_async: bool,
    /// `yield` is an operator.
    in_generator: bool,
    /// `return` is allowed.
    in_function: bool,
    /// Unlabeled `break`/`continue` target a loop.
    in_loop: bool,
    /// Unlabeled `break` targets a `switch`.
    in_switch: bool,
    /// Private names `#x` may be referenced.
    in_class: bool,
    /// `export` of declarations is allowed (namespace body).
    in_namespace: bool,
    /// Inside a `declare` declaration: bodies and initializers may be missing.
    ambient: bool,
    /// The statement list being parsed may hold `using` declarations: a block, a body
    /// or a module, not a script's top level or a `case` clause.
    using_allowed: bool,
    /// The `in` operator is excluded (the head of a `for` statement).
    no_in: bool,
    /// Whether the next arrow function may carry a return type annotation; cleared
    /// for the consequent of `?:` (`a ? (b) : c => d`).
    allow_arrow_return_type: bool,
    /// The labels enclosing the current statement within the current function.
    labels: Vec<Label<'a>>,
    /// Shorthand properties with initializers (`{ a = 1 }`), valid only once the
    /// enclosing literal turns out to be an assignment pattern.
    cover_init: Vec<Span>,
    /// Token indices of identifiers read in value positions, in source order; an
    /// `import A = N.B` alias no value position names is erased like `tsc` does.
    value_refs: Vec<usize>,
    /// `span.start` of the `const` declarations lowered from non-exported
    /// `import A = N.B;` aliases.
    import_aliases: Vec<u32>,
    /// Whether a top-level statement started with `export`, even one erased as type-only
    /// ([`Program::has_export`]).
    has_export: bool,
    /// The first `return` at a module's top level ([`Program::top_level_return`]).
    top_level_return: Option<Span>,
    /// JSX grammar is enabled even if the lexer encountered no element.
    jsx_enabled: bool,
    /// JSX elements to lower, or failed element starts to diagnose.
    jsx: Option<jsx::JsxState<'a>>,
    output_attributes: Option<Vec<Span>>,
    // Only the final bundle pass needs token roles; ordinary parses never allocate this list.
    minify_marks: Option<Vec<(usize, u8)>>,
}

impl<'a> Parser<'a> {
    fn new(tokens: BumpVec<'a, Token<'a>>, arena: &'a ParseArena, mode: Mode, dialect: Dialect) -> Self {
        let tokens: &[_] = tokens.into_bump_slice();
        Self {
            arena,
            tokens,
            current: &tokens[0],
            pos: 0,
            mode,
            dialect,
            in_async: mode == Mode::Module,
            in_generator: false,
            in_function: false,
            in_loop: false,
            in_switch: false,
            in_class: false,
            in_namespace: false,
            ambient: false,
            using_allowed: mode == Mode::Module,
            no_in: false,
            allow_arrow_return_type: true,
            labels: Vec::new(),
            cover_init: Vec::new(),
            value_refs: Vec::new(),
            import_aliases: Vec::new(),
            has_export: false,
            top_level_return: None,
            output_attributes: None,
            minify_marks: None,
            jsx_enabled: false,
            jsx: None,
        }
    }

    fn parse_program_body(&mut self) -> PResult<BumpVec<'a, Stmt<'a>>> {
        let mut body = BumpVec::new_in(self.arena);
        while !self.at(&TokenKind::Eof) {
            self.has_export |= self.at(&TokenKind::Export);
            if let Some(stmt) = self.parse_stmt_list_item()? {
                body.push(stmt);
            }
        }
        self.check_cover_init(0)?;
        self.elide_unused_import_aliases(&mut body, 0);
        Ok(body)
    }

    // ── Token access ────────────────────────────────────────────────────────

    /// The token `n` places ahead (the final `Eof` past the end).
    fn nth(&self, n: usize) -> &Token<'a> {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)]
    }

    /// The current token.
    const fn current(&self) -> &Token<'a> {
        self.current
    }

    /// The current token's kind.
    const fn peek(&self) -> &TokenKind<'a> {
        &self.current().kind
    }

    /// The kind of the token `n` places ahead.
    fn peek_nth(&self, n: usize) -> &TokenKind<'a> {
        &self.nth(n).kind
    }

    /// The current token's span.
    const fn span(&self) -> Span {
        self.current().span
    }

    /// Only TypeScript can elide an `import A = N.B` based on identifier uses.
    fn note_value_ref(&mut self, index: usize) {
        if self.is_typescript() {
            self.value_refs.push(index);
        }
    }

    /// Whether a line break precedes the current token.
    const fn newline_before(&self) -> bool {
        self.current().has_newline_before
    }

    /// Whether a line break precedes the token `n` places ahead.
    fn nth_newline(&self, n: usize) -> bool {
        self.nth(n).has_newline_before
    }

    /// Moves to the next token (never past `Eof`).
    fn advance(&mut self) {
        if let Some(next) = self.tokens.get(self.pos + 1) {
            self.pos += 1;
            self.current = next;
        }
    }

    fn advance_by(&mut self, count: usize) {
        self.set_pos((self.pos + count).min(self.tokens.len() - 1));
    }

    const fn set_pos(&mut self, pos: usize) {
        self.current = &self.tokens[pos];
        self.pos = pos;
    }

    /// Matches a grammar terminal (a keyword or punctuation), not a token payload.
    /// Contextual keywords instead use `at_ident`, which also compares the spelling.
    fn at(&self, kind: &TokenKind) -> bool {
        std::mem::discriminant(self.peek()) == std::mem::discriminant(kind)
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        let found = self.at(kind);
        if found {
            self.advance();
        }
        found
    }

    fn expect(&mut self, kind: &TokenKind) -> PResult<Span> {
        if self.at(kind) {
            let span = self.span();
            self.advance();
            Ok(span)
        } else {
            Err(self.error_here(format!("expected {kind}, found {}", self.peek())))
        }
    }

    /// Whether the current token is the identifier `name`.
    fn at_ident(&self, name: &str) -> bool {
        self.peek().is_ident_named(name)
    }

    fn eat_ident(&mut self, name: &str) -> bool {
        let found = self.at_ident(name);
        if found {
            self.advance();
        }
        found
    }

    fn expect_ident(&mut self, name: &str) -> PResult<()> {
        if self.eat_ident(name) {
            Ok(())
        } else {
            Err(self.error_here(format!("expected `{name}`, found {}", self.peek())))
        }
    }

    /// The span from `start` to the end of the last consumed token.
    fn finish(&self, start: Span) -> Span {
        match self.pos.checked_sub(1).map(|index| self.tokens[index].span) {
            Some(last) if last.end >= start.start => start.to(last),
            _ => start,
        }
    }

    /// The compound `>` operator starting at the current token (see
    /// [`token::glue_greater`]).
    fn glue_greater(&self) -> Option<(TokenKind<'static>, usize)> {
        token::glue_greater(&self.tokens[self.pos..])
    }

    // ── Errors ──────────────────────────────────────────────────────────────

    #[cold]
    fn error_here(&self, message: impl Into<Box<str>>) -> CompileError {
        CompileError::at(message, self.span())
    }

    /// Rejects the `TypeScript`-only `construct` at the current token of a
    /// [`Dialect::JavaScript`] file.
    fn typescript_only(&self, construct: &str) -> PResult<()> {
        if self.is_typescript() {
            return Ok(());
        }
        Err(self.error_here(format!("{construct} can only be used in TypeScript files")))
    }

    /// Whether `TypeScript`-only syntax is parsed (and erased) rather than rejected.
    const fn is_typescript(&self) -> bool {
        matches!(self.dialect, Dialect::TypeScript)
    }

    #[cold]
    fn unexpected(&self) -> CompileError {
        self.error_here(format!("unexpected {}", self.peek()))
    }

    fn minify_mark(&mut self, index: usize, role: u8) {
        if let Some(marks) = &mut self.minify_marks { marks.push((index, role)); }
    }

    /// Consumes a statement-terminating `;`, or accepts its automatic insertion.
    fn expect_semi(&mut self) -> PResult<()> {
        if self.eat(&TokenKind::Semi) || matches!(self.peek(), TokenKind::RBrace | TokenKind::Eof) {
            Ok(())
        } else if self.newline_before() {
            self.minify_mark(self.pos, minify::ASI);
            Ok(())
        } else {
            Err(self.error_here(format!("expected `;`, found {}", self.peek())))
        }
    }

    // ── Speculation & context ───────────────────────────────────────────────

    const fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            pos: self.pos,
            cover_init: self.cover_init.len(),
            value_refs: self.value_refs.len(),
            minify_marks: match &self.minify_marks { Some(marks) => marks.len(), None => 0 },
        }
    }

    fn rewind(&mut self, checkpoint: Checkpoint) {
        self.set_pos(checkpoint.pos);
        self.cover_init.truncate(checkpoint.cover_init);
        self.value_refs.truncate(checkpoint.value_refs);
        if let Some(marks) = &mut self.minify_marks { marks.truncate(checkpoint.minify_marks); }
    }

    const fn context(&self) -> Context {
        Context {
            in_async: self.in_async,
            in_generator: self.in_generator,
            in_function: self.in_function,
            in_loop: self.in_loop,
            in_switch: self.in_switch,
            in_class: self.in_class,
            in_namespace: self.in_namespace,
            no_in: self.no_in,
        }
    }

    const fn set_context(&mut self, context: Context) {
        self.in_async = context.in_async;
        self.in_generator = context.in_generator;
        self.in_function = context.in_function;
        self.in_loop = context.in_loop;
        self.in_switch = context.in_switch;
        self.in_class = context.in_class;
        self.in_namespace = context.in_namespace;
        self.no_in = context.no_in;
    }

    /// The context of a function body (or parameter list).
    const fn function_context(&self, is_async: bool, is_generator: bool) -> Context {
        Context {
            in_async: is_async,
            in_generator: is_generator,
            in_function: true,
            in_loop: false,
            in_switch: false,
            in_class: self.in_class,
            in_namespace: false,
            no_in: false,
        }
    }

    /// Runs `f` in `context` with no enclosing labels, restoring the current
    /// context and labels afterwards whether or not `f` succeeds.
    fn with_context<T>(
        &mut self,
        context: Context,
        f: impl FnOnce(&mut Self) -> PResult<T>,
    ) -> PResult<T> {
        let saved = self.context();
        let labels = std::mem::take(&mut self.labels);
        self.set_context(context);
        let result = f(self);
        self.set_context(saved);
        self.labels = labels;
        result
    }

    /// Runs `f` with the `in` operator allowed (`allowed == true`) or excluded.
    fn with_in<T>(&mut self, allowed: bool, f: impl FnOnce(&mut Self) -> PResult<T>) -> PResult<T> {
        let saved = std::mem::replace(&mut self.no_in, !allowed);
        let result = f(self);
        self.no_in = saved;
        result
    }

    // ── Names ───────────────────────────────────────────────────────────────

    /// Whether `kind` can be a binding identifier here.
    fn is_binding_ident(&self, kind: &TokenKind) -> bool {
        match kind {
            TokenKind::Ident(_) => true,
            TokenKind::Await => !self.in_async && self.mode == Mode::Script,
            _ => false,
        }
    }

    /// Consumes a binding identifier.
    fn binding_ident(&mut self) -> PResult<(&'a str, Span)> {
        let span = self.span();
        let name = match self.peek() {
            TokenKind::Ident(name) => *name,
            TokenKind::Await if !self.in_async && self.mode == Mode::Script => "await",
            TokenKind::Await | TokenKind::Yield => {
                return Err(self.error_here(format!(
                    "{} cannot be used as an identifier here",
                    self.peek()
                )));
            }
            kind if kind.keyword_str().is_some() => {
                return Err(self.error_here(format!(
                    "reserved word {kind} cannot be used as an identifier"
                )));
            }
            _ => return Err(self.error_here(format!("expected identifier, found {}", self.peek()))),
        };
        self.advance();
        Ok((name, span))
    }

    /// Consumes an `IdentifierName` (identifiers and reserved words alike).
    fn identifier_name(&mut self) -> PResult<(&'a str, Span)> {
        let span = self.span();
        let Some(name) = self.peek().identifier_name() else {
            return Err(self.error_here(format!("expected identifier, found {}", self.peek())));
        };
        self.advance();
        Ok((name, span))
    }

    /// Consumes a string literal used as a name (module specifier, export name,
    /// enum member): it must be valid UTF-8.
    fn string_name(&mut self) -> PResult<(&'a str, Span)> {
        let span = self.span();
        let TokenKind::Str(value) = self.peek() else {
            return Err(self.error_here(format!("expected string literal, found {}", self.peek())));
        };
        let Some(text) = value.as_str() else {
            return Err(self.error_here("a string used as a name must not contain lone surrogates"));
        };
        self.advance();
        Ok((text, span))
    }

    /// Consumes a module export name: an `IdentifierName` or a string literal.
    fn module_export_name(&mut self) -> PResult<(&'a str, Span, bool)> {
        if matches!(self.peek(), TokenKind::Str(_)) {
            let (name, span) = self.string_name()?;
            Ok((name, span, true))
        } else {
            let (name, span) = self.identifier_name()?;
            Ok((name, span, false))
        }
    }
}

/// The scan for the token closing the bracket at `tokens[open]`: returns the index
/// just past it, or `None` when unbalanced.
fn skip_balanced(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            TokenKind::Eof => return None,
            _ => {}
        }
    }
    None
}


#[cfg(test)]
mod tests {
    use super::{ParseArena, parse};
    use crate::{Dialect, Mode};
    use crate::ast::*;

    fn body<'a>(arena: &'a ParseArena, source: &'a str) -> &'a [Stmt<'a>] {
        parse(source, arena, Mode::Module, Dialect::TypeScript)
            .unwrap_or_else(|err| panic!("{source:?}: {err}"))
            .body
    }

    fn expr<'a>(arena: &'a ParseArena, source: &'a str) -> Expr<'a> {
        match body(arena, source).first().copied() {
            Some(Stmt::Expr(expr, _)) => expr,
            other => panic!("{source:?}: expected an expression statement, got {other:?}"),
        }
    }

    fn fails(source: &str) {
        assert!(
            parse(source, &ParseArena::new(), Mode::Module, Dialect::TypeScript).is_err(),
            "{source:?} should be rejected"
        );
    }

    fn name<'a>(expr: &Expr<'a>) -> &'a str {
        match expr {
            Expr::Ident(name, _) => name,
            other => panic!("expected an identifier, got {other:?}"),
        }
    }

    fn var_init<'a>(stmt: &'a Stmt<'a>) -> &'a Expr<'a> {
        match stmt {
            Stmt::VarDecl { decls, .. } => decls[0].init.as_ref().expect("initializer"),
            other => panic!("expected a declaration, got {other:?}"),
        }
    }

    #[test]
    fn less_than_versus_type_arguments() {
        let arena = ParseArena::new();
        let Expr::Logical {
            op: LogicalOp::And,
            left,
            right,
            ..
        } = expr(&arena, "a < b && c > d;")
        else {
            panic!("expected `&&`");
        };
        assert!(matches!(*left, Expr::Binary { op: BinaryOp::Lt, .. }));
        assert!(matches!(*right, Expr::Binary { op: BinaryOp::Gt, .. }));

        let Expr::Call { callee, args, .. } = expr(&arena, "f<number>(1);") else {
            panic!("expected a call");
        };
        assert_eq!(name(callee), "f");
        assert_eq!(args.len(), 1);

        let Expr::Binary {
            op: BinaryOp::Gt,
            left,
            ..
        } = expr(&arena, "a < b > c;")
        else {
            panic!("expected `>`");
        };
        assert!(matches!(*left, Expr::Binary { op: BinaryOp::Lt, .. }));
        assert!(matches!(expr(&arena, "a < b >= c;"), Expr::Binary { op: BinaryOp::Ge, .. }));
        assert!(matches!(expr(&arena, "a < (b > c);"), Expr::Binary { op: BinaryOp::Lt, .. }));

        // Instantiation expressions erase their type arguments.
        assert_eq!(name(var_init(&body(&arena, "const f = id<string>;")[0])), "id");
        assert!(matches!(
            expr(&arena, "new Map<string, Array<number>>();"),
            Expr::New { .. }
        ));
        assert!(matches!(
            expr(&arena, "new Array<number>().length;"),
            Expr::Member { .. }
        ));
        assert!(matches!(
            expr(&arena, "tag<number>`x${1}`;"),
            Expr::Template { tag: Some(_), .. }
        ));
    }

    #[test]
    fn generic_arrows_and_type_assertions() {
        let arena = ParseArena::new();
        assert!(matches!(expr(&arena, "<T,>(x: T) => x;"), Expr::Arrow { .. }));
        assert!(matches!(
            expr(&arena, "<T extends object = {}>(x: T): T => x;"),
            Expr::Arrow { .. }
        ));
        assert!(matches!(
            expr(&arena, "async <const T extends readonly unknown[]>(x: T): Promise<T> => x;"),
            Expr::Arrow { is_async: true, .. }
        ));
        assert_eq!(name(&expr(&arena, "<number><unknown>x;")), "x");
        let Expr::Arrow { params, .. } = expr(&arena, "(a, b = 1, ...c: number[]): void => {};") else {
            panic!("expected an arrow");
        };
        assert_eq!(params.len(), 3);
        assert!(params[2].is_rest);
        // `async(x)` without `=>` is a call of `async`.
        assert!(matches!(expr(&arena, "async(x);"), Expr::Call { .. }));
    }

    #[test]
    fn greater_than_operators_are_glued() {
        let arena = ParseArena::new();
        assert!(matches!(expr(&arena, "a >> b;"), Expr::Binary { op: BinaryOp::Shr, .. }));
        assert!(matches!(expr(&arena, "a >>> b;"), Expr::Binary { op: BinaryOp::UShr, .. }));
        assert!(matches!(expr(&arena, "a >= b;"), Expr::Binary { op: BinaryOp::Ge, .. }));
        assert!(matches!(expr(&arena, "a >>= b;"), Expr::Assign { op: AssignOp::Shr, .. }));
        assert!(matches!(expr(&arena, "a >>>= b;"), Expr::Assign { op: AssignOp::UShr, .. }));
        fails("a > > b;");
        let stmts = body(&arena, "let x: Array<Array<number>> = [];");
        assert!(matches!(var_init(&stmts[0]), Expr::Array(..)));
    }

    #[test]
    fn primary_shortcuts_keep_cover_grammar_and_line_boundaries() {
        let arena = ParseArena::new();
        let stmts = body(&arena, "const f = async x => x; let a = f(x, x.y, x[y], x?.z); x\n++y;");
        assert!(matches!(var_init(&stmts[0]), Expr::Arrow { is_async: true, .. }));
        assert!(matches!(var_init(&stmts[1]), Expr::Call { args, .. } if args.len() == 4));
        assert!(matches!(stmts[2], Stmt::Expr(Expr::Ident("x", _), _)));
        assert!(matches!(stmts[3], Stmt::Expr(Expr::Update { prefix: true, .. }, _)));
        fails("f({ a = 1 }, x);");
        fails("function f() { return async function( ; }");
    }

    #[test]
    fn precedence_and_associativity() {
        let arena = ParseArena::new();
        let Expr::Binary {
            op: BinaryOp::Add,
            right,
            ..
        } = expr(&arena, "1 + 2 * 3 ** 2 ** 2;")
        else {
            panic!("expected `+`");
        };
        let Expr::Binary {
            op: BinaryOp::Mul,
            right,
            ..
        } = *right
        else {
            panic!("expected `*`");
        };
        let Expr::Binary {
            op: BinaryOp::Pow,
            right,
            ..
        } = *right
        else {
            panic!("expected `**`");
        };
        assert!(matches!(*right, Expr::Binary { op: BinaryOp::Pow, .. }));
        assert!(matches!(
            expr(&arena, "a = b ??= c;"),
            Expr::Assign { op: AssignOp::Assign, .. }
        ));
        assert!(matches!(expr(&arena, "a ? b : c ? d : e;"), Expr::Conditional { .. }));
        fails("a ?? b || c;");
        fails("a || b ?? c;");
        assert!(matches!(
            expr(&arena, "(a ?? b) || c;"),
            Expr::Logical { op: LogicalOp::Or, .. }
        ));
        fails("-a ** b;");
        assert!(matches!(expr(&arena, "(-a) ** b;"), Expr::Binary { op: BinaryOp::Pow, .. }));
        assert!(matches!(expr(&arena, "x in y;"), Expr::Binary { op: BinaryOp::In, .. }));
        assert!(matches!(expr(&arena, "(a, b);"), Expr::Sequence(..)));
    }

    #[test]
    fn typescript_expression_forms_are_erased() {
        let arena = ParseArena::new();
        assert!(matches!(
            expr(&arena, "(x as number) = 2;"),
            Expr::Assign { left: AssignTarget::Ident(..), .. }
        ));
        assert!(matches!(
            expr(&arena, "x! += 1;"),
            Expr::Assign { op: AssignOp::Add, left: AssignTarget::Ident(..), .. }
        ));
        assert!(matches!(expr(&arena, "(<number>x)++;"), Expr::Update { prefix: false, .. }));
        assert!(matches!(expr(&arena, "o.p!.q;"), Expr::Member { .. }));
        assert!(matches!(expr(&arena, "[1, 2] as const;"), Expr::Array(..)));
        assert!(matches!(expr(&arena, "({ port: 80 }) satisfies { port: number };"), Expr::Object(..)));
        assert!(matches!(expr(&arena, "a as number < b;"), Expr::Binary { op: BinaryOp::Lt, .. }));
        let Expr::Binary {
            op: BinaryOp::Pow,
            left,
            right,
            ..
        } = expr(&arena, "b as number ** 3 ** 2;")
        else {
            panic!("expected `**`");
        };
        assert_eq!(name(left), "b");
        assert!(matches!(*right, Expr::Binary { op: BinaryOp::Pow, .. }));
        assert!(matches!(
            expr(&arena, "1 + b satisfies number ** 2 - 1;"),
            Expr::Binary { op: BinaryOp::Sub, .. }
        ));
        assert!(matches!(expr(&arena, "undefined;"), Expr::Undefined(_)));
        // `!` after a line break is a new statement.
        let stmts = body(&arena, "var n = a\n!b;");
        assert_eq!(stmts.len(), 2);
        assert!(matches!(&stmts[1], Stmt::Expr(Expr::Unary { op: UnaryOp::Not, .. }, _)));
    }

    #[test]
    fn arrows_in_conditionals() {
        let arena = ParseArena::new();
        let Expr::Conditional {
            consequent,
            alternate,
            ..
        } = expr(&arena, "t ? (y) : z => z;")
        else {
            panic!("expected `?:`");
        };
        assert_eq!(name(consequent), "y");
        assert!(matches!(*alternate, Expr::Arrow { .. }));
        let Expr::Conditional { consequent, .. } = expr(&arena, "t ? (n: number): number => n * 2 : null;") else {
            panic!("expected `?:`");
        };
        assert!(matches!(*consequent, Expr::Arrow { .. }));
        let Expr::Conditional {
            consequent,
            alternate,
            ..
        } = expr(&arena, "t ? (n): string => 'r' + n : (n) => n;")
        else {
            panic!("expected `?:`");
        };
        assert!(matches!(*consequent, Expr::Arrow { .. }));
        assert!(matches!(*alternate, Expr::Arrow { .. }));
        let Expr::Conditional { consequent, .. } = expr(&arena, "t ? (a) : (b);") else {
            panic!("expected `?:`");
        };
        assert_eq!(name(consequent), "a");
    }

    #[test]
    fn optional_chains() {
        let arena = ParseArena::new();
        let Expr::OptionalChain(inner, _) = expr(&arena, "a?.b.c(1)?.[0];") else {
            panic!("expected an optional chain");
        };
        let Expr::Member {
            object,
            optional: true,
            prop: MemberProp::Computed(_),
            ..
        } = *inner
        else {
            panic!("expected `?.[0]`");
        };
        let Expr::Call {
            callee,
            optional: false,
            ..
        } = *object
        else {
            panic!("expected a call");
        };
        let Expr::Member {
            object,
            optional: false,
            ..
        } = *callee
        else {
            panic!("expected `.c`");
        };
        assert!(matches!(*object, Expr::Member { optional: true, .. }));

        let Expr::Member { object, .. } = expr(&arena, "(a?.b).c;") else {
            panic!("expected a member");
        };
        assert!(matches!(*object, Expr::OptionalChain(..)));
        assert!(matches!(expr(&arena, "f?.(x);"), Expr::OptionalChain(..)));
        fails("a?.b = 1;");
        fails("a?.b`t`;");
        fails("new a?.b();");
    }

    #[test]
    fn destructuring() {
        let arena = ParseArena::new();
        let Expr::Assign {
            left: AssignTarget::Pattern(Pattern::Array { elems, .. }),
            ..
        } = expr(&arena, "[a, b] = [b, a];")
        else {
            panic!("expected an array pattern");
        };
        assert_eq!(elems.len(), 2);
        let Expr::Assign {
            left: AssignTarget::Pattern(Pattern::Object { props, rest, .. }),
            ..
        } = expr(&arena, "({a, b: c = 1, ...rest} = obj);")
        else {
            panic!("expected an object pattern");
        };
        assert_eq!(props.len(), 2);
        assert!(props[1].default.is_some());
        assert!(rest.is_some());
        assert!(matches!(expr(&arena, "[{ a = 1 }, x.y] = [{}, 2];"), Expr::Assign { .. }));
        fails("({a = 1});");
        fails("x = {a = 1};");
        fails("f({a = 1});");
        fails("[...a, b] = c;");
        fails("a + b = c;");

        let stmts = body(&arena, "let { p, q = 2, ...r } = o, [s, , ...t] = u;");
        let Stmt::VarDecl { decls, .. } = &stmts[0] else {
            panic!("expected a declaration");
        };
        assert!(matches!(&decls[0].pat, Pattern::Object { props, rest: Some(_), .. } if props.len() == 2));
        assert!(matches!(&decls[1].pat, Pattern::Array { elems, .. } if elems.len() == 3));
        fails("let [a];");
        fails("const b;");
    }

    #[test]
    fn asi_and_restricted_productions() {
        let arena = ParseArena::new();
        let stmts = body(&arena, "let a = 1\nlet b = 2\na\n++b\nfunction f() { return\n1 }");
        assert_eq!(stmts.len(), 5);
        let Stmt::FuncDecl(func) = &stmts[4] else {
            panic!("expected a function");
        };
        assert!(matches!(func.body[0], Stmt::Return(None, _)));
        fails("throw\nx;");
        fails("let a = 1 let b = 2");
        fails("x\n=> y;");
        fails("a\n?.b;\n++");
    }

    #[test]
    fn contextual_keywords_stay_identifiers() {
        let arena = ParseArena::new();
        let stmts = body(&arena, 
            "var type = 1, declare = 2, abstract = 3, namespace = 4, module = 5;
            type
            Foo = 1;
            declare
            const fromDeclare = 2;
            namespace
            Bar = 3;
            abstract
            class AfterAbstract {}
            let k = type as
                number;
            type: for (;;) { break type; }
            declare: { r.push(1); }
            var o = { async: 1, get: 2, set: 3, static: 4, type: 5, of: 6 };",
        );
        assert_eq!(stmts.len(), 13);
        assert!(matches!(&stmts[1], Stmt::Expr(Expr::Ident(name, _), _) if *name == "type"));
        assert!(matches!(&stmts[8], Stmt::ClassDecl(_)));
        assert!(matches!(&stmts[10], Stmt::Labeled { .. }));
        assert!(matches!(&stmts[11], Stmt::Labeled { .. }));
    }

    #[test]
    fn type_declarations_are_erased() {
        let arena = ParseArena::new();
        let source = r"
            interface I<T> extends J { a?: T; readonly b: number; [k: string]: unknown; m?(): void; new (x: number): I<T>; <U>(u: U): U }
            type A<in out T, const U = T> = T | U;
            type M<T> = { +readonly [K in keyof T as `get${Capitalize<string & K>}`]+?: () => T[K] };
            type C<T> = T extends (infer U extends string)[] ? U : T extends Promise<infer V> ? V : never;
            declare var v: number;
            declare let l1: string, l2: number;
            declare const c: number;
            declare function f(x: number): void;
            declare class D<T> extends Object implements I<T> { m(): void; }
            declare enum E { A }
            declare const enum F { A }
            declare namespace N { const x: number; }
            declare module DeclaredModule { }
            declare module 'm' { export function g(): void; export default g; }
            declare global { interface G {} }
            namespace Types { export interface I {} export type T = number; namespace Deep { export type U = string; } }
            function over(x: string): string;
            export type { I };
            export type * from './t';
            export interface Exported {}
            export declare const dc: number;
            import type { X } from './x';
            import { type Y } from './y';
            import type Z from './z';
            export as namespace UMD;
        ";
        assert!(body(&arena, source).is_empty());
        fails("declare function f() {}");
    }

    #[test]
    fn type_grammar() {
        let arena = ParseArena::new();
        let source = r#"
            type Prim = any | unknown | never | void | null | undefined | object | number | bigint | string | boolean | symbol;
            type Lit = 1 | -1 | 1n | -2n | "s" | `t` | true | false;
            type Tpl<T extends string> = `a${T}b${Uppercase<T>}c`;
            type Fn = (a: number, b?: string, ...c: number[]) => void;
            type GenFn = <T>(x: T) => T;
            type Ctor = new <T>(x: T) => object;
            type AbsCtor = abstract new () => object;
            type Obj = { a: number; b?: string; readonly c: boolean; -readonly [K in "d"]-?: number };
            type Indexed = Obj["a"] | Obj[keyof Obj] | string[][number];
            type Tuple = [first: number, second?: string, ...rest: boolean[]] | readonly [number, string];
            type Q = typeof globalThis.Math.PI | keyof typeof Math;
            type Imp = typeof import("./assert.js") | import("./assert.js").Foo<number>;
            type Pred = (x: unknown) => x is string;
            type Asserts = (x: unknown) => asserts x is string;
            type ThisPred = { isFoo(): this is Obj };
            type Nested = Array<Array<Map<string, Set<number>>>>;
            type Unique = { readonly k: unique symbol };
            type Parens = (string | number)[] | (() => void) | ((x: number) => string)[];
            type Leading = | "a" | "b";
            type LeadingAnd = & { a: 1 } & { b: 2 };
            type Accessors = { get x(): number; set x(v: number) };
            let d: [x: number, y?: string, ...rest: boolean[]] = [1];
            let ctor: abstract new (...args: unknown[]) => object;
            let sym: unique symbol;
            let b!: string;
            let n: number = 1;
        "#;
        let stmts = body(&arena, source);
        assert_eq!(stmts.len(), 5);
        let Stmt::VarDecl { decls, .. } = &stmts[4] else {
            panic!("expected a declaration");
        };
        assert_eq!(decls[0].type_hint, TypeHint::Number);
        fails("let x: = 1;");
        fails("function f(x: number: string) {}");
    }

    #[test]
    fn functions_and_parameters() {
        let arena = ParseArena::new();
        let stmts = body(&arena, 
            "function withThis(this: { k: number }, n: number): number { return this.k + n; }
            function isString(x: unknown): x is string { return typeof x === 'string'; }
            function assertNum(x: unknown): asserts x is number {}
            function assertThis(this: object): asserts this {}
            function defaults({ p, q }: { p: number; q?: number } = { p: 1 }, [r]: [number] = [2]): number { return p + r; }
            async function* gen() { yield* other(); await x; }",
        );
        assert_eq!(stmts.len(), 6);
        let Stmt::FuncDecl(with_this) = &stmts[0] else {
            panic!("expected a function");
        };
        assert_eq!(with_this.params.len(), 1);
        assert_eq!(with_this.params[0].type_hint, TypeHint::Number);
        let Stmt::FuncDecl(generator) = &stmts[5] else {
            panic!("expected a function");
        };
        assert!(generator.is_async && generator.is_generator);
        fails("function f() { yield 1; }");
        fails("function f() { await 1; }");
        fails("return 1;");
    }

    #[test]
    fn classes() {
        let arena = ParseArena::new();
        let stmts = body(&arena, 
            "abstract class Shape {
                abstract area(): number;
                abstract readonly kind: string;
                toString(): string { return this.kind + this.area(); }
            }
            class Square extends Shape implements Iterable<number> {
                readonly kind = 'sq';
                [key: string]: unknown;
                declare extra: number;
                static readonly count: number = 0;
                private static secret?: string;
                definite!: number;
                #p = 1;
                constructor(private side: number, public readonly y = 2) { super(); }
                overload(x: string): string;
                overload(x: unknown): unknown { return x; }
                get area2() { return 1 }
                set area2(v) {}
                static { this.count; }
                *[Symbol.iterator](): Iterator<number> { yield this.side; }
                has(o) { return #p in o && o.#p === 1; }
            }
            class M { readonly = 1; declare() { return 2; } abstract?: number; static public = 3; get<T>(x: T) { return x; } set?: number; is = 4; }
            class Pair<in out K, const V = unknown> extends Map<K, V> {}
            const Box = class<T> { constructor(public v: T) {} };",
        );
        assert_eq!(stmts.len(), 5);
        let Stmt::ClassDecl(shape) = &stmts[0] else {
            panic!("expected a class");
        };
        assert_eq!(shape.members.len(), 1);
        let Stmt::ClassDecl(square) = &stmts[1] else {
            panic!("expected a class");
        };
        assert_eq!(square.members.len(), 12);
        assert!(square.super_class.is_some());
        let constructor = square
            .members
            .iter()
            .find_map(|member| match member {
                ClassMember::Constructor { params, .. } => Some(params),
                _ => None,
            })
            .expect("constructor");
        assert_eq!(constructor[0].prop_assign, Some("side"));
        assert_eq!(constructor[1].prop_assign, Some("y"));
        assert!(square
            .members
            .iter()
            .any(|member| matches!(member, ClassMember::Field { key: PropKey::Private(name), .. } if *name == "p")));
        let Stmt::ClassDecl(modifiers) = &stmts[2] else {
            panic!("expected a class");
        };
        assert_eq!(modifiers.members.len(), 7);
        assert!(matches!(
            &modifiers.members[3],
            ClassMember::Field { key: PropKey::Ident(name), is_static: true, .. } if *name == "public"
        ));
        fails("class C { m(@dec x) {} }");
        fails("@dec class C {}");
        fails("class C { constructor() {} constructor() {} }");
        fails("function f() { return this.#x; }");
    }

    #[test]
    fn enums_and_namespaces() {
        let arena = ParseArena::new();
        let stmts = body(&arena, 
            "enum E { A, B = 5, 'c' = 1, D = B + 1, }
            const enum F { X }
            namespace A.B.C { export const v = 1; }
            namespace Outer {
                const secret = 10;
                export namespace Inner { export const w = secret + 1; }
                export import Alias = Inner.w;
                export function f() {}
            }
            import Alias = Outer.Inner;
            import TypeAlias = Types.T;
            use(Alias);",
        );
        assert_eq!(stmts.len(), 6);
        assert!(matches!(&stmts[0], Stmt::EnumDecl { members, is_const: false, .. } if members.len() == 4));
        assert!(matches!(&stmts[1], Stmt::EnumDecl { is_const: true, .. }));
        let Stmt::NamespaceDecl { name, body, .. } = &stmts[2] else {
            panic!("expected a namespace");
        };
        assert_eq!(*name, "A");
        let [Stmt::Export(ExportDecl::Named { decl: Some(inner), .. }, _)] = *body else {
            panic!("expected `export namespace B`");
        };
        assert!(matches!(&**inner, Stmt::NamespaceDecl { name, .. } if *name == "B"));
        let Stmt::NamespaceDecl { body, .. } = &stmts[3] else {
            panic!("expected a namespace");
        };
        assert_eq!(body.len(), 4);
        assert!(matches!(
            &body[2],
            Stmt::Export(ExportDecl::Named { decl: Some(decl), .. }, _)
                if matches!(&**decl, Stmt::VarDecl { kind: VarKind::Const, .. })
        ));
        // `TypeAlias` is never read, so it is erased like a type.
        assert!(matches!(&stmts[4], Stmt::VarDecl { kind: VarKind::Const, .. }));
        assert!(matches!(&stmts[5], Stmt::Expr(..)));
        fails("namespace N { return; }");
        fails("namespace N { export default 1; }");
    }

    #[test]
    fn modules() {
        let arena = ParseArena::new();
        let stmts = body(&arena, 
            r#"import { type A, b } from "m";
            import { type C } from "m2";
            import "./side";
            import d, * as ns from "x";
            import def, { e as f, "str" as g, default as h } from "y" with { type: "json" };
            import type T from "t";
            import req = require("r");
            export { b as default, d };
            export * from "y";
            export * as z from "z";
            export default function () {}
            export const q = 1;
            export async function af() {}
            export abstract class K {}
            export enum En { A }
            export type U = 1;"#,
        );
        assert_eq!(stmts.len(), 13);
        assert!(matches!(&stmts[0], Stmt::Import(ImportDecl { specifiers, .. }) if specifiers.len() == 1));
        assert!(matches!(&stmts[1], Stmt::Import(ImportDecl { specifiers, source, .. }) if specifiers.is_empty() && &**source == "./side"));
        assert!(matches!(&stmts[2], Stmt::Import(ImportDecl { specifiers, .. }) if matches!(*specifiers, [ImportSpecifier::Default(_), ImportSpecifier::Namespace(_)])));
        assert!(matches!(&stmts[3], Stmt::Import(ImportDecl { specifiers, .. }) if specifiers.len() == 4));
        assert!(matches!(&stmts[4], Stmt::Import(ImportDecl { specifiers, .. }) if matches!(*specifiers, [ImportSpecifier::Namespace(_)])));
        assert!(matches!(&stmts[5], Stmt::Export(ExportDecl::Named { specifiers, source: None, decl: None, .. }, _) if specifiers.len() == 2));
        assert!(matches!(&stmts[6], Stmt::Export(ExportDecl::All { alias: None, .. }, _)));
        assert!(matches!(&stmts[7], Stmt::Export(ExportDecl::All { alias: Some(_), .. }, _)));
        assert!(matches!(&stmts[8], Stmt::Export(ExportDecl::DefaultFunc(FuncExpr { name: None, .. }), _)));
        assert!(matches!(&stmts[9], Stmt::Export(ExportDecl::Named { decl: Some(_), .. }, _)));
        assert!(parse("import x from 'y';", &arena, Mode::Script, Dialect::TypeScript).is_err());
        assert!(parse("export const a = 1;", &arena, Mode::Script, Dialect::TypeScript).is_err());
        assert!(parse("import.meta;", &arena, Mode::Script, Dialect::TypeScript).is_err());
        assert!(parse("await x;", &arena, Mode::Module, Dialect::TypeScript).is_ok());
        assert!(parse("import('x');", &arena, Mode::Script, Dialect::TypeScript).is_ok());
        fails(r#"import x from "\uD800";"#);
        fails(r#"export { "s" };"#);
    }

    #[test]
    fn statements() {
        let arena = ParseArena::new();
        let stmts = body(&arena, 
            "for (const [k, v] of m) {}
            for (x in o) {}
            for (let i: number = 0; i < 3; i++) sum += i;
            for await (const x of xs) {}
            for ([a, b] of pairs) {}
            outer: for (;;) { inner: for (;;) { continue outer; } }
            switch (x) { case 1: break; default: }
            try {} catch {}
            try {} catch (e: unknown) {} finally {}
            do x++; while (x < 3) y();
            if (a) b(); else c();
            while (true) break;
            lbl: { break lbl; }
            debugger;
            ;",
        );
        assert_eq!(stmts.len(), 16);
        assert!(matches!(&stmts[0], Stmt::ForOf { left: ForEachLeft::VarDecl { kind: VarKind::Const, .. }, .. }));
        assert!(matches!(&stmts[1], Stmt::ForIn { left: ForEachLeft::Pattern(Pattern::Ident(..)), .. }));
        assert!(matches!(&stmts[2], Stmt::For { init: Some(ForInit::VarDecl { .. }), .. }));
        assert!(matches!(&stmts[3], Stmt::ForOf { is_await: true, .. }));
        assert!(matches!(&stmts[4], Stmt::ForOf { left: ForEachLeft::Pattern(Pattern::Array { .. }), .. }));
        fails("continue;");
        fails("break;");
        fails("foo: { continue foo; }");
        fails("for (var x = 0 in o) {}");
        fails("for (let a, b of c) {}");
        fails("with (o) {}");
        fails("switch (x) { default: default: }");
        fails("try {}");
        fails("if (x) let y = 1;");
        fails("delete x;");
    }

    #[test]
    fn using_declarations() {
        let arena = ParseArena::new();
        let stmts = body(&arena, 
            "using a: Disposable = r(), b = null;
            await using c = r();
            {
                using d = r() as Disposable;
            }
            for (using x of xs) {}
            for (await using y of ys) {}
            for await (using z of zs) {}
            for (using h = r(), n = null; ;) break;
            let using = [1];
            using[0];
            using
            x;
            for (using of [2]) {}
            for (using in o) {}
            for (using of = null; ;) break;
            async function f() { await using\nx; }",
        );
        assert_eq!(stmts.len(), 15);
        let Stmt::VarDecl { kind: VarKind::Using, decls, .. } = &stmts[0] else {
            panic!("expected a `using` declaration, got {:?}", stmts[0]);
        };
        assert_eq!(decls.len(), 2);
        assert!(matches!(&stmts[1], Stmt::VarDecl { kind: VarKind::AwaitUsing, .. }));
        assert!(matches!(&stmts[2], Stmt::Block(body, _) if matches!(&body[0], Stmt::VarDecl { kind: VarKind::Using, .. })));
        assert!(matches!(&stmts[3], Stmt::ForOf { is_await: false, left: ForEachLeft::VarDecl { kind: VarKind::Using, .. }, .. }));
        assert!(matches!(&stmts[4], Stmt::ForOf { is_await: false, left: ForEachLeft::VarDecl { kind: VarKind::AwaitUsing, .. }, .. }));
        assert!(matches!(&stmts[5], Stmt::ForOf { is_await: true, left: ForEachLeft::VarDecl { kind: VarKind::Using, .. }, .. }));
        assert!(matches!(&stmts[6], Stmt::For { init: Some(ForInit::VarDecl { kind: VarKind::Using, decls, .. }), .. } if decls.len() == 2));
        // `using` stays an identifier everywhere a declaration cannot start.
        assert!(matches!(&stmts[7], Stmt::VarDecl { kind: VarKind::Let, .. }));
        assert!(matches!(&stmts[8], Stmt::Expr(Expr::Member { .. }, _)));
        assert!(matches!(&stmts[9], Stmt::Expr(Expr::Ident(..), _)));
        assert!(matches!(&stmts[10], Stmt::Expr(Expr::Ident(..), _)));
        assert!(matches!(&stmts[11], Stmt::ForOf { left: ForEachLeft::Pattern(Pattern::Ident(..)), .. }));
        assert!(matches!(&stmts[12], Stmt::ForIn { left: ForEachLeft::Pattern(Pattern::Ident(..)), .. }));
        assert!(matches!(&stmts[13], Stmt::For { init: Some(ForInit::VarDecl { kind: VarKind::Using, .. }), .. }));
        let Stmt::FuncDecl(func) = &stmts[14] else {
            panic!("expected a function");
        };
        assert!(matches!(func.body, [Stmt::Expr(Expr::Await(..), _), Stmt::Expr(Expr::Ident(..), _)]));
        assert!(parse("function f() { using x = r(); } { using y = r(); } for (using z of zs) {}", &arena, Mode::Script, Dialect::TypeScript).is_ok());
        assert!(parse("let using = 1; using + 1;", &arena, Mode::Script, Dialect::TypeScript).is_ok());
        assert!(parse("using x = null;", &arena, Mode::Script, Dialect::TypeScript).is_err());
        assert!(parse("using x: Disposable = null;", &arena, Mode::Script, Dialect::TypeScript).is_err());
        assert!(parse("(function () { await using x = null; })", &arena, Mode::Script, Dialect::TypeScript).is_err());
        assert!(parse("(function () { using await = null; return 1; })", &arena, Mode::Script, Dialect::TypeScript).is_ok());
        fails("switch (1) { case 1: using x = null; }");
        fails("switch (1) { default: using x = null; }");
        fails("function f() { if (1) using x = null; }");
        fails("function f() { l: using x = null; }");
        fails("function f() { while (0) using x = null; }");
        fails("function f() { for (using x in {}); }");
        fails("function f() { for (using x = null of []); }");
        fails("function f() { for (using x, y of []); }");
        fails("function f() { using x; }");
        fails("function f() { using x: Disposable; }");
        fails("function f() { using x = null, y; }");
        fails("function f() { using x = null, [y] = []; }");
        fails("function f() { using x = null, { y } = {}; }");
        fails("function f() { using { x }: Disposable = null; }");
        fails("function f() { using let = null; }");
        fails("function* g() { using yield = null; }");
        fails("async function f() { using await = null; }");
        fails("async function f() { await\nusing x = null; }");
        fails("async function f() { if (1) await using x = null; }");
        fails("async function f() { switch (1) { case 1: await using x = null; } }");
        fails("function f() { await using x = null; }");
        fails("declare using x: Disposable;");
        fails("export using x = null;");
        fails("export await using x = null;");
    }

    #[test]
    fn templates() {
        let arena = ParseArena::new();
        let Expr::Template { quasis, exprs, tag: None, .. } = expr(&arena, "`a${b}c${`d${e}`}`;") else {
            panic!("expected a template");
        };
        assert_eq!(quasis.len(), 3);
        assert_eq!(exprs.len(), 2);
        assert!(matches!(&exprs[1], Expr::Template { .. }));
        fails("`\\unicode`;");
        let Expr::Template { quasis, tag: Some(_), .. } = expr(&arena, "tag`\\unicode`;") else {
            panic!("expected a tagged template");
        };
        assert!(quasis[0].cooked.is_none());
    }

    #[test]
    fn object_literals() {
        let arena = ParseArena::new();
        let Expr::Object(props, _) = expr(&arena, 
            "({ a, b: 1, [c]: 2, 'd-e': 3, 4: 5, 10n: 6, m() {}, get g() { return 1; }, set s(v) {}, async *ag() {}, m2<T>(x: T): T { return x; }, ...rest });",
        ) else {
            panic!("expected an object");
        };
        assert_eq!(props.len(), 12);
        assert!(matches!(&props[5], ObjectProp::KeyValue { key: PropKey::Str(key), .. } if &**key == "10"));
        assert!(matches!(&props[9], ObjectProp::Method { is_async: true, is_generator: true, .. }));
        fails("({ get g(x) {} });");
        fails("({ set s() {} });");
    }

    #[test]
    fn namespace_declare_exports() {
        let arena = ParseArena::new();
        let stmts = body(&arena, 
            "namespace N { export declare let a: number, b; export declare function f(): void; \
             export declare class C {} export declare type T = 1; \
             export declare namespace M { let x: number; } }",
        );
        let [Stmt::NamespaceDecl { body: members, .. }] = stmts else {
            panic!("expected one namespace, got {stmts:?}");
        };
        let names: Vec<&str> = members
            .iter()
            .flat_map(|stmt| match stmt {
                Stmt::Export(ExportDecl::Declare(names), _) => names.iter().map(|(name, _)| *name),
                other => panic!("expected `export declare`, got {other:?}"),
            })
            .collect();
        assert_eq!(names, ["a", "b", "f", "C", "M"]);
        assert!(body(&arena, "export declare let x: number;").is_empty());
        fails("namespace N { export declare let [a]: number[]; }");
    }

    fn javascript<'a>(arena: &'a ParseArena, source: &'a str, mode: Mode) -> Result<&'a [Stmt<'a>], crate::CompileError> {
        parse(source, arena, mode, Dialect::JavaScript).map(|program| program.body)
    }

    #[test]
    fn javascript_rejects_typescript_syntax() {
        let arena = ParseArena::new();
        for source in [
            "let x: number = 1;",
            "let x!: number;",
            "enum E { A }",
            "const enum E { A }",
            "function f<T>(x: T) {}",
            "function f(x?) {}",
            "function f(this: Window) {}",
            "function f(): void {}",
            "function f(); function f() {}",
            "type T = number;",
            "interface I {}",
            "declare let x;",
            "namespace N {}",
            "module N {}",
            "abstract class A {}",
            "class A<T> {}",
            "class A extends B<C> {}",
            "class A implements I {}",
            "class A { x: number; }",
            "class A { x?; }",
            "class A { private x = 1; }",
            "class A { readonly x = 1; }",
            "class A { constructor(public x) {} }",
            "class A { m(); m() {} }",
            "class A { [key: string]: any; }",
            "x as any;",
            "x as const;",
            "x satisfies T;",
            "<T>x;",
            "x!.y;",
            "<T>(x) => x;",
            "(x: number) => x;",
            "(x): number => x;",
            "try {} catch (e: unknown) {}",
            "({ m<T>() {} });",
            "import type { A } from 'a';",
            "import type A from 'a';",
            "import { type A } from 'a';",
            "import A = require('a');",
            "export type { A };",
            "export type T = 1;",
            "export = x;",
            "export as namespace N;",
            "export declare const x;",
            "export default abstract class {}",
            "export default interface I {}",
        ] {
            assert!(javascript(&arena, source, Mode::Module).is_err(), "{source:?} should be rejected as JavaScript");
            assert!(
                parse(source, &arena, Mode::Module, Dialect::TypeScript).is_ok(),
                "{source:?} should parse as TypeScript"
            );
        }
        let error = javascript(&arena, "let x: number = 1;", Mode::Script).unwrap_err();
        assert_eq!(&*error.message, "type annotations can only be used in TypeScript files");
    }

    #[test]
    fn javascript_keeps_contextual_words_and_operators() {
        let arena = ParseArena::new();
        for source in [
            "let type = 1, as = 2, satisfies = 3, declare = 4, namespace = 5, module = 6;",
            "let abstract = 7, readonly = 8, override = 9, accessor = 10;",
            "type = as + satisfies; declare; namespace\nN; module\nM;",
            "let a = 1, b = 2, c = 3; a < b > c; a < b >= c;",
            "a ? (b) : c; a ? (b) : (c) => c; a ? (b) : c => d;",
            "x != y; x !== y; !x;",
            "async < b; async(x); async (x) => x;",
            "class A { static x = 1; readonly() {} declare = 1; abstract\nfoo() {} get as() { return 1; } }",
            "class A { constructor(readonly, override) {} }",
            "function f(a, b = 1, ...c) {} (function () {}); ({ m() {}, type: 1, as: 2 });",
            "import type from 'a'; import { type as t, as } from 'b'; export { type, t, as };",
            "label: for (const x of y) { continue label; }",
        ] {
            let js = javascript(&arena, source, Mode::Module).unwrap_or_else(|error| panic!("{source:?}: {error}"));
            let ts = parse(source, &arena, Mode::Module, Dialect::TypeScript)
                .unwrap_or_else(|error| panic!("{source:?}: {error}"))
                .body;
            assert_eq!(js, ts, "{source:?} parses differently as JavaScript");
        }
        // Never type arguments in JavaScript: `(f < g) > (h)`.
        let js = javascript(&arena, "f < g > (h);", Mode::Module).expect("comparisons");
        assert!(matches!(
            js,
            [Stmt::Expr(Expr::Binary { op: BinaryOp::Gt, left, .. }, _)]
                if matches!(&**left, Expr::Binary { op: BinaryOp::Lt, .. })
        ));
    }

    #[test]
    fn dialect_follows_the_extension() {
        for name in ["a.js", "dir/b.MJS", "c.cjs", "e.jsx"] {
            assert_eq!(Dialect::of_filename(name), Dialect::JavaScript, "{name}");
        }
        for name in ["a.ts", "b.mts", "c.cts", "f.tsx", "node:fs", "d.json", "js"] {
            assert_eq!(Dialect::of_filename(name), Dialect::TypeScript, "{name}");
        }
    }
}

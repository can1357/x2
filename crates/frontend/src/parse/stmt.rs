//! Statements: start rules, blocks, simple and compound statements, and the
//! statement-level `invalid_*` rules of `Grammar/python.gram`.
//!
//! Soft keywords decide by lookahead: `type NAME` starts a type alias;
//! `match` starts a `match` statement only when `match subject_expr ':' NEWLINE`
//! parses (a snapshot is restored otherwise, and the line is re-parsed as a
//! simple statement). A parenthesized `with` item list is tried first and
//! falls back to a parenthesized expression, as the PEG's ordered choice does.

use super::expr::ParamStyle;
use super::{PResult, Parser, is_generic, prefer_specific};
use crate::ast::{
    Alias, Ast, Constant, ExceptHandler, Expr, ExprContext, ExprId, List, MatchCase, Mod, Mode,
    Name, Operator, Stmt, StmtId, TypeCommentOwner, TypeParam, WithItem,
};
use crate::token::{Keyword, Token, TokenKind};
use crate::{CompileWarning, SyntaxError, SyntaxErrorKind};

/// Which kind of `except` clauses a `try` statement has.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HandlerKind {
    /// `except E:` (`Try`).
    Plain,
    /// `except* E:` (`TryStar`).
    Star,
}

impl HandlerKind {
    const fn keyword(self) -> &'static str {
        match self {
            Self::Plain => "except",
            Self::Star => "except*",
        }
    }
}

/// The operator of an augmented assignment token.
const fn augassign_operator(kind: TokenKind) -> Option<Operator> {
    Some(match kind {
        TokenKind::PlusEqual => Operator::Add,
        TokenKind::MinEqual => Operator::Sub,
        TokenKind::StarEqual => Operator::Mult,
        TokenKind::AtEqual => Operator::MatMult,
        TokenKind::SlashEqual => Operator::Div,
        TokenKind::PercentEqual => Operator::Mod,
        TokenKind::AmperEqual => Operator::BitAnd,
        TokenKind::VbarEqual => Operator::BitOr,
        TokenKind::CircumflexEqual => Operator::BitXor,
        TokenKind::LeftShiftEqual => Operator::LShift,
        TokenKind::RightShiftEqual => Operator::RShift,
        TokenKind::DoubleStarEqual => Operator::Pow,
        TokenKind::DoubleSlashEqual => Operator::FloorDiv,
        _ => return None,
    })
}

/// How CPython names an expression in error messages (`_PyPegen_get_expr_name`).
pub(super) fn expr_name(ast: &Ast, expr: ExprId) -> &'static str {
    match ast[expr] {
        Expr::Attribute { .. } => "attribute",
        Expr::Subscript { .. } => "subscript",
        Expr::Starred { .. } => "starred",
        Expr::Name { .. } => "name",
        Expr::List { .. } => "list",
        Expr::Tuple { .. } => "tuple",
        Expr::Lambda { .. } => "lambda",
        Expr::Call { .. } => "function call",
        Expr::BoolOp { .. } | Expr::BinOp { .. } | Expr::UnaryOp { .. } => "expression",
        Expr::GeneratorExp { .. } => "generator expression",
        Expr::Yield { .. } | Expr::YieldFrom { .. } => "yield expression",
        Expr::Await { .. } => "await expression",
        Expr::ListComp { .. } => "list comprehension",
        Expr::SetComp { .. } => "set comprehension",
        Expr::DictComp { .. } => "dict comprehension",
        Expr::Dict { .. } => "dict literal",
        Expr::Set { .. } => "set display",
        Expr::JoinedStr { .. } | Expr::FormattedValue { .. } => "f-string expression",
        Expr::TemplateStr { .. } | Expr::Interpolation { .. } => "t-string expression",
        Expr::Constant { value, .. } => match ast.constant(value) {
            Constant::None => "None",
            Constant::Bool(true) => "True",
            Constant::Bool(false) => "False",
            Constant::Ellipsis => "ellipsis",
            _ => "literal",
        },
        Expr::Compare { .. } => "comparison",
        Expr::IfExp { .. } => "conditional expression",
        Expr::NamedExpr { .. } => "named expression",
        Expr::Slice { .. } => "slice",
    }
}

impl Parser<'_> {
    // ── start rules ─────────────────────────────────────────────────────────

    /// Run the start rule of `mode`: `file`, `interactive`, `eval` or `func_type`.
    pub(super) fn start(&mut self, mode: Mode) -> PResult<Mod> {
        match mode {
            Mode::Module => {
                let body = self.ast.begin::<StmtId>();
                while !self.at(TokenKind::EndMarker) {
                    self.statement()?;
                }
                Ok(Mod::Module {
                    body: self.ast.end(body),
                })
            }
            Mode::Interactive => {
                let body = self.ast.begin::<StmtId>();
                if matches!(self.peek().kind, TokenKind::Newline | TokenKind::EndMarker) {
                    return Err(self.invalid_syntax());
                }
                let start = self.snapshot();
                self.interactive_statement()
                    .map_err(|error| self.invalid_statement(start, error))?;
                self.expect(TokenKind::EndMarker)?;
                Ok(Mod::Interactive {
                    body: self.ast.end(body),
                })
            }
            Mode::Expression => {
                let body = self.expressions()?;
                self.expect_end_of_input()?;
                Ok(Mod::Expression { body })
            }
            Mode::FunctionType => self.func_type(),
        }
    }

    /// `NEWLINE* ENDMARKER`
    fn expect_end_of_input(&mut self) -> PResult<()> {
        while self.eat(TokenKind::Newline).is_some() {}
        self.expect(TokenKind::EndMarker)?;
        Ok(())
    }

    /// `func_type: '(' [type_expressions] ')' '->' expression NEWLINE* ENDMARKER`;
    /// the `*`/`**` markers of `type_expressions` are dropped.
    fn func_type(&mut self) -> PResult<Mod> {
        self.expect(TokenKind::Lpar)?;
        let argtypes = self.ast.begin::<ExprId>();
        if !self.at(TokenKind::Rpar) {
            // 0: positional types, 1: after `*x`, 2: after `**x`.
            let mut stars = 0;
            loop {
                let level = if self.eat(TokenKind::Star).is_some() {
                    1
                } else if self.eat(TokenKind::DoubleStar).is_some() {
                    2
                } else {
                    0
                };
                if level <= stars && stars != 0 {
                    return Err(self.invalid_syntax());
                }
                stars = level.max(stars);
                let argtype = self.expression()?;
                self.ast.push(argtype);
                if self.eat(TokenKind::Comma).is_none() {
                    break;
                }
            }
        }
        self.expect(TokenKind::Rpar)?;
        self.expect(TokenKind::Rarrow)?;
        let returns = self.expression()?;
        self.expect_end_of_input()?;
        Ok(Mod::FunctionType {
            argtypes: self.ast.end(argtypes),
            returns,
        })
    }

    /// `expressions`: `expression (',' expression)* [',']`, a `Tuple` when there is a comma.
    fn expressions(&mut self) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        let first = self.expression()?;
        self.expressions_tail(lo, first)
    }

    /// The rest of `expressions` after its first item `first`, which starts at `lo`.
    fn expressions_tail(&mut self, lo: u32, first: ExprId) -> PResult<ExprId> {
        if !self.at(TokenKind::Comma) {
            return Ok(first);
        }
        let elts = self.ast.begin::<ExprId>();
        self.ast.push(first);
        while self.eat(TokenKind::Comma).is_some() {
            if matches!(
                self.peek().kind,
                TokenKind::Colon | TokenKind::Newline | TokenKind::EndMarker
            ) || self.at_keyword(Keyword::As)
            {
                break;
            }
            let element = self.expression()?;
            self.ast.push(element);
        }
        let elts = self.ast.end(elts);
        Ok(self.ast.new_expr(
            Expr::Tuple {
                elts,
                ctx: ExprContext::Load,
            },
            self.span_from(lo),
        ))
    }

    // ── statement lists ─────────────────────────────────────────────────────

    /// One `statement`, pushed onto the open statement list (a line of simple
    /// statements pushes each of them).
    fn statement(&mut self) -> PResult<()> {
        let start = self.snapshot();
        self.statement_body()
            .map_err(|error| self.invalid_statement(start, error))
    }

    /// `statement_newline`'s statement in interactive mode: `compound_stmt NEWLINE` or
    /// `simple_stmts`.
    fn interactive_statement(&mut self) -> PResult<()> {
        if let Some(statement) = self.compound_statement()? {
            self.ast.push(statement);
            // CPython turns the end of the input into a NEWLINE once more after a newline or
            // a dedent; a body on the header line of the last line already took that one
            // (`if 1: pass` without a final newline is an error).
            let last = self.tokens[self.pos - 1];
            if self.eat(TokenKind::Newline).is_none()
                && last.kind == TokenKind::Newline
                && last.span.is_empty()
            {
                return Err(self.invalid_syntax());
            }
            return Ok(());
        }
        self.simple_stmts()?;
        if !self.at(TokenKind::EndMarker) {
            // `bad_single_statement`: more input after the statement's NEWLINE.
            let newline = self.tokens[self.pos - 1];
            return Err(self.error(
                newline.span,
                "multiple statements found while compiling a single statement",
            ));
        }
        Ok(())
    }

    /// The second-pass statement rules CPython reaches for a statement that failed from
    /// `start` with the generic `error`: `invalid_match_stmt`'s `case` outside a `match` and
    /// `match` without `:`.
    fn invalid_statement(&mut self, start: super::Snapshot, error: SyntaxError) -> SyntaxError {
        if !is_generic(&error) {
            return error;
        }
        let rule: fn(&mut Self) -> Option<SyntaxError> = match self.tokens[start.pos].keyword {
            Some(Keyword::Case) => Self::case_outside_match,
            Some(Keyword::Match) => Self::match_without_colon,
            _ => return error,
        };
        self.second_pass(start, rule).unwrap_or(error)
    }

    /// `invalid_match_stmt`'s `"match" subject_expr NEWLINE`.
    fn match_without_colon(&mut self) -> Option<SyntaxError> {
        self.bump();
        self.subject_expr().ok()?;
        self.at(TokenKind::Newline)
            .then(|| self.furthest_error(SyntaxErrorKind::Syntax, "expected ':'"))
    }

    fn statement_body(&mut self) -> PResult<()> {
        if let Some(statement) = self.compound_statement()? {
            self.ast.push(statement);
            return Ok(());
        }
        self.simple_stmts()
    }

    /// `invalid_match_stmt`'s `"case" patterns guard? ':' block`, outside any `match`.
    fn case_outside_match(&mut self) -> Option<SyntaxError> {
        let keyword = self.bump();
        self.patterns().ok()?;
        if self.eat_keyword(Keyword::If).is_some() {
            self.named_expression().ok()?;
        }
        let colon = self.eat(TokenKind::Colon)?;
        match self.block() {
            Ok(_) => Some(self.error(
                keyword.span.to(colon.span),
                "case statement must be inside match statement",
            )),
            Err(error) => (!is_generic(&error)).then_some(error),
        }
    }

    /// `block`: `NEWLINE INDENT statements DEDENT`, or simple statements on the header's line.
    pub(super) fn block(&mut self) -> PResult<List<StmtId>> {
        let body = self.ast.begin::<StmtId>();
        if self.eat(TokenKind::Newline).is_some() {
            if self.eat(TokenKind::Indent).is_none() {
                return Err(
                    self.furthest_error(SyntaxErrorKind::Indentation, "expected an indented block")
                );
            }
            loop {
                self.statement()?;
                if self.eat(TokenKind::Dedent).is_some() {
                    break;
                }
            }
        } else {
            self.simple_stmts()?;
        }
        Ok(self.ast.end(body))
    }

    /// The block of a compound statement whose header began with `keyword`,
    /// with CPython's `expected an indented block after …` error.
    fn block_after(&mut self, header: &str, keyword: Token) -> PResult<List<StmtId>> {
        if self.at(TokenKind::Newline) && self.nth(1).kind != TokenKind::Indent {
            return Err(self.missing_block(header, keyword));
        }
        self.block()
    }

    /// `IndentationError` for a header without an indented block (`invalid_*` rules ending in `NEWLINE !INDENT`).
    fn missing_block(&self, header: &str, keyword: Token) -> SyntaxError {
        let line = self.offset_line(keyword.span.lo);
        let message = format!("expected an indented block after {header} on line {line}");
        self.furthest_error(SyntaxErrorKind::Indentation, &message)
    }

    /// The `:` ending a compound-statement header; `expected ':'` before a `NEWLINE`.
    fn expect_colon(&mut self) -> PResult<Token> {
        if let Some(colon) = self.eat(TokenKind::Colon) {
            return Ok(colon);
        }
        if self.at(TokenKind::Newline) {
            return Err(self.furthest_error(SyntaxErrorKind::Syntax, "expected ':'"));
        }
        Err(self.invalid_syntax())
    }

    /// `simple_stmts`: `';'.simple_stmt+ [';'] NEWLINE`, pushed onto the open statement list.
    fn simple_stmts(&mut self) -> PResult<()> {
        let last = loop {
            let statement = self.simple_stmt()?;
            self.ast.push(statement);
            if self.eat(TokenKind::Semi).is_none() || self.at(TokenKind::Newline) {
                break statement;
            }
        };
        if !self.at(TokenKind::Newline) {
            // `invalid_expression`'s string rule, for an expression that is a lone string.
            let failure = self.invalid_syntax();
            let (Stmt::Expr { value } | Stmt::Assign { value, .. }) = self.ast[last] else {
                return Err(failure);
            };
            let index = self.token_at(self.ast.span(value).lo);
            return Err(self.string_interruption(index).unwrap_or(failure));
        }
        self.bump();
        Ok(())
    }

    /// Whether the current token ends a simple statement.
    fn at_statement_end(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Newline | TokenKind::Semi | TokenKind::EndMarker
        )
    }

    // ── simple statements ───────────────────────────────────────────────────

    /// `simple_stmt`, dispatched on its first token.
    pub(super) fn simple_stmt(&mut self) -> PResult<StmtId> {
        let token = self.peek();
        let lo = token.span.lo;
        let node = match token.keyword {
            Some(Keyword::Pass) => {
                self.bump();
                Stmt::Pass
            }
            Some(Keyword::Break) => {
                self.bump();
                Stmt::Break
            }
            Some(Keyword::Continue) => {
                self.bump();
                Stmt::Continue
            }
            Some(Keyword::Return) => {
                self.bump();
                let value = if self.at_statement_end() {
                    None
                } else {
                    Some(self.star_expressions()?)
                };
                Stmt::Return { value }
            }
            Some(Keyword::Raise) => self.raise_stmt()?,
            Some(Keyword::Global) => {
                self.bump();
                Stmt::Global {
                    names: self.name_list()?,
                }
            }
            Some(Keyword::Nonlocal) => {
                self.bump();
                Stmt::Nonlocal {
                    names: self.name_list()?,
                }
            }
            Some(Keyword::Del) => {
                self.bump();
                let targets = self.del_targets()?;
                if !self.at_statement_end() {
                    return Err(self.invalid_syntax());
                }
                Stmt::Delete { targets }
            }
            Some(Keyword::Assert) => {
                self.bump();
                let test = self.expression()?;
                self.assert_operand_end(test)?;
                let msg = if self.eat(TokenKind::Comma).is_some() {
                    let msg = self.expression()?;
                    self.assert_operand_end(msg)?;
                    Some(msg)
                } else {
                    None
                };
                Stmt::Assert { test, msg }
            }
            Some(Keyword::Import) => self.import_name(false)?,
            Some(Keyword::From) => self.import_from(None)?,
            Some(Keyword::Lazy)
                if matches!(self.nth(1).keyword, Some(Keyword::Import | Keyword::From)) =>
            {
                let lazy = self.bump();
                if self.at_keyword(Keyword::Import) {
                    self.import_name(true)?
                } else {
                    self.import_from(Some(lazy))?
                }
            }
            Some(Keyword::Type)
                if self.nth(1).kind == TokenKind::Name
                    && self.nth(1).keyword.is_none_or(Keyword::is_soft) =>
            {
                self.type_alias()?
            }
            _ => return self.expression_statement(),
        };
        Ok(self.ast.new_stmt(node, self.span_from(lo)))
    }

    /// `invalid_assert_stmt`: an `assert` operand followed by `= expression` or
    /// `:= expression`.
    fn assert_operand_end(&mut self, operand: ExprId) -> PResult<()> {
        let message = match self.peek().kind {
            TokenKind::Equal => format!(
                "cannot assign to {} here. Maybe you meant '==' instead of '='?",
                expr_name(&self.ast, operand)
            ),
            TokenKind::ColonEqual => {
                "cannot use named expression without parentheses here".to_owned()
            }
            _ => return Ok(()),
        };
        let at = self.snapshot();
        let failure = self.invalid_syntax();
        let lo = self.ast.span(operand).lo;
        Err(self
            .second_pass(at, |p| {
                p.bump();
                p.expression()
                    .ok()
                    .map(|_| p.error(p.span_from(lo), &message))
            })
            .unwrap_or(failure))
    }

    /// `raise_stmt`: `'raise' [expression ['from' expression]]`.
    fn raise_stmt(&mut self) -> PResult<Stmt> {
        let keyword = self.bump();
        if self.at_statement_end() {
            return Ok(Stmt::Raise {
                exc: None,
                cause: None,
            });
        }
        if let Some(from) = self.eat_keyword(Keyword::From) {
            // `invalid_raise_stmt`
            let message = "did you forget an expression between 'raise' and 'from'?";
            return Err(self.error(keyword.span.to(from.span), message));
        }
        let exc = self.expression()?;
        let cause = if let Some(from) = self.eat_keyword(Keyword::From) {
            match self.expression() {
                Ok(cause) => Some(cause),
                Err(error) if is_generic(&error) => {
                    return Err(self.error(from.span, "did you forget an expression after 'from'?"));
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        Ok(Stmt::Raise {
            exc: Some(exc),
            cause,
        })
    }

    /// `','.NAME+` of `global` and `nonlocal`.
    fn name_list(&mut self) -> PResult<List<Name>> {
        let names = self.ast.begin::<Name>();
        loop {
            let (name, _) = self.identifier()?;
            self.ast.push(name);
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
        }
        Ok(self.ast.end(names))
    }

    /// `annotated_rhs`: `yield_expr | star_expressions`.
    fn annotated_rhs(&mut self) -> PResult<ExprId> {
        if self.at_keyword(Keyword::Yield) {
            self.yield_expr()
        } else {
            self.star_expressions()
        }
    }

    /// Assignments, annotated and augmented assignments, and expression
    /// statements (including `yield` statements): parse the leading
    /// expression, then let the next token decide.
    fn expression_statement(&mut self) -> PResult<StmtId> {
        let start = self.peek();
        let lo = start.span.lo;
        if start.kind == TokenKind::Name
            && start.keyword.is_none_or(Keyword::is_soft)
            && self.nth(1).kind == TokenKind::Equal
        {
            let (id, span) = self.identifier()?;
            let target = self.ast.new_expr(
                Expr::Name {
                    id,
                    ctx: ExprContext::Store,
                },
                span,
            );
            self.bump();
            return self.assignment(lo, target);
        }
        // A `yield` statement can only be followed by `=` (an error) or its end.
        let is_yield = start.keyword == Some(Keyword::Yield);
        let first = self.annotated_rhs()?;
        let next = self.peek().kind;
        if next == TokenKind::Equal {
            if let Err(error) = self.store_target(first) {
                return Err(self.invalid_first_target(first).unwrap_or(error));
            }
            self.bump();
            return self.assignment(lo, first);
        }
        if next == TokenKind::Colon && !is_yield {
            return self.annotated_assignment(lo, first);
        }
        if let Some(op) = augassign_operator(next)
            && !is_yield
        {
            self.bump();
            let value = self.annotated_rhs()?;
            if !matches!(
                self.ast[first],
                Expr::Name { .. } | Expr::Attribute { .. } | Expr::Subscript { .. }
            ) {
                let message = format!(
                    "'{}' is an illegal expression for augmented assignment",
                    expr_name(&self.ast, first)
                );
                return Err(self.error(self.ast.span(first), &message));
            }
            self.ast.set_context(first, ExprContext::Store);
            return Ok(self.ast.new_stmt(
                Stmt::AugAssign {
                    target: first,
                    op,
                    value,
                },
                self.span_from(lo),
            ));
        }
        Ok(self
            .ast
            .new_stmt(Stmt::Expr { value: first }, self.span_from(lo)))
    }

    /// `(star_targets '=')+ annotated_rhs` after the first target and its `=`.
    fn assignment(&mut self, lo: u32, first: ExprId) -> PResult<StmtId> {
        let targets = self.ast.begin::<ExprId>();
        self.ast.push(first);
        let value = loop {
            let value = self.annotated_rhs()?;
            if !self.at(TokenKind::Equal) {
                break value;
            }
            self.store_target(value)?;
            self.ast.push(value);
            self.bump();
        };
        let targets = self.ast.end(targets);
        let comment = self.type_comment();
        let stmt = self
            .ast
            .new_stmt(Stmt::Assign { targets, value }, self.span_from(lo));
        self.attach_type_comment(TypeCommentOwner::Stmt(stmt), comment);
        Ok(stmt)
    }

    /// The error CPython's second pass raises for a first assignment target that is not a
    /// target, with the current token on its `=`: `invalid_assignment` parses it as
    /// `star_named_expression (',' star_named_expression)*`, so `invalid_named_expression`
    /// meets its last element before the `=` (unless that element is starred).
    fn invalid_first_target(&mut self, first: ExprId) -> Option<SyntaxError> {
        let element = match self.ast[first] {
            Expr::Tuple { elts, .. }
                if self.group_start(first) == self.ast.span(first).lo
                    && !self.parenthesized_whole(first) =>
            {
                *self.ast[elts].last()?
            }
            _ => first,
        };
        if matches!(self.ast[element], Expr::Starred { .. }) {
            return None;
        }
        let start = self.group_start(element);
        let at = self.snapshot();
        self.second_pass(at, |p| p.named_assignment_error(start, element))
    }

    /// Whether `expr` is wrapped whole in parentheses: its first token is a `(` whose
    /// matching `)` ends it (a parenthesized tuple, not `(a), b`).
    fn parenthesized_whole(&self, expr: ExprId) -> bool {
        let span = self.ast.span(expr);
        let start = self.token_at(span.lo);
        if self.tokens[start].kind != TokenKind::Lpar {
            return false;
        }
        let mut depth = 0_usize;
        for token in &self.tokens[start..] {
            match token.kind {
                TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => depth += 1,
                TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return token.span.hi == span.hi;
                    }
                }
                TokenKind::EndMarker => break,
                _ => {}
            }
        }
        false
    }

    /// Check an assignment target and give it `Store` context (`invalid_assignment`).
    fn store_target(&mut self, target: ExprId) -> PResult<()> {
        if matches!(
            self.ast[target],
            Expr::Yield { .. } | Expr::YieldFrom { .. }
        ) {
            return Err(self.error(
                self.ast.span(target),
                "assignment to yield expression not possible",
            ));
        }
        self.validate_target(target, ExprContext::Store)?;
        self.ast.set_context(target, ExprContext::Store);
        Ok(())
    }

    /// `target ':' expression ['=' annotated_rhs]` with the current token on `:`.
    ///
    /// `simple` is CPython's: the target is a name not wrapped in parentheses,
    /// i.e. a `Name` starting where the statement starts.
    fn annotated_assignment(&mut self, lo: u32, target: ExprId) -> PResult<StmtId> {
        self.bump();
        let annotation = self.expression()?;
        let simple = match self.ast[target] {
            Expr::Name { .. } => self.ast.span(target).lo == lo,
            Expr::Attribute { .. } | Expr::Subscript { .. } => false,
            Expr::List { .. } | Expr::Tuple { .. } => {
                let message = format!(
                    "only single target (not {}) can be annotated",
                    expr_name(&self.ast, target)
                );
                return Err(self.error(self.ast.span(target), &message));
            }
            _ => return Err(self.error(self.ast.span(target), "illegal target for annotation")),
        };
        self.ast.set_context(target, ExprContext::Store);
        let value = if self.eat(TokenKind::Equal).is_some() {
            Some(self.annotated_rhs()?)
        } else {
            None
        };
        Ok(self.ast.new_stmt(
            Stmt::AnnAssign {
                target,
                annotation,
                value,
                simple,
            },
            self.span_from(lo),
        ))
    }

    /// `type_alias`: `"type" NAME [type_params] '=' expression`.
    fn type_alias(&mut self) -> PResult<Stmt> {
        self.bump();
        let (id, span) = self.identifier()?;
        let name = self.ast.new_expr(
            Expr::Name {
                id,
                ctx: ExprContext::Store,
            },
            span,
        );
        let type_params = self.optional_type_params()?;
        self.expect(TokenKind::Equal)?;
        let value = self.expression()?;
        Ok(Stmt::TypeAlias {
            name,
            type_params,
            value,
        })
    }

    // ── imports ─────────────────────────────────────────────────────────────

    /// `import_name`: `['lazy'] 'import' ','.dotted_as_name+`; the `lazy` keyword is
    /// already consumed when `is_lazy`, and the `invalid_import` hints apply only without it.
    fn import_name(&mut self, is_lazy: bool) -> PResult<Stmt> {
        let keyword = self.bump();
        if !is_lazy && self.at(TokenKind::Newline) {
            return Err(self.error_here("Expected one or more names after 'import'"));
        }
        let names = self.ast.begin::<Alias>();
        loop {
            let lo = self.peek().span.lo;
            let name = self.dotted_name()?;
            let asname = if self.eat_keyword(Keyword::As).is_some() {
                Some(self.import_target()?)
            } else {
                None
            };
            self.ast.push(Alias {
                name,
                asname,
                span: self.span_from(lo),
            });
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
        }
        if !is_lazy && self.at_keyword(Keyword::From) {
            return Err(self.error(
                keyword.span,
                "Did you mean to use 'from ... import ...' instead?",
            ));
        }
        Ok(Stmt::Import {
            names: self.ast.end(names),
            is_lazy,
        })
    }

    /// `import_from`: `['lazy'] 'from' ('.' | '...')* [dotted_name] 'import'
    /// import_from_targets`; `lazy` is the already consumed soft keyword, if any.
    fn import_from(&mut self, lazy: Option<Token>) -> PResult<Stmt> {
        self.bump();
        let mut level = 0;
        let mut dots_hi = 0;
        loop {
            if let Some(dot) = self.eat(TokenKind::Dot) {
                level += 1;
                dots_hi = dot.span.hi;
            } else if let Some(dots) = self.eat(TokenKind::Ellipsis) {
                level += 3;
                dots_hi = dots.span.hi;
            } else {
                break;
            }
        }
        let module_lo = self.peek().span.lo;
        let module = if level > 0 && self.at_keyword(Keyword::Import) {
            None
        } else {
            Some(self.dotted_name()?)
        };
        let module_span = self.span_from(module_lo);
        if module.is_some()
            && self.at_keyword(Keyword::Lazy)
            && self.nth(1).keyword == Some(Keyword::Import)
        {
            // `invalid_import_from`: `from x lazy import y`, the PEP 810 keyword misplaced.
            let at = self.snapshot();
            let failure = self.invalid_syntax();
            let lazy = self.peek();
            return Err(self
                .second_pass(at, |p| {
                    p.bump();
                    p.bump();
                    p.import_from_targets().ok().map(|_| {
                        p.error(
                            lazy.span,
                            "use 'lazy from ... ' instead of 'from ... lazy import'",
                        )
                    })
                })
                .unwrap_or(failure));
        }
        self.expect_keyword(Keyword::Import)?;
        let names = self.import_from_targets()?;
        if level == 0
            && module.is_some_and(|module| &self.ast[module] == "__future__")
            && self.ast[names]
                .iter()
                .any(|alias| &self.ast[alias.name] == "barry_as_FLUFL")
        {
            self.barry = true;
        }
        if let Some(lazy) = lazy
            && level == 0
            && module.is_some_and(|module| &self.ast[module] == "__future__")
        {
            return Err(self.error(lazy.span, "lazy from __future__ import is not allowed"));
        }
        if lazy.is_none()
            && level > 0
            && dots_hi != module_lo
            && module.is_some_and(|module| &self.ast[module] == "lazy")
        {
            // `_warn_relative_import_of_lazy`: `from . lazy import x` is the relative module
            // `lazy`, most likely a transposed `lazy from . import x`.
            let dots = ".".repeat(level as usize);
            let message = format!(
                "'from {dots} lazy import' is the same as 'from {dots}lazy import'; did you mean 'lazy from {dots} import'?"
            );
            let line = self.ast.line(module_span.lo);
            self.warn(CompileWarning::new(message, line, module_span, false));
        }
        Ok(Stmt::ImportFrom {
            module,
            names,
            level,
            is_lazy: lazy.is_some(),
        })
    }

    /// `import_from_targets`: `*`, a parenthesized list, or names without a trailing comma.
    fn import_from_targets(&mut self) -> PResult<List<Alias>> {
        Ok(if let Some(star) = self.eat(TokenKind::Star) {
            let name = self.ast.intern("*");
            self.ast.list(&[Alias {
                name,
                asname: None,
                span: star.span,
            }])
        } else if self.eat(TokenKind::Lpar).is_some() {
            let names = self.ast.begin::<Alias>();
            loop {
                let alias = self.import_alias()?;
                self.ast.push(alias);
                if self.eat(TokenKind::Comma).is_none() || self.at(TokenKind::Rpar) {
                    break;
                }
            }
            self.expect(TokenKind::Rpar)?;
            self.ast.end(names)
        } else if self.at(TokenKind::Newline) {
            return Err(self.error_here("Expected one or more names after 'import'"));
        } else {
            let names = self.ast.begin::<Alias>();
            loop {
                let alias = self.import_alias()?;
                self.ast.push(alias);
                if !self.at(TokenKind::Comma) {
                    break;
                }
                if self.nth(1).kind == TokenKind::Newline {
                    let message = "trailing comma not allowed without surrounding parentheses";
                    return Err(self.furthest_error(SyntaxErrorKind::Syntax, message));
                }
                self.bump();
            }
            self.ast.end(names)
        })
    }

    /// `import_from_as_name`: `NAME ['as' NAME]`.
    fn import_alias(&mut self) -> PResult<Alias> {
        let (name, span) = self.identifier()?;
        let asname = if self.eat_keyword(Keyword::As).is_some() {
            Some(self.import_target()?)
        } else {
            None
        };
        Ok(Alias {
            name,
            asname,
            span: self.span_from(span.lo),
        })
    }

    /// The `NAME` after `as` in an import (`invalid_dotted_as_name`,
    /// `invalid_import_from_as_name`: anything else is `cannot use … as import target`).
    fn import_target(&mut self) -> PResult<Name> {
        let token = self.peek();
        if token.kind == TokenKind::Name
            && token.keyword.is_none_or(Keyword::is_soft)
            && matches!(
                self.nth(1).kind,
                TokenKind::Comma | TokenKind::Rpar | TokenKind::Newline | TokenKind::Semi
            )
        {
            return Ok(self.identifier()?.0);
        }
        let target = self.expression()?;
        let message = format!(
            "cannot use {} as import target",
            expr_name(&self.ast, target)
        );
        Err(self.error(self.ast.span(target), &message))
    }

    /// `dotted_name`: `NAME ('.' NAME)*`, interned as the joined text.
    fn dotted_name(&mut self) -> PResult<Name> {
        let (first, _) = self.identifier()?;
        if !self.at(TokenKind::Dot) {
            return Ok(first);
        }
        self.buffer.clear();
        self.buffer.push_str(&self.ast[first]);
        while self.eat(TokenKind::Dot).is_some() {
            let (part, _) = self.identifier()?;
            self.buffer.push('.');
            self.buffer.push_str(&self.ast[part]);
        }
        Ok(self.ast.intern(&self.buffer))
    }

    // ── compound statements ─────────────────────────────────────────────────

    /// `compound_stmt`, or `None` when the current token does not start one.
    fn compound_statement(&mut self) -> PResult<Option<StmtId>> {
        let token = self.peek();
        if token.kind == TokenKind::At {
            return self.decorated().map(Some);
        }
        let statement = match token.keyword {
            Some(Keyword::Def) => self.function_def(List::EMPTY)?,
            Some(Keyword::Class) => self.class_def(List::EMPTY)?,
            Some(Keyword::Async) => match self.nth(1).keyword {
                Some(Keyword::Def) => self.function_def(List::EMPTY)?,
                Some(Keyword::With) => self.with_stmt()?,
                Some(Keyword::For) => self.for_stmt()?,
                _ => return Err(self.invalid_syntax()),
            },
            Some(Keyword::If) => self.if_stmt()?,
            Some(Keyword::With) => self.with_stmt()?,
            Some(Keyword::For) => self.for_stmt()?,
            Some(Keyword::Try) => self.try_stmt()?,
            Some(Keyword::While) => self.while_stmt()?,
            Some(Keyword::Match) => return self.match_stmt(),
            _ => return Ok(None),
        };
        Ok(Some(statement))
    }

    /// `decorators` followed by a function or class definition. The
    /// definition's span starts at `def`/`async`/`class`, not at the first `@`.
    fn decorated(&mut self) -> PResult<StmtId> {
        let decorators = self.ast.begin::<ExprId>();
        while self.eat(TokenKind::At).is_some() {
            let decorator = self.named_expression()?;
            self.ast.push(decorator);
            self.expect(TokenKind::Newline)?;
        }
        let decorator_list = self.ast.end(decorators);
        match self.peek().keyword {
            Some(Keyword::Def) => self.function_def(decorator_list),
            Some(Keyword::Async) if self.nth(1).keyword == Some(Keyword::Def) => {
                self.function_def(decorator_list)
            }
            Some(Keyword::Class) => self.class_def(decorator_list),
            _ => Err(self.invalid_syntax()),
        }
    }

    /// `function_def_raw`: `['async'] 'def' NAME [type_params] &&'(' [params] ')' ['->' expression] &&':' block`.
    fn function_def(&mut self, decorator_list: List<ExprId>) -> PResult<StmtId> {
        let lo = self.peek().span.lo;
        let is_async = self.eat_keyword(Keyword::Async).is_some();
        let keyword = self.expect_keyword(Keyword::Def)?;
        let (name, _) = self.identifier()?;
        let type_params = self.optional_type_params()?;
        self.expect_forced(TokenKind::Lpar, "'('")?;
        let args = self.parameters(ParamStyle::Def)?;
        self.expect(TokenKind::Rpar)?;
        let returns = if self.eat(TokenKind::Rarrow).is_some() {
            Some(self.expression()?)
        } else {
            None
        };
        self.expect_forced(TokenKind::Colon, "':'")?;
        let comment = self.func_type_comment()?;
        let body = self.block_after("function definition", keyword)?;
        let node = if is_async {
            Stmt::AsyncFunctionDef {
                name,
                args,
                body,
                decorator_list,
                returns,
                type_params,
            }
        } else {
            Stmt::FunctionDef {
                name,
                args,
                body,
                decorator_list,
                returns,
                type_params,
            }
        };
        let stmt = self.ast.new_stmt(node, self.span_from(lo));
        self.attach_type_comment(TypeCommentOwner::Stmt(stmt), comment);
        Ok(stmt)
    }

    /// `func_type_comment`: `NEWLINE TYPE_COMMENT &(NEWLINE INDENT) | TYPE_COMMENT`, with
    /// `invalid_double_type_comments` (`TYPE_COMMENT NEWLINE TYPE_COMMENT NEWLINE INDENT`).
    fn func_type_comment(&mut self) -> PResult<Option<Token>> {
        if self.at(TokenKind::Newline)
            && self.nth(1).kind == TokenKind::TypeComment
            && self.nth(2).kind == TokenKind::Newline
            && self.nth(3).kind == TokenKind::Indent
        {
            self.bump();
            return Ok(Some(self.bump()));
        }
        if !self.at(TokenKind::TypeComment) {
            return Ok(None);
        }
        if self.nth(1).kind == TokenKind::Newline
            && self.nth(2).kind == TokenKind::TypeComment
            && self.nth(3).kind == TokenKind::Newline
            && self.nth(4).kind == TokenKind::Indent
        {
            return Err(self.furthest_error(
                SyntaxErrorKind::Syntax,
                "Cannot have two type comments on def",
            ));
        }
        Ok(Some(self.bump()))
    }

    /// `class_def_raw`: `'class' NAME [type_params] ['(' [arguments] ')'] ':' block`.
    fn class_def(&mut self, decorator_list: List<ExprId>) -> PResult<StmtId> {
        let keyword = self.expect_keyword(Keyword::Class)?;
        let (name, _) = self.identifier()?;
        let type_params = self.optional_type_params()?;
        let (bases, keywords) = if self.at(TokenKind::Lpar) {
            self.class_arguments()?
        } else {
            (List::EMPTY, List::EMPTY)
        };
        self.expect_colon()?;
        let body = self.block_after("class definition", keyword)?;
        let node = Stmt::ClassDef {
            name,
            bases,
            keywords,
            body,
            decorator_list,
            type_params,
        };
        Ok(self.ast.new_stmt(node, self.span_from(keyword.span.lo)))
    }

    /// `[type_params]`
    fn optional_type_params(&mut self) -> PResult<List<TypeParam>> {
        if self.at(TokenKind::Lsqb) {
            self.type_params()
        } else {
            Ok(List::EMPTY)
        }
    }

    /// `type_params`: `'[' ','.type_param+ [','] ']'`, e.g. `[T: b = d, *Ts, **P]`.
    pub(super) fn type_params(&mut self) -> PResult<List<TypeParam>> {
        self.expect(TokenKind::Lsqb)?;
        if let Some(closing) = self.eat(TokenKind::Rsqb) {
            return Err(self.error(closing.span, "Type parameter list cannot be empty"));
        }
        let params = self.ast.begin::<TypeParam>();
        loop {
            let param = self.type_param()?;
            self.ast.push(param);
            if self.eat(TokenKind::Comma).is_none() || self.at(TokenKind::Rsqb) {
                break;
            }
        }
        self.expect(TokenKind::Rsqb)?;
        Ok(self.ast.end(params))
    }

    /// One `type_param`, with `invalid_type_param`'s errors for a bound on `*Ts`/`**P`.
    fn type_param(&mut self) -> PResult<TypeParam> {
        let lo = self.peek().span.lo;
        if self.eat(TokenKind::Star).is_some() {
            let (name, _) = self.identifier()?;
            self.reject_type_param_bound("TypeVarTuple")?;
            let default_value = if self.eat(TokenKind::Equal).is_some() {
                Some(self.star_expression()?)
            } else {
                None
            };
            return Ok(TypeParam::TypeVarTuple {
                name,
                default_value,
                span: self.span_from(lo),
            });
        }
        if self.eat(TokenKind::DoubleStar).is_some() {
            let (name, _) = self.identifier()?;
            self.reject_type_param_bound("ParamSpec")?;
            let default_value = if self.eat(TokenKind::Equal).is_some() {
                Some(self.expression()?)
            } else {
                None
            };
            return Ok(TypeParam::ParamSpec {
                name,
                default_value,
                span: self.span_from(lo),
            });
        }
        let (name, _) = self.identifier()?;
        let bound = if self.eat(TokenKind::Colon).is_some() {
            Some(self.expression()?)
        } else {
            None
        };
        let default_value = if self.eat(TokenKind::Equal).is_some() {
            Some(self.expression()?)
        } else {
            None
        };
        Ok(TypeParam::TypeVar {
            name,
            bound,
            default_value,
            span: self.span_from(lo),
        })
    }

    /// `invalid_type_param`: `*Ts: x` / `**P: x` is an error starting at the `:`.
    fn reject_type_param_bound(&mut self, kind: &str) -> PResult<()> {
        let Some(colon) = self.eat(TokenKind::Colon) else {
            return Ok(());
        };
        let bound = self.expression()?;
        let what = if matches!(self.ast[bound], Expr::Tuple { .. }) {
            "constraints"
        } else {
            "bound"
        };
        Err(self.error(colon.span, &format!("cannot use {what} with {kind}")))
    }

    /// `star_expression`: `'*' bitwise_or | expression`.
    fn star_expression(&mut self) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        if self.eat(TokenKind::Star).is_none() {
            return self.expression();
        }
        let value = self.bitwise_or()?;
        Ok(self.ast.new_expr(
            Expr::Starred {
                value,
                ctx: ExprContext::Load,
            },
            self.span_from(lo),
        ))
    }

    /// `if_stmt` / `elif_stmt` (the current token is `if` or `elif`); an
    /// `elif` becomes an `If` alone in its parent's `orelse`.
    fn if_stmt(&mut self) -> PResult<StmtId> {
        let keyword = self.bump();
        let test = self.named_expression()?;
        self.expect_colon()?;
        let header = if keyword.keyword == Some(Keyword::Elif) {
            "'elif' statement"
        } else {
            "'if' statement"
        };
        let body = self.block_after(header, keyword)?;
        let orelse = if self.at_keyword(Keyword::Elif) {
            let nested = self.if_stmt()?;
            self.ast.list(&[nested])
        } else {
            self.optional_else()?
        };
        Ok(self.ast.new_stmt(
            Stmt::If { test, body, orelse },
            self.span_from(keyword.span.lo),
        ))
    }

    /// `[else_block]`
    fn optional_else(&mut self) -> PResult<List<StmtId>> {
        if !self.at_keyword(Keyword::Else) {
            return Ok(List::EMPTY);
        }
        let keyword = self.bump();
        self.expect_forced(TokenKind::Colon, "':'")?;
        let body = self.block_after("'else' statement", keyword)?;
        if self.at_keyword(Keyword::Elif) {
            return Err(self.furthest_error(
                SyntaxErrorKind::Syntax,
                "'elif' block follows an 'else' block",
            ));
        }
        Ok(body)
    }

    /// `while_stmt`: `'while' named_expression ':' block [else_block]`.
    fn while_stmt(&mut self) -> PResult<StmtId> {
        let keyword = self.bump();
        let test = self.named_expression()?;
        self.expect_colon()?;
        let body = self.block_after("'while' statement", keyword)?;
        let orelse = self.optional_else()?;
        Ok(self.ast.new_stmt(
            Stmt::While { test, body, orelse },
            self.span_from(keyword.span.lo),
        ))
    }

    /// `for_stmt`: `['async'] 'for' star_targets 'in' star_expressions ':' block [else_block]`.
    fn for_stmt(&mut self) -> PResult<StmtId> {
        let lo = self.peek().span.lo;
        let is_async = self.eat_keyword(Keyword::Async).is_some();
        let keyword = self.expect_keyword(Keyword::For)?;
        let target = self.star_targets()?;
        self.expect_keyword(Keyword::In)?;
        let iter = self.star_expressions()?;
        self.expect_colon()?;
        let comment = self.type_comment();
        let body = self.block_after("'for' statement", keyword)?;
        let orelse = self.optional_else()?;
        let node = if is_async {
            Stmt::AsyncFor {
                target,
                iter,
                body,
                orelse,
            }
        } else {
            Stmt::For {
                target,
                iter,
                body,
                orelse,
            }
        };
        let stmt = self.ast.new_stmt(node, self.span_from(lo));
        self.attach_type_comment(TypeCommentOwner::Stmt(stmt), comment);
        Ok(stmt)
    }

    /// `with_stmt`: `['async'] 'with' ('(' ','.with_item+ [','] ')' | ','.with_item+) ':' block`.
    ///
    /// After `(` the parenthesized item list is tried first; when it does not
    /// end in `) :` the snapshot is restored and the items are re-parsed with
    /// the parenthesis as part of the first expression (`with (a, b) as c:`).
    fn with_stmt(&mut self) -> PResult<StmtId> {
        let lo = self.peek().span.lo;
        let is_async = self.eat_keyword(Keyword::Async).is_some();
        let keyword = self.expect_keyword(Keyword::With)?;
        let header = self.snapshot();
        let mut parenthesized = false;
        let items = if self.at(TokenKind::Lpar) {
            let start = self.snapshot();
            match self.parenthesized_with_items() {
                Ok(items) => {
                    parenthesized = true;
                    items
                }
                Err(first) => {
                    self.restore(start);
                    self.with_items()
                        .map_err(|second| prefer_specific(first, second))
                        .map_err(|error| self.invalid_with_header(header, error))?
                }
            }
        } else {
            self.with_items()
                .map_err(|error| self.invalid_with_header(header, error))?
        };
        self.expect_colon()
            .map_err(|error| self.invalid_with_header(header, error))?;
        // CPython's parenthesized `async with` alternative has no `TYPE_COMMENT`.
        let comment = if is_async && parenthesized {
            None
        } else {
            self.type_comment()
        };
        let body = self.block_after("'with' statement", keyword)?;
        let node = if is_async {
            Stmt::AsyncWith { items, body }
        } else {
            Stmt::With { items, body }
        };
        let stmt = self.ast.new_stmt(node, self.span_from(lo));
        self.attach_type_comment(TypeCommentOwner::Stmt(stmt), comment);
        Ok(stmt)
    }

    /// `invalid_with_stmt`'s headers without `:`, which CPython's second pass tries before
    /// the `with` items, from `header` (after `with`): `','.(expression ['as' star_target])+
    /// NEWLINE` and `'(' ','.(expressions ['as' star_target])+ ','? ')' NEWLINE` raise
    /// `expected ':'`. Otherwise `error` stands.
    fn invalid_with_header(&mut self, header: super::Snapshot, error: SyntaxError) -> SyntaxError {
        let missing_colon = |p: &mut Self, parenthesized: bool| {
            if parenthesized && p.eat(TokenKind::Lpar).is_none() {
                return None;
            }
            loop {
                if parenthesized {
                    p.expressions().ok()?;
                } else {
                    p.expression().ok()?;
                }
                if p.eat_keyword(Keyword::As).is_some() {
                    let target = p.star_target().ok()?;
                    p.validate_target(target, ExprContext::Store).ok()?;
                }
                if p.eat(TokenKind::Comma).is_none() || (parenthesized && p.at(TokenKind::Rpar)) {
                    break;
                }
            }
            if parenthesized && p.eat(TokenKind::Rpar).is_none() {
                return None;
            }
            p.at(TokenKind::Newline)
                .then(|| p.furthest_error(SyntaxErrorKind::Syntax, "expected ':'"))
        };
        if let Some(error) = self.second_pass(header, |p| missing_colon(p, false)) {
            return error;
        }
        self.second_pass(header, |p| missing_colon(p, true))
            .unwrap_or(error)
    }

    /// `'(' ','.with_item+ [','] ')' &':'`
    fn parenthesized_with_items(&mut self) -> PResult<List<WithItem>> {
        self.bump();
        let items = self.ast.begin::<WithItem>();
        loop {
            let item = self.with_item()?;
            self.ast.push(item);
            if self.eat(TokenKind::Comma).is_none() || self.at(TokenKind::Rpar) {
                break;
            }
        }
        self.expect(TokenKind::Rpar)?;
        if !self.at(TokenKind::Colon) {
            return Err(self.invalid_syntax());
        }
        Ok(self.ast.end(items))
    }

    /// `','.with_item+`
    fn with_items(&mut self) -> PResult<List<WithItem>> {
        let items = self.ast.begin::<WithItem>();
        loop {
            let item = self.with_item()?;
            self.ast.push(item);
            let Some(comma) = self.eat(TokenKind::Comma) else {
                break;
            };
            if self.at(TokenKind::Colon) {
                // `invalid_with_stmt`
                return Err(self.error(comma.span, "the last 'with' item has a trailing comma"));
            }
        }
        Ok(self.ast.end(items))
    }

    /// `with_item`: `expression ['as' star_target]`.
    fn with_item(&mut self) -> PResult<WithItem> {
        let context_expr = self.expression()?;
        let optional_vars = if self.eat_keyword(Keyword::As).is_some() {
            Some(self.with_target()?)
        } else {
            None
        };
        Ok(WithItem {
            context_expr,
            optional_vars,
        })
    }

    /// The `star_target` after `as`, which must be followed by `,`, `)` or `:`;
    /// otherwise `invalid_with_item` re-reads it as an `expression` to name the bad target.
    fn with_target(&mut self) -> PResult<ExprId> {
        let start = self.snapshot();
        let target = self.star_target()?;
        if self.at_with_target_end() {
            self.store_target(target)?;
            return Ok(target);
        }
        self.restore(start);
        let target = self.expression()?;
        if self.at_with_target_end() {
            self.validate_target(target, ExprContext::Store)?;
        }
        Err(self.invalid_syntax())
    }

    /// The lookahead `&(',' | ')' | ':')` after a `with` target.
    fn at_with_target_end(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Comma | TokenKind::Rpar | TokenKind::Colon
        )
    }

    /// `star_target`: `'*' star_target`, or a target parsed at `bitwise_or`
    /// level (validated by the caller).
    fn star_target(&mut self) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        if self.eat(TokenKind::Star).is_none() {
            return self.bitwise_or();
        }
        let value = self.star_target()?;
        Ok(self.ast.new_expr(
            Expr::Starred {
                value,
                ctx: ExprContext::Load,
            },
            self.span_from(lo),
        ))
    }

    /// `try_stmt`: `'try' &&':' block` then `finally`, `except` or `except*` clauses.
    fn try_stmt(&mut self) -> PResult<StmtId> {
        let keyword = self.bump();
        self.expect_forced(TokenKind::Colon, "':'")?;
        let body = self.block_after("'try' statement", keyword)?;
        let handlers = self.ast.begin::<ExceptHandler>();
        let mut kind = None;
        while self.at_keyword(Keyword::Except) {
            let clause = if self.nth(1).kind == TokenKind::Star {
                HandlerKind::Star
            } else {
                HandlerKind::Plain
            };
            if kind.is_some_and(|kind| kind != clause) {
                // The clause's `except` and, for `except*`, its `*`.
                let mut span = self.peek().span;
                if clause == HandlerKind::Star {
                    span = span.to(self.nth(1).span);
                }
                return Err(self.error(
                    span,
                    "cannot have both 'except' and 'except*' on the same 'try'",
                ));
            }
            kind = Some(clause);
            let handler = self.except_block(clause)?;
            self.ast.push(handler);
        }
        let handlers = self.ast.end(handlers);
        let orelse = if handlers.is_empty() {
            List::EMPTY
        } else {
            self.optional_else()?
        };
        let finalbody = if self.at_keyword(Keyword::Finally) {
            let finally = self.bump();
            self.expect_forced(TokenKind::Colon, "':'")?;
            self.block_after("'finally' statement", finally)?
        } else {
            List::EMPTY
        };
        if handlers.is_empty() && finalbody.is_empty() {
            return Err(self.furthest_error(
                SyntaxErrorKind::Syntax,
                "expected 'except' or 'finally' block",
            ));
        }
        let node = if kind == Some(HandlerKind::Star) {
            Stmt::TryStar {
                body,
                handlers,
                orelse,
                finalbody,
            }
        } else {
            Stmt::Try {
                body,
                handlers,
                orelse,
                finalbody,
            }
        };
        Ok(self.ast.new_stmt(node, self.span_from(keyword.span.lo)))
    }

    /// `except_block` / `except_star_block`, including PEP 758's unparenthesized
    /// `except A, B:` (a `Tuple` spanning the types) and `invalid_except_stmt`.
    fn except_block(&mut self, kind: HandlerKind) -> PResult<ExceptHandler> {
        let keyword = self.bump();
        if kind == HandlerKind::Star {
            self.bump();
        }
        if self.at(TokenKind::Newline) {
            // `invalid_except_stmt`'s `'except' NEWLINE`, `invalid_except_star_stmt`'s
            // `'except' '*' NEWLINE`.
            let message = match kind {
                HandlerKind::Plain => "expected ':'",
                HandlerKind::Star => "expected one or more exception types",
            };
            return Err(self.furthest_error(SyntaxErrorKind::Syntax, message));
        }
        let (type_, name) = if self.at(TokenKind::Colon) {
            if kind == HandlerKind::Star {
                return Err(self.furthest_error(
                    SyntaxErrorKind::Syntax,
                    "expected one or more exception types",
                ));
            }
            (None, None)
        } else {
            let lo = self.peek().span.lo;
            let first = self.expression()?;
            let type_ = if self.at(TokenKind::Comma) {
                let types = self.expressions_tail(lo, first)?;
                if self.at_keyword(Keyword::As) {
                    let message = "multiple exception types must be parenthesized when using 'as'";
                    return Err(self.error(self.ast.span(first), message));
                }
                types
            } else {
                first
            };
            let name = if self.eat_keyword(Keyword::As).is_some() {
                Some(self.except_name(kind)?)
            } else {
                None
            };
            (Some(type_), name)
        };
        self.expect_colon()?;
        let header = match kind {
            HandlerKind::Plain => "'except' statement",
            HandlerKind::Star => "'except*' statement",
        };
        let body = self.block_after(header, keyword)?;
        Ok(ExceptHandler {
            type_,
            name,
            body,
            span: self.span_from(keyword.span.lo),
        })
    }

    /// The `NAME` after `except E as`; any other expression is `cannot use except statement with …`.
    fn except_name(&mut self, kind: HandlerKind) -> PResult<Name> {
        let token = self.peek();
        if token.kind == TokenKind::Name
            && token.keyword.is_none_or(Keyword::is_soft)
            && matches!(self.nth(1).kind, TokenKind::Colon | TokenKind::Newline)
        {
            return Ok(self.identifier()?.0);
        }
        let target = self.expression()?;
        let message = format!(
            "cannot use {} statement with {}",
            kind.keyword(),
            expr_name(&self.ast, target)
        );
        Err(self.error(self.ast.span(target), &message))
    }

    /// `match_stmt`: `"match" subject_expr ':' NEWLINE INDENT case_block+ DEDENT`,
    /// or `None` (nothing consumed) when `match` is an ordinary name here.
    fn match_stmt(&mut self) -> PResult<Option<StmtId>> {
        if matches!(
            self.nth(1).kind,
            TokenKind::Equal
                | TokenKind::Dot
                | TokenKind::Colon
                | TokenKind::Newline
                | TokenKind::Semi
                | TokenKind::Comma
        ) {
            return Ok(None);
        }
        let start = self.snapshot();
        let keyword = self.bump();
        let subject = match self.subject_expr() {
            Ok(subject) if self.at(TokenKind::Colon) && self.nth(1).kind == TokenKind::Newline => {
                subject
            }
            _ => {
                self.restore(start);
                return Ok(None);
            }
        };
        self.bump();
        if self.nth(1).kind != TokenKind::Indent {
            return Err(self.missing_block("'match' statement", keyword));
        }
        self.bump();
        self.bump();
        let cases = self.ast.begin::<MatchCase>();
        loop {
            let case = self.case_block()?;
            self.ast.push(case);
            if self.eat(TokenKind::Dedent).is_some() {
                break;
            }
        }
        let cases = self.ast.end(cases);
        Ok(Some(self.ast.new_stmt(
            Stmt::Match { subject, cases },
            self.span_from(keyword.span.lo),
        )))
    }

    /// `subject_expr`: `star_named_expression ',' star_named_expressions? | named_expression`.
    fn subject_expr(&mut self) -> PResult<ExprId> {
        let subject = self.star_named_expressions()?;
        if matches!(self.ast[subject], Expr::Starred { .. }) {
            return Err(self.invalid_syntax());
        }
        Ok(subject)
    }

    /// `case_block`: `"case" patterns [guard] ':' block`.
    fn case_block(&mut self) -> PResult<MatchCase> {
        let keyword = self.expect_keyword(Keyword::Case)?;
        let pattern = self.patterns()?;
        let guard = if self.eat_keyword(Keyword::If).is_some() {
            Some(self.named_expression()?)
        } else {
            None
        };
        self.expect_colon()?;
        let body = self.block_after("'case' statement", keyword)?;
        Ok(MatchCase {
            pattern,
            guard,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::ast::Mode;
    use crate::dump::{DumpKind, Positions, dump, write_ast};
    use crate::parse::parse;

    #[test]
    fn parenthesized_with_items_fall_back_to_a_parenthesized_expression() {
        let source = "with (a as b, c,):\n    pass\nwith (a, b) as c, d: pass\nwith (a):\n    pass\nwith (yield x) as y: pass\n";
        let expected = r#"Module
  body[0]: With @1:0-2:8
    items[0]: withitem
      context_expr: Name @1:6-1:7
        id: "a"
        ctx: Load
      optional_vars: Name @1:11-1:12
        id: "b"
        ctx: Store
    items[1]: withitem
      context_expr: Name @1:14-1:15
        id: "c"
        ctx: Load
      optional_vars: None
    body[0]: Pass @2:4-2:8
    type_comment: None
  body[1]: With @3:0-3:25
    items[0]: withitem
      context_expr: Tuple @3:5-3:11
        elts[0]: Name @3:6-3:7
          id: "a"
          ctx: Load
        elts[1]: Name @3:9-3:10
          id: "b"
          ctx: Load
        ctx: Load
      optional_vars: Name @3:15-3:16
        id: "c"
        ctx: Store
    items[1]: withitem
      context_expr: Name @3:18-3:19
        id: "d"
        ctx: Load
      optional_vars: None
    body[0]: Pass @3:21-3:25
    type_comment: None
  body[2]: With @4:0-5:8
    items[0]: withitem
      context_expr: Name @4:6-4:7
        id: "a"
        ctx: Load
      optional_vars: None
    body[0]: Pass @5:4-5:8
    type_comment: None
  body[3]: With @6:0-6:25
    items[0]: withitem
      context_expr: Yield @6:6-6:13
        value: Name @6:12-6:13
          id: "x"
          ctx: Load
      optional_vars: Name @6:18-6:19
        id: "y"
        ctx: Store
    body[0]: Pass @6:21-6:25
    type_comment: None
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn soft_keywords_start_statements_only_by_lookahead() {
        let source = "match = 1\nmatch(x)\nmatch[a]: int\ntype = 2\ntype X = int\nmatch [a]:\n    case _: pass\n";
        let expected = r#"Module
  body[0]: Assign @1:0-1:9
    targets[0]: Name @1:0-1:5
      id: "match"
      ctx: Store
    value: Constant @1:8-1:9
      value: int 1
      kind: None
    type_comment: None
  body[1]: Expr @2:0-2:8
    value: Call @2:0-2:8
      func: Name @2:0-2:5
        id: "match"
        ctx: Load
      args[0]: Name @2:6-2:7
        id: "x"
        ctx: Load
      keywords: []
  body[2]: AnnAssign @3:0-3:13
    target: Subscript @3:0-3:8
      value: Name @3:0-3:5
        id: "match"
        ctx: Load
      slice: Name @3:6-3:7
        id: "a"
        ctx: Load
      ctx: Store
    annotation: Name @3:10-3:13
      id: "int"
      ctx: Load
    value: None
    simple: 0
  body[3]: Assign @4:0-4:8
    targets[0]: Name @4:0-4:4
      id: "type"
      ctx: Store
    value: Constant @4:7-4:8
      value: int 2
      kind: None
    type_comment: None
  body[4]: TypeAlias @5:0-5:12
    name: Name @5:5-5:6
      id: "X"
      ctx: Store
    type_params: []
    value: Name @5:9-5:12
      id: "int"
      ctx: Load
  body[5]: Match @6:0-7:16
    subject: List @6:6-6:9
      elts[0]: Name @6:7-6:8
        id: "a"
        ctx: Load
      ctx: Load
    cases[0]: match_case
      pattern: MatchAs @7:9-7:10
        pattern: None
        name: None
      guard: None
      body[0]: Pass @7:12-7:16
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn decorated_definitions_start_at_def_and_blocks_end_at_their_last_token() {
        let source = "@d\nasync def f[T: int = str, *Ts = *x, **P = y](a) -> int:\n    pass\nclass C[T](B, metaclass=M): x = 1; y = 2;\n";
        let expected = r#"Module
  body[0]: AsyncFunctionDef @2:0-3:8
    name: "f"
    args: arguments
      posonlyargs: []
      args[0]: arg @2:45-2:46
        arg: "a"
        annotation: None
        type_comment: None
      vararg: None
      kwonlyargs: []
      kw_defaults: []
      kwarg: None
      defaults: []
    body[0]: Pass @3:4-3:8
    decorator_list[0]: Name @1:1-1:2
      id: "d"
      ctx: Load
    returns: Name @2:51-2:54
      id: "int"
      ctx: Load
    type_comment: None
    type_params[0]: TypeVar @2:12-2:24
      name: "T"
      bound: Name @2:15-2:18
        id: "int"
        ctx: Load
      default_value: Name @2:21-2:24
        id: "str"
        ctx: Load
    type_params[1]: TypeVarTuple @2:26-2:34
      name: "Ts"
      default_value: Starred @2:32-2:34
        value: Name @2:33-2:34
          id: "x"
          ctx: Load
        ctx: Load
    type_params[2]: ParamSpec @2:36-2:43
      name: "P"
      default_value: Name @2:42-2:43
        id: "y"
        ctx: Load
  body[1]: ClassDef @4:0-4:41
    name: "C"
    bases[0]: Name @4:11-4:12
      id: "B"
      ctx: Load
    keywords[0]: keyword @4:14-4:25
      arg: "metaclass"
      value: Name @4:24-4:25
        id: "M"
        ctx: Load
    body[0]: Assign @4:28-4:33
      targets[0]: Name @4:28-4:29
        id: "x"
        ctx: Store
      value: Constant @4:32-4:33
        value: int 1
        kind: None
      type_comment: None
    body[1]: Assign @4:35-4:40
      targets[0]: Name @4:35-4:36
        id: "y"
        ctx: Store
      value: Constant @4:39-4:40
        value: int 2
        kind: None
      type_comment: None
    decorator_list: []
    type_params[0]: TypeVar @4:8-4:9
      name: "T"
      bound: None
      default_value: None
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn elif_chains_nest_and_except_tuples_span_their_types() {
        let source = "if a:\n    pass\nelif b:\n    pass\nelse:\n    pass\ntry:\n    pass\nexcept A, B:\n    pass\nexcept (C) as e:\n    pass\nfinally:\n    pass\ntry:\n    pass\nexcept* E:\n    pass\n";
        let expected = r#"Module
  body[0]: If @1:0-6:8
    test: Name @1:3-1:4
      id: "a"
      ctx: Load
    body[0]: Pass @2:4-2:8
    orelse[0]: If @3:0-6:8
      test: Name @3:5-3:6
        id: "b"
        ctx: Load
      body[0]: Pass @4:4-4:8
      orelse[0]: Pass @6:4-6:8
  body[1]: Try @7:0-14:8
    body[0]: Pass @8:4-8:8
    handlers[0]: ExceptHandler @9:0-10:8
      type: Tuple @9:7-9:11
        elts[0]: Name @9:7-9:8
          id: "A"
          ctx: Load
        elts[1]: Name @9:10-9:11
          id: "B"
          ctx: Load
        ctx: Load
      name: None
      body[0]: Pass @10:4-10:8
    handlers[1]: ExceptHandler @11:0-12:8
      type: Name @11:8-11:9
        id: "C"
        ctx: Load
      name: "e"
      body[0]: Pass @12:4-12:8
    orelse: []
    finalbody[0]: Pass @14:4-14:8
  body[2]: TryStar @15:0-18:8
    body[0]: Pass @16:4-16:8
    handlers[0]: ExceptHandler @17:0-18:8
      type: Name @17:8-17:9
        id: "E"
        ctx: Load
      name: None
      body[0]: Pass @18:4-18:8
    orelse: []
    finalbody: []
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn assignment_targets_and_annotation_simplicity() {
        let source = "(x): int = 1\nx.y: int\nx = y = 1\n*a, = b\nx += yield\nx: int = *a, b\n";
        let expected = r#"Module
  body[0]: AnnAssign @1:0-1:12
    target: Name @1:1-1:2
      id: "x"
      ctx: Store
    annotation: Name @1:5-1:8
      id: "int"
      ctx: Load
    value: Constant @1:11-1:12
      value: int 1
      kind: None
    simple: 0
  body[1]: AnnAssign @2:0-2:8
    target: Attribute @2:0-2:3
      value: Name @2:0-2:1
        id: "x"
        ctx: Load
      attr: "y"
      ctx: Store
    annotation: Name @2:5-2:8
      id: "int"
      ctx: Load
    value: None
    simple: 0
  body[2]: Assign @3:0-3:9
    targets[0]: Name @3:0-3:1
      id: "x"
      ctx: Store
    targets[1]: Name @3:4-3:5
      id: "y"
      ctx: Store
    value: Constant @3:8-3:9
      value: int 1
      kind: None
    type_comment: None
  body[3]: Assign @4:0-4:7
    targets[0]: Tuple @4:0-4:3
      elts[0]: Starred @4:0-4:2
        value: Name @4:1-4:2
          id: "a"
          ctx: Store
        ctx: Store
      ctx: Store
    value: Name @4:6-4:7
      id: "b"
      ctx: Load
    type_comment: None
  body[4]: AugAssign @5:0-5:10
    target: Name @5:0-5:1
      id: "x"
      ctx: Store
    op: Add
    value: Yield @5:5-5:10
      value: None
  body[5]: AnnAssign @6:0-6:14
    target: Name @6:0-6:1
      id: "x"
      ctx: Store
    annotation: Name @6:3-6:6
      id: "int"
      ctx: Load
    value: Tuple @6:9-6:14
      elts[0]: Starred @6:9-6:11
        value: Name @6:10-6:11
          id: "a"
          ctx: Load
        ctx: Load
      elts[1]: Name @6:13-6:14
        id: "b"
        ctx: Load
      ctx: Load
    simple: 1
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn imports_count_levels_and_join_dotted_names() {
        let source = "from ...a.b import (x as y, z,)\nfrom . import *\nimport a . b as c, d\nfrom .... import e\n";
        let expected = r#"Module
  body[0]: ImportFrom @1:0-1:31
    module: "a.b"
    names[0]: alias @1:20-1:26
      name: "x"
      asname: "y"
    names[1]: alias @1:28-1:29
      name: "z"
      asname: None
    level: 3
    is_lazy: 0
  body[1]: ImportFrom @2:0-2:15
    module: None
    names[0]: alias @2:14-2:15
      name: "*"
      asname: None
    level: 1
    is_lazy: 0
  body[2]: Import @3:0-3:20
    names[0]: alias @3:7-3:17
      name: "a.b"
      asname: "c"
    names[1]: alias @3:19-3:20
      name: "d"
      asname: None
    is_lazy: 0
  body[3]: ImportFrom @4:0-4:18
    module: None
    names[0]: alias @4:17-4:18
      name: "e"
      asname: None
    level: 4
    is_lazy: 0
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn statement_errors_report_cpythons_line() {
        let cases = [
            ("if x:\n", 1),
            ("if x:\npass\n", 2),
            ("for x in y\n  pass\n", 1),
            ("def f(\n a,\n b\n)\n  pass\n", 4),
            ("class A(\n B\n)\nx\n", 3),
            ("def f:\n pass\n", 1),
            ("try:\n  pass\n", 2),
            ("try:\n  pass\nx = 1\n", 3),
            ("try:\n pass\nexcept* E:\n pass\nexcept F:\n pass\n", 5),
            ("try:\n pass\nexcept E,\\\n F as e:\n pass\n", 3),
            ("try:\n  work()\nexcept*:\n  pass\n", 3),
            (
                "x = 1\nif x:\n    pass\nelse:\n    pass\nelif y:\n    pass\n",
                6,
            ),
            ("match x\n", 1),
            ("match x:\n", 1),
            ("match x:\n  case 1:\n    pass\n  y = 2\n", 4),
            ("match x:\n  case 1:\n  pass\n", 3),
            ("with (a as b) as c:\n pass\n", 1),
            ("with a as b if c else d:\n pass\n", 1),
            ("x = yield = 3\n", 1),
            ("a, b += 1\n", 1),
            ("[a]: int\n", 1),
            ("x(): int\n", 1),
            ("x = (\n  1) = 2\n", 2),
            ("import\n", 1),
            ("import a from b\n", 1),
            ("from a import b as c.d\n", 1),
            ("from x import a,\n", 1),
            ("from x import (*)\n", 1),
            ("from . import\n", 1),
            ("type X[] = int\n", 1),
            ("type X[**P: (A, B)] = int\n", 1),
            ("async x = 1\n", 1),
            ("@d\n\nx = 1\n", 3),
            ("else:\n  pass\n", 1),
            ("def f():\n    pass\n    return value = 1\n", 3),
            ("del f()\n", 1),
            ("for 1 in x: pass\n", 1),
            (
                "except_star_name = 1\ntry:\n pass\nexcept E as e.x:\n pass\n",
                4,
            ),
        ];
        for (source, line) in cases {
            assert_eq!(
                dump(DumpKind::Ast, source.as_bytes()),
                format!("SyntaxError line={line}\n"),
                "{source:?}"
            );
        }
    }

    #[test]
    fn every_parse_mode_has_its_start_rule() {
        let cases = [
            (
                Mode::Expression,
                "a, b,\n\n",
                r#"Expression
  body: Tuple @1:0-1:5
    elts[0]: Name @1:0-1:1
      id: "a"
      ctx: Load
    elts[1]: Name @1:3-1:4
      id: "b"
      ctx: Load
    ctx: Load
"#,
            ),
            (
                Mode::FunctionType,
                "(int, *Ts, **P) -> str",
                r#"FunctionType
  argtypes[0]: Name @1:1-1:4
    id: "int"
    ctx: Load
  argtypes[1]: Name @1:7-1:9
    id: "Ts"
    ctx: Load
  argtypes[2]: Name @1:13-1:14
    id: "P"
    ctx: Load
  returns: Name @1:19-1:22
    id: "str"
    ctx: Load
"#,
            ),
            (
                Mode::Interactive,
                "x = 1; y = 2\n",
                r#"Interactive
  body[0]: Assign @1:0-1:5
    targets[0]: Name @1:0-1:1
      id: "x"
      ctx: Store
    value: Constant @1:4-1:5
      value: int 1
      kind: None
    type_comment: None
  body[1]: Assign @1:7-1:12
    targets[0]: Name @1:7-1:8
      id: "y"
      ctx: Store
    value: Constant @1:11-1:12
      value: int 2
      kind: None
    type_comment: None
"#,
            ),
        ];
        for (mode, source, expected) in cases {
            let ast = parse(source, mode).expect("the oracle accepts this source");
            assert_eq!(write_ast(&ast, Positions::Shown), expected, "{mode:?}");
        }
    }

    /// `(source, message, line, start column)` of CPython 3.15.2's error for each source.
    fn assert_errors(cases: &[(&str, &str, u32, u32)]) {
        for &(source, message, line, column) in cases {
            let error = parse(source, Mode::Module).expect_err(source);
            assert_eq!(&*error.message, message, "{source:?}");
            assert_eq!(error.line, line, "{source:?}");
            let start = crate::token::LineIndex::new(source).byte_position(error.span.lo);
            assert_eq!(start.col, column, "{source:?}");
        }
    }

    #[test]
    fn lazy_imports_are_soft_keyword_statements() {
        let source = "lazy import a.b as c\nlazy from . import d\nlazy = 1\nlazy\nimport e\n";
        let ast = parse(source, Mode::Module).expect("valid PEP 810 source");
        let dumped = write_ast(&ast, Positions::Hidden);
        assert!(dumped.contains("Import\n    names[0]: alias\n      name: \"a.b\"\n      asname: \"c\"\n    is_lazy: 1\n"), "{dumped}");
        assert!(
            dumped.contains("    level: 1\n    is_lazy: 1\n"),
            "{dumped}"
        );
        assert!(dumped.contains("Import\n    names[0]: alias\n      name: \"e\"\n      asname: None\n    is_lazy: 0\n"), "{dumped}");
        assert_errors(&[
            (
                "lazy from __future__ import annotations\n",
                "lazy from __future__ import is not allowed",
                1,
                0,
            ),
            (
                "from x lazy import y\n",
                "use 'lazy from ... ' instead of 'from ... lazy import'",
                1,
                7,
            ),
            ("lazy import\n", "invalid syntax", 1, 11),
            ("lazy import a from b\n", "invalid syntax", 1, 14),
        ]);
    }

    #[test]
    fn python_315_statement_messages() {
        assert_errors(&[
            (
                "raise from x\n",
                "did you forget an expression between 'raise' and 'from'?",
                1,
                0,
            ),
            (
                "raise x from\n",
                "did you forget an expression after 'from'?",
                1,
                8,
            ),
            (
                "assert x = 1\n",
                "cannot assign to name here. Maybe you meant '==' instead of '='?",
                1,
                7,
            ),
            (
                "assert x, f() := 1\n",
                "cannot use named expression without parentheses here",
                1,
                10,
            ),
            (
                "with a, b,:\n    pass\n",
                "the last 'with' item has a trailing comma",
                1,
                9,
            ),
            (
                "x = 1\ncase [x] if x:\n    pass\n",
                "case statement must be inside match statement",
                2,
                0,
            ),
            (
                "x = 1 <> 2\n",
                "invalid syntax.  Maybe you meant '!=' instead of '<>'?",
                1,
                6,
            ),
            ("x = 1 < > 2\n", "invalid syntax", 1, 8),
            (
                "match x:\n    case {**r, 'a': 1}:\n        pass\n",
                "double star pattern must be the last (right-most) subpattern in the mapping pattern",
                2,
                12,
            ),
        ]);
    }

    #[test]
    fn comprehension_unpacking_and_its_errors() {
        for source in [
            "[*x for x in y]\n",
            "{*x for x in y}\n",
            "{**d for d in ds}\n",
            "(*x for x in y)\n",
            "f(*x for x in y)\n",
            "(*x if c else y for x in z)\n",
            "{**x or y for x in z}\n",
            "match v:\n    case +1 | +2j | +1.5 - 2j:\n        pass\n",
        ] {
            parse(source, Mode::Module).expect(source);
        }
        assert_errors(&[
            (
                "[**d for d in ds]\n",
                "cannot use dict unpacking in list comprehension",
                1,
                1,
            ),
            (
                "(**d for d in ds)\n",
                "cannot use dict unpacking in generator expression",
                1,
                1,
            ),
            (
                "f(**d for d in ds)\n",
                "cannot use dict unpacking in generator expression",
                1,
                2,
            ),
            ("[**d, 1]\n", "cannot use dict unpacking here", 1, 1),
            ("(**d)\n", "cannot use dict unpacking here", 1, 1),
            ("{1, **d}\n", "cannot use dict unpacking here", 1, 4),
            ("{**x, 1: (2 +)}\n", "cannot use dict unpacking here", 1, 1),
            (
                "{**x: y}\n",
                "cannot use dict unpacking in a dictionary key",
                1,
                1,
            ),
            (
                "{**x if c else y, 1: 2}\n",
                "invalid double starred expression. Did you forget to wrap the conditional expression in parentheses?",
                1,
                1,
            ),
            (
                "[1, *x if c else y]\n",
                "invalid starred expression. Did you forget to wrap the conditional expression in parentheses?",
                1,
                4,
            ),
            (
                "{**x if c}\n",
                "expected 'else' after 'if' expression",
                1,
                3,
            ),
            (
                "x = a if b else *c\n",
                "cannot unpack only part of a conditional expression",
                1,
                16,
            ),
            (
                "x = a if b else **c\n",
                "cannot use dict unpacking on only part of a conditional expression",
                1,
                16,
            ),
            (
                "f(z, *x for x in y)\n",
                "Generator expression must be parenthesized",
                1,
                5,
            ),
            ("x = [*a or b]\n", "invalid syntax", 1, 8),
            ("f(*x for x in y, z)\n", "invalid syntax", 1, 15),
        ]);
    }

    #[test]
    fn tokenizer_and_parser_warnings_in_cpython_order() {
        // Expected (line, message) pairs from CPython 3.15.2's `compile` under "always".
        let source = "x = \"\\d\"\ny = b\"\\400\" + '\\8'\nz = 1if a else 2\nw = 0o7in b\nfrom . lazy import name\ns = f\"{a}\\q{b:\\w}\"\n";
        let (result, warnings) = crate::parse::parse_with_warnings(source, Mode::Module);
        result.expect("valid source");
        let escape = |shown: &str, kind: &str| {
            format!(
                "\"\\{shown}\" is an {kind}. Such sequences will not work in the future. Did you mean \"\\\\{shown}\"? A raw string is also an option."
            )
        };
        let expected = [
            (1, escape("d", "invalid escape sequence")),
            (2, escape("400", "invalid octal escape sequence")),
            (2, escape("8", "invalid escape sequence")),
            (3, "invalid decimal literal".to_owned()),
            (4, "invalid octal literal".to_owned()),
            (
                5,
                "'from . lazy import' is the same as 'from .lazy import'; did you mean 'lazy from . import'?"
                    .to_owned(),
            ),
            (6, escape("w", "invalid escape sequence")),
            (6, escape("q", "invalid escape sequence")),
        ];
        let actual: Vec<_> = warnings
            .iter()
            .map(|warning| (warning.line, warning.message.to_string()))
            .collect();
        assert_eq!(actual, expected);
        let first = &warnings[0];
        assert!(first.escape && first.error.source_text);
        assert_eq!(
            &*first.error.message,
            "\"\\d\" is an invalid escape sequence. Did you mean \"\\\\d\"? A raw string is also an option."
        );
        let at = |span: crate::token::Span| {
            crate::token::LineIndex::new(source)
                .byte_position(span.lo)
                .col
        };
        assert_eq!(at(first.error.span), 5);
        assert!(!warnings[5].error.source_text);
        let (_, none) = crate::parse::parse_with_warnings(
            "x = r'\\d' + f'{a!r}' + rb'\\q'\nfrom .lazy import y\n",
            Mode::Module,
        );
        assert!(none.is_empty());
    }
}

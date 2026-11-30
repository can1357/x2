//! Expression grammar, argument lists and assignment targets.

use core::hint::cold_path;

use super::{PResult, Parser, Snapshot, is_generic};
use crate::ast::{
    Arg, Arguments, ArgumentsId, BoolOp, CmpOp, Comprehension, ConstId, Constant, ConstantKind,
    Expr, ExprContext, ExprId, Keyword as AstKeyword, List, Operator, TypeCommentOwner, UnaryOp,
};
use crate::token::{Keyword, Span, Token, TokenKind};
use crate::{SyntaxError, SyntaxErrorKind};

const UNPACKING_HERE: &str = "cannot use dict unpacking here";
const STARRED_CONDITIONAL: &str =
    "invalid starred expression. Did you forget to wrap the conditional expression in parentheses?";
const DOUBLE_STARRED_CONDITIONAL: &str = "invalid double starred expression. Did you forget to wrap the conditional expression in parentheses?";

/// Select the delimiters and annotation grammar of a parameter list.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ParamStyle {
    /// Parameters following a function definition's opening parenthesis.
    Def,
    /// Parameters following `lambda`, terminated by its colon.
    Lambda,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgumentStyle {
    Call,
    Class,
}

#[derive(Clone, Copy)]
enum ItemStyle {
    Expression,
    Named,
    Target,
}

const fn binary_operator(token: TokenKind) -> Option<(u8, Operator)> {
    Some(match token {
        TokenKind::Vbar => (0, Operator::BitOr),
        TokenKind::Circumflex => (1, Operator::BitXor),
        TokenKind::Amper => (2, Operator::BitAnd),
        TokenKind::LeftShift => (3, Operator::LShift),
        TokenKind::RightShift => (3, Operator::RShift),
        TokenKind::Plus => (4, Operator::Add),
        TokenKind::Minus => (4, Operator::Sub),
        TokenKind::Star => (5, Operator::Mult),
        TokenKind::At => (5, Operator::MatMult),
        TokenKind::Slash => (5, Operator::Div),
        TokenKind::DoubleSlash => (5, Operator::FloorDiv),
        TokenKind::Percent => (5, Operator::Mod),
        _ => return None,
    })
}

impl Parser<'_> {
    /// Parse a conditional expression or lambda.
    pub(super) fn expression(&mut self) -> PResult<ExprId> {
        self.nested_rule()?;
        let lo = self.peek().span.lo;
        if self.eat_keyword(Keyword::Lambda).is_some() {
            let args = self.parameters(ParamStyle::Lambda)?;
            self.expect(TokenKind::Colon)?;
            let body = self.expression()?;
            return Ok(self
                .ast
                .new_expr(Expr::Lambda { args, body }, self.span_from(lo)));
        }
        let body = self.disjunction()?;
        if let Some(error) = self.legacy_statement(body) {
            cold_path();
            return Err(error);
        }
        if self.eat_keyword(Keyword::If).is_none() {
            return Ok(body);
        }
        let test = self.disjunction()?;
        if !self.at_keyword(Keyword::Else) && !self.at(TokenKind::Colon) {
            let span = self.ast.span(body).to(self.ast.span(test));
            return Err(self.error(span, "expected 'else' after 'if' expression"));
        }
        self.expect_keyword(Keyword::Else)?;
        // `invalid_if_expression`: no expression starts with `*` or `**`.
        if self.at(TokenKind::Star) {
            cold_path();
            return Err(self.error_here("cannot unpack only part of a conditional expression"));
        }
        if self.at(TokenKind::DoubleStar) {
            cold_path();
            return Err(self
                .error_here("cannot use dict unpacking on only part of a conditional expression"));
        }
        let after_else = self.peek();
        let orelse = self.expression().map_err(|error| {
            // `invalid_expression`'s `disjunction 'if' disjunction 'else' !expression`.
            if is_generic(&error) && !Self::token_starts_expression(after_else) {
                self.error(
                    after_else.span,
                    "expected expression after 'else', but statement is given",
                )
            } else {
                error
            }
        })?;
        Ok(self
            .ast
            .new_expr(Expr::IfExp { test, body, orelse }, self.span_from(lo)))
    }

    /// `invalid_legacy_expression`: a bare `print` or `exec` followed by an expression
    /// (`print "x"`), which no valid expression continues with, is CPython's
    /// `Missing parentheses in call to ...` error spanning the name and that expression.
    fn legacy_statement(&mut self, body: ExprId) -> Option<SyntaxError> {
        let span = self.ast.span(body);
        let name = self.text(span);
        if !matches!(name, "print" | "exec") || self.prev_hi() != span.hi {
            return None;
        }
        let next = self.peek();
        let operand = match next.kind {
            TokenKind::Name => next.keyword.is_none_or(|keyword| {
                keyword.is_soft()
                    || matches!(
                        keyword,
                        Keyword::Not
                            | Keyword::Lambda
                            | Keyword::Await
                            | Keyword::None
                            | Keyword::True
                            | Keyword::False
                    )
            }),
            TokenKind::Number
            | TokenKind::String
            | TokenKind::FstringStart
            | TokenKind::TstringStart
            | TokenKind::Lbrace
            | TokenKind::Tilde
            | TokenKind::Ellipsis => true,
            _ => false,
        };
        if !operand {
            return None;
        }
        let at = self.snapshot();
        let error = self.second_pass(at, |p| {
            let operand = p.star_expressions().ok()?;
            let message =
                format!("Missing parentheses in call to '{name}'. Did you mean {name}(...)?");
            Some(p.error(span.to(p.ast.span(operand)), &message))
        });
        if error.is_none() {
            self.restore(at);
        }
        error
    }

    /// Parse an expression, permitting an unparenthesized assignment expression.
    pub(super) fn named_expression(&mut self) -> PResult<ExprId> {
        let start = self.peek().span.lo;
        if self.at(TokenKind::Name)
            && self.peek().keyword.is_none_or(Keyword::is_soft)
            && self.nth(1).kind == TokenKind::ColonEqual
        {
            let (id, span) = self.identifier()?;
            self.bump();
            let target = self.ast.new_expr(
                Expr::Name {
                    id,
                    ctx: ExprContext::Store,
                },
                span,
            );
            let value = self.expression()?;
            return Ok(self
                .ast
                .new_expr(Expr::NamedExpr { target, value }, self.span_from(span.lo)));
        }
        let value = self.expression()?;
        if self.at(TokenKind::ColonEqual) {
            cold_path();
            let message = format!(
                "cannot use assignment expressions with {}",
                super::stmt::expr_name(&self.ast, value)
            );
            return Err(self.error(self.ast.span(value), &message));
        }
        if self.at(TokenKind::Equal) {
            cold_path();
            // No valid rule continues an expression with `=`: CPython's second pass reaches
            // `invalid_named_expression` here.
            let at = self.snapshot();
            if let Some(error) = self.second_pass(at, |p| p.named_assignment_error(start, value)) {
                return Err(error);
            }
            self.restore(at);
        }
        Ok(value)
    }

    /// Parse an expression list, including bare tuples and unpacking.
    pub(super) fn star_expressions(&mut self) -> PResult<ExprId> {
        self.expression_sequence(ItemStyle::Expression)
    }

    /// Parse an expression list permitting assignment expressions in its items.
    pub(super) fn star_named_expressions(&mut self) -> PResult<ExprId> {
        self.expression_sequence(ItemStyle::Named)
    }

    fn expression_sequence(&mut self, style: ItemStyle) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        let first = self.expression_item(style)?;
        if self.eat(TokenKind::Comma).is_none() {
            return Ok(first);
        }
        let elts = self.ast.begin::<ExprId>();
        self.ast.push(first);
        while self.starts_expression() || self.at(TokenKind::Star) {
            let item = self.expression_item(style)?;
            self.ast.push(item);
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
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

    fn expression_item(&mut self, style: ItemStyle) -> PResult<ExprId> {
        if let Some(star) = self.eat(TokenKind::Star) {
            let value = self.bitwise_or()?;
            return Ok(self.ast.new_expr(
                Expr::Starred {
                    value,
                    ctx: ExprContext::Load,
                },
                self.span_from(star.span.lo),
            ));
        }
        match style {
            ItemStyle::Expression => self.expression(),
            ItemStyle::Named => self.named_expression(),
            ItemStyle::Target => self.bitwise_or(),
        }
    }

    pub(super) fn starts_expression(&self) -> bool {
        Self::token_starts_expression(self.peek())
    }

    /// Whether `token` can begin an expression.
    fn token_starts_expression(token: Token) -> bool {
        match token.kind {
            TokenKind::Name => token.keyword.is_none_or(|kw| {
                kw.is_soft()
                    || matches!(
                        kw,
                        Keyword::None
                            | Keyword::True
                            | Keyword::False
                            | Keyword::Lambda
                            | Keyword::Not
                            | Keyword::Await
                    )
            }),
            TokenKind::Number
            | TokenKind::String
            | TokenKind::FstringStart
            | TokenKind::TstringStart
            | TokenKind::Lpar
            | TokenKind::Lsqb
            | TokenKind::Lbrace
            | TokenKind::Ellipsis
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Tilde => true,
            _ => false,
        }
    }

    /// Parse `yield`, optionally followed by `from` or a value list.
    pub(super) fn yield_expr(&mut self) -> PResult<ExprId> {
        let start = self.expect_keyword(Keyword::Yield)?;
        if self.eat_keyword(Keyword::From).is_some() {
            let value = self.expression()?;
            return Ok(self
                .ast
                .new_expr(Expr::YieldFrom { value }, self.span_from(start.span.lo)));
        }
        let value = if self.starts_expression() || self.at(TokenKind::Star) {
            Some(self.star_expressions()?)
        } else {
            None
        };
        Ok(self
            .ast
            .new_expr(Expr::Yield { value }, self.span_from(start.span.lo)))
    }

    /// Parse a run of `or` expressions.
    pub(super) fn disjunction(&mut self) -> PResult<ExprId> {
        self.boolean_expression(BoolOp::Or)
    }

    fn boolean_expression(&mut self, op: BoolOp) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        let keyword = match op {
            BoolOp::Or => Keyword::Or,
            BoolOp::And => Keyword::And,
        };
        let first = self.boolean_operand(op)?;
        if self.eat_keyword(keyword).is_none() {
            return Ok(first);
        }
        let values = self.ast.begin::<ExprId>();
        self.ast.push(first);
        loop {
            let value = self.boolean_operand(op)?;
            self.ast.push(value);
            if self.eat_keyword(keyword).is_none() {
                break;
            }
        }
        let values = self.ast.end(values);
        Ok(self
            .ast
            .new_expr(Expr::BoolOp { op, values }, self.span_from(lo)))
    }

    fn boolean_operand(&mut self, op: BoolOp) -> PResult<ExprId> {
        match op {
            BoolOp::Or => self.boolean_expression(BoolOp::And),
            BoolOp::And => self.inversion(),
        }
    }

    fn inversion(&mut self) -> PResult<ExprId> {
        self.nested_rule()?;
        if let Some(start) = self.eat_keyword(Keyword::Not) {
            let operand = self.inversion()?;
            return Ok(self.ast.new_expr(
                Expr::UnaryOp {
                    op: UnaryOp::Not,
                    operand,
                },
                self.span_from(start.span.lo),
            ));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        let left = self.bitwise_or()?;
        let Some(op) = self.comparison_operator()? else {
            return Ok(left);
        };
        let ops = self.ast.begin::<CmpOp>();
        let comparators = self.ast.begin::<ExprId>();
        self.ast.push(op);
        let right = self.bitwise_or()?;
        self.ast.push(right);
        while let Some(op) = self.comparison_operator()? {
            self.ast.push(op);
            let right = self.bitwise_or()?;
            self.ast.push(right);
        }
        let ops = self.ast.end(ops);
        let comparators = self.ast.end(comparators);
        Ok(self.ast.new_expr(
            Expr::Compare {
                left,
                ops,
                comparators,
            },
            self.span_from(lo),
        ))
    }

    /// The comparison operator at the current token, consumed. Adjacent `<` `>` is `!=`
    /// under `barry_as_FLUFL` and `invalid_noteq` otherwise (CPython 3.15 no longer
    /// tokenizes `<>` as one operator); `!=` is an error under `barry_as_FLUFL`.
    fn comparison_operator(&mut self) -> PResult<Option<CmpOp>> {
        let token = self.peek();
        if token.kind == TokenKind::Less {
            let greater = self.nth(1);
            if greater.kind == TokenKind::Greater && greater.span.lo == token.span.hi {
                if !self.barry {
                    return Err(self.error(
                        token.span.to(greater.span),
                        "invalid syntax.  Maybe you meant '!=' instead of '<>'?",
                    ));
                }
                self.bump();
                self.bump();
                return Ok(Some(CmpOp::NotEq));
            }
        }
        if token.kind == TokenKind::NotEqual && self.barry {
            cold_path();
            return Err(self.error(token.span, "with Barry as BDFL, use '<>' instead of '!='"));
        }
        Ok(self.plain_comparison_operator())
    }

    fn plain_comparison_operator(&mut self) -> Option<CmpOp> {
        let op = match self.peek().kind {
            TokenKind::EqEqual => CmpOp::Eq,
            TokenKind::NotEqual => CmpOp::NotEq,
            TokenKind::Less => CmpOp::Lt,
            TokenKind::LessEqual => CmpOp::LtE,
            TokenKind::Greater => CmpOp::Gt,
            TokenKind::GreaterEqual => CmpOp::GtE,
            _ if self.at_keyword(Keyword::In) => CmpOp::In,
            _ if self.at_keyword(Keyword::Is) => {
                self.bump();
                return Some(if self.eat_keyword(Keyword::Not).is_some() {
                    CmpOp::IsNot
                } else {
                    CmpOp::Is
                });
            }
            _ if self.at_keyword(Keyword::Not) && self.nth(1).keyword == Some(Keyword::In) => {
                self.bump();
                self.bump();
                return Some(CmpOp::NotIn);
            }
            _ => return None,
        };
        self.bump();
        Some(op)
    }

    /// Parse a bitwise-or expression (the non-comparison target boundary).
    pub(super) fn bitwise_or(&mut self) -> PResult<ExprId> {
        self.binary_expression(0)
    }

    // Only descend the precedence ladder when there is an operator. For a bare
    // name or literal there is one factor and one lookahead, not six rule frames.
    fn binary_expression(&mut self, minimum: u8) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        let mut left = self.factor()?;
        while let Some((level, op)) = binary_operator(self.peek().kind) {
            if level < minimum { break; }
            self.bump();
            let after = self.snapshot();
            let operand = if level == 5 { self.factor() } else { self.binary_expression(level + 1) };
            let right = match operand {
                Ok(right) => right,
                // `invalid_arithmetic`: `sum ('+'|'-'|'*'|'/'|'%'|'//'|'@') 'not' inversion`.
                Err(error) if level >= 4 => {
                    cold_path();
                    return Err(self
                        .not_after_operator(after, Self::inversion)
                        .unwrap_or(error));
                }
                Err(error) => {
                    cold_path();
                    return Err(error);
                }
            };
            left = self
                .ast
                .new_expr(Expr::BinOp { left, op, right }, self.span_from(lo));
        }
        Ok(left)
    }

    fn factor(&mut self) -> PResult<ExprId> {
        self.nested_rule()?;
        let op = match self.peek().kind {
            TokenKind::Plus => UnaryOp::UAdd,
            TokenKind::Minus => UnaryOp::USub,
            TokenKind::Tilde => UnaryOp::Invert,
            _ => return self.power(),
        };
        let start = self.bump();
        let after = self.snapshot();
        let operand = self.factor().map_err(|error| {
            // `invalid_factor`: `('+' | '-' | '~') 'not' factor`.
            self.not_after_operator(after, Self::factor)
                .unwrap_or(error)
        })?;
        Ok(self
            .ast
            .new_expr(Expr::UnaryOp { op, operand }, self.span_from(start.span.lo)))
    }

    /// `'not' operand` at `after` (right after an arithmetic operator), which no valid rule
    /// accepts: `'not' after an operator must be parenthesized` spanning both.
    fn not_after_operator(
        &mut self,
        after: Snapshot,
        operand: fn(&mut Self) -> PResult<ExprId>,
    ) -> Option<SyntaxError> {
        self.second_pass(after, |p| {
            let not = p.eat_keyword(Keyword::Not)?;
            match operand(p) {
                Ok(value) => Some(p.error(
                    not.span.to(p.ast.span(value)),
                    "'not' after an operator must be parenthesized",
                )),
                Err(error) => (!is_generic(&error)).then_some(error),
            }
        })
    }

    fn power(&mut self) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        let left = self.await_primary()?;
        if self.eat(TokenKind::DoubleStar).is_none() {
            return Ok(left);
        }
        // The RHS is a factor, not a power: `-a**-b` is `-(a**(-b))`.
        let right = self.factor()?;
        Ok(self.ast.new_expr(
            Expr::BinOp {
                left,
                op: Operator::Pow,
                right,
            },
            self.span_from(lo),
        ))
    }

    fn await_primary(&mut self) -> PResult<ExprId> {
        if let Some(start) = self.eat_keyword(Keyword::Await) {
            let value = self.primary()?;
            return Ok(self
                .ast
                .new_expr(Expr::Await { value }, self.span_from(start.span.lo)));
        }
        self.primary()
    }

    fn primary(&mut self) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        let mut value = self.atom()?;
        loop {
            value = match self.peek().kind {
                TokenKind::Dot => {
                    self.bump();
                    let (attr, _) = self.identifier()?;
                    self.ast.new_expr(
                        Expr::Attribute {
                            value,
                            attr,
                            ctx: ExprContext::Load,
                        },
                        self.span_from(lo),
                    )
                }
                TokenKind::Lpar => self.call_tail(value, lo)?,
                TokenKind::Lsqb => {
                    self.bump();
                    let slice = self.slices()?;
                    if !self.at(TokenKind::Rsqb) {
                        return Err(self.unclosed_subscript(slice));
                    }
                    self.bump();
                    self.ast.new_expr(
                        Expr::Subscript {
                            value,
                            slice,
                            ctx: ExprContext::Load,
                        },
                        self.span_from(lo),
                    )
                }
                _ => return Ok(value),
            };
        }
    }

    /// The last subscript element's `invalid_expression` when no `]` follows `slice`: a
    /// missing comma.
    #[cold]
    #[inline(never)]
    fn unclosed_subscript(&mut self, slice: ExprId) -> SyntaxError {
        let failure = self.invalid_syntax();
        let last = match self.ast[slice] {
            Expr::Tuple { elts, .. } if !self.is_enclosed(self.ast.span(slice)) => {
                self.ast[elts].last().copied()
            }
            _ => Some(slice),
        };
        last.and_then(|last| self.missing_comma(last))
            .unwrap_or(failure)
    }

    fn atom(&mut self) -> PResult<ExprId> {
        let token = self.peek();
        match token.kind {
            TokenKind::Name => {
                let value = match token.keyword {
                    Some(Keyword::None) => Some(ConstId::NONE),
                    Some(Keyword::True) => Some(ConstId::TRUE),
                    Some(Keyword::False) => Some(ConstId::FALSE),
                    _ => None,
                };
                if let Some(value) = value {
                    self.bump();
                    Ok(self.ast.new_expr(
                        Expr::Constant {
                            value,
                            kind: ConstantKind::Plain,
                        },
                        token.span,
                    ))
                } else {
                    let (id, span) = self.identifier().map_err(|error| {
                        if matches!(
                            token.keyword,
                            Some(Keyword::Pass | Keyword::Break | Keyword::Continue)
                        ) {
                            let at = self.snapshot();
                            return self
                                .second_pass(at, Self::statement_before_if)
                                .unwrap_or(error);
                        }
                        error
                    })?;
                    Ok(self.ast.new_expr(
                        Expr::Name {
                            id,
                            ctx: ExprContext::Load,
                        },
                        span,
                    ))
                }
            }
            TokenKind::Number => self.number(),
            TokenKind::String | TokenKind::FstringStart | TokenKind::TstringStart => self.strings(),
            TokenKind::Ellipsis => {
                self.bump();
                Ok(self.ast.new_expr(
                    Expr::Constant {
                        value: ConstId::ELLIPSIS,
                        kind: ConstantKind::Plain,
                    },
                    token.span,
                ))
            }
            TokenKind::Lpar => self.parenthesized(),
            TokenKind::Lsqb => self.list_display(),
            TokenKind::Lbrace => self.brace_display(),
            _ => Err(self.error_here("invalid syntax")),
        }
    }

    fn parenthesized(&mut self) -> PResult<ExprId> {
        let start = self.expect(TokenKind::Lpar)?;
        if self.eat(TokenKind::Rpar).is_some() {
            return Ok(self.ast.new_expr(
                Expr::Tuple {
                    elts: List::EMPTY,
                    ctx: ExprContext::Load,
                },
                self.span_from(start.span.lo),
            ));
        }
        if self.at_keyword(Keyword::Yield) {
            let value = self.yield_expr()?;
            self.expect(TokenKind::Rpar)?;
            return Ok(value);
        }
        if self.at(TokenKind::DoubleStar) {
            return Err(
                self.leading_dict_unpacking("cannot use dict unpacking in generator expression")
            );
        }
        if self.at(TokenKind::Star) {
            // `genexp` takes `starred_expression` (`'*' expression`, PEP 798), wider than a
            // tuple element's `'*' bitwise_or`.
            let item = self.snapshot();
            let star = self.bump();
            let value = self.expression()?;
            if self.starts_comprehension() {
                let elt = self.ast.new_expr(
                    Expr::Starred {
                        value,
                        ctx: ExprContext::Load,
                    },
                    self.span_from(star.span.lo),
                );
                return self.generator_tail(start.span.lo, elt);
            }
            self.restore(item);
        }
        let first = self.display_item()?;
        if self.starts_comprehension() {
            return self.generator_tail(start.span.lo, first);
        }
        if self.eat(TokenKind::Comma).is_none() {
            self.expect_closing(TokenKind::Rpar, first)?;
            if matches!(self.ast[first], Expr::Starred { .. }) {
                return Err(self.error(self.ast.span(first), "cannot use starred expression here"));
            }
            return Ok(first);
        }
        let elts = self.ast.begin::<ExprId>();
        self.ast.push(first);
        let mut last = first;
        while !self.at(TokenKind::Rpar) {
            last = self.display_item()?;
            self.ast.push(last);
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect_closing(TokenKind::Rpar, last)?;
        let elts = self.ast.end(elts);
        Ok(self.ast.new_expr(
            Expr::Tuple {
                elts,
                ctx: ExprContext::Load,
            },
            self.span_from(start.span.lo),
        ))
    }

    /// The clauses and `)` of a parenthesized generator expression whose element is `elt`.
    fn generator_tail(&mut self, lo: u32, elt: ExprId) -> PResult<ExprId> {
        let generators = self.comprehensions()?;
        self.expect(TokenKind::Rpar)?;
        Ok(self
            .ast
            .new_expr(Expr::GeneratorExp { elt, generators }, self.span_from(lo)))
    }

    /// `star_named_expression_sequence`: an element of a list, tuple or set display, with
    /// the second-pass `invalid_starred_expression_unpacking_sequence` errors.
    fn display_item(&mut self) -> PResult<ExprId> {
        if let Some(unpack) = self.eat(TokenKind::DoubleStar) {
            return Err(match self.bitwise_or() {
                Ok(_) => self.error(unpack.span, UNPACKING_HERE),
                Err(error) => error,
            });
        }
        if !self.at(TokenKind::Star) {
            return self.named_expression();
        }
        let start = self.snapshot();
        let item = self.expression_item(ItemStyle::Named);
        if item.is_ok() && !self.continues_disjunction() {
            return item;
        }
        let failure = item.err().unwrap_or_else(|| self.invalid_syntax());
        Err(self
            .second_pass(start, |p| p.starred_conditional(STARRED_CONDITIONAL))
            .unwrap_or(failure))
    }

    /// Whether the current token can continue a `disjunction` after a `bitwise_or`.
    fn continues_disjunction(&self) -> bool {
        let token = self.peek();
        matches!(
            token.kind,
            TokenKind::EqEqual
                | TokenKind::NotEqual
                | TokenKind::Less
                | TokenKind::Greater
                | TokenKind::LessEqual
                | TokenKind::GreaterEqual
        ) || matches!(
            token.keyword,
            Some(
                Keyword::If | Keyword::Or | Keyword::And | Keyword::Not | Keyword::In | Keyword::Is
            )
        )
    }

    /// `'*' if_expression` (or `'**'`), from the current star token: the error `message`
    /// spanning both, or a specific error met inside the expression.
    fn starred_conditional(&mut self, message: &str) -> Option<SyntaxError> {
        let star = self.bump();
        match self.expression() {
            Ok(value) if matches!(self.ast[value], Expr::IfExp { .. }) => {
                Some(self.error(self.span_from(star.span.lo), message))
            }
            Err(error) if !is_generic(&error) => Some(error),
            _ => None,
        }
    }

    /// `[**…` or `(**…`, which no valid rule accepts: `invalid_comprehension`'s
    /// `'**' expression for_if_clauses` (`message`), else `cannot use dict unpacking here`.
    fn leading_dict_unpacking(&mut self, message: &str) -> SyntaxError {
        let start = self.snapshot();
        let unpack = self.peek();
        let comprehension = self.second_pass(start, |p| {
            p.bump();
            let value = match p.expression() {
                Ok(value) => value,
                Err(error) => return (!is_generic(&error)).then_some(error),
            };
            if !p.starts_comprehension() {
                return None;
            }
            match p.comprehensions() {
                Ok(_) => Some(p.error(unpack.span.to(p.ast.span(value)), message)),
                Err(error) => (!is_generic(&error)).then_some(error),
            }
        });
        if let Some(error) = comprehension {
            return error;
        }
        self.second_pass(start, |p| {
            p.bump();
            p.bitwise_or().ok()?;
            Some(p.error(unpack.span, UNPACKING_HERE))
        })
        .unwrap_or_else(|| self.invalid_syntax())
    }

    fn list_display(&mut self) -> PResult<ExprId> {
        let start = self.expect(TokenKind::Lsqb)?;
        if self.eat(TokenKind::Rsqb).is_some() {
            return Ok(self.ast.new_expr(
                Expr::List {
                    elts: List::EMPTY,
                    ctx: ExprContext::Load,
                },
                self.span_from(start.span.lo),
            ));
        }
        if self.at(TokenKind::DoubleStar) {
            return Err(
                self.leading_dict_unpacking("cannot use dict unpacking in list comprehension")
            );
        }
        let first = self.display_item()?;
        if self.starts_comprehension() {
            let generators = self.comprehensions()?;
            self.expect(TokenKind::Rsqb)?;
            return Ok(self.ast.new_expr(
                Expr::ListComp {
                    elt: first,
                    generators,
                },
                self.span_from(start.span.lo),
            ));
        }
        let elts = self.display_elements(first, TokenKind::Rsqb)?;
        Ok(self.ast.new_expr(
            Expr::List {
                elts,
                ctx: ExprContext::Load,
            },
            self.span_from(start.span.lo),
        ))
    }

    fn brace_display(&mut self) -> PResult<ExprId> {
        let start = self.expect(TokenKind::Lbrace)?;
        if self.eat(TokenKind::Rbrace).is_some() {
            return Ok(self.ast.new_expr(
                Expr::Dict {
                    keys: List::EMPTY,
                    values: List::EMPTY,
                },
                self.span_from(start.span.lo),
            ));
        }
        if self.at(TokenKind::DoubleStar) {
            return self.brace_unpacking(start.span.lo);
        }
        let direct_walrus = self.at(TokenKind::Name) && self.nth(1).kind == TokenKind::ColonEqual;
        let first = self.display_item()?;
        if self.eat(TokenKind::Colon).is_some() {
            if direct_walrus {
                return Err(self.error(self.ast.span(first), "invalid syntax"));
            }
            if matches!(self.ast[first], Expr::Starred { .. }) {
                return Err(self.error(
                    self.ast.span(first),
                    "cannot use a starred expression in a dictionary key",
                ));
            }
            if matches!(self.peek().kind, TokenKind::Rbrace | TokenKind::Comma) {
                // `invalid_double_starred_kvpairs`' `expression a=':' &('}'|',')`.
                return Err(self.error(
                    self.tokens[self.pos - 1].span,
                    "expression expected after dictionary key and ':'",
                ));
            }
            let value = self.dict_value()?;
            if self.starts_comprehension() {
                let generators = self.comprehensions()?;
                self.expect(TokenKind::Rbrace)?;
                return Ok(self.ast.new_expr(
                    Expr::DictComp {
                        key: first,
                        value: Some(value),
                        generators,
                    },
                    self.span_from(start.span.lo),
                ));
            }
            return self.dict_display_tail(start.span.lo, Some(first), value);
        }
        if self.starts_comprehension() {
            let generators = self.comprehensions()?;
            self.expect(TokenKind::Rbrace)?;
            return Ok(self.ast.new_expr(
                Expr::SetComp {
                    elt: first,
                    generators,
                },
                self.span_from(start.span.lo),
            ));
        }
        let elts = self.display_elements(first, TokenKind::Rbrace)?;
        Ok(self
            .ast
            .new_expr(Expr::Set { elts }, self.span_from(start.span.lo)))
    }

    /// `{**…`: the dict comprehension `{**mapping for …}` (PEP 798) or a dict display whose
    /// first item is `**mapping`. A failing display reports the set rule's
    /// `cannot use dict unpacking here` unless a more specific rule matched first.
    fn brace_unpacking(&mut self, lo: u32) -> PResult<ExprId> {
        let start = self.snapshot();
        let unpack = self.bump();
        let failure = match self.expression() {
            Ok(key) if self.starts_comprehension() => {
                match self
                    .comprehensions()
                    .and_then(|generators| self.expect(TokenKind::Rbrace).map(|_| generators))
                {
                    Ok(generators) => {
                        return Ok(self.ast.new_expr(
                            Expr::DictComp {
                                key,
                                value: None,
                                generators,
                            },
                            self.span_from(lo),
                        ));
                    }
                    // `{**a for a in b: c}`: the set display's `'**' bitwise_or` follows.
                    Err(error) => error,
                }
            }
            Err(error) if !is_generic(&error) => return Err(error),
            _ => {
                self.restore(start);
                self.bump();
                match self.dict_display_head(lo, unpack, start) {
                    Ok(display) => return Ok(display),
                    Err(error) => error,
                }
            }
        };
        if !is_generic(&failure) {
            return Err(failure);
        }
        Err(self
            .second_pass(start, |p| {
                p.bump();
                p.bitwise_or().ok()?;
                Some(p.error(unpack.span, UNPACKING_HERE))
            })
            .unwrap_or(failure))
    }

    /// A dict display after its leading `**` (`unpack`, at `start`): the first value, the
    /// second-pass `invalid_kvpair_unpacking` checks on it, then the remaining items.
    fn dict_display_head(&mut self, lo: u32, unpack: Token, start: Snapshot) -> PResult<ExprId> {
        let value = self.bitwise_or();
        if value.is_err() || self.continues_disjunction() {
            let failure = value.err().unwrap_or_else(|| self.invalid_syntax());
            return Err(self
                .second_pass(start, |p| p.starred_conditional(DOUBLE_STARRED_CONDITIONAL))
                .unwrap_or(failure));
        }
        let value = value?;
        if self.at(TokenKind::Colon) {
            let after = self.snapshot();
            let failure = self.invalid_syntax();
            let span = unpack.span.to(self.ast.span(value));
            return Err(self
                .second_pass(after, |p| {
                    p.bump();
                    p.expression()
                        .ok()
                        .map(|_| p.error(span, "cannot use dict unpacking in a dictionary key"))
                })
                .unwrap_or(failure));
        }
        self.dict_display_tail(lo, None, value)
    }

    /// A dict display or comprehension value: `expression`, or the second-pass
    /// `invalid_kvpair_unpacking`/`invalid_kvpair` errors for `*value` and `**value`.
    fn dict_value(&mut self) -> PResult<ExprId> {
        let star = self.peek();
        let message = match star.kind {
            TokenKind::Star => "cannot use a starred expression in a dictionary value",
            TokenKind::DoubleStar => "cannot use dict unpacking in a dictionary value",
            _ => return self.expression(),
        };
        let at = self.snapshot();
        let failure = self.invalid_syntax();
        Err(self
            .second_pass(at, |p| {
                p.bump();
                p.bitwise_or().ok()?;
                Some(p.error(p.span_from(star.span.lo), message))
            })
            .unwrap_or(failure))
    }

    fn display_elements(&mut self, first: ExprId, closing: TokenKind) -> PResult<List<ExprId>> {
        const MESSAGE: &str = "did you forget parentheses around the comprehension target?";
        let elts = self.ast.begin::<ExprId>();
        self.ast.push(first);
        let lo = self.ast.span(first).lo;
        let mut last = None;
        while let Some(comma) = self.eat(TokenKind::Comma) {
            if self.at(closing) {
                break;
            }
            if self.starts_comprehension() {
                // `invalid_comprehension`: to the last element, or the comma after a lone one.
                let hi = last.map_or(comma.span.hi, |last| self.ast.span(last).hi);
                return Err(self.error(Span::new(lo, hi), MESSAGE));
            }
            let item = self.display_item()?;
            self.ast.push(item);
            if self.starts_comprehension() {
                return Err(self.error(self.span_from(lo), MESSAGE));
            }
            last = Some(item);
        }
        self.expect_closing(closing, last.unwrap_or(first))?;
        Ok(self.ast.end(elts))
    }

    /// The `closing` bracket after `last`, the final element of a bracketed list. When
    /// another expression follows instead, CPython's second pass reports
    /// `invalid_expression`'s missing comma.
    fn expect_closing(&mut self, closing: TokenKind, last: ExprId) -> PResult<Token> {
        if let Some(token) = self.eat(closing) {
            return Ok(token);
        }
        let failure = self.invalid_syntax();
        Err(self.missing_comma(last).unwrap_or(failure))
    }

    /// The `:` after a dict display key and the value after it: `invalid_kvpair`'s
    /// `expression !(':')` and `expression ':' &('}'|',')` errors.
    fn dict_colon_value(&mut self, key: ExprId) -> PResult<ExprId> {
        let Some(colon) = self.eat(TokenKind::Colon) else {
            let hi = self.ast.span(key).hi;
            let missing = self.error(
                Span::new(hi.saturating_sub(1), hi),
                "':' expected after dictionary key",
            );
            // The key's own `invalid_expression` (a missing comma) is met first.
            return Err(self.missing_comma(key).unwrap_or(missing));
        };
        if matches!(self.peek().kind, TokenKind::Rbrace | TokenKind::Comma) {
            return Err(self.error(
                colon.span,
                "expression expected after dictionary key and ':'",
            ));
        }
        self.dict_value()
    }

    fn dict_display_tail(
        &mut self,
        lo: u32,
        key: Option<ExprId>,
        value: ExprId,
    ) -> PResult<ExprId> {
        let keys = self.ast.begin::<Option<ExprId>>();
        let values = self.ast.begin::<ExprId>();
        self.ast.push(key);
        self.ast.push(value);
        let mut last = value;
        while self.eat(TokenKind::Comma).is_some() && !self.at(TokenKind::Rbrace) {
            let (key, value) = if self.eat(TokenKind::DoubleStar).is_some() {
                (None, self.bitwise_or()?)
            } else {
                let key = self.expression()?;
                (Some(key), self.dict_colon_value(key)?)
            };
            self.ast.push(key);
            self.ast.push(value);
            last = value;
        }
        self.expect_closing(TokenKind::Rbrace, last)?;
        let keys = self.ast.end(keys);
        let values = self.ast.end(values);
        Ok(self
            .ast
            .new_expr(Expr::Dict { keys, values }, self.span_from(lo)))
    }

    fn starts_comprehension(&self) -> bool {
        self.at_keyword(Keyword::For) || self.at_keyword(Keyword::Async)
    }

    pub(super) fn comprehensions(&mut self) -> PResult<List<Comprehension>> {
        let generators = self.ast.begin::<Comprehension>();
        loop {
            let clause = self.snapshot();
            let is_async = self.eat_keyword(Keyword::Async).is_some();
            self.expect_keyword(Keyword::For)?;
            let target = self
                .star_targets()
                .and_then(|target| self.expect_keyword(Keyword::In).map(|_| target))
                .map_err(|error| {
                    // `invalid_for_if_clause` precedes `invalid_for_target`.
                    self.second_pass(clause, Self::missing_in).unwrap_or(error)
                })?;
            let iter = self.disjunction()?;
            let ifs = self.ast.begin::<ExprId>();
            while self.eat_keyword(Keyword::If).is_some() {
                let test = self.disjunction()?;
                self.ast.push(test);
            }
            let ifs = self.ast.end(ifs);
            self.ast.push(Comprehension {
                target,
                iter,
                ifs,
                is_async,
            });
            if !self.starts_comprehension() {
                break;
            }
        }
        Ok(self.ast.end(generators))
    }

    fn call_tail(&mut self, func: ExprId, lo: u32) -> PResult<ExprId> {
        let (args, keywords) = self.parenthesized_arguments(ArgumentStyle::Call)?;
        Ok(self.ast.new_expr(
            Expr::Call {
                func,
                args,
                keywords,
            },
            self.span_from(lo),
        ))
    }

    /// Parse a class's parenthesized bases and keyword arguments.
    pub(super) fn class_arguments(&mut self) -> PResult<(List<ExprId>, List<AstKeyword>)> {
        self.parenthesized_arguments(ArgumentStyle::Class)
    }

    /// `'(' [arguments] ')'`; arguments the valid grammar rejects are reparsed with
    /// CPython's second-pass argument rules (`invalid_kwarg`, `invalid_starred_expression*`,
    /// `invalid_arguments`), whose error wins over the first pass's.
    fn parenthesized_arguments(
        &mut self,
        style: ArgumentStyle,
    ) -> PResult<(List<ExprId>, List<AstKeyword>)> {
        let start = self.snapshot();
        self.valid_parenthesized_arguments(style).map_err(|error| {
            self.second_pass(start, |p| {
                p.eat(TokenKind::Lpar)?;
                p.invalid_call_arguments()
            })
            .unwrap_or(error)
        })
    }

    fn valid_parenthesized_arguments(
        &mut self,
        style: ArgumentStyle,
    ) -> PResult<(List<ExprId>, List<AstKeyword>)> {
        let opening = self.expect(TokenKind::Lpar)?;
        let args = self.ast.begin::<ExprId>();
        let keywords = self.ast.begin::<AstKeyword>();
        let mut saw_keyword = false;
        let mut saw_unpack = false;
        let mut order_error = None;
        let mut preceding_comma = opening.span;
        let mut count = 0;
        let mut positional = 0;
        while !self.at(TokenKind::Rpar) {
            let item_lo = self.peek().span.lo;
            if let Some(unpack) = self.eat(TokenKind::DoubleStar) {
                let value = self.expression()?;
                if style == ArgumentStyle::Call && count == 0 && self.starts_comprehension() {
                    // `primary genexp` → `invalid_comprehension`: `'(' '**' expression for_if_clauses`.
                    let at = self.snapshot();
                    let failure = self.invalid_syntax();
                    let span = unpack.span.to(self.ast.span(value));
                    return Err(self
                        .second_pass(at, |p| match p.comprehensions() {
                            Ok(_) => Some(
                                p.error(span, "cannot use dict unpacking in generator expression"),
                            ),
                            Err(error) => (!is_generic(&error)).then_some(error),
                        })
                        .unwrap_or(failure));
                }
                self.ast.push(AstKeyword {
                    arg: None,
                    value,
                    span: self.span_from(item_lo),
                });
                saw_keyword = true;
                saw_unpack = true;
            } else if self.eat(TokenKind::Star).is_some() {
                if saw_unpack {
                    return Err(self.error(
                        preceding_comma,
                        "iterable argument unpacking follows keyword argument unpacking",
                    ));
                }
                let value = self.expression()?;
                let value = self.ast.new_expr(
                    Expr::Starred {
                        value,
                        ctx: ExprContext::Load,
                    },
                    self.span_from(item_lo),
                );
                if style == ArgumentStyle::Call && self.starts_comprehension() {
                    // PEP 798: `f(*x for x in y)`; `invalid_arguments`'
                    // `_PyPegen_nonparen_genexp_in_call` after other positional arguments.
                    if count != 0 && positional == 0 {
                        // Only keywords precede: no rule reads past the `for`.
                        return Err(self.invalid_syntax());
                    }
                    let generators = self.comprehensions()?;
                    if positional != 0 {
                        return Err(self.error(
                            self.span_from(item_lo),
                            "Generator expression must be parenthesized",
                        ));
                    }
                    if !self.at(TokenKind::Rpar) {
                        return Err(self.invalid_syntax());
                    }
                    self.bump();
                    let value = self.ast.new_expr(
                        Expr::GeneratorExp {
                            elt: value,
                            generators,
                        },
                        self.span_from(opening.span.lo),
                    );
                    self.ast.push(value);
                    let args = self.ast.end(args);
                    let keywords = self.ast.end(keywords);
                    return Ok((args, keywords));
                }
                self.ast.push(value);
                positional += 1;
            } else if self.at(TokenKind::Name) && self.nth(1).kind == TokenKind::Equal {
                let (arg, _) = self.identifier()?;
                self.bump();
                let value = self.expression()?;
                self.ast.push(AstKeyword {
                    arg: Some(arg),
                    value,
                    span: self.span_from(item_lo),
                });
                saw_keyword = true;
            } else {
                let value = self.named_expression()?;
                if self.starts_comprehension() {
                    if style == ArgumentStyle::Class {
                        // `class C(x for x in y)`: `_PyPegen_nonparen_genexp_in_call` accepts
                        // a single argument, so only the generic error remains.
                        return Err(self.invalid_syntax());
                    }
                    if count != 0 {
                        let lo = self.ast.span(value).lo;
                        self.comprehensions()?;
                        return Err(self.error(
                            self.span_from(lo),
                            "Generator expression must be parenthesized",
                        ));
                    }
                    let generators = self.comprehensions()?;
                    if !self.at(TokenKind::Rpar) {
                        // `invalid_arguments`' `expression for_if_clauses ','`, spanning the
                        // element to the last comprehension item; nothing else matches.
                        if !self.at(TokenKind::Comma) {
                            return Err(self.invalid_syntax());
                        }
                        return Err(self.error(
                            self.span_from(self.ast.span(value).lo),
                            "Generator expression must be parenthesized",
                        ));
                    }
                    self.bump();
                    let value = self.ast.new_expr(
                        Expr::GeneratorExp {
                            elt: value,
                            generators,
                        },
                        self.span_from(opening.span.lo),
                    );
                    self.ast.push(value);
                    let args = self.ast.end(args);
                    let keywords = self.ast.end(keywords);
                    return Ok((args, keywords));
                }
                if saw_keyword {
                    let message = if saw_unpack {
                        "positional argument follows keyword argument unpacking"
                    } else {
                        "positional argument follows keyword argument"
                    };
                    order_error.get_or_insert(message);
                }
                self.ast.push(value);
                positional += 1;
            }
            count += 1;
            if let Some(comma) = self.eat(TokenKind::Comma) {
                preceding_comma = comma.span;
            } else {
                break;
            }
        }
        if let Some(message) = order_error {
            return Err(self.error_here(message));
        }
        self.expect(TokenKind::Rpar)?;
        let args = self.ast.end(args);
        let keywords = self.ast.end(keywords);
        Ok((args, keywords))
    }

    fn slices(&mut self) -> PResult<ExprId> {
        let lo = self.peek().span.lo;
        let first = self.slice_item()?;
        let comma = self.eat(TokenKind::Comma);
        if comma.is_none() {
            if matches!(self.ast[first], Expr::Starred { .. }) {
                let elts = self.ast.list(&[first]);
                return Ok(self.ast.new_expr(
                    Expr::Tuple {
                        elts,
                        ctx: ExprContext::Load,
                    },
                    self.span_from(lo),
                ));
            }
            return Ok(first);
        }
        let elts = self.ast.begin::<ExprId>();
        self.ast.push(first);
        while !self.at(TokenKind::Rsqb) {
            let item = self.slice_item()?;
            self.ast.push(item);
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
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

    fn slice_item(&mut self) -> PResult<ExprId> {
        if let Some(start) = self.eat(TokenKind::Star) {
            // `starred_expression`'s last alternative, `invalid_starred_expression`.
            let value = self.expression().map_err(|error| {
                if is_generic(&error) {
                    self.furthest_error(SyntaxErrorKind::Syntax, "Invalid star expression")
                } else {
                    error
                }
            })?;
            return Ok(self.ast.new_expr(
                Expr::Starred {
                    value,
                    ctx: ExprContext::Load,
                },
                self.span_from(start.span.lo),
            ));
        }
        let lo = self.peek().span.lo;
        let direct_walrus = self.at(TokenKind::Name) && self.nth(1).kind == TokenKind::ColonEqual;
        let lower = if self.at(TokenKind::Colon) {
            None
        } else {
            Some(self.named_expression()?)
        };
        if self.eat(TokenKind::Colon).is_none() {
            return lower.ok_or_else(|| self.error_here("invalid syntax"));
        }
        if direct_walrus {
            return Err(self.error_here("invalid syntax"));
        }
        let upper = if self.starts_expression() {
            Some(self.expression()?)
        } else {
            None
        };
        let step = if self.eat(TokenKind::Colon).is_some() && self.starts_expression() {
            Some(self.expression()?)
        } else {
            None
        };
        Ok(self
            .ast
            .new_expr(Expr::Slice { lower, upper, step }, self.span_from(lo)))
    }

    /// Parse assignment targets, validating them before changing their contexts.
    pub(super) fn star_targets(&mut self) -> PResult<ExprId> {
        let target = self.expression_sequence(ItemStyle::Target)?;
        self.validate_target(target, ExprContext::Store)?;
        self.ast.set_context(target, ExprContext::Store);
        Ok(target)
    }

    /// Parse the comma-separated targets of `del`, with recursive `Del` contexts.
    pub(super) fn del_targets(&mut self) -> PResult<List<ExprId>> {
        let targets = self.ast.begin::<ExprId>();
        loop {
            let target = self.expression_item(ItemStyle::Expression)?;
            self.validate_target(target, ExprContext::Del)?;
            self.ast.set_context(target, ExprContext::Del);
            self.ast.push(target);
            if self.eat(TokenKind::Comma).is_none() || !self.starts_expression() {
                break;
            }
        }
        Ok(self.ast.end(targets))
    }

    /// Validate an assignment or deletion target without changing its context.
    pub(super) fn validate_target(&self, target: ExprId, context: ExprContext) -> PResult<()> {
        match self.ast[target] {
            Expr::Name { .. } | Expr::Attribute { .. } | Expr::Subscript { .. } => Ok(()),
            Expr::Tuple { elts, .. } | Expr::List { elts, .. } => {
                for &elt in &self.ast[elts] {
                    self.validate_target(elt, context)?;
                }
                Ok(())
            }
            Expr::Starred { value, .. } if context == ExprContext::Store => {
                self.validate_target(value, context)
            }
            _ => {
                // `_PyPegen_get_invalid_target`'s node, named by `_PyPegen_get_expr_name`.
                let description = super::stmt::expr_name(&self.ast, target);
                let action = if context == ExprContext::Del {
                    "delete"
                } else {
                    "assign to"
                };
                Err(self.error(
                    self.ast.span(target),
                    &format!("cannot {action} {description}"),
                ))
            }
        }
    }

    /// Parse the full parameter grammar after `(` or `lambda` (without its terminator).
    ///
    /// A list the valid grammar rejects is reparsed with CPython's second-pass parameter
    /// rules (`invalid_parameters`, `invalid_star_etc`, `invalid_kwds`, `invalid_default`),
    /// whose error wins over the first pass's.
    pub(super) fn parameters(&mut self, style: ParamStyle) -> PResult<ArgumentsId> {
        let start = self.snapshot();
        self.valid_parameters(style).map_err(|error| {
            self.second_pass(start, |p| p.invalid_parameter_list(style))
                .unwrap_or(error)
        })
    }

    fn valid_parameters(&mut self, style: ParamStyle) -> PResult<ArgumentsId> {
        let terminator = match style {
            ParamStyle::Def => TokenKind::Rpar,
            ParamStyle::Lambda => TokenKind::Colon,
        };
        if self.at(terminator) {
            return Ok(self.ast.new_arguments(Arguments::EMPTY));
        }
        let mut positional = self.ast.begin::<Arg>();
        let defaults = self.ast.begin::<ExprId>();
        let mut posonlyargs = List::EMPTY;
        let mut positional_count = 0;
        let mut saw_slash = false;
        let mut saw_default = false;
        while !self.at(terminator) && !self.at(TokenKind::Star) && !self.at(TokenKind::DoubleStar) {
            if self.eat(TokenKind::Slash).is_some() {
                if saw_slash || positional_count == 0 {
                    return Err(self.invalid_syntax());
                }
                posonlyargs = self.ast.end(positional);
                positional = self.ast.begin::<Arg>();
                saw_slash = true;
                if self.eat(TokenKind::Comma).is_none() {
                    if !self.at(terminator) {
                        return Err(self.invalid_syntax());
                    }
                    break;
                }
                continue;
            }
            let arg = self.parameter(style)?;
            let default = self.parameter_default()?;
            if let Some(default) = default {
                saw_default = true;
                self.ast.push(default);
            } else if saw_default {
                return Err(self.error(
                    arg.span,
                    "parameter without a default follows parameter with a default",
                ));
            }
            self.ast.push(arg);
            positional_count += 1;
            let comma = self.eat(TokenKind::Comma).is_some();
            self.parameter_type_comment(style, arg);
            if !comma {
                if !self.at(terminator) {
                    return Err(self.error_here("invalid syntax"));
                }
                break;
            }
        }
        let args = self.ast.end(positional);
        let mut vararg = None;
        let mut kwarg = None;
        let mut bare_star = None;
        if let Some(star) = self.eat(TokenKind::Star) {
            if self.at(TokenKind::Comma) {
                self.bump();
                if style == ParamStyle::Def && self.at(TokenKind::TypeComment) {
                    return Err(self.furthest_error(
                        SyntaxErrorKind::Syntax,
                        "bare * has associated type comment",
                    ));
                }
                bare_star = Some(star.span);
            } else if self.at(terminator) {
                let span = if style == ParamStyle::Lambda {
                    self.peek().span
                } else {
                    star.span
                };
                return Err(self.error(span, "named parameters must follow bare *"));
            } else {
                let arg = self.var_parameter(style)?;
                vararg = Some(arg);
                if self.at(TokenKind::Equal) {
                    return Err(
                        self.error_here("var-positional parameter cannot have default value")
                    );
                }
                let comma = self.eat(TokenKind::Comma).is_some();
                self.parameter_type_comment(style, arg);
                if !comma && !self.at(terminator) {
                    return Err(self.error_here("invalid syntax"));
                }
            }
        }
        let kwonlyargs = self.ast.begin::<Arg>();
        let kw_defaults = self.ast.begin::<Option<ExprId>>();
        let mut keyword_count = 0;
        if vararg.is_some() || bare_star.is_some() {
            while !self.at(terminator) && !self.at(TokenKind::DoubleStar) {
                let arg = self.parameter(style)?;
                let default = self.parameter_default()?;
                self.ast.push(arg);
                self.ast.push(default);
                keyword_count += 1;
                let comma = self.eat(TokenKind::Comma).is_some();
                self.parameter_type_comment(style, arg);
                if !comma {
                    break;
                }
            }
        }
        if let Some(span) = bare_star
            && keyword_count == 0
        {
            let span = if style == ParamStyle::Lambda {
                self.peek().span
            } else {
                span
            };
            return Err(self.error(span, "named parameters must follow bare *"));
        }
        if self.eat(TokenKind::DoubleStar).is_some() {
            let arg = self.parameter(style)?;
            kwarg = Some(arg);
            if self.at(TokenKind::Equal) {
                return Err(self.error_here("var-keyword parameter cannot have default value"));
            }
            self.eat(TokenKind::Comma);
            self.parameter_type_comment(style, arg);
        }
        if !self.at(terminator) {
            return Err(self.error_here("invalid syntax"));
        }
        let kwonlyargs = self.ast.end(kwonlyargs);
        let kw_defaults = self.ast.end(kw_defaults);
        let defaults = self.ast.end(defaults);
        Ok(self.ast.new_arguments(Arguments {
            posonlyargs,
            args,
            vararg,
            kwonlyargs,
            kw_defaults,
            kwarg,
            defaults,
        }))
    }

    /// The `TYPE_COMMENT?` a `def` parameter may carry after its comma, or before `)`
    /// when no comma follows (the caller then requires the terminator).
    fn parameter_type_comment(&mut self, style: ParamStyle, arg: Arg) {
        if style == ParamStyle::Def {
            let comment = self.type_comment();
            self.attach_type_comment(TypeCommentOwner::Arg(arg.span.lo), comment);
        }
    }

    fn parameter_default(&mut self) -> PResult<Option<ExprId>> {
        let Some(equal) = self.eat(TokenKind::Equal) else {
            return Ok(None);
        };
        if self.at(TokenKind::Rpar) || self.at(TokenKind::Comma) {
            return Err(self.error(equal.span, "expected default value expression"));
        }
        self.expression().map(Some)
    }

    fn parameter(&mut self, style: ParamStyle) -> PResult<Arg> {
        let (arg, span) = self.identifier()?;
        let annotation = if style == ParamStyle::Def && self.eat(TokenKind::Colon).is_some() {
            Some(self.annotation()?)
        } else {
            None
        };
        Ok(Arg {
            arg,
            annotation,
            span: self.span_from(span.lo),
        })
    }

    fn var_parameter(&mut self, style: ParamStyle) -> PResult<Arg> {
        let (arg, span) = self.identifier()?;
        let annotation = if style == ParamStyle::Def && self.eat(TokenKind::Colon).is_some() {
            if let Some(star) = self.eat(TokenKind::Star) {
                let value = self.bitwise_or()?;
                Some(self.ast.new_expr(
                    Expr::Starred {
                        value,
                        ctx: ExprContext::Load,
                    },
                    self.span_from(star.span.lo),
                ))
            } else {
                Some(self.annotation()?)
            }
        } else {
            None
        };
        Ok(Arg {
            arg,
            annotation,
            span: self.span_from(span.lo),
        })
    }

    /// Parse an ordinary annotation expression.
    pub(super) fn annotation(&mut self) -> PResult<ExprId> {
        self.expression()
    }

    /// Parse a signed real literal or a real-plus/minus-imaginary pattern literal.
    pub(super) fn signed_number(&mut self) -> PResult<ExprId> {
        // CPython 3.15 accepts a unary `+` as well as `-` (`signed_number`, `signed_real_number`).
        let sign = match self.peek().kind {
            TokenKind::Minus => Some((self.bump(), UnaryOp::USub)),
            TokenKind::Plus => Some((self.bump(), UnaryOp::UAdd)),
            _ => None,
        };
        let mut value = self.number()?;
        if let Some((token, op)) = sign {
            value = self.ast.new_expr(
                Expr::UnaryOp { op, operand: value },
                self.span_from(token.span.lo),
            );
        }
        if matches!(self.peek().kind, TokenKind::Plus | TokenKind::Minus) {
            let left_number = match self.ast[value] {
                Expr::UnaryOp { operand, .. } => operand,
                _ => value,
            };
            if !self.is_real_number(left_number) {
                return Err(self.error(
                    self.ast.span(value),
                    "real number required in complex literal",
                ));
            }
            let op = if self.bump().kind == TokenKind::Plus {
                Operator::Add
            } else {
                Operator::Sub
            };
            let right = self.number()?;
            if !matches!(self.ast[right], Expr::Constant { value, .. } if matches!(self.ast.constant(value), Constant::Complex(_)))
            {
                return Err(self.error(
                    self.ast.span(right),
                    "imaginary number required in complex literal",
                ));
            }
            let span = self.ast.span(value).to(self.ast.span(right));
            value = self.ast.new_expr(
                Expr::BinOp {
                    left: value,
                    op,
                    right,
                },
                span,
            );
        }
        Ok(value)
    }

    fn is_real_number(&self, expr: ExprId) -> bool {
        matches!(self.ast[expr], Expr::Constant { value, .. }
            if matches!(self.ast.constant(value), Constant::Int(_) | Constant::Float(_)))
    }

    /// Parse an identifier followed by dotted attributes for a value pattern.
    pub(super) fn dotted_name_expr(&mut self) -> PResult<ExprId> {
        let (id, span) = self.identifier()?;
        let mut value = self.ast.new_expr(
            Expr::Name {
                id,
                ctx: ExprContext::Load,
            },
            span,
        );
        while self.eat(TokenKind::Dot).is_some() {
            let (attr, _) = self.identifier()?;
            value = self.ast.new_expr(
                Expr::Attribute {
                    value,
                    attr,
                    ctx: ExprContext::Load,
                },
                self.span_from(span.lo),
            );
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use crate::dump::{DumpKind, dump};

    #[test]
    fn precedence_and_associativity() {
        let source = "-a**-b**c, a-b-c, a if b else c if d else e, a is not b not in c\n";
        let expected = r#"Module
  body[0]: Expr
    value: Tuple
      elts[0]: UnaryOp
        op: USub
        operand: BinOp
          left: Name
            id: "a"
            ctx: Load
          op: Pow
          right: UnaryOp
            op: USub
            operand: BinOp
              left: Name
                id: "b"
                ctx: Load
              op: Pow
              right: Name
                id: "c"
                ctx: Load
      elts[1]: BinOp
        left: BinOp
          left: Name
            id: "a"
            ctx: Load
          op: Sub
          right: Name
            id: "b"
            ctx: Load
        op: Sub
        right: Name
          id: "c"
          ctx: Load
      elts[2]: IfExp
        test: Name
          id: "b"
          ctx: Load
        body: Name
          id: "a"
          ctx: Load
        orelse: IfExp
          test: Name
            id: "d"
            ctx: Load
          body: Name
            id: "c"
            ctx: Load
          orelse: Name
            id: "e"
            ctx: Load
      elts[3]: Compare
        left: Name
          id: "a"
          ctx: Load
        ops[0]: IsNot
        ops[1]: NotIn
        comparators[0]: Name
          id: "b"
          ctx: Load
        comparators[1]: Name
          id: "c"
          ctx: Load
      ctx: Load
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected);
    }

    #[test]
    fn boolean_and_binary_ladder() {
        let source = "a | b ^ c & d << e + f * g, a or b and not c, await a ** b\n";
        let expected = r#"Module
  body[0]: Expr
    value: Tuple
      elts[0]: BinOp
        left: Name
          id: "a"
          ctx: Load
        op: BitOr
        right: BinOp
          left: Name
            id: "b"
            ctx: Load
          op: BitXor
          right: BinOp
            left: Name
              id: "c"
              ctx: Load
            op: BitAnd
            right: BinOp
              left: Name
                id: "d"
                ctx: Load
              op: LShift
              right: BinOp
                left: Name
                  id: "e"
                  ctx: Load
                op: Add
                right: BinOp
                  left: Name
                    id: "f"
                    ctx: Load
                  op: Mult
                  right: Name
                    id: "g"
                    ctx: Load
      elts[1]: BoolOp
        op: Or
        values[0]: Name
          id: "a"
          ctx: Load
        values[1]: BoolOp
          op: And
          values[0]: Name
            id: "b"
            ctx: Load
          values[1]: UnaryOp
            op: Not
            operand: Name
              id: "c"
              ctx: Load
      elts[2]: BinOp
        left: Await
          value: Name
            id: "a"
            ctx: Load
        op: Pow
        right: Name
          id: "b"
          ctx: Load
      ctx: Load
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected);
    }

    #[test]
    fn nested_async_comprehensions() {
        let source = "[[x for x in y] async for y in z if p for q in r if s]\n";
        let expected = r#"Module
  body[0]: Expr
    value: ListComp
      elt: ListComp
        elt: Name
          id: "x"
          ctx: Load
        generators[0]: comprehension
          target: Name
            id: "x"
            ctx: Store
          iter: Name
            id: "y"
            ctx: Load
          ifs: []
          is_async: 0
      generators[0]: comprehension
        target: Name
          id: "y"
          ctx: Store
        iter: Name
          id: "z"
          ctx: Load
        ifs[0]: Name
          id: "p"
          ctx: Load
        is_async: 1
      generators[1]: comprehension
        target: Name
          id: "q"
          ctx: Store
        iter: Name
          id: "r"
          ctx: Load
        ifs[0]: Name
          id: "s"
          ctx: Load
        is_async: 0
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected);
    }

    #[test]
    fn generator_call_and_slice_positions() {
        let source = "f((x) for x in (y))[(a):, *b]\n";
        let expected = r#"Module
  body[0]: Expr @1:0-1:29
    value: Subscript @1:0-1:29
      value: Call @1:0-1:19
        func: Name @1:0-1:1
          id: "f"
          ctx: Load
        args[0]: GeneratorExp @1:1-1:19
          elt: Name @1:3-1:4
            id: "x"
            ctx: Load
          generators[0]: comprehension
            target: Name @1:10-1:11
              id: "x"
              ctx: Store
            iter: Name @1:16-1:17
              id: "y"
              ctx: Load
            ifs: []
            is_async: 0
        keywords: []
      slice: Tuple @1:20-1:28
        elts[0]: Slice @1:20-1:24
          lower: Name @1:21-1:22
            id: "a"
            ctx: Load
          upper: None
          step: None
        elts[1]: Starred @1:26-1:28
          value: Name @1:27-1:28
            id: "b"
            ctx: Load
          ctx: Load
        ctx: Load
      ctx: Load
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn all_def_parameter_kinds() {
        let source = "def f(a: A=1, /, b=2, *args: *Ts, c, d=3, **kw: K): pass\n";
        let expected = r#"Module
  body[0]: FunctionDef @1:0-1:56
    name: "f"
    args: arguments
      posonlyargs[0]: arg @1:6-1:10
        arg: "a"
        annotation: Name @1:9-1:10
          id: "A"
          ctx: Load
        type_comment: None
      args[0]: arg @1:17-1:18
        arg: "b"
        annotation: None
        type_comment: None
      vararg: arg @1:23-1:32
        arg: "args"
        annotation: Starred @1:29-1:32
          value: Name @1:30-1:32
            id: "Ts"
            ctx: Load
          ctx: Load
        type_comment: None
      kwonlyargs[0]: arg @1:34-1:35
        arg: "c"
        annotation: None
        type_comment: None
      kwonlyargs[1]: arg @1:37-1:38
        arg: "d"
        annotation: None
        type_comment: None
      kw_defaults[0]: None
      kw_defaults[1]: Constant @1:39-1:40
        value: int 3
        kind: None
      kwarg: arg @1:44-1:49
        arg: "kw"
        annotation: Name @1:48-1:49
          id: "K"
          ctx: Load
        type_comment: None
      defaults[0]: Constant @1:11-1:12
        value: int 1
        kind: None
      defaults[1]: Constant @1:19-1:20
        value: int 2
        kind: None
    body[0]: Pass @1:52-1:56
    decorator_list: []
    returns: None
    type_comment: None
    type_params: []
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn all_lambda_parameter_kinds() {
        let source = "lambda a=1, /, b=2, *xs, c, d=3, **kw: (a, b)\n";
        let expected = r#"Module
  body[0]: Expr
    value: Lambda
      args: arguments
        posonlyargs[0]: arg
          arg: "a"
          annotation: None
          type_comment: None
        args[0]: arg
          arg: "b"
          annotation: None
          type_comment: None
        vararg: arg
          arg: "xs"
          annotation: None
          type_comment: None
        kwonlyargs[0]: arg
          arg: "c"
          annotation: None
          type_comment: None
        kwonlyargs[1]: arg
          arg: "d"
          annotation: None
          type_comment: None
        kw_defaults[0]: None
        kw_defaults[1]: Constant
          value: int 3
          kind: None
        kwarg: arg
          arg: "kw"
          annotation: None
          type_comment: None
        defaults[0]: Constant
          value: int 1
          kind: None
        defaults[1]: Constant
          value: int 2
          kind: None
      body: Tuple
        elts[0]: Name
          id: "a"
          ctx: Load
        elts[1]: Name
          id: "b"
          ctx: Load
        ctx: Load
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected);
    }

    #[test]
    fn parenthesized_position_boundaries() {
        let source = "(x), ((x)), (), (a+b), (a,b)\n";
        let expected = r#"Module
  body[0]: Expr @1:0-1:28
    value: Tuple @1:0-1:28
      elts[0]: Name @1:1-1:2
        id: "x"
        ctx: Load
      elts[1]: Name @1:7-1:8
        id: "x"
        ctx: Load
      elts[2]: Tuple @1:12-1:14
        elts: []
        ctx: Load
      elts[3]: BinOp @1:17-1:20
        left: Name @1:17-1:18
          id: "a"
          ctx: Load
        op: Add
        right: Name @1:19-1:20
          id: "b"
          ctx: Load
      elts[4]: Tuple @1:23-1:28
        elts[0]: Name @1:24-1:25
          id: "a"
          ctx: Load
        elts[1]: Name @1:26-1:27
          id: "b"
          ctx: Load
        ctx: Load
      ctx: Load
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn deletion_contexts() {
        let source = "del (a, [b, c.d]), e[f]\n";
        let expected = r#"Module
  body[0]: Delete
    targets[0]: Tuple
      elts[0]: Name
        id: "a"
        ctx: Del
      elts[1]: List
        elts[0]: Name
          id: "b"
          ctx: Del
        elts[1]: Attribute
          value: Name
            id: "c"
            ctx: Load
          attr: "d"
          ctx: Del
        ctx: Del
      ctx: Del
    targets[1]: Subscript
      value: Name
        id: "e"
        ctx: Load
      slice: Name
        id: "f"
        ctx: Load
      ctx: Del
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected);
    }

    #[test]
    fn other_comprehension_kinds() {
        let source = "({x for x in y}, {k:v for k,v in z}, (x for x in y))\n";
        let expected = r#"Module
  body[0]: Expr
    value: Tuple
      elts[0]: SetComp
        elt: Name
          id: "x"
          ctx: Load
        generators[0]: comprehension
          target: Name
            id: "x"
            ctx: Store
          iter: Name
            id: "y"
            ctx: Load
          ifs: []
          is_async: 0
      elts[1]: DictComp
        key: Name
          id: "k"
          ctx: Load
        value: Name
          id: "v"
          ctx: Load
        generators[0]: comprehension
          target: Tuple
            elts[0]: Name
              id: "k"
              ctx: Store
            elts[1]: Name
              id: "v"
              ctx: Store
            ctx: Store
          iter: Name
            id: "z"
            ctx: Load
          ifs: []
          is_async: 0
      elts[2]: GeneratorExp
        elt: Name
          id: "x"
          ctx: Load
        generators[0]: comprehension
          target: Name
            id: "x"
            ctx: Store
          iter: Name
            id: "y"
            ctx: Load
          ifs: []
          is_async: 0
      ctx: Load
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected);
    }

    #[test]
    fn singleton_starred_subscripts_and_lambda_bounds() {
        let source = "a[*x], a[*x if y else z], a[lambda: x:lambda: y], a[(x:=y):]\n";
        let expected = r#"Module
  body[0]: Expr @1:0-1:60
    value: Tuple @1:0-1:60
      elts[0]: Subscript @1:0-1:5
        value: Name @1:0-1:1
          id: "a"
          ctx: Load
        slice: Tuple @1:2-1:4
          elts[0]: Starred @1:2-1:4
            value: Name @1:3-1:4
              id: "x"
              ctx: Load
            ctx: Load
          ctx: Load
        ctx: Load
      elts[1]: Subscript @1:7-1:24
        value: Name @1:7-1:8
          id: "a"
          ctx: Load
        slice: Tuple @1:9-1:23
          elts[0]: Starred @1:9-1:23
            value: IfExp @1:10-1:23
              test: Name @1:15-1:16
                id: "y"
                ctx: Load
              body: Name @1:10-1:11
                id: "x"
                ctx: Load
              orelse: Name @1:22-1:23
                id: "z"
                ctx: Load
            ctx: Load
          ctx: Load
        ctx: Load
      elts[2]: Subscript @1:26-1:48
        value: Name @1:26-1:27
          id: "a"
          ctx: Load
        slice: Slice @1:28-1:47
          lower: Lambda @1:28-1:37
            args: arguments
              posonlyargs: []
              args: []
              vararg: None
              kwonlyargs: []
              kw_defaults: []
              kwarg: None
              defaults: []
            body: Name @1:36-1:37
              id: "x"
              ctx: Load
          upper: Lambda @1:38-1:47
            args: arguments
              posonlyargs: []
              args: []
              vararg: None
              kwonlyargs: []
              kw_defaults: []
              kwarg: None
              defaults: []
            body: Name @1:46-1:47
              id: "y"
              ctx: Load
          step: None
        ctx: Load
      elts[3]: Subscript @1:50-1:60
        value: Name @1:50-1:51
          id: "a"
          ctx: Load
        slice: Slice @1:52-1:59
          lower: NamedExpr @1:53-1:57
            target: Name @1:53-1:54
              id: "x"
              ctx: Store
            value: Name @1:56-1:57
              id: "y"
              ctx: Load
          upper: None
          step: None
        ctx: Load
      ctx: Load
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn class_argument_positions_and_explicit_generator() {
        let source = "class A(*bases, metaclass=M, **kw): pass\nclass B((x for x in y)): pass\n";
        let expected = r#"Module
  body[0]: ClassDef @1:0-1:40
    name: "A"
    bases[0]: Starred @1:8-1:14
      value: Name @1:9-1:14
        id: "bases"
        ctx: Load
      ctx: Load
    keywords[0]: keyword @1:16-1:27
      arg: "metaclass"
      value: Name @1:26-1:27
        id: "M"
        ctx: Load
    keywords[1]: keyword @1:29-1:33
      arg: None
      value: Name @1:31-1:33
        id: "kw"
        ctx: Load
    body[0]: Pass @1:36-1:40
    decorator_list: []
    type_params: []
  body[1]: ClassDef @2:0-2:29
    name: "B"
    bases[0]: GeneratorExp @2:8-2:22
      elt: Name @2:9-2:10
        id: "x"
        ctx: Load
      generators[0]: comprehension
        target: Name @2:15-2:16
          id: "x"
          ctx: Store
        iter: Name @2:20-2:21
          id: "y"
          ctx: Load
        ifs: []
        is_async: 0
    keywords: []
    body[0]: Pass @2:25-2:29
    decorator_list: []
    type_params: []
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn invalid_targets_arguments_and_parameters() {
        for (source, expected) in [
            ("for (\n a +\n b\n) in c: pass\n", "SyntaxError line=2\n"),
            ("[\n a,\n b for b in c\n]\n", "SyntaxError line=2\n"),
            // `{**a for a in b}` is valid since 3.15 (PEP 798); a list cannot unpack a dict.
            ("[\n **a\n for a in b\n]\n", "SyntaxError line=2\n"),
            ("(\n a.b\n := 1\n)\n", "SyntaxError line=2\n"),
            ("[\n a =\n b\n]\n", "SyntaxError line=2\n"),
            ("def f(\n a=\n): pass\n", "SyntaxError line=2\n"),
            ("(lambda *\n : x)\n", "SyntaxError line=2\n"),
            ("(lambda *,\n **kw: x)\n", "SyntaxError line=2\n"),
            ("(\n x\n if y\n)\n", "SyntaxError line=2\n"),
            ("del (\n a,\n 1\n)\n", "SyntaxError line=3\n"),
            ("f(\n key=1,\n value\n)\n", "SyntaxError line=4\n"),
            (
                "class A(\n x\n for x in y\n): pass\n",
                "SyntaxError line=3\n",
            ),
            ("class A(\n a=1,\n b\n): pass\n", "SyntaxError line=4\n"),
            ("f(\n **kw,\n *xs\n)\n", "SyntaxError line=2\n"),
            ("f(\n x for x in y,\n)\n", "SyntaxError line=2\n"),
            ("def f(\n a=1,\n b\n): pass\n", "SyntaxError line=3\n"),
            ("def f(\n *,\n **kw\n): pass\n", "SyntaxError line=2\n"),
        ] {
            assert_eq!(
                dump(DumpKind::AstPos, source.as_bytes()),
                expected,
                "{source}"
            );
        }
    }
}

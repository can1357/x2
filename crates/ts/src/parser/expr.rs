//! Expressions: a Pratt parser over every `ECMAScript` precedence level, plus
//! literals, functions, arrows, patterns, and the erased `TypeScript` expression
//! forms (`x as T`, `x satisfies T`, `<T>x`, `x!`, `f<T>(…)`).
//!
//! Destructuring assignment uses the cover grammar: `[a, b] = …` first parses
//! as an array literal, which [`expr_to_pattern`] turns into a pattern once the
//! `=` shows up. Arrow functions are recognized by speculatively parsing an arrow
//! head (`<T>(params): R =>`) and rewinding when it is not one.

use core::fmt::Write as _;

use super::types::is_start_of_expression;
use super::{BumpVec, PResult, ParseArena, Parser, node, skip_balanced};
use crate::ast::*;
use crate::token::{Span, TokenKind};
use crate::{CompileError, Mode};

/// `??` (it may not mix with `&&`/`||` without parentheses).
const PREC_NULLISH: u8 = 1;
/// `<`, `>`, `<=`, `>=`, `instanceof`, `in`, and `TypeScript`'s `as`/`satisfies`.
const PREC_RELATIONAL: u8 = 8;
/// `**` (right-associative).
const PREC_POW: u8 = 12;

/// A binary or short-circuiting operator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BinOp {
    Binary(BinaryOp),
    Logical(LogicalOp),
}

/// The modifiers that make a constructor parameter a parameter property.
const PARAM_PROPERTY_MODIFIERS: [&str; 5] = ["public", "private", "protected", "readonly", "override"];

/// An identifier reference, with `undefined` lowered to [`Expr::Undefined`].
pub(super) fn ident_expr(name: &str, span: Span) -> Expr<'_> {
    if name == "undefined" {
        Expr::Undefined(span)
    } else {
        Expr::Ident(name, span)
    }
}

/// Whether `kind` can begin a property name (after `get`, `set`, `async`, `*`).
const fn is_prop_name_start(kind: &TokenKind) -> bool {
    kind.identifier_name().is_some()
        || matches!(
            kind,
            TokenKind::Str(_)
                | TokenKind::Int(_)
                | TokenKind::Float(_)
                | TokenKind::BigInt(_)
                | TokenKind::LBracket
                | TokenKind::PrivateIdent(_)
        )
}

/// The decimal spelling of a `BigInt` literal's digits (radix prefix allowed), the
/// property name a `BigInt` key stands for.
fn bigint_to_decimal(text: &str) -> String {
    let (radix, digits) = match text.get(..2) {
        Some("0x" | "0X") => (16, &text[2..]),
        Some("0o" | "0O") => (8, &text[2..]),
        Some("0b" | "0B") => (2, &text[2..]),
        _ => (10, text),
    };
    const BASE: u64 = 1_000_000_000;
    // Little-endian limbs in base 10^9.
    let mut limbs: Vec<u64> = vec![0];
    for digit in digits.chars().filter_map(|c| c.to_digit(radix)) {
        let mut carry = u64::from(digit);
        for limb in &mut limbs {
            let value = *limb * u64::from(radix) + carry;
            *limb = value % BASE;
            carry = value / BASE;
        }
        while carry > 0 {
            limbs.push(carry % BASE);
            carry /= BASE;
        }
    }
    let mut out = String::new();
    let mut iter = limbs.iter().rev();
    if let Some(first) = iter.next() {
        out.push_str(&first.to_string());
    }
    for limb in iter {
        let _ = write!(out, "{limb:09}");
    }
    out
}

/// Whether `expr` starts exactly at `first`, i.e. is not wrapped in parentheses.
const fn is_bare(expr: &Expr<'_>, first: Span) -> bool {
    expr.span().start == first.start
}

/// Converts an expression parsed with the cover grammar into an assignment
/// pattern (`[a, b.c = 1, ...d]`, `{ a, b: [c] = [], ...e }`).
pub(super) fn expr_to_pattern<'a>(arena: &'a ParseArena, expr: Expr<'a>) -> PResult<Pattern<'a>> {
    match expr {
        Expr::Ident(name, span) => Ok(Pattern::Ident(name, span)),
        Expr::Member {
            optional: false, ..
        } => {
            let span = expr.span();
            Ok(Pattern::Member(node(arena, expr), span))
        }
        Expr::Array(elems, span) => {
            let count = elems.len();
            let mut out = BumpVec::with_capacity_in(count, arena);
            for (index, elem) in elems.iter().copied().enumerate() {
                out.push(match elem {
                    ArrayElem::Hole => None,
                    ArrayElem::Spread(inner) => {
                        if index + 1 != count {
                            return Err(CompileError::at("a rest element must be last", inner.span()));
                        }
                        Some(ArrayPatElem::Rest(node(arena, expr_to_pattern(arena, inner)?)))
                    }
                    ArrayElem::Expr(inner) => {
                        let (pat, default) = target_with_default(arena, inner)?;
                        Some(ArrayPatElem::Elem { pat, default })
                    }
                });
            }
            Ok(Pattern::Array { elems: out.into_bump_slice(), span })
        }
        Expr::Object(props, span) => {
            let count = props.len();
            let mut out = BumpVec::with_capacity_in(count, arena);
            let mut rest = None;
            for (index, prop) in props.iter().copied().enumerate() {
                match prop {
                    ObjectProp::KeyValue { key, value, span } => {
                        let (value, default) = target_with_default(arena, value)?;
                        out.push(ObjectPatProp {
                            key,
                            value,
                            default,
                            span,
                        });
                    }
                    ObjectProp::Spread(inner, span) => {
                        if index + 1 != count {
                            return Err(CompileError::at("a rest element must be last", span));
                        }
                        let target = expr_to_pattern(arena, inner)?;
                        if matches!(target, Pattern::Array { .. } | Pattern::Object { .. }) {
                            return Err(CompileError::at(
                                "an object rest element must be a name or a member expression",
                                span,
                            ));
                        }
                        rest = Some(node(arena, target));
                    }
                    ObjectProp::Method { span, .. } => {
                        return Err(CompileError::at("invalid destructuring assignment target", span));
                    }
                }
            }
            Ok(Pattern::Object {
                props: out.into_bump_slice(),
                rest,
                span,
            })
        }
        Expr::Undefined(span) => Err(CompileError::at("cannot assign to `undefined`", span)),
        other => Err(CompileError::at(
            "invalid destructuring assignment target",
            other.span(),
        )),
    }
}

/// A pattern element `target` or `target = default`.
fn target_with_default<'a>(arena: &'a ParseArena, expr: Expr<'a>) -> PResult<(Pattern<'a>, Option<Expr<'a>>)> {
    match expr {
        Expr::Assign {
            op: AssignOp::Assign,
            left,
            right,
            ..
        } => Ok((assign_target_into_pattern(*left), Some(*right))),
        other => Ok((expr_to_pattern(arena, other)?, None)),
    }
}

const fn assign_target_into_pattern(target: AssignTarget<'_>) -> Pattern<'_> {
    match target {
        AssignTarget::Ident(name, span) => Pattern::Ident(name, span),
        AssignTarget::Member(expr) => {
            let span = expr.span();
            Pattern::Member(expr, span)
        }
        AssignTarget::Pattern(pat) => pat,
    }
}

/// The target of `expr op= …`.
fn to_assign_target<'a>(arena: &'a ParseArena, expr: Expr<'a>, op: AssignOp) -> PResult<AssignTarget<'a>> {
    match expr {
        Expr::Ident(name, span) => Ok(AssignTarget::Ident(name, span)),
        Expr::Member {
            optional: false, ..
        } => Ok(AssignTarget::Member(node(arena, expr))),
        Expr::Object(..) | Expr::Array(..) if op == AssignOp::Assign => {
            expr_to_pattern(arena, expr).map(AssignTarget::Pattern)
        }
        Expr::Undefined(span) => Err(CompileError::at("cannot assign to `undefined`", span)),
        other => Err(CompileError::at("invalid assignment target", other.span())),
    }
}

/// Rejects an operand of `++`/`--` that is not a name or member.
fn check_update_target(expr: &Expr<'_>) -> PResult<()> {
    match expr {
        Expr::Ident(..)
        | Expr::Member {
            optional: false, ..
        } => Ok(()),
        other => Err(CompileError::at(
            "invalid increment/decrement operand",
            other.span(),
        )),
    }
}

impl<'a> Parser<'a> {
    // ── Comma & assignment ──────────────────────────────────────────────────

    /// `Expression`: assignment expressions separated by commas.
    pub(super) fn parse_expression(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        let first = self.parse_assignment()?;
        if !self.at(&TokenKind::Comma) {
            return Ok(first);
        }
        let mut exprs = BumpVec::new_in(self.arena);
        exprs.push(first);
        while self.eat(&TokenKind::Comma) {
            exprs.push(self.parse_assignment()?);
        }
        Ok(Expr::Sequence(exprs.into_bump_slice(), self.finish(start)))
    }

    /// `AssignmentExpression`: arrows, `yield`, assignments, conditionals.
    pub(super) fn parse_assignment(&mut self) -> PResult<Expr<'a>> {
        let allow_return_type = std::mem::replace(&mut self.allow_arrow_return_type, true);
        if self.at(&TokenKind::Yield) && self.in_generator {
            return self.parse_yield();
        }
        // A short primary immediately followed by a delimiter is the entire
        // assignment expression. No operator, arrow or suffix can extend it;
        // the enclosing production still checks which delimiter it accepts.
        if matches!(self.peek_nth(1), TokenKind::Comma | TokenKind::Semi | TokenKind::RParen
            | TokenKind::RBracket | TokenKind::RBrace | TokenKind::Colon | TokenKind::Eof
            | TokenKind::TemplateMiddle(_) | TokenKind::TemplateTail(_))
            && let Some(atom) = self.take_atom()
        {
            return Ok(atom);
        }
        let arrow_head = match self.peek() {
            TokenKind::Lt | TokenKind::LParen | TokenKind::Ident("async") => true,
            token => self.is_binding_ident(token) && matches!(self.peek_nth(1), TokenKind::Arrow),
        };
        if arrow_head && let Some(arrow) = self.try_parse_arrow(allow_return_type)? {
            return Ok(arrow);
        }
        let start = self.span();
        let cover_len = self.cover_init.len();
        let lhs = self.parse_conditional()?;
        if let Some((op, len)) = self.assign_op() {
            let is_pattern = matches!(lhs, Expr::Object(..) | Expr::Array(..));
            let left = to_assign_target(self.arena, lhs, op)?;
            if is_pattern {
                self.cover_init.truncate(cover_len);
            }
            self.check_cover_init(cover_len)?;
            self.advance_by(len);
            let right = self.parse_assignment()?;
            return Ok(Expr::Assign {
                op,
                left: node(self.arena, left),
                right: node(self.arena, right),
                span: self.finish(start),
            });
        }
        if !matches!(lhs, Expr::Object(..) | Expr::Array(..)) {
            self.check_cover_init(cover_len)?;
        }
        Ok(lhs)
    }

    /// Rejects a `{ a = 1 }` shorthand recorded since `len` that no pattern used.
    pub(super) fn check_cover_init(&self, len: usize) -> PResult<()> {
        match self.cover_init.get(len) {
            Some(&span) => Err(CompileError::at(
                "shorthand property initializers are only valid in destructuring patterns",
                span,
            )),
            None => Ok(()),
        }
    }

    /// The assignment operator at the current token and how many tokens it spans.
    fn assign_op(&self) -> Option<(AssignOp, usize)> {
        let op = match self.peek() {
            TokenKind::Eq => AssignOp::Assign,
            TokenKind::PlusEq => AssignOp::Add,
            TokenKind::MinusEq => AssignOp::Sub,
            TokenKind::StarEq => AssignOp::Mul,
            TokenKind::SlashEq => AssignOp::Div,
            TokenKind::PercentEq => AssignOp::Mod,
            TokenKind::StarStarEq => AssignOp::Pow,
            TokenKind::ShlEq => AssignOp::Shl,
            TokenKind::AmpEq => AssignOp::BitAnd,
            TokenKind::PipeEq => AssignOp::BitOr,
            TokenKind::CaretEq => AssignOp::BitXor,
            TokenKind::AmpAmpEq => AssignOp::And,
            TokenKind::PipePipeEq => AssignOp::Or,
            TokenKind::QuestionQuestionEq => AssignOp::Nullish,
            TokenKind::Gt => {
                return match self.glue_greater()? {
                    (TokenKind::ShrEq, len) => Some((AssignOp::Shr, len)),
                    (TokenKind::UShrEq, len) => Some((AssignOp::UShr, len)),
                    _ => None,
                };
            }
            _ => return None,
        };
        Some((op, 1))
    }

    fn parse_yield(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        self.advance();
        let delegate = !self.newline_before() && self.eat(&TokenKind::Star);
        let arg = if delegate || (!self.newline_before() && is_start_of_expression(self.peek())) {
            Some(node(self.arena, self.parse_assignment()?))
        } else {
            None
        };
        Ok(Expr::Yield {
            arg,
            delegate,
            span: self.finish(start),
        })
    }

    // ── Arrow functions ─────────────────────────────────────────────────────

    /// Parses an arrow function if one starts here; otherwise consumes nothing.
    fn try_parse_arrow(&mut self, allow_return_type: bool) -> PResult<Option<Expr<'a>>> {
        let start = self.span();
        // Inspect the optional `async` prefix without advancing. Almost every
        // assignment is *not* an arrow; it needs neither a checkpoint nor a rewind.
        let is_async = self.at_ident("async") && !self.nth_newline(1) && {
            let next = self.peek_nth(1);
            matches!(next, TokenKind::LParen | TokenKind::Lt)
                || (self.is_binding_ident(next) && matches!(self.peek_nth(2), TokenKind::Arrow)
                    && !self.nth_newline(2))
        };
        let prefix = usize::from(is_async);
        let head = self.peek_nth(prefix);
        // `x => …`
        if self.is_binding_ident(head)
            && matches!(self.peek_nth(prefix + 1), TokenKind::Arrow)
            && !self.nth_newline(prefix + 1)
        {
            self.advance_by(prefix);
            let (name, span) = self.binding_ident()?;
            self.advance();
            let param = Param {
                pat: Pattern::Ident(name, span),
                default: None,
                is_rest: false,
                prop_assign: None,
                type_hint: TypeHint::Unknown,
                span,
            };
            let body = self.parse_arrow_body(is_async)?;
            return Ok(Some(Expr::Arrow {
                params: self.arena.alloc_slice_copy(&[param]),
                body,
                is_async,
                span: self.finish(start),
            }));
        }
        let may_be_arrow = match head {
            TokenKind::LParen => skip_balanced(self.tokens, self.pos + prefix).is_some_and(|end| {
                matches!(self.tokens[end].kind, TokenKind::Arrow | TokenKind::Colon)
            }),
            TokenKind::Lt => true,
            _ => false,
        };
        if !may_be_arrow {
            return Ok(None);
        }
        let checkpoint = self.checkpoint();
        self.advance_by(prefix);
        // A `<` that failed to lex as JSX is reported as such, not tried as an arrow.
        if self.at(&TokenKind::Lt) && self.jsx_failure_here().is_some() {
            self.rewind(checkpoint);
            return Ok(None);
        }
        let context = self.function_context(is_async, false);
        let Ok((params, has_return_type)) = self.with_context(context, Self::parse_arrow_head)
        else {
            self.rewind(checkpoint);
            return Ok(None);
        };
        self.advance();
        let body = if has_return_type && !allow_return_type {
            // In `c ? (a): T => b : d` the arrow must be followed by `:`; otherwise
            // `c ? (a) : T => b` is a conditional whose alternate is an arrow.
            match self.parse_arrow_body(is_async) {
                Ok(body) if self.at(&TokenKind::Colon) => body,
                _ => {
                    self.rewind(checkpoint);
                    return Ok(None);
                }
            }
        } else {
            self.parse_arrow_body(is_async)?
        };
        Ok(Some(Expr::Arrow {
            params,
            body,
            is_async,
            span: self.finish(start),
        }))
    }

    /// `<T>(params): R` up to (not including) `=>`; returns the parameters and
    /// whether a return type was present.
    fn parse_arrow_head(&mut self) -> PResult<(&'a [Param<'a>], bool)> {
        if self.at(&TokenKind::Lt) {
            self.skip_type_params()?;
        }
        let params = self.parse_params(false)?;
        let has_return_type = self.eat(&TokenKind::Colon);
        if has_return_type {
            self.skip_return_type()?;
        }
        if !self.at(&TokenKind::Arrow) || self.newline_before() {
            return Err(self.error_here("expected `=>`"));
        }
        Ok((params, has_return_type))
    }

    fn parse_arrow_body(&mut self, is_async: bool) -> PResult<ArrowBody<'a>> {
        let mut context = self.function_context(is_async, false);
        if self.at(&TokenKind::LBrace) {
            self.with_context(context, |p| p.parse_block_body().map(ArrowBody::Block))
        } else {
            context.no_in = self.no_in;
            self.with_context(context, |p| {
                p.parse_assignment()
                    .map(|body| ArrowBody::Expr(node(self.arena, body)))
            })
        }
    }

    // ── Operators ───────────────────────────────────────────────────────────

    fn parse_conditional(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        let test = self.parse_binary(0)?;
        if !self.at(&TokenKind::Question) {
            return Ok(test);
        }
        self.advance();
        let consequent = self.with_in(true, |p| {
            p.allow_arrow_return_type = false;
            p.parse_assignment()
        })?;
        self.expect(&TokenKind::Colon)?;
        let alternate = self.parse_assignment()?;
        Ok(Expr::Conditional {
            test: node(self.arena, test),
            consequent: node(self.arena, consequent),
            alternate: node(self.arena, alternate),
            span: self.finish(start),
        })
    }

    /// The binary operator at the current token: operator, precedence, and the
    /// number of tokens it spans.
    fn binary_op(&self) -> Option<(BinOp, u8, usize)> {
        let (op, prec) = match self.peek() {
            TokenKind::QuestionQuestion => (BinOp::Logical(LogicalOp::Nullish), PREC_NULLISH),
            TokenKind::PipePipe => (BinOp::Logical(LogicalOp::Or), 2),
            TokenKind::AmpAmp => (BinOp::Logical(LogicalOp::And), 3),
            TokenKind::Pipe => (BinOp::Binary(BinaryOp::BitOr), 4),
            TokenKind::Caret => (BinOp::Binary(BinaryOp::BitXor), 5),
            TokenKind::Amp => (BinOp::Binary(BinaryOp::BitAnd), 6),
            TokenKind::EqEq => (BinOp::Binary(BinaryOp::Aeq), 7),
            TokenKind::NotEq => (BinOp::Binary(BinaryOp::Ane), 7),
            TokenKind::EqEqEq => (BinOp::Binary(BinaryOp::Seq), 7),
            TokenKind::NotEqEq => (BinOp::Binary(BinaryOp::Sne), 7),
            TokenKind::Lt => (BinOp::Binary(BinaryOp::Lt), PREC_RELATIONAL),
            TokenKind::LtEq => (BinOp::Binary(BinaryOp::Le), PREC_RELATIONAL),
            TokenKind::Instanceof => (BinOp::Binary(BinaryOp::Instanceof), PREC_RELATIONAL),
            TokenKind::In => (BinOp::Binary(BinaryOp::In), PREC_RELATIONAL),
            TokenKind::Shl => (BinOp::Binary(BinaryOp::Shl), 9),
            TokenKind::Plus => (BinOp::Binary(BinaryOp::Add), 10),
            TokenKind::Minus => (BinOp::Binary(BinaryOp::Sub), 10),
            TokenKind::Star => (BinOp::Binary(BinaryOp::Mul), 11),
            TokenKind::Slash => (BinOp::Binary(BinaryOp::Div), 11),
            TokenKind::Percent => (BinOp::Binary(BinaryOp::Mod), 11),
            TokenKind::StarStar => (BinOp::Binary(BinaryOp::Pow), PREC_POW),
            TokenKind::Gt => {
                let (kind, len) = self.glue_greater()?;
                let (op, prec) = match kind {
                    TokenKind::Gt => (BinaryOp::Gt, PREC_RELATIONAL),
                    TokenKind::GtEq => (BinaryOp::Ge, PREC_RELATIONAL),
                    TokenKind::Shr => (BinaryOp::Shr, 9),
                    TokenKind::UShr => (BinaryOp::UShr, 9),
                    _ => return None,
                };
                return Some((BinOp::Binary(op), prec, len));
            }
            _ => return None,
        };
        Some((op, prec, 1))
    }

    /// Binary operators binding at least as tightly as `min_prec`.
    fn parse_binary(&mut self, min_prec: u8) -> PResult<Expr<'a>> {
        let start = self.span();
        let mut left = if let Some(atom) = self.take_atom() {
            let expr = match self.peek() {
                TokenKind::Dot | TokenKind::LBracket | TokenKind::QuestionDot | TokenKind::LParen
                | TokenKind::TemplateHead(_) | TokenKind::TemplateNoSub(_) | TokenKind::Bang | TokenKind::Lt => {
                    self.parse_call_tail(atom, start, true)?
                }
                _ => atom,
            };
            self.postfix_update(expr, start)?
        } else if matches!(self.peek(), TokenKind::PrivateIdent(_))
            && self.peek_nth(1) == &TokenKind::In
            && min_prec <= PREC_RELATIONAL
            && !self.no_in
        {
            self.parse_private_in()?
        } else {
            self.parse_unary()?
        };
        loop {
            if (self.at_ident("as") || self.at_ident("satisfies"))
                && !self.newline_before()
                && PREC_RELATIONAL >= min_prec
            {
                self.typescript_only("type assertions")?;
                let is_as = self.at_ident("as");
                self.advance();
                if is_as && self.at(&TokenKind::Const) {
                    self.advance();
                } else {
                    self.skip_type()?;
                }
                continue;
            }
            let Some((op, prec, len)) = self.binary_op() else {
                break;
            };
            if prec < min_prec || (self.no_in && op == BinOp::Binary(BinaryOp::In)) {
                break;
            }
            let is_pow = op == BinOp::Binary(BinaryOp::Pow);
            if is_pow
                && matches!(left, Expr::Unary { .. } | Expr::Await(..))
                && is_bare(&left, start)
            {
                return Err(CompileError::at(
                    "a unary operator before `**` must be parenthesized",
                    left.span(),
                ));
            }
            self.advance_by(len);
            let right_start = self.span();
            let right = self.parse_binary(if is_pow { prec } else { prec + 1 })?;
            let span = self.finish(start);
            left = match op {
                BinOp::Binary(op) => Expr::Binary {
                    op,
                    left: node(self.arena, left),
                    right: node(self.arena, right),
                    span,
                },
                BinOp::Logical(op) => {
                    let mixes = |expr: &Expr, first: Span| {
                        matches!(
                            expr,
                            Expr::Logical {
                                op: LogicalOp::And | LogicalOp::Or,
                                ..
                            }
                        ) && is_bare(expr, first)
                    };
                    if op == LogicalOp::Nullish && (mixes(&left, start) || mixes(&right, right_start)) {
                        return Err(CompileError::at(
                            "`??` cannot be mixed with `&&` or `||` without parentheses",
                            span,
                        ));
                    }
                    Expr::Logical {
                        op,
                        left: node(self.arena, left),
                        right: node(self.arena, right),
                        span,
                    }
                }
            };
        }
        Ok(left)
    }

    /// `#x in obj`.
    fn parse_private_in(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        let TokenKind::PrivateIdent(name) = self.peek() else {
            return Err(self.unexpected());
        };
        let name = *name;
        if !self.in_class {
            return Err(self.error_here("private names are only valid inside a class body"));
        }
        self.advance_by(2);
        let right = self.parse_binary(PREC_RELATIONAL + 1)?;
        Ok(Expr::PrivateIn {
            name,
            right: node(self.arena, right),
            span: self.finish(start),
        })
    }

    fn parse_unary(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        let op = match self.peek() {
            TokenKind::Plus => Some(UnaryOp::Plus),
            TokenKind::Minus => Some(UnaryOp::Minus),
            TokenKind::Tilde => Some(UnaryOp::BitNot),
            TokenKind::Bang => Some(UnaryOp::Not),
            TokenKind::Typeof => Some(UnaryOp::Typeof),
            TokenKind::Void => Some(UnaryOp::Void),
            TokenKind::Delete => Some(UnaryOp::Delete),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            let arg = self.parse_unary()?;
            if op == UnaryOp::Delete {
                let target = match &arg {
                    Expr::OptionalChain(inner, _) => &**inner,
                    other => other,
                };
                match target {
                    Expr::Ident(..) => {
                        return Err(CompileError::at(
                            "deleting an unqualified identifier is not allowed in strict mode",
                            arg.span(),
                        ));
                    }
                    Expr::Member {
                        prop: MemberProp::Private(_),
                        ..
                    } => {
                        return Err(CompileError::at("private fields cannot be deleted", arg.span()));
                    }
                    _ => {}
                }
            }
            return Ok(Expr::Unary {
                op,
                arg: node(self.arena, arg),
                span: self.finish(start),
            });
        }
        match self.peek() {
            TokenKind::PlusPlus | TokenKind::MinusMinus => {
                let op = if self.at(&TokenKind::PlusPlus) {
                    UpdateOp::Inc
                } else {
                    UpdateOp::Dec
                };
                self.advance();
                let arg = self.parse_unary()?;
                check_update_target(&arg)?;
                Ok(Expr::Update {
                    op,
                    prefix: true,
                    arg: node(self.arena, arg),
                    span: self.finish(start),
                })
            }
            TokenKind::Await if self.in_async => {
                self.advance();
                let arg = self.parse_unary()?;
                Ok(Expr::Await(node(self.arena, arg), self.finish(start)))
            }
            TokenKind::Lt => {
                // A JSX file has no type assertions: this `<` failed to lex as JSX.
                if let Some(error) = self.jsx_failure_here() {
                    return Err(error);
                }
                if self.jsx_enabled {
                    return Err(self.unexpected());
                }
                // `<T>expr`: a type assertion, erased.
                self.typescript_only("type assertions")?;
                self.advance();
                if !self.eat(&TokenKind::Const) {
                    self.skip_type()?;
                }
                self.expect(&TokenKind::Gt)?;
                self.parse_unary()
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        let expr = self.parse_lhs()?;
        self.postfix_update(expr, start)
    }

    fn postfix_update(&mut self, expr: Expr<'a>, start: Span) -> PResult<Expr<'a>> {
        let op = match self.peek() {
            TokenKind::PlusPlus => UpdateOp::Inc,
            TokenKind::MinusMinus => UpdateOp::Dec,
            _ => return Ok(expr),
        };
        if self.newline_before() {
            return Ok(expr);
        }
        check_update_target(&expr)?;
        self.advance();
        Ok(Expr::Update {
            op,
            prefix: false,
            arg: node(self.arena, expr),
            span: self.finish(start),
        })
    }

    // ── Calls & members ─────────────────────────────────────────────────────

    /// `LeftHandSideExpression`: `new`, calls, member accesses, optional chains,
    /// tagged templates, non-null assertions, and erased type arguments.
    pub(super) fn parse_lhs(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        let base = if self.at(&TokenKind::New) {
            self.parse_new()?
        } else {
            self.parse_primary()?
        };
        self.parse_call_tail(base, start, true)
    }

    /// The member/call suffixes after `expr`; `allow_call` is false for the callee
    /// of `new`, which stops before its argument list.
    fn parse_call_tail(&mut self, mut expr: Expr<'a>, start: Span, allow_call: bool) -> PResult<Expr<'a>> {
        let mut in_chain = false;
        // The property name of a `.name` callee: a call through it is reported at the name,
        // as V8 and JSC place a method call in a stack trace.
        let mut divot: Option<Span> = None;
        loop {
            let pending = divot.take();
            match self.peek() {
                TokenKind::Dot => {
                    self.advance();
                    divot = Some(self.span());
                    let prop = self.parse_member_prop()?;
                    expr = Expr::Member {
                        object: node(self.arena, expr),
                        prop,
                        optional: false,
                        span: self.finish(start),
                    };
                }
                TokenKind::QuestionDot => {
                    if !allow_call {
                        return Err(self.error_here("an optional chain cannot be the callee of `new`"));
                    }
                    self.advance();
                    in_chain = true;
                    if self.at(&TokenKind::Lt) && !self.try_skip_type_args_in_expr() {
                        return Err(self.unexpected());
                    }
                    expr = match self.peek() {
                        TokenKind::LParen => {
                            let args = self.parse_arguments()?;
                            Expr::Call {
                                callee: node(self.arena, expr),
                                args,
                                optional: true,
                                span: call_span(self.finish(start), pending),
                            }
                        }
                        TokenKind::LBracket => {
                            self.advance();
                            let key = self.with_in(true, Self::parse_expression)?;
                            self.expect(&TokenKind::RBracket)?;
                            Expr::Member {
                                object: node(self.arena, expr),
                                prop: MemberProp::Computed(node(self.arena, key)),
                                optional: true,
                                span: self.finish(start),
                            }
                        }
                        TokenKind::TemplateNoSub(_) | TokenKind::TemplateHead(_) => {
                            return Err(self.error_here("a tagged template cannot be used in an optional chain"));
                        }
                        _ => {
                            divot = Some(self.span());
                            let prop = self.parse_member_prop()?;
                            Expr::Member {
                                object: node(self.arena, expr),
                                prop,
                                optional: true,
                                span: self.finish(start),
                            }
                        }
                    };
                }
                TokenKind::LBracket => {
                    self.advance();
                    let key = self.with_in(true, Self::parse_expression)?;
                    self.expect(&TokenKind::RBracket)?;
                    expr = Expr::Member {
                        object: node(self.arena, expr),
                        prop: MemberProp::Computed(node(self.arena, key)),
                        optional: false,
                        span: self.finish(start),
                    };
                }
                TokenKind::LParen if allow_call => {
                    let args = self.parse_arguments()?;
                    expr = Expr::Call {
                        callee: node(self.arena, expr),
                        args,
                        optional: false,
                        span: call_span(self.finish(start), pending),
                    };
                }
                TokenKind::TemplateNoSub(_) | TokenKind::TemplateHead(_) => {
                    if in_chain {
                        return Err(self.error_here("a tagged template cannot be used in an optional chain"));
                    }
                    expr = self.parse_template(Some(node(self.arena, expr)), start)?;
                }
                // `x!`: a non-null assertion, erased.
                TokenKind::Bang if !self.newline_before() => {
                    self.typescript_only("non-null assertions")?;
                    self.advance();
                    divot = pending;
                }
                TokenKind::Lt => {
                    if !self.try_skip_type_args_in_expr() {
                        break;
                    }
                    divot = pending;
                }
                _ => break,
            }
        }
        if in_chain {
            expr = Expr::OptionalChain(node(self.arena, expr), self.finish(start));
        }
        Ok(expr)
    }

    /// The name after `.` or `?.`.
    fn parse_member_prop(&mut self) -> PResult<MemberProp<'a>> {
        if let TokenKind::PrivateIdent(name) = self.peek() {
            let name = *name;
            if !self.in_class {
                return Err(self.error_here("private names are only valid inside a class body"));
            }
            self.advance();
            return Ok(MemberProp::Private(name));
        }
        let (name, _) = self.identifier_name()?;
        Ok(MemberProp::Ident(name))
    }

    /// `(a, ...b)`.
    pub(super) fn parse_arguments(&mut self) -> PResult<&'a [CallArg<'a>]> {
        self.expect(&TokenKind::LParen)?;
        self.with_in(true, |p| {
            let mut args = BumpVec::new_in(p.arena);
            while !p.at(&TokenKind::RParen) {
                if p.eat(&TokenKind::Ellipsis) {
                    args.push(CallArg::Spread(p.parse_assignment()?));
                } else {
                    args.push(CallArg::Expr(p.parse_assignment()?));
                }
                if !p.at(&TokenKind::RParen) {
                    p.expect(&TokenKind::Comma)?;
                }
            }
            p.advance();
            Ok(args.into_bump_slice())
        })
    }

    /// `new C(args)`, `new C`, `new.target`.
    fn parse_new(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        self.advance();
        if self.eat(&TokenKind::Dot) {
            self.expect_ident("target")?;
            return Ok(Expr::NewTarget(self.finish(start)));
        }
        let callee_start = self.span();
        let callee = match self.peek() {
            TokenKind::New => self.parse_new()?,
            TokenKind::Import => return Err(self.error_here("`import` cannot be used with `new`")),
            _ => self.parse_primary()?,
        };
        let callee = self.parse_call_tail(callee, callee_start, false)?;
        let args = if self.at(&TokenKind::LParen) {
            self.parse_arguments()?
        } else {
            &[]
        };
        Ok(Expr::New {
            callee: node(self.arena, callee),
            args,
            span: call_span(self.finish(start), Some(callee_start)),
        })
    }

    // ── Primary expressions ─────────────────────────────────────────────────

    /// A complete one-token primary, leaving the cursor unchanged on a miss.
    fn take_atom(&mut self) -> Option<Expr<'a>> {
        let span = self.span();
        let expr = match self.peek() {
            TokenKind::Int(value) => Expr::Int(*value, span),
            TokenKind::Float(value) => Expr::Float(*value, span),
            TokenKind::BigInt(digits) => Expr::BigInt(digits, span),
            TokenKind::Str(value) => Expr::Str(*value, span),
            TokenKind::Regex(regex) => Expr::Regex {
                pattern: regex.pattern,
                flags: regex.flags,
                span,
            },
            TokenKind::True => Expr::Bool(true, span),
            TokenKind::False => Expr::Bool(false, span),
            TokenKind::Null => Expr::Null(span),
            TokenKind::This => Expr::This(span),
            TokenKind::Ident(name) => {
                if *name == "async" && matches!(self.peek_nth(1), TokenKind::Function) && !self.nth_newline(1) {
                    return None;
                }
                let expr = ident_expr(name, span);
                self.note_value_ref(self.pos);
                expr
            }
            TokenKind::Await if !self.in_async && self.mode == Mode::Script => Expr::Ident("await", span),
            _ => return None,
        };
        if matches!(expr, Expr::Bool(..)) { self.minify_mark(self.pos, super::minify::BOOL); }
        self.advance();
        Some(expr)
    }

    fn parse_primary(&mut self) -> PResult<Expr<'a>> {
        if let Some(atom) = self.take_atom() {
            return Ok(atom);
        }
        let span = self.span();
        match self.peek() {
            TokenKind::TemplateNoSub(_) | TokenKind::TemplateHead(_) => self.parse_template(None, span),
            TokenKind::Super => {
                self.advance();
                if !matches!(self.peek(), TokenKind::Dot | TokenKind::LBracket | TokenKind::LParen) {
                    return Err(CompileError::at(
                        "`super` must be followed by an argument list or a member access",
                        span,
                    ));
                }
                Ok(Expr::Super(span))
            }
            TokenKind::Ident("async") | TokenKind::Function => self.parse_function_expr(),
            TokenKind::Await => Err(self.error_here(
                "`await` is only valid in async functions and at the top level of modules",
            )),
            TokenKind::Yield => Err(self.error_here("`yield` is only valid in generator functions")),
            TokenKind::Class => self.parse_class_expr(),
            TokenKind::LBracket => self.parse_array_literal(),
            TokenKind::LBrace => self.parse_object_literal(),
            TokenKind::LParen => {
                self.advance();
                let expr = self.with_in(true, Self::parse_expression)?;
                self.expect(&TokenKind::RParen)?;
                Ok(expr)
            }
            TokenKind::Import => self.parse_import_expr(),
            TokenKind::JsxTagStart => self.parse_jsx_element(),
            TokenKind::PrivateIdent(_) => Err(self.error_here(
                "a private name is only valid in a member access or `#x in obj`",
            )),
            TokenKind::At => Err(self.error_here("decorators are not supported")),
            _ => Err(self.unexpected()),
        }
    }

    /// `import(specifier)` or `import.meta`.
    fn parse_import_expr(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        self.advance();
        if self.eat(&TokenKind::Dot) {
            self.expect_ident("meta")?;
            if self.mode != Mode::Module {
                return Err(CompileError::at("`import.meta` is only valid in modules", start));
            }
            return Ok(Expr::ImportMeta(self.finish(start)));
        }
        self.expect(&TokenKind::LParen)?;
        let specifier = self.with_in(true, Self::parse_assignment)?;
        let mut options = None;
        if self.eat(&TokenKind::Comma) && !self.at(&TokenKind::RParen) {
            options = Some(node(self.arena, self.with_in(true, Self::parse_assignment)?));
            self.eat(&TokenKind::Comma);
        }
        self.expect(&TokenKind::RParen)?;
        Ok(Expr::ImportCall(node(self.arena, specifier), options, self.finish(start)))
    }

    /// A template literal starting at the current token, optionally tagged.
    fn parse_template(&mut self, tag: Option<&'a Expr<'a>>, start: Span) -> PResult<Expr<'a>> {
        let mut quasis = BumpVec::new_in(self.arena);
        let mut exprs = BumpVec::new_in(self.arena);
        match self.peek() {
            TokenKind::TemplateNoSub(chunk) => {
                quasis.push(**chunk);
                self.advance();
            }
            TokenKind::TemplateHead(chunk) => {
                quasis.push(**chunk);
                self.advance();
                loop {
                    exprs.push(self.with_in(true, Self::parse_expression)?);
                    match self.peek() {
                        TokenKind::TemplateMiddle(chunk) => {
                            quasis.push(**chunk);
                            self.advance();
                        }
                        TokenKind::TemplateTail(chunk) => {
                            quasis.push(**chunk);
                            self.advance();
                            break;
                        }
                        _ => {
                            return Err(self.error_here(format!(
                                "expected `}}` to close the template substitution, found {}",
                                self.peek()
                            )));
                        }
                    }
                }
            }
            _ => return Err(self.unexpected()),
        }
        if tag.is_none() && quasis.iter().any(|chunk| chunk.cooked.is_none()) {
            return Err(CompileError::at(
                "invalid escape sequence in an untagged template literal",
                start,
            ));
        }
        Ok(Expr::Template {
            quasis: quasis.into_bump_slice(),
            exprs: exprs.into_bump_slice(),
            tag,
            span: self.finish(start),
        })
    }

    fn parse_array_literal(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        self.advance();
        let elems = self.with_in(true, |p| {
            let mut elems = BumpVec::new_in(p.arena);
            while !p.at(&TokenKind::RBracket) {
                if p.eat(&TokenKind::Comma) {
                    elems.push(ArrayElem::Hole);
                    continue;
                }
                if p.eat(&TokenKind::Ellipsis) {
                    elems.push(ArrayElem::Spread(p.parse_assignment()?));
                } else {
                    elems.push(ArrayElem::Expr(p.parse_assignment()?));
                }
                if !p.at(&TokenKind::RBracket) {
                    p.expect(&TokenKind::Comma)?;
                }
            }
            p.advance();
            Ok(elems.into_bump_slice())
        })?;
        Ok(Expr::Array(elems, self.finish(start)))
    }

    fn parse_object_literal(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        self.advance();
        let props = self.with_in(true, |p| {
            let mut props = BumpVec::new_in(p.arena);
            while !p.at(&TokenKind::RBrace) {
                props.push(p.parse_object_prop()?);
                if !p.at(&TokenKind::RBrace) {
                    p.expect(&TokenKind::Comma)?;
                }
            }
            p.advance();
            Ok(props.into_bump_slice())
        })?;
        Ok(Expr::Object(props, self.finish(start)))
    }

    pub(super) fn parse_object_prop(&mut self) -> PResult<ObjectProp<'a>> {
        let start = self.span();
        if self.eat(&TokenKind::Ellipsis) {
            let value = self.parse_assignment()?;
            return Ok(ObjectProp::Spread(value, self.finish(start)));
        }
        let mut is_async = false;
        let mut kind = MethodKind::Method;
        if self.at_ident("async")
            && !self.nth_newline(1)
            && (is_prop_name_start(self.peek_nth(1)) || self.peek_nth(1) == &TokenKind::Star)
        {
            self.advance();
            is_async = true;
        }
        let is_generator = self.eat(&TokenKind::Star);
        if !is_async
            && !is_generator
            && (self.at_ident("get") || self.at_ident("set"))
            && is_prop_name_start(self.peek_nth(1))
        {
            kind = if self.at_ident("get") {
                MethodKind::Get
            } else {
                MethodKind::Set
            };
            self.advance();
        }
        let key_span = self.span();
        let key_index = self.pos;
        let shorthand = match self.peek() {
            TokenKind::Ident(name) => Some(*name),
            _ => None,
        };
        let key = self.parse_prop_key()?;
        if matches!(key, PropKey::Private(_)) {
            return Err(CompileError::at(
                "private names are not allowed in object literals",
                key_span,
            ));
        }
        if matches!(self.peek(), TokenKind::LParen | TokenKind::Lt) {
            let Some((params, body)) = self.parse_method(is_async, is_generator, kind, false)? else {
                return Err(self.error_here(format!("expected `{{`, found {}", self.peek())));
            };
            return Ok(ObjectProp::Method {
                key,
                kind,
                is_async,
                is_generator,
                params,
                body,
                span: self.finish(start),
            });
        }
        if is_async || is_generator || kind != MethodKind::Method {
            return Err(self.error_here(format!("expected `(`, found {}", self.peek())));
        }
        if self.eat(&TokenKind::Colon) {
            let value = self.parse_assignment()?;
            return Ok(ObjectProp::KeyValue {
                key,
                value,
                span: self.finish(start),
            });
        }
        let Some(name) = shorthand else {
            return Err(self.error_here(format!("expected `:`, found {}", self.peek())));
        };
        self.note_value_ref(key_index);
        self.minify_mark(key_index, super::minify::SHORTHAND);
        let value = if self.eat(&TokenKind::Eq) {
            // `{ a = 1 }`: only valid once the literal becomes a pattern.
            let default = self.parse_assignment()?;
            self.cover_init.push(key_span);
            Expr::Assign {
                op: AssignOp::Assign,
                left: node(self.arena, AssignTarget::Ident(name, key_span)),
                right: node(self.arena, default),
                span: self.finish(key_span),
            }
        } else {
            ident_expr(name, key_span)
        };
        Ok(ObjectProp::KeyValue {
            key,
            value,
            span: self.finish(start),
        })
    }

    /// A property name: identifier name, string, number, `[computed]`, or `#private`
    /// (which callers outside classes reject).
    pub(super) fn parse_prop_key(&mut self) -> PResult<PropKey<'a>> {
        let key = match self.peek() {
            TokenKind::Str(_) => return self.string_name().map(|(name, _)| PropKey::Str(name)),
            TokenKind::Int(value) => PropKey::Num(*value as f64),
            TokenKind::Float(value) => PropKey::Num(*value),
            TokenKind::BigInt(digits) => PropKey::Str(self.arena.alloc_str(&bigint_to_decimal(digits))),
            TokenKind::LBracket => {
                self.advance();
                let key = self.with_in(true, Self::parse_assignment)?;
                self.expect(&TokenKind::RBracket)?;
                return Ok(PropKey::Computed(node(self.arena, key)));
            }
            TokenKind::PrivateIdent(name) => {
                if !self.in_class {
                    return Err(self.error_here("private names are only valid inside a class body"));
                }
                PropKey::Private(name)
            }
            kind => match kind.identifier_name() {
                Some(name) => PropKey::Ident(name),
                None => {
                    return Err(self.error_here(format!("expected property name, found {kind}")));
                }
            },
        };
        self.advance();
        Ok(key)
    }

    // ── Functions ───────────────────────────────────────────────────────────

    pub(super) fn parse_function_expr(&mut self) -> PResult<Expr<'a>> {
        let start = self.span();
        let is_async = self.eat_ident("async");
        self.expect(&TokenKind::Function)?;
        let is_generator = self.eat(&TokenKind::Star);
        let name = if self.at(&TokenKind::LParen) || self.at(&TokenKind::Lt) {
            None
        } else {
            Some(self.binding_ident()?.0)
        };
        let Some((params, body)) = self.parse_function_rest(is_async, is_generator)? else {
            return Err(self.error_here(format!("expected `{{`, found {}", self.peek())));
        };
        Ok(Expr::FuncExpr(node(self.arena, FuncExpr {
            name,
            params,
            body,
            is_async,
            is_generator,
            span: self.finish(start),
        })))
    }

    /// `<T>(params): R { body }` of a function; `None` when the body is missing
    /// (an overload signature or ambient declaration).
    pub(super) fn parse_function_rest(
        &mut self,
        is_async: bool,
        is_generator: bool,
    ) -> PResult<Option<(&'a [Param<'a>], &'a [Stmt<'a>])>> {
        self.parse_method(is_async, is_generator, MethodKind::Method, false)
    }

    /// `<T>(params): R { body }` of a method, getter, setter or function; `None`
    /// when the body is missing. `param_properties` allows `public x` parameters.
    pub(super) fn parse_method(
        &mut self,
        is_async: bool,
        is_generator: bool,
        kind: MethodKind,
        param_properties: bool,
    ) -> PResult<Option<(&'a [Param<'a>], &'a [Stmt<'a>])>> {
        let start = self.span();
        let context = self.function_context(is_async, is_generator);
        let (params, body) = self.with_context(context, |p| {
            if p.at(&TokenKind::Lt) {
                p.skip_type_params()?;
            }
            let params = p.parse_params(param_properties)?;
            if p.eat(&TokenKind::Colon) {
                p.skip_return_type()?;
            }
            let body = if p.at(&TokenKind::LBrace) {
                Some(p.parse_block_body()?)
            } else {
                p.typescript_only("signatures without a body")?;
                None
            };
            Ok((params, body))
        })?;
        match kind {
            MethodKind::Get if !params.is_empty() => {
                return Err(CompileError::at("a getter must not have parameters", start));
            }
            MethodKind::Set if params.len() != 1 || params[0].is_rest => {
                return Err(CompileError::at("a setter must have exactly one parameter", start));
            }
            _ => {}
        }
        Ok(body.map(|body| (params, body)))
    }

    /// `(a: T, b = 1, ...c)`; a leading `this: T` parameter is erased.
    pub(super) fn parse_params(&mut self, param_properties: bool) -> PResult<&'a [Param<'a>]> {
        self.expect(&TokenKind::LParen)?;
        self.with_in(true, |p| {
            let mut params = BumpVec::new_in(p.arena);
            let mut first = true;
            while !p.at(&TokenKind::RParen) {
                if first
                    && p.is_typescript()
                    && p.at(&TokenKind::This)
                    && matches!(
                        p.peek_nth(1),
                        TokenKind::Colon | TokenKind::Comma | TokenKind::RParen
                    )
                {
                    p.advance();
                    if p.at(&TokenKind::Colon) {
                        p.parse_type_annotation()?;
                    }
                    if !p.at(&TokenKind::RParen) {
                        p.expect(&TokenKind::Comma)?;
                    }
                    first = false;
                    continue;
                }
                first = false;
                let param = p.parse_param(param_properties)?;
                let is_rest = param.is_rest;
                params.push(param);
                if p.at(&TokenKind::RParen) {
                    break;
                }
                if is_rest {
                    return Err(p.error_here("a rest parameter must be last"));
                }
                p.expect(&TokenKind::Comma)?;
            }
            p.advance();
            Ok(params.into_bump_slice())
        })
    }

    fn parse_param(&mut self, param_properties: bool) -> PResult<Param<'a>> {
        let start = self.span();
        if self.at(&TokenKind::At) {
            return Err(self.error_here("decorators are not supported"));
        }
        let mut is_property = false;
        if param_properties {
            while PARAM_PROPERTY_MODIFIERS.iter().any(|name| self.at_ident(name))
                && matches!(
                    self.peek_nth(1),
                    TokenKind::Ident(_) | TokenKind::LBracket | TokenKind::LBrace
                )
            {
                self.typescript_only("parameter properties")?;
                self.advance();
                is_property = true;
            }
        }
        let is_rest = self.eat(&TokenKind::Ellipsis);
        let pat = self.parse_binding_target()?;
        if self.at(&TokenKind::Question) {
            self.typescript_only("optional parameters")?;
            self.advance();
        }
        let mut type_hint = TypeHint::Unknown;
        if self.at(&TokenKind::Colon) {
            let hint = self.parse_type_annotation()?;
            if matches!(pat, Pattern::Ident(..)) {
                type_hint = hint;
            }
        }
        let default = if self.eat(&TokenKind::Eq) {
            Some(self.parse_assignment()?)
        } else {
            None
        };
        if is_rest && default.is_some() {
            return Err(CompileError::at("a rest parameter cannot have a default value", start));
        }
        let prop_assign = match &pat {
            _ if !is_property => None,
            Pattern::Ident(name, _) if !is_rest => Some(*name),
            _ => {
                return Err(CompileError::at(
                    "a parameter property must be a plain identifier",
                    start,
                ));
            }
        };
        Ok(Param {
            pat,
            default,
            is_rest,
            prop_assign,
            type_hint,
            span: self.finish(start),
        })
    }

    // ── Binding patterns ────────────────────────────────────────────────────

    /// A binding name or destructuring pattern.
    pub(super) fn parse_binding_target(&mut self) -> PResult<Pattern<'a>> {
        match self.peek() {
            TokenKind::LBracket => self.parse_array_pattern(),
            TokenKind::LBrace => self.parse_object_pattern(),
            _ => {
                let (name, span) = self.binding_ident()?;
                Ok(Pattern::Ident(name, span))
            }
        }
    }

    fn parse_binding_default(&mut self) -> PResult<Option<Expr<'a>>> {
        if self.eat(&TokenKind::Eq) {
            Ok(Some(self.with_in(true, Self::parse_assignment)?))
        } else {
            Ok(None)
        }
    }

    fn parse_array_pattern(&mut self) -> PResult<Pattern<'a>> {
        let start = self.span();
        self.advance();
        let mut elems = BumpVec::new_in(self.arena);
        while !self.at(&TokenKind::RBracket) {
            if self.eat(&TokenKind::Comma) {
                elems.push(None);
                continue;
            }
            if self.eat(&TokenKind::Ellipsis) {
                let target = self.parse_binding_target()?;
                elems.push(Some(ArrayPatElem::Rest(node(self.arena, target))));
                if !self.at(&TokenKind::RBracket) {
                    return Err(self.error_here("a rest element must be last"));
                }
                break;
            }
            let pat = self.parse_binding_target()?;
            let default = self.parse_binding_default()?;
            elems.push(Some(ArrayPatElem::Elem { pat, default }));
            if !self.at(&TokenKind::RBracket) {
                self.expect(&TokenKind::Comma)?;
            }
        }
        self.expect(&TokenKind::RBracket)?;
        Ok(Pattern::Array {
            elems: elems.into_bump_slice(),
            span: self.finish(start),
        })
    }

    fn parse_object_pattern(&mut self) -> PResult<Pattern<'a>> {
        let start = self.span();
        self.advance();
        let mut props = BumpVec::new_in(self.arena);
        let mut rest = None;
        while !self.at(&TokenKind::RBrace) {
            let prop_start = self.span();
            if self.eat(&TokenKind::Ellipsis) {
                let (name, span) = self.binding_ident()?;
                rest = Some(node(self.arena, Pattern::Ident(name, span)));
                if !self.at(&TokenKind::RBrace) {
                    return Err(self.error_here("a rest element must be last"));
                }
                break;
            }
            let shorthand = matches!(self.peek(), TokenKind::Ident(_));
            let key = self.parse_prop_key()?;
            if matches!(key, PropKey::Private(_)) {
                return Err(CompileError::at(
                    "private names are not allowed in destructuring patterns",
                    prop_start,
                ));
            }
            let value = if self.eat(&TokenKind::Colon) {
                self.parse_binding_target()?
            } else {
                match &key {
                    PropKey::Ident(name) if shorthand => {
                        self.minify_mark(self.pos - 1, super::minify::SHORTHAND);
                        Pattern::Ident(name, prop_start)
                    }
                    _ => return Err(self.error_here(format!("expected `:`, found {}", self.peek()))),
                }
            };
            let default = self.parse_binding_default()?;
            props.push(ObjectPatProp {
                key,
                value,
                default,
                span: self.finish(prop_start),
            });
            if !self.at(&TokenKind::RBrace) {
                self.expect(&TokenKind::Comma)?;
            }
        }
        self.advance();
        Ok(Pattern::Object {
            props: props.into_bump_slice(),
            rest,
            span: self.finish(start),
        })
    }
}

/// The span of a call or `new` whose position is reported at `divot` (a method's name, a
/// constructor's callee): from `divot` to the end of `span`.
const fn call_span(span: Span, divot: Option<Span>) -> Span {
    match divot {
        Some(divot) if divot.start >= span.start => Span {
            start: divot.start,
            end: span.end,
            line: divot.line,
            col: divot.col,
        },
        _ => span,
    }
}

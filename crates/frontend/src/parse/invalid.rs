//! Second-pass (`invalid_*`) rules of CPython's grammar that need a parser of their own.
//!
//! CPython reparses a rejected file with its `invalid_*` alternatives enabled and reports the
//! first one that matches. The rules here run only after the valid grammar failed (through
//! [`Parser::second_pass`]), so a successful parse never executes them. They follow the PEG
//! alternatives literally: ordered choice, greedy repetition without backtracking, and a
//! rule that matched part of the input but not all of it simply fails.

use super::expr::ParamStyle;
use super::stmt::expr_name;
use super::{Parser, Snapshot, is_generic};
use crate::SyntaxError;
use crate::ast::{Expr, ExprId, UnaryOp};
use crate::token::{Keyword, Span, TokenKind};

/// Outcome of a second-pass rule: matched (`Ok(Some)`), did not match (`Ok(None)`), or raised
/// an error that ends the parse (`Err`, as an `invalid_*` rule met inside it).
type Matched<T> = Result<Option<T>, SyntaxError>;

const PARAMETER_AFTER_KWARGS: &str = "parameters cannot follow var-keyword parameter";
const BARE_STAR: &str = "named parameters must follow bare *";

/// A valid rule's result as a second-pass match: a generic failure is a plain mismatch.
fn optional<T>(result: Result<T, SyntaxError>) -> Matched<T> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if is_generic(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// One alternative of a parameter rule: from the list's start, the error it raises.
type ParameterAlternative<'src> = fn(&mut Parser<'src>, ParamStyle) -> Matched<SyntaxError>;

impl<'src> Parser<'src> {
    /// The index of the first token starting at or after `offset`.
    pub(super) fn token_at(&self, offset: u32) -> usize {
        self.tokens.partition_point(|token| token.span.lo < offset)
    }

    /// Where `expr` starts including the parentheses that open right before it.
    pub(super) fn group_start(&self, expr: ExprId) -> u32 {
        let mut index = self.token_at(self.ast.span(expr).lo);
        while index > 0 && self.tokens[index - 1].kind == TokenKind::Lpar {
            index -= 1;
        }
        self.tokens[index].span.lo
    }

    /// Whether `expr` is a `bitwise_or`: its node is one, or it is a parenthesized group.
    fn is_bitwise_or(&self, expr: ExprId) -> bool {
        let span = self.ast.span(expr);
        let after = self.token_at(span.hi);
        let grouped = self.group_start(expr) < span.lo
            && self
                .tokens
                .get(after)
                .is_some_and(|token| token.kind == TokenKind::Rpar);
        grouped
            || !matches!(
                self.ast[expr],
                Expr::Compare { .. }
                    | Expr::BoolOp { .. }
                    | Expr::UnaryOp {
                        op: UnaryOp::Not,
                        ..
                    }
                    | Expr::IfExp { .. }
                    | Expr::Lambda { .. }
                    | Expr::NamedExpr { .. }
                    | Expr::Starred { .. }
                    | Expr::Yield { .. }
                    | Expr::YieldFrom { .. }
                    | Expr::Tuple { .. }
            )
    }

    /// The lookahead `!(list|tuple|genexp|'True'|'None'|'False')` at `start`, the first
    /// token of `expr` (before its opening parentheses): whether one of those begins there.
    fn starts_with_display(&self, start: u32, expr: ExprId) -> bool {
        let first = self.tokens[self.token_at(start)];
        if matches!(
            first.keyword,
            Some(Keyword::True | Keyword::None | Keyword::False)
        ) {
            return true;
        }
        if !matches!(first.kind, TokenKind::Lsqb | TokenKind::Lpar) {
            return false;
        }
        // The atom that begins at `start`: descend the leftmost operands that start there.
        let mut node = expr;
        loop {
            let child = match self.ast[node] {
                Expr::BinOp { left, .. } | Expr::Compare { left, .. } => left,
                Expr::Attribute { value, .. } | Expr::Subscript { value, .. } => value,
                Expr::Call { func, .. } => func,
                Expr::IfExp { body, .. } => body,
                Expr::BoolOp { values, .. } => self.ast[values][0],
                _ => break,
            };
            if self.ast.span(child).lo != start {
                break;
            }
            node = child;
        }
        if self.ast.span(node).lo != start {
            return false;
        }
        match self.ast[node] {
            Expr::List { .. } => first.kind == TokenKind::Lsqb,
            Expr::Tuple { .. } | Expr::GeneratorExp { .. } => first.kind == TokenKind::Lpar,
            _ => false,
        }
    }

    /// `invalid_named_expression`'s `a=NAME '=' b=bitwise_or !('='|':=')` and
    /// `!(list|tuple|genexp|'True'|'None'|'False') a=bitwise_or b='=' bitwise_or
    /// !('='|':=')`, with the current token on the `=` after `value`, which starts at
    /// `start` (before its opening parentheses).
    pub(super) fn named_assignment_error(
        &mut self,
        start: u32,
        value: ExprId,
    ) -> Option<SyntaxError> {
        let span = self.ast.span(value);
        let previous = self.tokens[self.pos.saturating_sub(1)];
        let bare_name = matches!(self.ast[value], Expr::Name { .. })
            && previous.kind == TokenKind::Name
            && previous.span == span;
        self.bump();
        let right = match self.bitwise_or() {
            Ok(right) => right,
            Err(error) => return (!is_generic(&error)).then_some(error),
        };
        if matches!(self.peek().kind, TokenKind::Equal | TokenKind::ColonEqual) {
            return None;
        }
        if bare_name {
            return Some(self.error(
                span.to(self.ast.span(right)),
                "invalid syntax. Maybe you meant '==' or ':=' instead of '='?",
            ));
        }
        if self.starts_with_display(start, value) || !self.is_bitwise_or(value) {
            return None;
        }
        let message = format!(
            "cannot assign to {} here. Maybe you meant '==' instead of '='?",
            expr_name(&self.ast, value)
        );
        Some(self.error(span, &message))
    }

    /// `invalid_expression`'s `!(NAME STRING | SOFT_KEYWORD) a=disjunction
    /// b=expression_without_invalid` inside brackets, with the current token after `a` (the
    /// last element of a bracketed list): `invalid syntax. Perhaps you forgot a comma?`
    /// spanning `a` and the expression that follows it.
    pub(super) fn missing_comma(&mut self, element: ExprId) -> Option<SyntaxError> {
        // The innermost expression the following one touches: a conditional's `else`
        // operand, a lambda's body, a starred or assigned value or a slice's last bound
        // runs its own `invalid_expression`.
        let mut a = element;
        while !self.is_grouped(a) {
            a = match self.ast[a] {
                Expr::IfExp { orelse, .. } => orelse,
                Expr::Lambda { body, .. } => body,
                Expr::Starred { value, .. } | Expr::NamedExpr { value, .. } => value,
                Expr::Slice {
                    step: Some(bound), ..
                }
                | Expr::Slice {
                    upper: Some(bound),
                    step: None,
                    ..
                } => bound,
                _ => break,
            };
        }
        let mut index = self.token_at(self.ast.span(a).lo);
        let mut after = self.token_at(self.ast.span(a).hi);
        while index > 0
            && self.tokens[index - 1].kind == TokenKind::Lpar
            && self
                .tokens
                .get(after)
                .is_some_and(|token| token.kind == TokenKind::Rpar)
        {
            index -= 1;
            after += 1;
        }
        let start = self.tokens[index].span.lo;
        let first = self.tokens[index];
        if let Some(error) = self.string_interruption(index) {
            return Some(error);
        }
        if first.kind == TokenKind::Name {
            let next = self.tokens.get(index + 1).map(|token| token.kind);
            if first.keyword.is_some_and(Keyword::is_soft)
                || matches!(
                    next,
                    Some(TokenKind::String | TokenKind::FstringStart | TokenKind::TstringStart)
                )
            {
                return None;
            }
        }
        let span = self.ast.span(a);
        if start == span.lo
            && (matches!(
                self.ast[a],
                Expr::IfExp { .. } | Expr::Lambda { .. } | Expr::Starred { .. }
            ) || (matches!(self.ast[a], Expr::Name { .. })
                && matches!(self.text(span), "print" | "exec")))
        {
            return None;
        }
        // The range starts at `a` itself, inside its parentheses (a group has no node). A
        // multi-line `a` (a string concatenation) is reported on its last line, from its
        // column there to its end (`_PyPegen_raise_error_for_missing_comma`).
        let end = span.hi;
        let line_of = |offset: u32| {
            self.src[..offset as usize]
                .rfind('\n')
                .map_or(0, |at| at + 1)
        };
        let last_line = line_of(end);
        let multi_line = (line_of(span.lo) != last_line).then(|| {
            let column = span.lo as usize - line_of(span.lo);
            Span::new((last_line + column).min(end as usize) as u32, end)
        });
        let at = self.snapshot();
        self.second_pass(at, |p| {
            let b = p.expression().ok()?;
            Some(p.error(
                multi_line.unwrap_or_else(|| Span::new(span.lo, p.ast.span(b).hi)),
                "invalid syntax. Perhaps you forgot a comma?",
            ))
        })
    }

    /// `invalid_expression`'s `STRING a=(!STRING expression_without_invalid)+ STRING` from
    /// the token at `index`: `invalid syntax. Is this intended to be part of the string?`
    /// spanning the expressions between the two strings.
    pub(super) fn string_interruption(&mut self, index: usize) -> Option<SyntaxError> {
        if self.tokens[index].kind != TokenKind::String
            || self
                .tokens
                .get(index + 1)
                .is_none_or(|token| token.kind == TokenKind::String)
        {
            return None;
        }
        let back = self.snapshot();
        let at = Snapshot {
            pos: index + 1,
            ast: back.ast,
        };
        let error = self.second_pass(at, |p| {
            let mut items = None;
            while !p.at(TokenKind::String) {
                let before = p.snapshot();
                let Ok(item) = p.expression() else {
                    p.restore(before);
                    break;
                };
                items = Some(items.map_or((item, item), |(first, _)| (first, item)));
            }
            let (first, last) = items?;
            p.at(TokenKind::String).then(|| {
                p.error(
                    p.ast.span(first).to(p.ast.span(last)),
                    "invalid syntax. Is this intended to be part of the string?",
                )
            })
        });
        if error.is_none() {
            self.restore(back);
        }
        error
    }

    /// Whether the tokens of `span` are one parenthesized whole: a `(` and its matching
    /// `)` (a parenthesized tuple or generator expression, whose node includes them).
    pub(super) fn is_enclosed(&self, span: Span) -> bool {
        let first = self.token_at(span.lo);
        let end = self.token_at(span.hi);
        if self
            .tokens
            .get(first)
            .is_none_or(|token| token.kind != TokenKind::Lpar)
        {
            return false;
        }
        let mut depth = 0_u32;
        for (index, token) in self.tokens[first..end].iter().enumerate() {
            match token.kind {
                TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => depth += 1,
                TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return first + index + 1 == end;
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// Whether `expr` is wrapped in parentheses of its own (a group).
    pub(super) fn is_grouped(&self, expr: ExprId) -> bool {
        let span = self.ast.span(expr);
        let index = self.token_at(span.lo);
        index > 0
            && self.tokens[index - 1].kind == TokenKind::Lpar
            && self
                .tokens
                .get(self.token_at(span.hi))
                .is_some_and(|token| token.kind == TokenKind::Rpar)
    }

    /// `invalid_expression`'s `(pass_stmt|break_stmt|continue_stmt) 'if' disjunction
    /// 'else' simple_stmt`, from the current statement keyword.
    pub(super) fn statement_before_if(&mut self) -> Option<SyntaxError> {
        let keyword = self.bump();
        self.eat_keyword(Keyword::If)?;
        self.disjunction().ok()?;
        self.eat_keyword(Keyword::Else)?;
        self.simple_stmt().ok()?;
        Some(self.error(
            keyword.span,
            "expected expression before 'if', but statement is given",
        ))
    }

    /// `invalid_for_if_clause`: `'async'? 'for' (bitwise_or (',' bitwise_or)* [','])
    /// !'in'`, from the clause's first token.
    pub(super) fn missing_in(&mut self) -> Option<SyntaxError> {
        self.eat_keyword(Keyword::Async);
        self.eat_keyword(Keyword::For)?;
        self.bitwise_or().ok()?;
        loop {
            let at = self.snapshot();
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
            if self.bitwise_or().is_err() {
                self.restore(at);
                self.eat(TokenKind::Comma);
                break;
            }
        }
        (!self.at_keyword(Keyword::In)).then(|| {
            self.furthest_error(
                crate::SyntaxErrorKind::Syntax,
                "'in' expected after for-loop variables",
            )
        })
    }

    /// Runs `rule` and rewinds when it does not match.
    fn attempt<T>(&mut self, rule: impl FnOnce(&mut Self) -> Matched<T>) -> Matched<T> {
        let at = self.snapshot();
        let result = rule(self);
        if matches!(result, Ok(None)) {
            self.restore(at);
        }
        result
    }

    /// The token that closes a parameter list of `style`.
    const fn parameter_terminator(style: ParamStyle) -> TokenKind {
        match style {
            ParamStyle::Def => TokenKind::Rpar,
            ParamStyle::Lambda => TokenKind::Colon,
        }
    }

    /// `param` (`NAME annotation?`) or `lambda_param` (`NAME`); with `star`, a def
    /// parameter's annotation may be a starred expression (`param_star_annotation`).
    /// Returns the parameter's span (name and annotation).
    fn rule_param(&mut self, style: ParamStyle, star: bool) -> Matched<Span> {
        self.attempt(|p| {
            let token = p.peek();
            if token.kind != TokenKind::Name || token.keyword.is_some_and(|kw| !kw.is_soft()) {
                return Ok(None);
            }
            p.bump();
            if style == ParamStyle::Def && p.eat(TokenKind::Colon).is_some() {
                let annotation = if star && p.eat(TokenKind::Star).is_some() {
                    optional(p.bitwise_or())?
                } else {
                    optional(p.expression())?
                };
                if annotation.is_none() {
                    return Ok(None);
                }
            }
            Ok(Some(p.span_from(token.span.lo)))
        })
    }

    /// The end of one parameter: `','` (then a def's optional `TYPE_COMMENT`), or the
    /// optional `TYPE_COMMENT` before the terminator, which stays unconsumed.
    fn rule_parameter_end(&mut self, style: ParamStyle) -> bool {
        if self.eat(TokenKind::Comma).is_some() {
            if style == ParamStyle::Def {
                self.eat(TokenKind::TypeComment);
            }
            return true;
        }
        let at = self.snapshot();
        if style == ParamStyle::Def {
            self.eat(TokenKind::TypeComment);
        }
        if self.at(Self::parameter_terminator(style)) {
            return true;
        }
        self.restore(at);
        false
    }

    /// `default` (`'=' expression`), else `invalid_default`: `'='` before `)` or `,`
    /// raises `expected default value expression`.
    fn rule_default(&mut self) -> Matched<()> {
        self.attempt(|p| {
            let Some(equal) = p.eat(TokenKind::Equal) else {
                return Ok(None);
            };
            if optional(p.expression())?.is_some() {
                return Ok(Some(()));
            }
            if matches!(p.peek().kind, TokenKind::Rpar | TokenKind::Comma) {
                return Err(p.error(equal.span, "expected default value expression"));
            }
            Ok(None)
        })
    }

    /// `param_no_default`: a parameter without a default and its end.
    fn rule_param_no_default(&mut self, style: ParamStyle) -> Matched<Span> {
        self.attempt(|p| {
            let Some(span) = p.rule_param(style, false)? else {
                return Ok(None);
            };
            Ok(p.rule_parameter_end(style).then_some(span))
        })
    }

    /// `param_with_default` (`default` required) or `param_maybe_default` (optional).
    fn rule_param_default(&mut self, style: ParamStyle, required: bool) -> Matched<Span> {
        self.attempt(|p| {
            let Some(span) = p.rule_param(style, false)? else {
                return Ok(None);
            };
            if p.rule_default()?.is_none() && required {
                return Ok(None);
            }
            Ok(p.rule_parameter_end(style).then_some(span))
        })
    }

    /// `rule*`: how many times `rule` matched in a row.
    fn rule_repeat(
        &mut self,
        mut rule: impl FnMut(&mut Self) -> Matched<Span>,
    ) -> Result<usize, SyntaxError> {
        let mut count = 0;
        while rule(self)?.is_some() {
            count += 1;
        }
        Ok(count)
    }

    /// `param_no_default*`.
    fn rule_plain_params(&mut self, style: ParamStyle) -> Result<usize, SyntaxError> {
        self.rule_repeat(|p| p.rule_param_no_default(style))
    }

    /// `param_with_default*`.
    fn rule_default_params(&mut self, style: ParamStyle) -> Result<usize, SyntaxError> {
        self.rule_repeat(|p| p.rule_param_default(style, true))
    }

    /// `param_maybe_default*`.
    fn rule_maybe_default_params(&mut self, style: ParamStyle) -> Result<usize, SyntaxError> {
        self.rule_repeat(|p| p.rule_param_default(style, false))
    }

    /// The `'/'` that ends `slash_no_default`/`slash_with_default`, with its `','` or before
    /// the terminator.
    fn rule_slash_end(&mut self, style: ParamStyle) -> bool {
        if self.eat(TokenKind::Slash).is_none() {
            return false;
        }
        self.eat(TokenKind::Comma).is_some() || self.at(Self::parameter_terminator(style))
    }

    /// `slash_no_default`: `param_no_default+ '/'`.
    fn rule_slash_no_default(&mut self, style: ParamStyle) -> Matched<()> {
        self.attempt(|p| {
            if p.rule_plain_params(style)? == 0 {
                return Ok(None);
            }
            Ok(p.rule_slash_end(style).then_some(()))
        })
    }

    /// `slash_with_default`: `param_no_default* param_with_default+ '/'`.
    fn rule_slash_with_default(&mut self, style: ParamStyle) -> Matched<()> {
        self.attempt(|p| {
            p.rule_plain_params(style)?;
            if p.rule_default_params(style)? == 0 {
                return Ok(None);
            }
            Ok(p.rule_slash_end(style).then_some(()))
        })
    }

    /// `(slash_no_default | slash_with_default)`.
    fn rule_any_slash(&mut self, style: ParamStyle) -> Matched<()> {
        match self.rule_slash_no_default(style)? {
            Some(()) => Ok(Some(())),
            None => self.rule_slash_with_default(style),
        }
    }

    /// CPython's second pass over a parameter list that failed to parse, from its first
    /// token: `invalid_parameters` (or `invalid_lambda_parameters`), then the
    /// `invalid_star_etc`, `invalid_kwds` and `invalid_default` rules the valid `parameters`
    /// alternatives reach. `None` when no rule raises.
    pub(super) fn invalid_parameter_list(&mut self, style: ParamStyle) -> Option<SyntaxError> {
        let start = self.snapshot();
        let alternatives: [ParameterAlternative<'src>; 7] = [
            Self::invalid_leading_slash,
            Self::invalid_second_slash,
            Self::invalid_missing_default,
            Self::invalid_parenthesized_parameters,
            Self::invalid_slash_after_star,
            Self::invalid_slash_star,
            Self::invalid_parameter_tails,
        ];
        for alternative in alternatives {
            self.restore(start);
            match alternative(self, style) {
                Ok(Some(error)) | Err(error) => return Some(error),
                Ok(None) => {}
            }
        }
        None
    }

    /// `a="/" ','`: `at least one parameter must precede /`.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "one of the `ParameterAlternative` function pointers, which share this signature"
    )]
    fn invalid_leading_slash(&mut self, _style: ParamStyle) -> Matched<SyntaxError> {
        if !self.at(TokenKind::Slash) || self.nth(1).kind != TokenKind::Comma {
            return Ok(None);
        }
        let slash = self.bump();
        Ok(Some(self.error(
            slash.span,
            "at least one parameter must precede /",
        )))
    }

    /// `(slash_no_default | slash_with_default) param_maybe_default* a='/'`.
    fn invalid_second_slash(&mut self, style: ParamStyle) -> Matched<SyntaxError> {
        if self.rule_any_slash(style)?.is_none() {
            return Ok(None);
        }
        self.rule_maybe_default_params(style)?;
        Ok(self
            .at(TokenKind::Slash)
            .then(|| self.error_here("/ may appear only once")))
    }

    /// `slash_no_default? param_no_default* invalid_parameters_helper a=param_no_default`,
    /// the helper being `slash_with_default | param_with_default+`.
    fn invalid_missing_default(&mut self, style: ParamStyle) -> Matched<SyntaxError> {
        self.rule_slash_no_default(style)?;
        self.rule_plain_params(style)?;
        if self.rule_slash_with_default(style)?.is_none() && self.rule_default_params(style)? == 0 {
            return Ok(None);
        }
        Ok(self.rule_param_no_default(style)?.map(|span| {
            self.error(
                span,
                "parameter without a default follows parameter with a default",
            )
        }))
    }

    /// `param_no_default* a='(' param_no_default+ ','? b=')'` (a lambda's parentheses
    /// hold `','.lambda_param+`).
    fn invalid_parenthesized_parameters(&mut self, style: ParamStyle) -> Matched<SyntaxError> {
        self.rule_plain_params(style)?;
        let Some(open) = self.eat(TokenKind::Lpar) else {
            return Ok(None);
        };
        let message = match style {
            ParamStyle::Def => {
                if self.rule_plain_params(style)? == 0 {
                    return Ok(None);
                }
                "Function parameters cannot be parenthesized"
            }
            ParamStyle::Lambda => {
                if self.rule_param(style, false)?.is_none() {
                    return Ok(None);
                }
                loop {
                    let at = self.snapshot();
                    if self.eat(TokenKind::Comma).is_some()
                        && self.rule_param(style, false)?.is_some()
                    {
                        continue;
                    }
                    self.restore(at);
                    break;
                }
                "Lambda expression parameters cannot be parenthesized"
            }
        };
        self.eat(TokenKind::Comma);
        let Some(close) = self.eat(TokenKind::Rpar) else {
            return Ok(None);
        };
        Ok(Some(self.error(open.span.to(close.span), message)))
    }

    /// `(slash_no_default | slash_with_default)? param_maybe_default* '*'
    /// (',' | param_no_default) param_maybe_default* a='/'`.
    fn invalid_slash_after_star(&mut self, style: ParamStyle) -> Matched<SyntaxError> {
        self.rule_any_slash(style)?;
        self.rule_maybe_default_params(style)?;
        if self.eat(TokenKind::Star).is_none() {
            return Ok(None);
        }
        if self.eat(TokenKind::Comma).is_none() && self.rule_param_no_default(style)?.is_none() {
            return Ok(None);
        }
        self.rule_maybe_default_params(style)?;
        Ok(self
            .at(TokenKind::Slash)
            .then(|| self.error_here("/ must be ahead of *")))
    }

    /// `param_maybe_default+ '/' a='*'`.
    fn invalid_slash_star(&mut self, style: ParamStyle) -> Matched<SyntaxError> {
        if self.rule_maybe_default_params(style)? == 0 || self.eat(TokenKind::Slash).is_none() {
            return Ok(None);
        }
        Ok(self
            .at(TokenKind::Star)
            .then(|| self.error_here("expected comma between / and *")))
    }

    /// The valid `parameters` alternatives, up to the `star_etc` each one tries, where
    /// `invalid_star_etc` and `invalid_kwds` apply.
    fn invalid_parameter_tails(&mut self, style: ParamStyle) -> Matched<SyntaxError> {
        // `slash_no_default param_no_default* param_with_default*`, `slash_with_default
        // param_with_default*`, then `param_no_default+ param_with_default*`,
        // `param_with_default+` and nothing, which together read `plain* default*`.
        if self.rule_slash_no_default(style)?.is_some()
            || self.rule_slash_with_default(style)?.is_none()
        {
            self.rule_plain_params(style)?;
        }
        self.rule_default_params(style)?;
        self.invalid_star_etc(style)
    }

    /// `star_etc` from the current token: `invalid_star_etc` (or
    /// `invalid_lambda_star_etc`), then the valid alternatives up to their `[kwds]`.
    fn invalid_star_etc(&mut self, style: ParamStyle) -> Matched<SyntaxError> {
        let start = self.snapshot();
        if let Some(star) = self.eat(TokenKind::Star) {
            let terminator = Self::parameter_terminator(style);
            let bare = self.at(terminator) || {
                let next = self.nth(1).kind;
                self.at(TokenKind::Comma) && (next == terminator || next == TokenKind::DoubleStar)
            };
            if bare {
                return Ok(Some(match style {
                    ParamStyle::Def => self.error(star.span, BARE_STAR),
                    ParamStyle::Lambda => {
                        self.furthest_error(crate::SyntaxErrorKind::Syntax, BARE_STAR)
                    }
                }));
            }
            if style == ParamStyle::Def
                && self.at(TokenKind::Comma)
                && self.nth(1).kind == TokenKind::TypeComment
            {
                return Ok(Some(self.furthest_error(
                    crate::SyntaxErrorKind::Syntax,
                    "bare * has associated type comment",
                )));
            }
            let at = self.snapshot();
            if self.rule_param(style, false)?.is_some() && self.at(TokenKind::Equal) {
                return Ok(Some(
                    self.error_here("var-positional parameter cannot have default value"),
                ));
            }
            self.restore(at);
            if self.rule_star_target(style)? {
                self.rule_maybe_default_params(style)?;
                if let Some(second) = self.eat(TokenKind::Star)
                    && self.rule_star_target(style)?
                {
                    return Ok(Some(self.error(second.span, "* may appear only once")));
                }
            }
        }
        self.restore(start);
        if self.eat(TokenKind::Star).is_some() {
            let named = self.rule_param_no_default(style)?.is_some()
                || (style == ParamStyle::Def
                    && self
                        .attempt(|p| {
                            let Some(span) = p.rule_param(style, true)? else {
                                return Ok(None);
                            };
                            Ok(p.rule_parameter_end(style).then_some(span))
                        })?
                        .is_some());
            if named {
                self.rule_maybe_default_params(style)?;
            } else if self.eat(TokenKind::Comma).is_none()
                || self.rule_maybe_default_params(style)? == 0
            {
                return Ok(None);
            }
        }
        self.invalid_kwds(style)
    }

    // ── call arguments ──────────────────────────────────────────────────────

    /// An argument's `expression`, whose `invalid_expression` reports a missing comma when
    /// another expression follows it.
    fn argument_expression(&mut self) -> Matched<ExprId> {
        let Some(value) = optional(self.expression())? else {
            return Ok(None);
        };
        if self.starts_expression() {
            let at = self.snapshot();
            if let Some(error) = self.missing_comma(value) {
                return Err(error);
            }
            self.restore(at);
        }
        Ok(Some(value))
    }

    /// `starred_expression`: `invalid_starred_expression_unpacking` (`'*' if_expression`,
    /// `'*' expression '=' expression`), `'*' expression`, then `invalid_starred_expression`
    /// (a lone `'*'`).
    fn rule_starred_expression(&mut self) -> Matched<()> {
        if !self.at(TokenKind::Star) {
            return Ok(None);
        }
        let star = self.bump();
        let Some(value) = self.argument_expression()? else {
            return Err(
                self.furthest_error(crate::SyntaxErrorKind::Syntax, "Invalid star expression")
            );
        };
        if matches!(self.ast[value], Expr::IfExp { .. }) {
            return Err(self.error(
                self.span_from(star.span.lo),
                "invalid starred expression. Did you forget to wrap the conditional expression in parentheses?",
            ));
        }
        if self.at(TokenKind::Equal) {
            let equal = self.snapshot();
            self.bump();
            if optional(self.expression())?.is_some() {
                return Err(self.error(
                    self.span_from(star.span.lo),
                    "cannot assign to iterable argument unpacking",
                ));
            }
            self.restore(equal);
        }
        Ok(Some(()))
    }

    /// A positional argument: `starred_expression | (assignment_expression | expression
    /// !':=') !'='`.
    fn rule_positional_argument(&mut self) -> Matched<()> {
        if self.at(TokenKind::Star) {
            return self.rule_starred_expression();
        }
        self.attempt(|p| {
            let token = p.peek();
            if token.kind == TokenKind::Name
                && token.keyword.is_none_or(Keyword::is_soft)
                && p.nth(1).kind == TokenKind::ColonEqual
            {
                p.bump();
                p.bump();
                if p.argument_expression()?.is_none() {
                    return Ok(None);
                }
            } else if p.argument_expression()?.is_none() || p.at(TokenKind::ColonEqual) {
                return Ok(None);
            }
            Ok((!p.at(TokenKind::Equal)).then_some(()))
        })
    }

    /// `NAME '='` at the current token (a keyword argument's start).
    fn at_keyword_argument(&self) -> bool {
        let token = self.peek();
        token.kind == TokenKind::Name
            && token.keyword.is_none_or(Keyword::is_soft)
            && self.nth(1).kind == TokenKind::Equal
    }

    /// `invalid_kwarg`, from the current token: the error it raises.
    fn invalid_kwarg(&mut self) -> Matched<SyntaxError> {
        let start = self.snapshot();
        let token = self.peek();
        if matches!(
            token.keyword,
            Some(Keyword::True | Keyword::False | Keyword::None)
        ) && self.nth(1).kind == TokenKind::Equal
        {
            let equal = self.nth(1);
            let message = format!("cannot assign to {}", self.text(token.span));
            return Ok(Some(self.error(token.span.to(equal.span), &message)));
        }
        if self.at_keyword_argument() {
            self.bump();
            let equal = self.bump();
            if self.argument_expression()?.is_some()
                && self.starts_comprehension_clause()
                && optional(self.comprehension_clauses())?.is_some()
            {
                return Ok(Some(self.error(
                    token.span.to(equal.span),
                    "invalid syntax. Maybe you meant '==' or ':=' instead of '='?",
                )));
            }
            self.restore(start);
        } else if let Some(value) = self.argument_expression()?
            && let Some(equal) = self.eat(TokenKind::Equal)
        {
            return Ok(Some(self.error(
                self.ast.span(value).to(equal.span),
                "expression cannot contain assignment, perhaps you meant \"==\"?",
            )));
        }
        self.restore(start);
        if let Some(unpack) = self.eat(TokenKind::DoubleStar)
            && self.argument_expression()?.is_some()
            && self.eat(TokenKind::Equal).is_some()
            && let Some(value) = optional(self.expression())?
        {
            return Ok(Some(self.error(
                unpack.span.to(self.ast.span(value)),
                "cannot assign to keyword argument unpacking",
            )));
        }
        self.restore(start);
        Ok(None)
    }

    /// `kwarg_or_starred` (`double`: `kwarg_or_double_starred`): `invalid_kwarg`, `NAME '='
    /// expression`, then `starred_expression` (or `'**' expression`). Returns whether the
    /// argument is a `**` unpacking.
    fn rule_keyword_argument(&mut self, double: bool) -> Matched<bool> {
        if let Some(error) = self.invalid_kwarg()? {
            return Err(error);
        }
        if self.at_keyword_argument() {
            let matched = self.attempt(|p| {
                p.bump();
                p.bump();
                p.argument_expression()
            })?;
            if matched.is_some() {
                return Ok(Some(false));
            }
        }
        if !double {
            return Ok(self.rule_starred_expression()?.map(|()| false));
        }
        self.attempt(|p| {
            if p.eat(TokenKind::DoubleStar).is_none() {
                return Ok(None);
            }
            Ok(p.argument_expression()?.map(|_| true))
        })
    }

    /// `','.item+` for keyword arguments; `None` when no item matched, else whether one
    /// was a `**` unpacking.
    fn rule_keyword_arguments(&mut self, double: bool) -> Matched<bool> {
        let Some(mut unpacking) = self.rule_keyword_argument(double)? else {
            return Ok(None);
        };
        loop {
            let at = self.snapshot();
            if self.eat(TokenKind::Comma).is_some()
                && let Some(item) = self.rule_keyword_argument(double)?
            {
                unpacking |= item;
                continue;
            }
            self.restore(at);
            return Ok(Some(unpacking));
        }
    }

    /// `kwargs`: `','.kwarg_or_starred+ ',' ','.kwarg_or_double_starred+`,
    /// `','.kwarg_or_starred+` or `','.kwarg_or_double_starred+`; whether a `**` occurred.
    fn rule_kwargs(&mut self) -> Matched<bool> {
        if let Some(unpacking) = self.rule_keyword_arguments(false)? {
            let at = self.snapshot();
            if self.eat(TokenKind::Comma).is_some()
                && let Some(double) = self.rule_keyword_arguments(true)?
            {
                return Ok(Some(unpacking | double));
            }
            self.restore(at);
            return Ok(Some(unpacking));
        }
        self.rule_keyword_arguments(true)
    }

    /// `','.(positional argument)+`: how many matched.
    fn rule_positional_arguments(&mut self) -> Result<usize, SyntaxError> {
        if self.rule_positional_argument()?.is_none() {
            return Ok(0);
        }
        let mut count = 1;
        loop {
            let at = self.snapshot();
            if self.eat(TokenKind::Comma).is_some() && self.rule_positional_argument()?.is_some() {
                count += 1;
                continue;
            }
            self.restore(at);
            return Ok(count);
        }
    }

    /// `args`: positional arguments then `[',' kwargs]`, or `kwargs`. Returns the number of
    /// positional arguments and whether a `**` unpacking occurred.
    fn rule_args(&mut self) -> Matched<(usize, bool)> {
        let positional = self.rule_positional_arguments()?;
        if positional == 0 {
            return Ok(self.rule_kwargs()?.map(|unpacking| (0, unpacking)));
        }
        let at = self.snapshot();
        if self.eat(TokenKind::Comma).is_some()
            && let Some(unpacking) = self.rule_kwargs()?
        {
            return Ok(Some((positional, unpacking)));
        }
        self.restore(at);
        Ok(Some((positional, false)))
    }

    /// Whether `for` or `async for` starts here.
    fn starts_comprehension_clause(&self) -> bool {
        self.at_keyword(Keyword::For)
            || (self.at_keyword(Keyword::Async) && self.nth(1).keyword == Some(Keyword::For))
    }

    /// `for_if_clauses`.
    fn comprehension_clauses(&mut self) -> Result<(), SyntaxError> {
        self.comprehensions().map(|_| ())
    }

    /// CPython's second pass over call (or class) arguments that failed to parse, from the
    /// token after `(`: `args [','] &')'`, whose `invalid_kwarg` and starred-expression
    /// rules may raise, then `invalid_arguments`. `None` when no rule raises, or when the
    /// arguments contain an unparenthesized generator expression, whose errors the first
    /// pass reports.
    pub(super) fn invalid_call_arguments(&mut self) -> Option<SyntaxError> {
        self.invalid_arguments_rules().unwrap_or_else(Some)
    }

    fn invalid_arguments_rules(&mut self) -> Matched<SyntaxError> {
        let start = self.snapshot();
        if self.rule_args()?.is_some() {
            self.eat(TokenKind::Comma);
            if self.at(TokenKind::Rpar) {
                return Ok(None);
            }
        }
        // `((','.positional+ ',' kwargs) | kwargs) a=',' ','.(starred_expression !'=')+`
        self.restore(start);
        let prefix = self.rule_positional_arguments()? != 0
            && self.eat(TokenKind::Comma).is_some()
            && self.rule_kwargs()?.is_some();
        if !prefix {
            self.restore(start);
        }
        if (prefix || self.rule_kwargs()?.is_some())
            && let Some(comma) = self.eat(TokenKind::Comma)
            && self.rule_starred_expression()?.is_some()
            && !self.at(TokenKind::Equal)
        {
            return Ok(Some(self.error(
                Span::new(comma.span.lo, self.prev_hi()),
                "iterable argument unpacking follows keyword argument unpacking",
            )));
        }
        // `a=expression b=for_if_clauses ',' [args | expression for_if_clauses]`: the
        // first pass reports it.
        self.restore(start);
        if optional(self.expression())?.is_some()
            && self.starts_comprehension_clause()
            && optional(self.comprehension_clauses())?.is_some()
            && self.at(TokenKind::Comma)
        {
            return Ok(None);
        }
        // `a=NAME b='=' expression for_if_clauses`
        self.restore(start);
        if self.at_keyword_argument() {
            let name = self.bump();
            let equal = self.bump();
            if optional(self.expression())?.is_some()
                && self.starts_comprehension_clause()
                && optional(self.comprehension_clauses())?.is_some()
            {
                return Ok(Some(self.error(
                    name.span.to(equal.span),
                    "invalid syntax. Maybe you meant '==' or ':=' instead of '='?",
                )));
            }
        }
        // `(args ',')? a=NAME b='=' &(',' | ')')`
        self.restore(start);
        let after_args = self.snapshot();
        if self.rule_args()?.is_none() || self.eat(TokenKind::Comma).is_none() {
            self.restore(after_args);
        }
        if self.at_keyword_argument()
            && matches!(self.nth(2).kind, TokenKind::Comma | TokenKind::Rpar)
        {
            let name = self.bump();
            let equal = self.bump();
            return Ok(Some(self.error(
                name.span.to(equal.span),
                "expected argument value expression",
            )));
        }
        // `args for_if_clauses` with more than one argument, `args ',' expression
        // for_if_clauses`: the first pass reports them.
        self.restore(start);
        let Some((_, unpacking)) = self.rule_args()? else {
            return Ok(None);
        };
        if self.starts_comprehension_clause() {
            return Ok(None);
        }
        let after = self.snapshot();
        if self.eat(TokenKind::Comma).is_some()
            && optional(self.expression())?.is_some()
            && self.starts_comprehension_clause()
        {
            return Ok(None);
        }
        // `a=args ',' args`: `_PyPegen_arguments_parsing_error`.
        self.restore(after);
        if self.eat(TokenKind::Comma).is_some() && self.rule_args()?.is_some() {
            let message = if unpacking {
                "positional argument follows keyword argument unpacking"
            } else {
                "positional argument follows keyword argument"
            };
            return Ok(Some(
                self.furthest_error(crate::SyntaxErrorKind::Syntax, message),
            ));
        }
        Ok(None)
    }

    /// `(param_no_default | ',')` after a `*`.
    fn rule_star_target(&mut self, style: ParamStyle) -> Result<bool, SyntaxError> {
        Ok(self.rule_param_no_default(style)?.is_some() || self.eat(TokenKind::Comma).is_some())
    }

    /// `invalid_kwds` (or `invalid_lambda_kwds`) from the current token.
    fn invalid_kwds(&mut self, style: ParamStyle) -> Matched<SyntaxError> {
        if self.eat(TokenKind::DoubleStar).is_none() || self.rule_param(style, false)?.is_none() {
            return Ok(None);
        }
        if self.at(TokenKind::Equal) {
            return Ok(Some(
                self.error_here("var-keyword parameter cannot have default value"),
            ));
        }
        if self.eat(TokenKind::Comma).is_none() {
            return Ok(None);
        }
        if let Some(span) = self.rule_param(style, false)? {
            return Ok(Some(self.error(span, PARAMETER_AFTER_KWARGS)));
        }
        Ok(matches!(
            self.peek().kind,
            TokenKind::Star | TokenKind::DoubleStar | TokenKind::Slash
        )
        .then(|| self.error_here(PARAMETER_AFTER_KWARGS)))
    }
}

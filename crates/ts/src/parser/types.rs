//! The `TypeScript` type grammar, parsed only to be erased.
//!
//! Types never reach the tree: these routines consume a type (annotation, type
//! parameter or argument list, `interface`, `type` alias) and report syntax errors,
//! keeping at most an advisory [`TypeHint`] for a bare `number`, `string`,
//! `boolean` or `void` annotation. Type argument lists in expressions are parsed
//! speculatively, so `f<T>(x)` is a generic call while `a < b > c` stays two
//! comparisons, following the rules of the `TypeScript` compiler.

use super::{PResult, Parser, skip_balanced};
use crate::ast::TypeHint;
use crate::token::TokenKind;

/// The hint for a one-token type annotation.
fn simple_type_hint(kind: &TokenKind) -> TypeHint {
    match kind {
        TokenKind::Void => TypeHint::Void,
        TokenKind::Ident(name) => match &**name {
            "number" => TypeHint::Number,
            "string" => TypeHint::String,
            "boolean" => TypeHint::Boolean,
            _ => TypeHint::Unknown,
        },
        _ => TypeHint::Unknown,
    }
}

/// Whether a type can start with `kind` (used to tell type operators such as
/// `keyof` from type names spelled the same way).
const fn can_start_type(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_)
            | TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::Lt
            | TokenKind::Str(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::BigInt(_)
            | TokenKind::True
            | TokenKind::False
            | TokenKind::Null
            | TokenKind::This
            | TokenKind::Void
            | TokenKind::Typeof
            | TokenKind::Import
            | TokenKind::New
            | TokenKind::Minus
            | TokenKind::TemplateNoSub(_)
            | TokenKind::TemplateHead(_)
    )
}

/// Whether `kind` can begin a property name in a type member.
const fn is_member_name_start(kind: &TokenKind) -> bool {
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

/// Whether an expression can start with `kind`.
pub(super) const fn is_start_of_expression(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_)
            | TokenKind::PrivateIdent(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::BigInt(_)
            | TokenKind::Str(_)
            | TokenKind::Regex(_)
            | TokenKind::TemplateNoSub(_)
            | TokenKind::TemplateHead(_)
            | TokenKind::This
            | TokenKind::Super
            | TokenKind::Null
            | TokenKind::True
            | TokenKind::False
            | TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::Function
            | TokenKind::Class
            | TokenKind::New
            | TokenKind::Slash
            | TokenKind::SlashEq
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Tilde
            | TokenKind::Bang
            | TokenKind::Delete
            | TokenKind::Typeof
            | TokenKind::Void
            | TokenKind::PlusPlus
            | TokenKind::MinusMinus
            | TokenKind::Lt
            | TokenKind::JsxTagStart
            | TokenKind::Await
            | TokenKind::Yield
            | TokenKind::At
            | TokenKind::Import
    )
}

/// Whether `kind` is a binary operator (for the instantiation-expression rule).
fn is_binary_operator(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::QuestionQuestion
            | TokenKind::PipePipe
            | TokenKind::AmpAmp
            | TokenKind::Pipe
            | TokenKind::Caret
            | TokenKind::Amp
            | TokenKind::EqEq
            | TokenKind::NotEq
            | TokenKind::EqEqEq
            | TokenKind::NotEqEq
            | TokenKind::Lt
            | TokenKind::Gt
            | TokenKind::LtEq
            | TokenKind::Instanceof
            | TokenKind::In
            | TokenKind::Shl
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Percent
            | TokenKind::StarStar
    ) || kind.is_ident_named("as")
        || kind.is_ident_named("satisfies")
}

impl Parser<'_> {
    // ── Annotations ─────────────────────────────────────────────────────────

    /// Consumes `: Type`, returning the hint a bare keyword type gives.
    pub(super) fn parse_type_annotation(&mut self) -> PResult<TypeHint> {
        self.typescript_only("type annotations")?;
        self.expect(&TokenKind::Colon)?;
        let first = self.pos;
        self.skip_type()?;
        Ok(if self.pos == first + 1 {
            simple_type_hint(&self.tokens[first].kind)
        } else {
            TypeHint::Unknown
        })
    }

    /// Consumes a return type, which may also be a type predicate: `x is T`,
    /// `this is T`, `asserts x`, `asserts x is T`, `asserts this`.
    pub(super) fn skip_return_type(&mut self) -> PResult<()> {
        self.typescript_only("type annotations")?;
        let subject = |kind: &TokenKind| matches!(kind, TokenKind::Ident(_) | TokenKind::This);
        if self.at_ident("asserts") && subject(self.peek_nth(1)) && !self.nth_newline(1) {
            self.advance_by(2);
            if self.at_ident("is") && !self.newline_before() {
                self.advance();
                self.skip_type()?;
            }
            return Ok(());
        }
        if subject(self.peek()) && self.peek_nth(1).is_ident_named("is") && !self.nth_newline(1) {
            self.advance_by(2);
            return self.skip_type();
        }
        self.skip_type()
    }

    // ── Types ───────────────────────────────────────────────────────────────

    /// Consumes a complete type, conditional types included.
    pub(super) fn skip_type(&mut self) -> PResult<()> {
        self.skip_type_inner(true)
    }

    /// Consumes a type; `allow_conditional` is false in the `extends` clause of a
    /// conditional type, where `infer X extends Y ? …` must not nest.
    fn skip_type_inner(&mut self, allow_conditional: bool) -> PResult<()> {
        if self.is_start_of_function_type() {
            if self.at(&TokenKind::LParen) {
                let checkpoint = self.checkpoint();
                if self.skip_function_type().is_ok() {
                    return Ok(());
                }
                self.rewind(checkpoint);
            } else {
                return self.skip_function_type();
            }
        }
        self.skip_union_type(allow_conditional)?;
        if allow_conditional && self.at(&TokenKind::Extends) && !self.newline_before() {
            self.advance();
            self.skip_type_inner(false)?;
            self.expect(&TokenKind::Question)?;
            self.skip_type()?;
            self.expect(&TokenKind::Colon)?;
            self.skip_type()?;
        }
        Ok(())
    }

    fn is_start_of_function_type(&self) -> bool {
        match self.peek() {
            TokenKind::Lt | TokenKind::New => true,
            TokenKind::Ident(name) => &**name == "abstract" && self.peek_nth(1) == &TokenKind::New,
            TokenKind::LParen => skip_balanced(self.tokens, self.pos)
                .is_some_and(|end| self.tokens[end].kind == TokenKind::Arrow),
            _ => false,
        }
    }

    /// `(params) => R`, `<T>(params) => R`, `new (params) => R`,
    /// `abstract new (params) => R`.
    fn skip_function_type(&mut self) -> PResult<()> {
        self.eat_ident("abstract");
        self.eat(&TokenKind::New);
        if self.at(&TokenKind::Lt) {
            self.skip_type_params()?;
        }
        self.parse_params(false)?;
        self.expect(&TokenKind::Arrow)?;
        self.skip_return_type()
    }

    fn skip_union_type(&mut self, allow_conditional: bool) -> PResult<()> {
        self.eat(&TokenKind::Pipe);
        self.skip_intersection_type(allow_conditional)?;
        while self.eat(&TokenKind::Pipe) {
            self.skip_intersection_type(allow_conditional)?;
        }
        Ok(())
    }

    fn skip_intersection_type(&mut self, allow_conditional: bool) -> PResult<()> {
        self.eat(&TokenKind::Amp);
        self.skip_type_operator(allow_conditional)?;
        while self.eat(&TokenKind::Amp) {
            self.skip_type_operator(allow_conditional)?;
        }
        Ok(())
    }

    /// `keyof T`, `unique symbol`, `readonly T[]`, `infer U [extends C]`, or a
    /// postfix type.
    fn skip_type_operator(&mut self, allow_conditional: bool) -> PResult<()> {
        let operator = ["keyof", "unique", "readonly"]
            .iter()
            .any(|name| self.at_ident(name));
        if operator && can_start_type(self.peek_nth(1)) {
            self.advance();
            return self.skip_type_operator(allow_conditional);
        }
        if self.at_ident("infer") && matches!(self.peek_nth(1), TokenKind::Ident(_)) {
            self.advance_by(2);
            if self.at(&TokenKind::Extends) && !self.newline_before() {
                // `infer U extends C` constrains `U`, unless this is the check type of
                // a nested conditional (`infer U extends C ? X : Y`).
                let checkpoint = self.checkpoint();
                self.advance();
                let constrained = self.skip_type_inner(false).is_ok()
                    && (!allow_conditional || !self.at(&TokenKind::Question));
                if !constrained {
                    self.rewind(checkpoint);
                }
            }
            return Ok(());
        }
        self.skip_postfix_type()
    }

    /// A primary type followed by `[]` / `[K]` suffixes.
    fn skip_postfix_type(&mut self) -> PResult<()> {
        self.skip_primary_type()?;
        while self.at(&TokenKind::LBracket) && !self.newline_before() {
            self.advance();
            if !self.eat(&TokenKind::RBracket) {
                self.skip_type()?;
                self.expect(&TokenKind::RBracket)?;
            }
        }
        Ok(())
    }

    fn skip_primary_type(&mut self) -> PResult<()> {
        match self.peek() {
            TokenKind::LParen => {
                self.advance();
                self.skip_type()?;
                self.expect(&TokenKind::RParen)?;
            }
            TokenKind::LBracket => self.skip_tuple_type()?,
            TokenKind::LBrace => self.skip_object_type()?,
            TokenKind::Typeof => {
                self.advance();
                if self.at(&TokenKind::Import) {
                    self.skip_import_type()?;
                } else {
                    self.skip_entity_name()?;
                    self.skip_optional_type_args();
                }
            }
            TokenKind::Import => self.skip_import_type()?,
            TokenKind::Str(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::BigInt(_)
            | TokenKind::True
            | TokenKind::False
            | TokenKind::Null
            | TokenKind::Void
            | TokenKind::This
            | TokenKind::TemplateNoSub(_) => self.advance(),
            TokenKind::Minus => {
                self.advance();
                if !matches!(
                    self.peek(),
                    TokenKind::Int(_) | TokenKind::Float(_) | TokenKind::BigInt(_)
                ) {
                    return Err(self.error_here(format!(
                        "expected numeric literal type, found {}",
                        self.peek()
                    )));
                }
                self.advance();
            }
            TokenKind::TemplateHead(_) => self.skip_template_literal_type()?,
            TokenKind::Ident(_) => {
                self.skip_entity_name()?;
                self.skip_optional_type_args();
            }
            _ if self.is_start_of_function_type() => self.skip_function_type()?,
            _ => return Err(self.error_here(format!("type expected, found {}", self.peek()))),
        }
        Ok(())
    }

    /// `A`, `A.B.C`: a possibly qualified name.
    fn skip_entity_name(&mut self) -> PResult<()> {
        self.identifier_name()?;
        while self.at(&TokenKind::Dot) {
            self.advance();
            self.identifier_name()?;
        }
        Ok(())
    }

    /// Type arguments after a type name, when they parse (`a as number < b` keeps
    /// the `<` as a comparison).
    fn skip_optional_type_args(&mut self) {
        if self.at(&TokenKind::Lt) && !self.newline_before() {
            let checkpoint = self.checkpoint();
            if self.skip_type_args().is_err() {
                self.rewind(checkpoint);
            }
        }
    }

    /// `import("m")`, `import("m").A.B<T>`.
    fn skip_import_type(&mut self) -> PResult<()> {
        self.expect(&TokenKind::Import)?;
        self.expect(&TokenKind::LParen)?;
        if !matches!(self.peek(), TokenKind::Str(_)) {
            return Err(self.error_here(format!("expected string literal, found {}", self.peek())));
        }
        self.advance();
        if self.eat(&TokenKind::Comma) && self.at(&TokenKind::LBrace) {
            let Some(end) = skip_balanced(self.tokens, self.pos) else {
                return Err(self.error_here("unterminated import type options"));
            };
            self.set_pos(end);
            self.eat(&TokenKind::Comma);
        }
        self.expect(&TokenKind::RParen)?;
        while self.eat(&TokenKind::Dot) {
            self.identifier_name()?;
        }
        self.skip_optional_type_args();
        Ok(())
    }

    /// `` `a${T}b` `` in type position.
    fn skip_template_literal_type(&mut self) -> PResult<()> {
        self.advance();
        loop {
            self.skip_type()?;
            match self.peek() {
                TokenKind::TemplateMiddle(_) => self.advance(),
                TokenKind::TemplateTail(_) => {
                    self.advance();
                    return Ok(());
                }
                _ => {
                    return Err(self.error_here(format!(
                        "expected `}}` in template literal type, found {}",
                        self.peek()
                    )));
                }
            }
        }
    }

    /// `[A, B?, ...C[]]`, `[name: A, opt?: B, ...rest: C[]]`.
    fn skip_tuple_type(&mut self) -> PResult<()> {
        self.expect(&TokenKind::LBracket)?;
        while !self.at(&TokenKind::RBracket) {
            self.eat(&TokenKind::Ellipsis);
            let named = self.peek().identifier_name().is_some()
                && match self.peek_nth(1) {
                    TokenKind::Colon => true,
                    TokenKind::Question => self.peek_nth(2) == &TokenKind::Colon,
                    _ => false,
                };
            if named {
                self.advance();
                self.eat(&TokenKind::Question);
                self.expect(&TokenKind::Colon)?;
            }
            self.skip_type()?;
            self.eat(&TokenKind::Question);
            if !self.at(&TokenKind::RBracket) {
                self.expect(&TokenKind::Comma)?;
            }
        }
        self.advance();
        Ok(())
    }

    /// An object type literal or interface body `{ … }`, mapped types included.
    pub(super) fn skip_object_type(&mut self) -> PResult<()> {
        self.expect(&TokenKind::LBrace)?;
        while !self.at(&TokenKind::RBrace) {
            self.skip_type_member()?;
            if !self.eat(&TokenKind::Semi)
                && !self.eat(&TokenKind::Comma)
                && !self.at(&TokenKind::RBrace)
                && !self.newline_before()
            {
                return Err(self.error_here(format!("expected `;`, found {}", self.peek())));
            }
        }
        self.advance();
        Ok(())
    }

    fn skip_type_member(&mut self) -> PResult<()> {
        // Call and construct signatures.
        if matches!(self.peek(), TokenKind::LParen | TokenKind::Lt) {
            return self.skip_signature_rest();
        }
        if self.at(&TokenKind::New) && matches!(self.peek_nth(1), TokenKind::LParen | TokenKind::Lt) {
            self.advance();
            return self.skip_signature_rest();
        }
        // Modifiers: `+readonly`, `-readonly`, `readonly`, `get`, `set`.
        if matches!(self.peek(), TokenKind::Plus | TokenKind::Minus)
            && self.peek_nth(1).is_ident_named("readonly")
        {
            self.advance();
        }
        while (self.at_ident("readonly") || self.at_ident("get") || self.at_ident("set"))
            && is_member_name_start(self.peek_nth(1))
        {
            self.advance();
        }
        if self.at(&TokenKind::LBracket) && self.peek_nth(1).identifier_name().is_some() {
            // Index signature `[k: K]: V`.
            if self.peek_nth(2) == &TokenKind::Colon {
                self.advance_by(2);
                self.parse_type_annotation()?;
                self.expect(&TokenKind::RBracket)?;
                if self.at(&TokenKind::Colon) {
                    self.parse_type_annotation()?;
                }
                return Ok(());
            }
            // Mapped type `[K in T as U]+?: V`.
            if self.peek_nth(2) == &TokenKind::In {
                self.advance_by(3);
                self.skip_type()?;
                if self.eat_ident("as") {
                    self.skip_type()?;
                }
                self.expect(&TokenKind::RBracket)?;
                if matches!(self.peek(), TokenKind::Plus | TokenKind::Minus) {
                    self.advance();
                    self.expect(&TokenKind::Question)?;
                } else {
                    self.eat(&TokenKind::Question);
                }
                if self.at(&TokenKind::Colon) {
                    self.parse_type_annotation()?;
                }
                return Ok(());
            }
        }
        // Property and method signatures.
        match self.peek() {
            TokenKind::Str(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::BigInt(_)
            | TokenKind::PrivateIdent(_) => self.advance(),
            TokenKind::LBracket => {
                self.advance();
                self.with_in(true, Self::parse_assignment)?;
                self.expect(&TokenKind::RBracket)?;
            }
            kind if kind.identifier_name().is_some() => self.advance(),
            _ => {
                return Err(self.error_here(format!("property name expected, found {}", self.peek())));
            }
        }
        self.eat(&TokenKind::Question);
        if matches!(self.peek(), TokenKind::LParen | TokenKind::Lt) {
            self.skip_signature_rest()
        } else if self.at(&TokenKind::Colon) {
            self.parse_type_annotation().map(drop)
        } else {
            Ok(())
        }
    }

    /// `<T>(params): R` of a call, construct or method signature.
    fn skip_signature_rest(&mut self) -> PResult<()> {
        if self.at(&TokenKind::Lt) {
            self.skip_type_params()?;
        }
        self.parse_params(false)?;
        if self.eat(&TokenKind::Colon) {
            self.skip_return_type()?;
        }
        Ok(())
    }

    // ── Type parameters & arguments ─────────────────────────────────────────

    /// `<in out T extends U = D, const K>`.
    pub(super) fn skip_type_params(&mut self) -> PResult<()> {
        self.typescript_only("type parameter declarations")?;
        self.expect(&TokenKind::Lt)?;
        if self.at(&TokenKind::Gt) {
            return Err(self.error_here("type parameter list cannot be empty"));
        }
        while !self.at(&TokenKind::Gt) {
            loop {
                let modifier = matches!(self.peek(), TokenKind::Const | TokenKind::In)
                    || self.at_ident("out");
                let followed_by_name = matches!(
                    self.peek_nth(1),
                    TokenKind::Ident(_) | TokenKind::In | TokenKind::Const
                );
                if !(modifier && followed_by_name) {
                    break;
                }
                self.advance();
            }
            self.binding_ident()?;
            if self.eat(&TokenKind::Extends) {
                self.skip_type()?;
            }
            if self.eat(&TokenKind::Eq) {
                self.skip_type()?;
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::Gt)?;
        Ok(())
    }

    /// `<A, B<C>>`. Every `>` is its own token, so nested lists close one at a time.
    pub(super) fn skip_type_args(&mut self) -> PResult<()> {
        self.typescript_only("type arguments")?;
        self.expect(&TokenKind::Lt)?;
        if self.at(&TokenKind::Gt) {
            return Err(self.error_here("type argument list cannot be empty"));
        }
        loop {
            self.skip_type()?;
            if !self.eat(&TokenKind::Comma) || self.at(&TokenKind::Gt) {
                break;
            }
        }
        self.expect(&TokenKind::Gt)?;
        Ok(())
    }

    /// In an expression at `<`: consumes type arguments when they parse and the
    /// next token makes them type arguments (a call `f<T>(x)`, a tagged template,
    /// or an instantiation expression `f<T>;`), as the `TypeScript` compiler
    /// decides. Otherwise, and always in `JavaScript`, consumes nothing and the `<` is a
    /// comparison.
    pub(super) fn try_skip_type_args_in_expr(&mut self) -> bool {
        if !self.is_typescript() || !self.at(&TokenKind::Lt) {
            return false;
        }
        let checkpoint = self.checkpoint();
        if self.skip_type_args().is_ok() && self.can_follow_type_args() {
            true
        } else {
            self.rewind(checkpoint);
            false
        }
    }

    fn can_follow_type_args(&self) -> bool {
        let close = &self.tokens[self.pos - 1];
        let next = self.current();
        // `a < b >= c`, `a < b >> c`: the `>` belongs to a compound operator.
        if next.span.start == close.span.end && matches!(next.kind, TokenKind::Gt | TokenKind::Eq) {
            return false;
        }
        match &next.kind {
            TokenKind::LParen | TokenKind::TemplateNoSub(_) | TokenKind::TemplateHead(_) => true,
            TokenKind::Lt | TokenKind::Gt | TokenKind::Plus | TokenKind::Minus => false,
            kind => next.has_newline_before || is_binary_operator(kind) || !is_start_of_expression(kind),
        }
    }

    // ── Declarations ────────────────────────────────────────────────────────

    /// `interface I<T> extends A, B<T> { … }` (at `interface`).
    pub(super) fn skip_interface(&mut self) -> PResult<()> {
        self.typescript_only("interface declarations")?;
        self.advance();
        self.binding_ident()?;
        if self.at(&TokenKind::Lt) {
            self.skip_type_params()?;
        }
        if self.eat(&TokenKind::Extends) {
            loop {
                self.skip_entity_name()?;
                self.skip_optional_type_args();
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.skip_object_type()
    }

    /// `type A<T> = …;` (at `type`).
    pub(super) fn skip_type_alias(&mut self) -> PResult<()> {
        self.typescript_only("type aliases")?;
        self.advance();
        self.binding_ident()?;
        if self.at(&TokenKind::Lt) {
            self.skip_type_params()?;
        }
        self.expect(&TokenKind::Eq)?;
        self.skip_type()?;
        self.expect_semi()
    }

    /// `implements A, B<T>` (at `implements`).
    pub(super) fn skip_implements(&mut self) -> PResult<()> {
        self.typescript_only("`implements` clauses")?;
        self.advance();
        loop {
            self.skip_entity_name()?;
            self.skip_optional_type_args();
            if !self.eat(&TokenKind::Comma) {
                return Ok(());
            }
        }
    }
}

//! Numeric constants, string escapes, and f/t-string replacement fields.

use core::hint::cold_path;
use std::borrow::Cow;
use std::cell::Cell;
use std::mem;

use unicode::lookup;

use crate::ast::{Ast, ConstantKind, Conversion, Expr, ExprId, PyStr, PyString};
use crate::token::{Keyword, Span, TokenKind};
use crate::{CompileWarning, SyntaxError};

use super::{PResult, Parser, is_generic};

#[derive(Clone, Copy, PartialEq, Eq)]
enum StringFamily {
    Text,
    Bytes,
    Template,
}

#[derive(Clone, Copy)]
struct Prefix {
    raw: bool,
    bytes: bool,
    kind: ConstantKind,
    body_start: usize,
    quote_len: usize,
}

impl Prefix {
    fn parse(text: &str) -> Self {
        let bytes = text.as_bytes();
        let quote = bytes
            .iter()
            .position(|&byte| matches!(byte, b'\'' | b'"'))
            .unwrap_or(0);
        let prefix = &bytes[..quote];
        let quote_len = if bytes
            .get(quote..quote + 3)
            .is_some_and(|part| part == b"'''" || part == b"\"\"\"")
        {
            3
        } else {
            1
        };
        Self {
            raw: prefix.iter().any(|byte| byte.eq_ignore_ascii_case(&b'r')),
            bytes: prefix.iter().any(|byte| byte.eq_ignore_ascii_case(&b'b')),
            // CPython retains only a lowercase `u`, not the equivalent `U`.
            kind: if prefix == b"u" {
                ConstantKind::U
            } else {
                ConstantKind::Plain
            },
            body_start: quote + quote_len,
            quote_len,
        }
    }
}

#[derive(Default)]
struct PendingText {
    text: PyString,
    span: Option<Span>,
    kind: Option<ConstantKind>,
}

impl PendingText {
    const fn include(&mut self, span: Span, kind: ConstantKind) {
        if let Some(previous) = &mut self.span {
            previous.hi = span.hi;
        } else {
            self.span = Some(span);
            self.kind = Some(kind);
        }
    }

    fn flush(&mut self, ast: &mut Ast) {
        if !self.text.as_py_str().is_empty() {
            let value = ast.const_str(self.text.as_py_str());
            let span = self.span.expect("nonempty literal has a source span");
            let kind = self.kind.unwrap_or(ConstantKind::Plain);
            let node = ast.new_expr(Expr::Constant { value, kind }, span);
            ast.push(node);
        }
        self.text.clear();
        self.span = None;
        self.kind = None;
    }
}

impl<'src> Parser<'src> {
    /// Parse a numeric token into an exact integer, float, or imaginary constant.
    pub(super) fn number(&mut self) -> PResult<ExprId> {
        let token = self.expect(TokenKind::Number)?;
        let spelling = self.text(token.span);
        self.number_keyword_warning(token.span, spelling);
        let cleaned = if spelling.contains('_') {
            Cow::Owned(spelling.replace('_', ""))
        } else {
            Cow::Borrowed(spelling)
        };
        let imaginary = cleaned.ends_with(['j', 'J']);
        let digits = if imaginary {
            &cleaned[..cleaned.len() - 1]
        } else {
            &cleaned
        };
        let radix = if digits.starts_with("0x") || digits.starts_with("0X") {
            16
        } else if digits.starts_with("0o") || digits.starts_with("0O") {
            8
        } else if digits.starts_with("0b") || digits.starts_with("0B") {
            2
        } else {
            10
        };
        let value = if radix == 10 && (imaginary || digits.contains(['.', 'e', 'E'])) {
            let number = digits
                .parse::<f64>()
                .map_err(|_| self.error(token.span, "invalid numeric literal"))?;
            if imaginary {
                self.ast.const_complex(number)
            } else {
                self.ast.const_float(number)
            }
        } else {
            if imaginary {
                cold_path();
                return Err(self.error(token.span, "invalid imaginary literal"));
            }
            let (original, digits) = if radix == 10 {
                (spelling, digits)
            } else {
                (&spelling[2..], &digits[2..])
            };
            if !valid_integer_digits(original, radix) {
                cold_path();
                return Err(self.error(token.span, "invalid integer literal"));
            }
            if radix == 10 {
                if digits.bytes().any(|byte| byte != b'0')
                    && let Some(message) = crate::int_literal_too_long(digits.len())
                {
                    cold_path();
                    return Err(self.error(token.span, &message));
                }
                if digits.starts_with('0') && digits.bytes().any(|byte| byte != b'0') {
                    cold_path();
                    return Err(self.error(
                        token.span,
                        "leading zeros in decimal integer literals are not permitted",
                    ));
                }
            }
            self.ast.const_int_digits(radix, digits.as_bytes())
        };
        Ok(self.ast.new_expr(
            Expr::Constant {
                value,
                kind: ConstantKind::Plain,
            },
            token.span,
        ))
    }

    /// Parse implicit concatenation of string, bytes, f-string, or t-string tokens.
    /// `strings`: one literal or an implicit concatenation of literals.
    ///
    /// The escape warnings of plain string parts are issued when the whole group has parsed,
    /// after those of format specifications, as CPython decodes them in the group's action.
    pub(super) fn strings(&mut self) -> PResult<ExprId> {
        let outer = mem::take(&mut self.deferred);
        let result = self.string_group();
        let group = mem::replace(&mut self.deferred, outer);
        if result.is_ok() {
            for warning in group {
                self.warn(warning);
            }
        }
        result
    }

    fn string_group(&mut self) -> PResult<ExprId> {
        let first = self.peek();
        if first.kind == TokenKind::String && !is_string_start(self.nth(1).kind) {
            let text = self.text(first.span);
            let prefix = Prefix::parse(text);
            let body = &text[prefix.body_start..text.len() - prefix.quote_len];
            if prefix.raw || !body.contains('\\') {
                if prefix.bytes && !body.is_ascii() {
                    return Err(self.error(
                        first.span,
                        "bytes can only contain ASCII literal characters",
                    ));
                }
                self.bump();
                let value = if prefix.bytes {
                    self.ast.const_bytes(body.as_bytes())
                } else {
                    self.ast.const_str(PyStr::new(body))
                };
                return Ok(self.ast.new_expr(
                    Expr::Constant {
                        value,
                        kind: prefix.kind,
                    },
                    first.span,
                ));
            }
        }
        let family = self.string_family();
        let first_kind = if first.kind == TokenKind::String {
            Prefix::parse(self.text(first.span)).kind
        } else {
            ConstantKind::Plain
        };
        let values = self.ast.begin::<ExprId>();
        let mut pending = PendingText::default();
        let mut bytes = Vec::new();
        let mut formatted = false;
        let mut mixing_error = None;
        while is_string_start(self.peek().kind) {
            let next_family = self.string_family();
            if next_family != family && mixing_error.is_none() {
                mixing_error = Some(
                    if family == StringFamily::Template || next_family == StringFamily::Template {
                        StringFamily::Template
                    } else {
                        StringFamily::Bytes
                    },
                );
            }
            if self.at(TokenKind::String) {
                let token = self.bump();
                let text = self.text(token.span);
                let prefix = Prefix::parse(text);
                let body = &text[prefix.body_start..text.len() - prefix.quote_len];
                let target = if prefix.bytes {
                    DecodeTarget::Bytes(&mut bytes)
                } else {
                    pending.include(token.span, prefix.kind);
                    DecodeTarget::Text(&mut pending.text)
                };
                let escapes = decode_literal(
                    body,
                    DecodeMode {
                        raw: prefix.raw,
                        braces: false,
                    },
                    target,
                )
                .map_err(|message| self.error(token.span, &message))?;
                if escapes.named {
                    self.note_named_escape(token.span);
                }
                if let Some(escape) = escapes.invalid {
                    let body_lo = token.span.lo + prefix.body_start as u32;
                    // CPython locates the error from the token start plus its leading quotes,
                    // so a prefix (`b'…'`, `u'…'`) shifts it left by the prefix and quote.
                    let shift = if prefix.body_start > prefix.quote_len {
                        prefix.body_start as u32
                    } else {
                        0
                    };
                    self.escape_warning(body_lo, body, escape, shift, true);
                }
            } else {
                formatted = true;
                self.interpolated_string(&mut pending)?;
            }
        }
        let span = self.span_from(first.span.lo);
        if let Some(mixing_error) = mixing_error {
            return Err(if mixing_error == StringFamily::Template {
                self.error(
                    first.span,
                    "cannot mix t-string literals with string or bytes literals",
                )
            } else {
                // Concatenation is checked after every component has parsed;
                // bytes mixing uses the end line of the complete run.
                self.error(
                    Span::empty(span.hi),
                    "cannot mix bytes and nonbytes literals",
                )
            });
        }
        if formatted {
            pending.flush(&mut self.ast);
            let values = self.ast.end(values);
            let expr = if family == StringFamily::Template {
                Expr::TemplateStr { values }
            } else {
                Expr::JoinedStr { values }
            };
            Ok(self.ast.new_expr(expr, span))
        } else {
            let _ = self.ast.end(values);
            let value = if family == StringFamily::Bytes {
                self.ast.const_bytes(&bytes)
            } else {
                self.ast.const_str(pending.text.as_py_str())
            };
            Ok(self.ast.new_expr(
                Expr::Constant {
                    value,
                    kind: first_kind,
                },
                span,
            ))
        }
    }

    fn string_family(&self) -> StringFamily {
        match self.peek().kind {
            TokenKind::TstringStart => StringFamily::Template,
            TokenKind::String if Prefix::parse(self.text(self.peek().span)).bytes => {
                StringFamily::Bytes
            }
            _ => StringFamily::Text,
        }
    }

    fn interpolated_string(&mut self, pending: &mut PendingText) -> PResult<()> {
        let start = self.bump();
        let template = start.kind == TokenKind::TstringStart;
        let prefix = Prefix::parse(self.text(start.span));
        let (middle, end) = if template {
            (TokenKind::TstringMiddle, TokenKind::TstringEnd)
        } else {
            (TokenKind::FstringMiddle, TokenKind::FstringEnd)
        };
        let mode = FieldMode {
            template,
            raw: prefix.raw,
            depth: 0,
            prefix: if template { 't' } else { 'f' },
        };
        while !self.at(end) {
            if self.at(middle) {
                self.string_middle(pending, mode, true)?;
            } else if self.at(TokenKind::Lbrace) {
                self.replacement_field(pending, mode)?;
            } else {
                return Err(self.error_here("expecting a replacement field or the end of a string"));
            }
        }
        self.expect(end)?;
        Ok(())
    }

    /// An f-string or t-string middle; `defer` for a part of the string itself (decoded
    /// with the group), not of a format specification.
    fn string_middle(
        &mut self,
        pending: &mut PendingText,
        mode: FieldMode,
        defer: bool,
    ) -> PResult<()> {
        let token = self.bump();
        pending.include(token.span, ConstantKind::Plain);
        let text = self.text(token.span);
        if !mode.raw {
            self.brace_escape_warning(token.span, text);
        }
        let escapes = decode_literal(
            text,
            DecodeMode {
                raw: mode.raw,
                braces: true,
            },
            DecodeTarget::Text(&mut pending.text),
        )
        // CPython reports decoding errors over the middle token.
        .map_err(|message| self.error(token.span, &message))?;
        if escapes.named {
            self.note_named_escape(token.span);
        }
        if let Some(escape) = escapes.invalid {
            self.escape_warning(token.span.lo, text, escape, 0, defer);
        }
        Ok(())
    }

    /// Records the literal at `span` as the parse's first with a `\N` escape (see
    /// [`take_named_escape`]).
    fn note_named_escape(&self, span: Span) {
        if NAMED_ESCAPE.get().is_none() {
            NAMED_ESCAPE.set(Some((self.offset_line(span.lo), span)));
        }
    }

    /// The tokenizer's warning for a backslash right before a replacement field's brace
    /// (`f'\{x}'`), issued while tokenizing (`_PyTokenizer_warn_invalid_escape_sequence`).
    fn brace_escape_warning(&mut self, span: Span, text: &str) {
        let trailing = text.bytes().rev().take_while(|&byte| byte == b'\\').count();
        let next = self.src.as_bytes().get(span.hi as usize).copied();
        let Some(brace @ (b'{' | b'}')) = next else {
            return;
        };
        if trailing % 2 == 0 {
            return;
        }
        let brace = char::from(brace);
        let line = self.ast.line(span.hi);
        let mut warning = CompileWarning::new(
            format!(
                "\"\\{brace}\" is an invalid escape sequence. Such sequences will not work in the future. Did you mean \"\\\\{brace}\"? A raw string is also an option."
            ),
            line,
            Span::empty(span.hi),
            true,
        );
        warning.error.message = format!(
            "\"\\{brace}\" is an invalid escape sequence. Did you mean \"\\\\{brace}\"? A raw string is also an option."
        )
        .into();
        warning.escape = true;
        self.warn(warning);
    }

    /// CPython's tokenizer warns when a number touches one of the keywords it may be
    /// followed by (`1if x else y`: `verify_end_of_number`).
    fn number_keyword_warning(&mut self, span: Span, spelling: &str) {
        let next = self.peek();
        if next.span.lo != span.hi
            || !matches!(
                next.keyword,
                Some(
                    Keyword::And
                        | Keyword::Else
                        | Keyword::For
                        | Keyword::If
                        | Keyword::In
                        | Keyword::Is
                        | Keyword::Not
                        | Keyword::Or
                )
            )
        {
            return;
        }
        // A number touching a keyword is rare in any source.
        cold_path();
        let lower = spelling.to_ascii_lowercase();
        let kind = if lower.starts_with("0x") {
            "hexadecimal"
        } else if lower.starts_with("0o") {
            "octal"
        } else if lower.starts_with("0b") {
            "binary"
        } else if lower.ends_with('j') {
            "imaginary"
        } else {
            "decimal"
        };
        let line = self.ast.line(span.lo);
        let at = span.hi.saturating_sub(1);
        self.warn(CompileWarning::new(
            format!("invalid {kind} literal"),
            line,
            Span::empty(at),
            true,
        ));
    }

    /// The `SyntaxWarning` for the first invalid escape sequence of a literal whose
    /// undecoded `body` starts at source offset `body_lo` (`Parser/string_parser.c`).
    fn escape_warning(
        &mut self,
        body_lo: u32,
        body: &str,
        escape: InvalidEscape,
        shift: u32,
        defer: bool,
    ) {
        let at = body_lo + escape.at as u32;
        let line = self.ast.line(at);
        // `shift` applies only on the token's first line (`Parser/string_parser.c`).
        let error_at = if body[..escape.at].contains('\n') {
            at
        } else {
            at - shift
        };
        let after = &body.as_bytes()[escape.at + 1..];
        // CPython prints the escape's first byte with `%c` (or its three octal digits).
        let shown: String = if escape.octal {
            after.iter().take(3).map(|&byte| char::from(byte)).collect()
        } else {
            after
                .first()
                .map(|&byte| char::from(byte))
                .into_iter()
                .collect()
        };
        let kind = if escape.octal {
            "invalid octal escape sequence"
        } else {
            "invalid escape sequence"
        };
        let message = format!(
            "\"\\{shown}\" is an {kind}. Such sequences will not work in the future. Did you mean \"\\\\{shown}\"? A raw string is also an option."
        );
        let mut warning =
            CompileWarning::new(message, line, Span::new(error_at, error_at + 2), true);
        warning.error.message = format!(
            "\"\\{shown}\" is an {kind}. Did you mean \"\\\\{shown}\"? A raw string is also an option."
        )
        .into();
        warning.escape = true;
        if defer {
            self.deferred.push(warning);
        } else {
            self.warn(warning);
        }
    }

    fn replacement_field(&mut self, pending: &mut PendingText, mode: FieldMode) -> PResult<()> {
        let prefix = mode.prefix;
        let open = self.expect(TokenKind::Lbrace)?;
        if mode.depth >= 3 {
            return Err(self.error(
                open.span,
                &format!("{prefix}-string: expressions nested too deeply"),
            ));
        }
        if self.at_keyword(Keyword::Lambda)
            && let Some(error) = self.field_lambda(prefix)
        {
            return Err(error);
        }
        // invalid_fstring_replacement_field: '{' followed by '=', '!', ':' or '}'.
        let first = self.peek();
        let symbol = match first.kind {
            TokenKind::Equal => Some('='),
            TokenKind::Exclamation => Some('!'),
            TokenKind::Colon => Some(':'),
            TokenKind::Rbrace => Some('}'),
            _ => None,
        };
        if let Some(symbol) = symbol {
            return Err(self.error(
                first.span,
                &format!("{prefix}-string: valid expression required before '{symbol}'"),
            ));
        }
        let expression_start = self.pos;
        let parsed = if self.at_keyword(Keyword::Yield) {
            self.yield_expr()
        } else {
            self.star_expressions()
        };
        let value = match parsed {
            Ok(value) => value,
            Err(error) if is_generic(&error) => {
                return Err(self.invalid_field_expression(prefix, expression_start));
            }
            Err(error) => return Err(error),
        };
        if !matches!(
            self.peek().kind,
            TokenKind::Equal | TokenKind::Exclamation | TokenKind::Colon | TokenKind::Rbrace
        ) {
            let last = self.pos;
            if let Some(error) = self.field_lambda_in(prefix, expression_start, last) {
                return Err(error);
            }
            return Err(self.field_expression_end(prefix, value));
        }
        let expression_end = self.pos;
        let expression_span = Span::new(open.span.hi, self.peek().span.lo);
        let source = if mode.template {
            // CPython 3.15 keeps the source as written, up to the `=`, `!`, `:` or `}`.
            let text = self.literal_source(expression_span, expression_start, expression_end);
            Some(self.ast.const_str(PyStr::new(&text)))
        } else {
            None
        };
        let debug = self.eat(TokenKind::Equal).is_some();
        if debug
            && !matches!(
                self.peek().kind,
                TokenKind::Exclamation | TokenKind::Colon | TokenKind::Rbrace
            )
        {
            return Err(
                self.error_here(&format!("{prefix}-string: expecting '!', or ':', or '}}'"))
            );
        }
        if debug {
            let span = Span::new(open.span.hi, self.peek().span.lo);
            let text = self.literal_source(span, expression_start, self.pos);
            pending.include(span, ConstantKind::Plain);
            pending.text.push_str(&text);
        }
        pending.flush(&mut self.ast);
        let conversion = if let Some(bang) = self.eat(TokenKind::Exclamation) {
            let next = self.peek();
            if matches!(next.kind, TokenKind::Colon | TokenKind::Rbrace) {
                return Err(
                    self.error_here(&format!("{prefix}-string: missing conversion character"))
                );
            }
            if next.kind != TokenKind::Name || next.keyword.is_some_and(|kw| !kw.is_soft()) {
                return Err(
                    self.error_here(&format!("{prefix}-string: invalid conversion character"))
                );
            }
            let letter = self.bump();
            if bang.span.hi != letter.span.lo {
                return Err(self.error(
                    Span::new(bang.span.lo, letter.span.hi),
                    &format!(
                        "{prefix}-string: conversion type must come right after the exclamation mark"
                    ),
                ));
            }
            let conversion = match self.text(letter.span) {
                "s" => Conversion::Str,
                "r" => Conversion::Repr,
                "a" => Conversion::Ascii,
                name => {
                    return Err(self.error(
                        letter.span,
                        &format!(
                            "{prefix}-string: invalid conversion character '{name}': expected 's', 'r', or 'a'"
                        ),
                    ));
                }
            };
            if !matches!(self.peek().kind, TokenKind::Colon | TokenKind::Rbrace) {
                return Err(self.error_here(&format!("{prefix}-string: expecting ':' or '}}'")));
            }
            conversion
        } else if debug && !self.at(TokenKind::Colon) {
            Conversion::Repr
        } else {
            Conversion::None
        };
        let format_spec = if let Some(colon) = self.eat(TokenKind::Colon) {
            Some(self.format_spec(colon.span, mode)?)
        } else {
            None
        };
        self.expect(TokenKind::Rbrace)?;
        let expr = if let Some(source) = source {
            Expr::Interpolation {
                value,
                str: source,
                conversion,
                format_spec,
            }
        } else {
            Expr::FormattedValue {
                value,
                conversion,
                format_spec,
            }
        };
        let node = self.ast.new_expr(expr, self.span_from(open.span.lo));
        self.ast.push(node);
        Ok(())
    }

    /// `invalid_expression`'s `a='lambda' [lambda_params] b=':' &FSTRING_MIDDLE` with the
    /// current token on `lambda`: the lexer took the lambda's `:` for a format spec.
    fn field_lambda(&self, prefix: char) -> Option<SyntaxError> {
        let lambda = self.peek();
        let mut depth = 0_usize;
        for (index, token) in self.tokens.iter().enumerate().skip(self.pos + 1) {
            match token.kind {
                TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => depth += 1,
                TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace if depth > 0 => depth -= 1,
                TokenKind::Colon if depth == 0 => {
                    let next = self.tokens.get(index + 1).map(|token| token.kind);
                    return matches!(
                        next,
                        Some(
                            TokenKind::FstringMiddle
                                | TokenKind::TstringMiddle
                                | TokenKind::Rbrace
                        )
                    )
                    .then(|| {
                        self.error(
                            Span::new(lambda.span.lo, token.span.hi),
                            &format!(
                                "{prefix}-string: lambda expressions are not allowed without parentheses"
                            ),
                        )
                    });
                }
                TokenKind::Rpar
                | TokenKind::Rsqb
                | TokenKind::Rbrace
                | TokenKind::Newline
                | TokenKind::EndMarker => return None,
                _ => {}
            }
        }
        None
    }

    /// `invalid_expression`'s lambda alternative for a `lambda` among tokens `start..=last`
    /// of a field's expression (`{1, lambda:x}`); the cursor is restored.
    fn field_lambda_in(&mut self, prefix: char, start: usize, last: usize) -> Option<SyntaxError> {
        let pos = self.pos;
        let mut found = None;
        for index in start..=last.min(self.tokens.len() - 1) {
            // Only where the grammar parses an `expression` (not an operand: `{-lambda:x}`).
            let at_expression = index == start || {
                let before = self.tokens[index - 1];
                matches!(
                    before.kind,
                    TokenKind::Comma
                        | TokenKind::Lpar
                        | TokenKind::Lsqb
                        | TokenKind::Lbrace
                        | TokenKind::Equal
                        | TokenKind::ColonEqual
                ) || matches!(before.keyword, Some(Keyword::Else | Keyword::Yield))
            };
            if at_expression && self.tokens[index].keyword == Some(Keyword::Lambda) {
                self.pos = index;
                found = self.field_lambda(prefix);
                if found.is_some() {
                    break;
                }
            }
        }
        self.pos = pos;
        found
    }

    /// The error for a replacement field whose expression starting at token `start` failed
    /// to parse: CPython's PEG parser keeps the longest expression before the failure
    /// (`'{' annotated_rhs !('=' | '!' | ':' | '}')`), or reports `'{' !annotated_rhs`.
    fn invalid_field_expression(&mut self, prefix: char, start: usize) -> SyntaxError {
        let furthest = self.furthest.get();
        let limit = furthest.min(self.tokens.len() - 1);
        if let Some(error) = self.field_lambda_in(prefix, start, limit) {
            return error;
        }
        self.quiet += 1;
        let mut prefix_expression = None;
        for end in (start + 1..=limit).rev() {
            // Parse the tokens before `end` as if the field closed there.
            let saved = self.tokens[end];
            self.tokens[end].kind = TokenKind::Rbrace;
            self.tokens[end].keyword = None;
            self.pos = start;
            let parsed = if self.at_keyword(Keyword::Yield) {
                self.yield_expr()
            } else {
                self.star_expressions()
            };
            let complete = self.pos == end;
            self.tokens[end] = saved;
            // The expression must cover every token before `end` (an operator whose operand
            // failed may have been consumed without becoming part of it).
            if let Ok(value) = parsed
                && complete
                && (self.ast.span(value).hi >= self.tokens[end - 1].span.hi
                    || matches!(
                        self.tokens[end - 1].kind,
                        TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace
                    ))
            {
                prefix_expression = Some(value);
                break;
            }
        }
        self.quiet -= 1;
        self.furthest.set(furthest);
        if let Some(value) = prefix_expression {
            self.field_expression_end(prefix, value)
        } else {
            self.pos = start;
            self.error_here(&format!(
                "{prefix}-string: expecting a valid expression after '{{'"
            ))
        }
    }

    /// The error for the field expression `value` followed by the current token, which is
    /// none of `=`, `!`, `:` or `}`: a missing comma, else CPython's
    /// `f-string: expecting '=', or '!', or ':', or '}'`.
    fn field_expression_end(&mut self, prefix: char, value: ExprId) -> SyntaxError {
        let at = self.snapshot();
        if let Some(error) = self.missing_comma(value) {
            // CPython's rule looks at the token after the second expression; at the end of
            // the tokens before a lexical error, that raises the lexical error instead.
            let after = self
                .tokens
                .partition_point(|token| token.span.lo < error.span.hi);
            if self
                .tokens
                .get(after)
                .is_none_or(|token| token.kind == TokenKind::EndMarker)
            {
                self.furthest.set(self.tokens.len() - 1);
            }
            return error;
        }
        // The missing-comma probe may have consumed a unary operator (`f'{a + }'`).
        self.restore(at);
        self.error_here(&format!(
            "{prefix}-string: expecting '=', or '!', or ':', or '}}'"
        ))
    }

    fn format_spec(&mut self, colon: Span, mode: FieldMode) -> PResult<ExprId> {
        let values = self.ast.begin::<ExprId>();
        let mut pending = PendingText::default();
        while !self.at(TokenKind::Rbrace) {
            match self.peek().kind {
                TokenKind::FstringMiddle | TokenKind::TstringMiddle => {
                    self.string_middle(&mut pending, mode, false)?;
                }
                TokenKind::Lbrace => {
                    // Even a template's format spec contains FormattedValue nodes.
                    self.replacement_field(
                        &mut pending,
                        FieldMode {
                            template: false,
                            raw: mode.raw,
                            depth: mode.depth + 1,
                            prefix: mode.prefix,
                        },
                    )?;
                }
                _ => {
                    return Err(self.error_here(&format!(
                        "{}-string: expecting '}}', or format specs",
                        mode.prefix
                    )));
                }
            }
        }
        pending.flush(&mut self.ast);
        let values = self.ast.end(values);
        Ok(self
            .ast
            .new_expr(Expr::JoinedStr { values }, self.span_from(colon.lo)))
    }

    fn literal_source(&self, span: Span, first: usize, last: usize) -> Cow<'src, str> {
        let mut cursor = span.lo;
        let mut copied = span.lo;
        let mut result: Option<String> = None;
        let mut nested_strings = 0_u32;
        // Only gaps between tokens can contain comments. A nested f/t-string's
        // complete spelling survives, including comments in its own fields.
        for token in &self.tokens[first..last] {
            if nested_strings == 0 {
                strip_comment_gap(self.src, cursor, token.span.lo, &mut copied, &mut result);
            }
            match token.kind {
                TokenKind::FstringStart | TokenKind::TstringStart => nested_strings += 1,
                TokenKind::FstringEnd | TokenKind::TstringEnd => nested_strings -= 1,
                _ => {}
            }
            cursor = token.span.hi;
        }
        strip_comment_gap(self.src, cursor, span.hi, &mut copied, &mut result);
        if let Some(mut result) = result {
            result.push_str(&self.src[copied as usize..span.hi as usize]);
            Cow::Owned(result)
        } else {
            Cow::Borrowed(self.text(span))
        }
    }
}

#[derive(Clone, Copy)]
struct FieldMode {
    template: bool,
    raw: bool,
    depth: u8,
    /// The enclosing literal's letter for CPython's `f-string: …`/`t-string: …` messages.
    prefix: char,
}

#[derive(Clone, Copy)]
struct DecodeMode {
    raw: bool,
    braces: bool,
}

enum DecodeTarget<'a> {
    Text(&'a mut PyString),
    Bytes(&'a mut Vec<u8>),
}

impl DecodeTarget<'_> {
    fn push(&mut self, point: u32) {
        match self {
            Self::Text(text) => text.push_code_point(point),
            Self::Bytes(bytes) => bytes.push(point as u8),
        }
    }

    fn append(&mut self, source: &str) {
        match self {
            Self::Text(text) => text.push_str(source),
            Self::Bytes(bytes) => bytes.extend_from_slice(source.as_bytes()),
        }
    }
}

const fn is_string_start(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::String | TokenKind::FstringStart | TokenKind::TstringStart
    )
}

fn valid_integer_digits(mut digits: &str, radix: u32) -> bool {
    if radix != 10 {
        digits = digits.strip_prefix('_').unwrap_or(digits);
    }
    let mut needs_digit = true;
    for byte in digits.bytes() {
        if byte == b'_' {
            if needs_digit {
                cold_path();
                return false;
            }
            needs_digit = true;
        } else if char::from(byte).is_digit(radix) {
            needs_digit = false;
        } else {
            cold_path();
            return false;
        }
    }
    !needs_digit
}

fn strip_comment_gap(src: &str, lo: u32, hi: u32, copied: &mut u32, output: &mut Option<String>) {
    let mut cursor = lo as usize;
    let hi = hi as usize;
    while cursor < hi {
        if src.as_bytes()[cursor] == b'#' {
            let result = output.get_or_insert_with(String::new);
            result.push_str(&src[*copied as usize..cursor]);
            while cursor < hi && src.as_bytes()[cursor] != b'\n' {
                cursor += 1;
            }
            *copied = cursor as u32;
        } else {
            cursor += 1;
        }
    }
}

thread_local! {
    /// The line and span of the first literal the current parse decoded a `\N` escape in.
    static NAMED_ESCAPE: Cell<Option<(u32, Span)>> = const { Cell::new(None) };
}

/// Forgets the named escape of an earlier parse.
pub(super) fn reset_named_escape() {
    NAMED_ESCAPE.set(None);
}

/// The error CPython raises at the first literal of the last parse on this thread that
/// decoded a `\N` escape, when `unicodedata` cannot be imported; `None` when no literal
/// did.
///
/// CPython's escape decoder imports `unicodedata` at the first `\N` (it is then in
/// `sys.modules`); the caller of the parse does so with this.
pub fn take_named_escape() -> Option<SyntaxError> {
    NAMED_ESCAPE.take().map(|(line, span)| {
        SyntaxError::new(
            crate::SyntaxErrorKind::Syntax,
            "(unicode error) \\N escapes not supported (can't load unicodedata module)",
            line,
            span,
        )
    })
}

/// What decoding a literal body found besides its value.
#[derive(Clone, Copy)]
struct Escapes {
    /// The first invalid escape sequence.
    invalid: Option<InvalidEscape>,
    /// Whether the body has a `\N` escape.
    named: bool,
}

/// The first invalid escape sequence of a literal: its backslash's byte offset in the body,
/// and whether it is an octal escape above `\377`.
#[derive(Clone, Copy)]
struct InvalidEscape {
    at: usize,
    octal: bool,
}

/// Decodes a literal body into `target`, returning its first invalid escape sequence and
/// whether it has a `\N` escape.
fn decode_literal(
    text: &str,
    mode: DecodeMode,
    mut target: DecodeTarget<'_>,
) -> Result<Escapes, String> {
    let mut invalid = None;
    let mut named = false;
    let bytes_literal = matches!(&target, DecodeTarget::Bytes(_));
    if bytes_literal && !text.is_ascii() {
        return Err("bytes can only contain ASCII literal characters".to_owned());
    }
    // CPython's messages: `unicode_escape` decoding errors over the body (each non-ASCII
    // character counted as its 10-byte `\U` spelling), and `bytes` escape errors.
    let unicode_error = |start: usize, end: usize, reason: &str| {
        format!(
            "(unicode error) 'unicodeescape' codec can't decode bytes in position {}-{}: {reason}",
            escape_position(text, start),
            escape_position(text, end)
        )
    };
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if mode.braces && matches!(byte, b'{' | b'}') && bytes.get(index + 1) == Some(&byte) {
            target.push(u32::from(byte));
            index += 2;
        } else if byte != b'\\' || mode.raw {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (!mode.braces || !matches!(bytes[index], b'{' | b'}'))
                && (mode.raw || bytes[index] != b'\\')
            {
                index += 1;
            }
            // The run ends only at ASCII punctuation, hence UTF-8 boundaries.
            target.append(&text[start..index]);
        } else {
            let backslash = index;
            index += 1;
            let Some(&escape) = bytes.get(index) else {
                target.push(u32::from(b'\\'));
                break;
            };
            index += 1;
            let point = match escape {
                b'\n' => continue,
                b'\\' | b'\'' | b'"' => u32::from(escape),
                b'a' => 7,
                b'b' => 8,
                b'f' => 12,
                b'n' => 10,
                b'r' => 13,
                b't' => 9,
                b'v' => 11,
                b'0'..=b'7' => {
                    let mut point = u32::from(escape - b'0');
                    for _ in 0..2 {
                        if let Some(digit @ b'0'..=b'7') = bytes.get(index).copied() {
                            point = point * 8 + u32::from(digit - b'0');
                            index += 1;
                        } else {
                            break;
                        }
                    }
                    if point > 0o377 {
                        invalid.get_or_insert(InvalidEscape {
                            at: backslash,
                            octal: true,
                        });
                    }
                    point
                }
                b'x' if bytes_literal => hex_escape(bytes, &mut index, 2).ok_or_else(|| {
                    format!("(value error) invalid \\x escape at position {backslash}")
                })?,
                b'x' | b'u' | b'U' if !bytes_literal => {
                    let (length, reason) = match escape {
                        b'x' => (2, "truncated \\xXX escape"),
                        b'u' => (4, "truncated \\uXXXX escape"),
                        _ => (8, "truncated \\UXXXXXXXX escape"),
                    };
                    hex_escape(bytes, &mut index, length)
                        .ok_or_else(|| unicode_error(backslash, index - 1, reason))?
                }
                b'N' if !bytes_literal => {
                    named = true;
                    let malformed = "malformed \\N character escape";
                    if bytes.get(index) != Some(&b'{') {
                        return Err(unicode_error(backslash, index - 1, malformed));
                    }
                    index += 1;
                    let start = index;
                    while index < bytes.len() && bytes[index] != b'}' {
                        index += 1;
                    }
                    if index == bytes.len() {
                        return Err(unicode_error(backslash, index - 1, malformed));
                    }
                    let name = &text[start..index];
                    index += 1;
                    lookup(name).ok_or_else(|| {
                        unicode_error(backslash, index - 1, "unknown Unicode character name")
                    })?
                }
                _ => {
                    // Invalid escapes are SyntaxWarnings, not syntax errors. Leave the
                    // following character to brace collapsing.
                    invalid.get_or_insert(InvalidEscape {
                        at: backslash,
                        octal: false,
                    });
                    target.push(u32::from(b'\\'));
                    index -= 1;
                    continue;
                }
            };
            if point > 0x10_ffff {
                return Err(unicode_error(
                    backslash,
                    index - 1,
                    "illegal Unicode character",
                ));
            }
            target.push(point);
        }
    }
    Ok(Escapes { invalid, named })
}

/// `length` hex digits at `index` (advanced past those read); `None` at the first non-digit.
fn hex_escape(bytes: &[u8], index: &mut usize, length: usize) -> Option<u32> {
    let mut point = 0;
    for _ in 0..length {
        let digit = bytes
            .get(*index)
            .and_then(|byte| char::from(*byte).to_digit(16))?;
        point = (point << 4) | digit;
        *index += 1;
    }
    Some(point)
}

/// The position of byte `at` of `text` in the buffer CPython's `unicode_escape` decoder
/// reads: non-ASCII characters are spelt `\UXXXXXXXX` there.
fn escape_position(text: &str, at: usize) -> usize {
    text[..at]
        .chars()
        .map(|ch| if ch.is_ascii() { 1 } else { 10 })
        .sum()
}

#[cfg(test)]
mod tests {
    use crate::dump::{DumpKind, dump};

    #[test]
    fn unicode_escapes() {
        let source = r#""\a\b\f\n\r\t\v\\\'\"\0\123\377\400\777\x41\u03bb\ud800\udfff\U0001f40d\N{SNOWMAN}\N{EM DASH}\N{GREEK SMALL LETTER LAMDA}\N{LATIN CAPITAL LETTER A}\N{LATIN CAPITAL LETTER P}\N{SNAKE}\N{ZWJ}\q\8""#;
        assert_eq!(
            dump(DumpKind::Ast, source.as_bytes()),
            r#"Module
  body[0]: Expr
    value: Constant
      value: str "\u{7}\u{8}\u{c}\u{a}\u{d}\u{9}\u{b}\\'\"\u{0}S\u{ff}\u{100}\u{1ff}A\u{3bb}\u{d800}\u{dfff}\u{1f40d}\u{2603}\u{2014}\u{3bb}AP\u{1f40d}\u{200d}\\q\\8"
      kind: None
  type_ignores: []
"#
        );
    }

    #[test]
    fn unicode_character_names_and_aliases() {
        let source = r#""\N{CJK UNIFIED IDEOGRAPH-4E00}\N{HANGUL SYLLABLE GA}\N{LINE FEED}\N{latin small letter sharp s}""#;
        assert_eq!(
            dump(DumpKind::AstPos, source.as_bytes()),
            r#"Module
  body[0]: Expr @1:0-1:97
    value: Constant @1:0-1:97
      value: str "\u{4e00}\u{ac00}\u{a}\u{df}"
      kind: None
  type_ignores: []
"#
        );
    }

    #[test]
    fn unicode_name_errors() {
        for (source, expected) in [
            (r#""\N{KEYCAP NUMBER SIGN}""#, "SyntaxError line=1\n"),
            (
                r#""\N{LATIN SMALL LETTER A WITH MACRON AND GRAVE}""#,
                "SyntaxError line=1\n",
            ),
            (r#""\N{NOT A CHARACTER}""#, "SyntaxError line=1\n"),
            (
                "'''first\n\\N{NOT A CHARACTER}\nlast'''",
                "SyntaxError line=1\n",
            ),
            (
                "f'''first\n\\N{NOT A CHARACTER}\nlast'''",
                "SyntaxError line=1\n",
            ),
            (
                "t'''first\n\\N{NOT A CHARACTER}\nlast'''",
                "SyntaxError line=1\n",
            ),
            (
                "f'''first\n\\N{KEYCAP NUMBER SIGN}\nlast'''",
                "SyntaxError line=1\n",
            ),
            (
                "t'''first\n\\N{LATIN SMALL LETTER A WITH MACRON AND GRAVE}\nlast'''",
                "SyntaxError line=1\n",
            ),
        ] {
            assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected, "{source}");
        }
    }

    #[test]
    fn bytes_escapes() {
        let source =
            r#"b"\a\b\f\n\r\t\v\\\'\"\0\123\377\400\777\x41\u03bb\U0001f40d\N{SNOWMAN}\q\8""#;
        assert_eq!(
            dump(DumpKind::Ast, source.as_bytes()),
            r#"Module
  body[0]: Expr
    value: Constant
      value: bytes "\u{7}\u{8}\u{c}\u{a}\u{d}\u{9}\u{b}\\'\"\u{0}S\u{ff}\u{0}\u{ff}A\\u03bb\\U0001f40d\\N{SNOWMAN}\\q\\8"
      kind: None
  type_ignores: []
"#
        );
    }

    #[test]
    fn line_continuations() {
        let source = "'a\\\nb'\nb'c\\\nd'\nf'e\\\nf{x}'\n";
        assert_eq!(
            dump(DumpKind::AstPos, source.as_bytes()),
            r#"Module
  body[0]: Expr @1:0-2:2
    value: Constant @1:0-2:2
      value: str "ab"
      kind: None
  body[1]: Expr @3:0-4:2
    value: Constant @3:0-4:2
      value: bytes "cd"
      kind: None
  body[2]: Expr @5:0-6:5
    value: JoinedStr @5:0-6:5
      values[0]: Constant @5:2-6:1
        value: str "ef"
        kind: None
      values[1]: FormattedValue @6:1-6:4
        value: Name @6:2-6:3
          id: "x"
          ctx: Load
        conversion: -1
        format_spec: None
  type_ignores: []
"#
        );
    }

    #[test]
    fn prefix_case_combinations() {
        for (prefixes, constant, kind) in [
            (&["r", "R"][..], r#"str "\\n""#, "None"),
            (&["u"][..], r#"str "\u{a}""#, "\"u\""),
            (&["U"][..], r#"str "\u{a}""#, "None"),
            (&["b", "B"][..], r#"bytes "\u{a}""#, "None"),
            (
                &["br", "bR", "Br", "BR", "rb", "rB", "Rb", "RB"][..],
                r#"bytes "\\n""#,
                "None",
            ),
        ] {
            for prefix in prefixes {
                let source = format!("{prefix}\"\\n\"\n");
                let expected = format!(
                    "Module\n  body[0]: Expr\n    value: Constant\n      value: {constant}\n      kind: {kind}\n  type_ignores: []\n"
                );
                assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected, "{prefix}");
            }
        }
        for (prefixes, node, constant) in [
            (&["f", "F"][..], "JoinedStr", r#"str "\u{a}""#),
            (
                &["fr", "fR", "Fr", "FR", "rf", "rF", "Rf", "RF"][..],
                "JoinedStr",
                r#"str "\\n""#,
            ),
            (&["t", "T"][..], "TemplateStr", r#"str "\u{a}""#),
            (
                &["tr", "tR", "Tr", "TR", "rt", "rT", "Rt", "RT"][..],
                "TemplateStr",
                r#"str "\\n""#,
            ),
        ] {
            for prefix in prefixes {
                let source = format!("{prefix}\"\\n\"\n");
                let expected = format!(
                    "Module\n  body[0]: Expr\n    value: {node}\n      values[0]: Constant\n        value: {constant}\n        kind: None\n  type_ignores: []\n"
                );
                assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected, "{prefix}");
            }
        }
    }

    #[test]
    fn implicit_concatenation_positions() {
        let source = "(u\"a\"\n f\"b{x}c\" \"d\")\nf\"{x}\" u\"\" f\"b\"\nf\"a\" \"\"\nf\"\" \"\"\nU\"a\" u\"b\"\n";
        assert_eq!(
            dump(DumpKind::AstPos, source.as_bytes()),
            r#"Module
  body[0]: Expr @1:0-2:14
    value: JoinedStr @1:1-2:13
      values[0]: Constant @1:1-2:4
        value: str "ab"
        kind: "u"
      values[1]: FormattedValue @2:4-2:7
        value: Name @2:5-2:6
          id: "x"
          ctx: Load
        conversion: -1
        format_spec: None
      values[2]: Constant @2:7-2:13
        value: str "cd"
        kind: None
  body[1]: Expr @3:0-3:15
    value: JoinedStr @3:0-3:15
      values[0]: FormattedValue @3:2-3:5
        value: Name @3:3-3:4
          id: "x"
          ctx: Load
        conversion: -1
        format_spec: None
      values[1]: Constant @3:7-3:14
        value: str "b"
        kind: "u"
  body[2]: Expr @4:0-4:7
    value: JoinedStr @4:0-4:7
      values[0]: Constant @4:2-4:7
        value: str "a"
        kind: None
  body[3]: Expr @5:0-5:6
    value: JoinedStr @5:0-5:6
      values: []
  body[4]: Expr @6:0-6:9
    value: Constant @6:0-6:9
      value: str "ab"
      kind: None
  type_ignores: []
"#
        );
    }

    #[test]
    fn debug_and_nested_specs() {
        let source = "f\"pre{ x  =  !s:>{w}.{p}f}post\"\nf\"{x= :}\"\nf\"{x:{y:{z:}}}\"\n";
        assert_eq!(
            dump(DumpKind::AstPos, source.as_bytes()),
            r#"Module
  body[0]: Expr @1:0-1:31
    value: JoinedStr @1:0-1:31
      values[0]: Constant @1:2-1:13
        value: str "pre x  =  "
        kind: None
      values[1]: FormattedValue @1:5-1:26
        value: Name @1:7-1:8
          id: "x"
          ctx: Load
        conversion: 115
        format_spec: JoinedStr @1:15-1:25
          values[0]: Constant @1:16-1:17
            value: str ">"
            kind: None
          values[1]: FormattedValue @1:17-1:20
            value: Name @1:18-1:19
              id: "w"
              ctx: Load
            conversion: -1
            format_spec: None
          values[2]: Constant @1:20-1:21
            value: str "."
            kind: None
          values[3]: FormattedValue @1:21-1:24
            value: Name @1:22-1:23
              id: "p"
              ctx: Load
            conversion: -1
            format_spec: None
          values[4]: Constant @1:24-1:25
            value: str "f"
            kind: None
      values[2]: Constant @1:26-1:30
        value: str "post"
        kind: None
  body[1]: Expr @2:0-2:9
    value: JoinedStr @2:0-2:9
      values[0]: Constant @2:3-2:6
        value: str "x= "
        kind: None
      values[1]: FormattedValue @2:2-2:8
        value: Name @2:3-2:4
          id: "x"
          ctx: Load
        conversion: -1
        format_spec: JoinedStr @2:6-2:7
          values: []
  body[2]: Expr @3:0-3:15
    value: JoinedStr @3:0-3:15
      values[0]: FormattedValue @3:2-3:14
        value: Name @3:3-3:4
          id: "x"
          ctx: Load
        conversion: -1
        format_spec: JoinedStr @3:4-3:13
          values[0]: FormattedValue @3:5-3:13
            value: Name @3:6-3:7
              id: "y"
              ctx: Load
            conversion: -1
            format_spec: JoinedStr @3:7-3:12
              values[0]: FormattedValue @3:8-3:12
                value: Name @3:9-3:10
                  id: "z"
                  ctx: Load
                conversion: -1
                format_spec: JoinedStr @3:10-3:11
                  values: []
  type_ignores: []
"#
        );
    }

    #[test]
    fn template_fields() {
        let source = "t\"pre{ x  =  !a:>{w}}\" t\"{ z }\"\nt\"{x:}\"\nt\"{x # comment\n = }\"\n";
        assert_eq!(
            dump(DumpKind::AstPos, source.as_bytes()),
            r#"Module
  body[0]: Expr @1:0-1:31
    value: TemplateStr @1:0-1:31
      values[0]: Constant @1:2-1:13
        value: str "pre x  =  "
        kind: None
      values[1]: Interpolation @1:5-1:21
        value: Name @1:7-1:8
          id: "x"
          ctx: Load
        str: " x  "
        conversion: 97
        format_spec: JoinedStr @1:15-1:20
          values[0]: Constant @1:16-1:17
            value: str ">"
            kind: None
          values[1]: FormattedValue @1:17-1:20
            value: Name @1:18-1:19
              id: "w"
              ctx: Load
            conversion: -1
            format_spec: None
      values[2]: Interpolation @1:25-1:30
        value: Name @1:27-1:28
          id: "z"
          ctx: Load
        str: " z "
        conversion: -1
        format_spec: None
  body[1]: Expr @2:0-2:7
    value: TemplateStr @2:0-2:7
      values[0]: Interpolation @2:2-2:6
        value: Name @2:3-2:4
          id: "x"
          ctx: Load
        str: "x"
        conversion: -1
        format_spec: JoinedStr @2:4-2:5
          values: []
  body[2]: Expr @3:0-4:5
    value: TemplateStr @3:0-4:5
      values[0]: Constant @3:3-4:3
        value: str "x \u{a} = "
        kind: None
      values[1]: Interpolation @3:2-4:4
        value: Name @3:3-3:4
          id: "x"
          ctx: Load
        str: "x \u{a} "
        conversion: 114
        format_spec: None
  type_ignores: []
"#
        );
    }

    #[test]
    fn nested_string_source() {
        let source = "t'{f\"{x # keep this comment\n}\"}'\nf'{f\"{x # keep this too\n}\" =}'\n";
        assert_eq!(
            dump(DumpKind::AstPos, source.as_bytes()),
            r#"Module
  body[0]: Expr @1:0-2:4
    value: TemplateStr @1:0-2:4
      values[0]: Interpolation @1:2-2:3
        value: JoinedStr @1:3-2:2
          values[0]: FormattedValue @1:5-2:1
            value: Name @1:6-1:7
              id: "x"
              ctx: Load
            conversion: -1
            format_spec: None
        str: "f\"{x # keep this comment\u{a}}\""
        conversion: -1
        format_spec: None
  body[1]: Expr @3:0-4:6
    value: JoinedStr @3:0-4:6
      values[0]: Constant @3:3-4:4
        value: str "f\"{x # keep this too\u{a}}\" ="
        kind: None
      values[1]: FormattedValue @3:2-4:5
        value: JoinedStr @3:3-4:2
          values[0]: FormattedValue @3:5-4:1
            value: Name @3:6-3:7
              id: "x"
              ctx: Load
            conversion: -1
            format_spec: None
        conversion: 114
        format_spec: None
  type_ignores: []
"#
        );
    }

    #[test]
    fn integer_boundaries() {
        let source = "(0_0, 0b_1010, 0O_777, 0x_ffff_ffff_ffff_ffff, 18446744073709551616, 0X_10000000000000000, 123456789012345678901234567890)\n";
        assert_eq!(
            dump(DumpKind::Ast, source.as_bytes()),
            r"Module
  body[0]: Expr
    value: Tuple
      elts[0]: Constant
        value: int 0
        kind: None
      elts[1]: Constant
        value: int 10
        kind: None
      elts[2]: Constant
        value: int 511
        kind: None
      elts[3]: Constant
        value: int 18446744073709551615
        kind: None
      elts[4]: Constant
        value: int 18446744073709551616
        kind: None
      elts[5]: Constant
        value: int 18446744073709551616
        kind: None
      elts[6]: Constant
        value: int 123456789012345678901234567890
        kind: None
      ctx: Load
  type_ignores: []
"
        );
    }

    #[test]
    fn float_rounding() {
        let source = "(0.1, 1.00000000000000011102230246251565404236316680908203125, 1.00000000000000011102230246251565404236316680908203126, 1e309, 5e-324, 2.4703282292062327e-324, 3j, 1e309j, 00j, 00.1)\n";
        assert_eq!(
            dump(DumpKind::Ast, source.as_bytes()),
            r"Module
  body[0]: Expr
    value: Tuple
      elts[0]: Constant
        value: float 0x3fb999999999999a
        kind: None
      elts[1]: Constant
        value: float 0x3ff0000000000000
        kind: None
      elts[2]: Constant
        value: float 0x3ff0000000000001
        kind: None
      elts[3]: Constant
        value: float 0x7ff0000000000000
        kind: None
      elts[4]: Constant
        value: float 0x0000000000000001
        kind: None
      elts[5]: Constant
        value: float 0x0000000000000000
        kind: None
      elts[6]: Constant
        value: complex 0x4008000000000000
        kind: None
      elts[7]: Constant
        value: complex 0x7ff0000000000000
        kind: None
      elts[8]: Constant
        value: complex 0x0000000000000000
        kind: None
      elts[9]: Constant
        value: float 0x3fb999999999999a
        kind: None
      ctx: Load
  type_ignores: []
"
        );
    }

    #[test]
    fn escaped_braces() {
        let source = "f\"a{{b}}c\"\nrf\"\\{{{x}}}\"\nf\"{x:{{}}}\"\nf\"\\N{SNOWMAN}{x}\"\n";
        assert_eq!(
            dump(DumpKind::AstPos, source.as_bytes()),
            r#"Module
  body[0]: Expr @1:0-1:10
    value: JoinedStr @1:0-1:10
      values[0]: Constant @1:2-1:9
        value: str "a{b}c"
        kind: None
  body[1]: Expr @2:0-2:12
    value: JoinedStr @2:0-2:12
      values[0]: Constant @2:3-2:6
        value: str "\\{"
        kind: None
      values[1]: FormattedValue @2:6-2:9
        value: Name @2:7-2:8
          id: "x"
          ctx: Load
        conversion: -1
        format_spec: None
      values[2]: Constant @2:9-2:11
        value: str "}"
        kind: None
  body[2]: Expr @3:0-3:11
    value: JoinedStr @3:0-3:11
      values[0]: FormattedValue @3:2-3:10
        value: Name @3:3-3:4
          id: "x"
          ctx: Load
        conversion: -1
        format_spec: JoinedStr @3:4-3:9
          values[0]: FormattedValue @3:5-3:9
            value: Dict @3:6-3:8
              keys: []
              values: []
            conversion: -1
            format_spec: None
  body[3]: Expr @4:0-4:17
    value: JoinedStr @4:0-4:17
      values[0]: Constant @4:2-4:13
        value: str "\u{2603}"
        kind: None
      values[1]: FormattedValue @4:13-4:16
        value: Name @4:14-4:15
          id: "x"
          ctx: Load
        conversion: -1
        format_spec: None
  type_ignores: []
"#
        );
    }

    #[test]
    fn malformed_and_mixed_literals() {
        for (source, expected) in [
            (r#""\x0""#, "SyntaxError line=1\n"),
            (r#""\u123""#, "SyntaxError line=1\n"),
            (r#""\U00110000""#, "SyntaxError line=1\n"),
            (r#""\N{NOT A CHARACTER}""#, "SyntaxError line=1\n"),
            (r#""\Nbad""#, "SyntaxError line=1\n"),
            ("b\"é\"", "SyntaxError line=1\n"),
            ("(b'a'\n 'b'\n f'c')", "SyntaxError line=3\n"),
            ("(t'a'\n 'b')", "SyntaxError line=1\n"),
            ("('a'\n t'b')", "SyntaxError line=1\n"),
            ("f'{x!R}'", "SyntaxError line=1\n"),
            ("f'{x! r}'", "SyntaxError line=1\n"),
            ("f'{x!\nr}'", "SyntaxError line=1\n"),
            ("f'{lambda x: x}'", "SyntaxError line=1\n"),
            ("f'{x:{y:{z:{w}}}}'", "SyntaxError line=1\n"),
            ("f'''\\x0z\na\nb'''", "SyntaxError line=1\n"),
            ("'''\\x0z\na\nb'''", "SyntaxError line=1\n"),
            ("(b'a'\n 'b'\n f'{x!R}')", "SyntaxError line=3\n"),
        ] {
            assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected, "{source}");
        }
    }

    #[test]
    fn decimal_digit_limit() {
        let digits = "9".repeat(4300);
        let expected = format!(
            "Module\n  body[0]: Expr\n    value: Constant\n      value: int {digits}\n      kind: None\n  type_ignores: []\n"
        );
        assert_eq!(dump(DumpKind::Ast, digits.as_bytes()), expected);
        assert_eq!(
            dump(DumpKind::Ast, "9".repeat(4301).as_bytes()),
            "SyntaxError line=1\n"
        );
        assert_eq!(
            dump(DumpKind::Ast, "0".repeat(5000).as_bytes()),
            "Module\n  body[0]: Expr\n    value: Constant\n      value: int 0\n      kind: None\n  type_ignores: []\n"
        );
        let binary = format!("0b1{}", "0".repeat(14_300));
        assert!(!dump(DumpKind::Ast, binary.as_bytes()).starts_with("SyntaxError"));
        let over = "9".repeat(641);
        assert_eq!(
            crate::with_int_max_str_digits(640, || dump(DumpKind::Ast, over.as_bytes())),
            "SyntaxError line=1\n"
        );
        let long = "9".repeat(5000);
        assert!(
            !crate::with_int_max_str_digits(0, || dump(DumpKind::Ast, long.as_bytes()))
                .starts_with("SyntaxError")
        );
        assert!(
            !crate::with_int_max_str_digits(5000, || dump(DumpKind::Ast, long.as_bytes()))
                .starts_with("SyntaxError")
        );
    }
}

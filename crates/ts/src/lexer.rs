//! Hand-written lexer turning `TypeScript`/`JavaScript` source text into tokens.
//!
//! [`lex`] scans the whole file up front into a `Vec<Token>` ending in exactly one
//! [`TokenKind::Eof`], following the conventions documented in [`crate::token`]:
//! every `>` is its own [`TokenKind::Gt`], contextual keywords are identifiers,
//! regular expressions are told apart from division by the previous token, and
//! template literals are split at their substitutions (tracked with a stack of
//! brace depths, so substitutions nest arbitrarily).

use frontend::ast::PyString;

use crate::CompileError;
use crate::token::{Span, TemplateChunk, Token, TokenKind};

/// `Number.MAX_SAFE_INTEGER` (`2^53 - 1`).
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Splits `source` into tokens, ending with exactly one [`TokenKind::Eof`].
///
/// A leading byte order mark and a `#!` hashbang line are skipped. Spans are byte
/// offsets into `source` with 1-based lines and `char` columns.
pub fn lex(source: &str) -> Result<Vec<Token>, CompileError> {
    if u32::try_from(source.len()).is_err() {
        return Err(CompileError {
            message: "source file is too large".into(),
            line: 1,
            column: 1,
        });
    }
    Lexer::new(source).run()
}

/// A position in the source: byte offset plus 1-based line and column.
#[derive(Clone, Copy, Debug)]
struct Mark {
    pos: usize,
    line: u32,
    col: u32,
}

/// The scanner state.
struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    line: u32,
    col: u32,
    /// Whether a line terminator was skipped since the last token.
    newline_before: bool,
    /// One entry per open template substitution `${`: how many `{` inside it are
    /// still unclosed. A `}` at depth zero resumes the template.
    template_brace_depths: Vec<u32>,
    tokens: Vec<Token>,
}

/// Whether `c` ends a line in `ECMAScript`.
const fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Whether `c` may start an identifier.
fn is_id_start(c: char) -> bool {
    c == '$' || c == '_' || c.is_ascii_alphabetic() || (!c.is_ascii() && c.is_alphabetic())
}

/// Whether `c` may continue an identifier.
///
/// Non-ASCII characters other than white space are accepted, which covers the
/// combining marks and connector punctuation `ID_Continue` adds to letters.
fn is_id_part(c: char) -> bool {
    c == '$'
        || c == '_'
        || c.is_ascii_alphanumeric()
        || (!c.is_ascii() && !c.is_whitespace() && c != '\u{feff}')
}

/// Builds a string value from code points, pairing escaped surrogates.
#[derive(Default)]
struct StrBuilder {
    out: PyString,
    /// A high surrogate waiting to see whether a low surrogate follows.
    high: Option<u32>,
}

impl StrBuilder {
    fn push_code_point(&mut self, cp: u32) {
        if let Some(high) = self.high.take() {
            if (0xdc00..=0xdfff).contains(&cp) {
                self.out
                    .push_code_point(0x1_0000 + ((high - 0xd800) << 10) + (cp - 0xdc00));
                return;
            }
            self.out.push_code_point(high);
        }
        if (0xd800..=0xdbff).contains(&cp) {
            self.high = Some(cp);
        } else {
            self.out.push_code_point(cp);
        }
    }

    fn push_char(&mut self, c: char) {
        self.push_code_point(u32::from(c));
    }

    fn finish(mut self) -> PyString {
        if let Some(high) = self.high.take() {
            self.out.push_code_point(high);
        }
        self.out
    }
}

/// The value of `digits` (ASCII digits of a power-of-two `radix`, no separators),
/// rounded to the nearest `f64`.
fn power_of_two_radix_value(digits: &[u8], radix: u32) -> f64 {
    let bits_per_digit = radix.trailing_zeros();
    let mut bits: Vec<bool> = Vec::with_capacity(digits.len() * bits_per_digit as usize);
    for &byte in digits {
        let digit = char::from(byte).to_digit(radix).unwrap_or(0);
        for shift in (0..bits_per_digit).rev() {
            bits.push((digit >> shift) & 1 == 1);
        }
    }
    let first_one = bits.iter().position(|&bit| bit).unwrap_or(bits.len());
    let bits = &bits[first_one..];
    let fold = |acc: u64, &bit: &bool| (acc << 1) | u64::from(bit);
    if bits.len() <= 64 {
        return bits.iter().fold(0, fold) as f64;
    }
    // Keep the top 64 bits plus a sticky bit: rounding that to 53 bits is exact
    // round-to-nearest-even of the whole value.
    let (top, rest) = bits.split_at(64);
    let mantissa = top.iter().fold(0, fold) | u64::from(rest.iter().any(|&bit| bit));
    let exponent = rest.len();
    if exponent > 1023 {
        return f64::INFINITY;
    }
    mantissa as f64 * f64::from_bits((exponent as u64 + 1023) << 52)
}

/// The token kind of a numeric literal's value.
fn number_kind(value: f64) -> TokenKind {
    if value.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(&value) {
        TokenKind::Int(value as i64)
    } else {
        TokenKind::Float(value)
    }
}

/// Replaces `\r\n` and `\r` with `\n`, as template raw strings require.
fn normalize_newlines(text: &str) -> Box<str> {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into_boxed_str()
    } else {
        text.into()
    }
}

impl<'a> Lexer<'a> {
    const fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            line: 1,
            col: 1,
            newline_before: false,
            template_brace_depths: Vec::new(),
            tokens: Vec::new(),
        }
    }

    fn run(mut self) -> Result<Vec<Token>, CompileError> {
        if self.src.starts_with('\u{feff}') {
            self.pos = '\u{feff}'.len_utf8();
        }
        if self.rest().starts_with("#!") {
            while self.peek().is_some_and(|c| !is_line_terminator(c)) {
                self.bump();
            }
        }
        loop {
            self.skip_trivia()?;
            let start = self.mark();
            let Some(c) = self.peek() else {
                self.push(TokenKind::Eof, start);
                return Ok(self.tokens);
            };
            let kind = self.scan_token(c, start)?;
            self.push(kind, start);
        }
    }

    // ── Cursor ──────────────────────────────────────────────────────────────

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn byte_at(&self, offset: usize) -> u8 {
        self.src.as_bytes().get(self.pos + offset).copied().unwrap_or(0)
    }

    const fn mark(&self) -> Mark {
        Mark {
            pos: self.pos,
            line: self.line,
            col: self.col,
        }
    }

    /// Consumes one `char`, keeping line and column up to date.
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        match c {
            '\r' if self.byte_at(0) == b'\n' => self.col += 1,
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => {
                self.line += 1;
                self.col = 1;
            }
            _ => self.col += 1,
        }
        Some(c)
    }

    fn bump_n(&mut self, count: usize) {
        for _ in 0..count {
            self.bump();
        }
    }

    const fn span_from(&self, start: Mark) -> Span {
        Span::new(start.pos as u32, self.pos as u32, start.line, start.col)
    }

    fn error(&self, message: impl Into<Box<str>>, start: Mark) -> CompileError {
        CompileError::at(message, self.span_from(start))
    }

    fn push(&mut self, kind: TokenKind, start: Mark) {
        let span = self.span_from(start);
        let has_newline_before = std::mem::take(&mut self.newline_before);
        self.tokens.push(Token {
            kind,
            span,
            has_newline_before,
        });
    }

    // ── Trivia ──────────────────────────────────────────────────────────────

    fn skip_trivia(&mut self) -> Result<(), CompileError> {
        while let Some(c) = self.peek() {
            match c {
                c if is_line_terminator(c) => {
                    self.newline_before = true;
                    self.bump();
                }
                '/' if self.byte_at(1) == b'/' => {
                    while self.peek().is_some_and(|c| !is_line_terminator(c)) {
                        self.bump();
                    }
                }
                '/' if self.byte_at(1) == b'*' => {
                    let start = self.mark();
                    self.bump_n(2);
                    loop {
                        match self.peek() {
                            None => return Err(self.error("unterminated comment", start)),
                            Some('*') if self.byte_at(1) == b'/' => {
                                self.bump_n(2);
                                break;
                            }
                            Some(c) => {
                                if is_line_terminator(c) {
                                    self.newline_before = true;
                                }
                                self.bump();
                            }
                        }
                    }
                }
                '\u{feff}' => {
                    self.bump();
                }
                c if c.is_whitespace() => {
                    self.bump();
                }
                _ => break,
            }
        }
        Ok(())
    }

    // ── Tokens ──────────────────────────────────────────────────────────────

    fn scan_token(&mut self, c: char, start: Mark) -> Result<TokenKind, CompileError> {
        match c {
            '0'..='9' => self.scan_number(start),
            '.' if self.byte_at(1).is_ascii_digit() => self.scan_number(start),
            '"' | '\'' => self.scan_string(c, start),
            '`' => self.scan_template(start, true),
            '}' if self.template_brace_depths.last() == Some(&0) => {
                self.template_brace_depths.pop();
                self.scan_template(start, false)
            }
            '#' => {
                self.bump();
                if !self.peek().is_some_and(|c| is_id_start(c) || c == '\\') {
                    return Err(self.error("invalid character `#`", start));
                }
                let (name, _) = self.scan_identifier_name(start)?;
                Ok(TokenKind::PrivateIdent(name))
            }
            '\\' => self.scan_identifier(start),
            c if is_id_start(c) => self.scan_identifier(start),
            '/' if self.regex_allowed() => self.scan_regex(start),
            '<' if self.rest().starts_with("<!--") => {
                Err(self.error("HTML-like comments are not allowed", start))
            }
            '-' if self.rest().starts_with("-->")
                && (self.newline_before || self.tokens.is_empty()) =>
            {
                Err(self.error("HTML-like comments are not allowed", start))
            }
            _ if c.is_ascii() => self.scan_punctuator(c as u8, start),
            _ => {
                self.bump();
                Err(self.error(format!("unexpected character `{c}`"), start))
            }
        }
    }

    /// Whether a `/` here starts a regular expression rather than a division.
    fn regex_allowed(&self) -> bool {
        let mut previous = self.tokens.iter().rev();
        let Some(last) = previous.next() else {
            return true;
        };
        // A reserved word right after `.` is a property name (`a.default / 2`).
        let property_name = last.kind.keyword_str().is_some()
            && previous
                .next()
                .is_some_and(|token| matches!(token.kind, TokenKind::Dot | TokenKind::QuestionDot));
        last.kind.allows_regex_after() && !property_name
    }

    fn scan_punctuator(&mut self, c: u8, start: Mark) -> Result<TokenKind, CompileError> {
        use TokenKind::*;
        let b1 = self.byte_at(1);
        let b2 = self.byte_at(2);
        let (kind, len) = match c {
            b'(' => (LParen, 1),
            b')' => (RParen, 1),
            b'[' => (LBracket, 1),
            b']' => (RBracket, 1),
            b'{' => {
                if let Some(depth) = self.template_brace_depths.last_mut() {
                    *depth += 1;
                }
                (LBrace, 1)
            }
            b'}' => {
                if let Some(depth) = self.template_brace_depths.last_mut() {
                    *depth -= 1;
                }
                (RBrace, 1)
            }
            b';' => (Semi, 1),
            b',' => (Comma, 1),
            b'~' => (Tilde, 1),
            b'@' => (At, 1),
            b':' => (Colon, 1),
            b'.' if b1 == b'.' && b2 == b'.' => (Ellipsis, 3),
            b'.' => (Dot, 1),
            b'?' => match b1 {
                b'?' if b2 == b'=' => (QuestionQuestionEq, 3),
                b'?' => (QuestionQuestion, 2),
                b'.' if !b2.is_ascii_digit() => (QuestionDot, 2),
                _ => (Question, 1),
            },
            b'<' => match b1 {
                b'<' if b2 == b'=' => (ShlEq, 3),
                b'<' => (Shl, 2),
                b'=' => (LtEq, 2),
                _ => (Lt, 1),
            },
            b'>' => (Gt, 1),
            b'=' => match b1 {
                b'=' if b2 == b'=' => (EqEqEq, 3),
                b'=' => (EqEq, 2),
                b'>' => (Arrow, 2),
                _ => (Eq, 1),
            },
            b'!' => match b1 {
                b'=' if b2 == b'=' => (NotEqEq, 3),
                b'=' => (NotEq, 2),
                _ => (Bang, 1),
            },
            b'+' => match b1 {
                b'+' => (PlusPlus, 2),
                b'=' => (PlusEq, 2),
                _ => (Plus, 1),
            },
            b'-' => match b1 {
                b'-' => (MinusMinus, 2),
                b'=' => (MinusEq, 2),
                _ => (Minus, 1),
            },
            b'*' => match b1 {
                b'*' if b2 == b'=' => (StarStarEq, 3),
                b'*' => (StarStar, 2),
                b'=' => (StarEq, 2),
                _ => (Star, 1),
            },
            b'/' if b1 == b'=' => (SlashEq, 2),
            b'/' => (Slash, 1),
            b'%' if b1 == b'=' => (PercentEq, 2),
            b'%' => (Percent, 1),
            b'&' => match b1 {
                b'&' if b2 == b'=' => (AmpAmpEq, 3),
                b'&' => (AmpAmp, 2),
                b'=' => (AmpEq, 2),
                _ => (Amp, 1),
            },
            b'|' => match b1 {
                b'|' if b2 == b'=' => (PipePipeEq, 3),
                b'|' => (PipePipe, 2),
                b'=' => (PipeEq, 2),
                _ => (Pipe, 1),
            },
            b'^' if b1 == b'=' => (CaretEq, 2),
            b'^' => (Caret, 1),
            _ => {
                self.bump();
                let shown = char::from(c).escape_default();
                return Err(self.error(format!("unexpected character `{shown}`"), start));
            }
        };
        self.bump_n(len);
        Ok(kind)
    }

    // ── Identifiers ─────────────────────────────────────────────────────────

    fn scan_identifier(&mut self, start: Mark) -> Result<TokenKind, CompileError> {
        let (name, escaped) = self.scan_identifier_name(start)?;
        match TokenKind::keyword_from_str(&name) {
            Some(_) if escaped => Err(self.error(
                format!("keyword `{name}` must not contain escape sequences"),
                start,
            )),
            Some(keyword) => Ok(keyword),
            None => Ok(TokenKind::Ident(name)),
        }
    }

    /// Scans an `IdentifierName` (with `\u` escapes decoded); returns it and whether
    /// it contained an escape.
    fn scan_identifier_name(&mut self, start: Mark) -> Result<(Box<str>, bool), CompileError> {
        let src = self.src;
        let begin = self.pos;
        let mut decoded: Option<String> = None;
        let mut first = true;
        while let Some(c) = self.peek() {
            if c == '\\' {
                let text = decoded.get_or_insert_with(|| src[begin..self.pos].to_owned());
                let escape = self.mark();
                self.bump();
                if self.peek() != Some('u') {
                    return Err(self.error("invalid escape sequence in identifier", escape));
                }
                self.bump();
                let decoded_char = self
                    .scan_unicode_escape_body()
                    .ok()
                    .and_then(char::from_u32)
                    .filter(|&c| if first { is_id_start(c) } else { is_id_part(c) });
                let Some(decoded_char) = decoded_char else {
                    return Err(self.error("invalid Unicode escape in identifier", escape));
                };
                text.push(decoded_char);
            } else if (first && is_id_start(c)) || (!first && is_id_part(c)) {
                self.bump();
                if let Some(text) = &mut decoded {
                    text.push(c);
                }
            } else {
                break;
            }
            first = false;
        }
        if first {
            return Err(self.error("expected identifier", start));
        }
        Ok(match decoded {
            Some(text) => (text.into_boxed_str(), true),
            None => (src[begin..self.pos].into(), false),
        })
    }

    // ── Numbers ─────────────────────────────────────────────────────────────

    fn scan_number(&mut self, start: Mark) -> Result<TokenKind, CompileError> {
        if self.byte_at(0) == b'0' {
            match self.byte_at(1).to_ascii_lowercase() {
                b'x' => return self.scan_radix_number(16, start),
                b'o' => return self.scan_radix_number(8, start),
                b'b' => return self.scan_radix_number(2, start),
                b'0'..=b'9' => {
                    self.bump_n(2);
                    return Err(self.error(
                        "legacy octal literals and decimals with leading zeros are not allowed",
                        start,
                    ));
                }
                b'_' => {
                    self.bump_n(2);
                    return Err(self.error("numeric separator is not allowed after a leading `0`", start));
                }
                _ => {}
            }
        }
        let mut text = String::new();
        let mut is_integer = true;
        self.scan_decimal_digits(&mut text, start)?;
        if self.byte_at(0) == b'.' {
            is_integer = false;
            text.push('.');
            self.bump();
            self.scan_decimal_digits(&mut text, start)?;
        }
        if matches!(self.byte_at(0), b'e' | b'E') {
            is_integer = false;
            text.push('e');
            self.bump();
            if matches!(self.byte_at(0), b'+' | b'-') {
                text.push(char::from(self.byte_at(0)));
                self.bump();
            }
            if !self.byte_at(0).is_ascii_digit() {
                return Err(self.error("missing exponent digits", start));
            }
            self.scan_decimal_digits(&mut text, start)?;
        }
        if self.byte_at(0) == b'n' {
            if !is_integer {
                return Err(self.error("a BigInt literal must be an integer", start));
            }
            self.bump();
            self.check_after_number(start)?;
            return Ok(TokenKind::BigInt(text.into_boxed_str()));
        }
        self.check_after_number(start)?;
        let value: f64 = text
            .parse()
            .map_err(|_| self.error("invalid numeric literal", start))?;
        Ok(number_kind(value))
    }

    /// Appends decimal digits (dropping valid `_` separators) to `text`.
    fn scan_decimal_digits(&mut self, text: &mut String, start: Mark) -> Result<(), CompileError> {
        let mut last_was_digit = false;
        loop {
            let byte = self.byte_at(0);
            if byte.is_ascii_digit() {
                text.push(char::from(byte));
                last_was_digit = true;
            } else if byte == b'_' {
                if !last_was_digit || !self.byte_at(1).is_ascii_digit() {
                    self.bump();
                    return Err(self.error("numeric separators are only allowed between digits", start));
                }
                last_was_digit = false;
            } else {
                return Ok(());
            }
            self.bump();
        }
    }

    fn scan_radix_number(&mut self, radix: u32, start: Mark) -> Result<TokenKind, CompileError> {
        let prefix = char::from(self.byte_at(1).to_ascii_lowercase());
        self.bump_n(2);
        let mut digits = Vec::new();
        let mut last_was_digit = false;
        loop {
            let byte = self.byte_at(0);
            if char::from(byte).is_digit(radix) {
                digits.push(byte);
                last_was_digit = true;
            } else if byte == b'_' {
                if !last_was_digit || !char::from(self.byte_at(1)).is_digit(radix) {
                    self.bump();
                    return Err(self.error("numeric separators are only allowed between digits", start));
                }
                last_was_digit = false;
            } else {
                break;
            }
            self.bump();
        }
        if digits.is_empty() {
            return Err(self.error("missing digits after the radix prefix", start));
        }
        if self.byte_at(0) == b'n' {
            self.bump();
            self.check_after_number(start)?;
            let mut text = String::with_capacity(digits.len() + 2);
            text.push('0');
            text.push(prefix);
            text.extend(digits.iter().map(|&byte| char::from(byte)));
            return Ok(TokenKind::BigInt(text.into_boxed_str()));
        }
        self.check_after_number(start)?;
        Ok(number_kind(power_of_two_radix_value(&digits, radix)))
    }

    /// Rejects an identifier or digit directly after a numeric literal (`3in`).
    fn check_after_number(&self, start: Mark) -> Result<(), CompileError> {
        match self.peek() {
            Some(c) if is_id_start(c) || c.is_ascii_digit() || c == '\\' => Err(self.error(
                "an identifier or keyword cannot immediately follow a numeric literal",
                start,
            )),
            _ => Ok(()),
        }
    }

    // ── Strings & templates ─────────────────────────────────────────────────

    fn scan_string(&mut self, quote: char, start: Mark) -> Result<TokenKind, CompileError> {
        self.bump();
        let mut value = StrBuilder::default();
        loop {
            match self.peek() {
                None | Some('\n' | '\r') => {
                    return Err(self.error("unterminated string literal", start));
                }
                Some(c) if c == quote => {
                    self.bump();
                    return Ok(TokenKind::Str(value.finish()));
                }
                Some('\\') => {
                    let escape = self.mark();
                    self.bump();
                    if let Err(message) = self.scan_escape(&mut value) {
                        return Err(self.error(message, escape));
                    }
                }
                Some(c) => {
                    self.bump();
                    value.push_char(c);
                }
            }
        }
    }

    /// Scans a template piece starting at its opening `` ` `` (`first`) or at the
    /// `}` closing a substitution.
    fn scan_template(&mut self, start: Mark, first: bool) -> Result<TokenKind, CompileError> {
        self.bump();
        let raw_start = self.pos;
        let mut cooked = StrBuilder::default();
        let mut valid = true;
        loop {
            match self.peek() {
                None => return Err(self.error("unterminated template literal", start)),
                Some('`') => {
                    let chunk = self.template_chunk(raw_start, cooked, valid);
                    self.bump();
                    return Ok(if first {
                        TokenKind::TemplateNoSub(chunk)
                    } else {
                        TokenKind::TemplateTail(chunk)
                    });
                }
                Some('$') if self.byte_at(1) == b'{' => {
                    let chunk = self.template_chunk(raw_start, cooked, valid);
                    self.bump_n(2);
                    self.template_brace_depths.push(0);
                    return Ok(if first {
                        TokenKind::TemplateHead(chunk)
                    } else {
                        TokenKind::TemplateMiddle(chunk)
                    });
                }
                Some('\\') => {
                    self.bump();
                    if self.scan_escape(&mut cooked).is_err() {
                        valid = false;
                    }
                }
                Some('\r') => {
                    self.bump();
                    if self.byte_at(0) == b'\n' {
                        self.bump();
                    }
                    cooked.push_char('\n');
                }
                Some(c) => {
                    self.bump();
                    cooked.push_char(c);
                }
            }
        }
    }

    fn template_chunk(&self, raw_start: usize, cooked: StrBuilder, valid: bool) -> TemplateChunk {
        TemplateChunk {
            cooked: valid.then(|| cooked.finish()),
            raw: normalize_newlines(&self.src[raw_start..self.pos]),
        }
    }

    /// Scans an escape sequence after its `\` into `out`, or returns why it is
    /// invalid (fatal in strings, an `undefined` cooked value in templates).
    fn scan_escape(&mut self, out: &mut StrBuilder) -> Result<(), &'static str> {
        // At end of input the caller reports the unterminated literal.
        let Some(c) = self.bump() else {
            return Ok(());
        };
        match c {
            'n' => out.push_char('\n'),
            'r' => out.push_char('\r'),
            't' => out.push_char('\t'),
            'b' => out.push_char('\u{8}'),
            'f' => out.push_char('\u{c}'),
            'v' => out.push_char('\u{b}'),
            '0' if !self.byte_at(0).is_ascii_digit() => out.push_char('\0'),
            '0'..='7' => return Err("octal escape sequences are not allowed"),
            '8' | '9' => return Err("`\\8` and `\\9` escape sequences are not allowed"),
            'x' => {
                let value = self
                    .scan_hex_digits(2)
                    .ok_or("invalid hexadecimal escape sequence")?;
                out.push_code_point(value);
            }
            'u' => out.push_code_point(self.scan_unicode_escape_body()?),
            '\r' => {
                if self.byte_at(0) == b'\n' {
                    self.bump();
                }
            }
            '\n' | '\u{2028}' | '\u{2029}' => {}
            other => out.push_char(other),
        }
        Ok(())
    }

    /// Consumes exactly `count` hex digits, or nothing when fewer follow.
    fn scan_hex_digits(&mut self, count: usize) -> Option<u32> {
        let digits = self.rest().as_bytes().get(..count)?;
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let value = digits
            .iter()
            .fold(0, |acc, &byte| (acc << 4) | char::from(byte).to_digit(16).unwrap_or(0));
        self.bump_n(count);
        Some(value)
    }

    /// Scans the part of a `\u` escape after the `u`: `XXXX` or `{X…}`.
    fn scan_unicode_escape_body(&mut self) -> Result<u32, &'static str> {
        if self.byte_at(0) != b'{' {
            return self.scan_hex_digits(4).ok_or("invalid Unicode escape sequence");
        }
        self.bump();
        let mut value: u32 = 0;
        let mut any = false;
        while let Some(digit) = char::from(self.byte_at(0)).to_digit(16) {
            value = value.saturating_mul(16).saturating_add(digit);
            any = true;
            self.bump();
        }
        if !any || self.byte_at(0) != b'}' {
            return Err("invalid Unicode escape sequence");
        }
        self.bump();
        if value > 0x10_ffff {
            return Err("Unicode escape sequence out of range");
        }
        Ok(value)
    }

    // ── Regular expressions ─────────────────────────────────────────────────

    fn scan_regex(&mut self, start: Mark) -> Result<TokenKind, CompileError> {
        self.bump();
        let pattern_start = self.pos;
        let mut in_class = false;
        loop {
            match self.peek() {
                None => return Err(self.error("unterminated regular expression", start)),
                Some(c) if is_line_terminator(c) => {
                    return Err(self.error("unterminated regular expression", start));
                }
                Some('\\') => {
                    self.bump();
                    match self.peek() {
                        Some(c) if !is_line_terminator(c) => {
                            self.bump();
                        }
                        _ => return Err(self.error("unterminated regular expression", start)),
                    }
                }
                Some('/') if !in_class => break,
                Some(c) => {
                    if c == '[' {
                        in_class = true;
                    } else if c == ']' {
                        in_class = false;
                    }
                    self.bump();
                }
            }
        }
        let pattern: Box<str> = self.src[pattern_start..self.pos].into();
        self.bump();
        let flags_start = self.pos;
        while self.peek().is_some_and(is_id_part) {
            self.bump();
        }
        if self.peek() == Some('\\') {
            return Err(self.error("escape sequences are not allowed in regular expression flags", start));
        }
        let flags: Box<str> = self.src[flags_start..self.pos].into();
        Ok(TokenKind::Regex { pattern, flags })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TokenKind::*;

    fn kinds(source: &str) -> Vec<TokenKind> {
        lex(source)
            .unwrap_or_else(|err| panic!("lex {source:?}: {err}"))
            .into_iter()
            .map(|token| token.kind)
            .collect()
    }

    fn py(text: &str) -> PyString {
        let mut value = PyString::new();
        value.push_str(text);
        value
    }

    fn ident(name: &str) -> TokenKind {
        Ident(name.into())
    }

    fn chunk(cooked: &str, raw: &str) -> TemplateChunk {
        TemplateChunk {
            cooked: Some(py(cooked)),
            raw: raw.into(),
        }
    }

    fn lex_err(source: &str) -> CompileError {
        lex(source).expect_err(source)
    }

    #[test]
    fn integers_in_every_spelling() {
        assert_eq!(
            kinds("42 0x2a 0X2A 0b101 0o17 1_000 1.0 1e3 0 0.0"),
            vec![
                Int(42),
                Int(42),
                Int(42),
                Int(5),
                Int(15),
                Int(1000),
                Int(1),
                Int(1000),
                Int(0),
                Int(0),
                Eof
            ]
        );
        assert_eq!(kinds("9007199254740991"), vec![Int(9_007_199_254_740_991), Eof]);
    }

    #[test]
    fn floats() {
        assert_eq!(
            kinds("1.5 .5 9007199254740992 1e400 2.5e-3 0x20000000000001"),
            vec![
                Float(1.5),
                Float(0.5),
                Float(9_007_199_254_740_992.0),
                Float(f64::INFINITY),
                Float(0.0025),
                Float(9_007_199_254_740_992.0),
                Eof
            ]
        );
        // 2^64 + 1 in hex rounds to 2^64.
        assert_eq!(kinds("0x10000000000000001"), vec![Float(18_446_744_073_709_551_616.0), Eof]);
        assert_eq!(kinds("0x1fffffffffffff"), vec![Int(9_007_199_254_740_991), Eof]);
    }

    #[test]
    fn bigints() {
        assert_eq!(
            kinds("123n 0xFF_FFn 0n 0b1n"),
            vec![
                BigInt("123".into()),
                BigInt("0xFFFF".into()),
                BigInt("0".into()),
                BigInt("0b1".into()),
                Eof
            ]
        );
        assert!(lex("1.5n").is_err());
    }

    #[test]
    fn bad_numbers() {
        for source in ["017", "08", "1__0", "1_", "0_1", "3in x", "0x", "1e", "0x_1"] {
            assert!(lex(source).is_err(), "{source}");
        }
        // `1..toString()` is a number then a member access.
        assert_eq!(kinds("1..a"), vec![Int(1), Dot, ident("a"), Eof]);
    }

    #[test]
    fn string_escapes() {
        assert_eq!(
            kinds(r#"'a\n\t\'b' "\x41\u0042\u{43}\0" "line\
cont""#),
            vec![
                Str(py("a\n\t'b")),
                Str(py("ABC\0")),
                Str(py("linecont")),
                Eof
            ]
        );
        assert_eq!(kinds(r#""\b\f\v\\\"""#), vec![Str(py("\u{8}\u{c}\u{b}\\\"")), Eof]);
        assert_eq!(kinds(r#""\u{1F600}\uD83D\uDE00""#), vec![Str(py("😀😀")), Eof]);
    }

    #[test]
    fn lone_surrogates_survive() {
        let mut expected = PyString::new();
        expected.push_code_point(0xd800);
        expected.push_str("x");
        assert_eq!(kinds(r#""\uD800x""#), vec![Str(expected), Eof]);
        let mut low = PyString::new();
        low.push_code_point(0xdc00);
        assert_eq!(kinds(r#""\uDC00""#), vec![Str(low), Eof]);
    }

    #[test]
    fn bad_strings() {
        for source in ["'abc", "'a\nb'", r"'\01'", r"'\8'", r"'\x4'", r"'\u{110000}'", r"'\u12'"] {
            assert!(lex(source).is_err(), "{source:?}");
        }
    }

    #[test]
    fn templates_nest() {
        assert_eq!(
            kinds("`a${`b${c}`}d`"),
            vec![
                TemplateHead(chunk("a", "a")),
                TemplateHead(chunk("b", "b")),
                ident("c"),
                TemplateTail(chunk("", "")),
                TemplateTail(chunk("d", "d")),
                Eof
            ]
        );
        assert_eq!(
            kinds("`x${ {a: 1}.a }y${z}w`"),
            vec![
                TemplateHead(chunk("x", "x")),
                LBrace,
                ident("a"),
                Colon,
                Int(1),
                RBrace,
                Dot,
                ident("a"),
                TemplateMiddle(chunk("y", "y")),
                ident("z"),
                TemplateTail(chunk("w", "w")),
                Eof
            ]
        );
    }

    #[test]
    fn template_raw_and_cooked() {
        assert_eq!(
            kinds("`a\\n\r\nb`"),
            vec![TemplateNoSub(chunk("a\n\nb", "a\\n\nb")), Eof]
        );
        assert_eq!(
            kinds(r"`\unicode`"),
            vec![
                TemplateNoSub(TemplateChunk {
                    cooked: None,
                    raw: r"\unicode".into()
                }),
                Eof
            ]
        );
        assert!(lex("`abc").is_err());
    }

    #[test]
    fn regex_versus_division() {
        assert_eq!(
            kinds("a / b / c"),
            vec![ident("a"), Slash, ident("b"), Slash, ident("c"), Eof]
        );
        assert_eq!(
            kinds("x = /ab[/]c\\//gi"),
            vec![
                ident("x"),
                Eq,
                Regex {
                    pattern: "ab[/]c\\/".into(),
                    flags: "gi".into()
                },
                Eof
            ]
        );
        assert_eq!(
            kinds("return /x/"),
            vec![
                Return,
                Regex {
                    pattern: "x".into(),
                    flags: "".into()
                },
                Eof
            ]
        );
        assert_eq!(
            kinds("a.return / 2"),
            vec![ident("a"), Dot, Return, Slash, Int(2), Eof]
        );
        assert_eq!(kinds("(a) /= 2"), vec![LParen, ident("a"), RParen, SlashEq, Int(2), Eof]);
        assert!(lex("x = /abc").is_err());
    }

    #[test]
    fn newlines_drive_asi() {
        let tokens = lex("a\nb /* x\n */ c // d\n e /* f */ g").unwrap();
        let flags: Vec<bool> = tokens.iter().map(|token| token.has_newline_before).collect();
        assert_eq!(flags, vec![false, true, true, true, false, false]);
        assert!(lex("/* open").is_err());
    }

    #[test]
    fn greater_than_is_always_split() {
        assert_eq!(
            kinds("Array<Array<number>>"),
            vec![
                ident("Array"),
                Lt,
                ident("Array"),
                Lt,
                ident("number"),
                Gt,
                Gt,
                Eof
            ]
        );
        let tokens = lex("a >>>= b").unwrap();
        assert_eq!(
            tokens.iter().map(|t| t.kind.clone()).collect::<Vec<_>>(),
            vec![ident("a"), Gt, Gt, Gt, Eq, ident("b"), Eof]
        );
        assert_eq!(
            crate::token::glue_greater(&tokens[1..]),
            Some((UShrEq, 4))
        );
        assert_eq!(kinds("a >= b"), vec![ident("a"), Gt, Eq, ident("b"), Eof]);
    }

    #[test]
    fn punctuators() {
        assert_eq!(
            kinds("?. ?? ??= &&= ||= === !== **= <<= ... => ++ -- a?.5:b"),
            vec![
                QuestionDot,
                QuestionQuestion,
                QuestionQuestionEq,
                AmpAmpEq,
                PipePipeEq,
                EqEqEq,
                NotEqEq,
                StarStarEq,
                ShlEq,
                Ellipsis,
                Arrow,
                PlusPlus,
                MinusMinus,
                ident("a"),
                Question,
                Float(0.5),
                Colon,
                ident("b"),
                Eof
            ]
        );
    }

    #[test]
    fn identifiers_and_keywords() {
        assert_eq!(
            kinds("let $x _y café \\u0061b #priv class of"),
            vec![
                ident("let"),
                ident("$x"),
                ident("_y"),
                ident("café"),
                ident("ab"),
                PrivateIdent("priv".into()),
                Class,
                ident("of"),
                Eof
            ]
        );
        assert!(lex("\\u0063lass").is_err());
        assert!(lex("# x").is_err());
    }

    #[test]
    fn bom_hashbang_and_positions() {
        let tokens = lex("\u{feff}#!/usr/bin/env node\nlet\n  x").unwrap();
        assert_eq!(tokens[0].kind, ident("let"));
        assert_eq!((tokens[0].span.line, tokens[0].span.col), (2, 1));
        assert_eq!((tokens[1].span.line, tokens[1].span.col), (3, 3));
        assert!(tokens[0].has_newline_before);
        let err = lex_err("a\n  'open");
        assert_eq!((err.line, err.column), (2, 3));
    }

    #[test]
    fn html_comments_rejected() {
        assert!(lex("a <!-- b").is_err());
        assert!(lex("a\n--> b").is_err());
        assert_eq!(kinds("x-->y"), vec![ident("x"), MinusMinus, Gt, ident("y"), Eof]);
    }
}

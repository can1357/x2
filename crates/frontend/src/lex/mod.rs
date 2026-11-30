//! Python source decoding and the Python 3.15 tokenizer.

mod decode;
#[cfg(test)]
mod tests;

pub use decode::{
    DecodeError, DecodeOptions, SourceDecoder, SourceKind, decode, decode_with_options,
};

use core::hint::cold_path;
use std::cmp::Ordering;
use std::fmt::Write;

use xutf::{UnitSet, Utf8};

use crate::ast::TypeIgnore;
use crate::token::{Keyword, LineIndex, Span, Token, TokenKind};
use crate::{SyntaxError, SyntaxErrorKind};

const IDENT_START: u8 = 1;
const IDENT_CONTINUE: u8 = 2;
const DIGIT: u8 = 4;
const SPACE: u8 = 8;
const ASCII_CONTINUE: u8 = 16;
const CLASSES: [u8; 256] = classes();
const NUL: UnitSet = UnitSet::new(b"\0");
const LF: UnitSet = UnitSet::new(b"\n");
const STRING_SINGLE: UnitSet = UnitSet::new(b"'\\\n");
const STRING_DOUBLE: UnitSet = UnitSet::new(b"\"\\\n");
const MIDDLE_SINGLE: UnitSet = UnitSet::new(b"'\\\n{}");
const MIDDLE_DOUBLE: UnitSet = UnitSet::new(b"\"\\\n{}");

const fn classes() -> [u8; 256] {
    let mut table = [0; 256];
    let mut at = 0;
    while at < 256 {
        let byte = at as u8;
        if byte.is_ascii_alphabetic() || byte == b'_' || byte >= 128 {
            table[at] |= IDENT_START | IDENT_CONTINUE;
        }
        if byte.is_ascii_digit() {
            table[at] |= DIGIT | IDENT_CONTINUE;
        }
        if byte.is_ascii() && table[at] & IDENT_CONTINUE != 0 {
            table[at] |= ASCII_CONTINUE;
        }
        if matches!(byte, b' ' | b'\t' | b'\x0c') {
            table[at] |= SPACE;
        }
        at += 1;
    }
    table
}

#[derive(Clone, Copy)]
struct Literal {
    quote: u8,
    width: usize,
    raw: bool,
    template: bool,
    line: u32,
    /// Offset of the literal's first byte (its prefix included).
    start: usize,
}

impl Literal {
    /// CPython's `TOK_GET_STRING_PREFIX`: the letter its f-/t-string messages start with.
    const fn prefix(self) -> char {
        if self.template { 't' } else { 'f' }
    }
    const fn start_kind(self) -> TokenKind {
        if self.template {
            TokenKind::TstringStart
        } else {
            TokenKind::FstringStart
        }
    }

    const fn middle_kind(self) -> TokenKind {
        if self.template {
            TokenKind::TstringMiddle
        } else {
            TokenKind::FstringMiddle
        }
    }

    const fn end_kind(self) -> TokenKind {
        if self.template {
            TokenKind::TstringEnd
        } else {
            TokenKind::FstringEnd
        }
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Literal(Literal),
    Field { literal: Literal, level: usize },
    Format { literal: Literal, level: usize },
}

#[derive(Clone, Copy)]
struct Bracket {
    byte: u8,
    at: usize,
    line: u32,
}

/// Facts the parser needs from the same source walk. Standalone tokenization
/// doesn't collect them or allocate the AST's line index.
struct ParserScan {
    starts: Vec<u32>,
    ascii_names: bool,
}

struct Lexer<'src, 'scan> {
    scan: Option<&'scan mut ParserScan>,
    src: &'src str,
    bytes: &'src [u8],
    at: usize,
    line: u32,
    line_start: bool,
    logical_line: bool,
    indents: Vec<(u32, u32)>,
    brackets: Vec<Bracket>,
    modes: Vec<Mode>,
    literal_depth: usize,
    tokens: Vec<Token>,
    /// Whether `# type:` comments become `TYPE_COMMENT` tokens and type ignores.
    type_comments: bool,
    /// Whether the current physical line was entered through a `\` continuation.
    continued: bool,
    type_ignores: Vec<TypeIgnore>,
}

/// Tokens produced before the first lexical error, plus that error.
pub struct Lexed {
    /// Every token before the error (or all tokens), always ending with an ENDMARKER;
    /// when `error` is set the ENDMARKER is synthetic and sits at the error's offset.
    pub tokens: Vec<Token>,
    /// The first lexical error, if the source has one.
    pub error: Option<SyntaxError>,
    /// The `# type: ignore` comments before the error, when type comments were requested.
    pub type_ignores: Vec<TypeIgnore>,
}

impl Lexed {
    fn failed(mut tokens: Vec<Token>, error: SyntaxError, type_ignores: Vec<TypeIgnore>) -> Self {
        tokens.push(Token {
            kind: TokenKind::EndMarker,
            keyword: None,
            span: Span::empty(error.span.lo),
        });
        Self {
            tokens,
            error: Some(error),
            type_ignores,
        }
    }
}

/// Decoded source → tokens, ending with ENDMARKER.
pub fn tokenize(src: &str) -> Result<Vec<Token>, SyntaxError> {
    let Lexed { tokens, error, .. } = tokenize_prefix(src);
    match error {
        Some(error) => Err(error),
        None => Ok(tokens),
    }
}

/// Tokenizes as far as the source is lexically valid.
pub fn tokenize_prefix(src: &str) -> Lexed {
    tokenize_prefix_with(src, false)
}

/// [`tokenize_prefix`], optionally with CPython's `type_comments` tokenizer mode.
///
/// In that mode a comment `# type: ignore` (optionally followed by a tag that does
/// not continue the word) becomes a [`TypeIgnore`], and any other `# type:` comment a
/// `TYPE_COMMENT` token spanning its text; a `TYPE_COMMENT` alone on its line ends a
/// logical line like a statement does.
pub fn tokenize_prefix_with(src: &str, type_comments: bool) -> Lexed {
    tokenize_internal(src, type_comments, None)
}

/// Tokenizes for the parser, collecting its physical line starts without a
/// second pass. A lexical error may stop mid-file; diagnostics in that case
/// still get the full index, not just the prefix that produced tokens.
pub(crate) fn for_parser(src: &str, type_comments: bool) -> (Lexed, LineIndex, bool) {
    let mut scan = ParserScan { starts: vec![0], ascii_names: true };
    let lexed = tokenize_internal(src, type_comments, Some(&mut scan));
    let lines = if lexed.error.is_some() {
        LineIndex::new(src)
    } else {
        LineIndex::from_starts(scan.starts, src.len())
    };
    (lexed, lines, scan.ascii_names)
}

fn tokenize_internal(src: &str, type_comments: bool, scan: Option<&mut ParserScan>) -> Lexed {
    if u32::try_from(src.len()).is_err() {
        return Lexed::failed(
            Vec::new(),
            SyntaxError::new(
                SyntaxErrorKind::Syntax,
                "source is too large",
                0,
                Span::empty(0),
            ),
            Vec::new(),
        );
    }
    if let Some(at) = NUL.find::<Utf8>(src.as_bytes()) {
        return Lexed::failed(
            Vec::new(),
            SyntaxError::new(
                SyntaxErrorKind::Syntax,
                "source code string cannot contain null bytes",
                0,
                Span::empty(at as u32),
            ),
            Vec::new(),
        );
    }
    let mut lexer = Lexer {
        scan,
        src,
        bytes: src.as_bytes(),
        at: 0,
        line: 1,
        line_start: true,
        logical_line: false,
        indents: vec![(0, 0)],
        brackets: Vec::new(),
        modes: Vec::new(),
        literal_depth: 0,
        // Python code averages two to four bytes per token.
        tokens: Vec::with_capacity(src.len() / 2 + 8),
        type_comments,
        continued: false,
        type_ignores: Vec::new(),
    };
    match lexer.run() {
        Ok(()) => Lexed {
            tokens: lexer.tokens,
            error: None,
            type_ignores: lexer.type_ignores,
        },
        Err(error) => Lexed::failed(lexer.tokens, error, lexer.type_ignores),
    }
}

impl Lexer<'_, '_> {
    /// The offset just past a physical LF, including escapes and literal text.
    #[inline]
    fn crossed_lf(&mut self, end: usize) {
        self.line += 1;
        if let Some(scan) = &mut self.scan {
            scan.starts.push(end as u32);
        }
    }
    fn run(&mut self) -> Result<(), SyntaxError> {
        while self.at < self.bytes.len() {
            match self.modes.last().copied() {
                Some(Mode::Literal(literal)) => self.middle(literal, None)?,
                Some(Mode::Format { literal, level }) => self.middle(literal, Some(level))?,
                _ => self.code()?,
            }
        }
        if let Some(bracket) = self.brackets.last() {
            // EOF is detected only after all tokens following the opener have
            // been returned. Keep that full prefix, but diagnose the opener.
            return Err(Self::error_at("unclosed bracket", bracket.line, bracket.at));
        }
        if let Some(mode) = self.modes.last() {
            let literal = match *mode {
                Mode::Literal(literal)
                | Mode::Field { literal, .. }
                | Mode::Format { literal, .. } => literal,
            };
            return Err(self.unterminated_literal(literal));
        }
        if self.logical_line {
            self.emit(TokenKind::Newline, self.at, self.at);
        }
        while self.indents.len() > 1 {
            self.indents.pop();
            self.emit(TokenKind::Dedent, self.at, self.at);
        }
        self.emit(TokenKind::EndMarker, self.at, self.at);
        Ok(())
    }

    fn emit(&mut self, kind: TokenKind, lo: usize, hi: usize) {
        let keyword = if kind == TokenKind::Name {
            Keyword::from_ident(&self.src[lo..hi])
        } else {
            None
        };
        self.tokens.push(Token {
            kind,
            keyword,
            span: Span::new(lo as u32, hi as u32),
        });
    }

    fn error_at(message: &str, line: u32, at: usize) -> SyntaxError {
        SyntaxError::new(
            SyntaxErrorKind::Syntax,
            message,
            line,
            Span::empty(at as u32),
        )
    }

    fn error(&self, message: &str) -> SyntaxError {
        Self::error_at(message, self.line, self.at)
    }

    /// A CPython tokenizer error (`_PyTokenizer_syntaxerror`) at `at`.
    fn tok_error_at(message: &str, line: u32, at: usize) -> SyntaxError {
        Self::error_at(message, line, at).from_tokenizer()
    }

    fn tok_error(&self, message: &str) -> SyntaxError {
        Self::tok_error_at(message, self.line, self.at)
    }

    /// The line CPython's tokenizer is on when it stops at `self.at`: at the end of a source
    /// ending in a newline, the last line, not the empty one after it.
    fn detected_line(&self) -> u32 {
        if self.at >= self.bytes.len() && self.bytes.ends_with(b"\n") {
            self.line - 1
        } else {
            self.line
        }
    }

    /// CPython's `unterminated [triple-quoted ]f-string literal` (or t-string) for `literal`,
    /// reported at its start.
    fn unterminated_literal(&self, literal: Literal) -> SyntaxError {
        let triple = if literal.width == 3 {
            "triple-quoted "
        } else {
            ""
        };
        Self::tok_error_at(
            &format!(
                "unterminated {triple}{}-string literal (detected at line {})",
                literal.prefix(),
                self.detected_line()
            ),
            literal.line,
            literal.start,
        )
    }

    fn byte(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    /// Classifies the comment from `self.at` to `end` as CPython's tokenizer does in
    /// `type_comments` mode: the prefix is `#`, spaces or tabs, `type:`, spaces or tabs.
    fn type_comment(&mut self, end: usize) {
        let comment = &self.bytes[self.at..end];
        let skip_blanks = |mut at: usize| {
            while matches!(comment.get(at), Some(b' ' | b'\t')) {
                at += 1;
            }
            at
        };
        let after_hash = skip_blanks(1);
        if !comment[after_hash..].starts_with(b"type:") {
            return;
        }
        let value = self.at + skip_blanks(after_hash + 5);
        let text = &self.bytes[value..end];
        let is_ignore = text.starts_with(b"ignore")
            && text
                .get(6)
                .is_none_or(|&byte| byte < 128 && !byte.is_ascii_alphanumeric());
        if !is_ignore {
            self.emit(TokenKind::TypeComment, value, end);
            self.logical_line = true;
            return;
        }
        let line_lo = self.src[..self.at].rfind('\n').map_or(0, |at| at + 1);
        let blank = !self.continued
            && self.bytes[line_lo..self.at]
                .iter()
                .all(|&byte| CLASSES[byte as usize] & SPACE != 0);
        let mut tag = String::from(&self.src[value + 6..end]);
        // Alone on its line, the comment takes the line's newline with it.
        if blank {
            tag.push('\n');
        }
        self.type_ignores.push(TypeIgnore {
            line: self.line,
            tag: tag.into(),
        });
    }

    fn indentation(&mut self) -> Result<(), SyntaxError> {
        let mut lo = self.at;
        let mut column = 0;
        let mut alternate = 0;
        let mut continuation = (0, 0);
        // A tab is eight columns in the main stack and one in the alternate
        // stack. Agreement in both makes indentation independent of tab width.
        loop {
            while let Some(byte) = self.byte() {
                match byte {
                    b' ' => {
                        column += 1;
                        alternate += 1;
                    }
                    b'\t' => {
                        column = (column / 8 + 1) * 8;
                        alternate += 1;
                    }
                    b'\x0c' => {
                        column = 0;
                        alternate = 0;
                    }
                    _ => break,
                }
                self.at += 1;
            }
            if self.byte() != Some(b'\\') {
                break;
            }
            if self.at + 1 == self.bytes.len() {
                return Err(Self::error_at(
                    "unexpected EOF while parsing",
                    self.line,
                    self.at + 1,
                ));
            }
            if self.bytes.get(self.at + 1) != Some(&b'\n') {
                return Err(self.error("unexpected character after line continuation character"));
            }
            if continuation.0 == 0 {
                continuation = (column, alternate);
            }
            self.at += 2;
            self.crossed_lf(self.at);
            if self.at == self.bytes.len() {
                return Err(Self::error_at(
                    "unexpected EOF while parsing",
                    self.line - 1,
                    self.at - 1,
                ));
            }
            // The INDENT span belongs to the final physical line, but the
            // indentation width is the first nonzero continuation-line width.
            lo = self.at;
            column = 0;
            alternate = 0;
        }
        if continuation.0 != 0 {
            (column, alternate) = continuation;
        }
        self.line_start = false;
        if matches!(self.byte(), None | Some(b'\n' | b'#')) {
            return Ok(());
        }
        let (previous, alt_previous) = *self.indents.last().expect("base indentation");
        let tab_error = match column.cmp(&previous) {
            Ordering::Equal => alternate != alt_previous,
            Ordering::Greater => {
                if self.indents.len() == 100 {
                    return Err(SyntaxError::new(
                        SyntaxErrorKind::Indentation,
                        "too many levels of indentation",
                        self.line,
                        Span::new(lo as u32, self.at as u32),
                    ));
                }
                if alternate <= alt_previous {
                    true
                } else {
                    self.indents.push((column, alternate));
                    self.emit(TokenKind::Indent, lo, self.at);
                    false
                }
            }
            Ordering::Less => {
                while self
                    .indents
                    .last()
                    .is_some_and(|&(indent, _)| indent > column)
                {
                    self.indents.pop();
                    self.emit(TokenKind::Dedent, self.at, self.at);
                }
                let &(indent, alt_indent) = self.indents.last().expect("base indentation");
                if column != indent {
                    return Err(SyntaxError::new(
                        SyntaxErrorKind::Indentation,
                        "unindent does not match any outer indentation level",
                        self.line,
                        Span::new(lo as u32, self.at as u32),
                    ));
                }
                alternate != alt_indent
            }
        };
        if tab_error {
            return Err(SyntaxError::new(
                SyntaxErrorKind::Tab,
                "inconsistent use of tabs and spaces in indentation",
                self.line,
                Span::new(lo as u32, self.at as u32),
            ));
        }
        Ok(())
    }

    fn code(&mut self) -> Result<(), SyntaxError> {
        if self.line_start {
            if self.brackets.is_empty() && self.modes.is_empty() {
                self.indentation()?;
            } else {
                self.line_start = false;
            }
        }
        let Some(byte) = self.byte() else {
            return Ok(());
        };
        if CLASSES[byte as usize] & SPACE != 0 {
            // Including indentation on continuation lines (inside brackets), which
            // carries no INDENT/DEDENT. One dispatch consumes the whole run.
            self.at += 1;
            while self.byte().is_some_and(|b| CLASSES[b as usize] & SPACE != 0) {
                self.at += 1;
            }
            return Ok(());
        }
        if byte == b'#' {
            let end = self.at
                + LF.find::<Utf8>(&self.bytes[self.at..])
                    .unwrap_or(self.bytes.len() - self.at);
            if self.type_comments {
                self.type_comment(end);
            }
            self.at = end;
            return Ok(());
        }
        if byte == b'\n' {
            let lo = self.at;
            self.at += 1;
            self.crossed_lf(self.at);
            self.line_start = true;
            self.continued = false;
            if self.brackets.is_empty() && self.logical_line {
                self.emit(TokenKind::Newline, lo, self.at);
                self.logical_line = false;
            }
            return Ok(());
        }
        if byte == b'\\' {
            let lo = self.at;
            self.at += 1;
            // A continuation at the end of the input (CPython's tokenizer adds the missing
            // newline): the parser's "unexpected EOF while parsing" after the backslash, or the
            // open bracket's error.
            let at_end = match self.byte() {
                None => true,
                Some(b'\n') => self.at + 1 == self.bytes.len(),
                Some(_) => false,
            };
            if at_end {
                if self.brackets.is_empty() {
                    return Err(Self::error_at(
                        "unexpected EOF while parsing",
                        self.line,
                        self.at,
                    ));
                }
                self.at = self.bytes.len();
                return Ok(());
            }
            if self.byte() != Some(b'\n') {
                return Err(Self::error_at(
                    "unexpected character after line continuation character",
                    self.line,
                    lo,
                ));
            }
            self.at += 1;
            self.crossed_lf(self.at);
            self.line_start = false;
            self.continued = true;
            return Ok(());
        }
        self.logical_line = true;
        let lo = self.at;
        if matches!(byte, b'\'' | b'"') {
            return self.string(lo, lo);
        }
        if CLASSES[byte as usize] & IDENT_START != 0 {
            self.at += 1;
            while self.byte().is_some_and(|b| CLASSES[b as usize] & ASCII_CONTINUE != 0) {
                self.at += 1;
            }
            let unicode = !byte.is_ascii() || self.byte().is_some_and(|b| !b.is_ascii());
            if unicode {
                while self.byte().is_some_and(|b| CLASSES[b as usize] & IDENT_CONTINUE != 0) {
                    self.at += 1;
                }
            }
            if matches!(self.byte(), Some(b'\'' | b'"')) {
                let prefix = &self.bytes[lo..self.at];
                if is_prefix(prefix) {
                    return self.string(lo, self.at);
                }
                if let Some(message) = incompatible_prefixes(prefix) {
                    return Err(SyntaxError::new(
                        SyntaxErrorKind::Syntax,
                        message,
                        self.line,
                        Span::new(lo as u32, self.at as u32),
                    ));
                }
            }
            if unicode {
                if let Some(scan) = &mut self.scan {
                    scan.ascii_names = false;
                }
                let mut chars = self.src[lo..self.at].char_indices();
                let valid_start = chars
                    .next()
                    .is_some_and(|(_, ch)| ch == '_' || unicode::is_xid_start(u32::from(ch)));
                if !valid_start {
                    return Err(Self::tok_error_at(
                        "invalid character in identifier",
                        self.line,
                        lo,
                    ));
                }
                if let Some((offset, _)) = chars.find(|&(_, ch)| !identifier_continue(ch)) {
                    return Err(Self::tok_error_at(
                        "invalid character in identifier",
                        self.line,
                        lo + offset,
                    ));
                }
            }
            self.emit(TokenKind::Name, lo, self.at);
            return Ok(());
        }
        if CLASSES[byte as usize] & DIGIT != 0
            || byte == b'.' && self.bytes.get(lo + 1).is_some_and(u8::is_ascii_digit)
        {
            return self.number();
        }
        if let Some(Mode::Field { literal, level }) = self.modes.last().copied()
            && self.brackets.len() == level
        {
            if byte == b':' {
                self.at += 1;
                self.emit(TokenKind::Colon, lo, self.at);
                *self.modes.last_mut().expect("field mode") = Mode::Format { literal, level };
                return Ok(());
            }
            if byte == b'}' {
                self.brackets.pop();
                self.modes.pop();
                self.at += 1;
                self.emit(TokenKind::Rbrace, lo, self.at);
                return Ok(());
            }
        }
        let (kind, width) =
            operator(&self.bytes[lo..]).ok_or_else(|| self.error("invalid syntax"))?;
        if matches!(kind, TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace) {
            self.open(byte, lo)?;
        } else if matches!(kind, TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace) {
            let Some(opening) = self.brackets.pop() else {
                cold_path();
                return Err(self.tok_error(&format!("unmatched '{}'", char::from(byte))));
            };
            if !matches!(
                (opening.byte, byte),
                (b'(', b')') | (b'[', b']') | (b'{', b'}')
            ) {
                return Err(self.mismatched_bracket(opening, byte));
            }
        }
        self.at += width;
        self.emit(kind, lo, self.at);
        Ok(())
    }

    /// The error for the closing bracket `byte` after `opening` (already popped).
    #[cold]
    #[inline(never)]
    fn mismatched_bracket(&self, opening: Bracket, byte: u8) -> SyntaxError {
        // The replacement field's own `{` (CPython's "unmatched" for f"{a)}").
        if let Some(Mode::Field { literal, level }) = self.modes.last()
            && *level == self.brackets.len() + 1
        {
            let prefix = if literal.template { 't' } else { 'f' };
            return self.tok_error(&format!(
                "{prefix}-string: unmatched '{}'",
                char::from(byte)
            ));
        }
        let mut message = format!(
            "closing parenthesis '{}' does not match opening parenthesis '{}'",
            char::from(byte),
            char::from(opening.byte)
        );
        if opening.line != self.line {
            write!(message, " on line {}", opening.line).expect("writing to a String");
        }
        self.tok_error(&message)
    }

    fn open(&mut self, byte: u8, at: usize) -> Result<(), SyntaxError> {
        if self.brackets.len() == 200 {
            cold_path();
            return Err(self.tok_error("too many nested parentheses"));
        }
        self.brackets.push(Bracket {
            byte,
            at,
            line: self.line,
        });
        Ok(())
    }

    /// `invalid <kind> literal` where CPython's tokenizer reports it: its cursor is just past
    /// `at`, the last character of the malformed number.
    fn number_error(&self, kind: &str, at: usize) -> SyntaxError {
        Self::tok_error_at(&format!("invalid {kind} literal"), self.line, at)
    }

    /// Digits of `radix` with single underscores between them; a decimal digit an octal or
    /// binary literal cannot hold is `invalid digit 'd' in <kind> literal`.
    fn digits(&mut self, radix: u8, kind: &str) -> Result<usize, SyntaxError> {
        let mut count = 0;
        loop {
            match self.byte() {
                Some(byte) if digit(byte, radix) => {
                    self.at += 1;
                    count += 1;
                }
                Some(byte) if byte.is_ascii_digit() => {
                    cold_path();
                    return Err(self.invalid_digit(byte, kind));
                }
                Some(b'_') => {
                    self.at += 1;
                    match self.byte() {
                        Some(byte) if digit(byte, radix) => {}
                        Some(byte) if byte.is_ascii_digit() => {
                            cold_path();
                            return Err(self.invalid_digit(byte, kind));
                        }
                        _ => {
                            cold_path();
                            return Err(self.number_error(kind, self.at - 1));
                        }
                    }
                }
                _ => return Ok(count),
            }
        }
    }

    /// `invalid digit 'd' in octal literal` (or binary), past the digit at the cursor.
    fn invalid_digit(&self, byte: u8, kind: &str) -> SyntaxError {
        let message = format!("invalid digit '{}' in {kind} literal", char::from(byte));
        Self::tok_error_at(&message, self.line, self.at)
    }

    fn number(&mut self) -> Result<(), SyntaxError> {
        let lo = self.at;
        let radix = if self.byte() == Some(b'0') {
            match self.bytes.get(lo + 1) {
                Some(b'x' | b'X') => 16,
                Some(b'o' | b'O') => 8,
                Some(b'b' | b'B') => 2,
                _ => 10,
            }
        } else {
            10
        };
        if radix != 10 {
            let kind = match radix {
                16 => "hexadecimal",
                8 => "octal",
                _ => "binary",
            };
            self.at += 2;
            if self.byte() == Some(b'_') {
                self.at += 1;
            }
            match self.byte() {
                Some(byte) if digit(byte, radix) => {}
                Some(byte) if byte.is_ascii_digit() => return Err(self.invalid_digit(byte, kind)),
                _ => return Err(self.number_error(kind, self.at - 1)),
            }
            self.digits(radix, kind)?;
            self.number_end(kind)?;
            self.emit(TokenKind::Number, lo, self.at);
            return Ok(());
        }
        let mut float = self.byte() == Some(b'.');
        let digits = if float {
            0
        } else {
            self.digits(10, "decimal")?
        };
        let integer_hi = self.at;
        if self.byte() == Some(b'.') {
            float = true;
            self.at += 1;
            if self.byte().is_some_and(|byte| byte.is_ascii_digit()) {
                self.digits(10, "decimal")?;
            }
        }
        if matches!(self.byte(), Some(b'e' | b'E')) {
            float = true;
            let exponent = self.at;
            self.at += 1;
            if matches!(self.byte(), Some(b'+' | b'-')) {
                self.at += 1;
                if !self.byte().is_some_and(|byte| byte.is_ascii_digit()) {
                    cold_path();
                    return Err(self.number_error("decimal", self.at - 1));
                }
                self.digits(10, "decimal")?;
            } else if self.byte().is_some_and(|byte| byte.is_ascii_digit()) {
                self.digits(10, "decimal")?;
            } else if self.src[exponent..].starts_with("else")
                && self.keyword_boundary(exponent + 4)
            {
                // `else` can touch a number in a conditional expression.
                self.at = exponent;
                float = self.src[lo..self.at].contains('.');
            } else {
                return Err(self.number_error("decimal", exponent - 1));
            }
        }
        let imaginary = matches!(self.byte(), Some(b'j' | b'J'));
        if imaginary {
            self.at += 1;
        }
        if !float && !imaginary {
            if self.bytes[lo] == b'0'
                && self.bytes[lo..integer_hi]
                    .iter()
                    .any(|byte| matches!(byte, b'1'..=b'9'))
            {
                cold_path();
                return Err(Self::error_at(
                    "leading zeros in decimal integer literals are not permitted; use an 0o prefix for octal integers",
                    self.line,
                    lo,
                ));
            }
            if self.bytes[lo] != b'0'
                && let Some(message) = crate::int_literal_too_long(digits)
            {
                cold_path();
                return Err(Self::error_at(&message, self.line, lo));
            }
        }
        self.number_end(if imaginary { "imaginary" } else { "decimal" })?;
        self.emit(TokenKind::Number, lo, self.at);
        Ok(())
    }

    fn keyword_boundary(&self, at: usize) -> bool {
        self.bytes
            .get(at)
            .is_none_or(|&byte| CLASSES[byte as usize] & IDENT_CONTINUE == 0)
    }

    /// CPython's `verify_end_of_number`: an ASCII identifier character right after a number
    /// is an error, except the keywords a number may touch (the parser warns about those).
    fn number_end(&self, kind: &str) -> Result<(), SyntaxError> {
        if self
            .byte()
            .is_some_and(|byte| byte.is_ascii() && CLASSES[byte as usize] & IDENT_CONTINUE != 0)
        {
            cold_path();
            for word in ["and", "else", "for", "if", "in", "is", "not", "or"] {
                if self.src[self.at..].starts_with(word)
                    && self.keyword_boundary(self.at + word.len())
                {
                    return Ok(());
                }
            }
            return Err(self.number_error(kind, self.at - 1));
        }
        Ok(())
    }

    fn string(&mut self, lo: usize, quote_at: usize) -> Result<(), SyntaxError> {
        let prefix = &self.bytes[lo..quote_at];
        let quote = self.bytes[quote_at];
        let width = if self
            .bytes
            .get(quote_at..quote_at + 3)
            .is_some_and(|bytes| bytes == [quote; 3])
        {
            3
        } else {
            1
        };
        let literal = Literal {
            quote,
            width,
            raw: prefix.iter().any(|byte| matches!(byte, b'r' | b'R')),
            template: prefix.iter().any(|byte| matches!(byte, b't' | b'T')),
            line: self.line,
            start: lo,
        };
        self.at = quote_at + width;
        if literal.template || prefix.iter().any(|byte| matches!(byte, b'f' | b'F')) {
            if self.literal_depth == 149 {
                return Err(self.tok_error("too many nested f-strings or t-strings"));
            }
            self.literal_depth += 1;
            self.emit(literal.start_kind(), lo, self.at);
            self.modes.push(Mode::Literal(literal));
            return Ok(());
        }
        let special = if quote == b'\'' {
            STRING_SINGLE
        } else {
            STRING_DOUBLE
        };
        let mut escaped_quote = false;
        loop {
            self.at += special
                .find::<Utf8>(&self.bytes[self.at..])
                .unwrap_or(self.bytes.len() - self.at);
            let Some(byte) = self.byte() else { break };
            if self.closing(literal) {
                self.at += width;
                self.emit(TokenKind::String, lo, self.at);
                return Ok(());
            }
            if byte == b'\n' {
                if width == 1 {
                    return Err(self.unterminated_string(literal, escaped_quote));
                }
                self.crossed_lf(self.at + 1);
            } else if byte == b'\\' {
                self.at += 1;
                match self.byte() {
                    Some(b'\n') => self.crossed_lf(self.at + 1),
                    Some(byte) if byte == quote => escaped_quote = true,
                    _ => {}
                }
                if self.at == self.bytes.len() {
                    break;
                }
            }
            self.at += 1;
        }
        Err(self.unterminated_string(literal, escaped_quote))
    }

    /// CPython's error for the plain string `literal` running to the end of its line or of
    /// the source. Inside a replacement field, a string opened by the f-string's own quotes is
    /// the field's missing `}`.
    fn unterminated_string(&self, literal: Literal, escaped_quote: bool) -> SyntaxError {
        if let Some(&Mode::Field {
            literal: outer,
            level,
        }) = self.modes.last()
            && outer.quote == literal.quote
            && outer.width == literal.width
        {
            let opened = self
                .brackets
                .get(level - 1)
                .map_or(literal.line, |b| b.line);
            let message = if opened == literal.line {
                format!("{}-string: expecting '}}'", outer.prefix())
            } else {
                format!(
                    "{}-string: expecting '}}' to close '{{' on line {opened}",
                    outer.prefix()
                )
            };
            return Self::tok_error_at(&message, literal.line, literal.start);
        }
        let detected = self.detected_line();
        let message = if literal.width == 3 {
            format!("unterminated triple-quoted string literal (detected at line {detected})")
        } else if escaped_quote {
            format!(
                "unterminated string literal (detected at line {detected}); perhaps you escaped the end quote?"
            )
        } else {
            format!("unterminated string literal (detected at line {detected})")
        };
        Self::tok_error_at(&message, literal.line, literal.start)
    }

    fn closing(&self, literal: Literal) -> bool {
        self.bytes
            .get(self.at..self.at + literal.width)
            .is_some_and(|bytes| bytes.iter().all(|&byte| byte == literal.quote))
    }

    fn middle(&mut self, literal: Literal, format_level: Option<usize>) -> Result<(), SyntaxError> {
        let lo = self.at;
        let special = if literal.quote == b'\'' {
            MIDDLE_SINGLE
        } else {
            MIDDLE_DOUBLE
        };
        loop {
            self.at += special
                .find::<Utf8>(&self.bytes[self.at..])
                .unwrap_or(self.bytes.len() - self.at);
            let Some(byte) = self.byte() else {
                return Err(self.unterminated_literal(literal));
            };
            if self.closing(literal) {
                if format_level.is_some() {
                    return Err(self.error(&format!(
                        "{}-string: expecting '}}', or format specs",
                        literal.prefix()
                    )));
                }
                if lo != self.at {
                    self.emit(literal.middle_kind(), lo, self.at);
                }
                let end_lo = self.at;
                self.at += literal.width;
                self.emit(literal.end_kind(), end_lo, self.at);
                self.modes.pop();
                self.literal_depth -= 1;
                return Ok(());
            }
            if byte == b'{' || byte == b'}' {
                if format_level.is_none() && self.bytes.get(self.at + 1) == Some(&byte) {
                    self.at += 2;
                    continue;
                }
                if lo != self.at {
                    self.emit(literal.middle_kind(), lo, self.at);
                }
                let brace_lo = self.at;
                if byte == b'{' {
                    if format_level.is_some()
                        && self
                            .modes
                            .iter()
                            .rev()
                            .take_while(|mode| !matches!(mode, Mode::Literal(_)))
                            .count()
                            >= 3
                    {
                        // CPython reports it with its cursor on the `{`: one column before.
                        let before = self.src[..brace_lo]
                            .char_indices()
                            .next_back()
                            .map_or(0, |(at, _)| at);
                        return Err(Self::tok_error_at(
                            &format!("{}-string: expressions nested too deeply", literal.prefix()),
                            self.line,
                            before,
                        ));
                    }
                    self.open(byte, brace_lo)?;
                    self.at += 1;
                    self.emit(TokenKind::Lbrace, brace_lo, self.at);
                    self.modes.push(Mode::Field {
                        literal,
                        level: self.brackets.len(),
                    });
                } else if format_level.is_some() {
                    self.brackets.pop();
                    self.at += 1;
                    self.emit(TokenKind::Rbrace, brace_lo, self.at);
                    self.modes.pop();
                } else {
                    return Err(self.tok_error(&format!(
                        "{}-string: single '}}' is not allowed",
                        literal.prefix()
                    )));
                }
                return Ok(());
            }
            if byte == b'\n' {
                if literal.width == 1 {
                    if format_level.is_some() {
                        let prefix = literal.prefix();
                        return Err(self.tok_error(&format!(
                            "{prefix}-string: newlines are not allowed in format specifiers for single quoted {prefix}-strings"
                        )));
                    }
                    return Err(self.unterminated_literal(literal));
                }
                self.crossed_lf(self.at + 1);
            } else if byte == b'\\' {
                self.at += 1;
                match self.byte() {
                    Some(b'\n') => {
                        self.crossed_lf(self.at + 1);
                        self.at += 1;
                    }
                    Some(b'{' | b'}') => {}
                    Some(b'N') if !literal.raw && self.bytes.get(self.at + 1) == Some(&b'{') => {
                        self.at += 2;
                        // CPython's tokenizer still ends the literal at its closing quote.
                        while self.byte().is_some_and(|byte| byte != b'}') && !self.closing(literal)
                        {
                            if self.byte() == Some(b'\n') {
                                if literal.width == 1 {
                                    return Err(self.unterminated_literal(literal));
                                }
                                self.crossed_lf(self.at + 1);
                            }
                            self.at += 1;
                        }
                        if self.byte() == Some(b'}') {
                            self.at += 1;
                        }
                    }
                    Some(_) => {
                        self.at += 1;
                    }
                    None => {}
                }
                continue;
            }
            self.at += 1;
        }
    }
}

fn identifier_continue(ch: char) -> bool {
    // The interpreter's Unicode 17 database, as CPython 3.15's tokenizer uses it; `XID_Continue`
    // already admits the join controls and the Japanese middle dots.
    unicode::is_xid_continue(u32::from(ch))
}

const fn digit(byte: u8, radix: u8) -> bool {
    match radix {
        2 => matches!(byte, b'0' | b'1'),
        8 => matches!(byte, b'0'..=b'7'),
        10 => byte.is_ascii_digit(),
        16 => byte.is_ascii_hexdigit(),
        _ => false,
    }
}

/// CPython's error for distinct string-prefix letters that cannot combine (`ub''`, `ft""`),
/// checked in its order: `u` with `b`, `r`, `f`, `t`, then `b` with `f`, `t`, then `f` with `t`.
/// `None` when `prefix` is not made of distinct prefix letters (it is a name).
fn incompatible_prefixes(prefix: &[u8]) -> Option<&'static str> {
    let mut seen = [false; 5];
    for byte in prefix {
        let index = b"bruft"
            .iter()
            .position(|&letter| letter == byte.to_ascii_lowercase())?;
        if seen[index] {
            return None;
        }
        seen[index] = true;
    }
    let [b, r, u, f, t] = seen;
    let message = if u && b {
        "'u' and 'b' prefixes are incompatible"
    } else if u && r {
        "'u' and 'r' prefixes are incompatible"
    } else if u && f {
        "'u' and 'f' prefixes are incompatible"
    } else if u && t {
        "'u' and 't' prefixes are incompatible"
    } else if b && f {
        "'b' and 'f' prefixes are incompatible"
    } else if b && t {
        "'b' and 't' prefixes are incompatible"
    } else if f && t {
        "'f' and 't' prefixes are incompatible"
    } else {
        return None;
    };
    Some(message)
}

const fn is_prefix(prefix: &[u8]) -> bool {
    match prefix {
        [a] => matches!(a.to_ascii_lowercase(), b'b' | b'r' | b'u' | b'f' | b't'),
        [a, b] => matches!(
            (a.to_ascii_lowercase(), b.to_ascii_lowercase()),
            (b'b' | b'f' | b't', b'r') | (b'r', b'b' | b'f' | b't')
        ),
        _ => false,
    }
}

fn operator(bytes: &[u8]) -> Option<(TokenKind, usize)> {
    use TokenKind::*;
    let first = *bytes.first()?;
    let second = bytes.get(1).copied();
    let third = bytes.get(2).copied();
    let triple = match (first, second, third) {
        (b'.', Some(b'.'), Some(b'.')) => Some(Ellipsis),
        (b'<', Some(b'<'), Some(b'=')) => Some(LeftShiftEqual),
        (b'>', Some(b'>'), Some(b'=')) => Some(RightShiftEqual),
        (b'*', Some(b'*'), Some(b'=')) => Some(DoubleStarEqual),
        (b'/', Some(b'/'), Some(b'=')) => Some(DoubleSlashEqual),
        _ => None,
    };
    if let Some(kind) = triple {
        return Some((kind, 3));
    }
    let pair = match (first, second) {
        (b'=', Some(b'=')) => Some(EqEqual),
        (b'!', Some(b'=')) => Some(NotEqual),
        (b'<', Some(b'=')) => Some(LessEqual),
        (b'>', Some(b'=')) => Some(GreaterEqual),
        (b'<', Some(b'<')) => Some(LeftShift),
        (b'>', Some(b'>')) => Some(RightShift),
        (b'*', Some(b'*')) => Some(DoubleStar),
        (b'/', Some(b'/')) => Some(DoubleSlash),
        (b'+', Some(b'=')) => Some(PlusEqual),
        (b'-', Some(b'=')) => Some(MinEqual),
        (b'*', Some(b'=')) => Some(StarEqual),
        (b'/', Some(b'=')) => Some(SlashEqual),
        (b'%', Some(b'=')) => Some(PercentEqual),
        (b'&', Some(b'=')) => Some(AmperEqual),
        (b'|', Some(b'=')) => Some(VbarEqual),
        (b'^', Some(b'=')) => Some(CircumflexEqual),
        (b'@', Some(b'=')) => Some(AtEqual),
        (b'-', Some(b'>')) => Some(Rarrow),
        (b':', Some(b'=')) => Some(ColonEqual),
        _ => None,
    };
    if let Some(kind) = pair {
        return Some((kind, 2));
    }
    let kind = match first {
        b'(' => Lpar,
        b')' => Rpar,
        b'[' => Lsqb,
        b']' => Rsqb,
        b':' => Colon,
        b',' => Comma,
        b';' => Semi,
        b'+' => Plus,
        b'-' => Minus,
        b'*' => Star,
        b'/' => Slash,
        b'|' => Vbar,
        b'&' => Amper,
        b'<' => Less,
        b'>' => Greater,
        b'=' => Equal,
        b'.' => Dot,
        b'%' => Percent,
        b'{' => Lbrace,
        b'}' => Rbrace,
        b'~' => Tilde,
        b'^' => Circumflex,
        b'@' => At,
        b'!' => Exclamation,
        _ => return None,
    };
    Some((kind, 1))
}

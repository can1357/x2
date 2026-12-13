//! Hand-written lexer turning `TypeScript`/`JavaScript` source text into tokens.
//!
//! [`lex`] scans the whole file up front into an arena-backed token vector ending in exactly one
//! [`TokenKind::Eof`], following the conventions documented in [`crate::token`]:
//! every `>` is its own [`TokenKind::Gt`], contextual keywords are identifiers,
//! regular expressions are told apart from division by the previous token, and
//! template literals are split at their substitutions (tracked with a stack of
//! brace depths, so substitutions nest arbitrarily).
//!
//! In a JSX file ([`lex_jsx`]) a `<` where a regular expression could start begins a JSX
//! element, lexed whole as Bun's lexer does inside elements: names with `-` and `ns:`,
//! attribute strings without escapes, text with entities decoded and line breaks
//! collapsed, and the ordinary tokens of `{…}` expression containers. A `<` that does not
//! lex as an element (a type parameter list in a type, say) stays a plain `<`, and why it
//! failed is kept for the parser to report should that `<` begin an expression. The
//! `@jsx`, `@jsxFrag`, `@jsxRuntime` and `@jsxImportSource` pragmas of every comment are
//! collected on the way ([`JsxPragmas`]).

use std::collections::HashMap;
use std::num::IntErrorKind;

use bumpalo::Bump;
use bumpalo::collections::{String as BumpString, Vec as BumpVec};

use crate::CompileError;
use crate::jsx_entities;
use crate::token::{Literal, RegexLiteral, Span, TemplateChunk, Token, TokenKind};

/// Bun's error for input ending inside a JSX element.
const UNEXPECTED_END: &str = "Unexpected end of file";

/// `Number.MAX_SAFE_INTEGER` (`2^53 - 1`).
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Splits `source` into tokens, ending with exactly one [`TokenKind::Eof`].
///
/// A leading byte order mark and a `#!` hashbang line are skipped. Spans are byte
/// offsets into `source` with 1-based lines and `char` columns.
pub fn lex<'a>(source: &'a str, arena: &'a Bump) -> Result<BumpVec<'a, Token<'a>>, CompileError> {
    if u32::try_from(source.len()).is_err() {
        return Err(CompileError::new("source file is too large", 1, 1));
    }
    let mut lexer = Lexer::new(source, arena, None);
    lexer.run()?;
    Ok(lexer.tokens)
}

/// Splits a source slice (such as a lazily compiled function) into tokens starting at
/// 1-based `(line, col)`, without BOM or hashbang handling.
pub(crate) fn lex_at<'a>(
    source: &'a str,
    line: u32,
    col: u32,
    arena: &'a Bump,
) -> Result<BumpVec<'a, Token<'a>>, CompileError> {
    if u32::try_from(source.len()).is_err() {
        return Err(CompileError::new("source file is too large", line, col));
    }
    let mut lexer = Lexer::new(source, arena, None);
    lexer.line = line;
    lexer.col = col;
    lexer.run_fragment()?;
    Ok(lexer.tokens)
}

/// The tokens of a JSX file and what the lexer learned about its JSX on the way.
#[derive(Debug)]
pub struct Lexed<'a> {
    /// The tokens, ending with exactly one [`TokenKind::Eof`].
    pub tokens: BumpVec<'a, Token<'a>>,
    /// Whether the final token stream includes a successfully lexed JSX element.
    pub has_element: bool,
    /// For each `<` (by byte offset) where an expression could start that did not lex as
    /// a JSX element, why not.
    pub jsx_failures: HashMap<u32, CompileError>,
    /// The JSX pragmas of the file's comments.
    pub pragmas: JsxPragmas,
}

/// The arguments of the JSX pragmas in a file's comments, as Bun's lexer collects them:
/// in any comment anywhere in the file, the last one of each kind wins.
///
/// A pragma is `@` or `#`, the name, at least one white space character, then the argument
/// up to the next white space character (or line break in a `//` comment; a `/* */`
/// argument runs on across line breaks, as in Bun).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JsxPragmas {
    /// `@jsx React.createElement`: the classic runtime's factory.
    pub factory: Option<Box<str>>,
    /// `@jsxFrag React.Fragment`: the classic runtime's fragment.
    pub fragment: Option<Box<str>>,
    /// `@jsxRuntime classic|automatic`.
    pub runtime: Option<Box<str>>,
    /// `@jsxImportSource preact`: the package the automatic runtime imports from.
    pub import_source: Option<Box<str>>,
}

impl JsxPragmas {
    /// Records the pragma `chunk` (the comment text after an `@` or `#`) names, if any;
    /// returns how many bytes of `chunk` it spans (0 when it is no pragma).
    fn scan(&mut self, chunk: &str, multi_line: bool) -> usize {
        let has_word = |word: &str| {
            chunk.starts_with(word) && chunk[word.len()..].chars().next().is_none_or(|c| !is_id_part(c))
        };
        let (word, slot) = if has_word("jsx") {
            ("jsx", &mut self.factory)
        } else if has_word("jsxFrag") {
            ("jsxFrag", &mut self.fragment)
        } else if has_word("jsxRuntime") {
            ("jsxRuntime", &mut self.runtime)
        } else if has_word("jsxImportSource") {
            ("jsxImportSource", &mut self.import_source)
        } else {
            return 0;
        };
        let Some(arg) = pragma_arg(&chunk[word.len()..], multi_line) else {
            return 0;
        };
        // An empty argument still replaces an earlier one, leaving the pragma unset.
        *slot = (!arg.is_empty()).then(|| arg.into());
        word.len() + arg.len()
    }
}

/// The argument of a pragma from the text after its name: `None` unless white space
/// follows the name.
fn pragma_arg(text: &str, multi_line: bool) -> Option<&str> {
    if !text.chars().next().is_some_and(is_jsx_whitespace) {
        return None;
    }
    let start = text
        .char_indices()
        .find(|&(_, c)| !is_jsx_whitespace(c))
        .map_or(text.len(), |(index, _)| index);
    let arg = &text[start..];
    let end = arg
        .char_indices()
        .find(|&(_, c)| is_jsx_whitespace(c) || (!multi_line && is_line_terminator(c)))
        .map_or(arg.len(), |(index, _)| index);
    Some(&arg[..end])
}

/// Splits the source of a JSX file (`.tsx` when `typescript`, else `.jsx` or `.js`) into
/// tokens like [`lex`], lexing JSX elements where an expression may start.
///
/// In `TypeScript` a `<` that starts a generic arrow function (`<T,>(x) => x`,
/// `<T extends U>(x) => x`, by Bun's lookahead) is a plain `<`, and type arguments after a
/// tag name (`<Select<Item> />`) are skipped.
///
/// # Errors
/// A source that does not lex. When a `<` failed to lex as a JSX element before the
/// error, the element's error is reported instead: the rest of the file was lexed as if
/// it were no element, so the later error is most likely a consequence. In `JavaScript`
/// that is the first failed element; in `TypeScript`, where a type parameter list in a
/// type also fails (running into the end of the file), the first one that failed for
/// another reason, else the last one.
pub fn lex_jsx<'a>(source: &'a str, typescript: bool, arena: &'a Bump) -> Result<Lexed<'a>, CompileError> {
    if u32::try_from(source.len()).is_err() {
        return Err(CompileError::new("source file is too large", 1, 1));
    }
    let mut lexer = Lexer::new(source, arena, Some(typescript));
    match lexer.run() {
        Ok(()) => Ok(Lexed {
            tokens: lexer.tokens,
            has_element: lexer.jsx_element_end.is_some(),
            jsx_failures: lexer.jsx_failures,
            pragmas: lexer.pragmas,
        }),
        Err(error) => Err(lexer.jsx_blame.map_or(error, |(blame, _)| blame)),
    }
}

/// A position in the source: byte offset plus 1-based line and column.
#[derive(Clone, Copy, Debug)]
struct Mark {
    pos: usize,
    line: u32,
    col: u32,
}

/// An open template substitution `${` or JSX expression container `{`, with how many `{`
/// inside it are still unclosed. A `}` at depth zero resumes the template, or ends the
/// container.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BraceScope {
    /// A template substitution.
    Template(u32),
    /// A JSX expression container (attribute value, spread, or child).
    JsxContainer(u32),
}

impl BraceScope {
    const fn depth_mut(&mut self) -> &mut u32 {
        match self {
            Self::Template(depth) | Self::JsxContainer(depth) => depth,
        }
    }
}

/// The lexer state a failed JSX element rewinds to.
struct Saved {
    mark: Mark,
    newline_before: bool,
    brace_scopes: Vec<BraceScope>,
    tokens: usize,
    jsx_element_end: Option<usize>,
}

/// The scanner state.
struct Lexer<'a> {
    src: &'a str,
    arena: &'a Bump,
    pos: usize,
    line: u32,
    col: u32,
    /// Whether a line terminator was skipped since the last token.
    newline_before: bool,
    /// The open template substitutions and JSX expression containers, innermost last.
    brace_scopes: Vec<BraceScope>,
    tokens: BumpVec<'a, Token<'a>>,
    /// Whether `<` may start a JSX element ([`lex_jsx`]).
    jsx: bool,
    /// Whether the JSX file is `TypeScript` (`.tsx`).
    typescript: bool,
    /// The index in `tokens` of the `>` ending the last JSX element lexed where an
    /// expression could start: neither a regular expression nor JSX may follow it.
    jsx_element_end: Option<usize>,
    /// Why each `<` (by byte offset) that was tried as a JSX element failed; a failed
    /// offset is never tried again.
    jsx_failures: HashMap<u32, CompileError>,
    /// The failed element a fatal error is blamed on ([`lex_jsx`]), and whether it ran
    /// into the end of the file.
    jsx_blame: Option<(CompileError, bool)>,
    /// The JSX pragmas seen so far.
    pragmas: JsxPragmas,
}

/// ASCII byte classification bitflags for fast lexer scanning.
const CC_WS: u8 = 1 << 0;
const CC_NL: u8 = 1 << 1;
const CC_SLASH: u8 = 1 << 2;
const CC_NON_ASCII: u8 = 1 << 3;
const CC_ID_PART: u8 = 1 << 4;
const CC_TRIVIA_START: u8 = CC_WS | CC_NL | CC_SLASH | CC_NON_ASCII;

/// Compact 256-byte classification table indexed by raw UTF-8 byte.
const CHAR_CLASS: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let b = i as u8;
        let mut flags = 0u8;
        if matches!(b, b' ' | b'\t' | 0x0b | 0x0c) {
            flags |= CC_WS;
        }
        if matches!(b, b'\n' | b'\r') {
            flags |= CC_NL;
        }
        if b == b'/' {
            flags |= CC_SLASH;
        }
        if b >= 0x80 {
            flags |= CC_NON_ASCII;
        }
        if matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$') {
            flags |= CC_ID_PART;
        }
        table[i] = flags;
        i += 1;
    }
    table
};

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
const fn is_id_part(c: char) -> bool {
    c == '$'
        || c == '_'
        || c.is_ascii_alphanumeric()
        || (!c.is_ascii() && !c.is_whitespace() && c != '\u{feff}')
}

/// Builds a string value from code points, pairing escaped surrogates.
struct StrBuilder<'a> {
    out: BumpVec<'a, u8>,
    /// A high surrogate waiting to see whether a low surrogate follows.
    high: Option<u32>,
}

impl<'a> StrBuilder<'a> {
    fn new(arena: &'a Bump) -> Self {
        Self { out: BumpVec::new_in(arena), high: None }
    }

    fn with_prefix(arena: &'a Bump, prefix: &str) -> Self {
        let mut out = BumpVec::with_capacity_in(prefix.len(), arena);
        out.extend_from_slice(prefix.as_bytes());
        Self { out, high: None }
    }

    fn push_code_point(&mut self, cp: u32) {
        if let Some(high) = self.high.take() {
            if (0xdc00..=0xdfff).contains(&cp) {
                self.push_encoded(0x1_0000 + ((high - 0xd800) << 10) + (cp - 0xdc00));
                return;
            }
            self.push_encoded(high);
        }
        if (0xd800..=0xdbff).contains(&cp) {
            self.high = Some(cp);
        } else {
            self.push_encoded(cp);
        }
    }

    fn push_char(&mut self, c: char) {
        self.push_code_point(u32::from(c));
    }

    fn push_encoded(&mut self, cp: u32) {
        if let Some(c) = char::from_u32(cp) {
            self.out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            debug_assert!((0xd800..=0xdfff).contains(&cp));
            self.out.extend_from_slice(&[
                0xe0 | (cp >> 12) as u8,
                0x80 | ((cp >> 6) as u8 & 63),
                0x80 | (cp as u8 & 63),
            ]);
        }
    }

    fn finish(mut self) -> Literal<'a> {
        if let Some(high) = self.high.take() {
            self.push_encoded(high);
        }
        Literal::decoded(self.out.into_bump_slice())
    }
}

/// The value of `digits` (ASCII digits and separators of a power-of-two `radix`),
/// rounded to the nearest `f64`.
fn power_of_two_radix_value(digits: &[u8], radix: u32) -> f64 {
    let bits_per_digit = radix.trailing_zeros();
    let mut mantissa = 0u64;
    let mut bits = 0u32;
    let mut extra_bits = 0u32;
    let mut sticky = false;
    for &byte in digits {
        if byte == b'_' {
            continue;
        }
        let digit = char::from(byte).to_digit(radix).unwrap_or(0);
        let width = if bits == 0 { digit.bit_width() } else { bits_per_digit };
        let take = width.min(64 - bits);
        let remaining = width - take;
        mantissa = (mantissa << take) | u64::from(digit >> remaining);
        bits += take;
        extra_bits += remaining;
        sticky |= digit & ((1 << remaining) - 1) != 0;
        if extra_bits > 1023 {
            return f64::INFINITY;
        }
    }
    // The top 64 bits and a sticky bit suffice to round exactly to 53 bits.
    (mantissa | u64::from(sticky)) as f64 * f64::from_bits((u64::from(extra_bits) + 1023) << 52)
}

/// Normalizes separated decimal digits without allocating a heap scratch string.
fn without_separators<'a>(number: &str, arena: &'a Bump) -> &'a str {
    let mut out = BumpString::with_capacity_in(number.len(), arena);
    out.extend(number.bytes().filter(|&byte| byte != b'_').map(char::from));
    out.into_bump_str()
}

/// The token kind of a numeric literal's value.
fn number_kind(value: f64) -> TokenKind<'static> {
    if value.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER as f64).contains(&value) {
        TokenKind::Int(value as i64)
    } else {
        TokenKind::Float(value)
    }
}

/// Replaces `\r\n` and `\r` with `\n`, as template raw strings require.
fn normalize_newlines<'a>(mut text: &'a str, arena: &'a Bump) -> &'a str {
    let Some(first) = text.find('\r') else { return text };
    let mut out = BumpString::with_capacity_in(text.len(), arena);
    out.push_str(&text[..first]);
    text = &text[first..];
    while let Some((prefix, suffix)) = text.split_once('\r') {
        out.push_str(prefix);
        out.push('\n');
        text = suffix.strip_prefix('\n').unwrap_or(suffix);
    }
    out.push_str(text);
    out.into_bump_str()
}

/// Bun's `is_whitespace`: `ECMAScript` `WhiteSpace` (tab, vertical tab, form feed, space,
/// U+FEFF and the Unicode space separators), without line terminators. It trims JSX text
/// and delimits pragma arguments.
const fn is_jsx_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\u{b}'
            | '\u{c}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// The byte offset of the first character at or after `at` in `src` that is not white
/// space, a line terminator or part of a comment (the end of `src` if none is).
fn skip_trivia_at(src: &str, mut at: usize) -> usize {
    loop {
        let Some(rest) = src.get(at..) else {
            return src.len();
        };
        let Some(c) = rest.chars().next() else {
            return src.len();
        };
        if c.is_whitespace() || c == '\u{feff}' {
            at += c.len_utf8();
        } else if rest.starts_with("//") {
            at += rest.find(is_line_terminator).unwrap_or(rest.len());
        } else if let Some(body) = rest.strip_prefix("/*") {
            match body.find("*/") {
                Some(end) => at += end + 4,
                None => return src.len(),
            }
        } else {
            return at;
        }
    }
}

/// The identifier (without escapes) starting at byte `at` of `src`, if one does.
fn identifier_at(src: &str, at: usize) -> Option<&str> {
    let rest = src.get(at..)?;
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if !is_id_start(first) {
        return None;
    }
    let end = chars
        .find(|&(_, c)| !is_id_part(c))
        .map_or(rest.len(), |(index, _)| index);
    Some(&rest[..end])
}

/// JSX text (or an attribute string that needs decoding) with its lines trimmed and joined
/// and its character references decoded, as Bun's `fix_whitespace_and_decode_jsx_entities`
/// does: each line break and the white space around it collapse to one space, and lines
/// of only white space vanish; the first line keeps its leading white space and the last
/// line its trailing white space.
fn decode_jsx_text<'a>(text: &str, arena: &'a Bump) -> Result<Literal<'a>, String> {
    let mut out = StrBuilder::new(arena);
    let mut written = false;
    let mut first_non_whitespace = Some(0);
    let mut after_last_non_whitespace = None;
    for (index, c) in text.char_indices() {
        if is_line_terminator(c) {
            if let (Some(start), Some(end)) = (first_non_whitespace, after_last_non_whitespace) {
                if written {
                    out.push_char(' ');
                }
                decode_jsx_entities(&text[start..end], &mut out)?;
                written = true;
            }
            first_non_whitespace = None;
        } else if !is_jsx_whitespace(c) {
            after_last_non_whitespace = Some(index + c.len_utf8());
            if first_non_whitespace.is_none() {
                first_non_whitespace = Some(index);
            }
        }
    }
    if let Some(start) = first_non_whitespace {
        if written {
            out.push_char(' ');
        }
        decode_jsx_entities(&text[start..], &mut out)?;
    }
    Ok(out.finish())
}

/// Appends `text` to `out` with its character references (`&amp;`, `&#65;`, `&#x41;`)
/// decoded; an `&` that starts no known reference stays as written.
fn decode_jsx_entities(text: &str, out: &mut StrBuilder) -> Result<(), String> {
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c == '&'
            && let Some(length) = rest.find(';')
            && !rest[..length].contains('&')
            && let Some(code_point) = entity_value(&rest[..length])?
        {
            out.push_code_point(code_point);
            rest = &rest[length + 1..];
            continue;
        }
        out.push_char(c);
    }
    Ok(())
}

/// The code point the character reference `entity` (between `&` and `;`) stands for:
/// `#` and decimal digits, `#x` and hexadecimal digits, or a name of
/// [`jsx_entities`]. `None` for an unknown name; a malformed or out-of-range number is
/// Bun's error.
fn entity_value(entity: &str) -> Result<Option<u32>, String> {
    let Some(number) = entity.strip_prefix('#') else {
        return Ok(jsx_entities::lookup(entity));
    };
    let (digits, radix) = match number.strip_prefix('x') {
        Some(hex) if !hex.is_empty() => (hex, 16),
        _ => (number, 10),
    };
    let too_big = || format!("JSX entity escape is too big: {entity}");
    match i32::from_str_radix(digits, radix) {
        Ok(value) => u32::try_from(value)
            .ok()
            .filter(|&code_point| code_point <= 0x10_ffff)
            .map(Some)
            .ok_or_else(too_big),
        Err(error) if matches!(error.kind(), IntErrorKind::PosOverflow | IntErrorKind::NegOverflow) => {
            Err(too_big())
        }
        Err(_) => Err(format!("Invalid JSX entity escape: {entity}")),
    }
}

impl<'a> Lexer<'a> {
    /// A lexer for `src`; `jsx` is `Some(typescript)` in a JSX file.
    fn new(src: &'a str, arena: &'a Bump, jsx: Option<bool>) -> Self {
        Self {
            src,
            arena,
            pos: 0,
            line: 1,
            col: 1,
            newline_before: false,
            brace_scopes: Vec::new(),
            tokens: BumpVec::new_in(arena),
            jsx: jsx.is_some(),
            typescript: jsx == Some(true),
            jsx_element_end: None,
            jsx_failures: HashMap::new(),
            jsx_blame: None,
            pragmas: JsxPragmas::default(),
        }
    }

    /// Lexes the whole source into `tokens`, ending with [`TokenKind::Eof`].
    fn run(&mut self) -> Result<(), CompileError> {
        if self.src.starts_with('\u{feff}') {
            self.pos = '\u{feff}'.len_utf8();
        }
        if self.rest().starts_with("#!") {
            self.skip_line_comment();
        }
        self.run_fragment()
    }

    fn run_fragment(&mut self) -> Result<(), CompileError> {
        // An ordinary file has about one token per four source bytes. Cap the hint so
        // a huge comment or template does not reserve a token array for its contents.
        self.tokens.reserve((self.src.len() / 4).min(32 * 1024) + 1);
        self.scan_source()?;
        self.push(TokenKind::Eof, self.mark());
        Ok(())
    }

    /// Scan the ordinary ASCII stream with a local cursor. Trivia, identifiers and
    /// punctuation together form a single dispatch; only tokens with context, decoding
    /// or diagnostics synchronize the full lexer state. Never scan or push an EOF here.
    fn scan_source(&mut self) -> Result<(), CompileError> {
        let source = self.src;
        let bytes = source.as_bytes();
        let mut pos = self.pos;
        let mut line = self.line;
        let mut col = self.col;
        let mut newline = self.newline_before;
        while let Some(&byte) = bytes.get(pos) {
            let start = pos;
            let kind = match byte {
                b' ' | b'\t' | 0x0b | 0x0c => {
                    // Indentation comes in runs of spaces: finish the run here rather
                    // than dispatching once per byte.
                    let mut end = pos + 1;
                    while bytes.get(end) == Some(&b' ') {
                        end += 1;
                    }
                    col += (end - pos) as u32;
                    pos = end;
                    continue;
                }
                b'\r' | b'\n' => {
                    pos += 1 + usize::from(byte == b'\r' && bytes.get(pos + 1) == Some(&b'\n'));
                    line += 1;
                    col = 1;
                    newline = true;
                    continue;
                }
                b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' => {
                    pos = ascii_identifier_end(bytes, start);
                    if bytes.get(pos).is_none_or(|&next| next.is_ascii() && next != b'\\') {
                        let name = &source[start..pos];
                        // Every reserved word is 2 to 10 lowercase letters.
                        let may_be_keyword = byte.is_ascii_lowercase() && (2..=10).contains(&name.len());
                        Some(
                            may_be_keyword
                                .then(|| TokenKind::keyword_from_str(name))
                                .flatten()
                                .unwrap_or(TokenKind::Ident(name)),
                        )
                    } else {
                        None
                    }
                }
                b'0'..=b'9' => {
                    // Exact unseparated decimal integers need no float parser. Let
                    // the full numeric grammar handle radices, exponents, `n`, and
                    // adjacency errors (including escaped and Unicode identifiers).
                    let mut value = i64::from(byte - b'0');
                    pos += 1;
                    while let Some(next @ b'0'..=b'9') = bytes.get(pos).copied() {
                        if value > MAX_SAFE_INTEGER / 10 {
                            break;
                        }
                        value = value * 10 + i64::from(next - b'0');
                        pos += 1;
                    }
                    let ordinary_end = !matches!(bytes.get(pos), Some(
                        b'.' | b'\\' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' | 0x80..=0xff
                    ));
                    (ordinary_end && (byte != b'0' || pos == start + 1) && value <= MAX_SAFE_INTEGER)
                        .then_some(TokenKind::Int(value))
                }
                quote @ (b'"' | b'\'') => {
                    // Most strings borrow the source verbatim. Stop before a byte
                    // requiring decoding, diagnostics, or Unicode line bookkeeping.
                    pos += 1;
                    while let Some(&next) = bytes.get(pos) {
                        if next == quote || matches!(next, b'\\' | b'\r' | b'\n' | 0x80..=0xff) {
                            break;
                        }
                        pos += 1;
                    }
                    if bytes.get(pos) == Some(&quote) {
                        let raw = &source[start + 1..pos];
                        pos += 1;
                        Some(TokenKind::Str(Literal::text(raw)))
                    } else {
                        None
                    }
                }
                // Braces in a template substitution need its depth. A slash, a dot
                // before a digit and `<`/`-` in their special contexts need the full lexer.
                b'{' | b'}' if !self.brace_scopes.is_empty() => None,
                b'/' | 0x80..=0xff => None,
                b'.' if bytes.get(pos + 1).is_some_and(u8::is_ascii_digit) => None,
                b'<' if self.jsx || bytes[pos..].starts_with(b"<!--") => None,
                b'-' if (newline || self.tokens.is_empty()) && bytes[pos..].starts_with(b"-->") => None,
                _ => {
                    punctuator(byte, bytes.get(pos + 1).copied().unwrap_or(0),
                        bytes.get(pos + 2).copied().unwrap_or(0)).map(|(kind, len)| {
                            pos += len;
                            kind
                        })
                }
            };
            if let Some(kind) = kind {
                self.tokens.push(Token {
                    kind,
                    span: Span::new(start as u32, pos as u32, line, col),
                    has_newline_before: newline,
                });
                col += (pos - start) as u32;
                newline = false;
            } else {
                self.pos = start;
                self.line = line;
                self.col = col;
                self.newline_before = newline;
                // A comment or Unicode whitespace may end the file.
                if matches!(byte, b'/' | 0x80..=0xff) {
                    if let Some(next) = self.next_nontrivia_byte()? {
                        self.scan_next(next, self.mark())?;
                    }
                } else {
                    self.scan_next(byte, self.mark())?;
                }
                pos = self.pos;
                line = self.line;
                col = self.col;
                newline = self.newline_before;
            }
        }
        self.pos = pos;
        self.line = line;
        self.col = col;
        self.newline_before = newline;
        Ok(())
    }

    /// Lexes the token at `start`, or the whole JSX element starting there.
    #[inline(always)]
    fn scan_next(&mut self, byte: u8, start: Mark) -> Result<(), CompileError> {
        if byte == b'<' && self.jsx && self.regex_allowed() && !self.rest().starts_with("<!--") {
            self.scan_jsx_or_less_than(start);
            return Ok(());
        }
        let kind = self.scan_token(byte, start)?;
        self.push(kind, start);
        Ok(())
    }

    // ── Cursor ──────────────────────────────────────────────────────────────

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        match self.src.as_bytes().get(self.pos).copied()? {
            byte if byte.is_ascii() => Some(char::from(byte)),
            _ => self.rest().chars().next(),
        }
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

    /// Advances past already matched ASCII bytes, none of them line terminators.
    fn bump_ascii(&mut self, count: usize) {
        debug_assert!(
            self.src.as_bytes()[self.pos..self.pos + count]
                .iter()
                .all(|&b| b.is_ascii() && !matches!(b, b'\r' | b'\n'))
        );
        self.pos += count;
        self.col += count as u32;
    }

    const fn span_from(&self, start: Mark) -> Span {
        Span::new(start.pos as u32, self.pos as u32, start.line, start.col)
    }

    #[cold]
    fn error(&self, message: impl Into<Box<str>>, start: Mark) -> CompileError {
        CompileError::at(message, self.span_from(start))
    }

    fn push(&mut self, kind: TokenKind<'a>, start: Mark) {
        let span = self.span_from(start);
        let has_newline_before = std::mem::take(&mut self.newline_before);
        self.tokens.push(Token {
            kind,
            span,
            has_newline_before,
        });
    }

    // ── Trivia ──────────────────────────────────────────────────────────────

    /// Leaves the terminating code point (including both bytes of CRLF) for trivia.
    /// Fast ASCII byte scan falls back to UTF-8 only when a non-ASCII byte is hit.
    fn skip_line_comment(&mut self) {
        let bytes = self.src.as_bytes();
        let len = bytes.len();
        let start = self.pos;
        let mut pos = start;
        while pos < len {
            let b = bytes[pos];
            if b >= 0x80 {
                self.col += (pos - start) as u32;
                self.pos = pos;
                let rest = self.rest();
                let mut chars = rest.chars();
                let mut count = 0;
                loop {
                    let left = chars.as_str().len();
                    if chars.next().is_none_or(is_line_terminator) {
                        self.pos += rest.len() - left;
                        self.col += count;
                        return;
                    }
                    count += 1;
                }
            }
            if b == b'\n' || b == b'\r' {
                break;
            }
            pos += 1;
        }
        self.col += (pos - start) as u32;
        self.pos = pos;
    }

    /// Consumes the body of a block comment, not its `*/`. The last column counts
    /// Unicode scalar values, while `pos` and pragma slices remain UTF-8 byte offsets.
    fn skip_block_comment(&mut self, start: Mark) -> Result<(), CompileError> {
        let bytes = self.src.as_bytes();
        let len = bytes.len();
        let mut pos = self.pos;
        let mut line = self.line;
        let mut col = self.col;
        while pos < len {
            let b = bytes[pos];
            if b == b'*' && pos + 1 < len && bytes[pos + 1] == b'/' {
                self.pos = pos;
                self.newline_before |= line != self.line;
                self.line = line;
                self.col = col;
                return Ok(());
            }
            if b < 0x80 {
                if b == b'\n' {
                    pos += 1;
                    line += 1;
                    col = 1;
                } else if b == b'\r' {
                    pos += 1 + usize::from(pos + 1 < len && bytes[pos + 1] == b'\n');
                    line += 1;
                    col = 1;
                } else {
                    pos += 1;
                    col += 1;
                }
            } else {
                let c = self.src[pos..].chars().next().expect("UTF-8 character");
                pos += c.len_utf8();
                if is_line_terminator(c) {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
            }
        }
        self.pos = len;
        Err(self.error("unterminated comment", start))
    }

    fn skip_trivia(&mut self) -> Result<(), CompileError> {
        self.next_nontrivia_byte().map(drop)
    }

    /// Skips trivia but leaves the next token's first byte at the cursor.
    #[inline(always)]
    fn next_nontrivia_byte(&mut self) -> Result<Option<u8>, CompileError> {
        let bytes = self.src.as_bytes();
        let len = bytes.len();
        let mut pos = self.pos;
        if pos < len {
            let byte = bytes[pos];
            if (CHAR_CLASS[byte as usize] & CC_TRIVIA_START) == 0 {
                return Ok(Some(byte));
            }
        }
        let mut line = self.line;
        let mut col = self.col;
        let mut nl = self.newline_before;
        while pos < len {
            let byte = bytes[pos];
            let class = CHAR_CLASS[byte as usize];
            if (class & CC_TRIVIA_START) == 0 {
                self.pos = pos;
                self.line = line;
                self.col = col;
                self.newline_before = nl;
                return Ok(Some(byte));
            }
            if (class & CC_WS) != 0 {
                let start = pos;
                pos += 1;
                while pos < len && (CHAR_CLASS[bytes[pos] as usize] & CC_WS) != 0 {
                    pos += 1;
                }
                col += (pos - start) as u32;
            } else if (class & CC_NL) != 0 {
                pos += 1 + usize::from(byte == b'\r' && pos + 1 < len && bytes[pos + 1] == b'\n');
                nl = true;
                line += 1;
                col = 1;
            } else if byte == b'/' {
                let next = if pos + 1 < len { bytes[pos + 1] } else { 0 };
                if next == b'/' {
                    self.pos = pos + 2;
                    self.line = line;
                    self.col = col + 2;
                    self.newline_before = nl;
                    let text_start = self.pos;
                    self.skip_line_comment();
                    if self.jsx {
                        self.scan_pragmas(text_start, false);
                    }
                    pos = self.pos;
                    col = self.col;
                } else if next == b'*' {
                    self.pos = pos;
                    self.line = line;
                    self.col = col;
                    self.newline_before = nl;
                    let start = self.mark();
                    self.bump_ascii(2);
                    let text_start = self.pos;
                    self.skip_block_comment(start)?;
                    if self.jsx {
                        self.scan_pragmas(text_start, true);
                    }
                    self.bump_ascii(2);
                    pos = self.pos;
                    line = self.line;
                    col = self.col;
                    nl = self.newline_before;
                } else {
                    self.pos = pos;
                    self.line = line;
                    self.col = col;
                    self.newline_before = nl;
                    return Ok(Some(byte));
                }
            } else {
                self.pos = pos;
                self.line = line;
                self.col = col;
                self.newline_before = nl;
                let c = self.rest().chars().next().expect("UTF-8 character at the cursor");
                if !c.is_whitespace() && c != '\u{feff}' {
                    return Ok(Some(byte));
                }
                pos += c.len_utf8();
                if is_line_terminator(c) {
                    nl = true;
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
            }
        }
        self.pos = pos;
        self.line = line;
        self.col = col;
        self.newline_before = nl;
        Ok(None)
    }

    /// In a JSX file, records the pragmas of the comment text from `text_start` to the
    /// current position (without the comment delimiters).
    fn scan_pragmas(&mut self, text_start: usize, multi_line: bool) {
        if !self.jsx {
            return;
        }
        let src = self.src;
        let mut rest = &src[text_start..self.pos];
        while let Some(index) = rest.find(['@', '#']) {
            rest = &rest[index + 1..];
            // Bun skips the name plus the argument's length, which may stop short of the
            // argument's end; only the next `@`/`#` after that point matters.
            let mut consumed = self.pragmas.scan(rest, multi_line).min(rest.len());
            while !rest.is_char_boundary(consumed) {
                consumed += 1;
            }
            rest = &rest[consumed..];
        }
    }

    // ── Tokens ──────────────────────────────────────────────────────────────

    #[inline]
    #[allow(
        clippy::cognitive_complexity,
        reason = "single-pass byte dispatch avoids a second punctuator switch on the hot path"
    )]
    fn scan_token(&mut self, byte: u8, start: Mark) -> Result<TokenKind<'a>, CompileError> {
        use TokenKind::*;
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' => self.ascii_identifier(start),
            b'0'..=b'9' => self.scan_number(start),
            b'"' | b'\'' => self.scan_string(byte, start),
            b'(' => {
                self.bump_ascii(1);
                Ok(LParen)
            }
            b')' => {
                self.bump_ascii(1);
                Ok(RParen)
            }
            b',' => {
                self.bump_ascii(1);
                Ok(Comma)
            }
            b';' => {
                self.bump_ascii(1);
                Ok(Semi)
            }
            b':' => {
                self.bump_ascii(1);
                Ok(Colon)
            }
            b'[' => {
                self.bump_ascii(1);
                Ok(LBracket)
            }
            b']' => {
                self.bump_ascii(1);
                Ok(RBracket)
            }
            b'{' => {
                if let Some(scope) = self.brace_scopes.last_mut() {
                    *scope.depth_mut() += 1;
                }
                self.bump_ascii(1);
                Ok(LBrace)
            }
            b'}' => {
                if let Some(scope) = self.brace_scopes.last_mut() {
                    if *scope == BraceScope::Template(0) {
                        self.brace_scopes.pop();
                        return self.scan_template(start, false);
                    }
                    *scope.depth_mut() -= 1;
                }
                self.bump_ascii(1);
                Ok(RBrace)
            }
            b'.' => {
                let b1 = self.byte_at(1);
                if b1.is_ascii_digit() {
                    self.scan_number(start)
                } else if b1 == b'.' && self.byte_at(2) == b'.' {
                    self.bump_ascii(3);
                    Ok(Ellipsis)
                } else {
                    self.bump_ascii(1);
                    Ok(Dot)
                }
            }
            b'=' => {
                let b1 = self.byte_at(1);
                let (kind, len) = match b1 {
                    b'=' if self.byte_at(2) == b'=' => (EqEqEq, 3),
                    b'=' => (EqEq, 2),
                    b'>' => (Arrow, 2),
                    _ => (Eq, 1),
                };
                self.bump_ascii(len);
                Ok(kind)
            }
            b'+' => {
                let (kind, len) = match self.byte_at(1) {
                    b'+' => (PlusPlus, 2),
                    b'=' => (PlusEq, 2),
                    _ => (Plus, 1),
                };
                self.bump_ascii(len);
                Ok(kind)
            }
            b'-' => {
                let b1 = self.byte_at(1);
                if b1 == b'-'
                    && (self.newline_before || self.tokens.is_empty())
                    && self.byte_at(2) == b'>'
                {
                    return Err(self.error("HTML-like comments are not allowed", start));
                }
                let (kind, len) = match b1 {
                    b'-' => (MinusMinus, 2),
                    b'=' => (MinusEq, 2),
                    _ => (Minus, 1),
                };
                self.bump_ascii(len);
                Ok(kind)
            }
            b'<' => {
                let b1 = self.byte_at(1);
                if b1 == b'!' && self.rest().starts_with("<!--") {
                    return Err(self.error("HTML-like comments are not allowed", start));
                }
                Ok(self.scan_less_than(b1))
            }
            b'>' => {
                self.bump_ascii(1);
                Ok(Gt)
            }
            b'!' => {
                let (kind, len) = match self.byte_at(1) {
                    b'=' if self.byte_at(2) == b'=' => (NotEqEq, 3),
                    b'=' => (NotEq, 2),
                    _ => (Bang, 1),
                };
                self.bump_ascii(len);
                Ok(kind)
            }
            b'*' => {
                let (kind, len) = match self.byte_at(1) {
                    b'*' if self.byte_at(2) == b'=' => (StarStarEq, 3),
                    b'*' => (StarStar, 2),
                    b'=' => (StarEq, 2),
                    _ => (Star, 1),
                };
                self.bump_ascii(len);
                Ok(kind)
            }
            b'/' => {
                if self.regex_allowed() {
                    return self.scan_regex(start);
                }
                if self.byte_at(1) == b'=' {
                    self.bump_ascii(2);
                    Ok(SlashEq)
                } else {
                    self.bump_ascii(1);
                    Ok(Slash)
                }
            }
            b'?' => {
                let b1 = self.byte_at(1);
                let (kind, len) = match b1 {
                    b'?' if self.byte_at(2) == b'=' => (QuestionQuestionEq, 3),
                    b'?' => (QuestionQuestion, 2),
                    b'.' if !self.byte_at(2).is_ascii_digit() => (QuestionDot, 2),
                    _ => (Question, 1),
                };
                self.bump_ascii(len);
                Ok(kind)
            }
            b'&' => {
                let (kind, len) = match self.byte_at(1) {
                    b'&' if self.byte_at(2) == b'=' => (AmpAmpEq, 3),
                    b'&' => (AmpAmp, 2),
                    b'=' => (AmpEq, 2),
                    _ => (Amp, 1),
                };
                self.bump_ascii(len);
                Ok(kind)
            }
            b'|' => {
                let (kind, len) = match self.byte_at(1) {
                    b'|' if self.byte_at(2) == b'=' => (PipePipeEq, 3),
                    b'|' => (PipePipe, 2),
                    b'=' => (PipeEq, 2),
                    _ => (Pipe, 1),
                };
                self.bump_ascii(len);
                Ok(kind)
            }
            b'%' => {
                if self.byte_at(1) == b'=' {
                    self.bump_ascii(2);
                    Ok(PercentEq)
                } else {
                    self.bump_ascii(1);
                    Ok(Percent)
                }
            }
            b'^' => {
                if self.byte_at(1) == b'=' {
                    self.bump_ascii(2);
                    Ok(CaretEq)
                } else {
                    self.bump_ascii(1);
                    Ok(Caret)
                }
            }
            b'~' => {
                self.bump_ascii(1);
                Ok(Tilde)
            }
            b'@' => {
                self.bump_ascii(1);
                Ok(At)
            }
            b'`' => self.scan_template(start, true),
            b'#' => {
                self.bump_ascii(1);
                if !self.peek().is_some_and(|c| is_id_start(c) || c == '\\') {
                    return Err(self.error("invalid character `#`", start));
                }
                let (name, _) = self.scan_identifier_name(start)?;
                Ok(PrivateIdent(name))
            }
            b'\\' => self.scan_identifier(start),
            0x80..=0xff => {
                let c = self.peek().expect("UTF-8 character at the cursor");
                if is_id_start(c) {
                    self.scan_identifier(start)
                } else {
                    self.bump();
                    Err(self.error(format!("unexpected character `{c}`"), start))
                }
            }
            _ => {
                self.bump();
                let shown = char::from(byte).escape_default();
                Err(self.error(format!("unexpected character `{shown}`"), start))
            }
        }
    }

    #[inline]
    fn scan_less_than(&mut self, b1: u8) -> TokenKind<'a> {
        use TokenKind::*;
        let (kind, len) = match b1 {
            b'<' if self.byte_at(2) == b'=' => (ShlEq, 3),
            b'<' => (Shl, 2),
            b'=' => (LtEq, 2),
            _ => (Lt, 1),
        };
        self.bump_ascii(len);
        kind
    }

    /// Whether a `/` here starts a regular expression rather than a division (and, in a
    /// JSX file, whether a `<` may start a JSX element).
    fn regex_allowed(&self) -> bool {
        if self.jsx_element_end.is_some_and(|end| end + 1 == self.tokens.len()) {
            return false;
        }
        let mut previous = self.tokens.iter().rev();
        let Some(mut last) = previous.next() else { return true };
        // Postfix TS assertions do not change whether the expression can be divided.
        // A newline before `!` instead makes it a prefix operator in a new statement.
        while matches!(last.kind, TokenKind::Bang) && !last.has_newline_before {
            let Some(before) = previous.next() else { return true };
            last = before;
        }
        if matches!(last.kind, TokenKind::RParen) {
            // At the end of a control head, the body starts a new statement
            // (`if (x) <div />`, `if (x) /re/.test(y)`, `if (x) !/re/.test(y)`).
            let mut depth = 1;
            let mut head = previous.clone();
            while let Some(token) = head.next() {
                match token.kind {
                    TokenKind::RParen => depth += 1,
                    TokenKind::LParen => {
                        depth -= 1;
                        if depth == 0 {
                            if head
                                .next()
                                .is_some_and(|t| matches!(t.kind, TokenKind::If | TokenKind::While | TokenKind::For | TokenKind::With))
                                && !head
                                    .next()
                                    .is_some_and(|t| matches!(t.kind, TokenKind::Dot | TokenKind::QuestionDot))
                            {
                                return true;
                            }
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        // A reserved word right after `.` is a property name (`a.default / 2`).
        let property_name = last.kind.keyword_str().is_some()
            && previous
                .next()
                .is_some_and(|token| matches!(token.kind, TokenKind::Dot | TokenKind::QuestionDot));
        last.kind.allows_regex_after() && !property_name
    }

}

const fn punctuator(c: u8, b1: u8, b2: u8) -> Option<(TokenKind<'static>, usize)> {
    use TokenKind::*;
    Some(match c {
            b'(' => (LParen, 1),
            b')' => (RParen, 1),
            b'[' => (LBracket, 1),
            b']' => (RBracket, 1),
            b'{' => (LBrace, 1),
            b'}' => (RBrace, 1),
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
            _ => return None,
    })
}

/// End of the ASCII prefix of an identifier whose first byte is `IdentifierStart`.
fn ascii_identifier_end(bytes: &[u8], start: usize) -> usize {
    let mut pos = start + 1;
    while let Some(&byte) = bytes.get(pos) {
        if CHAR_CLASS[byte as usize] & CC_ID_PART == 0 {
            break;
        }
        pos += 1;
    }
    pos
}

impl<'a> Lexer<'a> {
    // ── Identifiers ─────────────────────────────────────────────────────────

    /// The first character is already known to be ASCII `IdentifierStart`.
    fn ascii_identifier(&mut self, start: Mark) -> Result<TokenKind<'a>, CompileError> {
        if self.scan_ascii_identifier() {
            let name = &self.src[start.pos..self.pos];
            return Ok(TokenKind::keyword_from_str(name).unwrap_or(TokenKind::Ident(name)));
        }
        let (name, escaped) = self.identifier_tail(start.pos, start)?;
        self.identifier_kind(name, escaped, start)
    }

    /// Consumes the ASCII prefix. Returns whether no Unicode or escape tail can follow.
    #[inline(always)]
    fn scan_ascii_identifier(&mut self) -> bool {
        let bytes = self.src.as_bytes();
        let end = ascii_identifier_end(bytes, self.pos);
        self.bump_ascii(end - self.pos);
        bytes.get(end).is_none_or(|&byte| byte.is_ascii() && byte != b'\\')
    }

    fn scan_identifier(&mut self, start: Mark) -> Result<TokenKind<'a>, CompileError> {
        let (name, escaped) = self.scan_identifier_name(start)?;
        self.identifier_kind(name, escaped, start)
    }

    fn identifier_kind(&self, name: &'a str, escaped: bool, start: Mark) -> Result<TokenKind<'a>, CompileError> {
        match TokenKind::keyword_from_str(name) {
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
    fn scan_identifier_name(&mut self, start: Mark) -> Result<(&'a str, bool), CompileError> {
        let src = self.src;
        let begin = self.pos;
        let bytes = src.as_bytes();
        if matches!(bytes.get(begin), Some(b'a'..=b'z' | b'A'..=b'Z' | b'$' | b'_'))
            && self.scan_ascii_identifier()
        {
            return Ok((&src[begin..self.pos], false));
        }
        self.identifier_tail(begin, start)
    }

    fn identifier_tail(&mut self, begin: usize, start: Mark) -> Result<(&'a str, bool), CompileError> {
        let src = self.src;
        let mut decoded: Option<BumpString<'a>> = None;
        let mut first = self.pos == begin;
        while let Some(c) = self.peek() {
            if c == '\\' {
                let text = decoded.get_or_insert_with(|| BumpString::from_str_in(&src[begin..self.pos], self.arena));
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
            Some(text) => (text.into_bump_str(), true),
            None => (&src[begin..self.pos], false),
        })
    }

    // ── Numbers ─────────────────────────────────────────────────────────────

    fn scan_number(&mut self, start: Mark) -> Result<TokenKind<'a>, CompileError> {
        let bytes = self.src.as_bytes();
        let len = bytes.len();
        if bytes[self.pos] == b'0' && self.pos + 1 < len {
            match bytes[self.pos + 1].to_ascii_lowercase() {
                b'x' => return self.scan_radix_number(16, start),
                b'o' => return self.scan_radix_number(8, start),
                b'b' => return self.scan_radix_number(2, start),
                b'0'..=b'9' => {
                    self.bump_ascii(2);
                    return Err(self.error(
                        "legacy octal literals and decimals with leading zeros are not allowed",
                        start,
                    ));
                }
                b'_' => {
                    self.bump_ascii(2);
                    return Err(self.error("numeric separator is not allowed after a leading `0`", start));
                }
                _ => {}
            }
        }
        // Fast path for plain decimal integers (1..=15 digits fit exact in safe i64).
        if bytes[self.pos].is_ascii_digit() {
            let mut pos = self.pos;
            let mut val: i64 = 0;
            while pos < len && bytes[pos].is_ascii_digit() && pos - self.pos < 15 {
                val = val * 10 + i64::from(bytes[pos] - b'0');
                pos += 1;
            }
            let next = if pos < len { bytes[pos] } else { 0 };
            if !matches!(next, b'0'..=b'9' | b'_' | b'.' | b'e' | b'E' | b'n' | b'\\')
                && next < 0x80
                && (CHAR_CLASS[next as usize] & CC_ID_PART) == 0
            {
                self.col += (pos - self.pos) as u32;
                self.pos = pos;
                return Ok(TokenKind::Int(val));
            }
        }
        let mut is_integer = true;
        let mut separated = self.scan_decimal_digits(start)?;
        if self.byte_at(0) == b'.' {
            is_integer = false;
            self.pos += 1;
            self.col += 1;
            separated |= self.scan_decimal_digits(start)?;
        }
        if matches!(self.byte_at(0), b'e' | b'E') {
            is_integer = false;
            self.pos += 1;
            self.col += 1;
            if matches!(self.byte_at(0), b'+' | b'-') {
                self.pos += 1;
                self.col += 1;
            }
            if !self.byte_at(0).is_ascii_digit() {
                return Err(self.error("missing exponent digits", start));
            }
            separated |= self.scan_decimal_digits(start)?;
        }
        let text = &self.src[start.pos..self.pos];
        if self.byte_at(0) == b'n' {
            if !is_integer {
                return Err(self.error("a BigInt literal must be an integer", start));
            }
            self.bump();
            self.check_after_number(start)?;
            return Ok(TokenKind::BigInt(if separated { without_separators(text, self.arena) } else { text }));
        }
        self.check_after_number(start)?;
        let text = if separated { without_separators(text, self.arena) } else { text };
        let value: f64 = text.parse().map_err(|_| self.error("invalid numeric literal", start))?;
        Ok(number_kind(value))
    }

    /// Consumes decimal digits and validates separators; returns whether any were present.
    fn scan_decimal_digits(&mut self, start: Mark) -> Result<bool, CompileError> {
        let bytes = self.src.as_bytes();
        let len = bytes.len();
        let begin = self.pos;
        let mut pos = begin;
        let mut separated = false;
        loop {
            while pos < len && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos >= len || bytes[pos] != b'_' {
                self.pos = pos;
                self.col += (pos - begin) as u32;
                return Ok(separated);
            }
            if pos == begin || pos + 1 >= len || !bytes[pos + 1].is_ascii_digit() {
                self.pos = pos + 1;
                self.col += (self.pos - begin) as u32;
                return Err(self.error("numeric separators are only allowed between digits", start));
            }
            separated = true;
            pos += 1;
        }
    }

    fn scan_radix_number(&mut self, radix: u32, start: Mark) -> Result<TokenKind<'a>, CompileError> {
        let prefix = self.byte_at(1);
        self.pos += 2;
        self.col += 2;
        let begin = self.pos;
        let mut separated = false;
        let mut last_was_digit = false;
        loop {
            let byte = self.byte_at(0);
            if char::from(byte).is_digit(radix) {
                last_was_digit = true;
            } else if byte == b'_' {
                if !last_was_digit || !char::from(self.byte_at(1)).is_digit(radix) {
                    self.pos += 1;
                    self.col += (self.pos - begin) as u32;
                    return Err(self.error("numeric separators are only allowed between digits", start));
                }
                separated = true;
                last_was_digit = false;
            } else {
                break;
            }
            self.pos += 1;
        }
        self.col += (self.pos - begin) as u32;
        if self.pos == begin {
            return Err(self.error("missing digits after the radix prefix", start));
        }
        let digits = &self.src[begin..self.pos];
        if self.byte_at(0) == b'n' {
            let text = &self.src[start.pos..self.pos];
            self.bump();
            self.check_after_number(start)?;
            if !separated && prefix.is_ascii_lowercase() {
                return Ok(TokenKind::BigInt(text));
            }
            let mut text = BumpString::with_capacity_in(digits.len() + 2, self.arena);
            text.push('0');
            text.push(char::from(prefix.to_ascii_lowercase()));
            text.extend(digits.bytes().filter(|&byte| byte != b'_').map(char::from));
            return Ok(TokenKind::BigInt(text.into_bump_str()));
        }
        self.check_after_number(start)?;
        Ok(number_kind(power_of_two_radix_value(digits.as_bytes(), radix)))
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

    fn scan_string(&mut self, quote: u8, start: Mark) -> Result<TokenKind<'a>, CompileError> {
        self.bump_ascii(1);
        let begin = self.pos;
        let bytes = self.src.as_bytes();
        let len = bytes.len();
        let mut pos = begin;
        // Fast ASCII scan for unescaped strings (the common case).
        while pos < len {
            let b = bytes[pos];
            if b == quote {
                let raw = &self.src[begin..pos];
                self.col += (pos - begin + 1) as u32;
                self.pos = pos + 1;
                return Ok(TokenKind::Str(Literal::text(raw)));
            }
            if matches!(b, b'\\' | b'\n' | b'\r' | 0x80..=0xff) {
                break;
            }
            pos += 1;
        }
        self.col += (pos - begin) as u32;
        self.pos = pos;
        let quote_char = char::from(quote);
        let mut value = None;
        loop {
            match self.peek() {
                None | Some('\n' | '\r') => {
                    return Err(self.error("unterminated string literal", start));
                }
                Some(c) if c == quote_char => {
                    let raw = &self.src[begin..self.pos];
                    self.bump_ascii(1);
                    return Ok(TokenKind::Str(value.map_or_else(|| Literal::text(raw), StrBuilder::finish)));
                }
                Some('\\') => {
                    let escape = self.mark();
                    let out = value.get_or_insert_with(|| StrBuilder::with_prefix(self.arena, &self.src[begin..self.pos]));
                    self.bump_ascii(1);
                    if let Err(message) = self.scan_escape(out) {
                        return Err(self.error(message, escape));
                    }
                }
                Some(c) => {
                    self.bump();
                    if let Some(out) = &mut value {
                        out.push_char(c);
                    }
                }
            }
        }
    }

    /// Scans a template piece starting at its opening `` ` `` (`first`) or at the
    /// `}` closing a substitution.
    fn scan_template(&mut self, start: Mark, first: bool) -> Result<TokenKind<'a>, CompileError> {
        self.bump();
        let raw_start = self.pos;
        let mut cooked = None;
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
                    self.bump_ascii(2);
                    self.brace_scopes.push(BraceScope::Template(0));
                    return Ok(if first {
                        TokenKind::TemplateHead(chunk)
                    } else {
                        TokenKind::TemplateMiddle(chunk)
                    });
                }
                Some('\\') => {
                    let out = cooked.get_or_insert_with(|| StrBuilder::with_prefix(self.arena, &self.src[raw_start..self.pos]));
                    self.bump();
                    if self.scan_escape(out).is_err() {
                        valid = false;
                    }
                }
                Some('\r') => {
                    let out = cooked.get_or_insert_with(|| StrBuilder::with_prefix(self.arena, &self.src[raw_start..self.pos]));
                    self.bump();
                    if self.byte_at(0) == b'\n' {
                        self.bump();
                    }
                    out.push_char('\n');
                }
                Some(c) => {
                    self.bump();
                    if let Some(out) = &mut cooked {
                        out.push_char(c);
                    }
                }
            }
        }
    }

    fn template_chunk(&self, raw_start: usize, cooked: Option<StrBuilder<'a>>, valid: bool) -> &'a TemplateChunk<'a> {
        let raw = normalize_newlines(&self.src[raw_start..self.pos], self.arena);
        self.arena.alloc(TemplateChunk {
            cooked: valid.then(|| cooked.map_or_else(|| Literal::text(raw), StrBuilder::finish)),
            raw,
        })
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
        self.bump_ascii(count);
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

    // ── JSX ─────────────────────────────────────────────────────────────────

    fn save(&self) -> Saved {
        Saved {
            mark: self.mark(),
            newline_before: self.newline_before,
            brace_scopes: self.brace_scopes.clone(),
            tokens: self.tokens.len(),
            jsx_element_end: self.jsx_element_end,
        }
    }

    fn restore(&mut self, saved: Saved) {
        self.pos = saved.mark.pos;
        self.line = saved.mark.line;
        self.col = saved.mark.col;
        self.newline_before = saved.newline_before;
        self.brace_scopes = saved.brace_scopes;
        self.tokens.truncate(saved.tokens);
        self.jsx_element_end = saved.jsx_element_end;
    }

    /// At a `<` where an expression may start: lexes the JSX element starting there, or a
    /// plain `<` for a `TypeScript` generic arrow function or when no element lexes there
    /// (remembering why, see [`Lexed::jsx_failures`]).
    fn scan_jsx_or_less_than(&mut self, start: Mark) {
        let offset = start.pos as u32;
        let already_failed = !self.jsx_failures.is_empty() && self.jsx_failures.contains_key(&offset);
        if !((self.typescript && self.is_ts_arrow_fn_jsx()) || already_failed) {
            let saved = self.save();
            match self.scan_jsx_element(start) {
                Ok(()) => {
                    self.jsx_element_end = Some(self.tokens.len() - 1);
                    return;
                }
                Err(error) => {
                    self.restore(saved);
                    let at_end = &*error.message == UNEXPECTED_END;
                    let blame = match &self.jsx_blame {
                        None => true,
                        Some((_, blamed_at_end)) => self.typescript && *blamed_at_end,
                    };
                    if blame {
                        self.jsx_blame = Some((error.clone(), at_end));
                    }
                    self.jsx_failures.insert(offset, error);
                }
            }
        }
        let kind = self.scan_less_than(self.byte_at(1));
        self.push(kind, start);
    }

    /// Bun's `isTSArrowFnJSX` at a `<` in a `.tsx` file: whether `<T,`, `<T =` or
    /// `<T extends X` (optionally `<const T…`, `X` not `=`, `>` or `/`) begins the type
    /// parameters of a generic arrow function rather than a JSX element.
    fn is_ts_arrow_fn_jsx(&self) -> bool {
        let src = self.src;
        let bytes = src.as_bytes();
        let mut at = skip_trivia_at(src, self.pos + 1);
        let mut word = identifier_at(src, at);
        if word == Some("const") {
            at = skip_trivia_at(src, at + "const".len());
            word = identifier_at(src, at);
        }
        let Some(name) = word else {
            return false;
        };
        if TokenKind::keyword_from_str(name).is_some() {
            return false;
        }
        at = skip_trivia_at(src, at + name.len());
        match bytes.get(at) {
            Some(b',') => true,
            Some(b'=') => !matches!(bytes.get(at + 1), Some(b'=' | b'>')),
            _ if identifier_at(src, at) == Some("extends") => {
                let after = skip_trivia_at(src, at + "extends".len());
                match bytes.get(after) {
                    Some(b'=' | b'>') => matches!(bytes.get(after + 1), Some(b'=' | b'>')),
                    Some(b'/') => bytes.get(after + 1) == Some(&b'='),
                    _ => true,
                }
            }
            _ => false,
        }
    }

    /// Pushes the one-character token `kind` at the current position.
    fn push_char(&mut self, kind: TokenKind<'a>) {
        let start = self.mark();
        self.bump();
        self.push(kind, start);
    }

    /// Bun's error for a JSX tag missing `what` at the current position.
    #[cold]
    fn jsx_expected(&self, what: &str) -> CompileError {
        let start = self.mark();
        match self.peek() {
            None => self.error(UNEXPECTED_END, start),
            Some(c) => self.error(format!("Expected {what} but found \"{c}\""), start),
        }
    }

    /// Lexes the JSX element or fragment whose `<` is at `start`, through its last `>`.
    fn scan_jsx_element(&mut self, start: Mark) -> Result<(), CompileError> {
        self.bump();
        self.push(TokenKind::JsxTagStart, start);
        self.scan_jsx_element_rest()
    }

    /// Lexes a JSX element or fragment after its `<`.
    fn scan_jsx_element_rest(&mut self) -> Result<(), CompileError> {
        self.skip_trivia()?;
        if self.peek() == Some('>') {
            self.push_char(TokenKind::Gt);
            return self.scan_jsx_children();
        }
        self.scan_jsx_tag_name()?;
        if self.typescript && self.peek() == Some('<') {
            self.skip_jsx_type_args()?;
        }
        let mut seen_string = false;
        loop {
            self.skip_trivia()?;
            match self.peek() {
                Some('/') => {
                    self.push_char(TokenKind::Slash);
                    self.skip_trivia()?;
                    return self.expect_jsx_gt();
                }
                Some('>') => {
                    self.push_char(TokenKind::Gt);
                    return self.scan_jsx_children();
                }
                Some('{') => {
                    self.push_char(TokenKind::LBrace);
                    self.scan_jsx_expression_container()?;
                }
                Some(c) if is_id_start(c) => {
                    self.scan_jsx_name("identifier")?;
                    self.skip_trivia()?;
                    if self.peek() != Some('=') {
                        continue;
                    }
                    self.push_char(TokenKind::Eq);
                    self.skip_trivia()?;
                    match self.peek() {
                        Some(quote @ ('"' | '\'')) => {
                            self.scan_jsx_string(quote)?;
                            seen_string = true;
                        }
                        Some('{') => {
                            self.push_char(TokenKind::LBrace);
                            self.scan_jsx_expression_container()?;
                        }
                        _ => return Err(self.jsx_expected("\"{\"")),
                    }
                }
                // `content="say \"hi\""`: the string ended at the escaped quote.
                Some('\\') if seen_string => {
                    return Err(self.error(
                        "Invalid JSX escape - use XML entity codes quotes or pass a JavaScript string instead",
                        self.mark(),
                    ));
                }
                _ => return Err(self.jsx_expected("\">\"")),
            }
        }
    }

    /// Lexes a tag name (`div`, `A.B.C`, `ns:tag`) and the trivia after it.
    fn scan_jsx_tag_name(&mut self) -> Result<(), CompileError> {
        self.scan_jsx_name("JSX element name")?;
        loop {
            self.skip_trivia()?;
            if self.peek() != Some('.') {
                return Ok(());
            }
            self.push_char(TokenKind::Dot);
            self.skip_trivia()?;
            self.scan_jsx_name("identifier")?;
        }
    }

    /// Lexes a JSX name: an identifier that may contain `-`, optionally `ns:` before it.
    fn scan_jsx_name(&mut self, what: &str) -> Result<(), CompileError> {
        let start = self.mark();
        if !self.peek().is_some_and(is_id_start) {
            return Err(self.jsx_expected(what));
        }
        self.skip_jsx_name_part();
        if self.peek() == Some(':') {
            self.bump();
            if !self.peek().is_some_and(is_id_start) {
                let raw = &self.src[start.pos..self.pos];
                return Err(self.error(
                    format!("Expected identifier after \"{raw}\" in namespaced JSX name"),
                    start,
                ));
            }
            self.skip_jsx_name_part();
        }
        let name = &self.src[start.pos..self.pos];
        self.push(TokenKind::JsxName(name), start);
        Ok(())
    }

    fn skip_jsx_name_part(&mut self) {
        while self.peek().is_some_and(|c| is_id_part(c) || c == '-') {
            self.bump();
        }
    }

    fn expect_jsx_gt(&mut self) -> Result<(), CompileError> {
        if self.peek() != Some('>') {
            return Err(self.jsx_expected("\">\""));
        }
        self.push_char(TokenKind::Gt);
        Ok(())
    }

    /// Skips the type arguments after a tag name in `TypeScript` (`<Select<Item> />`).
    fn skip_jsx_type_args(&mut self) -> Result<(), CompileError> {
        let mut depth = 0usize;
        loop {
            self.skip_trivia()?;
            let start = self.mark();
            let Some(&byte) = self.src.as_bytes().get(self.pos) else {
                return Err(self.error(UNEXPECTED_END, start));
            };
            if byte == b'}' && self.brace_scopes.last() == Some(&BraceScope::JsxContainer(0)) {
                return Err(self.jsx_expected("\">\""));
            }
            match self.scan_token(byte, start)? {
                TokenKind::Lt => depth += 1,
                TokenKind::Shl => depth += 2,
                TokenKind::Gt => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
    }

    /// Lexes the children of an element after its opening tag's `>`, through its closing
    /// tag's `>`.
    fn scan_jsx_children(&mut self) -> Result<(), CompileError> {
        loop {
            let start = self.mark();
            match self.peek() {
                None => return Err(self.error(UNEXPECTED_END, start)),
                Some('{') => {
                    self.push_char(TokenKind::LBrace);
                    self.scan_jsx_expression_container()?;
                }
                Some('<') => {
                    self.push_char(TokenKind::JsxTagStart);
                    self.skip_trivia()?;
                    if self.peek() != Some('/') {
                        self.scan_jsx_element_rest()?;
                        continue;
                    }
                    self.push_char(TokenKind::Slash);
                    self.skip_trivia()?;
                    if self.peek() != Some('>') {
                        self.scan_jsx_tag_name()?;
                    }
                    return self.expect_jsx_gt();
                }
                Some(_) => self.scan_jsx_text(start)?,
            }
        }
    }

    /// Lexes the text of a child up to the next `{` or `<`. Text that collapses to
    /// nothing (white space with a line break) yields no token.
    fn scan_jsx_text(&mut self, start: Mark) -> Result<(), CompileError> {
        let mut needs_fixing = false;
        loop {
            match self.peek() {
                None => return Err(self.error(UNEXPECTED_END, start)),
                Some('{' | '<') => break,
                Some(c) => {
                    needs_fixing |= c == '&' || c == '\r' || c == '\n' || !c.is_ascii();
                    self.bump();
                }
            }
        }
        let src = self.src;
        let text = &src[start.pos..self.pos];
        let value = if needs_fixing {
            decode_jsx_text(text, self.arena).map_err(|message| self.error(message, start))?
        } else {
            Literal::text(text)
        };
        if !value.is_empty() {
            self.push(TokenKind::JsxText(value), start);
        }
        Ok(())
    }

    /// Lexes a JSX attribute string at its opening `quote`. Backslashes escape nothing;
    /// entities are decoded (and line breaks collapsed) only when the string holds `&`, a
    /// non-ASCII character, or a backslash before `u`, a tab, form feed, vertical tab,
    /// backspace or NUL, as in Bun.
    fn scan_jsx_string(&mut self, quote: char) -> Result<(), CompileError> {
        let start = self.mark();
        self.bump();
        let text_start = self.pos;
        let mut needs_decode = false;
        let mut after_backslash = false;
        loop {
            match self.peek() {
                None => return Err(self.error("unterminated string literal", start)),
                Some(c) if c == quote => break,
                Some(c) => {
                    needs_decode |= c == '&'
                        || !c.is_ascii()
                        || (after_backslash
                            && matches!(c, 'u' | '\t' | '\u{b}' | '\u{c}' | '\u{8}' | '\0'));
                    after_backslash = c == '\\';
                    self.bump();
                }
            }
        }
        let src = self.src;
        let text = &src[text_start..self.pos];
        self.bump();
        let value = if needs_decode {
            decode_jsx_text(text, self.arena).map_err(|message| self.error(message, start))?
        } else {
            Literal::text(text)
        };
        self.push(TokenKind::Str(value), start);
        Ok(())
    }

    /// Lexes the tokens of a JSX expression container after its `{`, through its `}`.
    fn scan_jsx_expression_container(&mut self) -> Result<(), CompileError> {
        self.brace_scopes.push(BraceScope::JsxContainer(0));
        loop {
            self.skip_trivia()?;
            let start = self.mark();
            match self.src.as_bytes().get(self.pos).copied() {
                None => return Err(self.error(UNEXPECTED_END, start)),
                Some(b'}') if self.brace_scopes.last() == Some(&BraceScope::JsxContainer(0)) => {
                    self.brace_scopes.pop();
                    self.push_char(TokenKind::RBrace);
                    return Ok(());
                }
                Some(byte) => self.scan_next(byte, start)?,
            }
        }
    }

    // ── Regular expressions ─────────────────────────────────────────────────

    fn scan_regex(&mut self, start: Mark) -> Result<TokenKind<'a>, CompileError> {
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
        let pattern = &self.src[pattern_start..self.pos];
        self.bump();
        let flags_start = self.pos;
        while self.peek().is_some_and(is_id_part) {
            self.bump();
        }
        if self.peek() == Some('\\') {
            return Err(self.error("escape sequences are not allowed in regular expression flags", start));
        }
        let flags = &self.src[flags_start..self.pos];
        Ok(TokenKind::Regex(self.arena.alloc(RegexLiteral { pattern, flags })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TokenKind::*;

    fn kinds<'a>(source: &'a str, arena: &'a Bump) -> Vec<TokenKind<'a>> {
        lex(source, arena)
            .unwrap_or_else(|err| panic!("lex {source:?}: {err}"))
            .into_iter()
            .map(|token| token.kind)
            .collect()
    }

    fn py(text: &str) -> Literal<'_> {
        Literal::text(text)
    }

    fn ident(name: &str) -> TokenKind<'_> {
        Ident(name)
    }

    fn chunk<'a>(cooked: &'a str, raw: &'a str) -> TemplateChunk<'a> {
        TemplateChunk {
            cooked: Some(py(cooked)),
            raw,
        }
    }

    fn lex_err(source: &str) -> CompileError {
        lex(source, &Bump::new()).expect_err(source)
    }

    #[test]
    fn integers_in_every_spelling() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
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
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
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
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        let lex = |source| lex(source, &arena);
        assert_eq!(
            kinds("123n 0xFF_FFn 0n 0b1n"),
            vec![
                BigInt("123"),
                BigInt("0xFFFF"),
                BigInt("0"),
                BigInt("0b1"),
                Eof
            ]
        );
        assert!(lex("1.5n").is_err());
    }

    #[test]
    fn bad_numbers() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        let lex = |source| lex(source, &arena);
        for source in ["017", "08", "1__0", "1_", "0_1", "3in x", "0x", "1e", "0x_1"] {
            assert!(lex(source).is_err(), "{source}");
        }
        // `1..toString()` is a number then a member access.
        assert_eq!(kinds("1..a"), vec![Int(1), Dot, ident("a"), Eof]);
    }

    #[test]
    fn string_escapes() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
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
    fn identifiers_and_unescaped_literals_borrow_the_source() {
        let arena = Bump::new();
        let source = String::from("alpha 'beta' `gamma` \\u0064elta");
        let tokens = lex(&source, &arena).unwrap();
        let [Token { kind: Ident(alpha), .. }, Token { kind: Str(beta), .. },
            Token { kind: TemplateNoSub(gamma), .. }, Token { kind: Ident(delta), .. }, ..] = &tokens[..] else {
            panic!("unexpected tokens: {tokens:?}");
        };
        assert_eq!(alpha.as_ptr(), source.as_ptr());
        assert_eq!(beta.as_str().unwrap().as_ptr(), source[7..].as_ptr());
        assert_eq!(gamma.raw.as_ptr(), source[14..].as_ptr());
        assert_eq!(gamma.cooked.and_then(Literal::as_str), Some("gamma"));
        assert_eq!(*delta, "delta");
    }

    #[test]
    fn lone_surrogates_survive() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        assert_eq!(kinds(r#""\uD800x""#), vec![Str(Literal::decoded(b"\xed\xa0\x80x")), Eof]);
        assert_eq!(kinds(r#""\uDC00""#), vec![Str(Literal::decoded(b"\xed\xb0\x80")), Eof]);
    }

    #[test]
    fn bad_strings() {
        let arena = Bump::new();
        let lex = |source| lex(source, &arena);
        for source in ["'abc", "'a\nb'", r"'\01'", r"'\8'", r"'\x4'", r"'\u{110000}'", r"'\u12'"] {
            assert!(lex(source).is_err(), "{source:?}");
        }
    }

    #[test]
    fn templates_nest() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        assert_eq!(
            kinds("`a${`b${c}`}d`"),
            vec![
                TemplateHead(&chunk("a", "a")),
                TemplateHead(&chunk("b", "b")),
                ident("c"),
                TemplateTail(&chunk("", "")),
                TemplateTail(&chunk("d", "d")),
                Eof
            ]
        );
        assert_eq!(
            kinds("`x${ {a: 1}.a }y${z}w`"),
            vec![
                TemplateHead(&chunk("x", "x")),
                LBrace,
                ident("a"),
                Colon,
                Int(1),
                RBrace,
                Dot,
                ident("a"),
                TemplateMiddle(&chunk("y", "y")),
                ident("z"),
                TemplateTail(&chunk("w", "w")),
                Eof
            ]
        );
    }

    #[test]
    fn template_raw_and_cooked() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        let lex = |source| lex(source, &arena);
        assert_eq!(
            kinds("`a\\n\r\nb`"),
            vec![TemplateNoSub(&chunk("a\n\nb", "a\\n\nb")), Eof]
        );
        assert_eq!(
            kinds(r"`\unicode`"),
            vec![
                TemplateNoSub(&TemplateChunk {
                    cooked: None,
                    raw: r"\unicode"
                }),
                Eof
            ]
        );
        assert!(lex("`abc").is_err());
    }

    #[test]
    fn regex_versus_division() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        let lex = |source| lex(source, &arena);
        assert_eq!(
            kinds("a / b / c"),
            vec![ident("a"), Slash, ident("b"), Slash, ident("c"), Eof]
        );
        assert_eq!(
            kinds("x = /ab[/]c\\//gi"),
            vec![
                ident("x"),
                Eq,
                Regex(&RegexLiteral { pattern: "ab[/]c\\/", flags: "gi" }),
                Eof
            ]
        );
        assert_eq!(
            kinds("return /x/"),
            vec![
                Return,
                Regex(&RegexLiteral { pattern: "x", flags: "" }),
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
        let arena = Bump::new();
        let lex = |source| lex(source, &arena);
        let tokens = lex("a\nb /* x\n */ c // d\n e /* f */ g").unwrap();
        let flags: Vec<bool> = tokens.iter().map(|token| token.has_newline_before).collect();
        assert_eq!(flags, vec![false, true, true, true, false, false]);
        assert!(lex("/* open").is_err());
    }

    #[test]
    fn greater_than_is_always_split() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        let lex = |source| lex(source, &arena);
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
            tokens.iter().map(|t| t.kind).collect::<Vec<_>>(),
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
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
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
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        let lex = |source| lex(source, &arena);
        assert_eq!(
            kinds("let $x _y café \\u0061b #priv class of"),
            vec![
                ident("let"),
                ident("$x"),
                ident("_y"),
                ident("café"),
                ident("ab"),
                PrivateIdent("priv"),
                Class,
                ident("of"),
                Eof
            ]
        );
        assert!(lex("\\u0063lass").is_err());
        assert!(lex("# x").is_err());
    }

    #[test]
    fn ascii_identifier_cursor_falls_back_for_unicode_and_escapes() {
        let arena = Bump::new();
        let tokens = lex("  abcé \\u0061b\r\n\tfoo\\u0030", &arena).unwrap();
        assert_eq!(tokens[0].kind, ident("abcé"));
        assert_eq!(tokens[0].span, Span::new(2, 7, 1, 3));
        assert_eq!(tokens[1].kind, ident("ab"));
        assert_eq!(tokens[2].kind, ident("foo0"));
        assert_eq!((tokens[2].span.line, tokens[2].span.col), (2, 2));
        assert!(tokens[2].has_newline_before);
        assert_eq!(lex("abc", &arena).unwrap()[0].kind, ident("abc"));
        assert_eq!((lex_err("a\r\n  \\u0020").line, lex_err("a\r\n  \\u0020").column), (2, 3));
    }

    #[test]
    fn bom_hashbang_and_positions() {
        let arena = Bump::new();
        let lex = |source| lex(source, &arena);
        let tokens = lex("\u{feff}#!/usr/bin/env node\nlet\n  x").unwrap();
        assert_eq!(tokens[0].kind, ident("let"));
        assert_eq!((tokens[0].span.line, tokens[0].span.col), (2, 1));
        assert_eq!((tokens[1].span.line, tokens[1].span.col), (3, 3));
        assert!(tokens[0].has_newline_before);
        let tokens = lex("α??=β\r\n  γ!==δ").unwrap();
        assert_eq!(tokens[2].span, Span::new(5, 7, 1, 5));
        assert_eq!(tokens[3].span, Span::new(11, 13, 2, 3));
        assert!(tokens[3].has_newline_before);
        assert_eq!(tokens[5].span, Span::new(16, 18, 2, 7));
        let err = lex_err("a\n  'open");
        assert_eq!((err.line, err.column), (2, 3));
    }

    #[test]
    fn comments_preserve_unicode_columns_and_line_terminators() {
        let arena = Bump::new();
        let source = "/*é*/x//a\u{10400}\u{2028}/*x\r\ny\rz\u{2029}\u{10400}*/y//é\u{10400}";
        let tokens = lex(source, &arena).unwrap();
        assert_eq!(tokens[0].span, Span::new(6, 7, 1, 6));
        assert_eq!(tokens[1].span.line, 5);
        assert_eq!(tokens[1].span.col, 4);
        assert!(tokens[1].has_newline_before);
        assert_eq!(tokens[2].span.col, 9);
    }

    #[test]
    fn html_comments_rejected() {
        let arena = Bump::new();
        let kinds = |source| kinds(source, &arena);
        let lex = |source| lex(source, &arena);
        assert!(lex("a <!-- b").is_err());
        assert!(lex("a\n--> b").is_err());
        assert_eq!(kinds("x-->y"), vec![ident("x"), MinusMinus, Gt, ident("y"), Eof]);
    }

    fn jsx_kinds<'a>(source: &'a str, typescript: bool, arena: &'a Bump) -> Vec<TokenKind<'a>> {
        lex_jsx(source, typescript, arena)
            .unwrap_or_else(|err| panic!("lex {source:?}: {err}"))
            .tokens
            .into_iter()
            .map(|token| token.kind)
            .collect()
    }

    fn text(value: &str) -> TokenKind<'_> {
        JsxText(Literal::text(value))
    }

    fn string(value: &str) -> TokenKind<'_> {
        Str(Literal::text(value))
    }

    fn name(value: &str) -> TokenKind<'_> {
        JsxName(value)
    }

    #[test]
    fn jsx_elements() {
        let arena = Bump::new();
        let jsx_kinds = |source, typescript| jsx_kinds(source, typescript, &arena);
        let lex_jsx = |source, typescript| lex_jsx(source, typescript, &arena);
        assert_eq!(
            jsx_kinds("x = <a-b c:d=\"q\" {...e}>it's {y}<br />\n </a-b> / 2", false),
            vec![
                ident("x"),
                Eq,
                JsxTagStart,
                name("a-b"),
                name("c:d"),
                Eq,
                string("q"),
                LBrace,
                Ellipsis,
                ident("e"),
                RBrace,
                Gt,
                text("it's "),
                LBrace,
                ident("y"),
                RBrace,
                JsxTagStart,
                name("br"),
                Slash,
                Gt,
                JsxTagStart,
                Slash,
                name("a-b"),
                Gt,
                // After an element, `/` divides.
                Slash,
                Int(2),
                Eof,
            ]
        );
        // Attribute strings have no escapes; templates nest inside containers.
        assert_eq!(
            jsx_kinds("<a b='c\\' d={`${1}`}>{`}`}</a>", false),
            vec![
                JsxTagStart,
                name("a"),
                name("b"),
                Eq,
                string("c\\"),
                name("d"),
                Eq,
                LBrace,
                TemplateHead(&TemplateChunk { cooked: Some(Literal::text("")), raw: "" }),
                Int(1),
                TemplateTail(&TemplateChunk { cooked: Some(Literal::text("")), raw: "" }),
                RBrace,
                Gt,
                LBrace,
                TemplateNoSub(&TemplateChunk {
                    cooked: Some(Literal::text("}")),
                    raw: "}"
                }),
                RBrace,
                JsxTagStart,
                Slash,
                name("a"),
                Gt,
                Eof,
            ]
        );
        // `<` after an operand compares; in a `.tsx` file `<T,>` starts a generic arrow.
        assert_eq!(jsx_kinds("a <b", false), vec![ident("a"), Lt, ident("b"), Eof]);
        assert_eq!(
            jsx_kinds("<T,>(x) => x", true),
            vec![Lt, ident("T"), Comma, Gt, LParen, ident("x"), RParen, Arrow, ident("x"), Eof]
        );
        assert_eq!(jsx_kinds("<T extends U>(x) => x", true)[0], Lt);
        assert_eq!(jsx_kinds("<T extends>x</T>", true)[0], JsxTagStart);
        // A `<` that is no element stays a plain `<`, remembering why.
        let lexed = lex_jsx("type F = <T>(x: T) => T;", true).unwrap();
        assert_eq!(lexed.tokens[3].kind, Lt);
        assert_eq!(&*lexed.jsx_failures[&9].message, UNEXPECTED_END);
    }

    #[test]
    fn jsx_pragmas() {
        let arena = Bump::new();
        let lex = |source| lex(source, &arena);
        let lex_jsx = |source, typescript| lex_jsx(source, typescript, &arena);
        let pragmas = |source: &str| super::lex_jsx(source, false, &arena).unwrap().pragmas;
        assert_eq!(
            pragmas("/** @jsx h.c @jsxFrag F */\n// #jsxImportSource preact\n/* @jsxRuntime classic*/"),
            JsxPragmas {
                factory: Some("h.c".into()),
                fragment: Some("F".into()),
                runtime: Some("classic".into()),
                import_source: Some("preact".into()),
            }
        );
        // An argument needs white space before it, and a block comment's runs on.
        assert_eq!(pragmas("// @jsx\n// @jsxRuntimeX y").factory, None);
        assert_eq!(pragmas("/* @jsxRuntime classic\n */").runtime, Some("classic\n".into()));
        // A later pragma without white space after its name is none; with white space but
        // no argument it unsets the earlier one.
        assert_eq!(pragmas("// @jsx h\n// @jsx").factory, Some("h".into()));
        assert_eq!(pragmas("// @jsx h\n// @jsx ").factory, None);
        assert_eq!(lex_jsx("x // @jsx h", false).map(|lexed| lexed.pragmas.factory), Ok(Some("h".into())));
        assert_eq!(lex("// @jsx h").map(|tokens| tokens.len()), Ok(1));
    }
}

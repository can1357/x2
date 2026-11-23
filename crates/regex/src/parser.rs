//! Rust regular expression syntax parser.
//!
//! Supports standard regex syntax: literals, escapes (`\n`, `\r`, `\t`, `\f`, `\v`, `\a`,
//! `\0`, `\xHH`, `\uHHHH`, `\u{H...}`, `\d`, `\D`, `\w`, `\W`, `\s`, `\S`, `\b`, `\B`, `\A`,
//! `\z`, `\Z`, `\1`..`\9`, `\k<name>`, `\p{...}`, `\P{...}`), character classes `[...]` with
//! ranges and escapes, `.`, `^`, `$`, `|`, quantifiers (`*`, `+`, `?`, `{n}`, `{n,}`, `{n,m}`
//! plus lazy `*?` and possessive `*+`), capturing groups `(...)`, named groups `(?P<name>...)`
//! and `(?<name>...)`, non-capturing `(?:...)`, atomic `(?>...)`, inline flags `(?imsx-imsx)`
//! and `(?imsx-imsx:...)`, and lookarounds `(?=...)`, `(?!...)`, `(?<=...)`, `(?<!...)`.

use core::fmt;
use std::sync::LazyLock;

use crate::charset::{self, CaseFold, CharSet, MAX_CODEPOINT};
use crate::hir::{Assertion, Atom, Dialect, Expr, Hir};

/// Regex syntax error returned by the Rust parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// Human-readable description of the syntax error.
    pub message: String,
    /// Byte offset in the pattern string where the error was detected.
    pub offset: usize,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "regex parse error at offset {}: {}",
            self.offset, self.message
        )
    }
}

impl std::error::Error for ParseError {}

/// Compilation flags for the Rust regex parser.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ParseFlags {
    /// Case-insensitive matching (`(?i)`).
    pub case_insensitive: bool,
    /// Multi-line mode (`(?m)`): `^` and `$` match at line boundaries.
    pub multi_line: bool,
    /// Dot-matches-newline (`(?s)`).
    pub dot_matches_new_line: bool,
    /// Extended/verbose whitespace & `#` comments (`(?x)`).
    pub ignore_whitespace: bool,
    /// Swap greediness (`(?U)`).
    pub swap_greed: bool,
    /// Unicode mode (`true` by default; `false` for ASCII-only classes/folding).
    pub unicode: bool,
}

impl Default for ParseFlags {
    fn default() -> Self {
        Self::new()
    }
}
impl ParseFlags {
    /// Standard defaults (Unicode enabled, case-sensitive, single-line).
    pub const fn new() -> Self {
        Self {
            case_insensitive: false,
            multi_line: false,
            dot_matches_new_line: false,
            ignore_whitespace: false,
            swap_greed: false,
            unicode: true,
        }
    }

    const fn fold(self) -> CaseFold {
        if !self.case_insensitive {
            CaseFold::None
        } else if self.unicode {
            CaseFold::PythonUnicode
        } else {
            CaseFold::Ascii
        }
    }
}

/// Parses `pattern` with `flags` into an optimized [`Hir`].
pub fn parse(pattern: &str, flags: ParseFlags) -> Result<Hir, ParseError> {
    let chars: Vec<(usize, char)> = pattern.char_indices().collect();
    let mut parser = Parser {
        pattern,
        chars: &chars,
        pos: 0,
        flags,
        captures: 0,
        depth: 0,
        names: Vec::new(),
    };
    let root = parser.parse_alt()?;
    if parser.pos < parser.chars.len() {
        return Err(parser.err("unexpected closing parenthesis ')'"));
    }
    let mut hir = Hir {
        root,
        captures: parser.captures,
        names: parser.names,
        dialect: Dialect::Rust,
        track_lastindex: false,
    };
    hir.optimize();
    Ok(hir)
}

struct Parser<'a> {
    pattern: &'a str,
    chars: &'a [(usize, char)],
    pos: usize,
    flags: ParseFlags,
    captures: usize,
    depth: usize,
    names: Vec<(String, Vec<usize>)>,
}

impl Parser<'_> {
    fn byte_offset(&self) -> usize {
        self.chars
            .get(self.pos)
            .map_or(self.pattern.len(), |&(off, _)| off)
    }

    fn err(&self, message: impl Into<String>) -> ParseError {
        ParseError {
            message: message.into(),
            offset: self.byte_offset(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).map(|&(_, c)| c)
    }

    fn peek_at(&self, delta: usize) -> Option<char> {
        self.chars.get(self.pos + delta).map(|&(_, c)| c)
    }

    fn next(&mut self) -> Option<char> {
        let &(_, ch) = self.chars.get(self.pos)?;
        self.pos += 1;
        Some(ch)
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn skip_trivia(&mut self) {
        if !self.flags.ignore_whitespace {
            return;
        }
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.pos += 1;
            } else if c == '#' {
                while let Some(ch) = self.next() {
                    if ch == '\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn parse_alt(&mut self) -> Result<Expr, ParseError> {
        let saved = self.flags;
        let mut branches = Vec::new();
        branches.push(self.parse_concat()?);
        while self.eat('|') {
            self.flags = saved;
            branches.push(self.parse_concat()?);
        }
        Ok(if branches.len() == 1 {
            branches.pop().expect("one branch")
        } else {
            Expr::Alt(branches)
        })
    }

    fn parse_concat(&mut self) -> Result<Expr, ParseError> {
        let mut items = Vec::new();
        loop {
            self.skip_trivia();
            match self.peek() {
                None | Some('|' | ')') => break,
                _ => {}
            }
            if let Some(atom_expr) = self.parse_piece()? {
                items.push(atom_expr);
            }
        }
        Ok(match items.len() {
            0 => Expr::Empty,
            1 => items.pop().expect("one item"),
            _ => Expr::Concat(items),
        })
    }

    fn parse_piece(&mut self) -> Result<Option<Expr>, ParseError> {
        let Some(base) = self.parse_atom()? else {
            return Ok(None);
        };
        self.skip_trivia();
        let Some((min, max)) = self.parse_quantifier()? else {
            return Ok(Some(base));
        };
        let mut greedy = !self.flags.swap_greed;
        let mut possessive = false;
        self.skip_trivia();
        if self.eat('?') {
            greedy = !greedy;
        } else if self.eat('+') {
            possessive = true;
            greedy = true;
        }
        if matches!(base, Expr::Assert(_) | Expr::Empty) {
            return Err(self.err("cannot quantify zero-width assertion or empty expression"));
        }
        Ok(Some(match base {
            Expr::Atom(atom) => Expr::RepeatAtom {
                atom,
                min,
                max,
                greedy,
                possessive,
            },
            other => Expr::Repeat {
                body: Box::new(other),
                min,
                max,
                greedy,
                possessive,
                clear_first: 0,
                clear_end: 0,
            },
        }))
    }

    fn parse_quantifier(&mut self) -> Result<Option<(u32, u32)>, ParseError> {
        match self.peek() {
            Some('*') => {
                self.pos += 1;
                Ok(Some((0, u32::MAX)))
            }
            Some('+') => {
                self.pos += 1;
                Ok(Some((1, u32::MAX)))
            }
            Some('?') => {
                self.pos += 1;
                Ok(Some((0, 1)))
            }
            Some('{') => {
                let save = self.pos;
                self.pos += 1;
                let Some(min) = self.parse_decimal() else {
                    self.pos = save;
                    return Ok(None);
                };
                let max = if self.eat(',') {
                    if self.eat('}') {
                        u32::MAX
                    } else {
                        let Some(hi) = self.parse_decimal() else {
                            self.pos = save;
                            return Ok(None);
                        };
                        if !self.eat('}') {
                            self.pos = save;
                            return Ok(None);
                        }
                        if hi < min {
                            return Err(self.err("quantifier maximum is less than minimum"));
                        }
                        hi
                    }
                } else if self.eat('}') {
                    min
                } else {
                    self.pos = save;
                    return Ok(None);
                };
                Ok(Some((min, max)))
            }
            _ => Ok(None),
        }
    }

    fn parse_decimal(&mut self) -> Option<u32> {
        let mut val = 0u32;
        let mut saw = false;
        while let Some(c) = self.peek().and_then(|c| c.to_digit(10)) {
            saw = true;
            val = val.checked_mul(10)?.checked_add(c)?;
            self.pos += 1;
        }
        saw.then_some(val)
    }

    fn parse_atom(&mut self) -> Result<Option<Expr>, ParseError> {
        let Some(c) = self.next() else {
            return Ok(None);
        };
        match c {
            '.' => Ok(Some(Expr::Atom(if self.flags.dot_matches_new_line {
                Atom::Any
            } else {
                Atom::AnyExceptLf
            }))),
            '^' => Ok(Some(Expr::Assert(if self.flags.multi_line {
                Assertion::StartLineLf
            } else {
                Assertion::StartText
            }))),
            '$' => Ok(Some(Expr::Assert(if self.flags.multi_line {
                Assertion::EndLineLf
            } else {
                Assertion::EndText
            }))),
            '*' | '+' | '?' => Err(self.err("nothing to repeat")),
            '[' => self.parse_class().map(Some),
            '(' => self.parse_group(),
            '\\' => self.parse_escape().map(Some),
            ch => Ok(Some(self.char_expr(u32::from(ch)))),
        }
    }

    fn char_expr(&self, cp: u32) -> Expr {
        let fold = self.flags.fold();
        if matches!(fold, CaseFold::None) {
            Expr::Atom(Atom::Char(cp))
        } else {
            Expr::Atom(Atom::CharFold {
                target: charset::fold_char(cp, fold),
                fold,
            })
        }
    }

    fn parse_group(&mut self) -> Result<Option<Expr>, ParseError> {
        if self.depth >= 64 {
            return Err(self.err("group nesting exceeds 64"));
        }
        self.depth += 1;
        let group = self.group_body();
        self.depth -= 1;
        group
    }

    fn group_body(&mut self) -> Result<Option<Expr>, ParseError> {
        if !self.eat('?') {
            self.captures += 1;
            let index = self.captures;
            let outer = self.flags;
            let body = self.parse_alt()?;
            self.flags = outer;
            if !self.eat(')') {
                return Err(self.err("unterminated capturing group"));
            }
            return Ok(Some(Expr::Capture {
                index,
                body: Box::new(body),
            }));
        }
        match self.peek() {
            Some(':') => {
                self.pos += 1;
                let outer = self.flags;
                let body = self.parse_alt()?;
                self.flags = outer;
                if !self.eat(')') {
                    return Err(self.err("unterminated non-capturing group"));
                }
                Ok(Some(body))
            }
            Some('>') => {
                self.pos += 1;
                let outer = self.flags;
                let body = self.parse_alt()?;
                self.flags = outer;
                if !self.eat(')') {
                    return Err(self.err("unterminated atomic group"));
                }
                Ok(Some(Expr::Atomic(Box::new(body))))
            }
            Some('=' | '!') => {
                let negative = self.next() == Some('!');
                let outer = self.flags;
                let body = self.parse_alt()?;
                self.flags = outer;
                if !self.eat(')') {
                    return Err(self.err("unterminated lookahead"));
                }
                Ok(Some(Expr::Look {
                    body: Box::new(body),
                    behind: false,
                    negative,
                    fixed_back: None,
                }))
            }
            Some('<') => {
                self.pos += 1;
                match self.peek() {
                    Some('=' | '!') => {
                        let negative = self.next() == Some('!');
                        let outer = self.flags;
                        let body = self.parse_alt()?;
                        self.flags = outer;
                        if !self.eat(')') {
                            return Err(self.err("unterminated lookbehind"));
                        }
                        Ok(Some(Expr::Look {
                            body: Box::new(body),
                            behind: true,
                            negative,
                            fixed_back: None,
                        }))
                    }
                    _ => self.parse_named_group().map(Some),
                }
            }
            Some('P') if self.peek_at(1) == Some('<') => {
                self.pos += 2;
                self.parse_named_group().map(Some)
            }
            Some('P') if self.peek_at(1) == Some('=') => {
                self.pos += 2;
                let name = self.parse_ident_until(')')?;
                let groups = self.lookup_group(&name)?;
                Ok(Some(Expr::BackRef {
                    groups,
                    fold: self.flags.fold(),
                }))
            }
            Some('#') => {
                while let Some(c) = self.next() {
                    if c == ')' {
                        return Ok(None);
                    }
                }
                Err(self.err("unterminated comment group"))
            }
            _ => self.parse_inline_flags(),
        }
    }

    fn parse_named_group(&mut self) -> Result<Expr, ParseError> {
        let name = self.parse_ident_until('>')?;
        self.captures += 1;
        let index = self.captures;
        match self.names.iter_mut().find(|(n, _)| *n == name) {
            Some((_, indices)) => indices.push(index),
            None => self.names.push((name, vec![index])),
        }
        let outer = self.flags;
        let body = self.parse_alt()?;
        self.flags = outer;
        if !self.eat(')') {
            return Err(self.err("unterminated named capturing group"));
        }
        Ok(Expr::Capture {
            index,
            body: Box::new(body),
        })
    }

    fn parse_ident_until(&mut self, term: char) -> Result<String, ParseError> {
        let mut name = String::new();
        while let Some(c) = self.next() {
            if c == term {
                if name.is_empty() {
                    return Err(self.err("empty capture group name"));
                }
                return Ok(name);
            }
            if !(c.is_alphanumeric() || c == '_') {
                return Err(self.err("invalid character in capture group name"));
            }
            name.push(c);
        }
        Err(self.err("unterminated capture group name"))
    }

    fn lookup_group(&self, name: &str) -> Result<Vec<usize>, ParseError> {
        self.names
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, indices)| indices.clone())
            .ok_or_else(|| self.err(format!("unknown capture group '{name}'")))
    }

    fn parse_inline_flags(&mut self) -> Result<Option<Expr>, ParseError> {
        let mut flags = self.flags;
        let mut clear = false;
        let mut saw = false;
        loop {
            match self.next() {
                Some('i') => {
                    flags.case_insensitive = !clear;
                    saw = true;
                }
                Some('m') => {
                    flags.multi_line = !clear;
                    saw = true;
                }
                Some('s') => {
                    flags.dot_matches_new_line = !clear;
                    saw = true;
                }
                Some('x') => {
                    flags.ignore_whitespace = !clear;
                    saw = true;
                }
                Some('U') => {
                    flags.swap_greed = !clear;
                    saw = true;
                }
                Some('u') => {
                    flags.unicode = !clear;
                    saw = true;
                }
                Some('a') => {
                    flags.unicode = clear;
                    saw = true;
                }
                Some('-') if !clear => {
                    clear = true;
                }
                Some(')') => {
                    if !saw {
                        return Err(self.err("empty inline flag group"));
                    }
                    self.flags = flags;
                    return Ok(None);
                }
                Some(':') => {
                    let outer = self.flags;
                    self.flags = flags;
                    let body = self.parse_alt()?;
                    self.flags = outer;
                    if !self.eat(')') {
                        return Err(self.err("unterminated scoped flag group"));
                    }
                    return Ok(Some(body));
                }
                _ => return Err(self.err("invalid inline flag or group syntax")),
            }
        }
    }

    fn parse_escape(&mut self) -> Result<Expr, ParseError> {
        let Some(c) = self.next() else {
            return Err(self.err("trailing backslash"));
        };
        match c {
            'A' => Ok(Expr::Assert(Assertion::StartText)),
            'z' => Ok(Expr::Assert(Assertion::EndText)),
            'Z' => Ok(Expr::Assert(Assertion::EndTextOrBeforeFinalNewline)),
            'b' => Ok(Expr::Assert(if self.flags.unicode {
                Assertion::WordBoundaryUnicode
            } else {
                Assertion::WordBoundaryAscii
            })),
            'B' => Ok(Expr::Assert(if self.flags.unicode {
                Assertion::NotWordBoundaryUnicode
            } else {
                Assertion::NotWordBoundaryAscii
            })),
            'd' => Ok(self.class_atom(self.digit_set(), false)),
            'D' => Ok(self.class_atom(self.digit_set(), true)),
            'w' => Ok(self.class_atom(self.word_set(), false)),
            'W' => Ok(self.class_atom(self.word_set(), true)),
            's' => Ok(self.class_atom(self.space_set(), false)),
            'S' => Ok(self.class_atom(self.space_set(), true)),
            'p' | 'P' => {
                let negated = c == 'P';
                let set = self.parse_unicode_property()?;
                Ok(self.class_atom(set, negated))
            }
            'k' => {
                if !self.eat('<') {
                    return Err(self.err("expected '<' after \\k"));
                }
                let name = self.parse_ident_until('>')?;
                let groups = self.lookup_group(&name)?;
                Ok(Expr::BackRef {
                    groups,
                    fold: self.flags.fold(),
                })
            }
            '1'..='9' => {
                let mut num = c.to_digit(10).expect("digit") as usize;
                while let Some(d) = self.peek().and_then(|d| d.to_digit(10)) {
                    let candidate = num * 10 + d as usize;
                    if candidate <= self.captures {
                        num = candidate;
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if num > self.captures {
                    return Err(self.err(format!("invalid backreference \\{num}")));
                }
                Ok(Expr::BackRef {
                    groups: vec![num],
                    fold: self.flags.fold(),
                })
            }
            other => {
                let cp = self.parse_char_escape(other)?;
                Ok(self.char_expr(cp))
            }
        }
    }

    fn class_atom(&self, set: CharSet, negated: bool) -> Expr {
        let fold = self.flags.fold();
        let closed = if matches!(fold, CaseFold::None) {
            set
        } else {
            charset::close_case_fold(&set, fold)
        };
        Expr::Atom(Atom::Class {
            set: closed,
            negated,
            fold: CaseFold::None,
        })
    }

    fn parse_char_escape(&mut self, c: char) -> Result<u32, ParseError> {
        Ok(match c {
            'n' => 0x0A,
            'r' => 0x0D,
            't' => 0x09,
            'f' => 0x0C,
            'v' => 0x0B,
            'a' => 0x07,
            '0' => 0x00,
            'x' => {
                if self.eat('{') {
                    self.parse_braced_hex()?
                } else {
                    self.parse_fixed_hex(2)?
                }
            }
            'u' => {
                if self.eat('{') {
                    self.parse_braced_hex()?
                } else {
                    self.parse_fixed_hex(4)?
                }
            }
            'U' => self.parse_fixed_hex(8)?,
            other => u32::from(other),
        })
    }

    fn parse_fixed_hex(&mut self, digits: usize) -> Result<u32, ParseError> {
        let mut val = 0u32;
        for _ in 0..digits {
            let Some(d) = self.next().and_then(|c| c.to_digit(16)) else {
                return Err(self.err("invalid hexadecimal escape"));
            };
            val = (val << 4) | d;
        }
        if val > MAX_CODEPOINT {
            return Err(self.err("code point out of Unicode range"));
        }
        Ok(val)
    }

    fn parse_braced_hex(&mut self) -> Result<u32, ParseError> {
        let mut val = 0u32;
        let mut saw = false;
        while let Some(c) = self.next() {
            if c == '}' {
                if !saw || val > MAX_CODEPOINT {
                    return Err(self.err("invalid braced hex escape"));
                }
                return Ok(val);
            }
            let Some(d) = c.to_digit(16) else {
                return Err(self.err("invalid hex digit in braced escape"));
            };
            saw = true;
            val = val
                .checked_mul(16)
                .and_then(|v| v.checked_add(d))
                .ok_or_else(|| self.err("hex escape overflow"))?;
        }
        Err(self.err("unterminated braced hex escape"))
    }

    fn parse_class(&mut self) -> Result<Expr, ParseError> {
        let negated = self.eat('^');
        let mut set = CharSet::new();
        let mut first = true;
        loop {
            let Some(c) = self.peek() else {
                return Err(self.err("unterminated character class"));
            };
            if c == ']' && !first {
                self.pos += 1;
                break;
            }
            first = false;
            let item = self.parse_class_item()?;
            if let ClassItem::Char(lo) = item
                && self.peek() == Some('-')
                && self.peek_at(1) != Some(']')
            {
                self.pos += 1; // consume '-'
                match self.parse_class_item()? {
                    ClassItem::Char(hi) => {
                        if lo > hi {
                            return Err(self.err("character class range out of order"));
                        }
                        set.add_range(lo, hi);
                    }
                    ClassItem::Set(s) => {
                        set.add_range(lo, lo);
                        set.add_range(u32::from(b'-'), u32::from(b'-'));
                        set = set.union(&s);
                    }
                }
            } else {
                match item {
                    ClassItem::Char(ch) => set.add_range(ch, ch),
                    ClassItem::Set(s) => set = set.union(&s),
                }
            }
        }
        Ok(self.class_atom(set, negated))
    }

    fn parse_class_item(&mut self) -> Result<ClassItem, ParseError> {
        let Some(c) = self.next() else {
            return Err(self.err("unterminated character class"));
        };
        if c != '\\' {
            return Ok(ClassItem::Char(u32::from(c)));
        }
        let Some(esc) = self.next() else {
            return Err(self.err("trailing backslash inside character class"));
        };
        Ok(match esc {
            'd' => ClassItem::Set(self.digit_set()),
            'D' => ClassItem::Set(self.digit_set().complement(MAX_CODEPOINT)),
            'w' => ClassItem::Set(self.word_set()),
            'W' => ClassItem::Set(self.word_set().complement(MAX_CODEPOINT)),
            's' => ClassItem::Set(self.space_set()),
            'S' => ClassItem::Set(self.space_set().complement(MAX_CODEPOINT)),
            'b' => ClassItem::Char(0x08),
            'p' => ClassItem::Set(self.parse_unicode_property()?),
            'P' => ClassItem::Set(self.parse_unicode_property()?.complement(MAX_CODEPOINT)),
            other => ClassItem::Char(self.parse_char_escape(other)?),
        })
    }

    fn digit_set(&self) -> CharSet {
        if !self.flags.unicode {
            return charset::ascii_digits();
        }
        static DIGITS: LazyLock<CharSet> =
            LazyLock::new(|| unicode_predicate_set(unicode::isdecimal));
        DIGITS.clone()
    }

    fn word_set(&self) -> CharSet {
        if !self.flags.unicode {
            return charset::ascii_word_set();
        }
        static WORD: LazyLock<CharSet> =
            LazyLock::new(|| unicode_predicate_set(charset::is_unicode_word));
        WORD.clone()
    }

    fn space_set(&self) -> CharSet {
        if !self.flags.unicode {
            return charset::ascii_space_set();
        }
        static SPACE: LazyLock<CharSet> = LazyLock::new(|| unicode_predicate_set(unicode::isspace));
        SPACE.clone()
    }

    fn parse_unicode_property(&mut self) -> Result<CharSet, ParseError> {
        let name = if self.eat('{') {
            let start = self.byte_offset();
            while self.peek().is_some_and(|c| c != '}') {
                self.pos += 1;
            }
            let name = &self.pattern[start..self.byte_offset()];
            if !self.eat('}') {
                return Err(self.err("unterminated Unicode property"));
            }
            name.to_owned()
        } else {
            let Some(c) = self.next() else {
                return Err(self.err("expected Unicode property name"));
            };
            c.to_string()
        };
        let prop = name
            .strip_prefix("gc=")
            .or_else(|| name.strip_prefix("General_Category="))
            .unwrap_or(&name);
        unicode_property(prop).ok_or_else(|| self.err(format!("unknown Unicode property '{name}'")))
    }
}

enum ClassItem {
    Char(u32),
    Set(CharSet),
}

fn unicode_predicate_set(pred: fn(u32) -> bool) -> CharSet {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let mut in_run = false;
    let mut start = 0u32;
    for cp in 0..=MAX_CODEPOINT {
        if pred(cp) {
            if !in_run {
                start = cp;
                in_run = true;
            }
        } else if in_run {
            ranges.push((start, cp - 1));
            in_run = false;
        }
    }
    if in_run {
        ranges.push((start, MAX_CODEPOINT));
    }
    CharSet::from_ranges(ranges)
}

fn unicode_property(name: &str) -> Option<CharSet> {
    use unicode::Category as Cat;
    let cats: Option<&[Cat]> = match name {
        "Lu" | "Uppercase_Letter" => Some(&[Cat::UppercaseLetter]),
        "Ll" | "Lowercase_Letter" => Some(&[Cat::LowercaseLetter]),
        "Lt" | "Titlecase_Letter" => Some(&[Cat::TitlecaseLetter]),
        "Lm" | "Modifier_Letter" => Some(&[Cat::ModifierLetter]),
        "Lo" | "Other_Letter" => Some(&[Cat::OtherLetter]),
        "L" | "Letter" => Some(&[
            Cat::UppercaseLetter,
            Cat::LowercaseLetter,
            Cat::TitlecaseLetter,
            Cat::ModifierLetter,
            Cat::OtherLetter,
        ]),
        "Nd" | "Decimal_Number" => Some(&[Cat::DecimalNumber]),
        "Nl" | "Letter_Number" => Some(&[Cat::LetterNumber]),
        "No" | "Other_Number" => Some(&[Cat::OtherNumber]),
        "N" | "Number" => Some(&[Cat::DecimalNumber, Cat::LetterNumber, Cat::OtherNumber]),
        "P" | "Punctuation" => Some(&[
            Cat::ConnectorPunctuation,
            Cat::DashPunctuation,
            Cat::OpenPunctuation,
            Cat::ClosePunctuation,
            Cat::InitialPunctuation,
            Cat::FinalPunctuation,
            Cat::OtherPunctuation,
        ]),
        "S" | "Symbol" => Some(&[
            Cat::MathSymbol,
            Cat::CurrencySymbol,
            Cat::ModifierSymbol,
            Cat::OtherSymbol,
        ]),
        "Z" | "Separator" => Some(&[
            Cat::SpaceSeparator,
            Cat::LineSeparator,
            Cat::ParagraphSeparator,
        ]),
        "M" | "Mark" => Some(&[Cat::NonspacingMark, Cat::SpacingMark, Cat::EnclosingMark]),
        _ => None,
    };
    if let Some(cats) = cats {
        let mut ranges = Vec::new();
        let mut in_run = false;
        let mut start = 0u32;
        for cp in 0..=MAX_CODEPOINT {
            if cats.contains(&unicode::category(cp)) {
                if !in_run {
                    start = cp;
                    in_run = true;
                }
            } else if in_run {
                ranges.push((start, cp - 1));
                in_run = false;
            }
        }
        if in_run {
            ranges.push((start, MAX_CODEPOINT));
        }
        return Some(CharSet::from_ranges(ranges));
    }
    match name {
        "ASCII" => Some(CharSet::from_ranges(vec![(0, 0x7F)])),
        "Any" => Some(CharSet::all(MAX_CODEPOINT)),
        "Lower" | "Lowercase" => Some(unicode_predicate_set(unicode::islower)),
        "Upper" | "Uppercase" => Some(unicode_predicate_set(unicode::isupper)),
        "White_Space" | "space" => Some(unicode_predicate_set(unicode::isspace)),
        "ASCII_Hex_Digit" | "AHex" => Some(CharSet::from_ranges(vec![
            (u32::from(b'0'), u32::from(b'9')),
            (u32::from(b'A'), u32::from(b'F')),
            (u32::from(b'a'), u32::from(b'f')),
        ])),
        _ => None,
    }
}

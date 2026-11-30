//! `_x2_re.compile_source`: CPython 3.15.2's `re._parser.parse` and `re._compiler._code` in
//! Rust.
//!
//! [`compile`] turns a pattern's code points into exactly the SRE words, flags, group count
//! and group names `re._compiler.compile` produces, by the same steps over the same
//! intermediate form (`SubPattern` lists of `(op, av)` items become [`Sub`] and [`Op`]). It
//! declines (`None`) wherever the Python parser or compiler would raise or warn, so
//! `re._compile` hands exactly those patterns to the Python code and their `PatternError`
//! (`msg`, `pos`, `lineno`, `colno`), `OverflowError`, `ValueError`, `FutureWarning` and
//! recursion behaviour stay the parser's. It also declines what it leaves to the Python
//! code on purpose: `re.DEBUG`, `\N{...}` escapes, group names that are not ASCII
//! identifiers, and nesting deeper than [`MAX_DEPTH`].

use core::cell::Cell;

use super::engine;

// SRE opcodes (`re._constants.OPCODES`).
const FAILURE: u32 = 0;
const SUCCESS: u32 = 1;
const ANY: u32 = 2;
const ANY_ALL: u32 = 3;
const ASSERT: u32 = 4;
const ASSERT_NOT: u32 = 5;
const AT: u32 = 6;
const BRANCH: u32 = 7;
const CATEGORY: u32 = 8;
const CHARSET: u32 = 9;
const BIGCHARSET: u32 = 10;
const GROUPREF: u32 = 11;
const GROUPREF_EXISTS: u32 = 12;
const IN: u32 = 13;
const INFO: u32 = 14;
const JUMP: u32 = 15;
const LITERAL: u32 = 16;
const MARK: u32 = 17;
const MAX_UNTIL: u32 = 18;
const MIN_UNTIL: u32 = 19;
const NOT_LITERAL: u32 = 20;
const NEGATE: u32 = 21;
const RANGE: u32 = 22;
const REPEAT: u32 = 23;
const REPEAT_ONE: u32 = 24;
const MIN_REPEAT_ONE: u32 = 26;
const ATOMIC_GROUP: u32 = 27;
const POSSESSIVE_REPEAT: u32 = 28;
const POSSESSIVE_REPEAT_ONE: u32 = 29;
const GROUPREF_IGNORE: u32 = 30;
const IN_IGNORE: u32 = 31;
const LITERAL_IGNORE: u32 = 32;
const NOT_LITERAL_IGNORE: u32 = 33;
const GROUPREF_LOC_IGNORE: u32 = 34;
const IN_LOC_IGNORE: u32 = 35;
const LITERAL_LOC_IGNORE: u32 = 36;
const NOT_LITERAL_LOC_IGNORE: u32 = 37;
const GROUPREF_UNI_IGNORE: u32 = 38;
const IN_UNI_IGNORE: u32 = 39;
const LITERAL_UNI_IGNORE: u32 = 40;
const NOT_LITERAL_UNI_IGNORE: u32 = 41;
const RANGE_UNI_IGNORE: u32 = 42;

// `ATCODES`.
const AT_BEGINNING: u32 = 0;
const AT_BEGINNING_LINE: u32 = 1;
const AT_BEGINNING_STRING: u32 = 2;
const AT_BOUNDARY: u32 = 3;
const AT_NON_BOUNDARY: u32 = 4;
const AT_END: u32 = 5;
const AT_END_LINE: u32 = 6;
const AT_END_STRING: u32 = 7;
const AT_LOC_BOUNDARY: u32 = 8;
const AT_LOC_NON_BOUNDARY: u32 = 9;
const AT_UNI_BOUNDARY: u32 = 10;
const AT_UNI_NON_BOUNDARY: u32 = 11;

// `CHCODES` the parser produces (`\d \D \s \S \w \W`); the rest are derived.
const CATEGORY_DIGIT: u32 = 0;
const CATEGORY_NOT_DIGIT: u32 = 1;
const CATEGORY_SPACE: u32 = 2;
const CATEGORY_NOT_SPACE: u32 = 3;
const CATEGORY_WORD: u32 = 4;
const CATEGORY_NOT_WORD: u32 = 5;
const CATEGORY_LOC_WORD: u32 = 8;
const CATEGORY_LOC_NOT_WORD: u32 = 9;
/// `CH_UNICODE` adds this to the eight ASCII categories.
const CATEGORY_UNI_OFFSET: u32 = 10;

// `SRE_FLAG_*`.
const FLAG_IGNORECASE: u32 = 2;
const FLAG_LOCALE: u32 = 4;
const FLAG_MULTILINE: u32 = 8;
const FLAG_DOTALL: u32 = 16;
const FLAG_UNICODE: u32 = 32;
const FLAG_VERBOSE: u32 = 64;
const FLAG_DEBUG: u32 = 128;
const FLAG_ASCII: u32 = 256;
const TYPE_FLAGS: u32 = FLAG_ASCII | FLAG_LOCALE | FLAG_UNICODE;

// `SRE_INFO_*`.
const INFO_PREFIX: u32 = 1;
const INFO_LITERAL: u32 = 2;
const INFO_CHARSET: u32 = 4;

/// `_sre.MAXREPEAT`.
const MAXREPEAT: u32 = u32::MAX;
/// `_sre.MAXGROUPS`.
const MAXGROUPS: usize = 1_073_741_823;
/// `re._compiler.MAXCODE`.
const MAXCODE: u128 = u32::MAX as u128;
/// `re._parser.MAXWIDTH`, the largest width `getwidth` reports.
const MAXWIDTH: u128 = 1 << 64;

/// The deepest group nesting compiled here; deeper patterns are the Python parser's, which
/// keeps them off the native stack (and raises `RecursionError` where CPython does).
const MAX_DEPTH: usize = 50;

/// `re._casefix._EXTRA_CASES`: lowercase code points that match others case-insensitively
/// beyond their simple case mappings, with those others in CPython's order.
const EXTRA_CASES: &[(u32, &[u32])] = &[
    (0x0069, &[0x0131]),
    (0x0073, &[0x017f]),
    (0x00b5, &[0x03bc]),
    (0x0131, &[0x0069]),
    (0x017f, &[0x0073]),
    (0x0345, &[0x03b9, 0x1fbe]),
    (0x0390, &[0x1fd3]),
    (0x03b0, &[0x1fe3]),
    (0x03b2, &[0x03d0]),
    (0x03b5, &[0x03f5]),
    (0x03b8, &[0x03d1]),
    (0x03b9, &[0x0345, 0x1fbe]),
    (0x03ba, &[0x03f0]),
    (0x03bc, &[0x00b5]),
    (0x03c0, &[0x03d6]),
    (0x03c1, &[0x03f1]),
    (0x03c2, &[0x03c3]),
    (0x03c3, &[0x03c2]),
    (0x03c6, &[0x03d5]),
    (0x03d0, &[0x03b2]),
    (0x03d1, &[0x03b8]),
    (0x03d5, &[0x03c6]),
    (0x03d6, &[0x03c0]),
    (0x03f0, &[0x03ba]),
    (0x03f1, &[0x03c1]),
    (0x03f5, &[0x03b5]),
    (0x0432, &[0x1c80]),
    (0x0434, &[0x1c81]),
    (0x043e, &[0x1c82]),
    (0x0441, &[0x1c83]),
    (0x0442, &[0x1c84, 0x1c85]),
    (0x044a, &[0x1c86]),
    (0x0463, &[0x1c87]),
    (0x1c80, &[0x0432]),
    (0x1c81, &[0x0434]),
    (0x1c82, &[0x043e]),
    (0x1c83, &[0x0441]),
    (0x1c84, &[0x0442, 0x1c85]),
    (0x1c85, &[0x0442, 0x1c84]),
    (0x1c86, &[0x044a]),
    (0x1c87, &[0x0463]),
    (0x1c88, &[0xa64b]),
    (0x1e61, &[0x1e9b]),
    (0x1e9b, &[0x1e61]),
    (0x1fbe, &[0x0345, 0x03b9]),
    (0x1fd3, &[0x0390]),
    (0x1fe3, &[0x03b0]),
    (0xa64b, &[0x1c88]),
    (0xfb05, &[0xfb06]),
    (0xfb06, &[0xfb05]),
];

/// `_sre.unicode_iscased`: whether `ch` has a different simple lower- or uppercase form.
pub(super) fn unicode_iscased(ch: u32) -> bool {
    if ch > 0x10_ffff {
        return false;
    }
    let upper = unicode::upper(ch).as_slice().first().copied().unwrap_or(ch);
    engine::lower(ch) != ch || upper != ch
}

/// `_sre.ascii_iscased`.
pub(super) const fn ascii_iscased(ch: u32) -> bool {
    ch < 128 && (ch as u8).is_ascii_alphabetic()
}

/// `_sre.ascii_tolower`.
pub(super) const fn ascii_tolower(ch: u32) -> u32 {
    if ch < 128 && (ch as u8).is_ascii_uppercase() {
        ch + 32
    } else {
        ch
    }
}

/// The case-insensitive helpers `_compile` picks (`iscased`, `tolower`, `fixes`): ASCII,
/// or Unicode with [`EXTRA_CASES`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fold {
    Ascii,
    Unicode,
}

impl Fold {
    /// The helpers `_compile` uses under `flags`: none unless `IGNORECASE` without `LOCALE`.
    const fn compiling(flags: u32) -> Option<Self> {
        if flags & FLAG_IGNORECASE == 0 || flags & FLAG_LOCALE != 0 {
            None
        } else {
            Some(Self::of(flags))
        }
    }

    /// `_get_iscased(flags)`: none unless `IGNORECASE`.
    const fn prefix(flags: u32) -> Option<Self> {
        if flags & FLAG_IGNORECASE == 0 {
            None
        } else {
            Some(Self::of(flags))
        }
    }

    const fn of(flags: u32) -> Self {
        if flags & FLAG_UNICODE != 0 {
            Self::Unicode
        } else {
            Self::Ascii
        }
    }

    fn iscased(self, ch: u32) -> bool {
        match self {
            Self::Ascii => ascii_iscased(ch),
            Self::Unicode => unicode_iscased(ch),
        }
    }

    fn lower(self, ch: u32) -> u32 {
        match self {
            Self::Ascii => ascii_tolower(ch),
            Self::Unicode => engine::lower(ch),
        }
    }

    /// `fixes[ch]`, when this fold has fixes and `ch` is among them.
    fn fixes(self, ch: u32) -> Option<&'static [u32]> {
        match self {
            Self::Ascii => None,
            Self::Unicode => EXTRA_CASES
                .binary_search_by_key(&ch, |&(key, _)| key)
                .ok()
                .map(|index| EXTRA_CASES[index].1),
        }
    }
}

/// `(lo, hi)` of `SubPattern.getwidth`, with Python's unbounded sums saturating far above
/// [`MAXWIDTH`], where they are clamped.
type Width = (u128, u128);

/// A set member (`IN` operand) as the parser and `_optimize_charset` produce them.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Member {
    Negate,
    Literal(u32),
    Range(u32, u32),
    RangeUniIgnore(u32, u32),
    Category(u32),
    Charset(Vec<u32>),
    BigCharset(Vec<u32>),
}

/// The quantifier kinds (`MIN_REPEAT`, `MAX_REPEAT`, `POSSESSIVE_REPEAT`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Repeat {
    Lazy,
    Greedy,
    Possessive,
}

/// One `(op, av)` item of a `SubPattern`.
enum Op {
    Literal(u32),
    NotLiteral(u32),
    Any,
    In(Vec<Member>),
    At(u32),
    Branch(Vec<Sub>),
    /// `SUBPATTERN`: a group, capturing when `group` is set, with scoped flags.
    Group {
        group: Option<usize>,
        add: u32,
        del: u32,
        body: Sub,
    },
    Atomic(Sub),
    Repeat {
        kind: Repeat,
        min: u32,
        max: u32,
        body: Sub,
    },
    GroupRef(usize),
    GroupRefExists {
        group: usize,
        yes: Sub,
        no: Option<Sub>,
    },
    /// `ASSERT` or `ASSERT_NOT`; `behind` is a `dir` of -1.
    Assert {
        negative: bool,
        behind: bool,
        body: Sub,
    },
    Failure,
}

impl Op {
    /// `item[0] != prefix` in `_parse_sub`: Python compares the `(op, av)` tuples, and an
    /// operand holding a `SubPattern` compares by identity, so it never equals another item's.
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Literal(a), Self::Literal(b))
            | (Self::NotLiteral(a), Self::NotLiteral(b))
            | (Self::At(a), Self::At(b)) => a == b,
            (Self::GroupRef(a), Self::GroupRef(b)) => a == b,
            (Self::Any, Self::Any) | (Self::Failure, Self::Failure) => true,
            (Self::In(a), Self::In(b)) => a == b,
            _ => false,
        }
    }

    /// `op in _REPEATCODES`.
    const fn is_repeat(&self) -> bool {
        matches!(self, Self::Repeat { .. })
    }
}

/// A `SubPattern`: its items and its cached width.
struct Sub {
    items: Vec<Op>,
    width: Cell<Option<Width>>,
}

impl Sub {
    const fn new(items: Vec<Op>) -> Self {
        Self {
            items,
            width: Cell::new(None),
        }
    }

    /// `SubPattern.getwidth`.
    fn width(&self, state: &State) -> Width {
        if let Some(width) = self.width.get() {
            return width;
        }
        let (mut lo, mut hi): Width = (0, 0);
        for op in &self.items {
            match op {
                Op::Branch(items) => {
                    let mut i = MAXWIDTH;
                    let mut j = 0;
                    for item in items {
                        let (l, h) = item.width(state);
                        i = i.min(l);
                        j = j.max(h);
                    }
                    lo = lo.saturating_add(i);
                    hi = hi.saturating_add(j);
                }
                Op::Atomic(body) | Op::Group { body, .. } => {
                    let (i, j) = body.width(state);
                    lo = lo.saturating_add(i);
                    hi = hi.saturating_add(j);
                }
                Op::Repeat { min, max, body, .. } => {
                    let (i, j) = body.width(state);
                    lo = lo.saturating_add(i.saturating_mul(u128::from(*min)));
                    if *max == MAXREPEAT && j != 0 {
                        hi = MAXWIDTH;
                    } else {
                        hi = hi.saturating_add(j.saturating_mul(u128::from(*max)));
                    }
                }
                Op::Any | Op::In(_) | Op::Literal(_) | Op::NotLiteral(_) => {
                    lo = lo.saturating_add(1);
                    hi = hi.saturating_add(1);
                }
                Op::GroupRef(group) => {
                    let (i, j) = state.widths[*group].expect("a referenced group is closed");
                    lo = lo.saturating_add(i);
                    hi = hi.saturating_add(j);
                }
                Op::GroupRefExists { yes, no, .. } => {
                    let (mut i, mut j) = yes.width(state);
                    if let Some(no) = no {
                        let (l, h) = no.width(state);
                        i = i.min(l);
                        j = j.max(h);
                    } else {
                        i = 0;
                    }
                    lo = lo.saturating_add(i);
                    hi = hi.saturating_add(j);
                }
                Op::At(_) | Op::Assert { .. } | Op::Failure => {}
            }
        }
        let width = (lo.min(MAXWIDTH), hi.min(MAXWIDTH));
        self.width.set(Some(width));
        width
    }
}

/// The parser's `State`.
struct State {
    flags: u32,
    /// `groupdict`, in definition order.
    names: Vec<(String, usize)>,
    /// `groupwidths`: one entry per group, including group 0; `None` while open.
    widths: Vec<Option<Width>>,
    lookbehind: Option<usize>,
    /// The groups conditionals refer to by number (`grouprefpos`'s keys).
    conditions: Vec<usize>,
}

impl State {
    fn groups(&self) -> usize {
        self.widths.len()
    }

    fn open(&mut self, name: Option<String>) -> Option<usize> {
        let group = self.groups();
        self.widths.push(None);
        if self.groups() > MAXGROUPS {
            return None;
        }
        if let Some(name) = name {
            if self.group(&name).is_some() {
                return None;
            }
            self.names.push((name, group));
        }
        Some(group)
    }

    fn close(&mut self, group: usize, body: &Sub) {
        let width = body.width(self);
        self.widths[group] = Some(width);
    }

    fn group(&self, name: &str) -> Option<usize> {
        self.names
            .iter()
            .find(|(known, _)| known == name)
            .map(|&(_, group)| group)
    }

    fn closed(&self, group: usize) -> bool {
        self.widths.get(group).is_some_and(Option::is_some)
    }

    /// `checklookbehindgroup`: `None` where it raises.
    fn lookbehind_ok(&self, group: usize) -> Option<()> {
        match self.lookbehind {
            Some(first) if !self.closed(group) || group >= first => None,
            _ => Some(()),
        }
    }
}

/// One token of the `Tokenizer`: a code point, or a backslash and the code point after it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tok {
    Char(u32),
    Escape(u32),
}

/// The parser's `Tokenizer` over the pattern's code points (bytes decoded as Latin-1).
struct Source<'a> {
    chars: &'a [u32],
    text: bool,
    index: usize,
    next: Option<Tok>,
}

impl<'a> Source<'a> {
    fn new(chars: &'a [u32], text: bool) -> Option<Self> {
        let mut source = Self {
            chars,
            text,
            index: 0,
            next: None,
        };
        source.advance()?;
        Some(source)
    }

    /// `__next`; `None` for a backslash ending the pattern.
    fn advance(&mut self) -> Option<()> {
        let Some(&char) = self.chars.get(self.index) else {
            self.next = None;
            return Some(());
        };
        if char == u32::from(b'\\') {
            let &escaped = self.chars.get(self.index + 1)?;
            self.index += 2;
            self.next = Some(Tok::Escape(escaped));
        } else {
            self.index += 1;
            self.next = Some(Tok::Char(char));
        }
        Some(())
    }

    fn eat(&mut self, char: u8) -> Option<bool> {
        if self.next == Some(Tok::Char(u32::from(char))) {
            self.advance()?;
            Some(true)
        } else {
            Some(false)
        }
    }

    fn get(&mut self) -> Option<Option<Tok>> {
        let this = self.next;
        self.advance()?;
        Some(this)
    }

    /// The code point of the next token if it is a plain character.
    fn peek_char(&self) -> Option<u32> {
        match self.next {
            Some(Tok::Char(char)) => Some(char),
            _ => None,
        }
    }

    /// `getwhile(n, charset)`.
    fn get_while(&mut self, n: usize, accept: impl Fn(u32) -> bool) -> Option<Vec<u32>> {
        let mut result = Vec::new();
        for _ in 0..n {
            match self.peek_char() {
                Some(char) if accept(char) => {
                    result.push(char);
                    self.advance()?;
                }
                _ => break,
            }
        }
        Some(result)
    }

    /// `getuntil(terminator, name)` for a group name, which is an ASCII identifier or
    /// a decimal number: `None` for anything else.
    fn get_until(&mut self, terminator: u8) -> Option<String> {
        let mut result = String::new();
        loop {
            let token = self.get()?;
            match token {
                Some(Tok::Char(char)) if char == u32::from(terminator) => {
                    return (!result.is_empty()).then_some(result);
                }
                Some(Tok::Char(char)) if char < 128 => result.push(char as u8 as char),
                // Unterminated, an escape, or a name only `str.isidentifier` could judge.
                _ => return None,
            }
        }
    }

    /// `tell()`.
    const fn tell(&self) -> usize {
        self.index
            - match self.next {
                None => 0,
                Some(Tok::Char(_)) => 1,
                Some(Tok::Escape(_)) => 2,
            }
    }

    fn seek(&mut self, index: usize) -> Option<()> {
        self.index = index;
        self.advance()
    }
}

/// `checkgroupname`, limited to ASCII identifiers.
fn identifier(name: &str) -> Option<()> {
    let mut bytes = name.bytes();
    let first = bytes.next()?;
    (first == b'_' || first.is_ascii_alphabetic())
        .then_some(())
        .filter(|_| bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric()))
}

fn hex_value(digits: &[u32]) -> u32 {
    digits.iter().fold(0, |value, &digit| {
        value * 16 + char::from_u32(digit).and_then(|c| c.to_digit(16)).expect("hex digit")
    })
}

fn octal_value(digits: &[u32]) -> u32 {
    digits
        .iter()
        .fold(0, |value, &digit| value * 8 + (digit - u32::from(b'0')))
}

const fn is_octal(char: u32) -> bool {
    char >= b'0' as u32 && char <= b'7' as u32
}

const fn is_digit(char: u32) -> bool {
    char >= b'0' as u32 && char <= b'9' as u32
}

fn is_hex(char: u32) -> bool {
    char::from_u32(char).is_some_and(|c| c.is_ascii_hexdigit())
}

const fn is_ascii_letter(char: u32) -> bool {
    char < 128 && (char as u8).is_ascii_alphabetic()
}

/// `ESCAPES`.
const fn simple_escape(char: u32) -> Option<u32> {
    if char > 127 {
        return None;
    }
    Some(match char as u8 {
        b'a' => 7,
        b'b' => 8,
        b'f' => 12,
        b'n' => 10,
        b'r' => 13,
        b't' => 9,
        b'v' => 11,
        b'\\' => 92,
        _ => return None,
    })
}

/// The `IN` entries of `CATEGORIES`.
const fn category_escape(char: u32) -> Option<u32> {
    if char > 127 {
        return None;
    }
    Some(match char as u8 {
        b'd' => CATEGORY_DIGIT,
        b'D' => CATEGORY_NOT_DIGIT,
        b's' => CATEGORY_SPACE,
        b'S' => CATEGORY_NOT_SPACE,
        b'w' => CATEGORY_WORD,
        b'W' => CATEGORY_NOT_WORD,
        _ => return None,
    })
}

/// The `AT` entries of `CATEGORIES`.
const fn position_escape(char: u32) -> Option<u32> {
    if char > 127 {
        return None;
    }
    Some(match char as u8 {
        b'A' => AT_BEGINNING_STRING,
        b'b' => AT_BOUNDARY,
        b'B' => AT_NON_BOUNDARY,
        b'z' | b'Z' => AT_END_STRING,
        _ => return None,
    })
}

/// The `\x`, `\u` and `\U` escapes both escape parsers share.
fn hex_escape(source: &mut Source<'_>, char: u32) -> Option<Option<u32>> {
    let digits = match char {
        0x78 => 2,                    // x
        0x75 if source.text => 4,     // u
        0x55 if source.text => 8,     // U
        _ => return Some(None),
    };
    let value = source.get_while(digits, is_hex)?;
    if value.len() != digits {
        return None;
    }
    let value = hex_value(&value);
    // `chr(c)` rejects what is not a code point.
    (value <= 0x10_ffff).then_some(Some(value))
}

/// A `_class_escape` result: a literal, or a category (`(IN, [(CATEGORY, c)])`).
enum ClassItem {
    Literal(u32),
    Category(u32),
}

/// `_class_escape`.
fn class_escape(source: &mut Source<'_>, char: u32) -> Option<ClassItem> {
    if let Some(value) = simple_escape(char) {
        return Some(ClassItem::Literal(value));
    }
    if let Some(category) = category_escape(char) {
        return Some(ClassItem::Category(category));
    }
    if let Some(value) = hex_escape(source, char)? {
        return Some(ClassItem::Literal(value));
    }
    if char == u32::from(b'N') && source.text {
        return None;
    }
    if is_octal(char) {
        let mut digits = vec![char];
        digits.extend(source.get_while(2, is_octal)?);
        let value = octal_value(&digits);
        return (value <= 0o377).then_some(ClassItem::Literal(value));
    }
    if is_digit(char) || is_ascii_letter(char) {
        return None;
    }
    Some(ClassItem::Literal(char))
}

/// `_escape`.
fn escape(source: &mut Source<'_>, state: &State, char: u32) -> Option<Op> {
    if let Some(position) = position_escape(char) {
        return Some(Op::At(position));
    }
    if let Some(category) = category_escape(char) {
        return Some(Op::In(vec![Member::Category(category)]));
    }
    if let Some(value) = simple_escape(char) {
        return Some(Op::Literal(value));
    }
    if let Some(value) = hex_escape(source, char)? {
        return Some(Op::Literal(value));
    }
    if char == u32::from(b'N') && source.text {
        return None;
    }
    if char == u32::from(b'0') {
        let mut digits = vec![char];
        digits.extend(source.get_while(2, is_octal)?);
        return Some(Op::Literal(octal_value(&digits)));
    }
    if is_digit(char) {
        let mut digits = vec![char];
        if let Some(second) = source.peek_char().filter(|&c| is_digit(c)) {
            source.advance()?;
            digits.push(second);
            if let Some(third) = source.peek_char().filter(|&c| is_octal(c))
                && is_octal(char)
                && is_octal(second)
            {
                source.advance()?;
                digits.push(third);
                let value = octal_value(&digits);
                return (value <= 0o377).then_some(Op::Literal(value));
            }
        }
        let group = digits
            .iter()
            .fold(0, |value, &digit| value * 10 + (digit - u32::from(b'0')) as usize);
        if group < state.groups() && state.closed(group) {
            state.lookbehind_ok(group)?;
            return Some(Op::GroupRef(group));
        }
        return None;
    }
    if is_ascii_letter(char) {
        return None;
    }
    Some(Op::Literal(char))
}

/// `_uniq`: the members in order, without repeats.
fn unique(members: Vec<Member>) -> Vec<Member> {
    let mut seen: Vec<Member> = Vec::with_capacity(members.len());
    for member in members {
        if !seen.contains(&member) {
            seen.push(member);
        }
    }
    seen
}

/// `_parse_sub`: an alternation.
fn parse_sub(
    source: &mut Source<'_>,
    state: &mut State,
    mut verbose: bool,
    nested: usize,
) -> Option<Sub> {
    let mut items: Vec<Sub> = Vec::new();
    loop {
        let first = nested == 0 && items.is_empty();
        items.push(parse(source, state, verbose, nested + 1, first)?);
        if !source.eat(b'|')? {
            break;
        }
        if nested == 0 {
            verbose = state.flags & FLAG_VERBOSE != 0;
        }
    }
    if items.len() == 1 {
        return items.pop();
    }
    let mut subpattern = Vec::new();
    // Move a prefix all alternatives share out of the branch.
    loop {
        let Some(prefix) = items[0].items.first() else {
            break;
        };
        if !items[1..]
            .iter()
            .all(|item| item.items.first().is_some_and(|op| op.same(prefix)))
        {
            break;
        }
        let shared = items[0].items.remove(0);
        for item in &mut items[1..] {
            drop(item.items.remove(0));
        }
        subpattern.push(shared);
    }
    // Alternatives of single literals and non-negated sets become one set.
    let mut set = Vec::new();
    let mut all_sets = true;
    for item in &items {
        match item.items.as_slice() {
            [Op::Literal(char)] => set.push(Member::Literal(*char)),
            [Op::In(members)] if members.first() != Some(&Member::Negate) => {
                set.extend(members.iter().cloned());
            }
            _ => {
                all_sets = false;
                break;
            }
        }
    }
    if all_sets {
        subpattern.push(Op::In(unique(set)));
    } else {
        subpattern.push(Op::Branch(items));
    }
    Some(Sub::new(subpattern))
}

const fn is_whitespace(char: u32) -> bool {
    matches!(char, 0x20 | 0x09 | 0x0a | 0x0d | 0x0b | 0x0c)
}

/// `_parse`: a sequence.
fn parse(
    source: &mut Source<'_>,
    state: &mut State,
    mut verbose: bool,
    nested: usize,
    first: bool,
) -> Option<Sub> {
    // Each group adds two levels (`_parse_sub` and `_parse`), each conditional one.
    if nested > 2 * MAX_DEPTH + 1 {
        return None;
    }
    let mut subpattern: Vec<Op> = Vec::new();
    loop {
        let Some(this) = source.next else {
            break;
        };
        if matches!(this, Tok::Char(0x7c | 0x29)) {
            break; // `|` or `)`
        }
        source.advance()?;
        if verbose {
            if let Tok::Char(char) = this {
                if is_whitespace(char) {
                    continue;
                }
                if char == u32::from(b'#') {
                    loop {
                        match source.get()? {
                            None | Some(Tok::Char(0x0a)) => break,
                            _ => {}
                        }
                    }
                    continue;
                }
            }
        }
        let char = match this {
            Tok::Escape(char) => {
                subpattern.push(escape(source, state, char)?);
                continue;
            }
            Tok::Char(char) => char,
        };
        match char {
            0x5b => subpattern.push(parse_set(source)?), // [
            0x3f | 0x2a | 0x2b | 0x7b => {
                // ? * + {
                let here = source.tell();
                let (min, max) = match char {
                    0x3f => (0, 1),
                    0x2a => (0, MAXREPEAT),
                    0x2b => (1, MAXREPEAT),
                    _ => {
                        if source.next == Some(Tok::Char(u32::from(b'}'))) {
                            subpattern.push(Op::Literal(char));
                            continue;
                        }
                        let lo = source.get_while(usize::MAX, is_digit)?;
                        let hi = if source.eat(b',')? {
                            source.get_while(usize::MAX, is_digit)?
                        } else {
                            lo.clone()
                        };
                        if !source.eat(b'}')? {
                            subpattern.push(Op::Literal(char));
                            source.seek(here)?;
                            continue;
                        }
                        let count = |digits: &[u32]| -> Option<u32> {
                            let mut value: u64 = 0;
                            for &digit in digits {
                                value = value * 10 + u64::from(digit - u32::from(b'0'));
                                if value >= u64::from(MAXREPEAT) {
                                    return None; // OverflowError
                                }
                            }
                            Some(value as u32)
                        };
                        let min = if lo.is_empty() { 0 } else { count(&lo)? };
                        let max = if hi.is_empty() { MAXREPEAT } else { count(&hi)? };
                        if !hi.is_empty() && max < min {
                            return None;
                        }
                        (min, max)
                    }
                };
                let item = subpattern.pop()?;
                if matches!(item, Op::At(_)) || item.is_repeat() {
                    return None;
                }
                let body = match item {
                    Op::Group {
                        group: None,
                        add: 0,
                        del: 0,
                        body,
                    } => body,
                    item => Sub::new(vec![item]),
                };
                let kind = if source.eat(b'?')? {
                    Repeat::Lazy
                } else if source.eat(b'+')? {
                    Repeat::Possessive
                } else {
                    Repeat::Greedy
                };
                subpattern.push(Op::Repeat {
                    kind,
                    min,
                    max,
                    body,
                });
            }
            0x2e => subpattern.push(Op::Any), // .
            0x28 => {
                // (
                let first = first && subpattern.is_empty();
                match parse_group(source, state, &mut verbose, nested, first)? {
                    Some(op) => subpattern.push(op),
                    None => continue,
                }
            }
            0x5e => subpattern.push(Op::At(AT_BEGINNING)), // ^
            0x24 => subpattern.push(Op::At(AT_END)),       // $
            _ => subpattern.push(Op::Literal(char)),
        }
    }
    // Unpack non-capturing groups without flags.
    let mut items = Vec::with_capacity(subpattern.len());
    for op in subpattern {
        match op {
            Op::Group {
                group: None,
                add: 0,
                del: 0,
                body,
            } => items.extend(body.items),
            op => items.push(op),
        }
    }
    Some(Sub::new(items))
}

/// A character set after its `[`.
fn parse_set(source: &mut Source<'_>) -> Option<Op> {
    if source.next == Some(Tok::Char(u32::from(b'['))) {
        return None; // FutureWarning: possible nested set
    }
    let negate = source.eat(b'^')?;
    let mut set: Vec<Member> = Vec::new();
    loop {
        let this = source.get()??;
        let item = match this {
            Tok::Char(0x5d) if !set.is_empty() => break, // ]
            Tok::Escape(char) => class_escape(source, char)?,
            Tok::Char(char) => {
                if !set.is_empty()
                    && matches!(char, 0x2d | 0x26 | 0x7e | 0x7c)
                    && source.next == Some(Tok::Char(char))
                {
                    return None; // FutureWarning: possible set operation
                }
                ClassItem::Literal(char)
            }
        };
        if source.eat(b'-')? {
            let that = source.get()??;
            let hi = match that {
                Tok::Char(0x5d) => {
                    set.push(match item {
                        ClassItem::Literal(char) => Member::Literal(char),
                        ClassItem::Category(category) => Member::Category(category),
                    });
                    set.push(Member::Literal(u32::from(b'-')));
                    break;
                }
                Tok::Char(0x2d) => return None, // FutureWarning: possible set difference
                Tok::Escape(char) => class_escape(source, char)?,
                Tok::Char(char) => ClassItem::Literal(char),
            };
            let (ClassItem::Literal(lo), ClassItem::Literal(hi)) = (item, hi) else {
                return None;
            };
            if hi < lo {
                return None;
            }
            set.push(Member::Range(lo, hi));
        } else {
            set.push(match item {
                ClassItem::Literal(char) => Member::Literal(char),
                ClassItem::Category(category) => Member::Category(category),
            });
        }
    }
    let mut set = unique(set);
    if let [Member::Literal(char)] = set.as_slice() {
        return Some(if negate {
            Op::NotLiteral(*char)
        } else {
            Op::Literal(*char)
        });
    }
    if negate {
        set.insert(0, Member::Negate);
    }
    Some(Op::In(set))
}

/// A group after its `(`: the item it adds, or `None` inside for a comment or global flags.
fn parse_group(
    source: &mut Source<'_>,
    state: &mut State,
    verbose: &mut bool,
    nested: usize,
    first: bool,
) -> Option<Option<Op>> {
    let mut capture = true;
    let mut atomic = false;
    let mut name = None;
    let mut add = 0;
    let mut del = 0;
    if source.eat(b'?')? {
        let Tok::Char(char) = source.get()?? else {
            return None;
        };
        match char {
            0x50 => {
                // P
                if source.eat(b'<')? {
                    let found = source.get_until(b'>')?;
                    identifier(&found)?;
                    name = Some(found);
                } else if source.eat(b'=')? {
                    let found = source.get_until(b')')?;
                    identifier(&found)?;
                    let group = state.group(&found)?;
                    if !state.closed(group) {
                        return None;
                    }
                    state.lookbehind_ok(group)?;
                    return Some(Some(Op::GroupRef(group)));
                } else {
                    return None;
                }
            }
            0x3a => capture = false, // :
            0x23 => {
                // # comment
                loop {
                    source.next?;
                    if source.get()? == Some(Tok::Char(u32::from(b')'))) {
                        break;
                    }
                }
                return Some(None);
            }
            0x3d | 0x21 | 0x3c => {
                // = ! <
                let mut char = char;
                let mut behind = false;
                let mut outer = None;
                if char == 0x3c {
                    let Tok::Char(next) = source.get()?? else {
                        return None;
                    };
                    if next != 0x3d && next != 0x21 {
                        return None;
                    }
                    char = next;
                    behind = true;
                    outer = Some(state.lookbehind);
                    if state.lookbehind.is_none() {
                        state.lookbehind = Some(state.groups());
                    }
                }
                let body = parse_sub(source, state, *verbose, nested + 1)?;
                if outer == Some(None) {
                    state.lookbehind = None;
                }
                if !source.eat(b')')? {
                    return None;
                }
                return Some(Some(if char == 0x3d {
                    Op::Assert {
                        negative: false,
                        behind,
                        body,
                    }
                } else if !body.items.is_empty() {
                    Op::Assert {
                        negative: true,
                        behind,
                        body,
                    }
                } else {
                    Op::Failure
                }));
            }
            0x28 => {
                // ( conditional
                let condition = source.get_until(b')')?;
                let group = if condition.bytes().all(|byte| byte.is_ascii_digit()) {
                    let mut group: usize = 0;
                    for byte in condition.bytes() {
                        group = group * 10 + usize::from(byte - b'0');
                        if group >= MAXGROUPS {
                            return None;
                        }
                    }
                    if group == 0 {
                        return None;
                    }
                    if !state.conditions.contains(&group) {
                        state.conditions.push(group);
                    }
                    group
                } else {
                    identifier(&condition)?;
                    state.group(&condition)?
                };
                state.lookbehind_ok(group)?;
                let yes = parse(source, state, *verbose, nested + 1, false)?;
                let no = if source.eat(b'|')? {
                    let no = parse(source, state, *verbose, nested + 1, false)?;
                    if source.next == Some(Tok::Char(u32::from(b'|'))) {
                        return None;
                    }
                    Some(no)
                } else {
                    None
                };
                if !source.eat(b')')? {
                    return None;
                }
                return Some(Some(Op::GroupRefExists { group, yes, no }));
            }
            0x3e => {
                // > atomic
                capture = false;
                atomic = true;
            }
            _ if flag(char).is_some() || char == 0x2d => {
                match parse_flags(source, state, char)? {
                    None => {
                        if !first {
                            return None;
                        }
                        *verbose = state.flags & FLAG_VERBOSE != 0;
                        return Some(None);
                    }
                    Some((added, deleted)) => {
                        add = added;
                        del = deleted;
                        capture = false;
                    }
                }
            }
            _ => return None,
        }
    }
    let group = if capture {
        Some(state.open(name)?)
    } else {
        None
    };
    let sub_verbose = (*verbose || add & FLAG_VERBOSE != 0) && del & FLAG_VERBOSE == 0;
    let body = parse_sub(source, state, sub_verbose, nested + 1)?;
    if !source.eat(b')')? {
        return None;
    }
    if let Some(group) = group {
        state.close(group, &body);
    }
    Some(Some(if atomic {
        Op::Atomic(body)
    } else {
        Op::Group {
            group,
            add,
            del,
            body,
        }
    }))
}

/// `FLAGS`.
const fn flag(char: u32) -> Option<u32> {
    if char > 127 {
        return None;
    }
    Some(match char as u8 {
        b'i' => FLAG_IGNORECASE,
        b'L' => FLAG_LOCALE,
        b'm' => FLAG_MULTILINE,
        b's' => FLAG_DOTALL,
        b'x' => FLAG_VERBOSE,
        b'a' => FLAG_ASCII,
        b'u' => FLAG_UNICODE,
        _ => return None,
    })
}

/// `_parse_flags`: `None` inside for global flags (added to `state`), else the scoped
/// `(add, del)` pair.
fn parse_flags(
    source: &mut Source<'_>,
    state: &mut State,
    mut char: u32,
) -> Option<Option<(u32, u32)>> {
    let mut add = 0;
    let mut del = 0;
    if char != 0x2d {
        loop {
            let value = flag(char)?;
            let wrong_type = if source.text { b'L' } else { b'u' };
            if char == u32::from(wrong_type) {
                return None;
            }
            add |= value;
            if value & TYPE_FLAGS != 0 && add & TYPE_FLAGS != value {
                return None;
            }
            let Tok::Char(next) = source.get()?? else {
                return None;
            };
            char = next;
            if matches!(char, 0x29 | 0x2d | 0x3a) {
                break;
            }
            flag(char)?;
        }
    }
    if char == 0x29 {
        state.flags |= add;
        return Some(None);
    }
    if char == 0x2d {
        let Tok::Char(next) = source.get()?? else {
            return None;
        };
        char = next;
        flag(char)?;
        loop {
            let value = flag(char)?;
            if value & TYPE_FLAGS != 0 {
                return None;
            }
            del |= value;
            let Tok::Char(next) = source.get()?? else {
                return None;
            };
            char = next;
            if char == 0x3a {
                break;
            }
            flag(char)?;
        }
    }
    if add & del != 0 {
        return None;
    }
    Some(Some((add, del)))
}

/// `fix_flags`.
const fn fix_flags(text: bool, mut flags: u32) -> Option<u32> {
    if text {
        if flags & FLAG_LOCALE != 0 {
            return None;
        }
        if flags & FLAG_ASCII == 0 {
            flags |= FLAG_UNICODE;
        } else if flags & FLAG_UNICODE != 0 {
            return None;
        }
    } else if flags & FLAG_UNICODE != 0 || (flags & FLAG_LOCALE != 0 && flags & FLAG_ASCII != 0) {
        return None;
    }
    Some(flags)
}

/// `_combine_flags`.
const fn combine_flags(mut flags: u32, add: u32, del: u32) -> u32 {
    if add & TYPE_FLAGS != 0 {
        flags &= !TYPE_FLAGS;
    }
    (flags | add) & !del
}

/// What `_compiler.compile` hands `_sre.compile` for a pattern string.
pub(super) struct Compiled {
    /// The SRE words.
    pub code: Vec<u32>,
    /// The flags, with those the pattern sets inline and the implied `UNICODE`.
    pub flags: u32,
    /// Capturing groups, not counting the whole match.
    pub groups: usize,
    /// `groupindex`, in definition order.
    pub names: Vec<(String, usize)>,
}

/// Compiles a pattern given as code points (bytes as Latin-1, with `text` false) with
/// `flags`, as `re._compiler.compile` would; `None` where that would raise or warn, or
/// for a pattern this compiler leaves to it (see the module documentation).
pub(super) fn compile(pattern: &[u32], text: bool, flags: u32) -> Option<Compiled> {
    if flags & FLAG_DEBUG != 0 {
        return None;
    }
    let mut source = Source::new(pattern, text)?;
    let mut state = State {
        flags,
        names: Vec::new(),
        widths: vec![None],
        lookbehind: None,
        conditions: Vec::new(),
    };
    let parsed = parse_sub(&mut source, &mut state, flags & FLAG_VERBOSE != 0, 0)?;
    state.flags = fix_flags(text, state.flags)?;
    if source.next.is_some() {
        return None; // unbalanced parenthesis
    }
    if state.conditions.iter().any(|&group| group >= state.groups()) {
        return None;
    }
    let flags = state.flags | flags;
    let mut code = Vec::new();
    compile_info(&mut code, &parsed, flags, &state);
    compile_items(&mut code, &parsed.items, flags, &state)?;
    code.push(SUCCESS);
    Some(Compiled {
        code,
        flags,
        groups: state.groups() - 1,
        names: state.names,
    })
}

/// Emits a placeholder for a skip and returns its index.
fn skip(code: &mut Vec<u32>) -> usize {
    code.push(0);
    code.len() - 1
}

/// Sets the skip at `at` to reach the end of `code`.
fn patch(code: &mut [u32], at: usize) {
    code[at] = (code.len() - at) as u32;
}

/// `_simple`.
fn simple(body: &Sub) -> bool {
    match body.items.as_slice() {
        [Op::Group {
            group: None, body, ..
        }] => simple(body),
        [Op::Literal(_) | Op::NotLiteral(_) | Op::Any | Op::In(_)] => true,
        _ => false,
    }
}

/// `CH_LOCALE` or `CH_UNICODE` for `flags`.
const fn category_code(flags: u32, category: u32) -> u32 {
    if flags & FLAG_LOCALE != 0 {
        match category {
            CATEGORY_WORD => CATEGORY_LOC_WORD,
            CATEGORY_NOT_WORD => CATEGORY_LOC_NOT_WORD,
            other => other,
        }
    } else if flags & FLAG_UNICODE != 0 {
        category + CATEGORY_UNI_OFFSET
    } else {
        category
    }
}

/// `_compile`.
fn compile_items(code: &mut Vec<u32>, items: &[Op], flags: u32, state: &State) -> Option<()> {
    let fold = Fold::compiling(flags);
    for op in items {
        match op {
            &Op::Literal(char) | &Op::NotLiteral(char) => {
                let negated = matches!(op, Op::NotLiteral(_));
                let plain = if negated { NOT_LITERAL } else { LITERAL };
                if flags & FLAG_IGNORECASE == 0 {
                    code.extend([plain, char]);
                } else if flags & FLAG_LOCALE != 0 {
                    let op = if negated {
                        NOT_LITERAL_LOC_IGNORE
                    } else {
                        LITERAL_LOC_IGNORE
                    };
                    code.extend([op, char]);
                } else {
                    let fold = fold.expect("ignore case without locale");
                    if !fold.iscased(char) {
                        code.extend([plain, char]);
                    } else {
                        let lower = fold.lower(char);
                        match (fold, fold.fixes(lower)) {
                            (Fold::Ascii, _) => {
                                let op = if negated {
                                    NOT_LITERAL_IGNORE
                                } else {
                                    LITERAL_IGNORE
                                };
                                code.extend([op, lower]);
                            }
                            (Fold::Unicode, None) => {
                                let op = if negated {
                                    NOT_LITERAL_UNI_IGNORE
                                } else {
                                    LITERAL_UNI_IGNORE
                                };
                                code.extend([op, lower]);
                            }
                            (Fold::Unicode, Some(extra)) => {
                                code.push(IN_UNI_IGNORE);
                                let at = skip(code);
                                if negated {
                                    code.push(NEGATE);
                                }
                                for &other in core::iter::once(&lower).chain(extra) {
                                    code.extend([LITERAL, other]);
                                }
                                code.push(FAILURE);
                                patch(code, at);
                            }
                        }
                    }
                }
            }
            Op::In(members) => {
                let (charset, hascased) = optimize_charset(members, fold);
                if charset.is_empty() {
                    code.push(FAILURE);
                } else if charset == [Member::Negate] {
                    code.push(ANY_ALL);
                } else {
                    code.push(if flags & FLAG_IGNORECASE != 0 && flags & FLAG_LOCALE != 0 {
                        IN_LOC_IGNORE
                    } else if !hascased {
                        IN
                    } else if fold == Some(Fold::Unicode) {
                        IN_UNI_IGNORE
                    } else {
                        IN_IGNORE
                    });
                    let at = skip(code);
                    compile_charset(code, &charset, flags);
                    patch(code, at);
                }
            }
            Op::Any => code.push(if flags & FLAG_DOTALL != 0 { ANY_ALL } else { ANY }),
            Op::Repeat {
                kind,
                min,
                max,
                body,
            } => {
                let (repeat, until, one) = match kind {
                    Repeat::Lazy => (REPEAT, MIN_UNTIL, MIN_REPEAT_ONE),
                    Repeat::Greedy => (REPEAT, MAX_UNTIL, REPEAT_ONE),
                    Repeat::Possessive => (POSSESSIVE_REPEAT, SUCCESS, POSSESSIVE_REPEAT_ONE),
                };
                if simple(body) {
                    code.push(one);
                    let at = skip(code);
                    code.extend([*min, *max]);
                    compile_items(code, &body.items, flags, state)?;
                    code.push(SUCCESS);
                    patch(code, at);
                } else {
                    code.push(repeat);
                    let at = skip(code);
                    code.extend([*min, *max]);
                    compile_items(code, &body.items, flags, state)?;
                    patch(code, at);
                    code.push(until);
                }
            }
            Op::Group {
                group,
                add,
                del,
                body,
            } => {
                if let Some(group) = group {
                    code.extend([MARK, ((group - 1) * 2) as u32]);
                }
                compile_items(code, &body.items, combine_flags(flags, *add, *del), state)?;
                if let Some(group) = group {
                    code.extend([MARK, ((group - 1) * 2 + 1) as u32]);
                }
            }
            Op::Atomic(body) => {
                code.push(ATOMIC_GROUP);
                let at = skip(code);
                compile_items(code, &body.items, flags, state)?;
                code.push(SUCCESS);
                patch(code, at);
            }
            Op::Failure => code.push(FAILURE),
            Op::Assert {
                negative,
                behind,
                body,
            } => {
                code.push(if *negative { ASSERT_NOT } else { ASSERT });
                let at = skip(code);
                if *behind {
                    let (lo, hi) = body.width(state);
                    if lo > MAXCODE || lo != hi {
                        return None;
                    }
                    code.push(lo as u32);
                } else {
                    code.push(0);
                }
                compile_items(code, &body.items, flags, state)?;
                code.push(SUCCESS);
                patch(code, at);
            }
            &Op::At(mut position) => {
                if flags & FLAG_MULTILINE != 0 {
                    position = match position {
                        AT_BEGINNING => AT_BEGINNING_LINE,
                        AT_END => AT_END_LINE,
                        other => other,
                    };
                }
                if flags & FLAG_LOCALE != 0 {
                    position = match position {
                        AT_BOUNDARY => AT_LOC_BOUNDARY,
                        AT_NON_BOUNDARY => AT_LOC_NON_BOUNDARY,
                        other => other,
                    };
                } else if flags & FLAG_UNICODE != 0 {
                    position = match position {
                        AT_BOUNDARY => AT_UNI_BOUNDARY,
                        AT_NON_BOUNDARY => AT_UNI_NON_BOUNDARY,
                        other => other,
                    };
                }
                code.extend([AT, position]);
            }
            Op::Branch(items) => {
                code.push(BRANCH);
                let mut tails = Vec::with_capacity(items.len());
                for item in items {
                    let at = skip(code);
                    compile_items(code, &item.items, flags, state)?;
                    code.push(JUMP);
                    tails.push(skip(code));
                    patch(code, at);
                }
                code.push(FAILURE);
                for tail in tails {
                    patch(code, tail);
                }
            }
            &Op::GroupRef(group) => {
                code.push(if flags & FLAG_IGNORECASE == 0 {
                    GROUPREF
                } else if flags & FLAG_LOCALE != 0 {
                    GROUPREF_LOC_IGNORE
                } else if fold == Some(Fold::Unicode) {
                    GROUPREF_UNI_IGNORE
                } else {
                    GROUPREF_IGNORE
                });
                code.push((group - 1) as u32);
            }
            Op::GroupRefExists { group, yes, no } => {
                code.extend([GROUPREF_EXISTS, (*group - 1) as u32]);
                let yes_skip = skip(code);
                compile_items(code, &yes.items, flags, state)?;
                // `if av[2]:` is false for an empty alternative too.
                match no.as_ref().filter(|no| !no.items.is_empty()) {
                    Some(no) => {
                        code.push(JUMP);
                        let no_skip = skip(code);
                        code[yes_skip] = (code.len() - yes_skip + 1) as u32;
                        compile_items(code, &no.items, flags, state)?;
                        patch(code, no_skip);
                    }
                    None => code[yes_skip] = (code.len() - yes_skip + 1) as u32,
                }
            }
        }
    }
    Some(())
}

/// `_compile_charset`.
fn compile_charset(code: &mut Vec<u32>, charset: &[Member], flags: u32) {
    for member in charset {
        match member {
            Member::Negate => code.push(NEGATE),
            &Member::Literal(char) => code.extend([LITERAL, char]),
            &Member::Range(lo, hi) => code.extend([RANGE, lo, hi]),
            &Member::RangeUniIgnore(lo, hi) => code.extend([RANGE_UNI_IGNORE, lo, hi]),
            Member::Charset(words) => {
                code.push(CHARSET);
                code.extend_from_slice(words);
            }
            Member::BigCharset(words) => {
                code.push(BIGCHARSET);
                code.extend_from_slice(words);
            }
            &Member::Category(category) => code.extend([CATEGORY, category_code(flags, category)]),
        }
    }
    code.push(FAILURE);
}

/// `charmap[index] = 1`, or `Err` where Python's `bytearray` raises `IndexError`.
fn mark(charmap: &mut [u8], index: u32) -> Result<(), ()> {
    *charmap.get_mut(index as usize).ok_or(())? = 1;
    Ok(())
}

/// `_optimize_charset(charset, iscased, fixup, fixes)`, with `fold` standing for the three
/// helpers (all absent when `None`).
fn optimize_charset(charset: &[Member], fold: Option<Fold>) -> (Vec<Member>, bool) {
    let mut out = Vec::new();
    let mut tail = Vec::new();
    let mut charmap = vec![0u8; 256];
    let mut hascased = false;
    for member in charset {
        match *member {
            Member::Literal(original) => {
                let mut char = original;
                loop {
                    let attempt = (|| {
                        if let Some(fold) = fold {
                            char = fold.lower(char);
                            mark(&mut charmap, char)?;
                            for &other in fold.fixes(char).unwrap_or_default() {
                                mark(&mut charmap, other)?;
                            }
                            if !hascased && fold.iscased(char) {
                                hascased = true;
                            }
                        } else {
                            mark(&mut charmap, char)?;
                        }
                        Ok::<(), ()>(())
                    })();
                    if attempt.is_ok() {
                        break;
                    }
                    if charmap.len() == 256 {
                        charmap.resize(0x1_0000, 0);
                        continue;
                    }
                    if let Some(fold) = fold
                        && !hascased
                        && fold.iscased(char)
                    {
                        hascased = true;
                    }
                    tail.push(Member::Literal(char));
                    break;
                }
            }
            Member::Range(lo, hi) => loop {
                let attempt = (|| {
                    if let Some(fold) = fold {
                        for char in lo..=hi {
                            let char = fold.lower(char);
                            mark(&mut charmap, char)?;
                            for &other in fold.fixes(char).unwrap_or_default() {
                                mark(&mut charmap, other)?;
                            }
                        }
                        if !hascased {
                            hascased = (lo..=hi).any(|char| fold.iscased(char));
                        }
                    } else {
                        let end = (hi as usize).min(charmap.len() - 1);
                        if lo as usize <= end {
                            charmap[lo as usize..=end].fill(1);
                        }
                        if hi as usize >= charmap.len() {
                            return Err(());
                        }
                    }
                    Ok::<(), ()>(())
                })();
                if attempt.is_ok() {
                    break;
                }
                if charmap.len() == 256 {
                    charmap.resize(0x1_0000, 0);
                    continue;
                }
                // A range reaching beyond the BMP: its BMP part is in the map already.
                tail.push(match fold {
                    Some(fold) => {
                        hascased = true;
                        if fold == Fold::Unicode {
                            Member::RangeUniIgnore(lo, hi)
                        } else {
                            Member::Range(lo, hi)
                        }
                    }
                    None => Member::Range(lo, hi),
                });
                break;
            },
            Member::Negate => out.push(Member::Negate),
            Member::Category(category)
                if !tail.is_empty() && tail.contains(&Member::Category(category ^ 1)) =>
            {
                // `[\s\S]` and the like.
                let all = if out.is_empty() {
                    vec![Member::Negate]
                } else {
                    Vec::new()
                };
                return (all, false);
            }
            ref other => tail.push(other.clone()),
        }
    }
    // Compress the map into at most two runs.
    let mut runs = Some(Vec::new());
    let mut q = 0;
    while let Some(p) = charmap[q..].iter().position(|&byte| byte == 1).map(|at| q + at) {
        let found = runs.as_mut().expect("still collecting runs");
        if found.len() >= 2 {
            runs = None;
            break;
        }
        match charmap[p..].iter().position(|&byte| byte == 0) {
            None => {
                found.push((p, charmap.len()));
                break;
            }
            Some(at) => {
                q = p + at;
                found.push((p, q));
            }
        }
    }
    if let Some(runs) = runs {
        for (p, q) in runs {
            out.push(if q - p == 1 {
                Member::Literal(p as u32)
            } else {
                Member::Range(p as u32, (q - 1) as u32)
            });
        }
        out.extend(tail);
        if hascased || out.len() < charset.len() {
            return (out, hascased);
        }
        return (charset.to_vec(), hascased);
    }
    if charmap.len() == 256 {
        out.push(Member::Charset(bitmap(&charmap)));
        out.extend(tail);
        return (out, hascased);
    }
    // A big charset: 256-code-point chunks, each distinct chunk once.
    let mut chunks: Vec<&[u8]> = Vec::new();
    let mut mapping = [0u8; 256];
    let mut data = Vec::new();
    for (index, chunk) in charmap.chunks_exact(256).enumerate() {
        mapping[index] = match chunks.iter().position(|&known| known == chunk) {
            Some(block) => block as u8,
            None => {
                chunks.push(chunk);
                data.extend_from_slice(chunk);
                (chunks.len() - 1) as u8
            }
        };
    }
    let mut words = vec![chunks.len() as u32];
    words.extend(
        mapping
            .chunks_exact(4)
            .map(|bytes| u32::from_ne_bytes(bytes.try_into().expect("four bytes"))),
    );
    words.extend(bitmap(&data));
    out.push(Member::BigCharset(words));
    out.extend(tail);
    (out, hascased)
}

/// `_mk_bitmap`: 32 bytes of zero or one per word, the first in the lowest bit.
fn bitmap(bits: &[u8]) -> Vec<u32> {
    bits.chunks_exact(32)
        .map(|chunk| {
            chunk
                .iter()
                .enumerate()
                .fold(0, |word, (bit, &byte)| word | (u32::from(byte != 0) << bit))
        })
        .collect()
}

/// `_get_literal_prefix`: the literal prefix, its `prefix_skip`, and whether it is the whole
/// pattern.
fn literal_prefix(body: &Sub, flags: u32) -> (Vec<u32>, Option<usize>, bool) {
    let mut prefix = Vec::new();
    let mut prefix_skip = None;
    let fold = Fold::prefix(flags);
    for op in &body.items {
        match op {
            &Op::Literal(char) => {
                if fold.is_some_and(|fold| fold.iscased(char)) {
                    return (prefix, prefix_skip, false);
                }
                prefix.push(char);
            }
            Op::Group {
                group,
                add,
                del,
                body,
            } => {
                let inner = combine_flags(flags, *add, *del);
                if inner & FLAG_IGNORECASE != 0 && inner & FLAG_LOCALE != 0 {
                    return (prefix, prefix_skip, false);
                }
                let (more, more_skip, got_all) = literal_prefix(body, inner);
                if prefix_skip.is_none() {
                    if group.is_some() {
                        prefix_skip = Some(prefix.len());
                    } else if let Some(more_skip) = more_skip {
                        prefix_skip = Some(prefix.len() + more_skip);
                    }
                }
                prefix.extend(more);
                if !got_all {
                    return (prefix, prefix_skip, false);
                }
            }
            _ => return (prefix, prefix_skip, false),
        }
    }
    (prefix, prefix_skip, true)
}

/// `_get_charset_prefix`.
fn charset_prefix(mut body: &Sub, mut flags: u32) -> Option<Vec<Member>> {
    let op = loop {
        let op = body.items.first()?;
        let Op::Group {
            add,
            del,
            body: inner,
            ..
        } = op
        else {
            break op;
        };
        body = inner;
        flags = combine_flags(flags, *add, *del);
        if flags & FLAG_IGNORECASE != 0 && flags & FLAG_LOCALE != 0 {
            return None;
        }
    };
    let fold = Fold::prefix(flags);
    let cased = |char| fold.is_some_and(|fold: Fold| fold.iscased(char));
    match op {
        &Op::Literal(char) => (!cased(char)).then(|| vec![Member::Literal(char)]),
        Op::Branch(items) => items
            .iter()
            .map(|item| match item.items.first() {
                Some(&Op::Literal(char)) if !cased(char) => Some(Member::Literal(char)),
                _ => None,
            })
            .collect(),
        Op::In(members) => {
            if fold.is_some() {
                for member in members {
                    match *member {
                        Member::Literal(char) if cased(char) => return None,
                        Member::Range(lo, hi) if hi > 0xffff || (lo..=hi).any(cased) => {
                            return None;
                        }
                        _ => {}
                    }
                }
            }
            Some(members.clone())
        }
        _ => None,
    }
}

/// `_generate_overlap_table`.
fn overlap_table(prefix: &[u32]) -> Vec<u32> {
    let mut table = vec![0u32; prefix.len()];
    for i in 1..prefix.len() {
        let mut index = table[i - 1] as usize;
        loop {
            if prefix[i] == prefix[index] {
                table[i] = index as u32 + 1;
                break;
            }
            if index == 0 {
                table[i] = 0;
                break;
            }
            index = table[index - 1] as usize;
        }
    }
    table
}

/// `_compile_info`.
fn compile_info(code: &mut Vec<u32>, body: &Sub, flags: u32, state: &State) {
    let (lo, hi) = body.width(state);
    let hi = hi.min(MAXCODE) as u32;
    if lo == 0 {
        code.extend([INFO, 4, 0, 0, hi]);
        return;
    }
    let mut prefix = Vec::new();
    let mut prefix_skip = None;
    let mut got_all = false;
    let mut charset = None;
    if flags & FLAG_IGNORECASE == 0 || flags & FLAG_LOCALE == 0 {
        (prefix, prefix_skip, got_all) = literal_prefix(body, flags);
        if prefix.is_empty()
            && let Some(members) = charset_prefix(body, flags)
            && !members.is_empty()
        {
            let (optimized, _) = optimize_charset(&members, None);
            if optimized != [Member::Negate] {
                charset = Some(optimized);
            }
        }
    }
    code.push(INFO);
    let at = skip(code);
    let mut mask = 0;
    if !prefix.is_empty() {
        mask = INFO_PREFIX;
        if prefix_skip.is_none() && got_all {
            mask |= INFO_LITERAL;
        }
    } else if charset.as_ref().is_some_and(|set| !set.is_empty()) {
        mask |= INFO_CHARSET;
    }
    code.push(mask);
    if lo < MAXCODE {
        code.push(lo as u32);
    } else {
        code.push(MAXCODE as u32);
        prefix.truncate(MAXCODE as usize);
    }
    code.push(hi);
    if !prefix.is_empty() {
        code.push(prefix.len() as u32);
        code.push(prefix_skip.unwrap_or(prefix.len()) as u32);
        code.extend_from_slice(&prefix);
        code.extend(overlap_table(&prefix));
    } else if let Some(charset) = charset.filter(|set| !set.is_empty()) {
        compile_charset(code, &charset, flags);
    }
    patch(code, at);
}

#[cfg(test)]
mod tests {
    use super::{EXTRA_CASES, compile};

    fn words(pattern: &str, flags: u32) -> Option<Vec<u32>> {
        let points: Vec<u32> = pattern.chars().map(u32::from).collect();
        compile(&points, true, flags).map(|compiled| compiled.code)
    }

    #[test]
    fn extra_cases_are_sorted_for_lookup() {
        assert!(EXTRA_CASES.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn programs_match_cpython() {
        // Recorded with CPython 3.15.2: `re.compile(p, f)` via `re._compiler._code`.
        assert_eq!(
            words("abc", 0),
            Some(vec![14, 12, 3, 3, 3, 3, 3, 97, 98, 99, 0, 0, 0, 16, 97, 16, 98, 16, 99, 1])
        );
        assert_eq!(
            words("a|b", 0),
            Some(vec![14, 8, 4, 1, 1, 22, 97, 98, 0, 13, 5, 22, 97, 98, 0, 1])
        );
    }

    #[test]
    fn declines_what_the_python_parser_rejects_warns_about_or_is_left() {
        for pattern in [
            "(", ")", "a**", "[", "[[a]", "[a--b]", "[a&&b]", r"\N{EM DASH}", r"\8", "x(?i)",
            "(?P<1>a)", "(?P<é>a)", r"(?<=a+)", r"\", "a{2,1}", "(?L)a", r"(?(2)a|b)(c)",
        ] {
            assert_eq!(words(pattern, 0), None, "{pattern}");
        }
        assert_eq!(words("a", 128), None);
    }
}

//! The ECMAScript `Pattern` grammar (ES2025, including `v`-mode class sets and pattern
//! modifiers), with the Annex B extensions for patterns without the `u` or `v` flag.
//!
//! A pattern without `u`/`v` is a sequence of UTF-16 code units; with them, of code points.
//! The parser therefore takes the source already split accordingly. Errors are the
//! `SyntaxError` detail message.

use super::charset::{self, CharSet};

/// The flags that pattern modifiers `(?ims-ims:…)` can change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Mode {
    pub(super) ignore_case: bool,
    pub(super) multiline: bool,
    pub(super) dot_all: bool,
}

pub(super) enum Node {
    Empty,
    /// One code unit (or, in Unicode mode, one code point).
    Char(u32),
    /// `.`.
    Any,
    /// A single-character class. With `v` and ignoring case its members are case-folded.
    Class { set: CharSet, invert: bool },
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Capture { node: Box<Node>, index: usize },
    /// A quantified atom whose capture groups are `first..end`.
    Repeat { node: Box<Node>, min: u32, max: u32, greedy: bool, first: usize, end: usize },
    LineStart,
    LineEnd,
    WordBoundary { negated: bool },
    Look { node: Box<Node>, behind: bool, negative: bool },
    /// A backreference to any of these groups (several for a duplicated group name).
    BackRef(Vec<usize>),
    Modified { node: Box<Node>, mode: Mode },
}

pub(super) struct Pattern {
    pub(super) node: Node,
    /// The number of capture groups, not counting the whole match.
    pub(super) captures: usize,
    /// Group names in source order, each with every group index bearing it.
    pub(super) names: Vec<(String, Vec<usize>)>,
}

type Result<T, E = &'static str> = core::result::Result<T, E>;

/// Parses `source` (code units, or code points with `unicode`).
pub(super) fn parse(source: &[u32], unicode: bool, sets: bool, mode: Mode) -> Result<Pattern> {
    let (captures, names) = prescan(source, unicode, sets)?;
    let mut parser = Parser {
        src: source,
        pos: 0,
        unicode,
        sets,
        mode,
        opened: 0,
        captures,
        named: !names.is_empty(),
        names,
        visible: Vec::new(),
    };
    let node = parser.disjunction()?;
    if parser.pos < source.len() {
        return Err(if source[parser.pos] == u32::from(b')') { "Unmatched ')'" } else { "Unexpected character" });
    }
    let mut grouped: Vec<(String, Vec<usize>)> = Vec::new();
    for (name, index) in parser.names {
        match grouped.iter_mut().find(|(n, _)| *n == name) {
            Some((_, indices)) => indices.push(index),
            None => grouped.push((name, vec![index])),
        }
    }
    Ok(Pattern { node, captures, names: grouped })
}

const fn ch(c: u8) -> u32 {
    c as u32
}

fn is_syntax_char(c: u32) -> bool {
    matches!(char::from_u32(c), Some('^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'))
}

fn hex_value(c: u32) -> Option<u32> {
    char::from_u32(c).and_then(|c| c.to_digit(16))
}

/// Counts the capture groups and collects the group names before parsing, since a
/// backreference may precede its group.
fn prescan(src: &[u32], unicode: bool, sets: bool) -> Result<(usize, Vec<(String, usize)>)> {
    let mut count = 0;
    let mut names = Vec::new();
    let mut index = 0;
    let mut class_depth = 0usize;
    while index < src.len() {
        let c = src[index];
        if c == ch(b'\\') {
            index += 2;
            continue;
        }
        // Only `v` nests character classes. In `[[]` the second `[` is a literal,
        // so captures after `]` still need registers and may be referenced forward.
        if c == ch(b'[') && (sets || class_depth == 0) {
            class_depth += 1;
        } else if c == ch(b']') && class_depth > 0 {
            class_depth -= 1;
        } else if c == ch(b'(') && class_depth == 0 {
            if src.get(index + 1) != Some(&ch(b'?')) {
                count += 1;
            } else if src.get(index + 2) == Some(&ch(b'<'))
                && !matches!(src.get(index + 3), Some(&c) if c == ch(b'=') || c == ch(b'!'))
            {
                count += 1;
                let mut parser = Parser {
                    src,
                    pos: index + 3,
                    unicode,
                    sets: false,
                    mode: Mode { ignore_case: false, multiline: false, dot_all: false },
                    opened: 0,
                    captures: 0,
                    named: true,
                    names: Vec::new(),
                    visible: Vec::new(),
                };
                names.push((parser.group_name()?, count));
                index = parser.pos;
                continue;
            }
        }
        index += 1;
    }
    Ok((count, names))
}

/// A class member before range formation.
enum ClassAtom {
    Char(u32),
    Set(CharSet),
}

/// A `v`-mode class operand or result: code points and multi-character strings.
#[derive(Default)]
struct ClassContents {
    set: CharSet,
    strings: Vec<Vec<u32>>,
}

impl ClassContents {
    fn add_string(&mut self, string: Vec<u32>) {
        if let [c] = string[..] {
            self.set.add_range(c, c);
        } else if !self.strings.contains(&string) {
            self.strings.push(string);
        }
    }

    fn union(&mut self, other: Self) {
        self.set = self.set.union(&other.set);
        if self.strings.is_empty() {
            self.strings = other.strings;
        } else {
            for string in other.strings {
                self.add_string(string);
            }
        }
    }

    fn intersect(&mut self, other: &Self) {
        self.set = self.set.intersect(&other.set);
        self.strings.retain(|s| other.strings.contains(s));
    }

    fn subtract(&mut self, other: &Self) {
        self.set = self.set.subtract(&other.set);
        self.strings.retain(|s| !other.strings.contains(s));
    }
}

struct Parser<'a> {
    src: &'a [u32],
    pos: usize,
    unicode: bool,
    sets: bool,
    mode: Mode,
    /// Capture groups opened so far.
    opened: usize,
    /// The total number of capture groups.
    captures: usize,
    /// Whether the pattern has any named group (which makes `\k` a backreference).
    named: bool,
    names: Vec<(String, usize)>,
    /// The group names defined on the path to the current position, for duplicate checks.
    visible: Vec<String>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u32> {
        self.src.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u32> {
        self.src.get(self.pos + offset).copied()
    }

    fn is(&self, c: u8) -> bool {
        self.peek() == Some(ch(c))
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.is(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn next(&mut self) -> Result<u32> {
        let c = self.peek().ok_or("\\ at end of pattern")?;
        self.pos += 1;
        Ok(c)
    }

    fn disjunction(&mut self) -> Result<Node> {
        let base = self.visible.clone();
        let mut all = base.clone();
        let mut alternatives = Vec::new();
        loop {
            self.visible.clone_from(&base);
            alternatives.push(self.alternative()?);
            all.extend(self.visible[base.len()..].iter().cloned());
            if !self.eat(b'|') {
                break;
            }
        }
        self.visible = all;
        Ok(if alternatives.len() == 1 { alternatives.pop().expect("one alternative") } else { Node::Alt(alternatives) })
    }

    fn alternative(&mut self) -> Result<Node> {
        let mut terms = Vec::new();
        while let Some(c) = self.peek() {
            if c == ch(b'|') || c == ch(b')') {
                break;
            }
            terms.push(self.term()?);
        }
        Ok(match terms.len() {
            0 => Node::Empty,
            1 => terms.pop().expect("one term"),
            _ => Node::Seq(terms),
        })
    }

    fn term(&mut self) -> Result<Node> {
        let c = self.peek().expect("term at a character");
        if c == ch(b'^') {
            self.pos += 1;
            return Ok(Node::LineStart);
        }
        if c == ch(b'$') {
            self.pos += 1;
            return Ok(Node::LineEnd);
        }
        if c == ch(b'\\') && matches!(self.peek_at(1), Some(b) if b == ch(b'b') || b == ch(b'B')) {
            let negated = self.peek_at(1) == Some(ch(b'B'));
            self.pos += 2;
            return Ok(Node::WordBoundary { negated });
        }
        if c == ch(b'(') && self.peek_at(1) == Some(ch(b'?')) {
            let look = match (self.peek_at(2).and_then(char::from_u32), self.peek_at(3).and_then(char::from_u32)) {
                (Some('='), _) => Some((false, false, 3)),
                (Some('!'), _) => Some((false, true, 3)),
                (Some('<'), Some('=')) => Some((true, false, 4)),
                (Some('<'), Some('!')) => Some((true, true, 4)),
                _ => None,
            };
            if let Some((behind, negative, skip)) = look {
                self.pos += skip;
                let first = self.opened;
                let node = self.disjunction()?;
                if !self.eat(b')') {
                    return Err("Unterminated group");
                }
                let look = Node::Look { node: Box::new(node), behind, negative };
                // Annex B: a lookahead may be quantified without the `u` and `v` flags.
                if !behind && !self.unicode {
                    return self.quantified(look, first);
                }
                if self.quantifier()?.is_some() {
                    return Err("Nothing to repeat");
                }
                return Ok(look);
            }
        }
        let first = self.opened;
        let atom = self.atom()?;
        self.quantified(atom, first)
    }

    fn quantified(&mut self, atom: Node, first: usize) -> Result<Node> {
        let Some((min, max)) = self.quantifier()? else { return Ok(atom) };
        let greedy = !self.eat(b'?');
        Ok(Node::Repeat { node: Box::new(atom), min, max, greedy, first: first + 1, end: self.opened + 1 })
    }

    /// Parses a quantifier, if one is next. Without `u`/`v`, a `{` that does not begin a
    /// valid braced quantifier is no quantifier.
    fn quantifier(&mut self) -> Result<Option<(u32, u32)>> {
        let Some(c) = self.peek() else { return Ok(None) };
        let simple = match char::from_u32(c) {
            Some('*') => Some((0, u32::MAX)),
            Some('+') => Some((1, u32::MAX)),
            Some('?') => Some((0, 1)),
            _ => None,
        };
        if simple.is_some() {
            self.pos += 1;
            return Ok(simple);
        }
        if c != ch(b'{') {
            return Ok(None);
        }
        let start = self.pos;
        self.pos += 1;
        let Some((min, max)) = self.braced() else {
            self.pos = start;
            return if self.unicode { Err("Incomplete quantifier") } else { Ok(None) };
        };
        if min > max {
            return Err("numbers out of order in {} quantifier");
        }
        Ok(Some((min, max)))
    }

    /// The rest of `{n}`, `{n,}` or `{n,m}` after the `{`.
    fn braced(&mut self) -> Option<(u32, u32)> {
        let min = self.decimal()?;
        let max = if self.eat(b',') {
            if self.is(b'}') { u32::MAX } else { self.decimal()? }
        } else {
            min
        };
        self.eat(b'}').then_some((min, max))
    }

    /// A decimal number, saturating; `None` without a digit.
    fn decimal(&mut self) -> Option<u32> {
        let start = self.pos;
        let mut value: u32 = 0;
        while let Some(d) = self.peek().and_then(char::from_u32).and_then(|c| c.to_digit(10)) {
            value = value.saturating_mul(10).saturating_add(d);
            self.pos += 1;
        }
        // Keep `u32::MAX` free to mean "unbounded".
        (self.pos > start).then_some(value.min(u32::MAX - 2))
    }

    fn atom(&mut self) -> Result<Node> {
        let c = self.next()?;
        match char::from_u32(c) {
            Some('.') => Ok(Node::Any),
            Some('(') => self.group(),
            Some('[') => self.class(),
            Some('\\') => self.atom_escape(),
            Some('*' | '+' | '?') => Err("Nothing to repeat"),
            Some(')') => Err("Unmatched ')'"),
            Some('{') => {
                if self.unicode {
                    return Err("Lone quantifier brackets");
                }
                self.pos -= 1;
                if self.quantifier()?.is_some() {
                    return Err("Nothing to repeat");
                }
                self.pos += 1;
                Ok(Node::Char(c))
            }
            Some('}' | ']') if self.unicode => Err("Lone quantifier brackets"),
            _ => Ok(Node::Char(c)),
        }
    }

    fn group(&mut self) -> Result<Node> {
        if !self.eat(b'?') {
            self.opened += 1;
            let index = self.opened;
            let node = self.disjunction()?;
            if !self.eat(b')') {
                return Err("Unterminated group");
            }
            return Ok(Node::Capture { node: Box::new(node), index });
        }
        if self.eat(b':') {
            let node = self.disjunction()?;
            if !self.eat(b')') {
                return Err("Unterminated group");
            }
            return Ok(node);
        }
        if self.eat(b'<') {
            let name = self.group_name()?;
            if self.visible.contains(&name) {
                return Err("Duplicate capture group name");
            }
            self.opened += 1;
            let index = self.opened;
            self.visible.push(name);
            let node = self.disjunction()?;
            if !self.eat(b')') {
                return Err("Unterminated group");
            }
            return Ok(Node::Capture { node: Box::new(node), index });
        }
        self.modifiers()
    }

    /// `(?ims-ims:…)`.
    fn modifiers(&mut self) -> Result<Node> {
        let mut mode = self.mode;
        let mut seen = 0u8;
        let mut removing = false;
        loop {
            let Some(c) = self.peek().and_then(char::from_u32) else { return Err("Invalid group") };
            let bit = match c {
                'i' => 1,
                'm' => 2,
                's' => 4,
                '-' if !removing => {
                    removing = true;
                    self.pos += 1;
                    continue;
                }
                ':' => break,
                _ => return Err("Invalid group"),
            };
            if seen & bit != 0 {
                return Err("Repeated flag in group modifiers");
            }
            seen |= bit;
            match bit {
                1 => mode.ignore_case = !removing,
                2 => mode.multiline = !removing,
                _ => mode.dot_all = !removing,
            }
            self.pos += 1;
        }
        if seen == 0 {
            return Err("Invalid group");
        }
        self.pos += 1;
        let outer = core::mem::replace(&mut self.mode, mode);
        let node = self.disjunction();
        self.mode = outer;
        let node = node?;
        if !self.eat(b')') {
            return Err("Unterminated group");
        }
        Ok(Node::Modified { node: Box::new(node), mode })
    }

    /// A `RegExpIdentifierName` and its closing `>`.
    fn group_name(&mut self) -> Result<String> {
        let mut name = String::new();
        loop {
            let mut c = self.next().map_err(|_| "Invalid capture group name")?;
            if c == ch(b'>') {
                break;
            }
            if c == ch(b'\\') {
                if !self.eat(b'u') {
                    return Err("Invalid capture group name");
                }
                c = self.unicode_escape(true).ok_or("Invalid Unicode escape")?;
            } else if (0xD800..0xDC00).contains(&c)
                && let Some(low) = self.peek()
                && (0xDC00..0xE000).contains(&low)
            {
                self.pos += 1;
                c = 0x1_0000 + ((c - 0xD800) << 10) + (low - 0xDC00);
            }
            let valid = c == ch(b'$')
                || c == ch(b'_')
                || if name.is_empty() {
                    unicode::is_xid_start(c)
                } else {
                    c == 0x200C || c == 0x200D || unicode::is_xid_continue(c)
                };
            let Some(c) = char::from_u32(c).filter(|_| valid) else { return Err("Invalid capture group name") };
            name.push(c);
        }
        if name.is_empty() {
            return Err("Invalid capture group name");
        }
        Ok(name)
    }

    /// After `\u`: `XXXX`, a surrogate pair `XXXX\uXXXX` and `{X…}` (Unicode mode, or
    /// always in a group name). Leaves the position unchanged on failure.
    fn unicode_escape(&mut self, full: bool) -> Option<u32> {
        let start = self.pos;
        if full && self.eat(b'{') {
            let mut value: u32 = 0;
            let mut digits = 0;
            while let Some(d) = self.peek().and_then(hex_value) {
                value = value.saturating_mul(16).saturating_add(d);
                digits += 1;
                self.pos += 1;
            }
            if digits == 0 || value > charset::MAX || !self.eat(b'}') {
                self.pos = start;
                return None;
            }
            return Some(value);
        }
        let value = self.hex4()?;
        if full
            && (0xD800..0xDC00).contains(&value)
            && self.peek() == Some(ch(b'\\'))
            && self.peek_at(1) == Some(ch(b'u'))
        {
            let resume = self.pos;
            self.pos += 2;
            match self.hex4() {
                Some(low) if (0xDC00..0xE000).contains(&low) => {
                    return Some(0x1_0000 + ((value - 0xD800) << 10) + (low - 0xDC00));
                }
                _ => self.pos = resume,
            }
        }
        Some(value)
    }

    fn hex4(&mut self) -> Option<u32> {
        let mut value = 0;
        for offset in 0..4 {
            value = value * 16 + self.peek_at(offset).and_then(hex_value)?;
        }
        self.pos += 4;
        Some(value)
    }

    fn atom_escape(&mut self) -> Result<Node> {
        let c = self.next()?;
        if let Some(contents) = self.class_escape_set(c)? {
            return Ok(self.class_node(contents));
        }
        if c == ch(b'k') && (self.unicode || self.named) {
            if !self.eat(b'<') {
                return Err("Invalid named reference");
            }
            let name = self.group_name()?;
            let groups: Vec<usize> =
                self.names.iter().filter(|(n, _)| *n == name).map(|&(_, index)| index).collect();
            if groups.is_empty() {
                return Err("Invalid named capture referenced");
            }
            return Ok(Node::BackRef(groups));
        }
        if (ch(b'1')..=ch(b'9')).contains(&c) {
            let start = self.pos - 1;
            self.pos = start;
            let n = self.decimal().unwrap_or(0) as usize;
            if n <= self.captures {
                return Ok(Node::BackRef(vec![n]));
            }
            if self.unicode {
                return Err("Invalid escape");
            }
            self.pos = start + 1;
            if c >= ch(b'8') {
                return Ok(Node::Char(c));
            }
            return Ok(Node::Char(self.legacy_octal(c)));
        }
        if c == ch(b'0') && self.peek().is_some_and(|d| (ch(b'0')..=ch(b'9')).contains(&d)) {
            if self.unicode {
                return Err("Invalid decimal escape");
            }
            return Ok(Node::Char(self.legacy_octal(c)));
        }
        Ok(Node::Char(self.char_escape(c, false)?))
    }

    /// `\d \D \s \S \w \W \p{…} \P{…}` (after the backslash): the class, case-folded and
    /// then complemented in `v` mode ignoring case.
    fn class_escape_set(&mut self, c: u32) -> Result<Option<ClassContents>> {
        let mut set = match char::from_u32(c) {
            Some('d' | 'D') => charset::digits(),
            Some('s' | 'S') => charset::space(),
            Some('w' | 'W') => charset::word(self.unicode && self.mode.ignore_case),
            Some('p' | 'P') if self.unicode => {
                let (name, value) = self.property_name()?;
                if self.sets && c == ch(b'p') && value.is_none()
                    && let Some((set, strings)) = charset::string_property(&name)
                {
                    // Emoji property strings contain no cased characters.
                    return Ok(Some(ClassContents { set, strings }));
                }
                charset::property(&name, value.as_deref()).ok_or("Invalid property name")?
            }
            _ => return Ok(None),
        };
        if self.sets && self.mode.ignore_case {
            set = set.fold();
        }
        if matches!(char::from_u32(c), Some('D' | 'S' | 'W' | 'P')) {
            set = set.complement();
        }
        Ok(Some(ClassContents { set, strings: Vec::new() }))
    }

    /// `{Name}` or `{Name=Value}` after `\p`.
    fn property_name(&mut self) -> Result<(String, Option<String>)> {
        if !self.eat(b'{') {
            return Err("Invalid property name");
        }
        let mut name = String::new();
        let mut value: Option<String> = None;
        loop {
            let c = self.next().map_err(|_| "Invalid property name")?;
            if c == ch(b'}') {
                break;
            }
            let Some(c) = char::from_u32(c).filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '=') else {
                return Err("Invalid property name");
            };
            match (&mut value, c) {
                (None, '=') => value = Some(String::new()),
                (Some(_), '=') => return Err("Invalid property name"),
                (Some(value), c) => value.push(c),
                (None, c) => name.push(c),
            }
        }
        Ok((name, value))
    }

    /// Annex B `LegacyOctalEscapeSequence`, from its first digit.
    fn legacy_octal(&mut self, first: u32) -> u32 {
        let mut value = first - ch(b'0');
        let limit = if value <= 3 { 2 } else { 1 };
        for _ in 0..limit {
            match self.peek() {
                Some(d) if (ch(b'0')..=ch(b'7')).contains(&d) => {
                    value = value * 8 + (d - ch(b'0'));
                    self.pos += 1;
                }
                _ => break,
            }
        }
        value
    }

    /// A `CharacterEscape` (after the backslash, `c` consumed) or an identity escape.
    fn char_escape(&mut self, c: u32, in_class: bool) -> Result<u32> {
        Ok(match char::from_u32(c) {
            Some('f') => 0x0C,
            Some('n') => 0x0A,
            Some('r') => 0x0D,
            Some('t') => 0x09,
            Some('v') => 0x0B,
            Some('0') => 0,
            Some('c') => {
                if let Some(letter) = self.peek().filter(|&l| char::from_u32(l).is_some_and(|l| l.is_ascii_alphabetic())) {
                    self.pos += 1;
                    return Ok(letter % 32);
                }
                if self.unicode {
                    return Err("Invalid unicode escape");
                }
                if in_class
                    && let Some(d) = self.peek().filter(|&d| (ch(b'0')..=ch(b'9')).contains(&d) || d == ch(b'_'))
                {
                    self.pos += 1;
                    return Ok(d % 32);
                }
                // Annex B: the backslash is itself a literal; `c` follows as a character.
                self.pos -= 1;
                ch(b'\\')
            }
            Some('x') => {
                if let (Some(a), Some(b)) = (self.peek().and_then(hex_value), self.peek_at(1).and_then(hex_value)) {
                    self.pos += 2;
                    a * 16 + b
                } else if self.unicode {
                    return Err("Invalid escape");
                } else {
                    c
                }
            }
            Some('u') => match self.unicode_escape(self.unicode) {
                Some(value) => value,
                None if self.unicode => return Err("Invalid Unicode escape"),
                None => c,
            },
            _ if self.unicode => {
                if is_syntax_char(c) || c == ch(b'/') || (in_class && c == ch(b'-')) {
                    c
                } else {
                    return Err("Invalid escape");
                }
            }
            _ if c == ch(b'k') && self.named => return Err("Invalid named reference"),
            _ => c,
        })
    }

    fn class(&mut self) -> Result<Node> {
        if self.sets {
            let negated = self.eat(b'^');
            let contents = self.class_set_contents(negated)?;
            return Ok(self.class_node(contents));
        }
        let invert = self.eat(b'^');
        let mut set = CharSet::new();
        loop {
            let Some(c) = self.peek() else { return Err("Unterminated character class") };
            if c == ch(b']') {
                self.pos += 1;
                break;
            }
            let first = self.class_atom()?;
            if self.is(b'-') && self.peek_at(1).is_some_and(|c| c != ch(b']')) {
                self.pos += 1;
                let last = self.class_atom()?;
                match (first, last) {
                    (ClassAtom::Char(a), ClassAtom::Char(b)) => {
                        if a > b {
                            return Err("Range out of order in character class");
                        }
                        set.add_range(a, b);
                    }
                    _ if self.unicode => return Err("Invalid character class"),
                    (a, b) => {
                        for atom in [a, b] {
                            set = Self::with_atom(set, atom);
                        }
                        set.add_range(ch(b'-'), ch(b'-'));
                    }
                }
            } else {
                set = Self::with_atom(set, first);
            }
        }
        Ok(Node::Class { set, invert })
    }

    fn with_atom(set: CharSet, atom: ClassAtom) -> CharSet {
        match atom {
            ClassAtom::Char(c) => {
                let mut set = set;
                set.add_range(c, c);
                set
            }
            ClassAtom::Set(other) => set.union(&other),
        }
    }

    fn class_atom(&mut self) -> Result<ClassAtom> {
        let c = self.next()?;
        if c != ch(b'\\') {
            return Ok(ClassAtom::Char(c));
        }
        let Some(c) = self.peek() else { return Err("\\ at end of pattern") };
        self.pos += 1;
        if let Some(set) = self.class_escape_set(c)? {
            return Ok(ClassAtom::Set(set.set));
        }
        if c == ch(b'b') {
            return Ok(ClassAtom::Char(8));
        }
        if c == ch(b'-') && self.unicode {
            return Ok(ClassAtom::Char(c));
        }
        if (ch(b'0')..=ch(b'9')).contains(&c) {
            let next_digit = self.peek().is_some_and(|d| (ch(b'0')..=ch(b'9')).contains(&d));
            if self.unicode {
                return if c == ch(b'0') && !next_digit { Ok(ClassAtom::Char(0)) } else { Err("Invalid class escape") };
            }
            if c >= ch(b'8') {
                return Ok(ClassAtom::Char(c));
            }
            return Ok(ClassAtom::Char(self.legacy_octal(c)));
        }
        Ok(ClassAtom::Char(self.char_escape(c, true)?))
    }

    /// A `v`-mode class as a node: the strings longest first, then the characters, then
    /// the empty string.
    fn class_node(&self, contents: ClassContents) -> Node {
        if contents.strings.is_empty() {
            return Node::Class { set: contents.set, invert: false };
        }
        let mut strings = contents.strings;
        strings.sort_by_key(|s| core::cmp::Reverse(s.len()));
        let mut alternatives: Vec<Node> = strings
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| Node::Seq(s.iter().map(|&c| Node::Char(c)).collect()))
            .collect();
        if !contents.set.is_empty() {
            alternatives.push(Node::Class { set: contents.set, invert: false });
        }
        if strings.iter().any(Vec::is_empty) {
            alternatives.push(Node::Empty);
        }
        Node::Alt(alternatives)
    }

    /// A `ClassSetExpression` and its closing `]` (after `[` and any `^`).
    fn class_set_contents(&mut self, negated: bool) -> Result<ClassContents> {
        let mut contents = ClassContents::default();
        if self.eat(b']') {
            return Ok(if negated { ClassContents { set: CharSet::new().complement(), strings: Vec::new() } } else { contents });
        }
        let (first, single) = self.class_set_operand()?;
        if self.at_double(b'&') || self.at_double(b'-') {
            let intersect = self.at_double(b'&');
            contents = first;
            while self.at_double(if intersect { b'&' } else { b'-' }) {
                self.pos += 2;
                if intersect && self.is(b'&') {
                    return Err("Invalid set operation in character class");
                }
                let (operand, _) = self.class_set_operand()?;
                if intersect {
                    contents.intersect(&operand);
                } else {
                    contents.subtract(&operand);
                }
            }
            if !self.eat(b']') {
                return Err("Invalid set operation in character class");
            }
        } else {
            let mut operand = Some((first, single));
            loop {
                let (next, single) = match operand.take() {
                    Some(given) => given,
                    None => {
                        if self.eat(b']') {
                            break;
                        }
                        if self.at_double(b'&') || self.at_double(b'-') {
                            return Err("Invalid set operation in character class");
                        }
                        self.class_set_operand()?
                    }
                };
                if let Some(low) = single
                    && self.is(b'-')
                    && !self.at_double(b'-')
                {
                    self.pos += 1;
                    let (_, high) = self.class_set_operand()?;
                    let high = high.ok_or("Invalid character class")?;
                    if low > high {
                        return Err("Range out of order in character class");
                    }
                    let mut range = CharSet::new();
                    range.add_range(low, high);
                    if self.mode.ignore_case {
                        range = range.fold();
                    }
                    contents.set = contents.set.union(&range);
                    continue;
                }
                contents.union(next);
            }
        }
        if negated {
            if !contents.strings.is_empty() {
                return Err("Negated character class may contain strings");
            }
            contents.set = contents.set.complement();
        }
        Ok(contents)
    }

    fn at_double(&self, c: u8) -> bool {
        self.is(c) && self.peek_at(1) == Some(ch(c))
    }

    /// A `ClassSetOperand`; a lone character also reports its unfolded value, for ranges.
    fn class_set_operand(&mut self) -> Result<(ClassContents, Option<u32>)> {
        let Some(c) = self.peek() else { return Err("Unterminated character class") };
        self.pos += 1;
        if c == ch(b'[') {
            let negated = self.eat(b'^');
            return Ok((self.class_set_contents(negated)?, None));
        }
        let raw = if c == ch(b'\\') {
            let e = self.next()?;
            if let Some(set) = self.class_escape_set(e)? {
                return Ok((set, None));
            }
            if e == ch(b'q') {
                if !self.eat(b'{') {
                    return Err("Invalid escape");
                }
                return Ok((self.class_strings()?, None));
            }
            self.class_set_escape(e)?
        } else {
            if self.reserved_double(c) {
                return Err("Invalid set operation in character class");
            }
            if char::from_u32(c).is_some_and(|c| "()[]{}/-\\|".contains(c)) {
                return Err("Invalid character in character class");
            }
            c
        };
        let folded = if self.mode.ignore_case { charset::simple_fold(raw) } else { raw };
        Ok((ClassContents { set: CharSet::single(folded), strings: Vec::new() }, Some(raw)))
    }

    /// Whether `c` (already consumed) and the next character form a reserved double
    /// punctuator.
    fn reserved_double(&self, c: u32) -> bool {
        self.peek() == Some(c) && char::from_u32(c).is_some_and(|c| "&!#$%*+,.:;<=>?@^`~".contains(c))
    }

    /// A `v`-mode class escape for one character (after the backslash and `e`).
    fn class_set_escape(&mut self, e: u32) -> Result<u32> {
        if e == ch(b'b') {
            return Ok(8);
        }
        if char::from_u32(e).is_some_and(|c| "&-!#%,:;<=>@`~".contains(c)) {
            return Ok(e);
        }
        if e == ch(b'0') && self.peek().is_some_and(|d| (ch(b'0')..=ch(b'9')).contains(&d)) {
            return Err("Invalid class escape");
        }
        self.char_escape(e, true)
    }

    /// `\q{a|bc|…}` after the `{`.
    fn class_strings(&mut self) -> Result<ClassContents> {
        let mut contents = ClassContents::default();
        let mut current = Vec::new();
        loop {
            let c = self.next().map_err(|_| "Unterminated class string disjunction")?;
            if c == ch(b'}') || c == ch(b'|') {
                contents.add_string(core::mem::take(&mut current));
                if c == ch(b'}') {
                    break;
                }
                continue;
            }
            let c = if c == ch(b'\\') {
                let e = self.next()?;
                self.class_set_escape(e)?
            } else {
                if self.reserved_double(c) || char::from_u32(c).is_some_and(|c| "()[]{}/-\\|".contains(c)) {
                    return Err("Invalid character in class string disjunction");
                }
                c
            };
            current.push(if self.mode.ignore_case { charset::simple_fold(c) } else { c });
        }
        Ok(contents)
    }
}

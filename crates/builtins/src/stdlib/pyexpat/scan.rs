//! Content-level tokens: tags, references, character data, comments, PIs and CDATA marks.
//!
//! Scanners never consume past the input they are given: `Fail::More` asks for more input,
//! `Fail::Err(code, index)` reports the error at the first offending character, as expat's
//! tokenizer does.

use super::errors as code;
use super::text::{INVALID, is_char, is_name_char, is_name_start, is_space};

/// Why a scan stopped without a token.
pub(super) enum Fail {
    More,
    Err(u8, usize),
}

pub(super) type Scan<T> = Result<T, Fail>;

/// A reference: a character reference's character or an entity name.
pub(super) enum Reference {
    Char(char),
    Name(String),
}

/// One attribute as written: name, name position and raw value characters.
pub(super) struct RawAttribute {
    pub(super) name: String,
    pub(super) at: usize,
    pub(super) value: Vec<char>,
    pub(super) value_at: usize,
}

/// One content-level token.
pub(super) enum Unit {
    Data {
        end: usize,
        text: String,
    },
    Newline {
        end: usize,
    },
    CharRef {
        end: usize,
        ch: char,
    },
    EntityRef {
        end: usize,
        name: String,
    },
    StartTag {
        end: usize,
        name: String,
        attributes: Vec<RawAttribute>,
        empty: bool,
    },
    EndTag {
        end: usize,
        name: String,
        name_at: usize,
    },
    Comment {
        end: usize,
        text: String,
    },
    Pi {
        end: usize,
        target: String,
        data: String,
    },
    CdataOpen {
        end: usize,
    },
    CdataClose {
        end: usize,
    },
}

impl Unit {
    pub(super) const fn end(&self) -> usize {
        match *self {
            Self::Data { end, .. }
            | Self::Newline { end }
            | Self::CharRef { end, .. }
            | Self::EntityRef { end, .. }
            | Self::StartTag { end, .. }
            | Self::EndTag { end, .. }
            | Self::Comment { end, .. }
            | Self::Pi { end, .. }
            | Self::CdataOpen { end }
            | Self::CdataClose { end } => end,
        }
    }
}

const fn invalid<T>(at: usize) -> Scan<T> {
    Err(Fail::Err(code::INVALID_TOKEN, at))
}

/// Normalizes line ends (`\r\n` and `\r` to `\n`) of markup text.
pub(super) fn lines(chars: &[char]) -> String {
    let mut text = String::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\r' {
            text.push('\n');
            if chars.get(index + 1) == Some(&'\n') {
                index += 1;
            }
        } else {
            text.push(chars[index]);
        }
        index += 1;
    }
    text
}

/// A view of input characters for scanning.
pub(super) struct Src<'a> {
    pub(super) s: &'a [char],
    /// Namespace processing: colons separate prefixes and may not start names.
    pub(super) ns: bool,
    /// The input ends here for good.
    pub(super) fin: bool,
}

impl Src<'_> {
    pub(super) fn at(&self, index: usize) -> Scan<char> {
        self.s.get(index).copied().ok_or(Fail::More)
    }

    /// Whether `c` may start a name (colons only without namespace processing).
    pub(super) const fn starts_name(&self, c: char, qualified: bool) -> bool {
        is_name_start(c) || (c == ':' && !(self.ns && qualified))
    }

    /// Scans a name at `index`; `qualified` applies namespace rules for colons.
    pub(super) fn name(&self, index: usize, qualified: bool) -> Scan<(String, usize)> {
        let first = self.at(index)?;
        if !self.starts_name(first, qualified) {
            return invalid(index);
        }
        let mut name = String::from(first);
        let mut j = index + 1;
        let mut colon = false;
        loop {
            let c = self.at(j)?;
            if is_name_char(c) {
                name.push(c);
                j += 1;
            } else if c == ':' {
                if !(self.ns && qualified) {
                    name.push(c);
                    j += 1;
                } else if colon {
                    return invalid(j);
                } else {
                    let next = self.at(j + 1)?;
                    if !is_name_start(next) {
                        return invalid(j + 1);
                    }
                    colon = true;
                    name.push(c);
                    j += 1;
                }
            } else {
                return Ok((name, j));
            }
        }
    }

    pub(super) fn skip_space(&self, mut index: usize) -> Scan<usize> {
        while is_space(self.at(index)?) {
            index += 1;
        }
        Ok(index)
    }

    /// Scans a reference starting at its `&`.
    pub(super) fn reference(&self, index: usize) -> Scan<(Reference, usize)> {
        let c = self.at(index + 1)?;
        if c == '#' {
            let mut j = index + 2;
            let hex = self.at(j)? == 'x';
            if hex {
                j += 1;
            }
            let digits = j;
            let mut value: u32 = 0;
            loop {
                let c = self.at(j)?;
                if let Some(digit) = c.to_digit(if hex { 16 } else { 10 }) {
                    value = value
                        .saturating_mul(if hex { 16 } else { 10 })
                        .saturating_add(digit);
                    j += 1;
                } else if c == ';' && j > digits {
                    break;
                } else {
                    return invalid(j);
                }
            }
            return match char::from_u32(value).filter(|&c| is_char(c)) {
                Some(ch) => Ok((Reference::Char(ch), j + 1)),
                None => Err(Fail::Err(code::BAD_CHAR_REF, index)),
            };
        }
        if !self.starts_name(c, false) {
            return invalid(index + 1);
        }
        let (name, j) = self.name(index + 1, false)?;
        if self.at(j)? != ';' {
            return invalid(j);
        }
        Ok((Reference::Name(name), j + 1))
    }

    /// One token of element content.
    pub(super) fn content(&self, index: usize) -> Scan<Unit> {
        let c = self.at(index)?;
        match c {
            '<' => self.markup(index),
            '&' => Ok(match self.reference(index)? {
                (Reference::Char(ch), end) => Unit::CharRef { end, ch },
                (Reference::Name(name), end) => Unit::EntityRef { end, name },
            }),
            '\n' => Ok(Unit::Newline { end: index + 1 }),
            '\r' => self.carriage(index),
            ']' => match (self.s.get(index + 1), self.s.get(index + 2)) {
                (Some(']'), Some('>')) => invalid(index + 2),
                (None, _) | (Some(']'), None) if !self.fin => Err(Fail::More),
                _ => self.data(index, false),
            },
            c if !is_char(c) => invalid(index),
            _ => self.data(index, false),
        }
    }

    fn carriage(&self, index: usize) -> Scan<Unit> {
        match self.s.get(index + 1) {
            Some('\n') => Ok(Unit::Newline { end: index + 2 }),
            Some(_) => Ok(Unit::Newline { end: index + 1 }),
            None if self.fin => Ok(Unit::Newline { end: index + 1 }),
            None => Err(Fail::More),
        }
    }

    /// A run of character data; in CDATA sections `<` and `&` are data too.
    fn data(&self, index: usize, cdata: bool) -> Scan<Unit> {
        let mut text = String::new();
        let mut j = index;
        while let Some(&c) = self.s.get(j) {
            match c {
                '\n' | '\r' => break,
                '<' | '&' if !cdata => break,
                ']' => match (self.s.get(j + 1), self.s.get(j + 2)) {
                    (Some(']'), Some('>')) if cdata => break,
                    (Some(']'), Some('>')) => return invalid(j + 2),
                    (None, _) | (Some(']'), None) if !self.fin => break,
                    _ => {
                        text.push(']');
                        j += 1;
                    }
                },
                c if c == INVALID || !is_char(c) => break,
                c => {
                    text.push(c);
                    j += 1;
                }
            }
        }
        if j == index {
            return Err(Fail::More);
        }
        Ok(Unit::Data { end: j, text })
    }

    /// One token inside a CDATA section.
    pub(super) fn cdata(&self, index: usize) -> Scan<Unit> {
        let c = self.at(index)?;
        match c {
            '\n' => Ok(Unit::Newline { end: index + 1 }),
            '\r' => self.carriage(index),
            ']' => match (self.s.get(index + 1), self.s.get(index + 2)) {
                (Some(']'), Some('>')) => Ok(Unit::CdataClose { end: index + 3 }),
                (None, _) | (Some(']'), None) if !self.fin => Err(Fail::More),
                _ => self.data(index, true),
            },
            c if !is_char(c) => invalid(index),
            _ => self.data(index, true),
        }
    }

    fn markup(&self, index: usize) -> Scan<Unit> {
        let c = self.at(index + 1)?;
        match c {
            '/' => {
                let name_at = index + 2;
                let (name, j) = self.name(name_at, true)?;
                let j = self.skip_space(j)?;
                if self.at(j)? != '>' {
                    return invalid(j);
                }
                Ok(Unit::EndTag {
                    end: j + 1,
                    name,
                    name_at,
                })
            }
            '?' => self.pi(index),
            '!' => match self.at(index + 2)? {
                '-' => {
                    if self.at(index + 3)? != '-' {
                        return invalid(index + 3);
                    }
                    self.comment(index)
                }
                '[' => {
                    for (k, expected) in "CDATA[".chars().enumerate() {
                        if self.at(index + 3 + k)? != expected {
                            return invalid(index + 3 + k);
                        }
                    }
                    Ok(Unit::CdataOpen { end: index + 9 })
                }
                _ => invalid(index + 2),
            },
            c if self.starts_name(c, true) => self.start_tag(index),
            _ => invalid(index + 1),
        }
    }

    /// A comment starting at its `<!--`.
    pub(super) fn comment(&self, index: usize) -> Scan<Unit> {
        let mut j = index + 4;
        loop {
            let c = self.at(j)?;
            if c == '-' && self.at(j + 1)? == '-' {
                if self.at(j + 2)? != '>' {
                    return invalid(j + 2);
                }
                return Ok(Unit::Comment {
                    end: j + 3,
                    text: lines(&self.s[index + 4..j]),
                });
            }
            if !is_char(c) {
                return invalid(j);
            }
            j += 1;
        }
    }

    /// A processing instruction starting at its `<?`; target `xml` is a misplaced declaration.
    pub(super) fn pi(&self, index: usize) -> Scan<Unit> {
        let (target, mut j) = self.name(index + 2, false)?;
        if target.eq_ignore_ascii_case("xml") {
            if target == "xml" {
                return Err(Fail::Err(code::MISPLACED_XML_PI, index));
            }
            return invalid(j);
        }
        let c = self.at(j)?;
        if c == '?' {
            if self.at(j + 1)? != '>' {
                return invalid(j + 1);
            }
            return Ok(Unit::Pi {
                end: j + 2,
                target,
                data: String::new(),
            });
        }
        if !is_space(c) {
            return invalid(j);
        }
        j = self.skip_space(j)?;
        let start = j;
        loop {
            let c = self.at(j)?;
            if c == '?' && self.at(j + 1)? == '>' {
                return Ok(Unit::Pi {
                    end: j + 2,
                    target,
                    data: lines(&self.s[start..j]),
                });
            }
            if !is_char(c) {
                return invalid(j);
            }
            j += 1;
        }
    }

    fn start_tag(&self, index: usize) -> Scan<Unit> {
        let (name, mut j) = self.name(index + 1, true)?;
        let mut attributes = Vec::new();
        loop {
            let mut c = self.at(j)?;
            if is_space(c) {
                j = self.skip_space(j)?;
                c = self.at(j)?;
                if self.starts_name(c, true) {
                    let at = j;
                    let (attribute, k) = self.name(j, true)?;
                    j = self.skip_space(k)?;
                    if self.at(j)? != '=' {
                        return invalid(j);
                    }
                    j = self.skip_space(j + 1)?;
                    let quote = self.at(j)?;
                    if quote != '"' && quote != '\'' {
                        return invalid(j);
                    }
                    j += 1;
                    let start = j;
                    loop {
                        let c = self.at(j)?;
                        if c == quote {
                            break;
                        }
                        match c {
                            '<' => return invalid(j),
                            '&' => j = self.reference(j)?.1,
                            c if !is_char(c) => return invalid(j),
                            _ => j += 1,
                        }
                    }
                    attributes.push(RawAttribute {
                        name: attribute,
                        at,
                        value: self.s[start..j].to_vec(),
                        value_at: start,
                    });
                    j += 1;
                    let c = self.at(j)?;
                    if !(is_space(c) || c == '/' || c == '>') {
                        return invalid(j);
                    }
                    continue;
                }
            }
            return match c {
                '/' => {
                    if self.at(j + 1)? != '>' {
                        return invalid(j + 1);
                    }
                    Ok(Unit::StartTag {
                        end: j + 2,
                        name,
                        attributes,
                        empty: true,
                    })
                }
                '>' => Ok(Unit::StartTag {
                    end: j + 1,
                    name,
                    attributes,
                    empty: false,
                }),
                _ => invalid(j),
            };
        }
    }
}

//! Character classes of XML 1.0 (fifth edition) and the input decoders of `pyexpat`.

use core::hint::cold_path;

/// Stands for an undecodable byte or a character outside XML's `Char` production.
pub(super) const INVALID: char = '\u{FFFF}';

/// XML `Char`.
pub(super) const fn is_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' '..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
}

/// XML white space (`S`).
pub(super) const fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// `NameStartChar`, without `:` (the caller decides on colons).
pub(super) const fn is_name_start(c: char) -> bool {
    matches!(c,
        'A'..='Z' | '_' | 'a'..='z' | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}'
        | '\u{F8}'..='\u{2FF}' | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}'
        | '\u{200C}'..='\u{200D}' | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}'
        | '\u{3001}'..='\u{D7FF}' | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}'
        | '\u{10000}'..='\u{EFFFF}')
}

/// `NameChar`, without `:`.
pub(super) const fn is_name_char(c: char) -> bool {
    is_name_start(c)
        || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
}

/// `PubidChar`.
pub(super) const fn is_pubid_char(c: char) -> bool {
    matches!(c, ' ' | '\r' | '\n' | 'a'..='z' | 'A'..='Z' | '0'..='9'
        | '-' | '\'' | '(' | ')' | '+' | ',' | '.' | '/' | ':' | '=' | '?' | ';' | '!' | '*'
        | '#' | '@' | '$' | '_' | '%')
}

/// An input encoding expat handles natively, or a one-byte table from Python's codecs.
pub(super) enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Latin1,
    Ascii,
    /// Code point per byte; `None` marks a byte the codec cannot decode.
    Table(Box<[Option<char>; 256]>),
}

impl Encoding {
    /// Expat's built-in encodings by (case-insensitive) name.
    pub(super) fn builtin(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "UTF-8" => Some(Self::Utf8),
            "UTF-16" | "UTF-16LE" => Some(Self::Utf16Le),
            "UTF-16BE" => Some(Self::Utf16Be),
            "ISO-8859-1" => Some(Self::Latin1),
            "US-ASCII" => Some(Self::Ascii),
            _ => None,
        }
    }

    /// Whether this encoding reads two bytes per unit.
    pub(super) const fn is_utf16(&self) -> bool {
        matches!(self, Self::Utf16Le | Self::Utf16Be)
    }
}

/// Decodes a byte stream incrementally, keeping incomplete sequences for the next feed.
pub(super) struct Decoder {
    pub(super) encoding: Encoding,
    pending: Vec<u8>,
    pending_offset: u64,
}

impl Decoder {
    pub(super) const fn new(encoding: Encoding) -> Self {
        Self {
            encoding,
            pending: Vec::new(),
            pending_offset: 0,
        }
    }

    /// Bytes waiting for the rest of a multi-byte sequence.
    pub(super) const fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The error for bytes still pending at the end of the input: expat's UTF-16 scanners
    /// see a lone odd byte as an unfinished token, anything else as a partial character.
    pub(super) const fn pending_error(&self) -> Option<u8> {
        if self.pending.is_empty() {
            None
        } else if self.encoding.is_utf16() && self.pending.len() == 1 {
            Some(super::errors::UNCLOSED_TOKEN)
        } else {
            Some(super::errors::PARTIAL_CHAR)
        }
    }

    /// The stream offset just past the last decoded character.
    pub(super) const fn decoded_end(&self) -> u64 {
        self.pending_offset
    }

    /// Decodes `data`, whose first byte is at stream offset `offset`.
    pub(super) fn feed(
        &mut self,
        data: &[u8],
        offset: u64,
        chars: &mut Vec<char>,
        offsets: &mut Vec<u64>,
    ) {
        let mut input = core::mem::take(&mut self.pending);
        let start = if input.is_empty() {
            offset
        } else {
            self.pending_offset
        };
        input.extend_from_slice(data);
        let mut i = 0;
        while i < input.len() {
            let at = start + i as u64;
            let (decoded, used) = match &self.encoding {
                Encoding::Latin1 => (Some(char::from(input[i])), 1),
                Encoding::Ascii => (input[i].is_ascii().then(|| char::from(input[i])), 1),
                Encoding::Table(table) => (table[usize::from(input[i])], 1),
                Encoding::Utf8 => match utf8(&input[i..]) {
                    Some(result) => result,
                    None => break,
                },
                Encoding::Utf16Le | Encoding::Utf16Be => {
                    let big = matches!(self.encoding, Encoding::Utf16Be);
                    match utf16(&input[i..], big) {
                        Some(result) => result,
                        None => break,
                    }
                }
            };
            chars.push(decoded.unwrap_or(INVALID));
            offsets.push(at);
            i += used;
        }
        self.pending_offset = start + i as u64;
        self.pending = input.split_off(i);
    }
}

/// One UTF-8 character: `None` when more bytes are needed; an invalid lead consumes one byte.
fn utf8(bytes: &[u8]) -> Option<(Option<char>, usize)> {
    let lead = bytes[0];
    let (length, minimum) = match lead {
        0x00..=0x7F => return Some((Some(char::from(lead)), 1)),
        0xC2..=0xDF => (2, 0x80),
        0xE0..=0xEF => (3, 0x800),
        0xF0..=0xF4 => (4, 0x10000),
        _ => {
            cold_path();
            return Some((None, 1));
        }
    };
    let mut value = u32::from(lead) & (0x7F >> length);
    for index in 1..length {
        let &byte = bytes.get(index)?;
        if byte & 0xC0 != 0x80 {
            return Some((None, 1));
        }
        value = (value << 6) | u32::from(byte & 0x3F);
    }
    if value < minimum {
        return Some((None, 1));
    }
    Some((char::from_u32(value), length))
}

/// One UTF-16 character: `None` when more bytes are needed.
fn utf16(bytes: &[u8], big: bool) -> Option<(Option<char>, usize)> {
    let unit = |index: usize| -> Option<u16> {
        let pair = [*bytes.get(index)?, *bytes.get(index + 1)?];
        Some(if big {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        })
    };
    let first = unit(0)?;
    match first {
        0xD800..=0xDBFF => {
            let second = unit(2)?;
            if (0xDC00..=0xDFFF).contains(&second) {
                let value =
                    0x10000 + ((u32::from(first) - 0xD800) << 10) + (u32::from(second) - 0xDC00);
                Some((char::from_u32(value), 4))
            } else {
                Some((None, 2))
            }
        }
        0xDC00..=0xDFFF => Some((None, 2)),
        _ => Some((char::from_u32(u32::from(first)), 2)),
    }
}

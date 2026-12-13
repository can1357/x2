//! The URL Standard's percent-encode sets, UTF-8 percent-encoding and percent-decoding.
//!
//! Each set is a bit; a byte belongs to a set when its bit is in [`TABLE`]. Every set
//! contains the C0 control set, so a byte above `0x7E` is always encoded.

/// The C0 control percent-encode set.
pub(crate) const C0: u8 = 1;
/// The fragment percent-encode set.
pub(crate) const FRAGMENT: u8 = 2;
/// The query percent-encode set.
pub(crate) const QUERY: u8 = 4;
/// The special-query percent-encode set.
pub(crate) const SPECIAL_QUERY: u8 = 8;
/// The path percent-encode set.
pub(crate) const PATH: u8 = 16;
/// The userinfo percent-encode set.
pub(crate) const USERINFO: u8 = 32;
/// The component percent-encode set.
pub(crate) const COMPONENT: u8 = 64;
/// The `application/x-www-form-urlencoded` percent-encode set.
pub(crate) const FORM: u8 = 128;

const fn table() -> [u8; 128] {
    let mut table = [0u8; 128];
    let mut c = 0;
    while c < 128 {
        let b = c as u8;
        let mut sets = 0;
        if b <= 0x1F || b > 0x7E {
            sets = C0 | FRAGMENT | QUERY | SPECIAL_QUERY | PATH | USERINFO | COMPONENT | FORM;
        }
        if matches!(b, b' ' | b'"' | b'<' | b'>' | b'`') {
            sets |= FRAGMENT;
        }
        if matches!(b, b' ' | b'"' | b'#' | b'<' | b'>') {
            sets |= QUERY | SPECIAL_QUERY | PATH | USERINFO | COMPONENT | FORM;
        }
        if b == b'\'' {
            sets |= SPECIAL_QUERY | FORM;
        }
        if matches!(b, b'?' | b'`' | b'{' | b'}' | b'^') {
            sets |= PATH | USERINFO | COMPONENT | FORM;
        }
        if matches!(b, b'/' | b':' | b';' | b'=' | b'@' | b'[' | b'\\' | b']' | b'|') {
            sets |= USERINFO | COMPONENT | FORM;
        }
        if matches!(b, b'$' | b'%' | b'&' | b'+' | b',') {
            sets |= COMPONENT | FORM;
        }
        if matches!(b, b'!' | b'(' | b')' | b'~') {
            sets |= FORM;
        }
        table[c] = sets;
        c += 1;
    }
    table
}

static TABLE: [u8; 128] = table();

/// Whether `byte` is in `set`.
#[inline]
pub(crate) fn encodes(byte: u8, set: u8) -> bool {
    byte >= 0x80 || TABLE[usize::from(byte)] & set != 0
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Calls `push` with each byte of `cp`'s UTF-8 percent-encoding in `set` (a surrogate is
/// encoded as U+FFFD, as a USV string holds it).
#[inline]
pub(crate) fn each_byte(cp: u32, set: u8, mut push: impl FnMut(u8)) {
    if cp < 0x80 {
        let byte = cp as u8;
        if encodes(byte, set) {
            push(b'%');
            push(HEX[usize::from(byte >> 4)]);
            push(HEX[usize::from(byte & 15)]);
        } else {
            push(byte);
        }
        return;
    }
    let scalar = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
    let mut buffer = [0; 4];
    for &byte in scalar.encode_utf8(&mut buffer).as_bytes() {
        push(b'%');
        push(HEX[usize::from(byte >> 4)]);
        push(HEX[usize::from(byte & 15)]);
    }
}

/// Appends the UTF-8 percent-encoding of `cp` in `set` to `out`.
#[inline]
pub(crate) fn code_point(cp: u32, set: u8, out: &mut String) {
    each_byte(cp, set, |byte| out.push(char::from(byte)));
}

/// Appends the UTF-8 percent-encoding of every code point of `input` in `set`; with
/// `space_as_plus`, a space becomes `+` (the form encoding).
pub(crate) fn string(input: &[u32], set: u8, space_as_plus: bool, out: &mut String) {
    for &cp in input {
        if space_as_plus && cp == 0x20 {
            out.push('+');
        } else {
            code_point(cp, set, out);
        }
    }
}

const fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Percent-decodes bytes: `%XX` with two hex digits becomes that byte; other bytes stay.
pub(crate) fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        let byte = input[index];
        if byte == b'%'
            && let (Some(high), Some(low)) = (
                input.get(index + 1).copied().and_then(hex_digit),
                input.get(index + 2).copied().and_then(hex_digit),
            )
        {
            out.push(high << 4 | low);
            index += 3;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    out
}

/// The UTF-8 bytes of the code points `input` (surrogates as U+FFFD).
pub(crate) fn utf8(input: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    for &cp in input {
        if cp < 0x80 {
            out.push(cp as u8);
        } else {
            let scalar = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
            let mut buffer = [0; 4];
            out.extend_from_slice(scalar.encode_utf8(&mut buffer).as_bytes());
        }
    }
    out
}

//! `binascii`: conversions between binary data and ASCII encodings, and two checksums.
//!
//! Base64, base32, Ascii85, base85, hex, uuencode and quoted-printable codecs plus CRC-32
//! and CRC-CCITT, with CPython 3.15's exact acceptance rules and error messages
//! (`Modules/binascii.c`): custom alphabets, padding control, ignored characters, canonical
//! checks and line wrapping.

use abi::Value;
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, buffer,
    bytes, call, container, dict, int, intern, number, string, tuple,
};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};

/// Registry identity of `binascii.Error` (a `ValueError` subclass).
pub static ERROR_TYPE: TypeKey = TypeKey::new("binascii.Error");
/// Registry identity of `binascii.Incomplete` (an `Exception` subclass).
pub static INCOMPLETE_TYPE: TypeKey = TypeKey::new("binascii.Incomplete");

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URLSAFE_BASE64: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const CRYPT: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const UU: &[u8; 64] = b" !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_";
const BINHEX: &[u8; 64] = b"!\"#$%&'()*+,-012345689@ABCDEFGHIJKLMNPQRSTUVXYZ[`abcdefhijklmpqr";
const BASE85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
const ASCII85: &[u8; 85] =
    b"!\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstu";
const Z85: &[u8; 85] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";
const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const BASE32HEX: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const QP_LINE: usize = 76;
const PAD: u8 = b'=';

/// The module constants: `(name, alphabet)`.
const ALPHABETS: [(&str, &[u8]); 10] = [
    ("BASE64_ALPHABET", BASE64),
    ("URLSAFE_BASE64_ALPHABET", URLSAFE_BASE64),
    ("CRYPT_ALPHABET", CRYPT),
    ("UU_ALPHABET", UU),
    ("BINHEX_ALPHABET", BINHEX),
    ("BASE85_ALPHABET", BASE85),
    ("ASCII85_ALPHABET", ASCII85),
    ("Z85_ALPHABET", Z85),
    ("BASE32_ALPHABET", BASE32),
    ("BASE32HEX_ALPHABET", BASE32HEX),
];

/// `0x00000000` and `0x20202020`, the groups Ascii85 writes as `z` and `y`.
const A85_Z: u32 = 0;
const A85_Y: u32 = 0x2020_2020;
/// `85**0` through `85**4`, for the canonical checks of partial groups.
const POW85: [u32; 5] = [1, 85, 7225, 614_125, 52_200_625];

/// A decoding table: the index of each byte in `alphabet` (the last occurrence wins),
/// `alphabet.len()` for the padding character, 255 elsewhere (`get_reverse_table`).
fn reverse_table(alphabet: &[u8], pad: Option<u8>) -> [u8; 256] {
    let mut table = [u8::MAX; 256];
    for (index, &byte) in alphabet.iter().enumerate() {
        table[usize::from(byte)] = index as u8;
    }
    if let Some(pad) = pad {
        table[usize::from(pad)] = alphabet.len() as u8;
    }
    table
}

fn error(rt: &mut Rt, message: impl Into<String>) -> Raised {
    // SAFETY: native functions run on the runtime embedded in a `VmThread`.
    let vm = unsafe { VmThread::from_rt(rt) };
    let class = vm
        .registered_type(&ERROR_TYPE)
        .expect("binascii initialized");
    vm.rt.raise_class(class, message.into())
}

/// Data for the `a2b_*` functions: an ASCII-only `str` or any bytes-like object.
fn ascii_data(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    if let Some(text) = Gc::<Str>::downcast(value) {
        let mut data = Vec::with_capacity(string::len(text));
        for point in string::code_points(text) {
            if point > 0x7f {
                return Err(rt.raise(
                    Exc::ValueError,
                    "string argument should contain only ASCII characters",
                ));
            }
            data.push(point as u8);
        }
        return Ok(data);
    }
    match buffer::to_vec(rt, value) {
        Ok(data) => Ok(data),
        Err(raised) => {
            if !rt.catch(Exc::TypeError) {
                return Err(raised);
            }
            Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument should be bytes, buffer or ASCII string, not '{}'",
                    rt.type_name(value)
                ),
            ))
        }
    }
}

/// Data for the `b2a_*` functions and checksums: any bytes-like object.
fn binary_data(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    buffer::to_vec(rt, value)
}

/// Whether `byte` is one of the characters to skip (`ignorechar`).
fn ignored(ignore: Option<&[u8]>, byte: u8) -> bool {
    ignore.is_some_and(|set| set.contains(&byte))
}

/// Inserts a newline after every `width` bytes of `data` (`wraplines`).
fn wrap_lines(data: Vec<u8>, width: usize) -> Vec<u8> {
    if width == 0 || data.len() <= width {
        return data;
    }
    let mut out = Vec::with_capacity(data.len() + (data.len() - 1) / width);
    for (index, chunk) in data.chunks(width).enumerate() {
        if index != 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(chunk);
    }
    out
}

/// `a2b_base64`'s options once the arguments are converted.
struct Base64Decode<'a> {
    strict: bool,
    padded: bool,
    table: &'a [u8; 256],
    /// The characters to skip, only in strict mode and only when non-empty.
    ignore: Option<&'a [u8]>,
    canonical: bool,
}

/// Base64 decoding (`binascii_a2b_base64_impl`); `Err` carries the `binascii.Error` message.
fn decode_base64(data: &[u8], options: &Base64Decode<'_>) -> Result<Vec<u8>, String> {
    let ignore = options.ignore;
    let mut out = Vec::with_capacity(data.len().div_ceil(4) * 3);
    let mut quad = 0_usize;
    let mut left = 0_u8;
    let mut pads = 0_usize;
    for &byte in data {
        if options.padded && byte == PAD {
            pads += 1;
            if quad >= 2 && quad + pads <= 4 {
                continue;
            }
            // RFC 4648 section 3.3: misplaced or excess padding may be ignored.
            if !options.strict || ignored(ignore, PAD) {
                continue;
            }
            if quad == 1 {
                break;
            }
            return Err(if quad == 0 && out.is_empty() {
                "Leading padding not allowed".into()
            } else {
                "Excess padding not allowed".into()
            });
        }
        let value = options.table[usize::from(byte)];
        if value >= 64 {
            if options.strict && !ignored(ignore, byte) {
                return Err(if byte == PAD {
                    "Padding not allowed".into()
                } else {
                    "Only base64 data is allowed".into()
                });
            }
            continue;
        }
        if pads != 0 && options.strict && !ignored(ignore, PAD) {
            return Err(if quad + pads == 4 {
                "Excess data after padding".into()
            } else {
                "Discontinuous padding not allowed".into()
            });
        }
        pads = 0;
        match quad {
            0 => {
                left = value;
                quad = 1;
            }
            1 => {
                out.push((left << 2) | (value >> 4));
                left = value & 0x0f;
                quad = 2;
            }
            2 => {
                out.push((left << 4) | (value >> 2));
                left = value & 0x03;
                quad = 3;
            }
            _ => {
                out.push((left << 6) | value);
                left = 0;
                quad = 0;
            }
        }
    }
    if quad == 1 {
        return Err(format!(
            "Invalid base64-encoded string: number of data characters ({}) cannot be 1 more than a multiple of 4",
            out.len() / 3 * 4 + 1
        ));
    }
    if options.padded && quad != 0 && quad + pads < 4 {
        return Err("Incorrect padding".into());
    }
    // RFC 4648 section 3.5: decoders may reject non-zero padding bits.
    if options.canonical && left != 0 {
        return Err("Non-zero padding bits".into());
    }
    Ok(out)
}

/// Base64 encoding (`binascii_b2a_base64_impl`), wrapped every `wrapcol` columns (rounded
/// to whole groups) and newline-terminated when `newline`.
fn encode_base64(
    data: &[u8],
    table: &[u8],
    padded: bool,
    wrapcol: usize,
    newline: bool,
) -> Vec<u8> {
    let symbol = |value: u32| table[(value & 0x3f) as usize];
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4 + 1);
    let (chunks, rest) = data.as_chunks::<3>();
    for &[a, b, c] in chunks {
        let combined = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
        out.extend_from_slice(&[
            symbol(combined >> 18),
            symbol(combined >> 12),
            symbol(combined >> 6),
            symbol(combined),
        ]);
    }
    let pads = match *rest {
        [a] => {
            let value = u32::from(a);
            out.extend_from_slice(&[symbol(value >> 2), symbol(value << 4)]);
            2
        }
        [a, b] => {
            let value = (u32::from(a) << 8) | u32::from(b);
            out.extend_from_slice(&[symbol(value >> 10), symbol(value >> 4), symbol(value << 2)]);
            1
        }
        _ => 0,
    };
    if padded {
        out.extend(core::iter::repeat_n(PAD, pads));
    }
    if wrapcol != 0 && !out.is_empty() {
        out = wrap_lines(out, if wrapcol < 4 { 4 } else { wrapcol / 4 * 4 });
    }
    if newline {
        out.push(b'\n');
    }
    out
}

/// Base32 decoding (`binascii_a2b_base32_impl`).
fn decode_base32(
    data: &[u8],
    padded: bool,
    table: &[u8; 256],
    ignore: Option<&[u8]>,
    canonical: bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(data.len().div_ceil(8) * 5);
    let mut octa = 0_usize;
    let mut left = 0_u8;
    let mut pads = 0_usize;
    for &byte in data {
        if padded && byte == PAD {
            pads += 1;
            if matches!(octa, 2 | 4 | 5 | 7) && octa + pads <= 8 {
                continue;
            }
            // RFC 4648 section 3.3: misplaced or excess padding may be ignored.
            if ignored(ignore, PAD) {
                continue;
            }
            if matches!(octa, 1 | 3 | 6) {
                break;
            }
            return Err(if octa == 0 && out.is_empty() {
                "Leading padding not allowed".into()
            } else {
                "Excess padding not allowed".into()
            });
        }
        let value = table[usize::from(byte)];
        if value >= 32 {
            if !ignored(ignore, byte) {
                return Err(if byte == PAD {
                    "Padding not allowed".into()
                } else {
                    "Only base32 data is allowed".into()
                });
            }
            continue;
        }
        if pads != 0 && !ignored(ignore, PAD) {
            return Err(if octa + pads == 8 {
                "Excess data after padding".into()
            } else {
                "Discontinuous padding not allowed".into()
            });
        }
        match octa {
            0 => left = value,
            1 => {
                out.push((left << 3) | (value >> 2));
                left = value & 0x03;
            }
            2 | 5 => left = (left << 5) | value,
            3 => {
                out.push((left << 1) | (value >> 4));
                left = value & 0x0f;
            }
            4 => {
                out.push((left << 4) | (value >> 1));
                left = value & 0x01;
            }
            6 => {
                out.push((left << 2) | (value >> 3));
                left = value & 0x07;
            }
            _ => {
                out.push((left << 5) | value);
                left = 0;
                // A complete group restarts the scan, padding count included.
                pads = 0;
            }
        }
        octa = (octa + 1) % 8;
    }
    if matches!(octa, 1 | 3 | 6) {
        return Err(format!(
            "Invalid base32-encoded string: number of data characters ({}) cannot be 1, 3, or 6 more than a multiple of 8",
            out.len() / 5 * 8 + octa
        ));
    }
    if padded && octa != 0 && octa + pads < 8 {
        return Err("Incorrect padding".into());
    }
    if canonical && left != 0 {
        return Err("Non-zero padding bits".into());
    }
    Ok(out)
}

/// Base32 encoding (`binascii_b2a_base32_impl`).
fn encode_base32(data: &[u8], table: &[u8], padded: bool, wrapcol: usize) -> Vec<u8> {
    let symbol = |value: u64| table[(value & 0x1f) as usize];
    let mut out = Vec::with_capacity(data.len().div_ceil(5) * 8);
    let (chunks, rest) = data.as_chunks::<5>();
    for chunk in chunks {
        let combined = chunk
            .iter()
            .fold(0_u64, |value, &byte| (value << 8) | u64::from(byte));
        for shift in [35, 30, 25, 20, 15, 10, 5, 0] {
            out.push(symbol(combined >> shift));
        }
    }
    if !rest.is_empty() {
        let value = rest
            .iter()
            .fold(0_u64, |value, &byte| (value << 8) | u64::from(byte));
        // The remaining bits, left-aligned to whole 5-bit symbols.
        let (symbols, pads) = match rest.len() {
            1 => (2, 6),
            2 => (4, 4),
            3 => (5, 3),
            _ => (7, 1),
        };
        let bits = rest.len() * 8;
        let aligned = value << (symbols * 5 - bits);
        for index in (0..symbols).rev() {
            out.push(symbol(aligned >> (index * 5)));
        }
        if padded {
            out.extend(core::iter::repeat_n(PAD, pads));
        }
    }
    if wrapcol != 0 && !out.is_empty() {
        out = wrap_lines(out, if wrapcol < 8 { 8 } else { wrapcol / 8 * 8 });
    }
    out
}

/// Whether the fifth digit `digit` overflows the 32-bit group `value * 85 + digit`.
fn overflows(value: u32, digit: u8) -> bool {
    value
        .checked_mul(85)
        .and_then(|value| value.checked_add(u32::from(digit)))
        .is_none()
}

/// Whether a final group decoded from `real` characters (2 to 4) is the unique encoding
/// of its bytes: the decoder pads with the largest digit, the encoder with zero bytes.
const fn canonical_partial(value: u32, real: usize) -> bool {
    let missing = 4 - (real - 1);
    let top = (value >> (missing * 8)) << (missing * 8);
    top / POW85[missing] == value / POW85[missing]
}

/// Ascii85 decoding (`binascii_a2b_ascii85_impl`).
fn decode_ascii85(
    data: &[u8],
    foldspaces: bool,
    adobe: bool,
    ignore: &[u8],
    canonical: bool,
) -> Result<Vec<u8>, String> {
    let mut data = data;
    if adobe {
        let [rest @ .., b'~', b'>'] = data else {
            return Err("Ascii85 encoded byte sequences must end with b'~>'".into());
        };
        data = rest;
        if let [b'<', b'~', rest @ ..] = data {
            data = rest;
        }
    }
    let table = reverse_table(ASCII85, None);
    let mut out = Vec::with_capacity(data.len().div_ceil(5) * 4);
    let mut value = 0_u32;
    let mut group = 0_usize;
    // Real characters in the current group (`z`/`y` count as a whole group).
    let mut real = 0_usize;
    let mut from_z = false;
    let mut index = 0;
    while index < data.len() || group != 0 {
        let input = data.get(index).copied();
        index += 1;
        let digit = input.map_or(84, |byte| table[usize::from(byte)]);
        if digit < 85 {
            if group == 4 && overflows(value, digit) {
                return Err("Ascii85 overflow".into());
            }
            value = value * 85 + u32::from(digit);
            group += 1;
            if input.is_some() {
                real += 1;
            }
        } else {
            let byte = input.expect("padding digits are valid");
            if (byte == b'y' && foldspaces) || byte == b'z' {
                if group != 0 {
                    return Err(format!("'{}' inside Ascii85 5-tuple", char::from(byte)));
                }
                value = if byte == b'y' { A85_Y } else { A85_Z };
                from_z = byte == b'z';
                group = 5;
                real = 5;
            } else if !ignore.contains(&byte) {
                return Err(format!("Non-Ascii85 digit found: {}", char::from(byte)));
            }
        }
        if group != 5 {
            continue;
        }
        let chunk = if real == 5 { 4 } else { real - 1 };
        // A final 5-tuple of one character encodes nothing: always an error.
        if chunk == 0 {
            return Err("Incomplete Ascii85 group".into());
        }
        out.extend_from_slice(&value.to_be_bytes()[..chunk]);
        if canonical {
            if chunk == 4 && value == 0 && !from_z {
                return Err("Non-canonical encoding, use 'z' for all-zero groups".into());
            }
            if chunk < 4 && !canonical_partial(value, real) {
                return Err("Non-zero padding bits".into());
            }
        }
        from_z = false;
        group = 0;
        real = 0;
        value = 0;
    }
    Ok(out)
}

/// Ascii85 encoding (`binascii_b2a_ascii85_impl`).
fn encode_ascii85(
    data: &[u8],
    foldspaces: bool,
    wrapcol: usize,
    pad: bool,
    adobe: bool,
) -> Vec<u8> {
    let wrapcol = if adobe && wrapcol == 1 { 2 } else { wrapcol };
    let mut out = Vec::with_capacity(data.len().div_ceil(4) * 5 + 4);
    if adobe {
        out.extend_from_slice(b"<~");
    }
    let (chunks, rest) = data.as_chunks::<4>();
    for &chunk in chunks {
        let value = u32::from_be_bytes(chunk);
        if value == A85_Z {
            out.push(b'z');
        } else if foldspaces && value == A85_Y {
            out.push(b'y');
        } else {
            push_base85(&mut out, value, ASCII85, 5);
        }
    }
    if !rest.is_empty() {
        let mut word = [0_u8; 4];
        word[..rest.len()].copy_from_slice(rest);
        let value = u32::from_be_bytes(word);
        if pad && value == A85_Z {
            out.push(b'z');
        } else {
            push_base85(
                &mut out,
                value,
                ASCII85,
                if pad { 5 } else { rest.len() + 1 },
            );
        }
    }
    if adobe {
        out.extend_from_slice(b"~>");
    }
    // CPython wraps whenever its size estimate is non-zero: any data, or the Adobe frame.
    if wrapcol != 0 && (adobe || !data.is_empty()) {
        out = wrap_lines(out, wrapcol);
        let length = out.len();
        // A line break inside the final `~>` moves before it.
        if adobe && length >= 3 && out[length - 2] == b'\n' {
            out[length - 3] = b'\n';
            out[length - 2] = b'~';
        }
    }
    out
}

/// Appends the first `count` of the five base-85 digits of `value`.
fn push_base85(out: &mut Vec<u8>, mut value: u32, table: &[u8], count: usize) {
    let mut digits = [0_u8; 5];
    for digit in digits.iter_mut().rev() {
        *digit = table[(value % 85) as usize];
        value /= 85;
    }
    out.extend_from_slice(&digits[..count]);
}

/// Base85 decoding (`binascii_a2b_base85_impl`).
fn decode_base85(
    data: &[u8],
    table: &[u8; 256],
    ignore: &[u8],
    canonical: bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(data.len().div_ceil(5) * 4);
    let mut value = 0_u32;
    let mut group = 0_usize;
    let mut real = 0_usize;
    let mut index = 0;
    while index < data.len() || group != 0 {
        let input = data.get(index).copied();
        let digit = input.map_or(84, |byte| table[usize::from(byte)]);
        if digit < 85 {
            if group == 4 && overflows(value, digit) {
                return Err(format!(
                    "Base85 overflow in hunk starting at byte {}",
                    index / 5 * 5
                ));
            }
            value = value * 85 + u32::from(digit);
            group += 1;
            if input.is_some() {
                real += 1;
            }
        } else {
            let byte = input.expect("padding digits are valid");
            if !ignore.contains(&byte) {
                return Err(format!("bad Base85 character at position {index}"));
            }
        }
        index += 1;
        if group != 5 {
            continue;
        }
        let chunk = if real == 5 { 4 } else { real - 1 };
        // A final group of one character encodes nothing: always an error.
        if chunk == 0 {
            return Err("Incomplete Base85 group".into());
        }
        out.extend_from_slice(&value.to_be_bytes()[..chunk]);
        if canonical && chunk < 4 && !canonical_partial(value, real) {
            return Err("Non-zero padding bits".into());
        }
        group = 0;
        real = 0;
        value = 0;
    }
    Ok(out)
}

/// Base85 encoding (`binascii_b2a_base85_impl`).
fn encode_base85(data: &[u8], table: &[u8], pad: bool, wrapcol: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().div_ceil(4) * 5);
    let (chunks, rest) = data.as_chunks::<4>();
    for &chunk in chunks {
        push_base85(&mut out, u32::from_be_bytes(chunk), table, 5);
    }
    if !rest.is_empty() {
        let mut word = [0_u8; 4];
        word[..rest.len()].copy_from_slice(rest);
        let count = if pad { 5 } else { rest.len() + 1 };
        push_base85(&mut out, u32::from_be_bytes(word), table, count);
    }
    if wrapcol != 0 && !out.is_empty() {
        out = wrap_lines(out, if wrapcol < 5 { 5 } else { wrapcol / 5 * 5 });
    }
    out
}

fn decode_uu(data: &[u8]) -> Result<Vec<u8>, &'static str> {
    let Some((&first, rest)) = data.split_first() else {
        return Err("Missing length byte");
    };
    let mut remaining = (first.wrapping_sub(b' ') & 0x3f) as usize;
    let mut out = Vec::with_capacity(remaining);
    let mut left = 0u32;
    let mut bits = 0;
    let mut index = 0;
    while remaining > 0 {
        let byte = rest.get(index).copied();
        let value = match byte {
            None | Some(b'\n' | b'\r') => 0,
            Some(byte) if !(b' '..=b' ' + 64).contains(&byte) => return Err("Illegal char"),
            Some(byte) => u32::from((byte - b' ') & 0x3f),
        };
        left = (left << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((left >> bits) as u8);
            left &= (1 << bits) - 1;
            remaining -= 1;
        }
        index += 1;
    }
    for &byte in rest.iter().skip(index) {
        if !matches!(byte, b' ' | b'`' | b'\n' | b'\r') {
            return Err("Trailing garbage");
        }
    }
    Ok(out)
}

fn encode_uu(data: &[u8], backtick: bool) -> Vec<u8> {
    let symbol = |value: u32| {
        if backtick && value == 0 {
            b'`'
        } else {
            value as u8 + b' '
        }
    };
    let mut out = Vec::with_capacity(2 + data.len().div_ceil(3) * 4);
    out.push(if backtick && data.is_empty() {
        b'`'
    } else {
        b' ' + data.len() as u8
    });
    let mut left = 0u32;
    let mut bits = 0;
    let mut index = 0;
    while index < data.len() || bits != 0 {
        left = (left << 8) | u32::from(data.get(index).copied().unwrap_or(0));
        bits += 8;
        while bits >= 6 {
            out.push(symbol((left >> (bits - 6)) & 0x3f));
            bits -= 6;
        }
        left &= (1 << bits) - 1;
        index += 1;
    }
    out.push(b'\n');
    out
}

fn decode_qp(data: &[u8], header: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut index = 0;
    while index < data.len() {
        let byte = data[index];
        if byte == b'=' {
            index += 1;
            let Some(&next) = data.get(index) else { break };
            if next == b'\n' || next == b'\r' {
                if next != b'\n' {
                    while index < data.len() && data[index] != b'\n' {
                        index += 1;
                    }
                }
                if index < data.len() {
                    index += 1;
                }
            } else if next == b'=' {
                out.push(b'=');
                index += 1;
            } else if let Some(&low) = data.get(index + 1)
                && let (Some(high), Some(low)) =
                    ((next as char).to_digit(16), (low as char).to_digit(16))
            {
                out.push((high << 4 | low) as u8);
                index += 2;
            } else {
                out.push(b'=');
            }
        } else if header && byte == b'_' {
            out.push(b' ');
            index += 1;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    out
}

fn encode_qp(data: &[u8], quotetabs: bool, istext: bool, header: bool) -> Vec<u8> {
    let crlf = data
        .iter()
        .position(|&byte| byte == b'\n')
        .is_some_and(|at| at > 0 && data[at - 1] == b'\r');
    let mut out = Vec::with_capacity(data.len() * 3);
    let soft_break = |out: &mut Vec<u8>| {
        out.push(b'=');
        if crlf {
            out.push(b'\r');
        }
        out.push(b'\n');
    };
    let hex = |out: &mut Vec<u8>, byte: u8| {
        out.extend_from_slice(&[
            HEX_UPPER[usize::from(byte >> 4)],
            HEX_UPPER[usize::from(byte & 15)],
        ]);
    };
    let mut line = 0;
    let mut index = 0;
    let len = data.len();
    while index < len {
        let byte = data[index];
        let next = data.get(index + 1).copied();
        let quote = byte > 126
            || byte == b'='
            || (header && byte == b'_')
            || (byte == b'.' && line == 0 && matches!(next, None | Some(b'\n' | b'\r' | 0)))
            || (!istext && matches!(byte, b'\r' | b'\n'))
            || (matches!(byte, b'\t' | b' ') && next.is_none())
            || (byte < 33
                && byte != b'\r'
                && byte != b'\n'
                && (quotetabs || (byte != b'\t' && byte != b' ')));
        if quote {
            if line + 3 >= QP_LINE {
                soft_break(&mut out);
                line = 0;
            }
            out.push(b'=');
            hex(&mut out, byte);
            index += 1;
            line += 3;
        } else if istext && (byte == b'\n' || (byte == b'\r' && next == Some(b'\n'))) {
            line = 0;
            if let Some(&last) = out.last()
                && (last == b' ' || last == b'\t')
            {
                let at = out.len() - 1;
                out[at] = b'=';
                hex(&mut out, last);
            }
            if crlf {
                out.push(b'\r');
            }
            out.push(b'\n');
            index += if byte == b'\r' { 2 } else { 1 };
        } else {
            if next.is_some() && next != Some(b'\n') && line + 1 >= QP_LINE {
                soft_break(&mut out);
                line = 0;
            }
            line += 1;
            out.push(if header && byte == b' ' { b'_' } else { byte });
            index += 1;
        }
    }
    out
}

/// Hex decoding (`binascii_a2b_hex_impl`): a non-hex character that is not ignored fails
/// at once, an odd digit count at the end.
fn decode_hex(data: &[u8], ignore: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut high = None;
    for &byte in data {
        let Some(digit) = (byte as char).to_digit(16) else {
            if !ignore.contains(&byte) {
                return Err("Non-hexadecimal digit found");
            }
            continue;
        };
        match high.take() {
            None => high = Some(digit),
            Some(value) => out.push((value << 4 | digit) as u8),
        }
    }
    if high.is_some() {
        return Err("Odd number of hexadecimal digits");
    }
    Ok(out)
}

/// Lower-case hex of `data` with `sep` every `|per|` bytes, counted from the right when
/// `per > 0` and from the left when `per < 0` (CPython's `_Py_strhex`).
pub fn encode_hex(data: &[u8], sep: Option<u8>, per: isize) -> Vec<u8> {
    let group = per.unsigned_abs();
    let Some(sep) = sep.filter(|_| group != 0 && !data.is_empty()) else {
        let mut out = Vec::with_capacity(data.len() * 2);
        for &byte in data {
            out.extend_from_slice(&[
                HEX_LOWER[usize::from(byte >> 4)],
                HEX_LOWER[usize::from(byte & 15)],
            ]);
        }
        return out;
    };
    let mut out = Vec::with_capacity(data.len() * 3);
    let len = data.len();
    for (index, &byte) in data.iter().enumerate() {
        let boundary = if per > 0 {
            index != 0 && (len - index).is_multiple_of(group)
        } else {
            index != 0 && index.is_multiple_of(group)
        };
        if boundary {
            out.push(sep);
        }
        out.extend_from_slice(&[
            HEX_LOWER[usize::from(byte >> 4)],
            HEX_LOWER[usize::from(byte & 15)],
        ]);
    }
    out
}

/// The CRC-32 of `data` continuing from `crc` (zlib's polynomial; `crc32(b"") == 0`).
pub fn crc32(data: &[u8], crc: u32) -> u32 {
    static TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut index = 0;
        while index < 256 {
            let mut value = index as u32;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 1 != 0 {
                    0xedb8_8320 ^ (value >> 1)
                } else {
                    value >> 1
                };
                bit += 1;
            }
            table[index] = value;
            index += 1;
        }
        table
    };
    let mut crc = !crc;
    for &byte in data {
        crc = TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

fn crc_hqx_update(data: &[u8], crc: u32) -> u32 {
    let mut crc = crc & 0xffff;
    for &byte in data {
        crc ^= u32::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
        crc &= 0xffff;
    }
    crc
}

fn to_bytes(rt: &mut Rt, result: Result<Vec<u8>, impl Into<String>>) -> PyResult<Value> {
    match result {
        Ok(data) => bytes::from_bytes(rt, &data),
        Err(message) => Err(error(rt, message)),
    }
}

fn a2b_uu(rt: &mut Rt, _: Value, data: Value) -> PyResult<Value> {
    let data = ascii_data(rt, data)?;
    to_bytes(rt, decode_uu(&data))
}

static B2A_UU: Signature = Signature {
    name: "b2a_uu",
    qualified: "binascii.b2a_uu",
    params: &["data", "backtick"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn b2a_uu(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, backtick] = clinic::bind(rt, &B2A_UU, args, names)?;
    let data = binary_data(rt, data)?;
    let backtick = clinic::flag(rt, backtick, false)?;
    if data.len() > 45 {
        return Err(error(rt, "At most 45 bytes at once"));
    }
    bytes::from_bytes(rt, &encode_uu(&data, backtick))
}

/// The bytes of an `alphabet` argument of a decoder: an exact `bytes` (or subclass), as
/// Argument Clinic's `PyBytesObject` converter requires.
fn alphabet_bytes(rt: &mut Rt, function: &str, value: Value) -> PyResult<Option<Vec<u8>>> {
    if value.is_missing() {
        return Ok(None);
    }
    if !rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) {
        let name = if value.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(value).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("{function}() argument 'alphabet' must be bytes, not {name}"),
        ));
    }
    buffer::to_vec(rt, value).map(Some)
}

/// An optional bytes-like argument (`Py_buffer`); `None` when absent.
fn optional_buffer(rt: &mut Rt, value: Value) -> PyResult<Option<Vec<u8>>> {
    if value.is_missing() {
        Ok(None)
    } else {
        binary_data(rt, value).map(Some)
    }
}

/// A clinic `size_t` parameter: `__index__`, then the unsigned range.
fn size_t(rt: &mut Rt, value: Value, default: usize) -> PyResult<usize> {
    if value.is_missing() {
        return Ok(default);
    }
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    let wide = int::to_i64(value)
        .map(|small| small as u64)
        .or_else(|| int::with_big(value, |big| u64::try_from(big).ok()));
    wide.and_then(|wide| usize::try_from(wide).ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "Python int too large for C size_t"))
}

/// A decoding table for an optional custom alphabet of `size` bytes.
fn decoding_table(
    rt: &mut Rt,
    alphabet: Option<&[u8]>,
    default: &[u8],
    pad: Option<u8>,
) -> PyResult<[u8; 256]> {
    match alphabet {
        Some(alphabet) if alphabet.len() != default.len() => Err(rt.raise(
            Exc::ValueError,
            format!("alphabet must have length {}", default.len()),
        )),
        Some(alphabet) => Ok(reverse_table(alphabet, pad)),
        None => Ok(reverse_table(default, pad)),
    }
}

/// The encoding table of an optional custom alphabet of `default.len()` bytes.
fn encoding_table<'a>(
    rt: &mut Rt,
    alphabet: Option<&'a [u8]>,
    default: &'a [u8],
) -> PyResult<&'a [u8]> {
    match alphabet {
        Some(alphabet) if alphabet.len() != default.len() => Err(rt.raise(
            Exc::ValueError,
            format!("alphabet must have length {}", default.len()),
        )),
        Some(alphabet) => Ok(alphabet),
        None => Ok(default),
    }
}

static A2B_BASE64: Signature = Signature {
    name: "a2b_base64",
    qualified: "binascii.a2b_base64",
    params: &[
        "data",
        "strict_mode",
        "padded",
        "alphabet",
        "ignorechars",
        "canonical",
    ],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn a2b_base64(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, strict, padded, alphabet, ignorechars, canonical] =
        clinic::bind(rt, &A2B_BASE64, args, names)?;
    let data = ascii_data(rt, data)?;
    let strict = if strict.is_missing() {
        None
    } else {
        Some(clinic::flag(rt, strict, false)?)
    };
    let padded = clinic::flag(rt, padded, true)?;
    let alphabet = alphabet_bytes(rt, "a2b_base64", alphabet)?;
    let ignorechars = optional_buffer(rt, ignorechars)?;
    let canonical = clinic::flag(rt, canonical, false)?;
    // Strict by default exactly when `ignorechars` is given; only strict mode ignores.
    let strict = strict.unwrap_or_else(|| ignorechars.is_some());
    let ignore = ignorechars
        .as_deref()
        .filter(|set| strict && !set.is_empty());
    let table = decoding_table(rt, alphabet.as_deref(), BASE64, Some(PAD))?;
    let options = Base64Decode {
        strict,
        padded,
        table: &table,
        ignore,
        canonical,
    };
    to_bytes(rt, decode_base64(&data, &options))
}

static B2A_BASE64: Signature = Signature {
    name: "b2a_base64",
    qualified: "binascii.b2a_base64",
    params: &["data", "padded", "wrapcol", "newline", "alphabet"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn b2a_base64(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, padded, wrapcol, newline, alphabet] = clinic::bind(rt, &B2A_BASE64, args, names)?;
    let data = binary_data(rt, data)?;
    let padded = clinic::flag(rt, padded, true)?;
    let wrapcol = size_t(rt, wrapcol, 0)?;
    let newline = clinic::flag(rt, newline, true)?;
    let alphabet = optional_buffer(rt, alphabet)?;
    let table = encoding_table(rt, alphabet.as_deref(), BASE64)?;
    bytes::from_bytes(rt, &encode_base64(&data, table, padded, wrapcol, newline))
}

static A2B_BASE32: Signature = Signature {
    name: "a2b_base32",
    qualified: "binascii.a2b_base32",
    params: &["data", "padded", "alphabet", "ignorechars", "canonical"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn a2b_base32(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, padded, alphabet, ignorechars, canonical] =
        clinic::bind(rt, &A2B_BASE32, args, names)?;
    let data = ascii_data(rt, data)?;
    let padded = clinic::flag(rt, padded, true)?;
    let alphabet = alphabet_bytes(rt, "a2b_base32", alphabet)?;
    let ignorechars = optional_buffer(rt, ignorechars)?.unwrap_or_default();
    let canonical = clinic::flag(rt, canonical, false)?;
    let table = decoding_table(rt, alphabet.as_deref(), BASE32, Some(PAD))?;
    let ignore = Some(ignorechars.as_slice()).filter(|set| !set.is_empty());
    to_bytes(rt, decode_base32(&data, padded, &table, ignore, canonical))
}

static B2A_BASE32: Signature = Signature {
    name: "b2a_base32",
    qualified: "binascii.b2a_base32",
    params: &["data", "padded", "wrapcol", "alphabet"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn b2a_base32(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, padded, wrapcol, alphabet] = clinic::bind(rt, &B2A_BASE32, args, names)?;
    let data = binary_data(rt, data)?;
    let padded = clinic::flag(rt, padded, true)?;
    let wrapcol = size_t(rt, wrapcol, 0)?;
    let alphabet = optional_buffer(rt, alphabet)?;
    let table = encoding_table(rt, alphabet.as_deref(), BASE32)?;
    bytes::from_bytes(rt, &encode_base32(&data, table, padded, wrapcol))
}

static A2B_ASCII85: Signature = Signature {
    name: "a2b_ascii85",
    qualified: "binascii.a2b_ascii85",
    params: &["data", "foldspaces", "adobe", "ignorechars", "canonical"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn a2b_ascii85(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, foldspaces, adobe, ignorechars, canonical] =
        clinic::bind(rt, &A2B_ASCII85, args, names)?;
    let data = ascii_data(rt, data)?;
    let foldspaces = clinic::flag(rt, foldspaces, false)?;
    let adobe = clinic::flag(rt, adobe, false)?;
    let ignorechars = optional_buffer(rt, ignorechars)?.unwrap_or_default();
    let canonical = clinic::flag(rt, canonical, false)?;
    to_bytes(
        rt,
        decode_ascii85(&data, foldspaces, adobe, &ignorechars, canonical),
    )
}

static B2A_ASCII85: Signature = Signature {
    name: "b2a_ascii85",
    qualified: "binascii.b2a_ascii85",
    params: &["data", "foldspaces", "wrapcol", "pad", "adobe"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn b2a_ascii85(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, foldspaces, wrapcol, pad, adobe] = clinic::bind(rt, &B2A_ASCII85, args, names)?;
    let data = binary_data(rt, data)?;
    let foldspaces = clinic::flag(rt, foldspaces, false)?;
    let wrapcol = size_t(rt, wrapcol, 0)?;
    let pad = clinic::flag(rt, pad, false)?;
    let adobe = clinic::flag(rt, adobe, false)?;
    bytes::from_bytes(rt, &encode_ascii85(&data, foldspaces, wrapcol, pad, adobe))
}

static A2B_BASE85: Signature = Signature {
    name: "a2b_base85",
    qualified: "binascii.a2b_base85",
    params: &["data", "alphabet", "ignorechars", "canonical"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn a2b_base85(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, alphabet, ignorechars, canonical] = clinic::bind(rt, &A2B_BASE85, args, names)?;
    let data = ascii_data(rt, data)?;
    let alphabet = alphabet_bytes(rt, "a2b_base85", alphabet)?;
    let ignorechars = optional_buffer(rt, ignorechars)?.unwrap_or_default();
    let canonical = clinic::flag(rt, canonical, false)?;
    let table = decoding_table(rt, alphabet.as_deref(), BASE85, None)?;
    to_bytes(rt, decode_base85(&data, &table, &ignorechars, canonical))
}

static B2A_BASE85: Signature = Signature {
    name: "b2a_base85",
    qualified: "binascii.b2a_base85",
    params: &["data", "pad", "wrapcol", "alphabet"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn b2a_base85(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, pad, wrapcol, alphabet] = clinic::bind(rt, &B2A_BASE85, args, names)?;
    let data = binary_data(rt, data)?;
    let pad = clinic::flag(rt, pad, false)?;
    let wrapcol = size_t(rt, wrapcol, 0)?;
    let alphabet = optional_buffer(rt, alphabet)?;
    let table = encoding_table(rt, alphabet.as_deref(), BASE85)?;
    bytes::from_bytes(rt, &encode_base85(&data, table, pad, wrapcol))
}

static A2B_QP: Signature = Signature {
    name: "a2b_qp",
    qualified: "binascii.a2b_qp",
    params: &["data", "header"],
    positional_only: 0,
    positional: 2,
    required: 1,
};

fn a2b_qp(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, header] = clinic::bind(rt, &A2B_QP, args, names)?;
    let data = ascii_data(rt, data)?;
    let header = clinic::flag(rt, header, false)?;
    bytes::from_bytes(rt, &decode_qp(&data, header))
}

static B2A_QP: Signature = Signature {
    name: "b2a_qp",
    qualified: "binascii.b2a_qp",
    params: &["data", "quotetabs", "istext", "header"],
    positional_only: 0,
    positional: 4,
    required: 1,
};

fn b2a_qp(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, quotetabs, istext, header] = clinic::bind(rt, &B2A_QP, args, names)?;
    let data = binary_data(rt, data)?;
    let quotetabs = clinic::flag(rt, quotetabs, false)?;
    let istext = clinic::flag(rt, istext, true)?;
    let header = clinic::flag(rt, header, false)?;
    bytes::from_bytes(rt, &encode_qp(&data, quotetabs, istext, header))
}

static A2B_HEX: Signature = Signature {
    name: "a2b_hex",
    qualified: "binascii.a2b_hex",
    params: &["hexstr", "ignorechars"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

static UNHEXLIFY: Signature = Signature {
    name: "unhexlify",
    qualified: "binascii.unhexlify",
    params: &["hexstr", "ignorechars"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn hex_decode_common(
    rt: &mut Rt,
    signature: &Signature,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [data, ignorechars] = clinic::bind(rt, signature, args, names)?;
    let data = ascii_data(rt, data)?;
    let ignorechars = optional_buffer(rt, ignorechars)?.unwrap_or_default();
    to_bytes(rt, decode_hex(&data, &ignorechars))
}

fn a2b_hex(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    hex_decode_common(rt, &A2B_HEX, args, names)
}

fn unhexlify(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    hex_decode_common(rt, &UNHEXLIFY, args, names)
}

/// The separator byte of `sep` (`_Py_strhex_impl` for bytes results): any object of length
/// 1 that is a `str` of a code point below 256 or a `bytes`, with CPython's messages.
pub fn separator(rt: &mut Rt, sep: Value) -> PyResult<Option<u8>> {
    if sep.is_missing() {
        return Ok(None);
    }
    if container::len(rt, sep)? != 1 {
        return Err(rt.raise(Exc::ValueError, "sep must be length 1."));
    }
    if let Some(text) = Gc::<Str>::downcast(sep) {
        let point = string::code_points(text).next().expect("one code point");
        return u8::try_from(point)
            .map(Some)
            .map_err(|_| rt.raise(Exc::ValueError, "sep must be ASCII."));
    }
    if rt.has_type_flags(sep, TypeFlags::BYTES_SUBCLASS)
        && let Some(data) = bytes::as_vec(sep)
    {
        return Ok(data.first().copied());
    }
    Err(rt.raise(Exc::TypeError, "sep must be str or bytes."))
}

static B2A_HEX: Signature = Signature {
    name: "b2a_hex",
    qualified: "binascii.b2a_hex",
    params: &["data", "sep", "bytes_per_sep"],
    positional_only: 0,
    positional: 3,
    required: 1,
};

static HEXLIFY: Signature = Signature {
    name: "hexlify",
    qualified: "binascii.hexlify",
    params: &["data", "sep", "bytes_per_sep"],
    positional_only: 0,
    positional: 3,
    required: 1,
};

fn hex_common(rt: &mut Rt, signature: &Signature, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, sep, per] = clinic::bind(rt, signature, args, names)?;
    let data = binary_data(rt, data)?;
    let sep = separator(rt, sep)?;
    let per = clinic::ssize(rt, per, 1)?;
    bytes::from_bytes(rt, &encode_hex(&data, sep, per))
}

fn b2a_hex(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    hex_common(rt, &B2A_HEX, args, names)
}

fn hexlify(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    hex_common(rt, &HEXLIFY, args, names)
}

static CRC_HQX: Signature = Signature {
    name: "crc_hqx",
    qualified: "binascii.crc_hqx",
    params: &["data", "crc"],
    positional_only: 2,
    positional: 2,
    required: 2,
};

fn crc_hqx(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, crc] = clinic::bind(rt, &CRC_HQX, args, names)?;
    let data = binary_data(rt, data)?;
    let crc = clinic::u32_mask(rt, crc, 0)?;
    objects::int::from_i64(rt, i64::from(crc_hqx_update(&data, crc)))
}

static CRC32: Signature = Signature {
    name: "crc32",
    qualified: "binascii.crc32",
    params: &["data", "crc"],
    positional_only: 2,
    positional: 2,
    required: 1,
};

fn crc32_function(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, crc] = clinic::bind(rt, &CRC32, args, names)?;
    let data = binary_data(rt, data)?;
    let crc = clinic::u32_mask(rt, crc, 0)?;
    objects::int::from_i64(rt, i64::from(crc32(&data, crc)))
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("a2b_uu", NativeFn::OneArg(a2b_uu)).with_doc(
        "a2b_uu($module, data, /)\n--\n\nDecode a line of uuencoded data.",
    ),
    MethodDef::method("b2a_uu", NativeFn::Keywords(b2a_uu)).with_doc(
        "b2a_uu($module, data, /, *, backtick=False)\n--\n\nUuencode line of data.",
    ),
    MethodDef::method("a2b_base64", NativeFn::Keywords(a2b_base64)).with_doc(
        "a2b_base64($module, data, /, *, strict_mode=<unrepresentable>,\n           padded=True, alphabet=BASE64_ALPHABET,\n           ignorechars=<unrepresentable>, canonical=False)\n--\n\nDecode a line of base64 data.\n\n  strict_mode\n    When set to true, bytes that are not part of the base64 standard are\n    not allowed.  The same applies to excess data after padding (= / ==).\n    Set to True by default if ignorechars is specified, False otherwise.\n  padded\n    When set to false, padding in input is not required.\n  ignorechars\n    A byte string containing characters to ignore from the input when\n    strict_mode is true.\n  canonical\n    When set to true, reject non-zero padding bits per RFC 4648 section 3.5.",
    ),
    MethodDef::method("b2a_base64", NativeFn::Keywords(b2a_base64)).with_doc(
        "b2a_base64($module, data, /, *, padded=True, wrapcol=0, newline=True,\n           alphabet=BASE64_ALPHABET)\n--\n\nBase64-code line of data.\n\n  padded\n    When set to false, omit padding in the output.",
    ),
    MethodDef::method("a2b_base32", NativeFn::Keywords(a2b_base32)).with_doc(
        "a2b_base32($module, data, /, *, padded=True, alphabet=BASE32_ALPHABET,\n           ignorechars=b'', canonical=False)\n--\n\nDecode a line of base32 data.\n\n  padded\n    When set to false, padding in input is not required.\n  ignorechars\n    A byte string containing characters to ignore from the input.\n  canonical\n    When set to true, reject non-zero padding bits per RFC 4648 section 3.5.",
    ),
    MethodDef::method("b2a_base32", NativeFn::Keywords(b2a_base32)).with_doc(
        "b2a_base32($module, data, /, *, padded=True, wrapcol=0,\n           alphabet=BASE32_ALPHABET)\n--\n\nBase32-code line of data.\n\n  padded\n    When set to false, omit padding in the output.",
    ),
    MethodDef::method("a2b_ascii85", NativeFn::Keywords(a2b_ascii85)).with_doc(
        "a2b_ascii85($module, data, /, *, foldspaces=False, adobe=False,\n            ignorechars=b'', canonical=False)\n--\n\nDecode Ascii85 data.\n\n  foldspaces\n    Allow 'y' as a short form encoding four spaces.\n  adobe\n    Expect data to be terminated with '~>' as in Adobe Ascii85, and\n    optionally accept leading '<~'.\n  ignorechars\n    A byte string containing characters to ignore from the input.\n  canonical\n    When set to true, reject non-canonical encodings.",
    ),
    MethodDef::method("b2a_ascii85", NativeFn::Keywords(b2a_ascii85)).with_doc(
        "b2a_ascii85($module, data, /, *, foldspaces=False, wrapcol=0,\n            pad=False, adobe=False)\n--\n\nAscii85-encode data.\n\n  foldspaces\n    Emit 'y' as a short form encoding four spaces.\n  wrapcol\n    Split result into lines of provided width.\n  pad\n    Retain zero-padding bytes at end of output.\n  adobe\n    Wrap result in '<~' and '~>' as in Adobe Ascii85.",
    ),
    MethodDef::method("a2b_base85", NativeFn::Keywords(a2b_base85)).with_doc(
        "a2b_base85($module, data, /, *, alphabet=BASE85_ALPHABET,\n           ignorechars=b'', canonical=False)\n--\n\nDecode a line of Base85 data.\n\n  ignorechars\n    A byte string containing characters to ignore from the input.\n  canonical\n    When set to true, reject non-canonical encodings.",
    ),
    MethodDef::method("b2a_base85", NativeFn::Keywords(b2a_base85)).with_doc(
        "b2a_base85($module, data, /, *, pad=False, wrapcol=0,\n           alphabet=BASE85_ALPHABET)\n--\n\nBase85-code line of data.\n\n  pad\n    Retain zero-padding bytes at end of output.",
    ),
    MethodDef::method("a2b_qp", NativeFn::Keywords(a2b_qp)).with_doc(
        "a2b_qp($module, /, data, header=False)\n--\n\nDecode a string of qp-encoded data.",
    ),
    MethodDef::method("b2a_qp", NativeFn::Keywords(b2a_qp)).with_doc(
        "b2a_qp($module, /, data, quotetabs=False, istext=True, header=False)\n--\n\nEncode a string using quoted-printable encoding.\n\nOn encoding, when istext is set, newlines are not encoded, and white\nspace at end of lines is.  When istext is not set, \\r and \\n (CR/LF)\nare both encoded.  When quotetabs is set, space and tabs are encoded.",
    ),
    MethodDef::method("a2b_hex", NativeFn::Keywords(a2b_hex)).with_doc(
        "a2b_hex($module, hexstr, /, *, ignorechars=b'')\n--\n\nBinary data of hexadecimal representation.\n\n  ignorechars\n    A byte string containing characters to ignore from the input.\n\nhexstr must contain an even number of hex digits (upper or lower case).\nThis function is also available as \"unhexlify()\".",
    ),
    MethodDef::method("unhexlify", NativeFn::Keywords(unhexlify)).with_doc(
        "unhexlify($module, hexstr, /, *, ignorechars=b'')\n--\n\nBinary data of hexadecimal representation.\n\n  ignorechars\n    A byte string containing characters to ignore from the input.\n\nhexstr must contain an even number of hex digits (upper or lower case).",
    ),
    MethodDef::method("b2a_hex", NativeFn::Keywords(b2a_hex)).with_doc(
        "b2a_hex($module, /, data, sep=<unrepresentable>, bytes_per_sep=1)\n--\n\nHexadecimal representation of binary data.\n\n  sep\n    An optional single character or byte to separate hex bytes.\n  bytes_per_sep\n    How many bytes between separators.  Positive values count from the\n    right, negative values count from the left.\n\nThe return value is a bytes object.  This function is also\navailable as \"hexlify()\".\n\nExample:\n>>> binascii.b2a_hex(b'\\xb9\\x01\\xef')\nb'b901ef'\n>>> binascii.hexlify(b'\\xb9\\x01\\xef', ':')\nb'b9:01:ef'\n>>> binascii.b2a_hex(b'\\xb9\\x01\\xef', b'_', 2)\nb'b9_01ef'",
    ),
    MethodDef::method("hexlify", NativeFn::Keywords(hexlify)).with_doc(
        "hexlify($module, /, data, sep=<unrepresentable>, bytes_per_sep=1)\n--\n\nHexadecimal representation of binary data.\n\n  sep\n    An optional single character or byte to separate hex bytes.\n  bytes_per_sep\n    How many bytes between separators.  Positive values count from the\n    right, negative values count from the left.\n\nThe return value is a bytes object.  This function is also\navailable as \"b2a_hex()\".",
    ),
    MethodDef::method("crc_hqx", NativeFn::Keywords(crc_hqx)).with_doc(
        "crc_hqx($module, data, crc, /)\n--\n\nCompute CRC-CCITT incrementally.",
    ),
    MethodDef::method("crc32", NativeFn::Keywords(crc32_function)).with_doc(
        "crc32($module, data, crc=0, /)\n--\n\nCompute CRC-32 incrementally.",
    ),
];

/// A heap exception class `module.name` deriving from `base` (`PyErr_NewException`).
pub fn new_exception(
    vm: &mut VmThread,
    module: &'static str,
    name: &'static str,
    base: Value,
) -> PyResult<Gc<Type>> {
    let bases = tuple::from_slice(&mut vm.rt, &[base])?;
    let mut roots = [bases, Value::NONE];
    let mut range = abi::RootRange::new(roots.as_ptr(), roots.len());
    // SAFETY: `roots` stays in place until the range is unlinked below.
    unsafe { vm.rt.th.link_roots(&raw mut range) };
    let result = (|| {
        roots[1] = dict::new(&mut vm.rt)?;
        let namespace = Gc::<dict::Dict>::exact(roots[1]).expect("namespace dict");
        let key = intern::intern_static(&mut vm.rt, "__module__")?;
        let module = intern::intern_static(&mut vm.rt, module)?;
        dict::setitem(&mut vm.rt, namespace, key, module)?;
        let name = intern::intern_static(&mut vm.rt, name)?;
        let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
        call::call(
            &mut vm.rt,
            metaclass,
            &[name, roots[0], roots[1]],
            Value::NONE,
        )
    })();
    // SAFETY: linked above.
    unsafe { vm.rt.th.unlink_roots(&raw mut range) };
    Ok(Gc::<Type>::downcast(result?).expect("exception class"))
}

/// Creates `binascii`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&ERROR_TYPE).is_none() {
        let base = vm.rt.ty(BuiltinType::ValueError).value(&vm.rt);
        let class = new_exception(vm, "binascii", "Error", base)?;
        vm.register_type(&ERROR_TYPE, class);
        let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
        let class = new_exception(vm, "binascii", "Incomplete", base)?;
        vm.register_type(&INCOMPLETE_TYPE, class);
    }
    let name = intern::intern_static(&mut vm.rt, "binascii")?;
    let module = vm::module::new(&mut vm.rt, name)?.value(&vm.rt);
    let doc = string::from_str(&mut vm.rt, "Conversion between binary data and ASCII")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    for (name, key) in [("Error", &ERROR_TYPE), ("Incomplete", &INCOMPLETE_TYPE)] {
        let class = vm.registered_type(key).expect("registered").value(&vm.rt);
        crate::module::add(vm, module, name, class)?;
    }
    for (name, alphabet) in ALPHABETS {
        let value = bytes::from_bytes(&mut vm.rt, alphabet)?;
        crate::module::add(vm, module, name, value)?;
    }
    Ok(module)
}

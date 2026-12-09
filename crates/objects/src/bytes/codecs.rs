//! Builtin text decoders, incremental boundaries, and the Python codec-registry bridge.

use core::{hint::black_box, ops::Deref};
use std::borrow::Cow;

use abi::Value;

use crate::codec_registry::{CodecFamily, Direction, ErrorHandler, ErrorRoute};
use crate::string::Str;
use crate::{
    BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, buffer, exceptions, int, string, tuple, warnings,
};

use super::{Bytes, DecodeMode, as_bytes, bind, from_bytes, text_arg};

#[derive(Clone, Copy)]
enum Codec {
    Utf8,
    Utf8Sig,
    Ascii,
    Latin1,
    Utf16,
    Utf16Le,
    Utf16Be,
    Utf32,
    Utf32Le,
    Utf32Be,
    Cp1252,
    Escape,
    RawEscape,
}
impl Codec {
    const fn name(self) -> &'static str {
        match self {
            Self::Utf8 | Self::Utf8Sig => "utf-8",
            Self::Ascii => "ascii",
            Self::Latin1 => "latin-1",
            Self::Utf16 | Self::Utf16Le => "utf-16-le",
            Self::Utf16Be => "utf-16-be",
            Self::Utf32 | Self::Utf32Le => "utf-32-le",
            Self::Utf32Be => "utf-32-be",
            Self::Cp1252 => "charmap",
            Self::Escape => "unicodeescape",
            Self::RawEscape => "rawunicodeescape",
        }
    }
    const fn family(self) -> CodecFamily {
        match self {
            Self::Utf8 | Self::Utf8Sig => CodecFamily::Utf8,
            Self::Ascii => CodecFamily::Ascii,
            Self::Latin1 => CodecFamily::Latin1,
            Self::Utf16 | Self::Utf16Le | Self::Utf16Be => CodecFamily::Utf16,
            Self::Utf32 | Self::Utf32Le | Self::Utf32Be => CodecFamily::Utf32,
            Self::Cp1252 => CodecFamily::Charmap,
            Self::Escape => CodecFamily::UnicodeEscape,
            Self::RawEscape => CodecFamily::RawUnicodeEscape,
        }
    }
}
fn codec(name: &str) -> Option<Codec> {
    // The canonical spellings, which most calls pass, need no normalizing.
    match name {
        "utf-8" => return Some(Codec::Utf8),
        "ascii" => return Some(Codec::Ascii),
        "latin-1" => return Some(Codec::Latin1),
        _ => {}
    }
    let mut buffer = [0; 32];
    let normalized = crate::codec_registry::normalize_name(name, &mut buffer)?;
    Some(match normalized {
        "utf_8" | "utf8" | "utf" | "u8" | "utf8_ucs2" | "utf8_ucs4" | "cp65001" => Codec::Utf8,
        "utf_8_sig" => Codec::Utf8Sig,
        "ascii" | "646" | "ansi_x3.4_1968" | "ansi_x3_4_1968" | "ansi_x3.4_1986" | "cp367"
        | "csascii" | "ibm367" | "iso646_us" | "iso_646.irv_1991" | "iso_ir_6" | "us"
        | "us_ascii" => Codec::Ascii,
        "latin_1" | "latin1" | "latin" | "l1" | "8859" | "cp819" | "csisolatin1" | "ibm819"
        | "iso8859" | "iso8859_1" | "iso_8859_1" | "iso_8859_1_1987" | "iso_ir_100" => {
            Codec::Latin1
        }
        "utf_16" | "utf16" | "u16" => Codec::Utf16,
        "utf_16_le" | "utf_16le" | "unicodelittleunmarked" => Codec::Utf16Le,
        "utf_16_be" | "utf_16be" | "unicodebigunmarked" => Codec::Utf16Be,
        "utf_32" | "utf32" | "u32" => Codec::Utf32,
        "utf_32_le" | "utf_32le" => Codec::Utf32Le,
        "utf_32_be" | "utf_32be" => Codec::Utf32Be,
        "cp1252" | "1252" | "windows_1252" => Codec::Cp1252,
        "unicode_escape" => Codec::Escape,
        "raw_unicode_escape" => Codec::RawEscape,
        _ => return None,
    })
}

enum DecodeInput<'a> {
    Original(&'a [u8]),
    Replacement(Gc<Bytes>),
}

impl Deref for DecodeInput<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Original(data) => data,
            Self::Replacement(data) => as_bytes(data),
        }
    }
}

fn exception(
    rt: &mut Rt,
    data: &DecodeInput<'_>,
    encoding: &str,
    start: usize,
    end: usize,
    reason: &str,
) -> PyResult<Value> {
    let encoding = string::from_str(rt, encoding)?;
    let input = match data {
        DecodeInput::Original(data) => from_bytes(rt, data)?,
        DecodeInput::Replacement(data) => data.value(rt),
    };
    let start = int::from_i128(rt, start as i128)?;
    let end = int::from_i128(rt, end as i128)?;
    let reason = string::from_str(rt, reason)?;
    let args = tuple::from_slice(rt, &[encoding, input, start, end, reason])?;
    exceptions::materialize(
        rt,
        rt.ty(BuiltinType::UnicodeDecodeError),
        ErrArg::Args(args),
    )
}

struct Decoder<'a> {
    data: DecodeInput<'a>,
    encoding: &'static str,
    family: CodecFamily,
    errors: &'a str,
    out: Vec<u32>,
    mode: DecodeMode,
}
impl Decoder<'_> {
    const fn incremental(&self) -> bool {
        matches!(self.mode, DecodeMode::Incremental)
    }
    fn pass_surrogates(&self, rt: &Rt) -> bool {
        matches!(
            rt.error_route(self.family, Direction::Decode, self.errors),
            ErrorRoute::Native(ErrorHandler::SurrogatePass)
        )
    }
    fn error(&mut self, rt: &mut Rt, start: usize, end: usize, reason: &str) -> PyResult<usize> {
        match rt.error_route(self.family, Direction::Decode, self.errors) {
            ErrorRoute::Registry => {
                let error = exception(rt, &self.data, self.encoding, start, end, reason)?;
                let (replacement, position) = rt.call_error_handler(self.errors, error)?;
                let Some(replacement) = Gc::<Str>::downcast(replacement) else {
                    return Err(rt.raise(
                        Exc::TypeError,
                        "decoding error handler must return (str, int) tuple",
                    ));
                };
                // The handler can replace the source; take the new owner after it returns.
                let source = exceptions::decode_error_object(rt, error)?;
                let remaining = as_bytes(&source).len().saturating_sub(position);
                let additional = string::len(replacement)
                    .checked_add(remaining)
                    .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
                self.out
                    .try_reserve(additional)
                    .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
                self.out.extend(string::code_points(replacement));
                self.data = DecodeInput::Replacement(source);
                Ok(position)
            }
            ErrorRoute::Unknown => Err(rt.raise(
                Exc::LookupError,
                format_args!("unknown error handler name '{}'", self.errors),
            )),
            ErrorRoute::Native(handler) => {
                match handler {
                    ErrorHandler::Ignore => {}
                    ErrorHandler::Replace => self.out.push(0xfffd),
                    ErrorHandler::BackslashReplace => {
                        const HEX: &[u8; 16] = b"0123456789abcdef";
                        let extra = (end - start)
                            .checked_mul(4)
                            .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
                        self.out
                            .try_reserve(extra)
                            .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
                        for &b in &self.data[start..end] {
                            self.out.extend([
                                92,
                                120,
                                u32::from(HEX[usize::from(b >> 4)]),
                                u32::from(HEX[usize::from(b & 15)]),
                            ]);
                        }
                    }
                    ErrorHandler::SurrogateEscape => {
                        let count = self.data[start..end]
                            .iter()
                            .take_while(|b| **b >= 128)
                            .count();
                        if count != 0 {
                            self.out.extend(
                                self.data[start..start + count]
                                    .iter()
                                    .map(|&b| 0xdc00 + u32::from(b)),
                            );
                            return Ok(start + count);
                        }
                        let error = exception(rt, &self.data, self.encoding, start, end, reason)?;
                        return Err(rt.raise_value(error));
                    }
                    ErrorHandler::Strict | ErrorHandler::SurrogatePass => {
                        let error = exception(rt, &self.data, self.encoding, start, end, reason)?;
                        return Err(rt.raise_value(error));
                    }
                    ErrorHandler::XmlCharRefReplace | ErrorHandler::NameReplace => {
                        return Err(rt.raise(
                            Exc::TypeError,
                            "don't know how to handle UnicodeDecodeError in error callback",
                        ));
                    }
                }
                Ok(end)
            }
        }
    }
}

pub(super) fn trace_decode(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    if !crate::codec_registry::ascii_codec_call(args, names) {
        return None;
    }
    let owner = Gc::<super::Bytes>::downcast(this)?;
    let data = super::as_bytes(&owner);
    if !data.is_ascii() {
        return None;
    }
    // SAFETY: every byte of `data` was just tested to be ASCII.
    let result = unsafe { string::from_ascii_unchecked(rt, data) };
    black_box(owner);
    Some(result)
}

pub(super) fn decode(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    if let Some(result) = trace_decode(rt, this, args, kw) {
        return result;
    }
    let a = bind(
        rt,
        "decode",
        args,
        kw,
        ["encoding", "errors"],
        2,
        [Value::MISSING; 2],
    )?;
    rt.check_codec_arguments(a[0], a[1])?;
    // Immutable `bytes` lend their payload directly; a `bytearray` is snapshotted, since an
    // error handler may resize it.
    let result = match Gc::<super::Bytes>::downcast(this) {
        Some(owner) => super::decode(rt, super::as_bytes(&owner), a[0], a[1]),
        None => buffer::with_bytes_rt(rt, this, |rt, data| super::decode(rt, data, a[0], a[1])),
    };
    black_box(this);
    result
}

pub(super) fn decode_data(
    rt: &mut Rt,
    data: &[u8],
    encoding: Value,
    errors: Value,
) -> PyResult<Value> {
    decode_impl(
        rt,
        data,
        encoding,
        errors,
        DecodeMode::Final,
        Registry::Enabled,
    )
    .map(|(value, _)| value)
}

#[derive(Clone, Copy)]
pub(super) enum Registry {
    Enabled,
    Disabled,
}

pub(super) fn decode_impl(
    rt: &mut Rt,
    data: &[u8],
    encoding_value: Value,
    errors_value: Value,
    mode: DecodeMode,
    registry: Registry,
) -> PyResult<(Value, usize)> {
    let encoding_text = Gc::<Str>::downcast(encoding_value);
    let encoding = if encoding_value.is_missing() {
        Cow::Borrowed("utf-8")
    } else if let Some(name) = encoding_text.as_ref().and_then(string::ascii_name) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(text_arg(
            rt,
            encoding_value,
            "decode() argument 'encoding'",
        )?)
    };
    let errors_text = Gc::<Str>::downcast(errors_value);
    let errors = if errors_value.is_missing() {
        Cow::Borrowed("strict")
    } else if let Some(name) = errors_text.as_ref().and_then(string::ascii_name) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(text_arg(rt, errors_value, "decode() argument 'errors'")?)
    };
    if data.is_empty() {
        return Ok((rt.shared.get_mut().consts.empty_str, 0));
    }
    let Some(kind) = codec(&encoding) else {
        if matches!(registry, Registry::Enabled) {
            let input = from_bytes(rt, data)?;
            if let Some(result) = rt.decode_via_registry(input, encoding_value, errors_value) {
                return result.map(|v| (v, data.len()));
            }
        }
        return Err(rt.raise(
            Exc::LookupError,
            format_args!("unknown encoding: {encoding}"),
        ));
    };
    let offset = if matches!(kind, Codec::Utf8Sig) && data.starts_with(&[0xef, 0xbb, 0xbf]) {
        3
    } else {
        0
    };
    if matches!(kind, Codec::Utf8 | Codec::Utf8Sig) {
        // Well-formed UTF-8 (in incremental mode up to a sequence the input cuts short)
        // decodes the same under every error handler: build the string directly.
        let partial = matches!(mode, DecodeMode::Incremental);
        if let Some((text, consumed)) = string::decode_utf8(rt, &data[offset..], partial)? {
            return Ok((text, offset + consumed));
        }
    } else if matches!(kind, Codec::Ascii | Codec::Latin1 | Codec::Cp1252)
        && data[offset..].is_ascii()
    {
        // Every one of these maps ASCII to itself: the bytes are the string's code units.
        let text = core::str::from_utf8(&data[offset..]).expect("ASCII is UTF-8");
        return Ok((string::from_str(rt, text)?, data.len()));
    }
    if matches!(kind, Codec::Latin1) {
        return Ok((string::from_latin1(rt, data)?, data.len()));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(data.len() - offset)
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    let mut d = Decoder {
        data: DecodeInput::Original(&data[offset..]),
        encoding: kind.name(),
        family: kind.family(),
        errors: &errors,
        out,
        mode,
    };
    let consumed = match kind {
        Codec::Latin1 | Codec::Ascii | Codec::Cp1252 => {
            const CP1252: [u32; 32] = [
                8364, 0, 8218, 402, 8222, 8230, 8224, 8225, 710, 8240, 352, 8249, 338, 0, 381, 0,
                0, 8216, 8217, 8220, 8221, 8226, 8211, 8212, 732, 8482, 353, 8250, 339, 0, 382,
                376,
            ];
            let mut i = 0;
            while i < d.data.len() {
                let b = d.data[i];
                let cp = match kind {
                    Codec::Ascii if b >= 128 => 0,
                    Codec::Cp1252 if (128..160).contains(&b) => CP1252[usize::from(b - 128)],
                    _ => u32::from(b),
                };
                if cp == 0 && b != 0 {
                    let reason = if matches!(kind, Codec::Ascii) {
                        "ordinal not in range(128)"
                    } else {
                        "character maps to <undefined>"
                    };
                    i = d.error(rt, i, i + 1, reason)?;
                } else {
                    d.out.push(cp);
                    i += 1;
                }
            }
            i
        }
        Codec::Utf8 | Codec::Utf8Sig => utf8(rt, &mut d)?,
        Codec::Utf16 | Codec::Utf16Le | Codec::Utf16Be => utf16(rt, &mut d, kind)?,
        Codec::Utf32 | Codec::Utf32Le | Codec::Utf32Be => utf32(rt, &mut d, kind)?,
        Codec::Escape | Codec::RawEscape => escapes(rt, &mut d, kind)?,
    };
    let output = string::from_code_points(rt, &d.out)?;
    Ok((output, consumed + offset))
}

fn utf8(rt: &mut Rt, d: &mut Decoder<'_>) -> PyResult<usize> {
    let mut i = 0;
    while i < d.data.len() {
        let b = d.data[i];
        let (width, mut cp) = match b {
            0..=127 => {
                d.out.push(u32::from(b));
                i += 1;
                continue;
            }
            0xc2..=0xdf => (2, u32::from(b & 31)),
            0xe0..=0xef => (3, u32::from(b & 15)),
            0xf0..=0xf4 => (4, u32::from(b & 7)),
            _ => {
                i = d.error(rt, i, i + 1, "invalid start byte")?;
                continue;
            }
        };
        let mut failure = None;
        for j in 1..width {
            let Some(&next) = d.data.get(i + j) else {
                if d.incremental() {
                    return Ok(i);
                }
                failure = Some((d.data.len(), "unexpected end of data"));
                break;
            };
            let valid = (0x80..=0xbf).contains(&next)
                && (j != 1
                    || match b {
                        0xe0 => next >= 0xa0,
                        0xed => next <= 0x9f || d.pass_surrogates(rt),
                        0xf0 => next >= 0x90,
                        0xf4 => next <= 0x8f,
                        _ => true,
                    });
            if !valid {
                failure = Some((i + j, "invalid continuation byte"));
                break;
            }
            cp = (cp << 6) | u32::from(next & 63);
        }
        if let Some((end, reason)) = failure {
            i = d.error(rt, i, end, reason)?;
        } else {
            d.out.push(cp);
            i += width;
        }
    }
    Ok(i)
}

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}
fn unit(data: &[u8], i: usize, endian: Endian) -> u32 {
    u32::from(match endian {
        Endian::Little => u16::from_le_bytes([data[i], data[i + 1]]),
        Endian::Big => u16::from_be_bytes([data[i], data[i + 1]]),
    })
}
fn utf16(rt: &mut Rt, d: &mut Decoder<'_>, kind: Codec) -> PyResult<usize> {
    let mut endian = if matches!(kind, Codec::Utf16Be) {
        Endian::Big
    } else {
        Endian::Little
    };
    let mut i = 0;
    if matches!(kind, Codec::Utf16) {
        if d.data.starts_with(&[0xfe, 0xff]) {
            endian = Endian::Big;
            i = 2;
        } else if d.data.starts_with(&[0xff, 0xfe]) {
            i = 2;
        }
    }
    d.encoding = match endian {
        Endian::Big => "utf-16-be",
        Endian::Little => "utf-16-le",
    };
    while i < d.data.len() {
        if i + 1 >= d.data.len() {
            if d.incremental() {
                break;
            }
            i = d.error(rt, i, d.data.len(), "truncated data")?;
            continue;
        }
        let cp = unit(&d.data, i, endian);
        if (0xd800..=0xdbff).contains(&cp) {
            if i + 3 >= d.data.len() && d.incremental() {
                break;
            }
            if i + 3 < d.data.len() && (0xdc00..=0xdfff).contains(&unit(&d.data, i + 2, endian)) {
                d.out
                    .push(0x10000 + ((cp - 0xd800) << 10) + unit(&d.data, i + 2, endian) - 0xdc00);
                i += 4;
                continue;
            }
            if d.pass_surrogates(rt) {
                d.out.push(cp);
                i += 2;
                continue;
            }
            let reason = if i + 3 >= d.data.len() {
                "unexpected end of data"
            } else {
                "illegal UTF-16 surrogate"
            };
            let end = if i + 3 >= d.data.len() {
                d.data.len()
            } else {
                i + 2
            };
            i = d.error(rt, i, end, reason)?;
        } else if (0xdc00..=0xdfff).contains(&cp) && !d.pass_surrogates(rt) {
            i = d.error(rt, i, i + 2, "illegal encoding")?;
        } else {
            d.out.push(cp);
            i += 2;
        }
    }
    Ok(i)
}
fn utf32(rt: &mut Rt, d: &mut Decoder<'_>, kind: Codec) -> PyResult<usize> {
    let mut endian = if matches!(kind, Codec::Utf32Be) {
        Endian::Big
    } else {
        Endian::Little
    };
    let mut i = 0;
    if matches!(kind, Codec::Utf32) {
        if d.data.starts_with(&[0, 0, 0xfe, 0xff]) {
            endian = Endian::Big;
            i = 4;
        } else if d.data.starts_with(&[0xff, 0xfe, 0, 0]) {
            i = 4;
        }
    }
    d.encoding = match endian {
        Endian::Big => "utf-32-be",
        Endian::Little => "utf-32-le",
    };
    while i < d.data.len() {
        if i + 3 >= d.data.len() {
            if d.incremental() {
                break;
            }
            i = d.error(rt, i, d.data.len(), "truncated data")?;
            continue;
        }
        let bytes = [d.data[i], d.data[i + 1], d.data[i + 2], d.data[i + 3]];
        let cp = match endian {
            Endian::Big => u32::from_be_bytes(bytes),
            Endian::Little => u32::from_le_bytes(bytes),
        };
        if cp > 0x10ffff {
            i = d.error(rt, i, i + 4, "code point not in range(0x110000)")?;
        } else if (0xd800..=0xdfff).contains(&cp) && !d.pass_surrogates(rt) {
            i = d.error(
                rt,
                i,
                i + 4,
                "code point in surrogate code point range(0xd800, 0xe000)",
            )?;
        } else {
            d.out.push(cp);
            i += 4;
        }
    }
    Ok(i)
}

fn invalid_escape(data: &[u8]) -> [u8; 4] {
    let mut result = [0; 4];
    let len = data.len().min(4);
    result[..len].copy_from_slice(&data[..len]);
    result
}

fn escapes(rt: &mut Rt, d: &mut Decoder<'_>, kind: Codec) -> PyResult<usize> {
    // The wrappers report the original length unless an incremental escape is incomplete.
    let mut consumed = d.data.len();
    let mut i = 0;
    let mut first_invalid = None;
    while i < d.data.len() {
        let start = i;
        let b = d.data[i];
        i += 1;
        if b != b'\\' {
            d.out.push(u32::from(b));
            continue;
        }
        if i == d.data.len() {
            if d.incremental() {
                consumed = start;
                break;
            }
            if matches!(kind, Codec::RawEscape) {
                d.out.push(92);
            } else {
                i = d.error(rt, start, i, "\\ at end of string")?;
            }
            continue;
        }
        let b = d.data[i];
        if matches!(kind, Codec::RawEscape) && !matches!(b, b'u' | b'U') {
            d.out.push(92);
            if b == b'\\' {
                d.out.push(92);
                i += 1;
            }
            continue;
        }
        i += 1;
        match b {
            b'u' | b'U' | b'x' => {
                let digits = match b {
                    b'u' => 4,
                    b'U' => 8,
                    _ => 2,
                };
                let mut cp = 0;
                let mut read = 0;
                while read < digits && i < d.data.len() {
                    let digit = match d.data[i] {
                        b'0'..=b'9' => d.data[i] - b'0',
                        b'a'..=b'f' => d.data[i] - b'a' + 10,
                        b'A'..=b'F' => d.data[i] - b'A' + 10,
                        _ => break,
                    };
                    cp = (cp << 4) | u32::from(digit);
                    i += 1;
                    read += 1;
                }
                if read != digits {
                    if i == d.data.len() && d.incremental() {
                        consumed = start;
                        break;
                    }
                    let reason = match b {
                        b'u' => "truncated \\uXXXX escape",
                        b'U' => "truncated \\UXXXXXXXX escape",
                        _ => "truncated \\xXX escape",
                    };
                    i = d.error(rt, start, i, reason)?;
                } else if cp > 0x10ffff {
                    i = d.error(rt, start, i, "illegal Unicode character")?;
                } else {
                    d.out.push(cp);
                }
            }
            b'N' => {
                if string::name_capi(rt).is_err() {
                    rt.clear_exception();
                    return Err(rt.raise(
                        Exc::UnicodeError,
                        "\\N escapes not supported (can't load unicodedata module)",
                    ));
                }
                if i == d.data.len() && d.incremental() {
                    consumed = start;
                    break;
                }
                if d.data.get(i) != Some(&b'{') {
                    i = d.error(rt, start, i, "malformed \\N character escape")?;
                    continue;
                }
                i += 1;
                let name_start = i;
                while i < d.data.len() && d.data[i] != b'}' {
                    i += 1;
                }
                if i == d.data.len() && d.incremental() {
                    consumed = start;
                    break;
                }
                if i == d.data.len() || i == name_start {
                    i = d.error(rt, start, i, "malformed \\N character escape")?;
                    continue;
                }
                let cp = core::str::from_utf8(&d.data[name_start..i])
                    .ok()
                    .and_then(unicode::lookup);
                i += 1;
                if let Some(cp) = cp {
                    d.out.push(cp);
                } else {
                    i = d.error(rt, start, i, "unknown Unicode character name")?;
                }
            }
            b'0'..=b'7' => {
                let mut cp = u32::from(b - b'0');
                for _ in 0..2 {
                    if let Some(&b @ b'0'..=b'7') = d.data.get(i) {
                        cp = cp * 8 + u32::from(b - b'0');
                        i += 1;
                    } else {
                        break;
                    }
                }
                if cp > 0o377 && first_invalid.is_none() {
                    first_invalid = Some(invalid_escape(&d.data[start..]));
                }
                d.out.push(cp);
            }
            b'\\' | b'\'' | b'"' => d.out.push(u32::from(b)),
            b'a' => d.out.push(7),
            b'b' => d.out.push(8),
            b'f' => d.out.push(12),
            b'n' => d.out.push(10),
            b'r' => d.out.push(13),
            b't' => d.out.push(9),
            b'v' => d.out.push(11),
            b'\n' => {}
            _ => {
                if first_invalid.is_none() {
                    first_invalid = Some(invalid_escape(&d.data[start..]));
                }
                d.out.push(92);
                d.out.push(u32::from(b));
            }
        }
    }
    if let Some(escape) = first_invalid {
        warnings::invalid_escape(rt, &escape)?;
    }
    Ok(consumed)
}

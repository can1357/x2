use std::borrow::Cow;

use abi::Value;

use super::{Str, code_points, from_str, len, receiver};
use crate::codec_registry::{CodecFamily, Direction, ErrorHandler as Policy, ErrorRoute};
use crate::runtime::try_rooted;
use crate::{
    BuiltinType, ErrArg, Exc, Gc, PyResult, Raised, Rt, TypeFlags, bytes, exceptions, int, tuple,
};

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}
#[derive(Clone, Copy)]
enum Encoding {
    Utf8,
    Utf8Sig,
    Ascii,
    Latin1,
    Utf16(Endian),
    Utf16Bom,
    Utf32(Endian),
    Utf32Bom,
    Cp1252,
    Escape,
    RawEscape,
}

const CP1252: [u32; 32] = [
    0x20AC, 0, 0x201A, 0x192, 0x201E, 0x2026, 0x2020, 0x2021, 0x2C6, 0x2030, 0x160, 0x2039, 0x152,
    0, 0x17D, 0, 0, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x2DC, 0x2122, 0x161,
    0x203A, 0x153, 0, 0x17E, 0x178,
];

/// A codec parameter's text, borrowed when absent or an ASCII name (`text` is `value` as a
/// `str`, if it is one).
fn parameter<'a>(
    rt: &mut Rt,
    value: Value,
    text: Option<&'a Gc<Str>>,
    default: &'static str,
    name: &str,
) -> PyResult<Cow<'a, str>> {
    if value.is_missing() {
        return Ok(Cow::Borrowed(default));
    }
    if let Some(name) = text.and_then(super::ascii_name) {
        return Ok(Cow::Borrowed(name));
    }
    let Some(text) = Gc::<Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "encode() argument '{name}' must be str, not {}",
                rt.arg_type_name(value)
            ),
        ));
    };
    validate_name(rt, text)?;
    Ok(Cow::Owned(text.to_string()))
}

/// Validate the UTF-8 C-string conversion used by builtin codec parameters.
pub(super) fn validate_name(rt: &mut Rt, text: Gc<Str>) -> PyResult<()> {
    if let Some(start) = code_points(text).position(|cp| (0xD800..=0xDFFF).contains(&cp)) {
        let mut end = start + 1;
        while end < len(text) && (0xD800..=0xDFFF).contains(&text.point(end)) {
            end += 1;
        }
        return Err(encode_error(rt, text, Encoding::Utf8, start, end)?);
    }
    if code_points(text).any(|cp| cp == 0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Ok(())
}

fn encoding(original: &str) -> Option<Encoding> {
    // The canonical spellings, which most calls pass, need no normalizing.
    match original {
        "utf-8" => return Some(Encoding::Utf8),
        "ascii" => return Some(Encoding::Ascii),
        "latin-1" => return Some(Encoding::Latin1),
        _ => {}
    }
    let mut buffer = [0; 32];
    let normalized = crate::codec_registry::normalize_name(original, &mut buffer)?;
    let result = match normalized {
        "utf8" | "utf_8" | "u8" | "utf" | "cp65001" | "utf8_ucs2" | "utf8_ucs4" => Encoding::Utf8,
        "utf_8_sig" => Encoding::Utf8Sig,
        "ascii" | "us_ascii" | "646" | "ansi_x3.4_1968" | "ansi_x3.4_1986" | "ansi_x3_4_1968"
        | "iso646_us" | "cp367" | "csascii" | "ibm367" | "iso_646.irv_1991" | "iso_ir_6" | "us" => {
            Encoding::Ascii
        }
        "latin_1" | "latin1" | "l1" | "iso_8859_1" | "iso8859_1" | "iso8859" | "8859" | "cp819"
        | "latin" | "iso_8859_1_1987" | "csisolatin1" | "ibm819" | "iso_ir_100" => Encoding::Latin1,
        "utf16" | "utf_16" | "u16" => Encoding::Utf16Bom,
        "utf_16_le" | "utf_16le" | "unicodelittleunmarked" => Encoding::Utf16(Endian::Little),
        "utf_16_be" | "utf_16be" | "unicodebigunmarked" => Encoding::Utf16(Endian::Big),
        "utf32" | "utf_32" | "u32" => Encoding::Utf32Bom,
        "utf_32_le" | "utf_32le" => Encoding::Utf32(Endian::Little),
        "utf_32_be" | "utf_32be" => Encoding::Utf32(Endian::Big),
        "cp1252" | "windows_1252" | "1252" => Encoding::Cp1252,
        "unicode_escape" => Encoding::Escape,
        "raw_unicode_escape" => Encoding::RawEscape,
        _ => return None,
    };
    Some(result)
}

const fn family(encoding: Encoding) -> CodecFamily {
    match encoding {
        Encoding::Utf8 | Encoding::Utf8Sig => CodecFamily::Utf8,
        Encoding::Ascii => CodecFamily::Ascii,
        Encoding::Latin1 => CodecFamily::Latin1,
        Encoding::Utf16(_) | Encoding::Utf16Bom => CodecFamily::Utf16,
        Encoding::Utf32(_) | Encoding::Utf32Bom => CodecFamily::Utf32,
        Encoding::Cp1252 => CodecFamily::Charmap,
        Encoding::Escape => CodecFamily::UnicodeEscape,
        Encoding::RawEscape => CodecFamily::RawUnicodeEscape,
    }
}

fn append(rt: &mut Rt, output: &mut Vec<u8>, bytes: &[u8]) -> PyResult<()> {
    output
        .try_reserve(bytes.len())
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    output.extend_from_slice(bytes);
    Ok(())
}

fn cp1252(cp: u32) -> Option<u8> {
    if cp < 128 || (160..=255).contains(&cp) {
        return Some(cp as u8);
    }
    CP1252
        .iter()
        .position(|&entry| entry != 0 && entry == cp)
        .map(|index| index as u8 + 128)
}

fn valid(cp: u32, encoding: Encoding) -> bool {
    match encoding {
        Encoding::Ascii => cp < 128,
        Encoding::Latin1 => cp < 256,
        Encoding::Cp1252 => cp1252(cp).is_some(),
        Encoding::Escape | Encoding::RawEscape => true,
        _ => !(0xD800..=0xDFFF).contains(&cp),
    }
}

fn raw_point(rt: &mut Rt, output: &mut Vec<u8>, cp: u32, encoding: Encoding) -> PyResult<()> {
    match encoding {
        Encoding::Ascii | Encoding::Latin1 => append(rt, output, &[cp as u8]),
        Encoding::Cp1252 => append(
            rt,
            output,
            &[cp1252(cp).expect("validated CP1252 character")],
        ),
        Encoding::Utf8 | Encoding::Utf8Sig => {
            let mut bytes = [0; 4];
            let size = if cp < 128 {
                bytes[0] = cp as u8;
                1
            } else if cp < 2048 {
                bytes[0] = 0xC0 | (cp >> 6) as u8;
                bytes[1] = 0x80 | (cp & 63) as u8;
                2
            } else if cp < 65536 {
                bytes[0] = 0xE0 | (cp >> 12) as u8;
                bytes[1] = 0x80 | ((cp >> 6) & 63) as u8;
                bytes[2] = 0x80 | (cp & 63) as u8;
                3
            } else {
                bytes[0] = 0xF0 | (cp >> 18) as u8;
                bytes[1] = 0x80 | ((cp >> 12) & 63) as u8;
                bytes[2] = 0x80 | ((cp >> 6) & 63) as u8;
                bytes[3] = 0x80 | (cp & 63) as u8;
                4
            };
            append(rt, output, &bytes[..size])
        }
        Encoding::Utf16(endian) => {
            let mut words = [0; 2];
            let count = if cp < 65536 {
                words[0] = cp as u16;
                1
            } else {
                let supplementary = cp - 65536;
                words[0] = 0xD800 | (supplementary >> 10) as u16;
                words[1] = 0xDC00 | (supplementary & 1023) as u16;
                2
            };
            for word in &words[..count] {
                append(
                    rt,
                    output,
                    &match endian {
                        Endian::Little => word.to_le_bytes(),
                        Endian::Big => word.to_be_bytes(),
                    },
                )?;
            }
            Ok(())
        }
        Encoding::Utf32(endian) => append(
            rt,
            output,
            &match endian {
                Endian::Little => cp.to_le_bytes(),
                Endian::Big => cp.to_be_bytes(),
            },
        ),
        Encoding::Utf16Bom => raw_point(rt, output, cp, Encoding::Utf16(Endian::Little)),
        Encoding::Utf32Bom => raw_point(rt, output, cp, Encoding::Utf32(Endian::Little)),
        Encoding::RawEscape if cp <= 255 => append(rt, output, &[cp as u8]),
        Encoding::Escape if cp == 92 => append(rt, output, b"\\\\"),
        Encoding::Escape if cp == 9 => append(rt, output, b"\\t"),
        Encoding::Escape if cp == 10 => append(rt, output, b"\\n"),
        Encoding::Escape if cp == 13 => append(rt, output, b"\\r"),
        Encoding::Escape if (32..127).contains(&cp) => append(rt, output, &[cp as u8]),
        Encoding::Escape | Encoding::RawEscape => {
            let escaped = backslash(cp);
            append(rt, output, escaped.as_bytes())
        }
    }
}

struct Replacement {
    bytes: [u8; 132],
    length: usize,
}
impl Replacement {
    const fn new() -> Self {
        Self {
            bytes: [0; 132],
            length: 0,
        }
    }
    fn push(&mut self, bytes: &[u8]) {
        self.bytes[self.length..self.length + bytes.len()].copy_from_slice(bytes);
        self.length += bytes.len();
    }
    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.length]
    }
}

fn backslash(cp: u32) -> Replacement {
    let mut result = Replacement::new();
    let (prefix, digits): (&[u8], u32) = if cp < 256 {
        (b"\\x", 2)
    } else if cp < 65536 {
        (b"\\u", 4)
    } else {
        (b"\\U", 8)
    };
    result.push(prefix);
    for index in (0..digits).rev() {
        result.push(&[b"0123456789abcdef"[((cp >> (index * 4)) & 15) as usize]]);
    }
    result
}

/// Imports `unicodedata`, as CPython's `namereplace` and `\N` decoding do through
/// `_PyUnicode_GetNameCAPI` (the module then shows in `sys.modules`).
///
/// Before the import system is installed (bootstrap), the built-in database serves alone.
pub fn name_capi(rt: &mut Rt) -> PyResult<()> {
    if !rt.has_import_hook() || rt.import_module("unicodedata").is_ok() {
        return Ok(());
    }
    rt.clear_exception();
    Err(rt.raise(
        Exc::ImportError,
        "PyCapsule_Import could not import module \"unicodedata\"",
    ))
}

fn replacement(cp: u32, policy: Policy) -> Replacement {
    match policy {
        Policy::Replace => {
            let mut result = Replacement::new();
            result.push(b"?");
            result
        }
        Policy::NameReplace => {
            if let Some(name) = unicode::name(cp) {
                let mut result = Replacement::new();
                result.push(b"\\N{");
                result.push(name.as_str().as_bytes());
                result.push(b"}");
                result
            } else {
                backslash(cp)
            }
        }
        Policy::XmlCharRefReplace => {
            let mut result = Replacement::new();
            result.push(b"&#");
            let mut digits = [0; 10];
            let mut begin = digits.len();
            let mut number = cp;
            loop {
                begin -= 1;
                digits[begin] = b'0' + (number % 10) as u8;
                number /= 10;
                if number == 0 {
                    break;
                }
            }
            result.push(&digits[begin..]);
            result.push(b";");
            result
        }
        Policy::BackslashReplace => backslash(cp),
        Policy::Strict | Policy::Ignore | Policy::SurrogateEscape | Policy::SurrogatePass => {
            unreachable!("only replacement handlers reach this function")
        }
    }
}

fn encode_error_args(
    rt: &mut Rt,
    text: Gc<Str>,
    encoding: Encoding,
    start: usize,
    end: usize,
) -> PyResult<Value> {
    let (label, reason) = match encoding {
        Encoding::Ascii => ("ascii", "ordinal not in range(128)"),
        Encoding::Latin1 => ("latin-1", "ordinal not in range(256)"),
        Encoding::Cp1252 => ("charmap", "character maps to <undefined>"),
        Encoding::Utf16Bom => ("utf-16", "surrogates not allowed"),
        Encoding::Utf16(Endian::Little) => ("utf-16-le", "surrogates not allowed"),
        Encoding::Utf16(Endian::Big) => ("utf-16-be", "surrogates not allowed"),
        Encoding::Utf32Bom => ("utf-32", "surrogates not allowed"),
        Encoding::Utf32(Endian::Little) => ("utf-32-le", "surrogates not allowed"),
        Encoding::Utf32(Endian::Big) => ("utf-32-be", "surrogates not allowed"),
        Encoding::Utf8 | Encoding::Utf8Sig => ("utf-8", "surrogates not allowed"),
        Encoding::Escape | Encoding::RawEscape => {
            unreachable!("escape encodings accept every code point")
        }
    };
    try_rooted(rt, 5, |rt, slots| {
        slots.set(0, from_str(rt, label)?);
        slots.set(1, text.value(rt));
        slots.set(2, int::from_i64(rt, start as i64)?);
        slots.set(3, int::from_i64(rt, end as i64)?);
        slots.set(4, from_str(rt, reason)?);
        tuple::from_slice(rt, slots)
    })
}

fn encode_error(
    rt: &mut Rt,
    text: Gc<Str>,
    encoding: Encoding,
    start: usize,
    end: usize,
) -> PyResult<Raised> {
    let arguments = encode_error_args(rt, text, encoding, start, end)?;
    Ok(rt.raise(Exc::UnicodeEncodeError, ErrArg::Args(arguments)))
}

#[derive(Clone, Copy)]
enum Fallback {
    Registry,
    BuiltinOnly,
}

enum Encoded {
    /// The source's immutable Latin-1 units are already the encoded bytes.
    Units(Gc<Str>),
    Buffer(Vec<u8>),
    Object(Value),
}

impl Encoded {
    fn into_value(self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Self::Units(text) => bytes::from_bytes(rt, text.narrow().expect("width-1 encoding")),
            Self::Buffer(data) => bytes::from_bytes(rt, &data),
            Self::Object(value) => Ok(value),
        }
    }

    fn into_buffer(self, rt: &mut Rt) -> PyResult<Vec<u8>> {
        Ok(match self {
            Self::Units(text) => {
                let mut data = Vec::new();
                append(rt, &mut data, text.narrow().expect("width-1 encoding"))?;
                data
            }
            Self::Buffer(data) => data,
            Self::Object(value) => bytes::as_vec(value).expect("encoding hook returns exact bytes"),
        })
    }
}

fn dispatch(
    rt: &mut Rt,
    text: Gc<Str>,
    encoding_value: Value,
    errors_value: Value,
    fallback: Fallback,
) -> PyResult<Encoded> {
    let encoding_text = Gc::<Str>::downcast(encoding_value);
    let encoding_name = parameter(
        rt,
        encoding_value,
        encoding_text.as_ref(),
        "utf-8",
        "encoding",
    )?;
    let errors_text = Gc::<Str>::downcast(errors_value);
    let error_name = parameter(rt, errors_value, errors_text.as_ref(), "strict", "errors")?;
    let Some(encoding) = encoding(&encoding_name) else {
        if matches!(fallback, Fallback::Registry)
            && let Some(result) =
                rt.encode_via_registry(text.value(rt), encoding_value, errors_value)
        {
            return result.map(Encoded::Object);
        }
        return Err(rt.raise(
            Exc::LookupError,
            format_args!("unknown encoding: {encoding_name}"),
        ));
    };
    if (matches!(encoding, Encoding::Latin1) && text.width() == 1)
        || (super::is_ascii(text)
            && matches!(
                encoding,
                Encoding::Utf8 | Encoding::Ascii | Encoding::Cp1252
            ))
    {
        return Ok(Encoded::Units(text));
    }
    encode_data(rt, text, encoding, &error_name).map(Encoded::Buffer)
}

fn registry_replacement(
    rt: &mut Rt,
    output: &mut Vec<u8>,
    replacement: Value,
    encoding: Encoding,
    original_error: Value,
) -> PyResult<()> {
    if rt.has_type_flags(replacement, TypeFlags::BYTES_SUBCLASS) {
        let data = bytes::as_vec(replacement).expect("bytes replacement");
        let unit = match encoding {
            Encoding::Utf16(_) | Encoding::Utf16Bom => 2,
            Encoding::Utf32(_) | Encoding::Utf32Bom => 4,
            _ => 1,
        };
        if !data.len().is_multiple_of(unit) {
            return Err(rt.raise_value(original_error));
        }
        return append(rt, output, &data);
    }
    let Some(text) = Gc::<Str>::downcast(replacement) else {
        return Err(rt.raise(
            Exc::TypeError,
            "encoding error handler must return (str/bytes, int) tuple",
        ));
    };
    // CPython's UTF encoders accept only ASCII replacement strings, even when
    // another scalar would be encodable. The single-byte codecs use their full
    // representable range. Validate before appending or allocating output.
    let representable = match encoding {
        Encoding::Utf8
        | Encoding::Utf8Sig
        | Encoding::Utf16(_)
        | Encoding::Utf16Bom
        | Encoding::Utf32(_)
        | Encoding::Utf32Bom => super::is_ascii(text),
        _ => code_points(text).all(|cp| valid(cp, encoding)),
    };
    if !representable {
        return Err(rt.raise_value(original_error));
    }
    for cp in code_points(text) {
        raw_point(rt, output, cp, encoding)?;
    }
    Ok(())
}

fn encode_data(
    rt: &mut Rt,
    text: Gc<Str>,
    encoding: Encoding,
    error_name: &str,
) -> PyResult<Vec<u8>> {
    let mut output = Vec::new();
    output
        .try_reserve(len(text))
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    match encoding {
        Encoding::Utf8Sig => append(rt, &mut output, &[0xEF, 0xBB, 0xBF])?,
        Encoding::Utf16Bom => append(rt, &mut output, &[0xFF, 0xFE])?,
        Encoding::Utf32Bom => append(rt, &mut output, &[0xFF, 0xFE, 0, 0])?,
        _ => {}
    }
    if matches!(encoding, Encoding::Utf8Sig) && super::is_ascii(text) {
        append(rt, &mut output, text.narrow().expect("ASCII width"))?;
        return Ok(output);
    }
    // Text every code point of which encodes needs no error handling: no dispatch per point.
    match encoding {
        Encoding::Utf8 | Encoding::Utf8Sig => match super::utf8_into(text, &mut output) {
            Some(Ok(())) => return Ok(output),
            Some(Err(_)) => return Err(rt.raise(Exc::MemoryError, ErrArg::Empty)),
            None => {}
        },
        Encoding::Ascii if super::is_ascii(text) => {
            append(rt, &mut output, text.narrow().expect("ASCII width"))?;
            return Ok(output);
        }
        Encoding::Latin1 => {
            if let Some(units) = text.narrow() {
                append(rt, &mut output, units)?;
                return Ok(output);
            }
        }
        _ => {}
    }
    let family = family(encoding);
    let mut position = 0;
    while position < len(text) {
        let cp = text.point(position);
        if valid(cp, encoding) {
            raw_point(rt, &mut output, cp, encoding)?;
            position += 1;
            continue;
        }
        // The specialized encoders consume escaped bytes without consulting a
        // registered override. Charmap/UTF-16/UTF-32 do consult it.
        if error_name == "surrogateescape"
            && matches!(
                family,
                CodecFamily::Utf8 | CodecFamily::Ascii | CodecFamily::Latin1
            )
            && (0xDC80..=0xDCFF).contains(&cp)
        {
            append(rt, &mut output, &[(cp - 0xDC00) as u8])?;
            position += 1;
            continue;
        }
        let mut end = position + 1;
        if !matches!(family, CodecFamily::Utf16 | CodecFamily::Utf32) {
            while end < len(text) && !valid(text.point(end), encoding) {
                end += 1;
            }
        }
        let policy = match rt.error_route(family, Direction::Encode, error_name) {
            ErrorRoute::Native(policy) => policy,
            ErrorRoute::Unknown => {
                return Err(rt.raise(
                    Exc::LookupError,
                    format_args!("unknown error handler name '{error_name}'"),
                ));
            }
            ErrorRoute::Registry => {
                let arguments = encode_error_args(rt, text, encoding, position, end)?;
                let error = exceptions::materialize(
                    rt,
                    rt.ty(BuiltinType::UnicodeEncodeError),
                    ErrArg::Args(arguments),
                )?;
                let (replacement, next) = rt.call_error_handler(error_name, error)?;
                registry_replacement(rt, &mut output, replacement, encoding, error)?;
                position = next;
                continue;
            }
        };
        if policy == Policy::NameReplace {
            name_capi(rt)?;
        }
        match policy {
            Policy::Strict => return Err(encode_error(rt, text, encoding, position, end)?),
            Policy::SurrogatePass => {
                if !matches!(
                    family,
                    CodecFamily::Utf8 | CodecFamily::Utf16 | CodecFamily::Utf32
                ) {
                    return Err(encode_error(rt, text, encoding, position, end)?);
                }
                for index in position..end {
                    raw_point(rt, &mut output, text.point(index), encoding)?;
                }
            }
            Policy::SurrogateEscape => {
                if !matches!(encoding, Encoding::Cp1252)
                    || !(position..end).all(|index| (0xDC80..=0xDCFF).contains(&text.point(index)))
                {
                    return Err(encode_error(rt, text, encoding, position, end)?);
                }
                for index in position..end {
                    append(rt, &mut output, &[(text.point(index) - 0xDC00) as u8])?;
                }
            }
            Policy::Ignore => {}
            Policy::Replace
            | Policy::BackslashReplace
            | Policy::XmlCharRefReplace
            | Policy::NameReplace => {
                for index in position..end {
                    let replacement = replacement(text.point(index), policy);
                    for &byte in replacement.as_bytes() {
                        raw_point(rt, &mut output, u32::from(byte), encoding)?;
                    }
                }
            }
        }
        position = end;
    }
    Ok(output)
}

/// Encode a string with fixed codecs or the installed registry fallback.
pub fn encode(
    rt: &mut Rt,
    text: Gc<Str>,
    encoding_value: Value,
    errors_value: Value,
) -> PyResult<Vec<u8>> {
    dispatch(rt, text, encoding_value, errors_value, Fallback::Registry)?.into_buffer(rt)
}

/// Encode with fixed codecs and registered error handlers, bypassing codec fallback.
pub fn encode_builtin(
    rt: &mut Rt,
    text: Gc<Str>,
    encoding_value: Value,
    errors_value: Value,
) -> PyResult<Value> {
    dispatch(
        rt,
        text,
        encoding_value,
        errors_value,
        Fallback::BuiltinOnly,
    )?
    .into_value(rt)
}

/// Whether `str.encode(encoding)` (no `errors`) surely takes built-in UTF-8 with no registry lookup: the recorder's test for fusing `len(s.encode(...))`.
pub fn builtin_utf8(encoding_value: Value) -> bool {
    encoding_value.is_missing()
        || Gc::<Str>::exact(encoding_value).is_some_and(|name| {
            crate::codec_registry::ascii_codec_call(&[encoding_value], Value::NONE)
                && super::ascii_name(&name)
                    .and_then(encoding)
                    .is_some_and(|found| matches!(found, Encoding::Utf8))
        })
}

pub(super) fn trace_encode(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    if !crate::codec_registry::ascii_codec_call(args, names) {
        return None;
    }
    let text = Gc::<Str>::downcast(this)?;
    if !super::is_ascii(text) {
        return None;
    }
    let data = super::narrow_units(&text)?;
    let result = bytes::from_bytes(rt, data);
    core::hint::black_box(text);
    Some(result)
}

/// Encode a string, returning registry-provided bytes directly without copying.
pub(super) fn encode_method(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    if let Some(result) = trace_encode(rt, this, args, kwnames) {
        return result;
    }
    let args =
        super::methods::arguments(rt, args, kwnames, "encode", &["encoding", "errors"], 0, 0)?;
    rt.check_codec_arguments(args[0], args[1])?;
    dispatch(rt, receiver(this), args[0], args[1], Fallback::Registry)?.into_value(rt)
}

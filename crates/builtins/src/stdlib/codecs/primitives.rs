//! Native stateless and incremental codec building blocks used by `encodings`.

use abi::Value;
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, bytes, int, intern, number, string,
    tuple,
};
use vm::VmThread;

use super::{buffer, pair, parameter, text, utf7};
use crate::module;
use crate::stdlib::clinic::ByteData;

#[derive(Clone, Copy)]
enum Codec {
    Utf8,
    Utf7,
    Utf16,
    Utf16Le,
    Utf16Be,
    Utf32,
    Utf32Le,
    Utf32Be,
    Ascii,
    Latin1,
    Escape,
    RawEscape,
}
impl Codec {
    const fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf7 => "utf-7",
            Self::Utf16 => "utf-16",
            Self::Utf16Le => "utf-16-le",
            Self::Utf16Be => "utf-16-be",
            Self::Utf32 => "utf-32",
            Self::Utf32Le => "utf-32-le",
            Self::Utf32Be => "utf-32-be",
            Self::Ascii => "ascii",
            Self::Latin1 => "latin-1",
            Self::Escape => "unicode_escape",
            Self::RawEscape => "raw_unicode_escape",
        }
    }
}

pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for def in METHODS {
        module::native(&mut vm.rt, module, def)?;
    }
    Ok(())
}

fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

fn encode(rt: &mut Rt, args: &[Value], function: &str, mut codec: Codec) -> PyResult<Value> {
    let source = text(rt, args[0], function, 1)?;
    let errors = parameter(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        function,
        2,
    )?;
    if matches!(codec, Codec::Utf16 | Codec::Utf32) {
        let order = if args.len() > 2 {
            c_int(rt, args[2])?
        } else {
            0
        };
        codec = match (codec, order.signum()) {
            (Codec::Utf16, -1) => Codec::Utf16Le,
            (Codec::Utf16, 1) => Codec::Utf16Be,
            (Codec::Utf32, -1) => Codec::Utf32Le,
            (Codec::Utf32, 1) => Codec::Utf32Be,
            _ => codec,
        };
    }
    let output = if matches!(codec, Codec::Utf7) {
        let output = utf7::encode(rt, source)?;
        bytes::from_bytes(rt, &output)?
    } else {
        let encoding = intern::intern_static(rt, codec.name())?;
        string::encode_builtin(rt, source, encoding, errors)?
    };
    pair(rt, output, string::len(source))
}

fn encoded_buffer(rt: &mut Rt, input: Value) -> PyResult<Vec<u8>> {
    if let Some(s) = Gc::<Str>::downcast(input) {
        let encoding = intern::intern_static(rt, "utf-8")?;
        let output = string::encode_builtin(rt, s, encoding, Value::MISSING)?;
        buffer(rt, output)
    } else {
        buffer(rt, input)
    }
}

#[derive(Clone, Copy)]
enum ResultKind {
    Pair,
    ByteOrder,
}
fn decode(
    rt: &mut Rt,
    args: &[Value],
    function: &str,
    codec: Codec,
    result: ResultKind,
) -> PyResult<Value> {
    let data = if matches!(codec, Codec::Escape | Codec::RawEscape) {
        ByteData::Copied(encoded_buffer(rt, args[0])?)
    } else {
        ByteData::new(rt, args[0], buffer)?
    };
    let errors = parameter(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        function,
        2,
    )?;
    let order_index = matches!(result, ResultKind::ByteOrder);
    let requested_order = if order_index && args.len() > 2 {
        c_int(rt, args[2])?
    } else {
        0
    };
    let mut order = requested_order;
    let final_index = if order_index { 3 } else { 2 };
    let default_final = matches!(
        codec,
        Codec::Ascii | Codec::Latin1 | Codec::Escape | Codec::RawEscape
    );
    let final_chunk = if let Some(&value) = args.get(final_index) {
        number::truthy(rt, value)?
    } else {
        default_final
    };
    if matches!(codec, Codec::Utf7) {
        let errors = Gc::<Str>::downcast(errors)
            .expect("validated errors")
            .to_string();
        let (output, consumed) = utf7::decode(
            rt,
            &data,
            &errors,
            if final_chunk {
                utf7::Mode::Final
            } else {
                utf7::Mode::Incremental
            },
        )?;
        return pair(rt, output, consumed);
    }
    if matches!(codec, Codec::Utf16 | Codec::Utf32) && order == 0 {
        if matches!(codec, Codec::Utf16) {
            if data.starts_with(&[0xff, 0xfe]) {
                order = -1;
            } else if data.starts_with(&[0xfe, 0xff]) {
                order = 1;
            }
        } else {
            if data.starts_with(&[0xff, 0xfe, 0, 0]) {
                order = -1;
            } else if data.starts_with(&[0, 0, 0xfe, 0xff]) {
                order = 1;
            }
        }
    }
    let target = match (codec, requested_order.signum()) {
        (Codec::Utf16, -1) => "utf-16-le",
        (Codec::Utf16, 1) => "utf-16-be",
        (Codec::Utf32, -1) => "utf-32-le",
        (Codec::Utf32, 1) => "utf-32-be",
        _ => codec.name(),
    };
    let encoding = intern::intern_static(rt, target)?;
    let mode = if final_chunk {
        bytes::DecodeMode::Final
    } else {
        bytes::DecodeMode::Incremental
    };
    let (output, consumed) = bytes::decode_builtin_stateful(rt, &data, encoding, errors, mode)?;
    if matches!(result, ResultKind::ByteOrder) {
        let consumed = int::from_i128(rt, consumed as i128)?;
        let order = int::from_i64(rt, i64::from(order))?;
        tuple::from_slice(rt, &[output, consumed, order])
    } else {
        pair(rt, output, consumed)
    }
}

fn readbuffer_encode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    parameter(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        "readbuffer_encode",
        2,
    )?;
    let data = encoded_buffer(rt, args[0])?;
    let output = bytes::from_bytes(rt, &data)?;
    pair(rt, output, data.len())
}
fn escape_encode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if Gc::<bytes::Bytes>::downcast(args[0]).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "escape_encode() argument 1 must be bytes, not {}",
                super::argument_type(rt, args[0])
            ),
        ));
    }
    parameter(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        "escape_encode",
        2,
    )?;
    let data = buffer(rt, args[0])?;
    let mut output = Vec::new();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in &data {
        match b {
            b'\'' | b'\\' => output.extend([b'\\', b]),
            b'\t' => output.extend(b"\\t"),
            b'\n' => output.extend(b"\\n"),
            b'\r' => output.extend(b"\\r"),
            32..=126 => output.push(b),
            _ => output.extend([
                b'\\',
                b'x',
                HEX[usize::from(b >> 4)],
                HEX[usize::from(b & 15)],
            ]),
        }
    }
    let output = bytes::from_bytes(rt, &output)?;
    pair(rt, output, data.len())
}
fn escape_decode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let data = encoded_buffer(rt, args[0])?;
    let errors = parameter(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        "escape_decode",
        2,
    )?;
    let errors = Gc::<Str>::downcast(errors)
        .expect("validated errors")
        .to_string();
    let mut output = Vec::new();
    // The first invalid escape (`_PyBytes_DecodeEscape2`): an unknown character, or an octal
    // value above 0o377.
    let mut first_invalid: Option<u16> = None;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if b != b'\\' {
            output.push(b);
            continue;
        }
        let start = i - 1;
        let Some(&b) = data.get(i) else {
            return Err(rt.raise(Exc::ValueError, "Trailing \\ in string"));
        };
        i += 1;
        match b {
            b'\\' | b'\'' | b'"' => output.push(b),
            b'a' => output.push(7),
            b'b' => output.push(8),
            b'f' => output.push(12),
            b'n' => output.push(10),
            b'r' => output.push(13),
            b't' => output.push(9),
            b'v' => output.push(11),
            b'\n' => {}
            b'0'..=b'7' => {
                let mut value = u16::from(b - b'0');
                for _ in 0..2 {
                    if let Some(&b @ b'0'..=b'7') = data.get(i) {
                        value = value * 8 + u16::from(b - b'0');
                        i += 1;
                    } else {
                        break;
                    }
                }
                if value > 0o377 && first_invalid.is_none() {
                    first_invalid = Some(value);
                }
                output.push(value as u8);
            }
            b'x' => {
                let mut value = 0;
                let mut count = 0;
                while count < 2 && i < data.len() {
                    let Some(n) = char::from(data[i]).to_digit(16) else {
                        break;
                    };
                    value = value * 16 + n as u8;
                    i += 1;
                    count += 1;
                }
                if count == 2 {
                    output.push(value);
                } else {
                    match errors.as_str() {
                        "strict" => {
                            return Err(rt.raise(
                                Exc::ValueError,
                                format_args!("invalid \\x escape at position {start}"),
                            ));
                        }
                        "ignore" => {}
                        "replace" => output.push(b'?'),
                        _ => {
                            return Err(rt.raise(
                                Exc::ValueError,
                                format_args!(
                                    "decoding error; unknown error handling code: {errors}"
                                ),
                            ));
                        }
                    }
                }
            }
            _ => {
                if first_invalid.is_none() {
                    first_invalid = Some(u16::from(b));
                }
                output.extend([b'\\', b]);
            }
        }
    }
    if let Some(escape) = first_invalid {
        // CPython's `PyBytes_DecodeEscape` warns about the first one.
        let message = if escape > 0xff {
            format!(
                "b\"\\{escape:o}\" is an invalid octal escape sequence. Such sequences will not \
                 work in the future. "
            )
        } else {
            format!(
                "b\"\\{}\" is an invalid escape sequence. Such sequences will not work in the \
                 future. ",
                char::from(escape as u8)
            )
        };
        // SAFETY: codec natives run on their interpreter's runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let category = vm.rt.ty(BuiltinType::DeprecationWarning).value(&vm.rt);
        vm.warn(category, &message, 1)?;
    }
    let output = bytes::from_bytes(rt, &output)?;
    pair(rt, output, data.len())
}

macro_rules! encoders {
    ($($function:ident => $codec:ident),* $(,)?) => { $(
        fn $function(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> { encode(rt, args, stringify!($function), Codec::$codec) }
    )* };
}
macro_rules! decoders {
    ($($function:ident => $codec:ident),* $(,)?) => { $(
        fn $function(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> { decode(rt, args, stringify!($function), Codec::$codec, ResultKind::Pair) }
    )* };
}
encoders!(utf_8_encode => Utf8, utf_7_encode => Utf7, utf_16_encode => Utf16, utf_16_le_encode => Utf16Le, utf_16_be_encode => Utf16Be,
    utf_32_encode => Utf32, utf_32_le_encode => Utf32Le, utf_32_be_encode => Utf32Be, ascii_encode => Ascii, latin_1_encode => Latin1,
    unicode_escape_encode => Escape, raw_unicode_escape_encode => RawEscape);
decoders!(utf_8_decode => Utf8, utf_7_decode => Utf7, utf_16_decode => Utf16, utf_16_le_decode => Utf16Le, utf_16_be_decode => Utf16Be,
    utf_32_decode => Utf32, utf_32_le_decode => Utf32Le, utf_32_be_decode => Utf32Be, ascii_decode => Ascii, latin_1_decode => Latin1,
    unicode_escape_decode => Escape, raw_unicode_escape_decode => RawEscape);
fn utf_16_ex_decode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode(
        rt,
        args,
        "utf_16_ex_decode",
        Codec::Utf16,
        ResultKind::ByteOrder,
    )
}
fn utf_32_ex_decode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    decode(
        rt,
        args,
        "utf_32_ex_decode",
        Codec::Utf32,
        ResultKind::ByteOrder,
    )
}

macro_rules! methods {
    ($($name:ident : $max:literal),* $(,)?) => { &[$(MethodDef::method(stringify!($name), NativeFn::Positional { min: 1, max: $max, f: $name }),)*] };
}
static METHODS: &[MethodDef] = methods![
    utf_8_encode:2, utf_7_encode:2, utf_16_encode:3, utf_16_le_encode:2, utf_16_be_encode:2,
    utf_32_encode:3, utf_32_le_encode:2, utf_32_be_encode:2, ascii_encode:2, latin_1_encode:2,
    unicode_escape_encode:2, raw_unicode_escape_encode:2,
    utf_8_decode:3, utf_7_decode:3, utf_16_decode:3, utf_16_le_decode:3, utf_16_be_decode:3,
    utf_32_decode:3, utf_32_le_decode:3, utf_32_be_decode:3, ascii_decode:2, latin_1_decode:2,
    unicode_escape_decode:3, raw_unicode_escape_decode:3, utf_16_ex_decode:4, utf_32_ex_decode:4,
    escape_encode:2, escape_decode:2, readbuffer_encode:2,
];

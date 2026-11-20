//! Unicode error policy objects and the per-interpreter error-handler registry.

use abi::{RootRange, Value};
use objects::codec_registry::{CodecFamily, Direction, ErrorHandler, ErrorRoute};
use objects::string::Str;
use objects::tuple::Tuple;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, bytes, call, container,
    descr, dict, exceptions, int, mro, number, string, tuple,
};
use std::fmt::Write;
use vm::VmThread;

use super::{callable, error_table, get_attr, name};
use crate::module;

const POLICIES: &[&str] = &[
    "strict",
    "ignore",
    "replace",
    "xmlcharrefreplace",
    "backslashreplace",
    "namereplace",
    "surrogateescape",
    "surrogatepass",
];

pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let table = error_table(&mut vm.rt)?;
    for (policy, def) in POLICIES.iter().zip(HANDLERS) {
        let key = string::from_str(&mut vm.rt, policy)?;
        if dict::lookup(&mut vm.rt, table, key)?.is_none() {
            let function = descr::new_native_function(&mut vm.rt, def, Value::NONE)?;
            dict::setitem(&mut vm.rt, table, key, function)?;
        }
    }
    for def in METHODS {
        module::native(&mut vm.rt, module, def)?;
    }
    Ok(())
}

/// `PyCodec_LookupError`: the handler registered under `policy`.
pub fn lookup(rt: &mut Rt, policy: &str) -> PyResult<Value> {
    let table = error_table(rt)?;
    let key = string::from_str(rt, policy)?;
    dict::lookup(rt, table, key)?.ok_or_else(|| {
        rt.raise(
            Exc::LookupError,
            format_args!("unknown error handler name '{policy}'"),
        )
    })
}

fn lookup_error(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let name = name(rt, value, "lookup_error")?;
    lookup(rt, &name)
}

fn register_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = super::text(rt, args[0], "register_error", 1)?;
    super::validate_name(rt, value)?;
    if !callable(rt, args[1]) {
        return Err(rt.raise(Exc::TypeError, "handler must be callable"));
    }
    let table = error_table(rt)?;
    dict::setitem(rt, table, args[0], args[1])?;
    if let Some(handler) = ErrorHandler::from_name(&value.to_string()) {
        rt.override_error_handler(handler);
    }
    Ok(Value::NONE)
}

fn unregister_error(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let policy = name(rt, value, "_unregister_error")?;
    if POLICIES.contains(&policy.as_str()) {
        return Err(rt.raise(
            Exc::ValueError,
            format_args!("cannot un-register built-in error handler '{policy}'"),
        ));
    }
    let table = error_table(rt)?;
    if dict::lookup(rt, table, value)?.is_none() {
        return Ok(Value::FALSE);
    }
    dict::delitem(rt, table, value)?;
    Ok(Value::TRUE)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Encode,
    Decode,
    Translate,
}
fn kind(rt: &Rt, exception: Value) -> Option<Kind> {
    for (ty, kind) in [
        (BuiltinType::UnicodeEncodeError, Kind::Encode),
        (BuiltinType::UnicodeDecodeError, Kind::Decode),
        (BuiltinType::UnicodeTranslateError, Kind::Translate),
    ] {
        if mro::is_subtype(rt.type_of(exception), rt.ty(ty)) {
            return Some(kind);
        }
    }
    None
}
fn unsupported(rt: &mut Rt, exception: Value) -> objects::Raised {
    rt.raise(
        Exc::TypeError,
        format_args!(
            "don't know how to handle {} in error callback",
            rt.type_name(exception)
        ),
    )
}

pub(super) fn invoke_codec(
    rt: &mut Rt,
    family: CodecFamily,
    direction: Direction,
    policy: &str,
    exception: Value,
) -> PyResult<(Value, usize)> {
    let result = match rt.error_route(family, direction, policy) {
        ErrorRoute::Registry => return invoke(rt, policy, exception),
        ErrorRoute::Unknown => {
            return Err(rt.raise(
                Exc::LookupError,
                format_args!("unknown error handler name '{policy}'"),
            ));
        }
        ErrorRoute::Native(handler) => match handler {
            ErrorHandler::Strict => strict(rt, Value::NONE, exception),
            ErrorHandler::Ignore => ignore(rt, Value::NONE, exception),
            ErrorHandler::Replace => replace(rt, Value::NONE, exception),
            ErrorHandler::XmlCharRefReplace => xml(rt, Value::NONE, exception),
            ErrorHandler::BackslashReplace => backslash(rt, Value::NONE, exception),
            ErrorHandler::NameReplace => named(rt, Value::NONE, exception),
            ErrorHandler::SurrogateEscape => surrogateescape(rt, Value::NONE, exception),
            ErrorHandler::SurrogatePass => surrogatepass(rt, Value::NONE, exception),
        }?,
    };
    parse_result(rt, result, exception)
}

pub(super) fn invoke(rt: &mut Rt, policy: &str, exception: Value) -> PyResult<(Value, usize)> {
    let handler = lookup(rt, policy)?;
    let result = call::call(rt, handler, &[exception], Value::NONE)?;
    parse_result(rt, result, exception)
}

fn parse_result(rt: &mut Rt, result: Value, exception: Value) -> PyResult<(Value, usize)> {
    let is_decode = kind(rt, exception) == Some(Kind::Decode);
    let message = if is_decode {
        "decoding error handler must return (str, int) tuple"
    } else {
        "encoding error handler must return (str/bytes, int) tuple"
    };
    let Some(result) = Gc::<Tuple>::downcast(result).filter(|t| tuple::len(*t) == 2) else {
        return Err(rt.raise(Exc::TypeError, message));
    };
    let replacement = tuple::item(result, 0);
    let position = tuple::item(result, 1);
    let valid_replacement = Gc::<Str>::downcast(replacement).is_some()
        || (!is_decode && Gc::<bytes::Bytes>::downcast(replacement).is_some());
    if !valid_replacement || (!is_decode && !rt.has_type_flags(position, TypeFlags::INT_SUBCLASS)) {
        return Err(rt.raise(Exc::TypeError, message));
    }
    let (position, length) = if is_decode {
        // __index__ can execute Python and change the exception's input again.
        let roots = [exception, replacement];
        let mut range = RootRange::new(roots.as_ptr(), roots.len());
        // SAFETY: the roots and range stay in place until the unlink below.
        unsafe { rt.thread_mut().link_roots(&raw mut range) };
        let position = number::index(rt, position);
        // SAFETY: linked above, even if the conversion failed.
        unsafe { rt.thread_mut().unlink_roots(&raw mut range) };
        let position = int::to_i64(position?)
            .and_then(|n| isize::try_from(n).ok())
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C ssize_t",
                )
            })?;
        let source = exceptions::decode_error_object(rt, exception)?;
        (position, bytes::as_bytes(&source).len())
    } else {
        let position = number::index_isize(rt, position, Some(Exc::OverflowError))?;
        let object = get_attr(rt, exception, "object")?;
        // Use the data's own length, without calling __len__ on a str subclass.
        let length = match Gc::<Str>::downcast(object) {
            Some(text) => string::len(text),
            None => match bytes::len(object) {
                Some(length) => length,
                None => container::len(rt, object)?,
            },
        };
        (position, length)
    };
    let adjusted = if position < 0 {
        length as i128 + position as i128
    } else {
        position as i128
    };
    if adjusted < 0 || adjusted > length as i128 {
        return Err(rt.raise(
            Exc::IndexError,
            format_args!("position {adjusted} from error handler out of bounds"),
        ));
    }
    Ok((replacement, adjusted as usize))
}

fn range(rt: &mut Rt, exception: Value, kind: Kind) -> PyResult<(Value, usize, usize)> {
    let object = get_attr(rt, exception, "object")?;
    let len = if kind == Kind::Decode {
        bytes::len(object)
            .ok_or_else(|| rt.raise(Exc::TypeError, "object attribute must be bytes"))?
    } else {
        let Some(s) = Gc::<Str>::downcast(object) else {
            return Err(rt.raise(Exc::TypeError, "object attribute must be str"));
        };
        string::len(s)
    };
    let start_value = get_attr(rt, exception, "start")?;
    let end_value = get_attr(rt, exception, "end")?;
    let start = number::index_isize(rt, start_value, Some(Exc::OverflowError))?.max(0) as usize;
    let end = number::index_isize(rt, end_value, Some(Exc::OverflowError))?.max(1) as usize;
    Ok((object, start.min(len.saturating_sub(1)), end.min(len)))
}
fn result(rt: &mut Rt, output: Value, end: usize) -> PyResult<Value> {
    super::pair(rt, output, end)
}

fn strict(rt: &mut Rt, _: Value, exception: Value) -> PyResult<Value> {
    if !mro::is_subtype(rt.type_of(exception), rt.ty(BuiltinType::BaseException)) {
        return Err(rt.raise(Exc::TypeError, "codec must pass exception instance"));
    }
    Err(rt.raise_value(exception))
}

fn simple(rt: &mut Rt, exception: Value, replacement: Replacement) -> PyResult<Value> {
    let Some(kind) = kind(rt, exception) else {
        return Err(unsupported(rt, exception));
    };
    let (object, start, end) = range(rt, exception, kind)?;
    if matches!(replacement, Replacement::Xml | Replacement::Name) && kind != Kind::Encode {
        return Err(unsupported(rt, exception));
    }
    let mut output = String::new();
    if matches!(replacement, Replacement::Replace) && kind == Kind::Decode {
        output.push('\u{fffd}');
    } else if !matches!(replacement, Replacement::Ignore) {
        let points = if kind == Kind::Decode {
            super::buffer(rt, object)?
                .into_iter()
                .map(u32::from)
                .collect::<Vec<_>>()
        } else {
            string::code_points(Gc::<Str>::downcast(object).expect("checked string")).collect()
        };
        for &cp in &points[start..end.max(start)] {
            match replacement {
                Replacement::Ignore => {}
                Replacement::Replace => output.push(if kind == Kind::Encode {
                    '?'
                } else {
                    '\u{fffd}'
                }),
                Replacement::Xml => {
                    let _ = write!(output, "&#{cp};");
                }
                Replacement::Name => {
                    if let Some(name) = unicode::name(cp) {
                        output.push_str("\\N{");
                        output.push_str(name.as_str());
                        output.push('}');
                    } else {
                        escape(&mut output, cp);
                    }
                }
                Replacement::Backslash => escape(&mut output, cp),
            }
        }
    }
    let output = string::from_str(rt, &output)?;
    result(rt, output, end)
}
#[derive(Clone, Copy)]
enum Replacement {
    Ignore,
    Replace,
    Xml,
    Backslash,
    Name,
}
fn escape(output: &mut String, cp: u32) {
    if cp <= 0xff {
        let _ = write!(output, "\\x{cp:02x}");
    } else if cp <= 0xffff {
        let _ = write!(output, "\\u{cp:04x}");
    } else {
        let _ = write!(output, "\\U{cp:08x}");
    }
}
macro_rules! simple_handlers {
    ($($name:ident => $policy:ident),* $(,)?) => {$ (
        fn $name(rt: &mut Rt, _: Value, exception: Value) -> PyResult<Value> { simple(rt, exception, Replacement::$policy) }
    )*};
}
simple_handlers!(ignore => Ignore, replace => Replace, xml => Xml, backslash => Backslash, named => Name);

fn surrogateescape(rt: &mut Rt, _: Value, exception: Value) -> PyResult<Value> {
    let Some(kind) = kind(rt, exception) else {
        return Err(unsupported(rt, exception));
    };
    let (object, start, end) = range(rt, exception, kind)?;
    match kind {
        Kind::Encode => {
            let text = Gc::<Str>::downcast(object).expect("checked string");
            let mut output = Vec::new();
            for i in start..end {
                let cp = string::code_point_at(text, i);
                if !(0xdc80..=0xdcff).contains(&cp) {
                    return Err(rt.raise_value(exception));
                }
                output.push((cp - 0xdc00) as u8);
            }
            let output = bytes::from_bytes(rt, &output)?;
            result(rt, output, end)
        }
        Kind::Decode => {
            let data = super::buffer(rt, object)?;
            let mut output = Vec::new();
            for &b in data[start..end].iter().take(4) {
                if b < 128 {
                    break;
                }
                output.push(0xdc00 + u32::from(b));
            }
            if output.is_empty() {
                return Err(rt.raise_value(exception));
            }
            let end = start + output.len();
            let output = string::from_code_points(rt, &output)?;
            result(rt, output, end)
        }
        Kind::Translate => Err(unsupported(rt, exception)),
    }
}

#[derive(Clone, Copy)]
enum Format {
    Utf8,
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
}
/// CPython's `get_standard_encoding`: `utf`, an optional `-`/`_`, then `8`, or `16`/`32`
/// alone (native order: little-endian here) or followed by an optional `-`/`_` and
/// `be`/`le` (`CP_UTF8` counts on Windows only). Anything else, such as a truncated
/// `utf-16-`, is not a standard encoding.
fn surrogate_format(encoding: &str) -> Option<Format> {
    let rest = encoding
        .get(..3)
        .filter(|head| head.eq_ignore_ascii_case("utf"))
        .map(|_| &encoding[3..])?;
    let rest = rest
        .strip_prefix('-')
        .or_else(|| rest.strip_prefix('_'))
        .unwrap_or(rest);
    if rest == "8" {
        return Some(Format::Utf8);
    }
    let (little, big, order) = rest
        .strip_prefix("16")
        .map(|order| (Format::Utf16Le, Format::Utf16Be, order))
        .or_else(|| {
            rest.strip_prefix("32")
                .map(|order| (Format::Utf32Le, Format::Utf32Be, order))
        })?;
    if order.is_empty() {
        return Some(little);
    }
    let order = order
        .strip_prefix('-')
        .or_else(|| order.strip_prefix('_'))
        .unwrap_or(order);
    if order.eq_ignore_ascii_case("le") {
        Some(little)
    } else if order.eq_ignore_ascii_case("be") {
        Some(big)
    } else {
        None
    }
}
fn surrogatepass(rt: &mut Rt, _: Value, exception: Value) -> PyResult<Value> {
    let Some(kind) = kind(rt, exception) else {
        return Err(unsupported(rt, exception));
    };
    if kind == Kind::Translate {
        return Err(unsupported(rt, exception));
    }
    let (object, start, end) = range(rt, exception, kind)?;
    let encoding = get_attr(rt, exception, "encoding")?;
    let Some(encoding) =
        Gc::<Str>::downcast(encoding).and_then(|s| surrogate_format(&s.to_string()))
    else {
        return Err(rt.raise_value(exception));
    };
    let width = match encoding {
        Format::Utf8 => 3,
        Format::Utf16Le | Format::Utf16Be => 2,
        _ => 4,
    };
    if kind == Kind::Encode {
        let text = Gc::<Str>::downcast(object).expect("checked string");
        let mut output = Vec::new();
        for i in start..end {
            let cp = string::code_point_at(text, i);
            if !(0xd800..=0xdfff).contains(&cp) {
                return Err(rt.raise_value(exception));
            }
            match encoding {
                Format::Utf8 => output.extend([
                    0xe0 | (cp >> 12) as u8,
                    0x80 | ((cp >> 6) & 63) as u8,
                    0x80 | (cp & 63) as u8,
                ]),
                Format::Utf16Le => output.extend((cp as u16).to_le_bytes()),
                Format::Utf16Be => output.extend((cp as u16).to_be_bytes()),
                Format::Utf32Le => output.extend(cp.to_le_bytes()),
                Format::Utf32Be => output.extend(cp.to_be_bytes()),
            }
        }
        let output = bytes::from_bytes(rt, &output)?;
        result(rt, output, end)
    } else {
        let data = super::buffer(rt, object)?;
        if start + width > data.len() {
            return Err(rt.raise_value(exception));
        }
        let data = &data[start..start + width];
        let cp = match encoding {
            Format::Utf8
                if data[0] == 0xed
                    && (0xa0..=0xbf).contains(&data[1])
                    && (0x80..=0xbf).contains(&data[2]) =>
            {
                ((u32::from(data[0] & 15)) << 12)
                    | (u32::from(data[1] & 63) << 6)
                    | u32::from(data[2] & 63)
            }
            Format::Utf8 => return Err(rt.raise_value(exception)),
            Format::Utf16Le => u32::from(u16::from_le_bytes([data[0], data[1]])),
            Format::Utf16Be => u32::from(u16::from_be_bytes([data[0], data[1]])),
            Format::Utf32Le => u32::from_le_bytes(data.try_into().expect("four bytes")),
            Format::Utf32Be => u32::from_be_bytes(data.try_into().expect("four bytes")),
        };
        if !(0xd800..=0xdfff).contains(&cp) {
            return Err(rt.raise_value(exception));
        }
        let output = string::from_code_points(rt, &[cp])?;
        result(rt, output, start + width)
    }
}

static METHODS: &[MethodDef] = &[
    MethodDef::method(
        "register_error",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: register_error,
        },
    ),
    MethodDef::method("lookup_error", NativeFn::OneArg(lookup_error)),
    MethodDef::method("_unregister_error", NativeFn::OneArg(unregister_error)),
];
static HANDLERS: &[MethodDef] = &[
    MethodDef::method("strict_errors", NativeFn::OneArg(strict)),
    MethodDef::method("ignore_errors", NativeFn::OneArg(ignore)),
    MethodDef::method("replace_errors", NativeFn::OneArg(replace)),
    MethodDef::method("xmlcharrefreplace_errors", NativeFn::OneArg(xml)),
    MethodDef::method("backslashreplace_errors", NativeFn::OneArg(backslash)),
    MethodDef::method("namereplace_errors", NativeFn::OneArg(named)),
    MethodDef::method("surrogateescape", NativeFn::OneArg(surrogateescape)),
    MethodDef::method("surrogatepass", NativeFn::OneArg(surrogatepass)),
];

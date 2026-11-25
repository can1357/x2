//! Private accelerator for the plain header fields shared by http.client and http.server.

use abi::Value;
use objects::{BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, bytes, list, string, tuple};
use vm::VmThread;

pub(super) fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_x2_http")?;
    static FIELDS: MethodDef = MethodDef::method("buffered_fields", NativeFn::Positional {
        min: 3, max: 3, f: buffered_fields,
    });
    crate::module::native(&mut vm.rt, module, &FIELDS)?;
    static HEADER: MethodDef = MethodDef::method("header_line", NativeFn::Positional {
        min: 2, max: 2, f: header_line,
    }).with_trace(|rt, _, args, names| {
        (args.len() == 2 && names.is_none()).then(|| header_line(rt, Value::NONE, args))
    });
    crate::module::native(&mut vm.rt, module, &HEADER)?;
    Ok(module)
}

/// Exact `str` has no overridable encode method and its narrow storage is already
/// Latin-1. Exact `bytes` needs no encoding at all.
enum HeaderPart {
    Text(Gc<string::Str>),
    Bytes(Gc<bytes::Bytes>),
}

impl HeaderPart {
    fn of(rt: &Rt, value: Value) -> Option<Self> {
        if let Some(text) = Gc::exact(value) {
            Some(Self::Text(text))
        } else if rt.is_exact(value, BuiltinType::Bytes) {
            Gc::downcast(value).map(Self::Bytes)
        } else {
            None
        }
    }

    fn units(&self) -> Option<&[u8]> {
        match self {
            Self::Text(text) => string::narrow_units(text),
            Self::Bytes(data) => Some(bytes::as_bytes(data)),
        }
    }
}

/// Common single-valued outgoing header. Accept a strict subset of http.client's
/// validators; in particular *all* CR/LF cases replay their regular expressions.
/// Conversion failures and custom values must take the original path too.
fn header_line(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [name, values] = *args else { return Ok(Value::NONE) };
    let Some(values) = Gc::<tuple::Tuple>::exact(values) else { return Ok(Value::NONE) };
    let &[value] = tuple::as_slice(&values) else { return Ok(Value::NONE) };
    let (Some(name), Some(value)) = (HeaderPart::of(rt, name), HeaderPart::of(rt, value)) else {
        return Ok(Value::NONE);
    };
    let (Some(name), Some(value)) = (name.units(), value.units()) else { return Ok(Value::NONE) };
    if name.is_empty() || !name.iter().all(|b| b.is_ascii_graphic() && *b != b':')
        || memchr::memchr2(b'\r', b'\n', value).is_some()
    {
        return Ok(Value::NONE);
    }
    bytes::from_parts(rt, &[name, b": ", value])
}

/// Limits and incomplete/malformed fields are handled by the Python parser. In particular,
/// it gets to consume exactly the offending line before raising, not a byte more or less.
fn buffered_fields(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [reader, line_limit, field_limit] = *args else { unreachable!("checked arity") };
    if !line_limit.is_int() || !field_limit.is_int() { return Ok(Value::NONE); }
    let (Ok(line_limit), Ok(field_limit)) = (
        usize::try_from(line_limit.as_int()), usize::try_from(field_limit.as_int()),
    ) else { return Ok(Value::NONE) };
    super::io::consume_read_ahead(rt, reader, |rt, bytes| {
        // Don't monopolize the GIL on a user-specified, unusually large window.
        let bytes = &bytes[..bytes.len().min(super::io::DEFAULT_BUFFER_SIZE)];
        let mut offset = 0;
        let mut count = 0;
        // Bound each search by readline's limit. Find the blank line before allocating:
        // partial windows and oversized lines simply replay the original read loop.
        let end = loop {
            let tail = &bytes[offset..];
            let Some(lf) = memchr::memchr(b'\n', &tail[..tail.len().min(line_limit)]) else {
                return Ok(None);
            };
            let end = offset + lf + 1;
            if matches!(&tail[..lf], b"" | b"\r") { break end; }
            if count == field_limit { return Ok(None); }
            count += 1;
            offset = end;
        };
        abi::rooted(rt, 2, |rt, roots| {
            let fields = list::with_capacity(rt, count)?;
            roots.set(0, fields.value(rt));
            for line in bytes[..offset].split_inclusive(|&b| b == b'\n') {
                let body = &line[..line.len() - 1];
                let body = body.strip_suffix(b"\r").unwrap_or(body);
                let Some((name, value)) = field(body) else { return Ok(None) };
                // SAFETY: `field` verified that every name byte is printable ASCII.
                let key = unsafe { string::from_ascii_unchecked(rt, name)? };
                roots.set(1, key);
                let value = string::from_latin1(rt, value)?;
                let pair = tuple::from_slice(rt, &[key, value])?;
                list::append(rt, fields, pair)?;
            }
            Ok(Some((end, fields.value(rt))))
        })
    })
}

/// Compat32 raw fields: printable ASCII name, first colon, discard only leading OWS.
/// Keep the reference parser for defects, continuations and MIME types with submessages.
fn field(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let colon = memchr::memchr(b':', body)?;
    let name = &body[..colon];
    if name.is_empty() || !name.iter().all(u8::is_ascii_graphic) { return None; }
    let raw = &body[colon + 1..];
    if memchr::memchr(b'\r', raw).is_some() { return None; }
    let start = raw.iter().position(|b| !matches!(b, b' ' | b'\t')).unwrap_or(raw.len());
    let value = &raw[start..];
    if name.eq_ignore_ascii_case(b"content-type") {
        // Unusual whitespace (including non-ASCII Latin-1) has Python str.strip rules.
        let media = value.split(|&b| b == b';').next()?;
        if !media.iter().all(|&b| b.is_ascii_graphic() || matches!(b, b' ' | b'\t'))
            || media.get(..8).is_some_and(|p| p.eq_ignore_ascii_case(b"message/"))
            || media.get(..10).is_some_and(|p| p.eq_ignore_ascii_case(b"multipart/"))
        { return None; }
    }
    Some((name, value))
}

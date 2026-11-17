//! The native `_json` accelerator: string escaping, `scanstring`, `make_scanner` and
//! `make_encoder`, following `CPython` 3.15's `Modules/_json.c` operation for operation.
//!
//! Strings are processed as code points, so every reported position is a code-point
//! index as in `CPython`. Encoder output is accumulated in one code-point buffer and
//! becomes a single `str` (the encoder returns a one-item tuple, like `CPython`).

use abi::Value;
use objects::{Exc, Gc, PyResult, Raised, Rt, attribute, int, intern, string, tuple};
use vm::VmThread;

use super::clinic::{self, Signature};

mod encoder;
mod scanner;

const HEX: &[u8; 16] = b"0123456789abcdef";

/// `S_CHAR`: printable ASCII that needs no escape.
const fn plain(c: u32) -> bool {
    c >= 0x20 && c <= 0x7e && c != b'\\' as u32 && c != b'"' as u32
}

/// The two-character escape of `c`, if it has one.
const fn short_escape(c: u32) -> Option<u8> {
    match c {
        0x5c => Some(b'\\'),
        0x22 => Some(b'"'),
        0x08 => Some(b'b'),
        0x0c => Some(b'f'),
        0x0a => Some(b'n'),
        0x0d => Some(b'r'),
        0x09 => Some(b't'),
        _ => None,
    }
}

fn push_u_escape(out: &mut Vec<u32>, unit: u32) {
    out.extend([u32::from(b'\\'), u32::from(b'u')]);
    for shift in [12, 8, 4, 0] {
        out.push(u32::from(HEX[((unit >> shift) & 0xf) as usize]));
    }
}

/// `ascii_escape_unicode`: appends the quoted, ASCII-only JSON form of `text`.
pub(crate) fn escape_ascii_into(text: Gc<string::Str>, out: &mut Vec<u32>) {
    out.push(u32::from(b'"'));
    for c in string::code_points(text) {
        if plain(c) {
            out.push(c);
        } else if let Some(escape) = short_escape(c) {
            out.extend([u32::from(b'\\'), u32::from(escape)]);
        } else if c >= 0x1_0000 {
            let value = c - 0x1_0000;
            push_u_escape(out, 0xd800 | (value >> 10));
            push_u_escape(out, 0xdc00 | (value & 0x3ff));
        } else {
            push_u_escape(out, c);
        }
    }
    out.push(u32::from(b'"'));
}

/// `escape_unicode`: appends the quoted JSON form of `text`, keeping non-ASCII as is.
pub(crate) fn escape_into(text: Gc<string::Str>, out: &mut Vec<u32>) {
    out.push(u32::from(b'"'));
    for c in string::code_points(text) {
        if let Some(escape) = short_escape(c) {
            out.extend([u32::from(b'\\'), u32::from(escape)]);
        } else if c <= 0x1f {
            push_u_escape(out, c);
        } else {
            out.push(c);
        }
    }
    out.push(u32::from(b'"'));
}

/// `TypeError: first argument must be a string, not T`.
fn not_a_string(rt: &mut Rt, value: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "first argument must be a string, not {}",
            rt.type_name(value)
        ),
    )
}

/// `TypeError: name() argument must be str, not T`: a clinic `str` parameter of a `METH_O`
/// function.
fn not_str_argument(rt: &mut Rt, name: &str, value: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!("{name}() argument must be str, not {}", rt.type_name(value)),
    )
}

fn encode_basestring_ascii(rt: &mut Rt, _: Value, text: Value) -> PyResult<Value> {
    let Some(text) = Gc::<string::Str>::downcast(text) else {
        return Err(not_str_argument(rt, "encode_basestring_ascii", text));
    };
    let mut out = Vec::with_capacity(string::len(text) + 2);
    escape_ascii_into(text, &mut out);
    string::from_code_points(rt, &out)
}

fn encode_basestring(rt: &mut Rt, _: Value, text: Value) -> PyResult<Value> {
    let Some(text) = Gc::<string::Str>::downcast(text) else {
        return Err(not_str_argument(rt, "encode_basestring", text));
    };
    let mut out = Vec::with_capacity(string::len(text) + 2);
    escape_into(text, &mut out);
    string::from_code_points(rt, &out)
}

/// `raise_errmsg`: raises `json.decoder.JSONDecodeError(message, text, position)`.
pub(crate) fn decode_error(rt: &mut Rt, message: &str, text: Value, position: isize) -> Raised {
    match decode_error_instance(rt, message, text, position) {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

fn decode_error_instance(
    rt: &mut Rt,
    message: &str,
    text: Value,
    position: isize,
) -> PyResult<Value> {
    let module = rt.import_module("json.decoder")?;
    let name = intern::intern_static(rt, "JSONDecodeError")?;
    let class = attribute::getattr(rt, module, name)?;
    let message = string::from_str(rt, message)?;
    let position = int::from_i64(rt, position as i64)?;
    rt.call(class, &[message, text, position])
}

/// `StopIteration(position)`, the scanner's "no value here" signal.
pub(crate) fn stop_iteration(rt: &mut Rt, position: isize) -> Raised {
    match int::from_i64(rt, position as i64) {
        Ok(value) => rt.raise(Exc::StopIteration, value),
        Err(raised) => raised,
    }
}

/// `%T`: the fully qualified name of `value`'s type (`__qualname__`, prefixed by a
/// `__module__` other than `builtins` and `__main__`).
pub(crate) fn qualified_type_name(rt: &mut Rt, value: Value) -> PyResult<String> {
    let ty = rt.type_of(value).value(rt);
    let qualname_key = intern::intern_static(rt, "__qualname__")?;
    let qualname = attribute::getattr(rt, ty, qualname_key)?;
    let qualname = Gc::<string::Str>::downcast(qualname)
        .map_or_else(|| rt.type_name(value).to_string(), |name| name.to_string());
    let module_key = intern::intern_static(rt, "__module__")?;
    let module = attribute::getattr(rt, ty, module_key)?;
    Ok(match Gc::<string::Str>::downcast(module) {
        Some(module) if !matches!(module.to_string().as_str(), "builtins" | "__main__") => {
            format!("{}.{qualname}", *module)
        }
        _ => qualname,
    })
}

/// `_PyErr_FormatNote`: re-raises the pending exception with the note `note` builds.
pub(crate) fn add_note(rt: &mut Rt, note: impl FnOnce(&mut Rt) -> PyResult<String>) -> Raised {
    let exception = rt.take_exception();
    let added = note(rt).and_then(|note| {
        let note = string::from_str(rt, &note)?;
        let name = intern::intern_static(rt, "add_note")?;
        let method = attribute::getattr(rt, exception, name)?;
        rt.call(method, &[note])
    });
    match added {
        Ok(_) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// `PyArg_ParseTupleAndKeywords` binding for an all-positional-or-keyword signature.
///
/// Fills the given arguments (`MISSING` elsewhere) after the "takes at most" check. Callers
/// convert in order, raise [`missing`] for absent required parameters, then
/// [`Bound::finish`] reports an unexpected keyword, as `CPython` does after converting.
pub(crate) struct Bound<const N: usize> {
    /// The bound arguments, `MISSING` where absent.
    pub(crate) values: [Value; N],
    unexpected: Option<(Value, Option<usize>)>,
}

impl<const N: usize> Bound<N> {
    pub(crate) fn new(
        rt: &mut Rt,
        name: &str,
        names: [&str; N],
        args: &[Value],
        kwnames: Value,
    ) -> PyResult<Self> {
        let keys = Gc::<tuple::Tuple>::downcast(kwnames);
        let keywords = keys.map_or(0, tuple::len);
        let positional = args.len() - keywords;
        if args.len() > N {
            let plural = if N == 1 { "" } else { "s" };
            // bpo-31229: "keyword" when every argument was passed by keyword.
            let kind = if positional == 0 { "keyword " } else { "" };
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() takes at most {N} {kind}argument{plural} ({} given)",
                    args.len()
                ),
            ));
        }
        let mut values = [Value::MISSING; N];
        values[..positional].copy_from_slice(&args[..positional]);
        let mut unexpected = None;
        for index in 0..keywords {
            let key = tuple::item(keys.expect("keyword names"), index);
            let slot = names
                .iter()
                .position(|parameter| crate::module::name_is(key, parameter));
            match slot {
                Some(slot) if slot >= positional => values[slot] = args[positional + index],
                _ => {
                    if unexpected.is_none() {
                        unexpected = Some((key, slot));
                    }
                }
            }
        }
        Ok(Self { values, unexpected })
    }

    pub(crate) fn finish(&self, rt: &mut Rt, name: &str) -> PyResult<()> {
        let Some((key, slot)) = self.unexpected else {
            return Ok(());
        };
        let key = Gc::<string::Str>::downcast(key).map_or_else(String::new, |key| key.to_string());
        Err(rt.raise(
            Exc::TypeError,
            match slot {
                Some(slot) => format!(
                    "argument for {name}() given by name ('{key}') and position ({})",
                    slot + 1
                ),
                None => format!("{name}() got an unexpected keyword argument '{key}'"),
            },
        ))
    }
}

/// `TypeError: name() missing required argument 'parameter' (pos N)`.
pub(crate) fn missing(rt: &mut Rt, name: &str, parameter: &str, index: usize) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "{name}() missing required argument '{parameter}' (pos {})",
            index + 1
        ),
    )
}

static SCANSTRING_SIGNATURE: Signature = Signature {
    name: "scanstring",
    qualified: "_json.scanstring",
    params: &["pystr", "end", "strict"],
    positional_only: 3,
    positional: 3,
    required: 2,
};

fn scanstring(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [pystr, end, strict] = clinic::bind::<3>(rt, &SCANSTRING_SIGNATURE, args, kwnames)?;
    let Some(text) = Gc::<string::Str>::downcast(pystr) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "scanstring() argument 1 must be str, not {}",
                rt.type_name(pystr)
            ),
        ));
    };
    let end = objects::number::index_isize(rt, end, Some(Exc::OverflowError))?;
    let strict = clinic::flag(rt, strict, true)?;
    let points: Vec<u32> = string::code_points(text).collect();
    let (value, next) = scanner::scanstring(rt, &points, pystr, end, strict)?;
    let next = int::from_i64(rt, next as i64)?;
    tuple::from_slice(rt, &[value, next])
}

static ENCODE_BASESTRING_ASCII: objects::MethodDef = objects::MethodDef::method(
    "encode_basestring_ascii",
    objects::NativeFn::OneArg(encode_basestring_ascii),
)
.with_doc(
    "encode_basestring_ascii($module, pystr, /)\n--\n\nReturn an ASCII-only JSON representation of a Python string",
);
static ENCODE_BASESTRING: objects::MethodDef = objects::MethodDef::method(
    "encode_basestring",
    objects::NativeFn::OneArg(encode_basestring),
)
.with_doc(
    "encode_basestring($module, pystr, /)\n--\n\nReturn a JSON representation of a Python string",
);
static SCANSTRING: objects::MethodDef =
    objects::MethodDef::method("scanstring", objects::NativeFn::Keywords(scanstring)).with_doc(
        "scanstring($module, pystr, end, strict=True, /)\n--\n\nScan the string s for a JSON string.\n\nEnd is the index of the character in s after the quote that started the\nJSON string. Unescapes all valid JSON string escape sequences and raises\nValueError on attempt to decode an invalid string. If strict is False\nthen literal control characters are allowed in the string.\n\nReturns a tuple of the decoded string and the index of the character in\ns after the end quote.",
    );

/// Which native escaper a callable is, if it is one of this module's two functions.
#[derive(Clone, Copy)]
pub(crate) enum FastEscape {
    /// `encode_basestring_ascii`.
    Ascii,
    /// `encode_basestring`.
    Unicode,
}

/// `CPython`'s `fast_encode` detection: the encoder is one of the native escapers.
pub(crate) fn fast_escape(encoder: Value) -> Option<FastEscape> {
    let def = objects::descr::native_def(encoder)?;
    if core::ptr::eq(def, &ENCODE_BASESTRING_ASCII) {
        Some(FastEscape::Ascii)
    } else if core::ptr::eq(def, &ENCODE_BASESTRING) {
        Some(FastEscape::Unicode)
    } else {
        None
    }
}

/// Creates `_json` with its two native types (`make_scanner`, `make_encoder`).
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_json")?;
    let doc = string::from_str(&mut vm.rt, "json speedups\n")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in [&ENCODE_BASESTRING_ASCII, &ENCODE_BASESTRING, &SCANSTRING] {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    let scanner = scanner::install(vm)?;
    crate::module::add(vm, module, "make_scanner", scanner)?;
    let encoder = encoder::install(vm)?;
    crate::module::add(vm, module, "make_encoder", encoder)?;
    Ok(module)
}

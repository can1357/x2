//! The native `_json` accelerator: string escaping, `scanstring`, `make_scanner` and
//! `make_encoder`, following `CPython` 3.15's `Modules/_json.c` operation for operation.
//!
//! Strings are processed as code points, so every reported position is a code-point
//! index as in `CPython`. Encoder output uses UTF-8 unless it contains an unescaped
//! surrogate, and becomes a single `str` (in a one-item tuple, like `CPython`).

use abi::Value;
use objects::json::{Text, plain, short_escape, narrow_runs};
use objects::{Exc, Gc, PyResult, Raised, Rt, attribute, int, intern, string, tuple};
use vm::VmThread;

use super::clinic::{self, Signature};

mod encoder;
mod scanner;

const HEX: &[u8; 16] = b"0123456789abcdef";

/// JSON text is normally valid UTF-8. Promote only if `ensure_ascii=False`, custom
/// separators, or a callback actually writes a surrogate that Rust's `str` cannot hold.
#[derive(Clone)]
enum Output {
    Utf8(Text),
    Wide(Vec<u32>),
}

impl Output {
    fn new(capacity: usize) -> Self {
        Self::Utf8(Text::with_capacity(capacity))
    }

    #[inline(always)]
    fn ascii(&mut self, bytes: &[u8]) {
        match self {
            Self::Utf8(out) => out.ascii(bytes),
            Self::Wide(out) => out.extend(bytes.iter().copied().map(u32::from)),
        }
    }

    #[inline(always)]
    fn byte(&mut self, byte: u8) {
        debug_assert!(byte.is_ascii());
        match self {
            Self::Utf8(out) => out.byte(byte),
            Self::Wide(out) => out.push(u32::from(byte)),
        }
    }

    fn wide(&mut self) -> &mut Vec<u32> {
        if let Self::Utf8(text) = self {
            *self = Self::Wide(text.as_str().chars().map(u32::from).collect());
        }
        let Self::Wide(out) = self else {
            unreachable!()
        };
        out
    }

    fn point(&mut self, c: u32) {
        match self {
            Self::Utf8(out) => match char::from_u32(c) {
                Some(ch) => out.push_char(ch),
                None => self.wide().push(c),
            },
            Self::Wide(out) => out.push(c),
        }
    }

    fn text(&mut self, text: Gc<string::Str>) {
        if string::is_ascii(text) {
            self.ascii(string::narrow_units(&text).expect("ASCII storage"));
        } else {
            for c in string::code_points(text) {
                self.point(c);
            }
        }
    }

    /// `"text"` when `text` needs no escape in any mode; `false`, writing nothing, otherwise.
    #[inline(always)]
    fn plain_string(&mut self, text: Gc<string::Str>) -> bool {
        match self {
            Self::Utf8(out) => out.plain_string(text),
            Self::Wide(_) => false,
        }
    }

    fn append(&mut self, other: &Self) {
        match other {
            Self::Utf8(text) => match self {
                Self::Utf8(out) => out.append(text),
                Self::Wide(out) => out.extend(text.as_str().chars().map(u32::from)),
            },
            Self::Wide(points) => self.wide().extend_from_slice(points),
        }
    }

    fn finish(self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Self::Utf8(text) => text.finish(rt),
            Self::Wide(points) => string::from_code_points(rt, &points),
        }
    }
}

fn push_u_escape(out: &mut Output, unit: u32) {
    out.ascii(&[
        b'\\',
        b'u',
        HEX[((unit >> 12) & 15) as usize],
        HEX[((unit >> 8) & 15) as usize],
        HEX[((unit >> 4) & 15) as usize],
        HEX[(unit & 15) as usize],
    ]);
}

fn quote_into(text: Gc<string::Str>, mode: FastEscape, out: &mut Output) {
    if out.plain_string(text) {
        return;
    }
    out.byte(b'"');
    if let Some(bytes) = string::narrow_units(&text) {
        narrow_runs(bytes, |run, special| {
            out.ascii(run.as_bytes());
            if let Some(byte) = special { escape_point(u32::from(byte), mode, out); }
        });
    } else {
        for c in string::code_points(text) {
            if plain(c) {
                out.byte(c as u8);
            } else {
                escape_point(c, mode, out);
            }
        }
    }
    out.byte(b'"');
}

fn escape_point(c: u32, mode: FastEscape, out: &mut Output) {
    if let Some(escape) = short_escape(c) {
        out.ascii(&[b'\\', escape]);
    } else if c < 32 || matches!(mode, FastEscape::Ascii) {
        if c >= 0x1_0000 {
            let value = c - 0x1_0000;
            push_u_escape(out, 0xd800 | (value >> 10));
            push_u_escape(out, 0xdc00 | (value & 0x3ff));
        } else {
            push_u_escape(out, c);
        }
    } else {
        out.point(c);
    }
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
    let mut out = Output::new(string::len(text) + 2);
    quote_into(text, FastEscape::Ascii, &mut out);
    out.finish(rt)
}

fn encode_basestring(rt: &mut Rt, _: Value, text: Value) -> PyResult<Value> {
    let Some(text) = Gc::<string::Str>::downcast(text) else {
        return Err(not_str_argument(rt, "encode_basestring", text));
    };
    let mut out = Output::new(string::len(text) + 2);
    quote_into(text, FastEscape::Unicode, &mut out);
    out.finish(rt)
}

thread_local! {
    /// Set while a compiled trace decodes through `_json.decode`'s trace body, which must not
    /// run Python code: an error then only unwinds to the body, which declines, and the
    /// interpreter's call raises it.
    static TRACED_DECODE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether a trace body is decoding ([`TRACED_DECODE`]).
pub(crate) fn traced_decode() -> bool {
    TRACED_DECODE.get()
}

/// Runs `body` as a trace body's decode ([`TRACED_DECODE`]).
pub(crate) fn tracing_decode<R>(body: impl FnOnce() -> R) -> R {
    TRACED_DECODE.set(true);
    let result = body();
    TRACED_DECODE.set(false);
    result
}

/// `raise_errmsg`: raises `json.decoder.JSONDecodeError(message, text, position)`.
pub(crate) fn decode_error(rt: &mut Rt, message: &str, text: Value, position: isize) -> Raised {
    if traced_decode() {
        // The trace body declines: the interpreter's call raises the real error.
        return rt.raise(Exc::ValueError, objects::ErrArg::Empty);
    }
    let instance = int::from_i64(rt, position as i64)
        .and_then(|position| decode_error_instance(rt, message, text, position));
    match instance {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// `json.decoder.JSONDecodeError(message, text, position)`.
fn decode_error_instance(
    rt: &mut Rt,
    message: &str,
    text: Value,
    position: Value,
) -> PyResult<Value> {
    let module = rt.import_module("json.decoder")?;
    let name = intern::intern_static(rt, "JSONDecodeError")?;
    let class = attribute::getattr(rt, module, name)?;
    let message = string::from_str(rt, message)?;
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
        let mut values = Value::padded::<N>(&args[..positional]);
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
    let (value, next) = scanner::scanstring(rt, text, pystr, end, strict)?;
    let next = int::from_i64(rt, next as i64)?;
    tuple::from_slice(rt, &[value, next])
}

static ENCODE_BASESTRING_ASCII: objects::MethodDef = objects::MethodDef::method(
    "encode_basestring_ascii",
    objects::NativeFn::OneArg(encode_basestring_ascii),
);
static ENCODE_BASESTRING: objects::MethodDef = objects::MethodDef::method(
    "encode_basestring",
    objects::NativeFn::OneArg(encode_basestring),
);
static SCANSTRING: objects::MethodDef =
    objects::MethodDef::method("scanstring", objects::NativeFn::Keywords(scanstring));
static DECODE: objects::MethodDef = objects::MethodDef::method(
    "decode",
    objects::NativeFn::Positional {
        min: 3,
        max: 3,
        f: scanner::decode,
    },
)
.with_trace(scanner::trace_decode);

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
    for definition in [
        &ENCODE_BASESTRING_ASCII,
        &ENCODE_BASESTRING,
        &SCANSTRING,
        &DECODE,
    ] {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    let scanner = scanner::install(vm)?;
    crate::module::add(vm, module, "make_scanner", scanner)?;
    let encoder = encoder::install(vm)?;
    crate::module::add(vm, module, "make_encoder", encoder)?;
    Ok(module)
}

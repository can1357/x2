//! The codec functions of `unicodeobject.h` and the `codecs.h` registry, over x2's
//! `_codecs` module and its builtin codecs.

#![expect(non_upper_case_globals, reason = "CPython C API names")]

use core::ffi::{c_char, c_int, c_void};
use core::ptr::null_mut;

use abi::Value;
use objects::string::{self, Str};
use objects::{Exc, Gc, PyResult, Rt, attribute, bytes, call, dict, intern, mro, tuple};
use vm::VmThread;

use crate::ffi::{Py_ssize_t, PyObject};
use crate::mirror::{self, ret, ret_int};
use crate::refcnt;
use crate::unicode::{bad_argument, c_bytes, name_value, raw_bytes, str_arg};

/// `Py_CLEANUP_SUPPORTED`: a converter result asking for a cleanup call.
const Py_CLEANUP_SUPPORTED: c_int = 0x20000;

/// `Py_hexdigits`: the lowercase hexadecimal digits.
#[unsafe(no_mangle)]
pub static mut Py_hexdigits: *const c_char = c"0123456789abcdef".as_ptr();

/// `sys.modules[name]` after importing `name`.
pub(crate) fn import(rt: &mut Rt, name: &str) -> PyResult<Value> {
    let key = string::from_str(rt, name)?;
    // SAFETY: exported functions run on the interpreter's runtime, the first field of its VmThread.
    let modules = unsafe { VmThread::from_rt(rt) }.modules();
    // An already imported module (the `_codecs` of every decode call) skips the import system.
    if let Some(modules) = Gc::<dict::Dict>::downcast(modules)
        && let Some(key) = Gc::<Str>::downcast(key)
        && let Some(module) = dict::get_str(modules, key)
    {
        return Ok(module);
    }
    let globals = dict::new(rt)?;
    let fromlist = tuple::from_slice(rt, &[])?;
    let level = Value::int(0).expect("zero is immediate");
    // SAFETY: exported functions run on the interpreter's runtime, the first field of its VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm::import::import_name(vm, key, globals, Value::NONE, fromlist, level)?;
    // SAFETY: as above.
    let modules = unsafe { VmThread::from_rt(rt) }.modules();
    let found = match Gc::<dict::Dict>::downcast(modules) {
        Some(modules) => dict::lookup(rt, modules, key)?,
        None => None,
    };
    found.ok_or_else(|| rt.raise(Exc::KeyError, key))
}

/// Calls `_codecs.name(*args)`.
pub(crate) fn codecs_call(rt: &mut Rt, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let module = import(rt, "_codecs")?;
    let key = intern::intern_static(rt, name)?;
    let function = attribute::getattr(rt, module, key)?;
    call::call(rt, function, args, Value::NONE)
}

/// An errors argument for `_codecs` functions: `None` (strict) for NULL.
unsafe fn errors_arg(rt: &mut Rt, errors: *const c_char) -> PyResult<Value> {
    if errors.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: valid C string (caller contract).
    unsafe { name_value(rt, errors) }
}

/// Item `index` of a tuple result.
fn item(rt: &mut Rt, result: Value, index: usize) -> PyResult<Value> {
    match Gc::<tuple::Tuple>::downcast(result) {
        Some(items) if tuple::len(items) > index => Ok(tuple::item(items, index)),
        _ => Err(rt.raise(Exc::TypeError, "codec must return a tuple")),
    }
}

/// `_codecs.name(data, errors, final)` → `(text, consumed)`.
///
/// # Safety
/// `errors` is null or a valid C string.
pub(crate) unsafe fn decode_stateful(
    rt: &mut Rt,
    name: &'static str,
    data: &[u8],
    errors: *const c_char,
    is_final: bool,
) -> PyResult<(Value, isize)> {
    if name == "utf_8_decode" {
        // Valid UTF-8 needs no codec: the errors handler only matters when decoding fails.
        let valid = match core::str::from_utf8(data) {
            Ok(text) => Some(text),
            // An incomplete trailing sequence stays unconsumed when the input is not final.
            Err(error) if !is_final && error.error_len().is_none() => {
                // SAFETY: `from_utf8` validated the bytes up to `valid_up_to`.
                Some(unsafe { core::str::from_utf8_unchecked(&data[..error.valid_up_to()]) })
            }
            Err(_) => None,
        };
        if let Some(text) = valid {
            return Ok((string::from_str(rt, text)?, text.len().cast_signed()));
        }
    }
    let input = bytes::from_bytes(rt, data)?;
    // SAFETY: caller contract.
    let errors = unsafe { errors_arg(rt, errors) }?;
    let result = codecs_call(rt, name, &[input, errors, Value::from_bool(is_final)])?;
    let text = item(rt, result, 0)?;
    let consumed = item(rt, result, 1)?;
    let consumed = crate::unicode::ssize_of(rt, consumed)?;
    Ok((text, consumed))
}

/// `_codecs.name(data, errors)[0]`.
unsafe fn decode_simple(
    rt: &mut Rt,
    name: &'static str,
    data: &[u8],
    errors: *const c_char,
) -> PyResult<Value> {
    // Input every byte of which decodes needs no codec: the errors handler only matters when
    // decoding fails.
    match name {
        "latin_1_decode" => {
            let points: Vec<u32> = data.iter().map(|&byte| u32::from(byte)).collect();
            return string::from_code_points(rt, &points);
        }
        "ascii_decode" if data.is_ascii() => {
            // SAFETY: ASCII bytes are valid UTF-8.
            return string::from_str(rt, unsafe { core::str::from_utf8_unchecked(data) });
        }
        _ => {}
    }
    let input = bytes::from_bytes(rt, data)?;
    // SAFETY: caller contract.
    let errors = unsafe { errors_arg(rt, errors) }?;
    let result = codecs_call(rt, name, &[input, errors])?;
    item(rt, result, 0)
}

/// The bytes behind a `(s, size)` pair of a decode function.
unsafe fn input<'a>(s: *const c_char, size: Py_ssize_t) -> &'a [u8] {
    // SAFETY: `s` holds `size` bytes (caller contract).
    unsafe { raw_bytes(s, size.max(0) as usize) }
}

/// Encodes the string behind `unicode` with a fixed codec and errors name.
unsafe fn encode_with(
    rt: &mut Rt,
    unicode: *mut PyObject,
    encoding: &'static str,
    errors: Value,
) -> PyResult<Value> {
    // SAFETY: valid object (caller contract).
    let text = unsafe { str_arg(rt, unicode) }?;
    let encoding = intern::intern_static(rt, encoding)?;
    let encoded = string::encode(rt, text, encoding, errors)?;
    bytes::from_bytes(rt, &encoded)
}

/// `PyUnicode_Decode`: decodes `size` bytes with `encoding` (UTF-8 for NULL).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Decode(
    s: *const c_char,
    size: Py_ssize_t,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid or null names (C contract).
        let (encoding, errors) = unsafe { (name_value(rt, encoding)?, name_value(rt, errors)?) };
        // SAFETY: `s` holds `size` bytes (C contract).
        bytes::decode(rt, unsafe { input(s, size) }, encoding, errors)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_FromEncodedObject`: decodes a bytes-like object (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromEncodedObject(
    obj: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let value = unsafe { mirror::value(rt, obj) }?;
        if Gc::<Str>::downcast(value).is_some() {
            return Err(rt.raise(Exc::TypeError, "decoding str is not supported"));
        }
        let data = if let Some(data) = bytes_payload(value) {
            data
        } else if crate::buffer::has_buffer(rt, value) {
            objects::buffer::to_vec(rt, value)?
        } else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "decoding to str: need a bytes-like object, {} found",
                    rt.type_name(value)
                ),
            ));
        };
        if data.is_empty() {
            return string::from_str(rt, "");
        }
        // SAFETY: valid or null names (C contract).
        let (encoding, errors) = unsafe { (name_value(rt, encoding)?, name_value(rt, errors)?) };
        bytes::decode(rt, &data, encoding, errors)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// A copy of the payload of a `bytes` value.
fn bytes_payload(value: Value) -> Option<Vec<u8>> {
    Gc::<objects::bytes::Bytes>::downcast(value).map(|data| bytes::as_bytes(&data).to_vec())
}

/// `PyUnicode_AsEncodedString`: `unicode.encode(encoding, errors)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsEncodedString(
    unicode: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let text = unsafe { str_arg(rt, unicode) }?;
        // SAFETY: valid or null names (C contract).
        let (encoding, errors) = unsafe { (name_value(rt, encoding)?, name_value(rt, errors)?) };
        let encoded = string::encode(rt, text, encoding, errors)?;
        bytes::from_bytes(rt, &encoded)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

macro_rules! decoder {
    ($name:ident, $codec:literal, $doc:literal) => {
        #[doc = $doc]
        #[doc = ""]
        #[doc = "# Safety"]
        #[doc = "Exported-function contract: the arguments are valid as CPython documents them."]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            s: *const c_char,
            size: Py_ssize_t,
            errors: *const c_char,
        ) -> *mut PyObject {
            // SAFETY: exported-function contract.
            let rt = unsafe { crate::rt() };
            // SAFETY: `s` holds `size` bytes; `errors` is null or valid (C contract).
            let result = unsafe { decode_simple(rt, $codec, input(s, size), errors) };
            // SAFETY: after init.
            unsafe { ret(rt, result) }
        }
    };
}

decoder!(
    PyUnicode_DecodeUnicodeEscape,
    "unicode_escape_decode",
    "`PyUnicode_DecodeUnicodeEscape`: decodes `\\` escapes (new reference)."
);
decoder!(
    PyUnicode_DecodeRawUnicodeEscape,
    "raw_unicode_escape_decode",
    "`PyUnicode_DecodeRawUnicodeEscape`: decodes `\\u`/`\\U` escapes (new reference)."
);
decoder!(
    PyUnicode_DecodeLatin1,
    "latin_1_decode",
    "`PyUnicode_DecodeLatin1`: decodes Latin-1 (new reference)."
);
decoder!(
    PyUnicode_DecodeASCII,
    "ascii_decode",
    "`PyUnicode_DecodeASCII`: decodes ASCII (new reference)."
);

macro_rules! stateful_decoder {
    ($name:ident, $stateful:ident, $codec:literal, $doc:literal, $doc_stateful:literal) => {
        #[doc = $doc]
        #[doc = ""]
        #[doc = "# Safety"]
        #[doc = "Exported-function contract: the arguments are valid as CPython documents them."]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            s: *const c_char,
            size: Py_ssize_t,
            errors: *const c_char,
        ) -> *mut PyObject {
            // SAFETY: forwards the C contract.
            unsafe { $stateful(s, size, errors, null_mut()) }
        }

        #[doc = $doc_stateful]
        #[doc = ""]
        #[doc = "# Safety"]
        #[doc = "Exported-function contract: the arguments are valid as CPython documents them."]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $stateful(
            s: *const c_char,
            size: Py_ssize_t,
            errors: *const c_char,
            consumed: *mut Py_ssize_t,
        ) -> *mut PyObject {
            // SAFETY: exported-function contract.
            let rt = unsafe { crate::rt() };
            let whole = consumed.is_null();
            // SAFETY: `s` holds `size` bytes; `errors` is null or valid (C contract).
            let decoded = unsafe { decode_stateful(rt, $codec, input(s, size), errors, whole) };
            let result = decoded.map(|(text, used)| {
                if !consumed.is_null() {
                    // SAFETY: valid out-pointer (C contract).
                    unsafe { *consumed = used };
                }
                text
            });
            // SAFETY: after init.
            unsafe { ret(rt, result) }
        }
    };
}

stateful_decoder!(
    PyUnicode_DecodeUTF8,
    PyUnicode_DecodeUTF8Stateful,
    "utf_8_decode",
    "`PyUnicode_DecodeUTF8`: decodes UTF-8 (new reference).",
    "`PyUnicode_DecodeUTF8Stateful`: decodes UTF-8, keeping an incomplete tail when `consumed` is set."
);
stateful_decoder!(
    PyUnicode_DecodeUTF7,
    PyUnicode_DecodeUTF7Stateful,
    "utf_7_decode",
    "`PyUnicode_DecodeUTF7`: decodes UTF-7 (new reference).",
    "`PyUnicode_DecodeUTF7Stateful`: decodes UTF-7, keeping an incomplete tail when `consumed` is set."
);

/// Shared body of the UTF-16/UTF-32 decoders with a byte order in/out argument.
unsafe fn decode_with_order(
    codec: &'static str,
    s: *const c_char,
    size: Py_ssize_t,
    errors: *const c_char,
    byteorder: *mut c_int,
    consumed: *mut Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract (called from exported functions only).
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: `s` holds `size` bytes (C contract).
        let data = bytes::from_bytes(rt, unsafe { input(s, size) })?;
        // SAFETY: null or valid errors name (C contract).
        let errors = unsafe { errors_arg(rt, errors) }?;
        let order = if byteorder.is_null() {
            0
        } else {
            // SAFETY: valid in/out pointer (C contract).
            unsafe { *byteorder }
        };
        let order = Value::int(i64::from(order)).expect("small int");
        let result = codecs_call(
            rt,
            codec,
            &[data, errors, order, Value::from_bool(consumed.is_null())],
        )?;
        let text = item(rt, result, 0)?;
        let used = item(rt, result, 1)?;
        let used = crate::unicode::ssize_of(rt, used)?;
        let detected = item(rt, result, 2)?;
        let detected = crate::unicode::ssize_of(rt, detected)?;
        if !consumed.is_null() {
            // SAFETY: valid out-pointer (C contract).
            unsafe { *consumed = used };
        }
        if !byteorder.is_null() {
            // SAFETY: valid in/out pointer (C contract).
            unsafe { *byteorder = detected as c_int };
        }
        Ok(text)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_DecodeUTF16`: decodes UTF-16 with an optional byte order in/out argument.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeUTF16(
    s: *const c_char,
    size: Py_ssize_t,
    errors: *const c_char,
    byteorder: *mut c_int,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { decode_with_order("utf_16_ex_decode", s, size, errors, byteorder, null_mut()) }
}

/// `PyUnicode_DecodeUTF16Stateful`: as `PyUnicode_DecodeUTF16`, keeping an incomplete tail.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeUTF16Stateful(
    s: *const c_char,
    size: Py_ssize_t,
    errors: *const c_char,
    byteorder: *mut c_int,
    consumed: *mut Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { decode_with_order("utf_16_ex_decode", s, size, errors, byteorder, consumed) }
}

/// `PyUnicode_DecodeUTF32`: decodes UTF-32 with an optional byte order in/out argument.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeUTF32(
    s: *const c_char,
    size: Py_ssize_t,
    errors: *const c_char,
    byteorder: *mut c_int,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { decode_with_order("utf_32_ex_decode", s, size, errors, byteorder, null_mut()) }
}

/// `PyUnicode_DecodeUTF32Stateful`: as `PyUnicode_DecodeUTF32`, keeping an incomplete tail.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeUTF32Stateful(
    s: *const c_char,
    size: Py_ssize_t,
    errors: *const c_char,
    byteorder: *mut c_int,
    consumed: *mut Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { decode_with_order("utf_32_ex_decode", s, size, errors, byteorder, consumed) }
}

/// `PyUnicode_DecodeCharmap`: decodes with a mapping (Latin-1 for NULL).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeCharmap(
    s: *const c_char,
    size: Py_ssize_t,
    mapping: *mut PyObject,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: `s` holds `size` bytes (C contract).
        let data = bytes::from_bytes(rt, unsafe { input(s, size) })?;
        // SAFETY: null or valid errors name (C contract).
        let errors = unsafe { errors_arg(rt, errors) }?;
        let mapping = if mapping.is_null() {
            Value::NONE
        } else {
            // SAFETY: valid object (C contract).
            unsafe { mirror::value(rt, mapping) }?
        };
        let result = codecs_call(rt, "charmap_decode", &[data, errors, mapping])?;
        item(rt, result, 0)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

macro_rules! encoder {
    ($name:ident, $encoding:literal, $doc:literal) => {
        #[doc = $doc]
        #[doc = ""]
        #[doc = "# Safety"]
        #[doc = "Exported-function contract: the arguments are valid as CPython documents them."]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(unicode: *mut PyObject) -> *mut PyObject {
            // SAFETY: exported-function contract.
            let rt = unsafe { crate::rt() };
            // SAFETY: null or valid object (C contract).
            let result = unsafe { encode_with(rt, unicode, $encoding, Value::MISSING) };
            // SAFETY: after init.
            unsafe { ret(rt, result) }
        }
    };
}

encoder!(
    PyUnicode_AsUTF8String,
    "utf-8",
    "`PyUnicode_AsUTF8String`: strict UTF-8 bytes (new reference)."
);
encoder!(
    PyUnicode_AsUTF16String,
    "utf-16",
    "`PyUnicode_AsUTF16String`: UTF-16 with a BOM (new reference)."
);
encoder!(
    PyUnicode_AsUTF32String,
    "utf-32",
    "`PyUnicode_AsUTF32String`: UTF-32 with a BOM (new reference)."
);
encoder!(
    PyUnicode_AsUnicodeEscapeString,
    "unicode_escape",
    "`PyUnicode_AsUnicodeEscapeString`: `unicode_escape` bytes (new reference)."
);
encoder!(
    PyUnicode_AsRawUnicodeEscapeString,
    "raw_unicode_escape",
    "`PyUnicode_AsRawUnicodeEscapeString`: `raw_unicode_escape` bytes (new reference)."
);
encoder!(
    PyUnicode_AsLatin1String,
    "latin-1",
    "`PyUnicode_AsLatin1String`: strict Latin-1 bytes (new reference)."
);
encoder!(
    PyUnicode_AsASCIIString,
    "ascii",
    "`PyUnicode_AsASCIIString`: strict ASCII bytes (new reference)."
);

/// `PyUnicode_AsCharmapString`: encodes with a mapping (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsCharmapString(
    unicode: *mut PyObject,
    mapping: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if mapping.is_null() {
            return Err(bad_argument(rt));
        }
        // SAFETY: valid objects (C contract).
        let text = unsafe { str_arg(rt, unicode) }?.value(rt);
        // SAFETY: as above.
        let mapping = unsafe { mirror::value(rt, mapping) }?;
        let result = codecs_call(rt, "charmap_encode", &[text, Value::NONE, mapping])?;
        item(rt, result, 0)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_BuildEncodingMap`: the reverse table of a 256-character decoding string.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_BuildEncodingMap(string: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let text = unsafe { str_arg(rt, string) }?.value(rt);
        codecs_call(rt, "charmap_build", &[text])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// The errors name of the locale functions (NULL, `strict` or `surrogateescape`).
unsafe fn locale_errors(rt: &mut Rt, errors: *const c_char) -> PyResult<&'static str> {
    if errors.is_null() {
        return Ok("strict");
    }
    // SAFETY: valid C string (caller contract).
    match unsafe { c_bytes(errors) } {
        b"strict" => Ok("strict"),
        b"surrogateescape" => Ok("surrogateescape"),
        _ => Err(rt.raise(Exc::ValueError, "unsupported error handler")),
    }
}

/// CPython's strict locale codec error: `Unicode{De,En}codeError('locale', object, start,
/// start + 1, reason)`.
fn locale_error(
    rt: &mut Rt,
    exc: Exc,
    object: Value,
    start: usize,
    reason: &str,
) -> objects::Raised {
    let args = (|| {
        let encoding = string::from_str(rt, "locale")?;
        let first = objects::int::from_i64(rt, start as i64)?;
        let end = objects::int::from_i64(rt, start as i64 + 1)?;
        let reason = string::from_str(rt, reason)?;
        objects::tuple::from_slice(rt, &[encoding, object, first, end, reason])
    })();
    match args {
        Ok(args) => rt.raise(exc, objects::ErrArg::Args(args)),
        Err(raised) => raised,
    }
}

/// Decodes UTF-8 (the locale and file-system encoding in UTF-8 mode) with `errors`.
fn decode_utf8_with(rt: &mut Rt, data: &[u8], errors: &'static str) -> PyResult<Value> {
    let encoding = intern::intern_static(rt, "utf-8")?;
    let errors = intern::intern_static(rt, errors)?;
    bytes::decode(rt, data, encoding, errors)
}

/// `PyUnicode_DecodeLocaleAndSize`: decodes `len` bytes of the locale encoding.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeLocaleAndSize(
    s: *const c_char,
    len: Py_ssize_t,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid or null errors name (C contract).
        let errors = unsafe { locale_errors(rt, errors) }?;
        // SAFETY: `s` holds `len` bytes (C contract).
        let data = unsafe { input(s, len) };
        if data.contains(&0) {
            return Err(rt.raise(Exc::ValueError, "embedded null byte"));
        }
        if errors == "strict"
            && let Err(error) = core::str::from_utf8(data)
        {
            let start = error.valid_up_to();
            let object = bytes::from_bytes(rt, data)?;
            return Err(locale_error(
                rt,
                Exc::UnicodeDecodeError,
                object,
                start,
                "decoding error",
            ));
        }
        decode_utf8_with(rt, data, errors)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_DecodeLocale`: decodes a NUL-terminated string of the locale encoding.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeLocale(
    s: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: valid C string (C contract).
    let length = unsafe { c_bytes(s) }.len() as Py_ssize_t;
    // SAFETY: forwards the C contract.
    unsafe { PyUnicode_DecodeLocaleAndSize(s, length, errors) }
}

/// `PyUnicode_EncodeLocale`: encodes to the locale encoding (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_EncodeLocale(
    unicode: *mut PyObject,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let text = unsafe { str_arg(rt, unicode) }?;
        // SAFETY: valid or null errors name (C contract).
        let errors = unsafe { locale_errors(rt, errors) }?;
        if string::code_points(text).any(|cp| cp == 0) {
            return Err(rt.raise(Exc::ValueError, "embedded null character"));
        }
        if errors == "strict"
            && let Some(start) =
                string::code_points(text).position(|cp| (0xD800..0xE000).contains(&cp))
        {
            let object = text.value(rt);
            return Err(locale_error(
                rt,
                Exc::UnicodeEncodeError,
                object,
                start,
                "encoding error",
            ));
        }
        let errors = intern::intern_static(rt, errors)?;
        // SAFETY: valid object.
        unsafe { encode_with(rt, unicode, "utf-8", errors) }
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_DecodeFSDefaultAndSize`: decodes `size` bytes of the file-system encoding.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeFSDefaultAndSize(
    s: *const c_char,
    size: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `s` holds `size` bytes (C contract).
    let result = decode_utf8_with(rt, unsafe { input(s, size) }, "surrogateescape");
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_DecodeFSDefault`: decodes a NUL-terminated file-system-encoded string.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DecodeFSDefault(s: *const c_char) -> *mut PyObject {
    // SAFETY: valid C string (C contract).
    let length = unsafe { c_bytes(s) }.len() as Py_ssize_t;
    // SAFETY: forwards the C contract.
    unsafe { PyUnicode_DecodeFSDefaultAndSize(s, length) }
}

/// `PyUnicode_EncodeFSDefault`: encodes to the file-system encoding (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_EncodeFSDefault(unicode: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        let errors = intern::intern_static(rt, "surrogateescape")?;
        // SAFETY: null or valid object (C contract).
        unsafe { encode_with(rt, unicode, "utf-8", errors) }
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `os.fspath(value)` for the converters: a str, bytes, or the result of `__fspath__`.
fn fspath(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if Gc::<Str>::downcast(value).is_some()
        || Gc::<objects::bytes::Bytes>::downcast(value).is_some()
    {
        return Ok(value);
    }
    let name = intern::intern_static(rt, "__fspath__")?;
    let name = Gc::<Str>::downcast(name).expect("interned str");
    let ty = rt.type_of(value);
    let Some(method) = mro::lookup(ty, name) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "expected str, bytes or os.PathLike object, not {}",
                rt.type_name(value)
            ),
        ));
    };
    let result = call::call(rt, method, &[value], Value::NONE)?;
    if Gc::<Str>::downcast(result).is_none()
        && Gc::<objects::bytes::Bytes>::downcast(result).is_none()
    {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "expected {}.__fspath__() to return str or bytes, not {}",
                rt.type_name(value),
                rt.type_name(result)
            ),
        ));
    }
    Ok(result)
}

/// Stores a converter result (`*addr = new reference`).
unsafe fn store(rt: &mut Rt, addr: *mut c_void, value: Value) -> PyResult<()> {
    // SAFETY: after init.
    let op = unsafe { mirror::try_new_ref(rt, value) }?;
    // SAFETY: `addr` is a `PyObject **` (C contract).
    unsafe { *addr.cast::<*mut PyObject>() = op };
    Ok(())
}

/// Runs the cleanup call of a converter (`arg == NULL`).
unsafe fn cleanup(addr: *mut c_void) -> c_int {
    // SAFETY: `addr` is a `PyObject **` holding the earlier result (C contract).
    unsafe {
        let slot = addr.cast::<*mut PyObject>();
        let previous = *slot;
        *slot = null_mut();
        if !previous.is_null() {
            refcnt::decref(previous);
        }
    }
    1
}

/// `PyUnicode_FSConverter`: `PyArg_Parse` converter to file-system-encoded bytes.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FSConverter(arg: *mut PyObject, addr: *mut c_void) -> c_int {
    if arg.is_null() {
        // SAFETY: forwards the C contract.
        return unsafe { cleanup(addr) };
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let value = unsafe { mirror::value(rt, arg) }?;
        let path = fspath(rt, value)?;
        let output = if let Some(text) = Gc::<Str>::downcast(path) {
            let encoding = intern::intern_static(rt, "utf-8")?;
            let errors = intern::intern_static(rt, "surrogateescape")?;
            let encoded = string::encode(rt, text, encoding, errors)?;
            bytes::from_bytes(rt, &encoded)?
        } else {
            path
        };
        if bytes_payload(output).is_some_and(|data| data.contains(&0)) {
            return Err(rt.raise(Exc::ValueError, "embedded null byte"));
        }
        // SAFETY: `addr` is a `PyObject **` (C contract).
        unsafe { store(rt, addr, output) }
    })();
    match result {
        Ok(()) => Py_CLEANUP_SUPPORTED,
        Err(_) => 0,
    }
}

/// `PyUnicode_FSDecoder`: `PyArg_Parse` converter to a str path.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FSDecoder(arg: *mut PyObject, addr: *mut c_void) -> c_int {
    if arg.is_null() {
        // SAFETY: forwards the C contract.
        return unsafe { cleanup(addr) };
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let value = unsafe { mirror::value(rt, arg) }?;
        let path = fspath(rt, value)?;
        let output = match bytes_payload(path) {
            Some(data) => decode_utf8_with(rt, &data, "surrogateescape")?,
            None => path,
        };
        let text = Gc::<Str>::downcast(output).expect("fspath gives str or bytes");
        if string::code_points(text).any(|cp| cp == 0) {
            return Err(rt.raise(Exc::ValueError, "embedded null character"));
        }
        // SAFETY: `addr` is a `PyObject **` (C contract).
        unsafe { store(rt, addr, output) }
    })();
    match result {
        Ok(()) => Py_CLEANUP_SUPPORTED,
        Err(_) => 0,
    }
}

// --- codecs.h ---------------------------------------------------------------------------

/// A codec name argument as a `str` value.
unsafe fn codec_name(rt: &mut Rt, name: *const c_char) -> PyResult<Value> {
    if name.is_null() {
        return Err(bad_argument(rt));
    }
    // SAFETY: valid C string (caller contract).
    unsafe { name_value(rt, name) }
}

/// `PyCodec_Register`: adds a codec search function; 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_Register(search_function: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let function = unsafe { mirror::value(rt, search_function) }?;
        codecs_call(rt, "register", &[function]).map(|_| ())
    })();
    ret_int(result)
}

/// `PyCodec_Unregister`: removes a codec search function; 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_Unregister(search_function: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let function = unsafe { mirror::value(rt, search_function) }?;
        codecs_call(rt, "unregister", &[function]).map(|_| ())
    })();
    ret_int(result)
}

/// The `CodecInfo` of `encoding`.
unsafe fn lookup(rt: &mut Rt, encoding: *const c_char) -> PyResult<Value> {
    // SAFETY: caller contract.
    let name = unsafe { codec_name(rt, encoding) }?;
    codecs_call(rt, "lookup", &[name])
}

/// `PyCodec_KnownEncoding`: 1 when a codec for `encoding` exists.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_KnownEncoding(encoding: *const c_char) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid C string (C contract).
    if unsafe { lookup(rt, encoding) }.is_ok() {
        1
    } else {
        rt.clear_exception();
        0
    }
}

/// Shared body of `PyCodec_Encode`/`PyCodec_Decode`.
unsafe fn transcode(
    name: &'static str,
    object: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract (called from exported functions only).
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object and names (C contract).
        let (object, encoding) = unsafe { (mirror::value(rt, object)?, codec_name(rt, encoding)?) };
        let errors = if errors.is_null() {
            intern::intern_static(rt, "strict")?
        } else {
            // SAFETY: valid C string (C contract).
            unsafe { name_value(rt, errors) }?
        };
        codecs_call(rt, name, &[object, encoding, errors])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyCodec_Encode`: `_codecs.encode(object, encoding, errors)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_Encode(
    object: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { transcode("encode", object, encoding, errors) }
}

/// `PyCodec_Decode`: `_codecs.decode(object, encoding, errors)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_Decode(
    object: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { transcode("decode", object, encoding, errors) }
}

/// `PyUnicode_AsDecodedObject` and friends (removed from the 3.x API, kept in the stable ABI):
/// `_codecs.<name>(unicode, encoding or "utf-8", errors)` of a str; `TypeError("bad argument
/// type for built-in operation")` for anything else. With `require_str`, a non-str result
/// raises CPython's `TypeError("'<encoding>' <name>r returned '<type>' instead of 'str'; use
/// codecs.<name>() to <name> to arbitrary types")`, naming the input's type when decoding and
/// the result's when encoding (as CPython does).
unsafe fn str_transcode(
    name: &'static str,
    unicode: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
    require_str: bool,
) -> *mut PyObject {
    // SAFETY: exported-function contract (called from exported functions only).
    let rt = unsafe { crate::rt() };
    let encoding = if encoding.is_null() {
        c"utf-8".as_ptr()
    } else {
        encoding
    };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let text = unsafe { mirror::value(rt, unicode) }?;
        if Gc::<Str>::downcast(text).is_none() {
            return Err(bad_argument(rt));
        }
        // SAFETY: valid name (C contract).
        let encoding_value = unsafe { codec_name(rt, encoding) }?;
        let errors = if errors.is_null() {
            intern::intern_static(rt, "strict")?
        } else {
            // SAFETY: valid C string (C contract).
            unsafe { name_value(rt, errors) }?
        };
        let result = codecs_call(rt, name, &[text, encoding_value, errors])?;
        if require_str && Gc::<Str>::downcast(result).is_none() {
            // SAFETY: NUL-terminated (C contract).
            let shown_encoding = unsafe { core::ffi::CStr::from_ptr(encoding) }.to_bytes();
            let shown_encoding =
                String::from_utf8_lossy(&shown_encoding[..shown_encoding.len().min(400)])
                    .into_owned();
            let shown_type = rt
                .type_name(if name == "decode" { text } else { result })
                .to_string();
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "'{shown_encoding}' {name}r returned '{shown_type}' instead of 'str'; use codecs.{name}() to {name} to arbitrary types"
                ),
            ));
        }
        Ok(result)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_AsDecodedObject`: `codecs.decode(unicode, encoding, errors)` of a str (new
/// reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsDecodedObject(
    unicode: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { str_transcode("decode", unicode, encoding, errors, false) }
}

/// `PyUnicode_AsDecodedUnicode`: as `PyUnicode_AsDecodedObject`, requiring a str result.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsDecodedUnicode(
    unicode: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { str_transcode("decode", unicode, encoding, errors, true) }
}

/// `PyUnicode_AsEncodedObject`: `codecs.encode(unicode, encoding, errors)` of a str (new
/// reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsEncodedObject(
    unicode: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { str_transcode("encode", unicode, encoding, errors, false) }
}

/// `PyUnicode_AsEncodedUnicode`: as `PyUnicode_AsEncodedObject`, requiring a str result.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsEncodedUnicode(
    unicode: *mut PyObject,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { str_transcode("encode", unicode, encoding, errors, true) }
}

/// An attribute of the `CodecInfo` of `encoding`.
unsafe fn codec_attribute(encoding: *const c_char, attribute_name: &'static str) -> *mut PyObject {
    // SAFETY: exported-function contract (called from exported functions only).
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid C string (C contract).
        let info = unsafe { lookup(rt, encoding) }?;
        let key = intern::intern_static(rt, attribute_name)?;
        attribute::getattr(rt, info, key)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyCodec_Encoder`: the encoder function of `encoding` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_Encoder(encoding: *const c_char) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { codec_attribute(encoding, "encode") }
}

/// `PyCodec_Decoder`: the decoder function of `encoding` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_Decoder(encoding: *const c_char) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { codec_attribute(encoding, "decode") }
}

/// Calls a factory attribute of a `CodecInfo` with the optional stream and errors.
unsafe fn codec_factory(
    encoding: *const c_char,
    factory: &'static str,
    stream: *mut PyObject,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract (called from exported functions only).
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid C string (C contract).
        let info = unsafe { lookup(rt, encoding) }?;
        let key = intern::intern_static(rt, factory)?;
        let function = attribute::getattr(rt, info, key)?;
        let mut args = Vec::with_capacity(2);
        if !stream.is_null() {
            // SAFETY: valid object (C contract).
            args.push(unsafe { mirror::value(rt, stream) }?);
        }
        if !errors.is_null() {
            // SAFETY: valid C string (C contract).
            args.push(unsafe { name_value(rt, errors) }?);
        }
        call::call(rt, function, &args, Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyCodec_IncrementalEncoder`: `lookup(encoding).incrementalencoder(errors)`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_IncrementalEncoder(
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { codec_factory(encoding, "incrementalencoder", null_mut(), errors) }
}

/// `PyCodec_IncrementalDecoder`: `lookup(encoding).incrementaldecoder(errors)`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_IncrementalDecoder(
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { codec_factory(encoding, "incrementaldecoder", null_mut(), errors) }
}

/// `PyCodec_StreamReader`: `lookup(encoding).streamreader(stream, errors)`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_StreamReader(
    encoding: *const c_char,
    stream: *mut PyObject,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { codec_factory(encoding, "streamreader", stream, errors) }
}

/// `PyCodec_StreamWriter`: `lookup(encoding).streamwriter(stream, errors)`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_StreamWriter(
    encoding: *const c_char,
    stream: *mut PyObject,
    errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    unsafe { codec_factory(encoding, "streamwriter", stream, errors) }
}

/// `PyCodec_RegisterError`: registers an error handler; 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_RegisterError(name: *const c_char, error: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid name and object (C contract).
        let (name, handler) = unsafe { (codec_name(rt, name)?, mirror::value(rt, error)?) };
        codecs_call(rt, "register_error", &[name, handler]).map(|_| ())
    })();
    ret_int(result)
}

/// `PyCodec_LookupError`: the error handler registered as `name` (`strict` for NULL).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCodec_LookupError(name: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        let name = if name.is_null() {
            intern::intern_static(rt, "strict")?
        } else {
            // SAFETY: valid C string (C contract).
            unsafe { name_value(rt, name) }?
        };
        codecs_call(rt, "lookup_error", &[name])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// Calls the builtin error handler `name` with `exc`.
unsafe fn builtin_handler(name: &'static str, exc: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract (called from exported functions only).
    let rt = unsafe { crate::rt() };
    let result = (|| {
        let key = intern::intern_static(rt, name)?;
        let handler = codecs_call(rt, "lookup_error", &[key])?;
        // SAFETY: valid object (C contract).
        let exc = unsafe { mirror::value(rt, exc) }?;
        call::call(rt, handler, &[exc], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

macro_rules! handler {
    ($function:ident, $name:literal, $doc:literal) => {
        #[doc = $doc]
        #[doc = ""]
        #[doc = "# Safety"]
        #[doc = "Exported-function contract: the arguments are valid as CPython documents them."]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $function(exc: *mut PyObject) -> *mut PyObject {
            // SAFETY: forwards the C contract.
            unsafe { builtin_handler($name, exc) }
        }
    };
}

handler!(
    PyCodec_StrictErrors,
    "strict",
    "`PyCodec_StrictErrors`: raises `exc`."
);
handler!(
    PyCodec_IgnoreErrors,
    "ignore",
    "`PyCodec_IgnoreErrors`: skips the bad input."
);
handler!(
    PyCodec_ReplaceErrors,
    "replace",
    "`PyCodec_ReplaceErrors`: substitutes `?` or U+FFFD."
);
handler!(
    PyCodec_XMLCharRefReplaceErrors,
    "xmlcharrefreplace",
    "`PyCodec_XMLCharRefReplaceErrors`: substitutes XML character references."
);
handler!(
    PyCodec_BackslashReplaceErrors,
    "backslashreplace",
    "`PyCodec_BackslashReplaceErrors`: substitutes backslash escapes."
);
handler!(
    PyCodec_NameReplaceErrors,
    "namereplace",
    "`PyCodec_NameReplaceErrors`: substitutes `\\N{...}` escapes."
);

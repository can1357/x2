//! `PyUnicode_FromFormat(V)`, `PyBytes_FromFormat(V)` and `PyOS_snprintf`/`PyOS_vsnprintf`.
//!
//! [`format_v`] is the `PyUnicode_FromFormatV` engine; `PyErr_Format` (W7) and
//! `PySys_FormatStdout`/`Stderr` (W6) build their text with it. The conversions, flags, width
//! and precision rules and every error message follow CPython 3.15.2's `unicodeobject.c`
//! (`unicode_from_format`) and `bytesobject.c` (`bytes_fromformat`). The helpers at the end
//! ([`c_text`], [`type_full_name`]) give the other W8 files CPython's `%.Ns` truncation and
//! `%T` names for their own messages.

use core::ffi::{
    CStr, VaList, c_char, c_int, c_long, c_longlong, c_uint, c_ulong, c_ulonglong, c_void,
};
use core::ptr::null_mut;

use abi::Value;
use objects::{Exc, Gc, PyResult, Rt, attribute, bytes, intern, repr, string};

use crate::ffi::{Py_TPFLAGS_HEAPTYPE, Py_TPFLAGS_TYPE_SUBCLASS, PyObject, PyTypeObject};
use crate::mirror;

/// Highest code point (`MAX_UNICODE`).
const MAX_UNICODE: u32 = 0x10_FFFF;

const F_LJUST: u8 = 1;
const F_ZERO: u8 = 2;
const F_ALT: u8 = 4;

/// The length modifier of an integer conversion.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SizeMod {
    None,
    Long,
    LongLong,
    Size,
    PtrDiff,
    IntMax,
}

/// The bytes of a NUL-terminated C string (empty for null).
///
/// # Safety
/// `ptr` is null or a valid NUL-terminated string that outlives the result.
pub(crate) const unsafe fn c_bytes<'a>(ptr: *const c_char) -> &'a [u8] {
    if ptr.is_null() {
        return &[];
    }
    // SAFETY: valid NUL-terminated string (caller contract).
    unsafe { CStr::from_ptr(ptr) }.to_bytes()
}

/// Decodes UTF-8 with the `replace` error handler as CPython's UTF-8 decoder does (one
/// U+FFFD per maximal invalid subpart). With `stateful`, an incomplete sequence at the very
/// end is dropped instead of replaced (`PyUnicode_DecodeUTF8Stateful` with `consumed`).
pub(crate) fn decode_utf8_replace(mut data: &[u8], stateful: bool, out: &mut Vec<u32>) {
    loop {
        match core::str::from_utf8(data) {
            Ok(text) => {
                out.extend(text.chars().map(u32::from));
                return;
            }
            Err(error) => {
                let (valid, rest) = data.split_at(error.valid_up_to());
                // SAFETY: `from_utf8` validated this prefix.
                let text = unsafe { core::str::from_utf8_unchecked(valid) };
                out.extend(text.chars().map(u32::from));
                if let Some(length) = error.error_len() {
                    out.push(0xFFFD);
                    data = &rest[length..];
                } else {
                    if !stateful {
                        out.push(0xFFFD);
                    }
                    return;
                }
            }
        }
    }
}

/// The text of a C string as CPython's `%.<precision>s` writes it: at most `precision` bytes
/// (all when `None`), a trailing incomplete UTF-8 sequence dropped when the limit cut it,
/// invalid bytes replaced.
///
/// # Safety
/// As for [`c_bytes`].
pub(crate) unsafe fn c_text(ptr: *const c_char, precision: Option<usize>) -> String {
    // SAFETY: forwarded caller contract.
    let data = unsafe { c_bytes(ptr) };
    let mut points = Vec::with_capacity(data.len());
    match precision {
        Some(limit) if data.len() >= limit => {
            decode_utf8_replace(&data[..limit], true, &mut points);
        }
        _ => decode_utf8_replace(data, false, &mut points),
    }
    points
        .into_iter()
        .map(|point| char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// `PyType_GetFullyQualifiedName` (`sep` `.`) or `_PyType_GetFullyQualifiedName(type, ':')`:
/// a static type's `tp_name`; a heap type's `__module__` + `sep` + `__qualname__`, without the
/// module when it is `builtins` or `__main__` (or not a str).
///
/// # Safety
/// After [`crate::init`]; `tp` is a valid type object.
pub(crate) unsafe fn type_full_name(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    sep: char,
) -> PyResult<Vec<u32>> {
    // SAFETY: valid type object (caller contract).
    let (flags, name) = unsafe { ((*tp).tp_flags, (*tp).tp_name) };
    if flags & Py_TPFLAGS_HEAPTYPE == 0 {
        let mut points = Vec::new();
        // SAFETY: a type's `tp_name` is a NUL-terminated string.
        decode_utf8_replace(unsafe { c_bytes(name) }, false, &mut points);
        return Ok(points);
    }
    // SAFETY: a type object is a valid PyObject.
    let ty = unsafe { mirror::value(rt, tp.cast()) }?;
    let key = intern::intern_static(rt, "__qualname__")?;
    let qualname = attribute::getattr(rt, ty, key)?;
    let key = intern::intern_static(rt, "__module__")?;
    let module = attribute::getattr(rt, ty, key)?;
    let mut points = Vec::new();
    if let Some(module) = Gc::<string::Str>::downcast(module) {
        let text = module.to_string();
        if text != "builtins" && text != "__main__" {
            points.extend(string::code_points(module));
            points.push(u32::from(sep));
        }
    }
    let Some(qualname) = Gc::<string::Str>::downcast(qualname) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "type.__qualname__ must be a str, not {}",
                rt.type_name(qualname)
            ),
        ));
    };
    points.extend(string::code_points(qualname));
    Ok(points)
}

/// A cursor over the bytes of a NUL-terminated format string.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    /// The byte at the cursor plus `ahead` (0 past the end, like the C terminator).
    fn peek(&self, ahead: usize) -> u8 {
        self.bytes.get(self.at + ahead).copied().unwrap_or(0)
    }
}

/// Appends `str` code points with CPython's `unicode_fromformat_write_str` width and precision
/// rules (`precision` −1 = none; −2, a negative `*` precision, writes nothing of the text).
fn write_str(out: &mut Vec<u32>, text: &[u32], width: isize, precision: isize, flags: u8) {
    let full = text.len() as isize;
    if (precision == -1 || precision >= full) && width <= full {
        out.extend_from_slice(text);
        return;
    }
    let length = if precision == -1 {
        full
    } else {
        precision.clamp(0, full)
    };
    let fill = (width - length).max(0) as usize;
    if fill > 0 && flags & F_LJUST == 0 {
        out.extend(core::iter::repeat_n(u32::from(b' '), fill));
    }
    out.extend_from_slice(&text[..length as usize]);
    if fill > 0 && flags & F_LJUST != 0 {
        out.extend(core::iter::repeat_n(u32::from(b' '), fill));
    }
}

/// `unicode_fromformat_write_utf8`: a C string, cut at `precision` bytes.
fn write_utf8(out: &mut Vec<u32>, data: &[u8], width: isize, precision: isize, flags: u8) {
    let mut points = Vec::with_capacity(data.len());
    if precision == -1 {
        decode_utf8_replace(data, false, &mut points);
    } else {
        let limit = usize::try_from(precision).unwrap_or(0);
        let length = data.len().min(limit);
        decode_utf8_replace(
            &data[..length],
            length == limit && precision >= 0,
            &mut points,
        );
    }
    write_str(out, &points, width, -1, flags);
}

/// `PyUnicode_FromWideChar` over `wchar_t` code units (UTF-32 on the supported platforms).
fn wide_points(rt: &mut Rt, units: &[i32]) -> PyResult<Vec<u32>> {
    let mut points = Vec::with_capacity(units.len());
    for &unit in units {
        let point = unit as u32;
        if point > MAX_UNICODE {
            return Err(rt.raise(
                Exc::ValueError,
                format_args!("character U+{point:x} is not in range [U+0000; U+10ffff]"),
            ));
        }
        points.push(point);
    }
    Ok(points)
}

/// The code units of a NUL-terminated `wchar_t` string, at most `precision` of them.
///
/// # Safety
/// `ptr` is a valid NUL-terminated `wchar_t` string.
const unsafe fn wide_units<'a>(ptr: *const i32, precision: isize) -> &'a [i32] {
    let mut length = 0usize;
    if precision >= -1 {
        // SAFETY: the string is NUL-terminated (caller contract); reading stops at the NUL.
        while (precision < 0 || (length as isize) < precision) && unsafe { *ptr.add(length) } != 0 {
            length += 1;
        }
    }
    // SAFETY: `length` units were read above.
    unsafe { core::slice::from_raw_parts(ptr, length) }
}

/// The code points of a `str` value, or a `SystemError` for anything else.
fn str_points(rt: &mut Rt, value: Value) -> PyResult<Vec<u32>> {
    match Gc::<string::Str>::downcast(value) {
        Some(text) => Ok(string::code_points(text).collect()),
        None => Err(rt.raise(Exc::SystemError, "bad argument to internal function")),
    }
}

/// `%p` as CPython writes it: the platform's `printf("%p")` with a leading `0x` guaranteed.
fn pointer_text(pointer: *const c_void) -> String {
    if pointer.is_null() && cfg!(target_os = "linux") {
        return "0x(nil)".to_owned();
    }
    format!("{:#x}", pointer.addr())
}

/// Reads the integer argument of `%d %i %o %u %x %X` and returns (negative, magnitude digits).
///
/// # Safety
/// The next variadic argument has the C type `sizemod` and the conversion name.
unsafe fn integer_text(args: &mut VaList<'_>, sizemod: SizeMod, conversion: u8) -> String {
    let signed = matches!(conversion, b'd' | b'i');
    // SAFETY: the argument type follows the length modifier (caller contract); LP64 makes
    // `long`, `Py_ssize_t`, `ptrdiff_t` and `intmax_t` the same 64-bit type.
    let (negative, magnitude): (bool, u64) = unsafe {
        if signed {
            let value: i64 = match sizemod {
                SizeMod::None => i64::from(args.next_arg::<c_int>()),
                SizeMod::LongLong => args.next_arg::<c_longlong>(),
                _ => args.next_arg::<c_long>(),
            };
            (value < 0, value.unsigned_abs())
        } else {
            let value: u64 = match sizemod {
                SizeMod::None => u64::from(args.next_arg::<c_uint>()),
                SizeMod::LongLong => args.next_arg::<c_ulonglong>(),
                _ => args.next_arg::<c_ulong>(),
            };
            (false, value)
        }
    };
    let digits = match conversion {
        b'o' => format!("{magnitude:o}"),
        b'x' => format!("{magnitude:x}"),
        b'X' => format!("{magnitude:X}"),
        _ => format!("{magnitude}"),
    };
    if negative {
        format!("-{digits}")
    } else {
        digits
    }
}

/// Writes one `%` conversion starting at `cursor.at` (the `%`); advances past it.
///
/// # Safety
/// The variadic arguments match the conversions of the format string.
unsafe fn format_arg(
    rt: &mut Rt,
    out: &mut Vec<u32>,
    cursor: &mut Cursor<'_>,
    args: &mut VaList<'_>,
) -> PyResult<()> {
    let start = cursor.at;
    cursor.at += 1;
    if cursor.peek(0) == b'%' {
        out.push(u32::from(b'%'));
        cursor.at += 1;
        return Ok(());
    }
    let mut flags = 0u8;
    loop {
        match cursor.peek(0) {
            b'-' => flags |= F_LJUST,
            b'0' => flags |= F_ZERO,
            b'#' => flags |= F_ALT,
            _ => break,
        }
        cursor.at += 1;
    }
    let mut width: isize = -1;
    if cursor.peek(0) == b'*' {
        // SAFETY: a `*` width consumes an int (caller contract).
        width = unsafe { args.next_arg::<c_int>() } as isize;
        if width < 0 {
            flags |= F_LJUST;
            width = -width;
        }
        cursor.at += 1;
    } else if cursor.peek(0).is_ascii_digit() {
        width = isize::from(cursor.peek(0) - b'0');
        cursor.at += 1;
        while cursor.peek(0).is_ascii_digit() {
            let digit = isize::from(cursor.peek(0) - b'0');
            if width > (isize::MAX - digit) / 10 {
                return Err(rt.raise(Exc::ValueError, "width too big"));
            }
            width = width * 10 + digit;
            cursor.at += 1;
        }
    }
    let mut precision: isize = -1;
    if cursor.peek(0) == b'.' {
        cursor.at += 1;
        if cursor.peek(0) == b'*' {
            // SAFETY: a `*` precision consumes an int (caller contract).
            precision = unsafe { args.next_arg::<c_int>() } as isize;
            if precision < 0 {
                precision = -2;
            }
            cursor.at += 1;
        } else if cursor.peek(0).is_ascii_digit() {
            precision = isize::from(cursor.peek(0) - b'0');
            cursor.at += 1;
            while cursor.peek(0).is_ascii_digit() {
                let digit = isize::from(cursor.peek(0) - b'0');
                if precision > (isize::MAX - digit) / 10 {
                    return Err(rt.raise(Exc::ValueError, "precision too big"));
                }
                precision = precision * 10 + digit;
                cursor.at += 1;
            }
        }
    }
    let mut sizemod = SizeMod::None;
    match cursor.peek(0) {
        b'l' if cursor.peek(1) == b'l' => {
            sizemod = SizeMod::LongLong;
            cursor.at += 2;
        }
        b'l' => {
            sizemod = SizeMod::Long;
            cursor.at += 1;
        }
        b'z' => {
            sizemod = SizeMod::Size;
            cursor.at += 1;
        }
        b't' => {
            sizemod = SizeMod::PtrDiff;
            cursor.at += 1;
        }
        b'j' => {
            sizemod = SizeMod::IntMax;
            cursor.at += 1;
        }
        _ => {}
    }
    let conversion = cursor.peek(0);
    let valid = match conversion {
        b'd' | b'i' | b'o' | b'u' | b'x' | b'X' => true,
        b'c' | b'p' => sizemod == SizeMod::None && width < 0 && precision < 0,
        b's' | b'V' => matches!(sizemod, SizeMod::None | SizeMod::Long),
        b'U' | b'S' | b'R' | b'A' | b'T' | b'N' => sizemod == SizeMod::None,
        _ => false,
    };
    if !valid {
        let mut text = Vec::new();
        decode_utf8_replace(&cursor.bytes[start..], false, &mut text);
        let text: String = text
            .into_iter()
            .map(|point| char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return Err(rt.raise(Exc::SystemError, format!("invalid format string: {text}")));
    }
    match conversion {
        b'c' => {
            // SAFETY: `%c` consumes an int (caller contract).
            let ordinal = unsafe { args.next_arg::<c_int>() };
            if !(0..=MAX_UNICODE as c_int).contains(&ordinal) {
                return Err(rt.raise(
                    Exc::OverflowError,
                    "character argument not in range(0x110000)",
                ));
            }
            out.push(ordinal as u32);
        }
        b'd' | b'i' | b'o' | b'u' | b'x' | b'X' => {
            // SAFETY: the argument type follows the modifier (caller contract).
            let text = unsafe { integer_text(args, sizemod, conversion) };
            let sign = isize::from(text.starts_with('-'));
            let digits = &text[sign as usize..];
            let length = digits.len() as isize;
            let mut precision = precision.max(length);
            let width = width.max(precision + sign);
            if flags & F_ZERO != 0 && flags & F_LJUST == 0 {
                precision = width - sign;
            }
            let spacepad = (width - precision - sign).max(0) as usize;
            let zeropad = (precision - length).max(0) as usize;
            if spacepad > 0 && flags & F_LJUST == 0 {
                out.extend(core::iter::repeat_n(u32::from(b' '), spacepad));
            }
            if sign == 1 {
                out.push(u32::from(b'-'));
            }
            out.extend(core::iter::repeat_n(u32::from(b'0'), zeropad));
            out.extend(digits.bytes().map(u32::from));
            if spacepad > 0 && flags & F_LJUST != 0 {
                out.extend(core::iter::repeat_n(u32::from(b' '), spacepad));
            }
        }
        b'p' => {
            // SAFETY: `%p` consumes a pointer (caller contract).
            let pointer = unsafe { args.next_arg::<*const c_void>() };
            out.extend(pointer_text(pointer).bytes().map(u32::from));
        }
        b's' => {
            if sizemod == SizeMod::Long {
                // SAFETY: `%ls` consumes a `wchar_t` string (caller contract).
                let units = unsafe { wide_units(args.next_arg::<*const i32>(), precision) };
                let points = wide_points(rt, units)?;
                write_str(out, &points, width, -1, flags);
            } else {
                // SAFETY: `%s` consumes a UTF-8 C string (caller contract).
                let data = unsafe { c_bytes(args.next_arg::<*const c_char>()) };
                write_utf8(out, data, width, precision, flags);
            }
        }
        b'U' => {
            // SAFETY: `%U` consumes a str object (caller contract).
            let value = unsafe { mirror::value(rt, args.next_arg::<*mut PyObject>()) }?;
            let points = str_points(rt, value)?;
            write_str(out, &points, width, precision, flags);
        }
        b'V' => {
            // SAFETY: `%V` consumes an object pointer and a C string (caller contract).
            let object = unsafe { args.next_arg::<*mut PyObject>() };
            // SAFETY: as above; the fallback string pointer is always read.
            let fallback = unsafe { args.next_arg::<*const c_void>() };
            if !object.is_null() {
                // SAFETY: a valid str object (caller contract).
                let value = unsafe { mirror::value(rt, object) }?;
                let points = str_points(rt, value)?;
                write_str(out, &points, width, precision, flags);
            } else if sizemod == SizeMod::Long {
                // SAFETY: the fallback is a `wchar_t` string (caller contract).
                let units = unsafe { wide_units(fallback.cast(), precision) };
                let points = wide_points(rt, units)?;
                write_str(out, &points, width, -1, flags);
            } else {
                // SAFETY: the fallback is a UTF-8 C string (caller contract).
                let data = unsafe { c_bytes(fallback.cast()) };
                write_utf8(out, data, width, precision, flags);
            }
        }
        b'S' | b'R' | b'A' => {
            // SAFETY: the conversion consumes an object (caller contract).
            let value = unsafe { mirror::value(rt, args.next_arg::<*mut PyObject>()) }?;
            let text = match conversion {
                b'S' => repr::to_str(rt, value)?,
                b'R' => repr::repr(rt, value)?,
                _ => repr::ascii(rt, value)?,
            };
            let points = str_points(rt, text)?;
            write_str(out, &points, width, precision, flags);
        }
        b'T' => {
            // SAFETY: `%T` consumes an object (caller contract).
            let object = unsafe { args.next_arg::<*mut PyObject>() };
            // SAFETY: a valid object has a valid type.
            let tp = unsafe { (*object).ob_type };
            let sep = if flags & F_ALT != 0 { ':' } else { '.' };
            // SAFETY: valid type object.
            let points = unsafe { type_full_name(rt, tp, sep) }?;
            write_str(out, &points, width, precision, flags);
        }
        _ => {
            // SAFETY: `%N` consumes an object (caller contract).
            let object = unsafe { args.next_arg::<*mut PyObject>() };
            // SAFETY: a valid object has a valid type.
            let is_type = unsafe { (*(*object).ob_type).tp_flags } & Py_TPFLAGS_TYPE_SUBCLASS != 0;
            if !is_type {
                return Err(rt.raise(Exc::TypeError, "%N argument must be a type"));
            }
            let sep = if flags & F_ALT != 0 { ':' } else { '.' };
            // SAFETY: checked to be a type object.
            let points = unsafe { type_full_name(rt, object.cast(), sep) }?;
            write_str(out, &points, width, precision, flags);
        }
    }
    cursor.at += 1;
    Ok(())
}

/// The `str` that `PyUnicode_FromFormatV(format, args)` builds, consuming `args`.
///
/// # Safety
/// After [`crate::init`]; `format` is a valid NUL-terminated string and `args` holds the
/// arguments its conversions name, with the C types CPython documents.
pub(crate) unsafe fn format_v(
    rt: &mut Rt,
    format: *const c_char,
    mut args: VaList<'_>,
) -> PyResult<Value> {
    // SAFETY: valid NUL-terminated format (caller contract).
    let bytes = unsafe { c_bytes(format) };
    if let Some(&byte) = bytes.iter().find(|&&byte| byte > 127) {
        return Err(rt.raise(
            Exc::ValueError,
            format!(
                "PyUnicode_FromFormatV() expects an ASCII-encoded format string, got a non-ASCII byte: 0x{byte:02x}"
            ),
        ));
    }
    let mut out = Vec::with_capacity(bytes.len() + 100);
    let mut cursor = Cursor { bytes, at: 0 };
    while cursor.at < bytes.len() {
        if bytes[cursor.at] == b'%' {
            // SAFETY: forwarded caller contract.
            unsafe { format_arg(rt, &mut out, &mut cursor, &mut args) }?;
        } else {
            let end = bytes[cursor.at..]
                .iter()
                .position(|&byte| byte == b'%')
                .map_or(bytes.len(), |offset| cursor.at + offset);
            out.extend(bytes[cursor.at..end].iter().map(|&byte| u32::from(byte)));
            cursor.at = end;
        }
    }
    string::from_code_points(rt, &out)
}

/// `PyUnicode_FromFormatV`: a new str built from `format` and `vargs`; NULL on error.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromFormatV(
    format: *const c_char,
    vargs: VaList<'_>,
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if format.is_null() {
        let _ = rt.raise(Exc::SystemError, "bad argument to internal function");
        return null_mut();
    }
    // SAFETY: valid format and matching arguments (C caller contract).
    let result = unsafe { format_v(rt, format, vargs) };
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyUnicode_FromFormat`: a new str built from `format` and the variadic arguments; NULL on error.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromFormat(format: *const c_char, args: ...) -> *mut PyObject {
    // SAFETY: forwarded C caller contract.
    unsafe { PyUnicode_FromFormatV(format, args) }
}

/// `bytes_fromformat`: the bytes `PyBytes_FromFormatV` builds.
///
/// # Safety
/// `format` is a valid NUL-terminated string and `args` matches its conversions.
unsafe fn bytes_format(
    rt: &mut Rt,
    format: *const c_char,
    mut args: VaList<'_>,
) -> PyResult<Vec<u8>> {
    // SAFETY: valid format (caller contract).
    let bytes = unsafe { c_bytes(format) };
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    let peek = |at: usize| bytes.get(at).copied().unwrap_or(0);
    while at < bytes.len() {
        if bytes[at] != b'%' {
            out.push(bytes[at]);
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        while peek(at).is_ascii_digit() {
            at += 1;
        }
        let mut precision: usize = 0;
        if peek(at) == b'.' {
            at += 1;
            while peek(at).is_ascii_digit() {
                precision = precision
                    .wrapping_mul(10)
                    .wrapping_add(usize::from(peek(at) - b'0'));
                at += 1;
            }
        }
        while peek(at) != 0 && peek(at) != b'%' && !peek(at).is_ascii_alphabetic() {
            at += 1;
        }
        let mut long_flag = false;
        if peek(at) == b'l' && matches!(peek(at + 1), b'd' | b'u') {
            long_flag = true;
            at += 1;
        }
        let mut size_flag = false;
        if peek(at) == b'z' && matches!(peek(at + 1), b'd' | b'u') {
            size_flag = true;
            at += 1;
        }
        // SAFETY: in every arm, the conversion reads the argument type CPython reads for it and
        // reads only the strings the caller passed (caller contract).
        unsafe {
            match peek(at) {
                b'c' => {
                    let value = args.next_arg::<c_int>();
                    let Ok(byte) = u8::try_from(value) else {
                        return Err(rt.raise(
                            Exc::OverflowError,
                            "PyBytes_FromFormatV(): %c format expects an integer in range [0; 255]",
                        ));
                    };
                    out.push(byte);
                }
                b'd' => {
                    let text = if long_flag || size_flag {
                        args.next_arg::<c_long>().to_string()
                    } else {
                        args.next_arg::<c_int>().to_string()
                    };
                    out.extend_from_slice(text.as_bytes());
                }
                b'u' => {
                    let text = if long_flag || size_flag {
                        args.next_arg::<c_ulong>().to_string()
                    } else {
                        args.next_arg::<c_uint>().to_string()
                    };
                    out.extend_from_slice(text.as_bytes());
                }
                b'i' => {
                    let text = args.next_arg::<c_int>().to_string();
                    out.extend_from_slice(text.as_bytes());
                }
                b'x' => {
                    let text = format!("{:x}", args.next_arg::<c_uint>());
                    out.extend_from_slice(text.as_bytes());
                }
                b's' => {
                    let data = c_bytes(args.next_arg::<*const c_char>());
                    let length = if precision == 0 {
                        data.len()
                    } else {
                        data.len().min(precision)
                    };
                    out.extend_from_slice(&data[..length]);
                }
                b'p' => {
                    let pointer = args.next_arg::<*const c_void>();
                    out.extend_from_slice(pointer_text(pointer).as_bytes());
                }
                b'%' => out.push(b'%'),
                _ => {
                    out.extend_from_slice(&bytes[start..]);
                    return Ok(out);
                }
            }
        }
        at += 1;
    }
    Ok(out)
}

/// `PyBytes_FromFormatV`: a new bytes object built from `format` and `vargs`; NULL on error.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_FromFormatV(
    format: *const c_char,
    vargs: VaList<'_>,
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if format.is_null() {
        let _ = rt.raise(Exc::SystemError, "bad argument to internal function");
        return null_mut();
    }
    // SAFETY: valid format and matching arguments (C caller contract).
    let result =
        unsafe { bytes_format(rt, format, vargs) }.and_then(|data| bytes::from_bytes(rt, &data));
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyBytes_FromFormat`: a new bytes object built from `format` and the variadic arguments.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_FromFormat(format: *const c_char, args: ...) -> *mut PyObject {
    // SAFETY: forwarded C caller contract.
    unsafe { PyBytes_FromFormatV(format, args) }
}

// SAFETY: the C library's `vsnprintf`; callers pass a writable buffer of `size` bytes, a
// valid format and a `va_list` matching it (`VaList` is ABI-compatible with `va_list`).
unsafe extern "C" {
    fn vsnprintf(
        buffer: *mut c_char,
        size: usize,
        format: *const c_char,
        args: VaList<'_>,
    ) -> c_int;
}

/// `PyOS_vsnprintf`: the C library's `vsnprintf`, always NUL-terminating `str`; -666 when
/// `size` exceeds `INT_MAX - 1`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_vsnprintf(
    buffer: *mut c_char,
    size: usize,
    format: *const c_char,
    va: VaList<'_>,
) -> c_int {
    let length = if size > (c_int::MAX - 1) as usize {
        -666
    } else {
        // SAFETY: `buffer` has `size` writable bytes and `va` matches `format` (C caller
        // contract).
        unsafe { vsnprintf(buffer, size, format, va) }
    };
    if size > 0 {
        // SAFETY: `buffer` has `size` writable bytes (C caller contract).
        unsafe { *buffer.add(size - 1) = 0 };
    }
    length
}

/// `PyOS_snprintf`: `PyOS_vsnprintf` over the variadic arguments.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_snprintf(
    buffer: *mut c_char,
    size: usize,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: forwarded C caller contract.
    unsafe { PyOS_vsnprintf(buffer, size, format, args) }
}

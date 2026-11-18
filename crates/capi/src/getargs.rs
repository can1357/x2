//! `PyArg_Parse*`, the Argument Clinic entry points and the positional/keyword checks.
//!
//! A port of CPython 3.15.2's `Python/getargs.c`: the same format scanning, the same
//! conversion of every unit (`b B h H i I l k L K n f d D c C p s s* s# z z* z# y y* y# S Y U
//! w* es et es# et# O O! O& ( ) | $ : ;`), the same error messages (byte-truncated with the
//! C code's `%.Ns` limits) and the same cleanup of `*` buffers, `es` allocations and
//! `Py_CLEANUP_SUPPORTED` converters when a later unit fails. Numbers, truth values and
//! complex numbers are converted with the x2 operations behind `PyLong_AsLong`,
//! `PyFloat_AsDouble` and friends; units that hand C a pointer into an object (`s`, `y`,
//! buffers) go through the exported text and buffer functions, so the pointers are those
//! every other caller sees.

use core::ffi::{CStr, VaList, c_char, c_int, c_void};
use core::ptr::null_mut;

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, PyResult, Rt, Slot, TypeFlags, bytes, complex, dict, int, intern, mro,
    number, string, tuple,
};

use crate::buffer::{PyBuffer_FillInfo, PyBuffer_Release, PyObject_GetBuffer};
use crate::ffi::{
    Py_TPFLAGS_DICT_SUBCLASS, Py_TPFLAGS_TUPLE_SUBCLASS, Py_buffer, Py_complex, Py_ssize_t,
    PyBUF_SIMPLE, PyBUF_WRITABLE, PyObject, PyTypeObject, PyVarObject,
};
use crate::format::c_bytes;
use crate::mem::{PyMem_Free, PyMem_Malloc};
use crate::unicode::PyUnicode_AsUTF8AndSize;
use crate::{CallScope, mirror, refcnt, statics};

/// `Py_CLEANUP_SUPPORTED`: an `O&` converter that wants a cleanup call on failure.
const PY_CLEANUP_SUPPORTED: c_int = 0x20000;

/// `_Py_ONCE_INITIALIZED`: the value of a `_PyOnceFlag` after successful initialization.
const ONCE_INITIALIZED: u8 = 4;

/// An `O&` converter of the parsers: `int f(PyObject *, void *)`.
type Converter = unsafe extern "C" fn(*mut PyObject, *mut c_void) -> c_int;

/// The pre-parsed form of an Argument Clinic keyword parser (`cpython/modsupport.h`).
#[repr(C)]
pub struct _PyArg_Parser {
    /// The format string (`"O|O:name"`), or null with `fname` set.
    pub format: *const c_char,
    /// Parameter names (empty strings for positional-only), NULL-terminated.
    pub keywords: *const *const c_char,
    /// The function name.
    pub fname: *const c_char,
    /// The custom error message after `;`.
    pub custom_msg: *const c_char,
    /// `_PyOnceFlag`: one-time initialization state.
    pub once: u8,
    /// Whether the parser created `kwtuple`.
    pub is_kwtuple_owned: c_int,
    /// Number of positional-only parameters.
    pub pos: c_int,
    /// Minimal number of arguments.
    pub min: c_int,
    /// Maximal number of positional arguments.
    pub max: c_int,
    /// Tuple of the keyword parameter names.
    pub kwtuple: *mut PyObject,
    /// Next parser in CPython's static list (unused by x2).
    pub next: *mut Self,
}

/// A cleanup run when parsing fails after a unit succeeded (`freelist_t`).
enum Cleanup {
    /// `cleanup_ptr`: `PyMem_Free(*p); *p = NULL`.
    Memory(*mut *mut c_char),
    /// `cleanup_buffer`: `PyBuffer_Release(view)`.
    Buffer(*mut Py_buffer),
    /// A `Py_CLEANUP_SUPPORTED` converter called as `f(NULL, addr)`.
    Converter(Converter, *mut c_void),
}

/// `cleanreturn`: on failure, runs every cleanup registered so far.
fn clean_return(rt: &mut Rt, retval: c_int, freelist: Vec<Cleanup>) -> c_int {
    if retval == 0 {
        let scope = CallScope::enter(rt);
        for cleanup in freelist {
            // SAFETY: each entry was registered for a unit that filled its target.
            unsafe {
                match cleanup {
                    Cleanup::Memory(target) => {
                        PyMem_Free((*target).cast());
                        *target = null_mut();
                    }
                    Cleanup::Buffer(view) => PyBuffer_Release(view),
                    Cleanup::Converter(converter, address) => {
                        converter(null_mut(), address);
                    }
                }
            }
        }
        drop(scope);
    }
    retval
}

/// A cursor over a NUL-terminated format string.
#[derive(Clone, Copy)]
struct Fmt<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Fmt<'a> {
    /// The format string at `ptr`.
    ///
    /// # Safety
    /// `ptr` is a valid NUL-terminated string that outlives the cursor.
    const unsafe fn new(ptr: *const c_char) -> Self {
        // SAFETY: forwarded caller contract.
        let bytes = unsafe { c_bytes(ptr) };
        Self { bytes, at: 0 }
    }

    /// The byte at the cursor plus `ahead` (0 at and past the end).
    fn peek(&self, ahead: usize) -> u8 {
        self.bytes.get(self.at + ahead).copied().unwrap_or(0)
    }

    /// `*format++`.
    fn next(&mut self) -> u8 {
        let byte = self.peek(0);
        self.at += 1;
        byte
    }

    /// The rest of the format from the cursor.
    fn rest(&self) -> &'a [u8] {
        self.bytes.get(self.at..).unwrap_or(&[])
    }

    /// The text after the first `marker` byte (`strchr(format, marker) + 1`).
    fn after(&self, marker: u8) -> Option<&'a [u8]> {
        self.bytes
            .iter()
            .position(|&byte| byte == marker)
            .map(|index| &self.bytes[index + 1..])
    }
}

const fn is_end_of_format(byte: u8) -> bool {
    matches!(byte, 0 | b';' | b':')
}

/// The first `limit` bytes of `text` (C's `%.<limit>s`).
fn trunc(text: &[u8], limit: usize) -> &[u8] {
    &text[..text.len().min(limit)]
}

/// Lossy UTF-8 text of message bytes (CPython decodes its C buffers the same way).
fn text_of(data: &[u8]) -> String {
    String::from_utf8_lossy(data).into_owned()
}

/// `arg == Py_None ? "None" : Py_TYPE(arg)->tp_name`.
///
/// # Safety
/// `arg` is a valid object.
unsafe fn type_name_bytes<'a>(arg: *mut PyObject) -> &'a [u8] {
    if arg == statics::none() {
        return b"None";
    }
    // SAFETY: a valid object has a valid type with a NUL-terminated name.
    unsafe { c_bytes((*(*arg).ob_type).tp_name) }
}

/// The function name for messages: `"function"`/`"this function"` and `""`, or the name and
/// `"()"`.
fn name_parts(fname: Option<&[u8]>, fallback: &'static str) -> (String, &'static str) {
    match fname {
        Some(name) => (text_of(trunc(until_nul(name), 200)), "()"),
        None => (fallback.to_owned(), ""),
    }
}

/// `name` up to its terminator (format suffixes such as `name` after `:` end at the NUL).
fn until_nul(name: &[u8]) -> &[u8] {
    name.iter()
        .position(|&byte| byte == 0)
        .map_or(name, |end| &name[..end])
}

/// `converterr`: `"must be <expected>, not <type>"`, or the parenthesized internal message.
///
/// # Safety
/// `arg` is a valid object.
unsafe fn converterr(expected: &[u8], arg: *mut PyObject) -> Vec<u8> {
    if expected.first() == Some(&b'(') {
        return trunc(expected, 100).to_vec();
    }
    let mut message = b"must be ".to_vec();
    message.extend_from_slice(trunc(expected, 50));
    message.extend_from_slice(b", not ");
    // SAFETY: valid object (caller contract).
    message.extend_from_slice(trunc(unsafe { type_name_bytes(arg) }, 50));
    message
}

/// `convertcharerr`: `"must be <expected>, not <what> of length <size>"`.
fn convertcharerr(expected: &str, what: &str, size: usize) -> Vec<u8> {
    format!("must be {expected}, not {what} of length {size}").into_bytes()
}

/// `seterror`: raises `TypeError` (`SystemError` for internal messages starting with `(`)
/// unless the conversion already left an exception pending.
fn seterror(
    rt: &mut Rt,
    iarg: usize,
    msg: &[u8],
    levels: &[c_int],
    fname: Option<&[u8]>,
    message: Option<&[u8]>,
) {
    if rt.is_pending() {
        return;
    }
    let text = if let Some(custom) = message {
        until_nul(custom).to_vec()
    } else {
        let mut buffer = Vec::new();
        if let Some(name) = fname {
            buffer.extend_from_slice(trunc(until_nul(name), 200));
            buffer.extend_from_slice(b"() ");
        }
        if iarg != 0 {
            buffer.extend_from_slice(format!("argument {iarg}").as_bytes());
            for &level in levels.iter().take(32) {
                if level <= 0 || buffer.len() >= 220 {
                    break;
                }
                buffer.extend_from_slice(format!(", item {}", level - 1).as_bytes());
            }
        } else {
            buffer.extend_from_slice(b"argument");
        }
        buffer.push(b' ');
        buffer.extend_from_slice(trunc(msg, 256));
        buffer.truncate(511);
        buffer
    };
    let exc = if msg.first() == Some(&b'(') {
        Exc::SystemError
    } else {
        Exc::TypeError
    };
    let _ = rt.raise(exc, text_of(&text));
}

/// `PyErr_BadInternalCall()` at `Python/getargs.c:<line>`.
fn bad_internal_call(rt: &mut Rt, line: u32) {
    let _ = rt.raise(
        Exc::SystemError,
        format!("Python/getargs.c:{line}: bad argument to internal function"),
    );
}

/// Whether the C object `op` is an instance of a type with `flag` (`Py*_Check`).
///
/// # Safety
/// `op` is a valid object.
const unsafe fn has_c_flag(op: *mut PyObject, flag: core::ffi::c_ulong) -> bool {
    // SAFETY: a valid object has a valid type.
    unsafe { (*(*op).ob_type).tp_flags & flag != 0 }
}

/// The item array of a C tuple (`_PyTuple_ITEMS`, `PyTuple_GET_SIZE`).
///
/// # Safety
/// `op` is a valid tuple object whose items are materialized (`docs/contracts/capi.md` §4.3).
unsafe fn tuple_items<'a>(op: *mut PyObject) -> &'a [*mut PyObject] {
    /// The `PyTupleObject` layout of x2's header.
    #[repr(C)]
    struct TupleObject {
        ob_base: PyVarObject,
        _hash: Py_ssize_t,
        ob_item: [*mut PyObject; 0],
    }
    let tuple = op.cast::<TupleObject>();
    // SAFETY: a valid tuple object (caller contract).
    let length = usize::try_from(unsafe { (*tuple).ob_base.ob_size }).unwrap_or(0);
    // SAFETY: `ob_item` holds `ob_size` materialized items.
    unsafe { core::slice::from_raw_parts((&raw const (*tuple).ob_item).cast(), length) }
}

/// `PyLong_AsLong` on an x2 value.
fn as_long(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let exact = number::index(rt, value)?;
    int::to_i64(exact).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

/// `PyIndex_Check` on an x2 value.
fn index_check(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || value.is_bigint() || rt.type_of(value).slot(Slot::Index).is_some()
}

/// `PyLong_AsNativeBytes(arg, p, size, NATIVE_ENDIAN | ALLOW_INDEX | UNSIGNED_BUFFER)`:
/// the low `size` bytes of `value` and whether the value needed more than `size` bytes.
fn native_bytes(rt: &mut Rt, value: Value, size: usize) -> PyResult<(u64, bool)> {
    let exact = number::index(rt, value)?;
    let bits = 8 * size as u32;
    let mask = if size >= 8 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    if let Some(small) = int::to_i64(exact) {
        let needed_bits = if small >= 0 {
            64 - small.leading_zeros()
        } else {
            65 - (!small).leading_zeros()
        };
        return Ok(((small as u64) & mask, needed_bits > bits));
    }
    let negative = int::is_negative(exact);
    let big = int::to_big(exact);
    let mut low = [if negative { 0xFF } else { 0 }; 8];
    let encoded = big.to_signed_bytes_le();
    for (slot, &byte) in low.iter_mut().zip(encoded.iter()) {
        *slot = byte;
    }
    let too_big = negative || big.bits() > u64::from(bits);
    Ok((u64::from_le_bytes(low) & mask, too_big))
}

/// Writes the `size` low bytes of `bits` to `target`.
///
/// # Safety
/// `target` has `size` writable bytes.
unsafe fn store_native(target: *mut c_void, bits: u64, size: usize) {
    let bytes = bits.to_ne_bytes();
    let start = if cfg!(target_endian = "big") {
        8 - size
    } else {
        0
    };
    // SAFETY: `size` writable bytes (caller contract).
    unsafe { core::ptr::copy_nonoverlapping(bytes[start..].as_ptr(), target.cast::<u8>(), size) };
}

/// The state shared by the conversions of one parse.
struct Parse<'f, 'v> {
    va: &'v mut VaList<'f>,
    freelist: Vec<Cleanup>,
}

impl Parse<'_, '_> {
    /// The next variadic pointer argument.
    ///
    /// # Safety
    /// The next variadic argument is a pointer.
    unsafe fn pointer<T>(&mut self) -> *mut T {
        // SAFETY: forwarded caller contract.
        unsafe { self.va.next_arg::<*mut T>() }
    }
}

/// `getbuffer`: `PyObject_GetBuffer(arg, view, PyBUF_SIMPLE)`.
///
/// # Safety
/// After [`crate::init`]; `arg` is valid and `view` writable.
unsafe fn getbuffer(
    rt: &mut Rt,
    arg: *mut PyObject,
    view: *mut Py_buffer,
) -> Result<(), &'static [u8]> {
    let scope = CallScope::enter(rt);
    // SAFETY: forwarded caller contract.
    let status = unsafe { PyObject_GetBuffer(arg, view, PyBUF_SIMPLE) };
    drop(scope);
    if status == 0 {
        Ok(())
    } else {
        Err(b"bytes-like object")
    }
}

/// `convertbuffer`: a read-only buffer's pointer and length (the export is released at once).
///
/// # Safety
/// As for [`getbuffer`].
unsafe fn convertbuffer(
    rt: &mut Rt,
    arg: *mut PyObject,
) -> Result<(*mut c_void, isize), &'static [u8]> {
    // SAFETY: a valid object has a valid type.
    let procs = unsafe { (*(*arg).ob_type).tp_as_buffer };
    // SAFETY: a non-null `tp_as_buffer` points at the type's buffer procs.
    if !procs.is_null() && unsafe { (*procs).bf_releasebuffer }.is_some() {
        return Err(b"read-only bytes-like object");
    }
    let mut view = core::mem::MaybeUninit::<Py_buffer>::zeroed();
    // SAFETY: forwarded caller contract.
    unsafe { getbuffer(rt, arg, view.as_mut_ptr()) }?;
    // SAFETY: filled by a successful export.
    let (pointer, length) = unsafe { ((*view.as_ptr()).buf, (*view.as_ptr()).len) };
    let scope = CallScope::enter(rt);
    // SAFETY: the export acquired above.
    unsafe { PyBuffer_Release(view.as_mut_ptr()) };
    drop(scope);
    Ok((pointer, length))
}

/// `PyUnicode_AsUTF8AndSize(arg, &size)`.
///
/// # Safety
/// After [`crate::init`]; `arg` is a valid str object.
unsafe fn utf8_and_size(rt: &mut Rt, arg: *mut PyObject) -> (*const c_char, isize) {
    let mut size: Py_ssize_t = 0;
    let scope = CallScope::enter(rt);
    // SAFETY: forwarded caller contract.
    let text = unsafe { PyUnicode_AsUTF8AndSize(arg, &raw mut size) };
    drop(scope);
    (text, size)
}

/// The unit conversions (`convertsimple`).
///
/// # Safety
/// After [`crate::init`]; `arg` is valid and the variadic arguments match the format.
unsafe fn convert_simple(
    rt: &mut Rt,
    arg: *mut PyObject,
    format: &mut Fmt<'_>,
    parse: &mut Parse<'_, '_>,
) -> Result<(), Vec<u8>> {
    let mut fmt = *format;
    let c = fmt.next();
    // SAFETY: valid object (caller contract).
    let value = |rt: &mut Rt| unsafe { mirror::value(rt, arg) };
    // SAFETY: in the whole match, every unit reads the variadic argument types CPython reads for it
    // (caller contract) and writes only through those pointers.
    unsafe {
        match c {
            b'b' | b'h' | b'i' => {
                let target = parse.pointer::<c_void>();
                let v = value(rt).map_err(|_| Vec::new())?;
                let ival = as_long(rt, v).map_err(|_| Vec::new())?;
                let (min, max, what) = match c {
                    b'b' => (0, i64::from(u8::MAX), "unsigned byte integer"),
                    b'h' => (
                        i64::from(i16::MIN),
                        i64::from(i16::MAX),
                        "signed short integer",
                    ),
                    _ => (i64::from(i32::MIN), i64::from(i32::MAX), "signed integer"),
                };
                if c == b'i' && ival > max {
                    let _ = rt.raise(
                        Exc::OverflowError,
                        format!("{what} is greater than maximum"),
                    );
                    return Err(Vec::new());
                }
                if ival < min {
                    let _ = rt.raise(Exc::OverflowError, format!("{what} is less than minimum"));
                    return Err(Vec::new());
                }
                if ival > max {
                    let _ = rt.raise(
                        Exc::OverflowError,
                        format!("{what} is greater than maximum"),
                    );
                    return Err(Vec::new());
                }
                match c {
                    b'b' => *target.cast::<u8>() = ival as u8,
                    b'h' => *target.cast::<i16>() = ival as i16,
                    _ => *target.cast::<i32>() = ival as i32,
                }
            }
            b'B' | b'H' | b'I' | b'k' | b'K' => {
                let target = parse.pointer::<c_void>();
                let size = match c {
                    b'B' => 1,
                    b'H' => 2,
                    b'I' => 4,
                    _ => 8,
                };
                let v = value(rt).map_err(|_| Vec::new())?;
                if matches!(c, b'k' | b'K') && !index_check(rt, v) {
                    return Err(converterr(b"int", arg));
                }
                let (bits, overflow) = native_bytes(rt, v, size).map_err(|_| Vec::new())?;
                store_native(target, bits, size);
                if overflow
                    && rt
                        .warn(Exc::DeprecationWarning, "integer value out of range", 1)
                        .is_err()
                {
                    return Err(Vec::new());
                }
            }
            b'n' | b'l' | b'L' => {
                let target = parse.pointer::<i64>();
                let v = value(rt).map_err(|_| Vec::new())?;
                let exact = number::index(rt, v).map_err(|_| Vec::new())?;
                let Some(ival) = int::to_i64(exact) else {
                    let message = match c {
                        b'n' => "Python int too large to convert to C ssize_t",
                        b'l' => "Python int too large to convert to C long",
                        _ => "int too big to convert",
                    };
                    let _ = rt.raise(Exc::OverflowError, message);
                    return Err(Vec::new());
                };
                *target = ival;
            }
            b'f' | b'd' => {
                let target = parse.pointer::<c_void>();
                let v = value(rt).map_err(|_| Vec::new())?;
                let dval = number::as_f64(rt, v).map_err(|_| Vec::new())?;
                if c == b'f' {
                    *target.cast::<f32>() = dval as f32;
                } else {
                    *target.cast::<f64>() = dval;
                }
            }
            b'D' => {
                let target = parse.pointer::<Py_complex>();
                let v = value(rt).map_err(|_| Vec::new())?;
                let (real, imag) = complex::as_c_complex(rt, v).map_err(|_| Vec::new())?;
                *target = Py_complex { real, imag };
            }
            b'c' => {
                let target = parse.pointer::<u8>();
                let v = value(rt).map_err(|_| Vec::new())?;
                let what = if rt.has_type_flags(v, TypeFlags::BYTES_SUBCLASS) {
                    "a bytes object"
                } else if rt.has_type_flags(v, TypeFlags::BYTEARRAY_SUBCLASS) {
                    "a bytearray object"
                } else {
                    return Err(converterr(b"a byte string of length 1", arg));
                };
                let data = bytes::as_vec(v).unwrap_or_default();
                if data.len() != 1 {
                    return Err(convertcharerr(
                        "a byte string of length 1",
                        what,
                        data.len(),
                    ));
                }
                *target = data[0];
            }
            b'C' => {
                let target = parse.pointer::<c_int>();
                let v = value(rt).map_err(|_| Vec::new())?;
                let Some(text) = Gc::<string::Str>::downcast(v) else {
                    return Err(converterr(b"a unicode character", arg));
                };
                let length = string::len(text);
                if length != 1 {
                    return Err(convertcharerr("a unicode character", "a string", length));
                }
                *target = string::code_points(text).next().unwrap_or(0) as c_int;
            }
            b'p' => {
                let target = parse.pointer::<c_int>();
                let v = value(rt).map_err(|_| Vec::new())?;
                let truth = number::truthy(rt, v).map_err(|_| Vec::new())?;
                *target = c_int::from(truth);
            }
            b'y' => {
                let target = parse.pointer::<c_void>();
                if fmt.peek(0) == b'*' {
                    let view = target.cast::<Py_buffer>();
                    if let Err(message) = getbuffer(rt, arg, view) {
                        return Err(converterr(message, arg));
                    }
                    fmt.next();
                    parse.freelist.push(Cleanup::Buffer(view));
                } else {
                    let (pointer, count) = match convertbuffer(rt, arg) {
                        Ok(found) => found,
                        Err(message) => return Err(converterr(message, arg)),
                    };
                    *target.cast::<*mut c_void>() = pointer;
                    if fmt.peek(0) == b'#' {
                        let size = parse.pointer::<Py_ssize_t>();
                        *size = count;
                        fmt.next();
                    } else if c_bytes(pointer.cast()).len() as isize != count {
                        let _ = rt.raise(Exc::ValueError, "embedded null byte");
                        return Err(Vec::new());
                    }
                }
            }
            b's' | b'z' => {
                let is_none = c == b'z' && arg == statics::none();
                if fmt.peek(0) == b'*' {
                    let view = parse.pointer::<Py_buffer>();
                    if is_none {
                        let scope = CallScope::enter(rt);
                        PyBuffer_FillInfo(view, null_mut(), null_mut(), 0, 1, 0);
                        drop(scope);
                    } else if has_c_flag(arg, crate::ffi::Py_TPFLAGS_UNICODE_SUBCLASS) {
                        let (text, length) = utf8_and_size(rt, arg);
                        if text.is_null() {
                            return Err(converterr(b"(unicode conversion error)", arg));
                        }
                        let scope = CallScope::enter(rt);
                        PyBuffer_FillInfo(view, arg, text.cast_mut().cast(), length, 1, 0);
                        drop(scope);
                    } else if let Err(message) = getbuffer(rt, arg, view) {
                        return Err(converterr(message, arg));
                    }
                    parse.freelist.push(Cleanup::Buffer(view));
                    fmt.next();
                } else if fmt.peek(0) == b'#' {
                    let target = parse.pointer::<*const c_void>();
                    let size = parse.pointer::<Py_ssize_t>();
                    if is_none {
                        *target = core::ptr::null();
                        *size = 0;
                    } else if has_c_flag(arg, crate::ffi::Py_TPFLAGS_UNICODE_SUBCLASS) {
                        let (text, length) = utf8_and_size(rt, arg);
                        if text.is_null() {
                            return Err(converterr(b"(unicode conversion error)", arg));
                        }
                        *target = text.cast();
                        *size = length;
                    } else {
                        let (pointer, count) = match convertbuffer(rt, arg) {
                            Ok(found) => found,
                            Err(message) => return Err(converterr(message, arg)),
                        };
                        *target = pointer;
                        *size = count;
                    }
                    fmt.next();
                } else {
                    let target = parse.pointer::<*const c_char>();
                    if is_none {
                        *target = core::ptr::null();
                    } else if has_c_flag(arg, crate::ffi::Py_TPFLAGS_UNICODE_SUBCLASS) {
                        let (text, length) = utf8_and_size(rt, arg);
                        if text.is_null() {
                            return Err(converterr(b"(unicode conversion error)", arg));
                        }
                        if c_bytes(text).len() as isize != length {
                            let _ = rt.raise(Exc::ValueError, "embedded null character");
                            return Err(Vec::new());
                        }
                        *target = text;
                    } else {
                        let expected: &[u8] = if c == b'z' { b"str or None" } else { b"str" };
                        return Err(converterr(expected, arg));
                    }
                }
            }
            b'e' => {
                let encoding_ptr = parse.pointer::<c_char>();
                let recode_strings = match fmt.peek(0) {
                    b's' => true,
                    b't' => false,
                    _ => return Err(converterr(b"(unknown parser marker combination)", arg)),
                };
                let buffer = parse.pointer::<*mut c_char>();
                fmt.next();
                if buffer.is_null() {
                    return Err(converterr(b"(buffer is NULL)", arg));
                }
                let v = value(rt).map_err(|_| Vec::new())?;
                let data: Vec<u8> = if !recode_strings
                    && (rt.has_type_flags(v, TypeFlags::BYTES_SUBCLASS)
                        || rt.has_type_flags(v, TypeFlags::BYTEARRAY_SUBCLASS))
                {
                    bytes::as_vec(v).unwrap_or_default()
                } else if let Some(text) = Gc::<string::Str>::downcast(v) {
                    let encoding_text = if encoding_ptr.is_null() {
                        "utf-8".to_owned()
                    } else {
                        CStr::from_ptr(encoding_ptr).to_string_lossy().into_owned()
                    };
                    let encoded = string::from_str(rt, &encoding_text).and_then(|encoding| {
                        let errors = intern::intern_static(rt, "strict")?;
                        string::encode(rt, text, encoding, errors)
                    });
                    match encoded {
                        Ok(data) => data,
                        Err(_) => return Err(converterr(b"(encoding failed)", arg)),
                    }
                } else {
                    let expected: &[u8] = if recode_strings {
                        b"str"
                    } else {
                        b"str, bytes or bytearray"
                    };
                    return Err(converterr(expected, arg));
                };
                let size = data.len();
                if fmt.peek(0) == b'#' {
                    let psize = parse.pointer::<Py_ssize_t>();
                    fmt.next();
                    if psize.is_null() {
                        return Err(converterr(b"(buffer_len is NULL)", arg));
                    }
                    if (*buffer).is_null() {
                        let scope = CallScope::enter(rt);
                        let memory = PyMem_Malloc(size + 1).cast::<c_char>();
                        drop(scope);
                        if memory.is_null() {
                            let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
                            return Err(Vec::new());
                        }
                        *buffer = memory;
                        parse.freelist.push(Cleanup::Memory(buffer));
                    } else if size as isize + 1 > *psize {
                        let _ = rt.raise(
                            Exc::ValueError,
                            format!(
                                "encoded string too long ({size}, maximum length {})",
                                *psize - 1
                            ),
                        );
                        return Err(Vec::new());
                    }
                    core::ptr::copy_nonoverlapping(data.as_ptr(), (*buffer).cast::<u8>(), size);
                    *(*buffer).add(size) = 0;
                    *psize = size as Py_ssize_t;
                } else {
                    if data.contains(&0) {
                        return Err(converterr(b"encoded string without null bytes", arg));
                    }
                    let scope = CallScope::enter(rt);
                    let memory = PyMem_Malloc(size + 1).cast::<c_char>();
                    drop(scope);
                    if memory.is_null() {
                        let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
                        return Err(Vec::new());
                    }
                    *buffer = memory;
                    parse.freelist.push(Cleanup::Memory(buffer));
                    core::ptr::copy_nonoverlapping(data.as_ptr(), memory.cast::<u8>(), size);
                    *memory.add(size) = 0;
                }
            }
            b'S' | b'Y' | b'U' => {
                let target = parse.pointer::<*mut PyObject>();
                let v = value(rt).map_err(|_| Vec::new())?;
                let (flag, expected): (TypeFlags, &[u8]) = match c {
                    b'S' => (TypeFlags::BYTES_SUBCLASS, b"bytes"),
                    b'Y' => (TypeFlags::BYTEARRAY_SUBCLASS, b"bytearray"),
                    _ => (TypeFlags::STR_SUBCLASS, b"str"),
                };
                if !rt.has_type_flags(v, flag) {
                    return Err(converterr(expected, arg));
                }
                *target = arg;
            }
            b'O' => {
                if fmt.peek(0) == b'!' {
                    let ty = parse.pointer::<PyTypeObject>();
                    let target = parse.pointer::<*mut PyObject>();
                    fmt.next();
                    let matches = match mirror::type_of_c(ty) {
                        Some(expected) => {
                            let v = value(rt).map_err(|_| Vec::new())?;
                            mro::is_subtype(rt.type_of(v), expected)
                        }
                        None => (*arg).ob_type == ty,
                    };
                    if !matches {
                        return Err(converterr(c_bytes((*ty).tp_name), arg));
                    }
                    *target = arg;
                } else if fmt.peek(0) == b'&' {
                    let converter = parse.pointer::<c_void>();
                    let address = parse.pointer::<c_void>();
                    fmt.next();
                    // SAFETY: a converter function pointer (null becomes `None`).
                    let converter: Option<Converter> = core::mem::transmute(converter);
                    let Some(converter) = converter else {
                        return Err(converterr(b"(unspecified)", arg));
                    };
                    let scope = CallScope::enter(rt);
                    let result = converter(arg, address);
                    drop(scope);
                    if result == 0 {
                        return Err(converterr(b"(unspecified)", arg));
                    }
                    if result == PY_CLEANUP_SUPPORTED {
                        parse.freelist.push(Cleanup::Converter(converter, address));
                    }
                } else {
                    let target = parse.pointer::<*mut PyObject>();
                    *target = arg;
                }
            }
            b'w' => {
                let view = parse.pointer::<Py_buffer>();
                if fmt.peek(0) != b'*' {
                    return Err(converterr(b"(invalid use of 'w' format character)", arg));
                }
                fmt.next();
                let scope = CallScope::enter(rt);
                let status = PyObject_GetBuffer(arg, view, PyBUF_WRITABLE);
                drop(scope);
                if status < 0 {
                    rt.clear_exception();
                    return Err(converterr(b"read-write bytes-like object", arg));
                }
                parse.freelist.push(Cleanup::Buffer(view));
            }
            _ => return Err(converterr(b"(impossible<bad format char>)", arg)),
        }
    }
    *format = fmt;
    Ok(())
}

/// `convertitem`: one unit or a parenthesized tuple.
///
/// # Safety
/// As for [`convert_simple`].
unsafe fn convert_item(
    rt: &mut Rt,
    arg: *mut PyObject,
    format: &mut Fmt<'_>,
    parse: &mut Parse<'_, '_>,
    levels: &mut [c_int],
) -> Result<(), Vec<u8>> {
    if format.peek(0) == b'(' {
        let mut fmt = *format;
        fmt.next();
        // SAFETY: forwarded caller contract.
        unsafe { convert_tuple(rt, arg, &mut fmt, parse, levels) }?;
        fmt.next();
        *format = fmt;
        Ok(())
    } else {
        // SAFETY: forwarded caller contract.
        let result = unsafe { convert_simple(rt, arg, format, parse) };
        if result.is_err()
            && let Some(level) = levels.first_mut()
        {
            *level = 0;
        }
        result
    }
}

/// `converttuple`: the items of a tuple (or, deprecated, another sequence) against the
/// units up to the matching `)`.
///
/// # Safety
/// As for [`convert_simple`]; `format` is just after the `(`.
unsafe fn convert_tuple(
    rt: &mut Rt,
    arg: *mut PyObject,
    format: &mut Fmt<'_>,
    parse: &mut Parse<'_, '_>,
    levels: &mut [c_int],
) -> Result<(), Vec<u8>> {
    let mut level = 0;
    let mut n: usize = 0;
    let mut scan = *format;
    // SAFETY: valid object (caller contract).
    let istuple = unsafe { has_c_flag(arg, Py_TPFLAGS_TUPLE_SUBCLASS) };
    let mut mustbetuple = istuple;
    loop {
        let c = scan.next();
        if c == b'(' {
            if level == 0 {
                n += 1;
            }
            level += 1;
        } else if c == b')' {
            if level == 0 {
                break;
            }
            level -= 1;
        } else if matches!(c, b':' | b';' | 0) {
            break;
        } else {
            if level == 0 && c.is_ascii_alphabetic() {
                n += 1;
            }
            if c == b'e' && matches!(scan.peek(0), b's' | b't') {
                scan.next();
                continue;
            }
            if !mustbetuple {
                match c {
                    b'y' | b's' | b'z' if scan.peek(0) != b'*' => mustbetuple = true,
                    b'S' | b'Y' | b'U' => mustbetuple = true,
                    b'O' if scan.peek(0) != b'&' => mustbetuple = true,
                    _ => {}
                }
            }
        }
    }
    let set_level = |levels: &mut [c_int], value: c_int| {
        if let Some(slot) = levels.first_mut() {
            *slot = value;
        }
    };
    // SAFETY: valid object (caller contract).
    let value = unsafe { mirror::value(rt, arg) }.map_err(|_| Vec::new())?;
    let mut temp: *mut PyObject = null_mut();
    let source = if istuple {
        arg
    } else {
        let is_sequence = rt.type_of(value).slot(Slot::GetItem).is_some()
            && !rt.has_type_flags(value, TypeFlags::DICT_SUBCLASS);
        let text_like = rt.has_type_flags(value, TypeFlags::STR_SUBCLASS)
            || rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS)
            || rt.has_type_flags(value, TypeFlags::BYTEARRAY_SUBCLASS);
        if !is_sequence || text_like {
            set_level(levels, 0);
            let mut message = format!("must be {n}-item tuple, not ").into_bytes();
            // SAFETY: valid object.
            message.extend_from_slice(trunc(unsafe { type_name_bytes(arg) }, 50));
            return Err(message);
        }
        if mustbetuple {
            // SAFETY: a valid object has a valid type.
            let name = unsafe { crate::format::type_full_name(rt, (*arg).ob_type, '.') }
                .map_err(|_| Vec::new())?;
            let name: String = name.into_iter().filter_map(char::from_u32).collect();
            let message = format!("argument must be {n}-item tuple, not {name}");
            if rt.warn(Exc::DeprecationWarning, &message, 0).is_err() {
                return Err(Vec::new());
            }
        }
        let len = objects::container::len(rt, value).map_err(|_| Vec::new())?;
        if len != n {
            set_level(levels, 0);
            let kind = if mustbetuple { "tuple" } else { "sequence" };
            return Err(format!("must be {kind} of length {n}, not {len}").into_bytes());
        }
        let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
        let converted = rt.call(tuple_type, &[value]).map_err(|_| Vec::new())?;
        // SAFETY: after init.
        temp = unsafe { mirror::new_ref(rt, converted) };
        if temp.is_null() {
            return Err(Vec::new());
        }
        temp
    };
    // SAFETY: `source` is a tuple object.
    let items = unsafe { tuple_items(source) };
    let release = |temp: *mut PyObject| {
        if !temp.is_null() {
            // SAFETY: our new reference to the converted tuple.
            unsafe { refcnt::decref(temp) };
        }
    };
    if items.len() != n {
        set_level(levels, 0);
        release(temp);
        return Err(format!("must be tuple of length {n}, not {}", items.len()).into_bytes());
    }
    let mut fmt = *format;
    for (index, &item) in items.iter().enumerate() {
        let (first, rest) = match levels.split_first_mut() {
            Some((first, rest)) => (Some(first), rest),
            None => (None, &mut [][..]),
        };
        // SAFETY: forwarded caller contract; tuple items are valid objects.
        if let Err(message) = unsafe { convert_item(rt, item, &mut fmt, parse, rest) } {
            if let Some(first) = first {
                *first = index as c_int + 1;
            }
            release(temp);
            return Err(message);
        }
    }
    *format = fmt;
    release(temp);
    Ok(())
}

/// The positional parser behind `PyArg_ParseTuple`, `PyArg_Parse` (`compat`) and
/// `_PyArg_ParseStack` (`vgetargs1_impl`).
///
/// # Safety
/// After [`crate::init`]; `stack` holds valid objects, `format` is valid and `va` matches it.
unsafe fn vgetargs1_impl(
    rt: &mut Rt,
    compat_args: Option<*mut PyObject>,
    stack: &[*mut PyObject],
    format_ptr: *const c_char,
    va: &mut VaList<'_>,
    compat: bool,
) -> c_int {
    // SAFETY: valid format (caller contract).
    let mut format = unsafe { Fmt::new(format_ptr) };
    let mut levels = [0 as c_int; 32];
    let mut fname: Option<&[u8]> = None;
    let mut message: Option<&[u8]> = None;
    let mut min: isize = -1;
    let mut max: isize = 0;
    let mut level = 0;
    let mut scan = format;
    loop {
        let c = scan.next();
        match c {
            b'(' => {
                if level == 0 {
                    max += 1;
                }
                level += 1;
                if level >= 30 {
                    crate::fatal("too many tuple nesting levels in argument format string");
                }
            }
            b')' => {
                if level == 0 {
                    crate::fatal("excess ')' in getargs format");
                }
                level -= 1;
            }
            0 => break,
            b':' => {
                fname = Some(scan.rest());
                break;
            }
            b';' => {
                message = Some(scan.rest());
                break;
            }
            b'|' => {
                if level == 0 {
                    min = max;
                }
            }
            _ => {
                if level == 0 && c.is_ascii_alphabetic() && c != b'e' {
                    max += 1;
                }
            }
        }
    }
    if level != 0 {
        crate::fatal("missing ')' in getargs format");
    }
    if min < 0 {
        min = max;
    }
    let mut parse = Parse {
        va,
        freelist: Vec::new(),
    };
    if compat {
        let (name, parens) = name_parts(fname, "function");
        if max == 0 {
            if compat_args.is_none() {
                return 1;
            }
            let _ = rt.raise(Exc::TypeError, format!("{name}{parens} takes no arguments"));
            return clean_return(rt, 0, parse.freelist);
        } else if min == 1 && max == 1 {
            let Some(arg) = compat_args else {
                let _ = rt.raise(
                    Exc::TypeError,
                    format!("{name}{parens} takes at least one argument"),
                );
                return clean_return(rt, 0, parse.freelist);
            };
            // SAFETY: forwarded caller contract.
            return match unsafe { convert_item(rt, arg, &mut format, &mut parse, &mut levels) } {
                Ok(()) => clean_return(rt, 1, parse.freelist),
                Err(msg) => {
                    seterror(rt, levels[0] as usize, &msg, &levels[1..], fname, message);
                    clean_return(rt, 0, parse.freelist)
                }
            };
        }
        let _ = rt.raise(
            Exc::SystemError,
            "old style getargs format uses new features",
        );
        return clean_return(rt, 0, parse.freelist);
    }
    let nargs = stack.len() as isize;
    if nargs < min || max < nargs {
        let parens = if fname.is_some() { "()" } else { "" };
        match message {
            None => {
                let (kind, count) = if min == max {
                    ("exactly", max)
                } else if nargs < min {
                    ("at least", min)
                } else {
                    ("at most", max)
                };
                let plural = if count == 1 { "" } else { "s" };
                let short = fname.map_or_else(
                    || "function".to_owned(),
                    |name| text_of(trunc(until_nul(name), 150)),
                );
                let _ = rt.raise(
                    Exc::TypeError,
                    format!(
                        "{short}{parens} takes {kind} {count} argument{plural} ({nargs} given)"
                    ),
                );
            }
            Some(custom) => {
                let _ = rt.raise(Exc::TypeError, text_of(until_nul(custom)));
            }
        }
        return clean_return(rt, 0, parse.freelist);
    }
    for (index, &arg) in stack.iter().enumerate() {
        if format.peek(0) == b'|' {
            format.next();
        }
        // SAFETY: forwarded caller contract.
        if let Err(msg) = unsafe { convert_item(rt, arg, &mut format, &mut parse, &mut levels) } {
            seterror(rt, index + 1, &msg, &levels, fname, message);
            return clean_return(rt, 0, parse.freelist);
        }
    }
    let next = format.peek(0);
    if next != 0 && !next.is_ascii_alphabetic() && !matches!(next, b'(' | b'|' | b':' | b';') {
        let whole = Fmt {
            bytes: format.bytes,
            at: 0,
        };
        let _ = rt.raise(
            Exc::SystemError,
            format!("bad format string: {}", text_of(trunc(whole.rest(), 200))),
        );
        return clean_return(rt, 0, parse.freelist);
    }
    clean_return(rt, 1, parse.freelist)
}

/// `vgetargs1`: `args` must be a tuple unless `compat`.
///
/// # Safety
/// After [`crate::init`]; `args` is null or valid, `format` valid, `va` matching.
unsafe fn vgetargs1(
    rt: &mut Rt,
    args: *mut PyObject,
    format: *const c_char,
    va: &mut VaList<'_>,
    compat: bool,
) -> c_int {
    if compat {
        let compat_args = (!args.is_null()).then_some(args);
        // SAFETY: forwarded caller contract.
        return unsafe { vgetargs1_impl(rt, compat_args, &[], format, va, true) };
    }
    // SAFETY: a valid object (caller contract).
    if args.is_null() || !unsafe { has_c_flag(args, Py_TPFLAGS_TUPLE_SUBCLASS) } {
        let _ = rt.raise(
            Exc::SystemError,
            "new style getargs format but argument is not a tuple",
        );
        return 0;
    }
    // SAFETY: a tuple object.
    let stack = unsafe { tuple_items(args) };
    // SAFETY: forwarded caller contract.
    unsafe { vgetargs1_impl(rt, Some(args), stack, format, va, false) }
}

/// The x2 dict of a C dict argument.
///
/// # Safety
/// After [`crate::init`]; `kwargs` is a valid dict object.
unsafe fn dict_of(rt: &mut Rt, kwargs: *mut PyObject) -> PyResult<Gc<dict::Dict>> {
    // SAFETY: valid object (caller contract).
    let value = unsafe { mirror::value(rt, kwargs) }?;
    Gc::<dict::Dict>::downcast(value)
        .ok_or_else(|| rt.raise(Exc::SystemError, "bad argument to internal function"))
}

/// Where keyword arguments come from: a dict, or `kwnames` with values after the positional
/// arguments.
enum Keywords<'a> {
    None,
    Dict(Gc<dict::Dict>),
    Names(&'a [*mut PyObject], &'a [*mut PyObject]),
}

impl Keywords<'_> {
    /// The number of keyword arguments.
    fn count(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Dict(mapping) => dict::len(*mapping),
            Self::Names(names, _) => names.len(),
        }
    }
}

/// Whether the str `name` equals the UTF-8 bytes `key` (`PyUnicode_EqualToUTF8`).
fn str_equals_utf8(name: Value, key: &[u8]) -> bool {
    let Some(text) = Gc::<string::Str>::downcast(name) else {
        return false;
    };
    let Ok(key) = core::str::from_utf8(key) else {
        return false;
    };
    string::code_points(text).eq(key.chars().map(u32::from))
}

/// Whether two str values are equal (`_PyUnicode_Equal`).
fn str_equal(a: Value, b: Value) -> bool {
    match (
        Gc::<string::Str>::downcast(a),
        Gc::<string::Str>::downcast(b),
    ) {
        (Some(a), Some(b)) => string::code_points(a).eq(string::code_points(b)),
        _ => false,
    }
}

/// A new reference to the keyword argument named by the UTF-8 `key` (`PyDict_GetItemStringRef`
/// or `find_keyword_str`), `Ok(None)` when absent.
///
/// # Safety
/// After [`crate::init`]; the keyword sources hold valid objects.
unsafe fn keyword_by_text(
    rt: &mut Rt,
    keywords: &Keywords<'_>,
    key: &[u8],
) -> PyResult<Option<*mut PyObject>> {
    match keywords {
        Keywords::None => Ok(None),
        Keywords::Dict(mapping) => {
            let text = if let Ok(text) = core::str::from_utf8(key) {
                string::from_str(rt, text)?
            } else {
                let encoding = intern::intern_static(rt, "utf-8")?;
                bytes::decode_builtin(rt, key, encoding, Value::MISSING)?
            };
            match dict::lookup(rt, *mapping, text)? {
                // SAFETY: after init.
                Some(found) => unsafe { mirror::try_new_ref(rt, found) }.map(Some),
                None => Ok(None),
            }
        }
        Keywords::Names(names, values) => {
            for (&name, &value) in names.iter().zip(values.iter()) {
                // SAFETY: valid objects (caller contract).
                let name = unsafe { mirror::value(rt, name) }?;
                if str_equals_utf8(name, key) {
                    // SAFETY: a valid object we hand out a new reference to.
                    unsafe { refcnt::incref(value) };
                    return Ok(Some(value));
                }
            }
            Ok(None)
        }
    }
}

/// A new reference to the keyword argument named by the str `key` (`PyDict_GetItemRef` or
/// `find_keyword`), `Ok(None)` when absent.
///
/// # Safety
/// As for [`keyword_by_text`].
unsafe fn keyword_by_value(
    rt: &mut Rt,
    keywords: &Keywords<'_>,
    key: Value,
) -> PyResult<Option<*mut PyObject>> {
    match keywords {
        Keywords::None => Ok(None),
        Keywords::Dict(mapping) => match dict::lookup(rt, *mapping, key)? {
            // SAFETY: after init.
            Some(found) => unsafe { mirror::try_new_ref(rt, found) }.map(Some),
            None => Ok(None),
        },
        Keywords::Names(names, values) => {
            let mut found_names = Vec::with_capacity(names.len());
            for &name in *names {
                // SAFETY: valid objects (caller contract).
                found_names.push(unsafe { mirror::value(rt, name) }?);
            }
            let hit = found_names
                .iter()
                .position(|&name| name == key)
                .or_else(|| found_names.iter().position(|&name| str_equal(name, key)));
            Ok(hit.map(|index| {
                let value = values[index];
                // SAFETY: a valid object we hand out a new reference to.
                unsafe { refcnt::incref(value) };
                value
            }))
        }
    }
}

/// The keyword names of a parse, for suggestions and `error_unexpected_keyword_arg`.
fn keyword_texts(names: &[Value]) -> Vec<String> {
    names
        .iter()
        .filter_map(|&name| Gc::<string::Str>::downcast(name).map(|text| text.to_string()))
        .collect()
}

/// The unexpected-keyword `TypeError` (with a "Did you mean" suggestion when one is close).
fn raise_unexpected(rt: &mut Rt, key: Value, candidates: &[String], fname: Option<&[u8]>) {
    let (name, parens) = name_parts(fname, "this function");
    let key_text = Gc::<string::Str>::downcast(key).map_or_default(|text| text.to_string());
    let message = match vm::call::suggestion(&key_text, candidates) {
        Some(suggestion) => format!(
            "{name}{parens} got an unexpected keyword argument '{key_text}'. Did you mean '{suggestion}'?"
        ),
        None => format!("{name}{parens} got an unexpected keyword argument '{key_text}'"),
    };
    let _ = rt.raise(Exc::TypeError, message);
}

/// The keyword names of `keywords` in iteration order (dict keys or `kwnames`).
///
/// # Safety
/// After [`crate::init`]; valid objects.
unsafe fn keyword_keys(rt: &mut Rt, keywords: &Keywords<'_>) -> PyResult<Vec<Value>> {
    let mut keys = Vec::new();
    match keywords {
        Keywords::None => {}
        Keywords::Dict(mapping) => {
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(*mapping, &mut cursor) {
                keys.push(key);
            }
        }
        Keywords::Names(names, _) => {
            for &name in *names {
                // SAFETY: valid objects (caller contract).
                keys.push(unsafe { mirror::value(rt, name) }?);
            }
        }
    }
    Ok(keys)
}

/// `error_unexpected_keyword_arg` for the fast parsers.
///
/// # Safety
/// After [`crate::init`]; valid objects.
unsafe fn error_unexpected_keyword_arg(
    rt: &mut Rt,
    keywords: &Keywords<'_>,
    kwtuple: &[Value],
    fname: Option<&[u8]>,
) {
    // SAFETY: forwarded caller contract.
    let Ok(keys) = (unsafe { keyword_keys(rt, keywords) }) else {
        return;
    };
    let candidates = keyword_texts(kwtuple);
    for key in keys {
        if Gc::<string::Str>::downcast(key).is_none() {
            let _ = rt.raise(Exc::TypeError, "keywords must be strings");
            return;
        }
        if !kwtuple
            .iter()
            .any(|&name| name == key || str_equal(name, key))
        {
            raise_unexpected(rt, key, &candidates, fname);
            return;
        }
    }
    let (name, parens) = name_parts(fname, "this function");
    let _ = rt.raise(
        Exc::TypeError,
        format!("invalid keyword argument for {name}{parens}"),
    );
}

/// Reads the NULL-terminated keyword list of a classic keyword parse.
///
/// # Safety
/// `kwlist` is a valid NULL-terminated array of valid C strings.
unsafe fn read_kwlist<'a>(kwlist: *const *const c_char) -> Vec<&'a [u8]> {
    let mut names = Vec::new();
    let mut index = 0;
    loop {
        // SAFETY: NULL-terminated array (caller contract).
        let entry = unsafe { *kwlist.add(index) };
        if entry.is_null() {
            return names;
        }
        // SAFETY: a valid C string (caller contract).
        names.push(unsafe { c_bytes(entry) });
        index += 1;
    }
}

/// `vgetargskeywords_impl`: the classic keyword parser.
///
/// # Safety
/// After [`crate::init`]; valid objects, format, keyword list and matching `va`.
unsafe fn vgetargskeywords_impl(
    rt: &mut Rt,
    args: &[*mut PyObject],
    keywords: Keywords<'_>,
    format_ptr: *const c_char,
    kwlist: *const *const c_char,
    va: &mut VaList<'_>,
) -> c_int {
    // SAFETY: valid format (caller contract).
    let mut format = unsafe { Fmt::new(format_ptr) };
    let mut levels = [0 as c_int; 32];
    let (fname, custom_msg) = match format.after(b':') {
        Some(name) => (Some(name), None),
        None => (None, format.after(b';')),
    };
    let (name, parens) = name_parts(fname, "function");
    let mut parse = Parse {
        va,
        freelist: Vec::new(),
    };
    // SAFETY: valid keyword list (caller contract).
    let kwlist = unsafe { read_kwlist(kwlist) };
    let pos = kwlist.iter().take_while(|name| name.is_empty()).count();
    if kwlist[pos..].iter().any(|name| name.is_empty()) {
        let _ = rt.raise(Exc::SystemError, "Empty keyword parameter name");
        return clean_return(rt, 0, parse.freelist);
    }
    let len = kwlist.len();
    let nargs = args.len();
    let mut nkwargs = keywords.count();
    if nargs + nkwargs > len {
        let keyword = if nargs == 0 { "keyword " } else { "" };
        let plural = if len == 1 { "" } else { "s" };
        let _ = rt.raise(
            Exc::TypeError,
            format!(
                "{name}{parens} takes at most {len} {keyword}argument{plural} ({} given)",
                nargs + nkwargs
            ),
        );
        return clean_return(rt, 0, parse.freelist);
    }
    let mut min = usize::MAX;
    let mut max = usize::MAX;
    let mut skip = false;
    let mut i = 0;
    while i < len {
        if format.peek(0) == b'|' {
            if min != usize::MAX {
                let _ = rt.raise(
                    Exc::SystemError,
                    "Invalid format string (| specified twice)",
                );
                return clean_return(rt, 0, parse.freelist);
            }
            min = i;
            format.next();
            if max != usize::MAX {
                let _ = rt.raise(Exc::SystemError, "Invalid format string ($ before |)");
                return clean_return(rt, 0, parse.freelist);
            }
        }
        if format.peek(0) == b'$' {
            if max != usize::MAX {
                let _ = rt.raise(
                    Exc::SystemError,
                    "Invalid format string ($ specified twice)",
                );
                return clean_return(rt, 0, parse.freelist);
            }
            max = i;
            format.next();
            if max < pos {
                let _ = rt.raise(Exc::SystemError, "Empty parameter name after $");
                return clean_return(rt, 0, parse.freelist);
            }
            if skip {
                break;
            }
            if max < nargs {
                if max == 0 {
                    let _ = rt.raise(
                        Exc::TypeError,
                        format!("{name}{parens} takes no positional arguments"),
                    );
                } else {
                    let kind = if min == usize::MAX {
                        "exactly"
                    } else {
                        "at most"
                    };
                    let plural = if max == 1 { "" } else { "s" };
                    let _ = rt.raise(
                        Exc::TypeError,
                        format!("{name}{parens} takes {kind} {max} positional argument{plural} ({nargs} given)"),
                    );
                }
                return clean_return(rt, 0, parse.freelist);
            }
        }
        if is_end_of_format(format.peek(0)) {
            let _ = rt.raise(
                Exc::SystemError,
                format!("More keyword list entries ({len}) than format specifiers ({i})"),
            );
            return clean_return(rt, 0, parse.freelist);
        }
        if !skip {
            let current = if i < nargs {
                // SAFETY: a valid argument we take a reference to.
                unsafe { refcnt::incref(args[i]) };
                Some(args[i])
            } else if nkwargs > 0 && i >= pos {
                // SAFETY: forwarded caller contract.
                match unsafe { keyword_by_text(rt, &keywords, kwlist[i]) } {
                    Ok(found) => {
                        if found.is_some() {
                            nkwargs -= 1;
                        }
                        found
                    }
                    Err(_) => return clean_return(rt, 0, parse.freelist),
                }
            } else {
                None
            };
            if let Some(current) = current {
                // SAFETY: forwarded caller contract.
                let result =
                    unsafe { convert_item(rt, current, &mut format, &mut parse, &mut levels) };
                // SAFETY: our reference.
                unsafe { refcnt::decref(current) };
                if let Err(msg) = result {
                    seterror(rt, i + 1, &msg, &levels, fname, custom_msg);
                    return clean_return(rt, 0, parse.freelist);
                }
                i += 1;
                continue;
            }
            if i < min {
                if i < pos {
                    skip = true;
                } else {
                    let _ = rt.raise(
                        Exc::TypeError,
                        format!(
                            "{name}{parens} missing required argument '{}' (pos {})",
                            text_of(kwlist[i]),
                            i + 1
                        ),
                    );
                    return clean_return(rt, 0, parse.freelist);
                }
            }
            if nkwargs == 0 && !skip {
                return clean_return(rt, 1, parse.freelist);
            }
        }
        if let Some(message) = skip_item(&mut format, Some(&mut *parse.va)) {
            let _ = rt.raise(
                Exc::SystemError,
                format!("{message}: '{}'", text_of(format.rest())),
            );
            return clean_return(rt, 0, parse.freelist);
        }
        i += 1;
    }
    if skip {
        let least = pos.min(min);
        let kind = if least < i { "at least" } else { "exactly" };
        let plural = if least == 1 { "" } else { "s" };
        let _ = rt.raise(
            Exc::TypeError,
            format!(
                "{name}{parens} takes {kind} {least} positional argument{plural} ({nargs} given)"
            ),
        );
        return clean_return(rt, 0, parse.freelist);
    }
    let next = format.peek(0);
    if !is_end_of_format(next) && next != b'|' && next != b'$' {
        let _ = rt.raise(
            Exc::SystemError,
            format!(
                "more argument specifiers than keyword list entries (remaining format:'{}')",
                text_of(format.rest())
            ),
        );
        return clean_return(rt, 0, parse.freelist);
    }
    if nkwargs > 0 {
        for (index, &keyword) in kwlist.iter().enumerate().take(nargs).skip(pos) {
            // SAFETY: forwarded caller contract.
            match unsafe { keyword_by_text(rt, &keywords, keyword) } {
                Err(_) => return clean_return(rt, 0, parse.freelist),
                Ok(Some(found)) => {
                    // SAFETY: our reference.
                    unsafe { refcnt::decref(found) };
                    let _ = rt.raise(
                        Exc::TypeError,
                        format!(
                            "argument for {name}{parens} given by name ('{}') and position ({})",
                            text_of(keyword),
                            index + 1
                        ),
                    );
                    return clean_return(rt, 0, parse.freelist);
                }
                Ok(None) => {}
            }
        }
        // SAFETY: forwarded caller contract.
        let Ok(mut keys) = (unsafe { keyword_keys(rt, &keywords) }) else {
            return clean_return(rt, 0, parse.freelist);
        };
        if let Keywords::Names(..) = keywords {
            // CPython walks only the first `nkwargs` names here (the count left after matching).
            keys.truncate(nkwargs);
        }
        let candidates: Vec<String> = kwlist[pos..].iter().map(|name| text_of(name)).collect();
        for key in keys {
            if Gc::<string::Str>::downcast(key).is_none() {
                let _ = rt.raise(Exc::TypeError, "keywords must be strings");
                return clean_return(rt, 0, parse.freelist);
            }
            if !kwlist[pos..].iter().any(|name| str_equals_utf8(key, name)) {
                let (name, parens) = name_parts(fname, "this function");
                let key_text =
                    Gc::<string::Str>::downcast(key).map_or_default(|text| text.to_string());
                let message = match vm::call::suggestion(&key_text, &candidates) {
                    Some(suggestion) => format!(
                        "{name}{parens} got an unexpected keyword argument '{key_text}'. Did you mean '{suggestion}'?"
                    ),
                    None => {
                        format!("{name}{parens} got an unexpected keyword argument '{key_text}'")
                    }
                };
                let _ = rt.raise(Exc::TypeError, message);
                return clean_return(rt, 0, parse.freelist);
            }
        }
        let (name, parens) = name_parts(fname, "this function");
        let _ = rt.raise(
            Exc::TypeError,
            format!("invalid keyword argument for {name}{parens}"),
        );
        return clean_return(rt, 0, parse.freelist);
    }
    clean_return(rt, 1, parse.freelist)
}

/// `skipitem`: steps over one unit (and its variadic arguments when `va` is given).
fn skip_item(format: &mut Fmt<'_>, mut va: Option<&mut VaList<'_>>) -> Option<&'static str> {
    /// Steps over one pointer argument.
    fn skip_pointer(va: &mut Option<&mut VaList<'_>>) {
        if let Some(va) = va.as_deref_mut() {
            // SAFETY: the variadic arguments match the format (the parsers' contract) and
            // every skipped argument is a pointer.
            let _ = unsafe { va.next_arg::<*mut c_void>() };
        }
    }
    let mut fmt = *format;
    let c = fmt.next();
    match c {
        b'b' | b'B' | b'h' | b'H' | b'i' | b'I' | b'l' | b'k' | b'L' | b'K' | b'n' | b'f'
        | b'd' | b'D' | b'c' | b'C' | b'p' | b'S' | b'Y' | b'U' => skip_pointer(&mut va),
        b'e' | b's' | b'z' | b'y' | b'w' => {
            if c == b'e' {
                skip_pointer(&mut va);
                if !matches!(fmt.peek(0), b's' | b't') {
                    return Some("impossible<bad format char>");
                }
                fmt.next();
            }
            skip_pointer(&mut va);
            if c == b'w' && fmt.peek(0) != b'*' {
                return Some("impossible<bad format char>");
            }
            if fmt.peek(0) == b'#' {
                skip_pointer(&mut va);
                fmt.next();
            } else if matches!(c, b's' | b'z' | b'y' | b'w') && fmt.peek(0) == b'*' {
                fmt.next();
            }
        }
        b'O' => {
            if fmt.peek(0) == b'!' {
                fmt.next();
                skip_pointer(&mut va);
                skip_pointer(&mut va);
            } else if fmt.peek(0) == b'&' {
                skip_pointer(&mut va);
                skip_pointer(&mut va);
                fmt.next();
            } else {
                skip_pointer(&mut va);
            }
        }
        b'(' => loop {
            if fmt.peek(0) == b')' {
                fmt.next();
                break;
            }
            if is_end_of_format(fmt.peek(0)) {
                return Some("Unmatched left paren in format string");
            }
            if let Some(message) = skip_item(&mut fmt, va.as_deref_mut()) {
                return Some(message);
            }
        },
        b')' => return Some("Unmatched right paren in format string"),
        _ => return Some("impossible<bad format char>"),
    }
    *format = fmt;
    None
}

/// The parsed shape of a `_PyArg_Parser` after `parser_init`.
struct ParserInfo<'a> {
    pos: usize,
    fname: Option<&'a [u8]>,
    custom_msg: Option<&'a [u8]>,
    min: usize,
    max: usize,
    kwtuple: Vec<Value>,
}

/// What [`parse_format`] reads from a parser format: the function name after `:`, the custom
/// message after `;`, and the minimum and maximum positional counts.
type FormatShape<'a> = (Option<&'a [u8]>, Option<&'a [u8]>, usize, usize);

/// `parse_format`: the minimum and maximum positional counts of a parser format.
fn parse_format<'a>(
    rt: &mut Rt,
    format: Fmt<'a>,
    total: usize,
    npos: usize,
) -> PyResult<FormatShape<'a>> {
    let (fname, custom) = match format.after(b':') {
        Some(name) => (Some(name), None),
        None => (None, format.after(b';')),
    };
    let mut fmt = format;
    let mut min = usize::MAX;
    let mut max = usize::MAX;
    for i in 0..total {
        if fmt.peek(0) == b'|' {
            if min != usize::MAX {
                return Err(rt.raise(
                    Exc::SystemError,
                    "Invalid format string (| specified twice)",
                ));
            }
            if max != usize::MAX {
                return Err(rt.raise(Exc::SystemError, "Invalid format string ($ before |)"));
            }
            min = i;
            fmt.next();
        }
        if fmt.peek(0) == b'$' {
            if max != usize::MAX {
                return Err(rt.raise(
                    Exc::SystemError,
                    "Invalid format string ($ specified twice)",
                ));
            }
            if i < npos {
                return Err(rt.raise(Exc::SystemError, "Empty parameter name after $"));
            }
            max = i;
            fmt.next();
        }
        if is_end_of_format(fmt.peek(0)) {
            return Err(rt.raise(
                Exc::SystemError,
                format!("More keyword list entries ({total}) than format specifiers ({i})"),
            ));
        }
        if let Some(message) = skip_item(&mut fmt, None) {
            return Err(rt.raise(
                Exc::SystemError,
                format!("{message}: '{}'", text_of(fmt.rest())),
            ));
        }
    }
    let next = fmt.peek(0);
    if !is_end_of_format(next) && next != b'|' && next != b'$' {
        return Err(rt.raise(
            Exc::SystemError,
            format!(
                "more argument specifiers than keyword list entries (remaining format:'{}')",
                text_of(fmt.rest())
            ),
        ));
    }
    Ok((fname, custom, min.min(total), max.min(total)))
}

/// `parser_init`: fills a `_PyArg_Parser` once (keyword tuple interned and immortal).
///
/// # Safety
/// After [`crate::init`]; `parser` is a valid parser in static C memory.
unsafe fn parser_init<'a>(rt: &mut Rt, parser: *mut _PyArg_Parser) -> PyResult<ParserInfo<'a>> {
    // SAFETY: a valid parser (caller contract).
    if unsafe { (*parser).once } != ONCE_INITIALIZED {
        // The parser caches the keyword tuple, an object of one interpreter: its contents are
        // per interpreter (ADR 0113), pristine in every other one.
        // SAFETY: a parser in static C memory, written only under the C API lock.
        unsafe { crate::binding::region(parser.cast(), size_of::<_PyArg_Parser>(), false) };
    }
    // SAFETY: a valid parser (caller contract).
    let p = unsafe { &mut *parser };
    if p.once != ONCE_INITIALIZED {
        // SAFETY: valid keyword list.
        let keywords = unsafe { read_kwlist(p.keywords) };
        let pos = keywords.iter().take_while(|name| name.is_empty()).count();
        if keywords[pos..].iter().any(|name| name.is_empty()) {
            return Err(rt.raise(Exc::SystemError, "Empty keyword parameter name"));
        }
        let total = keywords.len();
        let (fname, custom, min, max) = if p.format.is_null() {
            (None, None, 0, 0)
        } else {
            // SAFETY: a valid format string.
            let format = unsafe { Fmt::new(p.format) };
            parse_format(rt, format, total, pos)?
        };
        if p.kwtuple.is_null() {
            let mut names = Vec::with_capacity(total - pos);
            for name in &keywords[pos..] {
                let text = if let Ok(text) = core::str::from_utf8(name) {
                    string::from_str(rt, text)?
                } else {
                    let encoding = intern::intern_static(rt, "utf-8")?;
                    bytes::decode_builtin(rt, name, encoding, Value::MISSING)?
                };
                let text = Gc::<string::Str>::downcast(text)
                    .ok_or_else(|| rt.raise(Exc::SystemError, "keyword name is not a str"))?;
                names.push(intern::intern(rt, text)?);
            }
            let kwtuple = tuple::from_slice(rt, &names)?;
            // SAFETY: after init.
            let op = unsafe { mirror::try_new_ref(rt, kwtuple) }?;
            // SAFETY: our reference; the parser keeps it for the life of the process.
            unsafe { refcnt::make_immortal(op) };
            p.kwtuple = op;
            p.is_kwtuple_owned = 1;
        } else {
            p.is_kwtuple_owned = 0;
        }
        p.pos = pos as c_int;
        if !p.format.is_null() {
            p.fname = fname.map_or(core::ptr::null(), |name| name.as_ptr().cast());
            p.custom_msg = custom.map_or(core::ptr::null(), |text| text.as_ptr().cast());
        }
        p.min = min as c_int;
        p.max = max as c_int;
        p.once = ONCE_INITIALIZED;
    }
    // SAFETY: the keyword tuple is a valid tuple object.
    let kwtuple_value = unsafe { mirror::value(rt, p.kwtuple) }?;
    let kwtuple = Gc::<tuple::Tuple>::downcast(kwtuple_value)
        .map_or_default(|names| tuple::as_slice(&names).to_vec());
    let fname = (!p.fname.is_null())
        // SAFETY: a NUL-terminated name in static memory.
        .then(|| unsafe { c_bytes(p.fname) });
    let custom_msg = (!p.custom_msg.is_null())
        // SAFETY: as above.
        .then(|| unsafe { c_bytes(p.custom_msg) });
    Ok(ParserInfo {
        pos: usize::try_from(p.pos).unwrap_or(0),
        fname,
        custom_msg,
        min: usize::try_from(p.min).unwrap_or(0),
        max: usize::try_from(p.max).unwrap_or(0),
        kwtuple,
    })
}

/// `vgetargskeywordsfast_impl`: the `_PyArg_Parser` keyword parser.
///
/// # Safety
/// After [`crate::init`]; valid objects, a valid parser and matching `va`.
unsafe fn vgetargskeywordsfast_impl(
    rt: &mut Rt,
    args: &[*mut PyObject],
    keywords: Keywords<'_>,
    parser: *mut _PyArg_Parser,
    va: &mut VaList<'_>,
) -> c_int {
    if parser.is_null() {
        bad_internal_call(rt, 2307);
        return 0;
    }
    // SAFETY: forwarded caller contract.
    let Ok(info) = (unsafe { parser_init(rt, parser) }) else {
        return 0;
    };
    let mut parse = Parse {
        va,
        freelist: Vec::new(),
    };
    let mut levels = [0 as c_int; 32];
    let len = info.pos + info.kwtuple.len();
    let nargs = args.len();
    let mut nkwargs = keywords.count();
    let (name, parens) = name_parts(info.fname, "function");
    if nargs + nkwargs > len {
        let keyword = if nargs == 0 { "keyword " } else { "" };
        let plural = if len == 1 { "" } else { "s" };
        let _ = rt.raise(
            Exc::TypeError,
            format!(
                "{name}{parens} takes at most {len} {keyword}argument{plural} ({} given)",
                nargs + nkwargs
            ),
        );
        return clean_return(rt, 0, parse.freelist);
    }
    if info.max < nargs {
        if info.max == 0 {
            let _ = rt.raise(
                Exc::TypeError,
                format!("{name}{parens} takes no positional arguments"),
            );
        } else {
            let kind = if info.min < info.max {
                "at most"
            } else {
                "exactly"
            };
            let plural = if info.max == 1 { "" } else { "s" };
            let _ = rt.raise(
                Exc::TypeError,
                format!(
                    "{name}{parens} takes {kind} {} positional argument{plural} ({nargs} given)",
                    info.max
                ),
            );
        }
        return clean_return(rt, 0, parse.freelist);
    }
    // SAFETY: a parser with a format string (len > 0 requires one).
    let mut format = unsafe { Fmt::new((*parser).format) };
    for i in 0..len {
        if format.peek(0) == b'|' {
            format.next();
        }
        if format.peek(0) == b'$' {
            format.next();
        }
        let current = if i < nargs {
            // SAFETY: a valid argument we take a reference to.
            unsafe { refcnt::incref(args[i]) };
            Some(args[i])
        } else if nkwargs > 0 && i >= info.pos {
            let keyword = info.kwtuple[i - info.pos];
            // SAFETY: forwarded caller contract.
            match unsafe { keyword_by_value(rt, &keywords, keyword) } {
                Ok(found) => {
                    if found.is_some() {
                        nkwargs -= 1;
                    }
                    found
                }
                Err(_) => return clean_return(rt, 0, parse.freelist),
            }
        } else {
            None
        };
        if let Some(current) = current {
            // SAFETY: forwarded caller contract.
            let result = unsafe { convert_item(rt, current, &mut format, &mut parse, &mut levels) };
            // SAFETY: our reference.
            unsafe { refcnt::decref(current) };
            if let Err(msg) = result {
                seterror(rt, i + 1, &msg, &levels, info.fname, info.custom_msg);
                return clean_return(rt, 0, parse.freelist);
            }
            continue;
        }
        if i < info.min {
            if i < info.pos {
                let least = info.pos.min(info.min);
                let kind = if least < info.max {
                    "at least"
                } else {
                    "exactly"
                };
                let plural = if least == 1 { "" } else { "s" };
                let _ = rt.raise(
                    Exc::TypeError,
                    format!("{name}{parens} takes {kind} {least} positional argument{plural} ({nargs} given)"),
                );
            } else {
                let keyword = keyword_texts(&info.kwtuple[i - info.pos..=i - info.pos])
                    .pop()
                    .unwrap_or_default();
                let _ = rt.raise(
                    Exc::TypeError,
                    format!(
                        "{name}{parens} missing required argument '{keyword}' (pos {})",
                        i + 1
                    ),
                );
            }
            return clean_return(rt, 0, parse.freelist);
        }
        if nkwargs == 0 {
            return clean_return(rt, 1, parse.freelist);
        }
        let _ = skip_item(&mut format, Some(&mut *parse.va));
    }
    if nkwargs > 0 {
        for index in info.pos..nargs {
            let keyword = info.kwtuple[index - info.pos];
            // SAFETY: forwarded caller contract.
            match unsafe { keyword_by_value(rt, &keywords, keyword) } {
                Err(_) => return clean_return(rt, 0, parse.freelist),
                Ok(Some(found)) => {
                    // SAFETY: our reference.
                    unsafe { refcnt::decref(found) };
                    let keyword = keyword_texts(&[keyword]).pop().unwrap_or_default();
                    let _ = rt.raise(
                        Exc::TypeError,
                        format!(
                            "argument for {name}{parens} given by name ('{keyword}') and position ({})",
                            index + 1
                        ),
                    );
                    return clean_return(rt, 0, parse.freelist);
                }
                Ok(None) => {}
            }
        }
        // SAFETY: forwarded caller contract.
        unsafe { error_unexpected_keyword_arg(rt, &keywords, &info.kwtuple, info.fname) };
        return clean_return(rt, 0, parse.freelist);
    }
    clean_return(rt, 1, parse.freelist)
}

/// The keyword source of a dict argument (`Keywords::None` for NULL).
///
/// # Safety
/// After [`crate::init`]; `kwargs` is null or a valid dict.
unsafe fn dict_keywords<'a>(rt: &mut Rt, kwargs: *mut PyObject) -> PyResult<Keywords<'a>> {
    if kwargs.is_null() {
        return Ok(Keywords::None);
    }
    // SAFETY: forwarded caller contract.
    Ok(Keywords::Dict(unsafe { dict_of(rt, kwargs) }?))
}

/// The keyword source of a vectorcall (`kwnames` with the values after `args[..nargs]`).
///
/// # Safety
/// `kwnames` is null or a valid tuple; `args` holds `nargs + len(kwnames)` objects.
unsafe fn names_keywords<'a>(
    kwnames: *mut PyObject,
    args: *const *mut PyObject,
    nargs: usize,
) -> Keywords<'a> {
    if kwnames.is_null() {
        return Keywords::None;
    }
    // SAFETY: a valid tuple (caller contract).
    let names = unsafe { tuple_items(kwnames) };
    // SAFETY: the values follow the positional arguments (caller contract).
    let values = unsafe { core::slice::from_raw_parts(args.add(nargs), names.len()) };
    Keywords::Names(names, values)
}

/// The positional arguments of a vectorcall as a slice (empty for NULL).
///
/// # Safety
/// `args` is null (with `nargs` 0) or holds `nargs` objects.
unsafe fn stack_of<'a>(args: *const *mut PyObject, nargs: Py_ssize_t) -> &'a [*mut PyObject] {
    let count = usize::try_from(nargs).unwrap_or(0);
    if args.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: forwarded caller contract.
    unsafe { core::slice::from_raw_parts(args, count) }
}

/// Whether `args` is a tuple and `keywords` null or a dict.
///
/// # Safety
/// `args` and `keywords` are null or valid objects.
const unsafe fn is_tuple_and_dict(args: *mut PyObject, keywords: *mut PyObject) -> bool {
    // SAFETY: valid non-null objects (caller contract).
    !args.is_null()
        && unsafe { has_c_flag(args, Py_TPFLAGS_TUPLE_SUBCLASS) }
        && (keywords.is_null() || unsafe { has_c_flag(keywords, Py_TPFLAGS_DICT_SUBCLASS) })
}

/// Checks the arguments of the classic keyword entry points; 0 after `BadInternalCall`.
///
/// # Safety
/// `args` and `keywords` are null or valid.
unsafe fn check_keyword_call(
    rt: &mut Rt,
    args: *mut PyObject,
    keywords: *mut PyObject,
    format: *const c_char,
    kwlist: *const *const c_char,
    line: u32,
) -> bool {
    // SAFETY: valid objects (caller contract).
    let bad = unsafe { !is_tuple_and_dict(args, keywords) } || format.is_null() || kwlist.is_null();
    if bad {
        bad_internal_call(rt, line);
    }
    !bad
}

/// The classic keyword parse of a tuple and an optional dict.
///
/// # Safety
/// After [`crate::init`]; checked arguments and matching `va`.
unsafe fn tuple_and_keywords(
    rt: &mut Rt,
    args: *mut PyObject,
    keywords: *mut PyObject,
    format: *const c_char,
    kwlist: *const *const c_char,
    va: &mut VaList<'_>,
) -> c_int {
    // SAFETY: forwarded caller contract.
    let Ok(source) = (unsafe { dict_keywords(rt, keywords) }) else {
        return 0;
    };
    // SAFETY: a tuple object.
    let stack = unsafe { tuple_items(args) };
    // SAFETY: forwarded caller contract.
    unsafe { vgetargskeywords_impl(rt, stack, source, format, kwlist, va) }
}

/// `PyArg_Parse`: the old-style parse of a single object; 1 on success, 0 with an exception.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_Parse(
    args: *mut PyObject,
    format: *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargs1(rt, args, format, &mut va, true) }
}

/// `_PyArg_Parse_SizeT`: `PyArg_Parse` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_Parse_SizeT(
    args: *mut PyObject,
    format: *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargs1(rt, args, format, &mut va, true) }
}

/// `PyArg_ParseTuple`: parses a tuple of positional arguments; 1 on success, 0 with an exception.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_ParseTuple(
    args: *mut PyObject,
    format: *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargs1(rt, args, format, &mut va, false) }
}

/// `_PyArg_ParseTuple_SizeT`: `PyArg_ParseTuple` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_ParseTuple_SizeT(
    args: *mut PyObject,
    format: *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargs1(rt, args, format, &mut va, false) }
}

/// `PyArg_VaParse`: `PyArg_ParseTuple` over a copy of `va`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_VaParse(
    args: *mut PyObject,
    format: *const c_char,
    va: VaList<'_>,
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let mut copy = va.clone();
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargs1(rt, args, format, &mut copy, false) }
}

/// `_PyArg_VaParse_SizeT`: `PyArg_VaParse` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_VaParse_SizeT(
    args: *mut PyObject,
    format: *const c_char,
    va: VaList<'_>,
) -> c_int {
    // SAFETY: forwarded C caller contract.
    unsafe { PyArg_VaParse(args, format, va) }
}

/// `_PyArg_ParseStack`: `PyArg_ParseTuple` over a vectorcall argument array.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_ParseStack(
    args: *const *mut PyObject,
    nargs: Py_ssize_t,
    format: *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `args` holds `nargs` objects (C caller contract).
    let stack = unsafe { stack_of(args, nargs) };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargs1_impl(rt, None, stack, format, &mut va, false) }
}

/// `PyArg_ParseArray`: `PyArg_ParseTuple` over an argument array (3.15).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_ParseArray(
    args: *const *mut PyObject,
    nargs: Py_ssize_t,
    format: *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `args` holds `nargs` objects (C caller contract).
    let stack = unsafe { stack_of(args, nargs) };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargs1_impl(rt, None, stack, format, &mut va, false) }
}

/// `PyArg_ParseArrayAndKeywords`: the classic keyword parse of a vectorcall argument array (3.15).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_ParseArrayAndKeywords(
    args: *const *mut PyObject,
    nargs: Py_ssize_t,
    kwnames: *mut PyObject,
    format: *const c_char,
    kwlist: *const *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `kwnames` is null or a valid object (C caller contract).
    let bad = (args.is_null() && nargs != 0)
        || (!kwnames.is_null() && !unsafe { has_c_flag(kwnames, Py_TPFLAGS_TUPLE_SUBCLASS) })
        || format.is_null()
        || kwlist.is_null();
    if bad {
        bad_internal_call(rt, 160);
        return 0;
    }
    // SAFETY: `args` holds `nargs` objects then the keyword values (C caller contract).
    let (stack, keywords) = unsafe {
        (
            stack_of(args, nargs),
            names_keywords(kwnames, args, usize::try_from(nargs).unwrap_or(0)),
        )
    };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargskeywords_impl(rt, stack, keywords, format, kwlist, &mut va) }
}

/// `PyArg_ParseTupleAndKeywords`: parses positional and keyword arguments by `kwlist`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_ParseTupleAndKeywords(
    args: *mut PyObject,
    keywords: *mut PyObject,
    format: *const c_char,
    kwlist: *const *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    if !unsafe { check_keyword_call(rt, args, keywords, format, kwlist, 1435) } {
        return 0;
    }
    // SAFETY: forwarded C caller contract.
    unsafe { tuple_and_keywords(rt, args, keywords, format, kwlist, &mut va) }
}

/// `_PyArg_ParseTupleAndKeywords_SizeT`: `PyArg_ParseTupleAndKeywords` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_ParseTupleAndKeywords_SizeT(
    args: *mut PyObject,
    keywords: *mut PyObject,
    format: *const c_char,
    kwlist: *const *const c_char,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    if !unsafe { check_keyword_call(rt, args, keywords, format, kwlist, 1459) } {
        return 0;
    }
    // SAFETY: forwarded C caller contract.
    unsafe { tuple_and_keywords(rt, args, keywords, format, kwlist, &mut va) }
}

/// `PyArg_VaParseTupleAndKeywords`: `PyArg_ParseTupleAndKeywords` over a copy of `va`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_VaParseTupleAndKeywords(
    args: *mut PyObject,
    keywords: *mut PyObject,
    format: *const c_char,
    kwlist: *const *const c_char,
    va: VaList<'_>,
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    if !unsafe { check_keyword_call(rt, args, keywords, format, kwlist, 1485) } {
        return 0;
    }
    let mut copy = va.clone();
    // SAFETY: forwarded C caller contract.
    unsafe { tuple_and_keywords(rt, args, keywords, format, kwlist, &mut copy) }
}

/// `_PyArg_VaParseTupleAndKeywords_SizeT`: `PyArg_VaParseTupleAndKeywords` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_VaParseTupleAndKeywords_SizeT(
    args: *mut PyObject,
    keywords: *mut PyObject,
    format: *const c_char,
    kwlist: *const *const c_char,
    va: VaList<'_>,
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    if !unsafe { check_keyword_call(rt, args, keywords, format, kwlist, 1510) } {
        return 0;
    }
    let mut copy = va.clone();
    // SAFETY: forwarded C caller contract.
    unsafe { tuple_and_keywords(rt, args, keywords, format, kwlist, &mut copy) }
}

/// `_PyArg_ParseTupleAndKeywordsFast`: the `_PyArg_Parser` parse of a tuple and a dict.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_ParseTupleAndKeywordsFast(
    args: *mut PyObject,
    keywords: *mut PyObject,
    parser: *mut _PyArg_Parser,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (C caller contract).
    let bad = unsafe { !is_tuple_and_dict(args, keywords) };
    if bad {
        bad_internal_call(rt, 2505);
        return 0;
    }
    // SAFETY: forwarded C caller contract.
    let Ok(source) = (unsafe { dict_keywords(rt, keywords) }) else {
        return 0;
    };
    // SAFETY: a tuple object.
    let stack = unsafe { tuple_items(args) };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargskeywordsfast_impl(rt, stack, source, parser, &mut va) }
}

/// `_PyArg_ParseStackAndKeywords`: the `_PyArg_Parser` parse of a vectorcall.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_ParseStackAndKeywords(
    args: *const *mut PyObject,
    nargs: Py_ssize_t,
    kwnames: *mut PyObject,
    parser: *mut _PyArg_Parser,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `kwnames` is null or a valid object (C caller contract).
    if !kwnames.is_null() && !unsafe { has_c_flag(kwnames, Py_TPFLAGS_TUPLE_SUBCLASS) } {
        bad_internal_call(rt, 2312);
        return 0;
    }
    // SAFETY: `args` holds `nargs` objects then the keyword values (C caller contract).
    let (stack, keywords) = unsafe {
        (
            stack_of(args, nargs),
            names_keywords(kwnames, args, usize::try_from(nargs).unwrap_or(0)),
        )
    };
    // SAFETY: forwarded C caller contract.
    unsafe { vgetargskeywordsfast_impl(rt, stack, keywords, parser, &mut va) }
}

/// `_PyArg_UnpackKeywords`: places the arguments of a `_PyArg_Parser` call in `buf` (borrowed;
/// absent optional arguments are NULL); `args` itself on the fast path, NULL on error.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_UnpackKeywords(
    args: *const *mut PyObject,
    nargs: Py_ssize_t,
    kwargs: *mut PyObject,
    kwnames: *mut PyObject,
    parser: *mut _PyArg_Parser,
    minpos: c_int,
    maxpos: c_int,
    minkw: c_int,
    varpos: c_int,
    buf: *mut *mut PyObject,
) -> *const *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if parser.is_null() {
        bad_internal_call(rt, 2536);
        return core::ptr::null();
    }
    // SAFETY: `kwnames` is null or a valid object (C caller contract).
    if !kwnames.is_null() && !unsafe { has_c_flag(kwnames, Py_TPFLAGS_TUPLE_SUBCLASS) } {
        bad_internal_call(rt, 2541);
        return core::ptr::null();
    }
    let args: *const *mut PyObject = if args.is_null() && nargs == 0 {
        buf
    } else {
        args
    };
    // SAFETY: forwarded C caller contract.
    let Ok(info) = (unsafe { parser_init(rt, parser) }) else {
        return core::ptr::null();
    };
    let nargs_count = usize::try_from(nargs).unwrap_or(0);
    let keywords = if kwargs.is_null() {
        // SAFETY: forwarded C caller contract.
        unsafe { names_keywords(kwnames, args, nargs_count) }
    } else {
        // SAFETY: forwarded C caller contract.
        match unsafe { dict_keywords(rt, kwargs) } {
            Ok(source) => source,
            Err(_) => return core::ptr::null(),
        }
    };
    let minpos = usize::try_from(minpos).unwrap_or(0);
    let maxpos = usize::try_from(maxpos).unwrap_or(0);
    let minkw = usize::try_from(minkw).unwrap_or(0);
    let varpos = varpos != 0;
    let reqlimit = if minkw > 0 { maxpos + minkw } else { minpos };
    let posonly = info.pos;
    let minposonly = posonly.min(minpos);
    let maxargs = posonly + info.kwtuple.len();
    let mut nkwargs = keywords.count();
    let (name, parens) = name_parts(info.fname, "function");
    if nkwargs == 0 && minkw == 0 && minpos <= nargs_count && (varpos || nargs_count <= maxpos) {
        return args;
    }
    if !varpos && nargs_count + nkwargs > maxargs {
        let keyword = if nargs_count == 0 { "keyword " } else { "" };
        let plural = if maxargs == 1 { "" } else { "s" };
        let _ = rt.raise(
            Exc::TypeError,
            format!(
                "{name}{parens} takes at most {maxargs} {keyword}argument{plural} ({} given)",
                nargs_count + nkwargs
            ),
        );
        return core::ptr::null();
    }
    if !varpos && nargs_count > maxpos {
        if maxpos == 0 {
            let _ = rt.raise(
                Exc::TypeError,
                format!("{name}{parens} takes no positional arguments"),
            );
        } else {
            let kind = if minpos < maxpos {
                "at most"
            } else {
                "exactly"
            };
            let plural = if maxpos == 1 { "" } else { "s" };
            let _ = rt.raise(
                Exc::TypeError,
                format!("{name}{parens} takes {kind} {maxpos} positional argument{plural} ({nargs_count} given)"),
            );
        }
        return core::ptr::null();
    }
    if nargs_count < minposonly {
        let kind = if varpos || minposonly < maxpos {
            "at least"
        } else {
            "exactly"
        };
        let plural = if minposonly == 1 { "" } else { "s" };
        let _ = rt.raise(
            Exc::TypeError,
            format!("{name}{parens} takes {kind} {minposonly} positional argument{plural} ({nargs_count} given)"),
        );
        return core::ptr::null();
    }
    let copied = if varpos {
        maxpos.min(nargs_count)
    } else {
        nargs_count
    };
    for index in 0..copied {
        // SAFETY: `args` holds `nargs` objects and `buf` has room for every parameter.
        unsafe { *buf.add(index) = *args.add(index) };
    }
    for i in copied.max(posonly)..maxargs {
        let current = if nkwargs > 0 {
            let keyword = info.kwtuple[i - posonly];
            // SAFETY: forwarded C caller contract.
            match unsafe { keyword_by_value(rt, &keywords, keyword) } {
                Ok(found) => found,
                Err(_) => return core::ptr::null(),
            }
        } else if i >= reqlimit {
            break;
        } else {
            None
        };
        // SAFETY: `buf` has room for every parameter (C caller contract).
        unsafe { *buf.add(i) = current.unwrap_or(null_mut()) };
        if let Some(current) = current {
            // SAFETY: the dict or the vectorcall keeps the argument alive for the call.
            unsafe { refcnt::decref(current) };
            nkwargs -= 1;
        } else if i < minpos || (maxpos <= i && i < reqlimit) {
            let keyword = keyword_texts(&info.kwtuple[i - posonly..=i - posonly])
                .pop()
                .unwrap_or_default();
            let _ = rt.raise(
                Exc::TypeError,
                format!(
                    "{name}{parens} missing required argument '{keyword}' (pos {})",
                    i + 1
                ),
            );
            return core::ptr::null();
        }
    }
    if nkwargs > 0 {
        for index in posonly..copied {
            let keyword = info.kwtuple[index - posonly];
            // SAFETY: forwarded C caller contract.
            match unsafe { keyword_by_value(rt, &keywords, keyword) } {
                Err(_) => return core::ptr::null(),
                Ok(Some(found)) => {
                    // SAFETY: our reference.
                    unsafe { refcnt::decref(found) };
                    let keyword = keyword_texts(&[keyword]).pop().unwrap_or_default();
                    let _ = rt.raise(
                        Exc::TypeError,
                        format!(
                            "argument for {name}{parens} given by name ('{keyword}') and position ({})",
                            index + 1
                        ),
                    );
                    return core::ptr::null();
                }
                Ok(None) => {}
            }
        }
        // SAFETY: forwarded C caller contract.
        unsafe { error_unexpected_keyword_arg(rt, &keywords, &info.kwtuple, info.fname) };
        return core::ptr::null();
    }
    buf
}

/// `_PyArg_CheckPositional`: 1 when `min <= nargs <= max`, else 0 with a `TypeError`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_CheckPositional(
    name: *const c_char,
    nargs: Py_ssize_t,
    min: Py_ssize_t,
    max: Py_ssize_t,
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { check_positional(rt, name, nargs, min, max) }
}

/// The body of [`_PyArg_CheckPositional`] for callers that already hold the runtime.
///
/// # Safety
/// `name` is null or a valid C string.
unsafe fn check_positional(
    rt: &mut Rt,
    name: *const c_char,
    nargs: Py_ssize_t,
    min: Py_ssize_t,
    max: Py_ssize_t,
) -> c_int {
    // SAFETY: `name` is null or a valid C string (caller contract).
    let name = (!name.is_null()).then(|| text_of(trunc(unsafe { c_bytes(name) }, 200)));
    let report = |rt: &mut Rt, bound: &str, count: Py_ssize_t| {
        let plural = if count == 1 { "" } else { "s" };
        let message = match &name {
            Some(name) => format!("{name} expected {bound}{count} argument{plural}, got {nargs}"),
            None => format!(
                "unpacked tuple should have {bound}{count} element{plural}, but has {nargs}"
            ),
        };
        let _ = rt.raise(Exc::TypeError, message);
    };
    if nargs < min {
        report(rt, if min == max { "" } else { "at least " }, min);
        return 0;
    }
    if nargs == 0 {
        return 1;
    }
    if nargs > max {
        report(rt, if min == max { "" } else { "at most " }, max);
        return 0;
    }
    1
}

/// `PyArg_UnpackTuple`: stores the items of `args` into the `max` `PyObject **` that follow
/// (borrowed); 1 on success, 0 with an exception.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_UnpackTuple(
    args: *mut PyObject,
    name: *const c_char,
    min: Py_ssize_t,
    max: Py_ssize_t,
    mut va: ...
) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (C caller contract).
    if args.is_null() || !unsafe { has_c_flag(args, Py_TPFLAGS_TUPLE_SUBCLASS) } {
        let _ = rt.raise(
            Exc::SystemError,
            "PyArg_UnpackTuple() argument list is not a tuple",
        );
        return 0;
    }
    // SAFETY: a tuple object.
    let items = unsafe { tuple_items(args) };
    // SAFETY: forwarded C caller contract.
    if unsafe { check_positional(rt, name, items.len() as Py_ssize_t, min, max) } == 0 {
        return 0;
    }
    for &item in items {
        // SAFETY: one `PyObject **` per item (C caller contract).
        unsafe { *va.next_arg::<*mut *mut PyObject>() = item };
    }
    1
}

/// `_PyArg_NoKeywords`: 1 for NULL or an empty dict, else 0 with a `TypeError`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_NoKeywords(
    funcname: *const c_char,
    kwargs: *mut PyObject,
) -> c_int {
    if kwargs.is_null() {
        return 1;
    }
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (C caller contract).
    let Ok(value) = (unsafe { mirror::value(rt, kwargs) }) else {
        return 0;
    };
    if !rt.is_exact(value, BuiltinType::Dict) {
        bad_internal_call(rt, 2949);
        return 0;
    }
    if Gc::<dict::Dict>::downcast(value).is_some_and(|mapping| dict::len(mapping) == 0) {
        return 1;
    }
    // SAFETY: a valid C string (C caller contract).
    let name = text_of(trunc(unsafe { c_bytes(funcname) }, 200));
    let _ = rt.raise(
        Exc::TypeError,
        format!("{name}() takes no keyword arguments"),
    );
    0
}

/// `_PyArg_NoPositional`: 1 for NULL or an empty tuple, else 0 with a `TypeError`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_NoPositional(
    funcname: *const c_char,
    args: *mut PyObject,
) -> c_int {
    if args.is_null() {
        return 1;
    }
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (C caller contract).
    let Ok(value) = (unsafe { mirror::value(rt, args) }) else {
        return 0;
    };
    if !rt.is_exact(value, BuiltinType::Tuple) {
        bad_internal_call(rt, 2967);
        return 0;
    }
    if Gc::<tuple::Tuple>::downcast(value).is_some_and(|items| tuple::len(items) == 0) {
        return 1;
    }
    // SAFETY: a valid C string (C caller contract).
    let name = text_of(trunc(unsafe { c_bytes(funcname) }, 200));
    let _ = rt.raise(
        Exc::TypeError,
        format!("{name}() takes no positional arguments"),
    );
    0
}

/// `_PyArg_BadArgument`: raises `TypeError("<fname>() <displayname> must be <expected>, not <type>")`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyArg_BadArgument(
    fname: *const c_char,
    displayname: *const c_char,
    expected: *const c_char,
    arg: *mut PyObject,
) {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid C strings and object (C caller contract).
    let (fname, displayname, expected, ty) = unsafe {
        (
            text_of(trunc(c_bytes(fname), 200)),
            text_of(trunc(c_bytes(displayname), 200)),
            text_of(trunc(c_bytes(expected), 50)),
            text_of(trunc(type_name_bytes(arg), 50)),
        )
    };
    let _ = rt.raise(
        Exc::TypeError,
        format!("{fname}() {displayname} must be {expected}, not {ty}"),
    );
}

/// `PyArg_ValidateKeywordArguments`: 1 when every key of the dict `kwargs` is a str.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyArg_ValidateKeywordArguments(kwargs: *mut PyObject) -> c_int {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (C caller contract).
    if kwargs.is_null() || !unsafe { has_c_flag(kwargs, Py_TPFLAGS_DICT_SUBCLASS) } {
        bad_internal_call(rt, 1642);
        return 0;
    }
    // SAFETY: a dict object.
    let Ok(mapping) = (unsafe { dict_of(rt, kwargs) }) else {
        return 0;
    };
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(mapping, &mut cursor) {
        if Gc::<string::Str>::downcast(key).is_none() {
            let _ = rt.raise(Exc::TypeError, "keywords must be strings");
            return 0;
        }
    }
    1
}

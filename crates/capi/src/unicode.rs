//! `unicodeobject.h`: `str` creation, access and operations, the `PyUnicodeWriter` APIs and the
//! character predicates, over x2's canonical fixed-width string storage.
//!
//! A `str` crosses as a mirror of kind `Str` pointing at stable, NUL-terminated units
//! (materialized once for out-of-line units: append-buffer prefixes and shared slices). `PyUnicode_New` allocates the x2 string
//! at once, so C fills it in place before publishing it. The UTF-8 form of a non-ASCII
//! string is cached in the mirror and freed with it. This module also holds the small
//! helpers the other text and buffer files share.

use core::ffi::{CStr, c_char, c_int, c_uint, c_void};
use core::ptr::{self, null_mut};
use core::slice;

use abi::Value;
use objects::string::{self, Str};
use objects::{
    BuiltinType, Exc, Gc, PyResult, Raised, RichOp, Rt, Type, attribute, bytes, call, compare, int,
    intern, number, repr,
};

use crate::ffi::{Py_hash_t, Py_ssize_t, PyObject};
use crate::mirror::{self, KindOps, MirrorKind, ret, ret_int, ret_ssize};
use crate::refcnt;

/// C `Py_UCS4`.
#[expect(non_camel_case_types, reason = "the CPython C API name")]
pub(crate) type Py_UCS4 = u32;

/// The highest code point.
const MAX_UNICODE: u32 = 0x10_FFFF;

/// The private part of a `str` mirror (`PyUnicodeObject` of the patched header, 64 bytes).
#[repr(C)]
struct UnicodeMirror {
    ob_base: PyObject,
    length: Py_ssize_t,
    hash: Py_hash_t,
    state: u32,
    /// [`FRESH`] while C created the string (`PyUnicode_New`, `PyUnicode_Resize`); the C
    /// header has only alignment padding here.
    fresh: u32,
    utf8_length: Py_ssize_t,
    utf8: *mut c_char,
    data: *mut c_void,
}

/// `KindOps::bind`: the x2 object of a C-primary `str` block (an extension's own `tp_alloc`
/// for a `str` subclass): an instance of the block's type holding the `length` code units of
/// the block's `kind` at its `data` pointer (empty when `data` is NULL), built directly (no
/// `__new__` runs); the mirror's fields are then refilled from it.
unsafe fn str_bind(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    let m = op.cast::<UnicodeMirror>();
    // SAFETY: a C-primary str block of at least `PyUnicodeObject` (KindOps contract).
    let (length, state, data, ob_type) =
        unsafe { ((*m).length, (*m).state, (*m).data, (*op).ob_type) };
    // SAFETY: the type of a live object.
    let Some(ty) = (unsafe { mirror::type_of_c(ob_type) }) else {
        return Err(rt.raise(
            Exc::SystemError,
            "a C str subclass instance cannot cross into Python before its type is ready",
        ));
    };
    let length = if data.is_null() {
        0
    } else {
        usize::try_from(length).unwrap_or(0)
    };
    let width = ((state >> 2) & 7) as usize;
    let points: Vec<u32> = (0..length)
        .map(|index| {
            // SAFETY: `data` holds `length` units of `width` bytes (the block's own fields).
            unsafe {
                match width {
                    2 => u32::from(data.cast::<u16>().add(index).read()),
                    4 => data.cast::<u32>().add(index).read(),
                    _ => u32::from(data.cast::<u8>().add(index).read()),
                }
            }
        })
        .collect();
    if let Some(&bad) = points.iter().find(|&&cp| cp > MAX_UNICODE) {
        return Err(rt.raise(
            Exc::SystemError,
            format!("invalid character U+{bad:x} in a C str object"),
        ));
    }
    let maximum = points.iter().copied().max().unwrap_or(0);
    let fresh = string::new_zeroed_with_type(rt, ty, length, maximum)?;
    for (index, &cp) in points.iter().enumerate() {
        // SAFETY: `fresh` is unpublished, sized for `maximum`, `index < length`.
        unsafe { write_unit(fresh, index, cp) };
    }
    let value = fresh.value(rt);
    // SAFETY: the block is at least a `UnicodeMirror`; refills its fields for `value`.
    unsafe { str_init(rt, op, value) }?;
    Ok(value)
}

static STR_OPS: KindOps = KindOps {
    size: |_, _| size_of::<UnicodeMirror>(),
    init: str_init,
    bind: Some(str_bind),
    refresh: Some(str_refresh),
    clear: Some(str_clear),
    live_size: None,
    set_live_size: None,
};

/// `tp_alloc(subtype, 0)` of a C subtype of `str`: an empty x2 instance of `ty`, built
/// directly as CPython's `PyType_GenericAlloc` does (no `__new__` runs).
pub(crate) fn alloc_subtype(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    Ok(string::new_zeroed_with_type(rt, ty, 0, 0)?.value(rt))
}

/// Registers the `str` mirror kind.
pub(crate) fn init() {
    // SAFETY: called by `crate::init` after the state exists.
    unsafe { mirror::register_kind(MirrorKind::Str, &STR_OPS) };
}

/// Fills the fields of a fresh `str` mirror.
unsafe fn str_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let Some(text) = Gc::<Str>::downcast(value) else {
        crate::fatal("a non-str value got a str mirror");
    };
    let m = op.cast::<UnicodeMirror>();
    let width = string::unit_width(text) as u32;
    let ascii = u32::from(string::is_ascii(text));
    let data = string::data_ptr(rt, text)?;
    // SAFETY: a fresh mirror of at least the size of `UnicodeMirror` (KindOps contract).
    unsafe {
        (*m).length = string::len(text) as Py_ssize_t;
        (*m).hash = string::cached_hash(text).map_or(-1, |hash| hash as Py_hash_t);
        // CPython's bit fields: interned:2, kind:3, compact:1, ascii:1.
        (*m).state = (width << 2) | (1 << 5) | (ascii << 6);
        (*m).fresh = 0;
        (*m).utf8_length = 0;
        (*m).utf8 = null_mut();
        (*m).data = data.cast();
    }
    Ok(())
}

/// The `fresh` marker of strings C created for filling in place.
const FRESH: u32 = 1;

/// Marks the mirror `op` (null or a new reference to a str C just created) as fresh.
unsafe fn mark_fresh(op: *mut PyObject) {
    if op.is_null() {
        return;
    }
    // SAFETY: a valid object (caller contract).
    if let Some(m) = unsafe { str_mirror(op) } {
        // SAFETY: a str mirror.
        unsafe { (*m).fresh = FRESH };
    }
}

/// Re-reads the cached hash of a `str` mirror.
unsafe fn str_refresh(_rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: a bound `str` mirror (KindOps contract).
    unsafe {
        let m = op.cast::<UnicodeMirror>();
        if (*m).hash != -1 {
            return;
        }
        if let Some(text) = Gc::<Str>::downcast((*mirror::head(op)).value) {
            (*m).hash = string::cached_hash(text).map_or(-1, |hash| hash as Py_hash_t);
        }
    }
}

/// Frees the UTF-8 cache of a `str` mirror.
unsafe fn str_clear(_rt: &mut Rt, op: *mut PyObject) {
    let m = op.cast::<UnicodeMirror>();
    // SAFETY: a `str` mirror being released (KindOps contract).
    unsafe {
        let utf8 = (*m).utf8;
        if !utf8.is_null() && utf8.cast::<c_void>() != (*m).data {
            libc::free(utf8.cast());
        }
        (*m).utf8 = null_mut();
        (*m).utf8_length = 0;
    }
}

// --- Helpers shared by the text and buffer files --------------------------------------------

/// `PyErr_BadArgument`: `TypeError("bad argument type for built-in operation")`.
pub(crate) fn bad_argument(rt: &mut Rt) -> Raised {
    rt.raise(Exc::TypeError, "bad argument type for built-in operation")
}

/// `PyErr_BadInternalCall` as raised at `file:line` of CPython 3.15.2.
pub(crate) fn bad_internal(rt: &mut Rt, file: &str, line: u32) -> Raised {
    rt.raise(
        Exc::SystemError,
        format!("{file}:{line}: bad argument to internal function"),
    )
}

/// The bytes of a NUL-terminated C string.
///
/// # Safety
/// `text` is a valid NUL-terminated string that outlives the result.
pub(crate) const unsafe fn c_bytes<'a>(text: *const c_char) -> &'a [u8] {
    // SAFETY: caller contract.
    unsafe { CStr::from_ptr(text) }.to_bytes()
}

/// `size` bytes at `data` (`size` may be 0 with a null `data`).
///
/// # Safety
/// `data` is valid for `size` bytes when `size > 0`.
pub(crate) const unsafe fn raw_bytes<'a>(data: *const c_char, size: usize) -> &'a [u8] {
    if size == 0 || data.is_null() {
        return &[];
    }
    // SAFETY: caller contract.
    unsafe { slice::from_raw_parts(data.cast::<u8>(), size) }
}

/// A codec or error-handler name given as a C string, or `Value::MISSING` for NULL.
///
/// # Safety
/// `name` is null or a valid NUL-terminated string.
pub(crate) unsafe fn name_value(rt: &mut Rt, name: *const c_char) -> PyResult<Value> {
    if name.is_null() {
        return Ok(Value::MISSING);
    }
    // SAFETY: caller contract.
    let text = unsafe { c_bytes(name) };
    decode_utf8(rt, text)
}

/// A `str` from strict UTF-8 with CPython's decode errors.
pub(crate) fn decode_utf8(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    if let Ok(text) = core::str::from_utf8(data) {
        string::from_str(rt, text)
    } else {
        let encoding = intern::intern_static(rt, "utf-8")?;
        bytes::decode(rt, data, encoding, Value::MISSING)
    }
}

/// Calls `ty.name(receiver, *args)` through the builtin type, bypassing subclass overrides
/// as CPython's C functions do.
pub(crate) fn builtin_method(
    rt: &mut Rt,
    ty: BuiltinType,
    receiver: Value,
    name: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    let owner = rt.ty(ty).value(rt);
    let function = attribute::getattr(rt, owner, key)?;
    let mut all = Vec::with_capacity(args.len() + 1);
    all.push(receiver);
    all.extend_from_slice(args);
    call::call(rt, function, &all, Value::NONE)
}

/// Calls `receiver.name(*args)` with normal attribute lookup.
pub(crate) fn method(
    rt: &mut Rt,
    receiver: Value,
    name: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    let function = attribute::getattr(rt, receiver, key)?;
    call::call(rt, function, args, Value::NONE)
}

/// An int value of a C size.
pub(crate) fn size_value(rt: &mut Rt, size: isize) -> PyResult<Value> {
    int::from_i64(rt, size as i64)
}

/// The value of a C int result of a Python call.
pub(crate) fn ssize_of(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|value| isize::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}

/// The `str` behind `op`, raising `PyErr_BadArgument` for anything else.
///
/// # Safety
/// After `crate::init`; `op` is null or a valid object.
pub(crate) unsafe fn str_arg(rt: &mut Rt, op: *mut PyObject) -> PyResult<Gc<Str>> {
    // SAFETY: caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    Gc::<Str>::downcast(value).ok_or_else(|| bad_argument(rt))
}

/// The `str` behind `op`, raising `TypeError("must be str, not T")` (CPython's
/// `ensure_unicode`) for anything else.
///
/// # Safety
/// As for [`str_arg`].
pub(crate) unsafe fn ensure_str(rt: &mut Rt, op: *mut PyObject) -> PyResult<Gc<Str>> {
    // SAFETY: caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    match Gc::<Str>::downcast(value) {
        Some(text) => Ok(text),
        None => Err(rt.raise(
            Exc::TypeError,
            format!("must be str, not {}", rt.type_name(value)),
        )),
    }
}

/// The largest code point the storage of `text` admits (`PyUnicode_MAX_CHAR_VALUE`).
pub(crate) fn max_char(text: Gc<Str>) -> u32 {
    if string::is_ascii(text) {
        return 0x7f;
    }
    match string::unit_width(text) {
        1 => 0xff,
        2 => 0xffff,
        _ => MAX_UNICODE,
    }
}

/// The name CPython's error messages give the storage of `text`.
fn kind_name(text: Gc<Str>) -> &'static str {
    if string::is_ascii(text) {
        return "ascii";
    }
    match string::unit_width(text) {
        1 => "latin1",
        2 => "UCS2",
        _ => "UCS4",
    }
}

/// Reads code unit `index` of `text`.
fn read_unit(text: Gc<Str>, index: usize) -> u32 {
    string::code_point_at(text, index)
}

/// Writes code point `cp` at `index` of the (fresh, writable) `text`.
///
/// # Safety
/// `index < len(text)`, `cp` fits the width of `text`, and no other view of the payload is
/// in use.
unsafe fn write_unit(text: Gc<Str>, index: usize, cp: u32) {
    let data = string::fresh_data_ptr(text);
    // SAFETY: caller contract; the payload is aligned for its width.
    unsafe {
        match string::unit_width(text) {
            1 => data.add(index).write(cp as u8),
            2 => data.cast::<u16>().add(index).write(cp as u16),
            _ => data.cast::<u32>().add(index).write(cp),
        }
    }
}

/// A fresh exact `str` holding `points` (all ≤ U+10FFFF); empty for no points.
pub(crate) fn from_points(rt: &mut Rt, points: &[u32]) -> PyResult<Value> {
    string::from_code_points(rt, points)
}

/// The `str` mirror fields of `op`, when `op` is a headed `str` mirror.
unsafe fn str_mirror(op: *mut PyObject) -> Option<*mut UnicodeMirror> {
    // SAFETY: valid object (caller contract).
    unsafe {
        (mirror::has_head(op) && (*mirror::head(op)).kind == MirrorKind::Str)
            .then(|| op.cast::<UnicodeMirror>())
    }
}

/// CPython's `unicode_modifiable`: one C reference, no cached hash, not interned, exact;
/// x2 also requires a string C created (ADR 0070: Python references are invisible to C
/// reference counts, so strings that came from Python are never modifiable).
fn modifiable(rt: &mut Rt, op: *mut PyObject, text: Gc<Str>) -> PyResult<()> {
    // SAFETY: `op` is a valid object.
    let count = unsafe { refcnt::count(op) };
    // SAFETY: as above.
    let fresh = unsafe { str_mirror(op) }.is_some_and(|m| {
        // SAFETY: a str mirror.
        unsafe { (*m).fresh == FRESH }
    });
    if count != 1
        || !fresh
        || string::cached_hash(text).is_some()
        || string::is_interned(text)
        || !rt.is_exact(text.value(rt), BuiltinType::Str)
    {
        return Err(rt.raise(Exc::SystemError, "Cannot modify a string currently used"));
    }
    Ok(())
}

/// The UTF-8 form of `text` behind `op`: the payload for ASCII strings, else the mirror's
/// cache (created on first use).
unsafe fn utf8_of(
    rt: &mut Rt,
    op: *mut PyObject,
    text: Gc<Str>,
) -> PyResult<(*const c_char, usize)> {
    if string::is_ascii(text) {
        return Ok((
            string::data_ptr(rt, text)?.cast_const().cast(),
            string::len(text),
        ));
    }
    // SAFETY: valid object (caller contract).
    let Some(m) = (unsafe { str_mirror(op) }) else {
        return Err(rt.raise(
            Exc::SystemError,
            "PyUnicode_AsUTF8 called on a str without a C mirror",
        ));
    };
    // SAFETY: a `str` mirror.
    unsafe {
        if !(*m).utf8.is_null() {
            return Ok(((*m).utf8.cast_const(), (*m).utf8_length as usize));
        }
    }
    let encoding = intern::intern_static(rt, "utf-8")?;
    let encoded = string::encode(rt, text, encoding, Value::MISSING)?;
    // SAFETY: malloc has no preconditions; the result is checked.
    let block = unsafe { libc::malloc(encoded.len() + 1) }.cast::<u8>();
    if block.is_null() {
        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
    }
    // SAFETY: the block holds len + 1 bytes; the mirror outlives the cache it owns.
    unsafe {
        ptr::copy_nonoverlapping(encoded.as_ptr(), block, encoded.len());
        block.add(encoded.len()).write(0);
        (*m).utf8 = block.cast();
        (*m).utf8_length = encoded.len() as Py_ssize_t;
    }
    Ok((block.cast_const().cast(), encoded.len()))
}

// --- Header helpers ------------------------------------------------------------------------

/// `PyUnicode_CHECK_INTERNED` helper: 2 for an immortal interned string, 1 for a mortal one,
/// 0 otherwise.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_UnicodeCheckInterned(op: *mut PyObject) -> c_uint {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is a valid object (C contract).
    match unsafe { mirror::value(rt, op) }
        .ok()
        .and_then(Gc::<Str>::downcast)
    {
        Some(text) if string::is_interned(text) => {
            // SAFETY: valid object.
            if unsafe { refcnt::is_immortal(op) } {
                2
            } else {
                1
            }
        }
        _ => {
            rt.clear_exception();
            0
        }
    }
}

/// `PyUnicode_IS_ASCII` helper: 1 when every character is ASCII.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_UnicodeIsAscii(op: *mut PyObject) -> c_uint {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is a valid object (C contract).
    if let Some(text) = unsafe { mirror::value(rt, op) }
        .ok()
        .and_then(Gc::<Str>::downcast)
    {
        c_uint::from(string::is_ascii(text))
    } else {
        rt.clear_exception();
        0
    }
}

/// `PyUnicode_IS_COMPACT` helper: every x2 string keeps its characters with the object (1).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn _PyX2_UnicodeIsCompact(_op: *mut PyObject) -> c_uint {
    1
}

/// `PyUnstable_Unicode_GET_CACHED_HASH` helper: the cached hash, or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_UnicodeCachedHash(op: *mut PyObject) -> Py_hash_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is a valid object (C contract).
    if let Some(text) = unsafe { mirror::value(rt, op) }
        .ok()
        .and_then(Gc::<Str>::downcast)
    {
        string::cached_hash(text).map_or(-1, |hash| hash as Py_hash_t)
    } else {
        rt.clear_exception();
        -1
    }
}

/// `PyUnicode_KIND`: the code-unit width (1, 2 or 4) of the string's storage; 0 for a non-str.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_KIND(op: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is a valid object (C contract).
    if let Some(text) = unsafe { mirror::value(rt, op) }
        .ok()
        .and_then(Gc::<Str>::downcast)
    {
        string::unit_width(text) as c_int
    } else {
        rt.clear_exception();
        0
    }
}

/// `PyUnicode_DATA`: the address of the string's code units (NUL-terminated, non-moving).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_DATA(op: *mut PyObject) -> *mut c_void {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `op` is a valid object (C contract).
    if let Some(text) = unsafe { mirror::value(rt, op) }
        .ok()
        .and_then(Gc::<Str>::downcast)
    {
        string::data_ptr(rt, text).map_or(null_mut(), |data| data.cast())
    } else {
        rt.clear_exception();
        null_mut()
    }
}

/// `PyUnicode_GetLength`: the number of code points; -1 with `TypeError` for a non-str.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_GetLength(unicode: *mut PyObject) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `unicode` is null or valid (C contract).
    ret_ssize(unsafe { str_arg(rt, unicode) }.map(|text| string::len(text) as isize))
}

// --- Creation ------------------------------------------------------------------------------

/// `PyUnicode_New`: a fresh string of `size` NUL code units for C to fill (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_New(size: Py_ssize_t, maxchar: Py_UCS4) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if size < 0 {
            return Err(rt.raise(Exc::SystemError, "Negative size passed to PyUnicode_New"));
        }
        if maxchar > MAX_UNICODE {
            return Err(rt.raise(
                Exc::SystemError,
                "invalid maximum character passed to PyUnicode_New",
            ));
        }
        if size == 0 {
            return string::from_str(rt, "");
        }
        Ok(string::new_zeroed(rt, size as usize, maxchar)?.value(rt))
    })();
    let fresh = size > 0;
    // SAFETY: after init.
    let op = unsafe { ret(rt, result) };
    if fresh {
        // SAFETY: our new reference to the string just created.
        unsafe { mark_fresh(op) };
    }
    op
}

/// `PyUnicode_FromStringAndSize`: decodes `size` bytes of UTF-8 (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromStringAndSize(
    u: *const c_char,
    size: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if size < 0 {
            return Err(rt.raise(
                Exc::SystemError,
                "Negative size passed to PyUnicode_FromStringAndSize",
            ));
        }
        if u.is_null() {
            if size > 0 {
                return Err(rt.raise(
                    Exc::SystemError,
                    "NULL string with positive size with NULL passed to PyUnicode_FromStringAndSize",
                ));
            }
            return string::from_str(rt, "");
        }
        // SAFETY: `u` holds `size` bytes (C contract).
        decode_utf8(rt, unsafe { raw_bytes(u, size as usize) })
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_FromString`: decodes a NUL-terminated UTF-8 string (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromString(u: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if u.is_null() {
        let _ = rt.raise(
            Exc::SystemError,
            "NULL string passed to PyUnicode_FromString",
        );
        return null_mut();
    }
    // SAFETY: valid C string (C contract).
    let result = decode_utf8(rt, unsafe { c_bytes(u) });
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_FromKindAndData`: a string from `size` units of width `kind` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromKindAndData(
    kind: c_int,
    buffer: *const c_void,
    size: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if size < 0 {
            return Err(rt.raise(Exc::ValueError, "size must be positive"));
        }
        let size = size as usize;
        if size == 0 {
            return string::from_str(rt, "");
        }
        // SAFETY: `buffer` holds `size` units of `kind` (C contract).
        let points: Vec<u32> = unsafe {
            match kind {
                1 => slice::from_raw_parts(buffer.cast::<u8>(), size)
                    .iter()
                    .map(|&unit| u32::from(unit))
                    .collect(),
                2 => slice::from_raw_parts(buffer.cast::<u16>(), size)
                    .iter()
                    .map(|&unit| u32::from(unit))
                    .collect(),
                4 => slice::from_raw_parts(buffer.cast::<u32>(), size).to_vec(),
                _ => return Err(rt.raise(Exc::SystemError, "invalid kind")),
            }
        };
        if points.iter().any(|&cp| cp > MAX_UNICODE) {
            return Err(rt.raise(
                Exc::SystemError,
                "invalid maximum character passed to PyUnicode_New",
            ));
        }
        from_points(rt, &points)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_FromOrdinal`: the one-character string of `ordinal` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromOrdinal(ordinal: c_int) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = if (0..=MAX_UNICODE as c_int).contains(&ordinal) {
        from_points(rt, &[ordinal as u32])
    } else {
        Err(rt.raise(Exc::ValueError, "chr() arg not in range(0x110000)"))
    };
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_FromObject`: `obj` itself for an exact str, an exact copy for a subclass instance.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromObject(obj: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: `obj` is null or valid (C contract).
        let value = unsafe { mirror::value(rt, obj) }?;
        match Gc::<Str>::downcast(value) {
            Some(text) => {
                if rt.is_exact(value, BuiltinType::Str) {
                    Ok(value)
                } else {
                    string::substring(rt, text, 0, string::len(text))
                }
            }
            None => Err(rt.raise(
                Exc::TypeError,
                format!(
                    "Can't convert '{}' object to str implicitly",
                    rt.type_name(value)
                ),
            )),
        }
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_FromWideChar`: a string from `size` `wchar_t` (UCS-4) units; -1 means NUL-terminated.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FromWideChar(
    w: *const libc::wchar_t,
    size: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if w.is_null() {
            if size == 0 {
                return string::from_str(rt, "");
            }
            return Err(bad_internal(rt, "Objects/unicodeobject.c", 1921));
        }
        // SAFETY: valid wide string of `size` units, or NUL-terminated (C contract).
        let units = unsafe { wide_units(w, size) };
        let Some(units) = units else {
            return Err(rt.raise(Exc::SystemError, "Negative size passed to PyUnicode_New"));
        };
        let points = wide_points(rt, units)?;
        from_points(rt, &points)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// The units of a wide string: `size` of them, or up to the NUL for -1; `None` for other
/// negative sizes.
///
/// # Safety
/// `w` is valid for the units read.
pub(crate) const unsafe fn wide_units<'a>(
    w: *const libc::wchar_t,
    size: Py_ssize_t,
) -> Option<&'a [libc::wchar_t]> {
    let length = if size == -1 {
        let mut length = 0;
        // SAFETY: NUL-terminated (caller contract).
        while unsafe { *w.add(length) } != 0 {
            length += 1;
        }
        length
    } else if size < 0 {
        return None;
    } else {
        size as usize
    };
    // SAFETY: caller contract.
    Some(unsafe { slice::from_raw_parts(w, length) })
}

/// Code points of wide units, rejecting values above U+10FFFF as CPython does.
pub(crate) fn wide_points(rt: &mut Rt, units: &[libc::wchar_t]) -> PyResult<Vec<u32>> {
    let mut points = Vec::with_capacity(units.len());
    for &unit in units {
        let cp = unit as u32;
        if cp > MAX_UNICODE {
            return Err(rt.raise(
                Exc::ValueError,
                format!("character U+{cp:x} is not in range [U+0000; U+10ffff]"),
            ));
        }
        points.push(cp);
    }
    Ok(points)
}

/// `PyUnicode_InternImmortal` (deprecated, kept in the stable ABI): `PyUnicode_InternInPlace`
/// (interned strings are immortal already).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_InternImmortal(p: *mut *mut PyObject) {
    // SAFETY: forwards the C contract.
    unsafe { PyUnicode_InternInPlace(p) }
}

/// `PyUnicode_GetSize` (removed, kept in the stable ABI): -1 with
/// `RuntimeError("PyUnicode_GetSize has been removed.")`, as CPython.
#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_GetSize(_unicode: *mut PyObject) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let _raised = rt.raise(Exc::RuntimeError, "PyUnicode_GetSize has been removed.");
    -1
}

/// `PyUnicode_InternInPlace`: replaces `*p` by the canonical interned (immortal) string.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_InternInPlace(p: *mut *mut PyObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `p` points at a valid reference (C contract).
    let op = unsafe { *p };
    if op.is_null() {
        return;
    }
    // SAFETY: valid object.
    let Ok(value) = (unsafe { mirror::value(rt, op) }) else {
        rt.clear_exception();
        return;
    };
    if !rt.is_exact(value, BuiltinType::Str) {
        return;
    }
    let text = Gc::<Str>::downcast(value).expect("exact str");
    let Ok(canonical) = intern::intern(rt, text) else {
        rt.clear_exception();
        return;
    };
    // SAFETY: after init.
    let interned = unsafe { mirror::new_ref(rt, canonical) };
    if interned.is_null() {
        rt.clear_exception();
        return;
    }
    // SAFETY: valid objects; `*p` is the caller's reference, replaced by ours.
    unsafe {
        refcnt::make_immortal(interned);
        if interned == op {
            return;
        }
        *p = interned;
        refcnt::decref(op);
    }
}

/// `PyUnicode_InternFromString`: the interned string of a UTF-8 C string (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_InternFromString(u: *const c_char) -> *mut PyObject {
    // SAFETY: forwards the C contract.
    let mut op = unsafe { PyUnicode_FromString(u) };
    if !op.is_null() {
        // SAFETY: `op` is our new reference.
        unsafe { PyUnicode_InternInPlace(&raw mut op) };
    }
    op
}

/// The C `_Py_Identifier` (`cpython/object.h`).
#[repr(C)]
pub struct _Py_Identifier {
    /// The UTF-8 spelling.
    pub string: *const c_char,
    /// CPython's slot index; x2 stores the interned string's address here.
    pub index: Py_ssize_t,
    /// CPython's mutex byte.
    pub mutex: u8,
}

/// `_PyUnicode_FromId`: the interned (immortal) string of an identifier (borrowed reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyUnicode_FromId(id: *mut _Py_Identifier) -> *mut PyObject {
    // SAFETY: `id` is a valid identifier (C contract).
    let index = unsafe { (*id).index };
    if index > 0 {
        return index as *mut PyObject;
    }
    // SAFETY: valid identifier string (C contract).
    let op = unsafe { PyUnicode_InternFromString((*id).string) };
    if !op.is_null() {
        // SAFETY: the interned string is immortal, so the address stays valid.
        unsafe { (*id).index = op as Py_ssize_t };
    }
    op
}

/// `PyUnicode_Resize`: replaces `*p_unicode` by a string of `length` code points (truncated or
/// padded with NUL), 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Resize(
    p_unicode: *mut *mut PyObject,
    length: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if p_unicode.is_null() || length < 0 {
            return Err(bad_internal(rt, "Objects/unicodeobject.c", 1820));
        }
        // SAFETY: valid pointer (C contract).
        let op = unsafe { *p_unicode };
        if op.is_null() {
            return Err(bad_internal(rt, "Objects/unicodeobject.c", 1820));
        }
        // SAFETY: valid object.
        let value = unsafe { mirror::value(rt, op) }?;
        let Some(text) = Gc::<Str>::downcast(value) else {
            return Err(bad_internal(rt, "Objects/unicodeobject.c", 1820));
        };
        let old = string::len(text);
        let length = length as usize;
        if length == old {
            return Ok(());
        }
        let resized = if length == 0 {
            string::from_str(rt, "")?
        } else {
            let fresh = string::new_zeroed(rt, length, max_char(text))?;
            for index in 0..old.min(length) {
                // SAFETY: the fresh string is unpublished and as wide as `text`.
                unsafe { write_unit(fresh, index, read_unit(text, index)) };
            }
            fresh.value(rt)
        };
        // SAFETY: after init.
        let new = unsafe { mirror::try_new_ref(rt, resized) }?;
        // SAFETY: `*p_unicode` is the caller's reference, replaced by ours.
        unsafe {
            if length > 0 {
                mark_fresh(new);
            }
            *p_unicode = new;
            refcnt::decref(op);
        }
        Ok(())
    })();
    ret_int(result)
}

// --- Access -------------------------------------------------------------------------------

/// `PyUnicode_AsUTF8AndSize`: the cached UTF-8 form (valid while the string lives).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsUTF8AndSize(
    unicode: *mut PyObject,
    size: *mut Py_ssize_t,
) -> *const c_char {
    // Fast path for bound `str` mirrors that are ASCII or already carry cached UTF-8.
    if !unicode.is_null()
        // SAFETY: valid object (C contract).
        && unsafe { mirror::has_head(unicode) }
    {
        // SAFETY: headed object.
        let head = unsafe { mirror::head(unicode) };
        // SAFETY: head is valid.
        let (tag, kind, flags) = unsafe { ((*head).tag, (*head).kind, (*head).flags) };
        if tag == mirror::HEAD_TAG_OBJECT
            && kind == MirrorKind::Str
            && flags & mirror::MirrorFlags::BOUND != 0
        {
            let m = unicode.cast::<UnicodeMirror>();
            // SAFETY: a live `UnicodeMirror` whose ASCII `data` or cached `utf8` is NUL-terminated.
            let (data, length) = unsafe {
                if (*m).state & (1 << 6) != 0 && !(*m).data.is_null() {
                    ((*m).data.cast_const().cast::<c_char>(), (*m).length)
                } else if !(*m).utf8.is_null() {
                    ((*m).utf8.cast_const(), (*m).utf8_length)
                } else {
                    (ptr::null(), 0)
                }
            };
            if !data.is_null() {
                if !size.is_null() {
                    // SAFETY: valid out-pointer (C contract).
                    unsafe { *size = length };
                }
                return data;
            }
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `unicode` is null or valid (C contract).
    let result = unsafe { str_arg(rt, unicode) }.and_then(|text| {
        // SAFETY: valid object.
        unsafe { utf8_of(rt, unicode, text) }
    });
    if let Ok((data, length)) = result {
        if !size.is_null() {
            // SAFETY: valid out-pointer (C contract).
            unsafe { *size = length as Py_ssize_t };
        }
        data
    } else {
        if !size.is_null() {
            // SAFETY: valid out-pointer (C contract).
            unsafe { *size = -1 };
        }
        ptr::null()
    }
}

/// `PyUnicode_AsUTF8`: the cached NUL-terminated UTF-8 form.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsUTF8(unicode: *mut PyObject) -> *const c_char {
    // SAFETY: forwards the C contract.
    unsafe { PyUnicode_AsUTF8AndSize(unicode, null_mut()) }
}

/// Copies the code points of `text` into `target` (and a NUL when `copy_null`).
///
/// # Safety
/// `target` holds at least `len + copy_null` units.
unsafe fn copy_ucs4(text: Gc<Str>, target: *mut Py_UCS4, copy_null: bool) {
    let length = string::len(text);
    for (index, cp) in string::code_points(text).enumerate() {
        // SAFETY: caller contract.
        unsafe { target.add(index).write(cp) };
    }
    if copy_null {
        // SAFETY: caller contract.
        unsafe { target.add(length).write(0) };
    }
}

/// `PyUnicode_AsUCS4`: copies the code points into `target`; NULL when it is too small.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsUCS4(
    unicode: *mut PyObject,
    target: *mut Py_UCS4,
    targetsize: Py_ssize_t,
    copy_null: c_int,
) -> *mut Py_UCS4 {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if target.is_null() || targetsize < 0 {
        let _ = bad_internal(rt, "Objects/unicodeobject.c", 2558);
        return null_mut();
    }
    // SAFETY: `unicode` is null or valid (C contract).
    let Ok(text) = (unsafe { str_arg(rt, unicode) }) else {
        return null_mut();
    };
    let needed = string::len(text) + usize::from(copy_null != 0);
    if (targetsize as usize) < needed {
        let _ = rt.raise(Exc::SystemError, "string is longer than the buffer");
        if copy_null != 0 && targetsize > 0 {
            // SAFETY: at least one unit (checked).
            unsafe { target.write(0) };
        }
        return null_mut();
    }
    // SAFETY: `target` holds `needed` units (checked).
    unsafe { copy_ucs4(text, target, copy_null != 0) };
    target
}

/// `PyUnicode_AsUCS4Copy`: a `PyMem_Malloc`ed NUL-terminated UCS-4 copy.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsUCS4Copy(unicode: *mut PyObject) -> *mut Py_UCS4 {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `unicode` is null or valid (C contract).
    let Ok(text) = (unsafe { str_arg(rt, unicode) }) else {
        return null_mut();
    };
    let units = string::len(text) + 1;
    // SAFETY: PyMem_Malloc is the system allocator (contract §11); the result is checked.
    let target = unsafe { libc::malloc(units * size_of::<Py_UCS4>()) }.cast::<Py_UCS4>();
    if target.is_null() {
        let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
        return null_mut();
    }
    // SAFETY: the block holds `units` code points.
    unsafe { copy_ucs4(text, target, true) };
    target
}

/// `PyUnicode_AsWideChar`: copies at most `size` `wchar_t` (NUL included when room); returns
/// the number copied without the NUL, or the needed size with NUL for a NULL buffer.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsWideChar(
    unicode: *mut PyObject,
    w: *mut libc::wchar_t,
    size: Py_ssize_t,
) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if unicode.is_null() {
        let _ = bad_internal(rt, "Objects/unicodeobject.c", 3305);
        return -1;
    }
    // SAFETY: valid object (C contract).
    let Ok(text) = (unsafe { str_arg(rt, unicode) }) else {
        return -1;
    };
    let length = string::len(text) as Py_ssize_t;
    if w.is_null() {
        return length + 1;
    }
    let (count, result) = if size > length {
        (length + 1, length)
    } else {
        (size, size)
    };
    for index in 0..count.max(0) as usize {
        let cp = if index < length as usize {
            read_unit(text, index)
        } else {
            0
        };
        // SAFETY: `w` holds `size` units (C contract) and `count <= size`.
        unsafe { w.add(index).write(cp as libc::wchar_t) };
    }
    result
}

/// `PyUnicode_AsWideCharString`: a `PyMem_Malloc`ed NUL-terminated `wchar_t` copy.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsWideCharString(
    unicode: *mut PyObject,
    size: *mut Py_ssize_t,
) -> *mut libc::wchar_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if unicode.is_null() {
        let _ = bad_internal(rt, "Objects/unicodeobject.c", 3347);
        return null_mut();
    }
    // SAFETY: valid object (C contract).
    let Ok(text) = (unsafe { str_arg(rt, unicode) }) else {
        return null_mut();
    };
    let length = string::len(text);
    if size.is_null() && string::code_points(text).any(|cp| cp == 0) {
        let _ = rt.raise(Exc::ValueError, "embedded null character");
        return null_mut();
    }
    // SAFETY: system allocator (contract §11); checked below.
    let target =
        unsafe { libc::malloc((length + 1) * size_of::<libc::wchar_t>()) }.cast::<libc::wchar_t>();
    if target.is_null() {
        let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
        return null_mut();
    }
    for (index, cp) in string::code_points(text).enumerate() {
        // SAFETY: the block holds length + 1 units.
        unsafe { target.add(index).write(cp as libc::wchar_t) };
    }
    // SAFETY: as above.
    unsafe { target.add(length).write(0) };
    if !size.is_null() {
        // SAFETY: valid out-pointer (C contract).
        unsafe { *size = length as Py_ssize_t };
    }
    target
}

/// `PyUnicode_ReadChar`: the code point at `index`, or `(Py_UCS4)-1` with an exception.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_ReadChar(unicode: *mut PyObject, index: Py_ssize_t) -> Py_UCS4 {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `unicode` is null or valid (C contract).
    let Ok(text) = (unsafe { str_arg(rt, unicode) }) else {
        return Py_UCS4::MAX;
    };
    if index < 0 || index as usize >= string::len(text) {
        let _ = rt.raise(Exc::IndexError, "string index out of range");
        return Py_UCS4::MAX;
    }
    read_unit(text, index as usize)
}

/// `PyUnicode_WriteChar`: writes `ch` at `index` of a string only C references; 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_WriteChar(
    unicode: *mut PyObject,
    index: Py_ssize_t,
    ch: Py_UCS4,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: `unicode` is null or valid (C contract).
        let text = unsafe { str_arg(rt, unicode) }?;
        if index < 0 || index as usize >= string::len(text) {
            return Err(rt.raise(Exc::IndexError, "string index out of range"));
        }
        modifiable(rt, unicode, text)?;
        if ch > max_char(text) {
            return Err(rt.raise(Exc::ValueError, "character out of range"));
        }
        // SAFETY: in range, fits the width, and only C holds the string.
        unsafe { write_unit(text, index as usize, ch) };
        Ok(())
    })();
    ret_int(result)
}

/// `PyUnicode_Fill`: writes `fill_char` into `unicode[start:start+length]`; the count written.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Fill(
    unicode: *mut PyObject,
    start: Py_ssize_t,
    length: Py_ssize_t,
    fill_char: Py_UCS4,
) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: `unicode` is null or valid (C contract).
        let text = unsafe { str_arg(rt, unicode) }?;
        modifiable(rt, unicode, text)?;
        if fill_char > max_char(text) {
            return Err(rt.raise(
                Exc::ValueError,
                "fill character is bigger than the string maximum character",
            ));
        }
        if start < 0 {
            return Err(rt.raise(Exc::IndexError, "string index out of range"));
        }
        let total = string::len(text) as isize;
        if start >= total {
            return Ok(0);
        }
        let count = length.min(total - start);
        if count <= 0 {
            return Ok(0);
        }
        for index in start..start + count {
            // SAFETY: in range, fits the width, and only C holds the string.
            unsafe { write_unit(text, index as usize, fill_char) };
        }
        Ok(count)
    })();
    ret_ssize(result)
}

/// `PyUnicode_CopyCharacters`: copies `from[from_start:from_start+how_many]` into `to` at
/// `to_start`; the count copied.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_CopyCharacters(
    to: *mut PyObject,
    to_start: Py_ssize_t,
    from: *mut PyObject,
    from_start: Py_ssize_t,
    how_many: Py_ssize_t,
) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid objects (C contract).
        let (target, source) = unsafe { (str_arg(rt, to)?, str_arg(rt, from)?) };
        let source_length = string::len(source);
        let target_length = string::len(target);
        if from_start < 0 || from_start as usize > source_length {
            return Err(rt.raise(Exc::IndexError, "string index out of range"));
        }
        if to_start < 0 || to_start as usize > target_length {
            return Err(rt.raise(Exc::IndexError, "string index out of range"));
        }
        if how_many < 0 {
            return Err(rt.raise(Exc::SystemError, "how_many cannot be negative"));
        }
        let count = (how_many as usize).min(source_length - from_start as usize);
        if to_start as usize + count > target_length {
            return Err(rt.raise(
                Exc::SystemError,
                format!(
                    "Cannot write {count} characters at {to_start} in a string of {target_length} characters"
                ),
            ));
        }
        if count == 0 {
            return Ok(0);
        }
        modifiable(rt, to, target)?;
        let limit = max_char(target);
        let from_start = from_start as usize;
        if (from_start..from_start + count).any(|index| read_unit(source, index) > limit) {
            return Err(rt.raise(
                Exc::SystemError,
                format!(
                    "Cannot copy {} characters into a string of {} characters",
                    kind_name(source),
                    kind_name(target)
                ),
            ));
        }
        for offset in 0..count {
            let cp = read_unit(source, from_start + offset);
            // SAFETY: in range, fits the width, and only C holds the target.
            unsafe { write_unit(target, to_start as usize + offset, cp) };
        }
        Ok(count as isize)
    })();
    ret_ssize(result)
}

// --- Operations ---------------------------------------------------------------------------

/// `PyUnicode_Concat`: `left + right` for two strings (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Concat(
    left: *mut PyObject,
    right: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid objects (C contract).
        let left_text = unsafe { ensure_str(rt, left) }?;
        // SAFETY: as above.
        let right_value = unsafe { mirror::value(rt, right) }?;
        if Gc::<Str>::downcast(right_value).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "can only concatenate str (not \"{}\") to str",
                    rt.type_name(right_value)
                ),
            ));
        }
        let left_value = left_text.value(rt);
        builtin_method(rt, BuiltinType::Str, left_value, "__add__", &[right_value])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_Append`: replaces `*p_left` by `*p_left + right`; NULL on error.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Append(p_left: *mut *mut PyObject, right: *mut PyObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if p_left.is_null() {
        if !rt.is_pending() {
            let _ = bad_internal(rt, "Objects/unicodeobject.c", 11423);
        }
        return;
    }
    // SAFETY: valid pointer (C contract).
    let left = unsafe { *p_left };
    if left.is_null() {
        return;
    }
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let left_value = unsafe { mirror::value(rt, left) }?;
        let right_value = if right.is_null() {
            None
        } else {
            // SAFETY: as above.
            Some(unsafe { mirror::value(rt, right) }?)
        };
        let both = Gc::<Str>::downcast(left_value).is_some()
            && right_value.is_some_and(|value| Gc::<Str>::downcast(value).is_some());
        if !both {
            if !rt.is_pending() {
                return Err(bad_internal(rt, "Objects/unicodeobject.c", 11423));
            }
            return Err(rt.raised());
        }
        let right_value = right_value.expect("checked above");
        let joined = builtin_method(rt, BuiltinType::Str, left_value, "__add__", &[right_value])?;
        // SAFETY: after init.
        unsafe { mirror::try_new_ref(rt, joined) }
    })();
    // SAFETY: `*p_left` is the caller's reference, replaced by the result or NULL.
    unsafe {
        *p_left = result.unwrap_or(null_mut());
        refcnt::decref(left);
    }
}

/// `PyUnicode_AppendAndDel`: `PyUnicode_Append` then releases `right`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AppendAndDel(p_left: *mut *mut PyObject, right: *mut PyObject) {
    // SAFETY: forwards the C contract.
    unsafe {
        PyUnicode_Append(p_left, right);
        if !right.is_null() {
            refcnt::decref(right);
        }
    }
}

/// An optional separator argument: NULL is `None`, anything else must be a str.
unsafe fn optional_str(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    if op.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: valid object (caller contract).
    Ok(unsafe { ensure_str(rt, op) }?.value(rt))
}

/// Shared body of `PyUnicode_Split`/`PyUnicode_RSplit`.
unsafe fn split(
    rt: &mut Rt,
    s: *mut PyObject,
    sep: *mut PyObject,
    maxsplit: Py_ssize_t,
    name: &'static str,
) -> PyResult<Value> {
    // SAFETY: valid objects (caller contract).
    let text = unsafe { ensure_str(rt, s) }?.value(rt);
    // SAFETY: as above.
    let separator = unsafe { optional_str(rt, sep) }?;
    let count = size_value(rt, maxsplit)?;
    builtin_method(rt, BuiltinType::Str, text, name, &[separator, count])
}

/// `PyUnicode_Split`: `s.split(sep, maxsplit)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Split(
    s: *mut PyObject,
    sep: *mut PyObject,
    maxsplit: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: C contract.
    let result = unsafe { split(rt, s, sep, maxsplit, "split") };
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_RSplit`: `s.rsplit(sep, maxsplit)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_RSplit(
    s: *mut PyObject,
    sep: *mut PyObject,
    maxsplit: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: C contract.
    let result = unsafe { split(rt, s, sep, maxsplit, "rsplit") };
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_Splitlines`: `s.splitlines(keepends)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Splitlines(s: *mut PyObject, keepends: c_int) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let text = unsafe { ensure_str(rt, s) }?.value(rt);
        let keep = Value::from_bool(keepends != 0);
        builtin_method(rt, BuiltinType::Str, text, "splitlines", &[keep])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// Shared body of the two-string methods (`partition`, `rpartition`).
unsafe fn two_str(
    rt: &mut Rt,
    s: *mut PyObject,
    sep: *mut PyObject,
    name: &'static str,
) -> PyResult<Value> {
    // SAFETY: valid objects (caller contract).
    let text = unsafe { ensure_str(rt, s) }?.value(rt);
    // SAFETY: as above.
    let separator = unsafe { ensure_str(rt, sep) }?.value(rt);
    builtin_method(rt, BuiltinType::Str, text, name, &[separator])
}

/// `PyUnicode_Partition`: `s.partition(sep)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Partition(
    s: *mut PyObject,
    sep: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: C contract.
    let result = unsafe { two_str(rt, s, sep, "partition") };
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_RPartition`: `s.rpartition(sep)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_RPartition(
    s: *mut PyObject,
    sep: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: C contract.
    let result = unsafe { two_str(rt, s, sep, "rpartition") };
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_Translate`: `s.translate(table)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Translate(
    s: *mut PyObject,
    table: *mut PyObject,
    _errors: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let text = unsafe { ensure_str(rt, s) }?.value(rt);
        // SAFETY: as above.
        let mapping = unsafe { mirror::value(rt, table) }?;
        builtin_method(rt, BuiltinType::Str, text, "translate", &[mapping])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_Join`: `separator.join(seq)`; NULL separator is a space (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Join(
    separator: *mut PyObject,
    seq: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let items = unsafe { mirror::value(rt, seq) }?;
        let list_type = rt.ty(BuiltinType::List).value(rt);
        let items = match call::call(rt, list_type, &[items], Value::NONE) {
            Ok(items) => items,
            Err(error) => {
                if rt.catch(Exc::TypeError) {
                    return Err(rt.raise(Exc::TypeError, "can only join an iterable"));
                }
                return Err(error);
            }
        };
        let list = Gc::<objects::list::List>::downcast(items).expect("list() result");
        if objects::list::len(list) == 1 {
            let only = objects::list::item_at(list, 0).expect("one item");
            if rt.is_exact(only, BuiltinType::Str) {
                return Ok(only);
            }
        }
        let sep = if separator.is_null() {
            string::from_str(rt, " ")?
        } else {
            // SAFETY: valid object (C contract).
            let sep = unsafe { mirror::value(rt, separator) }?;
            if Gc::<Str>::downcast(sep).is_none() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "separator: expected str instance, {} found",
                        rt.type_name(sep)
                    ),
                ));
            }
            sep
        };
        builtin_method(rt, BuiltinType::Str, sep, "join", &[items])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// Shared body of `PyUnicode_Find`/`Count`/`Tailmatch`: `str.name(substr, start, end)`.
unsafe fn search(
    rt: &mut Rt,
    s: *mut PyObject,
    substr: *mut PyObject,
    start: Py_ssize_t,
    end: Py_ssize_t,
    name: &'static str,
) -> PyResult<Value> {
    // SAFETY: valid objects (caller contract).
    let text = unsafe { ensure_str(rt, s) }?.value(rt);
    // SAFETY: as above.
    let sub = unsafe { ensure_str(rt, substr) }?.value(rt);
    let start = size_value(rt, start)?;
    let end = size_value(rt, end)?;
    builtin_method(rt, BuiltinType::Str, text, name, &[sub, start, end])
}

/// `PyUnicode_Tailmatch`: 1 when `substr` matches the start (`direction == -1`) or the end of
/// `s[start:end]`; -1 on error.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Tailmatch(
    s: *mut PyObject,
    substr: *mut PyObject,
    start: Py_ssize_t,
    end: Py_ssize_t,
    direction: c_int,
) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let name = if direction < 0 {
        "startswith"
    } else {
        "endswith"
    };
    // SAFETY: C contract.
    let result = unsafe { search(rt, s, substr, start, end, name) }
        .and_then(|value| Ok(isize::from(number::truthy(rt, value)?)));
    ret_ssize(result)
}

/// `PyUnicode_Find`: the index of `substr` in `s[start:end]` (forward when `direction > 0`), -1
/// when absent, -2 on error.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Find(
    s: *mut PyObject,
    substr: *mut PyObject,
    start: Py_ssize_t,
    end: Py_ssize_t,
    direction: c_int,
) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let name = if direction > 0 { "find" } else { "rfind" };
    // SAFETY: C contract.
    let result =
        unsafe { search(rt, s, substr, start, end, name) }.and_then(|value| ssize_of(rt, value));
    result.unwrap_or(-2)
}

/// `PyUnicode_FindChar`: the index of `ch` in `s[start:end]`, -1 when absent, -2 on error.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_FindChar(
    s: *mut PyObject,
    ch: Py_UCS4,
    start: Py_ssize_t,
    end: Py_ssize_t,
    direction: c_int,
) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    let Ok(text) = (unsafe { str_arg(rt, s) }) else {
        return -2;
    };
    if start < 0 || end < 0 {
        let _ = rt.raise(Exc::IndexError, "string index out of range");
        return -2;
    }
    let length = string::len(text) as isize;
    let end = end.min(length);
    if start >= end {
        return -1;
    }
    let mut range = start as usize..end as usize;
    let found = if direction > 0 {
        range.find(|&index| read_unit(text, index) == ch)
    } else {
        range.rfind(|&index| read_unit(text, index) == ch)
    };
    found.map_or(-1, |index| index as isize)
}

/// `PyUnicode_Count`: occurrences of `substr` in `s[start:end]`; -1 on error.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Count(
    s: *mut PyObject,
    substr: *mut PyObject,
    start: Py_ssize_t,
    end: Py_ssize_t,
) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: C contract.
    let result =
        unsafe { search(rt, s, substr, start, end, "count") }.and_then(|value| ssize_of(rt, value));
    ret_ssize(result)
}

/// `PyUnicode_Replace`: `s.replace(substr, replstr, maxcount)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Replace(
    s: *mut PyObject,
    substr: *mut PyObject,
    replstr: *mut PyObject,
    maxcount: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let (text, old, new) = unsafe {
            (
                ensure_str(rt, s)?.value(rt),
                ensure_str(rt, substr)?.value(rt),
                ensure_str(rt, replstr)?.value(rt),
            )
        };
        let count = size_value(rt, maxcount)?;
        builtin_method(rt, BuiltinType::Str, text, "replace", &[old, new, count])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// The C three-way value of an ordering.
const fn three_way(ordering: core::cmp::Ordering) -> c_int {
    match ordering {
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Greater => 1,
    }
}

/// `PyUnicode_Compare`: -1, 0 or 1 for two strings; -1 with `TypeError` otherwise.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Compare(left: *mut PyObject, right: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid objects (C contract).
        let (a, b) = unsafe { (mirror::value(rt, left)?, mirror::value(rt, right)?) };
        match (Gc::<Str>::downcast(a), Gc::<Str>::downcast(b)) {
            (Some(a), Some(b)) => Ok(three_way(string::compare(a, b))),
            _ => Err(rt.raise(
                Exc::TypeError,
                format!("Can't compare {} and {}", rt.type_name(a), rt.type_name(b)),
            )),
        }
    })();
    result.unwrap_or(-1)
}

/// `PyUnicode_CompareWithASCIIString`: three-way comparison with a Latin-1 C string.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_CompareWithASCIIString(
    uni: *mut PyObject,
    s: *const c_char,
) -> c_int {
    // Fast path for bound width-1 `str` mirrors: compare bytes directly without `rt()`.
    if !uni.is_null()
        // SAFETY: valid object (C contract).
        && unsafe { mirror::has_head(uni) }
    {
        // SAFETY: headed object.
        let head = unsafe { mirror::head(uni) };
        // SAFETY: head is valid.
        let (tag, kind, flags) = unsafe { ((*head).tag, (*head).kind, (*head).flags) };
        if tag == mirror::HEAD_TAG_OBJECT
            && kind == MirrorKind::Str
            && flags & mirror::MirrorFlags::BOUND != 0
        {
            let m = uni.cast::<UnicodeMirror>();
            // SAFETY: live `UnicodeMirror`; width-1 units are bytes.
            let (state, data, length) = unsafe { ((*m).state, (*m).data, (*m).length) };
            if ((state >> 2) & 7) == 1 && !data.is_null() && length >= 0 {
                // SAFETY: `data` holds `length` narrow units; `s` is NUL-terminated (C contract).
                let units = unsafe { slice::from_raw_parts(data.cast::<u8>(), length as usize) };
                let mut cursor = s.cast::<u8>();
                for &unit in units {
                    // SAFETY: a NUL-terminated C string (C contract), read up to its NUL.
                    let byte = unsafe { cursor.read() };
                    if byte == 0 {
                        return 1;
                    }
                    if unit != byte {
                        return three_way(unit.cmp(&byte));
                    }
                    // SAFETY: `byte` was not NUL, so the next byte is in the string.
                    cursor = unsafe { cursor.add(1) };
                }
                // SAFETY: as above.
                return if unsafe { cursor.read() } == 0 { 0 } else { -1 };
            }
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    let Ok(text) = (unsafe { str_arg(rt, uni) }) else {
        return -1;
    };
    // A width-1 string's units are its code points: compared with the C string's bytes up to
    // its NUL, as CPython walks them (no `strlen`).
    if let Some(units) = string::narrow_units(&text) {
        let mut cursor = s.cast::<u8>();
        for &unit in units {
            // SAFETY: a NUL-terminated C string (C contract), read up to its NUL.
            let byte = unsafe { cursor.read() };
            if byte == 0 {
                return 1;
            }
            if unit != byte {
                return three_way(unit.cmp(&byte));
            }
            // SAFETY: `byte` was not the NUL, so the next byte is in the string.
            cursor = unsafe { cursor.add(1) };
        }
        // SAFETY: as above.
        return if unsafe { cursor.read() } == 0 { 0 } else { -1 };
    }
    // SAFETY: valid C string (C contract).
    let other = unsafe { c_bytes(s) };
    three_way(string::code_points(text).cmp(other.iter().map(|&byte| u32::from(byte))))
}

/// UTF-8 equality of a string with `data`; 0 for a non-str or an unencodable string.
unsafe fn equal_utf8(rt: &mut Rt, unicode: *mut PyObject, data: &[u8]) -> c_int {
    // SAFETY: valid object (caller contract).
    let Some(text) = (unsafe { mirror::value(rt, unicode) })
        .ok()
        .and_then(Gc::<Str>::downcast)
    else {
        rt.clear_exception();
        return 0;
    };
    let Ok(encoding) = intern::intern_static(rt, "utf-8") else {
        rt.clear_exception();
        return 0;
    };
    if let Ok(encoded) = string::encode(rt, text, encoding, Value::MISSING) {
        c_int::from(encoded == data)
    } else {
        rt.clear_exception();
        0
    }
}

/// `PyUnicode_EqualToUTF8`: 1 when the string equals the NUL-terminated UTF-8 `string`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_EqualToUTF8(unicode: *mut PyObject, s: *const c_char) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid C string and object (C contract).
    unsafe { equal_utf8(rt, unicode, c_bytes(s)) }
}

/// `PyUnicode_EqualToUTF8AndSize`: 1 when the string equals `size` bytes of UTF-8.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_EqualToUTF8AndSize(
    unicode: *mut PyObject,
    s: *const c_char,
    size: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if size < 0 {
        return 0;
    }
    // SAFETY: `s` holds `size` bytes (C contract).
    unsafe { equal_utf8(rt, unicode, raw_bytes(s, size as usize)) }
}

/// `PyUnicode_Equal`: 1 when two strings are equal; -1 with `TypeError` for a non-str.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Equal(a: *mut PyObject, b: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid objects (C contract).
        let first = unsafe { mirror::value(rt, a) }?;
        let Some(first_text) = Gc::<Str>::downcast(first) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("first argument must be str, not {}", rt.type_name(first)),
            ));
        };
        // SAFETY: as above.
        let second = unsafe { mirror::value(rt, b) }?;
        let Some(second_text) = Gc::<Str>::downcast(second) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("second argument must be str, not {}", rt.type_name(second)),
            ));
        };
        Ok(c_int::from(string::eq(first_text, second_text)))
    })();
    result.unwrap_or(-1)
}

/// `PyUnicode_RichCompare`: the comparison of two strings, `NotImplemented` otherwise.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_RichCompare(
    left: *mut PyObject,
    right: *mut PyObject,
    op: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid objects (C contract).
        let (a, b) = unsafe { (mirror::value(rt, left)?, mirror::value(rt, right)?) };
        if Gc::<Str>::downcast(a).is_none() || Gc::<Str>::downcast(b).is_none() {
            return Ok(Value::NOT_IMPLEMENTED);
        }
        let op = match op {
            0 => RichOp::Lt,
            1 => RichOp::Le,
            2 => RichOp::Eq,
            3 => RichOp::Ne,
            4 => RichOp::Gt,
            5 => RichOp::Ge,
            _ => return Err(bad_argument(rt)),
        };
        compare::rich_compare(rt, a, b, op)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_Format`: `format % args` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Format(
    format: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let text = unsafe { ensure_str(rt, format) }?.value(rt);
        // SAFETY: as above.
        let values = unsafe { mirror::value(rt, args) }?;
        builtin_method(rt, BuiltinType::Str, text, "__mod__", &[values])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_Contains`: 1 when `substr` occurs in `container`; -1 on error.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Contains(
    container: *mut PyObject,
    element: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let needle = unsafe { mirror::value(rt, element) }?;
        if Gc::<Str>::downcast(needle).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "'in <string>' requires string as left operand, not {}",
                    rt.type_name(needle)
                ),
            ));
        }
        // SAFETY: as above.
        let haystack = unsafe { ensure_str(rt, container) }?.value(rt);
        let found = builtin_method(rt, BuiltinType::Str, haystack, "__contains__", &[needle])?;
        number::truthy(rt, found)
    })();
    mirror::ret_bool(result)
}

/// `PyUnicode_IsIdentifier`: 1 when the string is a valid identifier.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_IsIdentifier(s: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let text = unsafe { str_arg(rt, s) }?.value(rt);
        let answer = builtin_method(rt, BuiltinType::Str, text, "isidentifier", &[])?;
        number::truthy(rt, answer)
    })();
    mirror::ret_bool(result)
}

/// `PyUnicode_Substring`: `s[start:end]` (exact str); `IndexError` for negative bounds.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_Substring(
    s: *mut PyObject,
    start: Py_ssize_t,
    end: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let text = unsafe { str_arg(rt, s) }?;
        if start < 0 || end < 0 {
            return Err(rt.raise(Exc::IndexError, "string index out of range"));
        }
        let length = string::len(text);
        let end = (end as usize).min(length);
        let start = start as usize;
        if start >= end {
            return string::from_str(rt, "");
        }
        string::substring(rt, text, start, end)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyUnicode_GetDefaultEncoding`: always `"utf-8"`.
#[unsafe(no_mangle)]
pub const extern "C" fn PyUnicode_GetDefaultEncoding() -> *const c_char {
    c"utf-8".as_ptr()
}

// --- Character predicates -----------------------------------------------------------------

/// `_Py_ascii_whitespace`: 1 for the ASCII characters `str.split()` treats as white space.
#[unsafe(no_mangle)]
pub static _Py_ascii_whitespace: [u8; 128] = {
    let mut table = [0_u8; 128];
    let mut index = 0x09;
    while index <= 0x0D {
        table[index] = 1;
        index += 1;
    }
    let mut index = 0x1C;
    while index <= 0x20 {
        table[index] = 1;
        index += 1;
    }
    table
};

/// The first code point of a full case mapping (CPython's simple mapping of the extended
/// table).
fn first_mapped(mapping: unicode::CaseMapping, ch: u32) -> u32 {
    mapping.as_slice().first().copied().unwrap_or(ch)
}

/// Clamps a C character into the database range.
const fn database_char(ch: Py_UCS4) -> Option<u32> {
    if ch > MAX_UNICODE { None } else { Some(ch) }
}

macro_rules! predicate {
    ($name:ident, $test:expr, $doc:literal) => {
        #[doc = $doc]
        #[unsafe(no_mangle)]
        pub extern "C" fn $name(ch: Py_UCS4) -> c_int {
            c_int::from(database_char(ch).is_some_and($test))
        }
    };
}

predicate!(
    _PyUnicode_IsLowercase,
    unicode::islower,
    "`_PyUnicode_IsLowercase`: the Lowercase property."
);
predicate!(
    _PyUnicode_IsUppercase,
    unicode::isupper,
    "`_PyUnicode_IsUppercase`: the Uppercase property."
);
predicate!(
    _PyUnicode_IsTitlecase,
    unicode::is_titlecase,
    "`_PyUnicode_IsTitlecase`: category Lt."
);
predicate!(
    _PyUnicode_IsWhitespace,
    unicode::isspace,
    "`_PyUnicode_IsWhitespace`: `str.isspace`."
);
predicate!(
    _PyUnicode_IsLinebreak,
    unicode::is_linebreak,
    "`_PyUnicode_IsLinebreak`: a `splitlines` boundary."
);
predicate!(
    _PyUnicode_IsAlpha,
    unicode::isalpha,
    "`_PyUnicode_IsAlpha`: `str.isalpha`."
);
predicate!(
    _PyUnicode_IsPrintable,
    unicode::isprintable,
    "`_PyUnicode_IsPrintable`: `str.isprintable`."
);
predicate!(
    _PyUnicode_IsDecimalDigit,
    |ch| unicode::decimal(ch).is_some(),
    "`_PyUnicode_IsDecimalDigit`: has a decimal value."
);
predicate!(
    _PyUnicode_IsDigit,
    |ch| unicode::digit(ch).is_some(),
    "`_PyUnicode_IsDigit`: has a digit value."
);
predicate!(
    _PyUnicode_IsNumeric,
    |ch| unicode::numeric(ch).is_some(),
    "`_PyUnicode_IsNumeric`: has a numeric value."
);

/// `_PyUnicode_ToLowercase`: the simple lowercase mapping.
#[unsafe(no_mangle)]
pub extern "C" fn _PyUnicode_ToLowercase(ch: Py_UCS4) -> Py_UCS4 {
    database_char(ch).map_or(ch, |cp| first_mapped(unicode::lower(cp), cp))
}

/// `_PyUnicode_ToUppercase`: the simple uppercase mapping.
#[unsafe(no_mangle)]
pub extern "C" fn _PyUnicode_ToUppercase(ch: Py_UCS4) -> Py_UCS4 {
    database_char(ch).map_or(ch, |cp| first_mapped(unicode::upper(cp), cp))
}

/// `_PyUnicode_ToTitlecase`: the simple titlecase mapping.
#[unsafe(no_mangle)]
pub extern "C" fn _PyUnicode_ToTitlecase(ch: Py_UCS4) -> Py_UCS4 {
    database_char(ch).map_or(ch, |cp| first_mapped(unicode::title(cp), cp))
}

/// `_PyUnicode_ToDecimalDigit`: the decimal value, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn _PyUnicode_ToDecimalDigit(ch: Py_UCS4) -> c_int {
    database_char(ch)
        .and_then(unicode::decimal)
        .map_or(-1, c_int::from)
}

/// `_PyUnicode_ToDigit`: the digit value, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn _PyUnicode_ToDigit(ch: Py_UCS4) -> c_int {
    database_char(ch)
        .and_then(unicode::digit)
        .map_or(-1, c_int::from)
}

/// `_PyUnicode_ToNumeric`: the numeric value, or -1.0.
#[unsafe(no_mangle)]
pub extern "C" fn _PyUnicode_ToNumeric(ch: Py_UCS4) -> f64 {
    database_char(ch)
        .and_then(unicode::numeric)
        .map_or(-1.0, unicode::Rational::to_f64)
}

// --- PyUnicodeWriter (public, opaque) -----------------------------------------------------

/// The public opaque writer: the code points written so far.
struct Writer {
    points: Vec<u32>,
}

/// `PyUnicodeWriter_Create`: a writer with room for `length` characters.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_Create(length: Py_ssize_t) -> *mut c_void {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if length < 0 {
        let _ = rt.raise(Exc::ValueError, "length must be positive");
        return null_mut();
    }
    Box::into_raw(Box::new(Writer {
        points: Vec::with_capacity(length as usize),
    }))
    .cast()
}

/// `PyUnicodeWriter_Discard`: frees a writer without a result.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_Discard(writer: *mut c_void) {
    if !writer.is_null() {
        // SAFETY: a writer from `PyUnicodeWriter_Create`, not used again (C contract).
        drop(unsafe { Box::from_raw(writer.cast::<Writer>()) });
    }
}

/// `PyUnicodeWriter_Finish`: the written string (new reference); frees the writer.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_Finish(writer: *mut c_void) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a writer from `PyUnicodeWriter_Create`, consumed here (C contract).
    let writer = unsafe { Box::from_raw(writer.cast::<Writer>()) };
    let result = from_points(rt, &writer.points);
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// The writer behind a C pointer.
///
/// # Safety
/// `writer` came from `PyUnicodeWriter_Create` and is live.
unsafe fn writer_of<'a>(writer: *mut c_void) -> &'a mut Writer {
    // SAFETY: caller contract.
    unsafe { &mut *writer.cast::<Writer>() }
}

/// Appends the characters of a `str` value.
fn push_str(writer: &mut Writer, value: Value) {
    if let Some(text) = Gc::<Str>::downcast(value) {
        writer.points.extend(string::code_points(text));
    }
}

/// `PyUnicodeWriter_WriteChar`: appends one character.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_WriteChar(writer: *mut c_void, ch: Py_UCS4) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if ch > MAX_UNICODE {
        let _ = rt.raise(Exc::ValueError, "character must be in range(0x110000)");
        return -1;
    }
    // SAFETY: live writer (C contract).
    unsafe { writer_of(writer) }.points.push(ch);
    0
}

/// `PyUnicodeWriter_WriteUTF8`: appends `size` bytes of UTF-8 (-1: NUL-terminated).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_WriteUTF8(
    writer: *mut c_void,
    s: *const c_char,
    size: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid string of `size` bytes or NUL-terminated (C contract).
    let data = unsafe {
        if size < 0 {
            c_bytes(s)
        } else {
            raw_bytes(s, size as usize)
        }
    };
    match decode_utf8(rt, data) {
        Ok(value) => {
            // SAFETY: live writer (C contract).
            push_str(unsafe { writer_of(writer) }, value);
            0
        }
        Err(_) => -1,
    }
}

/// `PyUnicodeWriter_WriteASCII`: appends `size` ASCII bytes (-1: NUL-terminated).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_WriteASCII(
    writer: *mut c_void,
    s: *const c_char,
    size: Py_ssize_t,
) -> c_int {
    // SAFETY: valid string of `size` bytes or NUL-terminated (C contract).
    let data = unsafe {
        if size < 0 {
            c_bytes(s)
        } else {
            raw_bytes(s, size as usize)
        }
    };
    // SAFETY: live writer (C contract).
    unsafe { writer_of(writer) }
        .points
        .extend(data.iter().map(|&byte| u32::from(byte)));
    0
}

/// `PyUnicodeWriter_WriteWideChar`: appends `size` `wchar_t` (-1: NUL-terminated).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_WriteWideChar(
    writer: *mut c_void,
    s: *const libc::wchar_t,
    size: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid wide string (C contract); other negative sizes write nothing.
    let Some(units) = (unsafe { wide_units(s, size) }) else {
        return 0;
    };
    match wide_points(rt, units) {
        Ok(points) => {
            // SAFETY: live writer (C contract).
            unsafe { writer_of(writer) }.points.extend(points);
            0
        }
        Err(_) => -1,
    }
}

/// `PyUnicodeWriter_WriteUCS4`: appends `size` UCS-4 characters.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_WriteUCS4(
    writer: *mut c_void,
    s: *const Py_UCS4,
    size: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if size < 0 {
        let _ = rt.raise(Exc::ValueError, "size must be positive");
        return -1;
    }
    if size == 0 {
        return 0;
    }
    // SAFETY: `s` holds `size` characters (C contract).
    let points = unsafe { slice::from_raw_parts(s, size as usize) };
    if points.iter().any(|&cp| cp > MAX_UNICODE) {
        let _ = rt.raise(
            Exc::SystemError,
            "invalid maximum character passed to PyUnicode_New",
        );
        return -1;
    }
    // SAFETY: live writer (C contract).
    unsafe { writer_of(writer) }
        .points
        .extend_from_slice(points);
    0
}

/// Appends `str(obj)` or `repr(obj)` of a C object.
unsafe fn write_converted(writer: *mut c_void, obj: *mut PyObject, use_repr: bool) -> c_int {
    // SAFETY: exported-function contract (called from exported functions).
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let value = unsafe { mirror::value(rt, obj) }?;
        if use_repr {
            repr::repr(rt, value)
        } else {
            repr::to_str(rt, value)
        }
    })();
    match result {
        Ok(text) => {
            // SAFETY: live writer (C contract).
            push_str(unsafe { writer_of(writer) }, text);
            0
        }
        Err(_) => -1,
    }
}

/// `PyUnicodeWriter_WriteStr`: appends `str(obj)`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_WriteStr(
    writer: *mut c_void,
    obj: *mut PyObject,
) -> c_int {
    // SAFETY: forwards the C contract.
    unsafe { write_converted(writer, obj, false) }
}

/// `PyUnicodeWriter_WriteRepr`: appends `repr(obj)`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_WriteRepr(
    writer: *mut c_void,
    obj: *mut PyObject,
) -> c_int {
    // SAFETY: forwards the C contract.
    unsafe { write_converted(writer, obj, true) }
}

/// `PyUnicodeWriter_WriteSubstring`: appends `str[start:end]`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_WriteSubstring(
    writer: *mut c_void,
    s: *mut PyObject,
    start: Py_ssize_t,
    end: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let text = unsafe { str_arg(rt, s) }?;
        let length = string::len(text) as isize;
        if start < 0 || start > end {
            return Err(rt.raise(Exc::ValueError, "invalid start argument"));
        }
        if end > length {
            return Err(rt.raise(Exc::ValueError, "invalid end argument"));
        }
        // SAFETY: live writer (C contract).
        let target = unsafe { writer_of(writer) };
        target
            .points
            .extend((start as usize..end as usize).map(|index| read_unit(text, index)));
        Ok(())
    })();
    ret_int(result)
}

unsafe extern "C" {
    /// W8's `PyUnicode_FromFormatV` (format.rs).
    fn PyUnicode_FromFormatV(format: *const c_char, args: core::ffi::VaList<'_>) -> *mut PyObject;
}

/// `PyUnicodeWriter_Format`: appends `PyUnicode_FromFormat(format, ...)`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_Format(
    writer: *mut c_void,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: valid format and arguments (C contract); no runtime reference is held here.
    let formatted = unsafe { PyUnicode_FromFormatV(format, args) };
    if formatted.is_null() {
        return -1;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: our new reference.
    match unsafe { mirror::steal(rt, formatted) } {
        Ok(text) => {
            // SAFETY: live writer (C contract).
            push_str(unsafe { writer_of(writer) }, text);
            0
        }
        Err(_) => -1,
    }
}

/// `PyUnicodeWriter_DecodeUTF8Stateful`: decodes UTF-8 into the writer, stopping before an
/// incomplete trailing sequence when `consumed` is not NULL.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeWriter_DecodeUTF8Stateful(
    writer: *mut c_void,
    s: *const c_char,
    length: Py_ssize_t,
    errors: *const c_char,
    consumed: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: `s` holds `length` bytes (C contract).
        let data = unsafe { raw_bytes(s, length.max(0) as usize) };
        // SAFETY: valid or null errors name (C contract).
        let (text, used) = unsafe {
            crate::codecs::decode_stateful(rt, "utf_8_decode", data, errors, consumed.is_null())
        }?;
        if !consumed.is_null() {
            // SAFETY: valid out-pointer (C contract).
            unsafe { *consumed = used };
        }
        // SAFETY: live writer (C contract).
        push_str(unsafe { writer_of(writer) }, text);
        Ok(())
    })();
    ret_int(result)
}

// --- _PyUnicodeWriter (private, C-visible struct) -----------------------------------------

/// The C `_PyUnicodeWriter` of `cpython/unicodeobject.h`.
#[repr(C)]
pub struct _PyUnicodeWriter {
    /// The string being filled (C reference), or NULL.
    pub buffer: *mut PyObject,
    /// Its code units.
    pub data: *mut c_void,
    /// Its unit width.
    pub kind: c_int,
    /// Its maximum character.
    pub maxchar: Py_UCS4,
    /// Its length.
    pub size: Py_ssize_t,
    /// Characters written.
    pub pos: Py_ssize_t,
    /// Minimum number of allocated characters.
    pub min_length: Py_ssize_t,
    /// Minimum character.
    pub min_char: Py_UCS4,
    /// Overallocate the buffer.
    pub overallocate: u8,
    /// The buffer is a shared string.
    pub readonly: u8,
}

/// `_PyUnicodeWriter_Init`: an empty writer.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
#[expect(clippy::used_underscore_items, reason = "CPython's private writer API")]
pub const unsafe extern "C" fn _PyUnicodeWriter_Init(writer: *mut _PyUnicodeWriter) {
    // SAFETY: valid writer storage (C contract).
    unsafe {
        writer.write(_PyUnicodeWriter {
            buffer: null_mut(),
            data: null_mut(),
            kind: 1,
            maxchar: 0,
            size: 0,
            pos: 0,
            min_length: 0,
            min_char: 127,
            overallocate: 0,
            readonly: 0,
        });
    }
}

/// Grows the writer's buffer to hold `length` more characters up to `maxchar`.
unsafe fn writer_prepare(
    rt: &mut Rt,
    writer: *mut _PyUnicodeWriter,
    length: Py_ssize_t,
    maxchar: Py_UCS4,
) -> PyResult<()> {
    // SAFETY: valid writer (caller contract).
    let w = unsafe { &mut *writer };
    let maxchar = maxchar.max(w.min_char).max(w.maxchar);
    let needed = w
        .pos
        .checked_add(length)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "string is too large"))?;
    let width = |cp: u32| {
        if cp < 256 {
            1
        } else if cp < 65536 {
            2
        } else {
            4
        }
    };
    if !w.buffer.is_null() && needed <= w.size && width(maxchar) <= w.kind && w.readonly == 0 {
        return Ok(());
    }
    let mut size = needed.max(w.min_length).max(w.size);
    if w.overallocate != 0 && size > w.size {
        size = size.saturating_add(size / 4);
    }
    let fresh = string::new_zeroed(rt, size.max(1) as usize, maxchar)?;
    if !w.buffer.is_null() {
        // SAFETY: the writer's buffer is a valid string object.
        let old = unsafe { str_arg(rt, w.buffer) }?;
        for index in 0..w.pos as usize {
            // SAFETY: the fresh string is unpublished and wide enough.
            unsafe { write_unit(fresh, index, read_unit(old, index)) };
        }
    }
    let value = fresh.value(rt);
    // SAFETY: after init.
    let op = unsafe { mirror::try_new_ref(rt, value) }?;
    if !w.buffer.is_null() {
        // SAFETY: the writer's reference.
        unsafe { refcnt::decref(w.buffer) };
    }
    w.buffer = op;
    w.data = string::fresh_data_ptr(fresh).cast();
    w.kind = string::unit_width(fresh) as c_int;
    w.maxchar = max_char(fresh);
    w.size = size.max(1);
    w.readonly = 0;
    Ok(())
}

/// `_PyUnicodeWriter_PrepareInternal`: room for `length` more characters up to `maxchar`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyUnicodeWriter_PrepareInternal(
    writer: *mut _PyUnicodeWriter,
    length: Py_ssize_t,
    maxchar: Py_UCS4,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid writer (C contract).
    ret_int(unsafe { writer_prepare(rt, writer, length, maxchar) })
}

/// `_PyUnicodeWriter_PrepareKindInternal`: storage of at least unit width `kind`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyUnicodeWriter_PrepareKindInternal(
    writer: *mut _PyUnicodeWriter,
    kind: c_int,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let maxchar = match kind {
        1 => 0xff,
        2 => 0xffff,
        _ => MAX_UNICODE,
    };
    // SAFETY: valid writer (C contract).
    ret_int(unsafe { writer_prepare(rt, writer, 0, maxchar) })
}

/// Appends code points to a prepared private writer.
unsafe fn writer_push(rt: &mut Rt, writer: *mut _PyUnicodeWriter, points: &[u32]) -> PyResult<()> {
    let maxchar = points.iter().copied().max().unwrap_or(0);
    // SAFETY: valid writer (caller contract).
    unsafe { writer_prepare(rt, writer, points.len() as isize, maxchar) }?;
    // SAFETY: as above.
    let w = unsafe { &mut *writer };
    // SAFETY: the buffer is the writer's string.
    let text = unsafe { str_arg(rt, w.buffer) }?;
    for (offset, &cp) in points.iter().enumerate() {
        // SAFETY: prepared room and width; only the writer holds the buffer.
        unsafe { write_unit(text, w.pos as usize + offset, cp) };
    }
    w.pos += points.len() as isize;
    Ok(())
}

/// `_PyUnicodeWriter_WriteChar`: appends one character.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyUnicodeWriter_WriteChar(
    writer: *mut _PyUnicodeWriter,
    ch: Py_UCS4,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if ch > MAX_UNICODE {
        let _ = rt.raise(Exc::ValueError, "character must be in range(0x110000)");
        return -1;
    }
    // SAFETY: valid writer (C contract).
    ret_int(unsafe { writer_push(rt, writer, &[ch]) })
}

/// `_PyUnicodeWriter_WriteStr`: appends a string.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyUnicodeWriter_WriteStr(
    writer: *mut _PyUnicodeWriter,
    s: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let text = unsafe { str_arg(rt, s) }?;
        let points: Vec<u32> = string::code_points(text).collect();
        // SAFETY: valid writer (C contract).
        unsafe { writer_push(rt, writer, &points) }
    })();
    ret_int(result)
}

/// `_PyUnicodeWriter_WriteSubstring`: appends `s[start:end]`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyUnicodeWriter_WriteSubstring(
    writer: *mut _PyUnicodeWriter,
    s: *mut PyObject,
    start: Py_ssize_t,
    end: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (C contract).
        let text = unsafe { str_arg(rt, s) }?;
        let length = string::len(text) as isize;
        let (start, end) = (start.clamp(0, length), end.clamp(0, length));
        let points: Vec<u32> = (start..end.max(start))
            .map(|index| read_unit(text, index as usize))
            .collect();
        // SAFETY: valid writer (C contract).
        unsafe { writer_push(rt, writer, &points) }
    })();
    ret_int(result)
}

/// `_PyUnicodeWriter_WriteASCIIString`: appends `len` ASCII bytes.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyUnicodeWriter_WriteASCIIString(
    writer: *mut _PyUnicodeWriter,
    ascii: *const c_char,
    len: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: `ascii` holds `len` bytes (C contract).
    let points: Vec<u32> = unsafe { raw_bytes(ascii, len.max(0) as usize) }
        .iter()
        .map(|&byte| u32::from(byte))
        .collect();
    // SAFETY: valid writer (C contract).
    ret_int(unsafe { writer_push(rt, writer, &points) })
}

/// `_PyUnicodeWriter_WriteLatin1String`: appends `len` Latin-1 bytes.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
#[expect(clippy::used_underscore_items, reason = "CPython's private writer API")]
pub unsafe extern "C" fn _PyUnicodeWriter_WriteLatin1String(
    writer: *mut _PyUnicodeWriter,
    s: *const c_char,
    len: Py_ssize_t,
) -> c_int {
    // SAFETY: forwards the C contract (Latin-1 bytes map to their code points).
    unsafe { _PyUnicodeWriter_WriteASCIIString(writer, s, len) }
}

/// `_PyUnicodeWriter_Finish`: the written string (new reference); resets the writer.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
#[expect(clippy::used_underscore_items, reason = "CPython's private writer API")]
pub unsafe extern "C" fn _PyUnicodeWriter_Finish(writer: *mut _PyUnicodeWriter) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid writer (C contract).
        let w = unsafe { &mut *writer };
        if w.buffer.is_null() || w.pos == 0 {
            return string::from_str(rt, "");
        }
        // SAFETY: the buffer is the writer's string.
        let text = unsafe { str_arg(rt, w.buffer) }?;
        let points: Vec<u32> = (0..w.pos as usize)
            .map(|index| read_unit(text, index))
            .collect();
        from_points(rt, &points)
    })();
    // SAFETY: valid writer (C contract).
    unsafe { _PyUnicodeWriter_Dealloc(writer) };
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `_PyUnicodeWriter_Dealloc`: releases the writer's buffer.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyUnicodeWriter_Dealloc(writer: *mut _PyUnicodeWriter) {
    // SAFETY: valid writer (C contract).
    unsafe {
        let buffer = (*writer).buffer;
        (*writer).buffer = null_mut();
        (*writer).data = null_mut();
        (*writer).size = 0;
        (*writer).pos = 0;
        if !buffer.is_null() {
            refcnt::decref(buffer);
        }
    }
}

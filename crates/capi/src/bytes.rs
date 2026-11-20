//! `bytesobject.h`: `bytes` creation, access and operations, and the 3.15 `PyBytesWriter`.
//!
//! A `bytes` object crosses as a mirror of kind `Bytes` whose data is the x2 object's payload
//! (non-moving and NUL-terminated); `PyBytes_FromStringAndSize(NULL, n)` allocates a fresh x2
//! object that C fills in place before publishing it.

use core::ffi::{c_char, c_int, c_void};
use core::ptr::{self, null_mut};

use abi::Value;
use objects::bytes::{self as lbytes, Bytes};
use objects::{BuiltinType, Exc, Gc, PyResult, Rt, Type, call, container, string};

use crate::ffi::{Py_hash_t, Py_ssize_t, PyObject, PyVarObject};
use crate::mirror::{self, KindOps, MirrorKind, ret, ret_int, ret_ssize};
use crate::refcnt;
use crate::unicode::{bad_internal, builtin_method, c_bytes, raw_bytes};

/// The private part of a `bytes` mirror (`PyBytesObject` of the patched header, 40 bytes).
#[repr(C)]
struct BytesMirror {
    ob_base: PyVarObject,
    hash: Py_hash_t,
    sval: [u8; 8],
}

static BYTES_OPS: KindOps = KindOps {
    size: |_, _| size_of::<BytesMirror>(),
    init: bytes_init,
    bind: Some(bytes_bind),
    refresh: None,
    clear: None,
    live_size: None,
    set_live_size: None,
};

/// `tp_alloc(subtype, nitems)` of a C subtype of `bytes`: an x2 instance of `ty` with `nitems`
/// zero bytes C fills through `PyBytes_AS_STRING` before publishing it (numpy's `np.bytes_`
/// scalars), built directly as CPython's `PyType_GenericAlloc` does (no `__new__` runs).
pub(crate) fn alloc_subtype(rt: &mut Rt, ty: Gc<Type>, nitems: usize) -> PyResult<Value> {
    Ok(lbytes::new_zeroed_with_type(rt, ty, nitems)?.value(rt))
}

/// Registers the `bytes` mirror kind.
pub(crate) fn init() {
    // SAFETY: called by `crate::init` after the state exists.
    unsafe { mirror::register_kind(MirrorKind::Bytes, &BYTES_OPS) };
}

/// Fills `ob_size` of a fresh `bytes` mirror.
#[expect(clippy::unnecessary_wraps, reason = "the `KindOps::init` signature")]
unsafe fn bytes_init(_rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let length = lbytes::len(value).unwrap_or(0);
    let m = op.cast::<BytesMirror>();
    // SAFETY: a fresh mirror of at least the size of `BytesMirror` (KindOps contract).
    unsafe {
        (*m).ob_base.ob_size = length as Py_ssize_t;
        (*m).hash = -1;
    }
    Ok(())
}

/// `KindOps::bind`: the x2 object of a C-primary `bytes` block (an extension's own `tp_alloc`,
/// as numpy's `gentype_alloc` for `np.bytes_`): an instance of the block's type holding the
/// `ob_size` bytes stored inline after the header, built directly (no `__new__` runs).
unsafe fn bytes_bind(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    let m = op.cast::<BytesMirror>();
    // SAFETY: a C-primary bytes block of at least `PyBytesObject` plus `ob_size` payload bytes
    // (the `tp_basicsize`/`tp_itemsize` layout its allocator used; KindOps contract).
    let (length, ob_type) = unsafe { ((*m).ob_base.ob_size, (*op).ob_type) };
    // SAFETY: the type of a live object.
    let Some(ty) = (unsafe { mirror::type_of_c(ob_type) }) else {
        return Err(rt.raise(
            Exc::SystemError,
            "a C bytes subclass instance cannot cross into Python before its type is ready",
        ));
    };
    let length = usize::try_from(length).unwrap_or(0);
    let fresh = lbytes::new_zeroed_with_type(rt, ty, length)?;
    // SAFETY: the inline payload holds `length` bytes (see above); the fresh payload has room
    // for `length` bytes and is private to this function.
    unsafe {
        ptr::copy_nonoverlapping(
            (&raw const (*m).sval).cast::<u8>(),
            lbytes::data_ptr(fresh),
            length,
        );
        (*m).hash = -1;
    }
    Ok(fresh.value(rt))
}

/// The `bytes` object behind `op`, or `TypeError("expected bytes, T found")`.
unsafe fn bytes_arg(rt: &mut Rt, op: *mut PyObject) -> PyResult<Gc<Bytes>> {
    // SAFETY: null or valid object (caller contract).
    let value = unsafe { mirror::value(rt, op) }?;
    match Gc::<Bytes>::downcast(value) {
        Some(data) => Ok(data),
        None => Err(rt.raise(
            Exc::TypeError,
            format!("expected bytes, {} found", rt.type_name(value)),
        )),
    }
}

/// The payload of a `bytes` object (with its NUL terminator after `len` bytes).
fn payload<'a>(data: Gc<Bytes>) -> &'a [u8] {
    let length = lbytes::as_bytes(&data).len();
    // SAFETY: the payload is immutable inline storage of the rooted object (the caller keeps
    // the object alive while using the slice).
    unsafe { core::slice::from_raw_parts(lbytes::data_ptr(data), length) }
}

/// `_PyX2_BytesData`: the NUL-terminated payload address, without taking the GIL.
///
/// # Safety
/// `op` is null or a live object; the caller keeps it alive while using the pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_BytesData(op: *mut PyObject) -> *mut c_char {
    if op.is_null() {
        return null_mut();
    }
    // SAFETY: the caller keeps the bytes object alive, including while detached. Its
    // bytes are either in the rooted x2 payload or in the C-primary object's own storage.
    unsafe {
        if !mirror::has_head(op) {
            return null_mut();
        }
        let head = mirror::head(op);
        if (*head).tag != mirror::HEAD_TAG_OBJECT || (*head).kind != MirrorKind::Bytes {
            return null_mut();
        }
        if let Some(data) = Gc::<Bytes>::downcast((*head).value) {
            return lbytes::data_ptr(data).cast();
        }
        (&raw mut (*op.cast::<BytesMirror>()).sval).cast()
    }
}

/// A fresh, writable, zero-filled `bytes` of `size` (the empty singleton for 0).
pub(crate) fn fresh_bytes(rt: &mut Rt, size: usize) -> PyResult<Value> {
    if size == 0 {
        return lbytes::from_bytes(rt, &[]);
    }
    Ok(lbytes::new_zeroed(rt, size)?.value(rt))
}

/// `PyBytes_FromStringAndSize`: bytes of `size` bytes copied from `v`, or zero bytes for C to
/// fill when `v` is NULL (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_FromStringAndSize(
    v: *const c_char,
    size: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if size < 0 {
            return Err(rt.raise(
                Exc::SystemError,
                "Negative size passed to PyBytes_FromStringAndSize",
            ));
        }
        if v.is_null() {
            return fresh_bytes(rt, size as usize);
        }
        // SAFETY: `v` holds `size` bytes (C contract).
        lbytes::from_bytes(rt, unsafe { raw_bytes(v, size as usize) })
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyBytes_FromString`: bytes of a NUL-terminated C string (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_FromString(v: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid C string (C contract).
    let result = lbytes::from_bytes(rt, unsafe { c_bytes(v) });
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyBytes_FromObject`: `bytes(x)` for buffers and iterables of ints (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_FromObject(x: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let value = unsafe { mirror::value(rt, x) }?;
        if rt.is_exact(value, BuiltinType::Bytes) {
            return Ok(value);
        }
        let cannot = |rt: &mut Rt| {
            rt.raise(
                Exc::TypeError,
                format!("cannot convert '{}' object to bytes", rt.type_name(value)),
            )
        };
        if crate::buffer::has_buffer(rt, value) {
            let data = objects::buffer::to_vec(rt, value)?;
            return lbytes::from_bytes(rt, &data);
        }
        if Gc::<string::Str>::downcast(value).is_some() {
            return Err(cannot(rt));
        }
        let iterator = match container::iter(rt, value) {
            Ok(iterator) => iterator,
            Err(error) => {
                if rt.catch(Exc::TypeError) {
                    return Err(cannot(rt));
                }
                return Err(error);
            }
        };
        let ty = rt.ty(BuiltinType::Bytes).value(rt);
        call::call(rt, ty, &[iterator], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyBytes_Size`: the length; -1 with `TypeError` for a non-bytes.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_Size(o: *mut PyObject) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    ret_ssize(unsafe { bytes_arg(rt, o) }.map(|data| lbytes::as_bytes(&data).len() as isize))
}

/// `PyBytes_AsString`: the address of the data; NULL with `TypeError` for a non-bytes.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_AsString(o: *mut PyObject) -> *mut c_char {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    match unsafe { bytes_arg(rt, o) } {
        Ok(data) => lbytes::data_ptr(data).cast(),
        Err(_) => null_mut(),
    }
}

/// `PyBytes_AsStringAndSize`: the data address and length; `ValueError` for embedded NUL when
/// `len` is NULL.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_AsStringAndSize(
    obj: *mut PyObject,
    s: *mut *mut c_char,
    len: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if s.is_null() {
            return Err(bad_internal(rt, "Objects/bytesobject.c", 1352));
        }
        // SAFETY: null or valid object (C contract).
        let data = unsafe { bytes_arg(rt, obj) }?;
        let content = payload(data);
        if len.is_null() {
            if content.contains(&0) {
                return Err(rt.raise(Exc::ValueError, "embedded null byte"));
            }
        } else {
            // SAFETY: valid out-pointer (C contract).
            unsafe { *len = content.len() as Py_ssize_t };
        }
        // SAFETY: valid out-pointer (C contract).
        unsafe { *s = lbytes::data_ptr(data).cast() };
        Ok(())
    })();
    ret_int(result)
}

/// The repr of `data` as CPython's `PyBytes_Repr` writes it.
pub(crate) fn repr_text(data: &[u8], smartquotes: bool) -> String {
    let squotes = data.contains(&b'\'');
    let dquotes = data.contains(&b'"');
    let quote = if smartquotes && squotes && !dquotes {
        '"'
    } else {
        '\''
    };
    let mut text = String::with_capacity(data.len() + 3);
    text.push('b');
    text.push(quote);
    for &byte in data {
        match byte {
            b'\\' => text.push_str("\\\\"),
            b'\t' => text.push_str("\\t"),
            b'\n' => text.push_str("\\n"),
            b'\r' => text.push_str("\\r"),
            byte if char::from(byte) == quote => {
                text.push('\\');
                text.push(quote);
            }
            0x20..0x7f => text.push(char::from(byte)),
            _ => {
                text.push_str("\\x");
                text.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
                text.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
            }
        }
    }
    text.push(quote);
    text
}

/// `PyBytes_Repr`: the repr `str` of a bytes object; `smartquotes` picks double quotes for data
/// with only single quotes.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_Repr(op: *mut PyObject, smartquotes: c_int) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let data = unsafe { bytes_arg(rt, op) }?;
        let text = repr_text(payload(data), smartquotes != 0);
        string::from_str(rt, &text)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `a + b` for two bytes-like objects as a new `bytes`, with CPython's error message.
fn concat_values(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    let joined = (|| {
        let mut data = objects::buffer::to_vec(rt, a)?;
        data.extend(objects::buffer::to_vec(rt, b)?);
        Ok(data)
    })();
    match joined {
        Ok(data) => lbytes::from_bytes(rt, &data),
        Err(error) => {
            if rt.catch(Exc::TypeError) || rt.catch(Exc::BufferError) {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("can't concat {} to {}", rt.type_name(b), rt.type_name(a)),
                ));
            }
            Err(error)
        }
    }
}

/// `PyBytes_Concat`: replaces `*pv` by `*pv + w` (NULL on error).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_Concat(pv: *mut *mut PyObject, w: *mut PyObject) {
    if pv.is_null() {
        return;
    }
    // SAFETY: valid pointer (C contract).
    let left = unsafe { *pv };
    if left.is_null() {
        return;
    }
    if w.is_null() {
        // SAFETY: `*pv` is the caller's reference.
        unsafe {
            *pv = null_mut();
            refcnt::decref(left);
        }
        return;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let (a, b) = unsafe { (mirror::value(rt, left)?, mirror::value(rt, w)?) };
        let joined = concat_values(rt, a, b)?;
        // SAFETY: after init.
        unsafe { mirror::try_new_ref(rt, joined) }
    })();
    // SAFETY: `*pv` is the caller's reference, replaced by the result or NULL.
    unsafe {
        *pv = result.unwrap_or(null_mut());
        refcnt::decref(left);
    }
}

/// `PyBytes_ConcatAndDel`: `PyBytes_Concat` then releases `w`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_ConcatAndDel(pv: *mut *mut PyObject, w: *mut PyObject) {
    // SAFETY: forwards the C contract.
    unsafe {
        PyBytes_Concat(pv, w);
        if !w.is_null() {
            refcnt::decref(w);
        }
    }
}

/// `_PyBytes_Resize`: replaces `*pv` by a bytes of `newsize` (prefix kept, zero padded);
/// on error `*pv` is released and set to NULL.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyBytes_Resize(pv: *mut *mut PyObject, newsize: Py_ssize_t) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid pointer (C contract).
    let old = unsafe { *pv };
    let result = (|| {
        if old.is_null() || newsize < 0 {
            return Err(bad_internal(rt, "Objects/bytesobject.c", 3424));
        }
        // SAFETY: valid object.
        let value = unsafe { mirror::value(rt, old) }?;
        let Some(data) = Gc::<Bytes>::downcast(value) else {
            return Err(bad_internal(rt, "Objects/bytesobject.c", 3424));
        };
        let content = payload(data);
        let newsize = newsize as usize;
        if newsize == content.len() {
            return Ok(None);
        }
        let resized = fresh_bytes(rt, newsize)?;
        if let Some(target) = Gc::<Bytes>::downcast(resized)
            && newsize > 0
        {
            let keep = newsize.min(content.len());
            // SAFETY: the fresh object holds `newsize` writable bytes; the source is distinct.
            unsafe { ptr::copy_nonoverlapping(content.as_ptr(), lbytes::data_ptr(target), keep) };
        }
        // SAFETY: after init.
        Ok(Some(unsafe { mirror::try_new_ref(rt, resized) }?))
    })();
    match result {
        Ok(None) => 0,
        Ok(Some(new)) => {
            // SAFETY: `*pv` is the caller's reference, replaced by ours.
            unsafe {
                *pv = new;
                refcnt::decref(old);
            }
            0
        }
        Err(_) => {
            // SAFETY: as above; CPython releases the argument on failure.
            unsafe {
                *pv = null_mut();
                if !old.is_null() {
                    refcnt::decref(old);
                }
            }
            -1
        }
    }
}

/// `PyBytes_DecodeEscape`: decodes Python bytes-literal escapes (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_DecodeEscape(
    s: *const c_char,
    len: Py_ssize_t,
    errors: *const c_char,
    _unicode: Py_ssize_t,
    _recode_encoding: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: `s` holds `len` bytes (C contract).
        let data = lbytes::from_bytes(rt, unsafe { raw_bytes(s, len.max(0) as usize) })?;
        let errors = if errors.is_null() {
            Value::NONE
        } else {
            // SAFETY: valid C string (C contract).
            unsafe { crate::unicode::name_value(rt, errors) }?
        };
        let decoded = crate::codecs::codecs_call(rt, "escape_decode", &[data, errors])?;
        match Gc::<objects::tuple::Tuple>::downcast(decoded) {
            Some(items) if objects::tuple::len(items) > 0 => Ok(objects::tuple::item(items, 0)),
            _ => Err(rt.raise(Exc::TypeError, "escape_decode must return a tuple")),
        }
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyBytes_Join`: `sep.join(iterable)` for a bytes separator (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytes_Join(
    sep: *mut PyObject,
    iterable: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let separator = unsafe { mirror::value(rt, sep) }?;
        if Gc::<Bytes>::downcast(separator).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format!("sep: expected bytes, got {}", rt.type_name(separator)),
            ));
        }
        // SAFETY: as above.
        let items = unsafe { mirror::value(rt, iterable) }?;
        builtin_method(rt, BuiltinType::Bytes, separator, "join", &[items])
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

// --- PyBytesWriter -------------------------------------------------------------------------

/// The opaque `PyBytesWriter`: the bytes written so far (its length is the writer's size).
struct BytesWriter {
    data: Vec<u8>,
}

/// The writer behind a C pointer.
///
/// # Safety
/// `writer` came from `PyBytesWriter_Create` and is live.
unsafe fn writer_of<'a>(writer: *mut c_void) -> &'a mut BytesWriter {
    // SAFETY: caller contract.
    unsafe { &mut *writer.cast::<BytesWriter>() }
}

/// Resizes a writer, zero-filling new bytes.
fn writer_resize(rt: &mut Rt, writer: &mut BytesWriter, size: usize) -> PyResult<()> {
    if size > writer.data.len() {
        writer
            .data
            .try_reserve(size - writer.data.len())
            .map_err(|_| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
    }
    writer.data.resize(size, 0);
    Ok(())
}

/// `PyBytesWriter_Create`: a writer of `size` zero bytes.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_Create(size: Py_ssize_t) -> *mut c_void {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if size < 0 {
        let _ = rt.raise(Exc::ValueError, "size must be >= 0");
        return null_mut();
    }
    let mut writer = BytesWriter { data: Vec::new() };
    if writer_resize(rt, &mut writer, size as usize).is_err() {
        return null_mut();
    }
    Box::into_raw(Box::new(writer)).cast()
}

/// `PyBytesWriter_Discard`: frees a writer without a result (NULL is ignored).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_Discard(writer: *mut c_void) {
    if !writer.is_null() {
        // SAFETY: a writer from `PyBytesWriter_Create`, not used again (C contract).
        drop(unsafe { Box::from_raw(writer.cast::<BytesWriter>()) });
    }
}

/// `PyBytesWriter_FinishWithSize`: the first `size` bytes as `bytes`; frees the writer.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_FinishWithSize(
    writer: *mut c_void,
    size: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a writer from `PyBytesWriter_Create`, consumed here (C contract).
    let writer = unsafe { Box::from_raw(writer.cast::<BytesWriter>()) };
    let result = if size < 0 {
        Err(rt.raise(Exc::ValueError, "size must be >= 0"))
    } else if size as usize > writer.data.len() {
        Err(rt.raise(Exc::ValueError, "size larger than allocated size"))
    } else {
        lbytes::from_bytes(rt, &writer.data[..size as usize])
    };
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyBytesWriter_Finish`: the written bytes; frees the writer.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_Finish(writer: *mut c_void) -> *mut PyObject {
    // SAFETY: live writer (C contract).
    let size = unsafe { writer_of(writer) }.data.len() as Py_ssize_t;
    // SAFETY: forwards the C contract.
    unsafe { PyBytesWriter_FinishWithSize(writer, size) }
}

/// `PyBytesWriter_FinishWithPointer`: the bytes before `buf`; frees the writer.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_FinishWithPointer(
    writer: *mut c_void,
    buf: *mut c_void,
) -> *mut PyObject {
    // SAFETY: live writer (C contract).
    let start = unsafe { writer_of(writer) }.data.as_ptr() as isize;
    let size = buf as isize - start;
    // SAFETY: forwards the C contract.
    unsafe { PyBytesWriter_FinishWithSize(writer, size) }
}

/// `PyBytesWriter_GetData`: the address of the writer's bytes.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_GetData(writer: *mut c_void) -> *mut c_void {
    // SAFETY: live writer (C contract).
    unsafe { writer_of(writer) }.data.as_mut_ptr().cast()
}

/// `PyBytesWriter_GetSize`: the writer's size.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_GetSize(writer: *mut c_void) -> Py_ssize_t {
    // SAFETY: live writer (C contract).
    unsafe { writer_of(writer) }.data.len() as Py_ssize_t
}

/// `PyBytesWriter_WriteBytes`: appends `size` bytes (-1: NUL-terminated).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_WriteBytes(
    writer: *mut c_void,
    bytes: *const c_void,
    size: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid data of `size` bytes or NUL-terminated (C contract).
    let data = unsafe {
        if size < 0 {
            c_bytes(bytes.cast())
        } else {
            raw_bytes(bytes.cast(), size as usize)
        }
    };
    // SAFETY: live writer (C contract).
    let target = unsafe { writer_of(writer) };
    if target.data.try_reserve(data.len()).is_err() {
        let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
        return -1;
    }
    target.data.extend_from_slice(data);
    0
}

unsafe extern "C" {
    /// W8's `PyBytes_FromFormatV` (format.rs).
    fn PyBytes_FromFormatV(format: *const c_char, args: core::ffi::VaList<'_>) -> *mut PyObject;
}

/// `PyBytesWriter_Format`: appends `PyBytes_FromFormat(format, ...)`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_Format(
    writer: *mut c_void,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: valid format and arguments (C contract); no runtime reference is held here.
    let formatted = unsafe { PyBytes_FromFormatV(format, args) };
    if formatted.is_null() {
        return -1;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: our new reference.
    match unsafe { mirror::steal(rt, formatted) } {
        Ok(value) => {
            let data = Gc::<Bytes>::downcast(value).map(|data| lbytes::as_bytes(&data).to_vec());
            // SAFETY: live writer (C contract).
            unsafe { writer_of(writer) }
                .data
                .extend(data.unwrap_or_default());
            0
        }
        Err(_) => -1,
    }
}

/// `PyBytesWriter_Resize`: sets the writer's size (zero padding).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_Resize(writer: *mut c_void, size: Py_ssize_t) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if size < 0 {
        let _ = rt.raise(Exc::ValueError, "size must be >= 0");
        return -1;
    }
    // SAFETY: live writer (C contract).
    ret_int(writer_resize(
        rt,
        unsafe { writer_of(writer) },
        size as usize,
    ))
}

/// `PyBytesWriter_Grow`: changes the writer's size by `size` (negative shrinks).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_Grow(writer: *mut c_void, size: Py_ssize_t) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: live writer (C contract).
    let target = unsafe { writer_of(writer) };
    let current = target.data.len() as Py_ssize_t;
    match current.checked_add(size) {
        Some(new) if new >= 0 => ret_int(writer_resize(rt, target, new as usize)),
        _ => {
            let _ = rt.raise(Exc::ValueError, "invalid size");
            -1
        }
    }
}

/// `PyBytesWriter_GrowAndUpdatePointer`: grows by `size` and moves `buf` with the data.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyBytesWriter_GrowAndUpdatePointer(
    writer: *mut c_void,
    size: Py_ssize_t,
    buf: *mut c_void,
) -> *mut c_void {
    // SAFETY: live writer (C contract).
    let offset = buf as isize - unsafe { writer_of(writer) }.data.as_ptr() as isize;
    // SAFETY: forwards the C contract.
    if unsafe { PyBytesWriter_Grow(writer, size) } < 0 {
        return null_mut();
    }
    // SAFETY: live writer; the offset stays inside the grown data.
    unsafe { writer_of(writer).data.as_mut_ptr().offset(offset).cast() }
}

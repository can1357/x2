//! `fileobject.h` (CPython 3.15.2 `Objects/fileobject.c`): file objects over `_io` and the
//! write helpers on file-like objects.
//!
//! Arguments are borrowed; object results are new references (`docs/contracts/capi.md` §5–§7).

use core::ffi::{c_char, c_int};

use abi::Value;
use objects::bytes::{self, Bytes};
use objects::string::{self, Str};
use objects::{Exc, Gc, PyResult, Rt, attribute, call, int, intern, repr, typeops};

use crate::ffi::{Py_PRINT_RAW, PyObject};
use crate::mirror::{self, ret, ret_int};
use crate::unicode::{bad_internal, c_bytes, decode_utf8};

/// A `Py_BuildValue` `"s"` argument: `None` for NULL, else the UTF-8 decoded string.
///
/// # Safety
/// `text` is null or NUL-terminated.
unsafe fn optional_text(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    if text.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: NUL-terminated (caller contract).
    decode_utf8(rt, unsafe { c_bytes(text) })
}

/// `PyFile_FromFd`: `_io.open(fd, mode, buffering, encoding, errors, newline, closefd)` (new
/// reference); `name` is ignored, as in CPython.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFile_FromFd(
    fd: c_int,
    _name: *const c_char,
    mode: *const c_char,
    buffering: c_int,
    encoding: *const c_char,
    errors: *const c_char,
    newline: *const c_char,
    closefd: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        let io = rt.import_module("_io")?;
        let key = intern::intern_static(rt, "open")?;
        let open = attribute::getattr(rt, io, key)?;
        let fd = int::from_i64(rt, i64::from(fd))?;
        let buffering = int::from_i64(rt, i64::from(buffering))?;
        // SAFETY: null or NUL-terminated strings (C contract).
        let (mode, encoding, errors, newline) = unsafe {
            (
                optional_text(rt, mode)?,
                optional_text(rt, encoding)?,
                optional_text(rt, errors)?,
                optional_text(rt, newline)?,
            )
        };
        let closefd = Value::from_bool(closefd != 0);
        call::call(
            rt,
            open,
            &[fd, mode, buffering, encoding, errors, newline, closefd],
            Value::NONE,
        )
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `type(value)`'s fully qualified name (`%T`).
fn type_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let ty = rt.type_of(value);
    typeops::fully_qualified_name(rt, ty)
}

/// `PyFile_GetLine`: `f.readline()` (`n > 0`: `f.readline(n)`), which must return str or
/// bytes.
///
/// For `n < 0` the trailing newline is stripped and an empty line raises
/// `EOFError("EOF when reading a line")`. `SystemError` (CPython's `PyErr_BadInternalCall`
/// location) for a NULL `f`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFile_GetLine(f: *mut PyObject, n: c_int) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if f.is_null() {
        let _raised = bad_internal(rt, "Objects/fileobject.c", 59);
        return core::ptr::null_mut();
    }
    let result = (|| {
        // SAFETY: valid object (C contract).
        let file = unsafe { mirror::value(rt, f) }?;
        let key = intern::intern_static(rt, "readline")?;
        let readline = attribute::getattr(rt, file, key)?;
        let line = if n <= 0 {
            call::call(rt, readline, &[], Value::NONE)?
        } else {
            let size = int::from_i64(rt, i64::from(n))?;
            call::call(rt, readline, &[size], Value::NONE)?
        };
        if let Some(data) = Gc::<Bytes>::downcast(line) {
            if n >= 0 {
                return Ok(line);
            }
            let data = bytes::as_bytes(&data);
            return match data.split_last() {
                None => Err(rt.raise(Exc::EOFError, "EOF when reading a line")),
                Some((&b'\n', rest)) => bytes::from_bytes(rt, rest),
                Some(_) => Ok(line),
            };
        }
        let Some(text) = Gc::<Str>::downcast(line) else {
            let file_type = type_text(rt, file)?;
            let line_type = type_text(rt, line)?;
            return Err(rt.raise(
                Exc::TypeError,
                format!("{file_type}.readline() must return a str, not {line_type}"),
            ));
        };
        if n >= 0 {
            return Ok(line);
        }
        match string::len(text) {
            0 => Err(rt.raise(Exc::EOFError, "EOF when reading a line")),
            len if string::code_point_at(text, len - 1) == u32::from(b'\n') => {
                string::substring(rt, text, 0, len - 1)
            }
            _ => Ok(line),
        }
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyFile_WriteObject`: `f.write(str(v))` with `Py_PRINT_RAW` in `flags`, else
/// `f.write(repr(v))`; 0 or -1 (`TypeError("writeobject with NULL file")` for a NULL `f`).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFile_WriteObject(
    v: *mut PyObject,
    f: *mut PyObject,
    flags: c_int,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if f.is_null() {
        let _raised = rt.raise(Exc::TypeError, "writeobject with NULL file");
        return -1;
    }
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let (value, file) = unsafe { (mirror::value(rt, v)?, mirror::value(rt, f)?) };
        let key = intern::intern_static(rt, "write")?;
        let writer = attribute::getattr(rt, file, key)?;
        let text = if flags & Py_PRINT_RAW != 0 {
            repr::to_str(rt, value)?
        } else {
            repr::repr(rt, value)?
        };
        call::call(rt, writer, &[text], Value::NONE)?;
        Ok(())
    })();
    ret_int(result)
}

/// `PyFile_WriteString`: `PyFile_WriteObject(str(s), f, Py_PRINT_RAW)`; -1 without writing
/// while an exception is pending (`SystemError("null file for PyFile_WriteString")` for a NULL
/// `f` without one).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFile_WriteString(s: *const c_char, f: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if f.is_null() {
        if !rt.is_pending() {
            let _raised = rt.raise(Exc::SystemError, "null file for PyFile_WriteString");
        }
        return -1;
    }
    if rt.is_pending() {
        return -1;
    }
    let result = (|| {
        // SAFETY: NUL-terminated (C contract).
        let text = decode_utf8(rt, unsafe { c_bytes(s) })?;
        // SAFETY: valid object (C contract).
        let file = unsafe { mirror::value(rt, f) }?;
        let key = intern::intern_static(rt, "write")?;
        let writer = attribute::getattr(rt, file, key)?;
        let text = repr::to_str(rt, text)?;
        call::call(rt, writer, &[text], Value::NONE)?;
        Ok(())
    })();
    ret_int(result)
}

/// `Py_fopen`: audits `open`, encodes `path` with `PyUnicode_FSConverter` and calls `fopen`,
/// retrying on `EINTR`; the file is non-inheritable. NULL with `OSError` (naming `path`) when
/// the open fails.
///
/// # Safety
/// Exported-function contract: `path` is a valid object, `mode` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_fopen(path: *mut PyObject, mode: *const c_char) -> *mut libc::FILE {
    let open_flags: c_int = 0;
    // SAFETY: exported-function contract; the format matches the arguments.
    let audited = unsafe {
        crate::sys::PySys_Audit(c"open".as_ptr(), c"Osi".as_ptr(), path, mode, open_flags)
    };
    if audited < 0 {
        return core::ptr::null_mut();
    }
    let mut encoded: *mut PyObject = core::ptr::null_mut();
    // SAFETY: `encoded` receives a new reference to a bytes object.
    if unsafe { crate::codecs::PyUnicode_FSConverter(path, (&raw mut encoded).cast()) } == 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: `encoded` is a bytes object.
    let data = unsafe { crate::bytes::PyBytes_AsString(encoded) };
    let file = loop {
        // SAFETY: NUL-terminated path and mode.
        let file = unsafe { libc::fopen(data, mode) };
        if !file.is_null() {
            break file;
        }
        let interrupted = std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR);
        // SAFETY: after init; errno still holds fopen's error.
        if !interrupted || unsafe { crate::errors::PyErr_CheckSignals() } != 0 {
            if !interrupted {
                // SAFETY: the builtin `OSError` class and a valid filename object.
                unsafe {
                    crate::errors::PyErr_SetFromErrnoWithFilenameObject(
                        crate::exceptions::PyExc_OSError,
                        path,
                    );
                }
            }
            break file;
        }
    };
    // SAFETY: the converter's new reference.
    unsafe { crate::refcnt::Py_DecRef(encoded) };
    if file.is_null() {
        return file;
    }
    // SAFETY: an open stream.
    let fd = unsafe { libc::fileno(file) };
    // SAFETY: fcntl on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        // SAFETY: the builtin `OSError` class; errno holds fcntl's error.
        unsafe { crate::errors::PyErr_SetFromErrno(crate::exceptions::PyExc_OSError) };
        // SAFETY: the stream opened above.
        unsafe { libc::fclose(file) };
        return core::ptr::null_mut();
    }
    file
}

/// `Py_fclose`: `fclose(file)`.
///
/// # Safety
/// Exported-function contract: `file` was opened by `Py_fopen` and is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_fclose(file: *mut libc::FILE) -> c_int {
    // SAFETY: an open stream (caller contract).
    unsafe { libc::fclose(file) }
}

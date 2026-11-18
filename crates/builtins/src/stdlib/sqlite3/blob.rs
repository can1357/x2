//! `blob.c`: `sqlite3.Blob`, incremental I/O on one BLOB.

use core::cell::Cell;
use core::ffi::{c_int, c_void};
use core::ptr;

use abi::Value;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, bytes, int, native, number, slice,
};

use super::connection::{check_connection, check_thread};
use super::ffi::{self, BlobHandle};
use super::util::{self, pending};
use super::{DbError, docs, raise, with_rt, with_simple_buffer};

/// `pysqlite_Blob`.
struct Blob {
    /// The connection the BLOB was opened on.
    connection: Value,
    /// The handle; null once closed.
    handle: Cell<*mut BlobHandle>,
    /// The read/write position.
    offset: Cell<c_int>,
}

impl Blob {
    /// `close_blob`.
    fn close(&self) {
        let handle = self.handle.replace(ptr::null_mut());
        if !handle.is_null() {
            // SAFETY: an open handle, closed once.
            unsafe { ffi::sqlite3_blob_close(handle) };
        }
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        self.close();
    }
}

// SAFETY: the connection edge is traced; destruction closes only the owned handle (the
// connection's database stays a zombie until its last BLOB closes).
unsafe impl native::NativeObject for Blob {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.connection);
    }
}

fn blob(value: &Value) -> &Blob {
    native::get::<Blob>(value).expect("a sqlite3.Blob")
}

/// A new `Blob` of `ty` over `handle`, opened on `connection`.
pub(super) fn new(
    rt: &mut Rt,
    ty: Gc<Type>,
    connection: Value,
    handle: *mut BlobHandle,
) -> PyResult<Value> {
    native::alloc(
        rt,
        ty,
        Blob {
            connection,
            handle: Cell::new(handle),
            offset: Cell::new(0),
        },
    )
}

/// Closes the BLOB `value` (`pysqlite_close_all_blobs`).
pub(super) fn close(value: Value) {
    if let Some(blob) = native::get::<Blob>(&value) {
        blob.close();
    }
}

/// `check_blob`: the open handle.
fn check_blob(rt: &mut Rt, this: &Value) -> PyResult<*mut BlobHandle> {
    let state = blob(this);
    check_connection(rt, &state.connection)?;
    check_thread(rt, state.connection)?;
    let handle = state.handle.get();
    if handle.is_null() {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "Cannot operate on a closed blob.",
        ));
    }
    Ok(handle)
}

/// `sqlite3_blob_bytes`.
fn length_of(handle: *mut BlobHandle) -> c_int {
    // SAFETY: an open handle.
    unsafe { ffi::sqlite3_blob_bytes(handle) }
}

/// `blob_seterror`.
fn blob_error(rt: &mut Rt, code: c_int) -> objects::Raised {
    util::set_error_from_code(rt, code);
    pending(rt)
}

/// `inner_read`: `length` bytes at `offset`.
fn inner_read(
    rt: &mut Rt,
    handle: *mut BlobHandle,
    length: usize,
    offset: usize,
) -> PyResult<Vec<u8>> {
    let mut data = vec![0_u8; length];
    // SAFETY: an open handle and a buffer of `length` bytes.
    let code = with_rt(rt, || unsafe {
        ffi::sqlite3_blob_read(
            handle,
            data.as_mut_ptr().cast::<c_void>(),
            length as c_int,
            offset as c_int,
        )
    });
    if code != ffi::SQLITE_OK {
        return Err(blob_error(rt, code));
    }
    Ok(data)
}

/// `inner_write`: writes `data` at `offset`, refusing to grow the BLOB.
fn inner_write(rt: &mut Rt, handle: *mut BlobHandle, data: &[u8], offset: usize) -> PyResult<()> {
    let remaining = (length_of(handle) as isize) - offset as isize;
    if data.len() as isize > remaining {
        return Err(rt.raise(Exc::ValueError, "data longer than blob length"));
    }
    // SAFETY: an open handle and `data.len()` readable bytes.
    let code = with_rt(rt, || unsafe {
        ffi::sqlite3_blob_write(
            handle,
            data.as_ptr().cast::<c_void>(),
            data.len() as c_int,
            offset as c_int,
        )
    });
    if code != ffi::SQLITE_OK {
        return Err(blob_error(rt, code));
    }
    Ok(())
}

/// `Blob.close()`.
fn close_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_connection(rt, &blob(&this).connection)?;
    check_thread(rt, blob(&this).connection)?;
    blob(&this).close();
    Ok(Value::NONE)
}

/// `Blob.read(length=-1, /)`.
fn read(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let mut length = super::clinic::c_int(rt, args.first().copied().unwrap_or(Value::MISSING), -1)?;
    let handle = check_blob(rt, &this)?;
    let state = blob(&this);
    let max_read = length_of(handle) - state.offset.get();
    if length < 0 || length > max_read {
        length = max_read;
    }
    if length == 0 {
        return bytes::from_bytes(rt, &[]);
    }
    let data = inner_read(rt, handle, length as usize, state.offset.get() as usize)?;
    state.offset.set(state.offset.get() + length);
    bytes::from_bytes(rt, &data)
}

/// `Blob.write(data, /)`.
fn write(rt: &mut Rt, this: Value, data: Value) -> PyResult<Value> {
    let data = with_simple_buffer(rt, data, <[u8]>::to_vec)?;
    let handle = check_blob(rt, &this)?;
    let state = blob(&this);
    inner_write(rt, handle, &data, state.offset.get() as usize)?;
    state.offset.set(state.offset.get() + data.len() as c_int);
    Ok(Value::NONE)
}

/// `Blob.seek(offset, origin=0, /)`.
fn seek(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let mut offset = super::clinic::c_int(rt, args[0], 0)?;
    let origin = super::clinic::c_int(rt, args.get(1).copied().unwrap_or(Value::MISSING), 0)?;
    let handle = check_blob(rt, &this)?;
    let state = blob(&this);
    let blob_len = length_of(handle);
    let overflow = |rt: &mut Rt| rt.raise(Exc::OverflowError, "seek offset results in overflow");
    match origin {
        libc::SEEK_SET => {}
        libc::SEEK_CUR => {
            offset = offset
                .checked_add(state.offset.get())
                .ok_or_else(|| overflow(rt))?;
        }
        libc::SEEK_END => {
            offset = offset.checked_add(blob_len).ok_or_else(|| overflow(rt))?;
        }
        _ => {
            return Err(rt.raise(
                Exc::ValueError,
                "'origin' should be os.SEEK_SET, os.SEEK_CUR, or os.SEEK_END",
            ));
        }
    }
    if offset < 0 || offset > blob_len {
        return Err(rt.raise(Exc::ValueError, "offset out of blob range"));
    }
    state.offset.set(offset);
    Ok(Value::NONE)
}

/// `Blob.tell()`.
fn tell(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_blob(rt, &this)?;
    int::from_i64(rt, i64::from(blob(&this).offset.get()))
}

/// `Blob.__enter__()`.
fn enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_blob(rt, &this)?;
    Ok(this)
}

/// `Blob.__exit__(type, val, tb, /)`.
fn exit(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    check_blob(rt, &this)?;
    blob(&this).close();
    Ok(Value::FALSE)
}

/// `Blob.__len__`.
fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let handle = check_blob(rt, &this)?;
    int::from_i64(rt, i64::from(length_of(handle)))
}

/// `PyIndex_Check`.
fn is_index(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || value.is_bigint() || rt.type_of(value).slot(Slot::Index).is_some()
}

/// `get_subscript_index`.
fn subscript_index(rt: &mut Rt, handle: *mut BlobHandle, item: Value) -> PyResult<usize> {
    let mut index = number::index_isize(rt, item, Some(Exc::IndexError))?;
    let blob_len = length_of(handle) as isize;
    if index < 0 {
        index += blob_len;
    }
    if index < 0 || index >= blob_len {
        return Err(rt.raise(Exc::IndexError, "Blob index out of range"));
    }
    Ok(index as usize)
}

/// `get_slice_info`: start, stop, step and the selection length.
fn slice_info(
    rt: &mut Rt,
    handle: *mut BlobHandle,
    item: Gc<slice::Slice>,
) -> PyResult<(isize, isize, isize, usize)> {
    let (start, stop, step) = slice::unpack(rt, item)?;
    Ok(slice::normalize(
        start,
        stop,
        step,
        length_of(handle) as usize,
    ))
}

/// `Blob.__getitem__`.
fn subscript(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let handle = check_blob(rt, &this)?;
    if is_index(rt, item) {
        let index = subscript_index(rt, handle, item)?;
        let data = inner_read(rt, handle, 1, index)?;
        return int::from_i64(rt, i64::from(data[0]));
    }
    if let Some(item) = Gc::<slice::Slice>::downcast(item) {
        let (start, stop, step, len) = slice_info(rt, handle, item)?;
        if len == 0 {
            return bytes::from_bytes(rt, &[]);
        }
        if step < 0 {
            return Err(rt.raise(
                Exc::ValueError,
                "Blob doesn't support slices with a negative step",
            ));
        }
        if step == 1 {
            let data = inner_read(rt, handle, len, start as usize)?;
            return bytes::from_bytes(rt, &data);
        }
        let data = inner_read(rt, handle, (stop - start) as usize, start as usize)?;
        let picked: Vec<u8> = data
            .iter()
            .step_by(step as usize)
            .take(len)
            .copied()
            .collect();
        return bytes::from_bytes(rt, &picked);
    }
    Err(rt.raise(Exc::TypeError, "Blob indices must be integers"))
}

/// `ass_subscript_index`.
fn assign_index(rt: &mut Rt, handle: *mut BlobHandle, item: Value, value: Value) -> PyResult<()> {
    if !rt.has_type_flags(value, objects::TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "'{}' object cannot be interpreted as an integer",
                rt.type_name(value)
            ),
        ));
    }
    let index = subscript_index(rt, handle, item)?;
    let exact = int::to_exact(rt, value)?;
    let Some(byte) = int::to_i64(exact).and_then(|value| u8::try_from(value).ok()) else {
        return Err(rt.raise(Exc::ValueError, "byte must be in range(0, 256)"));
    };
    inner_write(rt, handle, &[byte], index)
}

/// `ass_subscript_slice`.
fn assign_slice(
    rt: &mut Rt,
    handle: *mut BlobHandle,
    item: Gc<slice::Slice>,
    value: Value,
) -> PyResult<()> {
    let (start, stop, step, len) = slice_info(rt, handle, item)?;
    let data = with_simple_buffer(rt, value, <[u8]>::to_vec)?;
    if data.len() != len {
        return Err(rt.raise(Exc::IndexError, "Blob slice assignment is wrong size"));
    }
    if len == 0 {
        return Ok(());
    }
    if step < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            "Blob doesn't support slices with a negative step",
        ));
    }
    if step == 1 {
        return inner_write(rt, handle, &data, start as usize);
    }
    // Read the affected region, patch it and write it back.
    let length = stop - start;
    if length <= 0 {
        // start > stop for a negative step; see gh-150449.
        return Err(rt.raise(Exc::ValueError, "size must be >= 0"));
    }
    let mut region = inner_read(rt, handle, length as usize, start as usize)?;
    for (index, &byte) in data.iter().enumerate() {
        region[index * step as usize] = byte;
    }
    inner_write(rt, handle, &region, start as usize)
}

/// `Blob.__setitem__`.
fn assign(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let (item, value) = (args[0], args[1]);
    let handle = check_blob(rt, &this)?;
    if is_index(rt, item) {
        assign_index(rt, handle, item, value)?;
    } else if let Some(item) = Gc::<slice::Slice>::downcast(item) {
        assign_slice(rt, handle, item, value)?;
    } else {
        return Err(rt.raise(Exc::TypeError, "Blob indices must be integers"));
    }
    Ok(Value::NONE)
}

/// `Blob.__delitem__`: always refused.
fn delete(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    check_blob(rt, &this)?;
    let message = if is_index(rt, item) {
        "Blob doesn't support item deletion"
    } else if Gc::<slice::Slice>::downcast(item).is_some() {
        "Blob doesn't support slice deletion"
    } else {
        "Blob indices must be integers"
    };
    Err(rt.raise(Exc::TypeError, message))
}

/// The namespace of `Blob`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::method("close", NativeFn::NoArgs(close_method)).with_doc(docs::BLOB_CLOSE),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter)).with_doc(docs::BLOB_ENTER),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: exit,
        },
    )
    .with_doc(docs::BLOB_EXIT),
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: read,
        },
    )
    .with_doc(docs::BLOB_READ),
    MethodDef::method(
        "seek",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: seek,
        },
    )
    .with_doc(docs::BLOB_SEEK),
    MethodDef::method("tell", NativeFn::NoArgs(tell)).with_doc(docs::BLOB_TELL),
    MethodDef::method("write", NativeFn::OneArg(write)).with_doc(docs::BLOB_WRITE),
    MethodDef::method("__len__", NativeFn::NoArgs(length)),
    MethodDef::method("__getitem__", NativeFn::OneArg(subscript)),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: assign,
        },
    ),
    MethodDef::method("__delitem__", NativeFn::OneArg(delete)),
];

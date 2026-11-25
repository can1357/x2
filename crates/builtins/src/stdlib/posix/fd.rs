//! Typed descriptor operations shared by `posix` and `_io`.

use super::*;
use crate::stdlib::release;
use core::mem::MaybeUninit;
use objects::attribute;
use std::ffi::c_int;

/// Resolves the filesystem protocol without opening a descriptor.
pub fn path_value(rt: &mut Rt, value: Value) -> PyResult<Value> {
    fspath_value(rt, value)
}

/// Converts a native C-int descriptor argument.
pub fn descriptor(rt: &mut Rt, value: Value) -> PyResult<i32> {
    super::fd(rt, value)
}

/// Raises the platform-selected `OSError` subclass with an optional filename.
pub fn raise_errno(rt: &mut Rt, errno: i32, filename: Value) -> Raised {
    os_error(rt, errno, filename, Value::NONE)
}

/// Opens a non-inheritable descriptor using a filesystem path.
pub fn open(rt: &mut Rt, value: Value, flags: i32, mode: libc::mode_t) -> PyResult<i32> {
    let path = path(rt, value, "open", PathKind::Plain)?;
    open_path(rt, &path, flags, mode, libc::AT_FDCWD)
}

/// Opens a converted path while preserving the Python wrapper's conversion order, with the
/// GIL released and `EINTR` retried after signal handlers (CPython's `_Py_open`).
pub(super) fn open_path(
    rt: &mut Rt,
    value: &Path,
    flags: i32,
    mode: libc::mode_t,
    directory: i32,
) -> PyResult<i32> {
    let resolved = resolve_at(rt, &value.c, directory);
    let name: &CStr = resolved.as_ref();
    let opened = release::syscall(rt, || {
        // SAFETY: the pathname is terminated, and mode is promoted for the C variadic ABI.
        release::check(unsafe {
            libc::openat(
                directory,
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
                libc::c_uint::from(mode),
            )
        })
    })?;
    opened.map_err(|errno| os_error(rt, errno, value.value, Value::NONE))
}

/// Closes a descriptor without retrying an interrupted close on a potentially reused fd.
pub fn close_raw(descriptor: i32) -> Result<(), i32> {
    // SAFETY: close validates this scalar descriptor in the operating system.
    if unsafe { libc::close(descriptor) } == 0 {
        Ok(())
    } else {
        Err(errno())
    }
}

/// Closes a descriptor with the GIL released (closing a socket or a pipe may block), translating
/// the OS error into a Python exception.
pub fn close(rt: &mut Rt, descriptor: i32) -> PyResult<()> {
    release::released(rt, || close_raw(descriptor))
        .map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))
}

/// Reads once into writable initialized storage with the GIL released, retrying `EINTR` after
/// signal handlers (CPython's `_Py_read`); `Ok(Err(errno))` reports the failure.
pub fn read(rt: &mut Rt, descriptor: i32, output: &mut [u8]) -> PyResult<Result<usize, i32>> {
    // SAFETY: MaybeUninit<u8> has the same layout as u8; all bytes are already initialized,
    // and read_uninit writes only within this exclusive span.
    let output =
        unsafe { core::slice::from_raw_parts_mut(output.as_mut_ptr().cast(), output.len()) };
    read_uninit(rt, descriptor, output)
}

/// On an interruptible thread with a blocking descriptor, waits in `poll([fd, wake_fd])`
/// before calling `read`/`write` so `_x2.interrupt` wakes blocking pipe/stream I/O.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn wait_descriptor_if_interruptible(rt: &mut Rt, descriptor: i32, events: i16) -> PyResult<()> {
    if descriptor < 0 {
        return Ok(());
    }
    let Some(signal) = release::interrupt_signal(rt) else {
        return Ok(());
    };
    // SAFETY: scalar fcntl query on descriptor.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags >= 0 && flags & libc::O_NONBLOCK == 0 {
        let _ = release::poll_fd_interruptible(rt, descriptor, events, None, &signal)?;
    }
    Ok(())
}

/// [`read`] into spare capacity; only the returned prefix becomes initialized.
pub fn read_uninit(
    rt: &mut Rt,
    descriptor: i32,
    output: &mut [MaybeUninit<u8>],
) -> PyResult<Result<usize, i32>> {
    #[cfg(all(unix, not(target_os = "emscripten")))]
    if !output.is_empty() {
        wait_descriptor_if_interruptible(rt, descriptor, libc::POLLIN)?;
    }
    release::syscall(rt, || {
        // SAFETY: the exclusive span is writable for exactly its length; read does not
        // inspect uninitialized output and returns the size of its initialized prefix.
        release::check_size(unsafe {
            libc::read(descriptor, output.as_mut_ptr().cast(), output.len())
        })
    })
}

/// Writes once with the GIL released, retrying `EINTR` after signal handlers (CPython's
/// `_Py_write`); `Ok(Err(errno))` reports the failure. `data` is Rust-owned, an immutable
/// payload or pinned ([`release::HeldBytes`]).
pub fn write(rt: &mut Rt, descriptor: i32, data: &[u8]) -> PyResult<Result<usize, i32>> {
    #[cfg(all(unix, not(target_os = "emscripten")))]
    if !data.is_empty() {
        wait_descriptor_if_interruptible(rt, descriptor, libc::POLLOUT)?;
    }
    release::syscall(rt, || {
        // SAFETY: the input remains readable for its advertised length throughout write.
        release::check_size(unsafe { libc::write(descriptor, data.as_ptr().cast(), data.len()) })
    })
}

/// Seeks without allocating, for capability probes and append positioning.
pub fn seek_raw(descriptor: i32, offset: i64, whence: i32) -> Result<i64, i32> {
    // SAFETY: lseek consumes only scalar arguments, validated by the operating system.
    let position = unsafe { libc::lseek(descriptor, offset as libc::off_t, whence) };
    if position == -1 {
        Err(errno())
    } else {
        Ok(position as i64)
    }
}

/// Seeks a descriptor and returns its absolute byte position.
pub fn seek(rt: &mut Rt, descriptor: i32, offset: i64, whence: i32) -> PyResult<i64> {
    seek_raw(descriptor, offset, whence)
        .map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))
}

/// Truncates a descriptor to the requested byte length, with the GIL released.
pub fn truncate(rt: &mut Rt, descriptor: i32, length: i64) -> PyResult<()> {
    let done = release::syscall(rt, || {
        // SAFETY: ftruncate consumes scalar arguments and validates them in the kernel.
        release::check(unsafe { libc::ftruncate(descriptor, length as libc::off_t) })
    })?;
    match done {
        Ok(_) => Ok(()),
        Err(errno) => Err(os_error(rt, errno, Value::NONE, Value::NONE)),
    }
}

/// Returns descriptor metadata without allocating Python objects; `fstat` runs with the GIL
/// released, as in CPython.
pub fn metadata(rt: &mut Rt, descriptor: i32) -> PyResult<libc::stat> {
    let found = release::syscall(rt, || {
        let mut value = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: value is aligned writable storage for one stat structure.
        release::check(unsafe { libc::fstat(descriptor, value.as_mut_ptr()) })?;
        // SAFETY: a successful fstat initialized the entire structure.
        Ok(unsafe { value.assume_init() })
    })?;
    found.map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))
}

/// Flushes pending descriptor data to its backing device, with the GIL released.
pub fn sync(rt: &mut Rt, descriptor: i32) -> PyResult<()> {
    let done = release::syscall(rt, || {
        // SAFETY: fsync validates the scalar descriptor.
        release::check(unsafe { libc::fsync(descriptor) })
    })?;
    match done {
        Ok(_) => Ok(()),
        Err(errno) => Err(os_error(rt, errno, Value::NONE, Value::NONE)),
    }
}

/// Reports whether a standard descriptor is present before constructing its Python stream.
pub fn is_valid(descriptor: i32) -> bool {
    // SAFETY: F_GETFD validates this scalar descriptor and has no variadic operand.
    unsafe { libc::fcntl(descriptor, libc::F_GETFD) >= 0 }
}

/// Reports whether a descriptor refers to a terminal.
pub fn isatty(descriptor: i32) -> bool {
    // SAFETY: isatty accepts any scalar descriptor and never dereferences caller memory.
    unsafe { libc::isatty(descriptor) != 0 }
}

/// Marks an owned descriptor close-on-exec, including descriptors returned by an opener.
pub fn set_cloexec(rt: &mut Rt, descriptor: i32) -> PyResult<()> {
    // SAFETY: F_GETFD has no variadic operand; the OS validates descriptor.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    // SAFETY: F_SETFD consumes this scalar flags argument.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    Ok(())
}

fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// True for `int` and its subclasses (`PyLong_Check`).
fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

fn too_large_for_int(rt: &mut Rt) -> Raised {
    rt.raise(
        Exc::OverflowError,
        "Python int too large to convert to C int",
    )
}

/// `PyObject_AsFileDescriptor`: an int, or the int an object's `fileno()` returns.
pub(crate) fn file_descriptor(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    let number = if is_int(rt, value) {
        if value.is_bool() {
            // SAFETY: native functions run on the runtime embedded in a `VmThread`.
            let vm = unsafe { VmThread::from_rt(rt) };
            let category = vm.rt.ty(objects::BuiltinType::RuntimeWarning).value(&vm.rt);
            vm.warn(category, "bool is used as a file descriptor", 1)?;
        }
        value
    } else {
        let name = intern::intern_static(rt, "fileno")?;
        let Some(method) = attribute::getattr_opt(rt, value, name)? else {
            return Err(rt.raise(
                Exc::TypeError,
                "argument must be an int, or have a fileno() method.",
            ));
        };
        let result = call::call(rt, method, &[], Value::NONE)?;
        if !is_int(rt, result) {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{}.fileno() must return an int, not {}",
                    rt.type_name(value),
                    rt.type_name(result)
                ),
            ));
        }
        result
    };
    let fd = int::to_i64(number)
        .and_then(|fd| c_int::try_from(fd).ok())
        .ok_or_else(|| too_large_for_int(rt))?;
    if fd < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("file descriptor cannot be a negative integer ({fd})"),
        ));
    }
    Ok(fd)
}

/// `PyUnicode_FSConverter`: str (filesystem encoding), bytes or `os.PathLike` to a C string.
#[cfg(not(target_os = "emscripten"))]
pub(crate) fn fs_path(rt: &mut Rt, value: Value) -> PyResult<CString> {
    let path = path_value(rt, value)?;
    let data = if let Some(text) = Gc::<string::Str>::downcast(path) {
        let errors = intern::intern_static(rt, "surrogateescape")?;
        string::encode(rt, text, Value::MISSING, errors)?
    } else {
        bytes::as_vec(path).ok_or_else(|| crate::stdlib::clinic::internal(rt, "fspath result"))?
    };
    CString::new(data).map_err(|_| rt.raise(Exc::ValueError, "embedded null byte"))
}

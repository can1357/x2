//! Typed descriptor operations shared by `posix` and `_io`.

use super::*;
use core::mem::MaybeUninit;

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

/// Opens a converted path while preserving the Python wrapper's conversion order.
pub(super) fn open_path(
    rt: &mut Rt,
    value: &Path,
    flags: i32,
    mode: libc::mode_t,
    directory: i32,
) -> PyResult<i32> {
    loop {
        // SAFETY: the pathname is terminated, and mode is promoted for the C variadic ABI.
        let descriptor = unsafe {
            libc::openat(
                directory,
                value.c.as_ptr(),
                flags | libc::O_CLOEXEC,
                libc::c_uint::from(mode),
            )
        };
        if descriptor >= 0 {
            return Ok(descriptor);
        }
        let errno = errno();
        if errno != libc::EINTR {
            return Err(os_error(rt, errno, value.value, Value::NONE));
        }
    }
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

/// Closes a descriptor, translating the OS error into a Python exception.
pub fn close(rt: &mut Rt, descriptor: i32) -> PyResult<()> {
    close_raw(descriptor).map_err(|errno| os_error(rt, errno, Value::NONE, Value::NONE))
}

/// Reads once into writable initialized storage, retrying EINTR.
pub fn read(descriptor: i32, output: &mut [u8]) -> Result<usize, i32> {
    // SAFETY: MaybeUninit<u8> has the same layout as u8; all bytes are already initialized,
    // and read_uninit writes only within this exclusive span.
    let output =
        unsafe { core::slice::from_raw_parts_mut(output.as_mut_ptr().cast(), output.len()) };
    read_uninit(descriptor, output)
}

/// Reads once into spare capacity; only the returned prefix becomes initialized.
pub fn read_uninit(descriptor: i32, output: &mut [MaybeUninit<u8>]) -> Result<usize, i32> {
    loop {
        // SAFETY: the exclusive span is writable for exactly its length; read does not
        // inspect uninitialized output and returns the size of its initialized prefix.
        let count = unsafe { libc::read(descriptor, output.as_mut_ptr().cast(), output.len()) };
        if count >= 0 {
            return Ok(count as usize);
        }
        let errno = errno();
        if errno != libc::EINTR {
            return Err(errno);
        }
    }
}

/// Writes once from immutable borrowed storage, retrying EINTR.
pub fn write(descriptor: i32, data: &[u8]) -> Result<usize, i32> {
    loop {
        // SAFETY: the input remains readable for its advertised length throughout write.
        let count = unsafe { libc::write(descriptor, data.as_ptr().cast(), data.len()) };
        if count >= 0 {
            return Ok(count as usize);
        }
        let errno = errno();
        if errno != libc::EINTR {
            return Err(errno);
        }
    }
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

/// Truncates a descriptor to the requested byte length.
pub fn truncate(rt: &mut Rt, descriptor: i32, length: i64) -> PyResult<()> {
    loop {
        // SAFETY: ftruncate consumes scalar arguments and validates them in the kernel.
        if unsafe { libc::ftruncate(descriptor, length as libc::off_t) } == 0 {
            return Ok(());
        }
        let errno = errno();
        if errno != libc::EINTR {
            return Err(os_error(rt, errno, Value::NONE, Value::NONE));
        }
    }
}

/// Returns descriptor metadata without allocating Python objects.
pub fn metadata(rt: &mut Rt, descriptor: i32) -> PyResult<libc::stat> {
    loop {
        let mut value = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: value is aligned writable storage for one stat structure.
        if unsafe { libc::fstat(descriptor, value.as_mut_ptr()) } == 0 {
            // SAFETY: successful fstat initialized the entire structure.
            return Ok(unsafe { value.assume_init() });
        }
        let errno = errno();
        if errno != libc::EINTR {
            return Err(os_error(rt, errno, Value::NONE, Value::NONE));
        }
    }
}

/// Flushes pending descriptor data to its backing device.
pub fn sync(rt: &mut Rt, descriptor: i32) -> PyResult<()> {
    loop {
        // SAFETY: fsync validates the scalar descriptor.
        if unsafe { libc::fsync(descriptor) } == 0 {
            return Ok(());
        }
        let errno = errno();
        if errno != libc::EINTR {
            return Err(os_error(rt, errno, Value::NONE, Value::NONE));
        }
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

//! Filesystem path operations, descriptor-relative mutations and nanosecond timestamps.
//! Mutation audits use converted paths and CPython's platform-independent dir-fd sentinel.

use super::descriptors::released_status;
use super::*;
use crate::stdlib::release;

/// Installs the path-based filesystem operations.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

/// Queries the OS process's current working directory (`libc::getcwd`).
pub(super) fn process_cwd(rt: &mut Rt) -> PyResult<Vec<u8>> {
    let mut buffer = vec![0u8; 1024];
    loop {
        // SAFETY: the buffer is writable for its entire advertised length.
        let result = unsafe { libc::getcwd(buffer.as_mut_ptr().cast(), buffer.len()) };
        if !result.is_null() {
            // SAFETY: successful getcwd NUL-terminates the buffer.
            let length = unsafe { CStr::from_ptr(result) }.to_bytes().len();
            buffer.truncate(length);
            return Ok(buffer);
        }
        let errno = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if errno != libc::ERANGE {
            return Err(os_error(rt, errno, Value::NONE, Value::NONE));
        }
        let length = buffer
            .len()
            .checked_mul(2)
            .ok_or_else(|| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
        buffer.resize(length, 0);
    }
}

/// Validates that `candidate` (absolute or relative to process cwd) is an existing,
/// searchable directory and returns its canonical absolute path bytes (ADR 0207).
pub(super) fn validate_directory(
    rt: &mut Rt,
    candidate: &CStr,
    filename: Value,
) -> PyResult<Vec<u8>> {
    let mut stat = core::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `candidate` is NUL-terminated and `stat` is writable storage.
    if unsafe { libc::stat(candidate.as_ptr(), stat.as_mut_ptr()) } < 0 {
        return Err(last_error(rt, filename, Value::NONE));
    }
    // SAFETY: `stat` succeeded and initialized the structure.
    let stat = unsafe { stat.assume_init() };
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::useless_conversion, reason = "`mode_t` is `u16` on macOS")
    )]
    let mode = u32::from(stat.st_mode);
    if mode & u32::from(libc::S_IFMT) != u32::from(libc::S_IFDIR) {
        return Err(os_error(rt, libc::ENOTDIR, filename, Value::NONE));
    }
    // SAFETY: `candidate` is NUL-terminated.
    if unsafe { libc::access(candidate.as_ptr(), libc::X_OK) } < 0 {
        return Err(last_error(rt, filename, Value::NONE));
    }
    // Canonicalize so `os.getcwd()`, `Path('.').resolve()` and child `pwd` agree.
    // SAFETY: `realpath(path, NULL)` allocates a NUL-terminated buffer freed with `free`.
    let real = unsafe { libc::realpath(candidate.as_ptr(), core::ptr::null_mut()) };
    if !real.is_null() {
        // SAFETY: `real` is a live NUL-terminated C string from `realpath`.
        let out = unsafe { CStr::from_ptr(real) }.to_bytes().to_vec();
        // SAFETY: `real` was allocated by libc `realpath` with a NULL destination.
        unsafe { libc::free(real.cast()) };
        return Ok(out);
    }
    // Fallback if a parent component is execute-only (unreadable by `realpath`): normalize
    // lexically against process cwd if still relative.
    let raw = candidate.to_bytes();
    let absolute = if raw.starts_with(b"/") {
        raw.to_vec()
    } else {
        let mut base = process_cwd(rt)?;
        if base != b"/" {
            base.push(b'/');
        }
        base.extend_from_slice(raw);
        base
    };
    Ok(normalize_absolute_bytes(&absolute))
}

/// Lexically normalizes an absolute POSIX path (`/`-rooted, collapsing `.` and `..`).
fn normalize_absolute_bytes(path: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|&b| b == b'/') {
        if part.is_empty() || part == b"." {
            continue;
        }
        if part == b".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        return b"/".to_vec();
    }
    let mut out = Vec::with_capacity(path.len());
    for part in parts {
        out.push(b'/');
        out.extend_from_slice(part);
    }
    out
}

/// Resolves an open directory descriptor `descriptor` to its canonical path and installs it
/// as this interpreter's private cwd without calling `libc::fchdir` (ADR 0207).
fn fchdir_private(rt: &mut Rt, descriptor: i32, filename: Value) -> PyResult<Value> {
    let mut stat = core::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `stat` is writable storage; `fstat` validates the descriptor.
    if unsafe { libc::fstat(descriptor, stat.as_mut_ptr()) } < 0 {
        return Err(last_error(rt, filename, Value::NONE));
    }
    // SAFETY: `fstat` succeeded.
    let stat = unsafe { stat.assume_init() };
    #[cfg_attr(
        target_os = "linux",
        expect(clippy::useless_conversion, reason = "`mode_t` is `u16` on macOS")
    )]
    let mode = u32::from(stat.st_mode);
    if mode & u32::from(libc::S_IFMT) != u32::from(libc::S_IFDIR) {
        return Err(os_error(rt, libc::ENOTDIR, filename, Value::NONE));
    }
    let path_bytes = fd_path(rt, descriptor, filename)?;
    let value = bytes::from_bytes(rt, &path_bytes)?;
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    unsafe { VmThread::from_rt(rt) }.set_private_cwd(value);
    Ok(Value::NONE)
}

#[cfg(target_os = "macos")]
fn fd_path(rt: &mut Rt, descriptor: i32, filename: Value) -> PyResult<Vec<u8>> {
    let mut buf = vec![0_u8; libc::MAXPATHLEN as usize];
    // SAFETY: `F_GETPATH` writes a NUL-terminated path into a `MAXPATHLEN`-byte buffer.
    if unsafe { libc::fcntl(descriptor, libc::F_GETPATH, buf.as_mut_ptr()) } < 0 {
        return Err(last_error(rt, filename, Value::NONE));
    }
    // SAFETY: `F_GETPATH` NUL-terminated `buf`.
    let len = unsafe { CStr::from_ptr(buf.as_ptr().cast()) }.to_bytes().len();
    buf.truncate(len);
    Ok(buf)
}

#[cfg(target_os = "linux")]
fn fd_path(rt: &mut Rt, descriptor: i32, filename: Value) -> PyResult<Vec<u8>> {
    let link = CString::new(format!("/proc/self/fd/{descriptor}")).expect("ascii path");
    let mut buf = vec![0_u8; 256];
    loop {
        // SAFETY: `buf` is writable for `buf.len()` bytes and `link` is NUL-terminated.
        let len = unsafe { libc::readlink(link.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if len < 0 {
            return Err(last_error(rt, filename, Value::NONE));
        }
        if (len as usize) < buf.len() {
            buf.truncate(len as usize);
            return Ok(buf);
        }
        let next = buf
            .len()
            .checked_mul(2)
            .ok_or_else(|| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
        buf.resize(next, 0);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn fd_path(rt: &mut Rt, _descriptor: i32, filename: Value) -> PyResult<Vec<u8>> {
    Err(os_error(rt, libc::ENOSYS, filename, Value::NONE))
}

fn cwd(rt: &mut Rt) -> PyResult<Vec<u8>> {
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    if let Some(private) = unsafe { VmThread::from_rt(rt) }.private_cwd() {
        return Ok(bytes::as_bytes(&private).to_vec());
    }
    process_cwd(rt)
}

fn getcwd(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let data = cwd(rt)?;
    decode_path(rt, &data)
}

fn getcwdb(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let data = cwd(rt)?;
    bytes::from_bytes(rt, &data)
}

// CPython reports its default directory as -1, including an explicit AT_FDCWD.
fn audit_directory(directory: libc::c_int) -> Value {
    Value::int(i64::from(if directory == libc::AT_FDCWD {
        -1
    } else {
        directory
    }))
    .expect("directory descriptor")
}

fn chdir(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "chdir", args, names, ["path"], 1, 1)?;
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    let has_private = unsafe { VmThread::from_rt(rt) }.private_cwd().is_some();
    if !is_path(rt, value) && has_index(rt, value) {
        let descriptor = path_descriptor(rt, value)?;
        audit(rt, "os.chdir", &[value])?;
        if has_private {
            return fchdir_private(rt, descriptor, value);
        }
        // SAFETY: fchdir validates its integer argument (-1 included, as in CPython 3.15).
        let result = unsafe { libc::fchdir(descriptor) };
        return status(rt, result, value, Value::NONE);
    }
    let value = path(rt, value, "chdir", PathKind::Descriptor)?;
    audit(rt, "os.chdir", &[value.value])?;
    if has_private {
        let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD).into_owned();
        let canonical = validate_directory(rt, &resolved, value.value)?;
        let stored = bytes::from_bytes(rt, &canonical)?;
        // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
        unsafe { VmThread::from_rt(rt) }.set_private_cwd(stored);
        return Ok(Value::NONE);
    }
    // SAFETY: the C path is valid and NUL-terminated for the duration of the call.
    let result = unsafe { libc::chdir(value.c.as_ptr()) };
    status(rt, result, value.value, Value::NONE)
}

fn fchdir(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "fchdir", args, names, ["fd"], 1, 1)?;
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, value)?;
    audit(
        rt,
        "os.chdir",
        &[Value::int(i64::from(descriptor)).expect("descriptor")],
    )?;
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    if unsafe { VmThread::from_rt(rt) }.private_cwd().is_some() {
        return fchdir_private(rt, descriptor, Value::NONE);
    }
    // SAFETY: fchdir only reads the descriptor integer.
    let result = unsafe { libc::fchdir(descriptor) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn mkdir(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, mode, directory] =
        bind(rt, "mkdir", args, names, ["path", "mode", "dir_fd"], 1, 2)?;
    let value = path(rt, value, "mkdir", PathKind::Plain)?;
    let mode = fd(rt, default(mode, Value::int(0o777).expect("mode")))?;
    let directory = dir_fd(rt, directory)?;
    audit(
        rt,
        "os.mkdir",
        &[
            value.value,
            Value::int(i64::from(mode)).expect("mode"),
            audit_directory(directory),
        ],
    )?;
    let resolved = resolve_at(rt, &value.c, directory);
    let name: &CStr = resolved.as_ref();
    // The directory mutations below run with the GIL released, as in CPython (no `EINTR`
    // retry).
    let result = release::released(rt, || {
        // SAFETY: mkdirat consumes a valid C string and integer arguments.
        release::check(unsafe { libc::mkdirat(directory, name.as_ptr(), mode as libc::mode_t) })
    });
    released_status(rt, result, value.value, Value::NONE)
}

fn delete(
    rt: &mut Rt,
    args: &[Value],
    names: Value,
    function: &str,
    flags: i32,
) -> PyResult<Value> {
    let [value, directory] = bind(rt, function, args, names, ["path", "dir_fd"], 1, 1)?;
    let value = path(rt, value, function, PathKind::Plain)?;
    let directory = dir_fd(rt, directory)?;
    audit(
        rt,
        if flags == libc::AT_REMOVEDIR {
            "os.rmdir"
        } else {
            "os.remove"
        },
        &[value.value, audit_directory(directory)],
    )?;
    let resolved = resolve_at(rt, &value.c, directory);
    let name: &CStr = resolved.as_ref();
    let result = release::released(rt, || {
        // SAFETY: unlinkat consumes a NUL-terminated path; flags are one of its defined modes.
        release::check(unsafe { libc::unlinkat(directory, name.as_ptr(), flags) })
    });
    released_status(rt, result, value.value, Value::NONE)
}

fn unlink(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    delete(rt, args, names, "unlink", 0)
}

fn remove(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    delete(rt, args, names, "remove", 0)
}

fn rmdir(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    delete(rt, args, names, "rmdir", libc::AT_REMOVEDIR)
}

fn move_path(rt: &mut Rt, args: &[Value], names: Value, function: &str) -> PyResult<Value> {
    let [source, destination, source_directory, destination_directory] = bind(
        rt,
        function,
        args,
        names,
        ["src", "dst", "src_dir_fd", "dst_dir_fd"],
        2,
        2,
    )?;
    let source = path_named(rt, source, function, "src", PathKind::Plain)?;
    let destination = path_named(rt, destination, function, "dst", PathKind::Plain)?;
    let source_directory = dir_fd(rt, source_directory)?;
    let destination_directory = dir_fd(rt, destination_directory)?;
    audit(
        rt,
        "os.rename",
        &[
            source.value,
            destination.value,
            audit_directory(source_directory),
            audit_directory(destination_directory),
        ],
    )?;
    let resolved_source = resolve_at(rt, &source.c, source_directory);
    let resolved_destination = resolve_at(rt, &destination.c, destination_directory);
    let (source_name, destination_name): (&CStr, &CStr) =
        (resolved_source.as_ref(), resolved_destination.as_ref());
    let result = release::released(rt, || {
        // SAFETY: both C strings live through renameat and the kernel validates descriptors.
        release::check(unsafe {
            libc::renameat(
                source_directory,
                source_name.as_ptr(),
                destination_directory,
                destination_name.as_ptr(),
            )
        })
    });
    released_status(rt, result, source.value, destination.value)
}

fn rename(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    move_path(rt, args, names, "rename")
}

fn replace(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    move_path(rt, args, names, "replace")
}

fn access(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, mode, directory, effective, follow] = bind(
        rt,
        "access",
        args,
        names,
        ["path", "mode", "dir_fd", "effective_ids", "follow_symlinks"],
        2,
        2,
    )?;
    let value = path(rt, value, "access", PathKind::Plain)?;
    let mode = fd(rt, mode)?;
    let directory = dir_fd(rt, directory)?;
    let effective = number::truthy(rt, default(effective, Value::FALSE))?;
    let follow = number::truthy(rt, default(follow, Value::TRUE))?;
    let flags = if effective { libc::AT_EACCESS } else { 0 }
        | if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    let resolved = resolve_at(rt, &value.c, directory);
    // SAFETY: faccessat consumes valid scalar arguments and a terminated path.
    let result = unsafe { libc::faccessat(directory, resolved.as_ptr(), mode, flags) };
    Ok(boolean(result == 0))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Symlinks {
    Follow,
    Preserve,
}

fn chmod_at(directory: i32, pathname: &CStr, mode: libc::mode_t, symlinks: Symlinks) -> i32 {
    let pathname = pathname.as_ptr();
    #[cfg(target_os = "macos")]
    if symlinks == Symlinks::Preserve && directory == libc::AT_FDCWD {
        // SAFETY: the pathname is a live terminated string.
        return unsafe { libc::lchmod(pathname, mode) };
    }
    let flags = if symlinks == Symlinks::Follow {
        0
    } else {
        libc::AT_SYMLINK_NOFOLLOW
    };
    // SAFETY: the pathname is a live terminated string.
    unsafe { libc::fchmodat(directory, pathname, mode, flags) }
}

fn chmod(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, mode, directory, follow] = bind(
        rt,
        "chmod",
        args,
        names,
        ["path", "mode", "dir_fd", "follow_symlinks"],
        2,
        2,
    )?;
    let source = path_or_fd(rt, value, "chmod")?;
    let mode = fd(rt, mode)?;
    let directory = dir_fd(rt, directory)?;
    let follow = number::truthy(rt, default(follow, Value::TRUE))?;
    let audit_path = match &source {
        PathOrFd::Path(value) => value.value,
        PathOrFd::Descriptor(_, value) => *value,
    };
    audit(
        rt,
        "os.chmod",
        &[
            audit_path,
            Value::int(i64::from(mode)).expect("mode"),
            audit_directory(directory),
        ],
    )?;
    let mode = mode as libc::mode_t;
    let symlinks = if follow {
        Symlinks::Follow
    } else {
        Symlinks::Preserve
    };
    if let PathOrFd::Descriptor(descriptor, value) = source {
        // SAFETY: fchmod consumes only scalar arguments.
        let result = unsafe { libc::fchmod(descriptor, mode) };
        return status(rt, result, value, Value::NONE);
    }
    let PathOrFd::Path(value) = source else {
        unreachable!("descriptor returned above")
    };
    let resolved = resolve_at(rt, &value.c, directory);
    let result = chmod_at(directory, resolved.as_ref(), mode, symlinks);
    if result < 0 {
        let errno = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if !follow && (errno == libc::ENOTSUP || errno == libc::EOPNOTSUPP) {
            if directory != libc::AT_FDCWD {
                return Err(rt.raise(
                    Exc::ValueError,
                    "chmod: cannot use dir_fd and follow_symlinks together",
                ));
            }
            #[cfg(not(target_os = "macos"))]
            return Err(rt.raise(
                Exc::NotImplementedError,
                "chmod: follow_symlinks unavailable on this platform",
            ));
        }
        return Err(os_error(rt, errno, value.value, Value::NONE));
    }
    Ok(Value::NONE)
}

fn fchmod(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, mode] = bind(rt, "fchmod", args, names, ["fd", "mode"], 2, 2)?;
    let descriptor = fd(rt, descriptor)?;
    let mode = fd(rt, mode)?;
    audit(
        rt,
        "os.chmod",
        &[
            Value::int(i64::from(descriptor)).expect("descriptor"),
            Value::int(i64::from(mode)).expect("mode"),
            Value::int(-1).expect("directory sentinel"),
        ],
    )?;
    // SAFETY: the kernel validates these integer arguments.
    let result = unsafe { libc::fchmod(descriptor, mode as libc::mode_t) };
    status(rt, result, Value::NONE, Value::NONE)
}

#[cfg(target_os = "macos")]
fn lchmod(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, mode] = bind(rt, "lchmod", args, names, ["path", "mode"], 2, 2)?;
    let value = path(rt, value, "lchmod", PathKind::Plain)?;
    let mode = fd(rt, mode)?;
    audit(
        rt,
        "os.chmod",
        &[
            value.value,
            Value::int(i64::from(mode)).expect("mode"),
            Value::int(-1).expect("directory sentinel"),
        ],
    )?;
    let resolved = resolve_at(rt, &value.c, libc::AT_FDCWD);
    // SAFETY: path is a terminated C string and mode is a scalar bitmask.
    let result = unsafe { libc::lchmod(resolved.as_ptr(), mode as libc::mode_t) };
    status(rt, result, value.value, Value::NONE)
}

fn readlink(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, directory] = bind(rt, "readlink", args, names, ["path", "dir_fd"], 1, 1)?;
    let value = path(rt, value, "readlink", PathKind::Plain)?;
    let directory = dir_fd(rt, directory)?;
    let resolved = resolve_at(rt, &value.c, directory);
    let mut buffer = vec![0u8; 256];
    loop {
        // SAFETY: buffer is writable for its length and path is a C string.
        let length = unsafe {
            libc::readlinkat(
                directory,
                resolved.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if length < 0 {
            return Err(last_error(rt, value.value, Value::NONE));
        }
        if (length as usize) < buffer.len() {
            return path_output(rt, &buffer[..length as usize], &value);
        }
        let length = buffer
            .len()
            .checked_mul(2)
            .ok_or_else(|| rt.raise(Exc::MemoryError, objects::ErrArg::Empty))?;
        buffer.resize(length, 0);
    }
}

fn symlink(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, destination, target_directory, directory] = bind(
        rt,
        "symlink",
        args,
        names,
        ["src", "dst", "target_is_directory", "dir_fd"],
        2,
        3,
    )?;
    let source = path_named(rt, source, "symlink", "src", PathKind::Plain)?;
    let destination = path_named(rt, destination, "symlink", "dst", PathKind::Plain)?;
    if !target_directory.is_missing() {
        number::truthy(rt, target_directory)?;
    }
    let directory = dir_fd(rt, directory)?;
    audit(
        rt,
        "os.symlink",
        &[source.value, destination.value, audit_directory(directory)],
    )?;
    // Only the link's own path (`destination`) resolves against cwd; `source` is stored
    // verbatim in the symlink target.
    let resolved_destination = resolve_at(rt, &destination.c, directory);
    let (source_name, destination_name): (&CStr, &CStr) =
        (&source.c, resolved_destination.as_ref());
    let result = release::released(rt, || {
        // SAFETY: both C strings remain alive and symlinkat copies their bytes.
        release::check(unsafe {
            libc::symlinkat(source_name.as_ptr(), directory, destination_name.as_ptr())
        })
    });
    released_status(rt, result, source.value, destination.value)
}

fn link(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [
        source,
        destination,
        source_directory,
        destination_directory,
        follow,
    ] = bind(
        rt,
        "link",
        args,
        names,
        ["src", "dst", "src_dir_fd", "dst_dir_fd", "follow_symlinks"],
        2,
        2,
    )?;
    let source = path_named(rt, source, "link", "src", PathKind::Plain)?;
    let destination = path_named(rt, destination, "link", "dst", PathKind::Plain)?;
    let source_directory = dir_fd(rt, source_directory)?;
    let destination_directory = dir_fd(rt, destination_directory)?;
    let follow = number::truthy(rt, default(follow, Value::TRUE))?;
    audit(
        rt,
        "os.link",
        &[
            source.value,
            destination.value,
            audit_directory(source_directory),
            audit_directory(destination_directory),
        ],
    )?;
    let flags = if follow { libc::AT_SYMLINK_FOLLOW } else { 0 };
    let resolved_source = resolve_at(rt, &source.c, source_directory);
    let resolved_destination = resolve_at(rt, &destination.c, destination_directory);
    let (source_name, destination_name): (&CStr, &CStr) =
        (resolved_source.as_ref(), resolved_destination.as_ref());
    let result = release::released(rt, || {
        // SAFETY: both paths are valid C strings and all other parameters are scalar.
        release::check(unsafe {
            libc::linkat(
                source_directory,
                source_name.as_ptr(),
                destination_directory,
                destination_name.as_ptr(),
                flags,
            )
        })
    });
    released_status(rt, result, source.value, destination.value)
}

/// `_PyTime_ObjectToTimespec(value, _PyTime_ROUND_FLOOR)`.
fn timestamp(rt: &mut Rt, value: Value) -> PyResult<libc::timespec> {
    let (seconds, nanos) = crate::stdlib::time::object_to_fraction(
        rt,
        value,
        1_000_000_000,
        crate::stdlib::time::Round::Floor,
    )?;
    Ok(libc::timespec {
        tv_sec: seconds as libc::time_t,
        tv_nsec: nanos as libc::c_long,
    })
}

/// CPython's `split_py_long_to_s_and_ns`: `divmod(value, 10**9)` as a timespec.
fn ns_timestamp(rt: &mut Rt, value: Value) -> PyResult<libc::timespec> {
    let billion = Value::int(1_000_000_000).expect("billion");
    let pair = number::binary_op(rt, objects::BinOp::DivMod, value, billion)?;
    let Some(pair) = Gc::<tuple::Tuple>::downcast(pair).filter(|pair| tuple::len(*pair) == 2)
    else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{}.__divmod__() must return a 2-tuple, not {}",
                rt.type_name(value),
                rt.type_name(pair)
            ),
        ));
    };
    let seconds = number::index(rt, tuple::item(pair, 0))?;
    let seconds = int::to_i64(seconds).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "timestamp out of range for platform time_t",
        )
    })?;
    let remainder = number::index(rt, tuple::item(pair, 1))?;
    let remainder = int::to_i64(remainder).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })?;
    Ok(libc::timespec {
        tv_sec: seconds as libc::time_t,
        tv_nsec: remainder as libc::c_long,
    })
}

fn utime(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value, times, ns, directory, follow] = bind(
        rt,
        "utime",
        args,
        names,
        ["path", "times", "ns", "dir_fd", "follow_symlinks"],
        1,
        2,
    )?;
    let source = path_or_fd(rt, value, "utime")?;
    let directory = dir_fd(rt, directory)?;
    let follow = number::truthy(rt, default(follow, Value::TRUE))?;
    let times = default(times, Value::NONE);
    if !ns.is_missing() && !times.is_none() {
        return Err(rt.raise(
            Exc::ValueError,
            "utime: you may specify either 'times' or 'ns' but not both",
        ));
    }
    let mut timestamps = [libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    }; 2];
    let pointer = if !ns.is_missing() || !times.is_none() {
        let source = if ns.is_missing() { times } else { ns };
        let Some(pair) = Gc::<tuple::Tuple>::exact(source).filter(|p| tuple::len(*p) == 2) else {
            return Err(rt.raise(
                Exc::TypeError,
                if ns.is_missing() {
                    "utime: 'times' must be either a tuple of two ints or None"
                } else {
                    "utime: 'ns' must be a tuple of two ints"
                },
            ));
        };
        for (index, target) in timestamps.iter_mut().enumerate() {
            *target = if ns.is_missing() {
                timestamp(rt, tuple::item(pair, index))?
            } else {
                ns_timestamp(rt, tuple::item(pair, index))?
            };
        }
        timestamps.as_ptr()
    } else {
        core::ptr::null()
    };
    if let PathOrFd::Descriptor(..) = &source {
        if directory != libc::AT_FDCWD {
            return Err(rt.raise(
                Exc::ValueError,
                "utime: can't specify dir_fd without matching path",
            ));
        }
        if !follow {
            return Err(rt.raise(
                Exc::ValueError,
                "utime: cannot use fd and follow_symlinks together",
            ));
        }
    }
    let audit_path = match &source {
        PathOrFd::Path(value) => value.value,
        PathOrFd::Descriptor(_, value) => *value,
    };
    audit(
        rt,
        "os.utime",
        &[
            audit_path,
            times,
            default(ns, Value::NONE),
            audit_directory(directory),
        ],
    )?;
    if let PathOrFd::Descriptor(descriptor, value) = source {
        // SAFETY: pointer is null or points to two initialized timespecs.
        let result = unsafe { libc::futimens(descriptor, pointer) };
        return status(rt, result, value, Value::NONE);
    }
    let PathOrFd::Path(value) = source else {
        unreachable!("descriptor returned above")
    };
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    let resolved = resolve_at(rt, &value.c, directory);
    // SAFETY: pointer is null or points to two timespecs; path is a valid C string.
    let result = unsafe { libc::utimensat(directory, resolved.as_ptr(), pointer, flags) };
    status(rt, result, value.value, Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("getcwd", NativeFn::NoArgs(getcwd)),
    MethodDef::method("getcwdb", NativeFn::NoArgs(getcwdb)),
    MethodDef::method("chdir", NativeFn::Keywords(chdir)),
    MethodDef::method("fchdir", NativeFn::Keywords(fchdir)),
    MethodDef::method("mkdir", NativeFn::Keywords(mkdir)),
    MethodDef::method("rmdir", NativeFn::Keywords(rmdir)),
    MethodDef::method("unlink", NativeFn::Keywords(unlink)),
    MethodDef::method("remove", NativeFn::Keywords(remove)),
    MethodDef::method("rename", NativeFn::Keywords(rename)),
    MethodDef::method("replace", NativeFn::Keywords(replace)),
    MethodDef::method("access", NativeFn::Keywords(access)),
    MethodDef::method("chmod", NativeFn::Keywords(chmod)),
    MethodDef::method("fchmod", NativeFn::Keywords(fchmod)),
    #[cfg(target_os = "macos")]
    MethodDef::method("lchmod", NativeFn::Keywords(lchmod)),
    MethodDef::method("readlink", NativeFn::Keywords(readlink)),
    MethodDef::method("symlink", NativeFn::Keywords(symlink)),
    MethodDef::method("link", NativeFn::Keywords(link)),
    MethodDef::method("utime", NativeFn::Keywords(utime)),
];

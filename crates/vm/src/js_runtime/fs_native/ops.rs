//! The operations behind `internal:fs`'s `submit(op, ...args)`.
//!
//! [`parse`] turns the JS arguments into an owned, `Send` [`Request`] on the VM thread;
//! [`Request::execute`] performs the system calls with no VM access, on whichever thread the
//! dispatcher runs it; [`materialize`] turns the `Send` [`Output`] into JS/Python values back
//! on the VM thread, and [`failure`] turns an error into the Python `OSError` (the errno's
//! subclass) that the TypeScript side hands to `uvException`.
//!
//! Descriptor ownership follows Node: `open`'s new descriptor is a [`Descriptor`] until it is
//! materialized, so a dropped (cancelled or failed) result closes it; `close` takes its
//! descriptor; `readAll`, `writeAll` and `stat` only borrow theirs. Every descriptor an
//! operation opens for itself (`rmtree`'s directories, `copyFile`'s files) is owned and closed
//! on every path.
//!
//! Behaviour mirrors the synchronous `node:fs` over Python's `posix`, `shutil` and
//! `posixpath`: descriptors are opened close-on-exec, `EINTR` is retried (PEP 475) and
//! ignored by `close`; `rmtree` is `shutil.rmtree`'s descriptor-based walk, `copyFile` is
//! `shutil.copyfile` (`fcopyfile` on Darwin, `copy_file_range`/`sendfile` on Linux, then a
//! read/write loop), `realpath` is `posixpath.realpath(os.path.abspath(path))` after a `stat`.
//! Paths cross as bytes in Python's file system encoding: UTF-8 with `surrogateescape` on
//! POSIX and `surrogatepass` on Windows (WTF-8), both ways, as `posix`/`nt` do.
//!
//! The VM side (requests, outputs, conversions) is portable. [`Request::execute`] runs the
//! platform module: `unix` below (Darwin and Linux: `*at` calls, `libc::stat`, `DIR`
//! streams) or [`windows`] (Win32 wide-path calls and CRT descriptors). Every error carries a
//! Python errno (`errno` module numbering of the platform) as its raw OS error; Windows codes
//! are mapped at that boundary.

use std::ffi::CString;
use std::io;

use abi::Value;
use libc::c_int;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{BuiltinType, ErrArg, Exc, Gc, PyResult, Raised, Rt, buffer, bytes, exceptions, int, intern, list, tuple};

use crate::js_runtime::{arg, rust_text, type_error};

/// One parsed `submit` call: owned values only, no VM references.
pub(super) enum Request {
    /// `open(path, flags, mode)`: a new descriptor.
    Open { path: CString, flags: c_int, mode: c_int },
    /// `close(fd)`: closes (and so takes) the descriptor.
    Close(c_int),
    /// Full descriptor, bounded range, or one stream pull. A zero offset uses the current position.
    Read { fd: c_int, offset: i64, limit: usize, once: bool },
    /// `copyBytes(source, target, limit)`: bounded transfer between borrowed descriptors.
    CopyBytes { source: c_int, target: c_int, limit: usize },
    /// `writeAll(fd, data)`: all of `data` written to the borrowed descriptor.
    WriteAll { fd: c_int, data: Vec<u8> },
    /// `stat(path | fd, follow)`: `stat`, `lstat` (`follow` false) or `fstat`.
    Stat { target: StatTarget, follow: bool },
    /// `readdir(path)`: the entry names with their type bits, in the synchronous order.
    Readdir(CString),
    /// `mkdir(path, mode)`.
    Mkdir { path: CString, mode: c_int },
    /// `unlink(path)`.
    Unlink(CString),
    /// `rmdir(path)`.
    Rmdir(CString),
    /// `rmtree(path)`: `shutil.rmtree`.
    Rmtree(CString),
    /// `rename(from, to)`.
    Rename { from: CString, to: CString },
    /// `copyFile(from, to, exclusive)`: `shutil.copyfile`, refusing an existing `to` when
    /// `exclusive` (`COPYFILE_EXCL`).
    CopyFile { from: CString, to: CString, exclusive: bool },
    /// `realpath(path)`: the canonical absolute path.
    Realpath(CString),
    /// `access(path, mode)`.
    Access { path: CString, mode: c_int },
}

/// What `stat` inspects.
pub(super) enum StatTarget {
    /// A path (`stat`/`lstat`).
    Path(CString),
    /// A borrowed descriptor (`fstat`).
    Fd(c_int),
}

/// A finished operation's result: owned values only, no VM references.
pub(super) enum Output {
    /// No value (`undefined`).
    Unit,
    /// `open`'s descriptor, closed if the output is dropped before [`materialize`].
    Fd(Descriptor),
    /// `copyBytes`'s transferred byte count.
    Count(usize),
    /// `readAll`'s bytes.
    Bytes(Vec<u8>),
    /// `stat`'s fields.
    Stat(Stat),
    /// `readdir`'s sorted `(name, S_IFMT bits)` pairs; the bits are 0 when unknown.
    Entries(Vec<(Vec<u8>, u32)>),
    /// `realpath`'s path.
    Path(Vec<u8>),
}

/// An owned descriptor number (POSIX, or a CRT descriptor on Windows), closed on drop.
pub(super) struct Descriptor(c_int);

impl Descriptor {
    /// Gives up ownership: the number is the caller's to close.
    fn into_raw(self) -> c_int {
        let fd = self.0;
        core::mem::forget(self);
        fd
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor is owned and closed once; errors have no one to report to.
        unsafe { libc::close(self.0) };
    }
}

/// The `os.stat_result` fields the TypeScript `Stats` reads. Times are `(seconds,
/// nanoseconds)` since the Unix epoch; `birth` is `st_birthtime` (Darwin and Windows).
#[derive(Default)]
pub(super) struct Stat {
    pub(super) mode: u32,
    pub(super) ino: u128,
    pub(super) dev: i128,
    pub(super) nlink: u64,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) size: i64,
    pub(super) blksize: i64,
    pub(super) blocks: i64,
    pub(super) rdev: i128,
    pub(super) atime: (i64, i64),
    pub(super) mtime: (i64, i64),
    pub(super) ctime: (i64, i64),
    pub(super) birth: Option<(i64, i64)>,
}

// ---------------------------------------------------------------------------------------
// VM side: arguments, results and errors.
// ---------------------------------------------------------------------------------------

/// Parses `submit`'s arguments (`args[0]` is the operation name) into an owned [`Request`].
///
/// # Errors
/// A JS `TypeError` for an unknown operation or an argument of the wrong type; `ValueError`
/// for a path with an embedded NUL; encoding errors.
pub(super) fn parse(rt: &mut Rt, args: &[Value]) -> PyResult<Request> {
    let Some(op) = Gc::<Str>::downcast(arg(args, 0)) else {
        return Err(type_error(rt, "internal:fs operation must be a string"));
    };
    let op = rust_text(op);
    let at = |index| arg(args, index);
    Ok(match op.as_str() {
        "open" => Request::Open {
            path: path_arg(rt, at(1))?,
            flags: int32_arg(rt, at(2), "flags")?,
            mode: int32_arg(rt, at(3), "mode")?,
        },
        "close" => Request::Close(int32_arg(rt, at(1), "fd")?),
        "readAll" => Request::Read { fd: int32_arg(rt, at(1), "fd")?, offset: 0, limit: usize::MAX, once: false },
        "readRange" | "readSome" => {
            let nonnegative = |value| integer(value).filter(|n| *n >= 0);
            Request::Read {
                fd: int32_arg(rt, at(1), "fd")?,
                offset: nonnegative(at(2)).ok_or_else(|| type_error(rt, "internal:fs: invalid read offset"))?,
                limit: usize::try_from(nonnegative(at(3)).ok_or_else(|| type_error(rt, "internal:fs: invalid read length"))?)
                    .unwrap_or(usize::MAX),
                once: op == "readSome",
            }
        }
        "copyBytes" => Request::CopyBytes {
            source: int32_arg(rt, at(1), "source")?,
            target: int32_arg(rt, at(2), "target")?,
            limit: usize::try_from(integer(at(3)).filter(|n| *n >= 0).ok_or_else(|| type_error(rt, "internal:fs: invalid copy length"))?)
                .unwrap_or(usize::MAX),
        },
        "writeAll" => Request::WriteAll {
            fd: int32_arg(rt, at(1), "fd")?,
            data: bytes_arg(rt, at(2))?,
        },
        "stat" => {
            let target = at(1);
            let target = if integer(target).is_some() {
                StatTarget::Fd(int32_arg(rt, target, "fd")?)
            } else {
                StatTarget::Path(path_arg(rt, target)?)
            };
            Request::Stat { target, follow: bool_arg(rt, at(2), "follow")? }
        }
        "readdir" => Request::Readdir(path_arg(rt, at(1))?),
        "mkdir" => Request::Mkdir {
            path: path_arg(rt, at(1))?,
            mode: int32_arg(rt, at(2), "mode")?,
        },
        "unlink" => Request::Unlink(path_arg(rt, at(1))?),
        "rmdir" => Request::Rmdir(path_arg(rt, at(1))?),
        "rmtree" => Request::Rmtree(path_arg(rt, at(1))?),
        "rename" => Request::Rename {
            from: path_arg(rt, at(1))?,
            to: path_arg(rt, at(2))?,
        },
        "copyFile" => Request::CopyFile {
            from: path_arg(rt, at(1))?,
            to: path_arg(rt, at(2))?,
            exclusive: bool_arg(rt, at(3), "exclusive")?,
        },
        "realpath" => Request::Realpath(path_arg(rt, at(1))?),
        "access" => Request::Access {
            path: path_arg(rt, at(1))?,
            mode: int32_arg(rt, at(2), "mode")?,
        },
        _ => return Err(type_error(rt, format_args!("unknown internal:fs operation '{op}'"))),
    })
}

/// The JS/Python value of a finished operation: `undefined`, the descriptor number, Python
/// `bytes`, a `stat` object (`st_*` keys as in `os.stat_result`), an array of
/// `[name, S_IFMT bits]` pairs, or a path string.
///
/// # Errors
/// Allocation and decoding failures; a descriptor is never leaked by them (it becomes a plain
/// number before anything can fail).
pub(super) fn materialize(rt: &mut Rt, out: Output) -> PyResult<Value> {
    match out {
        Output::Unit => Ok(Value::UNDEFINED),
        Output::Fd(fd) => Ok(Value::int(i64::from(fd.into_raw())).expect("a descriptor is a small int")),
        Output::Count(count) => int::from_i128(rt, count as i128),
        Output::Bytes(data) => bytes::from_bytes(rt, &data),
        Output::Stat(st) => stat_object(rt, &st),
        Output::Entries(entries) => {
            let items = list::with_capacity(rt, entries.len())?;
            for (name, mode) in entries {
                let name = decode_path(rt, &name)?;
                let mode = Value::int(i64::from(mode)).expect("mode bits are a small int");
                let pair = list::from_slice(rt, &[name, mode])?;
                list::append(rt, items, pair)?;
            }
            Ok(items.value(rt))
        }
        Output::Path(path) => decode_path(rt, &path),
    }
}

/// Raises `error` as Python raises an `OSError`: `OSError(errno, strerror)` (constructed as the
/// errno's subclass, e.g. `FileNotFoundError` for `ENOENT`) for a system error; for an error
/// without an errno (`shutil`'s "Cannot call rmtree on a symbolic link", "… are the same
/// file", "… is a named pipe", "Directory does not exist: …") a one-argument `OSError`, or
/// `FileNotFoundError` for [`io::ErrorKind::NotFound`], whose `errno` is `None`.
pub(super) fn failure(rt: &mut Rt, error: io::Error) -> Raised {
    let result = (|| -> PyResult<Value> {
        let (class, args) = if let Some(errno) = error.raw_os_error() {
            // The C library's text for the errno, as `OSError` built by `posix`/`nt` has it (on
            // Windows std's Display would read the number as a Win32 code).
            // SAFETY: `strerror` returns a NUL-terminated message valid until the next call on
            // this thread; it is copied at once.
            let reason = unsafe { core::ffi::CStr::from_ptr(libc::strerror(errno)) }.to_string_lossy();
            let reason = string::from_str(rt, &reason)?;
            let errno = Value::int(i64::from(errno)).expect("errno is a small int");
            (BuiltinType::OSError, tuple::from_slice(rt, &[errno, reason])?)
        } else {
            let class = if error.kind() == io::ErrorKind::NotFound {
                BuiltinType::FileNotFoundError
            } else {
                BuiltinType::OSError
            };
            let reason = string::from_str(rt, &error.to_string())?;
            (class, tuple::from_slice(rt, &[reason])?)
        };
        let class = rt.ty(class);
        exceptions::materialize(rt, class, ErrArg::Args(args))
    })();
    match result {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// The integer a JS number or Python int holds; `None` for anything else (booleans and
/// non-integral numbers included).
fn integer(value: Value) -> Option<i64> {
    if value.is_bool() {
        return None;
    }
    if value.is_float() {
        let number = value.as_f64();
        // `i64::MAX as f64` rounds up to 2^63, so the upper bound is exclusive.
        return (number.fract() == 0.0 && number >= i64::MIN as f64 && number < i64::MAX as f64)
            .then_some(number as i64);
    }
    int::to_i64(value)
}

fn int32_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<c_int> {
    match integer(value).and_then(|number| c_int::try_from(number).ok()) {
        Some(number) => Ok(number),
        None => Err(type_error(rt, format_args!("internal:fs: {what} must be an int32"))),
    }
}

fn bool_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<bool> {
    if value.is_bool() {
        Ok(value.as_bool())
    } else {
        Err(type_error(rt, format_args!("internal:fs: {what} must be a boolean")))
    }
}

/// Python's file system encoding error handler (`sys.getfilesystemencodeerrors()`).
const FS_ERRORS: &str = if cfg!(windows) { "surrogatepass" } else { "surrogateescape" };

/// A path argument (a string, encoded with [`FS_ERRORS`], or Python bytes) as a C string.
fn path_arg(rt: &mut Rt, value: Value) -> PyResult<CString> {
    let (data, text) = if let Some(text) = Gc::<Str>::downcast(value) {
        let errors = intern::intern_static(rt, FS_ERRORS)?;
        (string::encode(rt, text, Value::MISSING, errors)?, true)
    } else if let Some(data) = bytes::as_vec(value) {
        (data, false)
    } else {
        return Err(type_error(rt, "internal:fs: path must be a string"));
    };
    CString::new(data).map_err(|_| {
        rt.raise(
            Exc::ValueError,
            if text { "embedded null character" } else { "embedded null byte" },
        )
    })
}

/// An owned copy of a bytes-like argument (Python bytes-likes, `ArrayBuffer`, typed arrays,
/// `DataView`).
fn bytes_arg(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    buffer::with_contiguous_export(rt, value, |_, span| {
        // SAFETY: the export is rooted and pinned for the body, which only copies it.
        Ok(unsafe { &*span }.to_vec())
    })
}

fn decode_path(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    let errors = intern::intern_static(rt, FS_ERRORS)?;
    bytes::decode(rt, data, Value::MISSING, errors)
}

/// `stat`'s object: the [`Stat`] fields as `st_*` keys of a plain JS object (Python ints;
/// float seconds besides the `_ns` ints, as `os.stat_result` has them).
fn stat_object(rt: &mut Rt, st: &Stat) -> PyResult<Value> {
    let object = dict::new(rt)?;
    let target = Gc::<Dict>::exact(object).expect("fresh dict");
    let fields: [(&'static str, i128); 10] = [
        ("st_mode", i128::from(st.mode)),
        ("st_ino", st.ino as i128),
        ("st_dev", st.dev),
        ("st_nlink", i128::from(st.nlink)),
        ("st_uid", i128::from(st.uid)),
        ("st_gid", i128::from(st.gid)),
        ("st_size", i128::from(st.size)),
        ("st_blksize", i128::from(st.blksize)),
        ("st_blocks", i128::from(st.blocks)),
        ("st_rdev", st.rdev),
    ];
    for (key, number) in fields {
        let number = int::from_i128(rt, number)?;
        set(rt, target, key, number)?;
    }
    let times = [
        ("st_atime", "st_atime_ns", Some(st.atime)),
        ("st_mtime", "st_mtime_ns", Some(st.mtime)),
        ("st_ctime", "st_ctime_ns", Some(st.ctime)),
        ("st_birthtime", "st_birthtime_ns", st.birth),
    ];
    for (seconds_key, ns_key, time) in times {
        let Some((seconds, nanoseconds)) = time else { continue };
        // CPython's `fill_time`: `sec + nsec * 1e-9` and `sec * 10**9 + nsec`.
        let float = Value::from_f64(seconds as f64 + nanoseconds as f64 * 1e-9);
        set(rt, target, seconds_key, float)?;
        let ns = int::from_i128(rt, i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds))?;
        set(rt, target, ns_key, ns)?;
    }
    Ok(object)
}

fn set(rt: &mut Rt, target: Gc<Dict>, key: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(rt, key)?;
    dict::setitem(rt, target, key, value)
}

impl Request {
    /// Performs the operation. Runs on any thread; touches no VM state.
    ///
    /// # Errors
    /// The failing system call's error (see [`failure`] for errors without an errno).
    #[cfg(unix)]
    pub(super) fn execute(self) -> io::Result<Output> {
        unix::execute(self)
    }

    /// Performs the operation. Runs on any thread; touches no VM state.
    ///
    /// # Errors
    /// The failing call's error, mapped to a Python errno (see [`failure`] for errors without
    /// one).
    #[cfg(windows)]
    pub(super) fn execute(self) -> io::Result<Output> {
        windows::execute(self)
    }
}

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(super) fn dispatch_error(error: io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(code) => windows::win_error(code as u32),
        None => error,
    }
}

// ---------------------------------------------------------------------------------------
// Native side (POSIX): the system calls. Nothing below touches the VM.
// ---------------------------------------------------------------------------------------

/// Copies a bounded number of bytes in chunks, without bringing file contents into the VM.
fn copy_buffer(
    limit: usize,
    chunk: usize,
    mut read: impl FnMut(*mut u8, usize) -> io::Result<usize>,
    mut write: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<usize> {
    let mut buffer = vec![core::mem::MaybeUninit::<u8>::uninit(); chunk.min(limit)];
    let mut copied = 0;
    while copied < limit {
        let count = read(buffer.as_mut_ptr().cast(), buffer.len().min(limit - copied))?;
        if count == 0 {
            break;
        }
        // SAFETY: the OS initialized the first `count` bytes.
        write(unsafe { core::slice::from_raw_parts(buffer.as_ptr().cast(), count) })?;
        copied += count;
    }
    Ok(copied)
}

/// Reads up to `limit` bytes, using the file size to allocate once in the usual case.
fn read_buffer(
    size: i64,
    limit: usize,
    once: bool,
    mut read: impl FnMut(*mut u8, usize) -> io::Result<usize>,
) -> io::Result<Vec<u8>> {
    let chunk = if size > 0 { usize::try_from(size).unwrap_or(usize::MAX).min(c_int::MAX as usize) } else { 65536 };
    let mut data: Vec<u8> = Vec::new();
    let reserve = |data: &mut Vec<u8>, n| data.try_reserve(n).map_err(|_| io::Error::from_raw_os_error(libc::ENOMEM));
    reserve(&mut data, chunk.min(limit))?;
    while data.len() < limit {
        let remaining = limit - data.len();
        if data.len() == data.capacity() {
            // Probe for EOF without growing the buffer if the size hint was accurate.
            let mut probe = [0u8; 32];
            let count = read(probe.as_mut_ptr(), probe.len().min(remaining))?;
            if count == 0 {
                break;
            }
            reserve(&mut data, chunk.max(count).min(remaining))?;
            data.extend_from_slice(&probe[..count]);
        } else {
            let spare = (data.capacity() - data.len()).min(remaining);
            let count = read(data.spare_capacity_mut().as_mut_ptr().cast(), spare)?;
            if count == 0 {
                break;
            }
            // SAFETY: the OS initialized `count <= spare` bytes after `len`.
            unsafe { data.set_len(data.len() + count) };
        }
        if once {
            break;
        }
    }
    Ok(data)
}

#[cfg(unix)]
mod unix {
    use std::collections::HashMap;
    use std::ffi::{CStr, CString, OsStr};
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::ptr::NonNull;

    use libc::c_int;

    use super::{Descriptor, Output, Request, Stat, StatTarget};

    /// The largest count one `read`/`write` asks for (CPython's `_PY_READ_MAX`/`_PY_WRITE_MAX`
    /// on Darwin; Linux caps transfers below it anyway).
    const IO_MAX: usize = c_int::MAX as usize;

    /// `shutil.COPY_BUFSIZE` on POSIX: the read/write fallback's buffer.
    const COPY_BUFSIZE: usize = 256 * 1024;

    pub(super) fn execute(request: Request) -> io::Result<Output> {
        let unit = |()| Output::Unit;
        match request {
            Request::Open { path, flags, mode } => {
                open_at(libc::AT_FDCWD, &path, flags, mode).map(|fd| Output::Fd(Descriptor(fd.into_raw_fd())))
            }
            Request::Close(fd) => close_raw(fd).map(unit),
            Request::Read { fd, offset, limit, once } => {
                let size = stat_fd(fd)?.st_size;
                if offset != 0 {
                    // SAFETY: seeking a borrowed descriptor has no memory-safety preconditions.
                    retry(|| unsafe { libc::lseek(fd, offset, libc::SEEK_SET) })?;
                }
                super::read_buffer(size.saturating_sub(offset), limit, once, |ptr, len| read_into(fd, ptr, len))
                    .map(Output::Bytes)
            }
            Request::CopyBytes { source, target, limit } => {
                super::copy_buffer(limit, COPY_BUFSIZE, |ptr, len| read_into(source, ptr, len), |data| write_all(target, data))
                    .map(Output::Count)
            }
            Request::WriteAll { fd, data } => write_all(fd, &data).map(unit),
            Request::Stat { target: StatTarget::Fd(fd), .. } => stat_fd(fd).map(|st| Output::Stat(fields(&st))),
            Request::Stat { target: StatTarget::Path(path), follow } => {
                let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
                stat_at(libc::AT_FDCWD, &path, flags).map(|st| Output::Stat(fields(&st)))
            }
            Request::Readdir(path) => read_dir(&path).map(Output::Entries),
            Request::Mkdir { path, mode } => {
                // SAFETY: `path` is a valid NUL-terminated string.
                check(unsafe { libc::mkdir(path.as_ptr(), mode as libc::mode_t) }).map(unit)
            }
            Request::Unlink(path) => unlink_at(libc::AT_FDCWD, &path, 0).map(unit),
            Request::Rmdir(path) => unlink_at(libc::AT_FDCWD, &path, libc::AT_REMOVEDIR).map(unit),
            Request::Rmtree(path) => rmtree(&path).map(unit),
            Request::Rename { from, to } => {
                // SAFETY: both are valid NUL-terminated strings.
                check(unsafe { libc::rename(from.as_ptr(), to.as_ptr()) }).map(unit)
            }
            Request::CopyFile { from, to, exclusive } => copy_file(&from, &to, exclusive).map(unit),
            Request::Realpath(path) => realpath(&path).map(Output::Path),
            Request::Access { path, mode } => {
                // SAFETY: `path` is a valid NUL-terminated string.
                check(unsafe { libc::access(path.as_ptr(), mode) }).map(unit)
            }
        }
    }

    /// The portable fields of a `stat`.
    fn fields(st: &libc::stat) -> Stat {
        Stat {
            mode: u32::from(st.st_mode),
            ino: u128::from(st.st_ino),
            dev: i128::from(st.st_dev),
            nlink: u64::from(st.st_nlink),
            uid: st.st_uid,
            gid: st.st_gid,
            size: st.st_size,
            blksize: i64::from(st.st_blksize),
            blocks: st.st_blocks,
            rdev: i128::from(st.st_rdev),
            atime: (st.st_atime, st.st_atime_nsec),
            mtime: (st.st_mtime, st.st_mtime_nsec),
            ctime: (st.st_ctime, st.st_ctime_nsec),
            #[cfg(target_os = "macos")]
            birth: Some((st.st_birthtime, st.st_birthtime_nsec)),
            #[cfg(not(target_os = "macos"))]
            birth: None,
        }
    }

    fn last_error() -> io::Error {
        io::Error::last_os_error()
    }

    fn is_errno(error: &io::Error, errno: c_int) -> bool {
        error.raw_os_error() == Some(errno)
    }

    fn check(result: c_int) -> io::Result<()> {
        if result == -1 { Err(last_error()) } else { Ok(()) }
    }

    /// Runs `call` until it does not fail with `EINTR` (PEP 475).
    fn retry<T: Copy + PartialEq + From<i8>>(mut call: impl FnMut() -> T) -> io::Result<T> {
        loop {
            let result = call();
            if result != T::from(-1) {
                return Ok(result);
            }
            let error = last_error();
            if !is_errno(&error, libc::EINTR) {
                return Err(error);
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn clear_errno() {
        // SAFETY: `__error` returns this thread's errno slot.
        unsafe { *libc::__error() = 0 };
    }

    #[cfg(not(target_os = "macos"))]
    fn clear_errno() {
        // SAFETY: `__errno_location` returns this thread's errno slot.
        unsafe { *libc::__errno_location() = 0 };
    }

    /// `os.open(name, flags, mode, dir_fd=dir)`: close-on-exec, `EINTR` retried.
    fn open_at(dir: RawFd, name: &CStr, flags: c_int, mode: c_int) -> io::Result<OwnedFd> {
        // SAFETY: `name` is a valid NUL-terminated string; the mode is the variadic argument.
        let fd = retry(|| unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC, mode as libc::c_uint) })?;
        // SAFETY: `openat` returned a new descriptor nothing else owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// `os.close`: closes `fd`; `EINTR` is ignored (the descriptor is gone either way).
    fn close_raw(fd: RawFd) -> io::Result<()> {
        // SAFETY: closing an integer descriptor has no memory-safety preconditions.
        if unsafe { libc::close(fd) } == -1 {
            let error = last_error();
            if !is_errno(&error, libc::EINTR) {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Closes an owned descriptor, reporting the error `drop` would swallow.
    fn close_owned(fd: OwnedFd) -> io::Result<()> {
        close_raw(fd.into_raw_fd())
    }

    fn stat_fd(fd: RawFd) -> io::Result<libc::stat> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `st` is writable storage for one `stat`.
        check(unsafe { libc::fstat(fd, st.as_mut_ptr()) })?;
        // SAFETY: `fstat` succeeded and filled it.
        Ok(unsafe { st.assume_init() })
    }

    /// `os.stat(name, dir_fd=dir, follow_symlinks=…)`: `flags` is 0 or `AT_SYMLINK_NOFOLLOW`.
    fn stat_at(dir: RawFd, name: &CStr, flags: c_int) -> io::Result<libc::stat> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `name` is a valid NUL-terminated string; `st` is writable storage for a `stat`.
        check(unsafe { libc::fstatat(dir, name.as_ptr(), st.as_mut_ptr(), flags) })?;
        // SAFETY: `fstatat` succeeded and filled it.
        Ok(unsafe { st.assume_init() })
    }

    fn unlink_at(dir: RawFd, name: &CStr, flags: c_int) -> io::Result<()> {
        // SAFETY: `name` is a valid NUL-terminated string.
        check(unsafe { libc::unlinkat(dir, name.as_ptr(), flags) })
    }

    const fn is_dir(st: &libc::stat) -> bool {
        st.st_mode & libc::S_IFMT == libc::S_IFDIR
    }

    /// `os.path.samestat`.
    const fn same_file(a: &libc::stat, b: &libc::stat) -> bool {
        a.st_ino == b.st_ino && a.st_dev == b.st_dev
    }

    /// `read(2)` into `buffer`, `EINTR` retried.
    fn read_into(fd: RawFd, buffer: *mut u8, count: usize) -> io::Result<usize> {
        // SAFETY: the caller passes `count` writable bytes at `buffer`.
        retry(|| unsafe { libc::read(fd, buffer.cast(), count.min(IO_MAX)) }).map(|n| n as usize)
    }

    /// `write(2)` of `data`, `EINTR` retried.
    fn write_some(fd: RawFd, data: &[u8]) -> io::Result<usize> {
        // SAFETY: `data` is readable for its length.
        retry(|| unsafe { libc::write(fd, data.as_ptr().cast(), data.len().min(IO_MAX)) }).map(|n| n as usize)
    }


    /// The synchronous `writeAll`: writes until all of `data` is written.
    fn write_all(fd: RawFd, data: &[u8]) -> io::Result<()> {
        let mut offset = 0;
        while offset < data.len() {
            offset += write_some(fd, &data[offset..])?;
        }
        Ok(())
    }

    /// An open directory stream, closed on drop.
    struct Dir(NonNull<libc::DIR>);

    impl Dir {
        /// `opendir(path)`.
        fn open(path: &CStr) -> io::Result<Self> {
            // SAFETY: `path` is a valid NUL-terminated string.
            NonNull::new(unsafe { libc::opendir(path.as_ptr()) }).map(Self).ok_or_else(last_error)
        }

        /// `fdopendir(fd)`: the stream takes the descriptor (closed here if that fails).
        fn from_fd(fd: OwnedFd) -> io::Result<Self> {
            // SAFETY: `fd` is an open descriptor; on success the stream owns it.
            match NonNull::new(unsafe { libc::fdopendir(fd.as_raw_fd()) }) {
                Some(stream) => {
                    let _ = fd.into_raw_fd();
                    Ok(Self(stream))
                }
                None => Err(last_error()),
            }
        }

        fn fd(&self) -> RawFd {
            // SAFETY: the stream is open.
            unsafe { libc::dirfd(self.0.as_ptr()) }
        }

        /// The remaining entries but `.` and `..`, as `(name, d_type)`, in directory order.
        fn entries(&mut self) -> io::Result<Vec<(Vec<u8>, u8)>> {
            let mut entries = Vec::new();
            loop {
                clear_errno();
                // SAFETY: the stream is open and only this thread reads it.
                let entry = unsafe { libc::readdir(self.0.as_ptr()) };
                if entry.is_null() {
                    let error = last_error();
                    return if is_errno(&error, 0) { Ok(entries) } else { Err(error) };
                }
                // SAFETY: `readdir` returned an entry valid until the next call on the stream,
                // with a NUL-terminated name.
                let (name, kind) = unsafe { (CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes(), (*entry).d_type) };
                if name != b"." && name != b".." {
                    entries.push((name.to_vec(), kind));
                }
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            // SAFETY: the stream is open and dropped once.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    /// The `S_IFMT` bits a `d_type` names; `None` when it names none (`DT_UNKNOWN`).
    fn type_bits(kind: u8) -> Option<u32> {
        let bits = match kind {
            libc::DT_REG => libc::S_IFREG,
            libc::DT_DIR => libc::S_IFDIR,
            libc::DT_LNK => libc::S_IFLNK,
            libc::DT_FIFO => libc::S_IFIFO,
            libc::DT_SOCK => libc::S_IFSOCK,
            libc::DT_CHR => libc::S_IFCHR,
            libc::DT_BLK => libc::S_IFBLK,
            _ => return None,
        };
        Some(u32::from(bits))
    }

    /// `sorted(posix.listdir(path))` with each entry's type: the `S_IFMT` bits of its `lstat`
    /// (from `d_type`, else `fstatat(…, AT_SYMLINK_NOFOLLOW)`; 0 when that fails).
    fn read_dir(path: &CStr) -> io::Result<Vec<(Vec<u8>, u32)>> {
        let mut dir = Dir::open(path)?;
        let entries = dir.entries()?;
        let fd = dir.fd();
        let mut typed: Vec<(Vec<u8>, u32)> = entries
            .into_iter()
            .map(|(name, kind)| {
                let bits = type_bits(kind).unwrap_or_else(|| {
                    CString::new(name.as_slice())
                        .ok()
                        .and_then(|c| stat_at(fd, &c, libc::AT_SYMLINK_NOFOLLOW).ok())
                        .map_or(0, |st| u32::from(st.st_mode & libc::S_IFMT))
                });
                (name, bits)
            })
            .collect();
        drop(dir);
        // Python sorts the `surrogateescape`-decoded names by code point: byte order for UTF-8.
        if typed.iter().all(|(name, _)| core::str::from_utf8(name).is_ok()) {
            typed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        } else {
            typed.sort_by_cached_key(|(name, _)| code_points(name));
        }
        Ok(typed)
    }

    /// The code points of `data` decoded as UTF-8 with `surrogateescape`.
    fn code_points(data: &[u8]) -> Vec<u32> {
        let mut points = Vec::with_capacity(data.len());
        for chunk in data.utf8_chunks() {
            points.extend(chunk.valid().chars().map(u32::from));
            points.extend(chunk.invalid().iter().map(|&byte| 0xDC00 + u32::from(byte)));
        }
        points
    }

    /// A `shutil.rmtree` walk step (`_rmtree_safe_fd_step`'s stack items).
    enum Step {
        /// `os.lstat`: inspect `name` in `dir`, push its removal and walk its entries. `entry` is
        /// `None` for the top directory, else the scanned entry's cached `lstat` if any.
        Walk { dir: RawFd, name: CString, entry: Option<Option<libc::stat>> },
        /// `os.rmdir(name, dir_fd=dir)`.
        Rmdir { dir: RawFd, name: CString, top: bool },
        /// `os.close`: a walked directory's descriptor, which the steps above it borrow.
        Close(OwnedFd),
    }

    /// `shutil.rmtree(path)` with the default error handling (the first error propagates): the
    /// symlink-attack-resistant descriptor walk, `ENOENT` below the top ignored.
    fn rmtree(path: &CStr) -> io::Result<()> {
        let mut stack = vec![Step::Walk { dir: libc::AT_FDCWD, name: path.to_owned(), entry: None }];
        // On an error the remaining steps drop, closing every descriptor still open.
        while let Some(step) = stack.pop() {
            match step {
                Step::Close(fd) => close_owned(fd)?,
                Step::Rmdir { dir, name, top } => match unlink_at(dir, &name, libc::AT_REMOVEDIR) {
                    Err(error) if !top && is_errno(&error, libc::ENOENT) => {}
                    result => result?,
                },
                Step::Walk { dir, name, entry } => {
                    let top = entry.is_none();
                    match walk(&mut stack, dir, name, entry) {
                        Err(error) if !top && is_errno(&error, libc::ENOENT) => {}
                        result => result?,
                    }
                }
            }
        }
        Ok(())
    }

    fn walk(stack: &mut Vec<Step>, dir: RawFd, name: CString, entry: Option<Option<libc::stat>>) -> io::Result<()> {
        let top = entry.is_none();
        let original = match entry.flatten() {
            Some(st) => st,
            None => stat_at(dir, &name, libc::AT_SYMLINK_NOFOLLOW)?,
        };
        let directory = open_at(dir, &name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
        let fd = directory.as_raw_fd();
        let checked = stat_fd(fd).and_then(|st| {
            if same_file(&original, &st) {
                Ok(())
            } else {
                // Symlinks to directories are refused (GH-46010).
                Err(io::Error::other("Cannot call rmtree on a symbolic link"))
            }
        });
        if checked.is_ok() {
            stack.push(Step::Rmdir { dir, name, top });
        }
        stack.push(Step::Close(directory));
        checked?;
        // `os.scandir(fd)` reads a duplicate, so the walked descriptor stays open.
        // SAFETY: duplicating an open descriptor has no memory-safety preconditions.
        let duplicate = retry(|| unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) })?;
        // SAFETY: `fcntl` returned a new descriptor nothing else owns.
        let entries = Dir::from_fd(unsafe { OwnedFd::from_raw_fd(duplicate) })?.entries()?;
        for (entry_name, kind) in entries {
            let entry_name = CString::new(entry_name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            // `DirEntry.is_dir(follow_symlinks=False)`: `d_type`, else a cached `lstat`; an
            // entry that cannot be inspected is unlinked like a file.
            let mut cached = None;
            let is_directory = match kind {
                libc::DT_UNKNOWN => match stat_at(fd, &entry_name, libc::AT_SYMLINK_NOFOLLOW) {
                    Ok(st) => {
                        cached = Some(st);
                        is_dir(&st)
                    }
                    Err(_) => false,
                },
                kind => kind == libc::DT_DIR,
            };
            if is_directory {
                stack.push(Step::Walk { dir: fd, name: entry_name, entry: Some(cached) });
                continue;
            }
            match unlink_at(fd, &entry_name, 0) {
                Err(error) if is_errno(&error, libc::ENOENT) => {}
                result => result?,
            }
        }
        Ok(())
    }

    /// The synchronous `copyFileSync`: with `exclusive`, `EEXIST` when `to` exists (`lexists`),
    /// then `shutil.copyfile(from, to)`.
    fn copy_file(from: &CStr, to: &CStr, exclusive: bool) -> io::Result<()> {
        if exclusive && stat_at(libc::AT_FDCWD, to, libc::AT_SYMLINK_NOFOLLOW).is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let source_st = stat_at(libc::AT_FDCWD, from, 0);
        let target_st = stat_at(libc::AT_FDCWD, to, 0);
        if let (Ok(a), Ok(b)) = (&source_st, &target_st)
            && same_file(a, b)
        {
            return Err(io::Error::other(format!(
                "{} and {} are the same file",
                py_repr(from.to_bytes()),
                py_repr(to.to_bytes())
            )));
        }
        for (path, st) in [(from, &source_st), (to, &target_st)] {
            if let Ok(st) = st
                && st.st_mode & libc::S_IFMT == libc::S_IFIFO
            {
                return Err(io::Error::other(format!("`{}` is a named pipe", lossy(path.to_bytes()))));
            }
        }
        // `open(from, 'rb')`: `FileIO` refuses a directory after opening it.
        let source = open_at(libc::AT_FDCWD, from, libc::O_RDONLY, 0)?;
        if is_dir(&stat_fd(source.as_raw_fd())?) {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | if exclusive { libc::O_EXCL } else { 0 };
        let copied = open_at(libc::AT_FDCWD, to, flags, 0o666).and_then(|target| {
            copy_data(source.as_raw_fd(), target.as_raw_fd())?;
            close_owned(target)
        });
        if let Err(error) = copied {
            // gh-87405 (Issue 43219): a less confusing error for a missing destination directory.
            if is_errno(&error, libc::EISDIR) && stat_at(libc::AT_FDCWD, to, 0).is_err() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Directory does not exist: {}", lossy(to.to_bytes())),
                ));
            }
            return Err(error);
        }
        close_owned(source)
    }

    /// `shutil.copyfile`'s data copy on Darwin: `fcopyfile(COPYFILE_DATA)`, falling back to the
    /// read/write loop on `EINVAL`/`ENOTSUP`.
    #[cfg(target_os = "macos")]
    fn copy_data(source: RawFd, target: RawFd) -> io::Result<()> {
        // SAFETY: both descriptors are open; a null state is allowed.
        if unsafe { libc::fcopyfile(source, target, core::ptr::null_mut(), libc::COPYFILE_DATA) } >= 0 {
            return Ok(());
        }
        let error = last_error();
        if is_errno(&error, libc::EINVAL) || is_errno(&error, libc::ENOTSUP) {
            return copy_loop(source, target);
        }
        Err(error)
    }

    /// `shutil.copyfile`'s data copy on Linux: `copy_file_range`, then `sendfile`, then the
    /// read/write loop, each giving up only before anything was copied.
    #[cfg(not(target_os = "macos"))]
    fn copy_data(source: RawFd, target: RawFd) -> io::Result<()> {
        // `_determine_linux_fastcopy_blocksize`.
        let blocksize = stat_fd(source).map_or(1 << 27, |st| usize::try_from(st.st_size).unwrap_or(0).max(1 << 23));
        if copy_file_range_all(source, target, blocksize)? {
            return Ok(());
        }
        if sendfile_all(source, target, blocksize)? {
            return Ok(());
        }
        copy_loop(source, target)
    }

    /// Whether the target is still empty at offset 0 (`os.lseek(outfd, 0, SEEK_CUR) == 0`).
    #[cfg(not(target_os = "macos"))]
    fn nothing_written(target: RawFd) -> io::Result<bool> {
        // SAFETY: seeking a descriptor has no memory-safety preconditions.
        let position = unsafe { libc::lseek(target, 0, libc::SEEK_CUR) };
        if position == -1 { Err(last_error()) } else { Ok(position == 0) }
    }

    /// `_fastcopy_copy_file_range`: `Ok(false)` when it gives up before copying anything.
    #[cfg(not(target_os = "macos"))]
    fn copy_file_range_all(source: RawFd, target: RawFd, blocksize: usize) -> io::Result<bool> {
        let mut offset: libc::loff_t = 0;
        loop {
            // SAFETY: `offset` is a live `loff_t`; a null source offset uses the file position.
            let copied = retry(|| unsafe {
                libc::copy_file_range(source, core::ptr::null_mut(), target, &raw mut offset, blocksize, 0)
            });
            match copied {
                Err(error) => {
                    if is_errno(&error, libc::ENOSPC) {
                        return Err(error);
                    }
                    if offset == 0 && nothing_written(target)? {
                        return Ok(false);
                    }
                    return Err(error);
                }
                Ok(0) if offset == 0 => return Ok(false),
                Ok(0) => return Ok(true),
                Ok(_) => {}
            }
        }
    }

    /// `_fastcopy_sendfile`: `Ok(false)` when it gives up before copying anything.
    #[cfg(not(target_os = "macos"))]
    fn sendfile_all(source: RawFd, target: RawFd, blocksize: usize) -> io::Result<bool> {
        let mut offset: libc::off_t = 0;
        loop {
            // SAFETY: `offset` is a live `off_t`.
            let sent = retry(|| unsafe { libc::sendfile(target, source, &raw mut offset, blocksize) });
            match sent {
                Err(error) => {
                    if is_errno(&error, libc::ENOTSOCK) {
                        return Ok(false);
                    }
                    if is_errno(&error, libc::ENOSPC) {
                        return Err(error);
                    }
                    if offset == 0 && nothing_written(target)? {
                        return Ok(false);
                    }
                    return Err(error);
                }
                Ok(0) => return Ok(true),
                Ok(_) => {}
            }
        }
    }

    /// `shutil.copyfileobj`: `COPY_BUFSIZE` reads, each written in full.
    fn copy_loop(source: RawFd, target: RawFd) -> io::Result<()> {
        super::copy_buffer(usize::MAX, COPY_BUFSIZE, |ptr, len| read_into(source, ptr, len), |data| write_all(target, data)).map(|_| ())
    }

    /// `posixpath.realpath(os.path.abspath(path))` once `os.stat` of the absolute path succeeds
    /// (the synchronous `realpathSync`); the `stat` error otherwise.
    fn realpath(path: &CStr) -> io::Result<Vec<u8>> {
        let absolute = abspath(path.to_bytes())?;
        let c = CString::new(absolute.as_slice()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        stat_at(libc::AT_FDCWD, &c, 0)?;
        Ok(resolve(&absolute))
    }

    /// `os.path.abspath`: joined to `os.getcwd()` when relative, then `normpath`.
    fn abspath(path: &[u8]) -> io::Result<Vec<u8>> {
        if path.starts_with(b"/") {
            return Ok(normpath(path));
        }
        let mut joined = std::env::current_dir()?.into_os_string().into_vec();
        // `posixpath.join(cwd, path)`.
        if !joined.is_empty() && !joined.ends_with(b"/") {
            joined.push(b'/');
        }
        joined.extend_from_slice(path);
        Ok(normpath(&joined))
    }

    /// `posixpath.normpath`: `.` and empty components dropped, `..` folded lexically, exactly two
    /// leading slashes kept.
    fn normpath(path: &[u8]) -> Vec<u8> {
        if path.is_empty() {
            return b".".to_vec();
        }
        // `posixpath.splitroot`.
        let (initial, rest): (&[u8], &[u8]) = if !path.starts_with(b"/") {
            (b"", path)
        } else if !path[1..].starts_with(b"/") || path[2..].starts_with(b"/") {
            (b"/", &path[1..])
        } else {
            (b"//", &path[2..])
        };
        let mut components: Vec<&[u8]> = Vec::new();
        for component in rest.split(|&byte| byte == b'/') {
            if component.is_empty() || component == b"." {
                continue;
            }
            if component != b".."
                || (initial.is_empty() && components.is_empty())
                || components.last() == Some(&&b".."[..])
            {
                components.push(component);
            } else if !components.is_empty() {
                components.pop();
            }
        }
        let mut out = initial.to_vec();
        out.extend_from_slice(&components.join(&b'/'));
        if out.is_empty() { b".".to_vec() } else { out }
    }

    /// A `posixpath.realpath` stack part: a component, or the marker that the symlink at the path
    /// it carries is fully resolved.
    enum Part<'a> {
        Name(&'a [u8]),
        Owned(Vec<u8>),
        Resolved(Vec<u8>),
    }

    /// `posixpath.realpath(filename)` (`strict=False`) of an absolute `filename`: components
    /// resolved left to right with `lstat`/`readlink`, symlink loops and failures leaving the
    /// path as written from there on.
    fn resolve(filename: &[u8]) -> Vec<u8> {
        let trimmed = {
            let end = filename.iter().rposition(|&byte| byte != b'/').map_or(0, |index| index + 1);
            &filename[..end]
        };
        let mut rest: Vec<Part<'_>> = trimmed.split(|&byte| byte == b'/').rev().map(Part::Name).collect();
        let mut part_count = rest.len();
        let mut path = b"/".to_vec();
        // Symlink path -> its fully resolved target (`None` while being resolved).
        let mut seen: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();
        while part_count > 0 {
            let name = match rest.pop().expect("part_count counts the stacked parts") {
                Part::Resolved(link) => {
                    seen.insert(link, Some(path.clone()));
                    continue;
                }
                Part::Name(name) => name.to_vec(),
                Part::Owned(name) => name,
            };
            part_count -= 1;
            if name.is_empty() || name == b"." {
                continue;
            }
            if name == b".." {
                let cut = path.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
                path.truncate(cut.max(1));
                continue;
            }
            let mut newpath = path.clone();
            if newpath != b"/" {
                newpath.push(b'/');
            }
            newpath.extend_from_slice(&name);
            let Ok(c) = CString::new(newpath.as_slice()) else {
                path = newpath;
                continue;
            };
            match stat_at(libc::AT_FDCWD, &c, libc::AT_SYMLINK_NOFOLLOW) {
                Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFLNK => {}
                _ => {
                    path = newpath;
                    continue;
                }
            }
            if let Some(resolved) = seen.get(&newpath) {
                // A cached target, or an unresolved one: a symlink loop.
                path = resolved.clone().unwrap_or(newpath);
                continue;
            }
            let Ok(target) = std::fs::read_link(OsStr::from_bytes(&newpath)) else {
                path = newpath;
                continue;
            };
            let target = target.into_os_string().into_vec();
            if target.starts_with(b"/") {
                path = b"/".to_vec();
            }
            seen.insert(newpath.clone(), None);
            rest.push(Part::Resolved(newpath));
            let parts: Vec<Vec<u8>> = target.split(|&byte| byte == b'/').map(<[u8]>::to_vec).collect();
            part_count += parts.len();
            rest.extend(parts.into_iter().rev().map(Part::Owned));
        }
        path
    }

    /// The text of a path for a message (`str(path)`; undecodable bytes as U+FFFD).
    fn lossy(data: &[u8]) -> String {
        String::from_utf8_lossy(data).into_owned()
    }

    /// `repr()` of the `surrogateescape`-decoded path, for `SameFileError`'s message: quotes as
    /// Python picks them, with backslash, quote, control, C1 and surrogate escapes.
    fn py_repr(data: &[u8]) -> String {
        let points = code_points(data);
        let quote = if points.contains(&u32::from('\'')) && !points.contains(&u32::from('"')) { '"' } else { '\'' };
        let mut out = String::with_capacity(points.len() + 2);
        out.push(quote);
        for point in points {
            match char::from_u32(point) {
                Some('\\') => out.push_str("\\\\"),
                Some('\t') => out.push_str("\\t"),
                Some('\n') => out.push_str("\\n"),
                Some('\r') => out.push_str("\\r"),
                Some(c) if c == quote => {
                    out.push('\\');
                    out.push(c);
                }
                Some(c) if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => {
                    out.push_str(&format!("\\x{:02x}", c as u32));
                }
                Some(c) => out.push(c),
                None => out.push_str(&format!("\\u{point:04x}")),
            }
        }
        out.push(quote);
        out
    }
}

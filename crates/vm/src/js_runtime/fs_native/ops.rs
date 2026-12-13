//! The operations behind `internal:fs`'s `submit(op, ...args)`.
//!
//! [`parse`] turns the JS arguments into an owned, `Send` [`Request`] on the VM thread;
//! [`Request::execute`] performs the system calls with no VM access, on whichever thread the
//! dispatcher runs it; [`materialize`] turns the `Send` [`Output`] into JS/Python values back
//! on the VM thread, and [`failure`] turns an error into the Python `OSError` (the errno's
//! subclass) that the TypeScript side hands to `uvException`.
//!
//! Descriptor ownership follows Node: `open`'s new descriptor is a [`Descriptor`] until it is
//! materialized, so a dropped (cancelled or failed) result closes it. A FileHandle open keeps
//! that ownership in an opaque cell; its submissions carry an `Arc` lease until their last
//! syscall, even if the VM is destroyed first. Raw fd submissions borrow the caller's number
//! without creating a lease. `close` takes its descriptor in either form. Every descriptor an
//! operation opens for itself (`rmtree`'s directories, `copyFile`'s files) is owned and closed
//! on every path.
//!
//! Behaviour mirrors the synchronous `node:fs` over Python's `posix`, `shutil` and
//! `posixpath`: descriptors are opened close-on-exec, `EINTR` is retried (PEP 475) and
//! ignored by `close`; `rmtree` is `shutil.rmtree`'s descriptor-based walk. `copyFile` uses
//! libuv's clone and exclusivity flags. `realpath` canonicalizes the supplied path on the filesystem.
//! Paths cross as bytes in Python's file system encoding: UTF-8 with `surrogateescape` on
//! POSIX and `surrogatepass` on Windows (WTF-8), both ways, as `posix`/`nt` do.
//!
//! The VM side (requests, outputs, conversions) is portable. [`Request::execute`] runs the
//! platform module: `unix` below (Darwin and Linux: `*at` calls, `libc::stat`, `DIR`
//! streams) or [`windows`] (Win32 wide-path calls and CRT descriptors). Every error carries a
//! Python errno (`errno` module numbering of the platform) as its raw OS error; Windows codes
//! are mapped at that boundary.

use std::ffi::{CStr, CString};
use std::io;
use std::sync::Arc;

use abi::Value;
use libc::c_int;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{BuiltinType, ErrArg, Exc, Gc, PyResult, Raised, Rt, buffer, bytes, exceptions, int, intern, list, tuple};

use crate::js_runtime::{arg, rust_text, type_error};

mod paths;
use paths::uv_call;

mod fd;
pub(super) use fd::{read_now, write_now};

/// One parsed `submit` call: owned values only, no VM references.
pub(super) enum Request {
    /// A path-based link, metadata or truncation operation.
    PathOp(paths::PathOp),
    /// `open(path, flags, mode)`: a new descriptor.
    Open { path: CString, flags: c_int, mode: c_int, handle: bool },
    /// A borrowed descriptor operation; owned input outlives the submitting VM turn.
    DescriptorOp(fd::Operation),
    /// `close(fd)`: closes (and so takes) the descriptor.
    Close(Descriptor),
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
    /// `realpath(path)`: the canonical absolute path.
    Realpath(CString),
    /// `access(path, mode)`.
    Access { path: CString, mode: c_int },
    /// Several system calls in one job ([`Whole`]).
    Whole(Whole),
}

/// The operations `fs.readFile` and `fs.writeFile` make of a path, run as one job: one trip
/// to the thread pool and one completion instead of one per system call. A failed call ends
/// the job with Node's error for it ([`Output::Failed`]); a descriptor the job opened is
/// closed on every path.
pub(super) enum Whole {
    /// `readFile(path, flags, named)`: open, read to the end, close. With `named` (Node's
    /// asynchronous `ReadFileJob`) a failed read names the path too.
    ReadFile { path: CString, flags: c_int, named: bool },
    /// `writeFile(path, flags, mode, data, flush)`: open, write all of `data`, `fsync` when
    /// `flush`, close.
    WriteFile { path: CString, flags: c_int, mode: c_int, data: Vec<u8>, flush: bool },
    /// `openRead(path, flags, mode, length, position)`: a `ReadStream`'s open and its first
    /// read. The descriptor is the caller's even when the read fails.
    OpenRead { path: CString, flags: c_int, mode: c_int, length: usize, position: i64 },
    /// `readClose(fd, length, position)`: a `ReadStream`'s read that closes the borrowed
    /// descriptor when it finds the end (0 bytes), as the stream's destroy would next.
    ReadClose { fd: c_int, length: usize, position: i64 },
    /// `writeClose(fd, data, position)`: a `WriteStream`'s last write, then the close its
    /// destroy would make.
    WriteClose { fd: c_int, data: Vec<u8>, position: i64 },
    /// `mkdirp(path, mode)`: `mkdir` with `recursive`. A missing parent is made before its
    /// child is tried again; an existing directory counts as made, but not by this call. The
    /// first directory it made, or `undefined`.
    MakeTree { path: CString, mode: c_int },
    /// `readFd(fd)`: a borrowed descriptor read from its position to the end, as Node's
    /// `readFile` of a descriptor: an `fstat` for the size, then reads.
    ReadFd(c_int),
    /// `writeFd(fd, data, flush)`: all of `data` written to a borrowed descriptor, then
    /// `fsync` when `flush`.
    WriteFd { fd: c_int, data: Vec<u8>, flush: bool },
    /// `readTree(path)`: `readdir` with `recursive`, breadth first as Node's
    /// `readdirRecursive`: each directory's sorted entries, then those of the directories
    /// (and links to directories) among them, in order.
    ReadTree(CString),
    /// `remove(path, recursive, force, maxRetries, retryDelay)`: `rm` as Node's
    /// `validateRmOptions` and `rimraf` run it: an `lstat`, then `unlink` or, for a
    /// directory with `recursive`, `rmtree`, retried after `EBUSY`, `EMFILE`, `ENFILE`,
    /// `ENOTEMPTY` and `EPERM` up to `maxRetries` times, `retryDelay` ms more each time.
    /// `force` ignores a missing path.
    Remove { path: CString, recursive: bool, force: bool, retries: u32, delay: u32 },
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
    /// One read: a Uint8Array that takes ownership of the worker's allocation.
    Chunk(Vec<u8>),
    /// `open`'s descriptor, closed if the output is dropped before [`materialize`].
    Fd { fd: Descriptor, handle: bool },
    /// `copyBytes`'s transferred byte count.
    Count(usize),
    /// `readAll`'s bytes.
    Bytes(Vec<u8>),
    /// `stat`'s fields.
    Stat(Stat),
    /// `statfs` counters, exposed as JS numbers or exact BigInts.
    StatFs { fields: [u64; 8], bigint: bool },
    /// `readdir`'s sorted `(name, S_IFMT bits)` pairs; the bits are 0 when unknown.
    Entries(Vec<(Vec<u8>, u32)>),
    /// `realpath`'s path.
    Path(Vec<u8>),
    /// A [`Whole`] job's failed system call: `uvException`'s syscall name, the path Node's
    /// message names (only for `open`), and the error.
    Failed { syscall: &'static str, path: Option<Vec<u8>>, error: io::Error },
    /// `openRead`'s descriptor and its read: `[fd, chunk or OSError]`.
    Opened { fd: Descriptor, read: io::Result<Vec<u8>> },
    /// `readClose`'s chunk and, when it was the end, the close: `[chunk, undefined]`,
    /// `[chunk, null]` (closed) or `[chunk, OSError]` (the close failed).
    ReadClosed { chunk: Vec<u8>, closed: Option<io::Result<()>> },
    /// `writeClose`'s close: `null`, or the close's `OSError`.
    WriteClosed(io::Result<()>),
    /// `readTree`'s directories: each one's path relative to the root (empty for the root)
    /// and its entries as [`Output::Entries`] has them.
    Tree(Vec<(Vec<u8>, Vec<(Vec<u8>, u32)>)>),
    /// `remove` of a directory without `recursive` (Node's `ERR_FS_EISDIR`).
    IsDirectory,
}

/// An owned descriptor number (POSIX, or a CRT descriptor on Windows), closed on drop.
pub(in crate::js_runtime) struct Descriptor(pub(super) c_int);

impl Descriptor {
    /// Gives up ownership: the number is the caller's to close.
    pub(super) fn into_raw(self) -> c_int {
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

/// The `os.stat_result` fields a `Stats` holds. Times are `(seconds, nanoseconds)` since the
/// Unix epoch; `birth` is `st_birthtime` (Darwin and Windows).
#[derive(Default)]
pub(in crate::js_runtime) struct Stat {
    pub(in crate::js_runtime) mode: u32,
    pub(in crate::js_runtime) ino: u128,
    pub(in crate::js_runtime) dev: i128,
    pub(in crate::js_runtime) nlink: u64,
    pub(in crate::js_runtime) uid: u32,
    pub(in crate::js_runtime) gid: u32,
    pub(in crate::js_runtime) size: i64,
    pub(in crate::js_runtime) blksize: i64,
    pub(in crate::js_runtime) blocks: i64,
    pub(in crate::js_runtime) rdev: i128,
    pub(in crate::js_runtime) atime: (i64, i64),
    pub(in crate::js_runtime) mtime: (i64, i64),
    pub(in crate::js_runtime) ctime: (i64, i64),
    pub(in crate::js_runtime) birth: Option<(i64, i64)>,
}

// ---------------------------------------------------------------------------------------
// VM side: arguments, results and errors.
// ---------------------------------------------------------------------------------------

/// Parses `submit`'s arguments (`args[0]` is the operation name) into an owned [`Request`].
///
/// # Errors
/// A JS `TypeError` for an unknown operation or an argument of the wrong type; `ValueError`
/// for a path with an embedded NUL; encoding errors.
pub(super) fn parse(rt: &mut Rt, args: &[Value]) -> PyResult<(Request, Option<Arc<Descriptor>>)> {
    let Some(op) = Gc::<Str>::downcast(arg(args, 0)) else {
        return Err(type_error(rt, "internal:fs operation must be a string"));
    };
    let op = rust_text(op);
    let target = arg(args, 1);
    let owner = objects::native::get::<super::handle::Owner>(&target);
    let lease = if op == "close" { None } else { owner.map(|owner| owner.lease(rt)).transpose()? };
    let target = lease.as_ref().map_or(target, |fd| crate::js_runtime::int_value(i64::from(fd.0)));
    let at = |i| if i == 1 { target } else { arg(args, i) };
    let request = match op.as_str() {
        "open" | "openHandle" => Request::Open {
            handle: op == "openHandle",
            path: path_arg(rt, at(1))?,
            flags: int32_arg(rt, at(2), "flags")?,
            mode: int32_arg(rt, at(3), "mode")?,
        },
        "fdRead" | "fdWrite" | "fdWritev" | "fsync" | "fdatasync" | "ftruncate" | "fchmod" | "fchown" | "futimes" => {
            let fd = int32_arg(rt, target, "fd")?;
            Request::DescriptorOp(fd::parse(rt, &op, fd, args)?)
        }
        "close" => {
            let fd = if let Some(owner) = owner {
                owner.close(rt)?
            } else {
                Descriptor(int32_arg(rt, target, "fd")?)
            };
            Request::Close(fd)
        }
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
        "stat" => Request::Stat {
            target: stat_target(rt, at(1))?,
            follow: bool_arg(rt, at(2), "follow")?,
        },
        "copyFile" | "chmod" | "lchmod" | "chown" | "lchown" | "link" | "symlink" | "readlink" | "mkdtemp" | "truncate" | "utimes"
        | "lutimes" | "statfs" => Request::PathOp(paths::parse(rt, &op, args)?),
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
        "realpath" => Request::Realpath(path_arg(rt, at(1))?),
        // `fs.realpath` (not `.native`): `..` folds before links are followed, as
        // `path.resolve` does.
        "realpathResolved" => Request::Realpath(lexical_absolute(&path_arg(rt, at(1))?)),
        "access" => Request::Access {
            path: path_arg(rt, at(1))?,
            mode: int32_arg(rt, at(2), "mode")?,
        },
        "readFile" => Request::Whole(Whole::ReadFile {
            path: path_arg(rt, at(1))?,
            flags: int32_arg(rt, at(2), "flags")?,
            named: at(3) == Value::TRUE,
        }),
        "writeFile" => Request::Whole(Whole::WriteFile {
            path: path_arg(rt, at(1))?,
            flags: int32_arg(rt, at(2), "flags")?,
            mode: int32_arg(rt, at(3), "mode")?,
            data: match Gc::<Str>::downcast(at(4)) {
                Some(text) => utf8_lossy(text),
                None => bytes_arg(rt, at(4))?,
            },
            flush: bool_arg(rt, at(5), "flush")?,
        }),
        "openRead" => Request::Whole(Whole::OpenRead {
            path: path_arg(rt, at(1))?,
            flags: int32_arg(rt, at(2), "flags")?,
            mode: int32_arg(rt, at(3), "mode")?,
            length: length_arg(rt, at(4))?,
            position: position_arg(rt, at(5))?,
        }),
        "mkdirp" => Request::Whole(Whole::MakeTree {
            path: path_arg(rt, at(1))?,
            mode: int32_arg(rt, at(2), "mode")?,
        }),
        "readTree" => Request::Whole(Whole::ReadTree(path_arg(rt, at(1))?)),
        "readFd" => Request::Whole(Whole::ReadFd(int32_arg(rt, at(1), "fd")?)),
        "writeFd" => Request::Whole(Whole::WriteFd {
            fd: int32_arg(rt, at(1), "fd")?,
            data: match Gc::<Str>::downcast(at(2)) {
                Some(text) => utf8_lossy(text),
                None => bytes_arg(rt, at(2))?,
            },
            flush: bool_arg(rt, at(3), "flush")?,
        }),
        "remove" => Request::Whole(Whole::Remove {
            path: path_arg(rt, at(1))?,
            recursive: bool_arg(rt, at(2), "recursive")?,
            force: bool_arg(rt, at(3), "force")?,
            retries: u32::try_from(integer(at(4)).unwrap_or(-1)).map_err(|_| type_error(rt, "internal:fs: invalid retry count"))?,
            delay: u32::try_from(integer(at(5)).unwrap_or(-1)).map_err(|_| type_error(rt, "internal:fs: invalid retry delay"))?,
        }),
        "readClose" => Request::Whole(Whole::ReadClose {
            fd: int32_arg(rt, at(1), "fd")?,
            length: length_arg(rt, at(2))?,
            position: position_arg(rt, at(3))?,
        }),
        "writeClose" => Request::Whole(Whole::WriteClose {
            fd: int32_arg(rt, at(1), "fd")?,
            data: bytes_arg(rt, at(2))?,
            position: position_arg(rt, at(3))?,
        }),
        _ => return Err(type_error(rt, format_args!("unknown internal:fs operation '{op}'"))),
    };
    Ok((request, lease))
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
        Output::Chunk(bytes) => crate::js_runtime::buffers::uint8_from_vec(rt, bytes),
        Output::Fd { fd, handle: false } => Ok(Value::int(i64::from(fd.into_raw())).expect("a descriptor is a small int")),
        Output::Fd { fd, handle: true } => super::handle::Owner::new_value(rt, Arc::new(fd)),
        Output::Count(count) => int::from_i128(rt, count as i128),
        Output::Bytes(data) => bytes::from_bytes(rt, &data),
        Output::Stat(st) => stat_object(rt, &st),
        Output::StatFs { fields, bigint } => {
            let object = dict::new(rt)?;
            let target = Gc::<Dict>::exact(object).expect("fresh dict");
            let keys = ["type", "bsize", "frsize", "blocks", "bfree", "bavail", "files", "ffree"];
            for (key, field) in keys.into_iter().zip(fields) {
                let value = if bigint {
                    let integer = int::from_i128(rt, i128::from(field))?;
                    crate::js_runtime::bigint::from_int(rt, integer)?
                } else {
                    Value::from_f64(field as f64)
                };
                set(rt, target, key, value)?;
            }
            Ok(object)
        }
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
        Output::Failed { syscall, path, error } => Err(node_failure(rt, syscall, path.as_deref(), error)),
        Output::Opened { fd, read } => {
            let fd = Value::int(i64::from(fd.into_raw())).expect("a descriptor is a small int");
            abi::rooted(rt, 1, |rt, roots| {
                let read = match read {
                    Ok(bytes) => crate::js_runtime::buffers::uint8_from_vec(rt, bytes)?,
                    Err(error) => os_error_value(rt, error),
                };
                roots.set(0, read);
                list::from_slice(rt, &[fd, roots[0]])
            })
        }
        Output::ReadClosed { chunk, closed } => abi::rooted(rt, 2, |rt, roots| {
            let chunk = crate::js_runtime::buffers::uint8_from_vec(rt, chunk)?;
            roots.set(0, chunk);
            let closed = match closed {
                None => Value::UNDEFINED,
                Some(Ok(())) => Value::NONE,
                Some(Err(error)) => os_error_value(rt, error),
            };
            roots.set(1, closed);
            list::from_slice(rt, &[roots[0], roots[1]])
        }),
        Output::WriteClosed(closed) => Ok(match closed {
            Ok(()) => Value::NONE,
            Err(error) => os_error_value(rt, error),
        }),
        // `node:fs` shapes these itself (`fs_native::shape_output`).
        Output::Tree(_) | Output::IsDirectory => Err(type_error(rt, "internal:fs: this operation's result is node:fs's to shape")),
    }
}

/// The `OSError` [`failure`] raises for `error`, as a value to hand back instead of throwing.
fn os_error_value(rt: &mut Rt, error: io::Error) -> Value {
    let _raised = failure(rt, error);
    rt.take_exception()
}

/// A nonnegative byte count argument.
fn length_arg(rt: &mut Rt, value: Value) -> PyResult<usize> {
    integer(value)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| type_error(rt, "internal:fs: invalid length"))
}

/// A file position argument: an integer of at least -1 (the current position).
fn position_arg(rt: &mut Rt, value: Value) -> PyResult<i64> {
    integer(value).filter(|n| *n >= -1).ok_or_else(|| type_error(rt, "internal:fs: invalid position"))
}

/// Throws Node's error for a failed system call of a [`Whole`] job: `internal:errors`'
/// `uvException(error, syscall, path)` (`ENOENT: no such file or directory, open 'x'`).
fn node_failure(rt: &mut Rt, syscall: &'static str, path: Option<&[u8]>, error: io::Error) -> Raised {
    let _raised = failure(rt, error);
    let exception = rt.take_exception();
    let thrown = abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, exception);
        let name = intern::intern_static(rt, syscall)?;
        roots.set(1, name);
        let count = match path {
            Some(path) => {
                let path = decode_path(rt, path)?;
                roots.set(2, path);
                3
            }
            None => 2,
        };
        let args = [roots[0], roots[1], roots[2]];
        crate::js_runtime::node::call_export(rt, "internal:errors", "uvException", &args[..count])
    });
    match thrown {
        Err(raised) => raised,
        Ok(_) => type_error(rt, "uvException returned instead of throwing"),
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

pub(super) fn bool_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<bool> {
    if value.is_bool() {
        Ok(value.as_bool())
    } else {
        Err(type_error(rt, format_args!("internal:fs: {what} must be a boolean")))
    }
}

/// Python's file system encoding error handler (`sys.getfilesystemencodeerrors()`).
const FS_ERRORS: &str = if cfg!(windows) { "surrogatepass" } else { "surrogateescape" };

/// A `stat` target: an integer is a borrowed descriptor (`fstat`), anything else a path.
pub(super) fn stat_target(rt: &mut Rt, value: Value) -> PyResult<StatTarget> {
    if integer(value).is_some() {
        Ok(StatTarget::Fd(int32_arg(rt, value, "fd")?))
    } else {
        Ok(StatTarget::Path(path_arg(rt, value)?))
    }
}

/// A path argument (a string, encoded with [`FS_ERRORS`], or Python bytes) as a C string.
/// Calls `f` with a stack-allocated NUL-terminated view of a short ASCII string path
/// without allocating a `CString` or looking up the filesystem encoding; `None` falls back.
#[cfg(unix)]
fn with_ascii_path<R>(value: Value, f: impl FnOnce(&CStr) -> R) -> Option<R> {
    let text = Gc::<Str>::exact(value)?;
    if !string::is_ascii(text) {
        return None;
    }
    let units = string::narrow_units(&text)?;
    if units.len() >= 512 || units.contains(&0) {
        return None;
    }
    let mut buf = [0u8; 512];
    buf[..units.len()].copy_from_slice(units);
    // SAFETY: `units` has no NUL byte and `buf[units.len()]` is 0.
    let cstr = unsafe { CStr::from_bytes_with_nul_unchecked(&buf[..=units.len()]) };
    Some(f(cstr))
}

/// Fast synchronous `stat`/`lstat` for a short ASCII string path; `None` falls back to `path_arg`.
#[cfg(unix)]
pub(super) fn stat_ascii_now(path: Value, follow: bool) -> Option<io::Result<Stat>> {
    with_ascii_path(path, |cstr| unix::stat_cstr(cstr, follow))
}

/// Fast synchronous `access(path, F_OK)` for a short ASCII string path; `None` falls back.
#[cfg(unix)]
pub(super) fn exists_ascii_now(path: Value) -> Option<bool> {
    with_ascii_path(path, unix::exists_cstr)
}

pub(super) fn path_arg(rt: &mut Rt, value: Value) -> PyResult<CString> {
    let (data, text) = if let Some(text) = Gc::<Str>::downcast(value) {
        if string::is_ascii(text)
            && let Some(units) = string::narrow_units(&text)
        {
            // ASCII is its own UTF-8 encoding, under either error handler.
            (units.to_vec(), true)
        } else {
            let errors = intern::intern_static(rt, FS_ERRORS)?;
            (string::encode(rt, text, Value::MISSING, errors)?, true)
        }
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

/// Node's `path.dirname` of a path's bytes: everything before its last separator (trailing
/// separators ignored), `/` (or `//`) for the root, `.` without a separator.
#[cfg(unix)]
fn dirname(path: &[u8]) -> Vec<u8> {
    let Some(&lead) = path.first() else {
        return b".".to_vec();
    };
    let rooted = lead == b'/';
    let mut end = None;
    let mut trailing = true;
    for index in (1..path.len()).rev() {
        if path[index] == b'/' {
            if !trailing {
                end = Some(index);
                break;
            }
        } else {
            trailing = false;
        }
    }
    match end {
        None if rooted => b"/".to_vec(),
        None => b".".to_vec(),
        Some(1) if rooted => b"//".to_vec(),
        Some(end) => path[..end].to_vec(),
    }
}

/// `path.dirname` of a path's (UTF-8) bytes on Windows: the parent the platform's path
/// grammar gives (drive and UNC roots are their own parent), `.` for a bare name.
#[cfg(windows)]
fn dirname(path: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(path).into_owned();
    match std::path::Path::new(&text).parent() {
        Some(parent) if parent.as_os_str().is_empty() => b".".to_vec(),
        Some(parent) => parent.to_string_lossy().into_owned().into_bytes(),
        None => path.to_vec(),
    }
}

/// `path` made absolute against the working directory and normalized without the file system
/// (`os.path.abspath`): `.` and empty components drop, `..` removes the one before it.
#[cfg(unix)]
fn lexical_absolute(path: &std::ffi::CStr) -> CString {
    use std::os::unix::ffi::OsStrExt;
    let path = path.to_bytes();
    let mut full = Vec::with_capacity(path.len() + 64);
    if !path.starts_with(b"/") {
        // A working directory that cannot be read leaves the path relative, as a failed
        // `getcwd` makes `os.path.abspath` raise before the call; the call then reports it.
        if let Ok(cwd) = std::env::current_dir() {
            full.extend_from_slice(cwd.as_os_str().as_bytes());
            full.push(b'/');
        }
    }
    full.extend_from_slice(path);
    let leading = full.iter().take_while(|&&byte| byte == b'/').count();
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in full.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." if parts.last().is_some_and(|last| *last != b"..") => {
                parts.pop();
            }
            b".." if leading > 0 => {}
            part => parts.push(part),
        }
    }
    let mut out: Vec<u8> = match leading {
        0 => Vec::new(),
        2 => b"//".to_vec(),
        _ => b"/".to_vec(),
    };
    out.extend_from_slice(&parts.join(&b'/'));
    if out.is_empty() {
        out.push(b'.');
    }
    CString::new(out).expect("joined from NUL-free parts")
}

/// `path` made absolute against the working directory and normalized lexically.
#[cfg(windows)]
fn lexical_absolute(path: &std::ffi::CStr) -> CString {
    let text = String::from_utf8_lossy(path.to_bytes()).into_owned();
    match std::path::absolute(&text) {
        Ok(absolute) => CString::new(absolute.to_string_lossy().into_owned()).expect("NUL-free path"),
        Err(_) => path.to_owned(),
    }
}

/// The UTF-8 bytes of a JS string as `Buffer.from(text, "utf8")` makes them: a lone surrogate
/// becomes U+FFFD.
pub(super) fn utf8_lossy(text: Gc<Str>) -> Vec<u8> {
    if let Some(units) = string::narrow_units(&text).filter(|_| string::is_ascii(text)) {
        return units.to_vec();
    }
    let mut out = Vec::with_capacity(string::len(text));
    for point in string::code_points(text) {
        let ch = char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER);
        out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
    }
    out
}

pub(super) fn decode_path(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    // Valid UTF-8 decodes the same under either error handler, without the codec lookup.
    if let Some((text, _)) = string::decode_utf8(rt, data, false)? {
        return Ok(text);
    }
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
        match self {
            Self::Whole(whole) => whole.execute(),
            request => unix::execute(request),
        }
    }

    /// Performs the operation. Runs on any thread; touches no VM state.
    ///
    /// # Errors
    /// The failing call's error, mapped to a Python errno (see [`failure`] for errors without
    /// one).
    #[cfg(windows)]
    pub(super) fn execute(self) -> io::Result<Output> {
        match self {
            Self::Whole(whole) => whole.execute(),
            request => windows::execute(request),
        }
    }
}

impl Whole {
    /// Runs the system calls in order, as the separate requests do. `readFile` and
    /// `writeFile` end at their first failure (after closing what they opened) as
    /// [`Output::Failed`]; the stream jobs fail as the call they replace would, and report
    /// the close they add in their output.
    fn execute(self) -> io::Result<Output> {
        let open = |path: CString, flags, mode| {
            let shown = path.as_bytes().to_vec();
            match (Request::Open { path, flags, mode, handle: false }).execute() {
                Ok(Output::Fd { fd, .. }) => Ok(fd),
                Ok(_) => unreachable!("open yields a descriptor"),
                Err(error) => Err(Output::Failed { syscall: "open", path: Some(shown), error }),
            }
        };
        let close = |fd: Descriptor| match (Request::Close(fd)).execute() {
            Ok(_) => None,
            Err(error) => Some(Output::Failed { syscall: "close", path: None, error }),
        };
        let close_borrowed = |fd: c_int| (Request::Close(Descriptor(fd))).execute().map(drop);
        Ok(match self {
            Self::MakeTree { path, mode } => {
                let shown = path.as_bytes().to_vec();
                let failed = |error| Output::Failed { syscall: "mkdir", path: Some(shown.clone()), error };
                let mut pending = vec![path.into_bytes()];
                let mut first: Option<Vec<u8>> = None;
                while let Some(target) = pending.pop() {
                    let name = CString::new(target.clone()).expect("parts of a NUL-free path");
                    match (Request::Mkdir { path: name.clone(), mode }).execute() {
                        Ok(_) => {
                            first.get_or_insert(target);
                        }
                        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                            let parent = dirname(&target);
                            if target.is_empty() || parent == target {
                                return Ok(failed(error));
                            }
                            pending.push(target);
                            pending.push(parent);
                        }
                        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
                            match (Request::Stat { target: StatTarget::Path(name), follow: true }).execute() {
                                Ok(Output::Stat(st)) if st.mode & 0o170_000 == 0o040_000 => {}
                                _ => return Ok(failed(error)),
                            }
                        }
                        Err(error) => return Ok(failed(error)),
                    }
                }
                first.map_or(Output::Unit, Output::Path)
            }
            Self::OpenRead { path, flags, mode, length, position } => {
                let fd = match (Request::Open { path, flags, mode, handle: false }).execute()? {
                    Output::Fd { fd, .. } => fd,
                    _ => unreachable!("open yields a descriptor"),
                };
                let read = fd::Operation::read(fd.0, length, position).execute().map(|output| match output {
                    Output::Chunk(bytes) => bytes,
                    _ => unreachable!("a read yields its bytes"),
                });
                Output::Opened { fd, read }
            }
            Self::ReadClose { fd, length, position } => {
                let chunk = match fd::Operation::read(fd, length, position).execute()? {
                    Output::Chunk(bytes) => bytes,
                    _ => unreachable!("a read yields its bytes"),
                };
                let closed = chunk.is_empty().then(|| close_borrowed(fd));
                Output::ReadClosed { chunk, closed }
            }
            Self::WriteClose { fd, data, position } if position < 0 => {
                (Request::WriteAll { fd, data }).execute()?;
                Output::WriteClosed(close_borrowed(fd))
            }
            Self::WriteClose { fd, data, mut position } => {
                // Positioned writes: a short write is followed by one for the rest.
                let mut written = 0;
                while written < data.len() {
                    let rest = data[written..].to_vec();
                    let count = match fd::Operation::write(fd, rest, position).execute()? {
                        Output::Count(count) => count,
                        _ => unreachable!("a write yields its count"),
                    };
                    if count == 0 {
                        return Err(io::Error::from_raw_os_error(libc::EIO));
                    }
                    written += count;
                    position += count as i64;
                }
                Output::WriteClosed(close_borrowed(fd))
            }
            Self::ReadFd(fd) => {
                if let Err(error) = (Request::Stat { target: StatTarget::Fd(fd), follow: true }).execute() {
                    return Ok(Output::Failed { syscall: "fstat", path: None, error });
                }
                match (Request::Read { fd, offset: 0, limit: usize::MAX, once: false }).execute() {
                    Ok(output) => output,
                    Err(error) => Output::Failed { syscall: "read", path: None, error },
                }
            }
            Self::WriteFd { fd, data, flush } => {
                if let Err(error) = (Request::WriteAll { fd, data }).execute() {
                    return Ok(Output::Failed { syscall: "write", path: None, error });
                }
                if flush && let Err(error) = fd::Operation::fsync(fd).execute() {
                    return Ok(Output::Failed { syscall: "fsync", path: None, error });
                }
                Output::Unit
            }
            Self::ReadTree(root) => {
                let failed = |dir: &[u8], error| Output::Failed { syscall: "scandir", path: Some(dir.to_vec()), error };
                let mut tree: Vec<(Vec<u8>, Vec<(Vec<u8>, u32)>)> = Vec::new();
                let mut pending = std::collections::VecDeque::from([Vec::new()]);
                let separator = if cfg!(windows) { b'\\' } else { b'/' };
                let join = |base: &[u8], name: &[u8]| {
                    let mut joined = Vec::with_capacity(base.len() + name.len() + 1);
                    joined.extend_from_slice(base);
                    if !base.is_empty() && !base.ends_with(&[separator]) && !(cfg!(windows) && base.ends_with(b"/")) {
                        joined.push(separator);
                    }
                    joined.extend_from_slice(name);
                    joined
                };
                while let Some(relative) = pending.pop_front() {
                    let dir = if relative.is_empty() { root.as_bytes().to_vec() } else { join(root.as_bytes(), &relative) };
                    let name = CString::new(dir.clone()).expect("joined from NUL-free parts");
                    let entries = match (Request::Readdir(name)).execute() {
                        Ok(Output::Entries(entries)) => entries,
                        Ok(_) => unreachable!("readdir yields entries"),
                        Err(error) => return Ok(failed(&dir, error)),
                    };
                    for (entry, bits) in &entries {
                        // A link (or an entry of unknown type) to a directory is walked too
                        // (nodejs/node#52663).
                        let directory = *bits == 0o040_000
                            || ((*bits == 0o120_000 || *bits == 0)
                                && matches!(
                                    (Request::Stat { target: StatTarget::Path(CString::new(join(&dir, entry)).expect("NUL-free")), follow: true }).execute(),
                                    Ok(Output::Stat(st)) if st.mode & 0o170_000 == 0o040_000
                                ));
                        if directory {
                            pending.push_back(join(&relative, entry));
                        }
                    }
                    tree.push((relative, entries));
                }
                Output::Tree(tree)
            }
            Self::Remove { path, recursive, force, retries, delay } => {
                let shown = path.as_bytes().to_vec();
                let missing = |error: &io::Error| error.raw_os_error() == Some(libc::ENOENT);
                let st = match (Request::Stat { target: StatTarget::Path(path.clone()), follow: false }).execute() {
                    Ok(Output::Stat(st)) => st,
                    Ok(_) => unreachable!("stat yields its fields"),
                    Err(error) if force && missing(&error) => return Ok(Output::Unit),
                    Err(error) => return Ok(Output::Failed { syscall: "lstat", path: Some(shown), error }),
                };
                let directory = st.mode & 0o170_000 == 0o040_000;
                if directory && !recursive {
                    return Ok(Output::IsDirectory);
                }
                let mut attempt = 0;
                loop {
                    let (removed, syscall) = if directory {
                        ((Request::Rmtree(path.clone())).execute(), "rm")
                    } else {
                        ((Request::Unlink(path.clone())).execute(), "unlink")
                    };
                    let error = match removed {
                        Ok(_) => return Ok(Output::Unit),
                        Err(error) if missing(&error) => return Ok(Output::Unit),
                        Err(error) => error,
                    };
                    let retryable = matches!(
                        error.raw_os_error(),
                        Some(libc::EBUSY | libc::EMFILE | libc::ENFILE | libc::ENOTEMPTY | libc::EPERM)
                    );
                    if attempt >= retries || !retryable {
                        return Ok(Output::Failed { syscall, path: Some(shown), error });
                    }
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(u64::from(delay) * u64::from(attempt)));
                }
            }
            Self::ReadFile { path, flags, named } => {
                let shown = named.then(|| path.as_bytes().to_vec());
                let fd = match open(path, flags, 0o666) {
                    Ok(fd) => fd,
                    Err(failed) => return Ok(failed),
                };
                let read = (Request::Read { fd: fd.0, offset: 0, limit: usize::MAX, once: false }).execute();
                let closed = close(fd);
                match read {
                    Ok(output) => closed.unwrap_or(output),
                    Err(error) => Output::Failed { syscall: "read", path: shown, error },
                }
            }
            Self::WriteFile { path, flags, mode, data, flush } => {
                let fd = match open(path, flags, mode) {
                    Ok(fd) => fd,
                    Err(failed) => return Ok(failed),
                };
                let written = (Request::WriteAll { fd: fd.0, data })
                    .execute()
                    .map_err(|error| ("write", error))
                    .and_then(|_| {
                        if flush {
                            fd::Operation::fsync(fd.0).execute().map(drop).map_err(|error| ("fsync", error))
                        } else {
                            Ok(())
                        }
                    });
                let closed = close(fd);
                match written {
                    Ok(()) => closed.unwrap_or(Output::Unit),
                    Err((syscall, error)) => Output::Failed { syscall, path: None, error },
                }
            }
        })
    }
}

#[cfg(windows)]
mod windows;

/// Converts an owned filesystem path for APIs that take `std::path::Path` on Windows.
#[cfg(windows)]
pub(super) fn windows_path(path: &std::ffi::CStr) -> std::path::PathBuf {
    use std::os::windows::ffi::OsStringExt;

    let wide = windows::wide(path);
    std::ffi::OsString::from_wide(&wide[..wide.len() - 1]).into()
}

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
            Request::Open { path, flags, mode, handle } => {
                open_at(libc::AT_FDCWD, &path, flags, mode).map(|fd| Output::Fd { fd: Descriptor(fd.into_raw_fd()), handle })
            }
            Request::Close(fd) => close_raw(fd.into_raw()).map(unit),
            Request::DescriptorOp(op) => op.execute(),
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
            Request::PathOp(op) => op.execute(),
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
            Request::Realpath(path) => std::fs::canonicalize(OsStr::from_bytes(path.as_bytes()))
                .map(|p| Output::Path(p.into_os_string().into_vec())),
            Request::Access { path, mode } => {
                // SAFETY: `path` is a valid NUL-terminated string.
                check(unsafe { libc::access(path.as_ptr(), mode) }).map(unit)
            }
            Request::Whole(_) => unreachable!("`Request::execute` runs whole jobs"),
        }
    }

    /// `stat`/`lstat` of a NUL-terminated path without heap allocation.
    pub(super) fn stat_cstr(path: &CStr, follow: bool) -> io::Result<Stat> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `path` is NUL-terminated; `st` is writable storage for one `stat`.
        let status = unsafe {
            if follow {
                libc::stat(path.as_ptr(), st.as_mut_ptr())
            } else {
                libc::lstat(path.as_ptr(), st.as_mut_ptr())
            }
        };
        check(status)?;
        // SAFETY: the call succeeded and filled `st`.
        Ok(fields(&unsafe { st.assume_init() }))
    }

    /// `access(path, F_OK)` of a NUL-terminated path without heap allocation.
    pub(super) fn exists_cstr(path: &CStr) -> bool {
        // SAFETY: `path` is NUL-terminated.
        unsafe { libc::access(path.as_ptr(), libc::F_OK) == 0 }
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
            blocks: i64::from(st.st_blocks),
            rdev: i128::from(st.st_rdev),
            atime: (st.st_atime, i64::from(st.st_atime_nsec)),
            mtime: (st.st_mtime, i64::from(st.st_mtime_nsec)),
            ctime: (st.st_ctime, i64::from(st.st_ctime_nsec)),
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
    pub(super) fn retry<T: Copy + PartialEq + From<i8>>(mut call: impl FnMut() -> T) -> io::Result<T> {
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
}

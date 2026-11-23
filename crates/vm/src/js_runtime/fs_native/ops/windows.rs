//! The Windows operations: Win32 calls on wide (UTF-16) paths, and CRT descriptors for the
//! descriptor operations, as Node (libuv's CRT descriptors) and Python's `nt` use them.
//!
//! Paths arrive as Python's Windows file system encoding (UTF-8 with `surrogatepass`, i.e.
//! WTF-8) and results leave the same way. Win32 error codes become Python errnos with
//! CPython's `winerror_to_errno`; CRT calls already report errnos. Behaviour follows `nt`:
//! `stat` is `win32_xstat` (reparse points, the `FindFirstFileW` fallback, executable
//! extensions), `readdir` is `listdir`'s `FindFirstFileW` walk, `unlink` removes directory
//! links with `RemoveDirectoryW`, `rmtree` is `shutil`'s non-descriptor walk, `copyFile` is
//! `shutil.copyfile`'s read/write loop, `realpath` is `GetFinalPathNameByHandleW` of the
//! absolute path. Where Node and Python differ, Node wins as on POSIX: `rename` replaces an
//! existing target, `access` reports `EPERM` for writing a read-only file, `ctime` is the
//! change time and `birthtime` the creation time, `blksize` is 4096 and `blocks` the
//! allocation size in 512-byte units.

use std::ffi::{CStr, c_void};
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

use libc::c_int;

use super::{Descriptor, Output, Request, Stat, StatTarget};

type Handle = RawHandle;
type Bool = i32;

const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;

const FILE_READ_ATTRIBUTES: u32 = 0x0080;
const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

const FILE_ATTRIBUTE_READONLY: u32 = 0x0001;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// `IsReparseTagNameSurrogate`: the tag names another entry (links, junctions).
const REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;

const FILE_TYPE_UNKNOWN: u32 = 0;
const FILE_TYPE_DISK: u32 = 1;
const FILE_TYPE_CHAR: u32 = 2;
const FILE_TYPE_PIPE: u32 = 3;

const FILE_BASIC_INFO_CLASS: c_int = 0;
const FILE_STANDARD_INFO_CLASS: c_int = 1;
const FILE_ATTRIBUTE_TAG_INFO_CLASS: c_int = 9;

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_NO_MORE_FILES: u32 = 18;
const ERROR_SHARING_VIOLATION: u32 = 32;

/// Python's `S_IF*` values (the CRT lacks `S_IFLNK`).
const S_IFMT: u32 = 0o170_000;
const S_IFIFO: u32 = 0o010_000;
const S_IFCHR: u32 = 0o020_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;

/// `W_OK` for `access`.
const W_OK: c_int = 2;

/// The largest count one CRT `_read`/`_write` asks for.
const IO_MAX: usize = c_int::MAX as usize;
/// `readAll`'s read size when the size is unknown (the synchronous `readAll`'s).
const READ_CHUNK: usize = 65536;
/// `shutil.COPY_BUFSIZE` on Windows.
const COPY_BUFSIZE: usize = 1024 * 1024;
/// 100 ns intervals between 1601-01-01 and 1970-01-01.
const EPOCH_DIFFERENCE: i64 = 116_444_736_000_000_000;

#[repr(C)]
#[derive(Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
struct ByHandleFileInformation {
    attributes: u32,
    creation: FileTime,
    access: FileTime,
    write: FileTime,
    volume_serial: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

#[repr(C)]
#[allow(dead_code, reason = "Win32 layout: every field must be present, not all are read")]
struct FileBasicInfo {
    creation: i64,
    access: i64,
    write: i64,
    change: i64,
    attributes: u32,
}

#[repr(C)]
#[allow(dead_code, reason = "Win32 layout: every field must be present, not all are read")]
struct FileStandardInfo {
    allocation: i64,
    end_of_file: i64,
    links: u32,
    delete_pending: u8,
    directory: u8,
}

#[repr(C)]
struct FileAttributeTagInfo {
    attributes: u32,
    reparse_tag: u32,
}

#[repr(C)]
#[allow(dead_code, reason = "Win32 layout: every field must be present, not all are read")]
struct FindData {
    attributes: u32,
    creation: FileTime,
    access: FileTime,
    write: FileTime,
    size_high: u32,
    size_low: u32,
    /// The reparse tag when `attributes` has `FILE_ATTRIBUTE_REPARSE_POINT`.
    reserved0: u32,
    reserved1: u32,
    name: [u16; 260],
    alternate: [u16; 14],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, security: *mut c_void, disposition: u32, flags: u32, template: Handle) -> Handle;
    fn GetFileType(file: Handle) -> u32;
    fn GetFileInformationByHandle(file: Handle, info: *mut ByHandleFileInformation) -> Bool;
    fn GetFileInformationByHandleEx(file: Handle, class: c_int, info: *mut c_void, size: u32) -> Bool;
    fn GetLastError() -> u32;
    fn FindFirstFileW(name: *const u16, data: *mut FindData) -> Handle;
    fn FindNextFileW(find: Handle, data: *mut FindData) -> Bool;
    fn FindClose(find: Handle) -> Bool;
    fn CreateDirectoryW(name: *const u16, security: *mut c_void) -> Bool;
    fn RemoveDirectoryW(name: *const u16) -> Bool;
    fn DeleteFileW(name: *const u16) -> Bool;
    fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> Bool;
    fn GetFileAttributesW(name: *const u16) -> u32;
    fn GetFullPathNameW(name: *const u16, length: u32, buffer: *mut u16, file_part: *mut *mut u16) -> u32;
    fn GetFinalPathNameByHandleW(file: Handle, buffer: *mut u16, length: u32, flags: u32) -> u32;
}

unsafe extern "C" {
    /// The UCRT's per-thread `errno` slot.
    fn _errno() -> *mut c_int;
}

pub(super) fn execute(request: Request) -> io::Result<Output> {
    let unit = |()| Output::Unit;
    match request {
        Request::Open { path, flags, mode } => open(&wide(&path), flags, mode).map(|fd| Output::Fd(Descriptor(fd))),
        Request::Close(fd) => crt(
            // SAFETY: closing a CRT descriptor number has no memory-safety preconditions.
            unsafe { libc::close(fd) },
        )
        .map(|_| Output::Unit),
        Request::ReadAll(fd) => read_all(fd).map(Output::Bytes),
        Request::WriteAll { fd, data } => write_all(fd, &data).map(unit),
        Request::Stat { target: StatTarget::Fd(fd), .. } => stat_fd(fd).map(Output::Stat),
        Request::Stat { target: StatTarget::Path(path), follow } => stat_path(&wide(&path), follow).map(Output::Stat),
        Request::Readdir(path) => read_dir(&wide(&path)).map(Output::Entries),
        Request::Mkdir { path, .. } => {
            // The mode is ignored on Windows, as Node and `nt` (but for 0o700) do.
            let path = wide(&path);
            // SAFETY: `path` is NUL-terminated; a null security descriptor is the default.
            win(unsafe { CreateDirectoryW(path.as_ptr(), core::ptr::null_mut()) }).map(unit)
        }
        Request::Unlink(path) => unlink(&wide(&path)).map(unit),
        Request::Rmdir(path) => remove_dir(&wide(&path)).map(unit),
        Request::Rmtree(path) => rmtree(wide(&path)).map(unit),
        Request::Rename { from, to } => {
            let (from, to) = (wide(&from), wide(&to));
            // SAFETY: both are NUL-terminated.
            win(unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING) }).map(unit)
        }
        Request::CopyFile { from, to, exclusive } => copy_file(&wide(&from), &wide(&to), exclusive).map(unit),
        Request::Realpath(path) => realpath(&wide(&path)).map(|path| Output::Path(narrow(&path))),
        Request::Access { path, mode } => access(&wide(&path), mode).map(unit),
    }
}

// ---------------------------------------------------------------------------------------
// Errors.
// ---------------------------------------------------------------------------------------

/// CPython's `winerror_to_errno` (`PC/errmap.h`).
const fn winerror_to_errno(code: u32) -> c_int {
    // FACILITY_WIN32 HRESULTs carry the Win32 code.
    let code = if code & 0xFFFF_0000 == 0x8007_0000 { code & 0xFFFF } else { code };
    if code >= 10000 && code < 12000 {
        // Winsock codes are errno values; the ones with C counterparts lose the 10000.
        return match code {
            10004 | 10009 | 10013 | 10014 | 10022 | 10024 => (code - 10000) as c_int,
            _ => code as c_int,
        };
    }
    match code {
        2 | 3 | 15 | 18 | 53 | 67 | 161 | 206 => libc::ENOENT,
        10 => libc::E2BIG,
        11 | 188..=202 => libc::ENOEXEC,
        6 | 114 | 130 => libc::EBADF,
        128 | 129 => libc::ECHILD,
        89 | 164 | 215 => libc::EAGAIN,
        7..=9 | 1816 => libc::ENOMEM,
        5 | 16 | 19..=36 | 65 | 82 | 83 | 108 | 132 | 158 | 167 => libc::EACCES,
        80 | 183 => libc::EEXIST,
        17 => libc::EXDEV,
        267 => libc::ENOTDIR,
        4 => libc::EMFILE,
        112 => libc::ENOSPC,
        109 | 232 => libc::EPIPE,
        145 => libc::ENOTEMPTY,
        1113 => libc::EILSEQ,
        _ => libc::EINVAL,
    }
}

/// Converts an OS completion or filesystem failure to the shared errno representation.
pub(in crate::js_runtime::fs_native) fn win_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(winerror_to_errno(code))
}

fn last_code() -> u32 {
    // SAFETY: reading this thread's last-error value has no preconditions.
    unsafe { GetLastError() }
}

fn last_win_error() -> io::Error {
    win_error(last_code())
}

/// A Win32 `BOOL` result: the mapped last error when it is false.
fn win(result: Bool) -> io::Result<()> {
    if result == 0 { Err(last_win_error()) } else { Ok(()) }
}

/// A CRT result: the CRT's `errno` when it is -1.
fn crt(result: c_int) -> io::Result<c_int> {
    if result == -1 {
        // SAFETY: `_errno` returns this thread's errno slot.
        Err(io::Error::from_raw_os_error(unsafe { *_errno() }))
    } else {
        Ok(result)
    }
}

// ---------------------------------------------------------------------------------------
// Paths.
// ---------------------------------------------------------------------------------------

/// The NUL-terminated UTF-16 of a WTF-8 path (lone surrogates kept; bytes that are not
/// generalized UTF-8 become U+FFFD).
fn wide(path: &CStr) -> Vec<u16> {
    let bytes = path.to_bytes();
    let mut out = Vec::with_capacity(bytes.len() + 1);
    let mut index = 0;
    while index < bytes.len() {
        let lead = bytes[index];
        let (length, initial) = match lead {
            0x00..=0x7F => (1, u32::from(lead)),
            0xC2..=0xDF => (2, u32::from(lead & 0x1F)),
            0xE0..=0xEF => (3, u32::from(lead & 0x0F)),
            0xF0..=0xF4 => (4, u32::from(lead & 0x07)),
            _ => (0, 0),
        };
        let mut point = initial;
        let valid = length > 0
            && index + length <= bytes.len()
            && bytes[index + 1..index + length].iter().all(|&byte| byte & 0xC0 == 0x80);
        if valid {
            for &byte in &bytes[index + 1..index + length] {
                point = point << 6 | u32::from(byte & 0x3F);
            }
        }
        let shortest = match length {
            2 => 0x80,
            3 => 0x800,
            4 => 0x1_0000,
            _ => 0,
        };
        if !valid || point < shortest || point > 0x10_FFFF {
            out.push(0xFFFD);
            index += 1;
            continue;
        }
        index += length;
        if point >= 0x1_0000 {
            let offset = point - 0x1_0000;
            out.push(0xD800 | (offset >> 10) as u16);
            out.push(0xDC00 | (offset & 0x3FF) as u16);
        } else {
            out.push(point as u16);
        }
    }
    out.push(0);
    out
}

/// The WTF-8 of UTF-16 (without a terminator); lone surrogates become their 3-byte form, as
/// `surrogatepass` encodes them.
fn narrow(units: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    for unit in char::decode_utf16(units.iter().copied()) {
        match unit {
            Ok(c) => {
                let mut buffer = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
            }
            Err(error) => {
                let point = error.unpaired_surrogate();
                out.extend_from_slice(&[0xE0 | (point >> 12) as u8, 0x80 | ((point >> 6) & 0x3F) as u8, 0x80 | (point & 0x3F) as u8]);
            }
        }
    }
    out
}

/// `units` without its NUL terminator.
fn text(units: &[u16]) -> &[u16] {
    units.strip_suffix(&[0]).unwrap_or(units)
}

/// `ntpath.join(directory, name)`, NUL-terminated.
fn join(directory: &[u16], name: &[u16]) -> Vec<u16> {
    let directory = text(directory);
    let mut out = Vec::with_capacity(directory.len() + name.len() + 2);
    out.extend_from_slice(directory);
    if !matches!(directory.last(), None | Some(&0x5C | &0x2F | &0x3A)) {
        out.push(u16::from(b'\\'));
    }
    out.extend_from_slice(text(name));
    out.push(0);
    out
}

/// Calls a Win32 function that fills a UTF-16 buffer and returns the length written, or the
/// size needed (terminator included) when the buffer is too small, or 0 on failure.
fn fill_wide(mut call: impl FnMut(*mut u16, u32) -> u32) -> io::Result<Vec<u16>> {
    let mut buffer = vec![0u16; 512];
    loop {
        let length = call(buffer.as_mut_ptr(), buffer.len() as u32) as usize;
        if length == 0 {
            return Err(last_win_error());
        }
        if length < buffer.len() {
            buffer.truncate(length);
            return Ok(buffer);
        }
        buffer.resize(length, 0);
    }
}

// ---------------------------------------------------------------------------------------
// Descriptors.
// ---------------------------------------------------------------------------------------

/// `os.open`: `_wopen` with `O_NOINHERIT`, binary unless `O_TEXT` is asked for (Node's
/// descriptors are binary).
fn open(path: &[u16], flags: c_int, mode: c_int) -> io::Result<c_int> {
    let flags = flags | libc::O_NOINHERIT | if flags & libc::O_TEXT == 0 { libc::O_BINARY } else { 0 };
    // SAFETY: `path` is NUL-terminated; the mode is the variadic argument.
    crt(unsafe { libc::wopen(path.as_ptr(), flags, mode) })
}

/// The Win32 handle behind a CRT descriptor (`EBADF` when there is none).
fn os_handle(fd: c_int) -> io::Result<Handle> {
    // SAFETY: looking a descriptor up has no memory-safety preconditions.
    let handle = unsafe { libc::get_osfhandle(fd) };
    if handle == -1 || handle == -2 {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    Ok(handle as Handle)
}

fn read_into(fd: c_int, buffer: *mut u8, count: usize) -> io::Result<usize> {
    // SAFETY: the caller passes `count` writable bytes at `buffer`.
    crt(unsafe { libc::read(fd, buffer.cast(), count.min(IO_MAX) as u32) }).map(|n| n as usize)
}

fn write_all(fd: c_int, data: &[u8]) -> io::Result<()> {
    let mut offset = 0;
    while offset < data.len() {
        let rest = &data[offset..];
        // SAFETY: `rest` is readable for its length.
        offset += crt(unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len().min(IO_MAX) as u32) })? as usize;
    }
    Ok(())
}

fn reserve(data: &mut Vec<u8>, additional: usize) -> io::Result<()> {
    data.try_reserve(additional).map_err(|_| io::Error::from_raw_os_error(libc::ENOMEM))
}

/// The synchronous `readAll`: reads of the `fstat` size (64 KiB when none) to end of file,
/// a small probe read after a full buffer.
fn read_all(fd: c_int) -> io::Result<Vec<u8>> {
    let size = stat_fd(fd)?.size;
    let chunk = if size > 0 { usize::try_from(size).unwrap_or(IO_MAX).min(IO_MAX) } else { READ_CHUNK };
    let mut data = Vec::new();
    reserve(&mut data, chunk)?;
    loop {
        if data.len() == data.capacity() {
            let mut probe = [0u8; 32];
            let count = read_into(fd, probe.as_mut_ptr(), probe.len())?;
            if count == 0 {
                return Ok(data);
            }
            reserve(&mut data, chunk.max(count))?;
            data.extend_from_slice(&probe[..count]);
            continue;
        }
        let spare = data.capacity() - data.len();
        // SAFETY: the spare capacity starts at `len` and is `spare` bytes long.
        let count = read_into(fd, unsafe { data.as_mut_ptr().add(data.len()) }, spare)?;
        if count == 0 {
            return Ok(data);
        }
        // SAFETY: `_read` initialized `count <= spare` bytes past `len`.
        unsafe { data.set_len(data.len() + count) };
    }
}

// ---------------------------------------------------------------------------------------
// stat.
// ---------------------------------------------------------------------------------------

/// `CreateFileW(path, access, share all, OPEN_EXISTING, flags)`; the Win32 code on failure.
fn open_handle(path: &[u16], access: u32, flags: u32) -> Result<OwnedHandle, u32> {
    // SAFETY: `path` is NUL-terminated; null security and template are allowed.
    let handle = unsafe { CreateFileW(path.as_ptr(), access, FILE_SHARE_ALL, core::ptr::null_mut(), OPEN_EXISTING, flags, core::ptr::null_mut()) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(last_code());
    }
    // SAFETY: `CreateFileW` returned a new handle nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// `GetFileInformationByHandleEx(class)` into a `T`; `None` when it fails.
fn handle_info<T>(handle: Handle, class: c_int) -> Option<T> {
    let mut info = MaybeUninit::<T>::zeroed();
    // SAFETY: `info` is writable storage of the class's structure size.
    let ok = unsafe { GetFileInformationByHandleEx(handle, class, info.as_mut_ptr().cast(), size_of::<T>() as u32) };
    // SAFETY: the call filled it (and zeroed storage is a valid value of these PODs anyway).
    (ok != 0).then(|| unsafe { info.assume_init() })
}

/// A FILETIME-style count (100 ns since 1601) as Unix `(seconds, nanoseconds)`.
const fn unix_time(ticks: i64) -> (i64, i64) {
    let since = ticks - EPOCH_DIFFERENCE;
    (since.div_euclid(10_000_000), since.rem_euclid(10_000_000) * 100)
}

const fn ticks(time: FileTime) -> i64 {
    ((time.high as i64) << 32) | time.low as i64
}

/// `_Py_attribute_data_to_stat`'s mode: directory or regular file, read-only or not.
const fn attribute_mode(attributes: u32) -> u32 {
    let kind = if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 { S_IFDIR | 0o111 } else { S_IFREG };
    kind | if attributes & FILE_ATTRIBUTE_READONLY != 0 { 0o444 } else { 0o666 }
}

/// A stat of only a mode (a character device, pipe or unknown handle).
fn mode_only(mode: u32) -> Stat {
    Stat { mode, ..Stat::default() }
}

/// `fstat` of a handle: `GetFileType`, then the by-handle information for disk files.
fn stat_handle(handle: Handle) -> io::Result<Stat> {
    // SAFETY: `handle` is open.
    let kind = unsafe { GetFileType(handle) };
    if kind != FILE_TYPE_DISK {
        if kind == FILE_TYPE_UNKNOWN {
            let code = last_code();
            if code != 0 {
                return Err(win_error(code));
            }
        }
        return Ok(mode_only(match kind {
            FILE_TYPE_CHAR => S_IFCHR,
            FILE_TYPE_PIPE => S_IFIFO,
            _ => 0,
        }));
    }
    let mut info = MaybeUninit::<ByHandleFileInformation>::zeroed();
    // SAFETY: `handle` is open; `info` is writable storage for the structure.
    win(unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) })?;
    // SAFETY: the call succeeded and filled it.
    let info = unsafe { info.assume_init() };
    let (access, write, change, creation) = match handle_info::<FileBasicInfo>(handle, FILE_BASIC_INFO_CLASS) {
        Some(basic) => (basic.access, basic.write, basic.change, basic.creation),
        None => (ticks(info.access), ticks(info.write), ticks(info.creation), ticks(info.creation)),
    };
    let blocks = handle_info::<FileStandardInfo>(handle, FILE_STANDARD_INFO_CLASS).map_or(0, |standard| standard.allocation >> 9);
    Ok(Stat {
        mode: attribute_mode(info.attributes),
        ino: u128::from(info.index_high) << 32 | u128::from(info.index_low),
        dev: i128::from(info.volume_serial),
        nlink: u64::from(info.links),
        uid: 0,
        gid: 0,
        size: (i64::from(info.size_high) << 32) | i64::from(info.size_low),
        blksize: 4096,
        blocks,
        rdev: 0,
        atime: unix_time(access),
        mtime: unix_time(write),
        ctime: unix_time(change),
        birth: Some(unix_time(creation)),
    })
}

/// `os.fstat(fd)`.
fn stat_fd(fd: c_int) -> io::Result<Stat> {
    stat_handle(os_handle(fd)?)
}

/// Whether `win32_xstat` marks the file executable: a `.exe`, `.bat`, `.cmd` or `.com` name.
fn executable_name(path: &[u16]) -> bool {
    let path = text(path);
    let Some(dot) = path.iter().rposition(|&unit| unit == u16::from(b'.')) else {
        return false;
    };
    let extension: Vec<u16> = path[dot..]
        .iter()
        .map(|&unit| if (u16::from(b'A')..=u16::from(b'Z')).contains(&unit) { unit + 32 } else { unit })
        .collect();
    [".exe", ".bat", ".cmd", ".com"].iter().any(|candidate| candidate.encode_utf16().eq(extension.iter().copied()))
}

/// `os.stat(path)` / `os.lstat(path)` (`win32_xstat_impl`): the entry's handle (a link's own
/// when not following, unless the reparse point names nothing), `FindFirstFileW`'s data when
/// the entry cannot be opened.
fn stat_path(path: &[u16], follow: bool) -> io::Result<Stat> {
    let flags = FILE_FLAG_BACKUP_SEMANTICS | if follow { 0 } else { FILE_FLAG_OPEN_REPARSE_POINT };
    let handle = match open_handle(path, FILE_READ_ATTRIBUTES, flags) {
        Ok(handle) => handle,
        Err(code @ (ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)) => return stat_from_find(path, follow, code),
        Err(code) => return Err(win_error(code)),
    };
    let mut link = false;
    let handle = if follow {
        handle
    } else {
        let Some(tag) = handle_info::<FileAttributeTagInfo>(handle.as_raw_handle(), FILE_ATTRIBUTE_TAG_INFO_CLASS) else {
            return Err(last_win_error());
        };
        if tag.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            handle
        } else if tag.reparse_tag & REPARSE_TAG_NAME_SURROGATE == 0 {
            // Not a link: stat what it stands for.
            drop(handle);
            open_handle(path, FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS).map_err(win_error)?
        } else {
            link = tag.reparse_tag == IO_REPARSE_TAG_SYMLINK;
            handle
        }
    };
    let mut st = stat_handle(handle.as_raw_handle())?;
    finish_mode(&mut st, path, link);
    Ok(st)
}

/// `win32_xstat_impl`'s last touches: executable extensions, then the link type.
fn finish_mode(st: &mut Stat, path: &[u16], link: bool) {
    if st.mode & S_IFMT == S_IFREG && executable_name(path) {
        st.mode |= 0o111;
    }
    if link {
        st.mode = (st.mode & !S_IFMT) | S_IFLNK;
    }
}

/// `attributes_from_dir`: the stat of an entry that cannot be opened, from its directory
/// listing; the open's error when the listing fails or a link would need following.
fn stat_from_find(path: &[u16], follow: bool, code: u32) -> io::Result<Stat> {
    let mut data = MaybeUninit::<FindData>::zeroed();
    // SAFETY: `path` is NUL-terminated; `data` is writable storage for the structure.
    let find = unsafe { FindFirstFileW(path.as_ptr(), data.as_mut_ptr()) };
    if find == INVALID_HANDLE_VALUE {
        return Err(win_error(code));
    }
    // SAFETY: `find` is open; the data was filled.
    let data = unsafe {
        FindClose(find);
        data.assume_init()
    };
    let reparse = data.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if reparse && follow {
        return Err(win_error(code));
    }
    let creation = unix_time(ticks(data.creation));
    let mut st = Stat {
        mode: attribute_mode(data.attributes),
        nlink: 1,
        size: (i64::from(data.size_high) << 32) | i64::from(data.size_low),
        blksize: 4096,
        atime: unix_time(ticks(data.access)),
        mtime: unix_time(ticks(data.write)),
        ctime: creation,
        birth: Some(creation),
        ..Stat::default()
    };
    finish_mode(&mut st, path, reparse && data.reserved0 == IO_REPARSE_TAG_SYMLINK);
    Ok(st)
}

// ---------------------------------------------------------------------------------------
// Directories.
// ---------------------------------------------------------------------------------------

/// One `FindFirstFileW` entry: name (no terminator), attributes and reparse tag.
struct Entry {
    name: Vec<u16>,
    attributes: u32,
    tag: u32,
}

impl Entry {
    fn is_reparse(&self, tag: u32) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && self.tag == tag
    }

    /// The `S_IFMT` bits `lstat` gives the entry.
    fn type_bits(&self) -> u32 {
        if self.is_reparse(IO_REPARSE_TAG_SYMLINK) {
            S_IFLNK
        } else if self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            S_IFDIR
        } else {
            S_IFREG
        }
    }
}

/// `listdir`'s walk: `FindFirstFileW(directory\*.*)` and on, without `.` and `..`; a
/// missing match (`ERROR_FILE_NOT_FOUND`) is an empty directory.
fn list(directory: &[u16]) -> io::Result<Vec<Entry>> {
    let pattern = join(directory, &"*.*".encode_utf16().collect::<Vec<_>>());
    let mut data = MaybeUninit::<FindData>::zeroed();
    // SAFETY: `pattern` is NUL-terminated; `data` is writable storage for the structure.
    let find = unsafe { FindFirstFileW(pattern.as_ptr(), data.as_mut_ptr()) };
    if find == INVALID_HANDLE_VALUE {
        let code = last_code();
        return if code == ERROR_FILE_NOT_FOUND { Ok(Vec::new()) } else { Err(win_error(code)) };
    }
    let mut entries = Vec::new();
    let result = loop {
        // SAFETY: the last call filled `data`.
        let found = unsafe { data.assume_init_ref() };
        let length = found.name.iter().position(|&unit| unit == 0).unwrap_or(found.name.len());
        let name = &found.name[..length];
        if name != [u16::from(b'.')] && name != [u16::from(b'.'); 2] {
            entries.push(Entry { name: name.to_vec(), attributes: found.attributes, tag: found.reserved0 });
        }
        // SAFETY: `find` is open; `data` is writable storage for the structure.
        if unsafe { FindNextFileW(find, data.as_mut_ptr()) } == 0 {
            let code = last_code();
            break if code == ERROR_NO_MORE_FILES { Ok(entries) } else { Err(win_error(code)) };
        }
    };
    // SAFETY: `find` is open and closed once.
    unsafe { FindClose(find) };
    result
}

/// `sorted(os.listdir(path))` with each entry's `lstat` type bits.
fn read_dir(path: &[u16]) -> io::Result<Vec<(Vec<u8>, u32)>> {
    let mut entries: Vec<(Vec<u8>, u32)> = list(path)?.iter().map(|entry| (narrow(&entry.name), entry.type_bits())).collect();
    // WTF-8 byte order is code point order, Python's `str` order.
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn remove_dir(path: &[u16]) -> io::Result<()> {
    // SAFETY: `path` is NUL-terminated.
    win(unsafe { RemoveDirectoryW(path.as_ptr()) })
}

/// `os.unlink` (`Py_DeleteFileW`): a directory symlink or junction is removed with
/// `RemoveDirectoryW`, anything else with `DeleteFileW`.
fn unlink(path: &[u16]) -> io::Result<()> {
    // SAFETY: `path` is NUL-terminated.
    let attributes = unsafe { GetFileAttributesW(path.as_ptr()) };
    let directory_reparse = attributes != INVALID_FILE_ATTRIBUTES
        && attributes & FILE_ATTRIBUTE_DIRECTORY != 0
        && attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if directory_reparse {
        let mut data = MaybeUninit::<FindData>::zeroed();
        // SAFETY: `path` is NUL-terminated; `data` is writable storage for the structure.
        let find = unsafe { FindFirstFileW(path.as_ptr(), data.as_mut_ptr()) };
        if find != INVALID_HANDLE_VALUE {
            // SAFETY: `find` is open; the data was filled.
            let tag = unsafe {
                FindClose(find);
                data.assume_init().reserved0
            };
            if tag == IO_REPARSE_TAG_SYMLINK || tag == IO_REPARSE_TAG_MOUNT_POINT {
                return remove_dir(path);
            }
        }
    }
    // SAFETY: `path` is NUL-terminated.
    win(unsafe { DeleteFileW(path.as_ptr()) })
}

fn is_enoent(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ENOENT)
}

/// `shutil.rmtree` without descriptor functions (`_rmtree_unsafe`): refuses a symlink or
/// junction, removes the tree bottom-up (`os.walk(topdown=False)`, links removed as files),
/// `ENOENT` ignored below the top.
fn rmtree(path: Vec<u16>) -> io::Result<()> {
    let st = stat_path(&path, false)?;
    let junction = {
        // SAFETY: `path` is NUL-terminated.
        let attributes = unsafe { GetFileAttributesW(path.as_ptr()) };
        attributes != INVALID_FILE_ATTRIBUTES
            && attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && reparse_tag(&path) == Some(IO_REPARSE_TAG_MOUNT_POINT)
    };
    if st.mode & S_IFMT == S_IFLNK || junction {
        return Err(io::Error::other("Cannot call rmtree on a symbolic link"));
    }
    remove_contents(&path)?;
    match remove_dir(&path) {
        Err(error) if is_enoent(&error) => Ok(()),
        result => result,
    }
}

/// The reparse tag of `path`'s own entry.
fn reparse_tag(path: &[u16]) -> Option<u32> {
    let handle = open_handle(path, FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).ok()?;
    handle_info::<FileAttributeTagInfo>(handle.as_raw_handle(), FILE_ATTRIBUTE_TAG_INFO_CLASS).map(|tag| tag.reparse_tag)
}

/// One `os.walk` level, bottom-up: subdirectories (not links or junctions) emptied first,
/// then removed, then the other entries unlinked. A directory that cannot be listed because
/// it vanished is skipped (the walk's `onerror` ignores `FileNotFoundError`).
fn remove_contents(directory: &[u16]) -> io::Result<()> {
    let entries = match list(directory) {
        Err(error) if is_enoent(&error) => return Ok(()),
        result => result?,
    };
    let (directories, others): (Vec<Entry>, Vec<Entry>) = entries.into_iter().partition(|entry| {
        entry.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
            && !entry.is_reparse(IO_REPARSE_TAG_SYMLINK)
            && !entry.is_reparse(IO_REPARSE_TAG_MOUNT_POINT)
    });
    for entry in &directories {
        remove_contents(&join(directory, &entry.name))?;
    }
    for entry in &directories {
        match remove_dir(&join(directory, &entry.name)) {
            Err(error) if is_enoent(&error) => {}
            result => result?,
        }
    }
    for entry in &others {
        match unlink(&join(directory, &entry.name)) {
            Err(error) if is_enoent(&error) => {}
            result => result?,
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// copyFile, realpath, access.
// ---------------------------------------------------------------------------------------

/// An owned CRT descriptor for `copyFile`, closed on drop.
struct CrtFd(c_int);

impl CrtFd {
    /// Closes it, reporting the error `drop` would swallow.
    fn close(self) -> io::Result<()> {
        let fd = self.0;
        core::mem::forget(self);
        // SAFETY: the descriptor is owned and closed once.
        crt(unsafe { libc::close(fd) }).map(|_| ())
    }
}

impl Drop for CrtFd {
    fn drop(&mut self) {
        // SAFETY: the descriptor is owned and closed once.
        unsafe { libc::close(self.0) };
    }
}

/// The synchronous `copyFileSync`: with `exclusive`, `EEXIST` when `to` exists, then
/// `shutil.copyfile`'s Windows path (same-file and named-pipe checks, then reads of
/// `min(size, COPY_BUFSIZE)`, each written in full).
fn copy_file(from: &[u16], to: &[u16], exclusive: bool) -> io::Result<()> {
    if exclusive && stat_path(to, false).is_ok() {
        return Err(io::Error::from_raw_os_error(libc::EEXIST));
    }
    let source_st = stat_path(from, true);
    let target_st = stat_path(to, true);
    if let (Ok(a), Ok(b)) = (&source_st, &target_st)
        && a.ino == b.ino
        && a.dev == b.dev
    {
        return Err(io::Error::other(format!(
            "{} and {} are the same file",
            repr(text(from)),
            repr(text(to))
        )));
    }
    for (path, st) in [(from, &source_st), (to, &target_st)] {
        if let Ok(st) = st
            && st.mode & S_IFMT == S_IFIFO
        {
            return Err(io::Error::other(format!("`{}` is a named pipe", String::from_utf16_lossy(text(path)))));
        }
    }
    let size = source_st.as_ref().map_or(0, |st| st.size);
    let length = if size > 0 { usize::try_from(size).unwrap_or(COPY_BUFSIZE).min(COPY_BUFSIZE) } else { COPY_BUFSIZE };
    let source = CrtFd(open(from, libc::O_RDONLY, 0)?);
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | if exclusive { libc::O_EXCL } else { 0 };
    let copied = open(to, flags, 0o666).and_then(|target| {
        let target = CrtFd(target);
        let mut buffer = vec![0u8; length];
        loop {
            let count = read_into(source.0, buffer.as_mut_ptr(), buffer.len())?;
            if count == 0 {
                break;
            }
            write_all(target.0, &buffer[..count])?;
        }
        target.close()
    });
    if let Err(error) = copied {
        // gh-87405 (Issue 43219): a less confusing error for a missing destination directory.
        if error.raw_os_error() == Some(libc::EISDIR) && stat_path(to, true).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Directory does not exist: {}", String::from_utf16_lossy(text(to))),
            ));
        }
        return Err(error);
    }
    source.close()
}

/// `repr()` of a path for `SameFileError`'s message (quotes as Python picks them; backslashes,
/// the quote, controls and lone surrogates escaped).
fn repr(path: &[u16]) -> String {
    let units: Vec<Result<char, u16>> =
        char::decode_utf16(path.iter().copied()).map(|unit| unit.map_err(|error| error.unpaired_surrogate())).collect();
    let has = |c: char| units.iter().any(|unit| *unit == Ok(c));
    let quote = if has('\'') && !has('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(path.len() + 2);
    out.push(quote);
    for unit in units {
        match unit {
            Ok('\\') => out.push_str("\\\\"),
            Ok('\t') => out.push_str("\\t"),
            Ok('\n') => out.push_str("\\n"),
            Ok('\r') => out.push_str("\\r"),
            Ok(c) if c == quote => {
                out.push('\\');
                out.push(c);
            }
            Ok(c) if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => out.push_str(&format!("\\x{:02x}", c as u32)),
            Ok(c) => out.push(c),
            Err(surrogate) => out.push_str(&format!("\\u{surrogate:04x}")),
        }
    }
    out.push(quote);
    out
}

/// `os.path.abspath` (`GetFullPathNameW`), NUL-terminated.
fn full_path(path: &[u16]) -> io::Result<Vec<u16>> {
    let mut full = fill_wide(|buffer, length| {
        // SAFETY: `path` is NUL-terminated; `buffer` holds `length` units.
        unsafe { GetFullPathNameW(path.as_ptr(), length, buffer, core::ptr::null_mut()) }
    })?;
    full.push(0);
    Ok(full)
}

/// The synchronous `realpathSync`: `os.stat` of the absolute path (its error otherwise), then
/// `ntpath.realpath`: the final path of the opened entry without the `\\?\` prefix (`\\?\UNC\`
/// becomes `\\`), or the absolute path when the entry cannot be opened.
fn realpath(path: &[u16]) -> io::Result<Vec<u16>> {
    let absolute = full_path(path)?;
    stat_path(&absolute, true)?;
    let Ok(handle) = open_handle(&absolute, 0, FILE_FLAG_BACKUP_SEMANTICS) else {
        return Ok(text(&absolute).to_vec());
    };
    let Ok(resolved) = fill_wide(|buffer, length| {
        // SAFETY: `handle` is open; `buffer` holds `length` units; 0 asks for the normalized
        // DOS name.
        unsafe { GetFinalPathNameByHandleW(handle.as_raw_handle(), buffer, length, 0) }
    }) else {
        return Ok(text(&absolute).to_vec());
    };
    let prefix: Vec<u16> = r"\\?\".encode_utf16().collect();
    let unc: Vec<u16> = r"\\?\UNC\".encode_utf16().collect();
    Ok(if let Some(rest) = resolved.strip_prefix(unc.as_slice()) {
        let mut out: Vec<u16> = r"\\".encode_utf16().collect();
        out.extend_from_slice(rest);
        out
    } else if let Some(rest) = resolved.strip_prefix(prefix.as_slice()) {
        rest.to_vec()
    } else {
        resolved
    })
}

/// `access` as libuv does it (and `nt.access`): the entry's attributes must be readable, and
/// writing needs a directory or a file that is not read-only (`EPERM`).
fn access(path: &[u16], mode: c_int) -> io::Result<()> {
    // SAFETY: `path` is NUL-terminated.
    let attributes = unsafe { GetFileAttributesW(path.as_ptr()) };
    if attributes == INVALID_FILE_ATTRIBUTES {
        return Err(last_win_error());
    }
    if mode & W_OK != 0 && attributes & FILE_ATTRIBUTE_READONLY != 0 && attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    Ok(())
}

//! Single-transfer descriptor I/O and metadata for `fs/promises`. All syscalls run on
//! the filesystem worker. No view into the JS heap escapes the submitting VM turn.

use std::io;
use std::ptr;

use abi::Value;
use libc::c_int;
use libuv_sys2 as uv;
use objects::{Gc, PyResult, Rt, buffer, list};

use super::{Output, arg, bytes_arg, int32_arg, integer, type_error, utf8_lossy, uv_call};

pub(in crate::js_runtime::fs_native) struct Operation {
    fd: c_int,
    kind: Kind,
}

enum Kind {
    Read { length: usize, position: i64 },
    Write { bytes: Vec<u8>, position: i64 },
    Sync { data_only: bool },
    Truncate(i64),
    Chmod(c_int),
    Chown(u32, u32),
    Times(f64, f64),
}

pub(super) fn parse(rt: &mut Rt, op: &str, fd: c_int, args: &[Value]) -> PyResult<Operation> {
    let at = |i| arg(args, i);
    let int = |rt: &mut Rt, i| {
        let value = at(i);
        integer(value).or_else(|| {
            let payload = crate::js_runtime::bigint::integer(value)?;
            i64::try_from(objects::int::operand_small(payload)?).ok()
        }).ok_or_else(|| type_error(rt, "internal:fs: expected an integer"))
    };
    let time = |rt: &mut Rt, i| {
        if at(i).is_float() { Ok(at(i).as_f64()) } else { int(rt, i).map(|v| v as f64) }
    };
    let length = |rt: &mut Rt, i| {
        u32::try_from(int(rt, i)?).map(|v| v as usize).map_err(|_| type_error(rt, "internal:fs: invalid buffer length"))
    };
    let kind = match op {
        "fdRead" => Kind::Read { length: length(rt, 2)?, position: int(rt, 3)? },
        "fdWrite" => {
            // A string is written as UTF-8; a view's optional `offset` and `length` (arguments
            // 4 and 5) select its bytes.
            let bytes = if let Some(text) = Gc::<objects::string::Str>::downcast(at(2)) {
                utf8_lossy(text)
            } else if at(4).is_undefined() {
                bytes_arg(rt, at(2))?
            } else {
                let offset = usize::try_from(int(rt, 4)?).map_err(|_| type_error(rt, "internal:fs: invalid offset"))?;
                let count = usize::try_from(int(rt, 5)?).map_err(|_| type_error(rt, "internal:fs: invalid length"))?;
                buffer::with_contiguous_export(rt, at(2), |rt, span| {
                    // SAFETY: the export pins the readable span for this closure.
                    let slice = unsafe { &*span };
                    let end = offset.checked_add(count).filter(|end| *end <= slice.len());
                    end.map(|end| slice[offset..end].to_vec()).ok_or_else(|| type_error(rt, "internal:fs: range outside the buffer"))
                })?
            };
            Kind::Write { bytes, position: int(rt, 3)? }
        }
        "fdWritev" => {
            // Gather directly into one owned buffer during the mandatory VM-to-worker copy.
            // This also keeps writev a single transfer on Windows, including append mode.
            let views = Gc::<list::List>::downcast(at(2)).ok_or_else(|| type_error(rt, "internal:fs: expected an array"))?;
            let total = length(rt, 4)?;
            let mut bytes = Vec::with_capacity(total);
            for i in 0..list::len(views) {
                let view = list::item_at(views, i).unwrap_or(Value::UNDEFINED);
                buffer::with_contiguous_export(rt, view, |rt, span| {
                    // SAFETY: the export pins the readable span for this closure.
                    let slice = unsafe { &*span };
                    if slice.len() > total - bytes.len() { return Err(type_error(rt, "internal:fs: buffer length changed")); }
                    bytes.extend_from_slice(slice);
                    Ok(())
                })?;
            }
            Kind::Write { bytes, position: int(rt, 3)? }
        }
        "fsync" | "fdatasync" => Kind::Sync { data_only: op == "fdatasync" },
        "ftruncate" => Kind::Truncate(int(rt, 2)?),
        "fchmod" => Kind::Chmod(int32_arg(rt, at(2), "mode")?),
        "fchown" => Kind::Chown(int(rt, 2)? as u32, int(rt, 3)? as u32),
        "futimes" => Kind::Times(time(rt, 2)?, time(rt, 3)?),
        _ => unreachable!("descriptor operation name checked in ops::parse"),
    };
    Ok(Operation { fd, kind })
}

/// One `read(2)` (`pread` at a `position` of at least 0) into `target`, on the calling
/// thread: the count.
pub(in crate::js_runtime::fs_native) fn read_now(fd: c_int, target: &mut [u8], position: i64) -> io::Result<usize> {
    // SAFETY: `target` is writable for the call; the null loop makes the request synchronous.
    unsafe {
        let buf = uv::uv_buf_init(target.as_mut_ptr().cast(), target.len().min(u32::MAX as usize) as u32);
        uv_call(|req| uv::uv_fs_read(ptr::null_mut(), req, fd, &raw const buf, 1, position, None))
    }
}

/// One `write(2)` (`pwrite` at a `position` of at least 0) of `data`, on the calling thread:
/// the count.
pub(in crate::js_runtime::fs_native) fn write_now(fd: c_int, data: &[u8], position: i64) -> io::Result<usize> {
    // SAFETY: libuv only reads `data` for the call; the null loop makes it synchronous.
    unsafe {
        let buf = uv::uv_buf_init(data.as_ptr().cast_mut().cast(), data.len().min(u32::MAX as usize) as u32);
        uv_call(|req| uv::uv_fs_write(ptr::null_mut(), req, fd, &raw const buf, 1, position, None))
    }
}

impl Operation {
    /// `fsync(fd)`.
    pub(super) const fn fsync(fd: c_int) -> Self {
        Self { fd, kind: Kind::Sync { data_only: false } }
    }

    /// One read of up to `length` bytes at `position` (-1: the current position), as `fdRead`.
    pub(super) const fn read(fd: c_int, length: usize, position: i64) -> Self {
        Self { fd, kind: Kind::Read { length, position } }
    }

    /// One write of `bytes` at `position` (-1: the current position), as `fdWrite`.
    pub(super) const fn write(fd: c_int, bytes: Vec<u8>, position: i64) -> Self {
        Self { fd, kind: Kind::Write { bytes, position } }
    }

    pub(super) fn execute(self) -> io::Result<Output> {
        let fd = self.fd;
        let lp = ptr::null_mut();
        // SAFETY: uv_call supplies initialized request storage for each synchronous call.
        // The request is cleaned up before any buffer it borrows is dropped. -1 is libuv's
        // current-position sentinel; position zero always means an explicit absolute offset.
        unsafe {
            match self.kind {
                Kind::Read { length, position } => {
                    let mut bytes = Vec::<u8>::with_capacity(length);
                    let buf = uv::uv_buf_init(bytes.as_mut_ptr().cast(), length as u32);
                    let n = uv_call(|req| uv::uv_fs_read(lp, req, fd, &raw const buf, 1, position, None))?;
                    bytes.set_len(n);
                    Ok(Output::Chunk(bytes))
                }
                Kind::Write { mut bytes, position } => {
                    let buf = uv::uv_buf_init(bytes.as_mut_ptr().cast(), bytes.len().min(u32::MAX as usize) as u32);
                    uv_call(|req| uv::uv_fs_write(lp, req, fd, &raw const buf, 1, position, None)).map(Output::Count)
                }
                Kind::Sync { data_only } => uv_call(|req| if data_only {
                    uv::uv_fs_fdatasync(lp, req, fd, None)
                } else { uv::uv_fs_fsync(lp, req, fd, None) }).map(|_| Output::Unit),
                Kind::Truncate(n) => uv_call(|req| uv::uv_fs_ftruncate(lp, req, fd, n, None)).map(|_| Output::Unit),
                Kind::Chmod(mode) => uv_call(|req| uv::uv_fs_fchmod(lp, req, fd, mode, None)).map(|_| Output::Unit),
                Kind::Chown(uid, gid) => uv_call(|req| uv::uv_fs_fchown(lp, req, fd, uid as _, gid as _, None)).map(|_| Output::Unit),
                Kind::Times(atime, mtime) => uv_call(|req| uv::uv_fs_futime(lp, req, fd, atime, mtime, None)).map(|_| Output::Unit),
            }
        }
    }
}

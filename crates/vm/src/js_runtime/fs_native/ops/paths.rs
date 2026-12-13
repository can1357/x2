//! Link, permission, timestamp and filesystem-space operations. These synchronous calls run
//! inside the native dispatcher, never on the JS thread. Libuv supplies the platform-specific
//! implementations, notably Windows reparse points, timestamps, permissions and statfs.

use std::ffi::{CStr, CString};
use std::io;
use std::ptr;

use abi::Value;
use libuv_sys2 as uv;
use objects::{PyResult, Rt};

use super::{Output, bool_arg, int32_arg, integer, path_arg};
use crate::js_runtime::{arg, type_error};

pub(in crate::js_runtime::fs_native) enum PathOp {
    Chmod { path: CString, mode: i32, follow: bool },
    Chown { path: CString, uid: u32, gid: u32, follow: bool },
    CopyFile { source: CString, dest: CString, flags: i32 },
    Link { target: CString, name: CString },
    Symlink { target: CString, name: CString, flags: i32 },
    Readlink(CString),
    /// `mkdtemp(template)`: the template ends in `XXXXXX`, which libuv replaces (as Node).
    Mkdtemp(CString),
    Truncate { path: CString, len: i64 },
    Times { path: CString, atime: f64, mtime: f64, follow: bool },
    StatFs { path: CString, bigint: bool },
}

pub(super) fn parse(rt: &mut Rt, op: &str, args: &[Value]) -> PyResult<PathOp> {
    let path = path_arg(rt, arg(args, 1))?;
    let id = |rt: &mut Rt, n| {
        integer(arg(args, n)).filter(|i| (-1..=i64::from(u32::MAX)).contains(i)).map(|i| i as u32)
            .ok_or_else(|| type_error(rt, "internal:fs: invalid user or group id"))
    };
    let time = |rt: &mut Rt, n| {
        let value = arg(args, n);
        if value.is_float() && value.as_f64().is_finite() {
            Ok(value.as_f64())
        } else {
            integer(value).map(|i| i as f64).ok_or_else(|| type_error(rt, "internal:fs: invalid timestamp"))
        }
    };
    Ok(match op {
        "chmod" | "lchmod" => PathOp::Chmod {
            path,
            mode: integer(arg(args, 2)).and_then(|i| u32::try_from(i).ok())
                .ok_or_else(|| type_error(rt, "internal:fs: invalid mode"))? as i32,
            follow: op == "chmod",
        },
        "chown" | "lchown" => PathOp::Chown { path, uid: id(rt, 2)?, gid: id(rt, 3)?, follow: op == "chown" },
        "copyFile" => PathOp::CopyFile { source: path, dest: path_arg(rt, arg(args, 2))?, flags: int32_arg(rt, arg(args, 3), "flags")? },
        "link" => PathOp::Link { target: path, name: path_arg(rt, arg(args, 2))? },
        "symlink" => PathOp::Symlink { target: path, name: path_arg(rt, arg(args, 2))?, flags: int32_arg(rt, arg(args, 3), "flags")? },
        "readlink" => PathOp::Readlink(path),
        "mkdtemp" => PathOp::Mkdtemp(path),
        "truncate" => PathOp::Truncate {
            path,
            len: integer(arg(args, 2)).filter(|n| *n >= 0).ok_or_else(|| type_error(rt, "internal:fs: invalid length"))?,
        },
        "utimes" | "lutimes" => PathOp::Times { path, atime: time(rt, 2)?, mtime: time(rt, 3)?, follow: op == "utimes" },
        "statfs" => PathOp::StatFs { path, bigint: bool_arg(rt, arg(args, 2), "bigint")? },
        _ => unreachable!("path operation selected by ops::parse"),
    })
}

/// A synchronous libuv request owns temporary storage even when its filesystem operation
/// fails. Its input paths and buffers stay borrowed only until the call returns.
struct UvRequest(uv::uv_fs_t);

impl Drop for UvRequest {
    fn drop(&mut self) {
        // SAFETY: initialized by exactly one synchronous uv_fs_* call; never submitted to a loop.
        unsafe { uv::uv_fs_req_cleanup(&raw mut self.0) };
    }
}

fn uv_request<T>(call: impl FnOnce(*mut uv::uv_fs_t) -> i32, decode: impl FnOnce(*const uv::uv_fs_t) -> T) -> io::Result<T> {
    // SAFETY: uv_fs_t is a C record of integer, pointer, union and nullable callback fields.
    let mut request = UvRequest(unsafe { std::mem::zeroed() });
    let status = call(&raw mut request.0);
    if status < 0 {
        #[cfg(unix)]
        return Err(io::Error::from_raw_os_error(-status));
        #[cfg(windows)]
        {
            // Win32-to-CRT mappings can lose the operation-specific libuv decision (e.g.
            // readlink on a non-link, ERROR_PRIVILEGE_NOT_HELD when creating a symlink).
            let errno = match status {
                uv::uv_errno_t_UV_EPERM => libc::EPERM,
                uv::uv_errno_t_UV_EINVAL => libc::EINVAL,
                uv::uv_errno_t_UV_EBUSY => libc::EBUSY,
                uv::uv_errno_t_UV_EISDIR => libc::EISDIR,
                uv::uv_errno_t_UV_ELOOP => libc::ELOOP,
                uv::uv_errno_t_UV_ENOTSUP => libc::ENOTSUP,
                uv::uv_errno_t_UV_ENOSYS => libc::ENOSYS,
                uv::uv_errno_t_UV_ENOMEM => libc::ENOMEM,
                uv::uv_errno_t_UV_ENAMETOOLONG => libc::ENAMETOOLONG,
                _ => {
                    // SAFETY: this is the request just filled by the failing libuv call.
                    let code = unsafe { uv::uv_fs_get_system_error(&raw const request.0) };
                    return Err(super::windows::win_error(code as u32));
                }
            };
            return Err(io::Error::from_raw_os_error(errno));
        }
    }
    Ok(decode(&raw const request.0))
}

/// Runs a synchronous libuv call with no owned output besides its numeric result.
pub(super) fn uv_call(call: impl FnOnce(*mut uv::uv_fs_t) -> i32) -> io::Result<usize> {
    // SAFETY: uv_request only decodes completed successful calls.
    uv_request(call, |req| unsafe { uv::uv_fs_get_result(req) as usize })
}

impl PathOp {
    pub(super) fn execute(self) -> io::Result<Output> {
        let none = ptr::null_mut(); // no loop: every operation runs synchronously on this worker
        // SAFETY for the uv_fs_* calls: uv_request supplies writable request storage, all
        // strings are NUL-terminated and live through the call, and the null callback is sync.
        match self {
            Self::Chmod { path, mode, follow: true } => uv_call(|req| unsafe { uv::uv_fs_chmod(none, req, path.as_ptr(), mode, None) })?,
            Self::Chmod { path, mode, follow: false } => return lchmod(&path, mode).map(|()| Output::Unit),
            Self::Chown { path, uid, gid, follow } => {
                let call = if follow { uv::uv_fs_chown } else { uv::uv_fs_lchown };
                uv_call(|req| unsafe { call(none, req, path.as_ptr(), uid as uv::uv_uid_t, gid as uv::uv_gid_t, None) })?
            }
            Self::CopyFile { source, dest, flags } => uv_call(|req| unsafe {
                uv::uv_fs_copyfile(none, req, source.as_ptr(), dest.as_ptr(), flags, None)
            })?,
            Self::Link { target, name } => uv_call(|req| unsafe { uv::uv_fs_link(none, req, target.as_ptr(), name.as_ptr(), None) })?,
            Self::Symlink { target, name, flags } => {
                #[cfg(windows)]
                let (target, flags) = prepare_symlink(target, &name, flags)?;
                uv_call(|req| unsafe { uv::uv_fs_symlink(none, req, target.as_ptr(), name.as_ptr(), flags.max(0), None) })?
            }
            Self::Readlink(path) => return readlink(&path).map(Output::Bytes),
            Self::Mkdtemp(template) => return uv_request(
                |req| unsafe { uv::uv_fs_mkdtemp(none, req, template.as_ptr(), None) },
                // SAFETY: a successful mkdtemp leaves the created path, NUL-terminated, in the
                // request until cleanup.
                |req| Output::Path(unsafe { CStr::from_ptr(uv::uv_fs_get_path(req)) }.to_bytes().to_vec()),
            ),
            Self::Truncate { path, len } => return truncate(&path, len).map(|()| Output::Unit),
            Self::Times { path, atime, mtime, follow } => {
                let call = if follow { uv::uv_fs_utime } else { uv::uv_fs_lutime };
                uv_call(|req| unsafe { call(none, req, path.as_ptr(), atime, mtime, None) })?
            }
            Self::StatFs { path, bigint } => return uv_request(
                |req| unsafe { uv::uv_fs_statfs(none, req, path.as_ptr(), None) },
                |req| {
                    // SAFETY: a successful statfs stores a uv_statfs_t until cleanup.
                    let fs = unsafe { &*uv::uv_fs_get_ptr(req).cast::<uv::uv_statfs_t>() };
                    Output::StatFs {
                        fields: [fs.f_type, fs.f_bsize, fs.f_frsize, fs.f_blocks, fs.f_bfree, fs.f_bavail, fs.f_files, fs.f_ffree],
                        bigint,
                    }
                },
            ),
        };
        Ok(Output::Unit)
    }
}

#[cfg(target_os = "macos")]
fn lchmod(path: &CStr, mode: i32) -> io::Result<()> {
    // SAFETY: path is NUL-terminated. Do not follow the link; libuv has no lchmod.
    super::unix::retry(|| unsafe { libc::lchmod(path.as_ptr(), mode as libc::mode_t) }).map(|_| ())
}

#[cfg(not(target_os = "macos"))]
fn lchmod(_: &CStr, _: i32) -> io::Result<()> {
    // The public promise rejects with ERR_METHOD_NOT_IMPLEMENTED on these platforms.
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

#[cfg(unix)]
fn truncate(path: &CStr, len: i64) -> io::Result<()> {
    // SAFETY: path is NUL-terminated and len was validated by parse.
    super::unix::retry(|| unsafe { libc::truncate(path.as_ptr(), len) }).map(|_| ())
}

#[cfg(unix)]
fn readlink(path: &CStr) -> io::Result<Vec<u8>> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    std::fs::read_link(std::ffi::OsStr::from_bytes(path.to_bytes())).map(|p| p.into_os_string().into_vec())
}

#[cfg(windows)]
fn readlink(path: &CStr) -> io::Result<Vec<u8>> {
    uv_request(
        // SAFETY: the request and path are valid through this synchronous call.
        |req| unsafe { uv::uv_fs_readlink(ptr::null_mut(), req, path.as_ptr(), None) },
        // SAFETY: a successful readlink stores a NUL-terminated string until cleanup.
        |req| unsafe { CStr::from_ptr(uv::uv_fs_get_ptr(req).cast()).to_bytes().to_vec() },
    )
}

#[cfg(windows)]
fn native_path(path: &CStr) -> std::path::PathBuf {
    use std::os::windows::ffi::OsStringExt;
    let wide = super::windows::wide(path);
    std::ffi::OsString::from_wide(&wide[..wide.len() - 1]).into()
}

#[cfg(windows)]
fn truncate(path: &CStr, len: i64) -> io::Result<()> {
    std::fs::OpenOptions::new().write(true).open(native_path(path)).and_then(|file| file.set_len(len as u64))
        .map_err(super::dispatch_error)
}

#[cfg(windows)]
fn prepare_symlink(target: CString, name: &CStr, flags: i32) -> io::Result<(CString, i32)> {
    use std::os::windows::ffi::OsStrExt;
    if flags == uv::UV_FS_SYMLINK_JUNCTION as i32 {
        // Windows junctions store absolute paths; Node resolves the supplied target from cwd.
        let absolute = std::path::absolute(native_path(&target)).map_err(super::dispatch_error)?;
        let units: Vec<u16> = absolute.as_os_str().encode_wide().collect();
        return Ok((CString::new(super::windows::narrow(&units)).expect("validated path"), flags));
    }
    let flags = if flags == -1 {
        let mut candidate = native_path(name);
        candidate.pop();
        candidate.push(native_path(&target));
        if candidate.is_dir() { uv::UV_FS_SYMLINK_DIR as i32 } else { 0 }
    } else { flags };
    Ok((target, flags))
}

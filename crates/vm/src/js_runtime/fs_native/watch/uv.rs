//! Directory FSEvents (kqueue for a file) on macOS and ReadDirectoryChangesW on Windows.
//! libuv supplies a filename relative to the watched root and implements recursive watching.

use std::ffi::{CStr, CString, c_char, c_int};
use std::io;
use std::ptr::NonNull;
use std::sync::Weak;

use libuv_sys2 as uv;

use super::{Change, Start};
use crate::js_runtime::event_loop::Loop;
use crate::js_runtime::fs_native::{completion::Sender, ops};

pub(in crate::js_runtime::fs_native) struct Prepared {
    path: CString,
    flags: u32,
    id: u64,
    sender: Weak<Sender>,
}

impl Start {
    pub(in crate::js_runtime::fs_native) fn prepare(self, id: u64, sender: Weak<Sender>) -> io::Result<Prepared> {
        let ops::Output::Path(root) = ops::Request::Realpath(self.path).execute()? else { unreachable!("realpath result") };
        #[cfg(target_os = "macos")]
        if std::str::from_utf8(&root).is_err() { return Err(io::Error::from_raw_os_error(libc::EILSEQ)); }
        Ok(Prepared {
            path: CString::new(root).expect("OS path without embedded NUL"),
            flags: if self.recursive { uv::uv_fs_event_flags_UV_FS_EVENT_RECURSIVE } else { 0 },
            id, sender,
        })
    }
}

// libuv requires the handle to stay at a stable address until its close callback.
#[repr(C)]
struct Record {
    event: uv::uv_fs_event_t,
    id: u64,
    sender: Weak<Sender>,
}

pub(in crate::js_runtime::fs_native) struct Handle(NonNull<Record>);

impl Prepared {
    pub(in crate::js_runtime::fs_native) fn attach(self, event_loop: Loop) -> io::Result<Handle> {
        let mut record = Box::new(Record {
            // SAFETY: plain libuv initialization storage, all fields zero-valid.
            event: unsafe { std::mem::zeroed() },
            id: self.id, sender: self.sender,
        });
        // SAFETY: a fresh heap record on the live owner loop. Until init succeeds,
        // `record` is Rust-owned and may be freed directly.
        let status = unsafe { uv::uv_fs_event_init(event_loop.as_ptr(), &raw mut record.event) };
        if status < 0 { return Err(error(status)); }
        let handle = Handle(NonNull::new(Box::into_raw(record)).expect("boxed watch"));
        let event = handle.0.as_ptr().cast::<uv::uv_fs_event_t>();
        // SAFETY: libuv copies the path during start. On error, `handle` still schedules
        // a close; on success it lives in the host subscription until stop/teardown.
        let status = unsafe { uv::uv_fs_event_start(event, Some(changed), self.path.as_ptr(), self.flags) };
        if status < 0 { return Err(error(status)); }
        // SAFETY: JS persistent/ref/unref are already accounted by the host work counter.
        unsafe { uv::uv_unref(event.cast()) };
        Ok(handle)
    }
}

unsafe extern "C" fn changed(event: *mut uv::uv_fs_event_t, filename: *const c_char, flags: c_int, status: c_int) {
    // SAFETY: `event` is the leading member of our Record; libuv is invoking it on
    // its loop, so `closed` has not freed the allocation.
    let record = unsafe { &*event.cast::<Record>() };
    let Some(sender) = record.sender.upgrade() else { return };
    let change = if status < 0 {
        Change::Failed(error(status))
    } else {
        // SAFETY: when present, libuv supplies a NUL-terminated name for this callback.
        let name = (!filename.is_null()).then(|| unsafe { CStr::from_ptr(filename) }.to_bytes().to_vec());
        Change::File { renamed: flags & uv::uv_fs_event_UV_RENAME as c_int != 0, name }
    };
    sender.change(record.id, change);
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the host's only handle, dropped before its Loop. uv_close stops the
        // watch even if its initial start failed; `closed` frees the record exactly once.
        unsafe { uv::uv_close(self.0.as_ptr().cast(), Some(closed)) };
    }
}

unsafe extern "C" fn closed(handle: *mut uv::uv_handle_t) {
    // SAFETY: libuv is done with the record boxed in `attach`; the handle is its prefix.
    drop(unsafe { Box::from_raw(handle.cast::<Record>()) });
}

#[cfg(any(target_os = "macos", target_os = "emscripten"))]
fn error(status: c_int) -> io::Error { crate::js_runtime::event_loop::uv_error(status) }

#[cfg(windows)]
fn error(status: c_int) -> io::Error {
    // uv_fs_event has no uv_fs_t with a system error to query. Pass a CRT errno, not
    // a negative libuv error or a Win32 code, to ops::failure.
    let errno = match status {
        uv::uv_errno_t_UV_ENOENT => libc::ENOENT,
        uv::uv_errno_t_UV_EACCES => libc::EACCES,
        uv::uv_errno_t_UV_EPERM => libc::EPERM,
        uv::uv_errno_t_UV_EINVAL => libc::EINVAL,
        uv::uv_errno_t_UV_ENOTDIR => libc::ENOTDIR,
        uv::uv_errno_t_UV_ENAMETOOLONG => libc::ENAMETOOLONG,
        uv::uv_errno_t_UV_EMFILE => libc::EMFILE,
        uv::uv_errno_t_UV_ENOMEM => libc::ENOMEM,
        uv::uv_errno_t_UV_ENOSPC => libc::ENOSPC,
        uv::uv_errno_t_UV_EBUSY => libc::EBUSY,
        uv::uv_errno_t_UV_ENOSYS => libc::ENOSYS,
        _ => libc::EIO,
    };
    io::Error::from_raw_os_error(errno)
}

//! Child-process exit on Windows: libuv has no exit watch, and the kernel queue of the Unix
//! source does not exist. One helper thread per watched process waits on its handle, posts the
//! exit to this source and wakes the owner's loop through the host [`Waker`]; the exit callback
//! still runs on the owner, in [`super::dispatch`].

use core::ffi::c_void;
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use super::super::event_loop::Waker;
use super::{EXITED, ExitStatus, ExitWatch, Pid, merge_event};

const SYNCHRONIZE: u32 = 0x0010_0000;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const INFINITE: u32 = u32::MAX;
const WAIT_OBJECT_0: u32 = 0;
/// `GetExitCodeProcess` reports this until the process ends.
const STILL_ACTIVE: u32 = 259;
/// `OpenProcess` on a process id that no longer exists.
const ERROR_INVALID_PARAMETER: u32 = 87;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
    fn WaitForMultipleObjects(count: u32, handles: *const *mut c_void, wait_all: i32, millis: u32) -> u32;
    fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
    fn CreateEventW(attrs: *mut c_void, manual_reset: i32, initial: i32, name: *const u16) -> *mut c_void;
    fn SetEvent(handle: *mut c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}

/// A kernel handle this module owns: closed once, wherever it ends up.
struct Handle(*mut c_void);

// SAFETY: a kernel handle is usable from any thread; the helper thread owns its process handle.
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this module opened the handle and closes it once.
        unsafe { CloseHandle(self.0) };
    }
}

/// Opens a process for waiting and querying, or `None` (its id is gone or inaccessible).
fn open_process(pid: Pid) -> Option<Handle> {
    // SAFETY: a plain query on a process id; the handle is this module's.
    let handle = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
    (!handle.is_null()).then_some(Handle(handle))
}

/// A manual-reset, initially-unsignaled anonymous event, for stopping one helper thread.
fn create_event() -> io::Result<Handle> {
    // SAFETY: null attributes and name are the anonymous defaults.
    let handle = unsafe { CreateEventW(core::ptr::null_mut(), 1, 0, core::ptr::null()) };
    if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(Handle(handle)) }
}

fn failure() -> ExitStatus {
    // SAFETY: reads the calling thread's last error.
    let error = unsafe { GetLastError() };
    ExitStatus { code: None, signal: 0, errno: error as i32, rusage: [0; 16] }
}

/// Reaps `pid` without blocking: `Ok(None)` while it runs.
pub(in crate::js_runtime) fn reap(pid: Pid, block: bool) -> Option<ExitStatus> {
    let Some(process) = open_process(pid) else {
        return Some(failure());
    };
    if block {
        // SAFETY: waiting on a live process handle.
        unsafe { WaitForSingleObject(process.0, INFINITE) };
    }
    let mut code = 0u32;
    // SAFETY: a live handle and out-record.
    let done = unsafe { GetExitCodeProcess(process.0, &raw mut code) };
    if done == 0 {
        return Some(failure());
    }
    // Without the wait the child may still be running; `block` waits for it above.
    if code == STILL_ACTIVE {
        return None;
    }
    Some(ExitStatus { code: Some(code as i32), signal: 0, errno: 0, rusage: [0; 16] })
}

/// The host's child-exit source: exits posted by helper threads, and the events that stop them.
pub(super) struct Exits {
    /// Exits posted by helper threads, by token.
    posted: Arc<Mutex<Vec<u64>>>,
    /// Stops a helper thread, by token. Held until [`Exits::close`] so a wait on it stays valid.
    cancels: Mutex<HashMap<u64, Handle>>,
    /// Wakes the owner's loop when a helper thread posts an exit.
    waker: Arc<Waker>,
}

impl Exits {
    /// Makes the source, waking `waker` when a helper thread posts an exit.
    pub(super) fn new(waker: &Arc<Waker>) -> io::Result<Self> {
        Ok(Self { posted: Arc::new(Mutex::new(Vec::new())), cancels: Mutex::new(HashMap::new()), waker: Arc::clone(waker) })
    }

    /// Whether a helper thread posted an exit waiting to be collected.
    pub(super) fn pending(&self) -> bool {
        !self.posted.lock().unwrap_or_else(PoisonError::into_inner).is_empty()
    }

    /// The exits posted so far, merged into `out`.
    pub(super) fn collect(&self, out: &mut Vec<(u64, i32)>) -> io::Result<()> {
        for token in self.posted.lock().unwrap_or_else(PoisonError::into_inner).drain(..) {
            merge_event(out, token, EXITED);
        }
        Ok(())
    }

    /// Opens the process `pid` and starts a helper thread waiting for it to end.
    pub(super) fn add_exit(&mut self, pid: Pid, token: u64) -> io::Result<ExitWatch> {
        let Some(process) = open_process(pid) else {
            // SAFETY: reads the calling thread's last error.
            let error = unsafe { GetLastError() };
            return if error == ERROR_INVALID_PARAMETER {
                Ok(ExitWatch::AlreadyExited)
            } else {
                Err(io::Error::from_raw_os_error(error as i32))
            };
        };
        let event = create_event()?;
        // Handles cross to the helper thread as addresses: raw pointers are not `Send`.
        let handles = [process.0 as usize, event.0 as usize];
        let posted = Arc::clone(&self.posted);
        let waker = Arc::clone(&self.waker);
        std::thread::Builder::new().name("x2-child-exit".into()).spawn(move || {
            let handles = [handles[0] as *mut c_void, handles[1] as *mut c_void];
            // SAFETY: two live handles, no wait-all; the wait reads nothing.
            let index = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if index == WAIT_OBJECT_0 {
                posted.lock().unwrap_or_else(PoisonError::into_inner).push(token);
                waker.wake();
            }
            // The process handle stays open while the wait uses it and is closed here.
            drop(process);
        })?;
        self.cancels.lock().unwrap_or_else(PoisonError::into_inner).insert(token, event);
        Ok(ExitWatch::Registered)
    }

    /// Re-arms an exit watch whose event came before the child could be reaped.
    pub(super) fn rearm_exit(&mut self, _pid: Pid, token: u64) -> io::Result<ExitWatch> {
        let mut posted = self.posted.lock().unwrap_or_else(PoisonError::into_inner);
        if !posted.contains(&token) {
            posted.push(token);
        }
        Ok(ExitWatch::Registered)
    }

    /// Stops the helper thread of `token`.
    pub(super) fn remove_exit(&mut self, _pid: Pid, token: u64) {
        if let Some(event) = self.cancels.lock().unwrap_or_else(PoisonError::into_inner).get(&token) {
            // SAFETY: a live event handle; the wait on it stays valid until `close`.
            unsafe { SetEvent(event.0) };
        }
    }

    /// Stops every helper thread. The handles are then closed.
    pub(super) fn close(&self) {
        let mut cancels = self.cancels.lock().unwrap_or_else(PoisonError::into_inner);
        for event in cancels.values() {
            // SAFETY: a live event handle.
            unsafe { SetEvent(event.0) };
        }
        cancels.clear();
    }
}

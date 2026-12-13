//! The libuv loop of a JS thread (ADR 0202).
//!
//! Every host does its I/O on one libuv loop: descriptor watches (`reactor`, one `uv_poll_t`
//! each), filesystem requests (`fs_native`, `uv_queue_work`), Node-API's handles and work, and
//! every wake-up from another thread (one `uv_async_t`, the [`Waker`]). The thread that starts
//! x2 takes libuv's default loop when its host first needs a loop ([`EventLoop::for_thread`]),
//! so an addon's `uv_default_loop()` is the main host's loop, as in Node; any other thread's host
//! makes a loop of its own and closes it when it drops. A program that never needs a loop (every
//! Python program, a JS program without I/O, timers or addons) never makes one.
//!
//! The host keeps its phases (timers, I/O, immediates) and decides whether the program keeps
//! running; libuv owns readiness. Each host turn runs the loop once without blocking
//! ([`Loop::run`]), so callbacks that run JS (Node-API's) run with the GIL held. A host with
//! nothing to do blocks with the GIL released on the loop's backend descriptor ([`wait`]) until
//! its own next timer or [`Loop::deadline`], whichever is first; the wait reads nothing, so the
//! next turn's `uv_run` sees every event.
//!
//! libuv polls only while its loop is alive. A loop holding only unreferenced handles (an
//! unreferenced thread-safe function, in a host a JS timer keeps running) would leave its events
//! unread and its descriptor readable for good, and the host would spin on it. [`Loop::run`]
//! and [`Loop::deadline`] therefore reference the wake handle while they run; [`Loop::alive`]
//! reports only what the loop's own users reference.

use core::ffi::c_int;
use core::ptr::{NonNull, null_mut};
use std::io;
#[cfg(unix)]
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use libuv_sys2 as uv;
use objects::PyResult;

use crate::VmThread;

/// libuv reports failures as negated `errno` values on Unix.
pub(in crate::js_runtime) fn uv_error(status: c_int) -> io::Error {
    io::Error::from_raw_os_error(-status)
}

/// A zeroed libuv record on the heap, the state libuv's `*_init` functions start from.
pub(in crate::js_runtime) fn new_record<T>() -> *mut T {
    // SAFETY: libuv's records are C structs of pointers, integers and optional function
    // pointers, all valid when zero.
    Box::into_raw(unsafe { Box::<T>::new_zeroed().assume_init() })
}

/// A close callback freeing a handle made by [`new_record`].
pub(in crate::js_runtime) unsafe extern "C" fn free_record<T>(handle: *mut uv::uv_handle_t) {
    // SAFETY: the handle is the boxed `T` that `new_record` made; libuv is done with it.
    drop(unsafe { Box::from_raw(handle.cast::<T>()) });
}

/// A thread's loop and its wake handle. Copies are used by the owner thread only, while the
/// [`EventLoop`] they came from lives.
#[derive(Clone, Copy)]
pub(in crate::js_runtime) struct Loop {
    raw: NonNull<uv::uv_loop_t>,
    wake: NonNull<uv::uv_async_t>,
}

impl Loop {
    /// The loop, for libuv calls (`uv_queue_work`, `uv_poll_init`, Node-API).
    pub(in crate::js_runtime) const fn as_ptr(self) -> *mut uv::uv_loop_t {
        self.raw.as_ptr()
    }

    /// With a JS immediate already queued, the host cannot sleep. Its own wake callback
    /// is empty, so draining that handle alone can wait until a turn that might sleep.
    /// `uv_loop_alive` excludes unreferenced handles: an addon can register one directly
    /// on the default loop, so consult libuv's handle list, not the host's reference count.
    pub(in crate::js_runtime) fn wake_only(self) -> bool {
        if self.alive() {
            return false;
        }
        unsafe extern "C" fn visit(handle: *mut uv::uv_handle_t, arg: *mut core::ffi::c_void) {
            // SAFETY: uv_walk calls synchronously with the local pointer passed below.
            let wake = unsafe { &mut *arg.cast::<*mut uv::uv_handle_t>() };
            if handle != *wake {
                *wake = null_mut();
            }
        }
        let mut wake = self.wake.as_ptr().cast::<uv::uv_handle_t>();
        // SAFETY: the owner thread's loop; the callback only inspects handle identities.
        unsafe { uv::uv_walk(self.as_ptr(), Some(visit), (&raw mut wake).cast()) };
        !wake.is_null()
    }

    /// One turn without blocking: pending callbacks, ready descriptors, finished work, async
    /// sends, due libuv timers, closing handles. Never re-entered (`uv_run` is not reentrant;
    /// the host guards).
    pub(in crate::js_runtime) fn run(self) {
        // SAFETY: the owner thread's live loop and wake handle.
        unsafe {
            uv::uv_ref(self.wake.as_ptr().cast());
            uv::uv_run(self.raw.as_ptr(), uv::uv_run_mode_UV_RUN_NOWAIT);
            uv::uv_unref(self.wake.as_ptr().cast());
        }
    }

    /// When the loop next needs a turn: now when callbacks wait to run or registrations have not
    /// reached the kernel yet (`uv_backend_timeout` is then 0), at its next timer otherwise,
    /// `None` without one.
    pub(in crate::js_runtime) fn deadline(self) -> Option<Instant> {
        // SAFETY: the owner thread's live loop and wake handle.
        let millis = unsafe {
            uv::uv_ref(self.wake.as_ptr().cast());
            uv::uv_update_time(self.raw.as_ptr());
            let millis = uv::uv_backend_timeout(self.raw.as_ptr());
            uv::uv_unref(self.wake.as_ptr().cast());
            millis
        };
        u64::try_from(millis).ok().map(|millis| Instant::now() + Duration::from_millis(millis))
    }

    /// Whether the loop's users hold referenced active handles or requests (Node-API's
    /// thread-safe functions and handles, async work, filesystem requests).
    pub(in crate::js_runtime) fn alive(self) -> bool {
        // SAFETY: the owner thread's live loop.
        unsafe { uv::uv_loop_alive(self.raw.as_ptr()) != 0 }
    }

    /// The descriptor that becomes readable when the loop has events (macOS and Linux;
    /// Windows has none: the loop is an I/O completion port, waited on by [`wait`]).
    #[cfg(unix)]
    pub(in crate::js_runtime) fn backend_fd(self) -> RawFd {
        // SAFETY: the owner thread's live loop.
        unsafe { uv::uv_backend_fd(self.raw.as_ptr()) }
    }

    /// What [`wait`] blocks on for this loop.
    pub(in crate::js_runtime) fn backend(self) -> Backend {
        #[cfg(unix)]
        return Backend(self.backend_fd());
        // SAFETY: the owner thread's live loop; `iocp` is the completion port it waits on
        // (`uv/win.h`'s `UV_LOOP_PRIVATE_FIELDS`).
        #[cfg(windows)]
        return Backend(unsafe { (*self.raw.as_ptr()).iocp });
    }
}

/// The kernel object a loop waits on: its backend descriptor, or its completion port on
/// Windows. It reaches nothing of the loop itself, so the owner hands it to its GIL-released
/// [`wait`]; the loop outlives that wait.
#[derive(Clone, Copy)]
pub(in crate::js_runtime) struct Backend(#[cfg(unix)] RawFd, #[cfg(windows)] *mut core::ffi::c_void);

// SAFETY: a completion port handle is usable from any thread, and only the waiting owner
// thread uses this one.
#[cfg(windows)]
unsafe impl Send for Backend {}

/// Blocks until the loop has events or `timeout_ms` passed (`-1`: no limit), reading no event:
/// called with the GIL released, so the next [`Loop::run`] finds them all.
///
/// # Errors
/// The wait's, `Interrupted` when a signal arrived.
#[cfg(unix)]
pub(in crate::js_runtime) fn wait(backend: Backend, timeout_ms: i32) -> io::Result<()> {
    let mut descriptor = libc::pollfd { fd: backend.0, events: libc::POLLIN, revents: 0 };
    // SAFETY: one live record; the loop owning the descriptor outlives the wait.
    if unsafe { libc::poll(&raw mut descriptor, 1, timeout_ms) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Watches the loop for events for up to `limit` without sleeping: true when it has them.
/// Waiting briefly this way for a result due within microseconds (a pool thread's system
/// call) saves the scheduler's wake-up of a sleeping thread, which costs more.
///
/// Called with the GIL released, like [`wait`], which follows when this returns false.
#[cfg(unix)]
pub(in crate::js_runtime) fn spin(backend: Backend, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        let mut descriptor = libc::pollfd { fd: backend.0, events: libc::POLLIN, revents: 0 };
        // SAFETY: one live record; the loop owning the descriptor outlives the call.
        if unsafe { libc::poll(&raw mut descriptor, 1, 0) } != 0 {
            // Readable, or an error the following wait reports.
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        std::hint::spin_loop();
    }
}

/// [`wait`] on Windows: a completion port has no descriptor to select on, so take one
/// completion packet (everything libuv waits for arrives there, `uv_async_send` included) with
/// the loop's own port and put it straight back, leaving the loop as the wait found it.
///
/// # Errors
/// The completion call's.
#[cfg(windows)]
pub(in crate::js_runtime) fn wait(backend: Backend, timeout_ms: i32) -> io::Result<()> {
    /// No limit.
    const INFINITE: u32 = u32::MAX;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetQueuedCompletionStatus(
            port: *mut core::ffi::c_void,
            transferred: *mut u32,
            key: *mut usize,
            overlapped: *mut *mut core::ffi::c_void,
            milliseconds: u32,
        ) -> i32;
        fn PostQueuedCompletionStatus(
            port: *mut core::ffi::c_void,
            transferred: u32,
            key: usize,
            overlapped: *mut core::ffi::c_void,
        ) -> i32;
    }
    let port = backend.0;
    if port.is_null() {
        return Err(io::Error::other("the libuv loop has no completion port"));
    }
    let milliseconds = if timeout_ms < 0 { INFINITE } else { timeout_ms as u32 };
    let mut transferred = 0u32;
    let mut key = 0usize;
    let mut overlapped = null_mut();
    // SAFETY: a live port and out-records; the packet is put back below on success.
    let got = unsafe {
        GetQueuedCompletionStatus(port, &raw mut transferred, &raw mut key, &raw mut overlapped, milliseconds)
    };
    if got == 0 {
        let error = io::Error::last_os_error();
        // A timeout leaves no packet to put back.
        return match error.kind() {
            io::ErrorKind::TimedOut => Ok(()),
            _ => Err(error),
        };
    }
    // SAFETY: the packet taken above; the sender's context stays valid until the next turn
    // consumes it. Content is identical to what the wait took, except a null context, which
    // means a wake-up packet that carries nothing.
    unsafe { PostQueuedCompletionStatus(port, transferred, key, overlapped) };
    Ok(())
}

/// Wakes a host's loop from any thread: settlements and tasks other threads post, filesystem
/// watcher events, a worker's `terminate`. Waking does nothing once the loop closed.
pub struct Waker {
    handle: Mutex<Option<AsyncHandle>>,
}

struct AsyncHandle(NonNull<uv::uv_async_t>);

// SAFETY: other threads only call `uv_async_send`, which libuv makes thread-safe; the owner
// clears the handle here, under the lock, before closing it.
unsafe impl Send for AsyncHandle {}

impl Waker {
    fn new(wake: NonNull<uv::uv_async_t>) -> Self {
        Self { handle: Mutex::new(Some(AsyncHandle(wake))) }
    }

    /// Makes the owner's next wait return (and its next turn run).
    pub fn wake(&self) {
        if let Some(handle) = self.handle.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            // SAFETY: the handle stays open while it is published here.
            unsafe { uv::uv_async_send(handle.0.as_ptr()) };
        }
    }

    fn close(&self) {
        self.handle.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// The default loop, owned by the thread that started x2.
struct Main {
    thread: ThreadId,
    handle: Loop,
    waker: Arc<Waker>,
}

// SAFETY: only `thread` uses `handle`; other threads reach the loop through `waker` alone.
unsafe impl Send for Main {}

static MAIN: Mutex<Option<Main>> = Mutex::new(None);

/// The default loop's wake handle, for signal handlers (it is never closed).
static SIGNAL_WAKE: AtomicPtr<uv::uv_async_t> = AtomicPtr::new(null_mut());

/// The process whose default loop [`SIGNAL_WAKE`] belongs to. A forked child shares the
/// handle but not the loop's kqueue (macOS libuv sends through `EVFILT_USER` on it, and kqueues
/// are not inherited) until [`after_fork_child`] remakes it: a signal in between must not
/// send, or libuv aborts.
static SIGNAL_WAKE_PID: AtomicI32 = AtomicI32::new(0);

/// Whether libuv's default loop was initialized ([`claim`] or [`init_default`]): a forked child
/// remakes its kernel state only then.
static DEFAULT_LOOP: AtomicBool = AtomicBool::new(false);

/// The thread that runs x2's program, which alone claims libuv's default loop; unset in an
/// embedding that does not say, where an interpreter's main thread claims it.
static PROGRAM_THREAD: std::sync::OnceLock<ThreadId> = std::sync::OnceLock::new();

/// Makes the calling thread the one that takes libuv's default loop when its host first needs
/// a loop (the entry point calls it before the interpreter starts; no loop is made here).
pub fn set_program_thread() {
    let _ = PROGRAM_THREAD.set(thread::current().id());
}

/// Initializes libuv's default loop without claiming it, before an addon loads: an addon on
/// any thread may call `uv_default_loop()`, which initializes the loop on first use without a
/// lock, so the first initialization happens here, serialized with [`claim`]'s.
pub fn init_default() {
    let _main = MAIN.lock().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: plain call under the lock that serializes the default loop's initialization; the
    // loop lives for the process.
    unsafe { uv::uv_default_loop() };
    DEFAULT_LOOP.store(true, Ordering::Release);
}

/// Gives the default loop to the calling thread unless a thread has it.
fn claim(main: &mut Option<Main>) -> io::Result<()> {
    if main.is_some() {
        return Ok(());
    }
    // SAFETY: plain call; the default loop lives for the process.
    let raw = NonNull::new(unsafe { uv::uv_default_loop() }).ok_or_else(io::Error::last_os_error)?;
    DEFAULT_LOOP.store(true, Ordering::Release);
    let wake = new_wake(raw)?;
    // SAFETY: plain call.
    SIGNAL_WAKE_PID.store(unsafe { libc::getpid() }, Ordering::Release);
    SIGNAL_WAKE.store(wake.as_ptr(), Ordering::Release);
    *main = Some(Main { thread: thread::current().id(), handle: Loop { raw, wake }, waker: Arc::new(Waker::new(wake)) });
    Ok(())
}

/// Wakes the default loop (async-signal-safe, as `uv_async_send` is), so that a host blocked on
/// the main thread runs the Python signal handlers.
pub(crate) fn wake_for_signal() {
    let wake = SIGNAL_WAKE.load(Ordering::Acquire);
    // SAFETY: `getpid` is async-signal-safe.
    if !wake.is_null() && SIGNAL_WAKE_PID.load(Ordering::Acquire) == unsafe { libc::getpid() } {
        // SAFETY: the default loop's wake handle is never closed, and its loop is this
        // process's.
        unsafe { uv::uv_async_send(wake) };
    }
}

/// In the child of `fork`: remakes the default loop's kernel state (`uv_loop_fork`: its kqueue
/// or epoll instance and their registrations), after which signals wake it again. A default
/// loop the parent never initialized (it is made on first use) needs nothing. Takes no lock:
/// a thread that no longer exists may have held one.
pub(crate) fn after_fork_child() {
    if !DEFAULT_LOOP.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: the default loop was initialized and the calling thread is the child's only
    // thread.
    if unsafe { uv::uv_loop_fork(uv::uv_default_loop()) } == 0 {
        // SAFETY: plain call.
        SIGNAL_WAKE_PID.store(unsafe { libc::getpid() }, Ordering::Release);
    }
}

/// The calling thread's libuv loop, for Node-API (`napi_get_uv_event_loop`, async work,
/// thread-safe functions).
///
/// # Errors
/// `OSError` when the loop cannot be made; what registering it with a running asyncio loop
/// raises.
pub fn uv_loop(vm: &mut VmThread) -> PyResult<*mut uv::uv_loop_t> {
    let event_loop = super::host::io_loop(vm)?;
    super::host::attach_running(vm)?;
    Ok(event_loop.as_ptr())
}

unsafe extern "C" fn on_wake(_: *mut uv::uv_async_t) {}

/// An unreferenced async handle on `raw`: it never keeps the loop alive by itself.
fn new_wake(raw: NonNull<uv::uv_loop_t>) -> io::Result<NonNull<uv::uv_async_t>> {
    let wake = new_record::<uv::uv_async_t>();
    // SAFETY: a fresh record on a live loop; freed here when libuv refused it.
    unsafe {
        let status = uv::uv_async_init(raw.as_ptr(), wake, Some(on_wake));
        if status < 0 {
            drop(Box::from_raw(wake));
            return Err(uv_error(status));
        }
        uv::uv_unref(wake.cast());
    }
    Ok(NonNull::new(wake).expect("boxed record"))
}

/// A host's loop: the default loop on the thread that started x2, else one the host owns.
pub(in crate::js_runtime) struct EventLoop {
    handle: Loop,
    waker: Arc<Waker>,
    owned: bool,
}

impl EventLoop {
    /// The loop of the calling thread: the default loop on the program's thread
    /// ([`set_program_thread`]; in an embedding that did not set one, an interpreter's main
    /// thread), which claims it here the first time, a new loop otherwise.
    ///
    /// # Errors
    /// libuv's, when a loop or its wake handle cannot be made.
    pub(in crate::js_runtime) fn for_thread(vm: &VmThread) -> io::Result<Self> {
        let mut main = MAIN.lock().unwrap_or_else(PoisonError::into_inner);
        let program_thread = PROGRAM_THREAD.get().map_or_else(|| vm.is_main_thread(), |id| *id == thread::current().id());
        if main.is_none() && program_thread {
            claim(&mut main)?;
        }
        let current = thread::current().id();
        if let Some(main) = main.as_ref().filter(|main| main.thread == current) {
            return Ok(Self { handle: main.handle, waker: Arc::clone(&main.waker), owned: false });
        }
        drop(main);
        let raw = new_record::<uv::uv_loop_t>();
        // SAFETY: a fresh record that never moves; freed here when initialization failed.
        let status = unsafe { uv::uv_loop_init(raw) };
        if status < 0 {
            // SAFETY: as above.
            drop(unsafe { Box::from_raw(raw) });
            return Err(uv_error(status));
        }
        let raw = NonNull::new(raw).expect("boxed record");
        let wake = new_wake(raw).inspect_err(|_| {
            // SAFETY: an initialized loop with no handle of ours.
            unsafe {
                uv::uv_loop_close(raw.as_ptr());
                drop(Box::from_raw(raw.as_ptr()));
            }
        })?;
        Ok(Self { handle: Loop { raw, wake }, waker: Arc::new(Waker::new(wake)), owned: true })
    }

    pub(in crate::js_runtime) const fn handle(&self) -> Loop {
        self.handle
    }

    pub(in crate::js_runtime) const fn waker(&self) -> &Arc<Waker> {
        &self.waker
    }
}

impl Drop for EventLoop {
    /// Closes an owned loop once its handles closed: the wake handle here, the host's watches
    /// before (their owners close them when the host drops). A loop something still holds
    /// (an addon's handle, work in flight) is left open and leaks, as nothing may free it under
    /// libuv.
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        self.waker.close();
        let Loop { raw, wake } = self.handle;
        // SAFETY: the owner's loop, no longer reachable from other threads; one turn runs the
        // close callbacks of the handles closed so far.
        unsafe {
            uv::uv_close(wake.as_ptr().cast(), Some(free_record::<uv::uv_async_t>));
            uv::uv_run(raw.as_ptr(), uv::uv_run_mode_UV_RUN_NOWAIT);
            if uv::uv_loop_close(raw.as_ptr()) == 0 {
                drop(Box::from_raw(raw.as_ptr()));
            }
        }
    }
}

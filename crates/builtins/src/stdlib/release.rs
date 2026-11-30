//! GIL releases around the blocking calls of native modules (docs/design/threads.md §5).
//!
//! CPython brackets every call that may block, and every long computation on a large buffer,
//! with `Py_BEGIN_ALLOW_THREADS` / `Py_END_ALLOW_THREADS`; [`released`] is that bracket and
//! [`syscall`] adds PEP 475's retry of an interrupted system call. Code inside the bracket
//! follows rules R0–R7 (`docs/design/threads.md` §5.1): no `Value`, heap object, interpreter
//! field or Python exception; it reads Rust-owned memory, immutable `bytes`/`str` payloads of
//! objects the caller's frame holds, or a pinned buffer (`objects::buffer::PinnedView`), and
//! returns an `errno` the caller turns into an exception once the GIL is held again.
//! [`NativeMutex`] guards a native object's interior state while one thread uses it without
//! the GIL (CPython's per-object locks, rule R3).

use core::cell::Cell;
use core::ffi::c_int;
use core::sync::atomic::Ordering;
#[cfg(all(unix, not(target_os = "emscripten")))]
use std::sync::Arc;
#[cfg(all(unix, not(target_os = "emscripten")))]
use std::time::Duration;
use std::time::Instant;

use abi::Value;
use objects::buffer::{self, BufferFlags, PinnedView, RawSlice};
use objects::bytes::{self, Bytes};
use objects::{BuiltinType, Gc, PyResult, Rt};
use vm::VmThread;
use vm::gil::{Wait, WaitWord};
#[cfg(all(unix, not(target_os = "emscripten")))]
use vm::threads::StopSignal;

/// Runs `blocking` once with the GIL released (CPython's `Py_BEGIN_ALLOW_THREADS` ...
/// `Py_END_ALLOW_THREADS`).
///
/// Other threads run Python meanwhile, so for the caller this is a call that may run any
/// Python and collect (rule R0). `blocking` touches no heap object,
/// `Value`, interpreter field or reference count, and raises nothing (rule R1).
pub fn released<R: Send>(rt: &mut Rt, blocking: impl FnOnce() -> R + Send) -> R {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.allow_threads(blocking)
}

/// [`released`], with the thread's `_x2.interrupt` kick armed meanwhile (ADR 0209).
///
/// An interrupt makes the system call `blocking` waits in fail with `EINTR`, which the caller
/// answers with [`VmThread::service_poll`] (it raises the `KeyboardInterrupt`). On threads
/// `_x2.interrupt` cannot target it is [`released`].
pub fn interruptible<R: Send>(rt: &mut Rt, blocking: impl FnOnce() -> R + Send) -> R {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.arm_interrupt_kick();
    let result = vm.allow_threads(blocking);
    vm.disarm_interrupt_kick();
    result
}

/// Runs the system call wrapper `call` with the GIL released until it ends with anything but
/// `EINTR` (PEP 475).
///
/// After each `EINTR` the GIL is taken back and the poll bits are serviced,
/// so the main thread runs the due Python signal handlers, whose exception ends the call, and
/// a pending `_x2.interrupt` raises `KeyboardInterrupt` ([`interruptible`]).
/// `call` returns the failing `errno` (read inside the closure, see [`errno`]); it obeys the
/// rules of [`released`].
pub fn syscall<T: Send>(
    rt: &mut Rt,
    mut call: impl FnMut() -> Result<T, c_int> + Send,
) -> PyResult<Result<T, c_int>> {
    loop {
        match interruptible(rt, &mut call) {
            // SAFETY: native entry points receive the executing thread's linked runtime.
            Err(libc::EINTR) => unsafe { VmThread::from_rt(rt) }.service_poll()?,
            done => return Ok(done),
        }
    }
}

/// The active cross-thread interrupt signal of the running thread, if any (ADR 0206).
///
/// Returns `None` on the main interpreter and on threads started with `threading`, so those
/// paths pay no wake-pipe overhead.
#[cfg(all(unix, not(target_os = "emscripten")))]
pub fn interrupt_signal(rt: &mut Rt) -> Option<Arc<StopSignal>> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.interrupt_signal()
}

/// Fallback poll slice when a wake-up pipe cannot be allocated (descriptor exhaustion).
#[cfg(all(unix, not(target_os = "emscripten")))]
pub const FALLBACK_SLICE_MS: c_int = 20;

/// Waits until `fd` reports `events` or `deadline` passes, waking immediately on `signal`
/// (ADR 0206).
///
/// Returns `Ok(Ok(true))` when `fd` has any `revents` (including `POLLHUP`/`POLLERR`/`POLLNVAL`),
/// `Ok(Ok(false))` on timeout, `Ok(Err(errno))` on a non-`EINTR` `poll` error, or `Err(raised)`
/// when a signal handler or cross-thread interrupt raised.
#[cfg(all(unix, not(target_os = "emscripten")))]
pub fn poll_fd_interruptible(
    rt: &mut Rt,
    fd: c_int,
    events: i16,
    deadline: Option<Instant>,
    signal: &StopSignal,
) -> PyResult<Result<bool, c_int>> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.service_poll()?;
    let wake_fd = signal.wake_fd();
    loop {
        let timeout_ms = match deadline {
            None => {
                if wake_fd.is_some() {
                    -1
                } else {
                    FALLBACK_SLICE_MS
                }
            }
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(Ok(false));
                }
                let ms = i32::try_from(remaining.as_nanos().div_ceil(1_000_000))
                    .unwrap_or(i32::MAX)
                    .max(1);
                if wake_fd.is_some() {
                    ms
                } else {
                    ms.min(FALLBACK_SLICE_MS)
                }
            }
        };
        let mut fds = [
            libc::pollfd {
                fd,
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let count: libc::nfds_t = if wake_fd.is_some() { 2 } else { 1 };
        let res = released(rt, || {
            // SAFETY: `fds` holds `count` writable pollfd entries for the call.
            check(unsafe { libc::poll(fds.as_mut_ptr(), count, timeout_ms) })
        });
        match res {
            Err(libc::EINTR) => {
                // SAFETY: native entry points receive the executing thread's linked runtime.
                unsafe { VmThread::from_rt(rt) }.service_poll()?;
            }
            Err(code) => return Ok(Err(code)),
            Ok(0) => {
                if wake_fd.is_none() {
                    // SAFETY: native entry points receive the executing thread's linked runtime.
                    unsafe { VmThread::from_rt(rt) }.service_poll()?;
                }
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Ok(Ok(false));
                }
            }
            Ok(_) => {
                if wake_fd.is_some() && fds[1].revents != 0 {
                    // SAFETY: native entry points receive the executing thread's linked runtime.
                    unsafe { VmThread::from_rt(rt) }.service_poll()?;
                    signal.drain_if_idle();
                }
                if fds[0].revents != 0 {
                    return Ok(Ok(true));
                }
            }
        }
    }
}

/// Closes a temporary descriptor when dropped.
#[cfg(all(unix, not(target_os = "emscripten")))]
struct OwnedRawFd(c_int);

#[cfg(all(unix, not(target_os = "emscripten")))]
impl Drop for OwnedRawFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: owned temporary descriptor not shared elsewhere.
            unsafe { libc::close(self.0) };
        }
    }
}

/// Waits until child `pid` exits or `signal` fires, using `kqueue(EVFILT_PROC)` on macOS.
/// Returns `Ok(true)` if the wait completed/woke, or `Ok(false)` to fall back to polling.
#[cfg(target_os = "macos")]
fn wait_proc_exit(rt: &mut Rt, pid: libc::pid_t, signal: &StopSignal) -> PyResult<bool> {
    let Some(wake_fd) = signal.wake_fd() else {
        return Ok(false);
    };
    // SAFETY: `kqueue` takes no arguments.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Ok(false);
    }
    let kq = OwnedRawFd(kq);
    // SAFETY: scalar fcntl on an owned kqueue descriptor.
    unsafe {
        let flags = libc::fcntl(kq.0, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(kq.0, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
    let changes = [
        libc::kevent {
            ident: pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: core::ptr::null_mut(),
        },
        libc::kevent {
            ident: wake_fd as usize,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD,
            fflags: 0,
            data: 0,
            udata: core::ptr::null_mut(),
        },
    ];
    // SAFETY: `kevent` is plain integers and a nullable pointer, valid when zeroed.
    let mut events: [libc::kevent; 2] = unsafe { core::mem::zeroed() };
    let kq_fd = kq.0;
    // SAFETY: both slices are Rust-owned plain C records used exclusively by this call.
    let args = unsafe { Detached::new((changes, &mut events)) };
    let res = released(rt, || {
        let (changes, events) = args.into_inner();
        // SAFETY: `changes` and `events` are valid arrays of length 2.
        check(unsafe {
            libc::kevent(
                kq_fd,
                changes.as_ptr(),
                changes.len() as c_int,
                events.as_mut_ptr(),
                events.len() as c_int,
                core::ptr::null(),
            )
        })
    });
    drop(kq);
    match res {
        Ok(count) => {
            let mut woke_by_signal = false;
            for event in &events[..count as usize] {
                if event.filter == libc::EVFILT_READ && event.ident == wake_fd as usize {
                    woke_by_signal = true;
                }
            }
            if woke_by_signal {
                // SAFETY: native entry points receive the executing thread's linked runtime.
                unsafe { VmThread::from_rt(rt) }.service_poll()?;
                signal.drain_if_idle();
            }
            Ok(true)
        }
        Err(libc::EINTR) => {
            // SAFETY: native entry points receive the executing thread's linked runtime.
            unsafe { VmThread::from_rt(rt) }.service_poll()?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// Waits until child `pid` exits or `signal` fires, using `pidfd_open` + `poll` on Linux.
#[cfg(target_os = "linux")]
fn wait_proc_exit(rt: &mut Rt, pid: libc::pid_t, signal: &StopSignal) -> PyResult<bool> {
    // SAFETY: `SYS_pidfd_open(pid, 0)` takes scalar arguments and returns a new fd or -1.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) as c_int };
    if pidfd < 0 {
        return Ok(errno() == libc::ESRCH);
    }
    let pidfd = OwnedRawFd(pidfd);
    let _ = poll_fd_interruptible(rt, pidfd.0, libc::POLLIN, None, signal)?;
    Ok(true)
}

/// Runs a blocking `waitpid` that wakes immediately on `signal` (ADR 0206).
#[cfg(all(unix, not(target_os = "emscripten")))]
pub fn wait_pid_interruptible(
    rt: &mut Rt,
    pid: libc::pid_t,
    options: c_int,
    signal: &StopSignal,
) -> PyResult<Result<(libc::pid_t, c_int), c_int>> {
    if options & libc::WNOHANG != 0 {
        return syscall(rt, || {
            let mut status = 0;
            // SAFETY: `status` is writable scalar storage.
            let res = unsafe { libc::waitpid(pid, &raw mut status, options) };
            if res < 0 {
                Err(errno())
            } else {
                Ok((res, status))
            }
        });
    }
    let mut delay = Duration::from_millis(1);
    loop {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        vm.service_poll()?;
        let mut status = 0;
        // SAFETY: `status` is writable scalar storage; `WNOHANG` never blocks.
        let res = unsafe { libc::waitpid(pid, &raw mut status, options | libc::WNOHANG) };
        if res > 0 {
            return Ok(Ok((res, status)));
        }
        if res < 0 {
            let code = errno();
            if code == libc::EINTR {
                continue;
            }
            return Ok(Err(code));
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if pid > 0 && options == 0 && wait_proc_exit(rt, pid, signal)? {
            continue;
        }
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let _ = vm.park(None, Some(Instant::now() + delay));
        delay = (delay * 2).min(Duration::from_millis(20));
    }
}

/// Runs a non-blocking wait probe (`WNOHANG`) in a park-backoff loop so `wait`/`wait3`/`wait4`/
/// `waitid` wake immediately on cross-thread interrupts (ADR 0206).
///
/// `probe` returns `Ok(Some(value))` when a child was reaped, `Ok(None)` when none is ready
/// yet, or `Err(errno)`.
#[cfg(all(unix, not(target_os = "emscripten")))]
pub fn retry_wait_interruptible<T>(
    rt: &mut Rt,
    mut probe: impl FnMut() -> Result<Option<T>, c_int>,
) -> PyResult<Result<T, c_int>> {
    let mut delay = Duration::from_millis(1);
    loop {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        vm.service_poll()?;
        match probe() {
            Ok(Some(value)) => return Ok(Ok(value)),
            Ok(None) => {
                let _ = vm.park(None, Some(Instant::now() + delay));
                delay = (delay * 2).min(Duration::from_millis(20));
            }
            Err(libc::EINTR) => {}
            Err(code) => return Ok(Err(code)),
        }
    }
}

/// The calling thread's `errno`; read it inside the closure that made the failing call, as
/// taking the GIL back may change it.
#[must_use]
pub fn errno() -> c_int {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// The result of a C call that returns `-1` and sets `errno` on failure.
pub fn check(result: c_int) -> Result<c_int, c_int> {
    if result == -1 {
        Err(errno())
    } else {
        Ok(result)
    }
}

/// The result of a C call that returns a byte count, or `-1` and sets `errno` on failure.
pub fn check_size(result: isize) -> Result<usize, c_int> {
    usize::try_from(result).map_err(|_| errno())
}

/// The bytes of a bytes-like argument kept readable for code running without the GIL (CPython's
/// `y*` arguments).
///
/// They are the pinned export (a `bytearray` cannot resize meanwhile), requested as
/// `PyBUF_SIMPLE`: a non-contiguous exporter such as a strided `memoryview` raises
/// `BufferError`, as in CPython. An exact `bytes` is borrowed without an export: it is
/// immutable and nonmoving, its export cannot be overridden, and the caller's argument keeps
/// it alive. Release it with [`Self::release`] on every path.
#[must_use = "held bytes must be released with `HeldBytes::release`"]
pub enum HeldBytes {
    /// An exact `bytes`.
    Exact(Gc<Bytes>),
    /// Any other exporter.
    Pinned {
        /// The export, held until `release`.
        pinned: PinnedView,
        /// The pinned export's bytes.
        raw: RawSlice,
    },
}

impl HeldBytes {
    /// Holds the bytes of `value`, raising `TypeError` for an object without the buffer
    /// protocol and `BufferError` for a non-contiguous export.
    pub fn new(rt: &mut Rt, value: Value) -> PyResult<Self> {
        if rt.is_exact(value, BuiltinType::Bytes)
            && let Some(data) = Gc::<Bytes>::downcast(value)
        {
            return Ok(Self::Exact(data));
        }
        let view = buffer::get(rt, value, BufferFlags::SIMPLE)?;
        let pinned = view.detach();
        let raw = pinned
            .as_raw()
            .expect("a PyBUF_SIMPLE export is C-contiguous");
        Ok(Self::Pinned { pinned, raw })
    }

    /// The bytes; the slice may go into a closure passed to [`released`] or [`syscall`].
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Exact(data) => bytes::as_bytes(data),
            // SAFETY: the view stays pinned until `release`, which takes `self`.
            Self::Pinned { raw, .. } => unsafe { raw.as_slice() },
        }
    }

    /// Ends the pin, with the GIL held.
    pub fn release(self, rt: &mut Rt) {
        if let Self::Pinned { pinned, .. } = self {
            pinned.release(rt);
        }
    }
}

/// A native object's interior state handed to code that runs without the GIL although its
/// type is not `Send` (a codec stream holding C pointers).
///
/// The caller guards it with a
/// [`NativeMutex`] so no other thread uses it meanwhile (rule R3). Use it through
/// [`Self::get_mut`] or [`Self::into_inner`] inside the closure, so the closure captures the
/// wrapper rather than its field.
pub struct Detached<T>(T);

#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "the point of `Detached`: `new`'s contract stands in for `T: Send`"
)]
// SAFETY: `Detached::new`'s contract: the wrapped state is used by one thread at a time (the
// releasing thread's closure, then the same thread under the GIL again) and holds no heap
// object or `Value`.
unsafe impl<T> Send for Detached<T> {}

impl<T> Detached<T> {
    /// Wraps `value` for a closure passed to [`released`].
    ///
    /// # Safety
    /// `value` holds no `Value`, `Gc` or other heap reference, and nothing else uses what it
    /// refers to until the closure returns (the caller holds the owning object's
    /// [`NativeMutex`], or owns the state outright).
    pub const unsafe fn new(value: T) -> Self {
        Self(value)
    }

    /// The wrapped value.
    pub const fn get_mut(&mut self) -> &mut T {
        &mut self.0
    }

    /// Unwraps the value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

/// The lock word is free.
const FREE: u32 = 0;
/// The lock is held and nobody waits.
const HELD: u32 = 1;
/// The lock is held and a thread may wait for it.
const CONTENDED: u32 = 2;

/// A lock taken and dropped under the GIL that guards a native object's state while its holder
/// releases the GIL.
///
/// It is CPython's per-object `PyMutex` (`ENTER_ZLIB`, `ENTER_HASHLIB`, the buffered streams'
/// lock). A thread finding it held waits with the GIL released; the wait is
/// not interrupted by signals (handlers run once the waiter is back in Python).
#[derive(Debug, Default)]
pub struct NativeMutex {
    word: WaitWord,
    /// The holder's [`VmThread::thread_serial`], `0` when free.
    owner: Cell<u64>,
}

impl NativeMutex {
    /// A free lock.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            word: WaitWord::new(),
            owner: Cell::new(0),
        }
    }

    /// Whether the running thread holds the lock (a holder calling back into itself).
    pub fn held_here(&self, rt: &mut Rt) -> bool {
        let owner = self.owner.get();
        // SAFETY: native entry points receive the executing thread's linked runtime.
        owner != 0 && owner == unsafe { VmThread::from_rt(rt) }.thread_serial()
    }

    /// Tests the lock without taking it. While the caller keeps the GIL and runs no
    /// callbacks, nobody can acquire a lock observed to be free.
    pub fn is_free(&self) -> bool {
        self.word.get() == FREE
    }

    /// Takes the lock if it is free.
    pub fn try_lock(&self, rt: &mut Rt) -> Option<NativeGuard<'_>> {
        if self.word.get() != FREE {
            return None;
        }
        self.word.set(HELD);
        // SAFETY: native entry points receive the executing thread's linked runtime.
        self.owner
            .set(unsafe { VmThread::from_rt(rt) }.thread_serial());
        Some(NativeGuard { mutex: self })
    }

    /// Takes the lock, waiting with the GIL released while another thread holds it.
    pub fn lock(&self, rt: &mut Rt) -> NativeGuard<'_> {
        assert!(self.acquire(rt, None), "unbounded native lock must be available");
        NativeGuard { mutex: self }
    }

    /// Takes the lock, waiting with the GIL released while another thread holds it, at most
    /// until `deadline` (`None`: no limit); `None` when the deadline passed first.
    pub fn lock_until(&self, rt: &mut Rt, deadline: Option<Instant>) -> Option<NativeGuard<'_>> {
        if self.acquire(rt, deadline) {
            Some(NativeGuard { mutex: self })
        } else {
            None
        }
    }

    /// Runs `body` with the lock dropped when the running thread holds it, and takes it back
    /// afterwards (waiting if another thread took it meanwhile): a holder calling out to code
    /// that may take the lock itself, such as a subclass override.
    pub fn unlocked<T>(&self, rt: &mut Rt, body: impl FnOnce(&mut Rt) -> T) -> T {
        if !self.held_here(rt) {
            return body(rt);
        }
        self.unlock();
        let result = body(rt);
        assert!(self.acquire(rt, None), "unbounded native lock must be available");
        result
    }

    /// Frees the lock and wakes its waiters.
    fn unlock(&self) {
        self.owner.set(0);
        if self.word.atomic().swap(FREE, Ordering::Release) == CONTENDED {
            self.word.wake_all();
        }
    }

    /// Takes the lock for the running thread unless `deadline` passes first.
    fn acquire(&self, rt: &mut Rt, deadline: Option<Instant>) -> bool {
        let word = &self.word;
        // Every change of the word happens under the GIL, so this loop and the holder's
        // release never race; the wait itself compares the word like a futex, so a release
        // between dropping the GIL and sleeping is not missed.
        while word.get() != FREE {
            word.set(CONTENDED);
            match released(rt, || word.wait(CONTENDED, deadline)) {
                Wait::TimedOut if word.get() != FREE => return false,
                #[cfg(target_os = "emscripten")]
                Wait::Unavailable => return false,
                _ => {}
            }
        }
        // Waiters woken with this one find the word held and mark it contended again.
        word.set(HELD);
        // SAFETY: native entry points receive the executing thread's linked runtime.
        self.owner
            .set(unsafe { VmThread::from_rt(rt) }.thread_serial());
        true
    }
}

/// A held [`NativeMutex`]; dropping it (under the GIL) frees the lock and wakes its waiters.
#[must_use = "the lock is released when the guard drops"]
#[derive(Debug)]
pub struct NativeGuard<'a> {
    mutex: &'a NativeMutex,
}

impl Drop for NativeGuard<'_> {
    fn drop(&mut self) {
        self.mutex.unlock();
    }
}

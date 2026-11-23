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
use std::time::Instant;

use abi::Value;
use objects::buffer::{self, BufferFlags, PinnedView, RawSlice};
use objects::{PyResult, Rt};
use vm::VmThread;
use vm::gil::{Wait, WaitWord};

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

/// Runs the system call wrapper `call` with the GIL released until it ends with anything but
/// `EINTR` (PEP 475).
///
/// After each `EINTR` the GIL is taken back and the poll bits are serviced,
/// so the main thread runs the due Python signal handlers, whose exception ends the call.
/// `call` returns the failing `errno` (read inside the closure, see [`errno`]); it obeys the
/// rules of [`released`].
pub fn syscall<T: Send>(
    rt: &mut Rt,
    mut call: impl FnMut() -> Result<T, c_int> + Send,
) -> PyResult<Result<T, c_int>> {
    loop {
        match released(rt, &mut call) {
            // SAFETY: native entry points receive the executing thread's linked runtime.
            Err(libc::EINTR) => unsafe { VmThread::from_rt(rt) }.service_poll()?,
            done => return Ok(done),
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
/// `BufferError`, as in CPython. Release it with [`Self::release`] on every path.
#[must_use = "held bytes must be released with `HeldBytes::release`"]
pub struct HeldBytes {
    pinned: PinnedView,
    /// The pinned export's bytes.
    raw: RawSlice,
}

impl HeldBytes {
    /// Holds the bytes of `value`, raising `TypeError` for an object without the buffer
    /// protocol and `BufferError` for a non-contiguous export.
    pub fn new(rt: &mut Rt, value: Value) -> PyResult<Self> {
        let view = buffer::get(rt, value, BufferFlags::SIMPLE)?;
        let pinned = view.detach();
        let raw = pinned
            .as_raw()
            .expect("a PyBUF_SIMPLE export is C-contiguous");
        Ok(Self { pinned, raw })
    }

    /// The bytes; the slice may go into a closure passed to [`released`] or [`syscall`].
    pub const fn as_slice(&self) -> &[u8] {
        // SAFETY: the view stays pinned until `release`, which takes `self`.
        unsafe { self.raw.as_slice() }
    }

    /// Ends the pin, with the GIL held.
    pub fn release(self, rt: &mut Rt) {
        self.pinned.release(rt);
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

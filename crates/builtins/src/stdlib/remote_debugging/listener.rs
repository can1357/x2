//! The target's listener (ADR 0122): a thread without a Python thread state that accepts
//! connections on the process's socket and answers each one on a thread of its own, reading
//! the interpreter only while it holds the GIL as an inspector.

use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU64, Ordering};
use std::env;
use std::io;
use std::os::unix::io::{FromRawFd, IntoRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use vm::gil::Gil;
use vm::remote::{self, Reader, StackOptions, Writer};
use vm::{Interpreter, VmThread, interpreters};

use super::channel::{
    self, ASYNC_STACK, AWAITED, EXEC, FAILED, GC_STATS, OK, PAUSE, RESUME, STACK,
};
use super::tasks;
use crate::stdlib::x2_introspect::dis_view;

/// The main interpreter the listener inspects.
static INTERPRETER: AtomicPtr<Interpreter> = AtomicPtr::new(core::ptr::null_mut());
/// Its GIL (an `Arc` reference leaked for the listener: the interpreter may drop its own
/// while a connection thread still waits).
static GIL: AtomicPtr<Gil> = AtomicPtr::new(core::ptr::null_mut());
/// Whether `sys.is_remote_debug_enabled()`: scripts are accepted.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// The process-owned listening socket, -1 when none. The listener thread does not close it.
static LISTENER: AtomicI32 = AtomicI32::new(-1);
/// Where [`LISTENER`]'s binding stands, for the pid in the bits above the low eight ([`phase`];
/// 0 when none): only that pid's [`stop`] removes the socket, after a bind in progress ends.
static PHASE: AtomicU64 = AtomicU64::new(0);

/// [`PHASE`]: the listener thread is started, nothing is bound yet.
const SPAWNED: u64 = 1;
/// [`PHASE`]: the listener thread is binding the socket.
const BINDING: u64 = 2;
/// [`PHASE`]: the socket is bound and listening.
const BOUND: u64 = 3;
/// [`PHASE`]: nothing is or will be bound (the process exits, or binding failed).
const STOPPED: u64 = 4;

/// The [`PHASE`] word of `step` for process `pid`.
fn phase(pid: u32, step: u64) -> u64 {
    (u64::from(pid) << 8) | step
}

/// This process's pid.
fn own_pid() -> u32 {
    // SAFETY: `getpid` has no preconditions.
    unsafe { libc::getpid() }.unsigned_abs()
}

/// The native stack of the connection threads: they walk iteratively and keep their buffers
/// on the Rust heap.
const STACK_BYTES: usize = 256 << 10;

/// The native stack of the listener thread, which only accepts connections.
const LISTENER_STACK_BYTES: usize = 64 << 10;

/// Back off if an accept cannot get resources but the connection is still pending.
const RESOURCE_RETRY_DELAY: Duration = Duration::from_millis(10);

/// `sys.is_remote_debug_enabled()`: true in a command-line process unless
/// `PYTHON_DISABLE_REMOTE_DEBUG` (without `-E`) or `-X disable-remote-debug` disabled it.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Whether `vm`'s command line enables remote debugging (CPython's `config_init_remote_debug`);
/// false for interpreters no command line configured.
fn configured(vm: &VmThread) -> bool {
    let Some(invocation) = interpreters::startup_of(vm) else {
        return false;
    };
    let by_option = invocation
        .xoptions
        .iter()
        .any(|(name, _)| name == "disable-remote-debug");
    let by_environment = !invocation.flags.ignore_environment
        && env::var_os("PYTHON_DISABLE_REMOTE_DEBUG").is_some();
    !by_option && !by_environment
}

/// Starts a listener for a command-line main interpreter: creates its socket's descriptor
/// before returning, so the program never races it for descriptors, and leaves binding it,
/// file-system work included, to the listener thread (inspectors retry while a young process
/// binds, `channel::connect`).
pub fn start(vm: &mut VmThread) {
    if interpreters::startup_of(vm).is_none() || !interpreters::is_main(vm) {
        return;
    }
    ENABLED.store(configured(vm), Ordering::Release);
    INTERPRETER.store(vm.interpreter_ptr(), Ordering::Release);

    let Ok(socket) = channel::socket() else {
        return;
    };
    let gil = Arc::clone(vm.gil());
    GIL.store(Arc::as_ptr(&gil).cast_mut(), Ordering::Release);
    PHASE.store(phase(own_pid(), SPAWNED), Ordering::Release);
    LISTENER.store(socket.into_raw_fd(), Ordering::Release);
    if spawn_listener() {
        // Keep the GIL alive for connection threads, even at exit. An earlier start's
        // reference (the parent's GIL in a forked child) stays leaked.
        let _ = Arc::into_raw(gil);
    } else {
        close_listener();
        GIL.store(core::ptr::null_mut(), Ordering::Release);
    }
}

/// The listener thread's entry point.
extern "C" fn listener_main(_: *mut libc::c_void) -> *mut libc::c_void {
    listen();
    core::ptr::null_mut()
}

/// Starts the listener thread, detached. A plain `pthread_create`, not `std::thread`: Rust's
/// thread start reads the new thread's attributes, whose cpuset allocation makes glibc map a
/// malloc arena for the thread, a cost every process would pay at start-up. A failure leaves
/// the process without a listener, as a process whose socket cannot be created would be.
///
/// The thread blocks every signal (it inherits the mask set around its creation): a signal
/// sent to the process must reach a Python thread, or stay pending while they block it
/// (`signal.sigpending`), as in CPython, which has no such thread.
fn spawn_listener() -> bool {
    // SAFETY: `attributes` and the masks are initialised before use and the attributes
    // destroyed after; the thread uses the published listening socket.
    // The calling thread's mask is restored before returning.
    unsafe {
        let mut attributes: libc::pthread_attr_t = core::mem::zeroed();
        if libc::pthread_attr_init(&raw mut attributes) != 0 {
            return false;
        }
        let mut all: libc::sigset_t = core::mem::zeroed();
        let mut previous: libc::sigset_t = core::mem::zeroed();
        let ready = libc::pthread_attr_setstacksize(&raw mut attributes, LISTENER_STACK_BYTES) == 0
            && libc::pthread_attr_setdetachstate(
                &raw mut attributes,
                libc::PTHREAD_CREATE_DETACHED,
            ) == 0
            && libc::sigfillset(&raw mut all) == 0
            && libc::pthread_sigmask(libc::SIG_SETMASK, &raw const all, &raw mut previous) == 0;
        let started = if ready {
            let mut thread: libc::pthread_t = core::mem::zeroed();
            let started = libc::pthread_create(
                &raw mut thread,
                &raw const attributes,
                listener_main,
                core::ptr::null_mut(),
            ) == 0;
            libc::pthread_sigmask(
                libc::SIG_SETMASK,
                &raw const previous,
                core::ptr::null_mut(),
            );
            started
        } else {
            false
        };
        libc::pthread_attr_destroy(&raw mut attributes);
        started
    }
}

/// Closes the socket when no listener thread can be using it here (failed spawn or after fork).
fn close_listener() {
    PHASE.store(0, Ordering::Release);
    let fd = LISTENER.swap(-1, Ordering::AcqRel);
    if fd >= 0 {
        // SAFETY: only the calling thread owns the descriptor in this process.
        unsafe { libc::close(fd) };
    }
}

/// The forked child's listener: the parent's socket is closed and a new one bound under the
/// child's pid.
pub fn after_fork_child(vm: &mut VmThread) {
    close_listener();
    GIL.store(core::ptr::null_mut(), Ordering::Release);
    if !INTERPRETER.load(Ordering::Acquire).is_null() {
        start(vm);
    }
}

/// Forgets this process's socket at interpreter exit (after `Gil::set_finalizing`, so no
/// connection thread reads the interpreter any more).
pub fn stop() {
    INTERPRETER.store(core::ptr::null_mut(), Ordering::Release);
    GIL.store(core::ptr::null_mut(), Ordering::Release);
    let pid = own_pid();
    // A bind in progress finishes first, so no socket file outlives the process; one not
    // started yet never starts.
    loop {
        let current = PHASE.load(Ordering::Acquire);
        if current >> 8 != u64::from(pid) {
            return;
        }
        let step = current & 0xff;
        if step == BINDING {
            thread::yield_now();
            continue;
        }
        if step != SPAWNED && step != BOUND {
            return;
        }
        let stopped = phase(pid, STOPPED);
        if PHASE
            .compare_exchange(current, stopped, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if step == BOUND {
                channel::remove(pid);
            }
            return;
        }
    }
}

/// Waits for a pending connection without reserving a descriptor as Linux `accept` does.
fn wait_for_client(fd: RawFd) -> bool {
    let mut entry = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `entry` is one writable pollfd for the duration of the call.
        if unsafe { libc::poll(&raw mut entry, 1, -1) } >= 0 {
            return entry.revents & libc::POLLIN != 0;
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EAGAIN | libc::ENOMEM) => thread::sleep(RESOURCE_RETRY_DELAY),
            _ => return false,
        }
    }
}

/// The listener thread: binds the socket `start` created, then accepts on it and serves each
/// connection separately.
fn listen() {
    let fd = LISTENER.load(Ordering::Acquire);
    let pid = own_pid();
    let spawned = phase(pid, SPAWNED);
    if PHASE
        .compare_exchange(spawned, phase(pid, BINDING), Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // The interpreter exits already.
        return;
    }
    // The descriptor must stay open even if binding fails or the loop ends: a concurrent fork
    // must not inherit an untracked socket or close a different file that took its number.
    if channel::listen(fd, pid).is_err() {
        channel::remove(pid);
        PHASE.store(phase(pid, STOPPED), Ordering::Release);
        return;
    }
    PHASE.store(phase(pid, BOUND), Ordering::Release);
    // SAFETY: `start` publishes the owned socket before spawning this sole listener thread.
    let listener = ManuallyDrop::new(unsafe { UnixListener::from_raw_fd(fd) });
    let uid = channel::own_uid();
    while wait_for_client(fd) {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) => match error.raw_os_error() {
                Some(libc::EINTR | libc::EAGAIN | libc::ECONNABORTED) => continue,
                Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM) => {
                    thread::sleep(RESOURCE_RETRY_DELAY);
                    continue;
                }
                _ => break,
            },
        };
        // Linux accepts into blocking mode; other platforms may inherit O_NONBLOCK.
        #[cfg(not(target_os = "linux"))]
        if stream.set_nonblocking(false).is_err() {
            continue;
        }
        let _spawned = thread::Builder::new()
            .stack_size(STACK_BYTES)
            .spawn(move || serve(stream, uid, pid));
    }

    // Stop accepting new clients after a terminal error without relinquishing the fd.
    // SAFETY: `shutdown` takes scalar arguments and does not close the descriptor.
    unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
}

/// Answers one connection until it closes; a peer that is neither this user nor root gets
/// nothing.
fn serve(mut stream: UnixStream, uid: u32, pid: u32) {
    if !channel::peer_uid(&stream).is_some_and(|peer| peer == uid || peer == 0) {
        return;
    }
    let mut hello = Vec::with_capacity(13);
    hello.extend_from_slice(&channel::MAGIC);
    hello.extend_from_slice(&channel::VERSION.to_le_bytes());
    hello.extend_from_slice(&pid.to_le_bytes());
    hello.push(u8::from(enabled()));
    if channel::send(&mut stream, &hello).is_err() {
        return;
    }
    while let Ok(request) = channel::receive(&mut stream) {
        let reply = match request.first().copied() {
            Some(PAUSE) => {
                if pause(&mut stream).is_err() {
                    return;
                }
                continue;
            }
            Some(RESUME) => ok(&[0]),
            Some(EXEC) => {
                if exec(&mut stream, request.get(1..).unwrap_or_default()).is_err() {
                    return;
                }
                continue;
            }
            _ => {
                let result = inspect(|vm, holder| answer(vm, holder, &request));
                result
                    .unwrap_or_else(|| Err(no_interpreter()))
                    .map_or_else(|message| failed(&message), |body| ok(&body))
            }
        };
        if channel::send(&mut stream, &reply).is_err() {
            return;
        }
    }
}

/// Posts to the interpreter's main thread, never to the holder that the inspector parked.
fn post_script(interp: &Interpreter, path: &[u8]) {
    let main = interp.threads().main();
    // SAFETY: the caller holds the GIL as an inspector and a live interpreter has a main state.
    let poll = unsafe { &(*(*main).thread()).poll };
    remote::post_script(path.to_vec(), poll);
}

/// `sys.remote_exec` outside a pause: replies, then posts the script.
///
/// In this order because the main thread may run the script and end the process at once,
/// before a reply sent afterwards would leave (the caller would see the connection drop).
fn exec(stream: &mut UnixStream, path: &[u8]) -> io::Result<()> {
    let posted = inspect(|interp, _| -> io::Result<()> {
        if !enabled() {
            let message = "Remote debugging is not enabled in the remote process";
            return channel::send(stream, &failed(message));
        }
        channel::send(stream, &ok(&[]))?;
        post_script(interp, path);
        Ok(())
    });
    match posted {
        Some(result) => result,
        None => channel::send(stream, &failed(&no_interpreter())),
    }
}

/// `pause_threads`: holds the GIL and answers requests with it held until `RESUME` or the
/// end of the connection.
fn pause(stream: &mut UnixStream) -> io::Result<()> {
    let paused = inspect(|interp, holder| -> io::Result<()> {
        channel::send(stream, &ok(&[1]))?;
        loop {
            let request = channel::receive(stream)?;
            let reply = match request.first().copied() {
                Some(RESUME) => {
                    channel::send(stream, &ok(&[1]))?;
                    return Ok(());
                }
                Some(PAUSE) => ok(&[0]),
                _ => answer(interp, holder, &request)
                    .map_or_else(|message| failed(&message), |body| ok(&body)),
            };
            channel::send(stream, &reply)?;
        }
    });
    match paused {
        Some(result) => result,
        None => channel::send(stream, &failed(&no_interpreter())),
    }
}

/// Runs `body` with the main interpreter's GIL held as an inspector; `None` when there is no
/// interpreter to inspect (it finalizes or is gone).
fn inspect<R>(body: impl FnOnce(&Interpreter, usize) -> R) -> Option<R> {
    let gil = GIL.load(Ordering::Acquire);
    if gil.is_null() {
        return None;
    }
    // SAFETY: the pointer came from `Arc::into_raw` in `start`, whose reference is never
    // dropped; the extra strong count is this thread's own.
    let gil = unsafe {
        Arc::increment_strong_count(gil);
        Arc::from_raw(gil)
    };
    gil.inspect(|holder| {
        let interp = INTERPRETER.load(Ordering::Acquire);
        if interp.is_null() {
            return None;
        }
        // SAFETY: the interpreter lives while its GIL is held and it does not finalize
        // (`Gil::inspect` refuses then); every Python thread is parked at a safe point.
        Some(body(unsafe { &*interp }, holder))
    })
    .flatten()
}

/// The answer to an inspection or exec request, or a `RuntimeError` message.
fn answer(interp: &Interpreter, holder: usize, request: &[u8]) -> Result<Vec<u8>, String> {
    let mut input = Reader::new(request.get(1..).unwrap_or_default());
    let malformed = || "Malformed remote debugging request".to_owned();
    match request.first().copied() {
        Some(EXEC) => {
            // While paused ([`pause`]): the reply leaves before the GIL does, so before the
            // main thread can run the script.
            if !enabled() {
                return Err("Remote debugging is not enabled in the remote process".to_owned());
            }
            post_script(interp, input.rest());
            Ok(Vec::new())
        }
        Some(STACK) => {
            let options = StackOptions::decode(&mut input).ok_or_else(malformed)?;
            stacks(interp, holder, options)
        }
        Some(AWAITED) => {
            let opcodes = input.u8().ok_or_else(malformed)? != 0;
            let mut out = Writer::new();
            // SAFETY: as above.
            unsafe { tasks::write_awaited_by(interp, opcodes, &mut out) }.map_err(str::to_owned)?;
            Ok(out.finish())
        }
        Some(ASYNC_STACK) => {
            let opcodes = input.u8().ok_or_else(malformed)? != 0;
            let mut out = Writer::new();
            // SAFETY: as above.
            unsafe { tasks::write_async_stacks(interp, opcodes, &mut out) }
                .map_err(str::to_owned)?;
            Ok(out.finish())
        }
        Some(GC_STATS) => {
            let all_interpreters = input.u8().ok_or_else(malformed)? != 0;
            Ok(gc_stats(interp, all_interpreters))
        }
        _ => Err(malformed()),
    }
}

/// `get_stack_trace`: the subinterpreters' records (newest first, each read under its own GIL)
/// and the main interpreter's when `options` asks for every thread or the active one, else
/// the main interpreter's alone (CPython's main-thread default).
fn stacks(interp: &Interpreter, holder: usize, options: StackOptions) -> Result<Vec<u8>, String> {
    let mut out = Writer::new();
    let count = out.placeholder();
    let mut written = 0;
    if options.all_threads || options.only_active_thread {
        for (address, gil) in interpreters::subinterpreters(interp) {
            let wrote = gil.inspect(|sub_holder| {
                let sub = core::ptr::with_exposed_provenance::<Interpreter>(address);
                // SAFETY: `inspect` holds this interpreter's GIL and refuses once its drop
                // retired the GIL, so the interpreter is live; `sub_holder` is what it reported.
                unsafe {
                    remote::write_interpreter(
                        &*sub,
                        sub_holder,
                        options,
                        dis_view::opname_at,
                        &mut out,
                    )
                }
            });
            match wrote {
                Some(Err(message)) => return Err(message.to_owned()),
                Some(Ok(true)) => written += 1,
                Some(Ok(false)) | None => {}
            }
        }
    }
    // SAFETY: the caller holds `interp`'s GIL as an inspector; `holder` is what it reported.
    let wrote = unsafe {
        remote::write_interpreter(interp, holder, options, dis_view::opname_at, &mut out)
    };
    if wrote? {
        written += 1;
    }
    out.patch(count, written);
    Ok(out.finish())
}

/// `get_gc_stats`: every collection-log record of the subinterpreters (newest first, each
/// read under its own GIL) when `all_interpreters`, then the main interpreter's: a count,
/// then per record its generation, interpreter id and [`gc::CollectionRecord`] fields.
fn gc_stats(interp: &Interpreter, all_interpreters: bool) -> Vec<u8> {
    let mut out = Writer::new();
    let count = out.placeholder();
    let mut written = 0;
    if all_interpreters {
        for (address, gil) in interpreters::subinterpreters(interp) {
            written += gil
                .inspect(|_| {
                    let sub = core::ptr::with_exposed_provenance::<Interpreter>(address);
                    // SAFETY: `inspect` holds this interpreter's GIL and refuses once its
                    // drop retired the GIL, so the interpreter is live.
                    write_gc_log(unsafe { &*sub }, &mut out)
                })
                .unwrap_or(0);
        }
    }
    written += write_gc_log(interp, &mut out);
    out.patch(count, written);
    out.finish()
}

/// Writes `interp`'s collection log; returns how many records it wrote.
fn write_gc_log(interp: &Interpreter, out: &mut Writer) -> u32 {
    let log = interp.shared().heap().collection_log();
    let id = interpreters::id_of_interpreter(interp);
    let mut written = 0;
    for generation in 0..3_u8 {
        for record in log.records(usize::from(generation)) {
            out.u8(generation);
            out.i64(id);
            out.i64(record.ts_start);
            out.i64(record.ts_stop);
            out.u64(record.collections);
            out.u64(record.collected);
            out.u64(record.uncollectable);
            out.u64(record.candidates);
            out.u64(record.heap_size);
            out.u64(record.duration.to_bits());
            written += 1;
        }
    }
    written
}

/// CPython's error when the target has no interpreter to inspect.
fn no_interpreter() -> String {
    "Can't find a running interpreter in the remote process".to_owned()
}

/// A successful reply with `body`.
fn ok(body: &[u8]) -> Vec<u8> {
    let mut reply = Vec::with_capacity(1 + body.len());
    reply.push(OK);
    reply.extend_from_slice(body);
    reply
}

/// A failed reply carrying `message`.
fn failed(message: &str) -> Vec<u8> {
    let mut reply = Vec::with_capacity(1 + message.len());
    reply.push(FAILED);
    reply.extend_from_slice(message.as_bytes());
    reply
}

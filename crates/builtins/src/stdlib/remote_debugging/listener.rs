//! The target's listener (ADR 0122): a thread without a Python thread state that accepts
//! connections on the process's socket and answers each one on a thread of its own, reading
//! the interpreter only while it holds the GIL as an inspector.

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering};
use std::env;
use std::io;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;

use vm::gil::Gil;
use vm::remote::{self, Reader, StackOptions, Writer};
use vm::{VmThread, interpreters};

use super::channel::{self, ASYNC_STACK, AWAITED, EXEC, FAILED, OK, PAUSE, RESUME, STACK};
use super::tasks;
use crate::stdlib::x2_introspect::dis_view;

/// The main interpreter the listener inspects.
static VM: AtomicPtr<VmThread> = AtomicPtr::new(core::ptr::null_mut());
/// Its GIL (an `Arc` reference leaked for the listener: the interpreter may drop its own
/// while a connection thread still waits).
static GIL: AtomicPtr<Gil> = AtomicPtr::new(core::ptr::null_mut());
/// Whether `sys.is_remote_debug_enabled()`: scripts are accepted.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// The listening socket, -1 when none.
static LISTENER: AtomicI32 = AtomicI32::new(-1);
/// The pid that bound [`LISTENER`]'s socket (0 when none): only it removes the socket.
static BOUND_PID: AtomicU32 = AtomicU32::new(0);

/// The native stack of the connection threads: they walk iteratively and keep their buffers
/// on the Rust heap.
const STACK_BYTES: usize = 256 << 10;

/// The native stack of the listener thread, which only accepts connections.
const LISTENER_STACK_BYTES: usize = 64 << 10;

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

/// Starts the listener of `vm`, a main interpreter a command line configured; nothing for
/// other interpreters.
pub fn start(vm: &mut VmThread) {
    if interpreters::startup_of(vm).is_none() || !interpreters::is_main(vm) {
        return;
    }
    ENABLED.store(configured(vm), Ordering::Release);
    // An earlier start's reference (the parent's GIL in a forked child) stays leaked: the
    // child leaks that GIL too, since another thread may have held its mutex.
    let gil = Arc::into_raw(Arc::clone(vm.gil())).cast_mut();
    GIL.store(gil, Ordering::Release);
    VM.store(core::ptr::from_mut(vm), Ordering::Release);
    spawn_listener();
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
fn spawn_listener() {
    // SAFETY: `attributes` is initialised before use and destroyed after; the thread runs
    // `listen`, which touches only this module's statics and its own socket.
    unsafe {
        let mut attributes: libc::pthread_attr_t = core::mem::zeroed();
        if libc::pthread_attr_init(&raw mut attributes) != 0 {
            return;
        }
        libc::pthread_attr_setstacksize(&raw mut attributes, LISTENER_STACK_BYTES);
        libc::pthread_attr_setdetachstate(&raw mut attributes, libc::PTHREAD_CREATE_DETACHED);
        let mut thread: libc::pthread_t = core::mem::zeroed();
        libc::pthread_create(
            &raw mut thread,
            &raw const attributes,
            listener_main,
            core::ptr::null_mut(),
        );
        libc::pthread_attr_destroy(&raw mut attributes);
    }
}

/// The forked child's listener: the parent's socket is closed and a new one bound under the
/// child's pid.
pub fn after_fork_child(vm: &mut VmThread) {
    let fd = LISTENER.swap(-1, Ordering::AcqRel);
    if fd >= 0 {
        // SAFETY: the inherited descriptor is the parent's listening socket, owned here.
        unsafe { libc::close(fd) };
    }
    if !VM.load(Ordering::Acquire).is_null() {
        start(vm);
    }
}

/// Forgets this process's socket at interpreter exit (after `Gil::set_finalizing`, so no
/// connection thread reads the interpreter any more).
pub fn stop() {
    VM.store(core::ptr::null_mut(), Ordering::Release);
    // SAFETY: `getpid` has no preconditions.
    let pid = unsafe { libc::getpid() }.unsigned_abs();
    if BOUND_PID.load(Ordering::Acquire) == pid {
        channel::remove(pid);
    }
}

/// The listener thread: binds the socket and serves every connection on a thread of its own.
fn listen() {
    let uid = channel::own_uid();
    // SAFETY: `getpid` has no preconditions.
    let pid = unsafe { libc::getpid() }.unsigned_abs();
    let Ok(listener) = channel::listen(pid) else {
        return;
    };
    BOUND_PID.store(pid, Ordering::Release);
    LISTENER.store(listener.as_raw_fd(), Ordering::Release);
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let _spawned = thread::Builder::new()
            .stack_size(STACK_BYTES)
            .spawn(move || serve(stream, uid, pid));
    }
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

/// `pause_threads`: holds the GIL and answers requests with it held until `RESUME` or the
/// end of the connection.
fn pause(stream: &mut UnixStream) -> io::Result<()> {
    let paused = inspect(|vm, holder| -> io::Result<()> {
        channel::send(stream, &ok(&[1]))?;
        loop {
            let request = channel::receive(stream)?;
            let reply = match request.first().copied() {
                Some(RESUME) => {
                    channel::send(stream, &ok(&[1]))?;
                    return Ok(());
                }
                Some(PAUSE) => ok(&[0]),
                _ => answer(vm, holder, &request)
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
fn inspect<R>(body: impl FnOnce(&VmThread, usize) -> R) -> Option<R> {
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
        let vm = VM.load(Ordering::Acquire);
        if vm.is_null() {
            return None;
        }
        // SAFETY: the interpreter lives while its GIL is held and it does not finalize
        // (`Gil::inspect` refuses then); every Python thread is parked at a safe point.
        Some(body(unsafe { &*vm }, holder))
    })
    .flatten()
}

/// The answer to an inspection or exec request, or a `RuntimeError` message.
fn answer(vm: &VmThread, holder: usize, request: &[u8]) -> Result<Vec<u8>, String> {
    let mut input = Reader::new(request.get(1..).unwrap_or_default());
    let malformed = || "Malformed remote debugging request".to_owned();
    match request.first().copied() {
        Some(EXEC) => {
            if !enabled() {
                return Err("Remote debugging is not enabled in the remote process".to_owned());
            }
            remote::post_script(input.rest().to_vec(), &vm.rt.th.poll);
            Ok(Vec::new())
        }
        Some(STACK) => {
            let options = StackOptions::decode(&mut input).ok_or_else(malformed)?;
            stacks(vm, holder, options)
        }
        Some(AWAITED) => {
            let opcodes = input.u8().ok_or_else(malformed)? != 0;
            let mut out = Writer::new();
            // SAFETY: as above.
            unsafe { tasks::write_awaited_by(vm, opcodes, &mut out) }.map_err(str::to_owned)?;
            Ok(out.finish())
        }
        Some(ASYNC_STACK) => {
            let opcodes = input.u8().ok_or_else(malformed)? != 0;
            let mut out = Writer::new();
            // SAFETY: as above.
            unsafe { tasks::write_async_stacks(vm, opcodes, &mut out) }.map_err(str::to_owned)?;
            Ok(out.finish())
        }
        _ => Err(malformed()),
    }
}

/// `get_stack_trace`: the subinterpreters' records (newest first, each read under its own GIL)
/// and the main interpreter's when `options` asks for every thread or the active one, else
/// the main interpreter's alone (CPython's main-thread default).
fn stacks(vm: &VmThread, holder: usize, options: StackOptions) -> Result<Vec<u8>, String> {
    let mut out = Writer::new();
    let count = out.placeholder();
    let mut written = 0;
    if options.all_threads || options.only_active_thread {
        for (address, gil) in interpreters::subinterpreters(vm) {
            let wrote = gil.inspect(|sub_holder| {
                let sub = core::ptr::with_exposed_provenance::<VmThread>(address);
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
    // SAFETY: the caller holds `vm`'s GIL as an inspector; `holder` is what it reported.
    let wrote =
        unsafe { remote::write_interpreter(vm, holder, options, dis_view::opname_at, &mut out) };
    if wrote? {
        written += 1;
    }
    out.patch(count, written);
    Ok(out.finish())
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

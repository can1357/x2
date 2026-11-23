//! `internal:worker`: the natives behind `node:worker_threads` (`lib/ts/node/worker_threads.ts`,
//! ADR 0194).
//!
//! A worker is a subinterpreter with its own GIL, created, run and destroyed by a thread the
//! parent starts through Python's `_interpreters` (the TS layer does that); the subinterpreter's
//! script calls `_x2.run_js_worker(id)`, which lands in [`run_worker`].
//!
//! Parent and worker talk through a [`Channel`]: per direction, a queue of interpreter-neutral
//! [`Message`]s (structured-clone bytes written by `internal:serialize`, the stores of the
//! `SharedArrayBuffer`s they share and the storage of the `ArrayBuffer`s they transfer) and a
//! non-blocking pipe whose read end the receiving JS host watches with its reactor (ADR 0185):
//! a sender queues the message, then writes one byte, which wakes the receiver's loop wherever
//! it waits. A referenced watch keeps the receiving loop alive (the parent's until the worker's
//! exit message; the worker's while `parentPort` has `message` listeners).
//!
//! Channels live in a process-wide table by id; each side releases its hold when done, and the
//! last release closes the pipes. Message kinds (the TS layer's constants): 0 a message, 1
//! the worker's options and `workerData` (queued before it starts), 2 online, 3 an error the
//! worker did not handle, 4 exit (with the exit code, queued by the parent's thread once the
//! subinterpreter is destroyed).
//!
//! `terminate` raises the worker's stop request (`VmThread::set_stop_request`): its next poll
//! raises `SystemExit(1)`, also out of a parked loop or an `Atomics.wait`.

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::collections::{HashMap, VecDeque};
use std::os::fd::RawFd;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, intern};

use super::buffers::{self, MovedBuffer, SharedStore};
use super::{JS_ERROR_TYPE, add_natives, arg, int_value, library, rust_text, throw, type_error, vm_of};
use crate::VmThread;
use crate::registry::StateKey;

/// A message the receiver delivers as a `message` event.
const MESSAGE: i64 = 0;
/// An error the worker did not handle (it then stops with exit code 1).
const ERROR: i64 = 3;
/// The worker ended; the message carries its exit code.
const EXIT: i64 = 4;

/// The side that receives what the worker posts.
const PARENT: usize = 0;
/// The side that receives what the parent posts.
const WORKER: usize = 1;

static WORKER_MODULE: StateKey = StateKey::new("js.internal_worker");
/// The channel id of the worker this interpreter runs (unbound in a main interpreter).
static WORKER_CHANNEL: StateKey = StateKey::new("js.worker_channel");

/// A message between interpreters: nothing in it refers to a heap.
struct Message {
    kind: i64,
    bytes: Vec<u8>,
    shared: Vec<Arc<SharedStore>>,
    moved: Vec<MovedBuffer>,
    code: i32,
}

/// One direction of a channel.
struct Side {
    queue: Mutex<VecDeque<Message>>,
    /// The pipe: the receiver watches `read`, senders write a byte to `write`.
    read: RawFd,
    write: RawFd,
    /// The receiver let go: messages to it are dropped.
    closed: AtomicBool,
}

impl Side {
    fn new() -> std::io::Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: `fds` holds two descriptors for `pipe` to fill.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for fd in fds {
            // SAFETY: fresh descriptors this side owns.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        Ok(Self { queue: Mutex::new(VecDeque::new()), read: fds[0], write: fds[1], closed: AtomicBool::new(false) })
    }

    fn queue(&self) -> MutexGuard<'_, VecDeque<Message>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `message` and wakes the receiver; false (dropping it) once the receiver closed.
    fn push(&self, message: Message) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        self.queue().push_back(message);
        self.wake();
        true
    }

    /// Makes the read end readable (a full pipe is readable already).
    fn wake(&self) {
        let byte = 1u8;
        // SAFETY: writes one byte from a live local to the pipe this side owns.
        unsafe { libc::write(self.write, (&raw const byte).cast(), 1) };
    }

    /// Empties the pipe, then takes every queued message.
    fn take(&self) -> VecDeque<Message> {
        let mut sink = [0u8; 64];
        // SAFETY: reads into a live local buffer from the pipe this side owns.
        while unsafe { libc::read(self.read, sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
        core::mem::take(&mut *self.queue())
    }
}

impl Drop for Side {
    fn drop(&mut self) {
        // SAFETY: the descriptors belong to this side and are closed once.
        unsafe {
            libc::close(self.read);
            libc::close(self.write);
        }
    }
}

/// A parent and its worker.
struct Channel {
    sides: [Side; 2],
    /// The worker's file (absolute) and `argv` option.
    path: String,
    argv: Vec<String>,
    thread_id: i64,
    /// The worker's exit code, set by [`run_worker`] (1 until then: it never ran).
    exit_code: AtomicI32,
    /// `terminate` was called.
    stop: Arc<AtomicBool>,
    /// The poll word of the thread running the worker (null when none runs it).
    poll: Mutex<usize>,
    /// Sides still held: the channel leaves the table when both released it.
    holders: AtomicU32,
}

impl Channel {
    /// Raises the stop request on the running worker thread, if any.
    fn interrupt(&self) {
        let poll = self.poll.lock().unwrap_or_else(PoisonError::into_inner);
        if *poll != 0 {
            // SAFETY: [`run_worker`] publishes the address of its thread's poll word only
            // while that thread runs the worker and clears it under this lock before it ends.
            let word = unsafe { &*core::ptr::with_exposed_provenance::<AtomicU32>(*poll) };
            word.fetch_or(Thread::POLL_ASYNC_EXC, Ordering::Relaxed);
        }
    }
}

static CHANNELS: LazyLock<Mutex<HashMap<u64, Arc<Channel>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_CHANNEL: AtomicU64 = AtomicU64::new(1);
/// `threadId`s: 0 is every main thread.
static NEXT_THREAD_ID: AtomicU64 = AtomicU64::new(1);

fn channels() -> MutexGuard<'static, HashMap<u64, Arc<Channel>>> {
    CHANNELS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lookup(id: u64) -> Option<Arc<Channel>> {
    channels().get(&id).cloned()
}

// ---------------------------------------------------------------------------------------
// Arguments.
// ---------------------------------------------------------------------------------------

fn id_arg(rt: &mut Rt, value: Value) -> PyResult<u64> {
    let id = if value.is_int() { u64::try_from(value.as_int()).ok() } else { None };
    id.ok_or_else(|| type_error(rt, "internal:worker: bad channel id"))
}

fn channel_arg(rt: &mut Rt, value: Value) -> PyResult<Arc<Channel>> {
    let id = id_arg(rt, value)?;
    lookup(id).ok_or_else(|| type_error(rt, "internal:worker: unknown channel"))
}

fn side_arg(rt: &mut Rt, value: Value) -> PyResult<usize> {
    match value.is_int().then(|| value.as_int()) {
        Some(0) => Ok(PARENT),
        Some(1) => Ok(WORKER),
        _ => Err(type_error(rt, "internal:worker: bad side")),
    }
}

fn list_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<Gc<List>> {
    Gc::<List>::downcast(value).ok_or_else(|| type_error(rt, format_args!("internal:worker: {what} must be an array")))
}

fn string_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<String> {
    Gc::<Str>::exact(value)
        .map(rust_text)
        .ok_or_else(|| type_error(rt, format_args!("internal:worker: {what} must be a string")))
}

/// Builds a message: its bytes (a `Uint8Array`), the stores of `shared` (`SharedArrayBuffer`s)
/// and the storage of `transfer` (`ArrayBuffer`s, detached here).
fn message(rt: &mut Rt, kind: i64, bytes: Value, shared: Value, transfer: Value) -> PyResult<Message> {
    let bytes = if bytes.is_none() || bytes.is_undefined() {
        Vec::new()
    } else {
        buffers::with_source(rt, bytes, |_, data| Ok(data.to_vec()))?
    };
    let mut stores = Vec::new();
    if !shared.is_undefined() && !shared.is_none() {
        let items = list_arg(rt, shared, "shared")?;
        for index in 0..list::len(items) {
            let item = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
            let Some(store) = buffers::shared_store(&item) else {
                return Err(type_error(rt, "internal:worker: shared holds a non-SharedArrayBuffer"));
            };
            stores.push(store);
        }
    }
    let mut moved = Vec::new();
    if !transfer.is_undefined() && !transfer.is_none() {
        let items = list_arg(rt, transfer, "transfer")?;
        for index in 0..list::len(items) {
            let item = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
            moved.push(buffers::move_array_buffer(rt, item)?);
        }
    }
    Ok(Message { kind, bytes, shared: stores, moved, code: 0 })
}

// ---------------------------------------------------------------------------------------
// Natives.
// ---------------------------------------------------------------------------------------

/// `open(path, argv)`: a channel for a new worker running the file `path` (absolute) with
/// `process.argv` `[execPath, path, ...argv]`; `[id, threadId]`.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let items = list_arg(rt, arg(args, 1), "argv")?;
    let mut argv = Vec::with_capacity(list::len(items));
    for index in 0..list::len(items) {
        argv.push(string_arg(rt, list::item_at(items, index).unwrap_or(Value::UNDEFINED), "argv item")?);
    }
    let sides = match (Side::new(), Side::new()) {
        (Ok(parent), Ok(worker)) => [parent, worker],
        (Err(error), _) | (_, Err(error)) => {
            return Err(throw(rt, &JS_ERROR_TYPE, Exc::OSError, format_args!("pipe: {error}")));
        }
    };
    let thread_id = NEXT_THREAD_ID.fetch_add(1, Ordering::Relaxed) as i64;
    let channel = Channel {
        sides,
        path,
        argv,
        thread_id,
        exit_code: AtomicI32::new(1),
        stop: Arc::new(AtomicBool::new(false)),
        poll: Mutex::new(0),
        holders: AtomicU32::new(2),
    };
    let id = NEXT_CHANNEL.fetch_add(1, Ordering::Relaxed);
    channels().insert(id, Arc::new(channel));
    list::from_slice(rt, &[int_value(id as i64), int_value(thread_id)])
}

/// `context()`: `[id, threadId]` of the worker this interpreter runs, `null` in a main
/// interpreter.
fn context(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = vm.state(&WORKER_CHANNEL);
    if !id.is_int() {
        return Ok(Value::NONE);
    }
    let Some(channel) = lookup(id.as_int() as u64) else {
        return Ok(Value::NONE);
    };
    list::from_slice(&mut vm.rt, &[id, int_value(channel.thread_id)])
}

/// `fd(id, side)`: the descriptor the receiving side watches.
fn fd(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let channel = channel_arg(rt, arg(args, 0))?;
    let side = side_arg(rt, arg(args, 1))?;
    Ok(int_value(i64::from(channel.sides[side].read)))
}

/// `post(id, side, kind, bytes, shared, transfer)`: queues a message for `side`; false when
/// that side is closed (the message is dropped, its transfers still detached).
fn post(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let channel = channel_arg(rt, arg(args, 0))?;
    let side = side_arg(rt, arg(args, 1))?;
    let kind = arg(args, 2);
    let kind = if kind.is_int() { kind.as_int() } else { MESSAGE };
    let message = message(rt, kind, arg(args, 3), arg(args, 4), arg(args, 5))?;
    Ok(Value::from_bool(channel.sides[side].push(message)))
}

/// `receive(id, side)`: every message queued for `side`, oldest first, each
/// `[kind, bytes, shared, transfer, code]` (`bytes` a `Uint8Array`, `shared` new
/// `SharedArrayBuffer`s over the sent stores, `transfer` the transferred `ArrayBuffer`s).
fn receive(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let channel = channel_arg(rt, arg(args, 0))?;
    let side = side_arg(rt, arg(args, 1))?;
    let messages = channel.sides[side].take();
    let out = list::with_capacity(rt, messages.len())?;
    for message in messages {
        let entry = list::with_capacity(rt, 5)?;
        let entry_value = entry.value(rt);
        list::append(rt, out, entry_value)?;
        list::append(rt, entry, int_value(message.kind))?;
        let bytes = buffers::uint8_from_vec(rt, message.bytes)?;
        list::append(rt, entry, bytes)?;
        let shared = list::with_capacity(rt, message.shared.len())?;
        let shared_value = shared.value(rt);
        list::append(rt, entry, shared_value)?;
        for store in message.shared {
            let buffer = buffers::shared_buffer_from_store(rt, store)?;
            list::append(rt, shared, buffer)?;
        }
        let moved = list::with_capacity(rt, message.moved.len())?;
        let moved_value = moved.value(rt);
        list::append(rt, entry, moved_value)?;
        for storage in message.moved {
            let buffer = buffers::array_buffer_from_moved(rt, storage)?;
            list::append(rt, moved, buffer)?;
        }
        list::append(rt, entry, int_value(i64::from(message.code)))?;
    }
    Ok(out.value(rt))
}

/// `terminate(id)`: stops the worker at its next poll (exit code 1).
fn terminate(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let channel = channel_arg(rt, arg(args, 0))?;
    channel.stop.store(true, Ordering::Release);
    channel.interrupt();
    channel.sides[WORKER].wake();
    Ok(Value::UNDEFINED)
}

/// `finish(id, errorBytes)`: run by the parent's worker thread once the subinterpreter is
/// gone: queues for the parent an `ERROR` message with `errorBytes` (the worker could not
/// start or run; `null` when it did), then the `EXIT` message with the worker's exit code.
fn finish(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let channel = channel_arg(rt, arg(args, 0))?;
    let error = arg(args, 1);
    let parent = &channel.sides[PARENT];
    if !error.is_none() && !error.is_undefined() {
        let failure = message(rt, ERROR, error, Value::UNDEFINED, Value::UNDEFINED)?;
        parent.push(failure);
        channel.exit_code.store(1, Ordering::Release);
    }
    let code = channel.exit_code.load(Ordering::Acquire);
    parent.push(Message { kind: EXIT, bytes: Vec::new(), shared: Vec::new(), moved: Vec::new(), code });
    Ok(Value::UNDEFINED)
}

/// `release(id, side)`: `side` is done with the channel: later messages to it are dropped,
/// and the last side to release it closes the channel.
fn release(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, arg(args, 0))?;
    let side = side_arg(rt, arg(args, 1))?;
    release_side(id, side);
    Ok(Value::UNDEFINED)
}

fn release_side(id: u64, side: usize) {
    let mut table = channels();
    let Some(channel) = table.get(&id) else { return };
    if channel.sides[side].closed.swap(true, Ordering::AcqRel) {
        return;
    }
    if channel.holders.fetch_sub(1, Ordering::AcqRel) == 1 {
        table.remove(&id);
    }
}

const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static FUNCTIONS: &[MethodDef] = &[
    function("open", open),
    function("context", context),
    function("fd", fd),
    function("post", post),
    function("receive", receive),
    function("terminate", terminate),
    function("finish", finish),
    function("release", release),
];

/// The `internal:worker` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&WORKER_MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let module = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(module).expect("fresh dict");
    add_natives(&mut vm.rt, storage, FUNCTIONS)?;
    vm.set_state(&WORKER_MODULE, module);
    Ok(module)
}

// ---------------------------------------------------------------------------------------
// The worker's side.
// ---------------------------------------------------------------------------------------

/// Sets `sys.argv` to `[path, ...argv]` (`process.argv` follows it).
fn set_argv(vm: &mut VmThread, path: &str, argv: &[String]) -> PyResult<()> {
    let items = list::with_capacity(&mut vm.rt, argv.len() + 1)?;
    for text in core::iter::once(path).chain(argv.iter().map(String::as_str)) {
        let item = objects::string::from_str(&mut vm.rt, text)?;
        list::append(&mut vm.rt, items, item)?;
    }
    let sys = vm.sys_module();
    let key = intern::intern_static(&mut vm.rt, "argv")?;
    let value = items.value(&vm.rt);
    attribute::setattr(&mut vm.rt, sys, key, value)
}

/// Runs the worker of channel `id` in this interpreter (`_x2.run_js_worker`): its file as the
/// main program, as `x2 FILE` runs it, after `node:worker_threads` set up the worker's side.
/// Records the exit code for the parent: 0, a `process.exit` code, 1 for an error it did not
/// handle (reported to the parent by the fatal hook) or a `terminate`. Releases the worker's
/// side of the channel.
///
/// # Errors
/// `RuntimeError` for an unknown channel; everything else ends up in the exit code.
pub fn run_worker(vm: &mut VmThread, id: u64) -> PyResult<()> {
    let Some(channel) = lookup(id) else {
        return Err(vm.rt.raise(Exc::RuntimeError, format_args!("no worker channel {id}")));
    };
    vm.set_state(&WORKER_CHANNEL, int_value(id as i64));
    vm.set_stop_request(Some(Arc::clone(&channel.stop)));
    *channel.poll.lock().unwrap_or_else(PoisonError::into_inner) =
        core::ptr::from_ref(vm.rt.th.poll_word()).expose_provenance();
    if channel.stop.load(Ordering::Acquire) {
        vm.rt.th.request_poll(Thread::POLL_ASYNC_EXC);
    }
    let path = channel.path.clone();
    let outcome = (|| -> PyResult<()> {
        set_argv(vm, &path, &channel.argv)?;
        super::ensure_installed(vm)?;
        library::load(vm, "node:worker_threads")?;
        let raw = std::fs::read(&path).map_err(|error| {
            throw(&mut vm.rt, &JS_ERROR_TYPE, Exc::OSError, format_args!("Cannot find module '{path}': {error}"))
        })?;
        crate::program::run_ts_main(vm, &path, raw)
    })();
    let code = match outcome {
        Ok(()) => 0,
        Err(_) => {
            let exception = vm.rt.take_exception();
            match crate::program::system_exit_status(vm, exception) {
                Some(status) => i32::from(status),
                None => {
                    if super::host::report_fatal(vm, exception).is_err() {
                        vm.rt.clear_exception();
                    }
                    1
                }
            }
        }
    };
    *channel.poll.lock().unwrap_or_else(PoisonError::into_inner) = 0;
    vm.set_stop_request(None);
    vm.rt.th.clear_poll(Thread::POLL_ASYNC_EXC);
    channel.exit_code.store(code, Ordering::Release);
    release_side(id, WORKER);
    Ok(())
}

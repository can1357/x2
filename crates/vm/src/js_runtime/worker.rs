//! `internal:worker`: the natives behind `node:worker_threads` (`lib/ts/node/worker_threads.ts`,
//! ADR 0194).
//!
//! A worker is a subinterpreter with its own GIL, created, run and destroyed by a thread the
//! parent starts through Python's `_interpreters` (the TS layer does that); the subinterpreter's
//! script calls `_x2.run_js_worker(id)`, which lands in [`run_worker`].
//!
//! Parent and worker talk through a [`Channel`]: per direction, a queue of interpreter-neutral
//! [`Message`]s (direct snapshots of ordinary data, or `internal:serialize` bytes with the
//! stores of shared buffers, moved buffer storage, port endpoints and owned file descriptors)
//! and a thread-safe wake-up (an async watch of the receiving JS host, ADR 0185): a sender
//! queues the message, then raises the watch, which wakes the receiver's loop wherever it
//! waits. A referenced watch keeps the receiving loop alive (the parent's until the worker's
//! exit message; the worker's while `parentPort` has `message` listeners).
//!
//! A worker's control record lives in a process-wide table until its thread finishes.
//! MessagePorts instead own endpoints directly. Transfer takes the endpoint out of its old
//! interpreter's opaque handle and carries it in the message, including its undelivered queue.
//! Nothing in the wire bytes can identify or acquire an endpoint. Message kinds: 0 a message, 1
//! the worker's options and `workerData` (queued before it starts), 2 online, 3 an error the
//! worker did not handle, 4 exit (with the exit code, queued by the parent's thread once the
//! subinterpreter is destroyed), 5 the entangled port closed.
//!
//! `terminate` raises the worker's stop request (`VmThread::set_stop_request`): its next poll
//! raises `SystemExit(1)`, also out of a parked loop or an `Atomics.wait`.

mod data;

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, intern, typeops};

use super::buffers::{self, MovedBuffer, SharedStore};
use super::fs_native::{Descriptor, handle::Owner as FileOwner};
use super::structured_clone::{data_clone_error, file_owner, restore_file};
use super::event_loop::Waker;
use super::{JS_ERROR_TYPE, add_natives, arg, host, int_value, library, reactor, rust_text, throw, type_error, type_rt, vm_of};
use crate::VmThread;
use crate::registry::{StateKey, TypeKey};
use crate::threads::{StopKind, StopSignal};

/// A message the receiver delivers as a `message` event.
const MESSAGE: i64 = 0;
/// An error the worker did not handle (it then stops with exit code 1).
const ERROR: i64 = 3;
/// The worker ended; the message carries its exit code.
const EXIT: i64 = 4;

/// The entangled endpoint closed. Delivered after all the messages it sent.
const CLOSE: i64 = 5;

static PORT_TYPE: TypeKey = TypeKey::new("js.WorkerPortHandle");

static WORKER_MODULE: StateKey = StateKey::new("js.internal_worker");
/// The channel id of the worker this interpreter runs (unbound in a main interpreter).
static WORKER_CHANNEL: StateKey = StateKey::new("js.worker_channel");

/// A message between interpreters: nothing in it refers to a heap.
enum Message {
    Packed(i64, Packed),
    Data(data::Data),
    Control(i64, i32),
}

#[derive(Default)]
struct Packed {
    bytes: Vec<u8>,
    shared: Vec<Arc<SharedStore>>,
    moved: Vec<MovedBuffer>,
    ports: Vec<Port>,
    files: Vec<Arc<Descriptor>>,
}

#[derive(Default)]
struct Inbox {
    messages: VecDeque<Message>,
    signaled: bool,
    closed: bool,
    /// The receiving host's async watch, once its reactor watches this side. A message queued
    /// before then latches [`Inbox::signaled`], raised when the watch is installed.
    wake: Option<Arc<reactor::Signal>>,
}

/// One direction of a channel.
struct Side {
    inbox: Mutex<Inbox>,
}

impl Side {
    fn new() -> Self {
        Self { inbox: Mutex::default() }
    }

    fn inbox(&self) -> MutexGuard<'_, Inbox> {
        self.inbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `message` and wakes the receiver; false (dropping it) once the receiver closed.
    fn push(&self, message: Message) -> bool {
        let mut inbox = self.inbox();
        if inbox.closed {
            return false;
        }
        inbox.messages.push_back(message);
        Self::signal(&mut inbox);
        true
    }

    /// Latches readiness and raises the receiver's watch, if it has one.
    fn signal(inbox: &mut Inbox) {
        if !inbox.signaled && !inbox.messages.is_empty() {
            inbox.signaled = true;
            if let Some(wake) = &inbox.wake {
                wake.raise();
            }
        }
    }

    /// Installs the receiver's watch, raising a latch left by a message queued before it existed.
    fn set_wake(&self, wake: Arc<reactor::Signal>) {
        let mut inbox = self.inbox();
        if !inbox.signaled && !inbox.messages.is_empty() {
            inbox.signaled = true;
        }
        let pending = inbox.signaled;
        inbox.wake = Some(Arc::clone(&wake));
        if pending {
            wake.raise();
        }
    }

    /// Re-arms a paused, nonempty inbox after its watch was (re-)installed.
    fn rearm(&self) {
        Self::signal(&mut self.inbox());
    }

    /// Pop only the next message. A paused watch acknowledges readiness without removing a
    /// user message; starting it again re-arms the watch. A close at the head is always ready.
    fn pop(&self, receive_messages: bool) -> Option<Message> {
        let mut inbox = self.inbox();
        let ready = receive_messages || matches!(inbox.messages.front(), Some(Message::Control(CLOSE, _)));
        let result = if ready { inbox.messages.pop_front() } else { None };
        if inbox.signaled && (!ready || inbox.messages.is_empty()) {
            inbox.signaled = false;
        } else if ready && !inbox.messages.is_empty() {
            // Messages remain: an async wake is coalesced, not level-triggered like the poll
            // watch on a pipe was, so raise again to keep the callback running next turn.
            inbox.signaled = true;
            if let Some(wake) = &inbox.wake {
                wake.raise();
            }
        }
        result
    }
}

/// Exactly one owner, whether in a guest handle or in a message on its way to another
/// interpreter. Sending to a closed peer never prolongs that peer's lifetime.
struct Port {
    incoming: Arc<Side>,
    outgoing: Weak<Side>,
}

impl Port {
    fn pair() -> [Self; 2] {
        let a = Arc::new(Side::new());
        let b = Arc::new(Side::new());
        let to_a = Arc::downgrade(&a);
        [Self { incoming: a, outgoing: Arc::downgrade(&b) }, Self { incoming: b, outgoing: to_a }]
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        let messages = {
            let mut inbox = self.incoming.inbox();
            inbox.closed = true;
            core::mem::take(&mut inbox.messages)
        };
        // Releasing a nested port can notify some other queue. Never drop one under a lock.
        drop(messages);
        if let Some(peer) = self.outgoing.upgrade() {
            peer.push(Message::Control(CLOSE, 0));
        }
    }
}

struct Handle {
    port: RefCell<Option<Port>>,
    watch: Cell<Option<u64>>,
}

// SAFETY: no GC references; dropping an endpoint touches only native queues/descriptors.
unsafe impl NativeObject for Handle {}

impl Handle {
    fn new_value(rt: &mut Rt, port: Option<Port>) -> PyResult<Value> {
        let ty = type_rt(rt, &PORT_TYPE).expect("internal:worker initialized");
        native::alloc(rt, ty, Self { port: RefCell::new(port), watch: Cell::new(None) })
    }

    fn unwatch(&self, rt: &mut Rt) -> PyResult<()> {
        if let Some(token) = self.watch.get() {
            reactor::unwatch(vm_of(rt), token)?;
            self.watch.set(None);
        }
        Ok(())
    }
}

/// A parent and its worker.
struct Channel {
    /// Control reports (online, error, exit) do not need a live worker-side JS wrapper.
    parent: Arc<Side>,
    /// The worker claims its public parentPort exactly once.
    worker: Mutex<Option<Port>>,
    /// The worker's file (absolute) and `argv` option.
    path: String,
    argv: Vec<String>,
    thread_id: i64,
    /// The worker's exit code, set by [`run_worker`] (1 until then: it never ran).
    exit_code: AtomicI32,
    /// `terminate` was called.
    stop: Arc<StopSignal>,
    /// The poll word of the thread running the worker (null when none runs it), and the
    /// waker of its libuv loop once its host has one.
    poll: Mutex<(usize, Option<Arc<Waker>>)>,
}

impl Channel {
    /// Raises the stop request on the running worker thread, if any.
    fn interrupt(&self) {
        let poll = self.poll.lock().unwrap_or_else(PoisonError::into_inner);
        if poll.0 != 0 {
            // SAFETY: [`run_worker`] publishes the address of its thread's poll word only
            // while that thread runs the worker and clears it under this lock before it ends.
            let word = unsafe { &*core::ptr::with_exposed_provenance::<AtomicU32>(poll.0) };
            word.fetch_or(Thread::POLL_ASYNC_EXC, Ordering::Relaxed);
            if let Some(waker) = &poll.1 {
                waker.wake();
            }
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

fn handle<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a Handle> {
    native::get::<Handle>(value).ok_or_else(|| type_error(rt, "internal:worker: expected a port handle"))
}

fn list_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<Gc<List>> {
    Gc::<List>::downcast(value).ok_or_else(|| type_error(rt, format_args!("internal:worker: {what} must be an array")))
}

fn string_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<String> {
    Gc::<Str>::exact(value)
        .map(rust_text)
        .ok_or_else(|| type_error(rt, format_args!("internal:worker: {what} must be a string")))
}

fn slot(list: Gc<List>, index: usize) -> Value {
    list::item_at(list, index).expect("in-bounds transfer array index")
}

/// Identity, not JS equality; an internal caller cannot smuggle duplicate opaque handles.
fn check_distinct(rt: &mut Rt, items: Gc<List>) -> PyResult<()> {
    let len = list::len(items);
    if len > 1 {
        let mut seen = HashSet::with_capacity(len);
        if (0..len).any(|i| !seen.insert(slot(items, i).to_bits())) {
            return Err(data_clone_error(rt, "Transfer list contains a duplicate."));
        }
    }
    Ok(())
}

/// After serialization (including arbitrary getters), validate every handle before taking
/// any. The batch is VM-private; no guest code runs between validation and commit.
fn validate_ports(rt: &mut Rt, ports: Gc<List>, source: Value) -> PyResult<()> {
    check_distinct(rt, ports)?;
    for i in 0..list::len(ports) {
        let value = slot(ports, i);
        if value == source {
            return Err(data_clone_error(rt, "Transfer list contains the source port."));
        }
        if handle(rt, &value)?.port.borrow().is_none() {
            return Err(data_clone_error(rt, "MessagePort is already detached."));
        }
    }
    Ok(())
}

fn unwatch_ports(rt: &mut Rt, ports: Gc<List>) -> PyResult<()> {
    for i in 0..list::len(ports) {
        handle(rt, &slot(ports, i))?.unwatch(rt)?;
    }
    Ok(())
}

fn take_port(list: Gc<List>, index: usize) -> Port {
    native::get::<Handle>(&slot(list, index)).expect("validated handle").port.take().expect("validated port")
}

/// Build a message from the serialized bytes and the out-of-band buffers and ports.
fn packed(rt: &mut Rt, args: &[Value], source: Value) -> PyResult<Packed> {
    let mut msg = Packed::default();
    let bytes = arg(args, 0);
    if !bytes.is_none() && !bytes.is_undefined() {
        msg.bytes = buffers::with_source(rt, bytes, |_, data| Ok(data.to_vec()))?;
    }
    if args.len() <= 1 {
        return Ok(msg);
    }
    let shared = list_arg(rt, arg(args, 1), "shared")?;
    msg.shared.reserve_exact(list::len(shared));
    for i in 0..list::len(shared) {
        let Some(store) = buffers::shared_store(&slot(shared, i)) else {
            return Err(type_error(rt, "internal:worker: shared holds a non-SharedArrayBuffer"));
        };
        msg.shared.push(store);
    }
    let transfer = list_arg(rt, arg(args, 2), "transfer")?;
    let ports = list_arg(rt, arg(args, 3), "ports")?;
    let files = arg(args, 4);
    let files = if files.is_undefined() { None } else { Some(list_arg(rt, files, "files")?) };
    let nfiles = files.map_or(0, list::len);
    objects::runtime::try_rooted(rt, nfiles, |rt, owners| {
        if let Some(files) = files {
            let mut seen = HashSet::new();
            for i in 0..nfiles {
                let file = list::item_at(files, i).ok_or_else(|| data_clone_error(rt, "Invalid FileHandle transfer list."))?;
                let owner = file_owner(rt, file, true)?;
                if nfiles > 1 && !seen.insert(owner.to_bits()) {
                    return Err(data_clone_error(rt, "Transfer list contains a duplicate FileHandle."));
                }
                if native::get::<FileOwner>(&owner).is_none() {
                    return Err(data_clone_error(rt, "FileHandle is not transferable while in use."));
                }
                owners.set(i, owner);
            }
        }
        validate_ports(rt, ports, source)?;
        check_distinct(rt, transfer)?;
        for i in 0..list::len(transfer) {
            let value = slot(transfer, i);
            if let Some(reason) = buffers::transfer_refusal(rt, &value) {
                return Err(data_clone_error(rt, reason));
            }
        }
        // All getters have run. Validate the entire batch before the first detached owner.
        for i in 0..nfiles {
            if !native::get::<FileOwner>(&owners[i]).expect("validated FileHandle").movable() {
                return Err(data_clone_error(rt, "FileHandle is busy, closed or detached."));
            }
        }
        msg.moved.reserve_exact(list::len(transfer));
        msg.ports.reserve_exact(list::len(ports));
        msg.files.reserve_exact(nfiles);
        unwatch_ports(rt, ports)?;
        for i in 0..list::len(transfer) {
            msg.moved.push(buffers::move_array_buffer(rt, slot(transfer, i))?);
        }
        msg.ports.extend((0..list::len(ports)).map(|i| take_port(ports, i)));
        for i in 0..nfiles {
            msg.files.push(native::get::<FileOwner>(&owners[i]).expect("validated FileHandle").take().expect("live descriptor"));
        }
        Ok(msg)
    })
}

// ---------------------------------------------------------------------------------------
// Natives.
// ---------------------------------------------------------------------------------------

/// `open(path, argv, ...packedInit)`: create a worker channel and enqueue INIT atomically;
/// return `[id, threadId, parentHandle]`.
fn open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let items = list_arg(rt, arg(args, 1), "argv")?;
    let mut argv = Vec::with_capacity(list::len(items));
    for index in 0..list::len(items) {
        argv.push(string_arg(rt, slot(items, index), "argv item")?);
    }
    let [parent, worker] = Port::pair();
    let channel = Arc::new(Channel {
        parent: Arc::clone(&parent.incoming),
        path,
        argv,
        thread_id: NEXT_THREAD_ID.fetch_add(1, Ordering::Relaxed) as i64,
        exit_code: AtomicI32::new(1),
        stop: Arc::new(StopSignal::new(StopKind::SystemExit)),
        poll: Mutex::new((0, None)),
        worker: Mutex::new(None),
    });
    let id = NEXT_CHANNEL.fetch_add(1, Ordering::Relaxed);
    abi::rooted(rt, 1, |rt, roots| {
        let handle = Handle::new_value(rt, Some(parent))?;
        let out = list::from_slice(rt, &[int_value(id as i64), int_value(channel.thread_id), handle])?;
        roots.set(0, out);
        let init = packed(rt, args.get(2..).unwrap_or_default(), Value::UNDEFINED)?;
        worker.incoming.push(Message::Packed(1, init));
        *channel.worker.lock().unwrap_or_else(PoisonError::into_inner) = Some(worker);
        channels().insert(id, channel);
        Ok(roots[0])
    })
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

/// Claim this worker's endpoint; the process-wide table has no general endpoint lookup.
fn worker_port(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let id = vm_of(rt).state(&WORKER_CHANNEL);
    let channel = channel_arg(rt, id)?;
    let port = channel.worker.lock().unwrap_or_else(PoisonError::into_inner).take();
    let port = port.ok_or_else(|| type_error(rt, "internal:worker: parentPort already claimed"))?;
    Handle::new_value(rt, Some(port))
}

/// A new entangled pair, unreferenced and not receiving events until started.
fn pair(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let [a, b] = Port::pair();
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, Handle::new_value(rt, Some(a))?);
        let b = Handle::new_value(rt, Some(b))?;
        list::from_slice(rt, &[roots[0], b])
    })
}

/// The in-interpreter structuredClone path uses exactly the same ownership move as post().
fn move_ports(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let ports = list_arg(rt, arg(args, 0), "ports")?;
    validate_ports(rt, ports, Value::UNDEFINED)?;
    abi::rooted(rt, 1, |rt, roots| {
        let out = list::with_capacity(rt, list::len(ports))?;
        roots.set(0, out.value(rt));
        for _ in 0..list::len(ports) {
            let fresh = Handle::new_value(rt, None)?;
            list::append(rt, out, fresh)?;
        }
        unwatch_ports(rt, ports)?;
        for i in 0..list::len(ports) {
            native::get::<Handle>(&slot(out, i)).expect("fresh handle").port.replace(Some(take_port(ports, i)));
        }
        Ok(roots[0])
    })
}

/// Install/refresh a watch, also re-arming a paused, nonempty inbox. Watch tokens never
/// travel with a port; its old reactor is disconnected before transfer publishes the message.
fn watch(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let h = handle(rt, &value)?;
    let borrowed = h.port.borrow();
    let Some(port) = borrowed.as_ref() else { return Ok(Value::UNDEFINED) };
    let token = if let Some(token) = h.watch.get() {
        port.incoming.rearm();
        token
    } else {
        let (token, wake) = reactor::watch_signal(vm_of(rt), arg(args, 1))?;
        port.incoming.set_wake(wake);
        h.watch.set(Some(token));
        token
    };
    reactor::set_ref(vm_of(rt), token, arg(args, 2) == Value::TRUE)?;
    Ok(Value::UNDEFINED)
}

fn unwatch(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    handle(rt, &arg(args, 0))?.unwatch(rt)?;
    Ok(Value::UNDEFINED)
}

fn close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let h = handle(rt, &value)?;
    h.unwatch(rt)?;
    drop(h.port.take());
    Ok(Value::UNDEFINED)
}

/// With no transfer list, capture ordinary data without passing it through the public
/// wire format. Return false *before any observable action* if full serialization is needed.
fn try_post_data(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let h = handle(rt, &value)?;
    let Some(data) = data::Data::capture(arg(args, 1)) else { return Ok(Value::FALSE) };
    if let Some(target) = h.port.borrow().as_ref().and_then(|port| port.outgoing.upgrade()) {
        target.push(Message::Data(data));
    }
    Ok(Value::TRUE)
}

/// Serialize even on a detached sender. Posting the destination to itself cannot deliver:
/// drop the message rather than forming an ownership cycle with its own queue.
fn post(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = arg(args, 0);
    let h = handle(rt, &source)?;
    let msg = packed(rt, args.get(1..).unwrap_or_default(), source)?;
    let target = h.port.borrow().as_ref().and_then(|port| port.outgoing.upgrade());
    if let Some(target) = target && !msg.ports.iter().any(|port| Arc::ptr_eq(&port.incoming, &target)) {
        target.push(Message::Packed(MESSAGE, msg));
    }
    Ok(Value::UNDEFINED)
}

/// `[MESSAGE, clonedData]`, a packed/control entry, or undefined. The data case
/// constructs only the payload and envelope, not empty typed arrays and resource lists.
fn receive(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let h = handle(rt, &value)?;
    let msg = h.port.borrow().as_ref().and_then(|port| port.incoming.pop(arg(args, 1) == Value::TRUE));
    let (kind, msg, code) = match msg {
        None => return Ok(Value::UNDEFINED),
        Some(Message::Data(data)) => return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, data.restore(rt)?);
            list::from_slice(rt, &[int_value(MESSAGE), roots[0]])
        }),
        Some(Message::Control(kind, code)) => (kind, Packed::default(), code),
        Some(Message::Packed(kind, msg)) => (kind, msg, 0),
    };
    abi::rooted(rt, 1, |rt, roots| {
        let entry = list::with_capacity(rt, if msg.files.is_empty() { 6 } else { 7 })?;
        roots.set(0, entry.value(rt));
        list::append(rt, entry, int_value(kind))?;
        let bytes = buffers::uint8_from_vec(rt, msg.bytes)?;
        list::append(rt, entry, bytes)?;
        let shared = list::with_capacity(rt, msg.shared.len())?;
        let list = shared.value(rt);
        list::append(rt, entry, list)?;
        for store in msg.shared {
            let buffer = buffers::shared_buffer_from_store(rt, store)?;
            list::append(rt, shared, buffer)?;
        }
        let moved = list::with_capacity(rt, msg.moved.len())?;
        let list = moved.value(rt);
        list::append(rt, entry, list)?;
        for storage in msg.moved {
            let buffer = buffers::array_buffer_from_moved(rt, storage)?;
            list::append(rt, moved, buffer)?;
        }
        list::append(rt, entry, int_value(i64::from(code)))?;
        let ports = list::with_capacity(rt, msg.ports.len())?;
        let list = ports.value(rt);
        list::append(rt, entry, list)?;
        for port in msg.ports {
            let fresh = Handle::new_value(rt, Some(port))?;
            list::append(rt, ports, fresh)?;
        }
        if !msg.files.is_empty() {
            // A worker need not have imported fs itself. Install its FileHandle methods in
            // this interpreter before handing it any descriptors; on failure the packet drops.
            library::load(vm_of(rt), "node:fs")?;
            let files = list::with_capacity(rt, msg.files.len())?;
            let list = files.value(rt);
            list::append(rt, entry, list)?;
            for fd in msg.files {
                let owner = FileOwner::new_value(rt, fd)?;
                let file = restore_file(rt, owner)?;
                list::append(rt, files, file)?;
            }
        }
        Ok(roots[0])
    })
}

/// `terminate(id)`: stops the worker at its next poll (exit code 1).
fn terminate(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, arg(args, 0))?;
    if let Some(channel) = lookup(id) {
        channel.stop.trigger();
        channel.interrupt();
    }
    Ok(Value::UNDEFINED)
}

/// Control reports remain available if JS closed or transferred its parentPort.
fn report(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = vm_of(rt).state(&WORKER_CHANNEL);
    let channel = channel_arg(rt, id)?;
    channel.parent.push(if args.is_empty() {
        Message::Control(2, 0)
    } else {
        Message::Packed(ERROR, packed(rt, args, Value::UNDEFINED)?)
    });
    Ok(Value::UNDEFINED)
}

/// `finish(id, errorBytes)`: run by the parent's worker thread once the subinterpreter is
/// gone: queues for the parent an `ERROR` message with `errorBytes` (the worker could not
/// start or run; `null` when it did), then the `EXIT` message with the worker's exit code.
fn finish(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let id = id_arg(rt, arg(args, 0))?;
    let channel = channels().remove(&id).ok_or_else(|| type_error(rt, "internal:worker: unknown worker"))?;
    let error = arg(args, 1);
    if !error.is_none() && !error.is_undefined() {
        channel.parent.push(Message::Packed(ERROR, packed(rt, &[error], Value::UNDEFINED)?));
        channel.exit_code.store(1, Ordering::Release);
    }
    channel.parent.push(Message::Control(EXIT, channel.exit_code.load(Ordering::Acquire)));
    Ok(Value::UNDEFINED)
}


/// `createInterpreter()`: `_interpreters.create()` for a worker, run by the worker's thread.
/// The worker runs a JS main, so its interpreter's `site` waits for its first Python import as
/// the process's JS main's does (`program::create_deferring_site`, ADR 0215).
fn create_interpreter(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let name = intern::intern_static(&mut vm.rt, "_interpreters")?;
    let module = crate::import::import_module(vm, name)?;
    let key = intern::intern_static(&mut vm.rt, "create")?;
    let create = attribute::getattr(&mut vm.rt, module, key)?;
    crate::program::create_deferring_site(|| objects::call::call(&mut vm.rt, create, &[], Value::NONE))
}

const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static FUNCTIONS: &[MethodDef] = &[
    function("open", open),
    function("context", context),
    function("workerPort", worker_port),
    function("pair", pair),
    function("movePorts", move_ports),
    function("watch", watch),
    function("unwatch", unwatch),
    function("close", close),
    function("report", report),
    function("tryPostData", try_post_data),
    function("post", post),
    function("receive", receive),
    function("terminate", terminate),
    function("finish", finish),
    function("createInterpreter", create_interpreter),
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
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = super::native_expando::new_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "WorkerPortHandle", module: "js", doc: None, layout: native::layout(0), flags: TypeFlags::NONE, methods: &[],
        },
        &[base],
    )?;
    vm.register_type(&PORT_TYPE, ty);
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
/// handle (reported to the parent by the fatal hook) or a `terminate`.
///
/// # Errors
/// `RuntimeError` for an unknown channel; everything else ends up in the exit code.
pub fn run_worker(vm: &mut VmThread, id: u64) -> PyResult<()> {
    let Some(channel) = lookup(id) else {
        return Err(vm.rt.raise(Exc::RuntimeError, format_args!("no worker channel {id}")));
    };
    vm.set_state(&WORKER_CHANNEL, int_value(id as i64));
    vm.set_stop_request(StopKind::SystemExit, Some(Arc::clone(&channel.stop)));
    channel.poll.lock().unwrap_or_else(PoisonError::into_inner).0 =
        core::ptr::from_ref(vm.rt.th.poll_word()).expose_provenance();
    if channel.stop.is_pending() {
        vm.rt.th.request_poll(Thread::POLL_ASYNC_EXC);
    }
    let path = channel.path.clone();
    let outcome = (|| -> PyResult<()> {
        set_argv(vm, &path, &channel.argv)?;
        super::ensure_installed(vm)?;
        // `terminate` wakes the worker's loop wherever it waits.
        channel.poll.lock().unwrap_or_else(PoisonError::into_inner).1 = Some(host::waker(vm)?);
        library::load(vm, "node:worker_threads")?;
        let input = crate::source::TsInput::read(std::path::Path::new(&path)).map_err(|error| {
            throw(&mut vm.rt, &JS_ERROR_TYPE, Exc::OSError, format_args!("Cannot find module '{path}': {error}"))
        })?;
        crate::program::run_ts_main(vm, &path, input)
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
    *channel.poll.lock().unwrap_or_else(PoisonError::into_inner) = (0, None);
    vm.clear_stop_request(StopKind::SystemExit);
    channel.exit_code.store(code, Ordering::Release);
    Ok(())
}

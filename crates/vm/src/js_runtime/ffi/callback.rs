//! `JSCallback`: C function pointers that call JavaScript.
//!
//! Each callback gets a TinyCC-compiled trampoline with its declared C signature
//! (`codegen::callback_trampoline`). The trampoline stores its arguments in 64-bit slots and
//! calls [`x2_ffi_callback_dispatch`], which converts them (`jsValueFromSlot`), calls the
//! function with `this` undefined, and converts its result into the result slot
//! (`writeSlotFromJSValue`, a `cstring` result copied into the callback's own buffer), as
//! Bun's engine does:
//!
//! - an exception the function throws stays pending, the C caller gets 0, and the exception
//!   leaves the native call that led to the callback when it returns; while one is pending,
//!   callbacks return 0 without running;
//! - a `threadsafe` callback, and any callback called from a thread other than the one that
//!   made it, is queued to its thread's event loop and returns 0 at once. The host runs the
//!   queue as a macrotask ([`run_threadsafe`]) and waits on its wake-up descriptor
//!   ([`threadsafe_wait_handle`]) while callbacks are open; an exception there is uncaught.
//!
//! Trampolines and their records stay valid for the process's life: C code may keep a
//! callback's address after `close()`, and a closed callback then returns 0 without running.
//! The function itself is released at `close()`.

use std::cell::OnceCell;
use std::collections::VecDeque;
use std::ffi::{CString, c_void};
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, ThreadId};

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, PyResult, Rt, attrs, int};

use super::super::properties::{self, Property};
use super::super::{call_this, is_callable, is_js_object, name, rust_text, type_error, vm_of};
use super::codegen;
use super::convert::{self, pointer_value};
use super::library::{self, NAPI_REJECTED, reject_buffer_length};
use super::signature;
use super::types::{FfiType, Signature};
use super::{argument, invalid_arguments};
use crate::VmThread;
use crate::registry::StateKey;

/// Callback id → function, for the open callbacks of this interpreter (their GC roots).
static TARGETS: StateKey = StateKey::new("js.ffi.callbacks");

/// A queued call of a callback.
struct Invocation {
    record: &'static CallbackRecord,
    slots: Vec<u64>,
}

/// The queue of one JavaScript thread's callbacks called from elsewhere.
struct Inbox {
    queue: Mutex<VecDeque<Invocation>>,
    /// Written (one byte) on every post; the host polls the reader.
    writer: UnixStream,
    reader: UnixStream,
    /// Open callbacks of the thread: while any is, the host waits on the reader.
    open: AtomicUsize,
    /// False once the thread's host has shut down: later posts are dropped.
    alive: AtomicBool,
}

impl Inbox {
    fn new() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        writer.set_nonblocking(true)?;
        Ok(Self {
            queue: Mutex::new(VecDeque::new()),
            writer,
            reader,
            open: AtomicUsize::new(0),
            alive: AtomicBool::new(true),
        })
    }

    fn post(&self, invocation: Invocation) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).push_back(invocation);
        // A full socket is already readable, and the reader drains the queue, not the bytes.
        // SAFETY: the socket and its one-byte payload are live.
        unsafe { libc::send(self.writer.as_raw_fd(), b"\x01".as_ptr().cast(), 1, libc::MSG_NOSIGNAL) };
    }

    fn consume_wake(&self) {
        let mut reader = &self.reader;
        let mut buffer = [0; 256];
        while matches!(reader.read(&mut buffer), Ok(n) if n > 0) {}
    }

    fn pop(&self) -> Option<Invocation> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).pop_front()
    }

    fn is_empty(&self) -> bool {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).is_empty()
    }
}

thread_local! {
    /// This thread's inbox, made by its first callback.
    static INBOX: OnceCell<Arc<Inbox>> = const { OnceCell::new() };
}

fn current_inbox() -> Option<Arc<Inbox>> {
    INBOX.with(|inbox| inbox.get().cloned())
}

/// One callback: its signature, its owner, and the buffer of its last `cstring` result.
pub(super) struct CallbackRecord {
    id: i64,
    signature: Signature,
    threadsafe: bool,
    owner: ThreadId,
    th: *mut Thread,
    inbox: Arc<Inbox>,
    closed: AtomicBool,
    returned: Mutex<CString>,
}

// SAFETY: the record is shared with the threads C code calls it from. They only read the
// immutable fields and post to the inbox (a mutex); `th` is dereferenced only on the owner
// thread.
unsafe impl Sync for CallbackRecord {}
// SAFETY: as above.
unsafe impl Send for CallbackRecord {}

/// `x2_ffi_callback_dispatch`'s address, for generated code.
pub(super) fn dispatch_address() -> *const c_void {
    x2_ffi_callback_dispatch as *const c_void
}

/// Called by every trampoline: runs or queues the call; the result is in `slots[argc]`.
unsafe extern "C" fn x2_ffi_callback_dispatch(record: *const c_void, slots: *mut u64) {
    // SAFETY: trampolines pass their own record (alive for the process's life).
    let record = unsafe { &*record.cast::<CallbackRecord>() };
    let count = record.signature.args.len();
    // SAFETY: the trampoline's slot array holds the arguments and the result slot.
    let slots = unsafe { core::slice::from_raw_parts_mut(slots, count + 1) };
    slots[count] = 0;
    if record.closed.load(Ordering::Acquire) {
        return;
    }
    if record.threadsafe || thread::current().id() != record.owner {
        record.inbox.post(Invocation { record, slots: slots[..count].to_vec() });
        return;
    }
    // SAFETY: on the owner thread the runtime is live; the native call that led here holds
    // no Rust borrow across the C call.
    let rt = unsafe { Rt::from_thread(record.th) };
    if rt.is_pending() {
        return;
    }
    if let Ok(result) = invoke(rt, record, &slots[..count]) {
        slots[count] = result;
    }
}

/// Converts the arguments, calls the function, and converts its result into a slot. An
/// exception is left pending.
fn invoke(rt: &mut Rt, record: &CallbackRecord, slots: &[u64]) -> PyResult<u64> {
    let Some(function) = target(rt, record.id)? else {
        return Ok(0);
    };
    let args = &record.signature.args;
    let result = abi::rooted(rt, args.len() + 1, |rt, roots| {
        roots.set(args.len(), function);
        for (index, (&ty, &slot)) in args.iter().zip(slots).enumerate() {
            let value = convert::slot_value(rt, ty, slot)?;
            roots.set(index, value);
        }
        call_this(rt, function, Value::UNDEFINED, &roots[..args.len()])
    })?;
    let returns = record.signature.returns;
    if returns == FfiType::Void {
        return Ok(0);
    }
    if returns == FfiType::CString
        && let Some(text) = Gc::<Str>::exact(result)
    {
        let bytes = rust_text(text);
        let owned = CString::new(bytes.split('\0').next().unwrap_or_default()).expect("no interior NUL");
        let mut returned = record.returned.lock().unwrap_or_else(PoisonError::into_inner);
        *returned = owned;
        return Ok(returned.as_ptr() as u64);
    }
    convert::write_slot(rt, returns, result, None)
}

/// The open callback `id`'s function, `None` once closed.
fn target(rt: &mut Rt, id: i64) -> PyResult<Option<Value>> {
    let Some(targets) = Gc::<Dict>::exact(vm_of(rt).state(&TARGETS)) else {
        return Ok(None);
    };
    let key = int::from_i64(rt, id)?;
    dict::lookup(rt, targets, key)
}

/// The record behind a callback handle.
fn record_of(handle: Value) -> Option<&'static CallbackRecord> {
    let address = int::to_i64(handle)? as usize;
    // SAFETY: handles are the addresses of leaked records (`create`).
    (address != 0).then(|| unsafe { &*(address as *const CallbackRecord) })
}

/// `callback(options, fn, cell)` → the handle (`new JSCallback(fn, options)`): defines the
/// cell's read-only, hidden, permanent `ptr` and `threadsafe`.
pub(super) fn create(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (options, function, cell) = (argument(args, 0), argument(args, 1), argument(args, 2));
    if !is_js_object(options) {
        return Err(invalid_arguments(rt, "Expected object"));
    }
    if function.is_undefined() || function.is_none() || !is_callable(rt, function) {
        return Err(invalid_arguments(rt, "Expected callback function"));
    }
    let declaration = signature::declaration(rt, options)?;
    let signature = declaration.signature;
    if signature.uses_napi() {
        return Err(invalid_arguments(rt, NAPI_REJECTED));
    }
    reject_buffer_length(rt, &signature)?;
    if !signature.engine_valid() {
        return Err(type_error(rt, "bun:ffi: unsupported callback signature"));
    }
    let inbox = match current_inbox() {
        Some(inbox) => inbox,
        None => {
            let inbox = Inbox::new()
                .map(Arc::new)
                .map_err(|error| type_error(rt, format_args!("bun:ffi: cannot create the callback queue: {error}")))?;
            INBOX.with(|cell| cell.get_or_init(|| inbox).clone())
        }
    };
    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed) as i64;
    let threadsafe = signature.threadsafe;
    // C code may call the trampoline for the rest of the process, so the record stays.
    let record: &'static CallbackRecord = Box::leak(Box::new(CallbackRecord {
        id,
        signature,
        threadsafe,
        owner: thread::current().id(),
        th: &raw mut rt.th,
        inbox: Arc::clone(&inbox),
        closed: AtomicBool::new(false),
        returned: Mutex::new(CString::default()),
    }));
    let mut source = codegen::header();
    codegen::callback_trampoline(&mut source, &record.signature, core::ptr::from_ref(record) as usize);
    let image = library::compile(&source)
        .map_err(|error| type_error(rt, format_args!("Failed to create FFI callback: {error}")))?;
    let entry = image.symbol("x2_ffi_callback").expect("generated trampoline") as usize;
    // The trampoline's address escapes to C code for the rest of the process.
    core::mem::forget(image);
    let targets = match Gc::<Dict>::exact(vm_of(rt).state(&TARGETS)) {
        Some(targets) => targets,
        None => {
            let created = dict::new(rt)?;
            vm_of(rt).set_state(&TARGETS, created);
            Gc::<Dict>::exact(created).expect("fresh dict")
        }
    };
    let key = int::from_i64(rt, id)?;
    dict::setitem(rt, targets, key, function)?;
    inbox.open.fetch_add(1, Ordering::AcqRel);
    let handle = int::from_i64(rt, core::ptr::from_ref(record) as i64)?;
    let address = pointer_value(rt, entry as u64)?;
    define_hidden(rt, cell, "ptr", address)?;
    define_hidden(rt, cell, "threadsafe", Value::from_bool(threadsafe))?;
    Ok(handle)
}

/// Defines a read-only, hidden, permanent own data property on a callback cell.
fn define_hidden(rt: &mut Rt, cell: Value, key: &'static str, value: Value) -> PyResult<()> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, cell);
        roots.set(1, value);
        let storage = match Gc::<Dict>::downcast(cell) {
            Some(storage) => Some(storage),
            None => attrs::instance_dict(rt, cell)?,
        };
        let Some(storage) = storage else {
            return Ok(());
        };
        let key = name(rt, key)?;
        properties::save(rt, storage, key, Property::data(value, false, false, false))
    })
}

/// `closeCallback(handle, cell)`: releases the function and sets the cell's `ptr` to `null`.
pub(super) fn close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (handle, cell) = (argument(args, 0), argument(args, 1));
    let Some(record) = record_of(handle) else {
        return Err(type_error(rt, "JSCallback.prototype.close called on an incompatible receiver"));
    };
    if record.closed.swap(true, Ordering::AcqRel) {
        return Ok(Value::UNDEFINED);
    }
    record.inbox.open.fetch_sub(1, Ordering::AcqRel);
    if let Some(targets) = Gc::<Dict>::exact(vm_of(rt).state(&TARGETS)) {
        let key = int::from_i64(rt, record.id)?;
        if dict::lookup(rt, targets, key)?.is_some() {
            dict::delitem(rt, targets, key)?;
        }
    }
    define_hidden(rt, cell, "ptr", Value::NONE)?;
    Ok(Value::UNDEFINED)
}

// ---------------------------------------------------------------------------------------
// The host's side.
// ---------------------------------------------------------------------------------------

/// Whether this thread has queued callback calls (the host is not idle while it has).
pub(crate) fn threadsafe_queued() -> bool {
    current_inbox().is_some_and(|inbox| !inbox.is_empty())
}

/// The descriptor that becomes readable when a callback call is queued for this thread,
/// while it has open callbacks.
pub(crate) fn threadsafe_wait_handle() -> Option<RawFd> {
    current_inbox().filter(|inbox| inbox.open.load(Ordering::Acquire) > 0).map(|inbox| inbox.reader.as_raw_fd())
}

/// Runs this thread's queued callback calls, in order. `report` handles an exception one
/// of them throws (the host reports it as uncaught).
///
/// # Errors
/// What `report` returns.
pub(crate) fn run_threadsafe(vm: &mut VmThread, report: fn(&mut VmThread) -> PyResult<()>) -> PyResult<()> {
    let Some(inbox) = current_inbox() else {
        return Ok(());
    };
    inbox.consume_wake();
    while let Some(Invocation { record, slots }) = inbox.pop() {
        if record.closed.load(Ordering::Acquire) {
            continue;
        }
        if invoke(&mut vm.rt, record, &slots).is_err() {
            report(vm)?;
        }
    }
    Ok(())
}

/// Shuts this thread's queue down at thread exit: queued calls are dropped and later posts
/// ignored.
pub(crate) fn release_thread() {
    if let Some(inbox) = current_inbox() {
        inbox.alive.store(false, Ordering::Release);
        while inbox.pop().is_some() {}
    }
}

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
//! - a `threadsafe` callback, and any callback called where the thread state that made it
//!   is not running (another OS thread, or another interpreter on this one), is queued to
//!   that thread's JS host as a remote task (`remote.rs`), with copies of its `cstring`
//!   arguments, and returns 0 at once. The host runs it at a checkpoint, in every loop mode
//!   (an asyncio loop included); an exception there is uncaught.
//!
//! Trampolines and their records stay valid for the process's life: C code may keep a
//! callback's address after `close()`, and a closed callback then returns 0 without running.
//! The function itself is released at `close()`.

use std::cell::Cell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, PyResult, Rt, attrs, int};

use super::super::properties::{self, Property};
use super::super::remote::{self, Remote};
use super::super::{call_this, is_callable, is_js_object, name, rust_text, type_error, vm_of};
use super::codegen;
use super::convert::{self, pointer_value};
use super::library::{self, NAPI_REJECTED, reject_buffer_length};
use super::signature;
use super::types::{FfiType, Signature};
use super::{argument, invalid_arguments};
use crate::VmThread;
use crate::gil;
use crate::registry::StateKey;

/// Callback id → function, for the open callbacks of this interpreter (their GC roots).
static TARGETS: StateKey = StateKey::new("js.ffi.callbacks");

thread_local! {
    /// The `JSCallback` calls running on this OS thread, each above the C code that called it.
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Whether a `JSCallback` call is running on this OS thread, so C code is on the stack below.
pub(super) fn in_callback() -> bool {
    DEPTH.get() > 0
}

/// One callback: its signature, its owner, and the buffer of its last `cstring` result.
pub(super) struct CallbackRecord {
    id: i64,
    signature: Signature,
    threadsafe: bool,
    /// The address of the thread state that made the callback, which runs it.
    owner: usize,
    th: *mut Thread,
    /// The owner's host queue, which calls from elsewhere go to.
    remote: Arc<Remote>,
    closed: AtomicBool,
    returned: Mutex<CString>,
}

// SAFETY: the record is shared with the threads C code calls it from. They only read the
// immutable fields and post to the owner's queue (a mutex); `th` is dereferenced only by the
// owner thread state.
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
    if record.threadsafe || gil::current_thread_state() as usize != record.owner {
        queue(record, &slots[..count]);
        return;
    }
    // SAFETY: the owner thread state is running; the native call that led here holds no
    // Rust borrow across the C call.
    let rt = unsafe { Rt::from_thread(record.th) };
    if rt.is_pending() {
        return;
    }
    DEPTH.set(DEPTH.get() + 1);
    let outcome = invoke(rt, record, &slots[..count]);
    let depth = DEPTH.get() - 1;
    DEPTH.set(depth);
    if let Ok(result) = outcome {
        slots[count] = result;
    }
    if depth == 0 && library::retiring() {
        // The C code below this callback returns before the host runs a task.
        record.remote.post(Box::new(|_: &mut VmThread| {
            library::retire_closed();
            Ok(())
        }));
    }
}

/// Queues a call of `record` with `arguments` to its owner's host, with copies of the
/// strings its `cstring` arguments point at, which the C caller may free once it returns.
fn queue(record: &'static CallbackRecord, arguments: &[u64]) {
    let mut slots = arguments.to_vec();
    let mut strings = Vec::new();
    for (slot, &ty) in slots.iter_mut().zip(&record.signature.args) {
        if ty == FfiType::CString && *slot != 0 {
            // SAFETY: a non-null `cstring` argument points at a NUL-terminated string for the
            // duration of the call, as the declaration states.
            let copy = unsafe { CStr::from_ptr(*slot as usize as *const c_char) }.to_owned();
            *slot = copy.as_ptr() as u64;
            strings.push(copy);
        }
    }
    record.remote.post(Box::new(move |vm: &mut VmThread| {
        let outcome = if record.closed.load(Ordering::Acquire) {
            Ok(())
        } else {
            invoke(&mut vm.rt, record, &slots).map(|_| ())
        };
        // The slots point into the copies until the call is done.
        drop(strings);
        outcome
    }));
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
    let owner = vm_of(rt).thread_state() as usize;
    let remote = remote::remote(vm_of(rt))?;
    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed) as i64;
    let threadsafe = signature.threadsafe;
    // C code may call the trampoline for the rest of the process, so the record stays.
    let record: &'static CallbackRecord = Box::leak(Box::new(CallbackRecord {
        id,
        signature,
        threadsafe,
        owner,
        th: &raw mut rt.th,
        remote,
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
    if let Some(targets) = Gc::<Dict>::exact(vm_of(rt).state(&TARGETS)) {
        let key = int::from_i64(rt, record.id)?;
        if dict::lookup(rt, targets, key)?.is_some() {
            dict::delitem(rt, targets, key)?;
        }
    }
    define_hidden(rt, cell, "ptr", Value::NONE)?;
    Ok(Value::UNDEFINED)
}

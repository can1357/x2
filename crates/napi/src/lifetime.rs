//! Lifetimes: references, finalizers, wraps, type tags, externals, instance data, cleanup
//! hooks and the teardown at exit.
//!
//! A `napi_ref` is a boxed [`Reference`]. While its count is positive (or it holds a value
//! that cannot be weak) its value slot is a root range of the thread. At zero it is listed in
//! the thread's [`WeakRefs`], a native object whose weak-key sweep (the collector's
//! ephemeron pass, the same one `WeakMap` uses) clears the slot of every reference whose
//! value died, before that object's memory can be reused.
//!
//! A reference with a finalizer (`napi_wrap`, `napi_add_finalizer`, externals, external
//! buffers and strings) is listed in its target's [`Attachments`], a native object an
//! ephemeron table maps the target to. When the target dies, the attachments object becomes
//! unreachable too; its `__del__` runs at the next safe point and calls each finalizer, in
//! a handle scope, like Node's deferred finalizers (an experimental module's run as Node's
//! GC-time finalizers: calls that may touch the GC state abort). Deleting a reference
//! cancels its finalizer, as in Node.
//!
//! At exit ([`teardown`]) the cleanup hooks run in reverse registration order; each env's
//! teardown (registered when it was made, so after the hooks added later) closes its
//! thread-safe functions, runs the finalizers of the references still alive (newest first)
//! and its instance data's finalizer, with JS no longer callable.

use core::ffi::c_void;
use core::ptr::{self, null_mut};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};

use abi::{RootRange, Value};
use gc::Liveness;
use objects::native::{self, NativeObject};
use objects::{MethodDef, NativeFn, PyResult, Rt, object_of};
use vm::VmThread;
use vm::js_runtime::napi_api;

use crate::env::{Env, NapiThread, Root, call_into_module, check_arg, get_env, env_not_in_gc, existing_thread, js, napi_env, napi_finalize, napi_status, napi_value, preamble, value};
use crate::object::record_type;
use crate::status;
use crate::value::is_object;

/// A finalizer: the C callback and its arguments.
pub(crate) struct Finalizer {
    pub(crate) env: napi_env,
    pub(crate) cb: unsafe extern "C" fn(napi_env, *mut c_void, *mut c_void),
    pub(crate) data: *mut c_void,
    pub(crate) hint: *mut c_void,
}

impl Finalizer {
    /// A finalizer for `cb`, `None` when there is no callback.
    pub(crate) fn new(env: napi_env, cb: napi_finalize, data: *mut c_void, hint: *mut c_void) -> Option<Self> {
        cb.map(|cb| Self { env, cb, data, hint })
    }

    /// Calls the finalizer in a handle scope; an exception it leaves is uncaught.
    pub(crate) fn run(self) -> PyResult<()> {
        // SAFETY: the env outlives its finalizers (they run at the latest in its teardown).
        let env = unsafe { &mut *self.env };
        let gc_time = env.version == crate::NAPI_VERSION_EXPERIMENTAL;
        call_into_module(env, |env| {
            let previous = core::mem::replace(&mut env.in_gc_finalizer, gc_time);
            // SAFETY: the addon's finalizer with the arguments it registered.
            unsafe { (self.cb)(env, self.data, self.hint) };
            env.in_gc_finalizer = previous;
        })
    }
}

// ---------------------------------------------------------------------------------------
// References.
// ---------------------------------------------------------------------------------------

/// A `napi_ref`.
pub struct Reference {
    env: napi_env,
    value: Value,
    count: u32,
    /// The value can be held weakly (an object, function or symbol).
    weakable: bool,
    /// The value is gone: collected, or released at count zero.
    released: bool,
    root: RootRange,
    rooted: bool,
    weak: bool,
    finalizer: Option<Finalizer>,
    /// Made by the runtime (a wrap or finalizer without a returned reference): freed after
    /// its finalizer.
    runtime_owned: bool,
    /// Listed in its target's attachments.
    attached: bool,
    /// The addon deleted it while its attachments still list it.
    deleted: bool,
    /// Its key in the env's teardown list (references with finalizers).
    sequence: u64,
    /// The wrap's native object (`napi_wrap`).
    pub(crate) data: *mut c_void,
}

/// A `napi_ref` handle.
pub type napi_ref = *mut Reference;

impl Reference {
    fn new(env: &mut Env, value: Value, count: u32, finalizer: Option<Finalizer>, runtime_owned: bool) -> *mut Self {
        let weakable = is_object(env.rt(), value) || napi_api::is_symbol(env.rt(), value);
        let reference = Box::into_raw(Box::new(Self {
            env: ptr::from_mut(env),
            value,
            count,
            weakable,
            released: false,
            root: RootRange::new(ptr::null(), 0),
            rooted: false,
            weak: false,
            finalizer: None,
            runtime_owned,
            attached: false,
            deleted: false,
            sequence: 0,
            data: null_mut(),
        }));
        // SAFETY: just made; the box never moves.
        let this = unsafe { &mut *reference };
        this.root.set(&raw const this.value, 1);
        if let Some(finalizer) = finalizer {
            this.finalizer = Some(finalizer);
            this.sequence = env.thread().next_sequence();
            env.thread().finalizing.insert(this.sequence, reference);
        }
        this.settle(env.rt());
        reference
    }

    /// Roots the value while counted (or not weakable); lists it weak at zero; releases a
    /// non-weakable value at zero.
    fn settle(&mut self, rt: &mut Rt) {
        let strong = !self.released && (self.count > 0 || !self.weakable);
        if self.count == 0 && !self.weakable && !self.released {
            self.released = true;
            self.value = Value::UNDEFINED;
        }
        if strong != self.rooted {
            // SAFETY: the node lives in this box; linked at most once.
            unsafe {
                if strong {
                    rt.th.link_roots(&raw mut self.root);
                } else {
                    rt.th.unlink_roots(&raw mut self.root);
                }
            }
            self.rooted = strong;
        }
        let weak = !self.released && self.count == 0 && self.weakable;
        if weak != self.weak {
            // SAFETY: the reference's env and thread are live.
            let thread = unsafe { (*self.env).thread() };
            if weak {
                weak_refs(thread).refs.borrow_mut().insert(ptr::from_mut(self) as usize);
                if let Some(object) = object_of(thread.root(Root::WeakRefs)) {
                    rt.barrier_object(object);
                }
            } else {
                weak_refs(thread).refs.borrow_mut().remove(&(ptr::from_mut(self) as usize));
            }
            self.weak = weak;
        }
    }

    /// The value while it lives.
    pub(crate) fn get(&self) -> Option<Value> {
        (!self.released).then_some(self.value)
    }

    /// Unlinks and frees `reference`.
    ///
    /// # Safety
    /// `reference` is a live box this module made, no longer listed by attachments.
    unsafe fn free(reference: *mut Self) {
        // SAFETY: caller contract.
        let this = unsafe { &mut *reference };
        // SAFETY: the env is live.
        let env = unsafe { &mut *this.env };
        this.released = true;
        this.count = 0;
        this.settle(env.rt());
        if this.sequence != 0 {
            env.thread().finalizing.remove(&this.sequence);
        }
        // SAFETY: caller contract; made by `Box::into_raw`.
        drop(unsafe { Box::from_raw(reference) });
    }
}

/// The thread's registry of references held weakly.
struct WeakRefs {
    refs: RefCell<HashSet<usize>>,
}

// SAFETY: the entries are raw `Reference` pointers, removed before a reference is freed;
// the sweep only reads liveness and writes the references' own fields; no GC edge is held.
unsafe impl NativeObject for WeakRefs {
    const WEAK_KEYS: bool = true;

    fn sweep_dead_entries(&self, liveness: &Liveness<'_>) {
        self.refs.borrow_mut().retain(|&address| {
            let reference = address as *mut Reference;
            // SAFETY: listed references are live.
            let reference = unsafe { &mut *reference };
            if liveness.is_live(reference.value) {
                return true;
            }
            reference.released = true;
            reference.weak = false;
            reference.value = Value::UNDEFINED;
            false
        });
    }
}

/// The thread's weak registry (made by [`NapiThread::init_lifetime`]).
fn weak_refs(thread: &NapiThread) -> &WeakRefs {
    let value = thread.root(Root::WeakRefs);
    // SAFETY: the rooted registry lives as long as the thread state; the borrow does not
    // outlive it.
    native::get::<WeakRefs>(unsafe { &*(&raw const value) }).expect("the weak reference registry")
}

impl NapiThread {
    /// Makes the weak registry and the attachments table.
    pub(crate) fn init_lifetime(&mut self) -> PyResult<()> {
        if !self.root(Root::WeakRefs).is_undefined() {
            return Ok(());
        }
        let rt = &mut self.vm().rt;
        let map = napi_api::weak_map(rt)?;
        self.set_root(Root::Attachments, map);
        let ty = self.lifetime_type(Root::WeakRefsType, "WeakRefs", &[])?;
        let registry = native::alloc(&mut self.vm().rt, ty, WeakRefs { refs: RefCell::new(HashSet::new()) })?;
        self.set_root(Root::WeakRefs, registry);
        Ok(())
    }

    fn lifetime_type(&mut self, root: Root, name: &'static str, methods: &'static [MethodDef]) -> PyResult<objects::Gc<objects::typeobj::Type>> {
        record_type(self, root, name, methods)
    }

    /// The next teardown sequence number.
    fn next_sequence(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }
}

/// Whether the module of `env` may reference `value`: any value from Node-API 10, before
/// that only objects, functions and symbols.
fn referenceable(env: &Env, value: Value) -> bool {
    env.version >= 10 || is_object(env.rt(), value) || napi_api::is_symbol(env.rt(), value)
}

/// `napi_create_reference`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_reference(
    env: napi_env,
    value: napi_value,
    initial_refcount: u32,
    result: *mut napi_ref,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    if !referenceable(env, value) {
        return env.set(status::INVALID_ARG);
    }
    js!(env, env.thread().init_lifetime());
    // SAFETY: valid out-pointer.
    unsafe { *result = Reference::new(env, value, initial_refcount, None, false) };
    env.ok()
}

/// `napi_delete_reference`: frees the reference and cancels its finalizer.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_reference(env: napi_env, reference: napi_ref) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, reference);
    // SAFETY: a live reference of this env.
    unsafe { delete(env, reference) };
    env.ok()
}

/// Deletes `reference` (the addon's `napi_delete_reference`, or `napi_remove_wrap` of a
/// runtime-owned wrap).
///
/// # Safety
/// `reference` is live.
unsafe fn delete(env: &mut Env, reference: napi_ref) {
    // SAFETY: caller contract.
    let this = unsafe { &mut *reference };
    this.finalizer = None;
    if this.sequence != 0 {
        env.thread().finalizing.remove(&this.sequence);
        this.sequence = 0;
    }
    if this.attached {
        if let Some(target) = this.get()
            && let Some(attachments) = attachments(env, target, false).ok().flatten()
        {
            attachments.refs.borrow_mut().retain(|&listed| listed != reference);
            if attachments.wrap.get() == reference {
                attachments.wrap.set(null_mut());
            }
            this.attached = false;
        } else {
            // The target died and its attachments' finalization frees the reference.
            this.deleted = true;
            this.released = true;
            this.count = 0;
            this.settle(env.rt());
            return;
        }
    }
    // SAFETY: no attachments list it any more.
    unsafe { Reference::free(reference) };
}

/// `napi_reference_ref`: the new count (0 when the value is gone).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reference_ref(env: napi_env, reference: napi_ref, result: *mut u32) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, reference);
    // SAFETY: a live reference.
    let this = unsafe { &mut *reference };
    if !this.released {
        this.count += 1;
        this.settle(env.rt());
    }
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = if this.released { 0 } else { this.count } };
    }
    env.ok()
}

/// `napi_reference_unref`: the new count; `napi_generic_failure` at zero.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reference_unref(env: napi_env, reference: napi_ref, result: *mut u32) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, reference);
    // SAFETY: a live reference.
    let this = unsafe { &mut *reference };
    if this.count == 0 {
        return env.set(status::GENERIC_FAILURE);
    }
    if !this.released {
        this.count -= 1;
        this.settle(env.rt());
    }
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = if this.released { 0 } else { this.count } };
    }
    env.ok()
}

/// `napi_get_reference_value`: the value, or null once it is gone.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_reference_value(env: napi_env, reference: napi_ref, result: *mut napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, reference, result);
    // SAFETY: a live reference.
    let value = unsafe { (*reference).get() };
    // SAFETY: valid out-pointer.
    unsafe { *result = value.map_or(null_mut(), |value| env.push(value)) };
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Attachments.
// ---------------------------------------------------------------------------------------

/// What Node-API attached to one object: its finalizing references (the wrap among them)
/// and its type tag.
pub(crate) struct Attachments {
    refs: RefCell<Vec<napi_ref>>,
    wrap: Cell<napi_ref>,
    tag: Cell<Option<[u64; 2]>>,
}

// SAFETY: no GC edges (raw reference pointers only); dropping frees only the vector.
unsafe impl NativeObject for Attachments {}

// Runs the C finalizers of a dead object's references: no fast-call signature (it runs
// addon callbacks).
static ATTACHMENTS_METHODS: &[MethodDef] = &[MethodDef::method("__del__", NativeFn::NoArgs(finalize_attachments))];

/// The attachments of `target`, made when `create`.
pub(crate) fn attachments<'a>(env: &Env, target: Value, create: bool) -> PyResult<Option<&'a Attachments>> {
    if !target.is_heap() {
        return Ok(None);
    }
    let thread = env.thread();
    thread.init_lifetime()?;
    let map = thread.root(Root::Attachments);
    let found = match napi_api::weak_get(env.rt(), map, target)? {
        Some(found) => found,
        None if create => {
            let ty = thread.lifetime_type(Root::AttachmentsType, "Attachments", ATTACHMENTS_METHODS)?;
            let made = native::alloc(
                env.rt(),
                ty,
                Attachments { refs: RefCell::new(Vec::new()), wrap: Cell::new(null_mut()), tag: Cell::new(None) },
            )?;
            env.rt().register_finalizer(made);
            napi_api::weak_put(env.rt(), map, target, made)?;
            made
        }
        None => return Ok(None),
    };
    // SAFETY: the table keeps the attachments alive while `target` lives, and the caller
    // holds `target`; the borrow does not outlive that.
    Ok(native::get::<Attachments>(unsafe { &*(&raw const found) }))
}

/// A finalizing reference to `target`, listed in its attachments.
pub(crate) fn attach_finalizer(
    env: &mut Env,
    target: Value,
    finalizer: Option<Finalizer>,
    runtime_owned: bool,
) -> PyResult<napi_ref> {
    env.thread().init_lifetime()?;
    let attachments = attachments(env, target, true)?.expect("a heap target");
    let reference = Reference::new(env, target, 0, finalizer, runtime_owned);
    // SAFETY: just made.
    unsafe { (*reference).attached = true };
    attachments.refs.borrow_mut().push(reference);
    Ok(reference)
}

/// `__del__` of an attachments object: its target died.
fn finalize_attachments(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if existing_thread().is_none_or(|thread| thread.torn_down) {
        return Ok(Value::NONE);
    }
    let Some(attachments) = native::get::<Attachments>(&this) else { return Ok(Value::NONE) };
    let refs = core::mem::take(&mut *attachments.refs.borrow_mut());
    attachments.wrap.set(null_mut());
    let _ = rt;
    for reference in refs {
        // SAFETY: listed references are live until processed here.
        let this = unsafe { &mut *reference };
        this.attached = false;
        this.released = true;
        if this.deleted {
            // SAFETY: no longer listed.
            unsafe { Reference::free(reference) };
            continue;
        }
        let finalizer = this.finalizer.take();
        // SAFETY: the env is live.
        let env = unsafe { &mut *this.env };
        if this.sequence != 0 {
            env.thread().finalizing.remove(&this.sequence);
            this.sequence = 0;
        }
        let runtime_owned = this.runtime_owned;
        this.count = 0;
        this.settle(env.rt());
        if let Some(finalizer) = finalizer {
            finalizer.run()?;
        }
        if runtime_owned {
            // SAFETY: no longer listed; the addon never had it.
            unsafe { Reference::free(reference) };
        }
    }
    Ok(Value::NONE)
}

// ---------------------------------------------------------------------------------------
// Wraps, finalizers, type tags.
// ---------------------------------------------------------------------------------------

/// The object of a handle, or the status to return.
fn object_arg(env: &mut Env, handle: napi_value) -> Result<Value, napi_status> {
    if handle.is_null() {
        return Err(env.set(status::INVALID_ARG));
    }
    // SAFETY: a live handle.
    let value = unsafe { *handle };
    if is_object(env.rt(), value) { Ok(value) } else { Err(env.set(status::OBJECT_EXPECTED)) }
}

macro_rules! object_arg {
    ($env:expr, $handle:expr) => {
        match object_arg($env, $handle) {
            Ok(object) => object,
            Err(code) => return code,
        }
    };
}

/// `napi_wrap`: attaches `native_object` to `js_object` (`napi_invalid_arg` when already
/// wrapped), finalized with the object; with `result`, the reference is the addon's.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_wrap(
    env: napi_env,
    js_object: napi_value,
    native_object: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_ref,
) -> napi_status {
    let env = preamble!(env);
    let object = object_arg!(env, js_object);
    let attachments = js!(env, attachments(env, object, true)).expect("a heap object");
    if !attachments.wrap.get().is_null() {
        return env.set(status::INVALID_ARG);
    }
    if !result.is_null() && finalize_cb.is_none() {
        return env.set(status::INVALID_ARG);
    }
    let finalizer = Finalizer::new(env, finalize_cb, native_object, finalize_hint);
    let reference = js!(env, attach_finalizer(env, object, finalizer, result.is_null()));
    // SAFETY: just made.
    unsafe { (*reference).data = native_object };
    attachments.wrap.set(reference);
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = reference };
    }
    env.ok()
}

/// `napi_unwrap` and `napi_remove_wrap`.
fn unwrap(env: napi_env, js_object: napi_value, result: *mut *mut c_void, remove: bool) -> napi_status {
    let env = preamble!(env);
    if !remove {
        check_arg!(env, result);
    }
    let object = object_arg!(env, js_object);
    let Some(attachments) = js!(env, attachments(env, object, false)) else { return env.set(status::INVALID_ARG) };
    let reference = attachments.wrap.get();
    if reference.is_null() {
        return env.set(status::INVALID_ARG);
    }
    if !result.is_null() {
        // SAFETY: a live wrap reference; valid out-pointer.
        unsafe { *result = (*reference).data };
    }
    if remove {
        attachments.wrap.set(null_mut());
        // SAFETY: a live wrap reference.
        if unsafe { (*reference).runtime_owned } {
            // SAFETY: as above.
            unsafe { delete(env, reference) };
        } else {
            // SAFETY: as above: the addon keeps (and deletes) its reference.
            unsafe { (*reference).finalizer = None };
        }
    }
    env.ok()
}

/// `napi_unwrap`: the wrapped native object.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_unwrap(env: napi_env, js_object: napi_value, result: *mut *mut c_void) -> napi_status {
    unwrap(env, js_object, result, false)
}

/// `napi_remove_wrap`: the wrapped native object, now unwrapped and its finalizer cancelled.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_wrap(env: napi_env, js_object: napi_value, result: *mut *mut c_void) -> napi_status {
    unwrap(env, js_object, result, true)
}

/// `napi_add_finalizer`: `finalize_cb(env, finalize_data, finalize_hint)` once `js_object`
/// is collected; with `result`, the reference is the addon's.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_finalizer(
    env: napi_env,
    js_object: napi_value,
    finalize_data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_ref,
) -> napi_status {
    let env = env_not_in_gc!(env);
    if finalize_cb.is_none() {
        return env.set(status::INVALID_ARG);
    }
    let object = object_arg!(env, js_object);
    let finalizer = Finalizer::new(env, finalize_cb, finalize_data, finalize_hint);
    let reference = js!(env, attach_finalizer(env, object, finalizer, result.is_null()));
    if !result.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *result = reference };
    }
    env.ok()
}

/// `node_api_post_finalizer`: runs `finalize_cb` from the event loop, where it may call JS.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_post_finalizer(
    env: napi_env,
    finalize_cb: napi_finalize,
    finalize_data: *mut c_void,
    finalize_hint: *mut c_void,
) -> napi_status {
    let env = get_env!(env);
    let Some(finalizer) = Finalizer::new(env, finalize_cb, finalize_data, finalize_hint) else {
        return env.set(status::INVALID_ARG);
    };
    let task = crate::work::SendBox(Box::new(move |_: &mut VmThread| {
        // SAFETY: the env lives until teardown; posted finalizers run first.
        let env = unsafe { &mut *finalizer.env };
        call_into_module(env, |env| {
            // SAFETY: the addon's callback.
            unsafe { (finalizer.cb)(env, finalizer.data, finalizer.hint) };
        })
    }));
    js!(env, crate::work::post_local(env, task));
    env.ok()
}

/// `napi_type_tag_object`: tags `object` (`napi_invalid_arg` when already tagged).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_type_tag_object(env: napi_env, object: napi_value, type_tag: *const [u64; 2]) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, type_tag);
    let object = object_arg!(env, object);
    let attachments = js!(env, attachments(env, object, true)).expect("a heap object");
    if attachments.tag.get().is_some() {
        return env.set(status::INVALID_ARG);
    }
    // SAFETY: a readable tag.
    attachments.tag.set(Some(unsafe { *type_tag }));
    env.ok()
}

/// `napi_check_object_type_tag`: whether `object` carries `type_tag`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_check_object_type_tag(
    env: napi_env,
    object: napi_value,
    type_tag: *const [u64; 2],
    result: *mut bool,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, type_tag, result);
    let object = object_arg!(env, object);
    let tag = js!(env, attachments(env, object, false)).and_then(|attachments| attachments.tag.get());
    // SAFETY: a readable tag; valid out-pointer.
    unsafe { *result = tag == Some(*type_tag) };
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Externals.
// ---------------------------------------------------------------------------------------

/// The payload of a `napi_create_external` value.
pub(crate) struct External {
    data: *mut c_void,
}

// SAFETY: no GC edges; dropping frees nothing (the finalizer is an attachment).
unsafe impl NativeObject for External {}

/// The data of an external value.
pub(crate) fn external(value: Value) -> Option<*mut c_void> {
    native::get::<External>(&value).map(|external| external.data)
}

/// `napi_create_external`: an object (`typeof` "object", `napi_external` to Node-API)
/// holding `data`, finalized with `finalize_cb`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external(
    env: napi_env,
    data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let ty = js!(env, record_type(env.thread(), Root::ExternalType, "External", &[]));
    let external = js!(env, native::alloc(env.rt(), ty, External { data }));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, external) };
    if let Some(finalizer) = Finalizer::new(env, finalize_cb, data, finalize_hint) {
        js!(env, attach_finalizer(env, external, Some(finalizer), true));
    }
    env.ok()
}

/// `napi_get_value_external`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_external(env: napi_env, value: napi_value, result: *mut *mut c_void) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    let Some(data) = external(value) else { return env.set(status::INVALID_ARG) };
    // SAFETY: valid out-pointer.
    unsafe { *result = data };
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Instance data, external memory, cleanup hooks.
// ---------------------------------------------------------------------------------------

/// `napi_set_instance_data`: replaces the env's data (the earlier finalizer is not called).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_instance_data(
    env: napi_env,
    data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
) -> napi_status {
    let env = get_env!(env);
    env.instance_data = Some(Finalizer {
        env: ptr::from_mut(env),
        cb: finalize_cb.unwrap_or(no_finalizer),
        data,
        hint: finalize_hint,
    });
    env.ok()
}

/// The finalizer of instance data set without one.
unsafe extern "C" fn no_finalizer(_: napi_env, _: *mut c_void, _: *mut c_void) {}

/// `napi_get_instance_data`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_instance_data(env: napi_env, data: *mut *mut c_void) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, data);
    // SAFETY: valid out-pointer.
    unsafe { *data = env.instance_data.as_ref().map_or(null_mut(), |finalizer| finalizer.data) };
    env.ok()
}

/// `napi_adjust_external_memory`: the running total of memory addons report, charged to the
/// collector's budget.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_adjust_external_memory(env: napi_env, change_in_bytes: i64, adjusted_value: *mut i64) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, adjusted_value);
    let thread = env.thread();
    thread.external_memory = thread.external_memory.saturating_add(change_in_bytes).max(0);
    let heap = env.rt().heap_mut();
    if change_in_bytes > 0 {
        heap.note_external_alloc(change_in_bytes as usize);
    } else {
        heap.note_external_free(change_in_bytes.unsigned_abs() as usize);
    }
    // SAFETY: valid out-pointer.
    unsafe { *adjusted_value = thread.external_memory };
    env.ok()
}

/// An entry of the thread's cleanup list.
pub(crate) enum Cleanup {
    /// An env's teardown.
    Teardown(napi_env),
    /// `napi_add_env_cleanup_hook`.
    Hook { fun: unsafe extern "C" fn(*mut c_void), arg: *mut c_void },
    /// `napi_add_async_cleanup_hook`.
    Async(*mut AsyncCleanupHook),
}

/// `napi_async_cleanup_hook_handle`.
pub struct AsyncCleanupHook {
    env: napi_env,
    hook: unsafe extern "C" fn(*mut AsyncCleanupHook, *mut c_void),
    arg: *mut c_void,
}

/// `napi_add_env_cleanup_hook`: `fun(arg)` at exit, in reverse registration order; the same
/// pair twice is a fatal error.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_env_cleanup_hook(
    env: napi_env,
    fun: Option<unsafe extern "C" fn(*mut c_void)>,
    arg: *mut c_void,
) -> napi_status {
    let env = get_env!(env);
    let Some(fun) = fun else { return env.set(status::INVALID_ARG) };
    let thread = env.thread();
    let duplicate = thread.cleanup.iter().any(|entry| {
        matches!(entry, Cleanup::Hook { fun: other, arg: other_arg, .. }
            if core::ptr::fn_addr_eq(*other, fun) && *other_arg == arg)
    });
    if duplicate {
        crate::error::fatal("napi_add_env_cleanup_hook", "the same cleanup hook and argument were added twice");
    }
    thread.cleanup.push(Cleanup::Hook { fun, arg });
    env.ok()
}

/// `napi_remove_env_cleanup_hook` (a pair never added is ignored).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_env_cleanup_hook(
    env: napi_env,
    fun: Option<unsafe extern "C" fn(*mut c_void)>,
    arg: *mut c_void,
) -> napi_status {
    let env = get_env!(env);
    let Some(fun) = fun else { return env.set(status::INVALID_ARG) };
    let thread = env.thread();
    if let Some(index) = thread.cleanup.iter().rposition(|entry| {
        matches!(entry, Cleanup::Hook { fun: other, arg: other_arg, .. }
            if core::ptr::fn_addr_eq(*other, fun) && *other_arg == arg)
    }) {
        thread.cleanup.remove(index);
    }
    env.ok()
}

/// `napi_add_async_cleanup_hook`: `hook(handle, arg)` at exit; teardown waits until the
/// addon removes the handle.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_async_cleanup_hook(
    env: napi_env,
    hook: Option<unsafe extern "C" fn(*mut AsyncCleanupHook, *mut c_void)>,
    arg: *mut c_void,
    remove_handle: *mut *mut AsyncCleanupHook,
) -> napi_status {
    let env = get_env!(env);
    let Some(hook) = hook else { return env.set(status::INVALID_ARG) };
    let handle = Box::into_raw(Box::new(AsyncCleanupHook { env, hook, arg }));
    env.thread().cleanup.push(Cleanup::Async(handle));
    if !remove_handle.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *remove_handle = handle };
    }
    env.ok()
}

/// `napi_remove_async_cleanup_hook`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_async_cleanup_hook(remove_handle: *mut AsyncCleanupHook) -> napi_status {
    if remove_handle.is_null() {
        return status::INVALID_ARG;
    }
    // SAFETY: a live handle.
    let env = unsafe { &mut *(*remove_handle).env };
    let thread = env.thread();
    thread.cleanup.retain(|entry| !matches!(entry, Cleanup::Async(handle) if *handle == remove_handle));
    thread.started_async.retain(|&handle| handle != remove_handle);
    // SAFETY: made by `napi_add_async_cleanup_hook`, freed once here.
    drop(unsafe { Box::from_raw(remove_handle) });
    env.ok()
}

/// Runs the thread's cleanup at exit (registered with `VmThread::at_exit` when the thread
/// state was made).
pub(crate) fn teardown(vm: &mut VmThread) {
    let Some(thread) = existing_thread() else { return };
    let _ = vm;
    for &env in &thread.envs {
        // SAFETY: the thread's live envs.
        unsafe { (*env).can_run_js = false };
    }
    while let Some(entry) = thread.cleanup.pop() {
        match entry {
            Cleanup::Hook { fun, arg, .. } => {
                // SAFETY: the addon's hook.
                unsafe { fun(arg) };
            }
            Cleanup::Async(handle) => {
                // SAFETY: a live handle, removed by the addon (now or later).
                unsafe {
                    thread.started_async.push(handle);
                    ((*handle).hook)(handle, (*handle).arg);
                }
                crate::work::drain_until(thread, |thread| thread.started_async.is_empty());
            }
            Cleanup::Teardown(env) => {
                // SAFETY: a live env of the thread.
                teardown_env(unsafe { &mut *env });
            }
        }
    }
    thread.torn_down = true;
    crate::work::close_loop(thread);
    crate::env::free_thread(thread);
}

/// One env's teardown: its thread-safe functions close, the finalizers of the references
/// still alive run (newest first), then its instance data's.
fn teardown_env(env: &mut Env) {
    let env_ptr = ptr::from_mut(env);
    crate::work::close_env_tsfns(env);
    let thread = env.thread();
    let mine: Vec<(u64, napi_ref)> = thread
        .finalizing
        .iter()
        .rev()
        .filter(|(_, reference)| {
            // SAFETY: listed references are live.
            unsafe { (***reference).env == env_ptr }
        })
        .map(|(sequence, reference)| (*sequence, *reference))
        .collect();
    for (sequence, reference) in mine {
        if thread.finalizing.remove(&sequence).is_none() {
            continue;
        }
        // SAFETY: listed until just now, so live.
        let this = unsafe { &mut *reference };
        this.sequence = 0;
        if let Some(finalizer) = this.finalizer.take()
            && finalizer.run().is_err()
        {
            env.rt().clear_exception();
        }
    }
    if let Some(finalizer) = env.instance_data.take()
        && finalizer.run().is_err()
    {
        env.rt().clear_exception();
    }
}

/// The finalizing references of a thread by creation sequence, and other lifetime state.
pub(crate) type Finalizing = BTreeMap<u64, napi_ref>;

//! Envs, handles and the status/exception discipline every Node-API function follows.
//!
//! Each JS thread that loads an addon has a [`NapiThread`]: the handle arena, the envs it
//! created, the rooted helpers of `internal:napi` and the libuv loop (`work`). A `napi_env`
//! is a boxed [`Env`] per loaded module (Node creates one per module and realm), alive until
//! the thread's teardown at exit.
//!
//! A `napi_value` points at a slot of the arena: boxed chunks of `Value`s, each a root range
//! of the thread, so the collector sees every live handle and never moves it. Handle scopes
//! are marks in the arena; closing one clears its slots. Every call from JS into C (a
//! function, a finalizer, a loop callback) opens a scope and closes it after.
//!
//! As in Node, a function either succeeds (clearing the last error) or returns a status it
//! also records for `napi_get_last_error_info`; a JS exception thrown under it becomes the
//! env's pending exception (`napi_pending_exception`), which the functions that may run JS
//! then refuse to run past, and which is thrown into JS when the C callback returns.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::{self, null_mut};
use std::cell::Cell;
use std::ffi::CString;

use abi::RootRange;
use abi::Value;
use objects::{PyResult, Rt};
use vm::VmThread;
use vm::js_runtime::napi_api;

use crate::status;

/// A `napi_status`.
pub type napi_status = c_int;
/// A `napi_env`: the [`Env`] of one loaded module.
pub type napi_env = *mut Env;
/// A `napi_value`: a slot of the thread's handle arena.
pub type napi_value = *mut Value;
/// `napi_callback`.
pub type napi_callback = Option<unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value>;
/// `napi_finalize` (also `node_api_basic_finalize`).
pub type napi_finalize = Option<unsafe extern "C" fn(napi_env, *mut c_void, *mut c_void)>;
/// `napi_callback_info`: a [`CallbackInfo`].
pub type napi_callback_info = *mut CallbackInfo;
/// `napi_handle_scope` / `napi_escapable_handle_scope`: the scope's depth plus one.
pub type napi_handle_scope = *mut c_void;

/// `napi_extended_error_info`.
#[repr(C)]
pub struct ExtendedErrorInfo {
    /// The message of `error_code` (set by `napi_get_last_error_info`).
    pub error_message: *const c_char,
    /// Always null.
    pub engine_reserved: *mut c_void,
    /// Always 0.
    pub engine_error_code: u32,
    /// The status of the last call.
    pub error_code: napi_status,
}

/// Node's messages for each status (`js_native_api_v8.cc`).
static MESSAGES: [Option<&CStr>; 24] = [
    None,
    Some(c"Invalid argument"),
    Some(c"An object was expected"),
    Some(c"A string was expected"),
    Some(c"A string or symbol was expected"),
    Some(c"A function was expected"),
    Some(c"A number was expected"),
    Some(c"A boolean was expected"),
    Some(c"An array was expected"),
    Some(c"Unknown failure"),
    Some(c"An exception is pending"),
    Some(c"The async work item was cancelled"),
    Some(c"napi_escape_handle already called on scope"),
    Some(c"Invalid handle scope usage"),
    Some(c"Invalid callback scope usage"),
    Some(c"Thread-safe function queue is full"),
    Some(c"Thread-safe function handle is closing"),
    Some(c"A bigint was expected"),
    Some(c"A date was expected"),
    Some(c"An arraybuffer was expected"),
    Some(c"A detachable arraybuffer was expected"),
    Some(c"Main thread would deadlock"),
    Some(c"External buffers are not allowed"),
    Some(c"Cannot run JavaScript"),
];

/// What a C callback sees of its call (`napi_get_cb_info`, `napi_get_new_target`).
pub struct CallbackInfo {
    /// The receiver.
    pub(crate) this: napi_value,
    /// The first argument's slot; the arguments are contiguous.
    pub(crate) argv: napi_value,
    /// The argument count.
    pub(crate) argc: usize,
    /// `new.target`, null for a plain call.
    pub(crate) new_target: napi_value,
    /// The function's `data`.
    pub(crate) data: *mut c_void,
}

/// One loaded module's env.
pub struct Env {
    pub(crate) thread: *mut NapiThread,
    /// The module's Node-API version (`node_api_module_get_api_version_v1`, 8 without it).
    pub(crate) version: i32,
    /// `node_api_get_module_file_name`: the `file://` URL of the module.
    pub(crate) filename: CString,
    pub(crate) last_error: ExtendedErrorInfo,
    /// The pending exception (when `has_pending`), rooted by `roots`.
    pending: Value,
    has_pending: bool,
    roots: RootRange,
    /// `napi_set_instance_data`.
    pub(crate) instance_data: Option<crate::lifetime::Finalizer>,
    /// Set while a finalizer of an experimental module runs: calls that may touch the GC
    /// state abort, as in Node.
    pub(crate) in_gc_finalizer: bool,
    /// Cleared at teardown: JS can no longer run.
    pub(crate) can_run_js: bool,
    /// Callback scopes opened and not closed (`napi_open_callback_scope`).
    pub(crate) open_callback_scopes: usize,
    /// Handle scopes the module opened and did not close.
    pub(crate) open_handle_scopes: usize,
}

impl Env {
    fn new(thread: *mut NapiThread, version: i32, filename: CString) -> Box<Self> {
        let mut env = Box::new(Self {
            thread,
            version,
            filename,
            last_error: ExtendedErrorInfo {
                error_message: ptr::null(),
                engine_reserved: null_mut(),
                engine_error_code: 0,
                error_code: status::OK,
            },
            pending: Value::UNDEFINED,
            has_pending: false,
            roots: RootRange::new(ptr::null(), 0),
            instance_data: None,
            in_gc_finalizer: false,
            can_run_js: true,
            open_callback_scopes: 0,
            open_handle_scopes: 0,
        });
        let pending = &raw const env.pending;
        env.roots.set(pending, 1);
        // SAFETY: the box never moves; the range is unlinked in `Drop`.
        unsafe { (*thread).vm().rt.th.link_roots(&raw mut env.roots) };
        env
    }

    /// The thread state this env belongs to.
    pub(crate) fn thread<'a>(&self) -> &'a mut NapiThread {
        // SAFETY: an env lives no longer than its thread's state, used only on that thread.
        unsafe { &mut *self.thread }
    }

    /// The VM thread this env runs on.
    pub(crate) fn vm<'a>(&self) -> &'a mut VmThread {
        self.thread().vm()
    }

    /// The runtime of this env's thread.
    pub(crate) fn rt<'a>(&self) -> &'a mut Rt {
        &mut self.vm().rt
    }

    /// A handle for `value` in the current scope.
    pub(crate) fn push(&self, value: Value) -> napi_value {
        self.thread().handles.push(self.rt(), value)
    }

    /// Stores a handle for `value` into `*result`.
    ///
    /// # Safety
    /// `result` is a valid out-pointer.
    pub(crate) unsafe fn put(&self, result: *mut napi_value, value: Value) {
        // SAFETY: caller contract.
        unsafe { *result = self.push(value) };
    }

    /// Records `code` as the last error and returns it.
    pub(crate) fn set(&mut self, code: napi_status) -> napi_status {
        self.last_error.error_code = code;
        self.last_error.engine_error_code = 0;
        self.last_error.engine_reserved = null_mut();
        code
    }

    /// Clears the last error: `napi_ok`.
    pub(crate) fn ok(&mut self) -> napi_status {
        self.set(status::OK)
    }

    /// `napi_pending_exception` after a JS operation failed: its exception becomes the env's
    /// pending one.
    pub(crate) fn caught(&mut self) -> napi_status {
        let thrown = napi_api::take_thrown(self.rt());
        self.set_pending(thrown);
        self.set(status::PENDING_EXCEPTION)
    }

    /// The status of a JS operation's result.
    pub(crate) fn status<T>(&mut self, result: PyResult<T>) -> Result<T, napi_status> {
        result.map_err(|_| self.caught())
    }

    /// Makes `value` the pending exception (replacing one already pending).
    pub(crate) fn set_pending(&mut self, value: Value) {
        self.pending = value;
        self.has_pending = true;
    }

    /// Whether an exception is pending.
    pub(crate) const fn has_pending(&self) -> bool {
        self.has_pending
    }

    /// Takes the pending exception.
    pub(crate) fn take_pending(&mut self) -> Option<Value> {
        if !self.has_pending {
            return None;
        }
        self.has_pending = false;
        Some(core::mem::replace(&mut self.pending, Value::UNDEFINED))
    }

    /// Node's `CheckGCAccess`: a call that may affect the GC state from a finalizer that
    /// runs during collection (an experimental module's) is a fatal error.
    pub(crate) fn check_gc_access(&self) {
        if self.in_gc_finalizer {
            crate::error::fatal(
                "napi_env",
                "Finalizer is calling a function that may affect GC state.\n\
                 A finalizer called during garbage collection may only call basic Node-API \
                 functions; others must be deferred with node_api_post_finalizer.",
            );
        }
    }

    /// Node's `NAPI_PREAMBLE` for a function that may run JS: refuses to run past a pending
    /// exception or after teardown, then clears the last error.
    pub(crate) fn preamble(&mut self) -> Result<(), napi_status> {
        self.check_gc_access();
        if self.has_pending {
            return Err(self.set(status::PENDING_EXCEPTION));
        }
        if !self.can_run_js {
            let code = if self.version >= 10 { status::CANNOT_RUN_JS } else { status::PENDING_EXCEPTION };
            return Err(self.set(code));
        }
        self.ok();
        Ok(())
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // SAFETY: linked in `new`, on this thread.
        unsafe { self.vm().rt.th.unlink_roots(&raw mut self.roots) };
    }
}

/// `napi_env` → `&mut Env`, or `napi_invalid_arg` for null.
macro_rules! get_env {
    ($env:expr) => {{
        let env: $crate::env::napi_env = $env;
        if env.is_null() {
            return $crate::status::INVALID_ARG;
        }
        // SAFETY: a non-null env is one this crate handed out, used on its thread.
        unsafe { &mut *env }
    }};
}
pub(crate) use get_env;

/// `CHECK_ENV_NOT_IN_GC`.
macro_rules! env_not_in_gc {
    ($env:expr) => {{
        let env = $crate::env::get_env!($env);
        env.check_gc_access();
        env
    }};
}
pub(crate) use env_not_in_gc;

/// `NAPI_PREAMBLE`.
macro_rules! preamble {
    ($env:expr) => {{
        let env = $crate::env::get_env!($env);
        if let Err(code) = env.preamble() {
            return code;
        }
        env
    }};
}
pub(crate) use preamble;

/// `CHECK_ARG`: `napi_invalid_arg` for a null pointer.
macro_rules! check_arg {
    ($env:expr, $($arg:expr),+) => {
        $(if $arg.is_null() {
            return $env.set($crate::status::INVALID_ARG);
        })+
    };
}
pub(crate) use check_arg;

/// Evaluates a JS operation; a throw becomes the pending exception and the function returns
/// `napi_pending_exception`.
macro_rules! js {
    ($env:expr, $op:expr) => {
        match $op {
            Ok(value) => value,
            Err(_) => return $env.caught(),
        }
    };
}
pub(crate) use js;

/// The value of a handle, `napi_invalid_arg` for null.
macro_rules! value {
    ($env:expr, $handle:expr) => {{
        let handle: $crate::env::napi_value = $handle;
        if handle.is_null() {
            return $env.set($crate::status::INVALID_ARG);
        }
        // SAFETY: a non-null napi_value is a live handle slot of this thread.
        unsafe { *handle }
    }};
}
pub(crate) use value;

// ---------------------------------------------------------------------------------------
// The handle arena.
// ---------------------------------------------------------------------------------------

/// Slots per arena chunk (a call with more arguments gets a chunk of its own size).
const CHUNK: usize = 1024;

/// A boxed run of handle slots, rooted for the life of the thread state.
struct Chunk {
    slots: Box<[Value]>,
    range: RootRange,
}

/// One open handle scope: the arena position it opened at and, for an escapable scope, the
/// parent-scope slot it escapes into.
struct Scope {
    chunk: usize,
    index: usize,
    escape: Option<napi_value>,
    escaped: bool,
}

/// The handle arena of a thread: chunks filled in order, `(chunk, index)` the next free slot
/// (a contiguous run that does not fit the current chunk starts the next one).
pub(crate) struct Handles {
    chunks: Vec<Box<Chunk>>,
    chunk: usize,
    index: usize,
    scopes: Vec<Scope>,
}

impl Handles {
    const fn new() -> Self {
        Self { chunks: Vec::new(), chunk: 0, index: 0, scopes: Vec::new() }
    }

    /// Makes room for `count` contiguous slots at `(chunk, index)`.
    fn reserve(&mut self, rt: &mut Rt, count: usize) {
        loop {
            if self.chunk == self.chunks.len() {
                let mut chunk = Box::new(Chunk {
                    slots: vec![Value::UNDEFINED; CHUNK.max(count)].into_boxed_slice(),
                    range: RootRange::new(ptr::null(), 0),
                });
                chunk.range.set(chunk.slots.as_ptr(), chunk.slots.len());
                // SAFETY: the boxed chunk and its slots never move; unlinked at teardown.
                unsafe { rt.th.link_roots(&raw mut chunk.range) };
                self.chunks.push(chunk);
            }
            if self.chunks[self.chunk].slots.len() - self.index >= count {
                return;
            }
            self.chunk += 1;
            self.index = 0;
        }
    }

    /// A slot holding `value`.
    pub(crate) fn push(&mut self, rt: &mut Rt, value: Value) -> napi_value {
        self.reserve(rt, 1);
        let slot = &raw mut self.chunks[self.chunk].slots[self.index];
        self.index += 1;
        // SAFETY: the slot is in bounds and rooted.
        unsafe { slot.write(value) };
        slot
    }

    /// Contiguous slots holding `values`; the first one's address.
    pub(crate) fn push_all(&mut self, rt: &mut Rt, values: &[Value]) -> napi_value {
        self.reserve(rt, values.len().max(1));
        let chunk = &mut self.chunks[self.chunk];
        chunk.slots[self.index..self.index + values.len()].copy_from_slice(values);
        let first = &raw mut chunk.slots[self.index];
        self.index += values.len();
        first
    }

    /// Opens a scope; its id (depth, from 1).
    pub(crate) fn open(&mut self, rt: &mut Rt, escapable: bool) -> usize {
        let escape = escapable.then(|| self.push(rt, Value::UNDEFINED));
        self.scopes.push(Scope { chunk: self.chunk, index: self.index, escape, escaped: false });
        self.scopes.len()
    }

    /// The innermost scope's id (0: none).
    pub(crate) fn depth(&self) -> usize {
        self.scopes.len()
    }

    /// Closes the innermost scope, clearing its slots.
    pub(crate) fn close(&mut self) {
        let Some(Scope { chunk, index, .. }) = self.scopes.pop() else { return };
        let (mut c, mut i) = (chunk, index);
        while c < self.chunk || (c == self.chunk && i < self.index) {
            if i == self.chunks[c].slots.len() {
                c += 1;
                i = 0;
                continue;
            }
            self.chunks[c].slots[i] = Value::UNDEFINED;
            i += 1;
        }
        self.chunk = chunk;
        self.index = index;
    }

    /// Escapes `value` from the innermost scope (escapable) into its reserved slot.
    pub(crate) fn escape(&mut self, value: Value) -> Result<napi_value, napi_status> {
        let Some(scope) = self.scopes.last_mut() else {
            return Err(status::INVALID_ARG);
        };
        let Some(slot) = scope.escape else { return Err(status::INVALID_ARG) };
        if scope.escaped {
            return Err(status::ESCAPE_CALLED_TWICE);
        }
        scope.escaped = true;
        // SAFETY: the reserved slot belongs to the enclosing scope, still open.
        unsafe { slot.write(value) };
        Ok(slot)
    }

    /// Unlinks every chunk (thread teardown).
    fn unlink(&mut self, rt: &mut Rt) {
        for chunk in &mut self.chunks {
            // SAFETY: linked when the chunk was made.
            unsafe { rt.th.unlink_roots(&raw mut chunk.range) };
        }
        self.chunks.clear();
    }
}

// ---------------------------------------------------------------------------------------
// Thread state.
// ---------------------------------------------------------------------------------------

thread_local! {
    static THREAD: Cell<*mut NapiThread> = const { Cell::new(null_mut()) };
}

/// The rooted values of a thread state.
#[repr(usize)]
#[derive(Clone, Copy)]
pub(crate) enum Root {
    /// The native function JS wrappers call (`call_trampoline`).
    Trampoline,
    /// `internal:napi`'s `makeFunction`.
    MakeFunction,
    /// `internal:napi`'s `defineProperty`.
    DefineProperty,
    /// The weak table of objects to their attachments (`lifetime`).
    Attachments,
    /// The weak-reference registry (`lifetime`).
    WeakRefs,
    /// The `napi.Callback` type.
    CallbackType,
    /// The `napi.External` type.
    ExternalType,
    /// The `napi.Attachments` type.
    AttachmentsType,
    /// The `napi.WeakRefs` type.
    WeakRefsType,
}

const ROOTS: usize = 9;

/// The Node-API state of one JS thread.
pub struct NapiThread {
    vm: *mut VmThread,
    pub(crate) handles: Handles,
    /// Every env of the thread, in creation order (freed at teardown).
    pub(crate) envs: Vec<*mut Env>,
    ffi_env: napi_env,
    roots: Box<[Value; ROOTS]>,
    root_range: RootRange,
    /// Cleanup hooks and env teardowns, run in reverse order at exit (`lifetime`).
    pub(crate) cleanup: Vec<crate::lifetime::Cleanup>,
    /// Set once teardown ran.
    pub(crate) torn_down: bool,
    /// The references with finalizers, by creation sequence (`lifetime`).
    pub(crate) finalizing: crate::lifetime::Finalizing,
    /// The last finalizing reference's sequence number.
    pub(crate) sequence: u64,
    /// `napi_adjust_external_memory`'s running total.
    pub(crate) external_memory: i64,
    /// Async cleanup hooks called at teardown and not removed yet.
    pub(crate) started_async: Vec<*mut crate::lifetime::AsyncCleanupHook>,
    /// The libuv loop and thread-safe functions of this thread (`work`).
    pub(crate) work: crate::work::ThreadWork,
}

impl NapiThread {
    /// The VM thread.
    pub(crate) fn vm<'a>(&self) -> &'a mut VmThread {
        // SAFETY: the VM thread outlives this state (torn down at its exit) and stays at a
        // stable address in its registered block.
        unsafe { &mut *self.vm }
    }

    /// A rooted value.
    pub(crate) fn root(&self, root: Root) -> Value {
        self.roots[root as usize]
    }

    /// Stores a rooted value.
    pub(crate) fn set_root(&mut self, root: Root, value: Value) {
        self.roots[root as usize] = value;
    }

    /// A new env for a module of Node-API `version` at `filename` (a `file://` URL).
    pub(crate) fn new_env(&mut self, version: i32, filename: CString) -> napi_env {
        let env = Box::into_raw(Env::new(self, version, filename));
        self.envs.push(env);
        self.cleanup.push(crate::lifetime::Cleanup::Teardown(env));
        env
    }

    /// The env of `bun:ffi` calls on this thread.
    pub(crate) fn ffi_env(&mut self) -> napi_env {
        if self.ffi_env.is_null() {
            self.ffi_env = self.new_env(crate::NAPI_VERSION as i32, CString::default());
        }
        self.ffi_env
    }
}

/// This thread's Node-API state, made on first use (with the exit-time teardown and the loop
/// driver registered).
pub fn thread_state(vm: &mut VmThread) -> &'static mut NapiThread {
    let current = THREAD.with(Cell::get);
    if !current.is_null() {
        // SAFETY: made below for this thread; freed only at teardown, which clears the cell.
        return unsafe { &mut *current };
    }
    let mut state = Box::new(NapiThread {
        vm: ptr::from_mut(vm),
        handles: Handles::new(),
        envs: Vec::new(),
        ffi_env: null_mut(),
        roots: Box::new([Value::UNDEFINED; ROOTS]),
        root_range: RootRange::new(ptr::null(), 0),
        cleanup: Vec::new(),
        torn_down: false,
        finalizing: crate::lifetime::Finalizing::new(),
        sequence: 0,
        external_memory: 0,
        started_async: Vec::new(),
        work: crate::work::ThreadWork::default(),
    });
    let roots = state.roots.as_ptr();
    state.root_range.set(roots, ROOTS);
    // SAFETY: the box never moves; unlinked at teardown.
    unsafe { vm.rt.th.link_roots(&raw mut state.root_range) };
    let state = Box::into_raw(state);
    THREAD.with(|cell| cell.set(state));
    vm.at_exit(crate::lifetime::teardown);
    // SAFETY: just made.
    unsafe { &mut *state }
}

/// This thread's state if it exists.
pub(crate) fn existing_thread() -> Option<&'static mut NapiThread> {
    let current = THREAD.with(Cell::get);
    // SAFETY: as in `thread_state`.
    (!current.is_null()).then(|| unsafe { &mut *current })
}

/// Frees this thread's state after its teardown.
pub(crate) fn free_thread(state: &mut NapiThread) {
    let rt = &mut state.vm().rt;
    state.handles.unlink(rt);
    // SAFETY: linked in `thread_state`.
    unsafe { rt.th.unlink_roots(&raw mut state.root_range) };
    for env in state.envs.drain(..) {
        // SAFETY: every env was boxed by `new_env` and is freed once, here.
        drop(unsafe { Box::from_raw(env) });
    }
    THREAD.with(|cell| {
        let raw = cell.replace(null_mut());
        // SAFETY: the box made by `thread_state`.
        drop(unsafe { Box::from_raw(raw) });
    });
}

// ---------------------------------------------------------------------------------------
// Scopes and callbacks.
// ---------------------------------------------------------------------------------------

/// A handle scope held across a call into C, closed on drop.
pub(crate) struct HandleScope {
    thread: *mut NapiThread,
    depth: usize,
}

impl HandleScope {
    /// Opens a scope on `env`'s thread.
    pub(crate) fn open(env: &Env) -> Self {
        let thread = env.thread();
        let depth = thread.handles.open(env.rt(), false);
        Self { thread, depth }
    }
}

impl Drop for HandleScope {
    fn drop(&mut self) {
        // SAFETY: the thread state outlives every call into C on it.
        let handles = unsafe { &mut (*self.thread).handles };
        while handles.depth() >= self.depth {
            handles.close();
        }
    }
}

/// Calls the C callback `cb` as JS calls a Node-API function: a handle scope around it, the
/// receiver, arguments and `new.target` as handles, its result (`undefined` for null), and
/// the env's pending exception thrown into JS.
///
/// # Errors
/// The pending exception the callback left.
pub(crate) fn invoke(
    env: &mut Env,
    cb: unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value,
    data: *mut c_void,
    this: Value,
    args: &[Value],
    new_target: Option<Value>,
) -> PyResult<Value> {
    let scope = HandleScope::open(env);
    let thread = env.thread();
    let this = thread.handles.push(env.rt(), this);
    let argv = thread.handles.push_all(env.rt(), args);
    let new_target = new_target.map_or(null_mut(), |target| thread.handles.push(env.rt(), target));
    let mut info = CallbackInfo { this, argv, argc: args.len(), new_target, data };
    thread.work.depth += 1;
    // SAFETY: the addon's callback, with a live env and info.
    let result = unsafe { cb(env, &raw mut info) };
    thread.work.depth -= 1;
    let value = if result.is_null() { Value::UNDEFINED } else {
        // SAFETY: a returned napi_value is a live handle (this scope or an outer one).
        unsafe { *result }
    };
    drop(scope);
    if let Some(exception) = env.take_pending() {
        return Err(napi_api::throw(env.rt(), exception));
    }
    Ok(value)
}

/// Runs `f` (a call into C outside any JS frame: a finalizer, a loop callback) in a handle
/// scope; an exception it leaves pending is an uncaught exception, as Node's
/// `CallbackIntoModule` reports it.
///
/// # Errors
/// Uncatchable exceptions of the report.
pub(crate) fn call_into_module(env: &mut Env, f: impl FnOnce(&mut Env)) -> PyResult<()> {
    let scope = HandleScope::open(env);
    f(env);
    drop(scope);
    if let Some(exception) = env.take_pending() {
        return napi_api::report_uncaught(env.vm(), exception);
    }
    Ok(())
}

/// [`vm::js_runtime::NapiHooks::open_scope`].
pub(crate) fn open_scope_raw(env: napi_env) -> *mut c_void {
    // SAFETY: an env of this thread.
    let env = unsafe { &mut *env };
    env.thread().handles.open(env.rt(), false) as *mut c_void
}

/// [`vm::js_runtime::NapiHooks::close_scope`].
pub(crate) fn close_scope_raw(env: napi_env, scope: *mut c_void) {
    // SAFETY: an env of this thread.
    let handles = unsafe { &mut (*env).thread().handles };
    while handles.depth() >= scope as usize && handles.depth() > 0 {
        handles.close();
    }
}

/// [`vm::js_runtime::NapiHooks::throw_pending`].
pub(crate) fn throw_pending(vm: &mut VmThread, env: napi_env) -> bool {
    // SAFETY: an env of this thread.
    let env = unsafe { &mut *env };
    match env.take_pending() {
        Some(exception) => {
            // Left pending on purpose: `true` tells the caller to raise it.
            let _ = napi_api::throw(&mut vm.rt, exception);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------------------
// Exported: last error, scopes, callback info.
// ---------------------------------------------------------------------------------------

/// `napi_get_last_error_info`: the env's record, with the message of its status.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_last_error_info(
    env: napi_env,
    result: *mut *const ExtendedErrorInfo,
) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    let code = env.last_error.error_code.clamp(0, status::LAST);
    env.last_error.error_message = MESSAGES[code as usize].map_or(ptr::null(), CStr::as_ptr);
    if code == status::OK {
        env.ok();
    }
    // SAFETY: valid out-pointer.
    unsafe { *result = &raw const env.last_error };
    status::OK
}

/// `napi_open_handle_scope`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_handle_scope(env: napi_env, result: *mut napi_handle_scope) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let depth = env.thread().handles.open(env.rt(), false);
    env.open_handle_scopes += 1;
    // SAFETY: valid out-pointer.
    unsafe { *result = depth as napi_handle_scope };
    env.ok()
}

/// `napi_close_handle_scope`: closes the innermost scope (`napi_handle_scope_mismatch` when
/// `scope` is not it).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_handle_scope(env: napi_env, scope: napi_handle_scope) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, scope);
    close_scope(env, scope)
}

fn close_scope(env: &mut Env, scope: napi_handle_scope) -> napi_status {
    if env.open_handle_scopes == 0 || env.thread().handles.depth() != scope as usize {
        return env.set(status::HANDLE_SCOPE_MISMATCH);
    }
    env.open_handle_scopes -= 1;
    env.thread().handles.close();
    env.ok()
}

/// `napi_open_escapable_handle_scope`: a scope with one slot reserved in its parent.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_escapable_handle_scope(
    env: napi_env,
    result: *mut napi_handle_scope,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let depth = env.thread().handles.open(env.rt(), true);
    env.open_handle_scopes += 1;
    // SAFETY: valid out-pointer.
    unsafe { *result = depth as napi_handle_scope };
    env.ok()
}

/// `napi_close_escapable_handle_scope`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_escapable_handle_scope(
    env: napi_env,
    scope: napi_handle_scope,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, scope);
    close_scope(env, scope)
}

/// `napi_escape_handle`: `escapee`'s value in the slot `scope` reserved in its parent
/// (`napi_escape_called_twice` the second time).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_escape_handle(
    env: napi_env,
    scope: napi_handle_scope,
    escapee: napi_value,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, scope, result);
    let value = value!(env, escapee);
    if env.thread().handles.depth() != scope as usize {
        return env.set(status::INVALID_ARG);
    }
    match env.thread().handles.escape(value) {
        Ok(slot) => {
            // SAFETY: valid out-pointer.
            unsafe { *result = slot };
            env.ok()
        }
        Err(code) => env.set(code),
    }
}

/// `napi_get_cb_info`: up to `*argc` arguments (the rest of `argv` `undefined`), the actual
/// count, the receiver and the function's data.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_cb_info(
    env: napi_env,
    cbinfo: napi_callback_info,
    argc: *mut usize,
    argv: *mut napi_value,
    this_arg: *mut napi_value,
    data: *mut *mut c_void,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, cbinfo);
    // SAFETY: a callback info this crate passed to the running callback.
    let info = unsafe { &*cbinfo };
    if !argv.is_null() {
        check_arg!(env, argc);
        // SAFETY: valid in/out pointers per the contract.
        let wanted = unsafe { *argc };
        let copied = wanted.min(info.argc);
        for index in 0..copied {
            // SAFETY: `index < info.argc` and `index < *argc`.
            unsafe { *argv.add(index) = info.argv.add(index) };
        }
        if copied < wanted {
            let undefined = env.push(Value::UNDEFINED);
            for index in copied..wanted {
                // SAFETY: `index < *argc`.
                unsafe { *argv.add(index) = undefined };
            }
        }
    }
    if !argc.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *argc = info.argc };
    }
    if !this_arg.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *this_arg = info.this };
    }
    if !data.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *data = info.data };
    }
    env.ok()
}

/// `napi_get_new_target`: `new.target`, or null for a plain call.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_new_target(
    env: napi_env,
    cbinfo: napi_callback_info,
    result: *mut napi_value,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, cbinfo, result);
    // SAFETY: a callback info of the running callback; valid out-pointer.
    unsafe { *result = (*cbinfo).new_target };
    env.ok()
}

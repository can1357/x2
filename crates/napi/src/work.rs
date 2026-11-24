//! The event loop side: the libuv loop of each JS thread, async work, thread-safe
//! functions, callback scopes and async contexts.
//!
//! Every JS thread that loads an addon has a libuv loop: the default loop on the main
//! thread, as `uv_default_loop()` and `napi_get_uv_event_loop` return in Node, a loop of its
//! own on other threads. The JS host drives it (`napi_api::LoopDriver`): its backend
//! descriptor joins the host's poll, its next timer bounds the host's wait, its live handles
//! keep the program running, and it runs without blocking once per host turn. Async work is
//! `uv_queue_work` on that loop (libuv's pool, sized by `UV_THREADPOOL_SIZE`), and each
//! thread-safe function is a `uv_async_t` on it, as in Node's `node_api.cc`, so referencing,
//! closing and finalization follow libuv's rules.

use core::ffi::{c_int, c_void};
use core::ptr::{self, null_mut};
use std::collections::VecDeque;
use std::os::fd::RawFd;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use abi::{RootRange, Value};
use libuv_sys2 as uv;
use objects::PyResult;
use vm::VmThread;
use vm::js_runtime::napi_api::{self, LoopDriver};

use crate::env::{Env, NapiThread, call_into_module, check_arg, get_env, env_not_in_gc, existing_thread, js, napi_env, napi_finalize, napi_status, napi_value, thread_state};
use crate::lifetime::Finalizer;
use crate::status;

/// A task for the thread's remote queue, built from non-`Send` Node-API state that only the
/// owning thread touches.
pub(crate) struct SendBox(pub(crate) Box<dyn FnOnce(&mut VmThread) -> PyResult<()>>);

// SAFETY: a `SendBox` is posted by its owning thread to its own queue and run there.
unsafe impl Send for SendBox {}

impl SendBox {
    /// Runs the task (the whole box moves into the posted closure, which is `Send`).
    fn run(self, vm: &mut VmThread) -> PyResult<()> {
        (self.0)(vm)
    }
}

/// Runs `task` from this thread's event loop (a later host turn).
pub(crate) fn post_local(env: &Env, task: SendBox) -> PyResult<()> {
    let remote = napi_api::remote(env.vm())?;
    remote.post(Box::new(move |vm| task.run(vm)));
    Ok(())
}

/// The loop state of a thread.
#[derive(Default)]
pub(crate) struct ThreadWork {
    /// The thread's loop, null until first used.
    loop_: Option<ptr::NonNull<uv::uv_loop_t>>,
    /// Whether `loop_` is owned (a worker thread's) rather than libuv's default loop.
    owned: bool,
    /// Thread-safe functions not yet finalized.
    tsfns: Vec<*mut Tsfn>,
    /// Calls from JS into C currently on the stack (callback scopes close at depth 0).
    pub(crate) depth: usize,
}

/// This thread's libuv loop, made (and handed to the host to drive) on first use.
pub(crate) fn thread_loop(thread: &mut NapiThread) -> PyResult<*mut uv::uv_loop_t> {
    if let Some(loop_) = thread.work.loop_ {
        return Ok(loop_.as_ptr());
    }
    let vm = thread.vm();
    let (loop_, owned) = if vm.is_main_thread() {
        // SAFETY: libuv's process-wide default loop.
        (unsafe { uv::uv_default_loop() }, false)
    } else {
        let raw = Box::into_raw(Box::<uv::uv_loop_t>::new_uninit()).cast::<uv::uv_loop_t>();
        // SAFETY: writable storage for a loop that never moves.
        if unsafe { uv::uv_loop_init(raw) } < 0 {
            return Err(vm.rt.raise(objects::Exc::OSError, "uv_loop_init failed"));
        }
        (raw, true)
    };
    let Some(loop_) = ptr::NonNull::new(loop_) else {
        return Err(vm.rt.raise(objects::Exc::OSError, "libuv has no default loop"));
    };
    thread.work.loop_ = Some(loop_);
    thread.work.owned = owned;
    napi_api::set_loop_driver(vm, &DRIVER)?;
    Ok(loop_.as_ptr())
}

/// The calling thread's loop, if it has one.
fn current_loop() -> Option<*mut uv::uv_loop_t> {
    existing_thread().and_then(|thread| thread.work.loop_).map(ptr::NonNull::as_ptr)
}

static DRIVER: LoopDriver = LoopDriver {
    fd: || current_loop().map_or(-1, |loop_| {
        // SAFETY: the thread's live loop.
        unsafe { uv::uv_backend_fd(loop_) as RawFd }
    }),
    // SAFETY: current_loop returns the calling thread's initialized loop.
    timeout: || unsafe { backend_timeout(current_loop()?) },
    alive: || current_loop().is_some_and(|loop_| {
        // SAFETY: as above.
        unsafe { uv::uv_loop_alive(loop_) != 0 }
    }),
    run: run_loop,
};

/// libuv returns zero both for runnable work and for a loop that `uv_run` would
/// immediately leave. Only the former is a deadline for the embedding JS host.
///
/// # Safety
/// `loop_` is initialized and owned by the calling thread.
unsafe fn backend_timeout(loop_: *mut uv::uv_loop_t) -> Option<Duration> {
    // SAFETY: caller owns the live loop throughout the queries.
    let millis = unsafe {
        if uv::uv_loop_alive(loop_) == 0 {
            return None;
        }
        uv::uv_update_time(loop_);
        uv::uv_backend_timeout(loop_)
    };
    u64::try_from(millis).ok().map(Duration::from_millis)
}

#[cfg(test)]
mod tests {
    use super::{Duration, backend_timeout, uv};

    #[test]
    fn inactive_loop_has_no_host_deadline_but_closing_handles_do() {
        let mut timer = Box::<uv::uv_timer_t>::new_uninit();
        // SAFETY: this test owns the loop and keeps the initialized timer's storage
        // alive through its close callback phase. No other thread accesses the loop.
        unsafe {
            let loop_ = uv::uv_loop_new();
            assert!(!loop_.is_null());
            assert_eq!(backend_timeout(loop_), None);
            assert_eq!(uv::uv_timer_init(loop_, timer.as_mut_ptr()), 0);
            uv::uv_close(timer.as_mut_ptr().cast(), None);
            assert_eq!(backend_timeout(loop_), Some(Duration::ZERO));
            uv::uv_run(loop_, uv::uv_run_mode_UV_RUN_NOWAIT);
            assert_eq!(backend_timeout(loop_), None);
            uv::uv_loop_delete(loop_);
        }
    }
}

/// One non-blocking turn of the thread's loop, in a handle scope.
fn run_loop(vm: &mut VmThread) -> PyResult<()> {
    let Some(loop_) = current_loop() else { return Ok(()) };
    let thread = thread_state(vm);
    let depth = thread.handles.open(&mut vm.rt, false);
    // SAFETY: the thread's live loop, run on its thread, never re-entered (the host guards).
    unsafe { uv::uv_run(loop_, uv::uv_run_mode_UV_RUN_NOWAIT) };
    while thread.handles.depth() >= depth {
        thread.handles.close();
    }
    Ok(())
}

/// Runs the loop (blocking for its events) until `done` or nothing is left to wait for.
pub(crate) fn drain_until(thread: &mut NapiThread, done: impl Fn(&NapiThread) -> bool) {
    while !done(thread) {
        let vm = thread.vm();
        if napi_api::checkpoint(vm).is_err() {
            vm.rt.clear_exception();
        }
        if done(thread) {
            return;
        }
        let Some(loop_) = thread.work.loop_ else { return };
        // SAFETY: the thread's live loop.
        if unsafe { uv::uv_loop_alive(loop_.as_ptr()) } == 0 {
            return;
        }
        let depth = thread.handles.open(&mut vm.rt, false);
        // SAFETY: as above.
        unsafe { uv::uv_run(loop_.as_ptr(), uv::uv_run_mode_UV_RUN_ONCE) };
        while thread.handles.depth() >= depth {
            thread.handles.close();
        }
    }
}

/// Closes an owned loop at teardown (the default loop stays, as Node leaves it).
pub(crate) fn close_loop(thread: &mut NapiThread) {
    if let Some(loop_) = thread.work.loop_.take()
        && thread.work.owned
    {
        // SAFETY: the thread's own loop; closing fails (and the loop leaks) while handles
        // remain, which libuv reports and nothing then touches.
        unsafe {
            uv::uv_run(loop_.as_ptr(), uv::uv_run_mode_UV_RUN_NOWAIT);
            if uv::uv_loop_close(loop_.as_ptr()) == 0 {
                drop(Box::from_raw(loop_.as_ptr()));
            }
        }
    }
}

/// `napi_get_uv_event_loop`: the thread's libuv loop.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_uv_event_loop(env: napi_env, result: *mut *mut uv::uv_loop_t) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    let loop_ = js!(env, thread_loop(env.thread()));
    // SAFETY: valid out-pointer.
    unsafe { *result = loop_ };
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Async work.
// ---------------------------------------------------------------------------------------

/// A `napi_async_work`: a `uv_work_t` (first, so the request is the work) and the addon's
/// callbacks.
#[repr(C)]
pub struct AsyncWork {
    request: uv::uv_work_t,
    env: napi_env,
    execute: unsafe extern "C" fn(napi_env, *mut c_void),
    complete: Option<unsafe extern "C" fn(napi_env, napi_status, *mut c_void)>,
    data: *mut c_void,
}

/// `napi_async_work`.
pub type napi_async_work = *mut AsyncWork;

/// `napi_create_async_work`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_async_work(
    env: napi_env,
    _async_resource: napi_value,
    _async_resource_name: napi_value,
    execute: Option<unsafe extern "C" fn(napi_env, *mut c_void)>,
    complete: Option<unsafe extern "C" fn(napi_env, napi_status, *mut c_void)>,
    data: *mut c_void,
    result: *mut napi_async_work,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let Some(execute) = execute else { return env.set(status::INVALID_ARG) };
    // SAFETY: a zeroed request is libuv's initial state.
    let request = unsafe { core::mem::zeroed::<uv::uv_work_t>() };
    let work = Box::into_raw(Box::new(AsyncWork { request, env: ptr::from_mut(env), execute, complete, data }));
    // SAFETY: valid out-pointer.
    unsafe { *result = work };
    env.ok()
}

/// `napi_delete_async_work`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_async_work(env: napi_env, work: napi_async_work) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, work);
    // SAFETY: made by `napi_create_async_work`, deleted once.
    drop(unsafe { Box::from_raw(work) });
    env.ok()
}

unsafe extern "C" fn execute_work(request: *mut uv::uv_work_t) {
    let work = request.cast::<AsyncWork>();
    // SAFETY: the request is the first field of a live work; `execute` runs on the pool.
    unsafe { ((*work).execute)((*work).env, (*work).data) };
}

unsafe extern "C" fn complete_work(request: *mut uv::uv_work_t, uv_status: c_int) {
    let work = request.cast::<AsyncWork>();
    // SAFETY: as above, back on the loop thread.
    let (env, complete, data) = unsafe { ((*work).env, (*work).complete, (*work).data) };
    let Some(complete) = complete else { return };
    let code = if uv_status == uv::uv_errno_t_UV_ECANCELED { status::CANCELLED } else { status::OK };
    // SAFETY: the env outlives its work.
    let env = unsafe { &mut *env };
    // An uncatchable exception stays pending for the host loop, which propagates it.
    let _ = call_into_module(env, |env| {
        // SAFETY: the addon's completion (it may delete the work).
        unsafe { complete(env, code, data) };
    });
}

/// `napi_queue_async_work`: runs `execute` on libuv's pool, then `complete` on this thread.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_queue_async_work(env: napi_env, work: napi_async_work) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, work);
    let loop_ = js!(env, thread_loop(env.thread()));
    // SAFETY: a live work; its request stays put until `complete_work`.
    let result = unsafe { uv::uv_queue_work(loop_, &raw mut (*work).request, Some(execute_work), Some(complete_work)) };
    if result != 0 {
        return env.set(status::GENERIC_FAILURE);
    }
    env.ok()
}

/// `napi_cancel_async_work`: cancels work not yet started (`complete` then gets
/// `napi_cancelled`); `napi_generic_failure` once it runs.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_cancel_async_work(env: napi_env, work: napi_async_work) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, work);
    // SAFETY: a live work.
    let result = unsafe { uv::uv_cancel((&raw mut (*work).request).cast()) };
    if result != 0 {
        return env.set(status::GENERIC_FAILURE);
    }
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Thread-safe functions.
// ---------------------------------------------------------------------------------------

/// The state shared with other threads.
struct Shared {
    queue: VecDeque<usize>,
    thread_count: usize,
    is_closing: bool,
}

/// The dispatch states of Node's `ThreadSafeFunction`.
const DISPATCH_IDLE: u8 = 0;
const DISPATCH_RUNNING: u8 = 1;
const DISPATCH_PENDING: u8 = 2;

/// A `napi_threadsafe_function`: Node's `ThreadSafeFunction` (`node_api.cc`). The
/// `uv_async_t` is first, so the handle is the function.
#[repr(C)]
pub struct Tsfn {
    handle: uv::uv_async_t,
    shared: Mutex<Shared>,
    space: Condvar,
    dispatch_state: core::sync::atomic::AtomicU8,
    max_queue_size: usize,
    env: napi_env,
    func: Value,
    root: RootRange,
    context: *mut c_void,
    call_js: unsafe extern "C" fn(napi_env, napi_value, *mut c_void, *mut c_void),
    finalize: Option<Finalizer>,
    handles_closing: bool,
}

// SAFETY: other threads touch only `shared`, `space`, `dispatch` and `uv_async_send` on the
// handle; the rest belongs to the loop thread.
unsafe impl Sync for Tsfn {}

/// `napi_threadsafe_function`.
pub type napi_threadsafe_function = *mut Tsfn;

/// The default call: `func()` with `this` undefined, when there is an env and a function.
unsafe extern "C" fn default_call_js(env: napi_env, func: napi_value, _: *mut c_void, _: *mut c_void) {
    if env.is_null() || func.is_null() {
        return;
    }
    let mut undefined = null_mut();
    // SAFETY: the env and handles of the running dispatch.
    unsafe {
        crate::value::napi_get_undefined(env, &raw mut undefined);
        crate::object::napi_call_function(env, undefined, func, 0, ptr::null(), null_mut());
    }
}

impl Tsfn {
    fn send(&self) {
        let previous = self.dispatch_state.swap(DISPATCH_PENDING, core::sync::atomic::Ordering::AcqRel);
        if previous == DISPATCH_IDLE {
            // SAFETY: the handle is initialized until its close callback; `uv_async_send` is
            // thread-safe.
            unsafe { uv::uv_async_send(ptr::from_ref(&self.handle).cast_mut()) };
        }
    }

    /// Node's `DispatchOne`: calls one queued item; whether more wait.
    fn dispatch_one(&mut self) -> bool {
        let mut popped = None;
        let mut has_more = false;
        let mut close = false;
        {
            let mut shared = self.shared.lock().expect("tsfn mutex");
            if shared.is_closing {
                close = true;
            } else {
                let size = shared.queue.len();
                if size > 0 {
                    popped = shared.queue.pop_front();
                    if size == self.max_queue_size && self.max_queue_size > 0 {
                        self.space.notify_one();
                    }
                }
                let size = shared.queue.len();
                if size == 0 {
                    if shared.thread_count == 0 {
                        shared.is_closing = true;
                        if self.max_queue_size > 0 {
                            self.space.notify_all();
                        }
                        close = true;
                    }
                } else {
                    has_more = true;
                }
            }
        }
        if let Some(data) = popped {
            // SAFETY: the env outlives its thread-safe functions.
            let env = unsafe { &mut *self.env };
            let func = self.func;
            let call_js = self.call_js;
            let context = self.context;
            let _ = call_into_module(env, |env| {
                let handle = if func.is_undefined() { null_mut() } else { env.push(func) };
                // SAFETY: the addon's call_js.
                unsafe { call_js(env, handle, context, data as *mut c_void) };
            });
        }
        if close {
            self.close_handles();
        }
        has_more
    }

    /// Node's `Dispatch`: at most 1000 items per wake-up.
    fn dispatch(&mut self) {
        let mut has_more = true;
        let mut iterations = 1000;
        while has_more && iterations > 0 {
            iterations -= 1;
            self.dispatch_state.store(DISPATCH_RUNNING, core::sync::atomic::Ordering::Release);
            has_more = self.dispatch_one();
            if self.dispatch_state.swap(DISPATCH_IDLE, core::sync::atomic::Ordering::AcqRel) != DISPATCH_RUNNING {
                has_more = true;
            }
            if self.handles_closing {
                return;
            }
        }
        if has_more {
            self.send();
        }
    }

    /// Closes the async handle; finalization follows in its close callback.
    fn close_handles(&mut self) {
        if self.handles_closing {
            return;
        }
        self.handles_closing = true;
        // SAFETY: an initialized handle, closed once.
        unsafe { uv::uv_close(ptr::from_mut(&mut self.handle).cast(), Some(tsfn_closed)) };
    }
}

unsafe extern "C" fn tsfn_async(handle: *mut uv::uv_async_t) {
    // SAFETY: the handle is the first field of a live function.
    unsafe { (*handle.cast::<Tsfn>()).dispatch() };
}

/// The close callback: Node's `Finalize`, then the queue is emptied through `call_js` with
/// no env, and the function freed.
unsafe extern "C" fn tsfn_closed(handle: *mut uv::uv_handle_t) {
    let tsfn = handle.cast::<Tsfn>();
    // SAFETY: the closed handle of a live function; freed below, once.
    let this = unsafe { &mut *tsfn };
    // SAFETY: the env outlives its functions.
    let env = unsafe { &mut *this.env };
    env.thread().work.tsfns.retain(|&other| other != tsfn);
    if let Some(finalizer) = this.finalize.take() {
        let _ = finalizer.run();
    }
    let remaining: Vec<usize> = this.shared.lock().expect("tsfn mutex").queue.drain(..).collect();
    for data in remaining {
        // SAFETY: the addon's call_js, told by the null env that it only frees `data`.
        unsafe { (this.call_js)(null_mut(), null_mut(), this.context, data as *mut c_void) };
    }
    if !this.root.start().is_null() {
        // SAFETY: linked at creation.
        unsafe { env.rt().th.unlink_roots(&raw mut this.root) };
    }
    // SAFETY: made by `napi_create_threadsafe_function`.
    drop(unsafe { Box::from_raw(tsfn) });
}

/// `napi_create_threadsafe_function`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_threadsafe_function(
    env: napi_env,
    func: napi_value,
    _async_resource: napi_value,
    async_resource_name: napi_value,
    max_queue_size: usize,
    initial_thread_count: usize,
    thread_finalize_data: *mut c_void,
    thread_finalize_cb: napi_finalize,
    context: *mut c_void,
    call_js_cb: Option<unsafe extern "C" fn(napi_env, napi_value, *mut c_void, *mut c_void)>,
    result: *mut napi_threadsafe_function,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, async_resource_name, result);
    if initial_thread_count == 0 {
        return env.set(status::INVALID_ARG);
    }
    let func = if func.is_null() {
        if call_js_cb.is_none() {
            return env.set(status::INVALID_ARG);
        }
        Value::UNDEFINED
    } else {
        // SAFETY: a live handle.
        let func = unsafe { *func };
        if napi_api::js_type(env.rt(), func) != napi_api::JsType::Function {
            return env.set(status::INVALID_ARG);
        }
        func
    };
    let loop_ = js!(env, thread_loop(env.thread()));
    let env_ptr = ptr::from_mut(env);
    let tsfn = Box::into_raw(Box::new(Tsfn {
        // SAFETY: a zeroed handle is initialized by `uv_async_init` below.
        handle: unsafe { core::mem::zeroed() },
        shared: Mutex::new(Shared { queue: VecDeque::new(), thread_count: initial_thread_count, is_closing: false }),
        space: Condvar::new(),
        dispatch_state: core::sync::atomic::AtomicU8::new(DISPATCH_IDLE),
        max_queue_size,
        env: env_ptr,
        func,
        root: RootRange::new(ptr::null(), 0),
        context,
        call_js: call_js_cb.unwrap_or(default_call_js),
        finalize: Finalizer::new(env_ptr, thread_finalize_cb, thread_finalize_data, context),
        handles_closing: false,
    }));
    // SAFETY: just made; never moves until freed by its close callback.
    unsafe {
        let this = &mut *tsfn;
        this.root.set(&raw const this.func, 1);
        env.rt().th.link_roots(&raw mut this.root);
        if uv::uv_async_init(loop_, &raw mut this.handle, Some(tsfn_async)) != 0 {
            env.rt().th.unlink_roots(&raw mut this.root);
            drop(Box::from_raw(tsfn));
            return env.set(status::GENERIC_FAILURE);
        }
    }
    env.thread().work.tsfns.push(tsfn);
    // SAFETY: valid out-pointer.
    unsafe { *result = tsfn };
    env.ok()
}

/// `napi_get_threadsafe_function_context`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_threadsafe_function_context(func: napi_threadsafe_function, result: *mut *mut c_void) -> napi_status {
    if func.is_null() || result.is_null() {
        return status::INVALID_ARG;
    }
    // SAFETY: a live function; valid out-pointer.
    unsafe { *result = (*func).context };
    status::OK
}

/// `napi_call_threadsafe_function` (any thread): queues `data` for `call_js` on the
/// function's thread; a full queue blocks or returns `napi_queue_full`; a closing function
/// returns `napi_closing` (and drops the caller's thread) or `napi_invalid_arg`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_call_threadsafe_function(func: napi_threadsafe_function, data: *mut c_void, is_blocking: c_int) -> napi_status {
    if func.is_null() {
        return status::INVALID_ARG;
    }
    // SAFETY: a live function; only its shared state is touched.
    let this = unsafe { &*func };
    let mut shared = this.shared.lock().expect("tsfn mutex");
    while this.max_queue_size > 0 && shared.queue.len() >= this.max_queue_size && !shared.is_closing {
        if is_blocking == 0 {
            return status::QUEUE_FULL;
        }
        shared = this.space.wait(shared).expect("tsfn mutex");
    }
    if shared.is_closing {
        if shared.thread_count == 0 {
            return status::INVALID_ARG;
        }
        shared.thread_count -= 1;
        return status::CLOSING;
    }
    shared.queue.push_back(data as usize);
    drop(shared);
    this.send();
    status::OK
}

/// `napi_acquire_threadsafe_function`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_acquire_threadsafe_function(func: napi_threadsafe_function) -> napi_status {
    if func.is_null() {
        return status::INVALID_ARG;
    }
    // SAFETY: a live function.
    let mut shared = unsafe { &*func }.shared.lock().expect("tsfn mutex");
    if shared.is_closing {
        return status::CLOSING;
    }
    shared.thread_count += 1;
    status::OK
}

/// `napi_release_threadsafe_function`: the last release (or an abort) closes the function.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_release_threadsafe_function(func: napi_threadsafe_function, mode: c_int) -> napi_status {
    if func.is_null() {
        return status::INVALID_ARG;
    }
    // SAFETY: a live function.
    let this = unsafe { &*func };
    let mut shared = this.shared.lock().expect("tsfn mutex");
    if shared.thread_count == 0 {
        return status::INVALID_ARG;
    }
    shared.thread_count -= 1;
    let abort = mode == 1;
    if (shared.thread_count == 0 || abort) && !shared.is_closing {
        shared.is_closing = abort;
        if abort && this.max_queue_size > 0 {
            this.space.notify_all();
        }
        drop(shared);
        this.send();
    }
    status::OK
}

/// `napi_ref_threadsafe_function`: the function keeps the loop alive.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_ref_threadsafe_function(env: napi_env, func: napi_threadsafe_function) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, func);
    // SAFETY: a live function, on its thread.
    unsafe { uv::uv_ref((&raw mut (*func).handle).cast()) };
    env.ok()
}

/// `napi_unref_threadsafe_function`: the function no longer keeps the loop alive.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_unref_threadsafe_function(env: napi_env, func: napi_threadsafe_function) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, func);
    // SAFETY: a live function, on its thread.
    unsafe { uv::uv_unref((&raw mut (*func).handle).cast()) };
    env.ok()
}

/// Closes `env`'s thread-safe functions at teardown and runs their finalizers.
pub(crate) fn close_env_tsfns(env: &mut Env) {
    let env_ptr = ptr::from_mut(env);
    let thread = env.thread();
    let mine: Vec<*mut Tsfn> = thread.work.tsfns.iter().copied().filter(|&tsfn| {
        // SAFETY: listed functions are live.
        unsafe { (*tsfn).env == env_ptr }
    }).collect();
    if mine.is_empty() {
        return;
    }
    for tsfn in mine {
        // SAFETY: a live function.
        let this = unsafe { &mut *tsfn };
        {
            let mut shared = this.shared.lock().expect("tsfn mutex");
            shared.is_closing = true;
            if this.max_queue_size > 0 {
                this.space.notify_all();
            }
        }
        this.close_handles();
    }
    // Run the close callbacks (which finalize).
    if let Some(loop_) = thread.work.loop_ {
        // SAFETY: the thread's loop; close callbacks run in this turn.
        unsafe { uv::uv_run(loop_.as_ptr(), uv::uv_run_mode_UV_RUN_NOWAIT) };
    }
}

// ---------------------------------------------------------------------------------------
// Async contexts, callback scopes, make_callback.
// ---------------------------------------------------------------------------------------

/// A `napi_async_context` (async hooks are not modelled; the context only identifies the
/// resource).
pub struct AsyncContext {
    _resource: u8,
}

/// `napi_async_init`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_async_init(
    env: napi_env,
    _async_resource: napi_value,
    async_resource_name: napi_value,
    result: *mut *mut AsyncContext,
) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, async_resource_name, result);
    // SAFETY: valid out-pointer.
    unsafe { *result = Box::into_raw(Box::new(AsyncContext { _resource: 0 })) };
    env.ok()
}

/// `napi_async_destroy`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_async_destroy(env: napi_env, async_context: *mut AsyncContext) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, async_context);
    // SAFETY: made by `napi_async_init`, destroyed once.
    drop(unsafe { Box::from_raw(async_context) });
    env.ok()
}

/// Ends a callback scope: at the outermost native level, the ticks and microtasks the
/// callback queued run now, as Node's `InternalCallbackScope::Close` runs them.
fn close_callback_scope(env: &mut Env) -> Result<(), napi_status> {
    if env.thread().work.depth == 0 && env.open_callback_scopes == 0 {
        env.status(napi_api::checkpoint(env.vm()))?;
    }
    Ok(())
}

/// `napi_make_callback`: `func.call(recv, ...argv)` as a callback from native code.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_make_callback(
    env: napi_env,
    _async_context: *mut AsyncContext,
    recv: napi_value,
    func: napi_value,
    argc: usize,
    argv: *const napi_value,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: same contract.
    let code = unsafe { crate::object::napi_call_function(env, recv, func, argc, argv, result) };
    if code != status::OK {
        return code;
    }
    let env = get_env!(env);
    if let Err(code) = close_callback_scope(env) {
        return code;
    }
    env.ok()
}

/// A `napi_callback_scope`.
pub struct CallbackScope {
    _scope: u8,
}

/// `napi_open_callback_scope`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_callback_scope(
    env: napi_env,
    _resource_object: napi_value,
    _context: *mut AsyncContext,
    result: *mut *mut CallbackScope,
) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    env.open_callback_scopes += 1;
    // SAFETY: valid out-pointer.
    unsafe { *result = Box::into_raw(Box::new(CallbackScope { _scope: 0 })) };
    env.ok()
}

/// `napi_close_callback_scope`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_callback_scope(env: napi_env, scope: *mut CallbackScope) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, scope);
    if env.open_callback_scopes == 0 {
        return env.set(status::CALLBACK_SCOPE_MISMATCH);
    }
    env.open_callback_scopes -= 1;
    // SAFETY: made by `napi_open_callback_scope`, closed once.
    drop(unsafe { Box::from_raw(scope) });
    if let Err(code) = close_callback_scope(env) {
        return code;
    }
    env.ok()
}

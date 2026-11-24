//! The asyncio bridge of the JS host: the loop Python awaitables awaited from JS run on, and
//! the upgrade of a TypeScript-hosted thread to asyncio.
//!
//! The JS host (`host.rs`) runs natively and never imports asyncio. asyncio takes part only
//! once it is in play:
//! - **Python-hosted** (a Python program imports TS modules): when a loop runs on the thread
//!   ([`ASYNCIO_RUNNING_LOOP`]), Python awaitables awaited from JS become Tasks of that loop
//!   ([`loop_for_python_awaitables`]); `host.rs` and `promise.rs` schedule on it directly.
//!   Nothing here changes how Python finds or runs loops.
//! - **TypeScript-hosted** (`x2 main.ts`): the thread upgrades on the first
//!   `asyncio.get_running_loop()` / `asyncio.get_event_loop()` that finds no running loop
//!   ([`host_hook`], registered through `coro::register_asyncio_host_hook`), or on the first
//!   Python awaitable awaited from JS once `asyncio` is in `sys.modules`. A stock
//!   `asyncio.EventLoop` becomes the thread's current loop and, for good, its running loop: the
//!   JS event loop always runs, as Pyodide's WebLoop does. The host then waits through
//!   [`run_until_idle`] instead of parking. `asyncio.run()` afterwards raises "cannot be called
//!   from a running event loop".
//!
//! Python's `coroutine`, `Future`, `Task` and loop types gain nothing. The loop is driven by
//! the members of the pinned stdlib's `BaseEventLoop` its own `run_forever` uses
//! (`_run_forever_setup`, `_run_once`, `_run_forever_cleanup`, `_stopping`), and idleness reads
//! `_ready`, `_scheduled`, `_selector` and `_ssock`; the upgraded loop is always such a loop.

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, PyResult, attribute, call, container, number};

use super::host;
use super::promise::{self, PromiseState};
use crate::StateKey;
use crate::coro::ASYNCIO_RUNNING_LOOP;
use crate::import;
use crate::state::VmThread;

/// The loop a TypeScript-hosted thread upgraded to (`UNBOUND` before the upgrade). Per thread
/// (`registry::PER_THREAD`).
static UPGRADED_LOOP: StateKey = StateKey::new("js.asyncio_loop");

/// The asyncio loop running on this thread, if any.
fn running_loop(vm: &VmThread) -> Option<Value> {
    let running = vm.state(&ASYNCIO_RUNNING_LOOP);
    (!running.is_unbound() && !running.is_none()).then_some(running)
}

/// The loop this TypeScript-hosted thread upgraded to, if it did.
pub(crate) fn upgraded_loop(vm: &VmThread) -> Option<Value> {
    let upgraded = vm.state(&UPGRADED_LOOP);
    (!upgraded.is_unbound() && !upgraded.is_none()).then_some(upgraded)
}

/// The loop Python awaitables awaited from JS run on as Tasks: the loop running on this
/// thread; on a TypeScript-hosted thread without one, the upgraded loop once `asyncio` is in
/// `sys.modules` (upgrading now if needed); otherwise `None`, and the caller drives the
/// awaitable from JS. Never imports asyncio.
///
/// # Errors
/// Propagates the upgrade's failure (creating the loop).
pub(crate) fn loop_for_python_awaitables(vm: &mut VmThread) -> PyResult<Option<Value>> {
    if let Some(running) = running_loop(vm) {
        return Ok(Some(running));
    }
    if !host::is_ts_hosted(vm) || !asyncio_imported(vm)? {
        return Ok(None);
    }
    upgrade(vm).map(Some)
}

/// The asyncio host hook (`coro::AsyncioHostHook`): `get_running_loop()`/`get_event_loop()`
/// found no running loop. A TypeScript-hosted thread upgrades and answers its loop; any other
/// thread keeps Python's behaviour (`None`).
///
/// # Errors
/// Propagates the upgrade's failure (creating the loop).
pub(crate) fn host_hook(vm: &mut VmThread) -> PyResult<Option<Value>> {
    if !host::is_ts_hosted(vm) {
        return Ok(None);
    }
    upgrade(vm).map(Some)
}

/// Runs the upgraded loop `lp` until the host is idle (`host::is_idle`) and asyncio has
/// nothing left: no pending task, no live ready or scheduled handle other than the host's own
/// (`host::is_host_callback`: an unreferenced JS timer keeps nothing alive), no watched file
/// descriptor besides the loop's self-pipe. Returns at once when that already holds, and as
/// soon as the host requests exit (`host::exit_requested`).
///
/// `lp` keeps being the running loop afterwards. `loop.stop()` is ignored: the JS loop always
/// runs.
///
/// # Errors
/// What a loop iteration raises (`KeyboardInterrupt`, `SystemExit`, …: asyncio's handles
/// report ordinary exceptions to the loop's exception handler), or `RuntimeError` when `lp` is
/// already running (a nested call).
pub(crate) fn run_until_idle(vm: &mut VmThread, lp: Value) -> PyResult<()> {
    run(vm, lp, None)
}

/// [`run_until_idle`] that also returns once `promise` is settled (the host's `block_on`);
/// `promise` may still be pending on return when everything went idle first.
///
/// # Errors
/// As [`run_until_idle`].
pub(crate) fn run_until_settled(vm: &mut VmThread, lp: Value, promise: Value) -> PyResult<()> {
    run(vm, lp, Some(promise))
}

/// True when `asyncio` is in `sys.modules` (a dict lookup; never imports).
fn asyncio_imported(vm: &mut VmThread) -> PyResult<bool> {
    let Some(modules) = Gc::<Dict>::downcast(vm.modules()) else {
        return Ok(false);
    };
    let key = super::name(&mut vm.rt, "asyncio")?;
    Ok(dict::lookup(&mut vm.rt, modules, key)?.is_some_and(|module| !module.is_none()))
}

/// The upgrade of a TypeScript-hosted thread to asyncio (idempotent): a stock
/// `asyncio.EventLoop` becomes the thread's current loop (`asyncio.set_event_loop`) and its
/// running loop. A loop the thread upgraded to before is reused unless it was closed.
fn upgrade(vm: &mut VmThread) -> PyResult<Value> {
    if let Some(upgraded) = upgraded_loop(vm) {
        let closed = call_attr(vm, upgraded, "is_closed", &[])?;
        if !number::truthy(&mut vm.rt, closed)? {
            vm.set_state(&ASYNCIO_RUNNING_LOOP, upgraded);
            return Ok(upgraded);
        }
    }
    let asyncio = asyncio_module(vm)?;
    let factory = get_attr(vm, asyncio, "EventLoop")?;
    let lp = call::call(&mut vm.rt, factory, &[], Value::NONE)?;
    call_attr(vm, asyncio, "set_event_loop", &[lp])?;
    vm.set_state(&UPGRADED_LOOP, lp);
    vm.set_state(&ASYNCIO_RUNNING_LOOP, lp);
    Ok(lp)
}

/// [`run_until_idle`] / [`run_until_settled`]: `run_forever`'s setup, iterations and cleanup,
/// testing [`finished`] before every iteration. `BaseEventLoop._check_running` refuses a set
/// running loop, so the key is cleared around the run and restored after it.
fn run(vm: &mut VmThread, lp: Value, promise: Option<Value>) -> PyResult<()> {
    let asyncio = asyncio_module(vm)?;
    let all_tasks = get_attr(vm, asyncio, "all_tasks")?;
    if finished(vm, lp, promise, all_tasks)? {
        return Ok(());
    }
    let saved = vm.state(&ASYNCIO_RUNNING_LOOP);
    vm.set_state(&ASYNCIO_RUNNING_LOOP, Value::UNBOUND);
    let result = drive(vm, lp, promise, all_tasks);
    vm.set_state(&ASYNCIO_RUNNING_LOOP, saved);
    result
}

/// The run itself, between `_run_forever_setup` and `_run_forever_cleanup` (which runs even
/// when an iteration raised; the iteration's exception wins unless the cleanup raises).
fn drive(vm: &mut VmThread, lp: Value, promise: Option<Value>, all_tasks: Value) -> PyResult<()> {
    call_attr(vm, lp, "_run_forever_setup", &[])?;
    let result = iterate(vm, lp, promise, all_tasks);
    if result.is_err() {
        let pending = vm.rt.take_exception();
        call_attr(vm, lp, "_run_forever_cleanup", &[])?;
        return Err(vm.rt.raise_value(pending));
    }
    call_attr(vm, lp, "_run_forever_cleanup", &[])?;
    Ok(())
}

/// The iterations of a run. The host services its queues first, now that `lp` runs: due JS
/// timers and immediates fire and the host's wakeup for the next one is armed on `lp`.
fn iterate(vm: &mut VmThread, lp: Value, promise: Option<Value>, all_tasks: Value) -> PyResult<()> {
    host::service(vm)?;
    let stopping = super::name(&mut vm.rt, "_stopping")?;
    while !finished(vm, lp, promise, all_tasks)? {
        call_attr(vm, lp, "_run_once", &[])?;
        // `stop()` would make every later iteration poll without blocking: the JS loop
        // always runs, so the request is dropped as `_run_forever_cleanup` would drop it.
        let stop = attribute::getattr(&mut vm.rt, lp, stopping)?;
        if number::truthy(&mut vm.rt, stop)? {
            attribute::setattr(&mut vm.rt, lp, stopping, Value::FALSE)?;
        }
    }
    Ok(())
}

/// True when a run of `lp` ends: the host requested exit, `promise` (if any) is settled, or
/// the host and `lp` are both idle ([`run_until_idle`]). The cheap tests come first; the task
/// registry is consulted last.
fn finished(vm: &mut VmThread, lp: Value, promise: Option<Value>, all_tasks: Value) -> PyResult<bool> {
    if host::exit_requested(vm) {
        return Ok(true);
    }
    if let Some(promise) = promise
        && !matches!(promise::state(&vm.rt, promise), PromiseState::Pending)
    {
        return Ok(true);
    }
    if !host::is_idle(vm) {
        return Ok(false);
    }
    for queue in ["_ready", "_scheduled"] {
        let handles = get_attr(vm, lp, queue)?;
        if has_live_handle(vm, handles)? {
            return Ok(false);
        }
    }
    if watches_files(vm, lp)? {
        return Ok(false);
    }
    let tasks = call::call(&mut vm.rt, all_tasks, &[lp], Value::NONE)?;
    Ok(container::len(&mut vm.rt, tasks)? == 0)
}

/// True when the asyncio handles `handles` (a loop's `_ready` deque or `_scheduled` heap) hold
/// one that is not cancelled and is not the host's own drain or timer wakeup.
fn has_live_handle(vm: &mut VmThread, handles: Value) -> PyResult<bool> {
    let cancelled = super::name(&mut vm.rt, "_cancelled")?;
    let callback = super::name(&mut vm.rt, "_callback")?;
    let iterator = container::iter(&mut vm.rt, handles)?;
    while let Some(handle) = container::next(&mut vm.rt, iterator)? {
        let flag = attribute::getattr(&mut vm.rt, handle, cancelled)?;
        if number::truthy(&mut vm.rt, flag)? {
            continue;
        }
        let function = attribute::getattr(&mut vm.rt, handle, callback)?;
        if !host::is_host_callback(function) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// True when the selector of `lp` watches a file descriptor besides the loop's self-pipe: an
/// open transport or server keeps the program alive, as an active handle does in Node.
/// `False` for a loop without a selector (a proactor loop has nothing registered there).
fn watches_files(vm: &mut VmThread, lp: Value) -> PyResult<bool> {
    let key = super::name(&mut vm.rt, "_selector")?;
    let Some(selector) = attribute::getattr_opt(&mut vm.rt, lp, key)? else {
        return Ok(false);
    };
    if selector.is_none() {
        return Ok(false);
    }
    let map = call_attr(vm, selector, "get_map", &[])?;
    let mut watched = container::len(&mut vm.rt, map)?;
    let key = super::name(&mut vm.rt, "_ssock")?;
    if let Some(pipe) = attribute::getattr_opt(&mut vm.rt, lp, key)?
        && !pipe.is_none()
    {
        let fd = call_attr(vm, pipe, "fileno", &[])?;
        if container::contains(&mut vm.rt, map, fd)? {
            watched -= 1;
        }
    }
    // The host reactor's queue (ADR 0185): its referenced watches count through `is_idle`.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(fd) = super::reactor::attached_fd(&host::host_value(vm)?) {
        let fd = super::int_value(i64::from(fd));
        if container::contains(&mut vm.rt, map, fd)? {
            watched -= 1;
        }
    }
    // The fs completion readers also cover unreferenced fs.watch subscriptions. Let
    // the host's is_idle account for the actual requests, not these shared wakeups.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(fd) = super::fs_native::attached_fd(&host::host_value(vm)?, lp) {
        if container::contains(&mut vm.rt, map, super::int_value(i64::from(fd)))? {
            watched -= 1;
        }
        #[cfg(target_os = "linux")]
        if let Some(backend) = super::fs_native::backend_fd()
            && container::contains(&mut vm.rt, map, super::int_value(i64::from(backend)))?
        {
            watched -= 1;
        }
    }
    Ok(watched > 0)
}

/// The `asyncio` package (already imported whenever the bridge needs it).
fn asyncio_module(vm: &mut VmThread) -> PyResult<Value> {
    let name = super::name(&mut vm.rt, "asyncio")?;
    import::import_module(vm, name)
}

/// `obj.<attr>`.
fn get_attr(vm: &mut VmThread, obj: Value, attr: &'static str) -> PyResult<Value> {
    let key = super::name(&mut vm.rt, attr)?;
    attribute::getattr(&mut vm.rt, obj, key)
}

/// `obj.<attr>(*args)`.
fn call_attr(vm: &mut VmThread, obj: Value, attr: &'static str, args: &[Value]) -> PyResult<Value> {
    let method = get_attr(vm, obj, attr)?;
    call::call(&mut vm.rt, method, args, Value::NONE)
}

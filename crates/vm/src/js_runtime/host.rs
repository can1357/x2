//! The per-thread JS host: the job queues, microtask checkpoints, timers and immediates,
//! the `internal:loop` module, unhandled-rejection and uncaught-error reporting, and the
//! event loop of a TypeScript-hosted program.
//!
//! The host is one native object per thread (`JS_HOST_KEY`, a per-thread state), created on
//! the first job, timer or resolving function. Every managed value it holds sits in a queue
//! or slot its trace function reports; every store runs the owner's barrier. Jobs are popped
//! into locals before they run, so no `RefCell` borrow is held while JS or Python code runs.
//!
//! A checkpoint runs `process.nextTick` callbacks, then promise jobs and `queueMicrotask`
//! callbacks, in FIFO order until both queues are empty, then reports the rejections still
//! unhandled. Each timer or immediate callback is followed by a checkpoint (HTML and
//! Node ≥ 11 semantics).
//!
//! Where it runs:
//! - TypeScript-hosted ([`run_ts_main`]): the host's own loop fires due timers (by deadline,
//!   then creation order), then the callbacks of ready descriptors and exited children (the
//!   reactor, ADR 0185), then immediates, and parks the thread until the next deadline,
//!   completion or readiness;
//!   once the program used asyncio it hands over to the upgraded loop (`host_asyncio`).
//! - Under a running asyncio loop (Python-hosted, or after the upgrade): a batch of jobs is
//!   drained by one `loop.call_soon(drain)`, and one `loop.call_later(…, wake)` stands for the
//!   earliest JS timer or immediate.
//! - Python-hosted with no loop running: jobs wait for a checkpoint (the end of a TS module
//!   body, a sync import, thread exit).

use core::cell::{Cell, RefCell};
use core::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::sync::LazyLock;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::atomic::{AtomicI32, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use abi::{FRAME_HEADER_SLOTS, Value};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::typeobj::Type;
use objects::weakref::{self, WeakKind, WeakRef};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, Rt, TypeFlags,
    attribute, call, descr, instance, mro, string, typeops,
};

use super::asyncfn::{self, StepInput};
use super::ops_helpers::{get_elem, get_prop, set_elem, set_prop};
use super::promise::{self, PromiseState, ReactionKind};
use super::{
    JS_ERROR_TYPE, add_natives, arg, call_this, int_value, is_callable, is_js_instance,
    js_to_number, js_truthy, name, new_str, registered, rust_text, type_error, vm_of,
};
use crate::gil::Wait;
use crate::registry::{StateKey, TypeKey};
use crate::state::VmThread;
use crate::traceback;

/// This thread's host (per thread: `registry::PER_THREAD`).
pub static JS_HOST_KEY: StateKey = StateKey::new("js.host");
/// The `internal:loop` module object (a dict, never in `sys.modules`).
pub static JS_LOOP_MODULE_KEY: StateKey = StateKey::new("js.internal_loop");
/// The host's native type.
static JS_HOST_TYPE: TypeKey = TypeKey::new("js.Host");
/// `Timeout`: the handle `setTimeout`/`setInterval`/`callLater` return.
pub static JS_TIMEOUT_TYPE: TypeKey = TypeKey::new("js.Timeout");
/// `Immediate`: the handle `setImmediate`/`callSoon` return.
pub static JS_IMMEDIATE_TYPE: TypeKey = TypeKey::new("js.Immediate");
/// The weak reference keying a Python awaitable's adoption promise ([`adopted`]).
static JS_AWAITABLE_REF_TYPE: TypeKey = TypeKey::new("js.AwaitableRef");
/// Callable once-wrapper created by `EventEmitter.prototype.once` / `prependOnceListener`.
static JS_ONCE_WRAP_TYPE: TypeKey = TypeKey::new("js.OnceWrap");

/// The start of `now()`'s monotonic clock.
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Node's largest timer delay (`TIMEOUT_MAX`, ms).
const TIMEOUT_MAX: f64 = 2_147_483_647.0;

/// A job: what to run plus up to four managed operands.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Job {
    /// What the job does.
    pub(crate) kind: JobKind,
    /// Its operands (see [`JobKind`]).
    pub(crate) v: [Value; 4],
}

/// A job and the async context of its subscriber (not necessarily its producer).
#[derive(Clone, Copy)]
struct ScheduledJob {
    job: Job,
    frame: Value,
}

impl ScheduledJob {
    fn trace(self, tracer: &mut gc::Tracer) {
        tracer.values(&self.job.v);
        tracer.value(self.frame);
    }
}

/// The kinds of [`Job`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum JobKind {
    /// A promise reaction: `[a, b, c, settled value]` (`promise::run_job`).
    Reaction(ReactionKind, PromiseState),
    /// `NewPromiseResolveThenableJob`: `[promise, thenable, then]` (`promise::run_job`).
    ResolveThenable,
    /// A settlement posted by another thread: `[promise, value]`, resolve (true) or reject.
    Settle(bool),
    /// Resume a driver (`asyncfn::step` with `Send(None)`): `[driver]`.
    Resume,
    /// Resume a projected async-iterator step: `[driver, undefined, undefined, item]`.
    AsyncIteratorItem,
    /// Call a function: `[function, arguments tuple or undefined]`; errors are uncaught.
    Callback,
    /// An immediate (`setImmediate`, `callSoon`): `[handle]`.
    Immediate,
}

/// A scheduled timer: due at `deadline`, ties broken by creation order (`seq`); stale when
/// the handle was cleared or rescheduled since (its `H_SEQ` differs).
struct TimerEntry {
    deadline: Instant,
    seq: u64,
    handle: Value,
}

impl PartialEq for TimerEntry {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.seq == other.seq
    }
}

impl Eq for TimerEntry {}

impl PartialOrd for TimerEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimerEntry {
    /// Reversed, so the `BinaryHeap` pops the earliest (deadline, seq) first.
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .deadline
            .cmp(&self.deadline)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Managed slots of the host.
const S_DRAIN_FN: usize = 0;
const S_WAKE_FN: usize = 1;
/// The loop a drain is scheduled on (`None` when none is).
const S_DRAIN_LOOP: usize = 2;
/// The loop the wake-up is armed on, and its asyncio handle.
const S_WAKE_LOOP: usize = 3;
const S_WAKE_HANDLE: usize = 4;
/// The loop this host last scheduled on (foreign-thread settles wake it).
const S_ATTACHED_LOOP: usize = 5;
/// `internal:loop` hooks.
const S_UNCAUGHT: usize = 6;
const S_REJECTION: usize = 7;
const S_IDLE: usize = 8;
const S_EXIT: usize = 9;
/// The evaluation promise of the module the innermost `import()` loads, once [`block_on`]
/// left it pending ([`load_deferring_evaluation`]).
const S_IMPORT_EVALUATION: usize = 10;
/// `internal:loop`'s fatal-error hook (a `node:worker_threads` worker's report to its
/// parent): what a TS-hosted program does with an error nothing handled instead of printing
/// it; the program still stops with exit code 1.
const S_FATAL: usize = 11;
/// The current `node:async_hooks` frame, `undefined` outside a context.
const S_ASYNC_FRAME: usize = 12;
/// Builds a callback for a TickObject observed by `createHook({init})`.
const S_TICK_INIT: usize = 13;
const SLOTS: usize = 14;

/// The per-thread host.
pub(crate) struct JsHost {
    ts_hosted: Cell<bool>,
    draining: Cell<bool>,
    exit_requested: Cell<bool>,
    exit_code: Cell<i32>,
    /// Active referenced timers and immediates.
    refs: Cell<u32>,
    /// Internal immediate resumes waiting (they keep the loop alive).
    resumes: Cell<u32>,
    /// Submitted background operations waiting for settlement on this host.
    external_work: Cell<u32>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fs_completions: RefCell<Option<super::fs_native::CompletionSource>>,
    /// Descriptor readiness and child exits (ADR 0185).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    reactor: RefCell<Option<super::reactor::Reactor>>,
    /// Native tasks other threads post to this host (`remote`), once something asked for
    /// the queue.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    remote: RefCell<Option<super::remote::RemoteSource>>,
    /// The native event loop this host drives (`remote::LoopDriver`).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    driver: Cell<Option<&'static super::remote::LoopDriver>>,
    /// Set while the driver runs (it is never re-entered).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    driving: Cell<bool>,
    /// The reactor's wake-up descriptor (-1 before the reactor exists), read by other threads.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    reactor_wake: AtomicI32,
    /// `Bun.unsafe.gcAggressionLevel`: 0 none, 1 a young collection after every loop turn,
    /// 2 a full collection after every loop turn.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    gc_aggression: Cell<i32>,
    /// Cleared or rescheduled entries still in `timers`.
    stale: Cell<usize>,
    next_id: Cell<i64>,
    next_seq: Cell<u64>,
    /// When the wake-up of `S_WAKE_LOOP` fires.
    wake_deadline: Cell<Option<Instant>>,
    ticks: RefCell<VecDeque<ScheduledJob>>,
    microtasks: RefCell<VecDeque<ScheduledJob>>,
    immediates: RefCell<VecDeque<ScheduledJob>>,
    timers: RefCell<BinaryHeap<TimerEntry>>,
    /// Active timeouts by id (numeric `clearTimeout`).
    ids: RefCell<HashMap<i64, Value>>,
    /// Promises rejected without a handler, reported at the end of the checkpoint.
    unhandled: RefCell<VecDeque<Value>>,
    /// Settlements posted by other threads.
    inbox: RefCell<Vec<ScheduledJob>>,
    /// The promises Python awaitables were adopted into (`asyncfn::to_promise`), by the
    /// awaitable's id: `(weak reference to it, promise)`.
    adopted: RefCell<HashMap<u128, (Value, Value)>>,
    /// The evaluation promises of modules loaded by `import()` with a top-level await that
    /// did not fulfill (yet), by the module's id: `(module, promise)`.
    evaluations: RefCell<HashMap<u128, (Value, Value)>>,
    /// The frame base of the innermost `import()` loading a module (0 when none): the frame
    /// [`block_on`] tells that module's evaluation by.
    import_frame: Cell<usize>,
    slots: [Cell<Value>; SLOTS],
}

impl JsHost {
    fn new() -> Self {
        let slots = [const { Cell::new(Value::NONE) }; SLOTS];
        slots[S_ASYNC_FRAME].set(Value::UNDEFINED);
        Self {
            ts_hosted: Cell::new(false),
            draining: Cell::new(false),
            exit_requested: Cell::new(false),
            exit_code: Cell::new(0),
            refs: Cell::new(0),
            resumes: Cell::new(0),
            external_work: Cell::new(0),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            fs_completions: RefCell::new(None),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            reactor: RefCell::new(None),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            remote: RefCell::new(None),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            driver: Cell::new(None),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            driving: Cell::new(false),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            reactor_wake: AtomicI32::new(-1),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            gc_aggression: Cell::new(0),
            stale: Cell::new(0),
            next_id: Cell::new(0),
            next_seq: Cell::new(0),
            wake_deadline: Cell::new(None),
            ticks: RefCell::new(VecDeque::new()),
            microtasks: RefCell::new(VecDeque::new()),
            immediates: RefCell::new(VecDeque::new()),
            timers: RefCell::new(BinaryHeap::new()),
            ids: RefCell::new(HashMap::new()),
            unhandled: RefCell::new(VecDeque::new()),
            inbox: RefCell::new(Vec::new()),
            adopted: RefCell::new(HashMap::new()),
            evaluations: RefCell::new(HashMap::new()),
            import_frame: Cell::new(0),
            slots,
        }
    }

    fn slot(&self, index: usize) -> Value {
        self.slots[index].get()
    }

    fn jobs_pending(&self) -> bool {
        !self.microtasks.borrow().is_empty()
            || !self.ticks.borrow().is_empty()
            || !self.inbox.borrow().is_empty()
            || self.remote_tasks()
    }

    /// Whether posted remote tasks wait.
    fn remote_tasks(&self) -> bool {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        return self.remote.borrow().as_ref().is_some_and(super::remote::RemoteSource::has_tasks);
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        false
    }
}

// SAFETY: `trace` reports every value of the queues, timer entries, id map, unhandled list,
// inbox, adoption and evaluation tables and slots; every store into them runs the owner's
// barrier (`barrier`); dropping the payload frees only Rust memory. No GC allocation happens
// while a `RefCell` borrow is held.
unsafe impl NativeObject for JsHost {
    fn trace(&self, tracer: &mut gc::Tracer) {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(source) = self.fs_completions.borrow().as_ref() {
            source.trace(tracer);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(reactor) = self.reactor.borrow().as_ref() {
            reactor.trace(tracer);
        }
        for queue in [&self.ticks, &self.microtasks, &self.immediates] {
            for job in queue.borrow().iter() {
                job.trace(tracer);
            }
        }
        for entry in self.timers.borrow().iter() {
            tracer.value(entry.handle);
        }
        for handle in self.ids.borrow().values() {
            tracer.value(*handle);
        }
        for p in self.unhandled.borrow().iter() {
            tracer.value(*p);
        }
        for job in self.inbox.borrow().iter() {
            job.trace(tracer);
        }
        for (reference, p) in self.adopted.borrow().values() {
            tracer.value(*reference);
            tracer.value(*p);
        }
        for (module, p) in self.evaluations.borrow().values() {
            tracer.value(*module);
            tracer.value(*p);
        }
        for slot in &self.slots {
            tracer.value(slot.get());
        }
    }
}

/// The payload of a host value.
fn host_ref(value: &Value) -> &JsHost {
    native::get::<JsHost>(value).expect("a JS host")
}

/// Records a new heap edge in the owner host.
pub(super) fn barrier(rt: &Rt, hv: Value) {
    if let Some(object) = objects::object_of(hv) {
        rt.barrier_object(object);
    }
}

fn set_slot(rt: &Rt, hv: Value, index: usize, value: Value) {
    host_ref(&hv).slots[index].set(value);
    barrier(rt, hv);
}

/// This thread's host, if one exists.
fn existing(vm: &VmThread) -> Option<Value> {
    let value = vm.state(&JS_HOST_KEY);
    native::get::<JsHost>(&value).is_some().then_some(value)
}

/// Capturing a context before the first job or `enterWith` does not create a host.
pub(super) fn async_frame(vm: &VmThread) -> Value {
    existing(vm).map_or(Value::UNDEFINED, |hv| host_ref(&hv).slot(S_ASYNC_FRAME))
}

fn set_frame(rt: &Rt, hv: Value, frame: Value) {
    let slot = &host_ref(&hv).slots[S_ASYNC_FRAME];
    if slot.replace(frame) != frame && frame.is_heap() {
        barrier(rt, hv);
    }
}

/// A callback may install a different context even if it started in the current one.
/// Keep a displaced managed frame alive until the callback (including error handling) exits.
fn in_frame<R>(vm: &mut VmThread, hv: Value, frame: Value, f: impl FnOnce(&mut VmThread) -> R) -> R {
    let prior = host_ref(&hv).slot(S_ASYNC_FRAME);
    let run = |vm: &mut VmThread| {
        set_frame(&vm.rt, hv, frame);
        let result = f(vm);
        set_frame(&vm.rt, hv, prior);
        result
    };
    if prior.is_heap() {
        abi::rooted(vm, 1, |vm, roots| {
            roots.set(0, prior);
            run(vm)
        })
    } else {
        run(vm)
    }
}

/// Whether a known scheduler-owned continuation can skip a primitive await job.
/// Sample at the await itself, after any user code in the running frame.
#[inline]
pub(super) fn can_elide_await(vm: &VmThread) -> bool {
    let hv = vm.state(&JS_HOST_KEY);
    let Some(host) = native::get::<JsHost>(&hv) else {
        return false;
    };
    host.draining.get()
        && !host.exit_requested.get()
        && !host.jobs_pending()
        && promise::pristine_then(vm)
}

/// This thread's host, created on first use (registering the thread-exit checkpoint).
///
/// # Errors
/// Allocation and type-creation failures.
pub(crate) fn host_value(vm: &mut VmThread) -> PyResult<Value> {
    if let Some(value) = existing(vm) {
        return Ok(value);
    }
    let ty = host_type(vm)?;
    let value = native::alloc(&mut vm.rt, ty, JsHost::new())?;
    vm.set_state(&JS_HOST_KEY, value);
    vm.add_thread_exit_hook(on_thread_exit);
    LazyLock::force(&EPOCH);
    Ok(value)
}

fn host_type(vm: &mut VmThread) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(&JS_HOST_TYPE) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "Host",
            module: "js",
            doc: Some("The JavaScript job queues and timers of one thread."),
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&JS_HOST_TYPE, ty);
    Ok(ty)
}

/// The address `park`/`unpark_all` use for the host's waits.
fn park_key() -> usize {
    core::ptr::addr_of!(JS_HOST_KEY) as usize
}

/// The asyncio loop running on this thread, if any.
pub(crate) fn running_loop(vm: &VmThread) -> Option<Value> {
    let running = vm.state(&crate::coro::ASYNCIO_RUNNING_LOOP);
    (!running.is_unbound() && !running.is_none()).then_some(running)
}

/// `obj.<method>(*args)` for a static method name.
fn call_named(rt: &mut Rt, obj: Value, method: &'static str, args: &[Value]) -> PyResult<Value> {
    let key = name(rt, method)?;
    let function = attribute::getattr(rt, obj, key)?;
    call::call(rt, function, args, Value::NONE)
}

/// Whether the pending exception must propagate (never reported as a JS error).
fn uncatchable_pending(rt: &Rt) -> bool {
    rt.pending_matches(Exc::KeyboardInterrupt) || rt.pending_matches(Exc::SystemExit)
}

/// Swallows a catchable pending exception (a scheduling call on a closed loop); keeps an
/// uncatchable one.
fn ignore_catchable(vm: &mut VmThread) -> PyResult<()> {
    if uncatchable_pending(&vm.rt) {
        return Err(vm.rt.raised());
    }
    vm.rt.clear_exception();
    Ok(())
}

// ---------------------------------------------------------------------------------------
// The state API (host_asyncio, run_ts_main, the CLI).
// ---------------------------------------------------------------------------------------

/// Marks this thread's host TypeScript-hosted (uncaught errors print and stop the program).
///
/// # Errors
/// Allocation failures.
pub fn set_ts_hosted(vm: &mut VmThread) -> PyResult<()> {
    let hv = host_value(vm)?;
    host_ref(&hv).ts_hosted.set(true);
    Ok(())
}

/// Whether this thread's host is TypeScript-hosted.
pub(crate) fn is_ts_hosted(vm: &VmThread) -> bool {
    existing(vm).is_some_and(|hv| host_ref(&hv).ts_hosted.get())
}

/// Whether the host asked the program to stop (an uncaught error in TypeScript-hosted mode).
pub(crate) fn exit_requested(vm: &VmThread) -> bool {
    existing(vm).is_some_and(|hv| host_ref(&hv).exit_requested.get())
}

/// The native filesystem completion queue owned by this host.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) fn fs_completions(host: &Value) -> &RefCell<Option<super::fs_native::CompletionSource>> {
    &host_ref(host).fs_completions
}

/// The remote task queue owned by this host.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn remote_source(host: &Value) -> &RefCell<Option<super::remote::RemoteSource>> {
    &host_ref(host).remote
}

/// Makes the host `hv` drive `driver`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn set_driver(hv: &Value, driver: &'static super::remote::LoopDriver) {
    host_ref(hv).driver.set(Some(driver));
}

/// Runs the loop driver once (not re-entrantly), then a checkpoint for what it queued.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn drive(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let h = host_ref(&hv);
    let Some(driver) = h.driver.get() else { return Ok(()) };
    if h.driving.get() {
        return Ok(());
    }
    h.driving.set(true);
    let outcome = (driver.run)(vm);
    host_ref(&hv).driving.set(false);
    outcome?;
    checkpoint(vm)
}

/// Whether the loop driver keeps the host alive.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn driver_alive(h: &JsHost) -> bool {
    h.driver.get().is_some_and(|driver| (driver.alive)())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn driver_alive(_: &JsHost) -> bool {
    false
}

/// When the loop driver's next timer is due.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn driver_deadline(h: &JsHost) -> Option<Instant> {
    h.driver.get().and_then(|driver| (driver.timeout)()).map(|delay| Instant::now() + delay)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn driver_deadline(_: &JsHost) -> Option<Instant> {
    None
}

/// Adds (`hold`) or releases one unit of external work keeping this thread's host alive.
///
/// # Errors
/// Allocation failures of the host; `OverflowError`/`SystemError` for counter misuse.
pub(super) fn add_external_work(vm: &mut VmThread, hold: bool) -> PyResult<()> {
    let hv = host_value(vm)?;
    let h = host_ref(&hv);
    let count = if hold {
        h.external_work.get().checked_add(1)
            .ok_or_else(|| vm.rt.raise(Exc::OverflowError, "too many pending host operations"))?
    } else {
        h.external_work.get().checked_sub(1)
            .ok_or_else(|| vm.rt.raise(Exc::SystemError, "unbalanced host work release"))?
    };
    if hold && let Some(loop_) = running_loop(vm) {
        set_slot(&vm.rt, hv, S_ATTACHED_LOOP, loop_);
    }
    h.external_work.set(count);
    Ok(())
}

/// Reports the pending exception as an uncaught error of the host (the `internal:loop`
/// handler, Node's `uncaughtException`); uncatchable exceptions propagate.
///
/// # Errors
/// Uncatchable exceptions.
pub(crate) fn report_pending_uncaught(vm: &mut VmThread) -> PyResult<()> {
    uncaught_pending(vm)
}

/// The descriptor reactor owned by this host (ADR 0185).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn reactor(host: &Value) -> &RefCell<Option<super::reactor::Reactor>> {
    &host_ref(host).reactor
}

/// Records the reactor's wake-up descriptor for other threads ([`reactor_wake`]).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn set_reactor_wake(host: &Value, fd: i32) {
    host_ref(host).reactor_wake.store(fd, AtomicOrdering::Release);
}

/// The reactor's wake-up descriptor, -1 when the host has no reactor.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn reactor_wake(host: &Value) -> i32 {
    host_ref(host).reactor_wake.load(AtomicOrdering::Acquire)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn reactor_referenced(hv: &Value) -> bool {
    host_ref(hv).reactor.borrow().as_ref().is_some_and(super::reactor::Reactor::is_referenced)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn reactor_referenced(_: &Value) -> bool {
    false
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn reactor_watching(hv: &Value) -> bool {
    host_ref(hv).reactor.borrow().as_ref().is_some_and(super::reactor::Reactor::has_watches)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn reactor_watching(_: &Value) -> bool {
    false
}

/// Runs the callbacks of ready descriptors and exited children (never waits), then the loop
/// driver (Node-API's libuv loop) once.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn run_io(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    super::reactor::dispatch(vm, hv)?;
    drive(vm, hv)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn run_io(_: &mut VmThread, _: Value) -> PyResult<()> {
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
/// Calls the I/O callback `callback(argument)` as a macrotask: an error it throws is
/// uncaught, and a checkpoint follows.
///
/// # Errors
/// Uncatchable exceptions.
pub(super) fn run_io_callback(vm: &mut VmThread, hv: Value, frame: Value, callback: Value, argument: Value) -> PyResult<()> {
    in_frame(vm, hv, frame, |vm| {
        call_this(&mut vm.rt, callback, Value::UNDEFINED, &[argument])
            .map(drop)
            .or_else(|_| uncaught_pending(vm))
    })?;
    checkpoint(vm)
}

/// `Bun.unsafe.gcAggressionLevel(level)`: sets the level (0, 1 or 2; anything else keeps it)
/// and returns the previous one.
#[cfg(any(target_os = "macos", target_os = "linux"))]
///
/// # Errors
/// Allocation failures.
pub(super) fn gc_aggression(vm: &mut VmThread, level: Option<i32>) -> PyResult<i32> {
    let hv = host_value(vm)?;
    let h = host_ref(&hv);
    let previous = h.gc_aggression.get();
    if let Some(level @ 0..=2) = level {
        h.gc_aggression.set(level);
    }
    Ok(previous)
}

/// The collection `gcAggressionLevel` asks for after a loop turn.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn aggressive_collection(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    match host_ref(&hv).gc_aggression.get() {
        0 => Ok(()),
        level => super::spawn_native::collect_garbage(vm, level == 2).map(drop),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn aggressive_collection(_: &mut VmThread, _: Value) -> PyResult<()> {
    Ok(())
}

/// Nothing keeps the host alive: no referenced active timer or immediate, no pending resume
/// and empty job queues.
pub(crate) fn is_idle(vm: &VmThread) -> bool {
    existing(vm).is_none_or(|hv| {
        let h = host_ref(&hv);
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if super::fs_native::has_pending(&hv) {
            return false;
        }
        h.refs.get() == 0
            && h.resumes.get() == 0
            && h.external_work.get() == 0
            && !h.jobs_pending()
            && !reactor_referenced(&hv)
            && !driver_alive(h)
    })
}

/// Whether `callback` is one of the host's asyncio callbacks (drain, wake-up).
pub(crate) fn is_host_callback(callback: Value) -> bool {
    descr::native_def(callback)
        .is_some_and(|def| core::ptr::eq(def, &DRAIN_DEF) || core::ptr::eq(def, &WAKE_DEF))
}

fn request_exit(hv: Value, code: i32) {
    let h = host_ref(&hv);
    h.exit_requested.set(true);
    h.exit_code.set(code);
}

// ---------------------------------------------------------------------------------------
// Queues.
// ---------------------------------------------------------------------------------------

/// Enqueues a microtask (promise jobs, `queueMicrotask`).
///
/// # Errors
/// Allocation failures and uncatchable exceptions of scheduling a drain.
pub(crate) fn enqueue(vm: &mut VmThread, job: Job) -> PyResult<()> {
    let hv = host_value(vm)?;
    let frame = host_ref(&hv).slot(S_ASYNC_FRAME);
    enqueue_in_frame(vm, hv, job, frame)
}

/// Schedules a promise reaction in the context captured at registration.
pub(super) fn enqueue_reaction(vm: &mut VmThread, job: Job, frame: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    enqueue_in_frame(vm, hv, job, frame)
}

fn enqueue_in_frame(vm: &mut VmThread, hv: Value, job: Job, frame: Value) -> PyResult<()> {
    host_ref(&hv).microtasks.borrow_mut().push_back(ScheduledJob { job, frame });
    barrier(&vm.rt, hv);
    request_drain(vm, hv)
}

/// `queueMicrotask(f)`: calls `f()` from the next checkpoint; its errors are uncaught.
///
/// # Errors
/// As [`enqueue`].
pub(crate) fn queue_microtask(vm: &mut VmThread, function: Value) -> PyResult<()> {
    let u = Value::UNDEFINED;
    enqueue(vm, Job { kind: JobKind::Callback, v: [function, u, u, u] })
}

/// Resumes `driver` (`asyncfn::step` with `Send(None)`) from the next checkpoint.
///
/// # Errors
/// As [`enqueue`].
pub(crate) fn enqueue_resume(vm: &mut VmThread, driver: Value) -> PyResult<()> {
    let u = Value::UNDEFINED;
    enqueue(vm, Job { kind: JobKind::Resume, v: [driver, u, u, u] })
}

/// Resumes `driver` as a macrotask (an immediate): a bare `yield` of a JS-driven Python
/// awaitable lets timers and I/O run first.
///
/// # Errors
/// Allocation failures and uncatchable exceptions of arming the loop wake-up.
pub(crate) fn enqueue_immediate_resume(vm: &mut VmThread, driver: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    let h = host_ref(&hv);
    let u = Value::UNDEFINED;
    let job = Job { kind: JobKind::Resume, v: [driver, u, u, u] };
    h.immediates.borrow_mut().push_back(ScheduledJob { job, frame: h.slot(S_ASYNC_FRAME) });
    h.resumes.set(h.resumes.get() + 1);
    barrier(&vm.rt, hv);
    arm_if_running(vm, hv)
}

/// `process.nextTick(f, ...args)`: runs before the promise jobs of the checkpoint.
fn enqueue_tick(vm: &mut VmThread, function: Value, args: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    let u = Value::UNDEFINED;
    let h = host_ref(&hv);
    let job = Job { kind: JobKind::Callback, v: [function, args, u, u] };
    h.ticks.borrow_mut().push_back(ScheduledJob { job, frame: h.slot(S_ASYNC_FRAME) });
    barrier(&vm.rt, hv);
    request_drain(vm, hv)
}

/// Lists a promise rejected without handlers for the end-of-checkpoint report.
///
/// # Errors
/// Allocation failures.
pub(crate) fn track_rejection(vm: &mut VmThread, p: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    host_ref(&hv).unhandled.borrow_mut().push_back(p);
    barrier(&vm.rt, hv);
    Ok(())
}

/// A resolving function called on a thread other than its promise's: posts the settlement
/// to the owner host's inbox and wakes the owner (its parked loop, or its asyncio loop).
/// False when the caller is the owner and must settle itself.
///
/// # Errors
/// Uncatchable exceptions of waking the owner's asyncio loop.
pub(crate) fn post_to_owner(vm: &mut VmThread, owner: Value, p: Value, fulfil: bool, value: Value) -> PyResult<bool> {
    if native::get::<JsHost>(&owner).is_none() || vm.state(&JS_HOST_KEY) == owner {
        return Ok(false);
    }
    let h = host_ref(&owner);
    let u = Value::UNDEFINED;
    let job = Job { kind: JobKind::Settle(fulfil), v: [p, value, u, u] };
    h.inbox.borrow_mut().push(ScheduledJob { job, frame: Value::UNDEFINED });
    barrier(&vm.rt, owner);
    vm.unpark_all(park_key());
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    super::fs_native::notify(&owner);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    super::reactor::notify(&owner);
    let attached = h.slot(S_ATTACHED_LOOP);
    if !attached.is_none() {
        let drain = host_function(vm, owner, S_DRAIN_FN, &DRAIN_DEF)?;
        if call_named(&mut vm.rt, attached, "call_soon_threadsafe", &[drain]).is_err() {
            ignore_catchable(vm)?;
        }
    }
    Ok(true)
}

/// Moves the inbox into the microtask queue, in posting order.
fn take_inbox(rt: &Rt, hv: Value) {
    let h = host_ref(&hv);
    let mut inbox = h.inbox.borrow_mut();
    if inbox.is_empty() {
        return;
    }
    h.microtasks.borrow_mut().extend(inbox.drain(..));
    drop(inbox);
    barrier(rt, hv);
}

// ---------------------------------------------------------------------------------------
// Adopted awaitables and `import()` evaluations.
// ---------------------------------------------------------------------------------------

/// The promise `asyncfn::to_promise` adopted the Python awaitable `awaitable` into on this
/// thread, if it did ([`remember_adoption`]).
pub(crate) fn adopted(vm: &VmThread, awaitable: Value) -> Option<Value> {
    let hv = existing(vm)?;
    let (reference, p) = host_ref(&hv).adopted.borrow().get(&awaitable.id()).copied()?;
    let target = Gc::<WeakRef>::downcast(reference).and_then(|reference| reference.target());
    (target == Some(awaitable)).then_some(p)
}

/// Remembers `p` as the promise `awaitable` was adopted into, so that every later conversion
/// (another `.then`, an `await`) shares it instead of awaiting the awaitable again. The entry
/// is weakly keyed and lasts while `awaitable` lives; an awaitable without weak reference
/// support is not remembered. The entries of dead awaitables are dropped whenever the table
/// size reaches a power of two.
///
/// # Errors
/// Allocation failures.
pub(crate) fn remember_adoption(vm: &mut VmThread, awaitable: Value, p: Value) -> PyResult<()> {
    if !weakref::supports(&vm.rt, awaitable) {
        return Ok(());
    }
    let hv = host_value(vm)?;
    let ty = awaitable_ref_type(vm)?;
    let reference = weakref::allocate(&mut vm.rt, ty, awaitable, Value::NONE, WeakKind::Other)?;
    let reference = reference.value(&vm.rt);
    let mut adopted = host_ref(&hv).adopted.borrow_mut();
    let count = adopted.len();
    if count >= 32 && count.is_power_of_two() {
        adopted.retain(|_, (reference, _)| {
            Gc::<WeakRef>::downcast(*reference).and_then(|weak| weak.target()).is_some()
        });
    }
    adopted.insert(awaitable.id(), (reference, p));
    drop(adopted);
    barrier(&vm.rt, hv);
    Ok(())
}

/// The weak reference type of the adoption table, created on first use.
fn awaitable_ref_type(vm: &mut VmThread) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(&JS_AWAITABLE_REF_TYPE) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "AwaitableRef",
            module: "js",
            doc: None,
            layout: weakref::layout(),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&JS_AWAITABLE_REF_TYPE, ty);
    Ok(ty)
}

/// Runs `load`, the module load of an `import()` the running frame makes, with [`block_on`]
/// leaving the top-level await of the module it loads pending instead of waiting for it: that
/// evaluation is the `import()`'s to await, so `import()` never blocks (and works while an
/// asyncio loop runs). The modules that module imports statically are still waited for, as
/// every synchronous import is. Returns the module and its evaluation promise unless that
/// fulfilled: pending, or rejected (every later `import()` of a module whose top-level await
/// failed rejects with the same reason).
///
/// # Errors
/// What `load` raises, and allocation failures.
pub(crate) fn load_deferring_evaluation(
    vm: &mut VmThread,
    load: impl FnOnce(&mut VmThread) -> PyResult<Value>,
) -> PyResult<(Value, Option<Value>)> {
    let hv = host_value(vm)?;
    let importer = vm.python_frames().next().map_or(0, |frame| frame.base as usize);
    let saved_frame = host_ref(&hv).import_frame.replace(importer);
    let saved_evaluation = host_ref(&hv).slot(S_IMPORT_EVALUATION);
    set_slot(&vm.rt, hv, S_IMPORT_EVALUATION, Value::NONE);
    let outcome = load(vm);
    host_ref(&hv).import_frame.set(saved_frame);
    let deferred = host_ref(&hv).slot(S_IMPORT_EVALUATION);
    set_slot(&vm.rt, hv, S_IMPORT_EVALUATION, saved_evaluation);
    let module = outcome?;
    let mut evaluations = host_ref(&hv).evaluations.borrow_mut();
    if !deferred.is_none() {
        evaluations.insert(module.id(), (module, deferred));
        drop(evaluations);
        barrier(&vm.rt, hv);
        return Ok((module, Some(deferred)));
    }
    let Some(&(_, evaluation)) = evaluations.get(&module.id()) else {
        return Ok((module, None));
    };
    if promise::state(&vm.rt, evaluation) == PromiseState::Fulfilled {
        evaluations.remove(&module.id());
        return Ok((module, None));
    }
    if evaluating_now(&vm.rt, evaluation) {
        return Ok((module, None));
    }
    Ok((module, Some(evaluation)))
}

/// For a synchronous importer of the cached `module`: waits for its top-level await when an
/// `import()` or an asynchronous importer left it pending ([`block_on`]: its rejection is
/// raised), unless the evaluation is running now, below on this stack (an import cycle, which
/// gets the partial module, as every cyclic import does).
///
/// # Errors
/// As [`block_on`].
pub(crate) fn finish_cached_import(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let Some(hv) = existing(vm) else {
        return Ok(());
    };
    let entry = host_ref(&hv).evaluations.borrow().get(&module.id()).copied();
    let Some((_, evaluation)) = entry else {
        return Ok(());
    };
    if promise::state(&vm.rt, evaluation) == PromiseState::Fulfilled {
        host_ref(&hv).evaluations.borrow_mut().remove(&module.id());
        return Ok(());
    }
    if evaluating_now(&vm.rt, evaluation) {
        return Ok(());
    }
    block_on(vm, evaluation).map(drop)
}

/// Whether the module body driven by the evaluation promise `evaluation` is executing now (it
/// is on this stack: the import is part of an import cycle).
fn evaluating_now(rt: &Rt, evaluation: Value) -> bool {
    crate::generator::AnyGen::downcast(promise::driven(rt, evaluation))
        .is_some_and(|body| body.state() == crate::generator::GenState::Running)
}

/// Whether [`block_on`] leaves the pending evaluation `p` to the `import()` in progress
/// ([`load_deferring_evaluation`]), recording it there: `p` is the evaluation of the module
/// that `import()` loads when no module body runs between the importing frame and here. A
/// module body in between (a TS module's static import, a Python module's `import`, possibly
/// below importlib's frames) is a synchronous importer, which waits. A deferred evaluation
/// counts as handled: its rejection rejects the `import()`.
fn defer_to_import(vm: &VmThread, p: Value) -> bool {
    let Some(hv) = existing(vm) else {
        return false;
    };
    let h = host_ref(&hv);
    let importer = h.import_frame.get();
    if importer == 0 || !h.slot(S_IMPORT_EVALUATION).is_none() {
        return false;
    }
    for frame in vm.python_frames() {
        if frame.base as usize == importer {
            promise::mark_handled(&vm.rt, p);
            set_slot(&vm.rt, hv, S_IMPORT_EVALUATION, p);
            return true;
        }
        let name = Gc::<Str>::exact(frame.function.code().name());
        if name.is_some_and(|name| matches!(string::narrow_units(&name), Some(b"<module>"))) {
            return false;
        }
    }
    false
}

// ---------------------------------------------------------------------------------------
// Checkpoints.
// ---------------------------------------------------------------------------------------

/// Runs a microtask checkpoint: `nextTick` callbacks, then promise jobs and microtasks,
/// until both queues are empty; then reports unhandled rejections. A no-op while a
/// checkpoint runs (the outer one continues) and without a host.
///
/// # Errors
/// Uncatchable exceptions (`KeyboardInterrupt`, `SystemExit`); the jobs left stay queued.
pub fn checkpoint(vm: &mut VmThread) -> PyResult<()> {
    let Some(hv) = existing(vm) else {
        return Ok(());
    };
    let h = host_ref(&hv);
    if h.draining.get() {
        return Ok(());
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let fs_pending = super::fs_native::has_pending(&hv);
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let fs_pending = false;
    if !fs_pending && !h.jobs_pending() && h.unhandled.borrow().is_empty() {
        return Ok(());
    }
    h.draining.set(true);
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let outcome = super::fs_native::drain(vm, hv).and_then(|()| drain(vm, hv));
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let outcome = drain(vm, hv);
    host_ref(&hv).draining.set(false);
    outcome
}

fn drain(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let h = host_ref(&hv);
    loop {
        take_inbox(&vm.rt, hv);
        // One posted native task per round, followed by the ticks and microtasks it queued
        // (Node drains them after every native callback).
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if !h.exit_requested.get() {
            super::remote::run_next(vm, hv)?;
        }
        loop {
            loop {
                if h.exit_requested.get() {
                    return Ok(());
                }
                let job = h.ticks.borrow_mut().pop_front();
                let Some(job) = job else { break };
                in_frame(vm, hv, job.frame, |vm| {
                    run_job(vm, job.job, false).or_else(|_| uncaught_pending(vm))
                })?;
            }
            if h.microtasks.borrow().is_empty() {
                break;
            }
            loop {
                if h.exit_requested.get() {
                    return Ok(());
                }
                let job = h.microtasks.borrow_mut().pop_front();
                let Some(job) = job else { break };
                in_frame(vm, hv, job.frame, |vm| run_job(vm, job.job, true))
                    .or_else(|_| uncaught_pending(vm))?;
            }
        }
        report_unhandled(vm, hv)?;
        if h.exit_requested.get() || !h.jobs_pending() {
            return Ok(());
        }
    }
}

/// Runs one job; the caller reports an escaping catchable error as uncaught.
///
/// A `microtask` of the microtask phase that resumes a JS-driven frame starts the persistent
/// job driver (`asyncfn::run_job_driver`, ADR 0196), which runs the following microtasks of
/// that kind in the same interpreter activation ([`pop_job_resumption`]), as this loop would.
fn run_job(vm: &mut VmThread, job: Job, microtask: bool) -> PyResult<()> {
    let resumption = if microtask && !vm.tracing_active() {
        asyncfn::job_resumption(&vm.rt, &job)
    } else {
        None
    };
    if let Some(resumption) = resumption {
        asyncfn::run_job_driver(vm, resumption)
    } else {
        match job.kind {
            JobKind::Reaction(..) | JobKind::ResolveThenable | JobKind::Settle(_) => {
                promise::run_job(vm, &job)
            }
            JobKind::Resume => asyncfn::step(vm, job.v[0], StepInput::Send(Value::NONE)),
            JobKind::AsyncIteratorItem => asyncfn::resume_boxed_item(vm, job.v[0], job.v[3]),
            JobKind::Callback => call_with_args(vm, job.v[0], Value::UNDEFINED, job.v[1]),
            JobKind::Immediate => Ok(()),
        }
    }
}

/// Pops the next microtask when the persistent job driver can run it in place of the frame it
/// just finished (`asyncfn::job_resumption`), its frame fitting `room` value-stack slots and
/// the recursion limit; `None`, leaving the queue alone, otherwise or once an exit is
/// requested. Only the job driver calls this, between two microtasks of the microtask phase
/// of [`drain`] (whose loop would run that microtask next).
pub(crate) fn pop_job_resumption(vm: &mut VmThread, room: usize) -> Option<asyncfn::JobResumption> {
    let hv = existing(vm)?;
    let h = host_ref(&hv);
    if h.exit_requested.get() {
        return None;
    }
    let job = *h.microtasks.borrow().front()?;
    let resumption = asyncfn::job_resumption(&vm.rt, &job.job)?;
    if resumption.object.nslots() + FRAME_HEADER_SLOTS > room
        || vm.rt.th.depth >= vm.rt.th.recursion_limit()
    {
        return None;
    }
    h.microtasks.borrow_mut().pop_front();
    set_frame(&vm.rt, hv, job.frame);
    Some(resumption)
}

/// Calls `function` with `this` and the arguments tuple `args` (`undefined`: none).
fn call_with_args(vm: &mut VmThread, function: Value, this: Value, args: Value) -> PyResult<()> {
    match Gc::<Tuple>::exact(args) {
        Some(items) => call_this(&mut vm.rt, function, this, tuple::as_slice(&items)),
        None => call_this(&mut vm.rt, function, this, &[]),
    }
    .map(drop)
}

// ---------------------------------------------------------------------------------------
// Errors.
// ---------------------------------------------------------------------------------------

/// Reports the pending exception as uncaught; uncatchable ones propagate.
fn uncaught_pending(vm: &mut VmThread) -> PyResult<()> {
    if uncatchable_pending(&vm.rt) {
        return Err(vm.rt.raised());
    }
    let exception = vm.rt.take_exception();
    report_uncaught(vm, exception)
}

/// An uncaught error from a callback, tick, timer or immediate: the `internal:loop`
/// uncaught handler, else the default (TS-hosted: print `Uncaught …` and stop with exit
/// code 1; Python-hosted: `sys.unraisablehook`).
fn report_uncaught(vm: &mut VmThread, exception: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    let handler = host_ref(&hv).slot(S_UNCAUGHT);
    if is_callable(&vm.rt, handler) {
        let reason = promise::unwrap_thrown(&vm.rt, exception);
        if call_this(&mut vm.rt, handler, Value::UNDEFINED, &[reason]).is_ok() {
            return Ok(());
        }
        if uncatchable_pending(&vm.rt) {
            return Err(vm.rt.raised());
        }
        let failure = vm.rt.take_exception();
        return default_uncaught(vm, hv, failure);
    }
    default_uncaught(vm, hv, exception)
}

fn default_uncaught(vm: &mut VmThread, hv: Value, exception: Value) -> PyResult<()> {
    if host_ref(&hv).ts_hosted.get() {
        let reason = promise::unwrap_thrown(&vm.rt, exception);
        report_fatal_reason(vm, hv, reason, "Uncaught")?;
        request_exit(hv, 1);
        return Ok(());
    }
    traceback::report_unraisable_exception(vm, exception, Value::NONE, "Exception ignored in a JavaScript callback");
    Ok(())
}

/// A rejected main-module evaluation (TS-hosted): print `Uncaught …`, exit code 1.
///
/// # Errors
/// Allocation failures.
pub(crate) fn report_main_rejection(vm: &mut VmThread, reason: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    report_fatal_reason(vm, hv, reason, "Uncaught")?;
    request_exit(hv, 1);
    Ok(())
}

/// An error that stops a TS-hosted program, `reason` being the thrown value: the fatal hook
/// when one is set (a worker posts it to its parent), else `<prefix> <reason>` on stderr.
/// A hook that throws falls back to printing.
///
/// # Errors
/// Uncatchable exceptions of the hook.
fn report_fatal_reason(vm: &mut VmThread, hv: Value, reason: Value, prefix: &str) -> PyResult<()> {
    let hook = host_ref(&hv).slot(S_FATAL);
    if is_callable(&vm.rt, hook) {
        if call_this(&mut vm.rt, hook, Value::UNDEFINED, &[reason]).is_ok() {
            return Ok(());
        }
        ignore_catchable(vm)?;
    }
    let text = format!("{prefix} {}\n", format_reason(vm, reason));
    traceback::write_to_sys_stderr(vm, &text);
    Ok(())
}

/// The exception a TS-hosted main ended with (its body threw, or the runtime failed):
/// reported as [`report_fatal_reason`] reports an uncaught error. For a worker's main,
/// which has no CLI to print it.
///
/// # Errors
/// Uncatchable exceptions of the fatal hook; allocation failures.
pub(crate) fn report_fatal(vm: &mut VmThread, exception: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    let reason = promise::unwrap_thrown(&vm.rt, exception);
    report_fatal_reason(vm, hv, reason, "Uncaught")
}

/// Reports the promises rejected in this checkpoint that are still unhandled, once each.
fn report_unhandled(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let h = host_ref(&hv);
    let count = h.unhandled.borrow().len();
    for _ in 0..count {
        if h.exit_requested.get() {
            return Ok(());
        }
        let p = h.unhandled.borrow_mut().pop_front();
        let Some(p) = p else { break };
        if promise::take_unhandled(&vm.rt, p) {
            report_rejection(vm, hv, p)?;
        }
    }
    Ok(())
}

/// One unhandled rejection: the `internal:loop` handler (`handler(reason, promise)`, a
/// truthy result handles it), else the default (TS-hosted: print
/// `Uncaught (in promise) …` and stop with exit code 1; Python-hosted: unraisable).
fn report_rejection(vm: &mut VmThread, hv: Value, p: Value) -> PyResult<()> {
    let reason = promise::result(&vm.rt, p);
    let handler = host_ref(&hv).slot(S_REJECTION);
    if is_callable(&vm.rt, handler) {
        match call_this(&mut vm.rt, handler, Value::UNDEFINED, &[reason, p]) {
            Ok(handled) if js_truthy(handled) => return Ok(()),
            Ok(_) => {}
            Err(_) => {
                if uncatchable_pending(&vm.rt) {
                    return Err(vm.rt.raised());
                }
                vm.rt.clear_exception();
            }
        }
    }
    if host_ref(&hv).ts_hosted.get() {
        report_fatal_reason(vm, hv, reason, "Uncaught (in promise)")?;
        request_exit(hv, 1);
        return Ok(());
    }
    let exception = promise::wrap_thrown(&mut vm.rt, reason)?;
    traceback::report_unraisable_exception(vm, exception, p, "Unhandled promise rejection");
    Ok(())
}

/// The text of an uncaught reason: `name: message` for a JS error, the traceback of a
/// Python exception, the inspected value otherwise.
fn format_reason(vm: &mut VmThread, reason: Value) -> String {
    if is_js_instance(&vm.rt, reason, &JS_ERROR_TYPE) {
        match super::globals::error_text(&mut vm.rt, reason) {
            Ok(text) => {
                if let Some(text) = Gc::<Str>::exact(text) {
                    return rust_text(text);
                }
            }
            Err(_) => vm.rt.clear_exception(),
        }
    }
    let base = vm.rt.ty(BuiltinType::BaseException);
    if reason.is_heap() && mro::is_subtype(vm.rt.type_of(reason), base) {
        return traceback::format_exception(vm, reason).trim_end().to_owned();
    }
    super::globals::inspect(&mut vm.rt, reason, 1).unwrap_or_else(|_| {
        vm.rt.clear_exception();
        "<unprintable value>".to_owned()
    })
}

// ---------------------------------------------------------------------------------------
// Timers and immediates.
// ---------------------------------------------------------------------------------------

/// Handle fields.
const H_ID: u32 = 0;
const H_CALLBACK: u32 = 1;
const H_ARGS: u32 = 2;
const H_DELAY: u32 = 3;
const H_FLAGS: u32 = 4;
const H_SEQ: u32 = 5;
const H_HOST: u32 = 6;
const H_FRAME: u32 = 7;
const H_DICT: u16 = 8;
const HANDLE_FIELDS: u16 = 9;

/// Handle flags.
const REPEAT: i64 = 1;
const REFED: i64 = 1 << 1;
const ACTIVE: i64 = 1 << 2;
const IMMEDIATE: i64 = 1 << 3;
const CLEARED: i64 = 1 << 4;

const fn small(value: i64) -> Value {
    Value::int(value).expect("small ints are immediate")
}

fn int_field(rt: &Rt, handle: Value, field: u32) -> i64 {
    let value = instance::field(rt, handle, field);
    if value.is_int() { value.as_int() } else { 0 }
}

fn flags(rt: &Rt, handle: Value) -> i64 {
    int_field(rt, handle, H_FLAGS)
}

fn set_flags(rt: &Rt, handle: Value, value: i64) {
    instance::set_field(rt, handle, H_FLAGS, small(value));
}

/// The delay of a timeout handle.
fn delay_of(rt: &Rt, handle: Value) -> Duration {
    let value = instance::field(rt, handle, H_DELAY);
    let ms = if value.is_float() { value.as_f64() } else if value.is_int() { value.as_int() as f64 } else { 1.0 };
    Duration::from_secs_f64(ms / 1000.0)
}

/// Whether `value` is a timer or immediate handle.
fn is_handle(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_TIMEOUT_TYPE) || is_js_instance(rt, value, &JS_IMMEDIATE_TYPE)
}

/// Whether a heap entry still stands for its handle's schedule.
fn live(rt: &Rt, entry: &TimerEntry) -> bool {
    flags(rt, entry.handle) & ACTIVE != 0
        && u64::try_from(int_field(rt, entry.handle, H_SEQ)).is_ok_and(|seq| seq == entry.seq)
}

fn next_deadline_of(rt: &Rt, h: &JsHost) -> Option<Instant> {
    if !h.immediates.borrow().is_empty() {
        return Some(Instant::now());
    }
    let driven = driver_deadline(h);
    let mut timers = h.timers.borrow_mut();
    while let Some(entry) = timers.peek() {
        if live(rt, entry) {
            return Some(driven.map_or(entry.deadline, |due| due.min(entry.deadline)));
        }
        timers.pop();
        h.stale.set(h.stale.get().saturating_sub(1));
    }
    driven
}

/// Marks a handle active (counted in `refs` when referenced; a timeout by id).
fn activate(rt: &Rt, hv: Value, handle: Value) {
    let f = flags(rt, handle);
    if f & ACTIVE != 0 {
        return;
    }
    set_flags(rt, handle, f | ACTIVE);
    let h = host_ref(&hv);
    if f & REFED != 0 {
        h.refs.set(h.refs.get() + 1);
    }
    if f & IMMEDIATE == 0 {
        h.ids.borrow_mut().insert(int_field(rt, handle, H_ID), handle);
        barrier(rt, hv);
    }
}

/// Marks a handle inactive; its heap entry (if any) goes stale.
fn deactivate(rt: &Rt, hv: Value, handle: Value) {
    let f = flags(rt, handle);
    if f & ACTIVE == 0 {
        return;
    }
    set_flags(rt, handle, f & !ACTIVE);
    let h = host_ref(&hv);
    if f & REFED != 0 {
        h.refs.set(h.refs.get().saturating_sub(1));
    }
    if f & IMMEDIATE == 0 {
        h.ids.borrow_mut().remove(&int_field(rt, handle, H_ID));
        h.stale.set(h.stale.get() + 1);
    }
}

/// Drops stale heap entries once they are most of the heap.
fn compact(rt: &Rt, h: &JsHost) {
    let stale = h.stale.get();
    let mut timers = h.timers.borrow_mut();
    if stale > 64 && stale * 2 > timers.len() {
        timers.retain(|entry| live(rt, entry));
        h.stale.set(0);
    }
}

/// (Re)schedules a timeout handle at `deadline` and activates it.
fn schedule_timer(vm: &mut VmThread, hv: Value, handle: Value, deadline: Instant) -> PyResult<()> {
    let h = host_ref(&hv);
    if flags(&vm.rt, handle) & ACTIVE != 0 {
        h.stale.set(h.stale.get() + 1);
    }
    let seq = h.next_seq.get() + 1;
    h.next_seq.set(seq);
    instance::set_field(&vm.rt, handle, H_SEQ, small(i64::try_from(seq).unwrap_or(i64::MAX)));
    activate(&vm.rt, hv, handle);
    compact(&vm.rt, h);
    h.timers.borrow_mut().push(TimerEntry { deadline, seq, handle });
    barrier(&vm.rt, hv);
    if vm.state(&JS_HOST_KEY) == hv {
        arm_if_running(vm, hv)?;
    }
    Ok(())
}

/// A new handle of `key`'s type owned by this thread's host.
fn new_handle(vm: &mut VmThread, key: &'static TypeKey, callback: Value, args: &[Value], delay: f64, f: i64) -> PyResult<(Value, Value)> {
    let hv = host_value(vm)?;
    let ty = registered(&mut vm.rt, key)?;
    let handle = instance::new(&mut vm.rt, ty)?;
    let args = tuple::from_slice(&mut vm.rt, args)?;
    let h = host_ref(&hv);
    let id = h.next_id.get() + 1;
    h.next_id.set(id);
    let rt = &vm.rt;
    instance::set_field(rt, handle, H_ID, small(id));
    instance::set_field(rt, handle, H_CALLBACK, callback);
    instance::set_field(rt, handle, H_ARGS, args);
    instance::set_field(rt, handle, H_DELAY, Value::from_f64(delay));
    instance::set_field(rt, handle, H_SEQ, small(0));
    instance::set_field(rt, handle, H_HOST, hv);
    if f & IMMEDIATE == 0 {
        instance::set_field(rt, handle, H_FRAME, h.slot(S_ASYNC_FRAME));
    }
    set_flags(rt, handle, f | REFED);
    Ok((hv, handle))
}

/// `setTimeout`/`setInterval`/`callLater`: a `Timeout` firing after `delay` ms.
fn new_timer(vm: &mut VmThread, callback: Value, delay: f64, repeat: bool, args: &[Value]) -> PyResult<Value> {
    let (hv, handle) = new_handle(vm, &JS_TIMEOUT_TYPE, callback, args, delay, if repeat { REPEAT } else { 0 })?;
    let deadline = Instant::now() + delay_of(&vm.rt, handle);
    schedule_timer(vm, hv, handle, deadline)?;
    Ok(handle)
}

/// `setImmediate`/`callSoon`: an `Immediate` running after the due timers.
fn new_immediate(vm: &mut VmThread, callback: Value, args: &[Value]) -> PyResult<Value> {
    let (hv, handle) = new_handle(vm, &JS_IMMEDIATE_TYPE, callback, args, 0.0, IMMEDIATE)?;
    activate(&vm.rt, hv, handle);
    let u = Value::UNDEFINED;
    let h = host_ref(&hv);
    let job = Job { kind: JobKind::Immediate, v: [handle, u, u, u] };
    h.immediates.borrow_mut().push_back(ScheduledJob { job, frame: h.slot(S_ASYNC_FRAME) });
    barrier(&vm.rt, hv);
    arm_if_running(vm, hv)?;
    Ok(handle)
}

/// `clearTimeout`/`clearInterval`/`clearImmediate`/`cancel()`.
fn clear_handle(rt: &Rt, handle: Value) {
    let hv = instance::field(rt, handle, H_HOST);
    if native::get::<JsHost>(&hv).is_none() {
        return;
    }
    let f = flags(rt, handle);
    set_flags(rt, handle, f | CLEARED);
    deactivate(rt, hv, handle);
}

/// Fires the timers due now, in (deadline, creation) order, each followed by a checkpoint.
fn run_due_timers(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let now = Instant::now();
    let h = host_ref(&hv);
    loop {
        if h.exit_requested.get() {
            return Ok(());
        }
        let entry = {
            let mut timers = h.timers.borrow_mut();
            match timers.peek() {
                Some(entry) if entry.deadline <= now => timers.pop(),
                _ => None,
            }
        };
        let Some(entry) = entry else { return Ok(()) };
        if !live(&vm.rt, &entry) {
            h.stale.set(h.stale.get().saturating_sub(1));
            continue;
        }
        fire_timer(vm, hv, entry.handle)?;
    }
}

/// Runs one due timer: a timeout deactivates first; an interval reschedules from the time
/// its callback started unless the callback cleared or refreshed it.
fn fire_timer(vm: &mut VmThread, hv: Value, handle: Value) -> PyResult<()> {
    let started = Instant::now();
    let f = flags(&vm.rt, handle);
    let seq = instance::field(&vm.rt, handle, H_SEQ);
    if f & REPEAT == 0 {
        deactivate(&vm.rt, hv, handle);
    }
    let callback = instance::field(&vm.rt, handle, H_CALLBACK);
    let args = instance::field(&vm.rt, handle, H_ARGS);
    let frame = instance::field(&vm.rt, handle, H_FRAME);
    in_frame(vm, hv, frame, |vm| {
        call_with_args(vm, callback, handle, args).or_else(|_| uncaught_pending(vm))
    })?;
    if f & REPEAT != 0
        && flags(&vm.rt, handle) & ACTIVE != 0
        && instance::field(&vm.rt, handle, H_SEQ) == seq
    {
        let deadline = started + delay_of(&vm.rt, handle);
        schedule_timer(vm, hv, handle, deadline)?;
    }
    checkpoint(vm)
}

/// Runs the immediates queued before this phase began, each followed by a checkpoint.
fn run_immediates(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let h = host_ref(&hv);
    let count = h.immediates.borrow().len();
    for _ in 0..count {
        if h.exit_requested.get() {
            return Ok(());
        }
        let job = h.immediates.borrow_mut().pop_front();
        let Some(job) = job else { break };
        let ScheduledJob { job, frame } = job;
        if job.kind == JobKind::Immediate && flags(&vm.rt, job.v[0]) & ACTIVE == 0 {
            continue;
        }
        in_frame(vm, hv, frame, |vm| {
            match job.kind {
                JobKind::Resume => {
                    h.resumes.set(h.resumes.get().saturating_sub(1));
                    asyncfn::step(vm, job.v[0], StepInput::Send(Value::NONE))
                }
                JobKind::Immediate => {
                    let handle = job.v[0];
                    deactivate(&vm.rt, hv, handle);
                    let callback = instance::field(&vm.rt, handle, H_CALLBACK);
                    let args = instance::field(&vm.rt, handle, H_ARGS);
                    call_with_args(vm, callback, handle, args)
                }
                _ => unreachable!("only immediates and resumptions enter this queue"),
            }
            .or_else(|_| uncaught_pending(vm))
        })?;
        checkpoint(vm)?;
    }
    Ok(())
}

/// One host turn under a running asyncio loop (the wake-up, `host_asyncio`): a checkpoint,
/// the due timers, the immediates, then the drain and wake-up re-armed on the running loop
/// for what remains.
///
/// # Errors
/// Uncatchable exceptions.
pub(crate) fn service(vm: &mut VmThread) -> PyResult<()> {
    let hv = host_value(vm)?;
    checkpoint(vm)?;
    run_due_timers(vm, hv)?;
    run_io(vm, hv)?;
    run_immediates(vm, hv)?;
    checkpoint(vm)?;
    if let Some(lp) = running_loop(vm) {
        attach(vm, lp)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// asyncio scheduling.
// ---------------------------------------------------------------------------------------

static DRAIN_DEF: MethodDef = MethodDef::method("_js_drain", NativeFn::NoArgs(drain_native));
static WAKE_DEF: MethodDef = MethodDef::method("_js_wake", NativeFn::NoArgs(wake_native));

/// The cached native function of `def` in host slot `index`.
fn host_function(vm: &mut VmThread, hv: Value, index: usize, def: &'static MethodDef) -> PyResult<Value> {
    let cached = host_ref(&hv).slot(index);
    if !cached.is_none() {
        return Ok(cached);
    }
    let function = descr::new_native_function(&mut vm.rt, def, Value::NONE)?;
    set_slot(&vm.rt, hv, index, function);
    Ok(function)
}

/// Schedules a checkpoint on the running loop once per batch.
fn request_drain(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    if host_ref(&hv).draining.get() {
        return Ok(());
    }
    let Some(lp) = running_loop(vm) else {
        return Ok(());
    };
    if host_ref(&hv).slot(S_DRAIN_LOOP) == lp {
        return Ok(());
    }
    schedule_drain(vm, hv, lp)
}

fn schedule_drain(vm: &mut VmThread, hv: Value, lp: Value) -> PyResult<()> {
    let drain = host_function(vm, hv, S_DRAIN_FN, &DRAIN_DEF)?;
    if call_named(&mut vm.rt, lp, "call_soon", &[drain]).is_err() {
        return ignore_catchable(vm);
    }
    set_slot(&vm.rt, hv, S_DRAIN_LOOP, lp);
    set_slot(&vm.rt, hv, S_ATTACHED_LOOP, lp);
    Ok(())
}

/// Attaches the host to the running loop `lp`: a drain when jobs wait, and the wake-up for
/// the earliest timer or immediate (timers created before the loop ran included).
///
/// # Errors
/// Allocation failures and uncatchable exceptions of the loop calls.
pub(crate) fn attach(vm: &mut VmThread, lp: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    set_slot(&vm.rt, hv, S_ATTACHED_LOOP, lp);
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    super::fs_native::attach(vm, hv, lp)?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    super::reactor::attach(vm, hv, lp)?;
    let h = host_ref(&hv);
    if !h.draining.get() && h.jobs_pending() && h.slot(S_DRAIN_LOOP) != lp {
        schedule_drain(vm, hv, lp)?;
    }
    arm(vm, hv, lp)
}

fn arm_if_running(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    match running_loop(vm) {
        Some(lp) => arm(vm, hv, lp),
        None => Ok(()),
    }
}

/// Arms (or moves earlier) the loop wake-up for the earliest pending timer or immediate.
fn arm(vm: &mut VmThread, hv: Value, lp: Value) -> PyResult<()> {
    let h = host_ref(&hv);
    let Some(deadline) = next_deadline_of(&vm.rt, h) else {
        return Ok(());
    };
    if h.slot(S_WAKE_LOOP) == lp && h.wake_deadline.get().is_some_and(|armed| armed <= deadline) {
        return Ok(());
    }
    let previous = h.slot(S_WAKE_HANDLE);
    if !previous.is_none() && call_named(&mut vm.rt, previous, "cancel", &[]).is_err() {
        ignore_catchable(vm)?;
    }
    let wake = host_function(vm, hv, S_WAKE_FN, &WAKE_DEF)?;
    let delay = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
    let scheduled = if delay == 0.0 {
        call_named(&mut vm.rt, lp, "call_soon", &[wake])
    } else {
        call_named(&mut vm.rt, lp, "call_later", &[Value::from_f64(delay), wake])
    };
    let Ok(handle) = scheduled else {
        return ignore_catchable(vm);
    };
    set_slot(&vm.rt, hv, S_WAKE_LOOP, lp);
    set_slot(&vm.rt, hv, S_WAKE_HANDLE, handle);
    set_slot(&vm.rt, hv, S_ATTACHED_LOOP, lp);
    h.wake_deadline.set(Some(deadline));
    Ok(())
}

/// The loop callback of a scheduled drain: one checkpoint.
fn drain_native(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    if let Some(hv) = existing(vm) {
        set_slot(&vm.rt, hv, S_DRAIN_LOOP, Value::NONE);
    }
    checkpoint(vm)?;
    Ok(Value::NONE)
}

/// The loop callback of the wake-up: [`service`].
fn wake_native(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    if let Some(hv) = existing(vm) {
        set_slot(&vm.rt, hv, S_WAKE_LOOP, Value::NONE);
        set_slot(&vm.rt, hv, S_WAKE_HANDLE, Value::NONE);
        host_ref(&hv).wake_deadline.set(None);
    }
    service(vm)?;
    Ok(Value::NONE)
}

// ---------------------------------------------------------------------------------------
// The TypeScript-hosted loop.
// ---------------------------------------------------------------------------------------

/// The recursion limit of a TypeScript-hosted program (raised to, never lowered): Node's
/// default stack holds about ten thousand plain JS frames. Recursion through native callbacks
/// (`sort` comparators, getters, async generator resumption) still stops earlier, at the
/// native stack budget, with the same catchable `RecursionError`.
pub const JS_RECURSION_LIMIT: u32 = 10_000;

/// Runs a TypeScript/JavaScript main program: marks this thread TypeScript-hosted, raises
/// the recursion limit to [`JS_RECURSION_LIMIT`], clears the host's exit status (a process
/// may run several mains), registers the asyncio host hook, runs `body` (a module body; its
/// `Err` is returned as is), then runs the event loop until idle. A promise returned by
/// `body` is the main module's evaluation promise: its rejection is an uncaught error, and
/// still pending at idle it is Node's unsettled top-level await (exit code 13). A nonzero
/// exit code (1 for an uncaught error or unhandled rejection, else `setExitCode`) raises
/// `SystemExit`.
///
/// # Errors
/// `body`'s errors, uncatchable exceptions, and `SystemExit` for a nonzero exit code.
pub fn run_ts_main(vm: &mut VmThread, body: impl FnOnce(&mut VmThread) -> PyResult<Value>) -> PyResult<()> {
    super::ensure_installed(vm)?;
    set_ts_hosted(vm)?;
    if vm.rt.thread().recursion_limit() < JS_RECURSION_LIMIT {
        vm.set_recursion_limit(JS_RECURSION_LIMIT);
    }
    let hv = host_value(vm)?;
    let h = host_ref(&hv);
    h.exit_requested.set(false);
    h.exit_code.set(0);
    crate::coro::register_asyncio_host_hook(super::host_asyncio::host_hook);
    let evaluation = body(vm)?;
    let main = promise::is_promise(&vm.rt, evaluation).then_some(evaluation);
    if let Some(p) = main {
        promise::watch_main(vm, p)?;
    }
    run_until_idle(vm)?;
    let hv = host_value(vm)?;
    let h = host_ref(&hv);
    let mut code = h.exit_code.get();
    if !h.exit_requested.get()
        && let Some(p) = main
        && promise::state(&vm.rt, p) == PromiseState::Pending
    {
        traceback::write_to_sys_stderr(vm, "Warning: Detected unsettled top-level await\n");
        code = 13;
    }
    let code = fire_exit(vm, hv, code)?;
    if code == 0 {
        return Ok(());
    }
    Err(vm.rt.raise(Exc::SystemExit, ErrArg::Value(small(i64::from(code)))))
}

/// Calls the `onExit` hook (Node's `exit` event) with the exit code of a program that ran
/// to its end; returns the code it chose (a hook that throws reports an uncaught error,
/// exit code 1).
fn fire_exit(vm: &mut VmThread, hv: Value, code: i32) -> PyResult<i32> {
    let hook = host_ref(&hv).slot(S_EXIT);
    if !is_callable(&vm.rt, hook) {
        return Ok(code);
    }
    set_slot(&vm.rt, hv, S_EXIT, Value::NONE);
    match call_this(&mut vm.rt, hook, Value::UNDEFINED, &[small(i64::from(code))]) {
        Ok(chosen) => {
            let chosen = js_to_number(&mut vm.rt, chosen)?;
            Ok(if chosen.is_finite() { (chosen as i64 & 0xff) as i32 } else { code })
        }
        Err(_) => {
            uncaught_pending(vm)?;
            Ok(1)
        }
    }
}

/// Runs the host until idle or an exit request: checkpoints, due timers, immediates,
/// `onIdle`, parking until the next deadline; after an asyncio upgrade the upgraded loop.
fn run_until_idle(vm: &mut VmThread) -> PyResult<()> {
    let hv = host_value(vm)?;
    loop {
        super::weak_refs::schedule_cleanups(vm)?;
        checkpoint(vm)?;
        if exit_requested(vm) {
            return Ok(());
        }
        if let Some(lp) = super::host_asyncio::upgraded_loop(vm) {
            super::host_asyncio::run_until_idle(vm, lp)?;
            checkpoint(vm)?;
            if exit_requested(vm) || (is_idle(vm) && { super::tsconfig::flush_diagnostics(vm); !fire_idle(vm, hv)? }) {
                return Ok(());
            }
            continue;
        }
        run_due_timers(vm, hv)?;
        run_io(vm, hv)?;
        run_immediates(vm, hv)?;
        aggressive_collection(vm, hv)?;
        if exit_requested(vm) {
            return Ok(());
        }
        // Cleanups of collections during these callbacks run before the loop can go idle.
        super::weak_refs::schedule_cleanups(vm)?;
        if is_idle(vm) {
            super::tsconfig::flush_diagnostics(vm);
            if fire_idle(vm, hv)? {
                continue;
            }
            return Ok(());
        }
        wait_for_work(vm, hv)?;
    }
}

/// Calls the `onIdle` hook (Node's `beforeExit`); true when it scheduled more work.
fn fire_idle(vm: &mut VmThread, hv: Value) -> PyResult<bool> {
    let hook = host_ref(&hv).slot(S_IDLE);
    if !is_callable(&vm.rt, hook) {
        return Ok(false);
    }
    if call_this(&mut vm.rt, hook, Value::UNDEFINED, &[]).is_err() {
        uncaught_pending(vm)?;
    }
    checkpoint(vm)?;
    Ok(!exit_requested(vm) && !is_idle(vm))
}

/// Parks the thread until the next deadline, a foreign-thread settlement, a filesystem
/// completion, a watched descriptor or child exit (ADR 0185) or a signal (whose Python
/// handler runs; `KeyboardInterrupt` propagates). Returns at once when work is due.
fn wait_for_work(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    vm.service_poll()?;
    let h = host_ref(&hv);
    if h.jobs_pending() {
        return Ok(());
    }
    let deadline = next_deadline_of(&vm.rt, h);
    if deadline.is_some_and(|due| due <= Instant::now()) {
        return Ok(());
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let timeout = deadline.map_or(-1, |deadline| {
        let delay = deadline.saturating_duration_since(Instant::now());
        let millis = delay.as_nanos().div_ceil(1_000_000);
        i32::try_from(millis).unwrap_or(i32::MAX)
    });
    #[cfg(windows)]
    if let Some(fd) = super::fs_native::wait_handle(&hv) {
        let result = vm.allow_threads(move || super::fs_native::wait(fd, timeout));
        return match result {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => vm.service_poll(),
            Err(error) => Err(vm.rt.raise(Exc::OSError, format_args!("filesystem completion poll: {error}"))),
        };
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let reactor_fd = {
            let reactor = h.reactor.borrow();
            if let Some(reactor) = reactor.as_ref().filter(|reactor| reactor.has_watches()) {
                if reactor.has_ready() {
                    return Ok(());
                }
                Some(reactor.fd())
            } else {
                None
            }
        };
        if let Some(fs_fd) = super::fs_native::wait_handle(&hv) {
            let watch = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let mut descriptors = [watch(-1); 4];
            descriptors[0] = watch(fs_fd);
            #[cfg(target_os = "linux")]
            let mut len = {
                descriptors[1] = watch(super::fs_native::backend_fd().unwrap_or(-1));
                2
            };
            #[cfg(target_os = "macos")]
            let mut len = 1;
            if let Some(fd) = reactor_fd {
                descriptors[len] = watch(fd);
                len += 1;
            }
            let result = vm.allow_threads(move || {
                // SAFETY: the live host, its reactor, libuv and the callback queue own the
                // descriptors across this wait.
                if unsafe { libc::poll(descriptors.as_mut_ptr(), len as libc::nfds_t, timeout) } < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
            return match result {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => vm.service_poll(),
                Err(error) => Err(vm.rt.raise(Exc::OSError, format_args!("event loop poll: {error}"))),
            };
        }
        if reactor_fd.is_some() {
            return super::reactor::wait_blocking(vm, hv, timeout);
        }
    }
    match vm.park(Some(park_key()), deadline) {
        Wait::Interrupted => vm.service_poll(),
        #[cfg(target_os = "emscripten")]
        Wait::Unavailable => Err(vm.rt.raise(
            Exc::NotImplementedError,
            "blocking JS event loop waits are unavailable in the browser",
        )),
        Wait::Woken | Wait::TimedOut => Ok(()),
    }
}

/// Whether anything at all could still settle a promise: queued jobs, immediates or live
/// timers (referenced or not).
fn has_any_work(vm: &VmThread, hv: Value) -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if super::fs_native::has_pending(&hv) {
        return true;
    }
    let h = host_ref(&hv);
    h.jobs_pending()
        || h.resumes.get() > 0
        || h.external_work.get() > 0
        || reactor_watching(&hv)
        || driver_alive(h)
        || next_deadline_of(&vm.rt, h).is_some()
}

/// Waits for `p` and returns its value or raises its reason, for a synchronous import of a
/// module with a pending top-level await. A non-promise is returned as is. The pending
/// evaluation of the module an `import()` loads is not waited for: it is left to that
/// `import()` ([`load_deferring_evaluation`]) and `undefined` is returned.
///
/// Runs the upgraded asyncio loop when it is not running, else the host's own loop (with
/// the running checkpoint's `draining` set aside). `ImportError` when an asyncio loop is
/// running on this thread, or when nothing is left that could settle `p`; `SystemExit`
/// when the host requested an exit meanwhile.
///
/// # Errors
/// As above, plus `p`'s rejection and uncatchable exceptions.
pub fn block_on(vm: &mut VmThread, p: Value) -> PyResult<Value> {
    if !promise::is_promise(&vm.rt, p) {
        return Ok(p);
    }
    if promise::state(&vm.rt, p) == PromiseState::Pending {
        if defer_to_import(vm, p) {
            return Ok(Value::UNDEFINED);
        }
        if !drive_until_settled(vm, p)? {
            return Err(vm.rt.raise(
                Exc::ImportError,
                "cannot synchronously import a module with a pending top-level await while an event loop is running; use await import(...)",
            ));
        }
    }
    promise::mark_handled(&vm.rt, p);
    match promise::state(&vm.rt, p) {
        PromiseState::Fulfilled => Ok(promise::result(&vm.rt, p)),
        PromiseState::Rejected => {
            let reason = promise::result(&vm.rt, p);
            let exception = promise::wrap_thrown(&mut vm.rt, reason)?;
            Err(vm.rt.raise_value(exception))
        }
        PromiseState::Pending if exit_requested(vm) => {
            let code = existing(vm).map_or(1, |hv| host_ref(&hv).exit_code.get());
            Err(vm.rt.raise(Exc::SystemExit, ErrArg::Value(small(i64::from(code)))))
        }
        PromiseState::Pending => Err(vm.rt.raise(
            Exc::ImportError,
            "top-level await never settled: the event loop has no pending work",
        )),
    }
}

/// Runs the host until the pending promise `p` settles, nothing could settle it, or an exit
/// request: the upgraded asyncio loop when it is not running, else the host's own loop (with
/// the running checkpoint's `draining` set aside, so this nests inside a job as Bun's
/// `waitForPromise` does). False, without running anything, when an asyncio loop is running
/// on this thread.
///
/// # Errors
/// Exceptions of the loop itself and uncatchable exceptions.
pub(crate) fn drive_until_settled(vm: &mut VmThread, p: Value) -> PyResult<bool> {
    let upgraded = super::host_asyncio::upgraded_loop(vm);
    let running = match upgraded {
        Some(lp) => js_truthy(call_named(&mut vm.rt, lp, "is_running", &[])?),
        None => running_loop(vm).is_some(),
    };
    if running {
        return Ok(false);
    }
    match upgraded {
        Some(lp) => super::host_asyncio::run_until_settled(vm, lp, p)?,
        None => run_native_until(vm, p)?,
    }
    Ok(true)
}

/// The host's own loop until `p` settles, nothing could settle it, or an exit request.
fn run_native_until(vm: &mut VmThread, p: Value) -> PyResult<()> {
    let hv = host_value(vm)?;
    let saved = host_ref(&hv).draining.replace(false);
    let outcome = native_turns(vm, hv, p);
    host_ref(&hv).draining.set(saved);
    outcome
}

fn native_turns(vm: &mut VmThread, hv: Value, p: Value) -> PyResult<()> {
    let settled = |vm: &VmThread| promise::state(&vm.rt, p) != PromiseState::Pending || exit_requested(vm);
    loop {
        checkpoint(vm)?;
        if settled(&*vm) {
            return Ok(());
        }
        run_due_timers(vm, hv)?;
        if settled(&*vm) {
            return Ok(());
        }
        run_io(vm, hv)?;
        if settled(&*vm) {
            return Ok(());
        }
        run_immediates(vm, hv)?;
        if settled(&*vm) || !has_any_work(vm, hv) {
            return Ok(());
        }
        wait_for_work(vm, hv)?;
    }
}

/// The final checkpoint of a thread (registered as a thread-exit hook when the host is
/// created; the Python-hosted main thread calls it at finalization): finishes promise chains
/// and reports unhandled rejections; never waits for timers.
pub fn on_thread_exit(vm: &mut VmThread) {
    if existing(vm).is_none() {
        return;
    }
    if checkpoint(vm).is_err() {
        if uncatchable_pending(&vm.rt) {
            vm.rt.clear_exception();
        } else {
            traceback::write_unraisable_message(vm, Value::NONE, "Exception ignored in the JavaScript host at thread exit");
        }
    }
}

// ---------------------------------------------------------------------------------------
// Globals and `internal:loop`.
// ---------------------------------------------------------------------------------------

/// A native function of any arity, without a receiver.
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// `queueMicrotask(callback)`: one required argument (its JS `length`); a missing one is a
/// `TypeError`.
const QUEUE_MICROTASK: MethodDef = MethodDef::method(
    "queueMicrotask",
    NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: queue_microtask_native },
);

static GLOBAL_FUNCTIONS: &[MethodDef] = &[
    function("setTimeout", set_timeout),
    function("setInterval", set_interval),
    function("clearTimeout", clear_timer),
    function("clearInterval", clear_timer),
    function("setImmediate", set_immediate),
    function("clearImmediate", clear_timer),
    QUEUE_MICROTASK,
];

/// The `node:timers/promises` export that is the global timer `def`'s
/// `util.promisify.custom` form (`setTimeout`, `setInterval` and `setImmediate`, as in Bun).
pub(super) fn promisified_timer(def: &MethodDef) -> Option<&'static str> {
    [&GLOBAL_FUNCTIONS[0], &GLOBAL_FUNCTIONS[1], &GLOBAL_FUNCTIONS[4]]
        .into_iter()
        .find(|timer| core::ptr::eq(*timer, def))
        .map(|timer| timer.name)
}

static LOOP_FUNCTIONS: &[MethodDef] = &[
    QUEUE_MICROTASK,
    function("nextTick", next_tick),
    function("getAsyncFrame", get_async_frame),
    function("setAsyncFrame", set_async_frame),
    function("setTickInitHook", set_tick_init_hook),
    function("callSoon", set_immediate),
    function("callLater", call_later),
    function("now", now),
    function("holdWork", hold_work),
    function("releaseWork", release_work),
    function("runMicrotasks", run_microtasks),
    function("setUncaughtHandler", set_uncaught_handler),
    function("setFatalHandler", set_fatal_handler),
    function("setUnhandledRejectionHandler", set_rejection_handler),
    function("onIdle", on_idle),
    function("onExit", on_exit),
    function("setExitCode", set_exit_code),
    function("timerInfo", timer_info),
    function("createEventEmitterOps", create_event_emitter_ops),
    function("createReadableEventOps", create_readable_event_ops),
];

// Slots of the shared `EventEmitter` native state tuple.
const EE_MONITOR: usize = 0;
const EE_CAPTURE: usize = 1;
const EE_UNHANDLED: usize = 2;
const EE_ADD_CATCH: usize = 3;
const EE_FALLBACK: usize = 4;
const EE_VALIDATE_FN: usize = 5;
const EE_WARN_MAX: usize = 6;
const EE_CLASS: usize = 7;
const EE_GET_MAX_FN: usize = 8;
const EE_K_EVENTS: usize = 9;
const EE_K_EVENTS_COUNT: usize = 10;
const EE_K_MAX_LISTENERS: usize = 11;
const EE_K_DEFAULT_MAX: usize = 12;
const EE_K_GET_MAX: usize = 13;
const EE_K_ERROR: usize = 14;
const EE_K_EMIT: usize = 15;
const EE_K_NEW_LISTENER: usize = 16;
const EE_K_REMOVE_LISTENER: usize = 17;
const EE_K_LISTENER: usize = 18;
const EE_K_ON: usize = 19;
const EE_K_PREPEND: usize = 20;
const EE_K_WARNED: usize = 21;
const EE_K_DATA: usize = 22;
const EE_K_READABLE: usize = 23;
const EE_K_LENGTH: usize = 24;

// Inline fields of `JS_ONCE_WRAP_TYPE` instances.
const O_TARGET: u32 = 0;
const O_TYPE: u32 = 1;
const O_LISTENER: u32 = 2;
const O_FIRED: u32 = 3;
const O_STATE: u32 = 4;
const O_DICT: u16 = 5;
const ONCE_WRAP_FIELDS: u16 = 6;

static ONCE_WRAP_METHODS: &[MethodDef] = &[
    MethodDef::method(
        "__call__",
        NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: once_wrap_call },
    ),
    MethodDef::getset("listener", once_wrap_get_listener, once_wrap_set_listener),
];

fn once_wrap_get_listener(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(instance::field(rt, this, O_LISTENER))
}

fn once_wrap_set_listener(rt: &mut Rt, this: Value, val: Option<Value>) -> PyResult<()> {
    instance::set_field(rt, this, O_LISTENER, val.unwrap_or(Value::UNDEFINED));
    Ok(())
}

fn once_wrap_call(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    invoke_once_wrap(rt, this, args)
}

fn new_once_wrap(
    rt: &mut Rt,
    ee_state: Value,
    target: Value,
    event_type: Value,
    listener: Value,
) -> PyResult<Value> {
    let ty = registered(rt, &JS_ONCE_WRAP_TYPE)?;
    abi::rooted(rt, 4, |rt, roots| {
        roots.set(0, ee_state);
        roots.set(1, target);
        roots.set(2, event_type);
        roots.set(3, listener);
        let wrapped = instance::new(rt, ty)?;
        instance::set_field(rt, wrapped, O_TARGET, roots[1]);
        instance::set_field(rt, wrapped, O_TYPE, roots[2]);
        instance::set_field(rt, wrapped, O_LISTENER, roots[3]);
        instance::set_field(rt, wrapped, O_FIRED, Value::FALSE);
        instance::set_field(rt, wrapped, O_STATE, roots[0]);
        Ok(wrapped)
    })
}

fn invoke_once_wrap(rt: &mut Rt, wrapped: Value, args: &[Value]) -> PyResult<Value> {
    if instance::field(rt, wrapped, O_FIRED) == Value::TRUE {
        return Ok(Value::UNDEFINED);
    }
    let target = instance::field(rt, wrapped, O_TARGET);
    let event_type = instance::field(rt, wrapped, O_TYPE);
    let listener = instance::field(rt, wrapped, O_LISTENER);
    let ee_state = instance::field(rt, wrapped, O_STATE);
    abi::rooted(rt, 5, |rt, roots| {
        roots.set(0, wrapped);
        roots.set(1, target);
        roots.set(2, event_type);
        roots.set(3, listener);
        roots.set(4, ee_state);
        let k_remove = {
            let state = Gc::<Tuple>::exact(roots[4]).expect("EventEmitter state");
            tuple::as_slice(&state)[EE_K_REMOVE_LISTENER]
        };
        let remove_fn = get_prop(rt, roots[1], k_remove)?;
        if let Some(native_fn) = Gc::<descr::NativeFunction>::downcast(remove_fn)
            && core::ptr::eq(native_fn.def(), &EVENT_EMITTER_REMOVE_LISTENER)
        {
            remove_listener_from_bound(rt, native_fn.bound(), roots[1], roots[2], roots[0])?;
        } else {
            abi::rooted(rt, 1, |rt, r| {
                r.set(0, remove_fn);
                call_this(rt, r[0], roots[1], &[roots[2], roots[0]])
            })?;
        }
        instance::set_field(rt, roots[0], O_FIRED, Value::TRUE);
        call_this(rt, roots[3], roots[1], args)
    })
}

/// Native Node `EventEmitter` methods; bound tuples hold shared module-local values.
static EVENT_EMITTER_EMIT: MethodDef = function("emit", event_emitter_emit)
    .with_js_receiver()
    .with_js_length(1);
static EVENT_EMITTER_ON: MethodDef = function("addListener", event_emitter_on)
    .with_js_receiver()
    .with_js_length(2);
static EVENT_EMITTER_PREPEND: MethodDef = function("prependListener", event_emitter_prepend)
    .with_js_receiver()
    .with_js_length(2);
static EVENT_EMITTER_ONCE: MethodDef = function("once", event_emitter_once)
    .with_js_receiver()
    .with_js_length(2);
static EVENT_EMITTER_PREPEND_ONCE: MethodDef =
    function("prependOnceListener", event_emitter_prepend_once)
        .with_js_receiver()
        .with_js_length(2);
static EVENT_EMITTER_REMOVE_LISTENER: MethodDef =
    function("removeListener", event_emitter_remove_listener)
        .with_js_receiver()
        .with_js_length(2);

fn create_event_emitter_ops(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let k_events = name(rt, "_events")?;
    let k_events_count = name(rt, "_eventsCount")?;
    let k_max_listeners = name(rt, "_maxListeners")?;
    let k_default_max = name(rt, "defaultMaxListeners")?;
    let k_get_max = name(rt, "getMaxListeners")?;
    let k_error = name(rt, "error")?;
    let k_emit = name(rt, "emit")?;
    let k_new_listener = name(rt, "newListener")?;
    let k_remove_listener = name(rt, "removeListener")?;
    let k_listener = name(rt, "listener")?;
    let k_on = name(rt, "on")?;
    let k_prepend = name(rt, "prependListener")?;
    let k_warned = name(rt, "warned")?;
    let k_data = name(rt, "data")?;
    let k_readable = name(rt, "readable")?;
    let k_length = name(rt, "length")?;
    let state = tuple::from_slice(
        rt,
        &[
            arg(args, 0),
            arg(args, 1),
            arg(args, 2),
            arg(args, 3),
            arg(args, 4),
            arg(args, 5),
            arg(args, 6),
            arg(args, 7),
            arg(args, 8),
            k_events,
            k_events_count,
            k_max_listeners,
            k_default_max,
            k_get_max,
            k_error,
            k_emit,
            k_new_listener,
            k_remove_listener,
            k_listener,
            k_on,
            k_prepend,
            k_warned,
            k_data,
            k_readable,
            k_length,
        ],
    )?;
    abi::rooted(rt, 9, |rt, roots| {
        roots.set(0, state);
        let on_bound = tuple::from_slice(rt, &[roots[0], Value::UNDEFINED, Value::UNDEFINED])?;
        roots.set(1, on_bound);
        let rm_bound = tuple::from_slice(rt, &[roots[0], Value::UNDEFINED])?;
        roots.set(2, rm_bound);
        let emit_fn = descr::new_native_function(rt, &EVENT_EMITTER_EMIT, roots[0])?;
        roots.set(3, emit_fn);
        let on_fn = descr::new_native_function(rt, &EVENT_EMITTER_ON, roots[1])?;
        roots.set(4, on_fn);
        let prepend_fn = descr::new_native_function(rt, &EVENT_EMITTER_PREPEND, roots[1])?;
        roots.set(5, prepend_fn);
        let once_fn = descr::new_native_function(rt, &EVENT_EMITTER_ONCE, roots[0])?;
        roots.set(6, once_fn);
        let prepend_once_fn = descr::new_native_function(rt, &EVENT_EMITTER_PREPEND_ONCE, roots[0])?;
        roots.set(7, prepend_once_fn);
        let remove_fn = descr::new_native_function(rt, &EVENT_EMITTER_REMOVE_LISTENER, roots[2])?;
        roots.set(8, remove_fn);
        list::from_slice(
            rt,
            &[roots[3], roots[4], roots[5], roots[6], roots[7], roots[8]],
        )
    })
}

fn create_readable_event_ops(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let base_on = arg(args, 0);
    let on_data = arg(args, 1);
    let on_readable = arg(args, 2);
    let on_readable_removed = arg(args, 3);
    let Some(native_fn) = Gc::<descr::NativeFunction>::downcast(base_on) else {
        return Err(rt.raise(Exc::TypeError, "expected native EventEmitter.prototype.on"));
    };
    let base_bound = Gc::<Tuple>::exact(native_fn.bound()).expect("EventEmitter on bound");
    let ee_state = tuple::as_slice(&base_bound)[0];
    abi::rooted(rt, 6, |rt, roots| {
        roots.set(0, ee_state);
        roots.set(1, on_data);
        roots.set(2, on_readable);
        roots.set(3, on_readable_removed);
        let on_bound = tuple::from_slice(rt, &[roots[0], roots[1], roots[2]])?;
        roots.set(4, on_bound);
        let rm_bound = tuple::from_slice(rt, &[roots[0], roots[3]])?;
        roots.set(5, rm_bound);
        let readable_on = descr::new_native_function(rt, &EVENT_EMITTER_ON, roots[4])?;
        roots.set(4, readable_on);
        let readable_rm = descr::new_native_function(rt, &EVENT_EMITTER_REMOVE_LISTENER, roots[5])?;
        roots.set(5, readable_rm);
        list::from_slice(rt, &[roots[4], roots[5]])
    })
}

/// Probes the first bucket for an own string listener, then the full table if undecided.
/// An own miss is final only for a null prototype; other tables can inherit a listener.
fn event_property(rt: &mut Rt, events: Value, key: Value) -> PyResult<Value> {
    if key.is_str()
        && let Some(storage) = super::exact_property_dict(rt, events)
    {
        match dict::probe_first_str(rt, storage, key).or_else(|| dict::lookup_fast(rt, storage, key)) {
            Some(Some(handler)) => return Ok(handler),
            found if super::properties::prototype(rt, storage).is_some_and(Value::is_none) => {
                return match found {
                    Some(None) => Ok(Value::UNDEFINED),
                    _ => Ok(dict::lookup(rt, storage, key)?.unwrap_or(Value::UNDEFINED)),
                };
            }
            _ => {}
        }
    }
    get_elem(rt, events, key)
}

fn event_set_property(rt: &mut Rt, events: Value, key: Value, value: Value) -> PyResult<()> {
    if key.is_str()
        && let Some(storage) = super::exact_property_dict(rt, events)
        && super::properties::prototype(rt, storage).is_some_and(Value::is_none)
    {
        return dict::setitem(rt, storage, key, value);
    }
    set_elem(rt, events, key, value)
}

fn event_delete_property(rt: &mut Rt, events: Value, key: Value) -> PyResult<()> {
    if key.is_str()
        && let Some(storage) = super::exact_property_dict(rt, events)
        && super::properties::prototype(rt, storage).is_some_and(Value::is_none)
    {
        if dict::lookup(rt, storage, key)?.is_some() {
            dict::delitem(rt, storage, key)?;
        }
        return Ok(());
    }
    super::js_delete_prop(rt, Value::NONE, &[events, key])?;
    Ok(())
}

fn get_wrapped_listener(rt: &mut Rt, candidate: Value, k_listener: Value) -> PyResult<Value> {
    if is_js_instance(rt, candidate, &JS_ONCE_WRAP_TYPE) {
        return Ok(instance::field(rt, candidate, O_LISTENER));
    }
    if let Some(items) = Gc::<List>::exact(candidate)
        && list::js_properties(items).is_none()
    {
        return Ok(Value::UNDEFINED);
    }
    get_prop(rt, candidate, k_listener)
}

fn wrapped_listener_matches(
    rt: &mut Rt,
    candidate: Value,
    target: Value,
    k_listener: Value,
) -> PyResult<bool> {
    if is_js_instance(rt, candidate, &JS_ONCE_WRAP_TYPE) {
        return Ok(instance::field(rt, candidate, O_LISTENER) == target);
    }
    if let Some(items) = Gc::<List>::exact(candidate)
        && list::js_properties(items).is_none()
    {
        return Ok(false);
    }
    Ok(get_prop(rt, candidate, k_listener)? == target)
}

fn event_emitter_on(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    add_listener_from_bound(rt, bound, arg(args, 0), arg(args, 1), arg(args, 2), false)
}

fn event_emitter_prepend(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    add_listener_from_bound(rt, bound, arg(args, 0), arg(args, 1), arg(args, 2), true)
}

fn event_emitter_once(rt: &mut Rt, ee_state: Value, args: &[Value]) -> PyResult<Value> {
    event_emitter_once_impl(rt, ee_state, args, false)
}

fn event_emitter_prepend_once(rt: &mut Rt, ee_state: Value, args: &[Value]) -> PyResult<Value> {
    event_emitter_once_impl(rt, ee_state, args, true)
}

fn event_emitter_remove_listener(rt: &mut Rt, bound: Value, args: &[Value]) -> PyResult<Value> {
    remove_listener_from_bound(rt, bound, arg(args, 0), arg(args, 1), arg(args, 2))
}

fn event_emitter_once_impl(
    rt: &mut Rt,
    ee_state: Value,
    args: &[Value],
    prepend: bool,
) -> PyResult<Value> {
    let this = arg(args, 0);
    let event_type = arg(args, 1);
    let listener = arg(args, 2);
    abi::rooted(rt, 5, |rt, roots| {
        roots.set(0, ee_state);
        roots.set(1, this);
        roots.set(2, event_type);
        roots.set(3, listener);
        let (validate_fn, k_listener, k_method) = {
            let state = Gc::<Tuple>::exact(roots[0]).expect("EventEmitter state");
            let s = tuple::as_slice(&state);
            (
                s[EE_VALIDATE_FN],
                s[EE_K_LISTENER],
                s[if prepend { EE_K_PREPEND } else { EE_K_ON }],
            )
        };
        if !is_callable(rt, roots[3]) {
            call_this(rt, validate_fn, Value::UNDEFINED, &[roots[3], k_listener])?;
        }
        let wrapped = new_once_wrap(rt, roots[0], roots[1], roots[2], roots[3])?;
        roots.set(4, wrapped);
        let method = get_prop(rt, roots[1], k_method)?;
        if let Some(native_fn) = Gc::<descr::NativeFunction>::downcast(method)
            && core::ptr::eq(
                native_fn.def(),
                if prepend { &EVENT_EMITTER_PREPEND } else { &EVENT_EMITTER_ON },
            )
        {
            add_listener_from_bound(rt, native_fn.bound(), roots[1], roots[2], roots[4], prepend)?;
        } else {
            abi::rooted(rt, 1, |rt, r| {
                r.set(0, method);
                call_this(rt, r[0], roots[1], &[roots[2], roots[4]])
            })?;
        }
        Ok(roots[1])
    })
}

fn add_listener_from_bound(
    rt: &mut Rt,
    bound: Value,
    emitter: Value,
    event_type: Value,
    listener: Value,
    prepend: bool,
) -> PyResult<Value> {
    abi::rooted(rt, 6, |rt, roots| {
        roots.set(0, bound);
        roots.set(1, emitter);
        roots.set(2, event_type);
        roots.set(3, listener);
        let (ee_state_val, on_data_hook, on_readable_hook) = {
            let b = Gc::<Tuple>::exact(roots[0]).expect("EventEmitter on bound");
            let &[s, d, r] = tuple::as_slice(&b) else {
                unreachable!("EventEmitter on bound")
            };
            (s, d, r)
        };
        let ee_slot = |idx: usize| {
            let state = Gc::<Tuple>::exact(ee_state_val).expect("EventEmitter state");
            tuple::as_slice(&state)[idx]
        };
        if !is_callable(rt, roots[3]) {
            call_this(rt, ee_slot(EE_VALIDATE_FN), Value::UNDEFINED, &[roots[3], ee_slot(EE_K_LISTENER)])?;
        }
        let k_events = ee_slot(EE_K_EVENTS);
        let k_events_count = ee_slot(EE_K_EVENTS_COUNT);
        let events = get_prop(rt, roots[1], k_events)?;
        if events.is_undefined() {
            let created = super::new_proto_dict_rt(rt, Value::NONE)?;
            roots.set(4, created);
            set_prop(rt, roots[1], k_events, roots[4])?;
            set_prop(rt, roots[1], k_events_count, small(0))?;
            roots.set(5, Value::UNDEFINED);
        } else {
            roots.set(4, events);
            let k_new_listener = ee_slot(EE_K_NEW_LISTENER);
            if !event_property(rt, roots[4], k_new_listener)?.is_undefined() {
                let raw = get_wrapped_listener(rt, roots[3], ee_slot(EE_K_LISTENER))?;
                let unwrapped = if raw.is_undefined() || raw.is_none() { roots[3] } else { raw };
                abi::rooted(rt, 2, |rt, r| {
                    r.set(0, unwrapped);
                    let emit_fn = get_prop(rt, roots[1], ee_slot(EE_K_EMIT))?;
                    r.set(1, emit_fn);
                    call_this(rt, r[1], roots[1], &[k_new_listener, roots[2], r[0]])
                })?;
                let refreshed = get_prop(rt, roots[1], k_events)?;
                if refreshed.is_undefined() {
                    let created = super::new_proto_dict_rt(rt, Value::NONE)?;
                    roots.set(4, created);
                    set_prop(rt, roots[1], k_events, roots[4])?;
                    set_prop(rt, roots[1], k_events_count, small(0))?;
                    roots.set(5, Value::UNDEFINED);
                } else {
                    roots.set(4, refreshed);
                    let ex = event_property(rt, roots[4], roots[2])?;
                    roots.set(5, ex);
                }
            } else {
                let ex = event_property(rt, roots[4], roots[2])?;
                roots.set(5, ex);
            }
        }

        if roots[5].is_undefined() {
            event_set_property(rt, roots[4], roots[2], roots[3])?;
            let count = get_prop(rt, roots[1], k_events_count)?;
            let next_count = if count.is_int() {
                int_value(count.as_int() + 1)
            } else {
                Value::from_f64(js_to_number(rt, count)? + 1.0)
            };
            set_prop(rt, roots[1], k_events_count, next_count)?;
        } else {
            if is_callable(rt, roots[5]) {
                let pair = if prepend { [roots[3], roots[5]] } else { [roots[5], roots[3]] };
                let arr = list::from_slice(rt, &pair)?;
                roots.set(5, arr);
                event_set_property(rt, roots[4], roots[2], roots[5])?;
            } else if let Some(items) = Gc::<List>::exact(roots[5])
                && !list::is_js_locked(items)
            {
                if prepend {
                    list::insert(rt, items, 0, roots[3])?;
                } else {
                    list::append(rt, items, roots[3])?;
                }
            } else {
                let method_key = name(rt, if prepend { "unshift" } else { "push" })?;
                let method = get_prop(rt, roots[5], method_key)?;
                abi::rooted(rt, 1, |rt, r| {
                    r.set(0, method);
                    call_this(rt, r[0], roots[5], &[roots[3]])
                })?;
            }

            let list_len = if let Some(items) = Gc::<List>::exact(roots[5]) {
                list::len(items) as f64
            } else {
                let len_val = get_prop(rt, roots[5], ee_slot(EE_K_LENGTH))?;
                js_to_number(rt, len_val)?
            };
            let get_max_fn = get_prop(rt, roots[1], ee_slot(EE_K_GET_MAX))?;
            let m = if get_max_fn == ee_slot(EE_GET_MAX_FN) {
                let max_val = get_prop(rt, roots[1], ee_slot(EE_K_MAX_LISTENERS))?;
                let effective = if max_val.is_undefined() {
                    get_prop(rt, ee_slot(EE_CLASS), ee_slot(EE_K_DEFAULT_MAX))?
                } else {
                    max_val
                };
                js_to_number(rt, effective)?
            } else {
                let effective = abi::rooted(rt, 1, |rt, r| {
                    r.set(0, get_max_fn);
                    call_this(rt, r[0], roots[1], &[])
                })?;
                js_to_number(rt, effective)?
            };
            if m > 0.0 && list_len > m && !js_truthy(get_prop(rt, roots[5], ee_slot(EE_K_WARNED))?) {
                call_this(
                    rt,
                    ee_slot(EE_WARN_MAX),
                    Value::UNDEFINED,
                    &[roots[1], roots[2], roots[5], Value::from_f64(m)],
                )?;
            }
        }

        if !on_data_hook.is_undefined() {
            let k_data = ee_slot(EE_K_DATA);
            let k_readable = ee_slot(EE_K_READABLE);
            if roots[2] == k_data
                || Gc::<Str>::exact(roots[2]).is_some_and(|text| super::str_is(text, "data"))
            {
                call_this(rt, on_data_hook, Value::UNDEFINED, &[roots[1]])?;
            } else if roots[2] == k_readable
                || Gc::<Str>::exact(roots[2]).is_some_and(|text| super::str_is(text, "readable"))
            {
                call_this(rt, on_readable_hook, Value::UNDEFINED, &[roots[1]])?;
            }
        }
        Ok(roots[1])
    })
}

fn remove_listener_from_bound(
    rt: &mut Rt,
    bound: Value,
    emitter: Value,
    event_type: Value,
    listener: Value,
) -> PyResult<Value> {
    abi::rooted(rt, 6, |rt, roots| {
        roots.set(0, bound);
        roots.set(1, emitter);
        roots.set(2, event_type);
        roots.set(3, listener);
        let (ee_state_val, on_readable_removed) = {
            let b = Gc::<Tuple>::exact(roots[0]).expect("EventEmitter removeListener bound");
            let &[s, r] = tuple::as_slice(&b) else {
                unreachable!("EventEmitter removeListener bound")
            };
            (s, r)
        };
        let ee_slot = |idx: usize| {
            let state = Gc::<Tuple>::exact(ee_state_val).expect("EventEmitter state");
            tuple::as_slice(&state)[idx]
        };
        let k_listener = ee_slot(EE_K_LISTENER);
        if !is_callable(rt, roots[3]) {
            call_this(rt, ee_slot(EE_VALIDATE_FN), Value::UNDEFINED, &[roots[3], k_listener])?;
        }
        let k_events = ee_slot(EE_K_EVENTS);
        let events = get_prop(rt, roots[1], k_events)?;
        if !events.is_undefined() {
            roots.set(4, events);
            let list_val = event_property(rt, roots[4], roots[2])?;
            if !list_val.is_undefined() {
                roots.set(5, list_val);
                let k_events_count = ee_slot(EE_K_EVENTS_COUNT);
                let k_remove_listener = ee_slot(EE_K_REMOVE_LISTENER);
                let single_match = roots[5] == roots[3]
                    || wrapped_listener_matches(rt, roots[5], roots[3], k_listener)?;
                if single_match {
                    let count = get_prop(rt, roots[1], k_events_count)?;
                    let new_count = if count.is_int() {
                        count.as_int() - 1
                    } else {
                        (js_to_number(rt, count)? - 1.0) as i64
                    };
                    set_prop(rt, roots[1], k_events_count, int_value(new_count))?;
                    if new_count == 0 {
                        let empty = super::new_proto_dict_rt(rt, Value::NONE)?;
                        abi::rooted(rt, 1, |rt, r| {
                            r.set(0, empty);
                            set_prop(rt, roots[1], k_events, r[0])
                        })?;
                    } else {
                        event_delete_property(rt, roots[4], roots[2])?;
                    }
                    if !event_property(rt, roots[4], k_remove_listener)?.is_undefined() {
                        let orig = get_wrapped_listener(rt, roots[5], k_listener)?;
                        let removed = if js_truthy(orig) { orig } else { roots[3] };
                        abi::rooted(rt, 2, |rt, r| {
                            r.set(0, removed);
                            let emit_fn = get_prop(rt, roots[1], ee_slot(EE_K_EMIT))?;
                            r.set(1, emit_fn);
                            call_this(rt, r[1], roots[1], &[k_remove_listener, roots[2], r[0]])
                        })?;
                    }
                } else if !is_callable(rt, roots[5]) {
                    if let Some(items) = Gc::<List>::exact(roots[5])
                        && !list::is_js_locked(items)
                        && !list::has_holes(items)
                    {
                        let mut found: Option<(usize, Value)> = None;
                        let mut i = list::len(items);
                        while i > 0 {
                            i -= 1;
                            let Some(item) = list::item_at(items, i) else {
                                continue;
                            };
                            if item == roots[3]
                                || wrapped_listener_matches(rt, item, roots[3], k_listener)?
                            {
                                found = Some((i, item));
                                break;
                            }
                        }
                        if let Some((pos, matched)) = found {
                            abi::rooted(rt, 1, |rt, matched_root| {
                                matched_root.set(0, matched);
                                if pos == 0 {
                                    list::pop_front(rt, items);
                                } else {
                                    list::delitem(
                                        rt,
                                        items,
                                        small(i64::try_from(pos).unwrap_or(i64::MAX)),
                                    )?;
                                }
                                if list::len(items) == 1 {
                                    let only = list::item_at(items, 0).expect("len 1");
                                    abi::rooted(rt, 1, |rt, r| {
                                        r.set(0, only);
                                        event_set_property(rt, roots[4], roots[2], r[0])
                                    })?;
                                }
                                if !event_property(rt, roots[4], k_remove_listener)?.is_undefined() {
                                    let orig =
                                        get_wrapped_listener(rt, matched_root[0], k_listener)?;
                                    let removed = if js_truthy(orig) { orig } else { roots[3] };
                                    abi::rooted(rt, 2, |rt, r| {
                                        r.set(0, removed);
                                        let emit_fn = get_prop(rt, roots[1], ee_slot(EE_K_EMIT))?;
                                        r.set(1, emit_fn);
                                        call_this(
                                            rt,
                                            r[1],
                                            roots[1],
                                            &[k_remove_listener, roots[2], r[0]],
                                        )
                                    })?;
                                }
                                Ok(())
                            })?;
                        }
                    } else {
                        let k_length = ee_slot(EE_K_LENGTH);
                        let len_val = get_prop(rt, roots[5], k_length)?;
                        let len = js_to_number(rt, len_val)? as i64;
                        let mut found: Option<(i64, Value)> = None;
                        let mut i = len - 1;
                        while i >= 0 {
                            let item = get_elem(rt, roots[5], int_value(i))?;
                            let matched = abi::rooted(rt, 1, |rt, r| {
                                r.set(0, item);
                                Ok(r[0] == roots[3]
                                    || wrapped_listener_matches(rt, r[0], roots[3], k_listener)?)
                            })?;
                            if matched {
                                found = Some((i, item));
                                break;
                            }
                            i -= 1;
                        }
                        if let Some((pos, matched)) = found {
                            abi::rooted(rt, 2, |rt, r| {
                                r.set(0, matched);
                                if pos == 0 {
                                    let shift_key = name(rt, "shift")?;
                                    let shift_fn = get_prop(rt, roots[5], shift_key)?;
                                    r.set(1, shift_fn);
                                    call_this(rt, r[1], roots[5], &[])?;
                                } else {
                                    let splice_key = name(rt, "splice")?;
                                    let splice_fn = get_prop(rt, roots[5], splice_key)?;
                                    r.set(1, splice_fn);
                                    call_this(rt, r[1], roots[5], &[int_value(pos), small(1)])?;
                                }
                                let new_len_val = get_prop(rt, roots[5], k_length)?;
                                if js_to_number(rt, new_len_val)? == 1.0 {
                                    let only = get_elem(rt, roots[5], small(0))?;
                                    r.set(1, only);
                                    event_set_property(rt, roots[4], roots[2], r[1])?;
                                }
                                if !event_property(rt, roots[4], k_remove_listener)?.is_undefined() {
                                    let orig = get_wrapped_listener(rt, r[0], k_listener)?;
                                    let removed = if js_truthy(orig) { orig } else { roots[3] };
                                    r.set(0, removed);
                                    let emit_fn = get_prop(rt, roots[1], ee_slot(EE_K_EMIT))?;
                                    r.set(1, emit_fn);
                                    call_this(
                                        rt,
                                        r[1],
                                        roots[1],
                                        &[k_remove_listener, roots[2], r[0]],
                                    )?;
                                }
                                Ok(())
                            })?;
                        }
                    }
                }
            }
        }

        if !on_readable_removed.is_undefined() {
            let k_readable = ee_slot(EE_K_READABLE);
            if roots[2] == k_readable
                || Gc::<Str>::exact(roots[2]).is_some_and(|text| super::str_is(text, "readable"))
            {
                call_this(rt, on_readable_removed, Value::UNDEFINED, &[roots[1]])?;
            }
        }
        Ok(roots[1])
    })
}

fn event_emitter_emit(rt: &mut Rt, state: Value, args: &[Value]) -> PyResult<Value> {
    let state = Gc::<Tuple>::exact(state).expect("EventEmitter emit state");
    let s = tuple::as_slice(&state);
    let error = s[EE_K_ERROR];
    let this = arg(args, 0);
    let event = arg(args, 1);
    let payload = args.get(2..).unwrap_or(&[]);
    let events = get_prop(rt, this, s[EE_K_EVENTS])?;
    let is_error = event == error || Gc::<Str>::exact(event).is_some_and(|text| super::str_is(text, "error"));
    if events.is_undefined() {
        return if is_error {
            call_this(rt, s[EE_UNHANDLED], Value::UNDEFINED, &[arg(payload, 0)])
        } else {
            Ok(Value::FALSE)
        };
    }

    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, events);
        if is_error {
            if !event_property(rt, events, s[EE_MONITOR])?.is_undefined() {
                let notify = get_prop(rt, this, s[EE_K_EMIT])?;
                abi::rooted(rt, payload.len() + 2, |rt, args| {
                    args.set(0, notify);
                    args.set(1, s[EE_MONITOR]);
                    args.copy_from_slice(2, payload);
                    call_this(rt, args[0], this, &args[1..])
                })?;
            }
            if get_prop(rt, events, error)?.is_undefined() {
                return call_this(rt, s[EE_UNHANDLED], Value::UNDEFINED, &[arg(payload, 0)]);
            }
        }
        let handler = event_property(rt, events, event)?;
        if handler.is_undefined() {
            return Ok(Value::FALSE);
        }
        roots.set(0, handler);
        let invoke = |rt: &mut Rt, listener| emit_one(rt, this, listener, payload, event, s);
        if is_callable(rt, handler) {
            invoke(rt, handler)?;
        } else if let Some(items) = Gc::<List>::exact(handler)
            && !list::has_holes(items)
            && list::js_properties(items).is_none()
        {
            // Snapshot before the first callback: it may remove listeners or collect them.
            super::protos::with_list_arguments(rt, items, |rt, listeners| {
                for &listener in listeners {
                    if !is_callable(rt, listener) {
                        return Err(type_error(rt, "Function.prototype.apply was called on a non-function"));
                    }
                    invoke(rt, listener)?;
                }
                Ok(())
            })?;
        } else {
            abi::rooted(rt, 1, |rt, roots| {
                let payload = list::from_slice(rt, payload)?;
                roots.set(0, payload);
                call_this(rt, s[EE_FALLBACK], this, &[event, handler, payload])
            })?;
        }
        Ok(Value::TRUE)
    })
}

fn emit_one(
    rt: &mut Rt,
    this: Value,
    listener: Value,
    payload: &[Value],
    event: Value,
    state: &[Value],
) -> PyResult<()> {
    let result = if is_js_instance(rt, listener, &JS_ONCE_WRAP_TYPE) {
        invoke_once_wrap(rt, listener, payload)?
    } else {
        call_this(rt, listener, this, payload)?
    };
    if !result.is_undefined() && !result.is_none() {
        abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, result);
            if js_truthy(get_elem(rt, this, state[EE_CAPTURE])?) {
                let args = list::from_slice(rt, payload)?;
                roots.set(1, args);
                call_this(rt, state[EE_ADD_CATCH], Value::UNDEFINED, &[this, result, event, args])?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Keeps the submitting host alive until a worker posts completion to it.
fn hold_work(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    let h = host_ref(&hv);
    let count = h.external_work.get().checked_add(1)
        .ok_or_else(|| vm.rt.raise(Exc::OverflowError, "too many pending host operations"))?;
    if let Some(loop_) = running_loop(vm) {
        set_slot(&vm.rt, hv, S_ATTACHED_LOOP, loop_);
    }
    h.external_work.set(count);
    Ok(Value::UNDEFINED)
}

/// Releases the host reference from the completion's owner-thread reaction.
fn release_work(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    let h = host_ref(&hv);
    let count = h.external_work.get().checked_sub(1)
        .ok_or_else(|| vm.rt.raise(Exc::SystemError, "unbalanced host work release"))?;
    h.external_work.set(count);
    Ok(Value::UNDEFINED)
}

static HANDLE_METHODS: &[MethodDef] = &[
    MethodDef::method("ref", NativeFn::NoArgs(handle_ref)),
    MethodDef::method("unref", NativeFn::NoArgs(handle_unref)),
    MethodDef::method("hasRef", NativeFn::NoArgs(handle_has_ref)),
    MethodDef::method("refresh", NativeFn::NoArgs(handle_refresh)),
    MethodDef::method("close", NativeFn::NoArgs(handle_close)),
    MethodDef::method("cancel", NativeFn::NoArgs(handle_cancel)),
    MethodDef::method("isActive", NativeFn::NoArgs(handle_is_active)),
    MethodDef::method("valueOf", NativeFn::Positional { min: 0, max: 1, f: handle_value_of }),
    MethodDef::method("__repr__", NativeFn::NoArgs(handle_repr)),
];

/// Creates the host and handle types and adds the timer and microtask functions to the JS
/// globals. As in Node, both handles' `[Symbol.dispose]()` clears them and a `Timeout`'s
/// `[Symbol.toPrimitive]()` is its id (`valueOf`).
///
/// # Errors
/// Allocation and type-creation failures; `SystemError` before `Symbol` exists.
pub(crate) fn install_globals(vm: &mut VmThread, globals: Gc<Dict>) -> PyResult<()> {
    LazyLock::force(&EPOCH);
    host_type(vm)?;
    for (key, type_name) in [(&JS_TIMEOUT_TYPE, "Timeout"), (&JS_IMMEDIATE_TYPE, "Immediate")] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: type_name,
                module: "js",
                doc: None,
                layout: InstanceLayout {
                    dict_field: H_DICT,
                    ..instance::layout(HANDLE_FIELDS)
                },
                flags: TypeFlags::DISALLOW_INSTANTIATION,
                methods: HANDLE_METHODS,
            },
            &[],
        )?;
        vm.register_type(key, ty);
        let rt = &mut vm.rt;
        let dispose = Some(super::symbols::dispose(rt, false));
        let to_primitive =
            core::ptr::eq(key, &JS_TIMEOUT_TYPE).then(|| super::symbols::to_primitive(rt));
        let namespace = super::type_namespace(ty);
        for (symbol, method) in [(dispose, "cancel"), (to_primitive, "valueOf")] {
            let Some(symbol) = symbol else { continue };
            if symbol.is_unbound() {
                return Err(rt.raise(Exc::SystemError, "Symbol must exist before the timer handles"));
            }
            let method_name = name(rt, method)?;
            let Some(method) = dict::lookup(rt, namespace, method_name)? else {
                return Err(rt.raise(Exc::SystemError, "a timer handle lost a method"));
            };
            dict::setitem(rt, namespace, symbol, method)?;
        }
    }
    let once_ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "onceWrapper",
            module: "js",
            doc: None,
            layout: InstanceLayout {
                dict_field: O_DICT,
                ..instance::layout(ONCE_WRAP_FIELDS)
            },
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: ONCE_WRAP_METHODS,
        },
        &[],
    )?;
    vm.register_type(&JS_ONCE_WRAP_TYPE, once_ty);
    add_natives(&mut vm.rt, globals, GLOBAL_FUNCTIONS)
}

/// The `internal:loop` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(crate) fn loop_module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&JS_LOOP_MODULE_KEY);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let module = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(module).expect("fresh dict");
    add_natives(&mut vm.rt, storage, LOOP_FUNCTIONS)?;
    vm.set_state(&JS_LOOP_MODULE_KEY, module);
    Ok(module)
}

/// Requires a callable callback (Node's `ERR_INVALID_ARG_TYPE` wording).
fn check_callback(rt: &mut Rt, callback: Value) -> PyResult<()> {
    if is_callable(rt, callback) {
        return Ok(());
    }
    let shown = super::ops_helpers::to_text(rt, callback).unwrap_or_default();
    Err(type_error(
        rt,
        format_args!("The \"callback\" argument must be of type function. Received {shown}"),
    ))
}

/// A timer delay in ms, clamped as Node does: outside `[1, TIMEOUT_MAX]` or NaN is 1.
fn clamp_delay(rt: &mut Rt, value: Value) -> PyResult<f64> {
    let ms = if value.is_undefined() { 1.0 } else { js_to_number(rt, value)? };
    Ok(if (1.0..=TIMEOUT_MAX).contains(&ms) { ms } else { 1.0 })
}

fn timer_global(rt: &mut Rt, args: &[Value], repeat: bool) -> PyResult<Value> {
    let callback = arg(args, 0);
    check_callback(rt, callback)?;
    let delay = clamp_delay(rt, arg(args, 1))?;
    new_timer(vm_of(rt), callback, delay, repeat, args.get(2..).unwrap_or(&[]))
}

fn set_timeout(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    timer_global(rt, args, false)
}

fn set_interval(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    timer_global(rt, args, true)
}

/// `callLater(ms, fn, repeat = false, ...args)`.
fn call_later(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let callback = arg(args, 1);
    check_callback(rt, callback)?;
    let delay = clamp_delay(rt, arg(args, 0))?;
    let repeat = js_truthy(arg(args, 2));
    new_timer(vm_of(rt), callback, delay, repeat, args.get(3..).unwrap_or(&[]))
}

fn set_immediate(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let callback = arg(args, 0);
    check_callback(rt, callback)?;
    new_immediate(vm_of(rt), callback, args.get(1..).unwrap_or(&[]))
}

/// `clearTimeout`/`clearInterval`/`clearImmediate`: a handle, or a timeout's numeric id.
fn clear_timer(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = arg(args, 0);
    if is_handle(rt, target) {
        clear_handle(rt, target);
        return Ok(Value::UNDEFINED);
    }
    let id = if target.is_int() {
        Some(target.as_int())
    } else if target.is_float() && target.as_f64().fract() == 0.0 && target.as_f64().abs() < 9.0e15 {
        Some(target.as_f64() as i64)
    } else {
        None
    };
    let vm = vm_of(rt);
    if let Some(id) = id
        && let Some(hv) = existing(vm)
    {
        let handle = host_ref(&hv).ids.borrow().get(&id).copied();
        if let Some(handle) = handle {
            clear_handle(&vm.rt, handle);
        }
    }
    Ok(Value::UNDEFINED)
}

fn queue_microtask_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let callback = arg(args, 0);
    check_callback(rt, callback)?;
    queue_microtask(vm_of(rt), callback)?;
    Ok(Value::UNDEFINED)
}

/// `nextTick(fn, ...args)`.
fn next_tick(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let callback = arg(args, 0);
    check_callback(rt, callback)?;
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    let init = host_ref(&hv).slot(S_TICK_INIT);
    if init.is_none() {
        let rest = tuple::from_slice(&mut vm.rt, &args[1..])?;
        enqueue_tick(vm, callback, rest)?;
    } else {
        let observed = call_this(&mut vm.rt, init, Value::UNDEFINED, args)?;
        enqueue_tick(vm, observed, Value::UNDEFINED)?;
    }
    Ok(Value::UNDEFINED)
}

fn get_async_frame(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(async_frame(vm_of(rt)))
}

fn set_async_frame(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    set_frame(&vm.rt, hv, arg(args, 0));
    Ok(Value::UNDEFINED)
}

fn set_tick_init_hook(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_hook(rt, args, S_TICK_INIT)
}

/// `now()`: monotonic milliseconds since the runtime started.
fn now(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::from_f64(EPOCH.elapsed().as_secs_f64() * 1000.0))
}

fn run_microtasks(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    checkpoint(vm_of(rt))?;
    Ok(Value::UNDEFINED)
}

/// Stores an `internal:loop` hook (`undefined`/`null` clears it).
fn set_hook(rt: &mut Rt, args: &[Value], index: usize) -> PyResult<Value> {
    let hook = arg(args, 0);
    let stored = if hook.is_undefined() || hook.is_none() {
        Value::NONE
    } else {
        check_callback(rt, hook)?;
        hook
    };
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    set_slot(&vm.rt, hv, index, stored);
    Ok(Value::UNDEFINED)
}

fn set_uncaught_handler(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_hook(rt, args, S_UNCAUGHT)
}

fn set_rejection_handler(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_hook(rt, args, S_REJECTION)
}

/// `setFatalHandler(hook)`: `hook(reason)` receives what would print as `Uncaught …` (an
/// uncaught error, an unhandled rejection, a throwing main) instead; the program still stops
/// with exit code 1.
fn set_fatal_handler(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_hook(rt, args, S_FATAL)
}

fn on_idle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_hook(rt, args, S_IDLE)
}

/// `onExit(hook)`: `hook(code)` runs once when a TypeScript-hosted program ends without
/// `SystemExit`; its result is the exit code.
fn on_exit(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_hook(rt, args, S_EXIT)
}

/// `setExitCode(n)`: the exit code of a TypeScript-hosted program that ends normally.
fn set_exit_code(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let code = js_to_number(rt, arg(args, 0))?;
    let code = if code.is_finite() { (code as i64 & 0xff) as i32 } else { 0 };
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    host_ref(&hv).exit_code.set(code);
    Ok(Value::UNDEFINED)
}

/// The owner host of a handle (`None` for a foreign object).
fn handle_host(rt: &Rt, handle: Value) -> Option<Value> {
    let hv = instance::field(rt, handle, H_HOST);
    native::get::<JsHost>(&hv).is_some().then_some(hv)
}

fn handle_ref(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = flags(rt, this);
    if f & REFED == 0 {
        set_flags(rt, this, f | REFED);
        if f & ACTIVE != 0
            && let Some(hv) = handle_host(rt, this)
        {
            let h = host_ref(&hv);
            h.refs.set(h.refs.get() + 1);
        }
    }
    Ok(this)
}

fn handle_unref(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = flags(rt, this);
    if f & REFED != 0 {
        set_flags(rt, this, f & !REFED);
        if f & ACTIVE != 0
            && let Some(hv) = handle_host(rt, this)
        {
            let h = host_ref(&hv);
            h.refs.set(h.refs.get().saturating_sub(1));
        }
    }
    Ok(this)
}

fn handle_has_ref(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(flags(rt, this) & REFED != 0))
}

/// `refresh()`: restarts a timeout's delay from now (re-arming a fired, uncleared one).
fn handle_refresh(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = flags(rt, this);
    if f & (IMMEDIATE | CLEARED) != 0 {
        return Ok(this);
    }
    let Some(hv) = handle_host(rt, this) else {
        return Ok(this);
    };
    let deadline = Instant::now() + delay_of(rt, this);
    schedule_timer(vm_of(rt), hv, this, deadline)?;
    Ok(this)
}

fn handle_close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    clear_handle(rt, this);
    Ok(this)
}

fn handle_cancel(rt: &mut Rt, this: Value) -> PyResult<Value> {
    clear_handle(rt, this);
    Ok(Value::UNDEFINED)
}

fn handle_is_active(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(flags(rt, this) & ACTIVE != 0))
}

/// `valueOf()`, and `[Symbol.toPrimitive](hint)` whatever the hint: the id.
fn handle_value_of(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    Ok(instance::field(rt, this, H_ID))
}

/// `timerInfo(value)`: `[kind, id]` of a `Timeout` or `Immediate` handle, `kind` being
/// `"timeout"`, `"interval"` or `"immediate"`; `undefined` for any other value. Bun's console
/// formatter prints handles as `Timeout (#1)`, `Timeout (#2, repeats)`, `Immediate (#3)`.
fn timer_info(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let kind = if is_js_instance(rt, value, &JS_TIMEOUT_TYPE) {
        if flags(rt, value) & REPEAT != 0 { "interval" } else { "timeout" }
    } else if is_js_instance(rt, value, &JS_IMMEDIATE_TYPE) {
        "immediate"
    } else {
        return Ok(Value::UNDEFINED);
    };
    let kind = new_str(rt, kind)?;
    let id = instance::field(rt, value, H_ID);
    list::from_slice(rt, &[kind, id])
}

fn handle_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).display_name().to_string();
    let id = int_field(rt, this, H_ID);
    let state = if flags(rt, this) & ACTIVE != 0 { "active" } else { "inactive" };
    new_str(rt, &format!("<{class} #{id} {state}>"))
}

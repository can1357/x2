//! The per-thread JS host: the job queues, microtask checkpoints, timers and immediates,
//! the `internal:loop` module, unhandled-rejection and uncaught-error reporting, and the
//! event loop of a TypeScript-hosted program.
//!
//! The host is one native object per thread (`JS_HOST_KEY`, a per-thread state), created on
//! the first job, timer or resolving function; the thread keeps a copy of that state's value
//! (`VmLocal::js_host`) for the paths that run per job. Every managed value it holds sits in
//! a queue or slot its trace function reports; every store runs the owner's barrier. Jobs
//! are popped into locals before they run, so no `RefCell` borrow is held while JS or Python
//! code runs.
//!
//! A checkpoint runs `process.nextTick` callbacks, then promise jobs and `queueMicrotask`
//! callbacks, in FIFO order until both queues are empty, then reports the rejections still
//! unhandled. Each timer or immediate callback is followed by a checkpoint (HTML and
//! Node ≥ 11 semantics).
//!
//! Where it runs:
//! - TypeScript-hosted ([`run_ts_main`]): the host's own loop fires due timers (by deadline,
//!   then creation order), then runs the thread's libuv loop once (ADR 0202: Node-API
//!   callbacks, finished filesystem requests, posted tasks) and the callbacks of ready
//!   descriptors and exited children (the reactor, ADR 0185), then immediates, and blocks on
//!   the libuv loop until the next deadline or event;
//!   once the program used asyncio it hands over to the upgraded loop (`host_asyncio`).
//! - Under a running asyncio loop (Python-hosted, or after the upgrade): a batch of jobs is
//!   drained by one `loop.call_soon(drain)`, one `loop.call_later(…, wake)` stands for the
//!   earliest JS timer, immediate or libuv deadline, and the libuv loop's descriptor is a
//!   reader of the asyncio loop.
//! - Python-hosted with no loop running: jobs wait for a checkpoint (the end of a TS module
//!   body, a sync import, thread exit).

use core::cell::OnceCell;
use core::cell::{Cell, RefCell};
use core::cmp::Ordering;
use core::hash::{BuildHasherDefault, Hasher};
use std::collections::{BinaryHeap, HashMap, VecDeque};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use abi::{FRAME_HEADER_SLOTS, Value};
use objects::dict::{self, Dict};
use objects::list;
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::typeobj::Type;
use objects::weakref::{self, WeakKind, WeakRef};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, Rt, SigEffects, TypeFlags,
    attribute, call, descr, instance, mro, string, typeops,
};

use super::asyncfn::{self, StepInput};
use super::promise::{self, PromiseState, ReactionKind};
use super::{
    JS_ERROR_TYPE, add_natives, arg, call_this, is_callable, is_js_instance,
    js_to_number, js_truthy, name, new_str, registered, rust_text, type_error, vm_of,
};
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

/// A shared reference instant; each JS interpreter records its own offset at startup.
static EPOCH: LazyLock<Epoch> = LazyLock::new(Epoch::new);

/// The monotonic clock of `performance.now()` and of the timers (every deadline and every
/// reading one is compared with), read with one call: `Instant` reaches the same counter on
/// macOS through three library layers.
struct Epoch {
    start: Instant,
    /// The tick counter at `start`, and the nanoseconds per tick as a fraction.
    #[cfg(target_vendor = "apple")]
    ticks: u64,
    #[cfg(target_vendor = "apple")]
    scale: (u64, u64),
}

/// The tick counter `Instant` reads on macOS and its nanoseconds per tick (libSystem).
#[cfg(target_vendor = "apple")]
mod mach {
    #[repr(C)]
    pub(super) struct TimebaseInfo {
        pub(super) numer: u32,
        pub(super) denom: u32,
    }

    unsafe extern "C" {
        pub(super) safe fn mach_absolute_time() -> u64;
        pub(super) fn mach_timebase_info(info: *mut TimebaseInfo) -> i32;
    }
}

impl Epoch {
    fn new() -> Self {
        #[cfg(target_vendor = "apple")]
        {
            let mut info = mach::TimebaseInfo { numer: 0, denom: 0 };
            // SAFETY: `info` is a valid out pointer; the call cannot fail for one.
            unsafe { mach::mach_timebase_info(&mut info) };
            // Read before `start`: no reading of this clock is then earlier than
            // `Instant::now()` at the same moment, so a deadline is never short of its delay.
            let ticks = mach::mach_absolute_time();
            Self { start: Instant::now(), ticks, scale: (u64::from(info.numer), u64::from(info.denom)) }
        }
        #[cfg(not(target_vendor = "apple"))]
        Self { start: Instant::now() }
    }

    /// Whole nanoseconds since the reference instant, on `Instant`'s clock
    /// (`CLOCK_UPTIME_RAW` on macOS, which is this counter).
    #[inline]
    fn elapsed_ns(&self) -> u64 {
        #[cfg(target_vendor = "apple")]
        {
            let ticks = mach::mach_absolute_time().saturating_sub(self.ticks);
            // Ticks since the process started: the product overflows after centuries.
            ticks * self.scale.0 / self.scale.1
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            self.start.elapsed().as_nanos() as u64
        }
    }

    /// Now, as an `Instant` for the timers.
    #[inline]
    fn now(&self) -> Instant {
        #[cfg(target_vendor = "apple")]
        {
            self.start + Duration::from_nanos(self.elapsed_ns())
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            Instant::now()
        }
    }
}
static JS_EPOCH: StateKey = StateKey::new("js.monotonic_epoch");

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

impl Job {
    /// The promise (or generator request) whose consumers are the async callers of
    /// this job. A callback with no such result starts a fresh stack.
    fn stack_target(self) -> Value {
        match self.kind {
            // A Then with a custom species carries a capability tuple rather than a
            // native derived promise. Its arbitrary resolve/reject functions do not
            // establish a traversable await edge.
            JobKind::Reaction(ReactionKind::Then | ReactionKind::Finally | ReactionKind::Await | ReactionKind::AwaitValue, _)
            | JobKind::Resume | JobKind::AsyncIteratorItem => self.v[0],
            _ => Value::UNDEFINED,
        }
    }
}

/// The kinds of [`Job`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum JobKind {
    /// A promise reaction: `[a, b, c, settled value]` (`promise::run_job`).
    Reaction(ReactionKind, PromiseState),
    /// `NewPromiseResolveThenableJob`: `[promise, thenable, then]` (`promise::run_job`).
    ResolveThenable,
    /// Complete `[promise, value]`: resolve (true) or reject.
    Settle(bool),
    /// Schedule the final adoption turn of a native `finally` with a primitive cleanup result.
    ForwardFinally(bool),
    /// Resume a driver (`asyncfn::step` with `Send(None)`): `[driver]`.
    Resume,
    /// Resume a projected async-iterator step: `[driver, undefined, undefined, item]`.
    AsyncIteratorItem,
    /// Call a function: `[function, arguments tuple or undefined]`; errors are uncaught.
    Callback,
    /// An immediate (`setImmediate`, `callSoon`): `[handle]`.
    Immediate,
}

/// Hashes a timeout id. The ids are one host's counter, so a multiply spreads them over the
/// table's index and tag bits.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_i64(&mut self, id: i64) {
        self.0 = id.cast_unsigned().wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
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
/// The result promise/driver of the job currently executing. Stack capture follows
/// its pending await reactions; no stack or source positions are copied at suspension.
const S_STACK_TARGET: usize = 14;
/// The asyncio loop the libuv loop's backend descriptor is a reader of (`None`: none).
#[cfg(any(target_os = "macos", target_os = "linux"))]
const S_IO_LOOP: usize = 15;
const SLOTS: usize = 16;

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
    fs_completions: RefCell<Option<super::fs_native::CompletionSource>>,
    /// DNS request id → (completion callback, captured async context).
    lookup_callbacks: RefCell<HashMap<u64, (Value, Value)>>,
    /// Descriptor readiness and child exits (ADR 0185).
    reactor: RefCell<Option<super::reactor::Reactor>>,
    /// Running children and their pipes (ADR 0202).
    spawn: RefCell<Option<super::spawn_native::Processes>>,
    /// Native tasks other threads post to this host (`remote`), once something asked for
    /// the queue.
    remote: RefCell<Option<super::remote::RemoteSource>>,
    /// Set while the libuv loop runs (`uv_run` is never re-entered).
    polling: Cell<bool>,
    /// `Bun.unsafe.gcAggressionLevel`: 0 none, 1 a young collection after every loop turn,
    /// 2 a full collection after every loop turn.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten"))]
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
    /// The active timeouts kept by id for a numeric `clearTimeout` ([`BY_ID`]).
    ids: RefCell<HashMap<i64, Value, BuildHasherDefault<IdHasher>>>,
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
    /// Frame immediately outside the current host callback, or zero outside a callback.
    job_base: Cell<usize>,
    slots: [Cell<Value>; SLOTS],
    /// The libuv loop all I/O of this thread runs on (ADR 0202), made on first use. Declared
    /// last, so it drops last: the reactor, remote queue and filesystem source close their
    /// handles on it first.
    event_loop: OnceCell<super::event_loop::EventLoop>,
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
            fs_completions: RefCell::new(None),
            lookup_callbacks: RefCell::new(HashMap::new()),
            reactor: RefCell::new(None),
            spawn: RefCell::new(None),
            remote: RefCell::new(None),
            polling: Cell::new(false),
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten"))]
            gc_aggression: Cell::new(0),
            stale: Cell::new(0),
            next_id: Cell::new(0),
            next_seq: Cell::new(0),
            wake_deadline: Cell::new(None),
            ticks: RefCell::new(VecDeque::new()),
            microtasks: RefCell::new(VecDeque::new()),
            immediates: RefCell::new(VecDeque::new()),
            timers: RefCell::new(BinaryHeap::new()),
            ids: RefCell::new(HashMap::default()),
            unhandled: RefCell::new(VecDeque::new()),
            inbox: RefCell::new(Vec::new()),
            adopted: RefCell::new(HashMap::new()),
            evaluations: RefCell::new(HashMap::new()),
            import_frame: Cell::new(0),
            job_base: Cell::new(0),
            slots,
            event_loop: OnceCell::new(),
        }
    }

    fn slot(&self, index: usize) -> Value {
        self.slots[index].get()
    }

    /// Installs the context and logical stack of the job about to run.
    #[inline(always)]
    fn enter_job(&self, rt: &Rt, hv: Value, frame: Value, target: Value) {
        let edge = (self.slots[S_ASYNC_FRAME].replace(frame) != frame && frame.is_heap())
            | (self.slots[S_STACK_TARGET].replace(target) != target && target.is_heap());
        if edge {
            barrier(rt, hv);
        }
    }

    fn replace_slot(&self, rt: &Rt, hv: Value, index: usize, value: Value) {
        if self.slots[index].replace(value) != value && value.is_heap() {
            barrier(rt, hv);
        }
    }

    fn jobs_pending(&self) -> bool {
        !self.microtasks.borrow().is_empty()
            || !self.ticks.borrow().is_empty()
            || !self.inbox.borrow().is_empty()
            || self.remote_tasks()
    }

    /// Whether posted remote tasks wait.
    fn remote_tasks(&self) -> bool {
        return self.remote.borrow().as_ref().is_some_and(super::remote::RemoteSource::has_tasks);
    }
}

// SAFETY: `trace` reports every value of the queues, timer entries, id map, unhandled list,
// inbox, adoption and evaluation tables and slots; every store into them runs the owner's
// barrier (`barrier`); dropping the payload frees only Rust memory. No GC allocation happens
// while a `RefCell` borrow is held.
unsafe impl NativeObject for JsHost {
    fn trace(&self, tracer: &mut gc::Tracer) {
        if let Some(source) = self.fs_completions.borrow().as_ref() {
            source.trace(tracer);
        }
        for &(callback, frame) in self.lookup_callbacks.borrow().values() {
            tracer.value(callback);
            tracer.value(frame);
        }
        if let Some(reactor) = self.reactor.borrow().as_ref() {
            reactor.trace(tracer);
        }
        if let Some(spawn) = self.spawn.borrow().as_ref() {
            spawn.trace(tracer);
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

/// The value of this thread's `JS_HOST_KEY` (`UNBOUND` before the host exists), from the
/// thread's own copy: [`host_value`], the key's only writer, stores both.
#[inline(always)]
fn bound(vm: &VmThread) -> Value {
    debug_assert!(vm.local.js_host.get() == vm.state(&JS_HOST_KEY), "a host of another thread");
    vm.local.js_host.get()
}

/// The payload of this thread's host, given the bound value of its key.
#[inline(always)]
fn bound_host(value: &Value) -> &JsHost {
    // SAFETY: `host_value` is the only writer of the per-thread `JS_HOST_KEY` and stores the
    // `JsHost` it allocated; every caller passes that key's bound value, so the payload needs
    // no family or type check.
    unsafe { native::get_unchecked::<JsHost>(value) }
}

/// Records a new heap edge in the owner host.
#[inline]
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
    let value = bound(vm);
    // host_value is the only writer to this per-thread key.
    (!value.is_unbound()).then_some(value)
}

/// Capturing a context before the first job or `enterWith` does not create a host.
#[inline]
pub(super) fn async_frame(vm: &VmThread) -> Value {
    let hv = bound(vm);
    if hv.is_unbound() {
        return Value::UNDEFINED;
    }
    // SAFETY: `host_value` is the only writer of this per-thread key and stores the `JsHost`
    // it allocated, so a bound value needs no payload-type check.
    unsafe { native::get_unchecked::<JsHost>(&hv) }.slot(S_ASYNC_FRAME)
}

/// The native boundary and result of this host callback. Physical callers outside
/// the boundary (e.g. the module pumping the event loop) are not JS callers.
pub(super) fn stack_job(vm: &VmThread) -> Option<(usize, Value)> {
    let hv = existing(vm)?;
    let h = host_ref(&hv);
    let base = h.job_base.get();
    (base != 0).then(|| (base, h.slot(S_STACK_TARGET)))
}

/// A fused iterator handoff replaces the running job in place without popping a
/// queued reaction. Its saved promise must follow the new producer/consumer too.
pub(super) fn handoff_stack_target(vm: &VmThread, driver: Value) {
    let hv = bound(vm);
    host_ref(&hv).replace_slot(&vm.rt, hv, S_STACK_TARGET, driver);
}

/// A callback may install a different context even if it started in the current one.
/// Nested event loops displace both the async context and the logical stack: root
/// the previous job until the callback (including error handling) exits.
fn in_frame<R>(vm: &mut VmThread, hv: Value, frame: Value, target: Value, f: impl FnOnce(&mut VmThread) -> R) -> R {
    let h = host_ref(&hv);
    let prior = h.slot(S_ASYNC_FRAME);
    let prior_target = h.slot(S_STACK_TARGET);
    let prior_base = h.job_base.replace(vm.rt.th.base.addr());
    let run = |vm: &mut VmThread| {
        h.replace_slot(&vm.rt, hv, S_ASYNC_FRAME, frame);
        h.replace_slot(&vm.rt, hv, S_STACK_TARGET, target);
        let result = f(vm);
        h.replace_slot(&vm.rt, hv, S_STACK_TARGET, prior_target);
        h.replace_slot(&vm.rt, hv, S_ASYNC_FRAME, prior);
        h.job_base.set(prior_base);
        result
    };
    if prior.is_heap() || prior_target.is_heap() {
        abi::rooted(vm, 2, |vm, roots| {
            roots.set(0, prior);
            roots.set(1, prior_target);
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
    let hv = bound(vm);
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
    vm.local.js_host.set(value);
    vm.add_thread_exit_hook(on_thread_exit);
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
pub(super) fn fs_completions(host: &Value) -> &RefCell<Option<super::fs_native::CompletionSource>> {
    &host_ref(host).fs_completions
}

/// The remote task queue owned by this host.
pub(super) fn remote_source(host: &Value) -> &RefCell<Option<super::remote::RemoteSource>> {
    &host_ref(host).remote
}

/// This thread's libuv loop (ADR 0202), made on first use.
///
/// # Errors
/// `OSError` when libuv cannot make the loop (no descriptors left); allocation failures of
/// the host.
pub(super) fn io_loop(vm: &mut VmThread) -> PyResult<super::event_loop::Loop> {
    let hv = host_value(vm)?;
    if let Some(event_loop) = host_ref(&hv).event_loop.get() {
        return Ok(event_loop.handle());
    }
    let event_loop = super::event_loop::EventLoop::for_thread(vm)
        .map_err(|error| vm.rt.raise(Exc::OSError, format_args!("event loop: {error}")))?;
    let handle = event_loop.handle();
    // The cell was empty above, and making the loop ran no code of this host.
    let _ = host_ref(&hv).event_loop.set(event_loop);
    Ok(handle)
}

/// What wakes this thread's loop from other threads.
///
/// # Errors
/// As [`io_loop`].
pub(super) fn waker(vm: &mut VmThread) -> PyResult<Arc<super::event_loop::Waker>> {
    io_loop(vm)?;
    let hv = host_value(vm)?;
    Ok(Arc::clone(host_ref(&hv).event_loop.get().expect("made above").waker()))
}

fn existing_loop(h: &JsHost) -> Option<super::event_loop::Loop> {
    h.event_loop.get().map(super::event_loop::EventLoop::handle)
}

/// Whether the libuv loop's users keep the host alive (Node-API handles, async work,
/// filesystem requests); the host's own handles never do.
fn loop_alive(h: &JsHost) -> bool {
    existing_loop(h).is_some_and(super::event_loop::Loop::alive)
}

/// When the libuv loop next needs a turn.
fn loop_deadline(h: &JsHost) -> Option<Instant> {
    existing_loop(h).and_then(super::event_loop::Loop::deadline)
}

/// [`attach`]es to the running asyncio loop, if any: the I/O an entry point just started
/// (a watch, a filesystem request, a Node-API handle) then wakes that loop.
///
/// # Errors
/// Allocation failures and uncatchable exceptions of the loop calls.
pub(super) fn attach_running(vm: &mut VmThread) -> PyResult<()> {
    match running_loop(vm) {
        Some(lp) => attach(vm, lp),
        None => Ok(()),
    }
}

// No sig: it runs the I/O callbacks of the host.
#[cfg(any(target_os = "macos", target_os = "linux"))]
static IO_READY_DEF: MethodDef = MethodDef::method("_io_ready", NativeFn::NoArgs(io_ready));

/// The asyncio reader of the libuv loop's descriptor: [`run_io`], a checkpoint, and the
/// wake-up re-armed for what the callbacks scheduled.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn io_ready(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    run_io(vm, hv)?;
    checkpoint(vm)?;
    arm_if_running(vm, hv)?;
    Ok(Value::NONE)
}

/// Makes the libuv loop's backend descriptor a reader of the asyncio loop `lp` (moving it off
/// the loop it was registered with). The registration does not by itself keep `lp` alive
/// (`host_asyncio::watches_files`): what is referenced on the loop does, through [`is_idle`].
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn attach_io(vm: &mut VmThread, hv: Value, lp: Value) -> PyResult<()> {
    let Some(event_loop) = existing_loop(host_ref(&hv)) else { return Ok(()) };
    let previous = host_ref(&hv).slot(S_IO_LOOP);
    if previous == lp {
        return Ok(());
    }
    let fd = super::int_value(i64::from(event_loop.backend_fd()));
    if !previous.is_none() {
        call_named(&mut vm.rt, previous, "remove_reader", &[fd])?;
        set_slot(&vm.rt, hv, S_IO_LOOP, Value::NONE);
    }
    let callback = descr::new_native_function(&mut vm.rt, &IO_READY_DEF, Value::NONE)?;
    call_named(&mut vm.rt, lp, "add_reader", &[fd, callback])?;
    set_slot(&vm.rt, hv, S_IO_LOOP, lp);
    Ok(())
}

/// The libuv loop's backend descriptor when it is a reader of the asyncio loop `lp`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn io_reader_of(hv: &Value, lp: Value) -> Option<RawFd> {
    let h = host_ref(hv);
    existing_loop(h).filter(|_| h.slot(S_IO_LOOP) == lp).map(super::event_loop::Loop::backend_fd)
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
pub(super) fn reactor(host: &Value) -> &RefCell<Option<super::reactor::Reactor>> {
    &host_ref(host).reactor
}

/// The owning host's pending DNS callbacks. Inserts must run its write barrier.
pub(super) fn lookup_callbacks(host: &Value) -> &RefCell<HashMap<u64, (Value, Value)>> {
    &host_ref(host).lookup_callbacks
}

/// The running children and pipes owned by this host (ADR 0202).
pub(super) fn spawn(host: &Value) -> &RefCell<Option<super::spawn_native::Processes>> {
    &host_ref(host).spawn
}

/// Whether the reactor has reports waiting for the next dispatch.
fn reactor_ready(hv: &Value) -> bool {
    host_ref(hv).reactor.borrow().as_ref().is_some_and(super::reactor::Reactor::has_ready)
}

fn reactor_referenced(hv: &Value) -> bool {
    host_ref(hv).reactor.borrow().as_ref().is_some_and(super::reactor::Reactor::is_referenced)
}

fn reactor_watching(hv: &Value) -> bool {
    host_ref(hv).reactor.borrow().as_ref().is_some_and(super::reactor::Reactor::has_watches)
}

/// Node's poll phase, never waiting: one turn of the libuv loop (not re-entrantly; Node-API
/// callbacks run in it, and the reactor notes ready descriptors), a checkpoint for what it
/// queued, then the callbacks of ready descriptors and exited children.
pub(super) fn run_io(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let h = host_ref(&hv);
    if let Some(event_loop) = existing_loop(h)
        && !h.polling.get()
    {
        if h.immediates.borrow().is_empty() || !event_loop.wake_only() {
            h.polling.set(true);
            event_loop.run();
            host_ref(&hv).polling.set(false);
        }
        checkpoint(vm)?;
    }
    super::reactor::dispatch(vm, hv).map(drop)?;
    super::net_native::dispatch(vm)?;
    super::spawn_native::dispatch(vm, hv)?;
    Ok(())
}

/// Calls the I/O callback `callback(argument)` as a macrotask: an error it throws is
/// uncaught, and a checkpoint follows.
///
/// # Errors
/// Uncatchable exceptions.
pub(super) fn run_io_callback(vm: &mut VmThread, hv: Value, frame: Value, callback: Value, argument: Value) -> PyResult<()> {
    in_frame(vm, hv, frame, Value::UNDEFINED, |vm| {
        call_this(&mut vm.rt, callback, Value::UNDEFINED, &[argument])
            .map(drop)
            .or_else(|_| uncaught_pending(vm))
    })?;
    checkpoint(vm)
}

/// `Bun.unsafe.gcAggressionLevel(level)`: sets the level (0, 1 or 2; anything else keeps it)
/// and returns the previous one.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten"))]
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
        level => super::runtime_native::collect_garbage(vm, level == 2).map(drop),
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
        if super::fs_native::is_referenced(&hv) {
            return false;
        }
        h.refs.get() == 0
            && h.resumes.get() == 0
            && h.external_work.get() == 0
            && !h.jobs_pending()
            && !reactor_referenced(&hv)
            && !loop_alive(h)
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
#[inline]
pub(crate) fn enqueue(vm: &mut VmThread, job: Job) -> PyResult<()> {
    let hv = bound(vm);
    if hv.is_unbound() {
        return enqueue_first(vm, job, None);
    }
    let frame = bound_host(&hv).slot(S_ASYNC_FRAME);
    enqueue_on(vm, hv, job, frame)
}

/// Schedules a promise reaction in the context captured at registration.
#[inline]
pub(super) fn enqueue_reaction(vm: &mut VmThread, job: Job, frame: Value) -> PyResult<()> {
    let hv = bound(vm);
    if hv.is_unbound() {
        return enqueue_first(vm, job, Some(frame));
    }
    enqueue_on(vm, hv, job, frame)
}

/// The thread's first microtask: creates its host (`frame` `None`: the current context).
#[cold]
#[inline(never)]
fn enqueue_first(vm: &mut VmThread, job: Job, frame: Option<Value>) -> PyResult<()> {
    let hv = host_value(vm)?;
    let frame = frame.unwrap_or_else(|| bound_host(&hv).slot(S_ASYNC_FRAME));
    enqueue_on(vm, hv, job, frame)
}

/// Appends `job`, to run in the context `frame`, to the microtasks of the host `hv` (the
/// bound value of `JS_HOST_KEY`).
#[inline(always)]
fn enqueue_on(vm: &mut VmThread, hv: Value, job: Job, frame: Value) -> PyResult<()> {
    let h = bound_host(&hv);
    append(&vm.rt, hv, h, job, frame);
    if h.draining.get() {
        return Ok(());
    }
    request_drain(vm, hv, h)
}

/// [`enqueue_on`] without the drain request: the last microtask of the host `h` of `hv`.
#[inline(always)]
fn append(rt: &Rt, hv: Value, h: &JsHost, job: Job, frame: Value) {
    h.microtasks.borrow_mut().push_back(ScheduledJob { job: queued(job), frame });
    barrier(rt, hv);
}

/// `job` as the queue holds it.
#[inline(always)]
fn queued(mut job: Job) -> Job {
    // The unselected `then` callback and its captured values need not survive
    // settlement just because the selected callback is waiting for its FIFO turn.
    if let JobKind::Reaction(ReactionKind::Then | ReactionKind::Handle, to) = job.kind {
        job.v[if to == PromiseState::Fulfilled { 2 } else { 1 }] = Value::UNDEFINED;
    }
    job
}

/// The straight end of a job of the persistent job driver whose coroutine, driven by the
/// promise `driver`, returned `value`, as `asyncfn::job_left` does it when settling takes
/// no allocation, safepoint or user code (`promise::fulfill_driver`): the promise's one
/// reaction is queued in its context, and the microtask that follows is popped when it is a
/// resumption whose frame fits `room` value-stack slots and the recursion limit (the
/// reaction itself, never stored, when no microtask waits). Only the job driver calls
/// this, with no tracing function active.
#[inline]
pub(super) fn job_returned(vm: &VmThread, driver: Value, value: Value, room: usize) -> asyncfn::JobReturned {
    let hv = bound(vm);
    if hv.is_unbound() {
        return asyncfn::JobReturned::Unsettled;
    }
    let h = bound_host(&hv);
    if !h.draining.get() || h.exit_requested.get() {
        return asyncfn::JobReturned::Unsettled;
    }
    let Some(reaction) = promise::fulfill_driver(&vm.rt, driver, value) else {
        return asyncfn::JobReturned::Unsettled;
    };
    if let Some((job, frame)) = reaction {
        // The only microtask is the front one: run from here as `next_resumption` would
        // pop it, when it fits.
        if h.microtasks.borrow().is_empty()
            && let Some(next) = fitting_resumption(vm, &job, room)
        {
            h.enter_job(&vm.rt, hv, frame, next.driver);
            return asyncfn::JobReturned::Next(next);
        }
        append(&vm.rt, hv, h, job, frame);
    }
    next_resumption(vm, hv, h, room)
}

/// The resumption the microtask `job` makes (`asyncfn::job_resumption`) when its frame fits
/// `room` value-stack slots and the recursion limit.
#[inline(always)]
fn fitting_resumption(vm: &VmThread, job: &Job, room: usize) -> Option<asyncfn::JobResumption> {
    let resumption = asyncfn::job_resumption(&vm.rt, job)?;
    (resumption.object.nslots() + FRAME_HEADER_SLOTS <= room && vm.rt.th.depth < vm.rt.th.recursion_limit())
        .then_some(resumption)
}

/// [`enqueue`] from a job of the running checkpoint: appends `job` in the current context
/// with no drain to request, so nothing allocates on the heap or runs. False, with nothing
/// done, when no checkpoint of this thread's host is running.
#[inline]
pub(super) fn append_job(vm: &VmThread, job: Job) -> bool {
    let hv = bound(vm);
    if hv.is_unbound() {
        return false;
    }
    let h = bound_host(&hv);
    if !h.draining.get() {
        return false;
    }
    append(&vm.rt, hv, h, job, h.slot(S_ASYNC_FRAME));
    true
}

/// The end of a job whose coroutine suspended again with its await subscribed
/// (`generator::suspend_job`): what follows it, as [`job_returned`] finds it.
#[inline]
pub(super) fn job_suspended(vm: &VmThread, room: usize) -> asyncfn::JobReturned {
    let hv = bound(vm);
    if hv.is_unbound() {
        return asyncfn::JobReturned::Settled;
    }
    let h = bound_host(&hv);
    if !h.draining.get() || h.exit_requested.get() {
        return asyncfn::JobReturned::Settled;
    }
    next_resumption(vm, hv, h, room)
}

/// Whether a checkpoint of this thread's host is running its jobs with no exit requested:
/// what [`job_returned`] and [`job_suspended`] need to go on with the next microtask.
#[inline(always)]
pub(super) fn job_drains(vm: &VmThread) -> bool {
    let hv = bound(vm);
    if hv.is_unbound() {
        return false;
    }
    let h = bound_host(&hv);
    h.draining.get() && !h.exit_requested.get()
}

/// The settling half of [`job_returned`], for a job a trace ends in place
/// (`generator::traced_job_returns`): `driver` fulfilled with `value`, its one reaction
/// (if any) handed back for [`claimed_resumption`] or [`job_queued`] to place last in
/// line with nothing run in between; `None`, with nothing done, where [`job_returned`] is
/// `Unsettled`.
#[inline(always)]
pub(super) fn job_fulfilled(vm: &VmThread, driver: Value, value: Value) -> Option<Option<asyncfn::SettledJob>> {
    let hv = bound(vm);
    if hv.is_unbound() {
        return None;
    }
    let h = bound_host(&hv);
    if !h.draining.get() || h.exit_requested.get() {
        return None;
    }
    promise::fulfill_driver(&vm.rt, driver, value)
}

/// Appends the reaction [`job_fulfilled`] handed back, in its context.
#[inline(always)]
pub(super) fn job_queued(vm: &VmThread, (job, frame): asyncfn::SettledJob) {
    let hv = bound(vm);
    append(&vm.rt, hv, bound_host(&hv), job, frame);
}

/// Pops the front microtask of the draining host `h` of `hv` when it is a resumption whose
/// frame fits `room` value-stack slots and the recursion limit, its context installed;
/// `Settled`, with nothing done, for anything else.
#[inline(always)]
fn next_resumption(vm: &VmThread, hv: Value, h: &JsHost, room: usize) -> asyncfn::JobReturned {
    let mut queue = h.microtasks.borrow_mut();
    let Some(&ScheduledJob { job, frame }) = queue.front() else {
        return asyncfn::JobReturned::Settled;
    };
    let Some(resumption) = fitting_resumption(vm, &job, room) else {
        return asyncfn::JobReturned::Settled;
    };
    queue.pop_front();
    drop(queue);
    h.enter_job(&vm.rt, hv, frame, resumption.driver);
    asyncfn::JobReturned::Next(resumption)
}

/// [`next_resumption`] for a job a trace ended in place (`generator::traced_job_awaits`,
/// `traced_job_returns`, which found the host draining), after `settled`, the reaction
/// [`job_fulfilled`] handed back, took its place as the last microtask: takes the front
/// microtask when it is a resumption that fits as there and that `claim` accepts (the trace
/// at its resume point can be entered), its context installed. `settled` itself is that
/// microtask when none waits, and then goes from the promise to the frame without a turn
/// in the queue. `None`, with everything queued, for anything else: the job driver finds
/// what follows.
#[inline(always)]
pub(super) fn claimed_resumption(
    vm: &VmThread,
    settled: Option<asyncfn::SettledJob>,
    room: usize,
    claim: impl FnOnce(&asyncfn::JobResumption) -> bool,
) -> Option<asyncfn::JobResumption> {
    let hv = bound(vm);
    let h = bound_host(&hv);
    let mut queue = h.microtasks.borrow_mut();
    // `settled` alone in line is the front microtask without a turn in the queue.
    let alone = match settled {
        Some(settled) if queue.is_empty() => Some(settled),
        Some((job, frame)) => {
            queue.push_back(ScheduledJob { job: queued(job), frame });
            barrier(&vm.rt, hv);
            None
        }
        None => None,
    };
    let (job, frame) = match &alone {
        Some((job, frame)) => (job, *frame),
        None => {
            let front = queue.front()?;
            (&front.job, front.frame)
        }
    };
    let resumption = match fitting_resumption(vm, job, room) {
        Some(resumption) if claim(&resumption) => resumption,
        _ => {
            if let Some((job, frame)) = alone {
                queue.push_back(ScheduledJob { job: queued(job), frame });
                barrier(&vm.rt, hv);
            }
            return None;
        }
    };
    if alone.is_none() {
        queue.pop_front();
    }
    drop(queue);
    h.enter_job(&vm.rt, hv, frame, resumption.driver);
    Some(resumption)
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
    request_drain(vm, hv, h)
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
    if let Some(event_loop) = h.event_loop.get() {
        event_loop.waker().wake();
    }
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
    let fs_pending = super::fs_native::has_pending(&hv);
    if !fs_pending && !h.jobs_pending() && h.unhandled.borrow().is_empty() {
        return Ok(());
    }
    h.draining.set(true);
    let outcome = super::fs_native::drain(vm, hv).and_then(|()| drain(vm, hv));
    host_ref(&hv).draining.set(false);
    outcome
}

fn drain(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let h = host_ref(&hv);
    loop {
        take_inbox(&vm.rt, hv);
        // One posted native task per round, followed by the ticks and microtasks it queued
        // (Node drains them after every native callback).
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
                in_frame(vm, hv, job.frame, job.job.stack_target(), |vm| {
                    run_job(vm, &job.job).or_else(|_| uncaught_pending(vm))
                })?;
            }
            if h.microtasks.borrow().is_empty() {
                break;
            }
            microtask_phase(vm, hv)?;
        }
        report_unhandled(vm, hv)?;
        if h.exit_requested.get() || !h.jobs_pending() {
            return Ok(());
        }
    }
}

/// Runs one job natively; the caller reports an escaping catchable error as uncaught.
#[inline]
fn run_job(vm: &mut VmThread, job: &Job) -> PyResult<()> {
    match job.kind {
        JobKind::Reaction(..) | JobKind::ResolveThenable | JobKind::Settle(_) | JobKind::ForwardFinally(_) => {
            promise::run_job(vm, job)
        }
        JobKind::Resume => asyncfn::step(vm, job.v[0], StepInput::Send(Value::NONE)),
        JobKind::AsyncIteratorItem => asyncfn::resume_boxed_item(vm, job.v[0], job.v[3]),
        JobKind::Callback => call_with_args(vm, job.v[0], Value::UNDEFINED, job.v[1]),
        JobKind::Immediate => Ok(()),
    }
}

/// The microtask phase of [`drain`]: runs microtasks until none is left or an exit is
/// requested, each in the context captured when it was scheduled, reporting catchable
/// errors as uncaught.
///
/// The context and logical stack of whatever started the checkpoint are saved once for the
/// phase rather than per job ([`in_frame`]): nothing reads them between two microtasks, and
/// they are back in place while an error is reported and when the phase ends.
fn microtask_phase(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let h = host_ref(&hv);
    let prior = h.slot(S_ASYNC_FRAME);
    let prior_target = h.slot(S_STACK_TARGET);
    let base = vm.rt.th.base.addr();
    let prior_base = h.job_base.replace(base);
    let run = |vm: &mut VmThread| -> PyResult<()> {
        loop {
            let outcome = run_microtask_batch(vm, hv);
            h.replace_slot(&vm.rt, hv, S_STACK_TARGET, prior_target);
            h.replace_slot(&vm.rt, hv, S_ASYNC_FRAME, prior);
            h.job_base.set(prior_base);
            if outcome.is_ok() {
                return Ok(());
            }
            uncaught_pending(vm)?;
            h.job_base.set(base);
        }
    };
    if prior.is_heap() || prior_target.is_heap() {
        abi::rooted(vm, 2, |vm, roots| {
            roots.set(0, prior);
            roots.set(1, prior_target);
            run(vm)
        })
    } else {
        run(vm)
    }
}

/// Runs microtasks, each in its own context, until none is left, an exit is requested or one
/// fails (its context still installed: [`microtask_phase`] restores the caller's).
///
/// A microtask that resumes a JS-driven frame starts the persistent job driver
/// (`asyncfn::run_job_driver`, ADR 0196), which goes on with the microtasks that follow in
/// the same interpreter activation ([`next_job_resumption`]), as this loop would.
fn run_microtask_batch(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    while let Some(resumption) = run_plain_microtasks(vm, hv, None)? {
        asyncfn::run_job_driver(vm, resumption)?;
    }
    Ok(())
}

/// What the persistent job driver runs after the frame it just finished: the microtasks
/// that follow, in their own contexts, as [`run_microtask_batch`] would, up to the first one
/// that resumes a JS-driven frame (`asyncfn::job_resumption`), which is popped and returned
/// for the driver to run in place when its frame fits `room` value-stack slots and the
/// recursion limit. `None`, the remaining microtasks left to the host's loop, when that
/// frame does not fit, a tracing function is active, an exit is requested or none is left.
/// Only the job driver calls this, between two microtasks of the microtask phase of
/// [`drain`].
///
/// # Errors
/// A failed microtask's error, pending, for the host's loop to report (as the job's own).
pub(crate) fn next_job_resumption(vm: &mut VmThread, room: usize) -> PyResult<Option<asyncfn::JobResumption>> {
    let hv = bound(vm);
    if hv.is_unbound() {
        return Ok(None);
    }
    run_plain_microtasks(vm, hv, Some(room))
}

/// The one loop over the microtasks of the host `hv` (the bound value of `JS_HOST_KEY`), the
/// host and the popped job held in locals: runs each natively in its own context until one
/// resumes a JS-driven frame, which is returned with its context installed for the caller to
/// run. With `room`, the job driver's (value-stack slots above its frame's base), a
/// resumption whose frame does not fit it or the recursion limit stays queued and ends the
/// run, as does an active tracing function, under which the host's loop (no `room`) runs
/// every job natively.
///
/// `None` once no microtask is left or an exit is requested.
///
/// # Errors
/// A failed microtask's error, pending, its context still installed.
fn run_plain_microtasks(
    vm: &mut VmThread,
    hv: Value,
    room: Option<usize>,
) -> PyResult<Option<asyncfn::JobResumption>> {
    let h = bound_host(&hv);
    loop {
        if h.exit_requested.get() {
            return Ok(None);
        }
        let tracing = vm.tracing_active();
        if tracing && room.is_some() {
            return Ok(None);
        }
        let front = h.microtasks.borrow_mut().pop_front();
        let Some(ScheduledJob { job, frame }) = front else {
            return Ok(None);
        };
        let resumption = if tracing { None } else { asyncfn::job_resumption(&vm.rt, &job) };
        if let Some(resumption) = resumption {
            if let Some(room) = room
                && (resumption.object.nslots() + FRAME_HEADER_SLOTS > room
                    || vm.rt.th.depth >= vm.rt.th.recursion_limit())
            {
                // Back where it was (the slot just vacated: no allocation), for the host's
                // loop.
                h.microtasks.borrow_mut().push_front(ScheduledJob { job, frame });
                return Ok(None);
            }
            h.enter_job(&vm.rt, hv, frame, resumption.driver);
            return Ok(Some(resumption));
        }
        h.enter_job(&vm.rt, hv, frame, job.stack_target());
        match job.kind {
            // The extra turn of a `finally`: its settlement, in the same context.
            JobKind::ForwardFinally(ok) => {
                enqueue_on(vm, hv, Job { kind: JobKind::Settle(ok), v: job.v }, frame)?;
            }
            // The common settlements, their operands straight from the job (as
            // `promise::run_job` decodes them).
            JobKind::Settle(true) => promise::resolve_unlocked(vm, job.v[0], job.v[1])?,
            JobKind::Reaction(ReactionKind::Adopt, PromiseState::Fulfilled) => {
                promise::resolve_unlocked(vm, job.v[0], job.v[3])?;
            }
            // A `then` without a handler for the outcome passes it on to the derived promise.
            JobKind::Reaction(ReactionKind::Then, to)
                if !is_callable(&vm.rt, job.v[if to == PromiseState::Fulfilled { 1 } else { 2 }]) =>
            {
                promise::settle_derived(vm, job.v[0], to == PromiseState::Fulfilled, job.v[3])?;
            }
            _ => run_job(vm, &job)?,
        }
    }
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
    let text = super::format_stack_overflow(&mut vm.rt, reason)
        .unwrap_or_else(|| format!("{prefix} {}\n", format_reason(vm, reason)));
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
/// A timeout the host keeps by id while it is active (`JsHost::ids`): its id was read as a
/// number, or it repeats (an interval is active with no heap entry while its callback runs).
/// Any other active timeout is found by its heap entry ([`active_by_id`]).
const BY_ID: i64 = 1 << 5;

const fn small(value: i64) -> Value {
    Value::int(value).expect("small ints are immediate")
}

/// The fields of a timer or immediate handle, found once per operation: its header caches
/// their count, so no layout is consulted.
#[derive(Clone, Copy)]
struct Handle(objects::layout::Fields);

impl Handle {
    /// The view of `handle`; `None` for a value that has no handle's fields.
    #[inline(always)]
    fn of(handle: Value) -> Option<Self> {
        instance::cached_fields(handle).filter(|fields| fields.len() >= usize::from(HANDLE_FIELDS)).map(Self)
    }

    #[inline(always)]
    fn int(self, field: u32) -> i64 {
        let value = self.0.get(field as usize);
        if value.is_int() { value.as_int() } else { 0 }
    }

    #[inline(always)]
    fn flags(self) -> i64 {
        self.int(H_FLAGS)
    }

    #[inline(always)]
    fn set_flags(self, rt: &Rt, value: i64) {
        self.0.set(rt, H_FLAGS as usize, small(value));
    }

    /// Marks the handle `handle` active (counted in `refs` when referenced; a timeout by id).
    fn activate(self, rt: &Rt, hv: Value, handle: Value) {
        let f = self.flags();
        if f & ACTIVE != 0 {
            return;
        }
        self.set_flags(rt, f | ACTIVE);
        let h = host_ref(&hv);
        if f & REFED != 0 {
            h.refs.set(h.refs.get() + 1);
        }
        if f & BY_ID != 0 {
            h.ids.borrow_mut().insert(self.int(H_ID), handle);
            barrier(rt, hv);
        }
    }

    /// Marks the handle inactive; its heap entry (if any) goes stale.
    fn deactivate(self, rt: &Rt, hv: Value) {
        let f = self.flags();
        if f & ACTIVE == 0 {
            return;
        }
        self.set_flags(rt, f & !ACTIVE);
        let h = host_ref(&hv);
        if f & REFED != 0 {
            h.refs.set(h.refs.get().saturating_sub(1));
        }
        if f & IMMEDIATE == 0 {
            if f & BY_ID != 0 {
                h.ids.borrow_mut().remove(&self.int(H_ID));
            }
            h.stale.set(h.stale.get() + 1);
        }
    }
}

fn int_field(handle: Value, field: u32) -> i64 {
    Handle::of(handle).map_or(0, |view| view.int(field))
}

fn flags(handle: Value) -> i64 {
    int_field(handle, H_FLAGS)
}

fn set_flags(rt: &Rt, handle: Value, value: i64) {
    if let Some(view) = Handle::of(handle) {
        view.set_flags(rt, value);
    }
}

/// A delay of `ms` milliseconds.
fn delay(ms: f64) -> Duration {
    Duration::from_secs_f64(ms / 1000.0)
}

/// The delay of a timeout handle.
fn delay_of(rt: &Rt, handle: Value) -> Duration {
    let value = instance::field(rt, handle, H_DELAY);
    delay(if value.is_float() { value.as_f64() } else if value.is_int() { value.as_int() as f64 } else { 1.0 })
}

/// Whether `value` is a timer or immediate handle.
fn is_handle(rt: &Rt, value: Value) -> bool {
    is_js_instance(rt, value, &JS_TIMEOUT_TYPE) || is_js_instance(rt, value, &JS_IMMEDIATE_TYPE)
}

/// Whether a heap entry still stands for its handle's schedule.
fn live(entry: &TimerEntry) -> bool {
    Handle::of(entry.handle).is_some_and(|view| {
        view.flags() & ACTIVE != 0 && u64::try_from(view.int(H_SEQ)).is_ok_and(|seq| seq == entry.seq)
    })
}

fn next_deadline_of(h: &JsHost) -> Option<Instant> {
    if !h.immediates.borrow().is_empty() {
        return Some(EPOCH.now());
    }
    let driven = loop_deadline(h);
    let mut timers = h.timers.borrow_mut();
    while let Some(entry) = timers.peek() {
        if live(entry) {
            return Some(driven.map_or(entry.deadline, |due| due.min(entry.deadline)));
        }
        timers.pop();
        h.stale.set(h.stale.get().saturating_sub(1));
    }
    driven
}

/// [`Handle::activate`] of any value's handle.
fn activate(rt: &Rt, hv: Value, handle: Value) {
    if let Some(view) = Handle::of(handle) {
        view.activate(rt, hv, handle);
    }
}

/// [`Handle::deactivate`] of any value's handle.
fn deactivate(rt: &Rt, hv: Value, handle: Value) {
    if let Some(view) = Handle::of(handle) {
        view.deactivate(rt, hv);
    }
}

/// The active timeout of host `h` with id `id`: one kept by id, else the one a live heap
/// entry schedules (every active timeout without [`BY_ID`] has one).
fn active_by_id(h: &JsHost, id: i64) -> Option<Value> {
    if let Some(&handle) = h.ids.borrow().get(&id) {
        return Some(handle);
    }
    h.timers
        .borrow()
        .iter()
        .find(|entry| live(entry) && int_field(entry.handle, H_ID) == id)
        .map(|entry| entry.handle)
}

/// Drops stale heap entries once they are most of the heap.
fn compact(h: &JsHost) {
    let stale = h.stale.get();
    let mut timers = h.timers.borrow_mut();
    if stale > 64 && stale * 2 > timers.len() {
        timers.retain(|entry| live(entry));
        h.stale.set(0);
    }
}

/// (Re)schedules a timeout handle at `deadline` and activates it.
fn schedule_timer(vm: &mut VmThread, hv: Value, handle: Value, deadline: Instant) -> PyResult<()> {
    let h = host_ref(&hv);
    let view = Handle::of(handle).expect("a timeout handle");
    if view.flags() & ACTIVE != 0 {
        h.stale.set(h.stale.get() + 1);
    }
    let seq = h.next_seq.get() + 1;
    h.next_seq.set(seq);
    view.0.set(&vm.rt, H_SEQ as usize, small(i64::try_from(seq).unwrap_or(i64::MAX)));
    view.activate(&vm.rt, hv, handle);
    compact(h);
    h.timers.borrow_mut().push(TimerEntry { deadline, seq, handle });
    barrier(&vm.rt, hv);
    if bound(vm) == hv {
        arm_if_running(vm, hv)?;
    }
    Ok(())
}

/// A new handle of `key`'s type owned by this thread's host.
fn new_handle(vm: &mut VmThread, key: &'static TypeKey, callback: Value, args: &[Value], delay: f64, f: i64) -> PyResult<(Value, Value)> {
    let hv = host_value(vm)?;
    let ty = registered(&mut vm.rt, key)?;
    let args = tuple::from_slice(&mut vm.rt, args)?;
    let h = host_ref(&hv);
    let id = h.next_id.get() + 1;
    h.next_id.set(id);
    let frame = if f & IMMEDIATE == 0 { h.slot(S_ASYNC_FRAME) } else { Value::UNBOUND };
    // In `H_*` order. The native stack's conservative scan keeps the fresh argument tuple
    // alive across the handle's allocation.
    let fields: [Value; HANDLE_FIELDS as usize] = [
        small(id),
        callback,
        args,
        Value::from_f64(delay),
        small(f | REFED),
        small(0),
        hv,
        frame,
        Value::UNBOUND,
    ];
    let handle = instance::new_with_fields(&mut vm.rt, ty, fields)?;
    Ok((hv, handle))
}

/// `setTimeout`/`setInterval`/`callLater`: a `Timeout` firing after `delay` ms.
fn new_timer(vm: &mut VmThread, callback: Value, delay: f64, repeat: bool, args: &[Value]) -> PyResult<Value> {
    let (hv, handle) = new_handle(vm, &JS_TIMEOUT_TYPE, callback, args, delay, if repeat { REPEAT | BY_ID } else { 0 })?;
    let deadline = EPOCH.now() + self::delay(delay);
    schedule_timer(vm, hv, handle, deadline)?;
    Ok(handle)
}

/// `setImmediate`/`callSoon`: an `Immediate` running after the due timers.
pub(super) fn new_immediate(vm: &mut VmThread, callback: Value, args: &[Value]) -> PyResult<Value> {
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
    // A value with a host in that field is a handle.
    let Some(view) = Handle::of(handle) else { return };
    view.set_flags(rt, view.flags() | CLEARED);
    view.deactivate(rt, hv);
}

/// Fires the timers due now, in (deadline, creation) order, each followed by a checkpoint.
fn run_due_timers(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let now = EPOCH.now();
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
        if !live(&entry) {
            h.stale.set(h.stale.get().saturating_sub(1));
            continue;
        }
        fire_timer(vm, hv, entry.handle)?;
    }
}

/// Runs one due timer: a timeout deactivates first; an interval reschedules from the time
/// its callback started unless the callback cleared or refreshed it.
fn fire_timer(vm: &mut VmThread, hv: Value, handle: Value) -> PyResult<()> {
    let started = EPOCH.now();
    let f = flags(handle);
    let seq = instance::field(&vm.rt, handle, H_SEQ);
    if f & REPEAT == 0 {
        deactivate(&vm.rt, hv, handle);
    }
    let callback = instance::field(&vm.rt, handle, H_CALLBACK);
    let args = instance::field(&vm.rt, handle, H_ARGS);
    let frame = instance::field(&vm.rt, handle, H_FRAME);
    in_frame(vm, hv, frame, Value::UNDEFINED, |vm| {
        call_with_args(vm, callback, handle, args).or_else(|_| uncaught_pending(vm))
    })?;
    if f & REPEAT != 0
        && flags(handle) & ACTIVE != 0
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
        if job.kind == JobKind::Immediate && flags(job.v[0]) & ACTIVE == 0 {
            continue;
        }
        in_frame(vm, hv, frame, job.stack_target(), |vm| {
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
fn request_drain(vm: &mut VmThread, hv: Value, h: &JsHost) -> PyResult<()> {
    if h.draining.get() {
        return Ok(());
    }
    let Some(lp) = running_loop(vm) else {
        return Ok(());
    };
    if h.slot(S_DRAIN_LOOP) == lp {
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    attach_io(vm, hv, lp)?;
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
    // Windows has no libuv descriptor for an asyncio loop to read (`uv_backend_fd` is -1
    // there), so a live loop's completions are polled instead of awaited.
    #[cfg(windows)]
    let poll = loop_alive(h).then(|| EPOCH.now() + Duration::from_millis(1));
    #[cfg(not(windows))]
    let poll = None;
    let Some(deadline) = next_deadline_of(h).or(poll) else {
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
    let delay = deadline.saturating_duration_since(EPOCH.now()).as_secs_f64();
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
    // The jobs may have started libuv handles (Node-API) that need a loop turn before the
    // backend descriptor reflects them.
    if let Some(hv) = existing(vm) {
        arm_if_running(vm, hv)?;
    }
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
/// native stack budget, with the same catchable JS `RangeError`.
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
    let evaluation = body(vm).inspect_err(|_| stop_on_exit(vm))?;
    let main = promise::is_promise(&vm.rt, evaluation).then_some(evaluation);
    if let Some(p) = main {
        promise::watch_main(vm, p)?;
    }
    run_until_idle(vm).inspect_err(|_| stop_on_exit(vm))?;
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

/// Ends the host's work when the program ends through `SystemExit` (`process.exit`) or
/// `KeyboardInterrupt`: as in Node and Bun, no queued job runs after that, not even in the
/// thread's final checkpoint ([`on_thread_exit`]).
fn stop_on_exit(vm: &VmThread) {
    if uncatchable_pending(&vm.rt)
        && let Some(hv) = existing(vm)
    {
        host_ref(&hv).exit_requested.set(true);
    }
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
        if vm.rt.heap_mut().note_turn() {
            collect_at_turn(vm)?;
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

/// The end of a loop turn: the job queues are empty and the next timers, IO callbacks and
/// immediates have not started, so what the turn's jobs allocated is mostly dead. Lets the
/// heap collect it now ([`gc::Heap::collect_at_turn`]) rather than in the middle of the next
/// turn's burst, when the nursery budget happens to run out.
#[cold]
fn collect_at_turn(vm: &mut VmThread) -> PyResult<()> {
    let floor = vm.driver_native_sp();
    if vm.rt.heap_mut().collect_at_turn(floor) {
        vm.service_collector_queues()?;
    }
    Ok(())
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

/// How long [`wait_for_work`] watches the loop before sleeping while the host has filesystem
/// requests in flight ([`super::event_loop::spin`]).
#[cfg(unix)]
const FS_SPIN: std::time::Duration = std::time::Duration::from_micros(50);

/// Blocks, with the GIL released, until the next deadline (a JS timer, or the libuv loop's
/// own: its next timer, or now when it has callbacks to run or registrations to flush) or
/// until the loop has events: a foreign-thread settlement or posted task, a filesystem
/// completion, a watched descriptor or child exit, or a signal (whose Python handler runs;
/// `KeyboardInterrupt` propagates). Returns at once when work is due. Without libuv (other
/// platforms) the thread parks on its wait word instead.
fn wait_for_work(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    // Made first, so the deadline below covers a loop whose registrations are still unflushed,
    // and before the signal check: once the default loop exists a signal wakes it.
    let event_loop = io_loop(vm)?;
    vm.service_poll()?;
    let h = host_ref(&hv);
    if h.jobs_pending() {
        return Ok(());
    }
    if reactor_ready(&hv) || super::fs_native::has_ready(&hv) {
        return Ok(());
    }
    let deadline = next_deadline_of(h);
    if deadline.is_some_and(|due| due <= EPOCH.now()) {
        return Ok(());
    }
    let timeout = deadline.map_or(-1, |deadline| {
        let delay = deadline.saturating_duration_since(EPOCH.now());
        let millis = delay.as_nanos().div_ceil(1_000_000);
        i32::try_from(millis).unwrap_or(i32::MAX)
    });
    let backend = event_loop.backend();
    #[cfg(unix)]
    let spin = super::fs_native::has_requests(&hv);
    crate::stack_sampler::enter_idle(vm);
    let result = vm.allow_threads(move || {
        // A filesystem request usually completes within microseconds.
        #[cfg(unix)]
        if spin && super::event_loop::spin(backend, FS_SPIN) {
            return Ok(());
        }
        super::event_loop::wait(backend, timeout)
    });
    crate::stack_sampler::leave_idle(vm);
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => vm.service_poll(),
        Err(error) => Err(vm.rt.raise(Exc::OSError, format_args!("event loop wait: {error}"))),
    }
}

/// Whether anything at all could still settle a promise: queued jobs, immediates or live
/// timers (referenced or not).
fn has_any_work(hv: Value) -> bool {
    if super::fs_native::has_pending(&hv) {
        return true;
    }
    let h = host_ref(&hv);
    h.jobs_pending()
        || h.resumes.get() > 0
        || h.external_work.get() > 0
        || reactor_watching(&hv)
        || loop_alive(h)
        || next_deadline_of(h).is_some()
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
    // Handled before waiting: the waiter takes `p`'s rejection, and a checkpoint inside
    // `drive_until_settled` reports rejections that are still unhandled. Marking only after
    // the wait let such a checkpoint report a promise this call was already observing.
    promise::mark_handled(&vm.rt, p);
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
        if settled(&*vm) || !has_any_work(hv) {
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
    function("setTimeout", set_timeout).with_trace(trace_set_timeout).with_probe(probe_set_timeout),
    function("setInterval", set_interval),
    // Leaves: clearing a timer rewrites its handle's flags and the host's counters.
    function("clearTimeout", clear_timer).as_leaf(TIMER_CLEAR),
    function("clearInterval", clear_timer).as_leaf(TIMER_CLEAR),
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

const ASYNC_FRAME_READ: SigEffects = SigEffects::READS.union(SigEffects::WRITES);
const TIMER_CLEAR: SigEffects = SigEffects::READS.union(SigEffects::WRITES);
const ASYNC_FRAME_WRITE: SigEffects = ASYNC_FRAME_READ.union(SigEffects::ALLOCATES).union(SigEffects::THROWS);

static LOOP_FUNCTIONS: &[MethodDef] = &[
    QUEUE_MICROTASK,
    function("nextTick", next_tick),
    // Leaves (they read and replace one host slot; the first call of a thread may allocate
    // its host), so a trace that inlined `AsyncLocalStorage.run` calls them directly. Both
    // declare the write: a read is never merged with another across compiled code.
    function("getAsyncFrame", get_async_frame).as_leaf(ASYNC_FRAME_READ),
    function("setAsyncFrame", set_async_frame).as_leaf(ASYNC_FRAME_WRITE),
    function("setTickInitHook", set_tick_init_hook),
    function("callSoon", set_immediate),
    function("callLater", call_later),
    function("now", now).with_trace(trace_now),
    function("nanoseconds", nanoseconds).with_trace(trace_nanoseconds),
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
];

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
    MethodDef::getter("_destroyed", handle_destroyed),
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
    vm.set_state(&JS_EPOCH, Value::from_f64(EPOCH.elapsed_ns() as f64));
    host_type(vm)?;
    for (key, type_name) in [(&JS_TIMEOUT_TYPE, "Timeout"), (&JS_IMMEDIATE_TYPE, "Immediate")] {
        let ty = super::native_expando::new_type(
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

/// Whether `setTimeout(callback, delay?)` runs no guest code: the delay is a number (no
/// `valueOf`), there are no extra arguments, and no asyncio loop is running (arming one
/// calls its `call_later`).
fn probe_set_timeout(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    let delay = arg(args, 1);
    names.is_none()
        && args.len() <= 2
        && (delay.is_undefined() || delay.is_int() || delay.is_float())
        && running_loop(vm_of(rt)).is_none()
}

fn trace_set_timeout(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    probe_set_timeout(rt, this, args, names).then(|| set_timeout(rt, this, args))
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

/// `clearInterval(target)` for natives that scheduled `target` with `callLater` (`node:http`'s
/// connection checks), whatever the global `clearInterval` is now.
///
/// # Errors
/// As `clearInterval`.
pub(super) fn clear_timer_handle(rt: &mut Rt, target: Value) -> PyResult<()> {
    clear_timer(rt, Value::UNDEFINED, &[target]).map(drop)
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
        if let Some(handle) = active_by_id(host_ref(&hv), id) {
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
    schedule_tick(rt, callback, &args[1..])?;
    Ok(Value::UNDEFINED)
}

/// Queues `callback(...args)` as `process.nextTick` does, through the `async_hooks` init
/// hook when one is set. `callback` must be callable.
///
/// # Errors
/// Allocation failures; what the init hook throws.
pub(crate) fn schedule_tick(rt: &mut Rt, callback: Value, args: &[Value]) -> PyResult<()> {
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    let init = host_ref(&hv).slot(S_TICK_INIT);
    if init.is_none() {
        let rest = tuple::from_slice(&mut vm.rt, args)?;
        enqueue_tick(vm, callback, rest)
    } else {
        let observed = abi::rooted(&mut vm.rt, args.len() + 1, |rt, all| {
            all.set(0, callback);
            all.copy_from_slice(1, args);
            call_this(rt, init, Value::UNDEFINED, all)
        })?;
        enqueue_tick(vm, observed, Value::UNDEFINED)
    }
}

fn get_async_frame(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(async_frame(vm_of(rt)))
}

fn set_async_frame(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let hv = host_value(vm)?;
    host_ref(&hv).replace_slot(&vm.rt, hv, S_ASYNC_FRAME, arg(args, 0));
    Ok(Value::UNDEFINED)
}

fn set_tick_init_hook(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    set_hook(rt, args, S_TICK_INIT)
}

/// `now()`: monotonic milliseconds since the runtime started.
fn trace_now(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    names.is_none().then(|| now(rt, this, args))
}

fn now(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::from_f64(elapsed_ns(rt) / 1e6))
}

fn elapsed_ns(rt: &mut Rt) -> f64 {
    EPOCH.elapsed_ns() as f64 - vm_of(rt).state(&JS_EPOCH).as_f64()
}

fn trace_nanoseconds(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    names.is_none().then(|| nanoseconds(rt, this, args))
}

fn nanoseconds(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(super::number_value(elapsed_ns(rt)))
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
    let f = flags(this);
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
    let f = flags(this);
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

fn handle_has_ref(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(flags(this) & REFED != 0))
}

/// `refresh()`: restarts a timeout's delay from now (re-arming a fired, uncleared one).
fn handle_refresh(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let f = flags(this);
    if f & (IMMEDIATE | CLEARED) != 0 {
        return Ok(this);
    }
    let Some(hv) = handle_host(rt, this) else {
        return Ok(this);
    };
    let deadline = EPOCH.now() + delay_of(rt, this);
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

fn handle_is_active(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(flags(this) & ACTIVE != 0))
}

/// Node's `_destroyed`: the handle was cleared, or has run and will not run again.
fn handle_destroyed(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(flags(this) & ACTIVE == 0))
}

/// `valueOf()`, and `[Symbol.toPrimitive](hint)` whatever the hint: the id.
fn handle_value_of(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    // From now on the host keeps the timeout by its id, for `clearTimeout(id)`.
    let f = flags(this);
    if f & (BY_ID | IMMEDIATE) == 0 {
        set_flags(rt, this, f | BY_ID);
        if f & ACTIVE != 0
            && let Some(hv) = handle_host(rt, this)
        {
            host_ref(&hv).ids.borrow_mut().insert(int_field(this, H_ID), this);
            barrier(rt, hv);
        }
    }
    Ok(instance::field(rt, this, H_ID))
}

/// `timerInfo(value)`: `[kind, id]` of a `Timeout` or `Immediate` handle, `kind` being
/// `"timeout"`, `"interval"` or `"immediate"`; `undefined` for any other value. Bun's console
/// formatter prints handles as `Timeout (#1)`, `Timeout (#2, repeats)`, `Immediate (#3)`.
fn timer_info(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let kind = if is_js_instance(rt, value, &JS_TIMEOUT_TYPE) {
        if flags(value) & REPEAT != 0 { "interval" } else { "timeout" }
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
    let id = int_field(this, H_ID);
    let state = if flags(this) & ACTIVE != 0 { "active" } else { "inactive" };
    new_str(rt, &format!("<{class} #{id} {state}>"))
}

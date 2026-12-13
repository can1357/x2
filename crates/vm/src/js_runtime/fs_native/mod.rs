//! Filesystem requests over a native completion source, never a Python worker: libuv's thread
//! pool on every platform, completed on the host's own libuv loop (`pool`, ADR 0202).

pub(super) mod pool;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(super) mod handle;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
mod ops;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten"))]
pub(super) use ops::Descriptor;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) use ops::Stat;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
mod watch;

use abi::Value;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
use objects::dict::{self, Dict};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
use objects::{Gc, MethodDef, NativeFn, Rt};
use objects::PyResult;

use crate::VmThread;
use crate::registry::StateKey;

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
use super::add_natives;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
use super::vm_of;

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
static MODULE: StateKey = StateKey::new("js.library.fs");
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
static METHODS: &[MethodDef] = &[
    MethodDef::method("submit", NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: submit }),
    MethodDef::method("runSync", NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: run_sync }),
    MethodDef::method("readdirSync", NativeFn::Positional { min: 1, max: 1, f: readdir_sync }),
    MethodDef::method("fileFd", NativeFn::Positional { min: 1, max: 1, f: handle::fd }),
    MethodDef::method("startWatch", NativeFn::Positional { min: 4, max: 4, f: watch::start }),
    MethodDef::method("stopWatch", NativeFn::Positional { min: 1, max: 1, f: watch::stop }),
];

/// Returns the private filesystem submission module.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    handle::install(vm)?;
    abi::rooted(vm, 1, |vm, roots| {
        let value = dict::new(&mut vm.rt)?;
        roots.set(0, value);
        let storage = Gc::<Dict>::exact(value).expect("fresh dict");
        add_natives(&mut vm.rt, storage, METHODS)?;
        vm.set_state(&MODULE, value);
        Ok(value)
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
fn readdir_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = ops::path_arg(rt, args[0])?;
    let out = ops::Request::Readdir(path).execute().map_err(|e| ops::failure(rt, e))?;
    ops::materialize(rt, out)
}

/// `runSync(op, ...args)`: `submit`'s operation performed now, on the calling thread. Its
/// value, or the `OSError` (the errno's subclass) `submit`'s promise would reject with.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
fn run_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (request, lease) = ops::parse(rt, args)?;
    let result = request.execute();
    drop(lease);
    let out = result.map_err(|e| ops::failure(rt, e))?;
    ops::materialize(rt, out)
}

/// `runSync`'s operation for natives that build Node's error themselves: the value, or the
/// failed system call's error.
///
/// # Errors
/// Argument conversion (an unknown operation, a wrong type, a path with a NUL).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn perform(rt: &mut Rt, args: &[Value]) -> PyResult<std::io::Result<Value>> {
    let (request, lease) = ops::parse(rt, args)?;
    let result = request.execute();
    drop(lease);
    match result {
        Ok(out) => ops::materialize(rt, out).map(Ok),
        Err(error) => Ok(Err(error)),
    }
}

/// What [`stat_now`] inspects.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) enum StatOf {
    /// A path string (encoded as `posix` encodes paths) or Python bytes: `stat`, or `lstat`
    /// when `follow` is false.
    Path { path: Value, follow: bool },
    /// A descriptor: `fstat`.
    Fd(libc::c_int),
}

/// `stat`, `lstat` or `fstat`, performed now: the fields, or the system error.
///
/// # Errors
/// Path conversion: an embedded NUL (`ValueError`), unencodable text, a value that is not a
/// path.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn stat_now(rt: &mut Rt, of: StatOf) -> PyResult<std::io::Result<Stat>> {
    #[cfg(unix)]
    if let StatOf::Path { path, follow } = of
        && let Some(result) = ops::stat_ascii_now(path, follow)
    {
        return Ok(result);
    }
    let request = match of {
        StatOf::Path { path, follow } => ops::Request::Stat { target: ops::StatTarget::Path(ops::path_arg(rt, path)?), follow },
        StatOf::Fd(fd) => ops::Request::Stat { target: ops::StatTarget::Fd(fd), follow: true },
    };
    Ok(request.execute().map(|out| match out {
        ops::Output::Stat(st) => st,
        _ => unreachable!("a stat request yields its fields"),
    }))
}

/// Whether `access(path, F_OK)` succeeds, as Node's `fs.existsSync` asks; a path that cannot
/// be converted (an embedded NUL, unencodable text) does not exist.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn exists_now(rt: &mut Rt, path: Value) -> bool {
    #[cfg(unix)]
    if let Some(exists) = ops::exists_ascii_now(path) {
        return exists;
    }
    let Ok(path) = ops::path_arg(rt, path) else {
        rt.clear_exception();
        return false;
    };
    ops::Request::Access { path, mode: 0 }.execute().is_ok()
}

/// One read into `target` at `position` (-1: the current position) on the calling thread, as
/// `fs.readSync` makes it: the count.
///
/// # Errors
/// The system call's error.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn read_now(fd: libc::c_int, target: &mut [u8], position: i64) -> std::io::Result<usize> {
    ops::read_now(fd, target, position)
}

/// One write of `data` at `position` (-1: the current position) on the calling thread, as
/// `fs.writeSync` makes it: the count.
///
/// # Errors
/// The system call's error.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn write_now(fd: libc::c_int, data: &[u8], position: i64) -> std::io::Result<usize> {
    ops::write_now(fd, data, position)
}

/// A file name's bytes as text, decoded as `posix` decodes the names it returns.
///
/// # Errors
/// Allocation failures.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn path_text(rt: &mut Rt, name: &[u8]) -> PyResult<Value> {
    ops::decode_path(rt, name)
}

/// The `OSError` (the errno's subclass) `posix` raises for `error`, as a value.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn os_error(rt: &mut Rt, error: std::io::Error) -> Value {
    let _raised = ops::failure(rt, error);
    rt.take_exception()
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
fn submit(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (request, lease) = ops::parse(rt, args)?;
    enqueue(rt, Job::File(request, lease), None)
}

enum Job {
    File(ops::Request, Option<std::sync::Arc<ops::Descriptor>>),
    Blocking(Box<dyn BlockingWork>),
    Watch(watch::Start),
    #[cfg(target_os = "linux")]
    Stop(watch::Handle),
}

trait BlockingWork: Send {
    fn run(&mut self);
    fn finish(self: Box<Self>, rt: &mut Rt) -> PyResult<Value>;
}

enum BlockingState<W, T> {
    Queued(W),
    Finished(T),
}

struct BlockingJob<W, T> {
    state: Option<BlockingState<W, T>>,
    finish: fn(&mut Rt, T) -> PyResult<Value>,
}

impl<W: FnOnce() -> T + Send, T: Send> BlockingWork for BlockingJob<W, T> {
    fn run(&mut self) {
        let Some(BlockingState::Queued(work)) = self.state.take() else {
            unreachable!("libuv runs each submitted job once");
        };
        self.state = Some(BlockingState::Finished(work()));
    }

    fn finish(self: Box<Self>, rt: &mut Rt) -> PyResult<Value> {
        let Some(BlockingState::Finished(result)) = self.state else {
            unreachable!("libuv delivers the result after the job ran");
        };
        (self.finish)(rt, result)
    }
}

/// Runs native work off-thread and settles a promise with its result on the owner loop.
/// Only owned Rust data crosses the thread boundary; `finish` may create or throw JS values.
///
/// # Errors
/// On failure to allocate the promise or submit the job.
pub fn enqueue_blocking<T: Send + 'static>(
    rt: &mut Rt,
    work: impl FnOnce() -> T + Send + 'static,
    finish: fn(&mut Rt, T) -> PyResult<Value>,
) -> PyResult<Value> {
    enqueue(rt, Job::Blocking(Box::new(BlockingJob {
        state: Some(BlockingState::Queued(work)),
        finish,
    })), None)
}

fn enqueue(rt: &mut Rt, request: Job, subscription: Option<watch::Subscription>) -> PyResult<Value> {
    let promise = super::promise::new_promise(vm_of(rt))?;
    enqueue_settled(rt, request, subscription, Settle::Promise(promise))?;
    Ok(promise)
}

/// How a Node-style submission ([`submit_node`]) finishes: the syscall and paths its error
/// names, and what its result becomes. The values are traced while the request is pending.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) struct NodeFinish {
    /// The syscall `uvException` names.
    pub(in crate::js_runtime) syscall: &'static str,
    /// The path the error names, or `undefined`.
    pub(in crate::js_runtime) path: Value,
    /// The destination the error names, or `undefined`.
    pub(in crate::js_runtime) dest: Value,
    /// What the result becomes.
    pub(in crate::js_runtime) shape: crate::js_runtime::node::fs::Shape,
    /// The `FileHandle` whose reference the request holds (Node's `fsCall`), released as it
    /// settles; `undefined` for none.
    pub(in crate::js_runtime) handle: Value,
}

/// What a pending request settles.
enum Settle {
    /// A promise, fulfilled with the result or rejected with the `OSError`.
    Promise(Value),
    /// Node's form ([`submit_node`]): a promise, or a callback called from a later tick with
    /// `(error)` or `(null, result)`.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
    Node { target: Value, callback: bool, finish: NodeFinish },
}

impl Settle {
    /// The values the request keeps alive.
    fn values(&self) -> [Value; 6] {
        match self {
            Self::Promise(promise) => [*promise, Value::UNDEFINED, Value::UNDEFINED, Value::UNDEFINED, Value::UNDEFINED, Value::UNDEFINED],
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
            Self::Node { target, finish, .. } => {
                let [shape, more] = finish.shape.values();
                [*target, finish.path, finish.dest, finish.handle, shape, more]
            }
        }
    }
}

/// Submits the `internal:fs` operation in `args` (`args[0]` is its name) the way Node's
/// callback and promise functions run it: a failure becomes Node's error for
/// `finish.syscall` (`uvException`), a success the value `finish.shape` makes. With a
/// `callback` (a function), it is called from a later tick and the result is `undefined`;
/// otherwise the result is a promise.
///
/// # Errors
/// Argument conversion; failure to allocate the promise or submit the job.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn submit_node(rt: &mut Rt, args: &[Value], finish: NodeFinish, callback: Value) -> PyResult<Value> {
    abi::rooted(rt, 8, |rt, roots| {
        let [shape, more] = finish.shape.values();
        for (index, value) in [finish.path, finish.dest, finish.handle, shape, more, callback].into_iter().enumerate() {
            roots.set(index, value);
        }
        let (request, lease) = ops::parse(rt, args)?;
        let job = Job::File(request, lease);
        if !callback.is_undefined() {
            enqueue_settled(rt, job, None, Settle::Node { target: callback, callback: true, finish })?;
            return Ok(Value::UNDEFINED);
        }
        let promise = super::promise::new_promise(vm_of(rt))?;
        roots.set(6, promise);
        enqueue_settled(rt, job, None, Settle::Node { target: promise, callback: false, finish })?;
        Ok(promise)
    })
}

/// [`submit_node`]'s operation performed now, on the calling thread: the value `finish.shape`
/// makes of its result, or Node's error for `finish.syscall`, thrown.
///
/// # Errors
/// Argument conversion; Node's error for the failed call; what shaping the result throws.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
pub(in crate::js_runtime) fn perform_node(rt: &mut Rt, args: &[Value], finish: &NodeFinish) -> PyResult<Value> {
    let (request, lease) = ops::parse(rt, args)?;
    let result = request.execute();
    drop(lease);
    match result {
        Ok(output) => shape_output(rt, output, finish),
        Err(error) => crate::js_runtime::node::fs::settle_error(rt, error, finish),
    }
}

/// The value a finished Node-style request settles with: shapes that consume the raw output
/// (bytes to copy into a caller's view or to wrap as a `Buffer`, directory entries) take it
/// as it is; the others shape its materialized value ([`ops::materialize`]).
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
fn shape_output(rt: &mut Rt, output: ops::Output, finish: &NodeFinish) -> PyResult<Value> {
    use crate::js_runtime::node::fs::{self as node_fs, Shape};
    match (&finish.shape, output) {
        (Shape::Contents(encoding), ops::Output::Bytes(data) | ops::Output::Chunk(data)) => node_fs::contents(rt, data, *encoding),
        (Shape::ReadInto { buffer, offset }, ops::Output::Chunk(data)) => node_fs::read_into(rt, &data, *buffer, *offset),
        (Shape::ReadVector { buffers, views }, ops::Output::Chunk(data)) => node_fs::read_vector(rt, &data, *buffers, *views),
        (Shape::Entries { .. }, ops::Output::Entries(entries)) => node_fs::entries(rt, vec![(Vec::new(), entries)], finish),
        (Shape::Entries { .. }, ops::Output::Tree(tree)) => node_fs::entries(rt, tree, finish),
        (_, ops::Output::IsDirectory) => Err(node_fs::is_directory_error(rt, finish.path)),
        (_, output) => {
            let value = ops::materialize(rt, output)?;
            node_fs::shape_result(rt, value, finish)
        }
    }
}

fn enqueue_settled(rt: &mut Rt, request: Job, subscription: Option<watch::Subscription>, settle: Settle) -> PyResult<()> {
    let vm = vm_of(rt);
    let (event_loop, waker) = (super::host::io_loop(vm)?, super::host::waker(vm)?);
    let host = super::host::host_value(vm)?;
    let held = settle.values();
    abi::rooted(vm, held.len(), |vm, roots| {
        roots.copy_from_slice(0, &held);
        let queue = super::host::fs_completions(&host);
        if queue.borrow().is_none() {
            *queue.borrow_mut() = Some(CompletionSource::new(waker));
        }
        let id = {
            let mut queue = queue.borrow_mut();
            let source = queue.as_mut().expect("filesystem source");
            source.next = source.next.checked_add(1).expect("filesystem request ids");
            let id = source.next;
            source.pending.insert(id, settle);
            if let Some(subscription) = subscription {
                source.add_watch(id, subscription);
            }
            id
        };
        super::host::barrier(&vm.rt, host);
        if let Err(raised) = super::host::attach_running(vm) {
            queue.borrow_mut().as_mut().expect("filesystem source").discard(id);
            return Err(raised);
        }
        let sender = std::sync::Arc::clone(&queue.borrow().as_ref().expect("filesystem source").sender);
        let work = Work { id, request, sender };
        let dispatched = pool::dispatch(event_loop, work);
        if let Err(error) = dispatched {
            queue.borrow_mut().as_mut().expect("filesystem source").discard(id);
            return Err(ops::failure(&mut vm.rt, completion_error(error)));
        }
        Ok(())
    })
}

use std::convert::identity as completion_error;

use completion::{FinishedWork, Work, execute_work, post_work};
pub(super) use completion::{drain, has_pending, has_ready, has_requests, is_referenced};

mod completion {
    use std::collections::{HashMap, VecDeque};
    use std::io;
    use std::sync::{Arc, Condvar, Mutex};
    use std::sync::atomic::{AtomicBool, Ordering};

    use abi::Value;
    use objects::PyResult;

    use crate::VmThread;

    use super::ops::{self, Output};
    use super::{BlockingWork, Job, Settle, watch};
    use crate::js_runtime::event_loop::Waker;
    use crate::js_runtime::{host, promise};

    enum ResultValue {
        File(Output),
        Blocking(Box<dyn BlockingWork>),
        Watch(watch::Prepared),
    }

    enum Completed {
        Work(u64, io::Result<ResultValue>),
        Change(u64, watch::Change),
    }

    // Bound the transient native handoff separately from the JS iterator's maxQueue:
    // ignore predicates run on the owner and must see events before maxQueue is applied.
    const HANDOFF_LIMIT: usize = 4096;

    pub(super) struct Sender {
        ready: Mutex<VecDeque<Completed>>,
        /// Wakes the owner's libuv loop (ADR 0202).
        waker: Arc<Waker>,
        space: Condvar,
        abandoned: AtomicBool,
    }

    impl Sender {
        /// A native notification with no VM state: from the inotify watcher thread or
        /// directly from a libuv callback on the owner loop. No guest code runs here.
        pub(super) fn change(&self, id: u64, change: watch::Change) {
            let queue = self.ready.lock().expect("filesystem completion mutex");
            // Only an external producer can wait for the owner to drain the queue.
            // libuv callbacks arrive in one native batch on the draining thread itself.
            #[cfg(target_os = "linux")]
            let queue = self.space.wait_while(queue, |q| {
                q.len() >= HANDOFF_LIMIT && !self.abandoned.load(Ordering::Acquire)
            }).expect("filesystem completion mutex");
            let mut queue = queue;
            if self.abandoned.load(Ordering::Acquire) {
                return;
            }
            let wake = queue.is_empty();
            queue.push_back(Completed::Change(id, change));
            drop(queue);
            if wake {
                self.notify();
            }
        }

        fn notify(&self) {
            self.waker.wake();
        }
    }

    /// Owner-loop state holding promises separately from their Send-only requests.
    pub(in crate::js_runtime) struct CompletionSource {
        pub(super) sender: Arc<Sender>,
        pub(super) pending: HashMap<u64, Settle>,
        pub(super) watches: HashMap<u64, watch::Subscription>,
        referenced_watches: usize,
        pub(super) next: u64,
    }

    impl CompletionSource {
        /// A source whose results wake the owner's libuv loop through `waker`.
        pub(super) fn new(waker: Arc<Waker>) -> Self {
            Self {
                sender: Arc::new(Sender {
                    ready: Mutex::new(VecDeque::new()),
                    waker,
                    space: Condvar::new(),
                    abandoned: AtomicBool::new(false),
                }),
                pending: HashMap::new(),
                watches: HashMap::new(),
                referenced_watches: 0,
                next: 0,
            }
        }

        pub(super) fn has_work(&self) -> bool {
            !self.pending.is_empty() || !self.watches.is_empty()
        }

        pub(super) fn add_watch(&mut self, id: u64, subscription: watch::Subscription) {
            self.referenced_watches += usize::from(subscription.persistent);
            self.watches.insert(id, subscription);
        }

        pub(super) fn remove_watch(&mut self, id: u64) -> Option<watch::Subscription> {
            let watch = self.watches.remove(&id)?;
            self.referenced_watches -= usize::from(watch.persistent);
            Some(watch)
        }

        pub(super) fn discard(&mut self, id: u64) {
            self.pending.remove(&id);
            self.remove_watch(id);
        }

        /// Reports the owner-side GC edges; only Rust-owned requests leave this thread.
        pub(in crate::js_runtime) fn trace(&self, tracer: &mut gc::Tracer) {
            for subscription in self.watches.values() {
                tracer.value(subscription.callback);
                tracer.value(subscription.frame);
            }
            for settle in self.pending.values() {
                for value in settle.values() {
                    tracer.value(value);
                }
            }
        }
    }

    impl Drop for CompletionSource {
        fn drop(&mut self) {
            // A queued watch handle may join the very thread posting a change. Never
            // leave it for that thread to destroy as the sender's last transient owner.
            let ready = {
                let mut ready = self.sender.ready.lock().expect("filesystem completion mutex");
                self.sender.abandoned.store(true, Ordering::Release);
                std::mem::take(&mut *ready)
            };
            self.sender.space.notify_all();
            drop(ready);
        }
    }

    pub(super) struct Work {
        pub(super) id: u64,
        pub(super) request: Job,
        pub(super) sender: Arc<Sender>,
    }

    pub(super) struct FinishedWork {
        completion: Completed,
        sender: Arc<Sender>,
    }

    impl FinishedWork {
        pub(super) fn is_abandoned(&self) -> bool {
            self.sender.abandoned.load(Ordering::Acquire)
        }
    }

    pub(super) fn execute_work(work: Work) -> FinishedWork {
        let Work { id, request, sender } = work;
        let result = match request {
            Job::File(request, _lease) => request.execute().map(ResultValue::File),
            Job::Blocking(mut work) => {
                work.run();
                Ok(ResultValue::Blocking(work))
            }
            Job::Watch(start) => start.prepare(id, Arc::downgrade(&sender)).map(ResultValue::Watch),
            #[cfg(target_os = "linux")]
            Job::Stop(handle) => {
                drop(handle);
                Ok(ResultValue::File(Output::Unit))
            }
        };
        FinishedWork { completion: Completed::Work(id, result), sender }
    }

    /// Queues a finished request's result, on the owner thread, in the libuv turn of
    /// `run_io`, whose checkpoint drains it: no wake-up is needed.
    pub(super) fn post_work(work: FinishedWork) {
        let mut ready = work.sender.ready.lock().expect("filesystem completion mutex");
        if work.sender.abandoned.load(Ordering::Acquire) {
            // Work may own a watcher whose Drop joins its notification thread.
            drop(ready);
            return;
        }
        ready.push_back(work.completion);
    }

    /// Whether results wait for the next [`drain`]: the host must not block before it.
    pub(in crate::js_runtime) fn has_ready(host_value: &Value) -> bool {
        host::fs_completions(host_value).borrow().as_ref().is_some_and(|source| {
            !source.sender.ready.lock().expect("filesystem completion mutex").is_empty()
        })
    }

    /// Whether the host has requests on the pool, as opposed to watches only.
    pub(in crate::js_runtime) fn has_requests(host_value: &Value) -> bool {
        host::fs_completions(host_value).borrow().as_ref().is_some_and(|source| !source.pending.is_empty())
    }

    /// Whether the host must wait for filesystem results.
    pub(in crate::js_runtime) fn has_pending(host_value: &Value) -> bool {
        host::fs_completions(host_value).borrow().as_ref().is_some_and(CompletionSource::has_work)
    }

    /// Unreferenced watchers still receive events, but do not keep the program running.
    pub(in crate::js_runtime) fn is_referenced(host_value: &Value) -> bool {
        host::fs_completions(host_value).borrow().as_ref().is_some_and(|source| {
            !source.pending.is_empty() || source.referenced_watches != 0
        })
    }

    /// Drains completed operations before running the owner host's jobs.
    pub(in crate::js_runtime) fn drain(vm: &mut VmThread, host_value: Value) -> PyResult<()> {
        let queue = host::fs_completions(&host_value);
        if queue.borrow().is_none() {
            return Ok(());
        }
        // A continuous stream of file changes must not starve timers or promise jobs.
        // Leave each result in the shared queue until consumed: a callback can reenter
        // the host and need a different pending filesystem completion.
        let batch = queue.borrow().as_ref().expect("filesystem source")
            .sender.ready.lock().expect("filesystem completion mutex").len().min(HANDOFF_LIMIT);
        for _ in 0..batch {
            let next = {
                let source = queue.borrow();
                let sender = &source.as_ref().expect("filesystem source").sender;
                let mut ready = sender.ready.lock().expect("filesystem completion mutex");
                if ready.len() == HANDOFF_LIMIT {
                    sender.space.notify_all();
                }
                ready.pop_front()
            };
            let Some(next) = next else { break };
            let (id, result) = match next {
                Completed::Work(id, result) => (id, result),
                Completed::Change(id, event) => {
                    let handler = queue.borrow().as_ref().expect("filesystem source").watches.get(&id)
                        .map(|w| (w.callback, w.frame));
                    if let Some((callback, frame)) = handler {
                        abi::rooted(vm, 3, |vm, roots| {
                            roots.set(0, callback);
                            roots.set(1, frame);
                            let argument = event.materialize(&mut vm.rt)?;
                            roots.set(2, argument);
                            host::run_io_callback(vm, host_value, frame, callback, argument)
                        })?;
                    }
                    continue;
                }
            };
            let settle = queue.borrow_mut().as_mut().expect("filesystem source").pending.remove(&id)
                .expect("completion for a live filesystem request");
            let held = settle.values();
            abi::rooted(vm, held.len(), |vm, roots| {
                roots.copy_from_slice(0, &held);
                #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
                if let Settle::Node { target, callback, finish } = settle {
                    let result = match result {
                        Ok(ResultValue::File(output)) => super::shape_output(&mut vm.rt, output, &finish),
                        Err(error) => crate::js_runtime::node::fs::settle_error(&mut vm.rt, error, &finish),
                        Ok(_) => unreachable!("Node-style requests are file jobs"),
                    };
                    let result = match result {
                        Ok(value) => Ok(value),
                        Err(_) => Err(crate::js_runtime::node::caught(&mut vm.rt)?),
                    };
                    if finish.handle.is_undefined() {
                        return settle_node(vm, target, callback, result);
                    }
                    // Node's `fsCall` releases its reference in `finally`, before the caller
                    // sees the outcome.
                    return abi::rooted(vm, 1, |vm, kept| {
                        kept.set(0, result.unwrap_or_else(|error| error));
                        crate::js_runtime::node::fs::release_handle(&mut vm.rt, finish.handle)?;
                        settle_node(vm, target, callback, result)
                    });
                }
                let Settle::Promise(promise) = settle else {
                    unreachable!("Node-style requests settle above");
                };
                let result = match result {
                    Ok(ResultValue::File(output)) => ops::materialize(&mut vm.rt, output),
                    Ok(ResultValue::Blocking(work)) => work.finish(&mut vm.rt),
                    Ok(ResultValue::Watch(prepared)) => {
                        let event_loop = host::io_loop(vm)?;
                        let mut borrow = queue.borrow_mut();
                        let source = borrow.as_mut().expect("filesystem source");
                        match prepared.attach(event_loop) {
                            Ok(handle) => {
                                source.watches.get_mut(&id).expect("watch creation pending").handle = Some(handle);
                                Ok(Value::int(id as i64).expect("watch id fits a JS integer"))
                            }
                            Err(error) => {
                                source.remove_watch(id);
                                drop(borrow);
                                Err(ops::failure(&mut vm.rt, error))
                            }
                        }
                    }
                    Err(error) => {
                        queue.borrow_mut().as_mut().expect("filesystem source").remove_watch(id);
                        Err(ops::failure(&mut vm.rt, error))
                    }
                };
                match result {
                    Ok(result) => promise::fulfill(vm, promise, result),
                    Err(_) => {
                        let reason = vm.rt.take_exception();
                        promise::reject(vm, promise, reason)
                    }
                }
            })?;
        }
        // Results beyond the batch wait for another turn, which a loop that sleeps on its
        // descriptor (asyncio's) only takes when woken.
        let source = queue.borrow();
        let source = source.as_ref().expect("filesystem source");
        if !source.sender.ready.lock().expect("filesystem completion mutex").is_empty() {
            source.sender.notify();
        }
        Ok(())
    }

    /// Settles a Node-style request with its value (`Ok`) or the error it throws (`Err`):
    /// fulfills or rejects its promise, or calls its callback from a later tick with
    /// `(error)`, `(null)` for `undefined`, or `(null, result)`.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
    fn settle_node(vm: &mut VmThread, target: Value, callback: bool, result: Result<Value, Value>) -> PyResult<()> {
        abi::rooted(vm, 1, |vm, roots| {
            match result {
                Ok(value) if callback && value.is_undefined() => {
                    crate::js_runtime::node::next_tick(&mut vm.rt, target, &[Value::NONE])
                }
                Ok(value) if callback => {
                    roots.set(0, value);
                    crate::js_runtime::node::next_tick(&mut vm.rt, target, &[Value::NONE, roots[0]])
                }
                Ok(value) => promise::fulfill(vm, target, value),
                Err(error) if callback => {
                    roots.set(0, error);
                    crate::js_runtime::node::next_tick(&mut vm.rt, target, &[roots[0]])
                }
                Err(error) => promise::reject(vm, target, error),
            }
        })
    }
}

pub(in crate::js_runtime) use completion::CompletionSource;
pub(in crate::js_runtime) use pool::has_in_flight;

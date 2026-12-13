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
    MethodDef::method("readdirSync", NativeFn::Positional { min: 1, max: 1, f: readdir_sync }),
    MethodDef::method("realpathSync", NativeFn::Positional { min: 1, max: 1, f: realpath_sync }),
    MethodDef::method("statSync", NativeFn::Positional { min: 2, max: 2, f: stat_sync }),
    MethodDef::method("fileFd", NativeFn::Positional { min: 1, max: 1, f: handle::fd }),
    MethodDef::method("closeFileSync", NativeFn::Positional { min: 1, max: 1, f: handle::close_sync }),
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

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
fn realpath_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = ops::path_arg(rt, args[0])?;
    let out = ops::Request::Realpath(path).execute().map_err(|e| ops::failure(rt, e))?;
    ops::materialize(rt, out)
}

/// Synchronous `stat`/`lstat`/`fstat`; the target is a path, or a descriptor when an integer.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "emscripten", windows))]
fn stat_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = ops::stat_target(rt, args[0])?;
    let follow = ops::bool_arg(rt, args[1], "follow")?;
    let out = ops::Request::Stat { target, follow }.execute().map_err(|e| ops::failure(rt, e))?;
    ops::materialize(rt, out)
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
    let vm = vm_of(rt);
    let (event_loop, waker) = (super::host::io_loop(vm)?, super::host::waker(vm)?);
    let host = super::host::host_value(vm)?;
    let promise = super::promise::new_promise(vm)?;
    abi::rooted(vm, 1, |vm, roots| {
        roots.set(0, promise);
        let queue = super::host::fs_completions(&host);
        if queue.borrow().is_none() {
            *queue.borrow_mut() = Some(CompletionSource::new(waker));
        }
        let id = {
            let mut queue = queue.borrow_mut();
            let source = queue.as_mut().expect("filesystem source");
            source.next = source.next.checked_add(1).expect("filesystem request ids");
            let id = source.next;
            source.pending.insert(id, promise);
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
        Ok(promise)
    })
}

use std::convert::identity as completion_error;

use completion::{FinishedWork, Work, execute_work, post_work};
pub(super) use completion::{drain, has_pending, is_referenced};

mod completion {
    use std::collections::{HashMap, VecDeque};
    use std::io;
    use std::sync::{Arc, Condvar, Mutex};
    use std::sync::atomic::{AtomicBool, Ordering};

    use abi::Value;
    use objects::PyResult;

    use crate::VmThread;

    use super::ops::{self, Output};
    use super::{BlockingWork, Job, watch};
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
        pub(super) pending: HashMap<u64, Value>,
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
            for &promise in self.pending.values() {
                tracer.value(promise);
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

    pub(super) fn post_work(work: FinishedWork) {
        {
            let mut ready = work.sender.ready.lock().expect("filesystem completion mutex");
            if work.sender.abandoned.load(Ordering::Acquire) {
                // Work may own a watcher whose Drop joins its notification thread.
                drop(ready);
                return;
            }
            ready.push_back(work.completion);
        }
        work.sender.notify();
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
            abi::rooted(vm, 1, |vm, roots| {
                let promise = queue.borrow_mut().as_mut().expect("filesystem source").pending.remove(&id)
                    .expect("completion for a live filesystem request");
                roots.set(0, promise);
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
        let source = queue.borrow();
        let source = source.as_ref().expect("filesystem source");
        if !source.sender.ready.lock().expect("filesystem completion mutex").is_empty() {
            source.sender.notify();
        }
        Ok(())
    }
}

pub(in crate::js_runtime) use completion::CompletionSource;
pub(in crate::js_runtime) use pool::has_in_flight;

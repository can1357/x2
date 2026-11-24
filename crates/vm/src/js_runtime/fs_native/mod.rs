//! Filesystem requests over a native completion source, never a Python worker.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) mod handle;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod ops;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) use ops::Descriptor;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod watch;
#[cfg(windows)]
mod windows;

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt};

use crate::VmThread;
use crate::registry::StateKey;

use super::add_natives;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use super::vm_of;

static MODULE: StateKey = StateKey::new("js.library.fs");
static METHODS: &[MethodDef] = &[
    MethodDef::method("submit", NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: submit }),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    MethodDef::method("realpathSync", NativeFn::Positional { min: 1, max: 1, f: realpath_sync }),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    MethodDef::method("ownFile", NativeFn::Positional { min: 1, max: 1, f: handle::own }),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    MethodDef::method("fileFd", NativeFn::Positional { min: 1, max: 1, f: handle::fd }),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    MethodDef::method("releaseFile", NativeFn::Positional { min: 1, max: 1, f: handle::release }),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    MethodDef::method("startWatch", NativeFn::Positional { min: 4, max: 4, f: watch::start }),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    MethodDef::method("stopWatch", NativeFn::Positional { min: 1, max: 1, f: watch::stop }),
];

/// Returns the private filesystem submission module.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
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

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn realpath_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = ops::path_arg(rt, args[0])?;
    let out = ops::Request::Realpath(path).execute().map_err(|e| ops::failure(rt, e))?;
    ops::materialize(rt, out)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn submit(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let request = ops::parse(rt, args)?;
    enqueue(rt, Job::File(request), None)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
enum Job {
    File(ops::Request),
    Watch(watch::Start),
    Stop(watch::Handle),
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn enqueue(rt: &mut Rt, request: Job, subscription: Option<watch::Subscription>) -> PyResult<Value> {
    #[cfg(target_os = "linux")]
    linux::initialize().map_err(|error| ops::failure(rt, error))?;
    let vm = vm_of(rt);
    let host = super::host::host_value(vm)?;
    let promise = super::promise::new_promise(vm)?;
    abi::rooted(vm, 1, |vm, roots| {
        roots.set(0, promise);
        let queue = super::host::fs_completions(&host);
        if queue.borrow().is_none() {
            let source = CompletionSource::new()
                .map_err(|error| ops::failure(&mut vm.rt, completion_error(error)))?;
            *queue.borrow_mut() = Some(source);
        }
        let id = {
            let mut queue = queue.borrow_mut();
            let source = queue.as_mut().expect("filesystem source");
            if !source.has_work() {
                source.sender.consume_wake(&source.reader);
            }
            source.next = source.next.checked_add(1).expect("filesystem request ids");
            let id = source.next;
            source.pending.insert(id, promise);
            if let Some(subscription) = subscription {
                source.add_watch(id, subscription);
            }
            id
        };
        super::host::barrier(&vm.rt, host);
        if let Some(loop_) = super::host::running_loop(vm)
            && let Err(raised) = attach(vm, host, loop_)
        {
            queue.borrow_mut().as_mut().expect("filesystem source").discard(id);
            return Err(raised);
        }
        let sender = std::sync::Arc::clone(&queue.borrow().as_ref().expect("filesystem source").sender);
        let work = Work { id, request, sender };
        #[cfg(target_os = "macos")]
        completion::dispatch(work);
        #[cfg(target_os = "linux")]
        let dispatched = linux::dispatch(work);
        #[cfg(windows)]
        let dispatched = windows::dispatch(work);
        #[cfg(any(target_os = "linux", windows))]
        if let Err(error) = dispatched {
            queue.borrow_mut().as_mut().expect("filesystem source").discard(id);
            return Err(ops::failure(&mut vm.rt, completion_error(error)));
        }
        Ok(promise)
    })
}

#[cfg(windows)]
use ops::dispatch_error as completion_error;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::convert::identity as completion_error;

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn submit(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Err(rt.raise(objects::Exc::NotImplementedError, "No native asynchronous filesystem backend on this platform"))
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use completion::Work;
#[cfg(target_os = "linux")]
use completion::{FinishedWork, execute_work, post_work};
#[cfg(windows)]
use completion::{execute_work, post_work};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) use completion::{attach, drain, has_pending, is_referenced, notify, wait_handle};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) use completion::attached_fd;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod completion {
    use std::cell::Cell;
    use std::collections::{HashMap, VecDeque};
    #[cfg(target_os = "macos")]
    use std::ffi::c_void;
    use std::io::{self, Read};
    #[cfg(unix)]
    use std::os::fd::AsRawFd;
    #[cfg(unix)]
    use std::os::unix::net::UnixStream as SignalStream;
    #[cfg(windows)]
    use std::net::TcpStream as SignalStream;
    #[cfg(windows)]
    use std::os::windows::io::AsRawSocket;
    use std::sync::{Arc, Condvar, Mutex};
    use std::sync::atomic::{AtomicBool, Ordering};

    use abi::Value;
    use objects::{MethodDef, NativeFn, PyResult, Rt, attribute, call, descr};

    use crate::VmThread;

    use super::ops::{self, Output};
    use super::{Job, watch};
    use crate::js_runtime::{host, name, promise, vm_of};
    #[cfg(target_os = "linux")]
    use crate::js_runtime::int_value;

    enum ResultValue {
        File(Output),
        Watch(watch::Handle),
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
        writer: SignalStream,
        space: Condvar,
        abandoned: AtomicBool,
    }

    impl Sender {
        /// Called by the OS watcher thread, with no VM state or JavaScript references.
        pub(super) fn change(&self, id: u64, change: watch::Change) {
            let queue = self.ready.lock().expect("filesystem completion mutex");
            let mut queue = self.space.wait_while(queue, |q| {
                q.len() >= HANDOFF_LIMIT && !self.abandoned.load(Ordering::Acquire)
            }).expect("filesystem completion mutex");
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
            loop {
                if !signal(&self.writer).is_err_and(|error| error.kind() == io::ErrorKind::Interrupted) {
                    // A full socket is readable; a closed socket has no consumer.
                    return;
                }
            }
        }

        pub(super) fn consume_wake(&self, reader: &SignalStream) {
            let mut reader = reader;
            let mut buffer = [0; 256];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    }

    /// Owner-loop state holding promises separately from their Send-only requests.
    pub(in crate::js_runtime) struct CompletionSource {
        pub(super) sender: Arc<Sender>,
        pub(super) reader: SignalStream,
        pub(super) pending: HashMap<u64, Value>,
        pub(super) watches: HashMap<u64, watch::Subscription>,
        referenced_watches: usize,
        pub(super) next: u64,
        attached: Cell<Value>,
    }

    impl CompletionSource {
        pub(super) fn new() -> io::Result<Self> {
            #[cfg(unix)]
            let (reader, writer) = SignalStream::pair()?;
            #[cfg(windows)]
            let (reader, writer) = super::windows::signal_pair()?;
            reader.set_nonblocking(true)?;
            writer.set_nonblocking(true)?;
            Ok(Self {
                sender: Arc::new(Sender {
                    ready: Mutex::new(VecDeque::new()),
                    writer,
                    space: Condvar::new(),
                    abandoned: AtomicBool::new(false),
                }),
                reader,
                pending: HashMap::new(),
                watches: HashMap::new(),
                referenced_watches: 0,
                next: 0,
                attached: Cell::new(Value::NONE),
            })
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
            tracer.value(self.attached.get());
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

    #[cfg(target_os = "linux")]
    impl FinishedWork {
        pub(super) fn is_abandoned(&self) -> bool {
            self.sender.abandoned.load(Ordering::Acquire)
        }
    }

    pub(super) fn execute_work(work: Work) -> FinishedWork {
        let Work { id, request, sender } = work;
        let result = match request {
            Job::File(request) => request.execute().map(ResultValue::File),
            Job::Watch(start) => start.open(id, Arc::downgrade(&sender)).map(ResultValue::Watch),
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

    #[cfg(target_os = "macos")]
    #[link(name = "System")]
    unsafe extern "C" {
        fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
        fn dispatch_async_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
    }

    #[cfg(target_os = "macos")]
    pub(super) fn dispatch(work: Work) {
        let context = Box::into_raw(Box::new(work)).cast();
        // SAFETY: the standard default-priority queue exists. The callback owns a boxed
        // Send-only Work and never enters the interpreter.
        unsafe { dispatch_async_f(dispatch_get_global_queue(0, 0), context, execute) };
    }

    #[cfg(target_os = "macos")]
    extern "C" fn execute(context: *mut c_void) {
        // SAFETY: dispatch transfers this Box exactly once to this callback.
        let work = *unsafe { Box::from_raw(context.cast::<Work>()) };
        post_work(execute_work(work));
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

    #[cfg(unix)]
    type WaitHandle = std::os::fd::RawFd;
    #[cfg(windows)]
    type WaitHandle = std::os::windows::io::RawSocket;

    #[cfg(unix)]
    fn raw_handle(stream: &SignalStream) -> WaitHandle {
        stream.as_raw_fd()
    }

    #[cfg(windows)]
    fn raw_handle(stream: &SignalStream) -> WaitHandle {
        stream.as_raw_socket()
    }

    #[cfg(unix)]
    fn signal(stream: &SignalStream) -> io::Result<()> {
        // SAFETY: the socket and its one-byte payload are live.
        let sent = unsafe {
            libc::send(stream.as_raw_fd(), b"\x01".as_ptr().cast(), 1, libc::MSG_NOSIGNAL)
        };
        if sent < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    #[cfg(windows)]
    fn signal(mut stream: &SignalStream) -> io::Result<()> {
        use std::io::Write as _;
        stream.write(b"\x01").map(|_| ())
    }

    /// Descriptor or socket the native host waits on while filesystem work is in flight.
    pub(in crate::js_runtime) fn wait_handle(host_value: &Value) -> Option<WaitHandle> {
        host::fs_completions(host_value).borrow().as_ref().and_then(|source| {
            source.has_work().then(|| raw_handle(&source.reader))
        })
    }

    /// Host-owned descriptor registered in `loop_` (not itself an asyncio keepalive).
    #[cfg(unix)]
    pub(in crate::js_runtime) fn attached_fd(host_value: &Value, loop_: Value) -> Option<WaitHandle> {
        host::fs_completions(host_value).borrow().as_ref().and_then(|source| {
            (source.attached.get() == loop_).then(|| raw_handle(&source.reader))
        })
    }

    /// Wakes a host selecting on its completion descriptor for a foreign VM settlement.
    pub(in crate::js_runtime) fn notify(host_value: &Value) {
        if let Some(source) = host::fs_completions(host_value).borrow().as_ref() {
            source.sender.notify();
        }
    }

    static READY: MethodDef = MethodDef::method("_fs_ready", NativeFn::NoArgs(ready));

    fn ready(rt: &mut Rt, _: Value) -> PyResult<Value> {
        host::checkpoint(vm_of(rt))?;
        Ok(Value::NONE)
    }

    fn call_loop(rt: &mut Rt, loop_: Value, method: &'static str, args: &[Value]) -> PyResult<Value> {
        let key = name(rt, method)?;
        let function = attribute::getattr(rt, loop_, key)?;
        call::call(rt, function, args, Value::NONE)
    }

    /// Registers the completion descriptor with the Python loop while requests are pending.
    pub(in crate::js_runtime) fn attach(vm: &mut VmThread, host_value: Value, loop_: Value) -> PyResult<()> {
        let queue = host::fs_completions(&host_value);
        let (fd, previous) = {
            let borrow = queue.borrow();
            let Some(source) = borrow.as_ref().filter(|source| source.has_work()) else { return Ok(()) };
            (raw_handle(&source.reader), source.attached.get())
        };
        if loop_ == previous {
            return Ok(());
        }
        let fd = objects::int::from_i64(&mut vm.rt, fd as i64)?;
        if !previous.is_none() {
            remove_readers(&mut vm.rt, previous, fd)?;
            queue.borrow().as_ref().expect("filesystem source").attached.set(Value::NONE);
        }
        let callback = descr::new_native_function(&mut vm.rt, &READY, Value::NONE)?;
        call_loop(&mut vm.rt, loop_, "add_reader", &[fd, callback])?;
        #[cfg(target_os = "linux")]
        if let Some(backend) = super::linux::backend_fd()
            && call_loop(&mut vm.rt, loop_, "add_reader", &[int_value(i64::from(backend)), callback]).is_err()
        {
            return abi::rooted(vm, 1, |vm, roots| {
                let exception = vm.rt.take_exception();
                roots.set(0, exception);
                call_loop(&mut vm.rt, loop_, "remove_reader", &[fd])?;
                Err(vm.rt.raise_value(exception))
            });
        }
        queue.borrow().as_ref().expect("filesystem source").attached.set(loop_);
        host::barrier(&vm.rt, host_value);
        Ok(())
    }

    /// Drains completed operations before running the owner host's jobs.
    pub(in crate::js_runtime) fn drain(vm: &mut VmThread, host_value: Value) -> PyResult<()> {
        #[cfg(target_os = "linux")]
        super::linux::reap();
        let queue = host::fs_completions(&host_value);
        {
            let borrow = queue.borrow();
            let Some(source) = borrow.as_ref() else { return Ok(()) };
            source.sender.consume_wake(&source.reader);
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
                    Ok(ResultValue::Watch(handle)) => {
                        let mut borrow = queue.borrow_mut();
                        let watch = borrow.as_mut().expect("filesystem source").watches.get_mut(&id)
                            .expect("watch creation pending");
                        watch.handle = Some(handle);
                        Ok(Value::int(id as i64).expect("watch id fits a JS integer"))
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
        let detach = {
            let borrow = queue.borrow();
            let source = borrow.as_ref().expect("filesystem source");
            if !source.sender.ready.lock().expect("filesystem completion mutex").is_empty() {
                source.sender.notify();
            }
            if !source.has_work() {
                let previous = source.attached.replace(Value::NONE);
                (!previous.is_none()).then(|| (previous, raw_handle(&source.reader)))
            } else {
                None
            }
        };
        if let Some((loop_, fd)) = detach {
            let fd = objects::int::from_i64(&mut vm.rt, fd as i64)?;
            remove_readers(&mut vm.rt, loop_, fd)?;
        }
        Ok(())
    }

    // Both registrations belong to the same owner loop.
    fn remove_readers(rt: &mut Rt, loop_: Value, fd: Value) -> PyResult<()> {
        call_loop(rt, loop_, "remove_reader", &[fd])?;
        #[cfg(target_os = "linux")]
        if let Some(backend) = super::linux::backend_fd() {
            call_loop(rt, loop_, "remove_reader", &[int_value(i64::from(backend))])?;
        }
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(in crate::js_runtime) use completion::CompletionSource;
#[cfg(windows)]
pub(super) use windows::wait;
#[cfg(target_os = "linux")]
pub(in crate::js_runtime) use linux::{backend_fd, has_in_flight};

//! `internal:spawn`'s running children and their pipes (ADR 0202).
//!
//! A child is a `uv_process_t` spawned with `uv_spawn`; its stdio pipes and IPC channel are
//! `uv_pipe_t` handles the parent owns. libuv owns readiness: reads arrive through
//! `uv_read_start`, writes go out through `uv_try_write` when the pipe has room and a queued
//! `uv_write` otherwise, and exits through `uv_exit_cb`. The callbacks never run JS: each only
//! notes a [`Report`] in a shared [`Sink`], and [`dispatch`] runs the JS callback of every
//! report after the host's loop turn through `host::run_io_callback`, so no cell is borrowed
//! while JS runs.
//!
//! A handle's record stays owned by the store until libuv's close callback has run
//! (`closed`); [`Processes::sweep`] then drops it, so a JS callback that a queued write still
//! holds stays reachable through the garbage collector. A closed handle is never reused: its
//! id is dropped with the record.
//!
//! Every handle counts for liveness through libuv's own reference count: a referenced child or
//! pipe keeps the program running, `uv_unref` (`unref`) lets it end, as Node's do.
//!
//! The same code serves macOS, Linux and Windows: `uv_spawn` maps the stdio slots
//! (`UV_INHERIT_FD`/`UV_CREATE_PIPE`, `UV_READABLE_PIPE`/`UV_WRITABLE_PIPE`) and libuv builds
//! the platform command line, so only the cgroup move below is Linux-only.

use core::alloc::Layout;
use core::cell::RefCell;
use core::ffi::{c_char, c_int, c_void};
use core::ptr::{self, NonNull};
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::io;
use std::rc::Rc;

use abi::Value;
use libuv_sys2 as uv;
use objects::list;
use objects::string::Str;
use objects::{Gc, PyResult, Rt};

use super::super::event_loop::{Loop, free_record, uv_error};
use super::super::{buffers, host, int_value, is_callable, rust_text, type_error, vm_of};
use crate::VmThread;

/// One stdio slot of a child: a descriptor it inherits, a closed slot, or a pipe libuv
/// creates (the IPC channel is a pipe too, in libuv's message mode).
#[derive(Clone, Copy)]
pub(super) enum Slot {
    /// `UV_INHERIT_FD`: the child's descriptor is `fd`.
    Fd(c_int),
    /// `UV_IGNORE`: the child gets no descriptor.
    Ignore,
    /// `UV_CREATE_PIPE`: a pipe whose parent end is a `uv_pipe_t`.
    Pipe,
    /// As [`Slot::Pipe`] but in libuv's IPC message mode.
    Ipc,
}

/// Everything a child needs, prepared before it starts.
pub(super) struct Plan {
    pub(super) path: CString,
    pub(super) argv: Vec<CString>,
    pub(super) envp: Vec<CString>,
    pub(super) cwd: Option<CString>,
    pub(super) slots: Vec<Slot>,
    pub(super) detached: bool,
    pub(super) uid: Option<u32>,
    pub(super) gid: Option<u32>,
    /// A cgroup directory descriptor (Linux) the child is moved into, or -1.
    pub(super) cgroup: c_int,
}

/// The parent's end of a child's pipe. The `uv_pipe_t` is first, so a callback can recover the
/// record from the handle libuv gives it.
#[repr(C)]
struct Pipe {
    handle: uv::uv_pipe_t,
    id: u64,
    /// The JS callback of an active read, with its async frame (`undefined` when none).
    read_cb: Value,
    read_frame: Value,
    read_active: bool,
    /// Whether the handle is referenced (keeps the loop alive).
    refed: bool,
    /// Writes in flight, freed by their completion callbacks.
    writes: Vec<NonNull<Write>>,
    /// Set by the close callback: libuv is done with the handle.
    closed: bool,
    /// Where callbacks report (shared with the owning [`Processes`]).
    sink: Rc<Sink>,
}

/// A queued `uv_write`; the request is first (its callback receives its address).
#[repr(C)]
struct Write {
    req: uv::uv_write_t,
    /// The bytes written, owned until the callback.
    bytes: Vec<u8>,
    callback: Value,
    frame: Value,
}

/// A running (or exited) child. The `uv_process_t` is first.
#[repr(C)]
struct Process {
    handle: uv::uv_process_t,
    id: u64,
    /// The JS callback of `watchExit`, with its async frame.
    callback: Value,
    frame: Value,
    /// Set once the exit callback ran with no `watchExit` yet.
    exited: Option<(Option<i32>, c_int)>,
    /// Whether the handle is referenced (keeps the loop alive).
    refed: bool,
    /// Set by the close callback: libuv is done with the handle.
    closed: bool,
    /// Where the exit callback reports (shared with the owning [`Processes`]).
    sink: Rc<Sink>,
}

/// What one read ended with.
enum Outcome {
    /// Bytes read.
    Data(Vec<u8>),
    /// End of file.
    End,
    /// A read failure, as libuv's negated errno.
    Error(i32),
}

/// What one libuv callback noted for the next [`dispatch`].
enum Report {
    Read { callback: Value, frame: Value, outcome: Outcome },
    Write { callback: Value, frame: Value, written: i64 },
    Exit { process: u64, callback: Value, frame: Value, code: Option<i32>, signal: i32 },
}

/// Reports noted during a loop turn, for the next [`dispatch`] (owner thread only).
#[derive(Default)]
struct Sink(RefCell<VecDeque<Report>>);

impl Sink {
    fn push(&self, report: Report) {
        self.0.borrow_mut().push_back(report);
    }

    fn pop(&self) -> Option<Report> {
        self.0.borrow_mut().pop_front()
    }
}

/// This host's children and their pipes (ADR 0202), made on first use.
pub(in crate::js_runtime) struct Processes {
    loop_: Loop,
    next: u64,
    pipes: HashMap<u64, Box<Pipe>>,
    processes: HashMap<u64, Box<Process>>,
    sink: Rc<Sink>,
}

impl Processes {
    fn new(loop_: Loop) -> Self {
        Self { loop_, next: 1, pipes: HashMap::new(), processes: HashMap::new(), sink: Rc::default() }
    }

    /// Reports every JS callback the store holds (pipes, writes, processes and the reports
    /// waiting for dispatch).
    pub(in crate::js_runtime) fn trace(&self, tracer: &mut gc::Tracer) {
        for pipe in self.pipes.values() {
            tracer.value(pipe.read_cb);
            tracer.value(pipe.read_frame);
            for write in &pipe.writes {
                // SAFETY: the write records are live until their callbacks free them.
                let write = unsafe { write.as_ref() };
                tracer.value(write.callback);
                tracer.value(write.frame);
            }
        }
        for process in self.processes.values() {
            tracer.value(process.callback);
            tracer.value(process.frame);
        }
        for report in self.sink.0.borrow().iter() {
            let (callback, frame) = match report {
                Report::Read { callback, frame, .. }
                | Report::Write { callback, frame, .. }
                | Report::Exit { callback, frame, .. } => (*callback, *frame),
            };
            tracer.value(callback);
            tracer.value(frame);
        }
    }

    /// Drops the records whose close callbacks have run.
    fn sweep(&mut self) {
        self.pipes.retain(|_, pipe| !pipe.closed);
        self.processes.retain(|_, process| !process.closed);
    }

    fn token(&mut self) -> u64 {
        let token = self.next;
        self.next += 1;
        token
    }

    fn popped(&self) -> Option<Report> {
        self.sink.pop()
    }

    /// Starts `plan`'s child: its pid, the process handle's id, and the pipe handle id of
    /// each slot (0 when the slot is not a pipe).
    fn spawn_process(&mut self, plan: &Plan) -> io::Result<(i32, u64, Vec<i64>)> {
        let mut argv = pointers(&plan.argv);
        let mut envp = pointers(&plan.envp);
        let cwd = plan.cwd.as_ref().map_or(ptr::null(), |cwd| cwd.as_ptr());
        let mut containers: Vec<uv::uv_stdio_container_t> = Vec::with_capacity(plan.slots.len());
        let mut created: Vec<Box<Pipe>> = Vec::new();
        let mut created_slots: Vec<usize> = Vec::new();
        for (index, slot) in plan.slots.iter().enumerate() {
            let container = match slot {
                Slot::Fd(fd) => uv::uv_stdio_container_t {
                    flags: uv::uv_stdio_flags_UV_INHERIT_FD,
                    data: uv::uv_stdio_container_s__bindgen_ty_1 { fd: *fd },
                },
                Slot::Ignore => uv::uv_stdio_container_t {
                    flags: uv::uv_stdio_flags_UV_IGNORE,
                    data: uv::uv_stdio_container_s__bindgen_ty_1 { fd: -1 },
                },
                Slot::Pipe | Slot::Ipc => {
                    let ipc = matches!(slot, Slot::Ipc);
                    // SAFETY: an all-zero handle is the state `uv_pipe_init` starts from.
                    let mut record = Box::new(Pipe {
                        handle: unsafe { core::mem::zeroed() },
                        id: 0,
                        read_cb: Value::UNDEFINED,
                        read_frame: Value::UNDEFINED,
                        read_active: false,
                        refed: true,
                        writes: Vec::new(),
                        closed: false,
                        sink: Rc::clone(&self.sink),
                    });
                    // SAFETY: a fresh boxed record on the owner's loop; it never moves.
                    let status = unsafe { uv::uv_pipe_init(self.loop_.as_ptr(), &raw mut record.handle, ipc as c_int) };
                    if status < 0 {
                        for prior in created {
                            discard_pipe(prior);
                        }
                        return Err(uv_error(status));
                    }
                    // SAFETY: the record is live and heap-owned.
                    let stream = unsafe { (&raw mut record.handle).cast::<uv::uv_stream_t>() };
                    created.push(record);
                    created_slots.push(index);
                    uv::uv_stdio_container_t {
                        flags: pipe_flags(index, ipc),
                        data: uv::uv_stdio_container_s__bindgen_ty_1 { stream },
                    }
                }
            };
            containers.push(container);
        }
        // SAFETY: an all-zero handle is the state `uv_spawn` starts from.
        let mut process = Box::new(Process {
            handle: unsafe { core::mem::zeroed() },
            id: 0,
            callback: Value::UNDEFINED,
            frame: Value::UNDEFINED,
            exited: None,
            refed: true,
            closed: false,
            sink: Rc::clone(&self.sink),
        });
        let mut flags = uv::uv_process_flags_UV_PROCESS_WINDOWS_HIDE;
        if plan.detached {
            flags |= uv::uv_process_flags_UV_PROCESS_DETACHED;
        }
        if plan.uid.is_some() {
            flags |= uv::uv_process_flags_UV_PROCESS_SETUID;
        }
        if plan.gid.is_some() {
            flags |= uv::uv_process_flags_UV_PROCESS_SETGID;
        }
        let options = uv::uv_process_options_t {
            exit_cb: Some(on_exit),
            file: plan.path.as_ptr(),
            args: argv.as_mut_ptr(),
            env: envp.as_mut_ptr(),
            cwd,
            flags,
            stdio_count: containers.len() as c_int,
            stdio: containers.as_mut_ptr(),
            uid: plan.uid.unwrap_or(0) as uv::uv_uid_t,
            gid: plan.gid.unwrap_or(0) as uv::uv_gid_t,
        };
        // SAFETY: a fresh process record of the owner's loop; `options` and every pointer it
        // holds are live for the call.
        let status = unsafe { uv::uv_spawn(self.loop_.as_ptr(), &raw mut process.handle, &raw const options) };
        if status < 0 {
            for pipe in created {
                discard_pipe(pipe);
            }
            // SAFETY: a live, exclusively owned record libuv refused; freed by its close.
            let raw = Box::into_raw(process);
            unsafe { uv::uv_close(raw.cast::<uv::uv_handle_t>(), Some(free_record::<Process>)) };
            return Err(uv_error(status));
        }
        // SAFETY: libuv accepted the record.
        let pid = unsafe { uv::uv_process_get_pid(&raw const process.handle) } as i32;
        let process_id = self.token();
        process.id = process_id;
        self.processes.insert(process_id, process);
        let mut handles = vec![0i64; plan.slots.len()];
        for (mut record, index) in created.into_iter().zip(created_slots) {
            let id = self.token();
            record.id = id;
            // An extra descriptor the caller never reads does not keep the program alive.
            if index >= 3 {
                record.refed = false;
                // SAFETY: a live pipe handle of the owner thread.
                unsafe { uv::uv_unref((&raw mut record.handle).cast()) };
            }
            self.pipes.insert(id, record);
            handles[index] = id as i64;
        }
        if plan.cgroup >= 0
            && let Err(error) = move_to_cgroup(pid, plan.cgroup)
        {
            // The move failed after the child started: end it and close everything, so no
            // handle is left keeping the loop alive for a child the caller never received.
            // SAFETY: live handles of the owner thread.
            unsafe { uv::uv_kill(pid, libc::SIGKILL) };
            if let Some(process) = self.processes.remove(&process_id) {
                let raw = Box::into_raw(process);
                // SAFETY: as above, closed once.
                unsafe { uv::uv_close(raw.cast::<uv::uv_handle_t>(), Some(free_record::<Process>)) };
            }
            for &id in handles.iter().filter(|&&id| id > 0) {
                if let Some(pipe) = self.pipes.remove(&(id as u64)) {
                    discard_pipe(pipe);
                }
            }
            return Err(error);
        }
        Ok((pid, process_id, handles))
    }
}

impl Drop for Processes {
    /// Closes every handle; the close callbacks free the records at the loop's next turn.
    fn drop(&mut self) {
        for (_, pipe) in self.pipes.drain() {
            discard_pipe(pipe);
        }
        for (_, process) in self.processes.drain() {
            let handle = &process.handle as *const uv::uv_process_t as *mut uv::uv_handle_t;
            // SAFETY: a live handle of the owner thread.
            if unsafe { uv::uv_is_closing(handle) } != 0 {
                // Its close is already pending; the record is leaked rather than freed under
                // libuv.
                std::mem::forget(process);
                continue;
            }
            let raw = Box::into_raw(process);
            // SAFETY: as above, closed once.
            unsafe { uv::uv_close(raw.cast::<uv::uv_handle_t>(), Some(free_record::<Process>)) };
        }
    }
}

/// The stdio flags of a created pipe: libuv's direction is from the child's side.
pub(super) fn pipe_flags(index: usize, ipc: bool) -> uv::uv_stdio_flags {
    let mut flags = uv::uv_stdio_flags_UV_CREATE_PIPE;
    if ipc || index >= 3 {
        flags |= uv::uv_stdio_flags_UV_READABLE_PIPE | uv::uv_stdio_flags_UV_WRITABLE_PIPE;
    } else if index == 0 {
        flags |= uv::uv_stdio_flags_UV_READABLE_PIPE;
    } else {
        flags |= uv::uv_stdio_flags_UV_WRITABLE_PIPE;
    }
    flags
}

/// A null-terminated argument vector for libuv.
pub(super) fn pointers(strings: &[CString]) -> Vec<*mut c_char> {
    strings.iter().map(|s| s.as_ptr().cast_mut()).chain(core::iter::once(ptr::null_mut())).collect()
}

/// Moves `pid` into the cgroup of descriptor `dir` (Linux; the child writes `0` to
/// `cgroup.procs` there in Bun, the parent does the equivalent move here). The errno is
/// flagged so `spawn` can report a `clone3` cgroup failure (`-(errno | CGROUP_FAILURE)`).
fn move_to_cgroup(pid: i32, dir: c_int) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let path = format!("/proc/self/fd/{dir}/cgroup.procs");
        if let Err(error) = std::fs::write(path, pid.to_string()) {
            let code = error.raw_os_error().unwrap_or(libc::EIO);
            return Err(io::Error::from_raw_os_error(code | super::CGROUP_FAILURE));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, dir);
        Ok(())
    }
}

/// Stops reading `pipe` and closes it; the record's close callback marks it for sweeping.
fn close_pipe(pipe: &Pipe) {
    let handle = &pipe.handle as *const uv::uv_pipe_t as *mut uv::uv_handle_t;
    // SAFETY: a live handle of the owner thread.
    if unsafe { uv::uv_is_closing(handle) } != 0 {
        return;
    }
    // SAFETY: as above, closed once.
    unsafe { uv::uv_close(handle, Some(on_pipe_closed)) };
}

/// Closes a record whose owner is dropping it (the close callback frees it).
fn discard_pipe(record: Box<Pipe>) {
    let handle = &record.handle as *const uv::uv_pipe_t as *mut uv::uv_handle_t;
    // SAFETY: a live handle of the owner thread.
    if unsafe { uv::uv_is_closing(handle) } != 0 {
        // Its close is already pending (`on_pipe_closed`); the record is leaked rather than
        // freed under libuv.
        std::mem::forget(record);
        return;
    }
    // SAFETY: the box is exclusively ours; `free_record` frees it at the loop's next turn.
    let raw = Box::into_raw(record);
    unsafe { uv::uv_close(raw.cast::<uv::uv_handle_t>(), Some(free_record::<Pipe>)) };
}

/// libuv's close callback for a pipe: marks the record for sweeping (libuv is done with it).
unsafe extern "C" fn on_pipe_closed(handle: *mut uv::uv_handle_t) {
    // SAFETY: the handle is the first field of a live `Pipe`.
    unsafe { (*handle.cast::<Pipe>()).closed = true };
}

/// Frees a read buffer `alloc` handed libuv.
///
/// # Safety
/// `base` came from [`alloc`] with the same `len`.
pub(super) unsafe fn free_buffer(base: *mut u8, len: usize) {
    if base.is_null() {
        return;
    }
    // SAFETY: the layout matches the allocation in `alloc`.
    unsafe { std::alloc::dealloc(base, Layout::from_size_align(len, 1).expect("read buffer layout")) };
}

/// libuv's allocator for a read: a fresh buffer the read callback frees.
pub(super) unsafe extern "C" fn alloc(_handle: *mut uv::uv_handle_t, suggested: usize, buf: *mut uv::uv_buf_t) {
    let size = suggested.clamp(1, 1 << 20);
    let layout = Layout::from_size_align(size, 1).expect("read buffer layout");
    // SAFETY: a non-zero layout.
    let base = unsafe { std::alloc::alloc(layout) };
    // SAFETY: a live output record.
    unsafe {
        *buf = if base.is_null() {
            uv::uv_buf_init(ptr::null_mut(), 0)
        } else {
            uv::uv_buf_init(base.cast::<c_char>(), size as core::ffi::c_uint)
        };
    }
}

/// libuv's read callback, inside the loop turn: notes the data, the end of file or the error.
unsafe extern "C" fn on_read(stream: *mut uv::uv_stream_t, nread: isize, buf: *const uv::uv_buf_t) {
    // SAFETY: the stream is the first field of a live `Pipe`.
    let pipe = unsafe { &*stream.cast::<Pipe>() };
    // SAFETY: a live record libuv filled in `alloc`.
    let (base, len) = unsafe { ((*buf).base.cast::<u8>(), (*buf).len) };
    let outcome = if nread > 0 {
        // SAFETY: libuv read `nread` bytes into the buffer.
        Outcome::Data(unsafe { core::slice::from_raw_parts(base, nread as usize) }.to_vec())
    } else if nread == 0 {
        Outcome::Data(Vec::new())
    } else if nread == uv::uv_errno_t_UV_EOF as isize {
        Outcome::End
    } else {
        Outcome::Error(nread as i32)
    };
    // SAFETY: as above.
    unsafe { free_buffer(base, len) };
    if nread == 0 {
        // Nothing read (EAGAIN-like): not a report.
        return;
    }
    pipe.sink.push(Report::Read { callback: pipe.read_cb, frame: pipe.read_frame, outcome });
}

/// libuv's write callback, inside the loop turn: notes the count and frees the request.
unsafe extern "C" fn on_write(req: *mut uv::uv_write_t, status: c_int) {
    // SAFETY: libuv returns the request exactly once; its `data` is the boxed `Write`.
    let write_ptr = unsafe { (*req).data.cast::<Write>() };
    // SAFETY: as above.
    let write = unsafe { Box::from_raw(write_ptr) };
    // SAFETY: the request's `handle` is the first field of the owning `Pipe`, still open.
    let pipe = unsafe { (*req).handle.cast::<Pipe>() };
    let written = if status == 0 { write.bytes.len() as i64 } else { i64::from(status) };
    // SAFETY: an exclusive borrow of the owner thread's record.
    unsafe { (*pipe).writes.retain(|w| w.as_ptr() != write_ptr) };
    // SAFETY: as above.
    unsafe { (*pipe).sink.push(Report::Write { callback: write.callback, frame: write.frame, written }) };
}

/// libuv's exit callback, inside the loop turn: notes the status for the next dispatch.
unsafe extern "C" fn on_exit(handle: *mut uv::uv_process_t, exit_status: i64, term_signal: c_int) {
    // SAFETY: the handle is the first field of a live `Process`.
    let process = unsafe { &mut *handle.cast::<Process>() };
    let code = (term_signal == 0).then_some(exit_status as i32);
    if process.callback.is_undefined() {
        process.exited = Some((code, term_signal));
        return;
    }
    process.sink.push(Report::Exit {
        process: process.id,
        callback: process.callback,
        frame: process.frame,
        code,
        signal: term_signal,
    });
}

/// Makes this host's process store (the cell `host::spawn` returns) exist, returning the host
/// value the cell belongs to.
fn ensure_store(vm: &mut VmThread) -> PyResult<Value> {
    let loop_ = host::io_loop(vm)?;
    let hv = host::host_value(vm)?;
    let cell = host::spawn(&hv);
    if cell.borrow().is_none() {
        *cell.borrow_mut() = Some(Processes::new(loop_));
    }
    Ok(hv)
}

/// This host's processes, created on first use.
fn with_processes<R>(vm: &mut VmThread, body: impl FnOnce(&mut Processes) -> io::Result<R>) -> PyResult<io::Result<R>> {
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    let outcome = body(cell.borrow_mut().as_mut().expect("processes"));
    host::barrier(&vm.rt, hv);
    Ok(outcome)
}

fn callback_arg(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if is_callable(rt, value) { Ok(value) } else { Err(type_error(rt, "internal:spawn: callback must be a function")) }
}

fn id_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<u64> {
    u64::try_from(super::int_arg(rt, value, what)?).map_err(|_| type_error(rt, format_args!("internal:spawn: bad {what}")))
}

/// `spawn(path, argv, envp, cwd, stdio, detached, uid, gid, cgroup)`: `[pid, processId,
/// handle0, handle1, …]`, or `-errno`. `stdio[i]` is a descriptor number (>= 0), -1 for a
/// closed slot, or `"pipe"`/`"ipc"` for a pipe; `handleI` is the pipe's id (0 when slot `i` is
/// not a pipe).
pub(super) fn spawn(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let path = super::string_arg(&mut vm.rt, super::arg(args, 0), "path")?;
    let argv = super::strings_arg(&mut vm.rt, super::arg(args, 1), "argv")?;
    let envp = super::strings_arg(&mut vm.rt, super::arg(args, 2), "envp")?;
    let cwd = match super::arg(args, 3) {
        value if value.is_none() || value.is_undefined() => None,
        value => Some(super::string_arg(&mut vm.rt, value, "cwd")?),
    };
    let slots = slots_arg(&mut vm.rt, super::arg(args, 4))?;
    let detached = super::arg(args, 5) == Value::TRUE;
    let uid = maybe_id(&mut vm.rt, super::arg(args, 6), "uid")?;
    let gid = maybe_id(&mut vm.rt, super::arg(args, 7), "gid")?;
    let cgroup = super::int_arg(&mut vm.rt, super::arg(args, 8), "cgroup")?;
    let plan = Plan { path, argv, envp, cwd, slots, detached, uid, gid, cgroup };
    let outcome = with_processes(vm, |store| store.spawn_process(&plan))?;
    match outcome {
        Ok((pid, process_id, handles)) => {
            let mut items = Vec::with_capacity(2 + handles.len());
            items.push(int_value(i64::from(pid)));
            items.push(int_value(process_id as i64));
            items.extend(handles.into_iter().map(int_value));
            host::attach_running(vm)?;
            list::from_slice(&mut vm.rt, &items)
        }
        // A failed spawn is `-errno` (with `CGROUP_FAILURE` set for a cgroup move), as before.
        Err(error) => Ok(int_value(-i64::from(error.raw_os_error().unwrap_or(libc::EIO)))),
    }
}

/// `watchExit(processId, callback)`: attaches the exit callback (`callback(info)` runs once
/// with `[code | null, signal, errno, …rusage]`), reporting at once one already seen.
pub(super) fn watch_exit(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "processId")?;
    let callback = callback_arg(&mut vm.rt, super::arg(args, 1))?;
    let frame = host::async_frame(vm);
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    {
        let mut borrow = cell.borrow_mut();
        let process = borrow.as_mut().expect("processes").processes.get_mut(&id);
        let Some(process) = process else {
            return Err(type_error(&mut vm.rt, "internal:spawn: unknown process"));
        };
        process.callback = callback;
        process.frame = frame;
        if let Some((code, signal)) = process.exited.take() {
            process.sink.push(Report::Exit { process: id, callback, frame, code, signal });
        }
    }
    host::attach_running(vm)?;
    Ok(int_value(id as i64))
}

/// `processRef(processId, referenced)`: whether the child keeps the program running.
pub(super) fn process_ref(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "processId")?;
    let refed = super::arg(args, 1) == Value::TRUE;
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    let mut borrow = cell.borrow_mut();
    if let Some(process) = borrow.as_mut().expect("processes").processes.get_mut(&id)
        && process.refed != refed
    {
        process.refed = refed;
        let handle = &process.handle as *const uv::uv_process_t as *mut uv::uv_handle_t;
        // SAFETY: a live, not-closing handle.
        if unsafe { uv::uv_is_closing(handle) } == 0 {
            // SAFETY: as above.
            unsafe {
                if refed {
                    uv::uv_ref(handle);
                } else {
                    uv::uv_unref(handle);
                }
            }
        }
    }
    Ok(Value::UNDEFINED)
}

/// `pipeRead(handle, callback)`: reads what the pipe has, reporting `callback(chunk | null |
/// -errno)` for every read (a `Uint8Array`, `null` at end of file, or a negated errno).
pub(super) fn pipe_read(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "handle")?;
    let callback = callback_arg(&mut vm.rt, super::arg(args, 1))?;
    let frame = host::async_frame(vm);
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    {
        let mut borrow = cell.borrow_mut();
        let pipe = borrow.as_mut().expect("processes").pipes.get_mut(&id);
        let Some(pipe) = pipe else { return Err(type_error(&mut vm.rt, "internal:spawn: unknown handle")) };
        pipe.read_cb = callback;
        pipe.read_frame = frame;
        if !pipe.read_active {
            // SAFETY: a live pipe handle and allocator callbacks.
            let status = unsafe { uv::uv_read_start((&raw mut pipe.handle).cast(), Some(alloc), Some(on_read)) };
            if status < 0 {
                return Err(super::os_error(&mut vm.rt, uv_error(status), "uv_read_start"));
            }
            pipe.read_active = true;
        }
    }
    host::attach_running(vm)?;
    Ok(Value::UNDEFINED)
}

/// `pipeReadStop(handle)`: stops reading (the handle stays open).
pub(super) fn pipe_read_stop(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "handle")?;
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    let mut borrow = cell.borrow_mut();
    if let Some(pipe) = borrow.as_mut().expect("processes").pipes.get_mut(&id)
        && pipe.read_active
    {
        // SAFETY: a live pipe handle.
        unsafe { uv::uv_read_stop((&raw mut pipe.handle).cast()) };
        pipe.read_active = false;
    }
    Ok(Value::UNDEFINED)
}

/// `pipeWrite(handle, bytes, offset)`: writes what the pipe takes now — the bytes written, or
/// `-EAGAIN` (while it is full) or another `-errno`.
pub(super) fn pipe_write(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "handle")?;
    let offset = usize::try_from(super::int_arg(&mut vm.rt, super::arg(args, 2), "offset")?).unwrap_or(0);
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    let pipe = cell.borrow_mut().as_mut().expect("processes").pipes.get_mut(&id).map(|pipe| &raw mut pipe.handle as *mut uv::uv_stream_t);
    let Some(stream) = pipe else { return Err(type_error(&mut vm.rt, "internal:spawn: unknown handle")) };
    let written = buffers::with_source(&mut vm.rt, super::arg(args, 1), |_, bytes| {
        let rest = bytes.get(offset..).unwrap_or(&[]);
        if rest.is_empty() {
            return Ok(0);
        }
        // SAFETY: a live pipe handle of the owner thread and a live byte span.
        let buf = unsafe { uv::uv_buf_init(rest.as_ptr().cast_mut().cast::<c_char>(), rest.len() as core::ffi::c_uint) };
        // SAFETY: as above.
        Ok(i64::from(unsafe { uv::uv_try_write(stream, &raw const buf, 1) }))
    })?;
    Ok(int_value(written))
}

/// `pipeWriteAsync(handle, bytes, offset, callback)`: queues the rest of `bytes` on the pipe;
/// `callback(written | -errno)` runs when the write completes.
pub(super) fn pipe_write_async(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "handle")?;
    let offset = usize::try_from(super::int_arg(&mut vm.rt, super::arg(args, 2), "offset")?).unwrap_or(0);
    let callback = callback_arg(&mut vm.rt, super::arg(args, 3))?;
    let frame = host::async_frame(vm);
    let bytes = super::bytes_arg(&mut vm.rt, super::arg(args, 1))?;
    let rest = bytes.get(offset..).unwrap_or(&[]).to_vec();
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    if rest.is_empty() {
        return Ok(Value::UNDEFINED);
    }
    // SAFETY: an all-zero request is the state `uv_write` starts from.
    let write = Box::into_raw(Box::new(Write {
        req: unsafe { core::mem::zeroed() },
        bytes: rest,
        callback,
        frame,
    }));
    let mut borrow = cell.borrow_mut();
    let pipe = borrow.as_mut().expect("processes").pipes.get_mut(&id);
    let Some(pipe) = pipe else {
        // SAFETY: the box is exclusively ours; libuv never saw it.
        unsafe { drop(Box::from_raw(write)) };
        return Err(type_error(&mut vm.rt, "internal:spawn: unknown handle"));
    };
    // SAFETY: a live, exclusively owned write record; libuv returns it to `on_write`.
    unsafe {
        (*write).req.data = write.cast::<c_void>();
        let buf = uv::uv_buf_init((*write).bytes.as_mut_ptr().cast::<c_char>(), (*write).bytes.len() as core::ffi::c_uint);
        let status = uv::uv_write(&raw mut (*write).req, (&raw mut pipe.handle).cast(), &raw const buf, 1, Some(on_write));
        if status < 0 {
            let write = Box::from_raw(write);
            let written = i64::from(status);
            pipe.sink.push(Report::Write { callback: write.callback, frame: write.frame, written });
        } else {
            pipe.writes.push(NonNull::new_unchecked(write));
        }
    }
    drop(borrow);
    host::attach_running(vm)?;
    Ok(Value::UNDEFINED)
}

/// `pipeRef(handle, referenced)`: whether the pipe keeps the program running.
pub(super) fn pipe_ref(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "handle")?;
    let refed = super::arg(args, 1) == Value::TRUE;
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    let mut borrow = cell.borrow_mut();
    if let Some(pipe) = borrow.as_mut().expect("processes").pipes.get_mut(&id)
        && pipe.refed != refed
    {
        let handle = &pipe.handle as *const uv::uv_pipe_t as *mut uv::uv_handle_t;
        // SAFETY: a live, not-closing handle.
        if unsafe { uv::uv_is_closing(handle) } == 0 {
            pipe.refed = refed;
            // SAFETY: as above.
            unsafe {
                if refed {
                    uv::uv_ref(handle);
                } else {
                    uv::uv_unref(handle);
                }
            }
        }
    }
    Ok(Value::UNDEFINED)
}

/// `pipeClose(handle)`: stops reading and closes the pipe (its record is swept once libuv is
/// done with it).
pub(super) fn pipe_close(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "handle")?;
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    let mut borrow = cell.borrow_mut();
    if let Some(pipe) = borrow.as_mut().expect("processes").pipes.get_mut(&id) {
        if pipe.read_active {
            // SAFETY: a live pipe handle.
            unsafe { uv::uv_read_stop((&raw mut pipe.handle).cast()) };
            pipe.read_active = false;
        }
        close_pipe(pipe);
    }
    Ok(Value::UNDEFINED)
}

/// `pipeFd(handle)`: the pipe's descriptor (a real file descriptor on Unix), or -1.
pub(super) fn pipe_fd(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let id = id_arg(&mut vm.rt, super::arg(args, 0), "handle")?;
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    let mut borrow = cell.borrow_mut();
    let pipe = borrow.as_mut().expect("processes").pipes.get(&id);
    let Some(pipe) = pipe else { return Ok(int_value(-1)) };
    let mut fd: uv::uv_os_fd_t = -1;
    // SAFETY: a live handle and out-record.
    let status = unsafe { uv::uv_fileno((&pipe.handle as *const uv::uv_pipe_t).cast(), &raw mut fd) };
    Ok(if status < 0 { int_value(-1) } else { int_value(fd as i64) })
}

/// `pipeOpen(fd, ipc)`: wraps an inherited descriptor (a child's `NODE_CHANNEL_FD`) in a
/// `uv_pipe_t` of this thread's loop and returns its handle id.
pub(super) fn pipe_open(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let fd = super::int_arg(&mut vm.rt, super::arg(args, 0), "fd")?;
    let ipc = super::arg(args, 1) == Value::TRUE;
    let hv = ensure_store(vm)?;
    let cell = host::spawn(&hv);
    let mut borrow = cell.borrow_mut();
    let store = borrow.as_mut().expect("processes");
    // SAFETY: an all-zero handle is the state `uv_pipe_init` starts from.
    let mut record = Box::new(Pipe {
        handle: unsafe { core::mem::zeroed() },
        id: 0,
        read_cb: Value::UNDEFINED,
        read_frame: Value::UNDEFINED,
        read_active: false,
        refed: true,
        writes: Vec::new(),
        closed: false,
        sink: Rc::clone(&store.sink),
    });
    // SAFETY: a fresh boxed record on the owner's loop; it never moves.
    let status = unsafe { uv::uv_pipe_init(store.loop_.as_ptr(), &raw mut record.handle, ipc as c_int) };
    if status < 0 {
        return Err(super::os_error(&mut vm.rt, uv_error(status), "uv_pipe_init"));
    }
    // SAFETY: a live record and a caller-owned descriptor.
    let status = unsafe { uv::uv_pipe_open(&raw mut record.handle, fd) };
    if status < 0 {
        // SAFETY: the record is exclusively ours; freed at the loop's next turn.
        let raw = Box::into_raw(record);
        unsafe { uv::uv_close(raw.cast::<uv::uv_handle_t>(), Some(free_record::<Pipe>)) };
        return Err(super::os_error(&mut vm.rt, uv_error(status), "uv_pipe_open"));
    }
    let id = store.token();
    record.id = id;
    store.pipes.insert(id, record);
    drop(borrow);
    host::attach_running(vm)?;
    Ok(int_value(id as i64))
}

/// `kill(pid, signal)`: 0 or `-errno` (`uv_kill`, portable).
pub(super) fn kill(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pid = super::int_arg(rt, super::arg(args, 0), "pid")?;
    let signal = super::int_arg(rt, super::arg(args, 1), "signal")?;
    // SAFETY: a plain process signal.
    let status = unsafe { uv::uv_kill(pid, signal) };
    Ok(int_value(if status < 0 { i64::from(status) } else { 0 }))
}

/// Parses the stdio plan array.
pub(super) fn slots_arg(rt: &mut Rt, value: Value) -> PyResult<Vec<Slot>> {
    let items = super::list_arg(rt, value, "stdio")?;
    let mut slots = Vec::with_capacity(objects::list::len(items));
    for index in 0..objects::list::len(items) {
        let item = objects::list::item_at(items, index).unwrap_or(Value::UNDEFINED);
        slots.push(slot_arg(rt, item)?);
    }
    Ok(slots)
}

fn slot_arg(rt: &mut Rt, value: Value) -> PyResult<Slot> {
    if value.is_int() {
        let fd = super::int_arg(rt, value, "stdio")?;
        return Ok(if fd >= 0 { Slot::Fd(fd as c_int) } else { Slot::Ignore });
    }
    let Some(text) = Gc::<Str>::downcast(value) else {
        return Err(type_error(rt, "internal:spawn: a stdio entry must be a descriptor number or a kind"));
    };
    match rust_text(text).as_str() {
        "pipe" => Ok(Slot::Pipe),
        "ipc" => Ok(Slot::Ipc),
        other => Err(type_error(rt, format_args!("internal:spawn: unknown stdio kind {other:?}"))),
    }
}

/// A `uid`/`gid` argument: `null`/`undefined` when absent.
pub(super) fn maybe_id(rt: &mut Rt, value: Value, what: &str) -> PyResult<Option<u32>> {
    if value.is_none() || value.is_undefined() {
        Ok(None)
    } else {
        Ok(Some(super::int_arg(rt, value, what)? as u32))
    }
}

/// `maxBuffer`'s value: a non-negative integer, else none.
pub(super) fn max_buffer_arg(_: &mut Rt, value: Value) -> PyResult<Option<usize>> {
    Ok(match value {
        value if value.is_int() => usize::try_from(value.as_int()).ok(),
        value if value.is_float() && value.as_f64() >= 0.0 => Some(value.as_f64() as usize),
        _ => None,
    })
}

/// Runs the JS callbacks of the reports noted during the last loop turn.
///
/// # Errors
/// Uncatchable exceptions of the callbacks.
pub(in crate::js_runtime) fn dispatch(vm: &mut VmThread, hv: Value) -> PyResult<()> {
    let cell = host::spawn(&hv);
    loop {
        let report = {
            let borrow = cell.borrow();
            borrow.as_ref().and_then(Processes::popped)
        };
        let Some(report) = report else { break };
        match report {
            Report::Read { callback, frame, outcome } => {
                abi::rooted(vm, 3, |vm, roots| {
                    roots.set(0, callback);
                    roots.set(2, frame);
                    let argument = match outcome {
                        Outcome::Data(bytes) => buffers::uint8_from_vec(&mut vm.rt, bytes)?,
                        Outcome::End => Value::NONE,
                        Outcome::Error(code) => int_value(i64::from(code)),
                    };
                    roots.set(1, argument);
                    host::run_io_callback(vm, hv, frame, callback, argument)
                })?;
            }
            Report::Write { callback, frame, written } => {
                let argument = int_value(written);
                abi::rooted(vm, 3, |vm, roots| {
                    roots.set(0, callback);
                    roots.set(1, argument);
                    roots.set(2, frame);
                    host::run_io_callback(vm, hv, frame, callback, argument)
                })?;
            }
            Report::Exit { process, callback, frame, code, signal } => {
                let result = abi::rooted(vm, 3, |vm, roots| {
                    roots.set(0, callback);
                    roots.set(2, frame);
                    let status = super::super::reactor::ExitStatus { code, signal, errno: 0, rusage: [0; 16] };
                    let argument = super::super::reactor::exit_value(&mut vm.rt, &status)?;
                    roots.set(1, argument);
                    host::run_io_callback(vm, hv, frame, callback, argument)
                });
                close_process(cell, process);
                result?;
            }
        }
    }
    if let Some(store) = cell.borrow_mut().as_mut() {
        store.sweep();
    }
    Ok(())
}

/// Closes the exit watch's process handle (its record is swept once libuv is done with it).
fn close_process(cell: &RefCell<Option<Processes>>, id: u64) {
    let mut borrow = cell.borrow_mut();
    if let Some(process) = borrow.as_mut().expect("processes").processes.get(&id) {
        let handle = &process.handle as *const uv::uv_process_t as *mut uv::uv_handle_t;
        // SAFETY: a live handle of the owner thread.
        if unsafe { uv::uv_is_closing(handle) } == 0 {
            // SAFETY: as above, closed once.
            unsafe { uv::uv_close(handle, Some(on_process_closed)) };
        }
    }
}

/// libuv's close callback for a process: marks the record for sweeping.
unsafe extern "C" fn on_process_closed(handle: *mut uv::uv_handle_t) {
    // SAFETY: the handle is the first field of a live `Process`.
    unsafe { (*handle.cast::<Process>()).closed = true };
}

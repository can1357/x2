//! `internal:spawn`'s `runSync` (Bun's `spawnSync`): a child started with `uv_spawn` on a
//! private libuv loop and waited for by running that loop to completion, so no timer, I/O
//! callback or impl of the program runs while it waits (ADR 0202).
//!
//! The private loop never runs JS: read and exit callbacks only fill the run's state, and the
//! loop returns once the child exited and its pipes reached end of file — or, after a timeout
//! or `maxBuffer` overflow, once the child is gone (its pipes are then closed, as a killed
//! child's grandchildren may hold them). This is the portable replacement for the private
//! kqueue/epoll poller the Unix-only version used.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;
use std::io;

use abi::Value;
use libuv_sys2 as uv;
use objects::list;
use objects::{PyResult, Rt};

use super::super::event_loop::{new_record, uv_error};
use super::super::{buffers, int_value, vm_of};
use super::process::{Plan, Slot};

/// The state a synchronous run's callbacks fill.
struct SyncState {
    /// The child's pid (0 before it started).
    pid: i32,
    /// Set once the child exited.
    status: Option<super::ExitStatus>,
    timed_out: bool,
    /// 1 when stdout, 2 when stderr went past `maxBuffer`.
    over: u8,
    /// Collected stdout, then stderr.
    collected: [Vec<u8>; 2],
    max_buffer: Option<usize>,
    kill_signal: c_int,
    /// The timeout handle (null when none).
    timer: *mut SyncTimer,
    /// The stdout and stderr read ends (null once closed).
    reads: [*mut SyncPipe; 2],
    /// The child was killed for a timeout, `maxBuffer` or a failure: stop waiting for EOF.
    bounded: bool,
}

/// A created pipe of a synchronous run; the handle is first, and `slot` is its stdio index
/// (`usize::MAX` when it is not a read end).
#[repr(C)]
struct SyncPipe {
    handle: uv::uv_pipe_t,
    slot: usize,
    state: *mut SyncState,
}

/// The child and its state; the handle is first.
#[repr(C)]
struct SyncProcess {
    handle: uv::uv_process_t,
    state: *mut SyncState,
}

/// A synchronous run's timeout; the handle is first.
#[repr(C)]
struct SyncTimer {
    handle: uv::uv_timer_t,
    state: *mut SyncState,
}

/// A synchronous run's queued stdin write; the request is first.
#[repr(C)]
struct SyncWrite {
    req: uv::uv_write_t,
    bytes: Vec<u8>,
}

/// What one run collected.
struct SyncOut {
    pid: i32,
    status: Option<super::ExitStatus>,
    collected: [Vec<u8>; 2],
    timed_out: bool,
    over: u8,
}

/// Closes the timeout handle if the loop still holds it.
///
/// # Safety
/// `state` is the live state of a run.
unsafe fn stop_timer(state: *mut SyncState) {
    // SAFETY: exclusive access to the run's timer record.
    unsafe {
        let timer = (*state).timer;
        if !timer.is_null() {
            uv::uv_timer_stop(&raw mut (*timer).handle);
            uv::uv_close((&raw mut (*timer).handle).cast(), None);
            (*state).timer = ptr::null_mut();
        }
    }
}

/// Closes both read ends (a bounded run stops waiting for end of file).
///
/// # Safety
/// `state` is the live state of a run.
unsafe fn stop_reads(state: *mut SyncState) {
    // SAFETY: exclusive access to the run's read records.
    unsafe {
        for index in 0..2 {
            let read = (*state).reads[index];
            if !read.is_null() {
                uv::uv_read_stop((&raw mut (*read).handle).cast());
                uv::uv_close((&raw mut (*read).handle).cast(), None);
                (*state).reads[index] = ptr::null_mut();
            }
        }
    }
}

/// The child ended: record it, close its handle, and stop the pipes when the run is bounded.
unsafe extern "C" fn on_exit(handle: *mut uv::uv_process_t, exit_status: i64, term_signal: c_int) {
    // SAFETY: the handle is the first field of a live `SyncProcess`.
    let process = unsafe { &*handle.cast::<SyncProcess>() };
    let state = process.state;
    // SAFETY: the state outlives every callback of the run.
    unsafe {
        let code = (term_signal == 0).then_some(exit_status as i32);
        (*state).status = Some(super::ExitStatus { code, signal: term_signal });
        uv::uv_close(handle.cast(), None);
        stop_timer(state);
        if (*state).bounded {
            stop_reads(state);
        }
    }
}

/// Data arrived (or the pipe ended): collect it, kill the child past `maxBuffer`, and close the
/// read end at end of file.
unsafe extern "C" fn on_read(stream: *mut uv::uv_stream_t, nread: isize, buf: *const uv::uv_buf_t) {
    // SAFETY: the stream is the first field of a live `SyncPipe`.
    let pipe = unsafe { &*stream.cast::<SyncPipe>() };
    // SAFETY: a live record libuv filled in the allocator.
    let (base, len) = unsafe { ((*buf).base.cast::<u8>(), (*buf).len) };
    let state = pipe.state;
    let slot = pipe.slot;
    if nread > 0 && slot != usize::MAX {
        // SAFETY: the state and its collected buffers are live.
        let overflow = unsafe {
            let collected = &mut (*state).collected[slot - 1];
            // SAFETY: libuv read `nread` bytes into the buffer.
            collected.extend_from_slice(core::slice::from_raw_parts(base, nread as usize));
            let over = (*state).max_buffer.is_some_and(|max| collected.len() > max) && (*state).over == 0;
            if over {
                (*state).over = slot as u8;
                (*state).bounded = true;
            }
            over
        };
        if overflow {
            // SAFETY: a live pid and the run's handles.
            unsafe {
                uv::uv_kill((*state).pid, (*state).kill_signal);
                stop_reads(state);
            }
        }
    }
    // SAFETY: as above.
    unsafe { super::process::free_buffer(base, len) };
    // A zero `nread` is libuv's "nothing read yet" (EAGAIN); only end of file or an error ends
    // the pipe.
    // SAFETY: an exclusive access to the run's read records; a pipe closed by `stop_reads` is
    // already null here, so it is not closed twice.
    if nread < 0 && slot != usize::MAX && unsafe { !(*state).reads[slot - 1].is_null() } {
        // SAFETY: a live read record of the owner thread.
        unsafe {
            uv::uv_read_stop(stream);
            uv::uv_close(stream.cast(), None);
            (*state).reads[slot - 1] = ptr::null_mut();
        }
    }
}

/// The write of the child's stdin finished (or failed): close the parent's end.
unsafe extern "C" fn on_write(req: *mut uv::uv_write_t, _status: c_int) {
    // SAFETY: libuv returns the request once; its `data` is the boxed `SyncWrite`.
    let write = unsafe { Box::from_raw((*req).data.cast::<SyncWrite>()) };
    let stream = write.req.handle;
    // SAFETY: the request's handle is a live stdin pipe.
    unsafe { uv::uv_close(stream.cast(), None) };
    drop(write);
}

/// The timeout elapsed: kill the child and stop waiting for its pipes.
unsafe extern "C" fn on_timer(handle: *mut uv::uv_timer_t) {
    // SAFETY: the handle is the first field of a live `SyncTimer`.
    let timer = unsafe { &*handle.cast::<SyncTimer>() };
    let state = timer.state;
    // SAFETY: the state outlives the callbacks.
    unsafe {
        (*state).timed_out = true;
        (*state).bounded = true;
        uv::uv_kill((*state).pid, (*state).kill_signal);
        stop_timer(state);
        stop_reads(state);
    }
}

/// `runSync(path, argv, envp, cwd, slots, stdinBytes, timeoutMs, maxBuffer, killSignal, uid,
/// gid, cgroup)`: spawns the child on a private loop and waits without running JS. Returns
/// `[status, stdout, stderr, timedOut, overflow, pid]` (`stdout`/`stderr` a `Uint8Array` for a
/// piped slot, else `undefined`), or `-errno` when the child could not start.
pub(super) fn run_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let vm = vm_of(rt);
    let path = super::string_arg(&mut vm.rt, super::arg(args, 0), "path")?;
    let argv = super::strings_arg(&mut vm.rt, super::arg(args, 1), "argv")?;
    let envp = super::strings_arg(&mut vm.rt, super::arg(args, 2), "envp")?;
    let cwd = match super::arg(args, 3) {
        value if value.is_none() || value.is_undefined() => None,
        value => Some(super::string_arg(&mut vm.rt, value, "cwd")?),
    };
    let slots = super::process::slots_arg(&mut vm.rt, super::arg(args, 4))?;
    let stdin_bytes = match super::arg(args, 5) {
        value if value.is_none() || value.is_undefined() => Vec::new(),
        value => super::bytes_arg(&mut vm.rt, value)?,
    };
    let timeout = super::int_arg(&mut vm.rt, super::arg(args, 6), "timeoutMs")?;
    let max_buffer = super::process::max_buffer_arg(&mut vm.rt, super::arg(args, 7))?;
    let kill_signal = super::int_arg(&mut vm.rt, super::arg(args, 8), "killSignal")?;
    let uid = super::process::maybe_id(&mut vm.rt, super::arg(args, 9), "uid")?;
    let gid = super::process::maybe_id(&mut vm.rt, super::arg(args, 10), "gid")?;
    let cgroup = super::int_arg(&mut vm.rt, super::arg(args, 11), "cgroup")?;
    let plan = Plan { path, argv, envp, cwd, slots, detached: false, uid, gid, cgroup };
    match run_loop(&plan, stdin_bytes, i64::from(timeout), max_buffer, kill_signal) {
        Ok(out) => {
            let status = out.status.unwrap_or_default();
            let status_value = super::exit_value(&mut vm.rt, status)?;
            let stdout_piped = matches!(plan.slots.get(1), Some(Slot::Pipe));
            let stderr_piped = matches!(plan.slots.get(2), Some(Slot::Pipe));
            abi::rooted(vm, 1, |vm, roots| {
                let stdout = if stdout_piped {
                    buffers::uint8_from_vec(&mut vm.rt, out.collected[0].clone())?
                } else {
                    Value::UNDEFINED
                };
                roots.set(0, stdout);
                let stderr = if stderr_piped {
                    buffers::uint8_from_vec(&mut vm.rt, out.collected[1].clone())?
                } else {
                    Value::UNDEFINED
                };
                list::from_slice(
                    &mut vm.rt,
                    &[status_value, stdout, stderr, Value::from_bool(out.timed_out), int_value(i64::from(out.over)), int_value(i64::from(out.pid))],
                )
            })
        }
        Err(error) => Ok(int_value(-i64::from(error.raw_os_error().unwrap_or(libc::EIO)))),
    }
}

/// Runs the private loop to completion and returns the collected result.
fn run_loop(plan: &Plan, stdin_bytes: Vec<u8>, timeout: i64, max_buffer: Option<usize>, kill_signal: c_int) -> io::Result<SyncOut> {
    let loop_raw = new_record::<uv::uv_loop_t>();
    // SAFETY: a fresh, exclusively owned loop record.
    let status = unsafe { uv::uv_loop_init(loop_raw) };
    if status < 0 {
        // SAFETY: libuv refused the record, which is still exclusively ours.
        drop(unsafe { Box::from_raw(loop_raw) });
        return Err(uv_error(status));
    }
    let outcome = run_in_loop(loop_raw, plan, stdin_bytes, timeout, max_buffer, kill_signal);
    // SAFETY: the owner's loop, whose handles all closed by now.
    unsafe {
        uv::uv_loop_close(loop_raw);
        drop(Box::from_raw(loop_raw));
    }
    outcome
}

/// Starts the child on `loop_raw` and runs the loop to completion.
fn run_in_loop(
    loop_raw: *mut uv::uv_loop_t,
    plan: &Plan,
    stdin_bytes: Vec<u8>,
    timeout: i64,
    max_buffer: Option<usize>,
    kill_signal: c_int,
) -> io::Result<SyncOut> {
    let state = Box::into_raw(Box::new(SyncState {
        pid: 0,
        status: None,
        timed_out: false,
        over: 0,
        collected: [Vec::new(), Vec::new()],
        max_buffer,
        kill_signal,
        timer: ptr::null_mut(),
        reads: [ptr::null_mut(), ptr::null_mut()],
        bounded: false,
    }));
    let mut argv = super::process::pointers(&plan.argv);
    let mut envp = super::process::pointers(&plan.envp);
    let cwd = plan.cwd.as_ref().map_or(ptr::null(), |cwd| cwd.as_ptr());
    let mut pipes: Vec<Box<SyncPipe>> = Vec::new();
    let mut containers: Vec<uv::uv_stdio_container_t> = Vec::with_capacity(plan.slots.len());
    let mut stdin_pipe: Option<*mut uv::uv_pipe_t> = None;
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
                // SAFETY: an all-zero pipe record is the state `uv_pipe_init` starts from.
                let mut record: Box<SyncPipe> = unsafe { Box::new_zeroed().assume_init() };
                record.slot = if index == 1 || index == 2 { index } else { usize::MAX };
                record.state = state;
                let pipe = record.as_mut() as *mut SyncPipe;
                if index == 1 || index == 2 {
                    // SAFETY: exclusive access to the run's state.
                    unsafe { (*state).reads[index - 1] = pipe };
                }
                // SAFETY: a fresh record on the private loop; it never moves.
                let status = unsafe { uv::uv_pipe_init(loop_raw, &raw mut record.handle, ipc as c_int) };
                if status < 0 {
                    // SAFETY: libuv never took the record.
                    drop(record);
                    close_started(loop_raw, state, None, &pipes, stdin_pipe);
                    return Err(uv_error(status));
                }
                // An extra descriptor the caller never reads does not keep the loop alive.
                if index >= 3 {
                    // SAFETY: a live pipe handle of the private loop.
                    unsafe { uv::uv_unref((&raw mut record.handle).cast()) };
                }
                if index == 0 {
                    // SAFETY: the record is live.
                    stdin_pipe = Some(&raw mut record.handle);
                }
                // SAFETY: the record is live.
                let stream = unsafe { (&raw mut record.handle).cast::<uv::uv_stream_t>() };
                let container = uv::uv_stdio_container_t {
                    flags: super::process::pipe_flags(index, ipc),
                    data: uv::uv_stdio_container_s__bindgen_ty_1 { stream },
                };
                pipes.push(record);
                container
            }
        };
        containers.push(container);
    }
    // SAFETY: an all-zero process record is the state `uv_spawn` starts from.
    let mut process: Box<SyncProcess> = unsafe { Box::new_zeroed().assume_init() };
    process.state = state;
    let mut flags = uv::uv_process_flags_UV_PROCESS_WINDOWS_HIDE;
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
    // SAFETY: a fresh process record; every pointer it holds is live for the call.
    let status = unsafe { uv::uv_spawn(loop_raw, &raw mut process.handle, &raw const options) };
    if status < 0 {
        close_started(loop_raw, state, Some(&mut process), &pipes, stdin_pipe);
        return Err(uv_error(status));
    }
    // SAFETY: libuv accepted the record.
    unsafe {
        (*state).pid = uv::uv_process_get_pid(&raw const process.handle) as i32;
    }
    for pipe in &pipes {
        if pipe.slot != usize::MAX {
            // SAFETY: the record is live.
            unsafe {
                let stream = &pipe.handle as *const uv::uv_pipe_t as *mut uv::uv_stream_t;
                let status = uv::uv_read_start(stream, Some(super::process::alloc), Some(on_read));
                if status < 0 {
                    close_started(loop_raw, state, Some(&mut process), &pipes, stdin_pipe);
                    return Err(uv_error(status));
                }
            }
        }
    }
    feed_stdin(stdin_pipe, stdin_bytes);
    let mut timer: Option<Box<SyncTimer>> = None;
    if timeout >= 0 {
        // SAFETY: an all-zero timer record is the state `uv_timer_init` starts from.
        let mut record: Box<SyncTimer> = unsafe { Box::new_zeroed().assume_init() };
        record.state = state;
        // SAFETY: a fresh timer record on the private loop.
        unsafe {
            let status = uv::uv_timer_init(loop_raw, &raw mut record.handle);
            if status < 0 {
                drop(record);
                close_started(loop_raw, state, Some(&mut process), &pipes, stdin_pipe);
                return Err(uv_error(status));
            }
            (*state).timer = &raw mut *record;
            uv::uv_timer_start(&raw mut record.handle, Some(on_timer), timeout as u64, 0);
        }
        timer = Some(record);
    }
    // SAFETY: the owner's private loop; runs until every handle closed.
    unsafe { uv::uv_run(loop_raw, uv::uv_run_mode_UV_RUN_DEFAULT) };
    // Close whatever an extra/unread descriptor left open, so the loop can close.
    // SAFETY: the run's records are exclusively ours again.
    unsafe {
        for pipe in &pipes {
            let handle = &pipe.handle as *const uv::uv_pipe_t as *mut uv::uv_handle_t;
            if uv::uv_is_closing(handle) == 0 {
                uv::uv_close(handle, None);
            }
        }
        let handle = &process.handle as *const uv::uv_process_t as *mut uv::uv_handle_t;
        if uv::uv_is_closing(handle) == 0 {
            uv::uv_close(handle, None);
        }
        if let Some(timer) = timer.as_ref() {
            let handle = &timer.handle as *const uv::uv_timer_t as *mut uv::uv_handle_t;
            if uv::uv_is_closing(handle) == 0 {
                uv::uv_close(handle, None);
            }
        }
        uv::uv_run(loop_raw, uv::uv_run_mode_UV_RUN_NOWAIT);
    }
    // The loop closed every handle; the Boxes are ours to free.
    drop(timer);
    // SAFETY: the state is exclusively ours again.
    let out = unsafe {
        let state = Box::from_raw(state);
        SyncOut { pid: state.pid, status: state.status, collected: state.collected, timed_out: state.timed_out, over: state.over }
    };
    drop(pipes);
    drop(process);
    Ok(out)
}

/// Feeds the child's stdin with `bytes` (closing the parent's end at once when empty).
fn feed_stdin(pipe: Option<*mut uv::uv_pipe_t>, bytes: Vec<u8>) {
    let Some(pipe) = pipe else { return };
    if bytes.is_empty() {
        // SAFETY: a live stdin handle of the private loop.
        unsafe { uv::uv_close(pipe.cast(), None) };
        return;
    }
    // SAFETY: an all-zero request is the state `uv_write` starts from.
    let write = Box::into_raw(Box::new(SyncWrite { req: unsafe { core::mem::zeroed() }, bytes }));
    // SAFETY: a live write record; libuv returns it to `on_write`.
    unsafe {
        (*write).req.data = write.cast::<c_void>();
        let buf = uv::uv_buf_init((*write).bytes.as_mut_ptr().cast::<c_char>(), (*write).bytes.len() as core::ffi::c_uint);
        let status = uv::uv_write(&raw mut (*write).req, pipe.cast(), &raw const buf, 1, Some(on_write));
        if status < 0 {
            drop(Box::from_raw(write));
            uv::uv_close(pipe.cast(), None);
        }
    }
}

/// Closes what a failed run started and frees its records; the private loop runs once so the
/// closes complete before the records are dropped.
fn close_started(
    loop_raw: *mut uv::uv_loop_t,
    state: *mut SyncState,
    process: Option<&mut Box<SyncProcess>>,
    pipes: &[Box<SyncPipe>],
    stdin_pipe: Option<*mut uv::uv_pipe_t>,
) {
    // SAFETY: the run never started; the records are exclusively ours.
    unsafe {
        for pipe in pipes {
            uv::uv_close(&pipe.handle as *const uv::uv_pipe_t as *mut uv::uv_handle_t, None);
        }
        if let Some(process) = process {
            uv::uv_close(&process.handle as *const uv::uv_process_t as *mut uv::uv_handle_t, None);
        }
        let _ = stdin_pipe;
        let _ = uv::uv_run(loop_raw, uv::uv_run_mode_UV_RUN_NOWAIT);
        drop(Box::from_raw(state));
    }
}

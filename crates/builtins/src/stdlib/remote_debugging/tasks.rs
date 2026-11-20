//! The asyncio part of an inspection (ADR 0122): `get_all_awaited_by` and
//! `get_async_stack_trace` over `_asyncio`'s task registry, as CPython's
//! `Modules/_remote_debugging/asyncio.c` reads them.
//!
//! Records: a task is its id (`id(task)`), its name (string index), its coroutine stack (one
//! coroutine record) and the coroutine records of the tasks awaiting it; a coroutine record
//! is a frame list and the id of its task.

use abi::Value;
use vm::Interpreter;
use vm::remote::{self, OpnameAt, RunningFrames, ThreadView, Writer};

use crate::stdlib::asyncio;
use crate::stdlib::x2_introspect::dis_view;

/// CPython's `MAX_TASK_WAITER_WALK_TASKS`: an async stack with more task records fails.
const MAX_TASKS: usize = 1 << 14;

/// The longest task name reported (CPython reads at most 255 characters).
const TASK_NAME_LIMIT: usize = 255;

/// What one inspection reads: the interpreter and where its running coroutines are.
struct Walk<'a> {
    /// The inspected interpreter.
    interp: &'a Interpreter,
    /// Where each running generator executes.
    running: RunningFrames,
    /// The opcode-name lookup when opcodes are reported.
    opname: Option<OpnameAt>,
}

impl Walk<'_> {
    /// The task's name as `get_name()` would give it: its `str`, or `Task-N` for a name not
    /// formatted yet.
    fn write_name(&self, out: &mut Writer, task: Value) {
        let name = asyncio::remote_task_name(self.interp.shared(), task);
        if name.is_int() {
            out.string(&format!("Task-{}", name.as_int()));
        } else {
            out.text_limited(name, TASK_NAME_LIMIT);
        }
    }

    /// The tasks or futures awaiting `future`.
    fn waiters(&self, future: Value) -> Vec<Value> {
        let (awaited_by, is_set) = asyncio::remote_awaited_by(self.interp.shared(), future);
        let Some(awaited_by) = awaited_by else {
            return Vec::new();
        };
        if !is_set {
            return vec![awaited_by];
        }
        let mut found = Vec::new();
        let mut cursor = 0;
        while let Some((item, _)) = objects::set::next_entry(awaited_by, &mut cursor) {
            found.push(item);
        }
        found
    }

    /// A coroutine record for `task`: its `await` chain, or no frames for a future that is
    /// not a task (CPython's `parse_task`).
    ///
    /// # Safety
    /// The caller holds the GIL as an inspector.
    unsafe fn write_coroutine(&self, out: &mut Writer, task: Value) -> Result<(), &'static str> {
        if asyncio::remote_is_task(self.interp.shared(), task) {
            let coro = asyncio::remote_task_coro(self.interp.shared(), task);
            // SAFETY: caller contract.
            unsafe {
                remote::write_await_chain(self.interp, out, coro, &self.running, self.opname)?;
            }
        } else {
            out.u32(0);
        }
        out.u64(task.id() as u64);
        Ok(())
    }

    /// A task record (CPython's `process_single_task_node`); with `stack` its coroutine stack
    /// is that thread's frames down to the task's coroutine instead of the `await` chain.
    ///
    /// # Safety
    /// The caller holds the GIL as an inspector.
    unsafe fn write_task(
        &self,
        out: &mut Writer,
        task: Value,
        stack: Option<&ThreadView>,
    ) -> Result<(), &'static str> {
        out.u64(task.id() as u64);
        if asyncio::remote_is_task(self.interp.shared(), task) {
            self.write_name(out, task);
        } else {
            out.u32(remote::NO_STRING);
        }
        out.u32(1);
        match stack {
            Some(view) => {
                let coro = asyncio::remote_task_coro(self.interp.shared(), task);
                remote::write_frames_until(self.interp, out, view, coro, self.opname)?;
                out.u64(task.id() as u64);
            }
            // SAFETY: caller contract.
            None => unsafe { self.write_coroutine(out, task)? },
        }
        let waiting = self.waiters(task);
        out.u32(u32::try_from(waiting.len()).unwrap_or(u32::MAX));
        for waiter in waiting {
            // SAFETY: caller contract.
            unsafe { self.write_coroutine(out, waiter)? };
        }
        Ok(())
    }
}

/// The native id of the thread whose running loop is `event_loop`, 0 when none runs it.
fn owner(views: &[ThreadView], event_loop: Value) -> u64 {
    let key = asyncio::remote_running_loop_key();
    views
        .iter()
        .find(|view| view.value(key) == event_loop)
        .map_or(0, ThreadView::native_id)
}

/// `get_all_awaited_by`: one group per thread (newest first), then thread 0, each with the
/// tasks whose loop that thread runs (thread 0: loops nobody runs), in creation order.
///
/// # Safety
/// The caller holds `interp`'s GIL as an inspector.
pub(super) unsafe fn write_awaited_by(
    interp: &Interpreter,
    opcodes: bool,
    out: &mut Writer,
) -> Result<(), &'static str> {
    // SAFETY: caller contract.
    let views = unsafe { remote::threads(interp) };
    let walk = Walk {
        interp,
        running: remote::running_frames(&views),
        opname: opcodes.then_some(dis_view::opname_at as OpnameAt),
    };
    let mut tasks = asyncio::remote_tasks(interp);
    tasks.reverse();
    let owners: Vec<u64> = tasks
        .iter()
        .map(|&task| owner(&views, asyncio::remote_task_loop(interp.shared(), task)))
        .collect();
    let groups = views
        .iter()
        .map(ThreadView::native_id)
        .chain(core::iter::once(0));
    out.u32(u32::try_from(views.len() + 1).unwrap_or(u32::MAX));
    for thread in groups {
        out.u64(thread);
        let count = out.placeholder();
        let mut written = 0;
        for (&task, &owner) in tasks.iter().zip(&owners) {
            if owner == thread {
                // SAFETY: caller contract.
                unsafe { walk.write_task(out, task, None)? };
                written += 1;
            }
        }
        out.patch(count, written);
    }
    Ok(())
}

/// `get_async_stack_trace`: for each thread running a task, that task (its coroutine stack
/// being the thread's frames down to the task's coroutine) and, transitively, the tasks
/// awaiting it.
///
/// # Safety
/// The caller holds `interp`'s GIL as an inspector.
pub(super) unsafe fn write_async_stacks(
    interp: &Interpreter,
    opcodes: bool,
    out: &mut Writer,
) -> Result<(), &'static str> {
    // SAFETY: caller contract.
    let views = unsafe { remote::threads(interp) };
    let walk = Walk {
        interp,
        running: remote::running_frames(&views),
        opname: opcodes.then_some(dis_view::opname_at as OpnameAt),
    };
    let count = out.placeholder();
    let mut written = 0;
    for view in &views {
        let event_loop = view.value(asyncio::remote_running_loop_key());
        let task = view.value(asyncio::remote_running_task_key());
        if event_loop.is_unbound() || event_loop.is_none() || task.is_unbound() || task.is_none() {
            continue;
        }
        let mut nodes = vec![task];
        let mut index = 0;
        while index < nodes.len() {
            for waiter in walk.waiters(nodes[index]) {
                if nodes.len() >= MAX_TASKS {
                    return Err("Too many task waiters (possible infinite loop)");
                }
                nodes.push(waiter);
            }
            index += 1;
        }
        out.u64(view.native_id());
        out.u32(u32::try_from(nodes.len()).unwrap_or(u32::MAX));
        for (position, &node) in nodes.iter().enumerate() {
            let stack = (position == 0).then_some(view);
            // SAFETY: caller contract.
            unsafe { walk.write_task(out, node, stack)? };
        }
        written += 1;
    }
    out.patch(count, written);
    Ok(())
}

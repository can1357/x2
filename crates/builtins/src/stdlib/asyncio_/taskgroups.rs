//! `asyncio.taskgroups`: the port of the pinned library's `asyncio/taskgroups.py` (ADR 0217,
//! roadmap 3.19).
//!
//! `TaskGroup` is a `#[native(py, open)]` class over upstream's attributes: `__init__`,
//! `__repr__`, `create_task`, `_abort`, `_on_task_done` and `cancel` are Rust; `__aenter__`,
//! `__aexit__`, `_aexit` (coroutines) and `_is_base_error` (its annotations are its signature's)
//! stay Python in `taskgroups/members.py`.

use objects::{Exc, call as calls};
use vm::binding::protocol;
use vm::binding::{Gc, PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::base_events::BaseEventLoop;
use super::support::{
    self, bind_name, call_method, get, globals, import_sibling, names, set, str_tuple,
    take_holders, truthy,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort { name: "asyncio.taskgroups", doc: None, imports: &[], natives: &[], exec };

/// The members file's `TaskGroup` holder, while the Rust class is built.
static HOLDERS: StateKey = StateKey::new("asyncio.taskgroups.holders");

/// The function `name` of the members' `TaskGroup` holder.
fn held(rt: &mut Rt, name: &'static str) -> PyResult<Value> {
    support::held(rt, &HOLDERS, "TaskGroup", name)
}

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &["__all__", "events", "exceptions", "futures", "tasks", "TaskGroup"];

names! {
    ENTERED = "_entered";
    EXITING = "_exiting";
    ABORTING = "_aborting";
    LOOP = "_loop";
    PARENT_TASK = "_parent_task";
    PARENT_CANCEL_REQUESTED = "_parent_cancel_requested";
    TASKS = "_tasks";
    ERRORS = "_errors";
    BASE_ERROR = "_base_error";
    ON_COMPLETED_FUT = "_on_completed_fut";
    CANCEL_ON_ENTER = "_cancel_on_enter";
    CLOSE = "close";
    CREATE_TASK = "create_task";
    ADD_TO_AWAITED_BY = "future_add_to_awaited_by";
    DISCARD_FROM_AWAITED_BY = "future_discard_from_awaited_by";
    ADD = "add";
    DISCARD = "discard";
    APPEND = "append";
    ADD_DONE_CALLBACK = "add_done_callback";
    ON_TASK_DONE = "_on_task_done";
    DONE = "done";
    CANCEL = "cancel";
    CANCELLED = "cancelled";
    EXCEPTION = "exception";
    SET_RESULT = "set_result";
    IS_BASE_ERROR = "_is_base_error";
    ABORT = "_abort";
    CALL_EXCEPTION_HANDLER = "call_exception_handler";
    MESSAGE = "message";
    TASK = "task";
}

globals! { "asyncio.taskgroups":
    FUTURES = "futures";
}

/// A new `str` from Rust text.
fn text(rt: &mut Rt, value: &str) -> PyResult<Value> {
    objects::string::from_str(rt, value)
}

/// `repr(value)` as Rust text.
fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = objects::repr::repr(rt, value)?;
    let shown = Gc::<objects::string::Str>::downcast(shown).expect("repr() returns a str");
    Ok(format!("{}", *shown))
}

/// `str(value)` as Rust text.
fn str_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = objects::repr::to_str(rt, value)?;
    let shown = Gc::<objects::string::Str>::downcast(shown).expect("str() returns a str");
    Ok(format!("{}", *shown))
}

/// `self.<name>` as a truth value.
fn flag(rt: &mut Rt, this: Value, name: &'static vm::binding::Name) -> PyResult<bool> {
    let value = get(rt, this, name)?;
    truthy(rt, value)
}

/// `asyncio.taskgroups.TaskGroup`.
pub(crate) struct TaskGroup;

#[native(py, open, module = "asyncio.taskgroups", firstlineno = 13,
         fields = ["_aborting", "_base_error", "_cancel_on_enter", "_entered", "_errors", "_exiting", "_loop", "_on_completed_fut", "_parent_cancel_requested", "_parent_task", "_tasks"],
         doc = "Asynchronous context manager for managing groups of tasks.\n\nExample use:\n\n    async with asyncio.TaskGroup() as group:\n        task1 = group.create_task(some_coroutine(...))\n        task2 = group.create_task(other_coroutine(...))\n    print(\"Both tasks have completed now.\")\n\nAll tasks are awaited when the context manager exits.\n\nAny exceptions other than `asyncio.CancelledError` raised within\na task will cancel all remaining tasks and wait for them to exit.\nThe exceptions are then combined and raised as an `ExceptionGroup`.\n")]
impl TaskGroup {
    fn __init__(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        for name in [&ENTERED, &EXITING, &ABORTING] {
            set(rt, this, name, Value::FALSE)?;
        }
        set(rt, this, &LOOP, Value::NONE)?;
        set(rt, this, &PARENT_TASK, Value::NONE)?;
        set(rt, this, &PARENT_CANCEL_REQUESTED, Value::FALSE)?;
        let tasks = objects::set::new(rt)?;
        set(rt, this, &TASKS, tasks)?;
        let errors = objects::list::from_slice(rt, &[])?;
        set(rt, this, &ERRORS, errors)?;
        set(rt, this, &BASE_ERROR, Value::NONE)?;
        set(rt, this, &ON_COMPLETED_FUT, Value::NONE)?;
        set(rt, this, &CANCEL_ON_ENTER, Value::FALSE)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let mut info = String::new();
        let tasks = get(rt, this, &TASKS)?;
        if truthy(rt, tasks)? {
            info.push_str(&format!(" tasks={}", objects::container::len(rt, tasks)?));
        }
        let errors = get(rt, this, &ERRORS)?;
        if truthy(rt, errors)? {
            info.push_str(&format!(" errors={}", objects::container::len(rt, errors)?));
        }
        if flag(rt, this, &ABORTING)? {
            info.push_str(" cancelling");
        } else if flag(rt, this, &ENTERED)? {
            info.push_str(" entered");
        }
        text(rt, &format!("<TaskGroup{info}>"))
    }

    #[native(attr)]
    fn __aenter__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "__aenter__")
    }

    #[native(attr)]
    fn __aexit__(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "__aexit__")
    }

    #[native(attr)]
    fn _aexit(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_aexit")
    }

    #[native(signature = "(self, coro, **kwargs)", doc = "Create a new task in this group and return it.\n\nSimilar to `asyncio.create_task`.\n")]
    fn create_task(this: This, rt: &mut Rt, coro: Value, kwargs: Value) -> PyResult<Value> {
        let this = this.value();
        let refusal = if !flag(rt, this, &ENTERED)? {
            Some("has not been entered")
        } else if flag(rt, this, &EXITING)? && !flag(rt, this, &TASKS)? {
            Some("is finished")
        } else if flag(rt, this, &ABORTING)? {
            Some("is shutting down")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            call_method(rt, coro, &CLOSE, &[])?;
            let shown = repr_text(rt, this)?;
            return Err(rt.raise(Exc::RuntimeError, format!("TaskGroup {shown} {refusal}")));
        }
        let event_loop = get(rt, this, &LOOP)?;
        let found = protocol::method(rt, event_loop, &CREATE_TASK)?;
        let task = if found.is(BaseEventLoop::PY_CREATE_TASK) {
            BaseEventLoop::new_task(rt, event_loop, coro, kwargs)?
        } else if Gc::<objects::dict::Dict>::downcast(kwargs).is_none_or(|d| objects::dict::len(d) == 0) {
            found.call(rt, &[coro], Value::NONE)?
        } else {
            let create = get(rt, event_loop, &CREATE_TASK)?;
            call_with_kwargs(rt, create, coro, kwargs)?
        };
        abi::rooted(rt, 1, |rt, held| {
            held.set(0, task);
            let futures = FUTURES.get_for(rt, this)?;
            let parent = get(rt, this, &PARENT_TASK)?;
            call_method(rt, futures, &ADD_TO_AWAITED_BY, &[held[0], parent])?;
            // Always schedule the done callback even if the task is
            // already done (e.g. if the coro was able to complete eagerly),
            // otherwise if the task completes with an exception then it will cancel
            // the current task too early. gh-128550, gh-128588
            let tasks = get(rt, this, &TASKS)?;
            call_method(rt, tasks, &ADD, &[held[0]])?;
            let callback = get(rt, this, &ON_TASK_DONE)?;
            call_method(rt, held[0], &ADD_DONE_CALLBACK, &[callback])?;
            // gh-155418: an eager task can cancel the group before joining _tasks
            if flag(rt, this, &ABORTING)? {
                let done = call_method(rt, held[0], &DONE, &[])?;
                if !truthy(rt, done)? {
                    call_method(rt, held[0], &CANCEL, &[])?;
                }
            }
            Ok(held[0])
        })
    }

    #[native(attr)]
    fn _is_base_error(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "_is_base_error")
    }

    fn _abort(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::abort(rt, this.value())
    }

    fn _on_task_done(this: This, rt: &mut Rt, task: Value) -> PyResult<()> {
        let this = this.value();
        let tasks = get(rt, this, &TASKS)?;
        call_method(rt, tasks, &DISCARD, &[task])?;
        let futures = FUTURES.get_for(rt, this)?;
        let parent = get(rt, this, &PARENT_TASK)?;
        call_method(rt, futures, &DISCARD_FROM_AWAITED_BY, &[task, parent])?;
        let completed = get(rt, this, &ON_COMPLETED_FUT)?;
        if !completed.is_none() && !flag(rt, this, &TASKS)? {
            let done = call_method(rt, completed, &DONE, &[])?;
            if !truthy(rt, done)? {
                call_method(rt, completed, &SET_RESULT, &[Value::TRUE])?;
            }
        }
        let cancelled = call_method(rt, task, &CANCELLED, &[])?;
        if truthy(rt, cancelled)? {
            return Ok(());
        }
        let exc = call_method(rt, task, &EXCEPTION, &[])?;
        if exc.is_none() {
            return Ok(());
        }
        abi::rooted(rt, 1, |rt, held| {
            held.set(0, exc);
            let errors = get(rt, this, &ERRORS)?;
            call_method(rt, errors, &APPEND, &[held[0]])?;
            let base = call_method(rt, this, &IS_BASE_ERROR, &[held[0]])?;
            if truthy(rt, base)? && get(rt, this, &BASE_ERROR)?.is_none() {
                set(rt, this, &BASE_ERROR, held[0])?;
            }
            let parent = get(rt, this, &PARENT_TASK)?;
            let parent_done = call_method(rt, parent, &DONE, &[])?;
            if truthy(rt, parent_done)? {
                // Not sure if this case is possible, but we want to handle
                // it anyways.
                let task_shown = repr_text(rt, task)?;
                let parent = get(rt, this, &PARENT_TASK)?;
                let parent_shown = str_text(rt, parent)?;
                let message = text(rt, &format!("Task {task_shown} has errored out but its parent task {parent_shown} is already completed"))?;
                let context = objects::dict::new(rt)?;
                let entries = Gc::<objects::dict::Dict>::exact(context).expect("a new dict");
                let key = MESSAGE.get(rt)?;
                objects::dict::setitem(rt, entries, key, message)?;
                let key = EXCEPTION.get(rt)?;
                objects::dict::setitem(rt, entries, key, held[0])?;
                let key = TASK.get(rt)?;
                objects::dict::setitem(rt, entries, key, task)?;
                let event_loop = get(rt, this, &LOOP)?;
                call_method(rt, event_loop, &CALL_EXCEPTION_HANDLER, &[context])?;
                return Ok(());
            }
            if !flag(rt, this, &ABORTING)? && !flag(rt, this, &PARENT_CANCEL_REQUESTED)? {
                // If parent task *is not* being cancelled, it means that we want
                // to manually cancel it to abort whatever is being run right now
                // in the TaskGroup.  But we want to mark parent task as
                // "not cancelled" later in __aexit__.
                Self::abort_through(rt, this)?;
                set(rt, this, &PARENT_CANCEL_REQUESTED, Value::TRUE)?;
                let parent = get(rt, this, &PARENT_TASK)?;
                call_method(rt, parent, &CANCEL, &[])?;
            }
            Ok(())
        })
    }

    #[native(doc = "Cancel the task group\n\n`cancel()` will be called on any tasks in the group that aren't yet\ndone, as well as the parent (body) of the group.  This will cause\nthe task group context manager to exit *without*\n`asyncio.CancelledError` being raised.\n\nIf `cancel()` is called before entering the task group, the group\nwill be cancelled upon entry.  This is useful for patterns where\none piece of code passes an unused TaskGroup instance to another in\norder to have the ability to cancel anything run within the group.\n\n`cancel()` is idempotent and may be called after the task group has\nalready exited.\n")]
    fn cancel(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        if !flag(rt, this, &ENTERED)? {
            return set(rt, this, &CANCEL_ON_ENTER, Value::TRUE);
        }
        if flag(rt, this, &EXITING)? && !flag(rt, this, &TASKS)? {
            return Ok(());
        }
        if !flag(rt, this, &ABORTING)? {
            Self::abort_through(rt, this)?;
            if flag(rt, this, &PARENT_TASK)? && !flag(rt, this, &PARENT_CANCEL_REQUESTED)? {
                set(rt, this, &PARENT_CANCEL_REQUESTED, Value::TRUE)?;
                let parent = get(rt, this, &PARENT_TASK)?;
                call_method(rt, parent, &CANCEL, &[])?;
            }
        }
        Ok(())
    }
}

impl TaskGroup {
    /// `TaskGroup._abort`.
    fn abort(rt: &mut Rt, this: Value) -> PyResult<()> {
        set(rt, this, &ABORTING, Value::TRUE)?;
        let tasks = get(rt, this, &TASKS)?;
        let iterator = objects::container::iter(rt, tasks)?;
        while let Some(task) = objects::container::next(rt, iterator)? {
            let done = call_method(rt, task, &DONE, &[])?;
            if !truthy(rt, done)? {
                call_method(rt, task, &CANCEL, &[])?;
            }
        }
        Ok(())
    }

    /// `self._abort()`.
    fn abort_through(rt: &mut Rt, this: Value) -> PyResult<()> {
        let found = protocol::method(rt, this, &ABORT)?;
        if found.is(Self::PY__ABORT) {
            return Self::abort(rt, this);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }
}

/// `create(coro, **kwargs)` (`kwargs` a dict, or `None`).
pub(super) fn call_with_kwargs(rt: &mut Rt, create: Value, coro: Value, kwargs: Value) -> PyResult<Value> {
    let Some(given) = Gc::<objects::dict::Dict>::downcast(kwargs).filter(|given| objects::dict::len(*given) != 0) else {
        return calls::call(rt, create, &[coro], Value::NONE);
    };
    let count = objects::dict::len(given);
    abi::rooted(rt, count + 2, |rt, held| {
        held.set(0, coro);
        let mut cursor = 0;
        let mut index = 1;
        while let Some((_, item)) = objects::dict::next_item(given, &mut cursor) {
            held.set(index, item);
            index += 1;
        }
        let keys = objects::list::from_slice(rt, &[])?;
        held.set(count + 1, keys);
        let keys_list = Gc::<objects::list::List>::exact(keys).expect("a new list");
        let mut cursor = 0;
        while let Some((name, _)) = objects::dict::next_item(given, &mut cursor) {
            objects::list::append(rt, keys_list, name)?;
        }
        let names = objects::typeops::sequence_tuple(rt, held[count + 1])?;
        held.set(count + 1, names);
        calls::call(rt, create, &held[..=count], held[count + 1])
    })
}

/// Builds `asyncio.taskgroups` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(&mut vm.rt, &["TaskGroup"])?;
    bind_name(vm, target, "__all__", all)?;
    for (name, dotted) in [
        ("events", "asyncio.events"),
        ("exceptions", "asyncio.exceptions"),
        ("futures", "asyncio.futures"),
        ("tasks", "asyncio.tasks"),
    ] {
        import_sibling(vm, target, name, dotted)?;
    }
    members::instantiate(vm, target, &members::ASYNCIO__TASKGROUPS)?;
    take_holders(vm, target, &HOLDERS, &["TaskGroup"])?;
    let class = TaskGroup::PY.create(vm, target)?;
    vm.set_state(&HOLDERS, Value::UNBOUND);
    bind_name(vm, target, "TaskGroup", class)
}

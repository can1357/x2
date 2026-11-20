//! The native `_interpqueues` module: cross-interpreter queues (CPython 3.15's
//! `Modules/_interpqueuesmodule.c`; docs/design/subinterpreters.md §6.5).
//!
//! The queues are process-global: a registry behind a mutex maps queue ids (1, 2, …, never
//! reused) to queues of interpreter-neutral items ([`XiData`] wire values), each remembering the
//! interpreter that put it and what to do with it once that interpreter is destroyed (its
//! *unbound op*: 1 remove, 2 error, 3 replace with `UNBOUND`). The Python layer (`GLUE`) holds the
//! argument checks, the exception classes and the encoding of objects into wire values, which it
//! shares with `_interpreters`.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

use abi::Value;
use objects::list;
use objects::tuple;
use objects::{Exc, MethodDef, NativeFn, PyResult, Rt, int};
use vm::VmThread;
use vm::interpreters as registry;

use super::interpreters::{self, XiData};

/// `ERR_QUEUE_NOT_FOUND`.
const NOT_FOUND: i64 = -14;
/// `ERR_QUEUE_FULL`.
const FULL: i64 = -22;
/// `ERR_QUEUE_EMPTY`.
const EMPTY: i64 = -21;
/// `ERR_QUEUE_NEVER_BOUND`.
const NEVER_BOUND: i64 = -23;
/// `UNBOUND_REMOVE`.
const UNBOUND_REMOVE: i64 = 1;

/// One queued object.
struct Item {
    /// The interpreter that put it.
    interpreter: i64,
    /// Its data; `None` once its interpreter was destroyed.
    data: Option<XiData>,
    /// What a `get` returns once the data is gone.
    unboundop: i64,
}

/// One queue.
struct Queue {
    /// Its id.
    id: i64,
    /// `bind` minus `release`; the last `release` destroys the queue.
    refcount: i64,
    /// Most items held; 0 or less for no bound.
    maxsize: i64,
    /// The default unbound op of `put`.
    unboundop: i64,
    /// The default fallback of `put`.
    fallback: i64,
    /// The items, oldest first.
    items: VecDeque<Item>,
}

/// Every queue of the process.
struct Queues {
    /// The id the next queue gets.
    next_id: i64,
    /// The queues, newest first (the order of `list_all`).
    queues: Vec<Queue>,
}

/// The registry.
static QUEUES: Mutex<Queues> = Mutex::new(Queues {
    next_id: 1,
    queues: Vec::new(),
});

/// The registry, also after a thread panicked while holding it.
fn queues() -> MutexGuard<'static, Queues> {
    QUEUES.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Queues {
    /// The queue `id`.
    fn find(&mut self, id: i64) -> Option<&mut Queue> {
        self.queues.iter_mut().find(|queue| queue.id == id)
    }

    /// Removes queue `id`; false when there is none.
    fn remove(&mut self, id: i64) -> bool {
        let before = self.queues.len();
        self.queues.retain(|queue| queue.id != id);
        self.queues.len() != before
    }
}

/// An int argument the Python layer validated.
fn int_arg(rt: &mut Rt, value: Value) -> PyResult<i64> {
    int::to_i64(value).ok_or_else(|| rt.raise(Exc::OverflowError, "int too big to convert"))
}

/// A small int as a value.
const fn small(value: i64) -> Value {
    Value::int(value).expect("small int")
}

/// `_q_create(maxsize, unboundop, fallback)`: the new queue's id.
fn q_create(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let maxsize = int_arg(rt, args[0])?;
    let unboundop = int_arg(rt, args[1])?;
    let fallback = int_arg(rt, args[2])?;
    let mut registry = queues();
    let id = registry.next_id;
    registry.next_id += 1;
    registry.queues.insert(
        0,
        Queue {
            id,
            refcount: 0,
            maxsize,
            unboundop,
            fallback,
            items: VecDeque::new(),
        },
    );
    Ok(small(id))
}

/// `_q_destroy(qid)`: 0 or `NOT_FOUND`.
fn q_destroy(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = int_arg(rt, args[0])?;
    Ok(small(if queues().remove(id) { 0 } else { NOT_FOUND }))
}

/// `_q_list()`: `[(qid, unboundop, fallback), ...]`, newest first.
fn q_list(rt: &mut Rt, _module: Value, _args: &[Value]) -> PyResult<Value> {
    let rows: Vec<(i64, i64, i64)> = queues()
        .queues
        .iter()
        .map(|queue| (queue.id, queue.unboundop, queue.fallback))
        .collect();
    let result = list::from_slice(rt, &[])?;
    let items = objects::Gc::<list::List>::downcast(result).expect("a fresh list");
    for (id, unboundop, fallback) in rows {
        let row = tuple::from_slice(rt, &[small(id), small(unboundop), small(fallback)])?;
        list::append(rt, items, row)?;
    }
    Ok(result)
}

/// `_q_info(qid)`: `None`, or `(maxsize, count, unboundop, fallback)`.
fn q_info(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = int_arg(rt, args[0])?;
    let found = queues().find(id).map(|queue| {
        (
            queue.maxsize,
            i64::try_from(queue.items.len()).unwrap_or(i64::MAX),
            queue.unboundop,
            queue.fallback,
        )
    });
    match found {
        None => Ok(Value::NONE),
        Some((maxsize, count, unboundop, fallback)) => {
            let maxsize = int::from_i64(rt, maxsize)?;
            tuple::from_slice(
                rt,
                &[maxsize, small(count), small(unboundop), small(fallback)],
            )
        }
    }
}

/// `_q_put(qid, item, unboundop)`: 0, `NOT_FOUND` or `FULL`.
fn q_put(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = int_arg(rt, args[0])?;
    let Some(data) = XiData::from_value(rt, args[1])? else {
        return Err(rt.raise(Exc::TypeError, "item is not a wire value"));
    };
    let unboundop = int_arg(rt, args[2])?;
    // SAFETY: native module functions receive the `Rt` prefix of their `VmThread`.
    let interpreter = registry::id_of(unsafe { VmThread::from_rt(rt) });
    let mut registry = queues();
    let Some(queue) = registry.find(id) else {
        return Ok(small(NOT_FOUND));
    };
    let bound = if queue.maxsize <= 0 {
        usize::MAX
    } else {
        usize::try_from(queue.maxsize).unwrap_or(usize::MAX)
    };
    if queue.items.len() >= bound {
        return Ok(small(FULL));
    }
    queue.items.push_back(Item {
        interpreter,
        data: Some(data),
        unboundop,
    });
    Ok(small(0))
}

/// `_q_get(qid)`: `(item, None)`, `(None, unboundop)` for an item whose interpreter is gone,
/// or the code `NOT_FOUND`/`EMPTY`.
fn q_get(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = int_arg(rt, args[0])?;
    let popped = {
        let mut registry = queues();
        let Some(queue) = registry.find(id) else {
            return Ok(small(NOT_FOUND));
        };
        let Some(item) = queue.items.pop_front() else {
            return Ok(small(EMPTY));
        };
        item
    };
    match popped.data {
        Some(data) => {
            let value = data.to_value(rt)?;
            tuple::from_slice(rt, &[value, Value::NONE])
        }
        None => tuple::from_slice(rt, &[Value::NONE, small(popped.unboundop)]),
    }
}

/// `_q_bind(qid)`: 0 or `NOT_FOUND`.
fn q_bind(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = int_arg(rt, args[0])?;
    let mut registry = queues();
    Ok(small(match registry.find(id) {
        Some(queue) => {
            queue.refcount += 1;
            0
        }
        None => NOT_FOUND,
    }))
}

/// `_q_release(qid)`: 0, `NOT_FOUND` or `NEVER_BOUND`; the last release destroys the queue.
fn q_release(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let id = int_arg(rt, args[0])?;
    let mut registry = queues();
    let Some(queue) = registry.find(id) else {
        return Ok(small(NOT_FOUND));
    };
    if queue.refcount == 0 {
        return Ok(small(NEVER_BOUND));
    }
    queue.refcount -= 1;
    if queue.refcount == 0 {
        registry.remove(id);
    }
    Ok(small(0))
}

/// Applies the unbound ops of the items interpreter `vm` put: it is being destroyed
/// (CPython's `_queues_clear_interpreter`).
fn clear_interpreter(vm: &mut VmThread) {
    let interpreter = registry::id_of(vm);
    let mut registry = queues();
    for queue in &mut registry.queues {
        queue.items.retain_mut(|item| {
            if item.interpreter != interpreter || item.data.is_none() {
                return true;
            }
            if item.unboundop == UNBOUND_REMOVE {
                return false;
            }
            item.data = None;
            true
        });
    }
}

/// Defines a positional native for the glue namespace.
const fn primitive(
    name: &'static str,
    count: u16,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::method(
        name,
        NativeFn::Positional {
            min: count,
            max: count,
            f,
        },
    )
}

/// The Rust primitives the glue calls.
static PRIMITIVES: &[MethodDef] = &[
    primitive("_q_create", 3, q_create),
    primitive("_q_destroy", 1, q_destroy),
    primitive("_q_list", 0, q_list),
    primitive("_q_info", 1, q_info),
    primitive("_q_put", 3, q_put),
    primitive("_q_get", 1, q_get),
    primitive("_q_bind", 1, q_bind),
    primitive("_q_release", 1, q_release),
];

/// The names the module exports from the glue namespace.
const PUBLIC: &[&str] = &[
    "QueueError",
    "QueueNotFoundError",
    "_register_heap_types",
    "bind",
    "create",
    "destroy",
    "get",
    "get_count",
    "get_maxsize",
    "get_queue_defaults",
    "is_full",
    "list_all",
    "put",
    "release",
];

/// Creates `_interpqueues`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let shared = interpreters::glue(vm)?.value(&vm.rt);
    let module = crate::module::new(vm, "_interpqueues")?;
    let doc = objects::string::from_str(
        &mut vm.rt,
        "This module provides primitive operations to manage Python interpreters.\nThe 'interpreters' module provides a more convenient interface.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let namespace = interpreters::run_glue(
        vm,
        module,
        &interpreters::QUEUES_GLUE,
        PRIMITIVES,
        &[("_xi", shared)],
    )?;
    interpreters::export(vm, module, namespace, PUBLIC)?;
    vm.at_teardown(clear_interpreter);
    Ok(module)
}

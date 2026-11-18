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
        "_interpqueues",
        GLUE,
        PRIMITIVES,
        &[("_xi", shared)],
    )?;
    interpreters::export(vm, module, namespace, PUBLIC)?;
    vm.at_teardown(clear_interpreter);
    Ok(module)
}

/// The Python layer of `_interpqueues`; see the module docs.
const GLUE: &str = r#"
_INT64_MAX = (1 << 63) - 1
_NOT_FOUND = -14
_EMPTY = -21
_FULL = -22
_NEVER_BOUND = -23

_encode = _xi['_encode']
_decode = _xi['_decode']


class QueueError(RuntimeError):
    """Indicates that a queue-related error happened."""


class QueueNotFoundError(QueueError):
    pass


QueueError.__module__ = 'concurrent.interpreters'
QueueNotFoundError.__module__ = 'concurrent.interpreters'

_state = {'queuetype': None, 'empty': None, 'full': None}


def _index(value):
    try:
        index = type(value).__index__
    except AttributeError:
        raise TypeError(
            f"'{type(value).__name__}' object cannot be interpreted as an integer") from None
    return index(value)


def _qid(arg):
    try:
        index = type(arg).__index__
    except AttributeError:
        raise TypeError(f'queue ID must be an int, got {type(arg).__name__}') from None
    value = index(arg)
    if value > _INT64_MAX:
        raise OverflowError(f'max queue ID is {_INT64_MAX}, got {arg!r}')
    if value < 0:
        raise ValueError(f'queue ID must be a non-negative int, got {arg!r}')
    return value


def _ensure_highlevel():
    import concurrent.interpreters._queues


def _raise(code, qid):
    if code == _NOT_FOUND:
        raise QueueNotFoundError(f'queue {qid} not found')
    if code == _EMPTY:
        if _state['empty'] is None:
            _ensure_highlevel()
        cls = _state['empty']
        raise cls(f'queue {qid} is empty')
    if code == _FULL:
        if _state['full'] is None:
            _ensure_highlevel()
        cls = _state['full']
        raise cls(f'queue {qid} is full')
    if code == _NEVER_BOUND:
        raise QueueError(f'queue {qid} never bound')
    raise ValueError(f'unsupported error code {code}')


def _resolve_unbound(arg, default):
    if arg < 0:
        return default
    if arg in (1, 2, 3):
        return arg
    raise ValueError(f'unsupported unboundop {arg}')


def _resolve_fallback(arg, default):
    if arg < 0:
        return default
    if arg in (0, 1):
        return arg
    raise ValueError(f'unsupported fallback {arg}')


def _info(qid):
    info = _q_info(qid)
    if info is None:
        _raise(_NOT_FOUND, qid)
    return info


def create(maxsize, unboundop=-1, fallback=-1):
    maxsize = _index(maxsize)
    unbound = _resolve_unbound(_index(unboundop), 3)
    fb = _resolve_fallback(_index(fallback), 1)
    return _q_create(maxsize, unbound, fb)


def destroy(qid):
    qid = _qid(qid)
    code = _q_destroy(qid)
    if code:
        _raise(code, qid)


def list_all():
    return _q_list()


def put(qid, obj, unboundop=-1, fallback=-1):
    qid = _qid(qid)
    unboundop = _index(unboundop)
    fallback = _index(fallback)
    defaults = (-1, -1)
    if unboundop < 0 or fallback < 0:
        info = _info(qid)
        defaults = (info[2], info[3])
    op = _resolve_unbound(unboundop, defaults[0])
    fb = _resolve_fallback(fallback, defaults[1])
    _info(qid)
    item = _encode(obj, fb == 1)
    code = _q_put(qid, item, op)
    if code:
        _raise(code, qid)


def get(qid):
    qid = _qid(qid)
    reply = _q_get(qid)
    if type(reply) is int:
        _raise(reply, qid)
    item, op = reply
    if item is None:
        return (None, op)
    return (_decode(item), None)


def bind(qid):
    qid = _qid(qid)
    code = _q_bind(qid)
    if code:
        _raise(code, qid)


def release(qid):
    qid = _qid(qid)
    code = _q_release(qid)
    if code:
        _raise(code, qid)


def get_maxsize(qid):
    return _info(_qid(qid))[0]


def get_queue_defaults(qid):
    info = _info(_qid(qid))
    return (info[2], info[3])


def is_full(qid):
    maxsize, count, _, _ = _info(_qid(qid))
    return maxsize > 0 and count == maxsize


def get_count(qid):
    return _info(_qid(qid))[1]


def _encode_queue(queue):
    qid = _qid(queue._id)
    code = _q_bind(qid)
    if code:
        _raise(code, qid)
    return qid


def _decode_queue(qid):
    cls = _state['queuetype']
    if cls is None:
        _ensure_highlevel()
        cls = _state['queuetype']
    try:
        return cls(qid)
    finally:
        _q_release(qid)


def _register_heap_types(queuetype, emptyerror, fullerror):
    if not isinstance(queuetype, type):
        raise TypeError(
            "_register_heap_types() argument 'queuetype' must be type, "
            f"not {type(queuetype).__name__}")
    if not (isinstance(emptyerror, type) and issubclass(emptyerror, BaseException)):
        raise TypeError("expected an exception type for 'emptyerror'")
    if not (isinstance(fullerror, type) and issubclass(fullerror, BaseException)):
        raise TypeError("expected an exception type for 'fullerror'")
    old = _state['queuetype']
    if old is not None:
        _xi['_registered'].pop(old, None)
    _xi['_registered'][queuetype] = ('queue', _encode_queue)
    _state['queuetype'] = queuetype
    _state['empty'] = emptyerror
    _state['full'] = fullerror


_xi['_decoders']['queue'] = _decode_queue
"#;

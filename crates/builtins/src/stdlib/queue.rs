//! The native `_queue` module: `SimpleQueue` and `Empty`, as in `CPython` 3.14's
//! `Modules/_queuemodule.c`.
//!
//! Items live in a list field consumed from a head index (compacted as the head
//! advances), so the collector traces them like any list. A blocking `get` on an empty queue
//! parks on the queue with the GIL released until a `put` wakes it or its timeout passes
//! (then `Empty`); on the main thread a signal runs its Python handler meanwhile (ADR 0088).

use std::time::{Duration, Instant};

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Fields, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, call,
    dict, instance, int, intern, list, number, string, tuple,
};
use vm::gil::Wait;
use vm::{TypeKey, VmThread};

use super::json::{Bound, missing};

pub mod port;

/// Registry identity of `_queue.SimpleQueue`.
pub static SIMPLE_QUEUE_TYPE: TypeKey = TypeKey::new("_queue.SimpleQueue");
/// Registry identity of `_queue.Empty`.
pub static EMPTY_TYPE: TypeKey = TypeKey::new("_queue.Empty");

const ITEMS: usize = 0;
const HEAD: usize = 1;
/// The capacity CPython's ring buffer would have, which `__sizeof__` reports.
const CAPACITY: usize = 2;
/// How many threads are parked on the queue, so that a `put` nobody waits for wakes nobody.
const WAITERS: usize = 3;
/// CPython's `INITIAL_RING_BUF_CAPACITY`.
const INITIAL_CAPACITY: usize = 8;
/// `sizeof(simplequeueobject)` on 64-bit hosts.
const BASIC_SIZE: usize = 72;
/// The consumed prefix is dropped once it is this long and at least half the list.
const COMPACT_AFTER: usize = 64;

/// The queue's fields, found once per operation.
fn state(rt: &Rt, this: Value) -> Fields {
    rt.fields(this).expect("SimpleQueue instance")
}

fn items(state: Fields) -> Gc<list::List> {
    Gc::<list::List>::downcast(state.get(ITEMS)).expect("SimpleQueue storage")
}

/// The counter in field `index`.
fn counter(state: Fields, index: usize) -> usize {
    state.get(index).as_int() as usize
}

fn set_counter(rt: &Rt, state: Fields, index: usize, value: usize) {
    state.set(
        rt,
        index,
        Value::int(value as i64).expect("queue counter"),
    );
}

/// Raises `_queue.Empty()`.
fn empty_error(rt: &mut Rt) -> objects::Raised {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let class = unsafe { VmThread::from_rt(rt) }
        .registered_type(&EMPTY_TYPE)
        .expect("_queue initialized")
        .value(rt);
    match rt.call(class, &[]) {
        Ok(instance) => rt.raise_value(instance),
        Err(raised) => raised,
    }
}

fn simple_queue_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("__new__ class");
    let keywords = Gc::<tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len);
    // Clinic rejects arguments unless a subclass overrides __init__ to accept them.
    let object_init = rt.ty(BuiltinType::Object).slot(Slot::Init);
    if class.slot(Slot::Init) == object_init {
        if args.len() > keywords {
            return Err(rt.raise(
                Exc::TypeError,
                "SimpleQueue() takes no positional arguments",
            ));
        }
        if keywords != 0 {
            return Err(rt.raise(Exc::TypeError, "SimpleQueue() takes no keyword arguments"));
        }
    }
    let queue = instance::new(rt, class)?;
    let storage = list::from_slice(rt, &[])?;
    let state = state(rt, queue);
    state.set(rt, ITEMS, storage);
    set_counter(rt, state, HEAD, 0);
    set_counter(rt, state, CAPACITY, INITIAL_CAPACITY);
    set_counter(rt, state, WAITERS, 0);
    Ok(queue)
}

fn enqueue(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let state = state(rt, this);
    let storage = items(state);
    // A full ring buffer doubles before the item is stored.
    let capacity = counter(state, CAPACITY);
    if list::len(storage) - counter(state, HEAD) == capacity {
        set_counter(rt, state, CAPACITY, capacity * 2);
    }
    list::append(rt, storage, item)?;
    if counter(state, WAITERS) != 0 {
        // SAFETY: native functions run only in a VmThread, whose Rt is its first field.
        unsafe { VmThread::from_rt(rt) }.unpark_one(this.addr());
    }
    Ok(Value::NONE)
}

/// The trace bodies (`MethodDef::with_trace`) of `put(item)` and `get()`: storing an item and
/// removing one run no Python. A `get` that finds the queue empty has to wait or to raise
/// `Empty`, which it leaves to the interpreter.
fn trace_put(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[item] = args else {
        return None;
    };
    names.is_none().then(|| enqueue(rt, this, item))
}
fn trace_get(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    if !args.is_empty() || !names.is_none() {
        return None;
    }
    dequeue(rt, this).transpose()
}

/// Whether a call passed no keyword arguments.
fn no_keywords(kwnames: Value) -> bool {
    Gc::<tuple::Tuple>::downcast(kwnames).is_none_or(|names| tuple::len(names) == 0)
}

fn put(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "put";
    if let [item] = args
        && no_keywords(kwnames)
    {
        return enqueue(rt, this, *item);
    }
    let bound = Bound::new(rt, NAME, ["item", "block", "timeout"], args, kwnames)?;
    let [item, block, _timeout] = bound.values;
    if item.is_missing() {
        return Err(missing(rt, NAME, "item", 0));
    }
    bound.finish(rt, NAME)?;
    if !block.is_missing() {
        number::truthy(rt, block)?;
    }
    enqueue(rt, this, item)
}

fn put_nowait(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "put_nowait";
    let bound = Bound::new(rt, NAME, ["item"], args, kwnames)?;
    let [item] = bound.values;
    if item.is_missing() {
        return Err(missing(rt, NAME, "item", 0));
    }
    bound.finish(rt, NAME)?;
    enqueue(rt, this, item)
}

/// Removes the oldest item, if any.
fn dequeue(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let state = state(rt, this);
    let storage = items(state);
    let start = counter(state, HEAD);
    let Some(item) = list::item_at(storage, start) else {
        return Ok(None);
    };
    let length = list::len(storage);
    // A ring buffer under a quarter full halves (not below the initial size) first.
    let capacity = counter(state, CAPACITY);
    if capacity > INITIAL_CAPACITY && length - start < capacity / 4 {
        set_counter(rt, state, CAPACITY, capacity / 2);
    }
    let next = start + 1;
    if next == length && length <= COMPACT_AFTER {
        // Drained: reuse the (small) storage, so alternating `put`/`get` allocates nothing.
        list::truncate(storage, 0);
        if start != 0 {
            set_counter(rt, state, HEAD, 0);
        }
        return Ok(Some(item));
    }
    // SAFETY: `start` is below the length `item_at` read, and nothing has run since.
    unsafe { list::set_item_unchecked(rt, storage, start, Value::NONE) };
    if next == length {
        let fresh = list::from_slice(rt, &[])?;
        state.set(rt, ITEMS, fresh);
        set_counter(rt, state, HEAD, 0);
    } else if next >= COMPACT_AFTER && next * 2 >= length {
        let from = Value::int(next as i64).expect("queue index");
        let rest = list::get_slice(rt, storage, from, Value::NONE, Value::NONE)?;
        state.set(rt, ITEMS, rest);
        set_counter(rt, state, HEAD, 0);
    } else {
        set_counter(rt, state, HEAD, next);
    }
    Ok(Some(item))
}

/// `_PyTime_FromSecondsObject(timeout, _PyTime_ROUND_CEILING)` as nanoseconds.
fn timeout_nanoseconds(rt: &mut Rt, value: Value) -> PyResult<i64> {
    super::time::object_to_ns(rt, value, 1_000_000_000, super::time::Round::Ceiling)
}

fn get(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    const NAME: &str = "get";
    if args.is_empty() && no_keywords(kwnames) {
        return take(rt, this, true, Value::NONE);
    }
    let bound = Bound::new(rt, NAME, ["block", "timeout"], args, kwnames)?;
    bound.finish(rt, NAME)?;
    let [block, timeout] = bound.values;
    let block = block.is_missing() || number::truthy(rt, block)?;
    let timeout = if timeout.is_missing() {
        Value::NONE
    } else {
        timeout
    };
    take(rt, this, block, timeout)
}

fn get_nowait(rt: &mut Rt, this: Value) -> PyResult<Value> {
    take(rt, this, false, Value::NONE)
}

/// `_queue_SimpleQueue_get_impl`.
fn take(rt: &mut Rt, this: Value, block: bool, timeout: Value) -> PyResult<Value> {
    let deadline = if block && !timeout.is_none() {
        let nanoseconds = timeout_nanoseconds(rt, timeout)?;
        if nanoseconds < 0 {
            return Err(rt.raise(Exc::ValueError, "'timeout' must be a non-negative number"));
        }
        Some(Instant::now() + Duration::from_nanos(nanoseconds as u64))
    } else {
        None
    };
    let mut waited = false;
    loop {
        if let Some(item) = dequeue(rt, this)? {
            if waited {
                super::thread::after_wait(rt)?;
            }
            return Ok(item);
        }
        if !block || deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(empty_error(rt));
        }
        let waiting = state(rt, this);
        set_counter(rt, waiting, WAITERS, counter(waiting, WAITERS) + 1);
        // SAFETY: native functions run only in a VmThread, whose Rt is its first field.
        let vm = unsafe { VmThread::from_rt(rt) };
        let outcome = vm.park(Some(this.addr()), deadline);
        let waiting = state(&vm.rt, this);
        set_counter(&vm.rt, waiting, WAITERS, counter(waiting, WAITERS) - 1);
        #[cfg(target_os = "emscripten")]
        if outcome == Wait::Unavailable {
            return Err(vm.rt.raise(Exc::RuntimeError, "cannot block on an empty queue"));
        }
        if outcome == Wait::Interrupted
            && let Err(raised) = vm.service_poll()
        {
            // The wake-up this getter may have consumed goes to the next one.
            vm.unpark_one(this.addr());
            return Err(raised);
        }
        waited = true;
    }
}

fn empty(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = state(rt, this);
    Ok(Value::from_bool(
        counter(state, HEAD) >= list::len(items(state)),
    ))
}

fn qsize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = state(rt, this);
    let size = list::len(items(state)) - counter(state, HEAD);
    int::from_i64(rt, size as i64)
}

fn sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let size = BASIC_SIZE + counter(state(rt, this), CAPACITY) * size_of::<usize>();
    int::from_i64(rt, size as i64)
}

fn class_getitem(rt: &mut Rt, class: Value, argument: Value) -> PyResult<Value> {
    crate::generics::alias(rt, class, argument)
}

static SIMPLE_QUEUE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(simple_queue_new)),
    MethodDef::method("empty", NativeFn::NoArgs(empty)).with_doc(
        "empty($self, /)\n--\n\nReturn True if the queue is empty, False otherwise (not reliable!).",
    ),
    MethodDef::method("get", NativeFn::Keywords(get)).with_trace(trace_get).with_doc(
        "get($self, /, block=True, timeout=None)\n--\n\nRemove and return an item from the queue.\n\nIf optional args 'block' is true and 'timeout' is None (the\ndefault), block if necessary until an item is available.  If\n'timeout' is a non-negative number, it blocks at most 'timeout'\nseconds and raises the Empty exception if no item was available\nwithin that time.\nOtherwise ('block' is false), return an item if one is immediately\navailable, else raise the Empty exception ('timeout' is ignored\nin that case).",
    ),
    MethodDef::method("get_nowait", NativeFn::NoArgs(get_nowait)).with_doc(
        "get_nowait($self, /)\n--\n\nRemove and return an item from the queue without blocking.\n\nOnly get an item if one is immediately available. Otherwise\nraise the Empty exception.",
    ),
    MethodDef::method("put", NativeFn::Keywords(put)).with_trace(trace_put).with_doc(
        "put($self, /, item, block=True, timeout=None)\n--\n\nPut the item on the queue.\n\nThe optional 'block' and 'timeout' arguments are ignored, as this\nmethod never blocks.  They are provided for compatibility with the\nQueue class.",
    ),
    MethodDef::method("put_nowait", NativeFn::Keywords(put_nowait)).with_doc(
        "put_nowait($self, /, item)\n--\n\nPut an item into the queue without blocking.\n\nThis is exactly equivalent to `put(item)` and is only provided\nfor compatibility with the Queue class.",
    ),
    MethodDef::method("qsize", NativeFn::NoArgs(qsize)).with_doc(
        "qsize($self, /)\n--\n\nReturn the approximate size of the queue (not reliable!).",
    ),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof))
        .with_doc("__sizeof__($self, /)\n--\n\nReturns size in memory, in bytes."),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem))
        .with_doc("SimpleQueues are generic over the type of their contents"),
];

fn install_types(vm: &mut VmThread) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "SimpleQueue",
            module: "_queue",
            doc: Some("Simple, unbounded, reentrant FIFO queue."),
            layout: instance::layout(4),
            flags: TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
            methods: SIMPLE_QUEUE_METHODS,
        },
        &[],
    )?;
    vm.register_type(&SIMPLE_QUEUE_TYPE, ty);
    // PyErr_NewExceptionWithDoc("_queue.Empty", doc, NULL, NULL): a heap Exception subclass.
    let exception = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[exception])?;
    let namespace = dict::new(&mut vm.rt)?;
    let entries = Gc::<dict::Dict>::downcast(namespace).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__module__")?;
    let module_name = intern::intern_static(&mut vm.rt, "_queue")?;
    dict::setitem(&mut vm.rt, entries, key, module_name)?;
    let key = intern::intern_static(&mut vm.rt, "__doc__")?;
    let doc = string::from_str(
        &mut vm.rt,
        "Exception raised by Queue.get(block=0)/get_nowait().",
    )?;
    dict::setitem(&mut vm.rt, entries, key, doc)?;
    let name = intern::intern_static(&mut vm.rt, "Empty")?;
    let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    let error = call::call(
        &mut vm.rt,
        metaclass,
        &[name, bases, namespace],
        Value::NONE,
    )?;
    vm.register_type(
        &EMPTY_TYPE,
        Gc::<Type>::downcast(error).expect("exception class"),
    );
    Ok(())
}

/// Creates `_queue`, the accelerator behind `queue.SimpleQueue` and `queue.Empty`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&SIMPLE_QUEUE_TYPE).is_none() {
        install_types(vm)?;
    }
    let module = crate::module::new(vm, "_queue")?;
    let doc = string::from_str(
        &mut vm.rt,
        "C implementation of the Python queue module.\nThis module is an implementation detail, please do not use it directly.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (name, key) in [("Empty", &EMPTY_TYPE), ("SimpleQueue", &SIMPLE_QUEUE_TYPE)] {
        let ty = vm.registered_type(key).expect("_queue type").value(&vm.rt);
        crate::module::add(vm, module, name, ty)?;
    }
    Ok(module)
}

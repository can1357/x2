//! Native `_tracemalloc` over the collector's allocation counters (ADR 0024).
//!
//! x2 records no per-allocation traceback: `_get_object_traceback` answers `None` and
//! `_get_traces` an empty list, so `tracemalloc.take_snapshot()` holds no traces (and the
//! `warnings` module keeps suggesting "Enable tracemalloc", as CPython does while tracing is
//! off). Tracing is a flag plus a baseline: `get_traced_memory()` reports the heap bytes
//! allocated and not yet freed since `start()` (the collector's `bytes_allocated -
//! bytes_collected`, plus the external bytes live objects own), and the peak of that figure as
//! observed by `get_traced_memory()`/`reset_peak()` calls; transient peaks between two calls
//! are not seen. Freed bytes are counted when a collection frees them, not at `del`.

use abi::Value;
use objects::{
    Exc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, instance, int, list, number, string, tuple,
    typeops,
};
use vm::{StateKey, TypeKey, VmThread};

/// Registry identity of the private, rooted tracing state.
pub static TRACEMALLOC_STATE_TYPE: TypeKey = TypeKey::new("_tracemalloc._State");
/// The interpreter's tracing state: survives a re-import of the module, as CPython's does.
pub static TRACEMALLOC_STATE: StateKey = StateKey::new("_tracemalloc");

/// State fields: tracing (bool), traceback limit, baseline and peak (ints).
const TRACING: usize = 0;
const LIMIT: usize = 1;
const BASELINE: usize = 2;
const PEAK: usize = 3;
const FIELDS: u16 = 4;

/// CPython's `MAX_NFRAME`.
const MAX_NFRAME: i64 = 65535;

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: native module entry points receive their VmThread's runtime.
    unsafe { VmThread::from_rt(rt) }
}

fn state(rt: &mut Rt) -> Value {
    let state = vm(rt).state(&TRACEMALLOC_STATE);
    assert!(!state.is_unbound(), "_tracemalloc initialized");
    state
}

fn field(rt: &mut Rt, index: usize) -> Value {
    let state = state(rt);
    rt.fields(state).expect("tracemalloc state").get(index)
}

fn set(rt: &mut Rt, index: usize, value: Value) {
    let state = state(rt);
    rt.fields(state)
        .expect("tracemalloc state")
        .set(rt, index, value);
}

/// Heap bytes allocated and not yet freed, plus the external bytes live objects own.
fn heap_bytes(rt: &Rt) -> i64 {
    let stats = rt.heap().stats();
    let heap = stats.bytes_allocated.saturating_sub(stats.bytes_collected);
    let total = heap.saturating_add(stats.external_bytes as u64);
    i64::try_from(total).unwrap_or(i64::MAX)
}

const fn small(value: i64) -> Value {
    Value::int(value).expect("byte counts fit an immediate int")
}

fn tracing(rt: &mut Rt) -> bool {
    field(rt, TRACING) == Value::TRUE
}

/// The traced bytes now, and the peak updated with them.
fn traced(rt: &mut Rt) -> (i64, i64) {
    let baseline = field(rt, BASELINE).as_int();
    let current = (heap_bytes(rt) - baseline).max(0);
    let peak = field(rt, PEAK).as_int().max(current);
    set(rt, PEAK, small(peak));
    (current, peak)
}

fn is_tracing(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    Ok(Value::from_bool(tracing(rt)))
}

fn start(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let limit = match args.first() {
        Some(&value) => {
            let value = number::index(rt, value)?;
            let Some(limit) = int::to_i64(value).filter(|&n| i32::try_from(n).is_ok()) else {
                return Err(rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C int",
                ));
            };
            if !(1..=MAX_NFRAME).contains(&limit) {
                return Err(rt.raise(
                    Exc::ValueError,
                    "the number of frames must be in range [1; 65535]",
                ));
            }
            limit
        }
        None => 1,
    };
    set(rt, LIMIT, small(limit));
    if !tracing(rt) {
        let baseline = heap_bytes(rt);
        set(rt, BASELINE, small(baseline));
        set(rt, PEAK, small(0));
        set(rt, TRACING, Value::TRUE);
    }
    Ok(Value::NONE)
}

fn stop(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    set(rt, TRACING, Value::FALSE);
    set(rt, BASELINE, small(0));
    set(rt, PEAK, small(0));
    Ok(Value::NONE)
}

fn clear_traces(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    if tracing(rt) {
        let baseline = heap_bytes(rt);
        set(rt, BASELINE, small(baseline));
        set(rt, PEAK, small(0));
    }
    Ok(Value::NONE)
}

fn get_traceback_limit(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    Ok(field(rt, LIMIT))
}

fn get_traced_memory(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let (current, peak) = if tracing(rt) { traced(rt) } else { (0, 0) };
    tuple::from_slice(rt, &[small(current), small(peak)])
}

fn reset_peak(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    if tracing(rt) {
        let (current, _) = traced(rt);
        set(rt, PEAK, small(current));
    }
    Ok(Value::NONE)
}

const fn get_tracemalloc_memory(_rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // No trace tables exist: the state is four words of an ordinary object.
    Ok(small(0))
}

const fn get_object_traceback(_rt: &mut Rt, _module: Value, _object: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

fn get_traces(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    list::from_slice(rt, &[])
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("is_tracing", NativeFn::NoArgs(is_tracing))
        .with_doc("Return True if the tracemalloc module is tracing Python memory allocations."),
    MethodDef::method(
        "start",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: start,
        },
    )
    .with_doc(
        "Start tracing Python memory allocations.\n\nAlso set the maximum number of frames \
         stored in the traceback of a\ntrace to nframe.",
    ),
    MethodDef::method("stop", NativeFn::NoArgs(stop)).with_doc(
        "Stop tracing Python memory allocations.\n\nAlso clear traces of memory blocks \
         allocated by Python.",
    ),
    MethodDef::method("clear_traces", NativeFn::NoArgs(clear_traces))
        .with_doc("Clear traces of memory blocks allocated by Python."),
    MethodDef::method("get_traceback_limit", NativeFn::NoArgs(get_traceback_limit)).with_doc(
        "Get the maximum number of frames stored in the traceback of a trace.\n\nBy default, \
         a trace of an allocated memory block only stores\nthe most recent frame: the limit \
         is 1.",
    ),
    MethodDef::method("get_traced_memory", NativeFn::NoArgs(get_traced_memory)).with_doc(
        "Get the current size and peak size of memory blocks traced by tracemalloc.\n\n\
         Returns a tuple: (current: int, peak: int).",
    ),
    MethodDef::method("reset_peak", NativeFn::NoArgs(reset_peak)).with_doc(
        "Set the peak size of memory blocks traced by tracemalloc to the current size.\n\n\
         Do nothing if the tracemalloc module is not tracing memory allocations.",
    ),
    MethodDef::method(
        "get_tracemalloc_memory",
        NativeFn::NoArgs(get_tracemalloc_memory),
    )
    .with_doc(
        "Get the memory usage in bytes of the tracemalloc module.\n\nThis memory is used \
             internally to trace memory allocations.",
    ),
    MethodDef::method(
        "_get_object_traceback",
        NativeFn::OneArg(get_object_traceback),
    )
    .with_doc(
        "Get the traceback where the Python object obj was allocated.\n\nReturn a tuple of \
         (filename: str, lineno: int) tuples.\nReturn None if the tracemalloc module is \
         disabled or did not\ntrace the allocation of the object.",
    ),
    MethodDef::method("_get_traces", NativeFn::NoArgs(get_traces)).with_doc(
        "Get traces of all memory blocks allocated by Python.\n\nReturn a list of (size: int, \
         traceback: tuple) tuples.\ntraceback is a tuple of (filename: str, lineno: int) \
         tuples.\n\nReturn an empty list if the tracemalloc module is disabled.",
    ),
];

fn install_state(vm: &mut VmThread) -> PyResult<()> {
    if !vm.state(&TRACEMALLOC_STATE).is_unbound() {
        return Ok(());
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "_State",
            module: "_tracemalloc",
            doc: None,
            layout: instance::layout(FIELDS),
            flags: TypeFlags::default(),
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&TRACEMALLOC_STATE_TYPE, ty);
    let state = instance::new(&mut vm.rt, ty)?;
    let fields = vm.rt.fields(state).expect("tracemalloc state");
    fields.set(&vm.rt, TRACING, Value::FALSE);
    fields.set(&vm.rt, LIMIT, small(1));
    fields.set(&vm.rt, BASELINE, small(0));
    fields.set(&vm.rt, PEAK, small(0));
    vm.set_state(&TRACEMALLOC_STATE, state);
    Ok(())
}

/// Creates the native `_tracemalloc` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    install_state(vm)?;
    let module = crate::module::new(vm, "_tracemalloc")?;
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    let doc = string::from_str(
        &mut vm.rt,
        "Debug module to trace memory blocks allocated by Python.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

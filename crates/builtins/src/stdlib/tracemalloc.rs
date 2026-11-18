//! Native `_tracemalloc` over `vm::tracemalloc` (ADR 0024).
//!
//! While tracing, every heap allocation records its size and the traceback of the Python
//! frames (at most `start(nframe)` frames); the sweep drops the traces of the objects it
//! frees. `take_snapshot()` sees those traces, `get_object_traceback()` the one of an object,
//! `get_traced_memory()` the exact current and peak of the traced bytes. Memory counts as freed
//! when a collection frees it, not at `del`.

use abi::Value;
use objects::{
    Exc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, instance, int, list, number, string, tuple,
    typeops,
};
use vm::tracemalloc::{self as traces, Traceback};
use vm::{StateKey, TypeKey, VmThread};

/// Registry identity of the private, rooted configuration.
pub static TRACEMALLOC_STATE_TYPE: TypeKey = TypeKey::new("_tracemalloc._State");
/// The interpreter's configuration: survives a re-import of the module, as CPython's does.
pub static TRACEMALLOC_STATE: StateKey = StateKey::new("_tracemalloc");

/// State field: the traceback limit (an int).
const LIMIT: usize = 0;
const FIELDS: u16 = 1;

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

/// A byte count as an int.
fn count(rt: &mut Rt, value: usize) -> PyResult<Value> {
    int::from_i64(rt, i64::try_from(value).unwrap_or(i64::MAX))
}

fn is_tracing(_rt: &mut Rt, _module: Value) -> PyResult<Value> {
    Ok(Value::from_bool(traces::is_tracing()))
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
    set(
        rt,
        LIMIT,
        Value::int(limit).expect("a frame limit is a small int"),
    );
    traces::start(rt, usize::try_from(limit).expect("a positive frame limit"));
    Ok(Value::NONE)
}

fn stop(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    traces::stop(rt);
    Ok(Value::NONE)
}

fn clear_traces(_rt: &mut Rt, _module: Value) -> PyResult<Value> {
    traces::clear_traces();
    Ok(Value::NONE)
}

fn get_traceback_limit(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    Ok(field(rt, LIMIT))
}

fn get_traced_memory(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let (current, peak) = traces::traced_memory();
    let current = count(rt, current)?;
    let peak = count(rt, peak)?;
    tuple::from_slice(rt, &[current, peak])
}

fn reset_peak(_rt: &mut Rt, _module: Value) -> PyResult<Value> {
    traces::reset_peak();
    Ok(Value::NONE)
}

fn get_tracemalloc_memory(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    count(rt, traces::memory_usage())
}

/// A traceback as `_tracemalloc` reports it: `((filename, lineno), ...)`, innermost first.
fn traceback_tuple(rt: &mut Rt, traceback: &Traceback) -> PyResult<Value> {
    let empty = rt.consts.empty_tuple;
    let frames = list::from_slice(rt, &[])?;
    let frames_list = objects::Gc::<list::List>::exact(frames).expect("a fresh list");
    for frame in &traceback.frames {
        let filename = string::from_str(rt, &frame.filename)?;
        let line = Value::int(i64::from(frame.line)).expect("a line is a small int");
        let pair = tuple::from_slice(rt, &[filename, line])?;
        list::append(rt, frames_list, pair)?;
    }
    if traceback.frames.is_empty() {
        return Ok(empty);
    }
    let items: Vec<Value> = (0..list::len(frames_list))
        .map(|index| list::item_at(frames_list, index).expect("a frame"))
        .collect();
    let result = tuple::from_slice(rt, &items);
    // `frames` keeps the pairs alive until the tuple holds them.
    core::hint::black_box(frames);
    result
}

fn get_object_traceback(rt: &mut Rt, _module: Value, object: Value) -> PyResult<Value> {
    match traces::object_traceback(object) {
        Some(traceback) => traceback_tuple(rt, &traceback),
        None => Ok(Value::NONE),
    }
}

fn get_traces(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let result_list = objects::Gc::<list::List>::exact(result).expect("a fresh list");
    for (domain, size, traceback) in traces::traces() {
        let frames = traceback_tuple(rt, &traceback)?;
        let domain = int::from_i64(rt, i64::from(domain))?;
        let size = count(rt, size)?;
        let total = count(rt, traceback.total)?;
        let trace = tuple::from_slice(rt, &[domain, size, frames, total])?;
        list::append(rt, result_list, trace)?;
    }
    Ok(result)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("is_tracing", NativeFn::NoArgs(is_tracing)),
    MethodDef::method(
        "start",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: start,
        },
    ),
    MethodDef::method("stop", NativeFn::NoArgs(stop)),
    MethodDef::method("clear_traces", NativeFn::NoArgs(clear_traces)),
    MethodDef::method("get_traceback_limit", NativeFn::NoArgs(get_traceback_limit)),
    MethodDef::method("get_traced_memory", NativeFn::NoArgs(get_traced_memory)),
    MethodDef::method("reset_peak", NativeFn::NoArgs(reset_peak)),
    MethodDef::method(
        "get_tracemalloc_memory",
        NativeFn::NoArgs(get_tracemalloc_memory),
    ),
    MethodDef::method(
        "_get_object_traceback",
        NativeFn::OneArg(get_object_traceback),
    ),
    MethodDef::method("_get_traces", NativeFn::NoArgs(get_traces)),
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
    fields.set(&vm.rt, LIMIT, Value::int(1).expect("small int"));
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

//! Python's collector interface over x2's young/old generational tracing heap.
//!
//! Generation zero collects young objects; one and two request a full major
//! collection. Statistics expose minors at index zero and majors at index two;
//! the middle-generation entry is empty. Counts report nursery allocations and
//! minors since the last major. Collector queues run before explicit collect
//! returns, with weak callbacks before finalizers.
//! Freeze makes allocated objects permanent roots until unfreeze. Explicit
//! collections notify callbacks immediately. Automatic completed collections
//! notify at the next safe point in separate minor/major batches; marking slices
//! do not notify. Each batch reports its generation's summed reclaimed objects,
//! `candidates` (objects examined: the young objects a minor freed or promoted, every
//! object a major swept) and `duration` (seconds spent in those collections, marking
//! slices included for majors), as `get_stats()` does cumulatively.
//! Every debug flag is accepted. `DEBUG_STATS` prints CPython's summary lines.
//! `DEBUG_SAVEALL` makes explicit full collections append the cyclic garbage they count to
//! `gc.garbage` instead of freeing it (automatic collections ignore it); with it,
//! `DEBUG_COLLECTABLE` prints `gc: collectable <type address>` for each saved object, and
//! without it prints nothing. `DEBUG_UNCOLLECTABLE` never prints: this collector has no
//! uncollectable garbage. See `docs/adr` (`DEBUG_SAVEALL`).
//! Diagnostic traversal includes immediates in lists, tuples, dicts and instance
//! fields; other families report only heap references, as their GC tracers do.

mod runtime;

use runtime::Counters;

use abi::{RootRange, Value};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, call, dict, instance,
    int, intern, list, number, string, tuple, typeops,
};
use std::collections::HashSet;
use vm::{StateKey, TypeKey, VmThread};

/// Registry identity of the private, rooted collector control state.
pub static GC_STATE_TYPE: TypeKey = TypeKey::new("gc._State");
/// Rooted, interpreter-local collector controls and deferred-notification counters.
pub static GC_STATE: StateKey = StateKey::new("gc");

const DEFAULT_THRESHOLD0: i32 = 2000;
const THRESHOLD0: usize = 0;
const THRESHOLD1: usize = 1;
const THRESHOLD2: usize = 2;
const DEBUG: usize = 3;
const GARBAGE: usize = 4;
const CALLBACKS: usize = 5;
const COLLECTING: usize = 6;

/// `gc.DEBUG_COLLECTABLE`: print each object an explicit collection saves.
const DEBUG_COLLECTABLE: i64 = 2;
/// `gc.DEBUG_SAVEALL`: explicit collections append their cyclic garbage to `gc.garbage`.
const DEBUG_SAVEALL: i64 = 32;

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: native module entry points receive their VmThread's runtime.
    unsafe { VmThread::from_rt(rt) }
}

fn state(rt: &mut Rt) -> PyResult<Value> {
    let state = vm(rt).state(&GC_STATE);
    assert!(!state.is_unbound(), "gc initialized");
    Ok(state)
}

fn field(rt: &Rt, state: Value, index: usize) -> Value {
    rt.fields(state).expect("gc state").get(index)
}

fn set(rt: &Rt, state: Value, index: usize, value: Value) {
    rt.fields(state).expect("gc state").set(rt, index, value);
}

const fn boolean(value: bool) -> Value {
    if value { Value::TRUE } else { Value::FALSE }
}

fn rooted_list(rt: &mut Rt, values: &[Value]) -> PyResult<Value> {
    let mut roots = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: values does not move or resize until the range is unlinked.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = list::from_slice(rt, values);
    // SAFETY: linked above, including on an allocation error.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

fn enable(rt: &mut Rt, _: Value) -> PyResult<Value> {
    runtime::set_enabled(rt, true);
    // Callbacks queued while collection was disabled run at the next poll.
    rt.th.request_poll(abi::Thread::POLL_WEAKREF);
    Ok(Value::NONE)
}

const fn disable(rt: &mut Rt, _: Value) -> PyResult<Value> {
    runtime::set_enabled(rt, false);
    Ok(Value::NONE)
}

const fn isenabled(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(boolean(runtime::enabled(rt)))
}

fn keyword_count(names: Value) -> usize {
    Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len)
}

fn generation_argument(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    default: Value,
) -> PyResult<Value> {
    let keywords = keyword_count(names);
    let positional = args.len() - keywords;
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at most 1 argument ({positional} given)"),
        ));
    }
    let mut generation = if positional == 1 { args[0] } else { default };
    if let Some(names) = Gc::<tuple::Tuple>::downcast(names) {
        for index in 0..keywords {
            let key = tuple::item(names, index);
            if !crate::module::name_is(key, "generation") {
                let key = Gc::<string::Str>::downcast(key).expect("keyword string");
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name}() got an unexpected keyword argument '{}'", *key),
                ));
            }
            if positional != 0 {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("argument for {name}() given by name ('generation') and position (1)"),
                ));
            }
            generation = args[positional + index];
        }
    }
    Ok(generation)
}

fn signed_c_int(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .filter(|value| i32::try_from(*value).is_ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

/// A callback's info dict: `generation`, `collected`, `uncollectable`, `candidates` and
/// `duration` (zeros for the `start` phase).
fn info(rt: &mut Rt, generation: i64, done: Counters) -> PyResult<Value> {
    let result = dict::new(rt)?;
    let mapping = Gc::<dict::Dict>::exact(result).expect("dict");
    for (name, count) in [
        ("generation", generation as u64),
        ("collected", done.collected),
        ("uncollectable", 0),
        ("candidates", done.candidates),
    ] {
        let key = intern::intern_static(rt, name)?;
        let value = int::from_i128(rt, i128::from(count))?;
        dict::setitem(rt, mapping, key, value)?;
    }
    let key = intern::intern_static(rt, "duration")?;
    dict::setitem(rt, mapping, key, Value::from_f64(done.duration))?;
    Ok(result)
}

fn notify(rt: &mut Rt, state: Value, phase: &'static str, info: Value) -> PyResult<()> {
    // CPython iterates the live list, so append/removal by a callback is observable.
    let callbacks = field(rt, state, CALLBACKS);
    let callbacks = Gc::<list::List>::downcast(callbacks).expect("gc callbacks list");
    let phase = intern::intern_static(rt, phase)?;
    let mut index = 0;
    while let Some(callback) = list::item_at(callbacks, index) {
        if call::call(rt, callback, &[phase, info], Value::NONE).is_err() {
            super::weakref::callback_error(rt, callback, "GC");
        }
        index += 1;
    }
    Ok(())
}

fn debug_stats(rt: &Rt, state: Value, generation: i64, collected: u64) {
    let debug = int::to_i64(field(rt, state, DEBUG)).expect("debug flags");
    if debug & 1 != 0 {
        eprintln!("gc: collecting generation {generation}...");
        eprintln!("gc: done, {collected} unreachable, 0 uncollectable");
    }
}

fn automatic_collection(vm: &mut VmThread, stats: &gc::HeapStats) {
    let state = vm.state(&GC_STATE);
    if state.is_unbound() || field(&vm.rt, state, COLLECTING) == Value::TRUE {
        return;
    }
    runtime::suppress_notifications(&mut vm.rt, true);
    set(&vm.rt, state, COLLECTING, Value::TRUE);
    let batches = runtime::completion_batches(vm, stats);
    let result = (|| {
        for (generation, done) in batches {
            if done.collections == 0 {
                continue;
            }
            let callbacks = Gc::<list::List>::downcast(field(&vm.rt, state, CALLBACKS))
                .expect("gc callbacks list");
            if list::len(callbacks) != 0 {
                // collection_finished records only completed collections. A major
                // contributes one completion after its final remark/sweep, not
                // one per marking slice. Coalesced generations remain separate.
                let start = info(&mut vm.rt, generation, Counters::EMPTY)?;
                notify(&mut vm.rt, state, "start", start)?;
                let stop = info(&mut vm.rt, generation, done)?;
                notify(&mut vm.rt, state, "stop", stop)?;
            }
            debug_stats(&vm.rt, state, generation, done.collected);
        }
        Ok::<(), objects::Raised>(())
    })();
    if result.is_err() {
        vm::traceback::write_unraisable_message(
            vm,
            Value::NONE,
            "Exception ignored while notifying GC callbacks",
        );
    }
    set(&vm.rt, state, COLLECTING, Value::FALSE);
    runtime::suppress_notifications(&mut vm.rt, false);
}

fn collect(rt: &mut Rt, module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let mut values = [module, names, Value::NONE, Value::NONE, Value::NONE];
    let mut arguments = RootRange::new(args.as_ptr(), args.len());
    let mut temporaries = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: both fixed storage ranges and their headers remain live and
    // unchanged in length until unlinked on every success/error path below.
    unsafe {
        rt.th.link_roots(&raw mut arguments);
        rt.th.link_roots(&raw mut temporaries);
    }
    let result = collect_rooted(rt, args, names, &mut values);
    // SAFETY: unlink in reverse order, with no allocation between the returned
    // result and its transfer back to the native caller.
    unsafe {
        rt.th.unlink_roots(&raw mut temporaries);
        rt.th.unlink_roots(&raw mut arguments);
    }
    result
}

fn collect_rooted(
    rt: &mut Rt,
    args: &[Value],
    names: Value,
    roots: &mut [Value; 5],
) -> PyResult<Value> {
    let argument = generation_argument(rt, "collect", args, names, Value::int(2).expect("two"))?;
    let generation = signed_c_int(rt, argument)?;
    if !(0..=2).contains(&generation) {
        return Err(rt.raise(Exc::ValueError, "invalid generation"));
    }
    let state = state(rt)?;
    roots[2] = state;
    if field(rt, state, COLLECTING) == Value::TRUE {
        return Ok(Value::int(0).expect("zero"));
    }
    runtime::suppress_notifications(rt, true);
    set(rt, state, COLLECTING, Value::TRUE);
    let result = (|| {
        roots[3] = info(rt, generation, Counters::EMPTY)?;
        notify(rt, state, "start", roots[3])?;
        // The heap may exclude every native frame below the interpreter driver:
        // no needed Value is held only in our Rust locals or returned helpers.
        // Arguments/keywords, module, state and callback info dictionaries are
        // explicitly rooted; the live callbacks list is traced through state.
        // The parsed generation and collection counters are plain integers.
        let debug = int::to_i64(field(rt, state, DEBUG)).expect("debug flags");
        let garbage = Gc::<list::List>::downcast(field(rt, state, GARBAGE))
            .filter(|_| debug & DEBUG_SAVEALL != 0);
        // The garbage list is rooted through the module state (`roots[2]`).
        let done = runtime::collect(rt, generation, garbage, debug & DEBUG_COLLECTABLE != 0)?;
        roots[4] = info(rt, generation, done)?;
        notify(rt, state, "stop", roots[4])?;
        debug_stats(rt, state, generation, done.collected);
        int::from_i128(rt, i128::from(done.collected))
    })();
    set(rt, state, COLLECTING, Value::FALSE);
    // Explicit collections were reported synchronously, including collections
    // caused by callbacks: baseline them before recording automatic events again.
    runtime::install(rt, automatic_collection);
    runtime::suppress_notifications(rt, false);
    result
}

fn get_count(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let (allocations, minors) = runtime::count(rt);
    let allocations = int::from_i128(rt, allocations as i128)?;
    let minors = int::from_i128(rt, i128::from(minors))?;
    tuple::from_slice(rt, &[allocations, minors, Value::int(0).expect("zero")])
}

fn get_threshold(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let state = state(rt)?;
    tuple::from_slice(
        rt,
        &[
            field(rt, state, THRESHOLD0),
            field(rt, state, THRESHOLD1),
            field(rt, state, THRESHOLD2),
        ],
    )
}

/// `PyArg_ParseTuple`'s `i` conversion, used by `gc.set_threshold`.
fn threshold_argument(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let value = number::index(rt, value)?;
    let value = int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })?;
    i32::try_from(value).map_err(|_| {
        let message = if value < 0 {
            "signed integer is less than minimum"
        } else {
            "signed integer is greater than maximum"
        };
        rt.raise(Exc::OverflowError, message)
    })
}

fn set_threshold(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if keyword_count(names) != 0 {
        return Err(rt.raise(Exc::TypeError, "set_threshold() takes no keyword arguments"));
    }
    if !(1..=3).contains(&args.len()) {
        return Err(rt.raise(Exc::TypeError, "gc.set_threshold requires 1 to 3 arguments"));
    }
    let mut thresholds = [0_i32; 3];
    for (destination, &argument) in thresholds.iter_mut().zip(args) {
        *destination = threshold_argument(rt, argument)?;
    }
    let state = state(rt)?;
    for (index, threshold) in thresholds.into_iter().take(args.len()).enumerate() {
        let value = Value::int(i64::from(threshold)).expect("C-int threshold");
        set(rt, state, index, value);
    }
    let old_scan = int::to_i64(field(rt, state, THRESHOLD1)).expect("C-int threshold");
    runtime::set_thresholds(rt, thresholds[0], old_scan.max(0) as u32);
    Ok(Value::NONE)
}

fn get_stats(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let stats = runtime::stats(rt);
    let result = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::exact(result).expect("list");
    for counters in stats {
        let entry = dict::new(rt)?;
        let mapping = Gc::<dict::Dict>::exact(entry).expect("dict");
        for (name, value) in [
            ("collections", counters.collections),
            ("collected", counters.collected),
            ("uncollectable", 0),
            ("candidates", counters.candidates),
        ] {
            let key = intern::intern_static(rt, name)?;
            let value = int::from_i128(rt, i128::from(value))?;
            dict::setitem(rt, mapping, key, value)?;
        }
        let key = intern::intern_static(rt, "duration")?;
        dict::setitem(rt, mapping, key, Value::from_f64(counters.duration))?;
        list::append(rt, output, entry)?;
    }
    Ok(result)
}

/// CPython's `Py_TPFLAGS_HEAPTYPE` bit of `tp_flags`.
const PY_TPFLAGS_HEAPTYPE: u64 = 1 << 9;

/// CPython's `_PyObject_IS_GC`: whether `value`'s type takes part in cycle collection at all
/// (atomic builtins such as int, float, complex, str and bytes do not).
fn gc_type(rt: &Rt, value: Value) -> bool {
    if objects::object_of(value).is_none() {
        return false;
    }
    let ty = rt.type_of(value);
    ty.has_flags(TypeFlags::HEAP_TYPE)
        || !matches!(
            ty.builtin.get(),
            Some(
                BuiltinType::Object
                    | BuiltinType::Int
                    | BuiltinType::Bool
                    | BuiltinType::Float
                    | BuiltinType::Complex
                    | BuiltinType::Str
                    | BuiltinType::Bytes
                    | BuiltinType::ByteArray
                    | BuiltinType::Range
                    | BuiltinType::Code
                    | BuiltinType::NoneType
                    | BuiltinType::NotImplementedType
                    | BuiltinType::Ellipsis,
            )
        )
}

fn tracked(rt: &Rt, value: Value) -> bool {
    if !gc_type(rt, value) {
        return false;
    }
    let ty = rt.type_of(value);
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        return true;
    }
    match ty.builtin.get() {
        // Heap types are tracked: classes, native types CPython creates with
        // `PyType_FromSpec` (`native_heap`), and C API types whose C flags have
        // `Py_TPFLAGS_HEAPTYPE` (`PyType_FromSpec`; x2 non-heap types, ADR 0072).
        Some(BuiltinType::Type) => Gc::<Type>::downcast(value).is_some_and(|ty| {
            ty.has_flags(TypeFlags::HEAP_TYPE)
                || ty.native_heap.get()
                || ty
                    .c_flags
                    .get()
                    .is_some_and(|bits| bits & PY_TPFLAGS_HEAPTYPE != 0)
        }),
        Some(BuiltinType::Tuple) => {
            Gc::<tuple::Tuple>::downcast(value).is_some_and(|tuple| tuple::len(tuple) != 0)
        }
        _ => true,
    }
}

fn is_tracked(rt: &mut Rt, _: Value, object: Value) -> PyResult<Value> {
    Ok(boolean(tracked(rt, object)))
}

fn is_finalized(_: &mut Rt, _: Value, object: Value) -> PyResult<Value> {
    Ok(boolean(runtime::is_finalized(object)))
}

fn get_objects(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let argument = generation_argument(rt, "get_objects", args, names, Value::NONE)?;
    let generation = if argument.is_none() {
        -1
    } else {
        if !rt.has_type_flags(argument, TypeFlags::INT_SUBCLASS) && !argument.is_int() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument should be integer or None, not '{}'",
                    rt.type_name(argument)
                ),
            ));
        }
        signed_c_int(rt, argument)?
    };
    if generation >= 3 {
        return Err(rt.raise(
            Exc::ValueError,
            "generation parameter must be less than the number of available generations (3)",
        ));
    }
    if generation < -1 {
        return Err(rt.raise(Exc::ValueError, "generation parameter cannot be negative"));
    }
    let mut objects = Vec::new();
    if generation != 1 {
        runtime::objects(rt, |object| {
            let selected = generation == -1
                || (generation == 0 && !runtime::is_old(object))
                || (generation == 2 && runtime::is_old(object));
            if selected && tracked(rt, object) && !runtime::is_frozen(rt, object) {
                objects.push(object);
            }
        });
    }
    rooted_list(rt, &objects)
}

fn get_referents(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut referents = Vec::new();
    for &value in args {
        // `gc_get_referents` skips objects whose type is not a GC type.
        if gc_type(rt, value) {
            runtime::referents(rt, value, |referent| referents.push(referent));
        }
    }
    rooted_list(rt, &referents)
}

fn get_referrers(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let wanted: HashSet<u128> = args.iter().map(|value| value.id()).collect();
    let mut objects = Vec::new();
    runtime::objects(rt, |value| {
        if !tracked(rt, value) {
            return;
        }
        let mut found = false;
        runtime::referents(rt, value, |referent| {
            found |= wanted.contains(&referent.id());
        });
        if found {
            objects.push(value);
        }
    });
    rooted_list(rt, &objects)
}

fn freeze(rt: &mut Rt, _: Value) -> PyResult<Value> {
    runtime::freeze(rt);
    Ok(Value::NONE)
}

fn unfreeze(rt: &mut Rt, _: Value) -> PyResult<Value> {
    runtime::unfreeze(rt);
    Ok(Value::NONE)
}

fn get_freeze_count(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let count = runtime::freeze_count(rt);
    int::from_i128(rt, count as i128)
}

fn set_debug(rt: &mut Rt, _: Value, flags: Value) -> PyResult<Value> {
    let flags = signed_c_int(rt, flags)?;
    let state = state(rt)?;
    let flags = int::from_i64(rt, flags)?;
    set(rt, state, DEBUG, flags);
    Ok(Value::NONE)
}

fn get_debug(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let state = state(rt)?;
    Ok(field(rt, state, DEBUG))
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("collect", NativeFn::Keywords(collect)),
    MethodDef::method("enable", NativeFn::NoArgs(enable)),
    MethodDef::method("disable", NativeFn::NoArgs(disable)),
    MethodDef::method("isenabled", NativeFn::NoArgs(isenabled)),
    MethodDef::method("get_count", NativeFn::NoArgs(get_count)),
    MethodDef::method("get_threshold", NativeFn::NoArgs(get_threshold)),
    MethodDef::method("set_threshold", NativeFn::Keywords(set_threshold)),
    MethodDef::method("get_stats", NativeFn::NoArgs(get_stats)),
    MethodDef::method("is_tracked", NativeFn::OneArg(is_tracked)),
    MethodDef::method("is_finalized", NativeFn::OneArg(is_finalized)),
    MethodDef::method("freeze", NativeFn::NoArgs(freeze)),
    MethodDef::method("unfreeze", NativeFn::NoArgs(unfreeze)),
    MethodDef::method("get_freeze_count", NativeFn::NoArgs(get_freeze_count)),
    MethodDef::method("get_objects", NativeFn::Keywords(get_objects)),
    MethodDef::method(
        "get_referents",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: get_referents,
        },
    ),
    MethodDef::method(
        "get_referrers",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: get_referrers,
        },
    ),
    MethodDef::method("set_debug", NativeFn::OneArg(set_debug)),
    MethodDef::method("get_debug", NativeFn::NoArgs(get_debug)),
];

/// Creates the collector module, including rooted mutable state and public lists.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "gc")?;
    // The collector's settings are the interpreter's (CPython's `interp->gc`): a re-import
    // of `gc` shares the thresholds, `garbage` and `callbacks` of the first one.
    let existing = vm.state(&GC_STATE);
    if !existing.is_unbound() {
        for (name, index) in [("garbage", GARBAGE), ("callbacks", CALLBACKS)] {
            let value = field(&vm.rt, existing, index);
            crate::module::add(vm, module, name, value)?;
        }
        return finish_module(vm, module);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "_State",
            module: "gc",
            doc: None,
            layout: instance::layout(7),
            flags: TypeFlags::default(),
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&GC_STATE_TYPE, ty);
    let state = instance::new(&mut vm.rt, ty)?;
    vm.set_state(&GC_STATE, state);
    // Expose CPython's defaults without changing the tracing heap's byte pacing.
    for (index, value) in [i64::from(DEFAULT_THRESHOLD0), 10, 10, 0]
        .into_iter()
        .enumerate()
    {
        set(
            &vm.rt,
            state,
            index,
            Value::int(value).expect("small state integer"),
        );
    }
    let garbage = list::from_slice(&mut vm.rt, &[])?;
    set(&vm.rt, state, GARBAGE, garbage);
    crate::module::add(vm, module, "garbage", garbage)?;
    let callbacks = list::from_slice(&mut vm.rt, &[])?;
    set(&vm.rt, state, CALLBACKS, callbacks);
    crate::module::add(vm, module, "callbacks", callbacks)?;
    set(&vm.rt, state, COLLECTING, Value::FALSE);
    runtime::install(&mut vm.rt, automatic_collection);
    finish_module(vm, module)
}

/// Adds the functions, constants and docstring of the `gc` module.
fn finish_module(vm: &mut VmThread, module: Value) -> PyResult<Value> {
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    for (name, value) in [
        ("DEBUG_STATS", 1),
        ("DEBUG_COLLECTABLE", 2),
        ("DEBUG_UNCOLLECTABLE", 4),
        ("DEBUG_SAVEALL", 32),
        ("DEBUG_LEAK", 38),
    ] {
        crate::module::add(vm, module, name, Value::int(value).expect("debug constant"))?;
    }
    let doc = string::from_str(
        &mut vm.rt,
        "Access to x2's generational tracing garbage collector.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

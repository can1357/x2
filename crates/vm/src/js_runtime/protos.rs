//! `Array.prototype`, `String.prototype`, `Object.prototype`, `Number.prototype` and
//! `Function.prototype`.
//!
//! Every method here takes the JS receiver as its first positional argument (`args[0]`):
//! `JS_LOAD_METHOD` hands these natives the receiver, and their tables mark them
//! ([`objects::MethodDef::js_receiver`], [`super::js_receivers`]) so that callers
//! (`Function.prototype.call`, `ToPrimitive`) do the same.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, Type, TypeFlags, descr, instance, typeops};

use super::array_props;
use super::callback::{Callback, JsOrder, Pure, Truthy};
use super::pure_call::{PureOp, pure_reduce};
use super::selfhosted::arrays::{self as callback_arrays, Window};
use super::native_entry::{V1, V2, V3, callback_sig, value_entry, value_sig};
use super::symbols::Matcher;
use super::regexp::{regexp_match, regexp_replace, regexp_search, regexp_split, is_regexp};
use super::ops_helpers::{
    MAX_ARRAY_LENGTH, function_text, get_prop, is_js_space, is_primitive, lookup_array_index as indexed_item,
    number_to_string as decimal_number_string, number_to_text, resize_list, same_value_zero, set_index,
    to_text, with_converted,
};
use super::{
    JS_ARRAY_PROTO_KEY, JS_FUNCTION_PROTO_KEY, JS_GENERATOR_PROTO_KEY, JS_NUMBER_PROTO_KEY,
    JS_OBJECT_PROTO_KEY, JS_STRING_PROTO_KEY, add_natives, arg, call_this, from_utf16, int_value,
    is_callable, js_receivers, js_strict_eq, js_to_number, js_to_string, js_truthy, new_str,
    number_value, range_error, registered, rust_text, type_error, type_rt, utf16_units, vm_of,
    TypeKey,
};
use crate::state::VmThread;

/// A prototype method `name` taking `this` plus any arguments.
const fn method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f })
}

/// Builds the prototype dicts and stores them in their state keys.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    for (key, defs) in [
        (&JS_OBJECT_PROTO_KEY, OBJECT_METHODS),
        (&JS_ARRAY_PROTO_KEY, ARRAY_METHODS),
        (&JS_STRING_PROTO_KEY, STRING_METHODS),
        (&JS_NUMBER_PROTO_KEY, NUMBER_METHODS),
        (&JS_FUNCTION_PROTO_KEY, FUNCTION_METHODS),
        (&JS_GENERATOR_PROTO_KEY, GENERATOR_METHODS),
    ] {
        let proto = dict::new(&mut vm.rt)?;
        let storage = Gc::<Dict>::exact(proto).expect("fresh dict");
        add_natives(&mut vm.rt, storage, defs)?;
        vm.set_state(key, proto);
    }
    // Annex B: `Object.prototype.__proto__`, a configurable, non-enumerable accessor.
    let object_proto = Gc::<Dict>::exact(vm.state(&JS_OBJECT_PROTO_KEY)).expect("installed above");
    abi::rooted(&mut vm.rt, 3, |rt, held| {
        held.set(0, super::name(rt, "__proto__")?);
        held.set(1, descr::new_native_function(rt, &PROTO_GET, Value::NONE)?);
        held.set(2, descr::new_native_function(rt, &PROTO_SET, Value::NONE)?);
        let accessor = super::properties::Property::accessor_pair(held[1], held[2], false, true);
        super::properties::save_intrinsic_accessor(rt, object_proto, held[0], accessor)
    })?;
    // `Function.prototype` is itself a function named "" of length 0 (ECMA-262 §20.2.3);
    // functions that delete their own `name` or `length` inherit these.
    let function_proto = Gc::<Dict>::exact(vm.state(&JS_FUNCTION_PROTO_KEY)).expect("installed above");
    for (text, value) in [("length", super::int_value(0)), ("name", super::name(&mut vm.rt, "")?)] {
        let key = super::name(&mut vm.rt, text)?;
        super::properties::save(&mut vm.rt, function_proto, key, super::properties::Property::data(value, false, false, true))?;
    }
    // Annex B: `trimLeft`/`trimRight` are the same functions as `trimStart`/`trimEnd`.
    let strings = Gc::<Dict>::exact(vm.state(&JS_STRING_PROTO_KEY)).expect("installed String.prototype");
    for (alias, original) in [("trimLeft", "trimStart"), ("trimRight", "trimEnd")] {
        let original = super::name(&mut vm.rt, original)?;
        let function = dict::lookup(&mut vm.rt, strings, original)?.expect("installed trim method");
        let alias = super::name(&mut vm.rt, alias)?;
        dict::setitem(&mut vm.rt, strings, alias, function)?;
    }
    let base = vm.rt.ty(BuiltinType::Object);
    let ty = super::native_expando::new_type(&mut vm.rt, &typeops::StaticTypeSpec {
        name: "ArrayIterator", module: "js", doc: None, layout: instance::layout(3),
        flags: TypeFlags::NONE, methods: ARRAY_ITER_METHODS,
    }, &[base])?;
    super::iterators::NativeKind::Array.mark(ty);
    ty.iternext.set(Some(array_iter_next));
    vm.register_type(&ARRAY_ITER_TYPE, ty);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Shared argument helpers.
// ---------------------------------------------------------------------------------------

/// `ToIntegerOrInfinity`.
fn to_integer(rt: &mut Rt, value: Value) -> PyResult<f64> {
    if value.is_int() {
        let f = value.as_int() as f64;
        return Ok(f);
    }
    let f = js_to_number(rt, value)?;
    Ok(if f.is_nan() { 0.0 } else { f.trunc() })
}

/// A relative index (`slice`, `at`-style) clamped to `0..=len`; `default` when undefined.
fn relative(rt: &mut Rt, value: Value, len: usize, default: usize) -> PyResult<usize> {
    if value.is_undefined() {
        return Ok(default);
    }
    let n = to_integer(rt, value)?;
    let len_f = len as f64;
    let at = if n < 0.0 { (len_f + n).max(0.0) } else { n.min(len_f) };
    let at = at as usize;
    Ok(at)
}

/// A clamped absolute index (`substring`, `includes` positions).
fn clamped(rt: &mut Rt, value: Value, len: usize, default: usize) -> PyResult<usize> {
    if value.is_undefined() {
        return Ok(default);
    }
    let n = to_integer(rt, value)?;
    let n = n.clamp(0.0, len as f64);
    let n = n as usize;
    Ok(n)
}

/// A usize as a JS number.
fn index_value(index: usize) -> Value {
    int_value(i64::try_from(index).unwrap_or(i64::MAX))
}

/// `LengthOfArrayLike(value)`: `ToLength(Get(value, "length"))`.
fn length_of_array_like(rt: &mut Rt, value: Value) -> PyResult<f64> {
    let key = super::name(rt, "length")?;
    let length = get_prop(rt, value, key)?;
    Ok(to_integer(rt, length)?.clamp(0.0, MAX_SAFE_INTEGER))
}

/// 2^53 − 1, the largest length of an array-like.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Cache the `Array.prototype.constructor` layout and the version of its builtin
/// constructor. No cached object references. An ordinary overwrite need not
/// change the prototype keys, so always reload the constructor slot on a hit.
#[derive(Clone, Copy, Default)]
pub(crate) struct ArraySpeciesGuard {
    keys: u32,
    slot: u32,
    class_version: u32,
}

fn cached_array_species(rt: &Rt, items: Gc<List>) -> bool {
    if !items.value(rt).is_list() || list::js_properties(items).is_some() { return false; }
    // SAFETY: JS builtins run on this VM thread; this read cannot re-enter it.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    let guard = vm.interpreter().js_array_species.get();
    if guard.keys == 0 || vm.tracing_active() { return false; }
    let Some(proto) = Gc::<Dict>::exact(vm.state(&JS_ARRAY_PROTO_KEY)) else { return false };
    if proto.keys_version.get() != guard.keys { return false; }
    // SAFETY: the live unique keys version identifies the exact prototype and slot.
    let ctor = unsafe { dict::value_at(proto, guard.slot) };
    Gc::<Type>::downcast(ctor).is_some_and(|ty| ty.version.get() == guard.class_version)
}

/// The facts [`cached_array_species`] proves for every exact array without own properties,
/// when they hold now: the `Array.prototype` dict, its keys version, the entry index of its
/// `constructor` and that constructor, the `Array` class, with its version. A trace guards
/// them (and the array's lack of own properties) instead of passing `species` to
/// [`can_trace_window`] at every call.
pub fn array_species_proof(rt: &Rt) -> Option<(Gc<Dict>, u32, u32, Gc<Type>, u32)> {
    // SAFETY: JS builtins run on this VM thread; this read cannot re-enter it.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    let guard = vm.interpreter().js_array_species.get();
    if guard.keys == 0 { return None; }
    let proto = Gc::<Dict>::exact(vm.state(&JS_ARRAY_PROTO_KEY))?;
    if proto.keys_version.get() != guard.keys { return None; }
    // SAFETY: the live unique keys version identifies the exact prototype and slot.
    let ctor = Gc::<Type>::downcast(unsafe { dict::value_at(proto, guard.slot) })?;
    (ctor.version.get() == guard.class_version).then_some((proto, guard.keys, guard.slot, ctor, guard.class_version))
}

/// The longest array a trace runs a window body over: the recorder unrolls its loop (within
/// its unroll limit), and a longer traversal takes the native method's own loop kernel.
pub const WINDOW_MAX: usize = 12;

/// Whether a trace may run the window body of a callback method over `array` now, checked
/// *without* consulting guest properties: an array of at most [`WINDOW_MAX`] items (with the
/// default species when `species`), and no observer that would see the body's frames. On a
/// failed guard the whole builtin, including species and callback validation, runs as normal.
pub fn can_trace_window(rt: &Rt, array: Value, species: bool) -> bool {
    // SAFETY: this is a JS builtin on the active interpreter thread.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    Gc::<List>::exact(array).is_some_and(|items|
        list::len(items) <= WINDOW_MAX && (!species || cached_array_species(rt, items)))
        && !rt.heap().alloc_observed() && !vm.tracing_active()
        && !crate::cpu_profile::active() && !vm.config().step_reenter && !vm.config().cache_stats
        && matches!(vm.config().record, crate::state::Record::Off)
        // SAFETY: the registered thread state is live under the GIL.
        && !unsafe { vm.thread_state().as_ref() }.is_some_and(|s| s.stack_sampler.is_some())
        && rt.th.pending_poll() & abi::Thread::TRACE_POLL_BITS == 0
        && rt.th.depth.saturating_add(2) < rt.th.recursion_limit()
}

/// Where a trace reads the observers [`can_trace_window`] rules out that may appear while it
/// runs (its other conditions are the VM's configuration, fixed when the trace is recorded,
/// and the stack and poll words of the thread): bytes that are nonzero while a tracing
/// function is set and while the CPU profiler runs, and the thread's stack sampler slot (null
/// when none; `None` without a registered thread, which has none).
pub struct WindowObservers {
    /// `TraceState::active` of this thread.
    pub tracing: usize,
    /// The CPU profiler's flag.
    pub profiling: usize,
    /// `ThreadState::stack_sampler`, a pointer word.
    pub sampler: Option<usize>,
}

/// [`WindowObservers`] of the running thread.
pub fn window_observers(rt: &Rt) -> WindowObservers {
    // SAFETY: this is a JS builtin on the active interpreter thread.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    WindowObservers {
        tracing: vm.local.trace.active_flag().addr(),
        profiling: crate::cpu_profile::active_flag().addr(),
        // SAFETY: the registered thread state is live and pinned under the GIL.
        sampler: unsafe { vm.thread_state().as_ref() }.map(|state| (&raw const state.stack_sampler).addr()),
    }
}

/// The window body a trace may run in place of the intrinsic `Array.prototype` method `def`
/// called on `array` with one callback, and whether it needs the default species (the
/// argument of [`can_trace_window`], which must hold); `None` for any other method.
pub fn window_body(rt: &Rt, def: &MethodDef, array: Value) -> Option<(Value, bool)> {
    if !ARRAY_METHODS.as_ptr_range().contains(&core::ptr::from_ref(def)) { return None; }
    let window = Window::of(def.name)?;
    if !can_trace_window(rt, array, window.species()) { return None; }
    Some((callback_arrays::window_body(rt, window)?, window.species()))
}

/// Whether `ArraySpeciesCreate(items, n)` is `ArrayCreate(n)`: `items` has no own
/// `constructor`, and the inherited one is absent or is `Array` with its intrinsic
/// species getter. No guest getter runs during this proof: otherwise the generic
/// algorithm owns the observable reads, including a custom species on `Object`.
fn default_species(rt: &mut Rt, items: Gc<List>) -> PyResult<bool> {
    if cached_array_species(rt, items) { return Ok(true); }
    // An instance of a class extending `Array`, or an array whose prototype was replaced,
    // finds its constructor on that prototype's chain.
    if array_props::array_prototype(rt, items)? != super::state_rt(rt, &JS_ARRAY_PROTO_KEY) {
        return Ok(false);
    }
    let key = super::name(rt, "constructor")?;
    if array_props::has_own(rt, items, key)? {
        return Ok(false);
    }
    let mut constructor = Value::UNDEFINED;
    let mut own = None;
    for proto in [&JS_ARRAY_PROTO_KEY, &JS_OBJECT_PROTO_KEY] {
        let Some(storage) = Gc::<Dict>::downcast(super::state_rt(rt, proto)) else { return Ok(false) };
        match super::properties::own(rt, storage, key)? {
            Some(property) if property.accessor() => return Ok(false),
            Some(property) => {
                constructor = property.value();
                if core::ptr::eq(proto, &JS_ARRAY_PROTO_KEY) { own = Some(storage); }
                break;
            }
            None if core::ptr::eq(proto, &JS_ARRAY_PROTO_KEY)
                && super::properties::prototype_or_default(rt, storage) != super::state_rt(rt, &JS_OBJECT_PROTO_KEY) =>
            {
                return Ok(false);
            }
            None => {}
        }
    }
    if constructor.is_undefined() {
        return Ok(true);
    }
    if !super::globals::is_array_ctor(rt, constructor) {
        return Ok(false);
    }
    let class = Gc::<Type>::downcast(constructor).expect("Array is a class");
    if !super::class_prototype::intrinsic_species_getter(rt, class)? || vm_of(rt).tracing_active() {
        return Ok(false);
    }
    if let Some(proto) = own
        && let Some(slot) = dict::find_fast(rt, proto, key).flatten().and_then(|i| u32::try_from(i).ok())
        && let keys @ 1.. = dict::keys_version(rt, proto)
        && let class_version @ 1.. = class.version.get()
    {
        vm_of(rt).interpreter().js_array_species.set(ArraySpeciesGuard { keys, slot, class_version });
    }
    Ok(true)
}

/// [`default_species`] for the receiver `args[0]` of a method that creates its result with
/// `ArraySpeciesCreate`: the generic algorithm's result when the species is not `Array`.
macro_rules! default_species_or {
    ($rt:expr, $items:expr, $args:expr, $export:literal) => {
        if !default_species($rt, $items)? {
            return super::selfhosted::call($rt, $export, $args);
        }
    };
}

/// `this` (`args[0]`) as an array, or else the result of the method's generic algorithm
/// (`internal:es-builtins` export `$export`, given the same arguments) for any other receiver.
macro_rules! this_array {
    ($rt:expr, $args:expr, $export:expr) => {
        match super::arguments::array_items($rt, $args[0]) {
            Some(items) => items,
            None => return super::selfhosted::call($rt, $export, $args),
        }
    };
}

/// The item at `index`, or `undefined`.
fn item(items: Gc<List>, index: usize) -> Value {
    list::item_at(items, index).unwrap_or(Value::UNDEFINED)
}

/// Indexed Get: find-style methods visit even absent elements.
#[inline]
fn get_item(rt: &mut Rt, items: Gc<List>, index: usize) -> PyResult<Value> {
    Ok(indexed_item(rt, items, index)?.unwrap_or(Value::UNDEFINED))
}

/// `HasProperty` followed by `Get`. Both are separately observable on a proxy
/// in the prototype chain. Packed own data needs neither lookup.
#[inline]
fn present_item(rt: &mut Rt, items: Gc<List>, index: usize) -> PyResult<Option<Value>> {
    if list::has_own_index(items, index) {
        return Ok(list::item_at(items, index));
    }
    present_item_slow(rt, items, index)
}

#[cold]
fn present_item_slow(rt: &mut Rt, items: Gc<List>, index: usize) -> PyResult<Option<Value>> {
    let array = items.value(rt);
    let index = index_value(index);
    if super::ops_helpers::has_property(rt, array, index)? {
        return get_prop(rt, array, index).map(Some);
    }
    Ok(None)
}

/// Copies a range that was bounded before argument conversion, which may resize `items`.
fn copy_indexed_range(rt: &mut Rt, items: Gc<List>, start: usize, count: usize) -> PyResult<Value> {
    if count == 0 || (!list::has_holes(items) && start + count <= list::len(items)) {
        return list::copy_range(rt, items, start.min(list::len(items)), count);
    }
    let out = list::with_capacity(rt, count)?;
    append_indexed_range(rt, out, items, start, count)?;
    Ok(out.value(rt))
}

/// Copy present (including inherited) properties and retain the positions of missing ones.
fn append_indexed_range(rt: &mut Rt, out: Gc<List>, items: Gc<List>, start: usize, count: usize) -> PyResult<()> {
    let base = list::len(out);
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        for offset in 0..count {
            if let Some(value) = indexed_item(rt, items, start + offset)? {
                set_index(rt, out, base + offset, value)?;
            }
        }
        resize_list(rt, out, base + count)
    })
}

/// Calls `callback(value, index, array)`.
fn visit(rt: &mut Rt, callback: &Callback, value: Value, index: usize, array: Value) -> PyResult<Value> {
    callback.call(rt, &[value, index_value(index), array])
}

/// The callback argument (`args[1]`) of an iteration method, checked callable.
fn iteration_callable(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let callback = callable(rt, arg(args, 1))?;
    if args.len() == 2 && callback.is_func() && vm_of(rt).config().jit {
        // A trace may run such a call as its window body: load the bodies outside the recorder.
        callback_arrays::warm_windows(rt)?;
    }
    Ok(callback)
}

/// Checks that `callback` is callable.
fn callable(rt: &mut Rt, callback: Value) -> PyResult<Value> {
    if is_callable(rt, callback) {
        return Ok(callback);
    }
    let shown = to_text(rt, callback).unwrap_or_default();
    Err(type_error(rt, format_args!("{shown} is not a function")))
}

// ---------------------------------------------------------------------------------------
// Array.prototype.
// ---------------------------------------------------------------------------------------

pub(super) static ARRAY_METHODS: &[MethodDef] = &js_receivers([
    method("push", array_push),
    method("pop", array_pop).with_js_length(0),
    method("shift", array_shift).with_js_length(0),
    method("unshift", array_unshift),
    method("slice", array_slice).with_js_length(2),
    method("copyWithin", array_copy_within).with_js_length(2),
    method("splice", array_splice).with_js_length(2),
    method("concat", array_concat),
    method("join", array_join),
    method("indexOf", array_index_of),
    method("lastIndexOf", array_last_index_of),
    method("includes", array_includes),
    method("reverse", array_reverse).with_js_length(0),
    method("sort", array_sort).with_sig(&SORT_SIG),
    method("toSorted", array_to_sorted).with_sig(&TO_SORTED_SIG),
    method("toReversed", array_to_reversed).with_js_length(0),
    method("toSpliced", array_to_spliced).with_js_length(2),
    method("with", array_with).with_js_length(2),
    method("map", array_map),
    method("filter", array_filter),
    method("reduce", array_reduce),
    method("reduceRight", array_reduce_right),
    method("forEach", array_for_each),
    method("find", array_find),
    method("findIndex", array_find_index),
    method("findLast", array_find_last),
    method("findLastIndex", array_find_last_index),
    method("some", array_some),
    method("every", array_every),
    method("flat", array_flat).with_js_length(0),
    method("flatMap", array_flat_map),
    method("fill", array_fill),
    method("at", array_at).as_intrinsic(objects::Intrinsic::ArrayAt),
    method("keys", array_keys).with_js_length(0),
    method("values", array_values).with_js_length(0),
    method("entries", array_entries).with_js_length(0),
    method("toString", array_to_string).with_js_length(0),
    method("toLocaleString", array_to_locale_string).with_js_length(0),
]);

fn array_push(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "push");
    array_push_items(rt, items, &args[1..])
}

pub(super) fn array_push_items(rt: &mut Rt, items: Gc<List>, args: &[Value]) -> PyResult<Value> {
    check_growth(rt, items, args.len())?;
    if list::is_js_locked(items) {
        return array_props::locked_push(rt, items, args).map(index_value);
    }
    list::reserve_js_push(rt, items, args.len())?;
    match args {
        [] => {}
        [value] => list::append(rt, items, *value)?,
        values => list::extend_from_slice(rt, items, values)?,
    }
    Ok(index_value(list::len(items)))
}

/// The `RangeError` of `push`/`unshift` growing an array past 2^32 − 1 elements, raised
/// before any element moves.
fn check_growth(rt: &mut Rt, items: Gc<List>, added: usize) -> PyResult<()> {
    if list::len(items).saturating_add(added) > MAX_ARRAY_LENGTH {
        return Err(range_error(rt, "Length exceeded the maximum array length"));
    }
    Ok(())
}

pub(super) fn array_pop(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "pop");
    if list::is_js_locked(items) {
        return array_props::locked_pop(rt, items);
    }
    let len = list::len(items);
    if len == 0 {
        return Ok(Value::UNDEFINED);
    }
    let last = get_item(rt, items, len - 1)?;
    resize_list(rt, items, len - 1)?;
    Ok(last)
}

fn array_shift(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "shift");
    if list::has_holes(items) {
        // A hole can expose inherited Has/Get/Set traps; even the first Get can
        // change the shape before the overlapping move begins.
        return super::selfhosted::call(rt, "shift", args);
    }
    if list::is_js_locked(items) {
        return array_props::locked_shift(rt, items);
    }
    Ok(list::pop_front(rt, items).unwrap_or(Value::UNDEFINED))
}

fn array_unshift(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "unshift");
    // Growing the receiver writes absent indices. Inherited indexed setters and read-only
    // properties must see these Sets, in descending order, even on a fully dense array.
    if args.len() > 1 && (list::has_holes(items)
        || array_props::array_prototype(rt, items)? != super::state_rt(rt, &JS_ARRAY_PROTO_KEY)
        || !super::array_intrinsics::clean_front_chain(rt))
    {
        return super::selfhosted::call(rt, "unshift", args);
    }
    check_growth(rt, items, args.len() - 1)?;
    if list::is_js_locked(items) {
        return array_props::locked_unshift(rt, items, &args[1..]).map(index_value);
    }
    list::replace_range_from_slice(rt, items, 0, 0, &args[1..])?;
    Ok(index_value(list::len(items)))
}

pub(super) fn array_slice(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "slice");
    default_species_or!(rt, items, args, "slice");
    let len = list::len(items);
    let start = relative(rt, arg(args, 1), len, 0)?;
    let end = relative(rt, arg(args, 2), len, len)?;
    let count = end.saturating_sub(start);
    copy_indexed_range(rt, items, start, count)
}

fn array_copy_within(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "copyWithin");
    let len = list::len(items);
    let to = relative(rt, arg(args, 1), len, 0)?;
    let from = relative(rt, arg(args, 2), len, 0)?;
    let end = relative(rt, arg(args, 3), len, len)?;
    let count = end.saturating_sub(from).min(len - to);
    if list::is_js_locked(items) {
        let mut values = Vec::with_capacity(count);
        for offset in 0..count {
            values.push(array_props::locked_element(rt, items, from + offset)?);
        }
        array_props::locked_write(rt, items, to, &values)?;
        return Ok(args[0]);
    }
    move_properties(rt, items, from, to, count, from < to && to < from + count)?;
    Ok(args[0])
}

fn array_splice(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "splice");
    default_species_or!(rt, items, args, "splice");
    let len = list::len(items);
    let start = relative(rt, arg(args, 1), len, 0)?;
    let delete = if args.len() < 2 {
        0
    } else if args.len() < 3 {
        len - start
    } else {
        clamped(rt, args[2], len - start, 0)?
    };
    let inserted = args.get(3..).unwrap_or_default();
    if (len - delete).checked_add(inserted.len()).is_none_or(|n| n > MAX_ARRAY_LENGTH) {
        return Err(range_error(rt, "Length exceeded the maximum array length"));
    }
    let removed = copy_indexed_range(rt, items, start, delete)?;
    if list::is_js_locked(items) {
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, removed);
            array_props::locked_splice(rt, items, start, delete, inserted)?;
            Ok(roots[0])
        });
    }
    if list::len(items) == len && !list::has_holes(items) {
        list::replace_range_from_slice(rt, items, start, start + delete, inserted)?;
    } else {
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, removed);
            splice_indexed(rt, items, len, start, delete, inserted)
        })?;
    }
    Ok(removed)
}

/// Move sparse or post-coercion indexed properties in overlap-safe order.
#[cold]
fn splice_indexed(
    rt: &mut Rt,
    items: Gc<List>,
    len: usize,
    start: usize,
    delete: usize,
    inserted: &[Value],
) -> PyResult<()> {
    let new_len = len - delete + inserted.len();
    if inserted.len() != delete {
        move_properties(rt, items, start + delete, start + inserted.len(), len - start - delete, inserted.len() > delete)?;
    }
    for (offset, &value) in inserted.iter().enumerate() {
        set_index(rt, items, start + offset, value)?;
    }
    resize_list(rt, items, new_len)
}

/// Set or delete each destination according to source presence, in the method's prescribed order.
fn move_properties(rt: &mut Rt, items: Gc<List>, from: usize, to: usize, count: usize, backward: bool) -> PyResult<()> {
    let mut copy = |offset| {
        let value = indexed_item(rt, items, from + offset)?;
        write_or_delete(rt, items, to + offset, value)
    };
    if backward {
        for offset in (0..count).rev() {
            copy(offset)?;
        }
    } else {
        for offset in 0..count {
            copy(offset)?;
        }
    }
    Ok(())
}

fn write_or_delete(rt: &mut Rt, items: Gc<List>, index: usize, value: Option<Value>) -> PyResult<()> {
    match value {
        Some(value) => set_index(rt, items, index, value),
        None => list::delete_js_index(rt, items, index),
    }
}

fn array_concat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "concat");
    default_species_or!(rt, items, args, "concat");
    let spreadable = super::symbols::is_concat_spreadable(rt);
    let out = list::with_capacity(rt, list::len(items))?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        // `n`: the result's length so far, holes included.
        let mut n = 0_usize;
        for &value in args {
            if !concat_spreadable(rt, value, spreadable)? {
                if n >= MAX_ARRAY_LENGTH {
                    return Err(range_error(rt, "Invalid array length"));
                }
                set_index(rt, out, n, value)?;
                n += 1;
                continue;
            }
            if let Some(source) = super::arguments::array_items(rt, value) {
                let len = list::len(source);
                if n + len > MAX_ARRAY_LENGTH {
                    return Err(range_error(rt, "Invalid array length"));
                }
                if list::len(out) == n && !list::has_holes(source) && !list::is_js_locked(source) {
                    list::extend(rt, out, value)?;
                } else {
                    resize_list(rt, out, n)?;
                    append_indexed_range(rt, out, source, 0, len)?;
                }
                n += len;
                continue;
            }
            let len = length_of_array_like(rt, value)?;
            if n as f64 + len > MAX_ARRAY_LENGTH as f64 {
                return Err(range_error(rt, "Invalid array length"));
            }
            for k in 0..len as usize {
                let key = index_value(k);
                if super::ops_helpers::has_property(rt, value, key)? {
                    let element = super::ops_helpers::get_elem(rt, value, key)?;
                    set_index(rt, out, n + k, element)?;
                }
            }
            n += len as usize;
        }
        resize_list(rt, out, n)?;
        Ok(roots[0])
    })
}

/// `IsConcatSpreadable(value)`: its `Symbol.isConcatSpreadable` when defined, else whether
/// it is an array.
fn concat_spreadable(rt: &mut Rt, value: Value, key: Value) -> PyResult<bool> {
    if is_primitive(value) || super::symbols::is_symbol(rt, value) {
        return Ok(false);
    }
    let flag = get_prop(rt, value, key)?;
    if !flag.is_undefined() {
        return Ok(js_truthy(flag));
    }
    if super::proxy::is_proxy(rt, value) {
        return super::proxy::is_array(rt, value);
    }
    Ok(super::arguments::is_array(rt, value))
}

pub(super) fn array_join(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "join");
    super::check_native_stack(rt)?;
    let len = list::len(items);
    let separator = match arg(args, 1) {
        v if v.is_undefined() => super::name(rt, ",")?,
        v => js_to_string(rt, v)?,
    };
    let separator = Gc::<Str>::exact(separator).expect("ToString returns a string");
    if list::len(items) == len && !list::has_holes(items) {
        // SAFETY: the fast path only reads exact strings and allocates, never invoking JS.
        let parts = unsafe { list::items_slice(&items) };
        if let Some(joined) = string::try_join_utf16(rt, separator, parts) {
            return joined;
        }
    }
    // Holes, `undefined` and `null` all join as "" (a hole reads `undefined` when no
    // prototype has an indexed property), so an array of only those (`Array(n).join(s)`)
    // is the separator repeated, without a getter or an empty part per element.
    if len > 1
        && list::len(items) == len
        && list::js_properties(items).is_none()
        && !list::is_js_locked(items)
        && (!list::has_holes(items) || super::array_intrinsics::clean_front_chain(rt))
        && (0..len).all(|index| list::item_at(items, index).is_some_and(|value| value.is_none() || value.is_undefined()))
    {
        return string::repeat_utf16(rt, separator, len - 1);
    }
    // Keep coerced strings alive across later indexed getters and ToString hooks.
    abi::rooted(rt, len + 1, |rt, roots| {
        roots.set(len, separator.value(rt));
        for index in 0..len {
            let value = get_item(rt, items, index)?;
            let part = if value.is_none() || value.is_undefined() { new_str(rt, "")? } else { js_to_string(rt, value)? };
            roots.set(index, part);
        }
        string::join_utf16(rt, separator, &roots[..len])
    })
}

fn array_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = args[0];
    if this.is_none() || this.is_undefined() {
        let shown = if this.is_none() { "null" } else { "undefined" };
        return Err(type_error(rt, format_args!("{shown} is not an object")));
    }
    super::check_native_stack(rt)?;
    if super::is_js_object(this) {
        return array_to_string_object(rt, this);
    }
    abi::rooted(rt, 1, |rt, roots| {
        let object = super::globals::to_object(rt, this)?;
        roots.set(0, object);
        array_to_string_object(rt, object)
    })
}

/// The shared `toString` invokes `join` with the object produced by `ToObject(this)`.
fn array_to_string_object(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let key = super::name(rt, "join")?;
    let join = get_prop(rt, this, key)?;
    if is_callable(rt, join) {
        call_this(rt, join, this, &[])
    } else {
        object_to_string(rt, Value::NONE, &[this])
    }
}

/// The objects whose `Array.prototype.toLocaleString` is running: JSC's
/// `StringRecursionChecker` stack (enabled for it in Bun's build), so a cycle yields `""`.
static LOCALE_STRING_STACK: crate::registry::StateKey = crate::registry::StateKey::new("js.array.to_locale_string_stack");

/// The [`LOCALE_STRING_STACK`] list, created on first use.
fn locale_string_stack(rt: &mut Rt) -> PyResult<Gc<List>> {
    if let Some(stack) = Gc::<List>::exact(super::state_rt(rt, &LOCALE_STRING_STACK)) {
        return Ok(stack);
    }
    let stack = list::with_capacity(rt, 4)?;
    let value = stack.value(rt);
    vm_of(rt).set_state(&LOCALE_STRING_STACK, value);
    Ok(stack)
}

/// `Array.prototype.toLocaleString(locales, options)` (JSC's `arrayProtoFuncToLocaleString`):
/// `ToObject(this)`, `ToLength(length)`, then each element's `toLocaleString(locales,
/// options)` joined with `,` (`undefined` and `null` give `""`). A receiver already being
/// converted further up the stack gives `""`.
fn array_to_locale_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = args[0];
    if this.is_none() || this.is_undefined() {
        let shown = if this.is_none() { "null" } else { "undefined" };
        return Err(type_error(rt, format_args!("{shown} is not an object")));
    }
    // A primitive receiver gets a fresh wrapper object, which is never on the stack.
    if is_primitive(this) {
        return locale_string_parts(rt, this, arg(args, 1), arg(args, 2));
    }
    let stack = locale_string_stack(rt)?;
    if (0..list::len(stack)).any(|index| list::item_at(stack, index) == Some(this)) {
        return new_str(rt, "");
    }
    list::append(rt, stack, this)?;
    let depth = list::len(stack);
    let result = locale_string_parts(rt, this, arg(args, 1), arg(args, 2));
    let stack = locale_string_stack(rt)?;
    list::truncate(stack, depth - 1);
    result
}

/// The joined `toLocaleString` results of `this`'s elements.
fn locale_string_parts(rt: &mut Rt, this: Value, locales: Value, options: Value) -> PyResult<Value> {
    super::check_native_stack(rt)?;
    let array = super::arguments::array_items(rt, this);
    let length = match array {
        Some(items) => list::len(items) as f64,
        None => {
            let key = super::name(rt, "length")?;
            let length = get_prop(rt, this, key)?;
            let length = js_to_number(rt, length)?;
            if length > 0.0 { length.floor().min(9_007_199_254_740_991.0) } else { 0.0 }
        }
    };
    let mut out: Vec<u16> = Vec::new();
    let mut index = 0_u64;
    while (index as f64) < length {
        if index > 0 {
            out.push(u16::from(b','));
        }
        let element = match array {
            Some(items) => get_item(rt, items, index as usize)?,
            None => get_prop(rt, this, int_value(i64::try_from(index).unwrap_or(i64::MAX)))?,
        };
        append_locale_element(rt, &mut out, element, locales, options)?;
        index += 1;
    }
    from_utf16(rt, &out)
}

/// Appends `ToString(element.toLocaleString(locales, options))` for a non-nullish element.
pub(super) fn append_locale_element(
    rt: &mut Rt, out: &mut Vec<u16>, element: Value, locales: Value, options: Value,
) -> PyResult<()> {
    if !element.is_none() && !element.is_undefined() {
        let text = abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, element);
            let key = super::name(rt, "toLocaleString")?;
            let method = get_prop(rt, roots[0], key)?;
            if !is_callable(rt, method) {
                return Err(type_error(rt, "toLocaleString is not callable"));
            }
            let result = call_this(rt, method, roots[0], &[locales, options])?;
            js_to_string(rt, result)
        })?;
        super::append_utf16_units(Gc::<Str>::exact(text).expect("ToString returns a string"), out);
    }
    Ok(())
}

// Recheck both shape and captured length *after* coercing fromIndex. Coercion can
// replace the backing store, introduce an accessor, or shrink the array.
fn unchanged_dense(items: Gc<List>, len: usize) -> bool {
    items.header().aux() == 0 && list::len(items) == len
}

pub(super) fn array_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "indexOf");
    let len = list::len(items);
    if len == 0 {
        return Ok(int_value(-1));
    }
    let from = relative(rt, arg(args, 2), len, 0)?;
    let target = arg(args, 1);
    if unchanged_dense(items, len) {
        return Ok(super::array_intrinsics::search_range::<false>(items, target, from, len, false));
    }
    index_of(rt, items, target, from..len)
}

fn array_last_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "lastIndexOf");
    let len = list::len(items);
    if len == 0 {
        return Ok(int_value(-1));
    }
    let from = if let Some(&value) = args.get(2) {
        let n = to_integer(rt, value)?;
        let n = if n < 0.0 { len as f64 + n } else { n };
        if n < 0.0 {
            return Ok(int_value(-1));
        }
        (n as usize).min(len - 1)
    } else {
        len - 1
    };
    if unchanged_dense(items, len) {
        return Ok(super::array_intrinsics::search_range::<true>(items, arg(args, 1), 0, from + 1, false));
    }
    index_of(rt, items, arg(args, 1), (0..=from).rev())
}

fn index_of(rt: &mut Rt, items: Gc<List>, target: Value, indices: impl Iterator<Item = usize>) -> PyResult<Value> {
    for index in indices {
        // `indexOf` and `lastIndexOf` perform HasProperty *then* Get, unlike
        // includes. A proxy on the prototype chain can distinguish the two.
        let value = if list::has_own_index(items, index) {
            item(items, index)
        } else if super::ops_helpers::has_property(rt, items.value(rt), index_value(index))? {
            get_item(rt, items, index)?
        } else {
            continue;
        };
        if js_strict_eq(value, target) {
            return Ok(index_value(index));
        }
    }
    Ok(int_value(-1))
}

pub(super) fn array_includes(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "includes");
    let len = list::len(items);
    if len == 0 {
        return Ok(Value::FALSE);
    }
    let from = relative(rt, arg(args, 2), len, 0)?;
    let target = arg(args, 1);
    if unchanged_dense(items, len) {
        return Ok(super::array_intrinsics::search_range::<false>(items, target, from, len, true));
    }
    for index in from..len {
        if same_value_zero(get_item(rt, items, index)?, target) {
            return Ok(Value::TRUE);
        }
    }
    Ok(Value::FALSE)
}

fn array_reverse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "reverse");
    let len = list::len(items);
    if list::is_js_locked(items) {
        let mut values = Vec::with_capacity(len);
        for index in 0..len {
            values.push(array_props::locked_element(rt, items, index)?);
        }
        values.reverse();
        array_props::locked_write(rt, items, 0, &values)?;
        return Ok(args[0]);
    }
    if list::has_holes(items) {
        abi::rooted(rt, 1, |rt, roots| -> PyResult<()> {
            for lo in 0..len / 2 {
                let hi = len - 1 - lo;
                let lower = indexed_item(rt, items, lo)?;
                roots.set(0, lower.unwrap_or(Value::UNDEFINED));
                let upper = indexed_item(rt, items, hi)?;
                write_or_delete(rt, items, lo, upper)?;
                write_or_delete(rt, items, hi, lower)?;
            }
            Ok(())
        })?;
    } else {
        list::reverse_range(rt, items, 0, len);
    }
    Ok(args[0])
}

/// A receiver and one argument, returning a value. Comparators, conversions and cold
/// default-collator initialization can call JS, so both tiers publish the caller.
const fn comparison_sig(entry: *const ()) -> objects::NativeSig {
    let mut sig = value_sig(entry, V2);
    sig.effects = sig.effects.union(objects::SigEffects::CALLBACKS);
    sig
}

value_entry!(sort_typed, array_sort, this, comparator);
value_entry!(to_sorted_typed, array_to_sorted, this, comparator);
static SORT_SIG: objects::NativeSig = comparison_sig(sort_typed as *const ());
static TO_SORTED_SIG: objects::NativeSig = comparison_sig(to_sorted_typed as *const ());

fn array_sort(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    sort_array(rt, args, false)
}

fn array_to_sorted(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    sort_array(rt, args, true)
}

/// Grow a private, exact list with *own* slots before bytecode indexes it. In particular,
/// an inherited setter installed by the comparator never sees the merge scratch or run stack.
fn grow_sort_buffer(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(list) = Gc::<List>::exact(args[0]) else {
        return Err(type_error(rt, "Expected an array for sort storage"));
    };
    let Some(length) = super::ops_helpers::number_of(args[1])
        .filter(|n| n.fract() == 0.0 && (0.0..=MAX_ARRAY_LENGTH as f64).contains(n))
    else {
        return Err(range_error(rt, "Invalid sort buffer length"));
    };
    list::resize_filled(rt, list, length as usize, Value::UNDEFINED)?;
    Ok(Value::UNDEFINED)
}

fn sort_with_callback(rt: &mut Rt, values: Gc<List>, comparator: Value) -> PyResult<()> {
    use super::selfhosted::{CallbackKernel, kernel_native};
    use crate::registry::StateKey;

    static SORT: CallbackKernel = CallbackKernel::with_helpers("internal:callback-sort", "sortValues");
    static GROW_KEY: StateKey = StateKey::new("js.callback_sort.grow");
    static GROW: MethodDef = MethodDef::method(
        "growSortBuffer",
        NativeFn::Positional { min: 2, max: 2, f: grow_sort_buffer },
    );
    let callback = Callback::binary(rt, comparator, Value::UNDEFINED)?;
    if callback.sort_numbers(rt, values) {
        return Ok(());
    }
    if let Some(kernel) = SORT.select(rt, comparator, Value::UNDEFINED, list::len(values))? {
        let grow = kernel_native(rt, &GROW_KEY, &GROW)?;
        let args = [values.value(rt), comparator, grow];
        kernel.call(rt, &args)?;
        Ok(())
    } else {
        list::timsort_by(rt, values, None, JsOrder::Compare(&callback))
    }
}

/// `sort` and `toSorted` (`copy`): `SortIndexedProperties`, then the writes.
///
/// The present elements (every element, holes read as `undefined`, for `toSorted`) are
/// collected into a private list; `undefined` sorts after everything and is never
/// compared, so it is only counted. Both comparator drivers follow the same stable,
/// adaptive timsort, including its observable comparisons. Without a comparator, sort by
/// string keys converted once for primitives. Holes of `sort` end up after the `undefined`s.
/// A receiver of numbers that nothing locks, under a comparator that is their native order,
/// needs no private list: `sort` permutes its own storage.
fn sort_array(rt: &mut Rt, args: &[Value], copy: bool) -> PyResult<Value> {
    let comparator = arg(args, 1);
    if !comparator.is_undefined() {
        callable(rt, comparator)?;
    }
    let items = this_array!(rt, args, if copy { "toSorted" } else { "sort" });
    let captured_len = list::len(items);
    let sparse = list::has_holes(items) || list::is_js_locked(items);
    // A native numeric order runs no code and allocates nothing on the managed heap, and
    // every element of this receiver is an own writable data property: nothing can observe
    // the steps between the snapshot, the sort and the writes, so the storage is sorted
    // directly. The collector may: it reads no heap reference from a number.
    if !copy && !sparse && Callback::binary(rt, comparator, Value::UNDEFINED)?.sort_numbers(rt, items) {
        return Ok(args[0]);
    }
    // SAFETY: no code runs or writes the input during this scan. A dense, defined array
    // needs only one bulk copy to isolate it from mutations by the comparator.
    let dense = !sparse && !unsafe { list::items_slice(&items) }.contains(&Value::UNDEFINED);
    let values = if dense {
        Gc::<List>::exact(list::copy_range(rt, items, 0, captured_len)?).expect("new exact list")
    } else {
        list::with_capacity(rt, captured_len)?
    };
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, values.value(rt));
        let mut undefined = 0;
        for index in 0..if dense { 0 } else { captured_len } {
            let value = if sparse {
                // sort skips holes (HasProperty then Get); toSorted only does Get. On
                // a proxy in the prototype chain the two traps are separately observable.
                if !copy && !list::has_own_index(items, index)
                    && !super::ops_helpers::has_property(rt, args[0], index_value(index))?
                {
                    continue;
                }
                get_item(rt, items, index)?
            } else {
                // A dense list stays dense here: nothing below runs JS.
                item(items, index)
            };
            if value.is_undefined() {
                undefined += 1;
            } else {
                list::append(rt, values, value)?;
            }
        }
        let len = list::len(values);
        if len > 1 {
            if comparator.is_undefined() {
                let keys = list::with_capacity(rt, len)?;
                roots.set(1, keys.value(rt));
                for index in 0..len {
                    let value = item(values, index);
                    let key = if is_primitive(value) { js_to_string(rt, value)? } else { value };
                    list::append(rt, keys, key)?;
                }
                list::timsort_by(rt, keys, Some(values), JsOrder::Strings)?;
            } else {
                sort_with_callback(rt, values, comparator)?;
            }
        }
        if copy {
            // `toSorted` read every hole as undefined. Its private list already holds all
            // the other elements, in order; it can itself become the returned array.
            for _ in 0..undefined {
                list::append(rt, values, Value::UNDEFINED)?;
            }
            Ok(roots[0])
        } else {
            write_sorted(rt, items, values, undefined, captured_len)?;
            Ok(args[0])
        }
    })
}

/// Writes the sorted `values`, then `undefined` times `undefined`, from index 0 of `items`,
/// and deletes the rest of its first `captured_len` indices (the holes `sort` skipped).
fn write_sorted(rt: &mut Rt, items: Gc<List>, values: Gc<List>, undefined: usize, captured_len: usize) -> PyResult<()> {
    let len = list::len(values);
    let count = len + undefined;
    // A comparator may have truncated the receiver, deleted an element, or installed
    // an accessor. A write to a missing own slot must consult the live prototype chain;
    // even the next write may see a different descriptor after a setter.
    if list::is_js_locked(items) || list::has_holes(items) || list::len(items) < count {
        let receiver = items.value(rt);
        for index in 0..count {
            let value = item(values, index); // out of bounds is the trailing undefined
            if list::has_own_index(items, index) {
                if list::is_js_locked(items) {
                    array_props::locked_write(rt, items, index, &[Some(value)])?;
                } else {
                    set_index(rt, items, index, value)?;
                }
            } else {
                let key = super::ops_helpers::integer_to_string(rt, index as i64)?;
                if !super::proxy::set(rt, receiver, key, value, receiver)? {
                    return Err(type_error(rt, format_args!("Cannot set array index {index}")));
                }
            }
        }
        for index in count..captured_len.min(list::len(items)) {
            array_props::locked_write(rt, items, index, &[None])?;
        }
        return Ok(());
    }
    // SAFETY: the sort buffer is private, distinct from `items`, rooted by sort_array and
    // no guest code runs while replacing the prefix. Keep anything appended by a comparator.
    let sorted = unsafe { list::items_slice(&values) };
    list::replace_range_from_slice(rt, items, 0, len.min(list::len(items)), sorted)?;
    for index in len..count {
        set_index(rt, items, index, Value::UNDEFINED)?;
    }
    for index in count..captured_len.min(list::len(items)) {
        list::delete_js_index(rt, items, index)?;
    }
    Ok(())
}

fn array_map(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "map");
    default_species_or!(rt, items, args, "map");
    let callback = iteration_callable(rt, args)?;
    if let Some(pure) = pure_over(rt, items, callback)? {
        return Ok(pure_array(rt, PureOp::Map, items, pure, args[0], Value::UNDEFINED)?.expect("map answers"));
    }
    let len = list::len(items);
    if let Some(result) = callback_arrays::collect(rt, args, len, false)? {
        return Ok(result);
    }
    let callback = Callback::new(rt, callback, arg(args, 2))?;
    let out = list::with_capacity(rt, len)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        for index in 0..len {
            if let Some(value) = present_item(rt, items, index)? {
                let mapped = visit(rt, &callback, value, index, args[0])?;
                set_index(rt, out, index, mapped)?;
            }
        }
        resize_list(rt, out, len)?;
        Ok(roots[0])
    })
}

/// The [`Pure`] class of an iteration method's `callback` when the method may answer from it
/// without visiting `items`: every element of an array without holes is an own data property
/// (an accessor element is a hole), so no `Get` runs code.
fn pure_over(rt: &mut Rt, items: Gc<List>, callback: Value) -> PyResult<Option<Pure>> {
    if list::has_holes(items) {
        return Ok(None);
    }
    Pure::of(rt, callback)
}

/// The result of the `Array.prototype` method `op` over `items`, an array without holes
/// whose value is `array`, for a [`Pure`] callback, `extra` being `reduce`'s initial value
/// (`MISSING` when not passed): no element read runs code and nothing is called. `None` for a
/// `flatMap` whose flattening could run code ([`pure_flat_map_accepts`]). The natives answer
/// here, as do traces (`pure_call::run_pure_call`).
///
/// # Errors
/// `MemoryError` allocating a result; `reduce`'s `TypeError` for no elements and no initial
/// value.
pub(super) fn pure_array(
    rt: &mut Rt,
    op: PureOp,
    items: Gc<List>,
    pure: Pure,
    array: Value,
    extra: Value,
) -> PyResult<Option<Value>> {
    let len = list::len(items);
    let truthy = Truthy::of(pure);
    let first = |want, backwards| truthy.first(want, len, backwards, |index| Ok(item(items, index)));
    Ok(Some(match op {
        PureOp::ForEach => Value::UNDEFINED,
        PureOp::Some => Value::from_bool(first(true, false)?.is_some()),
        PureOp::Every => Value::from_bool(first(false, false)?.is_none()),
        PureOp::Find | PureOp::FindLast => {
            first(true, op == PureOp::FindLast)?.map_or(Value::UNDEFINED, |index| item(items, index))
        }
        PureOp::FindIndex | PureOp::FindLastIndex => {
            first(true, op == PureOp::FindLastIndex)?.map_or_else(|| int_value(-1), index_value)
        }
        PureOp::Map => match pure {
            Pure::Constant(value) => list::from_fn(rt, len, |_| value)?.value(rt),
            // `x => x`: a copy.
            Pure::Argument(0) => list::copy_range(rt, items, 0, len)?,
            Pure::Argument(1) => list::from_fn(rt, len, index_value)?.value(rt),
            // `(x, i, array) => array`.
            Pure::Argument(2) => list::from_fn(rt, len, |_| array)?.value(rt),
            Pure::Argument(_) => list::from_fn(rt, len, |_| Value::UNDEFINED)?.value(rt),
        },
        PureOp::Filter => match truthy {
            Truthy::Every(true) => list::copy_range(rt, items, 0, len)?,
            Truthy::Every(false) => list::from_slice(rt, &[])?,
            Truthy::AfterFirst => list::copy_range(rt, items, len.min(1), len.saturating_sub(1))?,
            Truthy::Value => {
                // SAFETY: `js_truthy` runs no code, and allocating does not move the items.
                let values = unsafe { list::items_slice(&items) };
                // Counted first, so that the result is allocated once.
                let count = values.iter().filter(|&&value| js_truthy(value)).count();
                let mut kept = values.iter().copied().filter(|&value| js_truthy(value));
                list::from_fn(rt, count, |_| kept.next().expect("a counted element"))?.value(rt)
            }
        },
        PureOp::Reduce | PureOp::ReduceRight => {
            let read = |_: &mut Rt, index| Ok(item(items, index));
            pure_reduce(rt, pure, len, read, extra, op == PureOp::ReduceRight, array)?
        }
        PureOp::FlatMap => return pure_flat_map(rt, items, pure, array),
    }))
}

/// How `flatMap`'s results over `items` (an array without holes) for a [`Pure`] callback
/// flatten: `Some(true)` when one is an array, each such a list without holes whose items it
/// takes; `Some(false)` when none is, so that the answer is `map`'s; `None` when flattening
/// could run code (a proxy, an array with holes).
pub(super) fn pure_flat_map_nesting(rt: &Rt, items: Gc<List>, pure: Pure) -> Option<bool> {
    let nests = |value: Value| {
        if super::proxy::is_proxy(rt, value) {
            return None;
        }
        if !super::arguments::is_array(rt, value) {
            return Some(false);
        }
        super::arguments::array_items(rt, value).filter(|&inner| !list::has_holes(inner)).map(|_| true)
    };
    match pure {
        Pure::Constant(value) => nests(value),
        Pure::Argument(0) => {
            let mut any = false;
            // SAFETY: the checks run no code.
            for &value in unsafe { list::items_slice(&items) } {
                any |= nests(value)?;
            }
            Some(any)
        }
        // The array itself, which has no holes.
        Pure::Argument(2) => Some(true),
        // Indices and `undefined`.
        Pure::Argument(_) => Some(false),
    }
}

/// `flatMap` of `items`, an array without holes whose value is `array`, for a [`Pure`]
/// callback: each result, an array's items flattened one level. `None` when that could run
/// code ([`pure_flat_map_nesting`]).
fn pure_flat_map(rt: &mut Rt, items: Gc<List>, pure: Pure, array: Value) -> PyResult<Option<Value>> {
    match pure_flat_map_nesting(rt, items, pure) {
        None => return Ok(None),
        Some(false) => return pure_array(rt, PureOp::Map, items, pure, array, Value::UNDEFINED),
        Some(true) => {}
    }
    let len = list::len(items);
    let mapped = |index| pure.result(&[item(items, index), index_value(index), array]);
    let inner = |rt: &Rt, value| super::arguments::array_items(rt, value).filter(|_| super::arguments::is_array(rt, value));
    // Counted first, so that the result is allocated once.
    let count = (0..len).map(|index| inner(rt, mapped(index)).map_or(1, list::len)).sum();
    let out = list::with_capacity(rt, count)?;
    for index in 0..len {
        let value = mapped(index);
        match inner(rt, value) {
            // SAFETY: a list without holes, distinct from the fresh result; nothing runs code.
            Some(inner) => list::extend_from_slice(rt, out, unsafe { list::items_slice(&inner) })?,
            None => list::append(rt, out, value)?,
        }
    }
    Ok(Some(out.value(rt)))
}

fn array_filter(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "filter");
    default_species_or!(rt, items, args, "filter");
    let callback = iteration_callable(rt, args)?;
    if let Some(pure) = pure_over(rt, items, callback)? {
        return Ok(pure_array(rt, PureOp::Filter, items, pure, args[0], Value::UNDEFINED)?.expect("filter answers"));
    }
    let len = list::len(items);
    if let Some(result) = callback_arrays::collect(rt, args, len, true)? {
        return Ok(result);
    }
    let callback = Callback::new(rt, callback, arg(args, 2))?;
    if len == 1 {
        let Some(value) = present_item(rt, items, 0)? else { return list::from_slice(rt, &[]); };
        return abi::rooted(rt, 1, |rt, root| {
            root.set(0, value); // The callback may remove its argument from the receiver.
            let keep = js_truthy(visit(rt, &callback, value, 0, args[0])?);
            list::from_slice(rt, &root[..usize::from(keep)])
        });
    }
    abi::rooted(rt, 2, |rt, roots| {
        let mut output = None;
        for index in 0..len {
            if let Some(value) = present_item(rt, items, index)? {
                // The callback can remove `value` from the input and trigger a GC.
                roots.set(0, value);
                if js_truthy(visit(rt, &callback, value, index, args[0])?) {
                    let out = match output {
                        Some(out) => out,
                        None => {
                            // Default species: no guest can see the result yet. Put the usual
                            // first append's four slots inline, bounded by the remaining input.
                            let out = list::with_capacity(rt, (len - index).min(4))?;
                            roots.set(1, out.value(rt));
                            output = Some(out);
                            out
                        }
                    };
                    callback_arrays::append_result(rt, out, roots[0])?;
                }
            }
        }
        match output {
            Some(out) => Ok(out.value(rt)),
            None => list::from_slice(rt, &[]),
        }
    })
}

/// `reduce`/`reduceRight` over `indices`.
fn reduce_over(
    rt: &mut Rt,
    args: &[Value],
    items: Gc<List>,
    reverse: bool,
) -> PyResult<Value> {
    let mut indices = 0..list::len(items);
    let next = |indices: &mut core::ops::Range<usize>| if reverse { indices.next_back() } else { indices.next() };
    let callback = callable(rt, arg(args, 1))?;
    if let Some(pure) = pure_over(rt, items, callback)? {
        let initial = if args.len() > 2 { args[2] } else { Value::MISSING };
        let op = if reverse { PureOp::ReduceRight } else { PureOp::Reduce };
        return Ok(pure_array(rt, op, items, pure, args[0], initial)?.expect("reduce answers"));
    }
    let acc = if args.len() > 2 {
        args[2]
    } else {
        loop {
            let index = next(&mut indices)
                .ok_or_else(|| type_error(rt, "Reduce of empty array with no initial value"))?;
            if let Some(value) = present_item(rt, items, index)? {
                break value;
            }
        }
    };
    let callback = Callback::binary(rt, callback, Value::UNDEFINED)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, acc);
        if args[0].is_list() && !callback.has_binary_fast_path()
            && let Some(result) = callback_arrays::reduce(rt, args, &indices, reverse, roots[0])?
        {
            return Ok(result);
        }
        let acc = callback.fold(rt, items, &mut indices, reverse, roots[0]);
        roots.set(0, acc);
        while let Some(index) = next(&mut indices) {
            if let Some(value) = present_item(rt, items, index)? {
                let acc = callback.reduce(rt, roots[0], value, index_value(index), args[0])?;
                roots.set(0, acc);
            }
        }
        Ok(roots[0])
    })
}

fn array_reduce(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "reduce");
    reduce_over(rt, args, items, false)
}

fn array_reduce_right(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "reduceRight");
    reduce_over(rt, args, items, true)
}

fn array_for_each(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "forEach");
    let callback = iteration_callable(rt, args)?;
    if pure_over(rt, items, callback)?.is_some() {
        return Ok(Value::UNDEFINED);
    }
    let len = list::len(items);
    if let Some(result) = callback_arrays::foreach(rt, args, len)? {
        return Ok(result);
    }
    let callback = Callback::new(rt, callback, arg(args, 2))?;
    for index in 0..len {
        if let Some(value) = present_item(rt, items, index)? {
            visit(rt, &callback, value, index, args[0])?;
        }
    }
    Ok(Value::UNDEFINED)
}

/// [`find_position`]'s outcome: the generic algorithm's result for a receiver that is not
/// an array, else the first matching index and element.
enum Found {
    Generic(Value),
    At(Option<(usize, Value)>),
}

fn find_position(rt: &mut Rt, args: &[Value], window: Window) -> PyResult<Found> {
    let Some(items) = super::arguments::array_items(rt, args[0]) else {
        return super::selfhosted::call(rt, window.method(), args).map(Found::Generic);
    };
    let callback = iteration_callable(rt, args)?;
    if let Some(pure) = pure_over(rt, items, callback)? {
        let result = pure_array(rt, window.into(), items, pure, args[0], Value::UNDEFINED)?;
        return Ok(Found::Generic(result.expect("a search answers")));
    }
    let len = list::len(items);
    let reverse = matches!(window, Window::FindLast | Window::FindLastIndex);
    let index = matches!(window, Window::FindIndex | Window::FindLastIndex);
    if let Some(result) = callback_arrays::find(rt, args, len, reverse, index)? {
        return Ok(Found::Generic(result));
    }
    let callback = Callback::new(rt, callback, arg(args, 2))?;
    abi::rooted(rt, 1, |rt, roots| {
        for offset in 0..len {
            let index = if reverse { len - 1 - offset } else { offset };
            // Unlike some/every, find-style methods visit absent indices.
            let value = get_item(rt, items, index)?;
            roots.set(0, value);
            if js_truthy(visit(rt, &callback, value, index, args[0])?) {
                return Ok(Found::At(Some((index, roots[0]))));
            }
        }
        Ok(Found::At(None))
    })
}

fn array_find(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(match find_position(rt, args, Window::Find)? {
        Found::Generic(result) => result,
        Found::At(found) => found.map_or(Value::UNDEFINED, |(_, v)| v),
    })
}

fn array_find_index(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(match find_position(rt, args, Window::FindIndex)? {
        Found::Generic(result) => result,
        Found::At(found) => found.map_or_else(|| int_value(-1), |(i, _)| index_value(i)),
    })
}

fn array_find_last(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(match find_position(rt, args, Window::FindLast)? {
        Found::Generic(result) => result,
        Found::At(found) => found.map_or(Value::UNDEFINED, |(_, v)| v),
    })
}

fn array_find_last_index(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(match find_position(rt, args, Window::FindLastIndex)? {
        Found::Generic(result) => result,
        Found::At(found) => found.map_or_else(|| int_value(-1), |(i, _)| index_value(i)),
    })
}

fn array_some(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    array_test(rt, args, Window::Some)
}

fn array_every(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    array_test(rt, args, Window::Every)
}

/// `some` or `every`: finds a present index whose predicate has the truth value that ends it.
fn array_test(rt: &mut Rt, args: &[Value], window: Window) -> PyResult<Value> {
    let items = this_array!(rt, args, window.method());
    let callback = iteration_callable(rt, args)?;
    if let Some(pure) = pure_over(rt, items, callback)? {
        return Ok(pure_array(rt, window.into(), items, pure, args[0], Value::UNDEFINED)?.expect("a test answers"));
    }
    // `some` stops at a truthy result, `every` at a falsy one.
    let stop = window == Window::Some;
    let len = list::len(items);
    if let Some(result) = callback_arrays::test(rt, args, len, stop)? {
        return Ok(result);
    }
    let callback = Callback::new(rt, callback, arg(args, 2))?;
    for index in 0..len {
        if let Some(value) = present_item(rt, items, index)?
            && js_truthy(visit(rt, &callback, value, index, args[0])?) == stop
        {
            return Ok(Value::from_bool(stop));
        }
    }
    Ok(Value::from_bool(!stop))
}

/// Appends the items of `source` to `out`, flattening nested lists `depth` levels deep.
fn flatten_into(rt: &mut Rt, out: Gc<List>, source: Gc<List>, len: usize, depth: f64) -> PyResult<()> {
    for index in 0..len {
        let Some(value) = indexed_item(rt, source, index)? else { continue };
        match super::arguments::array_items(rt, value) {
            Some(inner) if depth >= 1.0 => {
                super::check_native_stack(rt)?;
                flatten_into(rt, out, inner, list::len(inner), depth - 1.0)?;
            }
            _ => list::append(rt, out, value)?,
        }
    }
    Ok(())
}

fn array_flat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "flat");
    default_species_or!(rt, items, args, "flat");
    let len = list::len(items);
    let depth = if arg(args, 1).is_undefined() { 1.0 } else { to_integer(rt, args[1])? };
    let out = list::with_capacity(rt, 0)?;
    flatten_into(rt, out, items, len, depth)?;
    Ok(out.value(rt))
}

/// Flatten one mapper result which passed `IsArray`, including a proxy for an
/// array. The target belongs to the builtin and never escapes to guest code.
pub(super) fn flatten_mapped_array(rt: &mut Rt, out: Gc<List>, mapped: Value) -> PyResult<()> {
    abi::rooted(rt, 1, |rt, root| {
        root.set(0, mapped);
        if let Some(inner) = super::arguments::array_items(rt, mapped) {
            let len = list::len(inner);
            if !list::has_holes(inner) && !rt.heap().alloc_observed() {
                list::reserve_js_push(rt, out, len)?;
                // SAFETY: the rooted source is distinct from the private target, and
                // neither the copy nor reserve above runs guest code.
                return list::extend_from_slice(rt, out, unsafe { list::items_slice(&inner) });
            }
            for index in 0..len {
                if let Some(value) = present_item(rt, inner, index)? {
                    list::append(rt, out, value)?;
                }
            }
        } else {
            let len = length_of_array_like(rt, mapped)? as u64;
            for index in 0..len {
                let key = int_value(index as i64);
                if super::ops_helpers::has_property(rt, mapped, key)? {
                    let value = get_prop(rt, mapped, key)?;
                    list::append(rt, out, value)?;
                }
            }
        }
        Ok(())
    })
}

fn array_flat_map(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "flatMap");
    default_species_or!(rt, items, args, "flatMap");
    let callback = iteration_callable(rt, args)?;
    if let Some(pure) = pure_over(rt, items, callback)?
        && let Some(result) = pure_array(rt, PureOp::FlatMap, items, pure, args[0], Value::UNDEFINED)?
    {
        return Ok(result);
    }
    let callback = Callback::new(rt, callback, arg(args, 2))?;
    let len = list::len(items);
    // A kernel would call a pure callback; this loop reads and flattens without the calls.
    if callback.pure(rt).is_none()
        && let Some(result) = callback_arrays::flat_map(rt, args, len)?
    {
        return Ok(result);
    }
    let out = list::with_capacity(rt, 0)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        for index in 0..len {
            if let Some(value) = present_item(rt, items, index)? {
                let mapped = visit(rt, &callback, value, index, args[0])?;
                if super::proxy::is_array(rt, mapped)? {
                    flatten_mapped_array(rt, out, mapped)?;
                } else {
                    callback_arrays::append_result(rt, out, mapped)?;
                }
            }
        }
        Ok(roots[0])
    })
}

fn array_fill(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "fill");
    let len = list::len(items);
    let start = relative(rt, arg(args, 2), len, 0)?;
    let end = relative(rt, arg(args, 3), len, len)?;
    if list::is_js_locked(items) {
        let values = vec![Some(arg(args, 1)); end.saturating_sub(start)];
        array_props::locked_write(rt, items, start, &values)?;
        return Ok(args[0]);
    }
    for index in start..end {
        set_index(rt, items, index, arg(args, 1))?;
    }
    Ok(args[0])
}

fn array_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "at");
    let len = list::len(items) as f64;
    let n = to_integer(rt, arg(args, 1))?;
    let at = if n < 0.0 { len + n } else { n };
    if at < 0.0 || at >= len {
        return Ok(Value::UNDEFINED);
    }
    get_item(rt, items, at as usize)
}

/// `ArrayCreate(length)` for the copying methods: a `RangeError` past 2^32 − 1.
fn array_create(rt: &mut Rt, length: f64) -> PyResult<Gc<List>> {
    if length > MAX_ARRAY_LENGTH as f64 {
        return Err(range_error(rt, "Array length must be a positive integer of safe magnitude."));
    }
    list::with_capacity(rt, length as usize)
}

/// Appends `Get(items, k)` for each `k` of `indices` to `out` (holes read as `undefined`).
fn append_gets(rt: &mut Rt, out: Gc<List>, items: Gc<List>, indices: impl Iterator<Item = usize>) -> PyResult<()> {
    for index in indices {
        let value = get_item(rt, items, index)?;
        list::append(rt, out, value)?;
    }
    Ok(())
}

fn array_to_reversed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "toReversed");
    let len = list::len(items);
    let out = array_create(rt, len as f64)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        append_gets(rt, out, items, (0..len).rev())?;
        Ok(roots[0])
    })
}

fn array_to_spliced(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "toSpliced");
    let len = list::len(items);
    let start = relative(rt, arg(args, 1), len, 0)?;
    let skip = if args.len() < 2 {
        0
    } else if args.len() < 3 {
        len - start
    } else {
        clamped(rt, args[2], len - start, 0)?
    };
    let inserted = args.get(3..).unwrap_or_default();
    let new_len = (len - skip) as f64 + inserted.len() as f64;
    if new_len > MAX_SAFE_INTEGER {
        return Err(type_error(rt, "Array too large"));
    }
    let out = array_create(rt, new_len)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        append_gets(rt, out, items, 0..start)?;
        list::extend_from_slice(rt, out, inserted)?;
        append_gets(rt, out, items, start + skip..len)?;
        Ok(roots[0])
    })
}

fn array_with(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_array!(rt, args, "withAt");
    let len = list::len(items);
    let relative = to_integer(rt, arg(args, 1))?;
    let actual = if relative >= 0.0 { relative } else { len as f64 + relative };
    if actual < 0.0 || actual >= len as f64 {
        return Err(range_error(rt, "Array index out of range"));
    }
    let actual = actual as usize;
    let value = arg(args, 2);
    let out = array_create(rt, len as f64)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        append_gets(rt, out, items, 0..actual)?;
        list::append(rt, out, value)?;
        append_gets(rt, out, items, actual + 1..len)?;
        Ok(roots[0])
    })
}

/// `Array.prototype.values()` and friends.
pub(super) static ARRAY_ITER_TYPE: TypeKey = TypeKey::new("JsArrayIterator");
static ARRAY_ITER_METHODS: &[MethodDef] = &[MethodDef::method("next", NativeFn::JsNoArgs(array_next_object))];
/// Field of a builtin array iterator holding its list, or `None` once it is exhausted.
pub const ARRAY_ITER_SOURCE: u32 = 0;
/// Field of a builtin array iterator holding the index of its next element (an int).
pub const ARRAY_ITER_INDEX: u32 = 1;
/// Field of a builtin array iterator holding its kind ([`ARRAY_ITER_VALUES`] for `values()`
/// and `@@iterator`).
pub const ARRAY_ITER_KIND: u32 = 2;
/// [`ARRAY_ITER_KIND`] of an iterator over the values (`values()`, `@@iterator`).
pub const ARRAY_ITER_VALUES: i64 = ArrayIteration::Value as i64;

#[repr(i64)]
enum ArrayIteration { Key, Value, Entry }

/// An Array Iterator over `source`: an array, or any other object read through `length`
/// and its indices (`CreateArrayIterator`).
fn array_iterator(rt: &mut Rt, source: Value, kind: ArrayIteration) -> PyResult<Value> {
    let ty = registered(rt, &ARRAY_ITER_TYPE)?;
    let iter = abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, source);
        instance::new(rt, ty)
    })?;
    instance::set_field(rt, iter, ARRAY_ITER_SOURCE, source);
    instance::set_field(rt, iter, ARRAY_ITER_INDEX, int_value(0));
    instance::set_field(rt, iter, ARRAY_ITER_KIND, int_value(kind as i64));
    Ok(iter)
}

pub(super) fn is_array_iterator(rt: &Rt, value: Value) -> bool {
    value.is_obj() && type_rt(rt, &ARRAY_ITER_TYPE) == Some(rt.type_of(value))
}

/// The class of the builtin array iterators (`values()`, `keys()`, `entries()`,
/// `@@iterator`), whose fields are [`ARRAY_ITER_SOURCE`], [`ARRAY_ITER_INDEX`] and
/// [`ARRAY_ITER_KIND`]; `None` before installation.
pub fn array_iterator_type(rt: &Rt) -> Option<Gc<Type>> {
    type_rt(rt, &ARRAY_ITER_TYPE)
}

pub(super) fn array_value_iterator(rt: &mut Rt, items: Gc<List>) -> PyResult<Value> {
    let source = items.value(rt);
    array_iterator(rt, source, ArrayIteration::Value)
}

fn array_iter_next(rt: &mut Rt, iter: Value) -> PyResult<Option<Value>> {
    let source = instance::field(rt, iter, ARRAY_ITER_SOURCE);
    if source.is_none() || source.is_unbound() {
        return Ok(None);
    }
    let index = instance::field(rt, iter, ARRAY_ITER_INDEX).as_int() as usize;
    let array = super::arguments::array_items(rt, source);
    let len = match array {
        Some(items) => list::len(items),
        None => length_of_array_like(rt, source)? as usize,
    };
    if index >= len {
        instance::set_field(rt, iter, ARRAY_ITER_SOURCE, Value::NONE);
        return Ok(None);
    }
    instance::set_field(rt, iter, ARRAY_ITER_INDEX, index_value(index + 1));
    let kind = instance::field(rt, iter, ARRAY_ITER_KIND).as_int();
    if kind == ArrayIteration::Key as i64 {
        return Ok(Some(index_value(index)));
    }
    let value = match array {
        Some(items) => get_item(rt, items, index)?,
        None => super::ops_helpers::get_elem(rt, source, index_value(index))?,
    };
    if kind == ArrayIteration::Entry as i64 {
        return list::from_slice(rt, &[index_value(index), value]).map(Some);
    }
    Ok(Some(value))
}

fn array_next_object(rt: &mut Rt, iter: Value) -> PyResult<Value> {
    let value = array_iter_next(rt, iter)?;
    super::iterator_result(rt, value.unwrap_or(Value::UNDEFINED), value.is_none())
}

/// `this` for `keys`/`values`/`entries`: `RequireObjectCoercible`.
fn iteration_source(rt: &mut Rt, args: &[Value], method: &str) -> PyResult<Value> {
    let this = args[0];
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, format_args!("Array.prototype.{method} requires that |this| not be null or undefined")));
    }
    Ok(this)
}

fn array_keys(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = iteration_source(rt, args, "keys")?;
    array_iterator(rt, source, ArrayIteration::Key)
}

fn array_values(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = iteration_source(rt, args, "values")?;
    array_iterator(rt, source, ArrayIteration::Value)
}

fn array_entries(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = iteration_source(rt, args, "entries")?;
    array_iterator(rt, source, ArrayIteration::Entry)
}

// ---------------------------------------------------------------------------------------
// String.prototype (UTF-16 code units throughout).
// ---------------------------------------------------------------------------------------

pub(super) static STRING_METHODS: &[MethodDef] = &js_receivers([
    method("charAt", string_char_at).with_sig(&CHAR_AT_SIG),
    method("charCodeAt", string_char_code_at),
    method("codePointAt", string_code_point_at),
    method("slice", string_slice).with_sig(&SLICE_SIG).with_js_length(2),
    method("substring", string_substring).with_js_length(2),
    method("substr", string_substr).with_js_length(2).as_intrinsic(objects::Intrinsic::Substr),
    method("indexOf", string_index_of).as_intrinsic(objects::Intrinsic::JsIndexOf),
    method("lastIndexOf", string_last_index_of),
    method("includes", string_includes),
    method("startsWith", string_starts_with).as_intrinsic(objects::Intrinsic::JsStartsWith),
    method("endsWith", string_ends_with).as_intrinsic(objects::Intrinsic::JsEndsWith),
    method("split", string_split).with_js_length(2).with_sig(&STRING_SPLIT_SIG),
    method("trim", string_trim).with_sig(&TRIM_SIG).with_js_length(0),
    method("trimStart", string_trim_start).with_sig(&TRIM_START_SIG).with_js_length(0),
    method("trimEnd", string_trim_end).with_sig(&TRIM_END_SIG).with_js_length(0),
    method("isWellFormed", string_is_well_formed).with_js_length(0),
    method("toWellFormed", string_to_well_formed).with_js_length(0),
    method("anchor", string_anchor),
    method("big", string_big).with_js_length(0),
    method("blink", string_blink).with_js_length(0),
    method("bold", string_bold).with_js_length(0),
    method("fixed", string_fixed).with_js_length(0),
    method("fontcolor", string_fontcolor),
    method("fontsize", string_fontsize),
    method("italics", string_italics).with_js_length(0),
    method("link", string_link),
    method("small", string_small).with_js_length(0),
    method("strike", string_strike).with_js_length(0),
    method("sub", string_sub).with_js_length(0),
    method("sup", string_sup).with_js_length(0),
    method("toUpperCase", string_upper).with_sig(&UPPER_SIG).with_js_length(0),
    method("toLowerCase", string_lower).with_sig(&LOWER_SIG).with_js_length(0),
    method("toLocaleUpperCase", string_locale_upper).with_js_length(0),
    method("toLocaleLowerCase", string_locale_lower).with_js_length(0),
    method("replace", string_replace).with_js_length(2).with_sig(&STRING_REPLACE_SIG),
    method("replaceAll", string_replace_all).with_js_length(2),
    method("repeat", string_repeat).as_intrinsic(objects::Intrinsic::StringRepeat),
    method("padStart", string_pad_start).with_sig(&PAD_START_SIG),
    method("padEnd", string_pad_end),
    method("concat", string_concat),
    method("at", string_at).with_sig(&AT_SIG).as_intrinsic(objects::Intrinsic::StringAt),
    method("match", string_match).with_sig(&STRING_MATCH_SIG),
    method("matchAll", string_match_all),
    method("search", string_search).with_sig(&STRING_SEARCH_SIG),
    method("localeCompare", string_locale_compare).with_sig(&LOCALE_COMPARE_SIG),
    method("normalize", string_normalize).with_js_length(0),
    method("toString", string_value_of).with_js_length(0),
    method("valueOf", string_value_of).with_js_length(0),
]);

// The window starts with `this`; a borrowed call or an index/filler coercion can run JS.
macro_rules! string_entry {
    ($sig:ident, $entry:ident, $body:ident, $args:ident, $($arg:ident),+) => {
        value_entry!($entry, $body, $($arg),+);
        static $sig: NativeSig = callback_sig($entry as *const (), $args);
    };
}
string_entry!(TRIM_SIG, trim_entry, string_trim, V1, this);
string_entry!(TRIM_START_SIG, trim_start_entry, string_trim_start, V1, this);
string_entry!(TRIM_END_SIG, trim_end_entry, string_trim_end, V1, this);
string_entry!(UPPER_SIG, upper_entry, string_upper, V1, this);
string_entry!(LOWER_SIG, lower_entry, string_lower, V1, this);
string_entry!(CHAR_AT_SIG, char_at_entry, string_char_at, V2, this, index);
string_entry!(AT_SIG, at_entry, string_at, V2, this, index);
string_entry!(SLICE_SIG, slice_entry, string_slice, V3, this, start, end);
string_entry!(PAD_START_SIG, pad_start_entry, string_pad_start, V3, this, length, fill);

// Typed entries (ADR 0184) of the regex methods' common call shapes: `s.match(re)`,
// `s.search(re)`, `s.split(sep)` and `s.replace(pattern, replacement)`. The window starts
// with `this`. A user `Symbol.*` method, coercion or replacer may run JavaScript.
value_entry!(string_match_entry, string_match, this, pattern);
value_entry!(string_search_entry, string_search, this, pattern);
value_entry!(string_split_entry, string_split, this, separator);
value_entry!(string_replace_entry, string_replace, this, pattern, replacement);
static STRING_MATCH_SIG: NativeSig = callback_sig(string_match_entry as *const (), V2);
static STRING_SEARCH_SIG: NativeSig = callback_sig(string_search_entry as *const (), V2);
static STRING_SPLIT_SIG: NativeSig = callback_sig(string_split_entry as *const (), V2);
static STRING_REPLACE_SIG: NativeSig = callback_sig(string_replace_entry as *const (), V3);

/// `this` coerced to a string value.
fn this_str(rt: &mut Rt, args: &[Value]) -> PyResult<Gc<Str>> {
    let this = args[0];
    if let Some(text) = Gc::<Str>::exact(this) { return Ok(text); }
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, "String.prototype method called on null or undefined"));
    }
    let text = js_to_string(rt, this)?;
    Ok(Gc::<Str>::exact(text).expect("ToString returns a string"))
}

/// The UTF-16 units of `ToString(value)`.
fn units_of(rt: &mut Rt, value: Value) -> PyResult<Vec<u16>> {
    let text = js_to_string(rt, value)?;
    Ok(utf16_units(Gc::<Str>::exact(text).expect("ToString returns a string")))
}

/// The first index `>= from` where `needle` occurs in `haystack`.
fn find_units(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= haystack.len()).then_some(from);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&i| haystack[i..i + needle.len()] == *needle)
}


pub(super) fn string_char_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let at = to_integer(rt, arg(args, 1))?;
    if at >= 0.0 && let Some(unit) = string::utf16_char_at(rt, text, at as usize)? {
        return Ok(unit);
    }
    new_str(rt, "")
}

pub(super) fn string_char_code_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let index = arg(args, 1);
    let at = if index.is_int() {
        usize::try_from(index.as_int()).ok()
    } else {
        let number = to_integer(rt, index)?;
        (number >= 0.0).then_some(number as usize)
    };
    let unit = at.and_then(|i| string::utf16_unit_at(text, i));
    Ok(unit.map_or_else(|| Value::from_f64(f64::NAN), |unit| int_value(i64::from(unit))))
}

pub(super) fn string_code_point_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let at = to_integer(rt, arg(args, 1))?;
    let point = (at >= 0.0).then(|| string::utf16_code_point_at(text, at as usize)).flatten();
    Ok(point.map_or(Value::UNDEFINED, |point| int_value(i64::from(point))))
}

pub(super) fn string_slice(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let (start, end) = (arg(args, 1), arg(args, 2));
    if (start.is_int() || start.is_undefined()) && (end.is_int() || end.is_undefined()) {
        return string::utf16_slice(rt, text,
            if start.is_int() { start.as_int() } else { 0 },
            if end.is_int() { end.as_int() } else { i64::MAX });
    }
    let len = string::utf16_len(text);
    let start = relative(rt, start, len, 0)?;
    let end = relative(rt, end, len, len)?;
    string::utf16_substring(rt, text, start, end.max(start))
}

fn string_substring(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let (a, b) = (arg(args, 1), arg(args, 2));
    if (a.is_int() || a.is_undefined()) && (b.is_int() || b.is_undefined()) {
        return text_substring(rt, text, if a.is_int() { a.as_int() } else { 0 },
            if b.is_int() { b.as_int() } else { i64::MAX });
    }
    let len = string::utf16_len(text);
    let a = clamped(rt, a, len, 0)?;
    let b = clamped(rt, b, len, len)?;
    string::utf16_substring(rt, text, a.min(b), a.max(b))
}

/// `substring` on a primitive string and uncoerced integer bounds.
#[inline]
pub fn text_substring(rt: &mut Rt, text: Gc<Str>, start: i64, end: i64) -> PyResult<Value> {
    let len = string::utf16_len(text);
    let clamp = |bound: i64| usize::try_from(bound.max(0)).unwrap_or(usize::MAX).min(len);
    let (a, b) = (clamp(start), clamp(end));
    string::utf16_substring(rt, text, a.min(b), a.max(b))
}

fn string_substr(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let len = string::utf16_len(text);
    let start = relative(rt, arg(args, 1), len, 0)?;
    let count = clamped(rt, arg(args, 2), len - start, len - start)?;
    string::utf16_substring(rt, text, start, start + count)
}

pub(super) fn string_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let position = arg(args, 2);
    let (text, needle, from) = if (position.is_undefined() || position.is_int())
        && let Some(text) = Gc::<Str>::exact(arg(args, 0))
        && let Some(needle) = Gc::<Str>::exact(arg(args, 1))
    {
        let pos = if position.is_int() {
            usize::try_from(position.as_int().max(0)).unwrap_or(usize::MAX)
        } else { 0 };
        (text, needle, pos)
    } else {
        let text = this_str(rt, args)?;
        let needle = js_to_string(rt, arg(args, 1))?;
        let needle = Gc::<Str>::exact(needle).expect("ToString returns a string");
        let from = clamped(rt, position, string::utf16_len(text), 0)?;
        (text, needle, from)
    };
    Ok(string::utf16_find::<false>(text, needle, from).map_or_else(|| int_value(-1), index_value))
}

pub(super) fn string_last_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let needle = Gc::<Str>::exact(js_to_string(rt, arg(args, 1))?).expect("ToString returns a string");
    let position = js_to_number(rt, arg(args, 2))?;
    let len = string::utf16_len(text);
    let from = if position.is_nan() { len } else { (position as usize).min(len) };
    let found = string::utf16_find::<true>(text, needle, from);
    Ok(found.map_or_else(|| int_value(-1), index_value))
}


/// `text.startsWith(needle)` (or `endsWith`, `suffix`) without a position: UTF-16 units
/// compared, as the method does for string arguments.
pub fn has_affix(text: Gc<Str>, needle: Gc<Str>, suffix: bool) -> bool {
    string::utf16_affix(text, needle, if suffix { string::utf16_len(text) } else { 0 }, suffix)
}

enum Search { Includes, Starts, Ends }

fn search_predicate(rt: &mut Rt, args: &[Value], mode: Search) -> PyResult<Value> {
    // String primitives neither coerce nor consult @@match. The kernels clamp
    // integer positions, including an empty pattern past the end. Other values
    // keep the general protocols below, in specification order.
    let position = arg(args, 2);
    if (position.is_undefined() || position.is_int())
        && let Some(text) = Gc::<Str>::exact(arg(args, 0))
        && let Some(needle) = Gc::<Str>::exact(arg(args, 1))
    {
        let pos = if position.is_int() { position.as_int().max(0) as usize }
            else if matches!(mode, Search::Ends) { string::utf16_len(text) } else { 0 };
        return Ok(Value::from_bool(match mode {
            Search::Starts | Search::Ends => string::utf16_affix(text, needle, pos, matches!(mode, Search::Ends)),
            Search::Includes => string::utf16_contains(text, needle, pos),
        }));
    }
    let text = this_str(rt, args)?;
    if is_regexp_like(rt, arg(args, 1))? {
        let method = match mode { Search::Includes => "includes", Search::Starts => "startsWith", Search::Ends => "endsWith" };
        return Err(type_error(rt, format_args!("Argument to String.prototype.{method} cannot be a RegExp")));
    }
    let needle = Gc::<Str>::exact(js_to_string(rt, arg(args, 1))?).expect("ToString returns a string");
    let len = string::utf16_len(text);
    let pos = clamped(rt, arg(args, 2), len, if matches!(mode, Search::Ends) { len } else { 0 })?;
    let result = match mode {
        Search::Includes => string::utf16_contains(text, needle, pos),
        Search::Starts => string::utf16_affix(text, needle, pos, false),
        Search::Ends => string::utf16_affix(text, needle, pos, true),
    };
    Ok(Value::from_bool(result))
}

pub(super) fn string_includes(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> { search_predicate(rt, args, Search::Includes) }
fn string_starts_with(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> { search_predicate(rt, args, Search::Starts) }
fn string_ends_with(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> { search_predicate(rt, args, Search::Ends) }

/// The two ordinary prototype dictionaries a trace may guard for a primitive
/// `split` separator with no `@@split` method. Decline nonstandard chains or
/// unversioned dictionaries. Symbols are exact identity keys.
pub fn string_split_prototypes(rt: &Rt) -> Option<[Gc<Dict>; 2]> {
    let string = Gc::<Dict>::exact(super::state_rt(rt, &JS_STRING_PROTO_KEY))?;
    let object = Gc::<Dict>::exact(super::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    if super::properties::prototype_or_default(rt, string) != object.value(rt) {
        return None;
    }
    let key = super::symbols::matcher(rt, Matcher::Split);
    for proto in [string, object] {
        if matches!(proto.keys_version.get(), 0 | dict::KEYS_UNCACHEABLE) { return None; }
        let mut cursor = 0;
        while let Some((k, _)) = dict::next_item(proto, &mut cursor) {
            if k == key { return None; }
        }
    }
    Some([string, object])
}

pub(super) fn string_split(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = delegate_to_matcher(rt, args, Matcher::Split, "split", &[arg(args, 2)])? {
        return Ok(result);
    }
    let this = this_str(rt, args)?;
    let separator = arg(args, 1);
    let limit = if arg(args, 2).is_undefined() {
        usize::MAX
    } else {
        usize::try_from(super::js_to_uint32(rt, args[2])?).unwrap_or(usize::MAX)
    };
    if is_regexp(rt, separator) {
        let this = this.value(rt);
        return regexp_split(rt, separator, this, limit);
    }
    if separator.is_undefined() {
        return if limit == 0 { list::from_slice(rt, &[]) } else { list::from_slice(rt, &[this.value(rt)]) };
    }
    let separator = js_to_string(rt, separator)?;
    if limit == 0 { return list::from_slice(rt, &[]); }
    let needle = Gc::<Str>::exact(separator).expect("ToString returns a string");
    string::utf16_split(rt, this, needle, limit)
}

/// The complete Latin-1 subset of ECMAScript WhiteSpace and LineTerminator.
fn latin1_space(byte: u8) -> bool {
    matches!(byte, b'\t'..=b'\r' | b' ' | 0xa0)
}

/// Trims `this` at the start and/or end.
fn trim(rt: &mut Rt, args: &[Value], start: bool, end: bool) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    if let Some(bytes) = string::narrow_units(&text) {
        let lo = if start { bytes.iter().take_while(|&&b| latin1_space(b)).count() } else { 0 };
        let hi = if end { bytes.len() - bytes[lo..].iter().rev().take_while(|&&b| latin1_space(b)).count() } else { bytes.len() };
        if lo == 0 && hi == bytes.len() { return Ok(text.value(rt)); }
        return string::substring(rt, text, lo, hi);
    }
    // Every JS whitespace is a BMP code point, so trimming whole code points trims the same
    // UTF-16 units; `substring` returns `text` itself when nothing is trimmed.
    let space = |&cp: &u32| char::from_u32(cp).is_some_and(is_js_space);
    let len = string::len(text);
    let lo = if start { string::code_points(text).take_while(space).count() } else { 0 };
    let hi = if end { len - string::code_points(text).skip(lo).rev().take_while(space).count() } else { len };
    string::substring(rt, text, lo, hi)
}

pub(super) fn string_trim(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, args, true, true)
}

fn string_trim_start(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, args, true, false)
}

fn string_trim_end(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, args, false, true)
}

/// `toUpperCase` / `toLowerCase`: the full locale-insensitive Unicode mapping (special
/// casing and Final_Sigma included; lone surrogates pass through). Scans to the first code
/// point that changes and returns the string itself when none does, else builds the result
/// once from there.
fn change_case(rt: &mut Rt, args: &[Value], upper: bool) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    string::change_case(rt, text, upper)
}

pub(super) fn string_upper(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    change_case(rt, args, true)
}

pub(super) fn string_lower(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    change_case(rt, args, false)
}

/// Expands a JS replacement template (`$$`, `$&`, `` $` ``, `$'`) for a string match.
fn expand_template<T: Copy + Into<u16>>(out: &mut Vec<T>, template: &[T], subject: &[T], at: usize, matched: usize) {
    let mut index = 0;
    while index < template.len() {
        let unit = template[index];
        if unit.into() == u16::from(b'$') && index + 1 < template.len() {
            let next = template[index + 1];
            match u8::try_from(Into::<u16>::into(next)).unwrap_or(0) {
                b'$' => out.push(unit),
                b'&' => out.extend_from_slice(&subject[at..at + matched]),
                b'`' => out.extend_from_slice(&subject[..at]),
                b'\'' => out.extend_from_slice(&subject[at + matched..]),
                _ => {
                    out.push(unit);
                    index += 1;
                    continue;
                }
            }
            index += 2;
            continue;
        }
        out.push(unit);
        index += 1;
    }
}

/// `replace`/`replaceAll` with a string pattern.
fn replace_string(rt: &mut Rt, args: &[Value], all: bool) -> PyResult<Value> {
    let this = this_str(rt, args)?;
    let pattern = arg(args, 1);
    let replacement = arg(args, 2);
    if is_regexp(rt, pattern) {
        let subject = this.value(rt);
        return regexp_replace(rt, pattern, subject, replacement, all);
    }
    if this.value(rt) == args[0] && let Some(needle) = Gc::<Str>::exact(pattern) {
        return replace_literal(rt, this, needle, replacement, all);
    }
    // A receiver or pattern coerced by user code need not be retained by the original args.
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, this.value(rt));
        let matched = js_to_string(rt, pattern)?;
        roots.set(1, matched);
        let needle = Gc::<Str>::exact(matched).expect("ToString returns a string");
        replace_literal(rt, this, needle, replacement, all)
    })
}

fn replace_literal(rt: &mut Rt, this: Gc<Str>, needle: Gc<Str>, replacement: Value, all: bool) -> PyResult<Value> {
    let functional = is_callable(rt, replacement);
    let template = if functional { None } else {
        Some(Gc::<Str>::exact(js_to_string(rt, replacement)?).expect("ToString returns a string"))
    };
    if let Some(text) = template && let (Some(bytes), Some(pattern), Some(repl)) = (
        string::narrow_units(&this), string::narrow_units(&needle), string::narrow_units(&text),
    ) {
        let Some(mut found) = string::find_str_from(this, needle, 0) else { return Ok(this.value(rt)); };
        let literal = !repl.contains(&b'$');
        let mut out = Vec::with_capacity(bytes.len());
        let mut start = 0;
        loop {
            out.extend_from_slice(&bytes[start..found]);
            if literal { out.extend_from_slice(repl); } else { expand_template(&mut out, repl, bytes, found, pattern.len()); }
            start = found + pattern.len();
            let search = start + usize::from(pattern.is_empty());
            if !all || search > bytes.len() { break; }
            let Some(next) = string::find_str_from(this, needle, search) else { break; };
            found = next;
        }
        out.extend_from_slice(&bytes[start..]);
        return string::from_latin1(rt, &out);
    }
    let batch = all && functional && {
        let length = string::utf16_len(this);
        let width = string::utf16_len(needle);
        let possible = length.checked_sub(width).map_or(0, |rest| 1 + rest / width.max(1));
        super::selfhosted::direct_callback(rt, replacement, Value::UNDEFINED, possible)
    };
    if batch && let Some(bytes) = string::narrow_units(&this) && string::narrow_units(&needle).is_some() {
        return replace_literal_callbacks(rt, this, needle, replacement, bytes,
            |from| string::find_str_from(this, needle, from), string::from_latin1);
    }
    // A miss returns the receiver: find it in place before transcoding either string.
    if string::utf16_find::<false>(this, needle, 0).is_none() { return Ok(this.value(rt)); }
    let units = utf16_units(this);
    let pattern = utf16_units(needle);
    if batch {
        return replace_literal_callbacks(rt, this, needle, replacement, &units,
            |from| find_units(&units, &pattern, from), from_utf16);
    }
    let matched = needle.value(rt);
    let needle = pattern;
    let Some(mut found) = find_units(&units, &needle, 0) else { return Ok(this.value(rt)); };
    let template = template.map(utf16_units).unwrap_or_default();
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut start = 0;
    loop {
        out.extend_from_slice(&units[start..found]);
        if functional {
            let subject = this.value(rt);
            let result = call_this(rt, replacement, Value::UNDEFINED, &[matched, index_value(found), subject])?;
            out.extend(units_of(rt, result)?);
        } else {
            expand_template(&mut out, &template, &units, found, needle.len());
        }
        start = found + needle.len();
        let search = start + usize::from(needle.is_empty());
        if !all || search > units.len() { break; }
        let Some(next) = find_units(&units, &needle, search) else { break };
        found = next;
    }
    out.extend_from_slice(&units[start.min(units.len())..]);
    from_utf16(rt, &out)
}

/// Collect only offsets for admission. On decline consume them natively, without
/// allocating the bytecode argument list or a guest string for every unmatched gap.
fn replace_literal_callbacks<U: Copy + Into<u16>>(
    rt: &mut Rt, text: Gc<Str>, needle: Gc<Str>, callback: Value, units: &[U],
    find: impl Fn(usize) -> Option<usize>, slice: impl Fn(&mut Rt, &[U]) -> PyResult<Value>,
) -> PyResult<Value> {
    static KERNEL: super::selfhosted::CallbackKernel =
        super::selfhosted::CallbackKernel::new("internal:callback-replace", "replaceLiteral");
    let width = string::utf16_len(needle);
    let mut offsets = Vec::new();
    let mut search = 0;
    while search <= units.len() && let Some(at) = find(search) {
        offsets.push(at);
        search = at + width.max(1);
    }
    if offsets.is_empty() { return Ok(text.value(rt)); }
    let matched = needle.value(rt);
    let subject = text.value(rt);
    let mut start = 0;
    let Some(kernel) = KERNEL.select(rt, callback, Value::UNDEFINED, offsets.len())? else {
        let mut out = Vec::with_capacity(units.len());
        for at in offsets {
            out.extend(units[start..at].iter().copied().map(Into::<u16>::into));
            let result = call_this(rt, callback, Value::UNDEFINED, &[matched, index_value(at), subject])?;
            out.extend(units_of(rt, result)?);
            start = at + width;
        }
        out.extend(units[start..].iter().copied().map(Into::<u16>::into));
        return from_utf16(rt, &out);
    };
    // Private dense list: alternate gaps and offsets, followed by the tail.
    // The kernel replaces offsets in place, coercing each callback result before the next.
    let count = offsets.len() * 2 + 1;
    let parts = list::with_capacity(rt, count)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, parts.value(rt));
        for at in offsets {
            let gap = slice(rt, &units[start..at])?;
            list::append(rt, parts, gap)?;
            list::append(rt, parts, index_value(at))?;
            start = at + width;
        }
        let tail = slice(rt, &units[start..])?;
        list::append(rt, parts, tail)?;
        kernel.call(rt, &[callback, roots[0], matched, subject])?;
        super::regexp::join_replacement(rt, parts, count)
    })
}

fn string_replace(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = delegate_to_matcher(rt, args, Matcher::Replace, "replace", &[arg(args, 2)])? {
        return Ok(result);
    }
    replace_string(rt, args, false)
}

fn string_replace_all(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let pattern = arg(args, 1);
    if !is_regexp(rt, pattern) && is_regexp_like(rt, pattern)? {
        let key = super::name(rt, "flags")?;
        let flags = get_prop(rt, pattern, key)?;
        if flags.is_none() || flags.is_undefined() {
            return Err(type_error(rt, "String.prototype.replaceAll argument must not be a non-global regular expression"));
        }
        let flags = to_text(rt, flags)?;
        if !flags.contains('g') {
            return Err(type_error(rt, "String.prototype.replaceAll argument must not be a non-global regular expression"));
        }
    }
    if let Some(result) = delegate_to_matcher(rt, args, Matcher::Replace, "replaceAll", &[arg(args, 2)])? {
        return Ok(result);
    }
    replace_string(rt, args, true)
}

fn string_repeat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let count = arg(args, 1);
    if let Some(text) = Gc::<Str>::exact(args[0]) {
        return repeat_string(rt, text, count);
    }
    let text = this_str(rt, args)?;
    // Count conversion can call user code. A coerced receiver is not necessarily
    // reachable from the arguments, unlike the exact string on the fast path.
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, text.value(rt));
        repeat_string(rt, text, count)
    })
}

fn repeat_string(rt: &mut Rt, text: Gc<Str>, count: Value) -> PyResult<Value> {
    let count = to_integer(rt, count)?;
    if count < 0.0 || count.is_infinite() {
        return Err(range_error(rt, format_args!("Invalid count value: {}", number_to_text(count))));
    }
    repeat_text(rt, text, count as usize)
}

/// Repeats a rooted string after JS count conversion, for native and compiled callers.
///
/// # Errors
/// Raises `RangeError` above the UTF-16 length limit, or propagates allocation failure.
pub fn repeat_text(rt: &mut Rt, text: Gc<Str>, count: usize) -> PyResult<Value> {
    // At most two UTF-16 units per stored point; only scan astral text when the
    // upper bound can actually exceed the JS limit.
    const LIMIT: usize = 1 << 29;
    let points = string::len(text).saturating_mul(count);
    if points > LIMIT || (points > LIMIT / 2 && string::utf16_len(text).saturating_mul(count) > LIMIT) {
        return Err(range_error(rt, "Invalid string length"));
    }
    string::repeat_utf16(rt, text, count)
}

/// The longest string `padStart`/`padEnd` make, in UTF-16 units: V8's `String::kMaxLength`.
const PAD_LIMIT: usize = (1 << 29) - 24;

/// `padStart`/`padEnd`.
fn pad(rt: &mut Rt, args: &[Value], at_start: bool) -> PyResult<Value> {
    if args[0].is_none() || args[0].is_undefined() {
        let method = if at_start { "padStart" } else { "padEnd" };
        return Err(type_error(rt, format_args!("String.prototype.{method} called on null or undefined")));
    }
    let text = this_str(rt, args)?;
    let current = string::utf16_len(text);
    let target = match arg(args, 1) {
        length if length.is_int() => usize::try_from(length.as_int()).unwrap_or(0),
        length => to_integer(rt, length)? as usize,
    };
    if target <= current { return Ok(text.value(rt)); }
    let filler = arg(args, 2);
    if filler.is_undefined() {
        // The default filler is one space: no string to make or look up for Latin-1 text.
        if target > PAD_LIMIT { return Err(range_error(rt, "Invalid string length")); }
        if let Some(padded) = string::padded_latin1(rt, text, b" ", target - current, at_start) {
            return padded;
        }
    }
    let fill = if filler.is_undefined() { super::name(rt, " ")? } else { js_to_string(rt, filler)? };
    let fill = Gc::<Str>::exact(fill).expect("ToString returns a string");
    if string::len(fill) == 0 { return Ok(text.value(rt)); }
    if target > PAD_LIMIT { return Err(range_error(rt, "Invalid string length")); }
    let missing = target - current;
    if let Some(padded) = string::padded(rt, text, fill, missing, at_start) {
        return padded;
    }
    let units = utf16_units(text);
    let filler = utf16_units(fill);
    let mut joined = Vec::with_capacity(target);
    if !at_start { joined.extend_from_slice(&units); }
    joined.extend(filler.iter().copied().cycle().take(missing));
    if at_start { joined.extend_from_slice(&units); }
    from_utf16(rt, &joined)
}

pub(super) fn string_pad_start(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    pad(rt, args, true)
}

pub(super) fn string_pad_end(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    pad(rt, args, false)
}

fn string_concat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    abi::rooted(rt, args.len() + 1, |rt, roots| {
        let this = this_str(rt, args)?;
        roots.set(0, this.value(rt));
        for (index, &value) in args.iter().enumerate().skip(1) {
            roots.set(index, js_to_string(rt, value)?);
        }
        let sep = new_str(rt, "")?;
        roots.set(args.len(), sep);
        string::join_utf16(rt, Gc::<Str>::exact(sep).expect("empty string"), &roots[..args.len()])
    })
}

pub(super) fn string_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let n = to_integer(rt, arg(args, 1))?;
    let at = if n < 0.0 { string::utf16_len(text) as f64 + n } else { n };
    if at < 0.0 { return Ok(Value::UNDEFINED); }
    Ok(string::utf16_char_at(rt, text, at as usize)?.unwrap_or(Value::UNDEFINED))
}

fn string_match(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = delegate_to_matcher(rt, args, Matcher::Match, "match", &[])? {
        return Ok(result);
    }
    let this = this_str(rt, args)?.value(rt);
    regexp_match(rt, arg(args, 1), this)
}

fn string_match_all(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = delegate_to_matcher(rt, args, Matcher::MatchAll, "matchAll", &[])? {
        return Ok(result);
    }
    let this = this_str(rt, args)?.value(rt);
    super::regexp::regexp_match_all(rt, arg(args, 1), this)
}

fn string_search(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(result) = delegate_to_matcher(rt, args, Matcher::Search, "search", &[])? {
        return Ok(result);
    }
    let this = this_str(rt, args)?.value(rt);
    regexp_search(rt, arg(args, 1), this)
}

/// `RequireObjectCoercible(this)` of `String.prototype.<method>`.
fn require_coercible(rt: &mut Rt, this: Value, method: &str) -> PyResult<()> {
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, format_args!("String.prototype.{method} requires that |this| not be null or undefined")));
    }
    Ok(())
}

/// The protocol step of `match`/`matchAll`/`replace`/`replaceAll`/`search`/`split`: an
/// object argument (`args[1]`) with a `Symbol.<which>` method answers with
/// `method.call(argument, this, ...rest)`; the receiver is not converted to a string. A
/// native RegExp without such a method of its own or inherited is left to the RegExp
/// engine.
fn delegate_to_matcher(rt: &mut Rt, args: &[Value], which: Matcher, method: &str, rest: &[Value]) -> PyResult<Option<Value>> {
    require_coercible(rt, args[0], method)?;
    let target = arg(args, 1);
    if is_primitive(target) || super::symbols::is_symbol(rt, target) || super::regexp::builtin_protocol(rt, target)? {
        return Ok(None);
    }
    let key = super::symbols::matcher(rt, which);
    let matcher = get_prop(rt, target, key)?;
    if matcher.is_undefined() || matcher.is_none() {
        return Ok(None);
    }
    callable(rt, matcher)?;
    let mut call_args = Vec::with_capacity(1 + rest.len());
    call_args.push(args[0]);
    call_args.extend_from_slice(rest);
    call_this(rt, matcher, target, &call_args).map(Some)
}

/// `IsRegExp(value)`: a `Symbol.match` property decides when defined, else whether it is a
/// native RegExp.
fn is_regexp_like(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if is_primitive(value) || super::symbols::is_symbol(rt, value) {
        return Ok(false);
    }
    let key = super::symbols::matcher(rt, Matcher::Match);
    let matcher = get_prop(rt, value, key)?;
    if !matcher.is_undefined() {
        return Ok(js_truthy(matcher));
    }
    Ok(is_regexp(rt, value))
}

/// Whether `units` holds no lone surrogate.
fn string_is_well_formed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    Ok(Value::from_bool(string::lone_surrogate(text).is_none()))
}

fn string_to_well_formed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    string::to_well_formed(rt, text)
}

/// `CreateHTML(this, tag, attribute, value)` (Annex B.2.2.2.1): `<tag attribute="value">S</tag>`
/// with `"` in the value escaped as `&quot;`.
fn create_html(rt: &mut Rt, args: &[Value], method: &str, tag: &str, attribute: Option<&str>) -> PyResult<Value> {
    require_coercible(rt, args[0], method)?;
    let text = this_str(rt, args)?;
    let mut out: Vec<u16> = Vec::with_capacity(string::len(text) + 2 * tag.len() + 5);
    out.push(u16::from(b'<'));
    out.extend(tag.encode_utf16());
    if let Some(attribute) = attribute {
        let value = units_of(rt, arg(args, 1))?;
        out.push(u16::from(b' '));
        out.extend(attribute.encode_utf16());
        out.extend("=\"".encode_utf16());
        for unit in value {
            if unit == u16::from(b'"') {
                out.extend("&quot;".encode_utf16());
            } else {
                out.push(unit);
            }
        }
        out.push(u16::from(b'"'));
    }
    out.push(u16::from(b'>'));
    string::extend_utf16_units(&mut out, text);
    out.extend("</".encode_utf16());
    out.extend(tag.encode_utf16());
    out.push(u16::from(b'>'));
    from_utf16(rt, &out)
}

fn string_anchor(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "anchor", "a", Some("name"))
}

fn string_big(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "big", "big", None)
}

fn string_blink(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "blink", "blink", None)
}

fn string_bold(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "bold", "b", None)
}

fn string_fixed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "fixed", "tt", None)
}

fn string_fontcolor(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "fontcolor", "font", Some("color"))
}

fn string_fontsize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "fontsize", "font", Some("size"))
}

fn string_italics(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "italics", "i", None)
}

fn string_link(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "link", "a", Some("href"))
}

fn string_small(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "small", "small", None)
}

fn string_strike(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "strike", "strike", None)
}

fn string_sub(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "sub", "sub", None)
}

fn string_sup(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    create_html(rt, args, "sup", "sup", None)
}

/// `String.prototype.normalize(form = "NFC")` over the string's code points (lone
/// surrogates pass through unchanged).
fn string_normalize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = this_str(rt, args)?;
    let form = match arg(args, 1) {
        v if v.is_undefined() => unicode::normalization::Form::Nfc,
        v => {
            let name = to_text(rt, v)?;
            match name.as_str() {
                "NFC" => unicode::normalization::Form::Nfc,
                "NFD" => unicode::normalization::Form::Nfd,
                "NFKC" => unicode::normalization::Form::Nfkc,
                "NFKD" => unicode::normalization::Form::Nfkd,
                _ => return Err(range_error(rt, "argument does not match any normalization form")),
            }
        }
    };
    if string::is_ascii(text) {
        return Ok(text.value(rt));
    }
    let points: Vec<u32> = string::code_points(text).collect();
    if unicode::normalization::quick_check(form, &points, true) == unicode::normalization::QuickCheck::Yes {
        return Ok(text.value(rt));
    }
    let mut out = Vec::with_capacity(points.len());
    unicode::normalization::normalize(form, unicode::normalization::Version::Current, &points, &mut out);
    string::from_code_points(rt, &out)
}

value_entry!(locale_compare_typed, string_locale_compare, this, that);
static LOCALE_COMPARE_SIG: objects::NativeSig = comparison_sig(locale_compare_typed as *const ());

/// `String.prototype.localeCompare(that, locales, options)` (JSC's
/// `stringProtoFuncLocaleCompare`): `ToString` of the receiver and of `that`, then the
/// collator comparison, which reads `locales` and `options` only after both conversions.
fn string_locale_compare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = args[0];
    let that = arg(args, 1);
    if this.is_str() && that.is_str() {
        return super::intl::locale_compare(rt, this, that, arg(args, 2), arg(args, 3));
    }
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, "String.prototype.localeCompare requires that |this| not be null or undefined"));
    }
    abi::rooted(rt, 1, |rt, roots| {
        let text = js_to_string(rt, this)?;
        roots.set(0, text);
        let that = js_to_string(rt, arg(args, 1))?;
        let text = roots[0];
        super::intl::locale_compare(rt, text, that, arg(args, 2), arg(args, 3))
    })
}

/// `String.prototype.toLocaleUpperCase(locales)`.
fn string_locale_upper(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    locale_case(rt, args, true)
}

/// `String.prototype.toLocaleLowerCase(locales)`.
fn string_locale_lower(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    locale_case(rt, args, false)
}

/// JSC's `toLocaleCase`: without `locales` the default locale (`en-US`) has no
/// language-sensitive mapping, so the result is the root conversion (`toUpperCase` /
/// `toLowerCase`); otherwise `Intl` picks the locale and ICU maps the text.
fn locale_case(rt: &mut Rt, args: &[Value], upper: bool) -> PyResult<Value> {
    let this = args[0];
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, "Type error"));
    }
    let locales = arg(args, 1);
    if locales.is_undefined() {
        return change_case(rt, args, upper);
    }
    let text = js_to_string(rt, this)?;
    super::intl::to_locale_case(rt, text, locales, upper)
}

/// `String.prototype.toString`/`valueOf`: `thisStringValue(this)`.
fn string_value_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    super::globals::string_value(rt, args[0])
        .ok_or_else(|| type_error(rt, "Type error"))
}

// ---------------------------------------------------------------------------------------
// Object.prototype.
// ---------------------------------------------------------------------------------------

pub(super) static OBJECT_METHODS: &[MethodDef] = &js_receivers([
    method("hasOwnProperty", object_has_own_property)
        .as_intrinsic(objects::Intrinsic::JsHasOwnProperty).with_sig(&super::globals::HAS_OWN_PROPERTY_SIG),
    method("isPrototypeOf", object_is_prototype_of),
    method("propertyIsEnumerable", object_property_is_enumerable),
    method("toString", object_to_string).with_js_length(0),
    method("toLocaleString", object_to_string).with_js_length(0),
    method("valueOf", object_value_of).with_js_length(0),
]);

/// Whether `obj` has the own property `key`.
pub fn has_own(rt: &mut Rt, obj: Value, key: Value) -> PyResult<bool> {
    if key.is_str() && let Some(storage) = super::exact_js_dict(rt, obj)
        && let Some(hit) = dict::find_fast(rt, storage, key)
    {
        return Ok(hit.is_some() || super::lazy_globals::pending(rt, obj, key));
    }
    if super::proxy::is_proxy(rt, obj) {
        let key = super::properties::key(rt, key)?;
        return Ok(super::proxy::own_property(rt, obj, key)?.is_some());
    }
    if let Some(text) = Gc::<Str>::exact(key) && super::ordinary_instance(rt, obj)
        && objects::attrs::key_index(rt.type_of(obj), text)
            .is_some_and(|index| instance::inline_value(obj, index as u32).is_some())
    {
        return Ok(true);
    }
    if super::ordinary_instance(rt, obj) || super::class_prototype::uses_class_prototype_protocol(rt, obj)
        || super::function_props::js_function(obj).is_some()
    {
        let key = super::properties::key(rt, key)?;
        return Ok(super::properties::reflect_own(rt, obj, key)?.is_some());
    }
    if let Some(items) = Gc::<List>::exact(obj) {
        let key = super::properties::key(rt, key)?;
        return Ok(super::array_props::reflect_own(rt, items, key)?.is_some());
    }
    if super::symbols::is_symbol(rt, key) {
        return Ok(super::symbols::own_value(rt, obj, key)?.is_some());
    }
    if let Some(has) = super::typed_array::has_property(rt, obj, key, true)? {
        return Ok(has);
    }
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let key = super::properties::key(rt, key)?;
        return super::properties::has_own(rt, storage, key);
    }
    if super::native_props::applies(rt, obj) {
        let key = super::properties::key(rt, key)?;
        return Ok(super::properties::reflect_own(rt, obj, key)?.is_some());
    }
    let text = js_to_string(rt, key)?;
    let keys = super::own_keys(rt, obj)?;
    Ok((0..list::len(keys)).any(|i| js_strict_eq(item(keys, i), text)))
}

pub(super) fn object_has_own_property(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = arg(args, 0);
    if this.is_none() || this.is_undefined() {
        super::properties::key(rt, arg(args, 1))?;
        return Err(type_error(rt, "Cannot convert undefined or null to object"));
    }
    Ok(Value::from_bool(has_own(rt, this, arg(args, 1))?))
}

fn object_property_is_enumerable(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let key = super::properties::key(rt, arg(args, 1))?;
    let own = super::properties::reflect_own(rt, args[0], key)?;
    Ok(Value::from_bool(own.is_some_and(super::properties::Property::enumerable)))
}

/// The getter of `Object.prototype.__proto__` (Annex B): `[[GetPrototypeOf]]` of `this`.
static PROTO_GET: MethodDef = MethodDef::method(
    "get __proto__",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: object_proto_get },
)
.with_js_receiver();

/// The setter of `Object.prototype.__proto__` (Annex B): `[[SetPrototypeOf]]` of an object
/// `this` to an object or `null`; anything else is ignored.
static PROTO_SET: MethodDef = MethodDef::method(
    "set __proto__",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: object_proto_set },
)
.with_js_receiver()
.with_js_length(1);

fn object_proto_get(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = arg(args, 0);
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, "Cannot convert undefined or null to object"));
    }
    super::proxy::get_prototype_of(rt, this)
}

fn object_proto_set(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (this, proto) = (arg(args, 0), arg(args, 1));
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, "Cannot convert undefined or null to object"));
    }
    if !super::is_js_object(this) || (!proto.is_none() && !super::is_js_object(proto)) {
        return Ok(Value::UNDEFINED);
    }
    if super::proxy::is_proxy(rt, this) {
        if !super::proxy::set_prototype_of(rt, this, proto)? {
            return Err(type_error(rt, "Object.prototype.__proto__ setter failed"));
        }
        return Ok(Value::UNDEFINED);
    }
    if let Err(message) = super::properties::object_set_prototype(rt, this, proto)? {
        return Err(super::properties::set_prototype_error(rt, this, message));
    }
    Ok(Value::UNDEFINED)
}

fn object_is_prototype_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut current = arg(args, 1);
    if !super::is_js_object(current) || !super::is_js_object(args[0]) {
        return Ok(Value::FALSE);
    }
    for _ in 0..10_000 {
        current = super::proxy::get_prototype_of(rt, current)?;
        if !super::is_js_object(current) {
            break;
        }
        if current == args[0] {
            return Ok(Value::TRUE);
        }
    }
    Ok(Value::FALSE)
}

/// Formats the JavaScript built-in tag, honoring `Symbol.toStringTag`.
pub(super) fn object_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = args[0];
    if value.is_undefined() {
        return new_str(rt, "[object Undefined]");
    }
    if value.is_none() {
        return new_str(rt, "[object Null]");
    }
    let this = super::globals::to_object(rt, value)?;
    with_converted(rt, value, this, |rt, this| {
        let tag = if this.is_list() {
            "Array"
        } else if super::arguments::items(rt, this).is_some() {
            "Arguments"
        } else if super::date::is_date(rt, this) {
            "Date"
        } else if super::regexp::is_regexp(rt, this) {
            "RegExp"
        } else if super::globals::string_object_data(rt, this).is_some() {
            "String"
        } else if super::globals::number_object_data(rt, this).is_some() {
            "Number"
        } else if super::globals::is_boolean_object(rt, this) {
            "Boolean"
        } else if super::proxy::is_proxy(rt, this) && super::proxy::is_array(rt, this)? {
            "Array"
        } else if super::globals::is_error(rt, this) {
            "Error"
        } else if is_callable(rt, this) {
            "Function"
        } else {
            "Object"
        };
        let key = super::symbols::to_string_tag(rt);
        if let Some(tag) = Gc::<Str>::exact(get_prop(rt, this, key)?) {
            return new_str(rt, &format!("[object {}]", rust_text(tag)));
        }
        new_str(rt, &format!("[object {tag}]"))
    })
}

fn object_value_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    super::globals::to_object(rt, args[0])
}

// ---------------------------------------------------------------------------------------
// Number.prototype.
// ---------------------------------------------------------------------------------------

static NUMBER_METHODS: &[MethodDef] = &js_receivers([
    method("toFixed", number_to_fixed),
    method("toString", number_to_string),
    method("toLocaleString", number_to_locale_string).with_js_length(0),
    method("toPrecision", number_to_precision),
    method("toExponential", number_to_exponential),
    method("valueOf", number_value_of).with_js_length(0),
]);

/// `this` as a double.
fn this_number(rt: &mut Rt, args: &[Value]) -> PyResult<f64> {
    let this = super::globals::number_value_of(rt, args[0]).unwrap_or(args[0]);
    if !(this.is_int() || this.is_float() || this.is_bigint()) {
        let kind = super::ops_helpers::js_typeof(rt, this)?;
        let kind = to_text(rt, kind)?;
        return Err(type_error(rt, format_args!("thisNumberValue called on incompatible {kind}")));
    }
    js_to_number(rt, this)
}

/// A digit count argument in `lo..=100`.
fn digits(rt: &mut Rt, value: Value, lo: f64, what: &str) -> PyResult<usize> {
    let n = to_integer(rt, value)?;
    if !(lo..=100.0).contains(&n) {
        return Err(range_error(rt, format_args!("{what} argument must be between {lo} and 100")));
    }
    let n = n as usize;
    Ok(n)
}

fn number_to_fixed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    let places = digits(rt, arg(args, 1), 0.0, "toFixed() digits")?;
    super::decimal::fixed(rt, x, places)
}

fn number_to_exponential(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    let places = arg(args, 1);
    let places = if places.is_undefined() { None } else { Some(to_integer(rt, places)?) };
    if !x.is_finite() {
        return decimal_number_string(rt, x);
    }
    let places = match places {
        Some(n) if !(0.0..=100.0).contains(&n) => {
            return Err(range_error(rt, "toExponential() argument must be between 0 and 100"));
        }
        Some(n) => Some(n as usize),
        None => None,
    };
    super::decimal::significant(rt, x, places.map(|p| p + 1), true)
}

fn number_to_precision(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    if arg(args, 1).is_undefined() {
        return decimal_number_string(rt, x);
    }
    let precision = to_integer(rt, args[1])?;
    if !x.is_finite() {
        return decimal_number_string(rt, x);
    }
    if !(1.0..=100.0).contains(&precision) {
        return Err(range_error(rt, "toPrecision() argument must be between 1 and 100"));
    }
    super::decimal::significant(rt, x, Some(precision as usize), false)
}

/// `Number.prototype.toString(radix)` for radixes other than 10: V8's
/// `DoubleToRadixCString`, the shortest digits that still read back as `x`.
pub fn radix_text(x: f64, radix: u32) -> String {
    if !x.is_finite() || x == 0.0 {
        return number_to_text(x);
    }
    let digit = |d: u32| char::from_digit(d, radix).unwrap_or('0');
    let value = x.abs();
    let base = f64::from(radix);
    let mut integer = value.floor();
    let mut fraction = value - integer;
    // Half the distance to the next double: digits below it no longer change the value.
    let mut delta = (0.5 * (f64::from_bits(value.to_bits() + 1) - value)).max(f64::from_bits(1));
    let mut fraction_digits = String::new();
    if fraction >= delta {
        loop {
            fraction *= base;
            delta *= base;
            let d = fraction as u32;
            fraction_digits.push(digit(d));
            fraction -= f64::from(d);
            if (fraction > 0.5 || (fraction == 0.5 && d & 1 == 1)) && fraction + delta > 1.0 {
                // Round up, carrying through trailing maximal digits into the integer.
                loop {
                    let Some(last) = fraction_digits.pop() else {
                        integer += 1.0;
                        break;
                    };
                    let d = last.to_digit(radix).expect("radix digit");
                    if d + 1 < radix {
                        fraction_digits.push(digit(d + 1));
                        break;
                    }
                }
                break;
            }
            if fraction < delta {
                break;
            }
        }
    }
    let mut int_digits = Vec::new();
    // Digits below the precision of a large integer are zeros.
    while (((integer / base).to_bits() >> 52) & 0x7ff) > 1075 {
        integer /= base;
        int_digits.push('0');
    }
    loop {
        let remainder = integer % base;
        int_digits.push(digit(remainder as u32));
        integer = (integer - remainder) / base;
        if integer <= 0.0 {
            break;
        }
    }
    let mut text: String = if x < 0.0 { "-".into() } else { String::new() };
    text.extend(int_digits.iter().rev());
    if !fraction_digits.is_empty() {
        text.push('.');
        text.push_str(&fraction_digits);
    }
    text
}

fn number_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    let radix = if arg(args, 1).is_undefined() { 10.0 } else { to_integer(rt, args[1])? };
    if !(2.0..=36.0).contains(&radix) {
        return Err(range_error(rt, "toString() radix argument must be between 2 and 36"));
    }
    let radix = radix as u32;
    if radix == 10 {
        return decimal_number_string(rt, x);
    }
    if !x.is_finite() || x == 0.0 {
        return decimal_number_string(rt, x);
    }
    new_str(rt, &radix_text(x, radix))
}

/// `Number.prototype.toLocaleString(locales, options)`: JSC's `numberProtoFuncToLocaleString`,
/// formatting with an `Intl.NumberFormat` (the cached default one when both arguments are
/// undefined, the cached one of the last locale string when only a locale string is given).
fn number_to_locale_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = args[0];
    if !(this.is_int() || this.is_float() || this.is_bigint()) {
        let kind = super::js_typeof(rt, this)?;
        let kind = Gc::<Str>::exact(kind).map_or_else(String::new, rust_text);
        return Err(type_error(rt, format_args!("thisNumberValue called on incompatible {kind}")));
    }
    super::intl::call_export(rt, "internal:intl/number-format", "numberToLocaleString", &[this, arg(args, 1), arg(args, 2)])
}

fn number_value_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    let this = super::globals::number_value_of(rt, args[0]).unwrap_or(args[0]);
    Ok(if this.is_bigint() { number_value(x) } else { this })
}

// ---------------------------------------------------------------------------------------
// Function.prototype.
// ---------------------------------------------------------------------------------------

static FUNCTION_METHODS: &[MethodDef] = &js_receivers([
    method("call", function_call).with_js_length(1).as_intrinsic(objects::Intrinsic::JsFunctionCall),
    method("apply", function_apply).with_js_length(2).as_intrinsic(objects::Intrinsic::JsFunctionApply),
    method("bind", function_bind),
    method("toString", function_to_string).with_js_length(0),
]);

/// `target` bound to `this` with no arguments, as `target.bind(this)` makes it but without
/// its own `name` and `length` (an internal callable never exposed to JS).
pub(super) fn bind_this(rt: &mut Rt, target: Value, this: Value) -> PyResult<Value> {
    let state = tuple::from_slice(rt, &[target, this])?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, state);
        descr::new_native_function(rt, &BOUND_CALL, roots[0])
    })
}

/// The bound function `bind` returns; its receiver is `(target, this, *bound_args)`.
static BOUND_CALL: MethodDef = MethodDef::method(
    "bound",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: bound_call },
);

/// Checks that `this` is callable.
fn this_function(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    callable(rt, args[0])
}

fn function_call(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = this_function(rt, args)?;
    if let Some(entry) = descr::native_entry(target) && args.len() >= 2 {
        match entry {
            descr::NativeEntry::Bound { def, .. } => {
                if def.intrinsic == Some(objects::Intrinsic::JsHasOwnProperty) {
                    return object_has_own_property(rt, Value::NONE, &args[1..]);
                }
                // A native function called with an explicit `this` (`call_this`'s rule): one
                // taking `this` gets `[this, …args]` and any other `args`, both in this window.
                return objects::call::call(rt, target, if def.js_receiver { &args[1..] } else { &args[2..] }, Value::NONE);
            }
            descr::NativeEntry::Unbound { owner, def } => {
                if !objects::mro::is_subtype(rt.type_of(args[1]), owner) {
                    return Err(type_error(
                        rt,
                        format_args!("Method {}.prototype.{} called on incompatible receiver", owner.display_name(), def.name),
                    ));
                }
                return objects::call::call(rt, target, &args[1..], Value::NONE);
            }
        }
    }
    call_this(rt, target, arg(args, 1), args.get(2..).unwrap_or(&[]))
}

/// Snapshots a list of call arguments, using inline roots for small lists.
pub(super) fn with_list_arguments<R>(
    rt: &mut Rt,
    items: Gc<List>,
    invoke: impl FnOnce(&mut Rt, &[Value]) -> PyResult<R>,
) -> PyResult<R> {
    abi::try_rooted(rt, list::len(items), |rt, args| {
        if !list::has_holes(items) && list::js_properties(items).is_none() {
            // SAFETY: no allocation or callback until the copy into rooted storage finishes.
            args.copy_from_slice(0, unsafe { list::items_slice(&items) });
        } else {
            for index in 0..args.len() {
                let item = get_item(rt, items, index)?;
                args.set(index, item);
            }
        }
        invoke(rt, args)
    })
    .map_err(|_| rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty))?
}

fn function_apply(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = this_function(rt, args)?;
    let this = arg(args, 1);
    let source = arg(args, 2);
    let invoke = |rt: &mut Rt, args: &[Value]| super::apply::invoke(rt, target, this, args);
    if source.is_none() || source.is_undefined() {
        return invoke(rt, &[]);
    }
    if !super::is_js_object(source) {
        return Err(type_error(rt, "second argument to Function.prototype.apply must be an Array-like object"));
    }
    if let Some(items) = super::arguments::items(rt, source)
        && super::native_expando::storage(rt, source).is_none()
    {
        super::apply::check_count(rt, list::len(items))?;
        return with_list_arguments(rt, items, invoke);
    }
    super::proxy::with_arguments(rt, source, invoke)
}

fn function_bind(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = this_function(rt, args)?;
    // The state is this call's own window: `(target, this, *bound_args)`.
    let pair = [target, Value::UNDEFINED];
    let window = if args.len() >= 2 { args } else { &pair[..] };
    // `name` and `length` follow from the target's built-in ones, fixed for its life:
    // computed when first needed ([`bound_name_length`]).
    if let Some(bound) = bind_intrinsic(rt, window) {
        return bound;
    }
    let state = tuple::from_slice(rt, window)?;
    let bound = descr::new_native_function(rt, &BOUND_CALL, state)?;
    let bound_count = args.len().saturating_sub(2);
    // `length` and `name` are own properties fixed now, from the target's at bind time.
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, bound);
        roots.set(1, target);
        let key = super::name(rt, "length")?;
        let has_length = Gc::<crate::function::Function>::exact(target).is_some()
            || super::properties::reflect_own(rt, roots[1], key)?.is_some();
        roots.set(2, super::int_value(0));
        if has_length {
            let target_length = get_prop(rt, roots[1], key)?;
            if let Some(length) = super::ops_helpers::number_of(target_length) {
                let bound_length = if length == f64::INFINITY {
                    Value::from_f64(length)
                } else if length.is_nan() || length == f64::NEG_INFINITY {
                    super::int_value(0)
                } else {
                    number_value((length.trunc() - bound_count as f64).max(0.0))
                };
                roots.set(2, bound_length);
            }
        }
        let key = super::name(rt, "name")?;
        let target_name = get_prop(rt, roots[1], key)?;
        let shown = Gc::<Str>::exact(target_name).map_or_else(String::new, rust_text);
        let bound_name = new_str(rt, &format!("bound {shown}"))?;
        super::native_props::install(rt, roots[0], bound_name, roots[2])?;
        Ok(roots[0])
    })
}

/// Whether `def` is `Function.prototype.bind`'s definition.
pub fn is_function_bind(def: &MethodDef) -> bool {
    core::ptr::eq(def, &FUNCTION_METHODS[2])
}

/// `bind` for the state `[target, this, *bound_args]` when `target` is callable and has its
/// built-in `name` and `length` ([`intrinsic_name_length`]), which the bound function
/// derives its own from later: the bound function, made without running JS. `None` for any
/// other target (`bind` then reads them now).
///
/// # Errors
/// Allocation failures.
pub fn bind_intrinsic(rt: &mut Rt, state: &[Value]) -> Option<PyResult<Value>> {
    if state.len() < 2 || !intrinsic_name_length(state[0]) {
        return None;
    }
    Some(abi::rooted(rt, 1, |rt, roots| {
        let saved = tuple::from_slice(rt, state)?;
        roots.set(0, saved);
        descr::new_native_function(rt, &BOUND_CALL, roots[0])
    }))
}

/// Whether `target` is a function whose `name` and `length` are still its built-in ones, so
/// `bind` needs neither to read them nor to install a property table (a function bound
/// to it then derives its own from: a JS function that neither redefined nor deleted them,
/// a native function without own properties, another bound function among them).
pub fn intrinsic_name_length(target: Value) -> bool {
    if let Some(function) = Gc::<crate::function::Function>::exact(target) {
        return super::function_props::builtin_name_length(function);
    }
    descr::native_def(target).is_some()
        && descr::native_js_properties(target).is_none()
        && super::proxy::bound_target(target).is_none()
}

/// The `name` and `length` of the function `bind` made, `bound`, whose target had its
/// built-in ones ([`intrinsic_name_length`]): `"bound "` and the innermost target's name
/// once per binding, its length less every bound argument (at least 0). `None` for any
/// other value or a function with own properties.
pub(super) fn bound_name_length(rt: &mut Rt, bound: Value) -> PyResult<Option<(Value, Value)>> {
    if descr::native_js_properties(bound).is_some() {
        return Ok(None);
    }
    let (mut target, mut prefix, mut bound_args) = (bound, 0usize, 0usize);
    // Every target on the way had its built-in `name` and `length` when bound, whatever
    // own properties it got since.
    while let Some(state) = bound_parts(target) {
        prefix += 1;
        bound_args += tuple::len(state).saturating_sub(2);
        target = tuple::item(state, 0);
    }
    if prefix == 0 {
        return Ok(None);
    }
    let (text, length) = if let Some(function) = Gc::<crate::function::Function>::exact(target) {
        // Use the immutable code name (`code.name()`), not `FunctionField::Name` which
        // `function_props::renames_in_place` may have updated after binding.
        let text = Gc::<Str>::exact(function.code().name()).map_or_else(String::new, rust_text);
        (text, super::function_props::builtin_length(rt, function)?.as_int())
    } else if let Some(def) = descr::native_def(target) {
        (def.name.to_owned(), super::native_props::default_length(def))
    } else {
        return Ok(None);
    };
    let length = int_value((length - bound_args as i64).max(0));
    let name = new_str(rt, &format!("{}{text}", "bound ".repeat(prefix)))?;
    Ok(Some((name, length)))
}

/// The `(target, this, *bound_args)` state of a function `bind` made; `None` for any other
/// value.
pub fn bound_parts(value: Value) -> Option<Gc<Tuple>> {
    match descr::native_entry(value)? {
        descr::NativeEntry::Bound { def, bound } if core::ptr::eq(def, &BOUND_CALL) => {
            Gc::<Tuple>::downcast(bound)
        }
        _ => None,
    }
}

fn bound_call(rt: &mut Rt, state: Value, args: &[Value]) -> PyResult<Value> {
    let state = Gc::<Tuple>::downcast(state).expect("bind state tuple");
    let saved = tuple::as_slice(&state);
    let (target, this) = (saved[0], saved[1]);
    if saved.len() == 2 {
        return call_this(rt, target, this, args);
    }
    // The bound arguments, then the call's, in rooted slots (no heap list).
    let bound_args = saved.len() - 2;
    abi::try_rooted(rt, bound_args + args.len(), |rt, combined| {
        for (index, &value) in saved[2..].iter().chain(args).enumerate() {
            combined.set(index, value);
        }
        call_this(rt, target, this, &combined[..])
    })
    .map_err(|_| rt.raise(objects::Exc::MemoryError, objects::ErrArg::Empty))?
}

fn function_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    function_text(rt, args[0])
}

static GENERATOR_METHODS: &[MethodDef] = &js_receivers([
    method("next", generator_next),
    method("return", generator_return),
    method("throw", generator_throw),
]);

/// Identity of the pristine generator `next`, independent of prototype mutations.
pub(super) fn is_generator_next(value: Value) -> bool {
    matches!(descr::native_entry(value), Some(descr::NativeEntry::Bound { def, bound }) if bound.is_none() && core::ptr::eq(def, &GENERATOR_METHODS[0]))
}

fn generator_next(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(generator) = crate::generator::AnyGen::downcast(args[0]) else {
        return Err(type_error(
            rt,
            "Generator.prototype.next called on non-generator",
        ));
    };
    let (value, done) = generator_resume(rt, generator, arg(args, 1))?;
    super::iterator_result(rt, value, done)
}

/// `Generator.prototype.next` on `generator` sending `value`, as its result's value and done.
fn generator_resume(rt: &mut Rt, generator: crate::generator::AnyGen, value: Value) -> PyResult<(Value, bool)> {
    use crate::generator::GenState;
    let value = match generator.state() {
        GenState::Finished => return Ok((Value::UNDEFINED, true)),
        GenState::Created => Value::NONE,
        _ => value,
    };
    let result = crate::generator::send(vm_of(rt), generator, value);
    generator_completion(rt, result)
}

/// One step of an iterator record whose captured method is the pristine
/// `Generator.prototype.next`: the step the call `next()` and the reads of its fresh
/// result's own `done` and `value` data properties observe, without allocating the result.
pub(super) fn generator_step(rt: &mut Rt, generator: crate::generator::AnyGen) -> PyResult<Option<Value>> {
    let (value, done) = generator_resume(rt, generator, Value::UNDEFINED)?;
    Ok((!done).then_some(value))
}

fn generator_return(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(generator) = crate::generator::AnyGen::downcast(args[0]) else {
        return Err(type_error(
            rt,
            "Generator.prototype.return called on non-generator",
        ));
    };
    use crate::generator::{GenState, close, throw_args};

    let value = arg(args, 1);
    if matches!(generator.state(), GenState::Created | GenState::Finished) {
        close(vm_of(rt), generator)?;
        return super::iterator_result(rt, value, true);
    }
    let signal = super::asyncfn::return_signal(rt, value)?;
    let result = throw_args(vm_of(rt), generator, &[signal]);
    generator_result(rt, result)
}

fn generator_throw(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(generator) = crate::generator::AnyGen::downcast(args[0]) else {
        return Err(type_error(
            rt,
            "Generator.prototype.throw called on non-generator",
        ));
    };
    let exc = super::wrap_thrown_value(rt, arg(args, 1))?;
    let result = crate::generator::throw_args(vm_of(rt), generator, &[exc]);
    generator_result(rt, result)
}

fn generator_result(rt: &mut Rt, result: PyResult<crate::generator::Sent>) -> PyResult<Value> {
    let (value, done) = generator_completion(rt, result)?;
    super::iterator_result(rt, value, done)
}

/// A resumption's normal completion, or the completion of its `return()` signal, as the
/// iterator result's value and done.
fn generator_completion(rt: &mut Rt, result: PyResult<crate::generator::Sent>) -> PyResult<(Value, bool)> {
    use crate::generator::Sent;

    match result {
        Ok(Sent::Yielded(value)) => Ok((value, false)),
        Ok(Sent::Returned(value)) => Ok((value, true)),
        Err(raised) => {
            let exception = rt.exception_value();
            if !super::asyncfn::is_async_return(rt, exception) {
                return Err(raised);
            }
            let value = super::asyncfn::signal_value(rt, exception);
            rt.clear_exception();
            Ok((value, true))
        }
    }
}

#[cfg(test)]
mod tests {
    use abi::Value;
    use objects::{PyResult, Rt, string};

    type Native = fn(&mut Rt, Value, &[Value]) -> PyResult<Value>;

    /// Runs `body` on a runtime with the ECMAScript built-ins installed.
    fn with_js(body: impl FnOnce(&mut Rt)) {
        let mut interpreter = crate::Interpreter::new(crate::VmConfig {
            native_stack_bytes: 1 << 20,
            ..crate::VmConfig::default()
        })
        .unwrap();
        let vm = interpreter.main_context_mut();
        crate::js_runtime::install_language(vm).unwrap();
        body(&mut vm.rt);
    }

    fn points(text: &str) -> Vec<u32> {
        text.chars().map(u32::from).collect()
    }

    /// Whether `method`, called on the string of `receiver` with string arguments `args`,
    /// returns that very string value.
    fn returns_receiver(rt: &mut Rt, method: Native, receiver: &[u32], args: &[&str]) -> bool {
        abi::rooted(rt, 1 + args.len(), |rt, roots| {
            let text = string::from_code_points(rt, receiver).unwrap();
            roots.set(0, text);
            for (slot, arg) in args.iter().enumerate() {
                let value = string::from_str(rt, arg).unwrap();
                roots.set(slot + 1, value);
            }
            let call: Vec<Value> = (0..=args.len()).map(|slot| roots[slot]).collect();
            method(rt, Value::NONE, &call).unwrap() == roots[0]
        })
    }

    #[test]
    fn case_mapping_returns_an_unchanged_receiver() {
        with_js(|rt| {
            let upper: [Native; 2] = [super::string_upper, super::string_locale_upper];
            let lower: [Native; 2] = [super::string_lower, super::string_locale_lower];
            for text in ["", "ABC 123", "\u{c9}\u{c0}\u{d7}", "\u{3a9}\u{39c}\u{388}", "\u{10400}\u{1f600}", "SS"] {
                for method in upper {
                    assert!(returns_receiver(rt, method, &points(text), &[]), "{text:?}");
                }
            }
            for text in ["", "abc 123", "\u{e9}\u{df}\u{ff}", "\u{3c9}\u{3b1}\u{3c2}", "\u{10428}\u{1f600}", "\u{3c3}\u{3c2}"] {
                for method in lower {
                    assert!(returns_receiver(rt, method, &points(text), &[]), "{text:?}");
                }
            }
            assert!(returns_receiver(rt, super::string_upper, &[0x41, 0xD800], &[]));
            assert!(returns_receiver(rt, super::string_lower, &[0xDC00, 0x61], &[]));
            for text in ["aBC", "\u{e9}", "\u{df}", "\u{b5}", "\u{3c9}", "\u{10428}"] {
                assert!(!returns_receiver(rt, super::string_upper, &points(text), &[]), "{text:?}");
            }
            for text in ["Abc", "\u{c9}", "\u{130}", "\u{3a3}", "\u{3b1}\u{3a3}", "\u{10400}"] {
                assert!(!returns_receiver(rt, super::string_lower, &points(text), &[]), "{text:?}");
            }
        });
    }

    #[test]
    fn trim_slice_and_replace_return_an_unchanged_receiver() {
        with_js(|rt| {
            let whole: [Native; 6] = [
                super::string_trim,
                super::string_trim_start,
                super::string_trim_end,
                super::string_slice,
                super::string_substring,
                super::string_substr,
            ];
            let texts = [
                points("abc"),
                points("\u{e9}x"),
                points("\u{65e5} \u{672c}"),
                points("\u{1f600}x\u{10400}"),
                vec![0xD800, 0x20, 0x41],
            ];
            for text in &texts {
                for method in whole {
                    assert!(returns_receiver(rt, method, text, &[]), "{text:x?}");
                }
                assert!(returns_receiver(rt, super::string_replace, text, &["\u{3a9}", "y"]), "{text:x?}");
                assert!(returns_receiver(rt, super::string_replace_all, text, &["q", "\u{3a9}"]), "{text:x?}");
            }
            assert!(!returns_receiver(rt, super::string_trim, &points(" \u{65e5}"), &[]));
            assert!(!returns_receiver(rt, super::string_trim_end, &points("\u{1f600}\u{3000}"), &[]));
            assert!(!returns_receiver(rt, super::string_replace, &points("\u{65e5}\u{672c}"), &["\u{672c}", "x"]));
        });
    }

    #[test]
    fn small_integral_numbers_share_their_decimal_string() {
        with_js(|rt| {
            let ten = super::int_value(10);
            for this in [super::int_value(7), super::int_value(512), Value::from_f64(512.0), Value::from_f64(2048.0 / 2.0 - 1.0)] {
                let first = super::number_to_string(rt, Value::NONE, &[this]).unwrap();
                let second = super::number_to_string(rt, Value::NONE, &[this, ten]).unwrap();
                assert_eq!(first, second, "{this:?}");
                assert_eq!(first, super::js_to_string(rt, this).unwrap(), "{this:?}");
            }
            let int = super::js_to_string(rt, super::int_value(1023)).unwrap();
            assert_eq!(super::decimal_number_string(rt, 1023.0).unwrap(), int);
            let zero = super::decimal_number_string(rt, -0.0).unwrap();
            assert_eq!(zero, super::decimal_number_string(rt, 0.0).unwrap());
        });
    }
}

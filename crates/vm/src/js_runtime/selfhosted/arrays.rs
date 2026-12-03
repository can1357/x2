//! The default-species adapter around the trusted array callback loops. The native
//! method retains its public identity, initial checks and short/exotic fast paths.

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt};

use super::{CallbackKernel, SelectedKernel, kernel_native};
use crate::js_runtime::native_entry::{V1, V2, V3, callback_sig, positional, value_entry, value_sig};
use crate::js_runtime::ops_helpers::{MAX_ARRAY_LENGTH, resize_list, set_index};
use crate::js_runtime::{arg, int_value, type_error};
use crate::registry::StateKey;

const MODULE: &str = "internal:callback-array";
/// The window bodies by [`Window`] index once loaded; `TRUE` after the first request.
static WINDOWS: StateKey = StateKey::new("js.array_window_bodies");

/// A native `Array.prototype` callback method whose call `source.method(cb)` a trace may run
/// as the bytecode of its window body (`findIn` … `filterIn` in `callback-array.ts`), so the
/// trace inlines the loop and the callback instead of calling the native.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i64)]
#[expect(missing_docs, reason = "each variant is the method it names")]
pub enum Window { Find, FindIndex, FindLast, FindLastIndex, Some, Every, ForEach, Map, Filter }

impl Window {
    const ALL: [Self; 9] = [
        Self::Find, Self::FindIndex, Self::FindLast, Self::FindLastIndex, Self::Some, Self::Every,
        Self::ForEach, Self::Map, Self::Filter,
    ];

    /// The window of the `Array.prototype` method named `name`.
    pub fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|window| window.method() == name)
    }

    /// The method's name, which is also its generic algorithm's export.
    pub(in crate::js_runtime) const fn method(self) -> &'static str {
        match self {
            Self::Find => "find",
            Self::FindIndex => "findIndex",
            Self::FindLast => "findLast",
            Self::FindLastIndex => "findLastIndex",
            Self::Some => "some",
            Self::Every => "every",
            Self::ForEach => "forEach",
            Self::Map => "map",
            Self::Filter => "filter",
        }
    }

    const fn export(self) -> &'static str {
        match self {
            Self::Find => "findIn",
            Self::FindIndex => "findIndexIn",
            Self::FindLast => "findLastIn",
            Self::FindLastIndex => "findLastIndexIn",
            Self::Some => "someIn",
            Self::Every => "everyIn",
            Self::ForEach => "forEachIn",
            Self::Map => "mapIn",
            Self::Filter => "filterIn",
        }
    }

    /// Whether the method creates its result with `ArraySpeciesCreate`, which the body
    /// replaces with an array literal: only right under the default species.
    pub const fn species(self) -> bool {
        matches!(self, Self::Map | Self::Filter)
    }
}

/// Loads the window bodies on the second request, outside the recorder, which must not run
/// guest code just to discover a builtin's implementation.
pub(in crate::js_runtime) fn warm_windows(rt: &mut Rt) -> PyResult<()> {
    let state = super::state_rt(rt, &WINDOWS);
    if state.is_tuple() {
        return Ok(());
    }
    if state.is_unbound() {
        super::vm_of(rt).set_state(&WINDOWS, Value::TRUE);
        return Ok(());
    }
    let module = super::library::intrinsic(super::vm_of(rt), MODULE)?;
    abi::rooted(rt, Window::ALL.len() + 4, |rt, roots| {
        roots.set(0, module);
        for (index, window) in Window::ALL.into_iter().enumerate() {
            let key = super::name(rt, window.export())?;
            let body = objects::attribute::getattr(rt, roots[0], key)?;
            roots.set(index + 4, body);
            let function = Gc::<crate::function::Function>::exact(body).expect("trusted window body");
            crate::function::prepare(super::vm_of(rt), function)?;
            // Its short loop is unrolled into the recordings of its callers' traces.
            function.code().add_jit_policy(crate::code::JitPolicy::BOUNDED_LOOPS);
        }
        let key = super::name(rt, "bindResultWriters")?;
        let bind = objects::attribute::getattr(rt, roots[0], key)?;
        roots.set(0, bind);
        roots.set(1, kernel_native(rt, &DEFINE, &DEFINE_DEF)?);
        roots.set(2, kernel_native(rt, &APPEND, &APPEND_DEF)?);
        roots.set(3, kernel_native(rt, &NEW_RESULT, &NEW_RESULT_DEF)?);
        objects::call::call(rt, roots[0], &[roots[1], roots[2], roots[3]], Value::NONE)?;
        let bodies = objects::tuple::from_slice(rt, &roots[4..])?;
        super::vm_of(rt).set_state(&WINDOWS, bodies);
        Ok(())
    })
}

/// The loaded window body of `window`, if [`warm_windows`] loaded them.
pub(in crate::js_runtime) fn window_body(rt: &Rt, window: Window) -> Option<Value> {
    let bodies = Gc::<objects::tuple::Tuple>::exact(super::state_rt(rt, &WINDOWS))?;
    Some(objects::tuple::item(bodies, window as usize))
}

static MAP: CallbackKernel = CallbackKernel::array(MODULE, "map");
static FILTER: CallbackKernel = CallbackKernel::array(MODULE, "filter");
static FLAT_MAP: CallbackKernel = CallbackKernel::array(MODULE, "flatMap");
static FOR_EACH: CallbackKernel = CallbackKernel::array(MODULE, "forEach");
static TEST: CallbackKernel = CallbackKernel::array(MODULE, "test");
static FIND: CallbackKernel = CallbackKernel::array(MODULE, "find");
static REDUCE: CallbackKernel = CallbackKernel::array(MODULE, "reduce");
static DEFINE: StateKey = StateKey::new("js.array_kernel_define");
static DEFINE_SIG: NativeSig = value_sig(define_entry as *const (), V3);
static DEFINE_DEF: MethodDef = positional("defineResultIndex", 3, define)
    .with_sig(&DEFINE_SIG).as_intrinsic(objects::Intrinsic::JsDefineResultIndex);
value_entry!(define_entry, define, out, index, value);

static APPEND: StateKey = StateKey::new("js.array_kernel_append");
static APPEND_SIG: NativeSig = value_sig(append_entry as *const (), V2);
static APPEND_DEF: MethodDef = positional("appendResult", 2, append)
    .with_sig(&APPEND_SIG).as_intrinsic(objects::Intrinsic::JsAppendResult);
value_entry!(append_entry, append, out, value);

static NEW_RESULT: StateKey = StateKey::new("js.array_kernel_new_result");
static NEW_RESULT_SIG: NativeSig = value_sig(new_result_entry as *const (), V1);
static NEW_RESULT_DEF: MethodDef = positional("newResult", 1, new_result).with_sig(&NEW_RESULT_SIG);
value_entry!(new_result_entry, new_result, length);

static IS_ARRAY: StateKey = StateKey::new("js.array_kernel_is_array");
static IS_ARRAY_SIG: NativeSig = value_sig(is_array_entry as *const (), V1);
static IS_ARRAY_DEF: MethodDef = positional("isMappedArray", 1, is_array)
    .with_sig(&IS_ARRAY_SIG).as_intrinsic(objects::Intrinsic::IsArray);
value_entry!(is_array_entry, is_array, value);

static FLATTEN: StateKey = StateKey::new("js.array_kernel_flatten");
static FLATTEN_SIG: NativeSig = callback_sig(flatten_entry as *const (), V2);
static FLATTEN_DEF: MethodDef = positional("flattenMappedArray", 2, flatten)
    .with_sig(&FLATTEN_SIG);
value_entry!(flatten_entry, flatten, out, value);

/// Whether this definition is the private writer after a flatMap callback.
pub fn is_flat_map_writer(def: &MethodDef) -> bool {
    core::ptr::eq(def, &FLATTEN_DEF)
}

/// Whether this definition is a window body's `newResult` ([`new_result`]), which a trace
/// replaces with an inline allocation.
pub fn is_new_result(def: &MethodDef) -> bool {
    core::ptr::eq(def, &NEW_RESULT_DEF)
}

/// A window body's fresh, empty result with room for `length` elements (at most
/// `WINDOW_MAX`): a `map` or `filter` result then grows no storage.
fn new_result(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let length = args.first().filter(|n| n.is_int()).map_or(0, |n| n.as_int().clamp(0, crate::js_runtime::protos::WINDOW_MAX as i64) as usize);
    Ok(list::with_capacity(rt, length)?.value(rt))
}

fn is_array(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    crate::js_runtime::proxy::is_array(rt, args[0]).map(Value::from_bool)
}

fn flatten(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    // Only the private flatMap kernel supplies this fresh result and an IsArray hit.
    let out = Gc::<List>::exact(args[0]).expect("private flatMap result");
    crate::js_runtime::protos::flatten_mapped_array(rt, out, args[1])?;
    Ok(Value::UNDEFINED)
}

fn append(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [array, value] = *args else { return Err(type_error(rt, "Invalid result append arguments")); };
    let Some(out) = Gc::<List>::exact(array) else { return Err(type_error(rt, "Invalid result array")); };
    append_result(rt, out, value)?;
    Ok(Value::UNDEFINED)
}

/// Both filter drivers create at most one own element per visited index, so the
/// captured source length bounds the result. Only grow after a positive decision.
#[inline(always)]
pub(in crate::js_runtime) fn append_result(rt: &mut Rt, out: Gc<List>, value: Value) -> PyResult<()> {
    if list::len(out) == list::capacity(out) {
        list::reserve_js_push(rt, out, 1)?;
    }
    list::append(rt, out, value)
}

fn define(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let [array, index, value] = *args else { return Err(type_error(rt, "Invalid result index arguments")); };
    let Some(out) = Gc::<List>::exact(array) else { return Err(type_error(rt, "Invalid result array")); };
    if !index.is_int() || !(0..MAX_ARRAY_LENGTH as i64).contains(&index.as_int()) {
        return Err(type_error(rt, "Invalid result index"));
    }
    // The caller creates a private, fresh array, inaccessible to the callback.
    // Create the own element without calling an inherited setter on Array.prototype.
    set_index(rt, out, index.as_int() as usize, value)?;
    Ok(Value::UNDEFINED)
}

fn select(rt: &mut Rt, args: &[Value], len: usize, kernel: &'static CallbackKernel) -> PyResult<Option<SelectedKernel>> {
    if !args[0].is_list() { return Ok(None); }
    kernel.select(rt, arg(args, 1), arg(args, 2), len)
}

pub(in crate::js_runtime) fn collect(rt: &mut Rt, args: &[Value], len: usize, filter: bool) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, if filter { &FILTER } else { &MAP })? else { return Ok(None); };
    let (key, def) = if filter { (&APPEND, &APPEND_DEF) } else { (&DEFINE, &DEFINE_DEF) };
    let put = kernel_native(rt, key, def)?;
    let out = list::with_capacity(rt, if filter { 0 } else { len })?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        kernel.call(rt, &[args[0], int_value(len as i64), args[1], roots[0], put])?;
        if !filter { resize_list(rt, out, len)?; }
        Ok(Some(roots[0]))
    })
}

pub(in crate::js_runtime) fn flat_map(rt: &mut Rt, args: &[Value], len: usize) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, &FLAT_MAP)? else { return Ok(None); };
    let append = kernel_native(rt, &APPEND, &APPEND_DEF)?;
    let is_array = kernel_native(rt, &IS_ARRAY, &IS_ARRAY_DEF)?;
    let flatten = kernel_native(rt, &FLATTEN, &FLATTEN_DEF)?;
    let out = list::with_capacity(rt, 0)?.value(rt);
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out);
        kernel.call(rt, &[args[0], int_value(len as i64), args[1], out, append, is_array, flatten])?;
        Ok(Some(out))
    })
}

pub(in crate::js_runtime) fn foreach(rt: &mut Rt, args: &[Value], len: usize) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, &FOR_EACH)? else { return Ok(None); };
    kernel.call(rt, &[args[0], int_value(len as i64), args[1]]).map(Some)
}

pub(in crate::js_runtime) fn find(rt: &mut Rt, args: &[Value], len: usize, reverse: bool, index: bool) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, &FIND)? else { return Ok(None); };
    kernel.call(rt, &[args[0], int_value(len as i64), args[1], Value::from_bool(reverse), Value::from_bool(index)]).map(Some)
}

pub(in crate::js_runtime) fn test(rt: &mut Rt, args: &[Value], len: usize, wanted: bool) -> PyResult<Option<Value>> {
    let Some(kernel) = select(rt, args, len, &TEST)? else { return Ok(None); };
    kernel.call(rt, &[args[0], int_value(len as i64), args[1], Value::from_bool(wanted)]).map(Some)
}

pub(in crate::js_runtime) fn reduce(rt: &mut Rt, args: &[Value], remaining: &core::ops::Range<usize>, reverse: bool, acc: Value) -> PyResult<Option<Value>> {
    let Some(kernel) = REDUCE.select(rt, args[1], Value::UNDEFINED, remaining.len())? else { return Ok(None); };
    kernel.call(rt, &[args[0], int_value(remaining.start as i64), int_value(remaining.end as i64), Value::from_bool(reverse), args[1], acc]).map(Some)
}

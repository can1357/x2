//! The typed array constructors (`Int8Array` … `Float16Array`, all subclasses of an abstract
//! `%TypedArray%`) and `%TypedArray%.prototype`.
//!
//! Every method follows the module's safety rules: arguments (and callbacks) run first,
//! then the span is looked up again and used with no guest code in between, so a callback
//! that detaches or shrinks the buffer yields `undefined` reads, dropped writes or the
//! `TypeError` the specification requires, never a stale pointer.

use core::cmp::Ordering;
use core::fmt::Write as _;
use core::ptr;
use core::slice;

use abi::{Value, rooted};
use objects::buffer::{self, BufferAccess, BufferExport, BufferFlags, BufferProcs};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, TypeFlags, call, container, native, number, typeops};

use super::element::{self, ElemKind, relative_index, to_index, to_integer_or_infinity};
use super::{
    BUFFER_RESIZABLE, CellLease, INLINE_BYTES, JS_TYPED_ARRAY_ITERATOR_TYPE, JS_TYPED_ARRAY_KINDS,
    JS_TYPED_ARRAY_TYPE, JsInlineTypedArray, JsTypedArray, ViewCore, ViewPlan, array_buffer, kind_class,
    exact_kind_of_class, kind_of_class, typed_array,
};
use crate::js_runtime::callback::{Callback, Pure, Truthy};
use crate::js_runtime::pure_call::{PureOp, pure_reduce};
use crate::js_runtime::{control, iterators::NativeKind};
use crate::js_runtime::ops_helpers::{
    get_elem, get_prop, is_primitive, js_to_string, js_truthy, lookup_array_index, number_of,
    number_to_text,
};
use crate::js_runtime::{
    JS_ARRAY_PROTO_KEY, JS_OBJECT_PROTO_KEY, arg, call_this, from_utf16, int_value, is_callable, name,
    new_proto_dict_rt, new_str, put, range_error, registered, state_rt, type_error, type_namespace,
    type_rt, utf16_units, vm_of,
};

use crate::registry::StateKey;

static TYPED_VALUES: StateKey = StateKey::new("js.TypedArray.values builtin");
/// Creates `%TypedArray%`, the twelve constructors and the iterator type, and adds the
/// constructors to the globals.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let base = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "TypedArray",
            module: "js",
            doc: Some("The abstract base of the typed array constructors."),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[],
    )?;
    base.buffer.set(Some(&PROCS));
    vm_of(rt).register_type(&JS_TYPED_ARRAY_TYPE, base);
    // The intrinsic is shared with Array.prototype, including its dynamic `join` lookup.
    let array_proto = Gc::<Dict>::exact(state_rt(rt, &JS_ARRAY_PROTO_KEY)).expect("installed Array prototype");
    let key = name(rt, "toString")?;
    let function = dict::lookup(rt, array_proto, key)?.expect("installed Array.prototype.toString");
    dict::setitem(rt, type_namespace(base), key, function)?;
    for kind in ElemKind::ALL {
        let ty = typeops::new_static_type(
            rt,
            &typeops::StaticTypeSpec {
                name: kind.name(),
                module: "js",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::BASE_TYPE,
                methods: if kind == ElemKind::U8 { super::codecs::UINT8_METHODS } else { &[] },
            },
            &[base],
        )?;
        let namespace = type_namespace(ty);
        let width = int_value(kind.width() as i64);
        put(rt, namespace, "BYTES_PER_ELEMENT", width)?;
        vm_of(rt).register_type(&JS_TYPED_ARRAY_KINDS[kind as usize], ty);
        let class = ty.value(rt);
        // `Kind.prototype`: the own `constructor` and `BYTES_PER_ELEMENT` of exact
        // instances; the shared methods and accessors stay on `%TypedArray%`.
        let object_proto = state_rt(rt, &JS_OBJECT_PROTO_KEY);
        let proto = new_proto_dict_rt(rt, object_proto)?;
        // Publish the prototype before the following allocating dictionary writes.
        put(rt, namespace, "prototype", proto)?;
        let proto = Gc::<Dict>::downcast(proto).expect("typed array prototype dict");
        put(rt, proto, "constructor", class)?;
        put(rt, proto, "BYTES_PER_ELEMENT", width)?;
        put(rt, globals, kind.name(), class)?;
    }
    let iterator = super::super::native_expando::new_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "Array Iterator",
            module: "js",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: ITERATOR_METHODS,
        },
        &[],
    )?;
    iterator.iternext.set(Some(iterator_step));
    crate::js_runtime::iterators::NativeKind::Array.mark(iterator);
    vm_of(rt).register_type(&JS_TYPED_ARRAY_ITERATOR_TYPE, iterator);
    Ok(())
}

/// Installs the shared prototype's `Symbol.iterator` alias and `Symbol.toStringTag` getter.
///
/// # Errors
/// Raises when `%TypedArray%` or its `values` is missing; propagates allocation failures.
pub(crate) fn install_symbols(rt: &mut Rt) -> PyResult<()> {
    let base = super::super::registered(rt, &JS_TYPED_ARRAY_TYPE)?;
    let namespace = type_namespace(base);
    let values = name(rt, "values")?;
    let method = dict::lookup(rt, namespace, values)?
        .ok_or_else(|| rt.raise(objects::Exc::SystemError, "%TypedArray% lost its values method"))?;
    vm_of(rt).set_state(&TYPED_VALUES, method);
    let iterator = super::super::symbols::iterator(rt, false);
    dict::setitem(rt, namespace, iterator, method)?;
    rooted(rt, 1, |rt, roots| {
        let getter = objects::descr::new_native_function(rt, &TO_STRING_TAG, Value::NONE)?;
        roots.set(0, getter);
        let class = rt.ty(BuiltinType::Property).value(rt);
        let descriptor = call::call(rt, class, &[getter], Value::NONE)?;
        let tag = super::super::symbols::to_string_tag(rt);
        dict::setitem(rt, namespace, tag, descriptor)
    })?;
    objects::slots::type_modified(rt, base, objects::slots::Change::Attribute)
}

/// `Kind.prototype` of the builtin constructor of `kind`: own `constructor`,
/// `BYTES_PER_ELEMENT` and whatever JS adds to it.
///
/// # Errors
/// Raises when the JS runtime is not installed; propagates allocation failures.
pub(crate) fn builtin_prototype(rt: &mut Rt, kind: ElemKind) -> PyResult<Option<Gc<Dict>>> {
    let ty = kind_class(rt, kind)?;
    let key = name(rt, "prototype")?;
    Ok(dict::lookup(rt, type_namespace(ty), key)?.and_then(Gc::<Dict>::downcast))
}

/// A method taking `this` and any arguments.
const fn method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// A class method taking any arguments whose receiver is the JS `this` it is called with
/// (`Uint8Array.from`, `Sub.from`, `from.call(C, …)`).
const fn class_fn(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::class_method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f }).with_js_receiver()
}

pub(in crate::js_runtime) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: typed_array_new }),
    method("__init__", typed_array_init),
    MethodDef::getter("buffer", get_buffer),
    MethodDef::getter("byteLength", get_byte_length),
    MethodDef::getter("byteOffset", get_byte_offset),
    MethodDef::getter("length", get_length),
    method("at", at).as_intrinsic(objects::Intrinsic::TypedArrayAt),
    method("copyWithin", copy_within).as_intrinsic(objects::Intrinsic::TypedArrayCopyWithin).with_js_length(2),
    method("entries", entries),
    method("every", every),
    method("fill", fill).as_intrinsic(objects::Intrinsic::TypedArrayFill),
    method("filter", filter),
    method("find", find),
    method("findIndex", find_index),
    method("findLast", find_last),
    method("findLastIndex", find_last_index),
    method("forEach", for_each),
    method("includes", includes).as_intrinsic(objects::Intrinsic::TypedArrayIncludes),
    method("indexOf", index_of).as_intrinsic(objects::Intrinsic::TypedArrayIndexOf),
    method("join", join),
    method("keys", keys),
    method("lastIndexOf", last_index_of).as_intrinsic(objects::Intrinsic::TypedArrayLastIndexOf),
    method("map", map),
    method("reduce", reduce),
    method("reduceRight", reduce_right),
    method("reverse", reverse),
    method("set", set).as_intrinsic(objects::Intrinsic::TypedArraySet).with_js_length(1),
    method("slice", slice).as_intrinsic(objects::Intrinsic::TypedArraySlice).with_js_length(2),
    method("some", some),
    method("sort", sort),
    method("subarray", subarray).as_intrinsic(objects::Intrinsic::TypedArraySubarray).with_js_length(2),
    method("toLocaleString", to_locale_string),
    method("toReversed", to_reversed),
    method("toSorted", to_sorted),
    method("values", values),
    method("with", with),
    class_fn("from", from),
    class_fn("of", of),
    MethodDef::method("__len__", NativeFn::NoArgs(py_len)),
    MethodDef::method("__iter__", NativeFn::NoArgs(py_iter)),
    MethodDef::method("__getitem__", NativeFn::OneArg(py_getitem)),
    MethodDef::method("__setitem__", NativeFn::Positional { min: 2, max: 2, f: py_setitem }),
    MethodDef::method("__repr__", NativeFn::NoArgs(py_repr)),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer)),
    MethodDef::method("__release_buffer__", NativeFn::OneArg(buffer::dunder_release_buffer)),
];

// ---------------------------------------------------------------------------------------
// Shared helpers.
// ---------------------------------------------------------------------------------------

/// The typed array receiver.
fn this_array<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a JsTypedArray> {
    typed_array(this).ok_or_else(|| type_error(rt, "Receiver should be a typed array view"))
}

const INVALID_COPY_VIEW: &str = "Underlying ArrayBuffer has been detached from the view or out-of-bounds";

/// The validated element span; detached and out-of-bounds views have no span.
fn copy_span(rt: &mut Rt, array: &JsTypedArray) -> PyResult<(*mut u8, usize)> {
    array.span().ok_or_else(|| type_error(rt, INVALID_COPY_VIEW))
}

/// Refuses writes into an immutable buffer (`transferToImmutable`, or a readonly Python
/// export). Mutating methods call it before reading any argument.
fn writable(rt: &mut Rt, array: &JsTypedArray, method: &str) -> PyResult<()> {
    if array.core.is_readonly() {
        return Err(type_error(rt, format_args!("Cannot perform %TypedArray%.prototype.{method} on an immutable ArrayBuffer")));
    }
    Ok(())
}

/// The callback argument `index`, or `TypeError`.
fn callback_arg(rt: &mut Rt, args: &[Value], index: usize) -> PyResult<Value> {
    let callback = arg(args, index);
    if is_callable(rt, callback) {
        return Ok(callback);
    }
    let shown = if callback.is_undefined() { "undefined".to_owned() } else { rt.type_name(callback).to_string() };
    Err(type_error(rt, format_args!("{shown} is not a function")))
}

/// Element bits at `index`.
///
/// # Safety
/// `index` is below the element count of the live span starting at `data`.
#[inline(always)]
unsafe fn read(data: *const u8, kind: ElemKind, index: usize) -> u64 {
    // SAFETY: the caller keeps the element inside the live span.
    unsafe { element::load(data.add(index << kind.shift()), kind.width()) }
}

/// Stores element bits at `index`.
///
/// # Safety
/// As [`read`], for a writable span.
#[inline(always)]
unsafe fn write(data: *mut u8, kind: ElemKind, index: usize, bits: u64) {
    // SAFETY: the caller keeps the element inside the live, writable span.
    unsafe { element::store(data.add(index << kind.shift()), kind.width(), bits) }
}

/// Copies `count` elements from `src` (kind `from`) to `dst` (kind `to`), converting each;
/// the regions may overlap (two views of one buffer, or aliasing external storage).
pub(super) fn copy_converted(from: ElemKind, src: *const u8, to: ElemKind, dst: *mut u8, count: usize) {
    if count == 0 {
        return;
    }
    let source_bytes = count << from.shift();
    if to.copies_bits_from(from) {
        // SAFETY: both spans are live for `count` elements of one width; `copy` allows
        // overlap.
        unsafe { ptr::copy(src, dst, source_bytes) };
        return;
    }
    if ranges_overlap(src, source_bytes, dst, count << to.shift()) {
        // SAFETY: the source span is live; the snapshot ends this borrow before any write.
        let snapshot = unsafe { slice::from_raw_parts(src, source_bytes) }.to_vec();
        convert_run(from, snapshot.as_ptr(), to, dst, count);
    } else {
        convert_run(from, src, to, dst, count);
    }
}

/// Whether the two live byte ranges intersect, including distinct cells over the same exporter.
#[inline]
fn ranges_overlap(src: *const u8, src_bytes: usize, dst: *const u8, dst_bytes: usize) -> bool {
    let (source, target) = (src.addr(), dst.addr());
    source < target + dst_bytes && target < source + src_bytes
}

/// Converts `count` elements in forward index order. An aliased destination may change a later source element.
fn convert_run(from: ElemKind, src: *const u8, to: ElemKind, dst: *mut u8, count: usize) {
    for index in 0..count {
        // SAFETY: both spans hold `count` elements of their kinds; neither pointer is borrowed.
        unsafe {
            let bits = read(src, from, index);
            write(dst, to, index, element::convert(from, to, bits));
        }
    }
}

/// Copies between the live, checked byte ranges of two typed-array views.
///
/// # Safety
/// `src` and `dst` cover `count` live elements of `from` and `to`; `dst` is writable.
/// The spans may overlap, and the kinds must have the same content type.
#[inline]
pub unsafe fn set_elements(dst: *mut u8, to: ElemKind, src: *const u8, from: ElemKind, count: usize) {
    copy_converted(from, src, to, dst, count);
}

/// Checks that an exact array source needs neither property lookup nor element coercion.
#[inline]
pub fn dense_set_source(items: Gc<List>, kind: ElemKind) -> bool {
    if list::has_holes(items) {
        return false;
    }
    // SAFETY: this read-only scan cannot run code or change the list.
    let values = unsafe { list::items_slice(&items) };
    if kind.is_bigint() {
        values.iter().copied().all(|value| objects::int::js_object(value).is_some())
    } else {
        values.iter().all(|value| value.is_int() || value.is_float())
    }
}

/// Copies primitive elements from an exact dense JS array, or declines without writing.
///
/// # Safety
/// `dst` is live and writable for `length` elements of `kind`. The list and destination's
/// backing owner stay alive for the call and their storage does not overlap.
#[inline]
pub unsafe fn set_array_elements(
    dst: *mut u8,
    length: usize,
    items: Gc<List>,
    offset: usize,
    kind: ElemKind,
) -> Value {
    if offset > length || list::len(items) > length - offset || !dense_set_source(items, kind) {
        return Value::MISSING;
    }
    // SAFETY: the scan and writes run no guest code and do not touch the list.
    let values = unsafe { list::items_slice(&items) };
    for (index, value) in values.iter().copied().enumerate() {
        let bits = if kind.is_bigint() {
            objects::int::js_low_word(value).expect("primitive BigInt scan")
        } else if value.is_int() {
            element::from_int(kind, value.as_int())
        } else {
            element::from_number(kind, value.as_f64())
        };
        // SAFETY: the length check covers each written element.
        unsafe { write(dst, kind, offset + index, bits) };
    }
    Value::UNDEFINED
}

/// Stores bits at `index` of a fresh plan's storage (bounds-checked against the cell).
fn store_in_plan(plan: &ViewPlan, kind: ElemKind, index: usize, bits: u64) {
    if let Some((data, length)) = plan.cell.live_span()
        && (index + 1) << kind.shift() <= length
    {
        // SAFETY: the element lies inside the live owned span.
        unsafe { write(data, kind, index, bits) };
    }
}

/// `GetMethod(value, @@iterator)` selects iteration over array-like indexing. Python
/// objects without a public JS method may instead supply an iteration slot.
fn is_iterable(rt: &Rt, value: Value, method: Option<Value>) -> bool {
    method.is_some_and(|m| !m.is_none() && !m.is_undefined())
        || (method.is_none() && control::python_iteration_fallback(rt, value)
            && rt.type_of(value).slot(Slot::Iter).is_some())
}

/// Whether `value` is exactly a Python `bytes` or `bytearray` (copied bytewise as `Uint8`).
fn is_python_bytes(rt: &Rt, value: Value) -> bool {
    rt.is_exact(value, BuiltinType::Bytes) || rt.is_exact(value, BuiltinType::ByteArray)
}

/// `LengthOfArrayLike`; Python sized objects answer through `len()`.
fn length_of(rt: &mut Rt, object: Value) -> PyResult<usize> {
    if let Some(items) = Gc::<List>::exact(object) {
        return Ok(list::len(items));
    }
    if let Some(array) = typed_array(&object) {
        return Ok(array.length());
    }
    if object.is_heap() && !object.is_str() && Gc::<Dict>::downcast(object).is_none() && rt.type_of(object).slot(Slot::Len).is_some() {
        return container::len(rt, object);
    }
    let key = name(rt, "length")?;
    let raw = get_prop(rt, object, key)?;
    let length = to_integer_or_infinity(rt, raw)?;
    Ok(if length <= 0.0 { 0 } else { length.min(9_007_199_254_740_991.0) as usize })
}

/// `Get(object, index)` of an array-like.
fn item_of(rt: &mut Rt, object: Value, index: usize) -> PyResult<Value> {
    get_elem(rt, object, int_value(index as i64))
}

/// The values of an iterable, collected into a fresh list (rooted while guest code runs).
fn collect(rt: &mut Rt, iterable: Value, method: Option<Value>) -> PyResult<Gc<List>> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, method.unwrap_or(Value::UNDEFINED));
        let collected = list::with_capacity(rt, 0)?;
        roots.set(1, collected.value(rt));
        control::for_each_value(rt, iterable, method, |rt, item| list::append(rt, collected, item))?;
        Ok(collected)
    })
}

// ---------------------------------------------------------------------------------------
// Construction.
// ---------------------------------------------------------------------------------------

/// `%TypedArray%.__new__`: the whole construction for a builtin constructor; a pending
/// payload for a subclass, whose constructor's `super(…)` call reaches
/// [`typed_array_init`] with the base constructor's own arguments.
fn typed_array_new(rt: &mut Rt, class: Value, _: &[Value]) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).ok_or_else(|| type_error(rt, "TypedArray.__new__ expects a class"))?;
    let Some((kind, exact)) = kind_of_class(rt, class) else {
        return Err(type_error(rt, "Abstract class TypedArray not directly constructable"));
    };
    if exact {
        // `new Kind(…)` reaches `construct_builtin` first; this is a plain call.
        return Err(type_error(rt, format_args!("Constructor {} requires 'new'", kind.name())));
    }
    native::alloc(rt, class, JsTypedArray::with_core(ViewCore::pending(kind as u8)))
}

/// `new Kind(…)` for exactly a builtin constructor `class`: the whole construction.
pub(super) fn construct_builtin(rt: &mut Rt, class: Gc<Type>, args: &[Value]) -> PyResult<Option<Value>> {
    let Some(kind) = super::native_constructor_kind(rt, class) else {
        return Ok(None);
    };
    let first = arg(args, 0);
    if is_primitive(first) {
        let count = to_index(rt, first, "typed array length")?;
        return alloc_fresh_array(rt, class, kind, count).map(Some);
    }
    let plan = construct(rt, kind, args)?;
    alloc_array(rt, class, kind, plan).map(Some)
}

/// `%TypedArray%.__init__`: runs the base constructor of a pending subclass instance once;
/// otherwise does nothing (the builtin constructors finished in `__new__`).
fn typed_array_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(array) = typed_array(&this) else {
        return Ok(Value::NONE);
    };
    if !array.core.is_pending() {
        return Ok(Value::NONE);
    }
    let kind = array.kind();
    let plan = construct(rt, kind, args)?;
    array.core.init(rt, this, kind.shift(), plan);
    native::sync_external::<JsTypedArray>(rt, &this);
    Ok(Value::NONE)
}

/// Allocates a typed array of `class` for a resolved plan.
#[inline]
fn alloc_array(rt: &mut Rt, class: Gc<Type>, kind: ElemKind, plan: ViewPlan) -> PyResult<Value> {
    if array_buffer(&plan.buffer).is_some_and(|buffer| !buffer.has(super::BUFFER_REBINDABLE)) {
        // SAFETY: this initialized buffer permanently owns the backing cell.
        let core = unsafe { ViewCore::borrowed(kind as u8, kind.shift(), &plan) };
        // SAFETY: the view traces its buffer and never acquires any Rust resource.
        return unsafe { native::alloc_unreleased_direct(rt, class, JsTypedArray::with_core(core)) };
    }
    let array = JsTypedArray::with_core(ViewCore::new(kind as u8, kind.shift(), plan));
    // SAFETY: `core.buffer` and `expandos` are inline Values. The Rust backing cell has no
    // traced edges; the buffer object, not the cell, keeps any external owner alive.
    unsafe { native::alloc_direct(rt, class, array) }
}

/// A plan over a fresh zeroed buffer of `length` elements.
fn fresh_plan(rt: &mut Rt, kind: ElemKind, length: usize) -> PyResult<ViewPlan> {
    let Some(bytes) = length.checked_mul(kind.width()) else {
        return Err(range_error(rt, format_args!("Invalid typed array length: {length}")));
    };
    try_fresh_plan(bytes, length).ok_or_else(|| range_error(rt, "Array buffer allocation failed"))
}

/// Fresh fixed bytes can remain private to the view until a buffer object is needed.
#[inline]
fn try_fresh_plan(bytes: usize, length: usize) -> Option<ViewPlan> {
    Some(ViewPlan {
        buffer: Value::UNDEFINED, cell: super::new_cell(false, bytes, None)?,
        byte_offset: 0, length: Some(length), readonly: false,
    })
}

/// Primitive length arguments whose `ToIndex` never calls guest code or throws a type error.
pub const fn trace_length_input(value: Value) -> bool {
    value.is_int() || value.is_float() || value.is_str() || value.is_bool() || value.is_none() || value.is_undefined()
}

/// Native typed-array constructors eligible for the length trace leaf.
pub fn trace_constructor_kind(rt: &Rt, class: Gc<Type>) -> Option<ElemKind> {
    let kind = super::native_constructor_kind(rt, class)?;
    let builtin = type_rt(rt, &JS_TYPED_ARRAY_KINDS[kind as usize])?;
    (class != builtin || class.base.get() == type_rt(rt, &JS_TYPED_ARRAY_TYPE)).then_some(kind)
}

/// The trace leaf for `new Kind(length)`. Invalid or coercive lengths and refused storage
/// replay the original call to raise its error or run coercion at the call site.
///
/// # Safety
/// `class` and its versions are guarded to the class accepted by [`trace_constructor_kind`]
/// for `kind`.
///
/// # Errors
/// GC allocation failure.
#[inline]
pub unsafe fn trace_new_length(rt: &mut Rt, kind: ElemKind, class: Gc<Type>, first: Value) -> PyResult<Value> {
    if !trace_length_input(first) {
        return Ok(Value::MISSING);
    }
    let length = if first.is_int() {
        let Ok(length) = usize::try_from(first.as_int()) else { return Ok(Value::MISSING) };
        length
    } else {
        let Some(length) = element::checked_index(rt, first)? else { return Ok(Value::MISSING) };
        length
    };
    if length <= INLINE_BYTES >> kind.shift() {
        return JsInlineTypedArray::alloc(rt, class, kind, length, [0; 4]);
    }
    let Some(bytes) = length.checked_mul(kind.width()) else { return Ok(Value::MISSING) };
    let Some(plan) = try_fresh_plan(bytes, length) else { return Ok(Value::MISSING) };
    alloc_array(rt, class, kind, plan)
}

/// A fresh zeroed view of a known class and length.
fn alloc_fresh_array(rt: &mut Rt, class: Gc<Type>, kind: ElemKind, length: usize) -> PyResult<Value> {
    if length <= INLINE_BYTES >> kind.shift() {
        return JsInlineTypedArray::alloc(rt, class, kind, length, [0; 4]);
    }
    let plan = fresh_plan(rt, kind, length)?;
    alloc_array(rt, class, kind, plan)
}

/// A fresh typed array of exactly the builtin class of `kind`.
fn create_same(rt: &mut Rt, kind: ElemKind, length: usize) -> PyResult<Value> {
    let class = kind_class(rt, kind)?;
    alloc_fresh_array(rt, class, kind, length)
}

/// The view `new TypedArray(buffer, byteOffset, length)` resolves to.
fn buffer_plan(rt: &mut Rt, kind: ElemKind, buffer: Value, byte_offset: Value, length: Value) -> PyResult<ViewPlan> {
    let width = kind.width();
    let offset = to_index(rt, byte_offset, "typed array byte offset")?;
    if offset % width != 0 {
        return Err(range_error(rt, format_args!("start offset of {} should be a multiple of {width}", kind.name())));
    }
    let requested = if length.is_undefined() { None } else { Some(to_index(rt, length, "typed array length")?) };
    let Some(payload) = array_buffer(&buffer) else {
        return Err(type_error(rt, "the first argument must be an ArrayBuffer"));
    };
    let cell = payload.cell.rc();
    if cell.is_detached() {
        return Err(type_error(rt, "Cannot perform Construct on a detached ArrayBuffer"));
    }
    let available = cell.byte_len();
    let length = match requested {
        None if payload.has(BUFFER_RESIZABLE) => {
            if offset > available {
                return Err(range_error(rt, format_args!("Start offset {offset} is outside the bounds of the buffer")));
            }
            None
        }
        None => {
            if available % width != 0 {
                return Err(range_error(rt, format_args!("byte length of {} should be a multiple of {width}", kind.name())));
            }
            if offset > available {
                return Err(range_error(rt, format_args!("Start offset {offset} is outside the bounds of the buffer")));
            }
            Some((available - offset) / width)
        }
        Some(count) => {
            let end = count.checked_mul(width).and_then(|bytes| bytes.checked_add(offset));
            if end.is_none_or(|end| end > available) {
                return Err(range_error(rt, format_args!("Invalid typed array length: {count}")));
            }
            Some(count)
        }
    };
    Ok(ViewPlan { buffer, cell, byte_offset: offset, length, readonly: payload.is_readonly() })
}

/// The base constructor: `()`, `(length)`, `(buffer, byteOffset?, length?)`,
/// `(typedArray)`, `(iterable)` or `(arrayLike)`.
fn construct(rt: &mut Rt, kind: ElemKind, args: &[Value]) -> PyResult<ViewPlan> {
    let first = arg(args, 0);
    if is_primitive(first) {
        let length = to_index(rt, first, "typed array length")?;
        return fresh_plan(rt, kind, length);
    }
    if array_buffer(&first).is_some() {
        return buffer_plan(rt, kind, first, arg(args, 1), arg(args, 2));
    }
    if let Some(source) = typed_array(&first) {
        let source_kind = source.kind();
        if source_kind.is_bigint() != kind.is_bigint() {
            return Err(type_error(rt, "Content types of source and new typed array are different"));
        }
        let (_, count) = copy_span(rt, source)?;
        let plan = fresh_plan(rt, kind, count)?;
        if let (Some((src, available)), Some((dst, _))) = (source.span(), plan.cell.live_span()) {
            copy_converted(source_kind, src, kind, dst, count.min(available));
        }
        return Ok(plan);
    }
    if is_python_bytes(rt, first) {
        let count = objects::bytes::len(first).unwrap_or(0);
        let plan = fresh_plan(rt, kind, count)?;
        buffer::with_contiguous_export(rt, first, |_, span| {
            if let Some((dst, length)) = plan.cell.live_span() {
                let count = span.len().min(length >> kind.shift());
                copy_converted(ElemKind::U8, span.cast::<u8>(), kind, dst, count);
            }
            Ok(())
        })?;
        return Ok(plan);
    }
    let method = control::iterator_property(rt, first)?;
    let items = if let Some(items) = Gc::<List>::exact(first) && control::array_values_method(rt, method) {
        array_snapshot(rt, items, true)?
    } else if is_iterable(rt, first, method) {
        collect(rt, first, method)?
    } else {
        let count = length_of(rt, first)?;
        let plan = fresh_plan(rt, kind, count)?;
        for index in 0..count {
            let value = item_of(rt, first, index)?;
            let bits = element::encode(rt, kind, value)?;
            store_in_plan(&plan, kind, index, bits);
        }
        return Ok(plan);
    };
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, items.value(rt));
        let count = list::len(items);
        let plan = fresh_plan(rt, kind, count)?;
        for index in 0..count {
            let value = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
            let bits = element::encode(rt, kind, value)?;
            store_in_plan(&plan, kind, index, bits);
        }
        Ok(plan)
    })
}

/// The values an array source iterates to, captured before any element conversion: array
/// iteration reads holes through the prototype chain (a getter may run), and conversions run
/// afterwards, so a `valueOf` that mutates the source cannot change what is converted. The
/// array itself serves when it has no holes and only primitives (no conversion can call back).
fn array_snapshot(rt: &mut Rt, items: Gc<List>, may_borrow: bool) -> PyResult<Gc<List>> {
    if items.header().aux() != 0 {
        return abi::rooted(rt, 1, |rt, roots| {
            let snapshot = list::with_capacity(rt, list::len(items))?;
            roots.set(0, snapshot.value(rt));
            let mut index = 0;
            while index < list::len(items) {
                let value = lookup_array_index(rt, items, index)?.unwrap_or(Value::UNDEFINED);
                list::append(rt, snapshot, value)?;
                index += 1;
            }
            Ok(snapshot)
        });
    }
    // SAFETY: only this scan and the callback-free allocation of `from_slice` run while the
    // slice is borrowed.
    let elements = unsafe { list::items_slice(&items) };
    if may_borrow && elements.iter().all(|&value| is_primitive(value)) {
        return Ok(items);
    }
    let snapshot = list::from_slice(rt, elements)?;
    Ok(Gc::<List>::exact(snapshot).expect("fresh list snapshot"))
}

/// The arguments of a species construction.
enum Species {
    /// `new C(length)`.
    Length(usize),
    /// `new C(buffer, byteOffset, length?)`.
    View { buffer: Value, byte_offset: usize, length: Option<usize> },
}

impl Species {
    const fn minimum(&self) -> Option<usize> {
        match *self {
            Self::Length(length) => Some(length),
            Self::View { .. } => None,
        }
    }
}

/// The constructor and species lookup are observable even when the requested view is empty.
fn species_create(rt: &mut Rt, this: Value, kind: ElemKind, species: Species) -> PyResult<Value> {
    rooted(rt, 3, |rt, roots| {
        roots.set(0, this);
        let key = name(rt, "constructor")?;
        let constructor = get_prop(rt, this, key)?;
        let chosen = if constructor.is_undefined() {
            Value::UNDEFINED
        } else {
            if !super::super::is_js_object(constructor) {
                return Err(type_error(rt, "constructor Property should not be null"));
            }
            roots.set(1, constructor);
            let symbol = super::super::symbols::species(rt);
            get_prop(rt, constructor, symbol)?
        };
        roots.set(2, chosen);
        let builtin = if chosen.is_undefined() || chosen.is_none() {
            Some((kind_class(rt, kind)?, kind))
        } else {
            Gc::<Type>::downcast(chosen).and_then(|class| exact_kind_of_class(rt, class).map(|kind| (class, kind)))
        };
        let (created, minimum) = if let Some((class, kind)) = builtin {
            let plan = match species {
                Species::Length(length) => fresh_plan(rt, kind, length)?,
                Species::View { buffer, byte_offset, length } => species_view_plan(rt, kind, buffer, byte_offset, length)?,
            };
            (alloc_array(rt, class, kind, plan)?, species.minimum())
        } else {
            if !super::super::proxy::is_constructor(rt, chosen)? {
                return Err(type_error(rt, "species is not a constructor"));
            }
            let mut args = [Value::UNDEFINED; 3];
            let count = match species {
                Species::Length(length) => {
                    args[0] = int_value(length as i64);
                    1
                }
                Species::View { buffer, byte_offset, length } => {
                    args[0] = buffer;
                    args[1] = int_value(byte_offset as i64);
                    if let Some(length) = length {
                        args[2] = int_value(length as i64);
                        3
                    } else {
                        2
                    }
                }
            };
            (super::super::construct(rt, chosen, &args[..count])?, species.minimum())
        };
        if let Some((_, builtin_kind)) = builtin
            && builtin_kind == kind
        {
            return Ok(created);
        }
        validate_species(rt, created, kind, minimum)
    })
}

/// The builtin constructor's plan for the already-coerced arguments of `subarray`.
fn species_view_plan(
    rt: &mut Rt, kind: ElemKind, buffer: Value, byte_offset: usize, length: Option<usize>,
) -> PyResult<ViewPlan> {
    if !byte_offset.is_multiple_of(kind.width()) {
        return Err(range_error(rt, "byteOffset modulo TypedArray.BYTES_PER_ELEMENT must be 0"));
    }
    let Some(payload) = array_buffer(&buffer) else {
        return Err(type_error(rt, "the first argument must be an ArrayBuffer"));
    };
    let cell = payload.cell.rc();
    if cell.is_detached() {
        return Err(type_error(rt, INVALID_COPY_VIEW));
    }
    let available = payload.byte_len();
    let end = length.map_or(Some(byte_offset), |n| n.checked_mul(kind.width()).and_then(|bytes| byte_offset.checked_add(bytes)));
    if end.is_none_or(|end| end > available) {
        return Err(range_error(rt, "Length out of range of buffer"));
    }
    let length = if length.is_some() || payload.has(BUFFER_RESIZABLE) {
        length
    } else if available.is_multiple_of(kind.width()) {
        Some((available - byte_offset) >> kind.shift())
    } else {
        return Err(range_error(rt, format_args!("byte length of {} should be a multiple of {}", kind.name(), kind.width())));
    };
    Ok(ViewPlan { buffer, cell, byte_offset, length, readonly: payload.is_readonly() })
}

fn validate_species(rt: &mut Rt, created: Value, kind: ElemKind, minimum: Option<usize>) -> PyResult<Value> {
    let Some(array) = typed_array(&created) else {
        return Err(type_error(rt, "species constructor did not return a TypedArray View"));
    };
    let Some((_, count)) = array.span() else {
        return Err(type_error(rt, INVALID_COPY_VIEW));
    };
    if array.kind().is_bigint() != kind.is_bigint() {
        return Err(type_error(rt, "Content types of source and created typed arrays are different"));
    }
    if minimum.is_some_and(|minimum| count < minimum) {
        return Err(type_error(rt, "TypedArray.prototype.slice constructed typed array of insufficient length"));
    }
    Ok(created)
}

/// The exact kind prototype, its original parent and the constructor key, when `this`
/// still finds the builtin constructor and inherited species getter without running code.
pub fn default_copy_species(rt: &mut Rt, this: Value) -> Option<(Gc<Dict>, Value, Value)> {
    use super::super::{class_prototype, properties, typed_array as members};

    let array = typed_array(&this)?;
    if array.flags() & (super::VIEW_PENDING | super::VIEW_PROTOTYPE) != 0
        || !super::is_builtin_instance(rt, this, array)
    {
        return None;
    }
    let class = rt.type_of(this);
    let base = type_rt(rt, &JS_TYPED_ARRAY_TYPE)?;
    if class.version.get() == 0 || class.base.get() != Some(base) || class_prototype::reparented(rt, class) {
        return None;
    }
    let key = name(rt, "constructor").ok()?;
    if !members::lacks_own(rt, this, key) {
        return None;
    }
    let prototype = builtin_prototype(rt, array.kind()).ok()??;
    let parent = base.js_prototype.get();
    if properties::prototype(rt, prototype) != Some(parent) {
        return None;
    }
    if dict::lookup_fast(rt, prototype, key)?? != class.value(rt)
        || dict::metadata(prototype).is_some_and(|meta| dict::lookup_fast(rt, meta, key).is_none())
    {
        return None;
    }
    let constructor = properties::own(rt, prototype, key).ok()??;
    (!constructor.accessor() && class_prototype::inherits_intrinsic_species(rt, class, base).ok()?)
        .then_some((prototype, parent, key))
}

/// Checks a constructed result: a live typed array of the right content type and length.
/// A result of a length construction is written by the caller, so it must be mutable.
fn validate_created(rt: &mut Rt, created: Value, kind: ElemKind, minimum: Option<usize>) -> PyResult<Value> {
    let Some(array) = typed_array(&created) else {
        return Err(type_error(rt, "the constructor did not return a TypedArray"));
    };
    if minimum.is_some() && array.core.is_readonly() {
        return Err(type_error(rt, "the constructor returned a TypedArray over an immutable ArrayBuffer"));
    }
    let Some((_, count)) = array.span() else {
        return Err(type_error(rt, "Cannot perform Construct on a detached ArrayBuffer"));
    };
    if array.kind().is_bigint() != kind.is_bigint() {
        return Err(type_error(rt, "Content type of the constructed TypedArray does not match"));
    }
    if minimum.is_some_and(|minimum| count < minimum) {
        return Err(type_error(rt, "Derived TypedArray constructor created an array which was too small"));
    }
    Ok(created)
}

/// `TypedArrayCreateFromConstructor(C, «length»)` for `from`/`of`.
fn create_from_class(rt: &mut Rt, class: Value, length: usize) -> PyResult<Value> {
    if let Some(ty) = Gc::<Type>::downcast(class)
        && let Some(kind) = exact_kind_of_class(rt, ty)
    {
        return alloc_fresh_array(rt, ty, kind, length);
    }
    if !is_callable(rt, class) {
        return Err(type_error(rt, "this is not a constructor"));
    }
    let created = call::call(rt, class, &[int_value(length as i64)], Value::NONE)?;
    let Some(array) = typed_array(&created) else {
        return Err(type_error(rt, "the constructor did not return a TypedArray"));
    };
    let kind = array.kind();
    validate_created(rt, created, kind, Some(length))
}

// ---------------------------------------------------------------------------------------
// Accessors.
// ---------------------------------------------------------------------------------------

fn get_buffer(rt: &mut Rt, this: Value) -> PyResult<Value> {
    this_array(rt, &this)?.buffer(rt, this)
}

fn get_byte_length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    Ok(int_value((array.length() << array.kind().shift()) as i64))
}

fn get_byte_offset(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(int_value(this_array(rt, &this)?.byte_offset() as i64))
}

fn get_length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(int_value(this_array(rt, &this)?.length() as i64))
}

static TO_STRING_TAG: MethodDef = MethodDef::method(
    "get [Symbol.toStringTag]",
    NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f: get_to_string_tag },
).with_js_receiver().with_js_length(0);

fn get_to_string_tag(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    match typed_array(&args[0]) {
        Some(array) => name(rt, array.kind().name()),
        None => Ok(Value::UNDEFINED),
    }
}

// ---------------------------------------------------------------------------------------
// Prototype methods.
// ---------------------------------------------------------------------------------------

fn at(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let (_, length) = copy_span(rt, array)?;
    let relative = to_integer_or_infinity(rt, arg(args, 0))?;
    let index = if relative >= 0.0 { relative } else { length as f64 + relative };
    if index < 0.0 || index >= length as f64 {
        return Ok(Value::UNDEFINED);
    }
    array.get(rt, index as usize)
}

/// Clamps a trace's integer bound to the current element count.
#[inline]
fn clamp_copy_bound(bound: i64, length: usize) -> usize {
    if bound < 0 { length.saturating_sub(bound.unsigned_abs() as usize) } else { (bound as usize).min(length) }
}

/// Moves the elements selected by `target`, `start` and `end` within a live view.
///
/// # Safety
/// `data` points to `length` live writable elements of `kind` for the duration of the move.
#[inline]
pub unsafe fn copy_within_elements(data: *mut u8, length: usize, kind: ElemKind, target: i64, start: i64, end: i64) {
    let target = clamp_copy_bound(target, length);
    let start = clamp_copy_bound(start, length);
    let end = clamp_copy_bound(end, length);
    let count = end.saturating_sub(start).min(length - target);
    let shift = kind.shift();
    // SAFETY: the indices and count bound both ranges within the live view.
    unsafe { move_elements(data, target, start, count, shift) };
}

/// # Safety
/// Both ranges contain `count` live elements of `1 << shift` bytes; the destination is writable.
#[inline]
const unsafe fn move_elements(data: *mut u8, target: usize, start: usize, count: usize, shift: u32) {
    if count > 0 {
        // SAFETY: both ranges lie inside the live span; `copy` allows overlap.
        unsafe { ptr::copy(data.add(start << shift), data.add(target << shift), count << shift) };
    }
}

fn copy_within(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    writable(rt, array, "copyWithin")?;
    let target = relative_index(rt, arg(args, 0), length, 0)?;
    let start = relative_index(rt, arg(args, 1), length, 0)?;
    let end = relative_index(rt, arg(args, 2), length, length)?;
    let count = end.saturating_sub(start).min(length - target);
    if count > 0 {
        let (data, current) = copy_span(rt, array)?;
        let count = count.min(current.saturating_sub(start)).min(current.saturating_sub(target));
        // SAFETY: both ranges are bounded by the re-read writable span.
        unsafe { move_elements(data, target, start, count, kind.shift()) };
    }
    Ok(this)
}

/// `every`/`some`/`find*`/`forEach`: one callback per element, each read afresh.
fn scan(rt: &mut Rt, this: Value, args: &[Value], op: PureOp) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let (_, length) = copy_span(rt, array)?;
    let callback = callback_arg(rt, args, 0)?;
    let callback = Callback::new(rt, callback, arg(args, 1))?;
    if let Some(pure) = callback.pure(rt) {
        return pure_scan(rt, array, length, pure, op);
    }
    let backwards = matches!(op, PureOp::FindLast | PureOp::FindLastIndex);
    // The result's truthiness that ends the scan: `every` stops at a falsy one.
    let stop = match op {
        PureOp::ForEach => None,
        PureOp::Every => Some(false),
        _ => Some(true),
    };
    for step in 0..length {
        let index = if backwards { length - 1 - step } else { step };
        let value = array.get(rt, index)?;
        let key = int_value(index as i64);
        let result = callback.call(rt, &[value, key, this])?;
        if stop == Some(js_truthy(result)) {
            return Ok(match op {
                PureOp::Every => Value::FALSE,
                PureOp::Some => Value::TRUE,
                PureOp::FindIndex | PureOp::FindLastIndex => key,
                _ => value,
            });
        }
    }
    Ok(match op {
        PureOp::Every => Value::TRUE,
        PureOp::Some => Value::FALSE,
        PureOp::FindIndex | PureOp::FindLastIndex => int_value(-1),
        _ => Value::UNDEFINED,
    })
}

/// [`scan`]'s answer (`every`, `some`, `find*`, `forEach`) over the first `length` elements of
/// `array` for a [`Pure`] callback: element reads run no code, and only an answer that
/// depends on one reads it.
fn pure_scan(rt: &mut Rt, array: &JsTypedArray, length: usize, pure: Pure, op: PureOp) -> PyResult<Value> {
    let backwards = matches!(op, PureOp::FindLast | PureOp::FindLastIndex);
    let first = |rt: &mut Rt, want| Truthy::of(pure).first(want, length, backwards, |index| array.get(rt, index));
    Ok(match op {
        PureOp::Every => Value::from_bool(first(rt, false)?.is_none()),
        PureOp::Some => Value::from_bool(first(rt, true)?.is_some()),
        PureOp::Find | PureOp::FindLast => match first(rt, true)? {
            Some(index) => array.get(rt, index)?,
            None => Value::UNDEFINED,
        },
        PureOp::FindIndex | PureOp::FindLastIndex => {
            first(rt, true)?.map_or_else(|| int_value(-1), |index| int_value(index as i64))
        }
        PureOp::ForEach => Value::UNDEFINED,
        PureOp::Map | PureOp::Filter | PureOp::Reduce | PureOp::ReduceRight | PureOp::FlatMap => {
            unreachable!("not a scan")
        }
    })
}

/// Whether [`pure_typed`] answers `op` on `receiver` for a [`Pure`] callback now, running no
/// code: `receiver` is a typed array in bounds, a `map` or `filter` creates its result with
/// the builtin species ([`default_copy_species`]), and a `map` converts no object into its
/// elements.
pub(in crate::js_runtime) fn pure_typed_accepts(rt: &mut Rt, op: PureOp, receiver: Value, pure: Pure) -> bool {
    if typed_array(&receiver).is_none_or(|array| array.span().is_none()) {
        return false;
    }
    match op {
        PureOp::Map => match pure {
            // `(x, i, array) => array` converts the receiver.
            Pure::Argument(2) => false,
            Pure::Constant(value) if !is_primitive(value) => false,
            _ => default_copy_species(rt, receiver).is_some(),
        },
        PureOp::Filter => default_copy_species(rt, receiver).is_some(),
        PureOp::FlatMap => false,
        _ => true,
    }
}

/// The result of the `%TypedArray%.prototype` method `op` on `receiver` for a [`Pure`]
/// callback, `extra` being `reduce`'s initial value (`MISSING` when not passed), when it runs
/// no code ([`pure_typed_accepts`]); `None`, with nothing done, otherwise. Traces answer here
/// (`pure_call::run_pure_call`).
///
/// # Errors
/// `MemoryError` allocating a result; `reduce`'s `TypeError` for no elements and no initial
/// value; a `map`'s `TypeError` storing a `BigInt` into a Number array or the reverse.
pub(in crate::js_runtime) fn pure_typed(rt: &mut Rt, op: PureOp, receiver: Value, pure: Pure, extra: Value) -> PyResult<Option<Value>> {
    if !pure_typed_accepts(rt, op, receiver, pure) {
        return Ok(None);
    }
    let array = typed_array(&receiver).expect("an accepted typed array");
    let (data, length) = copy_span(rt, array)?;
    let kind = array.kind();
    // The builtin species: the receiver's class.
    let class = rt.type_of(receiver);
    Ok(Some(match op {
        PureOp::Map => {
            let created = alloc_fresh_array(rt, class, kind, length)?;
            let target = typed_array(&created).expect("a fresh typed array");
            if !store_pure(rt, array, target, length, pure)? {
                for index in 0..length {
                    let value = array.get(rt, index)?;
                    target.set(rt, index, pure.result(&[value, int_value(index as i64), receiver]))?;
                }
            }
            created
        }
        PureOp::Filter => {
            // SAFETY: `index < length` keeps each element inside the live span, which nothing
            // changes before the kept elements are read.
            let load = |index: usize| unsafe { read(data, kind, index) };
            let keep = |index: usize| match Truthy::of(pure) {
                Truthy::Every(keep) => keep,
                Truthy::AfterFirst => index > 0,
                Truthy::Value if kind.is_bigint() => load(index) != 0,
                Truthy::Value => js_truthy(element::decode_number(kind, load(index))),
            };
            // The kept elements' bits, so that each is read once and none converted.
            let kept: Vec<u64> = (0..length).filter(|&index| keep(index)).map(load).collect();
            let created = alloc_fresh_array(rt, class, kind, kept.len())?;
            let target = typed_array(&created).expect("a fresh typed array");
            let (into, _) = target.span().expect("a fresh typed array's span");
            for (at, &bits) in kept.iter().enumerate() {
                // SAFETY: the fresh array holds `kept.len()` writable elements of the same kind.
                unsafe { write(into, kind, at, bits) };
            }
            created
        }
        PureOp::Reduce | PureOp::ReduceRight => {
            let read = |rt: &mut Rt, index| array.get(rt, index);
            pure_reduce(rt, pure, length, read, extra, op == PureOp::ReduceRight, receiver)?
        }
        _ => pure_scan(rt, array, length, pure, op)?,
    }))
}

fn every(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    scan(rt, this, args, PureOp::Every)
}

fn some(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    scan(rt, this, args, PureOp::Some)
}

fn find(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    scan(rt, this, args, PureOp::Find)
}

fn find_index(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    scan(rt, this, args, PureOp::FindIndex)
}

fn find_last(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    scan(rt, this, args, PureOp::FindLast)
}

fn find_last_index(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    scan(rt, this, args, PureOp::FindLastIndex)
}

fn for_each(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    scan(rt, this, args, PureOp::ForEach)
}

/// Stores `bits` into elements `start..end`.
///
/// # Safety
/// For a nonempty range, `data` must be the current writable span of `array` and
/// `end` must be within its element count.
unsafe fn fill_bits(array: &JsTypedArray, data: *mut u8, start: usize, end: usize, bits: u64) {
    if start >= end {
        return;
    }
    let kind = array.kind();
    let count = end - start;
    let width = kind.width();
    // SAFETY: the nonempty range lies inside the live, writable view.
    let dst = unsafe { data.add(start * width) };
    if width == 1 {
        // SAFETY: each element is one byte.
        unsafe { dst.write_bytes(bits as u8, count) };
    } else if array.core.cell.get().can_compare() {
        // SAFETY: the private, unexported view has `count` writable words at `dst`.
        // No guest code runs while writing. Byte arrays require no alignment.
        unsafe {
            match width {
                2 => fill_words(dst, count, (bits as u16).to_ne_bytes()),
                4 => fill_words(dst, count, (bits as u32).to_ne_bytes()),
                _ => fill_words(dst, count, bits.to_ne_bytes()),
            }
        }
    } else {
        // Keep the existing element stores for shared, exported and foreign buffers.
        for index in start..end {
            // SAFETY: each element is inside the live, writable span.
            unsafe { write(data, kind, index, bits) };
        }
    }
}

/// # Safety
/// `dst` points to `count * N` exclusively writable bytes; `N` is a nonzero word width.
#[inline]
unsafe fn fill_words<const N: usize>(dst: *mut u8, count: usize, word: [u8; N]) {
    if word == [word[0]; N] {
        // SAFETY: the entire byte range is writable.
        unsafe { dst.write_bytes(word[0], count * N) };
    } else {
        // SAFETY: `[u8; N]` has byte alignment and admits every bit pattern.
        unsafe { slice::from_raw_parts_mut(dst.cast::<[u8; N]>(), count) }.fill(word);
    }
}

/// Callback-free `fill` on a live writable Number view. Bounds are immediate JS integers
/// (or an omitted end, clamped to the length). Decline before the first write on any miss.
pub fn fill_int_range(this: Value, value: i64, start: i64, end: i64) -> Value {
    let Some(array) = typed_array(&this) else { return Value::MISSING };
    let kind = array.kind();
    if kind.is_bigint() || array.is_readonly() {
        return Value::MISSING;
    }
    let Some((data, len)) = array.span() else { return Value::MISSING };
    let start = element::clamp_relative(start as f64, len);
    let end = element::clamp_relative(end as f64, len);
    // SAFETY: both endpoints were clamped to the live, writable span.
    unsafe { fill_bits(array, data, start, end, element::from_int(kind, value)) };
    this
}

fn fill(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    writable(rt, array, "fill")?;
    let bits = element::encode(rt, kind, arg(args, 0))?;
    let start = relative_index(rt, arg(args, 1), length, 0)?;
    let end = relative_index(rt, arg(args, 2), length, length)?;
    let (data, current) = copy_span(rt, array)?;
    // SAFETY: re-reading the writable span after coercion bounds every nonempty fill.
    unsafe { fill_bits(array, data, start, end.min(current), bits) };
    Ok(this)
}

fn filter(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    let callback = callback_arg(rt, args, 0)?;
    let callback = Callback::new(rt, callback, arg(args, 1))?;
    let kept = list::with_capacity(rt, 0)?;
    for index in 0..length {
        let value = array.get(rt, index)?;
        let key = int_value(index as i64);
        let result = callback.call(rt, &[value, key, this])?;
        if js_truthy(result) {
            list::append(rt, kept, value)?;
        }
    }
    let count = list::len(kept);
    let created = species_create(rt, this, kind, Species::Length(count))?;
    let target = typed_array(&created).expect("validated typed array");
    for index in 0..count {
        let value = list::item_at(kept, index).unwrap_or(Value::UNDEFINED);
        target.set(rt, index, value)?;
    }
    Ok(created)
}

/// The search a `%TypedArray%.prototype` method makes; compiled code passes it to
/// [`search_elements`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i64)]
pub enum Search {
    /// `includes`: `SameValueZero`, answered with a boolean.
    Includes,
    /// `indexOf`: strict equality, the first index from fromIndex.
    IndexOf,
    /// `lastIndexOf`: strict equality, the last index up to fromIndex.
    LastIndexOf,
}

impl Search {
    fn answer(self, found: Option<usize>) -> Value {
        match (self, found) {
            (Self::Includes, found) => Value::from_bool(found.is_some()),
            (_, Some(index)) => int_value(index as i64),
            (_, None) => int_value(-1),
        }
    }
}

/// The elements of a kind a search value equals.
enum Target {
    /// None: another type, a fraction, or outside the kind's range or precision.
    None,
    /// The elements whose bits the probe accepts.
    Bits(buffer::Probe),
    /// Every NaN (`includes(NaN)` of a float kind: NaN has many encodings).
    NaN,
}

impl Target {
    #[inline]
    fn of(kind: ElemKind, value: Value, same_value_zero: bool) -> Self {
        if kind.is_bigint() {
            let integer = super::super::bigint::integer(value).and_then(objects::int::operand_small);
            let bits = integer.and_then(|integer| match kind {
                ElemKind::BigI64 => i64::try_from(integer).ok().map(i64::cast_unsigned),
                _ => u64::try_from(integer).ok(),
            });
            return bits.map_or(Self::None, |bits| Self::Bits(buffer::Probe::exact(bits)));
        }
        if kind.is_float() {
            let Some(number) = number_of(value) else { return Self::None };
            if number.is_nan() {
                return if same_value_zero { Self::NaN } else { Self::None };
            }
            let (bits, sign) = match kind {
                ElemKind::F16 => match buffer::f64_to_half(number) {
                    Some(half) if buffer::half_to_f64(half) == number => (u64::from(half), 1 << 15),
                    _ => return Self::None,
                },
                ElemKind::F32 => {
                    let single = number as f32;
                    if f64::from(single) != number {
                        return Self::None;
                    }
                    (u64::from(single.to_bits()), 1 << 31)
                }
                _ => (number.to_bits(), 1 << 63),
            };
            // Both zeros equal zero: their sign bit is not compared.
            return Self::Bits(if number == 0.0 {
                buffer::Probe { bits: 0, mask: !sign }
            } else {
                buffer::Probe::exact(bits)
            });
        }
        let integer = if value.is_int() {
            value.as_int()
        } else {
            match number_of(value) {
                // A NaN or infinite fraction fails too; the cast saturates past every range.
                Some(number) if number.fract() == 0.0 => number as i64,
                _ => return Self::None,
            }
        };
        let (low, high) = match kind {
            ElemKind::I8 => (i8::MIN.into(), i8::MAX.into()),
            ElemKind::U8 | ElemKind::U8Clamped => (0, u8::MAX.into()),
            ElemKind::I16 => (i16::MIN.into(), i16::MAX.into()),
            ElemKind::U16 => (0, u16::MAX.into()),
            ElemKind::I32 => (i32::MIN.into(), i32::MAX.into()),
            _ => (0, u32::MAX.into()),
        };
        if !(low..=high).contains(&integer) {
            return Self::None;
        }
        let bits = integer.cast_unsigned() & (u64::MAX >> (64 - 8 * kind.width()));
        Self::Bits(buffer::Probe::exact(bits))
    }
}

/// The first (with `last`, the last) element of `kind` in `start..end` at `data` that
/// `target` names.
///
/// # Safety
/// `start <= end` and `end` elements of `kind` lie in the live span at `data`; no guest code
/// runs meanwhile.
#[inline]
unsafe fn locate(data: *const u8, kind: ElemKind, start: usize, end: usize, target: Target, last: bool) -> Option<usize> {
    /// # Safety
    /// `count` words of `N` bytes are readable at `at`.
    #[inline(always)]
    unsafe fn words<const N: usize>(at: *const u8, count: usize, probe: buffer::Probe, last: bool) -> Option<usize> {
        // SAFETY: the caller's words; `[u8; N]` needs no alignment.
        let words = unsafe { slice::from_raw_parts(at.cast::<[u8; N]>(), count) };
        if last { buffer::rposition(words, probe) } else { buffer::position(words, probe) }
    }
    let count = end - start;
    let found = match target {
        Target::None => None,
        Target::NaN => {
            debug_assert!(!last, "only includes matches NaN");
            // SAFETY: every probed index is below `end`.
            (start..end).position(|index| element::number(kind, unsafe { read(data, kind, index) }).is_nan())
        }
        // SAFETY: `start..end` lies in the live span.
        Target::Bits(probe) => unsafe {
            let at = data.add(start << kind.shift());
            match kind.width() {
                1 => words::<1>(at, count, probe, last),
                2 => words::<2>(at, count, probe, last),
                4 => words::<4>(at, count, probe, last),
                _ => words::<8>(at, count, probe, last),
            }
        },
    };
    found.map(|offset| start + offset)
}

/// The elements a search from `from` (`ToIntegerOrInfinity` of fromIndex, saturated; `i64::MAX`
/// for `lastIndexOf`'s omitted one) visits among `length`; `None` when there are none.
#[inline]
fn window(from: i64, length: usize, mode: Search) -> Option<(usize, usize)> {
    let length = length as i64;
    if mode == Search::LastIndexOf {
        let last = if from >= 0 { from.min(length - 1) } else { length.saturating_add(from) };
        (last >= 0).then(|| (0, last as usize + 1))
    } else {
        let first = if from >= 0 { from } else { length.saturating_add(from).max(0) };
        (first < length).then_some((first as usize, length as usize))
    }
}

/// The match of `value` from `from` in a view of `length` elements before fromIndex's
/// coercion, searching the elements it has now. For `includes`, `undefined` also matches the
/// elements a shrink during the coercion took away.
fn search(array: &JsTypedArray, value: Value, from: i64, length: usize, mode: Search) -> Option<usize> {
    let (start, end) = window(from, length, mode)?;
    let span = array.span();
    let current = span.map_or(0, |(_, count)| count);
    if mode == Search::Includes && value.is_undefined() && end > current.max(start) {
        return Some(current.max(start));
    }
    let (data, _) = span?;
    let end = end.min(current);
    if start >= end {
        return None;
    }
    let kind = array.kind();
    let target = Target::of(kind, value, mode == Search::Includes);
    // SAFETY: `start < end <= current`, the live count; the scan runs no guest code.
    unsafe { locate(data, kind, start, end, target, mode == Search::LastIndexOf) }
}

/// `includes`/`indexOf`/`lastIndexOf`.
fn index_search(rt: &mut Rt, this: Value, args: &[Value], mode: Search) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let (_, length) = copy_span(rt, array)?;
    if length == 0 {
        return Ok(mode.answer(None));
    }
    let from = match args.get(1) {
        None if mode == Search::LastIndexOf => i64::MAX,
        // Saturating, as is the cast of an infinity.
        from => to_integer_or_infinity(rt, from.copied().unwrap_or(Value::UNDEFINED))? as i64,
    };
    Ok(mode.answer(search(array, arg(args, 0), from, length, mode)))
}

/// The [`Search`] `mode` of `value` in a view compiled code resolved: the index found or `-1`
/// (`includes` too).
///
/// The view has `count` elements of `kind` at `data`, and the search starts at the integer
/// fromIndex `from` (`i64::MAX` for `lastIndexOf`'s omitted one); no coercion runs.
///
/// # Safety
/// `count` elements of `kind` are readable at `data` through the call.
#[inline]
pub unsafe fn search_elements(data: *const u8, count: usize, kind: ElemKind, value: Value, from: i64, mode: Search) -> i64 {
    let Some((start, end)) = window(from, count, mode) else { return -1 };
    let target = Target::of(kind, value, mode == Search::Includes);
    // SAFETY: the window lies among the caller's elements.
    let found = unsafe { locate(data, kind, start, end, target, mode == Search::LastIndexOf) };
    found.map_or(-1, |index| index as i64)
}

fn includes(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    index_search(rt, this, args, Search::Includes)
}

fn index_of(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    index_search(rt, this, args, Search::IndexOf)
}

fn last_index_of(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    index_search(rt, this, args, Search::LastIndexOf)
}

/// Appends the `ToString` of an element.
fn push_element(out: &mut impl core::fmt::Write, kind: ElemKind, bits: u64) {
    if kind.is_float() {
        let _ = out.write_str(&number_to_text(element::number(kind, bits)));
    } else {
        let _ = write!(out, "{}", element::integer(kind, bits));
    }
}

/// Lets the same numeric formatter write into a join with a non-ASCII separator.
struct Utf16Join(Vec<u16>);

impl core::fmt::Write for Utf16Join {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        self.0.extend(text.encode_utf16());
        Ok(())
    }
}

/// The elements joined by `separator`; out-of-bounds positions are empty.
fn join_elements<W: core::fmt::Write>(array: &JsTypedArray, length: usize, mut out: W, separate: impl Fn(&mut W)) -> W {
    let kind = array.kind();
    let span = array.span();
    for index in 0..length {
        if index > 0 {
            separate(&mut out);
        }
        if let Some((data, count)) = span
            && index < count
        {
            // SAFETY: `index < count` inside the live span.
            push_element(&mut out, kind, unsafe { read(data, kind, index) });
        }
    }
    out
}

fn join(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let (_, length) = copy_span(rt, array)?;
    let separator = arg(args, 0);
    if separator.is_undefined() {
        let out = join_elements(array, length, String::new(), |out| out.push(','));
        return new_str(rt, &out);
    }
    let text = js_to_string(rt, separator)?;
    let text = Gc::<Str>::exact(text).expect("ToString returns a string");
    if let Some(separator) = string::narrow_units(&text).filter(|bytes| bytes.is_ascii()) {
        let separator = core::str::from_utf8(separator).expect("ASCII separator");
        let out = join_elements(array, length, String::new(), |out| out.push_str(separator));
        return new_str(rt, &out);
    }
    // A JS separator can contain lone surrogates, which Rust strings cannot contain.
    let separator = utf16_units(text);
    let out = join_elements(array, length, Utf16Join(Vec::new()), |out| out.0.extend_from_slice(&separator));
    from_utf16(rt, &out.0)
}

fn to_locale_string(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let (_, length) = copy_span(rt, array)?;
    super::super::check_native_stack(rt)?;
    let locales = arg(args, 0);
    let options = arg(args, 1);
    let mut out = Vec::new();
    for index in 0..length {
        if index > 0 {
            out.push(u16::from(b','));
        }
        let element = array.get(rt, index)?;
        super::super::protos::append_locale_element(rt, &mut out, element, locales, options)?;
    }
    from_utf16(rt, &out)
}

fn map(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    let callback = callback_arg(rt, args, 0)?;
    let callback = Callback::new(rt, callback, arg(args, 1))?;
    let created = species_create(rt, this, kind, Species::Length(length))?;
    let target = typed_array(&created).expect("validated typed array");
    if let Some(pure) = callback.pure(rt)
        && store_pure(rt, array, target, length, pure)?
    {
        return Ok(created);
    }
    for index in 0..length {
        let value = array.get(rt, index)?;
        let key = int_value(index as i64);
        let mapped = callback.call(rt, &[value, key, this])?;
        target.set(rt, index, mapped)?;
    }
    Ok(created)
}

/// [`map`]'s `length` stores into `target` for a [`Pure`] callback, in bulk where no store
/// converts anything that could run code: one primitive (a literal, or an argument not
/// passed) converted once, or the elements of `array` copied while it still holds them all
/// (the species constructor may have shrunk it). `false`, with nothing stored, otherwise,
/// and for a target that refuses writes.
///
/// # Errors
/// What converting the primitive raises (a `BigInt` into a Number array, or the reverse).
fn store_pure(rt: &mut Rt, array: &JsTypedArray, target: &JsTypedArray, length: usize, pure: Pure) -> PyResult<bool> {
    if length == 0 {
        return Ok(true);
    }
    if target.is_readonly() {
        return Ok(false);
    }
    let value = match pure {
        Pure::Argument(0) => {
            let (Some((src, held)), Some((dst, room))) = (array.span(), target.span()) else { return Ok(false) };
            if array.kind() != target.kind() || held < length || room < length {
                return Ok(false);
            }
            copy_slice(array.kind(), src, target.kind(), dst, length);
            return Ok(true);
        }
        Pure::Argument(1 | 2) => return Ok(false),
        Pure::Argument(_) => Value::UNDEFINED,
        Pure::Constant(value) if is_primitive(value) => value,
        Pure::Constant(_) => return Ok(false),
    };
    let bits = element::encode(rt, target.kind(), value)?;
    let Some((dst, _)) = target.span().filter(|&(_, room)| room >= length) else { return Ok(false) };
    // SAFETY: the target's current writable span holds `length` elements.
    unsafe { fill_bits(target, dst, 0, length, bits) };
    Ok(true)
}

/// `reduce`/`reduceRight`.
fn fold(rt: &mut Rt, this: Value, args: &[Value], right: bool) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let (_, length) = copy_span(rt, array)?;
    let callback = callback_arg(rt, args, 0)?;
    let callback = Callback::binary(rt, callback, Value::UNDEFINED)?;
    if let Some(pure) = callback.pure(rt) {
        let initial = if args.len() > 1 { args[1] } else { Value::MISSING };
        return pure_reduce(rt, pure, length, |rt, index| array.get(rt, index), initial, right, this);
    }
    let at = |step: usize| if right { length - 1 - step } else { step };
    let mut step = 0;
    let mut accumulator = if args.len() > 1 {
        args[1]
    } else {
        if length == 0 {
            return Err(type_error(rt, "Reduce of empty array with no initial value"));
        }
        step = 1;
        array.get(rt, at(0))?
    };
    while step < length {
        let index = at(step);
        let value = array.get(rt, index)?;
        let key = int_value(index as i64);
        accumulator = callback.reduce(rt, accumulator, value, key, this)?;
        step += 1;
    }
    Ok(accumulator)
}

fn reduce(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    fold(rt, this, args, false)
}

fn reduce_right(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    fold(rt, this, args, true)
}

/// Reverses `length` elements in place.
fn reverse_in_place(data: *mut u8, kind: ElemKind, length: usize) {
    let width = kind.width();
    let (mut low, mut high) = (0, length);
    while low + 1 < high {
        high -= 1;
        // SAFETY: `low < high < length`: two distinct elements of the live span.
        unsafe { ptr::swap_nonoverlapping(data.add(low * width), data.add(high * width), width) };
        low += 1;
    }
}

fn reverse(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    writable(rt, array, "reverse")?;
    let (data, length) = copy_span(rt, array)?;
    reverse_in_place(data, kind, length);
    Ok(this)
}

/// `set(source, offset)`.
fn set(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    writable(rt, array, "set")?;
    let kind = array.kind();
    let source = arg(args, 0);
    let offset = to_integer_or_infinity(rt, arg(args, 1))?;
    if offset < 0.0 {
        return Err(range_error(rt, "Offset should not be negative"));
    }
    if let Some(from) = typed_array(&source) {
        let source_kind = from.kind();
        let (dst, target_length) = copy_span(rt, array)?;
        let (src, source_length) = copy_span(rt, from)?;
        if offset + source_length as f64 > target_length as f64 {
            return Err(range_error(rt, "Range consisting of offset and length are out of bounds"));
        }
        if source_kind.is_bigint() != kind.is_bigint() {
            return Err(type_error(rt, "Content types of source and destination typed arrays are different"));
        }
        let dst = dst.wrapping_add((offset as usize) << kind.shift());
        copy_converted(source_kind, src, kind, dst, source_length);
        return Ok(Value::UNDEFINED);
    }
    let (_, target_length) = copy_span(rt, array)?;
    if is_python_bytes(rt, source) {
        let count = objects::bytes::len(source).unwrap_or(0);
        if offset + count as f64 > target_length as f64 {
            return Err(range_error(rt, "Range consisting of offset and length are out of bounds"));
        }
        let offset = offset as usize;
        // Raw spans only: the bytearray may be the very storage of this array
        // (`ArrayBuffer.fromBuffer(bytearray)`), so no slice of it may coexist with writes.
        buffer::with_contiguous_export(rt, source, |_, span| {
            if let Some((data, current)) = array.span() {
                let count = span.len().min(current.saturating_sub(offset));
                copy_converted(ElemKind::U8, span.cast::<u8>(), kind, data.wrapping_add(offset << kind.shift()), count);
            }
            Ok(())
        })?;
        return Ok(Value::UNDEFINED);
    }
    if source.is_undefined() || source.is_none() {
        return Err(type_error(rt, "Cannot convert undefined or null to object"));
    }
    let items = Gc::<List>::exact(source);
    let count = match items {
        Some(items) => list::len(items),
        None => length_of(rt, source)?,
    };
    if offset + count as f64 > target_length as f64 {
        return Err(range_error(rt, "Range consisting of offset and length are out of bounds"));
    }
    let offset = offset as usize;
    for index in 0..count {
        let value = match items {
            Some(items) => lookup_array_index(rt, items, index)?.unwrap_or(Value::UNDEFINED),
            None => item_of(rt, source, index)?,
        };
        let bits = element::encode(rt, kind, value)?;
        array.store(rt, offset + index, bits)?;
    }
    Ok(Value::UNDEFINED)
}

/// A slice copies in ascending index order if custom species returns an alias.
fn copy_slice(from: ElemKind, src: *const u8, to: ElemKind, dst: *mut u8, count: usize) {
    if count == 0 {
        return;
    }
    let bytes = count << from.shift();
    if from == to {
        if src.addr() < dst.addr() && ranges_overlap(src, bytes, dst, bytes) {
            for at in 0..bytes {
                // SAFETY: both live ranges hold `bytes` bytes. Each read precedes its write.
                unsafe { dst.add(at).write(src.add(at).read()) };
            }
        } else {
            // SAFETY: both ranges hold `bytes` bytes. A bulk move is equivalent to ascending reads here.
            unsafe { ptr::copy(src, dst, bytes) };
        }
    } else {
        convert_run(from, src, to, dst, count);
    }
}

/// Allocates the default-species slice and copies the selected part of the guarded view.
///
/// # Safety
/// `data` is live for `length` elements of the rooted builtin view `this` until the
/// copy finishes. The source bytes are not needed during GC allocation.
#[inline]
pub unsafe fn slice_elements(
    rt: &mut Rt, this: Value, data: *const u8, length: usize, start: i64, end: i64,
) -> PyResult<Value> {
    // SAFETY: the trace guarded the exact native class of the rooted view.
    let kind = unsafe { native::get_unchecked::<JsTypedArray>(&this) }.kind();
    let start = clamp_copy_bound(start, length);
    let count = clamp_copy_bound(end, length).saturating_sub(start);
    let bytes = count << kind.shift();
    let data = data.wrapping_add(start << kind.shift());
    let class = rt.type_of(this);
    if bytes <= INLINE_BYTES {
        let mut words = [0u64; 4];
        // SAFETY: the clamped source range contains `bytes` initialized bytes, and the
        // destination has room for them. The copy finishes before GC can run.
        unsafe { ptr::copy_nonoverlapping(data, words.as_mut_ptr().cast::<u8>(), bytes) };
        return JsInlineTypedArray::alloc(rt, class, kind, count, words);
    }
    // SAFETY: the clamped source range contains `bytes` initialized bytes.
    let cell = unsafe { super::copy_cell(data, bytes) }.ok_or_else(|| range_error(rt, "Array buffer allocation failed"))?;
    let plan = ViewPlan { buffer: Value::UNDEFINED, cell, byte_offset: 0, length: Some(count), readonly: false };
    alloc_array(rt, class, kind, plan)
}

fn slice(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    let start = relative_index(rt, arg(args, 0), length, 0)?;
    let end = relative_index(rt, arg(args, 1), length, length)?;
    let count = end.saturating_sub(start);
    let created = species_create(rt, this, kind, Species::Length(count))?;
    if count > 0 {
        let (src, current) = copy_span(rt, array)?;
        let count = end.min(current).saturating_sub(start);
        let target = typed_array(&created).expect("validated typed array");
        let (dst, _) = copy_span(rt, target)?;
        writable(rt, target, "slice")?;
        let src = src.wrapping_add(start << kind.shift());
        copy_slice(kind, src, target.kind(), dst, count);
    }
    Ok(created)
}

/// The default sort order: numeric, `-0` before `+0`, `NaN` last.
pub(super) fn default_order(kind: ElemKind, a: u64, b: u64) -> Ordering {
    if kind.is_float() {
        let (x, y) = (element::number(kind, a), element::number(kind, b));
        match (x.is_nan(), y.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => x.total_cmp(&y),
        }
    } else {
        element::integer(kind, a).cmp(&element::integer(kind, b))
    }
}

/// A stable bottom-up merge sort whose comparator may fail and may be inconsistent (a user
/// function): it never panics, and stops at the first error.
pub(super) fn merge_sort(items: &mut Vec<u64>, mut compare: impl FnMut(u64, u64) -> PyResult<f64>) -> PyResult<()> {
    let length = items.len();
    let mut merged = vec![0_u64; length];
    let mut width = 1;
    while width < length {
        let mut start = 0;
        while start < length {
            let middle = (start + width).min(length);
            let end = (start + 2 * width).min(length);
            let (mut left, mut right, mut out) = (start, middle, start);
            while left < middle && right < end {
                let order = compare(items[left], items[right])?;
                if order > 0.0 {
                    merged[out] = items[right];
                    right += 1;
                } else {
                    merged[out] = items[left];
                    left += 1;
                }
                out += 1;
            }
            merged[out..out + (middle - left)].copy_from_slice(&items[left..middle]);
            out += middle - left;
            merged[out..out + (end - right)].copy_from_slice(&items[right..end]);
            start = end;
        }
        core::mem::swap(items, &mut merged);
        width *= 2;
    }
    Ok(())
}

/// Sorts element bits by the default order or a user comparator (`undefined` for none).
fn sort_bits(rt: &mut Rt, kind: ElemKind, bits: &mut Vec<u64>, comparator: Value) -> PyResult<()> {
    if comparator.is_undefined() {
        bits.sort_by(|a, b| default_order(kind, *a, *b));
        return Ok(());
    }
    let callback = Callback::binary(rt, comparator, Value::UNDEFINED)?;
    merge_sort(bits, |a, b| {
        let x = element::decode(rt, kind, a)?;
        let y = element::decode(rt, kind, b)?;
        callback.compare(rt, x, y)
    })
}

/// The comparator argument (`undefined` or a function).
fn comparator_arg(rt: &mut Rt, args: &[Value], method: &str) -> PyResult<Value> {
    let comparator = arg(args, 0);
    if !comparator.is_undefined() && !is_callable(rt, comparator) {
        return Err(type_error(rt, format_args!("TypedArray.prototype.{method} requires the comparator argument to be a function or undefined")));
    }
    Ok(comparator)
}

/// The bits of the first `length` elements (positions now out of bounds read as zero bits).
fn snapshot(array: &JsTypedArray, length: usize) -> Vec<u64> {
    let kind = array.kind();
    let mut bits = vec![0_u64; length];
    if let Some((data, current)) = array.span() {
        for (index, slot) in bits.iter_mut().enumerate().take(current) {
            // SAFETY: `index < current` inside the live span.
            *slot = unsafe { read(data, kind, index) };
        }
    }
    bits
}

/// Writes sorted bits back into whatever part of the span is still live.
fn write_back(array: &JsTypedArray, bits: &[u64]) {
    let kind = array.kind();
    if let Some((data, current)) = array.span() {
        for (index, &item) in bits.iter().enumerate().take(current) {
            // SAFETY: `index < current` inside the live, writable span.
            unsafe { write(data, kind, index, item) };
        }
    }
}

fn sort(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let comparator = comparator_arg(rt, args, "sort")?;
    let array = this_array(rt, &this)?;
    writable(rt, array, "sort")?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    let mut bits = snapshot(array, length);
    sort_bits(rt, kind, &mut bits, comparator)?;
    write_back(array, &bits);
    Ok(this)
}

/// Allocates the default-species subarray over the receiver's backing cell, without touching bytes.
///
/// # Safety
/// `this` is a rooted exact builtin view of the given live `length`. That span, and hence
/// the new view's subslice of the raw backing allocation, must stay in bounds until publication.
#[inline]
pub unsafe fn subarray_view(rt: &mut Rt, this: Value, length: usize, start: i64, end: i64) -> PyResult<Value> {
    // SAFETY: the trace guarded the exact native class of the rooted view.
    let array = unsafe { native::get_unchecked::<JsTypedArray>(&this) };
    let kind = array.kind();
    let start = clamp_copy_bound(start, length);
    let length = if end == i64::MAX && array.core.is_tracking() {
        None
    } else {
        Some(clamp_copy_bound(end, length).saturating_sub(start))
    };
    let plan = ViewPlan {
        buffer: array.buffer(rt, this)?, cell: array.core.cell.rc(),
        byte_offset: array.core.byte_offset.get() + (start << kind.shift()),
        length, readonly: array.is_readonly(),
    };
    let class = rt.type_of(this);
    alloc_array(rt, class, kind, plan)
}

fn subarray(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let buffer = array.buffer(rt, this)?;
    let source_length = array.length();
    let begin = relative_index(rt, arg(args, 0), source_length, 0)?;
    let end = arg(args, 1);
    let length = if array.core.is_tracking() && end.is_undefined() {
        None
    } else {
        let end = relative_index(rt, end, source_length, source_length)?;
        Some(end.saturating_sub(begin))
    };
    let byte_offset = array.core.byte_offset.get() + (begin << kind.shift());
    species_create(rt, this, kind, Species::View { buffer, byte_offset, length })
}

fn to_reversed(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    let created = create_same(rt, kind, length)?;
    let target = typed_array(&created).expect("fresh typed array");
    if let (Some((src, current)), Some((dst, _))) = (array.span(), target.span()) {
        for index in 0..length {
            let from = length - 1 - index;
            if from < current {
                // SAFETY: `from < current` in the source span, `index < length` in the
                // fresh one; distinct allocations.
                unsafe { write(dst, kind, index, read(src, kind, from)) };
            }
        }
    }
    Ok(created)
}

fn to_sorted(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let comparator = comparator_arg(rt, args, "toSorted")?;
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    let created = create_same(rt, kind, length)?;
    let mut bits = snapshot(array, length);
    sort_bits(rt, kind, &mut bits, comparator)?;
    write_back(typed_array(&created).expect("fresh typed array"), &bits);
    Ok(created)
}

fn with(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let (_, length) = copy_span(rt, array)?;
    let relative = to_integer_or_infinity(rt, arg(args, 0))?;
    let index = if relative >= 0.0 { relative } else { length as f64 + relative };
    let bits = element::encode(rt, kind, arg(args, 1))?;
    let current = array.length();
    if !(index >= 0.0 && index < current as f64) {
        return Err(range_error(rt, "index is out of range"));
    }
    // A tracking view may have lost trailing elements during argument coercion. They
    // read as `undefined`, which becomes NaN for float kinds and throws for BigInt.
    let missing = if current < length { Some(element::encode(rt, kind, Value::UNDEFINED)?) } else { None };
    let created = create_same(rt, kind, length)?;
    let target = typed_array(&created).expect("fresh typed array");
    if let (Some((src, current)), Some((dst, _))) = (array.span(), target.span()) {
        copy_converted(kind, src, kind, dst, current.min(length));
        if let Some(missing) = missing {
            // SAFETY: the missing suffix lies within the newly allocated `length` elements.
            unsafe { fill_bits(target, dst, current, length, missing) };
        }
    }
    target.store(rt, index as usize, bits)?;
    Ok(created)
}

fn entries(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    new_iterator(rt, this, ITERATE_ENTRIES)
}

fn keys(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    new_iterator(rt, this, ITERATE_KEYS)
}

fn values(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    new_iterator(rt, this, ITERATE_VALUES)
}

/// `TypedArray.from(source, mapFn?, thisArg?)`.
fn from(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    let source = arg(args, 0);
    let map_fn = arg(args, 1);
    let this_arg = arg(args, 2);
    let mapping = !map_fn.is_undefined();
    if mapping && !is_callable(rt, map_fn) {
        return Err(type_error(rt, "TypedArray.from: the mapping function is not a function"));
    }
    if source.is_undefined() || source.is_none() {
        return Err(type_error(rt, "Cannot convert undefined or null to object"));
    }
    let method = control::iterator_property(rt, source)?;
    let builtin = Gc::<Type>::downcast(class).and_then(|ty| exact_kind_of_class(rt, ty)).is_some();
    if !mapping && builtin && let Some(src) = typed_array(&source)
        && let Some(method) = method && typed_values_method(rt, method, source)
        && NativeKind::Array.pristine_next(rt)
    {
        let source_kind = src.kind();
        let (_, count) = copy_span(rt, src)?;
        let created = create_from_class(rt, class, count)?;
        let target = typed_array(&created).expect("validated typed array");
        if source_kind.is_bigint() != target.kind().is_bigint() {
            return Err(type_error(rt, "Content types of source and destination typed arrays are different"));
        }
        if let (Some((src_data, current)), Some((dst, _))) = (src.span(), target.span()) {
            writable(rt, target, "from")?;
            copy_converted(source_kind, src_data, target.kind(), dst, count.min(current));
        }
        return Ok(created);
    }
    let items = if let Some(items) = Gc::<List>::exact(source) && control::array_values_method(rt, method) {
        array_snapshot(rt, items, !mapping && builtin)?
    } else if is_iterable(rt, source, method) {
        collect(rt, source, method)?
    } else {
        let count = length_of(rt, source)?;
        let collected = list::with_capacity(rt, count)?;
        for index in 0..count {
            let value = item_of(rt, source, index)?;
            list::append(rt, collected, value)?;
        }
        collected
    };
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, items.value(rt));
        let count = list::len(items);
        let created = create_from_class(rt, class, count)?;
        roots.set(1, created);
        let target = typed_array(&created).expect("validated typed array");
        for index in 0..count {
            let mut value = list::item_at(items, index).unwrap_or(Value::UNDEFINED);
            if mapping {
                value = call_this(rt, map_fn, this_arg, &[value, int_value(index as i64)])?;
            }
            target.set(rt, index, value)?;
        }
        Ok(created)
    })
}

/// A descriptor lookup on a native typed array can bind `values` to its receiver.
fn typed_values_method(rt: &Rt, method: Value, source: Value) -> bool {
    let original = state_rt(rt, &TYPED_VALUES);
    method == original || matches!(objects::descr::native_entry(method),
        Some(objects::descr::NativeEntry::Bound { def, bound }) if bound == source &&
            objects::descr::native_def(original).is_some_and(|saved| core::ptr::eq(def, saved)))
}

/// `TypedArray.of(...items)`.
fn of(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    let created = create_from_class(rt, class, args.len())?;
    let target = typed_array(&created).expect("validated typed array");
    for (index, &value) in args.iter().enumerate() {
        target.set(rt, index, value)?;
    }
    Ok(created)
}

// ---------------------------------------------------------------------------------------
// Python protocol.
// ---------------------------------------------------------------------------------------

fn py_len(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(int_value(this_array(rt, &this)?.length() as i64))
}

fn py_iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    new_iterator(rt, this, ITERATE_VALUES)
}

/// A Python sequence index (negative from the end) checked against the current length.
fn py_index(rt: &mut Rt, array: &JsTypedArray, key: Value) -> PyResult<usize> {
    let index = number::index_isize(rt, key, Some(Exc::IndexError))?;
    let length = array.length();
    let index = if index < 0 { index + length as isize } else { index };
    usize::try_from(index)
        .ok()
        .filter(|&index| index < length)
        .ok_or_else(|| rt.raise(Exc::IndexError, "typed array index out of range"))
}

fn py_getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let index = py_index(rt, array, key)?;
    array.get(rt, index)
}

fn py_setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let index = py_index(rt, array, args[0])?;
    array.set(rt, index, args[1])?;
    Ok(Value::NONE)
}

/// `Uint8Array(3) [1, 2, 3]`, as Node shows it (at most 100 elements).
fn py_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    let kind = array.kind();
    let class = rt.type_of(this).display_name().to_string();
    let length = array.length();
    let mut text = format!("{class}({length}) [");
    if let Some((data, count)) = array.span() {
        let shown = count.min(100);
        for index in 0..shown {
            text.push_str(if index == 0 { " " } else { ", " });
            // SAFETY: `index < count` inside the live span.
            push_element(&mut text, kind, unsafe { read(data, kind, index) });
            if kind.is_bigint() {
                text.push('n');
            }
        }
        if count > shown {
            let _ = write!(text, ", ... {} more item{}", count - shown, if count - shown == 1 { "" } else { "s" });
        }
        if count > 0 {
            text.push(' ');
        }
    }
    text.push(']');
    new_str(rt, &text)
}

/// The Python export: the live elements with their `struct` format, pinned by a lease on
/// the buffer's cell.
///
/// # Safety
/// Called only by the buffer protocol, as [`BufferProcs::get`].
unsafe fn export(rt: &mut Rt, this: Value, _flags: BufferFlags) -> PyResult<BufferExport> {
    let Some(array) = typed_array(&this) else {
        return Err(type_error(rt, "a bytes-like object is required"));
    };
    super::pin_view(rt, this)?;
    let kind = array.kind();
    let Some((data, count)) = array.span() else {
        return Err(type_error(rt, "Cannot export a typed array whose ArrayBuffer is detached"));
    };
    let access = if array.core.is_readonly() { BufferAccess::ReadOnly } else { BufferAccess::Writable };
    let lease = CellLease::acquire(array.core.cell.rc());
    // SAFETY: as for the `ArrayBuffer` export: the lease pins the cell's storage, which is
    // not freed or moved while an export is counted; `count` whole elements of `kind`'s
    // format lie at `data`.
    Ok(unsafe { BufferExport::contiguous_1d(data, count << kind.shift(), kind.format(), kind.width(), access, Some(lease)) })
}

static PROCS: BufferProcs = BufferProcs::new(export);

// ---------------------------------------------------------------------------------------
// Iterators.
// ---------------------------------------------------------------------------------------

/// Iterator kind: indices.
const ITERATE_KEYS: u8 = 0;
/// Iterator kind: elements.
const ITERATE_VALUES: u8 = 1;
/// Iterator kind: `[index, element]` pairs.
const ITERATE_ENTRIES: u8 = 2;

/// The payload of a typed array iterator: live (reads the current length on every step).
struct ArrayIterator {
    /// The array, or `undefined` once exhausted.
    array: core::cell::Cell<Value>,
    index: core::cell::Cell<usize>,
    kind: u8,
}

// SAFETY: the one GC edge is traced; it is only replaced by the immediate `undefined`.
unsafe impl native::NativeObject for ArrayIterator {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.array.get());
    }
}

static ITERATOR_METHODS: &[MethodDef] = &[
    MethodDef::method("__iter__", NativeFn::NoArgs(iterator_self)),
    MethodDef::method("__next__", NativeFn::NoArgs(iterator_dunder_next)),
    MethodDef::method("next", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: iterator_next }),
];

fn new_iterator(rt: &mut Rt, this: Value, kind: u8) -> PyResult<Value> {
    let array = this_array(rt, &this)?;
    copy_span(rt, array)?;
    let class = registered(rt, &JS_TYPED_ARRAY_ITERATOR_TYPE)?;
    native::alloc(
        rt,
        class,
        ArrayIterator { array: core::cell::Cell::new(this), index: core::cell::Cell::new(0), kind },
    )
}

fn iterator_self(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

/// The next item, `None` once exhausted.
fn iterator_step(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    let Some(state) = native::get::<ArrayIterator>(&this) else {
        return Err(type_error(rt, "next method called on incompatible receiver"));
    };
    let array_value = state.array.get();
    let Some(array) = typed_array(&array_value) else {
        return Ok(None);
    };
    let (_, length) = copy_span(rt, array)?;
    let index = state.index.get();
    if index >= length {
        state.array.set(Value::UNDEFINED);
        return Ok(None);
    }
    state.index.set(index + 1);
    let key = int_value(index as i64);
    match state.kind {
        ITERATE_KEYS => Ok(Some(key)),
        ITERATE_VALUES => array.get(rt, index).map(Some),
        _ => {
            let value = array.get(rt, index)?;
            list::from_slice(rt, &[key, value]).map(Some)
        }
    }
}

fn iterator_dunder_next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    match iterator_step(rt, this)? {
        Some(item) => Ok(item),
        None => Err(rt.raise(Exc::StopIteration, ErrArg::Empty)),
    }
}

/// JS `next()`: `{ value, done }`.
fn iterator_next(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    let item = iterator_step(rt, this)?;
    super::super::iterator_result(rt, item.unwrap_or(Value::UNDEFINED), item.is_none())
}

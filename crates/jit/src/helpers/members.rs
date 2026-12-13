//! Non-reentrant JavaScript member and operator helpers.

use abi::{Thread, Value};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, lookup_to_abi, to_abi, unit_to_abi};
use vm::js_runtime::buffers::{self, AtomicOp, ElemKind, Search};
use vm::js_runtime::{self, typed_array};

use super::{ALLOC_RAISE, ArgKind, Effects, IrType, TH, VL, runtime};

const BUFFER_STORE: Effects = Effects::STORE.with(Effects::STORE_BUFFER);

super::js_helpers!(members;
    /// Canonical numeric or decimal-string array index; `-1` for a named property.
    JS_INDEX => ("js_index", index, &[VL], IrType::I64, Effects::PURE),
    /// UTF-16 length of an exact string, including astral code points.
    JS_UTF16_LEN => ("js_utf16_len", utf16_len, &[VL], IrType::I64, Effects::PURE),
    /// UTF-16 code unit at a signed integer index of an exact string, or -1 out of bounds.
    JS_UTF16_UNIT => ("js_utf16_unit", utf16_unit, &[VL, ArgKind::I64], IrType::I64, Effects::PURE),
    /// UTF-16 own indexed character of an exact string; `MISSING` out of bounds.
    JS_UTF16_ITEM => ("js_utf16_item", utf16_item, &[TH, VL, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// Own element of an exact array, or `MISSING` for a hole or out-of-range index.
    JS_LIST_OWN => ("js_list_own", list_own, &[VL, ArgKind::I64], IrType::VAL, Effects::LOAD),
    /// Indexed assignment to an exact array, creating holes and publishing presence.
    JS_LIST_SET => ("js_list_set", list_set, &[TH, VL, ArgKind::I64, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_LIST)),
    /// `length` assignment to an exact array without element descriptors or locks: truncates,
    /// or grows with holes.
    JS_LIST_RESIZE => ("js_list_resize", list_resize, &[TH, VL, ArgKind::I64], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_LIST)),
    /// Reads own data on an exact ordinary dict; declines accessors and inherited keys.
    JS_OWN_DATA => ("js_own_data", own_data, &[TH, VL, VL], IrType::VAL, Effects::LOAD),
    /// The getter of an exact plain dict's own accessor (`js_runtime::own_getter`), or
    /// `MISSING`.
    JS_OWN_GETTER => ("js_own_getter", own_getter, &[TH, VL, VL], IrType::VAL, Effects::LOAD),
    /// Reads an exact dict's own data entry at its trained index and descriptor-layout proof
    /// (`vm::jit_api::js_cache::dict_data_bits`), or `MISSING`.
    JS_DICT_DATA => ("js_dict_data", dict_data, &[TH, VL, ArgKind::I64, VL], IrType::VAL, Effects::LOAD),
    /// Reads a module namespace's local export at its trained keys versions (the export
    /// table's in the low half, the module environment's in the high half) and entry index
    /// (`vm::js_runtime::local_export`), or `MISSING`.
    JS_NAMESPACE_LOCAL => ("js_namespace_local", namespace_local, &[VL, ArgKind::I64, ArgKind::I64], IrType::VAL, Effects::LOAD),
    /// Reads a compiled JS function's own data property at its trained storage index (low
    /// half) and descriptor-metadata keys version (high half;
    /// `vm::js_runtime::function_own_data`), or `MISSING`.
    JS_FUNCTION_DATA => ("js_function_data", function_data, &[TH, VL, ArgKind::I64, VL], IrType::VAL, Effects::LOAD),
    /// The getter of an exact JS dict's own accessor at its trained index and descriptor-layout
    /// proof (`vm::jit_api::js_cache::dict_getter_bits`), or `MISSING`.
    JS_DICT_GETTER => ("js_dict_getter", dict_getter, &[TH, VL, ArgKind::I64, VL], IrType::VAL, Effects::LOAD),
    /// The getter of the accessor an exact `JsProtoDict` inherits from its prototype, at its
    /// trained index and descriptor-layout proof on that prototype
    /// (`vm::jit_api::js_cache::proto_getter_bits`), or `MISSING`.
    JS_PROTO_GETTER => ("js_proto_getter", proto_getter, &[TH, VL, ArgKind::I64, VL], IrType::VAL, Effects::LOAD),
    /// Named ordinary data read across layouts, including a proven chain miss.
    JS_NAMED_PROPERTY => ("js_named_property", named_property, &[TH, VL, VL], IrType::VAL, Effects::LOAD),
    /// Live named-property PIC action. Untrained sites and accessor calls decline.
    JS_PROPERTY_IC => ("js_property_ic", property_ic, &[TH, ArgKind::Ptr, VL], IrType::VAL, Effects::LOAD),
    /// A JS symbol's own data on an exact plain dict, or `undefined` for an own miss when the
    /// trace pinned `Object.prototype`'s absence of the key (nonzero third argument).
    JS_DICT_SYMBOL => ("js_dict_symbol", dict_symbol, &[TH, VL, VL, ArgKind::I64], IrType::VAL, Effects::LOAD),
    /// `obj[sym] = value` on a JS class instance under a guarded
    /// `js_runtime::instance_symbol_store_plan`: `None` once stored (inline, or in its dict,
    /// materialised first when the pair does not fit), `MISSING` with nothing done when its
    /// dict carries descriptor metadata.
    JS_SYMBOL_STORE => ("js_symbol_store", symbol_store, &[TH, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE)),
    /// Reads a native receiver's own data entry at its trained index and proof
    /// (`vm::jit_api::js_cache::native_data_bits`), or `MISSING`.
    JS_NATIVE_DATA => ("js_native_data", native_data, &[TH, VL, ArgKind::I64, VL], IrType::VAL, Effects::LOAD),
    /// Callback-free `instanceof` on an exact function, or `MISSING` before any lookup effects.
    JS_FUNCTION_INSTANCEOF => ("js_function_instanceof", function_instanceof, &[TH, VL, VL], IrType::VAL, Effects::LOAD),
    /// Current length of a TypedArray of any element kind; its buffer may detach or resize.
    JS_TYPED_LEN => ("js_typed_len", typed_len, &[VL], IrType::I64, Effects::LOAD),
    /// Sequentially consistent BigInt load or RMW; allocates the old element after the access.
    JS_ATOMIC_BIGINT => ("js_atomic_bigint", atomic_bigint,
        &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::I64, VL, VL], IrType::VAL, ALLOC_RAISE.with(BUFFER_STORE)),
    /// Sequentially consistent BigInt store; the trace returns the original BigInt.
    JS_ATOMIC_BIGINT_STORE => ("js_atomic_bigint_store", atomic_bigint_store,
        &[ArgKind::Ptr, ArgKind::I64, VL], IrType::NIL, BUFFER_STORE),
    /// Numeric indexed read of a TypedArray of any class; `undefined` for invalid or
    /// out-of-range indices.
    JS_TYPED_GET => ("js_typed_get", typed_get, &[VL, VL], IrType::VAL, Effects::LOAD),
    /// Widen an endian-resolved binary16 word to binary64.
    JS_DATAVIEW_F16_GET => ("js_dataview_f16_get", data_view_f16_get, &[ArgKind::I64], IrType::FLT, Effects::PURE),
    /// Round a Number to the raw bits of binary16.
    JS_DATAVIEW_F16_SET => ("js_dataview_f16_set", data_view_f16_set, &[ArgKind::F64], IrType::I64, Effects::PURE),
    /// Box an endian-resolved signed or unsigned 64-bit BigInt.
    JS_DATAVIEW_BIGINT_GET => ("js_dataview_bigint_get", data_view_bigint_get, &[TH, ArgKind::I64, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE),
    /// Truncate an exact BigInt to its low 64 two's-complement bits.
    JS_DATAVIEW_BIGINT_SET => ("js_dataview_bigint_set", data_view_bigint_set, &[VL], IrType::I64, Effects::LOAD),
    /// Numeric indexed write of a writable TypedArray of any class with a non-coercive
    /// primitive operand.
    JS_TYPED_SET => ("js_typed_set", typed_set, &[VL, VL, VL], IrType::NIL, Effects::STORE),
    /// Copies a checked run of typed-array elements, preserving aliased sources.
    JS_TYPED_SET_COPY => ("js_typed_set_copy", typed_set_copy,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::NIL, Effects::STORE),
    /// Copies a dense primitive array to a live writable view; `MISSING` before any write on a miss.
    JS_TYPED_SET_ARRAY => ("js_typed_set_array", typed_set_array,
        &[ArgKind::Ptr, ArgKind::I64, VL, ArgKind::I64, ArgKind::I64], IrType::VAL, Effects::STORE),
    /// Moves a clamped run of elements within the resolved view.
    JS_TYPED_COPY_WITHIN => ("js_typed_copy_within", typed_copy_within,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::NIL, Effects::STORE),
    /// Allocates a slice of the resolved view with the already-proven default species.
    JS_TYPED_SLICE => ("js_typed_slice", typed_slice,
        &[TH, VL, ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::VAL,
        ALLOC_RAISE.with(Effects::LOAD)),
    /// Default-species subarray of a view with an already published backing.
    JS_TYPED_SUBARRAY => ("js_typed_subarray", typed_subarray,
        &[TH, VL, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// Default-species subarray that may promote its receiver's private backing.
    JS_TYPED_SUBARRAY_PUBLISH => ("js_typed_subarray_publish", typed_subarray,
        &[TH, VL, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::VAL, ALLOC_RAISE.with(Effects::STORE)),
    /// Fills an integer-bounded range of a live, writable Number typed array.
    JS_TYPED_FILL => ("js_typed_fill", typed_fill, &[VL, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::VAL, Effects::STORE),
    /// `indexOf`/`lastIndexOf`/`includes` of any value from an integer fromIndex over the
    /// elements of a live fixed-length view the trace resolved (`buffers::search_elements`):
    /// the index or -1.
    JS_TYPED_SEARCH => ("js_typed_search", typed_search,
        &[ArgKind::Ptr, ArgKind::I64, VL, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// `Bun.indexOfLine` from an integer offset over the bytes of a live view the trace
    /// resolved (`buffers::line_index`): the index or -1.
    JS_INDEX_OF_LINE => ("js_index_of_line", index_of_line, &[ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// The `for … in` key iterator of a source whose enumeration starts without user code
    /// (`js_runtime::for_in_iterator`), or `MISSING` before any effect.
    JS_FOR_IN => ("js_for_in", for_in, &[TH, VL], IrType::VAL, ALLOC_RAISE.with(Effects::LOAD)),
    /// Binds an ordinary non-strict receiver using the callee's realm global.
    JS_SLOPPY_THIS => ("js_sloppy_this", sloppy_this, &[TH, VL, VL], IrType::VAL, ALLOC_RAISE),
    /// Finds a primitive switch key in its immutable case table, or -1.
    JS_SWITCH => ("js_switch", switch_key, &[VL, VL], IrType::VAL, Effects::PURE),
    /// Checked private field/method read or brand test; MISSING for an accessor/error.
    JS_PRIVATE_READ => ("js_private_read", private_read, &[ArgKind::I64, VL, VL], IrType::VAL, Effects::LOAD),
    /// A receiver's record in a guarded brand's weak table, or MISSING: the reads of one
    /// receiver's private names share it.
    JS_PRIVATE_RECORD => ("js_private_record", private_record, &[VL, VL], IrType::VAL, Effects::LOAD),
    /// One current enumerable key on a callback-free ordinary dictionary layer.
    JS_FOR_IN_KEY => ("js_for_in_key", for_in_key, &[TH, VL], IrType::VAL, Effects::STORE.with(Effects::STORE_ITER)),
    /// Completes a final-layer exhausted for-in step, else declines without advancing.
    JS_FOR_IN_END => ("js_for_in_end", for_in_end, &[TH, VL], IrType::I64, Effects::STORE),
    /// Escape HTML metacharacters in an exact string without coercion.
    JS_ESCAPE_HTML => ("js_escape_html", escape_html, &[TH, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
);

/// # Safety
/// `th` is the live trace thread.
unsafe extern "C" fn sloppy_this(th: *mut Thread, receiver: Value, global: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(js_runtime::bind_sloppy_this(rt, receiver, global))
}

/// # Safety
/// `th` is the live trace thread.
unsafe extern "C" fn for_in_key(th: *mut Thread, state: Value) -> u64 {
    // SAFETY: caller contract.
    js_runtime::next_for_in_key(unsafe { objects::Rt::from_thread_ref(th) }, state)
        .unwrap_or(Value::MISSING).to_bits()
}

/// # Safety
/// `th` is the live trace thread.
unsafe extern "C" fn for_in_end(th: *mut Thread, state: Value) -> i64 {
    // SAFETY: caller contract.
    i64::from(js_runtime::finish_for_in(unsafe { objects::Rt::from_thread_ref(th) }, state))
}

const fn elem_kind(kind: i64) -> ElemKind {
    ElemKind::from_tag(kind as u8).expect("recorded element kind")
}

unsafe extern "C" fn typed_set_copy(dst: *mut u8, to: i64, src: *const u8, from: i64, count: i64) {
    // SAFETY: the trace bounded both live ranges and guarded the kinds and writability.
    unsafe { js_runtime::buffers::set_elements(dst, elem_kind(to), src, elem_kind(from), count as usize) };
}

unsafe extern "C" fn typed_set_array(dst: *mut u8, len: i64, items: Value, offset: i64, kind: i64) -> u64 {
    let items = Gc::<List>::exact(items).expect("guarded exact array");
    // SAFETY: the trace resolved the live writable `dst` and guarded the kind and exact array.
    unsafe { js_runtime::buffers::set_array_elements(dst, len as usize, items, offset as usize, elem_kind(kind)) }.to_bits()
}

unsafe extern "C" fn typed_copy_within(data: *mut u8, len: i64, kind: i64, target: i64, start: i64, end: i64) {
    // SAFETY: the trace resolved `len` live writable elements of the guarded kind.
    unsafe { js_runtime::buffers::copy_within_elements(data, len as usize, elem_kind(kind), target, start, end) };
}

unsafe extern "C" fn typed_slice(
    th: *mut Thread, this: Value, data: *const u8, len: i64, start: i64, end: i64,
) -> u64 {
    // SAFETY: the trace published the rooted view and resolved its live span and default species.
    to_abi(unsafe { js_runtime::buffers::slice_elements(runtime(th), this, data, len as usize, start, end) })
}

unsafe extern "C" fn typed_subarray(th: *mut Thread, this: Value, len: i64, start: i64, end: i64) -> u64 {
    // SAFETY: the trace published the rooted view and resolved its live length and default species.
    to_abi(unsafe { js_runtime::buffers::subarray_view(runtime(th), this, len as usize, start, end) })
}

extern "C" fn typed_fill(this: Value, value: i64, start: i64, end: i64) -> u64 {
    js_runtime::buffers::fill_int_range(this, value, start, end).to_bits()
}

/// # Safety
/// The trace proved `count` elements of `kind` live at `data`.
unsafe extern "C" fn typed_search(
    data: *const u8, count: i64, value: Value, from: i64, kind: ElemKind, mode: Search,
) -> i64 {
    // SAFETY: caller contract.
    unsafe { js_runtime::buffers::search_elements(data, count as usize, kind, value, from, mode) }
}

/// # Safety
/// The trace proved `len` bytes live at `data`.
unsafe extern "C" fn index_of_line(data: *const u8, len: i64, offset: i64) -> i64 {
    // SAFETY: caller contract.
    js_runtime::buffers::line_index(unsafe { core::slice::from_raw_parts(data, len as usize) }, offset)
}

extern "C" fn switch_key(value: Value, table: Value) -> u64 {
    let keys = Gc::<objects::tuple::Tuple>::exact(table).expect("guarded switch table");
    js_runtime::switch_lookup(value, keys).to_bits()
}

extern "C" fn private_read(op: i64, object: Value, brand: Value) -> u64 {
    js_runtime::private_read(op, object, brand).unwrap_or(Value::MISSING).to_bits()
}

/// # Safety
/// `table` is the weak table of the brand the trace guarded.
unsafe extern "C" fn private_record(table: Value, object: Value) -> u64 {
    // SAFETY: caller contract.
    unsafe { js_runtime::private_record(table, object) }.to_bits()
}

extern "C" fn index(key: Value) -> i64 {
    js_runtime::canonical_index(key).map_or(-1, |index| index as i64)
}

extern "C" fn utf16_len(text: Value) -> i64 {
    let text = Gc::<Str>::exact(text).expect("exact string guard");
    string::utf16_len(text) as i64
}

extern "C" fn utf16_unit(text: Value, index: i64) -> i64 {
    let text = Gc::<Str>::exact(text).expect("exact string guard");
    usize::try_from(index).ok().and_then(|at| string::utf16_unit_at(text, at)).map_or(-1, i64::from)
}

unsafe extern "C" fn utf16_item(th: *mut Thread, text: Value, index: i64) -> u64 {
    let text = Gc::<Str>::exact(text).expect("exact string guard");
    // SAFETY: the trace publishes its live values before this allocating helper.
    let rt = unsafe { runtime(th) };
    to_abi(string::utf16_char_at(rt, text, index as usize).map(|v| v.unwrap_or(Value::MISSING)))
}

/// # Safety
/// The trace owns `th` and publishes its live values before this allocating helper.
unsafe extern "C" fn escape_html(th: *mut Thread, text: Gc<Str>) -> u64 {
    // SAFETY: caller contract; the trace owns the thread.
    to_abi(js_runtime::escape_html_string(unsafe { runtime(th) }, text))
}

extern "C" fn list_own(items: Value, index: i64) -> u64 {
    let items = Gc::<List>::exact(items).expect("exact list guard");
    let index = index as usize;
    let value = if list::has_own_index(items, index) {
        list::item_at(items, index).expect("in-bounds own index")
    } else {
        Value::MISSING
    };
    value.to_bits()
}

unsafe extern "C" fn list_set(th: *mut Thread, items: Value, index: i64, item: Value) -> u64 {
    let items = Gc::<List>::exact(items).expect("exact list guard");
    // SAFETY: the trace publishes its live values before this allocating helper.
    let rt = unsafe { runtime(th) };
    unit_to_abi(js_runtime::set_index(rt, items, index as usize, item))
}

unsafe extern "C" fn list_resize(th: *mut Thread, items: Value, length: i64) -> u64 {
    let items = Gc::<List>::exact(items).expect("exact list guard");
    // SAFETY: the trace publishes its live values before this allocating helper.
    let rt = unsafe { runtime(th) };
    unit_to_abi(js_runtime::resize_list(rt, items, length as usize))
}

unsafe extern "C" fn own_data(th: *mut Thread, object: Value, key: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    js_runtime::named_own_data(unsafe { runtime(th) }, object, key).unwrap_or(Value::MISSING).to_bits()
}

unsafe extern "C" fn own_getter(th: *mut Thread, object: Value, key: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    js_runtime::own_getter(unsafe { runtime(th) }, object, key).unwrap_or(Value::MISSING).to_bits()
}

unsafe extern "C" fn dict_data(th: *mut Thread, object: Value, bits: i64, name: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    let rt = unsafe { runtime(th) };
    vm::jit_api::js_cache::dict_data_entry(rt, object, bits.cast_unsigned(), name).to_bits()
}

#[expect(clippy::cast_possible_truncation, reason = "unpacks the two keys versions the recorder packed")]
extern "C" fn namespace_local(object: Value, keys: i64, index: i64) -> u64 {
    let keys = keys.cast_unsigned();
    let Ok(index) = u32::try_from(index) else { return Value::MISSING.to_bits() };
    vm::js_runtime::local_export(object, keys as u32, (keys >> 32) as u32, index)
        .unwrap_or(Value::MISSING)
        .to_bits()
}

#[expect(clippy::cast_possible_truncation, reason = "unpacks the two words the recorder packed")]
unsafe extern "C" fn function_data(th: *mut Thread, object: Value, slot: i64, name: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    let rt = unsafe { runtime(th) };
    let slot = slot.cast_unsigned();
    js_runtime::function_own_data(rt, object, slot as u32, name, (slot >> 32) as u32)
        .unwrap_or(Value::MISSING)
        .to_bits()
}

unsafe extern "C" fn dict_getter(th: *mut Thread, object: Value, bits: i64, name: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    let rt = unsafe { runtime(th) };
    vm::jit_api::js_cache::dict_getter_entry(rt, object, bits.cast_unsigned(), name).to_bits()
}

unsafe extern "C" fn proto_getter(th: *mut Thread, object: Value, bits: i64, name: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    let rt = unsafe { runtime(th) };
    vm::jit_api::js_cache::proto_getter_entry(rt, object, bits.cast_unsigned(), name).to_bits()
}

unsafe extern "C" fn named_property(th: *mut Thread, object: Value, key: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    js_runtime::named_property(unsafe { runtime(th) }, object, key).unwrap_or(Value::MISSING).to_bits()
}

unsafe extern "C" fn property_ic(th: *mut Thread, site: *const vm::code::AttrCache, object: Value) -> u64 {
    // SAFETY: the trace roots the code owning this site; the probe runs no guest code.
    let (rt, site) = unsafe { (runtime(th), &*site) };
    vm::jit_api::js_cache::get_prop_hit(rt, site, object).unwrap_or(Value::MISSING).to_bits()
}

unsafe extern "C" fn dict_symbol(th: *mut Thread, object: Value, key: Value, miss_ok: i64) -> u64 {
    // SAFETY: the trace owns the live thread throughout this callback-free probe.
    match js_runtime::plain_symbol_own(unsafe { runtime(th) }, object, key, true) {
        Some(Some(value)) => value,
        Some(None) if miss_ok != 0 => Value::UNDEFINED,
        _ => Value::MISSING,
    }
    .to_bits()
}

unsafe extern "C" fn symbol_store(th: *mut Thread, object: Value, key: Value, value: Value) -> u64 {
    // SAFETY: the trace publishes its live values before this allocating helper.
    let rt = unsafe { runtime(th) };
    lookup_to_abi(js_runtime::instance_symbol_store(rt, object, key, value).map(|done| done.then_some(Value::NONE)))
}

unsafe extern "C" fn native_data(th: *mut Thread, storage: Value, bits: i64, name: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    let rt = unsafe { runtime(th) };
    vm::jit_api::js_cache::native_data_entry(rt, storage, bits.cast_unsigned(), name).to_bits()
}

unsafe extern "C" fn function_instanceof(th: *mut Thread, value: Value, ctor: Value) -> u64 {
    // SAFETY: the thread and boxed arguments are live throughout this call.
    js_runtime::instance_of_function_fast(unsafe { runtime(th) }, value, ctor)
        .map_or(Value::MISSING, Value::from_bool)
        .to_bits()
}

unsafe extern "C" fn atomic_bigint(th: *mut Thread, at: *mut u8, kind: i64, op: i64, value: Value, replacement: Value) -> u64 {
    let kind = ElemKind::from_tag(kind as u8).expect("recorded element kind");
    // SAFETY: the trace published its live values and guarded the address and BigInt operands.
    let result = unsafe { buffers::atomic_bigint(runtime(th), at, kind, AtomicOp::from_raw(op), value, replacement) };
    to_abi(result)
}

unsafe extern "C" fn atomic_bigint_store(at: *mut u8, kind: i64, value: Value) {
    let kind = ElemKind::from_tag(kind as u8).expect("recorded element kind");
    // SAFETY: the trace guarded a live, writable element's address and the BigInt operand.
    unsafe { buffers::atomic_bigint_store(at, kind, value) };
}

extern "C" fn typed_len(array: Value) -> i64 {
    // Any element kind: the trace reads `length` of `BigInt64Array`s too.
    vm::js_runtime::buffers::typed_array(&array).expect("TypedArray class guard").length() as i64
}

extern "C" fn typed_get(array: Value, key: Value) -> u64 {
    typed_array::indexed_get(&array, key).expect("TypedArray and numeric index guards").to_bits()
}

extern "C" fn data_view_f16_get(bits: i64) -> f64 {
    objects::buffer::half_to_f64(bits as u16)
}

extern "C" fn data_view_f16_set(value: f64) -> i64 {
    i64::from(js_runtime::buffers::float16_bits(value))
}

/// # Safety
/// `th` is the live trace thread with roots published for allocation.
unsafe extern "C" fn data_view_bigint_get(th: *mut Thread, bits: i64, signed: i64) -> u64 {
    let kind = if signed != 0 { ElemKind::BigI64 } else { ElemKind::BigU64 };
    // SAFETY: caller contract.
    to_abi(js_runtime::buffers::decode_element(unsafe { runtime(th) }, kind, bits as u64))
}

extern "C" fn data_view_bigint_set(value: Value) -> i64 {
    objects::int::js_low_word(value).expect("exact BigInt guard") as i64
}

extern "C" fn typed_set(array: Value, key: Value, value: Value) {
    let stored = typed_array::indexed_set(&array, key, value);
    debug_assert!(stored, "writable view, Number key and callback-free value guards");
}

unsafe extern "C" fn for_in(th: *mut Thread, source: Value) -> u64 {
    // SAFETY: the trace publishes its live values before this allocating helper.
    let rt = unsafe { runtime(th) };
    lookup_to_abi(js_runtime::for_in_iterator(rt, source).transpose())
}

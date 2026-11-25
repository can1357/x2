//! Non-reentrant JavaScript member and operator helpers.

use abi::{Thread, Value};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, lookup_to_abi, to_abi, unit_to_abi};
use vm::js_runtime::{self, typed_array};

use super::{ALLOC_RAISE, ArgKind, Effects, IrType, TH, VL, runtime};

super::js_helpers!(members;
    /// Canonical numeric or decimal-string array index; `-1` for a named property.
    JS_INDEX => ("js_index", index, &[VL], IrType::I64, Effects::PURE),
    /// UTF-16 length of an exact string, including astral code points.
    JS_UTF16_LEN => ("js_utf16_len", utf16_len, &[VL], IrType::I64, Effects::PURE),
    /// UTF-16 code unit at a signed integer index of an exact string, or -1 out of bounds.
    JS_UTF16_UNIT => ("js_utf16_unit", utf16_unit, &[VL, ArgKind::I64], IrType::I64, Effects::PURE),
    /// UTF-16 indexed character of an exact string; `undefined` out of bounds.
    JS_UTF16_ITEM => ("js_utf16_item", utf16_item, &[TH, VL, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// Own element of an exact array, or `MISSING` for a hole or out-of-range index.
    JS_LIST_OWN => ("js_list_own", list_own, &[VL, ArgKind::I64], IrType::VAL, Effects::LOAD),
    /// Indexed assignment to an exact array, creating holes and publishing presence.
    JS_LIST_SET => ("js_list_set", list_set, &[TH, VL, ArgKind::I64, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_LIST)),
    /// Reads own data on a dict with uncacheable descriptor metadata; declines an accessor.
    JS_OWN_DATA => ("js_own_data", own_data, &[TH, VL, VL], IrType::VAL, Effects::LOAD),
    /// Live named-property PIC action. Untrained sites and accessor calls decline.
    JS_PROPERTY_IC => ("js_property_ic", property_ic, &[TH, ArgKind::Ptr, VL], IrType::VAL, Effects::LOAD),
    /// Own data stored under a JS symbol in a certified ordinary data table.
    JS_SYMBOL_SLOT => ("js_symbol_slot", symbol_slot, &[TH, VL, VL, ArgKind::I64], IrType::VAL, Effects::LOAD),
    /// Reads a native receiver's own data entry at its trained index and proof
    /// (`vm::jit_api::js_cache::native_data_bits`), or `MISSING`.
    JS_NATIVE_DATA => ("js_native_data", native_data, &[TH, VL, ArgKind::I64, VL], IrType::VAL, Effects::LOAD),
    /// Callback-free `instanceof` on an exact function, or `MISSING` before any lookup effects.
    JS_FUNCTION_INSTANCEOF => ("js_function_instanceof", function_instanceof, &[TH, VL, VL], IrType::VAL, Effects::LOAD),
    /// Current length of a TypedArray; its buffer may detach or resize.
    JS_TYPED_LEN => ("js_typed_len", typed_len, &[VL], IrType::I64, Effects::LOAD),
    /// Numeric indexed read of a TypedArray of any class; `undefined` for invalid or
    /// out-of-range indices.
    JS_TYPED_GET => ("js_typed_get", typed_get, &[VL, VL], IrType::VAL, Effects::LOAD),
    /// Numeric indexed write of a writable TypedArray of any class with a non-coercive
    /// primitive operand.
    JS_TYPED_SET => ("js_typed_set", typed_set, &[VL, VL, VL], IrType::NIL, Effects::STORE),
    /// Fills an integer-bounded range of a live, writable Number typed array.
    JS_TYPED_FILL => ("js_typed_fill", typed_fill, &[VL, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::VAL, Effects::STORE),
    /// The `for … in` key iterator of a source whose enumeration starts without user code
    /// (`js_runtime::for_in_iterator`), or `MISSING` before any effect.
    JS_FOR_IN => ("js_for_in", for_in, &[TH, VL], IrType::VAL, ALLOC_RAISE.with(Effects::LOAD)),
    /// Finds a primitive switch key in its immutable case table, or -1.
    JS_SWITCH => ("js_switch", switch_key, &[VL, VL], IrType::VAL, Effects::PURE),
    /// Checked private field/method read or brand test; MISSING for an accessor/error.
    JS_PRIVATE_READ => ("js_private_read", private_read, &[ArgKind::I64, VL, VL], IrType::VAL, Effects::LOAD),
    /// One current enumerable key on a callback-free ordinary dictionary layer.
    JS_FOR_IN_KEY => ("js_for_in_key", for_in_key, &[TH, VL], IrType::VAL, Effects::STORE.with(Effects::STORE_ITER)),
    /// Completes a final-layer exhausted for-in step, else declines without advancing.
    JS_FOR_IN_END => ("js_for_in_end", for_in_end, &[TH, VL], IrType::I64, Effects::STORE),
);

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

extern "C" fn typed_fill(this: Value, value: i64, start: i64, end: i64) -> u64 {
    js_runtime::buffers::fill_int_range(this, value, start, end).to_bits()
}

extern "C" fn switch_key(value: Value, table: Value) -> u64 {
    let keys = Gc::<objects::tuple::Tuple>::exact(table).expect("guarded switch table");
    js_runtime::switch_lookup(value, keys).to_bits()
}

extern "C" fn private_read(op: i64, object: Value, brand: Value) -> u64 {
    js_runtime::private_read(op, object, brand).unwrap_or(Value::MISSING).to_bits()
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
    to_abi(string::utf16_char_at(rt, text, index as usize).map(|v| v.unwrap_or(Value::UNDEFINED)))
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

unsafe extern "C" fn own_data(th: *mut Thread, object: Value, key: Value) -> u64 {
    // SAFETY: the running thread and boxed arguments are live throughout this leaf call.
    js_runtime::own_data(unsafe { runtime(th) }, object, key).unwrap_or(Value::MISSING).to_bits()
}

unsafe extern "C" fn property_ic(th: *mut Thread, site: *const vm::code::AttrCache, object: Value) -> u64 {
    // SAFETY: the trace roots the code owning this site; the probe runs no guest code.
    let (rt, site) = unsafe { (runtime(th), &*site) };
    vm::jit_api::js_cache::get_prop_hit(rt, site, object).unwrap_or(Value::MISSING).to_bits()
}

unsafe extern "C" fn symbol_slot(th: *mut Thread, object: Value, key: Value, index: usize) -> u64 {
    let Some(map) = Gc::<objects::dict::Dict>::exact(object) else { return Value::MISSING.to_bits() };
    // A projected layout contains only data symbols after the string prefix;
    // the ordinary-table certificate likewise excludes accessors and foreign keys.
    // SAFETY: the trace owns the live thread throughout this callback-free probe.
    if !js_runtime::symbol_data_table(unsafe { runtime(th) }, map) {
        return Value::MISSING.to_bits();
    }
    let mut pos = index;
    objects::dict::next_item(map, &mut pos).filter(|(k, v)| *k == key && pos == index + 1
        && !objects::runtime::is_lazy_import(*v))
        .map_or(Value::MISSING, |(_, v)| v).to_bits()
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

extern "C" fn typed_len(array: Value) -> i64 {
    typed_array::storage_view(&array).expect("TypedArray class guard").len() as i64
}

extern "C" fn typed_get(array: Value, key: Value) -> u64 {
    let array = typed_array::storage_view(&array).expect("TypedArray class guard");
    typed_array::numeric_index(key)
        .flatten()
        .map_or(Value::UNDEFINED, |index| array.load(index))
        .to_bits()
}

extern "C" fn typed_set(array: Value, key: Value, value: Value) {
    let array = typed_array::storage_view(&array).expect("TypedArray class guard");
    if let Some(index) = typed_array::numeric_index(key).flatten() {
        let number = typed_array::number_no_callback(value).expect("primitive value guard");
        let stored = array.store_number(index, number);
        debug_assert!(stored, "writable TypedArray guard");
    }
}

unsafe extern "C" fn for_in(th: *mut Thread, source: Value) -> u64 {
    // SAFETY: the trace publishes its live values before this allocating helper.
    let rt = unsafe { runtime(th) };
    lookup_to_abi(js_runtime::for_in_iterator(rt, source).transpose())
}

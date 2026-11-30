//! Direct trace entries for exact native builtins.

use abi::{Thread, Value};
use objects::to_abi;
use objects::tuple::{self, Tuple};
use objects::Gc;
use vm::js_runtime::{JsLeaf, js_to_number};

use super::{ALLOC_RAISE, ANYTHING, ArgKind, Effects, IrType, TH, VL, runtime, tool_active};

unsafe extern "C" fn native_four(th: *mut Thread, body: *const objects::typeobj::TraceFn,
    a: Value, b: Value, c: Value, d: Value) -> u64 {
    // SAFETY: the recorder guards the exact callee, whose definition is static.
    let (rt, body) = unsafe { (runtime(th), *body) };
    if tool_active(rt) { return Value::MISSING.to_bits(); }
    body(rt, Value::NONE, &[a, b, c, d], Value::NONE).map_or(Value::MISSING.to_bits(), to_abi)
}

super::js_helpers!(natives;
    /// A guarded standalone definition's checked body, four positional values and no receiver;
    /// like `trace_native`, the body runs no guest code.
    JS_NATIVE_FOUR => ("js_native_four", native_four, &[TH, ArgKind::Ptr, VL, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE)),
    /// Callback-free deep equality on live data; UNBOUND replays an observable comparison.
    JS_DEEP_EQUALS => ("js_deep_equals", deep_equals, &[TH, VL, VL, VL], IrType::VAL, Effects::LOAD),
    /// Whether a callback method's window body may run over this array now (`species`: with
    /// an unobservable default species); `can_trace_window`.
    JS_CAN_WINDOW => ("js_can_window", can_window, &[TH, VL, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// Fixed-arity math, string, and read-only array/object operations.
    JS_LEAF => ("js_leaf", fixed, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL, ALLOC_RAISE),
    /// A non-global literal match on an exact string; only the result is allocated.
    JS_LITERAL_MATCH => ("js_literal_match", literal_match, &[TH, VL, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// Fresh global class-run regexp, empty replacement, short Latin-1 subject.
    JS_LITERAL_DELETE => ("js_literal_delete", literal_delete, &[TH, VL, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// Fresh global regexp, constant Latin-1 replacement without `$`; `UNBOUND` declines a
    /// subject that is not Latin-1.
    JS_LITERAL_REPLACE => ("js_literal_replace", literal_replace, &[TH, VL, ArgKind::Ptr, ArgKind::Ptr], IrType::VAL,
        ALLOC_RAISE),
    /// Intrinsic RegExp replacement may write `lastIndex`; a declined call changes nothing.
    JS_REGEXP_REPLACE => ("js_regexp_replace", regexp_replace, &[TH, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE)),
    /// Pure membership scans after guarding an intrinsic `RegExp.test` and its payload.
    JS_REGEXP_RANGE_SEARCH => ("js_regexp_range_search", regexp_range_search,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::BOOL, Effects::PURE),
    JS_REGEXP_RANGE_WHOLE => ("js_regexp_range_whole", regexp_range_whole,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::BOOL, Effects::PURE),
    /// Exact string has no candidate start for this immutable, already compiled program.
    JS_REGEXP_SPLIT_MISS => ("js_regexp_split_miss", regexp_split_miss, &[VL, ArgKind::Ptr], IrType::I64, Effects::PURE),
    /// Floor, ceiling, rounding, truncation and fround on checked number arguments.
    JS_NUMERIC_LEAF => ("js_numeric_leaf", numeric, &[ArgKind::I64, ArgKind::F64], IrType::VAL, Effects::PURE),
    /// A double Math.min/Math.max reduction step, preserving NaN and signed zero.
    JS_EXTREME_STEP => ("js_extreme_step", extreme_step, &[ArgKind::I64, ArgKind::F64, ArgKind::F64],
        IrType::FLT, Effects::PURE),
    /// Read-only dense array search; a hole, descriptor or observable fromIndex declines.
    JS_ARRAY_SEARCH => ("js_array_search", array_search, &[ArgKind::I64, VL, VL, VL], IrType::VAL, Effects::LOAD),
    /// `includes` of a number (an int or float `val`) over the items of a guarded dense array:
    /// `SameValueZero`.
    JS_DENSE_INCLUDES => ("js_dense_includes", dense_includes, &[ArgKind::Ptr, ArgKind::I64, VL],
        IrType::BOOL, Effects::LOAD),
    /// `indexOf` (`last` 0) or `lastIndexOf` (1) of a number over the items of a guarded dense
    /// array: strict equality, the index or -1.
    JS_DENSE_INDEX => ("js_dense_index", dense_index, &[ArgKind::Ptr, ArgKind::I64, VL, ArgKind::I64],
        IrType::I64, Effects::LOAD),
    /// Dense shift and in-capacity unshift. A decline never moved an element.
    JS_ARRAY_SHIFT => ("js_array_shift", array_shift, &[TH, VL], IrType::VAL, Effects::STORE.with(Effects::STORE_LIST)),
    JS_ARRAY_UNSHIFT => ("js_array_unshift", array_unshift, &[TH, ArgKind::I64, VL, VL, VL, VL],
        IrType::VAL, Effects::STORE.with(Effects::STORE_LIST)),
    /// Exact array pop, including an empty array's `undefined` result.
    JS_ARRAY_POP => ("js_array_pop", pop, &[TH, VL], IrType::VAL, Effects::STORE.with(Effects::STORE_LIST)),
    /// Exact string startsWith/endsWith with a primitive integer UTF-16 position.
    JS_STR_AFFIX_AT => ("js_str_affix_at", str_affix_at, &[ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64, ArgKind::I64],
        IrType::VAL, Effects::PURE),
    /// Map.get/has and Set.has on a receiver table the trace guarded,
    /// probing the private SameValueZero table without callbacks.
    JS_TABLE_READ => ("js_table_read", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL, Effects::LOAD),
    /// Decode a rooted one-byte str into an exact Latin-1 str. Invalid input returns
    /// UNBOUND before allocation; allocation failure raises with the trace published.
    JS_ATOB => ("js_atob", atob, &[TH, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// Standard padded base64, borrowing the rooted one-byte str until the result is
    /// filled. The width guard excludes conversion and InvalidCharacterError.
    JS_BTOA => ("js_btoa", btoa, &[TH, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// Map.set and Set.add on a guarded receiver table.
    JS_TABLE_STORE => ("js_table_store", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_DICT)),
    /// Map.delete and Set.delete on a guarded receiver table.
    JS_TABLE_DELETE => ("js_table_delete", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL,
        Effects::STORE.with(Effects::STORE_DICT)),
    /// Append to an EMPTY bucket located by TPROBE, preserving growth and iteration order.
    JS_TABLE_APPEND => ("js_table_append", table_append, &[TH, VL, VL, VL, ArgKind::I64, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_DICT)),
    /// Delete a live TPROBE bucket, including iterator maintenance and compaction.
    JS_TABLE_REMOVE => ("js_table_remove", table_remove, &[TH, VL, ArgKind::I64], IrType::NIL,
        Effects::STORE.with(Effects::STORE_DICT)),
    /// Map/Set keys, values and entries: a fresh iterator over a guarded receiver table.
    JS_TABLE_ITER => ("js_table_iter", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL, ALLOC_RAISE),
    /// First key/value of a guarded table, or `undefined` on an empty table.
    JS_TABLE_FIRST => ("js_table_first", table_first, &[VL, ArgKind::I64], IrType::VAL, Effects::LOAD),
    /// `next()` of a Map/Set iterator whose exact class the trace guarded.
    JS_TABLE_ITER_NEXT => ("js_table_iter_next", table_iter_next, &[TH, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_DICT)),
    /// A `for … of` step of a Map/Set iterator whose exact class the trace guarded: the
    /// address of the entry it passes, or 0 (nothing changed) for a step the interpreter takes.
    JS_TABLE_ITER_ENTRY => ("js_table_iter_entry", table_iter_entry, &[VL, ArgKind::I64], IrType::PTR,
        Effects::STORE.with(Effects::STORE_ITER)),
    /// `startsWith`/`endsWith` (I64 nonzero) of a str needle without a position, on strs
    /// the trace typed: a boolean.
    JS_STR_AFFIX => ("js_str_affix", str_affix, &[ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64], IrType::VAL,
        Effects::PURE),
    /// Array.push of zero to three explicit arguments.
    JS_ARRAY_PUSH => ("js_array_push", push, &[TH, ArgKind::I64, VL, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_LIST)),
    /// Math.min/max of up to three arguments having no user coercion.
    JS_EXTREME => ("js_extreme", extreme, &[TH, ArgKind::I64, ArgKind::I64, VL, VL, VL], IrType::VAL, ALLOC_RAISE),
    /// An array push of more arguments than fit the helper ABI.
    JS_ARRAY_PUSH_PACKED => ("js_array_push_packed", packed, &[TH, ArgKind::I64, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_LIST)),
    /// ToNumber of a checked primitive, or an exception (an overflowing Python bigint).
    JS_PRIMITIVE_NUMBER => ("js_primitive_number", primitive_number, &[TH, VL], IrType::VAL, ALLOC_RAISE),
    /// Append a signed UTF-16 slice without materializing it. A tool or allocation failure
    /// returns MISSING: no observable call or store has run, and the two bytecodes retry.
    JS_APPEND_SLICE => ("js_append_slice", append_slice,
        &[TH, ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::VAL, Effects::ALLOC),
    /// Copy a normalized code-point range (also a UTF-16 range for a BMP source).
    JS_SUBSTR => ("js_substr", substring, &[TH, VL, ArgKind::I64, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// Find one Latin-1 unit within a guarded inline string's interval, or -1 on a miss.
    LATIN1_FIND_BYTE => ("latin1_find_byte", latin1_find_byte,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::PURE),
    /// Literal JS split count on a narrow subject, or -1 to replay the ordinary call.
    JS_SPLIT_LENGTH => ("js_split_length", split_length, &[VL, VL], IrType::I64, Effects::PURE),
    /// UTF-16 length of a template plan, refusing allocation observers.
    JS_PLAN_LENGTH => ("js_plan_length", plan_length, &[TH, VL, VL, VL, VL, VL], IrType::I64, Effects::LOAD),
    /// Materialize a repeated string with the runtime's UTF-16 length check.
    JS_REPEAT => ("js_repeat", repeat, &[TH, ArgKind::Ptr, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// A native taking `this` first (an open class's method or initializer, ADR 0200) called
    /// with a receiver and up to three arguments; `MISSING` before any effect while a tool
    /// must see the call. May run any code.
    JS_RECEIVER_CALL => ("js_receiver_call", receiver_call, &[TH, VL, VL, ArgKind::I64, VL, VL, VL],
        IrType::VAL, ANYTHING),
    /// Exact JS string indexOf. No coercion, allocation, or externally visible writes;
    /// UTF-16 offsets may fall between the halves of a surrogate pair.
    JS_STR_INDEX_OF => ("js_str_index_of", str_index_of, &[ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64],
        IrType::I64, Effects::PURE),
    /// Pure UTF-16 membership, with no need to compute the offset of a match.
    JS_STR_INCLUDES => ("js_str_includes", str_includes, &[ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64],
        IrType::VAL, Effects::PURE),
    /// UTF-16 slice of a rooted primitive with signed relative bounds (without coercion).
    JS_STR_SLICE => ("js_str_slice", str_slice, &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE),
    /// Built from exactly two, three or four trace-guarded strings. No coercion or decline.
    JS_CONCAT2 => ("js_concat2", concat2, &[TH, ArgKind::Ptr, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    JS_CONCAT3 => ("js_concat3", concat3, &[TH, ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    JS_CONCAT4 => ("js_concat4", concat4, &[TH, ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// A trace-guarded string and an immediate int's digits (`"id" + i`; `i + "px"` when the
    /// flag is nonzero), joined in one allocation.
    JS_CONCAT_INT => ("js_concat_int", concat_int, &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// As [`JS_CONCAT_INT`] for a double: its shortest round-trip spelling.
    JS_CONCAT_FLOAT => ("js_concat_float", concat_float, &[TH, ArgKind::Ptr, ArgKind::F64, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// First i32 match in a Python-style slice of a checked array buffer, or -1. An element
    /// store invalidates the result, but the scan cannot change or borrow the backing layout.
    BUFFER_INDEX_I32 => ("buffer_index_i32", buffer_index_i32,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::LOAD),
);

/// # Safety
/// `base` describes `len` readable native i32 words through the call; no guest code runs.
pub(crate) unsafe extern "C" fn buffer_index_i32(base: *const [u8; 4], len: i64, needle: i64, start: i64, stop: i64) -> i64 {
    let Ok(needle) = i32::try_from(needle) else { return -1 };
    let bound = |i: i64| if i < 0 { (len + i).max(0) } else { i.min(len) };
    let (start, stop) = (bound(start), bound(stop));
    if start >= stop { return -1 }
    // SAFETY: 0 <= start < stop <= len; [u8; 4] imposes no alignment on the buffer.
    let words = unsafe { core::slice::from_raw_parts(base.add(start as usize), (stop - start) as usize) };
    objects::buffer::position_i32(words, needle).map_or(-1, |i| start + i as i64)
}

/// # Safety
/// The trace published `th`; the typed arguments are live strings.
unsafe extern "C" fn concat2(th: *mut Thread, a: Gc<objects::string::Str>, b: Gc<objects::string::Str>) -> u64 {
    // SAFETY: caller contract.
    to_abi(objects::string::concat_utf16(unsafe { runtime(th) }, a, b))
}

/// # Safety
/// As for [`concat2`]; `value` is an immediate int's payload.
unsafe extern "C" fn concat_int(th: *mut Thread, text: Gc<objects::string::Str>, value: i64, digits_first: i64) -> u64 {
    // SAFETY: caller contract.
    to_abi(objects::string::concat_i64(unsafe { runtime(th) }, text, value, digits_first != 0))
}

/// # Safety
/// As for [`concat2`].
unsafe extern "C" fn concat_float(th: *mut Thread, text: Gc<objects::string::Str>, value: f64, number_first: i64) -> u64 {
    // SAFETY: caller contract.
    to_abi(vm::js_runtime::js_concat_number(unsafe { runtime(th) }, text, value, number_first != 0))
}

/// # Safety
/// As for [`concat2`].
unsafe extern "C" fn concat3(th: *mut Thread, a: Gc<objects::string::Str>, b: Gc<objects::string::Str>, c: Gc<objects::string::Str>) -> u64 {
    // SAFETY: caller contract.
    to_abi(objects::format::js_template(unsafe { runtime(th) }, [a, b, c]))
}

/// # Safety
/// As for [`concat2`].
unsafe extern "C" fn concat4(th: *mut Thread, a: Gc<objects::string::Str>, b: Gc<objects::string::Str>, c: Gc<objects::string::Str>, d: Gc<objects::string::Str>) -> u64 {
    // SAFETY: caller contract.
    to_abi(objects::format::js_template(unsafe { runtime(th) }, [a, b, c, d]))
}

/// [`JS_RECEIVER_CALL`].
///
/// # Safety
/// The calling trace has published its state; the values are live.
unsafe extern "C" fn receiver_call(
    th: *mut Thread,
    callee: Value,
    this: Value,
    count: i64,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: the running trace owns the thread.
    let rt = unsafe { runtime(th) };
    if tool_active(rt) {
        return Value::MISSING.to_bits();
    }
    // The ABI already passes the complete call window. Include `this` here
    // instead of copying the arguments again to prepend it in call_with_self.
    let args = [this, a0, a1, a2];
    let count = usize::try_from(count).unwrap_or(0).min(args.len() - 1);
    to_abi(objects::call::call(rt, callee, &args[..=count], Value::NONE))
}

/// # Safety
/// The trace published `th`, typed both strings, and guarded against allocation observers.
unsafe extern "C" fn append_slice(
    th: *mut Thread, left: Gc<objects::string::Str>, text: Gc<objects::string::Str>, start: i64, end: i64,
) -> u64 {
    // SAFETY: caller contract; both inputs stay native roots across allocation.
    let rt = unsafe { runtime(th) };
    if tool_active(rt) { return Value::MISSING.to_bits(); }
    match objects::string::append_utf16_substring(rt, left, text, start, end) {
        Ok(joined) => joined.to_bits(),
        Err(_) => {
            rt.clear_exception();
            Value::MISSING.to_bits()
        }
    }
}

unsafe extern "C" fn deep_equals(th: *mut Thread, a: Value, b: Value, strict: Value) -> u64 {
    // SAFETY: the running trace owns the thread and holds the operands live.
    vm::js_runtime::try_deep_equals(unsafe { runtime(th) }, a, b, strict)
        .map_or(Value::UNBOUND, Value::from_bool).to_bits()
}

unsafe extern "C" fn can_window(th: *mut Thread, receiver: Value, species: i64) -> i64 {
    // SAFETY: the running trace owns the thread.
    i64::from(vm::js_runtime::can_trace_window(unsafe { runtime(th) }, receiver, species != 0))
}

unsafe extern "C" fn regexp_replace(th: *mut Thread, subject: Value, pattern: Value, replacement: Value) -> u64 {
    // SAFETY: the trace owns the running thread and roots all operands.
    to_abi(JsLeaf::StringReplace.run(unsafe { runtime(th) }, subject, pattern, replacement))
}

unsafe extern "C" fn literal_match(th: *mut Thread, program: Value, subject: Gc<objects::string::Str>) -> u64 {
    // SAFETY: the trace owns `th`, roots the private program and holds the string live.
    to_abi(unsafe { vm::js_runtime::regexp_fresh_match(runtime(th), program, subject) })
}

unsafe extern "C" fn literal_delete(th: *mut Thread, program: Value, subject: Gc<objects::string::Str>) -> u64 {
    // SAFETY: the trace owns `th`, roots the private program and holds the string live.
    to_abi(unsafe { vm::js_runtime::regexp_fresh_delete(runtime(th), program, subject) })
}

unsafe extern "C" fn literal_replace(
    th: *mut Thread,
    program: Value,
    subject: Gc<objects::string::Str>,
    literal: Gc<objects::string::Str>,
) -> u64 {
    // SAFETY: the trace owns `th`, roots the private program and the constant literal, and
    // holds the string live.
    to_abi(unsafe { vm::js_runtime::regexp_fresh_replace(runtime(th), program, subject, literal) })
}

extern "C" fn regexp_range_search(text: Gc<objects::string::Str>, lo: u32, hi: u32) -> u64 {
    u64::from(vm::js_runtime::RangePredicate { lo, hi, repeat: None }.test(text))
}

extern "C" fn regexp_range_whole(text: Gc<objects::string::Str>, lo: u32, hi: u32, min: u32, max: u32) -> u64 {
    u64::from(vm::js_runtime::RangePredicate { lo, hi, repeat: Some((min, max)) }.test(text))
}

extern "C" fn regexp_split_miss(program: Value, subject: Gc<objects::string::Str>) -> i64 {
    i64::from(vm::js_runtime::regexp_split_miss(program, subject))
}

/// The trace holds the native arguments live and publishes its state for allocating entries.
unsafe extern "C" fn fixed(
    th: *mut Thread,
    leaf: JsLeaf,
    receiver: Value,
    a0: Value,
    a1: Value,
) -> u64 {
    // SAFETY: the running trace owns `th`; it emitted a valid `JsLeaf`.
    let rt = unsafe { runtime(th) };
    to_abi(leaf.run(rt, receiver, a0, a1))
}

/// # Safety
/// The calling trace has published its state and guarded a one-byte exact string.
unsafe extern "C" fn atob(th: *mut Thread, text: Gc<objects::string::Str>) -> u64 {
    // SAFETY: the running trace owns the thread; try_atob_string roots its input.
    let result = vm::js_runtime::try_atob_string(unsafe { runtime(th) }, text);
    to_abi(result.map(|decoded| decoded.unwrap_or(Value::UNBOUND)))
}

/// # Safety
/// As [`atob`].
unsafe extern "C" fn btoa(th: *mut Thread, text: Gc<objects::string::Str>) -> u64 {
    // SAFETY: the running trace owns the thread; btoa_string roots its input.
    to_abi(vm::js_runtime::btoa_string(unsafe { runtime(th) }, text))
}

/// # Safety
/// The trace guarded the table class and proved vacancy with the same normalized key/hash.
unsafe extern "C" fn table_append(th: *mut Thread, table: Value, key: Value, value: Value, hash: u64, bucket: i64) -> u64 {
    // SAFETY: caller contract; the running trace owns the thread.
    objects::unit_to_abi(unsafe { vm::js_runtime::trace_table_append(runtime(th), table, key, value, hash, bucket) })
}

/// # Safety
/// The trace proved a live bucket of this guarded table. Nothing mutated it since.
unsafe extern "C" fn table_remove(th: *mut Thread, table: Value, slot: usize) {
    // SAFETY: caller contract; the running trace owns the thread.
    unsafe { vm::js_runtime::trace_table_delete(runtime(th), table, slot) }
}

/// A collection leaf on its receiver's table.
///
/// # Safety
/// As [`fixed`]; the trace guarded the receiver's exact class and `storage`'s table class as
/// [`JsLeaf::table_classes`] gave them, `storage` being the receiver's table field.
unsafe extern "C" fn table_leaf(th: *mut Thread, leaf: JsLeaf, storage: Value, key: Value, value: Value) -> u64 {
    // SAFETY: the running trace owns `th`.
    let rt = unsafe { runtime(th) };
    // SAFETY: caller contract.
    to_abi(unsafe { leaf.run_on_table(rt, storage, key, value) })
}

/// [`JS_TABLE_FIRST`].
///
/// # Safety
/// The trace guarded the table's private class and the elided iterator operations.
unsafe extern "C" fn table_first(storage: Value, values: i64) -> u64 {
    // SAFETY: caller contract.
    unsafe { JsLeaf::first_table_item(storage, values != 0) }.to_bits()
}

/// [`JS_TABLE_ITER_ENTRY`].
///
/// # Safety
/// The trace guarded the iterator's exact class ([`JsLeaf::iterator_plan`]).
unsafe extern "C" fn table_iter_entry(iterator: Value, pick: i64) -> usize {
    // SAFETY: caller contract.
    unsafe { JsLeaf::iterator_entry(iterator, pick) }
}

extern "C" fn str_index_of(text: Gc<objects::string::Str>, pattern: Gc<objects::string::Str>, pos: i64) -> i64 {
    objects::string::utf16_find::<false>(text, pattern, pos.max(0) as usize)
        .map_or(-1, |i| i as i64)
}

extern "C" fn str_includes(text: Gc<objects::string::Str>, pattern: Gc<objects::string::Str>, pos: i64) -> u64 {
    Value::from_bool(objects::string::utf16_contains(text, pattern, pos.max(0) as usize)).to_bits()
}

unsafe extern "C" fn str_slice(th: *mut Thread, text: Gc<objects::string::Str>, start: i64, end: i64) -> u64 {
    // SAFETY: the allocating call publishes its state; the trace guards the string and bounds.
    to_abi(objects::string::utf16_slice(unsafe { runtime(th) }, text, start, end))
}

/// [`JS_STR_AFFIX_AT`]. The kernel clamps the positive position at the end.
extern "C" fn str_affix_at(text: Gc<objects::string::Str>, needle: Gc<objects::string::Str>, pos: i64, suffix: i64) -> u64 {
    let pos = usize::try_from(pos.max(0)).unwrap_or(usize::MAX);
    Value::from_bool(objects::string::utf16_affix(text, needle, pos, suffix != 0)).to_bits()
}

/// [`JS_STR_AFFIX`]. Strs are immutable: no runtime access.
extern "C" fn str_affix(text: Gc<objects::string::Str>, needle: Gc<objects::string::Str>, suffix: i64) -> u64 {
    Value::from_bool(vm::js_runtime::js_has_affix(text, needle, suffix != 0)).to_bits()
}

/// `next()` of a Map/Set iterator.
///
/// # Safety
/// As [`fixed`]; the trace guarded the iterator's exact class ([`JsLeaf::iterator_class`]).
unsafe extern "C" fn table_iter_next(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: the running trace owns `th`.
    let rt = unsafe { runtime(th) };
    to_abi(JsLeaf::step_iterator(rt, iterator))
}

/// # Safety
/// The recorder keeps `text` live and guards an inline Latin-1 layout, `start >= 0`,
/// and `0 <= end <= text.len()`. Python allows `start` beyond the end of the string.
unsafe extern "C" fn latin1_find_byte(text: Gc<objects::string::Str>, unit: i64, start: i64, end: i64) -> i64 {
    if start >= end {
        return -1;
    }
    // SAFETY: the nonempty interval is within the string's immutable inline payload.
    unsafe {
        let data = text.as_ptr().cast::<u8>().add(objects::string::Str::DATA_OFFSET);
        let hit = libc::memchr(data.add(start as usize).cast(), unit as libc::c_int, (end - start) as usize);
        if hit.is_null() { -1 } else { hit.cast::<u8>().offset_from(data) as i64 }
    }
}

extern "C" fn numeric(leaf: JsLeaf, a0: f64) -> u64 {
    leaf.run_numeric(a0).to_bits()
}

extern "C" fn extreme_step(leaf: JsLeaf, best: f64, value: f64) -> f64 {
    leaf.extreme_step(best, value)
}

extern "C" fn array_search(leaf: JsLeaf, receiver: Value, needle: Value, from: Value) -> u64 {
    leaf.dense_search(receiver, needle, from).to_bits()
}

/// The immediate int word equal to the float `needle`, else its own bits, which no int word
/// equals (`-0` gives the word of `0`).
fn int_word(needle: f64) -> u64 {
    #[expect(clippy::cast_possible_truncation, reason = "checked to round-trip below")]
    let whole = needle as i64;
    #[expect(clippy::cast_precision_loss, reason = "an immediate int converts exactly")]
    let exact = whole as f64 == needle;
    exact.then(|| Value::int(whole)).flatten().map_or_else(|| needle.to_bits(), Value::to_bits)
}

/// The first (or, with `last`, the final) index of the number `needle` (an immediate int or
/// a float) among `items`, `NaN` matching `NaN` when `nan` is set. A word equal to the
/// needle's int word (its own for an int, the equal int's for an integral float) matches;
/// a float word (below the tagged range) also compares as a number (an integral float
/// item equals an int needle, `-0` equals `0`). The forward scan tests four words per step.
#[inline(always)]
fn number_index(items: &[Value], needle: Value, nan: bool, last: bool) -> Option<usize> {
    #[expect(clippy::cast_precision_loss, reason = "an immediate int converts exactly")]
    let (word, x) = if needle.is_int() {
        (needle.to_bits(), needle.as_int() as f64)
    } else {
        let x = needle.as_f64();
        (if x.is_nan() { x.to_bits() } else { int_word(x) }, x)
    };
    if x.is_nan() && !nan {
        return None;
    }
    let equal = |item: &Value| {
        let bits = item.to_bits();
        bits == word
            || (bits < Value::TAGGED_MIN && {
                let f = f64::from_bits(bits);
                f == x || (nan && f.is_nan() && x.is_nan())
            })
    };
    if last {
        return items.iter().rposition(equal);
    }
    let (blocks, rest) = items.as_chunks::<4>();
    for (number, block) in blocks.iter().enumerate() {
        if let Some(index) = block.iter().position(equal) {
            return Some(4 * number + index);
        }
    }
    rest.iter().position(equal).map(|index| items.len() - rest.len() + index)
}

/// The items of a guarded dense array.
///
/// # Safety
/// `items` points at `len` initialized item words of a live list the trace guarded dense.
unsafe fn dense_items<'a>(items: *const Value, len: i64) -> &'a [Value] {
    let len = usize::try_from(len).unwrap_or(0);
    if len == 0 {
        return &[];
    }
    // SAFETY: caller contract.
    unsafe { core::slice::from_raw_parts(items, len) }
}

/// [`JS_DENSE_INCLUDES`].
///
/// # Safety
/// As [`dense_items`].
unsafe extern "C" fn dense_includes(items: *const Value, len: i64, needle: Value) -> u64 {
    // SAFETY: caller contract.
    let items = unsafe { dense_items(items, len) };
    u64::from(number_index(items, needle, true, false).is_some())
}

/// [`JS_DENSE_INDEX`]. `NaN` is never found.
///
/// # Safety
/// As [`dense_items`].
unsafe extern "C" fn dense_index(items: *const Value, len: i64, needle: Value, last: i64) -> i64 {
    // SAFETY: caller contract.
    let items = unsafe { dense_items(items, len) };
    number_index(items, needle, false, last != 0).map_or(-1, |index| index as i64)
}

unsafe extern "C" fn array_shift(th: *mut Thread, receiver: Value) -> u64 {
    // SAFETY: the trace owns the running thread.
    JsLeaf::ArrayShift.dense_front(unsafe { runtime(th) }, receiver, &[]).to_bits()
}

unsafe extern "C" fn array_unshift(th: *mut Thread, count: usize, receiver: Value, a: Value, b: Value, c: Value) -> u64 {
    // SAFETY: the trace owns the running thread; count is its immediate (0..=3).
    JsLeaf::ArrayUnshift.dense_front(unsafe { runtime(th) }, receiver, &[a, b, c][..count]).to_bits()
}

unsafe extern "C" fn pop(th: *mut Thread, receiver: Value) -> u64 {
    // SAFETY: same contract as `fixed`.
    unsafe { fixed(th, JsLeaf::ArrayPop, receiver, Value::UNDEFINED, Value::UNDEFINED) }
}

unsafe extern "C" fn push(
    th: *mut Thread,
    count: i64,
    receiver: Value,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: same contract as `fixed`.
    let rt = unsafe { runtime(th) };
    let args = [a0, a1, a2];
    to_abi(JsLeaf::ArrayPush.run_variadic(rt, receiver, &args[..count as usize]))
}

unsafe extern "C" fn extreme(
    th: *mut Thread,
    leaf: JsLeaf,
    count: i64,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: same contract as `fixed`.
    let rt = unsafe { runtime(th) };
    let args = [a0, a1, a2];
    to_abi(leaf.run_variadic(rt, Value::NONE, &args[..count as usize]))
}

unsafe extern "C" fn primitive_number(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: same contract as `fixed`. The trace has guarded a JS primitive.
    let rt = unsafe { runtime(th) };
    to_abi(js_to_number(rt, value).map(Value::from_f64))
}

unsafe extern "C" fn packed(th: *mut Thread, leaf: JsLeaf, receiver: Value, args: Value) -> u64 {
    // SAFETY: same contract as `fixed`. The trace passes a fresh rooted exact tuple.
    let rt = unsafe { runtime(th) };
    let args = Gc::<Tuple>::exact(args).expect("JS leaf argument pack");
    to_abi(leaf.run_variadic(rt, receiver, tuple::as_slice(&args)))
}

unsafe extern "C" fn repeat(th: *mut Thread, text: Gc<objects::string::Str>, count: usize) -> u64 {
    // SAFETY: the allocating call publishes its roots; the recorder guards the string and count.
    to_abi(vm::js_runtime::repeat_text(unsafe { runtime(th) }, text, count))
}

unsafe extern "C" fn substring(th: *mut Thread, source: Value, start: usize, end: usize) -> u64 {
    // SAFETY: the trace publishes its state and passes a live exact str and in-range bounds.
    let rt = unsafe { runtime(th) };
    let text = Gc::<objects::string::Str>::exact(source).expect("guarded substr source");
    to_abi(objects::string::substring(rt, text, start, end))
}

extern "C" fn split_length(receiver: Value, separator: Value) -> i64 {
    Gc::<objects::string::Str>::exact(receiver)
        .and_then(|text| split_count(text, separator))
        .map_or(-1, |count| count as i64)
}

/// The length of JavaScript's `text.split(separator)` (no limit) for an absent or literal
/// string separator and, when that is nonempty, a Latin-1 `text`; `None` for other operands.
pub(crate) fn split_count(text: Gc<objects::string::Str>, separator: Value) -> Option<usize> {
    use objects::string::{self, Str};
    if separator.is_undefined() { return Some(1); }
    let pattern = Gc::<Str>::exact(separator)?;
    if string::len(pattern) == 0 { return Some(string::utf16_len(text)); }
    (string::unit_width(text) == 1).then(|| string::literal_count(text, pattern) + 1)
}

unsafe extern "C" fn plan_length(th: *mut Thread, plan: Value, p0: Value, p1: Value, p2: Value, p3: Value) -> i64 {
    // SAFETY: the trace owns the running thread.
    let rt = unsafe { runtime(th) };
    if rt.heap().alloc_observed() || vm::tracemalloc::is_tracing() {
        return -1;
    }
    let Some(plan) = Gc::<Tuple>::exact(plan) else { return -1 };
    objects::format::plan_length(rt, tuple::as_slice(&plan), &[p0, p1, p2, p3])
        .map_or(-1, |len| len as i64)
}

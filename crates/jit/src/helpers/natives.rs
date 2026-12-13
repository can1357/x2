//! Direct trace entries for exact native builtins.

use abi::{Thread, Value};
use core::slice;
use objects::string::{self, Str};
use vm::js_runtime::buffers::{self, ByteDecode, ByteEncode};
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

/// [`JS_NATIVE_THREE`].
///
/// # Safety
/// As [`native_four`]; `receiver` is what the guarded callee gives its body.
unsafe extern "C" fn native_three(th: *mut Thread, body: *const objects::typeobj::TraceFn,
    receiver: Value, a: Value, b: Value, c: Value) -> u64 {
    // SAFETY: the recorder guards the exact callee, whose definition is static.
    let (rt, body) = unsafe { (runtime(th), *body) };
    if tool_active(rt) { return Value::MISSING.to_bits(); }
    body(rt, receiver, &[a, b, c], Value::NONE).map_or(Value::MISSING.to_bits(), to_abi)
}

/// [`JS_ARGUMENTS`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `values` is a live exact list.
unsafe extern "C" fn arguments_object(th: *mut Thread, values: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let list = objects::Gc::<objects::list::List>::exact(values).expect("an exact list of the explicit arguments");
    to_abi(abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, values);
        // SAFETY: the rooted list is not resized while its items are copied (the heap does
        // not move objects).
        vm::js_runtime::original_arguments(rt, unsafe { objects::list::items_slice(&list) })
    }))
}

super::js_helpers!(natives;
    /// The `arguments` object of an inlined JS call: a new arguments object holding the
    /// items of the list of its explicit arguments (`call::bind`'s).
    JS_ARGUMENTS => ("js_arguments", arguments_object, &[TH, VL], IrType::VAL, ALLOC_RAISE),
    /// A guarded standalone definition's checked body, four positional values and no receiver;
    /// like `trace_native`, the body runs no guest code.
    JS_NATIVE_FOUR => ("js_native_four", native_four, &[TH, ArgKind::Ptr, VL, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE)),
    /// A guarded definition's checked body with its receiver and three positional values
    /// ([`super::direct_body`]); like `trace_native`, the body runs no guest code.
    JS_NATIVE_THREE => ("js_native_three", native_three, &[TH, ArgKind::Ptr, VL, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE)),
    /// Callback-free deep equality on live data; UNBOUND replays an observable comparison.
    JS_DEEP_EQUALS => ("js_deep_equals", deep_equals, &[TH, VL, VL, VL], IrType::VAL, Effects::LOAD),
    /// Whether a callback method's window body may run over this array now (`species`: with
    /// an unobservable default species); `can_trace_window`.
    JS_CAN_WINDOW => ("js_can_window", can_window, &[TH, VL, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// The result of an iteration builtin for a callback with a pure body, without calling it
    /// (`run_pure_call`): the plan's selector, returned parameter (-1 for the literal) and
    /// literal, the receiver and `reduce`'s initial value or `Array.from`'s source. UNBOUND
    /// declines before any effect.
    JS_PURE_CALL => ("js_pure_call", pure_call, &[TH, ArgKind::I64, ArgKind::I64, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE),
    /// Fixed-arity math, string, and read-only array/object operations.
    JS_LEAF => ("js_leaf", fixed, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL, ALLOC_RAISE),
    /// [`JS_LEAF`] that may also write its receiver's state (`JsLeaf::run_storing`: a global
    /// or sticky `RegExp` step's `lastIndex`).
    JS_LEAF_STORE => ("js_leaf_store", fixed_store, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE)),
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
    /// The end of a guarded `RegExp` payload's match on a string from an integer `lastIndex`,
    /// or -1 (`vm::js_runtime::regexp_direct_match_end`): an intrinsic `test`, with no VM
    /// allocation; the trace writes a stateful program's `lastIndex`.
    JS_REGEXP_MATCH_END => ("js_regexp_match_end", regexp_match_end, &[VL, ArgKind::Ptr, ArgKind::I64], IrType::I64,
        Effects::PURE),
    /// The match a guarded `RegExp` payload makes on a string from an integer `lastIndex`, as
    /// positions in this thread's buffer (`vm::js_runtime::regexp_direct_find`), which the
    /// trace reads right after the call (volatile loads): an `exec` whose match array stays
    /// virtual. It writes only that buffer, which the interpreter never reads, so the call
    /// is a `CALLA` (never merged with another, no state the `NEWMATCH`'s exit re-runs `exec`
    /// over), not a `CALLS` that would end what the trace may assume about the heap.
    JS_REGEXP_FIND => ("js_regexp_find", regexp_find, &[VL, ArgKind::Ptr, ArgKind::I64], IrType::PTR,
        Effects::ALLOC),
    /// An unsunk `NEWMATCH`: the match array made again from the payload, the subject and
    /// the boxed `lastIndex` the search started from (`vm::js_runtime::regexp_match_array_at`),
    /// or `MISSING` with the allocation failure dropped.
    NEW_MATCH => ("new_match", new_match, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
    /// The intrinsic `exec` of a guarded plain `RegExp` neither global nor sticky on a string
    /// (`vm::js_runtime::regexp_direct_exec`): the match array or `null`.
    JS_REGEXP_EXEC => ("js_regexp_exec", regexp_exec_direct, &[TH, VL, VL, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// [`JS_REGEXP_EXEC`] of a global or sticky `RegExp`, which writes its `lastIndex` field.
    JS_REGEXP_EXEC_STORE => ("js_regexp_exec_store", regexp_exec_direct, &[TH, VL, VL, ArgKind::I64], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE)),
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
    /// Map.get/has, Set.has, WeakMap.get/has and WeakSet.has on a receiver table the trace
    /// guarded, probing the private SameValueZero or weak identity table without callbacks.
    JS_TABLE_READ => ("js_table_read", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL, Effects::LOAD),
    /// Decode a rooted one-byte str into an exact Latin-1 str. Invalid input returns
    /// UNBOUND before allocation; allocation failure raises with the trace published.
    JS_ATOB => ("js_atob", atob, &[TH, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// Standard padded base64, borrowing the rooted one-byte str until the result is
    /// filled. The width guard excludes conversion and InvalidCharacterError.
    JS_BTOA => ("js_btoa", btoa, &[TH, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// Map.set, Set.add, WeakMap.set and WeakSet.add on a guarded receiver table.
    JS_TABLE_STORE => ("js_table_store", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_TABLE)),
    /// A counter step (`JsLeaf::MapIncrement`) on a guarded Map table: the new count, or
    /// `UNBOUND` with nothing changed when the step declines.
    JS_TABLE_INCREMENT => ("js_table_increment", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_TABLE)),
    /// `object[key] = (object[key] ?? 0) + 1` on an exact JS object
    /// (`js_runtime::data_increment`, which checks the object, key and prototypes itself):
    /// the new count, or `UNBOUND` with nothing changed when the step declines.
    JS_OBJECT_INCREMENT => ("js_object_increment", object_increment, &[TH, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_DICT)),
    /// Map, Set, WeakMap and WeakSet delete on a guarded receiver table.
    JS_TABLE_DELETE => ("js_table_delete", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL,
        Effects::STORE.with(Effects::STORE_TABLE)),
    /// Append to an EMPTY bucket located by TPROBE, preserving growth and iteration order.
    JS_TABLE_APPEND => ("js_table_append", table_append, &[TH, VL, VL, VL, ArgKind::I64, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE.with(Effects::STORE).with(Effects::STORE_TABLE)),
    /// Delete a live TPROBE bucket, including iterator maintenance and compaction.
    JS_TABLE_REMOVE => ("js_table_remove", table_remove, &[TH, VL, ArgKind::I64], IrType::NIL,
        Effects::STORE.with(Effects::STORE_TABLE)),
    /// Delete the oldest entry of a guarded table whose key the trace read at its head and
    /// nothing changed since (an LRU eviction): no probe, no key comparison.
    JS_TABLE_DELETE_FRONT => ("js_table_delete_front", table_delete_front, &[TH, VL], IrType::NIL,
        Effects::STORE.with(Effects::STORE_TABLE)),
    /// Map/Set keys, values and entries: a fresh iterator over a guarded receiver table.
    JS_TABLE_ITER => ("js_table_iter", table_leaf, &[TH, ArgKind::I64, VL, VL, VL], IrType::VAL, ALLOC_RAISE),
    /// `next()` of a Map/Set iterator whose exact class the trace guarded. It writes the
    /// iterator's fields, which traces read and write as IR fields: a general store.
    JS_TABLE_ITER_NEXT => ("js_table_iter_next", table_iter_next, &[TH, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE)),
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
    /// ESC/C1 scan over the immutable contents of an exact string.
    JS_HAS_ANSI => ("js_has_ansi", has_ansi, &[ArgKind::Ptr], IrType::I64, Effects::PURE),
    /// Strip ANSI from a guarded string, allocating only when it contains an escape.
    JS_STRIP_ANSI => ("js_strip_ansi", strip_ansi, &[TH, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// Bun's default display width of the exact string.
    JS_STRING_WIDTH => ("js_string_width", string_width, &[ArgKind::Ptr], IrType::I64, Effects::PURE),
    /// Display width with live literal options; -1 replays a changed or observable option bag.
    JS_STRING_WIDTH_OPTIONS => ("js_string_width_options", string_width_options, &[TH, ArgKind::Ptr, VL],
        IrType::I64, Effects::LOAD),
    /// Seeded Wyhash of an exact string, boxed as a JS BigInt.
    JS_HASH_STRING => ("js_hash_string", hash_string, &[TH, ArgKind::Ptr, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE),
    /// Seeded Wyhash over a guarded view of a live backing cell, boxed as a JS BigInt.
    JS_HASH_BYTES => ("js_hash_bytes", hash_bytes, &[TH, ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE.with(Effects::LOAD)),
    /// UTF-16 slice of a rooted primitive with signed relative bounds (without coercion).
    JS_STR_SLICE => ("js_str_slice", str_slice, &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE),
    /// The code-point (here also UTF-16) range `lo..hi` of a trace-guarded one-byte string,
    /// its bounds clamped by the trace (`lo <= hi <= len`): shared or copied by
    /// `objects::string::substring`.
    JS_STR_RANGE => ("js_str_range", str_range, &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE),
    /// Built from exactly two, three or four trace-guarded strings. No coercion or decline.
    JS_CONCAT2 => ("js_concat2", concat2, &[TH, ArgKind::Ptr, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    JS_CONCAT3 => ("js_concat3", concat3, &[TH, ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    JS_CONCAT4 => ("js_concat4", concat4, &[TH, ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr], IrType::VAL, ALLOC_RAISE),
    /// Write strings and numeric fields using the trace's packed operand kinds, in one allocation.
    JS_TEMPLATE_NUMBER => ("js_template_number", template_number, &[TH, ArgKind::I64, VL, VL, VL, VL],
        IrType::VAL, ALLOC_RAISE),
    /// Append a small string repeatedly. A blocked or failed batch can be replayed as adds.
    JS_APPEND_REPEAT => ("js_append_repeat", append_repeat, &[TH, ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64],
        IrType::VAL, Effects::ALLOC),
    /// The string has no adjacent surrogate halves stored as separate code points.
    JS_UTF16_DECODED => ("js_utf16_decoded", utf16_decoded, &[ArgKind::Ptr], IrType::I64, Effects::LOAD),
    /// Lexicographic order (or just equality) of a concatenation against an exact string.
    JS_CONCAT_COMPARE => ("js_concat_compare", concat_compare,
        &[ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64],
        IrType::I64, Effects::LOAD),
    /// A trace-guarded string and an immediate int's digits (`"id" + i`; `i + "px"` when the
    /// flag is nonzero), joined in one allocation.
    JS_CONCAT_INT => ("js_concat_int", concat_int, &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// As [`JS_CONCAT_INT`] for a double: its shortest round-trip spelling.
    JS_CONCAT_FLOAT => ("js_concat_float", concat_float, &[TH, ArgKind::Ptr, ArgKind::F64, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// First i32 match in a Python-style slice of a checked array buffer, or -1. An element
    /// store invalidates the result, but the scan cannot change or borrow the backing layout.
    BUFFER_INDEX_I32 => ("buffer_index_i32", buffer_index_i32,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// Lexicographic order of two guarded byte spans.
    JS_BYTE_COMPARE => ("js_byte_compare", byte_compare,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::Ptr, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// Overlap-safe copy from a live source interval into the remaining writable span.
    JS_BYTE_COPY => ("js_byte_copy", byte_copy,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::STORE),
    /// Repeat a possibly aliased byte pattern over a writable view.
    JS_BYTE_FILL => ("js_byte_fill", byte_fill,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::NIL, Effects::STORE),
    /// Forward or reverse substring search over two live byte spans.
    JS_BYTE_SEARCH => ("js_byte_search", byte_search,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// Byte search for a guarded ASCII string, whose storage is its UTF-8 bytes.
    JS_BYTE_SEARCH_ASCII => ("js_byte_search_ascii", byte_search_ascii,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// Byte search for the UTF-8 bytes of a string, with temporary storage if needed.
    JS_BYTE_SEARCH_TEXT => ("js_byte_search_text", byte_search_text,
        &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::VAL, ALLOC_RAISE.with(Effects::LOAD)),
    /// UTF-8 byte length of a guarded string, including replacement for lone surrogates.
    JS_BYTE_UTF8_LEN => ("js_byte_utf8_len", byte_utf8_len,
        &[ArgKind::Ptr], IrType::I64, Effects::PURE),
    /// UTF-8-complete prefix length of a guarded byte interval.
    JS_BYTE_COMPLETE => ("js_byte_complete", byte_complete,
        &[ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::I64, Effects::LOAD),
    /// Decodes a guarded byte interval to a string (format and flags in `options`).
    JS_BYTE_DECODE => ("js_byte_decode", byte_decode,
        &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::I64, ArgKind::I64, ArgKind::I64], IrType::VAL, ALLOC_RAISE.with(Effects::LOAD)),
    /// Encodes a guarded string to a fresh `Uint8Array`.
    JS_BYTE_ENCODE => ("js_byte_encode", byte_encode,
        &[TH, ArgKind::Ptr, ArgKind::I64], IrType::VAL, ALLOC_RAISE),
    /// Encodes a guarded string to the builtin Buffer, declining observable construction.
    JS_BYTE_ENCODE_BUFFER => ("js_byte_encode_buffer", byte_encode_buffer,
        &[TH, ArgKind::Ptr, VL], IrType::VAL, ALLOC_RAISE),
    /// Writes complete UTF-8 scalars to a guarded view and allocates the count pair.
    JS_BYTE_ENCODE_INTO => ("js_byte_encode_into", byte_encode_into,
        &[TH, ArgKind::Ptr, ArgKind::Ptr, ArgKind::I64, ArgKind::I64], IrType::VAL, ALLOC_RAISE.with(Effects::STORE)),
    /// Slice clamped, ordered UTF-16 indices, with no bound coercions.
    JS_STR_SUBSTRING => ("js_str_substring", str_substring, &[TH, ArgKind::Ptr, ArgKind::I64, ArgKind::I64],
        IrType::VAL, ALLOC_RAISE),
    /// Parse the immutable string's valid digit prefix using a primitive radix.
    JS_PARSE_INT => ("js_parse_int", parse_int, &[ArgKind::Ptr, VL], IrType::VAL, Effects::PURE),
    /// `SameValue` for boxed operands, including string and `BigInt` content equality.
    JS_SAME_VALUE => ("js_same_value", same_value, &[VL, VL], IrType::VAL, Effects::PURE),
    /// The scaled norm of two or three `Number` arguments.
    JS_HYPOT2 => ("js_hypot2", hypot2, &[ArgKind::F64, ArgKind::F64], IrType::FLT, Effects::PURE),
    JS_HYPOT3 => ("js_hypot3", hypot3, &[ArgKind::F64, ArgKind::F64, ArgKind::F64], IrType::FLT, Effects::PURE),
    /// One update to the scaled sum for a variadic `Math.hypot`.
    JS_HYPOT_STEP => ("js_hypot_step", hypot_step, &[ArgKind::F64, ArgKind::F64, ArgKind::F64],
        IrType::FLT, Effects::PURE),
    /// The platform power function when the trace has ruled out JavaScript's special cases.
    JS_POW_LIBM => ("js_pow_libm", vm::js_runtime::js_pow_libm,
        &[ArgKind::F64, ArgKind::F64], IrType::FLT, Effects::PURE),
    /// The coroutine of a JS async function's call a trace starts inline
    /// (`vm::generator::alloc_traced_eager`): running, its image empty.
    JS_CORO_NEW => ("js_coro_new", coro_new, &[TH, VL], IrType::VAL, ALLOC_RAISE),
    /// Whether awaiting the value only stores a reaction or enqueues a job
    /// (`vm::jit_api::awaits_quietly`): 1 or 0. Reads only.
    JS_AWAITS_QUIETLY => ("js_awaits_quietly", awaits_quietly, &[TH, VL], IrType::I64, Effects::LOAD),
    /// The end of an inline async call whose body returned the value: a fresh promise
    /// resolved with it; `MISSING` before any effect for a value whose resolution reads
    /// guest state (a possible thenable). Runs no guest code.
    JS_ASYNC_RETURNED => ("js_async_returned", async_returned, &[TH, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::LOAD)),
    /// The end of an inline async call whose coroutine the trace suspended at an `await` of
    /// the value (guarded quiet): a fresh driver promise subscribed to it. Runs no guest code.
    JS_ASYNC_SUSPENDED => ("js_async_suspended", async_suspended, &[TH, VL, VL], IrType::VAL,
        ALLOC_RAISE.with(Effects::STORE).with(Effects::LOAD)),
    /// The end of a job at its frame's own plain `await` of the promise (jit.md §15.1,
    /// `vm::generator::traced_job_awaits`), given the `YIELD`'s word and the live top the
    /// trace stored into the image: the address the tail branches to (the next job's
    /// trace, its frame active at the same BASE, or [`crate::entry::x2_jit_job_ended`]), or
    /// 0 before any effect. Neither allocates nor raises: the effect publishes the frame
    /// it reads.
    JS_JOB_AWAITS => ("js_job_awaits", job_awaits, &[TH, VL, ArgKind::Ptr, ArgKind::I64], IrType::I64,
        JOB_END),
    /// The end of a job at its frame's `return` of the value (jit.md §15.1,
    /// `vm::generator::traced_job_returns`): as [`JS_JOB_AWAITS`].
    JS_JOB_RETURNS => ("js_job_returns", job_returns, &[TH, VL], IrType::I64, JOB_END),
);

/// Job tails read the published frame and update the coroutine, promise and queue.
/// They return a continuation address or zero, never `Value::ERR`.
const JOB_END: Effects = Effects::PUBLISH.with(Effects::STORE).with(Effects::LOAD);

/// # Safety
/// `data` is a private, live span readable for `len` bytes.
#[inline]
const unsafe fn byte_slice<'a>(data: *const u8, len: usize) -> &'a [u8] {
    // SAFETY: caller contract.
    unsafe { slice::from_raw_parts(data, len) }
}

/// # Safety
/// Both intervals satisfy `byte_slice`.
unsafe extern "C" fn byte_compare(a: *const u8, n: usize, b: *const u8, m: usize) -> i64 {
    // SAFETY: the trace guarded both byte views and keeps their owners live.
    unsafe { buffers::compare_bytes(byte_slice(a, n), byte_slice(b, m)) }
}

/// # Safety
/// The destination is writable for `room` bytes and `source` readable for `len` bytes.
unsafe extern "C" fn byte_copy(out: *mut u8, room: usize, source: *const u8, len: usize, start: i64, end: i64) -> i64 {
    // SAFETY: recorder guards both spans and computes remaining capacity after clamping.
    unsafe { buffers::copy_span(out, room, source, len, start, end) }
}

/// # Safety
/// The destination is writable for `len` bytes and `pattern` readable for `size` bytes.
unsafe extern "C" fn byte_fill(out: *mut u8, len: usize, pattern: *const u8, size: usize, start: i64, end: i64) {
    // SAFETY: the trace guards live spans through the call.
    unsafe { buffers::fill_bytes(out, len, pattern, size, start, end) };
}

/// # Safety
/// Both intervals satisfy `byte_slice`.
unsafe extern "C" fn byte_search(hay: *const u8, len: usize, needle: *const u8, size: usize, from: i64, reverse: i64) -> i64 {
    // SAFETY: both guarded intervals are live throughout.
    unsafe { buffers::search_bytes(byte_slice(hay, len), byte_slice(needle, size), from, reverse != 0) }
}

/// # Safety
/// The haystack satisfies `byte_slice`, and `text` is a live exact ASCII string.
unsafe extern "C" fn byte_search_ascii(hay: *const u8, len: usize, text: Gc<Str>, from: i64, reverse: i64) -> i64 {
    let needle = string::narrow_units(&text).expect("ASCII string");
    // SAFETY: the recorder guards the view and roots its owner.
    buffers::search_bytes(unsafe { byte_slice(hay, len) }, needle, from, reverse != 0)
}

/// # Safety
/// The haystack satisfies `byte_slice`, `th` is the running thread, `text` a live exact string.
unsafe extern "C" fn byte_search_text(
    th: *mut Thread, hay: *const u8, len: usize, text: Gc<Str>, from: i64, reverse: i64,
) -> u64 {
    // SAFETY: the trace owns the thread and roots the haystack and string.
    let result = unsafe { buffers::search_text(runtime(th), byte_slice(hay, len), text, from, reverse != 0) };
    to_abi(result.map(|index| Value::int(index).unwrap_or_else(|| Value::from_f64(index as f64))))
}

extern "C" fn byte_utf8_len(text: Gc<Str>) -> i64 {
    string::utf8_length(text) as i64
}

/// # Safety
/// The byte interval satisfies `byte_slice`.
unsafe extern "C" fn byte_complete(data: *const u8, len: usize, start: i64, end: i64) -> i64 {
    // SAFETY: the trace guards and roots the span's owner.
    buffers::complete_span(unsafe { byte_slice(data, len) }, start, end)
}

/// # Safety
/// The interval satisfies `byte_slice`, `th` is the running thread, and the low byte of
/// `options` is a `ByteDecode` variant supplied by the recorder.
unsafe extern "C" fn byte_decode(th: *mut Thread, data: *const u8, len: usize, start: i64, end: i64, options: i64) -> u64 {
    // SAFETY: the recorder supplies the low byte from this enum's discriminant.
    let format = unsafe { core::mem::transmute::<i64, ByteDecode>(options & 255) };
    // SAFETY: the trace owns the thread and roots the span's owner through the allocation.
    to_abi(unsafe { buffers::decode_bytes(runtime(th), byte_slice(data, len), start, end, format, options >> 8) })
}

/// # Safety
/// `th` is the running thread, `text` is a live exact string.
unsafe extern "C" fn byte_encode(th: *mut Thread, text: Gc<Str>, format: ByteEncode) -> u64 {
    // SAFETY: the trace owns the thread and roots the string.
    to_abi(buffers::encode_bytes(unsafe { runtime(th) }, text, format))
}

/// # Safety
/// `th` is the running thread, `text` is a live exact string.
unsafe extern "C" fn byte_encode_buffer(th: *mut Thread, text: Gc<Str>, ctor: Value) -> u64 {
    // SAFETY: the trace owns the thread and roots the string and constructor.
    to_abi(buffers::encode_buffer(unsafe { runtime(th) }, text, ctor))
}

/// # Safety
/// `th` is the running thread, `text` is a live exact string, and the destination is writable
/// for `len` bytes and remains live through the call.
unsafe extern "C" fn byte_encode_into(th: *mut Thread, text: Gc<Str>, data: *mut u8, len: usize, offset: usize) -> u64 {
    // SAFETY: the trace guards and roots the view and string, and owns the thread.
    to_abi(unsafe { buffers::encode_into(runtime(th), text, data, len, offset) })
}

/// # Safety
/// `base` describes `len` readable native i32 words through the call; no guest code runs.
pub(crate) unsafe extern "C" fn buffer_index_i32(base: *const [u8; 4], len: i64, needle: i64, start: i64, stop: i64) -> i64 {
    let Ok(needle) = i32::try_from(needle) else { return -1 };
    let bound = |i: i64| if i < 0 { (len + i).max(0) } else { i.min(len) };
    let (start, stop) = (bound(start), bound(stop));
    if start >= stop { return -1 }
    // SAFETY: 0 <= start < stop <= len; [u8; 4] imposes no alignment on the buffer.
    let words = unsafe { core::slice::from_raw_parts(base.add(start as usize), (stop - start) as usize) };
    let probe = objects::buffer::Probe::exact(u64::from(needle.cast_unsigned()));
    objects::buffer::position(words, probe).map_or(-1, |i| start + i as i64)
}

/// # Safety
/// The trace published `th` and supplies the packed kinds of its live operands.
unsafe extern "C" fn template_number(th: *mut Thread, layout: u64, a: Value, b: Value, c: Value, d: Value) -> u64 {
    // SAFETY: the trace owns the thread; `join` roots its inputs across allocation.
    let rt = unsafe { runtime(th) };
    to_abi(string::template::join(rt, layout as u8, &[a, b, c, d], vm::js_runtime::number_text))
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

/// # Safety
/// The trace published its state, rooted both exact strings and guarded allocation observers.
unsafe extern "C" fn append_repeat(
    th: *mut Thread, left: Gc<objects::string::Str>, piece: Gc<objects::string::Str>, count: i64,
) -> u64 {
    // SAFETY: the caller holds the running thread.
    let rt = unsafe { runtime(th) };
    if tool_active(rt) { return Value::MISSING.to_bits(); }
    let Ok(count) = usize::try_from(count) else { return Value::MISSING.to_bits() };
    match objects::string::try_append_repeated_utf16(rt, left, piece, count) {
        Some(Ok(joined)) => joined.to_bits(),
        Some(Err(_)) => {
            rt.clear_exception();
            Value::MISSING.to_bits()
        }
        None => Value::MISSING.to_bits(),
    }
}

extern "C" fn utf16_decoded(text: Gc<objects::string::Str>) -> i64 {
    i64::from(objects::string::utf16_decoded(text))
}

extern "C" fn concat_compare(
    a: Gc<objects::string::Str>, b: Gc<objects::string::Str>, c: Gc<objects::string::Str>,
    d: Gc<objects::string::Str>, other: Gc<objects::string::Str>, equality: i64,
) -> i64 {
    objects::string::compare_concat_utf16(&[a, b, c, d], other, equality != 0) as i64
}

/// [`JS_CORO_NEW`].
///
/// # Safety
/// The calling trace has published its state; `function` is a live linked JS async function.
unsafe extern "C" fn coro_new(th: *mut Thread, function: Value) -> u64 {
    // SAFETY: the running trace owns the thread.
    let vm = unsafe { vm::VmThread::from_thread(th) };
    let function = Gc::<vm::function::Function>::exact(function).expect("a guarded function");
    to_abi(vm::jit_api::alloc_traced_eager(vm, function).map(|object| object.value()))
}

/// [`JS_AWAITS_QUIETLY`].
///
/// # Safety
/// `th` is the running thread; `value` is live.
unsafe extern "C" fn awaits_quietly(th: *mut Thread, value: Value) -> i64 {
    // SAFETY: the running trace owns the thread.
    i64::from(vm::jit_api::awaits_quietly(unsafe { runtime(th) }, value))
}

/// [`JS_ASYNC_RETURNED`].
///
/// # Safety
/// The calling trace has published its state; `value` is live.
unsafe extern "C" fn async_returned(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: the running trace owns the thread.
    let vm = unsafe { vm::VmThread::from_thread(th) };
    vm::jit_api::traced_eager_returned(vm, value).map_or(Value::MISSING.to_bits(), to_abi)
}

/// [`JS_ASYNC_SUSPENDED`].
///
/// # Safety
/// The calling trace has published its state and suspended `object`, a coroutine it made,
/// at an `await` of `value`.
unsafe extern "C" fn async_suspended(th: *mut Thread, object: Value, value: Value) -> u64 {
    // SAFETY: the running trace owns the thread.
    let vm = unsafe { vm::VmThread::from_thread(th) };
    let object = vm::generator::AnyGen::downcast(object).expect("the trace's coroutine");
    to_abi(vm::jit_api::traced_eager_suspended(vm, object, value))
}

/// Where a job-ending tail goes on after its helper: 0 for the decline its guard exits on.
#[cfg(target_arch = "aarch64")]
fn job_continuation(ended: vm::generator::TracedJob) -> u64 {
    use vm::generator::TracedJob;
    match ended {
        TracedJob::Declined => 0,
        TracedJob::Ended => crate::entry::x2_jit_job_ended as *const () as usize as u64,
        TracedJob::Next(entry) => entry.addr() as u64,
    }
}

/// [`JS_JOB_AWAITS`]. (No x86-64 recording calls it: that backend has no job-ending tail.)
///
/// # Safety
/// The calling trace has published its root frame, a `GEN` frame at the `YIELD` word `pc`
/// of its code, and stored the live slots below `top` into the object's image; nothing of
/// it but BASE and TH is live after the call.
unsafe extern "C" fn job_awaits(th: *mut Thread, value: Value, pc: *const abi::Ins, top: i64) -> u64 {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: the running trace owns the thread; the rest is the caller contract.
    return job_continuation(unsafe {
        vm::generator::traced_job_awaits(vm::VmThread::from_thread(th), pc, top as usize, value)
    });
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (th, value, pc, top);
        0
    }
}

/// [`JS_JOB_RETURNS`]. (No x86-64 recording calls it, as [`job_awaits`].)
///
/// # Safety
/// The calling trace has published its root frame, a `GEN` frame at its `RETURN`; `value`
/// is live; nothing of the trace but BASE and TH is live after the call.
unsafe extern "C" fn job_returns(th: *mut Thread, value: Value) -> u64 {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: the running trace owns the thread; the rest is the caller contract.
    return job_continuation(unsafe {
        vm::generator::traced_job_returns(vm::VmThread::from_thread(th), value)
    });
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (th, value);
        0
    }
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

unsafe extern "C" fn pure_call(
    th: *mut Thread,
    selector: i64,
    argument: i64,
    constant: Value,
    receiver: Value,
    extra: Value,
) -> u64 {
    // SAFETY: the running trace owns `th` and guarded the plan of `vm::js_runtime::pure_call`.
    to_abi(vm::js_runtime::run_pure_call(unsafe { runtime(th) }, selector, argument, constant, receiver, extra))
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

extern "C" fn regexp_find(payload: Value, text: Gc<objects::string::Str>, last_index: i64) -> *const i64 {
    vm::js_runtime::regexp_direct_find(payload, text, last_index)
}

/// # Safety
/// The calling trace has published its state and roots the payload constant.
unsafe extern "C" fn new_match(th: *mut Thread, payload: Value, subject: Value, last_index: Value) -> u64 {
    // SAFETY: the running trace owns `th`.
    let rt = unsafe { runtime(th) };
    match vm::js_runtime::regexp_match_array_at(rt, payload, subject, last_index) {
        Ok(array) => array.to_bits(),
        Err(_) => {
            // Only an allocation failure: the interpreter, re-executing the `exec`, raises it.
            rt.clear_exception();
            Value::MISSING.to_bits()
        }
    }
}

extern "C" fn regexp_match_end(payload: Value, text: Gc<objects::string::Str>, last_index: i64) -> i64 {
    vm::js_runtime::regexp_direct_match_end(payload, text, last_index)
}

/// # Safety
/// The calling trace has published its state, guarded the receiver's plan and passes a string.
unsafe extern "C" fn regexp_exec_direct(th: *mut Thread, re: Value, subject: Value, last_index: i64) -> u64 {
    // SAFETY: the running trace owns `th`.
    let rt = unsafe { runtime(th) };
    to_abi(vm::js_runtime::regexp_direct_exec(rt, re, subject, last_index))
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

/// [`fixed`] through [`JsLeaf::run_storing`].
unsafe extern "C" fn fixed_store(
    th: *mut Thread,
    leaf: JsLeaf,
    receiver: Value,
    a0: Value,
    a1: Value,
) -> u64 {
    // SAFETY: the running trace owns `th`; it emitted a valid `JsLeaf`.
    let rt = unsafe { runtime(th) };
    to_abi(leaf.run_storing(rt, receiver, a0, a1))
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

/// [`JS_TABLE_DELETE_FRONT`].
///
/// # Safety
/// The trace guarded the table and read its head entry's key; nothing mutated it since.
unsafe extern "C" fn table_delete_front(th: *mut Thread, table: Value) {
    // SAFETY: caller contract; the running trace owns the thread.
    let deleted = unsafe { vm::js_runtime::trace_table_delete_front(runtime(th), table) };
    debug_assert!(deleted, "the head the trace read is live");
}

/// [`JS_OBJECT_INCREMENT`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn object_increment(th: *mut Thread, object: Value, key: Value) -> u64 {
    // SAFETY: the running trace owns `th`.
    let rt = unsafe { runtime(th) };
    match vm::js_runtime::data_increment(rt, object, key) {
        Some(count) => to_abi(count),
        None => Value::UNBOUND.to_bits(),
    }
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

/// [`JS_STR_RANGE`].
///
/// # Safety
/// The allocating call publishes its state; the trace guards the string's width and bounds.
unsafe extern "C" fn str_range(th: *mut Thread, text: Gc<objects::string::Str>, lo: i64, hi: i64) -> u64 {
    // The trace clamped both bounds into `0..=len` with `lo <= hi`.
    let (lo, hi) = (lo as usize, hi as usize);
    // SAFETY: the allocating call publishes its state; the trace guards the string and bounds.
    to_abi(objects::string::substring(unsafe { runtime(th) }, text, lo, hi))
}

unsafe extern "C" fn str_substring(th: *mut Thread, text: Gc<objects::string::Str>, start: i64, end: i64) -> u64 {
    // SAFETY: the trace publishes its state before calling the allocating string kernel.
    to_abi(vm::js_runtime::text_substring(unsafe { runtime(th) }, text, start, end))
}

extern "C" fn parse_int(text: Gc<objects::string::Str>, radix: Value) -> u64 {
    let radix = if radix.is_int() {
        radix.as_int() as i32
    } else if radix.is_float() {
        vm::js_runtime::js_to_int32_f64(radix.as_f64())
    } else {
        i32::from(radix == Value::TRUE)
    };
    vm::js_runtime::parse_int_string(text, radix).to_bits()
}

extern "C" fn same_value(a: Value, b: Value) -> u64 {
    Value::from_bool(vm::js_runtime::same_value(a, b)).to_bits()
}

extern "C" fn hypot2(x: f64, y: f64) -> f64 {
    vm::js_runtime::hypot2(x, y)
}

extern "C" fn hypot3(x: f64, y: f64, z: f64) -> f64 {
    vm::js_runtime::hypot3(x, y, z)
}

extern "C" fn hypot_step(max: f64, sum: f64, abs: f64) -> f64 {
    vm::js_runtime::hypot_step(max, sum, abs)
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
/// The recorder keeps `text` live and guards a Latin-1 layout, `start >= 0`, and
/// `0 <= end <= text.len()`. Python allows `start` beyond the end of the string.
unsafe extern "C" fn latin1_find_byte(text: Gc<objects::string::Str>, unit: i64, start: i64, end: i64) -> i64 {
    if start >= end {
        return -1;
    }
    let data = objects::string::narrow_units(&text).expect("guarded Latin-1 str").as_ptr();
    // SAFETY: the nonempty interval is within the string's immutable payload.
    unsafe {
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

extern "C" fn has_ansi(text: Gc<objects::string::Str>) -> i64 {
    i64::from(vm::js_runtime::has_ansi(text))
}

unsafe extern "C" fn strip_ansi(th: *mut Thread, text: Gc<objects::string::Str>) -> u64 {
    // SAFETY: the trace guards and roots the string and publishes the running thread.
    to_abi(vm::js_runtime::strip_ansi_text(unsafe { runtime(th) }, text))
}

extern "C" fn string_width(text: Gc<objects::string::Str>) -> i64 {
    vm::js_runtime::string_columns(text)
}

unsafe extern "C" fn string_width_options(th: *mut Thread, text: Gc<objects::string::Str>, options: Value) -> i64 {
    // SAFETY: the trace supplies its running thread, a guarded str and a live option value.
    vm::js_runtime::literal_string_columns(unsafe { runtime(th) }, text, options)
}

unsafe extern "C" fn hash_string(th: *mut Thread, text: Gc<objects::string::Str>, seed: u64) -> u64 {
    // SAFETY: the trace guards and roots the string and publishes the running thread.
    to_abi(vm::js_runtime::hash_string(unsafe { runtime(th) }, text, seed))
}

unsafe extern "C" fn hash_bytes(
    th: *mut Thread, cell: *const vm::js_runtime::buffers::BackingCell, data: *const u8, len: usize, seed: u64,
) -> u64 {
    // SAFETY: the trace guards the span's live bounds and roots its view across the helper.
    to_abi(unsafe { vm::js_runtime::hash_buffer_span(runtime(th), &*cell, data, len, seed) })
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

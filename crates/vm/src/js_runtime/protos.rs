//! `Array.prototype`, `String.prototype`, `Object.prototype`, `Number.prototype` and
//! `Function.prototype`.
//!
//! Every method here takes the JS receiver as its first positional argument (`args[0]`):
//! `JS_LOAD_METHOD` hands these natives the receiver, and [`takes_this`] tells callers
//! (`Function.prototype.call`, `ToPrimitive`) to do the same.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, call, descr};

use super::collections::{regexp_match, regexp_replace, regexp_search, regexp_split, is_regexp};
use super::ops_helpers::{
    function_text, is_js_space, number_to_text, same_value_zero, to_text,
};
use super::{
    JS_ARRAY_PROTO_KEY, JS_FUNCTION_PROTO_KEY, JS_GENERATOR_PROTO_KEY, JS_NUMBER_PROTO_KEY,
    JS_OBJECT_PROTO_KEY, JS_STRING_PROTO_KEY, add_natives, arg, call_this, from_utf16, int_value,
    is_callable, js_compare_lt, js_strict_eq, js_to_number, js_to_string, js_truthy, new_str,
    number_value, put, range_error, type_error, utf16_units, vm_of,
};
use crate::state::VmThread;

/// A prototype method `name` taking `this` plus any arguments.
const fn method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 1, max: NativeFn::VARARGS, f })
}

/// Whether `def` is one of the prototype methods (they take `this` first).
pub fn takes_this(def: &MethodDef) -> bool {
    let def = core::ptr::from_ref(def);
    [
        ARRAY_METHODS,
        STRING_METHODS,
        OBJECT_METHODS,
        NUMBER_METHODS,
        FUNCTION_METHODS,
        GENERATOR_METHODS,
    ]
    .iter()
    .any(|table| table.as_ptr_range().contains(&def))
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

/// `this` as an exact list.
fn this_list(rt: &mut Rt, args: &[Value]) -> PyResult<Gc<List>> {
    Gc::<List>::downcast(args[0]).ok_or_else(|| type_error(rt, "Array.prototype method called on a non-array"))
}

/// The item at `index`, or `undefined`.
fn item(items: Gc<List>, index: usize) -> Value {
    list::item_at(items, index).unwrap_or(Value::UNDEFINED)
}

/// A tuple snapshot of a list's items (rooted storage for native iteration).
fn snapshot(rt: &mut Rt, items: Gc<List>) -> PyResult<Gc<Tuple>> {
    let values: Vec<Value> = (0..list::len(items)).map(|i| item(items, i)).collect();
    let value = tuple::from_slice(rt, &values)?;
    Ok(Gc::<Tuple>::downcast(value).expect("fresh tuple"))
}

/// Calls `callback(value, index, array)`.
fn visit(rt: &mut Rt, callback: Value, value: Value, index: usize, array: Value) -> PyResult<Value> {
    call::call(rt, callback, &[value, index_value(index), array], Value::NONE)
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

static ARRAY_METHODS: &[MethodDef] = &[
    method("push", array_push),
    method("pop", array_pop),
    method("shift", array_shift),
    method("unshift", array_unshift),
    method("slice", array_slice),
    method("splice", array_splice),
    method("concat", array_concat),
    method("join", array_join),
    method("indexOf", array_index_of),
    method("lastIndexOf", array_last_index_of),
    method("includes", array_includes),
    method("reverse", array_reverse),
    method("sort", array_sort),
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
    method("flat", array_flat),
    method("flatMap", array_flat_map),
    method("fill", array_fill),
    method("at", array_at),
    method("keys", array_keys),
    method("values", array_values),
    method("entries", array_entries),
    method("toString", array_to_string),
];

fn array_push(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    list::extend_from_slice(rt, items, &args[1..])?;
    Ok(index_value(list::len(items)))
}

fn array_pop(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let len = list::len(items);
    if len == 0 {
        return Ok(Value::UNDEFINED);
    }
    let last = item(items, len - 1);
    list::truncate(items, len - 1);
    Ok(last)
}

fn array_shift(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    if list::len(items) == 0 {
        return Ok(Value::UNDEFINED);
    }
    let first = item(items, 0);
    list::delitem(rt, items, index_value(0))?;
    Ok(first)
}

fn array_unshift(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    for (offset, &value) in args[1..].iter().enumerate() {
        list::insert(rt, items, isize::try_from(offset).unwrap_or(isize::MAX), value)?;
    }
    Ok(index_value(list::len(items)))
}

fn array_slice(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let len = list::len(items);
    let start = relative(rt, arg(args, 1), len, 0)?;
    let end = relative(rt, arg(args, 2), len, len)?;
    let count = end.saturating_sub(start);
    list::copy_range(rt, items, start, count)
}

fn array_splice(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let len = list::len(items);
    let start = relative(rt, arg(args, 1), len, 0)?;
    let delete = if args.len() < 2 {
        0
    } else if args.len() < 3 {
        len - start
    } else {
        clamped(rt, args[2], len - start, 0)?
    };
    let removed = list::copy_range(rt, items, start, delete)?;
    let tail = list::copy_range(rt, items, start + delete, len - start - delete)?;
    let tail = Gc::<List>::exact(tail).expect("fresh list");
    list::truncate(items, start);
    if args.len() > 3 {
        list::extend_from_slice(rt, items, &args[3..])?;
    }
    let tail = tail.value(rt);
    list::extend(rt, items, tail)?;
    Ok(removed)
}

fn array_concat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let out = list::copy_range(rt, items, 0, list::len(items))?;
    let target = Gc::<List>::exact(out).expect("fresh list");
    for &value in &args[1..] {
        if Gc::<List>::downcast(value).is_some() {
            list::extend(rt, target, value)?;
        } else {
            list::append(rt, target, value)?;
        }
    }
    Ok(out)
}

/// `Array.prototype.join` as Rust text.
pub fn join_text(rt: &mut Rt, items: Gc<List>, separator: &str) -> PyResult<String> {
    let mut out = String::new();
    for index in 0..list::len(items) {
        if index > 0 {
            out.push_str(separator);
        }
        let value = item(items, index);
        if !value.is_none() && !value.is_undefined() {
            out.push_str(&to_text(rt, value)?);
        }
    }
    Ok(out)
}

fn array_join(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let separator = match arg(args, 1) {
        v if v.is_undefined() => ",".to_owned(),
        v => to_text(rt, v)?,
    };
    let text = join_text(rt, items, &separator)?;
    new_str(rt, &text)
}

fn array_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let text = join_text(rt, items, ",")?;
    new_str(rt, &text)
}

fn array_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let len = list::len(items);
    let from = relative(rt, arg(args, 2), len, 0)?;
    let target = arg(args, 1);
    Ok((from..list::len(items))
        .find(|&i| js_strict_eq(item(items, i), target))
        .map_or_else(|| int_value(-1), index_value))
}

fn array_last_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let len = list::len(items);
    if len == 0 {
        return Ok(int_value(-1));
    }
    let from = if args.len() > 2 { relative(rt, args[2], len, len - 1)?.min(len - 1) } else { len - 1 };
    let target = arg(args, 1);
    Ok((0..=from)
        .rev()
        .find(|&i| js_strict_eq(item(items, i), target))
        .map_or_else(|| int_value(-1), index_value))
}

fn array_includes(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let len = list::len(items);
    let from = relative(rt, arg(args, 2), len, 0)?;
    let target = arg(args, 1);
    Ok(Value::from_bool((from..list::len(items)).any(|i| same_value_zero(item(items, i), target))))
}

fn array_reverse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    list::reverse_range(rt, items, 0, list::len(items));
    Ok(args[0])
}

/// Compares two array elements for `sort`: `undefined` sorts last, then the comparator or
/// the string order.
fn sort_compare(rt: &mut Rt, comparator: Value, a: Value, ka: Value, b: Value, kb: Value) -> PyResult<bool> {
    match (a.is_undefined(), b.is_undefined()) {
        (true, _) => return Ok(false),
        (false, true) => return Ok(true),
        _ => {}
    }
    if comparator.is_undefined() {
        return Ok(js_compare_lt(rt, kb, ka)? != Some(true));
    }
    let result = call::call(rt, comparator, &[a, b], Value::NONE)?;
    let n = js_to_number(rt, result)?;
    Ok(n <= 0.0 || n.is_nan())
}

fn array_sort(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let comparator = arg(args, 1);
    if !comparator.is_undefined() {
        callable(rt, comparator)?;
    }
    let values = snapshot(rt, items)?;
    let len = tuple::len(values);
    let keys_list = list::with_capacity(rt, len)?;
    for index in 0..len {
        let value = tuple::item(values, index);
        let key = if comparator.is_undefined() && !value.is_undefined() { js_to_string(rt, value)? } else { value };
        list::append(rt, keys_list, key)?;
    }
    // A stable bottom-up merge sort on indices: never panics on inconsistent comparators.
    let mut order: Vec<usize> = (0..len).collect();
    let mut scratch = vec![0; len];
    let mut width = 1;
    while width < len {
        let mut lo = 0;
        while lo < len {
            let mid = (lo + width).min(len);
            let hi = (lo + 2 * width).min(len);
            let (mut i, mut j, mut k) = (lo, mid, lo);
            while i < mid && j < hi {
                let (x, y) = (order[i], order[j]);
                let keep_left = sort_compare(
                    rt,
                    comparator,
                    tuple::item(values, x),
                    item(keys_list, x),
                    tuple::item(values, y),
                    item(keys_list, y),
                )?;
                if keep_left {
                    scratch[k] = x;
                    i += 1;
                } else {
                    scratch[k] = y;
                    j += 1;
                }
                k += 1;
            }
            scratch[k..k + mid - i].copy_from_slice(&order[i..mid]);
            k += mid - i;
            scratch[k..k + hi - j].copy_from_slice(&order[j..hi]);
            lo = hi;
        }
        core::mem::swap(&mut order, &mut scratch);
        width *= 2;
    }
    list::truncate(items, 0);
    for index in order {
        list::append(rt, items, tuple::item(values, index))?;
    }
    Ok(args[0])
}

fn array_map(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let callback = callable(rt, arg(args, 1))?;
    let len = list::len(items);
    let out = list::with_capacity(rt, len)?;
    for index in 0..len.min(list::len(items)) {
        let value = visit(rt, callback, item(items, index), index, args[0])?;
        list::append(rt, out, value)?;
    }
    Ok(out.value(rt))
}

fn array_filter(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let callback = callable(rt, arg(args, 1))?;
    let out = list::with_capacity(rt, 0)?;
    let len = list::len(items);
    for index in 0..len {
        if index >= list::len(items) {
            break;
        }
        let value = item(items, index);
        if js_truthy(visit(rt, callback, value, index, args[0])?) {
            list::append(rt, out, value)?;
        }
    }
    Ok(out.value(rt))
}

/// `reduce`/`reduceRight` over `indices`.
fn reduce_over(rt: &mut Rt, args: &[Value], items: Gc<List>, indices: &mut dyn Iterator<Item = usize>) -> PyResult<Value> {
    let callback = callable(rt, arg(args, 1))?;
    let mut acc = if args.len() > 2 {
        args[2]
    } else {
        match indices.next() {
            Some(index) => item(items, index),
            None => return Err(type_error(rt, "Reduce of empty array with no initial value")),
        }
    };
    for index in indices {
        if index >= list::len(items) {
            continue;
        }
        acc = call::call(rt, callback, &[acc, item(items, index), index_value(index), args[0]], Value::NONE)?;
    }
    Ok(acc)
}

fn array_reduce(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    reduce_over(rt, args, items, &mut (0..list::len(items)))
}

fn array_reduce_right(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    reduce_over(rt, args, items, &mut (0..list::len(items)).rev())
}

fn array_for_each(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let callback = callable(rt, arg(args, 1))?;
    let len = list::len(items);
    for index in 0..len {
        if index >= list::len(items) {
            break;
        }
        visit(rt, callback, item(items, index), index, args[0])?;
    }
    Ok(Value::UNDEFINED)
}

/// The first index (in `indices` order) whose element satisfies the callback.
fn find_position(rt: &mut Rt, args: &[Value], reverse: bool) -> PyResult<Option<(usize, Value)>> {
    let items = this_list(rt, args)?;
    let callback = callable(rt, arg(args, 1))?;
    let len = list::len(items);
    let indices: Box<dyn Iterator<Item = usize>> = if reverse { Box::new((0..len).rev()) } else { Box::new(0..len) };
    for index in indices {
        let value = item(items, index);
        if js_truthy(visit(rt, callback, value, index, args[0])?) {
            return Ok(Some((index, value)));
        }
    }
    Ok(None)
}

fn array_find(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(find_position(rt, args, false)?.map_or(Value::UNDEFINED, |(_, v)| v))
}

fn array_find_index(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(find_position(rt, args, false)?.map_or_else(|| int_value(-1), |(i, _)| index_value(i)))
}

fn array_find_last(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(find_position(rt, args, true)?.map_or(Value::UNDEFINED, |(_, v)| v))
}

fn array_find_last_index(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(find_position(rt, args, true)?.map_or_else(|| int_value(-1), |(i, _)| index_value(i)))
}

fn array_some(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(find_position(rt, args, false)?.is_some()))
}

fn array_every(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let callback = callable(rt, arg(args, 1))?;
    let len = list::len(items);
    for index in 0..len {
        if index >= list::len(items) {
            break;
        }
        if !js_truthy(visit(rt, callback, item(items, index), index, args[0])?) {
            return Ok(Value::FALSE);
        }
    }
    Ok(Value::TRUE)
}

/// Appends the items of `source` to `out`, flattening nested lists `depth` levels deep.
fn flatten_into(rt: &mut Rt, out: Gc<List>, source: Gc<List>, depth: f64) -> PyResult<()> {
    for index in 0..list::len(source) {
        let value = item(source, index);
        match Gc::<List>::downcast(value) {
            Some(inner) if depth >= 1.0 => flatten_into(rt, out, inner, depth - 1.0)?,
            _ => list::append(rt, out, value)?,
        }
    }
    Ok(())
}

fn array_flat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let depth = if arg(args, 1).is_undefined() { 1.0 } else { to_integer(rt, args[1])? };
    let out = list::with_capacity(rt, 0)?;
    flatten_into(rt, out, items, depth)?;
    Ok(out.value(rt))
}

fn array_flat_map(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let mapped = array_map(rt, this, args)?;
    let mapped = Gc::<List>::exact(mapped).expect("map returns a list");
    let out = list::with_capacity(rt, 0)?;
    flatten_into(rt, out, mapped, 1.0)?;
    Ok(out.value(rt))
}

fn array_fill(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let len = list::len(items);
    let start = relative(rt, arg(args, 2), len, 0)?;
    let end = relative(rt, arg(args, 3), len, len)?;
    for index in start..end {
        list::setitem(rt, items, index_value(index), arg(args, 1))?;
    }
    Ok(args[0])
}

fn array_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let n = to_integer(rt, arg(args, 1))?;
    let at = if n < 0.0 { list::len(items) as f64 + n } else { n };
    let index = at as usize;
    Ok(if at < 0.0 { Value::UNDEFINED } else { item(items, index) })
}

fn array_keys(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let out = list::with_capacity(rt, list::len(items))?;
    for index in 0..list::len(items) {
        list::append(rt, out, index_value(index))?;
    }
    list::iter(rt, out)
}

fn array_values(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let copy = list::copy_range(rt, items, 0, list::len(items))?;
    let copy = Gc::<List>::exact(copy).expect("fresh list");
    list::iter(rt, copy)
}

fn array_entries(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = this_list(rt, args)?;
    let out = list::with_capacity(rt, list::len(items))?;
    for index in 0..list::len(items) {
        let pair = list::from_slice(rt, &[index_value(index), item(items, index)])?;
        list::append(rt, out, pair)?;
    }
    list::iter(rt, out)
}

// ---------------------------------------------------------------------------------------
// String.prototype (UTF-16 code units throughout).
// ---------------------------------------------------------------------------------------

static STRING_METHODS: &[MethodDef] = &[
    method("charAt", string_char_at),
    method("charCodeAt", string_char_code_at),
    method("codePointAt", string_code_point_at),
    method("slice", string_slice),
    method("substring", string_substring),
    method("substr", string_substr),
    method("indexOf", string_index_of),
    method("lastIndexOf", string_last_index_of),
    method("includes", string_includes),
    method("startsWith", string_starts_with),
    method("endsWith", string_ends_with),
    method("split", string_split),
    method("trim", string_trim),
    method("trimStart", string_trim_start),
    method("trimEnd", string_trim_end),
    method("toUpperCase", string_upper),
    method("toLowerCase", string_lower),
    method("toLocaleUpperCase", string_upper),
    method("toLocaleLowerCase", string_lower),
    method("replace", string_replace),
    method("replaceAll", string_replace_all),
    method("repeat", string_repeat),
    method("padStart", string_pad_start),
    method("padEnd", string_pad_end),
    method("concat", string_concat),
    method("at", string_at),
    method("match", string_match),
    method("search", string_search),
    method("localeCompare", string_locale_compare),
    method("normalize", string_value_of),
    method("toString", string_value_of),
    method("valueOf", string_value_of),
];

/// `this` coerced to a string value.
fn this_str(rt: &mut Rt, args: &[Value]) -> PyResult<Gc<Str>> {
    let this = args[0];
    if this.is_none() || this.is_undefined() {
        return Err(type_error(rt, "String.prototype method called on null or undefined"));
    }
    let text = js_to_string(rt, this)?;
    Ok(Gc::<Str>::exact(text).expect("ToString returns a string"))
}

/// The UTF-16 units of `this`.
fn this_units(rt: &mut Rt, args: &[Value]) -> PyResult<Vec<u16>> {
    Ok(utf16_units(this_str(rt, args)?))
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

/// The last index `<= from` where `needle` occurs in `haystack`.
fn rfind_units(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    let last = (haystack.len() - needle.len()).min(from);
    (0..=last).rev().find(|&i| haystack[i..i + needle.len()] == *needle)
}

fn string_char_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let at = to_integer(rt, arg(args, 1))?;
    let slice = if at >= 0.0 && (at as usize) < units.len() { &units[at as usize..=at as usize] } else { &[][..] };
    from_utf16(rt, slice)
}

fn string_char_code_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let at = to_integer(rt, arg(args, 1))?;
    let index = at as usize;
    Ok(if at >= 0.0 && index < units.len() {
        int_value(i64::from(units[index]))
    } else {
        Value::from_f64(f64::NAN)
    })
}

fn string_code_point_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let at = to_integer(rt, arg(args, 1))?;
    if at < 0.0 {
        return Ok(Value::UNDEFINED);
    }
    let at = at as usize;
    let Some(&high) = units.get(at) else { return Ok(Value::UNDEFINED) };
    if (0xD800..0xDC00).contains(&high)
        && let Some(&low) = units.get(at + 1)
        && (0xDC00..0xE000).contains(&low)
    {
        let cp = 0x1_0000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
        return Ok(int_value(i64::from(cp)));
    }
    Ok(int_value(i64::from(high)))
}

fn string_slice(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let start = relative(rt, arg(args, 1), units.len(), 0)?;
    let end = relative(rt, arg(args, 2), units.len(), units.len())?;
    from_utf16(rt, units.get(start..end.max(start)).unwrap_or(&[]))
}

fn string_substring(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let a = clamped(rt, arg(args, 1), units.len(), 0)?;
    let b = clamped(rt, arg(args, 2), units.len(), units.len())?;
    from_utf16(rt, &units[a.min(b)..a.max(b)])
}

fn string_substr(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let start = relative(rt, arg(args, 1), units.len(), 0)?;
    let count = clamped(rt, arg(args, 2), units.len() - start, units.len() - start)?;
    from_utf16(rt, &units[start..start + count])
}

fn string_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let needle = units_of(rt, arg(args, 1))?;
    let from = clamped(rt, arg(args, 2), units.len(), 0)?;
    Ok(find_units(&units, &needle, from).map_or_else(|| int_value(-1), index_value))
}

fn string_last_index_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let needle = units_of(rt, arg(args, 1))?;
    let position = js_to_number(rt, arg(args, 2))?;
    let from = if position.is_nan() {
        units.len()
    } else {
        clamped(rt, arg(args, 2), units.len(), units.len())?
    };
    Ok(rfind_units(&units, &needle, from).map_or_else(|| int_value(-1), index_value))
}

fn string_includes(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    if is_regexp(rt, arg(args, 1)) {
        return Err(type_error(rt, "First argument to String.prototype.includes must not be a regular expression"));
    }
    let needle = units_of(rt, arg(args, 1))?;
    let from = clamped(rt, arg(args, 2), units.len(), 0)?;
    Ok(Value::from_bool(find_units(&units, &needle, from).is_some()))
}

fn string_starts_with(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let needle = units_of(rt, arg(args, 1))?;
    let from = clamped(rt, arg(args, 2), units.len(), 0)?;
    Ok(Value::from_bool(units[from..].starts_with(&needle)))
}

fn string_ends_with(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let needle = units_of(rt, arg(args, 1))?;
    let end = clamped(rt, arg(args, 2), units.len(), units.len())?;
    Ok(Value::from_bool(units[..end].ends_with(&needle)))
}

fn string_split(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = this_str(rt, args)?;
    let separator = arg(args, 1);
    let limit = if arg(args, 2).is_undefined() {
        usize::MAX
    } else {
        usize::try_from(super::js_to_uint32(rt, args[2])?).unwrap_or(usize::MAX)
    };
    if is_regexp(rt, separator) {
        let this = this.value(rt);
        let parts = regexp_split(rt, separator, this)?;
        if let Some(parts) = Gc::<List>::exact(parts) && list::len(parts) > limit {
            list::truncate(parts, limit);
        }
        return Ok(parts);
    }
    let units = utf16_units(this);
    let out = list::with_capacity(rt, 0)?;
    if limit == 0 {
        return Ok(out.value(rt));
    }
    if separator.is_undefined() {
        let whole = this.value(rt);
        list::append(rt, out, whole)?;
        return Ok(out.value(rt));
    }
    let needle = units_of(rt, separator)?;
    if needle.is_empty() {
        for unit in units.iter().take(limit) {
            let piece = from_utf16(rt, core::slice::from_ref(unit))?;
            list::append(rt, out, piece)?;
        }
        return Ok(out.value(rt));
    }
    let mut start = 0;
    while let Some(found) = find_units(&units, &needle, start) {
        let piece = from_utf16(rt, &units[start..found])?;
        list::append(rt, out, piece)?;
        if list::len(out) >= limit {
            return Ok(out.value(rt));
        }
        start = found + needle.len();
    }
    let piece = from_utf16(rt, &units[start..])?;
    list::append(rt, out, piece)?;
    Ok(out.value(rt))
}

/// Whether a UTF-16 unit is JS whitespace.
fn unit_is_space(unit: u16) -> bool {
    char::from_u32(u32::from(unit)).is_some_and(is_js_space)
}

/// Trims `this` at the start and/or end.
fn trim(rt: &mut Rt, args: &[Value], start: bool, end: bool) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let mut lo = 0;
    let mut hi = units.len();
    if start {
        while lo < hi && unit_is_space(units[lo]) {
            lo += 1;
        }
    }
    if end {
        while hi > lo && unit_is_space(units[hi - 1]) {
            hi -= 1;
        }
    }
    from_utf16(rt, &units[lo..hi])
}

fn string_trim(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, args, true, true)
}

fn string_trim_start(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, args, true, false)
}

fn string_trim_end(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, args, false, true)
}

/// Maps every code point through a case conversion (lone surrogates pass through).
fn change_case(rt: &mut Rt, args: &[Value], upper: bool) -> PyResult<Value> {
    let this = this_str(rt, args)?;
    let mut points = Vec::with_capacity(string::len(this));
    for cp in string::code_points(this) {
        match char::from_u32(cp) {
            Some(c) if upper => points.extend(c.to_uppercase().map(u32::from)),
            Some(c) => points.extend(c.to_lowercase().map(u32::from)),
            None => points.push(cp),
        }
    }
    string::from_code_points(rt, &points)
}

fn string_upper(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    change_case(rt, args, true)
}

fn string_lower(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    change_case(rt, args, false)
}

/// Expands a JS replacement template (`$$`, `$&`, `` $` ``, `$'`) for a string match.
fn expand_template(template: &[u16], subject: &[u16], at: usize, matched: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(template.len());
    let mut index = 0;
    while index < template.len() {
        let unit = template[index];
        if unit == u16::from(b'$') && index + 1 < template.len() {
            let next = template[index + 1];
            match u8::try_from(next).unwrap_or(0) {
                b'$' => out.push(u16::from(b'$')),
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
    out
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
    let units = utf16_units(this);
    let needle = units_of(rt, pattern)?;
    let functional = is_callable(rt, replacement);
    let template = if functional { Vec::new() } else { units_of(rt, replacement)? };
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut start = 0;
    let mut search = 0;
    while let Some(found) = find_units(&units, &needle, search) {
        out.extend_from_slice(&units[start..found]);
        if functional {
            let matched = from_utf16(rt, &needle)?;
            let subject = this.value(rt);
            let result = call::call(rt, replacement, &[matched, index_value(found), subject], Value::NONE)?;
            out.extend(units_of(rt, result)?);
        } else {
            out.extend(expand_template(&template, &units, found, needle.len()));
        }
        start = found + needle.len();
        search = if needle.is_empty() { found + 1 } else { start };
        if !all || search > units.len() {
            break;
        }
    }
    out.extend_from_slice(&units[start.min(units.len())..]);
    from_utf16(rt, &out)
}

fn string_replace(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    replace_string(rt, args, false)
}

fn string_replace_all(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    replace_string(rt, args, true)
}

fn string_repeat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let count = to_integer(rt, arg(args, 1))?;
    if count < 0.0 || count.is_infinite() {
        return Err(range_error(rt, format_args!("Invalid count value: {}", number_to_text(count))));
    }
    let count = count as usize;
    if units.len().saturating_mul(count) > 1 << 29 {
        return Err(range_error(rt, "Invalid string length"));
    }
    from_utf16(rt, &units.repeat(count))
}

/// `padStart`/`padEnd`.
fn pad(rt: &mut Rt, args: &[Value], at_start: bool) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let target = to_integer(rt, arg(args, 1))?;
    let filler = if arg(args, 2).is_undefined() { vec![u16::from(b' ')] } else { units_of(rt, args[2])? };
    let current = units.len() as f64;
    if target <= current || filler.is_empty() {
        return from_utf16(rt, &units);
    }
    let missing = (target as usize) - units.len();
    let padding: Vec<u16> = filler.iter().copied().cycle().take(missing).collect();
    let joined = if at_start { [padding, units].concat() } else { [units, padding].concat() };
    from_utf16(rt, &joined)
}

fn string_pad_start(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    pad(rt, args, true)
}

fn string_pad_end(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    pad(rt, args, false)
}

fn string_concat(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut units = this_units(rt, args)?;
    for &value in &args[1..] {
        units.extend(units_of(rt, value)?);
    }
    from_utf16(rt, &units)
}

fn string_at(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let n = to_integer(rt, arg(args, 1))?;
    let at = if n < 0.0 { units.len() as f64 + n } else { n };
    let index = at as usize;
    if at < 0.0 || index >= units.len() {
        return Ok(Value::UNDEFINED);
    }
    from_utf16(rt, &units[index..=index])
}

fn string_match(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = this_str(rt, args)?.value(rt);
    regexp_match(rt, arg(args, 1), this)
}

fn string_search(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = this_str(rt, args)?.value(rt);
    regexp_search(rt, arg(args, 1), this)
}

fn string_locale_compare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = this_units(rt, args)?;
    let other = units_of(rt, arg(args, 1))?;
    Ok(int_value(match units.cmp(&other) {
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Greater => 1,
    }))
}

fn string_value_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(this_str(rt, args)?.value(rt))
}

// ---------------------------------------------------------------------------------------
// Object.prototype.
// ---------------------------------------------------------------------------------------

static OBJECT_METHODS: &[MethodDef] = &[
    method("hasOwnProperty", object_has_own_property),
    method("isPrototypeOf", object_is_prototype_of),
    method("propertyIsEnumerable", object_has_own_property),
    method("toString", object_to_string),
    method("toLocaleString", object_to_string),
    method("valueOf", object_value_of),
];

/// Whether `obj` has the own property `key`.
pub fn has_own(rt: &mut Rt, obj: Value, key: Value) -> PyResult<bool> {
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let text = js_to_string(rt, key)?;
        return Ok(dict::lookup(rt, storage, text)?.is_some());
    }
    if let Some(items) = Gc::<List>::downcast(obj) {
        return Ok(super::ops_helpers::array_index(rt, key)?.is_some_and(|i| i < list::len(items)));
    }
    let keys = super::own_keys(rt, obj)?;
    let text = js_to_string(rt, key)?;
    Ok((0..list::len(keys)).any(|i| js_strict_eq(item(keys, i), text)))
}

fn object_has_own_property(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(has_own(rt, args[0], arg(args, 1))?))
}

fn object_is_prototype_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut current = super::proto_dict_proto(rt, arg(args, 1));
    for _ in 0..10_000 {
        if current == args[0] {
            return Ok(Value::TRUE);
        }
        if !super::is_proto_dict(rt, current) {
            break;
        }
        current = super::proto_dict_proto(rt, current);
    }
    Ok(Value::FALSE)
}

fn object_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = args[0];
    let tag = if this.is_undefined() {
        "Undefined"
    } else if this.is_none() {
        "Null"
    } else if this.is_list() {
        "Array"
    } else if this.is_str() {
        "String"
    } else if this.is_int() || this.is_float() {
        "Number"
    } else if this.is_bool() {
        "Boolean"
    } else if is_callable(rt, this) {
        "Function"
    } else {
        "Object"
    };
    new_str(rt, &format!("[object {tag}]"))
}

const fn object_value_of(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(args[0])
}

// ---------------------------------------------------------------------------------------
// Number.prototype.
// ---------------------------------------------------------------------------------------

static NUMBER_METHODS: &[MethodDef] = &[
    method("toFixed", number_to_fixed),
    method("toString", number_to_string),
    method("toLocaleString", number_to_string),
    method("toPrecision", number_to_precision),
    method("toExponential", number_to_exponential),
    method("valueOf", number_value_of),
];

/// `this` as a double.
fn this_number(rt: &mut Rt, args: &[Value]) -> PyResult<f64> {
    let this = args[0];
    if !(this.is_int() || this.is_float() || this.is_bigint()) {
        return Err(type_error(rt, "Number.prototype method called on a non-number"));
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

/// `Number.prototype.toFixed` as text (ties round away from zero, as JS does).
pub fn fixed_text(x: f64, places: usize) -> String {
    if !x.is_finite() || x.abs() >= 1e21 {
        return number_to_text(x);
    }
    let sign = if x < 0.0 && x != 0.0 { "-" } else { "" };
    let magnitude = x.abs();
    let scale = 10_f64.powi(i32::try_from(places).unwrap_or(0));
    let scaled = magnitude * scale;
    if scaled < 9.0e15 && scaled.fract() == 0.5 {
        let n = (scaled + 0.5) as u64;
        let mut text = n.to_string();
        if places > 0 {
            if text.len() <= places {
                text = format!("{}{text}", "0".repeat(places + 1 - text.len()));
            }
            text.insert(text.len() - places, '.');
        }
        return format!("{sign}{text}");
    }
    format!("{sign}{magnitude:.places$}")
}

fn number_to_fixed(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    let places = digits(rt, arg(args, 1), 0.0, "toFixed() digits")?;
    new_str(rt, &fixed_text(x, places))
}

/// Exponential notation with JS's `e+N`/`e-N` exponent.
fn exponential_text(x: f64, places: Option<usize>) -> String {
    let text = match places {
        Some(p) => format!("{x:.p$e}"),
        None => format!("{x:e}"),
    };
    match text.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => format!("{mantissa}e+{exponent}"),
        _ => text,
    }
}

fn number_to_exponential(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    if !x.is_finite() {
        return new_str(rt, &number_to_text(x));
    }
    let places = if arg(args, 1).is_undefined() { None } else { Some(digits(rt, args[1], 0.0, "toExponential()")?) };
    new_str(rt, &exponential_text(x, places))
}

fn number_to_precision(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    if arg(args, 1).is_undefined() || !x.is_finite() {
        return new_str(rt, &number_to_text(x));
    }
    let precision = digits(rt, args[1], 1.0, "toPrecision()")?;
    if x == 0.0 {
        let text = if precision > 1 { format!("0.{}", "0".repeat(precision - 1)) } else { "0".into() };
        return new_str(rt, &text);
    }
    let probe = format!("{:.*e}", precision - 1, x);
    let exponent: i64 = probe.split_once('e').and_then(|(_, e)| e.parse().ok()).unwrap_or(0);
    let p = i64::try_from(precision).unwrap_or(100);
    let text = if exponent < -6 || exponent >= p {
        exponential_text(x, Some(precision - 1))
    } else {
        let places = usize::try_from(p - 1 - exponent).unwrap_or(0);
        fixed_text(x, places)
    };
    new_str(rt, &text)
}

/// `Number.prototype.toString(radix)` for radixes other than 10.
pub fn radix_text(x: f64, radix: u32) -> String {
    if !x.is_finite() || x == 0.0 {
        return number_to_text(x);
    }
    let digit = |d: u32| char::from_digit(d, radix).unwrap_or('0');
    let negative = x < 0.0;
    let magnitude = x.abs();
    let mut integer = magnitude.trunc();
    let mut fraction = magnitude - integer;
    let mut int_digits = Vec::new();
    let base = f64::from(radix);
    loop {
        let d = (integer % base) as u32;
        int_digits.push(digit(d));
        integer = (integer / base).trunc();
        if integer < 1.0 {
            break;
        }
    }
    let mut text: String = if negative { "-".into() } else { String::new() };
    text.extend(int_digits.iter().rev());
    if fraction > 0.0 {
        text.push('.');
        let mut count = 0;
        while fraction > 0.0 && count < 52 {
            fraction *= base;
            let d = fraction.trunc() as u32;
            text.push(digit(d));
            fraction -= f64::from(d);
            count += 1;
        }
    }
    text
}

fn number_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    let radix = if arg(args, 1).is_undefined() { 10.0 } else { to_integer(rt, args[1])? };
    if !(2.0..=36.0).contains(&radix) {
        return Err(range_error(rt, "toString() radix must be between 2 and 36"));
    }
    let radix = radix as u32;
    if radix == 10 {
        return js_to_string(rt, args[0]);
    }
    new_str(rt, &radix_text(x, radix))
}

fn number_value_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let x = this_number(rt, args)?;
    Ok(if args[0].is_bigint() { number_value(x) } else { args[0] })
}

// ---------------------------------------------------------------------------------------
// Function.prototype.
// ---------------------------------------------------------------------------------------

static FUNCTION_METHODS: &[MethodDef] = &[
    method("call", function_call),
    method("apply", function_apply),
    method("bind", function_bind),
    method("toString", function_to_string),
];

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
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    call_this(rt, target, arg(args, 1), rest)
}

/// The items of an array-like `apply` argument list, as a rooted tuple.
fn argument_tuple(rt: &mut Rt, list_value: Value) -> PyResult<Gc<Tuple>> {
    if list_value.is_none() || list_value.is_undefined() {
        let empty = tuple::from_slice(rt, &[])?;
        return Ok(Gc::<Tuple>::downcast(empty).expect("fresh tuple"));
    }
    if let Some(items) = Gc::<List>::downcast(list_value) {
        return snapshot(rt, items);
    }
    if let Some(items) = Gc::<Tuple>::downcast(list_value) {
        return Ok(items);
    }
    let value = objects::typeops::sequence_tuple(rt, list_value)?;
    Gc::<Tuple>::downcast(value).ok_or_else(|| type_error(rt, "CreateListFromArrayLike called on non-object"))
}

fn function_apply(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = this_function(rt, args)?;
    let values = argument_tuple(rt, arg(args, 2))?;
    call_this(rt, target, arg(args, 1), tuple::as_slice(&values))
}

fn function_bind(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let target = this_function(rt, args)?;
    let mut state = Vec::with_capacity(args.len().max(2));
    state.push(target);
    state.push(arg(args, 1));
    if args.len() > 2 {
        state.extend_from_slice(&args[2..]);
    }
    let state = tuple::from_slice(rt, &state)?;
    descr::new_native_function(rt, &BOUND_CALL, state)
}

fn bound_call(rt: &mut Rt, state: Value, args: &[Value]) -> PyResult<Value> {
    let state = Gc::<Tuple>::downcast(state).expect("bind state tuple");
    let saved = tuple::as_slice(&state);
    let (target, this) = (saved[0], saved[1]);
    if saved.len() == 2 {
        return call_this(rt, target, this, args);
    }
    let mut combined = saved[2..].to_vec();
    combined.extend_from_slice(args);
    let combined = tuple::from_slice(rt, &combined)?;
    let combined = Gc::<Tuple>::downcast(combined).expect("fresh tuple");
    call_this(rt, target, this, tuple::as_slice(&combined))
}

fn function_to_string(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    function_text(rt, args[0])
}

static GENERATOR_METHODS: &[MethodDef] = &[
    method("next", generator_next),
    method("return", generator_return),
    method("throw", generator_throw),
];

/// Builds a JS `{ value, done }` iterator-result dict.
fn iter_result(rt: &mut Rt, value: Value, done: bool) -> PyResult<Value> {
    let result = dict::new(rt)?;
    let storage = Gc::<Dict>::exact(result).expect("fresh dict");
    put(rt, storage, "value", value)?;
    put(rt, storage, "done", Value::from_bool(done))?;
    Ok(result)
}

fn generator_next(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(generator) = crate::generator::AnyGen::downcast(args[0]) else {
        return Err(type_error(
            rt,
            "Generator.prototype.next called on non-generator",
        ));
    };
    let send_val = if generator.state() == crate::generator::GenState::Created {
        Value::NONE
    } else {
        arg(args, 1)
    };
    match crate::generator::send(vm_of(rt), generator, send_val)? {
        crate::generator::Sent::Yielded(v) => iter_result(rt, v, false),
        crate::generator::Sent::Returned(v) => iter_result(
            rt,
            if v.is_none() && generator.state() == crate::generator::GenState::Finished {
                Value::UNDEFINED
            } else {
                v
            },
            true,
        ),
    }
}

fn generator_return(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(generator) = crate::generator::AnyGen::downcast(args[0]) else {
        return Err(type_error(
            rt,
            "Generator.prototype.return called on non-generator",
        ));
    };
    let value = arg(args, 1);
    crate::generator::close(vm_of(rt), generator)?;
    iter_result(rt, value, true)
}

fn generator_throw(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(generator) = crate::generator::AnyGen::downcast(args[0]) else {
        return Err(type_error(
            rt,
            "Generator.prototype.throw called on non-generator",
        ));
    };
    let exc = super::wrap_thrown_value(rt, arg(args, 1))?;
    match crate::generator::throw_args(vm_of(rt), generator, &[exc])? {
        crate::generator::Sent::Yielded(v) => iter_result(rt, v, false),
        crate::generator::Sent::Returned(v) => iter_result(rt, v, true),
    }
}

/// A tuple snapshot of a list's items (for `JSON` and regex replacers).
pub fn list_snapshot(rt: &mut Rt, items: Gc<List>) -> PyResult<Gc<Tuple>> {
    snapshot(rt, items)
}

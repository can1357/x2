//! Callback-free Array.prototype intrinsics. UNBOUND always means retry before any effect.

use abi::Value;
use objects::{Gc, Rt};
use objects::dict::{self, Dict};
use objects::list::{self, List};

use super::{JsLeaf, JS_ARRAY_PROTO_KEY, JS_OBJECT_PROTO_KEY, int_value, ops_helpers, properties, state_rt, vm_of};

/// Scan in iteration order. Comparing four candidates without intermediate branches lets
/// LLVM vectorize the common no-hit block; only resolve the lane when the block matches.
#[inline]
fn scan<const REV: bool>(values: &[Value], matches: impl Fn(Value) -> bool) -> Option<usize> {
    let mut lo = 0;
    let mut hi = values.len();
    while hi - lo >= 4 {
        let start = if REV { hi - 4 } else { lo };
        let block = &values[start..start + 4];
        let mask = u32::from(matches(block[0])) | u32::from(matches(block[1])) << 1
            | u32::from(matches(block[2])) << 2 | u32::from(matches(block[3])) << 3;
        if mask != 0 {
            let lane = if REV { 31 - mask.leading_zeros() } else { mask.trailing_zeros() };
            return Some(start + lane as usize);
        }
        if REV { hi = start; } else { lo += 4; }
    }
    if REV { (lo..hi).rev().find(|&i| matches(values[i])) } else { (lo..hi).find(|&i| matches(values[i])) }
}

/// `[lo, hi)` is normalized against the *captured* length; callers must recheck the
/// backing after observable fromIndex coercion. No guest equality or conversion runs.
pub(super) fn search_range<const REV: bool>(items: Gc<List>, needle: Value, lo: usize, hi: usize, includes: bool) -> Value {
    // SAFETY: own dense data only; no list changes or callbacks during this borrow.
    let values = &unsafe { list::items_slice(&items) }[lo..hi];
    let found = if needle.is_int() || needle.is_float() {
        let number = if needle.is_int() { needle.as_int() as f64 } else { needle.as_f64() };
        if number.is_nan() {
            includes.then(|| scan::<REV>(values, |v| v.is_float() && v.as_f64().is_nan())).flatten()
        } else if number == 0.0 {
            scan::<REV>(values, |v| v == int_value(0) || v.to_bits() << 1 == 0)
        } else {
            let float = Value::from_f64(number);
            let i = number as i64;
            let integer = if needle.is_int() { needle } else if i as f64 == number {
                Value::int(i).unwrap_or(float)
            } else { float };
            scan::<REV>(values, |v| (v == integer) | (v == float))
        }
    } else if !ops_helpers::is_primitive(needle) || needle.is_bool() || needle.is_none() || needle.is_undefined() {
        scan::<REV>(values, |v| v == needle)
    } else {
        // String contents and JS BigInt magnitudes need not share identity. Do not compare
        // three additional potentially long strings after finding a hit in this case.
        let equal = |&v: &Value| ops_helpers::js_strict_eq(v, needle);
        if REV { values.iter().rposition(equal) } else { values.iter().position(equal) }
    };
    if includes { Value::from_bool(found.is_some()) } else { int_value(found.map_or(-1, |i| (lo + i) as i64)) }
}

impl JsLeaf {
    /// A compiled search. MISSING distinguishes omitted from explicit undefined for lastIndexOf.
    pub fn dense_search(self, receiver: Value, needle: Value, from: Value) -> Value {
        let Some(items) = Gc::<List>::exact(receiver) else { return Value::UNBOUND };
        if items.header().aux() != 0 { return Value::UNBOUND; }
        let len = list::len(items);
        let reverse = self == Self::ArrayLastIndexOf;
        let n = if from == Value::MISSING { if reverse { i64::MAX } else { 0 } }
            else if from.is_int() { from.as_int() } else if from.is_undefined() { 0 }
            else if from.is_float() { from.as_f64() as i64 } else { return Value::UNBOUND };
        let index = if n < 0 { len as i64 + n } else { n };
        if reverse {
            let hi = index.saturating_add(1).clamp(0, len as i64) as usize;
            search_range::<true>(items, needle, 0, hi, false)
        } else {
            search_range::<false>(items, needle, index.clamp(0, len as i64) as usize, len, self == Self::ArrayIncludes)
        }
    }

    /// A dense shift/unshift. A list's items pointer is its GC buffer base (or its inline
    /// area), not an interior allocation pointer. Move one overlapping range, keeping the
    /// normal card barrier for references that crossed a card boundary.
    pub fn dense_front(self, rt: &mut Rt, receiver: Value, args: &[Value]) -> Value {
        let Some(items) = Gc::<List>::exact(receiver) else { return Value::UNBOUND };
        if items.header().aux() != 0 { return Value::UNBOUND; }
        if self == Self::ArrayShift { return list::pop_front(rt, items).unwrap_or(Value::UNDEFINED); }
        let len = list::len(items);
        if args.is_empty() { return int_value(len as i64); }
        if args.len() > list::capacity(items) - len || len + args.len() > u32::MAX as usize || !clean_front_chain(rt) {
            return Value::UNBOUND;
        }
        // Capacity and length already checked: no growth, allocation, callback or exception.
        list::replace_range_from_slice(rt, items, 0, 0, args).expect("reserved dense range");
        int_value((len + args.len()) as i64)
    }
}

/// `unshift` writes previously absent tail slots: a setter or non-writable indexed
/// prototype property must see that Set. Both ordinary prototype key versions pin the
/// absence proof, including an Array.prototype prototype override.
pub(super) fn clean_front_chain(rt: &mut Rt) -> bool {
    let Some(array) = Gc::<Dict>::exact(state_rt(rt, &JS_ARRAY_PROTO_KEY)) else { return false };
    let Some(object) = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY)) else { return false };
    let versions = (array.keys_version.get(), object.keys_version.get());
    if versions.0 != 0 && versions.1 != 0 && vm_of(rt).interpreter().js_front_chain.get() == versions { return true; }
    if properties::prototype_or_default(rt, array) != object.value(rt) { return false; }
    for proto in [array, object] {
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(proto, &mut cursor) {
            if ops_helpers::canonical_index(key).is_some() { return false; }
        }
    }
    let versions = (dict::keys_version(rt, array), dict::keys_version(rt, object));
    vm_of(rt).interpreter().js_front_chain.set(versions);
    true
}

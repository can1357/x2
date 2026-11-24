//! `Bun.deepEquals`: compare data directly in VM storage. No guest code runs while that
//! storage is borrowed. When an operation needs the JS object model (e.g. a proxy trap),
//! restart the comparison with the shared semantic comparator, before running any callbacks.

mod binary;
mod records;

use abi::Value;
use objects::list::{self, List};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, attribute, call};

use super::{arg, collections, date, library, name, ops_helpers, properties, regexp, state_rt, symbols, type_error, vm_of};
use crate::registry::StateKey;

/// Both the `bun` export and the `Bun` global expose this native.
pub(super) const METHOD: MethodDef = MethodDef::method(
    "deepEquals",
    NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: deep_equals },
).with_js_length(2);

static SLOW_EQUALS: StateKey = StateKey::new("js.deepEquals.slow");

const MAX_NATIVE_DEPTH: usize = 64;

/// The callback-free part of `Bun.deepEquals`, also used by compiled traces before any
/// guest code has run. `None` replays the call in the VM with its semantic path enabled.
pub fn try_deep_equals(rt: &Rt, a: Value, b: Value, strict: Value) -> Option<bool> {
    compare(rt, a, b, strict == Value::TRUE, &Path::Guest(&[]), 0)
}

/// A getter or a proxy in a parent must not switch its plain children to different
/// equality rules. Resume native comparison with the semantic walk's active ancestor
/// pairs; a back-edge through the guest/native boundary is still a cycle.
pub(super) fn with_stack(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let result = Gc::<List>::exact(args[3]).and_then(|stack| {
        // SAFETY: native traversal only reads list storage; it cannot run user code.
        let path = Path::Guest(unsafe { list::items_slice(&stack) });
        compare(rt, args[0], args[1], args[2] == Value::TRUE, &path, 0)
    });
    Ok(result.map_or(Value::UNDEFINED, Value::from_bool))
}

fn deep_equals(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let &[a, b, ..] = args else { return Err(type_error(rt, "Expected 2 values to compare")) };
    let strict = arg(args, 2);
    if let Some(equal) = try_deep_equals(rt, a, b, strict) {
        return Ok(Value::from_bool(equal));
    }
    let mut slow = state_rt(rt, &SLOW_EQUALS);
    if slow.is_unbound() {
        let module = library::load(vm_of(rt), "internal:bun/equals")?;
        let key = name(rt, "deepEqualsSlow")?;
        slow = attribute::getattr(rt, module, key)?;
        vm_of(rt).set_state(&SLOW_EQUALS, slow);
    }
    call::call(rt, slow, &[a, b, Value::from_bool(strict == Value::TRUE)], Value::NONE)
}

/// Active ancestors, not a global visited set: sibling references may be shared on just
/// one side. The guest comparator handles deeper inputs without unbounded Rust recursion.
enum Path<'a> {
    Guest(&'a [Value]),
    Pair(Value, Value, &'a Path<'a>),
}

fn compare(rt: &Rt, a: Value, b: Value, strict: bool, path: &Path, depth: usize) -> Option<bool> {
    if a == b {
        return Some(true);
    }
    if ops_helpers::is_primitive(a) || ops_helpers::is_primitive(b) {
        return Some(properties::same_value(a, b));
    }
    if symbols::is_symbol_value(a) || symbols::is_symbol_value(b) {
        return Some(false);
    }
    let mut tail = path;
    while let Path::Pair(x, y, parent) = tail {
        if a == *x || b == *y {
            return Some(a == *x && b == *y);
        }
        tail = parent;
    }
    if let Path::Guest(pairs) = tail {
        for &pair in *pairs {
            let pair = Gc::<List>::exact(pair)?;
            let (x, y) = (list::item_at(pair, 0)?, list::item_at(pair, 1)?);
            if a == x || b == y {
                return Some(a == x && b == y);
            }
        }
    }
    if depth == MAX_NATIVE_DEPTH {
        return None;
    }
    let pair = Path::Pair(a, b, path);
    let child = |x, y| compare(rt, x, y, strict, &pair, depth + 1);
    if let (Some(x), Some(y)) = (Gc::<List>::exact(a), Gc::<List>::exact(b)) {
        arrays(x, y, strict, child)
    } else if a.is_dict() && b.is_dict() {
        records::compare(rt, a, b, strict, child)
    } else if a.is_obj() && b.is_obj() {
        if let Some(equal) = binary::compare(rt, a, b, strict) {
            return Some(equal);
        }
        if date::is_date(rt, a) && date::is_date(rt, b) {
            return Some(date::time_value(rt, a) == date::time_value(rt, b));
        }
        regexp::deep_equal(rt, a, b)
            .or_else(|| collections::deep_equal(rt, a, b, child))
    } else {
        None
    }
}

fn arrays(a: Gc<List>, b: Gc<List>, strict: bool, mut child: impl FnMut(Value, Value) -> Option<bool>) -> Option<bool> {
    // Expandos include symbol properties and indexed accessors; neither is a plain slot.
    if list::js_properties(a).is_some() || list::js_properties(b).is_some() {
        return None;
    }
    if strict && list::len(a) != list::len(b) {
        return Some(false);
    }
    // SAFETY: the entire speculative traversal is read-only and cannot run guest code.
    let (left, right) = unsafe { (list::items_slice(&a), list::items_slice(&b)) };
    let check_holes = strict && (list::has_holes(a) || list::has_holes(b));
    for (i, (&x, &y)) in left.iter().zip(right).enumerate() {
        if check_holes && list::has_own_index(a, i) != list::has_own_index(b, i) {
            return Some(false);
        }
        if x != y && !child(x, y)? {
            return Some(false);
        }
    }
    // A hole stores undefined. Loose mode also equates a trailing undefined with absence.
    let end = left.len().min(right.len());
    Some(left[end..].iter().chain(&right[end..]).all(|v| v.is_undefined()))
}

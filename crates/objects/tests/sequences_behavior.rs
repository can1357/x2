//! Sequence behavior and callback reentrancy against the pinned CPython oracle.
mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::compare::{self, RichOp};
use objects::container;
use objects::descr;
use objects::dict::{self, Dict};
use objects::hashing;
use objects::int;
use objects::list::{self, List};
use objects::range::{self, Range};
use objects::slice;
use objects::string;
use objects::tuple::{self, Tuple};
use objects::typeops;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt};

const fn integer(value: i64) -> Value {
    Value::int(value).expect("small test integer")
}
fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let callable = attribute::getattr(rt, this, name)?;
    call::call(rt, callable, args, Value::NONE)
}
fn repr_text(rt: &mut Rt, value: Value) -> String {
    support::text(objects::repr::repr(rt, value).expect("repr"))
}

#[test]
fn native_list_insert_clamps_negative_and_positive_boundaries() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (index, expected) in [
        (isize::MIN, "[9, 1, 2, 3]"),
        (-5, "[9, 1, 2, 3]"),
        (-3, "[9, 1, 2, 3]"),
        (-1, "[1, 2, 9, 3]"),
        (0, "[9, 1, 2, 3]"),
        (1, "[1, 9, 2, 3]"),
        (3, "[1, 2, 3, 9]"),
        (isize::MAX, "[1, 2, 3, 9]"),
    ] {
        let value = list::from_slice(rt, &[integer(1), integer(2), integer(3)]).expect("list");
        let list = Gc::<List>::downcast(value).expect("list");
        list::insert(rt, list, index, integer(9)).expect("insert");
        assert_eq!(repr_text(rt, value), expected);
    }
    for index in [isize::MIN, -1, 0, isize::MAX] {
        let value = list::from_slice(rt, &[]).expect("empty list");
        let list = Gc::<List>::downcast(value).expect("list");
        list::insert(rt, list, index, integer(9)).expect("insert into empty");
        assert_eq!(repr_text(rt, value), "[9]");
    }
    let value = list::from_slice(rt, &[integer(1), integer(3)]).expect("list");
    assert_eq!(
        method(rt, value, "insert", &[integer(-1), integer(2)]).expect("insert method"),
        Value::NONE
    );
    assert_eq!(repr_text(rt, value), "[1, 2, 3]");
    runtime.verify_heap();
}

#[test]
fn extended_slices_assignment_deletion_and_aliasing() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(
        rt,
        &[integer(0), integer(1), integer(2), integer(3), integer(4)],
    )
    .expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    let key = slice::new(rt, Value::NONE, Value::NONE, integer(-2)).expect("slice");
    let selected = list::getitem(rt, list, key).expect("slice get");
    assert_eq!(repr_text(rt, selected), "[4, 2, 0]");
    let replacement = tuple::from_slice(rt, &[integer(8), integer(9), integer(10)]).expect("tuple");
    list::setitem(rt, list, key, replacement).expect("extended assignment");
    assert_eq!(repr_text(rt, value), "[10, 1, 9, 3, 8]");
    let empty = rt.shared().consts.empty_tuple;
    let _ = list::setitem(rt, list, key, empty).expect_err("mismatch");
    assert_eq!(
        support::describe_pending(rt),
        "ValueError: attempt to assign sequence of size 0 to extended slice of size 3"
    );
    rt.clear_exception();
    list::delitem(rt, list, key).expect("extended delete");
    assert_eq!(repr_text(rt, value), "[1, 3]");
    let whole = slice::new(rt, Value::NONE, Value::NONE, Value::NONE).expect("slice");
    list::setitem(rt, list, whole, value).expect("self assignment");
    list::extend(rt, list, value).expect("self extension");
    assert_eq!(repr_text(rt, value), "[1, 3, 1, 3]");
    runtime.verify_heap();
}

#[test]
fn js_holes_survive_python_tail_moves_and_become_present_on_writes() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(rt, &[Value::UNDEFINED]).unwrap();
    let list = Gc::<List>::exact(value).unwrap();
    let override_value = string::from_str(rt, "iterator property").unwrap();
    list::set_js_properties(rt, list, Some(override_value)).unwrap();
    assert!(!list::has_holes(list), "an override alone isn't sparse");
    list::resize_js(rt, list, 135).unwrap();
    let mut expected = vec![None; 135];
    expected[0] = Some(Value::UNDEFINED);
    rt.collect();
    let young = string::from_str(rt, "old sparse array, young value").unwrap();
    list::setitem(rt, list, integer(64), young).unwrap();
    expected[64] = Some(young);
    list::insert(rt, list, 1, Value::UNDEFINED).unwrap();
    expected.insert(1, Some(Value::UNDEFINED));
    list::reverse_range(rt, list, 0, 136);
    expected.reverse();
    list::replace_range_from_slice(rt, list, 3, 71, &[Value::TRUE]).unwrap();
    expected.splice(3..71, [Some(Value::TRUE)]);
    let selection = slice::new(rt, integer(1), Value::NONE, integer(3)).unwrap();
    list::delitem(rt, list, selection).unwrap();
    let mut index = 0;
    expected.retain(|_| {
        index += 1;
        index % 3 != 2
    });
    rt.heap_mut().collect_young();
    assert_eq!(list::len(list), expected.len());
    for (i, item) in expected.into_iter().enumerate() {
        assert_eq!(list::has_own_index(list, i), item.is_some(), "presence {i}");
        assert_eq!(list::item_at(list, i), Some(item.unwrap_or(Value::UNDEFINED)));
    }
    list::truncate(list, 0);
    assert!(!list::has_holes(list));
    list::append(rt, list, Value::UNDEFINED).unwrap();
    assert!(list::has_own_index(list, 0));
    list::delete_js_index(rt, list, 0).unwrap();
    assert!(!list::has_own_index(list, 0));
    list::setitem(rt, list, integer(0), Value::UNDEFINED).unwrap();
    assert!(!list::has_holes(list));
    method(rt, value, "clear", &[]).unwrap();
    rt.collect();
    assert_eq!(list::js_properties(list), Some(override_value));
    list::set_js_properties(rt, list, None).unwrap();
    assert_eq!(list::js_properties(list), None);
    runtime.verify_heap();
}

#[test]
fn extending_an_old_list_with_immediates_keeps_it_clean() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let keep = list::from_slice(rt, &[]).expect("heap item in the unchanged prefix");
    let target = list::from_slice(rt, &[keep, Value::NONE, Value::NONE]).expect("list");
    let target = Gc::<List>::exact(target).expect("exact list");
    for _ in 0..2 {
        list::delitem(rt, target, integer(-1)).expect("leave spare capacity");
    }
    let ints = list::from_slice(rt, &[integer(7)]).expect("list suffix");
    let floats = tuple::from_slice(rt, &[Value::from_f64(1.5)]).expect("tuple suffix");
    rt.collect();

    for suffix in [ints, floats] {
        list::extend(rt, target, suffix).expect("extend without growing storage");
        assert!(target.header().flags().contains(abi::GcFlags::WATCH));
    }
    assert_eq!(list::item_at(target, 2), Some(Value::from_f64(1.5)));
}

#[test]
fn minor_collection_keeps_a_young_item_moved_off_its_dirty_card() {
    #[inline(never)]
    fn place_item(rt: &mut Rt, list: Gc<List>, rhs: Gc<List>) {
        let child = list::from_slice(rt, &[integer(42)]).expect("child");
        list::setitem(rt, rhs, integer(0), child).expect("prepare replacement");
        let replacement = rhs.value(rt);
        list::set_slice(
            rt,
            list,
            integer(3840),
            Value::NONE,
            integer(-2048),
            replacement,
        )
        .expect("strided assignment");
        list::setitem(rt, rhs, integer(0), Value::NONE).expect("release source reference");
    }

    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let slots = vec![Value::NONE; 4096];
    let list = list::from_slice(rt, &slots).expect("list");
    let list = Gc::<List>::exact(list).expect("exact list");
    let rhs = list::from_slice(rt, &[Value::NONE; 2]).expect("replacement");
    let rhs = Gc::<List>::exact(rhs).expect("exact list");
    rt.collect();

    place_item(rt, list, rhs);
    rt.heap().verify().expect("strided store covered its slot");
    // Deleting an immediate moves the only reference across a card boundary.
    list::delitem(rt, list, integer(3839)).expect("shift tail left");
    rt.heap().verify().expect("shift covered the new slot");
    support::scrub_stack();
    rt.heap_mut().collect_young();
    runtime.verify_heap();
    let child = Gc::<List>::exact(list::item_at(list, 3839).expect("moved item")).expect("child");
    assert_eq!(list::item_at(child, 0), Some(integer(42)));
}

#[test]
fn huge_slice_indices_do_not_narrow_python_results() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let huge = int::from_str_radix(rt, "1267650600228229401496703205376", 10).expect("big int");
    let key = slice::new(rt, Value::NONE, Value::NONE, integer(-1)).expect("slice");
    let indices = method(rt, key, "indices", &[huge]).expect("indices");
    assert_eq!(
        repr_text(rt, indices),
        "(1267650600228229401496703205375, -1, -1)"
    );
    let zero = slice::new(rt, Value::NONE, Value::NONE, integer(0)).expect("slice");
    assert!(method(rt, zero, "indices", &[integer(2)]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "ValueError: slice step cannot be zero"
    );
    rt.clear_exception();
}

#[test]
fn tuple_slice_preserves_elements_across_allocations_and_collection() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let child = string::from_str(rt, "tuple-view-😀").expect("string");
    let value = tuple::from_slice(rt, &[child, Value::TRUE, integer(7)]).expect("tuple");
    let tuple = Gc::<Tuple>::downcast(value).expect("tuple");
    let items = tuple::as_slice(&tuple);
    rt.collect();
    let unrelated = string::from_str(rt, "unrelated allocation").expect("string");
    assert_eq!(support::text(unrelated), "unrelated allocation");
    assert_eq!(items, &[child, Value::TRUE, integer(7)]);
    assert_eq!(support::text(items[0]), "tuple-view-😀");
    let empty = Gc::<Tuple>::downcast(rt.shared().consts.empty_tuple).expect("empty tuple");
    assert!(tuple::as_slice(&empty).is_empty());
    runtime.verify_heap();
}

#[test]
fn construction_private_tuples_start_with_none_and_support_cyclic_loading() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let empty = tuple::new_uninitialized(rt, 0).expect("empty tuple");
    assert_eq!(empty.value(rt), rt.shared().consts.empty_tuple);
    let tuple = tuple::new_uninitialized(rt, 2).expect("construction storage");
    assert_eq!(tuple::item(tuple, 0), Value::NONE);
    assert_eq!(tuple::item(tuple, 1), Value::NONE);
    let tuple_value = tuple.value(rt);
    let cycle = list::from_slice(rt, &[tuple_value]).expect("cyclic list");
    let text = string::from_str(rt, "loaded child").expect("child");
    // SAFETY: only this constructor sees tuple storage, with no element borrows or hashing.
    unsafe {
        tuple::set_initial_item(rt, tuple, 0, cycle);
        tuple::set_initial_item(rt, tuple, 1, text);
    }
    rt.collect();
    assert_eq!(support::text(tuple::item(tuple, 1)), "loaded child");
    let list = Gc::<List>::downcast(tuple::item(tuple, 0)).expect("list child");
    assert_eq!(list::item_at(list, 0), Some(tuple.value(rt)));
    runtime.verify_heap();
}

#[test]
fn tuple_hash_numeric_equivalence_and_singleton_reuse() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let a = tuple::from_slice(rt, &[integer(1), integer(2), integer(3)]).expect("tuple");
    let b = tuple::from_slice(rt, &[Value::TRUE, Value::from_f64(2.0), integer(3)]).expect("tuple");
    assert_eq!(hashing::hash(rt, a).expect("hash"), 529_344_067_295_497_451);
    assert_eq!(
        hashing::hash(rt, a).expect("hash"),
        hashing::hash(rt, b).expect("hash")
    );
    assert_eq!(
        tuple::from_slice(rt, &[]).expect("empty"),
        rt.shared().consts.empty_tuple
    );
    let slice = slice::new(rt, integer(1), integer(2), integer(3)).expect("slice");
    assert_eq!(
        hashing::hash(rt, slice).expect("slice hash"),
        -2_340_833_382_717_974_474
    );
    let a = Gc::<Tuple>::downcast(a).expect("tuple");
    assert_eq!(tuple::item(a, 1), integer(2));
}

#[test]
fn arbitrary_range_index_slice_equality_hash_and_reverse() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let huge = int::from_str_radix(rt, "1267650600228229401496703205376", 10).expect("big int");
    let value = range::new(rt, integer(0), huge, integer(2)).expect("range");
    let range = Gc::<Range>::downcast(value).expect("range");
    let last = range::getitem(rt, range, integer(-1)).expect("last");
    assert_eq!(int::decimal_text(last), "1267650600228229401496703205374");
    assert!(container::len(rt, value).is_err());
    assert!(rt.pending_matches(Exc::OverflowError));
    rt.clear_exception();
    let key = slice::new(rt, integer(1), integer(7), integer(2)).expect("slice");
    let selected = range::getitem(rt, range, key).expect("range slice");
    assert_eq!(repr_text(rt, selected), "range(2, 14, 4)");
    let same = range::new(rt, integer(2), integer(13), integer(4)).expect("range");
    assert!(compare::eq(rt, selected, same).expect("range equality"));
    assert_eq!(
        hashing::hash(rt, selected).expect("hash"),
        hashing::hash(rt, same).expect("hash")
    );
    assert!(range::contains(rt, range, Value::from_f64(2.0)).expect("nonint containment"));
    let reversed = method(rt, selected, "__reversed__", &[]).expect("reverse iterator");
    assert_eq!(
        container::next(rt, reversed).expect("next"),
        Some(integer(10))
    );
    assert_eq!(
        container::next(rt, reversed).expect("next"),
        Some(integer(6))
    );
    assert_eq!(
        container::next(rt, reversed).expect("next"),
        Some(integer(2))
    );
    assert_eq!(container::next(rt, reversed).expect("end"), None);
    runtime.verify_heap();
}

#[test]
fn iterators_observe_growth_shrink_and_permanent_exhaustion() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(rt, &[integer(0), integer(1)]).expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    let iterator = list::iter(rt, list).expect("iterator");
    assert_eq!(
        container::next(rt, iterator).expect("next"),
        Some(integer(0))
    );
    list::append(rt, list, integer(2)).expect("append");
    assert_eq!(
        method(rt, iterator, "__length_hint__", &[]).expect("hint"),
        integer(2)
    );
    list::delitem(rt, list, integer(0)).expect("delete");
    assert_eq!(
        container::next(rt, iterator).expect("next"),
        Some(integer(2))
    );
    assert_eq!(container::next(rt, iterator).expect("end"), None);
    list::append(rt, list, integer(3)).expect("append after exhaustion");
    assert_eq!(container::next(rt, iterator).expect("permanent end"), None);
    let reverse = method(rt, value, "__reversed__", &[]).expect("reverse");
    list::delitem(rt, list, integer(-1)).expect("shrink");
    assert_eq!(
        container::next(rt, reverse).expect("reverse shrink end"),
        None
    );
    list::append(rt, list, integer(4)).expect("regrow");
    assert_eq!(
        container::next(rt, reverse).expect("reverse remains ended"),
        None
    );
}

fn clear_and_equal(rt: &mut Rt, target: Value, _other: Value) -> PyResult<Value> {
    let key = slice::new(rt, Value::NONE, Value::NONE, Value::NONE)?;
    list::delitem(rt, Gc::<List>::downcast(target).expect("bound list"), key)?;
    Ok(Value::TRUE)
}
static CLEAR_EQUAL: MethodDef = MethodDef::method("__eq__", NativeFn::OneArg(clear_and_equal));

fn object_with_method(rt: &mut Rt, name: &str, native: Value) -> PyResult<Value> {
    let namespace = dict::new(rt)?;
    let key = string::from_str(rt, name)?;
    dict::setitem(
        rt,
        Gc::<Dict>::downcast(namespace).expect("dict"),
        key,
        native,
    )?;
    let name = string::from_str(rt, "SequenceCallback")?;
    let object = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[object])?;
    let metatype = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    call::call(rt, class, &[], Value::NONE)
}

#[test]
fn equality_can_clear_its_container_without_invalidating_searches() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(rt, &[]).expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    let callback = descr::new_native_function(rt, &CLEAR_EQUAL, value).expect("callback");
    let object = object_with_method(rt, "__eq__", callback).expect("object");
    list::append(rt, list, object).expect("append");
    assert!(list::contains(rt, list, integer(17)).expect("contains callback"));
    assert_eq!(list::len(list), 0);
    list::append(rt, list, object).expect("append again");
    assert_eq!(
        method(rt, value, "index", &[integer(17)]).expect("index callback"),
        integer(0)
    );
    assert_eq!(list::len(list), 0);
    list::append(rt, list, object).expect("append again");
    method(rt, value, "remove", &[integer(17)]).expect("remove after callback shrink");
    assert_eq!(list::len(list), 0);
    runtime.verify_heap();
}

fn mutating_key(rt: &mut Rt, target: Value, item: Value) -> PyResult<Value> {
    let target = Gc::<List>::downcast(target).expect("bound list");
    list::append(rt, target, integer(99))?;
    list::set_js_properties(rt, target, Some(item))?;
    Ok(item)
}
static MUTATING_KEY: MethodDef = MethodDef::method("key", NativeFn::OneArg(mutating_key));
fn failing_lt(rt: &mut Rt, _target: Value, _other: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "comparison failed"))
}
static FAILING_LT: MethodDef = MethodDef::method("__lt__", NativeFn::OneArg(failing_lt));

#[test]
fn sorting_detects_callback_mutation_and_preserves_a_valid_permutation_on_error() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(rt, &[integer(3), integer(1), integer(2)]).expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    let key = descr::new_native_function(rt, &MUTATING_KEY, value).expect("key");
    assert!(list::sort(rt, list, key, false).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "ValueError: list modified during sort"
    );
    rt.clear_exception();
    assert_eq!(repr_text(rt, value), "[1, 2, 3]");
    assert_eq!(list::js_properties(list), Some(integer(2)));
    let callback = descr::new_native_function(rt, &FAILING_LT, Value::NONE).expect("callback");
    let object = object_with_method(rt, "__lt__", callback).expect("object");
    let other = object_with_method(rt, "__lt__", callback).expect("other");
    let value = list::from_slice(rt, &[object, other]).expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    assert!(list::sort(rt, list, Value::NONE, false).is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    rt.clear_exception();
    assert_eq!(list::len(list), 2);
    assert_eq!(list::item_at(list, 0), Some(object));
    assert_eq!(list::item_at(list, 1), Some(other));
    runtime.verify_heap();
}

#[test]
fn dense_integer_sort_keeps_multiplicities_at_both_immediate_limits() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for start in [Value::INT_MIN, -31, Value::INT_MAX - 63] {
        let input: Vec<_> = (0..512).map(|i| integer(start + (i * 37 % 64))).collect();
        for reverse in [false, true] {
            let value = list::from_slice(rt, &input).expect("dense integers");
            let list = Gc::<List>::downcast(value).expect("list");
            list::sort(rt, list, Value::NONE, reverse).expect("integer sort");
            for index in 0..input.len() {
                let bucket = (index / 8) as i64;
                let expected = start + if reverse { 63 - bucket } else { bucket };
                assert_eq!(list::item_at(list, index), Some(integer(expected)));
            }
        }
    }
}

fn first_key(rt: &mut Rt, _target: Value, item: Value) -> PyResult<Value> {
    container::getitem(rt, item, integer(0))
}
static FIRST_KEY: MethodDef = MethodDef::method("first", NativeFn::OneArg(first_key));
#[test]
fn reverse_sort_is_stable_without_comparing_payloads() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    abi::rooted(rt, 5, |rt, roots| {
        roots.set(
            0,
            tuple::from_slice(rt, &[integer(1), Value::NONE]).expect("pair"),
        );
        roots.set(
            1,
            tuple::from_slice(rt, &[integer(0), Value::NONE]).expect("pair"),
        );
        roots.set(
            2,
            tuple::from_slice(rt, &[integer(1), Value::TRUE]).expect("pair"),
        );
        roots.set(
            3,
            tuple::from_slice(rt, &[integer(1), integer(9)]).expect("pair"),
        );
        roots.set(4, list::from_slice(rt, &roots[..4]).expect("list"));
        let key = descr::new_native_function(rt, &FIRST_KEY, Value::NONE).expect("key");
        let list = Gc::<List>::downcast(roots[4]).expect("list");
        list::sort(rt, list, key, true).expect("stable sort");
        assert_eq!(
            repr_text(rt, roots[4]),
            "[(1, None), (1, True), (1, 9), (0, None)]"
        );
    });
}

#[test]
fn recursive_repr_and_comparison_errors_use_python_exceptions() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(rt, &[]).expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    list::append(rt, list, value).expect("cycle");
    assert_eq!(repr_text(rt, value), "[[...]]");
    let left = tuple::from_slice(rt, &[Value::NONE]).expect("tuple");
    let right = tuple::from_slice(rt, &[integer(1)]).expect("tuple");
    assert!(compare::rich_compare(rt, left, right, RichOp::Lt).is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    rt.clear_exception();
}

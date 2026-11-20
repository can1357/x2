#![expect(
    clippy::unnecessary_wraps,
    reason = "native method callbacks share one fallible signature"
)]

//! Mapping and set semantics checked against CPython 3.14.6.

mod support;

use core::cell::Cell;

use abi::{GcFlags, Value};
use objects::attribute;
use objects::call;
use objects::compare;
use objects::container;
use objects::descr;
use objects::dict::{self, Dict};
use objects::hashing;
use objects::int;
use objects::list;
use objects::number::{self, BinOp};
use objects::repr;
use objects::set;
use objects::string::{self, Str};
use objects::tuple;
use objects::typeops;
use objects::{BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Type};

const fn i(value: i64) -> Value {
    Value::int(value).expect("small test int")
}
fn map(rt: &mut Rt) -> Gc<Dict> {
    Gc::<Dict>::downcast(dict::new(rt).expect("new dict")).expect("dict")
}
fn method(rt: &mut Rt, receiver: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let callable = attribute::getattr(rt, receiver, name)?;
    call::call(rt, callable, args, Value::NONE)
}
fn construct(rt: &mut Rt, ty: BuiltinType, args: &[Value]) -> Value {
    {
        let mapping_arg_0 = rt.ty(ty);
        let mapping_arg_1 = args;
        let mapping_arg_2 = Value::NONE;
        typeops::call_type(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("construct builtin")
}
fn rendered(rt: &mut Rt, value: Value) -> String {
    support::text(repr::repr(rt, value).expect("repr"))
}
fn ints(rt: &mut Rt, iterable: Value) -> Vec<i64> {
    let iterator = container::iter(rt, iterable).expect("iterator");
    let mut result = Vec::new();
    while let Some(value) = container::next(rt, iterator).expect("next") {
        result.push(int::to_i64(value).expect("integer element"));
    }
    result
}
fn expect_error<T>(rt: &mut Rt, result: PyResult<T>, exc: Exc, message: &str) {
    assert!(result.is_err());
    assert!(rt.pending_matches(exc), "{}", support::describe_pending(rt));
    assert_eq!(
        support::describe_pending(rt),
        format!("{}: {message}", rt.ty(exc.builtin()).display_name())
    );
    rt.clear_exception();
}

#[test]
fn insertion_order_overwrite_delete_reinsert_pop_and_reverse() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let d = map(rt);
    for n in 0..12 {
        dict::setitem(rt, d, i(n), i(n * 10)).expect("insert");
    }
    for n in 0..12 {
        dict::setitem(rt, d, i(n), i(n * 100)).expect("overwrite");
    }
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            ints(rt, mapping_arg_0)
        },
        (0..12).collect::<Vec<_>>()
    );
    for n in [0, 5, 11] {
        dict::delitem(rt, d, i(n)).expect("delete");
    }
    for n in [5, 0, 11] {
        dict::setitem(rt, d, i(n), i(-n)).expect("reinsert");
    }
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            ints(rt, mapping_arg_0)
        },
        [1, 2, 3, 4, 6, 7, 8, 9, 10, 5, 0, 11]
    );
    let reversed = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "__reversed__";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("reverse");
    assert_eq!(ints(rt, reversed), [11, 0, 5, 10, 9, 8, 7, 6, 4, 3, 2, 1]);
    for last in [11, 0, 5] {
        let pair = {
            let mapping_arg_0 = d.value(rt);
            let mapping_arg_1 = "popitem";
            let mapping_arg_2 = &[];
            method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("popitem");
        let pair = Gc::<tuple::Tuple>::downcast(pair).expect("pair");
        assert_eq!(tuple::item(pair, 0), i(last));
    }
    let keys = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "keys";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("keys");
    assert_eq!(ints(rt, keys), [1, 2, 3, 4, 6, 7, 8, 9, 10]);
    {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "clear";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("clear");
    assert!(ints(rt, keys).is_empty(), "views remain live after clear");
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            rendered(rt, mapping_arg_0)
        },
        "{}"
    );
    let error = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "popitem";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    };
    expect_error(rt, error, Exc::KeyError, "popitem(): dictionary is empty");
}

#[test]
fn compact_indices_resize_and_tombstone_compaction_preserve_order() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let d = map(rt);
    // Cross the 8-bit and 16-bit index boundaries (the latter at 43,690 entries).
    for n in 0..44_000 {
        dict::setitem(rt, d, i(n), i(n + 1)).expect("insert across index widths");
    }
    for n in 0..44_000 {
        assert_eq!(dict::lookup(rt, d, i(n)).expect("lookup"), Some(i(n + 1)));
    }
    for n in 0..43_800 {
        dict::delitem(rt, d, i(n)).expect("leave tombstones");
    }
    for n in 44_000..88_000 {
        dict::setitem(rt, d, i(n), i(n + 1)).expect("exhaust append credits and compact");
    }
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            ints(rt, mapping_arg_0)
        },
        (43_800..88_000).collect::<Vec<_>>()
    );
    for n in 0..500 {
        dict::setitem(rt, d, i(n), i(-n)).expect("reinsert tombstoned key");
        dict::delitem(rt, d, i(n)).expect("delete it again");
    }
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            ints(rt, mapping_arg_0)
        },
        (43_800..88_000).collect::<Vec<_>>()
    );
    runtime.verify_heap();
}

#[test]
fn numeric_keys_keep_first_object_and_namespace_strings_promote() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let d = map(rt);
    dict::setitem(rt, d, Value::TRUE, i(10)).expect("bool key");
    dict::setitem(rt, d, i(1), i(20)).expect("int replaces");
    dict::setitem(rt, d, Value::from_f64(1.0), i(30)).expect("float replaces");
    assert_eq!(dict::len(d), 1);
    let iterator = dict::iter(rt, d).expect("iter");
    assert_eq!(
        container::next(rt, iterator).expect("next"),
        Some(Value::TRUE)
    );
    for key in [Value::TRUE, i(1), Value::from_f64(1.0)] {
        assert_eq!(
            dict::lookup(rt, d, key).expect("equal numeric lookup"),
            Some(i(30))
        );
    }
    let strings = map(rt);
    let first = string::from_str(rt, "namespace").expect("str");
    let equal = string::from_str(rt, "namespace").expect("distinct equal str");
    let equal_str = Gc::<Str>::downcast(equal).expect("str");
    assert_eq!(dict::get_str(strings, equal_str), None);
    dict::setitem(rt, strings, first, i(7)).expect("string-only table");
    assert_eq!(
        dict::get_str(strings, equal_str),
        Some(i(7)),
        "uncached string lookup"
    );
    let hash = string::hash(rt, equal_str);
    assert_eq!(
        dict::get_str(strings, equal_str),
        Some(i(7)),
        "cached string probe"
    );
    assert_eq!(
        dict::lookup_known_hash(rt, strings, equal, hash).expect("known hash"),
        Some(i(7))
    );
    dict::setitem(rt, strings, i(9), Value::NONE).expect("promote to general");
    dict::setitem(rt, strings, equal, i(8)).expect("overwrite string in general table");
    assert_eq!(dict::get_str(strings, equal_str), Some(i(8)));
    let iterator = dict::iter(rt, strings).expect("iter");
    assert_eq!(container::next(rt, iterator).expect("next"), Some(first));
    runtime.verify_heap();
}

#[test]
fn dict_methods_updates_keywords_fromkeys_and_union() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let d = map(rt);
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            let mapping_arg_1 = "get";
            let mapping_arg_2 = &[i(1)];
            method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("get missing"),
        Value::NONE
    );
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            let mapping_arg_1 = "get";
            let mapping_arg_2 = &[i(1), i(99)];
            method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("get default"),
        i(99)
    );
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            let mapping_arg_1 = "setdefault";
            let mapping_arg_2 = &[i(1), i(10)];
            method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("insert default"),
        i(10)
    );
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            let mapping_arg_1 = "setdefault";
            let mapping_arg_2 = &[i(1), i(11)];
            method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("existing default"),
        i(10)
    );
    let pairs = tuple::from_slice(rt, &[i(2), i(20)]).expect("pair");
    let pairs = list::from_slice(rt, &[pairs]).expect("pairs");
    {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "update";
        let mapping_arg_2 = &[pairs];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("iterable update");
    let kwargs = string::from_str(rt, "kw").expect("kw name");
    let names = tuple::from_slice(rt, &[kwargs]).expect("names");
    let update_name = string::from_str(rt, "update").expect("name");
    let update = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = update_name;
        attribute::getattr(rt, mapping_arg_0, mapping_arg_1)
    }
    .expect("update method");
    call::call(rt, update, &[i(30)], names).expect("keyword update");
    assert_eq!(
        dict::lookup(rt, d, kwargs).expect("keyword lookup"),
        Some(i(30))
    );
    let copied = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "copy";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("copy");
    assert!(
        {
            let mapping_arg_0 = copied;
            let mapping_arg_1 = d.value(rt);
            compare::eq(rt, mapping_arg_0, mapping_arg_1)
        }
        .expect("dict equality")
    );
    let other = map(rt);
    dict::setitem(rt, other, i(1), i(-1)).expect("overwrite key");
    dict::setitem(rt, other, i(3), i(30)).expect("new key");
    let merged = {
        let mapping_arg_0 = BinOp::Or;
        let mapping_arg_1 = d.value(rt);
        let mapping_arg_2 = other.value(rt);
        number::binary_op(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("union");
    assert_eq!(
        dict::lookup(rt, Gc::<Dict>::downcast(merged).expect("dict"), i(1)).expect("merged"),
        Some(i(-1))
    );
    assert_eq!(
        dict::lookup(rt, d, i(1)).expect("left unchanged"),
        Some(i(10))
    );
    let left = {
        let mapping_arg_0 = BinOp::Or;
        let mapping_arg_1 = d.value(rt);
        let mapping_arg_2 = pairs;
        number::inplace_op(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("inplace iterable union");
    assert_eq!(left, d.value(rt));
    let cls = rt.ty(BuiltinType::Dict).value(rt);
    let keys = tuple::from_slice(rt, &[i(2), i(1), i(2)]).expect("keys");
    let fromkeys = method(rt, cls, "fromkeys", &[keys, Value::TRUE]).expect("fromkeys");
    assert_eq!(ints(rt, fromkeys), [2, 1]);
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            let mapping_arg_1 = "pop";
            let mapping_arg_2 = &[i(77), Value::FALSE];
            method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("pop default"),
        Value::FALSE
    );
    assert_eq!(
        {
            let mapping_arg_0 = d.value(rt);
            let mapping_arg_1 = "pop";
            let mapping_arg_2 = &[i(1)];
            method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("pop existing"),
        i(10)
    );
    let bad = list::from_slice(rt, &[i(1)]).expect("bad pair iterable");
    let error = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "update";
        let mapping_arg_2 = &[bad];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    };
    // CPython 3.15 notes the element on the `TypeError`, which materialises it.
    assert!(error.is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    let exception = rt.take_exception();
    assert_eq!(
        rendered(rt, exception),
        "TypeError('object is not iterable')"
    );
    let notes = string::from_str(rt, "__notes__").expect("name");
    let notes = attribute::getattr(rt, exception, notes).expect("notes");
    assert_eq!(
        rendered(rt, notes),
        "['Cannot convert dictionary update sequence element #0 to a sequence']"
    );
    let short = tuple::from_slice(rt, &[i(1)]).expect("short pair");
    let bad = list::from_slice(rt, &[short]).expect("bad pair iterable");
    let error = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "update";
        let mapping_arg_2 = &[bad];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    };
    expect_error(
        rt,
        error,
        Exc::ValueError,
        "dictionary update sequence element #0 has length 1; 2 is required",
    );
}

#[test]
fn dict_views_live_containment_set_operations_and_unhashable_values() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let d = map(rt);
    dict::setitem(rt, d, i(1), i(10)).expect("insert");
    dict::setitem(rt, d, i(2), i(20)).expect("insert");
    let keys = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "keys";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("keys");
    let values = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "values";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("values");
    let items = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "items";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("items");
    dict::setitem(rt, d, i(2), i(21)).expect("overwrite live value");
    dict::setitem(rt, d, i(3), i(30)).expect("grow live view");
    assert_eq!(ints(rt, keys), [1, 2, 3]);
    assert_eq!(ints(rt, values), [10, 21, 30]);
    assert_eq!(
        rendered(rt, items),
        "dict_items([(1, 10), (2, 21), (3, 30)])"
    );
    let pair = tuple::from_slice(rt, &[i(2), i(21)]).expect("item");
    assert!(container::contains(rt, items, pair).expect("item membership"));
    let not_tuple = list::from_slice(rt, &[i(2), i(21)]).expect("non-tuple");
    assert!(!container::contains(rt, items, not_tuple).expect("non-tuple misses"));
    let rhs = tuple::from_slice(rt, &[i(2), i(4)]).expect("arbitrary iterable");
    for (op, expected) in [
        (BinOp::And, vec![2]),
        (BinOp::Or, vec![1, 2, 3, 4]),
        (BinOp::Sub, vec![1, 3]),
        (BinOp::Xor, vec![1, 3, 4]),
    ] {
        let result = number::binary_op(rt, op, keys, rhs)
            .expect("view set operator accepts arbitrary iterable");
        let mut actual = ints(rt, result);
        actual.sort_unstable();
        assert_eq!(actual, expected);
    }
    assert_eq!(
        method(rt, keys, "isdisjoint", &[rhs]).expect("isdisjoint"),
        Value::FALSE
    );
    let unhashable = list::from_slice(rt, &[]).expect("list value");
    dict::setitem(rt, d, i(1), unhashable).expect("unhashable value");
    let other = map(rt);
    dict::setitem(rt, other, i(1), unhashable).expect("same item");
    let a = {
        let mapping_arg_0 = other.value(rt);
        let mapping_arg_1 = "items";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("items a");
    let b = {
        let mapping_arg_0 = other.value(rt);
        let mapping_arg_1 = "items";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("items b");
    assert!(compare::eq(rt, a, b).expect("items equality need not hash values"));
    let xor = number::binary_op(rt, BinOp::Xor, a, b).expect("equal unhashable items cancel");
    assert_eq!(container::len(rt, xor).expect("empty xor"), 0);
    let error = number::binary_op(rt, BinOp::And, a, b);
    expect_error(
        rt,
        error,
        Exc::TypeError,
        "cannot use 'tuple' as a set element (unhashable type: 'list')",
    );
    assert!(
        !{
            let mapping_arg_0 = values;
            let mapping_arg_1 = {
                let mapping_arg_0 = d.value(rt);
                let mapping_arg_1 = "values";
                let mapping_arg_2 = &[];
                method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
            }
            .expect("another values view");
            compare::eq(rt, mapping_arg_0, mapping_arg_1)
        }
        .expect("values use identity")
    );
}

#[test]
fn dict_iterators_observe_replacements_and_reject_size_changes() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for view in ["keys", "values", "items"] {
        let d = map(rt);
        dict::setitem(rt, d, i(1), i(10)).expect("insert");
        dict::setitem(rt, d, i(2), i(20)).expect("insert");
        let view = {
            let mapping_arg_0 = d.value(rt);
            let mapping_arg_1 = view;
            let mapping_arg_2 = &[];
            method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("view");
        let it = container::iter(rt, view).expect("iterator");
        dict::setitem(rt, d, i(1), i(99)).expect("value replacement does not invalidate");
        assert!(
            container::next(rt, it)
                .expect("next after overwrite")
                .is_some()
        );
        dict::setitem(rt, d, i(3), i(30)).expect("insert invalidates");
        let error = container::next(rt, it);
        expect_error(
            rt,
            error,
            Exc::RuntimeError,
            "dictionary changed size during iteration",
        );
        let error = container::next(rt, it);
        expect_error(
            rt,
            error,
            Exc::RuntimeError,
            "dictionary changed size during iteration",
        );
    }
    let d = map(rt);
    dict::setitem(rt, d, i(1), i(10)).expect("insert");
    dict::setitem(rt, d, i(2), i(20)).expect("insert");
    let it = dict::iter(rt, d).expect("iterator");
    dict::delitem(rt, d, i(1)).expect("delete");
    dict::setitem(rt, d, i(3), i(30)).expect("same size, different keys");
    assert_eq!(
        ints(rt, it),
        [2, 3],
        "same-size changes before the first next are permitted"
    );
    let empty = map(rt);
    let it = dict::iter(rt, empty).expect("empty iterator");
    assert_eq!(container::next(rt, it).expect("exhaust"), None);
    dict::setitem(rt, empty, i(1), Value::NONE).expect("mutate after exhaustion");
    assert_eq!(container::next(rt, it).expect("stays exhausted"), None);
}

#[test]
fn mappingproxy_is_readonly_live_and_delegates_operations() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let d = map(rt);
    dict::setitem(rt, d, i(1), i(10)).expect("insert");
    let proxy = {
        let mapping_arg_0 = BuiltinType::MappingProxy;
        let mapping_arg_1 = &[d.value(rt)];
        construct(rt, mapping_arg_0, mapping_arg_1)
    };
    assert_eq!(rendered(rt, proxy), "mappingproxy({1: 10})");
    dict::setitem(rt, d, i(2), i(20)).expect("live mutation");
    assert_eq!(container::getitem(rt, proxy, i(2)).expect("get"), i(20));
    assert_eq!(
        method(rt, proxy, "get", &[i(3), i(99)]).expect("default"),
        i(99)
    );
    assert_eq!(ints(rt, proxy), [1, 2]);
    assert!(
        {
            let mapping_arg_0 = proxy;
            let mapping_arg_1 = d.value(rt);
            compare::eq(rt, mapping_arg_0, mapping_arg_1)
        }
        .expect("proxy equality")
    );
    let from_proxy = map(rt);
    let from_proxy_value = from_proxy.value(rt);
    method(rt, from_proxy_value, "update", &[proxy]).expect("mapping-protocol update");
    assert!(dict::eq(rt, from_proxy, d).expect("mapping update contents"));
    let copied = method(rt, proxy, "copy", &[]).expect("copy");
    assert!(Gc::<Dict>::exact(copied).is_some());
    let error = container::setitem(rt, proxy, i(3), i(30));
    expect_error(
        rt,
        error,
        Exc::TypeError,
        "'mappingproxy' object does not support item assignment",
    );
    let error = number::inplace_op(rt, BinOp::Or, proxy, copied);
    expect_error(
        rt,
        error,
        Exc::TypeError,
        "'|=' is not supported by mappingproxy; use '|' instead",
    );
    let keys = {
        let mapping_arg_0 = d.value(rt);
        let mapping_arg_1 = "keys";
        let mapping_arg_2 = &[];
        method(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("keys");
    let name = string::from_str(rt, "mapping").expect("attribute");
    let exposed = attribute::getattr(rt, keys, name).expect("view mapping property");
    assert_eq!(
        container::getitem(rt, exposed, i(2)).expect("view proxy"),
        i(20)
    );
}

#[test]
fn set_methods_operators_arbitrary_iterables_and_numeric_equivalence() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let aseq = tuple::from_slice(rt, &[i(1), i(2), i(3)]).expect("a");
    let bseq = tuple::from_slice(rt, &[i(3), i(4), i(4)]).expect("b");
    let a = construct(rt, BuiltinType::Set, &[aseq]);
    let b = construct(rt, BuiltinType::FrozenSet, &[bseq]);
    for name in ["__ror__", "__rand__", "__rsub__", "__rxor__"] {
        let mutable_result = method(rt, b, name, &[a]).expect("reflected mutable-left operation");
        assert!(rt.is_exact(mutable_result, BuiltinType::Set));
        let frozen_result = method(rt, a, name, &[b]).expect("reflected frozen-left operation");
        assert!(rt.is_exact(frozen_result, BuiltinType::FrozenSet));
    }
    for (name, op, expected) in [
        ("union", BinOp::Or, vec![1, 2, 3, 4]),
        ("intersection", BinOp::And, vec![3]),
        ("difference", BinOp::Sub, vec![1, 2]),
        ("symmetric_difference", BinOp::Xor, vec![1, 2, 4]),
    ] {
        let by_method = method(rt, a, name, &[bseq]).expect("arbitrary iterable method");
        let by_operator = number::binary_op(rt, op, a, b).expect("sets-only operator");
        assert!(compare::eq(rt, by_method, by_operator).expect("equivalent results"));
        let mut actual = ints(rt, by_method);
        actual.sort_unstable();
        assert_eq!(actual, expected);
        let error = number::binary_op(rt, op, a, bseq);
        assert!(error.is_err());
        assert!(rt.pending_matches(Exc::TypeError));
        rt.clear_exception();
    }
    assert_eq!(
        method(rt, a, "issuperset", &[aseq]).expect("superset"),
        Value::TRUE
    );
    assert_eq!(
        method(rt, a, "issubset", &[aseq]).expect("subset"),
        Value::TRUE
    );
    assert_eq!(
        method(rt, a, "isdisjoint", &[bseq]).expect("disjoint"),
        Value::FALSE
    );
    method(rt, a, "add", &[Value::TRUE]).expect("bool already equals one");
    method(rt, a, "add", &[Value::from_f64(1.0)]).expect("float already equals one");
    assert_eq!(container::len(rt, a).expect("len"), 3);
    let copied = method(rt, a, "copy", &[]).expect("copy");
    method(rt, copied, "update", &[bseq]).expect("update iterable");
    assert_eq!(container::len(rt, copied).expect("len"), 4);
    method(rt, copied, "difference_update", &[aseq]).expect("difference update");
    assert_eq!(ints(rt, copied), [4]);
    method(rt, copied, "symmetric_difference_update", &[bseq])
        .expect("symmetric update deduplicates input");
    assert_eq!(ints(rt, copied), [3]);
    method(rt, copied, "intersection_update", &[aseq]).expect("intersection update");
    assert_eq!(ints(rt, copied), [3]);
    assert_eq!(method(rt, copied, "pop", &[]).expect("pop"), i(3));
    let error = method(rt, copied, "pop", &[]);
    expect_error(rt, error, Exc::KeyError, "pop from an empty set");
    method(rt, copied, "discard", &[i(99)]).expect("discard missing");
    let error = method(rt, copied, "remove", &[i(99)]);
    assert!(error.is_err());
    assert!(rt.pending_matches(Exc::KeyError));
    rt.clear_exception();
    for op in [BinOp::Or, BinOp::And, BinOp::Sub, BinOp::Xor] {
        let target = method(rt, a, "copy", &[]).expect("copy");
        let expected = number::binary_op(rt, op, target, b).expect("binary");
        let result = number::inplace_op(rt, op, target, b).expect("inplace");
        assert_eq!(result, target);
        assert!(compare::eq(rt, target, expected).expect("inplace result"));
    }
    runtime.verify_heap();
}

#[test]
fn set_intersection_preserves_the_key_from_the_smaller_set_or_right_on_ties() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let one = tuple::from_slice(rt, &[i(1)]).expect("one");
    let two = tuple::from_slice(rt, &[i(1), i(2)]).expect("two");
    let truth = tuple::from_slice(rt, &[Value::TRUE]).expect("truth");
    let one = construct(rt, BuiltinType::FrozenSet, &[one]);
    let two = construct(rt, BuiltinType::FrozenSet, &[two]);
    let truth = construct(rt, BuiltinType::Set, &[truth]);

    for (left, right, member, kind) in [
        (two, truth, Value::TRUE, BuiltinType::FrozenSet),
        (truth, two, Value::TRUE, BuiltinType::Set),
        (one, truth, Value::TRUE, BuiltinType::FrozenSet),
        (truth, one, i(1), BuiltinType::Set),
    ] {
        let result = number::binary_op(rt, BinOp::And, left, right).expect("intersection");
        assert!(rt.is_exact(result, kind));
        let iter = container::iter(rt, result).expect("iter");
        assert_eq!(container::next(rt, iter).expect("key"), Some(member));
        assert_eq!(container::next(rt, iter).expect("end"), None);
    }
}

#[test]
fn frozenset_hashes_cache_and_mutable_set_membership_conversion() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let empty_set = set::new(rt).expect("empty set");
    assert_eq!(rendered(rt, empty_set), "set()");
    let empty_frozen = construct(rt, BuiltinType::FrozenSet, &[]);
    assert_eq!(rendered(rt, empty_frozen), "frozenset()");
    let singleton = tuple::from_slice(rt, &[i(1)]).expect("singleton iterable");
    let frozen_singleton = construct(rt, BuiltinType::FrozenSet, &[singleton]);
    assert_eq!(rendered(rt, frozen_singleton), "frozenset({1})");
    for (values, expected) in [
        (vec![], 133_146_708_735_736_i64),
        (vec![1], -558_064_481_276_695_278),
        (vec![1, 2], -1_826_646_154_956_904_602),
        (vec![1, 2, 3], -272_375_401_224_217_160),
        (vec![0, -1, 10], 8_421_616_028_764_397_702),
    ] {
        abi::rooted(rt, values.len(), |rt, slots| {
            for (slot, value) in slots.cells().iter().zip(values) {
                slot.set(i(value));
            }
            let seq = tuple::from_slice(rt, slots).expect("elements");
            let frozen = construct(rt, BuiltinType::FrozenSet, &[seq]);
            assert_eq!(hashing::hash(rt, frozen).expect("hash"), expected);
            rt.collect();
            assert_eq!(hashing::hash(rt, frozen).expect("cached hash"), expected);
            assert_eq!(
                method(rt, frozen, "copy", &[]).expect("exact frozenset copy"),
                frozen
            );
            assert_eq!(construct(rt, BuiltinType::FrozenSet, &[frozen]), frozen);
        });
    }
    let seq = tuple::from_slice(rt, &[i(1), i(2)]).expect("elements");
    let frozen = construct(rt, BuiltinType::FrozenSet, &[seq]);
    let outerseq = tuple::from_slice(rt, &[frozen]).expect("outer elements");
    let outer = construct(rt, BuiltinType::Set, &[outerseq]);
    let mutable = construct(rt, BuiltinType::Set, &[seq]);
    assert!(
        container::contains(rt, outer, mutable).expect("mutable set lookup converts to frozen")
    );
    method(rt, outer, "remove", &[mutable]).expect("mutable set remove converts to frozen");
    assert_eq!(container::len(rt, outer).expect("len"), 0);
    let error = method(rt, outer, "add", &[mutable]);
    expect_error(
        rt,
        error,
        Exc::TypeError,
        "cannot use 'set' as a set element (unhashable type: 'set')",
    );
}

#[test]
fn promoted_frozenset_remembers_the_physical_bucket_during_initialization() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let frozen = construct(rt, BuiltinType::FrozenSet, &[]);
    let owner = Gc::<set::FrozenSet>::downcast(frozen).expect("fresh frozenset");
    for n in 0..2048 {
        set::add_any(rt, frozen, i(n)).expect("fill through PySet_Add storage path");
    }
    rt.collect();

    // This heap int hashes to a bucket well beyond the live count. Remembering a
    // dense insertion ordinal, or clamping the scan to used instead of cap, loses it.
    let key = int::from_i64(rt, (1 << 55) + 8190).expect("heap integer");
    set::add_any(rt, frozen, key).expect("add high bucket");
    assert!(
        owner.header().flags().contains(GcFlags::WATCH),
        "sparse write"
    );
    rt.heap()
        .verify()
        .expect("young key is covered by its bucket's card");
    rt.heap_mut().collect_young();
    assert!(set::contains_any(rt, frozen, key).expect("promoted key"));
}

#[test]
fn sets_resize_churn_compare_and_iterator_errors() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let set = set::new(rt).expect("new set");
    let set_object = Gc::<set::Set>::downcast(set).expect("set");
    for n in 0..3_000 {
        set::add(rt, set_object, i(n)).expect("grow");
    }
    for n in 0..2_900 {
        method(rt, set, "remove", &[i(n)]).expect("delete");
    }
    for n in 3_000..4_000 {
        set::add(rt, set_object, i(n)).expect("compact");
    }
    for n in 2_900..4_000 {
        assert!(container::contains(rt, set, i(n)).expect("contains after churn"));
    }
    let it = container::iter(rt, set).expect("iterator");
    set::add(rt, set_object, i(5_000)).expect("mutate iterator");
    let error = container::next(rt, it);
    expect_error(
        rt,
        error,
        Exc::RuntimeError,
        "Set changed size during iteration",
    );
    let error = container::next(rt, it);
    expect_error(
        rt,
        error,
        Exc::RuntimeError,
        "Set changed size during iteration",
    );
    let seq = tuple::from_slice(rt, &[i(2_999)]).expect("subset element");
    let small = construct(rt, BuiltinType::FrozenSet, &[seq]);
    assert!(compare::compare_bool(rt, small, set, RichOp::Lt).expect("proper subset"));
    assert!(compare::compare_bool(rt, set, small, RichOp::Gt).expect("proper superset"));
    assert!(!compare::eq(rt, small, set).expect("different sets"));
    let error = compare::rich_compare(rt, set, seq, RichOp::Le);
    assert!(error.is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    rt.clear_exception();
    runtime.verify_heap();
}

static HASH_ZERO: MethodDef = MethodDef::method("constant_hash", NativeFn::NoArgs(constant_hash));
static MUTATING_EQ: MethodDef = MethodDef::method("mutating_eq", NativeFn::OneArg(mutating_eq));
static MISSING: MethodDef = MethodDef::method("missing", NativeFn::OneArg(missing));
static STORAGE_TRAP: MethodDef = MethodDef::method("storage_trap", NativeFn::OneArg(storage_trap));
static NOARGS_TRAP: MethodDef = MethodDef::method("noargs_trap", NativeFn::NoArgs(noargs_trap));

fn noargs_trap(rt: &mut Rt, _state: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::AssertionError, "dict subclass override was called"))
}

fn storage_trap(rt: &mut Rt, _state: Value, _key: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::AssertionError, "dict subclass override was called"))
}
static MUTATING_HASH: MethodDef =
    MethodDef::method("mutating_hash", NativeFn::NoArgs(mutating_hash));
static MUTATING_BOOL: MethodDef =
    MethodDef::method("mutating_bool", NativeFn::NoArgs(mutating_bool));
static RETURN_STATE: MethodDef = MethodDef::method("return_state", NativeFn::OneArg(return_state));
static MUTATING_REPR: MethodDef =
    MethodDef::method("mutating_repr", NativeFn::NoArgs(mutating_repr));

const fn return_state(_rt: &mut Rt, state: Value, _other: Value) -> PyResult<Value> {
    Ok(state)
}
fn mutating_hash(rt: &mut Rt, state: Value) -> PyResult<Value> {
    mutating_eq(rt, state, Value::NONE)?;
    Ok(i(0))
}
fn mutating_bool(rt: &mut Rt, state: Value) -> PyResult<Value> {
    mutating_eq(rt, state, Value::NONE)?;
    Ok(Value::FALSE)
}
fn mutating_repr(rt: &mut Rt, state: Value) -> PyResult<Value> {
    mutating_eq(rt, state, Value::NONE)?;
    string::from_str(rt, "K")
}

const fn constant_hash(_rt: &mut Rt, _state: Value) -> PyResult<Value> {
    Ok(i(0))
}
const fn missing(_rt: &mut Rt, _state: Value, key: Value) -> PyResult<Value> {
    Ok(key)
}

fn mutating_eq(rt: &mut Rt, state: Value, _other: Value) -> PyResult<Value> {
    let state = Gc::<Dict>::downcast(state).expect("callback state dict");
    let calls = dict::lookup(rt, state, i(2))?.unwrap_or(i(0)).as_int();
    dict::setitem(rt, state, i(2), i(calls + 1))?;
    let action = dict::lookup(rt, state, i(1))?.unwrap_or(i(0)).as_int();
    dict::setitem(rt, state, i(1), i(0))?;
    let target = dict::lookup(rt, state, i(0))?.expect("target");
    match action {
        1 => {
            method(rt, target, "clear", &[])?;
        }
        2 => {
            let target = Gc::<Dict>::downcast(target).expect("dict target");
            for n in 100..300 {
                dict::setitem(rt, target, i(n), i(n))?;
            }
        }
        3 => {
            return Err(rt.raise(Exc::ValueError, "equality failed"));
        }
        4 => {
            let target = Gc::<set::Set>::downcast(target).expect("set target");
            for n in 100..300 {
                set::add(rt, target, i(n))?;
            }
        }
        5 => {
            let key = dict::lookup(rt, state, i(3))?.expect("stored key");
            let target = Gc::<Dict>::downcast(target).expect("dict target");
            dict::setitem(rt, target, key, i(999))?;
        }
        _ => {}
    }
    Ok(dict::lookup(rt, state, i(4))?.unwrap_or(Value::FALSE))
}

fn key_class(rt: &mut Rt, state: Gc<Dict>, base: BuiltinType) -> Value {
    let ns = map(rt);
    let hash_name = string::from_str(rt, "__hash__").expect("name");
    let eq_name = string::from_str(rt, "__eq__").expect("name");
    let hash = descr::new_native_function(rt, &HASH_ZERO, Value::NONE).expect("hash callback");
    let eq = {
        let mapping_arg_0 = &MUTATING_EQ;
        let mapping_arg_1 = state.value(rt);
        descr::new_native_function(rt, mapping_arg_0, mapping_arg_1)
    }
    .expect("eq callback");
    dict::setitem(rt, ns, hash_name, hash).expect("hash attribute");
    dict::setitem(rt, ns, eq_name, eq).expect("eq attribute");
    let name = string::from_str(rt, "CollisionKey").expect("class name");
    let bases = {
        let mapping_arg_0 = &[rt.ty(base).value(rt)];
        tuple::from_slice(rt, mapping_arg_0)
    }
    .expect("bases");
    {
        let mapping_arg_0 = rt.ty(BuiltinType::Type);
        let mapping_arg_1 = &[name, bases, ns.value(rt)];
        let mapping_arg_2 = Value::NONE;
        typeops::call_type(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("create class")
}
fn instance(rt: &mut Rt, cls: Value) -> Value {
    call::call(rt, cls, &[], Value::NONE).expect("new key instance")
}

#[test]
fn typed_dict_construction_and_direct_clear_preserve_subclass_fields_without_callbacks() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let namespace = map(rt);
    let factory_name = string::from_str(rt, "factory").expect("factory slot");
    let payload_name = string::from_str(rt, "payload").expect("payload slot");
    let slots = tuple::from_slice(rt, &[factory_name, payload_name]).expect("slot declarations");
    let slots_name = string::from_str(rt, "__slots__").expect("slots name");
    dict::setitem(rt, namespace, slots_name, slots).expect("slot definitions");
    for name in ["__init__", "clear", "__iter__"] {
        let name = string::from_str(rt, name).expect("override name");
        let trap = descr::new_native_function(rt, &NOARGS_TRAP, Value::NONE).expect("override");
        dict::setitem(rt, namespace, name, trap).expect("override definition");
    }
    let name = string::from_str(rt, "__delitem__").expect("override name");
    let trap = descr::new_native_function(rt, &STORAGE_TRAP, Value::NONE).expect("override");
    dict::setitem(rt, namespace, name, trap).expect("delete override");
    let name = string::from_str(rt, "NativeDict").expect("class name");
    let base = rt.ty(BuiltinType::Dict).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let namespace = namespace.value(rt);
    let metaclass = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE)
        .expect("dict subtype");
    let ty = Gc::<Type>::downcast(class).expect("type storage");
    let dict = dict::new_with_type(rt, ty).expect("native allocation bypasses __init__");
    assert_eq!(dict.ty(), ty);
    assert_eq!(dict::len(dict), 0);
    assert_eq!(dict.fields().len(), 2);
    for index in 0..dict.fields().len() {
        assert_eq!(dict.fields().get(index), Value::UNBOUND);
    }
    let value = dict.value(rt);
    assert!(
        !value.is_dict(),
        "subtype instances use the generic object tag"
    );
    let factory = string::from_str(rt, "factory").expect("factory field value");
    let payload = list::from_slice(rt, &[i(1), i(2)]).expect("payload field value");
    attribute::setattr(rt, value, factory_name, factory).expect("initialize factory slot");
    attribute::setattr(rt, value, payload_name, payload).expect("initialize payload slot");
    dict::setitem(rt, dict, i(1), i(10)).expect("mapping entry");
    dict::setitem(rt, dict, i(2), i(20)).expect("mapping entry");
    let keys = method(rt, value, "keys", &[]).expect("live view");
    let copy = dict::copy(rt, dict).expect("direct subclass copy bypasses __iter__");
    let copied = Gc::<Dict>::exact(copy).expect("copy is an exact dict");
    assert_eq!(
        copied.fields().len(),
        0,
        "subclass attributes are not copied"
    );
    assert_eq!(
        dict::lookup(rt, copied, i(1)).expect("copied entry"),
        Some(i(10))
    );
    let iterator = dict::iter(rt, dict).expect("iterator");
    dict::clear(rt, dict);
    assert_eq!(dict::len(dict), 0);
    assert_eq!(container::len(rt, keys).expect("view remains live"), 0);
    assert_eq!(dict::len(copied), 2, "copy has independent storage");
    assert_eq!(
        attribute::getattr(rt, value, factory_name).expect("factory survives clear"),
        factory
    );
    assert_eq!(
        attribute::getattr(rt, value, payload_name).expect("payload survives clear"),
        payload
    );
    let result = container::next(rt, iterator);
    expect_error(
        rt,
        result,
        Exc::RuntimeError,
        "dictionary changed size during iteration",
    );
    dict::setitem(rt, dict, i(1), i(10)).expect("restore original size");
    dict::setitem(rt, dict, i(2), i(20)).expect("restore original size");
    let result = container::next(rt, iterator);
    expect_error(
        rt,
        result,
        Exc::RuntimeError,
        "dictionary changed size during iteration",
    );
    dict::clear(rt, dict);
    dict::clear(rt, dict);
    rt.collect();
    assert_eq!(
        attribute::getattr(rt, value, factory_name).expect("field is traced after clear"),
        factory
    );
    assert_eq!(
        attribute::getattr(rt, value, payload_name).expect("field is traced after clear"),
        payload
    );
    runtime.verify_heap();
}

#[test]
fn cached_hash_pop_evicts_identity_without_rehashing_even_if_hash_now_raises() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let target = map(rt);
    let state = map(rt);
    let target_value = target.value(rt);
    dict::setitem(rt, state, i(0), target_value).expect("hash callback target");
    let class = key_class(rt, state, BuiltinType::Object);
    let stored = instance(rt, class);
    dict::setitem(rt, target, stored, i(42)).expect("stored key with hash zero");
    let state_value = state.value(rt);
    let hash = descr::new_native_function(rt, &MUTATING_HASH, state_value).expect("hash callback");
    let name = string::from_str(rt, "__hash__").expect("hash name");
    attribute::setattr(rt, class, name, hash).expect("replace hash");
    dict::setitem(rt, state, i(1), i(3)).expect("hash would raise");
    assert_eq!(
        dict::pop_known_hash(rt, target, stored, 0).expect("cached identity eviction"),
        Some(i(42))
    );
    assert_eq!(
        dict::pop_known_hash(rt, target, stored, 0).expect("cached miss"),
        None
    );
    assert_eq!(
        dict::lookup(rt, state, i(1)).expect("hash callback stayed armed"),
        Some(i(3))
    );
    assert_eq!(
        dict::lookup(rt, state, i(2)).expect("no callback calls"),
        None
    );
    assert_eq!(dict::len(target), 0);
    assert!(!rt.is_pending());
}

#[test]
fn cached_hash_pop_restarts_after_equality_mutation_and_preserves_lookup_errors() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for action in [1, 2, 3, 5] {
        let target = map(rt);
        let state = map(rt);
        let target_value = target.value(rt);
        dict::setitem(rt, state, i(0), target_value).expect("mutation target");
        let class = key_class(rt, state, BuiltinType::Object);
        let stored = instance(rt, class);
        let query = instance(rt, class);
        dict::setitem(rt, target, stored, i(42)).expect("stored key");
        dict::setitem(rt, state, i(3), stored).expect("replacement candidate");
        dict::setitem(rt, state, i(4), Value::TRUE).expect("equal collision keys");
        dict::setitem(rt, state, i(1), i(action)).expect("arm mutation");
        let result = dict::pop_known_hash(rt, target, query, 0);
        if action == 3 {
            expect_error(rt, result, Exc::ValueError, "equality failed");
            assert_eq!(
                dict::lookup(rt, target, stored).expect("failed lookup retains key"),
                Some(i(42))
            );
        } else {
            let expected = match action {
                1 => None,
                5 => Some(i(999)),
                _ => Some(i(42)),
            };
            assert_eq!(result.expect("cached pop survives mutation"), expected);
            assert_eq!(
                dict::lookup(rt, target, stored).expect("key was removed or cleared"),
                None
            );
            assert_eq!(dict::len(target), if action == 2 { 200 } else { 0 });
        }
    }
    runtime.verify_heap();
}

#[test]
fn conditional_deletion_calls_the_predicate_once_only_for_an_existing_key() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let target = map(rt);
    for key in 1..4 {
        dict::setitem(rt, target, i(key), i(key * 10)).expect("insert");
    }
    let calls = Cell::new(0);
    let version = dict::keys_version(rt, target);
    assert!(
        !dict::delitem_if(rt, target, i(99), |_, _| {
            calls.set(calls.get() + 1);
            true
        })
        .expect("missing key is not an error")
    );
    assert_eq!(calls.get(), 0);
    assert!(!rt.is_pending());
    assert!(
        !dict::delitem_if(rt, target, i(2), |runtime, value| {
            assert!(!runtime.is_pending());
            calls.set(calls.get() + 1);
            value == i(999)
        })
        .expect("false predicate")
    );
    assert_eq!(calls.get(), 1);
    assert_eq!(dict::keys_version(rt, target), version);
    assert_eq!(
        dict::lookup(rt, target, i(2)).expect("retained"),
        Some(i(20))
    );

    assert!(
        dict::delitem_if(rt, target, i(2), |_, value| {
            calls.set(calls.get() + 1);
            value == i(20)
        })
        .expect("matching predicate deletes")
    );
    assert_eq!(calls.get(), 2);
    assert_ne!(dict::keys_version(rt, target), version);
    assert_eq!(dict::lookup(rt, target, i(2)).expect("deleted"), None);
    let value = target.value(rt);
    assert_eq!(ints(rt, value), [1, 3]);

    assert!(
        !dict::delitem_if(rt, target, i(2), |_, _| {
            calls.set(calls.get() + 1);
            true
        })
        .expect("already deleted")
    );
    assert_eq!(calls.get(), 2);
    let unhashable = list::from_slice(rt, &[]).expect("unhashable key");
    let result = dict::delitem_if(rt, target, unhashable, |_, _| {
        calls.set(calls.get() + 1);
        true
    });
    expect_error(
        rt,
        result,
        Exc::TypeError,
        "cannot use 'list' as a dict key (unhashable type: 'list')",
    );
    assert_eq!(calls.get(), 2);
    runtime.verify_heap();
}

#[test]
fn conditional_deletion_restarts_after_equality_mutation_and_tests_the_current_value() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (action, accepted, deleted) in [
        (1, 42, false),
        (2, 42, true),
        (3, 42, false),
        (5, 42, false),
        (5, 999, true),
    ] {
        let target = map(rt);
        let state = map(rt);
        let target_value = target.value(rt);
        dict::setitem(rt, state, i(0), target_value).expect("mutation target");
        let class = key_class(rt, state, BuiltinType::Object);
        let stored = instance(rt, class);
        let query = instance(rt, class);
        dict::setitem(rt, target, stored, i(42)).expect("stored key");
        dict::setitem(rt, state, i(3), stored).expect("replacement candidate");
        dict::setitem(rt, state, i(4), Value::TRUE).expect("equal collision keys");
        dict::setitem(rt, state, i(1), i(action)).expect("arm mutation");
        let calls = Cell::new(0);
        let observed = Cell::new(Value::UNBOUND);
        let result = dict::delitem_if(rt, target, query, |_, value| {
            calls.set(calls.get() + 1);
            observed.set(value);
            value == i(accepted)
        });
        if action == 3 {
            expect_error(rt, result, Exc::ValueError, "equality failed");
            assert_eq!(calls.get(), 0);
            assert_eq!(
                dict::lookup(rt, target, stored).expect("error leaves entry"),
                Some(i(42))
            );
        } else {
            assert_eq!(
                result.expect("conditional deletion survives mutation"),
                deleted
            );
            assert_eq!(calls.get(), i32::from(action != 1));
            if action == 1 {
                assert_eq!(observed.get(), Value::UNBOUND);
                assert_eq!(dict::len(target), 0);
            } else {
                let current = if action == 5 { i(999) } else { i(42) };
                assert_eq!(observed.get(), current);
                assert_eq!(
                    dict::lookup(rt, target, stored).expect("post-deletion lookup"),
                    if deleted { None } else { Some(current) }
                );
            }
            if action == 2 {
                assert_eq!(dict::len(target), 200);
                for key in 100..300 {
                    assert_eq!(
                        dict::lookup(rt, target, i(key)).expect("growth entries preserved"),
                        Some(i(key))
                    );
                }
            }
        }
        assert!(
            dict::lookup(rt, state, i(2))
                .expect("equality calls")
                .expect("count")
                .as_int()
                >= 1
        );
    }
    runtime.verify_heap();
}

#[test]
fn dict_collision_lookup_restarts_after_clear_growth_and_propagates_errors() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for action in [0, 1, 2, 3] {
        let target = map(rt);
        let state = map(rt);
        {
            let mapping_arg_0 = state;
            let mapping_arg_1 = i(0);
            let mapping_arg_2 = target.value(rt);
            dict::setitem(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
        }
        .expect("target state");
        let cls = key_class(rt, state, BuiltinType::Object);
        let stored = instance(rt, cls);
        let query = instance(rt, cls);
        dict::setitem(rt, target, stored, i(42)).expect("store collision key");
        dict::setitem(rt, state, i(1), i(action)).expect("arm callback");
        if action == 3 {
            let error = dict::lookup(rt, target, query);
            expect_error(rt, error, Exc::ValueError, "equality failed");
        } else {
            assert_eq!(
                dict::lookup(rt, target, query).expect("lookup survives mutation"),
                None
            );
            assert_eq!(
                dict::lookup(rt, target, stored).expect("identity lookup"),
                if action == 1 { None } else { Some(i(42)) }
            );
        }
        assert!(
            dict::lookup(rt, state, i(2))
                .expect("call count")
                .expect("count")
                .as_int()
                >= 1
        );
        if action == 2 {
            assert_eq!(dict::len(target), 201);
        }
    }
    runtime.verify_heap();
}

#[test]
fn collision_chains_and_copy_do_not_rehash_or_compare_unique_keys() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let target = map(rt);
    let state = map(rt);
    {
        let mapping_arg_0 = state;
        let mapping_arg_1 = i(0);
        let mapping_arg_2 = target.value(rt);
        dict::setitem(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("target");
    let cls = key_class(rt, state, BuiltinType::Object);
    abi::rooted(rt, 80, |rt, keys| {
        for (index, slot) in keys.cells().iter().enumerate() {
            slot.set(instance(rt, cls));
            dict::setitem(rt, target, slot.get(), i(index as i64)).expect("colliding insert");
        }
        for (index, key) in keys.iter().enumerate() {
            assert_eq!(
                dict::lookup(rt, target, *key).expect("collision chain identity"),
                Some(i(index as i64))
            );
        }
        let state_value = state.value(rt);
        let counted_hash =
            descr::new_native_function(rt, &MUTATING_HASH, state_value).expect("counting hash");
        let hash_name = string::from_str(rt, "__hash__").expect("hash name");
        attribute::setattr(rt, cls, hash_name, counted_hash).expect("count key hashes");
        let elements = tuple::from_slice(rt, keys).expect("rooted colliding elements");
        let frozen = construct(rt, BuiltinType::FrozenSet, &[elements]);
        let hash_calls = dict::lookup(rt, state, i(2)).expect("callback count");
        let first_hash = hashing::hash(rt, frozen).expect("frozenset cached hashes");
        assert_eq!(
            hashing::hash(rt, frozen).expect("cached aggregate hash"),
            first_hash
        );
        assert_eq!(
            dict::lookup(rt, state, i(2)).expect("no callbacks while hashing"),
            hash_calls
        );
        let before = dict::lookup(rt, state, i(2)).expect("count");
        let copy = dict::copy(rt, target).expect("direct copy caches hashes");
        assert_eq!(dict::lookup(rt, state, i(2)).expect("count"), before);
        for (index, key) in keys.iter().enumerate() {
            assert_eq!(
                dict::lookup(rt, Gc::<Dict>::downcast(copy).expect("dict"), *key)
                    .expect("copied lookup"),
                Some(i(index as i64))
            );
        }
        for key in keys.iter().step_by(2) {
            dict::delitem(rt, target, *key).expect("delete collision");
        }
        for (index, key) in keys.iter().enumerate() {
            assert_eq!(
                dict::lookup(rt, target, *key).expect("lookup tombstones"),
                if index % 2 == 0 {
                    None
                } else {
                    Some(i(index as i64))
                }
            );
        }
    });
    runtime.verify_heap();
}

#[test]
fn set_collision_lookup_restarts_after_callback_clear_and_growth() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for action in [1, 4] {
        let target = set::new(rt).expect("target set");
        let state = map(rt);
        dict::setitem(rt, state, i(0), target).expect("state target");
        let cls = key_class(rt, state, BuiltinType::Object);
        let stored = instance(rt, cls);
        let query = instance(rt, cls);
        set::add(rt, Gc::<set::Set>::downcast(target).expect("set"), stored).expect("store key");
        dict::setitem(rt, state, i(1), i(action)).expect("arm");
        assert!(!container::contains(rt, target, query).expect("reentrant contains"));
        assert_eq!(
            container::contains(rt, target, stored).expect("stored identity"),
            action != 1
        );
        assert_eq!(
            container::len(rt, target).expect("len"),
            if action == 1 { 0 } else { 201 }
        );
    }
    runtime.verify_heap();
}

#[test]
fn method_iterators_short_circuit_and_do_not_convert_mutable_set_elements() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let seq = tuple::from_slice(rt, &[i(1), i(2), i(3)]).expect("elements");
    let a = {
        let mapping_arg_0 = BuiltinType::Set;
        let mapping_arg_1 = &[tuple::from_slice(rt, &[i(1)]).expect("one")];
        construct(rt, mapping_arg_0, mapping_arg_1)
    };
    for name in ["intersection", "issubset"] {
        let it = container::iter(rt, seq).expect("iterator");
        method(rt, a, name, &[it]).expect("short-circuiting method");
        assert_eq!(
            container::next(rt, it).expect("did not overconsume"),
            Some(i(2))
        );
    }
    let empty = set::new(rt).expect("empty");
    let it = container::iter(rt, seq).expect("iterator");
    method(rt, empty, "intersection", &[it]).expect("empty intersection consumes input");
    assert_eq!(container::next(rt, it).expect("exhausted"), None);
    let mutable = set::new(rt).expect("mutable set element");
    let source = tuple::from_slice(rt, &[mutable]).expect("iterable with unhashable set");
    for name in [
        "intersection",
        "issubset",
        "issuperset",
        "isdisjoint",
        "difference",
        "symmetric_difference",
    ] {
        let error = method(rt, a, name, &[source]);
        let expected = if matches!(name, "intersection" | "issubset") {
            "unhashable type: 'set'"
        } else {
            "cannot use 'set' as a set element (unhashable type: 'set')"
        };
        expect_error(rt, error, Exc::TypeError, expected);
    }
}

#[test]
fn equality_restarts_after_value_replacement_and_truth_callback_mutation() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let target = map(rt);
    let state = map(rt);
    let target_value = target.value(rt);
    dict::setitem(rt, state, i(0), target_value).expect("target");
    let cls = key_class(rt, state, BuiltinType::Object);
    let stored = instance(rt, cls);
    let query = instance(rt, cls);
    dict::setitem(rt, target, stored, i(42)).expect("stored");
    dict::setitem(rt, state, i(3), stored).expect("candidate");
    dict::setitem(rt, state, i(4), Value::TRUE).expect("equality true");
    dict::setitem(rt, state, i(1), i(5)).expect("replace during equality");
    assert_eq!(
        dict::lookup(rt, target, query).expect("restarts and reloads value"),
        Some(i(999))
    );

    let truth_ns = map(rt);
    let bool_name = string::from_str(rt, "__bool__").expect("bool name");
    let state_value = state.value(rt);
    let bool_fn =
        descr::new_native_function(rt, &MUTATING_BOOL, state_value).expect("truth callback");
    dict::setitem(rt, truth_ns, bool_name, bool_fn).expect("bool definition");
    let truth_name = string::from_str(rt, "MutatingTruth").expect("name");
    let object_type = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[object_type]).expect("bases");
    let type_type = rt.ty(BuiltinType::Type);
    let truth_namespace = truth_ns.value(rt);
    let truth_class = typeops::call_type(
        rt,
        type_type,
        &[truth_name, bases, truth_namespace],
        Value::NONE,
    )
    .expect("truth class");
    let truth = instance(rt, truth_class);
    let eq =
        descr::new_native_function(rt, &RETURN_STATE, truth).expect("non-bool equality result");
    let eq_name = string::from_str(rt, "__eq__").expect("name");
    attribute::setattr(rt, cls, eq_name, eq).expect("replace equality");
    dict::setitem(rt, state, i(1), i(1)).expect("clear during truth conversion");
    assert_eq!(
        dict::lookup(rt, target, query).expect("truth conversion is reentrant"),
        None
    );
    assert_eq!(dict::len(target), 0);
    runtime.verify_heap();
}

#[test]
fn hash_and_repr_callbacks_can_clear_their_mapping() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let target = map(rt);
    let state = map(rt);
    let target_value = target.value(rt);
    dict::setitem(rt, state, i(0), target_value).expect("target");
    let cls = key_class(rt, state, BuiltinType::Object);
    let key = instance(rt, cls);
    dict::setitem(rt, target, key, i(42)).expect("stored");
    let state_value = state.value(rt);
    let hash = descr::new_native_function(rt, &MUTATING_HASH, state_value).expect("hash callback");
    let hash_name = string::from_str(rt, "__hash__").expect("name");
    attribute::setattr(rt, cls, hash_name, hash).expect("replace hash");
    dict::setitem(rt, state, i(1), i(1)).expect("clear in hash");
    assert_eq!(
        dict::lookup(rt, target, key).expect("hash observes cleared table"),
        None
    );
    dict::setitem(rt, target, key, i(42)).expect("reinsert");
    let repr_fn =
        descr::new_native_function(rt, &MUTATING_REPR, state_value).expect("repr callback");
    let repr_name = string::from_str(rt, "__repr__").expect("name");
    attribute::setattr(rt, cls, repr_name, repr_fn).expect("replace repr");
    dict::setitem(rt, state, i(1), i(1)).expect("clear in key repr");
    assert_eq!(rendered(rt, target_value), "{K: 42}");
    assert_eq!(dict::len(target), 0);
    runtime.verify_heap();
}

#[test]
fn dict_subclass_missing_applies_only_to_subscription_and_repr_is_recursive() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let ns = map(rt);
    let name = string::from_str(rt, "__missing__").expect("missing name");
    let function = descr::new_native_function(rt, &MISSING, Value::NONE).expect("native missing");
    dict::setitem(rt, ns, name, function).expect("missing definition");
    for name in ["__getitem__", "__delitem__"] {
        let name = string::from_str(rt, name).expect("override name");
        let function =
            descr::new_native_function(rt, &STORAGE_TRAP, Value::NONE).expect("override");
        dict::setitem(rt, ns, name, function).expect("storage override");
    }
    let name = string::from_str(rt, "MissingDict").expect("class name");
    let bases = {
        let mapping_arg_0 = &[rt.ty(BuiltinType::Dict).value(rt)];
        tuple::from_slice(rt, mapping_arg_0)
    }
    .expect("bases");
    let cls = {
        let mapping_arg_0 = rt.ty(BuiltinType::Type);
        let mapping_arg_1 = &[name, bases, ns.value(rt)];
        let mapping_arg_2 = Value::NONE;
        typeops::call_type(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("dict subclass");
    let value = instance(rt, cls);
    let d = Gc::<Dict>::downcast(value).expect("dict subclass storage");
    assert_eq!(dict::getitem(rt, d, i(99)).expect("missing hook"), i(99));
    assert_eq!(
        method(rt, value, "get", &[i(99)]).expect("get bypasses missing"),
        Value::NONE
    );
    assert!(!dict::contains(rt, d, i(99)).expect("contains bypasses missing"));
    assert!(
        !dict::delitem_if(rt, d, i(99), |_, _| true)
            .expect("conditional miss bypasses __missing__")
    );
    dict::setitem(rt, d, i(7), i(70)).expect("subclass entry");
    assert!(
        !dict::delitem_if(rt, d, i(7), |_, value| value == i(71))
            .expect("conditional retain bypasses __getitem__")
    );
    assert!(
        dict::delitem_if(rt, d, i(7), |_, value| value == i(70))
            .expect("conditional deletion bypasses __delitem__")
    );
    assert_eq!(dict::len(d), 0);
    let exact = map(rt);
    {
        let mapping_arg_0 = exact;
        let mapping_arg_1 = i(1);
        let mapping_arg_2 = exact.value(rt);
        dict::setitem(rt, mapping_arg_0, mapping_arg_1, mapping_arg_2)
    }
    .expect("recursive mapping");
    assert_eq!(
        {
            let mapping_arg_0 = exact.value(rt);
            rendered(rt, mapping_arg_0)
        },
        "{1: {...}}"
    );
    let unhashable = list::from_slice(rt, &[]).expect("list");
    let error = dict::lookup(rt, exact, unhashable);
    expect_error(
        rt,
        error,
        Exc::TypeError,
        "cannot use 'list' as a dict key (unhashable type: 'list')",
    );
    let error = dict::getitem(rt, exact, i(77));
    assert!(error.is_err());
    assert!(matches!(rt.pending_arg(), ErrArg::Value(v) if *v == i(77)));
    rt.clear_exception();
}

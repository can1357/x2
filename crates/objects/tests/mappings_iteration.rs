//! CPython 3.14.6 iterator mutation rules, including tolerated same-size changes.

mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::container;
use objects::dict::{self, Dict};
use objects::int;
use objects::repr;
use objects::set;
use objects::string;
use objects::{ErrArg, Exc, Gc, PyResult, Rt};

#[derive(Clone, Copy)]
enum Direction {
    Forward,
    Reverse,
}

#[derive(Clone, Copy)]
enum Mutation {
    Overwrite,
    DeleteSeen,
    DeleteFuture,
    ReinsertSeen,
    ReinsertFuture,
    PopInsert,
    ClearRefill,
    ClearRefillReverse,
}

const fn i(value: i64) -> Value {
    Value::int(value).expect("small test integer")
}

fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let callable = attribute::getattr(rt, this, name)?;
    call::call(rt, callable, args, Value::NONE)
}

fn dictionary(rt: &mut Rt, count: i64) -> Gc<Dict> {
    let value = dict::new(rt).expect("dictionary");
    let dict = Gc::<Dict>::downcast(value).expect("dict storage");
    for key in 0..count {
        dict::setitem(rt, dict, i(key), i(key * 10)).expect("insert");
    }
    dict
}

fn dictionary_iterator(rt: &mut Rt, dict: Gc<Dict>, view: &str, direction: Direction) -> Value {
    let value = dict.value(rt);
    let view = if view == "dict" {
        value
    } else {
        method(rt, value, view, &[]).expect("view")
    };
    match direction {
        Direction::Forward => container::iter(rt, view).expect("forward iterator"),
        Direction::Reverse => method(rt, view, "__reversed__", &[]).expect("reverse iterator"),
    }
}

fn next_text(rt: &mut Rt, iterator: Value) -> Option<String> {
    container::next(rt, iterator)
        .expect("tolerated mutation")
        .map(|value| {
            let text = repr::repr(rt, value).expect("item repr");
            support::text(text)
        })
}

fn projection(view: &str, key: i64, value: i64) -> String {
    match view {
        "values" => value.to_string(),
        "items" => format!("({key}, {value})"),
        _ => key.to_string(),
    }
}

fn assert_remaining(rt: &mut Rt, iterator: Value, view: &str, expected: &[(i64, i64)]) {
    for &(key, value) in expected {
        assert_eq!(next_text(rt, iterator), Some(projection(view, key, value)));
    }
    assert_eq!(container::next(rt, iterator).expect("exhausted"), None);
    assert_eq!(
        method(rt, iterator, "__length_hint__", &[]).expect("exhausted hint"),
        i(0)
    );
}

fn assert_runtime_error(rt: &mut Rt, iterator: Value, message: &'static str) {
    assert!(container::next(rt, iterator).is_err());
    assert!(rt.pending_matches(Exc::RuntimeError));
    assert!(matches!(rt.pending_arg(), ErrArg::Static(text) if *text == message));
    rt.clear_exception();
}

fn mutate(rt: &mut Rt, dict: Gc<Dict>, mutation: Mutation, seen: i64) {
    match mutation {
        Mutation::Overwrite => dict::setitem(rt, dict, i(1), i(99)).expect("overwrite"),
        Mutation::DeleteSeen | Mutation::DeleteFuture => {
            let removed = if matches!(mutation, Mutation::DeleteSeen) {
                seen
            } else {
                1
            };
            dict::delitem(rt, dict, i(removed)).expect("delete");
            dict::setitem(rt, dict, i(3), i(30)).expect("replace at same size");
        }
        Mutation::ReinsertSeen | Mutation::ReinsertFuture => {
            let removed = if matches!(mutation, Mutation::ReinsertSeen) {
                seen
            } else {
                1
            };
            dict::delitem(rt, dict, i(removed)).expect("delete");
            dict::setitem(rt, dict, i(removed), i(99)).expect("reinsert at end");
        }
        Mutation::PopInsert => {
            let value = dict.value(rt);
            method(rt, value, "popitem", &[]).expect("pop last");
            dict::setitem(rt, dict, i(3), i(30)).expect("reuse last entry position");
        }
        Mutation::ClearRefill | Mutation::ClearRefillReverse => {
            let value = dict.value(rt);
            method(rt, value, "clear", &[]).expect("clear");
            let keys = if matches!(mutation, Mutation::ClearRefill) {
                [10, 11, 12]
            } else {
                [12, 11, 10]
            };
            for key in keys {
                dict::setitem(rt, dict, i(key), i(key * 10)).expect("refill");
            }
        }
    }
}

#[test]
fn next_item_skips_tombstones_and_observes_entries_appended_between_calls() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let dict = dictionary(rt, 6);
    dict::delitem(rt, dict, i(1)).expect("first tombstone");
    dict::delitem(rt, dict, i(3)).expect("second tombstone");
    let mut cursor = 0;
    assert_eq!(dict::next_item(dict, &mut cursor), Some((i(0), i(0))));
    assert_eq!(cursor, 1);
    assert_eq!(dict::next_item(dict, &mut cursor), Some((i(2), i(20))));
    assert_eq!(cursor, 3);
    assert_eq!(dict::next_item(dict, &mut cursor), Some((i(4), i(40))));
    assert_eq!(dict::next_item(dict, &mut cursor), Some((i(5), i(50))));
    assert_eq!(dict::next_item(dict, &mut cursor), None);
    dict::setitem(rt, dict, i(6), i(60)).expect("append after a miss");
    assert_eq!(dict::next_item(dict, &mut cursor), Some((i(6), i(60))));
    assert_eq!(dict::next_item(dict, &mut cursor), None);

    let dict = dictionary(rt, 4);
    let mut cursor = 0;
    assert_eq!(dict::next_item(dict, &mut cursor), Some((i(0), i(0))));
    for key in 4..200 {
        dict::setitem(rt, dict, i(key), i(key * 10)).expect("grow between calls");
    }
    rt.collect();
    for key in 1..200 {
        assert_eq!(
            dict::next_item(dict, &mut cursor),
            Some((i(key), i(key * 10)))
        );
    }
    assert_eq!(dict::next_item(dict, &mut cursor), None);
    runtime.verify_heap();
}

#[test]
fn reverse_dictionary_iterators_can_outproduce_their_unsigned_length_hint() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for view in ["dict", "keys", "values", "items"] {
        let dict = dictionary(rt, 5);
        dict::delitem(rt, dict, i(0)).expect("sparse prefix");
        dict::delitem(rt, dict, i(1)).expect("sparse prefix");
        let iterator = dictionary_iterator(rt, dict, view, Direction::Reverse);
        assert_eq!(next_text(rt, iterator), Some(projection(view, 4, 40)));
        assert_eq!(next_text(rt, iterator), Some(projection(view, 3, 30)));
        mutate(rt, dict, Mutation::ClearRefill, 3);
        for (key, hint) in [
            (12, "0"),
            (11, "18446744073709551615"),
            (10, "18446744073709551614"),
        ] {
            assert_eq!(
                next_text(rt, iterator),
                Some(projection(view, key, key * 10))
            );
            let actual =
                method(rt, iterator, "__length_hint__", &[]).expect("unsigned reverse hint");
            assert_eq!(int::decimal_text(actual), hint);
        }
        assert_eq!(container::next(rt, iterator).expect("exhausted"), None);
        assert_eq!(
            method(rt, iterator, "__length_hint__", &[]).expect("exhausted hint"),
            i(0)
        );
    }
}

#[test]
fn copied_dictionary_iterators_preserve_source_holes_and_append_credits() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for view in ["dict", "keys", "values", "items"] {
        let source = dictionary(rt, 5);
        dict::delitem(rt, source, i(0)).expect("leave source hole");
        let source_value = source.value(rt);
        let copy = method(rt, source_value, "copy", &[]).expect("copy compact table");
        let dict = Gc::<Dict>::downcast(copy).expect("dict storage");
        let iterator = dictionary_iterator(rt, dict, view, Direction::Forward);
        assert_eq!(next_text(rt, iterator), Some(projection(view, 1, 10)));
        dict::delitem(rt, dict, i(1)).expect("delete consumed key");
        dict::setitem(rt, dict, i(10), i(100)).expect("rebuild retains cursor offset");
        assert_remaining(rt, iterator, view, &[(4, 40), (10, 100)]);
    }
}

#[test]
fn all_dictionary_views_follow_live_entry_cursors_without_key_version_guards() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    type Case = (Mutation, &'static [(i64, i64)], bool);
    let forward: &[Case] = &[
        (Mutation::Overwrite, &[(1, 99), (2, 20)], false),
        (Mutation::DeleteSeen, &[(1, 10), (2, 20)], true),
        (Mutation::DeleteFuture, &[(2, 20), (3, 30)], false),
        (Mutation::ReinsertSeen, &[(1, 10), (2, 20)], true),
        (Mutation::ReinsertFuture, &[(2, 20), (1, 99)], false),
        (Mutation::PopInsert, &[(1, 10), (3, 30)], false),
        (Mutation::ClearRefill, &[(11, 110), (12, 120)], false),
        (Mutation::ClearRefillReverse, &[(11, 110), (10, 100)], false),
    ];
    let reverse: &[Case] = &[
        (Mutation::Overwrite, &[(1, 99), (0, 0)], false),
        (Mutation::DeleteSeen, &[(1, 10), (0, 0)], false),
        (Mutation::DeleteFuture, &[(0, 0)], false),
        (Mutation::ReinsertSeen, &[(1, 10), (0, 0)], false),
        (Mutation::ReinsertFuture, &[(0, 0)], false),
        (Mutation::PopInsert, &[(1, 10), (0, 0)], false),
        (Mutation::ClearRefill, &[(11, 110), (10, 100)], false),
        (Mutation::ClearRefillReverse, &[(11, 110), (12, 120)], false),
    ];
    for (direction, cases, seen) in [
        (Direction::Forward, forward, 0),
        (Direction::Reverse, reverse, 2),
    ] {
        for view in ["dict", "keys", "values", "items"] {
            for &(mutation, expected, keys_error) in cases {
                let dict = dictionary(rt, 3);
                let iterator = dictionary_iterator(rt, dict, view, direction);
                assert_eq!(
                    next_text(rt, iterator),
                    Some(projection(view, seen, seen * 10))
                );
                mutate(rt, dict, mutation, seen);
                assert_eq!(
                    method(rt, iterator, "__length_hint__", &[]).expect("same-size hint"),
                    i(2)
                );
                if keys_error {
                    for &(key, value) in expected {
                        assert_eq!(next_text(rt, iterator), Some(projection(view, key, value)));
                    }
                    assert_eq!(
                        method(rt, iterator, "__length_hint__", &[])
                            .expect("zero before keys error"),
                        i(0)
                    );
                    assert_runtime_error(rt, iterator, "dictionary keys changed during iteration");
                    assert_eq!(
                        container::next(rt, iterator).expect("keys error exhausts iterator"),
                        None
                    );
                } else {
                    assert_remaining(rt, iterator, view, expected);
                }
            }
        }
    }
    runtime.verify_heap();
}

#[test]
fn dictionary_size_changes_are_checked_on_next_and_failure_is_sticky() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for direction in [Direction::Forward, Direction::Reverse] {
        for view in ["dict", "keys", "values", "items"] {
            for inserted in [false, true] {
                let dict = dictionary(rt, 3);
                let iterator = dictionary_iterator(rt, dict, view, direction);
                next_text(rt, iterator).expect("first");
                if inserted {
                    dict::setitem(rt, dict, i(3), i(30)).expect("insert");
                } else {
                    dict::delitem(rt, dict, i(1)).expect("delete");
                }
                assert_eq!(
                    method(rt, iterator, "__length_hint__", &[]).expect("size mismatch hint"),
                    i(0)
                );
                assert_runtime_error(rt, iterator, "dictionary changed size during iteration");
                if inserted {
                    dict::delitem(rt, dict, i(3)).expect("restore size");
                } else {
                    dict::setitem(rt, dict, i(1), i(10)).expect("restore size");
                }
                assert_runtime_error(rt, iterator, "dictionary changed size during iteration");
                assert_eq!(
                    method(rt, iterator, "__length_hint__", &[]).expect("sticky hint"),
                    i(0)
                );
            }
            let dict = dictionary(rt, 3);
            let iterator = dictionary_iterator(rt, dict, view, direction);
            next_text(rt, iterator).expect("first");
            dict::setitem(rt, dict, i(3), i(30)).expect("temporary insertion");
            dict::delitem(rt, dict, i(3)).expect("restore before next");
            let expected = match direction {
                Direction::Forward => [(1, 10), (2, 20)],
                Direction::Reverse => [(1, 10), (0, 0)],
            };
            assert_remaining(rt, iterator, view, &expected);
        }
    }
}

#[test]
fn dictionary_mutations_before_first_next_and_after_last_yield() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for direction in [Direction::Forward, Direction::Reverse] {
        for view in ["dict", "keys", "values", "items"] {
            let dict = dictionary(rt, 3);
            let iterator = dictionary_iterator(rt, dict, view, direction);
            mutate(rt, dict, Mutation::DeleteFuture, 0);
            let expected: &[(i64, i64)] = match direction {
                Direction::Forward => &[(0, 0), (2, 20), (3, 30)],
                Direction::Reverse => &[(2, 20), (0, 0)],
            };
            assert_remaining(rt, iterator, view, expected);

            let dict = dictionary(rt, 3);
            let iterator = dictionary_iterator(rt, dict, view, direction);
            for _ in 0..3 {
                next_text(rt, iterator).expect("yield all original entries");
            }
            mutate(rt, dict, Mutation::DeleteSeen, 0);
            match direction {
                Direction::Forward => {
                    assert_runtime_error(rt, iterator, "dictionary keys changed during iteration");
                }
                Direction::Reverse => assert_eq!(
                    container::next(rt, iterator).expect("reverse cursor already passed start"),
                    None
                ),
            }

            let dict = dictionary(rt, 1);
            let iterator = dictionary_iterator(rt, dict, view, direction);
            next_text(rt, iterator).expect("last yielded item is not exhaustion yet");
            dict::setitem(rt, dict, i(1), i(10)).expect("size change before exhaustion check");
            assert_runtime_error(rt, iterator, "dictionary changed size during iteration");

            let dict = dictionary(rt, 1);
            let iterator = dictionary_iterator(rt, dict, view, direction);
            next_text(rt, iterator).expect("only item");
            assert_eq!(
                container::next(rt, iterator).expect("actually exhaust"),
                None
            );
            dict::setitem(rt, dict, i(1), i(10)).expect("mutate after exhaustion");
            assert_eq!(
                container::next(rt, iterator).expect("exhaustion is final"),
                None
            );
        }
    }
}

#[test]
fn forward_dictionary_cursor_is_not_rebased_after_sparse_clear_and_refill() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for view in ["dict", "keys", "values", "items"] {
        let dict = dictionary(rt, 10);
        for key in 0..7 {
            dict::delitem(rt, dict, i(key)).expect("sparse prefix");
        }
        let iterator = dictionary_iterator(rt, dict, view, Direction::Forward);
        assert_eq!(next_text(rt, iterator), Some(projection(view, 7, 70)));
        mutate(rt, dict, Mutation::ClearRefill, 7);
        assert_eq!(
            method(rt, iterator, "__length_hint__", &[]).expect("hint before scan"),
            i(2)
        );
        assert_eq!(
            container::next(rt, iterator).expect("old cursor is beyond replacement entries"),
            None
        );
        assert_eq!(
            method(rt, iterator, "__length_hint__", &[]).expect("exhausted hint"),
            i(0)
        );
    }
}

#[test]
fn dictionary_resize_and_popitem_append_credits_preserve_cursor_behavior() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for view in ["dict", "keys", "values", "items"] {
        // Five entries exhaust the 8-slot dict's append credits. Deletion does not restore
        // them, so insertion compacts/rebuilds before appending the replacement.
        let dict = dictionary(rt, 5);
        let iterator = dictionary_iterator(rt, dict, view, Direction::Forward);
        next_text(rt, iterator).expect("first");
        dict::delitem(rt, dict, i(0)).expect("delete consumed key");
        dict::setitem(rt, dict, i(100), i(1000)).expect("rebuild and insert");
        assert_remaining(
            rt,
            iterator,
            view,
            &[(2, 20), (3, 30), (4, 40), (100, 1000)],
        );

        let dict = dictionary(rt, 5);
        let iterator = dictionary_iterator(rt, dict, view, Direction::Reverse);
        next_text(rt, iterator).expect("last original key");
        dict::delitem(rt, dict, i(1)).expect("delete future key");
        dict::setitem(rt, dict, i(100), i(1000))
            .expect("rebuild shifts an already-yielded key behind cursor");
        assert_remaining(rt, iterator, view, &[(4, 40), (3, 30), (2, 20), (0, 0)]);

        let dict = dictionary(rt, 5);
        let iterator = dictionary_iterator(rt, dict, view, Direction::Forward);
        next_text(rt, iterator).expect("first");
        let value = dict.value(rt);
        method(rt, value, "popitem", &[]).expect("popitem leaves append credits exhausted");
        dict::setitem(rt, dict, i(100), i(1000)).expect("rebuild after popitem");
        assert_remaining(
            rt,
            iterator,
            view,
            &[(1, 10), (2, 20), (3, 30), (100, 1000)],
        );
    }
}

#[test]
fn set_same_size_mutations_scan_live_buckets_and_can_outproduce_length_hint() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (removed, added, expected) in [
        (1, 4, &[2, 3, 4][..]),
        (2, 4, &[3, 4][..]),
        (1, 1, &[2, 3][..]),
        (3, 0, &[2][..]),
        (1, 0, &[2, 3][..]),
    ] {
        let value = set::new(rt).expect("set");
        let set = Gc::<set::Set>::downcast(value).expect("set storage");
        for key in 1..4 {
            set::add(rt, set, i(key)).expect("insert");
        }
        let iterator = container::iter(rt, value).expect("set iterator");
        assert_eq!(container::next(rt, iterator).expect("first"), Some(i(1)));
        method(rt, value, "remove", &[i(removed)]).expect("delete");
        set::add(rt, set, i(added)).expect("same-size insertion");
        assert_eq!(
            method(rt, iterator, "__length_hint__", &[]).expect("hint before scan"),
            i(2)
        );
        for (offset, &key) in expected.iter().enumerate() {
            assert_eq!(
                container::next(rt, iterator).expect("same-size mutation tolerated"),
                Some(i(key))
            );
            let hint =
                method(rt, iterator, "__length_hint__", &[]).expect("signed remaining count");
            assert_eq!(int::to_i64(hint), Some(1 - offset as i64));
        }
        assert_eq!(container::next(rt, iterator).expect("exhausted"), None);
        assert_eq!(
            method(rt, iterator, "__length_hint__", &[]).expect("exhausted hint"),
            i(0)
        );
    }
    let value = set::new(rt).expect("set");
    let set = Gc::<set::Set>::downcast(value).expect("set storage");
    for key in 1..4 {
        set::add(rt, set, i(key)).expect("insert");
    }
    let iterator = container::iter(rt, value).expect("iterator");
    assert_eq!(container::next(rt, iterator).expect("first"), Some(i(1)));
    method(rt, value, "clear", &[]).expect("clear");
    for key in [7, 8, 9] {
        set::add(rt, set, i(key)).expect("refill same size");
    }
    assert_eq!(
        container::next(rt, iterator).expect("bucket 7 remains ahead of cursor"),
        Some(i(7))
    );
    assert_eq!(
        container::next(rt, iterator).expect("buckets 0 and 1 are behind cursor"),
        None
    );
}

#[test]
fn set_cursor_lifecycle_matches_dict_size_checks_but_not_key_overproduction_checks() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for action in ["existing", "pop_insert", "restore", "before_first"] {
        let value = set::new(rt).expect("set");
        let set = Gc::<set::Set>::downcast(value).expect("set storage");
        for key in 1..4 {
            set::add(rt, set, i(key)).expect("insert");
        }
        let iterator = container::iter(rt, value).expect("iterator");
        if action != "before_first" {
            assert_eq!(container::next(rt, iterator).expect("first"), Some(i(1)));
        }
        let expected: &[i64] = match action {
            "existing" => {
                set::add(rt, set, i(2)).expect("overwriting an existing member");
                &[2, 3]
            }
            "pop_insert" => {
                assert_eq!(method(rt, value, "pop", &[]).expect("pop"), i(1));
                set::add(rt, set, i(4)).expect("replace consumed key");
                &[2, 3, 4]
            }
            "restore" => {
                set::add(rt, set, i(4)).expect("temporary size change");
                method(rt, value, "remove", &[i(4)]).expect("restore size before next");
                &[2, 3]
            }
            _ => {
                method(rt, value, "remove", &[i(2)]).expect("delete before first next");
                set::add(rt, set, i(4)).expect("replace before first next");
                &[1, 3, 4]
            }
        };
        for &key in expected {
            assert_eq!(
                container::next(rt, iterator).expect("allowed mutation"),
                Some(i(key))
            );
        }
        assert_eq!(container::next(rt, iterator).expect("exhaust"), None);
    }
    for exhausted in [false, true] {
        let value = set::new(rt).expect("set");
        let set = Gc::<set::Set>::downcast(value).expect("set storage");
        set::add(rt, set, i(1)).expect("only item");
        let iterator = container::iter(rt, value).expect("iterator");
        assert_eq!(
            container::next(rt, iterator).expect("last yield"),
            Some(i(1))
        );
        if exhausted {
            assert_eq!(
                container::next(rt, iterator).expect("exhaustion check"),
                None
            );
        }
        set::add(rt, set, i(2)).expect("mutate after last yield");
        if exhausted {
            assert_eq!(
                container::next(rt, iterator).expect("exhaustion is final"),
                None
            );
        } else {
            assert_runtime_error(rt, iterator, "Set changed size during iteration");
        }
    }
}

#[test]
fn set_resize_during_same_size_mutation_and_sticky_size_errors() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = set::new(rt).expect("set");
    let set = Gc::<set::Set>::downcast(value).expect("set storage");
    for key in 1..5 {
        set::add(rt, set, i(key)).expect("insert");
    }
    let iterator = container::iter(rt, value).expect("iterator");
    assert_eq!(container::next(rt, iterator).expect("first"), Some(i(1)));
    method(rt, value, "remove", &[i(1)]).expect("delete seen");
    set::add(rt, set, i(5)).expect("insertion rebuilds after filled reaches five");
    for key in 2..6 {
        assert_eq!(
            container::next(rt, iterator).expect("scan rebuilt table"),
            Some(i(key))
        );
    }
    assert_eq!(
        method(rt, iterator, "__length_hint__", &[]).expect("extra yield hint"),
        i(-1)
    );
    assert_eq!(container::next(rt, iterator).expect("exhausted"), None);

    for deleted in [false, true] {
        let value = set::new(rt).expect("set");
        let set = Gc::<set::Set>::downcast(value).expect("set storage");
        for key in 1..4 {
            set::add(rt, set, i(key)).expect("insert");
        }
        let iterator = container::iter(rt, value).expect("iterator");
        container::next(rt, iterator).expect("first");
        if deleted {
            method(rt, value, "remove", &[i(2)]).expect("delete");
        } else {
            set::add(rt, set, i(4)).expect("insert");
        }
        assert_runtime_error(rt, iterator, "Set changed size during iteration");
        if deleted {
            set::add(rt, set, i(2)).expect("restore size");
        } else {
            method(rt, value, "remove", &[i(4)]).expect("restore size");
        }
        assert_runtime_error(rt, iterator, "Set changed size during iteration");
        assert_eq!(
            method(rt, iterator, "__length_hint__", &[]).expect("sticky error hint"),
            i(0)
        );
    }
    runtime.verify_heap();
}

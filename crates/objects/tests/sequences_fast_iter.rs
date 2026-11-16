//! Guarded iterator fast paths preserve Python iteration behavior across slow-path misses.
mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::container;
use objects::int;
use objects::list::{self, List};
use objects::range::{self, RangeIter};
use objects::seqiter::{self, SeqIter};
use objects::string;
use objects::tuple;
use objects::{Gc, PyResult, Rt};

const fn integer(value: i64) -> Value {
    Value::int(value).expect("small integer")
}
fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let callable = attribute::getattr(rt, this, name)?;
    call::call(rt, callable, args, Value::NONE)
}

#[test]
fn fast_list_next_observes_mutation_and_keeps_exhaustion_sticky() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = list::from_slice(rt, &[integer(0), integer(1)]).expect("list");
    let list = Gc::<List>::downcast(source).expect("list");
    let value = list::iter(rt, list).expect("iterator");
    let iterator = Gc::<SeqIter>::downcast(value).expect("sequence iterator");
    assert_eq!(seqiter::list_next(iterator), Some(integer(0)));
    list::append(rt, list, integer(2)).expect("grow");
    list::delitem(rt, list, integer(0)).expect("shrink before current index");
    assert_eq!(seqiter::list_next(iterator), Some(integer(2)));
    assert_eq!(seqiter::list_next(iterator), None);
    list::append(rt, list, integer(3)).expect("append after exhaustion");
    assert_eq!(seqiter::list_next(iterator), None);
    assert_eq!(
        container::next(rt, value).expect("slow next shares exhaustion"),
        None
    );
    runtime.verify_heap();
}

#[test]
fn fast_list_next_retains_negative_state_owner_for_explicit_restoration() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = list::from_slice(rt, &[integer(7)]).expect("list");
    let value = container::iter(rt, source).expect("iterator");
    let iterator = Gc::<SeqIter>::downcast(value).expect("sequence iterator");
    method(rt, value, "__setstate__", &[integer(-1)]).expect("inactive state");
    assert_eq!(seqiter::list_next(iterator), None);
    method(rt, value, "__setstate__", &[integer(0)]).expect("explicit restoration");
    assert_eq!(seqiter::list_next(iterator), Some(integer(7)));
    assert_eq!(seqiter::list_next(iterator), None);
    method(rt, value, "__setstate__", &[integer(0)]).expect("no owner after ordinary exhaustion");
    assert_eq!(seqiter::list_next(iterator), None);
}

#[test]
fn fast_tuple_next_can_alternate_with_protocol_next_and_never_restarts() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = tuple::from_slice(rt, &[integer(1), integer(2)]).expect("tuple");
    let value = container::iter(rt, source).expect("iterator");
    let iterator = Gc::<SeqIter>::downcast(value).expect("sequence iterator");
    assert_eq!(seqiter::tuple_next(iterator), Some(integer(1)));
    assert_eq!(
        container::next(rt, value).expect("protocol next"),
        Some(integer(2))
    );
    assert_eq!(seqiter::tuple_next(iterator), None);
    method(rt, value, "__setstate__", &[integer(0)]).expect("exhausted state no-op");
    assert_eq!(seqiter::tuple_next(iterator), None);
}

#[test]
fn small_range_next_matches_forward_and_reverse_progressions_and_exhaustion() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (start, stop, step, expected) in [(1, 7, 2, [1, 3, 5]), (5, -1, -2, [5, 3, 1])] {
        let source = range::new(rt, integer(start), integer(stop), integer(step)).expect("range");
        let value = container::iter(rt, source).expect("range iterator");
        let iterator = Gc::<RangeIter>::downcast(value).expect("range iterator family");
        for item in expected {
            assert!(range::is_small_iterator(iterator));
            assert_eq!(range::try_next_small(iterator), Some(Some(integer(item))));
        }
        assert!(range::is_small_iterator(iterator));
        assert_eq!(range::try_next_small(iterator), Some(None));
        assert_eq!(range::try_next_small(iterator), Some(None));
        assert_eq!(
            container::next(rt, value).expect("protocol exhaustion"),
            None
        );
    }
}

#[test]
fn range_guard_misses_do_not_consume_values_at_immediate_integer_boundaries() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let maximum = (1_i64 << 46) - 1;
    let stop = int::from_i64(rt, maximum + 2).expect("big endpoint");
    let source = range::new(rt, integer(maximum - 1), stop, integer(1)).expect("range");
    let value = container::iter(rt, source).expect("iterator");
    let iterator = Gc::<RangeIter>::downcast(value).expect("range iterator");
    assert_eq!(
        range::try_next_small(iterator),
        Some(Some(integer(maximum - 1)))
    );
    assert!(!range::is_small_iterator(iterator));
    assert_eq!(range::try_next_small(iterator), None);
    assert_eq!(range::try_next_small(iterator), None);
    assert_eq!(
        method(rt, value, "__length_hint__", &[]).expect("unchanged remaining"),
        integer(2)
    );
    assert_eq!(
        container::next(rt, value).expect("first slow value"),
        Some(integer(maximum))
    );
    assert_eq!(range::try_next_small(iterator), None);
    let big = container::next(rt, value)
        .expect("big value")
        .expect("not exhausted");
    assert_eq!(int::to_i64(big), Some(maximum + 1));
    assert!(big.is_bigint());
    assert_eq!(container::next(rt, value).expect("end"), None);

    let minimum = -(1_i64 << 46);
    let stop = int::from_i64(rt, minimum - 2).expect("negative big endpoint");
    let source = range::new(rt, integer(minimum), stop, integer(-1)).expect("negative range");
    let value = container::iter(rt, source).expect("iterator");
    let iterator = Gc::<RangeIter>::downcast(value).expect("range iterator");
    assert!(!range::is_small_iterator(iterator));
    assert_eq!(range::try_next_small(iterator), None);
    assert_eq!(
        container::next(rt, value).expect("minimum retained"),
        Some(integer(minimum))
    );
    let big = container::next(rt, value)
        .expect("negative big value")
        .expect("not exhausted");
    assert_eq!(int::to_i64(big), Some(minimum - 1));
    runtime.verify_heap();
}

#[test]
fn longrange_type_is_a_guard_miss_even_when_its_empty_state_is_immediate() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let stop = int::from_str_radix(rt, "-1267650600228229401496703205376", 10).expect("huge stop");
    let source = range::new(rt, integer(0), stop, integer(1)).expect("empty long range");
    let value = container::iter(rt, source).expect("iterator");
    let iterator = Gc::<RangeIter>::downcast(value).expect("range iterator family");
    assert!(!range::is_small_iterator(iterator));
    assert_eq!(range::try_next_small(iterator), None);
    assert_eq!(
        container::next(rt, value).expect("ordinary exhaustion"),
        None
    );
}

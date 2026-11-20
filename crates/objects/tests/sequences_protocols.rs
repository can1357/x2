//! Protocol-based iteration, sentinel semantics and callback failures.
mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::container;
use objects::descr;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::seqiter;
use objects::slice;
use objects::string;
use objects::tuple;
use objects::typeops;
use objects::{BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt};

const fn integer(value: i64) -> Value {
    Value::int(value).expect("small integer")
}
fn method(rt: &mut Rt, this: Value, name: &str) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let method = attribute::getattr(rt, this, name)?;
    call::call(rt, method, &[], Value::NONE)
}
fn protocol_object(rt: &mut Rt, name: &str, function: Value) -> PyResult<Value> {
    let namespace = dict::new(rt)?;
    let key = string::from_str(rt, name)?;
    dict::setitem(
        rt,
        Gc::<Dict>::downcast(namespace).expect("dict"),
        key,
        function,
    )?;
    let name = string::from_str(rt, "ProtocolSequence")?;
    let object = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[object])?;
    let metatype = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    call::call(rt, class, &[], Value::NONE)
}

fn pop_front(rt: &mut Rt, target: Value) -> PyResult<Value> {
    let target = Gc::<List>::downcast(target).expect("bound list");
    let Some(value) = list::item_at(target, 0) else {
        return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
    };
    list::delitem(rt, target, integer(0))?;
    Ok(value)
}
static POP_FRONT: MethodDef = MethodDef::method("take", NativeFn::NoArgs(pop_front));

#[test]
fn callable_iterator_consumes_sentinel_once_and_never_resumes() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = list::from_slice(rt, &[integer(0), integer(1), integer(2)]).expect("list");
    let source_list = Gc::<List>::downcast(source).expect("list");
    let callable = descr::new_native_function(rt, &POP_FRONT, source).expect("callable");
    let iterator = seqiter::new_callable_iterator(rt, callable, integer(2)).expect("iterator");
    assert_eq!(
        container::next(rt, iterator).expect("next"),
        Some(integer(0))
    );
    assert_eq!(
        container::next(rt, iterator).expect("next"),
        Some(integer(1))
    );
    assert_eq!(container::next(rt, iterator).expect("sentinel"), None);
    assert_eq!(list::len(source_list), 0);
    list::append(rt, source_list, integer(3)).expect("append");
    assert_eq!(
        container::next(rt, iterator).expect("permanent exhaustion"),
        None
    );
    assert_eq!(list::len(source_list), 1);
    runtime.verify_heap();
}

#[test]
fn callable_stop_iteration_is_permanent_but_other_errors_are_not() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = list::from_slice(rt, &[]).expect("list");
    let source_list = Gc::<List>::downcast(source).expect("list");
    let callable = descr::new_native_function(rt, &POP_FRONT, source).expect("callable");
    let iterator = seqiter::new_callable_iterator(rt, callable, integer(9)).expect("iterator");
    assert_eq!(container::next(rt, iterator).expect("StopIteration"), None);
    list::append(rt, source_list, integer(1)).expect("append");
    assert_eq!(
        container::next(rt, iterator).expect("stays exhausted"),
        None
    );
    assert!(seqiter::new_callable_iterator(rt, integer(1), integer(2)).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: iter(v, w): v must be callable"
    );
    rt.clear_exception();
}

fn indexed_values(rt: &mut Rt, target: Value, index: Value) -> PyResult<Value> {
    let target = Gc::<List>::downcast(target).expect("bound list");
    let index = index.as_int();
    if index == 0 && list::len(target) == 2 {
        list::append(rt, target, integer(2))?;
        return Err(rt.raise(Exc::ValueError, "first attempt"));
    }
    list::item_at(target, index as usize).ok_or_else(|| rt.raise(Exc::IndexError, "done"))
}
static INDEXED: MethodDef = MethodDef::method("__getitem__", NativeFn::OneArg(indexed_values));

#[test]
fn getitem_iterator_retries_failed_index_and_exhausts_on_indexerror() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = list::from_slice(rt, &[integer(0), integer(1)]).expect("list");
    let callback = descr::new_native_function(rt, &INDEXED, source).expect("function");
    let object = protocol_object(rt, "__getitem__", callback).expect("protocol object");
    let iterator = container::iter(rt, object).expect("fallback iterator");
    assert!(container::next(rt, iterator).is_err());
    assert_eq!(support::describe_pending(rt), "ValueError: first attempt");
    rt.clear_exception();
    assert_eq!(
        method(rt, iterator, "__length_hint__").expect("no len hint"),
        Value::NOT_IMPLEMENTED
    );
    for expected in 0..3 {
        assert_eq!(
            container::next(rt, iterator).expect("value"),
            Some(integer(expected))
        );
    }
    assert_eq!(
        container::next(rt, iterator).expect("IndexError caught"),
        None
    );
    list::append(rt, Gc::<List>::downcast(source).expect("list"), integer(3)).expect("append");
    assert_eq!(
        container::next(rt, iterator).expect("permanent exhaustion"),
        None
    );
    runtime.verify_heap();
}

fn clearing_index(rt: &mut Rt, target: Value) -> PyResult<Value> {
    let key = slice::new(rt, Value::NONE, Value::NONE, Value::NONE)?;
    list::delitem(rt, Gc::<List>::downcast(target).expect("bound list"), key)?;
    Ok(integer(0))
}
static CLEAR_INDEX: MethodDef = MethodDef::method("__index__", NativeFn::NoArgs(clearing_index));

#[test]
fn slice_and_integer_index_callbacks_read_the_mutated_length() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(rt, &[integer(1), integer(2), integer(3)]).expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    let callback = descr::new_native_function(rt, &CLEAR_INDEX, value).expect("callback");
    let index = protocol_object(rt, "__index__", callback).expect("index object");
    let key = slice::new(rt, index, Value::NONE, Value::NONE).expect("slice");
    let result = list::getitem(rt, list, key).expect("slice after clearing");
    assert_eq!(list::len(Gc::<List>::downcast(result).expect("list")), 0);
    list::append(rt, list, integer(9)).expect("append");
    assert!(list::getitem(rt, list, index).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "IndexError: list index out of range"
    );
    rt.clear_exception();
    assert_eq!(list::len(list), 0);
    runtime.verify_heap();
}

#[test]
fn string_bytes_and_tuple_iterators_return_items_and_remaining_lengths() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, string::from_str(rt, "a😀").expect("str"));
        roots.set(1, objects::bytes::from_bytes(rt, &[0, 255]).expect("bytes"));
        roots.set(
            2,
            tuple::from_slice(rt, &[integer(5), integer(6)]).expect("tuple"),
        );
        for value in roots.iter().copied() {
            let iterator = container::iter(rt, value).expect("iter");
            assert_eq!(
                method(rt, iterator, "__length_hint__").expect("hint"),
                integer(2)
            );
            assert!(container::next(rt, iterator).expect("first").is_some());
            assert_eq!(
                method(rt, iterator, "__length_hint__").expect("hint"),
                integer(1)
            );
            assert!(container::next(rt, iterator).expect("second").is_some());
            assert_eq!(container::next(rt, iterator).expect("end"), None);
            assert_eq!(
                method(rt, iterator, "__length_hint__").expect("empty hint"),
                integer(0)
            );
        }
    });
}

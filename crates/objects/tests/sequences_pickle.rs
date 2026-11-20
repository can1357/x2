//! Sequence reductions and iterator state restoration checked against CPython 3.14.6.
mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::container;
use objects::descr;
use objects::dict::{self, Dict};
use objects::int;
use objects::list::{self, List};
use objects::range;
use objects::seqiter;
use objects::slice;
use objects::string;
use objects::tuple::{self, Tuple};
use objects::typeops;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt};

const fn integer(value: i64) -> Value {
    Value::int(value).expect("small integer")
}
fn method(rt: &mut Rt, value: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let callable = attribute::getattr(rt, value, name)?;
    call::call(rt, callable, args, Value::NONE)
}
fn repr_text(rt: &mut Rt, value: Value) -> String {
    support::text(objects::repr::repr(rt, value).expect("repr"))
}
fn reduced(rt: &mut Rt, value: Value) -> Gc<Tuple> {
    Gc::<Tuple>::downcast(method(rt, value, "__reduce__", &[]).expect("reduce"))
        .expect("reduction tuple")
}
fn rebuild(rt: &mut Rt, reduction: Gc<Tuple>) -> PyResult<Value> {
    let arguments =
        Gc::<Tuple>::downcast(tuple::item(reduction, 1)).expect("reconstruction arguments");
    let value = call::call(
        rt,
        tuple::item(reduction, 0),
        tuple::as_slice(&arguments),
        Value::NONE,
    )?;
    if tuple::len(reduction) == 3 && !tuple::item(reduction, 2).is_none() {
        method(rt, value, "__setstate__", &[tuple::item(reduction, 2)])?;
    }
    Ok(value)
}

fn iter_factory(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    if args.len() == 1 {
        container::iter(rt, args[0])
    } else {
        seqiter::new_callable_iterator(rt, args[0], args[1])
    }
}
fn reverse_factory(rt: &mut Rt, _module: Value, sequence: Value) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::ListReverseIterator);
    seqiter::new(rt, ty, sequence)
}
static ITER: MethodDef = MethodDef::method(
    "iter",
    NativeFn::Positional {
        min: 1,
        max: 2,
        f: iter_factory,
    },
);
static REVERSED: MethodDef = MethodDef::method("reversed", NativeFn::OneArg(reverse_factory));

fn import_hook(rt: &mut Rt, name: Value) -> PyResult<Value> {
    if support::text(name) != "builtins" {
        return Err(rt.raise(Exc::ModuleNotFoundError, "test only imports builtins"));
    }
    let namespace = dict::new(rt)?;
    let mapping = Gc::<Dict>::downcast(namespace).expect("dict");
    for (name, def) in [("iter", &ITER), ("reversed", &REVERSED)] {
        let callable = descr::new_native_function(rt, def, Value::NONE)?;
        let name = string::from_str(rt, name)?;
        dict::setitem(rt, mapping, name, callable)?;
    }
    let name = string::from_str(rt, "BuiltinNamespace")?;
    let bases = rt.shared_mut().consts.empty_tuple;
    let metatype = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    call::call(rt, class, &[], Value::NONE)
}
fn runtime() -> support::Runtime {
    let mut runtime = support::Runtime::new();
    runtime.set_import_hook(import_hook);
    runtime
}

#[test]
fn tuple_newargs_and_range_slice_reductions_reconstruct_their_values() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let tuple = tuple::from_slice(rt, &[integer(1), integer(2)]).expect("tuple");
    let args = method(rt, tuple, "__getnewargs__", &[]).expect("new arguments");
    let args = Gc::<Tuple>::downcast(args).expect("tuple");
    assert_eq!(tuple::len(args), 1);
    assert_eq!(tuple::item(args, 0), tuple);
    let slice = slice::new(rt, integer(1), integer(7), integer(2)).expect("slice");
    let range = range::new(rt, integer(1), integer(7), integer(2)).expect("range");
    for value in [slice, range] {
        let reduction = reduced(rt, value);
        assert_eq!(tuple::len(reduction), 2);
        assert_eq!(tuple::item(reduction, 0), rt.type_of(value).value(rt));
        let copy = rebuild(rt, reduction).expect("reconstruction");
        assert_eq!(repr_text(rt, copy), repr_text(rt, value));
        let extended = method(rt, value, "__reduce_ex__", &[integer(2)]).expect("protocol 2");
        let reduction_value = reduction.value(rt);
        assert_eq!(repr_text(rt, extended), repr_text(rt, reduction_value));
    }
}

#[test]
fn list_sizeof_counts_capacity_and_clear_releases_the_buffer() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(rt, &[]).expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    let base = typeops::allocation_size(rt, value) as i64;
    assert_eq!(
        method(rt, value, "__sizeof__", &[]).expect("size"),
        integer(base)
    );
    list::append(rt, list, integer(1)).expect("append");
    let size = method(rt, value, "__sizeof__", &[]).expect("size");
    assert_eq!(
        int::to_i64(size),
        Some(base + 4 * size_of::<Value>() as i64)
    );
    list::delitem(rt, list, integer(0)).expect("delete");
    assert_eq!(
        method(rt, value, "__sizeof__", &[]).expect("capacity retained"),
        size
    );
    method(rt, value, "clear", &[]).expect("clear");
    assert_eq!(
        method(rt, value, "__sizeof__", &[]).expect("buffer released"),
        integer(base)
    );
}

#[test]
fn list_and_reverse_iterator_states_match_cpython_exhaustion_and_revival() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let source = list::from_slice(rt, &[integer(10), integer(20)]).expect("list");
    let iterator = container::iter(rt, source).expect("iterator");
    let initial = reduced(rt, iterator);
    assert_eq!(tuple::item(initial, 2), integer(0));
    assert_eq!(
        container::next(rt, iterator).expect("next"),
        Some(integer(10))
    );
    let advanced = reduced(rt, iterator);
    let copy = rebuild(rt, advanced).expect("restore");
    assert_eq!(
        container::next(rt, copy).expect("restored next"),
        Some(integer(20))
    );
    method(rt, iterator, "__setstate__", &[integer(-5)]).expect("negative list state");
    assert_eq!(tuple::len(reduced(rt, iterator)), 2);
    assert_eq!(
        container::next(rt, iterator).expect("negative state exhausted"),
        None
    );
    method(rt, iterator, "__setstate__", &[integer(0)]).expect("revive retained owner");
    assert_eq!(
        container::next(rt, iterator).expect("revived"),
        Some(integer(10))
    );
    method(rt, iterator, "__setstate__", &[integer(99)]).expect("clamp");
    assert_eq!(
        container::next(rt, iterator).expect("ordinary exhaustion drops owner"),
        None
    );
    method(rt, iterator, "__setstate__", &[integer(0)]).expect("exhausted state no-op");
    assert_eq!(
        container::next(rt, iterator).expect("stays exhausted"),
        None
    );
    let reverse = method(rt, source, "__reversed__", &[]).expect("reverse iterator");
    assert_eq!(
        container::next(rt, reverse).expect("next"),
        Some(integer(20))
    );
    assert_eq!(
        container::next(rt, reverse).expect("next"),
        Some(integer(10))
    );
    assert_eq!(container::next(rt, reverse).expect("end"), None);
    assert_eq!(tuple::len(reduced(rt, reverse)), 2);
    method(rt, reverse, "__setstate__", &[integer(0)]).expect("revive reverse owner");
    assert_eq!(
        container::next(rt, reverse).expect("revived reverse"),
        Some(integer(10))
    );
    runtime.verify_heap();
}

#[test]
fn tuple_string_and_byte_iterator_state_clamping_and_exhausted_reductions() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(
            0,
            tuple::from_slice(rt, &[integer(1), integer(2)]).expect("tuple"),
        );
        roots.set(1, string::from_str(rt, "ab").expect("string"));
        roots.set(2, objects::bytes::from_bytes(rt, b"ab").expect("bytes"));
        for value in roots.iter().copied() {
            let iterator = container::iter(rt, value).expect("iterator");
            method(rt, iterator, "__setstate__", &[integer(-5)]).expect("negative clamps to zero");
            assert_eq!(tuple::item(reduced(rt, iterator), 2), integer(0));
            method(rt, iterator, "__setstate__", &[integer(99)]).expect("upper clamp");
            assert_eq!(container::next(rt, iterator).expect("end"), None);
            let reduction = reduced(rt, iterator);
            assert_eq!(tuple::len(reduction), 2);
            let arguments = Gc::<Tuple>::downcast(tuple::item(reduction, 1)).expect("arguments");
            let empty = tuple::item(arguments, 0);
            if value.is_str() {
                assert_eq!(empty, rt.shared().consts.empty_str);
            } else {
                assert_eq!(empty, rt.shared().consts.empty_tuple);
            }
        }
    });
}

#[test]
fn range_state_is_relative_and_longrange_requires_exact_ints() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let source = range::new(rt, integer(1), integer(7), integer(2)).expect("range");
    let iterator = container::iter(rt, source).expect("range iterator");
    method(rt, iterator, "__setstate__", &[integer(1)]).expect("skip one");
    let reduction = reduced(rt, iterator);
    let args = Gc::<Tuple>::downcast(tuple::item(reduction, 1)).expect("args");
    assert_eq!(repr_text(rt, tuple::item(args, 0)), "range(3, 7, 2)");
    assert_eq!(tuple::item(reduction, 2), Value::NONE);
    assert_eq!(
        container::next(rt, iterator).expect("next"),
        Some(integer(3))
    );
    method(rt, iterator, "__setstate__", &[integer(1)]).expect("relative skip");
    assert_eq!(container::next(rt, iterator).expect("end"), None);
    let reduction = reduced(rt, iterator);
    let args = Gc::<Tuple>::downcast(tuple::item(reduction, 1)).expect("args");
    assert_eq!(repr_text(rt, tuple::item(args, 0)), "range(7, 7, 2)");
    let huge = int::from_str_radix(rt, "1267650600228229401496703205376", 10).expect("huge");
    let stop = int::from_str_radix(rt, "1267650600228229401496703205379", 10).expect("stop");
    let source = range::new(rt, huge, stop, integer(1)).expect("long range");
    let iterator = container::iter(rt, source).expect("long range iterator");
    assert!(method(rt, iterator, "__setstate__", &[Value::TRUE]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: state must be an int, not bool"
    );
    rt.clear_exception();
    method(rt, iterator, "__setstate__", &[huge]).expect("huge state clamps without overflow");
    assert_eq!(container::next(rt, iterator).expect("end"), None);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn constant_one(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(integer(1))
}
static CONSTANT_ONE: MethodDef = MethodDef::method("constant_one", NativeFn::NoArgs(constant_one));

#[test]
fn callable_iterators_reduce_the_callable_and_sentinel_but_have_no_setstate() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let callable = descr::new_native_function(rt, &CONSTANT_ONE, Value::NONE).expect("callable");
    let iterator = seqiter::new_callable_iterator(rt, callable, integer(1)).expect("iterator");
    let reduction = reduced(rt, iterator);
    assert_eq!(tuple::len(reduction), 2);
    let args = Gc::<Tuple>::downcast(tuple::item(reduction, 1)).expect("args");
    assert_eq!(tuple::len(args), 2);
    assert_eq!(tuple::item(args, 0), callable);
    assert_eq!(tuple::item(args, 1), integer(1));
    assert_eq!(container::next(rt, iterator).expect("sentinel"), None);
    let reduction = reduced(rt, iterator);
    let args = Gc::<Tuple>::downcast(tuple::item(reduction, 1)).expect("args");
    assert_eq!(tuple::len(args), 1);
    assert_eq!(tuple::item(args, 0), rt.shared().consts.empty_tuple);
    let name = string::from_str(rt, "__setstate__").expect("name");
    assert_eq!(
        attribute::getattr_opt(rt, iterator, name).expect("lookup"),
        None
    );
}

#[test]
fn iterator_state_type_and_overflow_errors_are_not_generic_index_errors() {
    let mut runtime = runtime();
    let rt = &mut *runtime;
    let source = list::from_slice(rt, &[integer(1)]).expect("list");
    let iterator = container::iter(rt, source).expect("iterator");
    assert!(method(rt, iterator, "__setstate__", &[Value::from_f64(1.0)]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: an integer is required"
    );
    rt.clear_exception();
    let huge = int::from_str_radix(rt, "1267650600228229401496703205376", 10).expect("huge");
    assert!(method(rt, iterator, "__setstate__", &[huge]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "OverflowError: Python int too large to convert to C ssize_t"
    );
    rt.clear_exception();
    let source = range::new(rt, integer(0), integer(3), integer(1)).expect("range");
    let iterator = container::iter(rt, source).expect("iterator");
    assert!(method(rt, iterator, "__setstate__", &[huge]).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "OverflowError: Python int too large to convert to C long"
    );
    rt.clear_exception();
}

#![expect(
    clippy::unnecessary_wraps,
    reason = "native method callbacks share one fallible signature"
)]

//! Exception tree validation, nested matching, derivation and callback reentrancy.

mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::container;
use objects::descr;
use objects::dict::{self, Dict};
use objects::list;
use objects::mro;
use objects::repr;
use objects::string;
use objects::tuple;
use objects::typeops;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt};

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}

fn construct(rt: &mut Rt, builtin: BuiltinType, args: &[Value]) -> Value {
    let class = rt.ty(builtin).value(rt);
    call::call(rt, class, args, Value::NONE).expect("exception construction")
}

fn get(rt: &mut Rt, object: Value, name: &str) -> Value {
    let name = text(rt, name);
    attribute::getattr(rt, object, name).expect("attribute")
}

fn method(rt: &mut Rt, object: Value, name: &str, args: &[Value]) -> Value {
    let method = get(rt, object, name);
    call::call(rt, method, args, Value::NONE).expect("method")
}

fn index(rt: &mut Rt, sequence: Value, index: i64) -> Value {
    container::getitem(rt, sequence, Value::int(index).expect("small index")).expect("item")
}

fn is_value_error(rt: &mut Rt, _this: Value, exception: Value) -> PyResult<Value> {
    Ok(Value::from_bool(mro::is_subtype(
        rt.type_of(exception),
        rt.ty(BuiltinType::ValueError),
    )))
}

static PREDICATE: MethodDef = MethodDef::method("is_value_error", NativeFn::OneArg(is_value_error));

#[test]
fn construction_rules_and_read_only_members() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, roots| {
        roots.set(0, text(rt, "group"));
        roots.set(1, construct(rt, BuiltinType::ValueError, &[]));
        roots.set(2, list::from_slice(rt, &[roots[1]]).expect("children"));
        roots.set(
            3,
            construct(rt, BuiltinType::BaseExceptionGroup, &[roots[0], roots[2]]),
        );
        assert!(rt.is_exact(roots[3], BuiltinType::ExceptionGroup));
        assert_eq!(get(rt, roots[3], "message"), roots[0]);
        roots.set(4, get(rt, roots[3], "exceptions"));
        assert!(roots[4].is_tuple());
        assert_eq!(index(rt, roots[4], 0), roots[1]);
        assert_eq!(
            support::text(repr::to_str(rt, roots[3]).expect("str")),
            "group (1 sub-exception)"
        );
        roots.set(1, construct(rt, BuiltinType::KeyboardInterrupt, &[]));
        roots.set(2, tuple::from_slice(rt, &[roots[1]]).expect("children"));
        roots.set(
            5,
            construct(rt, BuiltinType::BaseExceptionGroup, &[roots[0], roots[2]]),
        );
        assert!(rt.is_exact(roots[5], BuiltinType::BaseExceptionGroup));
        let exception_group = rt.ty(BuiltinType::ExceptionGroup).value(rt);
        assert!(call::call(rt, exception_group, &[roots[0], roots[2]], Value::NONE).is_err());
        assert!(rt.catch(Exc::TypeError));
        let empty = rt.shared().consts.empty_tuple;
        assert!(call::call(rt, exception_group, &[roots[0], empty], Value::NONE).is_err());
        assert!(rt.catch(Exc::ValueError));
        roots.set(
            2,
            tuple::from_slice(rt, &[Value::TRUE]).expect("invalid child"),
        );
        assert!(call::call(rt, exception_group, &[roots[0], roots[2]], Value::NONE).is_err());
        assert!(rt.catch(Exc::ValueError));
        for name in ["message", "exceptions"] {
            let name = text(rt, name);
            assert!(attribute::setattr(rt, roots[3], name, Value::NONE).is_err());
            assert!(rt.catch(Exc::AttributeError));
        }
    });
}

#[test]
fn nested_split_subgroup_type_tuple_and_predicate_matchers() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 12, |rt, roots| {
        roots.set(0, text(rt, "a"));
        roots.set(1, construct(rt, BuiltinType::ValueError, &[roots[0]]));
        roots.set(0, text(rt, "b"));
        roots.set(2, construct(rt, BuiltinType::TypeError, &[roots[0]]));
        roots.set(0, text(rt, "nested"));
        roots.set(3, list::from_slice(rt, &[roots[2]]).expect("children"));
        roots.set(
            4,
            construct(rt, BuiltinType::ExceptionGroup, &[roots[0], roots[3]]),
        );
        roots.set(
            3,
            list::from_slice(rt, &[roots[1], roots[4]]).expect("children"),
        );
        roots.set(0, text(rt, "outer"));
        roots.set(
            5,
            construct(rt, BuiltinType::ExceptionGroup, &[roots[0], roots[3]]),
        );
        let value_error = rt.ty(BuiltinType::ValueError).value(rt);
        roots.set(6, method(rt, roots[5], "split", &[value_error]));
        roots.set(7, index(rt, roots[6], 0));
        roots.set(8, index(rt, roots[6], 1));
        assert_eq!(
            support::text(repr::repr(rt, roots[7]).expect("repr")),
            "ExceptionGroup('outer', [ValueError('a')])"
        );
        assert_eq!(
            support::text(repr::repr(rt, roots[8]).expect("repr")),
            "ExceptionGroup('outer', [ExceptionGroup('nested', [TypeError('b')])])"
        );
        roots.set(9, method(rt, roots[5], "subgroup", &[value_error]));
        assert_eq!(
            support::text(repr::repr(rt, roots[9]).expect("repr")),
            support::text(repr::repr(rt, roots[7]).expect("repr"))
        );
        roots.set(
            10,
            descr::new_native_function(rt, &PREDICATE, Value::NONE).expect("predicate"),
        );
        roots.set(9, method(rt, roots[5], "subgroup", &[roots[10]]));
        assert_eq!(
            support::text(repr::repr(rt, roots[9]).expect("repr")),
            "ExceptionGroup('outer', [ValueError('a')])"
        );
        let type_error = rt.ty(BuiltinType::TypeError).value(rt);
        roots.set(
            11,
            tuple::from_slice(rt, &[value_error, type_error]).expect("matcher"),
        );
        roots.set(9, method(rt, roots[5], "subgroup", &[roots[11]]));
        assert_eq!(
            support::text(repr::repr(rt, roots[9]).expect("repr")),
            support::text(repr::repr(rt, roots[5]).expect("repr"))
        );
        let exception = rt.ty(BuiltinType::Exception).value(rt);
        assert_eq!(method(rt, roots[5], "subgroup", &[exception]), roots[5]);
        let empty = rt.shared().consts.empty_tuple;
        assert_eq!(method(rt, roots[5], "subgroup", &[empty]), Value::NONE);
        let split = get(rt, roots[5], "split");
        for invalid in [Value::NONE, Value::TRUE, rt.ty(BuiltinType::Int).value(rt)] {
            assert!(call::call(rt, split, &[invalid], Value::NONE).is_err());
            assert!(rt.catch(Exc::TypeError));
        }
        roots.set(
            11,
            tuple::from_slice(rt, &[value_error, Value::TRUE]).expect("invalid matcher"),
        );
        assert!(call::call(rt, split, &[roots[11]], Value::NONE).is_err());
        assert!(rt.catch(Exc::TypeError));
    });
}

#[test]
fn split_preserves_chain_and_copies_notes_but_not_arbitrary_attributes() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 10, |rt, roots| {
        roots.set(0, construct(rt, BuiltinType::ValueError, &[]));
        roots.set(1, construct(rt, BuiltinType::TypeError, &[]));
        roots.set(
            2,
            tuple::from_slice(rt, &[roots[0], roots[1]]).expect("children"),
        );
        roots.set(3, text(rt, "group"));
        roots.set(
            4,
            construct(rt, BuiltinType::ExceptionGroup, &[roots[3], roots[2]]),
        );
        roots.set(5, text(rt, "note"));
        method(rt, roots[4], "add_note", &[roots[5]]);
        for (name, value) in [
            ("__cause__", roots[0]),
            ("__context__", roots[1]),
            ("extra", Value::TRUE),
        ] {
            let name = text(rt, name);
            attribute::setattr(rt, roots[4], name, value).expect("set metadata");
        }
        let matcher = rt.ty(BuiltinType::ValueError).value(rt);
        roots.set(6, method(rt, roots[4], "split", &[matcher]));
        roots.set(7, index(rt, roots[6], 0));
        assert_eq!(get(rt, roots[7], "__cause__"), roots[0]);
        assert_eq!(get(rt, roots[7], "__context__"), roots[1]);
        assert_eq!(get(rt, roots[7], "__suppress_context__"), Value::TRUE);
        roots.set(8, get(rt, roots[4], "__notes__"));
        roots.set(9, get(rt, roots[7], "__notes__"));
        assert_ne!(roots[8], roots[9]);
        assert_eq!(index(rt, roots[9], 0), roots[5]);
        let extra = text(rt, "extra");
        assert_eq!(
            attribute::getattr_opt(rt, roots[7], extra).expect("lookup"),
            None
        );
        roots.set(7, method(rt, roots[4], "derive", &[roots[2]]));
        assert!(rt.is_exact(roots[7], BuiltinType::ExceptionGroup));
    });
}

fn mutate_during_repr(rt: &mut Rt, target: Value) -> PyResult<Value> {
    let args_name = string::from_str(rt, "args")?;
    let replacement = string::from_str(rt, "changed")?;
    let replacement = tuple::from_slice(rt, &[replacement])?;
    attribute::setattr(rt, target, args_name, replacement)?;
    string::from_str(rt, "payload")
}

static MUTATING_REPR: MethodDef =
    MethodDef::method("__repr__", NativeFn::NoArgs(mutate_during_repr));

#[test]
fn repr_snapshots_args_when_a_callback_mutates_the_exception() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 8, |rt, roots| {
        roots.set(7, construct(rt, BuiltinType::Exception, &[]));
        roots.set(0, dict::new(rt).expect("namespace"));
        roots.set(
            1,
            descr::new_native_function(rt, &MUTATING_REPR, roots[7]).expect("native repr"),
        );
        roots.set(2, text(rt, "__repr__"));
        dict::setitem(
            rt,
            Gc::<Dict>::downcast(roots[0]).expect("dict"),
            roots[2],
            roots[1],
        )
        .expect("namespace item");
        roots.set(2, text(rt, "Payload"));
        let object = rt.ty(BuiltinType::Object).value(rt);
        roots.set(3, tuple::from_slice(rt, &[object]).expect("bases"));
        let type_type = rt.ty(BuiltinType::Type);
        roots.set(
            4,
            typeops::call_type(rt, type_type, &[roots[2], roots[3], roots[0]], Value::NONE)
                .expect("class"),
        );
        roots.set(
            5,
            call::call(rt, roots[4], &[], Value::NONE).expect("payload"),
        );
        roots.set(6, text(rt, "tail"));
        roots.set(
            3,
            tuple::from_slice(rt, &[roots[5], roots[6]]).expect("exception args"),
        );
        let args_name = text(rt, "args");
        attribute::setattr(rt, roots[7], args_name, roots[3]).expect("set args");
        assert_eq!(
            support::text(repr::repr(rt, roots[7]).expect("repr")),
            "Exception(payload, 'tail')"
        );
        assert_eq!(
            support::text(repr::repr(rt, roots[7]).expect("repr")),
            "Exception('changed')"
        );
    });
}

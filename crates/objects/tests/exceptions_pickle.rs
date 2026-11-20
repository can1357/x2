//! Exception reduction and restoration semantics recorded from CPython 3.14.6.

mod support;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, attribute, attrs, bytes, call,
    compare, descr, intern, list, repr, string, typeops,
};

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}

#[track_caller]
fn unwrap_python<T>(rt: &mut Rt, result: PyResult<T>, context: &str) -> T {
    if let Ok(value) = result {
        value
    } else {
        let error = rt.take_exception();
        let class = rt.type_name(error).to_string();
        let message = if let Ok(message) = repr::to_str(rt, error) {
            support::text(message)
        } else {
            rt.clear_exception();
            "<exception str() failed>".to_owned()
        };
        panic!("{context}: {class}: {message}");
    }
}

fn construct(rt: &mut Rt, builtin: BuiltinType, args: &[Value]) -> Value {
    let class = rt.ty(builtin).value(rt);
    let result = call::call(rt, class, args, Value::NONE);
    unwrap_python(rt, result, "exception constructor")
}

fn get(rt: &mut Rt, value: Value, name: &'static str) -> Value {
    let key = intern::intern_static(rt, name).expect("name");
    let result = attribute::getattr(rt, value, key);
    unwrap_python(rt, result, name)
}

fn set(rt: &mut Rt, value: Value, name: &'static str, item: Value) {
    let key = intern::intern_static(rt, name).expect("name");
    let result = attribute::setattr(rt, value, key, item);
    unwrap_python(rt, result, name);
}

fn invoke(rt: &mut Rt, value: Value, name: &'static str, args: &[Value]) -> Value {
    let method = get(rt, value, name);
    let result = call::call(rt, method, args, Value::NONE);
    unwrap_python(rt, result, name)
}

fn item(value: Value, index: usize) -> Value {
    tuple::item(Gc::<Tuple>::downcast(value).expect("tuple"), index)
}

fn count(value: Value) -> usize {
    tuple::len(Gc::<Tuple>::downcast(value).expect("tuple"))
}

fn reconstruct(rt: &mut Rt, reduction: Value) -> Value {
    let args = Gc::<Tuple>::downcast(item(reduction, 1)).expect("constructor args");
    // Inline tuple storage never resizes; the owner stays rooted in this frame.
    let mut values = [Value::NONE; 5];
    assert!(tuple::len(args) <= values.len());
    for (index, slot) in values[..tuple::len(args)].iter_mut().enumerate() {
        *slot = tuple::item(args, index);
    }
    let result = call::call(
        rt,
        item(reduction, 0),
        &values[..tuple::len(args)],
        Value::NONE,
    );
    let result = unwrap_python(rt, result, "reconstruction");
    if count(reduction) == 3 {
        invoke(rt, result, "__setstate__", &[item(reduction, 2)]);
    }
    result
}

#[test]
fn every_exception_reduces_without_copyreg_and_round_trips_its_arguments() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 8, |rt, roots| {
        roots.set(0, text(rt, "message"));
        roots.set(1, text(rt, "ascii"));
        roots.set(2, bytes::from_bytes(rt, &[0xff]).expect("bytes"));
        roots.set(3, construct(rt, BuiltinType::ValueError, &[roots[0]]));
        roots.set(
            3,
            list::from_slice(rt, &[roots[3]]).expect("group children"),
        );
        for &exception in Exc::ALL {
            let builtin = exception.builtin();
            roots.set(
                4,
                match builtin {
                    BuiltinType::BaseExceptionGroup | BuiltinType::ExceptionGroup => {
                        construct(rt, builtin, &[roots[0], roots[3]])
                    }
                    BuiltinType::UnicodeDecodeError => construct(
                        rt,
                        builtin,
                        &[roots[1], roots[2], small(0), small(1), roots[0]],
                    ),
                    BuiltinType::UnicodeEncodeError => construct(
                        rt,
                        builtin,
                        &[roots[1], roots[0], small(0), small(1), roots[0]],
                    ),
                    BuiltinType::UnicodeTranslateError => {
                        construct(rt, builtin, &[roots[0], small(0), small(1), roots[0]])
                    }
                    _ => construct(rt, builtin, &[roots[0]]),
                },
            );
            roots.set(5, invoke(rt, roots[4], "__reduce__", &[]));
            assert_eq!(item(roots[5], 0), rt.type_of(roots[4]).value(rt));
            assert_eq!(item(roots[5], 1), get(rt, roots[4], "args"));
            assert_eq!(
                count(roots[5]),
                if builtin == BuiltinType::AttributeError {
                    3
                } else {
                    2
                }
            );
            for protocol in [0, 1, 2, 4, 5] {
                roots.set(6, invoke(rt, roots[4], "__reduce_ex__", &[small(protocol)]));
                assert!(compare::eq(rt, roots[5], roots[6]).expect("reduction equality"));
            }
            roots.set(7, reconstruct(rt, roots[5]));
            let copied_args = get(rt, roots[7], "args");
            assert!(compare::eq(rt, item(roots[5], 1), copied_args).expect("argument equality"));
            let name = intern::intern_static(rt, "__getnewargs__").expect("name");
            assert_eq!(
                attribute::getattr_opt(rt, roots[4], name).expect("lookup"),
                None
            );
        }
    });
}

const fn small(value: i64) -> Value {
    Value::int(value).expect("small int")
}

#[test]
fn base_reduction_distinguishes_an_absent_dict_from_an_allocated_empty_dict() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, roots| {
        roots.set(0, text(rt, "message"));
        roots.set(1, construct(rt, BuiltinType::Exception, &[roots[0]]));
        roots.set(2, invoke(rt, roots[1], "__reduce__", &[]));
        assert_eq!(count(roots[2]), 2);
        roots.set(3, get(rt, roots[1], "__dict__"));
        roots.set(2, invoke(rt, roots[1], "__reduce__", &[]));
        assert_eq!(count(roots[2]), 3);
        assert_eq!(item(roots[2], 2), roots[3]);
        roots.set(
            4,
            list::from_slice(rt, &[small(1)]).expect("mutable payload"),
        );
        set(rt, roots[1], "payload", roots[4]);
        roots.set(2, invoke(rt, roots[1], "__reduce__", &[]));
        roots.set(5, reconstruct(rt, roots[2]));
        assert_eq!(get(rt, roots[5], "payload"), roots[4]);
        roots.set(0, construct(rt, BuiltinType::ValueError, &[]));
        set(rt, roots[1], "__cause__", roots[0]);
        roots.set(5, reconstruct(rt, roots[2]));
        assert_eq!(get(rt, roots[5], "__cause__"), Value::NONE);
    });
}

#[test]
fn import_metadata_is_copied_without_mutating_or_losing_the_instance_state() {
    // Inherited object.__getstate__ asks copyreg for slot names, even for builtins.
    let mut runtime = support::Runtime::with_pickle_imports();
    abi::rooted(&mut *runtime, 7, |rt, roots| {
        roots.set(0, text(rt, "message"));
        roots.set(1, construct(rt, BuiltinType::ImportError, &[roots[0]]));
        roots.set(2, get(rt, roots[1], "__dict__"));
        set(rt, roots[1], "extra", small(1));
        roots.set(3, invoke(rt, roots[1], "__reduce__", &[]));
        assert_eq!(item(roots[3], 2), roots[2]);
        roots.set(4, text(rt, "module"));
        roots.set(5, text(rt, "path.py"));
        roots.set(6, text(rt, "symbol"));
        for (name, value) in [
            ("name", roots[4]),
            ("path", roots[5]),
            ("name_from", roots[6]),
        ] {
            set(rt, roots[1], name, value);
        }
        roots.set(3, invoke(rt, roots[1], "__reduce_ex__", &[small(2)]));
        let state = item(roots[3], 2);
        assert_ne!(state, roots[2]);
        assert_eq!(
            support::text(repr::repr(rt, state).expect("repr")),
            "{'extra': 1, 'name': 'module', 'path': 'path.py', 'name_from': 'symbol'}"
        );
        assert_eq!(dict::len(Gc::<Dict>::downcast(roots[2]).expect("dict")), 1);
        roots.set(3, reconstruct(rt, roots[3]));
        for (name, value) in [
            ("name", roots[4]),
            ("path", roots[5]),
            ("name_from", roots[6]),
        ] {
            assert_eq!(get(rt, roots[3], name), value);
        }
        for name in ["name", "path", "name_from"] {
            roots.set(1, construct(rt, BuiltinType::ImportError, &[roots[0]]));
            set(rt, roots[1], name, Value::NONE);
            roots.set(3, invoke(rt, roots[1], "__reduce__", &[]));
            let state = Gc::<Dict>::downcast(item(roots[3], 2)).expect("state");
            let key = intern::intern_static(rt, name).expect("name");
            assert_eq!(
                dict::lookup(rt, state, key).expect("lookup"),
                Some(Value::NONE)
            );
            assert_eq!(invoke(rt, roots[1], "__getstate__", &[]), Value::NONE);
            attribute::delattr(rt, roots[1], key).expect("delete member");
            roots.set(3, invoke(rt, roots[1], "__reduce__", &[]));
            assert_eq!(count(roots[3]), 2);
        }
        set(rt, roots[1], "name", Value::NONE);
        roots.set(3, invoke(rt, roots[1], "__reduce__", &[]));
        let state = Gc::<Dict>::downcast(item(roots[3], 2)).expect("state dict");
        let key = intern::intern_static(rt, "name").expect("name");
        assert_eq!(
            dict::lookup(rt, state, key).expect("lookup"),
            Some(Value::NONE)
        );
    });
}

#[test]
fn attribute_error_preserves_name_and_args_but_not_the_native_obj_reference() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, roots| {
        roots.set(0, text(rt, "message"));
        roots.set(1, construct(rt, BuiltinType::AttributeError, &[roots[0]]));
        roots.set(2, invoke(rt, roots[1], "__getstate__", &[]));
        assert_eq!(
            support::text(repr::repr(rt, roots[2]).expect("repr")),
            "{'args': ('message',)}"
        );
        set(rt, roots[1], "name", Value::NONE);
        roots.set(2, invoke(rt, roots[1], "__getstate__", &[]));
        assert_eq!(
            support::text(repr::repr(rt, roots[2]).expect("repr")),
            "{'name': None, 'args': ('message',)}"
        );
        roots.set(3, text(rt, "member"));
        set(rt, roots[1], "name", roots[3]);
        set(rt, roots[1], "obj", roots[0]);
        roots.set(4, get(rt, roots[1], "__dict__"));
        let state = Gc::<Dict>::downcast(roots[4]).expect("dict");
        let args_key = intern::intern_static(rt, "args").expect("name");
        dict::setitem(rt, state, args_key, small(1)).expect("collision");
        roots.set(2, invoke(rt, roots[1], "__reduce__", &[]));
        assert_ne!(item(roots[2], 2), roots[4]);
        assert_eq!(
            support::text(repr::repr(rt, item(roots[2], 2)).expect("repr")),
            "{'args': ('message',), 'name': 'member'}"
        );
        assert_eq!(
            dict::lookup(rt, state, args_key).expect("lookup"),
            Some(small(1))
        );
        roots.set(5, reconstruct(rt, roots[2]));
        assert_eq!(get(rt, roots[5], "name"), roots[3]);
        assert_eq!(get(rt, roots[5], "obj"), Value::NONE);
        roots.set(1, construct(rt, BuiltinType::NameError, &[roots[0]]));
        set(rt, roots[1], "name", roots[3]);
        roots.set(2, invoke(rt, roots[1], "__reduce__", &[]));
        assert_eq!(count(roots[2]), 2);
        roots.set(5, reconstruct(rt, roots[2]));
        assert_eq!(get(rt, roots[5], "name"), Value::NONE);
        for (builtin, member) in [
            (BuiltinType::StopIteration, "value"),
            (BuiltinType::SystemExit, "code"),
        ] {
            roots.set(1, construct(rt, builtin, &[roots[0]]));
            set(rt, roots[1], member, small(99));
            roots.set(2, invoke(rt, roots[1], "__reduce__", &[]));
            roots.set(5, reconstruct(rt, roots[2]));
            assert_eq!(get(rt, roots[5], member), roots[0]);
        }
    });
}

#[test]
fn os_reductions_rebuild_filenames_only_when_args_has_two_items() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, roots| {
        roots.set(0, text(rt, "message"));
        roots.set(1, text(rt, "first"));
        roots.set(2, text(rt, "second"));
        roots.set(
            3,
            construct(
                rt,
                BuiltinType::OSError,
                &[small(2), roots[0], roots[1], Value::NONE, roots[2]],
            ),
        );
        roots.set(4, invoke(rt, roots[3], "__reduce__", &[]));
        assert_eq!(
            support::text(repr::repr(rt, item(roots[4], 1)).expect("repr")),
            "(2, 'message', 'first', None, 'second')"
        );
        roots.set(5, reconstruct(rt, roots[4]));
        assert_eq!(get(rt, roots[5], "filename"), roots[1]);
        assert_eq!(get(rt, roots[5], "filename2"), roots[2]);
        set(rt, roots[3], "filename", Value::NONE);
        roots.set(4, invoke(rt, roots[3], "__reduce__", &[]));
        assert_eq!(
            support::text(repr::repr(rt, item(roots[4], 1)).expect("repr")),
            "(2, 'message', None, None, 'second')"
        );
        roots.set(
            3,
            construct(rt, BuiltinType::OSError, &[small(2), roots[0]]),
        );
        set(rt, roots[3], "filename2", roots[2]);
        roots.set(4, invoke(rt, roots[3], "__reduce__", &[]));
        assert_eq!(count(item(roots[4], 1)), 2);
        set(rt, roots[3], "filename", roots[1]);
        roots.set(4, invoke(rt, roots[3], "__reduce__", &[]));
        assert_eq!(count(item(roots[4], 1)), 5);
        let args = tuple::from_slice(rt, &[roots[0]]).expect("args");
        set(rt, roots[3], "args", args);
        roots.set(4, invoke(rt, roots[3], "__reduce__", &[]));
        assert_eq!(item(roots[4], 1), args);
    });
}

#[test]
fn setstate_accepts_none_uses_descriptors_and_reports_invalid_state() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 5, |rt, roots| {
        roots.set(0, construct(rt, BuiltinType::AttributeError, &[]));
        assert_eq!(
            invoke(rt, roots[0], "__setstate__", &[Value::NONE]),
            Value::NONE
        );
        roots.set(1, dict::new(rt).expect("state"));
        roots.set(
            2,
            list::from_slice(rt, &[small(1), small(2)]).expect("args"),
        );
        roots.set(3, text(rt, "member"));
        let state = Gc::<Dict>::downcast(roots[1]).expect("dict");
        for (name, value) in [("args", roots[2]), ("name", roots[3]), ("obj", small(3))] {
            let key = intern::intern_static(rt, name).expect("name");
            dict::setitem(rt, state, key, value).expect("state item");
        }
        invoke(rt, roots[0], "__setstate__", &[roots[1]]);
        let args = get(rt, roots[0], "args");
        assert_eq!(support::text(repr::repr(rt, args).expect("repr")), "(1, 2)");
        assert_eq!(get(rt, roots[0], "name"), roots[3]);
        assert_eq!(get(rt, roots[0], "obj"), small(3));
        let method = get(rt, roots[0], "__setstate__");
        for invalid in [small(1), roots[2]] {
            assert!(call::call(rt, method, &[invalid], Value::NONE).is_err());
            let error = rt.take_exception();
            assert_eq!(
                support::text(repr::to_str(rt, error).expect("str")),
                "state is not a dictionary"
            );
        }
        roots.set(4, dict::new(rt).expect("bad state"));
        dict::setitem(
            rt,
            Gc::<Dict>::downcast(roots[4]).expect("dict"),
            small(1),
            small(2),
        )
        .expect("item");
        assert!(call::call(rt, method, &[roots[4]], Value::NONE).is_err());
        assert!(rt.catch(Exc::TypeError));
    });
}

fn mutating_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let name = Gc::<Str>::downcast(args[0]).expect("name");
    if name.to_string() == "alpha" {
        let source_key = intern::intern_static(rt, "source")?;
        let source = attrs::generic_getattr(rt, this, source_key)?.expect("state source");
        let source = Gc::<Dict>::downcast(source).expect("dict");
        let remove = intern::intern_static(rt, "gamma")?;
        dict::delitem(rt, source, remove)?;
        let insert = intern::intern_static(rt, "beta")?;
        dict::setitem(rt, source, insert, small(2))?;
    }
    attrs::generic_setattr(rt, this, args[0], Some(args[1]))?;
    Ok(Value::NONE)
}

fn exception_class(rt: &mut Rt, name: &str, methods: &[&'static MethodDef]) -> Value {
    let name = text(rt, name);
    let base = rt.ty(BuiltinType::Exception).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let namespace = dict::new(rt).expect("namespace");
    let metatype = rt.ty(BuiltinType::Type);
    let value =
        typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE).expect("class");
    let class = Gc::<Type>::downcast(value).expect("type");
    for &method in methods {
        let callback = descr::from_method_def(rt, class, method).expect("descriptor");
        let key = intern::intern_static(rt, method.name).expect("name");
        typeops::type_setattr(rt, class, key, Some(callback)).expect("install");
    }
    value
}

fn hidden_storage(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let text = Gc::<Str>::downcast(name).expect("name").to_string();
    if matches!(text.as_str(), "args" | "__dict__") {
        return Err(rt.raise(Exc::ValueError, "storage getter invoked"));
    }
    attrs::generic_getattr(rt, this, name)?.ok_or_else(|| rt.raise(Exc::AttributeError, name))
}

fn rejected_getstate(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "custom getstate invoked"))
}

static HIDDEN_STORAGE: MethodDef =
    MethodDef::method("__getattribute__", NativeFn::OneArg(hidden_storage));
static REJECTED_GETSTATE: MethodDef =
    MethodDef::method("__getstate__", NativeFn::NoArgs(rejected_getstate));

#[test]
fn native_reduction_bypasses_subclass_storage_and_getstate_overrides() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 5, |rt, roots| {
        roots.set(
            0,
            exception_class(rt, "StoredError", &[&HIDDEN_STORAGE, &REJECTED_GETSTATE]),
        );
        roots.set(1, text(rt, "message"));
        roots.set(
            2,
            call::call(rt, roots[0], &[roots[1]], Value::NONE).expect("exception"),
        );
        roots.set(3, list::from_slice(rt, &[small(1)]).expect("payload"));
        set(rt, roots[2], "payload", roots[3]);
        roots.set(4, invoke(rt, roots[2], "__reduce_ex__", &[small(2)]));
        assert_eq!(item(roots[4], 0), roots[0]);
        assert_eq!(
            support::text(repr::repr(rt, item(roots[4], 1)).expect("repr")),
            "('message',)"
        );
        let copied = reconstruct(rt, roots[4]);
        assert_eq!(get(rt, copied, "payload"), roots[3]);
    });
}

static MUTATING_SETATTR: MethodDef = MethodDef::method(
    "__setattr__",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: mutating_setattr,
    },
);

#[test]
fn setstate_honors_setattr_and_reloads_a_mutated_dictionary() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 4, |rt, roots| {
        roots.set(
            0,
            exception_class(rt, "RestoredError", &[&MUTATING_SETATTR]),
        );
        roots.set(
            1,
            call::call(rt, roots[0], &[], Value::NONE).expect("exception"),
        );
        roots.set(2, dict::new(rt).expect("state"));
        let source = intern::intern_static(rt, "source").expect("name");
        attrs::generic_setattr(rt, roots[1], source, Some(roots[2])).expect("source");
        let state = Gc::<Dict>::downcast(roots[2]).expect("dict");
        for (name, value) in [("alpha", small(1)), ("gamma", small(3))] {
            let key = intern::intern_static(rt, name).expect("name");
            dict::setitem(rt, state, key, value).expect("state item");
        }
        invoke(rt, roots[1], "__setstate__", &[roots[2]]);
        assert_eq!(get(rt, roots[1], "alpha"), small(1));
        assert_eq!(get(rt, roots[1], "beta"), small(2));
        let gamma = intern::intern_static(rt, "gamma").expect("name");
        assert_eq!(
            attribute::getattr_opt(rt, roots[1], gamma).expect("lookup"),
            None
        );
    });
}

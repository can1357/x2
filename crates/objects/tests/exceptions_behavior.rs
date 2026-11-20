//! CPython 3.14 exception construction, attributes, chaining and lazy errors.

mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::container;
use objects::dict::{self, Dict};
use objects::exceptions;
use objects::instance;
use objects::int;
use objects::mro;
use objects::repr;
use objects::string;
use objects::tuple;
use objects::typeops::{self, StaticTypeSpec};
use objects::{BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, Type, TypeFlags};

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}

fn construct(rt: &mut Rt, class: BuiltinType, args: &[Value]) -> Value {
    let class = rt.ty(class).value(rt);
    call::call(rt, class, args, Value::NONE).expect("exception construction")
}

fn get(rt: &mut Rt, object: Value, name: &str) -> Value {
    let name = text(rt, name);
    attribute::getattr(rt, object, name).expect("exception member")
}

fn set(rt: &mut Rt, object: Value, name: &str, value: Value) {
    let name = text(rt, name);
    attribute::setattr(rt, object, name, value).expect("set exception member");
}

fn method(rt: &mut Rt, object: Value, name: &str, args: &[Value]) -> Value {
    let method = get(rt, object, name);
    call::call(rt, method, args, Value::NONE).expect("exception method")
}

#[test]
fn zero_one_and_many_arguments_across_the_hierarchy() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 4, |rt, roots| {
        roots.set(0, text(rt, "x"));
        roots.set(1, text(rt, "y"));
        roots.set(2, text(rt, "z"));
        for &exception in Exc::ALL {
            let builtin = exception.builtin();
            let name = builtin.spec().name;
            for count in [0, 1, 3] {
                if matches!(
                    builtin,
                    BuiltinType::UnicodeEncodeError
                        | BuiltinType::UnicodeDecodeError
                        | BuiltinType::UnicodeTranslateError
                        | BuiltinType::BaseExceptionGroup
                        | BuiltinType::ExceptionGroup
                ) {
                    let class = rt.ty(builtin).value(rt);
                    assert!(call::call(rt, class, &roots[..count], Value::NONE).is_err());
                    assert!(rt.catch(Exc::TypeError));
                    continue;
                }
                roots.set(3, construct(rt, builtin, &roots[..count]));
                let value = roots[3];
                let rendered = support::text(repr::to_str(rt, value).expect("str(exception)"));
                let represented = support::text(repr::repr(rt, value).expect("repr(exception)"));
                let is_os = mro::is_subtype(rt.type_of(value), rt.ty(BuiltinType::OSError));
                let is_syntax = mro::is_subtype(rt.type_of(value), rt.ty(BuiltinType::SyntaxError));
                let expected_str = match count {
                    0 if is_syntax => "None",
                    0 => "",
                    1 if builtin == BuiltinType::KeyError => "'x'",
                    1 => "x",
                    _ if is_os => "[Errno x] y: 'z'",
                    _ if is_syntax => "x",
                    _ => "('x', 'y', 'z')",
                };
                let suffix = match count {
                    0 => "()",
                    1 => "('x')",
                    _ if is_os => "('x', 'y')",
                    _ => "('x', 'y', 'z')",
                };
                assert_eq!(rendered, expected_str, "{name}, argc={count}");
                assert_eq!(represented, format!("{name}{suffix}"));
            }
        }
    });
}

#[test]
fn lazy_argument_forms_and_emergency_memory_error() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 4, |rt, roots| {
        let class = rt.ty(BuiltinType::ValueError);
        roots.set(
            0,
            exceptions::materialize(rt, class, ErrArg::Empty).expect("empty"),
        );
        assert_eq!(
            support::text(repr::repr(rt, roots[0]).expect("repr")),
            "ValueError()"
        );
        roots.set(
            0,
            exceptions::materialize(rt, class, ErrArg::Static("static")).expect("static"),
        );
        assert_eq!(
            support::text(repr::to_str(rt, roots[0]).expect("str")),
            "static"
        );
        roots.set(
            0,
            exceptions::materialize(rt, class, ErrArg::Text("owned".into())).expect("text"),
        );
        assert_eq!(
            support::text(repr::to_str(rt, roots[0]).expect("str")),
            "owned"
        );
        roots.set(1, text(rt, "key"));
        let key_error = rt.ty(BuiltinType::KeyError);
        roots.set(
            0,
            exceptions::materialize(rt, key_error, ErrArg::Value(roots[1])).expect("value"),
        );
        assert_eq!(
            support::text(repr::to_str(rt, roots[0]).expect("str")),
            "'key'"
        );
        roots.set(
            2,
            tuple::from_slice(rt, &[roots[1], Value::TRUE]).expect("args tuple"),
        );
        roots.set(
            0,
            exceptions::materialize(rt, class, ErrArg::Args(roots[2])).expect("args"),
        );
        assert_eq!(
            support::text(repr::repr(rt, roots[0]).expect("repr")),
            "ValueError('key', True)"
        );
        let memory_error = rt.ty(BuiltinType::MemoryError);
        roots.set(
            3,
            exceptions::materialize(rt, memory_error, ErrArg::Static("ignored"))
                .expect("memory error"),
        );
        assert_eq!(roots[3], rt.shared().consts.memory_error);
        let _ = rt.raise(Exc::StopIteration, roots[1]);
        roots.set(0, rt.take_exception());
        assert_eq!(get(rt, roots[0], "value"), roots[1]);
        assert!(!rt.is_pending());
    });
}

#[test]
fn chaining_notes_args_and_clearing_tracebacks() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 5, |rt, roots| {
        roots.set(0, construct(rt, BuiltinType::Exception, &[]));
        roots.set(1, construct(rt, BuiltinType::ValueError, &[]));
        assert_eq!(get(rt, roots[0], "__cause__"), Value::NONE);
        assert_eq!(get(rt, roots[0], "__context__"), Value::NONE);
        assert_eq!(get(rt, roots[0], "__suppress_context__"), Value::FALSE);
        set(rt, roots[0], "__cause__", roots[1]);
        assert_eq!(get(rt, roots[0], "__cause__"), roots[1]);
        assert_eq!(get(rt, roots[0], "__suppress_context__"), Value::TRUE);
        set(rt, roots[0], "__context__", roots[1]);
        set(rt, roots[0], "__cause__", Value::NONE);
        assert_eq!(get(rt, roots[0], "__context__"), roots[1]);
        for name in ["__cause__", "__context__"] {
            let name = text(rt, name);
            assert!(attribute::setattr(rt, roots[0], name, Value::TRUE).is_err());
            assert!(rt.catch(Exc::TypeError));
            assert!(attribute::delattr(rt, roots[0], name).is_err());
            assert!(rt.catch(Exc::TypeError));
        }
        assert_eq!(
            method(rt, roots[0], "with_traceback", &[Value::NONE]),
            roots[0]
        );
        assert_eq!(get(rt, roots[0], "__traceback__"), Value::NONE);
        roots.set(3, text(rt, "a note"));
        assert_eq!(method(rt, roots[0], "add_note", &[roots[3]]), Value::NONE);
        roots.set(4, get(rt, roots[0], "__notes__"));
        assert_eq!(container::len(rt, roots[4]).expect("notes length"), 1);
        set(rt, roots[0], "__notes__", Value::NONE);
        let add = get(rt, roots[0], "add_note");
        assert!(call::call(rt, add, &[roots[3]], Value::NONE).is_err());
        assert!(rt.catch(Exc::TypeError));
        set(rt, roots[0], "args", roots[3]);
        roots.set(4, get(rt, roots[0], "args"));
        assert_eq!(container::len(rt, roots[4]).expect("args length"), 6);
    });
}

fn assert_traceback_error<T>(rt: &mut Rt, result: PyResult<T>, message: &str) {
    assert!(result.is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    let error = rt.take_exception();
    assert_eq!(
        support::text(repr::to_str(rt, error).expect("error message")),
        message
    );
}

fn assert_invalid_tracebacks(rt: &mut Rt, error: Value, invalids: &[Value], previous: Value) {
    let method = get(rt, error, "with_traceback");
    let name = text(rt, "__traceback__");
    for &invalid in invalids {
        let result = call::call(rt, method, &[invalid], Value::NONE);
        assert_traceback_error(rt, result, "__traceback__ must be a traceback or None");
        let result = attribute::setattr(rt, error, name, invalid);
        assert_traceback_error(rt, result, "__traceback__ must be a traceback or None");
        assert_eq!(get(rt, error, "__traceback__"), previous);
    }
}

#[test]
fn traceback_registration_validates_values_and_preserves_the_previous_traceback() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, roots| {
        roots.set(0, construct(rt, BuiltinType::ValueError, &[]));
        roots.set(1, text(rt, "bad"));
        let traceback_name = text(rt, "__traceback__");
        let object_type = rt.ty(BuiltinType::Object);
        roots.set(
            2,
            instance::new(rt, object_type).expect("unrelated instance"),
        );
        let invalids = [
            Value::int(42).expect("small int"),
            roots[1],
            roots[0],
            roots[2],
        ];
        // Without an interpreter, only None is a valid traceback.
        assert_invalid_tracebacks(rt, roots[0], &invalids, Value::NONE);
        assert_eq!(
            method(rt, roots[0], "with_traceback", &[Value::NONE]),
            roots[0]
        );
        let ty = typeops::new_static_type(
            rt,
            &StaticTypeSpec {
                name: "traceback",
                module: "test",
                doc: None,
                layout: instance::layout(0),
                flags: TypeFlags::BASE_TYPE,
                methods: &[],
            },
            &[],
        )
        .expect("embedding traceback type");
        rt.set_traceback_type(ty);
        rt.collect();
        roots.set(
            3,
            instance::new(rt, ty).expect("registered traceback instance"),
        );
        assert_eq!(
            method(rt, roots[0], "with_traceback", &[roots[3]]),
            roots[0]
        );
        assert_eq!(get(rt, roots[0], "__traceback__"), roots[3]);
        let child_name = text(rt, "TracebackChild");
        let base = ty.value(rt);
        let bases = tuple::from_slice(rt, &[base]).expect("bases");
        let namespace = dict::new(rt).expect("namespace");
        let metatype = rt.ty(BuiltinType::Type);
        roots.set(
            4,
            typeops::call_type(rt, metatype, &[child_name, bases, namespace], Value::NONE)
                .expect("traceback subclass"),
        );
        let child_ty = Gc::<Type>::downcast(roots[4]).expect("type");
        roots.set(
            5,
            instance::new(rt, child_ty).expect("traceback subclass instance"),
        );
        set(rt, roots[0], "__traceback__", roots[5]);
        assert_eq!(get(rt, roots[0], "__traceback__"), roots[5]);
        assert_invalid_tracebacks(rt, roots[0], &invalids, roots[5]);
        let result = attribute::delattr(rt, roots[0], traceback_name);
        assert_traceback_error(rt, result, "__traceback__ may not be deleted");
        assert_eq!(get(rt, roots[0], "__traceback__"), roots[5]);
        set(rt, roots[0], "__traceback__", Value::NONE);
        assert_eq!(get(rt, roots[0], "__traceback__"), Value::NONE);
    });
}

#[test]
fn keyword_only_members_and_subclass_instance_attributes() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 7, |rt, roots| {
        roots.set(0, text(rt, "message"));
        roots.set(1, text(rt, "symbol"));
        roots.set(2, text(rt, "name"));
        roots.set(
            3,
            tuple::from_slice(rt, &[roots[2]]).expect("keyword tuple"),
        );
        for builtin in [
            BuiltinType::NameError,
            BuiltinType::AttributeError,
            BuiltinType::ImportError,
        ] {
            let class = rt.ty(builtin).value(rt);
            roots.set(
                4,
                call::call(rt, class, &[roots[0], roots[1]], roots[3])
                    .expect("keyword construction"),
            );
            assert_eq!(get(rt, roots[4], "name"), roots[1]);
            method(rt, roots[4], "__init__", &[roots[0]]);
            assert_eq!(get(rt, roots[4], "name"), Value::NONE);
        }
        roots.set(2, text(rt, "obj"));
        roots.set(
            3,
            tuple::from_slice(rt, &[roots[2]]).expect("keyword tuple"),
        );
        let attribute_error = rt.ty(BuiltinType::AttributeError).value(rt);
        roots.set(
            4,
            call::call(rt, attribute_error, &[roots[0], Value::TRUE], roots[3])
                .expect("obj keyword"),
        );
        assert_eq!(get(rt, roots[4], "obj"), Value::TRUE);
        roots.set(2, text(rt, "path"));
        roots.set(5, text(rt, "name_from"));
        roots.set(
            3,
            tuple::from_slice(rt, &[roots[2], roots[5]]).expect("keyword tuple"),
        );
        let import_error = rt.ty(BuiltinType::ImportError).value(rt);
        roots.set(
            4,
            call::call(
                rt,
                import_error,
                &[roots[0], roots[1], Value::TRUE],
                roots[3],
            )
            .expect("import keywords"),
        );
        assert_eq!(get(rt, roots[4], "path"), roots[1]);
        assert_eq!(get(rt, roots[4], "name_from"), Value::TRUE);
        assert_eq!(get(rt, roots[4], "msg"), roots[0]);
        roots.set(4, dict::new(rt).expect("namespace"));
        let exception_class = rt.ty(BuiltinType::Exception).value(rt);
        roots.set(5, tuple::from_slice(rt, &[exception_class]).expect("bases"));
        roots.set(6, text(rt, "CustomError"));
        let type_type = rt.ty(BuiltinType::Type);
        let class = typeops::call_type(rt, type_type, &[roots[6], roots[5], roots[4]], Value::NONE)
            .expect("exception subclass");
        roots.set(5, class);
        let class = Gc::<Type>::downcast(class).expect("class");
        roots.set(
            6,
            exceptions::materialize(rt, class, ErrArg::Value(roots[0]))
                .expect("subclass materialization"),
        );
        set(rt, roots[6], "extra", roots[1]);
        assert_eq!(get(rt, roots[6], "extra"), roots[1]);
        let dictionary = get(rt, roots[6], "__dict__");
        let dictionary = Gc::<Dict>::downcast(dictionary).expect("instance dictionary");
        let key = text(rt, "extra");
        assert_eq!(
            dict::lookup(rt, dictionary, key).expect("lookup"),
            Some(roots[1])
        );
        assert_eq!(
            support::text(repr::repr(rt, roots[6]).expect("repr")),
            "CustomError('message')"
        );
    });
}

#[test]
fn stop_iteration_and_system_exit_members_do_not_track_later_args_assignment() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let one = int::from_i64(rt, 1).expect("int");
    let two = int::from_i64(rt, 2).expect("int");
    let stop = construct(rt, BuiltinType::StopIteration, &[one, two]);
    assert_eq!(get(rt, stop, "value"), one);
    let exit = construct(rt, BuiltinType::SystemExit, &[one, two]);
    let code = get(rt, exit, "code");
    assert_eq!(container::len(rt, code).expect("code tuple"), 2);
    let empty = rt.shared().consts.empty_tuple;
    set(rt, stop, "args", empty);
    assert_eq!(get(rt, stop, "value"), one);
    method(rt, exit, "__init__", &[]);
    assert_eq!(get(rt, exit, "code"), code);
}

fn derive(rt: &mut Rt, bases: &[BuiltinType]) -> PyResult<Value> {
    let bases: Vec<Value> = bases.iter().map(|&base| rt.ty(base).value(rt)).collect();
    let bases = tuple::from_slice(rt, &bases)?;
    let name = text(rt, "X");
    let namespace = dict::new(rt)?;
    let metatype = rt.ty(BuiltinType::Type).value(rt);
    call::call(rt, metatype, &[name, bases, namespace], Value::NONE)
}

#[test]
fn builtin_exceptions_with_members_have_distinct_layouts() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for bases in [
        [BuiltinType::OSError, BuiltinType::StopIteration],
        [BuiltinType::StopIteration, BuiltinType::SystemExit],
        [BuiltinType::SyntaxError, BuiltinType::UnicodeDecodeError],
        [BuiltinType::ImportError, BuiltinType::BaseExceptionGroup],
    ] {
        assert!(derive(rt, &bases).is_err(), "{bases:?}");
        assert!(rt.catch(Exc::TypeError), "{bases:?}");
    }
    for bases in [
        [BuiltinType::FileNotFoundError, BuiltinType::Exception],
        [BuiltinType::ValueError, BuiltinType::KeyError],
        [BuiltinType::UnicodeError, BuiltinType::OSError],
        [BuiltinType::ModuleNotFoundError, BuiltinType::ImportError],
        [BuiltinType::AttributeError, BuiltinType::UnicodeError],
        [BuiltinType::ImportError, BuiltinType::UnicodeError],
        [BuiltinType::SyntaxError, BuiltinType::UnicodeError],
    ] {
        let class = derive(rt, &bases).expect("compatible bases");
        let message = text(rt, "m");
        let instance = call::call(rt, class, &[message], Value::NONE).expect("instance");
        let args = get(rt, instance, "args");
        assert_eq!(
            tuple::len(Gc::downcast(args).expect("args tuple")),
            1,
            "{bases:?}"
        );
    }
    let errno = int::from_i64(rt, 2).expect("errno");
    let message = text(rt, "missing");
    let error = construct(rt, BuiltinType::FileNotFoundError, &[errno, message]);
    assert_eq!(get(rt, error, "errno"), errno);
    assert_eq!(get(rt, error, "strerror"), message);
    runtime.verify_heap();
}

#[test]
fn constructor_args_survive_the_skipped_base_init() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let one = int::from_i64(rt, 1).expect("int");
    let two = text(rt, "two");
    let error = construct(rt, BuiltinType::ValueError, &[one, two]);
    let args = get(rt, error, "args");
    let args = Gc::downcast(args).expect("args tuple");
    assert_eq!((tuple::item(args, 0), tuple::item(args, 1)), (one, two));
    let empty = construct(rt, BuiltinType::RuntimeError, &[]);
    let args = get(rt, empty, "args");
    assert_eq!(tuple::len(Gc::downcast(args).expect("args tuple")), 0);
    // Keywords still reach BaseException.__init__, which rejects them.
    let class = rt.ty(BuiltinType::ValueError).value(rt);
    let keyword = text(rt, "x");
    let names = tuple::from_slice(rt, &[keyword]).expect("kwnames");
    assert!(call::call(rt, class, &[one], names).is_err());
    assert!(rt.catch(Exc::TypeError));
}

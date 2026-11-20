//! Specialized exception fields and reference-interpreter messages.

mod support;

use abi::Value;
use objects::attribute;
use objects::bytes;
use objects::call;
use objects::container;
use objects::int;
use objects::repr;
use objects::string;
use objects::tuple;
use objects::{BuiltinType, Exc, Rt};

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}

fn construct(rt: &mut Rt, builtin: BuiltinType, args: &[Value]) -> Value {
    let class = rt.ty(builtin).value(rt);
    call::call(rt, class, args, Value::NONE).expect("exception construction")
}

fn get(rt: &mut Rt, object: Value, name: &str) -> Value {
    let name = text(rt, name);
    attribute::getattr(rt, object, name).expect("member")
}

fn set(rt: &mut Rt, object: Value, name: &str, value: Value) {
    let name = text(rt, name);
    attribute::setattr(rt, object, name, value).expect("set member");
}

#[test]
fn errno_mapping_and_oserror_filenames() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 5, |rt, roots| {
        roots.set(0, text(rt, "message"));
        roots.set(1, text(rt, "old"));
        roots.set(2, text(rt, "new"));
        let cases = [
            (2, BuiltinType::FileNotFoundError),
            (1, BuiltinType::PermissionError),
            (13, BuiltinType::PermissionError),
            (3, BuiltinType::ProcessLookupError),
            (4, BuiltinType::InterruptedError),
            (10, BuiltinType::ChildProcessError),
            (17, BuiltinType::FileExistsError),
            (20, BuiltinType::NotADirectoryError),
            (21, BuiltinType::IsADirectoryError),
            (32, BuiltinType::BrokenPipeError),
            (999, BuiltinType::OSError),
        ];
        for (errno, expected) in cases {
            let errno = int::from_i64(rt, errno).expect("errno");
            roots.set(
                3,
                construct(
                    rt,
                    BuiltinType::OSError,
                    &[errno, roots[0], roots[1], Value::NONE, roots[2]],
                ),
            );
            assert_eq!(rt.type_of(roots[3]), rt.ty(expected));
            assert_eq!(get(rt, roots[3], "errno"), errno);
            assert_eq!(get(rt, roots[3], "strerror"), roots[0]);
            assert_eq!(get(rt, roots[3], "filename"), roots[1]);
            assert_eq!(get(rt, roots[3], "filename2"), roots[2]);
            roots.set(4, get(rt, roots[3], "args"));
            assert_eq!(container::len(rt, roots[4]).expect("args length"), 2);
        }
        let two = int::from_i64(rt, 2).expect("errno");
        roots.set(
            3,
            construct(
                rt,
                BuiltinType::OSError,
                &[two, roots[0], roots[1], Value::NONE, roots[2]],
            ),
        );
        assert_eq!(
            support::text(repr::to_str(rt, roots[3]).expect("str")),
            "[Errno 2] message: 'old' -> 'new'"
        );
        let three = int::from_i64(rt, 3).expect("written");
        roots.set(
            3,
            construct(rt, BuiltinType::BlockingIOError, &[two, roots[0], three]),
        );
        assert_eq!(get(rt, roots[3], "characters_written"), three);
        assert_eq!(get(rt, roots[3], "filename"), Value::NONE);
        assert_eq!(
            support::text(repr::to_str(rt, roots[3]).expect("str")),
            "[Errno 2] message"
        );
        roots.set(
            3,
            construct(rt, BuiltinType::OSError, &[two, roots[0], Value::NONE]),
        );
        roots.set(4, get(rt, roots[3], "args"));
        assert_eq!(container::len(rt, roots[4]).expect("args length"), 3);
        let written = text(rt, "characters_written");
        assert!(attribute::getattr(rt, roots[3], written).is_err());
        assert!(rt.catch(Exc::AttributeError));
    });
}

#[test]
fn every_errno_mapping_preserves_explicit_subclass_constructors() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let message = text(rt, "error");
    let common = [
        (10, BuiltinType::ChildProcessError),
        (32, BuiltinType::BrokenPipeError),
        (17, BuiltinType::FileExistsError),
        (2, BuiltinType::FileNotFoundError),
        (4, BuiltinType::InterruptedError),
        (21, BuiltinType::IsADirectoryError),
        (20, BuiltinType::NotADirectoryError),
        (13, BuiltinType::PermissionError),
        (1, BuiltinType::PermissionError),
        (3, BuiltinType::ProcessLookupError),
    ];
    #[cfg(target_os = "macos")]
    let network = [
        (35, BuiltinType::BlockingIOError),
        (36, BuiltinType::BlockingIOError),
        (37, BuiltinType::BlockingIOError),
        (58, BuiltinType::BrokenPipeError),
        (53, BuiltinType::ConnectionAbortedError),
        (61, BuiltinType::ConnectionRefusedError),
        (54, BuiltinType::ConnectionResetError),
        (60, BuiltinType::TimeoutError),
    ];
    #[cfg(not(target_os = "macos"))]
    let network = [
        (11, BuiltinType::BlockingIOError),
        (114, BuiltinType::BlockingIOError),
        (115, BuiltinType::BlockingIOError),
        (108, BuiltinType::BrokenPipeError),
        (103, BuiltinType::ConnectionAbortedError),
        (111, BuiltinType::ConnectionRefusedError),
        (104, BuiltinType::ConnectionResetError),
        (110, BuiltinType::TimeoutError),
    ];
    for (errno, class) in common.into_iter().chain(network) {
        let errno = int::from_i64(rt, errno).expect("errno");
        let exception = construct(rt, BuiltinType::OSError, &[errno, message]);
        assert!(rt.is_exact(exception, class));
        let explicit = construct(rt, BuiltinType::OSError, &[errno]);
        assert!(rt.is_exact(explicit, BuiltinType::OSError));
        let explicit = construct(rt, BuiltinType::PermissionError, &[errno, message]);
        assert!(rt.is_exact(explicit, BuiltinType::PermissionError));
    }
}

#[test]
fn syntax_locations_and_argument_forms() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 7, |rt, roots| {
        roots.set(0, text(rt, "invalid syntax"));
        roots.set(1, text(rt, "/tmp/source.py"));
        roots.set(2, text(rt, "bad text"));
        let line = int::from_i64(rt, 12).expect("line");
        let column = int::from_i64(rt, 4).expect("column");
        let end_line = int::from_i64(rt, 13).expect("end line");
        let end_column = int::from_i64(rt, 8).expect("end column");
        roots.set(
            3,
            tuple::from_slice(
                rt,
                &[roots[1], line, column, roots[2], end_line, end_column],
            )
            .expect("location tuple"),
        );
        roots.set(
            4,
            construct(rt, BuiltinType::SyntaxError, &[roots[0], roots[3]]),
        );
        for (name, expected) in [
            ("msg", roots[0]),
            ("filename", roots[1]),
            ("lineno", line),
            ("offset", column),
            ("text", roots[2]),
            ("end_lineno", end_line),
            ("end_offset", end_column),
            ("print_file_and_line", Value::NONE),
            ("_metadata", Value::NONE),
        ] {
            assert_eq!(get(rt, roots[4], name), expected);
        }
        assert_eq!(
            support::text(repr::to_str(rt, roots[4]).expect("str")),
            "invalid syntax (source.py, line 12)"
        );
        set(rt, roots[4], "filename", Value::NONE);
        assert_eq!(
            support::text(repr::to_str(rt, roots[4]).expect("str")),
            "invalid syntax (line 12)"
        );
        roots.set(5, construct(rt, BuiltinType::SyntaxError, &[]));
        assert_eq!(
            support::text(repr::to_str(rt, roots[5]).expect("str")),
            "None"
        );
        roots.set(
            6,
            tuple::from_slice(rt, &[roots[1], line, column, roots[2], end_line])
                .expect("incomplete location"),
        );
        let class = rt.ty(BuiltinType::SyntaxError).value(rt);
        assert!(call::call(rt, class, &[roots[0], roots[6]], Value::NONE).is_err());
        assert!(rt.catch(Exc::TypeError));
        roots.set(
            6,
            tuple::from_slice(rt, &[roots[1]]).expect("short location"),
        );
        assert!(call::call(rt, class, &[roots[0], roots[6]], Value::NONE).is_err());
        assert!(rt.catch(Exc::TypeError));
    });
}

#[test]
fn unicode_constructor_fields_messages_and_invalid_attributes() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 7, |rt, roots| {
        roots.set(0, text(rt, "ascii"));
        roots.set(
            1,
            string::from_code_points(rt, &[0x61, 0x20ac, 0x1f600]).expect("unicode text"),
        );
        roots.set(2, text(rt, "ordinal not in range(128)"));
        let zero = int::from_i64(rt, 0).expect("zero");
        let one = int::from_i64(rt, 1).expect("one");
        let two = int::from_i64(rt, 2).expect("two");
        let three = int::from_i64(rt, 3).expect("three");
        roots.set(
            3,
            construct(
                rt,
                BuiltinType::UnicodeEncodeError,
                &[roots[0], roots[1], one, two, roots[2]],
            ),
        );
        assert_eq!(
            support::text(repr::to_str(rt, roots[3]).expect("str")),
            "'ascii' codec can't encode character '\\u20ac' in position 1: ordinal not in range(128)"
        );
        for (name, expected) in [
            ("encoding", roots[0]),
            ("object", roots[1]),
            ("start", one),
            ("end", two),
            ("reason", roots[2]),
        ] {
            assert_eq!(get(rt, roots[3], name), expected);
        }
        set(rt, roots[3], "start", two);
        set(rt, roots[3], "end", three);
        assert_eq!(
            support::text(repr::to_str(rt, roots[3]).expect("str")),
            "'ascii' codec can't encode character '\\U0001f600' in position 2: ordinal not in range(128)"
        );
        roots.set(4, bytes::from_bytes(rt, &[0xff, 0xfe]).expect("bytes"));
        roots.set(5, text(rt, "invalid start byte"));
        roots.set(
            6,
            construct(
                rt,
                BuiltinType::UnicodeDecodeError,
                &[roots[0], roots[4], zero, one, roots[5]],
            ),
        );
        assert_eq!(
            support::text(repr::to_str(rt, roots[6]).expect("str")),
            "'ascii' codec can't decode byte 0xff in position 0: invalid start byte"
        );
        set(rt, roots[6], "end", two);
        assert_eq!(
            support::text(repr::to_str(rt, roots[6]).expect("str")),
            "'ascii' codec can't decode bytes in position 0-1: invalid start byte"
        );
        roots.set(
            6,
            construct(
                rt,
                BuiltinType::UnicodeTranslateError,
                &[roots[1], one, two, roots[5]],
            ),
        );
        assert_eq!(get(rt, roots[6], "encoding"), Value::NONE);
        assert_eq!(
            support::text(repr::to_str(rt, roots[6]).expect("str")),
            "can't translate character '\\u20ac' in position 1: invalid start byte"
        );
        let start_name = text(rt, "start");
        assert!(attribute::setattr(rt, roots[6], start_name, Value::NONE).is_err());
        assert!(rt.catch(Exc::TypeError));
        assert!(attribute::delattr(rt, roots[6], start_name).is_err());
        assert!(rt.catch(Exc::TypeError));
        set(rt, roots[6], "object", Value::NONE);
        assert!(repr::to_str(rt, roots[6]).is_err());
        assert!(rt.catch(Exc::TypeError));
        let class = rt.ty(BuiltinType::UnicodeEncodeError).value(rt);
        assert!(call::call(rt, class, &[], Value::NONE).is_err());
        assert!(rt.catch(Exc::TypeError));
    });
}

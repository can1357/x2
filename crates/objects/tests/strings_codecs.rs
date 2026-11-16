//! Tests string codecs.

mod support;

use abi::Value;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, bytes, container, string, tuple, typeops,
};

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("string allocation")
}
fn encoded(rt: &mut Rt, points: &[u32], encoding: &str, errors: &str) -> PyResult<Vec<u8>> {
    let source = string::from_code_points(rt, points)?;
    let encoding = text(rt, encoding);
    let errors = text(rt, errors);
    string::encode(rt, Gc::downcast(source).expect("str"), encoding, errors)
}

#[test]
fn builtin_codec_names_endianness_and_escape_formats() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (encoding, expected) in [
        ("UTF 8", &[0x41, 0xC3, 0xA9, 0xF0, 0x9F, 0x98, 0x80][..]),
        (
            "utf-8-sig",
            &[0xEF, 0xBB, 0xBF, 0x41, 0xC3, 0xA9, 0xF0, 0x9F, 0x98, 0x80][..],
        ),
        (
            "utf-16",
            &[0xFF, 0xFE, 0x41, 0, 0xE9, 0, 0x3D, 0xD8, 0, 0xDE][..],
        ),
        ("utf_16_le", &[0x41, 0, 0xE9, 0, 0x3D, 0xD8, 0, 0xDE][..]),
        ("utf-16-be", &[0, 0x41, 0, 0xE9, 0xD8, 0x3D, 0xDE, 0][..]),
        (
            "utf-32",
            &[
                0xFF, 0xFE, 0, 0, 0x41, 0, 0, 0, 0xE9, 0, 0, 0, 0, 0xF6, 1, 0,
            ][..],
        ),
        (
            "utf-32-be",
            &[0, 0, 0, 0x41, 0, 0, 0, 0xE9, 0, 1, 0xF6, 0][..],
        ),
    ] {
        assert_eq!(
            encoded(rt, &[65, 0xE9, 0x1F600], encoding, "strict").expect("encode"),
            expected
        );
    }
    for name in [
        "latin1",
        "latin-1",
        "iso-8859-1",
        "l1",
        "cp819",
        "csisolatin1",
    ] {
        assert_eq!(
            encoded(rt, &[65, 0xFF], name, "strict").expect("Latin-1 alias"),
            [65, 255]
        );
    }
    for name in ["ascii", "us-ascii", "ANSI_X3.4-1968", "646", "csascii"] {
        assert_eq!(
            encoded(rt, &[65], name, "strict").expect("ASCII alias"),
            [65]
        );
    }
    assert_eq!(
        encoded(rt, &[0x20AC, 0x2019, 0xFF], "windows-1252", "strict").expect("CP1252"),
        [0x80, 0x92, 0xFF]
    );
    assert_eq!(
        encoded(
            rt,
            &[39, 92, 0, 9, 10, 13, 0xE9, 0xD800, 0x1F600],
            "unicode_escape",
            "strict"
        )
        .expect("escape"),
        b"'\\\\\\x00\\t\\n\\r\\xe9\\ud800\\U0001f600"
    );
    assert_eq!(
        encoded(
            rt,
            &[92, 0, 0xE9, 0xD800, 0x1F600],
            "raw_unicode_escape",
            "strict"
        )
        .expect("raw escape"),
        b"\\\0\xe9\\ud800\\U0001f600"
    );
}

#[test]
fn standard_encoding_error_handlers_and_surrogates() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (errors, expected) in [
        ("ignore", &b"A"[..]),
        ("replace", &b"A??"[..]),
        ("backslashreplace", &b"A\\xe9\\u2603"[..]),
        ("xmlcharrefreplace", &b"A&#233;&#9731;"[..]),
        (
            "namereplace",
            &b"A\\N{LATIN SMALL LETTER E WITH ACUTE}\\N{SNOWMAN}"[..],
        ),
    ] {
        assert_eq!(
            encoded(rt, &[65, 0xE9, 0x2603], "ascii", errors).expect("error handler"),
            expected
        );
    }
    assert_eq!(
        encoded(rt, &[0xDC80, 0xDCFF], "utf-8", "surrogateescape").expect("surrogateescape"),
        [128, 255]
    );
    assert_eq!(
        encoded(rt, &[0xDC80, 0xDCFF], "ascii", "surrogateescape").expect("ASCII surrogateescape"),
        [128, 255]
    );
    assert_eq!(
        encoded(rt, &[0xD800], "utf-8", "surrogatepass").expect("UTF8 surrogatepass"),
        [0xED, 0xA0, 0x80]
    );
    assert_eq!(
        encoded(rt, &[0xD800], "utf-16-le", "surrogatepass").expect("UTF16 surrogatepass"),
        [0, 0xD8]
    );
    assert_eq!(
        encoded(rt, &[0xD800], "utf-32-le", "surrogatepass").expect("UTF32 surrogatepass"),
        [0, 0xD8, 0, 0]
    );
    assert_eq!(
        encoded(rt, &[0xD800], "ascii", "namereplace").expect("unnamed replacement"),
        b"\\ud800"
    );
    assert!(encoded(rt, &[0xDC80], "utf-16-le", "surrogateescape").is_err());
    assert!(rt.catch(Exc::UnicodeEncodeError));
    runtime.verify_heap();
}

#[test]
fn unicode_encode_errors_preserve_object_range_and_reason() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (encoding, errors, expected_start, expected_end, expected_label, expected_reason) in [
        ("utf-8", "strict", 1, 3, "utf-8", "surrogates not allowed"),
        (
            "utf-8-sig",
            "strict",
            1,
            3,
            "utf-8",
            "surrogates not allowed",
        ),
        (
            "utf-8",
            "surrogateescape",
            2,
            3,
            "utf-8",
            "surrogates not allowed",
        ),
        (
            "ascii",
            "strict",
            1,
            5,
            "ascii",
            "ordinal not in range(128)",
        ),
        (
            "latin-1",
            "strict",
            1,
            3,
            "latin-1",
            "ordinal not in range(256)",
        ),
        ("utf-16", "strict", 1, 2, "utf-16", "surrogates not allowed"),
        (
            "cp1252",
            "surrogateescape",
            1,
            3,
            "charmap",
            "character maps to <undefined>",
        ),
    ] {
        assert!(encoded(rt, &[65, 0xDC80, 0xD800, 0xE9, 0x2603], encoding, errors).is_err());
        assert!(rt.pending_matches(Exc::UnicodeEncodeError));
        let arguments = match rt.pending_arg() {
            ErrArg::Args(value) => *value,
            _ => panic!("structured encoding error"),
        };
        let arguments = Gc::<tuple::Tuple>::downcast(arguments).expect("error args");
        let label = tuple::getitem(rt, arguments, Value::int(0).expect("small")).expect("label");
        assert_eq!(support::text(label), expected_label);
        let object = tuple::getitem(rt, arguments, Value::int(1).expect("small")).expect("object");
        assert_eq!(
            string::code_points(Gc::downcast(object).expect("str")).collect::<Vec<_>>(),
            [65, 0xDC80, 0xD800, 0xE9, 0x2603]
        );
        assert_eq!(
            tuple::getitem(rt, arguments, Value::int(2).expect("small")).expect("start"),
            Value::int(expected_start).expect("small")
        );
        assert_eq!(
            tuple::getitem(rt, arguments, Value::int(3).expect("small")).expect("end"),
            Value::int(expected_end).expect("small")
        );
        let reason = tuple::getitem(rt, arguments, Value::int(4).expect("small")).expect("reason");
        assert_eq!(support::text(reason), expected_reason);
        rt.clear_exception();
    }
}

#[test]
fn lazy_unknown_policies_unknown_encodings_and_str_decode_share_boundaries() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    assert_eq!(
        encoded(rt, &[65], "ascii", "not-a-handler").expect("unused handler"),
        [65]
    );
    assert!(encoded(rt, &[0xE9], "ascii", "not-a-handler").is_err());
    assert_eq!(
        support::describe_pending(rt),
        "LookupError: unknown error handler name 'not-a-handler'"
    );
    rt.clear_exception();
    for encoding in ["not-a-codec", "utf8-sig", "utf16le"] {
        assert!(encoded(rt, &[65], encoding, "strict").is_err());
        assert_eq!(
            support::describe_pending(rt),
            format!("LookupError: unknown encoding: {encoding}")
        );
        rt.clear_exception();
    }
    let source = bytes::from_bytes(rt, &[0xED, 0xA0, 0x80]).expect("bytes");
    let encoding = text(rt, "utf-8");
    let errors = text(rt, "surrogatepass");
    let class = rt.ty(BuiltinType::Str);
    let result = typeops::call_type(rt, class, &[source, encoding, errors], Value::NONE)
        .expect("str decode");
    assert_eq!(
        string::code_points(Gc::downcast(result).expect("str")).collect::<Vec<_>>(),
        [0xD800]
    );
    let source = bytes::from_bytes(rt, &[0x41, 0xFF]).expect("bytes");
    let errors = text(rt, "surrogateescape");
    let result = typeops::call_type(rt, class, &[source, encoding, errors], Value::NONE)
        .expect("str decode escape");
    assert_eq!(
        string::code_points(Gc::downcast(result).expect("str")).collect::<Vec<_>>(),
        [65, 0xDCFF]
    );
    let none = typeops::call_type(rt, class, &[Value::NONE], Value::NONE).expect("str None");
    assert_eq!(support::text(none), "None");
    assert_eq!(container::len(rt, none).expect("length"), 4);
    let encoding_name = text(rt, "encoding");
    let names = tuple::from_slice(rt, &[encoding_name]).expect("keyword names");
    let invalid = string::from_code_points(rt, &[117, 116, 102, 56, 0]).expect("NUL codec name");
    assert!(typeops::call_type(rt, class, &[invalid], names).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "ValueError: embedded null character"
    );
    rt.clear_exception();
    let invalid = string::from_code_points(rt, &[0xD800]).expect("surrogate codec name");
    assert!(typeops::call_type(rt, class, &[invalid], names).is_err());
    assert!(rt.catch(Exc::UnicodeEncodeError));
    runtime.verify_heap();
}

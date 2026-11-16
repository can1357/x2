//! Tests string codec error hooks.

mod support;

use abi::Value;
use objects::codec_registry::ErrorHandler::{
    BackslashReplace, NameReplace, Strict, SurrogateEscape, SurrogatePass,
};
use objects::codec_registry::{CodecHooks, ErrorHandler};
use objects::{BuiltinType, Exc, Gc, PyResult, Rt, attribute, bytes, call, int, string, typeops};

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("test string")
}

fn field(rt: &mut Rt, error: Value, name: &str) -> PyResult<Value> {
    let name = text(rt, name);
    attribute::getattr(rt, error, name)
}

fn registry_encode(
    rt: &mut Rt,
    _source: Value,
    _encoding: Value,
    _errors: Value,
) -> PyResult<Value> {
    bytes::from_bytes(rt, b"REGISTRY")
}

fn registry_decode(rt: &mut Rt, _data: Value, _encoding: Value, _errors: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::LookupError, "no decoder registered in encoder fixture"))
}

fn registry_error(rt: &mut Rt, name: &str, error: Value) -> PyResult<(Value, usize)> {
    // Both the original subject and the materialized exception must survive this.
    rt.collect();
    let end = field(rt, error, "end")?;
    let end = int::to_i64(end).expect("integer exception end") as usize;
    let (replacement, next) = match name {
        "raw" => (bytes::from_bytes(rt, b"Q")?, end),
        "raw_two" => (bytes::from_bytes(rt, b"XY")?, end),
        "raw_four" => (bytes::from_bytes(rt, b"XYZW")?, end),
        "latin" => (text(rt, "é"), end),
        "omega" => (text(rt, "Ω"), end),
        "skip" => {
            let source = field(rt, error, "object")?;
            let source = Gc::<string::Str>::downcast(source).expect("error object is str");
            (text(rt, "Q"), (end + 1).min(string::len(source)))
        }
        "strict" | "ignore" | "replace" | "backslashreplace" | "xmlcharrefreplace"
        | "namereplace" | "surrogateescape" | "surrogatepass" | "custom" => (text(rt, "Q"), end),
        _ => {
            return Err(rt.raise(
                Exc::LookupError,
                format_args!("unknown error handler name '{name}'"),
            ));
        }
    };
    Ok((replacement, next))
}

fn resize_decode_source(rt: &mut Rt, _name: &str, error: Value) -> PyResult<(Value, usize)> {
    rt.collect();
    let source = rt.ty(BuiltinType::UnicodeDecodeError).native_data.get();
    let name = text(rt, "append");
    let append = attribute::getattr(rt, source, name)?;
    call::call(
        rt,
        append,
        &[Value::int(65).expect("small byte")],
        Value::NONE,
    )?;
    let end = field(rt, error, "end")?;
    Ok((
        text(rt, "?"),
        int::to_i64(end).expect("integer end") as usize,
    ))
}

fn install(rt: &mut Rt) {
    rt.set_codec_hooks(CodecHooks {
        encode: registry_encode,
        decode: registry_decode,
        error: registry_error,
    });
}

fn encode(rt: &mut Rt, points: &[u32], encoding: &str, errors: &str) -> PyResult<Vec<u8>> {
    let source = string::from_code_points(rt, points)?;
    let encoding = text(rt, encoding);
    let errors = text(rt, errors);
    string::encode(rt, Gc::downcast(source).expect("str"), encoding, errors)
}

#[test]
fn str_decode_constructor_holds_bytearray_export_across_error_handlers() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let data = bytes::from_bytes(rt, &[0xFF]).expect("invalid UTF-8");
    let source = typeops::call_type(rt, rt.ty(BuiltinType::ByteArray), &[data], Value::NONE)
        .expect("bytearray");
    // Traced per-runtime metadata supplies the native test callback's closure context.
    let error_type = rt.ty(BuiltinType::UnicodeDecodeError);
    error_type.native_data.set(rt, error_type, source);
    rt.set_codec_hooks(CodecHooks {
        encode: registry_encode,
        decode: registry_decode,
        error: resize_decode_source,
    });
    let encoding = text(rt, "utf-8");
    let errors = text(rt, "resize_source");
    let result = typeops::call_type(
        rt,
        rt.ty(BuiltinType::Str),
        &[source, encoding, errors],
        Value::NONE,
    );
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(rt),
        "BufferError: Existing exports of data: object cannot be re-sized",
    );
    assert!(rt.catch(Exc::BufferError));
    assert_eq!(bytes::as_vec(source).expect("source bytes"), [0xFF]);

    // The failed constructor must release its lease before returning.
    let name = text(rt, "append");
    let append = attribute::getattr(rt, source, name).expect("append");
    call::call(
        rt,
        append,
        &[Value::int(65).expect("small byte")],
        Value::NONE,
    )
    .expect("resize after decode returns");
    assert_eq!(bytes::as_vec(source).expect("resized source"), [0xFF, 65]);

    let unsupported = typeops::call_type(
        rt,
        rt.ty(BuiltinType::Str),
        &[Value::int(1).expect("small"), encoding],
        Value::NONE,
    );
    assert!(unsupported.is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: decoding to str: need a bytes-like object, int found",
    );
    assert!(rt.catch(Exc::TypeError));
    runtime.verify_heap();
}

#[test]
fn measured_builtin_handler_overrides_follow_each_codec_family() {
    let mut hooked = support::Runtime::new();
    let mut native = support::Runtime::new();
    let rt = &mut *hooked;
    install(rt);
    for handler in ErrorHandler::ALL {
        rt.override_error_handler(handler);
    }
    // CPython 3.14.6: each name was registered to return ('Q', exc.end).
    // These are the handler names which actually invoked that registration.
    for (encoding, source, registered) in [
        (
            "ascii",
            &[65, 0x2603, 90][..],
            &[NameReplace, SurrogateEscape, SurrogatePass][..],
        ),
        (
            "latin-1",
            &[65, 0x2603, 90][..],
            &[NameReplace, SurrogateEscape, SurrogatePass][..],
        ),
        (
            "utf-8",
            &[65, 0xD800, 90][..],
            &[Strict, NameReplace, SurrogateEscape][..],
        ),
        (
            "utf-8-sig",
            &[65, 0xD800, 90][..],
            &[Strict, NameReplace, SurrogateEscape][..],
        ),
        ("utf-16", &[65, 0xD800, 90][..], &ErrorHandler::ALL[..]),
        ("utf-16-le", &[65, 0xD800, 90][..], &ErrorHandler::ALL[..]),
        ("utf-16-be", &[65, 0xD800, 90][..], &ErrorHandler::ALL[..]),
        ("utf-32", &[65, 0xD800, 90][..], &ErrorHandler::ALL[..]),
        ("utf-32-le", &[65, 0xD800, 90][..], &ErrorHandler::ALL[..]),
        ("utf-32-be", &[65, 0xD800, 90][..], &ErrorHandler::ALL[..]),
        (
            "cp1252",
            &[65, 0x2603, 90][..],
            &[
                BackslashReplace,
                NameReplace,
                SurrogateEscape,
                SurrogatePass,
            ][..],
        ),
        ("unicode_escape", &[65, 0xD800, 90][..], &[][..]),
        ("raw_unicode_escape", &[65, 0xD800, 90][..], &[][..]),
    ] {
        for handler in ErrorHandler::ALL {
            let actual = encode(rt, source, encoding, handler.name());
            if registered.contains(&handler) {
                let expected =
                    encode(&mut native, &[65, 81, 90], encoding, "strict").expect("Q replacement");
                assert_eq!(
                    actual.expect("registered handler"),
                    expected,
                    "{encoding} {}",
                    handler.name()
                );
            } else {
                let expected = encode(&mut native, source, encoding, handler.name());
                match (actual, expected) {
                    (Ok(actual), Ok(expected)) => {
                        assert_eq!(actual, expected, "{encoding} {}", handler.name());
                    }
                    (Err(_), Err(_)) => {
                        assert!(rt.catch(Exc::UnicodeEncodeError));
                        assert!(native.catch(Exc::UnicodeEncodeError));
                    }
                    (actual, expected) => panic!(
                        "{encoding} {}: actual {actual:?}, expected {expected:?}",
                        handler.name()
                    ),
                }
            }
        }
    }
    hooked.verify_heap();
    native.verify_heap();
}

#[test]
fn surrogateescape_fast_path_precedes_overrides_only_for_specialized_encoders() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    install(rt);
    rt.override_error_handler(ErrorHandler::SurrogateEscape);
    for encoding in ["ascii", "latin-1", "utf-8", "utf-8-sig"] {
        let prefix: &[u8] = if encoding == "utf-8-sig" {
            &[0xEF, 0xBB, 0xBF]
        } else {
            &[]
        };
        let result =
            encode(rt, &[0xDC80], encoding, "surrogateescape").expect("native escaped byte");
        let mut expected = prefix.to_vec();
        expected.push(128);
        assert_eq!(result, expected);
        let result = encode(rt, &[0xDC80, 0xD800, 0xDC81], encoding, "surrogateescape")
            .expect("partial fast path");
        let mut expected = prefix.to_vec();
        expected.extend_from_slice(&[128, b'Q']);
        assert_eq!(result, expected);
    }
    assert_eq!(
        encode(rt, &[0xDC80], "cp1252", "surrogateescape").expect("charmap hook"),
        b"Q"
    );
    assert_eq!(
        encode(
            rt,
            &[0xDC80, 0xD800, 0xDC81],
            "utf-16-le",
            "surrogateescape"
        )
        .expect("UTF16 hook"),
        b"Q\0Q\0Q\0"
    );
}

#[test]
fn registry_fallback_returns_hook_bytes_directly_but_builtin_entry_bypasses_it() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    install(rt);
    let source = text(rt, "abc");
    let encoding = text(rt, "x2-test-codec");
    let name = text(rt, "encode");
    let method = attribute::getattr(rt, source, name).expect("encode method");
    let before = rt.heap().stats().objects_allocated;
    let result = call::call(rt, method, &[encoding], Value::NONE).expect("registry codec");
    assert_eq!(bytes::as_vec(result).expect("bytes"), b"REGISTRY");
    assert_eq!(
        rt.heap().stats().objects_allocated,
        before + 1,
        "do not copy hook bytes into a second object"
    );
    let result = string::encode(
        rt,
        Gc::downcast(source).expect("str"),
        encoding,
        Value::MISSING,
    )
    .expect("buffer API fallback");
    assert_eq!(result, b"REGISTRY");
    assert!(
        string::encode_builtin(
            rt,
            Gc::downcast(source).expect("str"),
            encoding,
            Value::MISSING
        )
        .is_err()
    );
    assert_eq!(
        support::describe_pending(rt),
        "LookupError: unknown encoding: x2-test-codec"
    );
    rt.clear_exception();
    let utf8 = text(rt, "utf-8");
    let fixed =
        string::encode_builtin(rt, Gc::downcast(source).expect("str"), utf8, Value::MISSING)
            .expect("fixed codec precedence");
    assert_eq!(bytes::as_vec(fixed).expect("bytes"), b"abc");
    let source = string::from_code_points(rt, &[65, 0x2603, 90]).expect("source");
    let ascii = text(rt, "ascii");
    let handler = text(rt, "custom");
    let fixed = string::encode_builtin(rt, Gc::downcast(source).expect("str"), ascii, handler)
        .expect("builtin still calls error hook");
    assert_eq!(bytes::as_vec(fixed).expect("bytes"), b"AQZ");
    runtime.verify_heap();
}

#[test]
fn replacement_encoding_alignment_resume_and_original_errors_match_cpython() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    install(rt);
    assert_eq!(
        encode(rt, &[65, 0x2603, 66, 90], "ascii", "skip").expect("skip next code point"),
        b"AQZ"
    );
    assert_eq!(
        encode(rt, &[65, 0x2603, 90], "latin-1", "latin").expect("Latin-1 replacement"),
        [65, 233, 90]
    );
    assert_eq!(
        encode(rt, &[65, 0x2603, 90], "ascii", "raw").expect("raw bytes"),
        b"AQZ"
    );
    assert_eq!(
        encode(rt, &[65, 0xD800, 90], "utf-16-le", "raw_two").expect("two raw bytes"),
        [65, 0, 88, 89, 90, 0]
    );
    assert_eq!(
        encode(rt, &[65, 0xD800, 90], "utf-32-le", "raw_four").expect("four raw bytes"),
        [65, 0, 0, 0, 88, 89, 90, 87, 90, 0, 0, 0]
    );
    for (encoding, handler) in [
        ("utf-8", "latin"),
        ("utf-16-le", "latin"),
        ("utf-32-le", "latin"),
        ("utf-16-be", "raw"),
        ("utf-32-be", "raw_two"),
        ("ascii", "omega"),
    ] {
        let source = if encoding == "ascii" {
            [65, 0x2603, 90]
        } else {
            [65, 0xD800, 90]
        };
        assert!(
            encode(rt, &source, encoding, handler).is_err(),
            "{encoding} {handler}"
        );
        assert!(rt.pending_matches(Exc::UnicodeEncodeError));
        let error = rt.take_exception();
        let original = field(rt, error, "object").expect("original object");
        assert_eq!(
            string::code_points(Gc::downcast(original).expect("str")).collect::<Vec<_>>(),
            source
        );
        assert_eq!(
            field(rt, error, "start").expect("original start"),
            Value::int(1).expect("small")
        );
        assert_eq!(
            field(rt, error, "end").expect("original end"),
            Value::int(2).expect("small")
        );
        assert!(rt.is_exact(error, BuiltinType::UnicodeEncodeError));
    }
    runtime.verify_heap();
}

//! Bytes behavior checked against the CPython 3.14.6 reference interpreter.

mod support;

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, bytes, call, container,
    descr, dict, hashing, int, repr, string, tuple, typeops,
};

fn ok<T>(rt: &Rt, result: PyResult<T>) -> T {
    result.unwrap_or_else(|_| panic!("{}", support::describe_pending(rt)))
}
fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let method = attribute::getattr(rt, this, name)?;
    call::call(rt, method, args, Value::NONE)
}
fn construct(rt: &mut Rt, ty: BuiltinType, args: &[Value]) -> PyResult<Value> {
    typeops::call_type(rt, rt.ty(ty), args, Value::NONE)
}
fn binary(rt: &mut Rt, data: &[u8]) -> Value {
    let result = bytes::from_bytes(rt, data);
    ok(rt, result)
}
const fn integer(n: i64) -> Value {
    Value::int(n).expect("small test integer")
}
fn text(rt: &mut Rt, s: &str) -> Value {
    let result = string::from_str(rt, s);
    ok(rt, result)
}
fn slice(rt: &mut Rt, start: Value, stop: Value, step: Value) -> Value {
    let result = construct(rt, BuiltinType::Slice, &[start, stop, step]);
    ok(rt, result)
}
fn array(rt: &mut Rt, data: &[u8]) -> Value {
    let source = binary(rt, data);
    let result = construct(rt, BuiltinType::ByteArray, &[source]);
    ok(rt, result)
}
fn expect_data(value: Value, data: &[u8]) {
    assert_eq!(bytes::as_vec(value).as_deref(), Some(data));
}

fn native_instance(rt: &mut Rt, name: &str, def: &'static MethodDef, bound: Value) -> Value {
    let result = dict::new(rt);
    let namespace = ok(rt, result);
    let namespace_gc = Gc::<dict::Dict>::downcast(namespace).expect("dict");
    let result = descr::new_native_function(rt, def, bound);
    let function = ok(rt, result);
    let key = text(rt, def.name);
    let result = dict::setitem(rt, namespace_gc, key, function);
    ok(rt, result);
    let name = text(rt, name);
    let object = rt.ty(BuiltinType::Object).value(rt);
    let result = tuple::from_slice(rt, &[object]);
    let bases = ok(rt, result);
    let result = construct(rt, BuiltinType::Type, &[name, bases, namespace]);
    let class = ok(rt, result);
    let result = call::call(rt, class, &[], Value::NONE);
    ok(rt, result)
}

#[test]
fn constructors_and_integer_range_errors() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let result = construct(rt, BuiltinType::Bytes, &[integer(3)]);
    let zero = ok(rt, result);
    expect_data(zero, &[0, 0, 0]);
    let items = [integer(0), integer(255), Value::TRUE];
    let result = tuple::from_slice(rt, &items);
    let items = ok(rt, result);
    let result = construct(rt, BuiltinType::Bytes, &[items]);
    let data = ok(rt, result);
    expect_data(data, &[0, 255, 1]);
    let result = construct(rt, BuiltinType::Bytes, &[data]);
    assert_eq!(ok(rt, result), data);
    let source = text(rt, "é😀");
    let encoding = text(rt, "utf8");
    let result = construct(rt, BuiltinType::Bytes, &[source, encoding]);
    let encoded = ok(rt, result);
    expect_data(encoded, "é😀".as_bytes());
    for ty in [BuiltinType::Bytes, BuiltinType::ByteArray] {
        assert!(construct(rt, ty, &[integer(-1)]).is_err());
        assert!(rt.pending_matches(Exc::ValueError));
        rt.clear_exception();
        let result = tuple::from_slice(rt, &[integer(256)]);
        let bad = ok(rt, result);
        assert!(construct(rt, ty, &[bad]).is_err());
        assert!(rt.pending_matches(Exc::ValueError));
        rt.clear_exception();
        assert!(construct(rt, ty, &[source]).is_err());
        assert!(rt.pending_matches(Exc::TypeError));
        rt.clear_exception();
    }
}

#[test]
fn slices_assignment_deletion_and_resize() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let data = array(rt, b"abcdef");
    let key = slice(rt, integer(1), integer(4), Value::NONE);
    let replacement = binary(rt, b"XY");
    let result = container::setitem(rt, data, key, replacement);
    ok(rt, result);
    expect_data(data, b"aXYef");
    let key = slice(rt, Value::NONE, Value::NONE, integer(-2));
    let replacement = binary(rt, b"123");
    let result = container::setitem(rt, data, key, replacement);
    ok(rt, result);
    expect_data(data, b"3X2e1");
    let key = slice(rt, Value::NONE, Value::NONE, integer(2));
    let result = container::delitem(rt, data, key);
    ok(rt, result);
    expect_data(data, b"Xe");
    let empty = binary(rt, b"");
    let result = container::setitem(rt, data, key, empty);
    ok(rt, result);
    expect_data(data, b"e");
    let result = method(rt, data, "resize", &[integer(4)]);
    ok(rt, result);
    expect_data(data, b"e\0\0\0");
    let result = method(rt, data, "resize", &[integer(1)]);
    ok(rt, result);
    expect_data(data, b"e");
    let key = slice(rt, Value::NONE, Value::NONE, integer(0));
    assert!(container::getitem(rt, data, key).is_err());
    assert!(rt.pending_matches(Exc::ValueError));
    rt.clear_exception();
    runtime.verify_heap();
}

#[test]
fn prefix_deletion_preserves_the_exported_c_string_and_allocation_charge() {
    use objects::buffer::{self, BufferFlags};

    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = array(rt, b"abcdefghijkl");
    let obj = Gc::<bytes::ByteArray>::downcast(value).unwrap();
    let capacity = method(rt, value, "__alloc__", &[]).unwrap().as_int();
    let prefix = slice(rt, Value::NONE, integer(3), Value::NONE);
    container::delitem(rt, value, prefix).unwrap();
    assert_eq!(
        method(rt, value, "__alloc__", &[]).unwrap().as_int(),
        capacity
    );
    let start = bytes::array_data_ptr(obj);
    {
        let mut view = buffer::get(rt, value, BufferFlags::WRITABLE).unwrap();
        let span = view.as_mut_slice().unwrap();
        assert_eq!(span.as_mut_ptr(), start);
        assert_eq!(span, b"defghijkl");
        span[0] = b'D';
    }
    assert_eq!(
        // SAFETY: value owns nine initialized bytes and their C terminator; no resize yet.
        unsafe { core::slice::from_raw_parts(start, 10) },
        b"Defghijkl\0"
    );
    // SAFETY: value remains rooted until the export is dropped.
    let pin = unsafe { bytes::buffer_export(rt, value, BufferFlags::SIMPLE) }.unwrap();
    assert!(method(rt, value, "take_bytes", &[integer(0)]).is_err());
    assert!(rt.catch(Exc::BufferError));
    assert!(container::delitem(rt, value, prefix).is_err());
    assert!(rt.catch(Exc::BufferError));
    let replacement = binary(rt, b"XYZ");
    container::setitem(rt, value, prefix, replacement).unwrap();
    assert_eq!(bytes::array_data_ptr(obj), start);
    expect_data(value, b"XYZghijkl");
    drop(pin);
    method(rt, value, "resize", &[integer(6)]).unwrap();
    let start = bytes::array_data_ptr(obj);
    assert_eq!(
        // SAFETY: six live bytes followed by the new NUL, replacing the former 'j'.
        unsafe { core::slice::from_raw_parts(start, 7) },
        b"XYZghi\0"
    );

    let clear_name = text(rt, "clear");
    let clear = attribute::getattr(rt, value, clear_name).unwrap();
    let charged = rt.heap().stats().external_bytes;
    call::call(rt, clear, &[], Value::NONE).unwrap();
    assert_eq!(
        rt.heap().stats().external_bytes,
        charged - capacity as usize
    );
    assert!(bytes::array_data_ptr(obj).is_null());
    assert_eq!(method(rt, value, "__alloc__", &[]).unwrap(), integer(0));
}

#[test]
fn iteration_observes_current_bytearray_length() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let data = array(rt, b"a");
    let result = container::iter(rt, data);
    let iterator = ok(rt, result);
    let result = container::next(rt, iterator);
    assert_eq!(ok(rt, result), Some(integer(97)));
    let result = method(rt, data, "append", &[integer(98)]);
    ok(rt, result);
    let result = container::next(rt, iterator);
    assert_eq!(ok(rt, result), Some(integer(98)));
    let result = method(rt, data, "clear", &[]);
    ok(rt, result);
    let result = container::next(rt, iterator);
    assert_eq!(ok(rt, result), None);
    let result = method(rt, data, "append", &[integer(99)]);
    ok(rt, result);
    let result = container::next(rt, iterator);
    assert_eq!(ok(rt, result), None);
}

#[test]
fn ascii_transforms_search_and_hex() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for ty in [BuiltinType::Bytes, BuiltinType::ByteArray] {
        let source = binary(rt, b" a\tb\r\n");
        let result = construct(rt, ty, &[source]);
        let source = ok(rt, result);
        let result = method(rt, source, "title", &[]);
        expect_data(ok(rt, result), b" A\tB\r\n");
        let fill = binary(rt, b"-");
        let result = method(rt, source, "center", &[integer(8), fill]);
        expect_data(ok(rt, result), b"- a\tb\r\n-");
        let old = binary(rt, b"");
        let new = binary(rt, b"X");
        let result = method(rt, source, "replace", &[old, new, integer(3)]);
        expect_data(ok(rt, result), b"X XaX\tb\r\n");
        let separator = text(rt, ":");
        let result = method(rt, source, "hex", &[separator, integer(2)]);
        assert_eq!(support::text(ok(rt, result)), "2061:0962:0d0a");
        let empty = binary(rt, b"");
        let result = method(rt, source, "find", &[empty, integer(100)]);
        assert_eq!(ok(rt, result), integer(-1));
        let result = method(rt, source, "find", &[integer(0x62), integer(-3), Value::NONE]);
        assert_eq!(ok(rt, result), integer(3));
        for (start, matched) in [(6, true), (7, false)] {
            let result = method(rt, source, "startswith", &[empty, integer(start)]);
            assert_eq!(ok(rt, result), Value::from_bool(matched));
        }
        let result = method(rt, source, "count", &[empty]);
        assert_eq!(ok(rt, result), integer(7));
        let hex = binary(rt, b"00 ff\t41");
        let class = rt.ty(ty).value(rt);
        let result = method(rt, class, "fromhex", &[hex]);
        expect_data(ok(rt, result), &[0, 255, 65]);
        assert!(method(rt, source, "find", &[integer(256)]).is_err());
        assert!(rt.pending_matches(Exc::ValueError));
        rt.clear_exception();
    }
}

#[test]
fn keyed_hash_matches_latin1_string_storage() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for data in [&b""[..], &b"abc"[..], &b"\xff\0\x80"[..]] {
        let bytes = binary(rt, data);
        let points: Vec<_> = data.iter().map(|&b| u32::from(b)).collect();
        let result = string::from_code_points(rt, &points);
        let text = ok(rt, result);
        let result = hashing::hash(rt, bytes);
        let first = ok(rt, result);
        let result = hashing::hash(rt, text);
        assert_eq!(first, ok(rt, result));
        let result = hashing::hash(rt, bytes);
        assert_eq!(first, ok(rt, result));
    }
    let a = array(rt, b"a");
    assert!(hashing::hash(rt, a).is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    rt.clear_exception();
}

#[test]
fn empty_decode_validates_arguments_without_looking_up_codecs() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let empty_bytes = binary(rt, b"");
    let empty_array = array(rt, b"");
    let unknown_encoding = text(rt, "not-a-codec");
    let unknown_handler = text(rt, "not-a-handler");
    let utf8 = text(rt, "utf-8");
    let nul_encoding = text(rt, "bad\0codec");
    let nul_handler = text(rt, "bad\0handler");
    for source in [empty_bytes, empty_array] {
        for args in [
            &[unknown_encoding][..],
            &[utf8, unknown_handler][..],
            &[unknown_encoding, unknown_handler][..],
        ] {
            let result = method(rt, source, "decode", args);
            assert_eq!(ok(rt, result), rt.shared().consts.empty_str);
        }
        let result = construct(
            rt,
            BuiltinType::Str,
            &[source, unknown_encoding, unknown_handler],
        );
        assert_eq!(ok(rt, result), rt.shared().consts.empty_str);
        for (encoding, errors, expected) in [
            (integer(1), unknown_handler, Exc::TypeError),
            (utf8, integer(1), Exc::TypeError),
            (nul_encoding, unknown_handler, Exc::ValueError),
            (utf8, nul_handler, Exc::ValueError),
        ] {
            assert!(method(rt, source, "decode", &[encoding, errors]).is_err());
            assert!(rt.pending_matches(expected));
            rt.clear_exception();
        }
    }
    let nonempty = binary(rt, b"a");
    assert!(method(rt, nonempty, "decode", &[unknown_encoding]).is_err());
    assert!(rt.pending_matches(Exc::LookupError));
    rt.clear_exception();
}

#[test]
fn codecs_errors_boms_and_surrogates() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = binary(rt, b"\xe2\x82X\xff");
    let encoding = text(rt, "u8");
    for (policy, expected) in [
        ("ignore", "X"),
        ("replace", "�X�"),
        ("backslashreplace", "\\xe2\\x82X\\xff"),
    ] {
        let policy = text(rt, policy);
        let result = method(rt, source, "decode", &[encoding, policy]);
        assert_eq!(support::text(ok(rt, result)), expected);
    }
    let result = method(rt, source, "decode", &[encoding]);
    assert!(result.is_err());
    assert!(rt.pending_matches(Exc::UnicodeDecodeError));
    rt.clear_exception();
    for (encoding, data, expected) in [
        ("utf-8-sig", &b"\xef\xbb\xbfA"[..], "A"),
        ("utf_16_le", &b"=\xd8\0\xde"[..], "😀"),
        ("utf-32-be", &b"\0\x01\xf6\0"[..], "😀"),
        ("windows-1252", &b"\x80"[..], "€"),
        (
            "unicode_escape",
            &b"\\N{LATIN SMALL LETTER E WITH ACUTE}"[..],
            "é",
        ),
    ] {
        let value = binary(rt, data);
        let encoding = text(rt, encoding);
        let result = method(rt, value, "decode", &[encoding]);
        assert_eq!(support::text(ok(rt, result)), expected);
    }
    let source = binary(rt, b"\xed\xa0\x80");
    let encoding = text(rt, "utf-8");
    let policy = text(rt, "surrogatepass");
    let result = method(rt, source, "decode", &[encoding, policy]);
    let decoded = ok(rt, result);
    let decoded = Gc::<string::Str>::downcast(decoded).expect("decoded str");
    assert_eq!(string::code_point_at(decoded, 0), 0xd800);
}

fn clear_on_index(rt: &mut Rt, this: Value) -> PyResult<Value> {
    method(rt, this, "clear", &[])?;
    Ok(integer(0))
}
static CLEAR_INDEX: MethodDef = MethodDef::method("__index__", NativeFn::NoArgs(clear_on_index));

#[test]
fn index_callback_can_clear_the_target_before_store() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let target = array(rt, b"abc");
    let index = native_instance(rt, "ClearingIndex", &CLEAR_INDEX, target);
    let result = container::setitem(rt, target, index, integer(65));
    assert!(result.is_err());
    assert!(rt.pending_matches(Exc::IndexError));
    rt.clear_exception();
    expect_data(target, b"");
    runtime.verify_heap();
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Native callbacks use the fallible object-call ABI."
)]
const fn return_bound(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}
static BYTES_HOOK: MethodDef = MethodDef::method("__bytes__", NativeFn::NoArgs(return_bound));

#[test]
fn bytes_hook_returns_its_bytes_object_and_bytearray_ignores_it() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let expected = binary(rt, b"hook result");
    let source = native_instance(rt, "BytesHook", &BYTES_HOOK, expected);
    let result = construct(rt, BuiltinType::Bytes, &[source]);
    assert_eq!(ok(rt, result), expected);
    let result = construct(rt, BuiltinType::ByteArray, &[source]);
    assert!(result.is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    rt.clear_exception();
    let invalid = native_instance(rt, "InvalidBytesHook", &BYTES_HOOK, integer(1));
    let result = construct(rt, BuiltinType::Bytes, &[invalid]);
    assert!(result.is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    rt.clear_exception();
}

fn raise_on_index(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::RuntimeError, "custom index failure"))
}
static RAISING_INDEX: MethodDef = MethodDef::method("__index__", NativeFn::NoArgs(raise_on_index));

#[test]
fn search_bounds_can_resize_the_bytearray_before_it_is_read() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (name, expected) in [("find", integer(-1)), ("startswith", Value::FALSE)] {
        let target = array(rt, b"abc");
        let needle = binary(rt, b"a");
        let index = native_instance(rt, "ClearingIndex", &CLEAR_INDEX, target);
        let result = method(rt, target, name, &[needle, index]);
        assert_eq!(ok(rt, result), expected);
        expect_data(target, b"");
    }
}

#[test]
fn containment_uses_its_documented_buffer_fallback_after_index_failure() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let item = native_instance(rt, "RaisingIndex", &RAISING_INDEX, Value::NONE);
    let source = binary(rt, b"abc");
    assert!(container::contains(rt, source, item).is_err());
    assert!(rt.pending_matches(Exc::TypeError));
    rt.clear_exception();
    assert!(method(rt, source, "find", &[item]).is_err());
    assert!(rt.pending_matches(Exc::RuntimeError));
    rt.clear_exception();
}

#[test]
fn repr_escapes_and_bytearray_self_extension() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = binary(rt, b"'\0\xff\\\n");
    let result = repr::repr(rt, source);
    assert_eq!(support::text(ok(rt, result)), "b\"'\\x00\\xff\\\\\\n\"");
    let data = array(rt, b"ab");
    let result = method(rt, data, "extend", &[data]);
    ok(rt, result);
    expect_data(data, b"abab");
    let result = method(rt, data, "reverse", &[]);
    ok(rt, result);
    expect_data(data, b"baba");
    let result = method(rt, data, "pop", &[]);
    assert_eq!(ok(rt, result), integer(97));
    let result = method(rt, data, "remove", &[integer(97)]);
    ok(rt, result);
    expect_data(data, b"bb");
    let result = method(rt, data, "insert", &[integer(-100), integer(65)]);
    ok(rt, result);
    expect_data(data, b"Abb");
    let result = method(rt, data, "clear", &[]);
    ok(rt, result);
    expect_data(data, b"");
    let result = int::from_i64(rt, 1 << 47);
    let huge = ok(rt, result);
    assert!(method(rt, data, "append", &[huge]).is_err());
    assert!(rt.pending_matches(Exc::ValueError));
    rt.clear_exception();
}

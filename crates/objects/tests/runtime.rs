//! Tests of the shared layer: bootstrap, the error model, layout and rooting, the recursion
//! guards, and the cross-type protocols on builtin values. Run once normally and once with
//! `X2_GC_STRESS=1`.

mod support;

use core::hint::black_box;
use std::cell::RefCell;

use abi::Value;
use objects::attribute::getattr;
use objects::call::call;
use objects::codec_registry::{CodecFamily, CodecHooks, Direction, ErrorHandler, ErrorRoute};
use objects::compare::{eq, rich_compare};
use objects::container::{contains, len};
use objects::hashing::hash;
use objects::number::{as_f64, binary_op, index, inplace_op, to_float, to_int, truthy};
use objects::repr::{repr, to_str};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BinOp, BufferOps, BuiltinType, Exc, Name, PyResult, RichOp, Rt, TypeFlags, bytes, instance,
    int, intern, list, lookup_to_abi, mro, string, to_abi,
};
use support::{Runtime, collect, describe_pending, text};

/// An immediate int.
const fn int(value: i64) -> Value {
    Value::int(value).expect("small test int")
}

#[test]
fn bootstrap_creates_every_builtin_type() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let metatype = rt.ty(BuiltinType::Type);
    for &builtin in BuiltinType::ALL {
        let ty = rt.ty(builtin);
        let spec = builtin.spec();
        assert_eq!(ty.builtin.get(), Some(builtin));
        assert_eq!(ty.ty(), metatype, "{builtin:?} is an instance of type");
        assert_eq!(ty.display_name().to_string(), spec.name);
        assert_eq!(ty.layout().kind, Some(spec.kind));
        assert!(
            ty.has_flags(TypeFlags::IMMUTABLE.union(TypeFlags::READY)),
            "{builtin:?} flags"
        );
        assert_ne!(ty.version.get(), 0, "{builtin:?} has a version");
        assert_eq!(ty.base.get(), spec.bases.first().map(|&base| rt.ty(base)));
        assert_eq!(text(ty.name.get()), spec.name);
        for &base in spec.bases {
            assert!(
                mro::is_subtype(ty, rt.ty(base)),
                "{builtin:?} derives from {base:?}"
            );
        }
    }
    assert!(rt.ty(BuiltinType::Bool).has_flags(TypeFlags::INT_SUBCLASS));
    assert!(!rt.ty(BuiltinType::Bool).has_flags(TypeFlags::BASE_TYPE));
    assert!(
        rt.ty(BuiltinType::ExceptionGroup)
            .has_flags(TypeFlags::BASE_EXC_SUBCLASS)
    );
    assert!(
        rt.ty(BuiltinType::Function)
            .has_flags(TypeFlags::METHOD_DESCRIPTOR)
    );
}

#[test]
fn type_of_immediates() {
    let runtime = Runtime::new();
    let cases = [
        (int(7), BuiltinType::Int),
        (Value::TRUE, BuiltinType::Bool),
        (Value::from_f64(1.5), BuiltinType::Float),
        (Value::NONE, BuiltinType::NoneType),
        (Value::ELLIPSIS, BuiltinType::Ellipsis),
        (Value::NOT_IMPLEMENTED, BuiltinType::NotImplementedType),
    ];
    for (value, builtin) in cases {
        assert!(runtime.is_exact(value, builtin), "{value:?} is {builtin:?}");
    }
    assert!(runtime.has_type_flags(Value::TRUE, TypeFlags::INT_SUBCLASS));
}

#[test]
fn interned_names_are_canonical() {
    let mut runtime = Runtime::new();
    for &name in Name::ALL {
        let value = runtime.name(name);
        assert!(value.is_str(), "{name:?} is an exact str");
        assert_eq!(text(value), name.as_str());
        let again = intern::intern_static(&mut runtime, name.as_str());
        assert_eq!(runtime.ok(again), value, "{name:?} interns to one object");
    }
}

#[test]
fn raise_match_and_catch() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let raised: PyResult<()> = Err(rt.raise(Exc::KeyError, "missing"));
    assert!(raised.is_err() && rt.is_pending());
    assert!(rt.pending_matches(Exc::KeyError));
    assert!(rt.pending_matches(Exc::LookupError));
    assert!(!rt.pending_matches(Exc::TypeError));
    assert!(!rt.catch(Exc::TypeError));
    assert!(
        rt.is_pending(),
        "a non-matching catch leaves the exception pending"
    );
    assert!(rt.catch(Exc::Exception));
    assert!(!rt.is_pending());
}

#[test]
fn lazy_exception_materialises_with_its_message() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let _ = rt.raise(Exc::ValueError, format_args!("bad value {}", 42));
    let instance = rt.exception_value();
    assert!(rt.is_pending(), "materialising keeps the exception pending");
    assert!(rt.is_exact(instance, BuiltinType::ValueError));
    let taken = rt.take_exception();
    assert_eq!(taken, instance);
    assert!(!rt.is_pending());
    let message = to_str(rt, taken);
    let message = runtime.ok(message);
    assert_eq!(text(message), "bad value 42");
}

#[test]
fn abi_boundary_words() {
    let mut runtime = Runtime::new();
    assert_eq!(to_abi(Ok(int(3))), int(3).to_bits());
    assert_eq!(lookup_to_abi(Ok(None)), Value::MISSING.to_bits());
    assert_eq!(lookup_to_abi(Ok(Some(Value::NONE))), Value::NONE.to_bits());
    let raised = runtime.raise(Exc::TypeError, "boundary");
    assert_eq!(to_abi(Err(raised)), Value::ERR.to_bits());
    let back = runtime.from_abi(Value::ERR.to_bits());
    runtime.expect_err(back, Exc::TypeError);
    assert_eq!(runtime.from_abi(int(5).to_bits()), Ok(int(5)));
}

#[test]
fn rooted_values_survive_collections() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    for len in [16, 200] {
        abi::rooted(rt, len, |rt, slots| {
            for (index, slot) in slots.cells().iter().enumerate() {
                slot.set(string::from_str(rt, &format!("value {index}")).expect("allocate"));
            }
            rt.collect();
            for (index, &slot) in slots.iter().enumerate() {
                assert_eq!(text(slot), format!("value {index}"));
            }
        });
    }
    rt.collect();
    runtime.verify_heap();
}

#[test]
fn repr_guard_detects_reentry() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let object = rt.name(Name::Init);
    let outer = rt.repr_guard(object, |rt| {
        let inner = rt.repr_guard(object, |_| unreachable!("re-entered the guard"));
        assert_eq!(inner, Ok(None));
        Ok(Value::NONE)
    });
    assert_eq!(outer, Ok(Some(Value::NONE)));
}

/// Asserts that `result` raised exactly `expected` ("Class: message") and clears it.
#[track_caller]
fn assert_raises(rt: &mut Rt, result: PyResult<Value>, expected: &str) {
    assert!(result.is_err(), "expected {expected}, got {result:?}");
    assert_eq!(describe_pending(rt), expected);
    rt.clear_exception();
}

#[test]
fn sequence_repeat_operator_requires_an_index() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let items = list::from_slice(rt, &[int(1)]).expect("list");
    let letter = string::from_str(rt, "x").expect("str");
    let huge = int::from_str_radix(rt, "1267650600228229401496703205376", 10).expect("2**100");

    let result = binary_op(rt, BinOp::Mul, items, letter);
    assert_raises(
        rt,
        result,
        "TypeError: can't multiply sequence by non-int of type 'str'",
    );
    let result = binary_op(rt, BinOp::Mul, Value::from_f64(1.5), items);
    assert_raises(
        rt,
        result,
        "TypeError: can't multiply sequence by non-int of type 'float'",
    );
    let result = binary_op(rt, BinOp::Mul, letter, items);
    assert_raises(
        rt,
        result,
        "TypeError: can't multiply sequence by non-int of type 'list'",
    );
    let result = inplace_op(rt, BinOp::Mul, items, letter);
    assert_raises(
        rt,
        result,
        "TypeError: can't multiply sequence by non-int of type 'str'",
    );
    let result = binary_op(rt, BinOp::Mul, items, huge);
    assert_raises(
        rt,
        result,
        "OverflowError: cannot fit 'int' into an index-sized integer",
    );

    let doubled = binary_op(rt, BinOp::Mul, int(2), items).expect("2 * [1]");
    assert_eq!(len(rt, doubled), Ok(2));
    let once = binary_op(rt, BinOp::Mul, items, Value::TRUE).expect("[1] * True");
    assert_eq!(len(rt, once), Ok(1));
    let repeated = binary_op(rt, BinOp::Mul, letter, int(3)).expect("'x' * 3");
    assert_eq!(text(repeated), "xxx");

    let direct = string::from_str(rt, "__mul__").expect("name");
    let method = getattr(rt, items, direct).expect("list.__mul__");
    let result = call(rt, method, &[letter], Value::NONE);
    assert_raises(
        rt,
        result,
        "TypeError: 'str' object cannot be interpreted as an integer",
    );
}

#[test]
fn percent_formatting_reaches_str_and_bytes_mod() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let digit = string::from_str(rt, "%d").expect("str");
    let text_spec = string::from_str(rt, "%s").expect("str");
    let letter = string::from_str(rt, "x").expect("str");
    let bytes_spec = bytes::from_bytes(rt, b"%b").expect("bytes");
    let bytes_x = bytes::from_bytes(rt, b"x").expect("bytes");

    let result = binary_op(rt, BinOp::Mod, digit, int(5)).expect("'%d' % 5");
    assert_eq!(text(result), "5");
    let result = binary_op(rt, BinOp::Mod, text_spec, letter).expect("'%s' % 'x'");
    assert_eq!(text(result), "x");
    let result = binary_op(rt, BinOp::Mod, text_spec, int(5)).expect("'%s' % 5");
    assert_eq!(text(result), "5");
    let result = binary_op(rt, BinOp::Mod, bytes_spec, bytes_x).expect("b'%b' % b'x'");
    let shown = repr(rt, result).expect("repr");
    assert_eq!(text(shown), "b'x'");

    let result = binary_op(rt, BinOp::Mod, int(5), letter);
    assert_raises(
        rt,
        result,
        "TypeError: unsupported operand type(s) for %: 'int' and 'str'",
    );
    let result = binary_op(rt, BinOp::Mod, int(5), text_spec);
    assert_raises(
        rt,
        result,
        "TypeError: unsupported operand type(s) for %: 'int' and 'str'",
    );
}

#[test]
fn numeric_conversions_of_builtin_values() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let huge = int::from_str_radix(rt, "1267650600228229401496703205376", 10).expect("2**100");
    let too_big = int::from_str_radix(rt, &format!("1{}", "0".repeat(400)), 10).expect("10**400");
    let letter = string::from_str(rt, "x").expect("str");

    // int(): exact values convert directly, bool becomes a plain int.
    assert_eq!(to_int(rt, int(7)), Ok(int(7)));
    assert_eq!(to_int(rt, Value::TRUE), Ok(int(1)));
    assert_eq!(to_int(rt, huge), Ok(huge));
    assert_eq!(to_int(rt, Value::from_f64(-2.9)), Ok(int(-2)));
    let result = to_int(rt, Value::NONE);
    assert_raises(
        rt,
        result,
        "TypeError: int() argument must be a string, a bytes-like object or a real number, not 'NoneType'",
    );

    // operator.index(): bool converts by value; floats are refused.
    assert_eq!(index(rt, Value::FALSE), Ok(int(0)));
    let result = index(rt, Value::from_f64(1.5));
    assert_raises(
        rt,
        result,
        "TypeError: 'float' object cannot be interpreted as an integer",
    );

    // float(): exact ints convert, floats pass through, overflow and non-numbers raise.
    assert_eq!(to_float(rt, Value::TRUE), Ok(Value::from_f64(1.0)));
    assert_eq!(to_float(rt, int(-3)), Ok(Value::from_f64(-3.0)));
    assert_eq!(to_float(rt, huge), Ok(Value::from_f64(2.0_f64.powi(100))));
    assert_eq!(to_float(rt, Value::from_f64(0.5)), Ok(Value::from_f64(0.5)));
    let result = to_float(rt, too_big);
    assert_raises(
        rt,
        result,
        "OverflowError: int too large to convert to float",
    );
    let result = to_float(rt, Value::NONE);
    assert_raises(
        rt,
        result,
        "TypeError: float() argument must be a string or a real number, not 'NoneType'",
    );

    // PyFloat_AsDouble, as math functions read arguments.
    assert_eq!(as_f64(rt, Value::TRUE), Ok(1.0));
    assert_eq!(as_f64(rt, int(4)), Ok(4.0));
    let result = as_f64(rt, letter).map(Value::from_f64);
    assert_raises(rt, result, "TypeError: must be real number, not str");
}

/// Recurses until the native-stack guard raises; the work after the call keeps it from
/// becoming a loop.
fn dive(rt: &mut Rt, depth: usize) -> PyResult<usize> {
    let padding = black_box([depth as u8; 256]);
    rt.check_native_stack(" while testing")?;
    Ok(dive(rt, depth + 1)? + usize::from(padding[0] & 1))
}

#[test]
fn deep_rust_recursion_raises_recursion_error() {
    let mut runtime = Runtime::new();
    let result = dive(&mut runtime, 0);
    runtime.expect_err(result, Exc::RecursionError);
}

#[test]
fn every_builtin_exception_has_its_spec_bases() {
    let runtime = Runtime::new();
    for &exc in Exc::ALL {
        let ty = runtime.ty(exc.builtin());
        assert!(ty.has_flags(TypeFlags::BASE_EXC_SUBCLASS), "{exc:?}");
        assert!(mro::is_subtype(ty, runtime.ty(BuiltinType::BaseException)));
    }
}

#[test]
fn protocols_on_builtin_values() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let sum = binary_op(rt, BinOp::Add, int(2), int(3));
    assert_eq!(sum, Ok(int(5)));
    let big = binary_op(rt, BinOp::Add, int(Value::INT_MAX), int(1)).expect("overflow to big int");
    assert!(
        big.is_bigint(),
        "V3/V4: overflow leaves the immediate range"
    );
    let back = binary_op(rt, BinOp::Sub, big, int(1));
    assert_eq!(back, Ok(int(Value::INT_MAX)), "V3: results are demoted");

    let hashes = [
        hash(rt, int(1)),
        hash(rt, Value::from_f64(1.0)),
        hash(rt, Value::TRUE),
    ];
    assert!(
        hashes.iter().all(|h| *h == Ok(1)),
        "hash(1) == hash(1.0) == hash(True)"
    );
    assert_eq!(hash(rt, int(-1)), Ok(-2), "-1 is reserved");

    let less = rich_compare(rt, int(1), Value::from_f64(1.5), RichOp::Lt);
    assert_eq!(less, Ok(Value::TRUE));
    assert_eq!(eq(rt, Value::NONE, Value::NONE), Ok(true));
    assert_eq!(truthy(rt, Value::from_f64(0.0)), Ok(false));

    let left = string::from_str(rt, "ab").expect("str");
    let right = string::from_str(rt, "cd").expect("str");
    let joined = binary_op(rt, BinOp::Add, left, right).expect("concat");
    assert_eq!(text(joined), "abcd");
    assert_eq!(len(rt, joined), Ok(4));
    assert_eq!(contains(rt, joined, right), Ok(true));

    let digits = string::from_str(rt, "12").expect("str");
    let int_type = rt.ty(BuiltinType::Int).value(rt);
    assert_eq!(call(rt, int_type, &[digits], Value::NONE), Ok(int(12)));

    let failed = binary_op(rt, BinOp::Add, int(1), joined);
    runtime.expect_err(failed, Exc::TypeError);
}

/// Test import hook: returns the module name it was asked for.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn import_name(_rt: &mut Rt, name: Value) -> PyResult<Value> {
    Ok(name)
}

/// Test encode hook: returns the text unchanged, so the call is observable.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn encode_echo(
    _rt: &mut Rt,
    text: Value,
    _encoding: Value,
    _errors: Value,
) -> PyResult<Value> {
    Ok(text)
}

/// Test decode hook: returns the data unchanged.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn decode_echo(
    _rt: &mut Rt,
    data: Value,
    _encoding: Value,
    _errors: Value,
) -> PyResult<Value> {
    Ok(data)
}

/// Test error hook: replaces with the exception object and resumes at the name's length.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn handler_echo(_rt: &mut Rt, name: &str, exc: Value) -> PyResult<(Value, usize)> {
    Ok((exc, name.len()))
}

#[test]
fn import_hook_and_its_absence() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let result = rt.import_module("copyreg");
    assert!(result.is_err());
    assert_eq!(
        describe_pending(rt),
        "ModuleNotFoundError: No module named 'copyreg'"
    );
    rt.clear_exception();

    rt.set_import_hook(import_name);
    let module = rt.import_module("copyreg").expect("hooked import");
    let interned = intern::intern_static(rt, "copyreg").expect("intern");
    assert_eq!(module, interned, "the hook receives the interned name");
}

#[test]
fn codec_routing_without_and_with_hooks() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let route = |rt: &Rt, family, direction, name| rt.error_route(family, direction, name);

    // Standalone: built-in names are native, other names unknown, encodings unknown.
    assert_eq!(
        route(rt, CodecFamily::Utf16, Direction::Encode, "replace"),
        ErrorRoute::Native(ErrorHandler::Replace)
    );
    assert_eq!(
        route(rt, CodecFamily::Ascii, Direction::Decode, "custom"),
        ErrorRoute::Unknown
    );
    let text = string::from_str(rt, "x").expect("str");
    assert!(rt.encode_via_registry(text, text, Value::MISSING).is_none());
    assert!(rt.decode_via_registry(text, text, Value::MISSING).is_none());
    let result = rt.call_error_handler("custom", Value::NONE);
    assert!(result.is_err());
    assert_eq!(
        describe_pending(rt),
        "LookupError: unknown error handler name 'custom'"
    );
    rt.clear_exception();

    rt.set_codec_hooks(CodecHooks {
        encode: encode_echo,
        decode: decode_echo,
        error: handler_echo,
    });
    assert_eq!(
        route(rt, CodecFamily::Ascii, Direction::Decode, "custom"),
        ErrorRoute::Registry
    );
    assert_eq!(
        route(rt, CodecFamily::Utf16, Direction::Encode, "replace"),
        ErrorRoute::Native(ErrorHandler::Replace),
        "not overridden: native"
    );
    rt.override_error_handler(ErrorHandler::Replace);
    rt.override_error_handler(ErrorHandler::Strict);
    assert_eq!(
        route(rt, CodecFamily::Utf16, Direction::Encode, "replace"),
        ErrorRoute::Registry
    );
    assert_eq!(
        route(rt, CodecFamily::Ascii, Direction::Encode, "replace"),
        ErrorRoute::Native(ErrorHandler::Replace),
        "CPython's ascii encoder ignores an overridden 'replace'"
    );
    assert_eq!(
        route(rt, CodecFamily::Utf8, Direction::Decode, "strict"),
        ErrorRoute::Registry
    );
    assert_eq!(
        route(rt, CodecFamily::Utf8, Direction::Decode, "ignore"),
        ErrorRoute::Native(ErrorHandler::Ignore),
        "not overridden"
    );

    let encoded = rt
        .encode_via_registry(text, text, Value::MISSING)
        .expect("hooked");
    assert_eq!(encoded, Ok(text));
    let decoded = rt
        .decode_via_registry(text, text, Value::MISSING)
        .expect("hooked");
    assert_eq!(decoded, Ok(text));
    assert_eq!(rt.call_error_handler("custom", text), Ok((text, 6)));
}

/// A buffer table stand-in for the type-slot test.
static TEST_BUFFER_OPS: u32 = 7;

#[test]
fn native_data_and_buffer_ops_on_types() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let spec = StaticTypeSpec {
        name: "parent",
        module: "test",
        doc: None,
        layout: instance::layout(0),
        flags: TypeFlags::BASE_TYPE,
        methods: &[],
    };
    let parent = typeops::new_static_type(rt, &spec, &[]).expect("parent");
    assert!(parent.native_data.get().is_unbound());
    assert!(parent.buffer_ops().is_none());
    parent.buffer.set(Some(&TEST_BUFFER_OPS as &BufferOps));
    let data = string::from_str(rt, "native metadata").expect("str");
    parent.native_data.set(rt, parent, data);

    let child = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name: "child",
            ..spec
        },
        &[parent],
    )
    .expect("child");
    collect(rt);
    assert_eq!(text(parent.native_data.get()), "native metadata", "traced");
    assert!(child.native_data.get().is_unbound(), "not inherited");
    let ops = child
        .buffer_ops()
        .and_then(|ops| (ops as &dyn core::any::Any).downcast_ref::<u32>());
    assert_eq!(ops, Some(&7), "found through the solid base");
    assert!(rt.ty(BuiltinType::Int).buffer_ops().is_none());
}

thread_local! {
    /// `(exception type name, object bits, message)` per unraisable report, in order.
    static UNRAISABLE: RefCell<Vec<(String, u64, String)>> = const { RefCell::new(Vec::new()) };
}

/// Test unraisable hook: records the report.
fn record_unraisable(rt: &mut Rt, exception: Value, object: Value, message: &str) {
    let name = rt.type_name(exception).to_string();
    UNRAISABLE.with(|reports| {
        reports
            .borrow_mut()
            .push((name, object.to_bits(), message.to_owned()));
    });
}

#[test]
fn unraisable_reports_go_to_the_hook_and_clear_the_exception() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    UNRAISABLE.with(|reports| reports.borrow_mut().clear());

    // Without a hook the exception is discarded.
    let _ = rt.raise(Exc::ValueError, "lost");
    rt.report_pending_unraisable(Value::NONE, "");
    assert!(!rt.is_pending());

    rt.set_unraisable_hook(record_unraisable);
    rt.report_pending_unraisable(Value::NONE, "nothing pending");
    let _ = rt.raise(Exc::ValueError, "boom");
    rt.report_pending_unraisable(int(5), "Exception ignored in test");
    assert!(!rt.is_pending());
    let _ = rt.raise(Exc::KeyError, "k");
    let exception = rt.take_exception();
    rt.report_unraisable(exception, Value::NONE, "");
    assert!(!rt.is_pending());

    let reports = UNRAISABLE.with(|reports| reports.take());
    assert_eq!(
        reports,
        [
            (
                String::from("ValueError"),
                int(5).to_bits(),
                String::from("Exception ignored in test"),
            ),
            (
                String::from("KeyError"),
                Value::NONE.to_bits(),
                String::new()
            ),
        ]
    );
}

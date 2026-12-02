#![expect(
    clippy::unnecessary_wraps,
    reason = "native method callbacks share one fallible signature"
)]

//! Numeric behavior at representation, rounding and error boundaries.

mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::compare::RichOp;
use objects::number::{BinOp, UnaryOp};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, bytes, complex, container,
    descr, dict, float, int, list, number, numeric, string, tuple, typeops,
};

fn method(rt: &mut Rt, receiver: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let function = attribute::getattr(rt, receiver, name)?;
    call::call(rt, function, args, Value::NONE)
}

fn construct(rt: &mut Rt, ty: BuiltinType, args: &[Value]) -> PyResult<Value> {
    let cls = rt.ty(ty).value(rt);
    call::call(rt, cls, args, Value::NONE)
}

fn clear_source(rt: &mut Rt, this: Value) -> PyResult<()> {
    let name = string::from_str(rt, "source")?;
    let source = attribute::getattr(rt, this, name)?;
    method(rt, source, "clear", &[])?;
    Ok(())
}

fn index_after_clearing(rt: &mut Rt, this: Value) -> PyResult<Value> {
    clear_source(rt, this)?;
    int::from_i64(rt, 7)
}

fn index_raises_after_clearing(rt: &mut Rt, this: Value) -> PyResult<Value> {
    clear_source(rt, this)?;
    Err(rt.raise(Exc::ValueError, "index failed"))
}

static CLEARING_INDEX: MethodDef =
    MethodDef::method("__index__", NativeFn::NoArgs(index_after_clearing));
static RAISING_INDEX: MethodDef =
    MethodDef::method("__index__", NativeFn::NoArgs(index_raises_after_clearing));

fn native_class(rt: &mut Rt, base: BuiltinType, definition: &'static MethodDef) -> PyResult<Value> {
    let name = string::from_str(rt, "Converted")?;
    let base = rt.ty(base).value(rt);
    let bases = tuple::from_slice(rt, &[base])?;
    let namespace = dict::new(rt)?;
    let metatype = rt.ty(BuiltinType::Type);
    let cls = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    let owner = Gc::<Type>::downcast(cls).expect("new class");
    let descriptor = descr::from_method_def(rt, owner, definition)?;
    let name = string::from_str(rt, definition.name)?;
    attribute::setattr(rt, cls, name, descriptor)?;
    Ok(cls)
}

fn seven(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    int::from_i64(rt, 7)
}
const fn eight(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(8.0))
}
static SEVEN: MethodDef = MethodDef::method("__int__", NativeFn::NoArgs(seven));
static EIGHT: MethodDef = MethodDef::method("__float__", NativeFn::NoArgs(eight));

#[test]
fn constructor_protocol_precedence_and_stored_float_extraction() {
    let mut runtime = support::Runtime::new();
    let result = native_class(&mut runtime, BuiltinType::Int, &SEVEN);
    let cls = runtime.ok(result);
    let result = call::call(
        &mut runtime,
        cls,
        &[Value::int(2).expect("small constant")],
        Value::NONE,
    );
    let instance = runtime.ok(result);
    let result = construct(&mut runtime, BuiltinType::Int, &[instance]);
    assert_eq!(int::to_i64(runtime.ok(result)), Some(7));
    let result = number::index(&mut runtime, instance);
    assert_eq!(int::to_i64(runtime.ok(result)), Some(2));

    let result = native_class(&mut runtime, BuiltinType::Float, &EIGHT);
    let cls = runtime.ok(result);
    let result = call::call(&mut runtime, cls, &[Value::from_f64(2.0)], Value::NONE);
    let instance = runtime.ok(result);
    let result = construct(&mut runtime, BuiltinType::Float, &[instance]);
    assert_eq!(runtime.ok(result).as_f64(), 8.0);
    let result = number::as_f64(&mut runtime, instance);
    assert_eq!(runtime.ok(result), 2.0);
    let result = construct(&mut runtime, BuiltinType::Complex, &[instance]);
    let result = runtime.ok(result);
    assert_eq!(complex::parts(&runtime, result), Some((2.0, 0.0)));

    let result = native_class(&mut runtime, BuiltinType::Str, &SEVEN);
    let cls = runtime.ok(result);
    let result = string::from_str(&mut runtime, "2");
    let text = runtime.ok(result);
    let result = call::call(&mut runtime, cls, &[text], Value::NONE);
    let instance = runtime.ok(result);
    let result = construct(&mut runtime, BuiltinType::Int, &[instance]);
    assert_eq!(int::to_i64(runtime.ok(result)), Some(7));
    let result = construct(
        &mut runtime,
        BuiltinType::Int,
        &[instance, Value::int(10).expect("small constant")],
    );
    assert_eq!(int::to_i64(runtime.ok(result)), Some(2));
}

#[test]
fn wide_int_subclass_fields_follow_the_digit_owner_across_gc() {
    let mut rt = support::Runtime::new();
    let result = native_class(&mut rt, BuiltinType::Int, &SEVEN);
    let cls = rt.ok(result);
    let want = (num_bigint::BigInt::ONE << 401_usize) + 31_u32;
    let result = int::from_big(&mut rt, want.clone());
    let value = rt.ok(result);
    let result = call::call(&mut rt, cls, &[value], Value::NONE);
    let instance = rt.ok(result);
    let result = string::from_str(&mut rt, "number");
    let key = rt.ok(result);
    let result = attribute::setattr(&mut rt, instance, key, value);
    rt.ok(result);
    abi::rooted(&mut *rt, 2, |rt, roots| {
        roots.copy_from_slice(0, &[instance, key]);
        support::collect(rt);
    });
    rt.verify_heap();
    let result = attribute::getattr(&mut rt, instance, key);
    assert_eq!(int::to_big(rt.ok(result)), want);
    assert_eq!(int::to_big(instance), want);
}

fn reentrant_byte_source(rt: &mut Rt, definition: &'static MethodDef) -> PyResult<Value> {
    let cls = native_class(rt, BuiltinType::Object, definition)?;
    let indexed = call::call(rt, cls, &[], Value::NONE)?;
    let source = list::from_slice(rt, &[indexed, Value::int(3).expect("small constant")])?;
    let name = string::from_str(rt, "source")?;
    attribute::setattr(rt, indexed, name, source)?;
    Ok(source)
}

#[test]
fn from_bytes_rechecks_iteration_after_index_callback_mutates_source() {
    let mut runtime = support::Runtime::new();
    let result = reentrant_byte_source(&mut runtime, &CLEARING_INDEX);
    let source = runtime.ok(result);
    let cls = runtime.ty(BuiltinType::Int).value(&runtime);
    let result = method(&mut runtime, cls, "from_bytes", &[source]);
    assert_eq!(int::to_i64(runtime.ok(result)), Some(7));
    let result = container::len(&mut runtime, source);
    assert_eq!(runtime.ok(result), 0);

    let result = reentrant_byte_source(&mut runtime, &RAISING_INDEX);
    let source = runtime.ok(result);
    let result = method(&mut runtime, cls, "from_bytes", &[source]);
    runtime.expect_err(result, Exc::ValueError);
    let result = container::len(&mut runtime, source);
    assert_eq!(runtime.ok(result), 0);
}

#[test]
fn bytes_conversion_defaults_boundaries_and_signed_roundtrip() {
    let mut runtime = support::Runtime::new();
    let result = method(
        &mut runtime,
        Value::int(255).expect("small constant"),
        "to_bytes",
        &[],
    );
    let encoded = runtime.ok(result);
    assert_eq!(bytes::as_vec(encoded), Some(vec![255]));
    let cls = runtime.ty(BuiltinType::Int).value(&runtime);
    let result = method(&mut runtime, cls, "from_bytes", &[encoded]);
    assert_eq!(int::to_i64(runtime.ok(result)), Some(255));

    let result = method(
        &mut runtime,
        Value::int(-1).expect("small constant"),
        "to_bytes",
        &[],
    );
    runtime.expect_err(result, Exc::OverflowError);
    let result = method(
        &mut runtime,
        Value::int(256).expect("small constant"),
        "to_bytes",
        &[],
    );
    runtime.expect_err(result, Exc::OverflowError);
    let result = method(
        &mut runtime,
        Value::int(0).expect("small constant"),
        "to_bytes",
        &[Value::int(0).expect("small constant")],
    );
    assert_eq!(bytes::as_vec(runtime.ok(result)), Some(Vec::new()));

    let result = string::from_str(&mut runtime, "little");
    let little = runtime.ok(result);
    let result = string::from_str(&mut runtime, "signed");
    let signed_name = runtime.ok(result);
    let result = tuple::from_slice(&mut runtime, &[signed_name]);
    let keywords = runtime.ok(result);
    let result = string::from_str(&mut runtime, "to_bytes");
    let name = runtime.ok(result);
    let result = attribute::getattr(
        &mut runtime,
        Value::int(-129).expect("small constant"),
        name,
    );
    let function = runtime.ok(result);
    let result = call::call(
        &mut runtime,
        function,
        &[Value::int(2).expect("small constant"), little, Value::TRUE],
        keywords,
    );
    let encoded = runtime.ok(result);
    assert_eq!(bytes::as_vec(encoded), Some(vec![127, 255]));
    let result = string::from_str(&mut runtime, "from_bytes");
    let name = runtime.ok(result);
    let result = attribute::getattr(&mut runtime, cls, name);
    let function = runtime.ok(result);
    let result = call::call(
        &mut runtime,
        function,
        &[encoded, little, Value::TRUE],
        keywords,
    );
    assert_eq!(int::to_i64(runtime.ok(result)), Some(-129));
}

#[test]
fn enormous_right_shift_counts_and_negative_bitwise_operations() {
    let mut runtime = support::Runtime::new();
    let result = int::from_str_radix(&mut runtime, "1267650600228229401496703205376", 10);
    let huge = runtime.ok(result);
    let result = numeric::binary(
        &mut runtime,
        BinOp::RShift,
        Value::int(-7).expect("small constant"),
        huge,
    );
    assert_eq!(int::to_i64(runtime.ok(result)), Some(-1));
    let result = numeric::binary(
        &mut runtime,
        BinOp::And,
        huge,
        Value::int(-1).expect("small constant"),
    );
    assert!(numeric::compare(runtime.ok(result), huge, RichOp::Eq));
    let result = numeric::binary(
        &mut runtime,
        BinOp::Xor,
        huge,
        Value::int(-1).expect("small constant"),
    );
    assert_eq!(
        int::decimal_text(runtime.ok(result)),
        "-1267650600228229401496703205377"
    );
    let result = numeric::binary(
        &mut runtime,
        BinOp::LShift,
        Value::int(0).expect("small constant"),
        Value::int(-1).expect("small constant"),
    );
    runtime.expect_err(result, Exc::ValueError);
}

#[test]
fn immediate_overflow_promotes_and_cancellation_demotes() {
    let mut runtime = support::Runtime::new();
    let result = int::from_i64(&mut runtime, Value::INT_MAX);
    let maximum = runtime.ok(result);
    let one = Value::int(1).expect("small constant");
    let result = numeric::binary(&mut runtime, BinOp::Add, maximum, one);
    let promoted = runtime.ok(result);
    assert!(promoted.is_bigint());
    assert_eq!(int::decimal_text(promoted), "70368744177664");
    let result = numeric::binary(&mut runtime, BinOp::Sub, promoted, one);
    assert_eq!(runtime.ok(result), maximum);
    let minimum = Value::int(Value::INT_MIN).expect("immediate bound");
    let result = numeric::unary(&mut runtime, UnaryOp::Neg, minimum);
    assert!(numeric::compare(runtime.ok(result), promoted, RichOp::Eq));
    let result = numeric::binary(&mut runtime, BinOp::Sub, promoted, promoted);
    assert_eq!(runtime.ok(result), Value::int(0).expect("small constant"));
}

#[test]
fn signed_floor_remainder_and_modular_inverse() {
    let mut runtime = support::Runtime::new();
    for (a, b, quotient, remainder) in [(-7, 3, -3, 2), (7, -3, -3, -2), (-7, -3, 2, -1)] {
        let a = Value::int(a).expect("small constant");
        let b = Value::int(b).expect("small constant");
        let result = numeric::binary(&mut runtime, BinOp::FloorDiv, a, b);
        assert_eq!(int::to_i64(runtime.ok(result)), Some(quotient));
        let result = numeric::binary(&mut runtime, BinOp::Mod, a, b);
        assert_eq!(int::to_i64(runtime.ok(result)), Some(remainder));
    }
    for (a, b, m, expected) in [
        (3, -1, 11, 4),
        (3, -1, -11, -7),
        (2, -3, 5, 2),
        (4, 0, -1, 0),
    ] {
        let args = [a, b, m].map(|v| Value::int(v).expect("small constant"));
        let result = numeric::pow_mod(&mut runtime, args[0], args[1], args[2]);
        assert_eq!(int::to_i64(runtime.ok(result)), Some(expected));
    }
    let result = numeric::pow_mod(
        &mut runtime,
        Value::int(2).expect("small constant"),
        Value::int(-1).expect("small constant"),
        Value::int(4).expect("small constant"),
    );
    runtime.expect_err(result, Exc::ValueError);
}

#[test]
fn integer_division_rounds_once_even_when_operands_do_not_fit_float() {
    let mut runtime = support::Runtime::new();
    let result = int::from_str_radix(&mut runtime, &format!("1{}", "0".repeat(400)), 10);
    let huge = runtime.ok(result);
    let result = numeric::binary(&mut runtime, BinOp::TrueDiv, huge, huge);
    assert_eq!(runtime.ok(result).as_f64(), 1.0);
    let result = numeric::binary(
        &mut runtime,
        BinOp::TrueDiv,
        Value::int(0).expect("small constant"),
        Value::int(-3).expect("small constant"),
    );
    assert_eq!(runtime.ok(result).as_f64().to_bits(), (-0.0_f64).to_bits());
    let result = numeric::binary(
        &mut runtime,
        BinOp::TrueDiv,
        huge,
        Value::int(1).expect("small constant"),
    );
    runtime.expect_err(result, Exc::OverflowError);
}

#[test]
fn booleans_have_integer_arithmetic_but_boolean_bitwise_results() {
    let mut runtime = support::Runtime::new();
    let result = numeric::binary(&mut runtime, BinOp::Add, Value::TRUE, Value::TRUE);
    assert_eq!(int::to_i64(runtime.ok(result)), Some(2));
    let result = numeric::binary(&mut runtime, BinOp::And, Value::TRUE, Value::FALSE);
    assert_eq!(runtime.ok(result), Value::FALSE);
    let result = numeric::binary(
        &mut runtime,
        BinOp::Or,
        Value::TRUE,
        Value::int(2).expect("small constant"),
    );
    let result = runtime.ok(result);
    assert!(result.is_int());
    assert_eq!(int::to_i64(result), Some(3));
}

#[test]
fn exact_mixed_comparison_and_hashing() {
    let mut runtime = support::Runtime::new();
    let result = int::from_i64(&mut runtime, 9_007_199_254_740_993);
    let integer = runtime.ok(result);
    let float = Value::from_f64(9_007_199_254_740_992.0);
    assert!(numeric::compare(integer, float, RichOp::Gt));
    assert!(!numeric::compare(integer, float, RichOp::Eq));
    assert!(numeric::compare(
        Value::from_f64(f64::NAN),
        integer,
        RichOp::Ne
    ));
    assert!(!numeric::compare(
        Value::from_f64(f64::NAN),
        integer,
        RichOp::Ge
    ));
    for integer in [-9_007_199_254_740_992_i64, -1, 0, 1, 1_i64 << 60] {
        let result = int::from_i64(&mut runtime, integer);
        let value = runtime.ok(result);
        assert_eq!(int::hash(value), float::hash(integer as f64));
    }
    assert_eq!(float::hash(f64::INFINITY), 314159);
    assert_eq!(float::hash(-f64::INFINITY), -314159);
}

#[test]
fn unicode_integer_parser_and_prefix_underscore_rules() {
    let mut runtime = support::Runtime::new();
    for (text, base, expected) in [
        ("\u{a0}-١٢٣\u{2003}", 10, -123),
        ("0X_FF", 0, 255),
        ("0_0", 0, 0),
        ("１２３", 10, 123),
        ("z", 36, 35),
    ] {
        let result = string::from_str(&mut runtime, text);
        let text = runtime.ok(result);
        let result = construct(
            &mut runtime,
            BuiltinType::Int,
            &[text, Value::int(base).expect("small constant")],
        );
        assert_eq!(int::to_i64(runtime.ok(result)), Some(expected));
    }
    for text in ["01", "1__0", "_1", "0x_", "1\0", "\u{1c}1"] {
        let result = string::from_str(&mut runtime, text);
        let text = runtime.ok(result);
        let result = construct(
            &mut runtime,
            BuiltinType::Int,
            &[text, Value::int(0).expect("small constant")],
        );
        runtime.expect_err(result, Exc::ValueError);
    }
}

#[test]
fn digit_limits_exempt_power_of_two_bases() {
    let mut runtime = support::Runtime::new();
    runtime.shared_mut().int_max_str_digits = 3;
    let result = int::from_str_radix(&mut runtime, "1234", 10);
    runtime.expect_err(result, Exc::ValueError);
    let result = int::from_str_radix(&mut runtime, "ffff", 16);
    let integer = runtime.ok(result);
    let result = int::repr(&mut runtime, integer);
    runtime.expect_err(result, Exc::ValueError);
}

#[test]
fn integer_properties_and_large_negative_rounding() {
    let mut runtime = support::Runtime::new();
    for (integer, expected) in [(1250, 1200), (1350, 1400), (-1250, -1200), (-1350, -1400)] {
        let value = Value::int(integer).expect("small constant");
        let result = call::call_special(
            &mut runtime,
            Name::Round,
            value,
            &[Value::int(-2).expect("small constant")],
        );
        let rounded = runtime.ok(result).expect("round slot");
        assert_eq!(int::to_i64(rounded), Some(expected));
    }
    let result = method(
        &mut runtime,
        Value::int(-255).expect("small constant"),
        "bit_count",
        &[],
    );
    assert_eq!(int::to_i64(runtime.ok(result)), Some(8));
    let result = method(
        &mut runtime,
        Value::int(-256).expect("small constant"),
        "bit_length",
        &[],
    );
    assert_eq!(int::to_i64(runtime.ok(result)), Some(9));
}

#[test]
fn float_repr_hex_and_decimal_rounding_match_python() {
    let mut runtime = support::Runtime::new();
    for (number, expected) in [
        (1e-5, "1e-05"),
        (1e-4, "0.0001"),
        (1e15, "1000000000000000.0"),
        (1e16, "1e+16"),
        (-0.0, "-0.0"),
        (f64::from_bits(1), "5e-324"),
        (-1.5e-7, "-1.5e-07"),
        (5e-5, "5e-05"),
        (1.2345e-5, "1.2345e-05"),
        (f64::MAX, "1.7976931348623157e+308"),
        (-2.5e100, "-2.5e+100"),
        (1.25e16, "1.25e+16"),
    ] {
        assert_eq!(float::repr_text(number), expected);
    }
    for number in [f64::from_bits(1), -0.0, 0.1, 1.0, f64::MAX] {
        let result = method(&mut runtime, Value::from_f64(number), "hex", &[]);
        let text = runtime.ok(result);
        let cls = runtime.ty(BuiltinType::Float).value(&runtime);
        let result = method(&mut runtime, cls, "fromhex", &[text]);
        assert_eq!(runtime.ok(result).as_f64().to_bits(), number.to_bits());
    }
    for (number, digits, expected) in [
        (2.675, 2, 2.67_f64),
        (2.685, 2, 2.69),
        (0.125, 2, 0.12),
        (-0.5, 0, -0.0),
    ] {
        let result = call::call_special(
            &mut runtime,
            Name::Round,
            Value::from_f64(number),
            &[Value::int(digits).expect("small constant")],
        );
        let rounded = runtime.ok(result).expect("round slot");
        assert_eq!(rounded.as_f64().to_bits(), expected.to_bits());
    }
}

#[test]
fn nonfinite_integer_conversion_and_fractional_negative_power() {
    let mut runtime = support::Runtime::new();
    let result = float::to_int(&mut runtime, f64::NAN);
    runtime.expect_err(result, Exc::ValueError);
    let result = float::to_int(&mut runtime, f64::INFINITY);
    runtime.expect_err(result, Exc::OverflowError);
    let result = numeric::binary(
        &mut runtime,
        BinOp::Pow,
        Value::int(-2).expect("small constant"),
        Value::from_f64(0.5),
    );
    let result = runtime.ok(result);
    let (real, imag) = complex::parts(&runtime, result).expect("fractional power is complex");
    assert_eq!(real.to_bits(), 8.659560562354934e-17_f64.to_bits());
    assert_eq!(imag.to_bits(), std::f64::consts::SQRT_2.to_bits());
}

#[test]
fn complex_parsing_and_signed_zero_repr() {
    let mut runtime = support::Runtime::new();
    for (text, real, imag) in [
        ("j", 0.0, 1.0),
        (" (１２+٣j) ", 12.0, 3.0),
        ("1_0-2_0j", 10.0, -20.0),
    ] {
        let result = string::from_str(&mut runtime, text);
        let text = runtime.ok(result);
        let result = construct(&mut runtime, BuiltinType::Complex, &[text]);
        let result = runtime.ok(result);
        assert_eq!(complex::parts(&runtime, result), Some((real, imag)));
    }
    assert_eq!(complex::repr_text(-0.0, 1.0), "(-0+1j)");
    assert_eq!(complex::repr_text(0.0, -0.0), "-0j");
    let result = complex::new(&mut runtime, 2.0, 0.0);
    let value = runtime.ok(result);
    let result = number::binary_op(
        &mut runtime,
        BinOp::TrueDiv,
        value,
        Value::int(0).expect("small constant"),
    );
    runtime.expect_err(result, Exc::ZeroDivisionError);
}

//! Oracle-backed mini-language rounding, grouping and validation regressions.

mod support;

use abi::Value;
use objects::string::Str;
use objects::{Exc, Gc, Rt, format, int, repr, string};

fn formatted(rt: &mut Rt, value: Value, spec: &str) -> Value {
    let spec = string::from_str(rt, spec).expect("format spec");
    repr::format(rt, value, spec).expect("valid oracle format")
}

#[test]
fn binary64_rounding_and_exponent_rollover() {
    let mut runtime = support::Runtime::new();
    for (number, spec, expected) in [
        (2.675, ".2f", "2.67"),
        (2.5, ".0f", "2"),
        (3.5, ".0f", "4"),
        (9.999, ".3g", "10"),
        (9.999, ".2", "1e+01"),
        (0.000099999, ".4g", "0.0001"),
        (1.2345678901234567, ".25f", "1.2345678901234566904321355"),
        (f64::from_bits(1), ".17g", "4.9406564584124654e-324"),
        (f64::MAX, ".3e", "1.798e+308"),
        (-0.00001, "+z.3f", "+0.000"),
        (-0.0, "z%", "0.000000%"),
        (1.0, " >08", "     1.0"),
        (f64::INFINITY, "010f", "0000000inf"),
        (f64::NAN, "+010F", "+000000NAN"),
    ] {
        let result = formatted(&mut runtime, Value::from_f64(number), spec);
        assert_eq!(support::text(result), expected, "{number:?}, {spec}");
    }
}

#[test]
fn fractional_grouping_is_independent_of_integral_grouping() {
    let mut runtime = support::Runtime::new();
    for (spec, expected) in [
        (",.9_f", "1,234.567_890_000"),
        ("_.9,f", "1_234.567,890,000"),
        (".9_f", "1234.567_890_000"),
    ] {
        let result = formatted(&mut runtime, Value::from_f64(1234.56789), spec);
        assert_eq!(support::text(result), expected);
    }
    let result = formatted(&mut runtime, Value::from_f64(1234.5), "015,.6_f");
    assert_eq!(support::text(result), "001,234.500_000");
    let result = formatted(&mut runtime, Value::int(1).expect("small int"), "010,");
    assert_eq!(support::text(result), "00,000,001");
}

#[test]
fn radix_grouping_includes_every_digit_and_groups_from_the_right() {
    let mut runtime = support::Runtime::new();
    for (number, spec, expected) in [
        (1_114_111, "+#08_x", "+0x10_ffff"),
        (-4_611_686_018_427_387_903, " _x", "-3fff_ffff_ffff_ffff"),
        (9_007_199_254_740_991, "> #08_X", " 0X1F_FFFF_FFFF_FFFF"),
        (-140_737_488_355_327, "#010_x", "-0x7fff_ffff_ffff"),
        (0xabcde, "_x", "a_bcde"),
        (0xabcdef, "_X", "AB_CDEF"),
        (0x1e234f, "_x", "1e_234f"),
        (65_535, "_b", "1111_1111_1111_1111"),
        (65_535, "_o", "17_7777"),
        (65_535, "_d", "65_535"),
        (65_535, ",d", "65,535"),
        (65_535, "_", "65_535"),
        (65_535, ",", "65,535"),
    ] {
        let value = int::from_i64(&mut runtime, number).expect("integer");
        let result = formatted(&mut runtime, value, spec);
        assert_eq!(support::text(result), expected, "{number}, {spec}");
    }
}

#[test]
fn radix_grouping_distinguishes_sign_aware_zero_padding_from_alignment() {
    let mut runtime = support::Runtime::new();
    for (number, spec, expected) in [
        (0, "#012_b", "0b0_0000_0000"),
        (0, "#012_o", "0o0_0000_0000"),
        (0, "#012_x", "0x0_0000_0000"),
        (0, "+#012_X", "+0X0000_0000"),
        (15, "#012_x", "0x0_0000_000f"),
        (65_535, "#012_o", "0o0_0017_7777"),
        (65_535, "#012_x", "0x0_0000_ffff"),
        (65_535, "+#012_X", "+0X0000_FFFF"),
        (-65_535, "#012_x", "-0x0000_ffff"),
        (-65_535, "012_x", "-0_0000_ffff"),
        (65_535, "0>12_x", "00000000ffff"),
        (-65_535, "0>12_x", "0000000-ffff"),
        (65_535, "*>12_x", "********ffff"),
        (65_535, "<12_x", "ffff        "),
        (65_535, "^12_x", "    ffff    "),
        (65_535, "_>12x", "________ffff"),
        (65_535, "#012_b", "0b1111_1111_1111_1111"),
    ] {
        let value = int::from_i64(&mut runtime, number).expect("integer");
        let result = formatted(&mut runtime, value, spec);
        assert_eq!(support::text(result), expected, "{number}, {spec}");
    }
}

#[test]
fn grouping_rejects_invalid_presentation_combinations() {
    let mut runtime = support::Runtime::new();
    for (spec, message) in [
        (",b", "Cannot specify ',' with 'b'."),
        (",o", "Cannot specify ',' with 'o'."),
        (",x", "Cannot specify ',' with 'x'."),
        (",X", "Cannot specify ',' with 'X'."),
        (",n", "Cannot specify ',' with 'n'."),
        ("_n", "Cannot specify '_' with 'n'."),
        (",c", "Cannot specify ',' with 'c'."),
        ("_c", "Cannot specify '_' with 'c'."),
        (",s", "Cannot specify ',' with 's'."),
        ("_s", "Cannot specify '_' with 's'."),
        (",_b", "Cannot specify both ',' and '_'."),
        ("_,x", "Cannot specify both ',' and '_'."),
    ] {
        let spec = string::from_str(&mut runtime, spec).expect("spec");
        let result = repr::format(&mut runtime, Value::TRUE, spec);
        assert!(result.is_err());
        assert_eq!(
            support::describe_pending(&runtime),
            format!("ValueError: {message}")
        );
        runtime.expect_err(result, Exc::ValueError);
    }
}

#[test]
fn integer_radices_float_presentations_and_boolean_empty_spec() {
    let mut runtime = support::Runtime::new();
    let large = int::from_str_radix(&mut runtime, "18446744073709551616", 10).expect("big int");
    for (spec, expected) in [
        ("#_x", "0x1_0000_0000_0000_0000"),
        (".2e", "1.84e+19"),
        (",d", "18,446,744,073,709,551,616"),
    ] {
        let result = formatted(&mut runtime, large, spec);
        assert_eq!(support::text(result), expected);
    }
    let result = formatted(&mut runtime, Value::TRUE, "");
    assert_eq!(support::text(result), "True");
    let result = formatted(&mut runtime, Value::TRUE, "04d");
    assert_eq!(support::text(result), "0001");
}

#[test]
fn text_width_counts_code_points_and_retains_surrogates() {
    let mut runtime = support::Runtime::new();
    let text = string::from_code_points(&mut runtime, &[0x1f980, 0xd800, 0x301])
        .expect("surrogate string");
    let spec = string::from_str(&mut runtime, "é^6.2s").expect("spec");
    let result = repr::format(&mut runtime, text, spec).expect("string format");
    let result = Gc::<Str>::downcast(result).expect("str");
    assert_eq!(
        string::code_points(result).collect::<Vec<_>>(),
        [0xe9, 0xe9, 0x1f980, 0xd800, 0xe9, 0xe9]
    );
}

#[test]
fn complex_default_presentation_and_signed_zero() {
    let mut runtime = support::Runtime::new();
    for (real, imag, spec, expected) in [
        (1.0, 2.0, "", "(1+2j)"),
        (0.0, 2.0, "", "2j"),
        (-0.0, 2.0, "z", "(0+2j)"),
        (1.0, -0.0, "z.1f", "1.0+0.0j"),
        (1.0, 2.0, "#", "(1.+2.j)"),
        (1.0, 2.0, "#.2", "(1.0+2.0j)"),
        (1234.5, 9876.25, ",.3_f", "1,234.500+9,876.250j"),
    ] {
        let spec = string::from_str(&mut runtime, spec).expect("spec");
        let spec = Gc::<Str>::downcast(spec).expect("str");
        let result =
            format::format_complex(&mut runtime, real, imag, spec).expect("complex format");
        assert_eq!(support::text(result), expected);
    }
}

#[test]
fn invalid_combination_errors_have_python_precedence() {
    let mut runtime = support::Runtime::new();
    for (number, spec, message) in [
        (
            Value::TRUE,
            "s",
            "Unknown format code 's' for object of type 'bool'",
        ),
        (
            Value::TRUE,
            "z.2d",
            "Precision not allowed in integer format specifier",
        ),
        (
            Value::TRUE,
            "+z#c",
            "Negative zero coercion (z) not allowed in integer format specifier",
        ),
        (
            Value::from_f64(1.0),
            "_,f",
            "Cannot specify both ',' and '_'.",
        ),
        (
            Value::from_f64(1.0),
            "..2f",
            "Format specifier missing precision",
        ),
        (Value::from_f64(1.0), ".2_n", "Cannot specify '_' with 'n'."),
    ] {
        let spec = string::from_str(&mut runtime, spec).expect("spec");
        let result = repr::format(&mut runtime, number, spec);
        assert!(result.is_err());
        assert_eq!(
            support::describe_pending(&runtime),
            format!("ValueError: {message}")
        );
        runtime.expect_err(result, Exc::ValueError);
    }
}

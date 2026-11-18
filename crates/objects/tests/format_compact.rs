//! Compact format words and string plans, checked against CPython 3.15.2's `format` and
//! f-string results.

mod support;

use abi::Value;
use objects::{format, string, tuple};

#[test]
fn compact_words_format_like_cpython() {
    let mut runtime = support::Runtime::new();
    let text = string::from_str(&mut runtime, "é").expect("str");
    let long = string::from_str(&mut runtime, "abcdef").expect("str");
    for (value, spec, expected) in [
        (
            Value::int(-1_234_567).expect("int"),
            "*>+14,",
            "****-1,234,567",
        ),
        (Value::int(255).expect("int"), "#010x", "0x000000ff"),
        (Value::from_f64(1.23456), ".3f", "1.235"),
        (Value::from_f64(-0.0), "z.1f", "0.0"),
        (text, "★^5", "★★é★★"),
        (Value::int(42).expect("int"), "", "42"),
        (Value::from_f64(1e16), "", "1e+16"),
        (long, ".2", "ab"),
    ] {
        let spec_text = string::from_str(&mut runtime, spec).expect("spec");
        let spec_str = objects::Gc::<objects::string::Str>::exact(spec_text).expect("exact");
        let word = format::compact_spec(value, spec_str, 0).expect("compact word");
        let result = format::format_compact(&mut runtime, value, word).expect("formatted");
        assert_eq!(support::text(result), expected, "{spec}");
    }
}

#[test]
fn rejected_specs_keep_the_general_path() {
    let mut runtime = support::Runtime::new();
    for (value, spec) in [
        (Value::int(3).expect("int"), ".2"),
        (Value::int(3).expect("int"), "c"),
        (Value::from_f64(1.5), "n"),
        (Value::TRUE, ">5"),
        (Value::int(3).expect("int"), "abc"),
    ] {
        let spec_text = string::from_str(&mut runtime, spec).expect("spec");
        let spec_str = objects::Gc::<objects::string::Str>::exact(spec_text).expect("exact");
        assert_eq!(format::compact_spec(value, spec_str, 0), None, "{spec}");
    }
}

#[test]
fn plans_lay_fields_out_in_one_string() {
    let mut runtime = support::Runtime::new();
    let colon = string::from_str(&mut runtime, ":").expect("str");
    let bar = string::from_str(&mut runtime, "|").expect("str");
    let ab = string::from_str(&mut runtime, "ab").expect("str");
    let xyz = string::from_str(&mut runtime, "xyz").expect("str");
    let word = |runtime: &mut support::Runtime, value: Value, spec: &str| {
        let spec_text = string::from_str(runtime, spec).expect("spec");
        let spec_str = objects::Gc::<objects::string::Str>::exact(spec_text).expect("exact");
        let word = format::compact_spec(value, spec_str, 0).expect("compact word");
        [
            Value::int((word >> 32) as i64).expect("high"),
            Value::int((word & 0xffff_ffff) as i64).expect("low"),
        ]
    };
    let seven = Value::int(7).expect("int");
    let minus_three = Value::int(-3).expect("int");
    let [h0, l0] = word(&mut runtime, seven, "");
    let [h1, l1] = word(&mut runtime, minus_three, ">4");
    let [h2, l2] = word(&mut runtime, xyz, ".1");
    let items = [h0, l0, colon, Value::NONE, bar, h1, l1, h2, l2];
    let plan = tuple::from_slice(&mut runtime, &items).expect("plan");
    let plan = objects::Gc::<objects::tuple::Tuple>::exact(plan).expect("tuple");
    let values = [seven, ab, minus_three, xyz];
    let result = format::build_plan(&mut runtime, tuple::as_slice(&plan), &values)
        .expect("well-formed plan")
        .expect("built");
    assert_eq!(support::text(result), "7:ab|  -3x");
    assert!(format::build_plan(&mut runtime, &[Value::NONE], &[seven]).is_none());
}

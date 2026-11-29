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

#[test]
fn plan_length_and_ascii_layout_agree_with_the_built_plan() {
    let mut runtime = support::Runtime::new();
    let abc = string::from_str(&mut runtime, "abc").expect("str");
    let wide = string::from_str(&mut runtime, "é").expect("str");
    let big = Value::int(-1_234_567_890_123).expect("int");
    let cases = [
        (Value::int(0).expect("int"), "", "0"),
        (big, "", "-1234567890123"),
        (big, ",", "-1,234,567,890,123"),
        (big, "_x", "-11f_71fb_04cb"),
        (Value::int(5).expect("int"), "#010b", "0b00000101"),
        (Value::int(255).expect("int"), "+#o", "+0o377"),
        (Value::int(255).expect("int"), " X", " FF"),
        (Value::int(-42).expect("int"), "0=8,", "-000,042"),
        (Value::int(42).expect("int"), "*^7d", "**42***"),
        (abc, ">6.2", "    ab"),
        (abc, "-<5", "abc--"),
        (abc, "", "abc"),
        (wide, "^3", " é "),
    ];
    for (value, spec, expected) in cases {
        let spec_text = string::from_str(&mut runtime, spec).expect("spec");
        let spec_str = objects::Gc::<objects::string::Str>::exact(spec_text).expect("exact");
        let word = format::compact_spec(value, spec_str, 0).expect("compact word");
        let items = [
            Value::int((word >> 32) as i64).expect("high"),
            Value::int((word & 0xffff_ffff) as i64).expect("low"),
        ];
        let built = format::build_plan(&mut runtime, &items, &[value])
            .expect("well-formed plan")
            .expect("built");
        assert_eq!(support::text(built), expected, "{spec}");
        let length = format::plan_length(&runtime, &items, &[value]).expect("length");
        assert_eq!(length, expected.chars().count(), "{spec}");
        let mut workspace = format::AsciiPlan::empty();
        match workspace.layout(&runtime, &items, &[value]) {
            Some(plan) => {
                let mut out = vec![0_u8; plan.byte_len()];
                // SAFETY: `out` holds `byte_len()` bytes; the plan's values are live.
                unsafe { plan.write(out.as_mut_ptr()) };
                assert_eq!(out, expected.as_bytes(), "{spec}");
            }
            None => assert!(!expected.is_ascii(), "{spec}"),
        }
    }
}

#[test]
fn a_spec_text_keeps_one_word_per_value_class() {
    let mut runtime = support::Runtime::new();
    let text = string::from_str(&mut runtime, "abc").expect("str");
    let number = Value::int(3).expect("int");
    let signed = string::from_str(&mut runtime, "+5").expect("spec");
    let signed = objects::Gc::<objects::string::Str>::exact(signed).expect("exact");
    let precise = string::from_str(&mut runtime, ".2").expect("spec");
    let precise = objects::Gc::<objects::string::Str>::exact(precise).expect("exact");
    // Asked twice, so the second answers come from the memo.
    for _ in 0..2 {
        let word = format::compact_spec(number, signed, 0).expect("int word");
        let result = format::format_compact(&mut runtime, number, word).expect("formatted");
        assert_eq!(support::text(result), "   +3");
        assert_eq!(format::compact_spec(text, signed, 0), None);
        let word = format::compact_spec(text, precise, 0).expect("str word");
        let result = format::format_compact(&mut runtime, text, word).expect("formatted");
        assert_eq!(support::text(result), "ab");
        assert_eq!(format::compact_spec(number, precise, 0), None);
    }
}

//! Integers stored inline (`i128` range) agree with arbitrary-precision arithmetic at every
//! representation boundary: the immediate range, `i64`, `u64` and `i128`.

mod support;

use abi::Value;
use num_bigint::{BigInt as Integer, Sign};
use objects::compare::RichOp;
use objects::number::{BinOp, UnaryOp};
use objects::string::Str;
use objects::{Gc, int, numeric};

const TEXTS: [&str; 26] = [
    "0",
    "1",
    "-1",
    "-3",
    "7",
    "63",
    "64",
    "127",
    "70368744177663",
    "70368744177664",
    "-70368744177664",
    "-70368744177665",
    "4611686018427387904",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "-9223372036854775809",
    "18446744073709551615",
    "18446744073709551616",
    "-18446744073709551617",
    "170141183460469231731687303715884105727",
    "170141183460469231731687303715884105728",
    "-170141183460469231731687303715884105728",
    "-170141183460469231731687303715884105729",
    "340282366920938463463374607431768211456",
    "-1267650600228229401496703205376",
];

/// CPython's integer hash, computed on the arbitrary-precision value.
fn python_hash(x: &Integer) -> i64 {
    let modulus = Integer::from((1_i64 << 61) - 1);
    let reduced = Integer::from(x.magnitude().clone()) % &modulus;
    let reduced = i64::try_from(&reduced).expect("reduced hash");
    let result = if x.sign() == Sign::Minus {
        -reduced
    } else {
        reduced
    };
    if result == -1 { -2 } else { result }
}

/// The exact result of `x op y` with Python semantics, or `None` where the operation raises
/// or is out of this test's scope.
fn expected(op: BinOp, x: &Integer, y: &Integer) -> Option<Integer> {
    let zero = Integer::from(0);
    Some(match op {
        BinOp::Add => x + y,
        BinOp::Sub => x - y,
        BinOp::Mul => x * y,
        BinOp::And => x & y,
        BinOp::Or => x | y,
        BinOp::Xor => x ^ y,
        BinOp::FloorDiv if *y != zero => numeric::floor_divmod(x, y).0,
        BinOp::Mod if *y != zero => numeric::floor_divmod(x, y).1,
        BinOp::LShift if *y >= zero && *y <= Integer::from(200) => {
            x << usize::try_from(y).expect("small count")
        }
        BinOp::RShift if *y >= zero && *y <= Integer::from(200) => {
            let divisor = Integer::from(1) << usize::try_from(y).expect("small count");
            numeric::floor_divmod(x, &divisor).0
        }
        _ => return None,
    })
}

#[test]
fn inline_wide_ints_agree_with_arbitrary_precision_at_every_boundary() {
    let mut runtime = support::Runtime::new();
    let operators = [
        BinOp::Add,
        BinOp::Sub,
        BinOp::Mul,
        BinOp::And,
        BinOp::Or,
        BinOp::Xor,
        BinOp::FloorDiv,
        BinOp::Mod,
        BinOp::LShift,
        BinOp::RShift,
    ];
    for left in TEXTS {
        for right in TEXTS {
            let x: Integer = left.parse().expect("test literal");
            let y: Integer = right.parse().expect("test literal");
            for op in operators {
                let Some(want) = expected(op, &x, &y) else {
                    continue;
                };
                let result = int::from_str_radix(&mut runtime, left, 10);
                let a = runtime.ok(result);
                let result = int::from_str_radix(&mut runtime, right, 10);
                let b = runtime.ok(result);
                let result = numeric::binary(&mut runtime, op, a, b);
                let got = runtime.ok(result);
                assert_eq!(
                    int::decimal_text(got),
                    want.to_string(),
                    "{left} {op:?} {right}"
                );
                let immediate = i64::try_from(&want).ok().and_then(Value::int);
                assert_eq!(got.is_int(), immediate.is_some(), "{left} {op:?} {right}");
                assert_eq!(int::hash(got), python_hash(&want), "{left} {op:?} {right}");
                assert_eq!(int::to_big(got), want, "{left} {op:?} {right}");
            }
            let result = int::from_str_radix(&mut runtime, left, 10);
            let a = runtime.ok(result);
            let result = int::from_str_radix(&mut runtime, right, 10);
            let b = runtime.ok(result);
            assert_eq!(numeric::compare(a, b, RichOp::Lt), x < y, "{left} < {right}");
            assert_eq!(numeric::compare(a, b, RichOp::Eq), x == y, "{left} == {right}");
        }
    }
}

#[test]
fn inline_wide_ints_convert_hash_and_negate_like_arbitrary_ones() {
    let mut runtime = support::Runtime::new();
    for text in TEXTS {
        let x: Integer = text.parse().expect("test literal");
        let units: Vec<u32> = text.bytes().map(u32::from).collect();
        let result = int::parse(&mut runtime, &units, 10);
        let parsed = runtime.ok(result);
        assert_eq!(int::decimal_text(parsed), text);
        assert_eq!(int::hash(parsed), python_hash(&x), "hash({text})");
        assert_eq!(int::is_negative(parsed), x.sign() == Sign::Minus);
        assert_eq!(int::to_i64(parsed), i64::try_from(&x).ok(), "to_i64({text})");
        let result = int::to_f64(&mut runtime, parsed);
        let float = runtime.ok(result);
        let result = int::big_to_f64(&mut runtime, &x);
        assert_eq!(float.to_bits(), runtime.ok(result).to_bits(), "float({text})");
        let result = int::repr(&mut runtime, parsed);
        let repr = Gc::<Str>::downcast(runtime.ok(result)).expect("repr is a str");
        assert_eq!(format!("{}", &*repr), text, "repr({text})");
        for (op, want) in [(UnaryOp::Neg, -&x), (UnaryOp::Invert, !&x)] {
            let result = numeric::unary(&mut runtime, op, parsed);
            let got = runtime.ok(result);
            assert_eq!(int::decimal_text(got), want.to_string(), "{op:?} {text}");
        }
        let radix = int::radix_text(parsed, 16);
        assert_eq!(radix, x.magnitude().to_str_radix(16), "hex({text})");
    }
}

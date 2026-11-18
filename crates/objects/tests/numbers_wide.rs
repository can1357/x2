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
            assert_eq!(
                numeric::compare(a, b, RichOp::Lt),
                x < y,
                "{left} < {right}"
            );
            assert_eq!(
                numeric::compare(a, b, RichOp::Eq),
                x == y,
                "{left} == {right}"
            );
        }
    }
}

#[test]
fn bigint_floor_division_resolves_near_multiples_in_the_low_limb() {
    let mut runtime = support::Runtime::new();
    let d: Integer = (Integer::ONE << 223_usize) + (Integer::ONE << 74_usize) + 17_u32;
    for q in [1, (1_u64 << 35) + 3] {
        for offset in [-1_i32, 0, 1] {
            let a = &d * q + offset;
            for (sx, sy) in [(1_i32, 1_i32), (1, -1), (-1, 1), (-1, -1)] {
                let x = &a * sx;
                let y = &d * sy;
                let mut want_q = Integer::from(q) * (sx * sy);
                if offset * sx * sy < 0 {
                    want_q -= 1_u32;
                }
                let want_r = &x - &y * &want_q;
                let result = int::from_big(&mut runtime, x);
                let left = runtime.ok(result);
                let result = int::from_big(&mut runtime, y);
                let right = runtime.ok(result);
                for (op, want) in [(BinOp::FloorDiv, want_q), (BinOp::Mod, want_r)] {
                    let result = numeric::binary(&mut runtime, op, left, right);
                    assert_eq!(
                        int::to_big(runtime.ok(result)),
                        want,
                        "{q} {offset} {sx} {sy} {op:?}"
                    );
                }
            }
        }
    }
}

fn run_binary(rt: &mut support::Runtime, op: BinOp, x: Integer, y: Integer) -> Integer {
    let result = int::from_big(rt, x);
    let left = rt.ok(result);
    let result = int::from_big(rt, y);
    let right = rt.ok(result);
    let result = numeric::binary(rt, op, left, right);
    int::to_big(rt.ok(result))
}

#[test]
fn near_radix_remainders_fold_carries_and_preserve_divisor_sign() {
    let mut rt = support::Runtime::new();
    for (k, c) in [(2, u64::MAX), (3, 1), (7, (1 << 54) + 19), (16, 3)] {
        let radix = Integer::ONE << (64_usize * k);
        let m = &radix - c;
        let square = &m * &m;
        for a in [
            &m - 1_u32,
            m.clone(),
            &m + 1_u32,
            &square - 1_u32,
            square,
            (&radix - 1_u32).pow(3),
            radix.pow(2) + 1_u32,
        ] {
            for sx in [1_i32, -1] {
                for sy in [1_i32, -1] {
                    let (x, y) = (&a * sx, &m * sy);
                    let expected = numeric::floor_divmod(&x, &y).1;
                    assert_eq!(run_binary(&mut rt, BinOp::Mod, x, y), expected);
                }
            }
        }
    }
}

#[test]
fn integer_powers_promote_without_changing_sign_or_special_bases() {
    let mut rt = support::Runtime::new();
    for base in [Integer::from(-7), -((Integer::ONE << 137_usize) + 11_u32)] {
        for exponent in [0_u32, 1, 2, 3, 96, 127, 512, 513] {
            assert_eq!(
                run_binary(&mut rt, BinOp::Pow, base.clone(), exponent.into()),
                base.pow(exponent)
            );
        }
    }
    for base in [0_i32, 1, -1] {
        for parity in [0_u32, 1] {
            let exponent = (Integer::ONE << 33_usize) + parity;
            let expected = if base == -1 && parity == 0 { 1 } else { base };
            assert_eq!(
                run_binary(&mut rt, BinOp::Pow, base.into(), exponent),
                Integer::from(expected)
            );
        }
    }
}

#[test]
fn bigint_short_quotient_division_of_large_operands_is_exact() {
    let mut runtime = support::Runtime::new();
    for d in [
        (Integer::ONE << 8_191_usize) + 1_u32,
        (Integer::ONE << 8_192_usize) - 1_u32,
        Integer::from(3_u32).pow(50_000_u32),
    ] {
        for q in [
            Integer::ONE,
            Integer::from(9_u32),
            Integer::from(u64::MAX),
            (Integer::ONE << 1_000_usize) - 1_u32,
        ] {
            for offset in [Integer::from(-1), Integer::ZERO, Integer::ONE, &d - 1_u32] {
                let a = &d * &q + offset;
                for (sx, sy) in [(1_i32, 1_i32), (1, -1), (-1, 1), (-1, -1)] {
                    let x = &a * sx;
                    let y = &d * sy;
                    // Floor quotient from the exact truncating one.
                    let mut want_q = &x / &y;
                    if (&x % &y).sign() != Sign::NoSign && (x.sign() != y.sign()) {
                        want_q -= 1_u32;
                    }
                    let want_r = &x - &y * &want_q;
                    let result = int::from_big(&mut runtime, x);
                    let left = runtime.ok(result);
                    let result = int::from_big(&mut runtime, y);
                    let right = runtime.ok(result);
                    for (op, want) in [(BinOp::FloorDiv, &want_q), (BinOp::Mod, &want_r)] {
                        let result = numeric::binary(&mut runtime, op, left, right);
                        assert_eq!(&int::to_big(runtime.ok(result)), want, "{op:?} {sx} {sy}");
                    }
                    let (dq, dr) = numeric::floor_divmod(&int::to_big(left), &int::to_big(right));
                    assert_eq!((&dq, &dr), (&want_q, &want_r), "divmod {sx} {sy}");
                }
            }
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
        assert_eq!(
            int::to_i64(parsed),
            i64::try_from(&x).ok(),
            "to_i64({text})"
        );
        let result = int::to_f64(&mut runtime, parsed);
        let float = runtime.ok(result);
        let result = int::big_to_f64(&mut runtime, &x);
        assert_eq!(
            float.to_bits(),
            runtime.ok(result).to_bits(),
            "float({text})"
        );
        let result = int::repr(&mut runtime, parsed);
        let repr = Gc::<Str>::downcast(runtime.ok(result)).expect("repr is a str");
        assert_eq!(format!("{}", *repr), text, "repr({text})");
        for (op, want) in [(UnaryOp::Neg, -&x), (UnaryOp::Invert, !&x)] {
            let result = numeric::unary(&mut runtime, op, parsed);
            let got = runtime.ok(result);
            assert_eq!(int::decimal_text(got), want.to_string(), "{op:?} {text}");
        }
        let radix = int::radix_text(parsed, 16);
        assert_eq!(radix, x.magnitude().to_str_radix(16), "hex({text})");
    }
}

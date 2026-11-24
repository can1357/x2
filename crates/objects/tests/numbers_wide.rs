//! Integers stored inline (`i128` range, then limbs) agree with arbitrary-precision arithmetic
//! at every representation boundary: the immediate range, `i64`, `u64`, `i128` and the inline
//! limb limit.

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

/// A deterministic integer of exactly `limbs` 64-bit limbs whose words mix the extremes that
/// stress carries and quotient estimates with arbitrary bits.
fn patterned(limbs: usize, seed: u64) -> Integer {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut value = Integer::ZERO;
    for index in 0..limbs {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let word = match state % 7 {
            0 => 0,
            1 => u64::MAX,
            2 => 1 << 63,
            3 => 1,
            4 => u64::MAX - 1,
            _ => state,
        };
        // The most significant word comes first and fixes the limb count.
        let word = if index == 0 { word.max(1) } else { word };
        value = (value << 64_usize) + word;
    }
    value
}

fn value(rt: &mut support::Runtime, number: &Integer) -> Value {
    let result = int::from_big(rt, number.clone());
    rt.ok(result)
}

fn apply(rt: &mut support::Runtime, op: BinOp, a: Value, b: Value) -> Value {
    let result = numeric::binary(rt, op, a, b);
    rt.ok(result)
}

const SIGNS: [(i32, i32); 4] = [(1, 1), (1, -1), (-1, 1), (-1, -1)];

#[test]
fn limb_kernels_agree_with_arbitrary_precision_on_both_sides_of_the_inline_limit() {
    let mut rt = support::Runtime::new();
    // Limb counts around `i128`, the 512-bit products of 256-bit fields, and the inline limit.
    let sizes = [1_usize, 2, 3, 4, 5, 8, 9, 12, 15, 16, 17];
    let two = Value::int(2).expect("small int");
    let mut seed = 0;
    for left in sizes {
        for right in sizes {
            for _ in 0..4 {
                seed += 2;
                let (x, y) = (patterned(left, seed), patterned(right, seed + 1));
                for (sx, sy) in SIGNS {
                    let (x, y) = (&x * sx, &y * sy);
                    let (a, b) = (value(&mut rt, &x), value(&mut rt, &y));
                    for op in [
                        BinOp::Add,
                        BinOp::Sub,
                        BinOp::Mul,
                        BinOp::FloorDiv,
                        BinOp::Mod,
                    ] {
                        let want = expected(op, &x, &y).expect("nonzero divisor");
                        let got = apply(&mut rt, op, a, b);
                        assert_eq!(int::to_big(got), want, "{x} {op:?} {y}");
                        let immediate = i64::try_from(&want).ok().and_then(Value::int);
                        assert_eq!(got.is_int(), immediate.is_some(), "{x} {op:?} {y}");
                        assert_eq!(int::hash(got), python_hash(&want), "{x} {op:?} {y}");
                    }
                    let square = apply(&mut rt, BinOp::Pow, a, two);
                    assert_eq!(int::to_big(square), &x * &x, "{x} ** 2");
                    for (op, want) in [
                        (RichOp::Lt, x < y),
                        (RichOp::Le, x <= y),
                        (RichOp::Eq, x == y),
                        (RichOp::Gt, x > y),
                    ] {
                        assert_eq!(numeric::compare(a, b, op), want, "{x} {op:?} {y}");
                    }
                    // An equal value in a second object.
                    let twin = value(&mut rt, &x);
                    assert!(numeric::compare(a, twin, RichOp::Eq), "{x} == {x}");
                    assert!(numeric::compare(a, twin, RichOp::Ge), "{x} >= {x}");
                    assert!(!numeric::compare(a, twin, RichOp::Lt), "{x} < {x}");
                    assert!(!numeric::compare(a, twin, RichOp::Ne), "{x} != {x}");
                }
            }
        }
    }
}

#[test]
fn inline_floor_division_corrects_estimates_and_rounds_negative_quotients_down() {
    const TOP: u64 = 1 << 63;
    let mut rt = support::Runtime::new();
    let from_limbs = |limbs: &[u64]| {
        limbs
            .iter()
            .rev()
            .fold(Integer::ZERO, |value, &limb| (value << 64_usize) + limb)
    };
    let cases = [
        // A quotient digit estimated one too high, found only by the subtraction.
        (
            from_limbs(&[3_u64, 0, TOP]),
            from_limbs(&[1_u64, 0, TOP >> 2]),
        ),
        // Estimates capped at the largest digit.
        (
            from_limbs(&[0_u64, u64::MAX - 1, TOP]),
            from_limbs(&[u64::MAX, TOP]),
        ),
        (from_limbs(&[0_u64, 0, TOP]), from_limbs(&[1_u64, TOP])),
        // All-ones quotients: flooring a negative one carries into a further limb.
        (from_limbs(&[u64::MAX, u64::MAX]), from_limbs(&[0_u64, 1])),
        (from_limbs(&[u64::MAX; 4]), from_limbs(&[0_u64, 0, 1])),
        (from_limbs(&[u64::MAX; 16]), from_limbs(&[0_u64, 1])),
        (from_limbs(&[u64::MAX, u64::MAX]), from_limbs(&[2_u64])),
        // One-limb divisors, exact and not.
        (from_limbs(&[5_u64, 7, 9]), from_limbs(&[u64::MAX])),
        (from_limbs(&[0_u64, 0, 0, 1]), from_limbs(&[3_u64])),
        (from_limbs(&[0_u64, 0, 0, 6]), from_limbs(&[3_u64])),
        // Exact multi-limb quotients, including equal magnitudes.
        (from_limbs(&[7_u64, 0, 5, 9]), from_limbs(&[7_u64, 0, 5, 9])),
        (
            from_limbs(&[7_u64, 0, 5, 9]) * from_limbs(&[u64::MAX, 11, TOP]),
            from_limbs(&[7_u64, 0, 5, 9]),
        ),
    ];
    for (n, d) in cases {
        for (sx, sy) in SIGNS {
            // Both orders: the smaller magnitude divided by the larger floors to 0 or -1.
            for (x, y) in [(&n * sx, &d * sy), (&d * sx, &n * sy)] {
                let (want_q, want_r) = numeric::floor_divmod(&x, &y);
                let (a, b) = (value(&mut rt, &x), value(&mut rt, &y));
                let q = apply(&mut rt, BinOp::FloorDiv, a, b);
                assert_eq!(int::to_big(q), want_q, "{x} // {y}");
                let immediate = i64::try_from(&want_q).ok().and_then(Value::int);
                assert_eq!(q.is_int(), immediate.is_some(), "{x} // {y}");
                assert_eq!(int::hash(q), python_hash(&want_q), "{x} // {y}");
                let r = apply(&mut rt, BinOp::Mod, a, b);
                assert_eq!(int::to_big(r), want_r, "{x} % {y}");
            }
        }
    }
    let big = value(&mut rt, &from_limbs(&[1_u64, 2, 3]));
    let zero = Value::int(0).expect("small int");
    let result = numeric::binary(&mut rt, BinOp::FloorDiv, big, zero);
    rt.expect_err(result, objects::Exc::ZeroDivisionError);
    assert_eq!(
        int::to_i64(apply(&mut rt, BinOp::FloorDiv, zero, big)),
        Some(0)
    );
}

#[test]
fn modular_field_arithmetic_on_256_bit_ints_never_leaves_exact_results() {
    let mut rt = support::Runtime::new();
    // secp256k1's field prime `2**256 - 2**32 - 977` and a group order with no special form.
    let prime = (Integer::ONE << 256_usize) - (Integer::ONE << 32_usize) - 977_u32;
    let order = &prime - (Integer::from(u64::MAX) << 70_usize) - 12_345_u32;
    for modulus in [prime, order] {
        let m = value(&mut rt, &modulus);
        let zero = Value::int(0).expect("small int");
        let two = Value::int(2).expect("small int");
        for seed in 1..=24_u64 {
            let field = |salt: u64| patterned(4, seed * 8 + salt) % &modulus;
            let (x, y, z) = (field(0), field(1), field(2));
            let (a, b, c) = (value(&mut rt, &x), value(&mut rt, &y), value(&mut rt, &z));
            // A sum squared: ten limbs before the reduction.
            let sum = apply(&mut rt, BinOp::Add, a, b);
            let square = apply(&mut rt, BinOp::Pow, sum, two);
            let got = apply(&mut rt, BinOp::Mod, square, m);
            let want = (&x + &y) * (&x + &y) % &modulus;
            assert_eq!(int::to_big(got), want, "({x} + {y}) ** 2 % {modulus}");
            // A triple product: twelve limbs, and its negation, which `%` maps back into range.
            let product = apply(&mut rt, BinOp::Mul, a, b);
            let product = apply(&mut rt, BinOp::Mul, product, c);
            let got = apply(&mut rt, BinOp::Mod, product, m);
            let want = &x * &y * &z % &modulus;
            assert_eq!(int::to_big(got), want, "{x} * {y} * {z} % {modulus}");
            assert!(!numeric::compare(got, zero, RichOp::Lt));
            assert!(numeric::compare(got, m, RichOp::Lt));
            let negated = apply(&mut rt, BinOp::Sub, zero, product);
            let got = apply(&mut rt, BinOp::Mod, negated, m);
            let want = (&modulus - want) % &modulus;
            assert_eq!(int::to_big(got), want, "-({x} * {y} * {z}) % {modulus}");
            // Euclid's extended algorithm, as modular inversion loops write it.
            if x.sign() == Sign::NoSign {
                continue;
            }
            let (mut low, mut high) = (a, m);
            let (mut s, mut u) = (zero, Value::int(1).expect("small int"));
            while !numeric::compare(low, zero, RichOp::Eq) {
                let q = apply(&mut rt, BinOp::FloorDiv, high, low);
                let r = apply(&mut rt, BinOp::Mod, high, low);
                let step = apply(&mut rt, BinOp::Mul, u, q);
                let next = apply(&mut rt, BinOp::Sub, s, step);
                (high, low) = (low, r);
                (s, u) = (u, next);
            }
            if int::to_i64(high) == Some(1) {
                let inverse = apply(&mut rt, BinOp::Mod, s, m);
                let check = apply(&mut rt, BinOp::Mul, inverse, a);
                let check = apply(&mut rt, BinOp::Mod, check, m);
                assert_eq!(int::to_i64(check), Some(1), "1 / {x} mod {modulus}");
            }
        }
    }
}

#[test]
fn boxed_scalar_product_borrows_wide_payload_for_both_signs() {
    let mut rt = support::Runtime::new();
    let out = int::Output::Js(rt.ty(objects::BuiltinType::Int));
    for x in [patterned(17, 42), -patterned(128, 17)] {
        let result = out.from_digits(&mut rt, x.sign() == Sign::Minus, x.iter_u32_digits());
        let wide = Gc::<int::BigInt>::downcast(rt.ok(result)).expect("boxed integer");
        for scalar in [0, 1, -1, 2, 13, i64::MIN, i64::MAX] {
            let result = numeric::js_scale_magnitude(&mut rt, wide, i128::from(scalar)).expect("wide scalar product");
            assert_eq!(int::to_big(rt.ok(result)), &x * scalar);
        }
    }
}

#[test]
fn guarded_js_square_covers_all_storage_and_positive_result_boundaries() {
    let mut rt = support::Runtime::new();
    let out = int::Output::Js(rt.ty(objects::BuiltinType::Int));
    for x in [
        Integer::ZERO, Integer::from(-1), Integer::from(u64::MAX), Integer::from(i128::MIN),
        Integer::from(1_u128 << 127), -patterned(4, 3), patterned(8, 5),
        -patterned(9, 7), patterned(16, 9), -patterned(17, 11),
    ] {
        let result = out.from_digits(&mut rt, x.sign() == Sign::Minus, x.iter_u32_digits());
        let base = Gc::<int::BigInt>::downcast(rt.ok(result)).expect("boxed integer");
        let result = numeric::js_square(&mut rt, base);
        assert_eq!(int::to_big(rt.ok(result)), &x * &x);
    }
}

#[test]
fn fixed_products_box_exactly_seven_or_eight_signed_limbs() {
    let mut rt = support::Runtime::new();
    let boundary = Integer::ONE << 224_usize; // its square is the first eight-limb result
    let below = &boundary - 1_u32;
    let above = &boundary + 1_u32;
    let max = (Integer::ONE << 256_usize) - 1_u32;
    for (x, y) in [(&below, &above), (&boundary, &boundary), (&max, &max)] {
        for (sx, sy) in SIGNS {
            let a = Gc::<int::BigInt>::downcast(value(&mut rt, &(x * sx))).unwrap();
            let b = Gc::<int::BigInt>::downcast(value(&mut rt, &(y * sy))).unwrap();
            let result = numeric::js_magnitude_arithmetic(&mut rt, BinOp::Mul, a, b).unwrap();
            let product = rt.ok(result);
            let result = numeric::js_square(&mut rt, a);
            let square = rt.ok(result);
            for (got, want) in [(product, x * y * (sx * sy)), (square, x * x)] {
                let limbs = want.iter_u64_digits().len() as u32;
                let sign = u32::from(want.sign() == Sign::Minus) << 31;
                assert_eq!(Gc::<int::BigInt>::downcast(got).unwrap().header().aux(), limbs | sign);
                assert_eq!(int::to_big(got), want);
            }
        }
    }
}

#[test]
fn guarded_js_products_and_standalone_remainders_keep_the_dividend_sign() {
    let mut rt = support::Runtime::new();
    let m = (Integer::ONE << 256_usize) - u64::MAX;
    let get = |rt: &mut support::Runtime, x: &Integer| Gc::<int::BigInt>::downcast(value(rt, x)).unwrap();
    let divisor = get(&mut rt, &(-&m));
    let a = get(&mut rt, &(-&m));
    let b = get(&mut rt, &m);
    let product = numeric::js_magnitude_arithmetic(&mut rt, BinOp::Mul, a, b).unwrap();
    let product = rt.ok(product);
    assert_eq!(int::to_big(product), -(&m * &m));
    let product = Gc::<int::BigInt>::downcast(product).unwrap();
    let r = numeric::js_magnitude_arithmetic(&mut rt, BinOp::Mod, product, divisor).unwrap();
    assert_eq!(int::to_big(rt.ok(r)), Integer::ZERO);

    for x in [
        -(&m - 1_u32), -&m, -(&m + 1_u32), -(Integer::ONE << 256_usize),
        -patterned(6, 47), -patterned(7, 53), -patterned(8, 59),
    ] {
        let a = get(&mut rt, &x);
        let result = numeric::js_magnitude_arithmetic(&mut rt, BinOp::Mod, a, divisor).unwrap();
        let result = rt.ok(result);
        assert_eq!(int::to_big(result), &x % &m);
        if x.magnitude() < m.magnitude() {
            assert_eq!(result, a.value(&rt));
        }
    }
}

/// Long operands take x2's kernels (Karatsuba, Toom-3, the transform, Burnikel–Ziegler and
/// the decimal splitting) in both languages' semantics: Python floors quotients and gives
/// remainders the divisor's sign; JavaScript BigInt truncates and gives them the dividend's.
#[test]
fn kernel_sized_operands_agree_with_arbitrary_precision_in_both_languages() {
    let mut rt = support::Runtime::new();
    // The truncating kernel with an int-typed result stands in for the JS primitive.
    let js = rt.ty(objects::BuiltinType::Int);
    // Products around the Karatsuba, Toom-3 and transform thresholds, balanced and not.
    let products = [
        (17, 17),
        (32, 31),
        (33, 33),
        (40, 100),
        (160, 160),
        (161, 300),
        (200, 200),
        (1200, 1200),
        (1300, 2700),
        (3000, 3000),
    ];
    let mut seed = 1000;
    for (left, right) in products {
        seed += 2;
        let (x, y) = (patterned(left, seed), patterned(right, seed + 1));
        for (sx, sy) in SIGNS {
            let (x, y) = (&x * sx, &y * sy);
            let (a, b) = (value(&mut rt, &x), value(&mut rt, &y));
            let want = &x * &y;
            assert_eq!(int::to_big(apply(&mut rt, BinOp::Mul, a, b)), want, "{left}x{right} limbs");
            let result = numeric::truncating_integer_op(&mut rt, js, BinOp::Mul, a, b);
            assert_eq!(int::to_big(rt.ok(result)), want, "js {left}x{right} limbs");
            let square = apply(&mut rt, BinOp::Mul, a, a);
            assert_eq!(int::to_big(square), &x * &x, "{left} limbs squared");
        }
    }
    // Divisor limbs around the Burnikel–Ziegler threshold and its block sizing; quotients
    // short (schoolbook), much shorter than the divisor (truncated estimate), balanced, and
    // many divisor lengths long.
    let divisions = [
        (64, 1),
        (64, 64),
        (65, 200),
        (100, 3),
        (100, 100),
        (130, 40),
        (300, 1000),
        (1300, 50),
        (1300, 1300),
        (2600, 2600),
        (500, 4000),
    ];
    for (n, len) in divisions {
        seed += 3;
        let d = patterned(n, seed);
        let q = patterned(len, seed + 1);
        for offset in [Integer::ZERO, Integer::ONE, &d - 1_u32, patterned(n - 1, seed + 2)] {
            let dividend = &d * &q + offset;
            for (sx, sy) in SIGNS {
                let (x, y) = (&dividend * sx, &d * sy);
                let (a, b) = (value(&mut rt, &x), value(&mut rt, &y));
                let (want_q, want_r) = num_integer::Integer::div_mod_floor(&x, &y);
                let context = format!("{n}-limb divisor, {len}-limb quotient, signs {sx} {sy}");
                assert_eq!(int::to_big(apply(&mut rt, BinOp::FloorDiv, a, b)), want_q, "// {context}");
                assert_eq!(int::to_big(apply(&mut rt, BinOp::Mod, a, b)), want_r, "% {context}");
                assert_eq!(numeric::floor_divmod(&x, &y), (want_q, want_r), "divmod {context}");
                let result = numeric::truncating_integer_op(&mut rt, js, BinOp::FloorDiv, a, b);
                assert_eq!(int::to_big(rt.ok(result)), &x / &y, "js / {context}");
                let result = numeric::truncating_integer_op(&mut rt, js, BinOp::Mod, a, b);
                assert_eq!(int::to_big(rt.ok(result)), &x % &y, "js % {context}");
            }
        }
    }
    // A wide base squares and multiplies through the kernels; a word base squares its limbs.
    for (base, exponent) in [
        (patterned(40, 7) * -1, 37_u32),
        (patterned(3, 9), 1000),
        (Integer::from(3), 50_000),
        (Integer::from(-7), 23_457),
    ] {
        let b = value(&mut rt, &base);
        let e = Value::int(i64::from(exponent)).expect("small int");
        let want = base.pow(exponent);
        assert_eq!(int::to_big(apply(&mut rt, BinOp::Pow, b, e)), want, "{exponent}th power");
        let result = numeric::truncating_integer_op(&mut rt, js, BinOp::Pow, b, e);
        assert_eq!(int::to_big(rt.ok(result)), want, "js {exponent}th power");
    }
    // Decimal text through the splitting conversion.
    for limbs in [3, 17, 33, 200, 1000, 3000] {
        for sign in [1_i32, -1] {
            let x = patterned(limbs, limbs as u64) * sign;
            let v = value(&mut rt, &x);
            assert_eq!(int::decimal_text(v), x.to_string(), "{limbs}-limb decimal text");
        }
    }
}

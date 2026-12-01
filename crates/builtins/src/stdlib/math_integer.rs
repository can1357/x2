//! The native `_math_integer` module, published by `math` as `math.integer`.
//!
//! Holds the integer-only functions (`comb`, `factorial`, `gcd`, `isqrt`, `lcm`, `perm`);
//! `math` re-exports these same function objects.

use abi::Value;
use num_bigint::{BigInt, Sign};
use objects::{Exc, Gc, LeafArg, MethodDef, NativeFn, PyResult, Rt, int, number, string, tuple};
use vm::VmThread;

use super::math::{LEAF_EFFECTS, one_arg, positional};

/// The functions `math` copies from this module, in CPython's namespace order.
pub(crate) const NAMES: [&str; 6] = ["comb", "factorial", "gcd", "isqrt", "lcm", "perm"];

macro_rules! positional_functions {
    ($( $name:ident, $body:ident, $min:expr, $max:expr; )*) => {$ (
        fn $name(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            positional(rt, "math.integer", stringify!($name), args, names, $min, $max)?;
            $body(rt, args)
        }
    )*};
}
positional_functions! {
    comb, comb_impl, 2, 2;
    perm, perm_impl, 1, 2;
    gcd, gcd_impl, 0, usize::MAX;
    lcm, lcm_impl, 0, usize::MAX;
}

fn abs_big(value: BigInt) -> BigInt {
    if value.sign() == Sign::Minus {
        -value
    } else {
        value
    }
}

fn gcd_big(mut a: BigInt, mut b: BigInt) -> BigInt {
    while b.sign() != Sign::NoSign {
        let remainder = a % &b;
        a = b;
        b = remainder;
    }
    abs_big(a)
}

const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

fn gcd_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let mut small = 0_u64;
    let mut large = None;
    for &arg in args {
        let value = number::index(rt, arg)?;
        if let Some(result) = large.take() {
            let result = gcd_big(result, int::to_big(value));
            if let Some(n) = int::integer_i64(&result) {
                small = n as u64;
            } else {
                large = Some(result);
            }
        } else if small == 1 {
            // Still invoke every __index__, even after the result is determined.
        } else if let Some(n) = int::to_i64(value) {
            small = gcd_u64(small, n.unsigned_abs());
        } else {
            let result = gcd_big(BigInt::from(small), int::to_big(value));
            if let Some(n) = int::integer_i64(&result) {
                small = n as u64;
            } else {
                large = Some(result);
            }
        }
    }
    match large {
        Some(result) => int::from_big(rt, result),
        None => int::from_i128(rt, i128::from(small)),
    }
}
fn lcm_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    let mut small = 1_u64;
    let mut large: Option<BigInt> = None;
    for &arg in args {
        let value = number::index(rt, arg)?;
        if int::to_i64(value) == Some(0) {
            small = 0;
            large = None;
        } else if small == 0 && large.is_none() {
            // Conversion above remains observable after a zero factor.
        } else if let Some(result) = large.take() {
            let n = abs_big(int::to_big(value));
            let gcd = gcd_big(result.clone(), n.clone());
            large = Some((result / gcd) * n);
        } else if let Some(n) = int::to_i64(value) {
            let n = n.unsigned_abs();
            let reduced = small / gcd_u64(small, n);
            if let Some(result) = reduced.checked_mul(n) {
                small = result;
            } else {
                large = Some(BigInt::from(reduced) * n);
            }
        } else {
            let n = abs_big(int::to_big(value));
            let result = BigInt::from(small);
            let gcd = gcd_big(result.clone(), n.clone());
            large = Some((result / gcd) * n);
        }
    }
    match large {
        Some(result) => int::from_big(rt, result),
        None => int::from_i128(rt, i128::from(small)),
    }
}

fn isqrt(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        return Err(rt.raise(Exc::ValueError, "isqrt() argument must be nonnegative"));
    }
    int::with_big(value, |n| {
        if n.sign() == Sign::NoSign {
            return Ok(Value::int(0).expect("zero"));
        }
        let c = (n.bits() - 1) / 2;
        let mut a = BigInt::from(1);
        let mut d = 0;
        for s in (0..(64 - c.leading_zeros())).rev() {
            let e = d;
            d = c >> s;
            a = (&a << (d - e - 1)) + (n >> (2 * c - e - d + 1)) / a;
        }
        if &a * &a > *n {
            a -= 1;
        }
        int::from_big(rt, a)
    })
}

// Balanced products avoid quadratic multiplication of ever larger accumulators.
fn product_range(first: u64, last: u64) -> BigInt {
    if first > last {
        return BigInt::from(1);
    }
    if last - first < 16 {
        let mut result = BigInt::from(first);
        for n in first + 1..=last {
            result *= n;
        }
        return result;
    }
    let middle = first + (last - first) / 2;
    int::multiply(&product_range(first, middle), &product_range(middle + 1, last))
}

fn factorial_value(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let n = number::index(rt, value)?;
    if int::is_negative(n) {
        return Err(rt.raise(
            Exc::ValueError,
            "factorial() not defined for negative values",
        ));
    }
    let n = int::to_i64(n).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "factorial() argument should not exceed 9223372036854775807",
        )
    })?;
    if n <= 20 {
        let mut result = 1_i64;
        for factor in 2..=n {
            result *= factor;
        }
        return int::from_i64(rt, result);
    }
    int::from_big(rt, product_range(2, n as u64))
}
fn factorial(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    factorial_value(rt, value)
}

fn nonnegative(rt: &mut Rt, value: Value, name: &str) -> PyResult<BigInt> {
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        return Err(rt.raise(
            Exc::ValueError,
            format!("{name} must be a non-negative integer"),
        ));
    }
    Ok(int::to_big(value))
}

/// The values of two non-negative small-`int` arguments; anything else takes the general
/// path, which converts and checks them in CPython's order.
fn small_pair(n: Value, k: Value) -> Option<(u64, u64)> {
    (n.is_int() && k.is_int() && n.as_int() >= 0 && k.as_int() >= 0)
        .then(|| (n.as_int() as u64, k.as_int() as u64))
}

/// `comb(n, k)` in machine arithmetic, or `None` once a step overflows `u128`. Every
/// intermediate is the exact binomial `C(n, i + 1) * …`, so the division is exact.
fn comb_small(n: u64, k: u64) -> Option<u128> {
    if k > n {
        return Some(0);
    }
    let k = u128::from(k.min(n - k));
    let n = u128::from(n);
    let mut result: u128 = 1;
    for i in 0..k {
        result = result.checked_mul(n - i)? / (i + 1);
    }
    Some(result)
}

/// `perm(n, k)` in machine arithmetic, or `None` once a step overflows `u128`.
fn perm_small(n: u64, k: u64) -> Option<u128> {
    if k > n {
        return Some(0);
    }
    let n = u128::from(n);
    let mut result: u128 = 1;
    for i in 0..u128::from(k) {
        result = result.checked_mul(n - i)?;
    }
    Some(result)
}

/// An `int` holding `value`.
fn from_u128(rt: &mut Rt, value: u128) -> PyResult<Value> {
    match i64::try_from(value) {
        Ok(small) => int::from_i64(rt, small),
        Err(_) => int::from_big(rt, BigInt::from(value)),
    }
}

fn comb_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    if let Some((n, k)) = small_pair(args[0], args[1])
        && let Some(result) = comb_small(n, k)
    {
        return from_u128(rt, result);
    }
    // Both index conversions precede the sign checks in CPython.
    let n = number::index(rt, args[0])?;
    let k = number::index(rt, args[1])?;
    let n = nonnegative(rt, n, "n")?;
    let k = nonnegative(rt, k, "k")?;
    if k > n {
        return Ok(Value::int(0).expect("zero"));
    }
    let complement = &n - &k;
    let k = k.min(complement);
    let k = int::integer_i64(&k).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "min(n - k, k) must not exceed 9223372036854775807",
        )
    })? as u64;
    let mut result = BigInt::from(1);
    for i in 0..k {
        result *= &n - i;
        result /= i + 1;
    }
    int::from_big(rt, result)
}

fn perm_impl(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    if args.len() == 1 || args[1].is_none() {
        return factorial_value(rt, args[0]);
    }
    if let Some((n, k)) = small_pair(args[0], args[1])
        && let Some(result) = perm_small(n, k)
    {
        return from_u128(rt, result);
    }
    let n = number::index(rt, args[0])?;
    let k = number::index(rt, args[1])?;
    let n = nonnegative(rt, n, "n")?;
    let k = nonnegative(rt, k, "k")?;
    if k > n {
        return Ok(Value::int(0).expect("zero"));
    }
    let k = int::integer_i64(&k)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "k must not exceed 9223372036854775807"))?
        as u64;
    let mut result = BigInt::from(1);
    for i in 0..k {
        result *= &n - i;
    }
    int::from_big(rt, result)
}

/// Immediate `int`s, whose `__index__` is themselves: the functions run no Python on them
/// (leaf declarations, ADR 0223); a result may be a new big `int`.
const INTS: &[LeafArg] = &[LeafArg::INT, LeafArg::INT];

static METHODS: &[MethodDef] = &[
    MethodDef::method("comb", NativeFn::Keywords(comb)).as_leaf_when(LEAF_EFFECTS, INTS),
    one_arg!("math.integer", "factorial", factorial).as_leaf_when(LEAF_EFFECTS, INTS),
    MethodDef::method("gcd", NativeFn::Keywords(gcd)).as_leaf_when(LEAF_EFFECTS, INTS),
    one_arg!("math.integer", "isqrt", isqrt).as_leaf_when(LEAF_EFFECTS, INTS),
    MethodDef::method("lcm", NativeFn::Keywords(lcm)).as_leaf_when(LEAF_EFFECTS, INTS),
    MethodDef::method("perm", NativeFn::Keywords(perm)).as_leaf_when(LEAF_EFFECTS, INTS),
];

/// Builds `_math_integer`: its spec is named `_math_integer` while `__name__` is
/// `math.integer`, as in CPython.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let name = objects::intern::intern_static(&mut vm.rt, "_math_integer")?;
    let object = vm::module::new(&mut vm.rt, name)?;
    let module = object.value(&vm.rt);
    vm::import::set_builtin_metadata(vm, module)?;
    let public = objects::intern::intern_static(&mut vm.rt, "math.integer")?;
    crate::module::add(vm, module, "__name__", public)?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides access to integer related mathematical functions.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    Ok(module)
}

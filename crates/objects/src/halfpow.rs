//! `x ** c` for a half-integer `c`, correctly rounded (ADR 0160).
//!
//! `x ** (n / 2)` for odd `n` is `sqrt(x) ** n`: a square root, a few multiplications and at
//! most one division, each carried with its rounding error, instead of the C library's `pow`.
//! [`half_power`] returns the binary64 nearest the exact value, the same on every platform
//! and in every execution tier:
//!
//! - [`candidates`] is the fast path, written once over [`Ops`] so that the interpreter
//!   ([`F64`]) and a trace recorder (IR instructions) run the same IEEE-754 operations in the
//!   same order. It ends in a rounding test: two candidates that agree exactly when the result
//!   is at a safe distance from a rounding boundary.
//! - [`exact`] is the slow path for the rest (a base within a few units in the last place of
//!   a power of two, about one random base in 2^39 otherwise): integer arithmetic.
//!
//! Only bases in [`base_range`] are computed here; the caller keeps `float.__pow__`'s special
//! cases and the C library for every other operand.

use num_bigint::BigUint;

/// Largest `|2c|` computed here: half-integers up to 8.5 in magnitude.
pub const MAX_TWICE: i32 = 17;

/// Relative width of the rounding test: far above the fast path's error (below 2^-100 of the
/// result) and far below a unit in the last place.
const TEST: f64 = 1.0 / (1u64 << 40) as f64;

/// The odd `n` with `exponent == n / 2`, when [`half_power`] computes that power.
#[inline]
pub fn twice(exponent: f64) -> Option<i32> {
    let doubled = exponent * 2.0;
    // The cast saturates and maps a NaN to zero: both fail the tests.
    let n = doubled as i32;
    (n % 2 != 0 && n.unsigned_abs() <= MAX_TWICE.unsigned_abs() && f64::from(n) == doubled)
        .then_some(n)
}

/// The binary exponent bound of the bases computed for `n`: with `2^-e <= x <= 2^e` every
/// intermediate value and rounding error of the fast path is a normal number.
const fn base_bound(n: i32) -> i32 {
    let bound = 1800 / n.abs();
    if bound > 900 { 900 } else { bound }
}

/// `2^e` for an exponent in the normal range.
const fn exp2(e: i32) -> f64 {
    f64::from_bits(((1023 + e) as u64) << 52)
}

/// The closed range of bases [`half_power`] accepts for `n`.
#[inline]
pub const fn base_range(n: i32) -> (f64, f64) {
    let bound = base_bound(n);
    (exp2(-bound), exp2(bound))
}

/// The correctly rounded IEEE-754 binary64 operations the fast path is made of.
pub trait Ops {
    /// A binary64 value.
    type Value: Copy;
    /// Why an operation could not be produced.
    type Error;

    /// The constant `value`.
    ///
    /// # Errors
    /// The implementation's.
    fn constant(&mut self, value: f64) -> Result<Self::Value, Self::Error>;
    /// `sqrt(a)`.
    ///
    /// # Errors
    /// The implementation's.
    fn sqrt(&mut self, a: Self::Value) -> Result<Self::Value, Self::Error>;
    /// `a + b`.
    ///
    /// # Errors
    /// The implementation's.
    fn add(&mut self, a: Self::Value, b: Self::Value) -> Result<Self::Value, Self::Error>;
    /// `a - b`.
    ///
    /// # Errors
    /// The implementation's.
    fn sub(&mut self, a: Self::Value, b: Self::Value) -> Result<Self::Value, Self::Error>;
    /// `a * b`.
    ///
    /// # Errors
    /// The implementation's.
    fn mul(&mut self, a: Self::Value, b: Self::Value) -> Result<Self::Value, Self::Error>;
    /// `a / b`.
    ///
    /// # Errors
    /// The implementation's.
    fn div(&mut self, a: Self::Value, b: Self::Value) -> Result<Self::Value, Self::Error>;
    /// The rounding error of `a * b`, exactly: `fma(a, b, -(a * b))`.
    ///
    /// # Errors
    /// The implementation's.
    fn mul_error(&mut self, a: Self::Value, b: Self::Value) -> Result<Self::Value, Self::Error>;
}

/// [`Ops`] on machine doubles.
pub struct F64;

impl Ops for F64 {
    type Value = f64;
    type Error = core::convert::Infallible;

    #[inline(always)]
    fn constant(&mut self, value: f64) -> Result<f64, Self::Error> {
        Ok(value)
    }
    #[inline(always)]
    fn sqrt(&mut self, a: f64) -> Result<f64, Self::Error> {
        Ok(a.sqrt())
    }
    #[inline(always)]
    fn add(&mut self, a: f64, b: f64) -> Result<f64, Self::Error> {
        Ok(a + b)
    }
    #[inline(always)]
    fn sub(&mut self, a: f64, b: f64) -> Result<f64, Self::Error> {
        Ok(a - b)
    }
    #[inline(always)]
    fn mul(&mut self, a: f64, b: f64) -> Result<f64, Self::Error> {
        Ok(a * b)
    }
    #[inline(always)]
    fn div(&mut self, a: f64, b: f64) -> Result<f64, Self::Error> {
        Ok(a / b)
    }
    #[inline(always)]
    fn mul_error(&mut self, a: f64, b: f64) -> Result<f64, Self::Error> {
        Ok(mul_error(a, b))
    }
}

/// The rounding error of `a * b`: `fma(a, b, -(a * b))`, exact while the product is normal.
#[inline(always)]
pub fn mul_error(a: f64, b: f64) -> f64 {
    a.mul_add(b, -(a * b))
}

/// The fast path of `x ** (n / 2)`: two candidates, equal when both are the rounded result.
///
/// For odd `n` (`|n| <= MAX_TWICE`) and `x` in [`base_range`]. Unequal candidates mean the
/// exact value is too close to a rounding boundary to decide here ([`exact`] decides).
///
/// With `s = sqrt(x)` rounded, `sqrt(x) = s - (s*s - x) / (2*s)` to second order, and
/// `s*s - x` is a double (the product's rounding error is exact). The power is carried as a
/// rounded high part and the negated remainder `low`: `x * sqrt(x) = x*s - (h*s - e)` with
/// `h = (s*s - x) / 2` and `e` the rounding error of `x*s`, then one multiplication by `x`
/// per further unit of the exponent. A negative exponent divides once and corrects the
/// quotient by its own residual and by `low`. The remainder is below a unit in the last place
/// of the high part and known to a relative 2^-47 or better, so the sum's error is below
/// 2^-100 of the result; the candidates round it with the remainder scaled up and down by
/// [`TEST`].
///
/// # Errors
/// The first error of `ops`.
#[inline(always)]
pub fn candidates<O: Ops>(
    ops: &mut O,
    x: O::Value,
    n: i32,
) -> Result<(O::Value, O::Value), O::Error> {
    let s = ops.sqrt(x)?;
    if n == 1 {
        return Ok((s, s));
    }
    let steps = (n.abs() - 1) / 2;
    let half = ops.constant(0.5)?;
    let up = ops.constant(1.0 + TEST)?;
    let down = ops.constant(1.0 - TEST)?;
    // `s*s - x`, exactly: the rounded square is within a factor of two of `x`.
    let square = ops.mul(s, s)?;
    let coarse = ops.sub(square, x)?;
    let fine = ops.mul_error(s, s)?;
    let residual = ops.add(coarse, fine)?;
    let h = ops.mul(half, residual)?;
    let mut high = s;
    let mut low = None;
    if steps > 0 {
        high = ops.mul(x, s)?;
        let error = ops.mul_error(x, s)?;
        let scaled = ops.mul(h, s)?;
        let mut negated = ops.sub(scaled, error)?;
        for _ in 1..steps {
            let next = ops.mul(high, x)?;
            let error = ops.mul_error(high, x)?;
            let scaled = ops.mul(negated, x)?;
            negated = ops.sub(scaled, error)?;
            high = next;
        }
        if n > 0 {
            let more = ops.mul(negated, up)?;
            let less = ops.mul(negated, down)?;
            return Ok((ops.sub(high, more)?, ops.sub(high, less)?));
        }
        low = Some(negated);
    }
    let one = ops.constant(1.0)?;
    let quotient = ops.div(one, high)?;
    let negated = match low {
        Some(negated) => negated,
        // `sqrt(x)` itself: its remainder is `-h / s`.
        None => ops.mul(h, quotient)?,
    };
    // `quotient * high - 1`: the rounded product is within a factor of two of one.
    let product = ops.mul(quotient, high)?;
    let coarse = ops.sub(product, one)?;
    let fine = ops.mul_error(quotient, high)?;
    let residual = ops.add(coarse, fine)?;
    let scaled = ops.mul(quotient, negated)?;
    let relative = ops.sub(scaled, residual)?;
    let correction = ops.mul(quotient, relative)?;
    let more = ops.mul(correction, up)?;
    let less = ops.mul(correction, down)?;
    Ok((ops.add(quotient, more)?, ops.add(quotient, less)?))
}

/// `x ** (n / 2)` correctly rounded, for odd `n` (`|n| <= MAX_TWICE`) and `x` in
/// [`base_range`].
#[inline]
pub fn half_power(x: f64, n: i32) -> f64 {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("fma") {
        // SAFETY: the running CPU has FMA.
        return unsafe { rounded_fma(x, n) };
    }
    rounded(x, n)
}

/// [`half_power`] with the product errors as machine instructions (the default build's
/// `mul_add` is a C library call on x86-64).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
fn rounded_fma(x: f64, n: i32) -> f64 {
    rounded(x, n)
}

/// The fast path's result when its rounding test passes, else [`exact`]'s.
#[inline(always)]
fn rounded(x: f64, n: i32) -> f64 {
    let Ok((a, b)) = candidates(&mut F64, x, n);
    if a == b { a } else { exact(x, n) }
}

/// `x ** (n / 2)` correctly rounded by integer arithmetic, for odd `n` and a normal positive
/// `x` whose power is a normal number.
///
/// With `x = m * 2^e` the power is the square root of `m^|n| * 2^(e*|n|)` or of its
/// reciprocal: the integer square root of that value scaled to at least 121 bits, rounded to
/// 53 (a square root is a tie only when the scaled value is a perfect square).
#[cold]
pub fn exact(x: f64, n: i32) -> f64 {
    const PRECISION: u64 = 242;
    let bits = x.to_bits();
    let mantissa = (bits & ((1 << 52) - 1)) | (1 << 52);
    let exponent = ((bits >> 52) & 0x7ff) as i64 - 1075;
    let power = BigUint::from(mantissa).pow(n.unsigned_abs());
    let power_exponent = exponent * i64::from(n.abs());
    // `root = floor(sqrt(value * 4^scale))`, `inexact` when that dropped anything.
    let (root, inexact, scale) = if n > 0 {
        // `value * 4^scale = power << shift`, `shift = power_exponent + 2 * scale`.
        let mut shift = PRECISION.saturating_sub(power.bits()) as i64;
        if (shift - power_exponent) % 2 != 0 {
            shift += 1;
        }
        let radicand = &power << shift;
        let root = radicand.sqrt();
        let inexact = &root * &root != radicand;
        (root, inexact, (shift - power_exponent) / 2)
    } else {
        // `value * 4^scale = 2^shift / power`, `shift = 2 * scale - power_exponent`.
        let mut shift = (power.bits() + PRECISION) as i64;
        if (shift + power_exponent) % 2 != 0 {
            shift += 1;
        }
        let numerator = BigUint::from(1u8) << shift;
        let quotient = &numerator / &power;
        let divides = &quotient * &power == numerator;
        let root = quotient.sqrt();
        let inexact = !divides || &root * &root != quotient;
        (root, inexact, i64::midpoint(shift, power_exponent))
    };
    let drop = root.bits() - 53;
    let mut top = u64::try_from(&root >> drop).unwrap_or(u64::MAX);
    let rest = root - (BigUint::from(top) << drop);
    let tie = BigUint::from(1u8) << (drop - 1);
    if rest > tie || (rest == tie && (inexact || top & 1 == 1)) {
        top += 1;
    }
    top as f64 * exp2((drop as i64 - scale) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(bits of x, n, bits of x ** (n / 2) correctly rounded)`: the references come from
    /// integer arithmetic in CPython (`fractions.Fraction` powers and `math.isqrt` at 121
    /// bits). Per exponent: the ends of the base range, exact powers, random bases, and
    /// neighbours of powers of two that fail the fast path's rounding test.
    const VECTORS: &[(u64, i32, u64)] = &[
        (0x07b0000000000000, 1, 0x23d0000000000000),
        (0x7830000000000000, 1, 0x5c10000000000000),
        (0x3ff0000000000000, 1, 0x3ff0000000000000),
        (0x4010000000000000, 1, 0x4000000000000000),
        (0x4000000000000000, 1, 0x3ff6a09e667f3bcd),
        (0x3fd0000000000000, 1, 0x3fe0000000000000),
        (0x4022000000000000, 1, 0x4008000000000000),
        (0x4024000000000000, 1, 0x40094c583ada5b53),
        (0x3fb999999999999a, 1, 0x3fd43d136248490f),
        (0x403f9f6e4990f227, 1, 0x40167e600b234626),
        (0x3391f5e95f023102, 1, 0x39c0f3b4ab9704eb),
        (0x52e6643ffe594b07, 1, 0x496ac4a2494eeab4),
        (0x4aa59f9da96c10d1, 1, 0x454a4e132eaf5ee1),
        (0x40b33f7dcf3451e2, 1, 0x40518c8cc8c5aafc),
        (0x40c1b958bcec253d, 1, 0x4057d0b73f0a9d0a),
        (0x40a09ecc746e0e65, 1, 0x40470fd6b05edaef),
        (0x07b0000000000000, -1, 0x5c10000000000000),
        (0x7830000000000000, -1, 0x23d0000000000000),
        (0x3ff0000000000000, -1, 0x3ff0000000000000),
        (0x4010000000000000, -1, 0x3fe0000000000000),
        (0x4000000000000000, -1, 0x3fe6a09e667f3bcd),
        (0x3fd0000000000000, -1, 0x4000000000000000),
        (0x4022000000000000, -1, 0x3fd5555555555555),
        (0x4024000000000000, -1, 0x3fd43d136248490f),
        (0x3fb999999999999a, -1, 0x40094c583ada5b52),
        (0x403f9f6e4990f227, -1, 0x3fc6c310e3769f3f),
        (0x0986de91b0f03a90, -1, 0x5b22ed270a9f7b06),
        (0x16b47d4bf7a4cf52, -1, 0x548c471aec694028),
        (0x24f54a48441844c1, -1, 0x4d6bbdab3bf0afb6),
        (0x407e3a3b4ad2021f, -1, 0x3fa74809d26b3218),
        (0x40b06383da950e2a, -1, 0x3f8f9e43285d8f47),
        (0x40b3d63291118113, -1, 0x3f8cbd3e4e18340e),
        (0x3feffffffffffffe, -1, 0x3ff0000000000001),
        (0x3feffffffffffffa, -1, 0x3ff0000000000002),
        (0x3feffffffffffff6, -1, 0x3ff0000000000003),
        (0x3feffffffffffff2, -1, 0x3ff0000000000004),
        (0x1a70000000000000, 3, 0x07b0000000000000),
        (0x6570000000000000, 3, 0x7830000000000000),
        (0x3ff0000000000000, 3, 0x3ff0000000000000),
        (0x4010000000000000, 3, 0x4020000000000000),
        (0x4000000000000000, 3, 0x4006a09e667f3bcd),
        (0x3fd0000000000000, 3, 0x3fc0000000000000),
        (0x4022000000000000, 3, 0x403b000000000000),
        (0x4024000000000000, 3, 0x403f9f6e4990f227),
        (0x3fb999999999999a, 3, 0x3fa030dc4ea03a73),
        (0x403f9f6e4990f227, 3, 0x40663a7e7e21d783),
        (0x3e8744f4469405e8, 3, 0x3dd3d7bd3f83ddb5),
        (0x417ce607f3f47fed, 3, 0x42436b3c0d1203c9),
        (0x342f06a0017e9a58, 3, 0x2e4e8ccc83643e4a),
        (0x406a1cdf9d139813, 3, 0x40a796b80d041249),
        (0x40b8353588a23e21, 3, 0x411dc6cb931c080d),
        (0x40c21f1f98366bf6, 3, 0x412b4625531cfd84),
        (0x3ff0000000000001, 3, 0x3ff0000000000002),
        (0x3fefffffffffffff, 3, 0x3fefffffffffffff),
        (0x3ff0000000000003, 3, 0x3ff0000000000005),
        (0x3feffffffffffffd, 3, 0x3feffffffffffffc),
        (0x1a70000000000000, -3, 0x7830000000000000),
        (0x6570000000000000, -3, 0x07b0000000000000),
        (0x3ff0000000000000, -3, 0x3ff0000000000000),
        (0x4010000000000000, -3, 0x3fc0000000000000),
        (0x4000000000000000, -3, 0x3fd6a09e667f3bcd),
        (0x3fd0000000000000, -3, 0x4020000000000000),
        (0x4022000000000000, -3, 0x3fa2f684bda12f68),
        (0x4024000000000000, -3, 0x3fa030dc4ea03a72),
        (0x3fb999999999999a, -3, 0x403f9f6e4990f226),
        (0x403f9f6e4990f227, -3, 0x3f77089380241edf),
        (0x2452e65146e97bb6, -3, 0x6958ecfe67eb1a64),
        (0x2e330742244cac46, -3, 0x5a88ac60caa0233d),
        (0x423694bfa0eacfcb, -3, 0x3c831600d1e23715),
        (0x40bba516945733fb, -3, 0x3ebc2e07b36d9769),
        (0x40c28e23c86d0ce5, -3, 0x3eb21e43174af1d7),
        (0x40aeda068fd0510f, -3, 0x3ed0e6cd65a89095),
        (0x3feffffffffffffe, -3, 0x3ff0000000000002),
        (0x3feffffffffffffa, -3, 0x3ff0000000000005),
        (0x3feffffffffffff6, -3, 0x3ff0000000000008),
        (0x3feffffffffffff2, -3, 0x3ff000000000000b),
        (0x2970000000000000, 5, 0x07b0000000000000),
        (0x5670000000000000, 5, 0x7830000000000000),
        (0x3ff0000000000000, 5, 0x3ff0000000000000),
        (0x4010000000000000, 5, 0x4040000000000000),
        (0x4000000000000000, 5, 0x4016a09e667f3bcd),
        (0x3fd0000000000000, 5, 0x3fa0000000000000),
        (0x4022000000000000, 5, 0x406e600000000000),
        (0x4024000000000000, 5, 0x4073c3a4edfa9759),
        (0x3fb999999999999a, 5, 0x3f69e7c6e43390b8),
        (0x403f9f6e4990f227, 5, 0x40b5f769cae07280),
        (0x2ae4965b8ebd6bf4, 5, 0x0b553f54215d7fe8),
        (0x4c1f42015169501c, 5, 0x5e6556925cf5e0cc),
        (0x2b0b560593882f87, 5, 0x0bb595447b700312),
        (0x40bf2236030b7b1c, 5, 0x41f52078fa930992),
        (0x40b6e7023cb87f20, 5, 0x41e39c5206a4c47d),
        (0x40a081960dadf242, 5, 0x41a875b4026e77de),
        (0x3ff0000000000001, 5, 0x3ff0000000000003),
        (0x3fefffffffffffff, 5, 0x3feffffffffffffe),
        (0x3ff0000000000003, 5, 0x3ff0000000000008),
        (0x3feffffffffffffd, 5, 0x3feffffffffffff9),
        (0x2970000000000000, -5, 0x7830000000000000),
        (0x5670000000000000, -5, 0x07b0000000000000),
        (0x3ff0000000000000, -5, 0x3ff0000000000000),
        (0x4010000000000000, -5, 0x3fa0000000000000),
        (0x4000000000000000, -5, 0x3fc6a09e667f3bcd),
        (0x3fd0000000000000, -5, 0x4040000000000000),
        (0x4022000000000000, -5, 0x3f70db20a88f4696),
        (0x4024000000000000, -5, 0x3f69e7c6e43390b7),
        (0x3fb999999999999a, -5, 0x4073c3a4edfa9758),
        (0x403f9f6e4990f227, -5, 0x3f274eea61c12624),
        (0x5120c93f859d7aee, -5, 0x14f4120e0b3acc10),
        (0x42472e3a5d19abc7, -5, 0x3a11e994655f174b),
        (0x4b82ffc4350e6832, -5, 0x22fd74077fd03592),
        (0x40a6b3f01847a83f, -5, 0x3e22de9d60b86d7e),
        (0x40c0b9c8bed892f5, -5, 0x3de440925cb0e0d8),
        (0x40bdc951ba610160, -5, 0x3deb118b8d514f99),
        (0x3feffffffffffffe, -5, 0x3ff0000000000003),
        (0x3feffffffffffffa, -5, 0x3ff0000000000008),
        (0x3feffffffffffff6, -5, 0x3ff000000000000d),
        (0x3feffffffffffff2, -5, 0x3ff0000000000012),
        (0x2fe0000000000000, 7, 0x07b6a09e667f3bcd),
        (0x5000000000000000, 7, 0x7826a09e667f3bcd),
        (0x3ff0000000000000, 7, 0x3ff0000000000000),
        (0x4010000000000000, 7, 0x4060000000000000),
        (0x4000000000000000, 7, 0x4026a09e667f3bcd),
        (0x3fd0000000000000, 7, 0x3f80000000000000),
        (0x4022000000000000, 7, 0x40a1160000000000),
        (0x4024000000000000, 7, 0x40a8b48e29793d2f),
        (0x3fb999999999999a, 7, 0x3f34b96be9c2da2d),
        (0x403f9f6e4990f227, 7, 0x4105b51f872d0c76),
        (0x4869c1dcba3c7b52, 7, 0x5d9df192eaee2e0a),
        (0x42a071564b7db112, 7, 0x4958e5480e53526c),
        (0x37548e620644e038, 7, 0x21d33ac2a64e649d),
        (0x40be4d52714344ab, 7, 0x42c2b25151733ec4),
        (0x4076a3e077003bbd, 7, 0x41caf6319ab7568b),
        (0x409b2e7ad676570b, 7, 0x42498ff505444ab3),
        (0x3ff0000000000001, 7, 0x3ff0000000000004),
        (0x3fefffffffffffff, 7, 0x3feffffffffffffd),
        (0x3ff0000000000003, 7, 0x3ff000000000000b),
        (0x3feffffffffffffd, 7, 0x3feffffffffffff6),
        (0x2fe0000000000000, -7, 0x7826a09e667f3bcd),
        (0x5000000000000000, -7, 0x07b6a09e667f3bcd),
        (0x3ff0000000000000, -7, 0x3ff0000000000000),
        (0x4010000000000000, -7, 0x3f80000000000000),
        (0x4000000000000000, -7, 0x3fb6a09e667f3bcd),
        (0x3fd0000000000000, -7, 0x4060000000000000),
        (0x4022000000000000, -7, 0x3f3df75680feb65f),
        (0x4024000000000000, -7, 0x3f34b96be9c2da2c),
        (0x3fb999999999999a, -7, 0x40a8b48e29793d2d),
        (0x403f9f6e4990f227, -7, 0x3ed7961810874a9f),
        (0x4e32ec26b2710319, -7, 0x0e01c9f22059d72d),
        (0x31a1cc50d756d940, -7, 0x71ff2c3f8e7d66bf),
        (0x366051a6a9a652ac, -7, 0x61651df3c82173aa),
        (0x40c22493bed7be7a, -7, 0x3d0d25f6b43ea1ac),
        (0x40bac378685cadab, -7, 0x3d25255ae6e081e6),
        (0x40c1db1cbc46bb86, -7, 0x3d0ed233e20482fc),
        (0x3feffffffffffffe, -7, 0x3ff0000000000004),
        (0x3feffffffffffffa, -7, 0x3ff000000000000b),
        (0x3feffffffffffff6, -7, 0x3ff0000000000012),
        (0x3feffffffffffff2, -7, 0x3ff0000000000019),
        (0x3370000000000000, 9, 0x07b0000000000000),
        (0x4c70000000000000, 9, 0x7830000000000000),
        (0x3ff0000000000000, 9, 0x3ff0000000000000),
        (0x4010000000000000, 9, 0x4080000000000000),
        (0x4000000000000000, 9, 0x4036a09e667f3bcd),
        (0x3fd0000000000000, 9, 0x3f60000000000000),
        (0x4022000000000000, 9, 0x40d338c000000000),
        (0x4024000000000000, 9, 0x40dee1b1b3d78c7a),
        (0x3fb999999999999a, 9, 0x3f009456549be1be),
        (0x403f9f6e4990f227, 9, 0x4155739d501f2fd1),
        (0x43ceac8b20618deb, 9, 0x515a737390431fbf),
        (0x395094267c231478, 9, 0x2222c62a02fd028e),
        (0x36a7508271f7e687, 9, 0x162ec93039580faf),
        (0x40c0de6dd4a7fcdd, 9, 0x439cb4e18d02ca60),
        (0x40bc1a12057cb53b, 9, 0x43893914deb1816f),
        (0x40bae52a8218cc87, 9, 0x4384b3de4965d8ce),
        (0x3ff0000000000001, 9, 0x3ff0000000000005),
        (0x3fefffffffffffff, 9, 0x3feffffffffffffc),
        (0x3ff0000000000003, 9, 0x3ff000000000000e),
        (0x3feffffffffffffd, 9, 0x3feffffffffffff3),
        (0x3370000000000000, -9, 0x7830000000000000),
        (0x4c70000000000000, -9, 0x07b0000000000000),
        (0x3ff0000000000000, -9, 0x3ff0000000000000),
        (0x4010000000000000, -9, 0x3f60000000000000),
        (0x4000000000000000, -9, 0x3fa6a09e667f3bcd),
        (0x3fd0000000000000, -9, 0x4080000000000000),
        (0x4022000000000000, -9, 0x3f0aa2f78f1b4cc6),
        (0x4024000000000000, -9, 0x3f009456549be1bd),
        (0x3fb999999999999a, -9, 0x40dee1b1b3d78c78),
        (0x403f9f6e4990f227, -9, 0x3e87de1f1c6bac2d),
        (0x38798fb44fedfd3a, -9, 0x617f17a2b722699a),
        (0x43d4e4a707e9c98b, -9, 0x2e63430e831ba160),
        (0x4b369a47dcc75e4a, -9, 0x0d2b0aa4b0611ec2),
        (0x40b109d805d99877, -9, 0x3c881cf871bb9245),
        (0x40c0cd85145f89f3, -9, 0x3c42273ff79c25b5),
        (0x40969b337d6c0322, -9, 0x3cfb05b0af103b40),
        (0x3feffffffffffffe, -9, 0x3ff0000000000005),
        (0x3feffffffffffffa, -9, 0x3ff000000000000e),
        (0x3feffffffffffff6, -9, 0x3ff0000000000017),
        (0x3feffffffffffff2, -9, 0x3ff0000000000020),
        (0x35c0000000000000, 11, 0x07e6a09e667f3bcd),
        (0x4a20000000000000, 11, 0x77f6a09e667f3bcd),
        (0x3ff0000000000000, 11, 0x3ff0000000000000),
        (0x4010000000000000, 11, 0x40a0000000000000),
        (0x4000000000000000, 11, 0x4046a09e667f3bcd),
        (0x3fd0000000000000, 11, 0x3f40000000000000),
        (0x4022000000000000, 11, 0x41059fd800000000),
        (0x4024000000000000, 11, 0x41134d0f1066b7cc),
        (0x3fb999999999999a, 11, 0x3eca86f0875fcf97),
        (0x403f9f6e4990f227, 11, 0x41a532e0ca01fe2a),
        (0x451fabd310967fe6, 11, 0x5c7560bb2d6d2492),
        (0x3efb58f3901b2b40, 11, 0x3ab3124bc487ae96),
        (0x4618af24653f2dee, 11, 0x61d5b5e3d2dba094),
        (0x409f962090c4d23c, 11, 0x43b510aa106779e4),
        (0x40b0f69b1c3e4dd9, 11, 0x44161177be1b84a4),
        (0x40c1936748c93275, 11, 0x4472f75095f0ad92),
        (0x3ff0000000000001, 11, 0x3ff0000000000006),
        (0x3fefffffffffffff, 11, 0x3feffffffffffffb),
        (0x3ff0000000000003, 11, 0x3ff0000000000011),
        (0x3feffffffffffffd, 11, 0x3feffffffffffff0),
        (0x35c0000000000000, -11, 0x77f6a09e667f3bcd),
        (0x4a20000000000000, -11, 0x07e6a09e667f3bcd),
        (0x3ff0000000000000, -11, 0x3ff0000000000000),
        (0x4010000000000000, -11, 0x3f40000000000000),
        (0x4000000000000000, -11, 0x3f96a09e667f3bcd),
        (0x3fd0000000000000, -11, 0x40a0000000000000),
        (0x4022000000000000, -11, 0x3ed7ad4dd48a0b5b),
        (0x4024000000000000, -11, 0x3eca86f0875fcf94),
        (0x3fb999999999999a, -11, 0x41134d0f1066b7cb),
        (0x403f9f6e4990f227, -11, 0x3e3827021d36920c),
        (0x446ab0c6c5bd8280, -11, 0x2745b3135b38b92e),
        (0x37eb9ded6c7f4118, -11, 0x6c01fc9ae24bcca9),
        (0x3ded14b1c1a2bea1, -11, 0x4afb13d020e23e59),
        (0x409bcb7e75682392, -11, 0x3c388dd18761ff36),
        (0x40a556df048d8f50, -11, 0x3c029270aadb5ce9),
        (0x40a65a06855d4781, -11, 0x3bfcc93544459002),
        (0x3feffffffffffffe, -11, 0x3ff0000000000006),
        (0x3feffffffffffffa, -11, 0x3ff0000000000011),
        (0x3feffffffffffff6, -11, 0x3ff000000000001c),
        (0x3feffffffffffff2, -11, 0x3ff0000000000027),
        (0x3750000000000000, 13, 0x07e0000000000000),
        (0x4890000000000000, 13, 0x7800000000000000),
        (0x3ff0000000000000, 13, 0x3ff0000000000000),
        (0x4010000000000000, 13, 0x40c0000000000000),
        (0x4000000000000000, 13, 0x4056a09e667f3bcd),
        (0x3fd0000000000000, 13, 0x3f20000000000000),
        (0x4022000000000000, 13, 0x413853d300000000),
        (0x4024000000000000, 13, 0x41482052d48065c0),
        (0x3fb999999999999a, 13, 0x3e9538c06c4ca612),
        (0x403f9f6e4990f227, 13, 0x41f4f2e7a03e74b2),
        (0x3d26b91ddd327de1, 13, 0x2ddba83470cee0e2),
        (0x38311ec98ebcd0c7, 13, 0x0d98d721ea1c2f9a),
        (0x411c11b33321fd62, 13, 0x47934e305997deb7),
        (0x40c03afb2c307a7f, 13, 0x4538d4bc5760e80c),
        (0x4094b76f48b98830, 13, 0x442572201a9004c0),
        (0x4094fb4b65d85d3c, 13, 0x44274b1ed20e964c),
        (0x3ff0000000000001, 13, 0x3ff0000000000007),
        (0x3fefffffffffffff, 13, 0x3feffffffffffffa),
        (0x3ff0000000000003, 13, 0x3ff0000000000014),
        (0x3feffffffffffffd, 13, 0x3fefffffffffffed),
        (0x3750000000000000, -13, 0x7800000000000000),
        (0x4890000000000000, -13, 0x07e0000000000000),
        (0x3ff0000000000000, -13, 0x3ff0000000000000),
        (0x4010000000000000, -13, 0x3f20000000000000),
        (0x4000000000000000, -13, 0x3f86a09e667f3bcd),
        (0x3fd0000000000000, -13, 0x40c0000000000000),
        (0x4022000000000000, -13, 0x3ea50bd36797268a),
        (0x4024000000000000, -13, 0x3e9538c06c4ca610),
        (0x3fb999999999999a, -13, 0x41482052d48065bd),
        (0x403f9f6e4990f227, -13, 0x3de870c3b29b500e),
        (0x4418ffa0476f174e, -13, 0x24dc287f148f2c6f),
        (0x3d9a25b0cc84ecb8, -13, 0x4f1506fb7c005471),
        (0x3dc89d010ee3efe4, -13, 0x4de606990c46e647),
        (0x4058ac4b0ee53ce1, -13, 0x3d3ea98ccbfeaa0d),
        (0x40b304d04a0d29aa, -13, 0x3af4cf52f9d822d4),
        (0x406886e4b2377db1, -13, 0x3cd688eb20a33e7f),
        (0x3feffffffffffffe, -13, 0x3ff0000000000007),
        (0x3feffffffffffffa, -13, 0x3ff0000000000014),
        (0x3feffffffffffff6, -13, 0x3ff0000000000021),
        (0x3feffffffffffff2, -13, 0x3ff000000000002e),
        (0x3870000000000000, 15, 0x07b0000000000000),
        (0x4770000000000000, 15, 0x7830000000000000),
        (0x3ff0000000000000, 15, 0x3ff0000000000000),
        (0x4010000000000000, 15, 0x40e0000000000000),
        (0x4000000000000000, 15, 0x4066a09e667f3bcd),
        (0x3fd0000000000000, 15, 0x3f00000000000000),
        (0x4022000000000000, 15, 0x416b5e4d60000000),
        (0x4024000000000000, 15, 0x417e286789a07f2f),
        (0x3fb999999999999a, 15, 0x3e60fa3389d6eb42),
        (0x403f9f6e4990f227, 15, 0x4244b3af8545f235),
        (0x464354f84adf3147, 15, 0x6f675fca8df4b4ea),
        (0x445a5316a8ce9ff6, 15, 0x6114ee33a7ba3da1),
        (0x46962b3d6fbd6614, 15, 0x71d7142863b74b32),
        (0x40a26c8e938366fa, 15, 0x45304b9b8ffc6dca),
        (0x40bdc10b10f8d743, 15, 0x45fa38691edfdd20),
        (0x40a64452addce064, 15, 0x4550de2f8e18451b),
        (0x3ff0000000000001, 15, 0x3ff0000000000008),
        (0x3fefffffffffffff, 15, 0x3feffffffffffff9),
        (0x3ff0000000000003, 15, 0x3ff0000000000017),
        (0x3feffffffffffffd, 15, 0x3fefffffffffffea),
        (0x3870000000000000, -15, 0x7830000000000000),
        (0x4770000000000000, -15, 0x07b0000000000000),
        (0x3ff0000000000000, -15, 0x3ff0000000000000),
        (0x4010000000000000, -15, 0x3f00000000000000),
        (0x4000000000000000, -15, 0x3f76a09e667f3bcd),
        (0x3fd0000000000000, -15, 0x40e0000000000000),
        (0x4022000000000000, -15, 0x3e72b52db169e95e),
        (0x4024000000000000, -15, 0x3e60fa3389d6eb40),
        (0x3fb999999999999a, -15, 0x417e286789a07f2c),
        (0x403f9f6e4990f227, -15, 0x3d98bb66845074c9),
        (0x443693aa550b031c, -15, 0x1fd35977bcc9b127),
        (0x467e55ffd39d6178, -15, 0x0ec0e30aa665462a),
        (0x3e0c9d7dca4b1d91, -15, 0x4e1280bb6ad5fb8d),
        (0x40c1c874077fb400, -15, 0x39c47d37355f0c5c),
        (0x409db7ff94846a53, -15, 0x3ad3b39c05223bcb),
        (0x40c1da395b77948f, -15, 0x39c3e62b4fbf2285),
        (0x3feffffffffffffe, -15, 0x3ff0000000000008),
        (0x3feffffffffffffa, -15, 0x3ff0000000000017),
        (0x3feffffffffffff6, -15, 0x3ff0000000000026),
        (0x3feffffffffffff2, -15, 0x3ff0000000000035),
        (0x3960000000000000, 17, 0x0826a09e667f3bcd),
        (0x4680000000000000, 17, 0x77b6a09e667f3bcd),
        (0x3ff0000000000000, 17, 0x3ff0000000000000),
        (0x4010000000000000, 17, 0x4100000000000000),
        (0x4000000000000000, 17, 0x4076a09e667f3bcd),
        (0x3fd0000000000000, 17, 0x3ee0000000000000),
        (0x4022000000000000, 17, 0x419eca170c000000),
        (0x4024000000000000, 17, 0x41b2d940b6044f7e),
        (0x3fb999999999999a, 17, 0x3e2b29ec0fbe4537),
        (0x403f9f6e4990f227, 17, 0x42947536327cfdf5),
        (0x3b22dce8644ae280, 17, 0x1726ebbe6b618531),
        (0x3fb59989a9716306, 17, 0x3e09a270f74e8f61),
        (0x3d38b5ff8095683e, 17, 0x28e41d4a4d5f8061),
        (0x40a3ff7d1601a9a7, 17, 0x45f2d52864e36a43),
        (0x40b1387371b8879e, 17, 0x465de33bfea01ee3),
        (0x4061e2bd0747f564, 17, 0x43bd2aa2b2da2cb2),
        (0x3ff0000000000001, 17, 0x3ff0000000000009),
        (0x3fefffffffffffff, 17, 0x3feffffffffffff8),
        (0x3ff0000000000003, 17, 0x3ff000000000001a),
        (0x3feffffffffffffd, 17, 0x3fefffffffffffe7),
        (0x3960000000000000, -17, 0x77b6a09e667f3bcd),
        (0x4680000000000000, -17, 0x0826a09e667f3bcd),
        (0x3ff0000000000000, -17, 0x3ff0000000000000),
        (0x4010000000000000, -17, 0x3ee0000000000000),
        (0x4000000000000000, -17, 0x3f66a09e667f3bcd),
        (0x3fd0000000000000, -17, 0x4100000000000000),
        (0x4022000000000000, -17, 0x3e40a10c2bec5da9),
        (0x4024000000000000, -17, 0x3e2b29ec0fbe4534),
        (0x3fb999999999999a, -17, 0x41b2d940b6044f7b),
        (0x403f9f6e4990f227, -17, 0x3d4906ed42284198),
        (0x44261a3ad75ba7a8, -17, 0x1c173a9c58ff2099),
        (0x415d09d8ef45fde2, -17, 0x33c9d42996d2b509),
        (0x406dfc03566842ae, -17, 0x3bbbd0ac0edeeee8),
        (0x40795c26ef086cf1, -17, 0x3b546b84fa48d788),
        (0x40b033e55e6b3057, -17, 0x398cc09778579334),
        (0x4099589991a78f08, -17, 0x3a4483e51ad28dd7),
        (0x3feffffffffffffe, -17, 0x3ff0000000000009),
        (0x3feffffffffffffa, -17, 0x3ff000000000001a),
        (0x3feffffffffffff6, -17, 0x3ff000000000002b),
        (0x3feffffffffffff2, -17, 0x3ff000000000003c),
    ];

    #[test]
    fn vectors_are_correctly_rounded() {
        let mut slow = 0;
        for &(x, n, want) in VECTORS {
            let x = f64::from_bits(x);
            let (low, high) = base_range(n);
            assert!(x >= low && x <= high, "{x:e} in the range of {n}");
            assert_eq!(half_power(x, n).to_bits(), want, "{x:e} ** ({n}/2)");
            assert_eq!(exact(x, n).to_bits(), want, "exact {x:e} ** ({n}/2)");
            let Ok((a, b)) = candidates(&mut F64, x, n);
            slow += u32::from(a != b);
        }
        assert!(slow >= 40, "{slow} vectors take the slow path");
    }

    #[test]
    fn the_fast_path_never_disagrees_with_integer_arithmetic() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for n in (-MAX_TWICE..=MAX_TWICE).step_by(2) {
            let bound = base_bound(n);
            let mut slow = 0;
            for round in 0..1500 {
                let mantissa = next() & ((1 << 52) - 1);
                // Every binade of the range in turn, then bases of everyday magnitude.
                let exponent = if round % 2 == 0 {
                    (next() % (2 * bound) as u64) as i32 - bound
                } else {
                    (next() % 24) as i32 - 8
                };
                let exponent = exponent.clamp(-bound, bound - 1);
                let x = f64::from_bits((((1023 + exponent) as u64) << 52) | mantissa);
                let Ok((a, b)) = candidates(&mut F64, x, n);
                if a == b {
                    assert_eq!(a.to_bits(), exact(x, n).to_bits(), "{x:e} ** ({n}/2)");
                } else {
                    slow += 1;
                }
            }
            assert!(
                slow <= 2,
                "{slow} random bases of {n} fail the rounding test"
            );
        }
    }

    #[test]
    fn only_odd_halves_in_range_are_taken() {
        assert_eq!(twice(0.5), Some(1));
        assert_eq!(twice(-1.5), Some(-3));
        assert_eq!(twice(8.5), Some(17));
        assert_eq!(twice(-8.5), Some(-17));
        for exponent in [0.0, 1.0, -2.0, 9.5, -9.5, 0.25, 1.5000000000000002, 1e300] {
            assert_eq!(twice(exponent), None, "{exponent}");
        }
        assert_eq!(twice(f64::NAN), None);
        assert_eq!(twice(f64::INFINITY), None);
        assert_eq!(twice(f64::NEG_INFINITY), None);
    }

    #[test]
    fn base_ranges_keep_every_power_normal() {
        assert_eq!(base_range(1), (2.0_f64.powi(-900), 2.0_f64.powi(900)));
        assert_eq!(base_range(-3), (2.0_f64.powi(-600), 2.0_f64.powi(600)));
        assert_eq!(base_range(17), (2.0_f64.powi(-105), 2.0_f64.powi(105)));
        for n in (-MAX_TWICE..=MAX_TWICE).step_by(2) {
            let (low, high) = base_range(n);
            for x in [low, high] {
                let power = half_power(x, n);
                assert!(power.is_normal(), "{x:e} ** ({n}/2) = {power:e}");
                assert!(power > 1e-280 && power < 1e280, "{power:e}");
            }
        }
    }

    #[test]
    fn the_product_error_is_exact() {
        // (1 + 2^-30)^2 = 1 + 2^-29 + 2^-60: the rounded product drops the last term.
        let a = 1.0 + 2.0_f64.powi(-30);
        assert_eq!(mul_error(a, a), 2.0_f64.powi(-60));
        assert_eq!(mul_error(3.0, 5.0), 0.0);
    }
}

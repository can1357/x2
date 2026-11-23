//! `Math.sumPrecise`: the exactly rounded sum of an iterable of Numbers.

use abi::Value;
use objects::{PyResult, Rt};

use super::control::{for_each_value, iterator_property};
use super::ops_helpers::{is_primitive, number_of};
use super::{arg, number_value, range_error, type_error};

/// Two's complement fixed-point limbs in units of `2^-1074`, the smallest subnormal.
/// Finite doubles reach bit 2097; 2^53 of them stay below bit 2151, under the sign bit.
const LIMBS: usize = 35;

/// The exact running sum of finite doubles.
struct Accumulator([u64; LIMBS]);

impl Accumulator {
    /// Adds (or, `negative`, subtracts) `mantissa * 2^shift` units.
    fn add(&mut self, mantissa: u64, shift: u32, negative: bool) {
        let limb = (shift / 64) as usize;
        let wide = u128::from(mantissa) << (shift % 64);
        let parts = [wide as u64, (wide >> 64) as u64];
        let mut carry = false;
        for (index, word) in self.0.iter_mut().enumerate().skip(limb) {
            let part = parts.get(index - limb).copied().unwrap_or(0);
            if part == 0 && !carry {
                if index > limb + 1 {
                    break;
                }
                continue;
            }
            if negative {
                let (difference, borrow1) = word.overflowing_sub(part);
                let (difference, borrow2) = difference.overflowing_sub(u64::from(carry));
                *word = difference;
                carry = borrow1 || borrow2;
            } else {
                let (sum, carry1) = word.overflowing_add(part);
                let (sum, carry2) = sum.overflowing_add(u64::from(carry));
                *word = sum;
                carry = carry1 || carry2;
            }
        }
    }

    /// Adds the finite double `x`.
    fn add_double(&mut self, x: f64) {
        let bits = x.to_bits();
        let field = ((bits >> 52) & 0x7ff) as u32;
        let fraction = bits & ((1 << 52) - 1);
        let (mantissa, shift) = if field == 0 { (fraction, 0) } else { (fraction | (1 << 52), field - 1) };
        if mantissa != 0 {
            self.add(mantissa, shift, x.is_sign_negative());
        }
    }

    /// The sum rounded half-to-even to a double; `+0` when exactly zero.
    fn round(mut self) -> f64 {
        let negative = self.0[LIMBS - 1] >> 63 == 1;
        if negative {
            // Negate in place: invert and add one.
            let mut carry = true;
            for word in &mut self.0 {
                let (value, overflow) = (!*word).overflowing_add(u64::from(carry));
                *word = value;
                carry = overflow;
            }
        }
        let magnitude = &self.0;
        let Some(top_limb) = magnitude.iter().rposition(|&word| word != 0) else {
            return 0.0;
        };
        let top = top_limb as u32 * 64 + 63 - magnitude[top_limb].leading_zeros();
        let bit = |i: u32| magnitude[(i / 64) as usize] >> (i % 64) & 1;
        let result = if top < 53 {
            // Below 2^53 units: exact, a subnormal or the bottom normal binade.
            magnitude[0] as f64 * f64::from_bits(1)
        } else {
            let mut shift = top - 52;
            let mut mantissa = (shift..=top).rev().fold(0_u64, |m, i| m << 1 | bit(i));
            let half = bit(shift - 1) == 1;
            let sticky = (0..shift - 1).any(|i| bit(i) == 1);
            if half && (sticky || mantissa & 1 == 1) {
                mantissa += 1;
                if mantissa == 1 << 53 {
                    mantissa >>= 1;
                    shift += 1;
                }
            }
            let field = u64::from(shift) + 1;
            if field >= 0x7ff {
                f64::INFINITY
            } else {
                f64::from_bits(field << 52 | (mantissa & ((1 << 52) - 1)))
            }
        };
        if negative { -result } else { result }
    }
}

/// The non-exact outcomes of the spec's state machine.
#[derive(Clone, Copy, PartialEq)]
enum State {
    MinusZero,
    Finite,
    PlusInfinity,
    MinusInfinity,
    NotANumber,
}

/// `Math.sumPrecise(items)`.
///
/// # Errors
/// `TypeError` when `items` is not an object or yields a non-Number (closing the
/// iterator), `RangeError` past 2^53 values; propagates iteration errors.
pub(super) fn math_sum_precise(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let items = arg(args, 0);
    if is_primitive(items) {
        return Err(type_error(rt, "Math.sumPrecise argument must be an iterable object"));
    }
    let method = iterator_property(rt, items)?;
    let mut sum = Accumulator([0; LIMBS]);
    let mut state = State::MinusZero;
    let mut count: u64 = 0;
    for_each_value(rt, items, method, |rt, value| {
        count += 1;
        if count >= 1 << 53 {
            return Err(range_error(rt, "Math.sumPrecise: too many values"));
        }
        let x = match number_of(value) {
            Some(x) if value != Value::TRUE && value != Value::FALSE => x,
            _ => return Err(type_error(rt, "Math.sumPrecise: value is not a number")),
        };
        state = match state {
            State::NotANumber => State::NotANumber,
            _ if x.is_nan() => State::NotANumber,
            State::MinusInfinity if x == f64::INFINITY => State::NotANumber,
            State::PlusInfinity if x == f64::NEG_INFINITY => State::NotANumber,
            _ if x == f64::INFINITY => State::PlusInfinity,
            _ if x == f64::NEG_INFINITY => State::MinusInfinity,
            infinite @ (State::PlusInfinity | State::MinusInfinity) => infinite,
            State::MinusZero if x == 0.0 && x.is_sign_negative() => State::MinusZero,
            _ => {
                sum.add_double(x);
                State::Finite
            }
        };
        Ok(())
    })?;
    Ok(number_value(match state {
        State::MinusZero => -0.0,
        State::NotANumber => f64::NAN,
        State::PlusInfinity => f64::INFINITY,
        State::MinusInfinity => f64::NEG_INFINITY,
        State::Finite => sum.round(),
    }))
}

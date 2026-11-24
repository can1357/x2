//! JS Number formatting with a requested precision. Rust's fixed and scientific
//! formatters round the exact binary value to nearest-even; ECMAScript instead
//! chooses the larger magnitude on a tie. No intermediate heap strings are needed.

use std::io::Write;

use abi::Value;
use objects::{PyResult, Rt, string};

use super::ops_helpers::{number_text, number_to_string};

// toFixed: sign + up to 22 integer digits (carry) + '.' + 100 fraction digits.
// toExponential: sign + digit + '.' + 100 fraction digits + 'e' + sign + 3 digits.
const CAP: usize = 128;

fn format_into(out: &mut [u8; CAP], args: std::fmt::Arguments<'_>) -> usize {
    let mut tail = &mut out[..];
    tail.write_fmt(args).expect("decimal Number fits fixed buffer");
    CAP - tail.len()
}

/// Is abs(x) * 10^scale exactly an even integer plus 1/2? Only then must
/// Rust's rounded last digit be incremented. Factor abs(x) as odd * 2^e.
/// Multiplication by 5^scale leaves odd mod 4 unchanged. For negative scales
/// all the denominator's factors of 5 must first divide odd exactly.
fn even_half(x: f64, scale: i32) -> bool {
    let bits = x.to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    let mantissa = (bits & ((1 << 52) - 1)) | (u64::from(biased != 0) << 52);
    if mantissa == 0 { return false; }
    let low = mantissa.trailing_zeros();
    let e = biased.max(1) - 1075 + low as i32;
    if e + scale != -1 { return false; }
    let mut odd = mantissa >> low;
    for _ in scale..0 {
        if odd % 5 != 0 { return false; }
        odd /= 5;
    }
    odd % 4 == 1
}

/// Common small fixed-point result: multiply the significand by 5^places, then
/// shift and round once. Multiplying the *float* by 10^places would double-round.
fn fixed_magnitude(x: f64, places: usize) -> Option<u64> {
    const POW5: [u64; 19] = {
        let mut powers = [1; 19];
        let mut i = 1;
        while i < powers.len() { powers[i] = powers[i - 1] * 5; i += 1; }
        powers
    };
    let factor = *POW5.get(places)?;
    let bits = x.to_bits();
    let biased = ((bits >> 52) & 0x7ff) as i32;
    if biased == 0 { return Some(0); } // including subnormals up to 18 places
    let scaled = u128::from((bits & ((1 << 52) - 1)) | (1 << 52)) * u128::from(factor);
    let exp = biased - 1075 + places as i32;
    if exp >= 0 {
        if exp >= 64 || scaled > u128::from(u64::MAX >> exp) { return None; }
        return Some((scaled as u64) << exp);
    }
    let shift = exp.unsigned_abs();
    if shift >= 128 { return Some(0); }
    u64::try_from((scaled >> shift) + ((scaled >> (shift - 1)) & 1)).ok()
}

pub(super) fn fixed(rt: &mut Rt, x: f64, places: usize) -> PyResult<Value> {
    if !x.is_finite() || x.abs() >= 1e21 { return number_to_string(rt, x); }
    let negative = x < 0.0; // -0 is unsigned, negative numbers rounded to zero are not
    if let Some(mut n) = fixed_magnitude(x, places) {
        if places == 0 && let Ok(i) = i64::try_from(n) && !(negative && i == 0) {
            return string::from_i64(rt, if negative { -i } else { i });
        }
        let digits = n.checked_ilog10().map_or(1, |log| log as usize + 1);
        let len = digits.max(places + 1) + usize::from(places != 0) + usize::from(negative);
        // SAFETY: every requested unit is initialized with an ASCII digit, dot or sign.
        return unsafe { string::from_latin1_fill(rt, len, |out| {
            let point = len - places - 1;
            for at in (usize::from(negative)..len).rev() {
                if places != 0 && at == point { out[at].write(b'.'); }
                else { out[at].write(b'0' + (n % 10) as u8); n /= 10; }
            }
            if negative { out[0].write(b'-'); }
            true
        }) };
    }
    let mut buf = [0; CAP];
    let value = if x == 0.0 { 0.0 } else { x };
    let len = format_into(&mut buf, format_args!("{value:.places$}"));
    if even_half(x, places as i32) { buf[len - 1] += 1; } // a rounded-down even digit never carries
    // SAFETY: Rust's finite f64 decimal formatter emits only digits, '-' and '.'.
    unsafe { string::from_ascii_unchecked(rt, &buf[..len]) }
}

/// A finite value's significant digits (no sign or dot), and the power of ten
/// of the first. With unspecified precision use Number::toString's shortest
/// digits, which need not be the digits of a precision-limited conversion.
fn significand(out: &mut [u8; CAP], x: f64, precision: Option<usize>) -> (usize, i32) {
    let mut shortest = [0; 64];
    let mut rendered = [0; CAP];
    let text = if let Some(n) = precision {
        let places = n - 1;
        let len = format_into(&mut rendered, format_args!("{:.*e}", places, x.abs()));
        &rendered[..len]
    } else {
        number_text(x.abs(), &mut shortest).as_bytes()
    };
    let e = text.iter().position(|&c| c == b'e').unwrap_or(text.len());
    let mut exp = if e < text.len() {
        std::str::from_utf8(&text[e+1..]).expect("ASCII exponent").parse::<i32>().expect("decimal exponent")
    } else { 0 };
    let mantissa = &text[..e];
    let integer = mantissa.iter().position(|&c| c == b'.').unwrap_or(mantissa.len());
    exp += integer as i32 - 1;
    let mut len = 0;
    for &digit in mantissa {
        if digit == b'.' { continue; }
        if len == 0 && digit == b'0' && x != 0.0 { exp -= 1; continue; }
        out[len] = digit;
        len += 1;
    }
    if let Some(n) = precision {
        // If rounding carried into a larger exponent the result is already the
        // upper choice. Such a value cannot be halfway on the new, coarser grid.
        if even_half(x, n as i32 - 1 - exp) { out[len - 1] += 1; }
    } else {
        while len > 1 && out[len - 1] == b'0' { len -= 1; }
    }
    (len, exp)
}

/// Render rounded (or shortest) significant digits. toPrecision uses fixed form
/// for -6 <= exponent < precision. toExponential always uses scientific form.
pub(super) fn significant(rt: &mut Rt, x: f64, precision: Option<usize>, exponential: bool) -> PyResult<Value> {
    let mut buf = [0; CAP];
    let (n, exp) = significand(&mut buf, x, precision);
    let digits = &buf[..n];
    let scientific = exponential || exp < -6 || exp >= n as i32;
    let point = if scientific { 1 } else { exp + 1 };
    let negative = x < 0.0;
    let mantissa = if point <= 0 { 2 + (-point) as usize + n }
        else { n + usize::from((point as usize) < n) };
    let mut power = exp.unsigned_abs();
    let exp_len = power.checked_ilog10().map_or(1, |log| log as usize + 1);
    let len = usize::from(negative) + mantissa + if scientific { 2 + exp_len } else { 0 };
    // SAFETY: all positions receive ASCII units before publication.
    unsafe { string::from_latin1_fill(rt, len, |out| {
        let mut at = 0;
        if negative { out[at].write(b'-'); at += 1; }
        if point <= 0 {
            out[at..at+2].write_copy_of_slice(b"0."); at += 2;
            for _ in point..0 { out[at].write(b'0'); at += 1; }
            out[at..at+n].write_copy_of_slice(digits); at += n;
        } else {
            let split = point as usize;
            out[at..at+split].write_copy_of_slice(&digits[..split]); at += split;
            if split < n {
                out[at].write(b'.'); at += 1;
                out[at..at+n-split].write_copy_of_slice(&digits[split..]); at += n-split;
            }
        }
        if scientific {
            out[at].write(b'e'); out[at+1].write(if exp < 0 { b'-' } else { b'+' });
            for unit in out[at+2..].iter_mut().rev() {
                unit.write(b'0' + (power % 10) as u8); power /= 10;
            }
        }
        true
    }) }
}

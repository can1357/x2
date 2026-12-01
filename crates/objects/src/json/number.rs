//! JSON number tokens: `_match_number_unicode`'s grammar and the value, read in one pass.
//!
//! [`scan`] walks a token once, collecting its digits (up to 19) and the decimal exponent.
//! [`Token::float`] turns them into the nearest `f64` without reading the text again: exactly
//! when both fit a double (Clinger's fast path), else by the Eisel-Lemire algorithm ("Number
//! Parsing at a Gigabyte per Second", Lemire 2021) as Rust's `core` implements it. Tokens
//! with more digits, and the few inputs Eisel-Lemire cannot decide, go to `str::parse`, which
//! is correctly rounded for every input.

mod pow5;

/// Decimal digits a `u64` always holds.
const MAX_DIGITS: usize = 19;

/// One number token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    /// The index after the token.
    pub end: usize,
    /// The token has a fraction or an exponent.
    pub is_float: bool,
    /// The token starts with `-`.
    negative: bool,
    /// The digits of the integer and the fraction as one number, unless `truncated`.
    mantissa: u64,
    /// The token's value is `mantissa * 10^exponent`, unless `truncated`.
    exponent: i64,
    /// The token has more than [`MAX_DIGITS`] digits: `mantissa` does not hold them.
    truncated: bool,
}

/// The number token of `bytes` at `start`, or `None` when none starts there:
/// `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][-+]?[0-9]+)?`, where a `.` or an exponent mark without a
/// digit after it ends the token before it.
#[inline(always)]
pub fn scan(bytes: &[u8], start: usize) -> Option<Token> {
    let digit = |index: usize| match bytes.get(index) {
        Some(&byte) if byte.is_ascii_digit() => Some(u64::from(byte - b'0')),
        _ => None,
    };
    let mut index = start;
    let negative = bytes.get(index) == Some(&b'-');
    if negative {
        index += 1;
    }
    // The digits are accumulated without looking at their number: `mantissa` wraps when
    // there are more than a `u64` holds, and `digits` then says so.
    let mut mantissa = 0_u64;
    let mut digits = 0;
    match digit(index)? {
        0 => index += 1,
        first => {
            let integer = index;
            mantissa = first;
            index += 1;
            while let Some(value) = digit(index) {
                mantissa = mantissa.wrapping_mul(10).wrapping_add(value);
                index += 1;
            }
            digits = index - integer;
        }
    }
    let mut exponent = 0_i64;
    let mut is_float = false;
    if bytes.get(index) == Some(&b'.') && digit(index + 1).is_some() {
        is_float = true;
        index += 1;
        let (length, combined) = fraction_digits(&bytes[index..], mantissa);
        mantissa = combined;
        index += length;
        // Leading zeros after the point count as digits: that only sends a
        // long fraction to the exact parser sooner.
        digits += length;
        exponent = -(length as i64);
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        let mut next = index + 1;
        let minus = bytes.get(next) == Some(&b'-');
        if minus || bytes.get(next) == Some(&b'+') {
            next += 1;
        }
        if digit(next).is_some() {
            let mut written = 0_i64;
            while let Some(value) = digit(next) {
                // Far past every exponent a double has; more digits change nothing.
                if written < 100_000 {
                    written = written * 10 + value as i64;
                }
                next += 1;
            }
            exponent += if minus { -written } else { written };
            is_float = true;
            index = next;
        }
    }
    Some(Token {
        end: index,
        is_float,
        negative,
        mantissa,
        exponent,
        truncated: digits > MAX_DIGITS,
    })
}

/// Appends a decimal run in groups of eight. When the next delimiter is in
/// the group, shift its digit prefix into place instead of rescanning it.
#[inline(always)]
fn fraction_digits(bytes: &[u8], mut mantissa: u64) -> (usize, u64) {
    const ZEROS: u64 = u64::from_le_bytes([b'0'; 8]);
    const POW10: [u64; 8] = [1, 10, 100, 1_000, 10_000, 100_000, 1_000_000, 10_000_000];

    #[inline(always)]
    const fn unpack(digits: u64) -> u64 {
        // Pairs of digits, then pairs of pairs (Lemire's fast_float).
        let pairs = digits.wrapping_mul(10).wrapping_add(digits >> 8);
        let low = (pairs & 0x0000_00ff_0000_00ff).wrapping_mul(0x000f_4240_0000_0064);
        let high = ((pairs >> 16) & 0x0000_00ff_0000_00ff).wrapping_mul(0x0000_2710_0000_0001);
        low.wrapping_add(high) >> 32
    }

    let (blocks, tail) = bytes.as_chunks::<8>();
    for (index, &block) in blocks.iter().enumerate() {
        let word = u64::from_le_bytes(block);
        let digits = word.wrapping_sub(ZEROS);
        let outside = (word.wrapping_add(0x4646_4646_4646_4646) | digits) & 0x8080_8080_8080_8080;
        if outside != 0 {
            let n = (outside.trailing_zeros() / 8) as usize;
            if n != 0 {
                let prefix = unpack(digits << (8 * (8 - n)));
                mantissa = mantissa.wrapping_mul(POW10[n]).wrapping_add(prefix);
            }
            return (index * 8 + n, mantissa);
        }
        mantissa = mantissa.wrapping_mul(100_000_000).wrapping_add(unpack(digits));
    }
    let mut length = blocks.len() * 8;
    for &b in tail {
        if !b.is_ascii_digit() {
            break;
        }
        mantissa = mantissa.wrapping_mul(10).wrapping_add(u64::from(b - b'0'));
        length += 1;
    }
    (length, mantissa)
}

impl Token {
    /// The token's value when it is an integer that fits `i64`.
    #[inline]
    pub fn small_int(self) -> Option<i64> {
        if self.is_float || self.truncated {
            return None;
        }
        if self.negative {
            0_i64.checked_sub_unsigned(self.mantissa)
        } else {
            i64::try_from(self.mantissa).ok()
        }
    }

    /// The `f64` nearest to the token when its digits fit a `u64` and the fast algorithms
    /// decide it; `None` otherwise, when [`Self::float`] reads the text.
    #[inline(always)]
    pub fn short_float(self) -> Option<f64> {
        if self.truncated {
            return None;
        }
        let magnitude = decimal(self.mantissa, self.exponent)?;
        Some(if self.negative { -magnitude } else { magnitude })
    }

    /// The `f64` nearest to the token, whose text is `text`.
    #[inline]
    pub fn float(self, text: &str) -> f64 {
        self.short_float()
            .unwrap_or_else(|| text.parse().expect("the JSON number grammar"))
    }
}

/// `10^n` for the `n` whose power a double holds exactly.
const EXACT_POWERS: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// The double nearest to `mantissa * 10^exponent`, or `None` when this cannot tell which of
/// two neighbours it is.
#[inline]
fn decimal(mantissa: u64, exponent: i64) -> Option<f64> {
    // Both operands are exact doubles, so one correctly rounded operation gives the answer.
    if mantissa <= 1 << 53 && (-22..=22).contains(&exponent) {
        let value = mantissa as f64;
        return Some(if exponent < 0 {
            value / EXACT_POWERS[exponent.unsigned_abs() as usize]
        } else {
            value * EXACT_POWERS[exponent as usize]
        });
    }
    eisel_lemire(mantissa, exponent)
}

/// Explicit significand bits of a double.
const SIGNIFICAND_BITS: u32 = 52;

/// The biased exponent of infinity.
const INFINITE_POWER: i32 = 0x7ff;

/// Rust's `core::num::dec2flt::lemire::compute_float::<f64>`: the double nearest to `w * 10^q`.
fn eisel_lemire(mut w: u64, q: i64) -> Option<f64> {
    let build = |significand: u64, power: i32| {
        Some(f64::from_bits(
            significand | (power as u64) << SIGNIFICAND_BITS,
        ))
    };
    if w == 0 || q < pow5::SMALLEST {
        return Some(0.0);
    }
    if q > pow5::LARGEST {
        return Some(f64::INFINITY);
    }
    let leading = w.leading_zeros();
    w <<= leading;
    let (low, high) = product(q, w, SIGNIFICAND_BITS + 3);
    // The 128-bit approximation of `w * 5^q` may be one too low; outside this range of `q`
    // that can change the rounding.
    if low == u64::MAX && !(-27..=55).contains(&q) {
        return None;
    }
    let upper = (high >> 63) as i32;
    let shift = upper + 64 - SIGNIFICAND_BITS as i32 - 3;
    let mut significand = high >> shift;
    // `floor(log2(10^q))` by an integer approximation of `log2(10)`, exact over the table.
    let binary = ((q as i32).wrapping_mul(152_170 + 65_536) >> 16) + 63;
    let mut power = binary + upper - leading as i32 + 1023;
    if power <= 0 {
        // Subnormal, or zero when more than 64 bits lie below the smallest exponent.
        if -power + 1 >= 64 {
            return Some(0.0);
        }
        significand >>= -power + 1;
        significand += significand & 1;
        significand >>= 1;
        return build(significand, i32::from(significand >= 1 << SIGNIFICAND_BITS));
    }
    // Exactly halfway between two doubles (only possible when `5^q` fits 64 bits): round to
    // even instead of up.
    if low <= 1
        && (-4..=23).contains(&q)
        && significand & 0b11 == 0b01
        && significand << shift == high
    {
        significand &= !1;
    }
    significand += significand & 1;
    significand >>= 1;
    if significand >= 2 << SIGNIFICAND_BITS {
        significand = 1 << SIGNIFICAND_BITS;
        power += 1;
    }
    significand &= !(1 << SIGNIFICAND_BITS);
    if power >= INFINITE_POWER {
        return Some(f64::INFINITY);
    }
    build(significand, power)
}

/// The two most significant words, `(low, high)`, of `w * 5^q` to `precision` bits.
fn product(q: i64, w: u64, precision: u32) -> (u64, u64) {
    let multiply = |a: u64, b: u64| {
        let wide = u128::from(a) * u128::from(b);
        (wide as u64, (wide >> 64) as u64)
    };
    let mask = u64::MAX >> precision;
    let (high_word, low_word) = pow5::POWERS[(q - pow5::SMALLEST) as usize];
    let (mut first_low, mut first_high) = multiply(w, high_word);
    if first_high & mask == mask {
        // The bits below `precision` are all ones: the second word decides whether they
        // carry.
        let (_, second_high) = multiply(w, low_word);
        first_low = first_low.wrapping_add(second_high);
        if second_high > first_low {
            first_high += 1;
        }
    }
    (first_low, first_high)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::{Token, fraction_digits, scan};

    fn token(text: &str) -> Token {
        scan(text.as_bytes(), 0).expect("a number")
    }

    /// The value [`Token::float`] gives for all of `text`, checked against `str::parse`.
    fn check(text: &str) {
        let found = token(text);
        assert_eq!(found.end, text.len(), "{text}");
        let expected: f64 = text.parse().expect("std parses the grammar");
        assert_eq!(
            found.float(text).to_bits(),
            expected.to_bits(),
            "{text}: {} != {expected}",
            found.float(text)
        );
    }

    #[test]
    fn grammar_ends_tokens_where_cpython_does() {
        let end = |text: &str| scan(text.as_bytes(), 0).map(|token| (token.end, token.is_float));
        assert_eq!(end("0"), Some((1, false)));
        assert_eq!(end("-0"), Some((2, false)));
        assert_eq!(end("01"), Some((1, false)));
        assert_eq!(end("-"), None);
        assert_eq!(end("-x"), None);
        assert_eq!(end("+1"), None);
        assert_eq!(end(".5"), None);
        assert_eq!(end("12.5e3,"), Some((6, true)));
        assert_eq!(end("1."), Some((1, false)));
        assert_eq!(end("1.e5"), Some((1, false)));
        assert_eq!(end("1e"), Some((1, false)));
        assert_eq!(end("1e+"), Some((1, false)));
        assert_eq!(end("1E-x"), Some((1, false)));
        assert_eq!(end("1.5e"), Some((3, true)));
        assert_eq!(end("1e5"), Some((3, true)));
        assert_eq!(end("-1.25E-07]"), Some((9, true)));
        assert_eq!(end("123abc"), Some((3, false)));
        assert_eq!(scan(b"x-12", 1).map(|token| token.end), Some(4));
    }

    #[test]
    fn fraction_stops_at_the_first_non_digit() {
        let base = *b"135792461357924613579246";
        for len in 0..=base.len() {
            for position in 0..len {
                for other in [b'/', b':', b' ', b'.', b'e', 0, 0x80, 0xff, b'0' + 0x80] {
                    let mut text = base;
                    text[position] = other;
                    let expected = base[..position].iter().fold(21_u64, |n, &b| {
                        n.wrapping_mul(10).wrapping_add(u64::from(b - b'0'))
                    });
                    assert_eq!(fraction_digits(&text[..len], 21), (position, expected));
                }
            }
        }
    }

    #[test]
    fn integers_that_fit_i64_are_read_directly() {
        assert_eq!(token("0").small_int(), Some(0));
        assert_eq!(token("-0").small_int(), Some(0));
        assert_eq!(token("-123").small_int(), Some(-123));
        assert_eq!(token("9223372036854775807").small_int(), Some(i64::MAX));
        assert_eq!(token("-9223372036854775808").small_int(), Some(i64::MIN));
        assert_eq!(token("9223372036854775808").small_int(), None);
        assert_eq!(token("-9223372036854775809").small_int(), None);
        assert_eq!(token("9999999999999999999").small_int(), None);
        assert_eq!(token("12345678901234567890").small_int(), None);
        assert_eq!(token("1.0").small_int(), None);
        assert_eq!(token("1e2").small_int(), None);
    }

    #[test]
    fn floats_round_like_str_parse_at_the_edges() {
        for text in [
            "0.0",
            "-0.0",
            "0e0",
            "-0e-999",
            "1.0",
            "-65.613616999999977",
            "43.420273000000009",
            "0.1",
            "0.30000000000000004",
            "1e22",
            "1e23",
            "9007199254740993",
            "9007199254740993.0",
            "9007199254740992e1",
            "123456789012345678e-5",
            "1234567890123456789e10",
            "12345678901234567890e10",
            "0.000000000000000000000000000001234567890123456789",
            "1.7976931348623157e308",
            "1.7976931348623158e308",
            "1.7976931348623159e308",
            "1e309",
            "1e400",
            "-1e400",
            "1e99999999999999999999",
            "1e-99999999999999999999",
            "2.2250738585072014e-308",
            "2.2250738585072011e-308",
            "4.9406564584124654e-324",
            "2.4703282292062327e-324",
            "2.4703282292062328e-324",
            "5e-324",
            "1e-400",
            "8.5e-309",
            "6.103515625e-05",
            "9.5367431640625e-07",
            "1.00000000000000011102230246251565404236316680908203125",
            "1.00000000000000011102230246251565404236316680908203124",
            "1.00000000000000011102230246251565404236316680908203126",
            "0.500000000000000166533453693773481063544750213623046875",
            "3.0000000000000004",
            "7.2057594037927933e16",
            "9214843084008499.0",
            "1090544144181609348835077142190",
            "1090544144181609348835077142190e0",
            "100000000000000000000000.0",
            "5708990770823839207320493820740630171355185152001e-3",
            "0.000000000000000000000000000000000000000000000000000000000000000000000000001e75",
        ] {
            check(text);
        }
    }

    #[test]
    fn floats_round_like_str_parse_on_generated_tokens() {
        // A fixed linear congruential sequence: significands of 1 to 19 digits, with and
        // without a point, and exponents over the whole range of a double and past it.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state >> 11
        };
        for _ in 0..200_000 {
            let digits = 1 + (next() % 19) as usize;
            let mut text = String::new();
            if next() % 2 == 0 {
                text.push('-');
            }
            let mut significand = (next() % 9 + 1).to_string();
            while significand.len() < digits {
                significand.push(char::from(b'0' + (next() % 10) as u8));
            }
            match next() % 3 {
                0 => text.push_str(&significand),
                1 => {
                    let point = (next() as usize) % significand.len();
                    if point == 0 {
                        text.push_str("0.");
                        text.push_str(&significand);
                    } else {
                        text.push_str(&significand[..point]);
                        text.push('.');
                        text.push_str(&significand[point..]);
                    }
                }
                _ => {
                    text.push_str("0.");
                    text.push_str(&"0".repeat((next() % 12) as usize));
                    text.push_str(&significand);
                }
            }
            match next() % 4 {
                0 => {}
                1 => write!(text, "e{}", next() % 23).expect("write to a string"),
                2 => write!(text, "E-{}", next() % 40).expect("write to a string"),
                _ => write!(text, "e{}", (next() % 700) as i64 - 350).expect("write to a string"),
            }
            if text.contains(['.', 'e', 'E']) {
                check(&text);
            } else {
                check(&format!("{text}.0"));
            }
        }
    }
}

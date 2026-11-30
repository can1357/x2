//! Literal constants: the pool behind `Constant` nodes, Python strings with
//! lone surrogates, and exact integers of any size.

use core::hint::cold_path;
use std::fmt;
use std::ops::Range;

use crate::ast::ConstId;

/// A literal value read from the pool.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Constant<'a> {
    /// `None`
    None,
    /// `True` or `False`.
    Bool(bool),
    /// `...`
    Ellipsis,
    /// Integer literal, exact.
    Int(IntLiteral<'a>),
    /// Float literal.
    Float(f64),
    /// Imaginary literal `<imag>j`; its real part is always `+0.0`.
    Complex(f64),
    /// String literal after escape processing, implicit concatenation included.
    Str(PyStr<'a>),
    /// Bytes literal after escape processing.
    Bytes(&'a [u8]),
}

/// Exact non-negative integer literal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntLiteral<'a> {
    /// Value below 2**64.
    Small(u64),
    /// Value of at least 2**64: little-endian base-2**32 limbs, last limb non-zero.
    Big(&'a [u32]),
}

impl IntLiteral<'_> {
    /// The value if it fits in a `u64`.
    pub const fn to_u64(self) -> Option<u64> {
        match self {
            Self::Small(value) => Some(value),
            Self::Big(_) => None,
        }
    }
}

impl fmt::Display for IntLiteral<'_> {
    /// Decimal digits, as Python's `str(int)` prints a non-negative int.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Small(value) => write!(f, "{value}"),
            Self::Big(limbs) => write_big_decimal(f, limbs),
        }
    }
}

/// Decimal digits of a multi-limb magnitude, nine digits per division pass.
fn write_big_decimal(f: &mut fmt::Formatter<'_>, limbs: &[u32]) -> fmt::Result {
    const CHUNK: u64 = 1_000_000_000;
    let mut rest = limbs.to_vec();
    let mut chunks = Vec::new();
    while !rest.is_empty() {
        let mut remainder = 0u64;
        for limb in rest.iter_mut().rev() {
            let value = (remainder << 32) | u64::from(*limb);
            *limb = (value / CHUNK) as u32;
            remainder = value % CHUNK;
        }
        chunks.push(remainder);
        while rest.last() == Some(&0) {
            rest.pop();
        }
    }
    let (most, lower) = chunks
        .split_last()
        .expect("a big literal has at least one chunk");
    write!(f, "{most}")?;
    lower
        .iter()
        .rev()
        .try_for_each(|chunk| write!(f, "{chunk:09}"))
}

/// A Python `str` value: code points stored as generalized UTF-8.
///
/// Identical to UTF-8 except that surrogate code points (U+D800..U+DFFF,
/// which `"\ud800"` escapes produce) are encoded on their own as three-byte
/// sequences. Two adjacent surrogates stay two code points, as in Python.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PyStr<'a> {
    bytes: &'a [u8],
}

impl<'a> PyStr<'a> {
    /// View valid UTF-8 text as a Python string.
    pub const fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
        }
    }

    /// The generalized UTF-8 encoding.
    pub const fn as_bytes(self) -> &'a [u8] {
        self.bytes
    }

    /// The text as `&str`, unless it contains a surrogate.
    pub const fn as_str(self) -> Option<&'a str> {
        match str::from_utf8(self.bytes) {
            Ok(text) => Some(text),
            Err(_) => None,
        }
    }

    /// Splits after each occurrence of an ASCII delimiter, preserving its byte.
    pub fn split_inclusive_ascii(self, delimiter: u8) -> impl Iterator<Item = Self> + Clone {
        assert!(delimiter.is_ascii());
        self.bytes.split_inclusive(move |&b| b == delimiter).map(|bytes| Self { bytes })
    }

    /// The suffix starting at a byte offset on a code-point boundary.
    pub fn suffix(self, start: usize) -> Self {
        let bytes = &self.bytes[start..];
        assert!(bytes.first().is_none_or(|&b| b & 0xc0 != 0x80));
        Self { bytes }
    }

    /// Whether the string is empty.
    pub const fn is_empty(self) -> bool {
        self.bytes.is_empty()
    }

    /// The code points in order.
    pub const fn code_points(self) -> CodePoints<'a> {
        CodePoints { rest: self.bytes }
    }
}

/// Iterator over the code points of a [`PyStr`].
#[derive(Clone, Debug)]
pub struct CodePoints<'a> {
    rest: &'a [u8],
}

impl Iterator for CodePoints<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let &lead = self.rest.first()?;
        let len = match lead {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 4,
        };
        let (sequence, rest) = self.rest.split_at(len);
        self.rest = rest;
        let lead_bits = match len {
            1 => u32::from(lead),
            2 => u32::from(lead & 0x1f),
            3 => u32::from(lead & 0x0f),
            _ => u32::from(lead & 0x07),
        };
        Some(
            sequence[1..]
                .iter()
                .fold(lead_bits, |cp, &byte| (cp << 6) | u32::from(byte & 0x3f)),
        )
    }
}

/// Growable Python string, for building literal values with escapes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PyString {
    bytes: Vec<u8>,
}

impl PyString {
    /// Takes ownership of UTF-8 source text without copying its bytes.
    pub const fn from_utf8(text: String) -> Self {
        Self { bytes: text.into_bytes() }
    }

    /// Empty string.
    pub const fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    /// An empty string with space for `bytes` generalized UTF-8 bytes.
    pub fn with_capacity(bytes: usize) -> Self {
        Self { bytes: Vec::with_capacity(bytes) }
    }

    /// Append a scalar value.
    pub fn push(&mut self, c: char) {
        let mut buf = [0; 4];
        self.bytes
            .extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }

    /// Append UTF-8 text.
    pub fn push_str(&mut self, text: &str) {
        self.bytes.extend_from_slice(text.as_bytes());
    }

    /// Append any code point up to U+10FFFF, surrogates included.
    pub fn push_code_point(&mut self, cp: u32) {
        assert!(cp <= 0x10_ffff, "code point out of range: {cp:#x}");
        let continuation = |shift: u32| 0x80 | ((cp >> shift) & 0x3f) as u8;
        match cp {
            0..0x80 => self.bytes.push(cp as u8),
            0x80..0x800 => self
                .bytes
                .extend_from_slice(&[0xc0 | (cp >> 6) as u8, continuation(0)]),
            0x800..0x1_0000 => {
                self.bytes.extend_from_slice(&[
                    0xe0 | (cp >> 12) as u8,
                    continuation(6),
                    continuation(0),
                ]);
            }
            _ => self.bytes.extend_from_slice(&[
                0xf0 | (cp >> 18) as u8,
                continuation(12),
                continuation(6),
                continuation(0),
            ]),
        }
    }

    /// Append another Python string.
    pub fn push_py_str(&mut self, text: PyStr<'_>) {
        self.bytes.extend_from_slice(text.bytes);
    }

    /// Borrow the contents.
    pub fn as_py_str(&self) -> PyStr<'_> {
        PyStr { bytes: &self.bytes }
    }

    /// Remove all contents, keeping the allocation.
    pub fn clear(&mut self) {
        self.bytes.clear();
    }
}

#[derive(Clone, Copy, Debug)]
struct Run {
    start: u32,
    len: u32,
}

#[derive(Clone, Copy, Debug)]
enum Slot {
    None,
    True,
    False,
    Ellipsis,
    Int(u64),
    BigInt(Run),
    Float(f64),
    Complex(f64),
    Str(Run),
    Bytes(Run),
}

/// Storage for every constant of one parse.
#[derive(Debug)]
pub struct ConstPool {
    slots: Vec<Slot>,
    bytes: Vec<u8>,
    limbs: Vec<u32>,
}

impl ConstPool {
    /// Pool seeded with the singletons at the ids `ConstId::NONE` … `ConstId::ELLIPSIS` name.
    pub fn new() -> Self {
        Self {
            slots: vec![Slot::None, Slot::True, Slot::False, Slot::Ellipsis],
            bytes: Vec::new(),
            limbs: Vec::new(),
        }
    }

    pub fn get(&self, id: ConstId) -> Constant<'_> {
        match self.slots[id.index()] {
            Slot::None => Constant::None,
            Slot::True => Constant::Bool(true),
            Slot::False => Constant::Bool(false),
            Slot::Ellipsis => Constant::Ellipsis,
            Slot::Int(value) => Constant::Int(IntLiteral::Small(value)),
            Slot::BigInt(run) => Constant::Int(IntLiteral::Big(&self.limbs[range(run)])),
            Slot::Float(value) => Constant::Float(value),
            Slot::Complex(imag) => Constant::Complex(imag),
            Slot::Str(run) => Constant::Str(PyStr {
                bytes: &self.bytes[range(run)],
            }),
            Slot::Bytes(run) => Constant::Bytes(&self.bytes[range(run)]),
        }
    }

    pub fn int(&mut self, value: u64) -> ConstId {
        self.add(Slot::Int(value))
    }

    /// Exact value of `digits` (ASCII digits valid in `radix`, no underscores or prefix).
    pub fn int_digits(&mut self, radix: u32, digits: &[u8]) -> ConstId {
        let digit = |byte: u8| {
            char::from(byte)
                .to_digit(radix)
                .expect("lexer passes only digits valid in the radix")
        };
        let mut small = 0u64;
        let mut rest = digits;
        while let Some((&byte, tail)) = rest.split_first() {
            match small
                .checked_mul(u64::from(radix))
                .and_then(|n| n.checked_add(u64::from(digit(byte))))
            {
                Some(next) => small = next,
                None => {
                    cold_path();
                    break;
                }
            }
            rest = tail;
        }
        if rest.is_empty() {
            return self.int(small);
        }
        // A literal past `u64::MAX`.
        cold_path();
        let start = self.limbs.len();
        self.limbs
            .extend_from_slice(&[small as u32, (small >> 32) as u32]);
        for &byte in rest {
            let mut carry = u64::from(digit(byte));
            for limb in &mut self.limbs[start..] {
                let value = u64::from(*limb) * u64::from(radix) + carry;
                *limb = value as u32;
                carry = value >> 32;
            }
            if carry != 0 {
                self.limbs.push(carry as u32);
            }
        }
        let run = Run {
            start: index_u32(start),
            len: index_u32(self.limbs.len() - start),
        };
        self.add(Slot::BigInt(run))
    }

    pub fn float(&mut self, value: f64) -> ConstId {
        self.add(Slot::Float(value))
    }

    pub fn complex(&mut self, imag: f64) -> ConstId {
        self.add(Slot::Complex(imag))
    }

    pub fn str(&mut self, text: PyStr<'_>) -> ConstId {
        let run = self.add_bytes(text.bytes);
        self.add(Slot::Str(run))
    }

    pub fn bytes(&mut self, value: &[u8]) -> ConstId {
        let run = self.add_bytes(value);
        self.add(Slot::Bytes(run))
    }

    fn add_bytes(&mut self, value: &[u8]) -> Run {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(value);
        Run {
            start: index_u32(start),
            len: index_u32(value.len()),
        }
    }

    fn add(&mut self, slot: Slot) -> ConstId {
        self.slots.push(slot);
        ConstId::from_index(self.slots.len() - 1)
    }
}

fn index_u32(value: usize) -> u32 {
    u32::try_from(value).expect("constant pool exceeds u32 indices")
}

const fn range(run: Run) -> Range<usize> {
    run.start as usize..(run.start + run.len) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimal(pool: &ConstPool, id: ConstId) -> String {
        match pool.get(id) {
            Constant::Int(value) => value.to_string(),
            other => panic!("not an int: {other:?}"),
        }
    }

    #[test]
    fn int_digits_are_exact_in_every_radix() {
        let mut pool = ConstPool::new();
        let cases: [(u32, &str, &str); 9] = [
            (10, "0", "0"),
            (10, "18446744073709551615", "18446744073709551615"),
            (10, "18446744073709551616", "18446744073709551616"),
            (
                10,
                "123456789012345678901234567890",
                "123456789012345678901234567890",
            ),
            (
                16,
                "ffffffffffffffffffffffffffffffff",
                "340282366920938463463374607431768211455",
            ),
            (8, "777", "511"),
            (
                2,
                "11111111111111111111111111111111111111111111111111111111111111111",
                "36893488147419103231",
            ),
            (
                10,
                "1000000000000000000000000000",
                "1000000000000000000000000000",
            ),
            (16, "DeadBeef", "3735928559"),
        ];
        for (radix, digits, expected) in cases {
            let id = pool.int_digits(radix, digits.as_bytes());
            assert_eq!(decimal(&pool, id), expected, "{radix} {digits}");
        }
    }

    #[test]
    fn big_ints_start_at_two_to_the_64() {
        let mut pool = ConstPool::new();
        let max = pool.int_digits(10, b"18446744073709551615");
        assert_eq!(pool.get(max), Constant::Int(IntLiteral::Small(u64::MAX)));
        let big = pool.int_digits(10, b"18446744073709551616");
        assert_eq!(pool.get(big), Constant::Int(IntLiteral::Big(&[0, 0, 1])));
    }

    #[test]
    fn singletons_are_preseeded() {
        let pool = ConstPool::new();
        assert_eq!(pool.get(ConstId::NONE), Constant::None);
        assert_eq!(pool.get(ConstId::TRUE), Constant::Bool(true));
        assert_eq!(pool.get(ConstId::FALSE), Constant::Bool(false));
        assert_eq!(pool.get(ConstId::ELLIPSIS), Constant::Ellipsis);
    }

    #[test]
    fn strings_keep_lone_surrogates_apart() {
        let mut text = PyString::new();
        text.push('a');
        text.push_code_point(0xd83d);
        text.push_code_point(0xde00);
        text.push_code_point(0x1f600);
        text.push_code_point(0x7ff);
        text.push_str("é");
        let points: Vec<u32> = text.as_py_str().code_points().collect();
        assert_eq!(points, [0x61, 0xd83d, 0xde00, 0x1f600, 0x7ff, 0xe9]);
        assert_eq!(text.as_py_str().as_str(), None);

        let mut plain = PyString::new();
        plain.push_code_point(0x10ffff);
        plain.push_code_point(0);
        assert_eq!(plain.as_py_str().as_str(), Some("\u{10ffff}\0"));
        plain.clear();
        assert!(plain.as_py_str().is_empty());
    }

    #[test]
    #[should_panic(expected = "code point out of range")]
    fn code_points_above_unicode_are_rejected() {
        PyString::new().push_code_point(0x11_0000);
    }

    #[test]
    fn bytes_floats_and_complex_round_trip() {
        let mut pool = ConstPool::new();
        let bytes = pool.bytes(&[0, 0xff]);
        let neg_zero = pool.float(-0.0);
        let imag = pool.complex(2.5);
        let text = pool.str(PyStr::new(""));
        assert_eq!(pool.get(bytes), Constant::Bytes(&[0, 0xff]));
        let Constant::Float(value) = pool.get(neg_zero) else {
            panic!("float expected")
        };
        assert_eq!(value.to_bits(), (-0.0f64).to_bits());
        assert_eq!(pool.get(imag), Constant::Complex(2.5));
        assert_eq!(pool.get(text), Constant::Str(PyStr::new("")));
    }
}

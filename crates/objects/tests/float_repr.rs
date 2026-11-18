//! `repr(float)` against `CPython` 3.15.2 (ADR 0168): the shortest digits and the notation.
//!
//! [`SEQUENCE_CRC`] is the CRC-32 the oracle computes over `repr(x) + "\n"` for the same
//! sequence of 2,618,882 finite doubles (`zlib.crc32`): pseudo-random bit patterns, every
//! power of ten with three other mantissas and both neighbours, every binade boundary with
//! both neighbours and signs (subnormals and the largest double included), and integers,
//! halves and 1024ths. [`SPOTS`] are oracle strings at the notation boundaries.

use objects::float;

/// The oracle's CRC-32 of the sequence's `repr` lines.
const SEQUENCE_CRC: u32 = 0x6fbe3fbe;

/// The finite values in the sequence.
const SEQUENCE_COUNT: u64 = 2618882;

/// Bit patterns and the oracle's `repr`.
const SPOTS: &[(u64, &str)] = &[
    (0x0000000000000000, "0.0"),
    (0x8000000000000000, "-0.0"),
    (0x3ee4f8b588e368f1, "1e-05"),
    (0x3f1a36e2eb1c432d, "0.0001"),
    (0x3f202e4b6ce5dc68, "0.00012345"),
    (0x3f1a36e2eb1c432c, "9.999999999999999e-05"),
    (0x3f1a36d1bd105b06, "9.9999e-05"),
    (0x42dc12218377de66, "123456789012345.6"),
    (0x43118b54f22aeb00, "1234567890123456.0"),
    (0x4341c37937e07fff, "9999999999999998.0"),
    (0x430c6bf526340000, "1000000000000000.0"),
    (0x4341c37937e08000, "1e+16"),
    (0x4345eddb25e04800, "1.2345e+16"),
    (0x444b1ae4d6e2ef50, "1e+21"),
    (0x4480f0cf064dd592, "1e+22"),
    (0x44b52d02c7e14af6, "1e+23"),
    (0x0000000000000001, "5e-324"),
    (0x0010000000000000, "2.2250738585072014e-308"),
    (0x7fefffffffffffff, "1.7976931348623157e+308"),
    (0x3fb999999999999a, "0.1"),
    (0x3fd3333333333333, "0.3"),
    (0x3fd5555555555555, "0.3333333333333333"),
    (0x3fe5555555555555, "0.6666666666666666"),
    (0x3fd3333333333334, "0.30000000000000004"),
    (0x4059000000000000, "100.0"),
    (0x54b249ad2594c37d, "1e+100"),
    (0x3ee9e3fe580f5494, "1.23456e-05"),
    (0x4004000000000000, "2.5"),
    (0x4011666666666666, "4.35"),
    (0x419d6f3454000000, "123456789.0"),
    (0x7e41eb2d66005835, "1.5e+300"),
    (0x81b01297d23ab683, "-1.5e-300"),
    (0xc0506745803cd140, "-65.61361699999998"),
    (0x4045b5cb81733228, "43.42027300000001"),
    (0x3e7ad7f29abcaf48, "1e-07"),
    (0x3ff0000000000001, "1.0000000000000002"),
    (0x4340000000000000, "9007199254740992.0"),
    (0x3fe0000000000000, "0.5"),
    (0x3ddb7cdfd9d7bdbb, "1e-10"),
    (0x419d6f3454000000, "123456789.0"),
    (0x3f1a36e2eb1c432c, "9.999999999999999e-05"),
    (0x4341c37937e07fff, "9999999999999998.0"),
    (0x43e0000000000000, "9.223372036854776e+18"),
    (0xc3f0000000000000, "-1.8446744073709552e+19"),
    (0x400921fb54442d18, "3.141592653589793"),
    (0x2b43069b1f4e4a2a, "2.718281828459045e-100"),
    (0x44dfe185ca57c517, "6.02214076e+23"),
    (0x3c07a4da290c1653, "1.602176634e-19"),
];

/// A running CRC-32 (IEEE, reflected) and the number of values fed.
struct Digest {
    table: [u32; 256],
    crc: u32,
    count: u64,
}

impl Digest {
    fn new() -> Self {
        let mut table = [0_u32; 256];
        for (index, entry) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                value = if value & 1 == 0 {
                    value >> 1
                } else {
                    (value >> 1) ^ 0xedb8_8320
                };
            }
            *entry = value;
        }
        Self {
            table,
            crc: !0,
            count: 0,
        }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.crc = (self.crc >> 8) ^ self.table[((self.crc ^ u32::from(byte)) & 0xff) as usize];
        }
    }

    /// Feeds `repr(x)` and a newline when `x` is finite.
    fn feed(&mut self, x: f64) {
        if !x.is_finite() {
            return;
        }
        float::with_repr(x, |text| self.bytes(text.as_bytes()));
        self.bytes(b"\n");
        self.count += 1;
    }
}

#[test]
fn repr_matches_the_oracle_at_the_notation_boundaries() {
    for &(bits, expected) in SPOTS {
        let found = float::with_repr(f64::from_bits(bits), str::to_owned);
        assert_eq!(found, expected, "bits {bits:#018x}");
    }
    for (value, expected) in [
        (f64::NAN, "nan"),
        (f64::INFINITY, "inf"),
        (f64::NEG_INFINITY, "-inf"),
    ] {
        assert_eq!(float::with_repr(value, str::to_owned), expected);
    }
}

#[test]
fn repr_round_trips_and_matches_the_oracle_digest() {
    let mut digest = Digest::new();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut step = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state
    };
    for _ in 0..2_000_000 {
        let value = f64::from_bits(step());
        if value.is_finite() {
            let parsed: f64 = float::with_repr(value, |text| text.parse().expect("a float"));
            assert_eq!(
                parsed.to_bits(),
                value.to_bits(),
                "{value:e} does not round-trip"
            );
        }
        digest.feed(value);
    }
    for exponent in -324..=308 {
        for mantissa in ["1", "9.999999999999999", "1.5", "1.2345678901234567"] {
            let value: f64 = format!("{mantissa}e{exponent}").parse().expect("a float");
            for delta in [-1_i64, 0, 1] {
                digest.feed(f64::from_bits(value.to_bits().wrapping_add_signed(delta)));
            }
        }
    }
    for exponent in 0..2047_u64 {
        for delta in [-1_i64, 0, 1] {
            let bits = (exponent << 52).wrapping_add_signed(delta);
            digest.feed(f64::from_bits(bits));
            digest.feed(f64::from_bits(bits | 1 << 63));
        }
    }
    for _ in 0..200_000 {
        let n = step() >> 11;
        digest.feed(n as f64);
        digest.feed((n >> 20) as f64 + 0.5);
        digest.feed(-((n >> 30) as f64) / 1024.0);
    }
    assert_eq!(digest.count, SEQUENCE_COUNT);
    assert_eq!(
        !digest.crc, SEQUENCE_CRC,
        "repr differs from CPython's somewhere"
    );
}

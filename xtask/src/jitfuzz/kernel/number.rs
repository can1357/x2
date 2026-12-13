//! Numeric transitions. Only the final observation is narrowed to the register width.

use std::cmp::Ordering;

use super::{Family, Input, MASK};

/// Signed division, integer representation changes, and binary floating-point edge cases.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "signed-div",
        py: (
            "",
            r"n_a = (x - y) * 32768 + (z >> 16)
n_d = (z & 32767) + 1
if i >= pivot:
    n_d = -n_d
n_q = n_a // n_d
n_r = n_a % n_d
v = (n_q ^ (n_r << 15)) & 2147483647",
        ),
        // |a| < 2^46: rounding a nonintegral quotient cannot carry it across an integer.
        // JS remainder follows the dividend; Python's follows the divisor.
        ts: (
            "",
            r"const n_a = (x - y) * 32768 + (z >> 16);
const n_d = ((z & 32767) + 1) * (i < pivot ? 1 : -1);
const n_q = Math.floor(n_a / n_d);
let n_r = n_a % n_d;
if (n_r !== 0 && (n_r < 0) !== (n_d < 0)) n_r += n_d;
v = (n_q ^ (n_r << 15)) & 2147483647;",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               _| {
            let sign = if i < pivot { 1 } else { -1 };
            let a = sign * ((i64::from(x) - i64::from(y)) * 32768 + i64::from(z >> 16));
            let d = i64::from((z & 32767) + 1);
            let r = sign * a.rem_euclid(d);
            (a.div_euclid(d) ^ (r << 15)) as u32 & MASK
        },
    },
    Family {
        name: "int-edge",
        py: (
            "n_edge = 1 << 46",
            r"if i == pivot:
    n_edge = 1 << 63
n_side = n_edge + x - y
if (i + salt) & 1:
    n_side = -n_side
n_high = n_side >> (35 + (z & 15))
v = (n_high ^ n_side ^ (y if n_side < -n_edge else z)) & 2147483647",
        ),
        ts: (
            "let n_edge = 1n << 46n;",
            r"if (i === pivot) n_edge = 1n << 63n;
let n_side = n_edge + BigInt(x) - BigInt(y);
if ((i + salt) & 1) n_side = -n_side;
const n_high = n_side >> BigInt(35 + (z & 15));
v = Number((n_high ^ n_side ^ BigInt(n_side < -n_edge ? y : z)) & 2147483647n);",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               _| {
            let edge = 1_i128 << if i < pivot { 46 } else { 63 };
            let mut side = edge + i128::from(x) - i128::from(y);
            if (i + salt) & 1 != 0 {
                side = -side;
            }
            let high = side >> (35 + (z & 15));
            ((high ^ side) as u32 ^ if side < -edge { y } else { z }) & MASK
        },
    },
    Family {
        name: "bit-window",
        py: (
            r"n_bits = 0
n_mask = (1 << 155) - 1",
            r"n_bits = ((n_bits << 31) | x) & n_mask
n_at = (z ^ i) % 155
n_trim = n_bits & ~(y << n_at)
v = (n_trim >> n_at) & 2147483647",
        ),
        ts: (
            r"let n_bits = 0n;
const n_mask = (1n << 155n) - 1n;",
            r"n_bits = ((n_bits << 31n) | BigInt(x)) & n_mask;
const n_at = BigInt((z ^ i) % 155);
const n_trim = n_bits & ~(BigInt(y) << n_at);
v = Number((n_trim >> n_at) & 2147483647n);",
        ),
        eval: |Input { x, y, z, i, .. }, state| {
            // Five 31-bit words, newest at the bottom. A window crossing the top reads zeros.
            state[(i & 7) as usize] = x;
            let at = (z ^ i) % 155;
            let word = i.wrapping_sub(at / 31);
            let shift = at % 31;
            let low = state[(word & 7) as usize] >> shift;
            let high = if at < 124 {
                state[(word.wrapping_sub(1) & 7) as usize] << (31 - shift)
            } else {
                0
            };
            (low | high) & !y & MASK
        },
    },
    Family {
        name: "mod-product",
        py: (
            "n_mod = (1 << 65) - salt",
            r"n_lhs = ((x - y) << 30) + z
n_rhs = (z << 31) | x
n_rem = (n_lhs * n_rhs) % n_mod
v = (n_rem ^ (n_rem >> 31) ^ (n_rem >> 62)) & 2147483647",
        ),
        ts: (
            "const n_mod = (1n << 65n) - BigInt(salt);",
            r"const n_lhs = (BigInt(x - y) << 30n) + BigInt(z);
const n_rhs = (BigInt(z) << 31n) | BigInt(x);
let n_rem = (n_lhs * n_rhs) % n_mod;
if (n_rem < 0n) n_rem += n_mod;
v = Number((n_rem ^ (n_rem >> 31n) ^ (n_rem >> 62n)) & 2147483647n);",
        ),
        eval: |Input { x, y, z, salt, .. }, _| {
            let lhs = ((i128::from(x) - i128::from(y)) << 30) + i128::from(z);
            let rhs = (i128::from(z) << 31) | i128::from(x);
            let rem = (lhs * rhs).rem_euclid((1_i128 << 65) - i128::from(salt));
            (rem ^ (rem >> 31) ^ (rem >> 62)) as u32 & MASK
        },
    },
    Family {
        name: "ieee",
        py: (
            r#"import math as n_math
n_inf = float("inf")"#,
            r"n_mode = (i + salt) & 3
n_mag = (x & 255) + 1.0 if i < pivot else n_inf
n_val = (-n_mag if n_mode & 2 else n_mag) * (0.0 if n_mode & 1 else 1.0)
n_ref = (y & 255) - 128
n_flags = ((1 if n_val != n_val else 0) | (2 if abs(n_val) == n_inf else 0)
    | (4 if n_val == 0.0 else 0) | (8 if n_val == 0.0 and n_math.copysign(1.0, n_val) < 0 else 0)
    | (16 if n_val < n_ref else 0) | (32 if n_val >= n_ref else 0))
v = (n_flags << 24) ^ z",
        ),
        ts: (
            "",
            r"const n_mode = (i + salt) & 3;
const n_mag = i < pivot ? (x & 255) + 1 : Infinity;
const n_val = (n_mode & 2 ? -n_mag : n_mag) * (n_mode & 1 ? 0 : 1);
const n_ref = (y & 255) - 128;
const n_flags = (n_val !== n_val ? 1 : 0) | (Math.abs(n_val) === Infinity ? 2 : 0)
  | (n_val === 0 ? 4 : 0) | (Object.is(n_val, -0) ? 8 : 0)
  | (n_val < n_ref ? 16 : 0) | (n_val >= n_ref ? 32 : 0);
v = (n_flags << 24) ^ z;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               _| {
            let mode = (i + salt) & 3;
            let mag = if i < pivot {
                f64::from((x & 255) + 1)
            } else {
                f64::INFINITY
            };
            let val = (if mode & 2 == 0 { mag } else { -mag }) * f64::from(1 - (mode & 1));
            let reference = f64::from(y & 255) - 128.0;
            let flags = u32::from(val.is_nan())
                | (u32::from(val.is_infinite()) << 1)
                | (u32::from(val == 0.0) << 2)
                | (u32::from(val.to_bits() == (-0.0_f64).to_bits()) << 3)
                | (u32::from(val < reference) << 4)
                | (u32::from(val >= reference) << 5);
            (flags << 24) ^ z
        },
    },
    Family {
        name: "fraction",
        py: (
            "from math import floor as n_floor",
            r"n_frac = ((x & 65535) - (y & 65535)) / 4.0
n_scaled = n_frac * ((z & 255) + 0.5)
v = ((n_floor(n_scaled) * 257) ^ (round(n_scaled) * 17) ^ int(n_scaled)) & 2147483647",
        ),
        // Math.round chooses +infinity at ties. Subtract one only for an even lower neighbor.
        ts: (
            "",
            r"const n_frac = ((x & 65535) - (y & 65535)) / 4;
const n_scaled = n_frac * ((z & 255) + 0.5);
const n_down = Math.floor(n_scaled);
let n_near = Math.round(n_scaled);
if (n_scaled - n_down === 0.5 && (n_down & 1) === 0) n_near--;
v = ((n_down * 257) ^ (n_near * 17) ^ Math.trunc(n_scaled)) & 2147483647;",
        ),
        eval: |Input { x, y, z, .. }, _| {
            let eighths =
                (i64::from(x & 65535) - i64::from(y & 65535)) * i64::from(2 * (z & 255) + 1);
            let down = eighths.div_euclid(8);
            let near = (eighths + 3 + (down & 1)).div_euclid(8);
            ((down * 257) ^ (near * 17) ^ (eighths / 8)) as u32 & MASK
        },
    },
    Family {
        name: "precision",
        py: (
            "n_base = 1 << 53",
            r"if i == pivot:
    n_base = 1 << 64
n_exact = n_base + x - y
n_float = float(n_exact)
n_error = int(n_float) - n_exact
n_delta = ((z & 8191) - 4095) * 0.5
n_step = int((n_float + n_delta) - n_float)
n_cmp = x if n_float < n_exact else y if n_float > n_exact else z
v = ((n_error << 14) ^ n_step ^ n_cmp) & 2147483647",
        ),
        ts: (
            "let n_base = 1n << 53n;",
            r"if (i === pivot) n_base = 1n << 64n;
const n_exact = n_base + BigInt(x - y);
const n_float = Number(n_exact);
const n_error = Number(BigInt(n_float) - n_exact);
const n_delta = ((z & 8191) - 4095) * 0.5;
const n_step = (n_float + n_delta) - n_float;
const n_cmp = n_float < n_exact ? x : n_float > n_exact ? y : z;
v = ((n_error << 14) ^ n_step ^ n_cmp) & 2147483647;",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               _| {
            let base = 1_i128 << if i < pivot { 53 } else { 64 };
            let exact = base + i128::from(x) - i128::from(y);
            let float = exact as f64;
            let error = float as i128 - exact;
            let delta = (f64::from(z & 8191) - 4095.0) * 0.5;
            let step = ((float + delta) - float) as i32;
            // Compare against the original integer, not its rounded binary64 image.
            let cmp = match error.cmp(&0) {
                Ordering::Less => x,
                Ordering::Greater => y,
                Ordering::Equal => z,
            };
            (((error as u32) << 14) ^ step as u32 ^ cmp) & MASK
        },
    },
    Family {
        name: "float32",
        py: (
            r"from array import array as n_array
n_pair = n_array('f', [0.0, 0.0, 0.0])",
            r"n_k = (z ^ i) & 1
n_old = n_pair[n_k]
n_offset = ((x & 32767) + (int(n_old) & 255)) * 0.25
n_target = 8388608.0 + n_offset if i < pivot else -16777216.0 - n_offset
n_pair[n_k] = n_target
n_pair[2] = n_pair[n_k] - n_old
n_loss = int((n_target - n_old - n_pair[2]) * 4.0)
v = ((n_loss << 24) ^ int(n_pair[2]) ^ int(n_old * 17)) & 2147483647",
        ),
        ts: (
            "const n_pair = new Float32Array(2);",
            r"const n_k = (z ^ i) & 1;
const n_old = n_pair[n_k];
const n_offset = ((x & 32767) + (n_old & 255)) * 0.25;
const n_target = i < pivot ? 8388608 + n_offset : -16777216 - n_offset;
n_pair[n_k] = n_target;
const n_diff = Math.fround(n_pair[n_k] - n_old);
const n_loss = (n_target - n_old - n_diff) * 4;
v = ((n_loss << 24) ^ n_diff ^ (n_old * 17)) & 2147483647;",
        ),
        eval: |Input { x, z, i, pivot, .. }, state| {
            let slot = &mut state[((z ^ i) & 1) as usize];
            let old = *slot as i32;
            // Keep the unrounded target in quarter units. Both binary32 binades
            // have integral spacing, and the first cross-sign difference can round again.
            let offset = ((x & 32767) + (*slot & 255)) as i32;
            let quarters = if i < pivot {
                (1 << 25) + offset
            } else {
                -(1 << 26) - offset
            };
            let rounded = (quarters as f32 * 0.25) as i32;
            *slot = rounded as u32;
            let diff = (rounded - old) as f32 as i32;
            let loss = quarters - 4 * (old + diff);
            ((loss << 24) ^ diff ^ (old * 17)) as u32 & MASK
        },
    },
    Family {
        name: "subnormal",
        py: (
            r"from math import copysign as n_sign
n_unit = 1.0
n_carry = 0",
            r"if i == pivot:
    n_unit = 5e-324
n_ticks = ((x ^ n_carry) & 16383) | 1
if (i + salt) & 1:
    n_ticks = -n_ticks
if i == pivot:
    n_ticks = -1
n_half = n_ticks * n_unit * 0.5
n_saved = int(n_half * 2.0 / n_unit)
n_carry = (n_saved ^ y) & 16383
v = (n_carry << 16) ^ (32768 if n_sign(1.0, n_half) < 0 else 0) ^ (n_ticks - n_saved + 1) ^ z",
        ),
        ts: (
            "let n_unit = 1, n_carry = 0;",
            r"if (i === pivot) n_unit = Number.MIN_VALUE;
let n_ticks = ((x ^ n_carry) & 16383) | 1;
if ((i + salt) & 1) n_ticks = -n_ticks;
if (i === pivot) n_ticks = -1;
const n_half = n_ticks * n_unit * 0.5;
const n_saved = n_half * 2 / n_unit;
n_carry = (n_saved ^ y) & 16383;
v = (n_carry << 16) ^ (n_half < 0 || Object.is(n_half, -0) ? 32768 : 0) ^ (n_ticks - n_saved + 1) ^ z;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               state| {
            let mag = (((x ^ state[0]) & 16383) | 1) as i32;
            let ticks = if i == pivot {
                -1
            } else if (i + salt) & 1 != 0 {
                -mag
            } else {
                mag
            };
            // Half an odd number of minimum subnormals is a tie. Doubling the
            // even neighbor yields the nearest multiple of four, including -0.
            let saved = if i < pivot { ticks } else { (ticks + 2) & !3 };
            state[0] = (saved as u32 ^ y) & 16383;
            (state[0] << 16) ^ (u32::from(ticks < 0) << 15) ^ (ticks - saved + 1) as u32 ^ z
        },
    },
    Family {
        name: "decimal-cut",
        py: (
            r"n_scale = 10 ** 15
n_back = 0",
            r"if i == pivot:
    n_scale = 10 ** 35
n_digits = str(n_scale + x - y)
n_cut = 1 + ((z ^ n_back) & 7)
n_prefix = '-' if (i + salt) & 1 else '+'
n_rot = int(n_prefix + n_digits[-n_cut:] + n_digits[:-n_cut])
n_back = (n_rot ^ (n_rot >> 31) ^ (n_rot >> 62) ^ (n_rot >> 93)) & 2147483647
v = n_back ^ (len(n_digits) << 24)",
        ),
        ts: (
            r"let n_scale = 10n ** 15n;
let n_back = 0;",
            r"if (i === pivot) n_scale = 10n ** 35n;
const n_digits = (n_scale + BigInt(x - y)).toString();
const n_cut = 1 + ((z ^ n_back) & 7);
const n_prefix = (i + salt) & 1 ? '-' : '+';
const n_rot = BigInt(n_prefix + n_digits.slice(-n_cut) + n_digits.slice(0, -n_cut));
n_back = Number((n_rot ^ (n_rot >> 31n) ^ (n_rot >> 62n) ^ (n_rot >> 93n)) & 2147483647n);
v = n_back ^ (n_digits.length << 24);",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               state| {
            // Rotate arithmetically, retaining the width of a suffix starting with zeros.
            let power = if i < pivot { 15 } else { 35 };
            let n = 10_i128.pow(power) + i128::from(x) - i128::from(y);
            let digits = power + u32::from(x >= y);
            let cut = 1 + ((z ^ state[0]) & 7);
            let radix = 10_i128.pow(cut);
            let mut rot = (n % radix) * 10_i128.pow(digits - cut) + n / radix;
            if (i + salt) & 1 != 0 {
                rot = -rot;
            }
            state[0] = (rot ^ (rot >> 31) ^ (rot >> 62) ^ (rot >> 93)) as u32 & MASK;
            state[0] ^ (digits << 24)
        },
    },
    Family {
        name: "power-window",
        py: (
            r"n_exp = 2
n_prev = 0",
            r"if i == pivot:
    n_exp = 5
n_factor = ((x ^ n_prev) << 32) + y + 1
if z & 32:
    n_factor = -n_factor
n_width = 62 + (z & 31)
n_signbit = 1 << (n_width - 1)
n_power = n_factor ** n_exp
n_signed = ((n_power + n_signbit) & (2 * n_signbit - 1)) - n_signbit
n_prev = (n_signed ^ (n_signed >> 31) ^ (n_signed >> 62)) & 2147483647
v = n_prev",
        ),
        ts: (
            r"let n_exp = 2n;
let n_prev = 0;",
            r"if (i === pivot) n_exp = 5n;
let n_factor = (BigInt(x ^ n_prev) << 32n) + BigInt(y) + 1n;
if (z & 32) n_factor = -n_factor;
const n_width = 62 + (z & 31);
const n_power = n_factor ** n_exp;
const n_signed = BigInt.asIntN(n_width, n_power);
n_prev = Number((n_signed ^ (n_signed >> 31n) ^ (n_signed >> 62n)) & 2147483647n);
v = n_prev;",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               state| {
            let mut factor = (i128::from(x ^ state[0]) << 32) + i128::from(y) + 1;
            if z & 32 != 0 {
                factor = -factor;
            }
            // Only the bottom 62..93 bits survive, even for the 315-bit fifth power.
            let power = factor.wrapping_pow(if i < pivot { 2 } else { 5 });
            let shift = 128 - (62 + (z & 31));
            let signed = (power << shift) >> shift;
            state[0] = (signed ^ (signed >> 31) ^ (signed >> 62)) as u32 & MASK;
            state[0]
        },
    },
    Family {
        name: "limb-div",
        py: (
            r"n_width = 63
n_last = 0",
            r"if i == pivot:
    n_width = 192
n_den = (1 << n_width) + ((z + 1) << 31) + salt
n_factor = ((n_last - x) << 31) + y
n_offset = ((i + salt) % 3 - 1) * (x + 1)
n_q, n_r = divmod(n_factor * n_den + n_offset, n_den)
n_last = (n_q ^ (n_q >> 31) ^ n_r ^ (n_r >> 31) ^ ((n_r >> n_width) * 65537)) & 2147483647
v = n_last",
        ),
        ts: (
            r"let n_width = 63n;
let n_last = 0;",
            r"if (i === pivot) n_width = 192n;
const n_den = (1n << n_width) + (BigInt(z + 1) << 31n) + BigInt(salt);
const n_factor = (BigInt(n_last - x) << 31n) + BigInt(y);
const n_offset = BigInt(((i + salt) % 3 - 1) * (x + 1));
const n_num = n_factor * n_den + n_offset;
let n_q = n_num / n_den, n_r = n_num % n_den;
if (n_r < 0n) {
  n_q -= 1n;
  n_r += n_den;
}
n_last = Number((n_q ^ (n_q >> 31n) ^ n_r ^ (n_r >> 31n) ^ ((n_r >> n_width) * 65537n)) & 2147483647n);
v = n_last;",
        ),
        eval: |Input {
                   x, y, z, i, salt, ..
               },
               state| {
            // A negative offset borrows exactly one divisor. Its leading bit
            // survives the borrow and lies above both observed low words.
            let factor = ((i64::from(state[0]) - i64::from(x)) << 31) + i64::from(y);
            let offset = (i64::from((i + salt) % 3) - 1) * (i64::from(x) + 1);
            let borrow = i64::from(offset < 0);
            let q = factor - borrow;
            let low = offset + borrow * (((i64::from(z) + 1) << 31) + i64::from(salt));
            state[0] = (q ^ (q >> 31) ^ low ^ (low >> 31) ^ (borrow * 65537)) as u32 & MASK;
            state[0]
        },
    },
];

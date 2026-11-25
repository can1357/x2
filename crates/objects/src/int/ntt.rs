//! Multiplication of large magnitudes by a three-prime number-theoretic transform.
//!
//! Every 64-bit limb is one coefficient. The cyclic convolution is computed modulo three
//! primes `c·3·2^k + 1` between 2^61 and 2^62, whose product exceeds every coefficient of a
//! product (below `len · 2^128`); Garner's method recovers the coefficients and carries them
//! into limbs. Supporting `3·2^k` beside `2^k` lengths (one radix-3 layer ahead of the
//! radix-2 ones) keeps padding below a third. Arithmetic is Montgomery (`R = 2^64`) with
//! lazy reduction: transform values stay in `[0, 2p)`, which `4p < 2^64` allows.

/// A prime modulus and its Montgomery constants.
#[derive(Clone, Copy)]
struct Modulus {
    p: u64,
    /// `p^-1 mod 2^64`.
    inv: u64,
    /// `R mod p`, the Montgomery form of 1.
    one: u64,
    /// `R² mod p`.
    r2: u64,
    /// A generator of the multiplicative group.
    generator: u64,
}

impl Modulus {
    const fn new(p: u64, generator: u64) -> Self {
        // Newton's iteration doubles the correct low bits of p^-1; p·p ≡ 1 (mod 8) for odd p.
        let mut inv = p;
        let mut step = 0;
        while step < 5 {
            inv = inv.wrapping_mul(2_u64.wrapping_sub(p.wrapping_mul(inv)));
            step += 1;
        }
        let one = ((1_u128 << 64) % p as u128) as u64;
        let r2 = ((one as u128 * one as u128) % p as u128) as u64;
        Self { p, inv, one, r2, generator }
    }

    /// The Montgomery product `x·y·R^-1` in `(0, 2p)`, for `x·y < p·2^64`.
    #[inline(always)]
    const fn mul(self, x: u64, y: u64) -> u64 {
        let t = x as u128 * y as u128;
        // `m·p` agrees with `t` in the low word, so `t - m·p` is `(hi - mp)·2^64` exactly.
        let m = (t as u64).wrapping_mul(self.inv);
        let mp = ((m as u128 * self.p as u128) >> 64) as u64;
        ((t >> 64) as u64).wrapping_sub(mp).wrapping_add(self.p)
    }

    /// `[0, 2p)` to `[0, p)`.
    #[inline(always)]
    const fn reduce(self, x: u64) -> u64 {
        if x >= self.p { x - self.p } else { x }
    }

    /// The fully reduced Montgomery product.
    #[inline(always)]
    const fn mul_reduced(self, x: u64, y: u64) -> u64 {
        self.reduce(self.mul(x, y))
    }

    /// Sum of reduced values.
    #[inline(always)]
    const fn add(self, x: u64, y: u64) -> u64 {
        self.reduce(x + y)
    }

    /// Difference of reduced values.
    #[inline(always)]
    const fn sub(self, x: u64, y: u64) -> u64 {
        if x >= y { x - y } else { x + self.p - y }
    }

    /// The Montgomery form `x·R mod p` of any word.
    const fn to_form(self, x: u64) -> u64 {
        self.mul_reduced(x, self.r2)
    }

    /// `base^exponent` of a reduced Montgomery form.
    const fn pow(self, mut base: u64, mut exponent: u64) -> u64 {
        let mut result = self.one;
        while exponent != 0 {
            if exponent & 1 != 0 {
                result = self.mul_reduced(result, base);
            }
            base = self.mul_reduced(base, base);
            exponent >>= 1;
        }
        result
    }

    /// The Montgomery form of a primitive `n`-th root of unity, `n` dividing `p - 1`.
    const fn root(self, n: usize) -> u64 {
        self.pow(self.to_form(self.generator), (self.p - 1) / n as u64)
    }
}

/// `23·3·2^55 + 1`, `59·3·2^54 + 1` and `167·3·2^53 + 1` with generators 5, 7 and 7.
const MODULI: [Modulus; 3] = [
    Modulus::new(0x2280_0000_0000_0001, 5),
    Modulus::new(0x2c40_0000_0000_0001, 7),
    Modulus::new(0x3ea0_0000_0000_0001, 7),
];

/// The largest power of two dividing every `p - 1`.
const TWO_ADICITY: u32 = 53;

/// The shortest supported length, `2^k` or `3·2^k`, holding `coefficients` values; the
/// radix-2 part is at least 2 long.
fn transform_len(coefficients: usize) -> usize {
    let power = coefficients.max(4).next_power_of_two();
    let three = 3 * (power / 4);
    if power >= 8 && three >= coefficients { three } else { power }
}

/// Twiddle factors of one transform length modulo one prime, in Montgomery form.
struct Plan {
    /// Length of the radix-2 transforms: the whole length, or a third of it after the radix-3
    /// layer.
    m: usize,
    /// `forward[len + j]`: twiddle `j` of the radix-2 layer with half-width `len`, the
    /// `j`th power of a primitive `2·len`-th root of unity.
    forward: Vec<u64>,
    /// The inverses of `forward`.
    backward: Vec<u64>,
    /// For `3·2^k` lengths `n`: `w^i` and `w^-i` (`i < 2m`) for a primitive `n`-th root `w`,
    /// and a primitive cube root of unity with its inverse.
    up: Vec<u64>,
    down: Vec<u64>,
    omega: u64,
    omega_inv: u64,
    /// `n^-1·R² mod p`: undoes the transform's scale and the pointwise products' `R^-1`.
    scale: u64,
}

impl Plan {
    fn new(q: Modulus, n: usize) -> Self {
        let radix3 = n % 3 == 0;
        let m = if radix3 { n / 3 } else { n };
        let w = q.root(n);
        // The top radix-2 layer twiddles by powers of a primitive m-th root; each lower layer
        // uses every other twiddle of the one above.
        let wm = if radix3 { q.pow(w, 3) } else { w };
        let mut forward = vec![0; m];
        powers(q, wm, &mut forward[m / 2..]);
        let mut len = m / 4;
        while len >= 1 {
            for j in 0..len {
                forward[len + j] = forward[2 * len + 2 * j];
            }
            len /= 2;
        }
        // ρ^-j = -ρ^(len - j) for a primitive 2·len-th root ρ.
        let mut backward = vec![0; m];
        let mut len = 1;
        while len < m {
            backward[len] = q.one;
            for j in 1..len {
                backward[len + j] = q.p - forward[2 * len - j];
            }
            len *= 2;
        }
        let (mut up, mut down, mut omega, mut omega_inv) = (Vec::new(), Vec::new(), 0, 0);
        if radix3 {
            up = vec![0; 2 * m];
            powers(q, w, &mut up);
            down = vec![0; 2 * m];
            powers(q, q.pow(w, n as u64 - 1), &mut down);
            omega = q.pow(w, m as u64);
            omega_inv = q.mul_reduced(omega, omega);
        }
        // n divides p-1, so -((p-1)/n) is its inverse modulo p.
        let n_inv = q.p - (q.p - 1) / n as u64;
        let scale = q.to_form(q.to_form(n_inv));
        Self { m, forward, backward, up, down, omega, omega_inv, scale }
    }
}

/// `out[i] = root^i` in reduced Montgomery form. Each block of entries is the previous ones
/// times a single power, so the products are independent of each other.
fn powers(q: Modulus, root: u64, out: &mut [u64]) {
    let Some(first) = out.first_mut() else { return };
    *first = q.one;
    let mut filled = 1;
    let mut step = root;
    while filled < out.len() {
        let count = filled.min(out.len() - filled);
        let (done, rest) = out.split_at_mut(filled);
        for (dest, &x) in rest[..count].iter_mut().zip(&done[..count]) {
            *dest = q.mul_reduced(x, step);
        }
        step = q.mul_reduced(step, step);
        filled += count;
    }
}

/// Reduces limbs into `[0, 2p)` coefficients (`p > 2^61`, so a word is below `8p`) and
/// zero-pads the rest.
fn load(q: Modulus, source: &[u64], dest: &mut [u64]) {
    let (p2, p4) = (2 * q.p, 4 * q.p);
    for (dest, &word) in dest.iter_mut().zip(source) {
        let word = if word >= p4 { word - p4 } else { word };
        *dest = if word >= p2 { word - p2 } else { word };
    }
    dest[source.len()..].fill(0);
}

/// The pair `(x+y, x-y)` modulo `p2 = 2p`, all inputs and outputs below `p2`.
#[inline(always)]
const fn butterfly(x: u64, y: u64, p2: u64) -> (u64, u64) {
    let sum = x + y;
    let diff = x + p2 - y;
    (if sum >= p2 { sum - p2 } else { sum }, if diff >= p2 { diff - p2 } else { diff })
}

/// Decimation in frequency: natural-order values in `[0, 2p)` become their transform in
/// `[0, 2p)`, each radix-2 block in bit-reversed order.
fn forward(q: Modulus, plan: &Plan, a: &mut [u64]) {
    let m = plan.m;
    if a.len() != m {
        radix3_forward(q, plan, a);
    }
    let p2 = 2 * q.p;
    let mut len = m / 2;
    while len > 2 {
        let twiddles = &plan.forward[len..2 * len];
        for block in a.chunks_exact_mut(2 * len) {
            let (low, high) = block.split_at_mut(len);
            for ((x, y), &w) in low.iter_mut().zip(high.iter_mut()).zip(twiddles) {
                let (u, v) = (*x, *y);
                let sum = u + v;
                *x = if sum >= p2 { sum - p2 } else { sum };
                *y = q.mul(u + p2 - v, w);
            }
        }
        len /= 2;
    }
    // Fuse the last two layers in registers. Of their four twiddles only the
    // quarter-turn on the odd difference is not one.
    if m >= 4 {
        let w = plan.forward[3];
        for v in a.as_chunks_mut::<4>().0 {
            let (s0, d0) = butterfly(v[0], v[2], p2);
            let (s1, d1) = butterfly(v[1], v[3], p2);
            (v[0], v[1]) = butterfly(s0, s1, p2);
            (v[2], v[3]) = butterfly(d0, q.mul(d1, w), p2);
        }
    } else {
        for [x, y] in a.as_chunks_mut::<2>().0 {
            (*x, *y) = butterfly(*x, *y, p2);
        }
    }
}

/// Decimation in time with inverse twiddles, undoing [`forward`] up to the factor `n`:
/// values in `[0, 2p)` in transform order come back in natural order.
fn inverse(q: Modulus, plan: &Plan, a: &mut [u64]) {
    let m = plan.m;
    let p2 = 2 * q.p;
    if m >= 4 {
        let w = plan.backward[3];
        for v in a.as_chunks_mut::<4>().0 {
            let (s0, d0) = butterfly(v[0], v[1], p2);
            let (s1, d1) = butterfly(v[2], v[3], p2);
            (v[0], v[2]) = butterfly(s0, s1, p2);
            (v[1], v[3]) = butterfly(d0, q.mul(d1, w), p2);
        }
    } else {
        for [x, y] in a.as_chunks_mut::<2>().0 {
            (*x, *y) = butterfly(*x, *y, p2);
        }
    }
    let mut len = 4;
    while len < m {
        let twiddles = &plan.backward[len..2 * len];
        for block in a.chunks_exact_mut(2 * len) {
            let (low, high) = block.split_at_mut(len);
            for ((x, y), &w) in low.iter_mut().zip(high.iter_mut()).zip(twiddles) {
                let u = *x;
                let t = q.mul(*y, w);
                let sum = u + t;
                *x = if sum >= p2 { sum - p2 } else { sum };
                let difference = u + p2 - t;
                *y = if difference >= p2 { difference - p2 } else { difference };
            }
        }
        len *= 2;
    }
    if a.len() != m {
        radix3_inverse(q, plan, a);
    }
}

/// The radix-3 layer of a `3m` transform: for each `j < m`, the three-point transform of
/// `a[j], a[j + m], a[j + 2m]` (with `ω` a primitive cube root, `y1 = a0 + ω·a1 + ω²·a2 =
/// (a0 - a2) + ω(a1 - a2)` and `y2 = (a0 - a1) - ω(a1 - a2)`), twiddled by `w^(j·r)` for
/// output `r`. The three thirds then transform independently.
fn radix3_forward(q: Modulus, plan: &Plan, a: &mut [u64]) {
    let m = plan.m;
    let (first, rest) = a.split_at_mut(m);
    let (second, third) = rest.split_at_mut(m);
    let thirds = first.iter_mut().zip(second.iter_mut()).zip(third.iter_mut());
    for (j, ((x, y), z)) in thirds.enumerate() {
        let (a0, a1, a2) = (q.reduce(*x), q.reduce(*y), q.reduce(*z));
        let d = q.mul_reduced(q.sub(a1, a2), plan.omega);
        *x = q.add(a0, q.add(a1, a2));
        *y = q.mul(q.add(q.sub(a0, a2), d), plan.up[j]);
        *z = q.mul(q.sub(q.sub(a0, a1), d), plan.up[2 * j]);
    }
}

/// Inverts [`radix3_forward`] up to the factor 3: untwiddle by `w^-(j·r)`, then the
/// three-point transform with `ω^-1`.
fn radix3_inverse(q: Modulus, plan: &Plan, a: &mut [u64]) {
    let m = plan.m;
    let (first, rest) = a.split_at_mut(m);
    let (second, third) = rest.split_at_mut(m);
    let thirds = first.iter_mut().zip(second.iter_mut()).zip(third.iter_mut());
    for (j, ((x, y), z)) in thirds.enumerate() {
        let d0 = q.reduce(*x);
        let d1 = q.mul_reduced(*y, plan.down[j]);
        let d2 = q.mul_reduced(*z, plan.down[2 * j]);
        let e = q.mul_reduced(q.sub(d1, d2), plan.omega_inv);
        *x = q.add(d0, q.add(d1, d2));
        *y = q.add(q.sub(d0, d2), e);
        *z = q.sub(q.sub(d0, d1), e);
    }
}

/// Writes `a·b`, or `a²` for `b = None`, into all `a.len() + b.len()` limbs of `out` (which
/// need not be zeroed). Operands are nonempty and may have high zero limbs.
pub(super) fn multiply(a: &[u64], b: Option<&[u64]>, out: &mut [u64]) {
    let coefficients = out.len() - 1;
    let n = transform_len(coefficients);
    debug_assert!(n <= 3 << TWO_ADICITY);
    let mut buffer = vec![0_u64; if b.is_some() { 4 * n } else { 3 * n }];
    let (residues, spare) = buffer.split_at_mut(3 * n);
    let mut scales = [0; 3];
    for ((&q, residue), scale) in MODULI.iter().zip(residues.chunks_exact_mut(n)).zip(&mut scales) {
        let plan = Plan::new(q, n);
        load(q, a, residue);
        forward(q, &plan, residue);
        if let Some(b) = b {
            load(q, b, spare);
            forward(q, &plan, spare);
            for (x, &y) in residue.iter_mut().zip(spare.iter()) {
                *x = q.mul(*x, y);
            }
        } else {
            for x in residue.iter_mut() {
                *x = q.mul(*x, *x);
            }
        }
        inverse(q, &plan, residue);
        *scale = plan.scale;
    }
    combine(residues, n, scales, coefficients, out);
}

/// Garner's reconstruction of each coefficient `x = v1 + v2·p1 + v3·p1·p2 < 2^192` from its
/// three residues, accumulated with carries into the limbs of `out`.
fn combine(residues: &[u64], n: usize, scales: [u64; 3], coefficients: usize, out: &mut [u64]) {
    let [q1, q2, q3] = MODULI;
    // Montgomery forms of p1^-1 mod p2, p1^-1 mod p3 and p2^-1 mod p3.
    let (c12, c13, c23) = const {
        let [q1, q2, q3] = MODULI;
        (q2.pow(q2.to_form(q1.p), q2.p - 2), q3.pow(q3.to_form(q1.p), q3.p - 2),
         q3.pow(q3.to_form(q2.p), q3.p - 2))
    };
    let p12 = u128::from(q1.p) * u128::from(q2.p);
    let (p12_low, p12_high) = (p12 as u64, (p12 >> 64) as u64);
    let (first, rest) = residues.split_at(n);
    let (second, third) = rest.split_at(n);
    // The accumulator's low two words and its third.
    let mut low = 0_u128;
    let mut high = 0_u64;
    let terms = coefficients.min(n);
    for (i, limb) in out.iter_mut().enumerate() {
        if i < terms {
            let r1 = q1.mul_reduced(first[i], scales[0]);
            let r2 = q2.mul_reduced(second[i], scales[1]);
            let r3 = q3.mul_reduced(third[i], scales[2]);
            // Each prime is below twice any other, so one subtraction reduces across them.
            let v1 = r1;
            let v2 = q2.mul_reduced(q2.sub(r2, q2.reduce(v1)), c12);
            let t = q3.mul_reduced(q3.sub(r3, q3.reduce(v1)), c13);
            let v3 = q3.mul_reduced(q3.sub(t, q3.reduce(v2)), c23);
            let partial = u128::from(v2) * u128::from(q1.p) + u128::from(v1);
            let product_low = u128::from(v3) * u128::from(p12_low);
            let product_high = u128::from(v3) * u128::from(p12_high);
            let (sum, carry_a) = partial.overflowing_add(product_low);
            let (sum, carry_b) = sum.overflowing_add(product_high << 64);
            let top = (product_high >> 64) as u64 + u64::from(carry_a) + u64::from(carry_b);
            let carry_c;
            (low, carry_c) = low.overflowing_add(sum);
            high += top + u64::from(carry_c);
        }
        *limb = low as u64;
        low = (low >> 64) | (u128::from(high) << 64);
        high = 0;
    }
    debug_assert!(low == 0 && high == 0, "the product overflows its limbs");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moduli_support_both_transform_families() {
        for q in MODULI {
            assert_eq!(q.p.wrapping_mul(q.inv), 1);
            assert!(q.p > 1 << 61 && q.p < 1 << 62);
            assert_eq!((q.p - 1) % (3 << TWO_ADICITY), 0);
            // The generator has full order: no maximal proper divisor of p - 1 kills it.
            let g = q.to_form(q.generator);
            let others = match q.p {
                0x2280_0000_0000_0001 => 23,
                0x2c40_0000_0000_0001 => 59,
                _ => 167,
            };
            for factor in [2, 3, others] {
                assert_ne!(q.pow(g, (q.p - 1) / factor), q.one, "{:#x}", q.p);
            }
        }
        for (coefficients, len) in [(1, 4), (4, 4), (5, 6), (6, 6), (7, 8), (13, 16), (24, 24), (25, 32), (1500, 1536), (1537, 2048)] {
            assert_eq!(transform_len(coefficients), len, "{coefficients}");
        }
    }

    #[test]
    fn transforms_invert_at_every_length_family() {
        for n in [4, 6, 8, 12, 16, 24, 48, 64, 96, 1024, 1536] {
            for q in MODULI {
                let plan = Plan::new(q, n);
                let original: Vec<u64> =
                    (0..n as u64).map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) % q.p).collect();
                let mut values = original.clone();
                forward(q, &plan, &mut values);
                // A Montgomery product with plain 1 leaves the R^-1 that the scale removes.
                for x in &mut values {
                    *x = q.mul(*x, 1);
                }
                inverse(q, &plan, &mut values);
                let back: Vec<u64> = values.iter().map(|&x| q.mul_reduced(x, plan.scale)).collect();
                assert_eq!(back, original, "length {n}, prime {:#x}", q.p);
            }
        }
    }
}

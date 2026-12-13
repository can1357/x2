//! Multiplication of large magnitudes by a three-prime number-theoretic transform.
//!
//! Every 64-bit limb is one coefficient. The cyclic convolution is computed modulo three
//! primes `c·3·2^k + 1` between 2^61 and 2^62, whose product exceeds every coefficient of a
//! product (below `len · 2^128`); Garner's method recovers the coefficients and carries them
//! into limbs. Supporting `3·2^k` beside `2^k` lengths (one radix-3 layer ahead of the
//! radix-2/radix-4 ones) keeps padding below a third. Forward and inverse butterflies use
//! Shoup precomputed twiddles with Harvey lazy reduction (`4p < 2^64` holds for all three
//! primes) and cached thread-local twiddle tables and scratch buffers.

use std::cell::Cell;

/// A precomputed multiplier `w` in `[0, p)` and its Shoup quotient `⌊w·2^64 / p⌋`.
#[derive(Clone, Copy)]
struct Twiddle {
    w: u64,
    bar: u64,
}

/// The three twiddles `(W_{4q}^j, W_{2q}^j, W_{4q}^{3j})` of one radix-4 butterfly lane.
#[derive(Clone, Copy)]
struct Radix4Twiddle {
    w1: Twiddle,
    w2: Twiddle,
    w3: Twiddle,
}

/// A prime modulus, its Montgomery constants (for dynamic pointwise products and root
/// exponentiation) and its Möller–Granlund reciprocal (for fast Shoup twiddle setup).
#[derive(Clone, Copy)]
struct Modulus {
    p: u64,
    /// `p^-1 mod 2^64`.
    inv: u64,
    /// `R mod p`, the Montgomery form of 1.
    one: u64,
    /// `R² mod p`.
    r2: u64,
    /// `p.leading_zeros()`, `d = p << shift`, and `⌊(2^128 - 1) / d⌋ - 2^64`.
    shift: u32,
    d: u64,
    recip: u64,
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
        let shift = p.leading_zeros();
        let d = p << shift;
        let recip = (u128::MAX / d as u128) as u64;
        Self { p, inv, one, r2, shift, d, recip, generator }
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

    /// `[0, 4p)` to `[0, 2p)`.
    #[inline(always)]
    const fn reduce2(self, x: u64) -> u64 {
        let p2 = 2 * self.p;
        if x >= p2 { x - p2 } else { x }
    }

    /// The fully reduced Montgomery product.
    #[inline(always)]
    const fn mul_reduced(self, x: u64, y: u64) -> u64 {
        self.reduce(self.mul(x, y))
    }

    /// The Montgomery form `x·R mod p` of any word.
    const fn to_form(self, x: u64) -> u64 {
        self.mul_reduced(x, self.r2)
    }

    /// Leaves Montgomery form: `x·R^-1 mod p` in `[0, p)`.
    const fn from_form(self, x: u64) -> u64 {
        self.mul_reduced(x, 1)
    }

    /// Builds a Shoup twiddle for `w < p` using the precomputed reciprocal (no 128-bit divide).
    #[inline(always)]
    const fn twiddle(self, w: u64) -> Twiddle {
        let u1 = w << self.shift;
        let q = u1 as u128 * self.recip as u128 + ((u1 as u128) << 64);
        let mut q1 = ((q >> 64) as u64).wrapping_add(1);
        let mut r = 0_u64.wrapping_sub(q1.wrapping_mul(self.d));
        if r > q as u64 {
            q1 = q1.wrapping_sub(1);
            r = r.wrapping_add(self.d);
        }
        if r >= self.d {
            q1 += 1;
        }
        Twiddle { w, bar: q1 }
    }

    /// Shoup's modular product `x·t.w mod p` in `[0, 2p)` for any `x: u64` and `t.w < p`.
    #[inline(always)]
    const fn mul_precomp(self, x: u64, t: Twiddle) -> u64 {
        let q = ((x as u128 * t.bar as u128) >> 64) as u64;
        x.wrapping_mul(t.w).wrapping_sub(q.wrapping_mul(self.p))
    }

    /// Fully reduced Shoup product `x·t.w mod p` in `[0, p)`.
    #[inline(always)]
    const fn mul_precomp_reduced(self, x: u64, t: Twiddle) -> u64 {
        self.reduce(self.mul_precomp(x, t))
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

    /// Canonical plain primitive `n`-th root of unity in `[1, p)`, `n` dividing `p - 1`.
    const fn root_plain(self, n: usize) -> u64 {
        self.from_form(self.pow(self.to_form(self.generator), (self.p - 1) / n as u64))
    }
}

/// `23·3·2^55 + 1`, `59·3·2^54 + 1` and `167·3·2^53 + 1` with generators 5, 7 and 7.
/// Strictly ordered (`p0 < p1 < p2`), all below `2^62` (`4p < 2^64`).
const MODULI: [Modulus; 3] = [
    Modulus::new(0x2280_0000_0000_0001, 5),
    Modulus::new(0x2c40_0000_0000_0001, 7),
    Modulus::new(0x3ea0_0000_0000_0001, 7),
];

/// The largest power of two dividing every `p - 1`.
const TWO_ADICITY: u32 = 53;

/// Largest radix-2 sub-length whose radix-4/radix-2 twiddles stay cached per thread.
const MAX_CACHED_M: usize = 1 << 14;
/// Largest `log2(m)` whose radix-3 twiddles stay cached per thread (`n = 3·8192 = 24576`).
const MAX_CACHED_R3_LOG2: usize = 13;
/// Largest working buffer (`4 * n` words) retained in the thread-local cache (2 MiB).
const MAX_CACHED_BUF: usize = 1 << 18;

/// The shortest supported length, `2^k` or `3·2^k`, holding `coefficients` values; the
/// radix-2 part is at least 2 long.
fn transform_len(coefficients: usize) -> usize {
    let power = coefficients.max(4).next_power_of_two();
    let three = 3 * (power / 4);
    if power >= 8 && three >= coefficients { three } else { power }
}

/// Radix-3 layer twiddles for one length `3m`: `up[j] = (w^j, w^{2j})`, `down[j] = (w^-j, w^-2j)`.
struct Radix3Tables {
    up: Vec<(Twiddle, Twiddle)>,
    down: Vec<(Twiddle, Twiddle)>,
}

impl Radix3Tables {
    fn new(q: Modulus, m: usize) -> Self {
        let n = 3 * m;
        let w = q.root_plain(n);
        let w_inv = q.from_form(q.pow(q.to_form(w), n as u64 - 1));
        let up = radix3_pairs(q, w, m);
        let down = radix3_pairs(q, w_inv, m);
        Self { up, down }
    }
}

fn radix3_pairs(q: Modulus, root: u64, m: usize) -> Vec<(Twiddle, Twiddle)> {
    let w1 = q.twiddle(root);
    let w2 = q.twiddle(q.mul_precomp_reduced(root, w1));
    let mut out = Vec::with_capacity(m);
    let (mut cur1, mut cur2) = (1_u64, 1_u64);
    for _ in 0..m {
        out.push((q.twiddle(cur1), q.twiddle(cur2)));
        cur1 = q.mul_precomp_reduced(cur1, w1);
        cur2 = q.mul_precomp_reduced(cur2, w2);
    }
    out
}

/// Growing universal twiddle tables for one prime.
///
/// Every radix-4 stage has quarter-width `qw = 4, 16, 64, ...`, stored contiguously at offset
/// `(qw - 4) / 3`. Every odd-`log2(m)` top radix-2 stage has half-width `len = 4, 16, 64, ...`,
/// stored at the same offset `(len - 4) / 3`.
struct PrimeTables {
    q: Modulus,
    i_fwd: Twiddle,
    i_inv: Twiddle,
    omega: Twiddle,
    omega_inv: Twiddle,
    r4_max_qw: usize,
    r4_fwd: Vec<Radix4Twiddle>,
    r4_inv: Vec<Radix4Twiddle>,
    r2_max_len: usize,
    r2_fwd: Vec<Twiddle>,
    r2_inv: Vec<Twiddle>,
    r3: [Option<Radix3Tables>; MAX_CACHED_R3_LOG2 + 1],
}

impl PrimeTables {
    fn new(q: Modulus) -> Self {
        let i_root = q.root_plain(4);
        let i_inv_root = q.p - i_root;
        let omega_root = q.root_plain(3);
        let omega_t = q.twiddle(omega_root);
        let omega_inv_root = q.mul_precomp_reduced(omega_root, omega_t);
        Self {
            q,
            i_fwd: q.twiddle(i_root),
            i_inv: q.twiddle(i_inv_root),
            omega: omega_t,
            omega_inv: q.twiddle(omega_inv_root),
            r4_max_qw: 0,
            r4_fwd: Vec::new(),
            r4_inv: Vec::new(),
            r2_max_len: 0,
            r2_fwd: Vec::new(),
            r2_inv: Vec::new(),
            r3: [const { None }; MAX_CACHED_R3_LOG2 + 1],
        }
    }

    fn ensure_radix2_part(&mut self, m: usize) {
        let odd_top = m >= 8 && m.trailing_zeros() & 1 == 1;
        if odd_top {
            self.ensure_r2(m / 2);
        }
        let max_qw = if odd_top { m / 8 } else { m / 4 };
        if max_qw >= 4 {
            self.ensure_r4(max_qw);
        }
    }

    fn ensure_r4(&mut self, max_qw: usize) {
        let q = self.q;
        let mut qw = if self.r4_max_qw == 0 { 4 } else { self.r4_max_qw * 4 };
        while qw <= max_qw {
            let w = q.root_plain(4 * qw);
            let w_inv = q.from_form(q.pow(q.to_form(w), 4 * qw as u64 - 1));
            push_r4_stage(q, w, qw, &mut self.r4_fwd);
            push_r4_stage(q, w_inv, qw, &mut self.r4_inv);
            self.r4_max_qw = qw;
            qw *= 4;
        }
    }

    fn ensure_r2(&mut self, max_len: usize) {
        let q = self.q;
        let mut len = if self.r2_max_len == 0 { 4 } else { self.r2_max_len * 4 };
        while len <= max_len {
            let w = q.root_plain(2 * len);
            let w_inv = q.from_form(q.pow(q.to_form(w), 2 * len as u64 - 1));
            push_r2_stage(q, w, len, &mut self.r2_fwd);
            push_r2_stage(q, w_inv, len, &mut self.r2_inv);
            self.r2_max_len = len;
            len *= 4;
        }
    }

    #[inline(always)]
    fn r4_fwd(&self, qw: usize) -> &[Radix4Twiddle] {
        let off = (qw - 4) / 3;
        &self.r4_fwd[off..off + qw]
    }

    #[inline(always)]
    fn r4_inv(&self, qw: usize) -> &[Radix4Twiddle] {
        let off = (qw - 4) / 3;
        &self.r4_inv[off..off + qw]
    }

    #[inline(always)]
    fn r2_fwd(&self, len: usize) -> &[Twiddle] {
        let off = (len - 4) / 3;
        &self.r2_fwd[off..off + len]
    }

    #[inline(always)]
    fn r2_inv(&self, len: usize) -> &[Twiddle] {
        let off = (len - 4) / 3;
        &self.r2_inv[off..off + len]
    }
}

fn push_r4_stage(q: Modulus, root: u64, qw: usize, out: &mut Vec<Radix4Twiddle>) {
    let w1 = q.twiddle(root);
    let w2 = q.twiddle(q.mul_precomp_reduced(root, w1));
    let w3 = q.twiddle(q.mul_precomp_reduced(w2.w, w1));
    out.reserve(qw);
    let (mut cur1, mut cur2, mut cur3) = (1_u64, 1_u64, 1_u64);
    for _ in 0..qw {
        out.push(Radix4Twiddle {
            w1: q.twiddle(cur1),
            w2: q.twiddle(cur2),
            w3: q.twiddle(cur3),
        });
        cur1 = q.mul_precomp_reduced(cur1, w1);
        cur2 = q.mul_precomp_reduced(cur2, w2);
        cur3 = q.mul_precomp_reduced(cur3, w3);
    }
}

fn push_r2_stage(q: Modulus, root: u64, len: usize, out: &mut Vec<Twiddle>) {
    let step = q.twiddle(root);
    out.reserve(len);
    let mut cur = 1_u64;
    for _ in 0..len {
        out.push(q.twiddle(cur));
        cur = q.mul_precomp_reduced(cur, step);
    }
}

struct NttCache {
    primes: [PrimeTables; 3],
    buffer: Vec<u64>,
}

impl NttCache {
    fn new() -> Self {
        Self {
            primes: [
                PrimeTables::new(MODULI[0]),
                PrimeTables::new(MODULI[1]),
                PrimeTables::new(MODULI[2]),
            ],
            buffer: Vec::new(),
        }
    }
}

std::thread_local! {
    static NTT_CACHE: Cell<Option<Box<NttCache>>> = const { Cell::new(None) };
}

/// Reduces limbs into `[0, 2p)` coefficients (`p > 2^61`, so a word is below `8p`) and
/// zero-pads the rest.
fn load(q: Modulus, source: &[u64], dest: &mut [u64]) {
    let (p2, p4) = (2 * q.p, 4 * q.p);
    let n = source.len();
    let dst = &mut dest[..n];
    for i in 0..n {
        let word = source[i];
        let word = if word >= p4 { word - p4 } else { word };
        dst[i] = if word >= p2 { word - p2 } else { word };
    }
    dest[n..].fill(0);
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
fn forward(q: Modulus, tables: &PrimeTables, r3: Option<&Radix3Tables>, m: usize, a: &mut [u64]) {
    if let Some(r3) = r3 {
        radix3_forward(q, tables.omega, &r3.up, m, a);
    }
    let p2 = 2 * q.p;
    let mut len = m / 2;
    if m >= 8 && m.trailing_zeros() & 1 == 1 {
        let tw = tables.r2_fwd(len);
        let step = 2 * len;
        let mut base = 0;
        while base < a.len() {
            let (low, high) = a[base..base + step].split_at_mut(len);
            for j in 0..len {
                let u = low[j];
                let v = high[j];
                low[j] = q.reduce2(u + v);
                high[j] = q.mul_precomp(u + p2 - v, tw[j]);
            }
            base += step;
        }
        len /= 2;
    }
    let i_fwd = tables.i_fwd;
    while len >= 8 {
        let qw = len / 2;
        let step = 4 * qw;
        let tw = tables.r4_fwd(qw);
        let mut base = 0;
        while base < a.len() {
            let (ab, cd) = a[base..base + step].split_at_mut(2 * qw);
            let (a0, a1) = ab.split_at_mut(qw);
            let (a2, a3) = cd.split_at_mut(qw);
            for j in 0..qw {
                let x0 = a0[j];
                let x1 = a1[j];
                let x2 = a2[j];
                let x3 = a3[j];
                let s0 = q.reduce2(x0 + x2);
                let d0 = q.reduce2(x0 + p2 - x2);
                let s1 = q.reduce2(x1 + x3);
                let d1 = q.mul_precomp(x1 + p2 - x3, i_fwd);
                let t = tw[j];
                a0[j] = q.reduce2(s0 + s1);
                a1[j] = q.mul_precomp(s0 + p2 - s1, t.w2);
                a2[j] = q.mul_precomp(d0 + d1, t.w1);
                a3[j] = q.mul_precomp(d0 + p2 - d1, t.w3);
            }
            base += step;
        }
        len /= 4;
    }
    // Fuse the last two layers in registers.
    if m >= 4 {
        for v in a.as_chunks_mut::<4>().0 {
            let s0 = q.reduce2(v[0] + v[2]);
            let d0 = q.reduce2(v[0] + p2 - v[2]);
            let s1 = q.reduce2(v[1] + v[3]);
            let d1 = q.mul_precomp(v[1] + p2 - v[3], i_fwd);
            (v[0], v[1]) = butterfly(s0, s1, p2);
            (v[2], v[3]) = butterfly(d0, d1, p2);
        }
    } else {
        for [x, y] in a.as_chunks_mut::<2>().0 {
            (*x, *y) = butterfly(*x, *y, p2);
        }
    }
}

/// Decimation in time with inverse twiddles, undoing [`forward`] up to the factor `n`:
/// values in `[0, 2p)` in transform order come back in natural order in `[0, 4p)`.
fn inverse(q: Modulus, tables: &PrimeTables, r3: Option<&Radix3Tables>, m: usize, a: &mut [u64]) {
    let p2 = 2 * q.p;
    let i_inv = tables.i_inv;
    if m >= 4 {
        for v in a.as_chunks_mut::<4>().0 {
            let (s0, d0) = butterfly(v[0], v[1], p2);
            let s1 = q.reduce2(v[2] + v[3]);
            let d1 = q.mul_precomp(v[2] + p2 - v[3], i_inv);
            v[0] = s0 + s1;
            v[2] = s0 + p2 - s1;
            v[1] = d0 + d1;
            v[3] = d0 + p2 - d1;
        }
    } else {
        for [x, y] in a.as_chunks_mut::<2>().0 {
            let (u, v) = (*x, *y);
            *x = u + v;
            *y = u + p2 - v;
        }
    }
    let mut qw = 4;
    while 4 * qw <= m {
        let step = 4 * qw;
        let tw = tables.r4_inv(qw);
        let mut base = 0;
        while base < a.len() {
            let (ab, cd) = a[base..base + step].split_at_mut(2 * qw);
            let (a0, a1) = ab.split_at_mut(qw);
            let (a2, a3) = cd.split_at_mut(qw);
            for j in 0..qw {
                let t = tw[j];
                let y0 = q.reduce2(a0[j]);
                let y1 = q.mul_precomp(a1[j], t.w2);
                let y2 = q.mul_precomp(a2[j], t.w1);
                let y3 = q.mul_precomp(a3[j], t.w3);
                let t0 = q.reduce2(y0 + y1);
                let t1 = q.reduce2(y0 + p2 - y1);
                let t2 = q.reduce2(y2 + y3);
                let t3 = q.mul_precomp(y2 + p2 - y3, i_inv);
                a0[j] = t0 + t2;
                a2[j] = t0 + p2 - t2;
                a1[j] = t1 + t3;
                a3[j] = t1 + p2 - t3;
            }
            base += step;
        }
        qw *= 4;
    }
    if qw < m {
        let len = qw;
        debug_assert_eq!(2 * len, m);
        let tw = tables.r2_inv(len);
        let step = 2 * len;
        let mut base = 0;
        while base < a.len() {
            let (low, high) = a[base..base + step].split_at_mut(len);
            for j in 0..len {
                let u = q.reduce2(low[j]);
                let t = q.mul_precomp(high[j], tw[j]);
                low[j] = u + t;
                high[j] = u + p2 - t;
            }
            base += step;
        }
    }
    if let Some(r3) = r3 {
        radix3_inverse(q, tables.omega_inv, &r3.down, m, a);
    }
}

/// The radix-3 layer of a `3m` transform: for each `j < m`, the three-point transform of
/// `a[j], a[j + m], a[j + 2m]` (with `ω` a primitive cube root, `y1 = (a0 - a2) + ω(a1 - a2)`
/// and `y2 = (a0 - a1) - ω(a1 - a2)`), twiddled by `w^(j·r)` for output `r`.
fn radix3_forward(q: Modulus, omega: Twiddle, up: &[(Twiddle, Twiddle)], m: usize, a: &mut [u64]) {
    let p2 = 2 * q.p;
    let (first, rest) = a.split_at_mut(m);
    let (second, third) = rest.split_at_mut(m);
    let (first, second, third, up) = (&mut first[..m], &mut second[..m], &mut third[..m], &up[..m]);
    for j in 0..m {
        let (a0, a1, a2) = (first[j], second[j], third[j]);
        let (w1, w2) = up[j];
        let s12 = q.reduce2(a1 + a2);
        let d = q.mul_precomp(a1 + p2 - a2, omega);
        let u1 = q.reduce2(a0 + p2 - a2);
        let u2 = q.reduce2(a0 + p2 - a1);
        first[j] = q.reduce2(a0 + s12);
        second[j] = q.mul_precomp(u1 + d, w1);
        third[j] = q.mul_precomp(u2 + p2 - d, w2);
    }
}

/// Inverts [`radix3_forward`] up to the factor 3: untwiddle by `w^-(j·r)`, then the
/// three-point transform with `ω^-1`. Inputs and outputs are in `[0, 4p)`.
fn radix3_inverse(
    q: Modulus,
    omega_inv: Twiddle,
    down: &[(Twiddle, Twiddle)],
    m: usize,
    a: &mut [u64],
) {
    let p2 = 2 * q.p;
    let (first, rest) = a.split_at_mut(m);
    let (second, third) = rest.split_at_mut(m);
    let (first, second, third, down) =
        (&mut first[..m], &mut second[..m], &mut third[..m], &down[..m]);
    for j in 0..m {
        let (w1, w2) = down[j];
        let d0 = q.reduce2(first[j]);
        let d1 = q.mul_precomp(second[j], w1);
        let d2 = q.mul_precomp(third[j], w2);
        let e = q.mul_precomp(d1 + p2 - d2, omega_inv);
        let s12 = q.reduce2(d1 + d2);
        let u1 = q.reduce2(d0 + p2 - d2);
        let u2 = q.reduce2(d0 + p2 - d1);
        first[j] = d0 + s12;
        second[j] = u1 + e;
        third[j] = u2 + p2 - e;
    }
}

/// Writes `a·b`, or `a²` for `b = None`, into all `a.len() + b.len()` limbs of `out` (which
/// need not be zeroed). Operands are nonempty and may have high zero limbs.
pub(super) fn multiply(a: &[u64], b: Option<&[u64]>, out: &mut [u64]) {
    let coefficients = out.len() - 1;
    let n = transform_len(coefficients);
    debug_assert!(n <= 3 << TWO_ADICITY);
    let radix3 = n.is_multiple_of(3);
    let m = if radix3 { n / 3 } else { n };
    let buf_len = if b.is_some() { 4 * n } else { 3 * n };

    let mut cache = NTT_CACHE.with(Cell::take).unwrap_or_else(|| Box::new(NttCache::new()));
    let NttCache { primes, buffer } = &mut *cache;
    if buffer.len() < buf_len {
        buffer.resize(buf_len, 0);
    }
    let (residues, spare) = buffer[..buf_len].split_at_mut(3 * n);
    let mut scales = [Twiddle { w: 0, bar: 0 }; 3];
    for (idx, (&q, residue)) in MODULI.iter().zip(residues.chunks_exact_mut(n)).enumerate() {
        let mut temp_tables = None;
        let tables: &PrimeTables = if m <= MAX_CACHED_M {
            let t = &mut primes[idx];
            t.ensure_radix2_part(m);
            if radix3 {
                let k = m.trailing_zeros() as usize;
                if k <= MAX_CACHED_R3_LOG2 {
                    t.r3[k].get_or_insert_with(|| Radix3Tables::new(q, m));
                }
            }
            &*t
        } else {
            let mut t = PrimeTables::new(q);
            t.ensure_radix2_part(m);
            &*temp_tables.insert(t)
        };
        let mut temp_r3 = None;
        let r3: Option<&Radix3Tables> = if radix3 {
            let k = m.trailing_zeros() as usize;
            if m <= MAX_CACHED_M && k <= MAX_CACHED_R3_LOG2 {
                tables.r3[k].as_ref()
            } else {
                Some(&*temp_r3.insert(Radix3Tables::new(q, m)))
            }
        } else {
            None
        };

        load(q, a, residue);
        forward(q, tables, r3, m, residue);
        if let Some(b) = b {
            load(q, b, spare);
            forward(q, tables, r3, m, spare);
            for i in 0..n {
                residue[i] = q.mul(residue[i], spare[i]);
            }
        } else {
            for x in &mut *residue {
                *x = q.mul(*x, *x);
            }
        }
        inverse(q, tables, r3, m, residue);
        // `n` divides `p - 1`, so `p - (p - 1) / n ≡ n^-1 (mod p)`. The pointwise Montgomery
        // multiply introduced one `R^-1`, which `to_form(n_inv) = n^-1·R mod p` cancels.
        let n_inv = q.p - (q.p - 1) / n as u64;
        scales[idx] = q.twiddle(q.to_form(n_inv));
    }
    combine(residues, n, scales, coefficients, out);

    if cache.buffer.capacity() > MAX_CACHED_BUF {
        cache.buffer = Vec::new();
    }
    NTT_CACHE.with(|slot| slot.set(Some(cache)));
}

/// Garner's reconstruction of each coefficient `x = v1 + v2·p1 + v3·p1·p2 < 2^192` from its
/// three residues, accumulated with carries into the limbs of `out`.
fn combine(
    residues: &[u64],
    n: usize,
    scales: [Twiddle; 3],
    coefficients: usize,
    out: &mut [u64],
) {
    let [q1, q2, q3] = MODULI;
    // Plain Shoup twiddles for `p1^-1 mod p2`, `p1^-1 mod p3` and `p2^-1 mod p3`.
    let (c12, c13, c23) = const {
        let [q1, q2, q3] = MODULI;
        let inv12 = q2.from_form(q2.pow(q2.to_form(q1.p), q2.p - 2));
        let inv13 = q3.from_form(q3.pow(q3.to_form(q1.p), q3.p - 2));
        let inv23 = q3.from_form(q3.pow(q3.to_form(q2.p), q3.p - 2));
        (q2.twiddle(inv12), q3.twiddle(inv13), q3.twiddle(inv23))
    };
    let p12 = u128::from(q1.p) * u128::from(q2.p);
    let (p12_low, p12_high) = (p12 as u64, (p12 >> 64) as u64);
    let (first, rest) = residues.split_at(n);
    let (second, third) = rest.split_at(n);
    // The accumulator's low two words and its third.
    let mut low = 0_u128;
    let mut high = 0_u64;
    let terms = coefficients.min(n);
    let (first, second, third) = (&first[..terms], &second[..terms], &third[..terms]);
    for i in 0..terms {
        // `p1 < p2 < p3`, so `v1 < p1 < p2 < p3` and `v2 < p2 < p3`.
        // Adding `p` avoids underflow while staying below `3p < 2^64` for `mul_precomp`.
        let v1 = q1.mul_precomp_reduced(first[i], scales[0]);
        let r2 = q2.mul_precomp(second[i], scales[1]);
        let v2 = q2.mul_precomp_reduced(r2 + q2.p - v1, c12);
        let r3 = q3.mul_precomp(third[i], scales[2]);
        let t = q3.mul_precomp(r3 + q3.p - v1, c13);
        let v3 = q3.mul_precomp_reduced(t + q3.p - v2, c23);

        let partial = u128::from(v2) * u128::from(q1.p) + u128::from(v1);
        let product_low = u128::from(v3) * u128::from(p12_low);
        let product_high = u128::from(v3) * u128::from(p12_high);
        let (sum, carry_a) = partial.overflowing_add(product_low);
        let (sum, carry_b) = sum.overflowing_add(product_high << 64);
        let top = (product_high >> 64) as u64 + u64::from(carry_a) + u64::from(carry_b);
        let carry_c;
        (low, carry_c) = low.overflowing_add(sum);
        high += top + u64::from(carry_c);

        out[i] = low as u64;
        low = (low >> 64) | (u128::from(high) << 64);
        high = 0;
    }
    for limb in &mut out[terms..] {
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
            for sample in [0, 1, 2, q.p / 2, q.p - 1] {
                assert_eq!(q.twiddle(sample).bar, (((sample as u128) << 64) / q.p as u128) as u64);
            }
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
        assert!(MODULI[0].p < MODULI[1].p && MODULI[1].p < MODULI[2].p);
        for (coefficients, len) in [(1, 4), (4, 4), (5, 6), (6, 6), (7, 8), (13, 16), (24, 24), (25, 32), (1500, 1536), (1537, 2048)] {
            assert_eq!(transform_len(coefficients), len, "{coefficients}");
        }
    }

    #[test]
    fn transforms_invert_at_every_length_family() {
        for n in [4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 1024, 1536, 2048, 3072] {
            let radix3 = n.is_multiple_of(3);
            let m = if radix3 { n / 3 } else { n };
            for q in MODULI {
                let mut tables = PrimeTables::new(q);
                tables.ensure_radix2_part(m);
                let r3 = radix3.then(|| Radix3Tables::new(q, m));
                let original: Vec<u64> =
                    (0..n as u64).map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) % q.p).collect();
                let mut values = original.clone();
                forward(q, &tables, r3.as_ref(), m, &mut values);
                // A Montgomery product with plain 1 leaves the R^-1 that `scale` removes.
                for x in &mut values {
                    *x = q.mul(*x, 1);
                }
                inverse(q, &tables, r3.as_ref(), m, &mut values);
                let n_inv = q.p - (q.p - 1) / n as u64;
                let scale = q.twiddle(q.to_form(n_inv));
                let back: Vec<u64> =
                    values.iter().map(|&x| q.mul_precomp_reduced(x, scale)).collect();
                assert_eq!(back, original, "length {n}, prime {:#x}", q.p);
            }
        }
    }
}

//! Digests OpenSSL provides beyond the shared engines: RIPEMD-160, SM3 and SHA-512/t.
//!
//! Each was checked against the reference implementation of the pinned CPython build.

/// Feeds whole `N`-byte blocks of `input` to `compress`, buffering the remainder.
fn absorb<const N: usize>(
    buffer: &mut [u8; N],
    used: &mut usize,
    total: &mut u128,
    mut input: &[u8],
    compress: &mut impl FnMut(&[u8; N]),
) {
    *total += input.len() as u128;
    if *used > 0 {
        let take = (N - *used).min(input.len());
        buffer[*used..*used + take].copy_from_slice(&input[..take]);
        *used += take;
        input = &input[take..];
        if *used < N {
            return;
        }
        compress(&*buffer);
        *used = 0;
    }
    let (blocks, rest) = input.as_chunks::<N>();
    for block in blocks {
        compress(block);
    }
    buffer[..rest.len()].copy_from_slice(rest);
    *used = rest.len();
}

/// Merkle-Damgard padding: `0x80`, zeros, then the bit length in `length_bytes` bytes.
fn pad<const N: usize>(
    buffer: &[u8; N],
    used: usize,
    total: u128,
    length_bytes: usize,
    big_endian: bool,
    compress: &mut impl FnMut(&[u8; N]),
) {
    let mut block = *buffer;
    block[used] = 0x80;
    block[used + 1..].fill(0);
    if used + 1 > N - length_bytes {
        compress(&block);
        block = [0; N];
    }
    let bits = total.wrapping_mul(8);
    let tail = &mut block[N - length_bytes..];
    if big_endian {
        tail.copy_from_slice(&bits.to_be_bytes()[16 - length_bytes..]);
    } else {
        tail.copy_from_slice(&bits.to_le_bytes()[..length_bytes]);
    }
    compress(&block);
}

const RIPEMD_LEFT_WORD: [usize; 80] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 7, 4, 13, 1, 10, 6, 15, 3, 12, 0, 9, 5,
    2, 14, 11, 8, 3, 10, 14, 4, 9, 15, 8, 1, 2, 7, 0, 6, 13, 11, 5, 12, 1, 9, 11, 10, 0, 8, 12, 4,
    13, 3, 7, 15, 14, 5, 6, 2, 4, 0, 5, 9, 7, 12, 2, 10, 14, 1, 3, 8, 11, 6, 15, 13,
];
const RIPEMD_RIGHT_WORD: [usize; 80] = [
    5, 14, 7, 0, 9, 2, 11, 4, 13, 6, 15, 8, 1, 10, 3, 12, 6, 11, 3, 7, 0, 13, 5, 10, 14, 15, 8, 12,
    4, 9, 1, 2, 15, 5, 1, 3, 7, 14, 6, 9, 11, 8, 12, 2, 10, 0, 4, 13, 8, 6, 4, 1, 3, 11, 15, 0, 5,
    12, 2, 13, 9, 7, 10, 14, 12, 15, 10, 4, 1, 5, 8, 7, 6, 2, 13, 14, 0, 3, 9, 11,
];
const RIPEMD_LEFT_SHIFT: [u32; 80] = [
    11, 14, 15, 12, 5, 8, 7, 9, 11, 13, 14, 15, 6, 7, 9, 8, 7, 6, 8, 13, 11, 9, 7, 15, 7, 12, 15,
    9, 11, 7, 13, 12, 11, 13, 6, 7, 14, 9, 13, 15, 14, 8, 13, 6, 5, 12, 7, 5, 11, 12, 14, 15, 14,
    15, 9, 8, 9, 14, 5, 6, 8, 6, 5, 12, 9, 15, 5, 11, 6, 8, 13, 12, 5, 12, 13, 14, 11, 8, 5, 6,
];
const RIPEMD_RIGHT_SHIFT: [u32; 80] = [
    8, 9, 9, 11, 13, 15, 15, 5, 7, 7, 8, 11, 14, 14, 12, 6, 9, 13, 15, 7, 12, 8, 9, 11, 7, 7, 12,
    7, 6, 15, 13, 11, 9, 7, 15, 11, 8, 6, 6, 14, 12, 13, 5, 14, 13, 13, 7, 5, 15, 5, 8, 11, 14, 14,
    6, 14, 6, 9, 12, 9, 12, 5, 15, 8, 8, 5, 12, 9, 12, 5, 14, 6, 8, 13, 6, 5, 15, 13, 11, 11,
];
const RIPEMD_LEFT_K: [u32; 5] = [0x00000000, 0x5a827999, 0x6ed9eba1, 0x8f1bbcdc, 0xa953fd4e];
const RIPEMD_RIGHT_K: [u32; 5] = [0x50a28be6, 0x5c4dd124, 0x6d703ef3, 0x7a6d76e9, 0x00000000];
const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];
const SHA512_224_IV: [u64; 8] = [
    0x8c3d37c819544da2,
    0x73e1996689dcd4d6,
    0x1dfab7ae32ff9c82,
    0x679dd514582f9fcf,
    0x0f6d2b697bd44da8,
    0x77e36f7304c48942,
    0x3f9d85a86a1d36c8,
    0x1112e6ad91d692a1,
];
const SHA512_256_IV: [u64; 8] = [
    0x22312194fc2bf72c,
    0x9f555fa3c84c64c2,
    0x2393b86b6f53b151,
    0x963877195940eabd,
    0x96283ee2a88effe3,
    0xbe5e1e2553863992,
    0x2b0199fc2c85b8aa,
    0x0eb72ddc81c52ca2,
];
const SM3_IV: [u32; 8] = [
    0x7380166f, 0x4914b2b9, 0x172442d7, 0xda8a0600, 0xa96f30bc, 0x163138aa, 0xe38dee4d, 0xb0fb0e4e,
];

const fn ripemd_f(round: usize, x: u32, y: u32, z: u32) -> u32 {
    match round {
        0 => x ^ y ^ z,
        1 => (x & y) | (!x & z),
        2 => (x | !y) ^ z,
        3 => (x & z) | (y & !z),
        _ => x ^ (y | !z),
    }
}

fn ripemd_compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut words = [0_u32; 16];
    for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    let [mut al, mut bl, mut cl, mut dl, mut el] = *state;
    let [mut ar, mut br, mut cr, mut dr, mut er] = *state;
    for j in 0..80 {
        let round = j / 16;
        let t = al
            .wrapping_add(ripemd_f(round, bl, cl, dl))
            .wrapping_add(words[RIPEMD_LEFT_WORD[j]])
            .wrapping_add(RIPEMD_LEFT_K[round])
            .rotate_left(RIPEMD_LEFT_SHIFT[j])
            .wrapping_add(el);
        al = el;
        el = dl;
        dl = cl.rotate_left(10);
        cl = bl;
        bl = t;
        let t = ar
            .wrapping_add(ripemd_f(4 - round, br, cr, dr))
            .wrapping_add(words[RIPEMD_RIGHT_WORD[j]])
            .wrapping_add(RIPEMD_RIGHT_K[round])
            .rotate_left(RIPEMD_RIGHT_SHIFT[j])
            .wrapping_add(er);
        ar = er;
        er = dr;
        dr = cr.rotate_left(10);
        cr = br;
        br = t;
    }
    let t = state[1].wrapping_add(cl).wrapping_add(dr);
    state[1] = state[2].wrapping_add(dl).wrapping_add(er);
    state[2] = state[3].wrapping_add(el).wrapping_add(ar);
    state[3] = state[4].wrapping_add(al).wrapping_add(br);
    state[4] = state[0].wrapping_add(bl).wrapping_add(cr);
    state[0] = t;
}

const fn p0(x: u32) -> u32 {
    x ^ x.rotate_left(9) ^ x.rotate_left(17)
}

const fn p1(x: u32) -> u32 {
    x ^ x.rotate_left(15) ^ x.rotate_left(23)
}

fn sm3_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0_u32; 68];
    for (word, bytes) in w.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*bytes);
    }
    for j in 16..68 {
        w[j] = p1(w[j - 16] ^ w[j - 9] ^ w[j - 3].rotate_left(15))
            ^ w[j - 13].rotate_left(7)
            ^ w[j - 6];
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for j in 0..64 {
        let t: u32 = if j < 16 { 0x79cc_4519 } else { 0x7a87_9d8a };
        let ss1 = a
            .rotate_left(12)
            .wrapping_add(e)
            .wrapping_add(t.rotate_left((j % 32) as u32))
            .rotate_left(7);
        let ss2 = ss1 ^ a.rotate_left(12);
        let (ff, gg) = if j < 16 {
            (a ^ b ^ c, e ^ f ^ g)
        } else {
            ((a & b) | (a & c) | (b & c), (e & f) | (!e & g))
        };
        let tt1 = ff
            .wrapping_add(d)
            .wrapping_add(ss2)
            .wrapping_add(w[j] ^ w[j + 4]);
        let tt2 = gg.wrapping_add(h).wrapping_add(ss1).wrapping_add(w[j]);
        d = c;
        c = b.rotate_left(9);
        b = a;
        a = tt1;
        h = g;
        g = f.rotate_left(19);
        f = e;
        e = p0(tt2);
    }
    for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot ^= value;
    }
}

fn sha512_compress(state: &mut [u64; 8], block: &[u8; 128]) {
    let mut w = [0_u64; 80];
    for (word, bytes) in w.iter_mut().zip(block.as_chunks::<8>().0) {
        *word = u64::from_be_bytes(*bytes);
    }
    for t in 16..80 {
        let s0 = w[t - 15].rotate_right(1) ^ w[t - 15].rotate_right(8) ^ (w[t - 15] >> 7);
        let s1 = w[t - 2].rotate_right(19) ^ w[t - 2].rotate_right(61) ^ (w[t - 2] >> 6);
        w[t] = w[t - 16]
            .wrapping_add(s0)
            .wrapping_add(w[t - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for t in 0..80 {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA512_K[t])
            .wrapping_add(w[t]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(value);
    }
}

/// Streaming RIPEMD-160.
#[derive(Clone)]
pub struct Ripemd160 {
    state: [u32; 5],
    buffer: [u8; 64],
    used: usize,
    total: u128,
}

impl Ripemd160 {
    pub const fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xefcd_ab89,
                0x98ba_dcfe,
                0x1032_5476,
                0xc3d2_e1f0,
            ],
            buffer: [0; 64],
            used: 0,
            total: 0,
        }
    }

    pub fn update(&mut self, input: &[u8]) {
        let state = &mut self.state;
        absorb(
            &mut self.buffer,
            &mut self.used,
            &mut self.total,
            input,
            &mut |block| {
                ripemd_compress(state, block);
            },
        );
    }

    pub fn finish(&self) -> Vec<u8> {
        let mut state = self.state;
        pad(
            &self.buffer,
            self.used,
            self.total,
            8,
            false,
            &mut |block| {
                ripemd_compress(&mut state, block);
            },
        );
        state.iter().flat_map(|word| word.to_le_bytes()).collect()
    }
}

/// Streaming SM3.
#[derive(Clone)]
pub struct Sm3 {
    state: [u32; 8],
    buffer: [u8; 64],
    used: usize,
    total: u128,
}

impl Sm3 {
    pub const fn new() -> Self {
        Self {
            state: SM3_IV,
            buffer: [0; 64],
            used: 0,
            total: 0,
        }
    }

    pub fn update(&mut self, input: &[u8]) {
        let state = &mut self.state;
        absorb(
            &mut self.buffer,
            &mut self.used,
            &mut self.total,
            input,
            &mut |block| {
                sm3_compress(state, block);
            },
        );
    }

    pub fn finish(&self) -> Vec<u8> {
        let mut state = self.state;
        pad(&self.buffer, self.used, self.total, 8, true, &mut |block| {
            sm3_compress(&mut state, block);
        });
        state.iter().flat_map(|word| word.to_be_bytes()).collect()
    }
}

/// Streaming SHA-512/224 or SHA-512/256.
#[derive(Clone)]
pub struct Sha512t {
    state: [u64; 8],
    buffer: [u8; 128],
    used: usize,
    total: u128,
    output: usize,
}

impl Sha512t {
    /// `bits` is 224 or 256.
    pub const fn new(bits: usize) -> Self {
        Self {
            state: if bits == 224 {
                SHA512_224_IV
            } else {
                SHA512_256_IV
            },
            buffer: [0; 128],
            used: 0,
            total: 0,
            output: bits / 8,
        }
    }

    pub fn update(&mut self, input: &[u8]) {
        let state = &mut self.state;
        absorb(
            &mut self.buffer,
            &mut self.used,
            &mut self.total,
            input,
            &mut |block| {
                sha512_compress(state, block);
            },
        );
    }

    pub fn finish(&self) -> Vec<u8> {
        let mut state = self.state;
        pad(
            &self.buffer,
            self.used,
            self.total,
            16,
            true,
            &mut |block| {
                sha512_compress(&mut state, block);
            },
        );
        let mut digest: Vec<u8> = state.iter().flat_map(|word| word.to_be_bytes()).collect();
        digest.truncate(self.output);
        digest
    }
}

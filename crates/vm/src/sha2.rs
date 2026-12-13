//! Streaming FIPS 180-4 SHA-224, SHA-256, SHA-384, and SHA-512.

/// A streaming SHA-2 digest with its output size selected at construction.
#[derive(Clone)]
pub struct Sha2 {
    state: State,
    output_len: usize,
}

#[derive(Clone)]
enum State {
    Small(Engine<u32, 64>),
    Big(Engine<u64, 128>),
}

#[derive(Clone)]
struct Engine<T, const N: usize> {
    words: [T; 8],
    buffer: [u8; N],
    used: usize,
    bytes: u128,
}

impl<T: Copy, const N: usize> Engine<T, N> {
    const fn new(words: [T; 8]) -> Self {
        Self {
            words,
            buffer: [0; N],
            used: 0,
            bytes: 0,
        }
    }

    /// Absorbs `input`; `compress` runs over a run of whole blocks at once, so the CPU
    /// feature dispatch and the state's registers are paid once per run.
    fn update(&mut self, mut input: &[u8], compress: impl Fn(&mut [T; 8], &[[u8; N]])) {
        self.bytes = self.bytes.wrapping_add(input.len() as u128);
        if self.used != 0 {
            let take = (N - self.used).min(input.len());
            self.buffer[self.used..self.used + take].copy_from_slice(&input[..take]);
            self.used += take;
            input = &input[take..];
            if self.used != N {
                return;
            }
            compress(&mut self.words, core::slice::from_ref(&self.buffer));
            self.used = 0;
        }
        let (blocks, tail) = input.as_chunks::<N>();
        if !blocks.is_empty() {
            compress(&mut self.words, blocks);
        }
        self.buffer[..tail.len()].copy_from_slice(tail);
        self.used = tail.len();
    }

    fn finalized(&self, compress: impl Fn(&mut [T; 8], &[[u8; N]])) -> Self {
        let mut result = self.clone();
        let length = self.bytes.wrapping_mul(8).to_be_bytes();
        let length_bytes = if N == 64 { 8 } else { 16 };
        let boundary = N - length_bytes;
        let padding_len = if self.used < boundary {
            boundary - self.used
        } else {
            N + boundary - self.used
        };
        let mut padding = [0; N];
        padding[0] = 0x80;
        result.update(&padding[..padding_len], &compress);
        result.update(&length[16 - length_bytes..], compress);
        result
    }
}

impl Sha2 {
    /// Creates SHA-224, SHA-256, SHA-384, or SHA-512; other sizes panic.
    pub fn new(bits: u16) -> Self {
        let state = match bits {
            224 => State::Small(Engine::new([
                0xc1059ed8, 0x367cd507, 0x3070dd17, 0xf70e5939, 0xffc00b31, 0x68581511, 0x64f98fa7,
                0xbefa4fa4,
            ])),
            256 => State::Small(Engine::new([
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ])),
            384 => State::Big(Engine::new([
                0xcbbb9d5dc1059ed8,
                0x629a292a367cd507,
                0x9159015a3070dd17,
                0x152fecd8f70e5939,
                0x67332667ffc00b31,
                0x8eb44a8768581511,
                0xdb0c2e0d64f98fa7,
                0x47b5481dbefa4fa4,
            ])),
            512 => State::Big(Engine::new([
                0x6a09e667f3bcc908,
                0xbb67ae8584caa73b,
                0x3c6ef372fe94f82b,
                0xa54ff53a5f1d36f1,
                0x510e527fade682d1,
                0x9b05688c2b3e6c1f,
                0x1f83d9abfb41bd6b,
                0x5be0cd19137e2179,
            ])),
            _ => panic!("unsupported SHA-2 digest size"),
        };
        Self {
            state,
            output_len: usize::from(bits / 8),
        }
    }

    /// Absorbs additional message bytes without retaining complete blocks.
    pub fn update(&mut self, input: &[u8]) {
        match &mut self.state {
            State::Small(engine) => engine.update(input, compress32),
            State::Big(engine) => engine.update(input, compress64),
        }
    }

    /// Writes the complete digest without changing the streaming state.
    ///
    /// Panics unless `output` has the selected digest length.
    pub fn finish(&self, output: &mut [u8]) {
        assert_eq!(output.len(), self.output_len);
        match &self.state {
            State::Small(engine) => {
                let final_state = engine.finalized(compress32);
                for (destination, word) in output
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(final_state.words)
                {
                    destination.copy_from_slice(&word.to_be_bytes());
                }
            }
            State::Big(engine) => {
                let final_state = engine.finalized(compress64);
                for (destination, word) in output
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(final_state.words)
                {
                    destination.copy_from_slice(&word.to_be_bytes());
                }
            }
        }
    }
}

const K32: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 blocks: with the CPU's SHA extensions when it has them.
fn compress32(state: &mut [u32; 8], blocks: &[[u8; 64]]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sha")
        && std::arch::is_x86_feature_detected!("ssse3")
        && std::arch::is_x86_feature_detected!("sse4.1")
    {
        // SAFETY: the CPU supports every feature the function enables.
        unsafe { compress32_sha_ni_blocks(state, blocks) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("sha2") {
        // SAFETY: the CPU supports every feature the function enables.
        unsafe { compress32_armv8(state, blocks) };
        return;
    }
    for block in blocks {
        compress32_portable(state, block);
    }
}

/// [`compress32_sha_ni`] over a run of blocks.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,ssse3,sse4.1")]
fn compress32_sha_ni_blocks(state: &mut [u32; 8], blocks: &[[u8; 64]]) {
    for block in blocks {
        compress32_sha_ni(state, block);
    }
}

/// One SHA-256 block with the x86 SHA extensions (the round and message-schedule
/// instructions work on the state as the lane pairs ABEF and CDGH).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,ssse3,sse4.1")]
#[inline]
fn compress32_sha_ni(state: &mut [u32; 8], block: &[u8; 64]) {
    use core::arch::x86_64::{
        __m128i, _mm_add_epi32, _mm_alignr_epi8, _mm_blend_epi16, _mm_set_epi32,
        _mm_sha256msg1_epu32, _mm_sha256msg2_epu32, _mm_sha256rnds2_epu32, _mm_shuffle_epi32,
    };
    let lanes = |words: &[u32]| {
        _mm_set_epi32(
            words[3].cast_signed(),
            words[2].cast_signed(),
            words[1].cast_signed(),
            words[0].cast_signed(),
        )
    };
    let mut words = [0u32; 16];
    for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*bytes);
    }
    let cdab = _mm_shuffle_epi32::<0xB1>(lanes(&state[..4]));
    let hgfe = _mm_shuffle_epi32::<0x1B>(lanes(&state[4..]));
    let mut abef = _mm_alignr_epi8::<8>(cdab, hgfe);
    let mut cdgh = _mm_blend_epi16::<0xF0>(hgfe, cdab);
    let (abef_start, cdgh_start) = (abef, cdgh);
    let mut message = [
        lanes(&words[..4]),
        lanes(&words[4..8]),
        lanes(&words[8..12]),
        lanes(&words[12..]),
    ];
    for group in 0..16 {
        if group >= 4 {
            let partial = _mm_sha256msg1_epu32(message[group % 4], message[(group + 1) % 4]);
            let middle = _mm_alignr_epi8::<4>(message[(group + 3) % 4], message[(group + 2) % 4]);
            message[group % 4] =
                _mm_sha256msg2_epu32(_mm_add_epi32(partial, middle), message[(group + 3) % 4]);
        }
        let input = _mm_add_epi32(message[group % 4], lanes(&K32[4 * group..4 * group + 4]));
        cdgh = _mm_sha256rnds2_epu32(cdgh, abef, input);
        abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32::<0x0E>(input));
    }
    abef = _mm_add_epi32(abef, abef_start);
    cdgh = _mm_add_epi32(cdgh, cdgh_start);
    let feba = _mm_shuffle_epi32::<0x1B>(abef);
    let dchg = _mm_shuffle_epi32::<0xB1>(cdgh);
    // SAFETY: a 128-bit vector and four `u32` have the same size, and every bit pattern is
    // valid for both.
    let (low, high) = unsafe {
        (
            core::mem::transmute::<__m128i, [u32; 4]>(_mm_blend_epi16::<0xF0>(feba, dchg)),
            core::mem::transmute::<__m128i, [u32; 4]>(_mm_alignr_epi8::<8>(dchg, feba)),
        )
    };
    state[..4].copy_from_slice(&low);
    state[4..].copy_from_slice(&high);
}

/// [`compress32`] with the Armv8 SHA-256 instructions, the state in registers across the
/// whole run of blocks.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "sha2")]
fn compress32_armv8(state: &mut [u32; 8], blocks: &[[u8; 64]]) {
    use core::arch::aarch64::{
        vaddq_u32, vld1q_u8, vld1q_u32, vreinterpretq_u32_u8, vrev32q_u8, vsha256h2q_u32,
        vsha256hq_u32, vsha256su0q_u32, vsha256su1q_u32, vst1q_u32,
    };
    // SAFETY: both loads read 16 bytes inside `state`.
    let (mut abcd, mut efgh) = unsafe { (vld1q_u32(state.as_ptr()), vld1q_u32(state.as_ptr().add(4))) };
    for block in blocks {
        // SAFETY: every load reads 16 bytes inside `block`.
        let mut message = unsafe {
            [
                vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block.as_ptr()))),
                vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block.as_ptr().add(16)))),
                vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block.as_ptr().add(32)))),
                vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block.as_ptr().add(48)))),
            ]
        };
        let (abcd_start, efgh_start) = (abcd, efgh);
        for group in 0..16 {
            if group >= 4 {
                message[group % 4] = vsha256su1q_u32(
                    vsha256su0q_u32(message[group % 4], message[(group + 1) % 4]),
                    message[(group + 2) % 4],
                    message[(group + 3) % 4],
                );
            }
            // SAFETY: the load reads four of the 64 round constants.
            let constants = unsafe { vld1q_u32(K32.as_ptr().add(4 * group)) };
            let input = vaddq_u32(message[group % 4], constants);
            let previous = abcd;
            abcd = vsha256hq_u32(previous, efgh, input);
            efgh = vsha256h2q_u32(efgh, previous, input);
        }
        abcd = vaddq_u32(abcd, abcd_start);
        efgh = vaddq_u32(efgh, efgh_start);
    }
    // SAFETY: both stores write 16 bytes inside `state`.
    unsafe {
        vst1q_u32(state.as_mut_ptr(), abcd);
        vst1q_u32(state.as_mut_ptr().add(4), efgh);
    }
}

/// [`compress32`] in portable code.
fn compress32_portable(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut schedule = [0u32; 64];
    for (word, bytes) in schedule.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*bytes);
    }
    for i in 16..64 {
        let x = schedule[i - 15];
        let y = schedule[i - 2];
        let s0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
        let s1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
        schedule[i] = schedule[i - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let sigma1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choose = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(sigma1)
            .wrapping_add(choose)
            .wrapping_add(K32[i])
            .wrapping_add(schedule[i]);
        let sigma0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let t2 = sigma0.wrapping_add(majority);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for (word, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *word = word.wrapping_add(value);
    }
}

const K64: [u64; 80] = [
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

/// SHA-512 blocks.
fn compress64(state: &mut [u64; 8], blocks: &[[u8; 128]]) {
    for block in blocks {
        compress64_block(state, block);
    }
}

fn compress64_block(state: &mut [u64; 8], block: &[u8; 128]) {
    let mut schedule = [0u64; 80];
    for (word, bytes) in schedule.iter_mut().zip(block.as_chunks::<8>().0) {
        *word = u64::from_be_bytes(*bytes);
    }
    for i in 16..80 {
        let x = schedule[i - 15];
        let y = schedule[i - 2];
        let s0 = x.rotate_right(1) ^ x.rotate_right(8) ^ (x >> 7);
        let s1 = y.rotate_right(19) ^ y.rotate_right(61) ^ (y >> 6);
        schedule[i] = schedule[i - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..80 {
        let sigma1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let choose = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(sigma1)
            .wrapping_add(choose)
            .wrapping_add(K64[i])
            .wrapping_add(schedule[i]);
        let sigma0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let t2 = sigma0.wrapping_add(majority);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for (word, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *word = word.wrapping_add(value);
    }
}

//! Streaming FIPS 180-4 SHA-1.

/// A streaming SHA-1 digest.
#[derive(Clone)]
pub struct Sha1 {
    words: [u32; 5],
    buffer: [u8; 64],
    used: usize,
    bytes: u64,
}

impl Sha1 {
    /// Creates a SHA-1 state for an empty message.
    pub(crate) const fn new() -> Self {
        Self {
            words: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0],
            buffer: [0; 64],
            used: 0,
            bytes: 0,
        }
    }

    /// Absorbs additional message bytes without retaining complete blocks.
    pub(crate) fn update(&mut self, mut input: &[u8]) {
        self.bytes = self.bytes.wrapping_add(input.len() as u64);
        if self.used != 0 {
            let take = (64 - self.used).min(input.len());
            self.buffer[self.used..self.used + take].copy_from_slice(&input[..take]);
            self.used += take;
            input = &input[take..];
            if self.used != 64 {
                return;
            }
            compress_blocks(&mut self.words, core::slice::from_ref(&self.buffer));
            self.used = 0;
        }
        let (blocks, tail) = input.as_chunks::<64>();
        if !blocks.is_empty() {
            compress_blocks(&mut self.words, blocks);
        }
        self.buffer[..tail.len()].copy_from_slice(tail);
        self.used = tail.len();
    }

    /// Writes the 20-byte digest without changing the streaming state.
    ///
    /// Panics unless `output` has exactly 20 bytes.
    pub(crate) fn finish(&self, output: &mut [u8]) {
        assert_eq!(output.len(), 20);
        let mut result = self.clone();
        let length = self.bytes.wrapping_mul(8).to_be_bytes();
        let padding_len = if self.used < 56 {
            56 - self.used
        } else {
            120 - self.used
        };
        let mut padding = [0; 64];
        padding[0] = 0x80;
        result.update(&padding[..padding_len]);
        result.update(&length);
        for (destination, word) in output.as_chunks_mut::<4>().0.iter_mut().zip(result.words) {
            destination.copy_from_slice(&word.to_be_bytes());
        }
    }
}

/// The round constants, one per group of 20 rounds.
const K: [u32; 4] = [0x5a827999, 0x6ed9eba1, 0x8f1bbcdc, 0xca62c1d6];

/// SHA-1 blocks: with the CPU's SHA extensions when it has them.
fn compress_blocks(state: &mut [u32; 5], blocks: &[[u8; 64]]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sha")
        && std::arch::is_x86_feature_detected!("ssse3")
        && std::arch::is_x86_feature_detected!("sse4.1")
    {
        // SAFETY: the CPU supports every feature the function enables.
        unsafe { compress_sha_ni(state, blocks) };
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("sha2") {
        // SAFETY: the CPU supports every feature the function enables (Rust's `sha2`
        // feature includes the SHA-1 instructions).
        unsafe { compress_armv8(state, blocks) };
        return;
    }
    for block in blocks {
        compress(state, block);
    }
}

/// [`compress_blocks`] with the Armv8 SHA-1 instructions: four rounds per instruction, the
/// state in registers across the run of blocks.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "sha2")]
fn compress_armv8(state: &mut [u32; 5], blocks: &[[u8; 64]]) {
    use core::arch::aarch64::{
        vaddq_u32, vdupq_n_u32, vgetq_lane_u32, vld1q_u8, vld1q_u32, vreinterpretq_u32_u8, vrev32q_u8, vsha1cq_u32,
        vsha1h_u32, vsha1mq_u32, vsha1pq_u32, vsha1su0q_u32, vsha1su1q_u32, vst1q_u32,
    };
    // SAFETY: the load reads the first four words of `state`.
    let mut abcd = unsafe { vld1q_u32(state.as_ptr()) };
    let mut e = state[4];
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
        let (abcd_start, e_start) = (abcd, e);
        for group in 0..20 {
            if group >= 4 {
                message[group % 4] = vsha1su1q_u32(
                    vsha1su0q_u32(message[group % 4], message[(group + 1) % 4], message[(group + 2) % 4]),
                    message[(group + 3) % 4],
                );
            }
            let input = vaddq_u32(message[group % 4], vdupq_n_u32(K[group / 5]));
            let next = vsha1h_u32(vgetq_lane_u32::<0>(abcd));
            abcd = match group / 5 {
                0 => vsha1cq_u32(abcd, e, input),
                2 => vsha1mq_u32(abcd, e, input),
                _ => vsha1pq_u32(abcd, e, input),
            };
            e = next;
        }
        abcd = vaddq_u32(abcd, abcd_start);
        e = e.wrapping_add(e_start);
    }
    // SAFETY: the store writes the first four words of `state`.
    unsafe { vst1q_u32(state.as_mut_ptr(), abcd) };
    state[4] = e;
}

/// [`compress_blocks`] with the x86 SHA extensions: the state as ABCD in one vector (A in
/// the high lane) and E in the high lane of another, four rounds per instruction.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
fn compress_sha_ni(state: &mut [u32; 5], blocks: &[[u8; 64]]) {
    use core::arch::x86_64::{
        _mm_add_epi32, _mm_extract_epi32, _mm_loadu_si128, _mm_set_epi32, _mm_set_epi64x, _mm_sha1msg1_epu32,
        _mm_sha1msg2_epu32, _mm_sha1nexte_epu32, _mm_sha1rnds4_epu32, _mm_shuffle_epi8, _mm_shuffle_epi32,
        _mm_storeu_si128, _mm_xor_si128,
    };
    // Reverses the 16 bytes: big-endian words, the first in the high lane.
    let reverse = _mm_set_epi64x(0x0001_0203_0405_0607, 0x0809_0a0b_0c0d_0e0f);
    // SAFETY: the load reads the first four words of `state`.
    let mut abcd = _mm_shuffle_epi32::<0x1B>(unsafe { _mm_loadu_si128(state.as_ptr().cast()) });
    let mut e = _mm_set_epi32(state[4].cast_signed(), 0, 0, 0);
    for block in blocks {
        // SAFETY: every load reads 16 bytes inside `block`.
        let mut message = unsafe {
            [
                _mm_shuffle_epi8(_mm_loadu_si128(block.as_ptr().cast()), reverse),
                _mm_shuffle_epi8(_mm_loadu_si128(block.as_ptr().add(16).cast()), reverse),
                _mm_shuffle_epi8(_mm_loadu_si128(block.as_ptr().add(32).cast()), reverse),
                _mm_shuffle_epi8(_mm_loadu_si128(block.as_ptr().add(48).cast()), reverse),
            ]
        };
        let (abcd_start, e_start) = (abcd, e);
        let mut previous = abcd;
        abcd = _mm_sha1rnds4_epu32::<0>(abcd, _mm_add_epi32(e, message[0]));
        for group in 1..20 {
            if group >= 4 {
                message[group % 4] = _mm_sha1msg2_epu32(
                    _mm_xor_si128(
                        _mm_sha1msg1_epu32(message[group % 4], message[(group + 1) % 4]),
                        message[(group + 2) % 4],
                    ),
                    message[(group + 3) % 4],
                );
            }
            let input = _mm_sha1nexte_epu32(previous, message[group % 4]);
            previous = abcd;
            abcd = match group / 5 {
                0 => _mm_sha1rnds4_epu32::<0>(abcd, input),
                1 => _mm_sha1rnds4_epu32::<1>(abcd, input),
                2 => _mm_sha1rnds4_epu32::<2>(abcd, input),
                _ => _mm_sha1rnds4_epu32::<3>(abcd, input),
            };
        }
        e = _mm_sha1nexte_epu32(previous, e_start);
        abcd = _mm_add_epi32(abcd, abcd_start);
    }
    // SAFETY: the store writes the first four words of `state`.
    unsafe { _mm_storeu_si128(state.as_mut_ptr().cast(), _mm_shuffle_epi32::<0x1B>(abcd)) };
    state[4] = _mm_extract_epi32::<3>(e).cast_unsigned();
}

/// One SHA-1 block in portable code.
fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut schedule = [0u32; 80];
    for (word, bytes) in schedule.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*bytes);
    }
    for i in 16..80 {
        schedule[i] = (schedule[i - 3] ^ schedule[i - 8] ^ schedule[i - 14] ^ schedule[i - 16])
            .rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (i, word) in schedule.into_iter().enumerate() {
        let (function, constant) = match i {
            0..=19 => ((b & c) | (!b & d), K[0]),
            20..=39 => (b ^ c ^ d, K[1]),
            40..=59 => ((b & c) | (b & d) | (c & d), K[2]),
            _ => (b ^ c ^ d, K[3]),
        };
        let next = a
            .rotate_left(5)
            .wrapping_add(function)
            .wrapping_add(e)
            .wrapping_add(constant)
            .wrapping_add(word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = next;
    }
    for (word, value) in state.iter_mut().zip([a, b, c, d, e]) {
        *word = word.wrapping_add(value);
    }
}

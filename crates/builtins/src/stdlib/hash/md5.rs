//! Streaming RFC 1321 MD5.

/// A streaming MD5 digest.
#[derive(Clone)]
pub(crate) struct Md5 {
    words: [u32; 4],
    buffer: [u8; 64],
    used: usize,
    bytes: u64,
}

impl Md5 {
    /// Creates an MD5 state for an empty message.
    pub(crate) fn new() -> Self {
        Self {
            words: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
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
            compress(&mut self.words, &self.buffer);
            self.used = 0;
        }
        let mut blocks = input.chunks_exact(64);
        for block in &mut blocks {
            compress(&mut self.words, block.try_into().expect("complete MD5 block"));
        }
        let tail = blocks.remainder();
        self.buffer[..tail.len()].copy_from_slice(tail);
        self.used = tail.len();
    }

    /// Writes the 16-byte digest without changing the streaming state.
    ///
    /// Panics unless `output` has exactly 16 bytes.
    pub(crate) fn finish(&self, output: &mut [u8]) {
        assert_eq!(output.len(), 16);
        let mut result = self.clone();
        let length = self.bytes.wrapping_mul(8).to_le_bytes();
        let padding_len = if self.used < 56 { 56 - self.used } else { 120 - self.used };
        let mut padding = [0; 64];
        padding[0] = 0x80;
        result.update(&padding[..padding_len]);
        result.update(&length);
        for (destination, word) in output.chunks_exact_mut(4).zip(result.words) {
            destination.copy_from_slice(&word.to_le_bytes());
        }
    }
}

const ROTATIONS: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
    5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
    4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
    6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const CONSTANTS: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee,
    0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be,
    0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa,
    0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
    0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c,
    0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05,
    0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039,
    0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1,
    0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

fn compress(state: &mut [u32; 4], block: &[u8; 64]) {
    let mut message = [0u32; 16];
    for (word, bytes) in message.iter_mut().zip(block.chunks_exact(4)) {
        *word = u32::from_le_bytes(bytes.try_into().expect("MD5 word"));
    }
    let [mut a, mut b, mut c, mut d] = *state;
    for i in 0..64 {
        let (function, index) = match i {
            0..=15 => ((b & c) | (!b & d), i),
            16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let next = b.wrapping_add(a.wrapping_add(function)
            .wrapping_add(CONSTANTS[i]).wrapping_add(message[index])
            .rotate_left(ROTATIONS[i]));
        a = d;
        d = c;
        c = b;
        b = next;
    }
    for (word, value) in state.iter_mut().zip([a, b, c, d]) {
        *word = word.wrapping_add(value);
    }
}
